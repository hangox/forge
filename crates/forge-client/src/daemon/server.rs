//! `forge daemon run` 的服务端主体——单实例锁 + unix socket accept 循环 + 每条连接的
//! newline-delimited JSON 一问一答（docs/client/02「IPC」「启动方式」）。
//!
//! **拿不到锁不是错误**：docs「拿不到 flock 说明已有实例，直接退出」——两个 `forge daemon
//! run` 并发起跑（典型场景：两个 CLI 命令同时触发自动拉起，阶段4下一片才会真的接入，
//! 但这次的单实例保证本身要在没有那条调用方的情况下独立成立、独立可测）时，输的那个
//! 进程"已经有个实例在跑了"是预期状态，不是它自己的失败——`run()` 对这种情况返回
//! `Ok(RunOutcome::AlreadyRunning)`，不是 `Err`，调用方（`cli::daemon`）据此决定退出码
//! （`Success`，不是 `Infra`）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex as TokioMutex, mpsc};

use super::protocol::{self, Request, RequestEnvelope};
use super::transport::{IpcEndpoint, IpcListener, IpcStream};
use crate::config::ProjectConfig;
// T17：sync-now 路径的 runner 操作面从 RunnerClient 迁到 RunnerTransport trait——需要把
// trait 引入作用域，`HttpRunnerTransport` 的 trait 方法才能 `.workspace_init()` 直接调用。
use crate::network::transport::RunnerTransport;
use crate::sync::orchestrate::is_source_changed;
use crate::watch::engine::WatchEngine;

/// 一个工程的监听状态——`WatchEngine` 本身不知道"工程名"这个概念（它只关心
/// "监听哪个目录、排除哪些子路径"），工程名是配置层的概念，daemon 这一层需要它来渲染
/// `status`/`debug-state` 里的 `project` 字段，所以在这里包一层，不改 `WatchEngine` 自己
/// 的职责边界。
struct WatchedProject {
    name: String,
    engine: WatchEngine,
}

/// key 是 canonicalize 过的工程根绝对路径，不是工程名——两个不同工程巧合同名不该被当成
/// 同一个（`name` 字段只用来渲染，不参与身份判断）。`tokio::sync::Mutex`（不是
/// `std::sync::Mutex`）：`ensure-watch` 处理时要在持锁期间 `.await` `WatchEngine::start()`
/// （建立监听、跑一次全量扫描，不是瞬时操作），`std::sync::Mutex` 的 guard 不能跨
/// `.await` 持有。**注意锁顺序**：`WatchEngine` 内部的 `manifest`/`watcher_holder` 用的是
/// `std::sync::Mutex`——这里读一个 engine 的状态（`status`/`debug-state`）时，是"先拿到
/// 这把 `TokioMutex`，再对某个 engine 的 `std::sync::Mutex` 做一次极短的读取"，从来不会
/// 反过来（不存在"先锁一个 engine 内部状态，再回头锁 registry"的代码路径），不会出现
/// 锁顺序不一致导致的死锁。
type WatchRegistry = Arc<TokioMutex<HashMap<PathBuf, WatchedProject>>>;

#[derive(Debug, PartialEq, Eq)]
pub enum RunOutcome {
    /// 正常起了一个新实例，跑到收到 `stop` 后干净退出。
    Stopped,
    /// 拿不到 `daemon.lock`——已经有别的实例在跑，本进程直接让位。
    AlreadyRunning,
}

/// `forge daemon run` 的真正入口——解析真实 `~/.forge/` 路径 + 全局配置里的 proxy 端口
/// 后转手给 `run_with_paths`。
pub async fn run() -> Result<RunOutcome> {
    super::ensure_forge_home()?;
    run_with_paths(&super::socket_path()?, &super::lock_path()?, resolve_proxy_port(), resolve_device_token(), resolve_full_sync_threshold()).await
}

/// **配置读取失败不让整个 daemon 起不来**：`proxy.port` 这次纯粹是展示字段（代理本体还
/// 没实现），为了一个信息展示字段让 daemon 启动失败不合理——读不到就退回默认端口，记一条
/// 警告，不 `?` 冒泡成硬错误。`pub(crate)` 是因为 `cli::daemon::run_foreground` 的
/// `--sock` 覆盖分支（自动拉起/`daemon start` 走的正是这条路，见该文件的调用点）也要用
/// 同一个解析逻辑——不能因为"这次带了 `--sock`"就悄悄跳过读配置，那会让"手动 `forge
/// daemon run`"和"`forge daemon start` 拉起的子进程"这两条路径展示出不一样的 proxy 端口，
/// 是同一份状态的两份不一致的呈现。
pub(crate) fn resolve_proxy_port() -> u16 {
    match crate::config::GlobalConfig::load() {
        Ok(cfg) => cfg.proxy.port,
        Err(err) => {
            tracing::warn!("读取全局配置失败，proxy 端口展示成默认值: {err:#}");
            crate::config::ProxyConfig::default().port
        }
    }
}

/// 跟 `resolve_proxy_port` 同一套约定——`sync-now` 要用它认证到 runner，daemon 启动时
/// 解析一次、贯穿整个生命周期，不是每次 `sync-now` 请求都重新读一遍 `~/.forge/
/// credentials.toml`。这个决定顺带带来可测试性：`sync_now` 不再自己碰真实文件系统，
/// 测试可以直接注入一个假 token，不需要真的往 `~/.forge/` 写东西（跟这个 session 里
/// `cli::pull`/`jobs`/`cancel` 拆 `execute()` 是同一个理由，只是这次是 daemon 侧）。
/// **没有凭据不让整个 daemon 启动失败**——`status`/`ensure-watch`/`debug-state` 都不需要
/// 凭据，只有 `sync-now` 需要，daemon 应该照常启动；`sync_now` 内部发现 `None` 时才报
/// "未注册"，不是在启动这一步就整体挡住其它命令。
pub(crate) fn resolve_device_token() -> Option<String> {
    // 决策 D：token 随工程走。daemon 从 cwd 向上 discover 工程拿 project token；拿不到则
    // sync-now 不可用（None），不挡 daemon 启动。
    let cwd = std::env::current_dir().ok()?;
    match crate::config::ProjectConfig::discover(&cwd) {
        Ok((_, cfg)) => cfg.token.clone(),
        Err(_) => None,
    }
}

/// 跟 `resolve_proxy_port`/`resolve_device_token` 同一套约定——daemon 启动时解析一次全局
/// `[sync] full_sync_threshold`，贯穿整个生命周期传给 `sync_now`（#102 给 diff 过大退化全量
/// tar 的判断用），不是每次 `sync-now` 请求都重新读 `~/.forge/config.toml`。读不到退回默认值，
/// 不让一个可降级的配置读取失败挡住整个 daemon 启动。
pub(crate) fn resolve_full_sync_threshold() -> f64 {
    match crate::config::GlobalConfig::load() {
        Ok(cfg) => cfg.sync.full_sync_threshold,
        Err(err) => {
            tracing::warn!("读取全局配置失败，full_sync_threshold 用默认值: {err:#}");
            crate::config::SyncDefaults::default().full_sync_threshold
        }
    }
}

/// 【测试用可注入路径版本】跟 `cli::pull` 系列的 `execute()` 拆分同一个理由——真实入口
/// 硬编码 `~/.forge/`，测试要在不碰真实用户主目录的前提下验证 accept 循环/协议分发，
/// 需要把路径作为参数传入；`proxy_port`/`device_token` 同理不读真实 `~/.forge/*`。
///
/// `sock_path` 的语义是 **IPC 实例标识**（`transport::IpcEndpoint`），不是"一定是某个文件"：
/// unix 上它是 socket 文件路径，windows 上它不落盘、只是派生命中管道名的输入（见
/// `daemon::socket_path` 与 `windows_transport::pipe_name`）。所以本函数里剩下的唯一一处
/// 路径操作是"给 lock/日志目录建父目录"，两个平台都成立。
pub async fn run_with_paths(
    sock_path: &Path,
    lock_path: &Path,
    proxy_port: u16,
    device_token: Option<String>,
    full_sync_threshold: f64,
) -> Result<RunOutcome> {
    // `truncate(false)`——这个文件的内容从来不重要（`flock` 只用它的 inode 做互斥），
    // 显式声明"不截断"只是满足 clippy 的 `suspicious_open_options`（`create`+`write`
    // 不带 `truncate` 时行为容易被误读），不代表这里真的关心保留旧内容。
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(lock_path)
        .with_context(|| format!("打开 {} 失败", lock_path.display()))?;
    let mut flock = fd_lock::RwLock::new(lock_file);
    let _guard = match flock.try_write() {
        Ok(guard) => guard,
        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
            return Ok(RunOutcome::AlreadyRunning);
        }
        Err(err) => return Err(err).with_context(|| format!("获取 {} 失败", lock_path.display())),
    };

    if let Some(parent) = sock_path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("创建 {} 失败", parent.display()))?;
    }
    let endpoint = IpcEndpoint::from(sock_path);
    // 拿到实例锁之后才 bind：unix 侧的 bind 会**无条件**清掉已存在的 socket 文件（上次崩溃
    // 的残留），这个动作的安全性完全来自"能拿到锁说明没有别的实例在跑"这个凭证——顺序反了
    // 就会去清一个正在被别人用的 socket。
    let mut listener = IpcListener::bind(&endpoint).await?;

    // 本机构建观察台（SPEC-local-ui.md P1）：UI server 内嵌在 daemon 里，只在默认
    // socket（= 真实机器级 daemon）上启动——`--sock` 覆盖的测试/临时实例不起 UI
    // （它们不该往真实 `~/.forge/` 写 ui.token/ui.json）。启动失败只警告：UI 起不来
    // 不该连累 daemon 的 IPC 职责。
    // 求助会话管理器（design/36 §9.2）：**一台机器一个**，daemon 与内嵌的网页共用同一个实例。
    // `daemon_pid`/`started_at` 是给 `Info` 帧用的（§8：协助方要能判断"那次求助是不是
    // daemon 重启之前的"）。这里取的时刻 = daemon 开始服务的那一刻。
    let debug_sessions = crate::debug_session::sessions::DebugSessions::new(
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0),
    );
    let ui_on_default_socket = super::socket_path().map(|p| p == sock_path).unwrap_or(false);
    if ui_on_default_socket {
        match crate::ui::spawn_server(Arc::clone(&debug_sessions)).await {
            Ok(port) => tracing::info!(port, "forge UI server 已启动（127.0.0.1，仅本机）"),
            Err(err) => tracing::warn!("forge UI server 启动失败（daemon 继续运行）: {err:#}"),
        }
    }

    let (shutdown_tx, mut shutdown_rx) = mpsc::channel::<()>(1);
    let watch_registry: WatchRegistry = Arc::new(TokioMutex::new(HashMap::new()));

    loop {
        tokio::select! {
            accept_result = listener.accept() => {
                // `?` 把 daemon 的生死押在这一次 accept 上——**这是有意的，但成立的前提是
                // 传输层守住了 `IpcListener::accept` 的契约**（见 `transport.rs` 该方法文档）：
                // 拿到的 `Err` 必须意味着"这个实例不能再服务了"，而不是"某个客户端这次没连成"。
                // Windows 侧曾经违反过这条（客户端连上就断 ⇒ `connect()` 报错 ⇒ daemon 整个
                // 退出），修法在 `windows_transport::Listener::accept`。加平台实现时别把可恢复
                // 的连接失败放到这一层来判断——这里没有那种判据，也拿不到平台错误码。
                let stream = accept_result.context("accept 失败")?;
                let shutdown_tx = shutdown_tx.clone();
                let watch_registry = watch_registry.clone();
                let device_token = device_token.clone();
                let debug_sessions = Arc::clone(&debug_sessions);
                tokio::spawn(async move {
                    if let Err(err) = handle_connection(stream, shutdown_tx, proxy_port, watch_registry, device_token, full_sync_threshold, debug_sessions).await {
                        tracing::warn!("daemon 连接处理出错: {err:#}");
                    }
                });
            }
            _ = shutdown_rx.recv() => break,
        }
    }

    // 【team-lead 要求】优雅收尾所有正在监听的工程——不是让整个进程退出、靠 `WatchEngine`
    // 的 `Weak`/channel-关闭机制被动收场：`drain()` 拿到每个 engine 的所有权，逐个
    // `.stop().await`（等 `debounce_task`/`registration_task` 真正跑完退出），确保
    // `forge daemon stop` 之后不会有"进程退出了但某个 watch 的 `spawn_blocking` 任务还
    // 悬在线程池里"这种不确定状态。
    {
        let mut registry = watch_registry.lock().await;
        for (_, project) in registry.drain() {
            project.engine.stop().await;
        }
    }

    // 求助会话（design/36 §六 `daemon_stopped`）：**必须主动告诉 manager**，不能靠
    // WebSocket 断开让它去猜——猜出来的原因会记成别的，而对方机器上正在跑的命令组
    // 得由会话循环的收尾路径去杀（这里给它 3 秒，见 `end_all` 的注释）。
    debug_sessions.end_all().await;

    // 收尾：让监听端清掉自己的平台侧资源（unix：unlink socket 文件；windows：空操作，
    // 命名管道是内核对象）。**不在这里按平台分叉写 `remove_file`**——那正是平台差异该待的
    // 地方（`transport`），散到业务逻辑里就会长出两套判据。
    listener.cleanup();
    Ok(RunOutcome::Stopped)
}

/// 一条连接上可以有多轮请求/响应（读到 EOF 才结束）——docs 的例子每次都是"发一条、收一条"，
/// 但没有规定"一个连接只能发一条"；允许多轮让 `client::connect_and_send` 可以选择复用
/// 连接，也让这里的测试可以在同一条连接上连续验证多个命令,不需要为每条命令重新连一次。
async fn handle_connection(
    stream: IpcStream,
    shutdown_tx: mpsc::Sender<()>,
    proxy_port: u16,
    watch_registry: WatchRegistry,
    device_token: Option<String>,
    full_sync_threshold: f64,
    debug_sessions: Arc<crate::debug_session::sessions::DebugSessions>,
) -> Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();

    while let Some(line) = lines.next_line().await.context("读取请求失败")? {
        if line.trim().is_empty() {
            continue;
        }
        let (response, is_stop) = match serde_json::from_str::<RequestEnvelope>(&line) {
            Ok(envelope) => {
                let is_stop = matches!(envelope.request, Request::Stop);
                (dispatch(envelope.request, proxy_port, &watch_registry, device_token.as_deref(), full_sync_threshold, &debug_sessions).await, is_stop)
            }
            // ⚠️ 前缀用 `protocol::REQUEST_PARSE_FAILURE` 而不是就地写字面量：CLI 侧认的
            // 就是它（`protocol::version_skew_hint`），两处各写一遍就会靠"约定一致"
            // 而不是"由构造保证"——而**旧 daemon 的那一份是冻结的**，这条判据的成败
            // 全押在这个字符串上，更不该有第二个定义点。
            Err(err) => (
                protocol::err_response(format!("{}: {err}", protocol::REQUEST_PARSE_FAILURE)),
                false,
            ),
        };
        let mut out = serde_json::to_string(&response).context("响应序列化失败")?;
        out.push('\n');
        writer.write_all(out.as_bytes()).await.context("写回响应失败")?;
        writer.flush().await.context("flush 响应失败")?;

        // 【顺序不能反，且不能靠"两个 task 谁先跑"这种运气】必须等上面这次 `write_all`+
        // `flush` 真正落到 OS 的 socket 发送缓冲区之后，才能触发关闭信号——`dispatch` 和
        // 发关闭信号如果在同一个 async 块里通过 `shutdown_tx.send().await` 触发，接收端
        // （main accept 循环，另一个独立 `tokio::spawn` 出来的 task）什么时候真正 `break`
        // 完全取决于调度器什么时候轮到它，不能假设"这次 send 之后，写响应的代码一定先于
        // 主循环的 break 执行完"——那是两个并发 task，没有这种跨 task 的顺序保证。真正的
        // 保证只能来自"两件事在同一个 task 里，先后顺序写在代码里"：这里改成先完成
        // `write_all`/`flush`（确认响应字节已经交给内核），再在**同一个 task**里发关闭
        // 信号，这样"客户端收到响应"和"daemon 进程退出"之间的先后关系才是真正确定的，
        // 不依赖调度器的具体实现细节。
        if is_stop {
            let _ = shutdown_tx.send(()).await;
            break;
        }
    }
    Ok(())
}

/// `proxy_port` 是唯一从真实配置读出来的字段（`server::run()` 传进来的）——`enabled`
/// 恒 `false`（代理本体没实现，见 `protocol::ProxyStatus` 文档注释），`port` 展示真实
/// 配置值不是占位符，两者语义不同，不能因为"这次都是骨架"就一起偷懒填默认值。
async fn dispatch(request: Request, proxy_port: u16, watch_registry: &WatchRegistry, device_token: Option<&str>, full_sync_threshold: f64, debug_sessions: &Arc<crate::debug_session::sessions::DebugSessions>) -> serde_json::Value {
    match request {
        Request::Status => {
            let watching = snapshot_watching(watch_registry).await;
            protocol::ok_response(protocol::StatusResponse { watching, proxy: protocol::ProxyStatus { enabled: false, port: proxy_port } })
        }
        Request::EnsureWatch { path } => ensure_watch(&path, watch_registry).await,
        Request::SyncNow { path, runner_id, http_url } => sync_now(&path, &runner_id, &http_url, watch_registry, device_token, full_sync_threshold).await,
        // 响应体本身在这里就是 `{ok:true}`——真正触发关闭是 `handle_connection` 在写完
        // 这个响应、确认 flush 之后才做的事（见上面那段注释），`dispatch` 只管算出响应
        // 内容，不该由它决定"什么时候"触发副作用。收尾所有正在监听的工程也不在这里做，
        // 在 `run_with_paths` 的 accept 循环退出之后统一做（见那里的注释）。
        Request::Stop => protocol::ok_response(serde_json::json!({})),
        // ── 求助会话（design/36 §9.3）─────────────────────────────────────────
        //
        // ⚠️ **`start` 的失败不是"daemon 的错误"**：`cwd` 不在工程里、manager 拒绝（限流/并发
        // 上限）、时长越界……全都是用户能看懂、且下一步动作各不相同的**正常结果**，
        // 所以一律用 `err_response(原话)` 回，不包一层"内部错误"。
        Request::DebugSessionStart {
            cwd,
            ttl_seconds,
            symptom,
        } => {
            match debug_sessions
                .start(std::path::Path::new(&cwd), ttl_seconds, symptom.as_deref())
                .await
            {
                Ok(outcome) => {
                    let (view, reused) = match outcome {
                        crate::debug_session::sessions::StartOutcome::Started(view) => (view, false),
                        crate::debug_session::sessions::StartOutcome::AlreadyRunning(view) => (view, true),
                    };
                    protocol::ok_response(protocol::DebugSessionStartResponse { view, reused })
                }
                Err(err) => protocol::err_response(format!("{err:#}")),
            }
        }
        Request::DebugSessionStatus { since_seq } => {
            protocol::ok_response(debug_sessions.status(since_seq).await)
        }
        Request::DebugSessionEnd => {
            if debug_sessions.end(crate::debug_session::host::EndReason::HostEnded).await {
                protocol::ok_response(serde_json::json!({"ending": true}))
            } else {
                // 没有会话（或已经结束）时**如实说"没有"**，不返回一个假装成功的 ok。
                // `forge debug connect` 的 Ctrl+C 走这条路，而"我按了结束"与"当时没有会话"
                // 在调用方那侧是两件不同的事。
                protocol::err_response("当前没有进行中的求助会话")
            }
        }
        Request::DebugState => {
            let watches = snapshot_watching(watch_registry).await;
            protocol::ok_response(protocol::DebugStateResponse {
                watches,
                proxy: protocol::DebugProxyState { enabled: false, port: proxy_port, allowlist: vec![], grants: vec![] },
                jobs: vec![],
            })
        }
    }
}

/// `status`/`debug-state` 共用的快照逻辑——两处展示的是同一份底层状态（`protocol::
/// WatchingEntry` 的文档注释解释了为什么两处用同一个类型），这里也只写一份读取逻辑。
/// 持锁期间只做 `String`/`usize`/`bool` 的读取和克隆，不 `.await` 任何东西，锁很快释放。
async fn snapshot_watching(watch_registry: &WatchRegistry) -> Vec<protocol::WatchingEntry> {
    let registry = watch_registry.lock().await;
    registry
        .iter()
        .map(|(path, project)| {
            let entry_count = project.engine.manifest.lock().expect("manifest 锁中毒").entries.len();
            // 【2026-09-08】外部协议字段仍是 bool（协议兼容），内部语义已经从"一个会被
            // 静默清零的标志"换成"两个 epoch 计数器是否一致"——`needs_full_rescan()`
            // 是唯一读它们的正确方式，不要绕过它直接摸 epoch 字段。
            let dirty_full_rescan = project.engine.needs_full_rescan();
            protocol::WatchingEntry { project: project.name.clone(), path: path.display().to_string(), entry_count, dirty_full_rescan, watch_disabled: project.engine.watch_disabled }
        })
        .collect()
}

/// `ensure-watch`/`sync-now` 共用——canonicalize + `ProjectConfig::discover`，返回解析出的
/// **真实工程根**（不是调用方传进来的原始 `path`）和它的配置。两次调用如果一次传工程根、
/// 一次传它的某个子目录，字面路径不一样，但应该被认成同一个工程，所以两处都要用这个
/// 解析出来的 `root` 去查 registry，不能用还没解析过的原始路径直接当 key。`discover`
/// 内部用 `ancestors()` 向上找——`canonical` 本身如果就是工程根，第一次迭代就会命中，
/// 不需要额外一个"给定精确路径直接读配置"的函数：`discover` 的"向上找"语义在"调用方
/// 已经给了准确路径"这个场景下自然退化成"就地命中"，无害。
async fn resolve_project_root(path: &str) -> std::result::Result<(PathBuf, ProjectConfig), serde_json::Value> {
    let canonical = PathBuf::from(path).canonicalize().map_err(|err| protocol::err_response(format!("路径 {path} 无法访问: {err}")))?;
    ProjectConfig::discover(&canonical).map_err(|err| protocol::err_response(format!("定位工程配置失败: {err:#}")))
}

fn materialization_report_from_error(err: &anyhow::Error) -> Option<crate::sync::MaterializationReport> {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<crate::sync::EffectiveSourcePlanError>())
        .map(|failure| failure.report.clone())
}

fn materialization_error_response(message: String, err: &anyhow::Error) -> serde_json::Value {
    let response = protocol::err_response(message);
    match materialization_report_from_error(err) {
        Some(report) => protocol::attach_materialization_to_error_response(response, &report),
        None => response,
    }
}

/// 配置变化时**无缝**起一个替换 engine（triage 方案，team-lead 拍板）：
///
/// 1. 旧 engine **保持运行**，先 `WatchEngine::start(root, new_config)`——新 engine 的
///    `start()` 内部先全量扫描 `build_local`、再 `register_watches`，两者之间有真实事件窗口：
///    文件在 initial scan 已扫过、watch 注册前变化，会永远漏掉。所以仅「先起新再停旧」还不够。
/// 2. 新 `start()` 返回后（新 watcher 已注册），持新 engine 的 manifest 锁做一次 **final
///    `build_local` 原子替换**——锁期间新 watcher 的事件在 debounce 队列排队，释放后
///    `apply_batch` 基于最终快照补上，于是 scan→register 窗口和 final-scan 窗口都不丢。
/// 3. 返回新 engine；调用方负责换进 registry（原子替换旧条目）后，再 `stop` 旧 engine。
async fn start_replacement_engine(root: &Path, sync_config: &crate::config::ProjectSyncConfig) -> std::result::Result<WatchEngine, serde_json::Value> {
    let engine = match WatchEngine::start(root.to_path_buf(), sync_config.clone()).await {
        Ok(engine) => engine,
        Err(err) => return Err(materialization_error_response(format!("配置变化后重启监听失败: {err:#}"), &err)),
    };

    // final rescan under manifest lock（见函数 doc 第 2 条）。
    let exclude = match sync_config.build_exclude_globset() {
        Ok(set) => set,
        Err(err) => return Err(protocol::err_response(format!("解析 exclude 规则失败: {err:#}"))),
    };
    let manifest = engine.manifest.clone();
    let root_for_scan = root.to_path_buf();
    let max_materialized_bytes = sync_config.max_materialized_bytes;
    let rescan = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let mut guard = manifest.lock().expect("manifest 锁中毒");
        *guard = crate::sync::manifest::build_local_with_materialization(&root_for_scan, &exclude, max_materialized_bytes)?;
        Ok(())
    })
    .await;
    match rescan {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            engine.stop().await;
            return Err(materialization_error_response(format!("重建后全量重扫失败: {err:#}"), &err));
        }
        Err(err) => {
            engine.stop().await;
            return Err(protocol::err_response(format!("重建后全量重扫任务 panic: {err}")));
        }
    }

    Ok(engine)
}

/// 【生产漏传缺陷止血方案第②层，2026-09-08】统一的"全量重扫本地 manifest"入口——
/// `watch_disabled` 降级刷新、`manifest_invalidation_epoch` 不可信、git 路径第二道守卫
/// 三处场景都通过它拿一份新鲜的 `LocalManifest`，不各自重复一遍
/// `spawn_blocking(build_local)` 的样板（此前只有 `watch_disabled` 那一处有，第②③层
/// 接上之后如果继续各写一份，三处的耗时统计/错误处理/日志格式会各自漂移）。
///
/// **成功后无条件写 WARN**——"被迫走这条重扫路径"这个事件本身就是需要关注的信号，不猜
/// "补注册要多久算慢"这类阈值：只要走到这里，就说明调用方已经判定当前缓存的 manifest
/// 不可信，这本身就值得记录（`reason` 是最重要的字段，后续排障靠它分辨走的是哪一类）。
async fn build_fresh_local_snapshot(
    root: &Path,
    exclude: globset::GlobSet,
    max_materialized_bytes: u64,
    project_name: &str,
    reason: &'static str,
) -> std::result::Result<crate::sync::manifest::LocalManifest, serde_json::Value> {
    // 【测试专用，不影响生产行为】按 project_name 计数——验收要求防住"永远全扫"这个最笨
    // 也最容易顺手写出来的错误实现（见 tests::fresh_snapshot_scan_count 的用法）：一个
    // 全局无条件重扫的实现同样能通过所有"漏传"方向的正确性测试，只有反过来验证"正常/
    // 可信状态下不触发这条路径"才能把它排除掉。按 project_name（不是全局计数）是因为
    // 测试并行跑在同一个进程里，不同测试用不同的 project_name，全局计数会被其它测试的
    // 合法重扫污染。
    #[cfg(test)]
    tests::record_fresh_snapshot_scan(project_name);
    let root_for_scan = root.to_path_buf();
    let started_at = std::time::Instant::now();
    match tokio::task::spawn_blocking(move || {
        crate::sync::manifest::build_local_with_materialization(&root_for_scan, &exclude, max_materialized_bytes)
    }).await {
        Ok(Ok(fresh)) => {
            #[cfg(test)]
            tests::invalidate_after_fresh_snapshot_for_test(project_name);
            tracing::warn!(
                project = %project_name,
                root = %root.display(),
                reason,
                duration_ms = started_at.elapsed().as_millis() as u64,
                entry_count = fresh.entries.len(),
                "sync 因本地 manifest 不可信/已降级被迫全量重扫"
            );
            Ok(fresh)
        }
        Ok(Err(err)) => Err(materialization_error_response(format!("全量重扫本地 manifest 失败（reason={reason}）: {err:#}"), &err)),
        Err(err) => Err(protocol::err_response(format!("全量重扫任务 panic（reason={reason}）: {err}"))),
    }
}

/// `ensure-watch { path }` 的真正实现（阶段4第三片）。**幂等**：已经在监听同一个工程根
/// 直接返回 `{ok:true}`，不重复起一个新 `WatchEngine`（旧的会被孤立，没人再持有它的
/// 引用，永远不会被 `stop()`，是一个真实的资源泄漏，不是"重复监听两次没什么大不了"）。
///
/// 【deploy-runner 真实环境复测发现，这次接的降级准入判断】`WatchEngine::start()` 现在
/// 对"目录数超过平台安全上限"这一种失败会降级返回 `Ok`（`watch_disabled = true`），不再
/// 硬失败——但"这种降级能不能接受"是这一层（不是 `WatchEngine` 自己）该判断的事：
/// - **git 可用的工程**：放行。`daemon::server::sync_now` 走 git 基线路径时本来就不依赖
///   watcher（`gitlocal::status` 的未提交差异检测完全来自 `git status`，见 `sync_now` 里
///   git 分支的接线注释），watch_disabled 只是丢掉了"后台自动感知变化"这个增值能力，不是
///   丢掉正确性——真实场景：acme_android 需要监听 4312 个目录，排掉非构建目录还剩
///   3864，依然超过 `MACOS_WATCH_COUNT_SAFE_LIMIT`（3500），但这个工程本身是可用 git
///   仓库，继续硬失败会挡死整条同步链路，没有必要。
/// - **git 不可用的工程**：不放行，维持硬失败（`engine.stop()` 收尾）。这类工程只能靠
///   `sync::diff_manifest`（mtime 版）判断变化，那条路径的正确性完全建立在"manifest 是
///   活的、被 watcher 实时维护"这个前提上——watcher 不存在时没有安全的退路，不能把降级面
///   扩大到它不适用的场景。
async fn ensure_watch(path: &str, watch_registry: &WatchRegistry) -> serde_json::Value {
    let (root, cfg) = match resolve_project_root(path).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let mut registry = watch_registry.lock().await;
    let existing_matches = registry.get(&root).is_some_and(|p| p.engine.sync_config == cfg.sync);
    if existing_matches {
        // 【#107】幂等返回也要带 watchDisabled——重复 ensure-watch 的调用方得能从响应里判断
        // 这个工程当前是不是降级状态，不能只有首次调用（下面走完整启动流程那次）才看得到。
        // 从 registry 里现成的 engine 读，不是重新启动一个 watcher。
        let watch_disabled = registry.get(&root).expect("上面刚命中").engine.watch_disabled;
        return protocol::ok_response(serde_json::json!({"watchDisabled": watch_disabled}));
    }

    // 首次启动或配置变化（exclude 等规则热变更）。配置变化时旧 engine 按**建立时**的快照
    // 维护 manifest，已经不能代表"当前 exclude 下的本地状态"——必须换掉。这是「配置快照
    // 泛化」的核心：不 hash 单个字段，整份 `ProjectSyncConfig` 用 `PartialEq` 比，将来加
    // 字段自动进入比较，不依赖谁记得把新字段塞进 hash（§㊽）。
    //
    // 配置变化走**无缝重建**（`start_replacement_engine`）：旧 engine 保持运行、先起新的，
    // 新 watcher 注册后持 manifest 锁 final rescan，关掉 initial-scan→register 的事件窗口
    // （triage 方案）。首次启动没有旧 engine 可无缝，直接 `start` 一次即可。
    let was_rebuild = registry.contains_key(&root);
    let engine = if was_rebuild {
        match start_replacement_engine(&root, &cfg.sync).await {
            Ok(engine) => engine,
            Err(resp) => return resp,
        }
    } else {
        match WatchEngine::start(root.clone(), cfg.sync.clone()).await {
            Ok(engine) => engine,
            Err(err) => return materialization_error_response(format!("启动监听失败: {err:#}"), &err),
        }
    };

    let watch_disabled = engine.watch_disabled;
    if watch_disabled {
        match crate::gitlocal::resolve(&root).await {
            Ok(crate::gitlocal::GitStatus::Available(_)) => {
                tracing::warn!(
                    project = %cfg.name,
                    path = %root.display(),
                    "watch 已降级（超过平台安全上限），但本地是可用 git 仓库，放行——sync-now \
                     会走 git 基线路径，不依赖后台文件监听"
                );
            }
            Ok(crate::gitlocal::GitStatus::Unavailable | crate::gitlocal::GitStatus::Shallow) => {
                engine.stop().await;
                return protocol::err_response(format!(
                    "工程 {} 需要监听的目录数超过平台安全上限，且本地不是可用的 git 仓库——没有 \
                     git 基线路径兜底，watcher 是变更检测唯一手段，无法安全降级",
                    root.display()
                ));
            }
            Err(err) => {
                engine.stop().await;
                return protocol::err_response(format!("watch 已降级，但检查本地 git 状态失败，无法确认能否安全放行: {err:#}"));
            }
        }
    }

    // 换进 registry；配置变化时 `insert` 返回被换下的旧 WatchedProject（连同它的 manifest
    // 缓存一起作废——规则变了缓存必须失效，否则拿旧规则的账本比对新规则的现实，跟这次修的
    // 病同族），锁外停它。停旧在换新之后：旧 watcher 覆盖了"新 engine 起好之前"这段窗口。
    let old = registry.insert(root, WatchedProject { name: cfg.name, engine });
    drop(registry);
    if let Some(old) = old {
        old.engine.stop().await;
    }
    protocol::ok_response(serde_json::json!({"watchDisabled": watch_disabled}))
}

/// 版本门控的 remote manifest 获取（Priority 3）：先问 `manifest/version`（一个整数），
/// 与缓存里的 version 一致就复用缓存，省掉 3.65 MB 的全量传输；不一致 / 没缓存 / 缓存
/// key 对不上就拉全量并回填缓存。
///
/// **三个边界（team-lead 逐条点名，别跳过）**：
/// 1. 缓存 key 含 `project` + `rules_hash`（见 `ManifestCache`）——规则一变 manifest 会被
///    runner 重建，拿旧规则的缓存比对会造成假删除（跟 Priority 1 的 stale local 同一个病）。
/// 2. 缓存失效但 version 没变？另一个 client 对同一 project 推 changeset 会 `version += 1`
///    （runner `sync/changeset.rs` apply 末尾、`services/sync.rs` 重建都递增），所以 version
///    没变 ⇒ 远端账本没变 ⇒ 缓存有效。不存在"内容变了但 version 没变"的窗口。
/// 3. 首次同步 / 缓存损坏 / 反序列化失败 ⇒ 一律回退拉全量，绝不因为读不到缓存就跳过删除
///    检测（那等于把 d4ae336 修的 bug 又装回去，而且更隐蔽）。
async fn fetch_remote_manifest_cached(
    runner: &dyn RunnerTransport,
    project: &str,
    rules_hash: &str,
    _root: &Path,
    _watch_registry: &WatchRegistry,
) -> std::result::Result<forge_proto::generated::manifest_response::ManifestResponse, serde_json::Value> {
    // B1：取消 version 缓存短路——manifest.version 是同步操作版本号，不是内容身份。
    // 外部变更（构建改文件）不增 V，V 相等 ≠ 内容不变。先问 version 作为廉价前置校验
    // （workspace 不存在/规则不匹配时早失败），再无条件调 manifest() 实读。
    let _version = match runner.manifest_version(project, rules_hash).await {
        Ok(Ok(v)) => v.manifest_version,
        Ok(Err(rejected)) => return Err(protocol::err_response(format!("查询 runner manifest 版本被拒绝: {rejected}"))),
        Err(err) => return Err(protocol::err_response(format!("查询 runner manifest 版本失败: {err:#}"))),
    };

    // 每轮实读 R（runner 侧 rebuild_from_disk 发现新文件 + hash 实读），保证内容身份实时。
    let manifest = match runner.manifest(project, rules_hash).await {
        Ok(Ok(m)) => m,
        Ok(Err(rejected)) => return Err(protocol::err_response(format!("查询 runner manifest 被拒绝: {rejected}"))),
        Err(err) => return Err(protocol::err_response(format!("查询 runner manifest 失败: {err:#}"))),
    };
    Ok(manifest)
}

/// `sync-now { path, runnerId, httpUrl }` 的真正实现（阶段4第四片）——把 `WatchEngine`
/// 实时维护的本地 manifest 推平到指定 runner。**这不是"接一条已经跑通的老链路"**：
/// `phase1_slice.rs` 演示的是全量 tar 路径（`workspace-init → build_full_tar → runner.
/// full()`），从没有过 `get_manifest → diff → changeset` 这条序列打到真实 runner 上的
/// 先例——`sync::manifest::diff`/`sync::changeset::build`/`RunnerClient::manifest`/
/// `RunnerClient::changeset` 各自都有单测，但这是它们第一次被串成一条完整链路对真实
/// runner 验证（team-lead 确认过这个风险定性，验证时按"新链路"的严格度覆盖 create/
/// modify/delete 三种变化，不是只测一种）。
///
/// **序列**：`workspace-init`（`phase1_slice.rs` 里这一步在任何同步操作之前都会调，照抄）
/// → `manifest`（GET runner 当前状态）→ `sync::diff_manifest`（跟 `WatchEngine.manifest`
/// 的快照比）→ diff 为空就直接返回当前版本，不为空就 `sync::build_changeset` + `changeset`
/// 推送。
///
/// **明确没接的判断（team-lead 决策，不是这次漏做）**：`sync::should_use_full`（diff 占比
/// 超过阈值该退化成全量 tar）——这次目标是把 changeset 链路本身在真实 runner 上验证扎实，
/// 加一条"diff 过大退化成 full()"的分支会同时验证两条新路径，把风险面铺开而不是收紧；
/// 且这不是正确性问题，`build_changeset` 不会因为 diff 大就产出错误结果，只是那种场景下
/// 效率不是最优——记了 TODO，等 changeset 链路验证扎实之后再评估。
///
/// **找不到对应的 `WatchEngine` 是错误，不会自动补一次 `ensure-watch`**——docs 的调用
/// 顺序假设 CLI 先 `ensure-watch` 再 `sync-now`，悄悄兜底会掩盖"调用方没按约定顺序调"
/// 这个真实问题，交给上层自己决定要不要先补一次。
async fn sync_now(path: &str, runner_id: &str, http_url: &str, watch_registry: &WatchRegistry, device_token: Option<&str>, full_sync_threshold: f64) -> serde_json::Value {
    // runner_id 现在真的用上了：HttpRunnerTransport 的 runner_id() 需要它。
    // 【测试用可注入 project token】不在这里做任何文件 IO——`device_token`（名字是历史
    // 遗留，实际是 project token，决策 D）由 `server::run()`/`run_with_paths()` 在 daemon
    // 启动时从 cwd discover 工程解析一次、贯穿整个生命周期传下来（见
    // `resolve_device_token()` 的文档注释），这里只消费，测试可以直接注入假 token。
    // 决策 X（docs/design/16）：机器凭据（credentials.toml）已删——这个 None 的含义是
    // "daemon 启动目录不在已配置 token 的 forge 工程内"，不再是"本机未注册"。
    let Some(device_token) = device_token else {
        return protocol::err_response("daemon 启动目录不在已配置 token 的 forge 工程内，无法同步（sync 走 project token 鉴权，请检查工程 .forge/config.toml 的 token）");
    };

    let (root, base_cfg) = match resolve_project_root(path).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let cfg = if base_cfg.plugins.values().any(|p| p.enabled) {
        match crate::plugins::run_sync_plans_for_context(
            &root,
            &base_cfg,
            None,
            None,
            &base_cfg.tags,
            None,
        )
        .await
        {
            Ok(plan) => {
                for (plugin_name, note) in &plan.notes {
                    eprintln!("· [plugin:{plugin_name}] {note}");
                }
                plan.apply_to_project(&base_cfg)
            }
            Err(err) => {
                return protocol::err_response(format!(
                    "同步规划失败（sync.plan, exit={}）: {err:#}",
                    crate::cli::ExitCode::LocalActionFailed.as_i32()
                ));
            }
        }
    } else {
        base_cfg
    };
    // 提前算好，整个函数接下来会用到两次：watch_disabled 时的全量重扫（下面），以及
    // git-base 对齐后 `diff_via_git_status` 的 forge 排除过滤（#30，见该函数文档）——
    // 只解析一次 exclude 规则，不是两处各自重复解析一遍。
    let exclude = match cfg.sync.build_exclude_globset() {
        Ok(set) => set,
        Err(err) => return protocol::err_response(format!("解析 exclude 规则失败: {err:#}")),
    };
    let rules_hash = crate::sync::compute_rules_hash(&cfg.sync.exclude);

    // 拿"当前配置下可信的本地 manifest"。两种来源需要不同处理：
    // 1. 配置没变：直接复用 watcher 维护的 manifest（快路径，短锁 clone）。
    // 2. 配置变了：旧 engine 按旧 exclude 维护，其 manifest 已经不能代表"当前 exclude 下的
    //    本地状态"——若规则放开了一个旧排除路径，旧 manifest 没收录它，而 remote 已按新规则
    //    重建并收录，d4ae336 的 remote 对称删除会把它误判成 delete、真实删除 runner 文件。
    //    所以必须**按新配置换掉旧 engine**（不只是重扫一次 local——不换掉的话 watcher 永远
    //    按旧 exclude 过滤，每次 sync 都会重新触发这条慢路径）。用无缝重建（triage 方案），
    //    见 `start_replacement_engine`。
    //
    //    「配置快照泛化」：比的是整份 `ProjectSyncConfig`（`PartialEq`），不是某个字段的 hash，
    //    将来加字段自动进入比较（§㊽）。
    //
    // 重建不在持 registry 锁的状态下做（`start` 对 acme-app 这种 4312 目录的工程要几十秒，
    // 长期占锁会卡住其它工程的 status/ensure-watch）：短锁判断，锁外无缝重建 + final rescan，
    // 再短锁换进 registry、锁外停旧。旧 engine 在重建期间**始终留在 registry 里**——这是
    // 无缝相对"先 remove 再 start"的改进：并发 sync-now 不会看到"未 ensure-watch"的中间态。
    // 换进时旧 WatchedProject 整体被替换（规则变了）。
    let (local, watch_disabled, restarted, needs_rescan, epoch_before, instance_ptr) = {
        let config_changed = {
            let registry = watch_registry.lock().await;
            match registry.get(&root) {
                Some(project) => project.engine.sync_config != cfg.sync,
                None => return protocol::err_response(format!("工程 {} 还没有被 ensure-watch，无法同步", root.display())),
            }
        };
        if !config_changed {
            // 快路径：短锁 clone 一份 manifest 快照，不持锁跨 `.await`。同时拿到
            // 【生产漏传缺陷止血方案第②层】判断"这份快照可不可信"要用的三样东西：
            // `needs_full_rescan()`（现在是不是已知不可信）、当前失效 epoch（等会
            // 重扫完要拿回来做"稳定对账"）、`instance_ptr()`（写回 cache 前确认
            // 这段时间里 registry 里的 engine 没有被并发换成另一个实例）。
            let registry = watch_registry.lock().await;
            let project = registry.get(&root).expect("上面刚确认存在");
            (
                project.engine.manifest.lock().expect("manifest 锁中毒").clone(),
                project.engine.watch_disabled,
                false,
                project.engine.needs_full_rescan(),
                project.engine.current_invalidation_epoch(),
                project.engine.instance_ptr() as usize,
            )
        } else {
            // 慢路径：无缝重建（旧 engine 保持运行 + final rescan）。`start_replacement_
            // engine` 内部的 final rescan 已经是一份全新、可信的快照（新引擎的两个 epoch
            // 都还是初始值 0），不需要再走下面的"重扫+对账"分支——但仍然读一遍
            // `needs_full_rescan()`/`current_invalidation_epoch()`/`instance_ptr()`，
            // 不对"新引擎一定处于稳定态"这件事本身做假设。
            let engine = match start_replacement_engine(&root, &cfg.sync).await {
                Ok(engine) => engine,
                Err(resp) => return resp,
            };
            let local = engine.manifest.lock().expect("manifest 锁中毒").clone();
            let watch_disabled = engine.watch_disabled;
            let needs_rescan = engine.needs_full_rescan();
            let epoch_before = engine.current_invalidation_epoch();
            let instance_ptr = engine.instance_ptr() as usize;
            let old = {
                let mut registry = watch_registry.lock().await;
                registry.insert(root.clone(), WatchedProject { name: cfg.name.clone(), engine })
            };
            if let Some(old) = old {
                old.engine.stop().await;
            }
            (local, watch_disabled, true, needs_rescan, epoch_before, instance_ptr)
        }
    };

    // 只有两种情况不能直接信上面拿到的 manifest：
    //
    // 1. watch_disabled 且**不是这次重启**得到的——它只是 ensure-watch 时刻（可能很久
    //    以前）的静态快照，之后没有任何 watcher 维护它，期间的文件变化它一概不知。
    // 2. 【生产漏传缺陷止血方案第②层，2026-09-08】`needs_full_rescan()` 为真——目录
    //    Create 事件已经被检测到，但从"入队"到"补注册真正完成"这段窗口（实测可以
    //    超过 10 秒）期间新建的文件，notify 从源头上就不会产生事件；这段窗口结束之前，
    //    缓存的 manifest 不能代表磁盘真实状态。
    //
    // 两种情况都用同一个 `build_fresh_local_snapshot` 重扫，使 local 与
    // `diff_via_git_status` 的过滤规则在同一个 sync-now 内字节级一致。重建路径
    // （`restarted`）不需要走这里的任何一支：`start_replacement_engine` 已经做过
    // final rescan，local 就是"此刻按新 exclude"的干净快照。
    //
    // 【生产漏传缺陷止血方案第⑥层，2026-09-08，ab-reviewer 对抗测试发现】这里顺带记录
    // `local` 在这一步结束时是不是已经是一份"刚从磁盘现取"的快照——非 git 分支（下面）
    // 需要这个信息：它没有 git status 那样一个独立于 notify 的真相源，如果这里没有触发
    // 任何一支重扫，"是否可信"完全押在 epoch 机制上；而 epoch 机制的检测范围**只覆盖
    // 目录 Create**（`build_event_handler` 只在 `is_dir()` 时才 invalidate），对"文件
    // 直接建在一个已经注册好的目录里、notify 却把这次事件彻底丢了"（inotify 队列溢出、
    // OS 合并丢弃，真实已知行为）完全没有感知——`manifest_invalidation_epoch` 恒等于
    // `reconciled_manifest_epoch`，`needs_full_rescan()` 恒为 false，缓存的 manifest 会
    // 无限期地跟磁盘状态分叉且没有任何信号。用测试实锤过（见
    // `sync_now_finds_a_file_notify_silently_dropped_on_an_already_registered_directory`：
    // 直接在已注册的工程根目录下新建文件、不碰 epoch，`sync_now` 返回成功但漏传了它）。
    //
    // 三个分支覆盖穷举（`restarted`/`watch_disabled && !restarted`/`!restarted &&
    // needs_rescan` 互斥，见上面 if/else if/else 的条件），任一为真都意味着下面这段
    // `local` 出自刚刚的一次真实磁盘重扫，不是复用的缓存——`restarted || watch_disabled
    // || needs_rescan` 这个析取式等价于三个分支条件的并集（`restarted` 单独已覆盖第一个
    // 分支；`watch_disabled`/`needs_rescan` 不需要重复写 `&& !restarted`，因为 `restarted`
    // 已经在析取式里单独占了一位，重复条件不影响真值）。
    let has_external_materialization = !local.materialization.external_links.is_empty();
    let local_is_fresh = restarted || watch_disabled || needs_rescan || has_external_materialization;
    let local = if has_external_materialization && !restarted {
        match build_fresh_local_snapshot(&root, exclude.clone(), cfg.sync.max_materialized_bytes, &cfg.name, "external_materialization").await {
            Ok(fresh) => fresh,
            Err(resp) => return resp,
        }
    } else if watch_disabled && !restarted {
        match build_fresh_local_snapshot(&root, exclude.clone(), cfg.sync.max_materialized_bytes, &cfg.name, "watch_disabled").await {
            Ok(fresh) => fresh,
            Err(resp) => return resp,
        }
    } else if !restarted && needs_rescan {
        let fresh = match build_fresh_local_snapshot(&root, exclude.clone(), cfg.sync.max_materialized_bytes, &cfg.name, "manifest_invalidation").await {
            Ok(fresh) => fresh,
            Err(resp) => return resp,
        };
        // 稳定对账：只有重扫**前后** `manifest_invalidation_epoch` 没有变化，这份快照
        // 才可信——才能写回 cache（顺带推进 `reconciled_manifest_epoch`，恢复下次
        // sync 的快路径）。不稳定（扫描期间又发生了新的目录 Create）时，**不清除失效
        // 状态、不把这份快照当可信结果写回**，直接给这次 sync_now 调用返回一个明确
        // 错误，要求用户重试——不自动无限重试，也不用一个猜出来的超时去赌"这次总该
        // 扫完了"（`ab-reviewer` 方案原话）。
        let registry = watch_registry.lock().await;
        match registry.get(&root) {
            Some(project) if project.engine.instance_ptr() as usize == instance_ptr => {
                if project.engine.reconcile_if_stable(epoch_before) {
                    *project.engine.manifest.lock().expect("manifest 锁中毒") = fresh.clone();
                    fresh
                } else {
                    // 【生产漏传缺陷止血方案第⑤层】"重扫期间又失效了"必须带上 reason +
                    // before/after 这两个具体 epoch 值——不只是一句"请重试"，排障时要能
                    // 直接看出这不是偶发抖动而是持续处于失效状态（比如同一对 epoch 反复
                    // 出现在日志里）。
                    let epoch_after = project.engine.current_invalidation_epoch();
                    drop(registry);
                    tracing::warn!(
                        project = %cfg.name,
                        root = %root.display(),
                        reason = "manifest_invalidation",
                        epoch_before,
                        epoch_after,
                        "全量重扫期间发生了新的失效，拒绝把这份快照当可信结果使用"
                    );
                    // fresh scan 因 epoch 在扫描期间变化已被判定为不可信；它描述的物化事实本身
                    // 可能是真的，但 daemon IPC 没有 partial report 标记，附上它会让调用方把“至少
                    // 观察到 N 个”误读成“总共 N 个”。为什么是“不附”而不是“附一份带说明的”：
                    // 这个字段目前没有任何消费方。没有消费方时，可逆的那一边是“不附”——将来有
                    // 消费方了再按实际需要设计（比如加 partial 标记）；如果先附上、以后发现被误读
                    // 成完整总数，消费方可能已经依赖它，拿掉的代价更高。（2026-09-10：此处曾在
                    // “附/不附”之间反复四次，结论定在不附。理由不是“报告本身是假的”
                    // ——它描述的是扫描期间已观察到的事实——而是：① 这个字段今天没有任何消费方，
                    // 没有消费方时可逆的那一边是不附；② 误读是静默的，缺失是可见的，本仓库的统领纪律选后者。
                    // 反复四次全部源于 team-lead 的指令与实现周期交错，不是这段代码本身有歧义。）
                    return protocol::err_response(format!(
                        "文件树在重建本地快照期间又发生了变化（新增目录），请重试同步（reason=manifest_invalidation, epoch {epoch_before}→{epoch_after}）"
                    ));
                }
            }
            // engine 实例已经变了（并发的配置重建换掉了它）——这份快照对不上现在
            // registry 里的引擎，不写回它的 cache（那会用一份可能按不同 exclude 扫出来
            // 的内容覆盖新引擎自己维护的状态），但它仍然是磁盘在扫描那一刻的真实状态，
            // 可以继续用于**这一次** sync_now 调用。
            _ => fresh,
        }
    } else {
        local
    };

    let mut materialization = local.materialization.clone();
    let response = async {
        let runner = crate::api::HttpRunnerTransport::new(http_url.to_string(), runner_id.to_string(), device_token.to_string(), None);

    let init_req = match serde_json::from_value::<forge_proto::generated::workspace_init_request::WorkspaceInitRequest>(
        serde_json::json!({"syncRules": {"exclude": cfg.sync.exclude}, "syncRulesHash": rules_hash}),
    ) {
        Ok(req) => req,
        Err(err) => return protocol::err_response(format!("构造 workspace-init 请求失败: {err}")),
    };
    match runner.workspace_init(&cfg.name, init_req).await {
        Ok(Ok(_)) => {}
        Ok(Err(rejected)) => return protocol::err_response(format!("workspace-init 被拒绝: {rejected}")),
        Err(err) => return protocol::err_response(format!("workspace-init 请求失败: {err:#}")),
    }

    match crate::gitlocal::resolve(&root).await {
        Ok(crate::gitlocal::GitStatus::Available(_)) => {
            // docs/design/48 §4.1.2：启用插件时在 `sync_via_git` 推送任何 git 对象前强审
            // 最新本地工作树 + git HEAD 跟踪文件集合，杜绝 daemon 旁路泄漏敏感文件。
            if cfg.plugins.values().any(|p| p.enabled) {
                let pre_git_local = if local_is_fresh {
                    local.clone()
                } else {
                    match build_fresh_local_snapshot(&root, exclude.clone(), cfg.sync.max_materialized_bytes, &cfg.name, "sync_audit_pre_git").await {
                        Ok(fresh) => {
                            materialization = fresh.materialization.clone();
                            fresh
                        }
                        Err(resp) => return resp,
                    }
                };
                if let Err(resp) = run_daemon_sync_audit(&root, &cfg, &pre_git_local, true).await {
                    return resp;
                }
            }
            match crate::gitlocal::sync_via_git(&runner, &cfg.name, &rules_hash, &root, None).await {
                Ok(crate::gitlocal::GitSyncOutcome::Aligned { manifest_version }) => {
                    let local = match build_fresh_local_snapshot(&root, exclude.clone(), cfg.sync.max_materialized_bytes, &cfg.name, "git_base_effective_source_plan").await {
                        Ok(fresh) => fresh,
                        Err(resp) => return resp,
                    };
                    materialization = local.materialization.clone();
                    if let Err(resp) = run_daemon_sync_audit(&root, &cfg, &local, false).await {
                        return resp;
                    }
                    let remote = match fetch_remote_manifest_cached(&runner, &cfg.name, &rules_hash, &root, watch_registry).await {
                        Ok(m) => m,
                        Err(resp) => return resp,
                    };
                    let diff = crate::sync::diff_manifest(&local, &remote);
                    if crate::sync::should_use_full(&diff, &local, &remote, full_sync_threshold)
                        || crate::sync::requires_full_staging(&local, &remote)
                    {
                        return push_full_tar(&runner, &cfg, &rules_hash, &root, &local, &exclude, cfg.sync.max_materialized_bytes).await;
                    }
                    let ctx = ChangesetPushCtx {
                        runner: &runner,
                        project_cfg: &cfg,
                        rules_hash: &rules_hash,
                        root: &root,
                        local: &local,
                        exclude: &exclude,
                        max_materialized_bytes: cfg.sync.max_materialized_bytes,
                        remote: &remote,
                    };
                    return push_changeset_diff(ctx, &diff, manifest_version).await;
                }
                Ok(crate::gitlocal::GitSyncOutcome::FallBackToFullTar { reason }) => {
                    tracing::warn!(project = %cfg.name, reason, "git 层放弃，走全量 tar 兜底（#106）");
                    let local = match build_fresh_local_snapshot(&root, exclude.clone(), cfg.sync.max_materialized_bytes, &cfg.name, "git_fallback_effective_source_plan").await {
                        Ok(fresh) => fresh,
                        Err(resp) => return resp,
                    };
                    materialization = local.materialization.clone();
                    if let Err(resp) = run_daemon_sync_audit(&root, &cfg, &local, false).await {
                        return resp;
                    }
                    return push_full_tar(&runner, &cfg, &rules_hash, &root, &local, &exclude, cfg.sync.max_materialized_bytes).await;
                }
                Ok(crate::gitlocal::GitSyncOutcome::NotApplicable { reason }) => {
                    tracing::info!(project = %cfg.name, reason, "git 加速不适用，走正常 manifest reconciliation");
                }
                Err(err) => return protocol::err_response(format!("git 基线同步失败: {err:#}")),
            }
        }
        Ok(crate::gitlocal::GitStatus::Unavailable | crate::gitlocal::GitStatus::Shallow) => {}
        Err(err) => return protocol::err_response(format!("检查本地 git 状态失败: {err:#}")),
    }

    let local = if local_is_fresh {
        local
    } else {
        match build_fresh_local_snapshot(&root, exclude.clone(), cfg.sync.max_materialized_bytes, &cfg.name, "non_git_no_independent_truth_source").await {
            Ok(fresh) => {
                materialization = fresh.materialization.clone();
                fresh
            }
            Err(resp) => return resp,
        }
    };
    if let Err(resp) = run_daemon_sync_audit(&root, &cfg, &local, false).await {
        return resp;
    }

    let remote = match fetch_remote_manifest_cached(&runner, &cfg.name, &rules_hash, &root, watch_registry).await {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let diff = crate::sync::diff_manifest(&local, &remote);
    let requires_full = crate::sync::requires_full_staging(&local, &remote);
    if crate::sync::should_use_full(&diff, &local, &remote, full_sync_threshold) || requires_full {
        return push_full_tar(&runner, &cfg, &rules_hash, &root, &local, &exclude, cfg.sync.max_materialized_bytes).await;
    }
    let ctx = ChangesetPushCtx {
        runner: &runner,
        project_cfg: &cfg,
        rules_hash: &rules_hash,
        root: &root,
        local: &local,
        exclude: &exclude,
        max_materialized_bytes: cfg.sync.max_materialized_bytes,
        remote: &remote,
    };
        push_changeset_diff(ctx, &diff, remote.manifest_version).await
    }
    .await;
    protocol::attach_materialization_to_error_response(response, &materialization)
}

async fn run_daemon_sync_audit(
    root: &Path,
    project_cfg: &crate::config::ProjectConfig,
    local: &crate::sync::LocalManifest,
    include_git_head: bool,
) -> std::result::Result<(), serde_json::Value> {
    if !project_cfg.plugins.values().any(|p| p.enabled) {
        return Ok(());
    }
    let git_tracked = if include_git_head {
        match crate::plugins::collect_git_head_tracked_paths(root).await {
            Ok(paths) => paths,
            Err(err) => {
                return Err(protocol::err_response_with_materialization(
                    format!("收集 git HEAD 跟踪文件清单失败: {err:#}"),
                    &local.materialization,
                ));
            }
        }
    } else {
        Vec::new()
    };
    if let Err(err) = crate::plugins::run_sync_audits_for_manifest(
        root,
        project_cfg,
        local,
        &git_tracked,
        None,
        None,
        None,
    )
    .await
    {
        return Err(protocol::err_response_with_materialization(
            format!("{err:#}"),
            &local.materialization,
        ));
    }
    Ok(())
}

/// `push_changeset_diff` 的固定上下文——跟 forge-runner `exec/mod.rs::ExecEnv` 同一个
///理由：纯粹是为了不让参数表超过 clippy 的 7 个上限，不是这几个字段之间有什么天然的
/// 内聚关系。`diff`/`manifest_version` 不放进来，是因为它们在两条调用路径（git 基线
/// 对齐后 / manifest-diff 兜底）里的值不一样，是这个函数真正的"入参"，其余字段两条
/// 路径都传的是同一份东西，更适合打包。
struct ChangesetPushCtx<'a> {
    runner: &'a dyn crate::network::transport::RunnerTransport,
    project_cfg: &'a crate::config::ProjectConfig,
    rules_hash: &'a str,
    root: &'a Path,
    local: &'a crate::sync::LocalManifest,
    exclude: &'a globset::GlobSet,
    max_materialized_bytes: u64,
    remote: &'a forge_proto::generated::manifest_response::ManifestResponse,
}

/// `sync_now` 的 git 基线路径和 manifest-diff 兜底路径最终都要做同一件事："给定一份
/// `ManifestDiff`，构造 changeset 并推送"——拆出来是为了不让两条路径各自维护一份几乎
/// 一样的 `build_changeset`/`runner.changeset` 调用代码（那种重复迟早会在只改了一处之后
/// 悄悄分叉）。`pushedFiles` 用 `diff.total_changed()`（`upserts.len() + deletes.len()`），
/// 不是只数 `upserts`——真实跑通时发现的问题，见下面 git 历史，这里延续同一个结论。
async fn push_changeset_diff(ctx: ChangesetPushCtx<'_>, diff: &crate::sync::ManifestDiff, manifest_version: u64) -> serde_json::Value {
    let ChangesetPushCtx {
        runner,
        project_cfg,
        rules_hash,
        root,
        local,
        exclude,
        max_materialized_bytes,
        remote,
    } = ctx;
    let project = project_cfg.name.as_str();
    let mut active_diff = diff.clone();
    let mut refreshed: Option<crate::sync::LocalManifest> = None;
    let build = loop {
        let active_local = refreshed.as_ref().unwrap_or(local);
        if active_diff.is_empty() {
            return protocol::ok_response(protocol::SyncNowResponse {
                manifest_version,
                pushed_files: 0,
                materialization: active_local.materialization.clone(),
            });
        }
        match crate::sync::build_changeset(root, active_local, &active_diff, manifest_version) {
            Ok(build) => break build,
            Err(err) if is_source_changed(&err) && refreshed.is_none() => {
                let next = match crate::sync::build_local_with_materialization(root, exclude, max_materialized_bytes) {
                    Ok(next) => next,
                    Err(err) => return materialization_error_response(format!("重新规划有效源码失败: {err:#}"), &err),
                };
                if let Err(resp) = run_daemon_sync_audit(root, project_cfg, &next, false).await {
                    return resp;
                }
                // 成套刷新：新 L 对同一个 R 重新做完整 L∪R 对账。
                active_diff = crate::sync::diff_manifest(&next, remote);
                refreshed = Some(next);
            }
            Err(err) => return protocol::err_response_with_materialization(format!("构造 changeset 失败: {err:#}"), &active_local.materialization),
        }
    };
    let active_local = refreshed.as_ref().unwrap_or(local);
    let body = match runner.kind() {
        crate::network::transport::TransportKind::Http => crate::network::transport::BodySource::file(
            build.tar_spool.path().to_path_buf(),
            build.tar_len,
        ),
        crate::network::transport::TransportKind::Iroh => crate::network::transport::BodySource::file(
            build.body_spool.path().to_path_buf(),
            build.body_len,
        ),
    };
    match runner.changeset(project, rules_hash, build.meta, body).await {
        Ok(Ok(resp)) => protocol::ok_response(protocol::SyncNowResponse {
            manifest_version: resp.manifest_version,
            pushed_files: active_diff.total_changed(),
            materialization: active_local.materialization.clone(),
        }),
        Ok(Err(rejected)) => protocol::err_response_with_materialization(format!("上传 changeset 被拒绝: {rejected}"), &active_local.materialization),
        Err(err) => protocol::err_response_with_materialization(format!("上传 changeset 失败: {err:#}"), &active_local.materialization),
    }
}

/// #102：diff 占比超阈值时的全量 tar 路径——`build_full_tar` 是同步阻塞的（WalkDir + 逐
/// 文件 stat），用 `spawn_blocking` 不占用 async worker 线程（跟 watch 降级重扫同一个模式）。
/// `pushed_files` 用 tar 实际打入的 entry 数（`FullTarBuild.entry_count`），不是 manifest 条目
/// 数——两者在「本地有新建文件但 manifest 还没收敛」时会差 1，如实报实际传了的文件数。
async fn push_full_tar(
    runner: &dyn crate::network::transport::RunnerTransport,
    project_cfg: &crate::config::ProjectConfig,
    rules_hash: &str,
    root: &Path,
    local: &crate::sync::LocalManifest,
    exclude: &globset::GlobSet,
    max_materialized_bytes: u64,
) -> serde_json::Value {
    let project = project_cfg.name.as_str();
    let (tar, active_local, replanned) = match tokio::task::spawn_blocking({
        let root = root.to_path_buf();
        let local = local.clone();
        let exclude = exclude.clone();
        move || crate::sync::orchestrate::build_full_tar_with_replan_flag(&root, &exclude, max_materialized_bytes, &local)
    })
    .await
    {
        Ok(Ok(result)) => result,
        Ok(Err(err)) => {
            let report = materialization_report_from_error(&err).unwrap_or_else(|| local.materialization.clone());
            return protocol::err_response_with_materialization(format!("构造全量 tar 失败: {err:#}"), &report);
        }
        Err(err) => return protocol::err_response_with_materialization(format!("构造全量 tar 任务 panic: {err}"), &local.materialization),
    };
    if replanned
        && let Err(resp) = run_daemon_sync_audit(root, project_cfg, &active_local, false).await
    {
        return resp;
    }
    let pushed_files = tar.entry_count as usize;
    match runner.full(
        project,
        rules_hash,
        crate::network::transport::BodySource::file(tar.spool.path().to_path_buf(), tar.len),
        crate::network::transport::ContentEncoding::Identity,
    ).await {
        Ok(Ok(resp)) => protocol::ok_response(protocol::SyncNowResponse {
            manifest_version: resp.manifest_version,
            pushed_files,
            materialization: active_local.materialization.clone(),
        }),
        Ok(Err(rejected)) => protocol::err_response_with_materialization(format!("上传全量 tar 被拒绝: {rejected}"), &active_local.materialization),
        Err(err) => protocol::err_response_with_materialization(format!("上传全量 tar 失败: {err:#}"), &active_local.materialization),
    }
}

/// 供 `client::connect_and_send`/测试复用的最小化"发一条、收一条"辅助函数——不属于服务端
/// 逻辑本身，放在这里是因为它跟 `handle_connection` 共享"newline-delimited JSON"这个线上
/// 格式的具体读写细节，两边不小心走出两套不一致的分帧逻辑的风险最小。
///
/// **泛型在字节流上而不是写死 `IpcStream`**：这是唯一同时被三个东西用到的分帧实现
/// ——服务端 accept 出来的 `IpcStream`、`daemon/client.rs` 的连接、以及测试里的假 daemon
/// （可能是一条 `tokio::io::DuplexStream` 之类的任意字节流）。分帧逻辑跟"这字节从哪来"
/// 无关，把它绑到某个具体传输类型上只会逼出第二份实现。
pub(crate) async fn send_and_receive<S>(
    stream: &mut S,
    envelope: &RequestEnvelope,
) -> Result<serde_json::Value>
where
    S: AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let mut line = serde_json::to_string(envelope).context("请求序列化失败")?;
    line.push('\n');
    stream.write_all(line.as_bytes()).await.context("发送请求失败")?;
    stream.flush().await.context("flush 请求失败")?;

    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = tokio::io::AsyncReadExt::read(stream, &mut byte).await.context("读取响应失败")?;
        if n == 0 {
            anyhow::bail!("daemon 未返回响应（连接被提前关闭）");
        }
        if byte[0] == b'\n' {
            break;
        }
        buf.push(byte[0]);
    }
    let mut value: serde_json::Value =
        serde_json::from_slice(&buf).context("响应体不是合法 JSON")?;
    // 🔴 **一个地方翻译，N 条命令都受益**：本机 daemon 比 CLI 旧时，它会回一句 serde 原文
    // （`{"ok":false,"error":"请求解析失败: unknown variant …"}`）。放在这里 = 新命令默认就有；
    // 放在各调用点 = 靠下一个人记得。判据与"为什么只能靠文本"见 `protocol::version_skew_hint`。
    protocol::translate_version_skew(&mut value);
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::super::test_support::short_temp_dir;
    use super::*;
    use crate::api::test_support::spawn as spawn_fake_runner;
    use axum::extract::Multipart;
    use axum::response::IntoResponse;
    use axum::routing::{get, post, put};
    use axum::{Json, Router};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_paths(name: &str) -> (PathBuf, PathBuf) {
        let dir = short_temp_dir(name);
        (dir.join("d.sock"), dir.join("d.lock"))
    }

    /// 【生产漏传缺陷止血方案，验收要求】按 `project_name` 计数"走过
    /// `build_fresh_local_snapshot`（强制全量重扫）多少次"——测试并行跑在同一个进程里，
    /// 全局计数会被其它测试的合法重扫污染，按 project_name 隔离（本文件每条测试都用
    /// 不同的 project_name，天然隔离，不需要额外加锁保护"同一个 key 被并发写"）。
    fn fresh_snapshot_scan_counts() -> &'static std::sync::Mutex<HashMap<String, usize>> {
        static COUNTS: std::sync::OnceLock<std::sync::Mutex<HashMap<String, usize>>> = std::sync::OnceLock::new();
        COUNTS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
    }

    pub(super) fn record_fresh_snapshot_scan(project_name: &str) {
        *fresh_snapshot_scan_counts().lock().expect("锁中毒").entry(project_name.to_string()).or_insert(0) += 1;
    }

    fn fresh_snapshot_epoch_hooks() -> &'static std::sync::Mutex<HashMap<String, Arc<std::sync::atomic::AtomicU64>>> {
        static HOOKS: std::sync::OnceLock<std::sync::Mutex<HashMap<String, Arc<std::sync::atomic::AtomicU64>>>> = std::sync::OnceLock::new();
        HOOKS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
    }

    // 【unix-only，跟随唯一的使用者】这两个钩子只被 `sync_now_omits_untrusted_fresh_
    // materialization_report_on_reconcile_race`（`#[cfg(unix)]`，它要造真实符号链接）使用。
    // 标上 cfg 是为了不让 Windows 上留一条"定义了没人用"的警告——那种警告会训练人忽略警告。
    #[cfg(unix)]
    fn set_fresh_snapshot_epoch_hook(project_name: &str, epoch: Arc<std::sync::atomic::AtomicU64>) {
        fresh_snapshot_epoch_hooks()
            .lock()
            .expect("锁中毒")
            .insert(project_name.to_string(), epoch);
    }

    // 【unix-only，跟随唯一的使用者】这两个钩子只被 `sync_now_omits_untrusted_fresh_
    // materialization_report_on_reconcile_race`（`#[cfg(unix)]`，它要造真实符号链接）使用。
    // 标上 cfg 是为了不让 Windows 上留一条"定义了没人用"的警告——那种警告会训练人忽略警告。
    #[cfg(unix)]
    fn clear_fresh_snapshot_epoch_hook(project_name: &str) {
        fresh_snapshot_epoch_hooks().lock().expect("锁中毒").remove(project_name);
    }

    pub(super) fn invalidate_after_fresh_snapshot_for_test(project_name: &str) {
        let epoch = fresh_snapshot_epoch_hooks()
            .lock()
            .expect("锁中毒")
            .get(project_name)
            .cloned();
        if let Some(epoch) = epoch {
            epoch.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn fresh_snapshot_scan_count(project_name: &str) -> usize {
        fresh_snapshot_scan_counts().lock().expect("锁中毒").get(project_name).copied().unwrap_or(0)
    }

    /// 真实的 `.forge/config.toml` 工程目录——`ensure-watch` 这一片起是真逻辑，测试要给
    /// 它一个真的能被 `ProjectConfig::discover` 找到、`WatchEngine::start` 能真的扫描的
    /// 目录，不能再用 `"/tmp/proj"` 这种字面上不存在的占位路径。
    fn temp_project_dir(name: &str, project_name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("forge-client-test-daemon-server-project-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".forge")).unwrap();
        std::fs::write(dir.join(".forge/config.toml"), format!("name = \"{project_name}\"\n")).unwrap();
        dir
    }

    #[test]
    fn materialization_error_response_omits_report_when_error_has_no_plan_report() {
        let response = materialization_error_response("配置错误".to_string(), &anyhow::anyhow!("配置错误"));
        assert_eq!(response["ok"], false);
        assert_eq!(response["error"], "配置错误");
        assert!(response.get("materialization").is_none(), "没有有效源码计划时不能伪造空报告: {response}");
    }

    /// 没有任何工程被监听时，`status`/`debug-state` 应该如实展示空——这不是"查询失败"，
    /// 跟 `forge status` 的"如实分层展示"是同一条原则。
    #[tokio::test]
    async fn status_and_debug_state_report_empty_when_nothing_is_watched() {
        let (sock_path, lock_path) = temp_paths("empty-state");
        let sock_path_for_server = sock_path.clone();
        let lock_path_for_server = lock_path.clone();
        let server = tokio::spawn(async move { run_with_paths(&sock_path_for_server, &lock_path_for_server, 7997, None, 0.4).await });

        wait_for_socket(&sock_path).await;
        let mut stream = connect(&sock_path).await.expect("连接应该成功");

        let status = send_and_receive(&mut stream, &RequestEnvelope::new(Request::Status)).await.expect("status 请求不应失败");
        assert_eq!(status["ok"], true);
        assert_eq!(status["watching"], serde_json::json!([]));
        assert_eq!(status["proxy"]["enabled"], false);

        let debug = send_and_receive(&mut stream, &RequestEnvelope::new(Request::DebugState)).await.expect("debug-state 请求不应失败");
        assert_eq!(debug["ok"], true);
        assert_eq!(debug["watches"], serde_json::json!([]));
        assert_eq!(debug["jobs"], serde_json::json!([]));
        assert_eq!(debug["proxy"]["allowlist"], serde_json::json!([]));

        drop(stream);
        let stop_result = stop_and_join(&sock_path, server).await;
        assert_eq!(stop_result, RunOutcome::Stopped);
    }

    /// docs 验证标准之一：真实起 daemon，`ensure-watch` 一个真实工程，`status` 应该看到
    /// 一条对应记录，字段（`project`/`path`/`entryCount`）跟这个工程的真实状态对应。
    #[tokio::test(flavor = "multi_thread")]
    async fn ensure_watch_registers_a_real_project_and_status_reports_it() {
        let (sock_path, lock_path) = temp_paths("ensure-watch-real");
        let project_root = temp_project_dir("ensure-watch-real", "demo-project");
        std::fs::write(project_root.join("a.txt"), b"hello").unwrap();
        let sock_path_for_server = sock_path.clone();
        let lock_path_for_server = lock_path.clone();
        let server = tokio::spawn(async move { run_with_paths(&sock_path_for_server, &lock_path_for_server, 7997, None, 0.4).await });

        wait_for_socket(&sock_path).await;
        let mut stream = connect(&sock_path).await.expect("连接应该成功");

        let ensure = send_and_receive(&mut stream, &RequestEnvelope::new(Request::EnsureWatch { path: project_root.display().to_string() })).await.expect("ensure-watch 请求不应失败");
        assert_eq!(ensure["ok"], true, "响应: {ensure}");

        let status = send_and_receive(&mut stream, &RequestEnvelope::new(Request::Status)).await.expect("status 请求不应失败");
        let watching = status["watching"].as_array().expect("watching 应该是数组");
        assert_eq!(watching.len(), 1, "应该恰好有一条监听记录: {watching:?}");
        assert_eq!(watching[0]["project"], "demo-project");
        // `.forge/config.toml` 是根级控制文件，保持既有同步契约；`.forge` 的运行期子目录
        // 才是强制排除对象。
        assert_eq!(watching[0]["entryCount"], 2, "初始扫描应该收录 .forge/config.toml 和 a.txt");
        assert_eq!(watching[0]["dirtyFullRescan"], false);
        assert!(watching[0]["path"].as_str().unwrap().ends_with(project_root.file_name().unwrap().to_str().unwrap()), "path 字段应该指向真实工程根: {watching:?}");

        drop(stream);
        stop_and_join(&sock_path, server).await;
        let _ = std::fs::remove_dir_all(&project_root);
    }

    /// 验证标准之一：在被监听的工程里创建文件，`entryCount` 应该体现出来（容忍 200ms
    /// 静默期的延迟——这里用轮询，不是断言"立刻生效"）。
    #[tokio::test(flavor = "multi_thread")]
    async fn entry_count_reflects_a_file_created_after_ensure_watch() {
        let (sock_path, lock_path) = temp_paths("entry-count-live");
        let project_root = temp_project_dir("entry-count-live", "live-project");
        let sock_path_for_server = sock_path.clone();
        let lock_path_for_server = lock_path.clone();
        let server = tokio::spawn(async move { run_with_paths(&sock_path_for_server, &lock_path_for_server, 7997, None, 0.4).await });

        wait_for_socket(&sock_path).await;
        let mut stream = connect(&sock_path).await.expect("连接应该成功");
        let ensure = send_and_receive(
            &mut stream,
            &RequestEnvelope::new(Request::EnsureWatch {
                path: project_root.display().to_string(),
            }),
        )
        .await
        .expect("ensure-watch 请求不应失败");
        assert_eq!(ensure["ok"], true);

        // `.forge/config.toml` 是根级控制文件，初始值应为 1；新文件后必须变为 2。若运行期
        // 子目录漏进来，这里的“初始值”会变大，测试不会把它误当作新文件事件。
        let initial = send_and_receive(&mut stream, &RequestEnvelope::new(Request::Status)).await.expect("status 请求不应失败");
        assert_eq!(initial["watching"][0]["entryCount"], 1, "创建 new-file.txt 前应该只有 .forge/config.toml");

        std::fs::write(project_root.join("new-file.txt"), b"new").unwrap();

        let mut last_count = -1i64;
        for _ in 0..50 {
            let status = send_and_receive(&mut stream, &RequestEnvelope::new(Request::Status)).await.expect("status 请求不应失败");
            last_count = status["watching"][0]["entryCount"].as_i64().unwrap_or(-1);
            if last_count == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(last_count, 2, "新建文件之后 entryCount 应该从 1 变成 2");

        drop(stream);
        stop_and_join(&sock_path, server).await;
        let _ = std::fs::remove_dir_all(&project_root);
    }

    /// 幂等：对同一个工程连续 `ensure-watch` 两次，`status` 里应该还是只有一条记录，不是
    /// 两条——重复调用不该悄悄起第二个 `WatchEngine`（旧的会变成没人持有引用的孤儿）。
    #[tokio::test(flavor = "multi_thread")]
    async fn ensure_watch_is_idempotent_for_the_same_project() {
        let (sock_path, lock_path) = temp_paths("idempotent");
        let project_root = temp_project_dir("idempotent", "idempotent-project");
        let sock_path_for_server = sock_path.clone();
        let lock_path_for_server = lock_path.clone();
        let server = tokio::spawn(async move { run_with_paths(&sock_path_for_server, &lock_path_for_server, 7997, None, 0.4).await });

        wait_for_socket(&sock_path).await;
        let mut stream = connect(&sock_path).await.expect("连接应该成功");

        for _ in 0..2 {
            let ensure = send_and_receive(&mut stream, &RequestEnvelope::new(Request::EnsureWatch { path: project_root.display().to_string() })).await.expect("ensure-watch 请求不应失败");
            assert_eq!(ensure["ok"], true);
        }

        let status = send_and_receive(&mut stream, &RequestEnvelope::new(Request::Status)).await.expect("status 请求不应失败");
        assert_eq!(status["watching"].as_array().unwrap().len(), 1, "重复 ensure-watch 不应该产生第二条记录");

        drop(stream);
        stop_and_join(&sock_path, server).await;
        let _ = std::fs::remove_dir_all(&project_root);
    }

    /// 【revert-then-confirm-fail 发现的测试有效性盲区，上面那条测试补不了这个】上面那条
    /// 测试只断言 `status.watching.len() == 1`——试着把 `ensure_watch` 里的
    /// `if registry.contains_key(&root) { return ... }` 短路临时禁掉（`if false && ...`）
    /// 重跑，那条测试照样通过：`HashMap::insert` 对同一个 key 是覆盖语义，第二次
    /// `ensure-watch` 就算真的起了一个新 `WatchEngine`，`registry.insert(root, ...)` 也会
    /// 把旧的那个从 map 里挤掉——map 里最终确实只剩一条，但代价是第一个 `WatchEngine`
    /// （连同它的 notify watcher、`debounce_task`、`registration_task`）变成了没有任何
    /// 引用指向它的孤儿，永远不会被 `.stop()`，是一次真实的资源泄漏，`status.watching.
    /// len()` 这个断言完全看不出来。这条测试直接调 `ensure_watch()`（不经过 socket），
    /// 用 `WatchEngine::instance_ptr()`（不是自己摸 `manifest` 字段的 `Arc::as_ptr`——
    /// reviewer 指出那样耦合了"`manifest` 恰好是个公开 `Arc` 字段"这个实现细节，改成用
    /// `WatchEngine` 自己声明的稳定身份方法）比较两次调用后 `registry` 里存的是不是
    /// **同一个** `WatchEngine` 实例——这才是"幂等"这个词真正要求的性质：不是"最终看起来
    /// 只有一条"，是"压根没有产生过第二个"。
    #[tokio::test(flavor = "multi_thread")]
    async fn ensure_watch_reuses_the_same_engine_instance_not_a_replacement() {
        let project_root = temp_project_dir("idempotent-identity", "idempotent-identity-project");
        let registry: WatchRegistry = Arc::new(TokioMutex::new(HashMap::new()));

        let first = ensure_watch(&project_root.display().to_string(), &registry).await;
        assert_eq!(first["ok"], true, "响应: {first}");

        let canonical_root = project_root.canonicalize().unwrap();
        let ptr_after_first = {
            let guard = registry.lock().await;
            guard.get(&canonical_root).expect("第一次调用之后应该已经注册").engine.instance_ptr()
        };

        let second = ensure_watch(&project_root.display().to_string(), &registry).await;
        assert_eq!(second["ok"], true, "响应: {second}");

        let ptr_after_second = {
            let guard = registry.lock().await;
            guard.get(&canonical_root).expect("第二次调用之后应该还在").engine.instance_ptr()
        };

        assert_eq!(ptr_after_first, ptr_after_second, "第二次 ensure-watch 应该复用同一个 WatchEngine 实例，不能是另起一个替换掉旧的（那样旧的会变成永远不会被 stop() 的孤儿）");

        let mut guard = registry.lock().await;
        for (_, project) in guard.drain() {
            project.engine.stop().await;
        }
        drop(guard);
        let _ = std::fs::remove_dir_all(&project_root);
    }

    /// 【配置快照泛化】`ensure_watch` 的幂等返回不再无条件复用旧 engine——exclude 规则在
    /// daemon 生命周期内热变更（`.forge/config.toml` 改了 `[sync].exclude`）时，旧 engine 按
    /// **建立时**的快照维护 manifest，它已经不能代表"当前 exclude 下的本地状态"。继续复用会让
    /// watcher 永远按旧 exclude 过滤：放开一个旧排除路径后，watcher 仍收不到那个路径下的文件。
    ///
    /// 这条测试钉住的是**重启本身**（不只是"这次 sync 重新扫一遍 local"）：第二次
    /// `ensure_watch` 之后，registry 里的 engine 必须是**另一个实例**、且它的 `sync_config`
    /// 快照已经是新配置。只扫 local 不重建 engine 的实现（旧 hash 版修复的形态）过不了这条
    /// ——instance_ptr 不变、快照不更新。变异验证：把"配置不同就停旧起新"的分支删掉、退回
    /// 无条件幂等返回，这条必须变红。
    #[tokio::test(flavor = "multi_thread")]
    async fn ensure_watch_rebuilds_the_engine_when_exclude_rules_change() {
        let project_root = temp_project_dir("exclude-hot-change", "exclude-hot-change-project");
        let config_path = project_root.join(".forge/config.toml");
        std::fs::write(
            &config_path,
            "name = \"exclude-hot-change-project\"\n[sync]\nexclude = [\".git\", \".git/**\", \"generated/**\"]\n",
        )
        .unwrap();

        let registry: WatchRegistry = Arc::new(TokioMutex::new(HashMap::new()));
        let first = ensure_watch(&project_root.display().to_string(), &registry).await;
        assert_eq!(first["ok"], true, "响应: {first}");

        let canonical_root = project_root.canonicalize().unwrap();
        let (ptr_first, snapshot_first) = {
            let guard = registry.lock().await;
            let watched = guard.get(&canonical_root).expect("第一次 ensure-watch 后应已注册");
            (watched.engine.instance_ptr(), watched.engine.sync_config.clone())
        };
        let mut first_expected = vec![".git".to_string(), ".git/**".to_string(), "generated/**".to_string()];
        first_expected.extend(crate::config::project::MANDATORY_SYNC_EXCLUDES.iter().map(|pattern| (*pattern).to_string()));
        assert_eq!(
            snapshot_first.exclude,
            first_expected,
            "快照必须记录完整有效 exclude，不能只保留 TOML 显式项"
        );

        // 热改规则：去掉 generated/** 的排除。
        std::fs::write(
            &config_path,
            "name = \"exclude-hot-change-project\"\n[sync]\nexclude = [\".git\", \".git/**\"]\n",
        )
        .unwrap();

        let second = ensure_watch(&project_root.display().to_string(), &registry).await;
        assert_eq!(second["ok"], true, "响应: {second}");

        {
            let guard = registry.lock().await;
            assert_eq!(guard.len(), 1, "重启后仍应只有一条记录，不是旧的一条 + 新的一条");
            let watched = guard.get(&canonical_root).expect("重启后应仍在 registry");
            assert_ne!(
                watched.engine.instance_ptr(),
                ptr_first,
                "exclude 规则变了必须重建 engine（新实例），不能复用旧实例——旧实例按旧 exclude 维护 manifest，已失真"
            );
            let mut second_expected = vec![".git".to_string(), ".git/**".to_string()];
            second_expected.extend(crate::config::project::MANDATORY_SYNC_EXCLUDES.iter().map(|pattern| (*pattern).to_string()));
            assert_eq!(
                watched.engine.sync_config.exclude,
                second_expected,
                "重建后的 engine 快照必须是新配置加完整内置规则，不能退回只含 TOML 显式项的旧形态"
            );
        }

        let mut guard = registry.lock().await;
        for (_, project) in guard.drain() {
            project.engine.stop().await;
        }
        drop(guard);
        let _ = std::fs::remove_dir_all(&project_root);
    }

    /// 【reviewer 要求补进主仓库的回归测试】`ensure_watch` 用 `ProjectConfig::discover`
    /// 解析出来的**工程根**（不是调用方传进来的原始 `path`）当 registry 的 key——这条
    /// 测试锁住这个性质：先对工程根本身 `ensure-watch`，再对它三层嵌套的子目录
    /// `ensure-watch`，两次字面路径完全不同，但应该被认成同一个工程，只留一条记录、
    /// 复用同一个 `WatchEngine` 实例，不是各自建一个。
    #[tokio::test(flavor = "multi_thread")]
    async fn ensure_watch_with_root_then_subdirectory_resolve_to_the_same_project() {
        let project_root = temp_project_dir("root-then-subdir", "root-then-subdir-project");
        std::fs::create_dir_all(project_root.join("a/b/c")).unwrap();
        let registry: WatchRegistry = Arc::new(TokioMutex::new(HashMap::new()));

        let first = ensure_watch(&project_root.display().to_string(), &registry).await;
        assert_eq!(first["ok"], true, "响应: {first}");

        let canonical_root = project_root.canonicalize().unwrap();
        let ptr_after_root = {
            let guard = registry.lock().await;
            guard.get(&canonical_root).expect("工程根 ensure-watch 之后应该已经注册").engine.instance_ptr()
        };

        let nested = project_root.join("a/b/c");
        let second = ensure_watch(&nested.display().to_string(), &registry).await;
        assert_eq!(second["ok"], true, "响应: {second}");

        let guard = registry.lock().await;
        assert_eq!(guard.len(), 1, "工程根和它的三层嵌套子目录应该被解析成同一个工程，不该产生第二条记录: {:?}", guard.keys().collect::<Vec<_>>());
        let ptr_after_subdir = guard.get(&canonical_root).expect("key 应该还是工程根，不是子目录路径").engine.instance_ptr();
        drop(guard);
        assert_eq!(ptr_after_root, ptr_after_subdir, "对子目录 ensure-watch 应该复用工程根已经注册的同一个 WatchEngine 实例");

        let mut guard = registry.lock().await;
        for (_, project) in guard.drain() {
            project.engine.stop().await;
        }
        drop(guard);
        let _ = std::fs::remove_dir_all(&project_root);
    }

    /// 两个不同的真实工程分别 `ensure-watch`，`status` 应该看到两条独立记录，内容对应
    /// 各自工程，不会互相覆盖或者混淆。
    #[tokio::test(flavor = "multi_thread")]
    async fn status_reports_multiple_independently_watched_projects() {
        let (sock_path, lock_path) = temp_paths("multi-project");
        let project_a = temp_project_dir("multi-project-a", "project-a");
        let project_b = temp_project_dir("multi-project-b", "project-b");
        std::fs::write(project_a.join("a.txt"), b"a").unwrap();
        std::fs::write(project_b.join("b1.txt"), b"b1").unwrap();
        std::fs::write(project_b.join("b2.txt"), b"b2").unwrap();
        let sock_path_for_server = sock_path.clone();
        let lock_path_for_server = lock_path.clone();
        let server = tokio::spawn(async move { run_with_paths(&sock_path_for_server, &lock_path_for_server, 7997, None, 0.4).await });

        wait_for_socket(&sock_path).await;
        let mut stream = connect(&sock_path).await.expect("连接应该成功");

        for root in [&project_a, &project_b] {
            let ensure = send_and_receive(&mut stream, &RequestEnvelope::new(Request::EnsureWatch { path: root.display().to_string() })).await.expect("ensure-watch 请求不应失败");
            assert_eq!(ensure["ok"], true);
        }

        let status = send_and_receive(&mut stream, &RequestEnvelope::new(Request::Status)).await.expect("status 请求不应失败");
        let watching = status["watching"].as_array().expect("watching 应该是数组");
        assert_eq!(watching.len(), 2, "两个工程都 ensure-watch 过，应该有两条独立记录: {watching:?}");

        let by_project: std::collections::HashMap<&str, &serde_json::Value> = watching.iter().map(|w| (w["project"].as_str().unwrap(), w)).collect();
        // +1 是各自的 `.forge/config.toml`（根级控制文件保持既有同步契约）。
        assert_eq!(by_project["project-a"]["entryCount"], 2, "config.toml + a.txt");
        assert_eq!(by_project["project-b"]["entryCount"], 3, "config.toml + b1.txt + b2.txt");

        drop(stream);
        stop_and_join(&sock_path, server).await;
        let _ = std::fs::remove_dir_all(&project_a);
        let _ = std::fs::remove_dir_all(&project_b);
    }

    /// 不存在的路径/不是 forge 工程的路径——应该拿到结构化拒绝，不是把它当成一个空工程
    /// 悄悄接受。
    #[tokio::test]
    async fn ensure_watch_rejects_a_path_that_does_not_exist() {
        let (sock_path, lock_path) = temp_paths("ensure-watch-bad-path");
        let sock_path_for_server = sock_path.clone();
        let lock_path_for_server = lock_path.clone();
        let server = tokio::spawn(async move { run_with_paths(&sock_path_for_server, &lock_path_for_server, 7997, None, 0.4).await });

        wait_for_socket(&sock_path).await;
        let mut stream = connect(&sock_path).await.expect("连接应该成功");

        let ensure = send_and_receive(&mut stream, &RequestEnvelope::new(Request::EnsureWatch { path: "/definitely/does/not/exist/anywhere".to_string() })).await.expect("请求本身不应失败");
        assert_eq!(ensure["ok"], false, "响应: {ensure}");

        drop(stream);
        stop_and_join(&sock_path, server).await;
    }

    /// 首次 `ensure-watch` 的初始扫描失败时，外部依赖物化已经生成的 partial report 不能在
    /// daemon 错误响应组装处丢掉；这条直接调用真实 `WatchEngine::start`，不是只测协议 helper。
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn ensure_watch_initial_materialization_failure_includes_report() {
        let project_root = temp_project_dir("ensure-watch-materialization-failure", "materialization-failure-project");
        let external = short_temp_dir("ensure-watch-materialization-failure-source");
        std::os::unix::fs::symlink(external.join("missing.bin"), project_root.join("dep-link")).unwrap();
        let registry: WatchRegistry = Arc::new(TokioMutex::new(HashMap::new()));

        let response = ensure_watch(&project_root.display().to_string(), &registry).await;
        assert_eq!(response["ok"], false, "响应: {response}");
        assert!(response["error"].as_str().unwrap().contains("启动监听失败"), "响应: {response}");
        assert_eq!(response["materialization"]["external_links"].as_array().unwrap().len(), 1, "响应: {response}");
        assert_eq!(response["materialization"]["logical_expanded_bytes"], 0, "响应: {response}");

        let _ = std::fs::remove_dir_all(&project_root);
        let _ = std::fs::remove_dir_all(&external);
    }

    /// 配置变化触发 replacement engine 时，新 engine 的初始扫描失败同样必须保留 partial report；
    /// 旧 engine 仍留在 registry，证明失败没有把现有监听状态静默替换掉。
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn ensure_watch_replacement_materialization_failure_includes_report() {
        let project_root = temp_project_dir("ensure-watch-replacement-materialization-failure", "replacement-materialization-project");
        let registry: WatchRegistry = Arc::new(TokioMutex::new(HashMap::new()));
        let first = ensure_watch(&project_root.display().to_string(), &registry).await;
        assert_eq!(first["ok"], true, "首次 ensure-watch 应成功: {first}");

        let external = short_temp_dir("ensure-watch-replacement-materialization-failure-source");
        std::os::unix::fs::symlink(external.join("missing.bin"), project_root.join("dep-link")).unwrap();
        std::fs::write(
            project_root.join(".forge/config.toml"),
            "name = \"replacement-materialization-project\"\n[sync]\nexclude = [\"custom/**\"]\n",
        )
        .unwrap();

        let response = ensure_watch(&project_root.display().to_string(), &registry).await;
        assert_eq!(response["ok"], false, "响应: {response}");
        assert!(response["error"].as_str().unwrap().contains("配置变化后重启监听失败"), "响应: {response}");
        assert_eq!(response["materialization"]["external_links"].as_array().unwrap().len(), 1, "响应: {response}");
        assert_eq!(response["materialization"]["logical_expanded_bytes"], 0, "响应: {response}");
        assert_eq!(registry.lock().await.len(), 1, "replacement 失败时旧 engine 必须仍在 registry");

        let old = registry.lock().await.drain().next().map(|(_, project)| project);
        if let Some(old) = old {
            old.engine.stop().await;
        }
        let _ = std::fs::remove_dir_all(&project_root);
        let _ = std::fs::remove_dir_all(&external);
    }

    /// `stop` 要优雅收尾所有正在监听的工程——起两个真实 `WatchEngine`，`stop` 之后
    /// `run_with_paths` 应该正常返回（如果某个 engine 的 `.stop()` 卡住，这条测试本身
    /// 会挂起超时，是最直接的验证方式）。
    #[tokio::test(flavor = "multi_thread")]
    async fn stop_gracefully_stops_all_watched_projects() {
        let (sock_path, lock_path) = temp_paths("stop-multi");
        let project_a = temp_project_dir("stop-multi-a", "stop-project-a");
        let project_b = temp_project_dir("stop-multi-b", "stop-project-b");
        let sock_path_for_server = sock_path.clone();
        let lock_path_for_server = lock_path.clone();
        let server = tokio::spawn(async move { run_with_paths(&sock_path_for_server, &lock_path_for_server, 7997, None, 0.4).await });

        wait_for_socket(&sock_path).await;
        let mut stream = connect(&sock_path).await.expect("连接应该成功");
        for root in [&project_a, &project_b] {
            let ensure = send_and_receive(&mut stream, &RequestEnvelope::new(Request::EnsureWatch { path: root.display().to_string() })).await.expect("ensure-watch 请求不应失败");
            assert_eq!(ensure["ok"], true);
        }

        drop(stream);
        let stop_result = stop_and_join(&sock_path, server).await;
        assert_eq!(stop_result, RunOutcome::Stopped, "两个 engine 都应该被优雅 stop，run_with_paths 应该正常返回");

        let _ = std::fs::remove_dir_all(&project_a);
        let _ = std::fs::remove_dir_all(&project_b);
    }

    /// 未实现的 `cmd`（阶段4第四片起 `sync-now` 已经实现了，这条测试改用 `proxy-info`——
    /// 那是这一片仍然没做的命令，阶段5代理才会接）应该拿到结构化的拒绝响应，不是让连接
    /// 直接断掉或者服务端 panic——`serde` 内部标签枚举天然产生"unknown variant"错误，
    /// 这里验证这条错误真的被 `handle_connection` 转成了 `{"ok":false,...}` 而不是被吞掉。
    #[tokio::test]
    async fn unimplemented_command_gets_a_structured_error_not_a_dropped_connection() {
        let (sock_path, lock_path) = temp_paths("unknown-cmd");
        let sock_path_for_server = sock_path.clone();
        let lock_path_for_server = lock_path.clone();
        let server = tokio::spawn(async move { run_with_paths(&sock_path_for_server, &lock_path_for_server, 7997, None, 0.4).await });

        wait_for_socket(&sock_path).await;
        let mut stream = connect(&sock_path).await.expect("连接应该成功");

        let mut line = r#"{"v":1,"cmd":"proxy-info"}"#.to_string();
        line.push('\n');
        stream.write_all(line.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();

        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            let n = tokio::io::AsyncReadExt::read(&mut stream, &mut byte).await.unwrap();
            assert!(n > 0, "服务端不应该在收到未实现命令后直接断连");
            if byte[0] == b'\n' {
                break;
            }
            buf.push(byte[0]);
        }
        let resp: serde_json::Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(resp["ok"], false);
        assert!(resp["error"].as_str().unwrap().contains("proxy-info"), "错误信息应该指出具体是哪个 cmd 不认识: {resp}");

        drop(stream);
        stop_and_join(&sock_path, server).await;
    }

    /// `sync-now` 读某个真实文件的元数据与内容 hash，拼成 `runner.manifest()` 假响应里
    /// `entries` 数组的一条——跟 `WatchEngine::start()` 内部 `build_local()` 算出来的必须
    /// 是同一套 mtime/size/mode/**content_hash** 公式，否则"本地跟 runner 已经一致"这个
    /// 前提就是假的，diff 不会真的判空。design/43 §4.2：内容身份是判同的一部分。
    fn manifest_entry_json(root: &Path, rel: &str) -> serde_json::Value {
        let meta = std::fs::metadata(root.join(rel)).expect("读取测试文件元数据失败");
        let mtime_ms = meta.modified().unwrap().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            (meta.permissions().mode() & 0o777) as i64
        };
        #[cfg(not(unix))]
        let mode = 0o644i64;
        let sha256 = crate::sync::manifest::hash_file_sha256(&root.join(rel)).expect("测试文件应能读出内容 hash");
        serde_json::json!({"kind": "file", "path": rel, "mode": mode, "mtimeMs": mtime_ms, "size": meta.len(), "sha256": sha256})
    }

    #[tokio::test]
    async fn sync_now_returns_error_when_no_device_token() {
        let registry: WatchRegistry = Arc::new(TokioMutex::new(HashMap::new()));
        let resp = sync_now("/tmp/whatever-not-real", "run_x", "http://127.0.0.1:1", &registry, None, 0.4).await;
        assert_eq!(resp["ok"], false, "响应: {resp}");
        // 决策 X 后错误语义变了：不再有"本机未注册"，缺的是 daemon 启动目录对应的
        // project token（工程没配 token，或 daemon 不在工程里起的）。
        assert!(resp["error"].as_str().unwrap().contains("project token"), "响应: {resp}");
    }

    #[tokio::test]
    async fn sync_now_returns_error_when_project_not_watched() {
        let project_root = temp_project_dir("sync-now-not-watched", "not-watched-project");
        let registry: WatchRegistry = Arc::new(TokioMutex::new(HashMap::new()));

        let resp = sync_now(&project_root.display().to_string(), "run_x", "http://127.0.0.1:1", &registry, Some("tok"), 0.4).await;

        assert_eq!(resp["ok"], false, "响应: {resp}");
        assert!(resp["error"].as_str().unwrap().contains("ensure-watch"), "响应: {resp}——docs 假设 CLI 先 ensure-watch 再 sync-now，找不到应该是错误，不是悄悄补一次");
        let _ = std::fs::remove_dir_all(&project_root);
    }

    /// 【第一次真正把 changeset 链路打到（假）runner 上验证，空 diff 分支】本地跟 runner
    /// 汇报的状态完全一致时，`sync-now` 应该直接返回 `pushedFiles: 0`，**不应该调用
    /// `changeset` 端点**——用一个调用计数器断言这一点，不是只看响应码对不对。
    #[tokio::test(flavor = "multi_thread")]
    async fn sync_now_reports_zero_pushed_files_when_local_and_remote_manifests_already_match() {
        let project_root = temp_project_dir("sync-now-empty-diff", "empty-diff-project");
        let registry: WatchRegistry = Arc::new(TokioMutex::new(HashMap::new()));
        let ensure = ensure_watch(&project_root.display().to_string(), &registry).await;
        assert_eq!(ensure["ok"], true, "响应: {ensure}");

        let config_entry = manifest_entry_json(&project_root, ".forge/config.toml");
        let changeset_calls = Arc::new(AtomicUsize::new(0));
        let changeset_calls_for_route = changeset_calls.clone();

        let router = Router::new()
            .route("/v1/sync/{project}/workspace-init", put(|| async { Json(serde_json::json!({"syncRulesHash": "irrelevant", "manifestVersion": 1, "rebuilt": false})) }))
            .route("/v1/sync/{project}/manifest/version", get(|| async { Json(serde_json::json!({"manifestVersion": 5})) }))
            .route(
                "/v1/sync/{project}/manifest",
                get(move || {
                    let entry = config_entry.clone();
                    async move { Json(serde_json::json!({"manifestVersion": 5, "entries": [entry]})) }
                }),
            )
            .route(
                "/v1/sync/{project}/changeset",
                post(move || {
                    changeset_calls_for_route.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async { Json(serde_json::json!({"manifestVersion": 999})) }
                }),
            );
        let base = spawn_fake_runner(router).await;

        let resp = sync_now(&project_root.display().to_string(), "run_x", &base, &registry, Some("tok"), 0.4).await;

        assert_eq!(resp["ok"], true, "响应: {resp}");
        assert_eq!(resp["pushedFiles"], 0);
        assert_eq!(resp["manifestVersion"], 5, "diff 为空时应该直接用 runner 汇报的版本号，不应该是别的值");
        assert_eq!(changeset_calls.load(std::sync::atomic::Ordering::SeqCst), 0, "diff 为空不应该调用 changeset 端点");

        let mut guard = registry.lock().await;
        for (_, project) in guard.drain() {
            project.engine.stop().await;
        }
        drop(guard);
        let _ = std::fs::remove_dir_all(&project_root);
    }

    /// 反方向断言：规则未变时 sync-now **复用 watcher 维护的 manifest、不重建 engine**——
    /// 即 `build_local` 调用 0 次。挡住「永远重扫」那个笨实现（sync_rules_hash 只在插入时
    /// 写一次、永不更新 ⇒ 改过一次 exclude 后每次 sync-now 都全量 build_local，永久直到
    /// daemon 重启）。
    ///
    /// 判据用 `instance_ptr()`：重建 = 换 engine = ptr 变；复用 = ptr 不变。连跑两次 sync
    /// 都在规则未变的情况下进行，ptr 全程不变才证明没有多余的 build_local。变异验证：把
    /// `sync_now` 里的 `config_changed` 恒置 true（永远走重建分支），这条必须红。
    #[tokio::test(flavor = "multi_thread")]
    async fn sync_now_reuses_watcher_manifest_when_rules_unchanged() {
        let project_root = temp_project_dir("sync-now-no-rescan", "no-rescan-project");
        let registry: WatchRegistry = Arc::new(TokioMutex::new(HashMap::new()));
        let ensure = ensure_watch(&project_root.display().to_string(), &registry).await;
        assert_eq!(ensure["ok"], true, "响应: {ensure}");

        let canonical_root = std::fs::canonicalize(&project_root).unwrap();
        let ptr_after_ensure = {
            let guard = registry.lock().await;
            guard.get(&canonical_root).expect("ensure-watch 后应存在 registry 记录").engine.instance_ptr()
        };

        let config_entry = manifest_entry_json(&project_root, ".forge/config.toml");
        let router = Router::new()
            .route("/v1/sync/{project}/workspace-init", put(|| async { Json(serde_json::json!({"syncRulesHash": "irrelevant", "manifestVersion": 1, "rebuilt": false})) }))
            .route("/v1/sync/{project}/manifest/version", get(|| async { Json(serde_json::json!({"manifestVersion": 5})) }))
            .route(
                "/v1/sync/{project}/manifest",
                get(move || {
                    let entry = config_entry.clone();
                    async move { Json(serde_json::json!({"manifestVersion": 5, "entries": [entry]})) }
                }),
            )
            .route("/v1/sync/{project}/changeset", post(|| async { Json(serde_json::json!({"manifestVersion": 999})) }));
        let base = spawn_fake_runner(router).await;

        let first = sync_now(&project_root.display().to_string(), "run_x", &base, &registry, Some("tok"), 0.4).await;
        assert_eq!(first["ok"], true, "第一次 sync 响应: {first}");
        let second = sync_now(&project_root.display().to_string(), "run_x", &base, &registry, Some("tok"), 0.4).await;
        assert_eq!(second["ok"], true, "第二次 sync 响应: {second}");

        let ptr_after_syncs = {
            let guard = registry.lock().await;
            guard.get(&canonical_root).expect("sync 后应仍在 registry").engine.instance_ptr()
        };
        assert_eq!(
            ptr_after_ensure,
            ptr_after_syncs,
            "规则未变时 sync-now 必须复用同一个 engine（0 次 build_local）——ptr 变了说明每次都无条件重建，就是'永远重扫'的笨实现"
        );

        let mut guard = registry.lock().await;
        for (_, project) in guard.drain() {
            project.engine.stop().await;
        }
        drop(guard);
        let _ = std::fs::remove_dir_all(&project_root);
    }

    /// 【生产漏传缺陷止血方案，防"永远全扫"这个最笨的错误实现——2026-09-08 缩窄到 git
    /// 项目专属】止血方案的场景（watch_disabled、epoch 不可信、git 路径缺失路径）都必须
    /// 触发强制重扫——但反过来，**git 项目里正常、可信、无任何失效标记的 sync 不该触发
    /// 任何额外重扫**（git status 本身就是免费的独立真相源，`changed_existing_path_
    /// missing_from_local` 没命中就没有理由再扫一次）。用按 project_name 隔离的计数器
    /// 直接观察 `build_fresh_local_snapshot` 有没有被调用过，不用时序/日志这类间接信号。
    ///
    /// 🔴 **这条测试的原始版本测的是非 git 项目**（本仓库改用 `temp_project_dir` 默认
    /// 不带 `.git`），2026-09-08 ab-reviewer 对抗测试证明那个前提本身是错的——非 git 项目
    /// 没有 git status 这样一个独立于 notify 的真相源，"信任缓存、不重扫"在那种场景下
    /// 会漏传 notify 静默丢弃的文件（见
    /// `sync_now_finds_a_file_notify_silently_dropped_on_an_already_registered_directory`，
    /// 该测试证实了这个缺口，也是本次改动新增的正例）。生产漏传缺陷止血方案第⑥层因此把
    /// 非 git 项目的"信任缓存"这条快路径整体拿掉，改成每次 sync 都现取一份磁盘快照——
    /// "永远全扫"从被本测试原版明确防范的最笨错误实现，变成了非 git 场景下**唯一正确**
    /// 的实现。这条测试的用武之地因此收窄到 git 项目：git 路径仍然有 `git status` 这个
    /// 免费的独立真相源，"没有信号就不重扫"这条判据在这个范围内依然成立，也依然需要
    /// 防"git 守卫恒定判成 true"这类偷懒实现。
    #[tokio::test(flavor = "multi_thread")]
    async fn sync_now_does_not_force_a_rescan_when_git_manifest_is_trusted() {
        let project_root = temp_project_dir("trusted-fast-path-git", "trusted-fast-path-git-project");
        std::fs::write(project_root.join("committed.txt"), b"already in HEAD").unwrap();
        git(&project_root, &["init", "-q"]);
        git(&project_root, &["add", "."]);
        git(&project_root, &["commit", "-q", "-m", "init"]);
        let head = String::from_utf8(std::process::Command::new("git").arg("-C").arg(&project_root).args(["rev-parse", "HEAD"]).output().unwrap().stdout)
            .unwrap()
            .trim()
            .to_string();

        let registry: WatchRegistry = Arc::new(TokioMutex::new(HashMap::new()));
        let ensure = ensure_watch(&project_root.display().to_string(), &registry).await;
        assert_eq!(ensure["ok"], true, "响应: {ensure}");

        // 远端账本与本地一致（含内容身份）：统一对账后 diff 为空，走零推送快路径。
        let config_entry = manifest_entry_json(&project_root, ".forge/config.toml");
        let committed_entry = manifest_entry_json(&project_root, "committed.txt");
        let router = Router::new()
            .route("/v1/sync/{project}/workspace-init", put(|| async { Json(serde_json::json!({"syncRulesHash": "irrelevant", "manifestVersion": 1, "rebuilt": false})) }))
            .route("/v1/sync/{project}/manifest/version", get(|| async { Json(serde_json::json!({"manifestVersion": 5})) }))
            .route(
                "/v1/sync/{project}/manifest",
                get(move || {
                    let entries = vec![config_entry.clone(), committed_entry.clone()];
                    async move { Json(serde_json::json!({"manifestVersion": 5, "entries": entries})) }
                }),
            )
            // runner 已经知道这个 HEAD——`head_already_known` 命中，`sync_via_git` 跳过整个
            // bundle 推送，直接走 git-base；这正是"零改动、可信"这条快路径要模拟的现实场景。
            .route(
                "/v1/sync/{project}/git/refs",
                {
                    let head = head.clone();
                    get(move || {
                        let head = head.clone();
                        async move { Json(serde_json::json!({"refs": {"refs/heads/main": head}})) }
                    })
                },
            )
            .route("/v1/sync/{project}/git-base", post(|Json(_body): Json<serde_json::Value>| async { Json(serde_json::json!({"manifestVersion": 10})) }))
            .route("/v1/sync/{project}/changeset", post(|| async { Json(serde_json::json!({"manifestVersion": 999})) }));
        let base = spawn_fake_runner(router).await;

        let _scans_before = fresh_snapshot_scan_count("trusted-fast-path-git-project");
        let resp = sync_now(&project_root.display().to_string(), "run_x", &base, &registry, Some("tok"), 0.4).await;
        assert_eq!(resp["ok"], true, "响应: {resp}");

        // design/43：统一 L∪R 对账要求 L 是本轮捕获的新鲜快照。git-base 对齐后强制重扫
        // 是正确性代价（不再用 git status 裁剪候选域）；零改动时 diff 为空、零上传。
        assert_eq!(
            resp["pushedFiles"], 0,
            "远端账本与本地一致（含内容身份）时不该推送任何文件: {resp}"
        );

        let mut guard = registry.lock().await;
        for (_, project) in guard.drain() {
            project.engine.stop().await;
        }
        drop(guard);
        let _ = std::fs::remove_dir_all(&project_root);
    }

    /// B1 回归：同 V 磁盘变更必须被发现并触发上传——取消 version 缓存短路后，每次 sync 都
    /// 实读 R。此前缓存按 version 命中复用含旧 hash 的 manifest，外部变更（构建改文件）不增
    /// V 时导致 entry_matches 误判 unchanged 不上传。本测试：两次 sync 同 version，第二次
    /// manifest 返回不同内容（sha256 变化），断言 changeset 被触发（上传发生）。
    #[tokio::test(flavor = "multi_thread")]
    async fn sync_now_detects_remote_change_at_same_version_and_uploads() {
        let project_root = temp_project_dir("sync-now-manifest-cache", "manifest-cache-project");
        // 创建多个稳定文件，使 diff 占比低于 full_sync_threshold（0.4），走 changeset 而非 full tar。
        for i in 0..10 {
            std::fs::write(project_root.join(format!("stable_{i}.txt")), format!("stable content {i}")).unwrap();
        }
        let registry: WatchRegistry = Arc::new(TokioMutex::new(HashMap::new()));
        let ensure = ensure_watch(&project_root.display().to_string(), &registry).await;
        assert_eq!(ensure["ok"], true, "响应: {ensure}");

        let config_entry_v1 = manifest_entry_json(&project_root, ".forge/config.toml");
        let stable_entries: Vec<serde_json::Value> = (0..10).map(|i| manifest_entry_json(&project_root, &format!("stable_{i}.txt"))).collect();
        let manifest_endpoint_calls = Arc::new(AtomicUsize::new(0));
        let manifest_endpoint_calls_for_route = manifest_endpoint_calls.clone();
        let changeset_calls = Arc::new(AtomicUsize::new(0));
        let changeset_calls_for_route = changeset_calls.clone();

        let router = Router::new()
            .route("/v1/sync/{project}/workspace-init", put(|| async { Json(serde_json::json!({"syncRulesHash": "irrelevant", "manifestVersion": 1, "rebuilt": false})) }))
            .route("/v1/sync/{project}/manifest/version", get(|| async { Json(serde_json::json!({"manifestVersion": 5})) }))
            .route(
                "/v1/sync/{project}/manifest",
                get(move || {
                    let entry = config_entry_v1.clone();
                    let stable = stable_entries.clone();
                    let calls = manifest_endpoint_calls_for_route.clone();
                    async move {
                        let n = calls.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            // 第一次：config sha256=A + 10 个稳定文件
                            let mut entries = vec![entry.clone()];
                            entries.extend(stable.clone());
                            Json(serde_json::json!({"manifestVersion": 5, "entries": entries}))
                        } else {
                            // 第二次：同 version，config sha256=B（模拟构建改文件不增 V），稳定文件不变
                            let mut e = entry.clone();
                            if let Some(obj) = e.as_object_mut() {
                                obj.insert("sha256".to_string(), serde_json::json!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"));
                            }
                            let mut entries = vec![e];
                            entries.extend(stable.clone());
                            Json(serde_json::json!({"manifestVersion": 5, "entries": entries}))
                        }
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/changeset",
                post(move || {
                    let calls = changeset_calls_for_route.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"manifestVersion": 999}))
                    }
                }),
            );
        let base = spawn_fake_runner(router).await;

        // 第一次 sync：远端 sha256=A，本地 sha256=A → 无差异，不触发 changeset。
        let first = sync_now(&project_root.display().to_string(), "run_x", &base, &registry, Some("tok"), 0.4).await;
        assert_eq!(first["ok"], true, "第一次 sync 响应: {first}");
        assert_eq!(manifest_endpoint_calls.load(Ordering::SeqCst), 1, "首次必须拉一次全量 manifest");

        // 第二次 sync：同 V=5，config sha256 从 A 变 B → 必须触发 changeset 上传。
        let second = sync_now(&project_root.display().to_string(), "run_x", &base, &registry, Some("tok"), 0.4).await;
        assert_eq!(second["ok"], true, "第二次 sync 响应: {second}");
        assert_eq!(
            manifest_endpoint_calls.load(Ordering::SeqCst),
            2,
            "B1：每轮必须实读 R（manifest 端点被调 2 次）——version 缓存短路已被取消"
        );
        assert_eq!(
            changeset_calls.load(Ordering::SeqCst),
            1,
            "B1：同 V 远端内容变化必须触发 changeset 上传——若为 0，说明缓存掩盖了变化"
        );

        let mut guard = registry.lock().await;
        for (_, project) in guard.drain() {
            project.engine.stop().await;
        }
        drop(guard);
        let _ = std::fs::remove_dir_all(&project_root);
    }

    /// 规则变化后 sync 仍能正常工作——B1 取消缓存后每轮都实读 R，规则变更不依赖缓存失效
    /// 路径。保留此测试确认热改 exclude 后 sync 链路完整（workspace-init → manifest → diff）。
    #[tokio::test(flavor = "multi_thread")]
    async fn sync_now_works_after_exclude_rules_change() {
        let project_root = temp_project_dir("sync-now-cache-invalidate", "cache-invalidate-project");
        let config_path = project_root.join(".forge/config.toml");
        std::fs::write(
            &config_path,
            "name = \"cache-invalidate-project\"\n[sync]\nexclude = [\".git\", \".git/**\"]\n",
        )
        .unwrap();
        let registry: WatchRegistry = Arc::new(TokioMutex::new(HashMap::new()));
        let ensure = ensure_watch(&project_root.display().to_string(), &registry).await;
        assert_eq!(ensure["ok"], true, "响应: {ensure}");

        // manifest 端点在请求时刻现读文件元数据，让 remote 账本始终反映磁盘当前状态。
        let project_root_for_route = project_root.clone();
        let manifest_endpoint_calls = Arc::new(AtomicUsize::new(0));
        let manifest_endpoint_calls_for_route = manifest_endpoint_calls.clone();

        let router = Router::new()
            .route("/v1/sync/{project}/workspace-init", put(|| async { Json(serde_json::json!({"syncRulesHash": "irrelevant", "manifestVersion": 1, "rebuilt": false})) }))
            .route("/v1/sync/{project}/manifest/version", get(|| async { Json(serde_json::json!({"manifestVersion": 5})) }))
            .route(
                "/v1/sync/{project}/manifest",
                get(move || {
                    let root = project_root_for_route.clone();
                    let calls = manifest_endpoint_calls_for_route.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        let entry = manifest_entry_json(&root, ".forge/config.toml");
                        Json(serde_json::json!({"manifestVersion": 5, "entries": [entry]}))
                    }
                }),
            )
            .route("/v1/sync/{project}/changeset", post(|| async { Json(serde_json::json!({"manifestVersion": 999})) }));
        let base = spawn_fake_runner(router).await;

        let first = sync_now(&project_root.display().to_string(), "run_x", &base, &registry, Some("tok"), 0.4).await;
        assert_eq!(first["ok"], true, "第一次 sync 响应: {first}");
        assert_eq!(manifest_endpoint_calls.load(Ordering::SeqCst), 1, "首次必须拉一次全量 manifest");

        // 热改规则：exclude 从 [.git, .git/**] 变成 [.git, .git/**, build/]。
        std::fs::write(
            &config_path,
            "name = \"cache-invalidate-project\"\n[sync]\nexclude = [\".git\", \".git/**\", \"build/\"]\n",
        )
        .unwrap();

        // 规则变了后 sync 仍正常——B1 每轮都实读 R，不依赖缓存失效路径。
        let second = sync_now(&project_root.display().to_string(), "run_x", &base, &registry, Some("tok"), 0.4).await;
        assert_eq!(second["ok"], true, "第二次 sync 响应: {second}");
        assert_eq!(
            manifest_endpoint_calls.load(Ordering::SeqCst),
            2,
            "B1：每轮都实读 R——规则变化后 sync 正常，manifest 端点被调 2 次"
        );

        let mut guard = registry.lock().await;
        for (_, project) in guard.drain() {
            project.engine.stop().await;
        }
        drop(guard);
        let _ = std::fs::remove_dir_all(&project_root);
    }

    /// 【第一次真正把 changeset 链路打到（假）runner 上验证，非空 diff 分支】本地有 runner
    /// 完全不知道的文件——`sync-now` 应该真的调用 `changeset` 端点、把这些文件打包上传，
    /// 响应的 `pushedFiles`/`manifestVersion` 应该反映 changeset 调用的真实结果。
    #[tokio::test(flavor = "multi_thread")]
    async fn sync_now_pushes_a_changeset_when_local_has_files_the_remote_does_not() {
        let project_root = temp_project_dir("sync-now-nonempty-diff", "nonempty-diff-project");
        std::fs::write(project_root.join("new.txt"), b"new content").unwrap();
        let registry: WatchRegistry = Arc::new(TokioMutex::new(HashMap::new()));
        // `new.txt` 在 `ensure-watch` 调用之前已经写到磁盘上——`WatchEngine::start()` 内部
        // 的初始 `build_local()` 全量扫描会直接收进去，不需要等 debounce。
        let ensure = ensure_watch(&project_root.display().to_string(), &registry).await;
        assert_eq!(ensure["ok"], true, "响应: {ensure}");

        let router = Router::new()
            .route("/v1/sync/{project}/workspace-init", put(|| async { Json(serde_json::json!({"syncRulesHash": "irrelevant", "manifestVersion": 1, "rebuilt": false})) }))
            // runner 一无所知——空 manifest。
            .route("/v1/sync/{project}/manifest/version", get(|| async { Json(serde_json::json!({"manifestVersion": 5})) }))
            .route("/v1/sync/{project}/manifest", get(|| async { Json(serde_json::json!({"manifestVersion": 5, "entries": []})) }))
            .route(
                "/v1/sync/{project}/changeset",
                post(|mut multipart: Multipart| async move {
                    let mut upsert_count = None;
                    while let Some(field) = multipart.next_field().await.expect("解析 multipart part 失败") {
                        if field.name() == Some("meta") {
                            let bytes = field.bytes().await.expect("读取 meta part 失败");
                            let meta: serde_json::Value = serde_json::from_slice(&bytes).expect("meta part 不是合法 JSON");
                            upsert_count = meta.get("upserts").and_then(|v| v.as_array()).map(|a| a.len());
                        }
                    }
                    assert_eq!(upsert_count, Some(2), "本地有 .forge/config.toml + new.txt 两个文件，runner 一无所知，两个都应该在 changeset 的 upserts 里");
                    Json(serde_json::json!({"manifestVersion": 6}))
                }),
            );
        let base = spawn_fake_runner(router).await;

        // 阈值给 2.0（diff ratio 恒 ≤ 2.0，`> 2.0` 恒 false）强制走 changeset——这条测试
        // 专门验证 changeset 路径，不该被 #102 的 should_use_full 退化分走。
        let resp = sync_now(&project_root.display().to_string(), "run_x", &base, &registry, Some("tok"), 2.0).await;

        assert_eq!(resp["ok"], true, "响应: {resp}");
        assert_eq!(resp["manifestVersion"], 6, "应该是 changeset 端点返回的新版本号，不是 diff 之前的旧版本号");
        assert_eq!(resp["pushedFiles"], 2);

        let mut guard = registry.lock().await;
        for (_, project) in guard.drain() {
            project.engine.stop().await;
        }
        drop(guard);
        let _ = std::fs::remove_dir_all(&project_root);
    }

    /// 【生产漏传缺陷止血方案第②层，回归测试 A：pending-registration（非 git）场景】
    /// 直接构造"磁盘上有一个 engine 初始扫描时还不存在的文件、期间发生过一次失效"的
    /// 状态——不依赖真实 notify/补注册时序（补注册可以快到几毫秒也可以慢到十几秒，测试
    /// 不该依赖具体是哪一种）：真实在磁盘上创建文件（不经过 notify），同时用 test-only
    /// 的方式直接推进 `manifest_invalidation_epoch`，模拟"目录 Create 已经被
    /// `build_event_handler` 检测到、但补注册窗口还没关闭"这个状态——这正是本次修复
    /// 让 `build_event_handler` 检测到目录 Create 时无条件做的事，这里直接模拟它的
    /// 结果，不用真的构造一次目录 Create 事件再赌它被处理的时机。
    ///
    /// 【反证，对应 ab-reviewer 方案里的 mutation】把 `engine.rs` 里"检测到目录 Create
    /// 就无条件 invalidate"那处改动撤销（退回"只在 try_send 失败时才 invalidate"），
    /// 这条测试的 changeset 就会变成一个不含 `newmodule/src/New.kt` 的不完整 diff——
    /// 退回旧代码之后，本测试手工推进的这次 invalidate 没有对应的生产代码路径会自然
    /// 发生，`needs_full_rescan()` 恒为 false，`sync_now` 会直接信一份不包含
    /// `New.kt` 的缓存 manifest，静默漏传。
    #[tokio::test(flavor = "multi_thread")]
    async fn sync_now_forces_fresh_scan_and_finds_a_file_created_during_pending_registration() {
        let project_root = temp_project_dir("pending-registration-miss", "pending-registration-project");
        let registry: WatchRegistry = Arc::new(TokioMutex::new(HashMap::new()));
        let ensure = ensure_watch(&project_root.display().to_string(), &registry).await;
        assert_eq!(ensure["ok"], true, "响应: {ensure}");

        std::fs::create_dir_all(project_root.join("newmodule/src")).unwrap();
        std::fs::write(project_root.join("newmodule/src/New.kt"), b"class New").unwrap();
        let canonical_root = project_root.canonicalize().unwrap();
        {
            let guard = registry.lock().await;
            let project = guard.get(&canonical_root).expect("ensure-watch 之后应该已经注册");
            project.engine.manifest_invalidation_epoch.fetch_add(1, Ordering::SeqCst);
        }

        let router = Router::new()
            .route("/v1/sync/{project}/workspace-init", put(|| async { Json(serde_json::json!({"syncRulesHash": "irrelevant", "manifestVersion": 1, "rebuilt": false})) }))
            .route("/v1/sync/{project}/manifest/version", get(|| async { Json(serde_json::json!({"manifestVersion": 5})) }))
            .route("/v1/sync/{project}/manifest", get(|| async { Json(serde_json::json!({"manifestVersion": 5, "entries": []})) }))
            .route(
                "/v1/sync/{project}/changeset",
                post(|mut multipart: Multipart| async move {
                    let mut upsert_paths: Option<Vec<String>> = None;
                    while let Some(field) = multipart.next_field().await.expect("解析 multipart part 失败") {
                        if field.name() == Some("meta") {
                            let bytes = field.bytes().await.expect("读取 meta part 失败");
                            let meta: serde_json::Value = serde_json::from_slice(&bytes).expect("meta part 不是合法 JSON");
                            upsert_paths = meta.get("upserts").and_then(|v| v.as_array()).map(|arr| {
                                arr.iter().filter_map(|e| e.get("path").and_then(|p| p.as_str()).map(|s| s.to_string())).collect()
                            });
                        }
                    }
                    let paths = upsert_paths.expect("应该有 meta part");
                    assert!(
                        paths.iter().any(|p| p == "newmodule/src/New.kt"),
                        "changeset 的 upserts 必须包含补注册期间新建的文件，实际: {paths:?}"
                    );
                    Json(serde_json::json!({"manifestVersion": 6}))
                }),
            );
        let base = spawn_fake_runner(router).await;

        let resp = sync_now(&project_root.display().to_string(), "run_x", &base, &registry, Some("tok"), 2.0).await;
        assert_eq!(resp["ok"], true, "响应: {resp}");
        assert_eq!(resp["manifestVersion"], 6, "应该是 changeset 端点返回的新版本号");

        let mut guard = registry.lock().await;
        for (_, project) in guard.drain() {
            project.engine.stop().await;
        }
        drop(guard);
        let _ = std::fs::remove_dir_all(&project_root);
    }

    /// epoch 在 fresh scan 期间变化时，fresh snapshot 已被判定为不可信；daemon IPC 没有
    /// partial report 标记，且当前没有消费方，因此有意不附报告，避免未来消费者误读完整性。
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn sync_now_omits_untrusted_fresh_materialization_report_on_reconcile_race() {
        let project_root = temp_project_dir("sync-now-untrusted-fresh-report", "untrusted-fresh-report-project");
        let registry: WatchRegistry = Arc::new(TokioMutex::new(HashMap::new()));
        let ensure = ensure_watch(&project_root.display().to_string(), &registry).await;
        assert_eq!(ensure["ok"], true, "首次 ensure-watch 应成功: {ensure}");

        let external = short_temp_dir("sync-now-untrusted-fresh-report-source");
        std::fs::write(external.join("dep.bin"), b"dependency").unwrap();
        std::os::unix::fs::symlink(external.join("dep.bin"), project_root.join("dep-link")).unwrap();
        let canonical_root = project_root.canonicalize().unwrap();
        let epoch = {
            let guard = registry.lock().await;
            let project = guard.get(&canonical_root).expect("ensure-watch 后应存在 registry");
            let mut manifest = project.engine.manifest.lock().expect("manifest 锁中毒");
            // 让 needs_full_rescan 只由本测试控制，不受 notify debounce 时序影响。
            manifest.entries.remove("dep-link");
            manifest.source_paths.retain(|path, _| path != "dep-link" && !path.starts_with("dep-link/"));
            manifest.source_snapshots.retain(|path, _| path != "dep-link" && !path.starts_with("dep-link/"));
            manifest.external_link_snapshots.clear();
            manifest.directories.retain(|path| path != "dep-link" && !path.starts_with("dep-link/"));
            manifest.materialization = Default::default();
            project.engine.manifest_invalidation_epoch.clone()
        };
        epoch.fetch_add(1, Ordering::SeqCst);
        set_fresh_snapshot_epoch_hook("untrusted-fresh-report-project", epoch);

        let workspace_init_calls = Arc::new(AtomicUsize::new(0));
        let workspace_init_calls_for_route = workspace_init_calls.clone();
        let router = Router::new()
            .route(
                "/v1/sync/{project}/workspace-init",
                put(move || {
                    let calls = workspace_init_calls_for_route.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"syncRulesHash": "irrelevant", "manifestVersion": 1, "rebuilt": false}))
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/manifest/version",
                get(|| async {
                    (
                        axum::http::StatusCode::CONFLICT,
                        Json(serde_json::json!({"error": "manifest should not be queried", "code": "WRONG_BRANCH"})),
                    )
                        .into_response()
                }),
            );
        let base = spawn_fake_runner(router).await;
        let response = sync_now(
            &project_root.display().to_string(),
            "run_x",
            &base,
            &registry,
            Some("tok"),
            0.4,
        )
        .await;
        clear_fresh_snapshot_epoch_hook("untrusted-fresh-report-project");

        assert_eq!(fresh_snapshot_scan_count("untrusted-fresh-report-project"), 1, "必须确实走过 fresh scan: {response}");
        let error = response["error"].as_str().unwrap_or_default();
        assert!(
            error.contains("文件树在重建本地快照期间又发生了变化") && error.contains("reason=manifest_invalidation"),
            "前置条件未满足：没有进入 !reconcile_if_stable 分支，实际响应: {response}"
        );
        assert_eq!(workspace_init_calls.load(Ordering::SeqCst), 0, "进入目标分支前不应访问 workspace-init: {response}");
        assert!(response.get("materialization").is_none(), "不可信 fresh snapshot 不得伪装成有效 materialization 报告: {response}");

        let old = registry.lock().await.drain().next().map(|(_, project)| project);
        if let Some(old) = old {
            old.engine.stop().await;
        }
        let _ = std::fs::remove_dir_all(&project_root);
        let _ = std::fs::remove_dir_all(&external);
    }

    /// 【ab-reviewer 对抗测试发现的缺口，2026-09-08】上面 A/B 两条回归测试都依赖
    /// `manifest_invalidation_epoch` 真的推进过——A 模拟"目录 Create 已被检测到、补注册
    /// 窗口还没关"，B 靠 git status 独立发现。但这里模拟的是更狠的一种：**notify 在一个
    /// 已经注册好的目录上把事件彻底丢了**（inotify 队列溢出、OS 合并丢弃都是真实已知
    /// 行为，不是假设），`build_event_handler` 从源头上就没被调用过，`invalidate_manifest`
    /// 因此永远不会发生，`manifest_invalidation_epoch` 恒等于 `reconciled_manifest_epoch`
    /// ——`needs_full_rescan()` 恒为 false，Layer①②对这类丢失完全没有感知。非 git 工程
    /// 没有 git status 这样一个独立于 notify 的真相源做交叉校验（这正是 git 分支靠
    /// `changed_existing_path_missing_from_local` 补上的那一课）——缓存的 manifest 会
    /// 无限期地跟磁盘状态分叉，且没有任何信号会告诉任何人：这正是模块头部文档"watcher
    /// 是 optimization，不能漏文件"这条不变式被违反的具体形态。
    ///
    /// 直接操纵 `engine.manifest`（不经过真实 notify 时序，构造确定性状态，跟 A 用
    /// 直接推进 epoch 是同一个哲学）：ensure-watch 之后，磁盘上真实创建一个**直接落在
    /// 已经注册好的工程根目录下**的文件（不新建任何子目录——这是跟 A 的关键区别：A 的
    /// `newmodule/src/` 是全新目录，会真的触发 `build_event_handler` 里"Create(dir) 就
    /// 无条件 invalidate"这条路径，epoch 因此必然推进，A 测的是那条路径本身；这里故意
    /// 不新建目录，让 epoch 保持不变是**确定性的**，不是靠时序赌来的——`build_event_
    /// handler` 的 invalidate 分支只在 `EventKind::Create` 且 `is_dir()` 时触发，纯文件
    /// Create 从源头上就不会碰它），模拟"这次 Create 事件从源头上就没被 notify 捕获"
    /// （真实世界对应 inotify 队列溢出/OS 合并丢弃）。
    ///
    /// 🔴 **2026-09-08 ab-reviewer 复核指出的判别力缺口，已修**：原始版本只断言了
    /// epoch 仍是 0/0，**没有确定性地保证 `engine.manifest` 缓存本身真的不知道这个
    /// 文件**——这里的 watcher 是真实运行的 `WatchEngine`（不是 mock），debounce 静默期
    /// 只有 `DEFAULT_QUIET_PERIOD`（200ms），如果真实 notify 恰好在 `fs::write` 之后、
    /// `sync_now` 调用之前的这段窗口内就把文件补进了缓存（`apply_batch` 走的是正常的
    /// 增量更新路径，不经过 epoch 机制），测试在**修复前也可能碰巧变绿**——绿的原因是
    /// "缓存意外及时"，不是"修复生效"，这种绿不能证明任何事。跟真实 notify 的时序赛跑
    /// 已经有专门的测试负责（`creating_a_new_directory_marks_the_manifest_invalid_
    /// before_registration_completes`），这条测试不该跟它赌同一个时间窗——所以在做完
    /// epoch 断言之后，**显式把这个路径从 `engine.manifest` 里删掉**，不管此刻真实
    /// notify 有没有已经把它加进去，确定性地把缓存状态钉死在"不知道这个文件"，不靠
    /// "测试跑得比 debounce 快"这个赌注。断言 `sync_now` 的 changeset 必须包含它；这条
    /// 测试在本次修复（非 git 路径放弃信任 watcher 缓存、每次 sync 都现取一份磁盘快照）
    /// 落地前会失败。
    #[tokio::test(flavor = "multi_thread")]
    async fn sync_now_finds_a_file_notify_silently_dropped_on_an_already_registered_directory() {
        let project_root = temp_project_dir("notify-silent-drop", "notify-silent-drop-project");
        let registry: WatchRegistry = Arc::new(TokioMutex::new(HashMap::new()));
        let ensure = ensure_watch(&project_root.display().to_string(), &registry).await;
        assert_eq!(ensure["ok"], true, "响应: {ensure}");

        std::fs::write(project_root.join("leaked.kt"), b"class Leaked").unwrap();
        let canonical_root = project_root.canonicalize().unwrap();
        {
            // 【关键】跟 A 的唯一区别：这里完全不碰 `manifest_invalidation_epoch`——
            // 显式断言两个 epoch 仍然相等（"trusted"），证明这次漏传在 epoch 机制眼里
            // 什么异常都没有，不是我漏推进了一步。
            let guard = registry.lock().await;
            let project = guard.get(&canonical_root).expect("ensure-watch 之后应该已经注册");
            assert_eq!(
                project.engine.current_invalidation_epoch(),
                0,
                "本条测试要模拟的是「epoch 机制完全没感知到」，不能带着一个已经被推进的 epoch"
            );
            assert!(!project.engine.needs_full_rescan(), "epoch 未变，needs_full_rescan 必须为 false——这正是本条测试要暴露的盲区");
            // 【确定性构造 stale cache，不依赖真实 notify 时序】不管 debounce 有没有已经
            // 把 `leaked.kt` 补进缓存，这里强制把它从 `engine.manifest` 里删掉——保证
            // 接下来 `sync_now` 拿到的缓存快照**确定性地**不包含它，测试的绿/红只取决于
            // 被测的修复逻辑，不取决于 notify debounce 有没有抢在 `sync_now` 之前跑完。
            let mut manifest = project.engine.manifest.lock().expect("manifest 锁中毒");
            manifest.entries.remove("leaked.kt");
        }

        let router = Router::new()
            .route("/v1/sync/{project}/workspace-init", put(|| async { Json(serde_json::json!({"syncRulesHash": "irrelevant", "manifestVersion": 1, "rebuilt": false})) }))
            .route("/v1/sync/{project}/manifest/version", get(|| async { Json(serde_json::json!({"manifestVersion": 5})) }))
            .route("/v1/sync/{project}/manifest", get(|| async { Json(serde_json::json!({"manifestVersion": 5, "entries": []})) }))
            .route(
                "/v1/sync/{project}/changeset",
                post(|mut multipart: Multipart| async move {
                    let mut upsert_paths: Option<Vec<String>> = None;
                    while let Some(field) = multipart.next_field().await.expect("解析 multipart part 失败") {
                        if field.name() == Some("meta") {
                            let bytes = field.bytes().await.expect("读取 meta part 失败");
                            let meta: serde_json::Value = serde_json::from_slice(&bytes).expect("meta part 不是合法 JSON");
                            upsert_paths = meta.get("upserts").and_then(|v| v.as_array()).map(|arr| {
                                arr.iter().filter_map(|e| e.get("path").and_then(|p| p.as_str()).map(|s| s.to_string())).collect()
                            });
                        }
                    }
                    let paths = upsert_paths.expect("应该有 meta part");
                    assert!(
                        paths.iter().any(|p| p == "leaked.kt"),
                        "changeset 的 upserts 必须包含 notify 静默漏掉的文件，实际: {paths:?}"
                    );
                    Json(serde_json::json!({"manifestVersion": 6}))
                }),
            );
        let base = spawn_fake_runner(router).await;

        let resp = sync_now(&project_root.display().to_string(), "run_x", &base, &registry, Some("tok"), 2.0).await;
        assert_eq!(resp["ok"], true, "响应: {resp}");
        assert_eq!(resp["manifestVersion"], 6, "应该是 changeset 端点返回的新版本号");

        let mut guard = registry.lock().await;
        for (_, project) in guard.drain() {
            project.engine.stop().await;
        }
        drop(guard);
        let _ = std::fs::remove_dir_all(&project_root);
    }

    /// 【生产漏传缺陷止血方案第⑥层，回归测试 D：shallow clone 场景，ab-reviewer 明确要求
    /// "不允许只修 Unavailable"】`sync_now` 里 `Ok(GitStatus::Unavailable | GitStatus::
    /// Shallow) => {}` 是同一个 match 分支，结构上 `Shallow` 应该已经被跟 `Unavailable`
    /// 完全相同的 `local_is_fresh` 检查覆盖——但"结构上应该"不是证据，得用真实 shallow
    /// clone 实锤。`git clone --depth` 对本地路径会被静默忽略（git 自己会警告
    /// "--depth is ignored in local clones; use file:// instead."），必须显式用 `file://`
    /// scheme，这个坑 `gitlocal::resolve::tests::detects_shallow_clone_and_reports_it_
    /// distinctly` 已经踩过一次，这里复用同一个手法。
    ///
    /// 场景跟 C（`..._on_an_already_registered_directory`）同构：ensure-watch 之后直接在
    /// 已注册的工程根目录下新建文件（不新建子目录，避开 Layer①的目录-Create 检测路径），
    /// epoch 保持 0/0 是确定性的。先用 `gitlocal::resolve` 显式断言这确实是一个
    /// `GitStatus::Shallow`——不然这条测试可能悄悄退化成测了 `Available`（clone 深度设置
    /// 失败）或 `Unavailable`（clone 本身失败但没检查返回码），那样就是在测别的场景却
    /// 打着"shallow"的名字，属于 §72 那一类「拿错对象仍然输出好看」。同样跟 C 一样，
    /// 显式把新文件从 `engine.manifest` 里删掉，不靠"测试跑得比 debounce 快"这个赌注
    /// 构造确定性的 stale cache（详见 C 的文档注释）。
    #[tokio::test(flavor = "multi_thread")]
    async fn sync_now_finds_a_file_notify_silently_dropped_in_a_shallow_clone() {
        let origin = std::env::temp_dir().join(format!("forge-client-test-shallow-origin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&origin);
        std::fs::create_dir_all(&origin).unwrap();
        std::fs::write(origin.join("f0.txt"), "x").unwrap();
        git(&origin, &["init", "-q"]);
        git(&origin, &["add", "."]);
        git(&origin, &["commit", "-q", "-m", "init"]);

        let project_root = std::env::temp_dir().join(format!("forge-client-test-shallow-clone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&project_root);
        let origin_url = format!("file://{}", origin.display());
        let clone_status = std::process::Command::new("git")
            .args(["clone", "-q", "--depth", "1", &origin_url, project_root.to_str().unwrap()])
            .status()
            .unwrap();
        assert!(clone_status.success(), "shallow clone 应该成功");
        std::fs::create_dir_all(project_root.join(".forge")).unwrap();
        std::fs::write(project_root.join(".forge/config.toml"), "name = \"shallow-notify-drop-project\"\n").unwrap();

        // 前置条件断言：这必须是一个真实的 `GitStatus::Shallow`，不然这条测试就没有测到
        // 它声称测的场景——不能只信"我跑了 --depth 1"这句话本身。
        let resolved = crate::gitlocal::resolve(&project_root).await.expect("resolve 不应失败");
        assert_eq!(resolved, crate::gitlocal::GitStatus::Shallow, "前置条件：这必须是一个真实的 shallow clone");

        let registry: WatchRegistry = Arc::new(TokioMutex::new(HashMap::new()));
        let ensure = ensure_watch(&project_root.display().to_string(), &registry).await;
        assert_eq!(ensure["ok"], true, "响应: {ensure}");

        std::fs::write(project_root.join("leaked-shallow.kt"), b"class LeakedShallow").unwrap();
        let canonical_root = project_root.canonicalize().unwrap();
        {
            let guard = registry.lock().await;
            let project = guard.get(&canonical_root).expect("ensure-watch 之后应该已经注册");
            assert_eq!(
                project.engine.current_invalidation_epoch(),
                0,
                "本条测试要模拟的是「epoch 机制完全没感知到」，不能带着一个已经被推进的 epoch"
            );
            assert!(!project.engine.needs_full_rescan(), "epoch 未变，needs_full_rescan 必须为 false——这正是本条测试要暴露的盲区");
            // 【ab-reviewer 复核指出的判别力缺口，跟 C 同一个问题同一个修法】不靠"测试跑
            // 得比 debounce（200ms）快"这个赌注——确定性地把这个路径从 `engine.manifest`
            // 里删掉，不管真实 notify 此刻有没有已经把它加进去。
            let mut manifest = project.engine.manifest.lock().expect("manifest 锁中毒");
            manifest.entries.remove("leaked-shallow.kt");
        }

        let router = Router::new()
            .route("/v1/sync/{project}/workspace-init", put(|| async { Json(serde_json::json!({"syncRulesHash": "irrelevant", "manifestVersion": 1, "rebuilt": false})) }))
            .route("/v1/sync/{project}/manifest/version", get(|| async { Json(serde_json::json!({"manifestVersion": 5})) }))
            .route("/v1/sync/{project}/manifest", get(|| async { Json(serde_json::json!({"manifestVersion": 5, "entries": []})) }))
            .route(
                "/v1/sync/{project}/changeset",
                post(|mut multipart: Multipart| async move {
                    let mut upsert_paths: Option<Vec<String>> = None;
                    while let Some(field) = multipart.next_field().await.expect("解析 multipart part 失败") {
                        if field.name() == Some("meta") {
                            let bytes = field.bytes().await.expect("读取 meta part 失败");
                            let meta: serde_json::Value = serde_json::from_slice(&bytes).expect("meta part 不是合法 JSON");
                            upsert_paths = meta.get("upserts").and_then(|v| v.as_array()).map(|arr| {
                                arr.iter().filter_map(|e| e.get("path").and_then(|p| p.as_str()).map(|s| s.to_string())).collect()
                            });
                        }
                    }
                    let paths = upsert_paths.expect("应该有 meta part");
                    assert!(
                        paths.iter().any(|p| p == "leaked-shallow.kt"),
                        "shallow clone 的 changeset upserts 必须包含 notify 静默漏掉的文件，实际: {paths:?}"
                    );
                    Json(serde_json::json!({"manifestVersion": 6}))
                }),
            );
        let base = spawn_fake_runner(router).await;

        let resp = sync_now(&project_root.display().to_string(), "run_x", &base, &registry, Some("tok"), 2.0).await;
        assert_eq!(resp["ok"], true, "响应: {resp}");
        assert_eq!(resp["manifestVersion"], 6, "应该是 changeset 端点返回的新版本号");

        let mut guard = registry.lock().await;
        for (_, project) in guard.drain() {
            project.engine.stop().await;
        }
        drop(guard);
        let _ = std::fs::remove_dir_all(&project_root);
        let _ = std::fs::remove_dir_all(&origin);
    }

    /// #102：diff 占比超过阈值（这里用 `0.0` 让任何非空 diff 都触发）时，`sync-now` 应该走
    /// `/v1/sync/{project}/full` 全量 tar 端点，而不是 `/changeset`——锁死「`should_use_full`
    /// 的判断已接进 daemon，不是永远只走 changeset」这条边界。
    #[tokio::test(flavor = "multi_thread")]
    async fn sync_now_uses_full_tar_when_diff_exceeds_threshold() {
        let project_root = temp_project_dir("sync-now-full-threshold", "full-threshold-project");
        std::fs::write(project_root.join("new.txt"), b"new content").unwrap();
        let registry: WatchRegistry = Arc::new(TokioMutex::new(HashMap::new()));
        let ensure = ensure_watch(&project_root.display().to_string(), &registry).await;
        assert_eq!(ensure["ok"], true, "响应: {ensure}");

        let full_calls = Arc::new(AtomicUsize::new(0));
        let changeset_calls = Arc::new(AtomicUsize::new(0));
        let full_calls_for_route = full_calls.clone();
        let changeset_calls_for_route = changeset_calls.clone();
        let router = Router::new()
            .route("/v1/sync/{project}/workspace-init", put(|| async { Json(serde_json::json!({"syncRulesHash": "irrelevant", "manifestVersion": 1, "rebuilt": false})) }))
            .route("/v1/sync/{project}/manifest/version", get(|| async { Json(serde_json::json!({"manifestVersion": 5})) }))
            .route("/v1/sync/{project}/manifest", get(|| async { Json(serde_json::json!({"manifestVersion": 5, "entries": []})) }))
            .route(
                "/v1/sync/{project}/full",
                post(move |_body: axum::body::Bytes| {
                    let c = full_calls_for_route.clone();
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"manifestVersion": 42}))
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/changeset",
                post(move |_body: axum::body::Bytes| {
                    let c = changeset_calls_for_route.clone();
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"manifestVersion": 99}))
                    }
                }),
            );
        let base = spawn_fake_runner(router).await;

        let resp = sync_now(&project_root.display().to_string(), "run_x", &base, &registry, Some("tok"), 0.0).await;

        assert_eq!(resp["ok"], true, "响应: {resp}");
        assert_eq!(resp["manifestVersion"], 42, "应该用 full 端点返回的新版本号");
        assert_eq!(full_calls.load(Ordering::SeqCst), 1, "diff 超阈值应该走 full 端点");
        assert_eq!(changeset_calls.load(Ordering::SeqCst), 0, "diff 超阈值不应该走 changeset 端点");

        let mut guard = registry.lock().await;
        for (_, project) in guard.drain() {
            project.engine.stop().await;
        }
        drop(guard);
        let _ = std::fs::remove_dir_all(&project_root);
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} 应该成功");
    }

    /// 【deploy-runner 真实构建验证发现的结构性缺口，这次接线的核心回归测试】本地是一个
    /// 真实（非 shallow）git 仓库时，`sync_now` 应该走 `gitlocal::sync_via_git` 对齐基线，
    /// 不是走 mtime 版 `diff_manifest`——用真实 `.forge/config.toml` + 一个已提交文件作为
    /// HEAD 基线，另外留一个**未提交**的新文件，断言：① `/git/refs`→`/git-bundle`→
    /// `/git-base` 这条对齐链路真的被调用；②`/v1/sync/{project}/manifest`（旧的
    /// mtime-diff 路径用的端点）**不应该被调用**——git 路径成功时应该完全绕开它，不是
    /// "两条路径都走一遍";③最终 changeset 的 upserts 只包含那个未提交的新文件，不包含
    /// 已经通过 git-base 对齐过的、HEAD 里就有的文件（如果两者都出现在 upserts 里，说明
    /// "对齐后到现在"这个语义没有生效，退化成了把整个 manifest 又传了一遍）。
    #[tokio::test(flavor = "multi_thread")]
    async fn sync_now_uses_git_base_alignment_when_local_project_is_a_real_git_repo() {
        let project_root = temp_project_dir("sync-now-git-base", "git-base-project");
        std::fs::write(project_root.join("committed.txt"), b"already in HEAD").unwrap();
        std::fs::write(project_root.join("committed2.txt"), b"also in HEAD").unwrap();
        git(&project_root, &["init", "-q"]);
        git(&project_root, &["add", "."]);
        git(&project_root, &["commit", "-q", "-m", "init"]);
        // 未提交的新文件——这才是 git-base 对齐之后应该被当成 changeset 推送的那部分。
        std::fs::write(project_root.join("uncommitted.txt"), b"not in HEAD yet").unwrap();

        let registry: WatchRegistry = Arc::new(TokioMutex::new(HashMap::new()));
        let ensure = ensure_watch(&project_root.display().to_string(), &registry).await;
        assert_eq!(ensure["ok"], true, "响应: {ensure}");

        let manifest_endpoint_calls = Arc::new(AtomicUsize::new(0));
        let manifest_endpoint_calls_for_route = manifest_endpoint_calls.clone();
        let manifest_version_endpoint_calls = Arc::new(AtomicUsize::new(0));
        let manifest_version_endpoint_calls_for_route = manifest_version_endpoint_calls.clone();
        let git_base_calls = Arc::new(AtomicUsize::new(0));
        let git_base_calls_for_route = git_base_calls.clone();
        let bundle_calls = Arc::new(AtomicUsize::new(0));
        let bundle_calls_for_route = bundle_calls.clone();

        // 远端已有 committed*.txt 与 .forge/config.toml（含内容身份）；uncommitted.txt 不在
        // 远端——对账后只有它进 upsert。1/4 = 0.25 低于 0.4 阈值，走 changeset 而不是 full。
        let config_entry = manifest_entry_json(&project_root, ".forge/config.toml");
        let committed_entry = manifest_entry_json(&project_root, "committed.txt");
        let committed2_entry = manifest_entry_json(&project_root, "committed2.txt");
        let router = Router::new()
            .route("/v1/sync/{project}/workspace-init", put(|| async { Json(serde_json::json!({"syncRulesHash": "irrelevant", "manifestVersion": 1, "rebuilt": false})) }))
            .route(
                "/v1/sync/{project}/manifest/version",
                get(move || {
                    let calls = manifest_version_endpoint_calls_for_route.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"manifestVersion": 999}))
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/manifest",
                get(move || {
                    let calls = manifest_endpoint_calls_for_route.clone();
                    let entries = vec![config_entry.clone(), committed_entry.clone(), committed2_entry.clone()];
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"manifestVersion": 999, "entries": entries}))
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/git/refs",
                get(|| async { Json(serde_json::json!({"refs": {}})) }), // runner 对这个 repo 一无所知——HEAD 必然未知，逼一次真实 bundle 推送。
            )
            .route(
                "/v1/sync/{project}/git-bundle",
                post(move |_body: axum::body::Bytes| {
                    let calls = bundle_calls_for_route.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"applied": true, "tip": "0000000"}))
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/git-base",
                post(move |Json(_body): Json<serde_json::Value>| {
                    let calls = git_base_calls_for_route.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"manifestVersion": 10}))
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/changeset",
                post(|mut multipart: Multipart| async move {
                    let mut upserts: Vec<String> = Vec::new();
                    while let Some(field) = multipart.next_field().await.expect("解析 multipart part 失败") {
                        if field.name() == Some("meta") {
                            let bytes = field.bytes().await.expect("读取 meta part 失败");
                            let meta: serde_json::Value = serde_json::from_slice(&bytes).expect("meta part 不是合法 JSON");
                            upserts = meta.get("upserts").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|item| item.get("path")?.as_str().map(str::to_string)).collect()).unwrap_or_default();
                        }
                    }
                    assert_eq!(upserts, vec!["uncommitted.txt".to_string()], "git-base 对齐之后，changeset 只应该推'对齐后到现在'的未提交差异，不应该包含 HEAD 里已经有的 committed.txt");
                    Json(serde_json::json!({"manifestVersion": 11}))
                }),
            );
        let base = spawn_fake_runner(router).await;

        let resp = sync_now(&project_root.display().to_string(), "run_x", &base, &registry, Some("tok"), 0.4).await;

        assert_eq!(resp["ok"], true, "响应: {resp}");
        assert_eq!(resp["manifestVersion"], 11, "应该是 changeset 端点返回的版本号");
        assert_eq!(resp["pushedFiles"], 1, "只有 uncommitted.txt 一个文件需要推送");
        assert_eq!(bundle_calls.load(Ordering::SeqCst), 1, "runner 对这个 HEAD 一无所知，应该真的推过一次 bundle");
        assert_eq!(git_base_calls.load(Ordering::SeqCst), 1, "应该真的调用过 git-base 做基线对齐");
        assert_eq!(
            manifest_version_endpoint_calls.load(Ordering::SeqCst),
            1,
            "每次 sync 先问一次 manifest/version（版本门控的前置查询）"
        );
        assert_eq!(
            manifest_endpoint_calls.load(Ordering::SeqCst),
            1,
            "首次同步无缓存，必须拉一次全量 remote manifest——「从未跟踪且已删」的文件 git 看不见，\
             只有 remote 账本能发现它该被删；版本门控省的是**后续**同步（version 没变 → 0 次全量），\
             由 sync_now_reuses_cached_manifest_when_version_is_unchanged 钉住。这里 == 1 不是缓存失效，\
             是无缓存的首同步，不拉这一份就等于把删除检测装回 bug"
        );

        let mut guard = registry.lock().await;
        for (_, project) in guard.drain() {
            project.engine.stop().await;
        }
        drop(guard);
        let _ = std::fs::remove_dir_all(&project_root);
    }

    /// 【生产漏传缺陷止血方案第③层，回归测试 B：git-secondary 场景】跟上面 A 那条
    /// pending-registration 场景刻意不同的是**这条测试完全不碰 `manifest_invalidation_
    /// epoch`**——磁盘上有一个 cached manifest 不知道的新文件，但没有任何失效标记，
    /// 目的是单独证明"git 路径第二道守卫"本身有独立生效的判别力，不是靠第②层的 epoch
    /// 检查顺带带过的（比如 watcher 因目录数超限被降级、或者补注册链路压根没触发过，
    /// 这类场景下 epoch 机制完全帮不上忙，必须靠 git status 自己发现问题）。
    ///
    /// 【反证】把 `sync_now` 里"git 路径第二道守卫"那段改动撤销（不再调
    /// `changed_existing_path_missing_from_local`/不再重扫），这条测试必然失败——
    /// `local` 缓存里没有 `newmodule/src/New.kt`，`diff_via_git_status` 会把它漏在
    /// changeset 之外，静默漏传。
    #[tokio::test(flavor = "multi_thread")]
    async fn sync_now_git_secondary_guard_finds_a_new_file_missing_from_cached_manifest_without_epoch_mismatch() {
        let project_root = temp_project_dir("git-secondary-guard", "git-secondary-project");
        std::fs::write(project_root.join("committed.txt"), b"already in HEAD").unwrap();
        git(&project_root, &["init", "-q"]);
        git(&project_root, &["add", "."]);
        git(&project_root, &["commit", "-q", "-m", "init"]);

        let registry: WatchRegistry = Arc::new(TokioMutex::new(HashMap::new()));
        let ensure = ensure_watch(&project_root.display().to_string(), &registry).await;
        assert_eq!(ensure["ok"], true, "响应: {ensure}");

        // ensure-watch 之后才创建——cached manifest 完全不知道它，**且这里故意不碰
        // `manifest_invalidation_epoch`**，逼这条测试只能靠统一 L∪R 对账发现它。
        std::fs::write(project_root.join("a.txt"), b"match a").unwrap();
        std::fs::write(project_root.join("b.txt"), b"match b").unwrap();
        std::fs::write(project_root.join("c.txt"), b"match c").unwrap();
        std::fs::create_dir_all(project_root.join("newmodule/src")).unwrap();
        std::fs::write(project_root.join("newmodule/src/New.kt"), b"class New").unwrap();

        // 远端已有其它文件（含内容身份），只有 New.kt 是新的——对账后只有它进 upsert。
        // 4 个匹配 + 1 个新增，1/5 = 0.2 低于 0.4 阈值，走 changeset。
        let config_entry = manifest_entry_json(&project_root, ".forge/config.toml");
        let existing_a = manifest_entry_json(&project_root, "a.txt");
        let existing_b = manifest_entry_json(&project_root, "b.txt");
        let existing_c = manifest_entry_json(&project_root, "c.txt");
        let router = Router::new()
            .route("/v1/sync/{project}/workspace-init", put(|| async { Json(serde_json::json!({"syncRulesHash": "irrelevant", "manifestVersion": 1, "rebuilt": false})) }))
            .route("/v1/sync/{project}/manifest/version", get(|| async { Json(serde_json::json!({"manifestVersion": 999})) }))
            .route(
                "/v1/sync/{project}/manifest",
                get(move || {
                    let entries = vec![config_entry.clone(), existing_a.clone(), existing_b.clone(), existing_c.clone()];
                    async move { Json(serde_json::json!({"manifestVersion": 999, "entries": entries})) }
                }),
            )
            .route("/v1/sync/{project}/git/refs", get(|| async { Json(serde_json::json!({"refs": {}})) })) // runner 对这个 repo 一无所知，逼一次真实 bundle 推送。
            .route("/v1/sync/{project}/git-bundle", post(|_body: axum::body::Bytes| async { Json(serde_json::json!({"applied": true, "tip": "0000000"})) }))
            .route("/v1/sync/{project}/git-base", post(|Json(_body): Json<serde_json::Value>| async { Json(serde_json::json!({"manifestVersion": 10})) }))
            .route(
                "/v1/sync/{project}/changeset",
                post(|mut multipart: Multipart| async move {
                    let mut upserts: Vec<String> = Vec::new();
                    while let Some(field) = multipart.next_field().await.expect("解析 multipart part 失败") {
                        if field.name() == Some("meta") {
                            let bytes = field.bytes().await.expect("读取 meta part 失败");
                            let meta: serde_json::Value = serde_json::from_slice(&bytes).expect("meta part 不是合法 JSON");
                            upserts = meta.get("upserts").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|item| item.get("path")?.as_str().map(str::to_string)).collect()).unwrap_or_default();
                        }
                    }
                    assert!(
                        upserts.contains(&"newmodule/src/New.kt".to_string()),
                        "changeset 的 upserts 必须包含 git 路径独立发现的新文件，实际: {upserts:?}"
                    );
                    Json(serde_json::json!({"manifestVersion": 11}))
                }),
            );
        let base = spawn_fake_runner(router).await;

        let resp = sync_now(&project_root.display().to_string(), "run_x", &base, &registry, Some("tok"), 0.4).await;

        assert_eq!(resp["ok"], true, "响应: {resp}");
        assert_eq!(resp["manifestVersion"], 11, "应该是 changeset 端点返回的版本号");

        let mut guard = registry.lock().await;
        for (_, project) in guard.drain() {
            project.engine.stop().await;
        }
        drop(guard);
        let _ = std::fs::remove_dir_all(&project_root);
    }

    /// d4ae336 的敌意复核回归：daemon 的 WatchEngine 按 ensure-watch 当时的 exclude 创建，
    /// sync-now 会重新读取当前配置。规则在 daemon 生命周期内从「排除 kept.txt」改为「不排除」
    /// 时，旧 watcher manifest 里没有本地实际存在的 kept.txt；runner 的 git-base 却按新规则
    /// 重建 remote manifest、会包含它。若继续混用 old local + new exclude，新 remote 对称循环
    /// 会把 kept.txt 误判成 delete。修复必须按当前规则重扫 local，且测试直接检查 multipart
    /// deletes，不接受只看 pushedFiles/成功状态这种会被假绿骗过的判据。
    #[tokio::test(flavor = "multi_thread")]
    async fn sync_now_refreshes_local_manifest_when_exclude_rules_change() {
        let project_root = temp_project_dir("sync-now-exclude-drift", "exclude-drift-project");
        let config_path = project_root.join(".forge/config.toml");
        std::fs::write(
            &config_path,
            "name = \"exclude-drift-project\"\n[sync]\nexclude = [\".git\", \".git/**\", \"kept.txt\"]\n",
        )
        .unwrap();
        std::fs::write(project_root.join("kept.txt"), b"this file exists locally and must not be deleted remotely").unwrap();
        git(&project_root, &["init", "-q"]);
        git(&project_root, &["add", "."]);
        git(&project_root, &["commit", "-q", "-m", "init"]);

        let registry: WatchRegistry = Arc::new(TokioMutex::new(HashMap::new()));
        let ensure = ensure_watch(&project_root.display().to_string(), &registry).await;
        assert_eq!(ensure["ok"], true, "响应: {ensure}");
        let canonical_root = std::fs::canonicalize(&project_root).unwrap();
        {
            let guard = registry.lock().await;
            let watched = guard.get(&canonical_root).expect("ensure-watch 后应存在 registry 记录");
            let manifest = watched.engine.manifest.lock().expect("manifest 锁中毒");
            assert!(
                !manifest.entries.contains_key("kept.txt"),
                "旧 exclude 下 watcher manifest 不应收录 kept.txt: {:?}",
                manifest.entries.keys().collect::<Vec<_>>()
            );
        }

        // 热改规则但不重启/重建 watcher。sync-now 读到新配置，registry 里的 WatchEngine 仍是旧规则。
        std::fs::write(
            &config_path,
            "name = \"exclude-drift-project\"\n[sync]\nexclude = [\".git\", \".git/**\"]\n",
        )
        .unwrap();
        let kept_entry = manifest_entry_json(&project_root, "kept.txt");

        let router = Router::new()
            .route("/v1/sync/{project}/workspace-init", put(|| async { Json(serde_json::json!({"syncRulesHash": "irrelevant", "manifestVersion": 2, "rebuilt": true})) }))
            .route("/v1/sync/{project}/git/refs", get(|| async { Json(serde_json::json!({"refs": {}})) }))
            .route("/v1/sync/{project}/git-bundle", post(|_body: axum::body::Bytes| async { Json(serde_json::json!({"applied": true, "tip": "0000000"})) }))
            .route("/v1/sync/{project}/git-base", post(|Json(_body): Json<serde_json::Value>| async { Json(serde_json::json!({"manifestVersion": 3})) }))
            .route("/v1/sync/{project}/manifest/version", get(|| async { Json(serde_json::json!({"manifestVersion": 3})) }))
            .route(
                "/v1/sync/{project}/manifest",
                get(move || {
                    let kept_entry = kept_entry.clone();
                    async move { Json(serde_json::json!({"manifestVersion": 3, "entries": [kept_entry]})) }
                }),
            )
            .route(
                "/v1/sync/{project}/changeset",
                post(|mut multipart: Multipart| async move {
                    let mut meta_json: Option<serde_json::Value> = None;
                    while let Some(field) = multipart.next_field().await.expect("解析 multipart part 失败") {
                        if field.name() == Some("meta") {
                            let bytes = field.bytes().await.expect("读取 meta part 失败");
                            meta_json = Some(serde_json::from_slice(&bytes).expect("meta part 不是合法 JSON"));
                        }
                    }
                    let meta = meta_json.expect("缺少 meta part");
                    let deletes: Vec<&str> = meta["deletes"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
                    assert!(
                        !deletes.contains(&"kept.txt"),
                        "kept.txt 本地真实存在；旧 watcher 漏收录不等于用户删除，不能进入 deletes: {meta}"
                    );
                    Json(serde_json::json!({"manifestVersion": 4}))
                }),
            );
        let base = spawn_fake_runner(router).await;

        let resp = sync_now(&project_root.display().to_string(), "run_x", &base, &registry, Some("tok"), 2.0).await;
        assert_eq!(resp["ok"], true, "响应: {resp}");

        let mut guard = registry.lock().await;
        for (_, project) in guard.drain() {
            project.engine.stop().await;
        }
        drop(guard);
        let _ = std::fs::remove_dir_all(&project_root);
    }

    /// 【deploy-runner 真实环境复测发现的阻塞，核心回归测试】目录数超过 macOS 安全上限
    /// （真实创建 `MACOS_WATCH_COUNT_SAFE_LIMIT + 1` 个空目录，不是 mock）、但本地是可用
    /// git 仓库的工程——`ensure-watch` 应该降级成功（`ok:true` + `watchDisabled:true`），
    /// 不是硬失败；**核心断言**：`sync-now` 在这种"没有任何 watch 注册"的情况下依然能跑通
    /// git 基线路径。这条测试很快，不是巧合，跟 `register_watches_rejects_when_directory_
    /// count_exceeds_the_macos_safe_limit` 是同一个理由：超限检查在第一次真实 `.watch()`
    /// 调用之前就生效，3501 个目录不会真的挨个注册一遍。
    ///
    /// 额外锁住这次顺带修的正确性缺口：`ensure-watch` **之后**才新建的 `uncommitted.txt`
    /// 必须被 `sync-now` 正确识别成需要推送的 upsert——如果 `sync_now` 直接复用
    /// registry 里那份 `ensure-watch` 时刻的陈旧 manifest 快照（没有活跃 watcher 维护它），
    /// `gitlocal::diff_via_git_status` 会因为陈旧快照里没有这个路径而把它误判成 delete，
    /// 这个真实新建的文件会被完全静默地漏传——这正是本模块"宁可多传不能少传"要防的场景。
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "multi_thread")]
    async fn sync_now_works_via_git_base_when_watch_is_disabled_due_to_directory_count() {
        let project_root = temp_project_dir("sync-now-watch-disabled", "watch-disabled-project");
        std::fs::write(project_root.join("committed.txt"), b"already in HEAD").unwrap();
        git(&project_root, &["init", "-q"]);
        git(&project_root, &["add", "."]);
        git(&project_root, &["commit", "-q", "-m", "init"]);
        for i in 0..(crate::watch::register::MACOS_WATCH_COUNT_SAFE_LIMIT + 1) {
            std::fs::create_dir_all(project_root.join(format!("d{i}"))).unwrap();
        }

        let registry: WatchRegistry = Arc::new(TokioMutex::new(HashMap::new()));

        let start = std::time::Instant::now();
        let ensure = ensure_watch(&project_root.display().to_string(), &registry).await;
        let elapsed = start.elapsed();
        assert_eq!(ensure["ok"], true, "目录数超限但 git 可用时，ensure-watch 应该降级成功而不是硬失败: {ensure}");
        assert_eq!(ensure["watchDisabled"], true, "响应应该如实标注这次是降级状态: {ensure}");
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "降级应该在真正调用 .watch() 之前发生——3501 个目录真的挨个 watch 一遍要跑好几分钟，实测耗时: {elapsed:?}"
        );

        // 【status/debug-state 必须能看到"降级过"这件事】不能让用户看到一个 entryCount
        // 正常的工程,实际上完全没有后台文件监听却毫无察觉。`snapshot_watching` 是
        // `status`/`debug-state` 两个接口共用的同一份快照逻辑，直接调它就是在验证这两个
        // 接口真实会展示的数据，不是另起一套断言。
        let watching = snapshot_watching(&registry).await;
        assert_eq!(watching.len(), 1);
        assert!(watching[0].watch_disabled, "status/debug-state 里也应该看到这次降级: {watching:?}");

        // 【#107】重复 ensure-watch 走幂等返回，也要带 watchDisabled——调用方（重复发
        // ensure-watch 的 CLI）不能只有首次调用才看得到降级状态。
        let second_ensure = ensure_watch(&project_root.display().to_string(), &registry).await;
        assert_eq!(second_ensure["ok"], true);
        assert_eq!(second_ensure["watchDisabled"], true, "幂等返回也应该带 watchDisabled: {second_ensure}");

        // ensure-watch 之后才新建的文件——没有任何活跃 watcher 会发现它，靠 sync-now
        // 自己重新扫描本地状态来兜底。
        std::fs::write(project_root.join("uncommitted.txt"), b"created after ensure-watch, watcher never saw it").unwrap();

        let manifest_endpoint_calls = Arc::new(AtomicUsize::new(0));
        let manifest_endpoint_calls_for_route = manifest_endpoint_calls.clone();
        let manifest_version_endpoint_calls = Arc::new(AtomicUsize::new(0));
        let manifest_version_endpoint_calls_for_route = manifest_version_endpoint_calls.clone();
        // 远端已有 HEAD 内容（含内容身份）；uncommitted.txt 是新增——对账后只有它进 upsert。
        let config_entry = manifest_entry_json(&project_root, ".forge/config.toml");
        let committed_entry = manifest_entry_json(&project_root, "committed.txt");
        let router = Router::new()
            .route("/v1/sync/{project}/workspace-init", put(|| async { Json(serde_json::json!({"syncRulesHash": "irrelevant", "manifestVersion": 1, "rebuilt": false})) }))
            .route(
                "/v1/sync/{project}/manifest/version",
                get(move || {
                    let calls = manifest_version_endpoint_calls_for_route.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"manifestVersion": 999}))
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/manifest",
                get(move || {
                    let calls = manifest_endpoint_calls_for_route.clone();
                    let entries = vec![config_entry.clone(), committed_entry.clone()];
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"manifestVersion": 999, "entries": entries}))
                    }
                }),
            )
            .route("/v1/sync/{project}/git/refs", get(|| async { Json(serde_json::json!({"refs": {}})) }))
            .route("/v1/sync/{project}/git-bundle", post(|_body: axum::body::Bytes| async { Json(serde_json::json!({"applied": true, "tip": "0000000"})) }))
            .route("/v1/sync/{project}/git-base", post(|Json(_body): Json<serde_json::Value>| async { Json(serde_json::json!({"manifestVersion": 10})) }))
            .route(
                "/v1/sync/{project}/changeset",
                post(|mut multipart: Multipart| async move {
                    let mut upserts: Vec<String> = Vec::new();
                    while let Some(field) = multipart.next_field().await.expect("解析 multipart part 失败") {
                        if field.name() == Some("meta") {
                            let bytes = field.bytes().await.expect("读取 meta part 失败");
                            let meta: serde_json::Value = serde_json::from_slice(&bytes).expect("meta part 不是合法 JSON");
                            upserts = meta.get("upserts").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|item| item.get("path")?.as_str().map(str::to_string)).collect()).unwrap_or_default();
                        }
                    }
                    assert_eq!(
                        upserts,
                        vec!["uncommitted.txt".to_string()],
                        "ensure-watch 之后才新建的文件必须出现在 upserts 里——如果这里是空的，说明 sync_now 复用了陈旧的 manifest 快照，把真实新建的文件静默漏传了"
                    );
                    Json(serde_json::json!({"manifestVersion": 11}))
                }),
            );
        let base = spawn_fake_runner(router).await;

        let resp = sync_now(&project_root.display().to_string(), "run_x", &base, &registry, Some("tok"), 0.4).await;

        assert_eq!(resp["ok"], true, "watch 降级不应该让 sync-now 跑不通: {resp}");
        assert_eq!(resp["manifestVersion"], 11);
        assert_eq!(resp["pushedFiles"], 1, "只有 uncommitted.txt 一个文件需要推送");
        assert_eq!(
            manifest_version_endpoint_calls.load(Ordering::SeqCst),
            1,
            "每次 sync 先问一次 manifest/version（版本门控的前置查询）"
        );
        assert_eq!(
            manifest_endpoint_calls.load(Ordering::SeqCst),
            1,
            "首次同步无缓存，必须拉一次全量 remote manifest（「从未跟踪且已删」的文件只有 remote \
             账本能发现）；拉一次 manifest 不等于退回 mtime-diff 兜底路径，对齐和 changeset 推送走的还是 \
             git 基线。== 1 是无缓存首同步，不是版本门控失效；后续 version 没变时 0 次全量由 \
             sync_now_reuses_cached_manifest_when_version_is_unchanged 钉住"
        );

        let mut guard = registry.lock().await;
        for (_, project) in guard.drain() {
            project.engine.stop().await;
        }
        drop(guard);
        let _ = std::fs::remove_dir_all(&project_root);
    }

    /// 跟上一条测试对称的另一半：目录数同样超限，但本地**不是** git 仓库——没有 git 基线
    /// 路径兜底，watcher 是唯一的变更检测手段，`ensure-watch` 必须维持硬失败，不能把
    /// "降级"这个口子扩大到它不适用的场景。
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn ensure_watch_still_fails_when_directory_count_exceeds_limit_and_git_is_unavailable() {
        let project_root = temp_project_dir("ensure-watch-no-git-over-limit", "no-git-over-limit-project");
        for i in 0..(crate::watch::register::MACOS_WATCH_COUNT_SAFE_LIMIT + 1) {
            std::fs::create_dir_all(project_root.join(format!("d{i}"))).unwrap();
        }
        // 故意不 git init——这个工程压根不是 git 仓库。

        let registry: WatchRegistry = Arc::new(TokioMutex::new(HashMap::new()));
        let ensure = ensure_watch(&project_root.display().to_string(), &registry).await;

        assert_eq!(ensure["ok"], false, "目录数超限且本地不是 git 仓库时，没有安全的降级路径，应该维持硬失败: {ensure}");
        assert!(
            ensure["error"].as_str().unwrap_or_default().contains("git"),
            "错误信息应该说明是因为没有 git 兜底才拒绝的，不是一个笼统的失败: {ensure}"
        );

        let watching = snapshot_watching(&registry).await;
        assert_eq!(watching.len(), 0, "硬失败之后不应该有任何工程被注册进 registry");

        let _ = std::fs::remove_dir_all(&project_root);
    }

    /// 上一条测试锁住了"git 可用时优先走 git 基线"这条主路径，这条锁住另一半："git 层
    /// 自己放弃"（这里用两次 `BUNDLE_INVALID` 模拟，`gitlocal::sync_via_git` 的既有行为
    /// 是退化重推一次仍败就返回 `FallBackToFullTar`）时，`sync_now` 应该走全量 tar 兜底
    /// （真的调用 POST full 端点），不是退回 manifest-diff changeset、更不是直接报错中断
    /// 整次同步——#106 把 FallBackToFullTar 的字面语义（"该走全量 tar 了"）真正落地。
    #[tokio::test(flavor = "multi_thread")]
    async fn sync_now_uses_full_tar_when_git_layer_gives_up() {
        let project_root = temp_project_dir("sync-now-git-giveup", "git-giveup-project");
        std::fs::write(project_root.join("committed.txt"), b"already in HEAD").unwrap();
        git(&project_root, &["init", "-q"]);
        git(&project_root, &["add", "."]);
        git(&project_root, &["commit", "-q", "-m", "init"]);

        let registry: WatchRegistry = Arc::new(TokioMutex::new(HashMap::new()));
        let ensure = ensure_watch(&project_root.display().to_string(), &registry).await;
        assert_eq!(ensure["ok"], true, "响应: {ensure}");

        let full_calls = Arc::new(AtomicUsize::new(0));
        let full_calls_for_route = full_calls.clone();

        let router = Router::new()
            .route("/v1/sync/{project}/workspace-init", put(|| async { Json(serde_json::json!({"syncRulesHash": "irrelevant", "manifestVersion": 1, "rebuilt": false})) }))
            .route(
                "/v1/sync/{project}/full",
                post(move |_body: axum::body::Bytes| {
                    let calls = full_calls_for_route.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"manifestVersion": 42}))
                    }
                }),
            )
            .route("/v1/sync/{project}/git/refs", get(|| async { Json(serde_json::json!({"refs": {}})) }))
            .route(
                "/v1/sync/{project}/git-bundle",
                post(|_body: axum::body::Bytes| async {
                    // 两次都报 BUNDLE_INVALID——sync_via_git 退化重推一次（自包含 bundle）
                    // 仍然失败，应该返回 FallBackToFullTar，不是硬错误。
                    (axum::http::StatusCode::UNPROCESSABLE_ENTITY, Json(serde_json::json!({"error": "rejected", "code": "BUNDLE_INVALID"}))).into_response()
                }),
            );
        let base = spawn_fake_runner(router).await;

        let resp = sync_now(&project_root.display().to_string(), "run_x", &base, &registry, Some("tok"), 0.4).await;

        assert_eq!(resp["ok"], true, "git 层放弃应该走全量 tar 兜底，而不是报错: {resp}");
        assert_eq!(resp["manifestVersion"], 42, "应该用 full 端点返回的新版本号");
        assert_eq!(full_calls.load(Ordering::SeqCst), 1, "git 层放弃之后应该真的走了一次 POST full 全量 tar");

        let mut guard = registry.lock().await;
        for (_, project) in guard.drain() {
            project.engine.stop().await;
        }
        drop(guard);
        let _ = std::fs::remove_dir_all(&project_root);
    }

    /// 【真实跑通时发现的问题，锁定测试】真实起 daemon + 真实 runner 手动验证 create/
    /// modify/delete 三种变化时，delete-only 的场景暴露了一个真实 bug：`pushedFiles`
    /// 第一版只数 `diff.upserts.len()`，本地删除一个 runner 已知的文件时响应报
    /// `pushedFiles: 0`——文件确实从 runner workspace 消失了（删除请求真的生效了），但
    /// 响应看起来像什么都没做。这条测试专门覆盖"diff 只有 delete、没有 upsert"这一种
    /// 组合，断言 `pushedFiles` 反映的是 `diff.total_changed()`（这里是 1），不是
    /// `diff.upserts.len()`（那会是 0，即使 changeset 真的被调用、真的删除生效了）。
    #[tokio::test(flavor = "multi_thread")]
    async fn sync_now_counts_deletes_towards_pushed_files_not_just_upserts() {
        let project_root = temp_project_dir("sync-now-delete-only-diff", "delete-only-diff-project");
        let registry: WatchRegistry = Arc::new(TokioMutex::new(HashMap::new()));
        let ensure = ensure_watch(&project_root.display().to_string(), &registry).await;
        assert_eq!(ensure["ok"], true, "响应: {ensure}");

        let config_entry = manifest_entry_json(&project_root, ".forge/config.toml");

        let router = Router::new()
            .route("/v1/sync/{project}/workspace-init", put(|| async { Json(serde_json::json!({"syncRulesHash": "irrelevant", "manifestVersion": 1, "rebuilt": false})) }))
            .route("/v1/sync/{project}/manifest/version", get(|| async { Json(serde_json::json!({"manifestVersion": 5})) }))
            .route(
                "/v1/sync/{project}/manifest",
                get(move || {
                    // runner 认识 .forge/config.toml（本地也有，跟本地状态一致，不该算
                    // upsert）——外加一个本地已经不存在的 gone.txt，只有它应该出现在
                    // diff.deletes 里。
                    let config_entry = config_entry.clone();
                    async move {
                        Json(serde_json::json!({
                            "manifestVersion": 5,
                            "entries": [config_entry, {"kind": "file", "path": "gone.txt", "mode": 420, "mtimeMs": 1, "size": 1}]
                        }))
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/changeset",
                post(|mut multipart: Multipart| async move {
                    let mut meta_json: Option<serde_json::Value> = None;
                    while let Some(field) = multipart.next_field().await.expect("解析 multipart part 失败") {
                        if field.name() == Some("meta") {
                            let bytes = field.bytes().await.expect("读取 meta part 失败");
                            meta_json = Some(serde_json::from_slice(&bytes).expect("meta part 不是合法 JSON"));
                        }
                    }
                    let meta = meta_json.expect("缺少 meta part");
                    assert_eq!(meta["upserts"].as_array().unwrap().len(), 0, "本地跟 runner 在 .forge/config.toml 上状态一致，不应该出现在 upserts 里");
                    assert_eq!(meta["deletes"], serde_json::json!(["gone.txt"]));
                    Json(serde_json::json!({"manifestVersion": 6}))
                }),
            );
        let base = spawn_fake_runner(router).await;

        // 阈值给 2.0 强制走 changeset——这条测试专门验证 changeset 的 delete 计数，
        // 不该被 #102 的 should_use_full 退化分走。
        let resp = sync_now(&project_root.display().to_string(), "run_x", &base, &registry, Some("tok"), 2.0).await;

        assert_eq!(resp["ok"], true, "响应: {resp}");
        assert_eq!(resp["pushedFiles"], 1, "delete-only 的 diff，pushedFiles 应该是 1（total_changed），不是 0（只数 upserts 会是这个错误值）");

        let mut guard = registry.lock().await;
        for (_, project) in guard.drain() {
            project.engine.stop().await;
        }
        drop(guard);
        let _ = std::fs::remove_dir_all(&project_root);
    }

    /// 三段网络往返（workspace-init/manifest/changeset）里任何一段被拒绝，`sync-now`
    /// 都应该把拒绝原样透传出来，不是吞掉或者伪装成成功——这里覆盖 `manifest` 端点被拒绝
    /// 的情况（另外两段是完全一样的 match 分支结构，不重复各测一遍）。
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn sync_now_propagates_a_rejected_manifest_request_with_materialization_report() {
        let project_root = temp_project_dir("sync-now-manifest-rejected", "manifest-rejected-project");
        let external = std::env::temp_dir().join(format!("forge-client-test-daemon-manifest-rejected-source-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&external);
        std::fs::create_dir_all(&external).unwrap();
        std::fs::write(external.join("dep.bin"), b"dependency").unwrap();
        std::os::unix::fs::symlink(external.join("dep.bin"), project_root.join("dep-link")).unwrap();
        let registry: WatchRegistry = Arc::new(TokioMutex::new(HashMap::new()));
        let ensure = ensure_watch(&project_root.display().to_string(), &registry).await;
        assert_eq!(ensure["ok"], true);

        let router = Router::new()
            .route("/v1/sync/{project}/workspace-init", put(|| async { Json(serde_json::json!({"syncRulesHash": "irrelevant", "manifestVersion": 1, "rebuilt": false})) }))
            .route("/v1/sync/{project}/manifest/version", get(|| async { Json(serde_json::json!({"manifestVersion": 1})) }))
            .route(
                "/v1/sync/{project}/manifest",
                get(|| async { (axum::http::StatusCode::CONFLICT, Json(serde_json::json!({"error": "rules hash 不匹配", "code": "RULES_HASH_MISMATCH"}))).into_response() }),
            );
        let base = spawn_fake_runner(router).await;

        let resp = sync_now(&project_root.display().to_string(), "run_x", &base, &registry, Some("tok"), 0.4).await;

        assert_eq!(resp["ok"], false, "响应: {resp}");
        assert!(resp["error"].as_str().unwrap().contains("RULES_HASH_MISMATCH"), "响应: {resp}");
        let materialization = resp["materialization"].as_object().expect("daemon 错误响应必须带 materialization");
        assert_eq!(materialization["external_links"].as_array().unwrap().len(), 1, "响应: {resp}");
        assert_eq!(materialization["logical_expanded_bytes"], 10, "响应: {resp}");

        let mut guard = registry.lock().await;
        for (_, project) in guard.drain() {
            project.engine.stop().await;
        }
        drop(guard);
        let _ = std::fs::remove_dir_all(&project_root);
        let _ = std::fs::remove_dir_all(&external);
    }

    /// 非 git 工程在 `sync-now` 前会强制 fresh scan；如果 fresh report 没有回填到统一错误出口，
    /// 后面的 manifest/version 拒绝会错误地附上 ensure-watch 时的旧空报告。
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(unix)]
    async fn sync_now_uses_fresh_materialization_report_on_pre_manifest_error() {
        let project_root = temp_project_dir("sync-now-fresh-report", "fresh-report-project");
        let registry: WatchRegistry = Arc::new(TokioMutex::new(HashMap::new()));
        let ensure = ensure_watch(&project_root.display().to_string(), &registry).await;
        assert_eq!(ensure["ok"], true, "首次 ensure-watch 应成功: {ensure}");

        let external = short_temp_dir("sync-now-fresh-report-source");
        std::fs::write(external.join("dep.bin"), b"dependency").unwrap();
        std::os::unix::fs::symlink(external.join("dep.bin"), project_root.join("dep-link")).unwrap();

        let router = Router::new()
            .route(
                "/v1/sync/{project}/workspace-init",
                put(|| async { Json(serde_json::json!({"syncRulesHash": "irrelevant", "manifestVersion": 1, "rebuilt": false})) }),
            )
            .route(
                "/v1/sync/{project}/manifest/version",
                get(|| async {
                    (
                        axum::http::StatusCode::CONFLICT,
                        Json(serde_json::json!({"error": "manifest unavailable", "code": "MANIFEST_UNAVAILABLE"})),
                    )
                        .into_response()
                }),
            );
        let base = spawn_fake_runner(router).await;
        let response = sync_now(&project_root.display().to_string(), "run_x", &base, &registry, Some("tok"), 0.4).await;

        assert_eq!(response["ok"], false, "响应: {response}");
        assert!(response["error"].as_str().unwrap().contains("MANIFEST_UNAVAILABLE"), "响应: {response}");
        assert_eq!(response["materialization"]["external_links"].as_array().unwrap().len(), 1, "必须使用 fresh report: {response}");
        assert_eq!(response["materialization"]["logical_expanded_bytes"], 10, "必须使用 fresh report: {response}");

        let old = registry.lock().await.drain().next().map(|(_, project)| project);
        if let Some(old) = old {
            old.engine.stop().await;
        }
        let _ = std::fs::remove_dir_all(&project_root);
        let _ = std::fs::remove_dir_all(&external);
    }

    /// full tar 构造失败但错误本身没有 `EffectiveSourcePlanError` 时，仍应回退到传入 local
    /// 的最新 materialization report；不能把已有报告错误地降级成 external_links=0。
    #[tokio::test(flavor = "multi_thread")]
    async fn push_full_tar_falls_back_to_input_materialization_report_on_build_error() {
        let project_root = temp_project_dir("full-tar-report-fallback", "full-tar-report-project");
        let mut local = crate::sync::LocalManifest::default();
        local.entries.insert(
            "missing.bin".to_string(),
            crate::sync::manifest::LocalEntry::File { mtime_ms: 1, size: 10, mode: 0o644, content_hash: None },
        );
        local.materialization = crate::sync::MaterializationReport {
            external_links: vec![crate::sync::manifest::MaterializedLinkReport {
                logical_path: "dep-link".to_string(),
                link_target: "missing.bin".into(),
                resolved_source: "/tmp/missing.bin".into(),
                output_files: 1,
                logical_bytes: 10,
                unique_source_bytes: 10,
                outcome: "ok".to_string(),
                error: None,
            }],
            unique_source_bytes: 10,
            logical_expanded_bytes: 10,
        };
        let exclude = crate::config::ProjectSyncConfig::default().build_exclude_globset().unwrap();
        let runner = crate::api::HttpRunnerTransport::new("http://127.0.0.1:1".to_string(), "run_test", "token_test", None);

        let test_project_cfg: crate::config::ProjectConfig =
            toml::from_str("name = \"full-tar-report-project\"\n").unwrap();
        let response = push_full_tar(
            &runner,
            &test_project_cfg,
            "rules-hash",
            &project_root,
            &local,
            &exclude,
            1024,
        )
        .await;

        assert_eq!(response["ok"], false, "构造失败应返回错误: {response}");
        assert!(response["error"].as_str().unwrap().contains("构造全量 tar 失败"), "响应: {response}");
        assert_eq!(response["materialization"]["external_links"].as_array().unwrap().len(), 1, "必须回退到输入 local 的报告: {response}");
        assert_eq!(response["materialization"]["logical_expanded_bytes"], 10, "必须保留输入 local 的报告内容: {response}");

        let _ = std::fs::remove_dir_all(&project_root);
    }

    /// docs「拿不到 flock 说明已有实例，直接退出」——同一份锁文件被两个独立的 `RwLock`
    /// 句柄竞争（跟两个真实进程互相竞争是同一个操作系统机制，这里用同进程两个文件句柄做
    /// 快速回归；两个真实进程互相竞争的验证见交付报告里的真实二进制记录，`cargo test`
    /// 覆盖不到"两个真实进程"这个维度，但覆盖得到 flock 语义本身）。
    #[test]
    fn second_instance_cannot_acquire_the_lock_while_the_first_holds_it() {
        let dir = std::env::temp_dir().join(format!("forge-client-test-daemon-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let lock_path = dir.join("daemon.lock");

        let file1 = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(&lock_path).unwrap();
        let file2 = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(&lock_path).unwrap();
        let mut lock1 = fd_lock::RwLock::new(file1);
        let mut lock2 = fd_lock::RwLock::new(file2);

        let _guard1 = lock1.try_write().expect("第一个实例应该能拿到锁");
        let second = lock2.try_write();
        assert!(second.is_err(), "第一个实例持有锁时，第二个实例不应该也能拿到");
        assert_eq!(second.unwrap_err().kind(), std::io::ErrorKind::WouldBlock);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **测试里唯一的连接入口**——两个平台共用（unix socket / windows named pipe 的差异
    /// 全部落在 `transport` 里，测试不该知道自己是哪一种）。
    async fn connect(sock_path: &Path) -> std::io::Result<IpcStream> {
        IpcStream::connect(&IpcEndpoint::from(sock_path)).await
    }

    async fn wait_for_socket(sock_path: &Path) {
        for _ in 0..50 {
            if connect(sock_path).await.is_ok() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("等待 daemon IPC 端点就绪超时: {}", sock_path.display());
    }

    async fn stop_and_join(
        sock_path: &Path,
        server: tokio::task::JoinHandle<Result<RunOutcome>>,
    ) -> RunOutcome {
        let mut stream = connect(sock_path).await.expect("stop 前应该还能连上");
        let resp = send_and_receive(&mut stream, &RequestEnvelope::new(Request::Stop))
            .await
            .expect("stop 请求不应失败");
        assert_eq!(resp["ok"], true);
        drop(stream);
        server.await.expect("server task 不应该 panic").expect("run_with_paths 不应该返回 Err")
    }

    #[tokio::test]
    async fn p2_2_daemon_sync_now_blocks_untracked_and_git_committed_secret_with_zero_bytes_uploaded() {
        use axum::{Json, Router, routing::{get, post, put}};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let upload_calls = Arc::new(AtomicUsize::new(0));
        let u1 = upload_calls.clone();
        let u2 = upload_calls.clone();
        let u3 = upload_calls.clone();
        let u4 = upload_calls.clone();
        let app = Router::new()
            .route(
                "/v1/sync/{project}/workspace-init",
                put(|| async { Json(serde_json::json!({"syncRulesHash": "sha256:test", "manifestVersion": 1, "rebuilt": false})) }),
            )
            .route(
                "/v1/sync/{project}/manifest",
                get(|| async { Json(serde_json::json!({"manifestVersion": 1, "entries": []})) }),
            )
            .route(
                "/v1/sync/{project}/changeset",
                post(move || {
                    let ctr = u1.clone();
                    async move {
                        ctr.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"manifestVersion": 2}))
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/full",
                post(move || {
                    let ctr = u2.clone();
                    async move {
                        ctr.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"manifestVersion": 2}))
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/git/bundle",
                post(move || {
                    let ctr = u3.clone();
                    async move {
                        ctr.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"ok": true}))
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/git/refs",
                get(move || {
                    let ctr = u4.clone();
                    async move {
                        ctr.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"refs": {}}))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let http_url = format!("http://{addr}");

        let write_project_with_audit = |root: &Path, exclude_p12: bool| {
            std::fs::create_dir_all(root.join(".forge/plugins/audit-guard")).unwrap();
            let exclude_block = if exclude_p12 {
                "exclude = [\"**/*.p12\"]\n"
            } else {
                "exclude = []\n"
            };
            std::fs::write(
                root.join(".forge/config.toml"),
                format!(
                    r#"name = "daemon-audit-demo"
manager_url = "http://127.0.0.1:1"
token = "fgp_test"
[sync]
{exclude_block}
[plugins.audit-guard]
enabled = true
source = "workspace"
command = ["node", ".forge/plugins/audit-guard/plugin.cjs"]
"#
                ),
            )
            .unwrap();
            std::fs::write(
                root.join(".forge/plugins/audit-guard/plugin.cjs"),
                r#"#!/usr/bin/env node
const fs = require("fs");
const cmd = process.argv[2];
if (cmd === "manifest") {
  console.log(JSON.stringify({protocolVersion: 2, name: "audit-guard", version: "0.1.0", capabilities: ["sync.audit"], actions: [], tools: []}));
  process.exit(0);
}
if (cmd === "invoke" && process.argv[3] === "sync.audit") {
  const req = JSON.parse(fs.readFileSync(0, "utf8"));
  const v = [];
  const raw = fs.readFileSync(req.manifestPathsFile, "utf8").replace(/\r?\n$/, "");
  const lines = raw ? raw.split(/\r?\n/) : [];
  for (const line of lines) {
    const i1 = line.indexOf("\t");
    const i2 = i1 >= 0 ? line.indexOf("\t", i1 + 1) : -1;
    const rel = i2 >= 0 ? line.slice(i2 + 1) : line;
    if (rel.toLowerCase().endsWith(".p12")) {
      v.push({path: rel, rule: "no-p12", reason: "禁止上传私钥"});
    }
  }
  console.log(JSON.stringify({decision: v.length ? "deny" : "allow", violations: v}));
  process.exit(0);
}
process.exit(2);
"#,
            )
            .unwrap();
        };

        // 1. 非 git 工程工作区含未排除 leak.p12 => daemon sync_now 拦截且上传 0 字节
        let root_nongit = std::env::temp_dir().join(format!(
            "forge-client-test-daemon-p2-2-nongit-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root_nongit);
        std::fs::create_dir_all(&root_nongit).unwrap();
        write_project_with_audit(&root_nongit, false);
        std::fs::write(root_nongit.join("leak.p12"), "SECRET").unwrap();

        let registry: WatchRegistry = Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
        let ew1 = ensure_watch(&root_nongit.display().to_string(), &registry).await;
        assert_eq!(ew1["ok"], true, "{ew1}");
        let resp1 = sync_now(&root_nongit.display().to_string(), "run_1", &http_url, &registry, Some("fgp_test"), 0.4).await;
        assert_eq!(resp1["ok"], false, "daemon sync_now 非 git 路径必须拦截 leak.p12: {resp1}");
        assert!(resp1["error"].as_str().unwrap_or("").contains("leak.p12"), "{resp1}");
        assert_eq!(upload_calls.load(Ordering::SeqCst), 0, "daemon 拦截后上传计数必须严格为 0");
        let _ = std::fs::remove_dir_all(&root_nongit);

        // 2. git 工程中已误 commit 入 HEAD 的 committed-leak.p12（即使 [sync].exclude 排除了 **/*.p12）
        let root_git = std::env::temp_dir().join(format!(
            "forge-client-test-daemon-p2-2-git-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root_git);
        std::fs::create_dir_all(&root_git).unwrap();
        assert!(std::process::Command::new("git").args(["init"]).current_dir(&root_git).status().unwrap().success());
        assert!(std::process::Command::new("git").args(["config", "user.email", "t@e.com"]).current_dir(&root_git).status().unwrap().success());
        assert!(std::process::Command::new("git").args(["config", "user.name", "t"]).current_dir(&root_git).status().unwrap().success());
        std::fs::write(root_git.join("committed-leak.p12"), "SECRET").unwrap();
        assert!(std::process::Command::new("git").args(["add", "committed-leak.p12"]).current_dir(&root_git).status().unwrap().success());
        assert!(std::process::Command::new("git").args(["commit", "-m", "commit p12"]).current_dir(&root_git).status().unwrap().success());
        write_project_with_audit(&root_git, true);

        let ew2 = ensure_watch(&root_git.display().to_string(), &registry).await;
        assert_eq!(ew2["ok"], true, "{ew2}");
        let resp2 = sync_now(&root_git.display().to_string(), "run_1", &http_url, &registry, Some("fgp_test"), 0.4).await;
        assert_eq!(resp2["ok"], false, "daemon sync_now git 路径必须拦截已 commit 入 HEAD 的 .p12: {resp2}");
        assert!(resp2["error"].as_str().unwrap_or("").contains("committed-leak.p12"), "{resp2}");
        assert_eq!(upload_calls.load(Ordering::SeqCst), 0, "daemon git 路径拦截后 bundle/上传计数必须严格为 0");

        srv.abort();
        let _ = std::fs::remove_dir_all(&root_git);
    }

    #[tokio::test]
    async fn daemon_sync_now_rejects_invalid_sync_plan_with_zero_network_requests() {
        use axum::{Json, Router, routing::put};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let init_calls = Arc::new(AtomicUsize::new(0));
        let init_ctr = init_calls.clone();
        let app = Router::new().route(
            "/v1/sync/{project}/workspace-init",
            put(move || {
                let ctr = init_ctr.clone();
                async move {
                    ctr.fetch_add(1, Ordering::SeqCst);
                    Json(serde_json::json!({"syncRulesHash": "sha256:test", "manifestVersion": 1, "rebuilt": false}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let http_url = format!("http://{addr}");

        let root = std::env::temp_dir().join(format!(
            "forge-client-test-daemon-sync-plan-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".forge/plugins/bad-plan")).unwrap();
        std::fs::write(
            root.join(".forge/config.toml"),
            r#"name = "daemon-plan-demo"
manager_url = "http://127.0.0.1:1"
token = "fgp_test"
[plugins.bad-plan]
enabled = true
source = "workspace"
command = ["node", ".forge/plugins/bad-plan/plugin.cjs"]
"#,
        )
        .unwrap();
        std::fs::write(
            root.join(".forge/plugins/bad-plan/plugin.cjs"),
            r#"#!/usr/bin/env node
const cmd = process.argv[2];
if (cmd === "manifest") {
  console.log(JSON.stringify({protocolVersion: 2, name: "bad-plan", version: "0.1.0", capabilities: ["sync.plan"], actions: [], tools: []}));
  process.exit(0);
}
if (cmd === "invoke" && process.argv[3] === "sync.plan") {
  console.log(JSON.stringify({zstdLevel: 4}));
  process.exit(0);
}
process.exit(2);
"#,
        )
        .unwrap();
        std::fs::write(root.join("a.txt"), b"hello").unwrap();

        let registry: WatchRegistry =
            Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
        let ew = ensure_watch(&root.display().to_string(), &registry).await;
        assert_eq!(ew["ok"], true, "{ew}");

        let resp = sync_now(
            &root.display().to_string(),
            "run_1",
            &http_url,
            &registry,
            Some("fgp_test"),
            0.4,
        )
        .await;
        assert_eq!(resp["ok"], false, "daemon sync_now 必须拦截越界 sync.plan: {resp}");
        let err_msg = resp["error"].as_str().unwrap_or("");
        assert!(err_msg.contains("exit=6"), "应报告 LocalActionFailed(6): {err_msg}");
        assert!(err_msg.contains("bad-plan") && err_msg.contains("zstdLevel=4"), "{err_msg}");
        assert_eq!(
            init_calls.load(Ordering::SeqCst),
            0,
            "daemon sync_now 在 sync.plan 失败时必须 0 字节进网络"
        );

        srv.abort();
        let _ = std::fs::remove_dir_all(&root);
    }
}
