//! 执行引擎：一次 JobSpec 从领到到上报结果的完整流程（docs/runner/03-任务执行.md「领活循环」
//! 状态图的 Preparing → Running → Collecting → Reporting 四段，这里是它们的直接落地）。

pub mod artifact_base_store;
pub mod artifact_codec;
pub mod artifact_manifest;
pub mod artifacts;
pub mod container;
pub mod docker;
// Docker Engine API 客户端（unix socket 直连）。多步 task 的计划执行路径用它而不是 CLI，
// 因为"infra 失败"与"步骤失败"在 CLI 退出码上同形、只有 API 能区分（32 号 §4.3.2）。
pub mod docker_api;
// 多步 task 的计划执行引擎（32 号 §二 方案 A）。与 docker.rs 的旧单发路径**并存**：
// 不带 executionPlan 的 JobSpec 一行不改地走旧路径。
// 【#13 第 3 条已接线】`run_one` 里按 `spec.execution_plan.is_some()` 分流走 `run_planned_job`，
// 所以这里不再需要 `#![allow(dead_code)]`（接线落地即删，见本文件头对 `pause_program` 的说明）。
pub mod docker_plan;
// forge-pause 的安装（DooD 路径约束）与 D2 启动自检。三者都已接线：
// `locate`/`install` 由计划路径（`execute_plan`）调用，`prepare_for_execution_plan`
// （含 `self_check`）由 main.rs 在注册前调用以决定是否宣称 `job.execution-plan.v1`。
pub mod pause_program;
pub mod shim_program;
// 构建容器的启动恢复（32 号 §五）：按 `forge.runner` 标签枚举本 runner 名下的容器并清理，
// 与本地在飞记录对账。**不自动重放任何业务步骤**——只清容器、不碰 job。
pub mod recovery;
pub mod executor;
pub mod host;
pub mod log_reader;
pub mod log_reclaim;
pub mod logs;
pub mod macos_native;
// native v2 产物 manifest 收集：execution-scoped staging → 同源产物清单（协议 DTO）。
// 与 v1 的 artifact_manifest（下载清单落盘）无关，见该模块文件头。
pub mod native_artifact;
// native 产物叶子清单落盘：目录产物的单文件下载端点凭它把 relativePath 解析成"runner 自己
// 记下的那个绝对路径"，因此它既是鉴权信息的存放处，也是越界防护的查找表（见该模块文件头）。
pub mod native_artifact_store;
// native v2 adapter 已有合同测试，但必须等待 broker capability/ledger 才能从主路径调用。
#[allow(dead_code)]
pub mod native_plan;
pub mod pending_result;
pub mod sync_snapshot;
pub mod timeout;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use executor::{ExecutionControl, ExecutionControlRef, Executor, ExecutorKind};
use std::time::Instant;

use anyhow::Result;
use forge_proto::generated::job_spec::JobSpec;
use forge_proto::generated::post_job_result_request::{PostJobResultRequest, PostJobResultRequestErrorCode};
use forge_proto::generated::post_job_status_response::PostJobStatusResponse;
use tokio::sync::Mutex;

use crate::mgr::{ActivePhase, ManagerClient, RunnerReportStatus, client::job_result_status_from_str};
use crate::network::session::SessionRegistry;
use crate::sync::{WorkspaceStore, WsKey};
use container::{SlotFacts, parse_container_user, verify_workspace_writable};
use docker_plan::PlanOutcome;
use executor::{DockerExecutionRequest, ExecutionRequest, RunOutcome};
use logs::JobLog;
use pause_program::PAUSE_BIN_ENV;
use timeout::{ExecutionTimeouts, TerminationLatch, format_timeout_reason};

/// 心跳循环需要读的"这台 runner 上现在有什么在跑"——与 exec 引擎共享同一份，
/// 不是心跳自己维护一份影子状态（避免两份账不一致）。`GET /healthz` 的 `activeExecutions`
/// 复用同一份（`api/healthz.rs`），所以两个消费方都要求的字段（`started_at`）在这里就是
/// 权威来源，不是各自维护一份。
#[derive(Clone)]
pub struct ActiveJobHandle {
    pub execution_id: String,
    pub phase: Arc<Mutex<ActivePhase>>,
    pub cancel: Arc<AtomicBool>,
    /// 取消派发去重标记：确保同一 job 仅派发一次异步 `executor.cancel`，
    /// 防止心跳周期内反复下发 `cancelJobIds` 重复阻塞或重复触发 `SIGTERM_GRACE`。
    pub cancel_dispatched: Arc<AtomicBool>,
    pub termination: Arc<timeout::TerminationLatch>,
    /// 当前执行实体的控制句柄。Docker 保存 container name，native 保存 atomically-created
    /// process group；心跳取消必须通过它转发给已选择的 Executor，不能把“jobId→docker kill”
    /// 硬编码在控制平面。
    pub control: ExecutionControlRef,
    /// 创建此 execution 的实现。heartbeat 取消必须调用同一实现，避免 Docker v1 的取消逻辑
    /// 误作用于 native pgid 或反向错误。
    pub executor: Arc<dyn Executor>,
    /// unix epoch 毫秒——`RunnerHealthz.activeExecutions[].startedAt` 是协议要求的字段
    /// （schema/RunnerHealthz.json），不是"顺手加的调试信息"。
    pub started_at_ms: u64,
}

pub type ActiveJobs = Arc<Mutex<HashMap<String, ActiveJobHandle>>>;

pub fn new_active_jobs() -> ActiveJobs {
    Arc::new(Mutex::new(HashMap::new()))
}

pub fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("系统时钟早于 UNIX epoch")
        .as_millis() as u64
}

/// 一个槽位循环执行一个 job 所需的"环境"——mgr 客户端、身份、目录、槽位资源事实。
/// 单独打包成一个结构体，纯粹是为了不让 run_job/run_one 的参数表超过 clippy 的 7 个上限；
/// 内容跟 slot_loop() 里的一样，只是换个传递方式。
#[derive(Clone)]
pub struct ExecEnv<'a> {
    pub mgr: &'a ManagerClient,
    pub runner_token: &'a str,
    /// 本 runner 的身份（`runner-state.json` 里的 runnerId），只用于给构建容器打
    /// `forge.runner` 标签——32 号 §五 的启动恢复靠这个标签枚举"本 runner 名下的容器"。
    pub runner_id: &'a str,
    pub workspace_root: &'a Path,
    pub log_dir: &'a Path,
    pub facts: &'a SlotFacts,
    pub max_artifact_bytes: u64,
    /// #62：单个 job 日志文件落盘的字节上限，来自 `RunnerConfig.limits.max_log_bytes`——
    /// runner 机器级安全阀（防失控构建写满磁盘），不是 manager policy 下发的（这点跟
    /// `max_artifact_bytes` 不同，后者来自 `spec.limits`，见上面字段注释和 main.rs 的
    /// 调用点）。
    pub max_log_bytes: u64,
    /// 单次构建执行的硬运行超时与无输出空闲超时，来自 `RunnerConfig.limits`。
    pub timeouts: ExecutionTimeouts,
    /// `build_locked` 的唯一写者来源——`run_one` 领到这个 job 后立刻用它 `get_or_create`
    /// 出这个 job 对应的 `Arc<Workspace>` 并 `lock_for_build()`（见 sync/mod.rs）。
    pub workspace_store: &'a WorkspaceStore,
    /// 日志 SSE（`GET /v1/jobs/:id/logs`）——跟 `api::AppState::log_broadcast` 是同一个
    /// `Arc` 实例，`run_one` 用它给这次执行的 `JobLog` 注册 broadcast 通道（见
    /// `exec/logs.rs::LogBroadcastRegistry`）。
    pub log_broadcast: &'a logs::LogBroadcastRegistry,
    /// D 档 T23：Iroh session registry——`None` = Iroh 未启用（Disabled 或 prefer 降级），
    /// 构建代理不起（proxy.tcp 不可用）；`Some` = 试 Iroh `proxy.tcp`（13-04 §14.3）。
    pub sessions: Option<&'a SessionRegistry>,
    /// 构建容器连 runner 本地代理的地址（`config.runner.proxy_advertise_addr`，默认
    /// host.docker.internal、集成测试覆盖成 runner 容器地址）——见 config.rs 该字段注释。
    pub proxy_advertise_addr: &'a str,
    /// workspace 属主（2026-08-28 生产缺陷修复）：run_one 建 workspace 目录时按它 chown。
    /// `None/None`（runner.toml 未配）= no-op。
    pub owner: crate::ownership::WorkspaceOwner,
    /// 当前 runner 选择的执行器。Docker v1 在生产主路径保持不变；native 只有 v2 adapter
    /// 完整接入后才会被构造，不能借此接受既有 JobSpec。
    pub executor: Arc<dyn Executor>,
    /// 产物差量基线池（`zstd-patch` 用）：构建成功后 best-effort 同分区 hardlink 归档未压缩 `.tar`。
    pub artifact_base_store: Arc<artifact_base_store::ArtifactBaseStore>,
}

/// 本地正向代理 runtime（T23，13-04 §14.3）：Iroh `proxy.tcp`，封装 shutdown。
/// （T29 退役了 legacy WS relay，只剩 Iroh 一种。）
///
/// 🔴 **生命周期是 RAII 的——`Drop` 一定 abort 后台任务。** 此前只有 `run_one` 结尾那一处
/// 显式 `shutdown()`，于是"relay 已经起来、之后某次上报才被判 stale"那条提前返回
/// （`let Some(outcome) = dispatched else { return None }`）会把代理任务**静默**留在后台：
/// 它跑在一个再也没人引用的 join handle 上，直到进程退出，而日志/计数/心跳全都看不出异常。
/// （`relay_session` 创建之后只有这一处提前 return——恰恰是唯一不经过结尾 `shutdown()` 的出口。）
/// 靠"每个出口都记得调一次 shutdown"是不可维护的：`Drop` 覆盖**所有**出口，
/// 包括 `?` 传播与 panic/unwind。
enum ProxyRuntime {
    Iroh(tokio::task::JoinHandle<()>),
}

impl ProxyRuntime {
    /// 显式收口（正常路径调用）。与 `Drop` 做的是同一件事，重复调用无副作用。
    /// 取 `&self` 而不是 `self`：本类型实现了 `Drop`，按值 match 会因为"不能从 Drop 类型里
    /// 移动字段"直接编译不过——这正是让"忘记收口"变成编译期问题的同一个约束。
    async fn shutdown(&self) {
        match self {
            Self::Iroh(task) => task.abort(),
        }
    }
}

impl Drop for ProxyRuntime {
    fn drop(&mut self) {
        match self {
            Self::Iroh(task) => task.abort(),
        }
    }
}

/// 一次完整的 Preparing → Running → Collecting → Reporting。
/// 不返回 Result——任何阶段的失败都要落进 result 上报给 manager，而不是让调用方决定怎么办；
/// 唯一的例外是"上报本身失败"，那由 `report_result_until_accepted` 内部无限重试兜底。
pub async fn run_job(env: ExecEnv<'_>, spec: JobSpec, active: ActiveJobs) {
    let job_id = (*spec.job_id).clone();
    let execution_id = (*spec.execution_id).clone();

    let handle = ActiveJobHandle {
        execution_id: execution_id.clone(),
        phase: Arc::new(Mutex::new(ActivePhase::ImageBuild)),
        cancel: Arc::new(AtomicBool::new(false)),
        cancel_dispatched: Arc::new(AtomicBool::new(false)),
        termination: Arc::new(TerminationLatch::new()),
        control: executor::new_execution_control(),
        executor: Arc::clone(&env.executor),
        started_at_ms: now_millis(),
    };
    active.lock().await.insert(job_id.clone(), handle.clone());

    let Some(outcome) = run_one(&env, &spec, &handle).await else {
        // 【本次修的那半】run_one 返回 None 表示某次 status 上报收到了 `{stale:true}`——
        // manager 已经明确 fence 了这次执行，docs/runner/03 的原文是"立即放弃该 job……
        // 不重试上报、释放槽位继续 poll"：check_stale 已经打过日志，这里同步清理内容 hash、
        // 摘除活跃槽位并立即释放该 job 持有的 workspace reservation（与正常终态路径对齐，
        // 不必等 10s 心跳对账才腾出 workspace），刻意不落 pending_result、不调 report_result_until_accepted。
        invalidate_manifest_content_hashes(&env, &spec).await;
        active.lock().await.remove(&job_id);
        env.workspace_store.release_reservation_for_job(&job_id).await;
        return;
    };

    let is_succeeded = outcome.status == "succeeded";
    let manifest_opt = if is_succeeded {
        Some(artifact_manifest::ArtifactManifest {
            job_secret: (*spec.job_secret).clone(),
            project_id: (*spec.project_id).clone(),
            workspace: (*spec.workspace).clone(),
            artifacts: outcome
                .artifacts
                .iter()
                .map(|a| artifact_manifest::ArtifactManifestItem {
                    name: (*a.name).clone(),
                    relative_path: (*a.relative_path).clone(),
                    size: a.size,
                    sha256: Some((*a.sha256).clone()),
                })
                .collect(),
        })
    } else {
        None
    };

    let (mgr, runner_token) = (env.mgr, env.runner_token);
    let req = outcome.into_request();

    // 五个独立落盘/失效任务互不重叠：并行 tokio::join! 执行，减少终态上报前的串行磁盘等待。
    let ((), manifest_res, (), (), pending_res) = tokio::join!(
        invalidate_manifest_content_hashes(&env, &spec),
        async {
            if let Some(ref manifest) = manifest_opt {
                artifact_manifest::persist(env.log_dir, &job_id, manifest).await
            } else {
                Ok(())
            }
        },
        async {
            if let Some(ref manifest) = manifest_opt {
                record_artifact_bases(Arc::clone(&env.artifact_base_store), manifest, &job_id).await;
            }
        },
        async {
            if is_succeeded {
                crate::sync::pods_cache::publish_after_success(env.workspace_store, &spec, true).await;
            }
        },
        pending_result::persist(env.log_dir, &job_id, &req),
    );

    if let Err(err) = manifest_res {
        // 非致命：产物文件本身还在磁盘上，构建结果照常上报——只是这次的下载端点会在
        // 找这份清单时扑空（`load()` 返回 `Ok(None)`），CLI 侧 `pull` 会收到
        // `404 ARTIFACT_GONE`，不是数据丢失，是"清单没能落盘"这一件独立的事。
        tracing::error!(job_id, error = %err, "落盘产物清单失败，GET /jobs/:id/artifacts/:index 将找不到这次构建的产物（构建结果本身不受影响，仍然正常上报）");
    }
    if let Err(err) = pending_res {
        tracing::error!(job_id, error = %err, "落盘 pending result 失败，仍尝试直接上报（这次上报期间如果进程重启，将无法自动续传）");
    }

    let response = mgr.report_result_until_accepted(runner_token, &job_id, req).await;

    // 【team-lead 指出的真 bug，独立于 WAL 事故】这条必须等 report_result_until_accepted
    // 拿到确定结果（accepted 或 manager 4xx 永久拒绝，函数返回即代表两者之一）之后再摘——
    // 挪早了会有一段"结果还在重试上报、但 activeJobs 心跳已经不再带这个 job_id"的窗口：
    // 心跳是独立 10s 定时器，协议又是全量同步 activeReservations，窗口期内的下一次心跳
    // 不会带上这个 job_id，manager 侧对账会把它误判成 EXECUTION_LOST——上报明明还在重试，
    // reservation 却已经被判死。摘早/摘晚只差这一行的位置，但语义天差地别。
    active.lock().await.remove(&job_id);
    pending_result::remove(env.log_dir, &job_id).await;

    // 结果已被 manager 收下 ⇒ 这条 reservation 在 manager 眼里已经不存在了，立刻在本地也清掉。
    // 位置必须在 `report_result_until_accepted` 之后、跟摘槽位同一时机：manager 正是在收下
    // 终态的那一刻把排队中的下一个 job 提升成 leased 并放客户端过来同步，如果这里还要等下一轮
    // 心跳对账（10s）才清预留，那个客户端会稳定撞上 409 WORKSPACE_RESERVED 并**直接失败**。
    // 详见 `WorkspaceStore::release_reservation_for_job` 的文档注释（含 #38 打满实测数据）。
    env.workspace_store.release_reservation_for_job(&job_id).await;

    // #92：构建结束后上报 workspace 台账（非关键，失败重试 3 次后放弃，数据可由下次构建补正）。
    report_workspace_state(&env, &spec).await;

    if let Some(response) = response
        && response.stale == Some(true)
    {
        // 被 fence 的迟到结果：manager 已经不认这次执行了（旧 epoch 或 force-release），
        // docs/runner/03「executionId 的处理」——立即放弃，本地已经在上面 remove 过槽位了。
        tracing::info!(job_id, "result 被 manager 标记 stale，放弃（execution 已被 fence）");
    }
    // response 为 None：manager 永久拒绝，report_result_until_accepted 内部已经打过 ERROR 日志，
    // 这里不用重复处理——pending 文件已经清掉，不会在下次启动时重放同一个永久拒绝。
}

/// 构建成功后 best-effort 将符合条件的 `.tar` 产物归档到同分区基线池，供后续 `zstd-patch` 差量拉取。
/// 任何失败只记录 warn 日志，绝不阻断构建结果上报。
async fn record_artifact_bases(
    store: Arc<artifact_base_store::ArtifactBaseStore>,
    manifest: &artifact_manifest::ArtifactManifest,
    job_id: &str,
) {
    if manifest.project_id.is_empty() || manifest.artifacts.is_empty() {
        return;
    }
    let project_id = manifest.project_id.clone();
    let workspace = std::path::PathBuf::from(&manifest.workspace);
    let items: Vec<(String, std::path::PathBuf, String, u64)> = manifest
        .artifacts
        .iter()
        .filter_map(|item| {
            let sha = item.sha256.as_ref()?;
            Some((
                item.name.clone(),
                workspace.join(&item.relative_path),
                sha.clone(),
                item.size,
            ))
        })
        .collect();
    if items.is_empty() {
        return;
    }
    let job_id_owned = job_id.to_string();
    let join_res = tokio::task::spawn_blocking(move || {
        for (name, path, sha256, size) in items {
            match store.record_artifact(&project_id, &name, &sha256, &path, size) {
                Ok(artifact_base_store::BaseRecordOutcome::Stored { hard_linked }) => {
                    tracing::debug!(
                        job_id = %job_id_owned,
                        project_id = %project_id,
                        artifact = %name,
                        sha256 = %sha256,
                        hard_linked,
                        "产物已写入差量基线池"
                    );
                }
                Ok(
                    artifact_base_store::BaseRecordOutcome::Skipped
                    | artifact_base_store::BaseRecordOutcome::AlreadyPresent,
                ) => {}
                Err(err) => {
                    tracing::warn!(
                        job_id = %job_id_owned,
                        project_id = %project_id,
                        artifact = %name,
                        error = %err,
                        "写入产物差量基线池失败（不影响构建结果与下载）"
                    );
                }
            }
        }
    })
    .await;
    if let Err(err) = join_res {
        tracing::warn!(job_id, error = %err, "写入产物差量基线池任务异常退出（不影响构建结果）");
    }
}

/// 构建结束后使 manifest 内容 hash 失效（design/43 §4.2 S12）。读改写回 manifest.json；
/// 任何失败只打日志，不影响构建结果上报——下一次 rebuild/changeset 会重建可信身份，
/// 这里宁可少失效（有极小概率短暂保留旧 hash）也不阻断结果上报。
async fn invalidate_manifest_content_hashes(env: &ExecEnv<'_>, spec: &JobSpec) {
    let job_id = (*spec.job_id).clone();
    let workspace_tag = spec.workspace_tag.clone().map(|t| (*t).clone());
    let ws = env
        .workspace_store
        .get_or_create(WsKey {
            project_id: (*spec.project_id).clone(),
            project: (*spec.project).clone(),
            workspace_tag,
        })
        .await;
    let mut manifest = match ws.load_manifest().await {
        Ok(m) => m,
        Err(err) => {
            tracing::warn!(error = %err, job_id, "构建后失效内容 hash：读 manifest 失败，跳过");
            return;
        }
    };
    if !manifest.invalidate_content_hashes() {
        return;
    }
    if let Err(err) = manifest.store(&ws.dir, &env.owner).await {
        tracing::warn!(error = %err, job_id, "构建后失效内容 hash：写 manifest 失败");
    }
}

/// 【#92】构建结束后上报 workspace 台账。5 个字段来源：
/// - `bytes` = workspace 目录树大小（构建产物落进去之后的值，`disk::dir_size_bytes`，不追 symlink）。
/// - `lastBuildAt` = 现在（构建刚结束）。
/// - `syncedCommit`/`manifestVersion`/`syncRulesHash` = workspace.json/manifest.json 里的同步状态。
///
/// 非关键：失败重试 3 次后放弃（docs/manager/02「失败重试 3 次后放弃，数据可由下次构建补正」）。
/// 顺带把 `last_build_at_ms` 落进 workspace.json（供"重启后 re-report"这类场景用，失败不阻断上报）。
async fn report_workspace_state(env: &ExecEnv<'_>, spec: &JobSpec) {
    let project_id = (*spec.project_id).clone();
    let project = (*spec.project).clone();
    // 【2026-08-25 真机回归，已修】这里曾经写死 workspace_tag: None——WsKey 退化成用 project
    // 名字当分片，跟这次构建真正用的 workspaceTag 分片目录对不上，读 workspace.json 读到的是
    // 一个从没被这次构建碰过的错误路径，manifest_version 为 0（默认值）触发 `let Some(...)
    // else { return }` 静默退出，workspaces 表因此永远收不到上报。JobSpec 本来就带着真实的
    // workspaceTag（决策 C），这里接上它，不用退化成 project 名。
    let workspace_tag = spec.workspace_tag.clone().map(|t| (*t).clone());
    let ws = env
        .workspace_store
        .get_or_create(WsKey { project_id: project_id.clone(), project: project.clone(), workspace_tag: workspace_tag.clone() })
        .await;

    let mut meta = match ws.load_meta().await {
        Ok(m) => m,
        Err(err) => {
            tracing::warn!(error = %err, project_id, project, "上报 workspace 台账：读 workspace.json 失败，跳过");
            return;
        }
    };
    let Some(sync_rules_hash) = meta.sync_rules_hash.clone() else {
        return; // 没 workspace-init 过，没有 syncRulesHash 可报。
    };
    let synced_commit = meta.synced_commit.clone();
    let manifest = match ws.load_manifest().await {
        Ok(m) => m,
        Err(err) => {
            tracing::warn!(error = %err, project_id, project, "上报 workspace 台账：读 manifest.json 失败，跳过");
            return;
        }
    };
    let bytes = match crate::disk::dir_size_bytes(&ws.dir).await {
        Ok(b) => b,
        Err(err) => {
            tracing::warn!(error = %err, project_id, project, "上报 workspace 台账：统计目录大小失败，跳过");
            return;
        }
    };
    let last_build_at = now_millis();

    meta.last_build_at_ms = Some(last_build_at as i64);
    if let Err(err) = meta.store(&ws.dir, &env.owner).await {
        tracing::warn!(error = %err, project_id, project, "上报 workspace 台账：写 last_build_at_ms 失败（不影响上报）");
    }

    for attempt in 0..3 {
        match env
            .mgr
            .report_workspace(
                env.runner_token,
                &crate::mgr::WorkspaceReport {
                    project_id: project_id.clone(),
                    // 同一个回归的第二处：这里原来也写死传 project 名当 workspace_tag，跟上面
                    // WsKey 那处是同一个"写死成 project 名"的坑，manager 侧 workspaceTag 是
                    // 必填非空字符串（不像 WsKey 是 Option），退化规则跟 WorkspaceStore::dir_for
                    // 保持一致（workspace_tag 为 None 时用 project 名）——不是随便选的默认值。
                    workspace_tag: workspace_tag.clone().unwrap_or_else(|| project.clone()),
                    project: project.clone(),
                    bytes,
                    last_build_at,
                    synced_commit: synced_commit.clone(),
                    manifest_version: manifest.version,
                    sync_rules_hash: sync_rules_hash.clone(),
                },
            )
            .await
        {
            Ok(()) => return,
            Err(err) => {
                tracing::warn!(error = %err, attempt, project_id, project, "上报 workspace 台账失败，重试");
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        }
    }
}

struct JobResultOutcome {
    status: &'static str,
    error: Option<String>,
    /// 直接就是生成枚举（不是裸字符串）——漏加/写错 error_code 会变成编译错误，而不是
    /// 等构建做完、上报结果那一刻在 `unreachable!` panic（iroh-auditor 第三轮复核指出）。
    error_code: Option<PostJobResultRequestErrorCode>,
    artifacts: Vec<forge_proto::generated::post_job_result_request::PostJobResultRequestArtifactsItem>,
    image_built: bool,
    duration_ms: u64,
    execution_id: String,
    /// #62：默认 `false`——构造 helper（`failed_outcome`/`canceled_outcome`/
    /// `classify_collected_artifacts`）自己不知道这次执行的 `JobLog` 状态（有的调用点
    /// 甚至发生在 `JobLog::open` 成功之前，压根没有 log 可读），真实值由调用方在拿到
    /// `Some(outcome)` 之后用 `.with_log_truncated(finalize_log_truncated(&mut log).await)` 补上，见
    /// `run_one` 里各个 `failed_outcome(...)`/`canceled_outcome(...)` 调用点。
    log_truncated: bool,
}

impl JobResultOutcome {
    /// 见 `log_truncated` 字段文档——`run_one` 里每个已经拿得到 `log` 的分支都要调这个，
    /// 唯一的例外是 `JobLog::open` 本身失败那个分支（此时不存在任何 `JobLog` 实例，
    /// 保持默认 `false` 是唯一诚实的取值：不是"没截断"，是"这次执行连日志文件都没能
    /// 打开"，跟截断是两回事，不应该混报成同一个布尔值的两种含义）。
    fn with_log_truncated(mut self, truncated: bool) -> Self {
        self.log_truncated = truncated;
        self
    }

    fn into_request(self) -> PostJobResultRequest {
        use forge_proto::generated::post_job_result_request::PostJobResultRequestExecutionStats;
        PostJobResultRequest {
            artifacts: self.artifacts,
            error: self.error,
            // error_code 已经是生成枚举，直接透传——漏加/写错变体是编译错误，不会到运行时报错
            //（见 JobResultOutcome.error_code 字段注释，iroh-auditor 第三轮复核的根治）。
            error_code: self.error_code,
            execution_id: crate::mgr::client::execution_id_field(&self.execution_id)
                .expect("execution_id 来自 JobSpec，应当已经合法"),
            execution_stats: PostJobResultRequestExecutionStats {
                duration_ms: self.duration_ms,
                image_built: self.image_built,
                log_watch_hits: None, // T10 未接 log_watch_patterns，见完成报告的已知简化
                log_truncated: Some(self.log_truncated), // #62：显式 Some(false) 也发——跟"没这个字段"含义不同，见 executionStats 的 zod 注释
            },
            status: job_result_status_from_str(self.status).expect("status 字面量应当合法"),
        }
    }
}

/// T23 Iroh proxy.tcp：`run_one` 里等 client 建好 Iroh session（`sessions.wait_for_job`）的上限。
/// T29 退役 legacy WS relay 后，原 `relay::RELAY_CONNECT_TIMEOUT` 只剩这一个用途，挪到这里。
/// 30s 跟原 legacy 窗口同值——client 提交 job 后立刻建 session 是符合设计的，撞这个超时更可能
/// 是 client 没连/网络问题（但 job 在 runner 排队时间超过同一窗口仍会撞，是已知接受的局限）。
const PROXY_SESSION_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// proxy 选择（只在 `relay.enabled=true` 时调用）：拿不到 proxy 返回 `Err(outcome)`（调用方
/// 补 `with_log_truncated` 后 return），拿到返回 `Ok((port, ProxyRuntime::Iroh(task)))`。
///
/// 抽成独立函数是为了单测「声明 relay 但拿不到 session → 失败 NetworkSessionRequired、
/// 不静默降级成不带代理直连」这条硬语义——门禁四轮复核发现的 T29 回归：prefer 曾在这条
/// 路径上只打 `info!` 就放构建不带代理直跑，产出一个「绿色但依赖来源不对」的构建产物。
async fn select_relay_proxy(
    sessions: Option<&SessionRegistry>,
    job_id: &str,
    execution_id: String,
    started_at: Instant,
) -> Result<(u16, ProxyRuntime), JobResultOutcome> {
    let sessions = sessions.ok_or_else(|| {
        failed_outcome(
            execution_id.clone(),
            Some(PostJobResultRequestErrorCode::NetworkSessionRequired),
            "构建声明 relay（proxy.tcp），但 runner Iroh 未启用（无 session registry）".to_string(),
            started_at,
        )
    })?;
    let session = match sessions.wait_for_job(job_id, PROXY_SESSION_WAIT_TIMEOUT).await {
        Some(session) if session.allows_proxy_tcp() => session,
        Some(_) => {
            return Err(failed_outcome(
                execution_id.clone(),
                Some(PostJobResultRequestErrorCode::NetworkSessionRequired),
                "构建声明 relay（proxy.tcp），但 session 的 capability 不含 proxy.tcp".to_string(),
                started_at,
            ));
        }
        None => {
            return Err(failed_outcome(
                execution_id.clone(),
                Some(PostJobResultRequestErrorCode::NetworkSessionRequired),
                "构建声明 relay（proxy.tcp），但没有可用 session（client 未连或超时）".to_string(),
                started_at,
            ));
        }
    };
    crate::network::proxy::start_iroh_local_proxy(session)
        .await
        .map(|(port, task)| (port, ProxyRuntime::Iroh(task)))
        .map_err(|err| {
            failed_outcome(
                execution_id,
                Some(PostJobResultRequestErrorCode::NetworkSessionRequired),
                format!("Iroh 起本地代理失败: {err:#}"),
                started_at,
            )
        })
}

async fn finalize_log_truncated(log: &mut JobLog<'_>) -> bool {
    log.finalize().await;
    log.is_truncated()
}

/// 返回 `None` 表示这个 job 已经被 manager fence（`/status` 上报收到 `stale: true`），
/// 见下面 `check_stale` 的文档注释——调用方（`run_job`）据此跳过整个落盘+上报流程，
/// 直接清理槽位继续 poll，不是"当成一次普通失败去上报"。
async fn run_one(env: &ExecEnv<'_>, spec: &JobSpec, handle: &ActiveJobHandle) -> Option<JobResultOutcome> {
    // `max_artifact_bytes` 现在只有收尾用它（`finish_successful_build` 直接读 `env.max_artifact_bytes`），
    // 这里显式丢弃而不是用 `..` —— 把字段逐个列出来，将来给 `ExecEnv` 加字段时这一行会强制被看到。
    let ExecEnv { mgr, runner_token, runner_id, workspace_root, log_dir, facts, max_artifact_bytes: _, max_log_bytes, timeouts, workspace_store, log_broadcast, sessions, proxy_advertise_addr, owner, ref executor, artifact_base_store: _ } = *env;
    let job_id = (*spec.job_id).clone();
    let execution_id = (*spec.execution_id).clone();
    let started_at = Instant::now();

    // 【build_locked RAII guard，本次修的那半】必须是这个函数第一件做的事，早于打开日志/
    // mkdir workspace——docs/runner/02:206-207「job 已 `assigned`/`running` 都算」，job
    // 被领到、交给 run_one 处理的这一刻就该生效，不是等到 run_container 真正起容器才生效。
    // `_build_lock_guard` 活到 run_one 返回（不管从哪个分支返回、还是 panic/被 tokio
    // abort）为止，Drop 时自动清掉 build_locked——见 sync/mod.rs::BuildLockGuard 的文档。
    let workspace_tag = spec.workspace_tag.clone().map(|tag| (*tag).clone());
    let workspace = workspace_store
        .get_or_create(WsKey { project_id: (*spec.project_id).clone(), project: (*spec.project).clone(), workspace_tag })
        .await;
    let _build_lock_guard = workspace.lock_for_build();

    let mut log = match JobLog::open(log_dir, &job_id, spec.job_secret.as_ref(), log_broadcast, max_log_bytes).await {
        Ok(l) => l,
        Err(err) => {
            tracing::error!(job_id, error = %err, "打开日志文件失败，继续执行但日志只进 stdout 会缺失文件落盘");
            // 日志失败不阻断构建（"日志本就声明可丢"），但没有 File 就没法继续用 JobLog 的接口——
            // 这里选择直接把错误当结果失败处理，因为它通常意味着磁盘/权限有更根本的问题，
            // 硬撑着跑完构建产物也收不回去（workspace 可能同样写不了）。
            return Some(failed_outcome(execution_id, None, format!("打开日志文件失败: {err}"), started_at));
        }
    };

    // 【#13 第 3 条】计划 job（多步 task）走 docker_plan 的引擎，单发 job 走 executor。
    // 两者共用上面整段准备（workspace / 可写性探针 / 挂载源 / 镜像 / running 上报 / relay），
    // 只在"怎么跑"这一步分叉。
    //
    // 🔴 非 docker 执行器上的计划 job **响亮拒绝**，不静默退回 `spec.command`：
    // 计划路径的实现（`docker_plan` 容器 + `docker exec`）绑死在 Docker Engine API 上。
    // 走到这里说明调度与能力声明对不上（正常应由 manager 的能力门禁挡住），
    // 而"悄悄跑一条用户没写过的 command"比"这个 job 失败"糟得多。
    if spec.execution_plan.is_some() && executor.kind() != ExecutorKind::Docker {
        let reason = format!(
            "本执行器（{}）不支持 executionPlan（job.execution-plan.v1 只有 docker 执行器实现了），拒绝执行整个计划（未启动任何步骤）",
            executor.kind().as_str()
        );
        log.append(&format!("[forge] {reason}")).await;
        return Some(failed_outcome(execution_id, None, reason, started_at).with_log_truncated(finalize_log_truncated(&mut log).await));
    }
    // 既没有 command、也没有 executionPlan ⇒ 没有任何可执行的东西。这条与上面那条分开：
    // 上面是"有计划但本执行器跑不了"，这条是"根本没告诉我要跑什么"。
    if spec.command.is_empty() && spec.execution_plan.is_none() {
        let reason = "JobSpec 缺少非空 command 或 executionPlan，拒绝启动";
        log.append(&format!("[forge] {reason}")).await;
        return Some(failed_outcome(execution_id, None, reason.to_string(), started_at).with_log_truncated(finalize_log_truncated(&mut log).await));
    }

    // Preparing：workspace 目录先确保存在——T10 没有同步服务，这里用 mkdir 顶替
    // "workspace-init 应该已经建好目录"这个前提，否则 `-w` 指向的目录不存在，docker run 会失败。
    // 走 owner-aware 版本：root runner 建出的目录要按 workspace_uid/gid 落属主
    // （2026-08-28 生产缺陷修复的 chown 那一半）。
    //
    // 【2026-08-27 真机事故复盘】这里以及下面 `ensure_image_present` 失败时，原来只把错误
    // 塞进 `failed_outcome` 的 `error` 字段（manager 收到，但只在 `/result` 那次响应里），
    // 从没写进这次执行的 `JobLog`——`forge logs <jobId>` 读的是 job 日志文件，看到的永远是
    // "还没有日志输出"。真实事故：一台 runner 因为进程用户不在 docker 组、连不上 Docker
    // daemon，容器从未被创建，`job 日志 0 字节`+`forge logs` 说不出任何原因，只能 SSH 上机器
    // 逐台排查才找到根因。**容器启动前的每一步失败，现在都先把原因写进 job 日志，再构造
    // 失败结果**——两处用的是同一个 `reason` 字符串，不会出现"日志说一套、上报给 manager
    // 的又是另一套"这种不一致（§㉞ 验收纪律：同一个事实，各条路径上的说法必须一致）。
    {
        let ws_path = (*spec.workspace).clone();
        let created = tokio::task::spawn_blocking(move || owner.create_dir_all_owned(std::path::Path::new(&ws_path))).await;
        if let Err(err) = created.unwrap_or_else(|join_err| Err(std::io::Error::other(format!("create_dir_all_owned 任务 panic: {join_err}")))) {
            let reason = format!("创建 workspace 目录失败: {err}");
            log.append(&format!("[forge] {reason}")).await;
            return Some(failed_outcome(execution_id, None, reason, started_at).with_log_truncated(finalize_log_truncated(&mut log).await));
        }
    }

    // 【2026-08-28 workspace 属主缺陷修复：fail-fast 探针】在拼 docker run 之前（早于
    // ensure_image_present——纯本地 fs 检查，比 docker image inspect 更便宜，先拦先省）、
    // 以容器将使用的 uid 对 workspace 目录做一次**真实**可写性测试。写不进 ⇒ 在容器启动
    // 之前判 job 失败（WORKSPACE_NOT_WRITABLE），错误信息带上容器 uid / 目录属主 / 权限位，
    // 不把 "Failed to create parent directory" 这句误导性的话留给 Gradle 去说。
    //
    // 跳过的两种情况（`--user` 未声明 / 名字形式）**必须在 job 日志留一行**，不能静默穿透
    // ——container.rs 的文档注释承诺了留痕，且本仓库其它跳过路径（ensure_image_present
    // 之前那几处 warn）的惯例就是留痕。`--user` 是名字形式（如 "builder"）是真实可能的：
    // project.run.user 是裸 String、全仓无数值校验，静默跳过会让"探针没跑"和"探针跑了
    // 通过"在日志里长得一模一样（§㊵）。
    //
    // 🔴 **2026-09-08 修复**：这整段探针的前提是"容器 uid 要跟 workspace 属主对齐"——对
    // `ExecutorKind::Host` 完全不适用，host 上构建进程直接就是 runner 进程自己的身份，没有
    // 独立的容器 uid 概念可对齐。`run_one` 是 Docker/Host 共用的同一段代码，`spec.docker_args`
    // 对 host job 通常是空 map，此前会无条件落进下面 `else` 分支、打印一句"容器将以镜像默认
    // 身份运行"——host 构建根本没有容器，这句话说的是一件不存在的事（transport-detective
    // 真机验收撞到）。按 `executor.kind()` 分支：`Host` 直接跳过整段探针（不是"配置不明确
    // 所以跳过"，是"这类构建压根不存在这个概念"），仍然留一行 host 专属措辞——跟上面同一条
    // "跳过必须留痕"的惯例保持一致，不是本条新引入的例外。
    if executor.kind() == ExecutorKind::Host {
        log.append("[forge] workspace 可写性探针不适用：host executor 直接以 runner 进程自身身份读写 workspace，不需要额外的属主对齐").await;
    } else if let Some(raw_user) = spec.docker_args.get("user") {
        match parse_container_user(raw_user) {
            Some(container_user) => {
                if let Err(reason) = verify_workspace_writable(&container_user, std::path::Path::new(&*spec.workspace)).await {
                    log.append(&format!("[forge] {reason}")).await;
                    return Some(
                        failed_outcome(execution_id, Some(PostJobResultRequestErrorCode::WorkspaceNotWritable), reason, started_at)
                            .with_log_truncated(finalize_log_truncated(&mut log).await),
                    );
                }
            }
            None => {
                log.append(&format!(
                    "[forge] workspace 可写性探针已跳过：dockerArgs.user 是名字形式（{raw_user}），宿主侧无法解析为容器 uid"
                ))
                .await;
            }
        }
    } else {
        log.append("[forge] workspace 可写性探针已跳过：dockerArgs 未声明 user，容器将以镜像默认身份运行，无从对齐目标 uid").await;
    }

    // 【qa 作用域清单 c，v0.7.11】bind 挂载源目录在 docker run 之前确保存在并 chown——
    // 否则 docker 对不存在的源路径会默默以 root 建目录，容器随后写不进去（08-26
    // runner-pool-1 实测：FileNotFoundException …lck，完全不像权限问题的报错）。详见
    // `container::ensure_bind_mount_sources` 的文档注释。
    {
        let mount_sources: Vec<String> = spec.mounts.iter().map(|m| (*m.volume).clone()).collect();
        if let Err(reason) = container::ensure_bind_mount_sources(&mount_sources, &owner).await {
            log.append(&format!("[forge] {reason}")).await;
            return Some(failed_outcome(execution_id, None, reason, started_at).with_log_truncated(finalize_log_truncated(&mut log).await));
        }
    }

    // 展示态 ping（不是状态迁移，见 mgr/client.rs 的注释）：页面据此显示"准备镜像"。
    if check_stale(mgr.report_status(runner_token, &job_id, &execution_id, RunnerReportStatus::ImageBuild).await, &job_id, "image-build") {
        log.finalize().await;
        return None;
    }

    let mut request = ExecutionRequest::DockerV1(DockerExecutionRequest {
        resolved_image: None,
        job_id: &job_id,
        runner_id,
        workspace_root,
        spec,
        facts,
        relay_port: None,
        proxy_advertise_addr,
        timeouts,
        termination: Arc::clone(&handle.termination),
    });
    let resolved_image = match executor.prepare(&request).await {
        Ok(image) => image,
        Err(err) => {
            // 保留 Docker 原始错误，使日志与上报的失败原因一致。
            let reason = err.message;
            log.append(&format!("[forge] {reason}")).await;
            return Some(failed_outcome(execution_id, err.error_code, reason, started_at).with_log_truncated(finalize_log_truncated(&mut log).await));
        }
    };

    if handle.cancel.load(std::sync::atomic::Ordering::SeqCst) {
        return Some(canceled_outcome(execution_id, started_at).with_log_truncated(finalize_log_truncated(&mut log).await));
    }

    *handle.phase.lock().await = ActivePhase::Running;
    if check_stale(mgr.report_status(runner_token, &job_id, &execution_id, RunnerReportStatus::Running).await, &job_id, "running") {
        // 还没调 run_container——"kill 容器"这一步在这个调用点天然是空操作（容器还没起），
        // 提前 return 本身就等价于"不起这个容器了"，不需要额外的清理动作。
        log.finalize().await;
        return None;
    }

    // 构建流量中继（#36）：`spec.relay` 是 `Option`（typify 把"带 default 的对象字段"
    // 翻译成了 `Option<T>`，`None` 等价于"没声明"，见 `manager/schema/entities.ts` 里
    // `relayConfig` 的注释）——`None` 或者 `enabled=false` 都当"这次不要中继"处理，
    // 走原来的路径，不碰 docker run 的参数。
    let relay_enabled = spec.relay.as_ref().is_some_and(|r| r.enabled);
    let relay_session: Option<(u16, ProxyRuntime)> = if relay_enabled {
        // T23/T29（13-04 §14.3 + 门禁四轮复核）：`relay.enabled=true` 是「这次构建需要流量
        // 代理」的显式声明，拿不到 proxy 必须失败（NetworkSessionRequired），不能静默退化成
        // 不带中继直连跑——那会产出一个「绿色但依赖来源不对」的构建产物（本该走内网 Nexus
        // 的依赖静默从公网镜像解析成功）。T29 退役 legacy WS relay 时把 prefer 的降级语义从
        // 「降 legacy WS」改成了「本次构建不起代理直连」，那是静默降级，违反 common.ts
        // 「不静默退化成不带中继运行」的原则——这里收敛成「声明 relay 就一定要有代理，
        // 拿不到即失败」，不再区分 prefer/required（拿不到即失败的逻辑在 `select_relay_proxy`）。
        match select_relay_proxy(sessions, &job_id, execution_id.clone(), started_at).await {
            Ok(proxy) => Some(proxy),
            Err(outcome) => {
                // 同一类"容器启动前失败没进 job 日志"的问题——`select_relay_proxy` 早于
                // `run_container` 调用，这里失败时容器同样从未创建，日志文件本来会是空的。
                if let Some(reason) = &outcome.error {
                    log.append(&format!("[forge] {reason}")).await;
                }
                return Some(outcome.with_log_truncated(finalize_log_truncated(&mut log).await));
            }
        }
    } else {
        None
    };
    let ExecutionRequest::DockerV1(ref mut docker_request) = request else {
        unreachable!("上面构造的是 v1 执行请求");
    };
    docker_request.relay_port = relay_session.as_ref().map(|(port, _)| *port);
    docker_request.resolved_image = resolved_image;
    // 【32 号 §五】在飞记录：**写在容器可能被创建之前**，清在容器确认消失之后（见下面那个
    // `recovery::clear` 的位置）。写不进去不阻断构建——构建本身比审计重要——但必须响亮：
    // 少一条记录只影响下次启动时"这条残留是上次中断的"这个区分（容器照样会被标签扫到并清理）。
    let in_flight = recovery::ExecutionRecord::in_flight(&job_id, &execution_id, runner_id);
    if let Err(err) = recovery::mark_in_flight(log_dir, &in_flight).await {
        tracing::error!(job_id, error = %format!("{err:#}"), "写入 recovery 在飞记录失败（构建继续；下次启动时这次残留容器会被记成'无记录'档）");
    }

    // 【#13 第 3 条】两条路径在这里分叉——上游的准备阶段（workspace / 探针 / 挂载源 /
    // 镜像 / running 上报 / relay）它们完全共用，`finish_successful_build` 那个收尾也是。
    // 计划路径**不走 `executor.run`**：它的执行原语是 Engine API 的 create/exec/stop，
    // 不是 `docker run` 那条一次性 argv（见 docker_plan.rs 文件头）。
    //
    // 两个分支都返回 `Option`（`None` = 某次上报被判 stale，放弃整个 job），好让**归档在飞
    // 记录**这件事只有一个出口、不必在每个提前 return 上各补一次。
    let dispatched: Option<JobResultOutcome> = if spec.execution_plan.is_some() {
        run_planned_job(env, docker_request, handle, &mut log, execution_id, started_at).await
    } else {
        let run_result = executor.run(request, &mut log, handle.cancel.clone(), handle.control.clone()).await;

        match run_result {
            Err(err) => {
                // 同一类问题：`run_container` 这里返回 `Err` 只可能是"容器进程本身没能起来/
                // 没能被正常等待"这一类机械性失败（`docker` 可执行文件没找到、spawn 失败等），
                // 发生在任何构建输出有机会通过 stdout/stderr 转发进日志之前——跟上面几处一样，
                // 不写这一行 job 日志就是空的。
                //
                // 🔴 【2026-09-08 修复】这个分支、下面 `Canceled`/`Failed` 两个分支，此前会先被
                // 上面一段"无条件设 phase=Collecting 并 /status 上报"的代码碰过一次——即使
                // `executor.run()` 从未成功、根本没有产物需要收集，manager 记的 `runnerPhase`
                // 也会被定格成 "collecting"（`PostJobResultRequest` 本身不带 phase 字段，
                // manager 侧这一列只能靠 /status ping 决定、终态之后不会再被更正——见
                // `manager/src/routes/jobs.ts`/`db/schema.ts` 的"纯展示列，状态机不读它"）。
                // 这不是 host executor 专属——`run_one` 是 Docker/Host 共用的同一段代码，
                // 容器进程本身非零退出时同样会被错误标成"失败阶段：产物收集阶段"。现在把
                // "设 phase=Collecting 并上报"整体挪到唯一真正开始收集产物的
                // `Ok(RunOutcome::Success)` 分支内部——`Err`/`Canceled`/`Failed` 三个分支
                // 不再触碰 phase，让它保持 `run()` 调用前设的 `Running`（541 行），如实反映
                // "失败发生在执行阶段，从未进入收集阶段"。
                let reason = format!("docker run 编排失败: {err}");
                log.append(&format!("[forge] {reason}")).await;
                Some(failed_outcome(execution_id, None, reason, started_at))
            }
            Ok(RunOutcome::Canceled) => Some(canceled_outcome(execution_id, started_at)),
            Ok(RunOutcome::Failed(msg)) => Some(failed_outcome(execution_id, None, msg, started_at)),
            Ok(RunOutcome::Success) => {
                // 【#35】收尾（置 phase → 上报 collecting → 收集产物 → 判定成败）整体抽成
                // `finish_successful_build`，单发路径与计划路径共用同一份——理由见该函数的文档。
                // 它返回 `None` = collecting 那次上报被判 stale，跟本函数里其它 `check_stale`
                // 调用点一样直接放弃整个 job。
                finish_successful_build(env, spec, handle, &mut log, execution_id, started_at).await
            }
        }
    };

    // 到这里两条路径的容器都已确认消失：单发是 `docker run --rm` 的进程已返回，计划路径是
    // `run_plan` 内部的 `cleanup()`（stop + rm，返回值都判过）已经跑完。**归档必须在这个
    // 位置**——早了（比如在分叉前）会把保护变成装饰，下次启动扫到残留时就只剩"无记录"这一档。
    recovery::clear(log_dir, &job_id).await;
    let Some(outcome) = dispatched else {
        // 某次上报被判 stale ⇒ manager 已 fence 这次执行，放弃整个 job（理由见 `check_stale`）。
        log.finalize().await;
        return None;
    };

    if let Some((_, runtime)) = relay_session {
        runtime.shutdown().await;
    }

    // #62：整个构建/收集流程跑到这里已经尘埃落定——`log` 在这之后不会再被写入了，此刻读到的
    // `is_truncated()` 就是这次执行最终、权威的截断状态。四个分支共用这一个收口点，不在每个
    // `match` 分支里各自重复调用（早前那几个提前 return 的失败分支不在这个收口范围内，各自在
    // 各自的 `return` 语句上单独补了 `.with_log_truncated(...)`，见上面几处）。
    Some(outcome.with_log_truncated(finalize_log_truncated(&mut log).await))
}

/// `docker stop -t <这个值>` 的宽限秒数（32 号 §四：取消 ⇒ `docker stop -t 10` → `rm -f`）。
/// 与 pause 自己收到 TERM 后的宽限配合：pause 的先退完，容器才会以 `Exited 0` 而不是被
/// 强杀的 `Exited 137` 结束——这两个退出码在排查"到底是谁没退干净"时是唯一的线索。
const PLAN_STOP_GRACE_SECS: u32 = 10;

/// 计划 job（多步 task）的执行 + 结局映射（#13 第 3 条）。
///
/// 返回值语义同 `run_one`：`None` = 收尾那次 `/status` 上报被判 stale（manager 已 fence），
/// 调用方直接放弃整个 job。
///
/// **上游准备完全复用**——到本函数被调用时，`run_one` 已经：建好 workspace、跑过可写性探针、
/// 就位 bind 挂载源、确认镜像存在、上报过 `running`、起好 relay 代理。
/// 下游收尾也复用（`finish_successful_build`）。本函数只负责中间"怎么跑"的那一段。
async fn run_planned_job(
    env: &ExecEnv<'_>,
    request: &DockerExecutionRequest<'_>,
    handle: &ActiveJobHandle,
    log: &mut JobLog<'_>,
    execution_id: String,
    started_at: Instant,
) -> Option<JobResultOutcome> {
    let spec = request.spec;
    let plan = match execute_plan(env, request, handle, log).await {
        Ok(plan) => plan,
        Err(reason) => {
            log.append(&format!("[forge] {reason}")).await;
            return Some(failed_outcome(execution_id, None, reason, started_at));
        }
    };

    // 🔴 **取消优先于其它一切结局**（在下面 match 之前判，不是 match 的一个分支）：
    // `handle.cancel` 是 sticky 的，把它置位的那条路（心跳 → `Executor::cancel`）会**直接
    // `docker stop` 掉这个容器**——容器一没，正在跑的那一步会以"exec 中断"的形式返回
    // `Interrupted`，而那不是事实（是我们自己停的）。单发路径早就是同一个方向：
    // `host.rs` 先查 cancel 再看退出码。两条路径对同一个事实必须给出同一种结局（§㉞）。
    if !handle.termination.get().is_timeout() && handle.cancel.load(std::sync::atomic::Ordering::SeqCst) {
        return Some(canceled_outcome(execution_id, started_at));
    }

    let completed = plan.completed_steps().len();
    // 失败/取消/超时三条走纯映射（可单测）；只有成功那条要把 `execution_id` 的所有权交给异步收尾。
    if let Some((outcome, line)) = plan_failure_result(&plan, env.timeouts, &execution_id, started_at) {
        log.append(&format!("[forge] {line}")).await;
        return Some(outcome);
    }
    log.append(&format!("[forge] 计划全部 {completed} 步成功，开始收集产物")).await;
    // 与单发路径**共用**同一个收尾（#35）——这是 #35 那次抽取存在的全部理由。
    finish_successful_build(env, spec, handle, log, execution_id, started_at).await
}

/// 非成功结局 → 上报用的 `(结果, 写进 job 日志的那一行)`；`None` 表示这是 `Success`
/// （它要汇入两条路径共用的异步收尾，不是一个纯映射能表达的）。
///
/// 单独拆出来的理由跟 `classify_collected_artifacts` 一样：**这几条映射的正确性不需要真起
/// 容器就能验**，而"计划 job 失败时报什么"恰恰是最容易写错、又最难在真机上看出来的一环
/// ——把 `Interrupted` 报成"某一步失败"，用户会去查一个根本不存在的错误步骤。
fn plan_failure_result(
    plan: &PlanOutcome,
    timeouts: ExecutionTimeouts,
    execution_id: &str,
    started_at: Instant,
) -> Option<(JobResultOutcome, String)> {
    match plan {
        PlanOutcome::Success { .. } => None,
        PlanOutcome::StepFailed { failed, .. } => {
            // 32 号 §六：报给用户的是 `kind + index`（各 kind 内的下标），不是全局序号。
            //
            // ⚠️ **不发明 wire 错误码**。32 号 §六 写的是"建议码 `BUILD_STEP_FAILED`"，但
            // `PostJobResultRequest.errorCode` 的枚举里**没有**它（只有 RUNNER_RESTARTED /
            // EXECUTION_LOST / LEASE_EXPIRED / IMAGE_FAILED / NO_ARTIFACT / RELAY_TIMEOUT /
            // RELAY_LISTEN_FAILED / NETWORK_SESSION_REQUIRED / WORKSPACE_NOT_WRITABLE）。
            // 加一个枚举值是三端协议变更，且本仓库记过"前向兼容零机制"——最老的 client
            // 遇到不认识的错误码会 serde 硬崩（docs/verification/05）。⇒ 结构化信息全部
            // 放进 `error` 文本，`error_code` 留 None，不发明一个消费方不认识的码。
            let reason = format!("构建步骤失败：{}[{}] 退出码 {}", failed.kind.as_str(), failed.index, failed.exit_code);
            Some((failed_outcome(execution_id.to_string(), None, reason.clone(), started_at), reason))
        }
        PlanOutcome::Interrupted { detail, steps } => {
            // 32 号 §六：**这不是"某一步失败"**——是执行本身被打断了（容器没了、daemon 报错）。
            // 两者必须分开，否则用户会去看"是哪一步写错了"，而真相是基础设施。
            let reason = format!("计划执行中断（不是某一步失败）：{detail}（中断前已完成 {} 步）", steps.len());
            Some((failed_outcome(execution_id.to_string(), None, reason.clone(), started_at), reason))
        }
        PlanOutcome::Canceled { .. } => Some((canceled_outcome(execution_id.to_string(), started_at), "计划执行被取消".to_string())),
        PlanOutcome::TimedOut { reason, .. } => {
            let msg = format_timeout_reason(*reason, timeouts);
            Some((failed_outcome(execution_id.to_string(), None, msg.clone(), started_at), msg))
        }
    }
}

/// 建计划容器 → 逐步 `exec` → 收尾（stop/rm），返回引擎的原始结局。
///
/// `Err(String)` 覆盖"容器还没起来就失败"的那一类（pause 找不到/装不上、容器参数换算失败、
/// 一条步骤都没有）——它们**不是** `PlanOutcome` 的四种结局之一，也不该被伪装成其中之一
/// （伪装会让日志说"某一步失败"，而真相是参数根本没能组装出来）。
async fn execute_plan(
    env: &ExecEnv<'_>,
    request: &DockerExecutionRequest<'_>,
    handle: &ActiveJobHandle,
    log: &mut JobLog<'_>,
) -> Result<PlanOutcome, String> {
    let spec = request.spec;
    let resolved_image = request.resolved_image.as_deref().ok_or("计划执行前缺少已解析的镜像引用")?;
    let plan_spec = spec.execution_plan.as_ref().expect("调用点已确认 execution_plan 是 Some");
    let job_id = (*spec.job_id).clone();

    // pause 是容器 PID1。它的**宿主路径必须让 daemon 看见**——DooD 下 runner 自己跑在容器里，
    // `-v <源>:<目标>` 的源由**宿主 daemon** 解析，所以是 install 到
    // `<workspace_root>/.forge-bin/`——**是 workspace_root 本身，不是它的父目录**：
    // `workspace_root` 就是被 `docker run -v {workspace_root}:{workspace_root}` 同路径挂载的
    // 那一层（生产上是 `/srv/forge`，`ws/`、`logs/`、`repos/` 都是它的子目录），
    // 其父目录既不在挂载范围也没有写权限。不是 runner 自己的文件系统里。
    // 🔴 2026-09-14 更正：这里原先写的是 `<workspace_root>/../.forge-bin/`（父目录），
    // 与 `install()` 的旧实现同源、也同错——生产实测 `创建 /srv/.forge-bin 失败:
    // Permission denied`。这条做错了不报错，只在第一次启动计划容器时失败——
    // 见 pause_program 模块头与 `install()` 的注释。
    let source = pause_program::locate(None)?;
    let pause = pause_program::install(env.workspace_root, &source)?;
    log.append(&format!(
        "[forge] 计划容器 PID1 = {}（容器内 {}；来自{}）",
        pause.host_path.display(),
        pause.container_path,
        if pause.from_env { format!("环境变量 {PAUSE_BIN_ENV}") } else { "runner 可执行文件同级".to_string() }
    ))
    .await;

    // #16：容器参数与单发路径**同一个来源**（所以将来往 FORGE_* 加一项，两条路径一起生效）。
    let shim_ctx = container::prepare_container_shim_context(env.workspace_root, spec, resolved_image).await;
    let run_spec = container::build_run_spec_with_sandbox(
        &job_id,
        env.runner_id,
        env.workspace_root,
        spec,
        env.facts,
        request.relay_port,
        env.proxy_advertise_addr,
        shim_ctx.as_ref(),
    );
    // 标签**不在这里拼**：`run_spec.labels` 就是唯一来源（`container::build_container_labels`），
    // 单发路径经 `to_docker_run_args` 落到命令行、计划路径经 `container_from_run_spec` 落到
    // 请求体，两条路径读的是同一份值（§67）。
    let plan_container = docker_plan::container_from_run_spec(&run_spec, resolved_image.to_owned(), &pause, PLAN_STOP_GRACE_SECS)?;
    let steps = docker_plan::steps_from_execution_plan(&plan_spec.before_script, &plan_spec.script);
    if steps.is_empty() {
        return Err("executionPlan 的 beforeScript 与 script 都是空的，没有任何步骤可执行，拒绝启动容器".to_string());
    }

    let name = format!("forge-build-{job_id}");
    // 把控制句柄指向这个容器：心跳收到取消时走的是 `Executor::cancel` → `docker stop`，
    // 那是**唯一能打断正在跑的那一步**的路径（引擎自己只在步骤之间查 cancel flag）。
    {
        let mut guard = handle.control.lock().await;
        *guard = ExecutionControl::DockerContainer { name: name.clone() };
    }

    let api = docker_api::DockerApi::new(docker_api::default_socket_path());
    Ok(docker_plan::run_plan(
        &api,
        &name,
        &plan_container,
        &steps,
        log,
        handle.cancel.clone(),
        env.timeouts,
        Arc::clone(&handle.termination),
    )
    .await)
}

/// 构建**已经成功之后**的收尾（Collecting 阶段）：置 phase → 即时上报 → 收集产物 → 判定成败。
///
/// **单发路径与计划路径共用同一份**。`run_one` 的 `Ok(RunOutcome::Success)` 分支与（#13
/// 第 3 条正在接线的）计划路径，在"这一步已经成功、接下来只剩收尾"上完全同构——各自拼一份
/// 就是本仓库反复记过的"两条路径各拼一份"。#16 抽的是**容器参数**，这里抽的是**收尾**，
/// 是同一件事的另一半。
///
/// 返回 `None` 表示 Collecting 那次 `/status` 上报被判 stale（manager 已 fence 这次执行），
/// 调用方应当**直接放弃整个 job**——跟 `run_one` 里其它 `check_stale` 调用点同义（不产生
/// result 上报、不重试），理由见 `check_stale` 的文档。
///
/// 抽出来时**刻意原样搬运**的三处（它们在"抽出去"的过程中最容易被无声改掉）
/// ——三处都有验收快照钉着，见 `exec::tests` 里那批 `run_one_result_snapshot_*`：
///
/// ① `phase` **先置位再上报**，且只在真正开始收集时做。`Err`/`Canceled`/`Failed` 三条
///    分支一概不碰 phase，让它保持 `run()` 调用前设的 `Running`，如实反映"失败发生在执行
///    阶段、从未进入收集阶段"（2026-09-08 修的那个"失败被误标成收集阶段"的缺陷）。
/// ② 产物收集 panic / 返回 `Err` 两条子路径，各自**先写一行 job 日志再判失败**——"构建
///    本身已成功（容器已 exit 0）"这句话必须留在日志里，否则排查者看到空日志会先往
///    "构建是不是挂了"这个错误方向跑（QA 冷启动排查实录，见 `TODO.md`）。
/// ③ `log_truncated` **不在这里补**。它是 `run_one` 四条分支共用的那一个收口点的事
///    （调用方拿到 `Some(outcome)` 之后统一 `.with_log_truncated(...)`）——挪进来会让
///    "截断"这个事实只对某一条路径生效，而其余路径的 `logTruncated: false` 快照
///    结构性看不出来。
async fn finish_successful_build(
    env: &ExecEnv<'_>,
    spec: &JobSpec,
    handle: &ActiveJobHandle,
    log: &mut JobLog<'_>,
    execution_id: String,
    started_at: Instant,
) -> Option<JobResultOutcome> {
    let mgr = env.mgr;
    let runner_token = env.runner_token;
    let max_artifact_bytes = env.max_artifact_bytes;
    let job_id = (*spec.job_id).clone();

    *handle.phase.lock().await = ActivePhase::Collecting;
    // T7：collecting 是第四段状态图里的独立阶段（容器已退出、产物收集进行中），之前
    // 只更新了内存 phase、没有经 /status 上报——manager 侧只能靠 10s 后的心跳才看到，
    // 插件展示会晚一步。这里补一次即时上报（展示态 ping，同 image-build/running 的
    // 语义，stale 则放弃）。**只在真正开始收集产物时做**——只有这时"Collecting"才是
    // 如实的阶段描述，见上面 ① 和 `run_one` 里 `Err` 分支的注释。
    if check_stale(mgr.report_status(runner_token, &job_id, &execution_id, RunnerReportStatus::Collecting).await, &job_id, "collecting") {
        return None;
    }
    let ws = (*spec.workspace).clone();
    let globs = spec.artifacts.clone();
    // 【deploy-runner 真实构建验证发现，已修】"没声明产物模式"和"声明了模式但
    // 没匹配上"这两种情况必须分开判断——用 `spec.artifacts`（请求里原始声明的
    // glob 列表）是否为空来区分，不需要额外的标志位，见 `classify_collected_
    // artifacts` 的文档注释。
    let no_artifacts_declared = globs.is_empty();
    // 【2026-08-28 QA 冷启动排查实录，见 TODO.md「产物收集失败完全不留痕」】留一份
    // 走到这里之前就固定的 glob 快照给下面的日志用——`globs` 本身会被下面的 closure
    // move 走。走到这一步已经意味着 `RunOutcome::Success`，即容器已经 `exit 0`，构建本身
    // 是成功的；产物收集是它之后单独的一步，这句"构建本身成功"必须固定写进日志，
    // 因为排查者看到"job 日志是空的/failed"时天然会先怀疑构建本身，而这个方向本身
    // 就是错的——leader 自己被这个假象带偏过一次（造样本：真镜像 + `exit 0` 的假
    // gradlew + 匹配不到的 glob，排查者从空日志得出"容器启动前失败"，实际是构建早已
    // 成功、产物收集没匹配到文件，且这一步过去完全不写日志）。
    let globs_for_log = globs.clone();
    let collected = tokio::task::spawn_blocking(move || artifacts::collect(Path::new(&ws), &globs, max_artifact_bytes)).await;
    Some(match collected {
        // 【#90】产物收集若 panic，`spawn_blocking` 的 `JoinHandle.await` 返回 `Err(JoinError)`。
        // 旧代码 `.expect("产物收集任务 panic")` 会把这个 panic 顺着往上传播，静默杀掉整个
        // `slot_loop` task——而且走 Rust 默认 panic hook、不经过 tracing，只收结构化日志的采集
        // 会彻底看不见。这里把 panic 转成"这个 job 失败并正常上报"，跟"收集本身返回 Err"
        // 走同一条失败路径，不改变任何正常路径行为（`artifacts::collect` 当前没有 panic 路径，
        // 这是一道结构性护栏，不是修一个已触发的 bug）。
        Err(join_err) => {
            let reason = format!("产物收集任务 panic: {join_err}");
            log.append(&format!(
                "[forge] 构建本身已成功（容器已 exit 0），但产物收集阶段自身 panic：{join_err}；配置的 artifacts glob：{globs_for_log:?}"
            ))
            .await;
            failed_outcome(execution_id, None, reason, started_at)
        }
        Ok(Err(err)) => {
            let reason = format!("产物收集失败: {err}");
            log.append(&format!(
                "[forge] 构建本身已成功（容器已 exit 0），但产物收集阶段失败：{err}；配置的 artifacts glob：{globs_for_log:?}"
            ))
            .await;
            failed_outcome(execution_id, None, reason, started_at)
        }
        Ok(Ok(items)) => {
            // 判定要放在写日志之前拿到——只有"声明了 glob 但一个都没匹配上"才算失败
            // （`classify_collected_artifacts` 的文档注释），未声明 glob 的成功路径
            // 不需要这条日志（构建产物本来就不该有，不是需要排查的异常）。
            let matched = items.len();
            let outcome = classify_collected_artifacts(items, no_artifacts_declared, execution_id, started_at);
            if outcome.status != "succeeded" {
                log.append(&format!(
                    "[forge] 构建本身已成功（容器已 exit 0），产物收集阶段判定失败：配置的 artifacts glob：{globs_for_log:?}，实际匹配到 {matched} 个文件"
                ))
                .await;
            }
            outcome
        }
    })
}

/// 把"收集到的产物列表 → 最终 outcome"这一步单独拆出来，不是顺手重构：这段判断本身
/// 不依赖真实 docker/真实文件系统，`run_one` 剩下的部分需要真实容器才能跑到这一步，
/// 但这条分支对不对不需要真的起一次容器才能验证——拆出来才能被单测直接覆盖。
///
/// 【deploy-runner 真实构建验证发现，已修】`NO_ARTIFACT` 要拦住的是"声明了 artifacts
/// glob 模式、但一个都没匹配上"——这才是真的可疑（构建可能哪里错了，产物没生成在预期
/// 位置）。`./gradlew --version`、纯 lint、纯 test 这类任务本来就不产出任何构建产物，
/// 请求里 `artifacts` 压根没声明任何模式（`Vec` 为空）是完全合法的场景，空 glob 集对
/// 任何路径都不可能匹配（见 `artifacts::collect` 的 `GlobSetBuilder`），`items` 必然是
/// 空的——这不代表"构建出问题了"，是"这个任务本来就不该有产物"。改之前把这两种情况
/// 混在一起判成同一个 `NO_ARTIFACT failed`，容器明明 `exit 0`（真实构建成功），却被
/// 判定成失败，错误文案自己就写着"构建成功，但…"——这句话本身就暴露了判断逻辑的矛盾。
fn classify_collected_artifacts(
    items: Vec<forge_proto::generated::post_job_result_request::PostJobResultRequestArtifactsItem>,
    no_artifacts_declared: bool,
    execution_id: String,
    started_at: Instant,
) -> JobResultOutcome {
    if items.is_empty() && !no_artifacts_declared {
        return failed_outcome(execution_id, Some(PostJobResultRequestErrorCode::NoArtifact), "构建成功，但没有产物匹配 artifacts 模式".into(), started_at);
    }
    JobResultOutcome {
        status: "succeeded",
        error: None,
        error_code: None,
        artifacts: items,
        image_built: false, // T10 不做镜像构建，只 inspect 已存在的镜像
        duration_ms: started_at.elapsed().as_millis() as u64,
        execution_id,
        log_truncated: false, // 占位——调用方用 .with_log_truncated(finalize_log_truncated(&mut log).await) 补真实值，见字段文档
    }
}

/// 【reviewer 对称核对出来的真缺口，已修】`report_status` 的 `Ok(response)` 分支原来完全
/// 不看 `response.stale`——docs/runner/03「executionId 的处理」写得很明确："收到
/// `{stale: true}` 响应即表示该执行已被 manager fence（旧 epoch 或用户 force-release）——
/// 立即放弃该 job：kill 容器、清理临时文件、不重试上报、释放槽位继续 poll"。原来的代码
/// 只判 `Err`，`stale: true` 这个字段在整个 crate 里从没被读过——后果不是数据错乱（manager
/// 最终会在 `/result` 阶段正确拒绝），是**白白跑完一整次几十分钟的构建**：manager 已经判死
/// 这个 job，runner 毫不知情继续跑，跑完发 `/result` 才被拒。
///
/// 返回 `true` 表示调用方应该立即放弃（对应调用点会 `return None`）；同时负责在这里打一条
/// 日志——调用点不需要重复记录"为什么放弃"。`Err`（上报本身失败，网络/manager 不可达）
/// 仍然只是 warn 不阻断，跟原来的行为一致，不在这次修复范围内（那是另一个问题：瞬时上报
/// 失败不该让构建整个放弃，"展示态 ping"允许丢）。
fn check_stale(result: Result<PostJobStatusResponse>, job_id: &str, phase: &str) -> bool {
    match result {
        Ok(resp) if resp.stale == Some(true) => {
            tracing::info!(job_id, phase, "status 上报被 manager 标记 stale（execution 已被 fence：旧 epoch 或 force-release），放弃该 job，不再继续执行或上报 result");
            true
        }
        Ok(_) => false,
        Err(err) => {
            tracing::warn!(job_id, phase, error = %err, "上报 status 失败，不影响构建继续（result 上报是必达的那一层）");
            false
        }
    }
}

fn failed_outcome(execution_id: String, error_code: Option<PostJobResultRequestErrorCode>, error: String, started_at: Instant) -> JobResultOutcome {
    JobResultOutcome {
        status: "failed",
        error: Some(error),
        error_code,
        artifacts: vec![],
        image_built: false,
        duration_ms: started_at.elapsed().as_millis() as u64,
        execution_id,
        log_truncated: false, // 占位——调用方用 .with_log_truncated(finalize_log_truncated(&mut log).await) 补真实值，见字段文档
    }
}

fn canceled_outcome(execution_id: String, started_at: Instant) -> JobResultOutcome {
    JobResultOutcome {
        status: "canceled",
        error: None,
        error_code: None,
        artifacts: vec![],
        image_built: false,
        duration_ms: started_at.elapsed().as_millis() as u64,
        execution_id,
        log_truncated: false, // 占位——调用方用 .with_log_truncated(finalize_log_truncated(&mut log).await) 补真实值，见字段文档
    }
}

// `pub(crate)` 而不是私有：C1 跨模块用例（`api/log_view.rs::tests`）要复用这里的确定性脚手架，
// 才能让 exec 侧"跑一次早退"与 api 侧"用同一个 registry 起读者"落在**同一个现场**上。
// 仅测试构建可见，且只导出下面那一个薄包装（见 `run_early_return_with_shared_log_context`）——
// 不要把别的测试内部件顺手改成 `pub(crate)`。
#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use std::path::PathBuf;

    use super::*;
    use docker_plan::{StepKind, StepResult};
    use executor::ExecutionError;

    /// 【deploy-runner 真实构建验证发现的真实 bug，回归测试】`./gradlew --version`、纯
    /// lint、纯 test 这类任务请求里根本不声明任何 `artifacts` glob 模式——容器真实
    /// `exit 0`（构建成功），产物收集结果必然是空的（空 glob 集不可能匹配任何路径），
    /// 这不该被判成 `NO_ARTIFACT failed`。
    #[test]
    fn classify_collected_artifacts_succeeds_when_no_artifact_patterns_were_declared() {
        let outcome = classify_collected_artifacts(vec![], true, "exe_noartifacts0001".to_string(), Instant::now());
        assert_eq!(outcome.status, "succeeded", "没有声明任何 artifacts 模式时应该判成功，不是 NO_ARTIFACT");
        assert!(outcome.error.is_none());
        assert!(outcome.error_code.is_none());
        assert!(outcome.artifacts.is_empty());
    }

    /// 上一条测试证明了"没声明模式时不该误判失败"，这条锁住这次修复之前就该成立、也必须
    /// 继续成立的另一半：真的声明了 artifacts 模式、但一个都没匹配上（构建可能哪里错了，
    /// 产物没生成在预期位置）——这种情况**仍然应该**判 `NO_ARTIFACT failed`，不能因为
    /// 这次修复而连这条也放过了。
    #[test]
    fn classify_collected_artifacts_still_fails_with_no_artifact_when_patterns_were_declared_but_nothing_matched() {
        let outcome = classify_collected_artifacts(vec![], false, "exe_noartifacts0002".to_string(), Instant::now());
        assert_eq!(outcome.status, "failed");
        assert_eq!(outcome.error_code, Some(PostJobResultRequestErrorCode::NoArtifact));
        assert!(
            outcome.error.as_deref().unwrap_or_default().contains("没有产物匹配"),
            "错误信息应该说明是模式没匹配上: {:?}",
            outcome.error
        );
    }

    /// 【门禁四轮复核发现的 T29 回归，反证测试】`relay.enabled=true`（构建显式声明要流量
    /// 代理）但 runner Iroh 未启用（`sessions=None`）时，`select_relay_proxy` 必须失败
    /// `NetworkSessionRequired`，不能静默放构建不带代理直跑——那是 T29 退役 legacy WS
    /// relay 时引入的静默降级（prefer 只打 info! 后直跑），会产出一个「绿色但依赖来源
    /// 不对」的构建产物（本该走内网 Nexus 的依赖静默从公网镜像解析成功）。
    #[tokio::test]
    async fn select_relay_proxy_fails_network_session_required_when_iroh_disabled() {
        let outcome = match select_relay_proxy(None, "job_x", "exe_x".to_string(), Instant::now()).await {
            Ok(_) => panic!("relay 声明了但 runner Iroh 未启用，必须失败，不能静默降级成不带代理直跑"),
            Err(outcome) => outcome,
        };
        assert_eq!(outcome.status, "failed");
        assert_eq!(outcome.error_code, Some(PostJobResultRequestErrorCode::NetworkSessionRequired));
        assert!(
            outcome.error.as_deref().unwrap_or_default().contains("Iroh 未启用"),
            "错误信息应该说明是 runner Iroh 未启用: {:?}",
            outcome.error
        );
    }

    /// 【task A：relay 已起、之后被判 stale ⇒ 代理任务必须被收掉（RAII）】
    ///
    /// 现场：`run_one` 把代理句柄放进 `relay_session: Option<(u16, ProxyRuntime)>`，而收口只在
    /// 函数结尾那一处 `runtime.shutdown().await`。**"relay 起来了之后某次上报才被判 stale"**
    /// 那条路径是 `let Some(outcome) = dispatched else { return None }`——它提前 return，
    /// 于是代理任务被留在后台：任务还在跑、join handle 已被丢弃，日志里一行都不会有。
    ///
    /// 这条测试**复刻那条提前返回的控制流形态**（同一个 `Option<(u16, ProxyRuntime)>` 持有方式 +
    /// 同一个 early return），断言代理任务确实被中止。观测点用通道而不是计时/睡眠：把发送端搬进
    /// 任务，任务被 abort ⇒ future 被丢弃 ⇒ 发送端析构 ⇒ `recv()` 返回 `None`。这**只在**中止
    /// 真的发生时才成立，且不依赖调度顺序，所以是确定性的。
    ///
    /// ⚠️ 诚实边界：这是**控制流形态级**的测试（真实路径需要活的 Iroh session 才能驱动），
    /// 它锁的是"提前返回也会收口"这个性质；真正的保证来自 `Drop` 覆盖所有出口这一结构事实。
    #[tokio::test]
    async fn stale_after_relay_early_return_aborts_the_proxy() {
        /// 与 `run_one` 同形：先持有 relay，再走 stale 的提前返回（**不调 shutdown**）。
        async fn run_one_shaped(relay_session: Option<(u16, ProxyRuntime)>) -> Option<&'static str> {
            let dispatched: Option<&'static str> = None; // 某次上报收到 {stale:true}
            let Some(outcome) = dispatched else {
                return None; // ← 修复前就是这条：代理任务留后台且什么都不响
            };
            drop(relay_session);
            Some(outcome)
        }

        let (runtime, mut closed) = spy_proxy_runtime();
        assert_eq!(run_one_shaped(Some((1234, runtime))).await, None);
        assert!(
            matches!(wait_for_sender_drop(&mut closed).await, Ok(None)),
            "relay 已起之后被判 stale 的提前返回也必须中止代理任务（RAII），不能留它在后台"
        );
    }

    /// 上一条的底座：`Drop` 本身就把任务 abort 掉（不经过任何显式 `shutdown()`）。
    #[tokio::test]
    async fn proxy_runtime_drop_aborts_the_iroh_task() {
        let (runtime, mut closed) = spy_proxy_runtime();
        drop(runtime);
        assert!(matches!(wait_for_sender_drop(&mut closed).await, Ok(None)), "Drop 必须 abort 代理任务");
    }

    /// 等"任务的 future 被丢弃 ⇒ 通道发送端析构"。**正确实现下它是立即返回的**；那个 5 秒上限
    /// 只服务失败路径：没有它，变异（把 `Drop` 改成不收口）会让测试**挂住**而不是变红——
    /// 挂住的套件比一条红断言难排查得多，而"红在哪一条断言上"本身就是判别力的证据。
    async fn wait_for_sender_drop(
        closed: &mut tokio::sync::mpsc::Receiver<()>,
    ) -> Result<Option<()>, tokio::time::error::Elapsed> {
        tokio::time::timeout(std::time::Duration::from_secs(5), closed.recv()).await
    }

    /// 造一个"可观测是否被中止"的 `ProxyRuntime`。任务的 future 里拿着通道发送端：
    /// 被 abort ⇒ future 丢弃 ⇒ 发送端析构 ⇒ 接收端 `recv()` 变 `None`。**不用 sleep**，
    /// 也不断言"多久之内"，所以没有时序竞态。
    fn spy_proxy_runtime() -> (ProxyRuntime, tokio::sync::mpsc::Receiver<()>) {
        let (tx, rx) = tokio::sync::mpsc::channel::<()>(1);
        let task = tokio::spawn(async move {
            let _sender_kept_alive_until_cancelled = tx;
            std::future::pending::<()>().await
        });
        (ProxyRuntime::Iroh(task), rx)
    }

    /// 【team-lead 指出的回归测试缺口】`run_job()` 里 `active.remove(&job_id)` 挪到
    /// `report_result_until_accepted()` 返回之后这条修复，正确性依赖一个前提：
    /// "该函数返回即代表拿到确定结果（accepted 或 permanently rejected）"。这个前提本身
    /// 不能只靠读代码信一次——以后如果有人在这条路径上加一个提前 return、或者某个 `?`
    /// 提前把错误传播出去，`active` 就会被提前摘掉，而表现会跟修复前一模一样（job 被误判
    /// EXECUTION_LOST，没有任何报错），是那种"重构后悄悄退回原状"的典型坑。
    ///
    /// 用一个只 accept、手写最小 HTTP/1.1 响应的假 manager：第一次 `/result` 上报故意回
    /// 500（逼 `report_result_until_accepted` 内部走一次真实的 backoff 重试），断言这段
    /// "上报还在重试"的窗口期内 `active_jobs` 仍然包含这个 job_id；第二次 `/result` 回
    /// 200 accepted 之后，断言 `run_job()` 返回时 `active_jobs` 已经不再包含它。
    ///
    /// 断言对准的是"上报未决时 active 是否还在"这个性质本身，不是"remove 写在第几行"——
    /// 以后重构这段代码，只要这个性质还成立，这条测试就不会因为纯粹挪代码位置而变噪音。
    ///
    /// 【#88 评估结论（覆盖边界，非当前 bug）】这条测试只锁了 `Accepted`（`Some`）这一条
    /// 返回路径——假 manager 永远回 500→200，从不回 4xx。`PermanentlyRejected`（`None`）
    /// 路径下"返回后 active 也摘掉"这个性质没有对应断言。但 `ReportResultOutcome` 目前只有
    /// 这两个变体，且 `report_result_until_accepted` 里的 `match` 是穷尽的——将来加第三个
    /// 变体时，编译器会先逼你补 match 分支（"忘了处理新变体"这类一定会被抓），真正漏不出去
    /// 的是"新变体被处理成提前 return、导致 active 提前摘掉"这种语义级回归，那要等到有人
    /// 真的加变体、且加变体的目的是引入第三条终态路径时，再补一条 `None` 路径的断言。结论：
    /// 覆盖边界清楚、残余风险窄（需要"加变体 + 加错语义"两个动作叠加才触发），现在不补。
    #[tokio::test]
    async fn active_job_stays_registered_until_result_report_is_settled() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口失败");
        let addr = listener.local_addr().expect("读取本地地址失败");
        let result_attempts = AtomicUsize::new(0);

        // 假 manager：只处理这次 run_job() 会真正发出的两类请求——
        // 1) report_status 的 image-build 展示态 ping（`/v1/jobs/{id}/status`）：随便回 200 {}，
        //    这条请求失败只会被 warn 一下，不影响主流程，不用精确模拟。
        // 2) report_result（`/v1/jobs/{id}/result`）：第一次回 500（制造一次真实重试），
        //    第二次回 200 {"accepted":true}。
        // 预期总共 3 次请求（1 次 status + 2 次 result），处理完这些就退出，作为
        // tokio::join! 里一个会自然结束的分支。
        let server = async {
            for _ in 0..3 {
                let (mut socket, _) = listener.accept().await.expect("accept 失败");
                let (method, path) = read_request_line(&mut socket).await;
                let _ = method;
                let body = if path.ends_with("/result") {
                    let attempt = result_attempts.fetch_add(1, Ordering::SeqCst);
                    if attempt == 0 {
                        write_response(&mut socket, 500, r#"{"error":"boom","code":"INTERNAL"}"#).await;
                        continue;
                    }
                    json!({ "accepted": true }).to_string()
                } else {
                    "{}".to_string()
                };
                write_response(&mut socket, 200, &body).await;
            }
        };

        let mgr = ManagerClient::new(format!("http://{addr}"));
        let tmp = std::env::temp_dir().join(format!(
            "forge-runner-test-active-timing-{}-{}",
            std::process::id(),
            addr.port()
        ));
        let workspace = tmp.join("ws");
        let log_dir = tmp.join("logs");

        let facts = SlotFacts {
            cpus: "1".into(),
            docker_cpus_arg: None,
            cpuset: "0".into(),
            docker_cpuset_arg: None,
            memory_mb: "512".into(),
            docker_memory_arg: None,
        };

        let workspace_store = WorkspaceStore::new(workspace.clone());
        let log_broadcast = logs::LogBroadcastRegistry::new();
        let env = ExecEnv {
            mgr: &mgr,
            runner_token: "test-runner-token",
            runner_id: "test-runner-id",
            workspace_root: &workspace,
            log_dir: &log_dir,
            facts: &facts,
            max_artifact_bytes: 1_000_000,
            max_log_bytes: u64::MAX,
            timeouts: ExecutionTimeouts::default(),
            workspace_store: &workspace_store,
            sessions: None,
            proxy_advertise_addr: "host.docker.internal",
            owner: crate::ownership::WorkspaceOwner::default(),
            log_broadcast: &log_broadcast,
            executor: std::sync::Arc::new(docker::DockerExecutor::default()),
            artifact_base_store: std::sync::Arc::new(artifact_base_store::ArtifactBaseStore::with_defaults(&workspace)),
        };

        // image tag 刻意起一个本机不可能存在的名字——ensure_image_present 会很快失败
        // （纯本地 `docker image inspect`，不会真的去拉镜像），让 run_one() 走
        // failed_outcome 那条路径直接进入"落盘 + 上报"阶段，不需要真的跑 docker run。
        let spec: JobSpec = serde_json::from_value(json!({
            "jobId": "job_activetiming0001",
            "executionId": "exe_activetiming0001",
            "jobSecret": "test-secret",
            "projectId": "prj_activetiming0001",
            "project": "forge-runner-unittest/active-timing",
            "workspace": workspace.to_string_lossy(),
            "reservationId": "rsv_activetiming00001",
            "image": { "source": "registry", "image": "forge-runner-unittest-ghost", "tag": "forge-runner-unittest-ghost-tag-does-not-exist" },
            "command": ["true"],
            "artifacts": [],
            "mounts": [],
            "dockerArgs": {},
            "env": {},
            "limits": { "maxArtifactBytes": 1_000_000 }
        }))
        .expect("构造测试用 JobSpec 失败");

        let active: ActiveJobs = new_active_jobs();
        let job_id = (*spec.job_id).clone();

        let runner = run_job(env, spec, active.clone());

        let checker = async {
            // 200ms 足够让第一次 /status 和第一次 /result（500）走完一轮真实网络往返
            // （本机 loopback，通常几毫秒量级），同时远小于 Backoff 的 1s 初始退避——
            // 这个时间点必然落在"第一次 /result 已失败、第二次还没发出"的重试等待窗口内。
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let mid_retry = active.lock().await.contains_key(&job_id);
            assert!(
                mid_retry,
                "上报还在退避重试期间，job 应该仍然留在 active_jobs 里（否则心跳会漏报，\
                 触发 manager 侧的 EXECUTION_LOST 误判——这正是本次要修的那个 bug）"
            );
        };

        tokio::join!(server, runner, checker);

        assert!(
            !active.lock().await.contains_key(&job_id),
            "report_result_until_accepted() 已经拿到确定结果（accepted），\
             run_job() 返回后 active_jobs 里不应该还留着这个 job_id"
        );

        // 这次 run_job() 走的是 failed_outcome（坏 image tag → ensure_image_present 失败），
        // `outcome.status == "succeeded"` 的落盘分支不应该被触发——一个失败构建没有产物，
        // 落一份空清单没有任何读者会用（见 exec/artifact_manifest.rs 落盘调用点的注释）。
        assert!(
            !log_dir.join(format!("{job_id}.artifacts.json")).exists(),
            "失败的构建不应该落产物清单——artifacts.json 只应该在 status == \"succeeded\" 时才写"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// **2026-08-27 真机事故复盘的核心回归测试**：一台连不上 Docker daemon 的 runner，job
    /// 领到后 14 秒失败、job 日志文件 0 字节、`runner.log` 里也没有任何错误行——排查者只能
    /// SSH 上机器逐台比对用户组才找到根因。这里用同一种"容器启动前失败"（`ensure_image_present`
    /// 对一个必然不存在的 image tag 报错，`run_container` 从未被调用，走的正是"零构建输出"
    /// 这条路径）验证修复：`run_one` 现在必须在返回 `failed_outcome` 之前把失败原因写进这次
    /// 执行的 job 日志文件，`forge logs <jobId>`（`exec::logs::read_from`）能读到具体原因，
    /// 不再是"还没有日志输出"。
    #[tokio::test]
    async fn run_job_writes_the_failure_reason_into_the_job_log_when_it_fails_before_the_container_starts() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口失败");
        let addr = listener.local_addr().expect("读取本地地址失败");

        // 假 manager：这次 run_job() 会发 1 次 `/status`（image-build 展示态 ping）+ 1 次
        // `/result`（failed 终态上报）——都回 200，不需要模拟重试，专注测 job 日志文件本身。
        let server = async {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.expect("accept 失败");
                let (_, path) = read_request_line(&mut socket).await;
                let body = if path.ends_with("/result") { r#"{"accepted":true}"# } else { "{}" };
                write_response(&mut socket, 200, body).await;
            }
        };

        let mgr = ManagerClient::new(format!("http://{addr}"));
        let tmp = std::env::temp_dir().join(format!("forge-runner-test-job-log-preflight-failure-{}-{}", std::process::id(), addr.port()));
        let workspace = tmp.join("ws");
        let log_dir = tmp.join("logs");

        let facts = SlotFacts {
            cpus: "1".into(),
            docker_cpus_arg: None,
            cpuset: "0".into(),
            docker_cpuset_arg: None,
            memory_mb: "512".into(),
            docker_memory_arg: None,
        };
        let workspace_store = WorkspaceStore::new(workspace.clone());
        let log_broadcast = logs::LogBroadcastRegistry::new();
        let env = ExecEnv {
            mgr: &mgr,
            runner_token: "test-runner-token",
            runner_id: "test-runner-id",
            workspace_root: &workspace,
            log_dir: &log_dir,
            facts: &facts,
            max_artifact_bytes: 1_000_000,
            max_log_bytes: u64::MAX,
            timeouts: ExecutionTimeouts::default(),
            workspace_store: &workspace_store,
            sessions: None,
            proxy_advertise_addr: "host.docker.internal",
            owner: crate::ownership::WorkspaceOwner::default(),
            log_broadcast: &log_broadcast,
            executor: std::sync::Arc::new(docker::DockerExecutor::default()),
            artifact_base_store: std::sync::Arc::new(artifact_base_store::ArtifactBaseStore::with_defaults(&workspace)),
        };

        // 同样是一个本机必然不存在的 image tag——`ensure_image_present` 会很快失败，
        // `run_container` 从未被调用，容器从未创建，正是真机事故的那种失败形态。
        let spec: JobSpec = serde_json::from_value(json!({
            "jobId": "job_logpreflight0001",
            "executionId": "exe_logpreflight0001",
            "jobSecret": "test-secret",
            "projectId": "prj_logpreflight0001",
            "project": "forge-runner-unittest/log-preflight-failure",
            "workspace": workspace.to_string_lossy(),
            "reservationId": "rsv_logpreflight00001",
            "image": { "source": "registry", "image": "forge-runner-unittest-ghost", "tag": "forge-runner-unittest-ghost-tag-does-not-exist" },
            "command": ["true"],
            "artifacts": [],
            "mounts": [],
            "dockerArgs": {},
            "env": {},
            "limits": { "maxArtifactBytes": 1_000_000 }
        }))
        .expect("构造测试用 JobSpec 失败");

        let active: ActiveJobs = new_active_jobs();
        let job_id = (*spec.job_id).clone();

        let joined = tokio::time::timeout(std::time::Duration::from_secs(10), async { tokio::join!(server, run_job(env, spec, active.clone())) }).await;
        assert!(joined.is_ok(), "run_job 在 10 秒内没有跑完——docker image inspect 本身不该这么慢");

        let lines = logs::read_from(&log_dir, &job_id, 1).await.expect("读取 job 日志文件失败");
        assert!(
            !lines.is_empty(),
            "容器启动前失败（镜像检查失败）时，job 日志文件不应该是空的——这正是真机事故的症状：\
             `forge logs` 说'还没有日志输出'，只能 SSH 上机器排查"
        );
        let joined_text = lines.iter().map(|l| l.line.as_str()).collect::<Vec<_>>().join("\n");
        assert!(
            joined_text.contains("docker image inspect") || joined_text.contains("镜像"),
            "job 日志里应该能看到跟镜像检查失败相关的具体原因，实际日志内容: {joined_text}"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 【2026-08-28 workspace 属主生产缺陷的核心回归】Gradle 报 "Failed to create parent
    /// directory '/srv/forge/ws/.../src/.gradle'" 那次事故的形态：目录存在、构建容器
    /// （--user 1000:1000）写不进。这条测试验证三件事：
    ///
    /// 1. **fail-fast**：探针在 `docker run` 之前判 job 失败——image tag 故意用必然不存在的
    ///    ghost：探针放在 ensure_image_present **之前**，正确行为下 ensure_image_present
    ///    根本不会被调用。这也自带区分力（§㊸ 的笨实现自查）：如果探针被删掉/失效，这个
    ///    job 会以 `IMAGE_FAILED` 失败——errorCode 断言立刻把它打死，不存在"探针静默失效
    ///    但测试仍绿"的形态。
    /// 2. **errorCode 是新协议码** `WORKSPACE_NOT_WRITABLE`，不是裸 error=null（manager 的
    ///    picker 依赖结构化 errorCode 做"换机器"决策，null 会被当成编译错继续粘住坏机器）。
    /// 3. **job 日志里能读到人话**：错误信息点出"目录与容器身份不匹配"并带容器 uid 与目录
    ///    属主——不是让排查者去猜 "Failed to create parent directory" 是什么意思。
    ///
    /// 测试手法：dockerArgs.user 写成**当前测试进程的身份**（uid:gid）——探针走"runner ==
    /// 容器身份"的直接试写主路径，把目录 mode 设成 0o555（owner 无 w 位），当前身份必然
    /// 写不进。不依赖 root、不依赖真的起容器，CI 有完全区分力。
    #[tokio::test]
    async fn run_job_fails_with_workspace_not_writable_before_docker_run_when_the_container_identity_cannot_write_the_workspace() {
        use std::os::unix::fs::PermissionsExt;
        // root 下"0o555 + 当前进程身份"造不出不可写（root 绕过 DAC，CI 的 rust job 就是
        // root——2026-08-28 CI 五连红的直接原因之一）——整条跳过，理由见
        // ownership::root_bypasses_dac_skip 的文档。跳过不是削弱：这条测试在非 root
        // 开发机上完整运行；root 形态下"探针必须拦住不可写"由
        // child_identity_probe_really_drops_to_another_uid_when_running_as_root 的
        // 负例（root 属主目录 + uid 1234）覆盖同一不变量。
        if crate::ownership::root_bypasses_dac_skip(
            "run_job_fails_with_workspace_not_writable_before_docker_run_when_the_container_identity_cannot_write_the_workspace",
        ) {
            return;
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口失败");
        let addr = listener.local_addr().expect("读取本地地址失败");
        let captured_result_body: std::sync::Arc<tokio::sync::Mutex<Option<String>>> = std::sync::Arc::new(tokio::sync::Mutex::new(None));

        // 假 manager：这条路径只发一次请求（/result 终态上报）——探针在第一次 /status
        // 展示态 ping 之前就把 job 判死了。捕获 /result 的请求体，断言 errorCode。
        let server = {
            let captured = captured_result_body.clone();
            async move {
                let (mut socket, _) = listener.accept().await.expect("accept 失败");
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let headers_end = loop {
                    let n = socket.read(&mut chunk).await.expect("读取请求失败");
                    assert!(n > 0, "连接在读完请求头之前被对端关闭");
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let header_text = String::from_utf8_lossy(&buf[..headers_end]).to_string();
                let content_length: usize = header_text
                    .lines()
                    .find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().to_string()))
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                let mut body = buf[headers_end..].to_vec();
                while body.len() < content_length {
                    let n = socket.read(&mut chunk).await.expect("读取请求体失败");
                    assert!(n > 0, "连接在读完请求体之前被对端关闭");
                    body.extend_from_slice(&chunk[..n]);
                }
                *captured.lock().await = Some(String::from_utf8_lossy(&body).to_string());
                write_response(&mut socket, 200, r#"{"accepted":true}"#).await;
            }
        };

        let mgr = ManagerClient::new(format!("http://{addr}"));
        let tmp = std::env::temp_dir().join(format!("forge-runner-test-job-ws-not-writable-{}-{}", std::process::id(), addr.port()));
        let workspace = tmp.join("ws/src");
        let log_dir = tmp.join("logs");
        std::fs::create_dir_all(&workspace).expect("预建 workspace 目录失败");
        std::fs::set_permissions(&workspace, std::fs::Permissions::from_mode(0o555)).expect("设 0o555 失败");

        let facts = SlotFacts {
            cpus: "1".into(),
            docker_cpus_arg: None,
            cpuset: "0".into(),
            docker_cpuset_arg: None,
            memory_mb: "512".into(),
            docker_memory_arg: None,
        };

        let workspace_store = WorkspaceStore::new(tmp.join("ws"));
        let log_broadcast = logs::LogBroadcastRegistry::new();
        let env = ExecEnv {
            mgr: &mgr,
            runner_token: "test-runner-token",
            runner_id: "test-runner-id",
            workspace_root: &tmp.join("ws"),
            log_dir: &log_dir,
            facts: &facts,
            max_artifact_bytes: 1_000_000,
            max_log_bytes: u64::MAX,
            timeouts: ExecutionTimeouts::default(),
            workspace_store: &workspace_store,
            sessions: None,
            proxy_advertise_addr: "host.docker.internal",
            log_broadcast: &log_broadcast,
            owner: crate::ownership::WorkspaceOwner::default(),
            executor: std::sync::Arc::new(docker::DockerExecutor::default()),
            artifact_base_store: std::sync::Arc::new(artifact_base_store::ArtifactBaseStore::with_defaults(&tmp.join("ws"))),
        };

        // dockerArgs.user = 当前测试进程身份：探针走"直接试写"主路径（euid == 容器 uid），
        // 0o555 目录必然 EACCES。ghost image tag 保证"探针若失效会变成 IMAGE_FAILED"这个
        // 区分器成立（见函数文档第 1 点）。
        let (euid, egid) = crate::ownership::current_identity();
        let spec: JobSpec = serde_json::from_value(json!({
            "jobId": "job_wsnotwritable01",
            "executionId": "exe_wsnotwritable01",
            "jobSecret": "test-secret",
            "projectId": "prj_wsnotwritable01",
            "project": "forge-runner-unittest/ws-not-writable",
            "workspace": workspace.to_string_lossy(),
            "reservationId": "rsv_wsnotwritable001",
            "image": { "source": "registry", "image": "forge-runner-unittest-ghost", "tag": "forge-runner-unittest-ghost-tag-does-not-exist" },
            "command": ["true"],
            "artifacts": [],
            "mounts": [],
            "dockerArgs": { "user": format!("{euid}:{egid}") },
            "env": {},
            "limits": { "maxArtifactBytes": 1_000_000 }
        }))
        .expect("构造测试用 JobSpec 失败");

        let active: ActiveJobs = new_active_jobs();
        let job_id = (*spec.job_id).clone();

        let joined = tokio::time::timeout(std::time::Duration::from_secs(10), async { tokio::join!(server, run_job(env, spec, active.clone())) }).await;
        assert!(joined.is_ok(), "run_job 在 10 秒内没有跑完——探针是纯本地 fs 操作，不该慢");

        // ② /result 上报的 errorCode 必须是结构化的 WORKSPACE_NOT_WRITABLE。
        let body = captured_result_body.lock().await.clone().expect("/result 请求应该被捕获到");
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("/result 请求体应该是合法 JSON");
        assert_eq!(parsed["status"], "failed", "探针失败应判 failed，实际请求体: {body}");
        assert_eq!(parsed["errorCode"], "WORKSPACE_NOT_WRITABLE", "errorCode 必须是结构化错误码（manager picker 靠它换机器），实际请求体: {body}");

        // ③ job 日志里必须能读到人话——错误信息点出真因并带事实字段。
        // 【断言强度】「标签+值」整体子串（值由测试自己 stat 真值拼进去），不是裸
        // contains("属主")——模板里本来就印着这几个字，值丢了裸 contains 照样绿。
        let lines = logs::read_from(&log_dir, &job_id, 1).await.expect("读取 job 日志文件失败");
        let joined_text = lines.iter().map(|l| l.line.as_str()).collect::<Vec<_>>().join("\n");
        use std::os::unix::fs::MetadataExt;
        let ws_md = std::fs::symlink_metadata(&workspace).unwrap();
        assert!(joined_text.contains("不匹配"), "job 日志应该点出「目录与构建容器身份不匹配」这个真因，实际: {joined_text}");
        assert!(
            joined_text.contains(&format!("--user {euid}:{egid}")),
            "容器目标身份必须「--user uid:gid」原样出现，实际: {joined_text}"
        );
        assert!(
            joined_text.contains(&format!("runner 进程身份 uid {euid}")),
            "runner 进程身份必须「标签+值」整体出现（{euid}）——五台验收逐台对照的分界线字段，实际: {joined_text}"
        );
        assert!(
            joined_text.contains(&format!("目录属主 {}:{}", ws_md.uid(), ws_md.gid())),
            "目录属主必须「标签+值」整体出现（stat 真值 {}:{}），实际: {joined_text}",
            ws_md.uid(),
            ws_md.gid(),
        );
        assert!(
            joined_text.contains(&format!("mode {:o}", ws_md.permissions().mode() & 0o777)),
            "目录权限位必须「标签+值」整体出现（stat 真值 {:o}），实际: {joined_text}",
            ws_md.permissions().mode() & 0o777,
        );
        assert!(joined_text.contains("workspace_uid"), "job 日志应该给出下一步动作（检查 workspace_uid 配置），实际: {joined_text}");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 【2026-08-28 QA 冷启动排查实录，见 TODO.md「产物收集失败完全不留痕」】跟上面那条
    /// "容器启动前失败"正好是镜子对称的另一半：**容器真的跑成功了**（这里用 `alpine:3.19`
    /// + `true` 复刻 QA 造的"必然成功的假 gradlew"），但配置的 `artifacts` glob 在空 workspace
    /// 里必然一个文件都匹配不到——这正是 leader 当天被带偏方向的那个样本形状。旧代码在这
    /// 里直接返回 `NO_ARTIFACT failed`，一个字都不往 job 日志里写，`forge logs` 看到的还是
    /// "还没有日志输出"，排查者只能靠猜——而这次猜的方向恰恰是错的（"容器没起来"），因为
    /// 唯一的信号来源（空日志）跟"构建早就成功、只是产物没收上来"这个真相长得一模一样。
    /// 这条测试要真的跑一次 docker（不是 mock）：`classify_collected_artifacts` 本身已经被
    /// 单测覆盖了分类逻辑对不对，这里要验证的是"分类结果是 failed 时，日志文件里能不能读到
    /// 三件事"，这必须走真实 `run_job` 全链路才能验证，跳不过去。
    #[tokio::test]
    async fn run_job_writes_build_succeeded_and_glob_details_into_the_job_log_when_no_artifact_matches() {
        // 【前提检查：本机得有 docker】这条测试的前提是"能真的起一个 alpine:3.19 容器跑
        // true"——CI 的 rust job 容器里没有 docker（2026-08-28 infra 核实），前提不成立，
        // 整条跳过（跟 root 门控同一个原则：前提造不出来就诚实跳过，不削弱断言）。有
        // docker 的开发机完整运行；"docker 不可达时的失败信息"路径由上面那条 ghost-image
        // 测试在无 docker 环境下也覆盖（它断言的正是 docker 自己的报错文本）。
        if !docker_available_for_tests() {
            eprintln!(
                "跳过 run_job_writes_build_succeeded_and_glob_details_into_the_job_log_when_no_artifact_matches：\
                 本环境没有可用的 docker daemon（CI 的 rust job 容器即如此）——这条测试的前提\
                 是真起一个 alpine 容器，前提不成立。这不是功能缺陷。"
            );
            return;
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口失败");
        let addr = listener.local_addr().expect("读取本地地址失败");

        // 假 manager：这条路径会走 3 次展示态 ping（image-build、running、collecting）+
        // 1 次 `/result`（succeeded 终态本该是这样，但产物没匹配上会被 classify 成 failed
        // 终态）——都回 200。
        let server = async {
            for _ in 0..4 {
                let (mut socket, _) = listener.accept().await.expect("accept 失败");
                let (_, path) = read_request_line(&mut socket).await;
                let body = if path.ends_with("/result") { r#"{"accepted":true}"# } else { "{}" };
                write_response(&mut socket, 200, body).await;
            }
        };

        let mgr = ManagerClient::new(format!("http://{addr}"));
        let tmp = std::env::temp_dir().join(format!("forge-runner-test-job-log-no-artifact-{}-{}", std::process::id(), addr.port()));
        let workspace = tmp.join("ws");
        let log_dir = tmp.join("logs");

        let facts = SlotFacts {
            cpus: "1".into(),
            docker_cpus_arg: None,
            cpuset: "0".into(),
            docker_cpuset_arg: None,
            memory_mb: "512".into(),
            docker_memory_arg: None,
        };
        let workspace_store = WorkspaceStore::new(workspace.clone());
        let log_broadcast = logs::LogBroadcastRegistry::new();
        let env = ExecEnv {
            mgr: &mgr,
            runner_token: "test-runner-token",
            runner_id: "test-runner-id",
            workspace_root: &workspace,
            log_dir: &log_dir,
            facts: &facts,
            max_artifact_bytes: 1_000_000,
            max_log_bytes: u64::MAX,
            timeouts: ExecutionTimeouts::default(),
            workspace_store: &workspace_store,
            sessions: None,
            proxy_advertise_addr: "host.docker.internal",
            owner: crate::ownership::WorkspaceOwner::default(),
            log_broadcast: &log_broadcast,
            executor: std::sync::Arc::new(docker::DockerExecutor::default()),
            artifact_base_store: std::sync::Arc::new(artifact_base_store::ArtifactBaseStore::with_defaults(&workspace)),
        };

        // `alpine:3.19` 是这台机器上真实缓存过的小镜像，`true` 是真实存在的可执行文件——
        // 容器会真的 `exit 0`，不写任何文件进 workspace。`artifacts` 声明的 glob 因此必然
        // 一个都匹配不上，跟 QA 的造法（真镜像 + `exit 0` 假 gradlew + 匹配不到的 glob）同构。
        let workspace_dir = workspace.join("src");
        let spec: JobSpec = serde_json::from_value(json!({
            "jobId": "job_lognoartifact0001",
            "executionId": "exe_lognoartifact0001",
            "jobSecret": "test-secret",
            "projectId": "prj_lognoartifact0001",
            "project": "forge-runner-unittest/log-no-artifact",
            "workspace": workspace_dir.to_string_lossy(),
            "reservationId": "rsv_lognoartifact00001",
            "image": { "source": "registry", "image": "alpine", "tag": "alpine:3.19" },
            "command": ["true"],
            "artifacts": ["build/outputs/*.apk"],
            "mounts": [],
            "dockerArgs": {},
            "env": {},
            "limits": { "maxArtifactBytes": 1_000_000 }
        }))
        .expect("构造测试用 JobSpec 失败");

        let active: ActiveJobs = new_active_jobs();
        let job_id = (*spec.job_id).clone();

        let joined = tokio::time::timeout(std::time::Duration::from_secs(30), async { tokio::join!(server, run_job(env, spec, active.clone())) }).await;
        assert!(joined.is_ok(), "run_job 在 30 秒内没有跑完——起一个 alpine 容器跑 true 不该这么慢");

        let lines = logs::read_from(&log_dir, &job_id, 1).await.expect("读取 job 日志文件失败");
        let joined_text = lines.iter().map(|l| l.line.as_str()).collect::<Vec<_>>().join("\n");
        assert!(
            !lines.is_empty(),
            "构建成功、只是产物没匹配上时，job 日志文件不应该是空的——这正是 leader 当天\
             被带偏方向的那个症状：`forge logs` 说'还没有日志输出'，看起来像容器没起来"
        );
        assert!(
            joined_text.contains("构建本身已成功") || joined_text.contains("exit 0"),
            "① 日志里必须能看出构建本身是成功的，挡住'是不是构建挂了'这个错误方向，实际日志: {joined_text}"
        );
        assert!(
            joined_text.contains("build/outputs/*.apk"),
            "② 日志里必须能看到配置的 artifacts glob 是什么，实际日志: {joined_text}"
        );
        assert!(
            joined_text.contains("匹配到 0 个文件"),
            "③ 日志里必须明说实际匹配到几个文件（这里是 0 个），实际日志: {joined_text}"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 【2026-08-25 真机回归，反证测试】`report_workspace_state` 曾经把 `WsKey.workspace_tag`
    /// 和上报请求里的 `workspaceTag` 都写死成跟这次构建实际用的 workspaceTag 无关的值
    /// （前者是 `None`，退化成用 project 名当分片；后者直接传 project 名）——manager 收到的
    /// `workspaceTag` 因此永远不是真正的分片 id，`workspaces` 表要么收不到上报（`WsKey` 错
    /// 导致读不到 `sync_rules_hash` 提前 return），要么收到但键值是错的。
    ///
    /// 这条测试直接调 `report_workspace_state`（不经过 `run_job`/`run_one` 整条编排——那条链路
    /// 要真跑一次 docker，这里只关心"给定一个带 workspaceTag 的 JobSpec，上报请求里的
    /// workspaceTag 是不是那个真实值"这一个性质），用一个只接一次请求、手写 HTTP 响应的假
    /// manager 捕获 `/v1/workspaces/report` 的请求体。**mock 不做任何格式校验会重演 rotate
    /// 那次"mock 比真实端点宽松"的坑**——这里不需要额外校验，因为断言直接比对请求体里的
    /// 字符串值，不存在"mock 太宽松放过一个格式错误值"的空间。
    #[tokio::test]
    async fn report_workspace_state_uses_the_real_workspace_tag_not_the_project_name() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口失败");
        let addr = listener.local_addr().expect("读取本地地址失败");
        let captured_body: std::sync::Arc<tokio::sync::Mutex<Option<String>>> = std::sync::Arc::new(tokio::sync::Mutex::new(None));

        let server = {
            let captured_body = captured_body.clone();
            async move {
                let (mut socket, _) = listener.accept().await.expect("accept 失败");
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let headers_end = loop {
                    let n = socket.read(&mut chunk).await.expect("读取请求失败");
                    assert!(n > 0, "连接在读完请求头之前被对端关闭");
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let header_text = String::from_utf8_lossy(&buf[..headers_end]).to_string();
                let content_length: usize = header_text
                    .lines()
                    .find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().to_string()))
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                let mut body = buf[headers_end..].to_vec();
                while body.len() < content_length {
                    let n = socket.read(&mut chunk).await.expect("读取请求体失败");
                    assert!(n > 0, "连接在读完请求体之前被对端关闭");
                    body.extend_from_slice(&chunk[..n]);
                }
                *captured_body.lock().await = Some(String::from_utf8_lossy(&body).to_string());
                write_response(&mut socket, 200, "{}").await;
            }
        };

        let mgr = ManagerClient::new(format!("http://{addr}"));
        let tmp = std::env::temp_dir().join(format!(
            "forge-runner-test-ws-report-tag-{}-{}",
            std::process::id(),
            addr.port()
        ));
        let workspace_root = tmp.join("root");
        let workspace_store = WorkspaceStore::new(workspace_root.clone());
        let log_broadcast = logs::LogBroadcastRegistry::new();
        let facts = SlotFacts {
            cpus: "1".into(),
            docker_cpus_arg: None,
            cpuset: "0".into(),
            docker_cpuset_arg: None,
            memory_mb: "512".into(),
            docker_memory_arg: None,
        };
        let env = ExecEnv {
            mgr: &mgr,
            runner_token: "test-runner-token",
            runner_id: "test-runner-id",
            workspace_root: &workspace_root,
            log_dir: &tmp.join("logs"),
            facts: &facts,
            max_artifact_bytes: 1_000_000,
            max_log_bytes: u64::MAX,
            timeouts: ExecutionTimeouts::default(),
            workspace_store: &workspace_store,
            sessions: None,
            proxy_advertise_addr: "host.docker.internal",
            owner: crate::ownership::WorkspaceOwner::default(),
            log_broadcast: &log_broadcast,
            executor: std::sync::Arc::new(docker::DockerExecutor::default()),
            artifact_base_store: std::sync::Arc::new(artifact_base_store::ArtifactBaseStore::with_defaults(&workspace_root)),
        };

        const REAL_TAG: &str = "wst_realtag00001";
        let spec: JobSpec = serde_json::from_value(json!({
            "jobId": "job_wsreporttag0001",
            "executionId": "exe_wsreporttag0001",
            "jobSecret": "test-secret",
            "projectId": "prj_wsreporttag0001",
            "project": "forge-runner-unittest/ws-report-tag",
            "workspaceTag": REAL_TAG,
            "workspace": workspace_root.join("ws").join("prj_wsreporttag0001").join("forge-runner-unittest/ws-report-tag").join(REAL_TAG).join("src").to_string_lossy(),
            "reservationId": "rsv_wsreporttag00001",
            "image": { "source": "registry", "image": "unused", "tag": "unused" },
            "command": ["true"],
            "artifacts": [],
            "mounts": [],
            "dockerArgs": {},
            "env": {},
            "limits": { "maxArtifactBytes": 1_000_000 }
        }))
        .expect("构造测试用 JobSpec 失败");

        // 预置 workspace.json（必须有 sync_rules_hash，否则 report_workspace_state 会在读到
        // 默认值之后提前 return）——直接调 WorkspaceStore 拿到跟 report_workspace_state 内部
        // 会解析出的**同一个** WsKey 对应的目录，不手拼路径，避免测试自己拼错路径导致假阳性。
        let ws = workspace_store
            .get_or_create(WsKey {
                project_id: "prj_wsreporttag0001".to_string(),
                project: "forge-runner-unittest/ws-report-tag".to_string(),
                workspace_tag: Some(REAL_TAG.to_string()),
            })
            .await;
        tokio::fs::create_dir_all(&ws.dir).await.expect("创建 workspace 目录失败");
        crate::sync::WorkspaceMeta {
            sync_rules_hash: Some("test-rules-hash".to_string()),
            ..Default::default()
        }
        .store(&ws.dir, &crate::ownership::WorkspaceOwner::default())
        .await
        .expect("写 workspace.json 失败");

        // 用超时包一层，不直接 `tokio::join!`——如果这个回归重演（`WsKey` 又解析到错误路径），
        // `report_workspace_state` 会在读不到 `sync_rules_hash` 那一步静默 `return`，永远不会
        // 发出 HTTP 请求，`server` 那边的 `listener.accept()` 会一直等下去，`tokio::join!`
        // 会挂住整个测试进程直到外部超时杀掉——**手动验证过这个失败模式**：临时把下面
        // `get_or_create` 的 `workspace_tag` 改回 `None` 重跑这条测试，进程真的会挂住，
        // 不是理论推演。加超时之后同样的情况会在 3 秒内失败并报出清楚的原因，不是让 CI
        // 卡到全局超时才发现。
        let joined = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            tokio::join!(server, report_workspace_state(&env, &spec))
        })
        .await;
        assert!(
            joined.is_ok(),
            "report_workspace_state 在 3 秒内没有发出上报请求——大概率是 WsKey 又解析到了\
             错误路径、读不到 sync_rules_hash 提前 return 了（正是这条测试要防的回归）"
        );

        let body = captured_body.lock().await.clone().expect("上报请求应该被捕获到");
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("上报请求体应该是合法 JSON");
        assert_eq!(
            parsed["workspaceTag"].as_str(),
            Some(REAL_TAG),
            "上报的 workspaceTag 必须是 JobSpec 里真实的分片 id，不能是 project 名或者别的值：{body}"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 【reviewer 对称核对出来的真缺口，已修】`/status` 上报回 `{stale:true}` 时，
    /// `run_job()` 必须立即放弃——不再继续走 `ensure_image_present`/`run_container`
    /// （这里用一个必然不存在的 image tag 佐证：如果代码没有提前 return，`ensure_image_present`
    /// 会尝试真的执行一次 `docker image inspect`，而这条测试完全不依赖本机有没有装 docker，
    /// 因为正确的行为下这一步根本不会被执行到），也不再上报 `/result`（docs/runner/03
    /// 原文"不重试上报"）。
    ///
    /// 断言方式：假 manager 只准备接一次请求（且必须是 `/status`），处理完就退出监听循环；
    /// 如果放弃逻辑没生效，`run_job()` 会继续尝试发第二个请求（`/result` 或者卡在
    /// `ensure_image_present`），要么连不上（`server` 分支已经退出，端口没人接）导致
    /// `run_job()` 挂在退避重试上、`tokio::join!` 永远不返回而让测试超时，要么行为对但
    /// 我们能观察到的信号更直接——用一个有限超时包住整个 `join!`，卡住就是这条测试最有力
    /// 的失败信号本身。
    #[tokio::test]
    async fn run_job_abandons_immediately_when_status_report_comes_back_stale() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口失败");
        let addr = listener.local_addr().expect("读取本地地址失败");
        let request_count = Arc::new(AtomicUsize::new(0));

        let request_count_for_server = request_count.clone();
        let server = async move {
            let (mut socket, _) = listener.accept().await.expect("accept 失败");
            let (_, path) = read_request_line(&mut socket).await;
            request_count_for_server.fetch_add(1, Ordering::SeqCst);
            assert!(path.ends_with("/status"), "放弃逻辑生效前的唯一一次请求应该是 /status，实际路径: {path}");
            write_response(&mut socket, 200, r#"{"stale":true}"#).await;
            // 特意只 accept 这一次就让这个 async block 结束——如果 run_job() 没有正确放弃、
            // 继续发了第二个请求，那个请求会因为没有监听方而连接失败，暴露成
            // run_job() 侧的一条网络错误日志，而不是被这里悄悄再接一次掩盖过去。
        };

        let mgr = ManagerClient::new(format!("http://{addr}"));
        let tmp = std::env::temp_dir().join(format!(
            "forge-runner-test-stale-status-{}-{}",
            std::process::id(),
            addr.port()
        ));
        let workspace = tmp.join("ws");
        let log_dir = tmp.join("logs");

        let facts = SlotFacts {
            cpus: "1".into(),
            docker_cpus_arg: None,
            cpuset: "0".into(),
            docker_cpuset_arg: None,
            memory_mb: "512".into(),
            docker_memory_arg: None,
        };

        let workspace_store = WorkspaceStore::new(workspace.clone());
        let log_broadcast = logs::LogBroadcastRegistry::new();
        let env = ExecEnv {
            mgr: &mgr,
            runner_token: "test-runner-token",
            runner_id: "test-runner-id",
            workspace_root: &workspace,
            log_dir: &log_dir,
            facts: &facts,
            max_artifact_bytes: 1_000_000,
            max_log_bytes: u64::MAX,
            timeouts: ExecutionTimeouts::default(),
            workspace_store: &workspace_store,
            sessions: None,
            proxy_advertise_addr: "host.docker.internal",
            owner: crate::ownership::WorkspaceOwner::default(),
            log_broadcast: &log_broadcast,
            executor: std::sync::Arc::new(docker::DockerExecutor::default()),
            artifact_base_store: std::sync::Arc::new(artifact_base_store::ArtifactBaseStore::with_defaults(&workspace)),
        };

        let spec: JobSpec = serde_json::from_value(json!({
            "jobId": "job_staletiming0001",
            "executionId": "exe_staletiming0001",
            "jobSecret": "test-secret",
            "projectId": "prj_staletiming0001",
            "project": "forge-runner-unittest/stale-status",
            "workspace": workspace.to_string_lossy(),
            "reservationId": "rsv_staletiming00001",
            // 故意用一个必然不存在的镜像——正确行为下 ensure_image_present 根本不会被调用，
            // 所以这个 tag 是不是真的存在无关紧要；如果放弃逻辑失效、代码真的走到了这一步，
            // 快速失败（docker image inspect 找不到镜像，纯本地判断，不发起网络拉取）也远比
            // 挂起或者真的尝试 docker run 更容易在测试里观察到。
            "image": { "source": "registry", "image": "forge-runner-unittest-ghost", "tag": "forge-runner-unittest-ghost-tag-does-not-exist" },
            "command": ["true"],
            "artifacts": [],
            "mounts": [],
            "dockerArgs": {},
            "env": {},
            "limits": { "maxArtifactBytes": 1_000_000 }
        }))
        .expect("构造测试用 JobSpec 失败");

        let active: ActiveJobs = new_active_jobs();
        let job_id = (*spec.job_id).clone();

        let runner = run_job(env, spec, active.clone());

        tokio::time::timeout(std::time::Duration::from_secs(5), async { tokio::join!(server, runner) })
            .await
            .expect("run_job() 应该在收到 stale:true 后立刻返回，不应该卡住等第二个请求");

        assert_eq!(request_count.load(Ordering::SeqCst), 1, "放弃逻辑生效时，run_job() 全程只应该发出这一次 /status 请求");
        assert!(
            !active.lock().await.contains_key(&job_id),
            "run_job() 返回后（不管是正常上报完成还是提前放弃），active_jobs 里都不应该还留着这个 job_id"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 回归单测：`run_one` 因 `/status` 返回 `{stale:true}` 早退时，必须立即释放该 job
    /// 持有的 workspace reservation（不必等 10s 心跳对账），且绝不能误清其他 job 的 reservation。
    #[tokio::test]
    async fn run_job_releases_only_its_own_workspace_reservation_on_stale_early_return() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口失败");
        let addr = listener.local_addr().expect("读取本地地址失败");

        let server = async move {
            let (mut socket, _) = listener.accept().await.expect("accept 失败");
            let (_, path) = read_request_line(&mut socket).await;
            assert!(path.ends_with("/status"), "预期 /status，实际: {path}");
            write_response(&mut socket, 200, r#"{"stale":true}"#).await;
        };

        let mgr = ManagerClient::new(format!("http://{addr}"));
        let tmp = std::env::temp_dir().join(format!(
            "forge-runner-test-stale-rsv-{}-{}",
            std::process::id(),
            addr.port()
        ));
        let workspace = tmp.join("ws");
        let log_dir = tmp.join("logs");

        let facts = SlotFacts {
            cpus: "1".into(),
            docker_cpus_arg: None,
            cpuset: "0".into(),
            docker_cpuset_arg: None,
            memory_mb: "512".into(),
            docker_memory_arg: None,
        };

        let workspace_store = WorkspaceStore::new(workspace.clone());
        let owner = crate::ownership::WorkspaceOwner::default();

        // 构造两个 workspace：分别持有当前 stale job 与另一个无关 job 的有效 reservation。
        let ws_stale = workspace_store
            .get_or_create(WsKey {
                project_id: "prj_stalersv0001".into(),
                project: "forge-runner-unittest/stale-rsv".into(),
                workspace_tag: Some("wst_stale000001".into()),
            })
            .await;
        std::fs::create_dir_all(&ws_stale.dir).expect("创建 stale workspace 目录失败");
        let mut stale_meta = ws_stale.load_meta().await.expect("读取 stale workspace meta 失败");
        stale_meta.reservation = Some(crate::sync::Reservation {
            reservation_id: "rsv_stalersv00001".into(),
            job_id: "job_stalersv0001".into(),
            manifest_version: 1,
            expires_at_ms: i64::MAX,
        });
        stale_meta.store(&ws_stale.dir, &owner).await.expect("落盘 stale reservation 失败");

        let ws_other = workspace_store
            .get_or_create(WsKey {
                project_id: "prj_otherrsv0001".into(),
                project: "forge-runner-unittest/other-rsv".into(),
                workspace_tag: Some("wst_other000001".into()),
            })
            .await;
        std::fs::create_dir_all(&ws_other.dir).expect("创建 other workspace 目录失败");
        let mut other_meta = ws_other.load_meta().await.expect("读取 other workspace meta 失败");
        other_meta.reservation = Some(crate::sync::Reservation {
            reservation_id: "rsv_otherrsv00001".into(),
            job_id: "job_otherrsv0001".into(),
            manifest_version: 1,
            expires_at_ms: i64::MAX,
        });
        other_meta.store(&ws_other.dir, &owner).await.expect("落盘 other reservation 失败");

        let log_broadcast = logs::LogBroadcastRegistry::new();
        let env = ExecEnv {
            mgr: &mgr,
            runner_token: "test-runner-token",
            runner_id: "test-runner-id",
            workspace_root: &workspace,
            log_dir: &log_dir,
            facts: &facts,
            max_artifact_bytes: 1_000_000,
            max_log_bytes: u64::MAX,
            timeouts: ExecutionTimeouts::default(),
            workspace_store: &workspace_store,
            sessions: None,
            proxy_advertise_addr: "host.docker.internal",
            owner,
            log_broadcast: &log_broadcast,
            executor: std::sync::Arc::new(docker::DockerExecutor::default()),
            artifact_base_store: std::sync::Arc::new(artifact_base_store::ArtifactBaseStore::with_defaults(&workspace)),
        };

        let spec: JobSpec = serde_json::from_value(json!({
            "jobId": "job_stalersv0001",
            "executionId": "exe_stalersv0001",
            "jobSecret": "test-secret",
            "projectId": "prj_stalersv0001",
            "project": "forge-runner-unittest/stale-rsv",
            "workspaceTag": "wst_stale000001",
            "workspace": workspace.to_string_lossy(),
            "reservationId": "rsv_stalersv00001",
            "image": { "source": "registry", "image": "forge-runner-unittest-ghost", "tag": "does-not-exist" },
            "command": ["true"],
            "artifacts": [],
            "mounts": [],
            "dockerArgs": {},
            "env": {},
            "limits": { "maxArtifactBytes": 1_000_000 }
        }))
        .expect("构造测试用 JobSpec 失败");

        let active: ActiveJobs = new_active_jobs();
        let job_id = (*spec.job_id).clone();

        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            async { tokio::join!(server, run_job(env, spec, active.clone())) },
        )
        .await
        .expect("run_job 应在收到 stale:true 后立刻返回");

        assert!(
            !active.lock().await.contains_key(&job_id),
            "stale 早退后应移除 active_jobs 槽位"
        );
        let stale_after = ws_stale.load_meta().await.expect("复读 stale workspace meta 失败");
        assert!(
            stale_after.reservation.is_none(),
            "stale 早退后必须立即释放本 job 的 reservation，实际残留: {:?}",
            stale_after.reservation
        );
        let other_after = ws_other.load_meta().await.expect("复读 other workspace meta 失败");
        assert_eq!(
            other_after.reservation.as_ref().map(|r| r.job_id.as_str()),
            Some("job_otherrsv0001"),
            "其他 job 的 reservation 绝不能被误清"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 【本次修复的端到端接线验证】不是重新测 `BuildLockGuard` 自身的置位/清除逻辑（那部分
    /// 见 `sync::tests::lock_for_build_*`），而是证明 `run_one` 真的会从 `JobSpec.deviceId`/
    /// `project` 算出跟 `slot_loop`/同步入口一致的那个 `WsKey`、拿到同一个 `Arc<Workspace>`——
    /// 这条接线本身才是 reviewer 发现的原始缺口："`BuildLockGuard` 定义对了，但从没有代码
    /// 调用它"，光测 guard 自己的逻辑测不出"没人调它"这种缺口。这里还显式带
    /// `workspaceTag`，确保 run_one 锁的是实际分片，而不是无 tag 的退化 workspace。
    ///
    /// 用一个只 accept 一次、且故意拖延 300ms 才回应 `/status`（image-build 展示态 ping）
    /// 的假 manager，制造一个"`run_one` 已经执行过 `lock_for_build()`（它是函数第一件事），
    /// 但函数还没返回"的真实窗口；`checker` 分支完全站在 `run_job()` 之外，用跟真实
    /// `slot_loop`/`api/sync.rs` 完全一样的方式（`WorkspaceStore::get_or_create` 同一个
    /// `WsKey`）去读这份状态——不是读 `run_one` 内部变量，是外部真实观测。
    #[tokio::test]
    async fn run_one_locks_the_real_workspace_derived_from_the_jobs_project_id_and_project() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口失败");
        let addr = listener.local_addr().expect("读取本地地址失败");

        let server = async move {
            // 第一个请求：/status（image-build 展示态 ping）——故意拖延 300ms 才回应，
            // 制造一个"run_one 已经拿到 guard、但函数还没往下走"的真实窗口，供 checker
            // 分支在这段时间里从外部观测 build_locked。
            let (mut socket, _) = listener.accept().await.expect("accept /status 失败");
            let (_, path) = read_request_line(&mut socket).await;
            assert!(path.ends_with("/status"), "预期的第一个请求应该是 /status（image-build 展示态 ping），实际路径: {path}");
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            write_response(&mut socket, 200, r#"{}"#).await;

            // 第二个请求：/result——image tag 是坏的，run_one 很快落到 failed_outcome，
            // 但 `report_result_until_accepted` 是"必达"语义，连不上会无限重试（这不是
            // 这次要测的行为，是 run_job 已有的既定设计），必须真的接住它、回一个
            // accepted，run_job() 才会返回，不然测试会一直挂在这条重试上。
            let (mut socket2, _) = listener.accept().await.expect("accept /result 失败");
            let (_, path2) = read_request_line(&mut socket2).await;
            assert!(path2.ends_with("/result"), "第二个请求应该是 /result，实际路径: {path2}");
            write_response(&mut socket2, 200, r#"{"accepted":true}"#).await;
        };

        let mgr = ManagerClient::new(format!("http://{addr}"));
        let tmp = std::env::temp_dir().join(format!(
            "forge-runner-test-build-locked-wiring-{}-{}",
            std::process::id(),
            addr.port()
        ));
        let workspace = tmp.join("ws");
        let log_dir = tmp.join("logs");

        let facts = SlotFacts {
            cpus: "1".into(),
            docker_cpus_arg: None,
            cpuset: "0".into(),
            docker_cpuset_arg: None,
            memory_mb: "512".into(),
            docker_memory_arg: None,
        };

        let workspace_store = WorkspaceStore::new(workspace.clone());
        let log_broadcast = logs::LogBroadcastRegistry::new();
        let env = ExecEnv {
            mgr: &mgr,
            runner_token: "test-runner-token",
            runner_id: "test-runner-id",
            workspace_root: &workspace,
            log_dir: &log_dir,
            facts: &facts,
            max_artifact_bytes: 1_000_000,
            max_log_bytes: u64::MAX,
            timeouts: ExecutionTimeouts::default(),
            workspace_store: &workspace_store,
            sessions: None,
            proxy_advertise_addr: "host.docker.internal",
            owner: crate::ownership::WorkspaceOwner::default(),
            log_broadcast: &log_broadcast,
            executor: std::sync::Arc::new(docker::DockerExecutor::default()),
            artifact_base_store: std::sync::Arc::new(artifact_base_store::ArtifactBaseStore::with_defaults(&workspace)),
        };

        const PROJECT_ID: &str = "prj_buildlockwiring1";
        const PROJECT: &str = "forge-runner-unittest/build-locked-wiring";
        const WORKSPACE_TAG: &str = "wst_buildlockwiring1";

        let spec: JobSpec = serde_json::from_value(json!({
            "jobId": "job_buildlockwiring1",
            "executionId": "exe_buildlockwiring1",
            "jobSecret": "test-secret",
            "projectId": PROJECT_ID,
            "project": PROJECT,
            "workspaceTag": WORKSPACE_TAG,
            "workspace": workspace.to_string_lossy(),
            "reservationId": "rsv_buildlockwiring01",
            "image": { "source": "registry", "image": "forge-runner-unittest-ghost", "tag": "forge-runner-unittest-ghost-tag-does-not-exist" },
            "command": ["true"],
            "artifacts": [],
            "mounts": [],
            "dockerArgs": {},
            "env": {},
            "limits": { "maxArtifactBytes": 1_000_000 }
        }))
        .expect("构造测试用 JobSpec 失败");

        let active: ActiveJobs = new_active_jobs();
        let runner = run_job(env, spec, active);

        let checker = async {
            // 150ms 落在假 manager 300ms 拖延窗口内——此时 run_one 必然已经过了
            // lock_for_build 那一行（函数第一件事），但 /status 的响应还没回来，
            // run_one 还没返回。
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            let ws = workspace_store
                .get_or_create(crate::sync::WsKey {
                    project_id: PROJECT_ID.to_string(),
                    project: PROJECT.to_string(),
                    workspace_tag: Some(WORKSPACE_TAG.to_string()),
                })
                .await;
            assert!(
                ws.build_locked.load(std::sync::atomic::Ordering::Relaxed),
                "run_one 处理这个 job 期间，从 JobSpec.deviceId/project 算出的同一个 workspace 应该已经被 lock_for_build 锁住"
            );
        };

        tokio::time::timeout(std::time::Duration::from_secs(10), async { tokio::join!(server, runner, checker) })
            .await
            .expect("run_job() 不应该挂起——image tag 是坏的，ensure_image_present 应该很快失败");

        let ws_after = workspace_store
            .get_or_create(crate::sync::WsKey {
                project_id: PROJECT_ID.to_string(),
                project: PROJECT.to_string(),
                workspace_tag: Some(WORKSPACE_TAG.to_string()),
            })
            .await;
        assert!(
            !ws_after.build_locked.load(std::sync::atomic::Ordering::Relaxed),
            "run_job() 返回后，guard 应该已经 drop，不应该永久锁死这个 workspace（正常构建完成后不能造成永久死锁）"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 起一个"假 manager"：循环接受连接，把每次 `/status` 请求体的 `phase` 字段记进
    /// `phases`（不区分连接，按到达顺序），碰到 `/result` 记下请求体、回 `accepted:true`
    /// 后结束循环。两条【生产漏传缺陷修复第①条】的回归测试共用这个 helper，唯一的变量是
    /// `command`——不在两条测试里各写一份几乎相同的假 manager。
    async fn run_host_job_and_capture_status_phases(command: Vec<&str>, job_id: &str) -> (Vec<Option<String>>, String) {
        run_host_job_with_plan(command, job_id, None).await
    }

    async fn run_host_job_with_plan(command: Vec<&str>, job_id: &str, plan: Option<serde_json::Value>) -> (Vec<Option<String>>, String) {
        let (phases, body, _log_dir) = run_job_and_capture_result(std::sync::Arc::new(host::HostExecutor), command, vec![], u64::MAX, plan, job_id, "unused").await;
        (phases, body)
    }

    /// 绝大多数测试用的封装：跑完就把临时目录清掉。返回的 `log_dir` **在返回时已经被删**，
    /// 只用来拼日志/报错信息，不要拿它去断言磁盘内容（那种场景用下面那个 `_keep`）。
    async fn run_job_and_capture_result(
        executor: std::sync::Arc<dyn Executor>,
        command: Vec<&str>,
        artifacts: Vec<&str>,
        max_log_bytes: u64,
        plan: Option<serde_json::Value>,
        job_id: &str,
        image: &str,
    ) -> (Vec<Option<String>>, String, PathBuf) {
        let out = run_job_and_capture_result_inner(executor, command, artifacts, max_log_bytes, plan, job_id, image).await;
        if let Some(tmp) = out.2.parent() {
            let _ = std::fs::remove_dir_all(tmp);
        }
        out
    }

    /// 需要看"跑完之后磁盘上还剩什么"的测试用这个：**临时目录保留**，由调用方自己清。
    /// 与上面那份的差异只有最后几行，所以共用 `_inner` 而不是复制一整份（§67）。
    #[allow(clippy::too_many_arguments)]
    async fn run_job_and_capture_result_keep(
        executor: std::sync::Arc<dyn Executor>,
        command: Vec<&str>,
        artifacts: Vec<&str>,
        max_log_bytes: u64,
        plan: Option<serde_json::Value>,
        job_id: &str,
        image: &str,
    ) -> (Vec<Option<String>>, String, PathBuf) {
        run_job_and_capture_result_inner(executor, command, artifacts, max_log_bytes, plan, job_id, image).await
    }

    /// 与 [`run_job_and_capture_result_inner`] 同一份脚手架，唯一的差别是 **registry 由调用方给**。
    ///
    /// 【C1 跨模块测试的薄包装】跑一次**确定命中"缺 command"早退分支**的执行，并把读者面需要的
    /// 两样一起交出去：这次执行的 `log_dir`，以及**跑这次执行用的那一个** registry。
    ///
    /// 🔴 为什么要把 registry 交出去、而不是让读者自建一个：读侧那条约 `file_replaced` 的断言
    /// 需要**有水位**才成立——`is_external_rewrite(watermark, …)` 的第一件事就是
    /// `watermark.is_some_and(…)`，空 registry 下它恒假，于是"没有 reset"这条断言**不可能红**
    /// （不是断言弱，是它所依赖的那条判定根本没被走到）。同 registry 让读者拿到 writer 留下的
    /// 终态水位，`token`（identity + mtime）这一维才真的被验到。
    ///
    /// `retention.truncated` 有**两个来源**，各自有各自的读者：**在册时**取 registry 水位里的
    /// `truncated`（本包装交出去的这条）；**不在册时**（终态表淘汰 / runner 重启）退回
    /// `d933885b` 落进 sidecar 的那一份，由 `api/log_view.rs` 的
    /// `retention_truncated_survives_registry_eviction` 与 `retention_truncated_survives_runner_restart`
    /// 两条用例承担——**不在本包装的职责里**。
    ///
    /// 输入是确定的：host 执行器 + `command` 空 + 无 `executionPlan` ⇒ `run_one` 在碰执行器之前
    /// 就命中 `JobSpec 缺少非空 command 或 executionPlan` 那条早退（`exec/mod.rs` 里那条分支），
    /// 所以不需要 docker、不依赖时序。
    ///
    /// `max_log_bytes` 是参数而不是写死 8：调用方要同时跑"必然截断"与"cap 给足"两条，
    /// 后者是前者的**正对照**（否则"truncated=true"这个断言可能只是被写死的）。
    pub(crate) async fn run_early_return_with_shared_log_context(
        max_log_bytes: u64,
        job_id: &str,
    ) -> (String, PathBuf, std::sync::Arc<logs::LogBroadcastRegistry>) {
        let registry = std::sync::Arc::new(logs::LogBroadcastRegistry::new());
        let (_, body, log_dir) = run_job_and_capture_result_inner_impl(
            std::sync::Arc::new(host::HostExecutor),
            vec![],
            vec![],
            max_log_bytes,
            None,
            job_id,
            "unused",
            registry.clone(),
        )
        .await;
        (body, log_dir, registry)
    }

    /// 【#35 现状快照的载体】跑一次真实 `run_job`，抓下**两样**东西：
    ///
    /// ① 这次执行期间每一次 `/status` 上报的 `phase` 字段（按到达顺序，含 `None`——不是每次
    ///    上报都带 phase，`None` 本身也是被钉住的现状之一）；
    /// ② 最终 `/result` 的**请求体原文**（runner 发给 manager 的那一份，不是响应体）。
    ///
    /// 这两样合起来覆盖 `run_one` 收尾的全部可观测输出：phase 序列钉"什么时候上报了哪个阶段"，
    /// `/result` 请求体钉 `JobResultOutcome` 的每一个字段（`into_request()` 是它唯一的出口，
    /// 见该方法的定义）。`/result` 里唯一不确定的字段是 `executionStats.durationMs`，
    /// 比对前一律先过 [`normalize_result_body`] 归一。
    ///
    /// `executor` 是参数而不是写死 `HostExecutor`：取消那条结局需要一个"必然返回
    /// `RunOutcome::Canceled`"的哑元执行器——真进程跑取消时，落在 `run_one` 里**哪一条**
    /// 取消分支（`executor.run()` 调用前 / `RunOutcome::Canceled`）是竞态的，快照要的是可复现
    /// 的确定输入。
    ///
    /// `run_host_job_with_plan` 与全部 #35 快照共用这一份实现——不另写第二份脚手架（§67）。
    async fn run_job_and_capture_result_inner(
        executor: std::sync::Arc<dyn Executor>,
        command: Vec<&str>,
        artifacts: Vec<&str>,
        max_log_bytes: u64,
        plan: Option<serde_json::Value>,
        job_id: &str,
        image: &str,
    ) -> (Vec<Option<String>>, String, PathBuf) {
        let log_broadcast = std::sync::Arc::new(logs::LogBroadcastRegistry::new());
        run_job_and_capture_result_inner_impl(executor, command, artifacts, max_log_bytes, plan, job_id, image, log_broadcast).await
    }

    /// [`run_job_and_capture_result_inner`] 的本体：registry 由调用方给，其余全同。
    #[allow(clippy::too_many_arguments)]
    async fn run_job_and_capture_result_inner_impl(
        executor: std::sync::Arc<dyn Executor>,
        command: Vec<&str>,
        artifacts: Vec<&str>,
        max_log_bytes: u64,
        plan: Option<serde_json::Value>,
        job_id: &str,
        image: &str,
        log_broadcast: std::sync::Arc<logs::LogBroadcastRegistry>,
    ) -> (Vec<Option<String>>, String, PathBuf) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口失败");
        let addr = listener.local_addr().expect("读取本地地址失败");

        let phases: Arc<std::sync::Mutex<Vec<Option<String>>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let phases_for_server = phases.clone();
        let result_body: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
        let result_body_for_server = result_body.clone();

        let server = async move {
            loop {
                let (mut socket, _) = listener.accept().await.expect("accept 失败");
                let (_, path, body) = read_request_line_and_body(&mut socket).await;
                if path.ends_with("/status") {
                    let parsed: serde_json::Value = serde_json::from_str(&body).unwrap_or_else(|e| panic!("/status 请求体不是合法 JSON: {e}, body={body}"));
                    phases_for_server.lock().unwrap().push(parsed.get("phase").and_then(|p| p.as_str()).map(str::to_string));
                    write_response(&mut socket, 200, r#"{}"#).await;
                } else if path.ends_with("/result") {
                    *result_body_for_server.lock().unwrap() = Some(body);
                    write_response(&mut socket, 200, r#"{"accepted":true}"#).await;
                    break;
                } else {
                    panic!("意料之外的请求路径: {path}");
                }
            }
        };

        let mgr = ManagerClient::new(format!("http://{addr}"));
        let tmp = std::env::temp_dir().join(format!("forge-runner-test-host-phase-{job_id}-{}", addr.port()));
        let workspace = tmp.join("ws");
        let log_dir = tmp.join("logs");
        let facts = SlotFacts {
            cpus: "1".into(),
            docker_cpus_arg: None,
            cpuset: "0".into(),
            docker_cpuset_arg: None,
            memory_mb: "512".into(),
            docker_memory_arg: None,
        };
        let workspace_store = WorkspaceStore::new(workspace.clone());
        let env = ExecEnv {
            mgr: &mgr,
            runner_token: "test-runner-token",
            runner_id: "test-runner-id",
            workspace_root: &workspace,
            log_dir: &log_dir,
            facts: &facts,
            max_artifact_bytes: 1_000_000,
            max_log_bytes,
            timeouts: ExecutionTimeouts::default(),
            workspace_store: &workspace_store,
            sessions: None,
            proxy_advertise_addr: "host.docker.internal",
            owner: crate::ownership::WorkspaceOwner::default(),
            log_broadcast: &log_broadcast,
            executor,
            artifact_base_store: std::sync::Arc::new(artifact_base_store::ArtifactBaseStore::with_defaults(&workspace)),
        };

        let mut raw_spec = json!({
            "jobId": job_id,
            "executionId": format!("exe_{job_id}"),
            "jobSecret": "test-secret",
            "projectId": "prj_hostphasetest0001",
            "project": "forge-runner-unittest/host-phase-test",
            "workspace": workspace.to_string_lossy(),
            "reservationId": "rsv_hostphasetest001",
            "image": { "source": "registry", "image": image, "tag": image },
            "command": command,
            "artifacts": artifacts,
            "mounts": [],
            "dockerArgs": {},
            "env": {},
            "limits": { "maxArtifactBytes": 1_000_000 }
        });
        if let Some(plan) = plan { raw_spec["executionPlan"] = plan; }
        let spec: JobSpec = serde_json::from_value(raw_spec).expect("构造测试用 JobSpec 失败");

        let active: ActiveJobs = new_active_jobs();
        let runner = run_job(env, spec, active);

        // 60s 而不是 10s：这是**挂起**保护，不是性能断言。计划路径的收尾会走
        // `docker stop -t 10`（`PLAN_STOP_GRACE_SECS`），光那一步就可能吃掉整整 10s
        // ——10s 的总预算必然撞线，而"撞线"看起来跟"真的挂住了"一模一样（实测：这一条
        // 计划用例要 10.6s，host 那些用例仍是毫秒级）。
        tokio::time::timeout(std::time::Duration::from_secs(60), async { tokio::join!(server, runner) })
            .await
            .expect("run_job() 不应该挂起");

        let phases_seen = phases.lock().unwrap().clone();
        let result = result_body.lock().unwrap().clone().expect("应该收到过 /result 请求");
        // ⚠️ 这里**不删**临时目录：删不删由两个薄封装决定（见下），本函数只负责"跑完 + 抓干净"。
        // 第三个返回值是这次执行的 `log_dir`——给"跑完之后磁盘上应该剩什么/不该剩什么"的断言用
        // （recovery 在飞记录有没有被清掉就是靠它验的）。
        (phases_seen, result, log_dir)
    }

    /// `/result` 请求体里**唯一**不确定的字段是 `executionStats.durationMs`（其余全由输入
    /// 决定）——比对前把它换成固定标记。
    ///
    /// 用 `to_string_pretty` 而不是原样字符串：期望值直接写在测试里，逐字段分行才看得出
    /// diff（§㊺ 的固定动作——探针要打印**原始事实**，拼成一行就没有可对照的东西了）。
    ///
    /// ⚠️ 如果将来有人在 `JobResultOutcome` 里加了**新的**不确定字段，这条归一不会覆盖它，
    /// 快照会以"逐字不一致"的形式当场红——不会静默放过。这正是要的：加字段的人会看到它。
    fn normalize_result_body(body: &str) -> String {
        let mut value: serde_json::Value = serde_json::from_str(body).unwrap_or_else(|e| panic!("/result 请求体不是合法 JSON: {e}, body={body}"));
        let stats = value
            .get_mut("executionStats")
            .and_then(|v| v.as_object_mut())
            .expect("/result 请求体应当带 executionStats");
        assert!(stats.contains_key("durationMs"), "/result 的 executionStats 应当带 durationMs，body={body}");
        stats.insert("durationMs".to_string(), serde_json::Value::String("<ms>".to_string()));
        serde_json::to_string_pretty(&value).expect("序列化 /result 请求体失败")
    }

    /// 比对一次现状快照。失败时 `assert_eq!` 会把**两份原文**都打出来——期望值是手抄进
    /// 源码的字面量（不是运行时生成的），不一致时要能一眼看出差在哪个字段。
    fn assert_result_snapshot(case: &str, actual: &str, expected: &str) {
        assert_eq!(
            actual, expected,
            "\n[{case}] /result 请求体与快照不一致——要么收尾抽取改了行为，要么这是有意的改动。\n\
             ⚠️ 更新快照之前先回答：这个字段的变化是本次改动的**目的**，还是**副作用**？\n"
        );
    }

    /// 必然返回 `Ok(RunOutcome::Canceled)` 的哑元执行器——#35 取消快照专用。
    ///
    /// 为什么不用真取消：`run_one` 里有**两条**时序不同的取消分支（`executor.run()` 调用
    /// 之前查一次 `handle.cancel`，`run()` 自己返回 `RunOutcome::Canceled` 是另一条），
    /// 真进程跑到哪一条取决于 cancel 什么时候到——而这两条上报的 `phase` 序列**不一样**
    /// （前者不报 running）。快照要的是确定的输入，不是"大概率是哪条"。
    ///
    /// `kind()` 报 `Host` 而不是 `Docker`：host 分支不碰 docker、不需要真实镜像，跑起来
    /// 零外部依赖。`prepare()`/`run()` 全是纯返回值，`cancel()` 永远不会被调用。
    struct AlwaysCanceledExecutor;

    #[async_trait::async_trait]
    impl Executor for AlwaysCanceledExecutor {
        fn kind(&self) -> ExecutorKind {
            ExecutorKind::Host
        }

        async fn preflight(&self) -> anyhow::Result<()> {
            Ok(())
        }

        async fn prepare(&self, _request: &ExecutionRequest<'_>) -> Result<Option<String>, ExecutionError> {
            Ok(None)
        }

        async fn run(
            &self,
            _request: ExecutionRequest<'_>,
            _log: &mut JobLog<'_>,
            _cancel: Arc<AtomicBool>,
            _control: ExecutionControlRef,
        ) -> Result<RunOutcome, ExecutionError> {
            Ok(RunOutcome::Canceled)
        }

        async fn cancel(&self, _cancel: &Arc<AtomicBool>, _control: &ExecutionControlRef) {
            unreachable!("AlwaysCanceledExecutor 里没有真实执行，不会有需要取消的东西")
        }
    }

    /// 🔴 **#35 现状快照（成功 · 没声明 artifacts）**
    ///
    /// 这几条快照的用途**不是验证某个功能**，是给"把 `run_one` 的收尾抽成两条路径共用"
    /// 这个重构当验收基准：抽取**前**拿到现状原文，抽取**后**必须逐字一致。所以期望值刻意
    /// 写成字面量，而不是"再调一次被测函数算出来"——后者永远相等，没有任何判别力。
    ///
    /// 为什么非现在写不可：产物收集 + `collecting` 上报这一段此前**内嵌在
    /// `Ok(RunOutcome::Success)` 分支里**，计划路径接进来之后同样要走它。没有这份基准，
    /// "抽出去"的过程中改了行为不会有任何东西发现——它编译得过、别的测试也照样绿。
    ///
    /// # 判别力矩阵（2026-09-12 实测，不是"应该能挡住"）
    ///
    /// 把实现改坏、看这套快照红几条——**只看"红没红"不够，要看红的是哪几条**（§㊸）：
    ///
    /// | 变异 | 红 | 说明 |
    /// |---|---|---|
    /// | 收口点去掉 `.with_log_truncated(...)` | **1 条** | 只有 `..._marks_the_log_as_truncated...`。其余 5 条的快照都是 `logTruncated: false`，**结构性看不见这个变异** ⇒ 那条是**唯一承重**的 |
    /// | `classify_collected_artifacts` 的 `NO_ARTIFACT` 判定失效 | **1 条** | 只有 `..._no_artifact_matched`。⇒ 同为**唯一承重** |
    /// | `Ok(RunOutcome::Success)` 分支不再上报 `collecting` | 3 条 | 三条成功/收集路径的 phase 序列断言 |
    ///
    /// ⇒ 上面前两条**各自只有一条测试在防**，改动/删除那一条不会有第二条补位。动它们之前
    /// 先想清楚：这不是"多一条测试"，是**整道防线**。
    #[tokio::test]
    async fn run_one_result_snapshot_succeeded_when_no_artifacts_were_declared() {
        let (phases, body, _log_dir) = run_job_and_capture_result(
            std::sync::Arc::new(host::HostExecutor),
            vec!["true"],
            vec![],
            u64::MAX,
            None,
            "job_snapshot_ok_noartifacts",
            "unused",
        )
        .await;
        assert_eq!(
            phases,
            vec![Some("image-build".to_string()), Some("running".to_string()), Some("collecting".to_string())],
            "成功路径的 /status phase 序列：准备镜像 → 执行 → 收集产物"
        );
        assert_result_snapshot(
            "成功·未声明 artifacts",
            &normalize_result_body(&body),
            // ⚠️ 字面量刻意顶格写：它是 `serde_json::to_string_pretty` 的**原样输出**，
            // 缩进本身也是被比对的内容，跟着源码缩进走就会永远对不上。
            r#"{
  "artifacts": [],
  "error": null,
  "executionId": "exe_job_snapshot_ok_noartifacts",
  "executionStats": {
    "durationMs": "<ms>",
    "imageBuilt": false,
    "logTruncated": false
  },
  "status": "succeeded"
}"#,
        );
    }

    /// 🔴 **#35 现状快照（成功 · 收集到一个真实产物）**——这条是唯一一条让
    /// `JobResultOutcome.artifacts` **非空**的快照，因此也是唯一钉住"产物清单本身"的那条
    /// （`name`/`relativePath`/`size`/`sha256`/`index` 五个字段都在 `/result` 里）。
    #[tokio::test]
    async fn run_one_result_snapshot_succeeded_when_one_artifact_was_collected() {
        let (phases, body, _log_dir) = run_job_and_capture_result(
            std::sync::Arc::new(host::HostExecutor),
            vec!["sh", "-c", "printf hi > out.txt"],
            vec!["out.txt"],
            u64::MAX,
            None,
            "job_snapshot_ok_oneproduct",
            "unused",
        )
        .await;
        assert_eq!(
            phases,
            vec![Some("image-build".to_string()), Some("running".to_string()), Some("collecting".to_string())],
            "收集到产物的成功路径，phase 序列跟没声明 artifacts 时一致"
        );
        assert_result_snapshot(
            "成功·收集到 1 个产物",
            &normalize_result_body(&body),
            // `sha256` 是 `printf hi > out.txt` 那 2 个字节的真实摘要（不是占位）——
            // 它同时钉住"产物收集真的读到了文件内容"，而不只是"文件被列了出来"。
            r#"{
  "artifacts": [
    {
      "index": 0,
      "name": "out.txt",
      "relativePath": "out.txt",
      "sha256": "8f434346648f6b96df89dda901c5176b10a6d83961dd3c1ac88b59b2dc327aa4",
      "size": 2
    }
  ],
  "error": null,
  "executionId": "exe_job_snapshot_ok_oneproduct",
  "executionStats": {
    "durationMs": "<ms>",
    "imageBuilt": false,
    "logTruncated": false
  },
  "status": "succeeded"
}"#,
        );
    }

    /// 🔴 **#35 现状快照（容器/命令本身成功，但产物收集判定失败）**——`RunOutcome::Success`
    /// 分支**内部**那条 `classify_collected_artifacts` 判失败的子路径，终态是 `failed`
    /// 而不是 `succeeded`。抽取时最容易漏掉的就是它：它跟"命令非零退出"那条失败**长得
    /// 很像**（都是 failed），但走的是完全不同的分支、`error_code` 也不一样（`NO_ARTIFACT`
    /// vs null）。
    ///
    /// 🔴 **唯一承重**（2026-09-12 实测）：把 `classify_collected_artifacts` 的
    /// `NO_ARTIFACT` 判定改坏，全部 6 条快照里**只有这一条**会红。删掉或放宽它 =
    /// 整道防线消失，没有第二条补位。
    #[tokio::test]
    async fn run_one_result_snapshot_failed_when_the_command_succeeded_but_no_artifact_matched() {
        let (phases, body, _log_dir) = run_job_and_capture_result(
            std::sync::Arc::new(host::HostExecutor),
            vec!["true"],
            vec!["build/outputs/*.apk"],
            u64::MAX,
            None,
            "job_snapshot_noartifact",
            "unused",
        )
        .await;
        assert_eq!(
            phases,
            vec![Some("image-build".to_string()), Some("running".to_string()), Some("collecting".to_string())],
            "这条路径**确实**进过收集阶段（命令 exit 0），collecting 应当被上报——跟下面\
             命令非零退出那条（从未进收集阶段）正好相反，两条一起才钉住 collecting 的语义"
        );
        assert_result_snapshot(
            "命令成功·产物没匹配上",
            &normalize_result_body(&body),
            r#"{
  "artifacts": [],
  "error": "构建成功，但没有产物匹配 artifacts 模式",
  "errorCode": "NO_ARTIFACT",
  "executionId": "exe_job_snapshot_noartifact",
  "executionStats": {
    "durationMs": "<ms>",
    "imageBuilt": false,
    "logTruncated": false
  },
  "status": "failed"
}"#,
        );
    }

    /// 🔴 **#35 现状快照（命令非零退出）**——`RunOutcome::Failed` 分支，`phase` 序列里
    /// **不含** collecting（失败发生在执行阶段，从未进入收集阶段）。
    #[tokio::test]
    async fn run_one_result_snapshot_failed_when_the_command_exits_non_zero() {
        let (phases, body, _log_dir) = run_job_and_capture_result(
            std::sync::Arc::new(host::HostExecutor),
            vec!["sh", "-c", "exit 23"],
            vec![],
            u64::MAX,
            None,
            "job_snapshot_cmdfailed",
            "unused",
        )
        .await;
        assert_eq!(
            phases,
            vec![Some("image-build".to_string()), Some("running".to_string())],
            "命令非零退出：从未进入产物收集阶段，/status 序列里不该出现 collecting"
        );
        assert_result_snapshot(
            "命令非零退出",
            &normalize_result_body(&body),
            // `errorCode` 缺省不出现（`None` 被 `skip_serializing_if` 跳过）——这跟上面
            // `NO_ARTIFACT` 那条的差别本身就是被钉住的行为之一。
            r#"{
  "artifacts": [],
  "error": "宿主机命令退出码: exit status: 23",
  "executionId": "exe_job_snapshot_cmdfailed",
  "executionStats": {
    "durationMs": "<ms>",
    "imageBuilt": false,
    "logTruncated": false
  },
  "status": "failed"
}"#,
        );
    }

    /// 🔴 **#35 现状快照（取消）**——`Ok(RunOutcome::Canceled)` 分支。
    #[tokio::test]
    async fn run_one_result_snapshot_canceled() {
        let (phases, body, _log_dir) = run_job_and_capture_result(
            std::sync::Arc::new(AlwaysCanceledExecutor),
            vec!["true"],
            vec![],
            u64::MAX,
            None,
            "job_snapshot_canceled",
            "unused",
        )
        .await;
        assert_eq!(
            phases,
            vec![Some("image-build".to_string()), Some("running".to_string())],
            "取消发生在执行阶段，不进入收集阶段"
        );
        assert_result_snapshot(
            "取消",
            &normalize_result_body(&body),
            r#"{
  "artifacts": [],
  "error": null,
  "executionId": "exe_job_snapshot_canceled",
  "executionStats": {
    "durationMs": "<ms>",
    "imageBuilt": false,
    "logTruncated": false
  },
  "status": "canceled"
}"#,
        );
    }

    /// 🔴 **#35 现状快照（日志被截断）**——钉住 `run_one` 收口处那句
    /// `Some(outcome.with_log_truncated(finalize_log_truncated(&mut log).await))`：它是**四条分支共用**的那一个
    /// 收口点，抽取收尾时最容易被顺手挪进某个分支里，而挪进去之后正常的
    /// `logTruncated: false` 快照**全都看不出来**（截断是罕见的那个取值）。
    /// `max_log_bytes` 给小值逼真截断，断言 `executionStats.logTruncated` 真的是 true。
    ///
    /// 🔴 **唯一承重**（2026-09-12 实测）：把收口点的 `.with_log_truncated(...)` 去掉，
    /// 全部 6 条快照里**只有这一条**会红——其余 5 条的快照都是 `logTruncated: false`，
    /// **结构性看不见这个变异**（截断是那个罕见的取值）。删掉或改小它的断言 =
    /// 整道防线消失，没有第二条补位。
    #[tokio::test]
    async fn run_one_result_snapshot_marks_the_log_as_truncated_when_the_cap_is_hit() {
        let (_, body, _log_dir) = run_job_and_capture_result(
            std::sync::Arc::new(host::HostExecutor),
            vec!["sh", "-c", "echo hello"],
            vec![],
            8,
            None,
            "job_snapshot_truncated",
            "unused",
        )
        .await;
        let normalized = normalize_result_body(&body);
        assert!(
            normalized.contains("\"logTruncated\": true"),
            "max_log_bytes=8 时日志必然触达上限，executionStats.logTruncated 应当是 true，实际:\n{normalized}"
        );
        assert_result_snapshot(
            "日志被截断",
            &normalized,
            r#"{
  "artifacts": [],
  "error": null,
  "executionId": "exe_job_snapshot_truncated",
  "executionStats": {
    "durationMs": "<ms>",
    "imageBuilt": false,
    "logTruncated": true
  },
  "status": "succeeded"
}"#,
        );
    }

    /// 【执行卡 §3 门禁】**带 result 的早退路径**也必须如实上报日志截断状态。
    ///
    /// 为什么单独一条：`logTruncated` 的**罕见取值是 `true`**，所以"早退分支没带上真实值"
    /// （默认 `false`）这种实现，在现有那一批 `logTruncated: false` 的现状快照上**结构性看
    /// 不出来**（§㊸：更笨的实现也能通过那批验收）。这里把 cap 压到"第一行人话原因写进去就
    /// 必然越界"，于是"到底带没带真实值"立刻显形；再加一条 cap 给足的**正对照**，证明上面
    /// 那个 `true` 是被"真的触达上限"造成的，而不是这个字段被写死成 `true`。
    ///
    /// 覆盖两条早退（都是**会报 result** 的那一类）：
    /// ① `JobSpec` 缺 command —— 还没碰执行器就返回；
    /// ② 非 docker 执行器收到 `executionPlan` —— 计划路径只实现了 docker 执行器，响亮拒绝。
    /// `check_stale` 那几条 `return None` 的分支**不在**本条范围内：它们根本不上报 result，
    /// 没有 `logTruncated` 可谈（它们只负责 finalize 日志 writer）。
    ///
    /// ⚠️ **诚实边界：本条证明不了"`finalize()` 有没有被调用"那一半。** 早退分支的
    /// `finalize_log_truncated(&mut log)` 与 `Drop` 的兜底在同一个函数返回点相邻，而 `Drop`
    /// 现在也走同一条「sync → 读 token」的不变量 ⇒ 两者在可观测输出上等价，"去掉那行
    /// `finalize()`"不会让任何**行为**断言变红。能变红的只有 `logTruncated` 这一半，
    /// 两个 mutation 的实测结果记在 `docs/testing/09` §129 与本条下方的执行记录里。
    #[tokio::test]
    async fn early_return_paths_report_the_real_log_truncated_value() {
        /// 一条早退用例：(标签, command, executionPlan, jobId, 日志里必须出现的原因片段)。
        type EarlyReturnCase<'a> = (&'a str, Vec<&'a str>, Option<serde_json::Value>, &'a str, &'a str);
        let cases: Vec<EarlyReturnCase> = vec![
            ("缺 command", vec![], None, "job_early_nocommand", "缺少非空 command"),
            (
                "非 docker 执行器的计划 job",
                vec!["sh", "-c", "true"],
                Some(json!({"beforeScript": [["sh", "-c", "true"]], "script": [["sh", "-c", "true"]]})),
                "job_early_plan",
                "不支持 executionPlan",
            ),
        ];
        for (label, command, plan, job_id, expect_reason) in cases {
            // cap=8：第一行（"[forge] " + 人话原因，几十字节）写进去就必然越过上限。
            let (_, body, log_dir) = run_job_and_capture_result_keep(
                std::sync::Arc::new(host::HostExecutor),
                command,
                vec![],
                8,
                plan,
                job_id,
                "unused",
            )
            .await;
            let result: serde_json::Value = serde_json::from_str(&body).expect("/result 应当是合法 JSON");
            assert_eq!(result["status"], "failed", "{label}: 早退必须是 failed，实际 {result}");
            assert_eq!(
                result["executionStats"]["logTruncated"],
                serde_json::Value::Bool(true),
                "{label}: cap=8 时早退路径同样触达落盘上限，logTruncated 必须如实为 true，实际 {}",
                result["executionStats"]["logTruncated"]
            );
            // 早退路径的另一半契约：原因必须落在这次执行的 job 日志文件里（`forge logs` 看得到）。
            let log_text = std::fs::read_to_string(log_dir.join(format!("{job_id}.log")))
                .unwrap_or_else(|error| panic!("{label}: job 日志应当存在: {error}"));
            assert!(log_text.contains(expect_reason), "{label}: job 日志里必须有人话原因，实际: {log_text}");
            let _ = std::fs::remove_dir_all(log_dir.parent().expect("log_dir 应当有父目录"));
        }

        // 正对照：同一条早退路径、cap 给足 ⇒ logTruncated 必须是 false。
        let (_, body, log_dir) = run_job_and_capture_result_keep(
            std::sync::Arc::new(host::HostExecutor),
            vec![],
            vec![],
            u64::MAX,
            None,
            "job_early_nocap",
            "unused",
        )
        .await;
        let result: serde_json::Value = serde_json::from_str(&body).expect("/result 应当是合法 JSON");
        assert_eq!(
            result["executionStats"]["logTruncated"],
            serde_json::Value::Bool(false),
            "cap 给足时早退路径不应报截断（否则上一条的 true 可能是写死的）: {result}"
        );
        let _ = std::fs::remove_dir_all(log_dir.parent().expect("log_dir 应当有父目录"));
    }

    /// 【#13 第 3 条，2026-09-12 改语义】原版钉的是「阶段2只贯穿协议、尚无执行实现 ⇒ 计划 job
    /// 一律被拒」。**那个前提已经不成立**：计划路径现在真的会执行（见下面
    /// `run_one_executes_a_multi_step_plan_and_collects_what_it_produced`）。
    ///
    /// ⚠️ 这条测试之所以必须改而不是留着：它在旧断言下**依然会通过**——因为新的
    /// "非 docker 执行器不支持计划"分支的文案里也带"未启动任何步骤"。留着它 = 一条名字与
    /// 意图都已过期的绿灯，下一个人读到会以为"计划 job 还是被拒的"（§㊹ 的活形态）。
    ///
    /// 现在它钉两件事：
    /// ① **非 docker 执行器上的计划 job 被响亮拒绝**，且原因必须指向"这个执行器"，不是
    ///    "runner 还没实现"——两者对排障的人指向完全不同的地方；
    /// ② 既没 command 也没 executionPlan 的 JobSpec 仍然被拒（这条与执行器无关）。
    #[tokio::test]
    async fn execution_plan_on_a_non_docker_executor_is_refused_before_any_step_or_collecting() {
        let (phases, body) = run_host_job_with_plan(vec![], "job_planstage2guard", Some(json!({
            "beforeScript": [["sh", "-c", "exit 17"]], "script": [["sh", "-c", "exit 23"]]
        }))).await;
        let result: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(result["status"], "failed");
        let err = result["error"].as_str().unwrap();
        assert!(err.contains("未启动任何步骤"), "拒绝计划时要说清楚一个步骤都没启动过，实际: {err}");
        assert!(
            err.contains("host") && err.contains("不支持 executionPlan"),
            "原因必须指向是这个**执行器**不支持（不是 runner 整体没实现），实际: {err}"
        );
        assert!(
            !err.contains("尚未实现"),
            "计划路径已经实现了；再说'尚未实现'会把排障的人指向错误的方向，实际: {err}"
        );
        assert!(!phases.iter().any(|phase| matches!(phase.as_deref(), Some("running" | "collecting"))));

        let (_, body) = run_host_job_with_plan(vec![], "job_emptycommandguard", None).await;
        let result: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(result["status"], "failed");
        assert!(result["error"].as_str().unwrap().contains("缺少非空 command"));
    }

    /// `PlanOutcome` 的非成功三条映射（`plan_failure_result`）——**不需要真起容器**就能验，
    /// 而这几条恰恰是最容易写错又最难在真机上看出来的部分：
    /// `Interrupted` 报成"某一步失败"会让用户去查一个根本不存在的错误步骤（32 号 §六
    /// 专门要求两者分开）；`StepFailed` 报全局序号而不是 kind 内下标，用户会去数错步骤。
    #[test]
    fn plan_failure_result_maps_step_failure_to_a_kind_local_index_and_the_real_exit_code() {
        let plan = PlanOutcome::StepFailed {
            steps: vec![StepResult { kind: StepKind::Before, index: 0, exit_code: 0 }],
            failed: StepResult { kind: StepKind::Script, index: 1, exit_code: 42 },
        };
        let (outcome, line) = plan_failure_result(&plan, ExecutionTimeouts::default(), "exe_plan_failed", Instant::now()).expect("非成功结局应当有映射");
        assert_eq!(outcome.status, "failed");
        assert!(outcome.error_code.is_none(), "wire 上没有 BUILD_STEP_FAILED，不得发明错误码");
        assert!(outcome.artifacts.is_empty(), "失败的构建不产生产物");
        let err = outcome.error.as_deref().unwrap();
        assert!(err.contains("script[1]"), "失败归属必须是 kind 内的下标（script[1]），实际: {err}");
        assert!(err.contains("42"), "必须带上真实退出码，实际: {err}");
        assert!(!err.contains("不是某一步失败"), "这是步骤失败，不是执行中断，实际: {err}");
        assert_eq!(line, err, "job 日志与上报给 manager 的原因必须是同一句（§㉞）");
    }

    /// `Interrupted` 必须与"某一步失败"分得开——32 号 §六的显式要求。两者都以 `failed`
    /// 终态上报（wire 上只有三种 status），区分只能靠文案，所以文案就是被测对象。
    #[test]
    fn plan_failure_result_maps_interruption_separately_from_a_failed_step() {
        let plan = PlanOutcome::Interrupted {
            steps: vec![StepResult { kind: StepKind::Before, index: 0, exit_code: 0 }],
            detail: "容器 not running".to_string(),
        };
        let (outcome, line) = plan_failure_result(&plan, ExecutionTimeouts::default(), "exe_plan_interrupted", Instant::now()).expect("非成功结局应当有映射");
        assert_eq!(outcome.status, "failed");
        assert!(outcome.error_code.is_none());
        let err = outcome.error.as_deref().unwrap();
        assert!(err.contains("不是某一步失败"), "必须显式声明这不是步骤失败，实际: {err}");
        assert!(err.contains("容器 not running"), "原始 detail 要原样带给用户，实际: {err}");
        assert!(err.contains("已完成 1 步"), "要告诉用户中断前完成了多少步，实际: {err}");
        assert_eq!(line, err);
    }

    /// 取消 → `canceled` 终态（不是 failed）。`error`/`error_code` 都必须为空：取消是用户的
    /// 意图，不是"出错了"。
    #[test]
    fn plan_failure_result_maps_cancellation_to_a_canceled_terminal_status() {
        let plan = PlanOutcome::Canceled { steps: vec![StepResult { kind: StepKind::Script, index: 0, exit_code: 0 }] };
        let (outcome, line) = plan_failure_result(&plan, ExecutionTimeouts::default(), "exe_plan_canceled", Instant::now()).expect("非成功结局应当有映射");
        assert_eq!(outcome.status, "canceled");
        assert!(outcome.error.is_none());
        assert!(outcome.error_code.is_none());
        assert!(!line.is_empty());
    }

    /// 超时 → `failed` 终态并带上准确超时文案（不能误报成 `canceled`）。
    #[test]
    fn plan_failure_result_maps_timed_out_to_failed_with_reason() {
        let plan = PlanOutcome::TimedOut {
            steps: vec![StepResult { kind: StepKind::Before, index: 0, exit_code: 0 }],
            reason: super::timeout::TerminationReason::IdleTimeout,
        };
        let (outcome, line) = plan_failure_result(&plan, ExecutionTimeouts::default(), "exe_plan_timeout", Instant::now()).expect("非成功结局应当有映射");
        assert_eq!(outcome.status, "failed");
        assert!(outcome.error_code.is_none());
        let err = outcome.error.as_deref().unwrap();
        assert!(err.contains("构建空闲超时"), "实际: {err}");
        assert_eq!(line, err);
    }

    /// `Success` 不在 `plan_failure_result` 里——它要汇入两条路径共用的异步收尾。这条钉住
    /// "别顺手把它也塞进这个纯映射"：塞进去就意味着成功路径不再走 `finish_successful_build`，
    /// 而那条路径带着产物收集。
    #[test]
    fn plan_failure_result_returns_none_for_success() {
        let plan = PlanOutcome::Success { steps: vec![] };
        assert!(
            plan_failure_result(&plan, ExecutionTimeouts::default(), "exe_plan_ok", Instant::now()).is_none(),
            "成功结局必须交回调用方走 finish_successful_build，不能在这里凭空造一个 succeeded"
        );
    }

    /// 让本地已有的 Docker Hub 摘要充当镜像站缓存。原地址不可用，任何一步重新读取
    /// 原始 tag 都会失败。覆盖从 prepare 到真实 docker run 和计划容器创建的接线。
    async fn run_with_cached_mirror_digest(job_id: &str, planned: bool) {
        if !docker_available_for_tests() {
            eprintln!("SKIP {job_id}：本环境没有可用的 docker daemon");
            return;
        }
        let inspect = std::process::Command::new("docker")
            .args(["image", "inspect", "--format", "{{index .RepoDigests 0}}", "alpine:3.19"])
            .output().unwrap();
        if !inspect.status.success() {
            eprintln!("SKIP {job_id}：需要本地 alpine:3.19 摘要，{}", String::from_utf8_lossy(&inspect.stderr));
            return;
        }
        let local = String::from_utf8(inspect.stdout).unwrap();
        let (_, digest) = local.trim().split_once("@sha256:").unwrap();
        let original = format!("origin.invalid/library/alpine@sha256:{digest}");
        let config = crate::config::DockerConfig {
            registry_mirrors: HashMap::from([("origin.invalid".into(), "docker.io".into())]),
            ..Default::default()
        };
        let command = vec!["sh", "-c", "printf hi > out.txt"];
        let plan = planned.then(|| json!({"beforeScript": [], "script": [command]}));
        let (_, body, _) = run_job_and_capture_result(
            Arc::new(docker::DockerExecutor(config)),
            if planned { vec![] } else { command },
            vec!["out.txt"], u64::MAX, plan, job_id, &original,
        ).await;
        let result: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(result["status"], "succeeded", "{body}");
        assert_eq!(result["artifacts"][0]["sha256"], "8f434346648f6b96df89dda901c5176b10a6d83961dd3c1ac88b59b2dc327aa4", "{body}");
    }

    #[tokio::test]
    async fn mirror_digest_runs_single_container() {
        run_with_cached_mirror_digest("job_mirror_single", false).await;
    }

    #[tokio::test]
    async fn mirror_digest_runs_planned_container() {
        if ensure_pause_binary_next_to_test_executable().is_none() {
            eprintln!("SKIP 计划镜像站测试：找不到 forge-pause 二进制");
            return;
        }
        run_with_cached_mirror_digest("job_mirror_plan", true).await;
    }

    /// 🔴 **端到端**：一个真的带 `executionPlan` 的 job，经 `run_one` 完整跑通——
    /// 建计划容器（PID1 = forge-pause）→ 逐步 `docker exec` → 收尾 → 收集产物 → 上报。
    ///
    /// 这条是 #13 第 3 条"接线"的验收：它同时覆盖了 dispatch（走计划路径而不是 executor）、
    /// `execute_plan` 的容器参数（#16 的 `build_run_spec` + `container_from_run_spec`）、
    /// pause 的 install、`PlanOutcome` 映射、以及 #35 抽出来的那个共用收尾。
    ///
    /// 前提：真 docker daemon + forge-pause 二进制，缺任一就**跳过并打印 SKIP 整行**
    /// （静默跳过与通过一模一样；复核要 `--nocapture` 看这行）。
    #[tokio::test]
    async fn run_one_executes_a_multi_step_plan_and_collects_what_it_produced() {
        if !docker_available_for_tests() {
            eprintln!("SKIP run_one_executes_a_multi_step_plan_and_collects_what_it_produced：本环境没有可用的 docker daemon");
            return;
        }
        let Some(_pause) = ensure_pause_binary_next_to_test_executable() else {
            eprintln!("SKIP run_one_executes_a_multi_step_plan_and_collects_what_it_produced：找不到 forge-pause 二进制（设 FORGE_TEST_PAUSE_BIN，或先跑 experiments/docker-multistep-spike/build-pause.sh）");
            return;
        };

        let (phases, body, _log_dir) = run_job_and_capture_result(
            std::sync::Arc::new(docker::DockerExecutor::default()),
            // command 故意为空：计划路径**不看**它（看了就等于退回单发语义，正是要防的）
            vec![],
            vec!["out.txt"],
            u64::MAX,
            Some(json!({
                "beforeScript": [["sh", "-c", "printf before > step0.txt"]],
                "script": [["sh", "-c", "printf hi > out.txt"]]
            })),
            "job_plan_e2e_ok",
            "alpine:3.19",
        )
        .await;

        let result: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(result["status"], "succeeded", "两步都退出 0 的计划应当成功上报，/result: {body}");
        // 产物是从**计划容器**里执行出来的文件——这一条同时证明"步骤真的在容器里跑过"，
        // 而不只是"引擎说它跑了"。
        assert_eq!(
            result["artifacts"][0]["relativePath"], "out.txt",
            "第一步写了 step0.txt、第二步写了 out.txt，声明的 glob 只收 out.txt；/result: {body}"
        );
        assert_eq!(result["artifacts"][0]["sha256"], "8f434346648f6b96df89dda901c5176b10a6d83961dd3c1ac88b59b2dc327aa4", "printf hi 的内容摘要");
        assert!(
            phases.iter().any(|p| p.as_deref() == Some("collecting")),
            "计划成功同样要走 collecting 上报（两条路径共用收尾），实际序列: {phases:?}"
        );
    }

    /// 🔴 **在飞记录的完整生命周期**（32 号 §五）：`run_one` 要在**容器可能被创建之前**写下它、
    /// 在**容器确认消失之后**清掉它。
    ///
    /// 为什么必须有一条端到端的：`mark_in_flight` / `clear` / `read_record` 各自都有单测，
    /// 但"`run_one` 到底调没调 `clear`"没有任何东西看得见。漏调的症状是**每条 execution 都
    /// 留下一份记录**——下次启动时它们会被逐条归档成"上次中断的 execution"，于是审计里
    /// "有容器有记录 / 有容器无记录"这个区分永远偏向一边，而**日志里一个错都不会有**。
    ///
    /// 判别力矩阵（2026-09-12 **实测**，不是"应该能挡住"）：
    ///
    /// | 把 `run_one` 改坏 | 这条测试 |
    /// |---|---|
    /// | 去掉 `recovery::clear(...)` | 🔴 **红**（唯一一条能拦住它的） |
    /// | 去掉 `recovery::mark_in_flight(...)` | ✅ **仍然绿** |
    ///
    /// ⚠️ ⇒ **这条只覆盖"清"，不覆盖"写"**：它断言的是"跑完之后没有残留记录"，而"一条记录
    /// 都没写过"同样满足这句话。写入时序（必须在容器可能被创建之前）目前**只有代码阅读背书**
    /// ——`run_one` 里 `mark_in_flight` 位于分叉之前，加上本模块 `record_round_trips_and_clears`
    /// 那条 round-trip 单测。写在这里，免得下一个读的人把这条当成覆盖了写入。
    #[tokio::test]
    async fn run_one_leaves_no_in_flight_recovery_record_behind_after_a_successful_plan_job() {
        if !docker_available_for_tests() {
            eprintln!("SKIP run_one_leaves_no_in_flight_recovery_record_behind_after_a_successful_plan_job：本环境没有可用的 docker daemon");
            return;
        }
        if ensure_pause_binary_next_to_test_executable().is_none() {
            eprintln!("SKIP run_one_leaves_no_in_flight_recovery_record_behind_after_a_successful_plan_job：找不到 forge-pause 二进制");
            return;
        }

        let (_, body, log_dir) = run_job_and_capture_result_keep(
            std::sync::Arc::new(docker::DockerExecutor::default()),
            vec![],
            vec![],
            u64::MAX,
            Some(json!({ "beforeScript": [], "script": [["true"]] })),
            "job_rec_lifecycle1",
            "alpine:3.19",
        )
        .await;
        let result: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(result["status"], "succeeded", "前提：这次执行本身要成功，否则测的不是收尾路径，/result: {body}");

        let leftover: Vec<String> = std::fs::read_dir(&log_dir)
            .expect("日志目录应当存在")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|name| name.ends_with(".recovery.json"))
            .collect();
        assert!(
            leftover.is_empty(),
            "跑完之后不该留下在飞记录（漏调 clear 会让每次启动把所有历史 execution 都归档成'上次中断'，而日志里没有任何错）: {leftover:?}"
        );

        if let Some(tmp) = log_dir.parent() {
            let _ = std::fs::remove_dir_all(tmp);
        }
    }

    /// 让 `pause_program::locate(None)` 能按**生产路径**（runner 可执行文件的同级目录）找到
    /// 二进制：测试进程的可执行文件在 `target/debug/deps/`，所以同级就是那里。
    ///
    /// 不注入环境变量：`std::env::set_var` 是进程级全局状态，测试并行跑时会互相干扰
    /// （且 Rust 2024 已把它标成 unsafe）。走"复制到同级"用的是与生产完全同一条查找分支，
    /// 顺带把那条分支也验了。
    fn ensure_pause_binary_next_to_test_executable() -> Option<std::path::PathBuf> {
        let sibling = std::env::current_exe().ok()?.with_file_name("forge-pause");
        if sibling.is_file() {
            return Some(sibling);
        }
        let source = match std::env::var("FORGE_TEST_PAUSE_BIN") {
            Ok(p) => std::path::PathBuf::from(p),
            Err(_) => std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../experiments/docker-multistep-spike/build/forge-pause"),
        };
        if !source.is_file() {
            return None;
        }
        // 先写临时名再 rename（同目录内原子）：`pause_program.rs` 的 live 测试会并发走同一套
        // 逻辑，直接 `fs::copy` 覆盖会让另一个正在读它的进程看到半截文件。
        let tmp = sibling.with_extension("copying");
        std::fs::copy(&source, &tmp).ok()?;
        std::fs::rename(&tmp, &sibling).ok()?;
        sibling.is_file().then_some(sibling)
    }

    /// 【生产漏传缺陷修复第①条，2026-09-08】`run_one` 此前会在 `executor.run()` 一返回、
    /// 还没检查执行是否成功之前，就无条件把 phase 设成 Collecting 并上报——用 HostExecutor
    /// 跑一个必定以非零退出码失败的命令（`sh -c "exit 23"`，跟 transport-detective 真机
    /// 验收撞到的形状一致），抓下这次执行期间**每一次** `/status` 请求体的 `phase` 字段，
    /// 断言序列里不包含 "collecting"：失败发生在执行阶段，从未真正进入产物收集。
    ///
    /// 只断言"不含 collecting"还不够——一个把这五行整段删掉的实现同样能通过（§㊸，
    /// team-lead 复核点名要求），所以同时断言 `/result` 的原文真的带上命令的非零退出码，
    /// 证明这次执行确实走的是 `RunOutcome::Failed` 分支，不是提前失败在别的地方蒙对的
    /// （比如 `executor.prepare()` 就失败、根本没跑到 `executor.run()`）。
    ///
    /// 【反证覆盖两个方向】跟下面的正例
    /// `run_one_still_reports_collecting_phase_when_the_host_command_succeeds` 成对：
    /// 那条钉"该报的时候必须报"，这条钉"不该报的时候不能报"——单独一条测试防不住"要么
    /// 永远报、要么永远不报"这两类偷懒实现中的任意一类。
    #[tokio::test]
    async fn run_one_does_not_report_collecting_phase_when_the_host_command_exits_non_zero() {
        let (phases_seen, result) = run_host_job_and_capture_status_phases(vec!["sh", "-c", "exit 23"], "job_hostphasefailed1").await;

        assert!(
            !phases_seen.iter().any(|p| p.as_deref() == Some("collecting")),
            "宿主机命令非零退出，从未真正进入产物收集阶段，/status 上报序列不应该出现 collecting，实际: {phases_seen:?}"
        );
        assert!(
            result.contains("宿主机命令退出码") && result.contains("23"),
            "确认这次执行真的走了 RunOutcome::Failed 分支（宿主机命令非零退出），不是蒙对的，/result 原文: {result}"
        );
    }

    /// 【§㊸ 反证，team-lead 复核点名要求补的正向对照】上一条测试的判据只挡住"永远不上报
    /// collecting"这一类偷懒实现——反过来必须证明"真正执行成功、即将收集产物时，
    /// collecting 依然会被正确上报"，否则把 `exec/mod.rs` 里那五行整段删掉（而不是移到
    /// `Ok(RunOutcome::Success)` 分支内部）这种更笨的实现，同样能通过上一条测试。
    #[tokio::test]
    async fn run_one_still_reports_collecting_phase_when_the_host_command_succeeds() {
        let (phases_seen, result) = run_host_job_and_capture_status_phases(vec!["true"], "job_hostphasesucceeded1").await;

        assert!(
            phases_seen.iter().any(|p| p.as_deref() == Some("collecting")),
            "宿主机命令成功退出，即将收集产物，/status 上报序列必须包含 collecting，实际: {phases_seen:?}"
        );
        // `result` 是 runner 发给 manager 的 /result **请求体**（不是响应）——确认这次真的
        // 走到了成功上报，不是提前失败在别处，跟上一条测试断言 "宿主机命令退出码" 是同一个
        // 目的（证明走的是我们以为的那条分支，不是蒙对的）。
        assert!(result.contains("succeeded"), "构建应该成功上报，/result 请求体: {result}");
    }

    /// 起一个"随便应答"的假 manager（不检查请求内容，`/status` 一律 200，`/result` 一律
    /// accepted），跑一次真实 `run_one`/`run_job`，读回这个 job 的 job log 全文。
    /// 【生产漏传缺陷修复第②条】两条测试共用，唯一变量是 executor 与 `dockerArgs`——用真实
    /// 镜像标签会让 `DockerExecutor::prepare()` 在探针跑过之后才失败（`ensure_image_present`
    /// 找不到镜像），跟 `run_one_locks_the_real_workspace_derived_from_the_jobs_project_id_
    /// and_project` 用坏 tag 逼快速失败是同一个手法——本条测试只关心探针那一行日志，不关心
    /// 最终 job 是成功还是失败。
    async fn run_job_with_executor_and_read_log(executor: Arc<dyn Executor>, docker_args: serde_json::Value, job_id: &str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口失败");
        let addr = listener.local_addr().expect("读取本地地址失败");

        let server = async move {
            loop {
                let (mut socket, _) = listener.accept().await.expect("accept 失败");
                let (_, path, _) = read_request_line_and_body(&mut socket).await;
                if path.ends_with("/status") {
                    write_response(&mut socket, 200, r#"{}"#).await;
                } else if path.ends_with("/result") {
                    write_response(&mut socket, 200, r#"{"accepted":true}"#).await;
                    break;
                } else {
                    panic!("意料之外的请求路径: {path}");
                }
            }
        };

        let mgr = ManagerClient::new(format!("http://{addr}"));
        let tmp = std::env::temp_dir().join(format!("forge-runner-test-probe-text-{job_id}-{}", addr.port()));
        let workspace = tmp.join("ws");
        let log_dir = tmp.join("logs");
        let facts = SlotFacts {
            cpus: "1".into(),
            docker_cpus_arg: None,
            cpuset: "0".into(),
            docker_cpuset_arg: None,
            memory_mb: "512".into(),
            docker_memory_arg: None,
        };
        let workspace_store = WorkspaceStore::new(workspace.clone());
        let log_broadcast = logs::LogBroadcastRegistry::new();
        let env = ExecEnv {
            mgr: &mgr,
            runner_token: "test-runner-token",
            runner_id: "test-runner-id",
            workspace_root: &workspace,
            log_dir: &log_dir,
            facts: &facts,
            max_artifact_bytes: 1_000_000,
            max_log_bytes: u64::MAX,
            timeouts: ExecutionTimeouts::default(),
            workspace_store: &workspace_store,
            sessions: None,
            proxy_advertise_addr: "host.docker.internal",
            owner: crate::ownership::WorkspaceOwner::default(),
            log_broadcast: &log_broadcast,
            executor,
            artifact_base_store: std::sync::Arc::new(artifact_base_store::ArtifactBaseStore::with_defaults(&workspace)),
        };

        let spec: JobSpec = serde_json::from_value(json!({
            "jobId": job_id,
            "executionId": format!("exe_{job_id}"),
            "jobSecret": "test-secret",
            "projectId": "prj_probetexttest0001",
            "project": "forge-runner-unittest/probe-text-test",
            "workspace": workspace.to_string_lossy(),
            "reservationId": "rsv_probetexttest001",
            "image": { "source": "registry", "image": "forge-runner-unittest-ghost", "tag": "forge-runner-unittest-ghost-tag-does-not-exist" },
            "command": ["true"],
            "artifacts": [],
            "mounts": [],
            "dockerArgs": docker_args,
            "env": {},
            "limits": { "maxArtifactBytes": 1_000_000 }
        }))
        .expect("构造测试用 JobSpec 失败");

        let active: ActiveJobs = new_active_jobs();
        let runner = run_job(env, spec, active);

        tokio::time::timeout(std::time::Duration::from_secs(10), async { tokio::join!(server, runner) })
            .await
            .expect("run_job() 不应该挂起");

        let lines = logs::read_from(&log_dir, job_id, 1).await.expect("读取 job 日志失败");
        let full_log = lines.into_iter().map(|l| l.line).collect::<Vec<_>>().join("\n");
        let _ = std::fs::remove_dir_all(&tmp);
        full_log
    }

    /// 【生产漏传缺陷修复第②条，2026-09-08】host executor 的 workspace 可写性探针跳过
    /// 文案抄自 docker 路径——"容器将以镜像默认身份运行"——host 上根本没有容器、没有镜像
    /// （transport-detective 真机验收撞到）。用 `HostExecutor` + 空 `dockerArgs` 跑一次
    /// 真实 `run_one`，读回 job 日志，断言含新的 host 专属措辞、且不含"容器"/"镜像"/
    /// "dockerArgs"这类 docker 概念——这两行跳过文案此前一条测试都没有（这正是缺陷能潜伏
    /// 到真机验收才被发现的同类原因）。
    #[tokio::test]
    async fn run_one_uses_host_appropriate_wording_for_the_skipped_writable_probe() {
        let log = run_job_with_executor_and_read_log(std::sync::Arc::new(host::HostExecutor), json!({}), "job_hostprobetext1").await;
        assert!(
            log.contains("workspace 可写性探针不适用") && log.contains("host executor"),
            "host executor 应该用专属措辞说明探针不适用，实际日志:\n{log}"
        );
        assert!(
            !log.contains("容器") && !log.contains("镜像") && !log.contains("dockerArgs"),
            "host executor 的探针跳过文案不应该出现任何 docker 概念（容器/镜像/dockerArgs），实际日志:\n{log}"
        );
    }

    /// 【生产漏传缺陷止血方案，docker 措辞回归测试的判别力修复，2026-09-08】
    /// `ab-reviewer` 复核 ②B 变异（把 `run_one` 里的 executor-kind gate 硬编码成恒真）时，
    /// 顺手指出这条测试原来用真实 `docker::DockerExecutor` 有一个真实环境依赖：
    /// `ensure_image_present` 对一个不存在的 ghost 镜像名，daemon **可达**时会真的走
    /// `docker pull`（`container.rs::decide_image_absence_action`，`Registry` source 才会
    /// 走 `TryPull` 分支）——registry 慢/网络抖动时可能撞上
    /// `run_job_with_executor_and_read_log` 自己的 10s 测试超时，让整条测试直接 panic
    /// "不应该挂起"，不是断言错了那种干净失败，是本仓库正在攒的第 6 条 flaky。
    ///
    /// 评估过两个方向（team-lead 拍板选这条）：
    /// - 改 fixture 的 `image.source` 成 `dockerfile`/`archive`——成本更低（一行 JSON），
    ///   但**安全性建立在对一段无关生产代码当前实现细节的信任上**：
    ///   `decide_image_absence_action` 把这两种 source 判成 `NotAutomatable`，注释原话
    ///   "自动准备（build/load）T10 未实现"——如果以后有人实现了这个 TODO，这条分支的
    ///   行为会变，这条测试的"不碰网络"可能又不成立了，而实现那个 TODO 的人完全没有
    ///   理由知道有一条测试依赖着它今天的行为。
    /// - **这条测试用的方向**：注入一个哑元 `Executor`（见下面 `NeverTouchesDockerExecutor`），
    ///   `kind()` 照样报 `Docker`（探针要测的正是这个分支），但 `prepare()` 直接同步返回
    ///   `Err`，不做任何真实 IO。这是结构性保证，不是信任约定——**探针那段日志在
    ///   `executor.prepare()` 被调用之前就已经写进 job 日志**（`run_one` 里的顺序），
    ///   哑元实现里根本不存在 `Command::new("docker")`，不是"相信它不会碰网络"，是
    ///   "它没有能力碰网络"。
    ///
    /// 【§㊸ 反证，原有判据保留】这条测试原本要防的是"把 docker 的 else 分支也顺手改坏"
    /// 这种偷懒实现——换了执行器之后，探针逻辑本身（被测对象）一行没动，`prepare()`
    /// 失败只会在探针那一行日志**之后**多追加一行 `[forge] {dummy 的错误文本}`，不会
    /// 改写/删除探针那一行，`.contains("容器将以镜像默认身份运行")` 这条判据在新的日志
    /// 序列下依然精确命中同一行，不是"碰巧还过"——dummy 的错误文本刻意跟探针文案没有
    /// 任何词面重合，不会制造巧合命中。
    #[tokio::test]
    async fn run_one_keeps_the_original_docker_wording_for_the_skipped_writable_probe() {
        let log = run_job_with_executor_and_read_log(std::sync::Arc::new(NeverTouchesDockerExecutor), json!({}), "job_dockerprobetext1").await;
        assert!(
            log.contains("容器将以镜像默认身份运行"),
            "docker executor 的探针跳过文案不应该被这次改动波及，实际日志:\n{log}"
        );
    }

    /// 只报 `ExecutorKind::Docker`（探针要按这个分支判定）、`prepare()` 直接同步失败、
    /// 结构上不可能发起任何子进程或网络调用的哑元执行器——上面那条测试专用。`run()`/
    /// `cancel()` 永远不会被调用（`prepare()` 失败会让 `run_one` 提前 return），
    /// `unreachable!()` 是故意的：如果哪天 `run_one` 的控制流变了、真的调用到这两个
    /// 方法，这里应该当场炸给写下一个改动的人看，而不是安静地返回一个看起来合理的假值。
    struct NeverTouchesDockerExecutor;

    #[async_trait::async_trait]
    impl Executor for NeverTouchesDockerExecutor {
        fn kind(&self) -> ExecutorKind {
            ExecutorKind::Docker
        }

        async fn preflight(&self) -> anyhow::Result<()> {
            Ok(())
        }

        async fn prepare(&self, _request: &ExecutionRequest<'_>) -> Result<Option<String>, ExecutionError> {
            Err(ExecutionError::new(
                "NeverTouchesDockerExecutor 故意让 prepare 失败——纯测试哑元，不做任何真实 IO，只用来验证探针跳过文案",
            ))
        }

        async fn run(
            &self,
            _request: ExecutionRequest<'_>,
            _log: &mut JobLog<'_>,
            _cancel: Arc<AtomicBool>,
            _control: ExecutionControlRef,
        ) -> Result<RunOutcome, ExecutionError> {
            unreachable!("prepare() 总是失败，run_one 不会走到这里")
        }

        async fn cancel(&self, _cancel: &Arc<AtomicBool>, _control: &ExecutionControlRef) {
            unreachable!("prepare() 总是失败，不会有需要取消的执行")
        }
    }

    /// 读到 HTTP 请求的空行为止，解析出请求行的 method + path；Content-Length 声明的 body
    /// 也一并读净——不读净的话，紧接着就关连接会让客户端那头的写入撞上 broken pipe，
    /// 干扰的是"服务端到底有没有正常处理这次请求"这个我们不关心的细节。
    async fn read_request_line(socket: &mut tokio::net::TcpStream) -> (String, String) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        let headers_end = loop {
            let n = socket.read(&mut chunk).await.expect("读取请求失败");
            assert!(n > 0, "连接在读完请求头之前被对端关闭");
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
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

        let request_line = header_text.lines().next().unwrap_or_default();
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_string();
        let path = parts.next().unwrap_or_default().to_string();
        (method, path)
    }

    /// `read_request_line` 的变体：额外把请求体原样返回。**没有改造成读那个共享函数**——
    /// 它已有 6 个调用点，全部只解构 `(method, path)`；改它的返回类型要跟着改全部 6 处，
    /// 属于这次修复范围之外的重构。这里只是"生产漏传缺陷第①条"两条新测试需要读
    /// `/status`/`/result` 请求体去断言 `phase`/错误文本，专开一个小函数，不动既有的。
    async fn read_request_line_and_body(socket: &mut tokio::net::TcpStream) -> (String, String, String) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        let headers_end = loop {
            let n = socket.read(&mut chunk).await.expect("读取请求失败");
            assert!(n > 0, "连接在读完请求头之前被对端关闭");
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                break pos + 4;
            }
        };

        let header_text = String::from_utf8_lossy(&buf[..headers_end]).to_string();
        let content_length: usize = header_text
            .lines()
            .find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().to_string()))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);

        let mut body_bytes = buf[headers_end..].to_vec();
        while body_bytes.len() < content_length {
            let n = socket.read(&mut chunk).await.expect("读取请求体失败");
            assert!(n > 0, "连接在读完请求体之前被对端关闭");
            body_bytes.extend_from_slice(&chunk[..n]);
        }

        let request_line = header_text.lines().next().unwrap_or_default();
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_string();
        let path = parts.next().unwrap_or_default().to_string();
        let body = String::from_utf8_lossy(&body_bytes).to_string();
        (method, path, body)
    }

    /// 测试辅助：本环境有没有可用的 docker daemon（`docker version` server 段拿得到才算）。
    /// 给"必须真起容器"的测试做前提检查——CI 的 rust job 容器里没有 docker，这类测试
    /// 在 CI 上整条跳过（见调用点注释）。
    fn docker_available_for_tests() -> bool {
        std::process::Command::new("docker")
            .arg("version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack.windows(needle.len()).position(|window| window == needle)
    }

    async fn write_response(socket: &mut tokio::net::TcpStream, status: u16, body: &str) {
        let status_text = match status {
            200 => "OK",
            500 => "Internal Server Error",
            _ => "Unknown",
        };
        let response = format!(
            "HTTP/1.1 {status} {status_text}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = socket.write_all(response.as_bytes()).await;
        let _ = socket.shutdown().await;
    }
}
