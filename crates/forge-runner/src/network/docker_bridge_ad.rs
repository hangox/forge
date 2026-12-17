//! Docker **默认命名** bridge 网关广告过滤——跨宿主 Iroh 候选卫生（2026-10-24 UnknownIssuer）。
//!
//! 【问题】runner 把 iroh `ip_addrs()` 全量报成 `directAddresses` 时会带上 docker0 这类
//! 网关（`172.17.0.1`）。跨宿主 client 拿它当候选去拨，包走**本机** docker0，打到本机另一
//! endpoint，TLS SPKI 不符 → UnknownIssuer；本地 RTT 最低抢答，整个 `connect()` 失败。
//!
//! 【诚实边界】这是 **Docker 默认命名的受限启发式**，不是通用 host-local/NAT 证明：
//! - 只认名称恰好 `docker0` 或 `br-` + **恰好 12 位 ASCII hex**（用户自定义网络默认桥名），
//!   且 `/sys/class/net/<name>/bridge/` 真实存在；
//! - **不**按网段过滤、不碰 `br0`/`br-lan`/`eth0`/容器 eth0/`tailscale0`/`zt*`/VPN/`virbr*`；
//! - 自定义命名的 Docker 桥、libvirt 桥**未解决**；把 LAN 桥手动改名成 Docker 保留名仍可能误判。
//!
//! 【失败语义】任何读取失败 / 归属不确定 / 同 IP 也出现在保留接口上 → **保留该地址**。
//! 保护：默认路由接口（IPv4/IPv6 任一）、`brif` 成员含物理网卡（`device`）的桥。
//!
//! 只影响 **advertise**（`address_report`），不改 bind/relay/client/vendor/TLS。

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::Path;

/// 接口名是否是 Docker 默认命名 bridge（名称条件，不含 sysfs 存在性）。
pub fn is_docker_default_bridge_name(name: &str) -> bool {
    if name == "docker0" {
        return true;
    }
    match name.strip_prefix("br-") {
        Some(rest) => rest.len() == 12 && rest.chars().all(|c| c.is_ascii_hexdigit()),
        None => false,
    }
}

/// sysfs 确认是 bridge：`/sys/class/net/<name>/bridge/` 目录存在。
#[cfg(unix)]
fn sysfs_is_bridge(name: &str) -> bool {
    Path::new("/sys/class/net").join(name).join("bridge").is_dir()
}

#[cfg(not(unix))]
fn sysfs_is_bridge(_name: &str) -> bool {
    false
}

/// 该桥是否含物理端口。`None` = 读取失败/不确定（调用方必须保留）。
///
/// `brif/<member>` 是 brport kobject symlink；物理口看成员网卡的
/// `/sys/class/net/<member>/device`。`read_dir`/`symlink_metadata` 的任何 `Err`
/// （含 NotFound）一律 `None`，**不能**把「读不到」吞成「无物理口」。
/// 可注入 sysfs net 根（生产传 `/sys/class/net`，测试传临时布局）。
///
/// `brif/<member>` 是指向 brport kobject 的 symlink，**不是** netdev 目录（内核
/// br_sysfs_if.c: sysfs_create_link(br->ifobj, &p->kobj, p->dev->name)）。
/// 物理口判定要看成员网卡自己的 `<net_root>/<member>/device`。
/// 任何 read_dir/symlink_metadata 失败（含 NotFound）一律 None → 调用方保留，
/// 不把「读不到」吞成「无物理口」。
#[cfg(unix)]
fn brif_has_physical_port_at(net_root: &Path, name: &str) -> Option<bool> {
    let brif = net_root.join(name).join("brif");
    let rd = std::fs::read_dir(&brif).ok()?;
    let mut any = false;
    for ent in rd {
        let ent = ent.ok()?;
        let dev = net_root.join(ent.file_name()).join("device");
        match std::fs::symlink_metadata(&dev) {
            Ok(_) => any = true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    Some(any)
}

#[cfg(unix)]
fn brif_has_physical_port(name: &str) -> Option<bool> {
    brif_has_physical_port_at(Path::new("/sys/class/net"), name)
}

#[cfg(not(unix))]
fn brif_has_physical_port(_name: &str) -> Option<bool> {
    None
}

/// 默认路由接口集合。`None` = 任一路由表读取失败（调用方必须全部保留）。
///
/// IPv4：`/proc/net/route` 目的 `00000000`；IPv6：`/proc/net/ipv6_route` 目的全 0。
#[cfg(unix)]
fn default_route_ifaces() -> Option<HashSet<String>> {
    let mut out = HashSet::new();
    let mut saw_any = false;

    let v4 = match std::fs::read_to_string("/proc/net/route") {
        Ok(s) => s,
        Err(_) => return None,
    };
    for line in v4.lines().skip(1) {
        let mut f = line.split_whitespace();
        let (Some(iface), Some(dest)) = (f.next(), f.next()) else { continue };
        saw_any = true;
        if dest == "00000000" {
            out.insert(iface.to_string());
        }
    }

    let v6 = match std::fs::read_to_string("/proc/net/ipv6_route") {
        Ok(s) => s,
        Err(_) => return None,
    };
    for line in v6.lines() {
        let mut f = line.split_whitespace();
        let (Some(dest), Some(_plen)) = (f.next(), f.next()) else { continue };
        saw_any = true;
        if dest.chars().all(|c| c == '0') {
            // 下一字段是 src，再下是 gw，再下是 metric，再下是 refcnt，再下是 use，再下是 flags，最后是 iface
            let rest: Vec<&str> = f.collect();
            if let Some(&iface) = rest.last() {
                out.insert(iface.to_string());
            }
        }
    }

    if !saw_any {
        return None;
    }
    Some(out)
}

#[cfg(not(unix))]
fn default_route_ifaces() -> Option<HashSet<String>> {
    None
}

/// 接口名 → 其上的 IP。读取失败返回 `None`（调用方全部保留）。
#[cfg(unix)]
fn iface_ip_map() -> Option<HashMap<String, HashSet<IpAddr>>> {
    let list = if_addrs::get_if_addrs().ok()?;
    let mut m: HashMap<String, HashSet<IpAddr>> = HashMap::new();
    for i in list {
        m.entry(i.name).or_default().insert(i.addr.ip());
    }
    Some(m)
}

#[cfg(not(unix))]
fn iface_ip_map() -> Option<HashMap<String, HashSet<IpAddr>>> {
    None
}

/// 判定「该 IP 是否应从广告候选中剔除」。纯逻辑，便于单测注入。
///
/// - `iface_map`：接口名 → IP 集合
/// - `default_routes`：默认路由接口
/// - `sysfs_is_bridge` / `brif_has_physical_port`：sysfs 探测，失败语义见各函数
pub fn should_drop_advertised_ip(
    ip: IpAddr,
    iface_map: &HashMap<String, HashSet<IpAddr>>,
    default_routes: &HashSet<String>,
    sysfs_is_bridge: &dyn Fn(&str) -> bool,
    brif_has_physical_port: &dyn Fn(&str) -> Option<bool>,
) -> bool {
    let mut holders: Vec<&str> = Vec::new();
    for (name, ips) in iface_map {
        if ips.contains(&ip) {
            holders.push(name);
        }
    }
    // 不在任何已知接口上 / 归属不确定 → 保留
    if holders.is_empty() {
        return false;
    }
    let mut all_docker_default = true;
    for name in &holders {
        let name = *name;
        // 保护：默认路由接口
        if default_routes.contains(name) {
            return false;
        }
        // 不是 Docker 默认命名 → 该 holder 使整体保留
        if !is_docker_default_bridge_name(name) {
            all_docker_default = false;
            continue;
        }
        // 名称对还要 sysfs 确认 bridge
        if !sysfs_is_bridge(name) {
            all_docker_default = false;
            continue;
        }
        // 含物理口 → 保护
        match brif_has_physical_port(name) {
            Some(true) => return false,
            Some(false) => {}
            None => return false, // 读失败/不确定 → 保留
        }
    }
    all_docker_default
}

/// 生产入口：算出「应从 `directAddresses` 剔除的本机 IP」。任何 IO 不确定 ⇒ 空集。
pub fn advertised_ips_to_drop() -> HashSet<IpAddr> {
    let (Some(iface_map), Some(default_routes)) = (iface_ip_map(), default_route_ifaces()) else {
        return HashSet::new();
    };
    let mut drop = HashSet::new();
    for ips in iface_map.values() {
        for ip in ips {
            if should_drop_advertised_ip(*ip, &iface_map, &default_routes, &sysfs_is_bridge, &brif_has_physical_port) {
                drop.insert(*ip);
            }
        }
    }
    drop
}

/// 上报前过滤 `directAddresses` 字符串列表（`ip:port` / `[v6]:port`）。
pub fn filter_advertised_direct_addresses(addrs: Vec<String>) -> Vec<String> {
    let drop = advertised_ips_to_drop();
    if drop.is_empty() {
        return addrs;
    }
    addrs
        .into_iter()
        .filter(|s| {
            match s.parse::<std::net::SocketAddr>() {
                Ok(sa) => !drop.contains(&sa.ip()),
                Err(_) => true, // 解析不了就保留，不误删
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn ip4(a: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(172, 17, 0, a))
    }
    fn lan() -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(10, 255, 218, 56))
    }
    fn zt() -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(100, 64, 65, 1))
    }

    fn map(pairs: &[(&str, IpAddr)]) -> HashMap<String, HashSet<IpAddr>> {
        let mut m = HashMap::new();
        for (n, ip) in pairs {
            m.entry(n.to_string()).or_insert_with(HashSet::new).insert(*ip);
        }
        m
    }

    fn no_phys(_: &str) -> Option<bool> {
        Some(false)
    }
    fn is_br(name: &str) -> bool {
        name == "docker0" || (name.starts_with("br-") && name.len() == 15)
    }

    /// docker0 唯一持有 → 剔。
    #[test]
    fn drop_docker0_gateway() {
        let m = map(&[("docker0", ip4(1))]);
        let def = HashSet::new();
        assert!(should_drop_advertised_ip(ip4(1), &m, &def, &is_br, &no_phys));
    }

    /// br- + 12hex 唯一持有 → 剔。
    #[test]
    fn drop_br_12hex_gateway() {
        let name = "br-0123456789ab";
        assert!(is_docker_default_bridge_name(name));
        let m = map(&[(name, ip4(1))]);
        assert!(should_drop_advertised_ip(ip4(1), &m, &HashSet::new(), &is_br, &no_phys));
    }

    /// br0 / br-lan / eth0 / virbr0 / tailscale0 → 一律保留。
    #[test]
    fn keep_non_docker_names() {
        for name in ["br0", "br-lan", "eth0", "virbr0", "virbr1", "tailscale0", "zt7nnjodol", "br-0123456789a"] {
            assert!(!is_docker_default_bridge_name(name), "{name} 不该当 Docker 默认桥");
            let m = map(&[(name, ip4(1))]);
            assert!(!should_drop_advertised_ip(ip4(1), &m, &HashSet::new(), &is_br, &no_phys), "{name} 应保留");
        }
    }

    /// 同 IP 也出现在保留接口 → 保留。
    #[test]
    fn keep_if_also_on_keep_iface() {
        let m = map(&[("docker0", ip4(1)), ("eth0", ip4(1))]);
        assert!(!should_drop_advertised_ip(ip4(1), &m, &HashSet::new(), &is_br, &no_phys));
    }

    /// 默认路由接口保护。
    #[test]
    fn keep_default_route_iface() {
        let m = map(&[("docker0", ip4(1))]);
        let def: HashSet<String> = ["docker0".to_string()].into();
        assert!(!should_drop_advertised_ip(ip4(1), &m, &def, &is_br, &no_phys));
    }

    /// 含物理口的桥保护。
    #[test]
    fn keep_bridge_with_physical_port() {
        let m = map(&[("docker0", ip4(1))]);
        let with_phys = |_: &str| Some(true);
        assert!(!should_drop_advertised_ip(ip4(1), &m, &HashSet::new(), &is_br, &with_phys));
    }

    /// brif 读失败（None）→ 保留。
    #[test]
    fn keep_when_brif_uncertain() {
        let m = map(&[("docker0", ip4(1))]);
        let fail = |_: &str| None;
        assert!(!should_drop_advertised_ip(ip4(1), &m, &HashSet::new(), &is_br, &fail));
    }

    /// sysfs 不确认 bridge → 保留（只有名字不够）。
    #[test]
    fn keep_when_sysfs_not_bridge() {
        let m = map(&[("docker0", ip4(1))]);
        let never = |_: &str| false;
        assert!(!should_drop_advertised_ip(ip4(1), &m, &HashSet::new(), &never, &no_phys));
    }

    /// LAN / 覆盖网地址不在 docker 桥上 → 保留。
    #[test]
    fn keep_lan_and_vpn() {
        let m = map(&[("docker0", ip4(1)), ("enp3s0", lan()), ("tailscale0", zt())]);
        let def = HashSet::new();
        assert!(!should_drop_advertised_ip(lan(), &m, &def, &is_br, &no_phys));
        assert!(!should_drop_advertised_ip(zt(), &m, &def, &is_br, &no_phys));
    }

    /// 名称判据：br- 后必须恰好 12 位 hex。
    #[test]
    fn name_requires_exact_12hex() {
        assert!(is_docker_default_bridge_name("docker0"));
        assert!(is_docker_default_bridge_name("br-deadbeefcafe"));
        assert!(!is_docker_default_bridge_name("br-deadbeefcaf"));
        assert!(!is_docker_default_bridge_name("br-deadbeefcafee"));
        assert!(!is_docker_default_bridge_name("br-deadbeefcafeX"));
        assert!(!is_docker_default_bridge_name("br0"));
    }

    /// 临时 sysfs 布局：证明**真实路径**——brif/<member>/device 不存在（旧路径），
    /// 而 <net_root>/<member>/device 存在（修正路径）才能判物理口。
    /// 同时证明 brif 缺失（NotFound）→ None，不吞成无物理口。
    #[cfg(unix)]
    #[test]
    fn real_sysfs_layout_physical_port_uses_member_device() {
        let root = std::env::temp_dir().join(format!("forge-brif-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let net = root.join("net");

        // docker0：bridge/ + brif/vethX -> ../../vethX/brport，vethX 无 device
        std::fs::create_dir_all(net.join("docker0/bridge")).unwrap();
        std::fs::create_dir_all(net.join("docker0/brif")).unwrap();
        std::fs::create_dir_all(net.join("vethX/brport")).unwrap();
        std::os::unix::fs::symlink("../../vethX/brport", net.join("docker0/brif/vethX")).unwrap();

        // 旧路径 brif/<member>/device 不存在 —— 正是 final-gate 指出的误判源
        assert!(
            std::fs::symlink_metadata(net.join("docker0/brif/vethX/device")).is_err(),
            "brif/<member>/device 不应存在（成员是 brport symlink）"
        );
        // veth 无物理 device
        assert_eq!(
            brif_has_physical_port_at(&net, "docker0"),
            Some(false),
            "仅 veth 成员应为无物理口"
        );

        // 桥 la桥：成员 eth0 带 device（物理口）
        std::fs::create_dir_all(net.join("br-deadbeefcafe/bridge")).unwrap();
        std::fs::create_dir_all(net.join("br-deadbeefcafe/brif")).unwrap();
        std::fs::create_dir_all(net.join("eth0/brport")).unwrap();
        std::fs::create_dir_all(net.join("eth0/device")).unwrap();
        std::os::unix::fs::symlink("../../eth0/brport", net.join("br-deadbeefcafe/brif/eth0")).unwrap();
        assert_eq!(
            brif_has_physical_port_at(&net, "br-deadbeefcafe"),
            Some(true),
            "成员 eth0 带 /net/eth0/device 应判物理口"
        );

        // brif 缺失（NotFound）→ None，调用方保留
        std::fs::create_dir_all(net.join("orphan")).unwrap();
        assert_eq!(
            brif_has_physical_port_at(&net, "orphan"),
            None,
            "brif 读取 NotFound 必须是不确定，不能吞成 Some(false)"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
