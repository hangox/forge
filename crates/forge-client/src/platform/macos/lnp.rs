//! macOS 本地网络隐私（LNP / NECP）回退：**自检 + 按 forge 自己的身份把自己重拉一次**。
//!
//! # 要解决的是什么
//!
//! macOS 15 起，"访问局域网"是一项要用户点头的权限。**从终端里启动的程序，判定走的是那个
//! 终端自己的授权状态**，程序自己的记录不参与（`docs/design/35` F15）。于是终端没被授权时：
//! `forge run` 连 runner 的那一步被内核直接拒掉、合成 `EHOSTUNREACH(65)`（TCP 是在 `connect()`
//! 当场，UDP 要到发包才暴露——这个差别很要命，见下面「自检怎么做的」），
//! **而且不弹窗**——用户连"允许"的机会都没有，看到的只有一句"连接超时/无法路由"。
//!
//! 修法（`docs/design/40` 的丙方案）：**被拒时用 `responsibility_spawnattrs_setdisclaim`
//! 把整个 forge 重新拉起一次**。被 disclaim 的子进程不再挂在终端名下，而是按 **forge 自己**
//! 的身份接受 LNP 判定 ⇒ 系统会弹一个写着 `forge` 的授权框，用户点允许之后这条授权就长期
//! 归 forge 所有，跟当时用的是哪个终端无关。
//!
//! # 为什么自检必须排在最前面
//!
//! `cli/run.rs` 的顺序是**先 `submit_build`、后 `sync_reserve_ready`**——manager 走公网 HTTPS
//! 不受 LNP 管，被拦的是后面连 runner 那一段。**也就是说拦截必然发生在"job 已经提交、runner
//! 已经分配"之后**。如果等到那时候再重拉，等于**同一条命令提交两次构建**。
//! 所以自检放在任何业务请求之前：**提交只发生在"自检通过的那个进程"里**，父进程从头到尾不
//! 提交、不输出、不改 state ⇒ 双提交在结构上不可能发生。
//!
//! # 判别力：物理机 2×2 实测（2026-09-18，mac-host-01）
//!
//! **同一台物理机的两个上下文**（身份三项逐字核对过：hostname / en1 MAC / IOPlatformUUID），
//! 每格多次复跑。**「测哪个」这一列很重要**：只有标 `SUT` 的那行是**被测实现自己**
//! （`FORGE_LNP_DEBUG=1` 的读数），其余是 reviewer 的**等价复刻**（Python），
//! 不标的话下一个人会以为整张表都是本代码读出来的。
//!
//! ```text
//! 行      操作                              未授权        已授权         测哪个
//! P       TCP4 connect 127.0.0.1（正对照）   EINPROGRESS   EINPROGRESS    复刻
//! GW      TCP4 connect 默认网关              65            EINPROGRESS    复刻  ← 本代码用的就是它
//! D       TCP4 connect 一个无邻居的 IPv4     65            EINPROGRESS    复刻
//! E1      UDP4 connect                      rc=0          rc=0           复刻
//! E2      UDP4 connect + send 0 字节         32 EPIPE      rc=0           复刻
//! M       UDP4 组播 224.0.0.251 + send       32 EPIPE      rc=0           复刻  ← 兜底那条
//! A/B1    UDP6 connect fe80::x               rc=0          rc=0           复刻
//! B       UDP6 connect + send 0 字节         65            rc=0           复刻
//! C       TCP6 connect fe80::x               65            EINPROGRESS    复刻
//! ─────── 被测实现本体（VM lnp42-final，改动前那版 fe80 构造的真实 forge 二进制）───────
//! SUT     自检整体                           Denied        Allowed        SUT
//! ```
//!
//! **三条能从这张表读出来的事**：
//! 1. **`connect` 类只对 TCP 有判别力**：UDP `connect` 两列都是 `rc=0`（A/E1），
//!    要 `send` 才暴露（B/E2/M）。第一版自检用 UDP `connect` ⇒ 恒判"允许" ⇒ 整条回退没触发过。
//! 2. **TCP 自检可以代理 UDP/QUIC 的权限判定**：TCP（GW/D/C）与 UDP send（B/E2/M）
//!    在权限维度上**同向两态**。这是"TCP 结论适不适用于 iroh 的 UDP/QUIC"这条边界第一次有数据。
//!    ⚠️ **边界仍在**：`send` 成功只说明包发出去了，**不等于到 runner 那条路真的通**——
//!    那是可达性，不是权限，两回事。
//! 3. **`EPIPE` 不是 LNP 独有的**：IPv4 UDP 无路由时也可能给 EPIPE ⇒ 组播兜底那格必须配
//!    "确认有路由"的正对照（本代码的 UDP `connect` 正对照就是干这个的）。
//!
//! # 为什么目标是默认网关（**不是"必须"，是"更省心"**）
//!
//! 现在的目标是**默认网关**（`/sbin/route -n get default`）：一个 IPv4 on-link 的真实邻居。
//! 判定前两道正对照：**回环**（不受 LNP 管，它异常 ⇒ 探针本身坏了）与**可达性**
//! （UDP `connect` 只查路由、不评估策略；它都失败 ⇒ 这个目标压根没路由，后面的 65 读不成"被拦"）。
//!
//! 🔴 **这一段曾经写着一个因果，已被推翻，保留更正记录而不是删掉**：
//! 原文说「给 `fe80::/64` **随机化主机位**，随机地址不在邻居表里 ⇒ 物理机上同步返回 65
//! ⇒ 自检恒判"被拒"、点了「允许」也翻不过来」。**受控对照里复现不出来**：
//! 同一脚本同一轮，把「保留接口 IID 前两组」与「完整 8 字节随机」（= 当时本代码的写法）
//! 两族地址在两个上下文里各测 3 次，**每一列内部两族读数完全一致**
//!（未授权都是 65，已授权都是 `EINPROGRESS`）。
//!
//! ⇒ **唯一的决定性变量是【授权上下文】，地址构造在这轮受控对照里没有区分力。**
//!
//! ⚠️ **教训只有一条，不要写成"两种错法"**：**只测了一个上下文就下结论**。
//! （reviewer 特意提醒：写成"构造错 / 只测一个上下文"这种二分会让人以为"构造对了就没事"
//! ——而他自己那次正是**构造是对的、只测了一个上下文，照样错**。）
//! 我当初把别人的一次报告直接当成实测写进了这份注释：注释会被长期引用，**一旦写成因果，
//! 下一个人就不会再去查**。宁可写"我观察到 X"。
//!
//! ⇒ 因此**不要把"换成网关"读成"fe80 构造有 bug"**。换它的真实理由是：
//! **IPv4 on-link 少一层地址族的坑、判据更好解释**（工程取舍，不是修缺陷）。
//!
//! ⚠️ **上一轮那组"两族构造给出不同读数"的数据不可复现，已刻意不收进上面那张表**，
//! 免得污染它的可信度。
//!
//! ⚠️ **我自己没有跑过上表里的任何一格**：我被限制不得在宿主机上做会触发权限判定的操作。
//! 表里 `复刻` 那些行来自 reviewer，`SUT` 那行来自 team-lead 在 VM 上的实测。
//!
//! # 自检怎么做的（🔴 第一版是错的，2026-09-18 真机复现后改的）
//!
//! **第一版用 UDP `connect()`，它读不出被拒——这条回退因此一次都没触发过**
//! （证据是上面那张表的 A/E1 两行：未授权列也是 `rc=0`）。
//!
//! 现在的做法：**非阻塞 TCP `connect` 打默认网关**。被拒 ⇒ 当场 `EHOSTUNREACH(65)`；
//! 没被拒 ⇒ `EINPROGRESS`。这正是 forge 真实失败那一步的形态
//! （`tcp connect error: ... os error 65`）。一个网关都找不到才退回 mDNS 组播
//! （UDP + `send`，**必须先设 `SO_NOSIGPIPE`**，否则被拒时 SIGPIPE 直接打死进程）。
//! **不依赖 runner 地址**——那要等 manager 分配才知道，而那时已经提交过了（见上）。
//!
//! ⚠️ **诚实边界**：第一版注释写的是"一个包都不发"。改成 TCP 之后，**没被拒时会有一个
//! SYN 发往网关的 discard 端口（9）**，随即关闭、不重试。"不产生任何业务请求"仍然成立，
//! "零流量"不再成立。
//!
//! ⚠️ **为什么第一版能一路过关**：它坏掉时返回的是"允许"——**恰好是让流程继续往下走的那个
//! 答案**，所以本地冒烟、单测、连真机第一轮都看不出来（§91：坏探针专出讨喜答案）。
//! 现在代码里带了**回环正对照**：正对照不正常时一律判"不确定"，不继续信那个读数。
//!
//! # 为什么不复用 `network::diagnostics`
//!
//! 仓库里已经有一套 LNP 诊断（`forge debug network` 走的那条，`network/diagnostics.rs`），
//! 但它**不能**用在这里：它要先问 manager 要 `device_network_parameters`（拿 relay 列表）
//! 才有探测目标 ⇒ **它本身就是一次业务请求**，而自检必须排在任何请求之前（见上一段）。
//! 两者的分工：那套是"已经失败了，替用户归因"；这套是"还没开始，先问自己有没有权限"。
//!
//! # 三条实现约束（都来自真机实测，改这个文件前先读）
//!
//! 1. **重拉必须用真身路径**：`std::env::current_exe()` 在 macOS 上返回的是**软链**
//!    （`~/.local/bin/forge`），而软链下用户点"允许"之后，系统写出来的那条记录 `Path` 是
//!    **空串**、授权直接无效（验收文档 E2 格）。所以这里显式 `std::fs::canonicalize`。
//! 2. **回退进程必须长驻**：短命进程反复重拉**不弹窗**（FB16131937）。所以被拉起的子进程
//!    自己会带着重试窗口等下去（见 [`wait_until_allowed`]），而不是失败就退。
//! 3. **弹窗比请求它的进程活得久**：用户可能过很久才点"允许"。所以等待窗口不能只有几秒。
//!
//! # 🔴 本地 `cargo build` 出来的产物验不了这套机制（2026-09-18 真机踩过一次）
//!
//! `build.rs` 会把 `macos/Info.plist` 嵌进产物，但 **`cargo build` 打的是 linker 自动 ad-hoc
//! 签名，它既不绑定那个 plist、也不采用里面的 `CFBundleIdentifier`**：
//!
//! ```text
//! cargo build 产物：           Identifier=forge-<每次重编都变的 hash>   Info.plist=not bound
//! 照 CI 重签之后（见下）：      Identifier=io.github.hangox.forge-client      Info.plist entries=3
//! ```
//!
//! **后果不是"签名不好看"**：真机实测（`lnp39-manual`）里，未绑定身份的那份**弹窗照弹、用户
//! 点了允许、记录也建出来了，但那条记录的 `Path` 是空串 ⇒ 授权不生效，仍然 65**——
//! 与验收文档 E2 格同一个失效形态，而且**"装对了"和"装错了"在弹窗那一刻完全同形**。
//! 换成下面这条命令重签之后，同一份代码在同一台机器上：`Path` 是完整真身路径、连通成功。
//!
//! ```bash
//! codesign -s - --identifier io.github.hangox.forge-client \
//!   -r='designated => identifier "io.github.hangox.forge-client"' --force <二进制>
//! codesign -dv --verbose=2 <二进制>   # 必须看到 Identifier=io.github.hangox.forge-client 与 Info.plist entries=
//! ```
//!
//! ⇒ **拿本地构建去验这套机制之前，先重签**（CI 的 `build-client-macos` 本来就做了这一步，
//! 生产路径不受影响）。⚠️ 顺带：ad-hoc 身份下记录的键含二进制内容，**重编一次身份就变**，
//! 所以本地构建也验不了"授权跨升级还在不在"。
//!
//! # 已知没做的（本轮刻意留白，不要当成漏了）
//!
//! - **TODO(lnp-attach)**：提交之后才撞上权限变化（例如用户跑到一半把授权关了）时的
//!   `forge attach <jobId>` 降级路径。此刻重拉必然产生第二个 job，所以现在**宁可不做**：
//!   那种情况仍然是今天的行为（报错退出）。
//! - ~~`TODO(lnp-stable-path)`~~ **已不成立，本分支上已经做完了**（2026-09-18 核实）：
//!   安装器落到 `~/.local/lib/forge/forge`（`install-core.sh` 里的 `live`），自更新走
//!   `Layout::live_binary()` / `staging_binary()` —— **路径里不带版本号**。
//!   ⇒ 本文件 `canonicalize(current_exe())` 拿到的就是那条稳定真身路径，授权跨升级存活。
//!   ⚠️ 但**手工把二进制丢进一个带版本号的目录再跑**（真机验收时就是这么装的），记录仍然会
//!   落在那个临时路径上 —— 那是装法的问题，不是这条路径逻辑的问题。
//! - **TODO(lnp-copy)**：下面那句给用户看的话是**占位文案，不是最终文案**。系统**没有任何
//!   API 能查"我现在是未决定还是已被拒绝"**（TN3179 记的 FB8711182），而这两种状态下的表现
//!   不一样（已拒绝时重拉**不会**弹窗），最终文案要等那一格实验有结论再收窄。
//! - **TODO(lnp-test)**：「自检期间零业务请求」这条要用测试钉住（判据：把自检改成顺手发一个
//!   请求，那条测试必须当场红），本轮先跑通功能。

use std::ffi::{CString, OsString};
use std::os::unix::ffi::OsStrExt;
use std::time::{Duration, Instant};

/// 递归守卫。父进程把它塞进子进程的环境；子进程看到它就**不再重拉**，改为长驻等待授权。
///
/// 值取父进程的版本串：万一重拉期间 `forge update` 把 live 换掉了，子进程会是另一个版本，
/// 这时打印一行提示（不致命）——比"两个版本静默混用"强。
const MARKER_ENV: &str = "FORGE_LNP_DISCLAIMED";

/// 子进程等授权的窗口。**用户要有时间看见弹窗并点下去**（约束 3）。
/// 目前这个值没有实测依据（只有"自动点击器约 1 秒"这一个数据点），先给一个人能反应过来的值。
const DEFAULT_WAIT_SECS: u64 = 120;

/// 验收用开关（**只给 QA 在虚拟机里用**，不写进任何用户文档）：
/// - `FORGE_LNP_DEBUG=1` —— 把自检的**每一步判定**原样打到 stderr（回环正对照、枚举到几张
///   网卡、每张网卡各自的结论、最终结论、以及本进程是父还是子）。
///   🔴 **它的价值已经被实测证明过**：2026-09-18 排查"真机上自检没检出被拒"时，光看现象
///   分不清三件事——**根本没走到自检**、**走到了但读数不对**、还是**判对了但重拉没起来**；
///   加上这几行之后一次运行就锁定了范围（真因其实是 VM 与宿主之间的网络桥接掉线，
///   跟自检无关）。⇒ **不要因为"日志噪音"把它删掉**：它默认不输出，只有显式设了才打印。
/// - `FORGE_LNP_FORCE_DENIED=1` —— 把自检结果强行当成"被拒"。用来**确定性地**走通重拉那条路，
///   不必真的去找一台没授权的机器。⚠️ 它只作用在**父进程那一次判定**上：子进程仍然做真实自检，
///   否则验收验的就不是真实行为了。
/// - `FORGE_LNP_WAIT_SECS=<秒>` —— 覆盖等待窗口，验收时不想等满两分钟。
///
/// 🔴 **为什么需要前者**：这条回退路径在没有它的时候，只有"恰好碰上一台终端没授权的机器"
/// 才会被执行到——而一条从没被执行过的路径，它的第一次执行会发生在用户那里（§㊻）。
fn wait_timeout() -> Duration {
    let secs = std::env::var("FORGE_LNP_WAIT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_WAIT_SECS);
    Duration::from_secs(secs)
}

fn forced_denied() -> bool {
    matches!(std::env::var("FORGE_LNP_FORCE_DENIED").as_deref(), Ok("1"))
}

/// "此刻是不是被拒"。**验收开关必须在每一处判定点都生效**，不能只挡入口——
/// 否则等待循环里的重探会立刻把结果翻成"允许"，QA 看到的是一条"拿到授权了"的假成功
/// （这个坑在本地冒烟时真的踩到过一次）。
fn denied_now() -> bool {
    denied_now_with(default_gateway_v4())
}

/// 同上，但**网关地址由调用方给**——等待循环里复用同一个，避免每 2 秒起一次 `route`。
fn denied_now_with(gateway: Option<libc::sockaddr_in>) -> bool {
    if forced_denied() {
        return true;
    }
    let dbg = std::env::var_os("FORGE_LNP_DEBUG").is_some();
    let out = decide(
        loopback_control_is_sane(),
        gateway,
        udp_connect_ok_v4,
        tcp_connect_verdict_v4,
        dbg,
    );
    record_verdict(out);
    out == Probe::Denied
}
/// 等待期间每隔多久重探一次。
const WAIT_INTERVAL: Duration = Duration::from_secs(2);

/// 本次运行里自检给出过什么结论——给**错误提示**用的。
///
/// 🔴 **为什么要留这个状态**：`EHOSTUNREACH(65)` 有两种完全不同的来源——**被 LNP 拦**，
/// 和**目标真的不可达**（对端没起、不同网段、VPN / 虚拟机桥接掉线）。两者的 errno 一模一样，
/// 而我们这套东西**天然知道**是哪一种：自检刚刚说过"有权限"却仍然 65 ⇒ **多半不是权限问题**。
/// 不把这件事说出来的话，用户会被引导去翻系统设置——2026-09-18 真机排查时，**三个人**
/// （用户、team-lead、我）都先往权限方向查了半天，真因是虚拟机网络桥接掉线。
static LAST_VERDICT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(V_NOT_RUN);
const V_NOT_RUN: u8 = 0;
const V_ALLOWED: u8 = 1;
const V_DENIED: u8 = 2;
const V_UNKNOWN: u8 = 3;

fn record_verdict(p: Probe) {
    let v = match p {
        Probe::Allowed => V_ALLOWED,
        Probe::Denied => V_DENIED,
        Probe::Unknown => V_UNKNOWN,
    };
    LAST_VERDICT.store(v, std::sync::atomic::Ordering::Relaxed);
}

/// 给 `cli::report_infra_failure` 用：这次失败要不要补一句话、补哪一句。
///
/// ⚠️ **M-2（reviewer 2026-09-18）：只有 `forge run` 跑过自检**，所以别的命令（`pull`/`logs`/
/// `attach`…）撞上 65 时这里恒为 `None`、不会有提示。**这是有意的**：没跑过自检就没有依据，
/// 替它猜一个方向正是这次要修的病。要让别的命令也有提示，得先让它们也做自检——而自检一旦
/// 判"被拒"就要重拉，那是**改变那些命令的进程模型**，不是加一句文案，**不在本次范围**。
/// `TODO(lnp-hint-other-commands)`
///
/// 只在**自检说过"有权限"**且**错误里带 `os error 65`** 时才说话——其余一律 `None`
/// （包括自检没跑过、结论是"不确定"）：**没把握就不说**，说错方向比不说更坏（§㉞）。
pub fn hint_for_failure(err_text: &str) -> Option<&'static str> {
    hint_for(
        LAST_VERDICT.load(std::sync::atomic::Ordering::Relaxed),
        err_text,
    )
}

/// 判据全在这个纯函数里，便于测试。
fn hint_for(verdict: u8, err_text: &str) -> Option<&'static str> {
    // 🔴 M-1（reviewer 2026-09-18）：只匹配 `os error 65` 会把**远端转述**的 65 也算进来
    //（例如 runner 侧失败的文本被 manager 原样带回来）——那时本机的自检结论与它毫无关系，
    // 提示会给出**方向错误**的归因。所以再要求文本里出现"这是本机发起的一次连接"的痕迹。
    // ⚠️ 这是字符串判据，不够硬（§110）：真正的结构化做法是沿 `err.chain()` 找
    // `io::Error::raw_os_error() == 65`，但这条错误链经 reqwest/hyper 包装之后能不能 downcast
    // 到 `io::Error` **我没有验过**，没验过的事不能写进判据。⇒ 先用字符串 + 收窄，
    // 失败方向是"少说"而不是"说错"。`TODO(lnp-hint-structural)`
    let is_local_connect_failure = err_text.contains("os error 65") && err_text.contains("connect");
    if !is_local_connect_failure {
        return None;
    }
    if verdict == V_ALLOWED {
        Some(
            "本次运行前的自检显示：本机【已有】macOS「本地网络」权限。\n  \
             ⇒ 所以这条 `No route to host` 多半不是权限问题，不用去改 系统设置 → 隐私与安全性 → 本地网络。\n  \
             先查目标是不是真的够得到：对端服务在不在、是不是同一网段、VPN / 虚拟机网络桥接有没有掉线。\n  \
             ⚠️ 如果目标是另一台 macOS，**它自己的「本地网络」权限**也会拦它——那一侧的权限本机看不到。",
        )
    } else {
        None
    }
}

/// 自检结果。**"不确定"必须与"被拒"分开**——没有链路本地地址的机器（比如全靠隧道）
/// 本来就探不出结论，那种情况下**不该**把用户重拉一遍。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Probe {
    Allowed,
    Denied,
    Unknown,
}

/// `forge run` 最开头调用。
///
/// - 父进程（没有 marker）：自检通过/不确定 ⇒ 直接返回，后面照常走；被拒 ⇒ 重拉自己，
///   **等子进程结束后直接 `exit`，不会返回**。
/// - 子进程（有 marker）：不再重拉，改成长驻等授权；拿到授权就返回、继续跑这次构建。
pub fn ensure_local_network_access_or_respawn() {
    if std::env::var_os("FORGE_LNP_DEBUG").is_some() {
        eprintln!(
            "[lnp] 入口：pid={} marker={:?} forced_denied={}",
            std::process::id(),
            std::env::var_os(MARKER_ENV),
            forced_denied()
        );
    }
    if let Some(parent_version) = std::env::var_os(MARKER_ENV) {
        child_wait_for_grant(parent_version);
        return;
    }

    if forced_denied() {
        // 验收开关：不碰真实判定，直接走重拉那条路（子进程那边仍然做真实自检）。
        respawn_disclaimed_and_exit();
        return;
    }
    match probe_local_network() {
        // 绝大多数用户走这条：多出来的成本就是几个 syscall。
        Probe::Allowed | Probe::Unknown => (),
        Probe::Denied => respawn_disclaimed_and_exit(),
    }
}

// ── 子进程：长驻等授权 ────────────────────────────────────────────────────────

fn child_wait_for_grant(parent_version: OsString) {
    let mine = env!("FORGE_VERSION");
    if parent_version.as_os_str() != std::ffi::OsStr::new(mine) {
        // 重拉期间 live 被 `forge update` 换掉了。不致命，但要说出来——否则"父子不同版本"
        // 会变成一个没人看得见的差异。
        eprintln!(
            "⚠ 重新启动前后的 forge 版本不一致（{} → {mine}），多半是刚好在升级；如遇异常请重跑一次",
            parent_version.to_string_lossy()
        );
    }

    // 验收开关同样作用在子进程这一侧：QA 要能模拟"重拉之后仍然拿不到权限"（例如用户以前
    // 点过"不允许"）。真实链路里父进程 spawn 时会把这个变量摘掉，所以不影响正常行为。
    if !denied_now() {
        return;
    }
    wait_until_allowed();
}

fn wait_until_allowed() {
    // TODO(lnp-copy)：占位文案，**不是最终文案**。系统查不出"未决定 vs 已拒绝"，所以这里
    // 两种可能都得说；等那一格实验有结论再收窄。
    eprintln!("⏳ 需要「本地网络」权限才能连到构建机。");
    eprintln!("   · 如果屏幕上弹出了询问框，请点「允许」；");
    eprintln!(
        "   · 如果没有弹窗，多半是这台机器以前拒绝过：打开 系统设置 → 隐私与安全性 → 本地网络，把 forge 打开。"
    );

    let timeout = wait_timeout();
    let deadline = Instant::now() + timeout;
    // 网关地址在这段等待里不会变，**把它解析一次就够**——否则每 2 秒 spawn 一次
    // `/sbin/route`，120 秒窗口约 60 次（reviewer-lnp 2026-09-18 指出；开销小，但没必要）。
    let gateway = default_gateway_v4();
    while Instant::now() < deadline {
        std::thread::sleep(WAIT_INTERVAL);
        if !denied_now_with(gateway) {
            eprintln!("✓ 已获得本地网络权限，继续。");
            return;
        }
    }
    eprintln!(
        "✕ 等了 {} 秒仍然没有拿到本地网络权限，本次没有提交任何构建。",
        timeout.as_secs()
    );
    eprintln!("   授权之后重新跑一次即可（系统设置 → 隐私与安全性 → 本地网络）。");
    // 这里**必须**在提交之前结束：等不到授权就往下走，只会在同步阶段再失败一次，
    // 而那时 job 已经建出来了。
    std::process::exit(1);
}

// ── 自检 ─────────────────────────────────────────────────────────────────────

/// 对本机每一个"广播型网卡"的 IPv6 链路本地地址各试一次**非阻塞 TCP `connect`**。
///
/// 判定（逐条都有实测支撑，见模块头那张表）：
/// - `EHOSTUNREACH(65)` ⇒ **被拒**（LNP 当场拒绝，不发任何包）
/// - `EINPROGRESS` / `rc=0` ⇒ **允许**（内核收下了这次连接）
/// - 其它 errno ⇒ 这条地址给不出结论
///
/// 🔴 **先跑回环正对照**：回环不受 LNP 管，它要是也不正常，说明探针本身坏了 ⇒ 一律判
/// `Unknown`、**不重拉**。缺了这一条，探针坏掉时给出的会是"允许"——那正是让流程继续往下走
/// 的那个答案，没有任何东西会提醒你（第一版就是这么过关的）。
fn probe_local_network() -> Probe {
    let dbg = std::env::var_os("FORGE_LNP_DEBUG").is_some();
    let out = decide(
        loopback_control_is_sane(),
        default_gateway_v4(),
        udp_connect_ok_v4,
        tcp_connect_verdict_v4,
        dbg,
    );
    record_verdict(out);
    out
}

/// 🔴 **判定逻辑本体，四个输入全部可注入 —— 这样测试测的是它，而不是一个替身。**
///
/// 上一版的测试（`unroutable_target_is_not_reported_as_denied`）**根本没调用本函数**：
/// 它对同一个地址调了两次 `udp_connect_ok_v4`、断言第二次为假，而那是个无状态系统调用
/// ⇒ 断言结构性恒真；把这里的判定顺序对调，那条测试照样绿。**净效果是这套正对照零覆盖。**
/// （reviewer-lnp 2026-09-18 指出；§㊸：一个"永远返回 Allowed"的实现能通过当时的全部测试。）
///
/// 顺序即判据，三道关一道都不能少：
/// 1. **回环正对照**不正常 ⇒ 探针本身不可信 ⇒ `Unknown`（**不重拉**）。
/// 2. **拿不到默认网关** ⇒ 没有可判定的目标 ⇒ `Unknown`。
/// 3. **可达性正对照**（UDP connect 只查路由、不评估策略）不成立 ⇒ 这个目标压根没路由，
///    后面那个 65 读不成"被权限拦" ⇒ `Unknown`。
///
/// 三道都过，才轮到 TCP 的三态判定。
fn decide(
    loopback_sane: bool,
    gateway: Option<libc::sockaddr_in>,
    routable: impl Fn(&libc::sockaddr_in) -> bool,
    verdict: impl Fn(&libc::sockaddr_in) -> Probe,
    dbg: bool,
) -> Probe {
    if dbg {
        eprintln!(
            "[lnp] 回环正对照 = {}",
            if loopback_sane {
                "正常"
            } else {
                "异常 ⇒ 整体判不确定"
            }
        );
    }
    if !loopback_sane {
        return Probe::Unknown;
    }

    let Some(gw) = gateway else {
        if dbg {
            eprintln!("[lnp] 拿不到默认网关 ⇒ 不确定（不重拉）");
        }
        return Probe::Unknown;
    };
    if dbg {
        eprintln!("[lnp] 目标 = 默认网关 {}", fmt_v4(&gw));
    }

    if !routable(&gw) {
        if dbg {
            eprintln!("[lnp] 可达性正对照失败（这个目标没有路由）⇒ 不确定（不重拉）");
        }
        return Probe::Unknown;
    }
    if dbg {
        eprintln!("[lnp] 可达性正对照 = 有路由");
    }

    let out = verdict(&gw);
    if dbg {
        eprintln!("[lnp] 网关 TCP4 ⇒ {out:?}");
        eprintln!("[lnp] 结论 = {out:?}");
    }
    out
}

/// 默认网关的 IPv4 地址（端口固定 9 = discard）。
///
/// 用 `/sbin/route -n get default` 而不是自己解析 `sysctl(NET_RT_DUMP)`：后者要手写
/// `rt_msghdr` + sockaddr 数组的 unsafe 解析，出错方式安静且难查；而这条命令是只读的、
/// 输出格式几十年没变，**拿不到就退回"不确定"**（不重拉），失败方向是安全的。
fn default_gateway_v4() -> Option<libc::sockaddr_in> {
    let out = std::process::Command::new("/sbin/route")
        .args(["-n", "get", "default"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let gw = parse_route_gateway(&String::from_utf8_lossy(&out.stdout))?;
    let ip: std::net::Ipv4Addr = gw.parse().ok()?;
    // SAFETY: 只写不读未初始化字段。
    let mut a: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    a.sin_family = libc::AF_INET as libc::sa_family_t;
    a.sin_port = 9u16.to_be();
    a.sin_addr.s_addr = u32::from(ip).to_be();
    Some(a)
}

/// 从 `route -n get default` 的输出里抠出网关地址。**纯函数，可单测**。
///
/// ⚠️ 只接受点分十进制的 IPv4——`route` 在没有默认路由时不打这一行，拿不到就返回 `None`
/// （上层退回"不确定"、不重拉）。
fn parse_route_gateway(text: &str) -> Option<String> {
    let gw = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("gateway:"))?
        .trim();
    // 形如 `link#12`（网关是链路而非地址）、或 IPv6 带 `%iface` 的，这里一律不处理。
    let ok = gw.split('.').count() == 4
        && gw
            .split('.')
            .all(|seg| !seg.is_empty() && seg.chars().all(|c| c.is_ascii_digit()));
    ok.then(|| gw.to_string())
}

fn fmt_v4(a: &libc::sockaddr_in) -> String {
    let o = u32::from_be(a.sin_addr.s_addr).to_be_bytes();
    format!("{}.{}.{}.{}", o[0], o[1], o[2], o[3])
}

/// 可达性正对照：UDP `connect` 只做路由查找、**不评估 LNP 策略**。
/// 成功 ⇒ 这个目标有路由；失败 ⇒ 连路由都没有，这时的 TCP 65 读不成"被权限拦"。
fn udp_connect_ok_v4(addr: &libc::sockaddr_in) -> bool {
    // SAFETY: 参数合法，fd 当场关闭。
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
        if fd < 0 {
            return false;
        }
        let rc = libc::connect(
            fd,
            addr as *const libc::sockaddr_in as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        );
        libc::close(fd);
        rc == 0
    }
}

/// 非阻塞 TCP connect 到一个 **IPv4 真实邻居**，把 errno 翻成三态。
fn tcp_connect_verdict_v4(addr: &libc::sockaddr_in) -> Probe {
    // SAFETY: 参数合法，fd 当场关闭。
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0);
        if fd < 0 {
            return Probe::Unknown;
        }
        set_nonblocking(fd);
        let rc = libc::connect(
            fd,
            addr as *const libc::sockaddr_in as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        );
        let err = *libc::__error();
        libc::close(fd);
        if rc == 0 || err == libc::EINPROGRESS || err == libc::ECONNREFUSED {
            // ECONNREFUSED = 包真的发出去了、对方拒了 ⇒ 没被策略拦
            Probe::Allowed
        } else if err == libc::EHOSTUNREACH {
            Probe::Denied
        } else {
            Probe::Unknown
        }
    }
}

/// 正对照：回环上的非阻塞 TCP connect **必须**给出 `EINPROGRESS` / `rc=0` / `ECONNREFUSED`。
/// 给出别的（尤其是 65）就说明这个探针在这台机器上没有判别力。
fn loopback_control_is_sane() -> bool {
    // SAFETY: 参数合法，fd 在函数内关闭。
    unsafe {
        let mut a: libc::sockaddr_in = std::mem::zeroed();
        a.sin_family = libc::AF_INET as libc::sa_family_t;
        a.sin_port = 9u16.to_be();
        a.sin_addr.s_addr = u32::from_be_bytes([127, 0, 0, 1]).to_be();
        let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0);
        if fd < 0 {
            return false;
        }
        set_nonblocking(fd);
        let rc = libc::connect(
            fd,
            &a as *const libc::sockaddr_in as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        );
        let err = *libc::__error();
        libc::close(fd);
        rc == 0 || err == libc::EINPROGRESS || err == libc::ECONNREFUSED
    }
}

fn set_nonblocking(fd: libc::c_int) {
    // SAFETY: fd 有效；失败不致命（最坏是 connect 变阻塞，被拒时仍然立刻返回）。
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL, 0);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

// ── 重拉 ─────────────────────────────────────────────────────────────────────

/// 被 disclaim 拉起的那个子进程的 pid —— 只给信号处理器用。
static CHILD_PID: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// 信号处理器：把信号原样转给子进程。
///
/// **异步信号安全**：只调 `kill(2)` 和一次原子读，不分配、不加锁、不打印。
extern "C" fn forward_to_child(sig: libc::c_int) {
    let pid = CHILD_PID.load(std::sync::atomic::Ordering::SeqCst);
    if pid > 0 {
        // SAFETY: 只发信号；失败（子进程已退出）无害，忽略返回值。
        unsafe {
            libc::kill(pid, sig);
        }
    }
}

/// 私有符号。**没有公开头文件**，所以运行时 `dlsym` 取；取不到就降级（见下）。
type SetDisclaim = unsafe extern "C" fn(*mut libc::posix_spawnattr_t, libc::c_int) -> libc::c_int;

fn lookup_setdisclaim() -> Option<SetDisclaim> {
    let name = CString::new("responsibility_spawnattrs_setdisclaim").ok()?;
    // SAFETY: RTLD_DEFAULT 查本进程已加载的符号；拿到的函数指针签名与 libSystem 里一致。
    let sym = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
    if sym.is_null() {
        None
    } else {
        Some(unsafe { std::mem::transmute::<*mut libc::c_void, SetDisclaim>(sym) })
    }
}

/// 按 forge 自己的身份把自己重拉一遍，等它结束，然后用**它的**退出码退出。
///
/// 父进程在这里退化成一个薄监督：**不提交、不输出、不改 state**。
/// 不新建进程组 ⇒ Ctrl+C 会同时打到父子两个；父进程对信号不做任何处理（否则会变成两份取消），
/// 只是等 `waitpid` 回来把退出码原样传出去。
///
/// 🔴 **返回 = 降级**：任何一步没成功（私有符号没了、路径解析不了、spawn 失败……）都**直接
/// 返回**，让本进程照常把这条命令跑完——那时用户看到的就是今天的行为（同步阶段失败）。
/// **绝不能因为回退机制本身出问题就让 forge 起不来。** 成功路径不返回（在 `exit` 里结束）。
fn respawn_disclaimed_and_exit() {
    let Some(setdisclaim) = lookup_setdisclaim() else {
        eprintln!(
            "⚠ 本机取不到 macOS 的 responsibility_spawnattrs_setdisclaim，跳过本地网络权限回退"
        );
        return;
    };

    // 🔴 约束 1：必须是 canonicalize 之后的真身。软链下拿到的授权记录 `Path` 为空、授权无效。
    let exe = match std::env::current_exe().and_then(std::fs::canonicalize) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("⚠ 解析 forge 自身路径失败（{err}），跳过本地网络权限回退");
            return;
        }
    };
    let Ok(exe_c) = CString::new(exe.as_os_str().as_bytes()) else {
        return;
    };

    // argv 原样传（含 argv[0]），子进程跑的就是同一条命令。
    let mut argv_owned: Vec<CString> = Vec::new();
    for a in std::env::args_os() {
        match CString::new(a.as_bytes()) {
            Ok(c) => argv_owned.push(c),
            Err(_) => return,
        }
    }
    let mut argv: Vec<*mut libc::c_char> =
        argv_owned.iter().map(|c| c.as_ptr() as *mut _).collect();
    argv.push(std::ptr::null_mut());

    // envp = 当前环境 + marker（递归守卫）。
    let mut env_owned: Vec<CString> = Vec::new();
    for (k, v) in std::env::vars_os() {
        // marker 由下面统一加；FORCE_DENIED 是父进程那一次判定用的验收开关，
        // **不能传给子进程**——传下去就等于子进程也不做真实自检了。
        if k == MARKER_ENV || k == "FORGE_LNP_FORCE_DENIED" {
            continue;
        }
        let mut kv = k.as_bytes().to_vec();
        kv.push(b'=');
        kv.extend_from_slice(v.as_bytes());
        if let Ok(c) = CString::new(kv) {
            env_owned.push(c);
        }
    }
    match CString::new(format!("{MARKER_ENV}={}", env!("FORGE_VERSION"))) {
        Ok(c) => env_owned.push(c),
        Err(_) => return,
    }
    let mut envp: Vec<*mut libc::c_char> = env_owned.iter().map(|c| c.as_ptr() as *mut _).collect();
    envp.push(std::ptr::null_mut());

    // SAFETY: 标准的 posix_spawn 调用序列；argv/envp/attr 都在本函数栈上活到 spawn 返回之后。
    let pid = unsafe {
        let mut attr: libc::posix_spawnattr_t = std::mem::zeroed();
        if libc::posix_spawnattr_init(&mut attr) != 0 {
            eprintln!("⚠ posix_spawnattr_init 失败，跳过本地网络权限回退");
            return;
        }
        // 这一句是整件事的关键：让子进程**脱离**"终端负责"那条链，按自己的签名身份受判定。
        let rc = setdisclaim(&mut attr, 1);
        if rc != 0 {
            libc::posix_spawnattr_destroy(&mut attr);
            eprintln!("⚠ setdisclaim 返回 {rc}，跳过本地网络权限回退");
            return;
        }
        let mut pid: libc::pid_t = 0;
        // file_actions = NULL ⇒ stdin/stdout/stderr 原样继承（机器面 NDJSON 直通，父进程一个字都不写）。
        let rc = libc::posix_spawn(
            &mut pid,
            exe_c.as_ptr(),
            std::ptr::null(),
            &attr,
            argv.as_ptr(),
            envp.as_ptr(),
        );
        libc::posix_spawnattr_destroy(&mut attr);
        if rc != 0 {
            eprintln!("⚠ 重新启动 forge 失败（posix_spawn={rc}），跳过本地网络权限回退");
            return;
        }
        pid
    };

    // 到这里子进程已经接手了整条命令：父进程只等它、只传它的退出码。
    //
    // 🔴 **只杀父进程时不能留下幽灵构建**（reviewer-lnp 2026-09-18 的 A3）：
    // Ctrl+C 没问题——父子同进程组，信号同时到；但**单独**给父进程发信号（`kill <父pid>`、
    // 或被某个进程管理器挑着终止）时，子进程收不到，会**把整场构建默默跑完**。
    // 所以父进程把 SIGTERM/SIGHUP 转发给子进程再继续 `waitpid`。
    // ⚠️ **不碰 SIGINT**：它本来就由进程组投递给两边，再装一个处理器只会改变现有语义
    //（而 Ctrl+C 的行为是真机验过的）。
    CHILD_PID.store(pid, std::sync::atomic::Ordering::SeqCst);
    // SAFETY: 处理器只做 `kill(2)`（异步信号安全），不碰分配器、不碰锁。
    unsafe {
        libc::signal(libc::SIGTERM, forward_to_child as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, forward_to_child as *const () as libc::sighandler_t);
    }

    let mut status: libc::c_int = 0;
    // 转发信号会把 `waitpid` 打断成 EINTR —— 那不是失败，继续等。
    let rc = loop {
        // SAFETY: pid 来自上面的 spawn。
        let rc = unsafe { libc::waitpid(pid, &mut status, 0) };
        if rc >= 0 {
            break rc;
        }
        // SAFETY: 读 errno。
        if unsafe { *libc::__error() } != libc::EINTR {
            break rc;
        }
    };
    if rc < 0 {
        std::process::exit(1);
    }
    if libc::WIFEXITED(status) {
        std::process::exit(libc::WEXITSTATUS(status));
    }
    if libc::WIFSIGNALED(status) {
        // 约定俗成的 128+signo：Ctrl+C 同时打到父子两个时，父进程报的与子进程一致。
        std::process::exit(128 + libc::WTERMSIG(status));
    }
    std::process::exit(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 私有符号必须能取到——取不到就只会静默降级成"今天的行为"，而那是**看不出来的失败**。
    /// 这条测试的作用是：哪天 macOS 把这个符号拿掉，**在 CI 上当场红**，而不是等用户报"没弹窗"。
    #[test]
    fn private_disclaim_symbol_is_available_on_this_macos() {
        assert!(
            lookup_setdisclaim().is_some(),
            "responsibility_spawnattrs_setdisclaim 取不到 —— 回退机制会整体降级，需要重新评估方案"
        );
    }

    /// 🔴 **回环正对照本身必须是"正常"的**——它是整个自检的地基：回环不受 LNP 管，
    /// 它要是也判成异常，自检就一律退到 `Unknown`、不再重拉。
    /// 这条测试防的是"探针坏了却给出允许"那一类（第一版真的这么坏过一次，见模块头）。
    #[test]
    fn loopback_positive_control_is_sane_here() {
        assert!(
            loopback_control_is_sane(),
            "回环正对照不正常 —— 这台机器上自检没有判别力，任何'允许'的结论都不可信"
        );
    }

    /// 🔴 提示只在"自检说过有权限 + 错误里带 os error 65"这一格出现，其余一律不说话。
    /// 说错方向（把网络故障说成权限问题、或反过来）比不说更坏。
    #[test]
    fn hint_only_when_self_check_said_allowed_and_errno_is_65() {
        let e65 = "提交构建失败: tcp connect error: No route to host (os error 65)";
        let other = "提交构建失败: connection closed before message completed";
        assert!(hint_for(V_ALLOWED, e65).is_some());
        assert!(hint_for(V_DENIED, e65).is_none());
        assert!(hint_for(V_UNKNOWN, e65).is_none());
        assert!(
            hint_for(V_NOT_RUN, e65).is_none(),
            "自检压根没跑过就更不该替它下结论"
        );
        for v in [V_ALLOWED, V_DENIED, V_UNKNOWN, V_NOT_RUN] {
            assert!(hint_for(v, other).is_none());
        }

        // M-1：**远端转述**的 65（runner 侧的失败被带回本机）不该触发——那跟本机自检无关。
        let relayed = "构建失败: runner 上报: dial 10.0.0.9: No route to host (os error 65)";
        assert!(
            hint_for(V_ALLOWED, relayed).is_none(),
            "远端转述的 65 触发了提示 ⇒ 会给出方向错误的归因"
        );
    }

    /// 提示文案**不许**把用户往权限设置那边引——那正是这次要修的病。
    #[test]
    fn hint_text_does_not_send_user_to_permission_settings() {
        let text = hint_for(V_ALLOWED, "tcp connect error: os error 65").expect("这一格必须有提示");
        assert!(text.contains("不是权限问题"));
        assert!(
            text.contains("桥接") || text.contains("网段") || text.contains("对端"),
            "必须给出可执行的下一步"
        );
    }

    /// 目标地址的解析：只接受一个**真实地址**，拿不到就让上层判"不确定"。
    ///
    /// ⚠️ 这条**不是**在防"fe80 随机构造有 bug"——那个因果已被三份独立读数否掉（见模块头）。
    /// 它防的是更朴素的一件事：`route` 输出里 `link#12`、`fe80::1%en0` 这类**不是 IPv4 地址**
    /// 的东西被当成目标；解析不出来时必须**沉默**（`Unknown`、不重拉），不能当成"被拒"。
    #[test]
    fn gateway_parsing_accepts_only_a_real_address() {
        let real = "   route to: default\ndestination: default\n    gateway: 192.168.5.1\n  interface: en1\n";
        assert_eq!(parse_route_gateway(real).as_deref(), Some("192.168.5.1"));

        // 没有默认路由时 `route` 不打 gateway 行 ⇒ 拿不到 ⇒ 上层判"不确定"、不重拉
        assert_eq!(
            parse_route_gateway("   route to: default\n").as_deref(),
            None
        );
        // 网关是链路而不是地址（`link#12`）：不处理
        assert_eq!(
            parse_route_gateway("    gateway: link#12\n").as_deref(),
            None
        );
        // IPv6 带 scope：本函数只管 IPv4
        assert_eq!(
            parse_route_gateway("    gateway: fe80::1%en0\n").as_deref(),
            None
        );
    }

    fn gw(a: u8, b: u8, c: u8, d: u8) -> libc::sockaddr_in {
        // SAFETY: 只写不读未初始化字段。
        let mut s: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        s.sin_family = libc::AF_INET as libc::sa_family_t;
        s.sin_port = 9u16.to_be();
        s.sin_addr.s_addr = u32::from(std::net::Ipv4Addr::new(a, b, c, d)).to_be();
        s
    }

    /// 🔴 **三道正对照的顺序就是判据本身**——每一道单独失效时都必须给 `Unknown`（不重拉）。
    ///
    /// 这条替换掉上一版那个**空测试**：它没调用 `decide`/`probe_local_network`，
    /// 只是对同一个无状态系统调用断言了两次，**结构性恒真**，把顺序对调它照样绿
    /// （reviewer-lnp 2026-09-18）。现在四个输入全部注入，测的是判定本体。
    #[test]
    fn each_positive_control_alone_forces_unknown() {
        let denied = |_: &libc::sockaddr_in| Probe::Denied;

        // ① 回环不正常 ⇒ Unknown（哪怕 TCP 那一步会说"被拒"）
        assert_eq!(
            decide(false, Some(gw(192, 168, 1, 1)), |_| true, denied, false),
            Probe::Unknown,
            "回环正对照都不正常了，还敢下结论 ⇒ 探针坏了也会把用户拖进等待"
        );
        // ② 拿不到默认网关 ⇒ Unknown
        assert_eq!(
            decide(true, None, |_| true, denied, false),
            Probe::Unknown,
            "没有可判定的目标时必须沉默，不能当成'被拒'"
        );
        // ③ 目标没有路由 ⇒ Unknown（**这一格是 65 的另一种来源，不能读成'被权限拦'**）
        assert_eq!(
            decide(true, Some(gw(192, 168, 1, 1)), |_| false, denied, false),
            Probe::Unknown,
            "目标压根没路由时的 65 不是权限问题 —— 这正是这次要区分的两类 65"
        );
    }

    /// 三道都过之后，**TCP 那一步说什么就是什么**——尤其"被拒"必须原样传出去。
    ///
    /// 没有这条的话，一个"永远返回 Allowed / Unknown"的实现能通过其余全部测试（§㊸）：
    /// `probe_returns_a_decision_without_panicking` 只断言"三态之一"。
    #[test]
    fn verdict_is_passed_through_once_all_controls_pass() {
        for expected in [Probe::Allowed, Probe::Denied, Probe::Unknown] {
            assert_eq!(
                decide(
                    true,
                    Some(gw(192, 168, 1, 1)),
                    |_| true,
                    move |_| expected,
                    false
                ),
                expected,
                "三道正对照都过了，结论必须就是 TCP 那一步的读数"
            );
        }
    }

    /// 自检**只允许**给出三种结论    /// 自检**只允许**给出三种结论    /// 自检**只允许**给出三种结论，且**不得 panic / 不得挂住**。
    /// 注意：这条测试在任何一台机器上都能跑——它不断言"允许"还是"被拒"（那取决于跑它的
    /// 上下文有没有本地网络权限），只断言**探针本身是可用的**。
    #[test]
    fn probe_returns_a_decision_without_panicking() {
        let started = std::time::Instant::now();
        let got = probe_local_network();
        assert!(
            matches!(got, Probe::Allowed | Probe::Denied | Probe::Unknown),
            "自检给出了预期之外的结果"
        );
        // 自检要排在 `forge run` 最前面，慢了所有人都得等——UDP connect 不发包，本该是微秒级。
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "自检耗时 {:?}，太慢了：它排在每一次 forge run 的最前面",
            started.elapsed()
        );
    }
}
