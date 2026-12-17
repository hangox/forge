//! D 档 T12 接线：runner Endpoint 绑定到 Manager 的流程（13-02 §6.3）。
//!
//! challenge → sign → bind 三步，与 client 侧 `forge-client/src/network/manager_binding.rs`
//! 的 `bind_device_endpoint` 逐字节对称——唯一区别是 `entity_kind = "runner"`（签名输入里
//! 的 entity kind 段）。签名输入是 `forge:endpoint-binding:v1\0` + entityKind + \0 + entityId +
//! \0 + challengeId + \0 + nonce(32B)（13-01 §5.1，`forge_proto::capability::endpoint_binding_message`
//! 是跨语言唯一真相源），签名用 Endpoint 私钥——Manager 侧用 EndpointId（= 公钥 hex）验签，
//! 证明「这个 EndpointId 的私钥在我手上」。
//!
//! 【为什么 T12 只声明方法、这个接线到现在才补】T12 落地时 `network_challenge`/
//! `bind_network_endpoint` 两个 HTTP 方法标了 `#[allow(dead_code)]`「main.rs 接线待 T09 联调」；
//! T09 落地了 manager 侧 challenge/bind/address 路由 + `requireFreshRunnerEndpoint`（地址上报和
//! capability 下发都要求 Endpoint 已绑定），但 runner 启动路径一直没把 challenge→bind 接进去，
//! 结果 runner 启动后地址上报持续 `ENDPOINT_NOT_BOUND`、任何 workspace/job capability 都拿不到
//! runnerEndpoint。T20 relay-only 真实验证把这个缺口暴露出来（不是单测能发现的，单测不跑真实
//! 启动路径）。

use anyhow::{Context, Result, anyhow};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use forge_proto::capability::endpoint_binding_message;
use forge_proto::generated::bind_network_endpoint_request::BindNetworkEndpointRequest;
use tokio_util::sync::CancellationToken;

use crate::mgr::ManagerClient;
use crate::mgr::client::ManagerHttpError;

use super::identity::RunnerEndpointIdentity;

/// 把 runner 的 Endpoint 绑定到 Manager：challenge → 构造绑定消息 → sign → bind（13-02 §6.3）。
/// 与 client 的 `bind_device_endpoint` 对称，`replace` 恒为 `false`（runner 的 Endpoint key
/// 持久化、不 rotate——client 才有 `--rotate-endpoint`，见 client 侧 manager_binding.rs）。
pub async fn bind_runner_endpoint(
    mgr: &ManagerClient,
    runner_token: &str,
    runner_id: &str,
    identity: &RunnerEndpointIdentity,
) -> Result<()> {
    let challenge = mgr
        .network_challenge(runner_token)
        .await
        .context("请求 network challenge 失败")?;

    // nonce 是 base64url 的 32 字节随机数（Manager `createChallenge` 返回的形态），解回原始
    // 32 字节再拼绑定消息——消息字节必须与 Manager 侧 `buildEndpointBindingMessage` 逐字节一致。
    let nonce_b64: String = challenge.nonce.to_string();
    let nonce_bytes = URL_SAFE_NO_PAD
        .decode(&nonce_b64)
        .context("challenge nonce 不是合法 base64url")?;
    let nonce: [u8; 32] = nonce_bytes
        .try_into()
        .map_err(|v: Vec<u8>| anyhow!("challenge nonce 长度不是 32 字节（实际 {}）", v.len()))?;

    let message = endpoint_binding_message(
        "runner",
        runner_id,
        &challenge.challenge_id.to_string(),
        &nonce,
    );
    let signature = identity.secret_key.sign(&message);
    let signature_b64 = URL_SAFE_NO_PAD.encode(signature.to_bytes());

    let req = BindNetworkEndpointRequest {
        challenge_id: challenge.challenge_id.to_string().parse().context("challengeId 不合法")?,
        endpoint_id: identity.endpoint_id.parse().context("endpointId 不合法")?,
        signature: signature_b64.parse().context("signature 不合法")?,
        replace: false,
        label: None,
    };

    mgr.bind_network_endpoint(runner_token, req)
        .await
        .context("绑定 runner network endpoint 失败")?;
    Ok(())
}

/// 带退避重试的绑定（iroh-auditor 发现的静默降级风险）。`bind_runner_endpoint` 单次失败就放弃
/// 会让 runner 静默永久退回 HTTP-only（默认 prefer 模式无告警）；复用 `register_with_backoff`
/// 同款 `Backoff`（1s 起步翻倍到 60s cap）退避重试——bind 是启动路径硬前置，manager 抖一下
/// 就该继续重试，不能失败一次就永久放弃 Iroh 数据面。
///
/// 【2026-09-28 补：两个例外】
/// 1. **永久拒绝**：`bind_runner_endpoint` 内部两次 manager 调用（`network_challenge`/
///    `bind_network_endpoint`）都走 `parse_ok`，4xx 会被构造成
///    [`crate::mgr::client::ManagerHttpError`]——manager 已经对这次请求给出终局判断
///    （比如 runner_token 被吊销），重试没有意义，这里不再无限重试，直接把 `Err` 传给
///    调用方（跟 `network/mod.rs` 里 `fetch_network_parameters_with_backoff` 同一套判据，
///    不是另造一套）。签名/编码相关的本地错误（不是 manager 拒绝，`downcast_ref` 拿不到
///    `ManagerHttpError`）仍按瞬时处理——这类错误理论上不该发生，出现了也更可能是一次性
///    的编码/状态问题，不该被当成"manager 永久拒绝"直接放弃。
/// 2. **关停信号**：`shutdown` 被 cancel 时立刻放弃——Iroh 启动现在整体在 main.rs 的后台
///    任务里跑，重试期间收到 SIGTERM 要能及时退出。
pub async fn bind_runner_endpoint_with_backoff(
    mgr: &ManagerClient,
    runner_token: &str,
    runner_id: &str,
    identity: &RunnerEndpointIdentity,
    shutdown: &CancellationToken,
) -> Result<()> {
    let mut backoff = crate::mgr::client::Backoff::new();
    loop {
        let result = tokio::select! {
            biased;
            _ = shutdown.cancelled() => return Err(anyhow!("收到关停信号，放弃绑定 runner Endpoint")),
            result = bind_runner_endpoint(mgr, runner_token, runner_id, identity) => result,
        };
        match result {
            Ok(()) => return Ok(()),
            Err(err) => {
                if err.downcast_ref::<ManagerHttpError>().is_some_and(ManagerHttpError::is_permanent) {
                    tracing::error!(error = %err, "绑定 runner Endpoint 被 manager 永久拒绝，放弃重试");
                    return Err(err);
                }
                tracing::warn!(error = %err, "绑定 runner Endpoint 失败，退避重试（manager 可能还没就绪）");
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => return Err(anyhow!("收到关停信号，放弃绑定 runner Endpoint 重试")),
                    _ = backoff.wait_and_grow() => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::identity::RunnerEndpointIdentity;
    use axum::Json;
    use axum::routing::{post, put};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    fn temp_key_path(name: &str) -> std::path::PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::env::temp_dir().join(format!("forge-runner-test-bind-{name}-{}-{id}", std::process::id()))
    }

    /// 固定 challenge：nonce = 32 个 0xAB 的 base64url（与 client 侧同款固定向量）。
    fn fixed_nonce_b64() -> String {
        URL_SAFE_NO_PAD.encode([0xABu8; 32])
    }

    fn challenge_json() -> serde_json::Value {
        serde_json::json!({
            "challengeId": "nch_0123456789ab",
            "nonce": fixed_nonce_b64(),
            "expiresAt": 9_999_999_999_999_u64,
        })
    }

    async fn spawn(router: axum::Router) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口失败");
        let addr = listener.local_addr().expect("读取本地地址失败");
        tokio::spawn(async move {
            axum::serve(listener, router).await.expect("mock manager serve 失败");
        });
        format!("http://{addr}")
    }

    /// 反证：完整 bind 流程产出的 endpoint_id 与 identity 一致，且签名对 endpoint_id 有效——
    /// 撤销「sign 用 Endpoint 私钥 / entity_kind 用 runner / nonce 解回 32 字节」任一处，验签失败。
    #[tokio::test]
    async fn bind_flow_produces_signature_valid_for_endpoint_id() {
        let key_path = temp_key_path("bind-sig");
        let identity = RunnerEndpointIdentity::load_or_create(&key_path).unwrap();
        let captured: Arc<Mutex<Option<serde_json::Value>>> = Arc::new(Mutex::new(None));

        let router = axum::Router::new()
            .route("/v1/runners/me/network/challenge", post(|| async { Json(challenge_json()) }))
            .route(
                "/v1/runners/me/network-endpoint",
                put({
                    let captured = captured.clone();
                    move |Json(body): Json<serde_json::Value>| {
                        let captured = captured.clone();
                        async move {
                            *captured.lock().unwrap() = Some(body.clone());
                            Json(serde_json::json!({ "endpointId": body["endpointId"], "boundAt": 123 }))
                        }
                    }
                }),
            );

        let base = spawn(router).await;
        let manager = ManagerClient::new(base);
        bind_runner_endpoint(&manager, "fgr_token", "run_test1", &identity)
            .await
            .expect("绑定应成功");

        let body = captured.lock().unwrap().clone().expect("bind 请求应被捕获");
        // endpoint_id 必须等于 identity 的 endpoint_id（= 私钥公钥 hex）。
        assert_eq!(body["endpointId"].as_str().unwrap(), identity.endpoint_id);

        // 反证：重构绑定消息 + 用 endpoint_id 的公钥验签。撤销签名构造（改 entity kind /
        // 改 nonce / 换 key）→ 这里 verify 失败。
        let nonce: [u8; 32] = [0xAB; 32];
        let message = endpoint_binding_message("runner", "run_test1", "nch_0123456789ab", &nonce);
        let sig_bytes: Vec<u8> = URL_SAFE_NO_PAD.decode(body["signature"].as_str().unwrap()).unwrap();
        let signature = iroh::Signature::from_bytes(&sig_bytes.try_into().unwrap());
        identity
            .secret_key
            .public()
            .verify(&message, &signature)
            .expect("绑定签名应对 endpoint_id 有效");

        let _ = std::fs::remove_file(&key_path);
    }

    /// 反证：bind 带退避重试——第一次 transient 失败（500）不放弃，重试后成功。撤销
    /// `bind_runner_endpoint_with_backoff` 的 loop 改成单次 `bind_runner_endpoint` → 这里会因
    /// 第一次 500 直接 Err、hits 停在 1，断言失败。
    #[tokio::test]
    async fn bind_with_backoff_retries_past_transient_failure() {
        let key_path = temp_key_path("bind-retry");
        let identity = RunnerEndpointIdentity::load_or_create(&key_path).unwrap();
        let hits: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));

        let router = axum::Router::new()
            .route("/v1/runners/me/network/challenge", post(|| async { Json(challenge_json()) }))
            .route(
                "/v1/runners/me/network-endpoint",
                put({
                    let hits = hits.clone();
                    move |Json(body): Json<serde_json::Value>| {
                        let hits = hits.clone();
                        async move {
                            let n = hits.fetch_add(1, Ordering::SeqCst);
                            if n == 0 {
                                // 第一次：模拟 manager 抖一下（500 内部错误）。
                                (
                                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                                    Json(serde_json::json!({"error": "boom", "code": "INTERNAL"})),
                                )
                            } else {
                                (
                                    axum::http::StatusCode::OK,
                                    Json(serde_json::json!({ "endpointId": body["endpointId"], "boundAt": 123 })),
                                )
                            }
                        }
                    }
                }),
            );

        let base = spawn(router).await;
        let manager = ManagerClient::new(base);
        let shutdown = CancellationToken::new();
        bind_runner_endpoint_with_backoff(&manager, "fgr_token", "run_test1", &identity, &shutdown)
            .await
            .expect("第一次 500 后应退避重试并成功");

        assert_eq!(hits.load(Ordering::SeqCst), 2, "应该重试一次后成功（第一次 500、第二次 200）");

        let _ = std::fs::remove_file(&key_path);
    }

    /// 反证核心（永久拒绝分类）：`bind_network_endpoint` 那一步一直回 401——不应该无限重试，
    /// 应该分类成永久失败并返回 `Err`。手工验证过撤销修法会让这条测试变红：把分类分支去掉、
    /// 退回"任何 `Err` 都退避重试"的旧实现，401 会被当瞬时错误无限重试，
    /// `tokio::time::timeout` 先超时，`.expect(...)` 在 `Err(Elapsed)` 上 panic。
    #[tokio::test]
    async fn bind_with_backoff_stops_retrying_on_permanent_rejection() {
        let key_path = temp_key_path("bind-permanent");
        let identity = RunnerEndpointIdentity::load_or_create(&key_path).unwrap();
        let hits: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));

        let router = axum::Router::new()
            .route("/v1/runners/me/network/challenge", post(|| async { Json(challenge_json()) }))
            .route(
                "/v1/runners/me/network-endpoint",
                put({
                    let hits = hits.clone();
                    move |Json(_body): Json<serde_json::Value>| {
                        let hits = hits.clone();
                        async move {
                            hits.fetch_add(1, Ordering::SeqCst);
                            (
                                axum::http::StatusCode::UNAUTHORIZED,
                                Json(serde_json::json!({"error": "token 已吊销", "code": "AUTH_FAILED"})),
                            )
                        }
                    }
                }),
            );

        let base = spawn(router).await;
        let manager = ManagerClient::new(base);
        let shutdown = CancellationToken::new();

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            bind_runner_endpoint_with_backoff(&manager, "fgr_token", "run_test1", &identity, &shutdown),
        )
        .await
        .expect("401 是永久拒绝，不应该无限重试到超时");

        let err = result.expect_err("401 应该分类成永久失败，返回 Err 而不是 Ok");
        assert!(
            err.downcast_ref::<ManagerHttpError>().is_some_and(ManagerHttpError::is_permanent),
            "返回的错误应该能 downcast 出 ManagerHttpError 且 is_permanent()==true，实际: {err:#}"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1, "永久拒绝只应该打一次 bind 请求，不重试");

        let _ = std::fs::remove_file(&key_path);
    }

    /// 反证核心（关停响应）：`bind_network_endpoint` 一直回 500（瞬时错误，值得无限重试），
    /// 但 `shutdown` 在调用前就已经 cancel——函数应该立刻放弃，不等 1s 起步的退避睡眠。
    /// 手工验证过撤销修法会让这条测试变红：把 `tokio::select!` 去掉、退回直接 `.await`
    /// `bind_runner_endpoint(...)`（忽略 shutdown），预先 cancel 的 token 不起作用，函数会
    /// 真的发出请求（500）后卡进至少 1s 的退避睡眠，250ms 的 `tokio::time::timeout` 先超时，
    /// `.expect(...)` 在 `Err(Elapsed)` 上 panic。
    #[tokio::test]
    async fn bind_with_backoff_stops_retrying_when_shutdown_cancelled() {
        let key_path = temp_key_path("bind-shutdown");
        let identity = RunnerEndpointIdentity::load_or_create(&key_path).unwrap();
        let hits: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));

        let router = axum::Router::new()
            .route(
                "/v1/runners/me/network/challenge",
                post({
                    let hits = hits.clone();
                    move || {
                        let hits = hits.clone();
                        async move {
                            hits.fetch_add(1, Ordering::SeqCst);
                            Json(challenge_json())
                        }
                    }
                }),
            )
            .route(
                "/v1/runners/me/network-endpoint",
                put(|Json(_body): Json<serde_json::Value>| async {
                    (
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({"error": "boom", "code": "INTERNAL"})),
                    )
                }),
            );

        let base = spawn(router).await;
        let manager = ManagerClient::new(base);
        let shutdown = CancellationToken::new();
        shutdown.cancel(); // 调用前就已经在关停——覆盖"重试循环最前面就该检查一次"这个分支。

        let result = tokio::time::timeout(
            std::time::Duration::from_millis(250),
            bind_runner_endpoint_with_backoff(&manager, "fgr_token", "run_test1", &identity, &shutdown),
        )
        .await
        .expect("已经 cancel 的 shutdown 应该让函数立刻返回，不该等到退避睡眠超时");

        assert!(result.is_err(), "关停期间放弃重试应该返回 Err");
        assert_eq!(hits.load(Ordering::SeqCst), 0, "调用前就已 cancel，不应该发出任何请求（连 challenge 都不该打）");

        let _ = std::fs::remove_file(&key_path);
    }
}
