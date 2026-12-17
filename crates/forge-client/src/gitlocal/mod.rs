//! git 基线路径（D 块的可选加速层，docs/client/03「git bundle negotiation」）。**这是决策树
//! 的一条可选分支，不是必须走的路**——非 git 工程、shallow clone、git 二进制不存在时都直接
//! 禁用这一层，退化到全量 tar/纯 manifest 同步，不阻塞主链路。阶段 1/2 的核心切片（changeset
//! 增量、full 全量）完全不依赖这一层能不能用。

pub mod bundle;
pub mod git;
pub mod orchestrate;
pub mod resolve;
pub mod status;

pub use orchestrate::{GitSyncOutcome, sync_via_git};
pub use resolve::{GitDirs, GitStatus, resolve};
pub use status::{GitChangedPaths, changed_existing_path_missing_from_local, changed_paths_since_head, diff_via_git_status};
