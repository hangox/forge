//! `forge report`（客户端诊断报告：完整日志 + 结构化上下文，见 `meta.rs`/`bundle.rs` 的
//! 文件头）。`cli/report.rs` 是命令面，这里是数据面：`meta` 管累积/持久化结构化上下文，
//! `bundle` 管打包成上传用的 gzip 包，`upload` 管**打包 + 发送的编排**（CLI 与本机观察台
//! 的「上报诊断报告」卡片共用同一份——见那个文件的头注）。

pub mod bundle;
pub mod meta;
pub mod upload;
