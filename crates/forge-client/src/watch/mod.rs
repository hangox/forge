//! 文件监听核心引擎（阶段4 第二片，docs/client/02「文件监听」，安全底线见
//! [design/03「可靠性兜底：本方案唯一的真风险」](../../../docs/design/03-Client与文件同步.md#可靠性兜底本方案唯一的真风险)）。
//!
//! **一句话立场，贯穿这整个模块**：文件监听是优化，不是真相来源。任何单点失效，最坏结果
//! 只能是"多传了一些文件"，绝不能是"少传了文件"——这条原则解释了本模块里几乎每一个
//! 看起来"过度保守"的判断（比如 `dirty_full_rescan` 对**任何** notify 错误都触发，不只是
//! 文档字面提到的 `MaxFilesWatch`）。
//!
//! **这次交付的范围**（team-lead 按风险切分的阶段4第二片，macOS 为主）：
//! - `register`：注册 watch，`sync.exclude` 命中的目录**从源头不订阅**（不是订阅了再过滤）。
//! - `debounce`：事件归并 + 200ms 静默期，纯逻辑、平台无关，这次投入测试最多的部分。
//! - `engine`：串起 notify → 归并 → stat → 更新 `sync::manifest::LocalManifest`，以及
//!   `dirty_full_rescan` 标志。
//!
//! **明确不在这片范围内**：接入 daemon 的 `ensure-watch`/`sync-now` IPC handler（引擎本身
//! 先独立可用/可测，接线是下一片）、git HEAD watch（独立关注点）、系统睡眠唤醒检测、
//! `local_manifest` 落盘持久化（只有真正接入 daemon 重启场景才有意义）。
//!
//! **验证边界，如实分层，不因为"逻辑简单"就默认它对**：这台开发机是 macOS——`register`/
//! `debounce`/`engine` 的核心逻辑、macOS FSEvents 文件级事件粒度，全部在这台机器上用真实
//! 文件系统操作验证过。Linux `inotify max_user_watches` 检查（docs/client/02「Linux」）
//! 代码写了（`register::check_inotify_watch_limit`），逻辑是"读一个 `/proc` 文件、解析成
//! 数字、跟 watch 数比大小"，**没有 Linux 环境跑过**——不能因为逻辑简单就默认它一定对，
//! 这条在报告里会单独标注"照 docs 实现，未验证"。

pub mod debounce;
pub mod engine;
pub mod register;
