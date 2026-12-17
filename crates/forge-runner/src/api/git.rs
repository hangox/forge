//! git 组的入站端点（HTTP adapter）：`GET git/refs` + `POST git-bundle` + `POST git-base`。
//!
//! 【T10 改造后】业务语义（bare 仓库 refs 列表、bundle apply、worktree 对齐 + manifest 重建）
//! 已下沉到 `crate::services::git::GitService`，这里只保留 HTTP 适配：extract、body 读取
//! （`to_bytes` + max_sync_bytes 上限）、`Json(...)` 响应包装。错误响应复用 `ServiceError`
//! （同一个 `{error,code,...extra}` 信封）。

use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use forge_proto::generated::git_base_request::GitBaseRequest;
use forge_proto::generated::git_base_response::GitBaseResponse;
use forge_proto::generated::git_bundle_apply_response::GitBundleApplyResponse;
use forge_proto::generated::git_refs_response::GitRefsResponse;

use super::sync::require_rules_hash;
use super::{AppState, AuthedProject};
use crate::services::error::ServiceError;
use crate::services::RequestIdentity;

pub async fn git_refs(
    State(state): State<Arc<AppState>>,
    AuthedProject(_project_id): AuthedProject,
    Path(project): Path<String>,
) -> Result<Json<GitRefsResponse>, ServiceError> {
    state.services.git.git_refs(&project).await.map(Json)
}

/// `POST /v1/sync/:project/git-bundle`——只碰 `GitRepoStore`，不拿 `Workspace.sync_lock`。
pub async fn git_bundle(
    State(state): State<Arc<AppState>>,
    AuthedProject(project_id): AuthedProject,
    Path(project): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<GitBundleApplyResponse>, ServiceError> {
    let identity = RequestIdentity { project_id, project, job_id: None, workspace_tag: None };
    let rules_hash = require_rules_hash(&headers);

    // body 读取 + max_sync_bytes 上限是 HTTP 适配职责（跟 `full` 同一个模式）。
    let raw_bytes = axum::body::to_bytes(body, state.services.ctx.limits.max_sync_bytes as usize).await.map_err(|_| {
        ServiceError::new(StatusCode::PAYLOAD_TOO_LARGE, "TOO_LARGE", format!("超过单次同步请求上限（{} 字节），不可重试", state.services.ctx.limits.max_sync_bytes))
    })?;

    state.services.git.git_bundle(&identity, &rules_hash, raw_bytes.len() as u64, &raw_bytes[..]).await.map(Json)
}

/// `POST /v1/sync/:project/git-base`——同时持有 `Workspace.sync_lock`（先）和 `GitRepo.lock`（后）。
pub async fn git_base(
    State(state): State<Arc<AppState>>,
    AuthedProject(project_id): AuthedProject,
    Path(project): Path<String>,
    headers: HeaderMap,
    Json(body): Json<GitBaseRequest>,
) -> Result<Json<GitBaseResponse>, ServiceError> {
    let identity = RequestIdentity { project_id, project, job_id: None, workspace_tag: None };
    let rules_hash = require_rules_hash(&headers);
    state.services.git.git_base(&identity, &rules_hash, body).await.map(Json)
}
