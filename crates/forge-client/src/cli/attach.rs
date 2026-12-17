//! `forge attach <job_id|--last> --output ndjson` —— 会话恢复（05-CLI与IDE协议.md §二）。
//!
//! 与 `run` 的根本区别：**不创建新 job**，而是从当前远端状态续跑。IDE 崩溃后重开时靠它
//! 重新订阅正在进行的构建，不重复提交。机器面输出是 NDJSON 事件流，事件集合比 run 少：
//! 没有 `job_submitted`/`runner_allocated`/`queue`/`context`（这些是"提交"才有的事实，
//! attach 只是恢复，fixtures 里 attach 序列也从不含它们），只有
//! `session_started → status* → [sync_completed] → [log*] → completed|error`。
//!
//! 状态机（05 §二）：
//! - `waiting`：继续等待分配；提升到 `leased` 后继续 lease、同步、reserve、ready。
//! - `leased` / `syncing`：恢复续租并继续未完成的同步链路。
//! - `ready` / `queued` / `assigned` / `running`：不再同步，恢复阶段状态、日志和终态等待。
//! - 终态：只恢复结果（回放历史日志 + 按需 pull），**不重放远程构建**。
//!
//! 重取规则：
//! - 先用 project token 调 `GET /v1/builds/{id}`（manager 归属校验通过后 `jobSecret` 对
//!   本项目请求者可见），据此重建 capability 和数据面会话，不从 IDE state 保存 secret。
//! - 活跃构建的实时日志走 job transport（`wait_and_stream_logs`）；**已终态**的历史日志走
//!   manager 代理路径（`get_build_logs`，transport=manager-proxy）——两条路径职责固定，
//!   不临场任选。
//! - jobSecret 缺失 / capability 签发失败时，返回结构化 `error` 事件，不退回解析本地旧日志。

use std::path::Path;

use anyhow::{Context, Result};
use clap::Args;
use forge_proto::generated::build_snapshot::BuildSnapshotStatus;

use crate::api::ManagerClient;
use crate::config::{GlobalConfig, ProjectConfig};
use crate::ide::events::{
    CompletedEvent, ErrorEvent, IdeEvent, LogEvent, LogStream, LogTransport, SessionStartedEvent,
    TerminalJobStatus,
};
use crate::state::WorkspaceState;

use super::output::{Emitter, OutputFormat};
use super::run::{
    CtrlCWatch, MAX_SYNC_REOPENS, SyncAndReserveOutcome, TerminalOutcome, WaitAndStreamOutcome,
    effective_lease_keepalive_interval, emit_status_event, is_terminal, local_error_event,
    rejected_error_event, run_sync_reserve_then_ready, sync_and_reserve, wait_and_stream_logs,
    with_capability_reopen, workspace_sync_operations,
};
use super::{ExitCode};

#[derive(Args, Debug)]
pub struct AttachArgs {
    /// 要恢复的 job id；缺省时用本工作目录上一次提交的构建。
    pub job_id: Option<String>,
    /// **已冗余**（2026-09-03 起省略 job id 就是这个行为）。保留是为了不打断已经在传它的
    /// IDE 调用方（AS 插件），传与不传等价。
    #[arg(long)]
    pub last: bool,
    /// 单次强制 relay-only（来自顶层全局 `--force-relay`）。
    /// 必须使用 `#[arg(skip)]`：顶层 `Cli` 已通过 flatten `RunArgs` 声明全局 `--force-relay`。
    #[arg(skip)]
    pub force_relay: bool,
}

pub async fn run(args: AttachArgs, output: Option<OutputFormat>) -> ExitCode {
    let emitter = match output {
        Some(OutputFormat::Ndjson) => Emitter::machine(OutputFormat::Ndjson),
        Some(OutputFormat::Json) => {
            eprintln!("✕ attach 只支持 --output ndjson（流式事件，不是单文档）");
            return ExitCode::Usage;
        }
        None => Emitter::human(),
    };
    let code = match attach_inner(emitter, &args).await {
        Ok(code) => code,
        Err(err) => {
            emitter.event(&IdeEvent::Error(ErrorEvent {
                job_id: args.job_id.clone(),
                stage: "attach".to_string(),
                code: "INFRA".to_string(),
                message: format!("{err:#}"),
                retryable: true,
                exit_code: ExitCode::Infra.as_i32() as i64,
            }));
            super::report_infra_failure(&err);
            ExitCode::Infra
        }
    };
    crate::ide::file_sink::finish_observation();
    code
}

async fn attach_inner(emitter: Emitter, args: &AttachArgs) -> Result<ExitCode> {
    let global = GlobalConfig::load().context("读取全局配置失败")?;
    let cwd = std::env::current_dir().context("获取当前目录失败")?;
    let (root, project) = match super::discover_project_or_version_gate(
        &cwd,
        Some("定位工程根失败（当前目录及上级都没有 .forge/config.toml 或 gradlew）"),
    )? {
        Ok(found) => found,
        Err(msg) => {
            eprintln!("✕ {msg}");
            emitter.event(&IdeEvent::Error(local_error_event(
                args.job_id.as_deref(),
                "config",
                "FORGE_VERSION_TOO_OLD",
                &msg,
                ExitCode::Usage,
            )));
            return Ok(ExitCode::Usage);
        }
    };
    let manager = ManagerClient::new(crate::config::resolve_manager_url(&project)?);
    let token = project.token()?;

    // 第三档（本目录没有构建记录）：话在 `resolve_job_id` 里已经说完了，这里只负责
    // ①给机器面一个**同一条语义**的结构化终态、②按用法错误退出。
    // 🔴 2026-09-04 之前这里 `?` 直接把 Err 抛给 `run()` 的 Err 分支，于是这条用法问题被
    // 报成 `Infra(3)` + `code:"INFRA"` + **`retryable:true`**——AS 插件据此会去重试一件
    // 重试一百次也不会变成"有记录"的事。人类面说"这是用法错误"、机器面说"可以重试"，
    // 是 §㉞ 明令要对齐的那类分歧。
    let Some(job_id) = resolve_job_id(args, &root)? else {
        emitter.event(&IdeEvent::Error(local_error_event(
            args.job_id.as_deref(),
            "attach",
            "NO_WORKSPACE_RECORD",
            "本工作目录没有提交过构建记录，无法确定要恢复哪一个；请显式指定 forge attach <job_id>。",
            ExitCode::Usage,
        )));
        return Ok(ExitCode::Usage);
    };

    // 本机历史落盘（SPEC S5）：attach 的 jobId 已知，直接打开（必要时创建）
    // history/<jobId>/ 追加——append-only 汇聚，靠信封里的 invocationId 区分来源。
    // 初始化失败不阻断 attach，只警告（与 run 路径同一约定）。
    if let Err(err) = crate::ide::file_sink::init_for_job(&job_id) {
        eprintln!("⚠ 本机构建历史落盘初始化失败（不影响 attach）: {err:#}");
    }

    resume(
        emitter,
        &manager,
        token,
        &project,
        &root,
        &job_id,
        &cwd.display().to_string(),
        &global.network.mode,
        super::effective_force_relay(args.force_relay, global.network.force_relay),
        project.relay.enabled,
        global.sync.full_sync_threshold,
        // 生产路径：没有绕过。HTTP 数据面的 workspace 同步已禁用（方案 A，见 network/select.rs）。
        None,
    )
    .await
}

/// attach 状态机的可测试核心：接收已经构造好的 manager/token/project/root（跟别的命令的
/// `execute` 同一个拆分理由——`attach_inner` 里的 cwd/discover/~/.forge 读取依赖真实环境，
/// 测试只想验证"给定一个远端状态，状态机走得对不对"）。所有事件发射、退出码映射都在这。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn resume(
    emitter: Emitter,
    manager: &ManagerClient,
    token: &str,
    project: &ProjectConfig,
    root: &Path,
    job_id: &str,
    cwd: &str,
    mode: &crate::config::NetworkMode,
    force_relay: bool,
    relay_enabled: bool,
    full_sync_threshold: f64,
    // 方案 A（2026-09-01）：workspace 同步的 HTTP 数据面已禁用；此参数只能在 cfg(test) 下构造，
    // 生产入口 `attach_inner` 传 `None`（见 network/select.rs::HttpWorkspaceSyncTestOverride）。
    http_workspace_test_override: Option<crate::network::select::HttpWorkspaceSyncTestOverride>,
) -> Result<ExitCode> {
    // session_started：第一行协议输出。
    emitter.event(&IdeEvent::SessionStarted(SessionStartedEvent {
        protocol_version: crate::ide::capability::IDE_PROTOCOL_VERSION,
        client_version: env!("FORGE_VERSION").to_string(),
        cwd: cwd.to_string(),
        command: vec!["forge".into(), "attach".into(), job_id.to_string(), "--output".into(), "ndjson".into()],
    }));

    // 重取：project token 调 GET /v1/builds/{id}，拿到 snapshot（含对本项目可见的 jobSecret）。
    let snapshot = match manager.get_build(token, job_id).await.context("查询构建失败")? {
        Ok(snapshot) => snapshot,
        Err(rejected) => {
            eprintln!("✕ 查询构建被拒绝: {rejected}");
            let code = super::exit_codes::exit_code_for_rejected(&rejected);
            emitter.event(&IdeEvent::Error(rejected_error_event(Some(job_id), "attach", &rejected, code)));
            return Ok(code);
        }
    };

    // 第一个 status：恢复到的当前远端状态。
    let mut last_status = None;
    emit_status_event(emitter, &snapshot, job_id, &mut last_status);

    // jobSecret 缺失 → 结构化错误（不退回解析本地旧日志）。get_build 的归属校验已把
    // "不是本项目的 job"拦成 JOB_NOT_FOUND；走到这里还缺 secret 是协议异常 → Infra。
    // `BuildSnapshotJobSecret` 是 typify 的 newtype（`From<...> for String`，无 Display），
    // 用 `as_str()`（Deref 到 String）拿内层值。
    let Some(job_secret) = snapshot.job_secret.as_ref().map(|s| s.as_str().to_string()) else {
        eprintln!("✕ 拿不到 jobSecret（协议假设被打破）——无法重建数据面会话");
        emitter.event(&IdeEvent::Error(ErrorEvent {
            job_id: Some(job_id.to_string()),
            stage: "attach".to_string(),
            code: "JOB_SECRET_UNAVAILABLE".to_string(),
            message: "拿不到 jobSecret，无法重建数据面会话".to_string(),
            retryable: false,
            exit_code: ExitCode::Infra.as_i32() as i64,
        }));
        return Ok(ExitCode::Infra);
    };

    let workspace_tag = crate::state::workspace_tag_for(root);
    let initial_syncing_status_emitted = matches!(snapshot.status, BuildSnapshotStatus::Syncing);

    // 批次三：跟 `run.rs::execute_resolved` 同一个 RAII 手法（`CtrlCWatch` 文档）——
    // `attach` 不创建新 job，也从不 `abandon_job`，所以这里的 Ctrl+C 语义单一：
    // 停止本地观察，不影响远端构建。覆盖 `resume()` 剩余的全部代码（`wait_for_assignment`
    // 原来局部注册的 `ctrl_c()` 是同一族"用完即弃、后续 SIGINT 被吞"的反模式，一并改用
    // 这个共享消费者，不是留着不管）。
    let ctrl_c = CtrlCWatch::spawn();
    let cancel = ctrl_c.token();

    match snapshot.status {
        BuildSnapshotStatus::Waiting => {
            // waiting：继续等分配。拿到 runner 后进入同步链路。
            let runner = match wait_for_assignment(emitter, manager, token, job_id, &mut last_status, &cancel).await? {
                Some(runner) => runner,
                None => return Ok(ExitCode::Canceled), // Ctrl+C，job 仍在排队
            };
            sync_and_stream(
                emitter, manager, token, project, root, job_id, &job_secret,
                runner.http_url.to_string(), runner.id.to_string(),
                mode, force_relay, relay_enabled, full_sync_threshold, &workspace_tag,
                http_workspace_test_override, &cancel, false,
            )
            .await
        }
        BuildSnapshotStatus::Leased | BuildSnapshotStatus::Syncing => {
            // 恢复续租并继续同步。snapshot 里必然有 runner（leased/syncing 语义）。
            let runner = snapshot.runner.ok_or_else(|| anyhow::anyhow!("状态 {:?} 但缺少 runner（协议假设被打破）", snapshot.status))?;
            sync_and_stream(
                emitter, manager, token, project, root, job_id, &job_secret,
                runner.http_url.to_string(), runner.id.to_string(),
                mode, force_relay, relay_enabled, full_sync_threshold, &workspace_tag,
                http_workspace_test_override, &cancel, initial_syncing_status_emitted,
            )
            .await
        }
        BuildSnapshotStatus::Ready
        | BuildSnapshotStatus::Queued
        | BuildSnapshotStatus::Assigned
        | BuildSnapshotStatus::Running => {
            // 不再同步：恢复阶段状态、日志和终态等待。
            let runner = snapshot.runner.ok_or_else(|| anyhow::anyhow!("状态 {:?} 但缺少 runner（协议假设被打破）", snapshot.status))?;
            match wait_and_stream_logs(
                emitter, mode, force_relay, manager, token,
                &runner.http_url.to_string(), &runner.id.to_string(), job_id, &job_secret, relay_enabled,
                &cancel,
            )
            .await?
            {
                WaitAndStreamOutcome::Terminal(terminal) => {
                    finish_terminal(emitter, manager, token, job_id, &terminal, true).await
                }
                WaitAndStreamOutcome::UserStoppedWatching => Ok(ExitCode::Canceled),
            }
        }
        other if is_terminal(&other) => {
            // 终态：只恢复结果（回放历史日志 + 按需 pull），不重放远程构建。
            // 起点就是终态 ⇒ 快照在手上，直接用（`TerminalOutcome::of` 是 pub(crate) 在 run.rs）。
            finish_terminal(emitter, manager, token, job_id, &TerminalOutcome::of(&snapshot), false).await
        }
        other => Err(anyhow::anyhow!("未知状态 {other:?}")),
    }
}

/// waiting → leased 的等待循环。只发 `status` 事件（attach 不发明 queue 事件，见文件头），
/// Ctrl+C 返回 None（job 仍在排队，交调用方落 Canceled(130)）。查询被拒（JOB_NOT_FOUND 等）
/// 与 run 的 wait_for_runner 同构：先发结构化 error 事件再 bail——attach 不为此发明第二条
/// 退出码路径（等待循环里出现的拒绝本质是竞态，归 Infra 与 run 一致）。
///
/// 批次三：不再局部注册 `tokio::signal::ctrl_c()`（那是"用完即弃、后续同一进程内的
/// SIGINT 被静默吞掉"那个反模式的另一个实例，见 `run.rs::CtrlCWatch` 文档），改用
/// 调用方传入的、覆盖整个 `resume()` 的共享 token。
async fn wait_for_assignment(
    emitter: Emitter,
    manager: &ManagerClient,
    token: &str,
    job_id: &str,
    last_status: &mut Option<crate::ide::events::JobStatus>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Option<forge_proto::generated::build_snapshot::BuildSnapshotRunner>> {
    loop {
        let snapshot = tokio::select! {
            _ = cancel.cancelled() => return Ok(None),
            _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {
                match manager.get_build(token, job_id).await.context("查询等待中构建失败")? {
                    Ok(snapshot) => snapshot,
                    Err(rejected) => {
                        eprintln!("✕ 查询等待中构建被拒绝: {rejected}");
                        let code = super::exit_codes::exit_code_for_rejected(&rejected);
                        emitter.event(&IdeEvent::Error(rejected_error_event(Some(job_id), "attach", &rejected, code)));
                        anyhow::bail!("查询等待中构建被拒绝: {rejected}");
                    }
                }
            }
        };
        emit_status_event(emitter, &snapshot, job_id, last_status);
        if snapshot.runner.is_some() {
            return Ok(snapshot.runner);
        }
        if is_terminal(&snapshot.status) {
            // 排队期间已经终态（被取消/过期）——不重放构建，按终态收尾。
            return Err(anyhow::anyhow!("排队等待期间构建已进入终态 {:?}", snapshot.status));
        }
    }
}

/// 标记 `attach` 阶段 `select_workspace_transport`（首次或 capability 过期重开）失败，
/// 供 [`sync_with_reopen_for_attach`] 从 `with_capability_reopen` 返回的错误链中精确识别并转为
/// `CAPABILITY_ISSUANCE_FAILED` 结构化事件，而不吞掉 `sync_to_runner`/`reserve` 自身的其他错误。
#[derive(Debug)]
struct AttachCapabilityIssuanceError(anyhow::Error);

impl std::fmt::Display for AttachCapabilityIssuanceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.0)
    }
}

impl std::error::Error for AttachCapabilityIssuanceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

/// `attach` 同步阶段专用的 `with_capability_reopen` 包装：
/// - 撞上 `CapabilityExpired` 时安全关闭旧 transport、重开新 transport 并重跑 `sync_and_reserve`；
/// - 首次或重开时 `make()`（`select_workspace_transport`）失败均转为结构化 `CAPABILITY_ISSUANCE_FAILED`
///   事件与 `ExitCode::Infra`（重开失败时保留前一次 attempt 的物化报告）；
/// - 其他非 capability 签发错误原样向上返回。
async fn sync_with_reopen_for_attach<TTransport, Make, Run, Close, MakeFut, CloseFut>(
    job_id: &str,
    mut make: Make,
    run: Run,
    close: Close,
    max_reopens: u32,
) -> Result<SyncAndReserveOutcome>
where
    Make: FnMut() -> MakeFut,
    MakeFut: std::future::Future<Output = Result<TTransport>>,
    Run: AsyncFnMut(&TTransport) -> Result<SyncAndReserveOutcome>,
    Close: FnMut(TTransport) -> CloseFut,
    CloseFut: std::future::Future<Output = ()>,
{
    match with_capability_reopen(
        move || {
            let fut = make();
            async move {
                fut.await
                    .map_err(|err| anyhow::Error::new(AttachCapabilityIssuanceError(err)))
            }
        },
        run,
        close,
        max_reopens,
    )
    .await
    {
        Ok(outcome) => Ok(outcome),
        Err(err) => {
            let is_issuance_failure = err
                .chain()
                .any(|cause| cause.downcast_ref::<AttachCapabilityIssuanceError>().is_some());
            if is_issuance_failure {
                let materialization = super::run::materialization_report_from_sync_error(&err);
                eprintln!("✕ 重建 workspace 数据面会话失败: {err:#}");
                Ok(SyncAndReserveOutcome::Rejected {
                    sync_event: None,
                    materialization,
                    error: Some(ErrorEvent {
                        job_id: Some(job_id.to_string()),
                        stage: "attach".to_string(),
                        code: "CAPABILITY_ISSUANCE_FAILED".to_string(),
                        message: format!("重建 workspace 数据面会话失败: {err:#}"),
                        retryable: true,
                        exit_code: ExitCode::Infra.as_i32() as i64,
                    }),
                    code: ExitCode::Infra,
                })
            } else {
                Err(err)
            }
        }
    }
}

/// leased/syncing（或 waiting 刚提升到 leased）之后的共享链路：续租 → 同步 → reserve → ready
/// → 流日志 → 终态。与 run.rs 的 execute 后半段同构，但**不发 runner_allocated/job_submitted**
/// （attach 不分配、不提交）。
#[allow(clippy::too_many_arguments)]
async fn sync_and_stream(
    emitter: Emitter,
    manager: &ManagerClient,
    token: &str,
    project: &ProjectConfig,
    root: &Path,
    job_id: &str,
    job_secret: &str,
    runner_http_url: String,
    runner_id: String,
    mode: &crate::config::NetworkMode,
    force_relay: bool,
    relay_enabled: bool,
    full_sync_threshold: f64,
    workspace_tag: &str,
    http_workspace_test_override: Option<crate::network::select::HttpWorkspaceSyncTestOverride>,
    // 批次三：只往下传给 `wait_and_stream_logs`（同步阶段——`renew_lease` 那次 HTTP 调用、
    // `run_sync_reserve_then_ready`——本次不接 Ctrl+C，维持改动前的既有行为，
    // 范围限定在"日志观察阶段"，不在这次顺带扩大到"attach 期间同步阶段要不要响应
    // Ctrl+C"这个更大的、需要单独决策的问题）。
    cancel: &tokio_util::sync::CancellationToken,
    syncing_status_already_emitted: bool,
) -> Result<ExitCode> {
    let syncing_status_emitted = std::sync::atomic::AtomicBool::new(syncing_status_already_emitted);
    // 恢复续租：leased/syncing 的租约可能已过期，先续一次（失败按结构化拒绝处理）。
    match manager.renew_lease(token, job_id).await.context("恢复续租失败")? {
        Ok(_) => {}
        Err(rejected) => {
            eprintln!("✕ 恢复续租被拒绝: {rejected}");
            let code = super::exit_codes::exit_code_for_rejected(&rejected);
            emitter.event(&IdeEvent::Error(rejected_error_event(Some(job_id), "lease", &rejected, code)));
            return Ok(code);
        }
    }

    // 与 `run.rs::execute_resolved` 共用 `run_sync_reserve_then_ready` + `with_capability_reopen`：
    // 阶段 1 在 `LeaseKeepalive` 保护下完成 `select_workspace_transport` + `sync_and_reserve` +
    // `transport.shutdown().await`（遇 `CapabilityExpired` 自动关闭旧 transport 并重开，最多
    // `MAX_SYNC_REOPENS` 次；首次或重开时 `select_workspace_transport` 失败保持发出
    // `CAPABILITY_ISSUANCE_FAILED` 结构化事件），显式停止并等待后台续租任务彻底退出后，
    // 再于阶段 2 执行 `POST /v1/builds/{id}/ready`，结构性消除窗口 A/B 竞态。
    // `cancel` 传 `None` 保持 attach 同步阶段既有的不响应 Ctrl+C 语义；`attach` 也不做 `abandon_job`。
    let code = run_sync_reserve_then_ready(
        emitter,
        manager,
        token,
        job_id,
        effective_lease_keepalive_interval(),
        None,
        sync_with_reopen_for_attach(
            job_id,
            || {
                crate::network::select::select_workspace_transport(
                    mode,
                    force_relay,
                    manager,
                    token,
                    &runner_http_url,
                    &runner_id,
                    &project.name,
                    workspace_tag,
                    job_id,
                    workspace_sync_operations(),
                    http_workspace_test_override,
                )
            },
            async |workspace_transport: &crate::network::select::SelectedTransport| {
                sync_and_reserve(
                    emitter,
                    workspace_transport.as_transport(),
                    root,
                    project,
                    full_sync_threshold,
                    manager,
                    token,
                    job_id,
                    job_secret,
                    &syncing_status_emitted,
                )
                .await
            },
            |transport: crate::network::select::SelectedTransport| async move {
                transport.shutdown().await
            },
            MAX_SYNC_REOPENS,
        ),
    )
    .await?;
    match code {
        ExitCode::Success => {}
        other => return Ok(other),
    }

    // 同步完成（ready/queued/assigned/running）→ 流日志 → 终态。注意：sync 之后
    // `wait_and_stream_logs` 内部会轮询到 running/终态再流日志，对"同步完还在 queued"的
    // 情况也正确（它自己会等）。
    match wait_and_stream_logs(
        emitter, mode, force_relay, manager, token,
        &runner_http_url, &runner_id, job_id, job_secret, relay_enabled,
        cancel,
    )
    .await?
    {
        WaitAndStreamOutcome::Terminal(terminal) => {
            finish_terminal(emitter, manager, token, job_id, &terminal, true).await
        }
        WaitAndStreamOutcome::UserStoppedWatching => Ok(ExitCode::Canceled),
    }
}

/// 终态收尾：只恢复结果——succeeded/failed 回放历史日志（manager 代理，`transport=manager-proxy`），
/// 然后发 `completed`。**不自动 pull**：05 §二"按需执行 pull"是 IDE 侧的决定（用户要产物时
/// 单独跑 `forge pull <jobId> --output ndjson`），attach 不替它做——fixtures 里终态 attach
/// 序列（attach-history-uses-manager-proxy）也只有 [session_started, status, log, completed]，
/// 没有 artifact 事件。
///
/// `logs_already_streamed`：日志是否已经被实时流过。**只有 attach 起点本身就是终态**（没经过
/// `wait_and_stream_logs`）才该回放历史；其它路径（waiting/leased-syncing/ready-queued-assigned
/// -running）都先经 `wait_and_stream_logs` 用 job-transport 从 seq 0 完整流了一遍，到这里再回放
/// 一遍会把同一份日志渲染两次、seq 都从 0 开始——违反 ADR-05「两路不得同时重复渲染同一序号」。
async fn finish_terminal(
    emitter: Emitter,
    manager: &ManagerClient,
    token: &str,
    job_id: &str,
    terminal: &TerminalOutcome,
    logs_already_streamed: bool,
) -> Result<ExitCode> {
    match terminal.status {
        BuildSnapshotStatus::Succeeded => {
            if !logs_already_streamed {
                replay_history_logs(emitter, manager, token, job_id).await;
            }
            emitter.human_stdout("✓ 构建完成");
            emitter.event(&IdeEvent::Completed(CompletedEvent {
                job_id: Some(job_id.to_string()),
                job_status: TerminalJobStatus::Succeeded,
                exit_code: ExitCode::Success.as_i32() as i64,
                duration_ms: 0,
            }));
            Ok(ExitCode::Success)
        }
        BuildSnapshotStatus::Failed => {
            if !logs_already_streamed {
                replay_history_logs(emitter, manager, token, job_id).await;
            }
            // 🔴 attach 的终态在改之前**什么都不往人面打**（只有 ndjson 事件）：拿 `forge attach`
            // 看一次失败，终端上只有滚过去的日志、没有任何判定。这里与 `run`/`inspect` 用同一份
            // 文案（`human_stdout` 在机器面自动 no-op，不会污染 ndjson 的 stdout）。
            // origin/main 独立加过一句更简单的 "✕ 构建失败"——本侧的 describe() 版本是它的
            // 超集（同一个失败判定 + 更详细的原因行），合并时保留这一份，不重复打印两句。
            emitter.human_stdout("✕ 构建以失败结束");
            for line in super::failure::describe(&terminal.status, &terminal.failure) {
                emitter.human_stdout(line);
            }
            emitter.event(&IdeEvent::Completed(CompletedEvent {
                job_id: Some(job_id.to_string()),
                job_status: TerminalJobStatus::Failed,
                exit_code: ExitCode::RemoteFailure.as_i32() as i64,
                duration_ms: 0,
            }));
            Ok(ExitCode::RemoteFailure)
        }
        BuildSnapshotStatus::Expired => {
            emitter.human_stdout("✕ 构建已过期（租约/排队超时）");
            emitter.event(&IdeEvent::Completed(CompletedEvent {
                job_id: Some(job_id.to_string()),
                job_status: TerminalJobStatus::Expired,
                exit_code: ExitCode::RemoteFailure.as_i32() as i64,
                duration_ms: 0,
            }));
            Ok(ExitCode::RemoteFailure)
        }
        BuildSnapshotStatus::Canceled => {
            emitter.human_stdout("✕ 构建已取消");
            emitter.event(&IdeEvent::Completed(CompletedEvent {
                job_id: Some(job_id.to_string()),
                job_status: TerminalJobStatus::Canceled,
                exit_code: ExitCode::RemoteFailure.as_i32() as i64,
                duration_ms: 0,
            }));
            Ok(ExitCode::RemoteFailure)
        }
        other => Err(anyhow::anyhow!("attach 结束时得到非终态 {other:?}")),
    }
}

/// 终态历史日志回放：`get_build_logs`（manager 代理）→ 逐行 `log` 事件（transport=manager-proxy，
/// seq 严格递增）。空日志静默跳过——回放是锦上添花，不该为空态报错。
///
/// 🔴 **落盘规则（SPEC S3）**：`build.log` 已存在且非空 ⇒ 回放**不写盘**——无脑 tee 会把
/// 已有内容重复追加一遍（本机 `forge run` 已经实时镜像过同一份日志）。不存在时（别的机器
/// 发起的 / 升级前的历史）回放**可以**落盘，那正好是补全。
async fn replay_history_logs(emitter: Emitter, manager: &ManagerClient, token: &str, job_id: &str) {
    let mirror_to_disk = !crate::ide::file_sink::build_log_exists_and_nonempty(job_id);
    match manager.get_build_logs(token, job_id, None).await {
        Ok(Ok(body)) => {
            for (seq, line) in body.lines().enumerate() {
                if mirror_to_disk {
                    // 🔴 `_replay` 而不是 `_live`：这几行是**别的机器 / 升级前**留下的日志，
                    //    它们行首的戳是当时的真实时刻。用"现在"覆盖 = 编造（比时区不对更糟），
                    //    所以回放路径**原样保留**既有戳。见 `Stamp` 的文档。
                    crate::ide::file_sink::append_build_log_line_replay(line);
                }
                emitter.event(&IdeEvent::Log(LogEvent::runner(
                    job_id,
                    LogTransport::ManagerProxy,
                    LogStream::Stdout,
                    seq as u64,
                    line,
                )));
            }
        }
        Ok(Err(rejected)) => {
            tracing::warn!(job_id = %job_id, reason = %rejected, "attach 回放历史日志被拒绝");
        }
        Err(err) => {
            tracing::warn!(job_id = %job_id, error = %err, "attach 回放历史日志失败");
        }
    }
}

/// 解析这次要 attach 的 job id。**三档，跟 `cli/pull.rs` / `cli/cancel.rs` 是同一套形态**
/// （§67：三个命令一套规矩，不要让用户在命令之间切换时重新学一遍）：
///
/// ```text
/// ① 显式 job id                  ⇒ 用它
/// ② 无参数 + 本目录有 last_job_id ⇒ 用它
/// ③ 无参数 + 本目录无记录         ⇒ 报错，要求带 job id
/// ```
///
/// 🔴 **2026-09-03 行为变更**：原来第二档**必须显式加 `--last`** 才肯读 `last_job_id`，
/// 否则直接报错。那是三条命令里唯一的一种交互模型——`pull` 是"省略即默认读"，`cancel`
/// 原来是"省略即问服务端"（已删）。用户在命令之间切换时会踩到这个不一致。
///
/// `--last` **保留但已冗余**：传它跟不传等价。不删是因为 AS 插件在传它（`attach.rs` 的
/// IDE 调用方），删掉会让一个正在工作的调用方直接报"未知参数"。
/// 🔴 **返回 `Option` 而不是 `bail!`——2026-09-04 改的，改的是"能不能表达"，不是"怎么写文案"。**
/// 原来这里第三档 `anyhow::bail!`，而 `bail` 出来的错误一路向上被 `run()` 的 Err 分支当成
/// **基础设施失败**处理：退出码 `Infra(3)`、NDJSON 事件 `code:"INFRA"` + `retryable:true`。
/// "本目录没提交过构建"是用法问题，重试一百次也不会变成有——`retryable:true` 是在指示
/// 消费方（AS 插件）去做一件注定不成立的事。而签名里没有一个"这是用法错误"的出口，
/// 写的人就只能二选一：要么谎报 Infra，要么自己发明第三种形态。
/// ⇒ 照 `cancel.rs:180` / `pull.rs:156` 已经做对的那一处抄（§67），不发明第三种。
fn resolve_job_id(args: &AttachArgs, root: &Path) -> Result<Option<String>> {
    if let Some(id) = &args.job_id {
        return Ok(Some(id.clone()));
    }
    match WorkspaceState::last_job_id_for(root).context("读取 workspace state 失败")? {
        Some(id) => {
            // 跟 pull/cancel 同一条理由：省略参数时用户没亲手输入 id，必须让他能核对。
            eprintln!("· 未指定 job id，使用本工作目录上一次提交的构建：{id}");
            Ok(Some(id))
        }
        // 判据同 cancel：**用户读完知道下一步该敲什么**。
        // 文案原样保留（`tests/resolve_job_id_cli.rs` 钉着它），只是出口从 Err 换成
        // `Ok(None)`——"该说的话已经说完了，调用方直接按用法错误退出"。
        None => {
            eprintln!("✕ 本工作目录没有提交过构建记录，无法确定要恢复哪一个。");
            eprintln!("  请显式指定：forge attach <job_id>");
            eprintln!("  用 forge jobs 查看本机器提交的构建（--all 查看全项目）。");
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::test_support::spawn;
    use crate::config::project::RelayConfig;
    use crate::config::{NetworkMode, ProjectConfig, ProjectSyncConfig, RunConfig};
    use crate::network::select::HttpWorkspaceSyncTestOverride;
    use axum::Router;
    use axum::routing::get;
    use axum::{Json, response::IntoResponse};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn project() -> ProjectConfig {
        ProjectConfig {
            min_forge_version: None,
            name: "demo".to_string(),
            manager_url: Some("https://manager.example.com".to_string()),
            zero_config: false, tasks: std::collections::HashMap::new(),
            token: Some("test-token".to_string()),
            images: std::collections::HashMap::new(),
            sync: ProjectSyncConfig::default(),
            cache: Vec::new(),
            run: RunConfig::default(),
            relay: RelayConfig::default(),
            tags: Vec::new(),
            hooks: Vec::new(),
            plugins: Default::default(),
            sync_engine: None,
        }
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("forge-client-test-attach-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn snapshot_body(status: &str, runner: bool, secret: bool) -> serde_json::Value {
        serde_json::json!({
            "jobId": "job_test1", "project": "demo", "command": ["true"], "artifacts": [],
            "status": status, "timeline": {"createdAt": 1},
            "jobSecret": if secret { serde_json::json!("js_test1") } else { serde_json::Value::Null },
            "runner": if runner {
                serde_json::json!({"id": "run_test1", "name": "runner-a", "httpUrl": "http://unused"})
            } else {
                serde_json::Value::Null
            },
            "workspaceQueuePosition": null, "runnerQueuePosition": null,
            "etaSeconds": null, "uncertainSince": null, "syncStats": null,
            "allocationStats": null, "executionStats": null,
            "error": null, "errorCode": null, "jobSecretExpiresAt": null
        })
    }

    fn resume_args(root: &std::path::Path) -> (
        Emitter, NetworkMode,
        std::path::PathBuf,
    ) {
        (Emitter::human(), NetworkMode::HttpOnly, root.to_path_buf())
    }

    /// 终态 succeeded：回放历史日志（manager 代理）+ completed(成功)，不碰 sync、不自动 pull。
    #[tokio::test]
    async fn resume_terminal_succeeded_replays_history_and_completes_without_resyncing() {
        let root = temp_dir("terminal-succeeded");
        let manager = ManagerClient::new(spawn(
            Router::new()
                .route("/v1/builds/{id}", get(|| async { Json(snapshot_body("succeeded", false, true)) }))
                .route("/v1/builds/{id}/logs", get(|| async { "历史日志行1\n历史日志行2" })),
        ).await);
        let (emitter, mode, _) = resume_args(&root);

        let code = resume(
            emitter, &manager, "tok", &project(), &root, "job_test1", "/ws",
            &mode, false, false, 0.4,
            Some(HttpWorkspaceSyncTestOverride::for_tests()), // 方案 A 后 HTTP 同步只对测试开放，见 select.rs
        )
        .await
        .expect("attach 不应失败");
        assert_eq!(code, ExitCode::Success);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 终态 failed：completed(failed) + RemoteFailure(1)，不回放成功路径的 pull。
    #[tokio::test]
    async fn resume_terminal_failed_emits_completed_without_pull() {
        let root = temp_dir("terminal-failed");
        let manager = ManagerClient::new(spawn(
            Router::new().route("/v1/builds/{id}", get(|| async { Json(snapshot_body("failed", false, true)) })),
        ).await);
        let (emitter, mode, _) = resume_args(&root);

        let code = resume(
            emitter, &manager, "tok", &project(), &root, "job_test1", "/ws",
            &mode, false, false, 0.4,
            Some(HttpWorkspaceSyncTestOverride::for_tests()), // 方案 A 后 HTTP 同步只对测试开放，见 select.rs
        )
        .await
        .expect("attach 不应失败");
        assert_eq!(code, ExitCode::RemoteFailure);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// jobSecret 缺失：结构化 error 事件 + Infra(3)，不退回解析本地旧日志。
    #[tokio::test]
    async fn resume_missing_job_secret_returns_infra_without_guessing() {
        let root = temp_dir("missing-secret");
        let manager = ManagerClient::new(spawn(
            Router::new().route("/v1/builds/{id}", get(|| async { Json(snapshot_body("running", true, false)) })),
        ).await);
        let (emitter, mode, _) = resume_args(&root);

        let code = resume(
            emitter, &manager, "tok", &project(), &root, "job_test1", "/ws",
            &mode, false, false, 0.4,
            Some(HttpWorkspaceSyncTestOverride::for_tests()), // 方案 A 后 HTTP 同步只对测试开放，见 select.rs
        )
        .await
        .expect("jobSecret 缺失是业务分支，不应是 Err");
        assert_eq!(code, ExitCode::Infra);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// get_build 被拒（JOB_NOT_FOUND）：结构化 error + Usage(2)。
    #[tokio::test]
    async fn resume_get_build_rejected_returns_usage() {
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        let root = temp_dir("rejected");
        let manager = ManagerClient::new(spawn(
            Router::new().route(
                "/v1/builds/{id}",
                get(|| async {
                    (StatusCode::NOT_FOUND, Json(serde_json::json!({"error": "not found", "code": "JOB_NOT_FOUND"}))).into_response()
                }),
            ),
        ).await);
        let (emitter, mode, _) = resume_args(&root);

        let code = resume(
            emitter, &manager, "tok", &project(), &root, "job_test1", "/ws",
            &mode, false, false, 0.4,
            Some(HttpWorkspaceSyncTestOverride::for_tests()), // 方案 A 后 HTTP 同步只对测试开放，见 select.rs
        )
        .await
        .expect("拒绝是业务分支，不应是 Err");
        assert_eq!(code, ExitCode::Usage);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// running 状态：跳过同步，直接等日志流到终态（验证不调用任何 sync 端点）。
    #[tokio::test]
    async fn resume_running_skips_sync_and_streams_to_terminal() {
        let root = temp_dir("running");
        let status_calls = Arc::new(AtomicUsize::new(0));
        let manager = ManagerClient::new(spawn(
            Router::new().route(
                "/v1/builds/{id}",
                get({
                    let status_calls = status_calls.clone();
                    move || {
                        let status_calls = status_calls.clone();
                        async move {
                            // 第一次 running，之后 succeeded（终态）。
                            if status_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                                Json(snapshot_body("running", true, true))
                            } else {
                                Json(snapshot_body("succeeded", true, true))
                            }
                        }
                    }
                }),
            ),
        ).await);
        let (emitter, mode, _) = resume_args(&root);

        let code = resume(
            emitter, &manager, "tok", &project(), &root, "job_test1", "/ws",
            &mode, false, false, 0.4,
            Some(HttpWorkspaceSyncTestOverride::for_tests()), // 方案 A 后 HTTP 同步只对测试开放，见 select.rs
        )
        .await
        .expect("attach 不应失败");
        assert_eq!(code, ExitCode::Success, "running→succeeded 应正常收尾");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 【reviewer 打回 MAJOR 的回归】machine 模式：running 起点恢复，日志只经 job transport
    /// 流一遍，`finish_terminal` 不得再用 manager-proxy 把同一份日志从 seq 0 重放一遍——
    /// 断言 transport 全程唯一（同一个 job 里绝不出现 job-transport 与 manager-proxy 并存）、
    /// seq 全局严格递增不重复。修复前这条会红：live 流完 seq 0..N 后又冒出 manager-proxy 的 seq 0。
    #[tokio::test]
    async fn machine_mode_running_recovery_streams_logs_once_via_job_transport_only() {
        crate::cli::output::test_events::enable();
        let root = temp_dir("machine-running");
        let manager_logs_calls = Arc::new(AtomicUsize::new(0));

        // 假 runner：SSE 日志两条（job transport 路径），流完即断开。
        let runner_router = Router::new().route(
            "/v1/jobs/{id}/logs",
            get(|| async {
                (
                    axum::http::StatusCode::OK,
                    "event: log\ndata: {\"seq\":1,\"line\":\"LIVE LINE 1\"}\n\nevent: log\ndata: {\"seq\":2,\"line\":\"LIVE LINE 2\"}\n\nevent: done\ndata: {}\n\n",
                )
                    .into_response()
            }),
        );
        let runner_base = spawn(runner_router).await;

        let status_calls = Arc::new(AtomicUsize::new(0));
        let manager = ManagerClient::new(spawn(
            Router::new()
                .route(
                    "/v1/builds/{id}",
                    get({
                        let runner_base = runner_base.clone();
                        let status_calls = status_calls.clone();
                        move || {
                            let runner_base = runner_base.clone();
                            let status_calls = status_calls.clone();
                            async move {
                                if status_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                                    Json(snapshot_body_with_runner("running", &runner_base))
                                } else {
                                    Json(snapshot_body_with_runner("succeeded", &runner_base))
                                }
                            }
                        }
                    }),
                )
                // manager-proxy 历史日志：修复后 running 路径永远不该走到这里。
                .route(
                    "/v1/builds/{id}/logs",
                    get({
                        let manager_logs_calls = manager_logs_calls.clone();
                        move || {
                            let manager_logs_calls = manager_logs_calls.clone();
                            async move {
                                manager_logs_calls.fetch_add(1, Ordering::SeqCst);
                                "HISTORY LINE 1\nHISTORY LINE 2"
                            }
                        }
                    }),
                ),
        ).await);

        let code = resume(
            Emitter::machine(OutputFormat::Ndjson),
            &manager, "tok", &project(), &root, "job_test1", "/ws",
            &NetworkMode::HttpOnly, false, false, 0.4,
            Some(HttpWorkspaceSyncTestOverride::for_tests()), // 方案 A 后 HTTP 同步只对测试开放，见 select.rs
        )
        .await
        .expect("attach 不应失败");
        assert_eq!(code, ExitCode::Success);

        let events = crate::cli::output::test_events::take();
        let log_events: Vec<&LogEvent> = events
            .iter()
            .filter_map(|e| match e {
                IdeEvent::Log(l) => Some(l),
                _ => None,
            })
            .collect();
        assert!(!log_events.is_empty(), "running 恢复应至少产出两条 log 事件");

        // 断言 1：transport 全程唯一（job-transport），绝不混入 manager-proxy。
        for l in &log_events {
            assert_eq!(
                l.transport,
                Some(LogTransport::JobTransport),
                "running 恢复路径的 log 必须只走 job-transport，不得混入 manager-proxy"
            );
        }
        // 断言 2：seq 严格递增、不重复。
        let mut prev: Option<u64> = None;
        for l in &log_events {
            if let Some(p) = prev {
                assert!(l.seq > p, "log seq 必须严格递增，实际 {p} -> {}", l.seq);
            }
            prev = Some(l.seq);
        }
        // 断言 3：manager 代理日志端点从未被调用。
        assert_eq!(
            manager_logs_calls.load(Ordering::SeqCst),
            0,
            "running 恢复路径不该回放 manager-proxy 历史日志"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 【与上一条成对的反证】machine 模式：attach 起点本身就是终态，才该走 manager-proxy 回放。
    /// 这一条防的是"为了修双渲染把回放整个删掉"这种更笨的实现——终态起点回放被删掉，这条会红
    /// （§㊸：先问有没有更笨的实现能同时通过验收）。
    #[tokio::test]
    async fn machine_mode_terminal_start_replays_history_via_manager_proxy() {
        crate::cli::output::test_events::enable();
        let root = temp_dir("machine-terminal");
        let manager = ManagerClient::new(spawn(
            Router::new()
                .route("/v1/builds/{id}", get(|| async { Json(snapshot_body("succeeded", false, true)) }))
                .route("/v1/builds/{id}/logs", get(|| async { "HISTORY LINE 1\nHISTORY LINE 2" })),
        ).await);

        let code = resume(
            Emitter::machine(OutputFormat::Ndjson),
            &manager, "tok", &project(), &root, "job_test1", "/ws",
            &NetworkMode::HttpOnly, false, false, 0.4,
            Some(HttpWorkspaceSyncTestOverride::for_tests()), // 方案 A 后 HTTP 同步只对测试开放，见 select.rs
        )
        .await
        .expect("attach 不应失败");
        assert_eq!(code, ExitCode::Success);

        let events = crate::cli::output::test_events::take();
        let log_events: Vec<&LogEvent> = events
            .iter()
            .filter_map(|e| match e {
                IdeEvent::Log(l) => Some(l),
                _ => None,
            })
            .collect();
        assert!(!log_events.is_empty(), "终态起点 attach 应回放历史日志");

        for l in &log_events {
            assert_eq!(
                l.transport,
                Some(LogTransport::ManagerProxy),
                "终态起点 attach 的 log 必须走 manager-proxy 回放"
            );
        }
        let mut prev: Option<u64> = None;
        for l in &log_events {
            if let Some(p) = prev {
                assert!(l.seq > p, "回放 log seq 必须严格递增，实际 {p} -> {}", l.seq);
            }
            prev = Some(l.seq);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// leased 状态：恢复续租 + 同步 + ready + 流日志 + 终态。验证真的打了续租和同步端点
    /// （而非 running 那条跳过同步的路径）。
    #[tokio::test]
    async fn resume_leased_resumes_lease_and_syncs() {
        let root = temp_dir("leased");
        std::fs::write(root.join("input.txt"), "source").unwrap();
        let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        // 假 runner：workspace-init/manifest/full/reserve + 日志（HTTP 数据面）。
        let runner_router = Router::new()
            .route("/v1/sync/{project}/workspace-init", axum::routing::put({
                let calls = calls.clone();
                move || { let calls = calls.clone(); async move { calls.lock().unwrap().push("workspace-init".into()); Json(serde_json::json!({"syncRulesHash": "sha256:abc", "manifestVersion": 1, "rebuilt": true})) } }
            }))
            .route("/v1/sync/{project}/manifest", get({
                let calls = calls.clone();
                move || { let calls = calls.clone(); async move { calls.lock().unwrap().push("manifest".into()); Json(serde_json::json!({"manifestVersion": 1, "entries": []})) } }
            }))
            .route("/v1/sync/{project}/full", axum::routing::post({
                let calls = calls.clone();
                move || { let calls = calls.clone(); async move { calls.lock().unwrap().push("full".into()); Json(serde_json::json!({"manifestVersion": 2})) } }
            }))
            .route("/v1/sync/{project}/reserve", axum::routing::post({
                let calls = calls.clone();
                move || { let calls = calls.clone(); async move { calls.lock().unwrap().push("reserve".into()); Json(serde_json::json!({"reservationId": "rsv_1", "manifestVersion": 2, "expiresAt": 9_999})) } }
            }))
            .route("/v1/jobs/{id}/logs", get({
                let calls = calls.clone();
                move || { let calls = calls.clone(); async move { calls.lock().unwrap().push("logs".into()); (axum::http::StatusCode::OK, "event: log\ndata: {\"seq\":1,\"line\":\"BUILD OUTPUT\"}\n\nevent: done\ndata: {}\n\n").into_response() } }
            }));
        let runner_base = spawn(runner_router).await;
        let status_calls = Arc::new(AtomicUsize::new(0));
        let manager = ManagerClient::new(spawn(
            Router::new()
                .route("/v1/builds/{id}", get({
                    let runner_base = runner_base.clone();
                    let status_calls = status_calls.clone();
                    move || {
                        let runner_base = runner_base.clone();
                        let status_calls = status_calls.clone();
                        async move {
                            if status_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                                Json(snapshot_body_with_runner("leased", &runner_base))
                            } else {
                                Json(snapshot_body_with_runner("succeeded", &runner_base))
                            }
                        }
                    }
                }))
                .route("/v1/builds/{id}/lease", axum::routing::put({
                    let calls = calls.clone();
                    move || { let calls = calls.clone(); async move { calls.lock().unwrap().push("lease".into()); Json(serde_json::json!({"leaseUntil": 9_999})) } }
                }))
                .route("/v1/builds/{id}/ready", axum::routing::post({
                    let calls = calls.clone();
                    move || { let calls = calls.clone(); async move { calls.lock().unwrap().push("ready".into()); Json(serde_json::json!({"status": "queued", "runnerQueuePosition": 0, "etaSeconds": null})) } }
                })),
        ).await);

        let (emitter, mode, _) = resume_args(&root);
        let code = resume(
            emitter, &manager, "tok", &project(), &root, "job_test1", "/ws",
            &mode, false, false, 0.4,
            Some(HttpWorkspaceSyncTestOverride::for_tests()), // 方案 A 后 HTTP 同步只对测试开放，见 select.rs
        )
        .await
        .expect("attach 不应失败");
        assert_eq!(code, ExitCode::Success);
        let seq = calls.lock().unwrap();
        // lease 续租在 sync 前，workspace-init/manifest/full/reserve 是同步链路，logs 是流日志。
        assert_eq!(
            seq.as_slice(),
            ["lease", "workspace-init", "manifest", "full", "lease", "reserve", "ready", "logs"],
            "leased 恢复必须走 续租→同步→reserve→ready→日志 的完整链路"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn snapshot_body_with_runner(status: &str, runner_base: &str) -> serde_json::Value {
        serde_json::json!({
            "jobId": "job_test1", "project": "demo", "command": ["true"], "artifacts": [],
            "status": status, "timeline": {"createdAt": 1},
            "jobSecret": "js_test1",
            "runner": {"id": "run_test1", "name": "runner-a", "httpUrl": runner_base},
            "workspaceQueuePosition": null, "runnerQueuePosition": null,
            "etaSeconds": null, "uncertainSince": null, "syncStats": null,
            "allocationStats": null, "executionStats": null,
            "error": null, "errorCode": null, "jobSecretExpiresAt": null
        })
    }

    /// 三档形态（2026-09-03 起跟 `pull`/`cancel` 统一）：显式 id → 本目录 `last_job_id`
    /// → 报错要求显式 id。
    ///
    /// ⚠️ 这里测不到第二档（读到 state 的正例）——那需要重定向 `forge_home()`，而它读的是
    /// 进程级 `$HOME`，在共享的 `cargo test` 进程里改它会影响并行跑的其它用例。第二档由
    /// `tests/resolve_job_id_cli.rs` 用真实子进程 + 隔离 `$HOME` 覆盖（那里能把 state 文件
    /// 真的写进去）。**这条注释是为了让下一个人知道缺的那一档在哪测，不是漏了。**
    #[test]
    fn resolve_job_id_prefers_explicit_then_errors_when_this_workdir_has_no_record() {
        let root = temp_dir("resolve");
        let explicit = AttachArgs { job_id: Some("job_a".into()), last: false, force_relay: false };
        assert_eq!(
            resolve_job_id(&explicit, &root).unwrap().as_deref(),
            Some("job_a"),
            "显式给了 id 就必须用它"
        );

        // 🔴 `--last` 现在是冗余参数：传与不传必须等价。旧实现里不传 `--last` 会以
        // "需要 <job_id> 或 --last" 报错、传了才去读 state——两者报的是不同的错。
        for args in [
            AttachArgs { job_id: None, last: false, force_relay: false },
            AttachArgs { job_id: None, last: true, force_relay: false },
        ] {
            // 🔴 **返回 `Ok(None)`，不是 `Err`**（2026-09-04）。断言这个形状本身就是防回归的：
            // 一旦有人改回 `bail!`，这条会编译失败（`unwrap()` 拿到 None 后 as_deref 比较
            // 不成立 ⇒ 断言红），而"改回 bail"在真实二进制上的表现只是退出码从 2 变 3、
            // 机器事件从"用法错误"变回 `retryable:true`——没有人会为此去跑一次 attach。
            let resolved = resolve_job_id(&args, &root)
                .expect("本目录没有记录不是错误，不该 Err")
                .is_some();
            assert!(!resolved, "本目录没有构建记录必须走 Ok(None)（用法出口），实际拿到了一个 id");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 🔴 这条用法错误的**机器面**必须与人类面同一语义：`exit_code = Usage(2)` 且
    /// **`retryable = false`**。
    ///
    /// 【为什么不满足于"退出码是 2"】按 §㊸ 自查"有没有一个更笨的实现也能过"：只测退出码的
    /// 话，一个"永远返回 Usage、事件里照样写 retryable:true"的实现照样全绿——而那正是这次要
    /// 修的 bug 的另一半。所以这里测**事件内容**，两个方向都测：Usage ⇒ 不可重试，
    /// NotReady ⇒ 可重试（缺了后半条，"一律 false"的实现也能过）。
    #[test]
    fn local_error_event_maps_usage_to_non_retryable_and_not_ready_to_retryable() {
        let usage = local_error_event(
            None,
            "attach",
            "NO_WORKSPACE_RECORD",
            "本工作目录没有提交过构建记录",
            ExitCode::Usage,
        );
        assert!(
            !usage.retryable,
            "用法错误标成可重试，会让插件对着一个『重试一百次也不会变成有记录』的事反复重试"
        );
        assert_eq!(
            usage.exit_code,
            ExitCode::Usage.as_i32() as i64,
            "事件里写的退出码必须与进程真实退出码一致（不一致时机器面与人类面各说一套）"
        );
        assert_ne!(usage.code, "INFRA", "不能再把用法问题报成基础设施失败");

        // 反向半条：暂时性失败仍然必须可重试。
        let not_ready = local_error_event(
            Some("job_x"),
            "attach",
            "RUNNER_UNREACHABLE",
            "runner 暂时够不到",
            ExitCode::NotReady,
        );
        assert!(not_ready.retryable, "NotReady 的定义就是『稍后重发同样的请求会成功』");
        assert_eq!(not_ready.job_id.as_deref(), Some("job_x"));
    }

    /// 🔴 租约负例的文档化行为钉（docs/client/11 §3.1.6）：detach 出去的 job 无人续租，
    /// 60s 后租约过期——manager 会把它推进 failed（errorCode=LEASE_EXPIRED）。
    /// attach 对这种 job 必须如实报告失败（completed failed + 非零退出码），
    /// 不静默、不伪装成功。60s 真实窗口由 E2E 实跑；这里钉「如实报告」这一半。
    #[tokio::test]
    async fn resume_lease_expired_job_reports_failed_loudly() {
        let root = temp_dir("lease-expired");
        let manager = ManagerClient::new(spawn(
            Router::new()
                .route(
                    "/v1/builds/{id}",
                    get(|| async {
                        Json(serde_json::json!({
                            "jobId": "job_lease", "project": "demo", "command": ["true"], "artifacts": [],
                            "status": "failed", "timeline": {"createdAt": 1},
                            "jobSecret": "js_1", "runner": null,
                            "workspaceQueuePosition": null, "runnerQueuePosition": null,
                            "etaSeconds": null, "uncertainSince": null, "syncStats": null,
                            "allocationStats": null, "executionStats": null,
                            "error": "lease expired", "errorCode": "LEASE_EXPIRED", "jobSecretExpiresAt": null
                        }))
                    }),
                ),
        ).await);
        let (emitter, mode, _) = resume_args(&root);
        let code = resume(
            emitter, &manager, "tok", &project(), &root, "job_lease", "/ws",
            &mode, false, false, 0.4,
            Some(HttpWorkspaceSyncTestOverride::for_tests()),
        )
        .await
        .expect("attach 对终态 job 不应发生基础设施错误");
        assert_eq!(code, ExitCode::RemoteFailure, "LEASE_EXPIRED 的 job 必须报失败（响亮，非静默）");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 🔴 SPEC S3 回放落盘规则——正例：build.log 不存在（别的机器发起的/升级前的历史）
    /// ⇒ 回放落盘，正好补全历史。
    #[tokio::test]
    async fn replay_history_logs_mirrors_to_disk_when_build_log_missing() {
        let base = crate::ide::file_sink::test_support::temp_base("attach-replay-missing");
        let _sink = crate::ide::file_sink::test_support::init_job_in(&base, "sess_replay1", "job_mirror1");
        let manager = ManagerClient::new(spawn(
            Router::new().route("/v1/builds/{id}/logs", get(|| async { "HISTORY LINE 1\nHISTORY LINE 2" })),
        ).await);
        replay_history_logs(Emitter::human(), &manager, "tok", "job_mirror1").await;
        let log = std::fs::read_to_string(
            crate::ide::file_sink::test_support::build_log_path_in(&base, "job_mirror1"),
        )
        .expect("回放应补全出 build.log");
        assert_eq!(log, "HISTORY LINE 1\nHISTORY LINE 2\n");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 🔴 SPEC S3 回放落盘规则——反例：build.log 已存在且非空（本机 run 已实时镜像过）
    /// ⇒ 回放**不写盘**，无脑 tee 会把同一份日志追加第二遍。
    #[tokio::test]
    async fn replay_history_logs_does_not_rewrite_existing_build_log() {
        let base = crate::ide::file_sink::test_support::temp_base("attach-replay-existing");
        let _sink = crate::ide::file_sink::test_support::init_job_in(&base, "sess_replay2", "job_mirror2");
        let log_path =
            crate::ide::file_sink::test_support::build_log_path_in(&base, "job_mirror2");
        std::fs::write(&log_path, "LIVE LINE FROM RUN\n").unwrap();
        let manager = ManagerClient::new(spawn(
            Router::new().route("/v1/builds/{id}/logs", get(|| async { "HISTORY LINE 1\nHISTORY LINE 2" })),
        ).await);
        replay_history_logs(Emitter::human(), &manager, "tok", "job_mirror2").await;
        let log = std::fs::read_to_string(&log_path).unwrap();
        assert_eq!(
            log, "LIVE LINE FROM RUN\n",
            "build.log 已存在且非空时回放不得追加（重复日志 = UI 同屏两遍）"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 供 attach 窗口 A/B 回归测试共用的最小假 runner 与忠实状态机假 manager。
    async fn spawn_attach_stateful_lease_ready_servers(
        ready_delay: std::time::Duration,
    ) -> (
        ManagerClient,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
    ) {
        use std::sync::atomic::AtomicBool;
        let runner_router = Router::new()
            .route(
                "/v1/sync/{project}/workspace-init",
                axum::routing::put(|_body: axum::body::Bytes| async {
                    Json(serde_json::json!({"syncRulesHash": "sha256:abc", "manifestVersion": 1, "rebuilt": true}))
                }),
            )
            .route(
                "/v1/sync/{project}/manifest",
                get(|| async { Json(serde_json::json!({"manifestVersion": 1, "entries": []})) }),
            )
            .route(
                "/v1/sync/{project}/full",
                axum::routing::post(|_body: axum::body::Bytes| async { Json(serde_json::json!({"manifestVersion": 2})) }),
            )
            .route(
                "/v1/sync/{project}/reserve",
                axum::routing::post(|_body: axum::body::Bytes| async {
                    Json(serde_json::json!({"reservationId": "rsv_1", "manifestVersion": 2, "expiresAt": 9_999}))
                }),
            )
            .route(
                "/v1/jobs/{id}/logs",
                get(|| async {
                    (
                        axum::http::StatusCode::OK,
                        "event: log\ndata: {\"seq\":1,\"line\":\"BUILD OUTPUT\"}\n\nevent: done\ndata: {}\n\n",
                    )
                        .into_response()
                }),
            );
        let runner_base = spawn(runner_router).await;

        let ready_started = Arc::new(AtomicBool::new(false));
        let lease_before_ready = Arc::new(AtomicUsize::new(0));
        let lease_after_ready = Arc::new(AtomicUsize::new(0));
        let status_calls = Arc::new(AtomicUsize::new(0));

        let manager = ManagerClient::new(
            spawn(
                Router::new()
                    .route(
                        "/v1/builds/{id}",
                        get({
                            let runner_base = runner_base.clone();
                            let status_calls = status_calls.clone();
                            move || {
                                let runner_base = runner_base.clone();
                                let status_calls = status_calls.clone();
                                async move {
                                    if status_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                                        Json(snapshot_body_with_runner("leased", &runner_base))
                                    } else {
                                        Json(snapshot_body_with_runner("succeeded", &runner_base))
                                    }
                                }
                            }
                        }),
                    )
                    .route(
                        "/v1/builds/{id}/lease",
                        axum::routing::put({
                            let ready_started = ready_started.clone();
                            let lease_before_ready = lease_before_ready.clone();
                            let lease_after_ready = lease_after_ready.clone();
                            move |_body: axum::body::Bytes| {
                                let ready_started = ready_started.clone();
                                let lease_before_ready = lease_before_ready.clone();
                                let lease_after_ready = lease_after_ready.clone();
                                async move {
                                    if ready_started.load(Ordering::SeqCst) {
                                        lease_after_ready.fetch_add(1, Ordering::SeqCst);
                                        (
                                            axum::http::StatusCode::CONFLICT,
                                            Json(serde_json::json!({
                                                "error": "job already queued",
                                                "code": "WRONG_STATE"
                                            })),
                                        )
                                            .into_response()
                                    } else {
                                        lease_before_ready.fetch_add(1, Ordering::SeqCst);
                                        (
                                            axum::http::StatusCode::OK,
                                            Json(serde_json::json!({"leaseUntil": 9_999})),
                                        )
                                            .into_response()
                                    }
                                }
                            }
                        }),
                    )
                    .route(
                        "/v1/builds/{id}/ready",
                        axum::routing::post({
                            let ready_started = ready_started.clone();
                            move |_body: axum::body::Bytes| {
                                let ready_started = ready_started.clone();
                                async move {
                                    ready_started.store(true, Ordering::SeqCst);
                                    if !ready_delay.is_zero() {
                                        tokio::time::sleep(ready_delay).await;
                                    }
                                    Json(serde_json::json!({
                                        "status": "queued",
                                        "runnerQueuePosition": 0,
                                        "etaSeconds": null
                                    }))
                                }
                            }
                        }),
                    ),
            )
            .await,
        );

        (manager, lease_before_ready, lease_after_ready)
    }

    /// attach 同源窗口 A 回归测试：慢 `POST /ready`（150ms）+ 高频 `LeaseKeepalive`（10ms）。
    #[tokio::test]
    async fn resume_leased_slow_ready_with_high_freq_keepalive_does_not_false_abort() {
        crate::cli::output::test_events::enable();
        let root = temp_dir("attach-race-window-a");
        std::fs::write(root.join("input.txt"), "source").unwrap();
        let (manager, _lease_before_ready, lease_after_ready) =
            spawn_attach_stateful_lease_ready_servers(std::time::Duration::from_millis(150)).await;
        let _keepalive_guard = crate::cli::run::lease_keepalive_test_support::install_interval_override(
            std::time::Duration::from_millis(10),
        );

        let code = resume(
            Emitter::machine(OutputFormat::Ndjson),
            &manager,
            "tok",
            &project(),
            &root,
            "job_test1",
            "/ws",
            &NetworkMode::HttpOnly,
            false,
            false,
            0.4,
            Some(HttpWorkspaceSyncTestOverride::for_tests()),
        )
        .await
        .expect("attach 慢 POST /ready 不应失败");

        assert_eq!(code, ExitCode::Success);
        assert_eq!(
            lease_after_ready.load(Ordering::SeqCst),
            0,
            "attach 的 POST /ready 期间绝不允许再有后台 PUT /lease 并发"
        );
        let events = crate::cli::output::test_events::take();
        assert!(events.iter().any(|e| matches!(e, IdeEvent::SyncCompleted(_))));
        assert!(events.iter().any(|e| matches!(e, IdeEvent::Completed(c) if matches!(c.job_status, TerminalJobStatus::Succeeded))));
        assert!(!events.iter().any(|e| matches!(e, IdeEvent::Error(_))));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// attach 同源窗口 B 回归测试：0ms `POST /ready` + 慢 `transport.shutdown()`（150ms）+ 高频 keepalive。
    #[tokio::test]
    async fn resume_leased_slow_transport_shutdown_with_high_freq_keepalive_does_not_false_abort() {
        let root = temp_dir("attach-race-window-b");
        std::fs::write(root.join("input.txt"), "source").unwrap();
        let (manager, lease_before_ready, lease_after_ready) =
            spawn_attach_stateful_lease_ready_servers(std::time::Duration::ZERO).await;
        let _keepalive_guard = crate::cli::run::lease_keepalive_test_support::install_interval_override(
            std::time::Duration::from_millis(10),
        );
        let _shutdown_guard =
            crate::cli::run::lease_keepalive_test_support::install_transport_shutdown_delay(
                std::time::Duration::from_millis(150),
            );

        let code = resume(
            Emitter::human(),
            &manager,
            "tok",
            &project(),
            &root,
            "job_test1",
            "/ws",
            &NetworkMode::HttpOnly,
            false,
            false,
            0.4,
            Some(HttpWorkspaceSyncTestOverride::for_tests()),
        )
        .await
        .expect("attach 慢 transport.shutdown() 不应失败");

        assert_eq!(code, ExitCode::Success);
        assert!(
            lease_before_ready.load(Ordering::SeqCst) >= 4,
            "反证：慢 shutdown 期间高频 LeaseKeepalive 应有合法续租（实际 {} 次）",
            lease_before_ready.load(Ordering::SeqCst)
        );
        assert_eq!(lease_after_ready.load(Ordering::SeqCst), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// attach 反向哨兵回归测试：sync 期间后台 `PUT /lease` 真实返回 `410 LEASE_EXPIRED` 时，
    /// 必须 fail-fast 中止、发出终态 `IdeEvent::Error`、不发 `SyncCompleted`、不发 `POST /ready`，
    /// 且不调用 `DELETE /v1/builds/{id}`（attach 从不 `abandon_job`）。
    #[tokio::test]
    async fn resume_leased_real_lease_expired_during_sync_emits_error_without_abandoning() {
        crate::cli::output::test_events::enable();
        let root = temp_dir("attach-race-sentinel-expired");
        std::fs::write(root.join("input.txt"), "source").unwrap();
        let ready_calls = Arc::new(AtomicUsize::new(0));
        let cancel_calls = Arc::new(AtomicUsize::new(0));
        let lease_calls = Arc::new(AtomicUsize::new(0));

        let runner_router = Router::new()
            .route(
                "/v1/sync/{project}/workspace-init",
                axum::routing::put(|_body: axum::body::Bytes| async {
                    Json(serde_json::json!({"syncRulesHash": "sha256:abc", "manifestVersion": 1, "rebuilt": true}))
                }),
            )
            .route(
                "/v1/sync/{project}/manifest",
                get(|| async { Json(serde_json::json!({"manifestVersion": 1, "entries": []})) }),
            )
            .route(
                "/v1/sync/{project}/full",
                axum::routing::post(|| async {
                    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    Json(serde_json::json!({"manifestVersion": 2}))
                }),
            );
        let runner_base = spawn(runner_router).await;

        let manager = ManagerClient::new(
            spawn(
                Router::new()
                    .route(
                        "/v1/builds/{id}",
                        get({
                            let runner_base = runner_base.clone();
                            move || {
                                let runner_base = runner_base.clone();
                                async move { Json(snapshot_body_with_runner("leased", &runner_base)) }
                            }
                        })
                        .delete({
                            let cancel_calls = cancel_calls.clone();
                            move || {
                                let cancel_calls = cancel_calls.clone();
                                async move {
                                    cancel_calls.fetch_add(1, Ordering::SeqCst);
                                    Json(serde_json::json!({"jobId": "job_test1", "status": "canceled"}))
                                }
                            }
                        }),
                    )
                    .route(
                        "/v1/builds/{id}/lease",
                        axum::routing::put({
                            let lease_calls = lease_calls.clone();
                            move |_body: axum::body::Bytes| {
                                let lease_calls = lease_calls.clone();
                                async move {
                                    if lease_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                                        (
                                            axum::http::StatusCode::OK,
                                            Json(serde_json::json!({"leaseUntil": 9_999})),
                                        )
                                            .into_response()
                                    } else {
                                        (
                                            axum::http::StatusCode::GONE,
                                            Json(serde_json::json!({
                                                "error": "lease expired",
                                                "code": "LEASE_EXPIRED"
                                            })),
                                        )
                                            .into_response()
                                    }
                                }
                            }
                        }),
                    )
                    .route(
                        "/v1/builds/{id}/ready",
                        axum::routing::post({
                            let ready_calls = ready_calls.clone();
                            move |_body: axum::body::Bytes| {
                                let ready_calls = ready_calls.clone();
                                async move {
                                    ready_calls.fetch_add(1, Ordering::SeqCst);
                                    Json(serde_json::json!({"status": "queued", "runnerQueuePosition": 0, "etaSeconds": null}))
                                }
                            }
                        }),
                    ),
            )
            .await,
        );

        let _keepalive_guard = crate::cli::run::lease_keepalive_test_support::install_interval_override(
            std::time::Duration::from_millis(15),
        );

        let code = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            resume(
                Emitter::machine(OutputFormat::Ndjson),
                &manager,
                "tok",
                &project(),
                &root,
                "job_test1",
                "/ws",
                &NetworkMode::HttpOnly,
                false,
                false,
                0.4,
                Some(HttpWorkspaceSyncTestOverride::for_tests()),
            ),
        )
        .await
        .expect("attach 同步期间真实 LEASE_EXPIRED 必须 fail-fast 中止")
        .expect("LEASE_EXPIRED 应走业务拒绝出口");

        assert_eq!(code, ExitCode::Usage);
        assert_eq!(ready_calls.load(Ordering::SeqCst), 0);
        assert_eq!(cancel_calls.load(Ordering::SeqCst), 0, "attach 从不调用 abandon_job");

        let events = crate::cli::output::test_events::take();
        assert!(
            !events.iter().any(|e| matches!(e, IdeEvent::SyncCompleted(_))),
            "租约失效打断时不得发 SyncCompleted: {events:?}"
        );
        match events.last() {
            Some(IdeEvent::Error(err)) => {
                assert_eq!(err.job_id.as_deref(), Some("job_test1"));
                assert_eq!(err.stage, "lease");
                assert_eq!(err.code, "LEASE_EXPIRED");
                assert!(!err.retryable);
                assert_eq!(err.exit_code, ExitCode::Usage.as_i32() as i64);
            }
            other => panic!("attach 租约失效必须发出终态 IdeEvent::Error，实际: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 回归单测：`attach` 同步阶段遇 `CapabilityExpired` 时，必须重建 transport、优雅关闭旧 transport、
    /// 重跑 `sync_and_reserve` 并在 `LeaseKeepalive` 停止后成功完成 `POST /ready` 与日志流。
    #[tokio::test]
    async fn attach_sync_reopens_on_capability_expired_closes_old_transport_and_completes_ready_and_logs() {
        use crate::api::HttpRunnerTransport;
        use crate::network::session::SessionRejectedError;
        use forge_proto::data_plane::DataErrorCode;
        use std::sync::atomic::AtomicBool;

        crate::cli::output::test_events::enable();
        let root = temp_dir("attach-reopen-cap-expired");
        std::fs::write(root.join("input.txt"), "source").unwrap();

        let runner_router = Router::new()
            .route(
                "/v1/sync/{project}/workspace-init",
                axum::routing::put(|_body: axum::body::Bytes| async {
                    Json(serde_json::json!({"syncRulesHash": "sha256:abc", "manifestVersion": 1, "rebuilt": true}))
                }),
            )
            .route(
                "/v1/sync/{project}/manifest",
                get(|| async { Json(serde_json::json!({"manifestVersion": 1, "entries": []})) }),
            )
            .route(
                "/v1/sync/{project}/full",
                axum::routing::post(|_body: axum::body::Bytes| async {
                    Json(serde_json::json!({"manifestVersion": 2}))
                }),
            )
            .route(
                "/v1/sync/{project}/reserve",
                axum::routing::post(|_body: axum::body::Bytes| async {
                    Json(serde_json::json!({"reservationId": "rsv_reopen", "manifestVersion": 2, "expiresAt": 9_999}))
                }),
            )
            .route(
                "/v1/jobs/{id}/logs",
                get(|| async {
                    (
                        axum::http::StatusCode::OK,
                        "event: log\ndata: {\"seq\":1,\"line\":\"REOPENED BUILD LOG\"}\n\nevent: done\ndata: {}\n\n",
                    )
                        .into_response()
                }),
            );
        let runner_base = spawn(runner_router).await;

        let ready_calls = Arc::new(AtomicUsize::new(0));
        let status_calls = Arc::new(AtomicUsize::new(0));
        let manager = ManagerClient::new(
            spawn(
                Router::new()
                    .route(
                        "/v1/builds/{id}/lease",
                        axum::routing::put(|_body: axum::body::Bytes| async {
                            Json(serde_json::json!({"leaseUntil": 9_999}))
                        }),
                    )
                    .route(
                        "/v1/builds/{id}/ready",
                        axum::routing::post({
                            let ready_calls = ready_calls.clone();
                            move |_body: axum::body::Bytes| {
                                let ready_calls = ready_calls.clone();
                                async move {
                                    ready_calls.fetch_add(1, Ordering::SeqCst);
                                    Json(serde_json::json!({"status": "queued", "runnerQueuePosition": 0, "etaSeconds": null}))
                                }
                            }
                        }),
                    )
                    .route(
                        "/v1/builds/{id}",
                        get({
                            let runner_base = runner_base.clone();
                            let status_calls = status_calls.clone();
                            move || {
                                let runner_base = runner_base.clone();
                                let status_calls = status_calls.clone();
                                async move {
                                    if status_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                                        Json(snapshot_body_with_runner("running", &runner_base))
                                    } else {
                                        Json(snapshot_body_with_runner("succeeded", &runner_base))
                                    }
                                }
                            }
                        }),
                    ),
            )
            .await,
        );

        let makes = Arc::new(AtomicUsize::new(0));
        let closed_ids = Arc::new(std::sync::Mutex::new(Vec::<usize>::new()));
        let syncing_status_emitted = AtomicBool::new(false);
        let emitter = Emitter::machine(OutputFormat::Ndjson);
        let proj = project();

        let code = run_sync_reserve_then_ready(
            emitter,
            &manager,
            "tok",
            "job_test1",
            std::time::Duration::from_millis(50),
            None,
            sync_with_reopen_for_attach(
                "job_test1",
                {
                    let makes = makes.clone();
                    let runner_base = runner_base.clone();
                    move || {
                        let id = makes.fetch_add(1, Ordering::SeqCst) + 1;
                        let runner_base = runner_base.clone();
                        async move {
                            let transport = HttpRunnerTransport::new(runner_base, "run_test1", "tok", None);
                            Ok((id, transport))
                        }
                    }
                },
                {
                    let syncing_status_emitted = &syncing_status_emitted;
                    let manager = &manager;
                    let root = &root;
                    let proj = &proj;
                    async move |(id, transport): &(usize, HttpRunnerTransport)| {
                        if *id == 1 {
                            return Err(anyhow::Error::new(SessionRejectedError {
                                code: DataErrorCode::CapabilityExpired,
                                retryable: false,
                                message: "workspace capability 已过期".into(),
                            }));
                        }
                        sync_and_reserve(
                            emitter,
                            transport,
                            root,
                            proj,
                            0.4,
                            manager,
                            "tok",
                            "job_test1",
                            "js_test1",
                            syncing_status_emitted,
                        )
                        .await
                    }
                },
                {
                    let closed_ids = closed_ids.clone();
                    move |(id, _transport): (usize, HttpRunnerTransport)| {
                        let closed_ids = closed_ids.clone();
                        async move {
                            closed_ids.lock().unwrap().push(id);
                        }
                    }
                },
                MAX_SYNC_REOPENS,
            ),
        )
        .await
        .expect("CapabilityExpired 重开后应成功完成 sync+reserve+ready");

        assert_eq!(code, ExitCode::Success);
        assert_eq!(makes.load(Ordering::SeqCst), 2, "遇到一次 CapabilityExpired 必须重建第 2 个 transport");
        assert_eq!(
            *closed_ids.lock().unwrap(),
            vec![1, 2],
            "旧 transport(1) 与最终 transport(2) 均必须被优雅关闭"
        );
        assert_eq!(ready_calls.load(Ordering::SeqCst), 1, "POST /ready 应在重开收敛后恰好发出 1 次");

        // 紧接着进入日志流与终态收尾，验证完整接续链路。
        let cancel = tokio_util::sync::CancellationToken::new();
        let outcome = wait_and_stream_logs(
            emitter,
            &NetworkMode::HttpOnly,
            false,
            &manager,
            "tok",
            &runner_base,
            "run_test1",
            "job_test1",
            "js_test1",
            false,
            &cancel,
        )
        .await
        .expect("日志流不应失败");
        let final_code = match outcome {
            WaitAndStreamOutcome::Terminal(terminal) => {
                finish_terminal(emitter, &manager, "tok", "job_test1", &terminal, true)
                    .await
                    .expect("终态收尾不应失败")
            }
            WaitAndStreamOutcome::UserStoppedWatching => panic!("不应误判用户停止观察"),
        };
        assert_eq!(final_code, ExitCode::Success);

        let events = crate::cli::output::test_events::take();
        assert!(events.iter().any(|e| matches!(e, IdeEvent::SyncCompleted(_))));
        assert!(events.iter().any(|e| matches!(e, IdeEvent::Log(l) if l.line == "REOPENED BUILD LOG")));
        assert!(events.iter().any(|e| matches!(e, IdeEvent::Completed(c) if matches!(c.job_status, TerminalJobStatus::Succeeded))));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 不变量守卫：首次或重开后 `select_workspace_transport` 失败时，必须保持发出结构化
    /// `CAPABILITY_ISSUANCE_FAILED` 事件并返回 `ExitCode::Infra`（不可退化为无事件错误），
    /// 且重开失败时旧 transport 仍被安全关闭。
    #[tokio::test]
    async fn attach_sync_issuance_failure_on_initial_and_reopen_emits_capability_issuance_failed() {
        use crate::network::session::SessionRejectedError;
        use forge_proto::data_plane::DataErrorCode;

        let manager = ManagerClient::new(
            spawn(Router::new().route(
                "/v1/builds/{id}/lease",
                axum::routing::put(|_body: axum::body::Bytes| async {
                    Json(serde_json::json!({"leaseUntil": 9_999}))
                }),
            ))
            .await,
        );
        let emitter = Emitter::machine(OutputFormat::Ndjson);

        // 场景 1：首次签发失败。
        crate::cli::output::test_events::enable();
        let code = run_sync_reserve_then_ready(
            emitter,
            &manager,
            "tok",
            "job_issuance_init",
            std::time::Duration::from_secs(30),
            None,
            sync_with_reopen_for_attach(
                "job_issuance_init",
                || async { Err::<usize, anyhow::Error>(anyhow::anyhow!("首次签发失败")) },
                async |_: &usize| unreachable!(),
                |_: usize| async {},
                MAX_SYNC_REOPENS,
            ),
        )
        .await
        .expect("首次签发失败应走结构化 CAPABILITY_ISSUANCE_FAILED 出口而非 Err");
        assert_eq!(code, ExitCode::Infra);
        let events = crate::cli::output::test_events::take();
        assert!(
            matches!(
                events.last(),
                Some(IdeEvent::Error(e))
                    if e.stage == "attach" && e.code == "CAPABILITY_ISSUANCE_FAILED" && e.retryable
            ),
            "首次签发失败必须发出 CAPABILITY_ISSUANCE_FAILED 事件: {events:?}"
        );

        // 场景 2：CapabilityExpired 重开时二次签发失败 → 仍发 CAPABILITY_ISSUANCE_FAILED 且关闭旧 transport。
        crate::cli::output::test_events::enable();
        let makes = Arc::new(AtomicUsize::new(0));
        let closed = Arc::new(std::sync::Mutex::new(Vec::<usize>::new()));
        let code = run_sync_reserve_then_ready(
            emitter,
            &manager,
            "tok",
            "job_issuance_reopen",
            std::time::Duration::from_secs(30),
            None,
            sync_with_reopen_for_attach(
                "job_issuance_reopen",
                {
                    let makes = makes.clone();
                    move || {
                        let n = makes.fetch_add(1, Ordering::SeqCst);
                        async move {
                            if n == 0 {
                                Ok(1usize)
                            } else {
                                Err(anyhow::anyhow!("重开签发失败"))
                            }
                        }
                    }
                },
                async |_: &usize| {
                    Err(anyhow::Error::new(SessionRejectedError {
                        code: DataErrorCode::CapabilityExpired,
                        retryable: false,
                        message: "expired".into(),
                    }))
                },
                {
                    let closed = closed.clone();
                    move |id: usize| {
                        let closed = closed.clone();
                        async move { closed.lock().unwrap().push(id); }
                    }
                },
                MAX_SYNC_REOPENS,
            ),
        )
        .await
        .expect("重开签发失败应走结构化 CAPABILITY_ISSUANCE_FAILED 出口而非 Err");
        assert_eq!(code, ExitCode::Infra);
        assert_eq!(*closed.lock().unwrap(), vec![1], "重开签发失败时必须关闭旧 transport(1)");
        let events = crate::cli::output::test_events::take();
        assert!(
            matches!(
                events.last(),
                Some(IdeEvent::Error(e))
                    if e.stage == "attach" && e.code == "CAPABILITY_ISSUANCE_FAILED" && e.retryable
            ),
            "重开签发失败必须发出 CAPABILITY_ISSUANCE_FAILED 事件: {events:?}"
        );
    }
}
