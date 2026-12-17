//! runner 共享的正向代理 HTTP 解析（T23：从 `relay/proxy.rs` 抽出，共享给 legacy WS relay
//! 和 Iroh proxy bridge）。
//!
//! 只解析到「能知道拨号目标为止」（`host:port` + CONNECT/forward 两种模式），不做完整的
//! HTTP 报文解析——它的唯一工作是"看一眼请求要去哪"，之后的整条连接是透明字节管道。
//! 详细语义见 `http.rs` 文件头。

pub mod http;
