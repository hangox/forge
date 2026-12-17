//! macOS 专有：本地网络隐私策略（LNP/NECP）静默失效诊断。
//!
//! **设计意图（先讲为什么，再讲怎么判）**：以 LaunchDaemon / 非交互身份运行的进程连**直连
//! 网段**地址时，macOS 内核在 `connect()` 阶段直接拒绝并合成 `EHOSTUNREACH`——这个失败极难
//! 被发现，因为 iroh 的 `net_report` 探测全失败后会**自动挑一个本机 relay 兜住**：心跳正常、
//! 管理页在线、`native_facts` 健康，唯一的痕迹是 WARN 日志本身（runner-mac-2 从 2026-09-03 起
//! 刷了 15 万+ 条 `probe failed ... No route to host (os error 65)`，占日志 70%，而没有一条
//! 提示这是权限问题）。客户端侧同样受管辖：连私网 relay 的 WiFi 开发机在交互式终端里会弹
//! 授权框，**非交互（CI / ssh 进去跑 / 被 daemon 拉起）则静默 `errno 65`**——与"relay 真的
//! 连不上"的错误码完全相同。完整判据、影响范围、修法见
//! `.claude/skills/iroh-relay-deploy/SKILL.md`「macOS 专有：本地网络隐私策略（LNP/NECP）」
//! 一节。
//!
//! **为什么在 `forge-proto` 而不是某一端**：runner（启动时对下发的 relay 列表自检）和
//! client（Iroh 连接失败后归因、`forge debug network`、`forge report` 附诊断）都需要这套
//! 判据，而"两份实现"正是本仓库明令避免的（判据一旦漂移，两边会对同一个现象给出不同结论，
//! 且没有任何东西会报错）。它放在这里不是因为它属于协议 wire 类型，而是因为 forge-proto 是
//! 两个 binary crate 唯一的公共依赖。
//!
//! 本模块拆成两半，理由跟 `endpoint.rs::relay_map_from_parameters` 一样——便于反证测试，
//! 不需要真实网络、不需要真实 daemon 权限状态：
//! - **纯逻辑**（`ConnectOutcome`/`RelayProbe`/`ProbeTarget`/`Diagnosis`/`diagnose`/
//!   `classify_route_output`/`format_diagnosis_message`/URL 解析）：吃探测结果，吐分类结论 +
//!   消息文本，任何平台都能跑、都能测。
//! - **IO glue**（`diagnose_connectivity` 的 macOS 分支、`run_startup_probe`、`tcp_probe`、
//!   `classify_neighbor`）：真的做 TCP connect 和 `route -n get`，`#[cfg(target_os = "macos")]`
//!   ——不直接单测（不用真实网络做测试），只在 macOS 上编译。
//!
//! 🔴 **cfg 门控的口径与上一版（在 `forge-runner/src/network/lnp_guard.rs` 里）不同，别照抄
//! 旧写法**：那一版把**公开类型本身**也 gate 成 `#[cfg(any(target_os = "macos", test))]`，
//! 因为它是 binary crate 的私有模块，Linux 上没人构造就成了 dead_code（`-D warnings` 会红）。
//! 搬进 `forge-proto` 之后没必要了——**库 crate 的 `pub` 项永远不算 dead_code**，而 client 侧
//! 的返回类型（`Option<Diagnosis>`）必须在所有平台上都能命名。⇒ 公开类型一律不带 cfg；
//! **只有私有的 `classify_route_output` 保留 `#[cfg(any(target_os = "macos", test))]`**
//! （它只被 macOS glue 和测试调用，在 Linux 的非 test 构建里确实没有调用点）。
//!
//! ⚠️ **本模块的正常形态是"什么都不说"**：结论为 [`Diagnosis::AllReachable`] 时只记一条
//! DEBUG。启动期诊断要是每次都刷一条 WARN，就变成了"再多一条没人看的日志"，等于没修
//! ——现在的问题正是"刷了 15 万条却什么都没说清"。

/// 🔴 **必须 gate 成 macOS**：`Duration` 只被下面 IO glue 那半（`PROBE_TIMEOUT`/`classify_neighbor`）
/// 用到，而它是条件编译掉的。写成无条件 import 时，本地 macOS 构建一切正常，**Linux 上
/// `cargo clippy --all-targets -- -D warnings` 会因 `unused_imports` 直接失败**——CI 在 Linux
/// 上跑，本地看不出来（同 `native/facts.rs` 文件头记的同一个坑，2026-09-14 在本模块上差点
/// 又踩一次，靠"把 cfg 翻过来在本机编译一遍"抓到）。
#[cfg(target_os = "macos")]
use std::time::Duration;

/// 单次 TCP connect 探测的分类结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectOutcome {
    Reachable,
    /// `std::io::ErrorKind::HostUnreachable`——对应 macOS 的 `EHOSTUNREACH(65)`（该 ErrorKind
    /// 是标准库对这个 errno 的跨平台归一化，Linux 上对应 `EHOSTUNREACH(113)`，但本模块的
    /// production 分支只在 macOS 上编译，不会在 Linux 上被真正触发）。
    HostUnreachable,
    /// 除上面两种之外的任何失败（超时、连接被拒、DNS 解析失败……）——不归因，只记录"失败"。
    OtherFailure,
}

/// 单个探测目标喂给 [`diagnose`] 的最小信息。
#[derive(Debug, Clone)]
pub struct RelayProbe {
    /// 日志里显示的标签（通常是原始 relay URL）。
    pub label: String,
    pub outcome: ConnectOutcome,
    /// 只有 `outcome == HostUnreachable` 时才有意义：`route -n get <host>` 判定的"是不是
    /// 直连邻居（无 gateway）"。`None` = 没查到 / 命令跑失败 / 输出解析不出来——不确定就是
    /// 不确定，不能被当成确定的"是"或"否"参与判断（§91：结论符合预期时更要提高复查强度，
    /// 这里反过来——**不确定的信号不该被悄悄当成确定的信号用**）。
    pub direct_neighbor: Option<bool>,
}

/// 一个探测目标（平台无关的**数据**——"怎么探"在 [`diagnose_connectivity`] 里，那个才是
/// macOS 专有）。
///
/// 拆出 host/port 而不是只传一个 URL 字符串，是为了让调用方（runner/proto 侧、client 侧）
/// 各自解析自己手里那批来源不同的地址（relay URL 列表、runner 直连地址、manager base URL），
/// 并且**解析不出来的直接不传进来**——`None` 表示"这个目标不可探测"，不是一个"探测失败"的
/// 结果，两者绝不能被混成同一个值。
#[derive(Debug, Clone)]
pub struct ProbeTarget {
    /// 日志/结论里显示的标签（通常是原始 URL，人能对得上）。
    pub label: String,
    pub host: String,
    pub port: u16,
}

impl ProbeTarget {
    /// 从一个 URL 解出 host/port；解析不出（没有 host、scheme 没有已知默认端口）时返回
    /// `None`——**不猜**（猜出来的 host/port 一旦打偏，探测结论会指向一个根本不存在的目标，
    /// 而"探针打偏了"和"目标不可达"在输出上同形）。
    ///
    /// 用 `url::Url` 而不是 `iroh::RelayUrl`：后者在 `forge-runner` 里够用（目标本来就是
    /// relay URL），但本模块现在也要解析 **manager base URL 和 runner 直连地址**，`RelayUrl`
    /// 是"合法的 relay URL"这个更窄的类型，且它不接受带 path 的 URL——将来某个目标带了 path，
    /// 它会解析失败 ⇒ 目标被静默跳过，而"跳过"和"不需要探测"在日志上分不出来。
    /// `url` 本来就在本 workspace 的依赖图里（reqwest/iroh 都用它），不是新引入的编译单元。
    pub fn from_url(label: impl Into<String>, raw: &str) -> Option<Self> {
        let url = url::Url::parse(raw).ok()?;
        let host = url.host_str()?.to_string();
        let port = url.port_or_known_default()?;
        Some(Self { label: label.into(), host, port })
    }
}

/// 纯函数：URL 列表 → 探测目标列表，**解析不出来的跳过**（不失败、不猜）。顺序保留——
/// 结论里的 `failed_relays` 是给人看的，顺序跟输入一致才方便跟原始列表对照。
pub fn probe_targets_from_urls(urls: &[String]) -> Vec<ProbeTarget> {
    urls.iter().filter_map(|raw| ProbeTarget::from_url(raw.clone(), raw)).collect()
}

/// 诊断结论——三档"会响"的 + 一档"沉默"的（全部可达，没什么好说的）。
///
/// `#[serde(tag = "kind")]`：这是给 `forge debug network --json` 消费的形状。不加 tag 的话
/// 单元变体会序列化成一个裸字符串（`"AllReachable"`）、带字段的变体是对象，同一个字段
/// 时而字符串时而对象，消费方得先判 JSON 类型再分支；加了 tag 之后**永远是一个对象**。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind")]
pub enum Diagnosis {
    /// 全部 relay 都失败，且全部失败原因是 `HostUnreachable` + 确认是直连邻居（不是隧道），
    /// 对照目标可达——满足 LNP 的判据，强烈怀疑是它。
    SuspectedLnp { failed_relays: Vec<String> },
    /// 有 relay 失败，但不满足上面那条严格判据——只报失败了哪些，不猜原因。
    PartialFailure { failed_relays: Vec<String>, total_relays: usize },
    /// relay 探测失败之外，**不在本地网段的**对照目标也失败——真实网络问题，不是 LNP（LNP 只挡
    /// 本地网段出站，挡不住公网；这条判断优先于上面两条，不管 relay 那边看起来多像 LNP）。
    /// ⚠️ "对照目标不在本地网段"这个前提由 [`diagnose_with_target_locality`] 保证，见其注释。
    RealNetworkIssue { failed_relays: Vec<String>, public_target_label: String },
    /// 全部可达。
    AllReachable,
}

/// 分类逻辑：给定每个 relay 的探测结果 + **对照目标**是否可达，判断该怎么归因。
///
/// 判据顺序（写成显式的 if/else 顺序，不是三条互斥并列的规则，因为它们不互斥——
/// 对照目标也失败时即使 relay 全部满足"直连邻居 + HostUnreachable"，也不能诊断成 LNP）：
/// 1. 对照目标失败 ⇒ [`Diagnosis::RealNetworkIssue`]，不管 relay 那边的形态。
/// 2. relay 全部可达 ⇒ [`Diagnosis::AllReachable`]。
/// 3. relay 全部失败，且全部是 `HostUnreachable` + 确认直连邻居 ⇒ [`Diagnosis::SuspectedLnp`]。
/// 4. 其余任何"有失败"的情况 ⇒ [`Diagnosis::PartialFailure`]（不断言原因）。
///
/// 🔴 **第 1 条有一个前提，调用方必须自己保证**：对照目标**不在**本地网段。否则它连不上这件
/// 事有两种解释（整网不通 / 它自己也被 LNP 挡住——LNP 挡的正是本地网段出站），而这条判据会
/// 一律说成前者。生产路径请走 [`diagnose_with_target_locality`]（它把这条前提做成显式判断），
/// 不要直接调本函数；（本函数保持原签名不动，是为了让搬迁过来的那批测试逐行不变。）
pub fn diagnose(relay_probes: &[RelayProbe], public_target_reachable: bool, public_target_label: &str) -> Diagnosis {
    let failed = failed_probes(relay_probes);

    if !public_target_reachable {
        return Diagnosis::RealNetworkIssue {
            failed_relays: failed_labels(&failed),
            public_target_label: public_target_label.to_string(),
        };
    }

    if failed.is_empty() {
        return Diagnosis::AllReachable;
    }

    let all_failed = !relay_probes.is_empty() && failed.len() == relay_probes.len();
    let all_confirmed_neighbor_host_unreachable =
        failed.iter().all(|p| p.outcome == ConnectOutcome::HostUnreachable && p.direct_neighbor == Some(true));

    if all_failed && all_confirmed_neighbor_host_unreachable {
        Diagnosis::SuspectedLnp { failed_relays: failed_labels(&failed) }
    } else {
        Diagnosis::PartialFailure { failed_relays: failed_labels(&failed), total_relays: relay_probes.len() }
    }
}

/// "哪些探测算失败"的**唯一口径**——[`diagnose`] 与 [`diagnose_with_target_locality`] 都从这里取。
/// 两个入口各写一遍的后果是"日后只改一处"（§67：同一个动作的 N 个调用点，先让它们形态一致）。
fn failed_probes(relay_probes: &[RelayProbe]) -> Vec<&RelayProbe> {
    relay_probes.iter().filter(|p| p.outcome != ConnectOutcome::Reachable).collect()
}

/// 结论里给人看的目标标签（顺序与输入一致——`failed_relays` 是给人对原始列表用的）。
fn failed_labels(failed: &[&RelayProbe]) -> Vec<String> {
    failed.iter().map(|p| p.label.clone()).collect()
}

/// **[`diagnose`] 之上再加一层：对照目标自己是不是也在本地网段**（2026-09-14 补，reviewer
/// 抓出的 major：这条前提此前从没被验证过）。
///
/// 为什么必须加：`diagnose` 的第 1 条判据是"对照目标失败 ⇒ 这是真实网络故障"，而这条**只在
/// 对照目标不在本地网段时成立**。生产上对照目标就是 **manager 的 base URL**，而这个地址完全
/// 可能是私网（本仓库文档里就有 `http://10.211.x.x` 这种形态；loopback 更是天然如此）。
/// 那时对照目标自己也可能正是被 LNP 挡住的那一个 ⇒ 恒定落到 `RealNetworkIssue`
/// （"真实网络故障，请先排查网络连通性"），**恰好在最该报 LNP 的那台机器上永远报不出 LNP**，
/// 而且把人推向错误方向。
///
/// 分不开两种解释时**不能选一个说法**（§㉞：说了但说错了比不说更坏）——降级成
/// [`Diagnosis::PartialFailure`]，它的文案就是"有失败、**原因不足以判定**、只记录失败目标"。
/// 刻意**不降级成 `SuspectedLnp`**：对照目标不可用意味着"整网不通"这条解释也还活着，那时
/// relay 的目标同样会 `EHOSTUNREACH` + 判成邻居，凭 relay 一侧的证据一样分不开。
///
/// `control_target_on_local_network` 三态：`Some(true)` 本地网段、`Some(false)` 明确的非本地
/// （公网字面量）、`None` 判不了（主机名——本函数不做 DNS 解析，见 [`target_is_on_local_network`]）。
/// 后两种保持 [`diagnose`] 的原行为（也保持了搬迁前的行为）。
pub fn diagnose_with_target_locality(
    relay_probes: &[RelayProbe],
    control_target_reachable: bool,
    control_target_label: &str,
    control_target_on_local_network: Option<bool>,
) -> Diagnosis {
    if control_target_on_local_network == Some(true) && !control_target_reachable {
        return Diagnosis::PartialFailure {
            failed_relays: failed_labels(&failed_probes(relay_probes)),
            total_relays: relay_probes.len(),
        };
    }
    diagnose(relay_probes, control_target_reachable, control_target_label)
}

/// 探测目标（IP 字面量）是不是落在**本地网段**——loopback、RFC1918 私网、link-local、
/// CGNAT `100.64.0.0/10`（Tailscale 用的就是这一段）、IPv6 的 loopback / link-local /
/// unique-local。三态：`Some(true)` 本地、`Some(false)` 非本地、`None` **判不了**。
///
/// ⚠️ **主机名一律 `None`，这里不做 DNS 解析**——一条诊断命令不该因为解析不了域名而多出一种
/// 失败模式（DNS 挂了、被代理拦了、解析到 CDN 的另一端……每一种都会让"对照目标"这件事变得
/// 更不可靠）。生产上 manager 地址常常正是主机名（`forge.example.com`），所以
/// "判不了"是常态而不是边角情况，`diagnose_with_target_locality` 对它的处理与"非本地"一致
/// （保持旧行为），**但消息文案不再自称"公网对照目标"**（那个保证我们给不出）。
pub fn target_is_on_local_network(host: &str) -> Option<bool> {
    use std::net::IpAddr;
    let ip: IpAddr = host.parse().ok()?;
    Some(match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            let is_cgnat = o[0] == 100 && (64..=127).contains(&o[1]);
            v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified() || is_cgnat
        }
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.is_unspecified() || v6.is_unicast_link_local() || v6.is_unique_local()
        }
    })
}

/// 下一步指引——固定文本，SuspectedLnp 分支专用。指向 skill 那一节而不是只说"疑似"：
/// 里面记着"必须先给二进制固定签名标识再授权"这个容易被跳过、跳过就白授权一次的细节。
const NEXT_STEP: &str = "下一步见 .claude/skills/iroh-relay-deploy/SKILL.md「macOS 专有：本地网络隐私策略（LNP/NECP）会静默掐断 daemon 的局域网出站」一节——先给二进制固定签名标识，再去 系统设置 → 隐私与安全性 → 本地网络 里授权，顺序反了的话下次升级授权会静默失效、症状原样复发。";

/// 把 [`Diagnosis`] 格式化成一条人类可读的消息。拆成独立函数（不直接内联进 [`log_diagnosis`]
/// 的 `tracing::` 调用里），是为了让"四种结论的文本互不相同"这件事本身可以被单测断言，不用
/// 靠日志捕获框架；`forge debug network` / `forge report` 也是直接复用这个函数，不各自再拼
/// 一份文案（同一个结论在两处长出两种说法是本仓库明确防过的形态，§67/§㉞）。
pub fn format_diagnosis_message(diagnosis: &Diagnosis) -> String {
    match diagnosis {
        Diagnosis::AllReachable => "LNP 自诊断：relay 列表与对照目标启动时 TCP 探测全部可达。".to_string(),
        Diagnosis::PartialFailure { failed_relays, total_relays } => format!(
            "LNP 自诊断：{}/{total_relays} 个 relay 启动探测失败（{failed_relays:?}），\
             原因不足以判定是 macOS 本地网络权限问题（可能是真实网络故障、隧道对端不在线、\
             也可能只是还没准备好；对照目标本身在本地网段时也会落到这一档）——\
             仅记录失败目标，不下结论。",
            failed_relays.len(),
        ),
        Diagnosis::RealNetworkIssue { failed_relays, public_target_label } => format!(
            "LNP 自诊断：relay 连不上（{failed_relays:?}），但对照目标（{public_target_label}）\
             同样连不上——这是真实网络故障，不是 macOS 本地网络权限问题，请先排查网络连通性。\
             （这条结论成立的前提是对照目标不在本地网段；它本身在本地网段时不会走到这一分支，\
             见 diagnose_with_target_locality。）"
        ),
        Diagnosis::SuspectedLnp { failed_relays } => format!(
            "LNP 自诊断：全部 {} 个 relay 目标启动时 TCP 连接均被内核以 EHOSTUNREACH 拒绝（{failed_relays:?}），\
             且均确认是直连网段邻居（route 无 gateway、且不是隧道接口）、对照目标可达——强烈疑似 macOS 本地网络隐私策略\
             （Local Network Privacy）未授权本进程访问本地网络。{NEXT_STEP}",
            failed_relays.len(),
        ),
    }
}

/// 按结论选日志级别并打出去。全部可达只值得 DEBUG（启动时的健康确认，不该打扰正常运行日志）；
/// 其余三档都是"会响"的，至少 WARN；`SuspectedLnp` 用 ERROR——它是唯一给出明确指控的结论。
pub fn log_diagnosis(diagnosis: &Diagnosis) {
    let message = format_diagnosis_message(diagnosis);
    match diagnosis {
        Diagnosis::AllReachable => tracing::debug!("{message}"),
        Diagnosis::PartialFailure { .. } => tracing::warn!("{message}"),
        Diagnosis::RealNetworkIssue { .. } => tracing::warn!("{message}"),
        Diagnosis::SuspectedLnp { .. } => tracing::error!("{message}"),
    }
}

/// 点对点**隧道**接口的已知前缀——这些接口上的目标**不受 LNP 管辖**（skill 的「影响范围」表
/// 明写：出站到"经隧道或网关的目标"是正常的），所以它们即使**没有 `gateway:` 行**也不是
/// "同一链路的邻居"：ARP 那一步根本不发生，LNP 也就没有介入的机会。
///
/// 🔴 **这是一个已知集合，不是完备判定**：别的 VPN 实现可能用 `ipsec0` 之类，列不完就列不完。
/// 漏掉的表现是"多判一次邻居"（回到加这条之前的行为），**不会**把真实邻居误判成隧道——
/// 失效方向是可接受的。判据反过来会错得很危险（把真邻居排除掉 ⇒ LNP 永远报不出来），所以
/// 这里只列**本机实测过**的与 macOS 上最常见的几类，不做模式匹配式的"猜"。
///
/// 🔴 **它必须与下面的 `is_tunnel_interface` 同一条 gate**：它是私有常量，在 Linux 的非 test
/// 构建里没有调用点，会成为 dead_code（`-D warnings` 报错）——搬进库 crate 后"pub 项不算死
/// 代码"这条豁免**不适用于私有常量**（同文件头那段 cfg 门控说明）。
#[cfg(any(target_os = "macos", test))]
const TUNNEL_INTERFACE_PREFIXES: &[&str] = &["utun", "feth", "tun", "ppp", "ipsec"];

/// 接口名是不是已知的点对点隧道。见 [`TUNNEL_INTERFACE_PREFIXES`] 的完备性边界说明。
#[cfg(any(target_os = "macos", test))]
fn is_tunnel_interface(interface: &str) -> bool {
    TUNNEL_INTERFACE_PREFIXES.iter().any(|prefix| interface.starts_with(prefix))
}

/// 纯函数：吃 `route -n get <host>` 的原始 stdout，吐"是不是直连邻居"。
///
/// 判据（见下方单测——固定用真实抓到的 `route -n get` 输出做 fixture，不是编的）：
/// - 没有 `interface:` 行（命令输出不是预期格式）⇒ `None`，不下判断。
/// - `interface: lo0` ⇒ 本机自己的地址，不算邻居（`Some(false)`）。
/// - interface 是**隧道**（`utun*`/`feth*`/…，见 [`is_tunnel_interface`]）⇒ 不算邻居
///   （`Some(false)`）。**这一条与"有没有 gateway 行"无关**：隧道是点对点链路，它的路由本来
///   就没有 gateway，而隧道的出站不受 LNP 管辖（skill 的影响范围表明写）。
/// - 有 `gateway:` 行 ⇒ 经路由转发，不是同一链路 ⇒ 不算邻居（`Some(false)`）。
/// - 其余（有 `interface:` 行、没有 `gateway:` 行、不是隧道）⇒ on-link 路由、同一广播域
///   ⇒ 算邻居（`Some(true)`）。
///
/// 🔴 **不要求同时看到 `LLINFO` flag**——虽然 skill 文档里给的三行判据表写的是"无 gateway、
/// flags 含 LLINFO ⇒ 邻居"，但本机实测一个**从未被连过、ARP 还没解析出来**的同网段地址
/// （`192.168.3.250`，同一 /24 子网但没有既有 ARP 缓存条目），`route -n get` 只给出 subnet
/// 级 `CLONING` 路由、flags 里**没有** `LLINFO`；而 BSD 路由语义上它仍然是 on-link（没有
/// gateway 就是要直接在链路上发 ARP，不是"还不确定"）——LNP 卡的是"这个目的地要不要走
/// ARP+直接送到链路上"这个路由**决策**，不是"ARP 缓存里现在有没有这一条"这个**缓存状态**，
/// 而且 LNP 拒绝发生在 ARP 请求真正发出**之前**。如果要求 LLINFO 存在才判"邻居"，运气不好
/// （对方是从没连过的新地址）时这个判据永远打不着，SuspectedLnp 分支形同虚设。
///
/// 🔴 **隧道那一类（2026-09-14 补，reviewer 实测抓出）**：本机实测 `192.168.183.93`（ZeroTier，
/// `interface: feth323`）与 `100.96.65.106`（Tailscale，`interface: utun14`）**都没有 gateway
/// 行**，按原判据会被判成"直连邻居"。而 LNP 根本不管隧道出站 ⇒ 一台 relay 走 ZT/TS 的机器
/// 若探测拿到 `EHOSTUNREACH`、对照目标又可达，就会报 `SuspectedLnp`，真实原因却可能是**隧道
/// 对端不在线**。改动前这条结论只进日志；现在它会出现在 `forge debug network` 的输出里、随
/// `forge report` 上传、并在 Iroh 连接失败时直接打到用户眼前的 stderr——**照着一条错指引去
/// 系统设置里授权**，而问题不在那里（§㉞：说了但说错了比不说更坏）。
#[cfg(any(target_os = "macos", test))]
fn classify_route_output(output: &str) -> Option<bool> {
    let mut interface: Option<&str> = None;
    let mut has_gateway_line = false;
    for line in output.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("interface:") {
            interface = Some(rest.trim());
        }
        if line.starts_with("gateway:") {
            has_gateway_line = true;
        }
    }
    match interface {
        None => None,
        Some("lo0") => Some(false),
        Some(name) if is_tunnel_interface(name) => Some(false),
        Some(_) => Some(!has_gateway_line),
    }
}

// ============================================================================
// 下面是真的做 IO 的那一半：TCP connect + `route -n get` + 两个调用入口。只在 macOS 上编译
// ——不直接单测，团队纪律"不要用真实网络做测试"，测试都落在上面 `diagnose`/
// `classify_route_output`/URL 解析这些纯函数上，用注入的探测结果覆盖各种形态。
// ============================================================================

/// 单个探测目标的超时。LNP 拒绝是内核在 `connect()` 阶段合成的，实测 0.1–0.4ms 量级；给到
/// 3s 是为了不把"网络只是慢"错判成"探测坏了/失败"，同时不让这个一次性启动诊断拖慢启动太久
/// （所有目标并发探测，总耗时约等于最慢的那一个，不是累加）。
#[cfg(target_os = "macos")]
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// 通用探测入口：对给定的目标列表各做一次 TCP connect，拿到 `EHOSTUNREACH` 时进一步查
/// `route -n get` 判定是不是直连邻居，最后用 `public_target` 交叉验证，按 [`diagnose`] 的
/// 判据给出结论。
///
/// **返回 `Option`，`None` 只有一个含义：这个平台没有这项诊断**（非 macOS——本地网络隐私
/// 策略是 macOS 专有机制，Linux 上 `EHOSTUNREACH` 就是真实网络问题，套 LNP 判据会把真实
/// 故障归因错）。🔴 **不要用"跑了一遍、结论是全部可达"来冒充"不适用"**：调用方（`forge
/// debug network` / `forge report`）要能区分这两种情况——前者是"测过了，没问题"，后者是
/// "这里根本没有可观测的数据"，混成一个值就会对着 Linux 用户打出一条他无从核实的结论。
///
/// `public_target` 为 `None` 表示**拿不到对照目标**（URL 解析不出来）。这不是"对照
/// 失败"：按 [`diagnose`] 的判据，对照失败会把结论定成 `RealNetworkIssue`（"真实网络故障"），
/// 而"我们没能构造出对照目标"完全不构成那个结论的任何证据——一个探针自己的问题不能被当
/// 成被测对象的缺陷（§㊺）。⇒ 这种情况按"对照可达"处理，让判据继续按 relay 那边的证据走，
/// 由调用方在解析失败处自己记一笔日志（那里才有原始 URL 可打）。
#[cfg(target_os = "macos")]
pub async fn diagnose_connectivity(targets: Vec<ProbeTarget>, public_target: Option<ProbeTarget>) -> Option<Diagnosis> {
    let relay_probes: Vec<RelayProbe> = futures_util::future::join_all(targets.into_iter().map(|target| async move {
        let outcome = tcp_probe(&target.host, target.port).await;
        let direct_neighbor =
            if outcome == ConnectOutcome::HostUnreachable { classify_neighbor(&target.host).await } else { None };
        RelayProbe { label: target.label, outcome, direct_neighbor }
    }))
    .await;

    let (control_reachable, control_label, control_on_local_network) = match public_target {
        // 先问"这个对照目标自己是不是就在本地网段"——在的话，它连不上这件事证明不了"真实网络
        // 故障"（见 `diagnose_with_target_locality`）。生产上对照目标就是 manager base URL，
        // 私网 manager 是真实存在的形态。
        Some(target) => (
            tcp_probe(&target.host, target.port).await == ConnectOutcome::Reachable,
            target.label,
            target_is_on_local_network(&target.host),
        ),
        // 拿不到对照目标 ⇒ 不据此下任何结论，见函数头注释。
        None => (true, String::new(), None),
    };

    Some(diagnose_with_target_locality(&relay_probes, control_reachable, &control_label, control_on_local_network))
}

/// Linux / Windows 没有 LNP 这个机制，这项诊断**在那些平台上不存在**——返回 `None` 而不是
/// 一个"全部可达"的假结论，理由见 [`diagnose_connectivity`] 的 macOS 版文档注释。
#[cfg(not(target_os = "macos"))]
pub async fn diagnose_connectivity(_targets: Vec<ProbeTarget>, _public_target: Option<ProbeTarget>) -> Option<Diagnosis> {
    None
}

/// runner 启动时对下发的 relay 列表各做一次 TCP connect，拿到 `EHOSTUNREACH` 时进一步查
/// `route -n get` 判定是不是直连邻居，最后用一个对照目标（manager URL）交叉验证，按
/// [`diagnose`] 的判据打一条日志。只调一次，不接入 `net_report` 的重复探测循环。
///
/// 入参是拥有所有权的 `Vec<String>`/`String` 而不是借用——调用方用 `tokio::spawn` 把它当
/// 后台任务扔出去（纯诊断，不阻塞 Iroh 数据面正常启动），`spawn` 要求 `'static`。
///
/// 两条**在调 [`diagnose_connectivity`] 之前**就必须返回的边界（它们各自有各自的语义，
/// 不能靠"目标列表为空 ⇒ 判据自然给不出 SuspectedLnp"来兜）：relay 列表为空时**连对照
/// 对照目标都不该戳**（凑一条无意义的探测日志）；列表非空但一条都解析不出来时记一条
/// DEBUG 后返回（**不降级成"用别的目标凑数"**）。
#[cfg(target_os = "macos")]
pub async fn run_startup_probe(relay_urls: Vec<String>, manager_url: String) {
    if relay_urls.is_empty() {
        // 没有 relay 可探测（比如 iroh 没配 relay），不必也不该去戳对照目标凑一条无意义的日志。
        return;
    }

    let relay_targets = probe_targets_from_urls(&relay_urls);
    if relay_targets.is_empty() {
        tracing::debug!(?relay_urls, "LNP 自诊断：relay URL 一条都解析不出 host/port，跳过");
        return;
    }

    let public_target = ProbeTarget::from_url(manager_url.clone(), &manager_url);
    if public_target.is_none() {
        tracing::debug!(manager_url, "LNP 自诊断：manager URL 解析不出 host/port，跳过对照目标");
    }

    if let Some(diagnosis) = diagnose_connectivity(relay_targets, public_target).await {
        log_diagnosis(&diagnosis);
    }
}

/// 非 macOS 上没有 LNP 可诊断——彻底 no-op，连日志都不记（在这个平台上"什么都没说"才是
/// 诚实的；打一条"本平台不适用"的日志只会在每台 Linux runner 启动时刷一行噪音）。
#[cfg(not(target_os = "macos"))]
pub async fn run_startup_probe(_relay_urls: Vec<String>, _manager_url: String) {}

#[cfg(target_os = "macos")]
async fn tcp_probe(host: &str, port: u16) -> ConnectOutcome {
    match tokio::time::timeout(PROBE_TIMEOUT, tokio::net::TcpStream::connect((host, port))).await {
        Ok(Ok(_stream)) => ConnectOutcome::Reachable,
        Ok(Err(err)) if err.kind() == std::io::ErrorKind::HostUnreachable => ConnectOutcome::HostUnreachable,
        Ok(Err(_)) | Err(_) => ConnectOutcome::OtherFailure,
    }
}

/// 跑 `route -n get <host>` 并用 [`classify_route_output`] 判定是不是直连邻居。命令跑失败 /
/// 超时 / 输出解析不出来 ⇒ `None`（不确定，不能当"不是"用，也不能当"是"用）。
#[cfg(target_os = "macos")]
async fn classify_neighbor(host: &str) -> Option<bool> {
    let output =
        tokio::time::timeout(Duration::from_secs(2), tokio::process::Command::new("route").args(["-n", "get", host]).output())
            .await
            .ok()?
            .ok()?;
    if !output.status.success() {
        return None;
    }
    classify_route_output(&String::from_utf8_lossy(&output.stdout))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe(label: &str, outcome: ConnectOutcome, direct_neighbor: Option<bool>) -> RelayProbe {
        RelayProbe { label: label.to_string(), outcome, direct_neighbor }
    }

    // ── classify_route_output：真实抓到的 `route -n get` 输出，不是编的 ──────────────

    const ROUTE_VIA_GATEWAY: &str = "\
   route to: 8.8.8.8
destination: 8.0.0.0
       mask: 252.0.0.0
    gateway: 198.18.0.1
  interface: utun5
      flags: <UP,GATEWAY,DONE,STATIC,PRCLONING>
 recvpipe  sendpipe  ssthresh  rtt,msec    rttvar  hopcount      mtu     expire
       0         0         0         0         0         0      9000         0 ";

    const ROUTE_LOOPBACK: &str = "\
   route to: 127.0.0.1
destination: 127.0.0.1
  interface: lo0
      flags: <UP,HOST,DONE,LOCAL,ROUTER>
 recvpipe  sendpipe  ssthresh  rtt,msec    rttvar  hopcount      mtu     expire
   49152     49152         0         1         0         0     16384         0 ";

    /// 直连邻居 + 已有 ARP 缓存（LLINFO 在场）。
    const ROUTE_DIRECT_NEIGHBOR_WITH_LLINFO: &str = "\
   route to: 192.168.3.1
destination: 192.168.3.1
  interface: en0
      flags: <UP,HOST,DONE,LLINFO,WASCLONED,IFSCOPE,IFREF,ROUTER>
 recvpipe  sendpipe  ssthresh  rtt,msec    rttvar  hopcount      mtu     expire
       0         0         0         0         0         0      1500      1189 ";

    /// 直连邻居，但从未被连过、还没有 ARP 缓存（没有 LLINFO，只有 subnet 级 CLONING 路由）——
    /// 这条 fixture 是本模块偏离 skill 文档字面判据表的直接证据，见 `classify_route_output`
    /// 文档注释。
    const ROUTE_DIRECT_NEIGHBOR_NO_LLINFO_YET: &str = "\
   route to: 192.168.3.250
destination: 192.168.3.0
       mask: 255.255.255.0
  interface: en0
      flags: <UP,DONE,CLONING,STATIC>
 recvpipe  sendpipe  ssthresh  rtt,msec    rttvar  hopcount      mtu     expire
       0         0         0         0         0         0      1500   -278447";

    #[test]
    fn classify_route_output_gateway_route_is_not_neighbor() {
        assert_eq!(classify_route_output(ROUTE_VIA_GATEWAY), Some(false));
    }

    #[test]
    fn classify_route_output_loopback_is_not_neighbor() {
        assert_eq!(classify_route_output(ROUTE_LOOPBACK), Some(false));
    }

    #[test]
    fn classify_route_output_direct_neighbor_with_llinfo_is_neighbor() {
        assert_eq!(classify_route_output(ROUTE_DIRECT_NEIGHBOR_WITH_LLINFO), Some(true));
    }

    /// 反证核心：如果实现要求 LLINFO 才判"邻居"（照抄 skill 文档字面判据表），这条会变红——
    /// 证明"要求 LLINFO"是错的收窄。
    #[test]
    fn classify_route_output_direct_neighbor_without_llinfo_is_still_neighbor() {
        assert_eq!(classify_route_output(ROUTE_DIRECT_NEIGHBOR_NO_LLINFO_YET), Some(true));
    }

    #[test]
    fn classify_route_output_unparseable_is_none() {
        assert_eq!(classify_route_output(""), None);
        assert_eq!(classify_route_output("garbage\nnot a route output\n"), None);
    }

    /// ZeroTier 的虚拟以太网接口（本机 2026-09-14 真实抓取）：**没有 `gateway:` 行**。
    /// 它是点对点隧道，不是"同一链路的邻居"——LNP 只管本地网段出站，管不到隧道出站。
    const ROUTE_ZEROTIER_FETH: &str = "\
   route to: 192.168.183.93
destination: 192.168.183.93
  interface: feth323
      flags: <UP,HOST,DONE,LLINFO,WASCLONED,IFSCOPE,IFREF>
 recvpipe  sendpipe  ssthresh  rtt,msec    rttvar  hopcount      mtu     expire
       0         0         0         0         0         0      2800     -1948 ";

    /// Tailscale 的 utun（本机 2026-09-14 真实抓取）：同样**没有 `gateway:` 行**。
    const ROUTE_TAILSCALE_UTUN: &str = "\
   route to: 100.96.65.106
destination: 100.96.65.106
  interface: utun14
      flags: <UP,HOST,DONE,WASCLONED,IFSCOPE,IFREF>
 recvpipe  sendpipe  ssthresh  rtt,msec    rttvar  hopcount      mtu     expire
       0         0  52462139         9         5         0      1280         0 ";

    /// 🔴 **反证（reviewer 实测抓出的 major）**：隧道接口即使没有 gateway 行，也**不能**判成
    /// "直连邻居"——真判成邻居，一台 relay 走 ZT/TS 的机器就会在隧道对端掉线时报出
    /// `SuspectedLnp`（"去系统设置里授权"），而真实原因跟本地网络权限毫无关系。
    /// 撤掉 `is_tunnel_interface` 那一支会让这条红（会变回 `Some(true)`）。
    #[test]
    fn classify_route_output_tunnel_interface_without_gateway_is_not_a_neighbor() {
        assert_eq!(classify_route_output(ROUTE_ZEROTIER_FETH), Some(false), "ZeroTier 的 feth 是隧道，不是同链路邻居");
        assert_eq!(classify_route_output(ROUTE_TAILSCALE_UTUN), Some(false), "Tailscale 的 utun 是隧道，不是同链路邻居");
    }

    /// 正对照：这条判据只该吃掉隧道——**真正没有 gateway 的普通接口仍然是邻居**（上面
    /// `..._without_llinfo_is_still_neighbor` 用 en0 钉着）。这里再钉一条反方向的自查：
    /// 隧道前缀不该误伤名字里带这些字母的物理接口（`en0`/`bridge100` 等都不以它们开头）。
    #[test]
    fn tunnel_prefixes_do_not_swallow_ordinary_interfaces() {
        assert!(!is_tunnel_interface("en0"));
        assert!(!is_tunnel_interface("en1"));
        assert!(!is_tunnel_interface("bridge100"));
        assert!(is_tunnel_interface("utun14"));
        assert!(is_tunnel_interface("feth323"));
    }

    // ── ProbeTarget / probe_targets_from_urls：解析不出来必须"不传进来"，不是"传个错值" ──

    #[test]
    fn probe_target_from_url_uses_known_default_port_for_schemeless_port() {
        let target = ProbeTarget::from_url("relay-a", "https://forge.example.com/").expect("合法 https URL 应该能解析");
        assert_eq!(target.host, "forge.example.com");
        assert_eq!(target.port, 443, "没写端口时应该用 scheme 的默认端口，不是 0 或跳过");
        assert_eq!(target.label, "relay-a", "标签用调用方给的，不是从 URL 里猜一个");
    }

    #[test]
    fn probe_target_from_url_keeps_explicit_port_and_strips_nothing_from_host() {
        let target = ProbeTarget::from_url("http://10.211.218.56:3340/", "http://10.211.218.56:3340/").expect("合法 http URL 应该能解析");
        assert_eq!(target.host, "10.211.218.56");
        assert_eq!(target.port, 3340);
    }

    /// 反证：解析不出来时**必须是 `None`**（调用方据此跳过），不能返回一个 host 为空串、
    /// port 为 0 的"目标"——那会让探测去打一个不存在的地址，而它的失败与"目标真的不可达"
    /// 在结论里长得一模一样。
    #[test]
    fn probe_target_from_url_returns_none_for_unparseable_input_and_never_guesses() {
        assert!(ProbeTarget::from_url("x", "").is_none(), "空串不是 URL");
        assert!(ProbeTarget::from_url("x", "10.211.218.56:3340").is_none(), "缺 scheme 的裸 host:port 不是 URL");
        assert!(ProbeTarget::from_url("x", "unix:///var/run/forge.sock").is_none(), "没有 host 的 scheme 解析不出目标");
        assert!(ProbeTarget::from_url("x", "file:///etc/hosts").is_none(), "file URL 没有 host/port，不是探测目标");
    }

    #[test]
    fn probe_targets_from_urls_skips_the_unparseable_and_preserves_order() {
        let urls = vec![
            "http://10.211.218.56:3340/".to_string(),
            "not a url".to_string(),
            "http://10.211.218.57:3340/".to_string(),
        ];
        let targets = probe_targets_from_urls(&urls);
        let labels: Vec<&str> = targets.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(labels, vec!["http://10.211.218.56:3340/", "http://10.211.218.57:3340/"], "解析不出来的跳过，其余保持输入顺序");
    }

    #[test]
    fn probe_targets_from_urls_of_empty_input_is_empty() {
        assert!(probe_targets_from_urls(&[]).is_empty());
        assert!(probe_targets_from_urls(&["".to_string(), "garbage".to_string()]).is_empty());
    }

    // ── diagnose：团队要求的三种形态 + AllReachable，四种输出互不相同 ──────────────

    /// 反证：全部 relay 失败 + 全部确认直连邻居 + 对照目标可达 ⇒ SuspectedLnp。
    /// 把 `diagnose` 里 `all_confirmed_neighbor_host_unreachable` 的判断去掉（或恒为
    /// false）会让这条测试红——这就是团队要求的"守卫去掉必须变红"反证。
    #[test]
    fn diagnose_all_relays_host_unreachable_and_neighbor_suspects_lnp() {
        let probes = vec![
            probe("http://10.217.44.137:3340/", ConnectOutcome::HostUnreachable, Some(true)),
            probe("http://10.217.44.138:3340/", ConnectOutcome::HostUnreachable, Some(true)),
        ];
        let diagnosis = diagnose(&probes, true, "https://forge.example.com");
        assert_eq!(
            diagnosis,
            Diagnosis::SuspectedLnp {
                failed_relays: vec!["http://10.217.44.137:3340/".to_string(), "http://10.217.44.138:3340/".to_string()]
            }
        );
    }

    /// 部分失败：一个 relay 挂了（不管什么原因），另一个正常——不下 LNP 结论，只报失败的那个。
    #[test]
    fn diagnose_partial_failure_reports_failed_without_asserting_cause() {
        let probes = vec![
            probe("http://10.217.44.137:3340/", ConnectOutcome::HostUnreachable, Some(true)),
            probe("http://10.217.44.138:3340/", ConnectOutcome::Reachable, None),
        ];
        let diagnosis = diagnose(&probes, true, "https://forge.example.com");
        assert_eq!(
            diagnosis,
            Diagnosis::PartialFailure { failed_relays: vec!["http://10.217.44.137:3340/".to_string()], total_relays: 2 }
        );
    }

    /// 全部失败，但失败原因不全是 `HostUnreachable`（比如连接被拒、超时——`OtherFailure`
    /// 覆盖的正是"探测失败但不是内核在 connect() 阶段直接拒绝"这一类）⇒ 不能诊断成 LNP，
    /// 只能是 PartialFailure。同时这是 `ConnectOutcome::OtherFailure` 唯一的构造点——
    /// 少了它，Linux 上 `cargo test`/`clippy --all-targets` 会把这个变体判成"从未被构造过"
    /// 的死代码（2026-09-10 Linux 容器实测踩过一次，见本文件头的 gate 说明）。
    #[test]
    fn diagnose_all_failed_but_not_all_host_unreachable_does_not_suspect_lnp() {
        let probes = vec![
            probe("http://10.217.44.137:3340/", ConnectOutcome::HostUnreachable, Some(true)),
            probe("http://10.217.44.138:3340/", ConnectOutcome::OtherFailure, None),
        ];
        let diagnosis = diagnose(&probes, true, "https://forge.example.com");
        assert_eq!(
            diagnosis,
            Diagnosis::PartialFailure {
                failed_relays: vec!["http://10.217.44.137:3340/".to_string(), "http://10.217.44.138:3340/".to_string()],
                total_relays: 2,
            }
        );
    }

    /// 全部 relay 都 HostUnreachable + 直连邻居，但对照目标也失败 ⇒ 不能诊断成 LNP，
    /// 必须是 RealNetworkIssue——这条反证"对照目标的判断优先于 relay 判断"这一层顺序。
    #[test]
    fn diagnose_public_target_also_failing_overrides_lnp_suspicion() {
        let probes = vec![
            probe("http://10.217.44.137:3340/", ConnectOutcome::HostUnreachable, Some(true)),
            probe("http://10.217.44.138:3340/", ConnectOutcome::HostUnreachable, Some(true)),
        ];
        let diagnosis = diagnose(&probes, false, "https://forge.example.com");
        assert_eq!(
            diagnosis,
            Diagnosis::RealNetworkIssue {
                failed_relays: vec!["http://10.217.44.137:3340/".to_string(), "http://10.217.44.138:3340/".to_string()],
                public_target_label: "https://forge.example.com".to_string(),
            }
        );
    }

    /// 全部失败但 route 判不清是不是邻居（`None`）⇒ 不能升级成 SuspectedLnp，只能是
    /// PartialFailure——防止"查不到路由信息"被误当成"确认是邻居"参与判断。
    #[test]
    fn diagnose_all_failed_but_unknown_neighbor_status_does_not_suspect_lnp() {
        let probes = vec![
            probe("http://10.217.44.137:3340/", ConnectOutcome::HostUnreachable, None),
            probe("http://10.217.44.138:3340/", ConnectOutcome::HostUnreachable, None),
        ];
        let diagnosis = diagnose(&probes, true, "https://forge.example.com");
        assert_eq!(
            diagnosis,
            Diagnosis::PartialFailure {
                failed_relays: vec!["http://10.217.44.137:3340/".to_string(), "http://10.217.44.138:3340/".to_string()],
                total_relays: 2,
            }
        );
    }

    #[test]
    fn diagnose_all_reachable_is_quiet() {
        let probes =
            vec![probe("http://10.217.44.137:3340/", ConnectOutcome::Reachable, None), probe("http://10.217.44.138:3340/", ConnectOutcome::Reachable, None)];
        assert_eq!(diagnose(&probes, true, "https://forge.example.com"), Diagnosis::AllReachable);
    }

    #[test]
    fn diagnose_empty_relay_list_is_not_suspected_lnp() {
        // 防御性用例：真实调用路径里 `run_startup_probe` 会在 relay_urls 为空时提前返回、
        // 根本不调 `diagnose`；这条锁定即便有人绕过那层提前返回、直接传空列表进来，
        // `diagnose` 自己也不会因为"没有失败"和"len()==0"的边界巧合而误判成 SuspectedLnp。
        assert_eq!(diagnose(&[], true, "https://forge.example.com"), Diagnosis::AllReachable);
    }

    // ── target_is_on_local_network：对照目标"自己在不在本地网段"（reviewer 抓出的 major）──

    #[test]
    fn target_is_on_local_network_flags_private_loopback_link_local_and_cgnat() {
        // 全部是本机/文档里真实出现过的形态（私网 manager、Tailscale 的 100.64/10、loopback）。
        for local in ["10.211.218.56", "192.168.5.193", "172.16.0.1", "127.0.0.1", "169.254.1.1", "100.96.65.106", "0.0.0.0"] {
            assert_eq!(target_is_on_local_network(local), Some(true), "{local} 应判为本地网段");
        }
        for public in ["8.8.8.8", "1.1.1.1", "203.0.113.9", "172.32.0.1", "100.128.0.1"] {
            assert_eq!(target_is_on_local_network(public), Some(false), "{public} 应判为非本地");
        }
        assert_eq!(target_is_on_local_network("::1"), Some(true));
        assert_eq!(target_is_on_local_network("fd00::1"), Some(true));
        assert_eq!(target_is_on_local_network("2001:4860:4860::8888"), Some(false));
    }

    /// 🔴 **主机名一律 `None`（判不了），不在这里做 DNS 解析**——所以生产上常见的主机名
    /// （`forge.example.com`）走的是"保持旧行为"那条路。这条断言钉住"判不了 ≠ 判成公网"：
    /// 一旦有人把 `None` 合并成 `Some(false)`，文案又会开始自称"公网对照目标"（那个保证给不出）。
    #[test]
    fn target_is_on_local_network_is_unknown_for_hostnames_and_never_guesses() {
        assert_eq!(target_is_on_local_network("forge.example.com"), None);
        assert_eq!(target_is_on_local_network("localhost"), None);
        assert_eq!(target_is_on_local_network(""), None);
        assert_eq!(target_is_on_local_network("10.211.218.999"), None, "不是合法 IP 字面量 ⇒ 判不了，不能靠前缀猜");
    }

    // ── diagnose_with_target_locality：对照目标自己在本地网段时的降级 ─────────────

    /// 🔴 **反证（major-2 的核心）**：对照目标本身在本地网段、且它连不上时，**不能**报
    /// `RealNetworkIssue`（"这是真实网络故障，请先排查网络连通性"）——因为它自己也可能正是
    /// 被 LNP 挡住的那一个，两种解释分不开。降级成 `PartialFailure`（"原因不足以判定"）。
    /// 撤掉那个分支会让这条红（会变成 RealNetworkIssue，把人推向错误方向）。
    #[test]
    fn local_control_target_failure_downgrades_to_no_conclusion_instead_of_real_network_issue() {
        let probes = vec![probe("http://10.211.218.56:3340/", ConnectOutcome::HostUnreachable, Some(true))];
        let diagnosis =
            diagnose_with_target_locality(&probes, false, "http://10.211.219.171:8080", Some(true));
        assert_eq!(
            diagnosis,
            Diagnosis::PartialFailure { failed_relays: vec!["http://10.211.218.56:3340/".to_string()], total_relays: 1 },
            "对照目标自己在本地网段时，它连不上证明不了「真实网络故障」"
        );
        // 对照组：同样的探测结果、对照目标**不在**本地网段 ⇒ 维持原判据（RealNetworkIssue）。
        let diagnosis = diagnose_with_target_locality(&probes, false, "https://forge-manager.example.com", Some(false));
        assert_eq!(
            diagnosis,
            Diagnosis::RealNetworkIssue {
                failed_relays: vec!["http://10.211.218.56:3340/".to_string()],
                public_target_label: "https://forge-manager.example.com".to_string(),
            }
        );
    }

    /// 判不了（主机名）与"明确的非本地"都保持原行为——即与 [`diagnose`] 逐字一致。
    /// 这条同时是"新旧入口没有悄悄分叉"的判据。
    #[test]
    fn unknown_locality_keeps_the_base_judgement_verbatim() {
        let probes = vec![
            probe("http://10.211.218.56:3340/", ConnectOutcome::HostUnreachable, Some(true)),
            probe("http://10.211.218.57:3340/", ConnectOutcome::Reachable, None),
        ];
        for locality in [None, Some(false)] {
            assert_eq!(
                diagnose_with_target_locality(&probes, true, "https://forge-manager.example.com", locality),
                diagnose(&probes, true, "https://forge-manager.example.com"),
                "判不了/非本地时新入口必须与基础判据给出同一个结论"
            );
        }
        // 对照目标可达（不论它在不在本地网段）：走原判据，不被那条降级分支碰。
        let all_fail = vec![probe("http://10.211.218.56:3340/", ConnectOutcome::HostUnreachable, Some(true))];
        assert_eq!(
            diagnose_with_target_locality(&all_fail, true, "http://10.211.219.171:8080", Some(true)),
            Diagnosis::SuspectedLnp { failed_relays: vec!["http://10.211.218.56:3340/".to_string()] },
            "对照目标可达时，本地网段这件事不影响 relay 一侧的判据"
        );
    }

    // ── format_diagnosis_message：四种结论的文本必须互不相同，且各自包含可辨识关键词 ──

    #[test]
    fn diagnosis_messages_are_distinct_and_carry_the_right_signal() {
        let suspected = Diagnosis::SuspectedLnp { failed_relays: vec!["r1".to_string()] };
        let partial = Diagnosis::PartialFailure { failed_relays: vec!["r1".to_string()], total_relays: 2 };
        let real_issue =
            Diagnosis::RealNetworkIssue { failed_relays: vec!["r1".to_string()], public_target_label: "mgr".to_string() };
        let all_ok = Diagnosis::AllReachable;

        let msgs = [
            format_diagnosis_message(&suspected),
            format_diagnosis_message(&partial),
            format_diagnosis_message(&real_issue),
            format_diagnosis_message(&all_ok),
        ];
        // 四条两两不同——用一个去重集合的大小断言，比手写 6 个 `assert_ne!` 更不容易漏一对。
        let unique: std::collections::HashSet<&String> = msgs.iter().collect();
        assert_eq!(unique.len(), 4, "四种结论的消息文本应两两不同，实际: {msgs:?}");

        assert!(format_diagnosis_message(&suspected).contains("疑似"), "SuspectedLnp 的消息必须点名疑似 LNP");
        assert!(
            format_diagnosis_message(&suspected).contains("SKILL.md"),
            "SuspectedLnp 的消息必须给出下一步指引（指向 skill），不能只说疑似就完了"
        );
        assert!(format_diagnosis_message(&partial).contains("不下结论"), "PartialFailure 不应断言原因");
        assert!(format_diagnosis_message(&real_issue).contains("真实网络故障"), "RealNetworkIssue 必须明确说是真实网络问题");
    }

    // ── log_diagnosis：只验证四个分支各自不 panic（消息内容已经在上面测过）───────────

    #[test]
    fn log_diagnosis_does_not_panic_on_any_variant() {
        log_diagnosis(&Diagnosis::AllReachable);
        log_diagnosis(&Diagnosis::PartialFailure { failed_relays: vec!["r1".to_string()], total_relays: 2 });
        log_diagnosis(&Diagnosis::RealNetworkIssue {
            failed_relays: vec!["r1".to_string()],
            public_target_label: "mgr".to_string(),
        });
        log_diagnosis(&Diagnosis::SuspectedLnp { failed_relays: vec!["r1".to_string()] });
    }

    // ── Diagnosis 的序列化形状：`forge debug network --json` 直接吃它，形状变了消费方当场坏 ──

    /// 锁死**四个变体序列化出来都是对象、且都带 `kind`**（`AllReachable` 那个单元变体尤其
    /// 要看住：不加 `tag` 它会退化成裸字符串 `"AllReachable"`，消费方得先判 JSON 类型再分支）。
    /// 反证：去掉 `#[serde(tag = "kind")]` 会让这条红。
    #[test]
    fn diagnosis_serializes_as_tagged_objects_for_every_variant() {
        let cases = [
            Diagnosis::AllReachable,
            Diagnosis::PartialFailure { failed_relays: vec!["r1".to_string()], total_relays: 2 },
            Diagnosis::RealNetworkIssue { failed_relays: vec![], public_target_label: "mgr".to_string() },
            Diagnosis::SuspectedLnp { failed_relays: vec!["r1".to_string()] },
        ];
        for diagnosis in cases {
            let value = serde_json::to_value(&diagnosis).expect("Diagnosis 应该能序列化");
            let object = value.as_object().unwrap_or_else(|| panic!("每个变体都该序列化成对象，实际: {value}"));
            assert!(object.contains_key("kind"), "每个变体都该带 kind 字段，实际: {value}");
        }
    }
}
