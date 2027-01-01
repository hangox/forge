//! forge-runner —— 构建机上的执行器。领活循环 + docker 执行 + 结果上报 + 入站 HTTP 面。
//!
//! docs/runner/00-概述.md 的完整设计里，本进程要起一个 axum @ 7979 服务同步/日志 SSE/
//! 产物下载。这批实现了同步组的核心四个端点（`workspace-init`/`manifest/version`/
//! `manifest`/`changeset`，见 `sync/` 与 `api/sync.rs`）；日志 SSE、产物下载、
//! `reserve`/`full`/`git-*`、`workspaces/report` 仍留给后续批次。

mod api;
mod cas;
mod config;
mod disk;
mod exec;
mod gitbase;
/// 日志文件的单一 owner（按大小轮转 + 接管 stdout/stderr）。是否启用由 `runner.toml` 的
/// `[logs].file` 决定，见 `config::LogsConfig` 与该模块文件头。
mod logging;
mod mgr;
mod native;
mod network;
mod ownership;
mod proxy;
mod reclaim;
mod services;
mod state;
mod sync;
/// T2 只交付**采集器本体**（采集、窗口聚合、四态判定）；真正的调用点——计划拉取与上报——
/// 在 T4/T3 落地时才接上。在那之前本模块没有调用者，`dead_code` 是**预期状态而非遗漏**。
/// ⚠️ 移除条件：T4 的 `telemetry_loop` 接进本文件的 spawn 列表后，这行必须删掉——
/// 仓库把"过期未删的 allow"本身当缺陷（native/facts.rs 那条曾让 CI 红）。
///
/// 🔴 **摘除时的验收形态**（team-lead 2026-09-10，可执行）：
/// ```
/// ① 摘之前先 grep 出被本 allow 遮住的符号清单（别摘完再回头找）
/// ② 摘之后逐个确认：它在【`mod tests` 起始行之前】有调用点吗？
///    ⇒ 只有测试调用【不算接线】：那让警告消失而生产代码里仍没有调用方，
///      于是 allow 白摘——本想证明"接线完整"，结果证明"有人让警告闭嘴了"。
///    （工具同 §66：用 `mod tests` 起始行切开、只数它之前的部分。
///       §66 防"定义还在、接线被删"，这条防"定义还在、接线从来没有过"——同一工具两个方向。）
/// ③ 确实还不该有调用方的符号（属 T5）⇒ **继续保留 allow 并注明"等 T5 接线"**，
///    不要为了让 clippy 变绿而删掉它。**allow 是一个诚实的标记：它说"我知道这东西还没接线"**，
///    摘掉它等于宣称"接好了"。
/// ④ 摘掉那一刻这些代码【第一次真正参与编译检查】⇒ 里面若有随手写的 `.unwrap()`
///    或类型凑合，那时才暴露。**别把"编译通过"读成"它们本来就对"。**
/// ```
mod telemetry;
mod tunnel;

use std::num::NonZeroU64;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow};
use forge_proto::generated::register_runner_request::{
    RegisterRunnerRequest, RegisterRunnerRequestHostname, RegisterRunnerRequestName, RegisterRunnerRequestWorkspaceRoot,
};
use forge_proto::generated::runner_shutting_down_request::RunnerShuttingDownRequestReason;
use api::{AppState, ProjectAuth};
use config::{IrohMode, RunnerConfig};
use exec::container::SlotFacts;
use exec::executor::{Executor, ExecutorKind};
use exec::logs::LogBroadcastRegistry;
use exec::{ActiveJobHandle, ActiveJobs, new_active_jobs, run_job};
use mgr::{ActivePhase, ManagerClient, RegisterOutcome};
use services::{ServiceContext, ServiceLimits, Services};
use state::RunnerState;
use telemetry::collector::{PlanInstance, TelemetryDriver};

/// Iroh 后台启动任务（`tokio::spawn` 出去、main() 不再 inline 等它）的最终结果——
/// 见 main() 里 Iroh 数据面接线那段注释的完整背景（2026-09-28，reviewer minor #1）。
enum IrohBackgroundOutcome {
    /// 成功起来了——main() 关停时要负责 `router.shutdown()`。
    Started(iroh::protocol::Router),
    /// 没能起来，但不是需要让整个进程非零退出的情形：prefer 模式下的永久性失败（已经在
    /// 后台任务里打过 ERROR + `fallback=to-http` 日志）、或进程正在关停时重试被打断。
    NotStarted,
    /// required 模式下的永久性失败（manager 4xx 明确拒绝，或本地结构性错误如 bind 失败）——
    /// main() 据此在最终返回时带着这个错误退出（非零）。
    RequiredFatal(anyhow::Error),
}

/// `start_iroh_runtime` 在后台任务里失败时的分类逻辑——抽成纯函数（不依赖真的起一次 Iroh
/// Endpoint/mock manager）单独测，覆盖 main() 里 Iroh 接线那段注释讲的三条规则：
/// 1. 进程已经在关停（`shutdown` 已 cancel）：不管 `mode`，都归 `NotStarted`——这是正常关停
///    打断重试，不是"永久失败"，不能被误判成需要让进程非零退出。
/// 2. 还没在关停 + `Required`：归 `RequiredFatal`，并主动 `shutdown.cancel()` 唤醒 main()
///    的关停等待——required 模式不能等到下一次 SIGTERM 才发现这台 runner 已经废了。
/// 3. 还没在关停 + `Prefer`（或未来新增的非 Required 模式）：归 `NotStarted`，不触发 shutdown
///    ——对外可观测的结果等价于旧版本"降级 HTTP-only"，只是不再堵住 main() 的其余启动步骤。
fn classify_iroh_background_failure(err: anyhow::Error, shutdown: &tokio_util::sync::CancellationToken, mode: IrohMode) -> IrohBackgroundOutcome {
    if shutdown.is_cancelled() {
        return IrohBackgroundOutcome::NotStarted;
    }
    if mode == IrohMode::Required {
        tracing::error!(error = %err, "Iroh required 模式在后台重试期间遇到永久性失败，进程将退出");
        shutdown.cancel();
        IrohBackgroundOutcome::RequiredFatal(err)
    } else {
        // 门禁 6（HTTP fallback 可观测）：结构化字段，可 grep 统计「Iroh 启动失败降 HTTP」次数。
        tracing::error!(error = %err, fallback = "to-http", "Iroh 启动失败，prefer 模式降级为 HTTP-only");
        IrohBackgroundOutcome::NotStarted
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    // native start-gated supervisor 使用同一 runner 二进制作为最小控制进程；必须在读取
    // runner.toml、绑定端口、注册或启动任何后台任务之前处理，避免它误进正常控制平面。
    //
    // 【为什么它排在 tracing 初始化之前】2026-09-30 起，下面的「日志接管」会把本进程的
    // fd1/fd2 换掉——supervisor 是同一个二进制被 exec 起来的最小控制进程，它绝不能继承
    // "把 stdout 接到 runner 的日志文件"这个副作用（否则它的输出会混进 runner 日志，
    // 而它自己既不该写那个文件、也没有理由被它约束）。所以这里保持"最先判断、最先返回"。
    if exec::macos_native::run_supervisor_if_requested()? {
        return Ok(());
    }

    let config_path = config::parse_config_path();
    let config = RunnerConfig::load(&config_path)?;

    // ── 日志所有权（2026-09-30）────────────────────────────────────────────────
    // 顺序是有意的，两件事都要在这里做完、且都在 tracing 装配之前：
    //   1. **接管**（`dup2` 把 `[logs].file` 换到 fd1/fd2）——这样"接管之后、tracing 起来
    //      之前"的输出也不会跑偏；
    //   2. **装配 tracing**——它默认就写 stdout（= 已接管的 fd1），所以 tracing / `println!`
    //      / panic / `main()` 返回 `Err` 的 Debug 输出**全都汇进同一个受管文件**，
    //      不需要分别改它们的 writer。
    // 没配 `[logs].file` 时 `take_over_own_log` 直接返回 `None`，什么都不做：Docker runner
    // 走的就是这条（它的 owner 是 dockerd 的 `--log-opt`，`docker logs` 是读者）。
    // 配置解析失败（上面那行 `?`）仍然走原始 stderr——那是启动者的重定向文件，看得见。
    let log_handle = logging::take_over_own_log(&config.logs)?;

    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(logging::IgnoreIoErrorMakeWriter::stdout())
        .log_internal_errors(false)
        .init();

    // 接管生效时说一声（这行本身也就落在受管文件里，正好证明接管成功了）。
    if let Some(handle) = log_handle.as_ref() {
        tracing::info!(
            path = %handle.path().display(),
            max_bytes = config.logs.effective_max_bytes(),
            backups = config.logs.backups,
            "runner 自持日志已启用：stdout/stderr 已接管到该文件，按大小轮转"
        );
        // 归档事实必须在这里说——`logging::take_over_own_log` 跑在 tracing 装配之前，
        // 它内部 `tracing::warn!` 没有任何订阅者、会被直接丢掉（见 `logging::OpenNotes`）。
        if let Some((archived, bytes)) = handle.notes().archived.as_ref() {
            tracing::warn!(
                archived = %archived.display(),
                bytes,
                "现有日志已超过单文件上限，本次已把它归档并重新开始写；\
                 归档文件不参与轮转回收，不会被自动删除（需要清理时由人工决定）"
            );
        }
        if let Some(reason) = handle.notes().archive_chmod_error.as_ref() {
            tracing::warn!(
                reason,
                "归档文件的权限没能收紧成 0600（它可能含敏感字段）。\
                 归档本身已完成、不影响本次启动；请人工确认该文件属主与权限"
            );
        }
    }
    // 句柄要活到进程退出（它一 drop 就 cancel 轮转守卫）。`_log_handle` 这个名字是刻意的：
    // 不是"没用到的变量"，是"必须被持有到最后的资源"。
    let _log_handle = log_handle;

    // T0.1（docs/design/32 §5.2）：视角未验证 ⇒ 该信号报 unsupported。启动时把结论打出来，
    // 免得「这台机器为什么没有 CPU 数据」要靠翻配置才发现——未验证必须**看得见**。
    for (signal, scope) in [
        ("cpu.busy_ratio", config.telemetry.cpu_scope.as_deref()),
        ("memory", config.telemetry.memory_scope.as_deref()),
    ] {
        match telemetry::verified_scope(scope) {
            Ok(scope) => tracing::info!(signal, scope, "[telemetry] 视角已由 T0.1 实测确认，该信号正常上报"),
            Err(reason) => tracing::warn!(
                signal,
                reason,
                "[telemetry] 视角未验证 ⇒ 该信号将报 unsupported；跑 T0.1 探针后填 [telemetry] 对应 scope"
            ),
        }
    }
    // native 模式的 wrapper catalog 必须先于 executor 构造加载：executor 的白名单、facts 的
    // digest/revision 都来自它。Docker/Host 模式保持 None，完全不触碰 native 路径——
    // docs/design/26 阶段 1：Host 跟 Docker 一样走 v1 协议，没有 catalog/wrapper 这套概念
    // （那是要被删掉的 native v2 机制，见 executor.rs 文件头）。
    let native_catalog: Option<Arc<native::catalog::NativeCatalog>> = match config.runner.executor_kind {
        ExecutorKind::MacOSNative => {
            let catalog_dir = config
                .native
                .catalog_dir
                .as_deref()
                .ok_or_else(|| anyhow!("executor_kind=macos-native 时必须配置 [native].catalog_dir（wrapper 脚本目录）"))?;
            Some(Arc::new(native::catalog::NativeCatalog::load(catalog_dir)?))
        }
        ExecutorKind::Docker | ExecutorKind::Host => None,
    };
    let executor: Arc<dyn Executor> = match config.runner.executor_kind {
        ExecutorKind::Docker => Arc::new(exec::docker::DockerExecutor(config.docker.clone())),
        ExecutorKind::Host => Arc::new(exec::host::HostExecutor),
        ExecutorKind::MacOSNative => Arc::new(exec::macos_native::MacOSNativeExecutor::new(
            native_catalog
                .as_ref()
                .expect("MacOSNative 必须在 executor 构造前加载 catalog")
                .allowed_wrapper_paths(),
        )),
    };

    // §㊽ 落地：native payload 真正 spawn 是 P1 前的最小 canary 形态（无 durable execution/slot
    // ledger、无 broker capability、无 forge-build UID）。不显式打开 `[native].canary_execution`
    // 就拒绝注册/领活——让"这是阉割版、仅限 hard-drain 单机受监督实验"这件事在启动时就响，
    // 而不是藏在代码注释里等以后有人误当成生产能力。
    if executor.kind() == ExecutorKind::MacOSNative && !config.native.canary_execution {
        return Err(anyhow!(
            "macos-native executor 尚未具备生产级隔离（durable execution/slot ledger、broker capability、\
             forge-build UID 均未接入），当前只是 hard-drain 单机受监督 canary 形态；\
             必须显式配置 [native].canary_execution = true 才能注册/领活。\
             此开关不是生产授权，打开它 = 明确接受'runner 在发送 start-gate 后崩溃时，payload 可能\
             继续运行且启动恢复不知道清谁'的残余风险。"
        ));
    }
    std::fs::create_dir_all(&config.runner.workspace_root)
        .with_context(|| format!("创建 workspace_root 失败: {}", config.runner.workspace_root.display()))?;

    // 【2026-08-28 生产事故修复：绑定入站 HTTP 端口必须发生在一切副作用之前】旧形态把
    // bind 放在 spawn 出去的 api::serve 里，绑定失败 ⇒ 错误存在 task 里没人 await ⇒
    // 进程**静默活着**（照常注册、照常心跳、照常抢隧道，manager 侧被它顶得重连 7106 次、
    // 持续 7 小时；直到被 kill 走关停路径才补打 ERROR，退出码还是 0）。绑定提到 main 最
    // 早期——早于 docker 自检、注册、心跳、隧道，任何后台任务都还没起：
    // - 端口被占用（第二个实例、配置撞车）⇒ 这里 `?` 直接带整个进程非零退出，
    //   `ps` 里根本不会留下这个进程；
    // - 附带收益：端口在注册前就被占住，第二个实例死得更早、不留任何 manager 侧痕迹。
    let api_listener = api::bind_listener(&config.runner.bind).await?;

    // 【2026-08-27 真机事故复盘加的启动自检】早于任何注册/心跳——一台连不上 Docker daemon 的
    // 机器，之前会照常注册成功、心跳正常、管理页显示在线，manager 因此照常把 job 派过来，
    // 每个 job 都在容器创建前就失败。"一个永远失败的 runner，对整个系统来说是健康的"（今天
    // 真实事故的原话总结）。
    //
    // 【决策：卡住重试，不是"报不健康但继续注册"】`/healthz` 的 `status` 字段现在 manager
    // 根本不轮询（`api/healthz.rs` 文件头的注释已经写死这件事：`markRunnerUnschedulable`
    // 未实现，`pickRunner` 不查这个阈值）——如果选"上报不健康"，在当前 manager 实现下等价于
    // 什么都没做，job 照样会被派过来，正是要避免的"看起来解决了、其实没有"。真正能从根上
    // 阻止 manager 把这台机器当调度对象的，是"这台机器压根没有心跳/没有注册成功过"——一个从
    // 没在 manager 那边出现过的 runner_id，天然不会被 pickRunner 选中；一台已注册但心跳断了
    // 的机器，manager 侧的心跳超时/对账逻辑会处理（这条不是我这次要动的范围，但它是现成的、
    // 已经在生产上验证过的"runner 不健康就别派活"机制，"卡住不心跳"能借到这条免费的保护，
    // "报告 healthz 不健康"借不到——因为没人读）。
    //
    // 不是硬退出：直接退出进程需要外部有进程监督（systemd/supervisor）才能自动重启，
    // 而目前的部署方式是手工 `setsid runuser ... &`（`docs/verification/03` 记录过），没有
    // 这层监督，退出等于"安静地消失"——跟今天要修的那种"沉默"是同一个问题，只是把沉默的
    // 位置从"接活失败"挪到了"进程根本没跑起来"。改成退避重试更稳：docker daemon 短暂不可达
    // （比如宿主机刚开机、docker.service 还没起来）能在几秒内自愈，不需要人工介入；
    // docker 长期不可达（今天这种用户组权限问题）会在 runner.log 里留下清晰、持续刷新的
    // 错误行，跟今天"零错误行、只能 SSH 上机器排查"的情况完全不同。
    {
        let mut backoff = mgr::client::Backoff::new();
        while let Err(err) = executor.preflight().await {
            if executor.retry_preflight_failure() {
                tracing::error!(
                    executor = executor.kind().as_str(),
                    error = %err,
                    "启动自检失败：执行器当前不可用，因此不会向 manager 注册/心跳。Docker 常见原因是\
                     runner 进程不在 docker 组、docker.service 没启动，或 DOCKER_HOST/socket 路径错误；\
                     此类暂态会持续退避重试。"
                );
                backoff.wait_and_grow().await;
            } else {
                return Err(err).with_context(|| format!("{} executor 启动自检失败，拒绝注册/领活", executor.kind().as_str()));
            }
        }
    }
    // native v2 的 broker capability、durable ledger、forge-build UID 仍属 P1 完整交付；当前
    // 形态是"最小可支撑真实验收"的边界（facts fence + catalog 白名单 + start-gated supervisor），
    // 详见 native/mod.rs 与 exec/macos_native.rs 文件头。Docker 主路径不受影响。

    // ─────────────────────────────────────────────
    // #14 / 32 号 §七：按**执行器 + 启动自检结果**声明 `job.execution-plan.v1`
    // ─────────────────────────────────────────────
    //
    // 位置在 preflight 之后、`ManagerClient` 构造之前——能力是构造 header 时一次性写进去的，
    // 而 header 会随注册/心跳/领活每一跳带给 manager。晚于构造就等于这一轮不宣称。
    //
    // 🔴 **两个条件缺一不可**，且**第二个失败不是致命错误**：
    //   ① 执行器是 Docker —— 计划路径的执行原语是 Engine API 的 create/exec/stop，
    //      host/native 上没有实现（`run_one` 会对非 Docker 执行器上的计划 job 响亮拒绝）；
    //   ② D2 自检通过 —— 真起一个以 forge-pause 为 PID1 的容器。失败最常见的原因是
    //      pause 二进制没跟 runner 放在一起、或 DooD 下宿主路径 daemon 看不见。
    //      此时**照常注册**（单发路径一行都不依赖 pause），只是不宣称这个能力。
    //      32 号 §七 原话："自检失败就不宣称 job.execution-plan.v1（不是不上线——单发路径
    //      照常可用），并在日志里写明原因。这把 §4.2 那条'做错了不报错'变成启动时就响。"
    let execution_plan_capability: &'static [&'static str] = if config.runner.executor_kind == ExecutorKind::Docker {
        match exec::pause_program::prepare_for_execution_plan(&config.runner.workspace_root).await {
            Ok(program) => {
                tracing::info!(
                    pause = %program.host_path.display(),
                    "D2 启动自检通过：本 runner 宣称 job.execution-plan.v1（多步 task 走计划容器）"
                );
                &["job.execution-plan.v1"]
            }
            Err(reason) => {
                tracing::warn!(
                    error = %reason,
                    "D2 启动自检未通过：**不宣称** job.execution-plan.v1——多步 task（带 executionPlan）                     的 job 不会被派到这台机器上；单发（只带 command）的构建完全不受影响，照常可用。                     修好之后重启 runner 即可重新宣称。"
                );
                &[]
            }
        }
    } else {
        tracing::info!(
            executor = config.runner.executor_kind.as_str(),
            "非 docker 执行器：不宣称 job.execution-plan.v1（计划路径只用 Engine API 实现过）"
        );
        &[]
    };

    // 没有额外能力时走普通的 `new()`：两条分支在生产上都会真的走到（Docker+自检通过 / 其余），
    // 不是为了让 `new` 看起来有人用而写死的。
    let mgr = if execution_plan_capability.is_empty() {
        ManagerClient::new(&config.manager.url)
    } else {
        ManagerClient::new_with_capabilities(&config.manager.url, execution_plan_capability)
    };
    let state_path = config.state_file_path();

    // ─────────────────────────────────────────────
    // 身份 + epoch（docs/runner/03「重启恢复：epoch 与三步顺序」）
    // ─────────────────────────────────────────────
    //
    // 完整顺序是「① 补 pending result → ② 清孤儿容器 → ③ 发新 epoch 心跳」，且必须在第一次
    // 心跳之前全部完成。T10 最初按 team-lead 的范围只做了「epoch 生成 + 持久化」，①②两步
    // 排除在外；reviewer 的失败路径审计发现①（pending result 续传）不做的话，"必达"语义
    // 只做对了一半（见 exec/pending_result.rs 文件头），已提前补上——调用点在下面，
    // 就在心跳循环起来之前。②（孤儿容器扫描）仍然留到下一批，不影响①③的顺序正确性。
    let state = match RunnerState::load(&state_path)? {
        Some(mut s) => {
            s.bump_epoch(&state_path)?;
            tracing::info!(runner_id = %s.runner_id, epoch = s.epoch, "从 runner-state.json 恢复身份，epoch 已递增");
            s
        }
        None => {
            tracing::info!("未找到 runner-state.json，首次启动，向 manager 注册");
            // docs/runner/02-API设计.md:384「失败退避重试，注册成功前不起 axum」——旧版本这里
            // 是一次性 `?`，失败直接进程退出，跟文档承诺不符（reviewer 的失败路径审计发现）。
            // 改成跟心跳/领活一致的内部 backoff 循环，注册成功前不往下走一步。
            let (runner_id, runner_token) = match executor.kind() {
                // docs/design/26 阶段 1：Host 跟 Docker 一样走 /v1/runners/register——manager
                // 侧完全看不出、也不需要看出这台机器是容器执行还是宿主机执行（准则 3）。
                ExecutorKind::Docker | ExecutorKind::Host => {
                    let resp = register_with_backoff(&mgr, &config.manager.bootstrap_key, build_register_request(&config)?).await;
                    ((*resp.runner_id).clone(), (*resp.runner_token).clone())
                }
                ExecutorKind::MacOSNative => {
                    let resp = register_native_with_backoff(&mgr, &config.manager.bootstrap_key, build_native_register_request(&config)?).await;
                    ((*resp.runner_id).clone(), (*resp.runner_token).clone())
                }
            };
            let s = RunnerState {
                runner_id,
                runner_token,
                epoch: 1, // 首次启动同样按"新 epoch"处理，见 state.rs 的注释
                endpoint_id: None, // D 档 T12：首次注册还没绑定 Iroh Endpoint
            };
            // 网络那半（manager 已经插入记录、name 唯一索引已占用）已经成功——本地落盘失败
            // 不该让我们放弃这个结果直接退出，那样后果更差：compose 拉起新进程后本地仍无
            // runner-state.json，会重新走首次注册，但 name 已被占用，manager 返回 409
            // NAME_TAKEN，永久死锁，只能人工去 manager 数据库删记录（reviewer 标 PLAUSIBLE，
            // 论证是 state 目录跟构建产物/日志共用一块盘，磁盘写满不是假设场景）。
            persist_state_with_retry(&s, &state_path).await;
            tracing::info!(runner_id = %s.runner_id, "registered as {}", s.runner_id);
            s
        }
    };

    let runner_id = state.runner_id.clone();
    let runner_token = Arc::new(state.runner_token.clone());
    let epoch = state.epoch;
    persist_state_with_retry(&state, &state_path).await; // 上面已经存过，这里是防御性兜底

    let log_dir = config.runner.workspace_root.join("logs");
    // 启动恢复①，必须在下面第一次心跳发出之前完成——见 exec/pending_result.rs 文件头。
    exec::pending_result::resume_all(&mgr, &runner_token, &log_dir).await;

    // 启动恢复②：清理上次留下的构建容器（32 号 §五）。与①同一个位置、同一条理由——**必须在
    // 第一次心跳之前**（27 §6.1："不能先以可调度状态上线再补报告"）。① 处理"有没有遗留结果
    // 没上报"，② 处理"有没有遗留容器还在跑但没人管"，两者相互独立。
    //
    // 🔴 **原来的 TODO 写的是 `--filter name=forge-build-`，这里刻意没照它做。** 名字前缀
    // 不能证明容器属于谁：同一个宿主机上可能有另一个 runner 的容器（前缀一模一样），
    // **误杀别人的在跑构建比漏清一个更糟**。改成只按 `forge.runner=<本 runner 的 runnerId>`
    // 标签过滤——标签是这个 runner 自己写上去的，是归属的确证。见 exec/recovery.rs 文件头。
    //
    // 清理未确认（daemon 不可达 / rm 后仍能查到）时**不继续往下走**：退避重试，期间不心跳，
    // manager 侧看不到这台机器。27 §6.2 要防的正是"在线但永远接不成活"——宁可暂时不上线
    // （明确可查、条件一好就自愈），也不要上线后每个 job 都失败。manager 目前还没有 recovery
    // 协议可上报（27 §六 整个未实现，2026-09-12 全仓 grep 零命中），所以"本地拦住"是当前
    // 唯一诚实的做法；协议落地后这里要改成"带上 recoveryReport 再注册"。
    //
    // ⚠️ 与①同样的诚实边界：首次启动时注册已经发生过（`state` 那个 match 里），所以这个循环
    // 挡的是"注册之后、首次心跳之前"。manager 按心跳新鲜度选机器，因此这段时间它对调度不可见；
    // 但严格讲它不是"注册之前"——真正意义上的"注册前恢复"要等 manager 支持 recoveryReport
    // 之后才有意义（那时上报与建行才是同一件事）。
    if config.runner.executor_kind == ExecutorKind::Docker {
        let api = exec::docker_api::DockerApi::default();
        let mut backoff = mgr::client::Backoff::new();
        loop {
            match exec::recovery::recover_on_startup(&api, &runner_id, &log_dir).await {
                Ok(report) => {
                    if report.cleaned.is_empty() && report.archived_records == 0 {
                        tracing::info!("启动恢复②：本 runner 名下没有残留构建容器，也没有未归档的在飞记录");
                    } else {
                        // 逐条打：只报一个总数等于把审计又变回"什么都不响"。
                        for container in &report.cleaned {
                            tracing::warn!(
                                container = %container.name,
                                job_id = container.job_id.as_deref().unwrap_or("<标签缺失>"),
                                state = %container.state,
                                "启动恢复②：清理了一个上次留下的构建容器（只清容器，不重放任何业务步骤——27 §5.4）"
                            );
                        }
                        tracing::warn!(
                            cleaned = report.cleaned.len(),
                            archived_records = report.archived_records,
                            containers_without_records = report.containers_without_records,
                            "启动恢复②完成（明细见上面每条）"
                        );
                    }
                    break;
                }
                Err(reason) => {
                    tracing::error!(
                        error = %reason,
                        "启动恢复②未通过：不心跳、不领活，退避后重试——这台机器现在对 manager 不可见（这是有意的：清理未确认时上线，会变成'在线但永远接不成活'）"
                    );
                    backoff.wait_and_grow().await;
                }
            }
        }
    }

    let active_jobs: ActiveJobs = new_active_jobs();
    let mgr = Arc::new(mgr);

    // D 档 T12/T14：Iroh Endpoint identity 的加载。T14 起把 identity 保留给后续 endpoint
    // start 用（不再只是「load + 核对」）。
    let iroh_identity = if config.iroh.mode.enabled() {
        let key_path = config.iroh.resolved_secret_key_path(&config.runner.workspace_root);
        match network::identity::RunnerEndpointIdentity::load_or_create(&key_path) {
            Ok(identity) => {
                // state.endpoint_id 与 key.public 的核对（13-04 §5.2）：None=首次接入（绑定后写）；
                // 不一致=启动拒绝 Iroh——绝不能自动拿新 key 覆盖 Manager 已绑定 Endpoint。
                if let Some(recorded) = &state.endpoint_id
                    && recorded != &identity.endpoint_id
                {
                    tracing::error!(recorded, actual = %identity.endpoint_id, "state.endpoint_id 与本地 key 不一致（key 可能被换过）");
                }
                Some(identity)
            }
            Err(err) => {
                tracing::error!(error = %err, "加载 Iroh Endpoint identity 失败");
                None
            }
        }
    } else {
        None
    };

    // T23：SessionRegistry 提前构造（exec 构建代理要 wait_for_job，需跟 Iroh handler 共享同一
    // 个 registry 实例）。None = Iroh 未启用（Disabled 或 prefer 启动失败），构建代理不起。
    let iroh_sessions = iroh_identity
        .as_ref()
        .map(|_| Arc::new(network::session::SessionRegistry::new()));

    // 【心跳对账 + 入站 HTTP 面共用同一个 store】必须是同一个实例，不是两份各自 new()——
    // `reserve` 端点（入站面）创建的预留要能被心跳对账（出站面）看见并续期/清除，反之
    // `WorkspaceStore` 内部的 `sync_lock` 也要是同一把，否则两边各锁各的，起不到互斥作用
    // （`sync/mod.rs::WorkspaceStore::reconcile_reservations` 的文档注释详细写了为什么两者
    // 必须共享同一把锁）。在 spawn `heartbeat_loop` 之前构造好，两边各拿一份 `Arc::clone`。
    let workspace_store = Arc::new(
        sync::WorkspaceStore::new(config.runner.workspace_root.clone())
            .with_owner(ownership::WorkspaceOwner::from_config(config.runner.workspace_uid, config.runner.workspace_gid)),
    );
    // 【#95】启动时扫描磁盘，把 `ws/{device_id}/{project}` 下已存在的 workspace 恢复进内存
    // map——否则心跳对账（reconcile_reservations）只覆盖"进程启动以来被 get_or_create 触碰过"
    // 的 workspace，一个带有效 reservation、但重启后还没被任何请求碰过的 workspace 会被漏掉
    // （续期方向会重新打开 reservation 机制要防的洞）。必须在第一次心跳之前完成。
    workspace_store.scan_existing_workspaces().await;
    // bare 仓库按 project 共享的 store（`gitbase::GitRepoStore`）。回收执行侧（#77）要对 bare
    // 仓库跑 `worktree prune`，必须跟入站 HTTP 面的 `git-base` 用同一个实例（同一把
    // `GitRepo.lock`）——否则 reclaim 的 prune 会跟并发的 `worktree add` 各拿各的锁，重新
    // 打开"并发 worktree 操作错位"的竞态。所以这里也提前 `Arc::new` 一次，两边各拿 clone。
    let git_repos = Arc::new(gitbase::GitRepoStore::new(config.runner.workspace_root.clone()));

    // 日志 SSE（`GET /v1/jobs/:id/logs`，docs/runner/02）——同一个理由：入站 HTTP 面
    // （`api/logs.rs` 要订阅某个 job_id 的实时行）和 exec 循环（`JobLog` 要往里发）必须共享
    // 同一个实例。
    let log_broadcast = Arc::new(LogBroadcastRegistry::new());

    // 产物差量基线池与编解码 Spool（`zstd-patch` / `zstd` 通用产物压缩）：
    // exec 循环写基线，HTTP 与 Iroh 服务层读基线并共享并发信号量与短时 Spool。
    let artifact_base_store = Arc::new(exec::artifact_base_store::ArtifactBaseStore::new(
        exec::artifact_base_store::ArtifactBaseStoreConfig::from_runner_config(
            &config.runner.workspace_root,
            &config.artifacts,
        ),
    ));
    let artifact_codec = Arc::new(exec::artifact_codec::ArtifactCodec::new(
        Arc::clone(&artifact_base_store),
        exec::artifact_codec::ArtifactCodecConfig::from_runner_config(
            &config.runner.workspace_root,
            &config.artifacts,
        ),
    ));

    // 最近一次心跳是否成功——`GET /healthz` 的 `managerReachable` 字段读它，心跳循环是
    // 唯一的写者（见 heartbeat_loop）。初值 false 是诚实的："还没成功过一次"跟"刚失败"
    // 在 healthz 的语义上没有区别，都不该报 managerReachable=true。
    let manager_reachable = Arc::new(AtomicBool::new(false));

    tracing::info!(
        runner_id,
        epoch,
        max_concurrent = config.resources.max_concurrent,
        bind = config.runner.bind,
        executor = executor.kind().as_str(),
        "forge-runner 启动完成，开始心跳 + 领活 + 入站 HTTP 面"
    );

    // workspace 属主（2026-08-28 生产缺陷修复）：exec 循环、ServiceContext、WorkspaceStore
    // 三处共用同一份配置解析结果。native 与 docker 都要（services 建目录用），提前到分流前。
    let workspace_owner = ownership::WorkspaceOwner::from_config(config.runner.workspace_uid, config.runner.workspace_gid);

    // 领活/心跳循环按 executor 分流。docker 走 v1 heartbeat+tunnel+slot（生产 Android 主路径，
    // 一字不改）；native 走 v2 heartbeat+slot（facts fence + catalog 白名单 + start-gated
    // supervisor）。两条路径共享 active_jobs/workspace_store/log_broadcast/manager_reachable，
    // 只有 wire 循环不同，绝不让 native executor 去 v1 poll、也不让 docker executor 去 v2 poll。
    let mut loop_handles: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    if executor.kind() == ExecutorKind::MacOSNative {
        let catalog = native_catalog
            .as_ref()
            .expect("MacOSNative 启动时必须已加载 native catalog")
            .clone();
        // facts 只由真实命令采集一次；epoch 来自上面的 state（重启已 bump）。facts 漂移只会在
        // 重启/facts 重采时发生，manager 会 fence 旧 execution（§4.3），runner 侧只需如实上报。
        let facts = Arc::new(native::facts::collect(&catalog)?);
        let snapshot = Arc::new(native::facts::runner_snapshot(&facts, &catalog, epoch));
        native::loop_::validate_native_env(&catalog, &snapshot)?;
        let native_env = native::loop_::NativeLoopEnv {
            mgr: mgr.clone(),
            runner_token: runner_token.clone(),
            epoch,
            facts,
            snapshot,
            catalog,
            executor: executor.clone(),
            workspace_root: config.runner.workspace_root.clone(),
            workspace_store: workspace_store.clone(),
            log_dir: log_dir.clone(),
            log_broadcast: log_broadcast.clone(),
            active_jobs: active_jobs.clone(),
            manager_reachable: manager_reachable.clone(),
            max_log_bytes: config.limits.max_log_bytes,
        };
        let fence_ack = Arc::new(native::loop_::FenceAckQueue::default());
        loop_handles.push(tokio::spawn(native::loop_::native_heartbeat_loop(native_env.clone(), fence_ack)));
        loop_handles.push(tokio::spawn(native::loop_::native_slot_loop(native_env)));
    } else {
        loop_handles.push(tokio::spawn(heartbeat_loop(HeartbeatEnv {
            mgr: mgr.clone(),
            runner_token: runner_token.clone(),
            epoch,
            workspace_root: config.runner.workspace_root.clone(),
            active_jobs: active_jobs.clone(),
            manager_reachable: manager_reachable.clone(),
            workspace_store: workspace_store.clone(),
            git_repos: git_repos.clone(),
            tags: config.runner.tags.clone(),
        })));

        // runner↔manager 反向隧道（#54）——manager 想访问这台 runner 的 HTTP 端点（当前只有
        // 日志 SSE 这一个消费场景）不能假设自己能直连过来，见 `tunnel` 模块头文档。心跳循环
        // 同级 spawn，断线无限重连，不阻塞领活/构建。
        loop_handles.push(tokio::spawn(tunnel::tunnel_loop(config.manager.url.clone(), runner_id.clone(), (*runner_token).clone(), config.runner.bind.clone())));

        // 【clippy 7 参数上限】`slot_loop` 参数超了——跟 `exec::ExecEnv` 同一个理由，把
        // "每个槽位共享、跨槽位不变"的那些 `Arc`/`PathBuf` 打包成一个 `Clone` 结构体，
        // `slot` 本身（每个槽位不同）留在外面单独传。
        let slot_env = SlotEnv {
            mgr: mgr.clone(),
            runner_token: runner_token.clone(),
            runner_id: Arc::new(runner_id.clone()),
            workspace_root: config.runner.workspace_root.clone(),
            facts: Arc::new(SlotFacts::from_config(&config.resources)),
            active_jobs: active_jobs.clone(),
            workspace_store: workspace_store.clone(),
            log_broadcast: log_broadcast.clone(),
            sessions: iroh_sessions.clone(),
            max_log_bytes: config.limits.max_log_bytes,
            timeouts: config.limits.execution_timeouts(),
            proxy_advertise_addr: config.runner.proxy_advertise_addr.clone(),
            owner: workspace_owner,
            executor: executor.clone(),
            artifact_base_store: Arc::clone(&artifact_base_store),
            poll_gate: Arc::new(tokio::sync::Mutex::new(())),
        };

        for slot in 0..config.resources.max_concurrent.max(1) {
            loop_handles.push(tokio::spawn(slot_loop(slot, slot_env.clone())));
        }
    }

    // runner-telemetry-v1（docs/design/33 §五 T4②+T5）：拉计划 + 采集 + 落本地缓冲 + 上报。
    // 两条 executor 路径（native/docker）都要——负载感知调度不分执行器种类。跟 heartbeat
    // 同级 spawn、独立退避，采集/上报失败不影响心跳（T3 的约束延续到这里）。
    loop_handles.push(tokio::spawn(telemetry_loop(TelemetryLoopEnv {
        mgr: mgr.clone(),
        runner_token: runner_token.clone(),
        cpu_scope: config.telemetry.cpu_scope.clone(),
        memory_scope: config.telemetry.memory_scope.clone(),
        epoch,
    })));

    // transport-neutral services（T10）——业务语义唯一实现点，HTTP adapter（api/*.rs）和将来
    // 的 Iroh adapter 都通过它访问 workspace/git/日志/产物。字段全是上面已经构造好的 Arc，
    // 这里 clone 一份喂给 service，跟喂给 heartbeat_loop/slot_loop 的 clone 是同一批实例。
    let services = Arc::new(Services::new(Arc::new(ServiceContext {
        runner_id: runner_id.clone(),
        workspace_store: workspace_store.clone(),
        git_repos: git_repos.clone(),
        mgr: mgr.clone(),
        runner_token: runner_token.clone(),
        log_dir: log_dir.clone(),
        log_broadcast: log_broadcast.clone(),
        owner: workspace_owner,
        limits: ServiceLimits {
            max_sync_bytes: config.limits.max_sync_bytes,
            max_entries: config.limits.max_entries,
            max_expanded_bytes: config.limits.max_expanded_bytes,
        },
        artifact_codec: Arc::clone(&artifact_codec),
    })));

    // D 档 T14：Iroh 数据面接线（endpoint + router + handler + address report）。
    //
    // 【2026-09-28 reviewer minor #1：挪出 main() 关键路径】旧版本这里是 inline `.await`——
    // `start_iroh_runtime` 内部 ④b/④c 都是无限退避重试，manager 长期不可达时会拖住下面的
    // `api::serve_on`/Pods LRU（这两个都不依赖 Iroh 是否启动成功）。改成 `tokio::spawn` 一个
    // 后台任务：API 面、Pods LRU、heartbeat/领活/telemetry（都在这段之前已经各自独立 spawn）
    // 都不再等它，Iroh 在后台持续重试直到成功、被永久拒绝，或进程开始关停。
    //
    // 【required 模式语义——第一性原理重新想过，不是照抄旧行为】旧版本"required 失败 = 启动
    // 阶段直接返回 Err，进程还没做任何事就退出"；挪成后台任务后这条"先于一切退出"的时序
    // 保证结构上不可能再保留（API 面等已经在并发起来）。但"required 意味着没有 Iroh 这个
    // runner 就不该继续跑"这条语义本身不能被悄悄削弱——本仓库一贯反对"心跳正常、看起来
    // 健康，实际干不了活"的僵尸 runner（对照本文件顶部 docker executor 自检那段"一个永远
    // 失败的 runner 对整个系统来说是健康的"的既有裁定，同一条原则），而当前产品已经禁用
    // HTTP workspace 同步，Iroh 起不来 = 这台 runner 收不了任何真实构建。所以改法是：
    // required 模式下，一旦后台任务把这次失败**分类成永久性**（manager 4xx 明确拒绝、或
    // `endpoint::start` 这类本地结构性错误——都不是"再等等就会自愈"的瞬时失败），后台任务
    // 主动 cancel `iroh_shutdown`，让整个进程走正常优雅关闭流程，并在 main() 最终返回时
    // 带上这个错误（非零退出）。也就是：不再是"启动前挡住"，而是"运行期间一旦确定 Iroh
    // 永远起不来就主动退出"——退出这个结果没有变，只是触发时机从「之前」移到了「期间」，
    // 这是背景（分批起、不能互相 inline 阻塞）决定的必然代价，不是语义妥协。
    // 仍在退避重试中的瞬时失败（manager 暂时不可达）不会触发这条路径——`start_iroh_runtime`
    // 内部还在重试，这个 `.await` 压根没有 resolve，进程正常带着"Iroh 还没起来"的状态继续
    // 跑（心跳/HTTP 面照常，这跟旧版本"required 下 ④c 已经在无限重试、根本不会真的提前
    // 退出"是同一件事的自然延伸，不是新增的容忍度）。
    //
    // prefer 模式：后台任务遇到永久性失败时打 ERROR + `fallback = "to-http"` 后就此放弃
    // 重试（分类成永久的失败重试没有意义），跟旧版本"降级 HTTP-only"对外可观测的结果一致，
    // 只是这条 ERROR 日志出现的时间点跟 API 面启动彻底解耦了。
    //
    // 【SIGTERM 响应性】`network::start_iroh_runtime`（及其内部 ④b/④c 的退避循环）现在
    // 都会 select `iroh_shutdown`，收到关停信号立刻放弃重试并返回——不会让这个后台任务在
    // 进程关停时还卡在退避睡眠里，见 `network/mod.rs`/`network/manager_binding.rs` 里两处
    // `fetch_..._with_backoff`/`bind_..._with_backoff` 的文档注释与对应单测。
    let iroh_shutdown = tokio_util::sync::CancellationToken::new();
    let iroh_task: Option<tokio::task::JoinHandle<IrohBackgroundOutcome>> = iroh_identity.map(|identity| {
        // iroh_identity 是 Some 时，iroh_sessions 一定也是 Some（上面同步构造）。
        let sessions = iroh_sessions
            .clone()
            .expect("iroh_identity Some 时 iroh_sessions 必 Some");
        let shutdown = iroh_shutdown.clone();
        let mgr = mgr.clone();
        let runner_token = runner_token.clone();
        let runner_id = runner_id.clone();
        let services = services.clone();
        let manager_url = config.manager.url.clone();
        let iroh_cfg = config.iroh.clone();
        let iroh_mode = config.iroh.mode;
        tokio::spawn(async move {
            match network::start_iroh_runtime(&iroh_cfg, identity, mgr, runner_token, runner_id, services, sessions, shutdown.clone(), manager_url).await {
                Ok(router) => {
                    tracing::info!("Iroh 数据面已启动（Endpoint + Router + handler + 地址上报）");
                    IrohBackgroundOutcome::Started(router)
                }
                Err(err) => classify_iroh_background_failure(err, &shutdown, iroh_mode),
            }
        })
    });

    let app_state = Arc::new(AppState {
        runner_id: runner_id.clone(),
        epoch,
        max_concurrent: config.resources.max_concurrent,
        active_jobs: active_jobs.clone(),
        workspace_root: config.runner.workspace_root.clone(),
        manager_reachable: manager_reachable.clone(),
        project_auth: ProjectAuth::new(mgr.clone(), runner_token.clone()),
        services,
        sessions: iroh_sessions.clone(),
        debug_endpoints: config.runner.debug_endpoints,
    });
    // `wait_for_shutdown_signal_or_iroh_fatal()` 在这里再调一次，不是重新实现一套信号
    // 处理——tokio 的 unix signal 支持同一信号多个监听者，这个 future 只是 axum 优雅关闭
    // 要求的那个"该退出了"信号源，跟下面 main() 自己那次 await 各自独立收到通知（main.rs
    // 头部注释已经解释过 SIGTERM 为什么必须能被捕获，这里复用同一个函数，不是绕开它）。
    // 2026-09-28 reviewer blocker：这里必须是 `..._or_iroh_fatal` 版本而不是纯
    // `wait_for_shutdown_signal()`——否则 required 模式下 Iroh 永久性失败只会唤醒 main()
    // 自己那次 await，唤醒不了这里，`api_handle.await` 会永远卡住（完整背景见该函数文档
    // 注释）。
    // listener 是启动最早期就 bind 好的那个（见 main 开头的注释）——绑定失败根本走不到
    // 这里；spawn 出去的只剩"已绑定端口上的 serve 循环"，它的 Err 只可能是运行期异常，
    // 在下面的关停路径里被 await 到并打 ERROR。
    let iroh_shutdown_for_api = iroh_shutdown.clone();
    let api_handle = tokio::spawn(api::serve_on(api_listener, app_state, async move {
        let _ = wait_for_shutdown_signal_or_iroh_fatal(iroh_shutdown_for_api).await;
    }));

    // Pods 缓存不属于 workspace 回收范围；在 runner 已启动心跳、领活和 HTTP 面之后，
    // 后台回收超过保护期的旧条目。不能在注册前同步 remove_dir_all：缓存条目可能包含数 GB
    // 和上万文件，回收耗时期间 manager 会把 runner 看成迟迟未上线。PodsCacheStore 内部的
    // 全局锁仍会与构建期间的 publish/materialize 串行化，避免后台 LRU 删除正在使用的条目。
    let cache = sync::pods_cache::PodsCacheStore::new(&config.runner.workspace_root)
        .with_owner(workspace_owner);
    tokio::spawn(async move {
        if let Err(err) = tokio::task::spawn_blocking(move || {
            cache.evict_lru(4, std::time::Duration::from_secs(60 * 60));
        })
        .await
        {
            tracing::error!(error = %err, "Pods 缓存启动 LRU 回收任务 panic");
        }
    });

    // 全局单文件 CAS 无锁后台 GC（1h 孤儿 tmp、14d TTL、25 GiB 水位 LRU，见 docs/design/47 §5.3）。
    let _cas_gc_handle = cas::spawn_background_gc(
        config.runner.workspace_root.clone(),
        iroh_shutdown.clone(),
    );

    // 历史 per-job 日志与附属元数据（`{workspace_root}/logs/`）低频后台整组自动回收
    // （默认 30d TTL + 2 GiB 总容量 LRU + 4 条硬保护守卫，启动 60s 后首扫，每 1h 扫一次，绝不阻塞心跳/领活）。
    let _job_log_reclaim_handle = exec::log_reclaim::spawn_background_log_reclaim(
        log_dir.clone(),
        active_jobs.clone(),
        config.limits.job_log_reclaim_policy(),
        iroh_shutdown.clone(),
    );

    // 【2026-09-28】等关停的来源现在有两个：正常的 OS 信号，或者 Iroh 后台任务自己在
    // required 模式下判定"永久性失败"后主动 `iroh_shutdown.cancel()`（见上面那段注释）。
    // 用跟 `api::serve_on` 那次完全相同的 `wait_for_shutdown_signal_or_iroh_fatal()`——
    // 两处必须响应同一组信号源，写成两份各自 select 曾经是这次改动的一个 blocker
    // （reviewer 发现：`api::serve_on` 那次独立 select 从没监听过 `iroh_shutdown`，
    // required-fatal 时这里能唤醒、`api_handle.await` 却永远卡住），所以收成一个函数复用，
    // 不允许再各写一份。
    let shutdown_reason = wait_for_shutdown_signal_or_iroh_fatal(iroh_shutdown.clone()).await;
    send_graceful_shutdown_notice_if_signal(&mgr, &runner_token, epoch, shutdown_reason).await;
    tracing::info!(
        "收到退出信号，忽略进行中的槽位（06 篇的完整 drain——停领活/等槽位空这些更细的语义留到\
         下一批；这里先保证信号真的能被捕获、现有的 abort 清理能跑到，见完成报告）"
    );
    // Iroh 数据面优雅关闭：cancel 让还在退避重试的后台任务立刻放弃（不 cancel 的话它可能
    // 还在等下一轮退避睡眠），再等这个后台任务收尾，拿到它的最终结果。
    // `.cancel()` 对已经 cancel 过的 token 是无害的 no-op（required fatal 分支已经调过一次）。
    iroh_shutdown.cancel();
    let mut iroh_required_fatal: Option<anyhow::Error> = None;
    if let Some(task) = iroh_task {
        match task.await {
            Ok(IrohBackgroundOutcome::Started(router)) => {
                // shutdown 失败不阻断退出（已经收到退出信号，Router 残留由进程退出兜底清理）。
                let _ = router.shutdown().await;
            }
            Ok(IrohBackgroundOutcome::NotStarted) => {}
            Ok(IrohBackgroundOutcome::RequiredFatal(err)) => {
                iroh_required_fatal = Some(err);
            }
            Err(join_err) => {
                tracing::error!(error = %join_err, "Iroh 后台启动任务 panic 或被取消");
            }
        }
    }
    for h in loop_handles {
        h.abort();
    }
    // 入站 HTTP 面走优雅关闭而不是 abort：它已经收到同一个信号，正在完成当前请求后自然
    // 退出（`axum::serve(...).with_graceful_shutdown(...)` 的语义），这里等它，不是可有可无
    // 的收尾——abort 会粗暴切断正在进行中的响应（比如一个还没写完的产物下载）。
    match api_handle.await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => tracing::error!(error = %err, "入站 HTTP 服务异常退出"),
        Err(err) => tracing::error!(error = %err, "入站 HTTP 服务任务 panic 或被取消"),
    }
    // required 模式下 Iroh 永久性失败必须让进程非零退出（详见上面 Iroh 接线那段注释里
    // "required 模式语义"的完整论证）——放在最后，让上面的优雅关闭（router/loop_handles/
    // api_handle）先跑完，不因为要返回 Err 就跳过收尾。
    if let Some(err) = iroh_required_fatal {
        return Err(err.context("Iroh required 模式在后台重试期间遇到永久性失败，进程退出"));
    }
    Ok(())
}

fn build_register_request(config: &RunnerConfig) -> Result<RegisterRunnerRequest> {
    Ok(RegisterRunnerRequest {
        hostname: gethostname()
            .parse::<RegisterRunnerRequestHostname>()
            .context("本机 hostname 不符合协议要求的字符集")?,
        http_url: config.runner.http_url.clone(),
        labels: config.runner.labels.clone(),
        max_concurrent: NonZeroU64::new(config.resources.max_concurrent as u64)
            .ok_or_else(|| anyhow!("max_concurrent 必须 > 0"))?,
        name: config
            .runner
            .name
            .parse::<RegisterRunnerRequestName>()
            .with_context(|| format!("runner.name 不合法: {}", config.runner.name))?,
        workspace_root: config
            .runner
            .workspace_root
            .display()
            .to_string()
            .parse::<RegisterRunnerRequestWorkspaceRoot>()
            .context("workspace_root 不合法")?,
        // docs/design/26 准则 3：注册时就带上，不用等第一次心跳。⚠️ 空 tags 会被
        // `#[serde(skip_serializing_if = "Vec::is_empty")]` 整体省略——见 mgr/client.rs
        // heartbeat() 文档注释里那条已知限制，注册这里同理，但没有历史值可清空（新建
        // runner 行本来就默认 []），不构成实际问题。
        tags: config.runner.tags.clone(),
    })
}

/// native runner 注册请求：`/v2/runners/register` 的 DTO。`maxConcurrent` 是 schema 常量 1
/// （native 单槽），manager 侧也硬编码 1，这里直接 1.0（f64，schema 是 `const: 1`）。
fn build_native_register_request(config: &RunnerConfig) -> Result<forge_proto::generated::register_native_runner_request::RegisterNativeRunnerRequest> {
    use forge_proto::generated::register_native_runner_request::{
        RegisterNativeRunnerRequest, RegisterNativeRunnerRequestHostname,
        RegisterNativeRunnerRequestName, RegisterNativeRunnerRequestWorkspaceRoot,
    };
    Ok(RegisterNativeRunnerRequest {
        hostname: gethostname()
            .parse::<RegisterNativeRunnerRequestHostname>()
            .context("本机 hostname 不符合协议要求的字符集")?,
        http_url: config.runner.http_url.clone(),
        labels: config.runner.labels.clone(),
        max_concurrent: 1.0,
        name: config
            .runner
            .name
            .parse::<RegisterNativeRunnerRequestName>()
            .with_context(|| format!("runner.name 不合法: {}", config.runner.name))?,
        workspace_root: config
            .runner
            .workspace_root
            .display()
            .to_string()
            .parse::<RegisterNativeRunnerRequestWorkspaceRoot>()
            .context("workspace_root 不合法")?,
    })
}

fn gethostname() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| s.trim().to_string())
        })
        .unwrap_or_else(|| "unknown-host".to_string())
}

/// 首次注册：失败退避重试，注册成功前不往下走一步（docs/runner/02-API设计.md:384）。
///
/// 【区分 4xx 与瞬时失败，reviewer 对称核对出的真缺口，已修】`409 NAME_TAKEN`（同名 runner
/// 已存在）这类结构性错误，跟"这次请求网络抖了一下"分开记日志——`ERROR` 而不是 `WARN`，
/// 且把 manager 返回的 status/code/message 原样打出来，让运维一眼看出"这台 runner 卡住了，
/// 需要去页面删旧的或换个 name"，而不是淹没在一堆看起来一样的网络抖动 `WARN` 里。**仍然
/// 继续重试**（不是放弃/崩溃）：这类错误一旦操作员处理掉（删旧 runner、改 name），下一次
/// 重试（backoff 封顶 60s）自然会成功——崩溃或退出反而更差，那样进程要么在 docker
/// `restart: unless-stopped` 下变成一个更难观察的重启循环，要么需要人工重新拉起。
async fn register_with_backoff(
    mgr: &ManagerClient,
    bootstrap_key: &str,
    req: RegisterRunnerRequest,
) -> forge_proto::generated::register_runner_response::RegisterRunnerResponse {
    let mut backoff = mgr::client::Backoff::new();
    loop {
        match mgr.register(bootstrap_key, req.clone()).await {
            Ok(RegisterOutcome::Accepted(resp)) => return resp,
            // v1 `register()` 不会返回 AcceptedNative（只有 register_native_runner 才会）；这是
            // 枚举新变体下的穷尽分支，语义上不可达——若真走到，说明协议在某个端点错位了，宁可
            // 响亮 panic 也不当成功继续。
            Ok(RegisterOutcome::AcceptedNative(_)) => unreachable!("v1 register 不可能返回 native 注册响应"),
            Ok(RegisterOutcome::PermanentlyRejected { status, code, message }) => {
                tracing::error!(
                    status,
                    code = ?code,
                    message,
                    "manager 拒绝了这次注册（结构性错误，不是网络问题）——常见原因是 409 NAME_TAKEN：\
                     同名 runner 已存在，需要去管理页删除旧的或复用旧 token（docs/manager/02:273）；\
                     修好后下次重试会自动成功，这里不退出进程"
                );
                backoff.wait_and_grow().await;
            }
            Err(err) => {
                tracing::warn!(error = %err, "注册 runner 失败，退避重试");
                backoff.wait_and_grow().await;
            }
        }
    }
}

/// native runner 首次注册：与 v1 `register_with_backoff` 同一套分类/重试语义，走 `/v2/runners/register`。
async fn register_native_with_backoff(
    mgr: &ManagerClient,
    bootstrap_key: &str,
    req: forge_proto::generated::register_native_runner_request::RegisterNativeRunnerRequest,
) -> forge_proto::generated::register_native_runner_response::RegisterNativeRunnerResponse {
    let mut backoff = mgr::client::Backoff::new();
    loop {
        match mgr.register_native_runner(bootstrap_key, req.clone()).await {
            Ok(RegisterOutcome::AcceptedNative(resp)) => return resp,
            Ok(RegisterOutcome::Accepted(_)) => unreachable!("native register 不可能返回 v1 注册响应"),
            Ok(RegisterOutcome::PermanentlyRejected { status, code, message }) => {
                tracing::error!(
                    status,
                    code = ?code,
                    message,
                    "manager 拒绝了这次 native 注册（结构性错误，不是网络问题）——常见原因是 409 NAME_TAKEN；\
                     修好后下次重试会自动成功，这里不退出进程"
                );
                backoff.wait_and_grow().await;
            }
            Err(err) => {
                tracing::warn!(error = %err, "注册 native runner 失败，退避重试");
                backoff.wait_and_grow().await;
            }
        }
    }
}

/// runner-state.json 落盘失败时的兜底：重试几次；仍然失败就把凭据打进 ERROR 日志，
/// 不让进程直接退出（理由见调用点的注释——直接退出会撞 409 NAME_TAKEN 永久死锁）。
async fn persist_state_with_retry(state: &RunnerState, state_path: &std::path::Path) {
    let mut last_err = match state.save(state_path) {
        Ok(()) => return,
        Err(err) => err,
    };
    let mut backoff = mgr::client::Backoff::new();
    for _ in 0..3 {
        tracing::warn!(error = %last_err, "runner-state.json 落盘失败，退避重试");
        backoff.wait_and_grow().await;
        match state.save(state_path) {
            Ok(()) => {
                tracing::info!("runner-state.json 重试落盘成功");
                return;
            }
            Err(err) => last_err = err,
        }
    }
    tracing::error!(
        error = %last_err,
        runner_id = %state.runner_id,
        runner_token = %state.runner_token,
        path = %state_path.display(),
        "runner-state.json 落盘失败（重试后仍失败），但 manager 注册/身份本身已经有效——\
         凭据已打进这条日志，请人工排查磁盘问题并手动创建该文件，否则下次重启会撞 409 NAME_TAKEN"
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShutdownReason {
    Signal(RunnerShuttingDownRequestReason),
    IrohFatal,
}

async fn send_graceful_shutdown_notice_if_signal(
    mgr: &mgr::ManagerClient,
    runner_token: &str,
    epoch: u64,
    shutdown_reason: ShutdownReason,
) {
    let ShutdownReason::Signal(reason) = shutdown_reason else {
        return;
    };
    // 部署/重启触发的 OS 信号：尽力在 2s 内通知 manager 进入 180s 部署宽限期并暂停调度，
    // 失败或超时仅记日志不阻塞退出；IrohFatal 属于真实异常退出，严禁发送此通知。
    match mgr.notify_shutting_down(runner_token, epoch, reason, 180).await {
        Ok(Some(resp)) => tracing::info!(
            reason = ?reason,
            grace_until = resp.grace_until,
            "已通知 manager 进入部署宽限期"
        ),
        Ok(None) => tracing::info!(
            reason = ?reason,
            "manager 返回 404（尚未支持 runner-lifecycle-v1），跳过优雅退出通知"
        ),
        Err(err) => tracing::warn!(
            reason = ?reason,
            error = %err,
            "发送优雅退出通知失败或超时（忽略，不阻塞退出）"
        ),
    }
}

/// SIGINT（Ctrl-C，本地调试）与 SIGTERM（`docker compose stop`/`kill` 默认信号，
/// docs/runner/06「升级流程：drain」全部走这条）都要能触发退出——`tokio::signal::ctrl_c()`
/// 单独用只监听 SIGINT，**在 Unix 上完全收不到 SIGTERM**（reviewer 编译真实二进制实测确认：
/// 造假 state 跳过注册、指向不可达 manager、等它打出正常退避日志后 `kill -TERM`，进程直接
/// 消失，"收到退出信号"那行日志从未出现——110-115 行的 abort 清理完全没跑到）。旧版本只等
/// `ctrl_c()`，导致 `docker-compose.yml` 里的 `stop_grace_period: 2h` 形同虚设：常规部署发的
/// 就是 SIGTERM，进程活不到用上宽限期的那一刻，构建容器直接变孤儿。
async fn wait_for_shutdown_signal() -> RunnerShuttingDownRequestReason {
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("注册 SIGTERM handler 失败");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            tracing::info!("收到 SIGINT");
            RunnerShuttingDownRequestReason::Sigint
        }
        _ = sigterm.recv() => {
            tracing::info!("收到 SIGTERM");
            RunnerShuttingDownRequestReason::Sigterm
        }
    }
}

/// 【2026-09-28 reviewer blocker：`api::serve_on` 传的 shutdown 跟 `iroh_shutdown` 没打通】
/// required 模式下 Iroh 后台任务永久性失败时只 cancel 了 `iroh_shutdown`——main() 自己那次
/// `wait_for_shutdown_signal()` 调用（旧版本 604 行、现在改用这个函数）能感知到，但
/// `api::serve_on`（main.rs 里 `tokio::spawn` 那一行）传进去的是**另一次独立**的
/// `wait_for_shutdown_signal()` 调用，从来没听过 `iroh_shutdown`——真实 SIGTERM 没到达时，
/// `axum::serve(...).with_graceful_shutdown(...)` 永远不会被这次 cancel 唤醒，`api_handle.await`
/// 永远卡住，main() 到不了最后 `return Err(iroh_required_fatal)` 那一步：一个心跳/领活已经
/// abort、只剩 HTTP 端口还开着的僵尸进程，永远不退出——正是这轮要解决的问题本身，只是换了
/// 触发路径。
///
/// 两处都必须同时响应两类信号源，所以收成一个函数，不能各自 select 一遍各写一份（写两份
/// 就是这次漏洞的成因）：真实 OS 信号，或者 `iroh_shutdown` 被 cancel（required 模式永久性
/// 失败主动触发）。`wait_for_shutdown_signal()` 本身可以被多次调用（本函数体内 + main() 自己
/// 那次，加起来是第三次）——`wait_for_shutdown_signal` 的文档注释已经说明 tokio 的同一信号
/// 支持多个独立监听者，这里不是新增风险。
async fn wait_for_shutdown_signal_or_iroh_fatal(iroh_shutdown: tokio_util::sync::CancellationToken) -> ShutdownReason {
    tokio::select! {
        reason = wait_for_shutdown_signal() => ShutdownReason::Signal(reason),
        _ = iroh_shutdown.cancelled() => {
            tracing::info!("Iroh required 模式永久性失败触发的关停信号（非真实 OS 信号）");
            ShutdownReason::IrohFatal
        }
    }
}

/// `slot_loop` 每个槽位共享、跨槽位不变的那部分参数——clippy 7 参数上限，跟
/// `exec::ExecEnv` 同一个理由打包成结构体，见调用点注释。
#[derive(Clone)]
struct SlotEnv {
    mgr: Arc<ManagerClient>,
    runner_token: Arc<String>,
    /// 本 runner 的身份（注册/恢复得到的 runnerId）——只向下传给 `exec::ExecEnv`，用于给构建
    /// 容器打 `forge.runner` 标签（32 号 §五 的启动恢复靠它枚举本 runner 名下的容器）。
    runner_id: Arc<String>,
    workspace_root: std::path::PathBuf,
    facts: Arc<SlotFacts>,
    active_jobs: ActiveJobs,
    workspace_store: Arc<sync::WorkspaceStore>,
    log_broadcast: Arc<LogBroadcastRegistry>,
    /// D 档 T23：Iroh session registry（None = Iroh 未启用，构建代理不起）。
    sessions: Option<Arc<network::session::SessionRegistry>>,
    /// #62：来自 `config.limits.max_log_bytes`——runner 机器级配置，槽位间共享同一个值，
    /// 不像 `max_artifact_bytes` 那样逐 job 从 `spec.limits` 读（见 `exec::ExecEnv` 字段注释）。
    max_log_bytes: u64,
    /// 单次执行总运行时长与无输出空闲超时，来自 `config.limits.execution_timeouts()`。
    timeouts: exec::timeout::ExecutionTimeouts,
    /// 构建容器连 runner 本地代理的地址（`config.runner.proxy_advertise_addr`），默认
    /// host.docker.internal、集成测试覆盖成 runner 容器地址——见 config.rs 该字段注释。
    proxy_advertise_addr: String,
    /// workspace 属主（2026-08-28 生产缺陷修复），传给 `exec::ExecEnv`。
    owner: ownership::WorkspaceOwner,
    /// 选择后的执行器。Docker v1 与 native v2 的 wire adapter 保持分离；当前 slot loop 允许
    /// DockerExecutor 与 HostExecutor（docs/design/26 阶段 1）领取既有 JobSpecV1——两者是同一
    /// 份协议的两种本地执行策略，MacOSNative（v2）仍然被 fail-closed 拒绝。
    executor: Arc<dyn Executor>,
    /// 产物差量基线池（`zstd-patch` 用），跨槽位共享同一份索引与 LRU 容量配额。
    artifact_base_store: Arc<exec::artifact_base_store::ArtifactBaseStore>,
    /// 跨槽位共享的领活互斥锁：manager 侧 `longpoll.ts` 按 `runner_id` 仅保留单个活跃 waiter，
    /// 多个空闲槽位并发 `GET /v1/runners/jobs/next?wait=30` 会互相踢回 0ms 204 触发高频乒乓。
    /// 仅在 `poll_next_job` 期间持锁，拿到结果立即解锁再执行 `run_job`，保持多槽并发吞吐不变。
    poll_gate: Arc<tokio::sync::Mutex<()>>,
}

/// 连续瞬时 204（`< 200ms`）的纵深退避判定：第 1 次不退避（兼容正常重连/重启首拍），
/// 从第 2 次起指数退避 `250ms → 500ms → 1s → 2s → 4s → 5s` 封顶，杜绝任何异常 204 退化为 0ms 紧循环。
const FAST_EMPTY_POLL_THRESHOLD: std::time::Duration = std::time::Duration::from_millis(200);
const FAST_EMPTY_BACKOFF_BASE_MS: u64 = 250;
const FAST_EMPTY_BACKOFF_MAX: std::time::Duration = std::time::Duration::from_secs(5);

fn fast_empty_poll_backoff(streak: u32) -> Option<std::time::Duration> {
    if streak < 2 {
        return None;
    }
    let shift = (streak - 2).min(5);
    let delay_ms = FAST_EMPTY_BACKOFF_BASE_MS.saturating_mul(1u64 << shift);
    Some(std::time::Duration::from_millis(delay_ms).min(FAST_EMPTY_BACKOFF_MAX))
}

/// 在外层未来被取消/abort 时同步 abort 内部受监督的子任务，保持与原先 inline `run_job` 一致的关停清理语义。
struct AbortOnDrop {
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// 在独立受监督任务中执行单次 `run_job`：
/// - 正常路径严格沿用 `run_job` 既有语义（`active_jobs.remove` 保持在 `report_result_until_accepted` 之后）；
/// - 异常路径（任务内 panic）由 `slot_loop` 捕获并执行 4 步收尾，使 `slot_loop` 永不因单次 job panic
///   永久死亡，也不留下僵尸 `active_jobs` 条目、残留进程组或悬空本地预留；刻意不上报普通 `failed`，
///   让下一次心跳（<=10s）自然由 manager 对账收口为 `EXECUTION_LOST`。
async fn run_job_supervised(slot: u32, env: &SlotEnv, spec: forge_proto::generated::job_spec::JobSpec) {
    let job_id = (*spec.job_id).clone();
    let task_env = env.clone();
    let active_jobs = env.active_jobs.clone();
    let workspace_store = env.workspace_store.clone();

    let mut supervised = AbortOnDrop {
        handle: tokio::spawn(async move {
            let log_dir = task_env.workspace_root.join("logs");
            // maxArtifactBytes 来自 JobSpec.limits，manager 从 policy 填入（runner 不复算）。
            let exec_env = exec::ExecEnv {
                mgr: &task_env.mgr,
                runner_token: &task_env.runner_token,
                runner_id: &task_env.runner_id,
                workspace_root: &task_env.workspace_root,
                log_dir: &log_dir,
                facts: &task_env.facts,
                max_artifact_bytes: spec.limits.max_artifact_bytes,
                max_log_bytes: task_env.max_log_bytes,
                timeouts: task_env.timeouts,
                workspace_store: &task_env.workspace_store,
                log_broadcast: &task_env.log_broadcast,
                sessions: task_env.sessions.as_deref(),
                proxy_advertise_addr: &task_env.proxy_advertise_addr,
                owner: task_env.owner,
                executor: task_env.executor.clone(),
                artifact_base_store: Arc::clone(&task_env.artifact_base_store),
            };
            run_job(exec_env, spec, task_env.active_jobs.clone()).await;
        }),
    };

    if let Err(join_err) = (&mut supervised.handle).await {
        let reason = if join_err.is_panic() {
            let payload = join_err.into_panic();
            let msg = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("<non-string panic payload>");
            format!("panic: {msg}")
        } else {
            format!("join error: {join_err}")
        };
        tracing::error!(
            slot,
            job_id,
            reason,
            "执行任务异常终止（已被 slot_loop 隔离，槽位保持存活；将清理僵尸 active_jobs、残留执行体与本地预留，由心跳对账收口为 EXECUTION_LOST）"
        );

        let zombie_handle = active_jobs.lock().await.remove(&job_id);
        if let Some(h) = zombie_handle {
            h.cancel.store(true, Ordering::SeqCst);
            h.control.notify_cancel();
            if !h.cancel_dispatched.swap(true, Ordering::SeqCst) {
                tokio::spawn(async move {
                    h.executor.cancel(&h.cancel, &h.control).await;
                });
            }
        }
        workspace_store.release_reservation_for_job(&job_id).await;
    }
}

/// 领活循环（docs/runner/03「领活循环」）：每个槽位一个独立 task，`max_concurrent=1` 时就是
/// 单循环——结构不随并发数变化。多槽位通过共享 `poll_gate` 串行化 `poll_next_job` 对齐
/// manager 单活跃 waiter 契约，领到 job 立即解锁并交由受监督子任务并发执行；204/网络错误都在内部处理。
async fn slot_loop(slot: u32, env: SlotEnv) {
    let mut backoff = mgr::client::Backoff::new();
    let mut fast_empty_streak: u32 = 0;
    // 既有 poll endpoint 下发 v1 JobSpec——Docker 与 Host 都是这份协议的合法消费方
    // （docs/design/26 阶段 1：两者对 manager 而言是同一种 runner，区别只在本地怎么执行）。
    // 只有 MacOSNative（v2 native，完全不同的 wire）必须 fail closed，不能把 v1 request
    // 错误地喂给一个不认识这份协议的执行器。
    if !matches!(env.executor.kind(), ExecutorKind::Docker | ExecutorKind::Host) {
        tracing::error!(executor = env.executor.kind().as_str(), "该 executor 尚未接入版本化 native v2 poll；拒绝领取 v1 JobSpec，避免错误执行 Docker job");
        return;
    }

    loop {
        let (poll_elapsed, poll_result) = {
            let _guard = env.poll_gate.lock().await;
            let started = tokio::time::Instant::now();
            let result = env.mgr.poll_next_job(&env.runner_token, 30).await;
            (started.elapsed(), result)
        };
        match poll_result {
            Ok(Some(spec)) => {
                backoff.reset();
                fast_empty_streak = 0;
                let job_id = (*spec.job_id).clone();
                tracing::info!(slot, job_id, "领到活");
                run_job_supervised(slot, &env, spec).await;
            }
            Ok(None) => {
                // 204：正常 30s 长等待到期后清零 streak 立即下一轮；若连续收到 <200ms 瞬时 204
                // （如服务端异常/未预期抢占），做指数退避兜底避免 0ms 紧循环打爆连接。
                backoff.reset();
                if poll_elapsed < FAST_EMPTY_POLL_THRESHOLD {
                    fast_empty_streak = fast_empty_streak.saturating_add(1);
                    if let Some(delay) = fast_empty_poll_backoff(fast_empty_streak) {
                        tracing::warn!(
                            slot,
                            fast_empty_streak,
                            poll_elapsed_ms = poll_elapsed.as_millis() as u64,
                            backoff_ms = delay.as_millis() as u64,
                            "连续收到瞬时 204（<200ms），退避后重试领活"
                        );
                        tokio::time::sleep(delay).await;
                    }
                } else {
                    fast_empty_streak = 0;
                }
            }
            Err(err) => {
                fast_empty_streak = 0;
                tracing::warn!(slot, error = %err, "领活失败，退避重试");
                backoff.wait_and_grow().await;
            }
        }
    }
}

/// 单槽并发保护的 RAII 复位守卫：后台磁盘回收任务无论正常返回、panic 还是被 abort，
/// 析构时均必将 `flag` 复位为 `false`，杜绝标记永久卡死导致后续再也无法触发回收。
struct AtomicFlagResetGuard {
    flag: Arc<AtomicBool>,
}

impl Drop for AtomicFlagResetGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
    }
}

/// 将心跳下发的磁盘回收目标解耦到单槽后台任务执行，绝不阻塞 10s 心跳循环。
/// 返回 `true` 表示本次实际派发了后台回收任务；`false` 表示无目标或上一轮回收仍在进行。
fn dispatch_reclaim_targets_async(
    reclaim_in_flight: &Arc<AtomicBool>,
    targets: Vec<(String, String, String)>,
    workspace_store: &Arc<sync::WorkspaceStore>,
    git_repos: &Arc<gitbase::GitRepoStore>,
    mgr: &Arc<ManagerClient>,
    runner_token: &Arc<String>,
) -> bool {
    if targets.is_empty() {
        return false;
    }
    if reclaim_in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        tracing::debug!(
            pending_targets = targets.len(),
            "磁盘回收：上一轮后台回收任务仍在执行，跳过本轮心跳触发"
        );
        return false;
    }

    // 在 spawn 之前构造 RAII 守卫并移入后台任务：即便任务在首次被 poll 前被 cancel，flag 也必然复位。
    let reset_guard = AtomicFlagResetGuard {
        flag: Arc::clone(reclaim_in_flight),
    };
    let workspace_store = Arc::clone(workspace_store);
    let git_repos = Arc::clone(git_repos);
    let mgr = Arc::clone(mgr);
    let runner_token = Arc::clone(runner_token);

    tokio::spawn(async move {
        let _reset_guard = reset_guard;
        // 一次回收轮次只删一个 target（docs/runner/01 要点：避免与后续构建抢 IO）；
        // `reclaim_workspace` 返回 `Skipped` 不占额度，继续尝试下一个。
        for (project_id, project, workspace_tag) in targets {
            if reclaim::reclaim_workspace(&workspace_store, &git_repos, &project_id, &project, &workspace_tag).await
                == reclaim::ReclaimOutcome::Reclaimed
            {
                if let Err(err) = mgr
                    .report_workspace(
                        &runner_token,
                        &crate::mgr::WorkspaceReport {
                            project_id: project_id.clone(),
                            workspace_tag: workspace_tag.clone(),
                            project: project.clone(),
                            bytes: 0,
                            last_build_at: 0,
                            synced_commit: None,
                            manifest_version: 0,
                            sync_rules_hash: "-".to_string(),
                        },
                    )
                    .await
                {
                    tracing::warn!(error = %err, project_id, project, workspace_tag, "回收后上报 bytes=0 失败（manager 侧 workspaces 表残留 stale 行，且不会自动重发——下次心跳 reclaim 返回 Skipped 而非 Reclaimed、不再触发上报，后果良性）");
                }
                break;
            }
        }
    });
    true
}

/// 心跳循环的"环境"——跟 `SlotEnv` 同一个理由：参数超过 clippy 的 7 个上限，打包成结构体。
struct HeartbeatEnv {
    mgr: Arc<ManagerClient>,
    runner_token: Arc<String>,
    epoch: u64,
    workspace_root: std::path::PathBuf,
    active_jobs: ActiveJobs,
    manager_reachable: Arc<AtomicBool>,
    workspace_store: Arc<sync::WorkspaceStore>,
    /// 回收执行侧（#77）要跑 `worktree prune`，必须跟入站 HTTP 面共享同一把 `GitRepo.lock`。
    git_repos: Arc<gitbase::GitRepoStore>,
    /// docs/design/26 准则 3：每次心跳都带上当前配置的 tags，让"改 runner.toml 不用重新
    /// 注册"这句话成立（manager 侧心跳更新 tags 就是为了接这一份）。从 `runner.toml` 读一次、
    /// 心跳循环全程不变——运行时改 tags 要求重启进程，跟 `labels`/`executor_kind` 等其它
    /// 启动期配置项是同一个模型，不是本次改动引入的新不对称。
    tags: Vec<String>,
}

/// 心跳循环：固定 10s（docs/runner/02），携带 epoch + activeJobs + 磁盘水位；
/// 收到 cancelJobIds 后对本地认识的 job 发起 kill（docs/runner/03「取消」，已知简化见完成报告）。
async fn heartbeat_loop(env: HeartbeatEnv) {
    let HeartbeatEnv { mgr, runner_token, epoch, workspace_root, active_jobs, manager_reachable, workspace_store, git_repos, tags } = env;

    let mut backoff = mgr::client::Backoff::new();
    let reclaim_in_flight = Arc::new(AtomicBool::new(false));
    loop {
        let snapshot: Vec<(String, String, ActivePhase)> = {
            let guard = active_jobs.lock().await;
            let mut items = Vec::with_capacity(guard.len());
            for (job_id, handle) in guard.iter() {
                items.push((job_id.clone(), handle.execution_id.clone(), *handle.phase.lock().await));
            }
            items
        };

        let (disk_free_pct, disk_total_bytes) = disk::disk_stats(&workspace_root).await.unwrap_or_else(|err| {
            tracing::warn!(error = %err, "读取磁盘水位失败，本次心跳上报 0");
            (0.0, 0)
        });

        match mgr.heartbeat(&runner_token, epoch, &snapshot, disk_free_pct, disk_total_bytes, &tags).await {
            Ok(resp) => {
                backoff.reset();
                // healthz 的 managerReachable 就是"最近一次心跳是否成功"——这里是唯一的写者。
                manager_reachable.store(true, Ordering::Relaxed);
                handle_cancel_requests(&resp, &active_jobs).await;
                // activeReservations：docs/runner/02「续期：随心跳对账，不设独立 endpoint」
                // 的主路径，全量语义——见 WorkspaceStore::reconcile_reservations 的文档注释
                // （含一处已知覆盖缺口：只覆盖进程启动以来被触碰过的 workspace）。
                let active_reservations: Vec<(String, i64)> =
                    resp.active_reservations.iter().map(|item| ((*item.reservation_id).clone(), item.expires_at as i64)).collect();
                workspace_store.reconcile_reservations(&active_reservations).await;

                // reclaimWanted/reclaimTargets：回收的"执行"侧（#77，见 `reclaim.rs`）。
                // 通过单槽后台任务异步执行目录删除与 bytes=0 上报，避免大目录清理或 sync_lock 等待
                // 阻塞 10s 心跳循环触发 manager 误判掉线。
                let reclaim_targets: Vec<(String, String, String)> = resp
                    .reclaim_targets
                    .iter()
                    .map(|target| ((*target.project_id).clone(), (*target.project).clone(), (*target.workspace_tag).clone()))
                    .collect();
                dispatch_reclaim_targets_async(
                    &reclaim_in_flight,
                    reclaim_targets,
                    &workspace_store,
                    &git_repos,
                    &mgr,
                    &runner_token,
                );
            }
            Err(err) => {
                // 心跳失败仅记日志，下轮照常——心跳丢失由 manager 的 offline 判定兜底（docs/runner/02）。
                manager_reachable.store(false, Ordering::Relaxed);
                tracing::warn!(error = %err, "心跳失败");
                backoff.wait_and_grow().await;
                continue;
            }
        }

        // 【#91 隐性耦合护栏，靠注释表达】10s 心跳间隔和 manager 的 `HEARTBEAT_OFFLINE_MS`
        //（reducer.ts，30s ≈ 3 次心跳）是"一个必须是另一个的若干倍"的比例约束，没法用
        // import/类型系统表达，只能靠两边注释互相指向。改任一个数字前先看另一个：把这里调到
        // 接近或超过 30s，会让正常在线、只是心跳变慢的 runner 被误判掉线。见 TODO.md
        //「runner 心跳间隔与 manager 掉线判定阈值」。
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
    }
}

/// 遥测循环的"环境"——跟 `HeartbeatEnv`/`SlotEnv` 同一个理由（clippy 7 参数上限）。
struct TelemetryLoopEnv {
    mgr: Arc<ManagerClient>,
    runner_token: Arc<String>,
    /// `[telemetry] cpu_scope`/`memory_scope`——T4 ⑤ 的落点，见 `telemetry/collector.rs`
    /// 文件头「CPU 与内存的 scope 判定不对称」。进程启动期常量，循环全程不变。
    cpu_scope: Option<String>,
    memory_scope: Option<String>,
    /// T5 ①：POST /samples 的 `epoch` 字段——"控制面已确认的当前 epoch"（32 号 §341：
    /// 只接受当前 epoch，新 epoch 不能借遥测推进）。同 `HeartbeatEnv::epoch`，在进程启动、
    /// 任何 loop spawn 之前从 `state.epoch` 读一次，循环全程不变——遥测不重新读一次状态，
    /// 不引入"到底该读哪份状态"的新耦合。
    epoch: u64,
}

/// 采集 tick 的固定节奏。**已知简化**：不按计划里每条 instance 各自的 `intervalMs` 独立调度
/// ——32 号 §2.1 的初值（2s）本来就是"由系统约束决定、不需要业务数据"的固定值，且更频繁地
/// 调用 `observe()` 对聚合器无害（它只按经过的墙钟时间判断窗口是否结束，不关心被调用了几次，
/// 见 `telemetry/mod.rs::WindowAggregator::maybe_emit`）——多余的 tick 只是多几次系统调用，
/// 不影响正确性。T5 若要让不同信号有不同的真实轮询节奏，再来改这里。
const TELEMETRY_TICK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// manager 没有遥测计划 route（版本太旧）时的重探测间隔——**低频**是文档原文要求
/// （32 号「仅遥测降级并低频探测」），具体数值文档未规定，是我自行选择的实现细节：
/// 比正常 `pollIntervalMs`（30s）明显更低频，避免对一台老版本 manager 反复打同一条必然
/// 404 的请求；数值本身没有很强的讲究，5 分钟只是"明显更低频但也不会太久没人发现 manager
/// 升级了"的一个折中。
const TELEMETRY_LEGACY_MANAGER_REPROBE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(300);

/// 上报节奏——**独立于**计划轮询节奏（30s），不是同一个定时器：32 号 §4.2「初始预算：2 秒
/// 采样，10 秒完成窗口**并上报**」——窗口长度本身就是 10s（§2.1），上报应该跟着窗口完成的
/// 节奏走，而不是等到 30s 的计划轮询周期才捎带上报（那样会让样本在本地多等最多 20s，
/// `ageMs` 变大且没有任何好处）。
///
/// 🔴 T5 复核⑤（reviewer 实测确认）：这个"跟窗口完成节奏一致"的理由只是**表面动机**，
/// 它还顺带避开了一个本可能存在的坑——**第一次上报不会撞上"心跳还没同步 epoch"的窗口**。
/// `telemetry_loop` 里 `next_upload_at` 初值是 `now + TELEMETRY_UPLOAD_INTERVAL`（见下方
/// `telemetry_loop` 的"没有立即上报的必要"注释），也就是进程启动后至少 10s 才会发出第一次
/// POST；而 `heartbeat_loop`（`heartbeat_loop` 函数体开头）是**立即**发第一次心跳、不等待
/// ——两个循环独立 spawn，谁先跑到第一次网络调用完全看调度，但 10s 的量级差距足够大：
/// 心跳一次往返（哪怕失败重试几次）远用不到 10s，manager 侧对这台 runner 的 epoch 认知
/// 早于遥测第一次 POST 之前就已经同步好了。这不是巧合设计出来的互锁（两个常量之间没有
/// 任何显式依赖，纯粹是"心跳周期 10s、遥测延迟 10s"这两个数字凑巧不冲突），**改动任一个
/// 常量前都要重新过一遍这条因果**：如果遥测的启动延迟被调小到接近 0（比如为了让 T6
/// 更快看到第一批样本），且此时进程刚启动、心跳还没来得及完成第一次真实网络往返，遥测的
/// POST 会带着一个 manager 尚未确认过的 `epoch` 去请求，命中 `runner-telemetry.ts` 里的
/// `STALE_RUNNER_EPOCH` 拒绝分支——现象是"进程刚启动那一小段时间遥测总是报错"，很容易被
/// 误诊成网络问题，而真实原因是这条从未被写下来的时序假设被打破了。
const TELEMETRY_UPLOAD_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);

/// `dropped_on_overflow` 是单调计数——判断它自上次检查以来是不是**真的涨了**，涨了才需要
/// 打日志（见 `telemetry_loop` 里的调用点和 `SampleBuffer` 的文档：T5 接上消费者之后溢出
/// 是异常，理应可见，但不能每轮都响同一个存量数字，否则持续溢出会刷屏）。
/// `current` 永远 `>= last`（计数只增不减），涨了返回 `Some(增量)`，没涨返回 `None`。
///
/// 抽成纯函数是为了能直接单测这条判断本身，不用把整个 async、依赖网络的 `telemetry_loop`
/// 拖进测试。
fn overflow_delta_if_grew(current: u64, last: u64) -> Option<u64> {
    if current > last { Some(current - last) } else { None }
}

/// T5 复核（reviewer 最后一轮 L，team-lead 2026-09-10 转达）：一批样本发出去、manager 给出
/// 200 响应之后，应该从本地缓冲里 `remove_front` 掉多少条——**答案恒为"整批"（`sent`），
/// 不看 `resp.results` 里每一条各自的 `outcome`**。这是一个**刻意的决定**，不是疏漏：
/// `rejected` 的三个已知原因（`unknown-definition`/`conflicting-content`/`sample-too-old`）
/// 全是**确定性的**——同一条样本原样重发一万次，结果还是 rejected，manager 那边不会自己
/// 变好。留着不清等于让它一直占在缓冲最前面（`SampleBuffer` 是 FIFO 驱逐），**这正是这一批
/// 花最大力气才消掉的"毒批次死循环"**——`ageMs` 越界整批 400 是其中一种触发方式，这里如果
/// 改成"只清 accepted/duplicate、留着 rejected 等下次重试"，会制造出同一个死循环，只是
/// 换了个触发原因（且更隐蔽：不再是整批失败，是**这一条**永远卡住，其它样本能正常流通掩盖
/// 了它）。
///
/// ⇒ 把这个决定摘成一个有名字、有文档、有测试的函数，不让它停留在
/// `remove_front(snapshot.len())` 这个容易被绕过的隐含形态——万一有人觉得"rejected 的
/// 样本被静默丢了，这不对，应该重试"而把调用点改成按 outcome 过滤，这条函数下方的测试
/// 会红（见 `samples_to_remove_after_ack_恒为整批...`）。
/// ⚠️ 这个守卫**不是密不透风的**：有人可以直接改调用点、不改这个函数，测试照样绿——
/// 它的价值是把"为什么"放在一个会被读到、带断言的地方，不是号称万无一失（跟
/// `overflow_delta_if_grew` 同一个抽取动机：`telemetry_loop` 本身是 async、依赖网络，
/// 不适合直接单测，把"决定"摘成纯函数才测得到）。
///
/// `_resp` 参数当前确实用不上（恒为 `sent`），刻意保留签名里的它、而不是只传 `sent: usize`
/// ——让"这个决定其实看得到响应内容、只是决定忽略它"这件事在类型层面留痕，不是"忘了传"。
fn samples_to_remove_after_ack(
    sent: usize,
    _resp: &forge_proto::generated::telemetry_samples_response::TelemetrySamplesResponse,
) -> usize {
    sent
}

/// runner-telemetry-v1 的驱动循环（docs/design/33 §五 T4②+T5）：拉计划 + 按 revision 变化
/// 重建采集器 + 定时 tick 落本地缓冲 + 定时上报。
///
/// 【四条独立性】跟 `heartbeat_loop` 同级 spawn、各自独立退避：
/// 1. 计划拉取/上报失败都不影响心跳（T3 既有约束）；
/// 2. 计划拉取的退避不阻塞本地采集——`Backoff::grow_without_wait()` 只算下次该等多久，
///    不在本循环里真的 `await` 那段时间，采集 tick 照常按 `TELEMETRY_TICK_INTERVAL` 推进；
/// 3. 本地采集失败（`cpu::read()`/`memory::read()` 出错）由聚合器自己转成 `Failed` 样本，
///    不会让本循环 panic 或提前退出；
/// 4. 上报失败同样走 `grow_without_wait()`，不阻塞采集 tick，也不阻塞计划轮询。
///
/// 【上报的数据安全顺序】`SampleBuffer::snapshot()`（非破坏性）建 POST body → 发送 →
/// **收到有效响应后才 `drain()`** 真正清空——网络失败/超时时样本仍留在缓冲里，下一轮
/// 上报会带着它们重试（见 `SampleBuffer::snapshot()` 的文档）。
async fn telemetry_loop(env: TelemetryLoopEnv) {
    let TelemetryLoopEnv { mgr, runner_token, cpu_scope, memory_scope, epoch } = env;
    // 诊断提示：本进程是否看起来在容器里。**只用于启动日志，不参与取值**（`container_hint`
    // 自己的文档：它区分不了"容器里读到的宿主 proc"和"被改写过的 proc"，那是 T0.1 探针的
    // 事）——但作为排障时的第一手线索仍然有价值：如果这行日志说"不像容器"而 `cpu_scope`
    // 却配的是 `execution-host`，那本身就是一条值得怀疑的信号。
    if let Some(hint) = telemetry::cpu::container_hint() {
        tracing::info!(hint, "遥测启动：检测到容器环境标记（仅供排障参考，不参与取值）");
    } else {
        tracing::info!("遥测启动：未检测到容器环境标记（仅供排障参考，不参与取值）");
    }
    let mut driver = TelemetryDriver::new(cpu_scope, memory_scope);
    let mut backoff = mgr::client::Backoff::new();
    // 上报独立退避——理由同计划拉取的 backoff：不能让上报的重试等待卡住采集 tick。
    let mut upload_backoff = mgr::client::Backoff::new();
    // 立即拉一次计划，不必等第一次 tick 周期过去才知道要采什么。
    let mut next_plan_poll_at = std::time::Instant::now();
    // 上报没有"立即"的必要——缓冲这时必然是空的（还没应用过计划），第一次按
    // TELEMETRY_UPLOAD_INTERVAL 的固定节奏来就够了。
    let mut next_upload_at = std::time::Instant::now() + TELEMETRY_UPLOAD_INTERVAL;
    // T5 复核（team-lead 2026-09-10 指出）：`dropped_on_overflow` 是单调计数，这里记
    // 上一次看到的值，只在它**真的涨了**才打日志——不是每轮上报都重复喊同一个存量数字。
    // 见下方 warn! 调用点的完整说明：这条计数的正当"安静"理由（T4 阶段溢出是预期状态）
    // 在 T5 接上消费者之后已经到期，但"每轮都刷屏"同样不对，答案是"涨了才响"，不是
    // "一直响"或"一直不响"这两个极端之一。
    let mut last_dropped_on_overflow: u64 = 0;

    let mut ticker = tokio::time::interval(TELEMETRY_TICK_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        ticker.tick().await;
        let now = std::time::Instant::now();

        if now >= next_plan_poll_at {
            match mgr.fetch_telemetry_plan(&runner_token).await {
                Ok(Some(plan)) => {
                    backoff.reset();
                    let instances: Vec<PlanInstance> = plan
                        .instances
                        .iter()
                        .map(|i| PlanInstance {
                            instance_id: (*i.instance_id).clone(),
                            definition_id: (*i.definition_id).clone(),
                            definition_revision: i.definition_revision.get(),
                            interval_ms: i.interval_ms.get(),
                            window_ms: i.window_ms.get(),
                            retained_windows: i.retained_windows.get() as usize,
                        })
                        .collect();
                    // 换计划丢弃的样本数必须可观测（F5）——T4 阶段本地缓冲没有消费者，这个
                    // 计数目前只用于日志；真正的消费者是 T5（见 collector.rs 文件头）。
                    let dropped_before = driver.dropped_on_plan_change();
                    driver.apply_plan(plan.revision.as_str(), &instances);
                    let dropped_after = driver.dropped_on_plan_change();
                    if dropped_after > dropped_before {
                        tracing::info!(
                            dropped = dropped_after - dropped_before,
                            "遥测计划变更丢弃了待上报样本（T4 阶段预期：本地缓冲尚无消费者，不是新缺陷）"
                        );
                    }
                    next_plan_poll_at = now + std::time::Duration::from_millis(plan.poll_interval_ms.get());
                }
                Ok(None) => {
                    // manager 太旧、没有这条独立 route：遥测整体降级，不是错误，不占用
                    // Backoff（那是给"瞬时错误"用的退避量，这里是稳定的长期状态）。
                    tracing::debug!("manager 没有遥测计划 route（版本较旧），遥测整体降级，低频重探测");
                    next_plan_poll_at = now + TELEMETRY_LEGACY_MANAGER_REPROBE_INTERVAL;
                }
                Err(err) => {
                    // 🔴 用 grow_without_wait 而不是 wait_and_grow：后者会在本循环里真的
                    // sleep，卡住下面 driver.tick(now) 的执行——那会让"计划拉取失败"连带
                    // 影响"本地采集"，违反本函数文档开头说的独立性。
                    let wait = backoff.grow_without_wait();
                    tracing::warn!(error = %err, "遥测计划拉取失败（视为瞬时，按退避重试，本地采集不受影响）");
                    next_plan_poll_at = now + wait;
                }
            }
        }

        // T5：独立于计划轮询的上报节奏（见 TELEMETRY_UPLOAD_INTERVAL 的文档）。
        // 没有 revision 就没有由计划驱动产生的样本——`current_revision()` 为 `None`时
        // 缓冲必然是空的，这里用它当门禁，不必再单独查 `is_empty()`。
        if now >= next_upload_at
            && let Some(revision) = driver.current_revision().map(str::to_string)
        {
            next_upload_at = now + TELEMETRY_UPLOAD_INTERVAL;
            // T5 复核 J-2（team-lead 2026-09-10 裁决，方案 a）：**必须在 snapshot() 之前**
            // 把已经躺得太久的样本本地丢弃——manager 侧 wire schema 的 `ageMs.max()` 原样
            // 保留，但一个遵守协议的 runner 不该让它触发（触发时是整批 400，见
            // `manager/schema/telemetry.ts` 里 `MAX_TELEMETRY_AGE_MS` 的完整文档）。
            // 顺序反了（先 snapshot 再 prune）的话，当次这批里的过旧样本仍会被发出去，
            // 要等下一轮才生效——见 `SampleBuffer::prune_too_old` 的文档。
            let pruned = driver.buffer().prune_too_old(now, telemetry::TELEMETRY_MAX_AGE);
            // ⚠️ `pruned > 0` 在这里能直接当边沿条件用，不需要像下面 `dropped_on_overflow`
            // 那样额外记"上次看到的值"——**这不是两条防线一个严谨一个偷懒，是同一种语义的
            // 两种自然形态**（reviewer 最后一轮怀疑过这条"不对称"，team-lead 核实后判定
            // 不成立，完整对比见下方 `dropped_on_overflow` 那段注释，不重复写两遍）。
            if pruned > 0 {
                tracing::warn!(
                    pruned,
                    total_dropped_too_old = driver.buffer().dropped_too_old(),
                    "本地缓冲清理掉超过 1 小时未发出的过旧样本（多半是 manager 长时间不可达导致积压），这些样本从未被发送"
                );
            }
            // T5 复核 J：age_ms 在这里才第一次算出真实值（按样本在本地缓冲里驻留到现在的
            // 真实时长），不是采集/构造时那个恒为 0 的占位值——见 `SampleBuffer::snapshot()`
            // 的文档。传的 `now` 与本轮循环顶部取的是同一个时刻，不是又采了一次系统时钟。
            let full_snapshot = driver.buffer().snapshot(now);
            // 本地缓冲状态——上报尝试之前打一行原始事实，方便对照"这次上没上、上了多少"
            // （§㊺ 一族：并排打印原始事实与结论，不要只打结论）。这条留在 debug：单纯的
            // "缓冲里还有多少条"不是异常信号，不需要生产默认级别就看得见。
            if !driver.buffer().is_empty() {
                tracing::debug!(buffered = driver.buffer().len(), "遥测本地缓冲状态（上报尝试之前）");
            }
            // 🔴 T5 复核（team-lead 2026-09-10 指出）：`dropped_on_overflow` 曾经跟上面那条
            // 一起挂在 debug 级别——那个级别在它刚引入时（T4）是对的："本地缓冲无消费者
            // ⇒ 缓冲必然填满并持续丢弃，这是【预期】的"（见 SampleBuffer 的文档）。**T5 接上
            // 上报消费者之后，这条正当理由已经到期**：缓冲溢出现在意味着"上报跟不上采集"
            // （manager 长期不可达、或批次上限设小了），是异常，不是常态——跟 `dropped_too_old`
            // （见上方 warn! 调用点）是同一类"样本被永久丢弃"事件，理应在生产默认日志级别上
            // 看得见，不能要人特地开 debug 才知道自己在丢数据。
            // ⚠️ 但不能直接每轮都 warn：它是单调计数，缓冲持续溢出时会每 10s 刷一行相同的
            // 存量数字，噪音又回来了——只在它**比上次检查时更大**（真的又丢了新的）才响。
            // 判断本身抽成 `overflow_delta_if_grew`（纯函数），能直接单测，不用把整个
            // async 的 telemetry_loop 拖进测试。
            //
            // 🔴 【`dropped_on_overflow` 要人造边沿、`dropped_too_old` 天生带边沿——这不是
            // 不对称，是同一种语义的两种形态】（reviewer 最后一轮提出怀疑，team-lead 核实
            // 后判定不成立，写在这里防止下一个人把这条"补齐"、白白加一层没必要的状态）：
            // ```
            // dropped_on_overflow  SampleBuffer::dropped_on_overflow() 返回的是【累计总量】
            //                      ⇒ 每轮读到的都是同一个存量数字（除非又有新的溢出）
            //                      ⇒ 必须显式做边沿检测（跟上一次记的值比）才不会重复告警
            // dropped_too_old      SampleBuffer::prune_too_old() 的【返回值】是"这一次调用
            //                      丢了几条"，本身就是一个增量，不是存量
            //                      ⇒ `pruned > 0` 天然就是边沿触发，不需要额外记"上次的值"
            // ```
            // 两条防线在"只在真的有新丢弃时才响"这件事上**已经是同一种语义**——差别只在于
            // `prune_too_old` 的 API 形状恰好直接给了增量，`dropped_on_overflow()` 只给了
            // 存量、增量要调用方自己算。这是 §67 的反面：那条说"看起来一样的 N 处，要查是不是
            // 不一样"；这条是"看起来不一样的两处，其实是一回事"——误把它当成不对称去"对齐"，
            // 会给 `dropped_too_old` 那条路径多加一层完全没必要的"记上次的值"状态。
            let dropped_on_overflow = driver.buffer().dropped_on_overflow();
            if let Some(delta) = overflow_delta_if_grew(dropped_on_overflow, last_dropped_on_overflow) {
                tracing::warn!(
                    dropped_on_overflow,
                    delta,
                    "本地缓冲溢出丢弃了尚未发送的遥测样本（上报跟不上采集，或 manager 长期不可达导致积压）——这些样本永久丢失，不会重试"
                );
                last_dropped_on_overflow = dropped_on_overflow;
            }
            // 🔴 只发【一批】，不循环发完整个缓冲：`SAMPLE_BUFFER_CAPACITY` 允许比
            // `TELEMETRY_MAX_SAMPLES_PER_BATCH` 大（见 mod.rs 两个常量的文档），一次
            // `snapshot()` 可能比一批能发的多。超出的部分留在缓冲里，下一次上报周期
            // 再发——不在一次 tick 里追着发完，理由同计划拉取的退避不能卡住采集：
            // 上报也不该为了"一口气发完积压"而拖慢本该独立推进的采集 tick。
            let snapshot: Vec<_> =
                full_snapshot.into_iter().take(telemetry::TELEMETRY_MAX_SAMPLES_PER_BATCH).collect();
            if !snapshot.is_empty() {
                let collectors = telemetry::collector::known_collectors();
                match mgr.post_telemetry_samples(&runner_token, epoch, &revision, &collectors, &snapshot).await {
                    Ok(Some(resp)) => {
                        upload_backoff.reset();
                        // 🔴 只移除【这一批真的发出去并确认收到】的那部分，不是 drain() 整个
                        // 缓冲——缓冲这时可能还有超出这一批的样本在等下一轮，那些不该被这次
                        // 的确认捎带清空（见 `remove_front()` 与 `SampleBuffer::snapshot()`
                        // 的数据安全顺序说明）。移除多少条这个决定本身见
                        // `samples_to_remove_after_ack` 的文档——恒为整批，即使 `resp` 里
                        // 有 `rejected` 项也一样（rejected 不会重试后自己变好，留着才会
                        // 制造死循环）。
                        driver.buffer().remove_front(samples_to_remove_after_ack(snapshot.len(), &resp));

                        // 🔴 T5 复核⑥⑦附带一条（runner 侧 ack 日志的语义澄清，跟 manager 侧
                        // `runner-telemetry.ts:13-19` 讲的是同一件事，不能只写在那一边）：
                        // `accepted`/`duplicate` 只回答"这份 wire 内容存下了，不用重发"，
                        // **不代表 manager 采信了里面的读数**——manager 收到样本之后会先经过
                        // `normalizeObservation` 规范化，scope 不合法等情况下会把它强制改写成
                        // `unsupported/UNKNOWN_SCOPE`，`value` 被整体丢弃，但这一步发生在
                        // ack 之后，ack 本身只字不提。⇒ 这里的日志只对 `rejected`（存储层面
                        // 真的拒绝了，同身份键内容冲突）告警是对的；**不要把"没看到 rejected
                        // 告警"读成"这批样本的读数都被采信了"**——那是两件不同的事，前者是
                        // 存储结果，后者是规范化结果，runner 这一侧完全看不到后者（ack 里没有
                        // 这个字段，本来就不该有：那会让通道 schema 反过来依赖 registry 内部
                        // 判断，见 `runner-telemetry.ts` 文件头「加信号不改协议」的核心判据）。
                        let rejected = resp
                            .results
                            .iter()
                            .filter(|r| {
                                matches!(
                                    r.outcome,
                                    forge_proto::generated::telemetry_samples_response::TelemetrySamplesResponseResultsItemOutcome::Rejected
                                )
                            })
                            .count();
                        if rejected > 0 {
                            tracing::warn!(rejected, sent = snapshot.len(), "部分遥测样本被 manager 拒绝（同身份键内容冲突，不重试原样本——那是设计好的行为，不是网络问题）");
                        }

                        // plan-not-applied 早期发现：manager 想要的 revision 跟 runner 已应用的
                        // 不一致，说明计划已经变了但 runner 还没拉到——不必等到 30s 计划轮询周期，
                        // 立刻重探测（wire 设计本来就是让这个字段起这个作用）。
                        if resp.desired_collection_revision.as_str() != revision {
                            tracing::info!(
                                applied = revision,
                                desired = resp.desired_collection_revision.as_str(),
                                "manager 期望的计划 revision 与本机已应用的不同，立即重新拉取计划"
                            );
                            next_plan_poll_at = now;
                        }
                    }
                    Ok(None) => {
                        // manager 太旧、没有这条独立 route：遥测整体降级，不是错误——
                        // 缓冲不清空（下次凑不凑得上批次上限自己再决定），也不占用 Backoff。
                        tracing::debug!("manager 没有遥测上报 route（版本较旧），本轮样本留在本地缓冲");
                    }
                    Err(err) => {
                        // 网络失败/5xx/认证失败/STALE_RUNNER_EPOCH 等——样本仍留在缓冲里
                        // （上面没有调用 drain()），下一轮上报会带着它们重试。
                        let wait = upload_backoff.grow_without_wait();
                        tracing::warn!(error = %err, buffered = snapshot.len(), "遥测样本上报失败（视为瞬时，按退避重试，样本仍在本地缓冲，未丢失）");
                        next_upload_at = now + wait;
                    }
                }
            }
        }

        driver.tick(now);
    }
}

async fn handle_cancel_requests(resp: &forge_proto::generated::heartbeat_response::HeartbeatResponse, active_jobs: &ActiveJobs) {
    for job_id in &resp.cancel_job_ids {
        let job_id_str = (**job_id).clone();
        let handle: Option<ActiveJobHandle> = active_jobs.lock().await.get(&job_id_str).cloned();
        match handle {
            Some(h) => {
                h.termination
                    .try_set(crate::exec::timeout::TerminationReason::ManualCancel);
                if h.cancel_dispatched.swap(true, Ordering::SeqCst) {
                    tracing::debug!(
                        job_id = job_id_str,
                        executor = h.executor.kind().as_str(),
                        "取消指令已派发过，跳过重复执行"
                    );
                    continue;
                }
                tracing::info!(
                    job_id = job_id_str,
                    executor = h.executor.kind().as_str(),
                    "收到取消指令，异步转交执行器清理控制句柄"
                );
                // 先同步置位 cancel 标志并广播唤醒，再把可能耗时的 SIGTERM_GRACE/docker kill 交给后台任务，
                // 绝不在 10s 心跳循环中同步 await 取消宽限期。
                h.cancel.store(true, Ordering::SeqCst);
                h.control.notify_cancel();
                tokio::spawn(async move {
                    h.executor.cancel(&h.cancel, &h.control).await;
                });
            }
            None => {
                // 【已知简化，TODO(下一批)】"不认识该 job 仍要回 result{status:canceled} 作为 ack"
                // 依赖启动恢复的孤儿容器扫描，已按范围排除——manager 会持续重发这条 cancelJobIds
                // 直到收到 ack，这里先只记日志，不会造成状态不一致（只是 manager 台账上这个 job
                // 会一直挂着直到人工介入 force-release，这一点已经在完成报告里向 team-lead 说明）。
                tracing::warn!(job_id = job_id_str, "manager 要求取消一个本地不认识的 job（未实现 ack，见完成报告）");
            }
        }
    }

    // 【已知简化】uncertainSince/force-release 等场景下 manager 侧仍会在 activeJobs 对账里
    // 把这个 job 判 RUNNER_RESTARTED/EXECUTION_LOST——那是 manager 侧 reducer.ts 已经实现好的
    // 逻辑（T9），runner 侧不需要额外动作，本函数只处理 cancelJobIds 这一条。
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;

    // ── classify_iroh_background_failure：2026-09-28 reviewer minor #1 落地（Iroh 启动挪
    // 到后台任务）时新增的分类逻辑，三条规则各配一条测试，覆盖 main() 那段注释讲的完整判据。

    /// 反证核心：`Required` 模式 + 未在关停 ⇒ `RequiredFatal`，且必须**主动** cancel 传入的
    /// `shutdown`（唤醒 main() 的关停等待，required 不能等到下一次 SIGTERM 才发现这台
    /// runner 已经废了）。手工验证过撤销修法会让这条测试变红：把 `if mode == IrohMode::Required`
    /// 分支里的 `shutdown.cancel()` 删掉，`assert!(shutdown.is_cancelled())` 会失败
    /// （token 停留在未 cancel 状态）；把整个分类改成"不管什么模式都 NotStarted"，
    /// `matches!(outcome, IrohBackgroundOutcome::RequiredFatal(_))` 会失败。
    #[test]
    fn classify_iroh_background_failure_required_mode_is_fatal_and_triggers_shutdown() {
        let shutdown = tokio_util::sync::CancellationToken::new();
        let outcome = classify_iroh_background_failure(anyhow!("manager 永久拒绝"), &shutdown, IrohMode::Required);

        assert!(matches!(outcome, IrohBackgroundOutcome::RequiredFatal(_)), "required 模式的永久性失败应该分类成 RequiredFatal");
        assert!(shutdown.is_cancelled(), "required fatal 必须主动唤醒 main() 的关停等待，不能等下一次 SIGTERM");
    }

    /// 正对照：`Prefer` 模式 + 未在关停 ⇒ `NotStarted`，且**不**触发 shutdown——prefer 模式
    /// 的永久性失败只是"降级 HTTP-only"，不该把整个进程一起带走。
    #[test]
    fn classify_iroh_background_failure_prefer_mode_is_not_started_and_does_not_trigger_shutdown() {
        let shutdown = tokio_util::sync::CancellationToken::new();
        let outcome = classify_iroh_background_failure(anyhow!("manager 永久拒绝"), &shutdown, IrohMode::Prefer);

        assert!(matches!(outcome, IrohBackgroundOutcome::NotStarted), "prefer 模式的永久性失败应该分类成 NotStarted（降级 HTTP-only）");
        assert!(!shutdown.is_cancelled(), "prefer 模式不该主动触发进程关停");
    }

    /// 反证核心：进程已经在关停（`shutdown` 已经 cancel，比如 SIGTERM 打断了重试）——即使
    /// 是 `Required` 模式也不能被误判成"永久失败"，应该分类成 `NotStarted`（正常关停路径，
    /// 不是这台 runner 废了）。手工验证过撤销修法会让这条测试变红：把
    /// `if shutdown.is_cancelled() { return NotStarted }` 这条早退删掉，`Required` 分支会
    /// 无条件跑到底，`matches!(outcome, IrohBackgroundOutcome::NotStarted)` 会失败
    /// （实际会是 `RequiredFatal`）。
    #[test]
    fn classify_iroh_background_failure_ignores_required_when_already_shutting_down() {
        let shutdown = tokio_util::sync::CancellationToken::new();
        shutdown.cancel(); // 模拟：重试期间 SIGTERM 先到了，`start_iroh_runtime` 因此返回 Err。
        let outcome = classify_iroh_background_failure(anyhow!("收到关停信号，放弃拉 network parameters"), &shutdown, IrohMode::Required);

        let is_required_fatal = matches!(outcome, IrohBackgroundOutcome::RequiredFatal(_));
        assert!(
            matches!(outcome, IrohBackgroundOutcome::NotStarted),
            "已经在正常关停时不该被误判成 required fatal，实际是 RequiredFatal: {is_required_fatal}"
        );
    }

    /// 反证核心（2026-09-28 reviewer blocker）：`iroh_shutdown` 被 cancel（不发送任何真实
    /// OS 信号）必须让 `wait_for_shutdown_signal_or_iroh_fatal` 立刻 resolve——这是
    /// `api::serve_on`（`tokio::spawn(api::serve_on(...))` 那一行）和 main() 自己的关停等待
    /// 现在共用的**同一个**函数，两处各自拿它的一份 `iroh_shutdown.clone()`；测这一个函数
    /// 就等于同时锁住"两处调用点都会响应 required 模式永久性失败"，不会再出现 blocker 报告
    /// 里那种"main() 自己那次 select 能被唤醒、但 `api::serve_on` 传入的是另一次独立
    /// `wait_for_shutdown_signal()`、从没听过 `iroh_shutdown`，导致 `api_handle.await` 永远
    /// 卡住"的分裂状态（根因是当时两处各写了一份 `tokio::select!`，没有共用同一份判断）。
    ///
    /// 手工验证过撤销修法会让这条测试变红：把函数体改回单纯的
    /// `wait_for_shutdown_signal().await`（忽略 `iroh_shutdown` 参数，也就是修复前
    /// `api::serve_on` 那次调用点的实际行为），这里没有任何真实 OS 信号会到达，
    /// `tokio::time::timeout` 会先超时，`.expect(...)` 在 `Err(Elapsed)` 上 panic。
    #[tokio::test]
    async fn wait_for_shutdown_signal_or_iroh_fatal_resolves_when_iroh_shutdown_cancelled_without_any_os_signal() {
        let iroh_shutdown = tokio_util::sync::CancellationToken::new();
        iroh_shutdown.cancel(); // 模拟 required 模式后台任务判定永久性失败后主动 cancel。

        let reason = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            wait_for_shutdown_signal_or_iroh_fatal(iroh_shutdown),
        )
        .await
        .expect("iroh_shutdown 被 cancel 应该让组合 shutdown future 立刻 resolve，不该无限等真实 OS 信号");
        assert_eq!(reason, ShutdownReason::IrohFatal);
    }

    #[tokio::test]
    async fn send_graceful_shutdown_notice_sends_on_os_signal_and_skips_on_iroh_fatal() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口失败");
        let addr = listener.local_addr().expect("读取本地地址失败");
        let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(4);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let _ = tx.send(req).await;
                    let body = r#"{"graceUntil":1797437280000}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });

        let client = mgr::ManagerClient::new(format!("http://{addr}"));

        // 反证：IrohFatal 不应发送 shutting-down 通知，确保故障仍正常按 60s 心跳超时告警
        send_graceful_shutdown_notice_if_signal(&client, "tok", 10, ShutdownReason::IrohFatal).await;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(80), rx.recv()).await.is_err(),
            "IrohFatal 绝对不能发送 shutting-down 通知"
        );

        // 正向：Signal(Sigterm) 应发送 POST /v1/runners/shutting-down
        send_graceful_shutdown_notice_if_signal(
            &client,
            "tok",
            10,
            ShutdownReason::Signal(RunnerShuttingDownRequestReason::Sigterm),
        )
        .await;
        let received = tokio::time::timeout(std::time::Duration::from_millis(500), rx.recv())
            .await
            .expect("OS signal 应发送 shutting-down 请求")
            .expect("应收到请求文本");
        assert!(received.starts_with("POST /v1/runners/shutting-down HTTP/1.1"));
    }

    // ── overflow_delta_if_grew：T5 复核（team-lead 2026-09-10 指出 dropped_on_overflow
    // 的日志级别正当理由已到期）的落地——涨了才响，没涨/持平不响，避免持续溢出刷屏。

    #[test]
    fn overflow_delta_if_grew_数字变大时返回增量() {
        assert_eq!(overflow_delta_if_grew(5, 2), Some(3));
        // 从 0 开始第一次就溢出，也要能报——不是只处理"之前已经有过一次"的情形。
        assert_eq!(overflow_delta_if_grew(1, 0), Some(1));
    }

    #[test]
    fn counterproof_overflow_delta_if_grew_没涨或持平不返回增量() {
        // 持平：跟上次检查相比没有新的溢出，不该重复打同一行日志。
        assert_eq!(overflow_delta_if_grew(5, 5), None, "持平时不该判定为“涨了”");
        assert_eq!(overflow_delta_if_grew(0, 0), None, "从未溢出过，持平于 0，同样不该响");
    }

    /// 端到端还原"持续溢出"这个真实场景：同一个计数连续三次检查，只有真正变化的两次
    /// 应该被判定为"涨了"——这条测试直接对着"每轮都响=刷屏"这个反面教材设计，如果
    /// 把 `>` 改成 `>=`（或者忘了更新 `last`），持平的那一轮也会被误判成"涨了"。
    #[test]
    fn overflow_delta_if_grew_持续溢出场景_只有真正变化的检查点才算涨() {
        let history = [0u64, 3, 3, 3, 7]; // 第 2/3 次检查之间持平（缓冲这几轮没有新溢出）
        let mut last = 0u64;
        let mut fired: Vec<u64> = Vec::new();
        for &current in history.iter().skip(1) {
            if let Some(delta) = overflow_delta_if_grew(current, last) {
                fired.push(delta);
                last = current;
            }
        }
        assert_eq!(fired, vec![3, 4], "只有真正变化的两次检查（0→3、3→7）该响，持平的两次不该响");
    }

    // ── samples_to_remove_after_ack：T5 复核（reviewer 最后一轮 L）——移除多少条这个
    // 决定必须恒为整批，即使 resp 里混着 rejected，否则会重新制造出这一批花最大力气
    // 消掉的"毒批次死循环"（只是换了个触发原因：rejected 的样本卡在缓冲最前面不走）。

    /// 200 且 resp 里含 rejected 项 ⇒ 仍然整批移除——这是要钉住的核心命题（team-lead
    /// 原话）。构造一批 3 条、其中 1 条 rejected，断言返回值仍是 3（sent 的全部），不是
    /// 2（只减掉 rejected 那条）。
    #[test]
    fn samples_to_remove_after_ack_恒为整批_即使resp里有rejected_不重试原样本否则死循环() {
        let resp: forge_proto::generated::telemetry_samples_response::TelemetrySamplesResponse =
            serde_json::from_str(
                r#"{"desiredCollectionRevision":"p1","results":[
                    {"instanceId":"host-cpu-1","definitionId":"cpu.busy_ratio","definitionRevision":1,"collectorEpoch":"e","sampleSeq":1,"outcome":"accepted"},
                    {"instanceId":"host-cpu-2","definitionId":"cpu.busy_ratio","definitionRevision":1,"collectorEpoch":"e","sampleSeq":2,"outcome":"rejected","reason":"sample-too-old"},
                    {"instanceId":"host-cpu-3","definitionId":"cpu.busy_ratio","definitionRevision":1,"collectorEpoch":"e","sampleSeq":3,"outcome":"duplicate"}
                ]}"#,
            )
            .expect("构造测试用 TelemetrySamplesResponse 失败");
        assert_eq!(
            samples_to_remove_after_ack(3, &resp),
            3,
            "rejected 的样本原样重发不会变好，必须跟 accepted/duplicate 一起被移除，否则会一直卡在缓冲最前面（死循环）"
        );
    }

    /// 反证：全部 accepted 时同样是整批（不是巧合地等于"非 rejected 的条数"）——证明
    /// 函数真的是"恒为 sent"，不是碰巧因为上一条测试里 rejected 只有 1 条而算对了。
    #[test]
    fn counterproof_samples_to_remove_after_ack_全部accepted时同样是整批() {
        let resp: forge_proto::generated::telemetry_samples_response::TelemetrySamplesResponse =
            serde_json::from_str(
                r#"{"desiredCollectionRevision":"p1","results":[
                    {"instanceId":"host-cpu-1","definitionId":"cpu.busy_ratio","definitionRevision":1,"collectorEpoch":"e","sampleSeq":1,"outcome":"accepted"}
                ]}"#,
            )
            .expect("构造测试用 TelemetrySamplesResponse 失败");
        assert_eq!(samples_to_remove_after_ack(1, &resp), 1);
    }

    /// 【reviewer 对称核对出的真缺口，已修】旧版本对任何非 2xx 都走同一条无限退避 `WARN`
    /// 循环——`409 NAME_TAKEN` 这类结构性错误（同一个 name 重试多少次都还是它）跟"网络抖了
    /// 一下"完全无法区分。这条测试断言的是行为本身，不是日志内容（日志级别用眼睛看，不好
    /// 断言）：假 manager 第一次回 409 NAME_TAKEN，第二次回 200——`register_with_backoff()`
    /// 必须**继续重试**（不能 panic/提前返回/放弃），且最终拿到第二次的成功响应。这正是
    /// "分类之后该干什么"里最容易想岔的一点：分类不是为了放弃或崩溃，是为了让日志说清楚
    /// 而已，重试行为本身不变。
    #[tokio::test]
    async fn register_with_backoff_keeps_retrying_past_permanent_rejection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口失败");
        let addr = listener.local_addr().expect("读取本地地址失败");
        let hits = Arc::new(AtomicUsize::new(0));

        let hits_for_server = hits.clone();
        let server = async move {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.expect("accept 失败");
                read_request_body(&mut socket).await;
                let n = hits_for_server.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    write_response(&mut socket, 409, r#"{"error":"name taken","code":"NAME_TAKEN"}"#).await;
                } else {
                    let body = json!({ "runnerId": "run_test0000000000", "runnerToken": "fgr_test-token" }).to_string();
                    write_response(&mut socket, 200, &body).await;
                }
            }
        };

        let mgr = ManagerClient::new(format!("http://{addr}"));
        let req: RegisterRunnerRequest = serde_json::from_value(json!({
            "name": "test-runner",
            "hostname": "test-host",
            "httpUrl": "http://127.0.0.1:7979",
            "labels": [],
            "maxConcurrent": 1,
            "workspaceRoot": "/srv/forge"
        }))
        .expect("构造测试用 RegisterRunnerRequest 失败");

        let registration = register_with_backoff(&mgr, "test-bootstrap-key", req);

        let resp = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let (_, resp) = tokio::join!(server, registration);
            resp
        })
        .await
        .expect("register_with_backoff() 遇到 409 后应该继续重试并最终成功，不应该卡住或提前放弃");

        assert_eq!((*resp.runner_id).clone(), "run_test0000000000");
        assert_eq!(hits.load(Ordering::SeqCst), 2, "应该先撞上一次 409、再重试一次拿到 200——不多不少两次请求");
    }

    async fn read_request_body(socket: &mut TcpStream) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        let headers_end = loop {
            let n = socket.read(&mut chunk).await.expect("读取请求失败");
            assert!(n > 0, "连接在读完请求头之前被对端关闭");
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let header_text = String::from_utf8_lossy(&buf[..headers_end]).to_string();
        let content_length: usize = header_text
            .lines()
            .find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().to_string()))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut body_read = buf.len() - headers_end;
        while body_read < content_length {
            let n = socket.read(&mut chunk).await.expect("读取请求体失败");
            assert!(n > 0, "连接在读完请求体之前被对端关闭");
            body_read += n;
        }
    }

    async fn write_response(socket: &mut TcpStream, status: u16, body: &str) {
        let status_text = if status == 200 { "OK" } else { "Conflict" };
        let response = format!(
            "HTTP/1.1 {status} {status_text}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = socket.write_all(response.as_bytes()).await;
        let _ = socket.shutdown().await;
    }

    async fn read_request_line_and_drain(socket: &mut TcpStream) -> String {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        let headers_end = loop {
            let n = socket.read(&mut chunk).await.expect("读取请求失败");
            assert!(n > 0, "连接在读完请求头之前被对端关闭");
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let header_text = String::from_utf8_lossy(&buf[..headers_end]).to_string();
        let request_line = header_text.lines().next().unwrap_or_default().to_string();
        let content_length: usize = header_text
            .lines()
            .find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().to_string()))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut body_read = buf.len() - headers_end;
        while body_read < content_length {
            let n = socket.read(&mut chunk).await.expect("读取请求体失败");
            assert!(n > 0, "连接在读完请求体之前被对端关闭");
            body_read += n;
        }
        request_line
    }

    #[test]
    fn fast_empty_poll_backoff_指数退避并在5秒封顶() {
        assert_eq!(fast_empty_poll_backoff(0), None);
        assert_eq!(fast_empty_poll_backoff(1), None);
        assert_eq!(fast_empty_poll_backoff(2), Some(std::time::Duration::from_millis(250)));
        assert_eq!(fast_empty_poll_backoff(3), Some(std::time::Duration::from_millis(500)));
        assert_eq!(fast_empty_poll_backoff(4), Some(std::time::Duration::from_millis(1_000)));
        assert_eq!(fast_empty_poll_backoff(5), Some(std::time::Duration::from_millis(2_000)));
        assert_eq!(fast_empty_poll_backoff(6), Some(std::time::Duration::from_millis(4_000)));
        assert_eq!(fast_empty_poll_backoff(7), Some(std::time::Duration::from_secs(5)));
        assert_eq!(fast_empty_poll_backoff(20), Some(std::time::Duration::from_secs(5)));
    }

    /// 测试专用并发执行器：以 `ExecutorKind::Host` 跑过 `slot_loop -> run_job` 真实链路，
    /// 用 Barrier 强制验证 3 个槽位确实能同时进入 `run()` 并发执行（`poll_gate` 绝不串行化构建）。
    struct FakeConcurrentExecutor {
        in_flight: Arc<AtomicUsize>,
        max_in_flight: Arc<AtomicUsize>,
        completed: Arc<AtomicUsize>,
        barrier: Arc<tokio::sync::Barrier>,
    }

    #[async_trait::async_trait]
    impl Executor for FakeConcurrentExecutor {
        fn kind(&self) -> ExecutorKind {
            ExecutorKind::Host
        }

        async fn preflight(&self) -> anyhow::Result<()> {
            Ok(())
        }

        async fn run(
            &self,
            _request: exec::executor::ExecutionRequest<'_>,
            _log: &mut exec::logs::JobLog<'_>,
            _cancel: Arc<AtomicBool>,
            _control: exec::executor::ExecutionControlRef,
        ) -> std::result::Result<exec::executor::RunOutcome, exec::executor::ExecutionError> {
            let current = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_in_flight.fetch_max(current, Ordering::SeqCst);
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), self.barrier.wait()).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            self.completed.fetch_add(1, Ordering::SeqCst);
            Ok(exec::executor::RunOutcome::Success)
        }

        async fn cancel(&self, cancel: &Arc<AtomicBool>, _control: &exec::executor::ExecutionControlRef) {
            cancel.store(true, Ordering::SeqCst);
        }
    }

    fn make_test_slot_env(mgr: Arc<ManagerClient>, tmp_root: &std::path::Path, executor: Arc<dyn Executor>) -> SlotEnv {
        let workspace_root = tmp_root.join("ws");
        SlotEnv {
            mgr,
            runner_token: Arc::new("fgr_test-token".to_string()),
            runner_id: Arc::new("run_test0000000001".to_string()),
            workspace_root: workspace_root.clone(),
            facts: Arc::new(SlotFacts {
                cpus: "2".into(),
                docker_cpus_arg: None,
                cpuset: "0-1".into(),
                docker_cpuset_arg: None,
                memory_mb: "1024".into(),
                docker_memory_arg: None,
            }),
            active_jobs: new_active_jobs(),
            workspace_store: Arc::new(sync::WorkspaceStore::new(workspace_root.clone())),
            log_broadcast: Arc::new(LogBroadcastRegistry::new()),
            sessions: None,
            max_log_bytes: u64::MAX,
            timeouts: exec::timeout::ExecutionTimeouts::default(),
            proxy_advertise_addr: "127.0.0.1".to_string(),
            owner: ownership::WorkspaceOwner::default(),
            executor,
            artifact_base_store: Arc::new(exec::artifact_base_store::ArtifactBaseStore::with_defaults(&workspace_root)),
            poll_gate: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// T6 核心回归：复刻 manager `longpoll.ts`“同 runner 第 2 个挂起请求立刻把第 1 个踢回 204”语义，
    /// 验证 `max_concurrent = 3` 时：
    /// 1. 空闲 300ms 内总 `GET /v1/runners/jobs/next` 请求数严格 `== 1`（无 204 乒乓风暴）；
    /// 2. 投喂 3 个 job 后 3 个槽位能同时进入 `run()` 并发执行（`max_in_flight == 3`，吞吐零损失）。
    #[tokio::test]
    async fn slot_loop_max_concurrent_3_no_204_pingpong_and_runs_3_jobs_concurrently() {
        use std::collections::VecDeque;

        struct MockLongpollState {
            pending_waiter: Option<tokio::sync::oneshot::Sender<Option<String>>>,
            queued_jobs: VecDeque<String>,
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口失败");
        let addr = listener.local_addr().expect("读取本地地址失败");
        let poll_hits = Arc::new(AtomicUsize::new(0));
        let lp_state = Arc::new(tokio::sync::Mutex::new(MockLongpollState {
            pending_waiter: None,
            queued_jobs: VecDeque::new(),
        }));

        let poll_hits_srv = poll_hits.clone();
        let lp_state_srv = lp_state.clone();
        let server_handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                let poll_hits_conn = poll_hits_srv.clone();
                let lp_state_conn = lp_state_srv.clone();
                tokio::spawn(async move {
                    let req_line = read_request_line_and_drain(&mut socket).await;
                    if req_line.starts_with("GET /v1/runners/jobs/next") {
                        poll_hits_conn.fetch_add(1, Ordering::SeqCst);
                        let (immediate, maybe_rx) = {
                            let mut st = lp_state_conn.lock().await;
                            // 复刻 longpoll.ts：同 runner 新请求到达立刻踢掉旧挂起 waiter（旧请求回 204）
                            if let Some(old_tx) = st.pending_waiter.take() {
                                let _ = old_tx.send(None);
                            }
                            if let Some(job) = st.queued_jobs.pop_front() {
                                (Some(job), None)
                            } else {
                                let (tx, rx) = tokio::sync::oneshot::channel();
                                st.pending_waiter = Some(tx);
                                (None, Some(rx))
                            }
                        };
                        if let Some(job_body) = immediate {
                            write_response(&mut socket, 200, &job_body).await;
                        } else if let Some(rx) = maybe_rx {
                            match rx.await {
                                Ok(Some(job_body)) => write_response(&mut socket, 200, &job_body).await,
                                _ => {
                                    let resp = "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                                    let _ = socket.write_all(resp.as_bytes()).await;
                                    let _ = socket.shutdown().await;
                                }
                            }
                        }
                    } else if req_line.contains("/result") {
                        write_response(&mut socket, 200, r#"{"accepted":true}"#).await;
                    } else {
                        write_response(&mut socket, 200, "{}").await;
                    }
                });
            }
        });

        let tmp_root = std::env::temp_dir().join(format!(
            "forge-runner-poll-gate-{}-{}",
            std::process::id(),
            addr.port()
        ));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let completed = Arc::new(AtomicUsize::new(0));
        let executor = Arc::new(FakeConcurrentExecutor {
            in_flight: in_flight.clone(),
            max_in_flight: max_in_flight.clone(),
            completed: completed.clone(),
            barrier: Arc::new(tokio::sync::Barrier::new(3)),
        });

        let mgr = Arc::new(ManagerClient::new(format!("http://{addr}")));
        let slot_env = make_test_slot_env(mgr, &tmp_root, executor);
        let mut handles = Vec::new();
        for slot in 0..3u32 {
            handles.push(tokio::spawn(slot_loop(slot, slot_env.clone())));
        }

        // 阶段 A：3 个槽位空闲挂起 300ms —— 经 poll_gate 串行化后总领活请求数必须精确为 1
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(
            poll_hits.load(Ordering::SeqCst),
            1,
            "max_concurrent=3 空闲 300ms 内只应有 1 条在飞 jobs/next 请求（若无 poll_gate 会互相踢成 204 打出 >200 次）"
        );

        // 阶段 B：投喂 3 个 job，验证 3 个槽位能真正并发领活并同时运行
        {
            let mut st = lp_state.lock().await;
            for idx in 1..=3u32 {
                let job_ws = tmp_root.join(format!("job_ws_{idx}"));
                let spec_json = json!({
                    "jobId": format!("job_pollgate0000{idx}"),
                    "executionId": format!("exe_pollgate0000{idx}"),
                    "jobSecret": "test-secret",
                    "projectId": format!("prj_pollgate0000{idx}"),
                    "project": format!("forge-runner-unittest/poll-gate-{idx}"),
                    "workspace": job_ws.to_string_lossy(),
                    "reservationId": format!("rsv_pollgate0000{idx}"),
                    "image": { "source": "registry", "image": "unused", "tag": "unused" },
                    "command": ["true"],
                    "artifacts": [],
                    "mounts": [],
                    "dockerArgs": {},
                    "env": {},
                    "limits": { "maxArtifactBytes": 1_000_000 }
                })
                .to_string();
                st.queued_jobs.push_back(spec_json);
            }
            if let Some(waiter) = st.pending_waiter.take()
                && let Some(first_job) = st.queued_jobs.pop_front()
            {
                let _ = waiter.send(Some(first_job));
            }
        }

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while completed.load(Ordering::SeqCst) < 3 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(completed.load(Ordering::SeqCst), 3, "3 个槽位应全部领到并完成各自 job");
        assert_eq!(max_in_flight.load(Ordering::SeqCst), 3, "3 个槽位应同时并发运行（poll_gate 不得包住 run_job）");

        for h in handles {
            h.abort();
        }
        server_handle.abort();
        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    /// 纵深兜底验证：即便对端异常持续在 <200ms 内瞬时回 204，`slot_loop` 也必须通过
    /// `fast_empty_streak` 退避压制请求频率，绝不退化成 0ms 紧循环。
    #[tokio::test]
    async fn slot_loop_fast_204_storm_is_throttled_by_fast_empty_streak() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口失败");
        let addr = listener.local_addr().expect("读取本地地址失败");
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let server_handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                let hits_conn = hits_srv.clone();
                tokio::spawn(async move {
                    let _ = read_request_line_and_drain(&mut socket).await;
                    hits_conn.fetch_add(1, Ordering::SeqCst);
                    let resp = "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });

        let tmp_root = std::env::temp_dir().join(format!(
            "forge-runner-fast204-{}-{}",
            std::process::id(),
            addr.port()
        ));
        let executor = Arc::new(FakeConcurrentExecutor {
            in_flight: Arc::new(AtomicUsize::new(0)),
            max_in_flight: Arc::new(AtomicUsize::new(0)),
            completed: Arc::new(AtomicUsize::new(0)),
            barrier: Arc::new(tokio::sync::Barrier::new(1)),
        });
        let mgr = Arc::new(ManagerClient::new(format!("http://{addr}")));
        let slot_env = make_test_slot_env(mgr, &tmp_root, executor);
        let handle = tokio::spawn(slot_loop(0, slot_env));

        tokio::time::sleep(std::time::Duration::from_millis(350)).await;
        handle.abort();
        server_handle.abort();
        let _ = std::fs::remove_dir_all(&tmp_root);

        let count = hits.load(Ordering::SeqCst);
        // 第 1 次 0ms + 第 2 次 250ms + 第 3 次 500ms ⇒ 350ms 内最多 4 次（无退避会狂打数百次）
        assert!((2..=4).contains(&count), "持续瞬时 204 在 350ms 内应被退避压制在 2..=4 次，实际 {count}");
    }

    /// Bug 2a 回归：对同一 `job_id` 连续两次调用 `handle_cancel_requests`：
    /// 1. 绝不在心跳循环里同步 await 慢速 `executor.cancel`（模拟 5s SIGTERM_GRACE），两次调用总耗时 < 200ms；
    /// 2. 通过 `cancel_dispatched` 去重，`executor.cancel` 仅实际执行一次。
    #[tokio::test]
    async fn handle_cancel_requests_dispatches_async_once_without_blocking_heartbeat() {
        struct SlowCancelExecutor {
            cancel_calls: Arc<AtomicUsize>,
            cancel_started: Arc<tokio::sync::Notify>,
        }

        #[async_trait::async_trait]
        impl Executor for SlowCancelExecutor {
            fn kind(&self) -> ExecutorKind {
                ExecutorKind::Host
            }

            async fn preflight(&self) -> anyhow::Result<()> {
                Ok(())
            }

            async fn run(
                &self,
                _request: exec::executor::ExecutionRequest<'_>,
                _log: &mut exec::logs::JobLog<'_>,
                _cancel: Arc<AtomicBool>,
                _control: exec::executor::ExecutionControlRef,
            ) -> std::result::Result<exec::executor::RunOutcome, exec::executor::ExecutionError> {
                Ok(exec::executor::RunOutcome::Canceled)
            }

            async fn cancel(&self, cancel: &Arc<AtomicBool>, control: &exec::executor::ExecutionControlRef) {
                cancel.store(true, Ordering::SeqCst);
                control.notify_cancel();
                self.cancel_calls.fetch_add(1, Ordering::SeqCst);
                self.cancel_started.notify_one();
                // 模拟长达 5 秒的 SIGTERM_GRACE 宽限期
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            }
        }

        let cancel_calls = Arc::new(AtomicUsize::new(0));
        let cancel_started = Arc::new(tokio::sync::Notify::new());
        let executor: Arc<dyn Executor> = Arc::new(SlowCancelExecutor {
            cancel_calls: Arc::clone(&cancel_calls),
            cancel_started: Arc::clone(&cancel_started),
        });

        let active_jobs = new_active_jobs();
        let job_id = "job_canceldedup001".to_string();
        let handle = ActiveJobHandle {
            execution_id: "exe_canceldedup001".to_string(),
            phase: Arc::new(tokio::sync::Mutex::new(ActivePhase::Running)),
            cancel: Arc::new(AtomicBool::new(false)),
            cancel_dispatched: Arc::new(AtomicBool::new(false)),
            termination: Arc::new(exec::timeout::TerminationLatch::new()),
            control: exec::executor::new_execution_control(),
            executor,
            started_at_ms: exec::now_millis(),
        };
        active_jobs.lock().await.insert(job_id.clone(), handle.clone());

        let resp: forge_proto::generated::heartbeat_response::HeartbeatResponse = serde_json::from_value(json!({
            "cancelJobIds": [job_id],
            "reclaimWanted": false,
            "reclaimTargets": [],
            "activeReservations": []
        }))
        .expect("构造测试用 HeartbeatResponse 失败");

        let started = std::time::Instant::now();
        handle_cancel_requests(&resp, &active_jobs).await;
        handle_cancel_requests(&resp, &active_jobs).await;
        let elapsed = started.elapsed();

        assert!(
            elapsed < std::time::Duration::from_millis(200),
            "handle_cancel_requests 必须异步派发并立即返回（不得阻塞等待 5s 取消宽限），实际: {elapsed:?}"
        );
        assert!(handle.cancel.load(Ordering::SeqCst), "cancel 标志应已同步置位");
        assert_eq!(
            handle.termination.get(),
            exec::timeout::TerminationReason::ManualCancel,
            "termination latch 应锁存为 ManualCancel"
        );

        tokio::time::timeout(std::time::Duration::from_secs(1), cancel_started.notified())
            .await
            .expect("后台异步 cancel 任务应在 1s 内启动");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            cancel_calls.load(Ordering::SeqCst),
            1,
            "连续两次对同一 job_id 调用 handle_cancel_requests，executor.cancel 必须只执行 1 次"
        );
    }

    /// Bug 2a 回归：后台磁盘回收具备单槽并发保护，且 RAII 守卫在任务 panic 时必定复位 `in_flight` 标记。
    #[tokio::test]
    async fn reclaim_async_single_slot_guard_prevents_overlap_and_resets_on_panic() {
        let in_flight = Arc::new(AtomicBool::new(false));
        let tmp_root = std::env::temp_dir().join(format!("forge-runner-reclaim-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_root);
        let store = Arc::new(sync::WorkspaceStore::new(tmp_root.clone()));
        let git_repos = Arc::new(gitbase::GitRepoStore::new(tmp_root.clone()));
        let mgr = Arc::new(ManagerClient::new("http://127.0.0.1:9"));
        let token = Arc::new("fgr_test-token".to_string());

        // 模拟已有任务持槽：再次调用必须直接跳过并返回 false。
        in_flight.store(true, Ordering::SeqCst);
        let dispatched = dispatch_reclaim_targets_async(
            &in_flight,
            vec![("prj_reclaim000001".to_string(), "proj".to_string(), "wst_a".to_string())],
            &store,
            &git_repos,
            &mgr,
            &token,
        );
        assert!(!dispatched, "已有后台回收任务在飞时不得并发启动第二个");

        // 模拟持槽任务发生 panic：RAII AtomicFlagResetGuard 必须在 unwind 时复位标志。
        in_flight.store(false, Ordering::SeqCst);
        assert!(in_flight.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok());
        let guard = AtomicFlagResetGuard { flag: Arc::clone(&in_flight) };
        let panic_task = tokio::spawn(async move {
            let _g = guard;
            panic!("模拟后台回收任务异常 panic");
        });
        assert!(panic_task.await.is_err(), "子任务应按预期 panic");
        assert!(
            !in_flight.load(Ordering::Acquire),
            "后台任务 panic 后 AtomicFlagResetGuard 必须将 in_flight 复位为 false"
        );

        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    /// Bug 2b 真根因回归（对应 runner-mac-2 `job_wCK5X1aFtETT` 事故）：
    /// 第 1 条 job 在执行期发生 panic 时，`slot_loop` 必须隔离该 panic 并完成 4 项收尾：
    /// 1. 槽位 task 不死，能继续领取并正常完成第 2 条 job；
    /// 2. 第 1 条 job 的僵尸条目已从 `active_jobs` 清除；
    /// 3. 第 1 条 job 的 `executor.cancel` 被触发以清理残留进程组/容器；
    /// 4. 第 1 条 job 持有的本地 workspace reservation 已被释放，且未伪造上报第 1 条 job 的普通 `failed` 结果。
    #[tokio::test]
    async fn slot_loop_isolates_job_panic_cleans_zombie_and_processes_next_job() {
        use std::collections::VecDeque;

        struct PanicFirstThenSucceedExecutor {
            panic_job_id: String,
            cancel_calls: Arc<AtomicUsize>,
            succeeded_jobs: Arc<tokio::sync::Mutex<Vec<String>>>,
        }

        #[async_trait::async_trait]
        impl Executor for PanicFirstThenSucceedExecutor {
            fn kind(&self) -> ExecutorKind {
                ExecutorKind::Host
            }

            async fn preflight(&self) -> anyhow::Result<()> {
                Ok(())
            }

            async fn run(
                &self,
                request: exec::executor::ExecutionRequest<'_>,
                _log: &mut exec::logs::JobLog<'_>,
                _cancel: Arc<AtomicBool>,
                _control: exec::executor::ExecutionControlRef,
            ) -> std::result::Result<exec::executor::RunOutcome, exec::executor::ExecutionError> {
                let exec::executor::ExecutionRequest::DockerV1(req) = request else {
                    return Ok(exec::executor::RunOutcome::Failed("unexpected".into()));
                };
                if req.job_id == self.panic_job_id {
                    panic!("模拟满盘或未预期运行时 panic");
                }
                self.succeeded_jobs.lock().await.push(req.job_id.to_string());
                Ok(exec::executor::RunOutcome::Success)
            }

            async fn cancel(&self, cancel: &Arc<AtomicBool>, control: &exec::executor::ExecutionControlRef) {
                cancel.store(true, Ordering::SeqCst);
                control.notify_cancel();
                self.cancel_calls.fetch_add(1, Ordering::SeqCst);
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口失败");
        let addr = listener.local_addr().expect("读取本地地址失败");
        let tmp_root = std::env::temp_dir().join(format!(
            "forge-runner-slot-panic-{}-{}",
            std::process::id(),
            addr.port()
        ));
        let _ = std::fs::remove_dir_all(&tmp_root);

        let panic_job_id = "job_panicfirst0001".to_string();
        let next_job_id = "job_nexthealthy002".to_string();
        let ws1 = tmp_root.join("job_ws_1");
        let ws2 = tmp_root.join("job_ws_2");

        let make_spec = |job_id: &str, exe_id: &str, rsv_id: &str, ws_path: &std::path::Path, tag: &str| {
            json!({
                "jobId": job_id,
                "executionId": exe_id,
                "jobSecret": "test-secret",
                "projectId": "prj_slotpanic00001",
                "project": "forge-runner-unittest/slot-panic",
                "workspaceTag": tag,
                "workspace": ws_path.to_string_lossy(),
                "reservationId": rsv_id,
                "image": { "source": "registry", "image": "unused", "tag": "unused" },
                "command": ["true"],
                "artifacts": [],
                "mounts": [],
                "dockerArgs": {},
                "env": {},
                "limits": { "maxArtifactBytes": 1_000_000 }
            })
            .to_string()
        };

        let queued = Arc::new(tokio::sync::Mutex::new(VecDeque::from([
            make_spec(&panic_job_id, "exe_panicfirst0001", "rsv_panicfirst0001", &ws1, "wst_panic1"),
            make_spec(&next_job_id, "exe_nexthealthy002", "rsv_nexthealthy002", &ws2, "wst_panic2"),
        ])));
        let reported_result_paths = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));

        let queued_srv = Arc::clone(&queued);
        let reported_srv = Arc::clone(&reported_result_paths);
        let server_handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                let queued_conn = Arc::clone(&queued_srv);
                let reported_conn = Arc::clone(&reported_srv);
                tokio::spawn(async move {
                    let req_line = read_request_line_and_drain(&mut socket).await;
                    if req_line.starts_with("GET /v1/runners/jobs/next") {
                        let maybe_job = queued_conn.lock().await.pop_front();
                        if let Some(body) = maybe_job {
                            write_response(&mut socket, 200, &body).await;
                        } else {
                            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                            let resp = "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                            let _ = socket.write_all(resp.as_bytes()).await;
                            let _ = socket.shutdown().await;
                        }
                    } else if req_line.contains("/result") {
                        reported_conn.lock().await.push(req_line);
                        write_response(&mut socket, 200, r#"{"accepted":true}"#).await;
                    } else {
                        write_response(&mut socket, 200, "{}").await;
                    }
                });
            }
        });

        let cancel_calls = Arc::new(AtomicUsize::new(0));
        let succeeded_jobs = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let executor = Arc::new(PanicFirstThenSucceedExecutor {
            panic_job_id: panic_job_id.clone(),
            cancel_calls: Arc::clone(&cancel_calls),
            succeeded_jobs: Arc::clone(&succeeded_jobs),
        });

        let mgr = Arc::new(ManagerClient::new(format!("http://{addr}")));
        let slot_env = make_test_slot_env(mgr, &tmp_root, executor);

        // 为第 1 条 job 预置本地 workspace.json reservation，验证 panic 收尾会将其释放。
        let ws_key_1 = sync::WsKey {
            project_id: "prj_slotpanic00001".to_string(),
            project: "forge-runner-unittest/slot-panic".to_string(),
            workspace_tag: Some("wst_panic1".to_string()),
        };
        let ws_handle_1 = slot_env.workspace_store.get_or_create(ws_key_1).await;
        tokio::fs::create_dir_all(&ws_handle_1.dir).await.unwrap();
        let meta_1 = sync::WorkspaceMeta {
            sync_rules_hash: Some("sha256:test".to_string()),
            exclude: vec![],
            reservation: Some(sync::Reservation {
                reservation_id: "rsv_panicfirst0001".to_string(),
                job_id: panic_job_id.clone(),
                manifest_version: 1,
                expires_at_ms: 9_999_999_999_999,
            }),
            pending_sync_steps: Vec::new(),
            pending_sync_steps_truncated: false,
            ..Default::default()
        };
        meta_1.store(&ws_handle_1.dir, &slot_env.owner).await.unwrap();

        let active_jobs = slot_env.active_jobs.clone();
        let slot_handle = tokio::spawn(slot_loop(0, slot_env));

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            let done_second = reported_result_paths
                .lock()
                .await
                .iter()
                .any(|p| p.contains(&next_job_id));
            if done_second && cancel_calls.load(Ordering::SeqCst) >= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        // ① 槽位 task 仍然存活且已正常完成第 2 条 job
        assert!(!slot_handle.is_finished(), "单条 job panic 绝不能杀死 slot_loop");
        assert_eq!(
            *succeeded_jobs.lock().await,
            vec![next_job_id.clone()],
            "第 1 条 job panic 后，槽位必须继续领取并完成第 2 条 job"
        );

        // ② active_jobs 中不得残留第 1 条僵尸 job
        assert!(
            !active_jobs.lock().await.contains_key(&panic_job_id),
            "panic 隔离收尾后，active_jobs 中不得残留僵尸 job"
        );

        // ③ executor.cancel 必须被触发以清理残留执行体
        assert_eq!(
            cancel_calls.load(Ordering::SeqCst),
            1,
            "panic 隔离收尾必须触发 1 次 executor.cancel"
        );

        // ④ 本地 workspace reservation 必须已释放，且刻意未为 panic job 上报普通 failed 结果
        let loaded_meta_1 = sync::WorkspaceMeta::load(&ws_handle_1.dir).await.unwrap();
        assert!(
            loaded_meta_1.reservation.is_none(),
            "panic 隔离收尾必须释放该 job 持有的本地 workspace reservation"
        );
        let results = reported_result_paths.lock().await;
        assert!(
            !results.iter().any(|p| p.contains(&panic_job_id)),
            "panic job 应由心跳对账收口为 EXECUTION_LOST，不得伪造上报普通 result: {results:?}"
        );
        assert!(
            results.iter().any(|p| p.contains(&next_job_id)),
            "第 2 条正常 job 必须成功上报 result: {results:?}"
        );

        slot_handle.abort();
        server_handle.abort();
        let _ = std::fs::remove_dir_all(&tmp_root);
    }
}
