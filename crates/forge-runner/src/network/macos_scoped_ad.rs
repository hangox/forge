//! macOS `scoped` 非默认路由物理网卡与虚拟网桥（`bridge*`）直连候选过滤。
//!
//! 背景（2026-12-15）：在同时连接有线网卡（主默认路由 `en0`）与 Wi-Fi（scoped 非默认路由
//! `en1`，`netstat -rn` 带 `I` 与 `G` flag）的 macOS 构建机上，客户端同时向多个
//! `directAddresses` 发起 QUIC 探测。由于 `noq-udp` 1.1.1 在 macOS 下默认使用
//! `IP_RECVDSTADDR` 而非 `IP_PKTINFO`，XNU 内核忽略发送端指定的源 IP 并固定从主网卡
//! `en0` 发出回包，从而触发“期望源 IP（`en1`）与实际到达包源 IP（`en0`）不一致”的
//! QUIC 握手死锁；同时 `bridge100..103` 等虚拟机/容器共享网桥也带有 `UCSIg` 标记但对跨机
//! 客户端不可达。
//!
//! 约束：
//! - 仅在 macOS 运行探测（非 macOS 平台为透传，单元测试可通过测试注入覆盖全链路）；
//! - `inet` 与 `inet6` 默认路由按 IP 地址族严格隔离，避免某接口仅在单个协议族带 `I` 时
//!   影响另一协议族的主路由或直连可达性；
//! - 绝不剔除主默认路由网卡（无 `I` 标记）；
//! - 绝不误伤 overlay / VPN 隧道接口（例如 Tailscale `utun4` 在 `inet` 带 `UCSIg`、在
//!   `inet6` 带 `default fd7a:115c:a1e0:: UGcIg utun4`，以及无 `default` 路由的 ZeroTier
//!   `feth*`）；
//! - 仅影响 `directAddresses` 上报（不改动 socket 绑定与 relay URL）；
//! - 系统命令或网卡枚举失败一律 fail-open 保留原列表。

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};

/// 识别隧道 / overlay / 虚拟点对点接口前缀，避免将其当作 scoped 物理默认网关误过滤。
fn is_tunnel_or_overlay_iface(netif: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "utun",
        "ipsec",
        "feth",
        "tun",
        "tap",
        "wg",
        "ppp",
        "zt",
        "tailscale",
    ];
    PREFIXES.iter().any(|prefix| netif.starts_with(prefix))
}

/// 从单协议族（`inet` 或 `inet6`）的 macOS `netstat -rn` 输出提取的默认路由接口分类汇总。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MacOsRouteSummary {
    /// 主默认路由接口（`Destination == "default"` 且 `Flags` 不含 `I`），受无条件保护。
    pub primary_default_ifaces: HashSet<String>,
    /// Scoped 非隧道默认网关接口（`Destination == "default"`、`Flags` 同时含 `I` 与 `G`，且非隧道接口）。
    pub scoped_gateway_ifaces: HashSet<String>,
    /// Scoped 虚拟网桥接口（`Destination == "default"`、`Flags` 含 `I` 不含 `G`，且网卡名以 `bridge` 开头）。
    pub scoped_bridge_ifaces: HashSet<String>,
}

impl MacOsRouteSummary {
    /// 判断接口在当前协议族中是否属于应过滤的候选接口。
    fn is_drop_candidate_iface(&self, iface: &str) -> bool {
        if self.primary_default_ifaces.contains(iface) {
            return false;
        }
        self.scoped_gateway_ifaces.contains(iface) || self.scoped_bridge_ifaces.contains(iface)
    }

    fn has_any_drop_candidate(&self) -> bool {
        !self.scoped_gateway_ifaces.is_empty() || !self.scoped_bridge_ifaces.is_empty()
    }
}

/// 按 IPv4 / IPv6 地址族隔离存放的 macOS 默认路由汇总，防止两张表混并相互污染。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MacOsRoutesByFamily {
    pub v4: MacOsRouteSummary,
    pub v6: MacOsRouteSummary,
}

impl MacOsRoutesByFamily {
    fn summary_for(&self, ip: IpAddr) -> &MacOsRouteSummary {
        match ip {
            IpAddr::V4(_) => &self.v4,
            IpAddr::V6(_) => &self.v6,
        }
    }

    fn has_any_drop_candidate(&self) -> bool {
        self.v4.has_any_drop_candidate() || self.v6.has_any_drop_candidate()
    }
}

/// 解析 macOS `netstat -rn -f inet` 或 `netstat -rn -f inet6` 输出中的 `default` 路由行。
///
/// 示例输入行：
/// - `default            10.211.219.254     UGScg                 en0` → 主默认路由
/// - `default            10.212.0.1         UGScIg                en1` → scoped 物理网卡（含 `I` + `G`）
/// - `default            link#29            UCSIg           bridge100` → scoped 虚拟网桥（含 `I`，非 `G`，`bridge*`）
/// - `default            link#30            UCSIg               utun4` → overlay 隧道（`utun*`，不剔除）
/// - `default            fd7a:115c:a1e0::   UGcIg               utun4` → IPv6 overlay 隧道（`utun*`，不剔除）
pub fn parse_netstat_default_routes(stdout: &str) -> MacOsRouteSummary {
    let mut summary = MacOsRouteSummary::default();
    for line in stdout.lines() {
        let mut cols = line.split_whitespace();
        let (Some(dest), Some(_gateway), Some(flags), Some(netif)) =
            (cols.next(), cols.next(), cols.next(), cols.next())
        else {
            continue;
        };
        if dest != "default" {
            continue;
        }

        let is_scoped = flags.contains('I');
        let has_gateway = flags.contains('G');

        if !is_scoped {
            summary.primary_default_ifaces.insert(netif.to_string());
        } else if has_gateway {
            if !is_tunnel_or_overlay_iface(netif) {
                summary.scoped_gateway_ifaces.insert(netif.to_string());
            }
        } else if netif.starts_with("bridge") {
            summary.scoped_bridge_ifaces.insert(netif.to_string());
        }
    }
    summary
}

/// 判断单个 IP 是否应当从 `directAddresses` 上报列表中剔除。
///
/// 按 `ip` 所属地址族（IPv4 查 `routes.v4`、IPv6 查 `routes.v6`）判定：
/// 仅当宿主机接口表中至少存在一个网卡持有该 IP，且**所有**持有该 IP 的网卡均在对应
/// 协议族属于 `is_drop_candidate_iface` 时才剔除；只要任意持有者是主网卡或受保护接口
/// （例如 `utun*`、`feth*` 或未命中规则的接口），一律保留。
pub fn should_drop_advertised_ip(
    ip: IpAddr,
    ifaces: &HashMap<String, HashSet<IpAddr>>,
    routes: &MacOsRoutesByFamily,
) -> bool {
    let summary = routes.summary_for(ip);
    let mut matched_any_holder = false;
    for (iface_name, ips) in ifaces {
        if !ips.contains(&ip) {
            continue;
        }
        matched_any_holder = true;
        if !summary.is_drop_candidate_iface(iface_name) {
            return false;
        }
    }
    matched_any_holder
}

/// 根据按地址族隔离的路由汇总与本机网卡映射过滤 `direct_addresses`（`"<ip>:<port>"`）。
///
/// 无法解析为 `SocketAddr` 的条目原样保留，保证向后兼容与 fail-open 安全性。
pub fn filter_advertised_direct_addresses_with(
    addrs: Vec<String>,
    ifaces: &HashMap<String, HashSet<IpAddr>>,
    routes: &MacOsRoutesByFamily,
) -> Vec<String> {
    if !routes.has_any_drop_candidate() {
        return addrs;
    }

    let mut kept = Vec::with_capacity(addrs.len());
    let mut dropped = Vec::new();

    for entry in addrs {
        let Ok(sock) = entry.parse::<SocketAddr>() else {
            kept.push(entry);
            continue;
        };
        if should_drop_advertised_ip(sock.ip(), ifaces, routes) {
            dropped.push(entry);
        } else {
            kept.push(entry);
        }
    }

    if !dropped.is_empty() {
        tracing::debug!(
            dropped_count = dropped.len(),
            dropped = ?dropped,
            v4_scoped_gateway_ifaces = ?routes.v4.scoped_gateway_ifaces,
            v4_scoped_bridge_ifaces = ?routes.v4.scoped_bridge_ifaces,
            v6_scoped_gateway_ifaces = ?routes.v6.scoped_gateway_ifaces,
            "已过滤 macOS scoped 非默认路由网卡与虚拟网桥的直连候选地址"
        );
    }

    kept
}

#[cfg(target_os = "macos")]
fn run_netstat_routes(family: &str) -> Option<MacOsRouteSummary> {
    let output = std::process::Command::new("netstat")
        .args(["-rn", "-f", family])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Some(parse_netstat_default_routes(&stdout))
}

#[cfg(target_os = "macos")]
fn collect_ifaces_map() -> Option<HashMap<String, HashSet<IpAddr>>> {
    let list = if_addrs::get_if_addrs().ok()?;
    let mut map: HashMap<String, HashSet<IpAddr>> = HashMap::new();
    for iface in list {
        map.entry(iface.name).or_default().insert(iface.addr.ip());
    }
    Some(map)
}

#[cfg(target_os = "macos")]
fn probe_macos_ifaces_and_routes() -> Option<(HashMap<String, HashSet<IpAddr>>, MacOsRoutesByFamily)>
{
    let v4 = run_netstat_routes("inet")?;
    // inet6 探测采用 best-effort：失败或无 IPv6 默认路由时只将 v6 置空，不阻断 inet 过滤。
    let v6 = run_netstat_routes("inet6").unwrap_or_default();
    let ifaces = collect_ifaces_map()?;
    Some((ifaces, MacOsRoutesByFamily { v4, v6 }))
}

#[cfg(test)]
#[derive(Clone)]
struct TestProbeSnapshot {
    ifaces: HashMap<String, HashSet<IpAddr>>,
    routes: MacOsRoutesByFamily,
}

#[cfg(test)]
#[derive(Clone)]
enum TestProbeOverride {
    Unset,
    ProbeFailed,
    Snapshot(Box<TestProbeSnapshot>),
}

#[cfg(test)]
thread_local! {
    static TEST_PROBE_OVERRIDE: std::cell::RefCell<TestProbeOverride> =
        const { std::cell::RefCell::new(TestProbeOverride::Unset) };
}

/// 测试辅助：在当前线程作用域内注入伪造的网卡列表与按地址族隔离的路由汇总，用于端到端验证
/// `address_report::descriptor_from_addr` 对本模块的调用接线，不依赖宿主机真实网卡。
#[cfg(test)]
pub(crate) fn with_test_probe_override<R>(
    override_value: Option<(HashMap<String, HashSet<IpAddr>>, MacOsRoutesByFamily)>,
    f: impl FnOnce() -> R,
) -> R {
    struct ResetGuard;
    impl Drop for ResetGuard {
        fn drop(&mut self) {
            TEST_PROBE_OVERRIDE.with(|cell| {
                *cell.borrow_mut() = TestProbeOverride::Unset;
            });
        }
    }

    let next_state = match override_value {
        Some((ifaces, routes)) => {
            TestProbeOverride::Snapshot(Box::new(TestProbeSnapshot { ifaces, routes }))
        }
        None => TestProbeOverride::ProbeFailed,
    };
    TEST_PROBE_OVERRIDE.with(|cell| {
        *cell.borrow_mut() = next_state;
    });
    let _guard = ResetGuard;
    f()
}

/// 过滤通过 manager 上报的 `directAddresses` 中 macOS scoped 网卡与 `bridge*` 虚拟网桥地址。
///
/// 探测失败时一律 fail-open 原样返回 `addrs`。
pub fn filter_advertised_direct_addresses(addrs: Vec<String>) -> Vec<String> {
    if addrs.is_empty() {
        return addrs;
    }

    #[cfg(test)]
    {
        match TEST_PROBE_OVERRIDE.with(|cell| cell.borrow().clone()) {
            TestProbeOverride::Unset => {}
            TestProbeOverride::ProbeFailed => return addrs,
            TestProbeOverride::Snapshot(snapshot) => {
                return filter_advertised_direct_addresses_with(
                    addrs,
                    &snapshot.ifaces,
                    &snapshot.routes,
                );
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        let Some((ifaces, routes)) = probe_macos_ifaces_and_routes() else {
            return addrs;
        };
        filter_advertised_direct_addresses_with(addrs, &ifaces, &routes)
    }

    #[cfg(not(target_os = "macos"))]
    {
        addrs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_ifaces(entries: &[(&str, &[&str])]) -> HashMap<String, HashSet<IpAddr>> {
        let mut map = HashMap::new();
        for (name, ips) in entries {
            let set = ips
                .iter()
                .map(|ip| ip.parse::<IpAddr>().expect("测试 IP 格式必须合法"))
                .collect();
            map.insert((*name).to_string(), set);
        }
        map
    }

    const SAMPLE_NETSTAT_INET: &str = "\
Routing tables

Internet:
Destination        Gateway            Flags               Netif Expire
default            10.211.219.254     UGScg                 en0
default            10.212.0.1         UGScIg                en1
default            link#29            UCSIg           bridge100
default            link#31            UCSIg           bridge101
default            link#30            UCSIg               utun4
10.211.208/20      link#16            UCS                   en0
127                127.0.0.1          UCS                   lo0
198.51.100/24      link#40            UCS              feth1234
";

    const SAMPLE_NETSTAT_INET6: &str = "\
Routing tables

Internet6:
Destination                             Gateway                                 Flags               Netif Expire
default                                 fe80::7%en1                             UGcIg                 en1
default                                 fe80::%utun0                            UGcIg               utun0
default                                 fd7a:115c:a1e0::                        UGcIg               utun4
";

    #[test]
    fn parse_netstat_default_routes_distinguishes_primary_scoped_gateway_and_bridge() {
        let v4 = parse_netstat_default_routes(SAMPLE_NETSTAT_INET);
        let v6 = parse_netstat_default_routes(SAMPLE_NETSTAT_INET6);

        assert!(v4.primary_default_ifaces.contains("en0"));
        assert_eq!(v4.primary_default_ifaces.len(), 1);

        assert!(v4.scoped_gateway_ifaces.contains("en1"));
        assert_eq!(v4.scoped_gateway_ifaces.len(), 1);

        assert!(v4.scoped_bridge_ifaces.contains("bridge100"));
        assert!(v4.scoped_bridge_ifaces.contains("bridge101"));
        assert_eq!(v4.scoped_bridge_ifaces.len(), 2);

        // overlay utun* 即使在 inet6 带 UGcIg（I + G）也不得误入 scoped_gateway_ifaces
        assert!(!v4.is_drop_candidate_iface("en0"));
        assert!(!v4.is_drop_candidate_iface("utun4"));
        assert!(!v4.is_drop_candidate_iface("feth1234"));
        assert!(v6.scoped_gateway_ifaces.contains("en1"));
        assert!(!v6.is_drop_candidate_iface("utun0"));
        assert!(!v6.is_drop_candidate_iface("utun4"));
    }

    #[test]
    fn filter_drops_scoped_wifi_and_bridge_while_preserving_primary_and_overlays() {
        let routes = MacOsRoutesByFamily {
            v4: parse_netstat_default_routes(SAMPLE_NETSTAT_INET),
            v6: parse_netstat_default_routes(SAMPLE_NETSTAT_INET6),
        };
        let ifaces = mk_ifaces(&[
            ("en0", &["10.211.219.172"]),
            ("en1", &["10.212.44.137", "2001:db8::2"]),
            ("bridge100", &["192.0.2.10"]),
            ("bridge101", &["192.0.2.20"]),
            ("utun4", &["100.64.250.1", "fd7a:115c:a1e0::1"]),
            ("feth1234", &["198.51.100.253"]),
        ]);

        let raw = vec![
            "10.212.44.137:58824".to_string(),
            "[2001:db8::2]:58824".to_string(),
            "10.211.219.172:58824".to_string(),
            "192.0.2.10:58824".to_string(),
            "192.0.2.20:58824".to_string(),
            "100.64.250.1:58824".to_string(),
            "[fd7a:115c:a1e0::1]:58824".to_string(),
            "198.51.100.253:58824".to_string(),
        ];

        let filtered = filter_advertised_direct_addresses_with(raw, &ifaces, &routes);

        assert_eq!(
            filtered,
            vec![
                "10.211.219.172:58824".to_string(),
                "100.64.250.1:58824".to_string(),
                "[fd7a:115c:a1e0::1]:58824".to_string(),
                "198.51.100.253:58824".to_string(),
            ]
        );
    }

    #[test]
    fn preserves_utun_even_with_scoped_interface_and_ipv6_gateway_flags() {
        // 复现真机 Tailscale 形态：inet 为 UCSIg、inet6 为 UGcIg（同时带 I 和 G）
        let v4 = parse_netstat_default_routes(
            "\
Destination        Gateway            Flags               Netif Expire
default            10.211.219.254     UGScg                 en0
default            link#30            UCSIg               utun4
default            link#35            UCSIg               ipsec0
",
        );
        let v6 = parse_netstat_default_routes(
            "\
Destination                             Gateway                                 Flags               Netif Expire
default                                 fd7a:115c:a1e0::                        UGcIg               utun4
default                                 fe80::%ipsec0                           UGcIg              ipsec0
",
        );
        let routes = MacOsRoutesByFamily { v4, v6 };
        let ifaces = mk_ifaces(&[
            ("en0", &["10.211.219.171"]),
            ("utun4", &["100.64.250.2", "fd7a:115c:a1e0::2"]),
            ("ipsec0", &["198.51.100.7"]),
        ]);

        let raw = vec![
            "10.211.219.171:61743".to_string(),
            "100.64.250.2:61743".to_string(),
            "[fd7a:115c:a1e0::2]:61743".to_string(),
            "198.51.100.7:61743".to_string(),
        ];
        let filtered = filter_advertised_direct_addresses_with(raw.clone(), &ifaces, &routes);
        assert_eq!(filtered, raw);
    }

    #[test]
    fn isolates_ipv4_and_ipv6_route_families_independently() {
        // en0 在 IPv4 是主默认路由 (UGScg)，仅在 IPv6 是 scoped (UGcIg)：
        // en0 的 IPv4 必须保留；en2 仅在 IPv6 有 scoped 默认网关，en2 的 IPv6 应剔除。
        let routes = MacOsRoutesByFamily {
            v4: parse_netstat_default_routes(
                "default 10.211.219.254 UGScg en0\ndefault 10.212.0.1 UGScIg en1\n",
            ),
            v6: parse_netstat_default_routes(
                "default fe80::1%en0 UGcIg en0\ndefault fe80::7%en2 UGcIg en2\n",
            ),
        };

        let ifaces = mk_ifaces(&[
            ("en0", &["10.211.219.172"]),
            ("en1", &["10.212.44.137"]),
            ("en2", &["2001:db8::9"]),
        ]);
        let raw = vec![
            "10.211.219.172:58824".to_string(),
            "10.212.44.137:58824".to_string(),
            "[2001:db8::9]:58824".to_string(),
        ];
        let filtered = filter_advertised_direct_addresses_with(raw, &ifaces, &routes);
        assert_eq!(filtered, vec!["10.211.219.172:58824".to_string()]);
    }

    #[test]
    fn ipv6_probe_failure_degrades_only_v6_without_blocking_ipv4_filtering() {
        let routes = MacOsRoutesByFamily {
            v4: parse_netstat_default_routes(
                "default 10.211.219.254 UGScg en0\ndefault 10.212.0.1 UGScIg en1\n",
            ),
            v6: MacOsRouteSummary::default(),
        };
        let ifaces = mk_ifaces(&[
            ("en0", &["10.211.219.172"]),
            ("en1", &["10.212.44.137", "2001:db8::2"]),
        ]);
        let raw = vec![
            "10.211.219.172:58824".to_string(),
            "10.212.44.137:58824".to_string(),
            "[2001:db8::2]:58824".to_string(),
        ];
        let filtered = filter_advertised_direct_addresses_with(raw, &ifaces, &routes);
        assert_eq!(
            filtered,
            vec![
                "10.211.219.172:58824".to_string(),
                "[2001:db8::2]:58824".to_string(),
            ]
        );
    }

    #[test]
    fn preserves_ip_shared_with_non_scoped_interface() {
        let routes = MacOsRoutesByFamily {
            v4: parse_netstat_default_routes(SAMPLE_NETSTAT_INET),
            v6: MacOsRouteSummary::default(),
        };
        let shared_ip = "198.51.100.99";
        let ifaces = mk_ifaces(&[
            ("en0", &[shared_ip]),
            ("en1", &[shared_ip, "10.212.44.137"]),
        ]);
        let raw = vec![
            format!("{shared_ip}:58824"),
            "10.212.44.137:58824".to_string(),
        ];
        let filtered = filter_advertised_direct_addresses_with(raw, &ifaces, &routes);
        assert_eq!(filtered, vec![format!("{shared_ip}:58824")]);
    }

    #[test]
    fn netstat_failure_or_empty_routes_fails_open_without_dropping() {
        let raw = vec![
            "10.212.44.137:58824".to_string(),
            "10.211.219.172:58824".to_string(),
        ];
        // 测试 override 模拟探测失败（None）
        let from_failure = with_test_probe_override(None, || {
            filter_advertised_direct_addresses(raw.clone())
        });
        assert_eq!(from_failure, raw);

        // 空默认路由表同样保留全部地址
        let routes = MacOsRoutesByFamily {
            v4: parse_netstat_default_routes("10.211/16 link#1 UCS en0\n"),
            v6: MacOsRouteSummary::default(),
        };
        let ifaces = mk_ifaces(&[("en1", &["10.212.44.137"])]);
        let from_empty = filter_advertised_direct_addresses_with(raw.clone(), &ifaces, &routes);
        assert_eq!(from_empty, raw);
    }

    #[test]
    fn preserves_unparseable_address_entries_and_formats_ipv6_brackets() {
        let routes = MacOsRoutesByFamily {
            v4: parse_netstat_default_routes("default 10.211.219.254 UGScg en0\n"),
            v6: parse_netstat_default_routes("default fe80::7%en1 UGcIg en1\n"),
        };
        let ifaces = mk_ifaces(&[
            ("en0", &["2001:db8::1"]),
            ("en1", &["2001:db8::2"]),
        ]);
        let raw = vec![
            "not-a-socket-addr".to_string(),
            "[2001:db8::2]:58824".to_string(),
            "[2001:db8::1]:58824".to_string(),
        ];
        let filtered = filter_advertised_direct_addresses_with(raw, &ifaces, &routes);
        assert_eq!(
            filtered,
            vec![
                "not-a-socket-addr".to_string(),
                "[2001:db8::1]:58824".to_string(),
            ]
        );
    }
}
