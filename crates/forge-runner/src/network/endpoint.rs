//! D 档 T12：runner 的 Iroh Endpoint 创建（13-04 §9.1）。
//!
//! 【T12 范围】只做 Endpoint 的 bind（identity + relay mode + ALPN），不涉及 Router /
//! capability verifier / session（那些是 T13）。`RunnerIrohRuntime` 暂时只有 endpoint +
//! identity 两个字段，router/shutdown 留 T13 补。

use std::str::FromStr;

use anyhow::{Context, Result};
use forge_proto::data_plane::FORGE_DATA_ALPN;
use forge_proto::generated::network_parameters_response::NetworkParametersResponse;
use iroh::endpoint::{Endpoint, presets};
use iroh::{EndpointId, RelayMap, RelayMode, RelayUrl, SecretKey};

use crate::config::IrohConfig;

/// 一个已 bind 的 Iroh Endpoint runtime。T12 只含 endpoint + identity；`router`/`shutdown`
/// 是 T13（capability verifier + session registry）加。
pub struct RunnerIrohRuntime {
    pub endpoint: Endpoint,
    pub identity: EndpointId,
}

/// 创建并 bind Endpoint。`parameters` 来自 Manager（`GET network-parameters`，T09 的 manager
/// 路由）——relay URL 不写在 runner.toml，Manager 是部署网络参数真相（13-04 §4.1）。
///
/// 【2026-09-07，grbs iroh-multihome 第 2+3 步】`cfg.multihome_relay_urls` 非空时，
/// 不再走单 home 的 `relay_mode(RelayMode::Custom(..))`，改为对配置里列出的每个 URL
/// 各调一次 `add_relay_transport()`——每次调用各开一个独立 relay transport/actor，
/// 运行时会同时维持多个 home relay（第 1/1.5 步实验已验证：`experiments/README.md`）。
/// 只调一次时（`multihome_relay_urls` 恰好 1 条）等价于单 home：fork 侧的
/// `is_multihome = relay_transport_configs.len() > 1` 门禁（`socket.rs`）在这种情况下
/// 本来就不会触发 force-home 逻辑，这里不需要重复判断。
///
/// 这依赖 `third_party/iroh-1.0.3-multihome/`（第 3 步，用户拍板 vendor 进本仓库，见
/// 根 `Cargo.toml` 的 `[patch.crates-io]` 注释与 `scripts/verify-vendored-iroh.sh`）
/// 里的 `add_relay_transport` 补丁 API，不是上游公开接口。
pub async fn start(
    cfg: &IrohConfig,
    secret: SecretKey,
    parameters: NetworkParametersResponse,
) -> Result<RunnerIrohRuntime> {
    let relay_map = relay_map_from_parameters(&parameters)?;

    let identity = secret.public();

    // bind_addr 默认 "0.0.0.0:0" 就是 builder 的默认 transports，等价；只有显式指定了
    // 非默认地址时才需要 clear_ip_transports + 按 v4/v6 添加（13-04 §9.1 的建议）。T12
    // 先用简单形式（.bind_addr），bind_v6 的显式多栈处理留后续。
    let mut builder = Endpoint::builder(presets::Minimal).secret_key(secret).alpns(vec![FORGE_DATA_ALPN.to_vec()]);

    let multihome_nodes = multihome_relay_nodes(cfg, &relay_map)?;
    if multihome_nodes.is_empty() {
        // 旧行为，逐字节不变：单 home。
        builder = builder.relay_mode(RelayMode::Custom(relay_map));
    } else {
        // 多 home：`Builder::empty()`/`presets::Minimal` 都不预置任何 relay transport
        // （只有 v4/v6 IP transport），所以这里全靠循环 `add_relay_transport` 逐个加，
        // 不会有"漏了 relay_mode 调用、残留一个默认 relay transport"的问题。
        for node in multihome_nodes {
            builder = builder.add_relay_transport(RelayMap::from_iter([node]));
        }
    }

    if cfg.force_relay {
        // T20：强制 relay-only（禁用 direct 打洞）。relay-only 测试场景用——iroh 的
        // `endpoint_two_relay_only_no_ip` 测试同款手段，避免 Docker 同 bridge 直连导致假绿。
        builder = builder.clear_ip_transports();
    }
    let endpoint = builder
        .bind_addr(cfg.bind_v4.as_str())
        .context("Iroh bind_v4 不是合法地址")?
        .bind()
        .await
        .context("bind Iroh Endpoint 失败")?;

    Ok(RunnerIrohRuntime { endpoint, identity })
}

/// 从 `NetworkParametersResponse` 构造 `RelayMap`。relay shared_token（T12 留白，T20 补）：自建
/// relay 用 `access.shared_token` 鉴权时，runner 连 relay 要带 auth token（13-05 §4.2）；manager
/// 没配 token（公开 relay/无鉴权）时为 None。抽成函数便于反证测试（否则要真 bind endpoint）。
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

/// 把 `cfg.multihome_relay_urls`（字符串）解析、校验成 Manager relay_map 里对应的
/// `RelayConfig` 节点列表（含各自的 auth token）。空配置返回空 Vec——调用方据此判断
/// 走单 home 还是多 home 分支。抽成纯函数（不碰 `Endpoint`/`Builder`），便于反证测试
/// "配了一个 Manager 没告诉这台 runner 的 URL 时必须 fail fast"这条规则，不需要真的
/// bind 一次 Endpoint。
fn multihome_relay_nodes(cfg: &IrohConfig, relay_map: &RelayMap) -> Result<Vec<std::sync::Arc<iroh::RelayConfig>>> {
    cfg.multihome_relay_urls
        .iter()
        .map(|raw_url| {
            let url = RelayUrl::from_str(raw_url).with_context(|| format!("runner.toml 的 multihome_relay_urls 里有一条不合法的 URL: {raw_url}"))?;
            relay_map.get(&url).with_context(|| {
                format!(
                    "runner.toml 的 multihome_relay_urls 配了 {raw_url}，但 Manager 下发的 \
                     network-parameters.relay_urls 里没有这一条——multihome_relay_urls 必须是 \
                     Manager 下发列表的子集，请检查两边配置是否一致"
                )
            })
        })
        .collect()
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

    fn cfg_with_multihome(urls: &[&str]) -> IrohConfig {
        IrohConfig {
            multihome_relay_urls: urls.iter().map(|s| s.to_string()).collect(),
            ..IrohConfig::default()
        }
    }

    /// 旧行为不变：`multihome_relay_urls` 为空 → 返回空 Vec，`start()` 据此走
    /// `relay_mode(RelayMode::Custom(..))` 单 home 分支，跟打这个补丁之前逐字节一致。
    #[test]
    fn multihome_relay_nodes_empty_when_not_configured() {
        let map = relay_map_from_parameters(&parameters(None)).unwrap();
        let nodes = multihome_relay_nodes(&cfg_with_multihome(&[]), &map).unwrap();
        assert!(nodes.is_empty());
    }

    /// 多 home 场景下，配置的每个 URL 都要能在 Manager relay_map 里查到对应节点
    /// （且带上该节点各自的 auth token——验证的是"取的是哪个节点"，不是重新构造一个）。
    #[test]
    fn multihome_relay_nodes_resolves_each_configured_url() {
        let map = RelayMap::from_iter(
            [RelayUrl::from_str("https://relay-a.example.com").unwrap(), RelayUrl::from_str("https://relay-b.example.com").unwrap()]
                .into_iter()
                .map(|url| iroh::RelayConfig::new(url, None).with_auth_token("token-for-this-relay")),
        );

        let nodes = multihome_relay_nodes(&cfg_with_multihome(&["https://relay-a.example.com", "https://relay-b.example.com"]), &map).unwrap();

        assert_eq!(nodes.len(), 2);
        assert!(nodes.iter().all(|n| n.auth_token.as_deref() == Some("token-for-this-relay")));
    }

    /// 🔴 反证核心：`multihome_relay_urls` 里有一条 Manager relay_map 根本不认识的 URL，
    /// 必须整体报错 fail fast，不能悄悄跳过那一条只用剩下能用的（那是把"配错了"伪装成
    /// "少一个 home"，用户不会有任何信号）。撤销 `.with_context` 那个 `?` 传播 → 这条测试
    /// 会失败（变成 Ok 或 panic）。
    #[test]
    fn multihome_relay_nodes_fails_fast_on_url_not_in_manager_relay_map() {
        let map = relay_map_from_parameters(&parameters(None)).unwrap(); // 只含 relay-a
        let err = multihome_relay_nodes(&cfg_with_multihome(&["https://relay-a.example.com", "https://relay-never-told-about.example.com"]), &map).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("relay-never-told-about.example.com"), "报错信息应指出具体是哪条 URL 配错了，实际: {msg}");
    }

    fn parameters_with_two_relays() -> NetworkParametersResponse {
        serde_json::from_value(serde_json::json!({
            "dataPlaneWireVersion": 1,
            "alpn": "forge/data/1",
            "relayUrls": ["https://relay-a.example.com", "https://relay-b.example.com"],
            "relayAuthToken": null,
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

    fn cfg_with_multihome_bound_to_loopback(urls: &[&str]) -> IrohConfig {
        IrohConfig { bind_v4: "127.0.0.1:0".to_string(), ..cfg_with_multihome(urls) }
    }

    /// 【集成校验，不只是纯函数】真的调用 `start()` 走一次完整 bind，确认
    /// `multihome_relay_nodes` 算出来的节点真能喂给 `add_relay_transport` 且不 panic/报错——
    /// 光测 `multihome_relay_nodes` 本身测不出"builder 链式调用顺序/类型状态对不对"这类
    /// 集成层面的问题（第 1/1.5 步实验已经验证过底层机制本身运行时成立，这里补"生产
    /// config → 生产 start() 这一段接线对不对"）。第 3 步（vendor 打了补丁的 iroh 进
    /// `third_party/`）落地后，这条测试从"需要本机临时 patch 才能跑"变成了默认就跑。
    /// 用不可达的 relay 域名——`bind()` 只构造 Endpoint、异步发起后续连接，不需要 relay
    /// 真的可达就能返回 Ok。
    #[tokio::test]
    async fn start_binds_successfully_with_multiple_configured_relays() {
        let cfg = cfg_with_multihome_bound_to_loopback(&["https://relay-a.example.com", "https://relay-b.example.com"]);

        let runtime = start(&cfg, SecretKey::generate(), parameters_with_two_relays()).await.expect("多 home 配置下 start() 应该 bind 成功");

        // home_relay_status() 报的条数应等于配置的 URL 数——证明两个 add_relay_transport
        // 真的各自生效，不是被 relay_mode() 覆盖成了 1 个。
        // 🔴 bind() 刚返回时 relay actor 还没来得及往 watcher 里写第一条状态（跟第 1 步实验
        // main.rs 的 dump_status 调用惯例一致：都要等一等，不能假设 bind 完成==状态已就绪），
        // 所以这里轮询等，不是直接同步 `.get()`。
        use iroh::Watcher as _;
        let mut watcher = runtime.endpoint.home_relay_status();
        let statuses = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let current = watcher.get();
                if current.len() >= 2 {
                    return current;
                }
                let _ = watcher.updated().await;
            }
        })
        .await
        .expect("5 秒内应该看到两个 home relay 状态条目（不可达域名也应该先出现一条'尝试中'的状态）");
        assert_eq!(statuses.len(), 2, "两个 add_relay_transport 应各自产生一个 home relay 状态，实际: {statuses:?}");
    }
}
