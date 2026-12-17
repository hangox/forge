//! `SyncService`：同步组的 transport-neutral 业务语义（T10 从 `api/sync.rs` 下沉）。
//!
//! 【边界】HTTP 适配留在 `api/sync.rs`：extract（`State`/`Path`/`AuthedProject`/`HeaderMap`/
//! `Multipart`）、`X-Forge-Rules-Hash` 头的读取、multipart part 的读取与 `ChangesetMeta` 的
//! JSON 解析、以及 `Json(...)` 响应包装。业务语义（workspace lookup/lock、规则校验、预留
//! 校验、文件/git 操作、版本冻结）全部在这里，HTTP 和将来的 Iroh adapter 复用同一份。
//!
//! 【为什么 helper 是自由函数而不是都塞进 `impl SyncService`】`resolve_workspace`/
//! `check_rules_hash`/`check_not_locked_or_reserved` 被 `services/git.rs` 复用（git-base 要
//! 同时摸 workspace 和 bare 仓库），跟 `api/sync.rs` 里 `git.rs` 复用同一个自由函数是同一个
//! 理由——共享逻辑不要复制两份。

use std::io::{Read, Take};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use forge_proto::cas_sync::{CasChangesetOp, ChangesetMetaWire, ChangesetResponseWire};
use forge_proto::framing::{FrameError, copy_exact_with_limit};
#[cfg(test)]
use forge_proto::generated::changeset_meta::ChangesetMeta;
use forge_proto::generated::changeset_response::ChangesetResponse;
use forge_proto::generated::manifest_response::{ManifestResponse, ManifestResponseEntriesItem};
use forge_proto::generated::manifest_version_response::ManifestVersionResponse;
use forge_proto::generated::reserve_request::ReserveRequest;
use forge_proto::generated::reserve_response::ReserveResponse;
use forge_proto::generated::verify_reservation_request::{VerifyReservationRequest, VerifyReservationRequestRunnerId};
use forge_proto::generated::workspace_init_request::WorkspaceInitRequest;
use forge_proto::generated::workspace_init_response::WorkspaceInitResponse;
use forge_proto::plugin_runtime::{MAX_PLUGIN_RUNTIME_WIRE_BYTES, PluginRuntimeWire};
use forge_proto::pods_cache::{PodsCacheRequest, PodsCacheResponse, WorkspaceInitResponseWire};
use rand::RngExt;
use rand::distr::Alphanumeric;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite};

use super::error::{
    ServiceError, already_reserved, bad_project, log_sync_transfer, manager_unreachable, no_workspace, workspace_locked, workspace_reserved,
};
use super::{RequestIdentity, ServiceContext};
use crate::mgr::VerifyReservationOutcome;
use crate::sync::{Manifest, Reservation, SyncMode, SyncSummary, Workspace, WorkspaceMeta, WsKey, changeset, full, validate_project_name};

/// Iroh sync.full / sync.changeset 的接收体各占一个固定槽位。它们与 full 解包使用的
/// `.incoming/`、changeset 落盘使用的 `.staging/` 是不同用途，绝不能复用名字——否则接收
/// 完整 tar 的文件会被 apply 开头的 scratch 清理静默删掉。
const FULL_BODY_INCOMING: &str = ".full-body.incoming";
const CHANGESET_BODY_INCOMING: &str = ".changeset-body.incoming";

/// R0 可观测性（2026-09-08）：跟 `forge-client` 侧同名常量同一个理由，两个 crate 不共享
/// `forge-proto`（该 crate 不依赖 tracing，不为诊断目的给它加这个依赖），各自维护一份轻量
/// 私有 helper，不是遗漏同步。
const PROGRESS_LOG_INTERVAL: Duration = Duration::from_secs(10);

/// 见 `forge-client/src/network/session.rs` 的同名函数——两份实现故意保持逻辑一致，任何一份
/// 改了行为语义，另一份要跟着看一遍。
async fn tick_while_pending<T>(fut: impl std::future::Future<Output = T>, interval: Duration, mut on_tick: impl FnMut(Duration)) -> T {
    tokio::pin!(fut);
    let started = Instant::now();
    loop {
        tokio::select! {
            biased;
            output = &mut fut => return output,
            _ = tokio::time::sleep(interval) => on_tick(started.elapsed()),
        }
    }
}

/// 同步路径中唯一把底层磁盘满转换为可行动协议错误的入口。只识别 `ENOSPC` 对应的
/// `ErrorKind::StorageFull`；权限、只读文件系统和其余 IO 保持现有 INTERNAL，不顺手扩大
/// 任何错误分类或 retry 语义。
fn path_escape_message(path: &str) -> String {
    format!(
        "{path} 的路径或符号链接目标逃出 workspace 范围；请检查该路径及其符号链接目标并确保它指向 workspace 内"
    )
}

fn path_escape_error(path: &str) -> ServiceError {
    ServiceError::new(
        axum::http::StatusCode::UNPROCESSABLE_ENTITY,
        "PATH_ESCAPE",
        path_escape_message(path),
    )
}

fn sync_rules_hash_mismatch_error() -> ServiceError {
    ServiceError::new(
        axum::http::StatusCode::BAD_REQUEST,
        "SYNC_RULES_HASH_MISMATCH",
        "请求体的 syncRulesHash 与服务端按 syncRules 重算的结果不一致",
    )
}

fn too_many_entries_error(message: impl Into<String>) -> ServiceError {
    ServiceError::new(
        axum::http::StatusCode::UNPROCESSABLE_ENTITY,
        "TOO_MANY_ENTRIES",
        message,
    )
}

fn sync_io_error(err: anyhow::Error) -> ServiceError {
    let disk_full = err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_err| io_err.kind() == std::io::ErrorKind::StorageFull)
    });
    if disk_full {
        tracing::warn!(error = %err, "同步写入磁盘已满");
        ServiceError::new(
            axum::http::StatusCode::INSUFFICIENT_STORAGE,
            "DISK_FULL",
            "同步写入 runner 磁盘时空间不足，请清理磁盘后重试",
        )
    } else {
        ServiceError::io(err)
    }
}

fn body_frame_error(err: FrameError) -> ServiceError {
    match err {
        FrameError::BodyTooLarge { length, limit } => ServiceError::new(
            axum::http::StatusCode::PAYLOAD_TOO_LARGE,
            "TOO_LARGE",
            format!("body {length} 字节超过同步上限 {limit} 字节"),
        ),
        FrameError::BodyTruncated { expected } => ServiceError::new(
            axum::http::StatusCode::BAD_REQUEST,
            "INVALID_BODY",
            format!("同步 body 提前结束，期望 {expected} 字节"),
        ),
        FrameError::Io(err) => sync_io_error(err.into()),
        other => ServiceError::new(axum::http::StatusCode::BAD_REQUEST, "INVALID_BODY", format!("读取同步 body 失败: {other}")),
    }
}

/// fixed body 槽位在每次有效请求开始时清场。上一次进程被 kill 留下半截文件时，下一次
/// 同类请求会自愈；删不掉则不要假装可以继续写，否则最终只会得到误导性的 IO 错误。
async fn clear_body_incoming(path: &Path) -> Result<(), ServiceError> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(sync_io_error(err.into())),
    }
}

/// 收尾清理不改变同步结果，但残留路径必须可见；否则“warn 了”与“没人知道该清什么”完全同形。
async fn cleanup_body_incoming(path: &Path, outcome: &'static str) {
    match tokio::fs::remove_file(path).await {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => tracing::warn!(path = %path.display(), %outcome, error = %err, "同步 body 临时文件清理失败"),
    }
}

/// Iroh body 的精确复制与协议错误映射。`receive_body_to_incoming` 是生产调用者，测试也通过
/// 这个 helper 注入 `StorageFullWriter`；因此 ENOSPC 的等价故障会经过真实的 copy+映射接线，
/// 而不是只单测一个孤立的字符串/状态码转换函数。
///
/// ⚠️ 适用范围：该注入只证明**写入阶段**的 `StorageFull` 能映射出来；它不等于真实磁盘写满
/// 的全覆盖——创建 fixed slot、`fsync` 或未来新增的文件系统调用点也可能独立得到 ENOSPC，
/// 当前没有安全地在共享机器填满磁盘去逐点实测。
async fn copy_body_to_writer<R, W>(recv: &mut R, writer: &mut W, length: u64, max: u64) -> Result<(), ServiceError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    copy_exact_with_limit(recv, writer, length, max)
        .await
        .map_err(body_frame_error)?;
    Ok(())
}

/// 唯一的 Iroh body 接收实现：固定槽位生命周期（清场→精确复制→fsync）只在这里维护，
/// full/changeset 不能各自复制一套。
async fn receive_body_to_incoming<R: AsyncRead + Unpin>(
    recv: &mut R,
    path: &Path,
    length: u64,
    max: u64,
) -> Result<(), ServiceError> {
    let started = Instant::now();
    clear_body_incoming(path).await?;
    let mut file = match tokio::fs::File::create(path).await {
        Ok(file) => file,
        Err(err) => return Err(sync_io_error(err.into())),
    };
    // R0：这一段 tracing 事件靠 `dispatch_client_stream` 挂的 span 自动带上 request_id/operation，
    // 不需要这个函数自己知道调用方是谁——两次流经这里（changeset/full）都受益，不用改函数签名。
    let copy_result = tick_while_pending(copy_body_to_writer(recv, &mut file, length, max), PROGRESS_LOG_INTERVAL, |elapsed| {
        tracing::info!(elapsed_ms = elapsed.as_millis() as u64, declared_length = length, "sync body 仍在接收中（runner 侧）");
    })
    .await;
    if let Err(err) = copy_result {
        drop(file);
        cleanup_body_incoming(path, "接收失败").await;
        tracing::warn!(
            elapsed_ms = started.elapsed().as_millis() as u64, declared_length = length, error = ?err,
            "sync body 接收失败（runner 侧）"
        );
        return Err(err);
    }
    tracing::info!(elapsed_ms = started.elapsed().as_millis() as u64, declared_length = length, "sync body 已收到并落盘（runner 侧，fsync 前）");
    if let Err(err) = file.sync_all().await {
        drop(file);
        cleanup_body_incoming(path, "fsync 失败").await;
        tracing::warn!(elapsed_ms = started.elapsed().as_millis() as u64, error = %err, "sync body fsync 失败（runner 侧）");
        return Err(sync_io_error(err.into()));
    }
    tracing::info!(elapsed_ms = started.elapsed().as_millis() as u64, declared_length = length, "sync body fsync 完成（runner 侧）");
    Ok(())
}

/// 从 changeset wire body 的 `[u32 meta length][meta JSON][tar]` 前缀取出 meta；返回时 file
/// 游标精确停在 tar 开头，后续 `changeset::apply_blocking` 或 CAS `UploadBlobs` 直接消费，不产生 `tar.to_vec()`。
fn parse_changeset_body(path: &Path, body_length: u64) -> Result<(ChangesetMetaWire, std::fs::File), ServiceError> {
    let mut file = std::fs::File::open(path).map_err(|err| sync_io_error(err.into()))?;
    let mut length_prefix = [0u8; 4];
    file.read_exact(&mut length_prefix)
        .map_err(|err| ServiceError::new(axum::http::StatusCode::BAD_REQUEST, "INVALID_BODY", format!("changeset body 缺 meta 长度前缀: {err}")))?;
    let meta_length = u32::from_be_bytes(length_prefix) as u64;
    if meta_length > body_length.saturating_sub(4) {
        return Err(ServiceError::new(
            axum::http::StatusCode::BAD_REQUEST,
            "INVALID_BODY",
            format!("changeset meta 声明 {meta_length} 字节，超过 body 剩余 {} 字节", body_length.saturating_sub(4)),
        ));
    }
    let mut meta_reader: Take<&mut std::fs::File> = file.by_ref().take(meta_length);
    let meta: ChangesetMetaWire = serde_json::from_reader(&mut meta_reader)
        .map_err(|err| ServiceError::new(axum::http::StatusCode::BAD_REQUEST, "INVALID_BODY", format!("changeset meta 不符合协议: {err}")))?;
    // serde_json 在成功解析后可能还留下合法空白；必须把声明的 meta 段消费完，才让 file
    // 游标确实对齐 tar 起点，而不是把剩余 meta 字节交给 tar parser。
    std::io::copy(&mut meta_reader, &mut std::io::sink()).map_err(|err| sync_io_error(err.into()))?;
    Ok((meta, file))
}

/// 跨端算法，规格在 docs/client/03「syncRulesHash 的精确算法」——**权威参考实现**，改前先改
/// 文档。`exclude` 先排序（Rust 默认 `Ord`，UTF-8 字节序），再紧凑 JSON，sha256。
fn compute_rules_hash(exclude: &[String]) -> String {
    let mut sorted = exclude.to_vec();
    sorted.sort();
    let canonical = serde_json::json!({ "exclude": sorted });
    let bytes = serde_json::to_vec(&canonical).expect("序列化 exclude 规则失败");
    let digest = Sha256::digest(&bytes);
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256:{hex}")
}

/// 判断"当前是否存在一个仍然有效的预留"——**只看 `Some`/`None` 不够**，必须同时看
/// `expires_at_ms`（docs/design/03:354「reservation 携带 expiresAt，超时自动失效」）。共享函数：
/// `check_not_locked_or_reserved` 和 `reserve` 自己的判断是两处独立 `is_some()` 检查，只改一处
/// 会出现更隐蔽的状态。
fn has_active_reservation(meta: &WorkspaceMeta) -> bool {
    match &meta.reservation {
        Some(r) => !r.is_expired(crate::exec::now_millis() as i64),
        None => false,
    }
}

/// `docs/runner/02`「同时满足时优先报 WORKSPACE_LOCKED——它是更强的状态」。
pub(crate) async fn check_not_locked_or_reserved(ws: &Workspace, meta: &WorkspaceMeta) -> Result<(), ServiceError> {
    if ws.build_locked.load(Ordering::Relaxed) {
        return Err(workspace_locked());
    }
    if has_active_reservation(meta) {
        return Err(workspace_reserved());
    }
    Ok(())
}

/// docs/runner/02「reservation 自带 expiresAt（默认 30 分钟）作为兜底」。
const RESERVATION_TTL_MS: i64 = 30 * 60 * 1000;

/// runner 铸造 `reservationId`（不是 client 传的）——只要求 `minLength: 1`，跟 manager 侧
/// `newReservationId`（`rsv_` + 12 位）风格对齐。
fn new_reservation_id() -> String {
    let suffix: String = rand::rng().sample_iter(&Alphanumeric).take(12).map(char::from).collect();
    format!("rsv_{suffix}")
}

pub(crate) async fn resolve_workspace(ctx: &ServiceContext, identity: &RequestIdentity) -> Result<Arc<Workspace>, ServiceError> {
    validate_project_name(&identity.project).map_err(|reason| bad_project(&identity.project, reason))?;
    Ok(ctx.workspace_store.get_or_create(WsKey {
        project_id: identity.project_id.clone(),
        project: identity.project.clone(),
        workspace_tag: identity.workspace_tag.clone(),
    }).await)
}

/// 校验 `X-Forge-Rules-Hash`（adapter 已经从 header 读出字符串传进来）：workspace 不存在或
/// 规则未初始化 → `404 NO_WORKSPACE`；头缺失（空串）或跟持久化的不符 → `409 RULES_MISMATCH`。
pub(crate) async fn check_rules_hash(ws: &Workspace, rules_hash: &str) -> Result<WorkspaceMeta, ServiceError> {
    let meta = ws.load_meta().await.map_err(ServiceError::io)?;
    let Some(current) = &meta.sync_rules_hash else {
        return Err(no_workspace());
    };
    if rules_hash != current {
        return Err(ServiceError::new(axum::http::StatusCode::CONFLICT, "RULES_MISMATCH", "同步规则 hash 与 workspace 上持久化的不一致，请先调用 workspace-init")
            .with("syncRulesHash", current.clone()));
    }
    Ok(meta)
}

pub struct SyncService {
    pub ctx: Arc<ServiceContext>,
}

impl SyncService {
    /// Iroh 数据面 `SyncWorkspaceInit` 大负载溢出通道读取（当 `PluginRuntimeWire` > 48 KiB 时由 stream body 承载）。
    pub async fn read_plugin_runtime_stream<R: AsyncRead + Unpin>(
        &self,
        recv: &mut R,
        body_length: u64,
    ) -> Result<PluginRuntimeWire, ServiceError> {
        let mut buf = Vec::with_capacity(body_length.min(MAX_PLUGIN_RUNTIME_WIRE_BYTES) as usize);
        copy_body_to_writer(recv, &mut buf, body_length, MAX_PLUGIN_RUNTIME_WIRE_BYTES).await?;
        serde_json::from_slice(&buf).map_err(|e| {
            ServiceError::new(
                axum::http::StatusCode::BAD_REQUEST,
                "INVALID_BODY",
                format!("解析 SyncWorkspaceInit pluginRuntime 流失败: {e}"),
            )
        })
    }

    #[cfg(test)]
    pub async fn workspace_init(&self, id: &RequestIdentity, body: WorkspaceInitRequest) -> Result<WorkspaceInitResponse, ServiceError> {
        self.workspace_init_full(id, body, None, None).await.map(|wire| wire.base)
    }

    pub async fn workspace_init_full(
        &self,
        id: &RequestIdentity,
        body: WorkspaceInitRequest,
        pods_cache: Option<PodsCacheRequest>,
        plugin_runtime: Option<PluginRuntimeWire>,
    ) -> Result<WorkspaceInitResponseWire, ServiceError> {
        let ws = resolve_workspace(&self.ctx, id).await?;
        let _guard = ws.sync_lock.lock().await;

        let base_exclude = body.sync_rules.exclude.clone();
        let computed = compute_rules_hash(&base_exclude);
        if computed != *body.sync_rules_hash {
            return Err(sync_rules_hash_mismatch_error().with("syncRulesHash", computed));
        }

        let mut meta = ws.load_meta().await.map_err(ServiceError::io)?;
        check_not_locked_or_reserved(&ws, &meta).await?;

        // 🔴 必经落点（docs/design/47 §4.5）：必须在 sync_rules_hash 早退分支之前无条件对账 `.runtime/`！
        // 若旧客户端重连或用户从 .forge/config.toml 删除/禁用了 [plugins.*]，sync_rules_hash 不变，
        // 必须在此当场删除 ws/<key>/.runtime/ 防止残留过期的假命令软链或旧快照。
        let plugin_shims_supported = reconcile_workspace_plugin_runtime(
            self.ctx.workspace_store.workspace_root(),
            &ws.dir,
            &self.ctx.owner,
            plugin_runtime,
        )
        .await?;

        let cache = crate::sync::pods_cache::PodsCacheStore::new(self.ctx.workspace_store.workspace_root())
            .with_owner(self.ctx.owner);
        let mut exclude = base_exclude;
        let mut pods_cache_hit = false;
        if let Some(request) = pods_cache.as_ref() {
            if request.is_well_formed() {
                let request_for_probe = request.clone();
                pods_cache_hit = tokio::task::spawn_blocking(move || cache.is_valid(&request_for_probe))
                    .await
                    .expect("Pods 缓存有效性探测任务 panic")
                    .map_err(ServiceError::io)?;
                if pods_cache_hit {
                    crate::sync::pods_cache::append_dynamic_excludes(&mut exclude, &request.pods_path);
                }
            } else {
                tracing::warn!("Pods 缓存请求字段不合法，按 miss 处理");
            }
        }

        let requested_key = pods_cache.as_ref().map(|request| request.podfile_lock_sha256.clone());
        let requested_checksum = pods_cache.as_ref().map(|request| request.podfile_checksum.clone());
        let requested_path = pods_cache.as_ref().map(|request| request.pods_path.clone());
        let cache_state_unchanged = meta.pods_cache_key == requested_key
            && meta.pods_cache_manifest_checksum == requested_checksum
            && meta.pods_cache_path == requested_path
            && meta.pods_cache_hit == pods_cache_hit;
        if meta.sync_rules_hash.as_deref() == Some(computed.as_str()) && cache_state_unchanged {
            // 规则和 Pods 缓存状态都没变，直接返回当前状态，不重建 manifest。
            let manifest = ws.load_manifest().await.map_err(ServiceError::io)?;
            let sync_rules_hash = computed.parse().expect("compute_rules_hash 产出的字符串应当合法");
            return Ok(WorkspaceInitResponseWire {
                base: WorkspaceInitResponse { sync_rules_hash, manifest_version: manifest.version, rebuilt: false },
                pods_cache: pods_cache.map(|_| PodsCacheResponse { hit: pods_cache_hit }),
                cas_sync_supported: Some(true),
                plugin_shims_supported: Some(plugin_shims_supported),
            });
        }

        let src_dir = ws.src_dir();
        let owner = self.ctx.owner;
        let src_dir_for_create = src_dir.clone();
        tokio::task::spawn_blocking(move || owner.create_dir_all_owned(&src_dir_for_create))
            .await
            .expect("create_dir_all_owned 任务 panic")
            .map_err(|e| ServiceError::io(e.into()))?;
        let previous_version = ws.load_manifest().await.map_err(ServiceError::io)?.version;
        let exclude_set = crate::sync::build_exclude_set(&exclude).map_err(ServiceError::io)?;
        let dir_prune = crate::sync::build_safe_dir_prune_set(&exclude);
        let ws_dir_for_rebuild = ws.dir.clone();
        let owner_for_rebuild = self.ctx.owner;
        let new_manifest = tokio::task::spawn_blocking(move || {
            Manifest::rebuild_from_disk_with_options(
                &src_dir,
                Some(&ws_dir_for_rebuild),
                &exclude_set,
                dir_prune.as_ref(),
                previous_version + 1,
                Some(&owner_for_rebuild),
            )
        })
        .await
        .expect("rebuild_from_disk 任务 panic")
        .map_err(ServiceError::io)?;
        new_manifest.store(&ws.dir, &self.ctx.owner).await.map_err(ServiceError::io)?;

        meta.sync_rules_hash = Some(computed.clone());
        meta.exclude = exclude;
        meta.pods_cache_key = requested_key;
        meta.pods_cache_manifest_checksum = requested_checksum;
        meta.pods_cache_path = requested_path;
        meta.pods_cache_hit = pods_cache_hit;
        meta.store(&ws.dir, &self.ctx.owner).await.map_err(ServiceError::io)?;

        let sync_rules_hash = computed.parse().expect("compute_rules_hash 产出的字符串应当合法");
        Ok(WorkspaceInitResponseWire {
            base: WorkspaceInitResponse { sync_rules_hash, manifest_version: new_manifest.version, rebuilt: true },
            pods_cache: pods_cache.map(|_| PodsCacheResponse { hit: pods_cache_hit }),
            cas_sync_supported: Some(true),
            plugin_shims_supported: Some(plugin_shims_supported),
        })
    }

    pub async fn manifest_version(&self, id: &RequestIdentity, rules_hash: &str) -> Result<ManifestVersionResponse, ServiceError> {
        let ws = resolve_workspace(&self.ctx, id).await?;
        let _guard = ws.sync_lock.lock().await;
        check_rules_hash(&ws, rules_hash).await?;
        let manifest = ws.load_manifest().await.map_err(ServiceError::io)?;
        Ok(ManifestVersionResponse { manifest_version: manifest.version })
    }

    pub async fn manifest(&self, id: &RequestIdentity, rules_hash: &str) -> Result<ManifestResponse, ServiceError> {
        let ws = resolve_workspace(&self.ctx, id).await?;
        let _guard = ws.sync_lock.lock().await;
        let meta = check_rules_hash(&ws, rules_hash).await?;
        let manifest = ws.load_manifest().await.map_err(ServiceError::io)?;
        // B2：使用 spawn_blocking + 安全子树剪枝 + 单机 Stat-Cache + 并发 SHA-256 实读取证，
        // 发现所有新增/变更/删除（不信任旧 manifest.json，也不阻塞 async runtime）。
        let exclude_set = crate::sync::build_exclude_set(&meta.exclude).map_err(ServiceError::io)?;
        let dir_prune = crate::sync::build_safe_dir_prune_set(&meta.exclude);
        let src_dir = ws.dir.join("src");
        let ws_dir_for_rebuild = ws.dir.clone();
        let owner_for_rebuild = self.ctx.owner;
        let current_version = manifest.version;
        let manifest_started = Instant::now();
        let manifest = tokio::task::spawn_blocking(move || {
            crate::sync::manifest::Manifest::rebuild_from_disk_with_options(
                &src_dir,
                Some(&ws_dir_for_rebuild),
                &exclude_set,
                dir_prune.as_ref(),
                current_version,
                Some(&owner_for_rebuild),
            )
        })
        .await
        .expect("rebuild_from_disk 任务 panic")
        .map_err(ServiceError::io)?;
        tracing::info!(
            project = %id.project,
            entries = manifest.entries.len(),
            elapsed_ms = manifest_started.elapsed().as_millis() as u64,
            "sync manifest 实读取证完成（runner 侧）"
        );
        // on-disk 形态（map，enum Entry）→ wire 形态（数组，enum ManifestResponseEntriesItem）
        // 的显式转换，两种形态故意不共用一个类型。**穷举 match，不写 `_ =>` 通配臂**——
        // 两边都是 discriminated union，协议将来再加一个变体，这里编译期报错逼人决定
        // 怎么转换，不是静默漏掉一种情况。
        let entries = manifest
            .entries
            .into_iter()
            .map(|(path, entry)| {
                let path = path.parse().map_err(|e| ServiceError::io(anyhow::anyhow!("path 不合法: {e:?}")))?;
                Ok(match entry {
                    // 统一源码对账（design/43 §4.2）：把实读得到的 sha256 带上 wire。
                    // `None` 表示读失败/未知，不得当作字节一致。
                    crate::sync::manifest::Entry::File { mtime_ms, size, mode, sha256 } => {
                        ManifestResponseEntriesItem::File {
                            path,
                            mtime_ms: mtime_ms.max(0) as u64,
                            size,
                            mode: mode as i64,
                            sha256: sha256.and_then(|hash| hash.parse().ok()),
                        }
                    }
                    crate::sync::manifest::Entry::Symlink { link_target } => ManifestResponseEntriesItem::Symlink {
                        path,
                        link_target: link_target.parse().map_err(|e| ServiceError::io(anyhow::anyhow!("linkTarget 不合法: {e:?}")))?,
                    },
                })
            })
            .collect::<Result<Vec<_>, ServiceError>>()?;
        Ok(ManifestResponse { manifest_version: manifest.version, entries })
    }

    /// `meta` 和 `files` 已经由 HTTP adapter 从 multipart 解析好（读 part 是 HTTP 适配职责，
    /// 见 docs/design/13-04 §7.3）。当携带 `casOp` 时分流至全局单文件 CAS 引擎；否则走既有 `changeset`。
    pub async fn apply_changeset(
        &self,
        id: &RequestIdentity,
        rules_hash: &str,
        meta_wire: ChangesetMetaWire,
        files_bytes: Vec<u8>,
    ) -> Result<ChangesetResponseWire, ServiceError> {
        let started_at = std::time::Instant::now();
        let ws = resolve_workspace(&self.ctx, id).await?;
        let _guard = ws.sync_lock.lock().await;
        let mut meta_ws = check_rules_hash(&ws, rules_hash).await?;
        check_not_locked_or_reserved(&ws, &meta_ws).await?;

        if let Some(cas_op) = meta_wire.cas_op {
            let transferred = files_bytes.len() as u64;
            return self
                .apply_cas_changeset_locked(
                    &id.project,
                    &ws,
                    &mut meta_ws,
                    meta_wire.base,
                    cas_op,
                    std::io::Cursor::new(files_bytes),
                    transferred,
                    started_at,
                )
                .await;
        }

        let meta = meta_wire.base;
        let total_entries = meta.upserts.len() as u64 + meta.deletes.len() as u64;
        if total_entries > self.ctx.limits.max_entries {
            return Err(too_many_entries_error(format!(
                "changeset 条目数（{total_entries}）超过上限（{}）",
                self.ctx.limits.max_entries
            )));
        }

        let exclude_set = crate::sync::build_exclude_set(&meta_ws.exclude).map_err(ServiceError::io)?;
        let transferred_bytes = files_bytes.len() as u64;

        let deletes_for_summary = meta.deletes.clone();
        let ws_dir = ws.dir.clone();
        let owner = self.ctx.owner;
        let apply_result =
            tokio::task::spawn_blocking(move || changeset::apply_blocking(&ws_dir, &meta, files_bytes.as_slice(), &exclude_set, &owner))
                .await
                .expect("changeset::apply_blocking 任务 panic");

        match apply_result {
            Ok(outcome) => {
                log_sync_transfer("changeset", &id.project, transferred_bytes, started_at.elapsed());
                let manifest_version = outcome.new_version;

                let mut added = outcome.added;
                let mut modified = outcome.modified;
                let mut deletes = deletes_for_summary;
                let total_files = added.len() as u64 + modified.len() as u64 + deletes.len() as u64;
                let truncated =
                    SyncSummary::truncate_list(&mut added) | SyncSummary::truncate_list(&mut modified) | SyncSummary::truncate_list(&mut deletes);
                meta_ws.push_sync_step(SyncSummary { mode: SyncMode::Changeset, manifest_version, total_files, added, modified, deletes, truncated });
                if let Err(err) = meta_ws.store(&ws.dir, &self.ctx.owner).await {
                    tracing::warn!(error = %err, "changeset 完成但持久化 pending_sync_steps 摘要失败（不影响本次同步本身已经成功落盘）");
                }
                Ok(ChangesetResponseWire::from(ChangesetResponse { manifest_version }))
            }
            Err(changeset::ApplyError::VersionMismatch { current }) => {
                Err(ServiceError::new(axum::http::StatusCode::CONFLICT, "VERSION_MISMATCH", "baseVersion 与当前 version 不一致").with("manifestVersion", current))
            }
            Err(changeset::ApplyError::HashMismatch { paths }) => Err(ServiceError::new(
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                "HASH_MISMATCH",
                "部分文件落盘后 sha256 与 meta 不符",
            )
            .with("paths", serde_json::Value::Array(paths.into_iter().map(serde_json::Value::String).collect()))),
            Err(changeset::ApplyError::UnsafeMode { path, mode }) => Err(ServiceError::new(
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                "UNSAFE_MODE",
                format!("{path} 的 mode {mode} 携带 setuid/setgid/sticky 位或超出 0o777"),
            )),
            Err(changeset::ApplyError::PathEscape { path }) => {
                Err(path_escape_error(&path))
            }
            Err(changeset::ApplyError::ExcludedPath { path }) => Err(ServiceError::new(
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                "EXCLUDED_PATH",
                format!("{path} 落在 exclude 规则内，client 不该同步它（docs/runner/04「防御性校验」）"),
            )),
            Err(changeset::ApplyError::EntryCountMismatch { expected, actual }) => Err(ServiceError::new(
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                "INVALID_BODY",
                format!("tar 条目数（{actual}）与 upserts 数量（{expected}）不一致"),
            )),
            Err(changeset::ApplyError::Scratch(err)) => Err(scratch_blocked(err)),
            Err(changeset::ApplyError::Io(err)) => Err(sync_io_error(err)),
        }
    }

    /// Iroh changeset body：在 workspace 锁内验证业务前提后流式落固定槽位，解析 meta 前缀，
    /// 再把同一文件剩余的 tar reader 交给落盘逻辑（或全局 CAS 引擎）。wire 仍是 `[meta length][meta JSON][tar]`。
    pub async fn apply_changeset_stream<R: AsyncRead + Unpin>(
        &self,
        id: &RequestIdentity,
        rules_hash: &str,
        body_length: u64,
        mut body: R,
    ) -> Result<ChangesetResponseWire, ServiceError> {
        let started_at = std::time::Instant::now();
        let ws = resolve_workspace(&self.ctx, id).await?;
        let _guard = ws.sync_lock.lock().await;
        let mut meta_ws = check_rules_hash(&ws, rules_hash).await?;
        check_not_locked_or_reserved(&ws, &meta_ws).await?;

        let body_path = ws.dir.join(CHANGESET_BODY_INCOMING);
        receive_body_to_incoming(&mut body, &body_path, body_length, self.ctx.limits.max_sync_bytes).await?;

        let parse_path = body_path.clone();
        let parsed = tokio::task::spawn_blocking(move || parse_changeset_body(&parse_path, body_length))
            .await
            .expect("parse_changeset_body 任务 panic");
        let (meta_wire, tar_file) = match parsed {
            Ok(parsed) => parsed,
            Err(err) => {
                cleanup_body_incoming(&body_path, "解析失败").await;
                return Err(err);
            }
        };

        if let Some(cas_op) = meta_wire.cas_op {
            let res = self
                .apply_cas_changeset_locked(
                    &id.project,
                    &ws,
                    &mut meta_ws,
                    meta_wire.base,
                    cas_op,
                    tar_file,
                    body_length,
                    started_at,
                )
                .await;
            cleanup_body_incoming(&body_path, if res.is_ok() { "CAS 收尾" } else { "CAS 失败" }).await;
            return res;
        }

        let meta = meta_wire.base;
        let total_entries = meta.upserts.len() as u64 + meta.deletes.len() as u64;
        if total_entries > self.ctx.limits.max_entries {
            cleanup_body_incoming(&body_path, "条目数超限").await;
            return Err(too_many_entries_error(format!(
                "changeset 条目数（{total_entries}）超过上限（{}）",
                self.ctx.limits.max_entries
            )));
        }

        let exclude_set = crate::sync::build_exclude_set(&meta_ws.exclude).map_err(sync_io_error)?;
        let deletes_for_summary = meta.deletes.clone();
        let ws_dir = ws.dir.clone();
        let owner = self.ctx.owner;
        tracing::info!(entries = total_entries, "sync changeset 开始 apply（runner 侧）");
        let apply_started = Instant::now();
        let apply_result = tokio::task::spawn_blocking(move || changeset::apply_blocking(&ws_dir, &meta, tar_file, &exclude_set, &owner))
            .await
            .expect("changeset::apply_blocking 任务 panic");
        tracing::info!(
            ok = apply_result.is_ok(), elapsed_ms = apply_started.elapsed().as_millis() as u64,
            "sync changeset apply 完成（runner 侧）"
        );
        cleanup_body_incoming(&body_path, if apply_result.is_ok() { "成功收尾" } else { "应用失败" }).await;

        match apply_result {
            Ok(outcome) => {
                log_sync_transfer("changeset", &id.project, body_length, started_at.elapsed());
                let manifest_version = outcome.new_version;
                let mut added = outcome.added;
                let mut modified = outcome.modified;
                let mut deletes = deletes_for_summary;
                let total_files = added.len() as u64 + modified.len() as u64 + deletes.len() as u64;
                let truncated =
                    SyncSummary::truncate_list(&mut added) | SyncSummary::truncate_list(&mut modified) | SyncSummary::truncate_list(&mut deletes);
                meta_ws.push_sync_step(SyncSummary { mode: SyncMode::Changeset, manifest_version, total_files, added, modified, deletes, truncated });
                if let Err(err) = meta_ws.store(&ws.dir, &self.ctx.owner).await {
                    tracing::warn!(error = %err, "changeset 完成但持久化 pending_sync_steps 摘要失败（不影响本次同步本身已经成功落盘）");
                } else {
                    tracing::info!(manifest_version, "sync changeset manifest 已提交（runner 侧）");
                }
                Ok(ChangesetResponseWire::from(ChangesetResponse { manifest_version }))
            }
            Err(changeset::ApplyError::VersionMismatch { current }) => {
                Err(ServiceError::new(axum::http::StatusCode::CONFLICT, "VERSION_MISMATCH", "baseVersion 与当前 version 不一致").with("manifestVersion", current))
            }
            Err(changeset::ApplyError::HashMismatch { paths }) => Err(ServiceError::new(
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                "HASH_MISMATCH",
                "部分文件落盘后 sha256 与 meta 不符",
            )
            .with("paths", serde_json::Value::Array(paths.into_iter().map(serde_json::Value::String).collect()))),
            Err(changeset::ApplyError::UnsafeMode { path, mode }) => Err(ServiceError::new(
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                "UNSAFE_MODE",
                format!("{path} 的 mode {mode} 携带 setuid/setgid/sticky 位或超出 0o777"),
            )),
            Err(changeset::ApplyError::PathEscape { path }) => {
                Err(path_escape_error(&path))
            }
            Err(changeset::ApplyError::ExcludedPath { path }) => Err(ServiceError::new(
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                "EXCLUDED_PATH",
                format!("{path} 落在 exclude 规则内，client 不该同步它"),
            )),
            Err(changeset::ApplyError::EntryCountMismatch { expected, actual }) => Err(ServiceError::new(
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                "INVALID_BODY",
                format!("tar 条目数（{actual}）与 upserts 数量（{expected}）不一致"),
            )),
            Err(changeset::ApplyError::Scratch(err)) => Err(scratch_blocked(err)),
            Err(changeset::ApplyError::Io(err)) => Err(sync_io_error(err)),
        }
    }

    /// HTTP 与 Iroh 共用的单文件 CAS 操作入口（调用方已持有 `ws.sync_lock` 并校验 `rules_hash` / 未锁定）。
    #[allow(clippy::too_many_arguments)]
    async fn apply_cas_changeset_locked<R: Read + Send + 'static>(
        &self,
        project: &str,
        ws: &Workspace,
        meta_ws: &mut WorkspaceMeta,
        meta: forge_proto::generated::changeset_meta::ChangesetMeta,
        cas_op: CasChangesetOp,
        payload_reader: R,
        transferred_bytes: u64,
        started_at: Instant,
    ) -> Result<ChangesetResponseWire, ServiceError> {
        let cas_store = crate::cas::CasStore::new(self.ctx.workspace_store.workspace_root());
        match cas_op {
            CasChangesetOp::UploadBlobs { blobs, encoding } => {
                if blobs.len() as u64 > self.ctx.limits.max_entries {
                    return Err(too_many_entries_error(format!(
                        "CAS UploadBlobs 批量条目数（{}）超过上限（{}）",
                        blobs.len(),
                        self.ctx.limits.max_entries
                    )));
                }
                let max_expanded = self.ctx.limits.max_expanded_bytes;
                let ingest_res = tokio::task::spawn_blocking(move || {
                    cas_store.ingest_blobs_tar_blocking(&blobs, encoding, payload_reader, max_expanded)
                })
                .await
                .expect("ingest_blobs_tar_blocking 任务 panic");
                match ingest_res {
                    Ok(_expanded_bytes) => {
                        log_sync_transfer("cas-upload", project, transferred_bytes, started_at.elapsed());
                        let current_version = ws.load_manifest().await.map_err(ServiceError::io)?.version;
                        Ok(ChangesetResponseWire {
                            base: ChangesetResponse {
                                manifest_version: current_version,
                            },
                            missing_blobs: Vec::new(),
                            applied_files: None,
                        })
                    }
                    Err(err) => Err(map_cas_apply_error(err)),
                }
            }
            CasChangesetOp::Reconcile => {
                let total_entries = meta.upserts.len() as u64;
                if total_entries > self.ctx.limits.max_entries {
                    return Err(too_many_entries_error(format!(
                        "CAS Reconcile 目标树条目数（{total_entries}）超过上限（{}）",
                        self.ctx.limits.max_entries
                    )));
                }
                let exclude_set =
                    crate::sync::build_exclude_set(&meta_ws.exclude).map_err(sync_io_error)?;
                let dir_prune = crate::sync::build_safe_dir_prune_set(&meta_ws.exclude);
                let ws_dir = ws.dir.clone();
                let owner = self.ctx.owner;
                let reconcile_res = tokio::task::spawn_blocking(move || {
                    cas_store.reconcile_blocking(
                        &ws_dir,
                        &meta,
                        &exclude_set,
                        dir_prune.as_ref(),
                        &owner,
                    )
                })
                .await
                .expect("cas_store.reconcile_blocking 任务 panic");

                match reconcile_res {
                    Ok(crate::cas::ReconcileOutcome::MissingBlobs {
                        current_version,
                        missing_blobs,
                    }) => {
                        tracing::info!(
                            project = %project,
                            missing = missing_blobs.len(),
                            elapsed_ms = started_at.elapsed().as_millis() as u64,
                            "[cas] Reconcile 发现缺失或已自愈隔离对象，请求客户端补传"
                        );
                        Ok(ChangesetResponseWire {
                            base: ChangesetResponse {
                                manifest_version: current_version,
                            },
                            missing_blobs,
                            applied_files: None,
                        })
                    }
                    Ok(crate::cas::ReconcileOutcome::Applied {
                        manifest_version,
                        applied_files,
                        mut added,
                        mut modified,
                        mut deletes,
                    }) => {
                        log_sync_transfer("cas-reconcile", project, 0, started_at.elapsed());
                        if applied_files > 0 {
                            let truncated = SyncSummary::truncate_list(&mut added)
                                | SyncSummary::truncate_list(&mut modified)
                                | SyncSummary::truncate_list(&mut deletes);
                            meta_ws.push_sync_step(SyncSummary {
                                mode: SyncMode::Changeset,
                                manifest_version,
                                total_files: applied_files,
                                added,
                                modified,
                                deletes,
                                truncated,
                            });
                            if let Err(err) = meta_ws.store(&ws.dir, &self.ctx.owner).await {
                                tracing::warn!(
                                    error = %err,
                                    "CAS Reconcile 已落盘但持久化 pending_sync_steps 摘要失败"
                                );
                            }
                        }
                        Ok(ChangesetResponseWire {
                            base: ChangesetResponse { manifest_version },
                            missing_blobs: Vec::new(),
                            applied_files: Some(applied_files),
                        })
                    }
                    Err(err) => Err(map_cas_apply_error(err)),
                }
            }
        }
    }

    /// 版本预留（docs/runner/02:135-159）。**不查 `X-Forge-Rules-Hash`**（不在那六个端点里）。
    /// 三步顺序照抄文档：① 先问 manager 核验（不改本地状态）→ ② 比对本地 manifest 版本 →
    /// ③ 全部通过才写入 workspace.json。
    pub async fn reserve(&self, id: &RequestIdentity, body: ReserveRequest) -> Result<ReserveResponse, ServiceError> {
        let ws = resolve_workspace(&self.ctx, id).await?;
        let _guard = ws.sync_lock.lock().await;

        let mut meta = ws.load_meta().await.map_err(ServiceError::io)?;
        if has_active_reservation(&meta) {
            return Err(already_reserved());
        }

        let reservation_id = new_reservation_id();

        // ① 向 manager 核验（不能只信 client 自报）。
        let runner_id: VerifyReservationRequestRunnerId = self
            .ctx
            .runner_id
            .parse()
            .map_err(|_| ServiceError::io(anyhow::anyhow!("ServiceContext.runner_id 不是合法的 VerifyReservationRequestRunnerId: {}", self.ctx.runner_id)))?;
        let verify_req = VerifyReservationRequest {
            job_id: body.job_id.parse().map_err(|_| {
                ServiceError::new(axum::http::StatusCode::BAD_REQUEST, "INVALID_BODY", format!("jobId 不合法: {}", *body.job_id))
            })?,
            job_secret: body.job_secret.parse().map_err(|_| ServiceError::new(axum::http::StatusCode::BAD_REQUEST, "INVALID_BODY", "jobSecret 不合法"))?,
            runner_id,
            manifest_version: body.manifest_version,
            reservation_id: reservation_id
                .parse()
                .expect("new_reservation_id() 产出的字符串不可能不满足 minLength:1"),
        };
        match self.ctx.mgr.verify_reservation(&self.ctx.runner_token, verify_req).await {
            Ok(VerifyReservationOutcome::Ok(_verified)) => {}
            Ok(VerifyReservationOutcome::Rejected { status, code, message }) => {
                let status = axum::http::StatusCode::from_u16(status).unwrap_or(axum::http::StatusCode::BAD_GATEWAY);
                return Err(ServiceError::new(status, code.unwrap_or_else(|| "RESERVATION_VERIFY_REJECTED".to_string()), message));
            }
            Err(err) => return Err(manager_unreachable(err)),
        }

        // ② 校验当前 manifest 版本仍是 client 以为的那个。
        let manifest = ws.load_manifest().await.map_err(ServiceError::io)?;
        if manifest.version != body.manifest_version {
            return Err(ServiceError::new(
                axum::http::StatusCode::CONFLICT,
                "VERSION_MOVED",
                "预留期间版本已变化（期间又有推送），请重新同步后再 reserve",
            )
            .with("manifestVersion", manifest.version));
        }

        // Pods 物化必须晚于同步：full 会用新的 src 原子替换旧树，changeset/no-op 则同样
        // 在这里统一收口。reserve 成功后 docker/host 构建才会被 manager 放行，因此此处是
        // docker/host 执行路径在同步之后、构建开始之前唯一可靠的物化时点；native v2 不经过
        // 这里，若未来接入 workspace-init，须由 native/loop.rs 的守卫拒绝未物化的 Pods 缓存命中。
        self.materialize_pods_before_reserve(&ws, &meta).await?;

        // #52：判 pending_sync_steps 是否为空（workspace-init 不写这个字段，天然不被规则重建
        // 污染）。mem::take 在读到的同时清空累加器。
        let steps = std::mem::take(&mut meta.pending_sync_steps);
        let unchanged_since_last_build = steps.is_empty();
        let steps_truncated = std::mem::take(&mut meta.pending_sync_steps_truncated);

        // ③ 写入并持久化。
        let expires_at_ms = crate::exec::now_millis() as i64 + RESERVATION_TTL_MS;
        meta.reservation = Some(Reservation {
            reservation_id: reservation_id.clone(),
            job_id: (*body.job_id).clone(),
            manifest_version: manifest.version,
            expires_at_ms,
        });
        meta.store(&ws.dir, &self.ctx.owner).await.map_err(ServiceError::io)?;

        let job_sync_snapshot = crate::exec::sync_snapshot::JobSyncSnapshot {
            job_secret: (*body.job_secret).clone(),
            unchanged_since_last_build,
            steps,
            steps_truncated,
        };
        crate::exec::sync_snapshot::persist(&self.ctx.log_dir, &body.job_id, &job_sync_snapshot)
            .await
            .map_err(ServiceError::io)?;

        Ok(ReserveResponse {
            reservation_id: reservation_id
                .parse()
                .expect("new_reservation_id() 产出的字符串不可能不满足 minLength:1"),
            manifest_version: manifest.version,
            expires_at: expires_at_ms as u64,
        })
    }

    async fn materialize_pods_before_reserve(
        &self,
        ws: &Workspace,
        meta: &WorkspaceMeta,
    ) -> Result<(), ServiceError> {
        if !meta.pods_cache_hit {
            return Ok(());
        }
        let (Some(key), Some(checksum), Some(path)) = (
            meta.pods_cache_key.clone(),
            meta.pods_cache_manifest_checksum.clone(),
            meta.pods_cache_path.clone(),
        ) else {
            return Err(ServiceError::new(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "PODS_CACHE_STATE_INVALID",
                "Pods 缓存命中状态缺少缓存身份，拒绝继续构建",
            ));
        };
        let request = PodsCacheRequest {
            podfile_lock_sha256: key,
            podfile_checksum: checksum,
            pods_path: path.clone(),
        };
        let destination = ws.src_dir().join(path);
        let cache = crate::sync::pods_cache::PodsCacheStore::new(self.ctx.workspace_store.workspace_root())
            .with_owner(self.ctx.owner);
        let outcome = tokio::task::spawn_blocking(move || cache.materialize(&request, &destination))
            .await
            .expect("Pods 缓存 reserve 前物化任务 panic")
            .map_err(ServiceError::io)?;
        match outcome {
            crate::sync::pods_cache::MaterializeOutcome::Hit => Ok(()),
            crate::sync::pods_cache::MaterializeOutcome::Miss => Err(ServiceError::new(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "PODS_CACHE_MATERIALIZE_FAILED",
                "Pods 缓存命中但构建前物化失败，拒绝继续构建",
            )),
        }
    }

    /// 全量 tar（docs/runner/02:208-210）。`raw_bytes` 已经由 HTTP adapter 用
    /// `axum::body::to_bytes` 读取（含 max_sync_bytes 上限），`is_zstd` 也从 `Content-Encoding`
    /// 头在 adapter 侧判定好传进来。
    pub async fn apply_full(
        &self,
        id: &RequestIdentity,
        rules_hash: &str,
        is_zstd: bool,
        raw_bytes: axum::body::Bytes,
    ) -> Result<ChangesetResponse, ServiceError> {
        let started_at = std::time::Instant::now();
        let ws = resolve_workspace(&self.ctx, id).await?;
        let _guard = ws.sync_lock.lock().await;
        let mut meta_ws = check_rules_hash(&ws, rules_hash).await?;
        check_not_locked_or_reserved(&ws, &meta_ws).await?;

        let raw_bytes_len = raw_bytes.len() as u64;

        let exclude_set = crate::sync::build_exclude_set(&meta_ws.exclude).map_err(ServiceError::io)?;
        let ws_dir = ws.dir.clone();
        let owner = self.ctx.owner;
        let max_expanded_bytes = self.ctx.limits.max_expanded_bytes;
        let max_entries = self.ctx.limits.max_entries;
        let apply_result = tokio::task::spawn_blocking(move || {
            // 【关键】zstd 解压必须走流式 Decoder，不能先 decode_all 成 Vec（否则
            // max_expanded_bytes 的边解压边累加校验形同虚设）。
            if is_zstd {
                let decoder = zstd::stream::Decoder::new(&raw_bytes[..]).map_err(|e| full::ApplyError::Io(e.into()))?;
                full::apply_blocking(&ws_dir, decoder, &exclude_set, max_expanded_bytes, max_entries, &owner)
            } else {
                full::apply_blocking(&ws_dir, &raw_bytes[..], &exclude_set, max_expanded_bytes, max_entries, &owner)
            }
        })
        .await
        .expect("full::apply_blocking 任务 panic");

        match apply_result {
            Ok(outcome) => {
                log_sync_transfer("full", &id.project, raw_bytes_len, started_at.elapsed());
                let manifest_version = outcome.new_version;

                // #52：full 只报总数、不列清单。追加，不是覆盖。
                meta_ws.push_sync_step(SyncSummary {
                    mode: SyncMode::Full,
                    manifest_version,
                    total_files: outcome.total_files,
                    added: Vec::new(),
                    modified: Vec::new(),
                    deletes: Vec::new(),
                    truncated: false,
                });
                if let Err(err) = meta_ws.store(&ws.dir, &self.ctx.owner).await {
                    tracing::warn!(error = %err, "full 完成但持久化 pending_sync_steps 摘要失败（不影响本次同步本身已经成功落盘）");
                }
                Ok(ChangesetResponse { manifest_version })
            }
            Err(full::ApplyError::UnsafeMode { path, mode }) => Err(ServiceError::new(
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                "UNSAFE_MODE",
                format!("{path} 的 mode {mode} 携带 setuid/setgid/sticky 位或超出 0o777"),
            )),
            Err(full::ApplyError::PathEscape { path }) => {
                Err(path_escape_error(&path))
            }
            // 🔴 2026-09-07：这条曾经是 `SYMLINK_REJECTED`，覆盖 symlink+hardlink 两类。
            // symlink 现在被正式接纳（docs/design/26 阶段 2 任务 1），只剩硬链接还拒收——
            // 错误码随变体一起改名，不再沿用会误导人的旧名字。
            Err(full::ApplyError::HardLink { path }) => Err(ServiceError::new(
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                "HARD_LINK_REJECTED",
                format!("{path} 是硬链接，同步范围内不支持"),
            )),
            Err(full::ApplyError::ExpandedTooLarge { limit }) => Err(ServiceError::new(
                axum::http::StatusCode::PAYLOAD_TOO_LARGE,
                "EXPANDED_TOO_LARGE",
                format!("解压后累计写入字节数超过上限（{limit} 字节）"),
            )),
            Err(full::ApplyError::TooManyEntries { limit }) => {
                Err(too_many_entries_error(format!("tar 条目数超过上限（{limit}）")))
            }
            Err(full::ApplyError::Scratch(err)) => Err(scratch_blocked(err)),
            Err(full::ApplyError::Io(err)) => Err(sync_io_error(err)),
        }
    }

    /// Iroh full body：先锁住 workspace 并验证业务前提，再精确流写固定槽位。随后用
    /// `std::fs::File` 直接喂 full 的既有 `impl Read` apply；不会产生完整 body Vec。
    pub async fn apply_full_stream<R: AsyncRead + Unpin>(
        &self,
        id: &RequestIdentity,
        rules_hash: &str,
        is_zstd: bool,
        body_length: u64,
        mut body: R,
    ) -> Result<ChangesetResponse, ServiceError> {
        let started_at = std::time::Instant::now();
        let ws = resolve_workspace(&self.ctx, id).await?;
        let _guard = ws.sync_lock.lock().await;
        let mut meta_ws = check_rules_hash(&ws, rules_hash).await?;
        check_not_locked_or_reserved(&ws, &meta_ws).await?;

        let body_path = ws.dir.join(FULL_BODY_INCOMING);
        receive_body_to_incoming(&mut body, &body_path, body_length, self.ctx.limits.max_sync_bytes).await?;

        let apply_path = body_path.clone();
        let exclude_set = crate::sync::build_exclude_set(&meta_ws.exclude).map_err(sync_io_error)?;
        let ws_dir = ws.dir.clone();
        let owner = self.ctx.owner;
        let max_expanded_bytes = self.ctx.limits.max_expanded_bytes;
        let max_entries = self.ctx.limits.max_entries;
        tracing::info!(is_zstd, "sync full 开始 apply（runner 侧）");
        let apply_started = Instant::now();
        let apply_result = tokio::task::spawn_blocking(move || {
            let file = std::fs::File::open(&apply_path).map_err(|err| full::ApplyError::Io(err.into()))?;
            if is_zstd {
                let decoder = zstd::stream::Decoder::new(file).map_err(|err| full::ApplyError::Io(err.into()))?;
                full::apply_blocking(&ws_dir, decoder, &exclude_set, max_expanded_bytes, max_entries, &owner)
            } else {
                full::apply_blocking(&ws_dir, file, &exclude_set, max_expanded_bytes, max_entries, &owner)
            }
        })
        .await
        .expect("full::apply_blocking 任务 panic");
        tracing::info!(
            ok = apply_result.is_ok(), elapsed_ms = apply_started.elapsed().as_millis() as u64,
            "sync full apply 完成（runner 侧）"
        );
        cleanup_body_incoming(&body_path, if apply_result.is_ok() { "成功收尾" } else { "应用失败" }).await;

        match apply_result {
            Ok(outcome) => {
                log_sync_transfer("full", &id.project, body_length, started_at.elapsed());
                let manifest_version = outcome.new_version;
                meta_ws.push_sync_step(SyncSummary {
                    mode: SyncMode::Full,
                    manifest_version,
                    total_files: outcome.total_files,
                    added: Vec::new(),
                    modified: Vec::new(),
                    deletes: Vec::new(),
                    truncated: false,
                });
                if let Err(err) = meta_ws.store(&ws.dir, &self.ctx.owner).await {
                    tracing::warn!(error = %err, "full 完成但持久化 pending_sync_steps 摘要失败（不影响本次同步本身已经成功落盘）");
                } else {
                    tracing::info!(manifest_version, "sync full manifest 已提交（runner 侧）");
                }
                Ok(ChangesetResponse { manifest_version })
            }
            Err(full::ApplyError::UnsafeMode { path, mode }) => Err(ServiceError::new(
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                "UNSAFE_MODE",
                format!("{path} 的 mode {mode} 携带 setuid/setgid/sticky 位或超出 0o777"),
            )),
            Err(full::ApplyError::PathEscape { path }) => {
                Err(path_escape_error(&path))
            }
            Err(full::ApplyError::HardLink { path }) => Err(ServiceError::new(
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                "HARD_LINK_REJECTED",
                format!("{path} 是硬链接，同步范围内不支持"),
            )),
            Err(full::ApplyError::ExpandedTooLarge { limit }) => Err(ServiceError::new(
                axum::http::StatusCode::PAYLOAD_TOO_LARGE,
                "EXPANDED_TOO_LARGE",
                format!("解压后累计写入字节数超过上限（{limit} 字节）"),
            )),
            Err(full::ApplyError::TooManyEntries { limit }) => {
                Err(too_many_entries_error(format!("tar 条目数超过上限（{limit}）")))
            }
            Err(full::ApplyError::Scratch(err)) => Err(scratch_blocked(err)),
            Err(full::ApplyError::Io(err)) => Err(sync_io_error(err)),
        }
    }
}

/// 同步暂存位（`.incoming` / `.old` / `.staging`）既删不掉也挪不走时给用户的说法。
///
/// 【为什么单独写一个 helper】`ServiceError::io()` 固定回 `INTERNAL: 内部错误`、细节只进
/// runner 日志——那对"少一条日志就查不出来"的内部异常是对的，对这一条是错的：这一条的
/// 正确处置是**人上机器去修构建容器属主**，不把路径送出去，接到报错的人只能猜，而最省事的
/// 猜法（换个目录重来）恰好是在**绕过**问题而不是解决它（2026-09-04 现场的
/// `✕ 同步被拒绝: INTERNAL: 内部错误` 就是这么被消耗掉两小时的）。
///
/// 【为什么 code 还是 INTERNAL】协议错误码的真相源在 `manager/schema`（typify 生成 Rust 侧），
/// 单开一个码要跨域改协议，不在本次修复范围内。状态码/错误码一字不变，**只把 message 换成
/// 可行动的**——client 打印的是 `code: message`，所以这一步就能让用户看见路径。
pub(super) fn scratch_blocked(err: crate::sync::ScratchBlocked) -> ServiceError {
    ServiceError::new(
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        "INTERNAL",
        format!(
            "{err}。runner 已经试过删除与整棵挪走都失败，**不会自行恢复**；成因通常是构建容器没声明 \
             `[run].user`、以 root 在 workspace 里写出了 runner（非 root）删不动的属主。给该工程补 \
             `[run].user`（例如 \"1000:1000\"）并换一个新 workspace 才会干净。"
        ),
    )
}

fn map_cas_apply_error(err: crate::cas::CasApplyError) -> ServiceError {
    match err {
        crate::cas::CasApplyError::VersionMismatch { current } => ServiceError::new(
            axum::http::StatusCode::CONFLICT,
            "VERSION_MISMATCH",
            "baseVersion 与当前 version 不一致",
        )
        .with("manifestVersion", current),
        crate::cas::CasApplyError::InvalidBody(msg) => {
            ServiceError::new(axum::http::StatusCode::BAD_REQUEST, "INVALID_BODY", msg)
        }
        crate::cas::CasApplyError::TooLarge { limit } => ServiceError::new(
            axum::http::StatusCode::PAYLOAD_TOO_LARGE,
            "EXPANDED_TOO_LARGE",
            format!("CAS 解压入库体积超过上限（{limit} 字节）"),
        ),
        crate::cas::CasApplyError::HashMismatch { sha256, actual } => ServiceError::new(
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "HASH_MISMATCH",
            format!("上传的 CAS 对象内容哈希不符：声明 {sha256}，实际 {actual}"),
        ),
        crate::cas::CasApplyError::UnsafeMode { path, mode } => ServiceError::new(
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "UNSAFE_MODE",
            format!("{path} 的 mode {mode} 携带 setuid/setgid/sticky 位或超出 0o777"),
        ),
        crate::cas::CasApplyError::PathEscape { path } => path_escape_error(&path),
        crate::cas::CasApplyError::ExcludedPath { path } => ServiceError::new(
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "EXCLUDED_PATH",
            format!("{path} 落在 exclude 规则内"),
        ),
        crate::cas::CasApplyError::Scratch(err) => scratch_blocked(err),
        crate::cas::CasApplyError::Io(err) => sync_io_error(err),
    }
}

/// 在 `workspace_init` 持有 `ws.sync_lock` 期间无条件对账 `ws/<key>/.runtime/`：
///   - 若 `plugin_runtime` 为 `None`、`!active` 或 `shims` 为空：立即删除 `.runtime/` 防止残留；
///   - 若存在有效 `shims`：校验命令名合法性，确保 `<workspace_root>/.forge-bin/forge-shim` 已安装，
///     在 `.runtime.staging` 写入 `data/<cmd>.json` 与 `bin/<cmd> -> forge-shim` 软链后原子切换为 `.runtime/`。
async fn reconcile_workspace_plugin_runtime(
    workspace_root: &Path,
    ws_dir: &Path,
    owner: &crate::ownership::WorkspaceOwner,
    plugin_runtime: Option<PluginRuntimeWire>,
) -> Result<bool, ServiceError> {
    if let Some(rt) = plugin_runtime.as_ref() {
        for s in &rt.shims {
            if !s.is_well_formed() {
                return Err(ServiceError::new(
                    axum::http::StatusCode::BAD_REQUEST,
                    "INVALID_BODY",
                    format!("pluginRuntime 包含非法的虚拟化命令名: {}", s.command),
                ));
            }
        }
    }

    let ws_root_buf = workspace_root.to_path_buf();
    let ws_dir_buf = ws_dir.to_path_buf();
    let owner_copy = *owner;
    tokio::task::spawn_blocking(move || -> Result<bool, ServiceError> {
        let runtime_dir = ws_dir_buf.join(".runtime");
        let Some(rt) = plugin_runtime.filter(|r| r.is_effective_active()) else {
            // 无活跃插件或旧客户端 -> 无条件清理 `.runtime/` 防残留
            crate::sync::clear_or_rotate_scratch(&runtime_dir).map_err(scratch_blocked)?;
            let supported = crate::exec::shim_program::locate(None).is_ok()
                || ws_root_buf.join(".forge-bin/forge-shim").is_file();
            return Ok(supported);
        };

        let shim_prog = match crate::exec::shim_program::ensure_installed(&ws_root_buf) {
            Ok(prog) => prog,
            Err(reason) => {
                // 本机未部署 forge-shim 时清理旧 `.runtime` 并诚实回报 pluginShimsSupported=false，绝不创建悬空断链
                crate::sync::clear_or_rotate_scratch(&runtime_dir).map_err(scratch_blocked)?;
                tracing::warn!(
                    reason = %reason,
                    "客户端请求了 pluginRuntime，但本机未找到 forge-shim 静态二进制；已清理 .runtime 并回报 pluginShimsSupported=false"
                );
                return Ok(false);
            }
        };

        let staging = ws_dir_buf.join(".runtime.staging");
        crate::sync::clear_or_rotate_scratch(&staging).map_err(scratch_blocked)?;
        let bin_dir = staging.join("bin");
        let data_dir = staging.join("data");
        owner_copy
            .create_dir_all_owned(&bin_dir)
            .map_err(|e| ServiceError::io(e.into()))?;
        owner_copy
            .create_dir_all_owned(&data_dir)
            .map_err(|e| ServiceError::io(e.into()))?;

        for snap in &rt.shims {
            let json_bytes = serde_json::to_vec(snap).map_err(|e| ServiceError::io(e.into()))?;
            let data_file = data_dir.join(format!("{}.json", snap.command));
            std::fs::write(&data_file, &json_bytes).map_err(|e| ServiceError::io(e.into()))?;

            let link_path = bin_dir.join(&snap.command);
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&shim_prog.host_path, &link_path).map_err(|e| {
                    ServiceError::io(anyhow::anyhow!(
                        "创建 shim 软链 {} -> {} 失败: {e}",
                        link_path.display(),
                        shim_prog.host_path.display()
                    ))
                })?;
            }
        }

        owner_copy
            .chown_tree(&staging)
            .map_err(ServiceError::io)?;
        crate::sync::clear_or_rotate_scratch(&runtime_dir).map_err(scratch_blocked)?;
        std::fs::rename(&staging, &runtime_dir).map_err(|e| {
            ServiceError::io(anyhow::anyhow!(
                "原子切换 .runtime 目录失败: {} -> {}: {e}",
                staging.display(),
                runtime_dir.display()
            ))
        })?;
        Ok(true)
    })
    .await
    .expect("reconcile_workspace_plugin_runtime 任务 panic")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    fn incoming_path(name: &str) -> std::path::PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::env::temp_dir().join(format!("forge-runner-sync-stream-{name}-{}-{id}.incoming", std::process::id()))
    }

    async fn write_fragmented(mut writer: tokio::io::DuplexStream, payload: Vec<u8>) {
        for chunk in payload.chunks(4093) {
            writer.write_all(chunk).await.unwrap();
        }
        writer.shutdown().await.unwrap();
    }

    /// 只允许调用方以固定上限大小请求字节的 reader。它不是性能基准：若 `receive_body_to_incoming`
    /// 回退成 `vec![0; body_length] + read_exact`，第一次 read 请求就会超过 `max_read`，让测试响。
    struct MaxReadSizeReader {
        bytes: Vec<u8>,
        cursor: usize,
        max_read: usize,
        largest_request: usize,
    }

    impl tokio::io::AsyncRead for MaxReadSizeReader {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let requested = buf.remaining();
            self.largest_request = self.largest_request.max(requested);
            if requested > self.max_read {
                return std::task::Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("单次读取 {requested} 字节，超过流式上限 {}", self.max_read),
                )));
            }
            let remaining = &self.bytes[self.cursor..];
            if remaining.is_empty() {
                return std::task::Poll::Ready(Ok(()));
            }
            let n = remaining.len().min(requested);
            buf.put_slice(&remaining[..n]);
            self.cursor += n;
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// 等价的磁盘满 fault sink：不依赖真实填满共享磁盘，却与 `tokio::fs::File` 一样在
    /// `AsyncWrite::poll_write` 返回 `ErrorKind::StorageFull`，用于穿过 production copy/map helper。
    struct StorageFullWriter;

    impl tokio::io::AsyncWrite for StorageFullWriter {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Err(std::io::Error::from(std::io::ErrorKind::StorageFull)))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// 只接受固定大小写入的 fault sink。它直接传给 production `copy_body_to_writer`，因此
    /// 回退为"整读 Vec 后一次 write_all"会在真实 copy helper 内失败，而不是只让 framing 单测红。
    struct MaxWriteSizeWriter {
        max_write: usize,
        write_sizes: Vec<usize>,
        bytes: Vec<u8>,
    }

    impl MaxWriteSizeWriter {
        fn new(max_write: usize) -> Self {
            Self { max_write, write_sizes: Vec::new(), bytes: Vec::new() }
        }
    }

    impl tokio::io::AsyncWrite for MaxWriteSizeWriter {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            if buf.len() > self.max_write {
                return std::task::Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("单次写入 {} 字节超过测试上限 {}", buf.len(), self.max_write),
                )));
            }
            self.write_sizes.push(buf.len());
            self.bytes.extend_from_slice(buf);
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// 生产接收 helper 必须先清掉同名遗留，再逐块精确写入；撤销 `copy_exact_with_limit` 直接
    /// read 到 Vec、或取消 fixed slot 的自愈，都会让这条用例的原始文件/结果不成立。
    #[tokio::test]
    async fn receive_body_to_incoming_逐块覆盖陈旧固定槽位并保持全部字节() {
        let path = incoming_path("replace-stale");
        std::fs::write(&path, b"stale-body").unwrap();
        let payload: Vec<u8> = (0..(3 * 64 * 1024 + 17)).map(|i| (i % 251) as u8).collect();
        let (writer, mut reader) = tokio::io::duplex(8 * 1024);
        let task = tokio::spawn(write_fragmented(writer, payload.clone()));

        receive_body_to_incoming(&mut reader, &path, payload.len() as u64, payload.len() as u64)
            .await
            .expect("完整 body 应流式落盘");
        task.await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), payload, "输出不能混入上一次 fixed slot 的残留字节");
        cleanup_body_incoming(&path, "测试收尾").await;
        assert!(!path.exists(), "正常收尾必须清掉 incoming 文件");
    }

    /// 这条直接经过 production `receive_body_to_incoming`。把它改回整块 Vec 读取时，reader 会
    /// 因单次 read 请求大于 64KiB 返回错误，因而不会出现「共享 helper 有防线、真实接收却没接线」。
    #[tokio::test]
    async fn receive_body_to_incoming_真实路径只发起固定大小读取() {
        let path = incoming_path("read-size");
        let payload = vec![0x5a; 3 * 64 * 1024 + 17];
        let mut reader = MaxReadSizeReader {
            bytes: payload.clone(),
            cursor: 0,
            max_read: 64 * 1024,
            largest_request: 0,
        };
        receive_body_to_incoming(&mut reader, &path, payload.len() as u64, payload.len() as u64)
            .await
            .expect("生产接收路径必须分块读取，不允许按完整 body 长度索取缓冲区");
        assert_eq!(std::fs::read(&path).unwrap(), payload);
        assert!(reader.largest_request <= 64 * 1024);
        cleanup_body_incoming(&path, "读取大小测试收尾").await;
    }

    #[tokio::test]
    async fn receive_body_to_incoming_截断映射_invalid_body_且可清理() {
        let path = incoming_path("truncated");
        let (mut writer, mut reader) = tokio::io::duplex(1024);
        writer.write_all(b"short").await.unwrap();
        writer.shutdown().await.unwrap();

        let err = receive_body_to_incoming(&mut reader, &path, 6, 64)
            .await
            .expect_err("声明 6 字节却只传 5 字节必须失败");
        assert_eq!(err.code(), "INVALID_BODY");
        cleanup_body_incoming(&path, "截断测试收尾").await;
        assert!(!path.exists(), "截断后的部分 incoming 文件也必须可清理");
    }

    #[test]
    fn sync_io_error_只把_storage_full_映射_disk_full() {
        let full = sync_io_error(anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::StorageFull)));
        assert_eq!(full.status(), axum::http::StatusCode::INSUFFICIENT_STORAGE);
        assert_eq!(full.code(), "DISK_FULL");

        let permission = sync_io_error(anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::PermissionDenied)));
        assert_eq!(permission.code(), "INTERNAL", "权限、只读盘和其他 IO 错误不能被谎报成磁盘满");
    }

    #[test]
    fn path_escape_message_explains_symlink_scope_and_next_step() {
        let message = path_escape_message("Pods/Lynx/lynx_core.js");
        assert!(message.contains("Pods/Lynx/lynx_core.js"));
        assert!(message.contains("符号链接目标"));
        assert!(message.contains("workspace 内"));
    }

    #[test]
    fn sync_rejection_producers_are_client_errors_not_retryable_server_errors() {
        let errors = [
            path_escape_error("escape/path"),
            sync_rules_hash_mismatch_error(),
            too_many_entries_error("条目数超过上限"),
        ];
        for error in errors {
            assert!(error.status().is_client_error(), "{} 必须由 4xx 产出", error.code());
            assert!(!error.status().is_server_error(), "{} 不得被当成 5xx", error.code());
        }
    }

    /// 生产 copy helper 的结构反证。比 framing 的 primitive 测试更靠近实际：这里 mutation 为
    /// "先攒完整 Vec、再一次 write_all"时，3×8KiB+17B 会被这个 sink 拒绝，不能只把流式接口
    /// 套在外面、内核仍保留 2GiB body。
    #[tokio::test]
    async fn copy_body_to_writer_生产路径分块写入而非整块_vec() {
        let payload: Vec<u8> = (0..(3 * 8 * 1024 + 17)).map(|i| (i % 251) as u8).collect();
        let (writer, mut reader) = tokio::io::duplex(8 * 1024);
        let task = tokio::spawn(write_fragmented(writer, payload.clone()));
        let mut sink = MaxWriteSizeWriter::new(8 * 1024);

        copy_body_to_writer(&mut reader, &mut sink, payload.len() as u64, payload.len() as u64)
            .await
            .expect("production copy helper 必须分块写入");
        task.await.unwrap();
        assert_eq!(sink.bytes, payload);
        assert!(sink.write_sizes.len() >= 4, "至少应有 3 个满块加最后一个尾块");
        assert!(sink.write_sizes.iter().all(|&size| size <= 8 * 1024));
    }

    /// 等价 ENOSPC：真实磁盘写满会伤害共享开发机，因此用在同一 AsyncWrite 接口报
    /// StorageFull 的 sink。它经过 production `copy_body_to_writer`（不是直接调用
    /// `sync_io_error`），证明 `copy_exact_with_limit → FrameError::Io → DISK_FULL` 这条链不断。
    #[tokio::test]
    async fn copy_body_to_writer_storage_full_贯通到_disk_full() {
        let (mut sender, mut reader) = tokio::io::duplex(1024);
        sender.write_all(b"body").await.unwrap();
        sender.shutdown().await.unwrap();
        let mut sink = StorageFullWriter;
        let err = copy_body_to_writer(&mut reader, &mut sink, 4, 64)
            .await
            .expect_err("等价 ENOSPC 必须从 production copy helper 返回 DISK_FULL");
        assert_eq!(err.status(), axum::http::StatusCode::INSUFFICIENT_STORAGE);
        assert_eq!(err.code(), "DISK_FULL");
    }

    #[tokio::test]
    async fn changeset_body_file_大_meta_前缀跨碎片仍精确定位_tar_起点() {
        let path = incoming_path("changeset-prefix");
        let meta: ChangesetMeta = serde_json::from_value(serde_json::json!({
            "baseVersion": 7,
            "upserts": [],
            "deletes": ["very-long-path-to-force-metadata-through-multiple-stream-fragments".repeat(2048)],
        }))
        .unwrap();
        let meta_json = serde_json::to_vec(&meta).unwrap();
        let mut body = Vec::with_capacity(4 + meta_json.len() + 1024);
        body.extend_from_slice(&(meta_json.len() as u32).to_be_bytes());
        body.extend_from_slice(&meta_json);
        body.extend_from_slice(&[0u8; 1024]); // 合法空 tar
        let (writer, mut reader) = tokio::io::duplex(8 * 1024);
        let task = tokio::spawn(write_fragmented(writer, body.clone()));

        receive_body_to_incoming(&mut reader, &path, body.len() as u64, body.len() as u64).await.unwrap();
        task.await.unwrap();
        let (parsed, mut tar) = parse_changeset_body(&path, body.len() as u64).unwrap();
        assert_eq!(parsed.base.base_version, 7);
        let mut tar_prefix = [0u8; 16];
        tar.read_exact(&mut tar_prefix).unwrap();
        assert_eq!(tar_prefix, [0u8; 16], "解析 meta 后 file 游标必须正好停在 tar 的第一个字节");
        cleanup_body_incoming(&path, "changeset 前缀测试收尾").await;
    }

    #[tokio::test]
    async fn reconcile_plugin_runtime_creates_and_cleans_up_runtime_dir_when_disabled() {
        let root = std::env::temp_dir().join(format!(
            "forge-runner-plugin-rt-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        // 预先在 .forge-bin/forge-shim 放入一个可执行静态占位文件，使 ensure_installed 命中
        let fake_shim = root.join("fake-forge-shim");
        std::fs::write(&fake_shim, b"#!/bin/sh\nexit 0\n").unwrap();
        crate::exec::shim_program::install(&root, &fake_shim).unwrap();

        let ws_dir = root.join("ws/prj_1/demo/tag1");
        std::fs::create_dir_all(ws_dir.join("src")).unwrap();
        let owner = crate::ownership::WorkspaceOwner::default();

        // 1. 激活插件 runtime -> 生成 .runtime/bin/git 软链与 .runtime/data/git.json
        let active_rt = PluginRuntimeWire {
            active: true,
            shims: vec![forge_proto::plugin_runtime::CommandShimSnapshot {
                command: "git".to_string(),
                entries: vec![forge_proto::plugin_runtime::CommandShimEntry {
                    argv: vec!["rev-parse".into(), "HEAD".into()],
                    stdout: "354847d1\n".into(),
                    stderr: String::new(),
                    exit_code: 0,
                }],
            }],
        };
        let supported = reconcile_workspace_plugin_runtime(&root, &ws_dir, &owner, Some(active_rt))
            .await
            .unwrap();
        assert!(supported);
        assert!(ws_dir.join(".runtime/data/git.json").is_file());
        assert!(
            std::fs::symlink_metadata(ws_dir.join(".runtime/bin/git"))
                .unwrap()
                .file_type()
                .is_symlink()
        );

        // 2. 后续构建禁用插件或旧客户端（plugin_runtime = None） -> 必须彻底删除 .runtime/ 零残留！
        reconcile_workspace_plugin_runtime(&root, &ws_dir, &owner, None)
            .await
            .unwrap();
        assert!(
            !ws_dir.join(".runtime").exists(),
            "禁用插件或旧客户端重连时必须删除 ws/<key>/.runtime/ 防止残留"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
