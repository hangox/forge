//! D 档 T12/T13：runner 的 Iroh 网络层（identity / Endpoint / 地址上报 / capability verifier /
//! session registry）。
//!
//! 这一层是「真实接入 iroh crate 依赖」的第一个落点（T12），但不引入任何业务语义——业务
//! 语义的唯一实现点仍在 `services/`（T10），Iroh 只是另一条 transport（T13 起的 capability/
//! session/operation dispatch 才把两条 transport 汇到 service 上）。

pub mod address_report;
/// Docker 默认命名 bridge 网关广告过滤（受限启发式）。
pub mod docker_bridge_ad;
/// macOS scoped 非默认路由网卡与虚拟网桥直连候选过滤。
pub mod macos_scoped_ad;
pub mod capability;
pub mod dispatch;
pub mod endpoint;
pub mod error;
pub mod handler;
pub mod identity;
pub mod manager_binding;
pub mod proxy;
pub mod session;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use forge_proto::data_plane::FORGE_DATA_ALPN;
use forge_proto::generated::network_parameters_response::NetworkParametersResponse;
use iroh::protocol::Router;
use tokio_util::sync::CancellationToken;

use crate::config::IrohConfig;
use crate::mgr::ManagerClient;
use crate::services::Services;

/// 启动 runner 的 Iroh 数据面（T14 接线，13-04 §6.3 初始化顺序 ④b-f）：拉 network parameters →
/// bind Endpoint → 构造 verifier/session/handler → Router 挂 ALPN → spawn 地址上报。
/// 返回 `Router`（含 Endpoint，main.rs 持有它用于 shutdown）。
///
/// 【prefer/required】降级/退出的分支由调用方（main.rs）按 `IrohMode` 决定——本函数失败就是
/// 失败，不替调用方决定是降 HTTP 还是退出（T12 留白的硬语义在 main.rs 落）。
#[allow(clippy::too_many_arguments)] // 启动参数一次性传入，不为凑参数上限打包 struct
pub async fn start_iroh_runtime(
    cfg: &IrohConfig,
    identity: identity::RunnerEndpointIdentity,
    mgr: Arc<ManagerClient>,
    runner_token: Arc<String>,
    runner_id: String,
    services: Arc<Services>,
    sessions: Arc<session::SessionRegistry>,
    shutdown: CancellationToken,
    manager_url: String,
) -> Result<Router> {
    // ④b：拉 network parameters（relay URLs + capability 公钥）——Manager 是部署网络参数真相。
    // 用带无限退避重试的 `fetch_network_parameters_with_backoff` 而非单次直接 `?`——
    // 2026-09-28 runner-mac-2 生产事故根因就在这里：宿主机开机时 DNS/网络尚未就绪，这一次
    // HTTP 请求失败，`?` 直接把整个 `start_iroh_runtime` 带错、prefer 模式永久静默降级
    // HTTP-only（进程整个生命周期都不再尝试 Iroh，见 main.rs 对应分支），而当前产品已禁止
    // HTTP workspace 同步，等价于这台 runner 所有构建失败，但心跳/注册在 ④b 之前已经各自
    // 独立 spawn、照常正常，manager 侧显示在线——正是当时排障最费时间的地方。跟 ④c
    // （`bind_runner_endpoint_with_backoff`）同一类问题、同一款修法：复用同一个 `Backoff`
    // （1s 起步翻倍到 60s cap），不另造第二套退避策略。
    //
    // 【2026-09-28 第二轮：区分永久拒绝与瞬时失败】`?` 往上传——manager 明确拒绝这次请求
    // （4xx，比如 runner_token 被吊销）时不再无限重试，见函数内部注释；`shutdown` 传进去是
    // 因为 Iroh 启动现在整体在 main.rs 的后台任务里跑（不再 inline 阻塞 main），重试期间
    // 收到关停信号要能立刻退出，不能让后台任务在收到 SIGTERM 之后还占着不放。
    let parameters = fetch_network_parameters_with_backoff(&mgr, &runner_token, &shutdown).await?;

    // 🔴 LNP（macOS 本地网络隐私策略）启动时自诊断，跟下面的 bind/地址上报无关，不阻塞它们
    // ——纯诊断，`tokio::spawn` 成后台任务，失败与否都不影响 Iroh 数据面正常启动。只调一次
    // （不是接进 net_report 的重复探测循环），见 `forge_proto::network_diag` 文件头。
    // relay_urls 必须在 `parameters` 被下面 `endpoint::start` 按值消费之前先克隆出来。
    //
    // 实现在 forge-proto 而不是本 crate（2026-09-14 搬迁）：client 侧也要用同一套判据
    // （Iroh 连接失败归因 / `forge debug network` / `forge report`），两份实现一旦漂移，
    // 两边会对同一个现象给出不同结论且不会报错。
    tokio::spawn(forge_proto::network_diag::run_startup_probe(parameters.relay_urls.clone(), manager_url));

    // ④c：challenge → bind Endpoint（13-02 §6.3）。必须在地址上报（④f）之前——manager 的
    // `requireFreshRunnerEndpoint` 要求 Endpoint 已绑定才接受地址上报 / 下发 capability。放在
    // bind iroh Endpoint 之前是刻意的：challenge/bind 只需证明「EndpointId 私钥在我手上」，
    // 不依赖 Endpoint 是否已 bind；且 `identity.secret_key` 随后被 `endpoint::start` 按值 move，
    // 这里必须先经 `&identity` 借用签名（T20 补的接线，见 manager_binding.rs 文件头）。
    // 用 `bind_runner_endpoint_with_backoff`（无限退避重试）而非单次——manager 抖一下就永久
    // 静默退回 HTTP-only 的风险见 manager_binding.rs 该函数的文档注释。同 ④b：永久拒绝
    // （4xx）不再无限重试、`shutdown` 用于让后台重试能响应关停，见该函数文档注释。
    manager_binding::bind_runner_endpoint_with_backoff(&mgr, &runner_token, &runner_id, &identity, &shutdown)
        .await
        .context("绑定 runner Endpoint 失败")?;

    // ④d：bind Endpoint。
    let runtime = endpoint::start(cfg, identity.secret_key, parameters).await?;

    // ④e：capability verifier（keys 从 parameters 的 capabilityKeys 来，verify 时按需 refresh）。
    let verifier = Arc::new(capability::CapabilityVerifier::new(
        mgr.clone(),
        runner_token.clone(),
        runner_id,
        runtime.identity,
    ));
    let handler = handler::ForgeDataHandler::new(
        sessions,
        verifier,
        services,
        Duration::from_secs(cfg.session_auth_timeout_secs),
    );

    // ④f：Router 挂 ALPN → accept 循环（每个连接走 handler 的 accept）。
    let router = Router::builder(runtime.endpoint.clone())
        .accept(FORGE_DATA_ALPN, handler)
        .spawn();

    // ④g：地址上报循环（Endpoint 地址变化 → descriptor 上报 Manager）。
    tokio::spawn(address_report::address_report_loop(
        runtime.endpoint,
        mgr,
        runner_token,
        runtime.identity,
        Duration::from_millis(cfg.address_report_debounce_ms),
        shutdown,
    ));

    Ok(router)
}

/// 带无限退避重试拉 network parameters（④b，见 `start_iroh_runtime` 内该调用点的完整背景）。
/// 与 `manager_binding::bind_runner_endpoint_with_backoff` 同一款 `Backoff`（1s 起步翻倍到
/// 60s cap）、同一条纪律：manager/网络暂时不可达不是"放弃 Iroh"的理由，退避重试直到成功。
///
/// 两个例外会让这个函数提前返回 `Err`（不再是"永不失败"）：
/// 1. **永久拒绝**：`mgr::client::ManagerHttpError::is_permanent()`（4xx）——manager 已经对
///    这次请求给出终局判断（比如 runner_token 被吊销），同样的请求重试多少次结果都一样，
///    继续退避只是白打请求、永远等不到自愈。分类依据跟 `mgr/client.rs` 里 `register()`/
///    `report_result()` 已经验证过的纪律完全一致——`parse_ok`（`runner_network_parameters`
///    内部调用它）现在把 4xx 构造成 `ManagerHttpError`，这里 `downcast_ref` 直接查，不用
///    重新解析响应体、不用另造一套判据。
/// 2. **关停信号**：`shutdown` 被 cancel——Iroh 启动现在整体在 main.rs 的后台任务里跑，重试
///    期间收到 SIGTERM 要能立刻退出，不能让进程因为这个后台任务卡在退避睡眠里迟迟不结束。
///    每轮循环用 `tokio::select!` 同时监听"HTTP 请求"和"退避睡眠"两个阶段，两阶段都能被
///    `shutdown` 打断，不会出现"正在打 HTTP 请求时收到信号也要等它超时"的死角。
async fn fetch_network_parameters_with_backoff(
    mgr: &ManagerClient,
    runner_token: &str,
    shutdown: &CancellationToken,
) -> Result<NetworkParametersResponse> {
    let mut backoff = crate::mgr::client::Backoff::new();
    loop {
        let result = tokio::select! {
            biased;
            _ = shutdown.cancelled() => return Err(anyhow::anyhow!("收到关停信号，放弃拉 network parameters")),
            result = mgr.runner_network_parameters(runner_token) => result,
        };
        match result {
            Ok(parameters) => return Ok(parameters),
            Err(err) => {
                if err
                    .downcast_ref::<crate::mgr::client::ManagerHttpError>()
                    .is_some_and(crate::mgr::client::ManagerHttpError::is_permanent)
                {
                    tracing::error!(error = %err, "拉 network parameters 被 manager 永久拒绝，放弃重试");
                    return Err(err);
                }
                tracing::warn!(error = %err, "拉 network parameters 失败，退避重试（manager/网络可能还没就绪）");
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => return Err(anyhow::anyhow!("收到关停信号，放弃拉 network parameters 重试")),
                    _ = backoff.wait_and_grow() => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::Json;
    use axum::response::IntoResponse;
    use axum::routing::get;
    use tokio::net::TcpListener;

    use super::*;

    fn parameters_json() -> serde_json::Value {
        serde_json::json!({
            "dataPlaneWireVersion": 1,
            "alpn": "forge/data/1",
            "relayUrls": ["https://relay-a.example.com"],
            "relayAuthToken": null,
            "capabilityKeys": [{
                "kid": "cap-key-0000000000000001",
                "publicKey": "a".repeat(64),
                "notBefore": 0,
                "notAfter": null,
            }],
            "endpointAddressTtlSeconds": 120,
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

    /// 反证核心：拉 network parameters 前两次失败（500），第三次才成功——
    /// `fetch_network_parameters_with_backoff` 应该重试过去，不放弃。手工验证过撤销修法
    /// 会让这条测试变红：把函数体临时改回旧的单次实现（`match` 去掉、直接
    /// `mgr.runner_network_parameters(runner_token).await.unwrap()`），第一次 500 时
    /// `.unwrap()` 直接 panic，测试在跑到下面的 `hits` 断言之前就失败——覆盖住"改回单次
    /// 实现"这个回归。
    #[tokio::test]
    async fn fetch_network_parameters_retries_past_transient_failures() {
        let hits: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));

        let router = axum::Router::new().route(
            "/v1/runners/me/network-parameters",
            get({
                let hits = hits.clone();
                move || {
                    let hits = hits.clone();
                    async move {
                        let n = hits.fetch_add(1, Ordering::SeqCst);
                        if n < 2 {
                            // 前两次：模拟 manager/DNS 还没就绪（瞬时失败）。
                            (axum::http::StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"error": "boom", "code": "INTERNAL"})))
                                .into_response()
                        } else {
                            (axum::http::StatusCode::OK, Json(parameters_json())).into_response()
                        }
                    }
                }
            }),
        );

        let base = spawn(router).await;
        let manager = ManagerClient::new(base);
        let shutdown = CancellationToken::new();

        let parameters = fetch_network_parameters_with_backoff(&manager, "fgr_token", &shutdown)
            .await
            .expect("500 是瞬时错误，应该重试过去而不是放弃");

        assert_eq!(hits.load(Ordering::SeqCst), 3, "应该重试两次后（第三次）成功");
        assert_eq!(parameters.relay_urls, vec!["https://relay-a.example.com".to_string()]);
    }

    /// 正对照：manager 第一次就成功——不应该多打一次请求（证明重试逻辑不会画蛇添足地
    /// 多请求，也顺带确认 mock 本身工作正常，不是靠"总是重试"凑出上面那条测试通过）。
    #[tokio::test]
    async fn fetch_network_parameters_succeeds_immediately_without_retry() {
        let hits: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));

        let router = axum::Router::new().route(
            "/v1/runners/me/network-parameters",
            get({
                let hits = hits.clone();
                move || {
                    let hits = hits.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        Json(parameters_json())
                    }
                }
            }),
        );

        let base = spawn(router).await;
        let manager = ManagerClient::new(base);
        let shutdown = CancellationToken::new();

        let _parameters = fetch_network_parameters_with_backoff(&manager, "fgr_token", &shutdown)
            .await
            .expect("第一次就该成功");

        assert_eq!(hits.load(Ordering::SeqCst), 1, "第一次就成功不应该重试");
    }

    /// 反证核心（永久拒绝分类）：manager 一直回 401（token 被吊销那类永久拒绝）——不应该
    /// 无限重试，应该在第一次就分类成永久失败并返回 `Err`。手工验证过撤销修法会让这条
    /// 测试变红：把分类分支去掉、退回"任何 `Err` 都退避重试"的旧实现，401 会被当瞬时错误
    /// 无限重试，`tokio::time::timeout` 会先超时，`.expect("...")` 在 `Err(Elapsed)` 上 panic。
    #[tokio::test]
    async fn fetch_network_parameters_stops_retrying_on_permanent_rejection() {
        let hits: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));

        let router = axum::Router::new().route(
            "/v1/runners/me/network-parameters",
            get({
                let hits = hits.clone();
                move || {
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
            fetch_network_parameters_with_backoff(&manager, "fgr_token", &shutdown),
        )
        .await
        .expect("401 是永久拒绝，不应该无限重试到超时");

        let err = result.expect_err("401 应该分类成永久失败，返回 Err 而不是 Ok");
        assert!(
            err.downcast_ref::<crate::mgr::client::ManagerHttpError>()
                .is_some_and(crate::mgr::client::ManagerHttpError::is_permanent),
            "返回的错误应该能 downcast 出 ManagerHttpError 且 is_permanent()==true，实际: {err:#}"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1, "永久拒绝只应该打一次请求，不重试");
    }

    /// 反证核心（关停响应）：manager 一直返回 500（瞬时错误，值得无限重试），但 `shutdown`
    /// 在调用前就已经 cancel——函数应该立刻放弃，不等 1s 起步的退避睡眠。手工验证过撤销
    /// 修法会让这条测试变红：把 `tokio::select!` 去掉、退回直接
    /// `mgr.runner_network_parameters(runner_token).await`（忽略 shutdown），预先 cancel 的
    /// token 不起作用，函数会真的发出第一次请求（500）后卡进至少 1s 的退避睡眠，
    /// 250ms 的 `tokio::time::timeout` 会先超时，`.expect(...)` 在 `Err(Elapsed)` 上 panic。
    #[tokio::test]
    async fn fetch_network_parameters_stops_retrying_when_shutdown_cancelled() {
        let hits: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));

        let router = axum::Router::new().route(
            "/v1/runners/me/network-parameters",
            get({
                let hits = hits.clone();
                move || {
                    let hits = hits.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        (
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                            Json(serde_json::json!({"error": "boom", "code": "INTERNAL"})),
                        )
                    }
                }
            }),
        );

        let base = spawn(router).await;
        let manager = ManagerClient::new(base);
        let shutdown = CancellationToken::new();
        shutdown.cancel(); // 调用前就已经在关停——覆盖"重试循环最前面就该检查一次"这个分支。

        let result = tokio::time::timeout(
            std::time::Duration::from_millis(250),
            fetch_network_parameters_with_backoff(&manager, "fgr_token", &shutdown),
        )
        .await
        .expect("已经 cancel 的 shutdown 应该让函数立刻返回，不该等到退避睡眠超时");

        assert!(result.is_err(), "关停期间放弃重试应该返回 Err（不是拿到 parameters）");
        assert_eq!(hits.load(Ordering::SeqCst), 0, "调用前就已 cancel，不应该发出任何请求");
    }
}
