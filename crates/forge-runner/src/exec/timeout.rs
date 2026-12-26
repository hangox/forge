//! 远端构建执行阶段的硬运行超时（max_run）与无输出空闲超时（idle），以及单一终止原因的
//! 原子锁存（docs/design/44-远端构建执行超时与僵死保护设计.md P0+P2）。
//!
//! # 为什么需要独立模块
//!
//! `DockerExecutor`（`container.rs`）、`HostExecutor`（`host.rs`）与 `docker_plan`
//! （`docker_plan.rs`）三条执行路径共用同一套超时参数、终止原因锁存和错误文案；
//! 抽到一处能确保三条路径在「超时 vs 人工取消」竞态、日志格式、结果归属上行为严格一致。

use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

/// 默认硬运行上限：2 小时（7200s），留足 `acme-app` 冷构建实测基线（3697s）近 2 倍安全余量。
pub const DEFAULT_MAX_RUN_SECS: u64 = 7200;

/// 默认无输出空闲上限：30 分钟（1800s），快速摘除单测僵死或死锁但避免误杀正常静默阶段。
pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 1800;

/// 默认自动 `docker pull` 镜像总超时上限：20 分钟（1200s）。
/// 2026-12-25 实测约 23 GB 的 iOS-on-Linux 镜像在 runner-pool-2 冷拉耗时 639s，超过旧 600s 上限；
/// 默认放宽至 20 分钟，并支持通过 `runner.toml [limits].image_pull_timeout_secs` 按需调整。
pub const DEFAULT_IMAGE_PULL_TIMEOUT_SECS: u64 = 1200;

/// 远端命令执行与镜像准备阶段的超时配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutionTimeouts {
    pub max_run: Duration,
    pub idle: Duration,
    pub image_pull: Duration,
}

impl Default for ExecutionTimeouts {
    fn default() -> Self {
        Self {
            max_run: Duration::from_secs(DEFAULT_MAX_RUN_SECS),
            idle: Duration::from_secs(DEFAULT_IDLE_TIMEOUT_SECS),
            image_pull: Duration::from_secs(DEFAULT_IMAGE_PULL_TIMEOUT_SECS),
        }
    }
}

/// 单次执行最终被外部强制终止的原因。
///
/// 仅用于区分「正常退出」之外的终止路径，防止超时清理过程复用 `cancel`/stop 原语时
/// 把超时误上报为 `canceled`，或人工取消后又被迟到的超时分支覆写。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum TerminationReason {
    None = 0,
    ManualCancel = 1,
    ExecutionTimeout = 2,
    IdleTimeout = 3,
}

impl TerminationReason {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::ManualCancel,
            2 => Self::ExecutionTimeout,
            3 => Self::IdleTimeout,
            _ => Self::None,
        }
    }

    pub fn is_timeout(self) -> bool {
        matches!(self, Self::ExecutionTimeout | Self::IdleTimeout)
    }
}

/// 先到者定性、后到者不可覆盖的终止原因锁存器。
#[derive(Debug, Default)]
pub struct TerminationLatch(AtomicU8);

impl TerminationLatch {
    pub fn new() -> Self {
        Self::default()
    }

    /// 仅当当前为 `TerminationReason::None` 时原子写入 `reason`。
    /// 返回 `true` 表示本次写入胜出（调用方负责输出首次终止原因）；`false` 表示已有先前原因。
    pub fn try_set(&self, reason: TerminationReason) -> bool {
        if reason == TerminationReason::None {
            return false;
        }
        self.0
            .compare_exchange(
                TerminationReason::None as u8,
                reason as u8,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }

    pub fn get(&self) -> TerminationReason {
        TerminationReason::from_u8(self.0.load(Ordering::SeqCst))
    }
}

/// 生成统一的人类可读超时终止原因文本（同步写入 JobLog 与上报给 manager 的 error 字段）。
pub fn format_timeout_reason(reason: TerminationReason, timeouts: ExecutionTimeouts) -> String {
    match reason {
        TerminationReason::ExecutionTimeout => {
            format!(
                "构建执行超时：总运行时长超过上限 {}s，已强制终止",
                timeouts.max_run.as_secs()
            )
        }
        TerminationReason::IdleTimeout => {
            format!(
                "构建空闲超时：连续 {}s 无任何输出（疑似进程僵死），已强制终止",
                timeouts.idle.as_secs()
            )
        }
        TerminationReason::ManualCancel => "构建被取消".to_string(),
        TerminationReason::None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_timeouts_match_approved_baseline() {
        let t = ExecutionTimeouts::default();
        assert_eq!(t.max_run, Duration::from_secs(7200));
        assert_eq!(t.idle, Duration::from_secs(1800));
        assert_eq!(t.image_pull, Duration::from_secs(1200));
    }

    #[test]
    fn termination_latch_keeps_first_winner_between_timeout_and_manual_cancel() {
        let latch = TerminationLatch::new();
        assert_eq!(latch.get(), TerminationReason::None);

        // 先超时，后人工取消：保留超时
        assert!(latch.try_set(TerminationReason::ExecutionTimeout));
        assert!(!latch.try_set(TerminationReason::ManualCancel));
        assert!(!latch.try_set(TerminationReason::IdleTimeout));
        assert_eq!(latch.get(), TerminationReason::ExecutionTimeout);

        // 先人工取消，后超时：保留人工取消
        let latch2 = TerminationLatch::new();
        assert!(latch2.try_set(TerminationReason::ManualCancel));
        assert!(!latch2.try_set(TerminationReason::IdleTimeout));
        assert_eq!(latch2.get(), TerminationReason::ManualCancel);
    }
}
