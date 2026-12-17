//! D 档 T18：client 侧 Iroh Endpoint 生命周期（13-03 §5.1）。
//!
//! `ClientEndpoint` 包装一个 Iroh Endpoint。T18 只做 bind（identity + relay map + ALPN），
//! 不建 Router——Router/proxy.tcp accept 是 T23（proxy 由 runner 在既有 session connection 上
//! `open_bi()` 发起，v1 不需要 client 反向 accept，§5.1「Router 保留用于 runner 主动 connect
//! 的恢复/未来场景」）。

use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use forge_proto::data_plane::FORGE_DATA_ALPN;
use forge_proto::generated::network_parameters_response::NetworkParametersResponse;
use iroh::endpoint::{Endpoint, presets};
use iroh::{EndpointId, RelayMap, RelayMode, RelayUrl, SecretKey};

/// 🔴 **生产漏传缺陷止血方案第③层第①步（2026-09-08）**：`ClientEndpoint` 目前没有任何
/// 调用点保证 `shutdown()` 一定会被调用（`network/select.rs::SelectedTransport::Iroh`
/// 用完之后原地 drop，`iroh::Endpoint` 的 `Drop` 只能同步执行，没法在里面 `.await`
/// `close()`——这正是这个缺陷至今存在的根本原因，见 `docs/as-plugin/evidence/
/// 2026-09-01-golden-diff/` 一周前就记录过的 `Endpoint dropped without calling
/// Endpoint::close` ERROR）。这一步只做最小、独立的两件事，**不改任何调用点**：
///
/// 1. `SelectedTransport::shutdown(self)`（见 `select.rs`）——为后续步骤（把 5 个调用点
///    改成走集中收口的 helper）准备好被调用的入口，这一步本身还没有任何生产代码调用它。
/// 2. 这里的 `shutdown_called` 哨兵——`shutdown()` 里置位，`Drop` 里检查：没置位就说明
///    这个 `ClientEndpoint` 是被直接 drop 掉的，打一条**带上下文**的 WARN（endpoint id），
///    跟 iroh 自己那条无差别 ERROR 区分开，能指名道姓。这不是主防线（主防线是后续步骤
///    把"拿到 transport"和"用完关闭"结构性焊死，让新调用点想跳过都跳不过去），是给
///    "以后有人新加一条不经过集中收口 helper 的调用路径"这种情况留的报警器。
///
/// `error_code: 0` 这个值不是随便的——`CLAUDE.md` §53 记着一次真实生产事故：停 runner
/// 撞掉了一个正在 syncing 的构建，"客户端侧的死亡信号是 `ApplicationClosed(error_code=0)`
/// （对端进程收到停止信号优雅关闭，与网络抖动的 `TimedOut` 可区分）"——那条当时只是从
/// 生产日志里观察到的现象，`spike/iroh-endpoint-shutdown-verification` 分支的两条 spike
/// 测试第一次把这个信号的产生机制钉死了：`error_code: 0` 就是显式 `Endpoint::close()`
/// 的产物，直接 drop 掉的连接对端只会等 QUIC idle timeout（spike②实测：500ms 内什么
/// 信号都没有）。以后排查"为什么对端只看到 `TimedOut` 不见 `ApplicationClosed`"，
/// 那两条 spike 测试就是现成的判据。
/// `endpoint.close()` 优雅关闭的外层保守超时上限：正常 QUIC draining 通常在毫秒级完成，
/// 但坏 relay 或异常网络路径上 `wait_all_draining()` 可能无限/超长阻塞，设 5s 兜底上限
/// 避免拖死客户端收尾流程。
const ENDPOINT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// 带超时的异步关闭辅助：在 `timeout` 内完成返回 `true`，超时返回 `false`。
async fn close_with_timeout<F: std::future::Future<Output = ()>>(fut: F, timeout: Duration) -> bool {
    tokio::time::timeout(timeout, fut).await.is_ok()
}

pub struct ClientEndpoint {
    endpoint: Endpoint,
    id: EndpointId,
    shutdown_called: Arc<AtomicBool>,
}

impl ClientEndpoint {
    /// 用 identity + Manager 下发的 parameters 创建并 bind Endpoint（13-03 §5.1 builder）。
    /// `force_relay` = 强制 relay-only（T20：`clear_ip_transports` 禁用 direct 打洞，只走 relay，
    /// 避免 Docker 同 bridge 直连导致 relay-only 测试假绿）。
    pub async fn bind(
        secret: SecretKey,
        parameters: &NetworkParametersResponse,
        force_relay: bool,
    ) -> Result<Self> {
        let relay_map = relay_map_from_parameters(parameters)?;

        let id = secret.public();
        let mut builder = Endpoint::builder(presets::Minimal)
            .secret_key(secret)
            .relay_mode(RelayMode::Custom(relay_map))
            .alpns(vec![FORGE_DATA_ALPN.to_vec()]);
        if force_relay {
            builder = builder.clear_ip_transports();
        }
        let endpoint = builder
            .bind()
            .await
            .context("bind Iroh Endpoint 失败")?;

        Ok(Self { endpoint, id, shutdown_called: Arc::new(AtomicBool::new(false)) })
    }

    pub fn id(&self) -> EndpointId {
        self.id
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// 优雅关闭——`endpoint.close()` 会把剩余的连接都关掉（error_code=0、空 reason），
    /// 尽力等对端确认（iroh 文档：最坏情况约 3s，通常远快于此），外层以
    /// `ENDPOINT_SHUTDOWN_TIMEOUT`（5s）做保守超时兜底，避免 QUIC draining 或异常 relay
    /// 无限阻塞。调用它之后，`self` 在函数结束时正常 drop，`shutdown_called` 已经置位，
    /// `Drop` 不会再打 WARN。
    pub async fn shutdown(self) -> Result<()> {
        self.shutdown_called.store(true, Ordering::SeqCst);
        if !close_with_timeout(self.endpoint.close(), ENDPOINT_SHUTDOWN_TIMEOUT).await {
            tracing::warn!(
                endpoint_id = %self.id,
                timeout_ms = ENDPOINT_SHUTDOWN_TIMEOUT.as_millis() as u64,
                "ClientEndpoint::shutdown() 超过保守超时上限，放弃继续等待优雅关闭"
            );
        }
        Ok(())
    }

    /// 仅测试可见：拿一份哨兵标志位的 `Arc` 克隆，在 `self` 被 move/drop 之后仍能读取
    /// 它的状态——用来验证"调用 `shutdown()` 会置位"和"直接 drop 不会置位"这两件事，
    /// 不需要抓 `Drop` 里那条 WARN 的日志文本（tracing 抓取跨线程不可靠，见
    /// `docs/as-plugin` 那次投研的教训，这里不重蹈）。
    #[cfg(test)]
    pub(crate) fn shutdown_flag_for_test(&self) -> Arc<AtomicBool> {
        self.shutdown_called.clone()
    }
}

impl Drop for ClientEndpoint {
    fn drop(&mut self) {
        if !self.shutdown_called.load(Ordering::SeqCst) {
            tracing::warn!(
                endpoint_id = %self.id,
                "ClientEndpoint 被直接 drop，没有调用 shutdown() 优雅关闭——对端只能等 QUIC idle timeout \
                 才能发现连接已经没用了，不会立刻收到 ApplicationClosed（见 CLAUDE.md §53、\
                 spike/iroh-endpoint-shutdown-verification 分支的两条 spike 测试）"
            );
        }
    }
}

/// 从 `NetworkParametersResponse` 构造 `RelayMap`。relay shared_token（T12 留白，T20 补）：自建
/// relay 用 `access.shared_token` 鉴权时，client 连 relay 要带 auth token（13-05 §4.2）；manager
/// 没配 token（公开 relay/无鉴权）时为 None，不带。抽成函数便于反证测试（否则要真 bind endpoint）。
fn relay_map_from_parameters(parameters: &NetworkParametersResponse) -> Result<RelayMap> {
    let mut relay_map = RelayMap::from_iter(
        parameters
            .relay_urls
            .iter()
            .map(|u| RelayUrl::from_str(u))
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("NetworkParameters 里的 relay URL 不合法")?,
    );
    if let Some(token) = parameters.relay_auth_token.as_deref().filter(|t| !t.is_empty()) {
        relay_map = relay_map.with_auth_token(token);
    }
    Ok(relay_map)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parameters(relay_auth_token: Option<&str>) -> NetworkParametersResponse {
        serde_json::from_value(serde_json::json!({
            "dataPlaneWireVersion": 1,
            "alpn": "forge/data/1",
            "relayUrls": ["https://relay-a.example.com"],
            "relayAuthToken": relay_auth_token,
            "capabilityKeys": [{
                "kid": "cap-key-0000000000000001",
                "publicKey": "a".repeat(64),
                "notBefore": 0,
                "notAfter": null,
            }],
            "endpointAddressTtlSeconds": 120,
        }))
        .expect("构造 NetworkParametersResponse")
    }

    /// 反证：relayAuthToken 有值时 RelayMap 节点带 auth token；撤销 `.with_auth_token` → 断言失败。
    #[test]
    fn relay_map_applies_auth_token_when_present() {
        let map = relay_map_from_parameters(&parameters(Some("integration-relay-token"))).unwrap();
        let url = RelayUrl::from_str("https://relay-a.example.com").unwrap();
        let node = map.get(&url).expect("relay 节点应在 map 里");
        assert_eq!(node.auth_token.as_deref(), Some("integration-relay-token"));
    }

    /// 反证：relayAuthToken 为 null 时不带 auth token（公开 relay/无鉴权）。
    #[test]
    fn relay_map_omits_auth_token_when_null() {
        let map = relay_map_from_parameters(&parameters(None)).unwrap();
        let url = RelayUrl::from_str("https://relay-a.example.com").unwrap();
        let node = map.get(&url).expect("relay 节点应在 map 里");
        assert_eq!(node.auth_token.as_deref(), None);
    }

    /// 【生产漏传缺陷止血方案第③层第①步】`shutdown()` 必须在关闭之前把哨兵标志位置位——
    /// 这是 `Drop` 判断"要不要打 WARN"的唯一依据。不抓 `Drop` 里那条 WARN 的日志文本
    /// （tracing 跨线程抓取不可靠，`Endpoint` 内部任务大概率跑在其它 worker 线程），直接
    /// 读标志位本身：确定性、不依赖时序、不需要装订阅者。`bind()` 只是打开本地 UDP
    /// socket，不需要真的连上 `relayUrls` 里那个占位地址（跟已有的
    /// `relay_map_applies_auth_token_when_present` 那批测试一样，全程没有真实网络往返）。
    #[tokio::test]
    async fn shutdown_marks_the_sentinel_flag_before_closing() {
        let endpoint = ClientEndpoint::bind(SecretKey::generate(), &parameters(None), false)
            .await
            .expect("bind 不应该失败——只是开本地 socket，不需要真的连上 relay");
        let flag = endpoint.shutdown_flag_for_test();
        assert!(!flag.load(Ordering::SeqCst), "bind 刚完成，还没调用 shutdown，标志位应该是 false");

        endpoint.shutdown().await.expect("shutdown 不应该失败");

        assert!(flag.load(Ordering::SeqCst), "shutdown() 必须把标志位置为 true，Drop 据此判断要不要打 WARN");
    }

    /// 【反证，跟上一条成对】直接 drop（不调用 `shutdown()`，这正是 `SelectedTransport::
    /// Iroh` 目前被用完之后的真实命运）——标志位必须保持 `false`，证明 `Drop` 在这种情况
    /// 下**会**判定"需要打 WARN"（不直接断言 WARN 文本本身，断言的是驱动它的那个条件）。
    #[tokio::test]
    async fn dropping_without_shutdown_leaves_the_sentinel_flag_unset() {
        let endpoint = ClientEndpoint::bind(SecretKey::generate(), &parameters(None), false)
            .await
            .expect("bind 不应该失败");
        let flag = endpoint.shutdown_flag_for_test();

        drop(endpoint);

        assert!(
            !flag.load(Ordering::SeqCst),
            "没有调用 shutdown() 就直接 drop，标志位应该保持 false——这正是 Drop 里 WARN 分支的触发条件，\
             如果这里是 true，说明哨兵逻辑本身失效了，Drop 永远不会警告"
        );
    }

    #[tokio::test]
    async fn bind_with_force_relay_clears_ip_transports_while_normal_keeps_them() {
        let forced = ClientEndpoint::bind(SecretKey::generate(), &parameters(None), true)
            .await
            .expect("force_relay=true bind 不应失败");
        assert_eq!(
            forced.endpoint().addr().ip_addrs().count(),
            0,
            "force_relay=true 必须清除 IP transport 地址，仅保留 relay"
        );
        assert!(
            forced.endpoint().bound_sockets().is_empty(),
            "force_relay=true 不应绑定任何本地 IP socket"
        );
        forced.shutdown().await.expect("shutdown 不应失败");

        let normal = ClientEndpoint::bind(SecretKey::generate(), &parameters(None), false)
            .await
            .expect("force_relay=false bind 不应失败");
        assert!(
            normal.endpoint().addr().ip_addrs().count() > 0,
            "对照：force_relay=false 必须保留本地 IP transport 地址"
        );
        normal.shutdown().await.expect("shutdown 不应失败");
    }

    #[tokio::test]
    async fn close_with_timeout_returns_true_when_future_completes_within_limit() {
        let completed = close_with_timeout(async {}, Duration::from_secs(1)).await;
        assert!(completed, "在超时前正常完成的关闭 future 应返回 true");
    }

    #[tokio::test]
    async fn close_with_timeout_returns_false_when_future_times_out() {
        let started = std::time::Instant::now();
        let completed =
            close_with_timeout(std::future::pending::<()>(), Duration::from_millis(20)).await;
        assert!(!completed, "永不完成的关闭 future 触发超时应返回 false");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "超时兜底应按上限及时返回，不应长期阻塞"
        );
    }
}
