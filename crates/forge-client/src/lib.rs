//! forge-client 库表面——`api`（manager/runner 客户端）、`config`（`~/.forge/` 与
//! `.forge/config.toml`）、`sync`（syncRulesHash、全量 tar 构造、changeset 增量同步）、
//! `gitlocal`（git 基线路径，可选加速层）、`cli`（命令面，阶段 3 从 `pull` 开始）。
//!
//! **拆出 `lib.rs` 的理由**：阶段 1 需要一个能实际跑起来、证明"这条切片真的端到端跑通了"
//! 的演示脚本（`examples/phase1_slice.rs`，team-lead 明确要求"不是看代码写得好不好，是看
//! 有没有真的拿一个玩具工程从头跑到尾拿到产物"）——Cargo 的 `examples/` 只能访问包的
//! **库**目标，访问不到 `[[bin]]` 里的私有 `mod`。之前 `main.rs` 直接 `mod api; mod config;
//! mod sync;` 在阶段 0/1 单机测试阶段没问题，但阶段 1 一旦需要一个独立可运行的验证入口，
//! 这个结构就撑不住了——拆库不是提前做架构，是这一步真实需要它。`main.rs` 现在通过
//! `use forge_client::{api, config, sync};` 复用同一份代码，不是维护两份。

pub mod api;
pub mod build_registry;
pub mod cli;
pub mod clientlog;
pub mod config;
pub mod ide;
pub mod daemon;
pub mod debug_session;
pub mod format;
pub mod fs_atomic;
pub mod gitlocal;
pub mod hooks;
pub mod hostinfo;
pub mod network;
pub mod platform;
pub mod plugins;
pub mod pull;
pub mod report;
pub mod selftest;
pub mod state;
pub mod sync;
pub mod ui;
pub mod watch;
