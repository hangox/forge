//! 配置层（docs/client/01）：全局（`~/.forge/config.toml`，机器级偏好，不进 git）与工程
//! （`.forge/config.toml`，接入信息 + 工程构建属性，可提交）——两套完全独立的 schema，
//! 分两个文件，不是同一个模块内部的两个可选字段。曾经的 `credentials.toml`（register
//! 登记回执）已随决策 X 删除（docs/design/16 §4.3.1）。

pub mod global;
pub mod project;

pub use global::{
    DaemonConfig, FORGE_HOME_ENV, GlobalConfig, NetworkConfig, NetworkMode, ProxyConfig,
    SyncDefaults, endpoint_secret_path, forge_home,
};
pub use project::{
    CacheMount, FORGE_GITIGNORE_CONTENT, ImageSource, ProjectConfig, ProjectSyncConfig, RunConfig,
    SyncEngineMode, append_mandatory_sync_excludes, ensure_forge_gitignore, is_forge_access_path,
    resolve_manager_url, resolve_run_image,
};
