//! 静态系统事实（负载感知调度阶段 A）：逻辑核数等基本硬件事实。
//!
//! 这些值通常不会在进程生命周期内变化，但仍通过 telemetry 计划周期性重发：manager 的样本仓库
//! 是内存态，重启后需要 runner 重新公告，不能把“只发送一次”误当成可靠持久化。

pub const LOGICAL_CORES_DEFINITION_ID: &str = "system.logical_cores";
pub const SYSTEM_FACTS_COLLECTOR_NAME: &str = "system-facts";
pub const SYSTEM_FACTS_COLLECTOR_REVISION: u64 = 1;

/// 与 `exec/container.rs::SlotFacts::from_config` 使用同一读取方式。
///
/// `available_parallelism()` 失败时保守回退 1，避免静态事实采集器因为平台 API 暂时不可用
/// 而整个 telemetry task 退出；这个回退值仍然会通过正常样本路径显式上报。
pub fn logical_cores() -> f64 {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1) as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logical_cores_is_positive() {
        assert!(logical_cores() >= 1.0);
    }

    #[test]
    fn definition_id_is_stable() {
        assert_eq!(LOGICAL_CORES_DEFINITION_ID, "system.logical_cores");
    }
}
