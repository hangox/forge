//! native v2 心跳循环 + 单槽领活循环。
//!
//! 与 v1（main.rs::heartbeat_loop / slot_loop）刻意分开，不复用同一份：native 心跳要带 facts
//! 快照与 fence ack（epoch/factsHash/fencedExecutionIds），领活走 `/v2/jobs/next` 且先经
//! `adapt_native_job` 校验漂移再展开 argv。硬合进 v1 会让两个 wire 语义在同一个循环里互相
//! 干扰（§4.1：两套状态机共享内部事件，wire DTO 独立）。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, anyhow};
use forge_proto::generated::native_heartbeat_request::NativeHeartbeatRequest;
use forge_proto::generated::native_heartbeat_request::NativeHeartbeatRequestFacts;
use forge_proto::generated::native_jobs_next_response::NativeJobsNextResponse;

use crate::exec::executor::{ExecutionRequest, NativeExecutionRequest, RunOutcome, new_execution_control};
use crate::exec::logs::{JobLog, LogBroadcastRegistry};
use crate::exec::native_plan::{adapt_native_job, NativeRunnerSnapshot};
use crate::exec::{ActiveJobHandle, ActiveJobs, now_millis};
use crate::mgr::client::{Backoff, NativeReportOutcome, NativeResultStatus};
use crate::mgr::{ActivePhase, ManagerClient};

use super::catalog::NativeCatalog;

/// native 心跳/领活共享的、跨槽位不变的上下文（与 v1 SlotEnv 同构，但字段是 native 专属）。
#[derive(Clone)]
pub struct NativeLoopEnv {
    pub mgr: Arc<ManagerClient>,
    pub runner_token: Arc<String>,
    pub epoch: u64,
    pub facts: Arc<NativeHeartbeatRequestFacts>,
    pub snapshot: Arc<NativeRunnerSnapshot>,
    pub catalog: Arc<NativeCatalog>,
    pub executor: Arc<dyn crate::exec::executor::Executor>,
    pub workspace_root: PathBuf,
    pub workspace_store: Arc<crate::sync::WorkspaceStore>,
    pub log_dir: PathBuf,
    pub log_broadcast: Arc<LogBroadcastRegistry>,
    pub active_jobs: ActiveJobs,
    pub manager_reachable: Arc<AtomicBool>,
    pub max_log_bytes: u64,
}

/// 待回执的 fence ack：manager 在心跳响应里下发 fenceExecutions，runner 取消本地 execution 后，
/// 把它们的 executionId 放进下一次心跳请求的 fencedExecutionIds 作为确认（§4.3 fence 回执）。
#[derive(Default)]
pub struct FenceAckQueue {
    inner: std::sync::Mutex<Vec<String>>,
}

impl FenceAckQueue {
    pub fn drain(&self) -> Vec<String> {
        let mut guard = self.inner.lock().expect("fence ack 锁中毒");
        std::mem::take(&mut *guard)
    }

    pub fn push(&self, execution_id: String) {
        self.inner.lock().expect("fence ack 锁中毒").push(execution_id);
    }
}

/// native 心跳：固定 10s，携带 epoch + facts + fence ack。facts 在当前最小实现里进程内不变
/// （重启才 bump epoch），所以 drift 只会发生在重启/facts 重新采集；收到 fenceExecutions 时
/// 取消本地对应 execution 并入队 ack。
pub async fn native_heartbeat_loop(env: NativeLoopEnv, fence_ack: Arc<FenceAckQueue>) {
    let NativeLoopEnv { mgr, runner_token, epoch, facts, active_jobs, manager_reachable, .. } = env;
    let mut backoff = Backoff::new();
    loop {
        let req = NativeHeartbeatRequest {
            epoch,
            facts: (*facts).clone(),
            fenced_execution_ids: fence_ack
                .drain()
                .into_iter()
                .filter_map(|id| id.parse().ok())
                .collect(),
        };
        match mgr.native_heartbeat(&runner_token, req).await {
            Ok(resp) => {
                backoff.reset();
                manager_reachable.store(true, Ordering::Relaxed);
                handle_native_fences(&resp.fence_executions, &active_jobs, &fence_ack).await;
            }
            Err(err) => {
                manager_reachable.store(false, Ordering::Relaxed);
                tracing::warn!(error = %err, "native 心跳失败");
                backoff.wait_and_grow().await;
                continue;
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
    }
}

async fn handle_native_fences(
    fences: &[forge_proto::generated::native_heartbeat_response::NativeHeartbeatResponseFenceExecutionsItem],
    active_jobs: &ActiveJobs,
    fence_ack: &Arc<FenceAckQueue>,
) {
    for fence in fences {
        let job_id = (*fence.job_id).clone();
        let execution_id = (*fence.execution_id).clone();
        tracing::warn!(job_id, execution_id, "manager 下发 native fence，取消本地 execution");
        if let Some(handle) = active_jobs.lock().await.get(&job_id).cloned() {
            // 取消后必须回执，manager 才能释放被 fence 的槽位（§4.3 / native.ts fenceAckAt）。
            handle
                .termination
                .try_set(crate::exec::timeout::TerminationReason::ManualCancel);
            handle.executor.cancel(&handle.cancel, &handle.control).await;
        }
        fence_ack.push(execution_id);
    }
}

/// native 单槽领活：`/v2/jobs/next` → adapt（漂移校验）→ catalog 展开 argv → executor 执行 →
/// 上报 running/result。每个槽位一个 task，`max_concurrent=1` 时即单循环。
pub async fn native_slot_loop(env: NativeLoopEnv) {
    let NativeLoopEnv {
        mgr, runner_token, epoch, snapshot, catalog, executor, workspace_root, workspace_store, log_dir, log_broadcast, active_jobs, max_log_bytes, ..
    } = env;
    let facts_hash = snapshot.facts_hash.clone();
    let mut backoff = Backoff::new();
    loop {
        match mgr.poll_next_native_job(&runner_token).await {
            Ok(Some(spec)) => {
                backoff.reset();
                run_native_job(
                    &mgr, &runner_token, epoch, &facts_hash, &snapshot, &catalog, &executor,
                    &workspace_root, &workspace_store, &log_dir, &log_broadcast, &active_jobs, max_log_bytes, &spec,
                )
                .await;
            }
            Ok(None) => {
                // 204：无可领活，正常空转。native route 不带 wait，sleep 一段再轮询，避免空转打满 CPU。
                backoff.reset();
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
            Err(err) => {
                tracing::warn!(error = %err, "native 领活失败，退避重试");
                backoff.wait_and_grow().await;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_native_job(
    mgr: &ManagerClient,
    runner_token: &str,
    epoch: u64,
    facts_hash: &str,
    snapshot: &NativeRunnerSnapshot,
    catalog: &NativeCatalog,
    executor: &Arc<dyn crate::exec::executor::Executor>,
    workspace_root: &std::path::Path,
    workspace_store: &crate::sync::WorkspaceStore,
    log_dir: &std::path::Path,
    log_broadcast: &LogBroadcastRegistry,
    active_jobs: &ActiveJobs,
    max_log_bytes: u64,
    spec: &NativeJobsNextResponse,
) {
    let job_id = (*spec.job_id).clone();
    let execution_id = (*spec.execution_id).clone();

    // 漂移校验（facts fence）：assignment 与 payload spawn 之间 facts/catalog 可能漂移，
    // 任何不匹配都必须在 argv 前失败，绝不把新 wrapper 代表旧 execution 执行。
    let plan = match adapt_native_job(spec, snapshot) {
        Ok(plan) => plan,
        Err(err) => {
            // 不 spawn、不假报 success。drift 时 manager 已在 heartbeat 侧 fail-closed（
            // RUNNER_ENV_CHANGED），这里只记日志并放弃；上报也会被 manager 判 stale。
            tracing::error!(job_id, execution_id, error = %err, "native job facts 漂移，放弃执行");
            return;
        }
    };

    // 🔴 **日志 writer 在"任何可能失败的准备步骤"之前打开**，位置与 Docker 侧一致
    // （`exec/mod.rs::run_one` 的 `JobLog::open` 同样是第一件事）。理由就是那边那段 2026-08-27
    // 真机事故复盘的同一条：容器/进程还没起来就失败时，如果日志文件还不存在，用户点开日志
    // 看到的是 404「runner 上没有这次 job 的日志」，而真实原因只在 result 的 error 字段里——
    // 排查的人会先怀疑"日志功能坏了"，而不是"这次执行根本没起来"。
    // 早前这里把 open 放在这些分支**之后**，于是 pods 缓存不适用 / 建 HOME 失败 / 建 staging
    // 失败 / catalog 展开失败四条路一条日志都没有，与 Docker 侧的形态不一致。
    let mut log = match JobLog::open(log_dir, &job_id, plan.job_secret.as_str(), log_broadcast, max_log_bytes).await {
        Ok(log) => log,
        Err(err) => {
            tracing::error!(job_id, error = %err, "打开 native job 日志失败");
            report_native_failure(mgr, runner_token, epoch, facts_hash, &job_id, &execution_id, format!("打开日志失败: {err}")).await;
            return;
        }
    };
    let report_ctx = NativeReportCtx {
        mgr,
        runner_token,
        epoch,
        facts_hash,
        job_id: &job_id,
        execution_id: &execution_id,
    };

    // native v2 不经过 workspace-init/reserve，不能消费带有 Pods cache 命中标记的 workspace。
    // 如果未来有人把 native 接到同步路径，必须在执行前响亮失败，不能拿着未物化的 Pods 继续构建。
    let workspace = workspace_store
        .get_or_create(crate::sync::WsKey {
            project_id: plan.project_id.clone(),
            project: plan.project.clone(),
            workspace_tag: plan.workspace_tag.clone(),
        })
        .await;
    match workspace.load_meta().await {
        Ok(meta) if meta.pods_cache_hit => {
            let reason = "native 执行路径不经过 reserve，因此不支持 Pods 缓存物化；该 workspace 标记了缓存命中，拒绝以空 Pods 继续构建";
            tracing::error!(job_id, execution_id, %reason, "native job 命中不支持的 Pods cache 状态，拒绝执行");
            fail_native_early(&report_ctx, &mut log, reason.to_string()).await;
            return;
        }
        Ok(_) => {}
        Err(err) => {
            tracing::warn!(job_id, execution_id, error = %err, "native 执行前读取 workspace.json 失败，按无 Pods cache 命中继续");
        }
    }

    let job_home = workspace_root.join("jobs").join(&job_id).join("home");
    if let Err(err) = tokio::fs::create_dir_all(&job_home).await {
        tracing::error!(job_id, error = %err, "创建 native job-private HOME 失败");
        fail_native_early(&report_ctx, &mut log, format!("创建 job-private HOME 失败: {err}")).await;
        return;
    }
    // execution-scoped staging：产物必须落在 `<staging_root>/<job_id>/<execution_id>/` 下，否则
    // 产物同源校验（manager 侧 assertManifestBindsToExecution + 本机 collect_manifest 前缀校验）拒绝。
    //
    // 🔴 **这个目录在 job 终态之后仍然要被读取，禁止在 job 收口或 early/stale 分支按推测删除它。**
    // `artifact-leaf` 下载端点直接以 `<staging_root>/<job_id>/<execution_id>` 为读取根（见
    // `services/jobs.rs` 里 `store.staging_scope` 处的前缀复验），而 manifest 又是它在落盘之后
    // 才上报的 ⇒ 收口时删掉它＝让已经成功、已经回给 client 的构建**拉不到产物**。
    // 安全回收需要独立的 durable attempt ledger + manager 驱动的 reclaim（task #11），
    // 不能靠 runner 端按"看起来像垃圾"推断：execution_id 只有 72 bit 随机、DB 无唯一约束，
    // 将来一旦 requeue 复用，删旧 scope 就是**无声地删掉下一次执行要用的数据**。
    let staging_root = workspace_root.join("jobs");
    let staging_scope = staging_root.join(&job_id).join(&execution_id);
    if let Err(err) = tokio::fs::create_dir_all(&staging_scope).await {
        tracing::error!(job_id, error = %err, "创建 execution-scoped staging 目录失败");
        fail_native_early(&report_ctx, &mut log, format!("创建 staging 目录失败: {err}")).await;
        return;
    }

    let handle = ActiveJobHandle {
        execution_id: execution_id.clone(),
        phase: Arc::new(tokio::sync::Mutex::new(ActivePhase::Running)),
        cancel: Arc::new(AtomicBool::new(false)),
        cancel_dispatched: Arc::new(AtomicBool::new(false)),
        termination: Arc::new(crate::exec::timeout::TerminationLatch::new()),
        control: new_execution_control(),
        executor: Arc::clone(executor),
        started_at_ms: now_millis(),
    };
    active_jobs.lock().await.insert(job_id.clone(), handle.clone());

    // 展开受控 argv/env：argv[0] 必须是 catalog 里的 wrapper 绝对路径。env 在 executor 侧会
    // env_clear，因此这里必须补回 PATH/HOME；其余 job 上下文经 FORGE_* 传给 wrapper。
    let (argv, mut env) = match catalog.expand(&plan, workspace_root) {
        Ok(pair) => pair,
        Err(err) => {
            fail_native_early(&report_ctx, &mut log, err.to_string()).await;
            active_jobs.lock().await.remove(&job_id);
            return;
        }
    };
    env.insert("PATH".to_string(), "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin".to_string());
    env.insert("HOME".to_string(), job_home.to_string_lossy().into_owned());
    env.insert("FORGE_OUTPUT_DIR".to_string(), staging_scope.to_string_lossy().into_owned());

    // 上报 running：native 必须回带 assignment 冻结的 epoch/factsHash；manager 回 stale 时
    // 停止本机 execution（§4.1 / report_native_running 的调用约定）。
    match mgr.report_native_running(runner_token, &job_id, &execution_id, epoch, facts_hash).await {
        Ok(resp) if resp.accepted => {}
        Ok(_) => {
            tracing::warn!(job_id, "native running 上报被 manager 判 stale，放弃执行");
            log.append("[forge] native running 上报被 manager 判 stale（这次执行已被 fence），放弃执行").await;
            log.finalize().await;
            active_jobs.lock().await.remove(&job_id);
            return;
        }
        Err(err) => {
            tracing::warn!(job_id, error = %err, "native running 上报失败，继续执行（result 上报是必达层）");
        }
    }

    let cwd = workspace_root.to_path_buf();
    let request = ExecutionRequest::NativeV2(NativeExecutionRequest {
        argv: &argv,
        cwd: &cwd,
        env: &env,
    });

    let outcome = executor.run(request, &mut log, handle.cancel.clone(), handle.control.clone()).await;

    let (status, error, manifest) = match outcome {
        Ok(RunOutcome::Success) => {
            // 产物同源 manifest：只有 runner 知道产物落哪、内容 hash 是什么。失败 = 产物契约失败
            //（§8.1 产物必须来自本 execution，不是"构建 exit 0 就算了"）。
            // 注意：manager 侧对 succeeded 终态强制要求 manifest（manager/schema/api.ts:306），
            // 所以每个 target 的 wrapper（含 ios.preflight）都必须往 FORGE_OUTPUT_DIR 写出真实产物
            // （preflight 写出检查报告），空 staging 判失败。
            match collect_and_persist_leaf_store(log_dir, &staging_root, &job_id, &execution_id, facts_hash, plan.source_digest.as_deref(), plan.job_secret.as_str()).await {
                Ok(manifest) => {
                    #[cfg(test)]
                    crate::sync::pods_cache::mark_test_leaf_store_persisted();
                    crate::sync::pods_cache::publish_after_success_for_workspace(
                        workspace_store,
                        &job_id,
                        &plan.project_id,
                        &plan.project,
                        plan.workspace_tag.clone(),
                        true,
                    )
                    .await;
                    (NativeResultStatus::Succeeded, None, Some(manifest))
                },
                Err(err) => (
                    NativeResultStatus::Failed,
                    Some(format!("产物 manifest 收集失败: {err:#}")),
                    None,
                ),
            }
        }
        Ok(RunOutcome::Canceled) => (NativeResultStatus::Canceled, None, None),
        Ok(RunOutcome::Failed(msg)) => (NativeResultStatus::Failed, Some(msg), None),
        Err(err) => (NativeResultStatus::Failed, Some(format!("native 执行编排失败: {err}")), None),
    };

    // 与 Docker 执行链同一条终态顺序：先关闭日志 writer、刷新最终 mtime/identity 和 watermark，
    // 再上报 result。否则 native succeeded 可能让 manager 先看到终态，而日志 token 仍是旧值
    // ——那一刻新到的 log-view 读者会把"文件比水位新"读成日志被外部改写。
    log.finalize().await;
    // result 上报必达：网络/5xx 退避重试，直到 manager 接受或永久拒绝。
    report_native_result_until_settled(mgr, runner_token, epoch, facts_hash, &job_id, &execution_id, status, error, manifest).await;

    active_jobs.lock().await.remove(&job_id);
}

/// 成功终态的产物收尾：扫 staging 目录算同源 manifest，并把同一批条目落成"叶子下载清单"。
///
/// 🔴 **落盘必须先于 result 上报**，顺序不能反：manager 一收到 succeeded 就把
/// `artifactManifest` 回给 client，client 立刻会来打 `artifact-leaf`。反过来（先上报再落盘）
/// 会开出一个"job 已成功、清单还没有"的窗口，client 在那个窗口里拿到的是 404 `ARTIFACT_GONE`
/// ——一个"产物没了"的假消息，而真相是"还没写完"。落盘失败因此直接判这次构建失败（宁可不
/// 给成功，也不给一个拉不到产物的成功）。
///
/// 两步共用同一次目录扫描（`CollectedArtifacts::entries`），不是扫两遍：扫两遍会把 577MB/1660
/// 文件的 `.app` 整个重读重 hash 一次，而且两次扫描之间文件被改动的话，上报的 manifest 与落盘
/// 的查找表就会不一致——那正是这份清单存在的意义所在。
async fn collect_and_persist_leaf_store(
    log_dir: &std::path::Path,
    staging_root: &std::path::Path,
    job_id: &str,
    execution_id: &str,
    facts_hash: &str,
    source_digest: Option<&str>,
    job_secret: &str,
) -> anyhow::Result<forge_proto::generated::post_native_job_result_request::PostNativeJobResultRequestManifest> {
    let collected = crate::exec::native_artifact::collect_manifest(&staging_root.to_string_lossy(), job_id, execution_id, facts_hash, source_digest)?;
    let store = crate::exec::native_artifact_store::NativeLeafStore::from_entries(job_secret, job_id, execution_id, &collected.scope, &collected.entries)?;
    crate::exec::native_artifact_store::persist(log_dir, &store).await?;
    Ok(collected.manifest)
}

async fn report_native_failure(
    mgr: &ManagerClient,
    runner_token: &str,
    epoch: u64,
    facts_hash: &str,
    job_id: &str,
    execution_id: &str,
    error: String,
) {
    report_native_result_until_settled(mgr, runner_token, epoch, facts_hash, job_id, execution_id, NativeResultStatus::Failed, Some(error), None).await;
}

/// 领活之后、真正跑构建之前那些失败分支的**统一收口**：把原因写进 job 日志 → 终结 writer →
/// 上报失败。三条顺序都不能换：
///
/// * **先写日志再上报**——上报一到终态，manager 就可能让 Web 去拉 log-view；原因那时才写会
///   让用户先看到一个没有原因的空日志。
/// * **finalize 在 report 之前**——与终态路径同一条不变量（见 `run_native_job` 末尾的注释）：
///   否则新到的 log-view 读者会看到"文件比水位新"，而那个形状与"日志被外部改写"一模一样。
/// * **上报不写日志**——`report_native_failure` 的失败只记 tracing，不回写日志：日志 writer
///   此刻已经收尾，再 append 会落在一个没有 reader 的文件里（而且 `finalize` 之后的写入不会
///   再更新 watermark），徒增"日志里有、状态里没有"的分叉。
async fn fail_native_early(ctx: &NativeReportCtx<'_>, log: &mut JobLog<'_>, reason: String) {
    let NativeReportCtx { mgr, runner_token, epoch, facts_hash, job_id, execution_id } = *ctx;
    log.append(&format!("[forge] {reason}")).await;
    log.finalize().await;
    report_native_failure(mgr, runner_token, epoch, facts_hash, job_id, execution_id, reason).await;
}

// ⚠️ **这是压掉，不是修好**（2026-09-01，与 cli/pull.rs 同一决策）：9 个参数、clippy 上限 7，
// 纯风格问题、无功能缺陷；真修法是把参数收进 struct，要动调用链，风险大于收益。
// 压掉的理由是「一个永远红的检查等于没有检查」——见 crates/forge-client/src/cli/pull.rs
// 上方那段完整说明。看到这条 allow 不要理解成「这里没问题」。
#[allow(clippy::too_many_arguments)]
async fn report_native_result_until_settled(
    mgr: &ManagerClient,
    runner_token: &str,
    epoch: u64,
    facts_hash: &str,
    job_id: &str,
    execution_id: &str,
    status: NativeResultStatus,
    error: Option<String>,
    manifest: Option<forge_proto::generated::post_native_job_result_request::PostNativeJobResultRequestManifest>,
) {
    let mut backoff = Backoff::new();
    loop {
        match mgr
            .report_native_result(runner_token, job_id, execution_id, epoch, facts_hash, status, error.clone(), manifest.clone())
            .await
        {
            Ok(NativeReportOutcome::Accepted(resp)) if resp.accepted => return,
            Ok(NativeReportOutcome::Accepted(_)) => {
                // stale：manager 已经 fence 这次执行，**manager 侧知道这件事、job 归宿已定**，
                // 所以这里放手是安全的。⚠️ 下面那条 4xx 分支不能照抄这一句，理由完全不同。
                tracing::warn!(job_id, "native result 上报被 manager 判 stale，放弃");
                return;
            }
            Ok(NativeReportOutcome::PermanentlyRejected { status: http, code, message }) => {
                tracing::error!(
                    job_id,
                    execution_id,
                    http,
                    code = ?code,
                    error = %message,
                    "native result 被 manager 终局拒绝（4xx），停止重试——退避循环会把这台单 slot 的机器永久占死"
                );
                let ctx = NativeReportCtx { mgr, runner_token, epoch, facts_hash, job_id, execution_id };
                let rejection = NativeRejection { http, code: code.as_deref(), message: &message };
                report_rejection_as_failure(&ctx, &rejection, manifest.as_ref()).await;
                return;
            }
            Err(err) => {
                tracing::warn!(job_id, error = %err, "native result 上报失败（没问到答案），退避重试");
                backoff.wait_and_grow().await;
            }
        }
    }
}

/// 补救用的上报次数上限。⚠️ 不是"重试次数"，是**放弃之前的尝试次数**：这条请求体极小
/// （不带 manifest），会成功的概率远高于刚被拒的那次；但网络真的不通时，一直试下去只会
/// 让这台 `maxConcurrent = 1` 的机器继续被占着——那件事的真实归宿是 manager 侧 lease 到期，
/// 不是这里 eventually 成功。所以设上限，然后**响亮地**放弃。
const REJECTED_REPORT_RESCUE_ATTEMPTS: usize = 5;

/// 4xx 终局拒绝之后的补救上报：把这条 job 送去 `failed` 终态，而不是把它留在非终态等 lease 超时。
///
/// 【为什么必须发这一枪，而不是直接 return】stale 那条路径可以直接放弃，理由写在它注释里
/// （manager 已经 fence、归宿已定）。4xx 完全不同：manager 只是**拒了这一次请求体**，
/// `native_jobs.status` 还停在 `running`，没有 fence、没人改状态。runner 一放手，这条 job 只能
/// 等 lease TTL 被判 `LEASE_EXPIRED` ⇒ 用户在管理页和 `forge status` 上看到的是**「租约过期」**，
/// 真实原因却是**「产物清单超过 manager 请求体上限」**。这不是"什么都不响"，是 §㉞ 那种
/// **说了但说错了**——比不响更坏：照着"租约过期"去重试、去查网络，永远查不到根因。
///
/// 【为什么这一枪不会再被打死】协议要求非 succeeded **不得**带 manifest
/// （`manager/schema/api.ts:344`）、failed 必须带非空 `error`（`:337`）⇒ 请求体只有那句
/// 人话原因，几十字节，不会再撞同一个 413。原因里带上**条数与字节数这两个原始数字**，
/// 让排障的人不必再去猜"到底超限多少"。
/// 一次 native result 上报的固定上下文（job + 身份 + fence 三元组）。
///
/// 【为什么抽出来】补救上报本身只需要"往哪条 job 报、以谁的身份报"这一组事实；把它们保持成
/// 6 个位置参数会让函数撞到 10 参数上限，而 `#[allow(clippy::too_many_arguments)]` 是**压掉**
/// 不是修好（本文件另一处那条 allow 的注释自己就这么写）。收进一个 struct 之后参数从 10 降到 3。
struct NativeReportCtx<'a> {
    mgr: &'a ManagerClient,
    runner_token: &'a str,
    epoch: u64,
    facts_hash: &'a str,
    job_id: &'a str,
    execution_id: &'a str,
}

/// manager 对某次上报的终局拒绝（HTTP 4xx）。
struct NativeRejection<'a> {
    http: u16,
    code: Option<&'a str>,
    message: &'a str,
}

async fn report_rejection_as_failure(
    ctx: &NativeReportCtx<'_>,
    rejection: &NativeRejection<'_>,
    manifest: Option<&forge_proto::generated::post_native_job_result_request::PostNativeJobResultRequestManifest>,
) {
    let NativeReportCtx { mgr, runner_token, epoch, facts_hash, job_id, execution_id } = *ctx;
    let NativeRejection { http, code, message } = *rejection;
    let size_note = match manifest {
        Some(m) => {
            let bytes = serde_json::to_vec(m).map(|v| v.len()).unwrap_or_default();
            format!("；被拒的那次上报带产物清单 {} 条 / 序列化后 {bytes} 字节", m.artifacts.len())
        }
        None => "（被拒的这次上报本来就不带清单）".to_string(),
    };
    let reason = format!("native result 上报被 manager 终局拒绝（HTTP {http} code={code:?}）：{message}{size_note}");

    let mut backoff = Backoff::new();
    for attempt in 0..REJECTED_REPORT_RESCUE_ATTEMPTS {
        match mgr
            .report_native_result(runner_token, job_id, execution_id, epoch, facts_hash, NativeResultStatus::Failed, Some(reason.clone()), None)
            .await
        {
            // accepted ⇒ job 已进 failed 终态，用户看到的是真实原因，不是"租约过期"。
            Ok(NativeReportOutcome::Accepted(resp)) if resp.accepted => {
                tracing::warn!(job_id, attempt, "已按失败终态上报（原因：result 被 manager 终局拒绝），不再重试原上报");
                return;
            }
            Ok(NativeReportOutcome::Accepted(_)) => {
                tracing::warn!(job_id, "补救上报被判 stale：manager 已 fence 这次执行，job 归宿已由 manager 定，放弃");
                return;
            }
            Ok(NativeReportOutcome::PermanentlyRejected { status, code: rescue_code, message: rescue_msg }) => {
                tracing::error!(
                    job_id,
                    http = status,
                    code = ?rescue_code,
                    error = %rescue_msg,
                    "连失败终态都被 manager 终局拒绝——这条 job 大概率会停在非终态直到 lease 过期，                     用户看到的 LEASE_EXPIRED 不是真实原因；需要人工介入"
                );
                return;
            }
            Err(err) => {
                tracing::warn!(job_id, error = %err, attempt, "补救上报没送到（网络/5xx），退避后再试");
                backoff.wait_and_grow().await;
            }
        }
    }
    tracing::error!(
        job_id,
        attempts = REJECTED_REPORT_RESCUE_ATTEMPTS,
        "补救上报试满仍未成功：这条 job 会被 manager 按 lease 过期收掉，届时 LEASE_EXPIRED          是**归宿**不是原因，真实原因是上面那条『native result 被 manager 终局拒绝』"
    );
}

/// 供 main.rs 构造 env 前校验：native runner 必须有至少一个可执行 wrapper，否则注册一台永远
/// 领不到活的机器没有意义。
pub fn validate_native_env(
    catalog: &NativeCatalog,
    snapshot: &NativeRunnerSnapshot,
) -> Result<()> {
    if catalog.revision.is_empty() || snapshot.wrapper_digests.is_empty() {
        return Err(anyhow!("native catalog 没有任何可执行 wrapper，拒绝注册"));
    }
    if snapshot.facts_hash.is_empty() {
        return Err(anyhow!("native factsHash 为空，拒绝注册"));
    }
    Ok(())
}

/// 测试辅助：构造一个最小 NativeLoopEnv 所需的 HashMap（占位，避免未使用告警在集成里残留）。
#[allow(dead_code)]
fn _placeholder_env_map() -> HashMap<String, String> {
    HashMap::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::mpsc;

    const FACTS: &str = "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

    struct SuccessfulNativeExecutor;

    #[async_trait]
    impl crate::exec::executor::Executor for SuccessfulNativeExecutor {
        fn kind(&self) -> crate::exec::executor::ExecutorKind {
            crate::exec::executor::ExecutorKind::MacOSNative
        }

        async fn preflight(&self) -> anyhow::Result<()> {
            Ok(())
        }

        async fn run(
            &self,
            request: crate::exec::executor::ExecutionRequest<'_>,
            _log: &mut JobLog<'_>,
            _cancel: Arc<AtomicBool>,
            _control: crate::exec::executor::ExecutionControlRef,
        ) -> Result<RunOutcome, crate::exec::executor::ExecutionError> {
            let crate::exec::executor::ExecutionRequest::NativeV2(native) = request else {
                return Err(crate::exec::executor::ExecutionError::new("测试执行器收到非 native 请求"));
            };
            let output_dir = native
                .env
                .get("FORGE_OUTPUT_DIR")
                .expect("native 请求必须带 FORGE_OUTPUT_DIR");
            std::fs::create_dir_all(output_dir).unwrap();
            std::fs::write(PathBuf::from(output_dir).join("out.bin"), b"native output").unwrap();
            Ok(RunOutcome::Success)
        }

        async fn cancel(
            &self,
            _cancel: &Arc<AtomicBool>,
            _control: &crate::exec::executor::ExecutionControlRef,
        ) {
        }
    }

    /// **故意失败**的执行器：先往 job 日志写一行，再返回 `Failed`。
    ///
    /// C2 用它而不是 `SuccessfulNativeExecutor`：失败路径与成功路径**共用同一条**
    /// `log.finalize()` → `report_native_result_until_settled` 顺序（`loop_.rs` 里那两行对四种
    /// 状态一视同仁），所以它足够测 Q1/Q3，而且不需要 staging/叶子清单 fixture。
    /// ⚠️ **范围声明**：成功路径的**产物 manifest 收集那一半不在本测试覆盖内**——本测试锁的是
    /// 终态顺序，不是收集逻辑。
    ///
    /// 另外它必须写日志：日志为空时 `committed_bytes == 磁盘长度 == 0`、mtime 也不变，于是
    /// "token 是不是终态"这个断言对任何实现都成立（§㊸ 的空覆盖）——写上内容才有可判别的差异。
    struct FailingNativeExecutor;

    #[async_trait]
    impl crate::exec::executor::Executor for FailingNativeExecutor {
        fn kind(&self) -> crate::exec::executor::ExecutorKind {
            crate::exec::executor::ExecutorKind::MacOSNative
        }

        async fn preflight(&self) -> anyhow::Result<()> {
            Ok(())
        }

        async fn run(
            &self,
            request: crate::exec::executor::ExecutionRequest<'_>,
            log: &mut JobLog<'_>,
            _cancel: Arc<AtomicBool>,
            _control: crate::exec::executor::ExecutionControlRef,
        ) -> Result<RunOutcome, crate::exec::executor::ExecutionError> {
            let crate::exec::executor::ExecutionRequest::NativeV2(native) = request else {
                return Err(crate::exec::executor::ExecutionError::new("测试执行器收到非 native 请求"));
            };
            let output_dir = native
                .env
                .get("FORGE_OUTPUT_DIR")
                .expect("native 请求必须带 FORGE_OUTPUT_DIR");
            std::fs::create_dir_all(output_dir).unwrap();
            std::fs::write(PathBuf::from(output_dir).join("out.bin"), b"native output").unwrap();
            log.append("builder: wrote one line so the watermark is non-trivial").await;
            Ok(RunOutcome::Failed("故意失败：C2 走最小终态路径".to_string()))
        }

        async fn cancel(
            &self,
            _cancel: &Arc<AtomicBool>,
            _control: &crate::exec::executor::ExecutionControlRef,
        ) {
        }
    }

    /// 🔴 这条测试锁的是**"被终局拒绝之后 job 去了哪里"**，不是"有没有无限重试"。
    ///
    /// 为什么不能只测"不再无限重试"：一个"直接 `return`、什么都不再发"的实现同样能通过那条弱
    /// 断言（§㊸——笨实现也能通过的验收不成立）。而那个笨实现的后果比挂死更坏：job 停在
    /// `running` 等 lease 超时，用户在管理页与 `forge status` 上看到的诊断是**「租约过期」**，
    /// 真实原因却是**「产物清单超过 manager 请求体上限」**——这是 §㉞ 的"说了但说错了"。
    ///
    /// 所以断言三件事，缺一不可：
    /// ① 恰好两次请求（第二次是补救上报）——"无限重试"会在 >2 时红，"直接放弃"会在第 2 条
    ///    请求根本没发出来时红；
    /// ② 第二次请求必须是 `status=failed` + `manifest=null`（协议：非 succeeded 不得带 manifest）
    ///    ⇒ 请求体极小，不会再撞同一个 413；
    /// ③ `error` 里必须带**条数与字节数这两个原始数字**，否则人还是得去猜超限多少。
    #[tokio::test]
    async fn permanent_rejection_is_followed_by_a_failed_report_naming_the_size() {
        let staging = std::env::temp_dir().join(format!("forge-native-rescue-{}", std::process::id()));
        let scope = staging.join("jobs").join("job_rescue000001").join("exe_rescue00001");
        std::fs::create_dir_all(&scope).expect("建 staging 失败");
        std::fs::write(scope.join("out.bin"), b"payload").expect("写产物失败");
        let collected = crate::exec::native_artifact::collect_manifest(&staging.join("jobs").to_string_lossy(), "job_rescue000001", "exe_rescue00001", FACTS, None).expect("收集失败");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("绑定失败");
        let addr = listener.local_addr().expect("读地址失败");
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            for n in 0..2 {
                let (mut socket, _) = listener.accept().await.expect("accept 失败");
                let text = read_one_request(&mut socket).await;
                tx.send(text).ok();
                let (status, body) = if n == 0 {
                    (413u16, r#"{"error":"请求体超过 5242880 字节上限","code":"TOO_LARGE"}"#)
                } else {
                    (200u16, r#"{"accepted":true}"#)
                };
                // 🔴 必须带齐 native 协商 header：`observe_native_manager_protocol` 对**缺头**
                // 的处理是 fail-closed 判成 `Incompatible` → 返回 `Err`，于是 413 会被压进
                // "没问到答案"那一类、永远不会进 `PermanentlyRejected` 分支。这个坑是今天现场
                // 撞出来的（假 manager 少带头 → 测试表现为"还在无限退避"而不是"分类没生效"）。
                let resp = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{}: {}\r\n{}: {}\r\n{}: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len(),
                    forge_proto::control_protocol::MANAGER_NATIVE_DIGEST_HEADER,
                    forge_proto::control_protocol::NATIVE_CONTROL_PROTOCOL_DIGEST,
                    forge_proto::control_protocol::MANAGER_NATIVE_REVISION_HEADER,
                    forge_proto::control_protocol::NATIVE_CONTROL_PROTOCOL_REVISION,
                    forge_proto::control_protocol::MANAGER_NATIVE_MIN_PEER_REVISION_HEADER,
                    forge_proto::control_protocol::NATIVE_CONTROL_PROTOCOL_MIN_PEER_REVISION,
                );
                socket.write_all(resp.as_bytes()).await.ok();
            }
        });

        let mgr = ManagerClient::new(format!("http://{addr}"));
        // 整体套一层超时：这条测试断言的是"不再无限重试"，如果实现退化成无限重试，
        // 它必须**当场失败**，而不是把整个测试任务挂在那里（挂死的测试等于没有测试）。
        let settled = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            report_native_result_until_settled(
                &mgr,
                "tok",
                9,
                FACTS,
                "job_rescue000001",
                "exe_rescue00001",
                NativeResultStatus::Succeeded,
                None,
                Some(collected.manifest.clone()),
            ),
        )
        .await;

        let mut requests = Vec::new();
        while let Ok(req) = rx.try_recv() {
            requests.push(req);
        }
        // 超时也要把"服务端到底收到几次、收到什么"打出来——只报"超时"等于让人去重跑一遍才知道原因。
        let summary = format!(
            "服务端收到 {} 次请求：{}",
            requests.len(),
            requests
                .iter()
                .map(|r| {
                    let head = r.lines().next().unwrap_or("(空)");
                    let json = body_of(r);
                    format!("{head} status={} manifestNull={} error={:?}", json["status"], json["manifest"].is_null(), json["error"].as_str().unwrap_or(""))
                })
                .collect::<Vec<_>>()
                .join("\n  ")
        );
        settled.unwrap_or_else(|_| panic!("20 秒内没结束 = 还在无限退避重试（补救路径没生效）。{summary}"));
        assert_eq!(requests.len(), 2, "必须恰好两次：一次被拒、一次补救（>2 = 还在无限重试；=1 = 直接放弃，job 会等成 LEASE_EXPIRED）。实际 {}
{requests:#?}", requests.len());

        let first = body_of(&requests[0]);
        assert_eq!(first["status"], "succeeded", "第一次是原始上报");
        assert!(!first["manifest"].is_null(), "第一次带着那份被拒的清单");

        let rescue = body_of(&requests[1]);
        assert_eq!(rescue["status"], "failed", "补救上报必须把 job 送去 failed 终态，不能停在 running");
        assert!(rescue["manifest"].is_null(), "协议要求非 succeeded 不得带 manifest（否则又撞同一个 413）：{}", rescue["manifest"]);
        let error = rescue["error"].as_str().unwrap_or_default();
        assert!(error.contains("TOO_LARGE"), "原因里要写清是哪一次拒绝、什么码：{error}");
        assert!(error.contains("1 条"), "原因里要带真实条数：{error}");
        assert!(error.contains("字节"), "原因里要带真实字节数，否则人还得自己再去量：{error}");
        // 反向哨兵：这条路径的归宿**不是** lease 过期。
        assert!(!error.contains("LEASE_EXPIRED"), "不该把归宿写成原因：{error}");

        let _ = std::fs::remove_dir_all(&staging);
    }

    #[tokio::test]
    async fn native_success_publishes_pods_cache_after_manifest_persist() {
        const JOB_ID: &str = "job_nativecache0001";
        const EXECUTION_ID: &str = "exe_nativecache0001";
        const PROJECT_ID: &str = "prj_nativecache0001";
        const PROJECT: &str = "ios/native-cache-test";
        const WORKSPACE_TAG: &str = "wst_nativecache0001";
        const CHECKSUM: &str = "native-checksum";

        let root = std::env::temp_dir().join(format!("forge-native-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let catalog_dir = root.join("catalog");
        std::fs::create_dir_all(&catalog_dir).unwrap();
        std::fs::write(catalog_dir.join("ios.preflight.sh"), b"#!/bin/sh\n").unwrap();
        let catalog = NativeCatalog::load(&catalog_dir).unwrap();
        let target = crate::exec::native_plan::NativeTarget::Preflight;
        let wrapper_digest = catalog.digest_of(target).unwrap().to_string();
        let mut wrapper_digests = std::collections::BTreeMap::new();
        wrapper_digests.insert(target, wrapper_digest.clone());
        let snapshot = NativeRunnerSnapshot {
            epoch: 7,
            facts_hash: FACTS.to_string(),
            target_catalog_revision: catalog.revision.clone(),
            wrapper_digests,
        };

        let workspace_root = root.join("workspace-root");
        let workspace_store = crate::sync::WorkspaceStore::new(workspace_root.clone());
        let workspace = workspace_store
            .get_or_create(crate::sync::WsKey {
                project_id: PROJECT_ID.to_string(),
                project: PROJECT.to_string(),
                workspace_tag: Some(WORKSPACE_TAG.to_string()),
            })
            .await;
        let pods = workspace.src_dir().join("ios/Pods");
        std::fs::create_dir_all(&pods).unwrap();
        std::fs::write(pods.join("Manifest.lock"), format!("PODFILE CHECKSUM: {CHECKSUM}\n")).unwrap();
        std::fs::write(pods.join("PodFile.data"), b"native pods").unwrap();
        crate::sync::WorkspaceMeta {
            pods_cache_key: Some("a".repeat(64)),
            pods_cache_manifest_checksum: Some(CHECKSUM.to_string()),
            pods_cache_path: Some("ios/Pods".to_string()),
            pods_cache_hit: false,
            ..Default::default()
        }
        .store(&workspace.dir, &crate::ownership::WorkspaceOwner::default())
        .await
        .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for path_suffix in ["/status", "/result"] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let request = read_one_request(&mut socket).await;
                assert!(request.lines().next().unwrap_or_default().contains(path_suffix));
                let body = r#"{"accepted":true}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{}: {}\r\n{}: {}\r\n{}: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    forge_proto::control_protocol::MANAGER_NATIVE_DIGEST_HEADER,
                    forge_proto::control_protocol::NATIVE_CONTROL_PROTOCOL_DIGEST,
                    forge_proto::control_protocol::MANAGER_NATIVE_REVISION_HEADER,
                    forge_proto::control_protocol::NATIVE_CONTROL_PROTOCOL_REVISION,
                    forge_proto::control_protocol::MANAGER_NATIVE_MIN_PEER_REVISION_HEADER,
                    forge_proto::control_protocol::NATIVE_CONTROL_PROTOCOL_MIN_PEER_REVISION,
                    body,
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let publish_observer = Arc::new(crate::sync::pods_cache::PublishOrderObserver::default());
        crate::sync::pods_cache::set_test_publish_order_observer(Some(publish_observer.clone()));
        let mgr = ManagerClient::new(format!("http://{addr}"));
        let spec: NativeJobsNextResponse = serde_json::from_value(serde_json::json!({
            "jobId": JOB_ID,
            "executionId": EXECUTION_ID,
            "jobSecret": "native-secret",
            "projectId": PROJECT_ID,
            "project": PROJECT,
            "workspaceTag": WORKSPACE_TAG,
            "target": "ios.preflight",
            "simulatorHostArch": null,
            "selectedRunnerEpoch": 7,
            "selectedFactsHash": FACTS,
            "nativeTargetCatalogRevision": catalog.revision,
            "wrapperDigest": wrapper_digest,
            "sourceDigest": null
        }))
        .unwrap();
        let executor: Arc<dyn crate::exec::executor::Executor> = Arc::new(SuccessfulNativeExecutor);
        let active_jobs = crate::exec::new_active_jobs();
        let log_broadcast = LogBroadcastRegistry::new();
        run_native_job(
            &mgr,
            "runner-token",
            7,
            FACTS,
            &snapshot,
            &catalog,
            &executor,
            &workspace_root,
            &workspace_store,
            &root.join("logs"),
            &log_broadcast,
            &active_jobs,
            u64::MAX,
            &spec,
        )
        .await;
        server.await.unwrap();
        crate::sync::pods_cache::set_test_publish_order_observer(None);
        assert!(
            publish_observer.leaf_store_persisted.load(Ordering::SeqCst),
            "native 回填测试必须观察到 leaf store 已先落盘"
        );
        assert!(
            !publish_observer.publish_started_before_leaf_store.load(Ordering::SeqCst),
            "Pods cache publish 必须发生在 native leaf store persist 之后"
        );
        assert!(
            workspace_root
                .join("pods-cache")
                .join("a".repeat(64))
                .join("Pods/PodFile.data")
                .is_file(),
            "native 成功且产物 manifest 落盘后必须发布 Pods cache"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn native_rejects_a_workspace_marked_with_pods_cache_hit() {
        const JOB_ID: &str = "job_nativecacheguard1";
        const EXECUTION_ID: &str = "exe_nativecacheguard1";
        const PROJECT_ID: &str = "prj_nativecacheguard1";
        const PROJECT: &str = "ios/native-cache-guard";
        const WORKSPACE_TAG: &str = "wst_nativecacheguard1";

        let root = std::env::temp_dir().join(format!("forge-native-cache-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let catalog_dir = root.join("catalog");
        std::fs::create_dir_all(&catalog_dir).unwrap();
        std::fs::write(catalog_dir.join("ios.preflight.sh"), b"#!/bin/sh\n").unwrap();
        let catalog = NativeCatalog::load(&catalog_dir).unwrap();
        let target = crate::exec::native_plan::NativeTarget::Preflight;
        let wrapper_digest = catalog.digest_of(target).unwrap().to_string();
        let mut wrapper_digests = std::collections::BTreeMap::new();
        wrapper_digests.insert(target, wrapper_digest.clone());
        let snapshot = NativeRunnerSnapshot {
            epoch: 7,
            facts_hash: FACTS.to_string(),
            target_catalog_revision: catalog.revision.clone(),
            wrapper_digests,
        };

        let workspace_root = root.join("workspace-root");
        let workspace_store = crate::sync::WorkspaceStore::new(workspace_root.clone());
        let workspace = workspace_store
            .get_or_create(crate::sync::WsKey {
                project_id: PROJECT_ID.to_string(),
                project: PROJECT.to_string(),
                workspace_tag: Some(WORKSPACE_TAG.to_string()),
            })
            .await;
        std::fs::create_dir_all(&workspace.dir).unwrap();
        crate::sync::WorkspaceMeta {
            pods_cache_hit: true,
            ..Default::default()
        }
        .store(&workspace.dir, &crate::ownership::WorkspaceOwner::default())
        .await
        .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for _ in 0..2 {
                let Ok(Ok((mut socket, _))) = tokio::time::timeout(
                    std::time::Duration::from_millis(200),
                    listener.accept(),
                )
                .await
                else {
                    break;
                };
                let request = read_one_request(&mut socket).await;
                let body = r#"{"accepted":true}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{}: {}\r\n{}: {}\r\n{}: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    forge_proto::control_protocol::MANAGER_NATIVE_DIGEST_HEADER,
                    forge_proto::control_protocol::NATIVE_CONTROL_PROTOCOL_DIGEST,
                    forge_proto::control_protocol::MANAGER_NATIVE_REVISION_HEADER,
                    forge_proto::control_protocol::NATIVE_CONTROL_PROTOCOL_REVISION,
                    forge_proto::control_protocol::MANAGER_NATIVE_MIN_PEER_REVISION_HEADER,
                    forge_proto::control_protocol::NATIVE_CONTROL_PROTOCOL_MIN_PEER_REVISION,
                    body,
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                requests.push(request);
            }
            requests
        });

        let mgr = ManagerClient::new(format!("http://{addr}"));
        let spec: NativeJobsNextResponse = serde_json::from_value(serde_json::json!({
            "jobId": JOB_ID,
            "executionId": EXECUTION_ID,
            "jobSecret": "native-secret",
            "projectId": PROJECT_ID,
            "project": PROJECT,
            "workspaceTag": WORKSPACE_TAG,
            "target": "ios.preflight",
            "simulatorHostArch": null,
            "selectedRunnerEpoch": 7,
            "selectedFactsHash": FACTS,
            "nativeTargetCatalogRevision": catalog.revision,
            "wrapperDigest": wrapper_digest,
            "sourceDigest": null
        }))
        .unwrap();
        let executor: Arc<dyn crate::exec::executor::Executor> = Arc::new(SuccessfulNativeExecutor);
        let active_jobs = crate::exec::new_active_jobs();
        let log_broadcast = LogBroadcastRegistry::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            run_native_job(
                &mgr,
                "runner-token",
                7,
                FACTS,
                &snapshot,
                &catalog,
                &executor,
                &workspace_root,
                &workspace_store,
                &root.join("logs"),
                &log_broadcast,
                &active_jobs,
                u64::MAX,
                &spec,
            ),
        )
        .await
        .expect("native Pods cache guard 不应阻塞");
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 1, "命中不支持的 Pods cache 时不应启动 running/执行器，只能上报一次 failed");
        let path = requests[0].lines().next().unwrap_or_default();
        assert!(path.contains("/result"), "守卫应直接上报 failed result，不应先上报 running: {path}");
        let body = body_of(&requests[0]);
        assert_eq!(body["status"], "failed");
        assert!(
            body["error"]
                .as_str()
                .unwrap_or_default()
                .contains("native 执行路径不经过 reserve"),
            "失败原因必须说明 native 不支持 Pods cache 物化: {body}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// 【C-Q1/Q2/Q3：`result` 上报之前 writer 必须已经收尾——观察点必须在**请求内部**】
    ///
    /// **Q1（怎么触发观测）**：由 `result` 上报本身**同步触发**——假 manager 收到 `/result`、
    /// 在写响应**之前**读一次 registry 与磁盘。不用 sleep、不等 task 返回值、不做事后复查。
    ///
    /// **Q3（观察点在哪）**：这个位置**结构上早于 `JobLog::Drop`**——`Drop` 发生在
    /// `run_native_job` 返回时，而这次上报发生在返回之前。放在返回之后读就会把"顺序反了"
    /// 这件事掩盖掉（`Drop` 自己也会 sync + 读 token，两条路可观测等价）——这正是必须把
    /// 观测点放进请求里的理由，不是"顺手换个地方读"。
    ///
    /// **锁的不变量**：`log.finalize()` 必须先于 `report_native_result_until_settled`。
    /// 反了的话 manager 先看到终态、而日志 token 还是旧值；那一刻新到的 log-view 读者会把
    /// "文件比水位新"读成**日志被外部改写**，对用户表现为一次假的 reset。
    ///
    /// **Q2（真回退只点燃对应红点）**：把 `finalize()` 挪到 `report_native_result_until_settled`
    /// 之后 ⇒ 只应打红"请求内看到的 writer 仍活跃 / token 不是终态"这一条，不牵动别的断言。
    #[tokio::test]
    async fn native_result_report_observes_the_writer_already_finalized() {
        const JOB_ID: &str = "job_nativereport0001";
        const EXECUTION_ID: &str = "exe_nativereport0001";
        const PROJECT_ID: &str = "prj_nativereport0001";
        const PROJECT: &str = "ios/native-report-test";
        const WORKSPACE_TAG: &str = "wst_nativereport0001";

        /// 请求内部看到的那一瞬。字段名刻意与"终态应该是什么"对齐，方便直接看红点。
        #[derive(Debug, Clone, Copy)]
        struct ReportTimeView {
            writer_active: bool,
            committed_bytes: u64,
            disk_len: u64,
            identity: u64,
            disk_identity: u64,
            token_matches_disk: bool,
        }

        let root = std::env::temp_dir().join(format!("forge-native-report-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let catalog_dir = root.join("catalog");
        std::fs::create_dir_all(&catalog_dir).unwrap();
        std::fs::write(catalog_dir.join("ios.preflight.sh"), b"#!/bin/sh\n").unwrap();
        let catalog = NativeCatalog::load(&catalog_dir).unwrap();
        let target = crate::exec::native_plan::NativeTarget::Preflight;
        let wrapper_digest = catalog.digest_of(target).unwrap().to_string();
        let mut wrapper_digests = std::collections::BTreeMap::new();
        wrapper_digests.insert(target, wrapper_digest.clone());
        let snapshot = NativeRunnerSnapshot {
            epoch: 7,
            facts_hash: FACTS.to_string(),
            target_catalog_revision: catalog.revision.clone(),
            wrapper_digests,
        };

        let workspace_root = root.join("workspace-root");
        let workspace_store = crate::sync::WorkspaceStore::new(workspace_root.clone());
        let workspace = workspace_store
            .get_or_create(crate::sync::WsKey {
                project_id: PROJECT_ID.to_string(),
                project: PROJECT.to_string(),
                workspace_tag: Some(WORKSPACE_TAG.to_string()),
            })
            .await;
        let pods = workspace.src_dir().join("ios/Pods");
        std::fs::create_dir_all(&pods).unwrap();
        std::fs::write(pods.join("Manifest.lock"), "PODFILE CHECKSUM: native-report\n").unwrap();
        std::fs::write(pods.join("PodFile.data"), b"native pods").unwrap();
        crate::sync::WorkspaceMeta {
            pods_cache_path: Some("ios/Pods".to_string()),
            pods_cache_hit: false,
            ..Default::default()
        }
        .store(&workspace.dir, &crate::ownership::WorkspaceOwner::default())
        .await
        .unwrap();

        let log_dir = root.join("logs");
        let log_path = log_dir.join(format!("{JOB_ID}.log"));
        let log_broadcast = Arc::new(LogBroadcastRegistry::new());
        let observed: Arc<std::sync::Mutex<Vec<ReportTimeView>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = {
            let log_broadcast = Arc::clone(&log_broadcast);
            let observed = Arc::clone(&observed);
            tokio::spawn(async move {
                let mut seen = Vec::new();
                for _ in 0..2 {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let request = read_one_request(&mut socket).await;
                    let path = request.lines().next().unwrap_or_default().to_string();
                    seen.push(path.clone());
                    // 🔴 **观测点在请求内部、写响应之前**（Q1/Q3）。
                    if path.contains("/result") {
                        let view = log_broadcast.view(JOB_ID);
                        let metadata = std::fs::metadata(&log_path).expect("日志文件必须已存在");
                        let watermark = view.watermark.expect("上报之前水位必须已在册");
                        observed.lock().unwrap().push(ReportTimeView {
                            writer_active: view.writer_active,
                            committed_bytes: watermark.committed_bytes,
                            disk_len: metadata.len(),
                            identity: watermark.file_identity,
                            disk_identity: crate::exec::log_reader::file_identity(&metadata),
                            token_matches_disk: watermark.modified_ns
                                == crate::exec::logs::MtimeToken::Known(crate::exec::logs::file_modified_ns(&metadata)),
                        });
                    }
                    let body = r#"{"accepted":true}"#;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{}: {}\r\n{}: {}\r\n{}: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        forge_proto::control_protocol::MANAGER_NATIVE_DIGEST_HEADER,
                        forge_proto::control_protocol::NATIVE_CONTROL_PROTOCOL_DIGEST,
                        forge_proto::control_protocol::MANAGER_NATIVE_REVISION_HEADER,
                        forge_proto::control_protocol::NATIVE_CONTROL_PROTOCOL_REVISION,
                        forge_proto::control_protocol::MANAGER_NATIVE_MIN_PEER_REVISION_HEADER,
                        forge_proto::control_protocol::NATIVE_CONTROL_PROTOCOL_MIN_PEER_REVISION,
                        body,
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                }
                seen
            })
        };

        let mgr = ManagerClient::new(format!("http://{addr}"));
        let spec: NativeJobsNextResponse = serde_json::from_value(serde_json::json!({
            "jobId": JOB_ID,
            "executionId": EXECUTION_ID,
            "jobSecret": "native-secret",
            "projectId": PROJECT_ID,
            "project": PROJECT,
            "workspaceTag": WORKSPACE_TAG,
            "target": "ios.preflight",
            "simulatorHostArch": null,
            "selectedRunnerEpoch": 7,
            "selectedFactsHash": FACTS,
            "nativeTargetCatalogRevision": catalog.revision,
            "wrapperDigest": wrapper_digest,
            "sourceDigest": null
        }))
        .unwrap();
        // 必须用**会写日志**的 executor：空日志会让下面三条断言对任何实现都成立。
        let executor: Arc<dyn crate::exec::executor::Executor> = Arc::new(FailingNativeExecutor);
        let active_jobs = crate::exec::new_active_jobs();
        run_native_job(
            &mgr,
            "runner-token",
            7,
            FACTS,
            &snapshot,
            &catalog,
            &executor,
            &workspace_root,
            &workspace_store,
            &log_dir,
            &log_broadcast,
            &active_jobs,
            u64::MAX,
            &spec,
        )
        .await;
        let seen = server.await.unwrap();

        // 观测**确实发生过**：空观测不得当成"通过"（否则删掉观测点这条测试会静默变绿）。
        let views = observed.lock().unwrap().clone();
        assert_eq!(
            views.len(),
            1,
            "必须恰好在 result 请求内部观测到一次（观测点被删除时这里是 0，不能算通过）: seen={seen:?}"
        );
        let view = views[0];
        // 🔴 **第一版这里断言 `!writer_active`，是错的——实测它是 `true`**（未变异时也红）：
        // `finalize()` 只把终态 token 刷进**在册**的那条水位，把条目从 active 搬到 finished
        // 是 `Drop` 干的。所以"上报时 writer 已不在册"根本不是这条不变量的内容；真正要锁的是
        // **token/长度已经是终态**——它才是读者判断"文件是不是被外部改写"的输入。
        // 这条更正让三处同时变准确：不改的话这条测试在**未变异的代码上**就是红的。
        assert!(
            view.writer_active,
            "如实记录：上报时条目仍在 active（finalize 不搬运，Drop 才搬）——这条不是红点，是现场事实: {view:?}"
        );
        // ★ 主红点（Q2 的真回退打的就是这两条）：上报时水位必须已经是终态。
        assert_ne!(view.disk_len, 0, "正对照：这次执行必须真的往日志写过内容，否则下面两条断言空洞成立: {view:?}");
        assert_eq!(view.committed_bytes, view.disk_len, "上报时水位长度必须已与磁盘一致: {view:?}");
        assert_eq!(view.identity, view.disk_identity, "上报时水位 identity 必须已与磁盘一致: {view:?}");
        assert!(
            view.token_matches_disk,
            "上报时的 token 必须是**稳态** mtime（未 sync 就读到的旧值会让每个读者把这次收尾读成外部改写）: {view:?}"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    /// 【执行卡 §4 门禁】native `running` 上报被判 **stale** ⇒ 放弃执行，且**返回前日志 writer
    /// 已收尾**。
    ///
    /// 为什么必须单独一条：本文件现有三条 native 测试的假 transport **全部**回
    /// `{"accepted":true}`，**没有一条走 stale 分支**（当轮在 `mod tests` 内 grep
    /// `stale` / `accepted` / `running` 零命中）⇒ 这条分支此前零覆盖，而它正是"manager 已
    /// fence 这次执行"的唯一入口。
    ///
    /// 断言四件事：
    /// ① 只发生**一次**上报（running），被判 stale 之后不得再发 result；
    /// ② 原因必须落进这次执行的 job 日志文件（本次改动加的：早前该分支只 `finalize`、
    ///    不写任何原因，用户点开日志看到的是"runner 上没有这次 job 的日志"）；
    /// ③ 函数返回时 writer 已不在册、终态 watermark 的 **file token 与磁盘一致**（不是
    ///    "文件在、水位陈旧"那种半收尾）；
    /// ④ `max_log_bytes = 8` 下 `truncated` 必须一路保留到终态——早退路径不能把"日志被
    ///    截断过"这件事丢掉。
    ///
    /// ⚠️ **判别力边界（实测，不是推测）**：去掉分支里那行 `log.finalize().await` **不会**
    /// 让 ③④ 变红——`Drop` 在同一个函数返回点做同一件事，而 `Drop` 现在也走同一条
    /// 「sync → 读 token」的不变量 ⇒ 两条路可观测等价。能变红的是 ②（删掉 `log.append`）
    /// 与 ④ 的截断值。**不要**把这条测试当成"那行 explicit finalize 有测试守着"
    /// ——它守的是**不变量**（返回时已收尾且 token 正确），不是那行代码的存在。
    #[tokio::test]
    async fn native_running_rejected_as_stale_finalizes_the_writer_and_keeps_the_reason() {
        const JOB_ID: &str = "job_nativestale0001";
        const EXECUTION_ID: &str = "exe_nativestale0001";
        const PROJECT_ID: &str = "prj_nativestale0001";
        const PROJECT: &str = "ios/native-stale";
        const WORKSPACE_TAG: &str = "wst_nativestale0001";

        let root = std::env::temp_dir().join(format!("forge-native-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let catalog_dir = root.join("catalog");
        std::fs::create_dir_all(&catalog_dir).unwrap();
        std::fs::write(catalog_dir.join("ios.preflight.sh"), b"#!/bin/sh\n").unwrap();
        let catalog = NativeCatalog::load(&catalog_dir).unwrap();
        let target = crate::exec::native_plan::NativeTarget::Preflight;
        let wrapper_digest = catalog.digest_of(target).unwrap().to_string();
        let mut wrapper_digests = std::collections::BTreeMap::new();
        wrapper_digests.insert(target, wrapper_digest.clone());
        let snapshot = NativeRunnerSnapshot {
            epoch: 7,
            facts_hash: FACTS.to_string(),
            target_catalog_revision: catalog.revision.clone(),
            wrapper_digests,
        };

        let workspace_root = root.join("workspace-root");
        let workspace_store = crate::sync::WorkspaceStore::new(workspace_root.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // 只接受**一次**连接：running 上报。回 `accepted:false`（stale）之后，若实现又发了
        // result，下面那个"没有第二次连接"的断言会红——而不是让测试挂死。
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for _ in 0..2 {
                let Ok(Ok((mut socket, _))) = tokio::time::timeout(
                    std::time::Duration::from_millis(1000),
                    listener.accept(),
                )
                .await
                else {
                    break;
                };
                let request = read_one_request(&mut socket).await;
                let body = r#"{"accepted":false}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{}: {}\r\n{}: {}\r\n{}: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    forge_proto::control_protocol::MANAGER_NATIVE_DIGEST_HEADER,
                    forge_proto::control_protocol::NATIVE_CONTROL_PROTOCOL_DIGEST,
                    forge_proto::control_protocol::MANAGER_NATIVE_REVISION_HEADER,
                    forge_proto::control_protocol::NATIVE_CONTROL_PROTOCOL_REVISION,
                    forge_proto::control_protocol::MANAGER_NATIVE_MIN_PEER_REVISION_HEADER,
                    forge_proto::control_protocol::NATIVE_CONTROL_PROTOCOL_MIN_PEER_REVISION,
                    body,
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                requests.push(request);
            }
            requests
        });

        let mgr = ManagerClient::new(format!("http://{addr}"));
        let spec: NativeJobsNextResponse = serde_json::from_value(serde_json::json!({
            "jobId": JOB_ID,
            "executionId": EXECUTION_ID,
            "jobSecret": "native-secret",
            "projectId": PROJECT_ID,
            "project": PROJECT,
            "workspaceTag": WORKSPACE_TAG,
            "target": "ios.preflight",
            "simulatorHostArch": null,
            "selectedRunnerEpoch": 7,
            "selectedFactsHash": FACTS,
            "nativeTargetCatalogRevision": catalog.revision,
            "wrapperDigest": wrapper_digest,
            "sourceDigest": null
        }))
        .unwrap();
        let executor: Arc<dyn crate::exec::executor::Executor> = Arc::new(SuccessfulNativeExecutor);
        let active_jobs = crate::exec::new_active_jobs();
        let log_broadcast = LogBroadcastRegistry::new();
        let log_dir = root.join("logs");
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            run_native_job(
                &mgr,
                "runner-token",
                7,
                FACTS,
                &snapshot,
                &catalog,
                &executor,
                &workspace_root,
                &workspace_store,
                &log_dir,
                &log_broadcast,
                &active_jobs,
                // cap=8：第一行（"[forge] " + 人话原因）写进去就必然越界 ⇒ 截断状态必须被保留。
                8,
                &spec,
            ),
        )
        .await
        .expect("native stale 分支不应阻塞");
        let requests = server.await.unwrap();
        assert_eq!(
            requests.len(),
            1,
            "running 被判 stale 之后不得再发 result（manager 已经 fence 这次执行）: {requests:#?}"
        );
        let path = requests[0].lines().next().unwrap_or_default();
        assert!(path.contains("/status"), "唯一那次上报应当是 running（/status）: {path}");

        // ② 原因必须落在 job 日志文件里。
        let log_path = log_dir.join(format!("{JOB_ID}.log"));
        let log_text = std::fs::read_to_string(&log_path)
            .unwrap_or_else(|error| panic!("job 日志应当存在: {error}, path={}", log_path.display()));
        assert!(log_text.contains("stale"), "stale 的原因必须写进 job 日志，否则用户点开只看到空日志: {log_text}");

        // ③ writer 已收尾，且终态 watermark 的 file token 与磁盘一致。
        let view = log_broadcast.view(JOB_ID);
        assert!(!view.writer_active, "run_native_job 返回时日志 writer 必须已经不在册（读者据此收尾）");
        let watermark = view.watermark.expect("终态必须保留 watermark");
        let metadata = std::fs::metadata(&log_path).expect("日志文件元数据");
        assert_eq!(watermark.committed_bytes, metadata.len(), "水位长度必须与磁盘一致");
        assert_eq!(
            watermark.file_identity,
            crate::exec::log_reader::file_identity(&metadata),
            "水位 identity 必须与磁盘一致"
        );
        assert_eq!(
            watermark.modified_ns,
            crate::exec::logs::MtimeToken::Known(crate::exec::logs::file_modified_ns(&metadata)),
            "终态 token 必须是**稳态** mtime——写入之后未 sync 就读到的旧值会让每个读者把这次收尾读成外部改写"
        );

        // ④ 截断状态保留到终态；同时它也是"这次执行确实写过日志"的证据。
        assert!(watermark.truncated, "max_log_bytes=8 下 truncated 必须保留到终态: {watermark:?}");

        // stale 分支的另一半：槽位必须被释放，否则单槽 runner 会被一条已 fence 的 job 占死。
        assert!(active_jobs.lock().await.is_empty(), "stale 之后必须把 job 从 active_jobs 摘掉");

        let _ = std::fs::remove_dir_all(root);
    }

    async fn read_one_request(socket: &mut tokio::net::TcpStream) -> String {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = socket.read(&mut chunk).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                // ⚠️ 头名**大小写不敏感**地取：reqwest/hyper 1.x 发的是小写 `content-length:`。
                // 早先这里按 `Content-Length:` 精确匹配，取不到就把 need 当 0 ⇒ 只读完请求头就
                // 回响应 ⇒ 客户端还在写 body 撞上写失败 ⇒ 走成"没问到答案"的无限退避 ⇒ **测试挂死**
                // （而不是失败）。挂死的测试比失败的测试更糟，所以本条测试同时套了 timeout。
                let need = String::from_utf8_lossy(&buf[..pos])
                    .lines()
                    .find_map(|l| match l.split_once(':') {
                        Some((k, v)) if k.trim().eq_ignore_ascii_case("content-length") => v.trim().parse::<usize>().ok(),
                        _ => None,
                    })
                    .unwrap_or(0);
                while buf.len() < pos + 4 + need {
                    let more = socket.read(&mut chunk).await.unwrap_or(0);
                    if more == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..more]);
                }
                break;
            }
        }
        String::from_utf8_lossy(&buf).to_string()
    }

    fn body_of(raw: &str) -> serde_json::Value {
        let json_start = raw.find("\r\n\r\n").expect("请求必须有头尾分隔");
        serde_json::from_str(&raw[json_start + 4..]).expect("请求体必须是 JSON")
    }
}
