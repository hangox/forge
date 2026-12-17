//! `GET /healthz` —— 无鉴权（docs/runner/02）。字段遵循全局 camelCase 约定，纳入
//! `schema/RunnerHealthz.json` 与 fixture 覆盖，不是游离在协议契约外的手搓端点。
//!
//! `epoch` 与 `activeExecutions` 是刻意为可测性让步（同一份 `active_jobs`，
//! `exec/mod.rs::ActiveJobHandle` 是唯一权威来源）——故障用例需要在不依赖 manager 的情况下
//! 断言"runner 确实重启了""某个 execution 确实还在跑"。

use std::num::NonZeroU64;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::Json;
use axum::extract::State;
use forge_proto::generated::runner_healthz::{
    RunnerHealthz, RunnerHealthzActiveExecutionsItem, RunnerHealthzSlots, RunnerHealthzStatus,
};

use super::AppState;

/// 磁盘紧急水位——数值上跟 `manager/src/lib/constants.ts` 的 `DISK_EMERGENCY_PCT`（10%）相同，
/// **但这不是需要保持同步的协议约束，两边各自改动，不用通知对方**（review 复核过两端各自的
/// 消费点，结论见 manager 那边同名常量的注释）：这里的 `DISK_EMERGENCY_PCT` 只喂给下面
/// `RunnerHealthzStatus::Degraded` 的判定——是 runner 自报给 `/healthz` 调用方（docker
/// healthcheck / 未来的监控面板）的健康状态，manager 现在根本不轮询这个端点。manager 侧的
/// 同名常量只喂给它自己的 `DISK_CRITICAL_NO_TARGET` 诊断日志（`markRunnerUnschedulable`
/// 未实现，`pickRunner` 不查这个阈值）。两条链路吃同一个原始磁盘水位输入，但中间没有任何
/// 协议字段把判定结果传给对方——没有数据流耦合，取相同值只是为了运维盯着两边监控时观感
/// 一致，不是正确性要求，不需要代码生成兜底同步。
const DISK_EMERGENCY_PCT: f64 = 10.0;

pub async fn handler(State(state): State<Arc<AppState>>) -> Json<RunnerHealthz> {
    let (disk_free_pct, disk_total_bytes) = crate::disk::disk_stats(&state.workspace_root).await.unwrap_or_else(|err| {
        tracing::warn!(error = %err, "healthz 读取磁盘水位失败，上报 0（跟心跳循环遇到同类失败时的处理一致）");
        (0.0, 0)
    });
    let manager_reachable = state.manager_reachable.load(Ordering::Relaxed);

    let active_executions: Vec<RunnerHealthzActiveExecutionsItem> = {
        let guard = state.active_jobs.lock().await;
        let mut items = Vec::with_capacity(guard.len());
        for (job_id, handle) in guard.iter() {
            items.push(RunnerHealthzActiveExecutionsItem {
                job_id: job_id
                    .parse()
                    .expect("job_id 来自 manager 下发的 JobSpec，进 active_jobs 时已经合法"),
                execution_id: handle
                    .execution_id
                    .parse()
                    .expect("execution_id 来自 JobSpec，应当已经合法"),
                phase: (&*handle.phase.lock().await).into(),
                started_at: handle.started_at_ms,
            });
        }
        items
    };

    // ok/degraded 的判据是"文档字面意思"（docs/runner/02：磁盘紧急水位 / manager 长期不可达），
    // 不是发挥：manager_reachable 直接来自心跳循环最近一次的真实结果，不是这里现算的。
    let status =
        if !manager_reachable || disk_free_pct < DISK_EMERGENCY_PCT { RunnerHealthzStatus::Degraded } else { RunnerHealthzStatus::Ok };

    Json(RunnerHealthz {
        status,
        runner_id: state.runner_id.parse().expect("runner_id 来自注册响应，已经合法"),
        epoch: state.epoch,
        slots: RunnerHealthzSlots {
            // max(1) 而不是直接信任配置值 > 0：main.rs 的槽位循环本身也是按 `.max(1)` 起的
            // （见 main.rs 里 `for slot in 0..config.resources.max_concurrent.max(1)`），
            // 这里的 slots.total 必须跟"实际起了几个槽位循环"保持同一个数，用同一个 `.max(1)`
            // 兜底，不依赖上游配置校验这一个前提。
            total: NonZeroU64::new(state.max_concurrent.max(1) as u64).expect("max(1) 保证非零"),
            busy: active_executions.len() as u64,
        },
        active_executions,
        disk_free_pct,
        disk_total_bytes,
        manager_reachable,
    })
}
