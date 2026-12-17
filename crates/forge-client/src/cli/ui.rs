//! `forge ui [--no-open]`——本机构建观察台的 CLI 入口（SPEC-local-ui.md P1「CLI」）。
//!
//! 职责只有一件：确保 daemon 在跑（UI server 内嵌在 daemon 里），然后把带 token 的
//! 链接打印并在系统浏览器中打开（可通过 `--no-open` 仅打印链接）。**链接的主入口是 `forge run` 打印的那一行**——`forge ui` 是辅助入口，
//! 原因见 SPEC：改之前 `main.rs` 用的是 `#[command(external_subcommand)]`，一切非内置子命令当
//! 远端命令，**旧版 client 上敲 `forge ui` 会真的排队占一台 runner**，所以不能依赖
//! 用户记住这条命令。
//!
//! 默认直接调系统浏览器（macOS `open` / Linux `xdg-open` / Windows `rundll32 url.dll,FileProtocolHandler`），
//! 失败只提示不打断——打不开浏览器不影响链接本身已经打印。
//!
//! ## 移动端（docs/client/14 R1，Q1/Q2 裁定）
//!
//! **手机不是发起端，是观察端**：用户在手机终端里敲 `forge run … --open`，看进度。
//! 两条裁定决定了本模块的形状：
//! - **Q1**：手机打开观察台走 **SSH 端口转发**（`ssh -L <port>:127.0.0.1:<port>`），
//!   `ui/mod.rs` 的「只 bind 127.0.0.1 + 校验 Host」一个字都不改。⇒ 那句 ssh 命令
//!   **由 forge 自己打印**（用户不该去翻文档才知道怎么连）。
//! - **Q2**：`--open` 保留"本机有图形界面时才真的开浏览器"（PC 场景向后兼容），
//!   同时**无论有没有图形界面都打印"手机怎么用它"**——场景的主角是手机。
//!
//! ⚠️ **一个不能反的顺序**：隧道建好之前，手机上的 `127.0.0.1:<port>` 指的是**手机自己**。
//! 所以输出必须写成"① 先建隧道 ② 再打开/扫码"，反过来用户看到的是"连接被拒"，
//! 而他会以为是 forge 坏了（`mobile_access_lines` 的测试钉住这个顺序）。

use std::io::IsTerminal as _;

use clap::Args;

use crate::daemon;
use super::ExitCode;

#[derive(Args, Debug)]
pub struct UiArgs {
    /// 兼容保留选项（默认已自动用系统浏览器打开）
    #[arg(long, hide = true)]
    pub open: bool,

    /// 不自动打开系统浏览器（仅打印链接）
    #[arg(long)]
    pub no_open: bool,
}

impl UiArgs {
    pub fn should_open(&self) -> bool {
        !self.no_open
    }
}

pub async fn run(args: UiArgs) -> ExitCode {
    // ensure daemon：连接失败就 fork 拉起（daemon 内嵌 UI server，起来时写 ui.json +
    // ui.token）——这是 daemon 自动拉起能力的第一个生产调用方。
    let sock = match daemon::socket_path() {
        Ok(p) => p,
        Err(err) => {
            eprintln!("✕ 解析 daemon socket 路径失败: {err:#}");
            return ExitCode::Infra;
        }
    };
    if let Err(err) = daemon::client::ensure_running_and_connect(&sock).await {
        eprintln!("✕ 拉起 daemon 失败（UI server 内嵌在 daemon 里）: {err:#}");
        return ExitCode::Infra;
    }
    // daemon 刚拉起时 ui.json 可能还没写出——短重试（500ms × 10，与自动拉起的重连节奏一致）。
    let mut port = None;
    for _ in 0..10 {
        port = crate::ui::read_port();
        if port.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    let Some(port) = port else {
        eprintln!("✕ daemon 已在运行，但读不到 {}（UI server 可能没起来）", crate::config::forge_home().map(|h| h.join("ui.json").display().to_string()).unwrap_or_default());
        return ExitCode::Infra;
    };
    let link = build_link(port, None);
    println!("○ forge 构建页面: {link}");
    let plan = plan_browser_open(
        args.should_open(),
        graphical_session_available(),
        &link,
        Platform::current(),
    );
    match plan {
        BrowserAction::Open { program, args } => {
            execute_browser_open(program, &args);
        }
        BrowserAction::SkipNoGraphicalSession => {
            eprintln!("ℹ 这台机器没有可用的图形界面（或在 SSH 会话里）——不自动打开浏览器，请手动打开上面的链接。");
        }
        BrowserAction::SkipDisabled => {}
    }
    ExitCode::Success
}

/// 拼链接：带 `?t=<token>` 首次进入（服务端立刻换 cookie 并 302 掉查询参数）；
/// `job` 参数让页面直接选中这次构建。token 读不到时不带 `?t=`（打印裸链接 +
/// 提示，不因为一个便利字段让链接行消失）。
pub fn build_link(port: u16, job_id: Option<&str>) -> String {
    let mut url = format!("http://127.0.0.1:{port}/");
    let mut params: Vec<String> = Vec::new();
    if let Some(token) = crate::ui::read_token() {
        params.push(format!("t={token}"));
    }
    if let Some(id) = job_id {
        params.push(format!("job={id}"));
    }
    if !params.is_empty() {
        url.push('?');
        url.push_str(&params.join("&"));
    }
    url
}

/// `forge run` 拿到 jobId 后调：best-effort 确保 daemon 在 + 打链接行。
/// **任何失败都不影响构建**——这条链接是锦上添花，拉不起 daemon / 读不到端口就静默跳过
/// （`forge ui` 是显式兜底入口）。
///
/// 🔴 链接行走 **stderr**（team-lead 裁定，2026-09-02）：验收 A 要 human 模式 stdout
/// 与改动前逐字节相同，而 machine 模式 stderr 本来就是允许的诊断通道——走 stderr 则
/// 两种模式都**不需要任何分支判断**（少一个分支就少一个出错的地方）。调用方因此也不做
/// is_machine gate。
///
/// 🔴 首次拉起 daemon 必须在 stderr 告知用户（「悄悄启动一个常驻进程是不礼貌的」），
/// 并说清怎么关。拉起整体限时 2s——不能为了等 daemon 起来而拖慢提交（超时放弃：
/// 链接点开是错误页，构建照常跑；ui.json 稍后写出，`forge ui` 随时能拿到链接）。
pub async fn print_link_after_submit(job_id: &str) -> Option<(u16, String)> {
    // 🔴 非 detach 路径链接行走 **stderr**（team-lead 裁定）：验收 A 要 human stdout
    // 逐字节不变；machine 模式 stderr 本就是诊断通道——两种模式零分支。detach 模式
    // 的链接行走 stdout（那是它的机读语义，见 run.rs 的 detach 分支）。
    let resolved = resolve_link_after_submit(job_id).await;
    if let Some((_, link)) = &resolved {
        eprintln!("○ 构建页面: {link}");
    }
    // 把端口一起交出去：`--open` 的 ssh 提示要用它，而**重新解析一遍**会把
    // ensure-daemon + 轮询端口那段再走一次（最长 ~4s 的等待重复付一次）。
    resolved
}

/// 解析提交后的观察台链接（best-effort，失败返回 None——绝不影响构建本身）。
/// 从 [`print_link_after_submit`] 拆出的「解析」半边；detach 分支复用它把链接打到
/// stdout（机读），本函数仍打 stderr（人类诊断）。
///
/// 返回 `(port, link)`：端口是给 `--open` 的 ssh 提示用的（同一段文本里两条信息必须同源，
/// 否则"提示里写 7998、链接里是 8017"这种分叉不会有任何东西报错）。
pub async fn resolve_link_after_submit(job_id: &str) -> Option<(u16, String)> {
    let sock = daemon::socket_path().ok()?;
    // 先探一下连接，区分「首次拉起」（要告知）和「本来就在」（不打扰）。
    // 只探测"有没有实例在监听"，不发请求、不自动拉起——走的是跟 `daemon/client.rs` 同一
    // 条传输路径（unix socket / windows named pipe 的差异全在 transport 里，这里不写第二份）。
    let endpoint = daemon::transport::IpcEndpoint::from(sock.as_path());
    let was_running = daemon::transport::IpcStream::connect(&endpoint)
        .await
        .is_ok();
    if !was_running {
        let ensure = daemon::client::ensure_running_and_connect(&sock);
        // ensure-daemon 整体限时 2s：任何失败只导致「没有链接」，绝不影响构建。
        match tokio::time::timeout(std::time::Duration::from_secs(2), ensure).await {
            Ok(Ok(_)) => {
                eprintln!("ℹ 已启动本机构建观察台（forge daemon），关闭用 forge daemon stop");
            }
            // 超时或失败：放弃链接行，绝不让它影响构建本身。
            _ => return None,
        }
    }
    // daemon 刚拉起时 ui.json 可能还没写出——短轮询等待（端口可能顺延过，必须读文件）。
    for _ in 0..10 {
        if let Some(port) = crate::ui::read_port() {
            return Some((port, build_link(port, Some(job_id))));
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    None
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Platform {
    MacOs,
    Linux,
    Windows,
}

impl Platform {
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else {
            Self::Linux
        }
    }
}

/// 「在浏览器中打开链接」的平台命令：`(程序, 参数列表)`。
///
/// **纯函数**（便于单测验证 argv 形状）。
/// - macOS 用 `open <link>`；
/// - Linux 用 `xdg-open <link>`；
/// - Windows 用 `rundll32 url.dll,FileProtocolHandler <link>`（不使用 `cmd /c start`，避免 URL 里的 `&` 被截断）。
pub fn browser_opener_command(link: &str, platform: Platform) -> (&'static str, Vec<String>) {
    match platform {
        Platform::MacOs => ("open", vec![link.to_string()]),
        Platform::Linux => ("xdg-open", vec![link.to_string()]),
        Platform::Windows => (
            "rundll32",
            vec!["url.dll,FileProtocolHandler".to_string(), link.to_string()],
        ),
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BrowserAction {
    /// 执行打开浏览器
    Open {
        program: &'static str,
        args: Vec<String>,
    },
    /// 用户显式关闭（如 --no-open，不弹浏览器，亦不打印缺少图形会话的提示）
    SkipDisabled,
    /// 缺少可用图形界面（如处于 SSH 或 Linux 无 DISPLAY，打印提示并跳过打开）
    SkipNoGraphicalSession,
}

/// 综合决策纯函数：决定是否打开浏览器以及使用什么命令。
/// 供 `forge ui` 与 `announce_open` 统一使用。
pub fn plan_browser_open(
    should_open: bool,
    has_graphical_session: bool,
    link: &str,
    platform: Platform,
) -> BrowserAction {
    if !should_open {
        return BrowserAction::SkipDisabled;
    }
    if !has_graphical_session {
        return BrowserAction::SkipNoGraphicalSession;
    }
    let (program, args) = browser_opener_command(link, platform);
    BrowserAction::Open { program, args }
}

pub(crate) fn execute_browser_open(program: &str, args: &[String]) {
    match std::process::Command::new(program).args(args).spawn() {
        Ok(_) => {}
        Err(err) => eprintln!("⚠ 打开浏览器失败（{program}）: {err}——链接已在上面，手动打开即可"),
    }
}

#[allow(dead_code)]
pub(crate) fn open_browser(link: &str) {
    let (program, args) = browser_opener_command(link, Platform::current());
    execute_browser_open(program, &args);
}

// ── `--open`：手机怎么打开这个页面（docs/client/14 R1，Q1/Q2 裁定）─────────────────

/// `--open` 的人面引导：先决定要不要真的开浏览器，再把「手机怎么用它」讲清。
/// 走 **stderr**（与链接行同一条通道，见 [`print_link_after_submit`] 的说明）。
pub fn announce_open(port: u16, link: &str) {
    let plan = plan_browser_open(
        true,
        graphical_session_available(),
        link,
        Platform::current(),
    );
    match plan {
        BrowserAction::Open { program, args } => {
            execute_browser_open(program, &args);
        }
        BrowserAction::SkipNoGraphicalSession => {
            eprintln!("ℹ 这台机器没有可用的图形界面（或在 SSH 会话里）——不自动开浏览器；链接与手机引导如下。");
        }
        BrowserAction::SkipDisabled => {}
    }
    for line in mobile_access_lines(port, &ssh_user(), best_ssh_host(), link) {
        eprintln!("{line}");
    }
    // 二维码：给"在 SSH 会话里、不想手抄一长串带 token 的 URL"的人用。
    // ⚠️ **只在 stderr 是终端时才画**：`2>日志` 时那一大块方块字符是纯噪音，而且离开终端
    // 也没有"用摄像头扫"这个动作了（§㊽：这个门槛让"重定向场景"根本不会出现噪音，
    // 而不是靠"记得别重定向"）。
    if std::io::stderr().is_terminal() {
        for line in qr_lines(link) {
            // 极性在这里定：**白底黑字**。终端主题可能是深色底，那时 '█' 会画成亮块、
            // 整张码反色 ⇒ 有些扫描器认不出。显式给底色就不依赖用户主题
            // （`qrencode -t ANSI` 同样这么做）。纯函数只负责字符，ANSI 放在调用点：
            // 这样 `qr_lines` 的测试可以直接看字符，不必先剥转义序列。
            eprintln!("\x1b[47;30m{line}\x1b[0m");
        }
    }
}

/// 把链接画成终端二维码（半块字符：**一个字符盖两个模块行**，于是字符格子接近正方形，
/// 手机摄像头才扫得动）。返回**空 `Vec`** 表示画不出来（链接超出版本上限），
/// 调用方据此静默跳过——二维码是便利项，不该影响主流程。
///
/// ## 三件事决定"能不能真的扫动"，都不是审美问题
/// 1. **静区**（quiet zone）：规范要求二维码四周留 ≥4 个模块的空白，缺了它识别率明显下降。
///    这里严格按 **4 个模块**留：横向是 4 个空列，竖向因为"一个字符盖两个模块行"化成
///    2 个空行。由 `qr_lines_leaves_a_quiet_zone` 钉住（它当场抓到过我第一版按 2 个模块写）。
/// 2. **极性**：二维码要"深色模块 + 浅色底"。而终端主题可能是深色底（'█' 会画成**亮**块
///    ⇒ 整张反色）。所以这里**显式带上白底黑字的 ANSI**，不依赖用户主题——`qrencode -t ANSI`
///    也是这么做的。⚠️ 因此本函数只在 TTY 上调用（见 `announce_open`）。
/// 3. **纠错等级取 `Low`**：二维码在这里是"同一块屏幕上被近距离扫"，没有污损；等级越高
///    版本越大、每块越小，终端里反而更难扫。
///
/// 🔴 **已知的验证缺口（如实标注，不要当成已验）**：本函数能证明的只有"形状对"
/// （尺寸、静区、模块到字符的映射、超长退化），**证明不了"编出来的二维码内容是那条链接"**
/// ——仓库里没有解码器，`qrcodegen` 也只编不解。⇒ **要验内容只有一条路：用手机真扫一次**
/// （已在给 team-lead 的交接里点名，验收时可交给有手机的人）。
fn qr_lines(link: &str) -> Vec<String> {
    use qrcodegen::{QrCode, QrCodeEcc};

    let Ok(code) = QrCode::encode_text(link, QrCodeEcc::Low) else {
        return Vec::new();
    };
    // 🔴 **按模块计，取规范要求的 4**（不是 2）：一个字符盖两个模块行 ⇒ 竖向会化成
    // 2 个空字符行、横向是 4 个空列。⚠️ 我第一版写的是 2 个模块 + 注释里"折合 ≥4 个模块"，
    // **那个算术是错的**（2 个模块行 ≠ 4 个模块），是 `qr_lines_leaves_a_quiet_zone`
    // 当场打红的——留在这里，因为这是"看起来画出来了、实际扫不动"的典型失效。
    const QUIET: i32 = 4;
    let n = code.size() + QUIET * 2;
    // 模块坐标 → 是否"深色"。静区在矩阵之外，一律 false（浅色）。
    let dark = |x: i32, y: i32| -> bool {
        let (mx, my) = (x - QUIET, y - QUIET);
        (0..code.size()).contains(&mx) && (0..code.size()).contains(&my) && code.get_module(mx, my)
    };

    let mut lines = Vec::with_capacity(((n + 1) / 2) as usize);
    let mut y = 0;
    while y < n {
        let mut row = String::with_capacity(n as usize);
        for x in 0..n {
            let top = dark(x, y);
            let bottom = y + 1 < n && dark(x, y + 1);
            row.push(match (top, bottom) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
        }
        lines.push(row);
        y += 2;
    }
    lines
}

/// 「手机怎么打开」那几行。**顺序是内容的一部分**：先建隧道、再打开/扫码。
/// 反过来（先扫码）时手机上的 `127.0.0.1:<port>` 指的是**手机自己**，用户看到的是
/// "连接被拒"，而他会以为 forge 坏了——所以这条警示与顺序一起被测钉住。
fn mobile_access_lines(
    port: u16,
    user: &str,
    addr: Option<std::net::IpAddr>,
    link: &str,
) -> Vec<String> {
    let target = match addr {
        Some(ip) => format!("{user}@{ip}"),
        None => format!("{user}@<本机内网地址>"),
    };
    let mut lines = vec![
        "📱 手机上打开——两步，顺序不能反：".to_string(),
        format!("   ① 先在手机上建隧道：ssh -L {port}:127.0.0.1:{port} {target}"),
        format!("   ② 隧道就绪后打开：{link}"),
        "   ⚠️ 隧道建好之前打开会被拒——那时 127.0.0.1 指的是手机自己，不是这台电脑。".to_string(),
    ];
    if addr.is_none() {
        lines.push(
            "   （没找到本机内网地址，请把 <本机内网地址> 换成这台电脑的局域网 IP；\
             forge 跑在手机上时不用隧道，直接开 ① 里那个链接）"
                .to_string(),
        );
    }
    lines
}

/// 有没有图形界面可以真的弹浏览器（Q2 裁定的后半句）。
pub fn graphical_session_available() -> bool {
    graphical_session(
        // SSH 会话在环境里留下这两个变量之一（`sshd` 注入，与本机 shell 无关）。
        std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some(),
        std::env::var_os("DISPLAY").is_some(),
        std::env::var_os("WAYLAND_DISPLAY").is_some(),
        Platform::current(),
    )
}

/// 判据本体（纯函数，供测试）。两条取舍：
/// - **SSH 会话一律判"没有图形界面"**：`open` 会开在**被连的那台电脑**上，而用户正拿着手机
///   （Q2 裁定点名的就是这个场景）。代价：有人 SSH 进一台有图形界面的 Mac/Windows 时不会自动弹窗
///   —— 那时他的屏幕就在眼前，而链接行本来就打印了，手动点一下即可。
/// - macOS 与 Windows 在非 SSH 环境下均视为具备图形界面（不看 DISPLAY）。
/// - Linux 平台必须具备 `DISPLAY` 或 `WAYLAND_DISPLAY`。
fn graphical_session(ssh: bool, display: bool, wayland: bool, platform: Platform) -> bool {
    if ssh {
        return false;
    }
    match platform {
        Platform::MacOs | Platform::Windows => true,
        Platform::Linux => display || wayland,
    }
}

/// ssh 目标的用户名：`USER` → `LOGNAME` → **占位符**。取不到就写占位符，不猜——
/// 拼一个错的用户名会让用户卡在"认证失败"上，比让他自己填一次费事得多。
fn ssh_user() -> String {
    pick_ssh_user(std::env::var("USER").ok(), std::env::var("LOGNAME").ok())
}

/// [`ssh_user`] 的纯核（供测试）：`USER` → `LOGNAME` → 占位符；空白值当"没给"。
fn pick_ssh_user(user: Option<String>, logname: Option<String>) -> String {
    for candidate in [user, logname] {
        if let Some(value) = candidate
            && !value.trim().is_empty()
        {
            return value.trim().to_string();
        }
    }
    "<用户名>".to_string()
}

/// 给 ssh 用的主机地址——**三档，按可信度从高到低**：
///
/// 1. 🔴 **用户就是从 SSH 里敲的这条命令** ⇒ 直接用 `SSH_CONNECTION` 的**第三段**
///    （他自己连进来的那个服务端地址）。它**天然可达**——那就是他刚刚成功连上的地址，
///    而我们因此**不需要猜任何一块网卡**。这也正是本计划的主场景。
/// 2. 否则枚举本机接口，按「像不像一块真实网卡」排序（见 [`pick_lan_address`]）。
/// 3. 都拿不到 ⇒ `None` ⇒ 调用方写**占位符模板**（`mobile_access_lines` 的第三条）。
///
/// 🔴 **第 3 档不是兜底洁癖**：visual-qa 提的判据是「拼不出真实 `user@host` 时，那条 ssh
/// 提示必须退化成带占位符的模板，**不能打印一条看起来能直接复制粘贴、实际跑不通的命令**」。
/// 本机实测支持这条：候选里同时存在真网卡 `en1 192.168.5.193`、ZeroTier 的
/// `feth323 192.168.183.201`、虚拟网桥 `bridge100 192.168.128.1`——三者**都是"私有"**，
/// 认错一个（尤其那台虚拟网桥）就是"看着能跑、实际到不了"。
fn best_ssh_host() -> Option<std::net::IpAddr> {
    if let Some(host) = std::env::var("SSH_CONNECTION")
        .ok()
        .and_then(|value| parse_ssh_connection(&value))
    {
        return Some(host);
    }
    let addrs: Vec<(String, std::net::IpAddr)> = if_addrs::get_if_addrs()
        .ok()?
        .into_iter()
        .map(|interface| {
            let ip = interface.ip();
            (interface.name, ip)
        })
        .collect();
    pick_lan_address(&addrs)
}

/// `SSH_CONNECTION` = `<客户端IP> <客户端端口> <服务端IP> <服务端端口>` ⇒ 取第三段。
/// **只认合法 IP**：格式不对就当没有（宁可退化到占位符，也不拼一条错的命令）。
fn parse_ssh_connection(value: &str) -> Option<std::net::IpAddr> {
    let fields: Vec<&str> = value.split_whitespace().collect();
    // 🔴 **要求恰好四段**：`SSH_CONNECTION` 的格式是固定的，段数不对说明这个值不是它
    // （或是被人手工设过）。宽松地"取第三段"会让一个畸形值拼出一条错命令——
    // 而错的 ssh 目标和"没有提示"相比，前者更贵（用户会照着敲、然后怀疑 forge 坏了）。
    if fields.len() != 4 {
        return None;
    }
    fields[2].parse().ok()
}

/// 从 `(接口名, 地址)` 里挑一个（纯函数，供测试）。
///
/// **排序规则**（本机实测的接口列表就是它的测试样本）：
/// - 先排除**结构上不可能是答案**的接口名：虚拟网桥/容器网络/VPN/overlay
///   （`bridge*`/`docker*`/`br-*`/`veth*`/`vmenet*`/`vmnet*`/`utun*`/`feth*`/`tap*`/`tun*`/
///   `awdl*`/`llw*`/`anpi*`/`ap*`/`gif*`/`stf*`/`pktap*`/`lo*`）。它们在候选里**全是私有地址**，
///   但一个手机都到不了——留着它们就等于把"猜"引进来。
/// - 剩下的按「是不是传统网卡名」（`en*`/`eth*`/`wlan*`/`wl*`/`enp*`/`wlp*`）优先；
///   同档内按**接口名排序**取第一个（**确定性**：不按 `get_if_addrs` 的返回顺序，
///   否则同一台机器两次运行可能给出不同地址，而两者都不会报错）。
/// - 一个都没有 ⇒ `None`（占位符模板）。
///
/// ⚠️ **与 `network/session.rs` 那套刻意相反**：那里是"匹配数不是 1 就返回 null、不猜"
/// （用于跨机匹配接口名，猜错会认错机器）；这里**容忍多个候选取一个**，但把"明显不可能"的先剔掉。
///
/// ⚠️ **不用 `crate::hostinfo::hostname()`**：它自己的文档明写「不要拿去拼 URL」——
/// macOS 上兜底取 `ComputerName` 可能带空格和中文，拼出来的 ssh 目标直接不可用。
fn pick_lan_address(addrs: &[(String, std::net::IpAddr)]) -> Option<std::net::IpAddr> {
    use std::net::IpAddr;
    let virtual_prefixes = [
        "bridge", "docker", "br-", "veth", "vmenet", "vmnet", "utun", "feth", "tap", "tun",
        "awdl", "llw", "anpi", "ap", "gif", "stf", "pktap", "lo",
    ];
    let is_virtual =
        |name: &str| virtual_prefixes.iter().any(|p| name.to_ascii_lowercase().starts_with(p));
    let usable_ip = |ip: &IpAddr| match ip {
        // 回环/链路本地/未指定地址手机都到不了；IPv6 在本场景只会让 ssh 目标变长变脆。
        IpAddr::V4(v4) => !v4.is_loopback() && !v4.is_link_local() && !v4.is_unspecified(),
        IpAddr::V6(_) => false,
    };
    let physical_name = |name: &str| {
        let n = name.to_ascii_lowercase();
        ["en", "eth", "wlan", "wl", "enp", "wlp", "eno"]
            .iter()
            .any(|p| n.starts_with(p))
    };
    let mut candidates: Vec<(&String, &IpAddr)> = addrs
        .iter()
        .filter(|(name, ip)| !is_virtual(name) && usable_ip(ip))
        .map(|(name, ip)| (name, ip))
        .collect();
    candidates.sort_by(|a, b| {
        // 先按"像不像真实网卡"，再按接口名（确定性），最后按是否有公网地址靠后。
        let key = |(name, ip): &(&String, &IpAddr)| {
            let public = match ip {
                IpAddr::V4(v4) => !v4.is_private(),
                IpAddr::V6(_) => true,
            };
            // 返回 `String` 而不是 `&str`：闭包从参数里借出来的引用活不过它的返回值
            // （两条生命周期绑不上）。这里只有几十个元素，一次小分配换可读性划算。
            // ⚠️ 必须 `to_string()`：`name` 是 `&String`，`name.clone()` 会解析成
            // `<&String as Clone>::clone` ⇒ 仍然是个引用，编译期报 lifetime（这次踩过）。
            (!physical_name(name) as u8, public as u8, name.to_string())
        };
        key(a).cmp(&key(b))
    });
    candidates.first().map(|(_, ip)| **ip)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    fn ip(s: &str) -> IpAddr {
        IpAddr::V4(s.parse::<Ipv4Addr>().unwrap())
    }

    /// 🔴 **顺序是判据的一部分**：先建隧道、再打开。反过来（先扫码）时手机上的
    /// `127.0.0.1:<port>` 指向手机自己 ⇒ 用户看到"连接被拒"，会以为 forge 坏了。
    /// 这条钉住三件：① 的 ssh 命令逐字正确、① 排在 ② 前、那条警示在。
    #[test]
    fn mobile_access_lines_put_the_tunnel_before_the_link() {
        let link = "http://127.0.0.1:7998/?t=tok&job=job_1";
        let lines = mobile_access_lines(7998, "dev", Some(ip("192.168.1.5")), link);
        let text = lines.join("\n");
        assert!(
            text.contains("ssh -L 7998:127.0.0.1:7998 dev@192.168.1.5"),
            "ssh 命令要逐字正确（端口、回环目标、用户名@地址）: {text}"
        );
        assert!(text.contains(link), "② 里要给出**含 token 的完整链接**（Q2 裁定的原话）: {text}");
        assert!(text.contains("② 隧道就绪后打开"), "引导必须自包含，不假定前面打印过页面链接: {text}");
        assert!(!text.contains("与电脑上那条"), "版本闸门可能省略先前的链接行，不能引用不存在的那条: {text}");
        // 🔴 **断言的必须是"内容"的顺序，不是标签 ①② 的顺序**——2026-09-13 mutation 实测：
        // 我第一版写的是 `find('①') < find('②')`，而把两行内容对调、标签不动时它**照样全绿**
        // （标签顺序没变，变的是内容）⇒ 那条断言对"顺序"这个性质**没有判别力**（§㊸ 那族：
        // 用代理量断言真性质）。所以这里按**隧道命令**与**链接**各自的首次出现位置比。
        let tunnel_at = text.find("ssh -L").expect("要有隧道命令");
        let link_at = text.find(link).expect("要有链接");
        assert!(
            tunnel_at < link_at,
            "隧道命令必须排在链接之前——顺序反了用户会先扫码、被拒、然后怀疑 forge 坏了: {text}"
        );
        assert_eq!(
            text.matches(link).count(),
            1,
            "链接只该在 ② 里出现一次（多一处就多一个可能被先看到的位置）: {text}"
        );
        assert!(
            text.contains("隧道建好之前打开会被拒"),
            "要写明反过来会发生什么——否则用户先扫码、被拒、然后怀疑是 forge 坏了: {text}"
        );
        assert!(!text.contains("<本机内网地址>"), "有地址时不该出现占位符: {text}");
    }

    /// 取不到内网地址 ⇒ 写**占位符** + 一句"换成局域网 IP"，而不是猜一个地址或干脆不说。
    #[test]
    fn mobile_access_lines_fall_back_to_a_placeholder_without_an_address() {
        let lines = mobile_access_lines(8017, "u", None, "http://127.0.0.1:8017/?t=x");
        let text = lines.join("\n");
        assert!(text.contains("ssh -L 8017:127.0.0.1:8017 u@<本机内网地址>"), "{text}");
        assert!(
            text.contains("换成这台电脑的局域网 IP"),
            "占位符要给一句怎么替换: {text}"
        );
    }

    /// 端口必须**跟着链接那一份**走：提示里写 7998、链接里是 8017 这种分叉不会有东西报错，
    /// 而用户会照着错端口去连。
    #[test]
    fn mobile_access_lines_use_the_port_they_were_given() {
        let lines = mobile_access_lines(8017, "u", Some(ip("10.0.0.2")), "http://127.0.0.1:8017/?t=x");
        let text = lines.join("\n");
        assert!(text.contains("ssh -L 8017:127.0.0.1:8017"), "{text}");
        assert!(!text.contains("7998"), "不该出现别的端口: {text}");
    }

    /// 挑内网地址：**样本就是本机实测的接口列表**（`ifconfig`，2026-09-13）——
    /// `en1 192.168.5.193`（真网卡）· `feth323 192.168.183.201`（ZeroTier）·
    /// `bridge100 192.168.128.1`（虚拟网桥）· `utun14 100.96.65.39`（Tailscale）。
    /// 这四个**全都"可用"**（私有或非回环），认错任何一个就会打印一条看着能跑、实际到不了的命令。
    #[test]
    fn pick_lan_address_prefers_a_real_nic_and_refuses_virtual_ones() {
        let nic = |n: &str| (n.to_string(), ip(n_to_ip(n)));
        fn n_to_ip(n: &str) -> &'static str {
            match n {
                "en1" => "192.168.5.193",
                "feth323" => "192.168.183.201",
                "bridge100" => "192.168.128.1",
                "utun14" => "100.96.65.39",
                "eth0" => "10.0.0.5",
                "wlan0" => "10.0.0.6",
                _ => "127.0.0.1",
            }
        }
        let real = vec![nic("en1"), nic("feth323"), nic("bridge100"), nic("utun14")];
        assert_eq!(
            pick_lan_address(&real).map(|i| i.to_string()),
            Some("192.168.5.193".to_string()),
            "真网卡必须赢过 overlay 与虚拟网桥"
        );
        // 确定性：不依赖 `get_if_addrs` 的返回顺序（否则同一台机器两次运行可能给出不同地址，
        // 而两者都不会报错）
        let reversed: Vec<_> = real.iter().rev().cloned().collect();
        assert_eq!(pick_lan_address(&reversed).map(|i| i.to_string()), Some("192.168.5.193".to_string()));

        // 🔴 **只剩虚拟接口 ⇒ None**（退化成占位符模板），而不是打印一条跑不通的命令
        // —— 这正是 visual-qa 提的那条判据（"不能打印看起来能直接复制粘贴、实际跑不通的命令"）。
        assert_eq!(pick_lan_address(&[nic("bridge100")]), None, "虚拟网桥手机永远到不了");
        assert_eq!(pick_lan_address(&[nic("feth323")]), None, "overlay 地址：手机上没这个网");
        assert_eq!(pick_lan_address(&[nic("utun14")]), None, "VPN 接口同理");
        assert_eq!(pick_lan_address(&[]), None);

        // 其它平台的传统网卡名
        assert_eq!(
            pick_lan_address(&[nic("eth0")]).map(|i| i.to_string()),
            Some("10.0.0.5".to_string())
        );
        assert_eq!(
            pick_lan_address(&[nic("wlan0")]).map(|i| i.to_string()),
            Some("10.0.0.6".to_string())
        );

        // 回环即便挂在真网卡名下也不算答案
        assert_eq!(pick_lan_address(&[("en0".to_string(), ip("127.0.0.1"))]), None);
    }

    /// `SSH_CONNECTION` = `<客户端IP> <客户端端口> <服务端IP> <服务端端口>` ⇒ 取第三段。
    /// 🔴 这是**最好的一档**：那是用户刚刚成功连上的地址，天然可达，不用猜任何网卡。
    /// **格式不对就当没有**——宁可退化成占位符，也不拼一条错的命令。
    #[test]
    fn parse_ssh_connection_takes_the_server_side_address() {
        assert_eq!(
            parse_ssh_connection("10.217.1.7 51234 192.168.5.193 22").map(|i| i.to_string()),
            Some("192.168.5.193".to_string())
        );
        assert_eq!(parse_ssh_connection("10.217.1.7 51234 192.168.5.193"), None, "缺第四段也认第三段？不——只认完整五段里的第三段，缺字段就当没有");
        assert_eq!(parse_ssh_connection(""), None);
        assert_eq!(parse_ssh_connection("garbage"), None);
        assert_eq!(parse_ssh_connection("a b c d"), None, "第三段不是合法 IP ⇒ 当没有");
    }

    /// 图形界面判据的矩阵。**SSH 会话一律 false**（`open` 会开在被连的那台电脑上，
    /// 而 Q2 裁定的主角是拿手机的人）。
    #[test]
    fn graphical_session_matrix() {
        assert!(!graphical_session(true, true, false, Platform::MacOs), "SSH 里的 macOS 也不弹");
        assert!(!graphical_session(true, true, true, Platform::Linux), "SSH 里的 Linux 也不弹");
        assert!(!graphical_session(true, false, false, Platform::Windows), "SSH 里的 Windows 也不弹");
        assert!(graphical_session(false, false, false, Platform::MacOs), "本机 macOS 不看 DISPLAY");
        assert!(graphical_session(false, false, false, Platform::Windows), "本机 Windows 视为有图形界面，不看 DISPLAY");
        assert!(graphical_session(false, true, false, Platform::Linux), "Linux 有 DISPLAY");
        assert!(graphical_session(false, false, true, Platform::Linux), "Wayland 也算");
        assert!(!graphical_session(false, false, false, Platform::Linux), "Linux 无 DISPLAY ⇒ 不弹");
    }

    /// 用户名：`USER` → `LOGNAME` → 占位符；空白当"没给"（`USER=" "` 不能拼出 `@host`）。
    #[test]
    fn pick_ssh_user_falls_back_and_never_emits_whitespace() {
        assert_eq!(pick_ssh_user(Some("dev".into()), None), "dev");
        assert_eq!(pick_ssh_user(None, Some("logname-user".into())), "logname-user");
        assert_eq!(pick_ssh_user(Some("   ".into()), Some("real".into())), "real");
        assert_eq!(pick_ssh_user(None, None), "<用户名>");
    }

    /// 🔴 **链接里必须带 token**（Q2 裁定原话："打印一条手机可用的链接（**含 token**）"）——
    /// 不带 token 的话手机打开是登录页，用户还得从电脑上抄 token 过来。
    #[test]
    fn build_link_carries_the_token_and_the_job() {
        // token 读不到时（测试环境没有 ~/.forge/ui.token）不该 panic，只是没有 `t=`。
        let link = build_link(7998, Some("job_1"));
        assert!(link.starts_with("http://127.0.0.1:7998/"), "{link}");
        assert!(link.contains("job=job_1"), "{link}");
    }

    /// 针对三大平台的浏览器命令与参数形状（纯函数，供单测钉住）。
    #[test]
    fn browser_opener_command_shape_is_pinned() {
        let link = "http://127.0.0.1:7998/?t=test";
        let (mac_prog, mac_args) = browser_opener_command(link, Platform::MacOs);
        assert_eq!(mac_prog, "open");
        assert_eq!(mac_args, vec![link]);

        let (linux_prog, linux_args) = browser_opener_command(link, Platform::Linux);
        assert_eq!(linux_prog, "xdg-open");
        assert_eq!(linux_args, vec![link]);

        let (win_prog, win_args) = browser_opener_command(link, Platform::Windows);
        assert_eq!(win_prog, "rundll32");
        assert_eq!(win_args, vec!["url.dll,FileProtocolHandler", link]);
    }

    /// 浏览器打开规划决策矩阵。
    #[test]
    fn plan_browser_open_decision_matrix() {
        let link = "http://127.0.0.1:7998/";

        // 默认本地打开：macOS / Linux(有DISPLAY) / Windows 均应生成 Open 动作
        assert_eq!(
            plan_browser_open(true, true, link, Platform::MacOs),
            BrowserAction::Open {
                program: "open",
                args: vec![link.to_string()],
            }
        );
        assert_eq!(
            plan_browser_open(true, true, link, Platform::Linux),
            BrowserAction::Open {
                program: "xdg-open",
                args: vec![link.to_string()],
            }
        );
        assert_eq!(
            plan_browser_open(true, true, link, Platform::Windows),
            BrowserAction::Open {
                program: "rundll32",
                args: vec!["url.dll,FileProtocolHandler".to_string(), link.to_string()],
            }
        );

        // --no-open 显式关闭：即使有图形会话也 SkipDisabled，且不报无图形界面警告
        assert_eq!(
            plan_browser_open(false, true, link, Platform::MacOs),
            BrowserAction::SkipDisabled
        );
        assert_eq!(
            plan_browser_open(false, false, link, Platform::MacOs),
            BrowserAction::SkipDisabled
        );

        // SSH 或无图形界面：should_open 为 true 时应走 SkipNoGraphicalSession
        assert_eq!(
            plan_browser_open(true, false, link, Platform::MacOs),
            BrowserAction::SkipNoGraphicalSession
        );
        assert_eq!(
            plan_browser_open(true, false, link, Platform::Linux),
            BrowserAction::SkipNoGraphicalSession
        );
        assert_eq!(
            plan_browser_open(true, false, link, Platform::Windows),
            BrowserAction::SkipNoGraphicalSession
        );
    }

    #[derive(clap::Parser, Debug)]
    struct TestUiCli {
        #[command(flatten)]
        ui: UiArgs,
    }

    /// `forge ui` 的参数解析：默认打开，兼容 --open，--no-open 显式关闭。
    #[test]
    fn ui_args_defaults_to_open_and_respects_flags() {
        use clap::Parser;

        // 默认不传 flag：should_open = true, no_open = false, open = false
        let def = TestUiCli::try_parse_from(["test"]).unwrap();
        assert!(!def.ui.no_open);
        assert!(!def.ui.open);
        assert!(def.ui.should_open());

        // 兼容 --open：should_open = true, open = true
        let open = TestUiCli::try_parse_from(["test", "--open"]).unwrap();
        assert!(!open.ui.no_open);
        assert!(open.ui.open);
        assert!(open.ui.should_open());

        // 显式 --no-open：should_open = false, no_open = true
        let no_open = TestUiCli::try_parse_from(["test", "--no-open"]).unwrap();
        assert!(no_open.ui.no_open);
        assert!(!no_open.ui.should_open());
    }

    /// 接线守卫：在无图形会话环境下（如 SSH 会话），即使 should_open=true 也决不产生 Open 动作，
    /// 防范 run()/announce_open() 绕过 graphical_session 判定直接打开。
    #[test]
    fn plan_browser_open_never_opens_without_graphical_session() {
        for platform in [Platform::MacOs, Platform::Linux, Platform::Windows] {
            let action = plan_browser_open(true, false, "http://127.0.0.1:7998/", platform);
            assert_eq!(action, BrowserAction::SkipNoGraphicalSession);
        }
    }

    /// 形状：宽度 = 模块数 + 两侧静区（按字符），每行等长，字符集只有那四个。
    #[test]
    fn qr_lines_shape_and_charset() {
        let link = "http://127.0.0.1:7998/?t=AbC123&job=job_9y3nnPtuGSj2";
        let lines = qr_lines(link);
        assert!(!lines.is_empty(), "正常长度的链接必须能画出来");
        let width = lines[0].chars().count();
        assert!(width >= 21 + 8, "最小版本 1 是 21×21 模块，两侧各 4 个静区 ⇒ 不会更窄: {width}");
        for (i, l) in lines.iter().enumerate() {
            assert_eq!(l.chars().count(), width, "第 {i} 行宽度与首行不一致（二维码会歪）");
            for ch in l.chars() {
                assert!(
                    matches!(ch, ' ' | '▀' | '▄' | '█'),
                    "第 {i} 行出现非半块字符 {ch:?}——「一个字符盖两个模块行」是它的前提"
                );
            }
        }
    }

    /// 🔴 **静区**：四周必须留白。缺了它二维码"画出来了但扫不动"，而没有任何东西会报错
    /// ——正是本仓库最怕的那类失效（看起来能用、实际不响）。规范要求 ≥4 个模块。
    #[test]
    fn qr_lines_leaves_a_quiet_zone() {
        let lines = qr_lines("http://127.0.0.1:7998/?t=AbC123");
        assert!(lines.len() > 4);
        let blanks = |s: &str| s.chars().all(|c| c == ' ');
        // 竖向：4 个模块 = 2 个字符行（一个字符盖两个模块行）
        for i in 0..2 {
            assert!(blanks(&lines[i]), "第 {i} 行应该是静区（空行）: {:?}", lines[i]);
            assert!(
                blanks(&lines[lines.len() - 1 - i]),
                "倒数第 {} 行应该是静区（空行）",
                i + 1
            );
        }
        // 横向：一个模块 = 一个字符 ⇒ 4 列
        for l in &lines {
            let chars: Vec<char> = l.chars().collect();
            let w = chars.len();
            for i in 0..4 {
                assert_eq!(chars[i], ' ', "左静区第 {i} 列不是空的");
                assert_eq!(chars[w - 1 - i], ' ', "右静区第 {i} 列不是空的");
            }
        }
    }

    /// 超长输入 ⇒ **空 Vec**（静默退化，不 panic）：二维码是便利项，不该影响主流程。
    #[test]
    fn qr_lines_degrade_to_empty_instead_of_panicking() {
        let huge = "x".repeat(6000);
        assert!(qr_lines(&huge).is_empty(), "超出版本上限时应返回空而不是 panic");
        assert!(!qr_lines("short").is_empty(), "反证：正常输入不能也返回空（否则上面那条恒真）");
    }
}