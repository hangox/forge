//! 统一钩子（docs/design/28《Runner与Client统一钩子.md》）。
//!
//! - [`context`]：冻结的契约类型（[`context::Context`]/[`context::StepResult`] 等）——
//!   `HookSpec` 本身连同它的解析/校验留在 `config::project`（它是工程配置 schema 的一部分，
//!   跟 `TaskConfig` 的其它字段共用同一套 TOML 解析/`deny_unknown_fields`/预算校验基础设施，
//!   拆出来反而制造一次不必要的跨模块引用）。
//! - [`exec`]：公共执行核——真正 spawn 钩子步骤、捕获输出、超时、拼 `StepResult`。
//! - [`supervision`]：进程树监督的平台边界（unix 进程组 / windows Job Object）——`exec` 只
//!   说"把这棵树管起来/终止/收尾"，机制差异全在那个模块里（docs/design/34 §3.2）。
//! - [`isolation`]：raw/work/result 三层产物隔离（CoW 复制，绝不 hardlink）。
//! - [`journal`]：本地执行记录（pending→running→succeeded/failed/unknown/canceled）+
//!   同一 job 的本地执行锁，[`journal::Journal::next_attempt_id`] 是 attempt_id 的
//!   唯一权威分配点。
//! - [`gc`]：`.forge/local-actions/` 的显式磁盘回收（2026-09-09 追加）——上面几块产出
//!   的隔离目录不会自己消失，这个模块决定"什么时候、按什么判据"删掉旧的。
//!
//! **接线现状（2026-09-09 更新，上一版这里写的"还没接线"已经不对了）**：
//! `client.after` 的 CLI 入口已经接上——`cli/pull.rs` 的 `run_client_after_hook`/
//! `resume_client_after` 把 [`context`]/[`exec`]/[`isolation`]/[`journal`] 串起来真正
//! 触发钩子执行，含 SIGHUP/SIGTERM 转取消（尊重继承的 `SIG_IGN`）、`--resume-hooks`/
//! `--rerun-hooks`、`--hook`/`--append-hook`/`--no-hook` 覆盖、陈旧执行警告。

pub mod context;
pub mod exec;
pub mod gc;
pub mod isolation;
pub mod journal;
pub mod supervision;
