//! D 档 T13：Iroh 数据面 handler（13-04 §9.2）。
//!
//! 每个 Iroh 连接到达后：accept 第一条 control stream → 读 `SessionOpen` → 验 capability →
//! 登记 session → 回 `SessionAccepted`。之后进入「accept 新 stream」循环：T13 只做「session 到期
//! 拒新 stream」（验收第 4 条），真正的 operation dispatch（读 `DataRequestHeader` + 授权 + 调
//! service）是 T14，在循环里留了接入点。
#![allow(dead_code)] // 已由 network/mod.rs 构造并挂入 Router；属性仅覆盖按平台裁剪的编译目标

use std::sync::Arc;
use std::time::Duration;

use forge_proto::data_plane::{
    ClientControlFrame, DataErrorCode, RunnerControlFrame, DATA_PLANE_WIRE_VERSION,
};
use forge_proto::framing::{read_json_frame, write_json_frame};
use iroh::endpoint::Connection;
use iroh::protocol::{AcceptError, ProtocolHandler};

use crate::exec::now_millis;
use crate::network::capability::CapabilityVerifier;
use crate::network::dispatch::dispatch_client_stream;
use crate::network::error::SessionError;
use crate::network::session::{RunnerSession, SessionRegistry, new_session_id};
use crate::services::Services;

/// Iroh 数据面 handler：挂到 Router 上，每个 ALPN 匹配的连接走 `accept`。
pub struct ForgeDataHandler {
    sessions: Arc<SessionRegistry>,
    verifier: Arc<CapabilityVerifier>,
    services: Arc<Services>,
    session_auth_timeout: Duration,
}

// ProtocolHandler 要求 Debug；`services` 是共享业务状态、Debug 展开无意义（且 Services 未
// derive Debug），这里跳过它只打印会话/验签/超时。
impl std::fmt::Debug for ForgeDataHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ForgeDataHandler")
            .field("sessions", &self.sessions)
            .field("verifier", &self.verifier)
            .field("session_auth_timeout", &self.session_auth_timeout)
            .finish_non_exhaustive()
    }
}

impl ForgeDataHandler {
    pub fn new(
        sessions: Arc<SessionRegistry>,
        verifier: Arc<CapabilityVerifier>,
        services: Arc<Services>,
        session_auth_timeout: Duration,
    ) -> Self {
        Self {
            sessions,
            verifier,
            services,
            session_auth_timeout,
        }
    }

    /// 13-04 §9.2 的 accept 流程（步骤 1-6 + 到期拒新 stream + unregister）。
    async fn accept_connection(&self, connection: Connection) -> Result<(), SessionError> {
        let remote = connection.remote_id();

        // 1. accept 第一条 control stream（session_auth_timeout 内，防对端只连不发挂死）。
        let (mut send, mut recv) = tokio::time::timeout(
            self.session_auth_timeout,
            connection.accept_bi(),
        )
        .await
        .map_err(|_| SessionError::new(DataErrorCode::Internal, "等待 control stream 超时"))?
        .map_err(|e| SessionError::new(DataErrorCode::Internal, format!("accept_bi 失败: {e}")))?;

        // 2. 读 SessionOpen（必须是第一条控制帧）。
        let frame: ClientControlFrame = read_json_frame(&mut recv)
            .await
            .map_err(|e| SessionError::new(DataErrorCode::InvalidFrame, format!("读 SessionOpen 失败: {e}")))?;
        let (wire_version, capability_token) = match frame {
            ClientControlFrame::SessionOpen {
                wire_version,
                capability,
                client_nonce: _,
            } => (wire_version, capability),
            _ => {
                return Err(SessionError::new(
                    DataErrorCode::InvalidFrame,
                    "首个控制帧必须是 SessionOpen",
                ));
            }
        };

        // 3. session wire version 必须等于数据面版本（T03 钩子：session 协商版本）。T13 阶段
        //    协商版本就是全局版本 1，等将来多版本协商时这里改成「跟 manager parameters 对齐」。
        if wire_version != DATA_PLANE_WIRE_VERSION {
            return Err(SessionError::new(
                DataErrorCode::ProtocolVersion,
                format!("session wire_version {wire_version} 不等于 {DATA_PLANE_WIRE_VERSION}"),
            ));
        }

        // 4. 验 capability（签名 + 语义字段）。
        let verified = self
            .verifier
            .verify(&capability_token, remote, now_millis())
            .await?;

        // 5. 建 session + 登记（同 job 的新 session 替换旧的）。
        let session = RunnerSession::new(new_session_id(), verified, connection.clone(), wire_version);
        self.sessions.register(session.clone()).await;

        // 6. 回 SessionAccepted。
        let accepted = RunnerControlFrame::SessionAccepted {
            session_id: session.session_id.clone(),
            expires_at: session.capability.expires_at,
            accepted_operations: session.capability.operations.clone(),
            limits: session.capability.limits,
        };
        write_json_frame(&mut send, &accepted)
            .await
            .map_err(|e| SessionError::new(DataErrorCode::Internal, format!("回 SessionAccepted 失败: {e}")))?;

        // 7. loop：accept 后续 stream。到期只拒新stream，不额外读header来补日志字段。
        // 每个session只记首次过期拒绝，避免旧client反复开流刷屏；所有拒绝响应仍逐流发送。
        let mut expiry_reported = false;
        loop {
            tokio::select! {
                result = connection.accept_bi() => {
                    let (mut s, r) = match result {
                        Ok(x) => x,
                        Err(_) => break, // 连接关闭 / 流结束
                    };
                    let now_ms = now_millis();
                    if session.expired(now_ms) {
                        if !expiry_reported {
                            tracing::warn!(
                                session_id = %session.session_id,
                                remote_endpoint_id = %remote,
                                stream_id = %r.id(),
                                code = ?DataErrorCode::CapabilityExpired,
                                expires_at_ms = session.capability.expires_at,
                                observed_at_ms = now_ms,
                                "session 已到期，拒绝新数据流"
                            );
                            expiry_reported = true;
                        }
                        let _ = write_json_frame(&mut s, &RunnerControlFrame::SessionRejected {
                            code: DataErrorCode::CapabilityExpired,
                            message: "session 已到期".to_string(),
                            retryable: false,
                        })
                        .await;
                        continue;
                    }
                    // T14：受并发信号量门控，tokio::spawn 并发分发 operation stream，消除单连接队头阻塞。
                    let permit = tokio::select! {
                        res = session.acquire_concurrent_permit() => match res {
                            Ok(permit) => permit,
                            Err(_) => break,
                        },
                        _ = connection.closed() => break,
                    };
                    let session_cloned = session.clone();
                    let services_cloned = self.services.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        dispatch_client_stream(session_cloned, services_cloned, s, r).await;
                    });
                }
                _ = connection.closed() => break,
            }
        }

        // 10. 连接结束，摘除 session（只在仍是当前 session 时）。
        self.sessions.unregister_if_current(&session).await;
        Ok(())
    }
}

impl ProtocolHandler for ForgeDataHandler {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        self.accept_connection(connection)
            .await
            .map_err(AcceptError::from_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use forge_proto::capability::signing_input;
    use iroh::SecretKey;
    use serde_json::json;
    use tracing::instrument::WithSubscriber;
    use tracing_subscriber::prelude::*;
    use crate::network::dispatch::tests::{CapturedEvents, connect_pair, test_services};

    #[tokio::test(flavor = "multi_thread")]
    async fn expired_session_logs_first_rejection_per_session_without_reading_headers() {
        let (client_conn, runner_conn, client_ep, runner_ep) = connect_pair().await;
        let alpn = client_conn.alpn().to_vec();
        let signing_key = SecretKey::generate();
        let parameters = json!({
            "dataPlaneWireVersion":1, "alpn":"forge/data/1", "relayUrls":["http://relay.invalid"],
            "capabilityKeys":[{"kid":"cap-key-0000000000000001", "publicKey":signing_key.public().to_string(), "notBefore":0, "notAfter":null}],
            "endpointAddressTtlSeconds":300,
        });
        let app = axum::Router::new().route("/v1/runners/me/network-parameters", axum::routing::get(move || {
            let parameters = parameters.clone();
            async move { axum::Json(parameters) }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let manager_url = format!("http://{}", listener.local_addr().unwrap());
        let manager_task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        let verifier = CapabilityVerifier::new(
            Arc::new(crate::mgr::ManagerClient::new(manager_url)), Arc::new("test-token".into()),
            "run_test000001".into(), runner_ep.id(),
        );
        let handler = Arc::new(ForgeDataHandler::new(
            Arc::new(SessionRegistry::new()), Arc::new(verifier), Arc::new(test_services()), Duration::from_secs(5),
        ));
        let events = CapturedEvents::for_target("forge_runner::network::handler");
        let mut first_pair = Some((client_conn, runner_conn));
        for session_index in 0..2 {
            let (client, runner) = match first_pair.take() {
                Some(pair) => pair,
                None => {
                    let (client, runner) = tokio::join!(client_ep.connect(runner_ep.id(), &alpn), async {
                        runner_ep.accept().await.unwrap().accept().unwrap().await.unwrap()
                    });
                    (client.unwrap(), runner)
                }
            };
            // 验签允许30s时钟偏差，刚过期的真签名token仍可建session；新stream按严格到期时间拒绝。
            // 不用固定sleep等到期，也不绕过真实SessionOpen/验签/SessionAccepted链路。
            let expires_at = now_millis() - 1;
            let payload = json!({
                "version":1, "capabilityId":"cap_0123456789ab", "kid":"cap-key-0000000000000001",
                "issuer":"forge-manager", "audience":"forge-data", "scope":"workspace",
                "projectId":"prj_test000001", "project":"proj-a", "workspaceTag":null, "jobId":null,
                "clientEndpointId":client_ep.id().to_string(), "runnerEndpointId":runner_ep.id().to_string(),
                "runnerId":"run_test000001", "operations":["sync.full"],
                "limits":{"maxConcurrentStreams":8,"maxBulkStreams":4,"maxRequestBytes":1024},
                "notBefore":0, "expiresAt":expires_at,
            });
            let segment = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
            let signature = URL_SAFE_NO_PAD.encode(signing_key.sign(&signing_input(&segment)).to_bytes());
            let token = format!("fgc1.{segment}.{signature}");
            let h = handler.clone();
            let subscriber = tracing_subscriber::registry().with(events.clone());
            let server = tokio::spawn(async move { h.accept_connection(runner).with_subscriber(subscriber).await });
            let (mut control_send, mut control_recv) = client.open_bi().await.unwrap();
            write_json_frame(&mut control_send, &ClientControlFrame::SessionOpen {
                wire_version:DATA_PLANE_WIRE_VERSION, capability:token.clone(), client_nonce:"expiry-log-test".into(),
            }).await.unwrap();
            let accepted: RunnerControlFrame = tokio::time::timeout(Duration::from_secs(5), read_json_frame(&mut control_recv)).await.unwrap().unwrap();
            let session_id = match accepted {
                RunnerControlFrame::SessionAccepted { session_id, expires_at: actual, .. } => {
                    assert_eq!(actual, expires_at);
                    session_id
                }
                other => panic!("必须先建成真实session：{other:?}"),
            };
            assert_eq!(events.0.lock().unwrap().len(), session_index, "仅到期而尚未拒绝请求时不应刷日志");
            let mut first_stream_id = None;
            for _ in 0..3 {
                let (mut send, mut recv) = client.open_bi().await.unwrap();
                first_stream_id.get_or_insert_with(|| send.id().to_string());
                // 仅一个字节，连frame长度前缀都不够；若为了日志读取operation/header，就会挂住。
                send.write_all(&[0]).await.unwrap();
                let rejected: RunnerControlFrame = tokio::time::timeout(Duration::from_secs(5), read_json_frame(&mut recv)).await.unwrap().unwrap();
                assert!(matches!(rejected, RunnerControlFrame::SessionRejected { code:DataErrorCode::CapabilityExpired, retryable:false, .. }));
                assert_eq!(events.0.lock().unwrap().len(), session_index + 1, "每个过期session只记第一次拒绝，不能零条或每stream刷屏");
            }
            let record = serde_json::to_value(events.0.lock().unwrap()[session_index].clone()).unwrap();
            let observed_at = record["observed_at_ms"].as_u64().unwrap();
            eprintln!("session_index={session_index} rejected_streams=3 recorded_event={record}");
            assert!(observed_at >= expires_at && observed_at <= now_millis());
            assert_eq!(record, json!({
                "message":"session 已到期，拒绝新数据流", "code":"CapabilityExpired",
                "session_id":session_id, "remote_endpoint_id":client_ep.id().to_string(),
                "stream_id":first_stream_id.unwrap(), "expires_at_ms":expires_at, "observed_at_ms":observed_at,
            }));
            assert!(!record.to_string().contains(&token), "不能记录capability token");
            client.close(0u32.into(), b"test complete");
            tokio::time::timeout(Duration::from_secs(5), server).await.unwrap().unwrap().unwrap();
        }
        client_ep.close().await;
        runner_ep.close().await;
        manager_task.abort();
    }

    async fn spawn_test_handler_with_key(
        runner_ep_id: iroh::EndpointId,
    ) -> (SecretKey, Arc<ForgeDataHandler>, tokio::task::JoinHandle<()>) {
        let signing_key = SecretKey::generate();
        let parameters = json!({
            "dataPlaneWireVersion": 1,
            "alpn": "forge/data/1",
            "relayUrls": ["http://relay.invalid"],
            "capabilityKeys": [{
                "kid": "cap-key-0000000000000001",
                "publicKey": signing_key.public().to_string(),
                "notBefore": 0,
                "notAfter": null
            }],
            "endpointAddressTtlSeconds": 300,
        });
        let app = axum::Router::new().route("/v1/runners/me/network-parameters", axum::routing::get(move || {
            let parameters = parameters.clone();
            async move { axum::Json(parameters) }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let manager_url = format!("http://{}", listener.local_addr().unwrap());
        let manager_task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        let verifier = CapabilityVerifier::new(
            Arc::new(crate::mgr::ManagerClient::new(manager_url)),
            Arc::new("test-token".into()),
            "run_test000001".into(),
            runner_ep_id,
        );
        let handler = Arc::new(ForgeDataHandler::new(
            Arc::new(SessionRegistry::new()),
            Arc::new(verifier),
            Arc::new(test_services()),
            Duration::from_secs(5),
        ));
        (signing_key, handler, manager_task)
    }

    fn sign_test_capability(
        signing_key: &SecretKey,
        client_ep_id: iroh::EndpointId,
        runner_ep_id: iroh::EndpointId,
        project: &str,
        max_concurrent_streams: u32,
    ) -> String {
        let payload = json!({
            "version": 1,
            "capabilityId": "cap_0123456789ab",
            "kid": "cap-key-0000000000000001",
            "issuer": "forge-manager",
            "audience": "forge-data",
            "scope": "workspace",
            "projectId": "prj_test000001",
            "project": project,
            "workspaceTag": null,
            "jobId": null,
            "clientEndpointId": client_ep_id.to_string(),
            "runnerEndpointId": runner_ep_id.to_string(),
            "runnerId": "run_test000001",
            "operations": ["sync.manifest-version"],
            "limits": {
                "maxConcurrentStreams": max_concurrent_streams,
                "maxBulkStreams": 2,
                "maxRequestBytes": 1024
            },
            "notBefore": 0,
            "expiresAt": now_millis() + 60_000,
        });
        let segment = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
        let signature = URL_SAFE_NO_PAD.encode(signing_key.sign(&signing_input(&segment)).to_bytes());
        format!("fgc1.{segment}.{signature}")
    }

    /// 反证测试：若第 1 条流未发完帧而挂起，第 2 条流必须能在百毫秒级并发完成（若退回串行 dispatch 会永久卡死超时）。
    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_streams_dispatch_in_parallel_without_head_of_line_blocking() {
        use forge_proto::data_plane::{DataOperation, DataRequestHeader, DataResponseHeader, ResponseStatus};

        let (client, runner, client_ep, runner_ep) = connect_pair().await;
        let (signing_key, handler, manager_task) = spawn_test_handler_with_key(runner_ep.id()).await;
        let token = sign_test_capability(&signing_key, client_ep.id(), runner_ep.id(), "proj-handler-concurrent-1", 4);

        let h = handler.clone();
        let server = tokio::spawn(async move { h.accept_connection(runner).await });

        let (mut ctrl_send, mut ctrl_recv) = client.open_bi().await.unwrap();
        write_json_frame(&mut ctrl_send, &ClientControlFrame::SessionOpen {
            wire_version: DATA_PLANE_WIRE_VERSION,
            capability: token,
            client_nonce: "concurrent-test".into(),
        }).await.unwrap();
        let accepted: RunnerControlFrame = tokio::time::timeout(Duration::from_secs(5), read_json_frame(&mut ctrl_recv)).await.unwrap().unwrap();
        assert!(matches!(accepted, RunnerControlFrame::SessionAccepted { .. }));

        // 流 1：仅写入半截帧头并保持打开不 finish，模拟慢流/阻塞流占用服务端 read_json_frame。
        let (mut blocked_send, _blocked_recv) = client.open_bi().await.unwrap();
        blocked_send.write_all(&[0, 0, 0, 10]).await.unwrap();

        // 流 2：紧接着发起完整合法请求（未初始化过的专属 project 应迅速返回对应错误或响应，而非被流 1 堵死）。
        let (mut fast_send, mut fast_recv) = client.open_bi().await.unwrap();
        let req = DataRequestHeader {
            wire_version: DATA_PLANE_WIRE_VERSION,
            request_id: "req_fast_01".into(),
            operation: DataOperation::SyncManifestVersion,
            body_length: 0,
            metadata: json!({"project": "proj-handler-concurrent-1", "rulesHash": "h1"}),
        };
        write_json_frame(&mut fast_send, &req).await.unwrap();
        fast_send.finish().unwrap();

        let resp: DataResponseHeader = tokio::time::timeout(Duration::from_secs(2), read_json_frame(&mut fast_recv))
            .await
            .expect("第 2 条流不能被第 1 条慢流队头阻塞")
            .unwrap();
        assert_eq!(resp.status, ResponseStatus::Error, "未建过 workspace 的 SyncManifestVersion 应迅速返回结构化响应");

        drop(blocked_send);
        client.close(0u32.into(), b"done");
        tokio::time::timeout(Duration::from_secs(5), server).await.unwrap().unwrap().unwrap();
        client_ep.close().await;
        runner_ep.close().await;
        manager_task.abort();
    }

    /// 反证测试：session 信号量（`max_concurrent_streams=2`）必须真正限制同时处理的流数并在释放后恢复。
    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_stream_semaphore_enforces_backpressure_limit() {
        use forge_proto::data_plane::{DataOperation, DataRequestHeader, DataResponseHeader};

        let (client, runner, client_ep, runner_ep) = connect_pair().await;
        let (signing_key, handler, manager_task) = spawn_test_handler_with_key(runner_ep.id()).await;
        let token = sign_test_capability(&signing_key, client_ep.id(), runner_ep.id(), "proj-handler-backpressure", 2);

        let h = handler.clone();
        let server = tokio::spawn(async move { h.accept_connection(runner).await });

        let (mut ctrl_send, mut ctrl_recv) = client.open_bi().await.unwrap();
        write_json_frame(&mut ctrl_send, &ClientControlFrame::SessionOpen {
            wire_version: DATA_PLANE_WIRE_VERSION,
            capability: token,
            client_nonce: "backpressure-test".into(),
        }).await.unwrap();
        let _accepted: RunnerControlFrame = tokio::time::timeout(Duration::from_secs(5), read_json_frame(&mut ctrl_recv)).await.unwrap().unwrap();

        // 占满全部 2 个并发 permit。
        let (mut b1_send, _b1_recv) = client.open_bi().await.unwrap();
        b1_send.write_all(&[0, 0, 0, 10]).await.unwrap();
        let (mut b2_send, _b2_recv) = client.open_bi().await.unwrap();
        b2_send.write_all(&[0, 0, 0, 10]).await.unwrap();
        // 给 accept_bi 循环足够时间把两条流分别拿走仅有的 2 个 permit。
        tokio::time::sleep(Duration::from_millis(80)).await;

        // 第 3 条流虽然能发起，但服务端未等到空余 permit 前绝不能抢先返回。
        let (mut s3_send, mut s3_recv) = client.open_bi().await.unwrap();
        let req3 = DataRequestHeader {
            wire_version: DATA_PLANE_WIRE_VERSION,
            request_id: "req_third_03".into(),
            operation: DataOperation::SyncManifestVersion,
            body_length: 0,
            metadata: json!({"project": "proj-handler-backpressure", "rulesHash": "h1"}),
        };
        write_json_frame(&mut s3_send, &req3).await.unwrap();
        s3_send.finish().unwrap();

        assert!(
            tokio::time::timeout(Duration::from_millis(150), read_json_frame::<_, DataResponseHeader>(&mut s3_recv)).await.is_err(),
            "2 个并发许可被占满时，第 3 条流必须受信号量背压阻塞，不能无限制放行"
        );

        // 关闭流 1 使其 read_json_frame 失败退出并释放 permit，流 3 应立即被分发并收到响应。
        let _ = b1_send.finish();
        let resp3: DataResponseHeader = tokio::time::timeout(Duration::from_secs(2), read_json_frame(&mut s3_recv))
            .await
            .expect("释放 permit 后第 3 条流必须立即得到服务")
            .unwrap();
        assert_eq!(resp3.request_id, "req_third_03");

        let _ = b2_send.finish();
        client.close(0u32.into(), b"done");
        tokio::time::timeout(Duration::from_secs(5), server).await.unwrap().unwrap().unwrap();
        client_ep.close().await;
        runner_ep.close().await;
        manager_task.abort();
    }
}
