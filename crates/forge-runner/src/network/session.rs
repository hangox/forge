//! D 档 T13：runner session state 与 registry（13-04 §十）。
//!
//! 一个 Iroh 连接验完 capability 后成为一个 [`RunnerSession`]：它把「这个连接被授权了哪些
//! operation、并发上限、到期时间」封装起来，供 T14 的 operation dispatch 授权。registry 维护
//! job → session 的索引（exec 构建代理靠它找到「负责这个 job 的 client 连接」）和
//! connection → session 的索引（连接关闭时精准摘除，不误删替换后的新 session）。
#![allow(dead_code)] // 已由 network/mod.rs 与 handler 接入；属性仅覆盖按平台裁剪的编译目标

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::Duration;

use forge_proto::data_plane::{
    DataErrorCode, DataOperation, DataRequestHeader, DataResponseHeader, ResponseMode,
    ResponseStatus,
};
use forge_proto::framing::{read_json_frame, write_json_frame};
use iroh::endpoint::{Connection, RecvStream, SendStream, VarInt};
use rand::RngExt;
use rand::distr::Alphanumeric;
use tokio::sync::{Mutex, Notify};

use crate::network::capability::VerifiedCapability;
use crate::network::error::SessionError;

/// 一个已建立的数据面 session（一个 Iroh 连接 = 一个 session）。
#[derive(Debug)]
pub struct RunnerSession {
    pub session_id: String,
    pub capability: VerifiedCapability,
    pub connection: Connection,
    /// T03 遗留钩子（13-07 T13）：session 建立时协商的 wire version——T14 dispatch 校验
    /// `DataRequestHeader::wire_version` 的基准是「这个 session 协商的版本」，不是全局常量。
    pub wire_version: u16,
    /// operation 并发闸（capability.limits 投影），由 handler 接入控制并发流上限。
    concurrent: Arc<tokio::sync::Semaphore>,
    #[allow(dead_code)] // 预留给后续按 operation 细粒度区分 bulk 流量限流接入
    bulk: Arc<tokio::sync::Semaphore>,
}

impl RunnerSession {
    pub fn new(
        session_id: String,
        capability: VerifiedCapability,
        connection: Connection,
        wire_version: u16,
    ) -> Arc<Self> {
        // 至少保留 1 个并发许可，防止异常 capability 下发 0 导致整个连接永久死锁。
        let concurrent = Arc::new(tokio::sync::Semaphore::new(
            capability.limits.max_concurrent_streams.max(1) as usize,
        ));
        let bulk = Arc::new(tokio::sync::Semaphore::new(
            capability.limits.max_bulk_streams.max(1) as usize,
        ));
        Arc::new(Self {
            session_id,
            capability,
            connection,
            wire_version,
            concurrent,
            bulk,
        })
    }

    /// 获取一条并发数据流许可（受 `capability.limits.max_concurrent_streams` 约束），
    /// 返回的 permit 应在 spawned 流任务结束时自动释放。
    pub async fn acquire_concurrent_permit(
        &self,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, SessionError> {
        Arc::clone(&self.concurrent)
            .acquire_owned()
            .await
            .map_err(|_| SessionError::new(DataErrorCode::Internal, "session 并发信号量已关闭"))
    }

    /// 获取一条批量数据流许可（受 `capability.limits.max_bulk_streams` 约束）。
    #[allow(dead_code)]
    pub async fn acquire_bulk_permit(
        &self,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, SessionError> {
        Arc::clone(&self.bulk)
            .acquire_owned()
            .await
            .map_err(|_| SessionError::new(DataErrorCode::Internal, "session 批量信号量已关闭"))
    }

    /// session 是否已到期（验收「session 到期拒新 stream」）。
    pub fn expired(&self, now_ms: u64) -> bool {
        now_ms >= self.capability.expires_at
    }

    /// 授权一个 operation：委托给 `VerifiedCapability::authorizes`（到期 + operation 范围）。
    pub fn authorize_operation(&self, op: DataOperation, now_ms: u64) -> Result<(), SessionError> {
        self.capability.authorizes(op, now_ms)
    }

    /// 旧 session 被同一 job 的新 session 替换时，主动 close 旧连接（13-04 §十
    /// 「旧 session close(REPLACED)」）。error_code 用 0、reason 用 `REPLACED` 标识语义。
    pub fn close_replaced(&self) {
        self.connection.close(VarInt::from(0u32), b"REPLACED");
    }

    /// capability 是否含 `proxy.tcp`（T23 exec 选择「Iroh session 优先」的判据，13-04 §14.3）。
    pub fn allows_proxy_tcp(&self) -> bool {
        self.capability.operations.contains(&DataOperation::ProxyTcp)
    }

    /// 在 session 上开一条 proxy.tcp Duplex 流（T23，13-04 §14.2）：runner `open_bi` 发
    /// `DataRequestHeader{operation=ProxyTcp, metadata{jobId,host,port}}`，等 client 回 duplex
    /// response，返回 `(SendStream, RecvStream)` 供双向 copy。jobId 权威来源是 capability
    /// （不是调用方自报）。
    pub async fn open_proxy_stream(
        &self,
        host: &str,
        port: u16,
    ) -> Result<(SendStream, RecvStream), SessionError> {
        let job_id = self.capability.job_id.as_deref().ok_or_else(|| {
            SessionError::new(DataErrorCode::CapabilityWrongJob, "workspace capability 不能开 proxy.tcp")
        })?;

        let (mut send, mut recv) = self
            .connection
            .open_bi()
            .await
            .map_err(|e| SessionError::new(DataErrorCode::Internal, format!("open_bi 失败: {e}")))?;

        let header = DataRequestHeader {
            wire_version: self.wire_version,
            request_id: new_request_id(),
            operation: DataOperation::ProxyTcp,
            body_length: 0,
            metadata: serde_json::json!({"jobId": job_id, "host": host, "port": port}),
        };
        write_json_frame(&mut send, &header)
            .await
            .map_err(|e| SessionError::new(DataErrorCode::Internal, format!("写 proxy.tcp header 失败: {e}")))?;
        // 【不 finish】proxy.tcp 是 Duplex：header 帧之后 send/recv 是原始字节隧道，send 还要
        // 继续写（finish 会关掉写侧，双向 copy 就发不出去了）。

        let resp: DataResponseHeader = read_json_frame(&mut recv)
            .await
            .map_err(|e| SessionError::new(DataErrorCode::Internal, format!("读 proxy.tcp 响应失败: {e}")))?;
        if resp.status == ResponseStatus::Error {
            return Err(SessionError::new(
                resp.code.unwrap_or(DataErrorCode::TargetConnectFailed),
                resp.message.unwrap_or_else(|| "client 拨号失败".to_string()),
            ));
        }
        // 防御：proxy.tcp 的 response 必须是 Duplex（之后是原始字节隧道），client 误回 Fixed/
        // Framed 会把 body 当字节隧道读、双向 copy 数据错乱（13-03 §13.2 步骤 7）。
        if resp.mode != ResponseMode::Duplex {
            return Err(SessionError::new(
                DataErrorCode::InvalidFrame,
                format!("proxy.tcp 响应 mode 不是 Duplex: {:?}", resp.mode),
            ));
        }
        Ok((send, recv))
    }
}

/// 生成 request id（`req_` + 12 位 alphanumeric，对齐 new_session_id）。
fn new_request_id() -> String {
    let suffix: String = rand::rng()
        .sample_iter(&Alphanumeric)
        .take(12)
        .map(char::from)
        .collect();
    format!("req_{suffix}")
}

/// session registry（13-04 §十）。
#[derive(Debug)]
pub struct SessionRegistry {
    /// job → 该 job 当前 active session（Weak：registry 不延长 session 生命周期，session 被
    /// 连接层 drop 后这里自然失效）。workspace capability 没有 jobId，不进这个索引。
    by_job: Mutex<HashMap<String, Weak<RunnerSession>>>,
    /// connection stable_id → session（Arc：连接关闭时精准摘除）。
    by_connection: Mutex<HashMap<usize, Arc<RunnerSession>>>,
    /// register 广播（复用 Notify 模式，避免 exec 侧
    /// `wait_for_job` 轮询）。
    register_notify: Notify,
}

impl SessionRegistry {
    pub fn new() -> Self {
        Self {
            by_job: Mutex::new(HashMap::new()),
            by_connection: Mutex::new(HashMap::new()),
            register_notify: Notify::new(),
        }
    }

    /// 登记一个 session。job capability 若已有同 job 的旧 session，替换之（验收「new session
    /// 替换旧」）——旧 session `close(REPLACED)`，by_job 指向新的。workspace capability 不进
    /// by_job，只进 by_connection。
    pub async fn register(&self, session: Arc<RunnerSession>) {
        let conn_id = session.connection.stable_id();
        if let Some(job_id) = &session.capability.job_id {
            let mut by_job = self.by_job.lock().await;
            if let Some(old) = by_job.get(job_id).and_then(Weak::upgrade) {
                old.close_replaced();
            }
            by_job.insert(job_id.clone(), Arc::downgrade(&session));
        }
        self.by_connection.lock().await.insert(conn_id, session);
        self.register_notify.notify_waiters();
    }

    /// 摘除一个 session——但只在它仍「是当前那个」时才摘：连接关闭回调里拿到的可能是已被
    /// 替换的旧 session，不能让它误删替换后的新 session（13-04 §十「unregister_if_current」）。
    pub async fn unregister_if_current(&self, session: &Arc<RunnerSession>) {
        let conn_id = session.connection.stable_id();
        let mut by_conn = self.by_connection.lock().await;
        if by_conn
            .get(&conn_id)
            .is_some_and(|current| Arc::ptr_eq(current, session))
        {
            by_conn.remove(&conn_id);
        }
        drop(by_conn);

        if let Some(job_id) = &session.capability.job_id {
            let mut by_job = self.by_job.lock().await;
            let is_current = by_job
                .get(job_id)
                .and_then(Weak::upgrade)
                .is_some_and(|current| Arc::ptr_eq(&current, session));
            if is_current {
                by_job.remove(job_id);
            }
        }
    }

    /// 立即查 job 的当前 session（不强等）。供单测/「此刻在不在」的场景。
    pub async fn get_job(&self, job_id: &str) -> Option<Arc<RunnerSession>> {
        self.by_job.lock().await.get(job_id).and_then(Weak::upgrade)
    }

    /// 等一个 job 的 session 出现（最多 `timeout`）——exec 构建代理用，避免「client 还没连上
    /// runner 就开跑」的 race（复用 Notify 模式：先拿 `notified()` future
    /// 再查 map，堵住「检查完发现没有」和「开始订阅通知」之间的丢通知窗口）。
    pub async fn wait_for_job(&self, job_id: &str, timeout: Duration) -> Option<Arc<RunnerSession>> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.register_notify.notified();
            if let Some(session) = self.get_job(job_id).await {
                return Some(session);
            }
            tokio::select! {
                _ = notified => {}
                _ = tokio::time::sleep_until(deadline) => return None,
            }
        }
    }

    /// 路径真值（13-06 §七）：遍历活跃 session，读每个 connection 的当前 paths snapshot。
    /// 供 `GET /debug/network` 返回「这次会话数据面走的是 relay 还是 direct ip」的真值。
    pub async fn debug_network(&self) -> Vec<DebugSession> {
        let by_conn = self.by_connection.lock().await;
        by_conn
            .values()
            .map(|session| DebugSession {
                session_id: session.session_id.clone(),
                job_id: session.capability.job_id.clone(),
                remote_endpoint_id: session.connection.remote_id().to_string(),
                paths: session
                    .connection
                    .paths()
                    .iter()
                    .map(|path| DebugSessionPath {
                        kind: if path.is_relay() { "relay" } else { "ip" },
                        addr: path.remote_addr().to_string(),
                        rtt_ms: path.rtt().as_millis() as u64,
                        selected: path.is_selected(),
                    })
                    .collect(),
            })
            .collect()
    }
}

/// 一个活跃 session 的路径真值快照（13-06 §七）。
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DebugSession {
    pub session_id: String,
    pub job_id: Option<String>,
    pub remote_endpoint_id: String,
    pub paths: Vec<DebugSessionPath>,
}

/// 一条 path 的快照。
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DebugSessionPath {
    /// "ip" 或 "relay"。
    pub kind: &'static str,
    /// relay URL（relay 路径）或 IP:port（ip 路径）——统一字段名，ip 路径没有 relayUrl。
    pub addr: String,
    pub rtt_ms: u64,
    pub selected: bool,
}

impl Default for SessionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// 生成 session id（`ses_` + 12 位 alphanumeric，对齐 manager 侧 `lib/id.ts` 与 runner 侧
/// `new_reservation_id` 的风格）。
pub fn new_session_id() -> String {
    let suffix: String = rand::rng()
        .sample_iter(&Alphanumeric)
        .take(12)
        .map(char::from)
        .collect();
    format!("ses_{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use forge_proto::data_plane::CapabilityLimits;
    use forge_proto::generated::data_capability_payload::DataCapabilityPayloadScope;
    use iroh::SecretKey;

    fn test_capability(
        job_id: Option<&str>,
        operations: Vec<DataOperation>,
        expires_at: u64,
    ) -> VerifiedCapability {
        VerifiedCapability {
            capability_id: "cap_test000001".into(),
            scope: if job_id.is_some() {
                DataCapabilityPayloadScope::Job
            } else {
                DataCapabilityPayloadScope::Workspace
            },
            client_endpoint_id: SecretKey::generate().public(),
            project_id: "prj_test000001".into(),
            workspace_tag: None,
            project: "proj".into(),
            job_id: job_id.map(|s| s.to_string()),
            operations,
            limits: CapabilityLimits {
                max_concurrent_streams: 8,
                max_bulk_streams: 4,
                max_request_bytes: 1024,
            },
            expires_at,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn register_replaces_old_session_for_same_job() {
        let (c1, _c2, _e1, _e2) = connect_pair().await;
        let (c3, _c4, _e3, _e4) = connect_pair().await;
        let registry = SessionRegistry::new();

        let s_old = RunnerSession::new(
            "ses_old000001".into(),
            test_capability(Some("job_x"), vec![DataOperation::JobLogs], 10_000),
            c1,
            1,
        );
        let s_new = RunnerSession::new(
            "ses_new000001".into(),
            test_capability(Some("job_x"), vec![DataOperation::JobLogs], 20_000),
            c3,
            1,
        );

        registry.register(s_old).await;
        registry.register(s_new.clone()).await;

        let current = registry.get_job("job_x").await.expect("job 应有当前 session");
        assert!(
            Arc::ptr_eq(&current, &s_new),
            "同一 job 的新 session 必须替换旧的（by_job 指向新 session）"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unregister_if_current_does_not_remove_replaced_session() {
        let (c1, _c2, _e1, _e2) = connect_pair().await;
        let (c3, _c4, _e3, _e4) = connect_pair().await;
        let registry = SessionRegistry::new();

        let s_old = RunnerSession::new(
            "ses_old000002".into(),
            test_capability(Some("job_y"), vec![DataOperation::JobLogs], 10_000),
            c1,
            1,
        );
        let s_new = RunnerSession::new(
            "ses_new000002".into(),
            test_capability(Some("job_y"), vec![DataOperation::JobLogs], 20_000),
            c3,
            1,
        );

        registry.register(s_old.clone()).await;
        registry.register(s_new.clone()).await;

        // 旧连接关闭回调触发旧 session 的 unregister，不得误删已替换的新 session。
        registry.unregister_if_current(&s_old).await;

        let current = registry.get_job("job_y").await.expect("job 应仍有当前 session");
        assert!(
            Arc::ptr_eq(&current, &s_new),
            "旧 session 的 unregister 不应误删替换后的新 session"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unregister_if_current_removes_current_session() {
        let (c1, _c2, _e1, _e2) = connect_pair().await;
        let registry = SessionRegistry::new();

        let s = RunnerSession::new(
            "ses_cur000001".into(),
            test_capability(Some("job_z"), vec![DataOperation::JobLogs], 10_000),
            c1,
            1,
        );
        registry.register(s.clone()).await;
        registry.unregister_if_current(&s).await;

        assert!(
            registry.get_job("job_z").await.is_none(),
            "当前 session 的 unregister 应摘除 by_job 索引"
        );
    }

    /// 用两个本地 Endpoint + 内存地址查找直连出一对 `Connection`（不触真实网络/relay）。Endpoint
    /// 一并返回，测试必须持有它们到结束——Connection 依赖 Endpoint 存活。
    async fn connect_pair() -> (Connection, Connection, iroh::Endpoint, iroh::Endpoint) {
        use iroh::address_lookup::MemoryLookup;
        use iroh::endpoint::presets;
        const TEST_ALPN: &[u8] = b"forge/session-test";

        let disco = MemoryLookup::new();
        let ep1 = iroh::Endpoint::builder(presets::Minimal)
            .address_lookup(disco.clone())
            .alpns(vec![TEST_ALPN.to_vec()])
            .bind_addr("127.0.0.1:0")
            .expect("bind_addr ep1")
            .bind()
            .await
            .expect("bind ep1");
        let ep2 = iroh::Endpoint::builder(presets::Minimal)
            .address_lookup(disco.clone())
            .alpns(vec![TEST_ALPN.to_vec()])
            .bind_addr("127.0.0.1:0")
            .expect("bind_addr ep2")
            .bind()
            .await
            .expect("bind ep2");
        // 把两个 endpoint 的地址注册进内存查找表，让 connect(EndpointId) 能解析出直连地址。
        disco.add_endpoint_info(ep1.addr());
        disco.add_endpoint_info(ep2.addr());

        // connect 和 accept 必须并发：connect 的握手要等 ep2 的 accept 响应，顺序 await 会死锁。
        let (conn1, conn2) = tokio::join!(
            ep1.connect(ep2.id(), TEST_ALPN),
            async {
                let incoming = ep2.accept().await.expect("ep2 accept");
                let accepting = incoming.accept().expect("accept incoming");
                accepting.await.expect("await accepting")
            }
        );
        let conn1 = conn1.expect("connect ep2");

        (conn1, conn2, ep1, ep2)
    }

    /// T23：open_proxy_stream 发的 header 格式（operation=proxy.tcp + metadata{jobId,host,port}）
    /// 必须跟 client 侧约定一致（13-03 §13.2 步骤 3），并正确等待 duplex response。
    #[tokio::test(flavor = "multi_thread")]
    async fn open_proxy_stream_发_header_格式正确_等_duplex_response() {
        use forge_proto::data_plane::{DataRequestHeader, DataResponseHeader, ResponseMode, ResponseStatus};
        use forge_proto::framing::{read_json_frame, write_json_frame};

        let (client_conn, runner_conn, _e1, _e2) = connect_pair().await;

        let cap = test_capability(Some("job_x"), vec![DataOperation::ProxyTcp], u64::MAX);
        let session = RunnerSession::new("ses_test000003".into(), cap, runner_conn.clone(), 1);
        assert!(session.allows_proxy_tcp(), "含 proxy.tcp 的 capability 应 allows_proxy_tcp");

        // client 侧：accept_bi 读 header → 断言格式 → 回 duplex response → 保持连接直到 runner 读完。
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let client_task = tokio::spawn(async move {
            let (mut send, mut recv) = client_conn.accept_bi().await.expect("client accept_bi");
            let header: DataRequestHeader = read_json_frame(&mut recv).await.expect("读 header");
            assert_eq!(header.operation, DataOperation::ProxyTcp);
            assert_eq!(header.metadata["jobId"], "job_x");
            assert_eq!(header.metadata["host"], "example.com");
            assert_eq!(header.metadata["port"], 443);
            let resp = DataResponseHeader {
                request_id: header.request_id,
                status: ResponseStatus::Ok,
                mode: ResponseMode::Duplex,
                body_length: None,
                code: None,
                message: None,
                metadata: serde_json::json!({}),
            };
            write_json_frame(&mut send, &resp).await.expect("回 duplex response");
            // 保持 client_conn 活着（response 传输完 + runner 读完），等 runner 侧信号再 drop。
            let _ = done_rx.await;
        });

        // runner 侧：open_proxy_stream（不 finish，之后是 duplex 字节隧道）。
        let (_send, _recv) = session
            .open_proxy_stream("example.com", 443)
            .await
            .expect("open_proxy_stream 应成功");
        let _ = done_tx.send(());
        client_task.await.expect("client 侧任务");
    }
}
