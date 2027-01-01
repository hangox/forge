//! 宿主机命令执行器：v1 JobSpec 在宿主机上直接执行，不经过任何容器。
//!
//! docs/design/26 阶段 1（用户 2026-09-06 拍板）。**这是 v1 Docker 协议的并列变体，不是对
//! `DockerExecutor`/`MacOSNativeExecutor` 的改造**：复用同一份 v1 JobSpec wire——manager 侧
//! 完全不知道、也不需要知道一台 runner 是用容器还是直接在宿主机上执行 job.command，那是配
//! 这台机器的人的决定（准则 3），不是协议层的概念。`main.rs` 里选哪个 `Executor` 实现，
//! 跟 manager 调度只按 tags 做集合运算是两件独立的事。
//!
//! 🔴 **与 `MacOSNativeExecutor`（v2 native）完全无关，不要把两者的机制搬到一起**：那条链的
//! 受控 target 白名单、facts 采集、canary 开关是 docs/design/26 §四明确要删掉的机制（"系统
//! 应该知道能构建什么、并且只允许那些"这个假设本身被推翻了）。这里没有白名单——job.command
//! 是调用方自己写的任意命令（准则 1："构建机就是用来跑构建命令的"），直接 argv 执行，
//! 不过 shell（无注入面，跟 docker.rs 的既有安全属性一致）。
//!
//! 【取消/超时怎么做到】xcodebuild、gradle 这类构建命令会派生一整棵子进程树，只杀
//! `Command::spawn()` 返回的那一个 pid 会留下孤儿。这里借了
//! `macos_native.rs::spawn_gated`/`cancel_process_group` 已经验证过的**两点**机制（同一个
//! 仓库、同一类问题，不发明第二种形态——§67）：`pre_exec` 里 `setpgid(0, 0)` 让子进程在
//! exec 前建立自己的进程组（此时 pid == pgid），取消时 `kill(-pgid, ...)` 面向整个组，
//! 覆盖"构建脚本自己又 fork/派生 daemon"这类场景；以及 `cancel_process_group` 的
//! SIGTERM→等待→SIGKILL 时序。
//!
//! 🔴 **没有借的第三点（reviewer 复核指出，本段之前的措辞笼统写"照抄……机制"是 overclaim）**：
//! `spawn_gated` 是一个 **start-gated supervisor**——payload 由一个中间 supervisor 进程持有，
//! 在收到闸门信号前不会被 exec，因此"cancel 在闸门放行前到达"时 payload **从未真正执行过**。
//! `host.rs` 这里是**直接 spawn**，没有这层闸门：如果 cancel 恰好落在"决定要 spawn"和
//! "进程真正开始跑"之间的窗口，构建命令会先短暂跑起来，才被上面那套 kill 机制杀掉。
//! 这个简化对阶段 1 是合理的——没有 durable execution/broker/reserve 这类要求闸门存在的
//! 前提（`config.rs` 的 `canary_execution` 那类"这是阉割版"的语境在这里同样适用，
//! 且团队 2026-09-06 拍板的准则 7——"低使用量下优先低维护成本"——进一步支持不引入
//! supervisor 这层额外复杂度），但不该被文档笼统地描述成"跟 macos_native.rs 同一形态"。
//!
//! **没有独立的"超时"机制**——这个 runner 架构里任务时长由 manager 的租约与心跳驱动，
//! runner 本身不跑本地计时器（`exec/mod.rs` 没有任何逐 job 的 duration 定时器），
//! "超时"与"取消"最终都归到同一个动作：manager 认为该停就下发 cancel、
//! `Executor::cancel()` 杀掉这个进程组——不需要为"超时"单独写一条路径。
//!
//! 【环境变量：故意继承宿主进程的完整环境，不是漏做 `env_clear()`】reviewer 复核发现这里
//! 跟两个兄弟执行器都不一样——`docker.rs` 靠容器天然隔离，`macos_native.rs:217` 显式
//! `.env_clear().envs(request.env)` 隔离——而这里只是 `.envs(&request.spec.env)`，叠加
//! 而不是替换宿主 forge-runner 进程的环境。**这是有意的，不是照抄漏了一步**：宿主机执行器
//! 存在的**全部意义**就是用这台机器已经配好的工具链（准则 1："构建机就是用来跑构建命令
//! 的"）——`docs/machines/02-迁移历史.md` §11 记录的真实场景是 CocoaPods 靠系统 Ruby 2.6 的
//! `~/.gem/ruby/2.6.0/bin` 目录挂在 launchd plist 的 `PATH` 里才能被找到，这类配置**不会
//! 出现在 `spec.env` 里**——`env_clear()` 会让这类机器专属工具链集体消失，`pod`/`ruby`/
//! `rustup` 装的工具全部失联，构建当场报"command not found"，这正是 docker/native 两条路
//! （各自有一份自己控制的、完整定义的环境——镜像 or `env_clear`+显式声明）不需要面对、
//! 而 host 执行器必须面对的差异：它没有"镜像"这个概念，宿主机当下的环境**就是**它唯一的
//! 运行环境定义。`spec.env` 是叠加在其上的**追加**（覆盖同名变量），不是替换。
//! ⚠️ reviewer 已核实：全仓当前只有一处 `std::env::var`（读 `HOSTNAME`），没有已知的密钥经
//! 环境变量泄漏路径，这不是安全问题，是执行模型的必然选择。
//!
//! 【已知不覆盖的范围，🔴 2026-09-07 明确不做，不是"阶段 2 才做"】`spec.mounts`（共享
//! 缓存挂载）在这里**完全没有处理**——docker 侧把它翻译成 `-v volume:path`，而"宿主机上
//! 一个卷名该映射到哪个真实路径"贸然定义只会造出一个跟 docker 语义对不上的假东西。
//! 阶段 2 任务 2 调研过这条：目前**零消费者**，没有任何 `.forge/config.toml` 声明过
//! `[[mounts]]`（acme_iOS 的真实决策是把 Pods 直接同步过去，不是在 runner 上共享
//! 缓存）——按准则 7，造一个没人用的约定比"什么都不做"负担更重（将来真有需求时形状
//! 大概率还不一样，会同时背着旧约定和新机制两套）。有 `mounts` 的 job 在这个执行器上
//! 会被**响亮地**忽略这个字段（有 WARN，不是静默）——不是遗漏，是没有消费者前先不做。

use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Context;
use async_trait::async_trait;
use tokio::process::Command;
use tokio::sync::mpsc;

use super::executor::{DockerExecutionRequest, ExecutionControl, ExecutionControlRef, ExecutionError, ExecutionRequest, Executor, ExecutorKind, RunOutcome};
use super::logs::{JobLog, forward_lines};
use super::timeout::{TerminationReason, format_timeout_reason};

/// 进程退出后管道排空的总宽限上限（仅当持续不断吐出结尾缓冲时才允许用到上限）。
const LOG_DRAIN_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// 进程退出后若管道连续静默超过该时长，判定为孤儿孙进程继承 fd 未关闭，立即收口止损，
/// 避免触发 15s~45s 的串行空等（尤其适配 macOS xcodebuild / XCBBuildService 后台进程）。
const LOG_DRAIN_IDLE_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// 最大单次批处理行数，将高刷输出合并写盘而不引入额外等待延迟。
const LOG_BATCH_MAX_LINES: usize = 64;

fn drain_ready_lines(first: String, rx: &mut mpsc::Receiver<String>, batch: &mut Vec<String>) {
    batch.clear();
    batch.push(first);
    while batch.len() < LOG_BATCH_MAX_LINES {
        match rx.try_recv() {
            Ok(next) => batch.push(next),
            Err(_) => break,
        }
    }
}

/// 主进程退出后排空剩余日志：有数据到达则重置 idle 计时器（最多总计 `total_grace`）；
/// 连续 `idle_grace` 无新数据则立即判定为孤儿 fd 挂住并返回 `true`（表示超时未 EOF）。
async fn drain_lines_after_exit(
    line_rx: &mut mpsc::Receiver<String>,
    log: &mut JobLog<'_>,
    batch: &mut Vec<String>,
    idle_grace: std::time::Duration,
    total_grace: std::time::Duration,
) -> bool {
    let total_deadline = tokio::time::Instant::now() + total_grace;
    loop {
        let now = tokio::time::Instant::now();
        if now >= total_deadline {
            return true;
        }
        let step_timeout = idle_grace.min(total_deadline - now);
        match tokio::time::timeout(step_timeout, line_rx.recv()).await {
            Ok(Some(first)) => {
                drain_ready_lines(first, line_rx, batch);
                log.append_batch(batch).await;
            }
            Ok(None) => return false,
            Err(_) => return true,
        }
    }
}

/// SIGTERM 之后等多久再上 SIGKILL——与 `macos_native.rs::cancel_process_group` 取同一个值
/// （10 秒），给构建工具一个体面退出的机会（比如 gradle daemon 落盘缓存），但不无限等。
const SIGTERM_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// 保护宿主机子进程等待任务与日志转发任务：一旦 `HostExecutor::run` 在异常 unwind（panic）
/// 或外部 task abort 时提前退出，同步 `abort()` 全部后台子任务并对进程组与直接子进程补发
/// `SIGKILL`，杜绝孤儿子任务或子进程泄漏。正常收敛路径收尾完成后清空 `pid`/`pgid` 使 Drop 无副作用。
struct HostTasksGuard {
    wait_task: tokio::task::JoinHandle<std::io::Result<std::process::ExitStatus>>,
    stdout_task: tokio::task::JoinHandle<()>,
    stderr_task: tokio::task::JoinHandle<()>,
    pid: Option<i32>,
    pgid: Option<i32>,
}

impl Drop for HostTasksGuard {
    fn drop(&mut self) {
        self.wait_task.abort();
        self.stdout_task.abort();
        self.stderr_task.abort();
        if let Some(pgid) = self.pgid.take() {
            // SAFETY: 仅在异常提前析构（panic unwind / 外部 abort）时兜底发 SIGKILL 清场；
            // 正常收敛路径收尾完成后已将 pgid 置为 None。
            unsafe {
                let _ = libc::kill(-pgid, libc::SIGKILL);
            }
        }
        if let Some(pid) = self.pid.take() {
            // SAFETY: 若直接子进程曾脱离原进程组（如 setsid），按 pid 兜底清场。
            unsafe {
                let _ = libc::kill(pid, libc::SIGKILL);
            }
        }
    }
}

#[derive(Debug, Default)]
pub struct HostExecutor;

impl HostExecutor {
    /// 在宿主机上直接 spawn `request.spec.command`，工作目录钉死在这次 job 的 workspace
    /// （团队要求③：命令必须在该 job 的 workspace 里执行，不是随便哪儿）。
    async fn spawn_in_workspace(request: &DockerExecutionRequest<'_>) -> anyhow::Result<(tokio::process::Child, u32, i32)> {
        let mut command = Command::new(&request.spec.command[0]);
        command
            .args(&request.spec.command[1..])
            .current_dir(&*request.spec.workspace)
            .envs(&request.spec.env)
            .env(
                forge_proto::artifact_encoding::FORGE_RUNNER_ARTIFACT_ENCODINGS_ENV,
                forge_proto::artifact_encoding::default_supported_artifact_encodings(),
            )
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        // 若该槽位启用了活跃插件 shims（`ws/<key>/.runtime/bin`），在宿主机执行路径同步前置注入 PATH。
        if let Some(runtime_dir) = super::container::detect_active_runtime_dir(
            request.workspace_root,
            &request.spec.workspace,
        ) {
            let shim_bin = runtime_dir.join("bin");
            let base_path = request
                .spec
                .env
                .get("PATH")
                .cloned()
                .or_else(|| std::env::var("PATH").ok())
                .unwrap_or_else(|| super::container::DEFAULT_CONTAINER_PATH.to_string());
            command.env("PATH", format!("{}:{base_path}", shim_bin.display()));
            command.env("FORGE_WORKSPACE", &*request.spec.workspace);
            command.env("FORGE_SHIM_RUNTIME_DIR", &runtime_dir);
        }

        // SAFETY: setpgid 是 async-signal-safe，是 fork 子进程在 exec 前唯一执行的操作；
        // 跟 macos_native.rs 的既有用法完全同一形态，让 pid==pgid 与子进程创建原子发生，
        // 不存在"进程已经跑起来、还没来得及记下 pgid"这个窗口。
        unsafe {
            command.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let child = command
            .spawn()
            .with_context(|| format!("在宿主机上启动命令失败: {:?}", request.spec.command))?;
        let pid = child.id().context("宿主机命令 spawn 后没有 pid")?;
        let pgid = i32::try_from(pid).context("宿主机命令 pid 超出 pid_t 范围")?;
        Ok((child, pid, pgid))
    }
}

#[async_trait]
impl Executor for HostExecutor {
    fn kind(&self) -> ExecutorKind {
        ExecutorKind::Host
    }

    async fn preflight(&self) -> anyhow::Result<()> {
        // 没有 daemon 要连、没有 catalog 要加载——宿主机执行器唯一的"前置条件"就是能
        // spawn 进程，这在这台机器能跑 forge-runner 本身这件事上已经隐含成立。
        Ok(())
    }

    async fn prepare(&self, request: &ExecutionRequest<'_>) -> Result<Option<String>, ExecutionError> {
        // 显式匹配、显式拒绝——不用 trait 默认的"什么都不做"，跟 docker.rs 同一个理由：
        // 一旦将来哪里接线接错、把 NativeV2 请求送到这个执行器，必须当场报错，不能安静通过。
        match request {
            ExecutionRequest::DockerV1(_) => Ok(None),
            ExecutionRequest::NativeV2(_) => Err(ExecutionError::new("host executor 拒绝 native v2 请求；host 只接 v1 JobSpec")),
        }
    }

    async fn run(
        &self,
        request: ExecutionRequest<'_>,
        log: &mut JobLog<'_>,
        cancel: Arc<AtomicBool>,
        control: ExecutionControlRef,
    ) -> Result<RunOutcome, ExecutionError> {
        let ExecutionRequest::DockerV1(request) = request else {
            return Err(ExecutionError::new("host executor 拒绝 native v2 请求；host 只接 v1 JobSpec"));
        };
        let timeouts = request.timeouts;
        let termination = Arc::clone(&request.termination);

        // 【sticky 起点】cancel 可能在 spawn 之前就已经置位（比如提交后立刻被取消，job 还在
        // 排队阶段就被 cancelJobIds 命中）——`ExecutionControl` 默认是 `Pending`，此时还没有
        // 任何进程可杀，早退避免白白起一个注定要被取消的构建。
        let early_reason = termination.get();
        if early_reason.is_timeout() {
            return Ok(RunOutcome::Failed(format_timeout_reason(early_reason, timeouts)));
        }
        if cancel.load(Ordering::SeqCst) {
            return Ok(RunOutcome::Canceled);
        }

        // 🔴 reviewer 复核指出（MINOR①）：`spec.mounts`（共享缓存挂载）在这个执行器上
        // 完全没有处理（见文件头"已知不覆盖的范围"），但这条路径此前是彻底静默的——一旦
        // 有人把一个本该走 docker（需要 gradle 缓存卷）的 job 错配到 host runner 上，它会
        // 悄悄跑一次没有缓存挂载的构建，不报错、不告警，只是更慢/更占空间，正是本仓库
        // 最想防的"错了但什么都不响"那一类（§㊽）。这里只 warn 不拒绝：阶段 1 的边界是
        // "已知未覆盖"而不是"不允许"，job 本身依然应该跑（准则 1：构建机就是用来跑构建
        // 命令的），只是配置的人应该被提醒到这一点。
        //
        // 🔴 **2026-09-07 明确：不打算实现，不是"还没来得及"**（design/26 阶段 2 任务 2
        // 讨论过）——`spec.mounts` → 宿主机真实路径这套翻译目前**零消费者**（没有任何
        // `.forge/config.toml` 声明过 `[[mounts]]`；acme_iOS 今天的真实决策是把 Pods
        // 直接同步过去，而不是在 runner 上共享缓存，见 §㊹）。造一个没人用的约定，将来真
        // 有需求时形状大概率还是不对（比如某工具只认固定绝对路径，不认环境变量），到时候
        // 会同时背着一个没人用的旧约定和一个真正需要的新机制——这正是准则 7 要防的"省一次性
        // 力气、留长期负担"。所以这里维持"响亮地什么都不做"：日志说清楚具体后果，而不是
        // 只说"忽略了一个字段"。
        if !request.spec.mounts.is_empty() {
            tracing::warn!(
                job_id = request.job_id,
                mount_count = request.spec.mounts.len(),
                "spec.mounts（共享缓存挂载）在 host executor 上未实现（不是遗漏，是没有真实\
                 消费者前先不做——docs/design/26 阶段 2 任务 2）：声明的缓存卷不会被挂载，\
                 构建会退化成完全无缓存执行，可能明显变慢或重复下载依赖，但不会产生错误的产物"
            );
        }

        let (mut child, pid, pgid) = Self::spawn_in_workspace(&request)
            .await
            .map_err(|err| ExecutionError::new(format!("宿主机命令启动失败: {err:#}")))?;

        let stdout = child.stdout.take().context("无法获取宿主机命令 stdout").map_err(|err| ExecutionError::new(err.to_string()))?;
        let stderr = child.stderr.take().context("无法获取宿主机命令 stderr").map_err(|err| ExecutionError::new(err.to_string()))?;
        let (line_tx, mut line_rx) = mpsc::channel::<String>(256);
        let mut tasks = HostTasksGuard {
            stdout_task: tokio::spawn(forward_lines(stdout, "stdout", line_tx.clone())),
            stderr_task: tokio::spawn(forward_lines(stderr, "stderr", line_tx.clone())),
            wait_task: tokio::spawn(async move { child.wait().await }),
            pid: i32::try_from(pid).ok(),
            pgid: Some(pgid),
        };
        drop(line_tx);

        {
            let mut guard = control.lock().await;
            *guard = ExecutionControl::ProcessGroup { pid, pgid };
        }

        // 无丢唤醒取消监听协议：
        // 1) 先 pin 并 enable() 登记到 Notify 等待队列；
        // 2) 再检查 cancel: AtomicBool（取消方总先 store(true, SeqCst) 再 notify_cancel()）。
        // 若 spawn 窗口期内已收到取消，直接跳过主循环进入有界收敛路径，避免漏杀或阻塞。
        let cancel_notified = control.cancel_notified();
        tokio::pin!(cancel_notified);
        cancel_notified.as_mut().enable();

        let max_run_sleep = tokio::time::sleep(timeouts.max_run);
        tokio::pin!(max_run_sleep);
        let idle_sleep = tokio::time::sleep(timeouts.idle);
        tokio::pin!(idle_sleep);
        let mut rx_open = true;
        let mut timed_out_in_loop = false;
        let mut canceled_in_loop = cancel.load(Ordering::SeqCst);
        let mut drain_timed_out = false;
        let mut exit_status: Option<std::process::ExitStatus> = None;
        let mut line_batch: Vec<String> = Vec::with_capacity(LOG_BATCH_MAX_LINES);

        // 日志排空、进程退出、执行超时与取消通知并发进行，跟 container.rs::run_container 同一套判据：
        // 任何超时或取消都必须在有界时间内终止进程组并收口，绝不因顽固子进程或孤儿 fd 永久卡死槽位。
        if !canceled_in_loop {
            loop {
                tokio::select! {
                    () = &mut cancel_notified => {
                        canceled_in_loop = true;
                        break;
                    }
                    line = line_rx.recv(), if rx_open => {
                        match line {
                            Some(first) => {
                                drain_ready_lines(first, &mut line_rx, &mut line_batch);
                                log.append_batch(&line_batch).await;
                                idle_sleep
                                    .as_mut()
                                    .reset(tokio::time::Instant::now() + timeouts.idle);
                            }
                            None => {
                                rx_open = false;
                            }
                        }
                    }
                    result = &mut tasks.wait_task => {
                        if rx_open {
                            drain_timed_out = drain_lines_after_exit(
                                &mut line_rx,
                                log,
                                &mut line_batch,
                                LOG_DRAIN_IDLE_GRACE,
                                LOG_DRAIN_GRACE,
                            ).await;
                            if drain_timed_out {
                                tracing::warn!(pid, pgid, "宿主机命令已退出但日志流在宽限期内未 EOF（疑似孤儿进程继承 fd），日志可能被截断");
                                log.append("[forge] 日志流在进程退出后未 EOF，日志可能被截断").await;
                            }
                        }
                        exit_status = Some(
                            result
                                .map_err(|err| ExecutionError::new(format!("等待宿主机命令任务失败: {err}")))?
                                .map_err(|err| ExecutionError::new(format!("等待宿主机命令失败: {err}")))?,
                        );
                        break;
                    }
                    () = &mut max_run_sleep => {
                        if termination.try_set(TerminationReason::ExecutionTimeout) {
                            let msg = format_timeout_reason(TerminationReason::ExecutionTimeout, timeouts);
                            tracing::warn!(pid, pgid, %msg, "宿主机命令总运行时长超时，准备杀掉进程组");
                            log.append(&format!("[forge] ✕ {msg}")).await;
                        }
                        timed_out_in_loop = true;
                        break;
                    }
                    () = &mut idle_sleep => {
                        if termination.try_set(TerminationReason::IdleTimeout) {
                            let msg = format_timeout_reason(TerminationReason::IdleTimeout, timeouts);
                            tracing::warn!(pid, pgid, %msg, "宿主机命令无输出空闲超时，准备杀掉进程组");
                            log.append(&format!("[forge] ✕ {msg}")).await;
                        }
                        timed_out_in_loop = true;
                        break;
                    }
                }
            }
        }

        if timed_out_in_loop || canceled_in_loop {
            Self::terminate_process_group_and_wait(pgid, pid, &mut tasks.wait_task).await;
            let _ = drain_lines_after_exit(
                &mut line_rx,
                log,
                &mut line_batch,
                std::time::Duration::from_millis(500),
                std::time::Duration::from_secs(2),
            )
            .await;
        }

        // 若已经确认管道排空超时、执行超时或取消，不要再串行各等 LOG_DRAIN_GRACE 造成长阻塞。
        let task_join_grace = if drain_timed_out || timed_out_in_loop || canceled_in_loop {
            std::time::Duration::from_millis(50)
        } else {
            LOG_DRAIN_GRACE
        };
        async fn join_log_task(
            pid: u32,
            name: &'static str,
            task: &mut tokio::task::JoinHandle<()>,
            grace: std::time::Duration,
        ) {
            match tokio::time::timeout(grace, &mut *task).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => tracing::warn!(pid, source = name, error = %err, "宿主机命令日志转发任务异常退出（panic/被取消）"),
                Err(_) => {
                    task.abort();
                    tracing::warn!(pid, source = name, "宿主机命令日志转发任务在宽限期内未退出，已 abort");
                }
            }
        }
        tokio::join!(
            join_log_task(pid, "stdout", &mut tasks.stdout_task, task_join_grace),
            join_log_task(pid, "stderr", &mut tasks.stderr_task, task_join_grace)
        );
        // 正常收敛完毕，解除异常兜底强杀标记（保留已有“正常退出时不杀独立后台进程”的语义）。
        tasks.pgid = None;
        tasks.pid = None;

        let reason = termination.get();
        if reason.is_timeout() {
            return Ok(RunOutcome::Failed(format_timeout_reason(reason, timeouts)));
        }
        if cancel.load(Ordering::SeqCst) || canceled_in_loop || reason == TerminationReason::ManualCancel {
            return Ok(RunOutcome::Canceled);
        }
        let exit_status = exit_status.expect("非超时非取消路径必定已收到子进程退出码");
        if exit_status.success() {
            Ok(RunOutcome::Success)
        } else {
            Ok(RunOutcome::Failed(format!("宿主机命令退出码: {exit_status}")))
        }
    }

    async fn cancel(&self, cancel: &Arc<AtomicBool>, control: &ExecutionControlRef) {
        cancel.store(true, Ordering::SeqCst);
        control.notify_cancel();
        let pgid = match control.lock().await.clone() {
            ExecutionControl::ProcessGroup { pgid, .. } => pgid,
            _ => return,
        };
        Self::cancel_process_group(pgid).await;
    }
}

impl HostExecutor {
    /// 向进程组 `-pgid` 发送信号；返回 `true` 表示信号已成功发出或遇到非 ESRCH 错误，
    /// 返回 `false` 表示进程组已不存在（`ESRCH`，良性结果）。
    fn signal_process_group(pgid: i32, signal: i32, label: &'static str) -> bool {
        // SAFETY: 只是发信号，不涉及内存操作；ESRCH（进程组已经不存在）是预期的良性结果。
        if unsafe { libc::kill(-pgid, signal) } != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ESRCH) {
                return false;
            }
            tracing::warn!(pgid, signal = label, error = %err, "宿主机进程组取消信号发送失败，后代可能仍在运行");
        }
        true
    }

    fn signal_single_pid(pid: i32, signal: i32, label: &'static str) {
        // SAFETY: 仅发送终止信号；ESRCH 表示进程已退出。
        if unsafe { libc::kill(pid, signal) } != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::ESRCH) {
                tracing::warn!(pid, signal = label, error = %err, "宿主机直接子进程取消信号发送失败");
            }
        }
    }

    fn process_group_exists(pgid: i32) -> bool {
        // SAFETY: 信号 0 仅做进程组存在性探测，不实际发信号。
        if unsafe { libc::kill(-pgid, 0) } == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }

    /// 负 pgid 指向整个进程组——覆盖"构建脚本自己又 fork 出后台进程"这类场景，只杀
    /// 最外层 pid 会留下孤儿（这正是团队要求③特别点名的风险：xcodebuild 会派生一大堆
    /// 子进程）。先 TERM 给个体面退出的机会，`SIGTERM_GRACE` 之后若进程组仍存活则补一记
    /// KILL；若进程组提前全部消失（`ESRCH`）则提前返回，不必空等满 10s。
    async fn cancel_process_group(pgid: i32) {
        if !Self::signal_process_group(pgid, libc::SIGTERM, "TERM") {
            return;
        }
        let deadline = tokio::time::Instant::now() + SIGTERM_GRACE;
        while tokio::time::Instant::now() < deadline {
            if !Self::process_group_exists(pgid) {
                return;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            tokio::time::sleep(remaining.min(std::time::Duration::from_millis(50))).await;
        }
        let _ = Self::signal_process_group(pgid, libc::SIGKILL, "KILL");
    }

    /// 有界终止宿主机进程组并回收 `wait_task`：
    /// 1. 向 `-pgid`（以及防止 `setsid` 脱组的直接 `pid`）发 `SIGTERM`；
    /// 2. 在 `SIGTERM_GRACE`（10s）内并发等待 `wait_task` 退出；
    ///    - 若直接子进程提前退出，检测进程组是否仍有顽固残留孙进程，必要时补 `SIGKILL` 并短等核销；
    ///    - 若 10s 宽限满仍未退出，向 `-pgid` 与 `pid` 补发 `SIGKILL`，再限时 10s 等 `wait_task`，
    ///      超时则强行 `abort()` 避免永久卡槽。
    async fn terminate_process_group_and_wait(
        pgid: i32,
        pid: u32,
        wait_task: &mut tokio::task::JoinHandle<std::io::Result<std::process::ExitStatus>>,
    ) {
        let pid_i32 = i32::try_from(pid).ok();
        if !Self::signal_process_group(pgid, libc::SIGTERM, "TERM")
            && let Some(p) = pid_i32
        {
            Self::signal_single_pid(p, libc::SIGTERM, "TERM");
        }

        match tokio::time::timeout(SIGTERM_GRACE, &mut *wait_task).await {
            Ok(res) => {
                let _ = res;
                if Self::process_group_exists(pgid) {
                    let post_exit_deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(200);
                    while tokio::time::Instant::now() < post_exit_deadline && Self::process_group_exists(pgid) {
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                    if Self::process_group_exists(pgid) {
                        let _ = Self::signal_process_group(pgid, libc::SIGKILL, "KILL");
                        let kill_reap_deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(200);
                        while tokio::time::Instant::now() < kill_reap_deadline && Self::process_group_exists(pgid) {
                            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                        }
                    }
                }
            }
            Err(_) => {
                let _ = Self::signal_process_group(pgid, libc::SIGKILL, "KILL");
                if let Some(p) = pid_i32 {
                    Self::signal_single_pid(p, libc::SIGKILL, "KILL");
                }
                match tokio::time::timeout(std::time::Duration::from_secs(10), &mut *wait_task).await {
                    Ok(res) => {
                        let _ = res;
                    }
                    Err(_) => {
                        tracing::warn!(pid, pgid, "SIGKILL 后 wait_task 在 10s 内未返回，强行 abort 等待任务");
                        wait_task.abort();
                    }
                }
                let kill_reap_deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(200);
                while tokio::time::Instant::now() < kill_reap_deadline && Self::process_group_exists(pgid) {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::container::SlotFacts;

    #[test]
    fn host_executor_reports_its_kind() {
        assert_eq!(HostExecutor.kind(), ExecutorKind::Host);
    }

    #[test]
    fn host_executor_does_not_opt_into_retryable_preflight() {
        // 跟 DockerExecutor 不同：没有 daemon 可以"暂时没就绪"，preflight 失败（几乎不可能
        // 发生，spawn 能力本身是运行 forge-runner 的前提）应该是结构性的，不该无限重试。
        assert!(!HostExecutor.retry_preflight_failure());
    }

    fn test_facts() -> SlotFacts {
        SlotFacts { cpus: "1".into(), docker_cpus_arg: None, cpuset: "0".into(), docker_cpuset_arg: None, memory_mb: "512".into(), docker_memory_arg: None }
    }

    /// 轮询等待孙进程把自己的 pid 写进文件——用轮询而不是固定 `sleep`，避免"机器慢的时候
    /// 固定延时不够、测试偶发失败"这类时序脆弱性。
    async fn wait_for_pid_written(path: &std::path::Path, timeout: std::time::Duration) -> i32 {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Ok(content) = std::fs::read_to_string(path)
                && let Ok(pid) = content.trim().parse::<i32>()
            {
                return pid;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("等待孙进程写 pid 文件超时（{timeout:?}）：{}", path.display());
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// 🔴 reviewer 复核点名的缺口（MAJOR②）：`host.rs` 是三个 executor 里唯一没有 daemon
    /// 依赖、也没有 native supervisor 重 exec 限制的那个（`docker.rs` 只能靠 docker daemon
    /// 验证、`macos_native.rs` 自己注释写着正向 spawn 路径靠真机验收），本该是覆盖率最高的
    /// 那个，此前却只有 2 个 trivial 测试——`cancel()` 会不会真的杀掉一整棵进程树，
    /// 完全没有测试背书，只有代码阅读。
    ///
    /// 这条测试直接调用 `spawn_in_workspace`/`cancel_process_group`（模块内私有关联函数，
    /// 不经过完整的 `Executor::run()`——那需要真实 `JobLog`/`ExecutionControlRef` 等更重的
    /// 脚手架，而本测试要验证的核心机制只在这两个函数里，没必要为了"更完整"而引入不必要
    /// 的间接层）。
    ///
    /// 构造了一个**刻意抵抗 SIGTERM**的孙进程（shell 自己和它 fork 出的 sleep 都
    /// `trap '' TERM`）——不是随手找一个默认响应 SIGTERM 就退出的进程：如果孙进程默认会被
    /// SIGTERM 杀死，这条测试就分不清"是 `-pgid` 传播起了作用"还是"孙进程自己响应了信号，
    /// 跟 pgid 传播没关系"。用 `exec sleep 300` 让 SIGKILL 之外没有任何东西能杀死它，
    /// 逼这条测试真正验证 `cancel_process_group` 的 SIGTERM→等待→SIGKILL 完整时序，
    /// 而不是侥幸蒙混过去。
    ///
    /// ⚠️ 这条测试真实等待 `SIGTERM_GRACE`（10s）——`cancel_process_group` 对这个宽限期是
    /// 无条件 sleep（不是"提前检测到进程已死就跳过"），所以无论孙进程抗不抗 SIGTERM，
    /// 测试耗时都一样；既然时间成本不可避免，就换来一个更有说服力的断言。
    #[tokio::test]
    async fn cancel_process_group_kills_a_sigterm_resistant_grandchild_not_just_the_direct_child() {
        let workspace = std::env::temp_dir();
        let pid_file = workspace.join(format!("forge-host-exec-test-grandchild-{}.pid", std::process::id()));
        let _ = std::fs::remove_file(&pid_file);

        // shell 自己 trap 掉 TERM（让它在第一轮 SIGTERM 时不会退出，逼近真实场景里
        // "构建脚本本身也可能吞掉 TERM"）；孙进程是子 shell trap 完 TERM 后 exec 成
        // sleep——POSIX 语义下，exec 前显式设成 SIG_IGN 的信号处置在 exec 后保留，所以最终
        // 跑起来的 `sleep 300` 进程本身就会忽略 TERM，只有 KILL 能终止它。
        let script = format!(
            "trap '' TERM; (trap '' TERM; exec sleep 300) & echo $! > {}; wait",
            pid_file.display()
        );

        let spec: forge_proto::generated::job_spec::JobSpec = serde_json::from_value(serde_json::json!({
            "jobId": "job_hostexectest0001",
            "executionId": "exe_hostexectest0001",
            "jobSecret": "test-secret",
            "projectId": "prj_hostexectest0001",
            "project": "forge-runner-unittest/host-exec",
            "workspace": workspace.to_string_lossy(),
            "reservationId": "rsv_hostexectest00001",
            "image": { "source": "registry", "image": "unused", "tag": "unused" },
            "command": ["sh", "-c", script],
            "artifacts": [],
            "mounts": [],
            "dockerArgs": {},
            "env": {},
            "limits": { "maxArtifactBytes": 1_000_000 }
        }))
        .expect("构造测试用 JobSpec 失败");

        let facts = test_facts();
        let request = DockerExecutionRequest {
            job_id: "job_hostexectest0001",
            runner_id: "run_hostexectest0001",
            workspace_root: &workspace,
            spec: &spec,
            facts: &facts,
            resolved_image: None,
            relay_port: None,
            proxy_advertise_addr: "unused",
            timeouts: super::super::timeout::ExecutionTimeouts::default(),
            termination: Arc::new(super::super::timeout::TerminationLatch::new()),
        };

        let (mut child, pid, pgid) = HostExecutor::spawn_in_workspace(&request).await.expect("宿主机命令启动失败");
        assert_eq!(pid as i32, pgid, "直接子进程的 pid 应该等于自己的 pgid（setpgid(0, 0) 的效果）");

        let grandchild_pid = wait_for_pid_written(&pid_file, std::time::Duration::from_secs(5)).await;

        // 反证：cancel 之前孙进程真的活着——否则下面"确认它死了"这条断言毫无意义
        // （§㊸：先证明有一个更笨的、什么都没测的实现也能通过，再排除它）。
        assert_eq!(
            unsafe { libc::kill(grandchild_pid, 0) },
            0,
            "孙进程 {grandchild_pid} 在 cancel 之前应该是活的，测试前提不成立"
        );

        HostExecutor::cancel_process_group(pgid).await;

        // 直接子进程（那个 sh）自己也已经被杀死，wait() 应该立刻返回而不是继续挂着。
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), child.wait())
            .await
            .expect("直接子进程应该已经退出，wait() 不该继续挂起");

        // Linux 下 SIGKILL 命中孙进程后，PID 1 / subreaper 异步回收僵尸态可能有毫秒级延迟，
        // 期间 kill(pid, 0) 会短暂返回 0；轮询最多 2s 等待内核彻底核销孙进程。
        let reap_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        let (kill_result, kill_errno) = loop {
            let res = unsafe { libc::kill(grandchild_pid, 0) };
            let err = std::io::Error::last_os_error();
            if res == -1 || tokio::time::Instant::now() >= reap_deadline {
                break (res, err);
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        };
        assert_eq!(
            kill_result, -1,
            "孙进程 {grandchild_pid} 应该已经被 -pgid 的 SIGKILL 杀死，但 kill(pid, 0) 仍然成功"
        );
        assert_eq!(
            kill_errno.raw_os_error(),
            Some(libc::ESRCH),
            "孙进程应该是真的不存在了（ESRCH），而不是权限或别的错误: {kill_errno}"
        );

        let _ = std::fs::remove_file(&pid_file);
    }

    fn make_host_test_spec(workspace: &std::path::Path, job_id: &str, script: String) -> forge_proto::generated::job_spec::JobSpec {
        serde_json::from_value(serde_json::json!({
            "jobId": job_id,
            "executionId": format!("exe_{job_id}"),
            "jobSecret": "test-secret",
            "projectId": "prj_hosttimeouttest1",
            "project": "forge-runner-unittest/host-timeout",
            "workspace": workspace.to_string_lossy(),
            "reservationId": "rsv_hosttimeouttest1",
            "image": { "source": "registry", "image": "unused", "tag": "unused" },
            "command": ["sh", "-c", script],
            "artifacts": [],
            "mounts": [],
            "dockerArgs": {},
            "env": {},
            "limits": { "maxArtifactBytes": 1_000_000 }
        }))
        .expect("构造测试用 JobSpec 失败")
    }

    #[tokio::test]
    async fn host_executor_enforces_max_run_timeout_and_kills_noisy_process_tree() {
        let tmp = std::env::temp_dir().join(format!("forge-host-maxrun-{}", std::process::id()));
        let ws = tmp.join("ws");
        let log_dir = tmp.join("logs");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&ws).unwrap();
        let pid_file = tmp.join("grandchild.pid");

        // 子进程不断刷输出（阻止 idle 超时触发），且派生一个挂起的孙进程 sleep 60
        let script = format!(
            "sleep 60 & echo $! > {}; while true; do echo tick; sleep 0.1; done",
            pid_file.display()
        );
        let spec = make_host_test_spec(&ws, "job_hostmaxrun00001", script);
        let facts = test_facts();
        let timeouts = super::super::timeout::ExecutionTimeouts {
            max_run: std::time::Duration::from_millis(600),
            idle: std::time::Duration::from_secs(10),
            ..super::super::timeout::ExecutionTimeouts::default()
        };
        let termination = Arc::new(super::super::timeout::TerminationLatch::new());
        let cancel = Arc::new(AtomicBool::new(false));
        let control = super::super::executor::new_execution_control();
        let registry = super::super::logs::LogBroadcastRegistry::new();
        let mut log = JobLog::open(&log_dir, "job_hostmaxrun00001", "test-secret", &registry, 1_048_576)
            .await
            .unwrap();

        let outcome = HostExecutor
            .run(
                ExecutionRequest::DockerV1(DockerExecutionRequest {
                    job_id: "job_hostmaxrun00001",
                    runner_id: "run_hostmaxrun00001",
                    workspace_root: &tmp,
                    spec: &spec,
                    facts: &facts,
                    resolved_image: None,
                    relay_port: None,
                    proxy_advertise_addr: "unused",
                    timeouts,
                    termination: Arc::clone(&termination),
                }),
                &mut log,
                Arc::clone(&cancel),
                control,
            )
            .await
            .expect("超时终止应当收敛为 RunOutcome::Failed，而不是 Err");

        let grandchild_pid: i32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        assert_eq!(
            termination.get(),
            super::super::timeout::TerminationReason::ExecutionTimeout
        );
        assert!(!cancel.load(Ordering::SeqCst), "超时不能误走 cancel 标志");
        match outcome {
            RunOutcome::Failed(msg) => assert!(msg.contains("构建执行超时"), "实际: {msg}"),
            other => panic!("期望 RunOutcome::Failed，实际: {other:?}"),
        }
        assert_eq!(
            unsafe { libc::kill(grandchild_pid, 0) },
            -1,
            "超时强杀后孙进程 {grandchild_pid} 必须已经退出"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn host_executor_enforces_idle_timeout_and_kills_silent_process_tree() {
        let tmp = std::env::temp_dir().join(format!("forge-host-idle-{}", std::process::id()));
        let ws = tmp.join("ws");
        let log_dir = tmp.join("logs");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&ws).unwrap();
        let pid_file = tmp.join("grandchild.pid");

        let script = format!(
            "echo started; sleep 60 & echo $! > {}; wait",
            pid_file.display()
        );
        let spec = make_host_test_spec(&ws, "job_hostidle0000001", script);
        let facts = test_facts();
        let timeouts = super::super::timeout::ExecutionTimeouts {
            max_run: std::time::Duration::from_secs(10),
            idle: std::time::Duration::from_millis(500),
            ..super::super::timeout::ExecutionTimeouts::default()
        };
        let termination = Arc::new(super::super::timeout::TerminationLatch::new());
        let cancel = Arc::new(AtomicBool::new(false));
        let control = super::super::executor::new_execution_control();
        let registry = super::super::logs::LogBroadcastRegistry::new();
        let mut log = JobLog::open(&log_dir, "job_hostidle0000001", "test-secret", &registry, 1_048_576)
            .await
            .unwrap();

        let outcome = HostExecutor
            .run(
                ExecutionRequest::DockerV1(DockerExecutionRequest {
                    job_id: "job_hostidle0000001",
                    runner_id: "run_hostidle0000001",
                    workspace_root: &tmp,
                    spec: &spec,
                    facts: &facts,
                    resolved_image: None,
                    relay_port: None,
                    proxy_advertise_addr: "unused",
                    timeouts,
                    termination: Arc::clone(&termination),
                }),
                &mut log,
                Arc::clone(&cancel),
                control,
            )
            .await
            .expect("空闲超时终止应当收敛为 RunOutcome::Failed");

        let grandchild_pid: i32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        assert_eq!(
            termination.get(),
            super::super::timeout::TerminationReason::IdleTimeout
        );
        match outcome {
            RunOutcome::Failed(msg) => assert!(msg.contains("构建空闲超时"), "实际: {msg}"),
            other => panic!("期望 RunOutcome::Failed，实际: {other:?}"),
        }
        assert_eq!(
            unsafe { libc::kill(grandchild_pid, 0) },
            -1,
            "空闲超时杀进程组后孙进程 {grandchild_pid} 必须已经退出"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn host_executor_steady_output_resets_idle_timer_and_succeeds() {
        let tmp = std::env::temp_dir().join(format!("forge-host-steady-{}", std::process::id()));
        let ws = tmp.join("ws");
        let log_dir = tmp.join("logs");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&ws).unwrap();

        // 总耗时约 750ms (> idle 400ms)，但每 150ms 输出一行不断重置 idle 计时器，应正常成功
        let script = "for i in 1 2 3 4 5; do echo step-$i; sleep 0.15; done".to_string();
        let spec = make_host_test_spec(&ws, "job_hoststeady00001", script);
        let facts = test_facts();
        let timeouts = super::super::timeout::ExecutionTimeouts {
            max_run: std::time::Duration::from_secs(5),
            idle: std::time::Duration::from_millis(400),
            ..super::super::timeout::ExecutionTimeouts::default()
        };
        let termination = Arc::new(super::super::timeout::TerminationLatch::new());
        let cancel = Arc::new(AtomicBool::new(false));
        let control = super::super::executor::new_execution_control();
        let registry = super::super::logs::LogBroadcastRegistry::new();
        let mut log = JobLog::open(&log_dir, "job_hoststeady00001", "test-secret", &registry, 1_048_576)
            .await
            .unwrap();

        let outcome = HostExecutor
            .run(
                ExecutionRequest::DockerV1(DockerExecutionRequest {
                    job_id: "job_hoststeady00001",
                    runner_id: "run_hoststeady00001",
                    workspace_root: &tmp,
                    spec: &spec,
                    facts: &facts,
                    resolved_image: None,
                    relay_port: None,
                    proxy_advertise_addr: "unused",
                    timeouts,
                    termination: Arc::clone(&termination),
                }),
                &mut log,
                cancel,
                control,
            )
            .await
            .expect("持续输出不应超时");

        assert!(matches!(outcome, RunOutcome::Success), "实际: {outcome:?}");
        assert_eq!(termination.get(), super::super::timeout::TerminationReason::None);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn host_executor_preserves_manual_cancel_when_latch_wins() {
        let tmp = std::env::temp_dir().join(format!("forge-host-cancel-{}", std::process::id()));
        let ws = tmp.join("ws");
        let log_dir = tmp.join("logs");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&ws).unwrap();

        let spec = make_host_test_spec(&ws, "job_hostcancel00001", "sleep 30".to_string());
        let facts = test_facts();
        let timeouts = super::super::timeout::ExecutionTimeouts {
            max_run: std::time::Duration::from_secs(5),
            idle: std::time::Duration::from_secs(2),
            ..super::super::timeout::ExecutionTimeouts::default()
        };
        let termination = Arc::new(super::super::timeout::TerminationLatch::new());
        let cancel = Arc::new(AtomicBool::new(false));
        let control = super::super::executor::new_execution_control();
        let registry = super::super::logs::LogBroadcastRegistry::new();
        let mut log = JobLog::open(&log_dir, "job_hostcancel00001", "test-secret", &registry, 1_048_576)
            .await
            .unwrap();

        let cancel_clone = Arc::clone(&cancel);
        let control_clone = Arc::clone(&control);
        let term_clone = Arc::clone(&termination);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            term_clone.try_set(super::super::timeout::TerminationReason::ManualCancel);
            HostExecutor.cancel(&cancel_clone, &control_clone).await;
        });

        let outcome = HostExecutor
            .run(
                ExecutionRequest::DockerV1(DockerExecutionRequest {
                    job_id: "job_hostcancel00001",
                    runner_id: "run_hostcancel00001",
                    workspace_root: &tmp,
                    spec: &spec,
                    facts: &facts,
                    resolved_image: None,
                    relay_port: None,
                    proxy_advertise_addr: "unused",
                    timeouts,
                    termination: Arc::clone(&termination),
                }),
                &mut log,
                cancel,
                control,
            )
            .await
            .expect("人工取消应返回 RunOutcome::Canceled");

        assert!(matches!(outcome, RunOutcome::Canceled), "实际: {outcome:?}");
        assert_eq!(
            termination.get(),
            super::super::timeout::TerminationReason::ManualCancel
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 反证测试：主进程退出后若有静默孤儿孙进程（如 xcodebuild 遗留的 XCBBuildService）继承了 stdout/stderr fd，
    /// 必须在 idle drain 宽限（2s）内快速收口并返回成功，绝不能卡入旧实现的 `15s+15s+15s=45s` 串行空等。
    #[tokio::test]
    async fn host_executor_drains_orphaned_silent_fd_within_idle_grace_without_multi_stage_stall() {
        let tmp = std::env::temp_dir().join(format!("forge-host-orphan-fd-{}", std::process::id()));
        let ws = tmp.join("ws");
        let log_dir = tmp.join("logs");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&ws).unwrap();
        let pid_file = tmp.join("orphan.pid");

        let script = format!(
            "echo before-exit; sleep 30 & echo $! > {}; exit 0",
            pid_file.display()
        );
        let spec = make_host_test_spec(&ws, "job_hostorphanfd001", script);
        let facts = test_facts();
        let timeouts = super::super::timeout::ExecutionTimeouts {
            max_run: std::time::Duration::from_secs(30),
            idle: std::time::Duration::from_secs(30),
            ..super::super::timeout::ExecutionTimeouts::default()
        };
        let termination = Arc::new(super::super::timeout::TerminationLatch::new());
        let cancel = Arc::new(AtomicBool::new(false));
        let control = super::super::executor::new_execution_control();
        let registry = super::super::logs::LogBroadcastRegistry::new();
        let mut log = JobLog::open(&log_dir, "job_hostorphanfd001", "test-secret", &registry, 1_048_576)
            .await
            .unwrap();

        let started = std::time::Instant::now();
        let outcome = HostExecutor
            .run(
                ExecutionRequest::DockerV1(DockerExecutionRequest {
                    job_id: "job_hostorphanfd001",
                    runner_id: "run_hostorphanfd001",
                    workspace_root: &tmp,
                    spec: &spec,
                    facts: &facts,
                    resolved_image: None,
                    relay_port: None,
                    proxy_advertise_addr: "unused",
                    timeouts,
                    termination,
                }),
                &mut log,
                cancel,
                control,
            )
            .await
            .expect("孤儿 fd 场景应收敛为成功");
        let elapsed = started.elapsed();

        log.finalize().await;

        let orphan_pid: i32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        unsafe {
            libc::kill(orphan_pid, libc::SIGKILL);
        }

        assert!(matches!(outcome, RunOutcome::Success), "实际: {outcome:?}");
        assert!(
            elapsed < std::time::Duration::from_secs(6),
            "孤儿静默 fd 收口必须 <= 6s（旧实现 15+15+15=45s 会远超该阈值），实际耗时: {elapsed:?}"
        );

        let log_text = std::fs::read_to_string(log_dir.join("job_hostorphanfd001.log")).unwrap();
        assert!(log_text.contains("before-exit"), "主进程退出前的日志绝不能丢失: {log_text:?}");
        assert!(log_text.contains("日志可能被截断"), "应保留未 EOF 截断提示: {log_text:?}");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Bug 2b 防御性回归：子进程刻意忽略 `SIGTERM`（`trap '' TERM`）且通过 `setsid`（python3 `os.setsid()`）
    /// 派生脱离进程组、继承 stdout/stderr fd 并持续刷日志的顽固孙进程；触发 `HostExecutor::cancel` 后，
    /// `HostExecutor::run` 必须在有界时间内收敛返回 `Ok(RunOutcome::Canceled)`（绝不永久卡死槽位），
    /// 且直接子进程被彻底杀死，测试收尾清理脱离进程组的测试孙进程不留残留。
    #[tokio::test]
    async fn host_executor_cancel_converges_bounded_with_sigterm_ignoring_child_and_detached_fd_holder() {
        let tmp = std::env::temp_dir().join(format!("forge-host-cancel-detached-{}", std::process::id()));
        let ws = tmp.join("ws");
        let log_dir = tmp.join("logs");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&ws).unwrap();
        let detached_pid_file = tmp.join("detached.pid");
        struct DetachedPidGuard(std::path::PathBuf);
        impl Drop for DetachedPidGuard {
            fn drop(&mut self) {
                if let Ok(content) = std::fs::read_to_string(&self.0)
                    && let Ok(pid) = content.trim().parse::<i32>()
                {
                    unsafe {
                        let _ = libc::kill(pid, libc::SIGKILL);
                    }
                }
            }
        }
        let _detached_guard = DetachedPidGuard(detached_pid_file.clone());

        // 直接子进程 trap '' TERM；在 Linux 用 setsid、在 macOS 用系统内置 perl POSIX::setsid()
        // 派生脱离原进程组并继承 stdout/stderr fd、持续刷输出的孙进程（模拟 xcodebuild 派生脱离进程组的后台 daemon）。
        let script = format!(
            "trap '' TERM\n\
             if command -v setsid >/dev/null 2>&1; then\n\
               setsid sh -c 'echo $$ > \"$1\"; while true; do echo detached-tick; sleep 0.2; done' _ '{pid}' &\n\
             else\n\
               perl -MPOSIX -e '\n\
                 my $p = fork(); exit 0 if $p;\n\
                 POSIX::setsid() or die $!;\n\
                 open(my $fh, \">\", $ARGV[0]) or die $!;\n\
                 print $fh $$; close $fh;\n\
                 $|=1;\n\
                 for (1..300) {{ print \"detached-tick\\n\"; select(undef, undef, undef, 0.2); }}\n\
               ' '{pid}'\n\
             fi\n\
             while true; do sleep 1; done",
            pid = detached_pid_file.display()
        );
        let spec = make_host_test_spec(&ws, "job_hostcancelbound", script);
        let facts = test_facts();
        let timeouts = super::super::timeout::ExecutionTimeouts {
            max_run: std::time::Duration::from_secs(120),
            idle: std::time::Duration::from_secs(120),
            ..super::super::timeout::ExecutionTimeouts::default()
        };
        let termination = Arc::new(super::super::timeout::TerminationLatch::new());
        let cancel = Arc::new(AtomicBool::new(false));
        let control = super::super::executor::new_execution_control();
        let registry = super::super::logs::LogBroadcastRegistry::new();
        let mut log = JobLog::open(&log_dir, "job_hostcancelbound", "test-secret", &registry, 1_048_576)
            .await
            .unwrap();

        // 等待脱离进程组的孙进程确实已启动并写出 PID，再触发 cancel，确保测到真实运行期取消收敛路径。
        let pid_file_for_wait = detached_pid_file.clone();
        let cancel_clone = Arc::clone(&cancel);
        let control_clone = Arc::clone(&control);
        let term_clone = Arc::clone(&termination);
        let cancel_driver = tokio::spawn(async move {
            let detached_pid = wait_for_pid_written(&pid_file_for_wait, std::time::Duration::from_secs(5)).await;
            term_clone.try_set(super::super::timeout::TerminationReason::ManualCancel);
            HostExecutor.cancel(&cancel_clone, &control_clone).await;
            detached_pid
        });

        let started = std::time::Instant::now();
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            HostExecutor.run(
                ExecutionRequest::DockerV1(DockerExecutionRequest {
                    job_id: "job_hostcancelbound",
                    runner_id: "run_hostcancelbound",
                    workspace_root: &tmp,
                    spec: &spec,
                    facts: &facts,
                    resolved_image: None,
                    relay_port: None,
                    proxy_advertise_addr: "unused",
                    timeouts,
                    termination: Arc::clone(&termination),
                }),
                &mut log,
                Arc::clone(&cancel),
                Arc::clone(&control),
            ),
        )
        .await
        .expect("忽略 SIGTERM 且存在脱离进程组 fd 持有者时，HostExecutor::run 必须在 20s 内有界收敛")
        .expect("取消收敛不应返回 Err");
        let elapsed = started.elapsed();

        let direct_pid = match control.lock().await.clone() {
            ExecutionControl::ProcessGroup { pid, .. } => pid as i32,
            other => panic!("期望控制句柄记录了 ProcessGroup，实际: {other:?}"),
        };

        // 清理脱离进程组的测试孙进程，避免污染宿主机。
        let detached_pid = cancel_driver.await.expect("cancel_driver 不应 panic");
        unsafe {
            let _ = libc::kill(detached_pid, libc::SIGKILL);
        }
        // 同步确认直接子进程已被 SIGKILL 彻底清除。
        assert_eq!(
            unsafe { libc::kill(direct_pid, 0) },
            -1,
            "直接子进程 {direct_pid} 在取消收敛返回时必须已经退出"
        );
        assert!(matches!(outcome, RunOutcome::Canceled), "实际: {outcome:?}");
        assert!(
            elapsed < std::time::Duration::from_secs(16),
            "总收敛耗时应严格受控（10s SIGTERM_GRACE + <=2s drain + 50ms abort），实际: {elapsed:?}"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Bug 2b 防御性回归：若 `HostExecutor::run` 所在的 Future 在运行期被外部 abort（或 panic unwind），
    /// `HostTasksGuard::drop` 必须立刻清理进程组，不留孤儿构建进程。
    #[tokio::test]
    async fn host_executor_drop_guard_kills_process_group_when_aborted() {
        let tmp = std::env::temp_dir().join(format!("forge-host-drop-guard-{}", std::process::id()));
        let ws = tmp.join("ws");
        let log_dir = tmp.join("logs");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&ws).unwrap();
        let pid_file = tmp.join("child.pid");

        let script = format!("sleep 120 & echo $! > {}; wait", pid_file.display());
        let spec = make_host_test_spec(&ws, "job_hostdropguard01", script);
        let facts = test_facts();
        let timeouts = super::super::timeout::ExecutionTimeouts::default();
        let termination = Arc::new(super::super::timeout::TerminationLatch::new());
        let cancel = Arc::new(AtomicBool::new(false));
        let control = super::super::executor::new_execution_control();

        let ws_root = tmp.clone();
        let log_dir_task = log_dir.clone();
        let run_handle = tokio::spawn(async move {
            let registry = super::super::logs::LogBroadcastRegistry::new();
            let mut log = JobLog::open(&log_dir_task, "job_hostdropguard01", "test-secret", &registry, 1_048_576)
                .await
                .unwrap();
            let _ = HostExecutor
                .run(
                    ExecutionRequest::DockerV1(DockerExecutionRequest {
                        job_id: "job_hostdropguard01",
                        runner_id: "run_hostdropguard01",
                        workspace_root: &ws_root,
                        spec: &spec,
                        facts: &facts,
                        resolved_image: None,
                        relay_port: None,
                        proxy_advertise_addr: "unused",
                        timeouts,
                        termination,
                    }),
                    &mut log,
                    cancel,
                    control,
                )
                .await;
        });

        let child_pid = wait_for_pid_written(&pid_file, std::time::Duration::from_secs(5)).await;
        assert_eq!(unsafe { libc::kill(child_pid, 0) }, 0, "abort 前测试孙进程必须存活");

        run_handle.abort();
        let _ = run_handle.await;

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while unsafe { libc::kill(child_pid, 0) } == 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(
            unsafe { libc::kill(child_pid, 0) },
            -1,
            "HostExecutor::run 被 abort 后，HostTasksGuard::drop 必须杀掉进程组（残留 pid={child_pid}）"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn host_executor_injects_runner_artifact_encodings_env() {
        let tmp = std::env::temp_dir().join(format!(
            "forge-host-env-encodings-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let ws = tmp.join("ws");
        let log_dir = tmp.join("logs");
        std::fs::create_dir_all(&ws).unwrap();
        let out_file = tmp.join("enc.txt");
        let script = format!(
            "printf '%s' \"${}\" > {}",
            forge_proto::artifact_encoding::FORGE_RUNNER_ARTIFACT_ENCODINGS_ENV,
            out_file.display()
        );
        let spec = make_host_test_spec(&ws, "job_hostenc01", script);
        let facts = test_facts();
        let timeouts = super::super::timeout::ExecutionTimeouts::default();
        let termination = Arc::new(super::super::timeout::TerminationLatch::new());
        let cancel = Arc::new(AtomicBool::new(false));
        let control = super::super::executor::new_execution_control();
        let registry = super::super::logs::LogBroadcastRegistry::new();
        let mut log = JobLog::open(&log_dir, "job_hostenc01", "test-secret", &registry, 1_048_576)
            .await
            .unwrap();
        let outcome = HostExecutor
            .run(
                ExecutionRequest::DockerV1(DockerExecutionRequest {
                    job_id: "job_hostenc01",
                    runner_id: "run_hostenc01",
                    workspace_root: &tmp,
                    spec: &spec,
                    facts: &facts,
                    resolved_image: None,
                    relay_port: None,
                    proxy_advertise_addr: "unused",
                    timeouts,
                    termination,
                }),
                &mut log,
                cancel,
                control,
            )
            .await
            .unwrap();
        assert!(matches!(outcome, RunOutcome::Success), "实际 outcome: {outcome:?}");
        let recorded = std::fs::read_to_string(&out_file).unwrap();
        assert_eq!(
            recorded,
            forge_proto::artifact_encoding::default_supported_artifact_encodings()
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
