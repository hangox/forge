//! 产物拉取。两条互不相干的差量路径，共用"差量 + 校验 + 原子替换"这个设计精神：
//! - `apk_delta`：Android **单文件** ZIP 的 Range 差量（#57）。实际发 Range 请求的编排逻辑在
//!   `cli::pull`，不在这里——拆分理由见 `apk_delta` 模块文档头（纯函数、不碰网络，方便独立测试）。
//! - `native_dir`：native v2 **目录**产物（`.app`/`.xcarchive`）的叶子级差量与原子重建。
//!   机制不同：目录没有中央目录可解析，比对与传输的单位都是文件。
//!   🔴 **它目前没有生产接线——两个平台都没有**，不是"Windows 暂不支持、Unix 已支持"。
//!   实测（2026-09-14）：全仓只有它自己引用自己，`RunnerClient::fetch_native_leaf` 的唯一
//!   调用者也在它内部；同目录的 `apk_delta`/`orchestrate`/`result` 都已接进 `cli::pull`，
//!   只有它没有。详见 `native_dir.rs` 文件头那节与 docs/design/34 批次 2.5。
//!   ⚠️ 另外它是 **unix-only**（`#[cfg(unix)]`，见该文件头）：权限位/符号链接语义在 Windows
//!   上没有映射，第一版不承诺目录型 native 产物的 Windows 还原（docs/design/34 §1.2/§3.3）。
//!   这两件事是**独立的两层**：即使将来在 Unix 上接上线，Windows 那半边仍然不成立。

pub mod apk_delta;
#[cfg(unix)]
pub mod native_dir;
pub mod observation;
pub mod orchestrate;
pub mod outbox;
pub mod progress;
pub mod result;
pub mod zstd_delta;
#[cfg(test)]
pub(crate) mod test_support;
