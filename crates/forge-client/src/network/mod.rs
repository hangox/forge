//! D 档（Iroh 内置网络）client 侧网络层（13-03）。
//!
//! T15 落地 `identity`（Endpoint 私钥的生成/存储/加载）；`manager_binding`（机器登记的
//! challenge → sign → bind 流程）已随决策 X 整体删除（docs/design/16 §4.3.1——机器登记层
//! 下线，runner 侧 challenge/bind 路由不受影响，那是 runner↔Endpoint 的 1:1 绑定）。
//! Endpoint 构建（`endpoint.rs`）、capability、session、transport 是 T16~T18。

pub mod capability;
/// 本机 → manager/relay 连通性自诊断（macOS 本地网络隐私策略 LNP 排查）——`forge debug
/// network` / `forge report` / `connect_iroh` 失败归因共用同一份封装，判据本体在
/// `forge_proto::network_diag`（runner 启动期用的是同一份）。
pub mod diagnostics;
pub mod endpoint;
pub mod identity;
pub mod proxy;
pub mod select;
pub mod session;
pub mod transport;
