//! 同步组的入站端点（HTTP adapter）：`PUT workspace-init`、`GET manifest/version`、
//! `GET manifest`、`POST changeset`、`POST reserve`、`POST full`。
//!
//! 【T10 改造后】业务语义已下沉到 `crate::services::sync::SyncService`，这里只保留 HTTP 适配：
//! extract（`State`/`Path`/`AuthedProject`/`HeaderMap`/`Multipart`）、`X-Forge-Rules-Hash` 头的
//! 读取、multipart part 的读取与 `ChangesetMeta` 的 JSON 解析、`Json(...)` 响应包装。
//! 鉴权用 `AuthedProject`（`api/auth.rs`），路径隔离靠 `project_id`（请求体里没有路径字段）。

use std::sync::Arc;

use axum::Json;
use axum::extract::{Multipart, Path, State};
use axum::http::{HeaderMap, StatusCode};
use forge_proto::cas_sync::{ChangesetMetaWire, ChangesetResponseWire};
use forge_proto::generated::changeset_response::ChangesetResponse;
use forge_proto::generated::manifest_response::ManifestResponse;
use forge_proto::generated::manifest_version_response::ManifestVersionResponse;
use forge_proto::generated::reserve_request::ReserveRequest;
use forge_proto::generated::reserve_response::ReserveResponse;
use forge_proto::pods_cache::WorkspaceInitRequestWire;

use super::{AppState, AuthedProject};
use crate::services::error::ServiceError;
use crate::services::RequestIdentity;

const RULES_HASH_HEADER: &str = "X-Forge-Rules-Hash";

/// 从 `X-Forge-Rules-Hash` 头读出字符串。头缺失时返回空串——service 侧的 `check_rules_hash`
/// 会把"空串 != 持久化 hash"判成 `RULES_MISMATCH`，跟改造前的语义一致（原来用
/// `unwrap_or_default()`）。`pub(crate)`：`api/git.rs` 的 git-bundle/git-base 也走这个头。
pub(crate) fn require_rules_hash(headers: &HeaderMap) -> String {
    headers.get(RULES_HASH_HEADER).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string()
}
pub async fn workspace_init(
    State(state): State<Arc<AppState>>,
    AuthedProject(project_id): AuthedProject,
    Path(project): Path<String>,
    Json(body): Json<WorkspaceInitRequestWire>,
) -> Result<Json<forge_proto::pods_cache::WorkspaceInitResponseWire>, ServiceError> {
    let identity = RequestIdentity { project_id, project, job_id: None, workspace_tag: None };
    let response = state
        .services
        .sync
        .workspace_init_full(&identity, body.base, body.pods_cache, body.plugin_runtime)
        .await?;
    Ok(Json(response))
}

pub async fn manifest_version(
    State(state): State<Arc<AppState>>,
    AuthedProject(project_id): AuthedProject,
    Path(project): Path<String>,
    headers: HeaderMap,
) -> Result<Json<ManifestVersionResponse>, ServiceError> {
    let identity = RequestIdentity { project_id, project, job_id: None, workspace_tag: None };
    let rules_hash = require_rules_hash(&headers);
    state.services.sync.manifest_version(&identity, &rules_hash).await.map(Json)
}

pub async fn get_manifest(
    State(state): State<Arc<AppState>>,
    AuthedProject(project_id): AuthedProject,
    Path(project): Path<String>,
    headers: HeaderMap,
) -> Result<Json<ManifestResponse>, ServiceError> {
    let identity = RequestIdentity { project_id, project, job_id: None, workspace_tag: None };
    let rules_hash = require_rules_hash(&headers);
    state.services.sync.manifest(&identity, &rules_hash).await.map(Json)
}

pub async fn changeset(
    State(state): State<Arc<AppState>>,
    AuthedProject(project_id): AuthedProject,
    Path(project): Path<String>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Result<Json<ChangesetResponseWire>, ServiceError> {
    let identity = RequestIdentity { project_id, project, job_id: None, workspace_tag: None };
    let rules_hash = require_rules_hash(&headers);

    // multipart：meta（JSON）part 先到，files（tar）part 随后——读 part 是 HTTP 适配职责
    // （docs/design/13-04 §7.3），service 只接收解析好的 meta + files。
    let mut meta_bytes: Option<Vec<u8>> = None;
    let mut files_bytes: Option<Vec<u8>> = None;
    while let Some(field) = multipart.next_field().await.map_err(|e| {
        ServiceError::new(StatusCode::BAD_REQUEST, "INVALID_MULTIPART", format!("解析 multipart 失败: {e}"))
    })? {
        match field.name() {
            Some("meta") => {
                let bytes = field
                    .bytes()
                    .await
                    .map_err(|e| ServiceError::new(StatusCode::BAD_REQUEST, "INVALID_MULTIPART", format!("读取 meta part 失败: {e}")))?;
                meta_bytes = Some(bytes.to_vec());
            }
            Some("files") => {
                let bytes = read_field_with_limit(field, state.services.ctx.limits.max_sync_bytes).await?;
                files_bytes = Some(bytes);
            }
            _ => {} // 未知 part 名忽略，不是这批要严格校验协议边界的地方
        }
    }
    let meta_bytes = meta_bytes.ok_or_else(|| ServiceError::new(StatusCode::BAD_REQUEST, "INVALID_BODY", "缺少 meta part"))?;
    let files_bytes = files_bytes.ok_or_else(|| ServiceError::new(StatusCode::BAD_REQUEST, "INVALID_BODY", "缺少 files part"))?;

    let meta: ChangesetMetaWire = serde_json::from_slice(&meta_bytes)
        .map_err(|e| ServiceError::new(StatusCode::BAD_REQUEST, "INVALID_BODY", format!("meta part 不符合 ChangesetMeta 协议: {e}")))?;

    state.services.sync.apply_changeset(&identity, &rules_hash, meta, files_bytes).await.map(Json)
}

/// changeset 请求体上限（docs/runner/04「尺寸限制的确切语义」）——边读 multipart part 边累加
/// 长度，超过立即中止，不等整个 part 读完再判断。读 part 是 HTTP 适配职责。
async fn read_field_with_limit(mut field: axum::extract::multipart::Field<'_>, limit: u64) -> Result<Vec<u8>, ServiceError> {
    let mut buf = Vec::new();
    while let Some(chunk) = field
        .chunk()
        .await
        .map_err(|e| ServiceError::new(StatusCode::BAD_REQUEST, "INVALID_MULTIPART", format!("读取 files part 失败: {e}")))?
    {
        if buf.len() as u64 + chunk.len() as u64 > limit {
            return Err(ServiceError::new(StatusCode::PAYLOAD_TOO_LARGE, "TOO_LARGE", format!("超过单次同步请求上限（{limit} 字节），不可重试")));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

pub async fn reserve(
    State(state): State<Arc<AppState>>,
    AuthedProject(project_id): AuthedProject,
    Path(project): Path<String>,
    Json(body): Json<ReserveRequest>,
) -> Result<Json<ReserveResponse>, ServiceError> {
    let identity = RequestIdentity { project_id, project, job_id: None, workspace_tag: None };
    state.services.sync.reserve(&identity, body).await.map(Json)
}

pub async fn full(
    State(state): State<Arc<AppState>>,
    AuthedProject(project_id): AuthedProject,
    Path(project): Path<String>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Result<Json<ChangesetResponse>, ServiceError> {
    let identity = RequestIdentity { project_id, project, job_id: None, workspace_tag: None };
    let rules_hash = require_rules_hash(&headers);

    // body 读取 + max_sync_bytes 上限是 HTTP 适配职责；is_zstd 也从 Content-Encoding 头判定。
    let raw_bytes = axum::body::to_bytes(body, state.services.ctx.limits.max_sync_bytes as usize).await.map_err(|_| {
        ServiceError::new(StatusCode::PAYLOAD_TOO_LARGE, "TOO_LARGE", format!(
            "全量 tar 压缩后超过单次同步请求上限（{} 字节）——全量 tar 是同步降级链的终点，没有下一步降级，请调大该 runner 的 `[limits] max_sync_bytes` 配置（docs/client/03「失败降级链」）",
            state.services.ctx.limits.max_sync_bytes
        ))
    })?;
    let is_zstd = headers.get(axum::http::header::CONTENT_ENCODING).and_then(|v| v.to_str().ok()).is_some_and(|v| v.eq_ignore_ascii_case("zstd"));

    state.services.sync.apply_full(&identity, &rules_hash, is_zstd, raw_bytes).await.map(Json)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use crate::api::{AppState, ProjectAuth};
    use crate::exec::new_active_jobs;
    use crate::mgr::ManagerClient;
    use crate::sync::WorkspaceStore;
    use crate::sync::workspace_meta::MAX_PENDING_SYNC_STEPS;

    /// 手写最小 USTAR tar writer——跟 `tests/integration/scenarios/fake-client-lib.mjs`
    /// 的 `buildTar`/`tarHeader` 是同一套算法（已经用系统 `tar -xvf` 反向验证过那份的产出
    /// 合法），这里是 Rust 版，保证测试构造的请求体跟真实 client 侧的产物形态一致。
    fn tar_header(name: &str, size: usize, mode: u32) -> [u8; 512] {
        let mut buf = [0u8; 512];
        let name_bytes = name.as_bytes();
        buf[0..name_bytes.len().min(100)].copy_from_slice(&name_bytes[..name_bytes.len().min(100)]);
        let mode_field = format!("{:06o} \0", mode);
        buf[100..108].copy_from_slice(mode_field.as_bytes());
        buf[108..116].copy_from_slice(b"0000000\0"); // uid：7 位八进制 + \0 = 8 字节
        buf[116..124].copy_from_slice(b"0000000\0"); // gid：同上
        let size_field = format!("{:011o} ", size);
        buf[124..136].copy_from_slice(size_field.as_bytes());
        let mtime_field = format!("{:011o} ", 0);
        buf[136..148].copy_from_slice(mtime_field.as_bytes());
        buf[148..156].copy_from_slice(b"        ");
        buf[156] = b'0';
        buf[257..263].copy_from_slice(b"ustar\0");
        buf[263..265].copy_from_slice(b"00");
        let sum: u32 = buf.iter().map(|b| *b as u32).sum();
        let checksum_field = format!("{:06o}\0 ", sum);
        buf[148..156].copy_from_slice(checksum_field.as_bytes());
        buf
    }

    fn build_tar(files: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (name, content, mode) in files {
            out.extend_from_slice(&tar_header(name, content.len(), *mode));
            out.extend_from_slice(content);
            let pad = (512 - (content.len() % 512)) % 512;
            out.extend(std::iter::repeat_n(0u8, pad));
        }
        out.extend(std::iter::repeat_n(0u8, 1024));
        out
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
    }

    /// changeset 请求的唯一构造入口——跟 `fake-client-lib.mjs::buildChangesetRequest` 同一个
    /// 理由：tar 字节序列和 `meta.upserts` 从同一个 `files` 数组、同一次遍历派生，两者的
    /// 顺序结构上不可能不一致（【硬约束 1】的测试侧落实，不是"调用方自己保证顺序对齐"）。
    fn build_changeset_body(base_version: u64, files: &[(&str, &[u8], u32)], deletes: &[&str]) -> (Vec<u8>, String) {
        let boundary = format!("----forgeTestClient{}", std::process::id());
        let tar_bytes = build_tar(files);
        let upserts: Vec<_> = files
            .iter()
            .map(|(path, content, mode)| {
                json!({ "kind": "file", "path": path, "mtimeMs": 1_700_000_000_000i64, "size": content.len(), "mode": mode, "sha256": sha256_hex(content) })
            })
            .collect();
        let meta = json!({ "baseVersion": base_version, "upserts": upserts, "deletes": deletes });
        let meta_json = serde_json::to_vec(&meta).unwrap();

        let mut body = Vec::new();
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"meta\"\r\nContent-Type: application/json\r\n\r\n").as_bytes());
        body.extend_from_slice(&meta_json);
        body.extend_from_slice(format!("\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"files\"\r\nContent-Type: application/x-tar\r\n\r\n").as_bytes());
        body.extend_from_slice(&tar_bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        (body, format!("multipart/form-data; boundary={boundary}"))
    }

    /// 假 manager：只服务 `POST /v1/auth/verify`，对任何 token 都回一个固定 projectId——
    /// 这批测的是同步端点本身，不是鉴权链路（那组测试在 `api/auth.rs`），这里只要让
    /// `AuthedProject` extractor 能通过就够了。
    fn spawn_fake_manager(project_id: &'static str) -> std::net::SocketAddr {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let listener = TcpListener::from_std(listener).unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                tokio::spawn(async move {
                    read_and_discard_request(&mut socket).await;
                    let body = json!({ "kind": "project", "role": "readonly", "projectId": project_id }).to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        addr
    }

    /// `spawn_fake_manager` 的扩展版，专供 `reserve` 测试：那组测试同时要走
    /// `AuthedProject`（打 `/v1/auth/verify`）和 `reserve` handler 本身出站的
    /// `/v1/reservations/verify`——单路径固定响应的 `spawn_fake_manager` 分不清这两条，
    /// 这里按请求行里的 path 路由，且 `/v1/reservations/verify` 的响应行为可配置
    /// （成功 / 按某个 status+code 拒绝，覆盖"原样透传"要测的两个方向）。
    #[derive(Clone)]
    enum ReservationVerify {
        Accept,
        Reject { status: u16, code: &'static str, message: &'static str },
    }

    fn spawn_fake_manager_with_reservation(project_id: &'static str, behavior: ReservationVerify) -> std::net::SocketAddr {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let listener = TcpListener::from_std(listener).unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                let behavior = behavior.clone();
                tokio::spawn(async move {
                    let path = read_request_path_and_discard(&mut socket).await;
                    let (status, body): (u16, String) = if path.starts_with("/v1/auth/verify") {
                        (200, json!({ "kind": "project", "role": "readonly", "projectId": project_id }).to_string())
                    } else if path.starts_with("/v1/reservations/verify") {
                        match behavior {
                            ReservationVerify::Accept => (200, json!({ "ok": true, "projectId": "prj_synctest0000001", "project": PROJECT }).to_string()),
                            ReservationVerify::Reject { status, code, message } => {
                                (status, json!({ "code": code, "error": message }).to_string())
                            }
                        }
                    } else {
                        (404, json!({ "code": "UNKNOWN_ROUTE", "error": format!("fake manager 未实现该路径: {path}") }).to_string())
                    };
                    let reason = match status {
                        200 => "OK",
                        400 => "Bad Request",
                        401 => "Unauthorized",
                        404 => "Not Found",
                        409 => "Conflict",
                        422 => "Unprocessable Entity",
                        _ => "Error",
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        addr
    }

    /// 跟 `read_and_discard_request` 几乎一样，多返回一个从请求行解析出的 path——
    /// `spawn_fake_manager_with_reservation` 靠它路由到不同的假响应。
    async fn read_request_path_and_discard(socket: &mut TcpStream) -> String {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        let headers_end = loop {
            let n = socket.read(&mut chunk).await.expect("读取请求失败");
            assert!(n > 0);
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let header_text = String::from_utf8_lossy(&buf[..headers_end]).to_string();
        let path = header_text.lines().next().and_then(|line| line.split_whitespace().nth(1)).unwrap_or("/").to_string();
        let content_length: usize = header_text
            .lines()
            .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().to_string()))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut body_read = buf.len() - headers_end;
        while body_read < content_length {
            let n = socket.read(&mut chunk).await.expect("读取请求体失败");
            assert!(n > 0);
            body_read += n;
        }
        path
    }

    async fn read_and_discard_request(socket: &mut TcpStream) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        let headers_end = loop {
            let n = socket.read(&mut chunk).await.expect("读取请求失败");
            assert!(n > 0);
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let header_text = String::from_utf8_lossy(&buf[..headers_end]).to_string();
        let content_length: usize = header_text
            .lines()
            .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().to_string()))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut body_read = buf.len() - headers_end;
        while body_read < content_length {
            let n = socket.read(&mut chunk).await.expect("读取请求体失败");
            assert!(n > 0);
            body_read += n;
        }
    }

    struct TestServer {
        base_url: String,
        client: reqwest::Client,
        workspace_root: std::path::PathBuf,
        /// 【build_locked 回归测试用】拿到跟真实入站请求处理共享的同一个 `WorkspaceStore`——
        /// 只有这样才能在测试里模拟"领活循环已经 `lock_for_build()`"，再验证真实 HTTP
        /// changeset 请求确实被 409 WORKSPACE_LOCKED 挡住，见下面
        /// `changeset_is_blocked_by_workspace_locked_while_a_build_holds_the_guard`。
        state: Arc<AppState>,
        _handle: tokio::task::JoinHandle<()>,
    }

    async fn spawn_test_server() -> TestServer {
        spawn_test_server_with_manager_addr(spawn_fake_manager("prj_synctest0000001")).await
    }

    /// `reserve` 测试专用：跟 `spawn_test_server` 共享全部装配逻辑，只是假 manager 换成
    /// 能路由 `/v1/reservations/verify` 的那个（见 `spawn_fake_manager_with_reservation`
    /// 的文档注释）。
    async fn spawn_test_server_with_reservation_manager(behavior: ReservationVerify) -> TestServer {
        spawn_test_server_with_manager_addr(spawn_fake_manager_with_reservation("prj_synctest0000001", behavior)).await
    }

    /// 尺寸限制相关的测试专用：把 `max_sync_bytes` 调到一个小得多的值，这样"超限"能用几 KB
    /// 的请求体触发，不用真的构造 2GiB——被测的是"限制生效时走哪条错误路径"，不是"限制的
    /// 具体数值"，用小值不削弱这条性质。
    async fn spawn_test_server_with_max_sync_bytes(max_sync_bytes: u64) -> TestServer {
        spawn_test_server_inner(spawn_fake_manager("prj_synctest0000001"), max_sync_bytes).await
    }

    async fn spawn_test_server_with_manager_addr(manager_addr: std::net::SocketAddr) -> TestServer {
        spawn_test_server_inner(manager_addr, 2 * 1024 * 1024 * 1024).await
    }

    async fn spawn_test_server_inner(manager_addr: std::net::SocketAddr, max_sync_bytes: u64) -> TestServer {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, AtomicOrdering::SeqCst);
        let workspace_root = std::env::temp_dir().join(format!("forge-runner-test-sync-{}-{id}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&workspace_root).await;
        tokio::fs::create_dir_all(&workspace_root).await.unwrap();

        let mgr = Arc::new(ManagerClient::new(format!("http://{manager_addr}")));
        let runner_token = Arc::new("test-runner-token".to_string());
        let state = Arc::new(AppState {
            runner_id: "run_synctest0000000".to_string(),
            epoch: 1,
            max_concurrent: 1,
            active_jobs: new_active_jobs(),
            workspace_root: workspace_root.clone(),
            manager_reachable: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            project_auth: ProjectAuth::new(mgr.clone(), runner_token.clone()),
            services: Arc::new(crate::services::Services::new(Arc::new(crate::services::ServiceContext {
                runner_id: "run_synctest0000000".to_string(),
                workspace_store: Arc::new(WorkspaceStore::new(workspace_root.clone())),
                git_repos: Arc::new(crate::gitbase::GitRepoStore::new(workspace_root.clone())),
                mgr,
                runner_token,
                log_dir: workspace_root.join("logs"),
                log_broadcast: Arc::new(crate::exec::logs::LogBroadcastRegistry::new()),
                    owner: crate::ownership::WorkspaceOwner::default(),
                limits: crate::services::ServiceLimits {
                    max_sync_bytes,
                    max_entries: 200_000,
                    max_expanded_bytes: 8 * 1024 * 1024 * 1024,
                },
                artifact_codec: Arc::new(crate::exec::artifact_codec::ArtifactCodec::with_defaults(&workspace_root)),
            }))),
        sessions: None,
        debug_endpoints: false,
        });

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let app = crate::api::build_router(state.clone());
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        TestServer { base_url: format!("http://{addr}"), client: reqwest::Client::new(), workspace_root, state, _handle: handle }
    }

    const PROJECT_TOKEN: &str = "fgp_test-project-token";
    const PROJECT: &str = "sync-test-proj";

    /// 【门禁四轮复核，反证测试】`GET /debug/network` 默认关闭（`debug_endpoints=false`）
    /// 必须 404——这个端点暴露活跃 session 的 client EndpointId（稳定身份）/jobId/对端真实
    /// IP，而 runner 默认绑 0.0.0.0:7979，若默认开放，任何能碰到 runner 端口的人都能枚举
    /// 这些敏感身份。测试锁死「默认 404」这条安全边界。
    #[tokio::test]
    async fn debug_network_returns_404_by_default() {
        let server = spawn_test_server().await;
        let resp = server
            .client
            .get(format!("{}/debug/network", server.base_url))
            .send()
            .await
            .expect("发 GET /debug/network 失败");
        assert_eq!(
            resp.status(),
            404,
            "debug_endpoints 默认 false 时 /debug/network 必须 404，不能暴露 session paths 真值"
        );
    }

    #[tokio::test]
    async fn happy_path_workspace_init_then_changeset_lands_real_bytes_on_disk() {
        let server = spawn_test_server().await;

        // ① workspace-init：首次调用应该 rebuilt=true，manifestVersion=1（空 src/ walk 出的
        // 空 manifest，version 从 0 起步 +1）。
        let exclude = vec![".git/".to_string(), "**/build/".to_string()];
        let mut sorted = exclude.clone();
        sorted.sort();
        let rules_hash = {
            use sha2::{Digest, Sha256};
            let canonical = json!({ "exclude": sorted });
            let digest = Sha256::digest(serde_json::to_vec(&canonical).unwrap());
            format!("sha256:{}", digest.iter().map(|b| format!("{b:02x}")).collect::<String>())
        };

        let init_resp = server
            .client
            .put(format!("{}/v1/sync/{PROJECT}/workspace-init", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "syncRules": { "exclude": exclude }, "syncRulesHash": rules_hash }))
            .send()
            .await
            .unwrap();
        assert_eq!(init_resp.status(), 200);
        let init_body: serde_json::Value = init_resp.json().await.unwrap();
        assert_eq!(init_body["rebuilt"], true);
        assert_eq!(init_body["manifestVersion"], 1);

        // ② 幂等：同样的规则再调一次，rebuilt 应该是 false，version 不变。
        let init_resp2 = server
            .client
            .put(format!("{}/v1/sync/{PROJECT}/workspace-init", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "syncRules": { "exclude": exclude }, "syncRulesHash": rules_hash }))
            .send()
            .await
            .unwrap();
        let init_body2: serde_json::Value = init_resp2.json().await.unwrap();
        assert_eq!(init_body2["rebuilt"], false);
        assert_eq!(init_body2["manifestVersion"], 1);

        // ③ manifest/version 应该跟 workspace-init 报的一致。
        let version_resp = server
            .client
            .get(format!("{}/v1/sync/{PROJECT}/manifest/version", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .send()
            .await
            .unwrap();
        assert_eq!(version_resp.status(), 200);
        let version_body: serde_json::Value = version_resp.json().await.unwrap();
        assert_eq!(version_body["manifestVersion"], 1);

        // ④ changeset：推一个 gradlew（可执行位）+ 一个普通文件——【强核验】用调用方自己的
        // 已知内容对比磁盘真实字节，不信响应体（跟 fake-client-verify.mjs 的核验哲学一致）。
        let gradlew_content = b"#!/bin/sh\necho hi\n".as_slice();
        let readme_content = b"hello world".as_slice();
        let (body, content_type) =
            build_changeset_body(1, &[("gradlew", gradlew_content, 0o755), ("README.md", readme_content, 0o644)], &[]);

        let changeset_resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/changeset", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", content_type)
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(changeset_resp.status(), 200, "changeset 应该成功: {:?}", changeset_resp.text().await);

        // 【强核验】直接读磁盘字节，不经过 runner 的任何自述。
        let src = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT).join("src");
        let disk_gradlew = tokio::fs::read(src.join("gradlew")).await.expect("gradlew 应该已经落盘");
        assert_eq!(disk_gradlew, gradlew_content);
        let disk_readme = tokio::fs::read(src.join("README.md")).await.expect("README.md 应该已经落盘");
        assert_eq!(disk_readme, readme_content);

        // mode 必须真的生效——docs/runner/01「★ B7-a」不是只进 manifest，落盘后要能通过
        // 系统调用读出可执行位（这条测试才是"chmod +x 不参与判定会导致 Permission denied"
        // 那句话字面意义上的反例）。
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = tokio::fs::metadata(src.join("gradlew")).await.unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755, "gradlew 的可执行位必须落盘生效");
        }

        // manifest.json 必须最后写、且真的写了——直接读磁盘上的 manifest.json，不经过
        // GET /manifest 端点（那条路径本身也要测，但这里要证明的是"落盘的东西"，不是
        // "response 里报的东西"，两者理论上应该一致但要分开验证）。
        let manifest_path = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT).join("manifest.json");
        let manifest_json: serde_json::Value = serde_json::from_slice(&tokio::fs::read(manifest_path).await.unwrap()).unwrap();
        assert_eq!(manifest_json["version"], 2);
        assert_eq!(manifest_json["entries"]["gradlew"]["mode"], 0o755);
        assert_eq!(manifest_json["entries"]["gradlew"]["sha256"], sha256_hex(gradlew_content));

        // ⑤ GET /manifest：wire 响应形态（数组，camelCase，无 sha256）跟磁盘形态不同，
        // 这里验证转换本身没有出错——两个文件都要出现，字段值要跟磁盘记录一致。
        let manifest_resp = server
            .client
            .get(format!("{}/v1/sync/{PROJECT}/manifest", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .send()
            .await
            .unwrap();
        let manifest_body: serde_json::Value = manifest_resp.json().await.unwrap();
        assert_eq!(manifest_body["manifestVersion"], 2);
        let entries = manifest_body["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().any(|e| e["path"] == "gradlew" && e["mode"] == 0o755));
    }

    /// 【§㊸】`ChangesetMetaUpsertsItem` 是 `#[serde(tag = "kind")]` 判别式枚举——这条测试在
    /// 同一个请求里混一条 `kind:"file"` 和一条 `kind:"symlink"`，证明 `api/sync.rs` 的 HTTP
    /// multipart 入口真的按 `kind` 分别处理两个变体，不是"反正都当 file 处理"这种偷懒实现能
    /// 蒙混过关的：symlink 若被误判成 file，会缺 File 必需的 mode/sha256、tar 里也没有它的
    /// 内容，在这条测试里当场露馅。直接读磁盘核验（file 落盘内容一致、symlink 真的是符号
    /// 链接指向正确目标），不是靠响应码推断。
    #[tokio::test]
    async fn changeset_discriminates_file_and_symlink_upserts_and_lands_real_bytes_on_disk() {
        let server = spawn_test_server().await;
        let exclude: Vec<String> = vec![];
        let rules_hash = {
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(serde_json::to_vec(&json!({ "exclude": exclude })).unwrap());
            format!("sha256:{}", digest.iter().map(|b| format!("{b:02x}")).collect::<String>())
        };
        server
            .client
            .put(format!("{}/v1/sync/{PROJECT}/workspace-init", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "syncRules": { "exclude": exclude }, "syncRulesHash": rules_hash }))
            .send()
            .await
            .unwrap();

        let file_content = b"plain file content".as_slice();
        let tar_bytes = build_tar(&[("plain.txt", file_content, 0o644)]);
        // plain.txt：kind:"file"。link.txt：kind:"symlink"，同一个请求里混着，逼实现必须
        // 按 kind 分别处理，不能用"反正都当 file"蒙混过关。
        let meta = json!({
            "baseVersion": 1,
            "upserts": [
                { "kind": "file", "path": "plain.txt", "mtimeMs": 1_700_000_000_000i64, "size": file_content.len(), "mode": 0o644, "sha256": sha256_hex(file_content) },
                { "kind": "symlink", "path": "link.txt", "linkTarget": "plain.txt" },
            ],
            "deletes": []
        });
        let boundary = "----forgeKindDiscriminationTest";
        let mut body = Vec::new();
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"meta\"\r\nContent-Type: application/json\r\n\r\n").as_bytes());
        body.extend_from_slice(&serde_json::to_vec(&meta).unwrap());
        body.extend_from_slice(format!("\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"files\"\r\nContent-Type: application/x-tar\r\n\r\n").as_bytes());
        body.extend_from_slice(&tar_bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/changeset", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "file/symlink 混合 upserts 应该被正确接受: {:?}", resp.text().await);

        let src = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT).join("src");
        let disk_content = tokio::fs::read(src.join("plain.txt")).await.expect("plain.txt 应该已经落盘（按 file 处理）");
        assert_eq!(disk_content, file_content);

        // symlink 必须真的是符号链接，不是被误判成 file 之后写出的普通文件——这正是【§㊸】
        // 要防的那个偷懒实现的可观测差异。
        let link_meta = tokio::fs::symlink_metadata(src.join("link.txt")).await.expect("link.txt 应该已经落盘");
        assert!(link_meta.file_type().is_symlink(), "link.txt 应该是符号链接，不是被误判成 file 的普通文件");
        let link_target = tokio::fs::read_link(src.join("link.txt")).await.unwrap();
        assert_eq!(link_target, std::path::Path::new("plain.txt"));

        let manifest_path = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT).join("manifest.json");
        let manifest_json: serde_json::Value = serde_json::from_slice(&tokio::fs::read(manifest_path).await.unwrap()).unwrap();
        assert_eq!(manifest_json["entries"]["plain.txt"]["mode"], 0o644);
        assert_eq!(manifest_json["entries"]["plain.txt"]["sha256"], sha256_hex(file_content));
        assert_eq!(manifest_json["entries"]["link.txt"]["link_target"], "plain.txt");
    }

    /// 【硬约束 1 的反面验证】tar 内容跟 meta 顺序错位（这里故意手写一个 tar，让第一个
    /// entry 的内容跟 meta.upserts[0] 声明的 sha256 对不上），必须被 HASH_MISMATCH 挡住，
    /// 且 **manifest 不能推进版本、文件不能落进 src/**——错位的写入不能是"部分生效"的。
    /// 【真实部署时发现的 bug 的回归测试】此前 `build_router` 没挂 `DefaultBodyLimit`，
    /// axum 的**默认 2MB** 上限对所有同步端点生效，`[limits] max_sync_bytes = "2GiB"` 形同
    /// 虚设——真实工程（587MB 首同步）根本传不上来，而且报的是 `400 INVALID_MULTIPART`
    /// （"multipart 格式不对"）而不是 413，把排查方向带到 client 侧的 multipart 拼装上去。
    ///
    /// 这条测试推一个**超过 2MB、但远小于 `max_sync_bytes`** 的 changeset：修复前它会被
    /// 框架层砍掉拿到 400，修复后应该正常落盘。用 3MB 是因为这正是当初做对照实验时失败的
    /// 那个尺寸（2KB 通过 / 1MB 通过 / 3MB 失败），把那次实验固定成测试。
    #[tokio::test]
    async fn changeset_larger_than_axum_default_body_limit_is_accepted_and_lands_on_disk() {
        let server = spawn_test_server().await;
        let exclude: Vec<String> = vec![];
        let rules_hash = {
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(serde_json::to_vec(&json!({ "exclude": exclude })).unwrap());
            format!("sha256:{}", digest.iter().map(|b| format!("{b:02x}")).collect::<String>())
        };
        server
            .client
            .put(format!("{}/v1/sync/{PROJECT}/workspace-init", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "syncRules": { "exclude": exclude }, "syncRulesHash": rules_hash }))
            .send()
            .await
            .unwrap();

        // 3MB 的内容——超过 axum 默认的 2MB，远低于测试 server 的 max_sync_bytes（2GiB）。
        let big_content = vec![b'x'; 3 * 1024 * 1024];
        let tar_bytes = build_tar(&[("big.bin", &big_content, 0o644)]);
        let meta = json!({
            "baseVersion": 1,
            "upserts": [{
                "kind": "file",
                "path": "big.bin",
                "mtimeMs": 1_700_000_000_000i64,
                "size": big_content.len(),
                "mode": 0o644,
                "sha256": sha256_hex(&big_content),
            }],
            "deletes": []
        });
        let boundary = "----forgeBigBodyTest";
        let mut body = Vec::new();
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"meta\"\r\nContent-Type: application/json\r\n\r\n").as_bytes());
        body.extend_from_slice(&serde_json::to_vec(&meta).unwrap());
        body.extend_from_slice(format!("\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"files\"\r\nContent-Type: application/x-tar\r\n\r\n").as_bytes());
        body.extend_from_slice(&tar_bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/changeset", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "超过 axum 默认 2MB 但未超 max_sync_bytes 的 changeset 应该被正常接受");

        // 不只看状态码——真的落盘了才算数。
        let landed = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT).join("src/big.bin");
        assert_eq!(tokio::fs::read(&landed).await.unwrap(), big_content, "3MB 文件应该字节级完整落盘");
    }

    /// 跟上一条对称：真正超过 `max_sync_bytes` 时**必须**走 application 层那条结构化错误
    /// 路径（413 + `{"error":…,"code":"TOO_LARGE"}`），不能退化成 axum 的裸 413 纯文本。
    ///
    /// 这条测试锁的是修复的设计意图本身：`DefaultBodyLimit` 被刻意设成 `max_sync_bytes` 的
    /// 两倍当兜底，就是为了让 application 层的判据**先**命中。如果哪天有人"顺手"把兜底值
    /// 改成等于 `max_sync_bytes`，用户看到的就会变成一个没有 `code` 字段的纯文本 413——
    /// 状态码看起来对了，格式却跟本项目其它错误响应不一致，这条测试会失败。
    #[tokio::test]
    async fn oversized_changeset_is_rejected_by_application_layer_with_structured_too_large_json() {
        // max_sync_bytes 调到 64KB，用一个 256KB 的 files part 触发超限。
        let server = spawn_test_server_with_max_sync_bytes(64 * 1024).await;
        let exclude: Vec<String> = vec![];
        let rules_hash = {
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(serde_json::to_vec(&json!({ "exclude": exclude })).unwrap());
            format!("sha256:{}", digest.iter().map(|b| format!("{b:02x}")).collect::<String>())
        };
        server
            .client
            .put(format!("{}/v1/sync/{PROJECT}/workspace-init", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "syncRules": { "exclude": exclude }, "syncRulesHash": rules_hash }))
            .send()
            .await
            .unwrap();

        let big_content = vec![b'y'; 256 * 1024];
        let tar_bytes = build_tar(&[("too-big.bin", &big_content, 0o644)]);
        let meta = json!({
            "baseVersion": 1,
            "upserts": [{
                "path": "too-big.bin",
                "mtimeMs": 1_700_000_000_000i64,
                "size": big_content.len(),
                "mode": 0o644,
                "sha256": sha256_hex(&big_content),
            }],
            "deletes": []
        });
        let boundary = "----forgeTooLargeTest";
        let mut body = Vec::new();
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"meta\"\r\nContent-Type: application/json\r\n\r\n").as_bytes());
        body.extend_from_slice(&serde_json::to_vec(&meta).unwrap());
        body.extend_from_slice(format!("\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"files\"\r\nContent-Type: application/x-tar\r\n\r\n").as_bytes());
        body.extend_from_slice(&tar_bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/changeset", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
            .body(body)
            .send()
            .await
            .unwrap();

        assert_eq!(resp.status(), 413, "超过 max_sync_bytes 应该是 413，不是 400");
        // 关键断言：响应体必须是本项目统一的结构化 JSON，不是 axum 的裸文本 413。
        let json_body: serde_json::Value = resp.json().await.expect("413 响应体必须是 JSON（axum 的裸 413 是纯文本，parse 会失败）");
        assert_eq!(json_body["code"], "TOO_LARGE", "必须带本项目统一的 code 字段: {json_body}");
        assert!(json_body["error"].is_string(), "必须带可读的 error 文案: {json_body}");
    }

    /// #96 的落点测试：full 是降级链终点（docs/client/03「失败降级链」），撞上 `max_sync_bytes`
    /// 时返回的 `TOO_LARGE` 文案必须显式指出唯一脱困动作（调大 `[limits] max_sync_bytes`），
    /// 而不是一句"不可重试"让操作者不知道还能做什么。这条同时锁住"full 的 max_sync_bytes 判据
    /// 走的是 `axum::body::to_bytes` 这条独立路径"——跟 changeset 的 `read_field_with_limit`
    /// 是两处代码，不能只靠 changeset 那条测试间接覆盖 full 的 413 路径。
    #[tokio::test]
    async fn oversized_full_is_rejected_with_actionable_too_large_hinting_config_remedy() {
        let server = spawn_test_server_with_max_sync_bytes(64 * 1024).await;
        let rules_hash = init_workspace_for_full(&server).await;

        let big_content = vec![b'z'; 256 * 1024];
        let tar_bytes = build_tar(&[("too-big.bin", &big_content, 0o644)]);

        let resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/full", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", "application/x-tar")
            .body(tar_bytes)
            .send()
            .await
            .unwrap();

        assert_eq!(resp.status(), 413, "full 压缩后 body 超过 max_sync_bytes 应该是 413");
        let json_body: serde_json::Value = resp.json().await.expect("413 响应体必须是结构化 JSON（裸 413 是纯文本，parse 会失败）");
        assert_eq!(json_body["code"], "TOO_LARGE", "{json_body}");
        let error = json_body["error"].as_str().expect("error 必须是字符串");
        assert!(error.contains("max_sync_bytes"), "文案必须指出可调的配置项，实际: {error}");
        assert!(error.contains("降级链的终点"), "文案必须说明这是降级链终点、没有下一步，实际: {error}");
    }

    #[tokio::test]
    async fn changeset_rejects_when_content_does_not_match_declared_sha256() {
        let server = spawn_test_server().await;
        let exclude: Vec<String> = vec![];
        let rules_hash = {
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(serde_json::to_vec(&json!({ "exclude": exclude })).unwrap());
            format!("sha256:{}", digest.iter().map(|b| format!("{b:02x}")).collect::<String>())
        };
        server
            .client
            .put(format!("{}/v1/sync/{PROJECT}/workspace-init", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "syncRules": { "exclude": exclude }, "syncRulesHash": rules_hash }))
            .send()
            .await
            .unwrap();

        // 手工构造：tar 里的实际内容是 "actual content"，但 meta 里声明的 sha256 是
        // "declared content" 的哈希——制造一次真实的错位，不是走 build_changeset_body
        // 的正常路径（那条路径结构上不可能错位，见其文档注释）。
        let tar_bytes = build_tar(&[("mismatch.txt", b"actual content", 0o644)]);
        let wrong_sha = sha256_hex(b"declared content");
        let meta = json!({
            "baseVersion": 1,
            "upserts": [{ "kind": "file", "path": "mismatch.txt", "mtimeMs": 1_700_000_000_000i64, "size": 14, "mode": 0o644, "sha256": wrong_sha }],
            "deletes": []
        });
        let boundary = "----forgeMismatchTest";
        let mut body = Vec::new();
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"meta\"\r\nContent-Type: application/json\r\n\r\n").as_bytes());
        body.extend_from_slice(&serde_json::to_vec(&meta).unwrap());
        body.extend_from_slice(format!("\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"files\"\r\nContent-Type: application/x-tar\r\n\r\n").as_bytes());
        body.extend_from_slice(&tar_bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/changeset", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 422);
        let json_body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(json_body["code"], "HASH_MISMATCH");

        // 崩溃安全性质的静态验证：这次失败之后，src/ 里不应该出现这个文件，manifest 版本
        // 也不应该推进——staging 校验没通过，②③两步（rename、写 manifest）都不该发生。
        let src = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT).join("src");
        assert!(!src.join("mismatch.txt").exists(), "校验失败的文件不应该出现在 src/ 里");
        let manifest_path = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT).join("manifest.json");
        let manifest_json: serde_json::Value = serde_json::from_slice(&tokio::fs::read(manifest_path).await.unwrap()).unwrap();
        assert_eq!(manifest_json["version"], 1, "校验失败不应该推进 manifest 版本");
    }

    /// 【硬约束 1 的多文件版反面验证】两个文件各自的声明 sha256 都是"某个真实存在的文件"
    /// 的哈希，但 tar 里两段内容的顺序被故意交换——如果实现退化回按位置以外的方式配对（或
    /// 用了本文件曾经踩过的 collect-then-zip 坑），两个文件各自看都不是"随机垃圾"，容易被
    /// 误判成"凑巧碰撞导致 mismatch"；这里专门验证的是"顺序错位"这个具体场景，跟上面
    /// 单文件内容不匹配的测试是两回事：单文件测试证明"内容对不上会被挡住"，这个测试证明
    /// "顺序对不上（哪怕每段内容单独看都合法）也会被挡住，不会被错误地配对进另一个文件"。
    #[tokio::test]
    async fn changeset_rejects_when_tar_entry_order_is_swapped_relative_to_upserts() {
        let server = spawn_test_server().await;
        let exclude: Vec<String> = vec![];
        let rules_hash = {
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(serde_json::to_vec(&json!({ "exclude": exclude })).unwrap());
            format!("sha256:{}", digest.iter().map(|b| format!("{b:02x}")).collect::<String>())
        };
        server
            .client
            .put(format!("{}/v1/sync/{PROJECT}/workspace-init", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "syncRules": { "exclude": exclude }, "syncRulesHash": rules_hash }))
            .send()
            .await
            .unwrap();

        let content_a = b"content of a.txt".as_slice();
        let content_b = b"content of b.txt, a different length".as_slice();
        // meta.upserts 按 a、b 正常顺序声明各自真实的 sha256；但 tar 里的字节顺序是 b、a——
        // 制造"每一段内容单独看都是某个合法文件的真实内容，只是配对错位"的场景。
        let tar_bytes = build_tar(&[("b.txt", content_b, 0o644), ("a.txt", content_a, 0o644)]);
        let meta = json!({
            "baseVersion": 1,
            "upserts": [
                { "kind": "file", "path": "a.txt", "mtimeMs": 1_700_000_000_000i64, "size": content_a.len(), "mode": 0o644, "sha256": sha256_hex(content_a) },
                { "kind": "file", "path": "b.txt", "mtimeMs": 1_700_000_000_000i64, "size": content_b.len(), "mode": 0o644, "sha256": sha256_hex(content_b) },
            ],
            "deletes": []
        });
        let boundary = "----forgeSwapTest";
        let mut body = Vec::new();
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"meta\"\r\nContent-Type: application/json\r\n\r\n").as_bytes());
        body.extend_from_slice(&serde_json::to_vec(&meta).unwrap());
        body.extend_from_slice(format!("\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"files\"\r\nContent-Type: application/x-tar\r\n\r\n").as_bytes());
        body.extend_from_slice(&tar_bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/changeset", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 422);
        let json_body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(json_body["code"], "HASH_MISMATCH");
        // 两个位置都错位了，两个 path 都应该出现在 mismatch 列表里。
        let paths = json_body["paths"].as_array().unwrap();
        assert!(paths.iter().any(|p| p == "a.txt"));
        assert!(paths.iter().any(|p| p == "b.txt"));

        let src = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT).join("src");
        assert!(!src.join("a.txt").exists());
        assert!(!src.join("b.txt").exists());
        let manifest_path = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT).join("manifest.json");
        let manifest_json: serde_json::Value = serde_json::from_slice(&tokio::fs::read(manifest_path).await.unwrap()).unwrap();
        assert_eq!(manifest_json["version"], 1, "顺序错位不应该推进 manifest 版本");
    }

    /// 【prune_empty_dirs 的实际覆盖】docs/runner/04「prune_empty_dirs(ws.src(), &meta.deletes)
    /// （尽力而为）」——这个函数此前只有实现，没有专门的测试打到它：删除子目录下唯一的文件后，
    /// 现在空出来的目录链必须被清理掉，不能留下空目录一直堆积。
    #[tokio::test]
    async fn changeset_deletes_last_file_in_subdirectory_prunes_now_empty_directory() {
        let server = spawn_test_server().await;
        let exclude: Vec<String> = vec![];
        let rules_hash = {
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(serde_json::to_vec(&json!({ "exclude": exclude })).unwrap());
            format!("sha256:{}", digest.iter().map(|b| format!("{b:02x}")).collect::<String>())
        };
        server
            .client
            .put(format!("{}/v1/sync/{PROJECT}/workspace-init", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "syncRules": { "exclude": exclude }, "syncRulesHash": rules_hash }))
            .send()
            .await
            .unwrap();

        // ① 先落一个深两层目录下的文件，同目录再放一个"陪跑"文件在浅一层，用来确认剪枝
        // 只会往上删到"仍非空"的那一级为止，不会误删还有别的文件占用的目录。
        let (body, content_type) = build_changeset_body(
            1,
            &[("sub/dir/only.txt", b"only file in this dir".as_slice(), 0o644), ("sub/sibling.txt", b"still here".as_slice(), 0o644)],
            &[],
        );
        let resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/changeset", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", content_type)
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "第一次 changeset 应该成功: {:?}", resp.text().await);

        let src = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT).join("src");
        assert!(src.join("sub/dir/only.txt").exists());

        // ② 删掉 sub/dir/only.txt——sub/dir/ 应该被剪掉，但 sub/ 因为还有 sibling.txt
        // 在，不应该被删。
        let (body2, content_type2) = build_changeset_body(2, &[], &["sub/dir/only.txt"]);
        let resp2 = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/changeset", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", content_type2)
            .body(body2)
            .send()
            .await
            .unwrap();
        assert_eq!(resp2.status(), 200, "第二次 changeset 应该成功: {:?}", resp2.text().await);

        assert!(!src.join("sub/dir/only.txt").exists(), "文件本身应该被删掉");
        assert!(!src.join("sub/dir").exists(), "sub/dir 应该被剪枝——它删完文件后已经空了");
        assert!(src.join("sub").exists(), "sub 不应该被删——sibling.txt 还在里面");
        assert!(src.join("sub/sibling.txt").exists());
    }

    #[tokio::test]
    async fn changeset_rejects_unsafe_mode_with_setuid_bit() {
        let server = spawn_test_server().await;
        let exclude: Vec<String> = vec![];
        let rules_hash = {
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(serde_json::to_vec(&json!({ "exclude": exclude })).unwrap());
            format!("sha256:{}", digest.iter().map(|b| format!("{b:02x}")).collect::<String>())
        };
        server
            .client
            .put(format!("{}/v1/sync/{PROJECT}/workspace-init", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "syncRules": { "exclude": exclude }, "syncRulesHash": rules_hash }))
            .send()
            .await
            .unwrap();

        // 0o4755 = setuid + rwxr-xr-x——docs/runner/01「拒绝 setuid/setgid/sticky」的字面测试。
        let (body, content_type) = build_changeset_body(1, &[("evil", b"x", 0o4755)], &[]);
        let resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/changeset", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", content_type)
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 422);
        let json_body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(json_body["code"], "UNSAFE_MODE");
    }

    #[tokio::test]
    async fn changeset_rejects_version_mismatch_and_rules_mismatch() {
        let server = spawn_test_server().await;
        let exclude: Vec<String> = vec![];
        let rules_hash = {
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(serde_json::to_vec(&json!({ "exclude": exclude })).unwrap());
            format!("sha256:{}", digest.iter().map(|b| format!("{b:02x}")).collect::<String>())
        };
        server
            .client
            .put(format!("{}/v1/sync/{PROJECT}/workspace-init", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "syncRules": { "exclude": exclude }, "syncRulesHash": rules_hash }))
            .send()
            .await
            .unwrap();

        // 错误的 rules hash → 409 RULES_MISMATCH（不是 workspace-init，其它三个端点都要求）。
        let bad_rules_resp = server
            .client
            .get(format!("{}/v1/sync/{PROJECT}/manifest/version", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", "sha256:not-the-real-one")
            .send()
            .await
            .unwrap();
        assert_eq!(bad_rules_resp.status(), 409);
        assert_eq!(bad_rules_resp.json::<serde_json::Value>().await.unwrap()["code"], "RULES_MISMATCH");

        // 错误的 baseVersion → 409 VERSION_MISMATCH，响应附当前 manifestVersion。
        let (body, content_type) = build_changeset_body(999, &[("x.txt", b"x", 0o644)], &[]);
        let version_resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/changeset", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", content_type)
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(version_resp.status(), 409);
        let version_body: serde_json::Value = version_resp.json().await.unwrap();
        assert_eq!(version_body["code"], "VERSION_MISMATCH");
        assert_eq!(version_body["manifestVersion"], 1);
        // 409 后被拒文件不应落盘。
        let src = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT).join("src");
        assert!(tokio::fs::read(src.join("x.txt")).await.is_err(), "x.txt 不应被创建");
    }

    /// 版本推进后 stale baseVersion 提交必须拒绝且不落盘——S02 同族的版本门禁面。
    /// 流程：真实 apply 推进 V1→V2 → 以旧 V1 提交不同内容+新文件 → 409 且字节/新文件/manifest
    /// 版本均不变 → 用 V2 重试成功且字节/版本正确。不 mock apply、不手改 manifest.version。
    #[tokio::test]
    async fn changeset_stale_version_rejected_after_real_apply_no_disk_side_effects() {
        let server = spawn_test_server().await;
        let exclude: Vec<String> = vec![];
        let rules_hash = {
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(serde_json::to_vec(&json!({ "exclude": exclude })).unwrap());
            format!("sha256:{}", digest.iter().map(|b| format!("{b:02x}")).collect::<String>())
        };
        server
            .client
            .put(format!("{}/v1/sync/{PROJECT}/workspace-init", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "syncRules": { "exclude": exclude }, "syncRulesHash": rules_hash }))
            .send()
            .await
            .unwrap();

        // V1→V2：真实 apply 文件 a.txt。
        let v2_content = b"v1";
        let (body, content_type) = build_changeset_body(1, &[("a.txt", v2_content, 0o644)], &[]);
        let resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/changeset", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", content_type)
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "V1→V2 apply 应成功: {:?}", resp.text().await);

        let src = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT).join("src");
        let manifest_path = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT).join("manifest.json");
        assert_eq!(tokio::fs::read(src.join("a.txt")).await.unwrap(), v2_content);
        let manifest_v2: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(&manifest_path).await.unwrap()).unwrap();
        assert_eq!(manifest_v2["version"], 2);

        // 以旧 V1 提交不同内容 + 新文件 → 409 VERSION_MISMATCH。
        let stale_content = b"v2";
        let (body, content_type) = build_changeset_body(
            1,
            &[("a.txt", stale_content, 0o644), ("b.txt", b"new-file", 0o644)],
            &[],
        );
        let stale_resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/changeset", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", content_type)
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(stale_resp.status(), 409);
        let stale_body: serde_json::Value = stale_resp.json().await.unwrap();
        assert_eq!(stale_body["code"], "VERSION_MISMATCH");
        assert_eq!(stale_body["manifestVersion"], 2);

        // 强核验：拒绝后磁盘无副作用——a.txt 字节不变、b.txt 不存在、manifest 版本未变。
        assert_eq!(tokio::fs::read(src.join("a.txt")).await.unwrap(), v2_content);
        assert!(tokio::fs::read(src.join("b.txt")).await.is_err(), "b.txt 不应被创建");
        let manifest_after_reject: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(&manifest_path).await.unwrap()).unwrap();
        assert_eq!(manifest_after_reject["version"], 2, "拒绝后 manifest.version 不应变化");

        // V2 重试成功且字节/版本正确。
        let v3_a = b"v2";
        let v3_b = b"new-content";
        let (body, content_type) = build_changeset_body(2, &[("a.txt", v3_a, 0o644), ("b.txt", v3_b, 0o644)], &[]);
        let retry_resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/changeset", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", content_type)
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(retry_resp.status(), 200, "V2 重试应成功: {:?}", retry_resp.text().await);
        assert_eq!(tokio::fs::read(src.join("a.txt")).await.unwrap(), v3_a);
        assert_eq!(tokio::fs::read(src.join("b.txt")).await.unwrap(), v3_b);
        let manifest_v3: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(&manifest_path).await.unwrap()).unwrap();
        assert_eq!(manifest_v3["version"], 3);
    }

    #[tokio::test]
    async fn manifest_endpoints_without_workspace_init_return_no_workspace() {
        let server = spawn_test_server().await;
        let resp = server
            .client
            .get(format!("{}/v1/sync/{PROJECT}/manifest/version", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", "sha256:whatever")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);
        assert_eq!(resp.json::<serde_json::Value>().await.unwrap()["code"], "NO_WORKSPACE");
    }

    #[tokio::test]
    async fn workspace_init_rejects_path_traversal_in_project_name() {
        let server = spawn_test_server().await;
        let resp = server
            .client
            .put(format!("{}/v1/sync/..%2f..%2fetc/workspace-init", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "syncRules": { "exclude": [] }, "syncRulesHash": "sha256:whatever" }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "project 名里带路径穿越应该被拒绝: {:?}", resp.text().await);
    }

    /// `reserve` 测试共用的前置动作——workspace-init 一次，拿到 baseline `manifestVersion`
    /// （空 `src/` 首次 init 恒为 1，见 happy-path changeset 测试同样的推导）。
    async fn init_workspace_for_reserve(server: &TestServer) -> String {
        let exclude: Vec<String> = vec![];
        let rules_hash = {
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(serde_json::to_vec(&json!({ "exclude": exclude })).unwrap());
            format!("sha256:{}", digest.iter().map(|b| format!("{b:02x}")).collect::<String>())
        };
        server
            .client
            .put(format!("{}/v1/sync/{PROJECT}/workspace-init", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "syncRules": { "exclude": exclude }, "syncRulesHash": rules_hash }))
            .send()
            .await
            .unwrap();
        rules_hash
    }

    /// 【硬约束：manager 核验通过 + 本地版本一致 → 200，且真的落盘】不只信响应体——直接读
    /// `workspace.json`，证明 `reservation` 段真的写进了磁盘，不是只在响应里编了一个假象
    /// （这条正是 team-lead 反复要求的"进程自己说写了"和"磁盘上真的有"要分开验证）。
    #[tokio::test]
    async fn reserve_succeeds_when_manager_verifies_and_local_version_matches() {
        let server = spawn_test_server_with_reservation_manager(ReservationVerify::Accept).await;
        init_workspace_for_reserve(&server).await;

        let resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/reserve", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "jobId": "job_test0000000000", "jobSecret": "js_test0000000000", "manifestVersion": 1 }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "reserve 应该成功: {:?}", resp.text().await);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["manifestVersion"], 1);
        let reservation_id = body["reservationId"].as_str().expect("响应应该带 reservationId").to_string();
        assert!(reservation_id.starts_with("rsv_"), "reservationId 应该带 rsv_ 前缀: {reservation_id}");
        assert!(body["expiresAt"].as_u64().unwrap() > 0);

        // 【强核验】直接读磁盘上的 workspace.json，不信响应体。
        let ws_meta_path = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT).join("workspace.json");
        let meta: serde_json::Value = serde_json::from_slice(&tokio::fs::read(ws_meta_path).await.unwrap()).unwrap();
        assert_eq!(meta["reservation"]["reservation_id"], reservation_id);
        assert_eq!(meta["reservation"]["job_id"], "job_test0000000000");
        assert_eq!(meta["reservation"]["manifest_version"], 1);
    }

    /// 【硬约束：manager 拒绝时原样透传，不重新解释成固定几种】用一个文档里没有专门列出的
    /// 假想 code（`WRONG_STATE`，manager `handleRegisterReservation` 真实会给出的一种）验证
    /// "原样透传"不是只对 `WRONG_RUNNER`/`BAD_JOB_SECRET` 这两个文档提过的码生效——如果实现
    /// 退化成"已知几个码各写一个分支，其余归到通用码"，这里就会看到通用码而不是 WRONG_STATE。
    #[tokio::test]
    async fn reserve_passes_through_manager_rejection_status_and_code_verbatim() {
        let server = spawn_test_server_with_reservation_manager(ReservationVerify::Reject {
            status: 409,
            code: "WRONG_STATE",
            message: "job 不在 leased/syncing 状态",
        })
        .await;
        init_workspace_for_reserve(&server).await;

        let resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/reserve", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "jobId": "job_test0000000000", "jobSecret": "js_test0000000000", "manifestVersion": 1 }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 409, "应该原样透传 manager 给出的 409: {:?}", resp.text().await);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["code"], "WRONG_STATE", "应该是 manager 给的原始 code，不是被收窄成通用码");

        // 被拒绝就不该写 workspace.json（没有任何 reservation 段）。
        let ws_meta_path = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT).join("workspace.json");
        let meta: serde_json::Value = serde_json::from_slice(&tokio::fs::read(ws_meta_path).await.unwrap()).unwrap();
        assert!(meta.get("reservation").is_none(), "manager 拒绝后不应该写入 reservation");
    }

    /// 【硬约束：版本比对在 manager 核验之后，本地状态是最终决定因素】manager 核验通过，
    /// 但 client 声明的 manifestVersion 跟本地实际的对不上（比如 client 在预留期间又推了
    /// 一次同步）——必须 409 VERSION_MOVED，且响应带当前真实版本号。
    #[tokio::test]
    async fn reserve_rejects_version_moved_when_manifest_version_does_not_match() {
        let server = spawn_test_server_with_reservation_manager(ReservationVerify::Accept).await;
        init_workspace_for_reserve(&server).await; // manifestVersion 落地为 1

        let resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/reserve", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "jobId": "job_test0000000000", "jobSecret": "js_test0000000000", "manifestVersion": 99 }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 409, "{:?}", resp.text().await);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["code"], "VERSION_MOVED");
        assert_eq!(body["manifestVersion"], 1, "应该附上当前真实版本，不是 client 传的那个");
    }

    /// 【本地已有预留时，第二个 job 不能顶替/覆盖它】即便 manager 对第二次核验请求也会说
    /// "可以"（这里用 `Accept` 行为的假 manager，故意排除"manager 恰好也会拒绝"这个混淆
    /// 因素），本地已存在的 reservation 也必须挡住它——`workspace.json` 里的
    /// `reservation.job_id` 必须自始至终是第一个 job，不能被第二次请求覆盖。这不是在证明
    /// "没有打第二次网络请求"（这条测试没有断言请求次数，那需要额外的调用计数器，收益不足以
    /// 抵消复杂度），证的是这条更要紧的操作性质：**已被预留的 workspace 不能被顶替**。
    #[tokio::test]
    async fn reserve_rejects_already_reserved_without_needing_manager_to_reject() {
        let server = spawn_test_server_with_reservation_manager(ReservationVerify::Accept).await;
        init_workspace_for_reserve(&server).await;

        let first = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/reserve", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "jobId": "job_first00000000", "jobSecret": "js_test0000000000", "manifestVersion": 1 }))
            .send()
            .await
            .unwrap();
        assert_eq!(first.status(), 200, "第一次 reserve 应该成功: {:?}", first.text().await);

        let second = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/reserve", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "jobId": "job_second0000000", "jobSecret": "js_test0000000000", "manifestVersion": 1 }))
            .send()
            .await
            .unwrap();
        assert_eq!(second.status(), 409, "{:?}", second.text().await);
        let body: serde_json::Value = second.json().await.unwrap();
        assert_eq!(body["code"], "ALREADY_RESERVED");

        // 第一个 job 的 reservation 必须原样保留，没有被第二次请求碰过。
        let ws_meta_path = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT).join("workspace.json");
        let meta: serde_json::Value = serde_json::from_slice(&tokio::fs::read(ws_meta_path).await.unwrap()).unwrap();
        assert_eq!(meta["reservation"]["job_id"], "job_first00000000");
    }

    /// full 端点专用的 workspace-init 前置动作，跟 `init_workspace_for_reserve` 是同一套
    /// 逻辑但独立成一份——full 的测试要拿到 rules_hash 用来发后续请求，`init_workspace_for_
    /// reserve` 不返回它，两者用途不同没有强行合并。
    async fn init_workspace_for_full(server: &TestServer) -> String {
        let exclude: Vec<String> = vec![];
        let rules_hash = {
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(serde_json::to_vec(&json!({ "exclude": exclude })).unwrap());
            format!("sha256:{}", digest.iter().map(|b| format!("{b:02x}")).collect::<String>())
        };
        server
            .client
            .put(format!("{}/v1/sync/{PROJECT}/workspace-init", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "syncRules": { "exclude": exclude }, "syncRulesHash": rules_hash }))
            .send()
            .await
            .unwrap();
        rules_hash
    }

    /// 【硬核验：以我为准语义 + 真实落盘】full 上传后旧文件必须消失，新文件必须真的在磁盘上
    /// （不只信响应体）——跟 changeset 那条 happy-path 测试同一个核验哲学。
    #[tokio::test]
    async fn full_replaces_workspace_with_uncompressed_tar_and_lands_real_bytes_on_disk() {
        let server = spawn_test_server().await;
        let rules_hash = init_workspace_for_full(&server).await;

        // 先用 changeset 塞一个"旧"文件进去，证明 full 是覆盖语义，不是追加。
        let (body, content_type) = build_changeset_body(1, &[("stale.txt", b"old content".as_slice(), 0o644)], &[]);
        let pre_resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/changeset", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", content_type)
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(pre_resp.status(), 200, "前置 changeset 应该成功: {:?}", pre_resp.text().await);

        let gradlew_content = b"#!/bin/sh\necho hi\n".as_slice();
        let tar_bytes = build_tar(&[("gradlew", gradlew_content, 0o755), ("main/Foo.kt", b"class Foo".as_slice(), 0o644)]);

        let full_resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/full", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", "application/x-tar")
            .body(tar_bytes)
            .send()
            .await
            .unwrap();
        assert_eq!(full_resp.status(), 200, "full 应该成功: {:?}", full_resp.text().await);
        let body: serde_json::Value = full_resp.json().await.unwrap();
        assert_eq!(body["manifestVersion"], 3, "changeset 落到 2，full 重建后应该是 3");

        let src = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT).join("src");
        assert!(!src.join("stale.txt").exists(), "full 是以我为准语义，changeset 留下的旧文件必须消失");
        assert_eq!(tokio::fs::read(src.join("gradlew")).await.unwrap(), gradlew_content);
        assert_eq!(tokio::fs::read(src.join("main/Foo.kt")).await.unwrap(), b"class Foo");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = tokio::fs::metadata(src.join("gradlew")).await.unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755, "full 落盘同样要让可执行位真的生效");
        }
        assert!(!server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT).join(".incoming").exists());
        assert!(!server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT).join(".old").exists());
    }

    /// 【硬核验：zstd 端到端】client/03 默认对全量 tar 开低档 zstd——这条测试证明的不是
    /// "zstd crate 能解压"（那是 full.rs 单测已经验证过的更低层次的事），是**服务端真的按
    /// `Content-Encoding` 头选择了解压路径**：如果实现漏了这个分支、把压缩后的字节直接当
    /// 明文 tar 解析，会在 `tar::Archive::entries()` 这一步就失败，这里应该看到 500 而不是
    /// 200——用真实压缩、真实请求头、真实 HTTP 往返来验证，不只是调用内部函数。
    #[tokio::test]
    async fn full_accepts_zstd_compressed_body_and_decompresses_correctly() {
        let server = spawn_test_server().await;
        let rules_hash = init_workspace_for_full(&server).await;

        let tar_bytes = build_tar(&[("main/Foo.kt", b"class Foo via zstd".as_slice(), 0o644)]);
        let compressed = zstd::stream::encode_all(&tar_bytes[..], 3).expect("zstd 压缩失败");
        assert!(compressed.len() < tar_bytes.len(), "压缩理应变小，不然这条测试没有测到实质内容");

        let resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/full", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", "application/x-tar")
            .header("Content-Encoding", "zstd")
            .body(compressed)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "zstd 压缩体应该被正确解压并应用: {:?}", resp.text().await);

        let src = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT).join("src");
        assert_eq!(tokio::fs::read(src.join("main/Foo.kt")).await.unwrap(), b"class Foo via zstd");
    }

    /// full 也在「所有同步请求都带 X-Forge-Rules-Hash」那六个端点里（docs/runner/02:78-80）
    /// ——用一个明显算错的 hash 验证 `check_rules_hash` 真的接进了 full 的调用路径，不是
    /// 被漏掉（如果漏掉，这条请求会绕过校验直接尝试应用 tar，未必失败，那才是真正的隐患：
    /// 静默接受一个规则不匹配的全量覆盖）。
    #[tokio::test]
    async fn full_rejects_when_rules_hash_does_not_match_workspace() {
        let server = spawn_test_server().await;
        init_workspace_for_full(&server).await;

        let tar_bytes = build_tar(&[("main/Foo.kt", b"class Foo".as_slice(), 0o644)]);
        let resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/full", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", "sha256:deliberately-wrong")
            .header("Content-Type", "application/x-tar")
            .body(tar_bytes)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 409, "{:?}", resp.text().await);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["code"], "RULES_MISMATCH");

        // 拒绝之后 src/ 不该被动过——workspace-init 建的空 manifest 版本应该还是 1。
        let manifest_path = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT).join("manifest.json");
        let manifest_json: serde_json::Value = serde_json::from_slice(&tokio::fs::read(manifest_path).await.unwrap()).unwrap();
        assert_eq!(manifest_json["version"], 1, "规则校验失败不应该触发 full 的应用逻辑");
    }

    /// 【reviewer 查出的必现死锁，回归测试】一个早就过期的旧预留（`expires_at_ms` 是很久
    /// 以前）不应该挡住新的 reserve——旧写法只判断 `Some`/`None`，任何 workspace 一旦被
    /// 预留过一次就永远不能再被预留。这里直接往磁盘写一份带过期 `expires_at_ms` 的
    /// `workspace.json`（绕开 reserve 端点本身，模拟"很久之前有人 reserve 过，之后没有任何
    /// 清除机制介入"这个真实场景），再调 reserve，必须成功且用新的 reservation 覆盖旧的。
    #[tokio::test]
    async fn reserve_treats_expired_reservation_as_absent_and_allows_a_new_one() {
        let server = spawn_test_server_with_reservation_manager(ReservationVerify::Accept).await;
        init_workspace_for_reserve(&server).await;

        let ws_dir = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT);
        let mut meta = crate::sync::WorkspaceMeta::load(&ws_dir).await.expect("load 应该成功");
        meta.reservation = Some(crate::sync::Reservation {
            reservation_id: "rsv_stale00000000".to_string(),
            job_id: "job_stale00000000".to_string(),
            manifest_version: 1,
            expires_at_ms: 1, // 1970 年，早就过期
        });
        meta.store(&ws_dir, &crate::ownership::WorkspaceOwner::default()).await.expect("store 应该成功");

        let resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/reserve", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "jobId": "job_fresh00000000", "jobSecret": "js_test0000000000", "manifestVersion": 1 }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "过期的旧预留不应该挡住新 reserve: {:?}", resp.text().await);

        let ws_meta_path = ws_dir.join("workspace.json");
        let disk_meta: serde_json::Value = serde_json::from_slice(&tokio::fs::read(ws_meta_path).await.unwrap()).unwrap();
        assert_eq!(disk_meta["reservation"]["job_id"], "job_fresh00000000", "旧的过期预留应该被新的覆盖");
    }

    /// 跟上一条对称：**没过期**的预留必须继续挡住——这条测试存在的意义是防止"过期检查"被
    /// 写成"永远当没有预留"（那样上一条测试一样会通过，但正确性完全没有）。
    #[tokio::test]
    async fn reserve_still_rejects_when_existing_reservation_has_not_expired() {
        let server = spawn_test_server_with_reservation_manager(ReservationVerify::Accept).await;
        init_workspace_for_reserve(&server).await;

        let ws_dir = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT);
        let mut meta = crate::sync::WorkspaceMeta::load(&ws_dir).await.expect("load 应该成功");
        meta.reservation = Some(crate::sync::Reservation {
            reservation_id: "rsv_fresh00000000".to_string(),
            job_id: "job_fresh00000000".to_string(),
            manifest_version: 1,
            expires_at_ms: crate::exec::now_millis() as i64 + 30 * 60 * 1000, // 30 分钟后才过期
        });
        meta.store(&ws_dir, &crate::ownership::WorkspaceOwner::default()).await.expect("store 应该成功");

        let resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/reserve", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "jobId": "job_intruder00000", "jobSecret": "js_test0000000000", "manifestVersion": 1 }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 409, "{:?}", resp.text().await);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["code"], "ALREADY_RESERVED");
    }

    /// 【`check_not_locked_or_reserved` 第一次被真实写入路径触发】之前那两条 `WORKSPACE_
    /// RESERVED`/`WORKSPACE_LOCKED` 相关的检查只用人工构造的状态测过；这条走真实路径：先
    /// 调 reserve 真的成功创建一个预留，再对同一 workspace 发 changeset，必须被 409
    /// WORKSPACE_RESERVED 挡住——如果这条跟人工构造状态的测试行为不一致，说明测试构造的
    /// 状态和真实写入的状态之间有落差，那本身就是一个需要跟进的发现（team-lead 原话）。
    #[tokio::test]
    async fn changeset_after_successful_reserve_is_blocked_by_workspace_reserved() {
        let server = spawn_test_server_with_reservation_manager(ReservationVerify::Accept).await;
        let rules_hash = init_workspace_for_reserve(&server).await;

        let reserve_resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/reserve", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "jobId": "job_holder0000000", "jobSecret": "js_test0000000000", "manifestVersion": 1 }))
            .send()
            .await
            .unwrap();
        assert_eq!(reserve_resp.status(), 200, "reserve 应该先成功: {:?}", reserve_resp.text().await);

        let (body, content_type) = build_changeset_body(1, &[("Foo.kt", b"class Foo".as_slice(), 0o644)], &[]);
        let changeset_resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/changeset", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", content_type)
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(changeset_resp.status(), 409, "{:?}", changeset_resp.text().await);
        let changeset_body: serde_json::Value = changeset_resp.json().await.unwrap();
        assert_eq!(changeset_body["code"], "WORKSPACE_RESERVED");
    }

    /// 【reviewer 实测复现的真实缺口，这条测试是修复的验证核心】`build_locked` 定义了、
    /// `check_not_locked_or_reserved` 检查了，但在这条测试写之前，crate 里没有任何地方
    /// 真的把它置成 true——reviewer 的复现是起真实 manager+runner，提交一个 `sleep 60`
    /// 的真实构建，构建跑着的时候直接推一次真实 changeset：拿到的是 `200`，新文件真的
    /// 写进了那个正在被构建容器读取的源码树，没有任何拒绝。
    ///
    /// 这条测试不重新起一次真实 docker 构建（那是 QA 的黑盒/故障注入测试的职责，见
    /// `docs/testing/05-故障注入测试.md` F17），而是在 HTTP 层面精确模拟"领活循环已经
    /// 用 `Workspace::lock_for_build()` 锁住这个 workspace"这一个前提条件——直接从
    /// `TestServer` 共享的同一个 `WorkspaceStore` 里 `get_or_create` 出跟真实入站请求
    /// 处理路径完全相同的那个 `Arc<Workspace>`，这样"guard 生效"和"changeset 端点看到
    /// 的 build_locked"读的是同一份状态，不是两份各自为政的假状态。
    ///
    /// 断言分两段，对称验证"锁上时拒绝、松开后放行"，而不是只测其中一半：
    /// ① guard 存活期间 POST changeset 必须 409 WORKSPACE_LOCKED（这是 revert-then-
    ///   confirm-fail 的"fail"那一半——回退 `lock_for_build` 的 `.store(true, ...)`
    ///   重新验证过一遍，这段断言确实会失败，failure 是 `200` 而不是 `409`，跟
    ///   reviewer 的真实复现症状完全一致）；
    /// ② drop guard 后同一份 changeset 必须真的成功，且用文件内容比对确认字节真的落盘——
    ///   不止看响应码（"响应码对 ≠ 实际效果对"这条原则本身在这个 bug 上体现得最直接：
    ///   之前的响应码是"对"的 200，但底下的保护完全没生效）。
    #[tokio::test]
    async fn changeset_is_blocked_by_workspace_locked_while_a_build_holds_the_guard() {
        let server = spawn_test_server().await;
        let rules_hash = init_workspace_for_reserve(&server).await;

        let ws = server
            .state
            .services.ctx.workspace_store
            .get_or_create(crate::sync::WsKey { project_id: "prj_synctest0000001".to_string(), project: PROJECT.to_string(), workspace_tag: None })
            .await;

        let build_guard = ws.lock_for_build();

        let (body, content_type) = build_changeset_body(1, &[("Foo.kt", b"class Foo".as_slice(), 0o644)], &[]);
        let locked_resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/changeset", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", content_type)
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(locked_resp.status(), 409, "构建期间的 changeset 必须被 build_locked 拒绝: {:?}", locked_resp.text().await);
        let locked_body: serde_json::Value = locked_resp.json().await.unwrap();
        assert_eq!(locked_body["code"], "WORKSPACE_LOCKED");

        // 【强核验】确认拒绝是真拒绝——被拒绝的这次内容不应该出现在磁盘上。
        let target_file = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT).join("src/Foo.kt");
        assert!(!target_file.exists(), "被 409 拒绝的 changeset 不应该有任何字节落盘");

        drop(build_guard);

        let (body2, content_type2) = build_changeset_body(1, &[("Foo.kt", b"class Foo".as_slice(), 0o644)], &[]);
        let unlocked_resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/changeset", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", content_type2)
            .body(body2)
            .send()
            .await
            .unwrap();
        assert_eq!(unlocked_resp.status(), 200, "guard 释放后应该恢复正常，构建结束不能永久锁死这个 workspace: {:?}", unlocked_resp.text().await);

        let on_disk = tokio::fs::read(&target_file).await.expect("guard 释放后的 changeset 应该真的把文件写到磁盘上");
        assert_eq!(on_disk, b"class Foo", "落盘内容应该跟本次 changeset 推送的字节完全一致");
    }

    // `git_refs` 的 handler 实现在 `api/git.rs`，但它的 HTTP 层测试放在这里——`TestServer`/
    // `spawn_test_server`/`PROJECT_TOKEN`/`PROJECT` 这套共享测试基础设施是这个模块私有的，
    // 拆一个新文件出去复用它的成本（要么把这套基础设施提到一个新的 test-support 模块，
    // 要么复制一份）现在不划算——`git` 组只有一个端点，等它长到 git-bundle/git-base 都有了
    // 再考虑要不要抽。

    #[tokio::test]
    async fn git_refs_initializes_bare_repo_and_returns_empty_table_on_first_call() {
        let server = spawn_test_server().await;

        let resp = server
            .client
            .get(format!("{}/v1/sync/{PROJECT}/git/refs", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "{:?}", resp.text().await);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["refs"], json!({}), "首次访问的 project 应该返回空 refs 表");

        // 【强核验】bare 仓库应该真的在磁盘上被 git init --bare 出来了，不是响应体编的假象。
        let bare_dir = server.workspace_root.join("repos").join(format!("{PROJECT}.git"));
        assert!(bare_dir.join("HEAD").is_file(), "应该真的执行了 git init --bare");
    }

    #[tokio::test]
    async fn git_refs_returns_refs_from_an_existing_bare_repo() {
        let server = spawn_test_server().await;

        // 先直接用 git 命令往 bare 仓库里塞一个真实的 ref（绕开 HTTP 层，模拟"这个 project
        // 之前已经被同步过、bare 仓库里已经有内容"这个场景）——跟 `gitbase::refs` 单测同一个
        // 手法：走真实 git push，不是手写 refs 文件。
        let bare_dir = server.workspace_root.join("repos").join(format!("{PROJECT}.git"));
        crate::gitbase::run_git(&["init", "--bare", &bare_dir.display().to_string()], crate::gitbase::GIT_META_TIMEOUT).await.unwrap();
        let work = std::env::temp_dir().join(format!("forge-runner-test-git-refs-http-work-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&work);
        std::fs::create_dir_all(&work).unwrap();
        crate::gitbase::run_git_in(&work, &["init", "-q"], crate::gitbase::GIT_META_TIMEOUT).await.unwrap();
        crate::gitbase::run_git_in(&work, &["config", "user.email", "test@example.com"], crate::gitbase::GIT_META_TIMEOUT).await.unwrap();
        crate::gitbase::run_git_in(&work, &["config", "user.name", "test"], crate::gitbase::GIT_META_TIMEOUT).await.unwrap();
        std::fs::write(work.join("a.txt"), b"hello").unwrap();
        crate::gitbase::run_git_in(&work, &["add", "a.txt"], crate::gitbase::GIT_META_TIMEOUT).await.unwrap();
        crate::gitbase::run_git_in(&work, &["commit", "-q", "-m", "init"], crate::gitbase::GIT_META_TIMEOUT).await.unwrap();
        crate::gitbase::run_git_in(&work, &["push", &bare_dir.display().to_string(), "HEAD:refs/forge/prj_synctest0000001"], crate::gitbase::GIT_META_TIMEOUT).await.unwrap();

        let resp = server
            .client
            .get(format!("{}/v1/sync/{PROJECT}/git/refs", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "{:?}", resp.text().await);
        let body: serde_json::Value = resp.json().await.unwrap();
        let refs = body["refs"].as_object().unwrap();
        assert_eq!(refs.len(), 1);
        assert!(refs.contains_key("refs/forge/prj_synctest0000001"), "应该看到之前 push 进去的 ref: {refs:?}");

        let _ = std::fs::remove_dir_all(&work);
    }

    #[tokio::test]
    async fn git_refs_rejects_path_traversal_in_project_name() {
        let server = spawn_test_server().await;
        let resp = server
            .client
            .get(format!("{}/v1/sync/..%2f..%2fetc/git/refs", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "project 名里带路径穿越应该被拒绝: {:?}", resp.text().await);
    }

    /// git-bundle/git-base 的真实协议顺序里，`GET git/refs` 永远是第一步（docs/runner/04
    /// negotiation①），bare 仓库是它顺手 `git init --bare` 出来的——git-bundle/git-base
    /// 自己不负责这一步。测试这两个端点前先走一遍这个前置调用，跟真实 client 行为对齐。
    async fn init_bare_repo_via_git_refs(server: &TestServer) {
        server.client.get(format!("{}/v1/sync/{PROJECT}/git/refs", server.base_url)).bearer_auth(PROJECT_TOKEN).send().await.unwrap();
    }

    fn make_source_repo_with_commit(dir: &std::path::Path) -> String {
        std::fs::create_dir_all(dir).unwrap();
        std::process::Command::new("git").arg("-C").arg(dir).args(["init", "-q"]).status().unwrap();
        std::process::Command::new("git").arg("-C").arg(dir).args(["config", "user.email", "test@example.com"]).status().unwrap();
        std::process::Command::new("git").arg("-C").arg(dir).args(["config", "user.name", "test"]).status().unwrap();
        std::fs::write(dir.join("a.txt"), b"hello").unwrap();
        std::process::Command::new("git").arg("-C").arg(dir).args(["add", "a.txt"]).status().unwrap();
        std::process::Command::new("git").arg("-C").arg(dir).args(["commit", "-q", "-m", "init"]).status().unwrap();
        String::from_utf8(std::process::Command::new("git").arg("-C").arg(dir).args(["rev-parse", "HEAD"]).output().unwrap().stdout)
            .unwrap()
            .trim()
            .to_string()
    }

    /// 【硬核验：git-bundle 端到端】真实构造一个 bundle、通过真实 HTTP 请求推上去，直接读
    /// bare 仓库磁盘上的 ref 验证——不信响应体。
    #[tokio::test]
    async fn git_bundle_applies_and_updates_refs_forge_project_id() {
        let server = spawn_test_server().await;
        let rules_hash = init_workspace_for_full(&server).await;
        init_bare_repo_via_git_refs(&server).await;

        let src = std::env::temp_dir().join(format!("forge-runner-test-http-bundle-src-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&src);
        let head = make_source_repo_with_commit(&src);
        let bundle_path = std::env::temp_dir().join(format!("forge-runner-test-http-bundle-{}.bundle", std::process::id()));
        std::process::Command::new("git").arg("-C").arg(&src).args(["bundle", "create", &bundle_path.display().to_string(), "HEAD"]).status().unwrap();
        let bundle_bytes = std::fs::read(&bundle_path).unwrap();

        let resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/git-bundle", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", "application/octet-stream")
            .body(bundle_bytes)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "{:?}", resp.text().await);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["applied"], true);
        assert_eq!(body["tip"], head);

        let bare_dir = server.workspace_root.join("repos").join(format!("{PROJECT}.git"));
        let refs = crate::gitbase::refs::list_refs(&bare_dir, &crate::ownership::WorkspaceOwner::default()).await.unwrap();
        assert_eq!(refs.get("refs/forge/prj_synctest0000001"), Some(&head), "磁盘上的 ref 应该真的指向 bundle 的 tip");

        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_file(&bundle_path);
    }

    /// 【硬核验：git-base 端到端】workspace-init → git-bundle 推一个真实 commit → git-base
    /// 对齐到那个 commit → 直接读磁盘上的 src/ 内容 + manifest.json 验证。
    #[tokio::test]
    async fn git_base_aligns_workspace_to_commit_and_rebuilds_manifest() {
        let server = spawn_test_server().await;
        let rules_hash = init_workspace_for_full(&server).await;
        init_bare_repo_via_git_refs(&server).await;

        let src = std::env::temp_dir().join(format!("forge-runner-test-http-gitbase-src-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&src);
        let head = make_source_repo_with_commit(&src);
        let bundle_path = std::env::temp_dir().join(format!("forge-runner-test-http-gitbase-{}.bundle", std::process::id()));
        std::process::Command::new("git").arg("-C").arg(&src).args(["bundle", "create", &bundle_path.display().to_string(), "HEAD"]).status().unwrap();
        let bundle_bytes = std::fs::read(&bundle_path).unwrap();

        let bundle_resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/git-bundle", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", "application/octet-stream")
            .body(bundle_bytes)
            .send()
            .await
            .unwrap();
        assert_eq!(bundle_resp.status(), 200, "前置 git-bundle 应该成功: {:?}", bundle_resp.text().await);

        let base_resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/git-base", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .json(&json!({ "baseCommit": head }))
            .send()
            .await
            .unwrap();
        assert_eq!(base_resp.status(), 200, "{:?}", base_resp.text().await);
        let base_body: serde_json::Value = base_resp.json().await.unwrap();
        assert_eq!(base_body["manifestVersion"], 2, "workspace-init 落地版本 1，git-base 对齐后应该是 2");

        // 【强核验】直接读磁盘上的 src/ 内容和 manifest.json，不信响应体。
        let ws_dir = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT);
        assert_eq!(tokio::fs::read(ws_dir.join("src/a.txt")).await.unwrap(), b"hello");
        assert!(ws_dir.join("src/.git").exists(), "应该真的建了 worktree 指针");
        let manifest: serde_json::Value = serde_json::from_slice(&tokio::fs::read(ws_dir.join("manifest.json")).await.unwrap()).unwrap();
        assert_eq!(manifest["version"], 2);
        assert!(manifest["entries"].as_object().unwrap().contains_key("a.txt"));

        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_file(&bundle_path);
    }

    /// git-base 在 bare 仓库没有该 commit 时应该报 409 NEED_OBJECTS，指引 client 先走
    /// git-bundle——不需要真的对齐失败才能测这条，一个凭空编的 40 位 hex sha 就够了。
    #[tokio::test]
    async fn git_base_rejects_unknown_commit_with_need_objects() {
        let server = spawn_test_server().await;
        let rules_hash = init_workspace_for_full(&server).await;

        let resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/git-base", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .json(&json!({ "baseCommit": "0000000000000000000000000000000000000a" }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 409, "{:?}", resp.text().await);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["code"], "NEED_OBJECTS");
    }

    // #52：用户直接提的需求——"我希望可以显示每次 job 都修改了哪些文件……现在没有文件
    // 改动的显示，我不知道每个 job 是什么情况"。下面几条测试覆盖 changeset/full 完成后
    // workspace.json 的 `pending_sync_steps` 是否真的按设计追加落盘（不是覆盖），以及
    // reserve 的 unchanged_since_last_build 判定是否真的在跟踪"累加器是否为空"（不是写死
    // 的常量）。

    /// changeset 完成后，workspace.json 的 `pending_sync_steps` 应该真的按"应用前 manifest
    /// 是否已经有这个路径"把 upserts 切成 added/modified 两份——不是笼统塞进同一个桶
    /// （`changeset::apply_blocking` 单元层面没有直接测试，覆盖靠这条 HTTP 层端到端）。
    /// 同时验证：两次 changeset 之间没有 reserve，第二次应该**追加**成第二个步骤，不是
    /// 覆盖掉第一次的记录（`pending_sync_steps` 是 `Vec`，不是单个值）。
    #[tokio::test]
    async fn changeset_records_added_and_modified_files_into_workspace_meta_pending_sync_steps() {
        let server = spawn_test_server().await;
        let rules_hash = init_workspace_for_full(&server).await; // manifestVersion 落地为 1

        // ① 第一次 changeset：a.txt/b.txt 都是全新的，应该全部落进 added。
        let (body1, content_type1) = build_changeset_body(1, &[("a.txt", b"v1".as_slice(), 0o644), ("b.txt", b"v1".as_slice(), 0o644)], &[]);
        let resp1 = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/changeset", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", content_type1)
            .body(body1)
            .send()
            .await
            .unwrap();
        assert_eq!(resp1.status(), 200, "{:?}", resp1.text().await);

        let ws_meta_path = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT).join("workspace.json");
        let meta1: serde_json::Value = serde_json::from_slice(&tokio::fs::read(&ws_meta_path).await.unwrap()).unwrap();
        let steps1 = meta1["pending_sync_steps"].as_array().unwrap();
        assert_eq!(steps1.len(), 1, "第一次 changeset 之后应该只有一个步骤");
        let last_sync1 = &steps1[0];
        assert_eq!(last_sync1["mode"], "changeset");
        assert_eq!(last_sync1["manifest_version"], 2);
        assert_eq!(last_sync1["total_files"], 2);
        let mut added1: Vec<String> = last_sync1["added"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
        added1.sort();
        assert_eq!(added1, vec!["a.txt".to_string(), "b.txt".to_string()], "首次同步的两个文件都应该落进 added: {last_sync1:?}");
        assert!(last_sync1.get("modified").is_none(), "首次同步不应该出现 modified 字段（空列表应该被 skip_serializing_if 掉）");

        // ② 第二次 changeset（中间没有 reserve）：修改 a.txt（应用前 manifest 已有），新增
        // c.txt（全新）——应该分别落进 modified/added，且作为**第二个步骤追加**，不覆盖①。
        let (body2, content_type2) = build_changeset_body(2, &[("a.txt", b"v2".as_slice(), 0o644), ("c.txt", b"v1".as_slice(), 0o644)], &[]);
        let resp2 = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/changeset", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", content_type2)
            .body(body2)
            .send()
            .await
            .unwrap();
        assert_eq!(resp2.status(), 200, "{:?}", resp2.text().await);

        let meta2: serde_json::Value = serde_json::from_slice(&tokio::fs::read(&ws_meta_path).await.unwrap()).unwrap();
        let steps2 = meta2["pending_sync_steps"].as_array().unwrap();
        assert_eq!(steps2.len(), 2, "第二次 changeset 应该追加成第二个步骤，不应该覆盖掉第一次的记录");
        let last_sync2 = &steps2[1];
        assert_eq!(last_sync2["manifest_version"], 3);
        assert_eq!(last_sync2["total_files"], 2);
        let added2: Vec<String> = last_sync2["added"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
        let modified2: Vec<String> = last_sync2["modified"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
        assert_eq!(added2, vec!["c.txt".to_string()], "c.txt 是全新路径，应该落进 added");
        assert_eq!(modified2, vec!["a.txt".to_string()], "a.txt 应用前 manifest 已经有，应该落进 modified 而不是 added");
    }

    /// 【reviewer 发现的真实 bug，这是它的回归测试】同一个路径理论上可能同时出现在
    /// `upserts` 和 `deletes` 里——协议没有禁止这种请求。`changeset::apply_blocking` 的
    /// 处理顺序是"先应用全部 upserts，再应用全部 deletes"，所以磁盘/manifest 上的最终真实
    /// 结果是"delete 赢"（这个路径根本不存在）。如果 added/modified 的计算只看 upserts，
    /// 会把一个实际上被删除的路径报告成"新增/修改"——这条测试就是验证这个坑已经堵上：
    /// 该路径必须只出现在 `deletes` 里，不能同时出现在 `added`/`modified`。
    #[tokio::test]
    async fn changeset_path_in_both_upserts_and_deletes_only_counts_as_deleted() {
        let server = spawn_test_server().await;
        let rules_hash = init_workspace_for_full(&server).await; // manifestVersion 落地为 1

        // ① 先让 conflict.txt 真实存在（下一步的 upsert+delete 组合要在"应用前 manifest
        // 已经有这个路径"的前提下测，才能同时排除"它本来就该走 added 分支"这种混淆）。
        let (body1, content_type1) = build_changeset_body(1, &[("conflict.txt", b"v1".as_slice(), 0o644)], &[]);
        let resp1 = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/changeset", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", content_type1)
            .body(body1)
            .send()
            .await
            .unwrap();
        assert_eq!(resp1.status(), 200, "{:?}", resp1.text().await);

        // ② 同一个 changeset 请求里，conflict.txt 既在 upserts（声明新内容）又在 deletes。
        let (body2, content_type2) = build_changeset_body(2, &[("conflict.txt", b"v2".as_slice(), 0o644)], &["conflict.txt"]);
        let resp2 = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/changeset", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", content_type2)
            .body(body2)
            .send()
            .await
            .unwrap();
        assert_eq!(resp2.status(), 200, "{:?}", resp2.text().await);

        // 【强核验】磁盘上应该是"delete 赢"——文件不应该存在。
        let src = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT).join("src");
        assert!(!src.join("conflict.txt").exists(), "delete 应该在 upsert 之后处理，最终这个路径不应该存在于磁盘上");

        let ws_meta_path = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT).join("workspace.json");
        let meta: serde_json::Value = serde_json::from_slice(&tokio::fs::read(&ws_meta_path).await.unwrap()).unwrap();
        let steps = meta["pending_sync_steps"].as_array().unwrap();
        assert_eq!(steps.len(), 2, "两次 changeset（中间没有 reserve）应该各自追加一个步骤");
        let last_sync = &steps[1]; // 第②步——同时含 upsert+delete 冲突路径的那次
        let added: Vec<String> = last_sync.get("added").and_then(|v| v.as_array()).map(|a| a.iter().map(|v| v.as_str().unwrap().to_string()).collect()).unwrap_or_default();
        let modified: Vec<String> = last_sync.get("modified").and_then(|v| v.as_array()).map(|a| a.iter().map(|v| v.as_str().unwrap().to_string()).collect()).unwrap_or_default();
        let deletes: Vec<String> = last_sync.get("deletes").and_then(|v| v.as_array()).map(|a| a.iter().map(|v| v.as_str().unwrap().to_string()).collect()).unwrap_or_default();
        assert!(!added.contains(&"conflict.txt".to_string()), "最终被删除的路径不应该出现在 added 里: {last_sync:?}");
        assert!(!modified.contains(&"conflict.txt".to_string()), "最终被删除的路径不应该出现在 modified 里: {last_sync:?}");
        assert_eq!(deletes, vec!["conflict.txt".to_string()], "这个路径应该只出现在 deletes 里");
    }

    /// full 完成后，`pending_sync_steps` 只应该报总数，不应该出现 added/modified/deletes
    /// 字段——"以我为准"整体替换语义下逐文件 diff 没有意义（团队评审明确要求）。
    #[tokio::test]
    async fn full_records_total_files_without_listing_them_in_workspace_meta_pending_sync_steps() {
        let server = spawn_test_server().await;
        let rules_hash = init_workspace_for_full(&server).await;

        let tar_bytes = build_tar(&[("main/Foo.kt", b"class Foo".as_slice(), 0o644), ("gradlew", b"#!/bin/sh\n".as_slice(), 0o755)]);
        let resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/full", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", "application/x-tar")
            .body(tar_bytes)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "{:?}", resp.text().await);

        let ws_meta_path = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT).join("workspace.json");
        let meta: serde_json::Value = serde_json::from_slice(&tokio::fs::read(&ws_meta_path).await.unwrap()).unwrap();
        let steps = meta["pending_sync_steps"].as_array().unwrap();
        assert_eq!(steps.len(), 1);
        let last_sync = &steps[0];
        assert_eq!(last_sync["mode"], "full");
        assert_eq!(last_sync["manifest_version"], 2);
        assert_eq!(last_sync["total_files"], 2, "full 只报总数");
        assert!(last_sync.get("added").is_none(), "full 模式不应该列出增/改/删清单");
        assert!(last_sync.get("modified").is_none());
        assert!(last_sync.get("deletes").is_none());
    }

    /// #52，team-lead 拍板的正确性要求的核心回归："没有发生新同步的 job 绝不能显示上一次的
    /// 文件列表"。两个 job 之间如果没有发生任何新的 changeset/full/git-base，第二个 job 的
    /// per-job 快照必须显式标记 `unchanged_since_last_build: true`；一旦期间真的发生了新
    /// 同步，第三个 job 必须重新判定为"有变化"——证明这个标志真的在跟踪
    /// `pending_sync_steps` 累加器是否为空，不是写死的常量。
    #[tokio::test]
    async fn reserve_marks_unchanged_since_last_build_only_when_no_new_sync_happened_between_two_reserves() {
        let server = spawn_test_server_with_reservation_manager(ReservationVerify::Accept).await;
        let rules_hash = init_workspace_for_reserve(&server).await; // manifestVersion 落地为 1

        // 先真的做一次 changeset，让 workspace 产生一个 pending_sync_steps 条目——不然
        // 累加器从始至终是空的，没有"真实步骤"可冻结，测不到这条要防的场景。
        let (body, content_type) = build_changeset_body(1, &[("a.txt", b"v1".as_slice(), 0o644)], &[]);
        let changeset_resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/changeset", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", content_type)
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(changeset_resp.status(), 200, "{:?}", changeset_resp.text().await); // manifestVersion -> 2

        let log_dir = server.workspace_root.join("logs"); // 跟 spawn_test_server_inner 里 state.log_dir 一致
        let ws_dir = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT);

        // ① 第一个 job reserve——累加器里有真实步骤（上面那次 changeset），必然算"有变化"。
        let reserve1 = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/reserve", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "jobId": "job_test0000000001", "jobSecret": "js_test0000000000", "manifestVersion": 2 }))
            .send()
            .await
            .unwrap();
        assert_eq!(reserve1.status(), 200, "{:?}", reserve1.text().await);

        let snapshot1: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(log_dir.join("job_test0000000001.sync-files.json")).await.unwrap()).unwrap();
        assert_eq!(snapshot1["unchanged_since_last_build"], false, "第一个 job：从未 reserve 过，不应该被判定为 unchanged");
        let steps1 = snapshot1["steps"].as_array().unwrap();
        assert_eq!(steps1.len(), 1);
        assert_eq!(steps1[0]["manifest_version"], 2);

        // 释放第一个 job 的预留——绕开端点直接清掉 workspace.json 的 reservation 段（跟
        // `reserve_treats_expired_reservation_as_absent_and_allows_a_new_one` 同样的测试
        // 手法），图的是"模拟已终态释放"，不是要测过期逻辑本身。
        let mut meta = crate::sync::WorkspaceMeta::load(&ws_dir).await.expect("load 应该成功");
        meta.reservation = None;
        meta.store(&ws_dir, &crate::ownership::WorkspaceOwner::default()).await.expect("store 应该成功");

        // ② 第二个 job reserve——期间没有发生任何新的 changeset/full/git-base，
        // manifestVersion 仍然是 2，必须被判定为 unchanged。
        let reserve2 = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/reserve", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "jobId": "job_test0000000002", "jobSecret": "js_test0000000000", "manifestVersion": 2 }))
            .send()
            .await
            .unwrap();
        assert_eq!(reserve2.status(), 200, "{:?}", reserve2.text().await);

        let snapshot2: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(log_dir.join("job_test0000000002.sync-files.json")).await.unwrap()).unwrap();
        assert_eq!(snapshot2["unchanged_since_last_build"], true, "两次 reserve 之间没有发生新同步，第二个 job 必须显式标记 unchanged");

        // ③ 补一次新的 changeset（版本推进到 3），第三个 job 必须重新判定为"有变化"。
        meta.reservation = None;
        meta.store(&ws_dir, &crate::ownership::WorkspaceOwner::default()).await.expect("store 应该成功");
        let (body3, content_type3) = build_changeset_body(2, &[("b.txt", b"v1".as_slice(), 0o644)], &[]);
        let changeset_resp3 = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/changeset", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", content_type3)
            .body(body3)
            .send()
            .await
            .unwrap();
        assert_eq!(changeset_resp3.status(), 200, "{:?}", changeset_resp3.text().await);

        let reserve3 = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/reserve", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "jobId": "job_test0000000003", "jobSecret": "js_test0000000000", "manifestVersion": 3 }))
            .send()
            .await
            .unwrap();
        assert_eq!(reserve3.status(), 200, "{:?}", reserve3.text().await);
        let snapshot3: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(log_dir.join("job_test0000000003.sync-files.json")).await.unwrap()).unwrap();
        assert_eq!(snapshot3["unchanged_since_last_build"], false, "补了一次新 changeset 之后，第三个 job 应该重新判定为有变化");
    }

    /// 【reviewer 审出的真实缺口，这是它的回归测试】`workspace-init` 因为同步规则变化
    /// 触发的 manifest 重建，跟 changeset/full/git-base 意义上的"新同步"不是一回事——
    /// `pending_sync_steps` 不会被 workspace-init 更新（只有那三个 handler 会追加）。
    /// 这条测试验证：两次 reserve 之间只发生过一次"纯规则重建"（没有任何
    /// changeset/full/git-base），即使 workspace 整体的 `manifest.version` 因此推进了，
    /// 第二个 job 依然应该被正确判定为 `unchanged_since_last_build: true`，而不是误判成
    /// "有变化"（第一版实现拿 `manifest.version` 而不是"累加器是否为空"来判断，会在这个
    /// 场景下判错——见 `WorkspaceMeta::pending_sync_steps` 文档注释里记录的这段历史）。
    #[tokio::test]
    async fn reserve_treats_workspace_init_only_rebuild_as_unchanged_not_a_new_sync() {
        let server = spawn_test_server_with_reservation_manager(ReservationVerify::Accept).await;

        // ① workspace-init（空 exclude）→ manifestVersion=1。
        let exclude1: Vec<String> = vec![];
        let rules_hash1 = {
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(serde_json::to_vec(&json!({ "exclude": exclude1 })).unwrap());
            format!("sha256:{}", digest.iter().map(|b| format!("{b:02x}")).collect::<String>())
        };
        server
            .client
            .put(format!("{}/v1/sync/{PROJECT}/workspace-init", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "syncRules": { "exclude": exclude1 }, "syncRulesHash": rules_hash1 }))
            .send()
            .await
            .unwrap();

        // ② 真实同步一次（changeset）→ manifestVersion=2，pending_sync_steps 里出现一条。
        let (body, content_type) = build_changeset_body(1, &[("a.txt", b"v1".as_slice(), 0o644)], &[]);
        let changeset_resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/changeset", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash1)
            .header("Content-Type", content_type)
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(changeset_resp.status(), 200, "{:?}", changeset_resp.text().await);

        // ③ 第一个 job reserve——冻结这一条真实步骤，同时清空累加器。
        let reserve1 = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/reserve", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "jobId": "job_test0000000021", "jobSecret": "js_test0000000000", "manifestVersion": 2 }))
            .send()
            .await
            .unwrap();
        assert_eq!(reserve1.status(), 200, "{:?}", reserve1.text().await);

        // 释放预留（绕开端点，同其它 reserve 测试的手法）。
        let ws_dir = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT);
        let mut meta = crate::sync::WorkspaceMeta::load(&ws_dir).await.expect("load 应该成功");
        meta.reservation = None;
        meta.store(&ws_dir, &crate::ownership::WorkspaceOwner::default()).await.expect("store 应该成功");

        // ④ 只做一次"规则变化触发的 workspace-init 重建"——不调用 changeset/full/git-base
        // 中任何一条。manifestVersion 因此推进到 3，但 pending_sync_steps 依然是空的
        // （reserve1 清空之后，只有 workspace-init 跑过，它不写这个字段）。
        let exclude2 = vec!["**/build/**".to_string()];
        let rules_hash2 = {
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(serde_json::to_vec(&json!({ "exclude": exclude2 })).unwrap());
            format!("sha256:{}", digest.iter().map(|b| format!("{b:02x}")).collect::<String>())
        };
        let init_resp = server
            .client
            .put(format!("{}/v1/sync/{PROJECT}/workspace-init", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "syncRules": { "exclude": exclude2 }, "syncRulesHash": rules_hash2 }))
            .send()
            .await
            .unwrap();
        let init_body: serde_json::Value = init_resp.json().await.unwrap();
        assert_eq!(init_body["rebuilt"], true, "规则变了应该触发重建");
        assert_eq!(init_body["manifestVersion"], 3, "重建应该推进 manifest 版本，即使没有发生真实同步");

        // ⑤ 第二个 job reserve——manifestVersion 已经是 3（纯规则重建推的），但期间没有
        // 发生过任何一次真实同步，必须被判定为 unchanged_since_last_build。
        let reserve2 = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/reserve", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "jobId": "job_test0000000022", "jobSecret": "js_test0000000000", "manifestVersion": 3 }))
            .send()
            .await
            .unwrap();
        assert_eq!(reserve2.status(), 200, "{:?}", reserve2.text().await);

        let log_dir = server.workspace_root.join("logs");
        let snapshot2: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(log_dir.join("job_test0000000022.sync-files.json")).await.unwrap()).unwrap();
        assert_eq!(
            snapshot2["unchanged_since_last_build"], true,
            "只经历过一次纯规则重建（没有任何真实同步），不应该被误判成'有变化'去展示一份对不上号的旧列表: {snapshot2:?}"
        );
    }

    /// #52，git-base 端到端：首次对齐（没有 old_head）应该按"等同于全量"处理，只报总数；
    /// 增量对齐（有 old_head）应该真的用 `git diff --name-status` 算出 added/modified/
    /// deletes，不是笼统报一个数字（`parse_git_diff_name_status` 本身的纯函数单测在
    /// `api/git.rs`，这里覆盖的是"两次真实 align 之间，old_head 真的被正确捕获并送进 diff"
    /// 这一段接线，纯函数单测覆盖不到）。
    #[tokio::test]
    async fn git_base_records_diff_between_two_aligns_into_workspace_meta_pending_sync_steps() {
        let server = spawn_test_server().await;
        let rules_hash = init_workspace_for_full(&server).await;
        init_bare_repo_via_git_refs(&server).await;

        let src = std::env::temp_dir().join(format!("forge-runner-test-http-gitbase-diff-src-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&src);
        std::fs::create_dir_all(&src).unwrap();
        std::process::Command::new("git").arg("-C").arg(&src).args(["init", "-q"]).status().unwrap();
        std::process::Command::new("git").arg("-C").arg(&src).args(["config", "user.email", "test@example.com"]).status().unwrap();
        std::process::Command::new("git").arg("-C").arg(&src).args(["config", "user.name", "test"]).status().unwrap();
        std::fs::write(src.join("a.txt"), b"v1").unwrap();
        std::fs::write(src.join("b.txt"), b"keep").unwrap();
        std::process::Command::new("git").arg("-C").arg(&src).args(["add", "-A"]).status().unwrap();
        std::process::Command::new("git").arg("-C").arg(&src).args(["commit", "-q", "-m", "c1"]).status().unwrap();
        let head1 =
            String::from_utf8(std::process::Command::new("git").arg("-C").arg(&src).args(["rev-parse", "HEAD"]).output().unwrap().stdout)
                .unwrap()
                .trim()
                .to_string();

        let bundle_path1 = std::env::temp_dir().join(format!("forge-runner-test-http-gitbase-diff-1-{}.bundle", std::process::id()));
        std::process::Command::new("git")
            .arg("-C")
            .arg(&src)
            .args(["bundle", "create", &bundle_path1.display().to_string(), "HEAD"])
            .status()
            .unwrap();
        let bundle_bytes1 = std::fs::read(&bundle_path1).unwrap();

        let bundle_resp1 = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/git-bundle", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", "application/octet-stream")
            .body(bundle_bytes1)
            .send()
            .await
            .unwrap();
        assert_eq!(bundle_resp1.status(), 200, "第一次 git-bundle 应该成功: {:?}", bundle_resp1.text().await);

        // ① 首次 align：没有 old_head，语义上等同于全量——这一步的 mode 应该是 "full"，
        // 只报总数，不应该出现 added/modified/deletes 字段。
        let base_resp1 = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/git-base", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .json(&json!({ "baseCommit": head1 }))
            .send()
            .await
            .unwrap();
        assert_eq!(base_resp1.status(), 200, "{:?}", base_resp1.text().await);

        let ws_meta_path = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT).join("workspace.json");
        let meta1: serde_json::Value = serde_json::from_slice(&tokio::fs::read(&ws_meta_path).await.unwrap()).unwrap();
        let steps1 = meta1["pending_sync_steps"].as_array().unwrap();
        assert_eq!(steps1.len(), 1, "第一次 git-base 之后应该只有一个步骤");
        assert_eq!(steps1[0]["mode"], "full", "首次 git-base 对齐没有 old_head，应该按全量语义处理");
        // 3 = a.txt + b.txt + worktree 的 `.git` 指针文件本身——这个测试用
        // `init_workspace_for_full` 建的 workspace 用的是空 exclude 列表（没有排除
        // `.git/`），所以 manifest rebuild 会把 `.git` 指针也算进条目数，这是测试 fixture
        // 的真实行为，不是断言写错了。
        assert_eq!(steps1[0]["total_files"], 3);
        assert!(steps1[0].get("added").is_none());

        // ② 在同一个本地仓库继续改动：修改 a.txt、删除 b.txt、新增 c.txt，产生第二个 commit。
        std::fs::write(src.join("a.txt"), b"v2").unwrap();
        std::fs::remove_file(src.join("b.txt")).unwrap();
        std::fs::write(src.join("c.txt"), b"new").unwrap();
        std::process::Command::new("git").arg("-C").arg(&src).args(["add", "-A"]).status().unwrap();
        std::process::Command::new("git").arg("-C").arg(&src).args(["commit", "-q", "-m", "c2"]).status().unwrap();
        let head2 =
            String::from_utf8(std::process::Command::new("git").arg("-C").arg(&src).args(["rev-parse", "HEAD"]).output().unwrap().stdout)
                .unwrap()
                .trim()
                .to_string();

        let bundle_path2 = std::env::temp_dir().join(format!("forge-runner-test-http-gitbase-diff-2-{}.bundle", std::process::id()));
        // 从根提交开始整段打包（不加 range）——效果上会重复包含第一个 commit 已经推过的
        // 对象，git 的 fetch/unbundle 天然按 sha1 去重，重复对象不会造成问题，换来的是不用
        // 在测试里额外处理"增量 bundle 的负片对象"这种更复杂的构造。
        std::process::Command::new("git")
            .arg("-C")
            .arg(&src)
            .args(["bundle", "create", &bundle_path2.display().to_string(), "HEAD"])
            .status()
            .unwrap();
        let bundle_bytes2 = std::fs::read(&bundle_path2).unwrap();

        let bundle_resp2 = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/git-bundle", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", "application/octet-stream")
            .body(bundle_bytes2)
            .send()
            .await
            .unwrap();
        assert_eq!(bundle_resp2.status(), 200, "第二次 git-bundle 应该成功: {:?}", bundle_resp2.text().await);

        // ③ 增量 align：这次 src/.git 已经存在（第①步建立的 worktree），应该走"以后"分支，
        // 真正算出 head1..head2 的 diff。
        let base_resp2 = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/git-base", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .json(&json!({ "baseCommit": head2 }))
            .send()
            .await
            .unwrap();
        assert_eq!(base_resp2.status(), 200, "{:?}", base_resp2.text().await);

        let meta2: serde_json::Value = serde_json::from_slice(&tokio::fs::read(&ws_meta_path).await.unwrap()).unwrap();
        let steps2 = meta2["pending_sync_steps"].as_array().unwrap();
        assert_eq!(steps2.len(), 2, "两次 git-base（中间没有 reserve）应该各自追加一个步骤，不是覆盖");
        let last_sync2 = &steps2[1];
        assert_eq!(last_sync2["mode"], "git_base", "增量对齐应该标 git_base，不是 full");
        assert_eq!(last_sync2["total_files"], 3, "1 个修改 + 1 个删除 + 1 个新增 = 3");
        let added: Vec<String> = last_sync2["added"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
        let modified: Vec<String> = last_sync2["modified"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
        let deletes: Vec<String> = last_sync2["deletes"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
        assert_eq!(added, vec!["c.txt".to_string()], "c.txt 是新增的");
        assert_eq!(modified, vec!["a.txt".to_string()], "a.txt 被修改了");
        assert_eq!(deletes, vec!["b.txt".to_string()], "b.txt 被删除了");

        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_file(&bundle_path1);
        let _ = std::fs::remove_file(&bundle_path2);
    }

    /// 【reviewer 审出的真实问题，这是它的回归测试】`git diff --name-status` 是对**裸仓库**
    /// 跑的，不带 pathspec，会把两个 commit 之间 git 历史里的全部改动都报出来——包括被
    /// `sync.exclude` 排除、根本不会真正落进 `src/`/manifest 的路径。这条测试构造一次
    /// 同时改动"被 exclude 的路径"和"正常路径"的 commit，验证被 exclude 的那条不会出现在
    /// `pending_sync_steps` 那一步的 added/modified/deletes 里——不能让用户看到一条"这次构建改了它"但
    /// 实际上这个文件从来没有真正同步到 workspace 的幽灵记录。
    #[tokio::test]
    async fn git_base_diff_excludes_paths_matching_sync_exclude_rules() {
        let server = spawn_test_server().await;

        // 手动 workspace-init，带一条真正会命中的 exclude 规则（`init_workspace_for_full`
        // 用的是空 exclude，测不到这条）。
        let exclude = vec!["**/build/**".to_string()];
        let rules_hash = {
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(serde_json::to_vec(&json!({ "exclude": exclude })).unwrap());
            format!("sha256:{}", digest.iter().map(|b| format!("{b:02x}")).collect::<String>())
        };
        server
            .client
            .put(format!("{}/v1/sync/{PROJECT}/workspace-init", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "syncRules": { "exclude": exclude }, "syncRulesHash": rules_hash }))
            .send()
            .await
            .unwrap();
        init_bare_repo_via_git_refs(&server).await;

        let src = std::env::temp_dir().join(format!("forge-runner-test-http-gitbase-exclude-src-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&src);
        std::fs::create_dir_all(src.join("build")).unwrap();
        std::process::Command::new("git").arg("-C").arg(&src).args(["init", "-q"]).status().unwrap();
        std::process::Command::new("git").arg("-C").arg(&src).args(["config", "user.email", "test@example.com"]).status().unwrap();
        std::process::Command::new("git").arg("-C").arg(&src).args(["config", "user.name", "test"]).status().unwrap();
        std::fs::write(src.join("a.txt"), b"v1").unwrap();
        std::fs::write(src.join("build/output.txt"), b"v1").unwrap();
        std::process::Command::new("git").arg("-C").arg(&src).args(["add", "-A"]).status().unwrap();
        std::process::Command::new("git").arg("-C").arg(&src).args(["commit", "-q", "-m", "c1"]).status().unwrap();
        let head1 =
            String::from_utf8(std::process::Command::new("git").arg("-C").arg(&src).args(["rev-parse", "HEAD"]).output().unwrap().stdout)
                .unwrap()
                .trim()
                .to_string();

        let bundle_path1 = std::env::temp_dir().join(format!("forge-runner-test-http-gitbase-exclude-1-{}.bundle", std::process::id()));
        std::process::Command::new("git")
            .arg("-C")
            .arg(&src)
            .args(["bundle", "create", &bundle_path1.display().to_string(), "HEAD"])
            .status()
            .unwrap();
        server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/git-bundle", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", "application/octet-stream")
            .body(std::fs::read(&bundle_path1).unwrap())
            .send()
            .await
            .unwrap();

        // 首次对齐（等同全量，跟 exclude 过滤无关，只是把 workspace 推进到 head1）。
        let base_resp1 = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/git-base", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .json(&json!({ "baseCommit": head1 }))
            .send()
            .await
            .unwrap();
        assert_eq!(base_resp1.status(), 200, "{:?}", base_resp1.text().await);

        // 第二个 commit：a.txt（正常路径）和 build/output.txt（命中 exclude）都改。
        std::fs::write(src.join("a.txt"), b"v2").unwrap();
        std::fs::write(src.join("build/output.txt"), b"v2").unwrap();
        std::process::Command::new("git").arg("-C").arg(&src).args(["add", "-A"]).status().unwrap();
        std::process::Command::new("git").arg("-C").arg(&src).args(["commit", "-q", "-m", "c2"]).status().unwrap();
        let head2 =
            String::from_utf8(std::process::Command::new("git").arg("-C").arg(&src).args(["rev-parse", "HEAD"]).output().unwrap().stdout)
                .unwrap()
                .trim()
                .to_string();

        let bundle_path2 = std::env::temp_dir().join(format!("forge-runner-test-http-gitbase-exclude-2-{}.bundle", std::process::id()));
        std::process::Command::new("git")
            .arg("-C")
            .arg(&src)
            .args(["bundle", "create", &bundle_path2.display().to_string(), "HEAD"])
            .status()
            .unwrap();
        server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/git-bundle", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", "application/octet-stream")
            .body(std::fs::read(&bundle_path2).unwrap())
            .send()
            .await
            .unwrap();

        // 增量对齐——真正触发 diff 计算的分支。
        let base_resp2 = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/git-base", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .json(&json!({ "baseCommit": head2 }))
            .send()
            .await
            .unwrap();
        assert_eq!(base_resp2.status(), 200, "{:?}", base_resp2.text().await);

        let ws_meta_path = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT).join("workspace.json");
        let meta: serde_json::Value = serde_json::from_slice(&tokio::fs::read(&ws_meta_path).await.unwrap()).unwrap();
        let steps = meta["pending_sync_steps"].as_array().unwrap();
        assert_eq!(steps.len(), 2, "两次 git-base（中间没有 reserve）应该各自追加一个步骤");
        let last_sync = &steps[1]; // 第②步——真正触发 diff 计算的增量对齐
        let modified: Vec<String> = last_sync["modified"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
        assert_eq!(modified, vec!["a.txt".to_string()], "只有 a.txt 应该出现——build/output.txt 命中 exclude，不应该被报告成幽灵变更: {last_sync:?}");
        assert_eq!(last_sync["total_files"], 1, "total_files 也应该排除掉 exclude 命中的路径");

        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_file(&bundle_path1);
        let _ = std::fs::remove_file(&bundle_path2);
    }

    /// 【team-lead + reviewer 定的设计修复，这是它的核心回归测试】"git-bundle → git-base
    /// 对齐 → 紧接着一次 changeset 推未提交差异"是文档描述的正常组合流程
    /// （docs/client/03）。第一版 `pending_sync_steps`（当时还叫 `last_sync`）是覆盖语义
    /// （`Option<SyncSummary>`），第二步的 changeset 会把第一步 git-base 带来的全部文件
    /// 变化整个吃掉——`reserve` 冻结时用户只会看到"这次构建只同步了一个未提交文件"，
    /// git-base 对齐带来的变化凭空消失。改成 `Vec<SyncSummary>`（追加）之后，这条测试
    /// 验证两步都完整保留在冻结的 per-job 快照里，顺序也保留（先 git-base 后 changeset）。
    #[tokio::test]
    async fn reserve_freezes_git_base_and_changeset_steps_together_without_losing_either() {
        let server = spawn_test_server_with_reservation_manager(ReservationVerify::Accept).await;
        let rules_hash = init_workspace_for_full(&server).await; // manifestVersion 落地为 1
        init_bare_repo_via_git_refs(&server).await;

        let src = std::env::temp_dir().join(format!("forge-runner-test-http-gitbase-then-changeset-src-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&src);
        let head = make_source_repo_with_commit(&src);
        let bundle_path = std::env::temp_dir().join(format!("forge-runner-test-http-gitbase-then-changeset-{}.bundle", std::process::id()));
        std::process::Command::new("git").arg("-C").arg(&src).args(["bundle", "create", &bundle_path.display().to_string(), "HEAD"]).status().unwrap();
        server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/git-bundle", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", "application/octet-stream")
            .body(std::fs::read(&bundle_path).unwrap())
            .send()
            .await
            .unwrap();

        // ① git-base 对齐（首次，等同全量）——manifestVersion 1 → 2，产出第一个步骤。
        let base_resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/git-base", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .json(&json!({ "baseCommit": head }))
            .send()
            .await
            .unwrap();
        assert_eq!(base_resp.status(), 200, "{:?}", base_resp.text().await);

        // ② 紧接着一次 changeset，推一个未提交的新文件——manifestVersion 2 → 3，产出第二个
        // 步骤。这正是文档描述的"git-base 成功后计算未提交差异、changeset 补推"组合流程。
        let (body, content_type) = build_changeset_body(2, &[("uncommitted.txt", b"wip".as_slice(), 0o644)], &[]);
        let changeset_resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/changeset", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", content_type)
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(changeset_resp.status(), 200, "{:?}", changeset_resp.text().await);

        // ③ reserve——两个步骤都应该被原样冻结进 per-job 快照，顺序不变，谁都不能吃掉谁。
        let reserve_resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/reserve", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "jobId": "job_test0000000030", "jobSecret": "js_test0000000000", "manifestVersion": 3 }))
            .send()
            .await
            .unwrap();
        assert_eq!(reserve_resp.status(), 200, "{:?}", reserve_resp.text().await);

        let log_dir = server.workspace_root.join("logs");
        let snapshot: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(log_dir.join("job_test0000000030.sync-files.json")).await.unwrap()).unwrap();
        assert_eq!(snapshot["unchanged_since_last_build"], false);
        let steps = snapshot["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 2, "git-base 那一步不应该被后面的 changeset 吃掉，两步都应该保留: {snapshot:?}");
        assert_eq!(steps[0]["mode"], "full", "第一步是 git-base 首次对齐（等同全量）");
        assert_eq!(steps[1]["mode"], "changeset", "第二步是紧接着的 changeset");
        let added: Vec<String> = steps[1]["added"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
        assert_eq!(added, vec!["uncommitted.txt".to_string()]);

        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_file(&bundle_path);
    }

    /// #64：`pending_sync_steps` 曾经完全没有步数上限——这条测试是那个缺口的回归测试，
    /// 也是 `MAX_PENDING_SYNC_STEPS` 生效的端到端证明：连续推超过上限次数的 changeset（中间
    /// 不 reserve，模拟 daemon 长会话后台预同步、迟迟不触发真正构建的场景），workspace.json
    /// 里的 `pending_sync_steps` 长度必须被钳制在上限、多出来的最老几步必须被丢掉、
    /// `pending_sync_steps_truncated` 必须置位；随后 `reserve` 冻结出的 per-job 快照必须
    /// 原样带着这两个事实（步数钳制 + `steps_truncated: true`），不能在冻结这一步把截断的
    /// 痕迹弄丢。
    #[tokio::test]
    async fn changeset_beyond_step_cap_drops_oldest_steps_and_freezes_truncated_flag_into_job_snapshot() {
        let server = spawn_test_server_with_reservation_manager(ReservationVerify::Accept).await;
        let rules_hash = init_workspace_for_full(&server).await; // manifestVersion 落地为 1

        // 连续推 MAX_PENDING_SYNC_STEPS + 3 次 changeset，中间不 reserve——每次都新增一个
        // 全新路径（f{i}.txt），保证每次都会产出恰好一个新步骤，不受"覆盖已有路径"之类的
        // 分支影响，纯粹测步数上限本身。
        let total_pushes = MAX_PENDING_SYNC_STEPS + 3;
        for i in 1..=total_pushes {
            let (body, content_type) = build_changeset_body(i as u64, &[(&format!("f{i}.txt"), b"x".as_slice(), 0o644)], &[]);
            let resp = server
                .client
                .post(format!("{}/v1/sync/{PROJECT}/changeset", server.base_url))
                .bearer_auth(PROJECT_TOKEN)
                .header("X-Forge-Rules-Hash", &rules_hash)
                .header("Content-Type", content_type)
                .body(body)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200, "第 {i} 次 changeset 应该成功: {:?}", resp.text().await);
        }

        let ws_meta_path = server.workspace_root.join("ws/prj_synctest0000001").join(PROJECT).join(PROJECT).join("workspace.json");
        let meta: serde_json::Value = serde_json::from_slice(&tokio::fs::read(&ws_meta_path).await.unwrap()).unwrap();
        let steps = meta["pending_sync_steps"].as_array().unwrap();
        assert_eq!(steps.len(), MAX_PENDING_SYNC_STEPS, "推了 {total_pushes} 次，长度应该被钳制在上限 {MAX_PENDING_SYNC_STEPS}，不能无限增长");
        assert_eq!(meta["pending_sync_steps_truncated"], true, "超过上限之后应该置位截断标记");

        // 丢的应该是最老的 3 步（第 1~3 次 push），留下来的第一个元素应该是第 4 次 push
        // 产出的（manifest_version = 1(init) + 4 = 5）——验证"丢最老、留最新"，不是反过来。
        let overflow = total_pushes - MAX_PENDING_SYNC_STEPS;
        assert_eq!(steps[0]["manifest_version"], (1 + overflow + 1) as u64, "应该丢最老的几步，保留下来的第一步应该是第 {} 次 push 产出的", overflow + 1);
        assert_eq!(steps.last().unwrap()["manifest_version"], (1 + total_pushes) as u64, "最新一步必须还在");

        // reserve 冻结——两个事实（步数已被钳制、发生过截断）都必须原样带进 per-job 快照，
        // 不能在冻结这一步弄丢。
        let reserve_resp = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/reserve", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "jobId": "job_test0000000064", "jobSecret": "js_test0000000064", "manifestVersion": 1 + total_pushes as u64 }))
            .send()
            .await
            .unwrap();
        assert_eq!(reserve_resp.status(), 200, "{:?}", reserve_resp.text().await);

        let log_dir = server.workspace_root.join("logs");
        let snapshot: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(log_dir.join("job_test0000000064.sync-files.json")).await.unwrap()).unwrap();
        let frozen_steps = snapshot["steps"].as_array().unwrap();
        assert_eq!(frozen_steps.len(), MAX_PENDING_SYNC_STEPS, "冻结进 job 快照的步数也应该是钳制后的上限，不是原始的 {total_pushes}");
        assert_eq!(snapshot["steps_truncated"], true, "冻结快照必须带上'这次构建期间发生过截断'这个事实，前端要据此提示");

        // reserve 之后原地累加器应该已经清零（mem::take 的副作用）——顺带验证 #64 新增的
        // 截断标记也确实跟着 `pending_sync_steps` 一起被清零，不会一直污染到下一次构建。
        let meta_after: serde_json::Value = serde_json::from_slice(&tokio::fs::read(&ws_meta_path).await.unwrap()).unwrap();
        assert!(meta_after.get("pending_sync_steps").is_none(), "reserve 之后累加器应该清空（skip_serializing_if 生效）");
        assert_eq!(meta_after["pending_sync_steps_truncated"], false, "截断标记应该跟累加器一起被 reserve 清零，不能继续污染下一次构建");
    }
    /// T11 验收第 3 条：「对同输入直接 service 和 HTTP 结果一致」——证明 handler 只是薄适配，
    /// 没有在"把 HTTP 输入转成 service 参数"这一步出错（比如 rules_hash 传空、project_id 传错、
    /// 路径参数错位）。这是 service 抽取正确性的直接对照：同一输入分别走 service 和 HTTP，
    /// 结果必须逐字段一致。挑 `manifest_version` 是因为它最薄、最容易在 adapter 层把
    /// `X-Forge-Rules-Hash` 头读丢或读错，是"handler 传参出错"这类 bug 的高发点。
    #[tokio::test]
    async fn direct_service_and_http_return_identical_manifest_version() {
        let server = spawn_test_server().await;

        // init workspace（走 HTTP，跟现有 happy path 一致），建立 rules_hash。
        let exclude = vec![".git/".to_string(), "**/build/".to_string()];
        let mut sorted = exclude.clone();
        sorted.sort();
        let rules_hash = {
            use sha2::{Digest, Sha256};
            let canonical = json!({ "exclude": sorted });
            let digest = Sha256::digest(serde_json::to_vec(&canonical).unwrap());
            format!("sha256:{}", digest.iter().map(|b| format!("{b:02x}")).collect::<String>())
        };
        let init_resp = server
            .client
            .put(format!("{}/v1/sync/{PROJECT}/workspace-init", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({ "syncRules": { "exclude": exclude }, "syncRulesHash": rules_hash }))
            .send()
            .await
            .unwrap();
        assert_eq!(init_resp.status(), 200);

        // ① 直接调 service（跟 handler 内部构造的 identity 完全一致：project_id 来自
        //    AuthedProject，这里是 spawn_test_server 的 fake manager 固定返回的 project_id）。
        let identity = crate::services::RequestIdentity {
            project_id: "prj_synctest0000001".to_string(),
            job_id: None,
            project: PROJECT.to_string(),
            workspace_tag: None,
        };
        let svc = server.state.services.sync.manifest_version(&identity, &rules_hash).await.unwrap();

        // ② 走 HTTP handler。
        let http_resp = server
            .client
            .get(format!("{}/v1/sync/{PROJECT}/manifest/version", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .send()
            .await
            .unwrap();
        assert_eq!(http_resp.status(), 200);
        let http_body: serde_json::Value = http_resp.json().await.unwrap();

        // 比对：直接 service 和 HTTP 的结果逐字段一致。
        assert_eq!(svc.manifest_version, http_body["manifestVersion"].as_u64().unwrap(), "service 与 HTTP 的 manifestVersion 不一致，说明 adapter 传参有误");
    }

    /// Pods 缓存协商的 HTTP 端到端路径：第一次 miss 仍允许同步，成功发布后第二个
    /// workspace 命中，并且 runner 重建 manifest 时排除整个 Pods 子树。
    #[tokio::test]
    async fn workspace_init_negotiates_pods_cache_and_dynamically_excludes_a_hit() {
        let server = spawn_test_server_with_reservation_manager(ReservationVerify::Accept).await;
        let lock = b"PODS:\n  - AFoo\nPODFILE CHECKSUM: checksum-1\n";
        let key = {
            use sha2::{Digest, Sha256};
            Sha256::digest(lock).iter().map(|byte| format!("{byte:02x}")).collect::<String>()
        };
        let rules_hash = {
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(serde_json::to_vec(&json!({ "exclude": Vec::<String>::new() })).unwrap());
            format!("sha256:{}", digest.iter().map(|byte| format!("{byte:02x}")).collect::<String>())
        };
        let cache_request = json!({
            "podfileLockSha256": key,
            "podfileChecksum": "checksum-1",
            "podsPath": "acme_iOS/Pods"
        });
        let init_body = json!({
            "syncRules": {"exclude": []},
            "syncRulesHash": rules_hash,
            "podsCache": cache_request
        });
        let first = server
            .client
            .put(format!("{}/v1/sync/{PROJECT}/workspace-init", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&init_body)
            .send()
            .await
            .unwrap();
        assert_eq!(first.status(), 200);
        let first_body: serde_json::Value = first.json().await.unwrap();
        assert_eq!(first_body["podsCache"]["hit"], false, "第一次没有 published cache 时必须明确返回 miss");

        let ws = server
            .state
            .services
            .ctx
            .workspace_store
            .get_or_create(crate::sync::WsKey {
                project_id: "prj_synctest0000001".to_string(),
                project: PROJECT.to_string(),
                workspace_tag: None,
            })
            .await;
        let pods = ws.src_dir().join("acme_iOS/Pods");
        std::fs::create_dir_all(&pods).unwrap();
        std::fs::write(pods.join("Manifest.lock"), lock).unwrap();
        std::fs::write(pods.join("AFoo.pod"), b"pod bytes").unwrap();
        let request = forge_proto::pods_cache::PodsCacheRequest {
            podfile_lock_sha256: key,
            podfile_checksum: "checksum-1".to_string(),
            pods_path: "acme_iOS/Pods".to_string(),
        };
        assert_eq!(
            crate::sync::pods_cache::PodsCacheStore::new(server.state.services.ctx.workspace_store.workspace_root())
                .publish(&request, &pods)
                .unwrap(),
            crate::sync::pods_cache::PublishOutcome::Published
        );
        std::fs::remove_dir_all(&pods).unwrap();

        let second = server
            .client
            .put(format!("{}/v1/sync/{PROJECT}/workspace-init", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&init_body)
            .send()
            .await
            .unwrap();
        assert_eq!(second.status(), 200);
        let second_body: serde_json::Value = second.json().await.unwrap();
        assert_eq!(second_body["podsCache"]["hit"], true, "published cache 存在且 checksum 匹配时必须命中");
        assert!(!pods.exists(), "workspace-init 只探测 cache，不应在同步前物化 Pods");

        // 命中后的真实下一步是 full 原子替换：tar 本身排除 Pods，此时 Pods 仍未物化，
        // 必须等所有同步路径结束、reserve 即将冻结构建版本时再物化。
        let full_tar = build_tar(
            &[("Podfile.lock", b"PODFILE CHECKSUM: checksum-1\n", 0o644), ("project.pbxproj", b"project", 0o644)],
        );
        let full = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/full", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .header("Content-Type", "application/x-tar")
            .body(full_tar)
            .send()
            .await
            .unwrap();
        assert_eq!(full.status(), 200, "命中后的 full 同步必须成功");
        assert!(!pods.exists(), "full 原子替换后应等待 reserve 再物化 Pods");
        let full_body: serde_json::Value = full.json().await.unwrap();
        let reserve = server
            .client
            .post(format!("{}/v1/sync/{PROJECT}/reserve", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .json(&json!({
                "jobId": "job_podscachefull0001",
                "jobSecret": "js_podscachefull0001",
                "manifestVersion": full_body["manifestVersion"]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(reserve.status(), 200, "full 后 reserve 必须成功并物化命中的 Pods");
        assert_eq!(std::fs::read(pods.join("AFoo.pod")).unwrap(), b"pod bytes", "reserve 后 Pods 必须物化");

        let manifest = server
            .client
            .get(format!("{}/v1/sync/{PROJECT}/manifest", server.base_url))
            .bearer_auth(PROJECT_TOKEN)
            .header("X-Forge-Rules-Hash", &rules_hash)
            .send()
            .await
            .unwrap();
        assert_eq!(manifest.status(), 200);
        let manifest_body: serde_json::Value = manifest.json().await.unwrap();
        let entries = manifest_body["entries"].as_array().unwrap();
        assert!(!entries.iter().any(|entry| entry["path"].as_str().is_some_and(|path| path.starts_with("acme_iOS/Pods/"))), "命中后 Pods 子树必须由 runner manifest 排除: {entries:?}");
    }

}
