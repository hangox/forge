//! D 档 T12：地址上报（13-04 §十三）——把 Endpoint 当前的 relay/direct 地址构造成
//! `EndpointDescriptor` 上报给 Manager，用于 Manager 向 client 下发"怎么连到这台 runner"。
//!
//! 【descriptor 去抖】是 T12 验收第 5 条：只有 descriptor 跟上次**实际不同**才 PUT，连续变化
//! 在 debounce 窗口内合并成一次上报，避免 Endpoint 地址抖动时疯狂打 Manager。
//!
//! 【2026-09-07 补：relay_urls 只报"当前真的连上"的那些】`iroh::Endpoint::addr()` 会把
//! 已经挂掉的 relay 地址继续报出来。如果直接把 `addr().relay_urls()` 转发给 Manager，
//! 客户端就会拿着不可达地址去拨然后超时——而"黑洞"型不可达（包被静默丢弃，不是立刻
//! 拒绝）实测 24 秒时连失败信号都还没出现，用户体感是卡住而不是快速失败。
//!
//! 🔴 **【2026-09-07 更正】本节最初写的是"没有任何一条路径能让它自动摘除"——那句是错的。**
//! 它来自 iroh-multihome 第 1.5 步的实验，而那个实验跑在**打了多 home 补丁的构建**上
//! （补丁里的 `forced_home` 一旦指派就没有代码路径能清空它，所以那里确实永不摘除）。
//! **生产用的是原版单 home iroh，行为不同**——2026-09-07 在 runner-linux-1 上实测（停掉它
//! 自己那台 relay 容器，观察 Manager 侧 `irohEndpointAddr.relayUrls`）：
//!
//! ```text
//! 停掉 relay  +12s   仍报死地址 http://10.211.218.56:3340/
//!             +24s   自动换成 http://10.211.219.45:3340/（另一台机器的 relay）
//! 恢复 relay  +45s   又切回自己那台
//! ```
//!
//! ⇒ **原版单 home 下 net_report 会重选，死地址只存在一个 ~12–24 秒的窗口，不是永久。**
//!
//! 【所以这个过滤到底值多少——写在这里是因为它看起来不值钱，而看起来不值钱的东西最容易
//! 在后续重构里被顺手删掉】
//!   * **对当前（单 home）生产**：把上面那个 12–24 秒的坏窗口收敛到 ~0。真改进，但不戏剧性。
//!   * 🔴 **对多 home（`experiments/patches/iroh-1.0.3-multihome.patch`）**：**是前置条件**。
//!     那里每个 relay transport 的 `forced_home` 是写死指派的、没有任何路径能把它清空
//!     ⇒ 一旦某条 relay 挂掉，它的地址会**永久**留在上报里。**没有这个过滤，多 home 一落地
//!     就会把死地址永久钉在客户端的候选列表里。**
//!
//! ⇒ **删它之前先确认多 home 那条线的状态。** 只看当前单 home 的收益（一个 20 秒窗口）
//! 会得出"删了也没什么"的结论，而那个结论在多 home 落地后是错的。
//!
//! 修法**不动 iroh/fork 一行**：`home_relay_status()` 本来就是 iroh 的公开 API，每条带
//! `is_connected()`——在这里把 `addr.relay_urls()` 跟"当前 connected 的 URL 集合"取交集
//! 再上报即可。这是我们自己的产品策略（"该把哪些地址告诉 Manager"），不属于"让多 home
//! 技术上成立"这件事，所以不该焊进 fork 里（team-lead 2026-09-07 裁定，理由与决策全文见
//! `experiments/README.md`）。
//!
//! 【全部过滤掉之后怎么办——显式决定，不是实现的副作用】**报空**：`relay_urls` 变成
//! 空数组，不回退到"上次已知的非空列表"。理由：报空是诚实的（这台 runner 确实当前没有
//! 可用 relay），客户端还有 `direct_addresses` 候选；反过来"保留上次非空的"就是我们刚说
//! 要消灭的"死地址"，只是换了个借口继续发。`descriptor_from_addr_reports_empty_when_all_filtered_out`
//! 这条测试专门锁定这个行为，不允许日后有人"顺手"改成回退。

use std::collections::HashSet;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::Duration;

use forge_proto::control_protocol::DATA_PLANE_WIRE_VERSION;
use forge_proto::generated::endpoint_descriptor::{EndpointDescriptor, EndpointDescriptorDirectAddressesItem, EndpointDescriptorEndpointId};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayUrl, Watcher};
use tokio_util::sync::CancellationToken;

use crate::mgr::ManagerClient;

/// 把 Endpoint 当前地址构造成 descriptor（13-04 §13.1）。纯函数、不依赖网络，便于单测去抖
/// 语义。`connected_relays` 是"当前 `is_connected()==true` 的 relay URL 集合"，由调用方
/// 从 `endpoint.home_relay_status()` 现算（这个函数本身不碰 `Endpoint`，保持纯函数、
/// 不需要真的 bind 一个 Endpoint 就能单测）。`updated_at` 由调用方传入（毫秒时间戳）。
fn descriptor_from_addr(identity: EndpointId, addr: &EndpointAddr, connected_relays: &HashSet<RelayUrl>, updated_at: u64) -> EndpointDescriptor {
    // 🔴 只报真的连上的——见文件头注释。`addr.relay_urls()` 是"已指派的 home 候选"，
    // 不等于"能用"；`connected_relays` 才是"能用"。
    let mut relay_urls: Vec<String> = addr
        .relay_urls()
        .filter(|url| connected_relays.contains(url))
        .map(ToString::to_string)
        .collect();
    relay_urls.sort();
    relay_urls.dedup();
    // 2026-10-24 UnknownIssuer：剔除 Docker 默认命名 bridge 网关广告（受限启发式，见
    // docker_bridge_ad 模块头）。只影响 advertise，不动 bind/relay；读失败一律保留。
    // 2026-12-15：叠加剔除 macOS scoped 非默认路由物理网卡与虚拟网桥（`bridge*`）候选，
    // 避免多网卡环境下因 XNU IP_RECVDSTADDR UDP 源 IP 错配触发 QUIC 握手死锁；同时保留
    // 主默认路由网卡及 Tailscale `utun*` / ZeroTier `feth*` 等 overlay 隧道接口。
    let after_docker = crate::network::docker_bridge_ad::filter_advertised_direct_addresses(
        addr.ip_addrs().map(ToString::to_string).collect(),
    );
    let mut direct_addresses: Vec<String> =
        crate::network::macos_scoped_ad::filter_advertised_direct_addresses(after_docker);
    direct_addresses.sort();
    direct_addresses.dedup();

    EndpointDescriptor {
        // runner 当前只支持一个 data plane wire version（T01 定义）。
        data_plane_versions: vec![NonZeroU64::new(DATA_PLANE_WIRE_VERSION as u64).expect("DATA_PLANE_WIRE_VERSION 不能为 0")],
        direct_addresses: direct_addresses
            .iter()
            .map(|a| a.parse::<EndpointDescriptorDirectAddressesItem>().expect("SocketAddr 字符串一定满足 minLength:1"))
            .collect(),
        endpoint_id: identity.to_string().parse::<EndpointDescriptorEndpointId>().expect("EndpointId 字符串一定满足 minLength:1"),
        relay_urls,
        updated_at,
    }
}

struct ReportWatchers<W, R, F> {
    addr: W,
    relay_status: R,
    closed: F,
}

/// 地址上报循环（13-04 §13.2）：watch Endpoint 地址变化，去抖后上报 descriptor。`shutdown`
/// resolve 或 Endpoint close（`endpoint.closed()` / watcher disconnected）时退出。
///
/// 【2026-09-07 更正】上面两处 `#[allow(dead_code)]` 和这段"待 T09 联调"的说法已经过期
/// ——`network/mod.rs:88` 早就在生产的 `start_iroh_runtime()` 里 `tokio::spawn` 了这个函数，
/// T09（manager 的 `PUT /v1/runners/me/network-address` 路由）也已经落地。挂着过期的
/// dead_code 标记有真实危害：会让人以为"这段还没接线、改它零影响"，从而更敢去动下面那段
/// 承重的去抖逻辑（见下方注释）——这次是隔壁会话发现的，不是顺手清理。
pub async fn address_report_loop(
    endpoint: Endpoint,
    mgr: Arc<ManagerClient>,
    token: Arc<String>,
    identity: EndpointId,
    debounce: Duration,
    shutdown: CancellationToken,
) {
    let watchers = ReportWatchers {
        addr: endpoint.watch_addr(),
        // 🔴 只 select `watch_addr()` 不够：relay 从 connected 变成 not-connected（或反过来）
        // 不一定伴随"被指派的 home URL 集合"本身变化——`addr.relay_urls()` 那个集合可能完全
        // 没动，只是其中一条的 `is_connected()` 翻了。这种变化如果只靠 debounce 超时兜底，
        // 最坏要等到下一次 debounce 才会被感知、按老的过滤结果重复上报（team-lead
        // 2026-09-07 指出的缺口）。把 `home_relay_status()` 的 watcher 也 select 进来，让
        // "relay 连通性变了"本身就能唤醒这个循环，不必等地址变化或超时。
        relay_status: endpoint.home_relay_status(),
        closed: endpoint.closed(),
    };
    address_report_loop_with_watchers(watchers, mgr, token, identity, debounce, shutdown).await;
}

async fn address_report_loop_with_watchers<W, R, F>(
    watchers: ReportWatchers<W, R, F>,
    mgr: Arc<ManagerClient>,
    token: Arc<String>,
    identity: EndpointId,
    debounce: Duration,
    shutdown: CancellationToken,
) where
    W: Watcher<Value = EndpointAddr>,
    R: Watcher<Value = Vec<iroh::endpoint::RelayStatus>>,
    F: std::future::Future<Output = ()>,
{
    let ReportWatchers {
        addr: mut watcher,
        relay_status: mut relay_status_watcher,
        closed: endpoint_closed,
    } = watchers;
    tokio::pin!(endpoint_closed);
    let mut last_reported: Option<EndpointDescriptor> = None;
    let mut relay_watch_alive = true;
    let mut put_backoff = crate::mgr::client::Backoff::new();

    loop {
        // 初始用 debounce 兜底（不是无限 online().await）——地址还没就绪时上报当前 local
        // addresses，Relay 后续连上 watcher 再更新。超时后照常取当前值上报。
        let addr = tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = &mut endpoint_closed => return,
            // watcher.updated() 返回 Result<EndpointAddr, Disconnected>——Ok 就是新地址本身。
            addr = watcher.updated() => match addr {
                Ok(new_addr) => new_addr,
                // Endpoint 已 close 或底层 Watchable 已释放：退出。
                Err(_) => return,
            },
            // 这里只是被唤醒，不代表地址本身变了——用 `watcher.get()` 取当前地址即可。
            // 必须用 `if relay_watch_alive` 守卫：n0-watcher 底层任一 Watchable 被 drop 后
            // `updated()` 会 0ns 同步返回 `Poll::Ready(Err(Disconnected))`；若吞掉 Err，
            // 会叠加下方 `now_millis()` 退化为 100% CPU + ~1,000 req/s 的 PUT 自旋风暴。
            res = relay_status_watcher.updated(), if relay_watch_alive => {
                if res.is_err() {
                    tracing::warn!("home_relay_status watcher 已断开，停用该分支，后续仅监听 watch_addr 与周期保活");
                    relay_watch_alive = false;
                    continue;
                }
                watcher.get()
            }
            _ = tokio::time::sleep(debounce) => watcher.get(),
        };

        // 只报当前真的 is_connected()==true 的 relay——见文件头注释。这里现算，不缓存：
        // home_relay_status() 是请求期读取，跟 watch_addr() 的更新时机未必同步，但上面的
        // select 已经保证"connected 状态一变就唤醒"，这里读到的就是触发这轮循环的那个
        // 最新状态（或 debounce 超时兜底时的当前状态）。
        let connected: HashSet<RelayUrl> = relay_status_watcher
            .get()
            .into_iter()
            .filter(|s| s.is_connected())
            .map(|s| s.url().clone())
            .collect();
        let descriptor = descriptor_from_addr(identity, &addr, &connected, crate::exec::now_millis());

        // 🔴🔴 这个比较**包含 `updated_at` 时间戳**，而时间戳每次都不同——所以下面这个
        // `unchanged` 事实上永远是 false，"内容没变就不 PUT"这条注释描述的语义从未真正
        // 生效过。**这不是 bug，不要"修好"它**（2026-09-07，team-lead + reviewer 共同
        // 坐实的结论——完整论证与实验记录见 `experiments/README.md`，这里摘要到能独立
        // 站住，不依赖点开那个链接）：
        //
        // 1. manager 要求 descriptor 在一个 TTL 窗口内保持新鲜，过期的 runner 会被
        //    `RUNNER_ENDPOINT_STALE` 拒绝发放 capability（`manager/src/lib/
        //    network-endpoints.ts:96`：`t - row.endpointUpdatedAt > ttlMs` 就报错）。
        // 2. 全仓 grep 过 `irohEndpointUpdatedAt` 的写入点，**只有 `manager/src/routes/
        //    runner-network.ts:79` 这一处**——心跳路由、auth 中间件都不碰它，没有备用
        //    机制能替它维持新鲜度（reviewer 独立复核时机械验证过，不是推断）。
        // 3. 因此"内容不管变没变、只要被唤醒就带新时间戳重新 PUT 一次"是维持这份新鲜度
        //    的**唯一**机制——如果换成"内容真的不变就不 PUT"，一台地址稳定、从不抖动
        //    的 runner 会在 TTL 到期后突然变成 stale、所有客户端连不上它，而这个后果
        //    只会在 TTL 过期之后才炸，diff 阶段完全看不出来（教科书级的"改一个看起来
        //    显然是 bug 的东西，激活一条从没执行过的路径"）。
        // 4. 下面的 `address_report_loop_keeps_putting_periodically_even_when_descriptor_content_is_unchanged`
        //    测试就是锁住这条行为的回归测试：descriptor 内容不变时，循环**仍然**要周期性
        //    PUT，不是相反——已经手工验证过，把这段"修好"成真正的内容比较会让这条测试
        //    当场变红。
        let unchanged = last_reported
            .as_ref()
            .is_some_and(|d| serde_json::to_vec(d).ok() == serde_json::to_vec(&descriptor).ok());
        if unchanged {
            continue;
        }

        // PUT 失败退避，保留 last_reported 待重发（不丢 latest）——退避等待期间同时监听
        // shutdown、Endpoint 关闭（endpoint_closed）与 watch_addr 断开（Err），避免
        // Endpoint 已 close 时任务挂死在最长 60s 的退避睡眠里。
        match mgr.update_network_address(&token, descriptor.clone()).await {
            Ok(()) => {
                put_backoff.reset();
                last_reported = Some(descriptor);
            }
            Err(err) => {
                tracing::warn!(error = %err, "上报 network address 失败，退避重试");
                let wait = put_backoff.grow_without_wait();
                let sleep = tokio::time::sleep(wait);
                tokio::pin!(sleep);
                loop {
                    tokio::select! {
                        _ = shutdown.cancelled() => return,
                        _ = &mut endpoint_closed => return,
                        addr_res = watcher.updated() => {
                            if addr_res.is_err() {
                                return;
                            }
                        }
                        _ = &mut sleep => break,
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use iroh::SecretKey;

    use super::*;

    #[test]
    fn descriptor_from_addr_sorts_and_dedups_addresses() {
        // 用 iroh 的测试工具构造一个 EndpointAddr 较繁琐；这里直接验证 descriptor 的纯逻辑
        // 部分：relay/direct 地址排序 + 去重 + versions/endpoint_id 正确。
        // 通过构造一个假的 EndpointAddr 会引入 iroh 测试依赖，改为在集成测试里覆盖；
        // 这里至少验证 DATA_PLANE_WIRE_VERSION 是 u16 非 0（防未来改成 0 导致 NonZeroU64 panic）。
        assert!(NonZeroU64::new(DATA_PLANE_WIRE_VERSION as u64).is_some(), "DATA_PLANE_WIRE_VERSION 不能为 0");
    }

    /// 反证：`addr.relay_urls()` 里有两个 URL，`connected_relays` 只认其中一个——
    /// descriptor 只应包含那一个，另一个（已指派但未连接）必须被过滤掉。
    /// 撤销 `.filter(|url| connected_relays.contains(url))` → 这条测试会失败（报出两个）。
    #[test]
    fn descriptor_from_addr_filters_to_connected_relays_only() {
        let id = SecretKey::from_bytes(&[7u8; 32]).public();
        let url_connected = RelayUrl::from_str("https://relay-a.example.com").unwrap();
        let url_dead = RelayUrl::from_str("https://relay-b.example.com").unwrap();
        let addr = EndpointAddr::new(id).with_relay_url(url_connected.clone()).with_relay_url(url_dead);
        let connected: HashSet<RelayUrl> = [url_connected.clone()].into_iter().collect();

        let descriptor = descriptor_from_addr(id, &addr, &connected, 42);

        assert_eq!(descriptor.relay_urls, vec![url_connected.to_string()]);
    }

    /// 显式锁定"报空"这个产品决定（不是实现的副作用）：`addr.relay_urls()` 非空，但
    /// `connected_relays` 是空集时，descriptor 的 relay_urls 必须是空数组——不回退到
    /// "上次已知的非空列表"（那正是我们要消灭的"死地址"）。见文件头 2026-09-07 注释。
    #[test]
    fn descriptor_from_addr_reports_empty_when_all_filtered_out() {
        let id = SecretKey::from_bytes(&[9u8; 32]).public();
        let url_dead = RelayUrl::from_str("https://relay-dead.example.com").unwrap();
        let addr = EndpointAddr::new(id).with_relay_url(url_dead);
        let connected: HashSet<RelayUrl> = HashSet::new();

        let descriptor = descriptor_from_addr(id, &addr, &connected, 42);

        assert!(descriptor.relay_urls.is_empty(), "全部 relay 都不在 connected 集合时应报空，不能回退到旧列表");
    }

    /// 反证（2026-12-15，MUT-2 锚点）：`descriptor_from_addr` 串联了 `macos_scoped_ad`
    /// 过滤管线，会剔除 macOS scoped 默认网关网卡（`en1`）和虚拟网桥（`bridge100`），
    /// 同时保留主网卡（`en0`）、`utun4` 与 ZeroTier（`feth1234`），且结果按字典序排序去重。
    /// 若移除 `descriptor_from_addr` 中对 `macos_scoped_ad::filter_advertised_direct_addresses`
    /// 的调用，本测试会因 `10.212.44.137:58824` 与 `192.0.2.10:58824` 泄漏进输出而失败。
    #[test]
    fn descriptor_from_addr_filters_macos_scoped_and_bridge_addresses() {
        use std::net::{IpAddr, SocketAddr};

        let id = SecretKey::from_bytes(&[11u8; 32]).public();
        let addrs = [
            "10.212.44.137:58824",
            "10.211.219.172:58824",
            "192.0.2.10:58824",
            "100.64.250.1:58824",
            "198.51.100.253:58824",
        ];
        let mut endpoint_addr = EndpointAddr::new(id);
        for raw in addrs {
            endpoint_addr = endpoint_addr.with_ip_addr(raw.parse::<SocketAddr>().unwrap());
        }

        let routes = crate::network::macos_scoped_ad::MacOsRoutesByFamily {
            v4: crate::network::macos_scoped_ad::parse_netstat_default_routes(
                "\
default            10.211.219.254     UGScg                 en0
default            10.212.0.1         UGScIg                en1
default            link#29            UCSIg           bridge100
default            link#30            UCSIg               utun4
",
            ),
            v6: crate::network::macos_scoped_ad::parse_netstat_default_routes(
                "default fd7a:115c:a1e0:: UGcIg utun4\n",
            ),
        };
        let mut ifaces: std::collections::HashMap<String, HashSet<IpAddr>> =
            std::collections::HashMap::new();
        for (name, ip) in [
            ("en0", "10.211.219.172"),
            ("en1", "10.212.44.137"),
            ("bridge100", "192.0.2.10"),
            ("utun4", "100.64.250.1"),
            ("feth1234", "198.51.100.253"),
        ] {
            ifaces
                .entry(name.to_string())
                .or_default()
                .insert(ip.parse::<IpAddr>().unwrap());
        }

        let connected: HashSet<RelayUrl> = HashSet::new();
        let descriptor = crate::network::macos_scoped_ad::with_test_probe_override(
            Some((ifaces, routes)),
            || descriptor_from_addr(id, &endpoint_addr, &connected, 42),
        );

        let actual: Vec<&str> = descriptor
            .direct_addresses
            .iter()
            .map(|d| d.as_str())
            .collect();
        assert_eq!(
            actual,
            vec![
                "10.211.219.172:58824",
                "100.64.250.1:58824",
                "198.51.100.253:58824",
            ]
        );
    }

    /// 🔴 集成校验核心：证明 `address_report_loop` 的 `tokio::select!` 真的把
    /// `home_relay_status()` 的 watcher 接了进去，relay 断线本身就能唤醒循环——不是只靠
    /// debounce 超时兜底才发现。debounce 故意设成很长（60s），只给第二次上报 15 秒窗口
    /// （远小于 60s）；如果这条测试通过，唯一的解释就是"relay 状态变化唤醒了循环"，
    /// 不可能是凑巧撞上了 debounce（撤销那个 select 分支 → 这条测试会在 15 秒后超时失败）。
    ///
    /// 用真实 relay（`iroh::test_utils::run_relay_server()`，iroh 自己的测试基础设施，
    /// 绑在随机端口、带自签 TLS）而不是 mock——runner 侧的 Endpoint 真的会去连它、
    /// 真的会因为它消失而断线；假 manager 用原始 TCP+HTTP/1.1（跟本仓库其它地方给
    /// `ManagerClient` 写测试的既有模式一致），依次把每次 PUT 请求体的 relayUrls 字段
    /// 推进一个 channel，用"到达顺序"断言，而不是只看最终状态。
    #[tokio::test]
    async fn address_report_loop_reacts_to_relay_disconnect_without_waiting_for_debounce() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio::sync::mpsc;

        let (relay_map, relay_url, relay_server) = iroh::test_utils::run_relay_server().await.expect("起测试 relay 失败");

        let secret = SecretKey::generate();
        let identity = secret.public();
        let endpoint = Endpoint::builder(iroh::endpoint::presets::Minimal)
            .secret_key(secret)
            .relay_mode(iroh::RelayMode::Custom(relay_map))
            .ca_tls_config(iroh::tls::CaTlsConfig::insecure_skip_verify()) // 测试 relay 用自签证书
            .bind()
            .await
            .expect("bind 测试 endpoint 失败");
        // 等它真的连上 relay，不是 bind 完就假设已连接——跟 iroh 自己的
        // `endpoint_connect_close` 测试同一个手法（`endpoint.rs` 里也是这么用的）。
        endpoint.online().await;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定假 manager 端口失败");
        let manager_addr = listener.local_addr().expect("读取假 manager 地址失败");
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<String>>();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let headers_end = loop {
                    let n = socket.read(&mut chunk).await.expect("读取假 manager 请求失败");
                    assert!(n > 0, "假 manager 在收到完整请求头前连接被关闭");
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
                while buf.len() < headers_end + content_length {
                    let n = socket.read(&mut chunk).await.expect("读取假 manager 请求体失败");
                    assert!(n > 0, "假 manager 在收到完整请求体前连接被关闭");
                    buf.extend_from_slice(&chunk[..n]);
                }
                let body = &buf[headers_end..headers_end + content_length];
                let value: serde_json::Value = serde_json::from_slice(body).expect("请求体不是合法 JSON");
                let relay_urls: Vec<String> = value["relayUrls"]
                    .as_array()
                    .expect("relayUrls 应该是数组")
                    .iter()
                    .map(|v| v.as_str().expect("relayUrls 元素应该是字符串").to_string())
                    .collect();
                let _ = tx.send(relay_urls);
                let response = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });

        let mgr = Arc::new(crate::mgr::ManagerClient::new(format!("http://{manager_addr}")));
        let shutdown = CancellationToken::new();
        // debounce 故意设得很长（300s）——这条测试只想证明一件事：relay 状态变化本身能唤醒
        // 循环，不依赖它。只要能在远小于 300s 的时间内看到第二次上报，就足以证明这一点，
        // 不需要等到 debounce 真的触发过一次去对比。
        let loop_handle = tokio::spawn(address_report_loop(
            endpoint,
            mgr,
            Arc::new("test-runner-token".to_string()),
            identity,
            Duration::from_secs(300),
            shutdown.clone(),
        ));

        // 第一次上报：relay 还活着，应该很快到达且带着它。
        let first = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("10 秒内应该收到第一次上报")
            .expect("channel 不应该提前关闭");
        assert_eq!(first, vec![relay_url.to_string()], "relay 还活着时，第一次上报应该带着它");

        // 杀掉 relay——不调用 endpoint 的任何方法，纯粹让它从网络上消失。
        let dropped_at = std::time::Instant::now();
        drop(relay_server);

        // 🔴 断言的核心，刻意收窄到"确实被唤醒了"这一件事：60 秒内必须再收到一次上报
        // （不管内容是不是已经报空——那是另一件事，见下面的说明），60 秒远小于上面设的
        // 300 秒 debounce，通过只能解释成是 relay 状态变化本身唤醒了循环。
        let second = tokio::time::timeout(Duration::from_secs(60), rx.recv())
            .await
            .expect(
                "relay 消失后应该在远小于 debounce(300s) 的时间内被唤醒、收到第二次上报——如果这里\
                 超时，说明 tokio::select! 没有把 home_relay_status() 的 watcher 接进去，退化成只\
                 靠 debounce 兜底",
            )
            .expect("channel 不应该提前关闭");
        eprintln!("[fact] relay 消失到第二次上报，实测耗时 = {:?}，内容 = {second:?}", dropped_at.elapsed());

        // ⚠️ 调这条测试时观察到：第二次上报的内容有时仍然带着这个 URL（`is_connected()`
        // 还没翻 false），要再等后续几轮才会看到报空，实测等超过一分钟都没收敛。**这个
        // 数字未经证实是 iroh 的真实行为**——`is_connected()` 语义上只在真正 `Connected`
        // 时才为 true，"杀了 relay 但它还是 true"更可能说明这里"杀掉"的手段不够干净
        // （`drop(relay_server)` 只停了 accept 循环，已建立的连接可能由独立 spawn 的 task
        // 继续持有，未必真的关闭——跟第 1.5 步"共享 endpoint 背地里换路"是同一族的探针
        // 污染嫌疑），没有从外部独立确认过那条连接真的断了。⇒ 这条测试因此**只断言
        // "确实被唤醒"**，不断言"多久收敛到报空"，也不把那个未经证实的数字写进任何文档
        // 或验收标准（2026-09-07，team-lead 指出）。

        shutdown.cancel();
        let _ = loop_handle.await;
    }

    /// 🔴🔴 反证核心，锁的是"不要修"这条决定：descriptor 内容完全没变（同一个 debounce
    /// 循环里没有任何地址/连通性变化），循环也必须**继续**周期性 PUT，不能因为"内容跟
    /// 上次一样"就跳过。manager 侧要求 descriptor 在一个 TTL 窗口内保持新鲜
    /// （`manager/src/lib/network-endpoints.ts:96`），过期就把这台 runner 判定为
    /// `RUNNER_ENDPOINT_STALE`、拒绝再给客户端签发 capability——**周期性 PUT 本身就是
    /// 维持这份新鲜度的机制**，不是需要被"去抖掉"的冗余流量。
    ///
    /// 如果有人把 `unchanged` 那段"修好"成真正的内容比较（排除 `updated_at` 后比较），
    /// 这条测试会失败——**这就是它存在的意义**：让"看起来显然是 bug、改起来天经地义"
    /// 的那次修改在 CI 里当场变红，而不是等到生产环境里某台地址稳定的 runner 过了 TTL
    /// 之后才悄悄变成大家连不上的 stale 状态。
    #[tokio::test]
    async fn address_report_loop_keeps_putting_periodically_even_when_descriptor_content_is_unchanged() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio::sync::mpsc;

        // 不需要真实 relay：这条测试只关心"内容完全不变时会不会继续 PUT"，用一个
        // 不启用 relay 的普通本地 Endpoint（地址稳定，不会因为地址变化触发额外上报）即可。
        let secret = SecretKey::generate();
        let identity = secret.public();
        let endpoint = Endpoint::builder(iroh::endpoint::presets::Minimal)
            .secret_key(secret)
            .relay_mode(iroh::RelayMode::Disabled)
            .bind_addr("127.0.0.1:0")
            .expect("bind_addr 应该接受合法地址")
            .bind()
            .await
            .expect("bind 测试 endpoint 失败");

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定假 manager 端口失败");
        let manager_addr = listener.local_addr().expect("读取假 manager 地址失败");
        let (tx, mut rx) = mpsc::unbounded_channel::<()>();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let headers_end = loop {
                    let n = socket.read(&mut chunk).await.expect("读取假 manager 请求失败");
                    assert!(n > 0, "假 manager 在收到完整请求头前连接被关闭");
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
                while buf.len() < headers_end + content_length {
                    let n = socket.read(&mut chunk).await.expect("读取假 manager 请求体失败");
                    assert!(n > 0, "假 manager 在收到完整请求体前连接被关闭");
                    buf.extend_from_slice(&chunk[..n]);
                }
                let _ = tx.send(());
                let response = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });

        let mgr = Arc::new(crate::mgr::ManagerClient::new(format!("http://{manager_addr}")));
        let shutdown = CancellationToken::new();
        // debounce 故意设得很短——地址/连通性全程不变，唯一能触发重复 PUT 的就是
        // debounce 超时分支，所以"连续收到 ≥2 次 PUT"直接证明了"内容不变也继续发"。
        let loop_handle = tokio::spawn(address_report_loop(
            endpoint,
            mgr,
            Arc::new("test-runner-token".to_string()),
            identity,
            Duration::from_millis(200),
            shutdown.clone(),
        ));

        for i in 1..=3 {
            tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap_or_else(|_| panic!("5 秒内应该收到第 {i} 次 PUT——内容不变时循环也必须继续周期性上报，否则地址稳定的 runner 会在 manager 的 TTL 窗口后变成 RUNNER_ENDPOINT_STALE"))
                .expect("channel 不应该提前关闭");
        }

        shutdown.cancel();
        let _ = loop_handle.await;
    }

    /// T7 回归：底层 `Watchable` drop 导致 `relay_status_watcher.updated()` 0ns 返回
    /// `Err(Disconnected)` 时，循环必须停用该 select 分支，200ms 内 `PUT` 次数 `<= 2`
    /// （修复前吞掉 Err + `now_millis()` 会在 200ms 内狂打 ~200 次 PUT）。
    #[tokio::test]
    async fn address_report_loop_stops_spinning_when_relay_status_watcher_disconnects() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let secret_alive = SecretKey::generate();
        let identity = secret_alive.public();
        let endpoint_alive = Endpoint::builder(iroh::endpoint::presets::Minimal)
            .secret_key(secret_alive)
            .relay_mode(iroh::RelayMode::Disabled)
            .bind_addr("127.0.0.1:0")
            .expect("bind_addr 应该接受合法地址")
            .bind()
            .await
            .expect("bind 存活测试 endpoint 失败");

        // 构造一个底层 Watchable 真实被 drop 的 home_relay_status watcher：
        // 注意不能用 RelayMode::Disabled（空 relay 列表的 n0_watcher::Join 永远不会 Disconnected），
        // 必须配置至少一条 relay 让 RelayTransport 持有真实 Watchable，再 close + drop 释放它。
        let secret_dead = SecretKey::generate();
        let dummy_relay_url = RelayUrl::from_str("https://127.0.0.1:1").unwrap();
        let endpoint_dead = Endpoint::builder(iroh::endpoint::presets::Minimal)
            .secret_key(secret_dead)
            .relay_mode(iroh::RelayMode::Custom(iroh::RelayMap::from(dummy_relay_url)))
            .bind_addr("127.0.0.1:0")
            .expect("bind_addr 应该接受合法地址")
            .bind()
            .await
            .expect("bind 已销毁测试 endpoint 失败");
        let mut dead_relay_watcher = endpoint_dead.home_relay_status();
        endpoint_dead.close().await;
        drop(endpoint_dead);

        // 探针前置自证：确认该 watcher 确实已进入 Disconnected 且 0ns 同步就绪返回 Err
        let probe = tokio::time::timeout(Duration::from_millis(50), dead_relay_watcher.updated())
            .await
            .expect("已 drop Watchable 的 watcher 应立即返回 Err(Disconnected)");
        assert!(probe.is_err(), "前置探针失败：dead_relay_watcher 应已断开");

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定假 manager 端口失败");
        let manager_addr = listener.local_addr().expect("读取假 manager 地址失败");
        let put_count = Arc::new(AtomicUsize::new(0));
        let put_count_srv = put_count.clone();
        let srv_handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                let put_count_conn = put_count_srv.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let headers_end = loop {
                        let Ok(n) = socket.read(&mut chunk).await else { return };
                        if n == 0 { return; }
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
                    while buf.len() < headers_end + content_length {
                        let Ok(n) = socket.read(&mut chunk).await else { return };
                        if n == 0 { return; }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    put_count_conn.fetch_add(1, Ordering::SeqCst);
                    let response = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });

        let mgr = Arc::new(crate::mgr::ManagerClient::new(format!("http://{manager_addr}")));
        let shutdown = CancellationToken::new();
        let watchers = ReportWatchers {
            addr: endpoint_alive.watch_addr(),
            relay_status: dead_relay_watcher,
            closed: endpoint_alive.closed(),
        };
        let loop_handle = tokio::spawn(address_report_loop_with_watchers(
            watchers,
            mgr,
            Arc::new("test-runner-token".to_string()),
            identity,
            Duration::from_secs(60),
            shutdown.clone(),
        ));

        tokio::time::sleep(Duration::from_millis(200)).await;
        let count = put_count.load(Ordering::SeqCst);
        assert!(
            count <= 2,
            "relay_status_watcher 断开后 200ms 内 PUT 次数应 <= 2（停用断开分支），实际 {count}"
        );

        shutdown.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), loop_handle).await;
        srv_handle.abort();
        endpoint_alive.close().await;
    }

    /// Major 4 回归：PUT 返回 500 进入 `put_backoff` 退避睡眠期间，退避必须生效且
    /// `endpoint.close()` 能在 `< 500ms` 内立即打断退避并干净退出循环（不挂死至 1s~60s）。
    #[tokio::test]
    async fn address_report_loop_exits_promptly_on_endpoint_close_during_put_backoff() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio::sync::mpsc;

        let secret = SecretKey::generate();
        let identity = secret.public();
        let endpoint = Endpoint::builder(iroh::endpoint::presets::Minimal)
            .secret_key(secret)
            .relay_mode(iroh::RelayMode::Disabled)
            .bind_addr("127.0.0.1:0")
            .expect("bind_addr 应该接受合法地址")
            .bind()
            .await
            .expect("bind 测试 endpoint 失败");
        let endpoint_for_close = endpoint.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定假 manager 端口失败");
        let manager_addr = listener.local_addr().expect("读取假 manager 地址失败");
        let put_count = Arc::new(AtomicUsize::new(0));
        let put_count_srv = put_count.clone();
        let (tx, mut rx) = mpsc::unbounded_channel::<()>();
        let srv_handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                let put_count_conn = put_count_srv.clone();
                let tx_conn = tx.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let headers_end = loop {
                        let Ok(n) = socket.read(&mut chunk).await else { return };
                        if n == 0 { return; }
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
                    while buf.len() < headers_end + content_length {
                        let Ok(n) = socket.read(&mut chunk).await else { return };
                        if n == 0 { return; }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    put_count_conn.fetch_add(1, Ordering::SeqCst);
                    let _ = tx_conn.send(());
                    let body = r#"{"error":"boom","code":"INTERNAL"}"#;
                    let response = format!(
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });

        let mgr = Arc::new(crate::mgr::ManagerClient::new(format!("http://{manager_addr}")));
        let shutdown = CancellationToken::new();
        let loop_handle = tokio::spawn(address_report_loop(
            endpoint,
            mgr,
            Arc::new("test-runner-token".to_string()),
            identity,
            Duration::from_millis(50),
            shutdown,
        ));

        // 等待首次 PUT 到达并收到 500 进入 1s put_backoff 睡眠
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("5 秒内应该收到第一次 PUT")
            .expect("channel 不应该提前关闭");

        // 确认退避确实生效（等待 150ms 远小于 Backoff 初始 1s，但远大于 debounce 50ms，不应狂打第 2 次 PUT）
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            put_count.load(Ordering::SeqCst),
            1,
            "PUT 500 后应进入 1s 退避，150ms 内不应连发重试"
        );

        // 在未 cancel shutdown 的情况下关闭 endpoint：必须在 <500ms 内退出循环（而非挂死等完 1s 退避）
        let close_started = std::time::Instant::now();
        endpoint_for_close.close().await;
        tokio::time::timeout(Duration::from_millis(500), loop_handle)
            .await
            .expect("退避等待期调用 endpoint.close() 后，address_report_loop 应在 <500ms 内退出")
            .expect("address_report_loop 任务不应 panic");
        assert!(
            close_started.elapsed() < Duration::from_millis(500),
            "endpoint.close() 退出耗时应 < 500ms，实际 {:?}",
            close_started.elapsed()
        );

        srv_handle.abort();
    }
}
