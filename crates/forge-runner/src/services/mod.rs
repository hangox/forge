//! transport-neutral services（T10）：把 HTTP handler 里的业务语义下沉到这一层，让 HTTP
//! adapter（`api/*.rs`）和将来的 Iroh adapter 复用同一份业务逻辑。
//!
//! 【原则】docs/design/13-04 §7.1：HTTP handler 当前混合了 extract/header auth、workspace
//! lookup/lock、业务校验、文件/git 操作、HTTP response 五类职责。Iroh 只复用中间三项
//! （lookup/lock、业务校验、文件/git 操作），所以把它们抽到 service 层；extract 和 response
//! 映射留在 HTTP adapter。
//!
//! 本模块**不新增 Iroh 依赖**（T10 提交限制），只提供业务语义的单一实现点。

pub mod error;
pub mod git;
pub mod jobs;
pub mod logs;
pub mod sync;

use std::path::PathBuf;
use std::sync::Arc;

use crate::exec::artifact_codec::ArtifactCodec;
use crate::exec::logs::LogBroadcastRegistry;
use crate::gitbase::GitRepoStore;
use crate::mgr::ManagerClient;
use crate::sync::WorkspaceStore;

/// 共享的 service 上下文——所有 service 方法通过它访问 runner 持有的状态。字段全部来自
/// `main.rs` 已经持有的东西（跟 `api::AppState` 的字段是同一批，这里聚合"业务 service 需要"
/// 的那部分，不重新发明配置或状态结构）。
#[derive(Clone)]
pub struct ServiceContext {
    pub runner_id: String,
    pub workspace_store: Arc<WorkspaceStore>,
    pub git_repos: Arc<GitRepoStore>,
    pub mgr: Arc<ManagerClient>,
    pub runner_token: Arc<String>,
    pub log_dir: PathBuf,
    pub log_broadcast: Arc<LogBroadcastRegistry>,
    pub limits: ServiceLimits,
    /// workspace 属主（2026-08-28 生产缺陷修复）：所有落盘点 chown 的目标。
    /// `None/None`（runner.toml 未配 workspace_uid/gid）= no-op，行为与修复前完全一致。
    pub owner: crate::ownership::WorkspaceOwner,
    /// 产物编码协商与差量 Spool 引擎（HTTP 与 Iroh 共用同一实例与信号量）。
    pub artifact_codec: Arc<ArtifactCodec>,
}

/// 同步/构建的尺寸上限（docs/runner/04「尺寸限制的确切语义」）——从 `AppState` 的
/// `max_sync_bytes`/`max_entries`/`max_expanded_bytes` 三个散字段收敛成一个结构，service
/// 方法一次拿全。
#[derive(Clone)]
pub struct ServiceLimits {
    pub max_sync_bytes: u64,
    pub max_entries: u64,
    pub max_expanded_bytes: u64,
}

/// 请求身份——HTTP `ProjectAuth` 产出 projectId，Iroh verified capability 产出相同的
/// `RequestIdentity`。两条 transport 路径在这里汇合，service 方法只认这一个身份形状。
///
/// 【字段改名记录，2026-08-25】这个字段原名 `device_id`，但 Iroh 路径从一开始就填的是
/// `capability.project_id`（值早就是 project 维度，见 `network/dispatch.rs::request_identity`）；
/// HTTP 兜底路径以前填的是真的 device_id——**同一字段承载两种语义**，是 iroh-reviewer3 在
/// fast-follow §⑫.1 里点出的隐患。本次把 HTTP 兜底路径本身也改成校验 project token
/// （`api/auth.rs` 的 `ProjectAuth`），两条路径填的值终于一致，字段改名成 `project_id` 才不再
/// 说谎。
pub struct RequestIdentity {
    pub project_id: String,
    /// 决策 C：工作目录分片 id（capability 携带）。None 时退化为 project 分片（单分片）。
    pub workspace_tag: Option<String>,
    /// T10 首批的 HTTP 同步/git 端点不消费 job_id（它们用 project 身份 + job_secret）；将来
    /// Iroh verified capability 会填 job_id 并消费它，届时去掉这个 allow。
    #[allow(dead_code)]
    pub job_id: Option<String>,
    pub project: String,
}

/// 四个 service 的聚合——`AppState.services` 持有它，HTTP adapter 和将来的 Iroh adapter
/// 都通过 `state.services.sync/git/jobs/logs` 访问业务语义。四个 service 共享同一个
/// `Arc<ServiceContext>`（不是各自 new 一份）。`ctx` 直接暴露给 adapter 读 `limits` 等
/// 尺寸上限（HTTP body 读取要用）。
pub struct Services {
    pub ctx: Arc<ServiceContext>,
    pub sync: sync::SyncService,
    pub git: git::GitService,
    pub jobs: jobs::JobDataService,
    pub logs: logs::LogService,
}

impl Services {
    pub fn new(ctx: Arc<ServiceContext>) -> Self {
        Self {
            sync: sync::SyncService { ctx: ctx.clone() },
            git: git::GitService { ctx: ctx.clone() },
            jobs: jobs::JobDataService { ctx: ctx.clone() },
            logs: logs::LogService { ctx: ctx.clone() },
            ctx,
        }
    }
}
