//! native v2 runner 运行时：facts 采集、wrapper catalog、心跳与领活循环。
//!
//! 这是 runner 侧 native v2 的"最小可支撑真实验收"形态——不是把 P1 broker/双身份设计砍掉，
//! 而是把 fail-closed 占位换成真正可执行的边界：
//! - facts 由真机命令采集，factsHash 与 manager 逐字节一致（facts.rs 有 golden 对拍）；
//! - argv 只从本机 root-owned catalog 派生，绝不由 wire 传入（catalog.rs）；
//! - 领活前 adapt_native_job 校验 epoch/factsHash/catalog/wrapper digest 漂移（exec/native_plan.rs）；
//! - payload 由 start-gated supervisor 启动、pgid 取消（exec/macos_native.rs）。
//!
//! 尚未接入、明确留在 P1 的组件：root broker、forge-build 独立 UID、durable nonce ledger、
//! 独立 signer。它们与"能不能跑一次真实 xcodebuild"无关，但与"能不能在上多租户生产跑"有关。

pub mod catalog;
pub mod facts;

/// 每 10s 一次的 native 心跳 + 单槽领活循环。返回永不结束（正常路径），错误仅退避。
pub mod loop_;
