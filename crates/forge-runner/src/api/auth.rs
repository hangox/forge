//! 入站同步组的鉴权：`project_token` → `project_id`，靠 manager 的 `POST /v1/auth/verify`
//! 校验——runner 自己没有 token 表，token 的真相在 manager 的 tokens 表里
//! （docs/runner/02「鉴权模型」）。manager 侧路由已实现（`manager/src/routes/auth.ts`）。
//! 这是 HTTP 数据面（`api/sync.rs`/`api/git.rs`）唯一的鉴权路径——Iroh 数据面走
//! capability（`network/capability.rs`），不经过这里。
//!
//! 【2026-08-25 改名记录，别再让这个坑重演】本模块（连同 [`AuthedProject`]/[`ProjectAuth`]/
//! [`RequestIdentity`]）原名都带 `Device`：`AuthedDevice`/`DeviceAuth`，`RequestIdentity`
//! 也曾经有一个叫 `device_id` 的字段。但身份模型改造（457fc96）早就把 client 发的 Bearer
//! token 从 device token 换成了 project token——`crates/forge-client` 的 `Credentials`
//! 现在只剩 `endpoint_id`，**根本不可能再发出 device token**。旧名字 + 旧代码只认
//! `kind=device` 的组合，导致 HTTP 数据面（`mode=http-only`、以及 `PreferIroh` 失败后的
//! 降级）**全部收到 BAD_TOKEN**——这是 iroh-advisor 核实、被 team-lead 定为"卡着真机部署"
//! 的优先修复项（见 docs/testing/09-fast-follow-待办.md §⑫.2）。这次把名字和语义一起改
//! 干净：manager `/v1/auth/verify` 新增 `kind='project'` 分支，这里改成只认这个分支。
//!
//! 【缓存语义，对齐 reviewer 核对三份文档后拍板的契约（scratchpad/auth-verify-contract.md）】
//! 正负缓存共用同一个 `CacheEntry`/`HashMap`（决定 1：两个结构=两处过期两处清理，没有
//! 换来任何好处），60s 正 / 10s 负。**负缓存只在"问到了一个确定答案"时才落**——manager
//! 明确回 401（`AuthVerifyOutcome::BadToken`）或明确回 200 但 kind 不是 project（token 类型
//! 收窄，决定 2：连错误码都不单独区分，统一 `BAD_TOKEN`，避免把"类型不对"泄露成"这是个
//! 真 token"的信号）都算确定答案；**网络错误/manager 不可达/意料之外的状态码是"没问到"，
//! 不落负缓存**——拿一次基础设施故障去负缓存一个可能完全合法的 token，比多问 manager
//! 几次更糟，这条区分之前的版本没做对（`ManagerClient::verify_token` 原来把 401 和
//! 网络错误混进同一个 `Err` 分支，`ProjectAuth::verify()` 因此把两者都落了负缓存），已修——
//! 见 `mgr/client.rs::verify_token` 的 `AuthVerifyOutcome` 拆分。
//!
//! `/debug/*` 的 admin 校验（决定 3：正负缓存跟这里完全一样，不单独设计一套）尚未实现。
//! `/debug/network` 端点本身已经存在，但当前只由 runner 的 `debug_endpoints` 配置开关控制，
//! 默认 404，尚未接 admin token；补鉴权时应复用这里的 `ProjectAuth`/`CacheEntry` 机制，不要另起一份。
//!
//! ⚠️ **实现这段校验前，先看 `docs/testing/09-fast-follow-待办.md` §⑲**：当前 runner/project
//! token 的 role 只由 manager 侧记录，runner 数据面暂不消费 role；page token 可能是 readonly，
//! 也不应被 runner 当作 admin。若未来给 `/debug/*` 加 `if role == "admin"`，必须先确认实际
//! token 类型、存储位置和调用方，再决定是否复用这条校验，不能把历史上的"三种 token 恒 admin"
//! 当成当前事实。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use forge_proto::generated::auth_verify_response::AuthVerifyResponseKind;
use tokio::sync::Mutex;

use crate::mgr::{AuthVerifyOutcome, ManagerClient};

const POSITIVE_TTL: Duration = Duration::from_secs(60);
const NEGATIVE_TTL: Duration = Duration::from_secs(10);

enum CacheEntry {
    Verified { project_id: String, at: Instant },
    Rejected { at: Instant },
}

pub struct ProjectAuth {
    mgr: Arc<ManagerClient>,
    runner_token: Arc<String>,
    cache: Mutex<HashMap<String, CacheEntry>>,
}

#[derive(Debug)]
pub enum AuthError {
    /// 请求没带 `Authorization: Bearer <project_token>`，或格式不对——本地就能判，不用问 manager。
    MissingHeader,
    /// manager 明确拒绝了这个 token（401 BAD_TOKEN），或者 token 有效但不是 project 类型
    /// （比如拿 device/page token 来同步）——命中负缓存也是这个分支。**这是"问到了确定答案"**。
    Rejected,
    /// 网络错误、manager 不可达、或返回了意料之外的状态码——**这是"没问到"，不是"问到了
    /// 答案是否"**：跟 [`AuthError::Rejected`] 分开是这批的重点（见文件头），因为只有前者
    /// 才适合落负缓存，这里不会。对调用方（同步路由）而言两者现在都必须让这次请求失败，
    /// HTTP 状态码也不同（502 vs 401，见下面的 `IntoResponse`），语义没有合并成一个。
    ManagerUnreachable,
}

impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        let (status, msg) = match self {
            AuthError::MissingHeader => (StatusCode::UNAUTHORIZED, "缺少 Authorization: Bearer <project_token>"),
            AuthError::Rejected => (StatusCode::UNAUTHORIZED, "project_token 无效"),
            AuthError::ManagerUnreachable => (StatusCode::BAD_GATEWAY, "无法向 manager 校验 project_token"),
        };
        (status, msg).into_response()
    }
}

impl ProjectAuth {
    pub fn new(mgr: Arc<ManagerClient>, runner_token: Arc<String>) -> Self {
        Self { mgr, runner_token, cache: Mutex::new(HashMap::new()) }
    }

    /// 校验一个 project_token，返回 project_id。命中正缓存直接返回；命中负缓存直接拒绝
    /// （负缓存的意义就是不让一个坏 token 被反复拿去问 manager）；都未命中才真正出站问
    /// manager，结果按 verified/rejected 落进对应缓存。
    pub async fn verify(&self, project_token: &str) -> Result<String, AuthError> {
        {
            let cache = self.cache.lock().await;
            match cache.get(project_token) {
                Some(CacheEntry::Verified { project_id, at }) if at.elapsed() < POSITIVE_TTL => {
                    return Ok(project_id.clone());
                }
                Some(CacheEntry::Rejected { at }) if at.elapsed() < NEGATIVE_TTL => {
                    return Err(AuthError::Rejected);
                }
                _ => {} // 未命中或已过期，往下走真正校验
            }
        }

        match self.mgr.verify_token(&self.runner_token, project_token).await {
            // manager 明确回了"这个 token 有效，是 project 类型"——确定答案，落正缓存。
            Ok(AuthVerifyOutcome::Verified(resp)) if matches!(resp.kind, AuthVerifyResponseKind::Project) && resp.project_id.is_some() => {
                let project_id = (*resp.project_id.expect("已经在 guard 里判过 is_some")).clone();
                self.cache
                    .lock()
                    .await
                    .insert(project_token.to_string(), CacheEntry::Verified { project_id: project_id.clone(), at: Instant::now() });
                Ok(project_id)
            }
            // manager 200 但 kind=device/page：manager 认得这个 token 且明确给出了答案
            // （"它不是 project"），这同样是确定答案——落负缓存的理由跟下面的 BadToken
            // 一样，都是"问到了，答案是否"，不是"没问到"。旧 device token 走这个分支被拒
            // 是有意的：HTTP 数据面现在只认 project 身份（见文件头 2026-08-25 改名记录）。
            Ok(AuthVerifyOutcome::Verified(_)) => {
                self.cache.lock().await.insert(project_token.to_string(), CacheEntry::Rejected { at: Instant::now() });
                Err(AuthError::Rejected)
            }
            // manager 明确回了 401——同样是确定答案，落负缓存。
            Ok(AuthVerifyOutcome::BadToken) => {
                self.cache.lock().await.insert(project_token.to_string(), CacheEntry::Rejected { at: Instant::now() });
                Err(AuthError::Rejected)
            }
            // 【reviewer 核对契约后指出的真缺口，已修】网络错误 / manager 不可达 / 意料之外
            // 的状态码——这是"没问到"，不是"问到了答案是否"，**不能落负缓存**：把一次
            // 基础设施故障当成"这个 token 无效"缓存 10s，会让一个可能完全合法的 token 在
            // 这 10s 内被无辜拒绝，比"多问 manager 几次"更糟（这正是负缓存要防的"打穿"跟
            // "错误地惩罚无辜 token"之间的界线）。不落缓存的代价只是下一次请求会再问一次
            // manager，成本对称，不是白板一片。
            Err(err) => {
                tracing::warn!(error = %err, "校验 project_token 失败——manager 不可达或返回意外状态，不落负缓存，下次请求会重新问一次");
                Err(AuthError::ManagerUnreachable)
            }
        }
    }
}

/// 供同步组路由用的 extractor：`async fn handler(AuthedProject(project_id): AuthedProject, ...)`。
/// `api/sync.rs`/`api/git.rs` 的入站端点都用它做 HTTP 数据面兜底路径的鉴权。
#[derive(Debug)]
pub struct AuthedProject(pub String);

impl FromRequestParts<Arc<super::AppState>> for AuthedProject {
    type Rejection = AuthError;

    async fn from_request_parts(parts: &mut Parts, state: &Arc<super::AppState>) -> Result<Self, Self::Rejection> {
        let value = parts.headers.get(header::AUTHORIZATION).ok_or(AuthError::MissingHeader)?;
        let value = value.to_str().map_err(|_| AuthError::MissingHeader)?;
        let token = value.strip_prefix("Bearer ").ok_or(AuthError::MissingHeader)?;
        let project_id = state.project_auth.verify(token).await?;
        Ok(AuthedProject(project_id))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;

    /// 起一个手写最小 HTTP/1.1 假 manager：每次 `POST /v1/auth/verify` 都调一次 `respond`
    /// 拿到 (status, body)，`hits` 记真实打到它的次数——用于断言缓存有没有生效（不该被
    /// 打第二次），也用于模拟"manager 返回一个意料之外的状态码"（回 404，代表 manager
    /// 不可达/协议不匹配这一类，不是"这个 token 无效"那种确定答案）。
    fn spawn_fake_manager(hits: Arc<AtomicUsize>, respond: impl Fn(usize) -> (u16, String) + Send + Sync + 'static) -> std::net::SocketAddr {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let listener = TcpListener::from_std(listener).unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                let n = hits.fetch_add(1, Ordering::SeqCst);
                let (status, body) = respond(n);
                tokio::spawn(async move {
                    read_request(&mut socket).await;
                    write_response(&mut socket, status, &body).await;
                });
            }
        });
        addr
    }

    async fn read_request(socket: &mut TcpStream) {
        // 测试只关心"打没打到、打了几次"，不解析请求内容——但必须把请求读净（含
        // Content-Length 声明的 body）才能回响应，否则紧接着关连接会让客户端那头的写入
        // 撞上 broken pipe，干扰的是我们不关心的细节（跟 exec/mod.rs 测试里的同款理由一致）。
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        let headers_end = loop {
            let n = socket.read(&mut chunk).await.expect("读取请求失败");
            assert!(n > 0, "连接在读完请求头之前被对端关闭");
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let header_text = String::from_utf8_lossy(&buf[..headers_end]).to_string();
        let content_length: usize = header_text
            .lines()
            .find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().to_string()))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut body_read = buf.len() - headers_end;
        while body_read < content_length {
            let n = socket.read(&mut chunk).await.expect("读取请求体失败");
            assert!(n > 0, "连接在读完请求体之前被对端关闭");
            body_read += n;
        }
    }

    async fn write_response(socket: &mut TcpStream, status: u16, body: &str) {
        let status_text = if status == 200 { "OK" } else { "Not Found" };
        let response = format!(
            "HTTP/1.1 {status} {status_text}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = socket.write_all(response.as_bytes()).await;
        let _ = socket.shutdown().await;
    }

    /// manager 返回一个意料之外的状态码（这里用 404 模拟——历史上是"端点还没实现"，现在更
    /// 泛化地代表"任何不是 2xx/401 的响应"）时，`ProjectAuth::verify()` 必须显式失败，不能
    /// 静默放行——这条测试就是"证明它不是摆设"。
    #[tokio::test]
    async fn verify_fails_hard_on_unexpected_manager_response() {
        let hits = Arc::new(AtomicUsize::new(0));
        let addr = spawn_fake_manager(hits.clone(), |_| (404, r#"{"error":"not found","code":"NOT_FOUND"}"#.to_string()));

        let mgr = Arc::new(ManagerClient::new(format!("http://{addr}")));
        let project_auth = ProjectAuth::new(mgr, Arc::new("test-runner-token".to_string()));

        let result = project_auth.verify("some-project-token").await;

        assert!(
            matches!(result, Err(AuthError::ManagerUnreachable)),
            "manager 返回意料之外的状态码时必须显式失败，不能静默放行——实际结果: {result:?}"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1, "应该真的打了一次 manager，不是本地判断出的失败");
    }

    /// 【auth-verify-contract.md 决定 1 的关键性质，之前的实现没做对】"没问到答案"（网络错误/
    /// 意料之外的状态码）不应该落负缓存——跟"问到了答案是否"（401/kind 不对）要严格分开。
    /// 用同一个 token 连续 verify() 两次，两次都应该真的打 manager（不能第二次从"负缓存"里
    /// 拿到一个假的拒绝），因为这个 token 从来没有被 manager 明确拒绝过，只是两次都没问到。
    #[tokio::test]
    async fn verify_does_not_negative_cache_transient_failures() {
        let hits = Arc::new(AtomicUsize::new(0));
        let addr = spawn_fake_manager(hits.clone(), |_| (404, r#"{"error":"not found","code":"NOT_FOUND"}"#.to_string()));

        let mgr = Arc::new(ManagerClient::new(format!("http://{addr}")));
        let project_auth = ProjectAuth::new(mgr, Arc::new("test-runner-token".to_string()));

        let first = project_auth.verify("some-project-token").await;
        let second = project_auth.verify("some-project-token").await;

        assert!(matches!(first, Err(AuthError::ManagerUnreachable)));
        assert!(matches!(second, Err(AuthError::ManagerUnreachable)));
        assert_eq!(hits.load(Ordering::SeqCst), 2, "瞬时失败不该落负缓存——第二次应该重新打一次 manager，不是命中一个假的拒绝缓存");
    }

    /// 跟上一条对称：manager 明确回 401（这才是真正的"问到了，答案是否"）时，必须落负缓存——
    /// 同一个 token 连续 verify() 两次，第二次应该直接从缓存拒绝，不再打 manager。
    #[tokio::test]
    async fn verify_negative_caches_explicit_bad_token_response() {
        let hits = Arc::new(AtomicUsize::new(0));
        let addr = spawn_fake_manager(hits.clone(), |_| (401, r#"{"error":"invalid","code":"BAD_TOKEN"}"#.to_string()));

        let mgr = Arc::new(ManagerClient::new(format!("http://{addr}")));
        let project_auth = ProjectAuth::new(mgr, Arc::new("test-runner-token".to_string()));

        let first = project_auth.verify("bad-token").await;
        let second = project_auth.verify("bad-token").await;

        assert!(matches!(first, Err(AuthError::Rejected)), "manager 明确 401 时应该是 Rejected，不是 ManagerUnreachable: {first:?}");
        assert!(matches!(second, Err(AuthError::Rejected)));
        assert_eq!(hits.load(Ordering::SeqCst), 1, "manager 明确拒绝过的 token，第二次应该命中负缓存，不用再问一次 manager");
    }

    /// 【任务插入优先修复的核心断言】HTTP 数据面兜底路径现在必须能用 project token 通过鉴权——
    /// 撤销 manager 侧 kind='project' 分支或这里 match 的 `AuthVerifyResponseKind::Project`
    /// 分支中的任意一个，这条测试都会失败。这是本轮修的那个真缺口的直接回归防护。
    #[tokio::test]
    async fn verify_succeeds_and_caches_when_manager_confirms_project_token() {
        let hits = Arc::new(AtomicUsize::new(0));
        let addr = spawn_fake_manager(hits.clone(), |_| {
            (200, json!({ "kind": "project", "role": "admin", "deviceId": null, "projectId": "prj_k3jf9s02mfk1" }).to_string())
        });

        let mgr = Arc::new(ManagerClient::new(format!("http://{addr}")));
        let project_auth = ProjectAuth::new(mgr, Arc::new("test-runner-token".to_string()));

        let first = project_auth.verify("good-token").await.expect("manager 确认有效的 project token 应该校验通过");
        assert_eq!(first, "prj_k3jf9s02mfk1");

        // 正缓存生效：第二次校验同一个 token 不应该再打一次 manager。
        let second = project_auth.verify("good-token").await.expect("缓存命中也应该返回同样的结果");
        assert_eq!(second, "prj_k3jf9s02mfk1");
        assert_eq!(hits.load(Ordering::SeqCst), 1, "正缓存生效时不应该第二次打 manager");
    }

    /// 【2026-08-29 随 M0 改写（docs/design/16 §M0-b）：语义从"解析成功但拒绝"变成"解析失败"】
    /// M0 把 `AuthVerifyResponse` 的 `device` 枚举值从 schema 删掉后，一个（只会由**旧版**
    /// manager 发出的）`kind=device` 响应在 runner 侧不再能解析——生成的类型里没有这个变体，
    /// 结果是 `ManagerUnreachable`（manager 客户端把它归类为"响应不符合协议"），而不是旧测试
    /// 断言的 `Rejected`。这不是回归：两种结局**都拒绝放行**（拿不到 project 身份 ⇒ 后续所有
    /// project 鉴权的端点不可用），且 M0 的前提是两端同步发、无混合版本窗口（D-9）——
    /// 真正该防的是"device 响应被当成 project 身份放行"，两种结局都不会。
    /// 这条测试改锁定新事实：device-kind 响应**解析失败且不放行**。若有人把解析放宽到
    /// "未知 kind 当 project"，这里会先红。
    #[tokio::test]
    async fn verify_never_authenticates_a_device_kind_response() {
        let hits = Arc::new(AtomicUsize::new(0));
        let addr = spawn_fake_manager(hits.clone(), |_| {
            (200, json!({ "kind": "device", "role": "readonly", "deviceId": "dev_k3jf9s02mfk1", "projectId": null }).to_string())
        });

        let mgr = Arc::new(ManagerClient::new(format!("http://{addr}")));
        let project_auth = ProjectAuth::new(mgr, Arc::new("test-runner-token".to_string()));

        let result = project_auth.verify("device-token").await;

        assert!(result.is_err(), "kind=device 的响应绝不能解析出 project 身份: {result:?}");
        assert!(
            matches!(result, Err(AuthError::ManagerUnreachable)),
            "M0 后 device 枚举已从 schema 删除，runner 侧应解析失败（ManagerUnreachable），不是 Rejected: {result:?}"
        );
    }

    #[tokio::test]
    async fn verify_rejects_page_token_even_when_manager_recognizes_it() {
        // manager 认得这个 token（比如它是一个 page/分享 token），但它不是 project_token——
        // 协议层校验通过不等于语义正确，这里必须显式拒绝，不能因为"manager 说 OK"就放行。
        let hits = Arc::new(AtomicUsize::new(0));
        let addr = spawn_fake_manager(hits.clone(), |_| {
            (200, json!({ "kind": "page", "role": "readonly", "deviceId": null, "projectId": null }).to_string())
        });

        let mgr = Arc::new(ManagerClient::new(format!("http://{addr}")));
        let project_auth = ProjectAuth::new(mgr, Arc::new("test-runner-token".to_string()));

        let result = project_auth.verify("page-token").await;

        assert!(matches!(result, Err(AuthError::Rejected)), "kind=page 的 token 必须被拒绝，即使 manager 认得它: {result:?}");
    }

    /// `AuthedProject` extractor 本身（不经过真实 axum 请求）：验证它正确读 `Authorization`
    /// 头、拼出 `ProjectAuth::verify()` 的调用，而不是一段没人真正跑过的接线代码。
    #[tokio::test]
    async fn authed_project_extractor_reads_bearer_header_and_delegates_to_project_auth() {
        let hits = Arc::new(AtomicUsize::new(0));
        let addr = spawn_fake_manager(hits.clone(), |_| {
            (200, json!({ "kind": "project", "role": "admin", "deviceId": null, "projectId": "prj_k3jf9s02mfk1" }).to_string())
        });
        let mgr = Arc::new(ManagerClient::new(format!("http://{addr}")));
        let state = Arc::new(super::super::AppState {
            runner_id: "run_test0000000000".to_string(),
            epoch: 1,
            max_concurrent: 1,
            active_jobs: crate::exec::new_active_jobs(),
            workspace_root: std::env::temp_dir(),
            manager_reachable: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            project_auth: ProjectAuth::new(mgr.clone(), Arc::new("test-runner-token".to_string())),
            services: Arc::new(crate::services::Services::new(Arc::new(crate::services::ServiceContext {
                runner_id: "run_test0000000000".to_string(),
                workspace_store: Arc::new(crate::sync::WorkspaceStore::new(std::env::temp_dir())),
                git_repos: Arc::new(crate::gitbase::GitRepoStore::new(std::env::temp_dir())),
                mgr,
                runner_token: Arc::new("test-runner-token".to_string()),
                log_dir: std::env::temp_dir(),
                log_broadcast: Arc::new(crate::exec::logs::LogBroadcastRegistry::new()),
                    owner: crate::ownership::WorkspaceOwner::default(),
                limits: crate::services::ServiceLimits {
                    max_sync_bytes: 2 * 1024 * 1024 * 1024,
                    max_entries: 200_000,
                    max_expanded_bytes: 8 * 1024 * 1024 * 1024,
                },
                artifact_codec: Arc::new(crate::exec::artifact_codec::ArtifactCodec::with_defaults(
                    &std::env::temp_dir().join(format!("forge-auth-test-codec-{}", std::process::id())),
                )),
            }))),
        sessions: None,
        debug_endpoints: false,
        });

        let request = axum::http::Request::builder().header(header::AUTHORIZATION, "Bearer good-token").body(()).unwrap();
        let (mut parts, ()) = request.into_parts();

        let AuthedProject(project_id) = AuthedProject::from_request_parts(&mut parts, &state).await.expect("带合法 Bearer 头应该校验通过");
        assert_eq!(project_id, "prj_k3jf9s02mfk1");

        // 没带 Authorization 头：必须在本地就被拒绝，不该走到 ProjectAuth::verify()（不打 manager）。
        let request_no_auth = axum::http::Request::builder().body(()).unwrap();
        let (mut parts_no_auth, ()) = request_no_auth.into_parts();
        let rejected = AuthedProject::from_request_parts(&mut parts_no_auth, &state).await;
        assert!(matches!(rejected, Err(AuthError::MissingHeader)), "缺 Authorization 头应该是 MissingHeader: {rejected:?}");
        assert_eq!(hits.load(Ordering::SeqCst), 1, "缺头的请求不该多打一次 manager（应该在本地就短路）");
    }
}
