//! 单文件 `SHA-256` 内容寻址存储（CAS）同步引擎（docs/design/47 §五）。
//!
//! 目录结构：
//!   `<workspace_root>/cas/sha256/{h[0..2]}/{sha256}` —— `0o444` 只读不可变普通文件对象池；
//!   `<workspace_root>/cas/tmp/` —— 入库流式校验的唯一临时文件目录。
//!
//! 核心不变量：
//!   1. 入库单次流式计算 `SHA-256` 强校验字节与大小，`chmod 0o444`、显式关句柄后原子 `rename`
//!      （不执行逐文件 `fsync`；CAS 属可重建缓存，极端掉电未落盘坏块由物化读端流式校验与 `unlink` 自愈兜底）；
//!   2. 物化到 `ws/<key>/src/` **严禁使用可写硬链接**（防构建期原地改写源文件写穿污染全局 CAS 池），
//!      强制创建**独立 inode** 并单次流式校验 `SHA-256`；
//!   3. 一旦物化检出磁盘静默位翻转或损坏，当场物理 `unlink` 坏 CAS 单文件、打印 `WARN` 日志，
//!      并将该 `sha256` 加入 `missingBlobs` 退回客户端同轮补传，实现毫秒级单文件损坏自愈；
//!   4. 无锁并发后台 GC：1h 清理孤儿 `tmp/`、14d TTL 冷对象淘汰、`25 GiB` 水位 LRU 淘汰。

pub mod gc;
pub mod store;

pub use gc::spawn_background_gc;
pub use store::{CasApplyError, CasStore, ReconcileOutcome};
