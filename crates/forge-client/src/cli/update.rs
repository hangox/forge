//! `forge update`（docs/design/24 九）——让已装好的 CLI 自己连 manager 升级自己。
//!
//! ## 先讲意图
//!
//! 这个命令做的是一件**破坏性**的事：替换用户正在使用的可执行文件。所以它的整体形状不是
//! "下载 → 覆盖"，而是**"先证明新东西是对的，再动旧东西；任何一步失败都不留下中间状态"**。
//! 九.3 那一大段（下载→校验→解压→chmod→清 quarantine→用新二进制自检 → 全部成功之后才停
//! daemon → 才换文件和软链）顺序是固定的，不是可重排的清单——反过来先停 daemon 就会造成
//! "新二进制其实跑不起来，而旧 daemon 已经没了"这种比不更新更糟的状态。
//!
//! ## 两条不与其他命令共享的路径
//!
//! - **manager 地址不走 `ProjectConfig`**（九.1）：`forge update` 不该要求"当前站在某个 forge
//!   项目里"。它读安装脚本写下的 provenance 文件 `~/.forge/install-source.toml`，或
//!   `--manager-url` 显式覆盖。**与构建命令那套读取路径不合并**——合并会重新引入决策 E
//!   已经消解掉的"项目配置漏字段却静默打到另一台 manager"。
//! - **停之前不自动拉起 daemon**：判断"要不要停"时本文件自己连 IPC 端点 + `send_and_receive`
//!   （连不上=没在跑），绝不碰 `ensure_running_and_connect`。"为了停掉 daemon 而先把它拉起来"
//!   是荒谬的，而自动拉起那条路径的存在会让这个荒谬结果变成一个默认行为。
//!   🔴 这条约束管的只是**停之前**：换链、回读校验通过之后，若升级前它确实在跑
//!   （`DaemonStop::Stopped`），本文件会用**新二进制**把它重新拉起来——这不是"为了连它而
//!   拉起"，是把用户升级前就有的状态原样还给他（`daemon::client::ensure_running_and_connect_with`
//!   走的还是那条"连不上就 fork 一个子进程再重连"的实现，只是把 exe 换成了刚落盘的新版本）。
//!   升级前本来就 `WasNotRunning` 时仍然什么都不做——不替用户凭空开一个新习惯。
//!
//! ## 版本号规范化（六.2）
//!
//! `FORGE_VERSION` 有三种实测形态（`v0.9.3` / `v0.7.1-3-g27a08d4[-dirty]` / `0.1.0-unknown`），
//! 所以**任何比较之前必须先规范化**；不匹配严格 `X.Y.Z` 的一律当"开发构建"，默认不参与比较
//! （九.2 第 1 支保护的正是"本仓库的开发者自己"，见十一 场景 7）。
//!
//! ## ⑪ 旧版本目录回收（design/37 §2.3.5）
//!
//! 换链成功且回读校验通过之后，安装根目录里那些**已经不会再被任何路径解析到**的旧版本
//! 目录会被收掉（详细规则见 [`run_version_gc_inner`] 那一节）。它与上面那条"顺序即安全
//! 边界"是同一件事：**只有更新真的完成了，旧版本才成为可回收的**——在这之前它可能还是
//! PATH 上真正被解析到的那个。清理失败**不改变本次升级的结果**，但必须可见。

use std::io::{IsTerminal, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use clap::Args;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::api::ManagerClient;
use crate::api::manager::{ClientLatest, DownloadProgress};
use crate::daemon::protocol::{Request, RequestEnvelope};
use crate::daemon::transport::{IpcEndpoint, IpcStream};
use crate::format::{format_bytes, format_duration, format_throughput};

use super::ExitCode;

/// 等待 daemon 真正退出的上限。取值理由：daemon 的 accept 循环收到 Stop 后同 task 发关闭
/// 信号、进程退出由另一个 task 完成（`daemon/server.rs:268-272` 那段注释），正常是毫秒级；
/// 10 秒足够覆盖机器满载，又不至于让"卡住的 daemon"把一次 `forge update` 挂成假死。
pub(crate) const DAEMON_STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// 轮询 socket 是否已不可连接的间隔。
const DAEMON_POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Args, Debug)]
pub struct UpdateArgs {
    /// 要连的 manager 地址。缺省读安装脚本写下的 `~/.forge/install-source.toml`；
    /// 两者都没有时报错，**不猜默认值**（design/24 九.1）。
    #[arg(long)]
    pub manager_url: Option<String>,
    /// 只对"本地是开发构建"这一档生效：强行按版本号比较一次。
    /// 🔴 **它不覆盖"不许降级"**（九.2 明写不能让同一个 flag 承担两种语义），降级用 `--force-downgrade`。
    #[arg(long)]
    pub force: bool,
    /// 明确允许把本地版本换成 manager 上**更旧**的版本。破坏性更大，所以是独立 flag。
    #[arg(long)]
    pub force_downgrade: bool,
    /// 只**报告**结论：不下载、不停 daemon、不改任何文件（连更新锁都不取——取锁本身就是在
    /// 建文件）。结论走 stdout 的**一行机器可读 token**，退出码**恒 0**（design/37 §3.8）。
    #[arg(long)]
    pub check: bool,
    /// 抑制进度行与成功输出，只保留非零退出码。
    #[arg(long)]
    pub quiet: bool,
}

// ── 版本号：规范化与比较（纯函数，全部可单测）───────────────────────────────────

/// 本地二进制的版本身份。`Dev` 携带**原始串**，报错文案要能原样回显给用户——用户看到
/// `v0.9.6-3-g3641187-dirty` 才知道"哦我跑的是手工构建"，看到 `无法识别的版本` 只会再猜。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LocalVersion {
    /// 规范化后的 `X.Y.Z`（已去掉前导 `v`）。
    Release(String),
    /// 不是严格 semver：带 `-g<sha>` / `-dirty` / `-unknown` 等后缀，或段数不对。
    Dev(String),
}

/// 六.2 的两步规范化：去掉可选前导 `v`；剩下的必须**精确**匹配 `^\d+\.\d+\.\d+$`。
///
/// 🔴 "精确"这一半是有牙齿的：`v1.2.3junk` 必须判成 `Dev`，而不是"取前缀当 1.2.3"。
/// 本仓库刚在 CI 的 tag 正则上栽过同类锚定问题（六.1），这里同一个错型的两个方向都测。
pub(crate) fn normalize_version(raw: &str) -> LocalVersion {
    // 🔴 **不做 trim**：三处实现（本 Rust、manager 侧 TS、CI 侧 bash）必须对同一个串给出同一个
    // 答案。reviewer 用 14 条版本向量三边实测发现：`"v1.2.3 "`（带尾空格）TS 与 bash 都拒绝，
    // 只有我这里多了一步 `.trim()` 会把它当正式版接受——那就是"同一个输入，三边两套结论"，
    // 而它恰好发生在最不该猜的地方（要不要换掉用户正在用的二进制）。
    // 宽松一步的代价是**看不见**的：只有把三边放一起对表才会暴露，单独看 Rust 侧完全合理。
    let stripped = match raw.strip_prefix('v') {
        Some(rest) => rest,
        None => raw,
    };
    match parse_release(stripped) {
        Some(_) => LocalVersion::Release(stripped.to_string()),
        None => LocalVersion::Dev(raw.to_string()),
    }
}

/// `X.Y.Z` → 三元组，任一段溢出 u64 或非纯数字都返回 `None`。
fn parse_release(s: &str) -> Option<(u64, u64, u64)> {
    let mut parts = s.split('.');
    let (a, b, c) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None; // 段数多于 3
    }
    Some((a.parse().ok()?, b.parse().ok()?, c.parse().ok()?))
}

/// 从开发构建版本串里取"它从哪个版本长出来"的基线：`v0.7.1-3-g27a08d4[-dirty]` → `0.7.1`。
///
/// 只有 `--force` 会用到它（九.2 第 1 支）。`parse_release` 的严格判据在这里不能直接用：
/// 严格匹配 `X.Y.Z` 的开发串**必然**匹配不上（否则它就不是开发构建了），照搬会让 `--force`
/// 对真实开发版本串**永远报"无法判断"**——那是把一个设计里明确提供的逃生口做成不可用，
/// 而且失败信息听起来像是用户的问题。
pub(crate) fn dev_base_version(raw: &str) -> Option<String> {
    // 与 `normalize_version` 同一条姿态：**不 trim**（同一个串三边必须同一个结论）。
    let stripped = match raw.strip_prefix('v') {
        Some(rest) => rest,
        None => raw,
    };
    let head = stripped.split(['-', '+']).next()?;
    parse_release(head).map(|_| head.to_string())
}

/// 按数字逐段比较，**不是字符串比较**。
///
/// 字符串比较在这里必然出错且错得安静：`"0.10.0" < "0.9.0"` 成立 ⇒ 一个更新的版本会被判成
/// "manager 落后"，于是第 4 支触发、默认拒绝降级 ⇒ **一次正常的升级永远做不成，而且现象看起来
/// 像是"设计如此"**。这条判据专门有测试。
pub(crate) fn compare_release(a: &str, b: &str) -> Option<std::cmp::Ordering> {
    Some(parse_release(a)?.cmp(&parse_release(b)?))
}

/// 四分支决策（九.2）。**纯函数**：这是整个命令里唯一"用户会照着它做下一步"的判断，
/// 用真实网络测它反而会让四种组合各要一个 manager 状态，测不全还看不出来。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Action {
    /// 第 1 支：开发构建，默认跳过（不带 `--force`）。
    SkipDevBuild { raw: String },
    /// 第 3 支：已经是最新。
    UpToDate { version: String },
    /// 第 2 支：本地 < latest ⇒ 升级。
    Upgrade { from: String, to: String },
    /// 第 4 支：本地 > latest ⇒ **只警告，不动任何文件**。
    WarnManagerBehind { local: String, latest: String },
    /// 第 4 支 + 显式 `--force-downgrade` ⇒ 才允许真的降级。
    Downgrade { from: String, to: String },
}

pub(crate) fn decide(
    local: &LocalVersion,
    latest: &ClientLatest,
    force: bool,
    force_downgrade: bool,
) -> Result<Action> {
    // manager 返回的 latest 自己也要过同一套规范化：它不是 `X.Y.Z` 就是服务端坏了。
    // 不拦的话，一个 `latest="v1.2"` 会流进比较函数并 `None`→被当成"本地更新"，
    // 于是**对着一个坏服务端报"manager 落后"**——那是把对方的缺陷说成自己的结论。
    let latest_version = match normalize_version(&latest.version) {
        LocalVersion::Release(v) => v,
        LocalVersion::Dev(raw) => {
            return Err(anyhow!(
                "manager 的 /v1/client/latest 返回了非规范版本号 `{raw}`（期望 X.Y.Z），拒绝据此做任何替换"
            ));
        }
    };

    let local_version = match local {
        LocalVersion::Dev(raw) => {
            if force {
                // `--force` 只把"开发构建"这一档降级成"照版本号比较"，比较对象仍是原始串里
                // 那个不完整的版本 ⇒ 这里如实告诉用户正在按什么比。
                let Some(base) = dev_base_version(raw) else {
                    return Err(anyhow!(
                        "当前是开发构建 `{raw}`，串里连一个 X.Y.Z 基线都没有；--force 也无法判断该按哪个版本比"
                    ));
                };
                // 明说"按基线比"：不然用户以为 --force 让工具看穿了开发构建，实际是拿
                // `v0.9.6-3-g3641187` 里的 0.9.6 去比——差 3 个提交这个信息被丢掉了，
                // 结论对不对取决于他本地到底改了什么，这一点要让他自己知道。
                tracing::warn!(raw = %raw, base = %base, "开发构建被 --force 按基线版本纳入比较");
                base
            } else {
                return Ok(Action::SkipDevBuild { raw: raw.clone() });
            }
        }
        LocalVersion::Release(v) => v.clone(),
    };

    let ordering = compare_release(&local_version, &latest_version).ok_or_else(|| {
        anyhow!("本地版本号 `{local_version}` 无法按 X.Y.Z 解析，无法安全比较")
    })?;
    use std::cmp::Ordering as O;
    Ok(match ordering {
        O::Less => Action::Upgrade { from: local_version, to: latest_version },
        O::Equal => Action::UpToDate { version: latest_version },
        O::Greater if force_downgrade => Action::Downgrade { from: local_version, to: latest_version },
        O::Greater => Action::WarnManagerBehind { local: local_version, latest: latest_version },
    })
}

/// `forge update --check` 的结论（design/37 §3.8 那张六格表）。
///
/// 🔴 **`token_line()` 是那六个 token 的唯一实现**：闸门判定分落在两处产生结论
/// （平台闸门在 `run()`、位置闸门在 `perform_update_inner` 的 ⓪、版本判定在这里的
/// `from_action`），格式串若也分两处写，早晚会分叉——而分叉的表现是"消费方按
/// `unsupported_platform` 解析、实际收到别的东西"，它不报错、只是让脚本走错分支
/// （本仓库点名的「说了但说错了」）。
///
/// 🔴 **`update_available` 的语义是「有新版本 **且** 这台机器换得动」**，不是「有新版本」。
/// 这不是靠注释维持的：它由 `Self::Unmanaged` / `Self::UnsupportedPlatform` 两个**独立的
/// 变体**保证——闸门不过时产生的是那两个变体，类型上就变不成 `UpdateAvailable`。
/// 因此"一台换不动自己的机器，`--check` 绝不输出 `update_available`"是**结构性**事实，
/// 不依赖谁记得。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CheckReport {
    /// 有新版本 **且** 这台机器换得动（两个条件缺一不可，见上面那段）。
    UpdateAvailable(String),
    /// 已经是最新。
    UpToDate(String),
    /// 开发构建，默认不参与比较（与 `Action::SkipDevBuild` 同一档）。
    DevBuild(String),
    /// 本地比 manager 的 latest 更新 ⇒ 只提示，不动文件。
    ManagerBehind { local: String, latest: String },
    /// 位置闸门不过：跑在安装器管不着的位置（换指针等于什么都没换）。
    Unmanaged(PathBuf),
    /// 平台闸门不过。载荷是 **`${os}-${arch}`**（`std::env::consts::OS` / `ARCH` 原样拼接，
    /// 例如 `linux-riscv64`）——**两段都要留**，见 [`gate_check_report`] 上那段：只带 `os`
    /// 会把"OS 不支持自替换"与"这个架构没有产物"抹成同一句话，而两者的下一步动作完全不同。
    UnsupportedPlatform(String),
}

impl CheckReport {
    /// 六格之一 → stdout 上那一行机器可读 token。**格式逐字照 design/37 §3.8 的表**。
    fn token_line(&self) -> String {
        match self {
            Self::UpdateAvailable(version) => format!("update_available {version}"),
            Self::UpToDate(version) => format!("up_to_date {version}"),
            Self::DevBuild(raw) => format!("dev_build {raw}"),
            Self::ManagerBehind { local, latest } => format!("manager_behind {local} {latest}"),
            Self::Unmanaged(root) => format!("unmanaged {}", root.display()),
            Self::UnsupportedPlatform(platform) => format!("unsupported_platform {platform}"),
        }
    }

    /// `decide()` 的四支 → 四格 token。**调用点在拿到 `Action` 的地方，不在 `decide()` 里**
    /// ——那个函数保持纯净（只把四支判成 `Action`，不碰下载），`--check` 与"真去下载"的差别
    /// 全部落在调用点（design/37 §3.8）。
    fn from_action(action: &Action) -> Self {
        match action {
            Action::SkipDevBuild { raw } => Self::DevBuild(raw.clone()),
            Action::UpToDate { version } => Self::UpToDate(version.clone()),
            Action::Upgrade { to, .. } => Self::UpdateAvailable(to.clone()),
            // 🔴 `Downgrade` 与 `WarnManagerBehind` 归**同一格**（`manager_behind`），因为两者
            //    表达的是**同一个事实**——本地比 manager 新；差别只在"要不要真去降级"，那是
            //    动作/退出码层面的事，不是状态层面的事。带着 `--force-downgrade` 问 `--check`，
            //    答案仍然是"本地比 manager 新"。
            //
            //    🔴 归错格是**语义相反**的错：`Downgrade` 落进 `update_available <更旧的版本>`
            //    会让消费方读成"有新版本可以升"，而事实正好反过来。
            Action::Downgrade { from, to } => {
                Self::ManagerBehind { local: from.clone(), latest: to.clone() }
            }
            Action::WarnManagerBehind { local, latest } => {
                Self::ManagerBehind { local: local.clone(), latest: latest.clone() }
            }
        }
    }
}

// ── 闸门：位置闸门 → 平台闸门，**两条路径共用同一次判定**（design/37 §3.8）──────────────
//
// 为什么不"check 判一次、真升级另判一次"：两个调用点各写一套顺序，早晚会分叉，而分叉的表现
// 恰好是**同一台机器、两条路径、两个理由**——`--check` 说 `unmanaged`、真跑 `forge update`
// 说平台不支持。那是 CLAUDE.md §㉞ 那一族里最坏的一种：不是"什么都不说"，是"说了但说错了"。
// 合成一处之后，这类分歧在**结构上**不可能出现。
//
// 🔴 **顺序是「位置闸门 → 平台闸门」，而且必须排在 `acquire_update_lock` 与
// `resolve_manager_url` 之前**（两个都是实测换来的，不是风格）：
// - `acquire_update_lock` 会先 `create_dir_all` 再 `create_new` ⇒ 放在它后面，一台位置不对
//   的机器会**先被建出一个安装根目录、再被拒**（"不改任何文件"当场破功）；
// - 最典型的 `unmanaged` 场景就是「`cargo build` 出来的开发构建 + 从没跑过安装器」⇒
//   `~/.forge/install-source.toml` 不存在 ⇒ 排在 `resolve_manager_url` 后面的话会先撞
//   "找不到 install-source"（退出 2），`unmanaged <install_root>` **永远打不出来**
//   （而 A5 正要在这台机器上验）。
// 两者的输入（`home` / `layout` / `current_exe`）本来就在 `resolve_manager_url` 之前就位，
// 所以这个提前是免费的：两个判定都是纯本地、零网络、零写盘。

/// 闸门判定的结果。`Pass` 之外每一格都同时承载两件事：**给用户看的拒绝文案**（真升级路径用）
/// 和**它是哪一格 `--check` token**（见 [`gate_check_report`]）。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum GateOutcome {
    Pass,
    /// 位置闸门：当前执行文件不在安装器管得着的位置。
    Unmanaged(String),
    /// 平台闸门（两层合一）：这台平台换不动自己，或没有产物可下。
    Platform(String),
}

impl GateOutcome {
    /// 拒绝文案（`Pass` 时为 `None`）。
    fn refusal(&self) -> Option<&str> {
        match self {
            Self::Pass => None,
            Self::Unmanaged(text) | Self::Platform(text) => Some(text),
        }
    }
}

/// 位置闸门 → 平台闸门一 → 平台闸门二。三格全是纯本地判定：**零网络、零写盘**。
///
/// `os` / `arch` 由调用方给（生产传 `std::env::consts::OS` / `ARCH`），而不是函数内读编译期
/// 常量：**"未声明平台"这一格必须可注入**——能跑测试的宿主永远是受支持的那三个，不给注入点
/// 就只能靠人工验（这正是上一版把它放在 `UpdateRun` 里想解决、但那个位置又违反上面那条顺序
/// 要求的问题）。
fn gate_check(current_exe: &Path, layout: &Layout, os: &str, arch: &str) -> GateOutcome {
    if !exe_is_managed(current_exe, layout) {
        return GateOutcome::Unmanaged(unmanaged_refusal(current_exe, &layout.install_root));
    }
    // 闸门一：这台平台**换得动自己吗**。
    if let SelfReplaceSupport::Unsupported(reason) = self_replace_support_for(os) {
        return GateOutcome::Platform(reason);
    }
    // 闸门二：这台平台**有没有产物可下**。两层挡的不是同一件事（见 `release_platform_for`
    // 上面那张表），但对 `--check` 的消费方结论是同一句："这台平台上别指望自动升级"。
    match release_platform_for(os, arch) {
        Ok(_) => GateOutcome::Pass,
        Err(err) => GateOutcome::Platform(format!("{err:#}")),
    }
}

/// 闸门判定 → `--check` 的 token 格。`Pass` ⇒ `None`（闸门不拦，继续往下问版本）。
///
/// 🔴 与 [`gate_check`] 是**同一次判定**的两种呈现，不是两份判定。
///
/// 🔴 **平台那一格必须带 `${os}-${arch}` 两段，不能只带 `os`**（design/37 §3.8 的
/// `<platform>`）：平台闸门挡的是**两件不同的事**——"这个 OS 没有自替换机制"与"这个架构没有
/// 发布产物"。只报 `os` 会把两者抹成同一句话：一台无发布产物的架构（如 `linux-riscv64`）
/// 会看起来像整个 OS 不受支持，而两者的**下一步动作完全不同**（换平台 vs 补构建目标）。
/// ⇒ `arch` 在 `gate_check` 里已经拿到了，**必须传过来**，不能在这一层丢掉。
///
/// ⚠️ 这个串是 `std::env::consts::OS`-`ARCH` 的**原样拼接**，**不是** `release_platform_for`
/// 的产物名（如 `macos-arm64` / `macos-x86_64` / `linux-x86_64` / `windows-x86_64`）。两者不要互相
/// "归一"：后者在"没有产物"这一支上**根本不存在**（这正是这条路要走到的分支）。
fn gate_check_report(
    gate: &GateOutcome,
    layout: &Layout,
    os: &str,
    arch: &str,
) -> Option<CheckReport> {
    match gate {
        GateOutcome::Pass => None,
        GateOutcome::Unmanaged(_) => Some(CheckReport::Unmanaged(layout.install_root.clone())),
        GateOutcome::Platform(_) => {
            Some(CheckReport::UnsupportedPlatform(format!("{os}-{arch}")))
        }
    }
}

/// 位置闸门的**唯一判据**。
///
/// ⚠️ Windows 的判据刻意**比 unix 严**（2026-09-14 批次 4）：unix 只要求"在安装根目录之下"
/// （换的是根目录下那条软链，跑在子目录里照样换得动）；Windows 换的是 `current` **指针**，
/// 所以必须**恰好**跑在 `<root>\versions\<版本>\forge.exe` 上——跑在别处（手工复制的 exe、
/// 开发构建）翻指针等于什么都没换，而"翻完指针、报告成功、当前进程还是旧的"是**静默**的。
/// 判据本身是平台无关的纯函数（`windows_managed_exe_version` 有在 macOS 上跑的单测）。
///
/// 抽出来是因为它有**两个调用点**：`run()` 里 `gate_check` 的第一格（两条路径共用），与
/// `perform_update_inner` 的 ⓪（给绕过 `run()` 直接调本函数的调用方保的不变量）。两处各写
/// 一遍 `cfg!(windows)` 分派的话，分叉方向恰好是"`--check` 说换得动、升级说换不动"。
fn exe_is_managed(current_exe: &Path, layout: &Layout) -> bool {
    if cfg!(windows) {
        windows_managed_exe_version(current_exe, &layout.install_root).is_some()
    } else {
        layout_owns_exe(current_exe, &layout.install_root)
    }
}

/// 位置闸门不过时给用户看的那段话。**唯一文本**（`run()` 与 ⓪ 共用，改一处即可）。
fn unmanaged_refusal(current_exe: &Path, install_root: &Path) -> String {
    // 用法档而不是 Infra：这条拒绝跟"当前二进制在哪"这个事实绑定，重试一百次也一样。
    // 🔴 2026-09-16 改过：两句话**都已过期**——批次 4 已落地受管布局（`versions\<版本>\forge.exe`
    // + `current` 指针 + `bin\forge.cmd` 垫片），所以"v1 是 portable single-file / 稳定入口与自动
    // 更新属于后续增强"不成立；而更糟的是它给的**下一步动作是错的**：叫人"下载新 exe 手工替换"
    // 会把人**再次**放到受管根目录之外，下次跑 `forge update` 撞同一堵墙，而照它现在的写法
    // 用户还会以为是"功能没做"。⇒ 正确的下一步是**用安装器装一遍**（它落在受管位置。
    let guidance = if cfg!(windows) {
        "这个位置不受自更新管理。要用 `forge update`，请先用安装器装一遍：\
         `forge-cc-plugin/skills/forge/install-forge.ps1`（装到 \
         `%LOCALAPPDATA%\\Programs\\forge\\versions\\<版本>\\forge.exe`，\
         并建立内容固定的 `bin\\forge.cmd` 入口），之后从「那个入口」调用；\
         手工复制一份 exe 不会建立版本指针，也就无法自更新。"
    } else {
        "开发构建请继续用 cargo build / 直接跑本地二进制；需要用 forge update 请先使用受管理的 CLI 分发路径。"
    };
    format!(
        "当前执行文件 {}\n  不在自更新管理的位置 {} 之下，forge update 拒绝执行——\n  \
         在这种位置切换版本指针不会改变用户实际调用的文件。\n  \
         {guidance}",
        current_exe.display(),
        install_root.display()
    )
}

// ── 安装布局（design/24 九.3：只管理 ~/.local 这套由安装器维护的形态）────────────

/// 安装器维护的三件套。字段分开存，是为了让"当前 exe 是不是落在本安装器管理的位置"这个
/// 闸门可单测——它拒绝的代价是"用户下次 PATH 解析到的还是旧的"，属于最难自查的那类困惑。
#[derive(Debug, Clone)]
pub(crate) struct Layout {
    /// unix：`~/.local/lib/forge/`；windows：`%LOCALAPPDATA%\Programs\forge`——每个版本一个子目录。
    pub install_root: PathBuf,
    /// unix：`~/.local/bin/forge`（用户 PATH 上的那个软链）；windows：`bin\forge.cmd`（垫片，
    /// `forge update` 从不写它）。
    pub link: PathBuf,
    /// 🔴 **形态由"怎么造出来的"决定，不由宿主 OS 决定**（`cfg!(windows)`）。
    ///
    /// 第一版用的是 `cfg!(windows)`，被自己的测试当场抓住：在 macOS 上构造一个 Windows 布局，
    /// `versioned_binary` 却给出 unix 形状——**同一份布局里两条路径互相矛盾**。这个字段把
    /// "形状"和"布局"绑成一个不可分割的事实：拿到一个 `Layout`，它的每条路径都来自同一套约定，
    /// 没法出现"半 unix 半 windows"的布局（那正是本仓库最怕的静默失效：装到 A 处、找在 B 处）。
    windows_layout: bool,
}

impl Layout {
    /// 从家目录推导。**故意不读 `$HOME` 之外的任何配置**：布局由安装脚本定义，
    /// 读法多一处就会多一种"安装时是一种、升级时以为另一种"的分叉。
    pub(crate) fn from_home(home: &Path) -> Self {
        Self {
            install_root: home.join(".local/lib/forge"),
            link: home.join(".local/bin/forge"),
            windows_layout: false,
        }
    }

    /// Windows：`%LOCALAPPDATA%\Programs\forge`（安装器约定，见
    /// `forge-cc-plugin/skills/forge/install-forge.ps1`）。
    ///
    /// `link` 在 Windows 上是那条**内容固定**的垫片 `bin\forge.cmd`：`forge update` **从不写它**
    /// （它不随版本变，所以也不会被"正在运行"锁住），放在这里只是让日志/闸门有个名字。
    pub(crate) fn windows_from_local_appdata(base: &Path) -> Self {
        let install_root = base.join("Programs").join("forge");
        Self {
            link: install_root.join("bin").join("forge.cmd"),
            install_root,
            windows_layout: true,
        }
    }

    /// 按**当前平台**推导布局。`base` 是家目录；Windows 上再换算成 `%LOCALAPPDATA%`。
    ///
    /// 两个平台的形态不同，但"哪一个是当前版本"这件事在两边都是**一个可原子替换的小指针**：
    /// unix 是 PATH 上那条软链，Windows 是 `current` 文件——`forge update` 换的永远只是它。
    pub(crate) fn for_current_platform(home: &Path) -> Self {
        if cfg!(windows) {
            Self::windows_from_local_appdata(&local_appdata_dir(home))
        } else {
            Self::from_home(home)
        }
    }

    pub(crate) fn versioned_binary(&self, version: &str) -> PathBuf {
        versioned_binary_path(&self.install_root, version, self.windows_layout)
    }

    /// unix 布局的 **live 真身**：`~/.local/lib/forge/forge`——**路径里不带版本号**。
    ///
    /// 🔴 这是本次改动（docs/design/37 §2.3）的核心。macOS 15+ 的本地网络隐私（LNP）把
    /// 「这个程序有没有被授权访问本地网络」记在 **(可执行文件路径, 签名标识)** 上，而**路径指
    /// 解析后的真身路径、不是软链**（实测：`/opt/homebrew/bin/tmux` 是软链，系统记的是
    /// `Cellar/tmux/<版本>/…` 那条真身，所以两个版本就是两条记录）。
    /// ⇒ 版本化落点 = 每次升级换一条记录 = **重新弹一次授权框**；而点过一次「不允许」的条目
    /// 在系统设置里点不动（docs/design/35 F14）⇒ 升级必须**原地替换同一个路径**。
    ///
    /// ⚠️ Windows 上没有这个形状（它用 `versions/<版本>/forge.exe` + `current` 指针），
    /// 调这个函数是编程错误 ⇒ **断言级报错，不做静默回退**：回退会造出"以为换了 live、
    /// 其实换了别处"这种最难查的静默失效（本模块最怕的形状）。
    pub(crate) fn live_binary(&self) -> PathBuf {
        assert!(
            !self.windows_layout,
            "live_binary() 只在 unix 布局上有定义；Windows 走 versioned_binary() + `current` 指针"
        );
        self.install_root.join("forge")
    }

    /// 新版本先落这里，**自检通过之前绝不碰 live**（顺序见 `perform_update_inner` 的注释）。
    pub(crate) fn staging_dir(&self, version: &str) -> PathBuf {
        assert!(!self.windows_layout, "staging_dir() 只在 unix 布局上有定义");
        self.install_root.join("staging").join(version)
    }

    /// [`Self::staging_dir`] 里那个可执行文件。
    pub(crate) fn staging_binary(&self, version: &str) -> PathBuf {
        self.staging_dir(version).join("forge")
    }

    /// 归档根目录：`~/.local/lib/forge/versions/`。
    pub(crate) fn versions_dir(&self) -> PathBuf {
        assert!(!self.windows_layout, "versions_dir() 只在 unix 布局上有定义");
        self.install_root.join("versions")
    }

    /// 归档里那份 live 的硬链接：`versions/<归档名>/forge`。
    pub(crate) fn archive_binary(&self, archive_name: &str) -> PathBuf {
        self.versions_dir().join(archive_name).join("forge")
    }

    /// 指向"当前版本"的那个**小元数据文件**（Windows）。unix 上没有这个东西（用软链）。
    ///
    /// ⚠️ unix 布局上调它返回的路径不会有任何东西去写/读它——调用点（`perform_update` 的
    /// 平台分派）已经按形态分开，所以这里不额外加断言：真要有人拿 unix 布局去写 `current`，
    /// 那是个显式的代码错误，而不是"看起来成功的静默失效"。
    pub(crate) fn current_pointer_path(&self) -> PathBuf {
        self.install_root.join("current")
    }

    /// 跨进程更新锁（九.3）：`~/.local/lib/forge/.update.lock`。
    pub(crate) fn lock_path(&self) -> PathBuf {
        self.install_root.join(".update.lock")
    }
}

/// 版本目录里那个真实可执行文件的路径。**两个平台的形状不同，而且这个差异是必须的**：
/// - unix：`<root>/<版本>/forge`（安装器写的；`~/.local/bin/forge` 软链指向它）
/// - windows：`<root>/versions/<版本>/forge.exe`——⚠️ 多一层 `versions/`，因为根目录下还要放
///   `current` 与 `bin/`；而 `forge.exe` 这个扩展名是 Windows 的可执行语义（没有它 `.exe`
///   就不是"可执行"）。⇒ 判"是不是安装器管的那份"的 `windows_managed_exe_version` **也是按
///   这个形状**判的，两处必须一致（改了这里必须改那里，反之亦然）。
///
/// 拆成"吃一个 `windows_layout` 布尔的纯函数"是为了让**两个形状在任何平台上都能被测到**：
/// 写成 `cfg!(windows)` 的话，macOS 上的测试永远看不到 Windows 那一支，而这里恰恰是
/// "装到哪"这个契约的唯一落点（同 `release_platform_for` 拆开的理由，模块内已有先例）。
fn versioned_binary_path(install_root: &Path, version: &str, windows_layout: bool) -> PathBuf {
    if windows_layout {
        install_root.join("versions").join(version).join("forge.exe")
    } else {
        install_root.join(version).join("forge")
    }
}

/// `%LOCALAPPDATA%`；拿不到时退回 `<home>/AppData/Local`（Windows 的既有默认布局）。
///
/// 为什么不直接用 `dirs::data_local_dir()`：那条路读的是系统 API，**测试注入不了**——而
/// "布局从哪来"正是最需要被测住的一件事（注入 `base` 让测试可以把安装根目录指到 tmp）。
fn local_appdata_dir(home: &Path) -> PathBuf {
    // let-chain（edition 2024）：写成嵌套 `if` 会被 clippy 的 collapsible_if 拦下。
    if cfg!(windows) && let Some(dir) = dirs::data_local_dir() {
        return dir;
    }
    home.join("AppData").join("Local")
}

/// 当前正在执行的可执行文件是否落在本安装器维护的目录里。不是就拒绝执行。
///
/// 🔴 两边都先 canonicalize：`$HOME` 本身可能是 symlink（十一 场景对 skill 侧也提了同一条），
/// 只比字面路径会**把装对了的机器判成没装对**，然后拒绝一次本该成功的升级。
///
/// ⚠️ **这条判据只管 unix 那一半**。Windows 的位置闸门用 [`windows_managed_exe_version`]，
/// 判据**更严**：不只要求"在安装根目录之下"，而是要求路径**恰好**是
/// `<root>/versions/<版本>/forge.exe`。理由：Windows 上换的是 `current` 指针，跑在别处
/// （手工复制的 exe、开发构建）翻指针等于什么都没换，而"翻完报成功、当前进程还是旧的"是
/// **静默**的；unix 换的是根目录下那条软链，跑在子目录里照样换得动，所以那边前缀判据就够。
/// ⇒ 两处判据的松紧**必须有差别**，不要"统一"成同一个。
pub(crate) fn layout_owns_exe(current_exe: &Path, install_root: &Path) -> bool {
    let exe = current_exe.canonicalize().unwrap_or_else(|_| current_exe.to_path_buf());
    let root = install_root.canonicalize().unwrap_or_else(|_| install_root.to_path_buf());
    exe.starts_with(&root)
}

// ── provenance 文件（九.1）─────────────────────────────────────────────────────

/// `~/.forge/install-source.toml`——**只回答"这台机器当初是从哪个 manager 装的"**。
#[derive(Debug, Clone, serde::Deserialize, PartialEq, Eq)]
// 🔴 **不加 `rename_all`**：安装核心（`forge-cc-plugin/skills/forge/install-core.sh` 步骤 9）
// 写的是 `manager_url = "…"` / `channel = "stable"`，与设计 24 §九.1 的示例逐字一致。
// 这边改成 camelCase 就等于"两个实现读不到对方写的文件"，而现象是"provenance 文件不存在"
// ——会被用户读成"我没装过"，跟真实原因（键名不匹配）毫无相似处。测试里那条 fixture
// 就是照安装核心实际写出的字节造的，所以这个错能被测试抓住。
pub(crate) struct InstallSource {
    pub manager_url: String,
    /// 本轮只有 `stable`。字段留着是**如实反映安装脚本写了什么**，不参与选路：
    /// `latest` 端点目前没有 channel 维度（五.1），拿它去拼 URL 就是凭空造机制。
    #[serde(default)]
    pub channel: Option<String>,
}

/// 解析出要连的 manager 地址。`--manager-url` 优先；否则读文件；**都没有就报错指路，不猜**。
pub(crate) fn resolve_manager_url(
    explicit: Option<&str>,
    source_path: &Path,
) -> Result<(String, Option<String>)> {
    if let Some(url) = explicit {
        return Ok((url.trim_end_matches('/').to_string(), None));
    }
    let raw = match std::fs::read_to_string(source_path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(anyhow!(
                "找不到 {}，无法知道本机当初是从哪个 manager 安装的。\n  \
                 二选一：\n  \
                 · 显式指定：forge update --manager-url https://<manager 地址>\n  \
                 · 或者用安装脚本重装一次（它会写这个文件）\n  \
                 （自己 cargo build 出来的二进制不在自更新的管理范围内，见 design/24 九.3）",
                source_path.display()
            ));
        }
        Err(err) => return Err(err).context(format!("读取 {} 失败", source_path.display())),
    };
    let source: InstallSource =
        toml::from_str(&raw).context(format!("解析 {} 失败", source_path.display()))?;
    Ok((source.manager_url.trim_end_matches('/').to_string(), source.channel))
}

// ── 下载校验（九.3 前半：证明新东西是对的）─────────────────────────────────────

/// 校验 gzip 字节的 sha256 并解压。
///
/// 🔴 校验的是**下载到的 gzip 字节**（与七.4/CI 打包侧同口径），不是解压后的产物——算错对象
/// 时两边永远对不上，而失败现象是一次普通的"校验不通过"，看不出是口径错。
/// 比较大小写不敏感（服务端可能给 `ABC…`）。
pub(crate) fn verify_and_gunzip(gz: &[u8], expected_sha256: &str) -> Result<Vec<u8>> {
    let mut hasher = Sha256::new();
    hasher.update(gz);
    let got = format!("{:x}", hasher.finalize());
    if !got.eq_ignore_ascii_case(expected_sha256.trim()) {
        // 两个 hash 都要打出来：只说"不一致"的话，用户没法判断是截断（前缀相同）还是完全错。
        return Err(anyhow!(
            "sha256 校验不通过，已放弃替换（未改动任何文件）。\n  \
             期望（响应头）：{expected_sha256}\n  \
             实算（{} 字节）：{got}",
            gz.len()
        ));
    }
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(gz)
        .read_to_end(&mut out)
        .context("解压下载内容失败（gzip 流不完整？）")?;
    if out.is_empty() {
        return Err(anyhow!("解压后是 0 字节——不可能是可执行文件，放弃"));
    }
    Ok(out)
}

/// 自检时 execve 失败的**重试上限**（判据见 `should_retry`）。
const SELF_CHECK_RETRY_LIMIT: u32 = 4;

/// 整个自检（含全部重试）的墙钟上限。
///
/// 🔴 它防的不是"对方慢"，是**我们自己把重试上限改坏**：`should_retry` 一旦被写成
/// `attempt < u32::MAX` 之类，`self_check` 会一直挂到 CI 全局超时被掐断——日志断在半途、
/// 看不出原因。有它则变成一条当场可见、说得清原因的报错。
/// 形态照 `crates/forge-runner/tests/cli_args.rs:145-162`：那里把"进程挂死"翻译成
/// 「5 秒内没有退出」的红灯，同一条纪律（把挂死翻译成明确的红灯，而不是让它静默地挂着）。
const SELF_CHECK_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

/// 这次 execve 失败**该不该**退避重试。
///
/// 抽成纯函数不只是为了好读：**「哪些 error kind 会被重试」是一条决策性质，而它的行为侧
/// 在 macOS 上结构性测不到**——macOS 的 execve 不被写句柄挡住（实测 `self_check` 直接
/// 返回 `Ok`），那边永远走不到这条分支。纯函数不碰 IO ⇒ 任何平台都能断言这条决策本身；
/// 真正需要 Linux 的只剩"ETXTBSY 会不会真的发生"那一层，由两条
/// `#[cfg(target_os = "linux")]` 的行为测试兜着。
///
/// ⚠️ `attempt` 是**已经失败过的次数**（0 = 这是第一次失败）。上界是硬的：改大它不会让
/// 自检更耐受，只会让真错误晚 30 秒才报——`SELF_CHECK_DEADLINE` 会先把它拦下。
fn should_retry(kind: std::io::ErrorKind, attempt: u32) -> bool {
    kind == std::io::ErrorKind::ExecutableFileBusy && attempt < SELF_CHECK_RETRY_LIMIT
}

/// 把 `--version` 跑起来（含 ETXTBSY 退避重试）。退出码与版本核对留在 `self_check` 里，
/// 这样"重试"的边界只在这个函数里，而"报出去的到底是什么错"仍然只有一条路径。
async fn spawn_version_check(path: &Path) -> Result<std::process::Output> {
    let mut attempt: u32 = 0;
    loop {
        let mut cmd = tokio::process::Command::new(path);
        // ⚠️ 没有它，超时只会 drop 掉"等待"这个 future，子进程会留下来——每次超时泄漏一个。
        cmd.arg("--version").kill_on_drop(true);
        match cmd.output().await {
            Ok(output) => return Ok(output),
            Err(err) if should_retry(err.kind(), attempt) => {
                attempt += 1;
                tracing::warn!(
                    path = %path.display(),
                    attempt,
                    limit = SELF_CHECK_RETRY_LIMIT,
                    "自检 execve 撞上 ETXTBSY（并发 fork 持有写句柄的固有竞态），短暂退避后重试"
                );
                tokio::time::sleep(std::time::Duration::from_millis(2 * u64::from(attempt))).await;
            }
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("执行新二进制自检失败：{}", path.display()));
            }
        }
    }
}

/// 用**刚下载下来的那个文件**跑一次 `--version`，并且要求它报出的版本就是我们要装的那个。
///
/// 🔴 不能只看"退出码 0"：一个能跑起来的错版本二进制是这次更新最坏的产物——它会立刻把
/// `latest` 又算成新值，把下一次 `forge update` 的判断也带偏。
pub(crate) async fn self_check(path: &Path, want_version: &str) -> Result<()> {
    // 🔴 为什么这里要对 ETXTBSY 重试（2026-09-12 在 Linux 容器里实测得出，不是推测）：
    //
    // `execve(2)` 对「还有进程持着写句柄」的文件返回 `ETXTBSY`（errno 26，
    // `/usr/include/asm-generic/errno-base.h:30: #define ETXTBSY 26`）。**那个进程不必是本进程**：
    // `fork(2)` 会把父进程的 fd 表复制给子进程 ⇒ **只要本进程里有任何一个线程在 spawn 子进程**，
    // 那一瞬间本进程刚为 `write_binary_atomically` 打开的写 fd 就会在子进程里多出一份；
    // 在子进程 execve 完成（CLOEXEC 生效）之前，这个文件就是「正被写」，
    // 于是**本线程**对它的 execve 撞上就 ETXTBSY。
    //
    // 这是多线程进程里「fork+exec」与「写文件+exec」并发的**固有竞态**，不是本模块的 bug：
    // 写句柄在 `write_binary_atomically` 里已显式 `drop`，tmp 路径也按 pid+序号隔离过。
    // 触发概率与并发度正相关（CI 上 `cargo test --workspace` 是多线程跑的）——
    // 实测 `--test-threads=64` 时 3 次命中 1 次、`=200` 时 3 次命中 2 次（且每次挂的是**不同**测试），
    // 而低并发下 5 次全绿。CI 上两次失败的错误文本一字不差、受害者每次都换，正是这个形状。
    //
    // 修法：**只对 ETXTBSY 做有限次短暂退避重试**。竞态窗口是微秒级的，退避几毫秒即可越过；
    // 其它错误（ENOENT/EACCES/ENOEXEC/ENOMEM…）**一律原样报出去**——
    // 用重试盖住真问题，正是本仓库点名要避免的「把会响的东西改成不响」。
    // ⚠️ 若 ETXTBSY 持续存在（真的有人一直持着写句柄），重试耗尽后照旧报错，不会被掩盖。
    //
    // ⚠️ 实测边界：**macOS 上这套竞态不复现**——execve 一个被写句柄打开着的文件照样成功
    // （本机实测 `self_check` 直接返回 `Ok`，连 errno 都没有）。所以这段重试实际只在 Linux 上
    // 生效（CI 与 runner 都是 Linux）；在 macOS 上永不触发，无副作用。
    let checked = tokio::time::timeout(SELF_CHECK_DEADLINE, spawn_version_check(path)).await;
    let output = match checked {
        Ok(result) => result?,
        Err(_elapsed) => {
            return Err(anyhow!(
                "自检在 {} 秒内没有结束（上限见 `SELF_CHECK_DEADLINE`）——最可能是重试上限被改坏了；\
                 也可能是这个文件一直执行不起来。两种都不是「再等等就好」，所以当场失败，\
                 而不是继续挂着直到 CI 全局超时把日志掐断在半途",
                SELF_CHECK_DEADLINE.as_secs()
            ));
        }
    };
    if !output.status.success() {
        return Err(anyhow!(
            "新二进制跑 `--version` 退出码非零（{}）：{}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    // 自检输出形如 `forge v0.9.7`；按规范化后的值比，不被 `v` 前缀差异骗过。
    let reported: Vec<String> = stdout
        .split_whitespace()
        .filter_map(|tok| match normalize_version(tok) {
            LocalVersion::Release(v) => Some(v),
            LocalVersion::Dev(_) => None,
        })
        .collect();
    if !reported.iter().any(|v| v == want_version) {
        return Err(anyhow!(
            "新二进制自称 `{}`，与期望装的 {want_version} 不一致——拒绝用它替换",
            stdout.trim()
        ));
    }
    Ok(())
}

// ── daemon：停了 ≠ 退出了（九.3）───────────────────────────────────────────────

/// 结果区分三种，因为**用户下一步动作不同**——这是 §㉞ 那条"各路径的原因与下一步要一致"。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DaemonStop {
    /// 根本没在跑（socket 连不上）：不是错误，继续更新。
    WasNotRunning,
    /// 发过 Stop 并且确认 socket 已经不可连接。
    Stopped,
}

/// 停 daemon 并**等它真的退出**，判据是 IPC socket 不可连接，不是 stop 的 ack。
///
/// 为什么不能信 ack：`daemon/server.rs` 是先 `write_all`+`flush` 把 `{ok:true}` 交给内核、
/// 再在同一个 task 里发关闭信号触发 `break`，而进程真正退出是**另一个 task** 响应这个信号。
/// "客户端收到响应"与"进程已退出"之间没有任何保证——见 `server.rs:268-272` 的注释。
///
/// 超时=明确失败（九.3）：返回 `Err`，调用方必须中止，不切文件不切软链。
pub(crate) async fn stop_daemon_and_wait(
    sock_path: &Path,
    timeout: Duration,
) -> Result<DaemonStop> {
    // 🔴 第一次 connect 同时承担两件事："要不要去停它"和"它是不是已经没了"——**只用一次
    // 连接、一套判据**（`socket_is_gone_error`）。分两次问（先探一次再连一次）有两个害处：
    // 对只 accept 一次的进程会把那次 accept 白白吃掉；更要紧的是同一件事长出两个判据，
    // 而这两个判据的默认方向会各自漂——上一版就是这么把 fail-open 引进来的。
    // 用户可见的地址用 `IpcEndpoint::display()`（unix：socket 路径；windows：派生的管道名）——
    // 直接把 `sock_path` 打给 Windows 用户会显示一个**根本不存在的文件路径**（那里不落盘），
    // 那是 §㉞ 那一族"说了但说错了"：他会去找那个文件。
    let endpoint = IpcEndpoint::from(sock_path);
    let address = endpoint.display();
    let stream = match IpcStream::connect(&endpoint).await {
        Ok(stream) => Some(stream),
        Err(err)
            if socket_is_gone_error(
                &err,
                ipc_address_is_backed_by_a_listener_endpoint(sock_path),
            ) =>
        {
            None
        }
        // 认不出的错误（EACCES / ENOTSOCK / 权限外的任何形态）⇒ **不猜"它没在跑"**。
        // 这条路径以前算"没在跑"并继续换软链；现在按中止处理：说不清的时候什么都不改。
        Err(err) => {
            // 判据一个字不改，只补诊断：真机演示撞到过一种"根本不是 daemon 的问题"的
            // 认不出的失败——`$HOME` 太深时 `daemon.sock` 全路径超过 unix socket 的
            // `sun_path` 上限，`connect` 在系统调用入口就回来了，压根没到"对端在不在"。
            // 这种时候把人指向"去处理卡住的 daemon"是**一句错话**（§㉞：说了但说错了，
            // 比沉默更坏——他会去杀一个不存在的进程）。所以路径确实超限时换一句准确的。
            let hint = path_length_hint(sock_path);
            return Err(anyhow::Error::new(err).context(format!(
                "无法判断 daemon 是否在跑（连接 {} 得到认不出的错误），按「还没停」处理并中止更新——\n  \
                 宁可不改，也不在不知道有没有人正在执行构建时换掉它用的文件{}\n  \
                 （本轮没有改动任何文件，也没有切软链；现用的 `forge` 仍是旧版本）",
                address,
                match &hint {
                    Some(h) => format!("。\n  ⚠ 另外：这个路径长 {} 字节，已达/超过 unix socket 的路径上限（macOS 104 / Linux 108）——\n    也就是说 connect 根本没走到「对端在不在」就被系统拒了，**不是 daemon 卡住**。\n    换一个更短的 HOME（或直接用安装脚本重装）即可。", h),
                    None => String::new(),
                }
            )));
        }
    };
    let Some(mut stream) = stream else {
        return Ok(DaemonStop::WasNotRunning);
    };

    // 发 stop，**带超时**。以前这一步没有上界：daemon 接受了连接但不回话时，
    // `send_and_receive` 会永久等一个 `\n` ⇒ 整个 `forge update` 挂死在那里，
    // 而设计里那句"带超时"当时只加在了等待退出的循环上。
    // 发成功与否都不改变下一步：一律去等"socket 真的不可连接"这个客观事实。
    let sent = matches!(
        tokio::time::timeout(timeout, crate::daemon::server::send_and_receive(&mut stream, &RequestEnvelope::new(Request::Stop))).await,
        Ok(Ok(_))
    );
    drop(stream);
    if !sent {
        tracing::warn!(sock = %sock_path.display(), "stop 请求未在超时内得到应答，改为等 socket 不可连接来确认");
    }

    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if !socket_reachable(sock_path).await {
            return Ok(DaemonStop::Stopped);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(anyhow!(
                "daemon 在 {timeout:?} 内没有退出（IPC 端点 {} 仍可连接）。\n  \
                 已**中止本次更新**：没有换文件、没有换软链，现在的 `forge` 仍是原来那个可用版本。\n  \
                 请先处理这个卡住的 daemon 进程（`forge daemon status`，必要时手动结束），再重跑 forge update",
                address
            ));
        }
        tokio::time::sleep(DAEMON_POLL_INTERVAL).await;
    }
}

/// "这个 connect 错误说明对面已经不在了"——**全站唯一一处**这个判断，且必须**连同
/// "那个路径到底是不是 socket"这个事实一起看**。
///
/// 🔴 CI #188 在 Linux 上抓到的就是这里：`AF_UNIX connect()` 打到一个**普通文件**时，
/// Linux 回 `ECONNREFUSED`，macOS 回 `ENOTSOCK`。旧实现只看错误码 ⇒ Linux 上"socket 路径
/// 被一个垃圾文件占着"会被判成"daemon 不在了" ⇒ 走 `WasNotRunning` 继续换二进制和软链，
/// 而本模块写下的性质恰恰是"认不出来时必须当作还活着、必须中止"。
/// macOS 上永远测不出来 ⇒ 这条修复必须两种平台各一条用例，并且必须在 Linux 容器里跑一次。
fn socket_is_gone_error(err: &std::io::Error, address_is_listener_endpoint: bool) -> bool {
    match err.kind() {
        // 名字不存在：确实没有 daemon 的端点在那儿。
        std::io::ErrorKind::NotFound => true,
        // 只有"这个名字背后本来就有一个监听端点"时，ConnectionRefused 才意味着
        // "端点还在、监听者已消失"。
        std::io::ErrorKind::ConnectionRefused => address_is_listener_endpoint,
        _ => false,
    }
}

/// `socket_is_gone_error` 的第二个参数："这个地址是不是**确实被一个监听端点占着**"。
///
/// - **unix**：命名地址就是文件系统里的一条 socket 文件，`metadata` 跟着 symlink 走，
///   读不到/不存在都算"不是"（`is_socket` 在 `std::os::unix::fs::FileTypeExt` 上，
///   不是 `FileType` 的内在方法）。
/// - **windows**：命名管道**没有文件系统实体**（见 `windows_transport.rs` 文件头），
///   "这个地址背后是不是个端点"在管道这一层不可观测。这里返回 `true` 是**有意的保守
///   方向**：`ConnectionRefused` 在管道上意味着"名字在、没有空闲实例"（`ERROR_PIPE_BUSY`
///   一类），把它算作"监听端点还在"⇒ 不判成 `WasNotRunning` ⇒ 中止更新而不是去换二进制。
///   认不出的错误码在本函数之外的 `_ => false` 分支里同样一律按"还活着"处理，两个方向一致。
#[cfg(unix)]
fn ipc_address_is_backed_by_a_listener_endpoint(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.file_type().is_socket())
}

#[cfg(not(unix))]
fn ipc_address_is_backed_by_a_listener_endpoint(_path: &Path) -> bool {
    true
}

/// unix `sockaddr_un.sun_path` 的字节上限（macOS 104 / Linux 108，含结尾 NUL）。
///
/// 只在 unix 上有意义——**这不是"暂时没做 windows"，是这条限制在 Windows 上不存在**：
/// 命名管道的名字长度上限是另一个量级（`\\.\pipe\` + 名字），没有 `sun_path` 这一层。
#[cfg(unix)]
const SUN_PATH_LIMIT: usize = if cfg!(target_os = "macos") { 104 } else { 108 };

/// 只有"路径确实超限"时才给这句诊断；不给的情况下错误文案保持原样（不做无根据的猜测）。
/// 返回长度字符串而不是布尔，是因为文案里要带上实际字节数——用户能自己核对是不是这个原因。
#[cfg(unix)]
fn path_length_hint(sock_path: &Path) -> Option<String> {
    let len = sock_path.as_os_str().to_string_lossy().len();
    (len >= SUN_PATH_LIMIT).then(|| len.to_string())
}

/// 非 unix 没有 `sun_path` 这一层 ⇒ 永远不给这条诊断（不是"忘了实现"）。
#[cfg(not(unix))]
fn path_length_hint(_sock_path: &Path) -> Option<String> {
    None
}

/// 端点是否还能连上：与初次探测走 `socket_is_gone_error` 的**同一个**判据（含类型），不复制第二份
async fn socket_reachable(sock_path: &Path) -> bool {
    match IpcStream::connect(&IpcEndpoint::from(sock_path)).await {
        Ok(_) => true,
        Err(err) => !socket_is_gone_error(
            &err,
            ipc_address_is_backed_by_a_listener_endpoint(sock_path),
        ),
    }
}

// ── daemon：换完新二进制之后，按需把它重新拉起来 ────────────────────────────────

/// 换链、回读校验通过之后"要不要把 daemon 换成新二进制重新拉起来"这一步的结果——三态，
/// 与 [`DaemonStop`] 同一条理由：**下一步动作不同**，混成一个 `bool`/`Option<String>` 会
/// 让"到底有没有尝试过"这件事在调用点靠猜。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DaemonRestart {
    /// 升级前它本来就没在跑（对应 `DaemonStop::WasNotRunning`）：不替用户凭空开一个新习惯，
    /// 什么都不做。
    NotAttempted,
    /// 升级前在跑、已经用新二进制成功拉起来了。
    Restarted,
    /// 升级前在跑，重新拉起失败——携带的是失败原因（`{err:#}`，带 cause 链）。
    /// **不影响这次升级的结果**：二进制已经落盘、换链也回读校验过了，真正的升级已经
    /// 完成；这里只是少了"立刻恢复"这一步，下一次任何 `forge` 命令都会经
    /// `ensure_running_and_connect` 自动补上。
    Failed(String),
}

/// 拉起新 daemon 这一步的策略接口。**只有它被抽出来才谈得上单测**：真实实现要 fork 一个
/// 子进程（`ensure_running_and_connect_with`），在 `cargo test` 里对每条分支都真的 spawn
/// 一次既慢又没必要——九.3 那几条失败分支已经证明了"可注入这一层"是这个模块唯一撑得住
/// 密集单测的写法（见 [`UpdateRun`] 文档），这里是同一条纪律的延伸。
#[async_trait]
pub(crate) trait DaemonRestarter: Send + Sync {
    /// `sock_path`：daemon 监听的 IPC 端点；`exe`：**新**二进制的路径（unix 是提交后的
    /// live 路径，windows 是刚落盘的 `versions/<版本>/forge.exe`）。调用时当前进程仍是
    /// 旧二进制常驻在内存里，没有"就地把自己换成新版本"这回事，实现必须以子进程形式
    /// 拉起 `exe` 指向的那个新文件。
    async fn restart(&self, sock_path: &Path, exe: &Path) -> Result<()>;
}

/// 生产实现：直接复用 `forge daemon start` 背后那条"连不上就 fork 一个子进程再重连"的
/// 实现（`ensure_running_and_connect_with`）。不自己重新实现一遍 spawn/setsid/Windows 句柄
/// 继承那些坑——那些坑已经在 `daemon/client.rs` 挨个踩过一遍了，复用意味着这里全部继承
/// 那份修复，不需要在这里再踩一次。
pub(crate) struct RealDaemonRestarter;

#[async_trait]
impl DaemonRestarter for RealDaemonRestarter {
    async fn restart(&self, sock_path: &Path, exe: &Path) -> Result<()> {
        crate::daemon::client::ensure_running_and_connect_with(sock_path, exe)
            .await
            .map(|_stream| ())
    }
}

// ── 原子替换（九.3 后半）───────────────────────────────────────────────────────

/// 落一个二进制：同目录临时文件 → 全部成功后 rename。
///
/// 复用 `network/transport.rs::stage_via_tmp` 的**模式**（同名 tmp 策略也直接调它的
/// `artifact_tmp_path`，保持"同目录 + pid + 进程内序号"这套防碰撞规则全站一份），
/// 但没有直接调那个函数：它的闭包签名固定返回 `Result<Result<T, Rejected>>`，是给 HTTP
/// 产物下载用的，塞进来会把 `Rejected` 这个 HTTP 概念假造出来——那是为了复用而扭曲，
/// 不如把同样的"失败不碰 dest"性质在这里独立实现一遍，性质由下面的失败路径测试钉住。
pub(crate) async fn write_binary_atomically(dest: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("创建版本目录失败：{}", parent.display()))?;
    }
    let tmp = crate::network::transport::artifact_tmp_path(dest);
    let result = async {
        let mut file = tokio::fs::File::create(&tmp)
            .await
            .with_context(|| format!("创建临时文件失败：{}", tmp.display()))?;
        file.write_all(bytes)
            .await
            .with_context(|| format!("写临时文件失败：{}", tmp.display()))?;
        file.flush().await.context("flush 临时文件失败")?;
        file.sync_all().await.context("同步临时文件到磁盘失败")?;
        drop(file);
        set_executable(&tmp)?;
        strip_quarantine(&tmp);
        tokio::fs::rename(&tmp, dest)
            .await
            .with_context(|| format!("原子替换失败：{} → {}", tmp.display(), dest.display()))
    }
    .await;
    if result.is_err() {
        // 失败只清 tmp——dest 从来没被打开过，旧文件原封不动。
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    result
}

/// 换软链：同目录建临时软链 → rename 覆盖。
///
/// 🔴 不用 `ln -sfn`/直接 `symlink` 到已存在路径：那有"目标短暂消失或不一致"的窗口，
/// 九.3 点名要避开。rename 在同文件系统上是原子的。
///
/// ⚠️ 临时软链的名字**不能**用 `artifact_tmp_path`：那个函数会 `with_file_name`，对"我要在
/// 链接同目录里造一个新软链"这件事它够用，但这里名字要显式可控（测试要断言它被 rename 掉
/// 了）。所以这里自己拼同目录 + pid + 序号。
pub(crate) async fn swap_symlink_atomically(link: &Path, target: &Path) -> Result<()> {
    let parent = link
        .parent()
        .ok_or_else(|| anyhow!("软链路径没有父目录：{}", link.display()))?;
    tokio::fs::create_dir_all(parent)
        .await
        .with_context(|| format!("创建 {} 失败", parent.display()))?;
    let tmp = parent.join(format!(".{}.tmp{}-swap", file_name_of(link), std::process::id()));
    if tmp.symlink_metadata().is_ok() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    let result = async {
        unix_symlink(target, &tmp)?;
        tokio::fs::rename(&tmp, link)
            .await
            .with_context(|| format!("切换软链失败：{} → {}", tmp.display(), link.display()))
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    result
}

/// 回读软链并**逐字**比较目标。不一致就是失败（不是警告）：这条命令唯一的产出就是那条链接。
pub(crate) fn verify_link_points_at(link: &Path, want: &Path) -> Result<()> {
    let got = std::fs::read_link(link)
        .with_context(|| format!("切换后读不回软链 {}（它还在吗？）", link.display()))?;
    if got != want {
        return Err(anyhow!(
            "软链切换后回读不一致：期望 {}，实际 {}——**停止继续**，不要相信这次更新成功了。\n  \
             多半是另一次安装/更新在同一时刻也动了这条链接（残留锁被手工删掉时会留出这个窗口）。",
            want.display(),
            got.display()
        ));
    }
    Ok(())
}

/// 文件内容的 sha256（小写十六进制）。读不出来返回 `None`——调用方据此判"拿不到就不下结论"，
/// **不要让它退化成 `""`**：空串参与比较会得出"两个不同的文件相同"。
fn sha256_of_file(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect())
}

/// ⑦.5 把当前 live **硬链接**进 `versions/<归档名>/forge`。
///
/// 顺序上必须在提交之前：提交用 rename 覆盖 live，旧 inode 全靠这条硬链接活着，
/// 否则回滚时没东西可回。
///
/// ⚠️ 为什么**不是** `mv live versions/`：那会让 live 路径在归档与提交之间**空一瞬**，
/// 此刻任何进程去调 forge 拿到的是"命令不存在"——与 `swap_symlink_atomically` 注释里
/// 那类只在并发时出现的静默失败同形。
/// ⚠️ 为什么**不是** `cp`：多一次 IO，而且拷完不校验就是新的静默失效点。
///
/// **归档名取 live 自报的版本**，不是目标版本号——否则归档进去的是旧二进制却挂着新版本号，
/// 降级/重装时新旧颠倒。自报版本取不到（或它含路径分隔符）时退化成内容寻址 `sha256-<前12位>`
/// 并写一份 `ORIGIN` 记下自报原文。同名归档已存在时：内容相同 ⇒ 跳过；不同 ⇒ 追加 sha 前 8 位，
/// **绝不覆盖已有归档**。
///
/// 与 `forge-cc-plugin/skills/forge/install-core.sh` 的 `forge_archive_live_binary` 是
/// **同一个算法**，两边必须一致（改一处必须改另一处；不一致时不会有任何东西报错）。
pub(crate) async fn archive_live_binary(layout: &Layout) -> Result<()> {
    let live = layout.live_binary();
    if live.symlink_metadata().is_err() {
        return Ok(()); // 新装机器 / R2 迁移前：没有 live，没什么可归档的
    }
    let raw = match spawn_version_check(&live).await {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim().to_string(),
        _ => String::new(),
    };
    let mut name = raw
        .split_whitespace()
        .last()
        .unwrap_or("")
        .trim_start_matches('v')
        .to_string();
    let self_hash = sha256_of_file(&live);
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        let sha = self_hash.as_deref().ok_or_else(|| {
            anyhow!("归档 live 失败：{} 既拿不到 --version，也读不出内容算 sha256", live.display())
        })?;
        name = format!("sha256-{}", &sha[..12.min(sha.len())]);
    }
    let mut dest = layout.archive_binary(&name);
    if dest.symlink_metadata().is_ok() {
        // 重装同一版本：内容相同 ⇒ 跳过；不同 ⇒ 追加 sha 前 8 位，**绝不覆盖已有归档**。
        // ⚠️ 两边都必须**真的**读出 sha 才比较——`None == None` 若被当成"相同"，
        // 一次读失败会静默跳过归档，回滚时就少了一份。
        let same = match (self_hash.as_deref(), sha256_of_file(&dest).as_deref()) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        };
        if same {
            tracing::info!(archive = %name, "live 已有同名归档且内容相同，跳过归档");
            return Ok(());
        }
        let sha = self_hash.as_deref().ok_or_else(|| {
            anyhow!("归档命名冲突且读不出 {} 算 sha256，放弃（不覆盖已有归档）", live.display())
        })?;
        dest = layout.archive_binary(&format!("{name}-{}", &sha[..8.min(sha.len())]));
    }
    let dir = dest
        .parent()
        .ok_or_else(|| anyhow!("归档路径没有父目录：{}", dest.display()))?;
    tokio::fs::create_dir_all(dir)
        .await
        .with_context(|| format!("建归档目录失败：{}", dir.display()))?;
    tokio::fs::hard_link(&live, &dest).await.with_context(|| {
        format!(
            "归档 live 失败（跨文件系统？）：{} → {}（**live 未动**）",
            live.display(),
            dest.display()
        )
    })?;
    if name.starts_with("sha256-") {
        let _ = tokio::fs::write(dir.join("ORIGIN"), format!("{raw}\n")).await;
    }
    tracing::info!(archive = %dest.display(), "已归档当前 live（硬链接，原文件未动）");
    Ok(())
}

/// ⑦ 提交：staging → live。**整个流程里唯一一次写 live 路径，且是 rename。**
///
/// ⑦a 先把 staging 硬链接进 **live 所在目录**，唯一目的是让后面的 rename 落在同一个目录里：
/// 跨目录/跨文件系统的 rename 可能退化成 copy+unlink，中途被杀就留半份。
/// 🔴 安装脚本侧的 `forge_atomic_install_file` 有一道"同目录"守卫正是为了拦这个
/// ——**本设计靠 ⑦a 去满足它，不是去削弱它**（Rust 侧没有那道守卫，但性质必须一样）。
///
/// 失败时清掉临时名；**live 在此函数成功返回前从未被写过**。
/// 与 install-core.sh 的 `forge_commit_staging_to_live` 是同一份顺序，两边必须一致。
pub(crate) async fn commit_staging_to_live(layout: &Layout, staging: &Path) -> Result<()> {
    let live = layout.live_binary();
    let root = live
        .parent()
        .ok_or_else(|| anyhow!("live 路径没有父目录：{}", live.display()))?;
    // 唯一临时名：先清残留再建，避免 ln 报 EEXIST 把一次正常提交判成失败。
    let tmp = root.join(format!(".forge.tmp{}-commit", std::process::id()));
    if tmp.symlink_metadata().is_ok() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    let result = async {
        tokio::fs::hard_link(staging, &tmp).await.with_context(|| {
            format!(
                "把 staging 硬链接进 live 同目录失败（跨文件系统？）：{} → {}（**live 未动**）",
                staging.display(),
                tmp.display()
            )
        })?;
        tokio::fs::rename(&tmp, &live)
            .await
            .with_context(|| format!("原子替换 live 失败：{} → {}", tmp.display(), live.display()))
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    result
}

/// ⑧ 切软链（**幂等**）：已经指向 live 就不动，否则走既有的原子切换。
///
/// 幂等这一条是 D4 的直接产物：升级时 live 路径不变 ⇒ **软链本来就不用动**。
/// 老实现每次都把软链指到新的版本目录，那正是"每升级一次换一条 LNP 记录"的来源
/// （LNP 的持久记录键 = (解析后的真身路径, 签名标识)，而它**会解析软链**）。
pub(crate) async fn switch_symlink_to_live_if_needed(layout: &Layout) -> Result<()> {
    let live = layout.live_binary();
    if std::fs::read_link(&layout.link).ok().as_deref() == Some(live.as_path()) {
        tracing::info!(link = %layout.link.display(), "软链已指向 live，不动");
        return Ok(());
    }
    swap_symlink_atomically(&layout.link, &live).await
}

/// Windows：把 `current` 指针指向某个版本。**这是 Windows 上"换版本"的全部动作**——
/// 新二进制落在 `versions\<新版本>\forge.exe`（一个**不同的文件**，所以永远不碰正在运行的那个），
/// 要换的只有这个小元数据文件。
///
/// 三个不可省的细节（每条都对应一种"看起来成功了、实际没换"的失效）：
/// 1. **内容就是版本号本身：不带换行、不带 BOM**。读它的是两方——我们的回读校验、以及
///    安装器放下的 `bin\forge.cmd` 垫片（它把内容当版本号直接拼路径）。多一个 `\n` 或一个
///    UTF-8 BOM，两边都会拿它去拼一个不存在的路径（而报错会出现在**下一次调用 forge 时**，
///    离这次更新很远）。
/// 2. **temp + 同目录 rename**：指针必须原子替换。直接覆盖写会让"文件存在但内容是半截"这个
///    状态被垫片读到（它不做校验，读到什么用什么）。
/// 3. **temp 与目标同目录**：跨卷 rename 不是原子的（`fs::rename` 会直接失败，而不是降级成复制）。
pub(crate) async fn point_current_at(pointer: &Path, version: &str) -> Result<()> {
    let parent = pointer
        .parent()
        .ok_or_else(|| anyhow!("指针路径没有父目录：{}", pointer.display()))?;
    tokio::fs::create_dir_all(parent)
        .await
        .with_context(|| format!("创建 {} 失败", parent.display()))?;
    let tmp = parent.join(format!(".current.tmp{}-swap", std::process::id()));
    if tmp.symlink_metadata().is_ok() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    let result = async {
        tokio::fs::write(&tmp, version.as_bytes())
            .await
            .with_context(|| format!("写指针临时文件 {} 失败", tmp.display()))?;
        // `fs::rename` 在 Windows 上走 `MoveFileExW(MOVEFILE_REPLACE_EXISTING)` ⇒ **会替换已存在的
        // 目标**（这是它能当"原子换指针"用的前提；改成 remove+rename 就丢掉了原子性）。
        tokio::fs::rename(&tmp, pointer).await.with_context(|| {
            format!("切换指针失败：{} → {}", tmp.display(), pointer.display())
        })
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    result
}

/// 回读 `current` 指针并逐字比较版本号。
///
/// ⚠️ **必须用普通文件读，不能用 `read_link`**：`current` 是一个**普通文件**（不是软链），
/// `read_link` 在这上面恒定失败——而失败点会落在"更新完成了但回读校验报错"这个最让人困惑的位置。
/// （对照 `verify_link_points_at`：那条走 `read_link` 是对的，因为它读的是 unix 的软链。）
///
/// ⚠️ 读的时候**容忍尾部空白**（`trim`）：写的一方是我们（无换行无 BOM，见 `point_current_at`），
/// 但这个文件也可能由**安装器**写——PowerShell 的 `Set-Content` 默认会补一个换行。容忍它，
/// 换来的是一条"安装器写的指针也能被 `forge update` 认出来"的路径；不放宽的方向是每次更新都
/// 在回读这一步失败，而原因（一个字节的换行）与现象（指针不一致）毫无相似处。
pub(crate) fn verify_current_points_at(pointer: &Path, want: &str) -> Result<()> {
    let got = std::fs::read_to_string(pointer)
        .with_context(|| format!("切换后读不回指针 {}（它还在吗？）", pointer.display()))?;
    if got.trim() != want {
        return Err(anyhow!(
            "指针切换后回读不一致：期望 {}，实际 {:?}——**停止继续**，不要相信这次更新成功了。\n  \
             多半是另一次安装/更新在同一时刻也动了这个指针（残留锁被手工删掉时会留出这个窗口）。",
            want,
            got
        ));
    }
    Ok(())
}

// ── ⑪ 旧版本目录回收（docs/design/37 §2.3.5 表里"留给后续 --gc"的那一格）──────────────
//
// 🔴 **改动本段任何一行之前先读这三句**——这段代码最容易被误判的地方是"改了为什么没生效"：
//
//   ① 事实：本函数由【执行这次 update 的那个版本】运行，而那永远是【旧】版本
//          （见 `render_update_outcome` 里那句「这次调用进程还是旧的」+ 换链之后**不 re-exec**）。
//   ② 后果：对本段的任何改动，都比它所在的那个版本【晚一版】生效。
//   ③ 推论：想在当版就生效，只能走不经过 updater 的入口（如 `forge prune`）；
//          spawn 新二进制那类花样绕不开——绕不开的不是实现方式，是"谁在执行这次更新"。
//
//   **一般形式**：任何写进 updater 的改动，都要等【引入它的那一版】去执行下一次更新才生效。
//   ⇒ 所以"当版就能生效"的入口，只能是不依赖 updater 的那一个（手动命令）。
//
// **意图**：`forge update` 每升级一次，安装根目录里就多留一份旧版本的二进制。在这套
// 布局成型之前，那件事没人管，实测一台真机上攒了 **29 个版本目录、约 890 MB**——而它们
// 全都已经不会被任何路径解析到（D4 之后真正被执行的是 `live`）。这个模块就是在**换链
// 成功且回读校验通过之后**把出界的那些收掉。**手动入口**（不经过 updater 的那条路）是
// `forge prune`——本段末尾那个小节讲它为什么必须单独存在；两条路共用 `compute_version_gc_plan`。
//
// **为什么它必须排在那一步之后**：在这之前动任何一个版本目录都不是"更新已完成"的状态
// ——回读校验失败时，旧版本目录可能仍然是 PATH 上真正被解析到的那个。删了就回不去。
//
// **为什么失败不算升级失败**：升级已经完成了（新二进制已提交、软链已切、回读已过），
// 回收只是磁盘卫生。把"清理没删干净"变成"这次升级失败"，是本仓库最不喜欢的那类错误
// 归因（同 `hooks::gc` 对它的定位）。⇒ 逐条吞掉删除失败、记进报告，由展示层原样报给
// 用户（**可见**），退出码不受影响。
//
// ⚠️ 与 `hooks::gc` 的分工：那是用户工程里的 `.forge/local-actions/`（构建产物缓存，
// 按"最近几个 job"保留），这是**安装根目录**（版本二进制，按"最近几个版本"保留）。
// 两者的"最近"定义、保留动机、开关变量都不同，**不合并**（§67：形态一致指的是同一件
// 事只写一遍，不是把两件不同的事硬塞进一个函数）。

/// 默认保留的**最近版本目录**数。
///
/// 🔴 这个窗口**不含当前版本**：当前版本不出界（约束②），也**不占**这 2 个的配额
/// ⇒ 稳态下安装根目录里最多留 3 个版本目录（当前 + 2 个最近的），这正是约束③要的
/// "当前 + 2 个最新 = 3"。写成"当前版本也占一个名额"的话，它会被新版本挤出去，
/// 而"最多留 3 个"这句话就会随当前版本在不在池里而浮动。
///
/// ⚠️ 这 2 与 `hooks::gc::DEFAULT_KEEP_RECENT_JOBS` 的 3 是**两个独立的数**，不要
/// 试图"统一"：那边数的是"最近几个 job 的产物"（回滚/排查用的中间态），这边数的是
/// "最近几个版本的二进制"（回滚用的成品）。
const DEFAULT_KEEP_RECENT_VERSIONS: usize = 2;

/// 关闭这次回收的环境变量——**默认开启**。
///
/// ⚠️ 与 `hooks::gc::GC_DISABLE_ENV` 是**两个开关**，不合并成一个：那条管
/// `.forge/local-actions/`，这条管安装根目录。合并之后，只想关一边的人会把另一边也
/// 关掉——而"关掉之后什么都没发生"这件事在输出上是看不出来的。
const VERSION_GC_DISABLE_ENV: &str = "FORGE_UPDATE_VERSION_GC_DISABLE";
const VERSION_GC_KEEP_ENV: &str = "FORGE_UPDATE_VERSION_GC_KEEP";

/// 一次版本目录回收的**原始事实**。
///
/// 约束⑦要求"报个数、报省了多少 MB"，所以这个结构是那个数字唯一的数据来源——
/// 不能靠事后打一句"已清理"。字段全公开给展示层，展示层不做任何二次计算。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct VersionGcReport {
    /// 真的删掉的版本目录数（`remove_dir_all` 返回 `Ok` 的那些）。
    pub removed: usize,
    /// 删除**前**实测的字节数之和（不是估算，也不是删完之后拍的）。
    pub bytes_freed: u64,
    /// 本次在**候选池**里保留下来的版本目录数（含当前版本——它也在池里）。
    /// ⚠️ 形态不符、从来没进过候选池的目录**不计入**（见约束④）：把它们算进来会让
    /// "最多留 3 个"这句话在读数上不成立。所以这个数回答的是"池子里活下来几个"，
    /// 不是"根目录里现在一共有几个目录"。
    pub kept: usize,
    /// 🔴 没删成的条目（`<路径>: <原因>`）。**不吞**：升级照常算成功，但这一列必须原样
    /// 走到 stderr——Windows 上"删一个正在被运行的 `forge.exe`"就会落在这里，
    /// 那是**预期行为**（约束⑩：`current` ≠ 正在运行的进程），但它必须**可见**。
    pub failures: Vec<String>,
}

fn version_gc_enabled() -> bool {
    match std::env::var(VERSION_GC_DISABLE_ENV) {
        Ok(v) => !matches!(v.trim(), "1" | "true" | "TRUE" | "yes"),
        Err(_) => true,
    }
}

/// `0` 与解析失败都回退默认值——**不是**"保留 0 个"（那等于清空一切）。与
/// `hooks::gc::keep_recent_jobs` 同一条取舍，理由相同。
fn keep_recent_versions() -> usize {
    std::env::var(VERSION_GC_KEEP_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_KEEP_RECENT_VERSIONS)
}

/// 一个目录名像不像"某个版本的落点"。**白名单**，不是"列一批已知的坏名字再排除"。
///
/// 🔴 为什么必须是白名单：排除法漏想一种情况就静默放行（§117 的固定动作）。安装根目录
/// 底下**确实会住着非版本目录**——`staging/`（本流程自己的临时区）、`versions/`
/// （归档根，unix 上是扫描根之一、不是候选），以及用户自己丢进去的任何东西。实测在一台
/// 真机上看过一个 `ios-artifact-pull-test/`，它底下也有一份 `forge`——**只按"有没有
/// forge"判，它会被当成版本目录删掉**。名字白名单是挡住它的第一层，内容形状是第二层，
/// 两层都得过。
fn looks_like_version_dir_name(name: &str) -> bool {
    if name.is_empty() || name.starts_with('.') {
        return false;
    }
    // 归档在"自报版本取不到"时会退化成内容寻址命名（见 `archive_live_binary`）：
    // `sha256-<至少 1 位十六进制>`。
    if let Some(rest) = name.strip_prefix("sha256-") {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_hexdigit());
    }
    // 这一条才是白名单真正起作用的那一条：**必须以 ASCII 数字开头**。版本名恒以数字
    // 开头（`0.22.3` / `0.18.11-79-g8f46414f` / `0.1.0-unknown`），而 `staging`、
    // `versions`、`bin`、`ios-artifact-pull-test` 全都不是。
    name.as_bytes()[0].is_ascii_digit()
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+' | b'_'))
}

/// 一个目录的内容**恰好**是不是"一个版本目录"该有的样子；是的话返回它的字节数
/// （删除前实测，供展示层报"省了多少"）。任一条不满足 ⇒ `None` ⇒ **不删**。
///
/// 三条判据：
/// 1. 它自己必须是**普通目录**。用 `symlink_metadata`：符号链接一律不算——真机上见过
///    安装根目录下放软链的形态，按"目录"去删会删到链接目标那边去。
/// 2. 它的直接子项里**必须**有安装器该放的那个可执行文件（unix `forge` / windows
///    `forge.exe`）。只有这一条还不够（上面那个 `ios-artifact-pull-test/` 也有），
///    所以它配合名字白名单使用，不是单独充分条件。
/// 3. 直接子项里**不许有**子目录、也不许有除它之外的第三种具名条目——只放行 `ORIGIN`
///    （内容寻址归档旁边的自报原文）与任何**点开头**的条目。点开头那条不是随手放宽的：
///    macOS 的 `.DS_Store` / `._*` AppleDouble 会出现在被 Finder 打开过、被 zip/网络
///    拷贝过的目录里，不放行它们的话**一台 mac 上这套回收会永远返回 0**，而"清理了 0 个"
///    和"没什么可清理"在输出上完全同形，没有任何东西会来纠正它（§㊽ 的形状）。
///
/// 🔴 第 3 条同时承担约束⑨（只动直接子项、不递归）：调用方删的是**整个候选目录**
/// （`remove_dir_all` 本质是递归的），而这条守卫保证该目录底下**不可能是一棵树**——
/// 于是"递归删除"在实际形态上退化成"删掉这一层里的几个文件"，不会顺着任何子目录
/// 跑到别处去。
fn version_dir_bytes_if_shaped_like_one(path: &Path, exe_name: &str) -> Option<u64> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_dir() {
        return None;
    }
    let mut total = 0u64;
    let mut has_exe = false;
    for entry in std::fs::read_dir(path).ok()? {
        let entry = entry.ok()?;
        let file_type = entry.file_type().ok()?;
        if file_type.is_dir() {
            return None; // 子目录 ⇒ 这不是一个"平"的版本目录，跳过（约束⑨）。
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == exe_name {
            has_exe = true;
        } else if name.starts_with('.') {
            continue; // 元数据类条目（`.DS_Store` 等）：允许存在，但**不计入字节数**
                      // ——它们不是版本内容，算进去会让"省了多少 MB"偏高。
        } else if name != "ORIGIN" {
            return None; // 第三种具名条目 ⇒ 形态不对，跳过。
        }
        // `DirEntry::metadata()` 是 lstat 语义（不跟随符号链接）——链接条目贡献的是
        // 链接自身的大小，不会顺着它去读链接目标。
        total += entry.metadata().ok()?.len();
    }
    if has_exe { Some(total) } else { None }
}

/// 当前版本的**目录名**（不是路径）。`None` = "安装根目录里没有需要保护的对象"。
///
/// 两个平台的"当前"是不同的东西，按形态分别取（约束⑤）：
/// - **unix**：`~/.local/bin/forge` 这条软链解析出来的目标，其**所在目录**的名字。
/// - **windows**：`current` 指针文件里写的那个版本号（`point_current_at` 写的就是它）。
///
/// 🔴 **用名字而不是路径来保护**，是为了不把"相对软链 vs 绝对软链"这个跟本函数无关的
/// 变量拖进来：安装器与 `forge update` 写的都是绝对路径，但**别的实现可能写相对的**
/// （`../../lib/forge/0.22.3/forge`）——那条在纯字面的 `starts_with` 下会直接判成"不在
/// 根目录之内"，而那个方向的错法是**删掉当前版本**，是这一整块里唯一不可接受的结局。
///
/// 🔴 约束⑪：软链**指向安装根目录之外**（用户自己改过、或者指向一条已失效的路径）时，
/// 答案是"根目录里没有需要保护的对象"——**不是错误**，更不是"拒绝清理"。这里如实返回
/// `None`，调用方照常跑：那种机器上本来就没有本安装器造出来的版本目录。
///
/// 🔴 约束⑩：这里**只保护"当前指针"，不保护"正在运行的进程"**——两者不是一回事。
/// 不额外保护运行中的 exe 是有理由的：unix 上删掉一个正在运行的可执行文件是安全的
/// （进程持有 inode，`unlink` 只摘掉目录项）；windows 上删不掉，而那次失败会原样落进
/// [`VersionGcReport::failures`] **被用户看见**——那正是这条约束要的形态（尽力而为 +
/// 可见的失败），不是把它悄悄变成一个"保留"。
fn current_version_dir_name(layout: &Layout) -> Option<String> {
    if layout.windows_layout {
        let raw = std::fs::read_to_string(layout.current_pointer_path()).ok()?;
        let version = raw.trim().to_string();
        return if version.is_empty() { None } else { Some(version) };
    }

    let raw_target = std::fs::read_link(&layout.link).ok()?;
    let target = if raw_target.is_absolute() {
        raw_target
    } else {
        layout.link.parent()?.join(raw_target)
    };
    let parent = target.parent()?;
    // 优先 canonicalize：它顺带把相对链接里的 `..` 分量消掉，而那一层正是上面说的
    // "字面 starts_with 会判错方向"的地方。拿不到（链接已失效、父目录不存在）时退回
    // 字面路径——退回的那一支只会让保护集合变窄，而变窄的方向由下面的 `starts_with`
    // 兜着（判不出"在根目录之内"就不保护，见约束⑪的取舍）。
    let resolved = parent.canonicalize().unwrap_or_else(|_| parent.to_path_buf());
    let root_resolved = layout.install_root.canonicalize().unwrap_or_else(|_| layout.install_root.clone());
    if resolved == root_resolved {
        // 稳态（D4 之后）：软链指向 `<root>/forge` 这个**文件**，它的父目录就是安装
        // 根目录本身。根目录不在候选集合里（候选是它的直接子目录）⇒ 不需要保护任何
        // 东西。这是**正常状态**，不是异常分支。
        return None;
    }
    if !resolved.starts_with(&root_resolved) {
        return None; // 约束⑪：指向根目录之外。
    }
    resolved.file_name().map(|n| n.to_string_lossy().into_owned())
}

/// 扫哪些目录的**直接子项**——
/// - unix：安装根目录本身（老布局留下的 `<root>/<版本>/`）+ `<root>/versions/`
///   （`archive_live_binary` 造的 `<root>/versions/<归档名>/`）。
/// - windows：只有 `<root>/versions/`——`versioned_binary_path` 的版本目录就住在那
///   一层，安装根目录的直接子项是 `versions\` / `current` / `bin\`，没有版本目录。
///
/// 🔴 unix 上两个扫描根是**同一个池子**（约束③"最多留 3 个"数的是两者之和）：
/// 分开各自保留 N 个的话，磁盘占用会随升级次数线性涨到 2N 个版本，"最多几个"这句话
/// 就不再成立。它们在磁盘上不重叠（各自的直接子项不相交），所以合并不会重复计数。
fn version_gc_scan_roots(layout: &Layout) -> Vec<PathBuf> {
    if layout.windows_layout {
        return vec![layout.install_root.join("versions")];
    }
    vec![layout.install_root.clone(), layout.versions_dir()]
}

/// 一个"名字像版本、内容也确实像版本目录"的候选，连同它**删除前**实测的字节数。
///
/// `bytes` 必须在删除前量（约束⑦）：删完之后目录就没了，"省了多少"只能是估算——而那是
/// 这个功能唯一会对外报的数字，不能是估的。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VersionGcCandidate {
    pub name: String,
    pub path: PathBuf,
    pub bytes: u64,
}

/// 一次回收的**删除集**——"算"与"删"之间唯一的数据结构。
///
/// 🔴 **两条路径只能从这里拿集合**：自动路径（`forge update` 成功后）"算完就删"，手动路径
/// （`forge prune`）多一个 `--dry-run` 与逐条输出。§67 的口径是"同一个动作有 N 个调用点时先
/// 看它们一不一样"，而这里**必须一样**：`--dry-run` 打印的清单若来自另一份实现，最坏的失败
/// 方向就成立——用户照 dry-run 判断"这些可以删"，真跑却删掉了别的。
///
/// 这个结构**只读得来**（[`compute_version_gc_plan`]），不含任何"删过了"的状态。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct VersionGcPlan {
    /// 出界的候选 = **将要删除的集合**，按 mtime 降序（最新的在前）。
    pub doomed: Vec<VersionGcCandidate>,
    /// 扫到的候选池总数（含当前版本与被保留的那些）。
    pub candidates: usize,
    /// 池子里活下来的个数 = `candidates - doomed.len()`。
    pub kept: usize,
    /// 这次算出来的"当前版本"目录名；`None` = 根目录里没有需要保护的对象（稳态，或软链
    /// 指向根外，见约束⑪）。**只用于输出**（让用户看懂"为什么留了这几个"），不参与判定。
    pub protected: Option<String>,
}

impl VersionGcPlan {
    /// 计划回收的字节数（= 逐条实测之和）。
    pub(crate) fn doomed_bytes(&self) -> u64 {
        self.doomed.iter().map(|c| c.bytes).sum()
    }
}

/// 逐条执行结果。**个数与字节数都由调用方从这一列现算**，不另存两个可能与它对不上的计数
/// ——那种冗余状态正是"两个数各自正确、合起来矛盾"的温床（本仓库吃过这个形状的亏）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VersionGcDeletion {
    Deleted { candidate: VersionGcCandidate },
    Failed { candidate: VersionGcCandidate, error: String },
}

/// **删除集的唯一计算处。** 只读（`read_dir` / `symlink_metadata` / `read_link` /
/// `read_to_string`）：不删、不建、不改。
///
/// ⇒ `--dry-run` 与真跑走的是同一条计算路径，**不需要也不允许**再写一份"只算不删"的版本
/// ——两份实现迟早分叉，而分叉的方向是"用户照 dry-run 判断安全、真跑删了别的"。
pub(crate) fn compute_version_gc_plan(layout: &Layout, keep_recent: usize) -> VersionGcPlan {
    let exe_name = if layout.windows_layout { "forge.exe" } else { "forge" };
    let protected = current_version_dir_name(layout);

    // ① 收集候选：**只列直接子项，不下潜**（约束⑨）。
    let mut candidates: Vec<(String, PathBuf, std::time::SystemTime, u64)> = Vec::new();
    for root in version_gc_scan_roots(layout) {
        // 目录不存在（新装机器从来没有 `versions/`）= 没有东西可清理，**不是错误**。
        let Ok(entries) = std::fs::read_dir(&root) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !looks_like_version_dir_name(&name) {
                continue; // 白名单第一层（名字）。
            }
            let path = entry.path();
            let Some(bytes) = version_dir_bytes_if_shaped_like_one(&path, exe_name) else {
                continue; // 白名单第二层（内容形状）。
            };
            // 排序键用**目录自身的 mtime**。这里与 `hooks::gc::dir_max_activity_mtime`
            // 的"递归找最新文件 mtime"**刻意不同**：那边的目录会被持续写入（下载中的
            // tmp 文件），目录自身 mtime 会冻结；而版本目录是**写一次就再不动**的成品，
            // 自身的 mtime 就是它的年龄，递归进去既慢又不会改变排序。
            // 拿不到 mtime 时按"最旧"处理（确定性），真有问题的话删除那一步会报出来。
            let mtime = std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            candidates.push((name, path, mtime, bytes));
        }
    }

    // ② 排序 + 判定出界。**mtime 降序**——最近的排最前面。
    //
    // ⚠️ 这里写 `sort_by_key(Reverse(..))` 而不是 `sort_by(|a, b| b.mtime.cmp(&a.mtime))`：
    // 两者语义逐字相同（`sort_by_key` 也是稳定排序），但后者被 clippy 的
    // `unnecessary_sort_by` 判为 error。`hooks/gc.rs:477` 有一处**同型写法**至今仍是
    // 那个形式（本机 clippy 1.95 报它，仓库钉的 1.91 不报）——**不要为了"两处形态一致"
    // 把它改回去**，那是在给新代码引入一条已知会红的 lint。
    candidates.sort_by_key(|c| std::cmp::Reverse(c.2));

    let total = candidates.len();
    let mut doomed: Vec<VersionGcCandidate> = Vec::new();
    let mut kept_recent = 0usize;
    for (name, path, _mtime, bytes) in candidates {
        // 🔴 闸门一：**当前版本永不出界**，不管它有多旧（约束②/③）。这一条是这次
        // 交付里被 mutation 点名的那道闸——把它拿掉，测试名里带"去掉这道闸就会红"的
        // 那条必须变红。**放在排序之后、比数量之前**：当前版本不占用"最近 2 个"的配额，
        // 否则它会被新版本挤掉，而"最多留 3 个"也会随它浮动。
        if protected.as_deref() == Some(name.as_str()) {
            continue;
        }
        // 🔴 闸门二：剩下的按 mtime 从新到旧，只留最近 `keep_recent` 个。
        if kept_recent < keep_recent {
            kept_recent += 1;
            continue;
        }
        doomed.push(VersionGcCandidate { name, path, bytes });
    }
    VersionGcPlan { kept: total - doomed.len(), candidates: total, doomed, protected }
}

/// 执行删除。逐条吞错（约束⑥），并把**每一条**的结果原样交出去——`forge prune` 要逐条打印，
/// 自动路径只要计数。次数与字节数都不在这里记账，由调用方从返回值派生。
pub(crate) fn execute_version_gc_plan(plan: &VersionGcPlan) -> Vec<VersionGcDeletion> {
    let mut results = Vec::with_capacity(plan.doomed.len());
    for candidate in &plan.doomed {
        match std::fs::remove_dir_all(&candidate.path) {
            Ok(()) => {
                tracing::info!(dir = %candidate.path.display(), bytes = candidate.bytes, "已回收旧版本目录");
                results.push(VersionGcDeletion::Deleted { candidate: candidate.clone() });
            }
            Err(err) => {
                // 真删，不用 `trash`：这里的目的就是回收磁盘空间，挪进回收站等于还占着
                // 盘（同 `hooks::gc` 文件头那条取舍，判据是"这次删除是为了防误删，还是
                // 为了回收"）。正因为不可撤销，上面两层白名单与"当前版本永不出界"
                // 是这次改动的核心，不是装饰。
                tracing::warn!(dir = %candidate.path.display(), error = %err, "旧版本目录删除失败，已记入报告");
                results.push(VersionGcDeletion::Failed {
                    candidate: candidate.clone(),
                    error: err.to_string(),
                });
            }
        }
    }
    results
}

/// **自动路径**的编排（`forge update` 成功后那一个调用点）。**不返回 `Result`**：这里发生的
/// 一切都不该改变本次升级的结果（约束⑥），失败通过 [`VersionGcReport::failures`] 走出去。
///
/// 单独拆出 `_inner` 是为了让单测直接传显式参数，不经过环境变量——环境变量是进程级状态，
/// `cargo test` 默认并发跑同一进程里的全部测试，靠它触发分支会污染同时跑的其它测试
/// （与 `hooks::gc::run_gc` 拆开的理由逐字相同）。
fn run_version_gc_inner(layout: &Layout, enabled: bool, keep_recent: usize) -> VersionGcReport {
    if !enabled {
        return VersionGcReport::default();
    }
    // 🔴 与手动路径（`forge prune`）**共用这一次计算**（§67）：两处各扫一遍目录，就会有两份
    // 可能不一致的删除集，而"dry-run 说的"和"真跑删的"不一致是这个功能最坏的失败方向。
    let plan = compute_version_gc_plan(layout, keep_recent);
    let results = execute_version_gc_plan(&plan);
    version_gc_report_from(&plan, &results)
}

/// 从「计划 + 逐条删除结果」装配自动路径的报告。
///
/// 🔴 **单独拆出来的唯一理由是可测性，不是风格**（2026-09-20 CI 红换来）。
/// 要覆盖"有候选删不掉时 `kept` / `failures` / `bytes_freed` 怎么算"，就得让 `results` 里
/// 出现一个 `Failed`；而**在真实目录上诱发删除失败的方式全都带前提**：
/// - `chmod 0o500` 只在**非 root** 下挡得住（CI 的 docker executor 就是 root ⇒ 直接删成功），
/// - 其余形态（只读挂载、immutable 位、被占用的句柄）要么得先有 root，要么只在某个平台成立。
///
/// 把前提绑在运行身份上的测试，**在前提不成立时会以"断言失败"的形式报出来，看起来像产品缺陷**
/// ——2026-09-20 那三条 CI 红就是这么来的。
///
/// 拆成纯函数之后，用**手工构造的 `results`** 就能在任何身份下测到同一段代码
/// （§㊽：把"靠人记得在非 root 上跑"换成"结构上不依赖身份"）。
fn version_gc_report_from(plan: &VersionGcPlan, results: &[VersionGcDeletion]) -> VersionGcReport {
    let mut report = VersionGcReport::default();
    report.removed = results
        .iter()
        .filter(|r| matches!(r, VersionGcDeletion::Deleted { .. }))
        .count();
    report.bytes_freed = results
        .iter()
        .filter_map(|r| match r {
            VersionGcDeletion::Deleted { candidate } => Some(candidate.bytes),
            VersionGcDeletion::Failed { .. } => None,
        })
        .sum();
    report.failures = results
        .iter()
        .filter_map(|r| match r {
            VersionGcDeletion::Failed { candidate, error } => {
                Some(format!("{}（版本 {}）：{error}", candidate.path.display(), candidate.name))
            }
            VersionGcDeletion::Deleted { .. } => None,
        })
        .collect();
    // ⚠️ 口径与重构前**逐字相同**：`kept` 数的是"候选池里活下来的个数"，而删不掉的那些
    // **不算活下来**（它们进过池、被判出界，只是删除失败）——见 `VersionGcReport::kept`。
    report.kept = plan.candidates - report.removed;
    report
}

// ── 手动入口 `forge prune`：**不经过 updater** 的那条路 ────────────────────────────────
//
// **为什么必须存在**（第二条是要害）：
// 1. `forge update` 全程由**旧版本**执行（见本段开头那三句）⇒ 写进它的回收要等"引入它的
//    那一版"去跑下一次更新才生效；
// 2. 🔴 更要紧的是 `forge update` 在**"已是最新"这一支上直接返回**——`Action::UpToDate` 与
//    `Action::WarnManagerBehind` 都落到 `UpdateOutcome::NothingToDo`，那条路上**一个字节的
//    回收都不做**（`decide` 的 match 里只有 `Upgrade`/`Downgrade` 那一支走得到回收）。
//    而攒下旧版本目录的机器，恰恰全都是"已经是最新"的机器 ⇒ 只靠自动路径，那些空间
//    永远要不回来。
// ⇒ 手动入口是唯一能在**当版、离线、且不需要有新版本**的情况下把空间要回来的路。
//
// **它不碰网络**：不读 `install-source.toml`、不构造 `ManagerClient`、不接受任何 manager
// 地址参数。判据是"拔掉网线它照样能跑"（同本仓库对覆盖网那条红线用的判据）。
//
// 🔴 **删除集与自动路径逐条相同**：两处都调 `compute_version_gc_plan`，这里只多一个
// `--dry-run`（不执行删除）与逐条输出。**不允许**再写一份"只算不删"的实现。

/// `forge prune` 的参数。**刻意只有一个 flag**。
///
/// ⚠️ **没有 `--keep N`**：保留窗口由 `FORGE_UPDATE_VERSION_GC_KEEP` 这一条环境变量决定，
/// 自动路径与手动路径读的是同一个 `keep_recent_versions()`。给手动路径单开一个参数，就会出现
/// "两条路按不同窗口算出两个删除集"——而那恰恰是 `--dry-run` 最不该有的分歧。
#[derive(Args, Debug)]
pub struct PruneArgs {
    /// 只**打印**会删哪些目录、能省多少，**一个字节都不删**。
    ///
    /// 🔴 它打印的清单与真跑的删除集**来自同一个函数**（`compute_version_gc_plan`）：
    /// `--dry-run` 只是不执行删除那一步，**不是**另算一遍。
    #[arg(long)]
    pub dry_run: bool,
}

/// 逐条清单的两种前缀。
///
/// **生产代码与测试引用同一对常量**：验收里那条「`--dry-run` 的清单 == 真跑实际删掉的那些」
/// 靠它把两次输出对齐。测试若自己重拼一遍字面量，改文案时两边会一起变空、而断言仍然通过
/// ——判定语句与它声称判定的事实之间就此失去因果连接（§㊺）。
///
/// 🔴 **它们带前导两个空格，而汇总行不带、并以 `合计：` 开头**——这不是排版偏好：
/// 第一版把汇总行写成「将删除 5 个旧版本目录，可回收 …」，于是**沿着这个前缀解析会把汇总行
/// 也当成一条"将被删除的路径"**（集成测试 `prune_cli_surface` 当场抓到，它比的是路径集合，
/// 多出来那一项长得像一条路径）。任何按前缀读这份输出的人/脚本都会踩同一次。
/// ⇒ 汇总行必须**在第一个字上**就和逐条行分开，不能只靠"语义上不像"。
const PRUNE_WOULD_DELETE_PREFIX: &str = "  将删除 ";
const PRUNE_DELETED_PREFIX: &str = "  已删除 ";

/// `forge prune` 一次运行的原始事实。
pub(crate) struct PruneOutcome {
    /// 这次算出来的删除集。**`--dry-run` 时它也是完整的**——打印出来的清单就是从它来的。
    pub plan: VersionGcPlan,
    /// 真删的结果；`--dry-run` 时为空。此时 `plan.doomed` 非空而这里空，正是"没删"的意思。
    pub results: Vec<VersionGcDeletion>,
    pub dry_run: bool,
}

impl PruneOutcome {
    pub(crate) fn removed(&self) -> usize {
        self.results
            .iter()
            .filter(|r| matches!(r, VersionGcDeletion::Deleted { .. }))
            .count()
    }

    pub(crate) fn bytes_freed(&self) -> u64 {
        self.results
            .iter()
            .filter_map(|r| match r {
                VersionGcDeletion::Deleted { candidate } => Some(candidate.bytes),
                VersionGcDeletion::Failed { .. } => None,
            })
            .sum()
    }

    /// 没删成的条数。**与 `removed()` 互为补数**（都从 `results` 现算，不另存计数）。
    pub(crate) fn failed(&self) -> usize {
        self.results.len() - self.removed()
    }
}

/// `forge prune` 的编排（可注入 stdout/stderr，理由同 `render_update_outcome`：展示失败
/// 不能被当成命令失败，两者要能分开测）。
///
/// `--dry-run` 与真跑在此**只差一个分支**：集合总是先由 `compute_version_gc_plan` 算出来，
/// `dry_run` 只决定要不要调 `execute_version_gc_plan`。⇒ 清单与真删的集合**同源**，这是
/// 用户点名的那条要求的实现处。
///
/// 🔴 **`auto_gc_enabled` 只影响一行提示，不影响做不做。** 这一点与第一版**相反**，第一版是
/// "关掉时什么都不做"；改成现在这样是 team-lead 2026-09-20 拍板的，论证比原设计强：
///
/// - 那个开关防的是**系统的自动行为**（`forge update` 自己删东西）；`prune` 是**用户的显式
///   行为**，两者不是一回事（类比：`rm -rf` 不该被"我不喜欢自动清理"挡住）。
/// - 更要紧的是**后果的方向**：按第一版，用户一旦设了这个变量就**再也没有清理能力**——
///   他关掉自动回收（比如曾经被自动删吓到过），想手动回收时被告知"去掉它再跑"。
///   **那正是这次要修的那类问题（"存量永远清不掉"）在另一个入口上重演了一遍。**
///
/// ⇒ 照常执行，但把"这个开关这次没拦住"这件事**变成可见的**：不是静默绕过，也不是静默不干活。
///
/// ⚠️ 与 `keep_recent` 的分工——两者**性质不同，不该用同一个判据处理**：
/// **窗口**（`FORGE_UPDATE_VERSION_GC_KEEP`）是"删除集**怎么算**"的参数，两条路必须一致；
/// **开关**（`FORGE_UPDATE_VERSION_GC_DISABLE`）是"**做不做**"的动作开关，只管自动路径。
pub(crate) fn run_prune_inner<WOut: Write, WErr: Write>(
    layout: &Layout,
    auto_gc_enabled: bool,
    keep_recent: usize,
    dry_run: bool,
    stdout: &mut WOut,
    stderr: &mut WErr,
) -> PruneOutcome {
    if !auto_gc_enabled {
        // 一行提示，然后照常往下跑。措辞里必须同时有：是哪个变量、以及"这次为什么照常"。
        write_line(
            stdout,
            format_args!(
                "  ⚠ 环境变量 {VERSION_GC_DISABLE_ENV} 已设置：`forge update` 的**自动**回收是关着的；\
                 本次是你显式敲的 `forge prune`，照常执行。"
            ),
        );
    }
    let plan = compute_version_gc_plan(layout, keep_recent);
    let rule = match plan.protected.as_deref() {
        Some(current) => format!("保留最近 {keep_recent} 个 + 当前版本 {current}"),
        None => format!("保留最近 {keep_recent} 个（根目录里没有需要保护的当前版本目录）"),
    };
    write_line(stdout, format_args!("安装根目录：{}", layout.install_root.display()));
    write_line(
        stdout,
        format_args!("判定口径：{rule}；本次扫到 {} 个版本目录候选", plan.candidates),
    );

    let results = if dry_run {
        Vec::new()
    } else {
        execute_version_gc_plan(&plan)
    };
    render_prune_outcome(&plan, results, dry_run, stdout, stderr)
}

/// 逐条渲染 + 汇总，并交回 `PruneOutcome`。
///
/// 🔴 **拆出来的理由与 `version_gc_report_from` 逐字相同**：要覆盖"有候选删不掉"那一格的
/// 输出与计数，就得让 `results` 里出现一个 `Failed`，而**在真实目录上诱发删除失败的前提
/// 全都绑在运行身份/平台/挂载形态上**（`chmod` 挡不住 root —— CI 就是 root）。
/// 把 `results` 变成**入参**之后，测试用一份手工构造的结果就能在任何身份下测到同一段渲染
/// 与计数代码，而不必去伪造一个"删不掉的目录"。
fn render_prune_outcome<WOut: Write, WErr: Write>(
    plan: &VersionGcPlan,
    results: Vec<VersionGcDeletion>,
    dry_run: bool,
    stdout: &mut WOut,
    stderr: &mut WErr,
) -> PruneOutcome {
    if dry_run {
        for candidate in &plan.doomed {
            write_line(
                stdout,
                format_args!("{PRUNE_WOULD_DELETE_PREFIX}{}", candidate.path.display()),
            );
        }
    } else {
        for result in &results {
            match result {
                VersionGcDeletion::Deleted { candidate } => write_line(
                    stdout,
                    format_args!("{PRUNE_DELETED_PREFIX}{}", candidate.path.display()),
                ),
                // 🔴 逐条失败走到 stderr，并让退出码非 0（见 `run_prune`）。与自动路径的差别
                //    就在这里：那条路上"清理失败不能算升级失败"（约束⑥，升级本身已完成）；
                //    这条路上"清理"就是用户敲这条命令要的全部，部分成功报成全成功是 §㊽ 那一族。
                VersionGcDeletion::Failed { candidate, error } => write_line(
                    stderr,
                    format_args!("⚠ 删除失败：{}（版本 {}）：{error}", candidate.path.display(), candidate.name),
                ),
            }
        }
    }

    let removed = results
        .iter()
        .filter(|r| matches!(r, VersionGcDeletion::Deleted { .. }))
        .count();
    let freed: u64 = results
        .iter()
        .filter_map(|r| match r {
            VersionGcDeletion::Deleted { candidate } => Some(candidate.bytes),
            VersionGcDeletion::Failed { .. } => None,
        })
        .sum();
    let failed = results.len() - removed;

    // 汇总。⚠️ 两点都是有牙齿的：
    // 1. **以 `合计：` 开头**，不在第一个字上与逐条前缀重合（见那两个常量的注释）；
    // 2. `--dry-run` 那一支**不许出现"已删除"**——它的输出会被用户贴进聊天/文档，动词说错
    //    就等于把一次没发生的删除说成发生了。
    if plan.doomed.is_empty() {
        write_line(stdout, format_args!("没有出界的旧版本目录，无需回收。"));
    } else if dry_run {
        write_line(
            stdout,
            format_args!(
                "合计：将删除 {} 个旧版本目录，可回收 {}。--dry-run：以上一个字节都没有删。",
                plan.doomed.len(),
                format_bytes(plan.doomed_bytes())
            ),
        );
    } else if failed == 0 {
        write_line(
            stdout,
            format_args!("合计：已删除 {removed} 个旧版本目录，回收 {}。", format_bytes(freed)),
        );
    } else {
        write_line(
            stdout,
            format_args!(
                "合计：已删除 {removed} 个旧版本目录，回收 {}；另有 {failed} 个没能删除（原因见上）。",
                format_bytes(freed)
            ),
        );
    }

    PruneOutcome { plan: plan.clone(), results, dry_run }
}

/// 手动入口的退出码映射。
///
/// **单独抽成纯函数是为了它能被测**：`run_prune` 自己读 `dirs::home_dir()`、注入不了，而
/// "有删不掉的就不许报成功"这条判据不能只靠读一遍代码就当验过（§㊽：错了要会响）。
fn prune_exit_code(failed: usize) -> ExitCode {
    if failed > 0 { ExitCode::Infra } else { ExitCode::Success }
}

/// `forge prune` 的入口。
///
/// **退出码**：全部删成（或本来就没东西可删）⇒ `Success`；有删不掉的 ⇒ `Infra(3)`。参照实现
/// 是 `cli/history.rs::gc` 的同一条取舍——"部分成功"不能看起来像"全清干净了"（用户以为
/// 空间回来了，实际还占着盘）。
///
/// ⚠️ 它与自动路径**刻意不同**：那条路上回收失败不改变升级的退出码（约束⑥），因为升级本身
/// 已经完成；这条路上"清理"就是用户要的全部，所以它必须说话。
///
/// **同步函数**：它只读写本机目录，没有任何需要 `await` 的东西——不为了跟邻居长得一样把它
/// 包成 `async`（同 `history::run` 旁边那条注释的取舍）。
pub fn run_prune(args: PruneArgs) -> ExitCode {
    let home = match dirs::home_dir() {
        Some(home) => home,
        None => {
            write_stderr_line(format_args!("✕ 定位家目录失败，无法确定安装布局"));
            return ExitCode::Infra;
        }
    };
    // ⚠️ `for_current_platform` 而不是 `from_home`：理由与 `forge update` 那边逐字相同
    // （Windows 的安装根是 `%LOCALAPPDATA%\Programs\forge`，用 unix 布局推导会扫错地方，
    // 而现象只是"这台机器上 prune 永远说没什么可清理"）。见 `update::run` 里那段。
    let layout = Layout::for_current_platform(&home);
    let stdout = std::io::stdout();
    let stderr = std::io::stderr();
    let mut stdout = stdout.lock();
    let mut stderr = stderr.lock();
    let outcome = run_prune_inner(
        &layout,
        // ⚠️ 传的是**自动路径**那个开关的状态，但它在这里**只决定要不要打一行提示**，
        //    不决定做不做（理由见 `run_prune_inner` 的文档注释：开关防的是自动行为，
        //    prune 是显式行为；而"设了就再也清不掉"正是这次要修的那类问题）。
        version_gc_enabled(),
        keep_recent_versions(),
        args.dry_run,
        &mut stdout,
        &mut stderr,
    );
    // 落一条结构化记录：终端那几行是给人看的，这一条进 `clientlog`，`forge report` 能带回来
    // （"用户说清了 200 MB，事后想知道到底删了哪些"时，只有这一条是机器可读的）。
    tracing::info!(
        dry_run = outcome.dry_run,
        doomed = outcome.plan.doomed.len(),
        removed = outcome.removed(),
        bytes_freed = outcome.bytes_freed(),
        failed = outcome.failed(),
        "forge prune 结束"
    );
    prune_exit_code(outcome.failed())
}
fn file_name_of(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "forge".to_string())
}

/// unix：`std` 自带。
///
/// ⚠️ **2026-09-14 更新（批次 4）**：这个函数的注释原来写着"非 unix 的 `Err` 分支是理论不可达，
/// 因为 `run()` 会先把 Windows 拦下来"——**那已经不对了**：Windows 现在放行（`self_replace_support_for`
/// 返回 `Supported`），换指针走的是 [`point_current_at`]（`current` 元数据文件），**根本不建软链**。
/// ⇒ 这个函数的非 unix 分支现在**仍然**是 Err，但理由变了：不是"平台被拦住所以走不到"，而是
/// "Windows 那条路不经过这里"（调用点已经按 `cfg!(windows)` 分派）。真要有人删掉分派直接调它，
/// **拿到的是一句明确的 Err**，不是静默建了个没人用的软链。
#[cfg(unix)]
fn unix_symlink(target: &Path, link: &Path) -> Result<()> {
    std::os::unix::fs::symlink(target, link)
        .with_context(|| format!("创建临时软链失败：{} → {}", link.display(), target.display()))
}
#[cfg(not(unix))]
fn unix_symlink(target: &Path, link: &Path) -> Result<()> {
    let _ = (target, link);
    Err(anyhow!(
        "当前平台没有实现 forge update 的当前版本指针机制（见 self_replace_support_for）"
    ))
}

/// 让刚落盘的二进制可执行。
///
/// **非 unix 返回 `Ok(())` 不是降级、不是没做**：Windows 上"能不能执行"由扩展名（`forge.exe`）
/// 决定，没有权限位这一层——所以"什么都不做"就是正确行为。这与 `unix_symlink` 的非 unix
/// 分支性质不同（那个是真的没实现），两者不要放在一起理解。
#[cfg(unix)]
fn set_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .with_context(|| format!("chmod +x 失败：{}", path.display()))
}
#[cfg(not(unix))]
fn set_executable(path: &Path) -> Result<()> {
    let _ = path;
    Ok(())
}

/// macOS：清 quarantine。下载来的可执行文件带着 `com.apple.quarantine` 时，Gatekeeper 会在
/// **第一次执行**时弹一个无法交互的对话框——在这个命令的语境里表现为"自检莫名失败"。
///
/// ⚠️ 属性不存在是常态（自己编译的、或本来就没经过浏览器），不当错误；真失败也只 warn：
/// 它不是数据完整性问题，把一次可完成的更新因此中止反而更糟。
#[cfg(target_os = "macos")]
fn strip_quarantine(path: &Path) {
    match std::process::Command::new("/usr/bin/xattr")
        .args(["-d", "com.apple.quarantine"])
        .arg(path)
        .output()
    {
        Ok(out) if out.status.success() => {
            tracing::debug!(path = %path.display(), "已清除 quarantine 属性");
        }
        Ok(out) => {
            tracing::warn!(
                path = %path.display(),
                stderr = %String::from_utf8_lossy(&out.stderr).trim(),
                "清除 quarantine 属性未成功（多数情况是本来就没有这个属性）"
            );
        }
        Err(err) => {
            tracing::warn!(error = %err, "调 /usr/bin/xattr 失败，跳过 quarantine 清理");
        }
    }
}
#[cfg(not(target_os = "macos"))]
fn strip_quarantine(_path: &Path) {}

// ── 平台标识 ───────────────────────────────────────────────────────────────────
//
// 这一节是**平台差异的唯一落点**（docs/design/34 §4.4）。两条结论各自独立、不要合并理解：
//
// | 问题 | 谁回答 | 现在的答案 |
// |---|---|---|
// | 「manager 上有没有这个平台的产物可下？」 | `release_platform_for` | 五个平台**都在支持列表里**（含 `windows-x86_64` 与 `macos-x86_64`）；某个 release 里**实际有没有**那个包由 manager 的数据决定——`forge update` 问的就是这件事，`RELEASE_INCOMPLETE(409)` 是它的正常答案 |
// | 「这台机器能不能安全地替换自己正在跑的二进制？」 | `self_replace_support_for` | unix 靠软链、**windows 也 Supported**（批次 4 落地的 `current` 指针 + `bin\forge.cmd` 垫片，机制见下面 `self_replace_support_for` 的文档） |
//
// ⚠️ **两条都在 `run()` 里、都在任何有副作用的动作之前生效**：一条平台闸门挡不住另一条要挡
// 的东西——"有产物可下"不代表"换得上去"，反过来"换得上去"也不代表"有产物"。
//
// 🔴 **这两格 2026-09-16 改过一次，原答案已过期**（原写的是「windows 目前确实没有产物」/
// 「windows 不能（本轮）」）。留着它们有害：**表格比它否定掉的实现高 80 行**，
// 读者先看到的是错的那一份（CLAUDE.md §㊹ 那一族）。改平台支持范围时，**这一块、下面两个
// 函数的文档、以及 `release_platform_for` 报错文案里列的平台清单**要一起看。

/// 本二进制的发布平台串。**CI 出五个平台**（macos-arm64 / macos-x86_64 / linux-x86_64 /
/// linux-aarch64 / windows-x86_64），所以不支持时报错要说清是"没有这个产物"，不是"代码没移植"——两种情况的
/// 下一步动作完全不同（七.1 同一条要求）。
pub(crate) fn release_platform() -> Result<String> {
    release_platform_for(std::env::consts::OS, std::env::consts::ARCH)
}

/// 拆开成纯函数只为可测：闸门在**下载之前**触发，用编译期常量测不到另外几个分支，
/// 而"各种不支持情况说同一种话"正是七.1 点名要避免的。
///
/// ⚠️ **这里和 `install-core.sh` 的 `forge_detect_platform` 是同一张表的两个实现**
/// （一侧是 Rust、一侧是 shell，合并不掉）：**加平台时两边都要加**，并且下面的报错文案里
/// 列的平台清单也要跟着改——漏改文案就是"说了但说错了"，它不报错、格式也对，
/// 只是把人指到一个错误的方向（CLAUDE.md 里那条统领纪律的原话）。
pub(crate) fn release_platform_for(os: &str, arch: &str) -> Result<String> {
    match (os, arch) {
        ("macos", "aarch64") => Ok("macos-arm64".to_string()),
        ("macos", "x86_64") => Ok("macos-x86_64".to_string()),
        ("linux", "x86_64") => Ok("linux-x86_64".to_string()),
        // 手机沙盒里的 Linux（iSH / PRoot）是 aarch64 + musl，与 linux-x86_64 不可互换。
        ("linux", "aarch64") => Ok("linux-aarch64".to_string()),
        // 2026-09-14 加（docs/design/34 批次 4）。⚠️ 它与上面三个**不同性质**：manager 的
        // `KNOWN` 里有它、`REQUIRED` 里**没有**——历史 release 没有 Windows 包是合法的历史状态，
        // 所以"这个 tag 必须带 Windows 包"由 CI 的单平台断言保证，不由 manager 的齐备性保证
        // （完整理由见 `manager/src/lib/client-release-store.ts` 里 KNOWN 那段注释）。
        // 对 `forge update` 来说这没有区别：它问的是"这个平台**有没有**产物可下"。
        ("windows", "x86_64") => Ok("windows-x86_64".to_string()),
        _ => Err(anyhow!(
            "这个平台（{os}-{arch}）没有 forge CLI 发布产物（CI 目前只出 macos-arm64 / \
             macos-x86_64 / linux-x86_64 / linux-aarch64 / windows-x86_64），\n  \
             自更新无从下载起，已放弃。"
        )),
    }
}

/// 「这台平台能不能安全地把**正在运行的自己**换成另一份二进制」。
///
/// 这是 `forge update` 真正的平台前提，和"有没有产物可下"是两件事（见上面那张表）。
/// 拆成纯函数（吃 `os` 字符串）是为了能在**任何宿主上**测到每个分支——用 `cfg!(windows)`
/// 的话 macOS 上的测试永远测不到 Windows 那一支，而"Windows 拒绝得对不对"恰恰是这里唯一
/// 需要验证的东西（docs/design/34 §5.1：Mac 上做不了 Windows 的 runtime 验收，但**平台
/// 判定本身**是纯逻辑，可以）。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SelfReplaceSupport {
    Supported,
    /// 不支持 + **给用户看的原因与下一步**。不是笼统的"不支持"，理由见七.1 同一条要求。
    Unsupported(String),
}

/// 见 [`SelfReplaceSupport`]。
///
/// 🔴 **2026-09-14 起 Windows 是 `Supported`**（批次 4）——原来那三条"必须一起解决"的理由里，
/// ① 已经被**安装布局本身**解决了，② 由下面这个布局定死，③ 由 PowerShell 安装器落地：
///
/// | 原理由 | 现在的答案 | 机制 |
/// |---|---|---|
/// | ① "不能删/改名/覆盖正在运行的 exe" | **不需要碰它** | 我们跑在 `versions\<旧版本>\forge.exe`，新版本落在 `versions\<新版本>\forge.exe`——**是两个不同的文件**，所以"替换正在运行的文件"这件事根本不发生。要换的只有一个**小元数据文件** `current`（从没被任何进程打开过，不受镜像段锁约束） |
/// | ② "当前版本指向谁"没有定义 | 定义了 | `%LOCALAPPDATA%\Programs\forge\current` 存版本号；`bin\forge.cmd` 是**内容固定**的垫片（它不随版本更新 ⇒ 也不会被"正在运行"锁住），读 `current` 再转发 |
/// | ③ 安装器还没写 | 已写 | `forge-cc-plugin/skills/forge/install-forge.ps1`（同一套布局，同一个指针文件） |
///
/// ⚠️ **① 之所以能不碰正在运行的 exe，靠的是"我们确实跑在 `versions\<v>\` 里"**——这个前提
/// 由**位置闸门**（`perform_update_inner` 的 ⓪）在**任何网络请求之前**保证，而 Windows 那一侧
/// 的判据比 unix 更严：不只要在安装根目录之下，还必须**恰好**是 `<root>\versions\<版本>\forge.exe`
/// （见 [`windows_managed_exe_version`]）。在别处运行（开发构建、手工复制的 exe）⇒ 位置闸门拒绝，
/// 用户被明确告知"用安装器装一遍"，而不是在停掉 daemon、落好新二进制之后才发现换不上去。
pub(crate) fn self_replace_support_for(os: &str) -> SelfReplaceSupport {
    match os {
        // unix：`~/.local/bin/forge` 是一条软链，换链是原子的、且**不需要碰正在运行的那个
        // 文件**（旧二进制一直活到进程退出）。这是既有实现（九.3），也是它能成立的全部理由。
        "macos" | "linux" => SelfReplaceSupport::Supported,
        // windows：机制是 `%LOCALAPPDATA%\Programs\forge\current` 这个小元数据文件
        // （+ 内容固定的 `bin\forge.cmd` 垫片），理由见上面那张表。
        "windows" => SelfReplaceSupport::Supported,
        // 🔴 **没考虑过的平台一律拒绝**，理由与 `daemon/transport.rs` / `hooks/supervision.rs`
        // 里那两条 `compile_error!` 同源：**新增平台必须显式声明"当前版本指向谁"这个契约**，
        // 不能因为这里恰好没有拒绝分支就默默放行——放行的后果是"落好新二进制、停掉 daemon
        // 之后才发现没有指针可翻"，比直接拒绝糟得多。
        other => SelfReplaceSupport::Unsupported(format!(
            "这个平台（{other}）上还没有定义「当前版本指向谁」——`forge update` 靠一个**可原子替换的\
             指针**（unix 是软链、windows 是 current 元数据文件）来切换版本，没有它就没法在不碰\
             正在运行的可执行文件的前提下换版本。\n  \
             新增平台时必须显式声明它的指针机制（并同步安装器与位置闸门），本条拒绝是**有意的**，\
             不是「还没支持」：请改用安装脚本重装来升级（docs/client/06 分发与安装）。"
        )),
    }
}

/// Windows 上"这个正在运行的 exe 是不是**安装器管的**那份"，是的话返回它的版本号。
///
/// 判据刻意**比 unix 的位置闸门严**：unix 只要求"在安装根目录之下"（因为换的是根目录下那条
/// 软链，跑在子目录里也能换），而 Windows 换的是 `current` 指针 ⇒ 必须**恰好**跑在
/// `<root>\versions\<版本>\forge.exe` 上，否则指针翻了也换不掉当前这个进程（下一次调用
/// 还是那个旧文件）。⇒ 判据写成"路径形状"而不是"父目录前缀"，两种漏判的方向不同：
/// 松了 ⇒ 翻完指针看起来成功、实际什么也没变（静默）；严了 ⇒ 只是拒绝并要求重装（响亮）。
///
/// 返回 `Some(版本号)` 而不是 `bool`：调用方（`perform_update`）还要用这个版本号判断
/// "新下载的是不是就是当前这个"（`NothingToDo`），以及决定 `versions\` 下要不要新建目录。
///
/// ⚠️ **这是纯函数、在任何平台上都能跑单测**（`os` 与路径都由调用方给），所以 Windows 侧
/// 的这半判据不必等真机——真机上要验的是"指针翻转真的生效"，见 docs/design/34 §5.2 第 24 项。
///
/// 🔴 **为什么不用 `Path::components()` / `strip_prefix` 而要先把分隔符规范化**（第一版就是
/// 那么写的，被自己的测试当场抓住）：`std::path` 的分隔符语义**跟宿主平台走**——在 macOS/Linux
/// 上 `\` 是普通字符，`r"versions\1.2.3\forge.exe"` 只是**一个**组件。于是同一份判据在
/// Windows 上对、在 Mac 的测试里错，而这条判据**唯一的价值就是能被测到**（生产只在 Windows 跑）。
/// 规范化（`\` → `/`）之后，两个平台对同一份输入给出同一个结论，测试才真的测到了生产那条路径。
pub(crate) fn windows_managed_exe_version(exe: &Path, install_root: &Path) -> Option<String> {
    fn normalized(p: &Path) -> String {
        p.to_string_lossy().replace('\\', "/")
    }
    let exe = normalized(exe);
    let root = normalized(install_root);
    let root = root.trim_end_matches('/');
    // 前缀比较**忽略 ASCII 大小写**：Windows 路径大小写不敏感，而这是这条闸门唯一允许的"松"
    // ——它的方向是"别把合法安装误拒"，不是"别误放"（形状判据在下面照旧要到组件级）。
    // `get(..len)` 而不是切片：路径里可能有非 ASCII，硬切字节会把一个字符劈开（那是 panic）。
    let head = exe.get(..root.len())?;
    if !head.eq_ignore_ascii_case(root) {
        return None;
    }
    let rest = exe[root.len()..].trim_start_matches('/');
    // 只比路径组件（不比字符串）：`<root>/versions2/...` 这种名字不能被误判成在
    // `<root>/versions/` 之下（字符串前缀会中招，而"多一个字符也算在里头"这类误判正是
    // 位置闸门最不该有的松法）。
    match rest.split('/').collect::<Vec<_>>().as_slice() {
        ["versions", version, file] if !version.is_empty() && file.eq_ignore_ascii_case("forge.exe") => {
            Some((*version).to_string())
        }
        // 少了/多了层级、文件名不是 forge.exe（垫片、别的工具）、或压根不在根目录下。
        _ => None,
    }
}

// ── 顶层编排 ──────────────────────────────────────────────────────────────────

/// 更新过程的终态。动态行只负责显示过程，最终状态必须单独收尾，避免失败时留下一个停在
/// 中途的百分比，让用户把"进程已退出"误读成"还在下载"。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProgressFinish {
    Updated,
    NothingToDo,
    Failed,
}

/// 更新进度的最小接口。传输层只报告原始字节数，终端层决定 TTY 动态行还是非 TTY 静态行；
/// 这样机器面 stdout/NDJSON 不会被进度文字污染，测试也能注入自己的输出缓冲区。
trait UpdateProgressSink {
    fn phase(&mut self, name: &str);
    fn download_started(&mut self);
    fn download(&mut self, progress: DownloadProgress);
    fn finish(&mut self, result: ProgressFinish);
}

/// `forge update` 的 stderr 进度渲染器：TTY 用 `\r` 覆盖同一行，非 TTY 每个阶段只写一行。
/// 不使用新依赖；`format_bytes`/`format_throughput` 与 `forge pull` 共用同一套单位和措辞。
struct TerminalProgress<W> {
    writer: W,
    tty: bool,
    started: bool,
    line_len: usize,
    last_render: Option<Instant>,
    last_static_download_report: Option<u64>,
    download_started_at: Option<Instant>,
}

impl TerminalProgress<std::io::Stderr> {
    fn stderr() -> Self {
        let writer = std::io::stderr();
        let tty = writer.is_terminal();
        TerminalProgress::new(writer, tty)
    }
}

impl<W: Write> TerminalProgress<W> {
    fn new(writer: W, tty: bool) -> Self {
        Self {
            writer,
            tty,
            started: false,
            line_len: 0,
            last_render: None,
            last_static_download_report: None,
            download_started_at: None,
        }
    }

    fn write_tty(&mut self, text: &str, finish: bool) {
        let width = text.chars().count();
        let padding = " ".repeat(self.line_len.saturating_sub(width));
        let _ = write!(self.writer, "\r{text}{padding}");
        if finish {
            let _ = writeln!(self.writer);
            self.started = false;
            self.line_len = 0;
        } else {
            self.started = true;
            self.line_len = width;
        }
        let _ = self.writer.flush();
    }

    fn write_static(&mut self, text: &str) {
        let _ = writeln!(self.writer, "{text}");
        let _ = self.writer.flush();
        self.started = true;
    }
}

fn download_progress_text(progress: DownloadProgress, elapsed: Duration) -> String {
    match progress.total.filter(|total| *total > 0) {
        Some(total) => {
            let percent = ((progress.received as f64 / total as f64) * 100.0).min(100.0);
            format!(
                "forge update: 下载 {} / {} ({percent:.0}%) · {} · {}",
                format_bytes(progress.received),
                format_bytes(total),
                format_duration(elapsed),
                format_throughput(progress.received, elapsed)
            )
        }
        None => format!(
            "forge update: 已下载 {} · {} · {}",
            format_bytes(progress.received),
            format_duration(elapsed),
            format_throughput(progress.received, elapsed)
        ),
    }
}

impl<W: Write> UpdateProgressSink for TerminalProgress<W> {
    fn phase(&mut self, name: &str) {
        self.last_render = Some(Instant::now());
        let text = format!("forge update: {name}");
        if self.tty {
            self.write_tty(&text, false);
        } else {
            self.write_static(&text);
        }
    }

    fn download_started(&mut self) {
        self.download_started_at = Some(Instant::now());
        self.last_static_download_report = None;
    }

    fn download(&mut self, progress: DownloadProgress) {
        let elapsed = self
            .download_started_at
            .map(|started| started.elapsed())
            .unwrap_or_default();
        if !self.tty {
            let last = self.last_static_download_report.unwrap_or(0);
            let should_report = match progress.total.filter(|total| *total > 0) {
                Some(total) => {
                    let step = (total / 10).max(1);
                    progress.received >= total || progress.received.saturating_sub(last) >= step
                }
                None => {
                    progress.received > 0
                        && progress.received.saturating_sub(last) >= 1024 * 1024
                }
            };
            if should_report {
                self.write_static(&download_progress_text(progress, elapsed));
                self.last_static_download_report = Some(progress.received);
            }
            return;
        }

        let now = Instant::now();
        let complete = progress.total.is_some_and(|total| progress.received >= total);
        if !complete
            && self
                .last_render
                .is_some_and(|last| now.duration_since(last) < Duration::from_millis(100))
        {
            return;
        }
        self.write_tty(&download_progress_text(progress, elapsed), false);
        self.last_render = Some(now);
    }

    fn finish(&mut self, result: ProgressFinish) {
        if !self.started {
            return;
        }
        let text = match result {
            ProgressFinish::Updated => "forge update: 更新完成",
            ProgressFinish::NothingToDo => "forge update: 无需更新",
            ProgressFinish::Failed => "forge update: 更新失败",
        };
        if self.tty {
            self.write_tty(text, true);
        } else {
            let _ = writeln!(self.writer, "{text}");
            let _ = self.writer.flush();
            self.started = false;
        }
    }
}

/// 一次更新的全部输入。做成结构体是因为这几样在测试里都要能换：假 manager（axum）、假布局
/// （temp dir）、假 daemon socket（temp dir 里的真 unix listener）、假"新二进制"（一个 shell
/// 脚本）。少了可注入这一层，九.3 那几条失败分支就只能靠人肉复现，而它们恰恰是最不该靠人
/// 试的几条。
pub(crate) struct UpdateRun<'a> {
    pub mgr: &'a ManagerClient,
    pub layout: &'a Layout,
    pub daemon_sock: &'a Path,
    pub current_exe: &'a Path,
    pub local: LocalVersion,
    /// 发布平台串。**注入而不是在 `perform_update` 里读编译期常量**：否则整条下载路径的测试
    /// 只有在"宿主正好是 CI 会出产物的那两个平台之一"时才跑得起来——本轮在 arm64 容器里
    /// 就有 8 条测试因为 `linux-aarch64` 撞上平台闸门而失败，看起来像代码坏了，其实是测试
    /// 依赖了宿主架构（§74：探针的运行环境与被测对象的环境不是一回事）。
    pub platform: String,
    pub force: bool,
    pub force_downgrade: bool,
    pub daemon_timeout: Duration,
    /// 换链成功之后"要不要把 daemon 换成新二进制重新拉起来"这一步的策略。生产传
    /// `&RealDaemonRestarter`，测试传能记录调用/能控制成败的假替身——见 [`DaemonRestarter`]
    /// 文档：这一步要 fork 子进程，不抽出来就没法在单测里覆盖"原来在跑/没在跑/拉起失败"
    /// 这三支。
    pub daemon_restarter: &'a dyn DaemonRestarter,
}

impl UpdateRun<'_> {
    #[cfg(unix)]
    /// `perform_update` 的方法形态——纯粹是给测试少写一层 `&`，没有别的行为。
    #[cfg(test)]
    pub(crate) async fn perform(&self) -> Result<UpdateOutcome> {
        perform_update(self).await
    }
}

/// 开发构建那一档的回显。
///
/// 🔴 拆成纯函数并分两种说法，是因为**真机演示暴露了一个空档**：只加 `--force-downgrade`
/// 时会先被开发构建这一档拦下来，而原回显只提 `--force`——用户已经加了他以为"足够明确"的
/// 开关，结果什么都没发生、还被指去加别的东西，很容易判定成自己命令敲错了。
/// 两个 flag 的分工（九.2 要求它们语义不同）必须在同一句话里说清哪个管哪一段。
fn dev_skip_message(raw: &str, force_downgrade: bool) -> String {
    if force_downgrade {
        format!(
            "当前是开发构建 `{raw}`，无法判断是否需要更新。\n  \
             ⚠ `--force-downgrade` 单独用**不生效**——它只管「比较出来本地更新时要不要降级」，\n  \
             不负责让开发构建参与比较。确实要退回 manager 上的版本，请 `--force --force-downgrade` 一起加。"
        )
    } else {
        format!("当前是开发构建 `{raw}`，无法判断是否需要更新（加 --force 可强行比较一次）。")
    }
}


///
/// 🔴 **为什么不只分"成功/失败"两种**：本仓库对退出码有一条统一规则（`cli/mod.rs` 文件头 +
/// `cli/exit_codes.rs` 那张编译期穷举表）——manager 给出的确定性否决走 `Usage(2)`、
/// 暂时性的走 `NotReady(4)`，而"命令没错、外部状态也不对"才落 `Infra(3)`。
/// 如果 `forge update` 把所有拒绝都塞进 `Err` ⇒ 全落 Infra(3)，那就成了第四条命令自己发明
/// 一套退出码语义（AS 插件/CI 按退出码分支时会被这个不一致坑到，正是 §㉞ 那类分歧）。
#[derive(Debug)]
pub(crate) enum UpdateOutcome {
    /// 什么都不做，且这是正常结果（开发构建跳过 / 已最新 / 本地比 manager 新）。
    NothingToDo(String),
    /// 本地就能判定的用法问题（位置闸门）⇒ `Usage(2)`：重试同一条命令永远不会变好。
    RefusedUsage(String),
    /// 暂时性中止（daemon 没退出）⇒ `NotReady(4)`：把那个 daemon 处理掉之后重发会成功。
    AbortedTransient(String),
    /// manager 的拒绝 ⇒ 按 `exit_codes` 表逐码映射（与 jobs/cancel/inspect 同一张表）。
    Rejected { stage: &'static str, rejected: crate::api::Rejected },
    /// 🔴 `gc` 是**换链成功且回读校验通过之后**那次旧版本目录回收的原始事实（约束⑦）。
    /// **它不是更新结果的一部分**：回收失败不改变退出码、也不改变"已更新"这个结论，
    /// 只是必须让用户看得见（约束⑥）。放在这个变体里而不是当场打印，是为了让它走
    /// 与其它结论同一条展示路径（`render_update_outcome` 的注入式输出）——当场打印会
    /// 绕开那条路径，也会绕开 `--quiet` 的语义与 BrokenPipe 的吞错处理。
    /// `daemon_restart`：升级前 daemon 在不在跑、重新拉起是否成功——同样**不改变**这次升级
    /// 的结论（约束⑥同款：`gc.failures` 可见但不改退出码，这里的 `Failed(_)` 也一样）。
    Updated {
        from: String,
        to: String,
        origin: Option<String>,
        link: PathBuf,
        gc: VersionGcReport,
        daemon_restart: DaemonRestart,
    },
    /// `--check` 的结论 ⇒ **退出码恒 0**：它不是"这次命令干成了什么/失败了什么"，而是
    /// "查询到什么状态"。混入状态码会让 `set -e` 脚本在"发现有新版本"这一步意外中断，
    /// 而那根本不是错误（design/37 §3.8 已推翻初稿的"退出码 10"）。
    Check(CheckReport),
}

impl UpdateOutcome {
    /// 结论 → 退出码。**只有 `Err` 才算基础设施失败**，其余按上面那条统一规则走。
    pub(crate) fn exit_code(&self) -> ExitCode {
        match self {
            Self::NothingToDo(_) | Self::Updated { .. } => ExitCode::Success,
            Self::RefusedUsage(_) => ExitCode::Usage,
            Self::AbortedTransient(_) => ExitCode::NotReady,
            Self::Rejected { rejected, .. } => {
                super::exit_codes::exit_code_for_rejected(rejected)
            }
            // `--check` 恒 0：查询到的状态不是"命令失败"，见变体上的文档。
            Self::Check(_) => ExitCode::Success,
        }
    }
}

#[cfg(unix)]
/// 编排。**顺序即安全边界**，不重排（见文件头）。
#[cfg(test)]
pub(crate) async fn perform_update(run: &UpdateRun<'_>) -> Result<UpdateOutcome> {
    let mut progress = NoopUpdateProgress;
    perform_update_with_progress(run, &mut progress).await
}

/// 什么都不显示的进度 sink。两个用处、**同一个实现**（§67：同一个动作有 N 个调用点时要让
/// 它们共用，否则形态会分叉）：
/// - 生产：`forge update --quiet`（design/37 §3.8「抑制进度行」）与 `--check`
///   （查询不该往外喷"下载 CLI 发布物"这类过程行）；
/// - 测试：不需要阶段序列的用例。
struct NoopUpdateProgress;

impl UpdateProgressSink for NoopUpdateProgress {
    fn phase(&mut self, _name: &str) {}
    fn download_started(&mut self) {}
    fn download(&mut self, _progress: DownloadProgress) {}
    fn finish(&mut self, _result: ProgressFinish) {}
}

async fn perform_update_with_progress(
    run: &UpdateRun<'_>,
    progress: &mut dyn UpdateProgressSink,
) -> Result<UpdateOutcome> {
    let result = perform_update_inner(run, progress).await;
    progress.finish(match &result {
        Ok(UpdateOutcome::Updated { .. }) => ProgressFinish::Updated,
        Ok(UpdateOutcome::NothingToDo(_)) => ProgressFinish::NothingToDo,
        // `--check` 不是更新过程的一次收尾，它只是同一个 sink 上不产生任何阶段
        //（`--check`/`--quiet` 都注入空 sink）⇒ 按"没有可收尾的东西"处理。
        Ok(UpdateOutcome::Check(_)) => ProgressFinish::NothingToDo,
        Ok(UpdateOutcome::RefusedUsage(_)
        | UpdateOutcome::AbortedTransient(_)
        | UpdateOutcome::Rejected { .. })
        | Err(_) => ProgressFinish::Failed,
    });
    result
}

async fn perform_update_inner(
    run: &UpdateRun<'_>,
    progress: &mut dyn UpdateProgressSink,
) -> Result<UpdateOutcome> {
    // ⓪ 位置闸门：不在本安装器管理的位置就别动任何东西（先于网络，省一次无谓往返，
    // 更重要的是：一个跑在 `/target/debug/forge` 上的开发二进制不该有机会改用户的 ~/.local）。
    //
    // 🔴 **生产路径上这一格永远不会触发**——`run()` 在**建锁之前**已经判过同一条判据
    //（`gate_check` 的第一格，用的是同一个 `exe_is_managed`），两个输入在同一个进程里不会变。
    // 留在这里是给**绕过 `run()` 直接调本函数**的调用方保的不变量（测试就是这么调的，
    // 它断言"位置闸门之前一次请求都不发"）。⇒ 这是同一判据的第二个**调用点**，不是第二份
    // 判据：文本走 `unmanaged_refusal`，谓词走 `exe_is_managed`，两处共用。
    // ⚠️ 平台闸门**不在这里**：它是 `run()` 的职责，走到本函数时早已通过（见 `gate_check`）。
    if !exe_is_managed(run.current_exe, run.layout) {
        // 用法档而不是 Infra：这条拒绝跟"当前二进制在哪"这个事实绑定，重试一百次也一样。
        // 退出码语义（`RefusedUsage` ⇒ `Usage(2)`）**与改动前逐字相同**。
        return Ok(UpdateOutcome::RefusedUsage(unmanaged_refusal(
            run.current_exe,
            &run.layout.install_root,
        )));
    }

    progress.phase("检查最新版本");
    let latest = match run.mgr.get_client_latest().await? {
        Ok(latest) => latest,
        Err(rejected) => return Ok(UpdateOutcome::Rejected { stage: "latest", rejected }),
    };

    match decide(&run.local, &latest, run.force, run.force_downgrade) {
        Ok(Action::SkipDevBuild { raw }) => {
            Ok(UpdateOutcome::NothingToDo(dev_skip_message(&raw, run.force_downgrade)))
        }
        Ok(Action::UpToDate { version }) => {
            let origin_note = latest
                .origin
                .as_deref()
                .map(|o| format!("（来源 {o}）"))
                .unwrap_or_default();
            Ok(UpdateOutcome::NothingToDo(format!(
                "已是最新：forge {version}{origin_note}"
            )))
        }
        Ok(Action::WarnManagerBehind { local, latest: behind }) => {
            Ok(UpdateOutcome::NothingToDo(format!(
                "本地版本 {local} 比 manager 当前 latest {behind} 更新 ⇒ manager 落后，**不做任何替换**。\n  \
                 确实要退回 manager 上那个版本，请显式加 --force-downgrade（默认绝不自动降级，见 design/24 九.2）。"
            )))
        }
        Err(err) => Err(err),
        Ok(Action::Upgrade { ref to, .. } | Action::Downgrade { ref to, .. }) => {
            // ① 下载精确版本（不是 latest 别名——防查询与下载之间被 activate 顶掉，十）。
            let platform = run.platform.as_str();
            let target_version = to.clone();
            progress.phase("下载 CLI 发布物");
            progress.download_started();
            let mut on_download_progress = |download_progress| progress.download(download_progress);
            let download = match run
                .mgr
                .download_client_release_with_progress(
                    &target_version,
                    platform,
                    &mut on_download_progress,
                )
                .await?
            {
                Ok(d) => d,
                Err(rejected) => {
                    return Ok(UpdateOutcome::Rejected { stage: "download", rejected });
                }
            };
            // 响应头说的版本必须就是我们请求的那个：不一致说明中间有人换了内容
            // （镜像/代理/服务端 bug），这种"看起来成功"的传输不能装。
            if normalize_version(&download.version) != LocalVersion::Release(target_version.clone()) {
                return Err(anyhow!(
                    "响应头 X-Forge-Client-Version 是 `{}`，与请求的版本 {target_version} 不一致，放弃替换",
                    download.version
                ));
            }
            // ② 校验 + ③ 解压 + ④ 落盘（tmp→rename）+ ⑤ chmod/quarantine + ⑥ 自检
            progress.phase("校验并解压下载内容");
            let binary = verify_and_gunzip(&download.bytes, &download.sha256_expected)?;
            // 🔴 落点分形态（docs/design/37 §2.3）：unix 先把新版本落进 **staging**，
            // 自检通过之前绝不碰 live；Windows 维持原样（落版本目录，指针在后面翻）。
            let windows_layout = run.layout.windows_layout;
            let dest = if windows_layout {
                run.layout.versioned_binary(&target_version)
            } else {
                run.layout.staging_binary(&target_version)
            };
            progress.phase("写入新版本");
            write_binary_atomically(&dest, &binary).await?;
            progress.phase("自检新版本");
            if let Err(err) = self_check(&dest, &target_version).await {
                // 自检没过：只删刚落的这一份（unix 上是整只 staging/<版本>/，windows 上是版本
                // 目录那份），别在盘上留一个"装了但没人用"的坏文件。**live / 软链 / `current`
                // 一个字节没动**，所以现网用的仍是旧版本。
                let _ = tokio::fs::remove_file(&dest).await;
                if !windows_layout {
                    // 目录也一起收（文档 §2.3.4 ④ 写的是"删 staging/<version>/"）：留着空目录
                    // 会让"这次失败过"与"这次是首次安装"在下一次更新时看起来一模一样。
                    let _ = tokio::fs::remove_dir(run.layout.staging_dir(&target_version)).await;
                }
                // 🔴 `{err:#}` 而不是 `{err}`：后者只打顶层 context，把底下的 `io::Error`
                // （**含 errno**）整条丢掉。CI 2026-09-11 那次偶发失败因此只留下
                // 「执行新二进制自检失败：<路径>」这一行——`expect` 打的是 `Debug`、
                // 本该带出 cause 链，日志里却没有 `Caused by:`，原因就在这里。
                // `{:#}` 是 anyhow 的「连带 cause 链」格式，这条链是排查时唯一的线索来源。
                return Err(anyhow!("{err:#}"));
            }
            // ⑦ 到这里新东西已经被证明可用，才去停旧的 daemon；停不掉就整体中止。
            progress.phase("等待旧 daemon 退出");
            // 🔴 结果要留到后面：只有升级前它**确实在跑**（`Stopped`）才在换链之后把它用新
            // 二进制重新拉起来，`WasNotRunning` 时什么都不做（见文件头与 `DaemonRestart` 文档）。
            let daemon_state = match stop_daemon_and_wait(run.daemon_sock, run.daemon_timeout).await {
                Ok(state) => {
                    tracing::info!(?state, "daemon 处理完毕");
                    state
                }
                Err(err) => {
                    // 暂时性：把那个卡住的 daemon 处理掉之后，重发同一条命令会成功 ⇒ 4 不是 3。
                    return Ok(UpdateOutcome::AbortedTransient(format!(
                        "{err}\n  （新二进制已落在 {} 且自检通过，但**软链没切**——现在的 `forge` 仍是旧版本）",
                        dest.display()
                    )));
                }
            };
            // 🔴 换完之后要用来重新拉起 daemon 的**新**二进制路径——两个布局分支各自赋值一次：
            // unix 是提交后的 live 路径（`dest`/staging 那份在下面 ⑩ 就被删了，不能用它），
            // windows 是刚落盘、下面不会再动的 `versions/<版本>/forge.exe`（就是 `dest` 本身）。
            let new_exe: PathBuf;
            if windows_layout {
                // ── Windows 布局：⑧ 切指针 + ⑧' 回读，与改动前逐字一致 ──────────────────
                // **平台分派在这一层**：unix 换的是 PATH 上那条软链，windows 换的是
                // `current` 这个小元数据文件（新 exe 已经落在 `versions/<版本>/forge.exe`，是个**不同
                // 的文件** ⇒ 永远不需要碰正在运行的那个）。两者的取舍各写在实现处。
                progress.phase("切换软链");
                if cfg!(windows) {
                    point_current_at(&run.layout.current_pointer_path(), to).await?;
                } else {
                    swap_symlink_atomically(&run.layout.link, &dest).await?;
                }
                // ⑧' 🔴 **回读校验**（verify-web-ui 的 shell 版实现额外加的一层，设计文档里没写）。
                // rename 成功不等于链接现在指向我们要的地方：并发的另一次安装（人或脚本手删了
                // 残留锁之后）完全可能在我们之后又切了一次。这一步花一个 syscall，换的是
                // "更新成功了但 PATH 上还是旧的"这个本项目点名要避免的结局不被静默放行。
                // ⚠️ 回读**不能复用 unix 那条**：`current` 是普通文件，`read_link` 在它上面恒定失败，
                // 而失败点会落在"更新完成了但回读校验报错"这个最让人困惑的位置。
                if cfg!(windows) {
                    verify_current_points_at(&run.layout.current_pointer_path(), to)?;
                } else {
                    verify_link_points_at(&run.layout.link, &dest)?;
                }
                new_exe = dest.clone();
            } else {
                // ── unix 布局：⑦.5 归档 → ⑦ 提交 → ⑧ 切链（幂等）→ ⑧' 回读 → ⑩ 清 staging ──
                //
                // 🔴 这一段的核心不变量：「**live 在被 rename 替换那一刻之前从未被写过**」。
                // 新东西已经在 staging 上自检通过、旧 daemon 也已经停干净，才轮到动 live。
                // 与 `install-core.sh` 的 ⑥–⑩ 是同一份顺序，两边必须一致。
                let live = run.layout.live_binary();
                progress.phase("归档当前版本");
                archive_live_binary(run.layout).await?;
                progress.phase("提交新版本");
                commit_staging_to_live(run.layout, &dest).await?;
                // ⑧ 软链（幂等）。live 路径不变 ⇒ 升级时这一步通常什么都不做
                // ——**这正是本次改动的目的**：路径稳定 ⇒ LNP 的持久记录不因升级而换键。
                progress.phase("切换软链");
                switch_symlink_to_live_if_needed(run.layout).await?;
                // ⑧' 回读：与 Windows 那支同一条理由，只是比较对象换成 live 路径。
                verify_link_points_at(&run.layout.link, &live)?;
                // ⑩ 清 staging（⑦a 之后它只是同一 inode 的另一个名字，删掉不影响 live）。
                let _ = tokio::fs::remove_file(&dest).await;
                let _ = tokio::fs::remove_dir(run.layout.staging_dir(&target_version)).await;
                tracing::info!(live = %live.display(), "已提交到稳定路径（软链目标不变）");
                new_exe = live;
            }
            // ⑨ 换完之后按需拉起**新**二进制的 daemon（换链、回读校验都已经在上面通过）。
            //
            // 🔴 判据是 `daemon_state == DaemonStop::Stopped`，不是"现在连不连得上"：
            // `WasNotRunning` 时用户本来就没在用它，升级顺手给他起一个是文件头那条约束原本
            // 要挡的行为（那条挡的是"为了停它而拉起它"，不是"停过之后原样还回去"，这里属于
            // 后者，两者不冲突）。
            //
            // 🔴 必须用**新**二进制 spawn：这个函数此刻仍在旧二进制的进程里跑，旧代码早已
            // 常驻在内存里，没有"就地把自己换成新版本"这回事——唯一能做的是 fork 一个指向
            // `new_exe` 的子进程，`DaemonRestarter::restart` 的契约就是这个。
            //
            // 🔴 重启失败**不能**把这次升级判失败：二进制已经落盘、换链也回读校验过了，真正
            // 的升级已经完成；这里只留一句能看见的事实（`DaemonRestart::Failed`），渲染层
            // 负责把它变成一句用户能看懂、还给得出下一步的警告（约束⑥同款：可见，但不改结论）。
            let daemon_restart = if daemon_state == DaemonStop::Stopped {
                progress.phase("重新拉起 daemon");
                match run.daemon_restarter.restart(run.daemon_sock, &new_exe).await {
                    Ok(()) => {
                        tracing::info!(exe = %new_exe.display(), "已用新二进制重新拉起 daemon");
                        DaemonRestart::Restarted
                    }
                    Err(err) => {
                        tracing::warn!(error = format!("{err:#}"), "重新拉起 daemon 失败");
                        DaemonRestart::Failed(format!("{err:#}"))
                    }
                }
            } else {
                DaemonRestart::NotAttempted
            };
            // ⑪ 旧版本目录回收（约束①：**必须在换链成功且回读校验通过之后**）。
            // 位置不是随手放的——在这之前动任何一个版本目录都不是"更新已完成"的状态：
            // ⑧' 回读失败时旧版本目录可能仍然是 PATH 上真正被解析到的那个，删了就回不去。
            // 平台分派已经在上面走完（unix 换软链 / windows 翻 `current` 指针），
            // 所以这里是**唯一一个**调用点，两个平台共用（§67）。
            //
            // 🔴 它**不返回 `Result`**：清理失败不能变成"这次升级失败"（约束⑥）。
            // 逐条失败被收进报告的 `failures` 里，由 `render_update_outcome` 原样报到
            // stderr——可见，但不改变退出码。
            let gc = run_version_gc_inner(run.layout, version_gc_enabled(), keep_recent_versions());
            let from = match &run.local {
                LocalVersion::Release(v) => v.clone(),
                LocalVersion::Dev(raw) => raw.clone(),
            };
            Ok(UpdateOutcome::Updated {
                from,
                to: target_version,
                origin: latest.origin.clone(),
                link: run.layout.link.clone(),
                gc,
                daemon_restart,
            })
        }
    }
}

/// 只承担终端展示，不承载更新结果：写入失败（尤其是下游管道已关闭的 BrokenPipe）一律
/// 忽略，调用方仍由自己的 `ExitCode` 决定成功或失败。真实更新结果不能走这条吞错路径。
fn write_line<W: Write>(writer: &mut W, args: std::fmt::Arguments<'_>) {
    let _ = writer.write_fmt(args);
    let _ = writer.write_all(b"\n");
    let _ = writer.flush();
}

fn write_stderr_line(args: std::fmt::Arguments<'_>) {
    let stderr = std::io::stderr();
    let mut stderr = stderr.lock();
    write_line(&mut stderr, args);
}

/// 将已完成的更新结果渲染到注入的 stdout/stderr。把输出与结果码拆开，才能在 BrokenPipe
/// 下测试"展示失败但更新结果不变"，也避免真实 `run` 被终端写入错误反向影响。
///
/// `quiet`（`--quiet`）抑制的是**进度行与成功输出**（design/37 §3.8）：退出码为 0 的那两种
/// 结论（`NothingToDo` / `Updated`）静音，失败照打——"只保留非零退出码"。
fn render_update_outcome<WOut: Write, WErr: Write>(
    outcome: &UpdateOutcome,
    quiet: bool,
    stdout: &mut WOut,
    stderr: &mut WErr,
) -> ExitCode {
    match outcome {
        UpdateOutcome::NothingToDo(message) => {
            if !quiet {
                write_line(stdout, format_args!("{message}"));
            }
        }
        UpdateOutcome::RefusedUsage(_)
        | UpdateOutcome::AbortedTransient(_)
        | UpdateOutcome::Rejected { .. } => write_line(stderr, format_args!("✕ {}", user_line(outcome))),
        UpdateOutcome::Updated { from, to, origin, link, gc, daemon_restart } => {
            let origin_note = origin.as_deref().map(|o| format!("  来源 {o}")).unwrap_or_default();
            if !quiet {
                write_line(stdout, format_args!("✓ 已更新 forge {from} → {to}{origin_note}"));
                write_line(stdout, format_args!("  软链：{}", link.display()));
                // 这句必须说：**这次调用进程还是旧的**。不说，用户在同一终端里再敲 `forge --version`
                // 看到旧值会以为更新没生效（本项目有过"升级了但没生效"这类现象的真实历史）。
                write_line(stdout, format_args!("  注意：当前这个进程仍是旧版本；新开一次 `forge`（或重开终端）才会用到新二进制。"));
                // 约束⑦：报个数、报省了多少——**不是**打一句"已清理"。一个都没删时
                // 这一行不打："没什么可清理"报成"已清理 0 个、回收 0 B"只是噪音
                // （同 `hooks::gc::is_noop` 那条取舍）。
                if gc.removed > 0 {
                    write_line(
                        stdout,
                        format_args!("  已回收 {} 个旧版本目录，释放 {}", gc.removed, format_bytes(gc.bytes_freed)),
                    );
                }
                // 只在真的拉起过时才说这句——`NotAttempted`（升级前本来就没在跑）什么都不打，
                // 不替用户凭空造一个"应该在跑"的印象。失败那支不在这里打：见下面 stderr 那一段。
                if matches!(daemon_restart, DaemonRestart::Restarted) {
                    write_line(stdout, format_args!("  已重新启动 daemon"));
                }
            }
            // 🔴 这一批**不受 `--quiet` 抑制**：它们不是"进度行"也不是"成功输出"，是
            // 这次更新真实发生过、用户可能想处理的事情（Windows 上最常见的就是某个旧
            // `forge.exe` 还在被运行）。约束⑥要的"可见"就落在这里——记进 `tracing`
            // 不算可见，用户不会去翻日志。
            for failure in &gc.failures {
                write_line(stderr, format_args!("⚠ 旧版本目录没能回收（**不影响本次升级**）：{failure}"));
            }
            // 同一条纪律：daemon 重启失败不改变这次升级的结论（二进制已经换好），但必须
            // 可见——即使 `--quiet`：那是"这次真实发生的事情"，不是"进度行"/"成功输出"。
            if let DaemonRestart::Failed(reason) = daemon_restart {
                write_line(
                    stderr,
                    format_args!(
                        "⚠ daemon 未能重新启动：{reason}；运行 `forge daemon start` 或任意 forge 命令会自动拉起"
                    ),
                );
            }
        }
        // 🔴 `--quiet` **不抑制这一行**：token 是 `--check` 这次查询的**结果本身**，既不是
        //    "进度行"也不是"成功输出"（那两样指的是更新路径上的 `forge update: 下载…` 与
        //    `✓ 已更新 forge …`）。抑制掉它，`--check --quiet` 就成了一条什么都不输出、
        //    却恒返回 0 的命令——把一个查询做成静默的默认，过不了 §㊽。
        UpdateOutcome::Check(report) => write_line(stdout, format_args!("{}", report.token_line())),
    }
    outcome.exit_code()
}

/// `--check` 的收尾：一行 token → stdout，退出码恒 `Success`。
///
/// 🔴 与 `run()` 末尾那条路**共用** `render_update_outcome`（而非自己 `write_line`）：
/// `--check` 的输出形态只有一份实现，闸门那一半（`run()` 里的平台闸门）与版本那一半
/// （`perform_update_inner` 里的分派）都汇到它这里——两处各打一遍的话，格式与 quiet 语义
/// 早晚会分叉（§67）。`quiet` 照传，是为了两条路径对同一个 `--quiet` 给出同一个输出。
fn finish_check(report: CheckReport, quiet: bool) -> ExitCode {
    let stdout = std::io::stdout();
    let stderr = std::io::stderr();
    let mut stdout = stdout.lock();
    let mut stderr = stderr.lock();
    render_update_outcome(&UpdateOutcome::Check(report), quiet, &mut stdout, &mut stderr)
}

pub async fn run(args: UpdateArgs) -> ExitCode {
    let home = match dirs::home_dir() {
        Some(home) => home,
        None => {
            write_stderr_line(format_args!("✕ 定位家目录失败，无法确定安装布局与 provenance 文件"));
            return ExitCode::Infra;
        }
    };
    // ⚠️ 用 `for_current_platform` 而不是 `from_home`：后者是 **unix 的**布局推导
    // （`~/.local/lib/forge` + `~/.local/bin/forge`），Windows 上装的是
    // `%LOCALAPPDATA%/Programs/forge`（`versions/<版本>/forge.exe` + `current` + `bin/forge.cmd`）。
    // 拿 unix 布局去判"当前 exe 在不在管理位置"会在 Windows 上**恒假**（所有更新都被位置闸门拒掉），
    // 而现象只是"这台机器不能用 forge update"，看不出是布局推导错了。
    let layout = Layout::for_current_platform(&home);
    let source_path = home.join(".forge/install-source.toml");
    let current_exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(err) => {
            write_stderr_line(format_args!("✕ 无法确定当前执行文件路径（位置闸门需要它）: {err}"));
            return ExitCode::Infra;
        }
    };

    // ① 闸门：位置 → 平台。**两条路径（`--check` 与真升级）共用这一次判定**，而且排在这里
    //（早于 `resolve_manager_url`、早于 `acquire_update_lock`、早于任何网络）：
    // - 早于锁：`acquire_update_lock` 会先 `create_dir_all` 再 `create_new` ⇒ 放在它后面，
    //   一台位置不对的机器会**先被建出一个安装根目录、再被拒**；
    // - 早于 `resolve_manager_url`：最典型的 `unmanaged` 场景就是"开发构建 + 从没跑过安装器"
    //   ⇒ 没有 `install-source.toml`，先撞"找不到 manager 地址"就永远打不出 `unmanaged`。
    // 这一格退出时**什么都没有改**（连目录都没建）。
    let gate = gate_check(
        &current_exe,
        &layout,
        std::env::consts::OS,
        std::env::consts::ARCH,
    );
    // `--check` 把闸门结论降级成**一行 token**（退出码仍 0）：它问的正是"这台机器换不换得动"，
    // 而用错误码回答一次**查询**会让 `set -e` 脚本在"发现有新版本"这一步意外中断
    // （design/37 §3.8）。闸门本身照旧**生效**——它拦住的正是 `update_available` 那句话：
    // 一台换不动自己的机器报"有新版本"是**一句错话**，用户照它去升级只会撞上同一个拒绝。
    if let Some(report) = args
        .check
        .then(|| {
            gate_check_report(
                &gate,
                &layout,
                std::env::consts::OS,
                std::env::consts::ARCH,
            )
        })
        .flatten()
    {
        return finish_check(report, args.quiet);
    }
    if let Some(refusal) = gate.refusal() {
        // `Usage`：重试同一条命令永远不会变好（位置不对／平台没声明指针机制），
        // 见 `UpdateOutcome::RefusedUsage` 那段退出码规则。
        write_stderr_line(format_args!("✕ {refusal}"));
        return ExitCode::Usage;
    }

    let (manager_url, channel) =
        match resolve_manager_url(args.manager_url.as_deref(), &source_path) {
            Ok(pair) => pair,
            Err(err) => {
                write_stderr_line(format_args!("✕ {err:#}"));
                return ExitCode::Usage;
            }
        };
    if let Some(channel) = channel.as_deref() && channel != "stable" {
        // 如实说明"这个字段我没用它"，而不是假装支持一个不存在的多 channel 机制。
        write_stderr_line(format_args!("⚠ install-source 里的 channel 是 `{channel}`，本轮 latest 端点没有 channel 维度，按 stable 处理"));
    }

    // ② `--check` 到此为止：**只查一次 latest**，把结论打一行 token。全程不建锁文件、不建目录、
    //    不下载、不停 daemon。这三件事是**结构上**做不到而不只是"我们没做"：`check_report` 拿不到
    //    `Layout` 也拿不到 daemon socket，它没有可以改文件的参数（§㊽ 第 3 档）。
    if args.check {
        let mgr = ManagerClient::new(manager_url);
        let local = normalize_version(env!("FORGE_VERSION"));
        let outcome = match check_report(&mgr, &args, &local).await {
            Ok(outcome) => outcome,
            Err(err) => {
                // 🔴 这里**不适用"恒 0"**：manager 连不上 / 返回无法解析的版本号是**检查失败**，
                //    不是"查到某个状态"。为了凑恒 0 把错误吞掉、打一行空 token，等于把一次失败的
                //    查询汇报成一次成功的查询（design/37 §3.8 的"恒 0"只对**结论**说）。
                write_stderr_line(format_args!("✕ {err:#}"));
                return ExitCode::Infra;
            }
        };
        let stdout = std::io::stdout();
        let stderr = std::io::stderr();
        let mut stdout = stdout.lock();
        let mut stderr = stderr.lock();
        return render_update_outcome(&outcome, args.quiet, &mut stdout, &mut stderr);
    }

    // ③ 从这里开始才是**会改东西**的那条路。
    // 跨进程更新锁：拿不到就退出，不让两次更新互踩（九.3）。
    let _lock = match acquire_update_lock(&layout.lock_path()) {
        Ok(Ok(lock)) => lock,
        Ok(Err(LockBusy::Occupied { pid })) => {
            // 并发保护，不是故障 ⇒ NotReady(4)：稍后重发同一条命令真会成功。
            write_stderr_line(format_args!(
                "✕ 另一次 forge 安装/更新正在进行{}（锁文件 {}），本次放弃。等它结束再重试。",
                match pid {
                    Some(pid) => format!("（持有者 pid={pid}）"),
                    None => String::new(),
                },
                layout.lock_path().display()
            ));
            return ExitCode::NotReady;
        }
        Ok(Err(LockBusy::Stale { pid })) => {
            // 🔴 不自动删（与安装核心同一条决定，理由抄在上面）。这里必须把可照抄的
            // `rm` 给出来：让用户去猜"为什么一直报有另一个在跑"是更坏的结果。
            write_stderr_line(format_args!(
                "✕ 更新锁是残留的：{} 里记的 pid={pid} 已经不存在了（上一次安装被打断过）。\n  \
                 确认那个 pid 确实不在了之后，手工删掉它再重试：\n    \
                 rm -f '{}'\n  \
                 不自动删是因为 pid 被复用时自动清理会误伤，误删的代价是两个安装同时改同一批文件。",
                layout.lock_path().display(),
                layout.lock_path().display()
            ));
            return ExitCode::Usage;
        }
        Ok(Err(LockBusy::Unknown { pid })) => {
            // 🔴 **不能与 `Occupied` 共用文案**：这里等多久都不会变好。"等它结束再重试"是这个
            // 分支最坏的一种误导——用户会真的去等，而原因是**这台机器上判活手段缺失**（环境属性）。
            // 🔴 也不能说成 `Stale` 那样直接给 `rm`：我们**没有**确认持有者已经不在，
            // 让用户照着删是在拿猜测当事实（同一条纪律见 `classify_pid` 里"认不出的输出算 Unknown"）。
            write_stderr_line(format_args!(
                "✕ 更新锁被占着，但**这台机器判不出来**持锁 pid={pid} 是否还活着（锁文件 {}）。
                   本次拒绝执行，且**重试不会变好**——判活手段缺失是这台机器的环境属性，不是暂时状态。
                   先确认没有别的 forge 在更新（`ps`/任务管理器里看有没有 forge 在跑），再二选一：
                     ① 确认那个进程确实不在了 ⇒ 手工删掉锁文件后重试：\n                     rm -f '{}'\n                     ② 反过来，如果你**经常**看到这一条 ⇒ 那是真实的产品缺口，别习惯性地删锁：\n                     Linux 上多半是镜像里没有 `/bin/kill` 且 `/proc` 也不可用；Windows 上多半是\n                     `OpenProcess` 被拒（本仓库请求的是 `PROCESS_QUERY_LIMITED_INFORMATION`）。\n                     把这条报出来比删锁有用。",
                layout.lock_path().display(),
                layout.lock_path().display()
            ));
            // `NotReady(4)`：判活手段缺失是**环境**问题，不是命令用错了——与 `Occupied` 同档，
            // 但文案已经把"重试不会变好"说清了（那才是它和 `Occupied` 的真正差别）。
            return ExitCode::NotReady;
        }
        Err(err) => {
            write_stderr_line(format_args!("✕ 更新锁异常: {err:#}"));
            return ExitCode::Infra;
        }
    };

    // 平台串在这一层取（闸门已经过过了，这里只为下载路径拼 URL）。
    let platform = match release_platform() {
        Ok(platform) => platform,
        // 闸门已过 ⇒ 到不了这里；但真到了也不 panic：按用法档拒绝，与闸门同一档。
        Err(err) => {
            write_stderr_line(format_args!("✕ {err:#}"));
            return ExitCode::Usage;
        }
    };
    // daemon socket 到这一层才解析（**`--check` 已经在上面的分支里返回了**）：
    // 于是"`--check` 不碰 daemon"不只是"我们没调那个函数"，而是**这条路径根本拿不到它**。
    // 顺带让"连 socket 路径都定位不出来"这种环境故障不再抢在平台闸门前面报（两条路径的
    // 闸门顺序因此完全一致）。
    let daemon_sock = match crate::daemon::socket_path() {
        Ok(path) => path,
        Err(err) => {
            write_stderr_line(format_args!("✕ 定位 daemon socket 路径失败: {err:#}"));
            return ExitCode::Infra;
        }
    };
    let mgr = ManagerClient::new(manager_url);
    let local = normalize_version(env!("FORGE_VERSION"));
    let report = UpdateRun {
        mgr: &mgr,
        layout: &layout,
        daemon_sock: &daemon_sock,
        current_exe: &current_exe,
        local,
        platform,
        force: args.force,
        force_downgrade: args.force_downgrade,
        daemon_timeout: DAEMON_STOP_TIMEOUT,
        daemon_restarter: &RealDaemonRestarter,
    };

    // `--quiet` 抑制进度行：进度行走的是 `TerminalProgress::stderr()`，替换成空 sink
    // （**与输出抑制是两处**，只改 `render_update_outcome` 会漏掉进度行）。
    //
    // 🔴 2026-09-16 更正：这里原先写着"进度行只在 tty 上写，测试里天然看不见，漏了也不会红"
    //    ——**不成立**，而且这句话曾被原样抄进报告、又被写进 37 号文档，最后是实测推翻的。
    //    qa 实测（reviewer 独立复核）：非 tty 重定向下 `phase` / `finish` 照常写出，
    //    受 tty 门控的只有 `\r` 覆盖式 spinner ⇒ 漏接下面这个 `if`，**测试里看得见**。
    //    接线由集成测试钉住（`tests/update_check_control_flow.rs` 的
    //    `quiet_silences_the_progress_lines_not_just_the_helper_function` 与
    //    `quiet_silences_the_download_phase_too_not_only_the_first_one`）；
    //    `update_progress_is_silent` 的单测只覆盖那个 helper，**盖不住接线**。
    let outcome = if update_progress_is_silent(&args) {
        perform_update_with_progress(&report, &mut NoopUpdateProgress).await
    } else {
        let mut progress = TerminalProgress::stderr();
        perform_update_with_progress(&report, &mut progress).await
    };
    match outcome {
        Ok(outcome) => {
            let stdout = std::io::stdout();
            let stderr = std::io::stderr();
            let mut stdout = stdout.lock();
            let mut stderr = stderr.lock();
            render_update_outcome(&outcome, args.quiet, &mut stdout, &mut stderr)
        }
        Err(err) => {
            write_stderr_line(format_args!("✕ {err:#}"));
            ExitCode::Infra
        }
    }
}

/// `--check` 的版本那一格（design/37 §3.8 的四支 `decide()`）。
/// 成功 ⇒ `UpdateOutcome::Check(token)`；manager 的**确定性否决** ⇒ `Rejected`（走既有退出码表）；
/// transport 失败 / 版本号无法解析 ⇒ `Err`（Infra）。
///
/// 🔴 `Layout` 与 daemon socket **不在参数里**，这是有意的：「不落版本目录、不停 daemon」因此是
/// **类型上做不到**，而不是"我们记得别做"（§㊽ 第 3 档）。
async fn check_report(
    mgr: &ManagerClient,
    args: &UpdateArgs,
    local: &LocalVersion,
) -> Result<UpdateOutcome> {
    let latest = match mgr.get_client_latest().await? {
        Ok(latest) => latest,
        // manager 的确定性否决不是"查询结果"，是**检查失败**：按既有退出码表映射（与 jobs、
        // cancel、inspect 同一张），不使用"恒 0"。理由见调用点。
        Err(rejected) => return Ok(UpdateOutcome::Rejected { stage: "latest", rejected }),
    };
    // `decide()` 保持纯净：它只把四支判成 `Action`，`--check` 与"真去下载"的差别全部落在
    // 调用点（这里与 `perform_update_inner` 各一次）。非规范版本号在这里仍然是 `Err`（Infra），
    // 不会因为加了 `--check` 就变成一格状态。
    let action = decide(local, &latest, args.force, args.force_downgrade)?;
    Ok(UpdateOutcome::Check(CheckReport::from_action(&action)))
}

/// 真升级路径上"进度行该不该静音"。抽成具名函数只为**让它可测**：进度行只在 tty 上写，
/// 测试里看不见，因此"漏了 `--quiet`"这种改动不会自然变红——这一格靠本函数的用例守住。
fn update_progress_is_silent(args: &UpdateArgs) -> bool {
    args.quiet
}


/// 给用户看的那一行（非 `Updated` 的全部结论都从这里出文案）。
///
/// 🔴 一次 `match` 覆盖所有变体，不用 `unreachable!()` 假装"我确定到不了这里"：
/// 我第一版写的 `describe_rejection` 只处理 `Rejected`，`RefusedUsage`/`AbortedTransient`
/// 一走到就是 panic——而这三条路径都只在"出错了"的时候才被调用，正是最需要它好好说话、
/// 最不该 panic 的时刻。编译器用 `non-exhaustive`/死字段警告提示了这点，别用 panic 绕过去。
fn user_line(outcome: &UpdateOutcome) -> String {
    match outcome {
        UpdateOutcome::NothingToDo(message)
        | UpdateOutcome::RefusedUsage(message)
        | UpdateOutcome::AbortedTransient(message) => message.clone(),
        UpdateOutcome::Rejected { stage, rejected } => {
            let mut line = format!("{stage} 这一步被 manager 拒绝: {rejected}");
            // 逐码补一句"下一步"：`RELEASE_STORE_EMPTY`（还没人 activate）和
            // `BAD_RELEASE_KEY`（凭据不对）要说的话完全不同，共用一句通用文案会把两种
            // 下一步都糊掉。表里已经有退出码，这里只补人话，不重复判 retryable。
            match rejected.code.as_deref() {
                Some("RELEASE_STORE_EMPTY") => line.push_str(
                    "\n  这台 manager 还没有任何**已发布**的 CLI 版本。标准 tag 的 CI 通常会自动完成 stage 与 activate；若此状态持续，可能这次 pipeline 设置了 FORGE_RELEASE_MANUAL，需要发布负责人手动 activate 后再试（见 design/24 六.4）。",
                ),
                Some("CLIENT_RELEASE_STORAGE_UNCONFIGURED") => line.push_str(
                    "\n  服务端没配置 release 存储目录，这台 manager 不提供 CLI 分发——联系运维，不是你的配置问题。",
                ),
                Some("UNSUPPORTED_CLIENT_PLATFORM") => line.push_str(
                    "\n  CI 没出这个架构的产物；本地自行构建使用（那个位置也不归 forge update 管）。",
                ),
                _ => {}
            }
            line
        }
        UpdateOutcome::Updated { .. } => unreachable!("Updated 由调用方单独渲染，不进这里"),
        // 与 `render_update_outcome` 里那一格同源：token 就是它自己的"人话"。
        // 用返回值而不是 `unreachable!()`，是因为这条路径只在"出错了"的时候才被调用
        // （见本函数文档），那正是最不该 panic 的时刻。
        UpdateOutcome::Check(report) => report.token_line(),
    }
}

/// 跨进程更新锁（design/24 九.3）——**协议必须与安装核心逐字相同**。
///
/// 🔴 为什么不能"各用一套更好的机制"：这一节的原话是 `install.sh`/`install-forge.sh`/`forge update`
/// 三条路径共享一把锁（`~/.local/lib/forge/.update.lock`）。安装核心用的是
/// "O_EXCL 创建 + 文件内容写 pid + 只删自己那把"（`install-core.sh:235-261`，选它是因为
/// `flock` 在 macOS/BSD 上表现不一致）。如果 Rust 侧改成 `flock`，两边**都认为自己拿到了锁**：
/// shell 看"文件是否存在"、flock 看"有没有别的 fd 锁着"，互相看不见对方 ⇒ 锁在唯一需要它
/// 的那个场景（安装脚本与 `forge update` 撞上）里完全失效，而且失效得毫无声响。
/// **机制不一致比机制简陋危险**——简陋至少两边还会互相拦住。
///
/// 协议三要点，全部照安装核心实现：
/// 1. `create_new`（等价 `O_CREAT|O_EXCL`）原子地"不存在才建"，写进本进程 pid；
/// 2. 已存在 ⇒ 读 pid 判活。**残留（pid 已死）也不自动删**：安装核心的原话是"pid 恰好被
///    别的进程复用这种情况会被自动清理误伤，而误删的代价是两个安装同时改同一批文件"。
///    两个入口对一个残留一个自动清、一个要人手工删，也是不一致——所以这里同样只报错并给出
///    可照抄的 `rm`；
/// 3. 释放时只删**内容等于本进程 pid** 的那个文件，不会把别人的锁删掉。
#[derive(Debug)]
pub(crate) struct UpdateLock {
    path: PathBuf,
}

/// 拿不到锁的两种情况分开返回，因为**用户的下一步完全不同**：
/// 一个"等前一个跑完"，一个"手工删掉这个残留文件"。合成一条消息会两种都说不清。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LockBusy {
    /// 有活着的进程正持着它（`pid` 为文件内容，读不出来时是 `None`）。
    Occupied { pid: Option<String> },
    /// 文件在，但里面记的 pid 已经不存在了：上一次安装被打断留下的残留。
    Stale { pid: String },
    /// 🔴 **判不出来**这个 pid 还在不在（这台机器上没有可用的判活手段，或 pid 串本身不像数字）。
    ///
    /// 为什么必须是**独立的第三态**而不是并进 `Occupied`：两者的**下一步动作完全不同**——
    /// `Occupied` 的答案是"等它跑完"，而这里等多久都不会变（判活手段缺失是**环境属性**）。
    /// 合并之后用户会一直被告知"另一次更新正在进行"，而真相是"这台机器上 `forge update`
    /// 永远识别不出残留锁"（CI #188 就是这个形状：镜像里没有 `/bin/kill`）。
    /// ⚠️ 三态在**放行与否**上仍然是保守的同一个答案（都不放行），合并的代价只体现在
    /// **用户可见的文案与下一步**上——那正是最容易被当成"保守设计如此"而长期潜伏的地方。
    Unknown { pid: String },
}

fn acquire_update_lock(path: &Path) -> Result<std::result::Result<UpdateLock, LockBusy>> {
    use std::fs::OpenOptions;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("创建 {} 失败", parent.display()))?;
    }
    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(mut file) => {
            use std::io::Write;
            file.write_all(format!("{}\n", std::process::id()).as_bytes())
                .with_context(|| format!("写入锁内容失败：{}", path.display()))?;
            file.flush().context("flush 锁文件失败")?;
            drop(file);
            Ok(Ok(UpdateLock { path: path.to_path_buf() }))
        }
        // 已存在：判"谁持着"。读不出来按"活着"处理（保守方向见上面第 2 点）。
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            let content = std::fs::read_to_string(path).unwrap_or_default();
            let pid = content.trim().to_string();
            if pid.is_empty() {
                return Ok(Err(LockBusy::Occupied { pid: None }));
            }
            // 只有"确认已消失"才叫残留；判不出来**也不放行更新**（保守方向），但**走三态里的
            // 第三态**、由调用方给一份诚实的文案。映射本身是纯函数，所以在任何平台上都能测到
            // "Unknown 没被并进 Occupied"这条性质。
            let liveness = probe_pid(&pid);
            Ok(Err(lock_busy_from(pid, liveness)))
        }
        Err(err) => {
            Err(anyhow::Error::new(err).context(format!("打开更新锁文件失败：{}", path.display())))
        }
    }
}

/// 三态判活结论 → 用户可见的 `LockBusy`。**纯函数**，为的是让"`Unknown` 不并进 `Occupied`"
/// 这条性质在**任何平台**上都能被测到（它在 Windows 上最容易退化，而 Windows 上跑不了本仓库的测试）。
///
/// 放行与否三态是同一个答案（都不放行）；分开的**唯一**理由是文案与下一步动作不同：
/// `Occupied` ⇒ "等它结束再重试"；`Stale` ⇒ "照抄这条 rm"；`Unknown` ⇒ "这台机器判不出来，
/// 别等了，去看判活手段为什么缺失"。合成两态会把最后那条**永久**说成第一条。
pub(crate) fn lock_busy_from(pid: String, liveness: PidLiveness) -> LockBusy {
    match liveness {
        PidLiveness::Dead => LockBusy::Stale { pid },
        PidLiveness::Alive => LockBusy::Occupied { pid: Some(pid) },
        PidLiveness::Unknown => LockBusy::Unknown { pid },
    }
}

/// 锁文件里那个 pid 的存活结论，**三态**而不是 bool。
///
/// `Unknown` 与 `Alive` 在调用方走同一条支（都不放行更新），但**必须分开存在**：
/// 合成一格，"这台机器根本没有判活手段"就会被当成"确实在跑"被 conservatism 遮住，
/// 而真相是那个环境里 `forge update` 永远识别不出残留锁（CI #188 就是这个形状）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PidLiveness {
    Alive,
    /// 确认这个 pid 已不存在 ⇒ 锁是残留，报 Stale 并给出可照抄的 `rm -f`。
    Dead,
    /// 判不出来（既没有 `/proc` 也没有可用的 `kill`，或 pid 串本身不是数字）。
    Unknown,
}

/// `kill -0` 的三种结果（`Unavailable` = 这台机器上连 `/bin/kill` 都没有）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum KillProbe {
    Unavailable,
    Exited,
    FailedWith(String),
}

/// 判活的**纯函数**：两条平台分支都必须能在任一台机器上被测到。
///
/// 为什么不接受"`cfg!` 分支写完就算完"：那样另一条分支永远是**从没跑过测试的代码**，
/// 而这次 CI 红掉的三条全在另一条分支上（macOS 全绿是必然，不是证据）。
/// `linux_proc = Some(b)` 表示"这台是 Linux 且 `/proc` 给出了答案"。
pub(crate) fn classify_pid(pid: &str, linux_proc: Option<bool>, kill: KillProbe) -> PidLiveness {
    if pid.is_empty() || !pid.chars().all(|c| c.is_ascii_digit()) {
        // 非数字说明不了任何事；把它当"某个不存在的进程已死"是拿猜测当事实。
        return PidLiveness::Unknown;
    }
    if let Some(exists) = linux_proc {
        return if exists { PidLiveness::Alive } else { PidLiveness::Dead };
    }
    match kill {
        KillProbe::Unavailable => PidLiveness::Unknown,
        KillProbe::Exited => PidLiveness::Alive,
        // 非 Linux：只有明确"没有这个进程"才判死。EPERM（进程属于别人）或任何没见过的输出
        // 都算 Unknown —— `kill -0` 失败的原因不止"进程不存在"一种。
        KillProbe::FailedWith(stderr) => {
            if stderr.to_lowercase().contains("no such process") {
                PidLiveness::Dead
            } else {
                PidLiveness::Unknown
            }
        }
    }
}

/// 采集本机事实并判活。Linux 走 `/proc/<pid>`，**不经过任何外部二进制**。
///
/// 🔴 起因（CI #188）：`rust:1.91-slim-bookworm` 里没有 `/bin/kill`，而旧实现是
/// `Command::new("/bin/kill").status()` 配 `Err(_) => true` ⇒ 任何 pid 都判"活着" ⇒
/// 残留锁永远识别不出 ⇒ 在那类环境里 `forge update` **永远拒绝自更新**，现象却完全像
/// "保守设计如此"，只有人工 `rm -f` 走得出来。所以不能靠"CI 镜像 apt 装 procps"修——
/// 那是把一个真实产品缺口盖住。
/// Windows 判活的**纯判据**（事实由 [`probe_pid`] 采集后喂进来，所以任何平台都能测）。
///
/// 依据是 `OpenProcess` + `GetExitCodeProcess` 这两个最基础的原语：
///
/// | 采集到的事实 | 结论 | 为什么 |
/// |---|---|---|
/// | `OpenProcess` 失败 **87**（`ERROR_INVALID_PARAMETER`） | `Dead` | 目标 pid 不存在——这是 Windows 上"没有这个进程"的既定报法 |
/// | `OpenProcess` 失败 **5**（`ERROR_ACCESS_DENIED`） | `Alive` | 进程存在，只是属于别人/更高完整性级别（我们只请求 `PROCESS_QUERY_LIMITED_INFORMATION`，仍可能被拒）⇒ **存在** |
/// | `OpenProcess` 失败，其它码 | `Unknown` | 没见过的错因不当事实用（与 `classify_pid` 里"认不出的 `kill` 输出算 Unknown"同一条纪律） |
/// | 成功 + `GetExitCodeProcess` = **259**（`STILL_ACTIVE`） | `Alive` | 还在跑 |
/// | 成功 + 其它退出码 | `Dead` | 已经退出（Windows 没有僵尸态，能把退出码读回来就说明已结束） |
/// | 成功但拿不到退出码 | `Unknown` | 只拥有一半事实时如实说不知道 |
// ⚠️ `cfg(any(windows, test))`：这个判据只在 Windows 上有生产调用点（`probe_pid_windows`），
// 但它**必须**在每个平台的测试构建里存在——它的单测正是"这台机器跑不了 Windows 那段接线"时
// 唯一的证据（与 `daemon/pipe_policy.rs` / `hooks/supervision/job_policy.rs` 同一套条件编译取向）。
#[cfg(any(windows, test))]
pub(crate) fn classify_windows_probe(open_error: Option<i32>, exit_code: Option<u32>) -> PidLiveness {
    /// `ERROR_INVALID_PARAMETER`：目标 pid 不存在。
    const ERROR_INVALID_PARAMETER: i32 = 87;
    /// `ERROR_ACCESS_DENIED`：进程在，但我们查不了它。
    const ERROR_ACCESS_DENIED: i32 = 5;
    /// `STILL_ACTIVE`：`GetExitCodeProcess` 用它表示"还没退出"。
    const STILL_ACTIVE: u32 = 259;

    match (open_error, exit_code) {
        (Some(ERROR_INVALID_PARAMETER), _) => PidLiveness::Dead,
        (Some(ERROR_ACCESS_DENIED), _) => PidLiveness::Alive,
        (Some(_), _) => PidLiveness::Unknown,
        (None, Some(STILL_ACTIVE)) => PidLiveness::Alive,
        (None, Some(_)) => PidLiveness::Dead,
        (None, None) => PidLiveness::Unknown,
    }
}

/// Windows 侧采集：`OpenProcess` → `GetExitCodeProcess`。
///
/// 🔴 **为什么不用 `/bin/kill -0`**（这正是这次 major 的起因）：Windows 上没有 `/bin/kill`，
/// 那条路恒定拿不到答案 ⇒ 永远 `Unavailable` ⇒ 永远 `Unknown` ⇒ 与 `Occupied` 合并之后
/// **每一次 `forge update` 都被拒**，而文案说"另一次更新正在进行、等它结束"。用户等多久都
/// 不会变好——他被告知的那个下一步动作**永远无效**。
#[cfg(windows)]
fn probe_pid_windows(pid: &str) -> PidLiveness {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    let Ok(pid_num) = pid.parse::<u32>() else {
        // 非数字：交给纯判据走 Unknown（"说明不了任何事"，不是"已死"）。
        return classify_windows_probe(None, None);
    };
    // SAFETY：`OpenProcess` 只拿句柄；`PROCESS_QUERY_LIMITED_INFORMATION` 是能对更高完整性
    // 级别进程成功的最小权限。句柄在下面每条路径上都被关闭。
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid_num);
        if handle.is_null() {
            let raw = std::io::Error::last_os_error().raw_os_error();
            let mapped = match raw.map(|c| c as u32) {
                Some(ERROR_INVALID_PARAMETER) => Some(ERROR_INVALID_PARAMETER as i32),
                Some(ERROR_ACCESS_DENIED) => Some(ERROR_ACCESS_DENIED as i32),
                _ => raw,
            };
            return classify_windows_probe(mapped, None);
        }
        let mut code: u32 = 0;
        let ok = GetExitCodeProcess(handle, &mut code);
        CloseHandle(handle);
        if ok == 0 {
            return classify_windows_probe(None, None);
        }
        classify_windows_probe(None, Some(code))
    }
}

fn probe_pid(pid: &str) -> PidLiveness {
    #[cfg(target_os = "linux")]
    let linux_proc = Some(std::path::Path::new(&format!("/proc/{pid}")).exists());
    #[cfg(not(target_os = "linux"))]
    let linux_proc = None;

    // Windows：**原生上没有 `/bin/kill`**，先走 Win32 判活（见 `probe_pid_windows` 的说明）。
    #[cfg(windows)]
    {
        let win = probe_pid_windows(pid);
        if win != PidLiveness::Unknown {
            return win;
        }
        // ⚠️ **判不出来时才落到下面那条 shell probe**，而不是直接返回 Unknown：Git-Bash / MSYS
        // 环境下 `/bin/kill` 是存在的，两条一起判才配得上"这台机器判不出来"这个结论
        // （§㊺：把"我这条探针没答案"说成"这台机器没有答案"是两回事）。
    }

    let kill = match std::process::Command::new("/bin/kill").args(["-0", pid]).output() {
        Ok(out) if out.status.success() => KillProbe::Exited,
        Ok(out) => KillProbe::FailedWith(String::from_utf8_lossy(&out.stderr).trim().to_string()),
        Err(_) => KillProbe::Unavailable,
    };
    classify_pid(pid, linux_proc, kill)
}

impl Drop for UpdateLock {
    fn drop(&mut self) {
        // 只删自己那把：内容不是本进程 pid 就说明锁早就被别人接走了，删它等于偷删别人的锁。
        let Ok(content) = std::fs::read_to_string(&self.path) else { return };
        if content.trim() == std::process::id().to_string() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}


#[cfg(test)]
mod tests {
    // 🔴 【本模块的 `#[cfg(unix)]` 规则，2026-09-14】凡是用到 unix 文件语义的 fixture 与用例
    // （软链布局 / 权限位 / 残留 socket 文件）都带 `#[cfg(unix)]`。它们在 Windows 上没有
    // 对应物，所以**没有"Windows 版"可写**——不是被跳过的一条可以跨平台的用例：
    // `forge update` 在 Windows 上会被 `self_replace_support_for` 在**任何副作用之前**拒绝
    // （那个函数的文档列了三个必须一起解决的前置），也就是说本模块测的这条路径在那个平台上
    // 压根不会被走到。Windows 侧的安装/更新验收属于 docs/design/34 批次 4 与 §5.2 第 9–12 项。
    // 平台无关的逻辑（版本比较、平台表、退出码映射、跳过文案）保持不带 cfg，在哪个平台都跑。
    use super::*;
    use crate::daemon::test_support::short_temp_dir;
    // 【同上那条 `#[cfg(unix)]` 规则】下面这些 import 只被 unix 用例使用（假 manager 的
    // axum 路由、共享状态、权限位）——标上 cfg 是为了不让 Windows 上留一串"未使用的 import"
    // 警告，那种警告会训练人忽略警告。
    #[cfg(unix)]
    use crate::api::test_support::spawn as spawn_fake_manager;
    #[cfg(unix)]
    use axum::Router;
    #[cfg(unix)]
    use axum::http::StatusCode;
    #[cfg(unix)]
    use axum::response::IntoResponse;
    #[cfg(unix)]
    use axum::routing::get;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    #[cfg(unix)]
    use std::sync::{Arc, Mutex};

    // ── fixture ────────────────────────────────────────────────────────────────

    fn latest_is(version: &str) -> ClientLatest {
        ClientLatest { version: version.to_string(), origin: Some("ci".to_string()) }
    }

    struct BrokenPipeWriter;

    impl std::io::Write for BrokenPipeWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
        }
    }

    #[cfg(unix)]
    #[derive(Default)]
    struct RecordingProgress {
        phases: Vec<String>,
        finish: Option<ProgressFinish>,
    }

    #[cfg(unix)]
    impl UpdateProgressSink for RecordingProgress {
        fn phase(&mut self, name: &str) {
            self.phases.push(name.to_string());
        }

        fn download_started(&mut self) {}
        fn download(&mut self, _progress: DownloadProgress) {}

        fn finish(&mut self, result: ProgressFinish) {
            self.finish = Some(result);
        }
    }

    /// 一个能被 `--version` 自检认出来的"假新二进制"：shell 脚本，输出里带期望版本号。
    ///
    /// 为什么能用脚本代替真二进制：九.3 要验的性质是"**跑一次 `--version` 并核对它报的版本**"，
    /// 跟产物是不是 Mach-O 无关——用脚本反而能让"报另一个版本""非零退出"这两种失败形态
    /// 各造一个（真二进制做不到这么便宜）。
    fn fake_binary(reports_version: &str) -> Vec<u8> {
        format!("#!/bin/sh\necho \"forge {reports_version}\"\n").into_bytes()
    }

    #[cfg(unix)]
    /// 一个非零退出的假二进制（模拟"下载到的东西根本跑不起来"）。
    fn fake_binary_broken() -> Vec<u8> {
        "#!/bin/sh\necho \"boom\" >&2\nexit 3\n".as_bytes().to_vec()
    }

    fn gunzip_ready(binary: &[u8]) -> (Vec<u8>, String) {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(6));
        gz.write_all(binary).expect("gzip 写失败");
        let gz = gz.finish().expect("gzip 收尾失败");
        let sha = sha256_hex_of(&gz);
        (gz, sha)
    }

    fn sha256_hex_of(bytes: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(bytes);
        format!("{:x}", h.finalize())
    }

    #[cfg(unix)]
    #[derive(Clone)]
    struct MockState {
        hits: Arc<Mutex<Vec<String>>>,
        latest: Arc<Mutex<String>>,
        body: Arc<Mutex<Vec<u8>>>,
        sha_header: Arc<Mutex<Option<String>>>,
        version_header: Arc<Mutex<Option<String>>>,
        download_status: Arc<Mutex<u16>>,
    }

    #[cfg(unix)]
    /// 假 manager：`/v1/client/latest` 报版本，精确版本下载端点按 `MockState` 的可变配置回包。
    async fn mock_manager() -> (ManagerClient, MockState) {
        let state = MockState {
            hits: Arc::new(Mutex::new(Vec::new())),
            latest: Arc::new(Mutex::new("9.9.9".to_string())),
            body: Arc::new(Mutex::new(Vec::new())),
            sha_header: Arc::new(Mutex::new(None)),
            version_header: Arc::new(Mutex::new(None)),
            download_status: Arc::new(Mutex::new(200)),
        };
        let router = Router::new()
            .route(
                "/v1/client/latest",
                {
                    let hits = state.hits.clone();
                    let latest = state.latest.clone();
                    get(move || {
                        let (hits, latest) = (hits.clone(), latest.clone());
                        async move {
                            hits.lock().unwrap().push("latest".to_string());
                            let version = latest.lock().unwrap().clone();
                            axum::Json(serde_json::json!({"version": version, "origin": "ci"}))
                        }
                    })
                },
            )
            .route(
                "/v1/client/releases/{version}/download/{platform}",
                {
                    let s = state.clone();
                    get(move |axum::extract::Path((version, platform)): axum::extract::Path<(String, String)>| {
                        let s = s.clone();
                        async move {
                            s.hits.lock().unwrap().push(format!("download {version} {platform}"));
                            let status = *s.download_status.lock().unwrap();
                            if status != 200 {
                                return (
                                    StatusCode::from_u16(status).unwrap(),
                                    axum::Json(serde_json::json!({"error": "no such release"})),
                                )
                                    .into_response();
                            }
                            let mut builder = axum::http::Response::builder().status(StatusCode::OK);
                            if let Some(sha) = s.sha_header.lock().unwrap().as_ref() {
                                builder = builder.header("x-forge-client-sha256", sha.clone());
                            }
                            if let Some(v) = s.version_header.lock().unwrap().as_ref() {
                                builder = builder.header("x-forge-client-version", v.clone());
                            }
                            let body: Vec<u8> = s.body.lock().unwrap().clone();
                            builder.body(axum::body::Body::from(body)).expect("构造响应失败").into_response()
                        }
                    })
                },
            );
        (ManagerClient::new(spawn_fake_manager(router).await), state)
    }
    /// 一套临时安装布局（`~` 是 temp dir），并把"当前 exe"放到 install_root 里以过位置闸门。
    #[cfg(unix)]
    fn temp_layout_with_exe(version_here: &str) -> (Layout, PathBuf) {
        let home = short_temp_dir(&format!("upd-home-{version_here}"));
        let layout = Layout::from_home(&home);
        std::fs::create_dir_all(&layout.install_root).expect("建 lib/forge");
        // D4（docs/design/37 §2.3.3）之后的**稳态**布局：真身固定在 `lib/forge/forge`（live），
        // `~/.local/bin/forge` 指向 live。**不预置 `versions/`**——新装机器就是没有归档，
        // 归档是第一次升级时才由 ⑥ 产生的（`versions/` 该由被测行为产生，不是由 fixture 冒充）。
        //
        // ⚠️ 旧布局（真身在 `lib/forge/<版本>/forge`、软链指过去）是 R1 的历史形态，
        // 由 `old_layout_upgrade_migrates_the_symlink_onto_live_and_keeps_the_old_dir` 单独构造。
        let exe = layout.live_binary();
        std::fs::write(&exe, fake_binary(version_here)).expect("写假 exe");
        std::fs::set_permissions(&exe, PermissionsExt::from_mode(0o755)).expect("chmod 假 exe");
        std::fs::create_dir_all(layout.link.parent().unwrap()).expect("建 bin 目录");
        std::os::unix::fs::symlink(&exe, &layout.link).expect("建初始软链");
        (layout, exe)
    }

    #[cfg(unix)]
    fn sock_in(dir: &Path) -> PathBuf {
        dir.join("d.sock")
    }
    /// 起一个"会答 stop、但**永不退出**"的假 daemon（专门验超时那一支）。
    #[cfg(unix)]
    async fn stub_daemon_that_stays(sock: PathBuf) -> tokio::task::JoinHandle<()> {
        let listener = tokio::net::UnixListener::bind(&sock).expect("bind 假 daemon socket");
        tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((mut stream, _)) => {
                        let reply = b"{\"ok\":true}\n";
                        let _ = tokio::io::AsyncWriteExt::write_all(&mut stream, reply).await;
                        let _ = tokio::io::AsyncWriteExt::flush(&mut stream).await;
                        // 故意不 drop listener、不删 socket 文件：模拟"stop 应答了但进程没退"。
                        // 否则 read 侧会立刻拿到 0 字节，send_and_receive 会当成"连接被关闭"。
                        tokio::time::sleep(Duration::from_secs(30)).await;
                    }
                    Err(_) => return,
                }
            }
        })
    }
    /// 起一个"应答 stop 之后真的退出"的假 daemon（drop listener + 删 socket 文件）。
    #[cfg(unix)]
    async fn stub_daemon_that_exits(sock: PathBuf) -> tokio::task::JoinHandle<()> {
        let listener = tokio::net::UnixListener::bind(&sock).expect("bind 假 daemon socket");
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let reply = b"{\"ok\":true}\n";
                let _ = tokio::io::AsyncWriteExt::write_all(&mut stream, reply).await;
                let _ = tokio::io::AsyncWriteExt::flush(&mut stream).await;
                drop(stream);
                drop(listener);
                let _ = std::fs::remove_file(&sock);
            }
        })
    }

    // ── 六.2 规范化与比较 ──────────────────────────────────────────────────────

    /// 🔴 三种实测 `FORGE_VERSION` 形态 + 锚定问题的两个方向都要覆盖。
    /// `v1.2.3junk` 必须判 `Dev`——"取能解析的前缀"这种宽松实现会通过所有别的测试，
    /// 然后对着一个残缺串算出升级/降级决策。
    #[test]
    fn version_normalization_follows_design_6_2_exactly() {
        let cases = [
            ("v0.9.3", LocalVersion::Release("0.9.3".into())), // 正式 tag 构建
            ("0.9.3", LocalVersion::Release("0.9.3".into())),  // 无前缀也认
            ("v0.7.1-3-g27a08d4", LocalVersion::Dev("v0.7.1-3-g27a08d4".into())),
            ("v0.9.6-3-g3641187-dirty", LocalVersion::Dev("v0.9.6-3-g3641187-dirty".into())),
            ("0.1.0-unknown", LocalVersion::Dev("0.1.0-unknown".into())),
            ("v1.2.3junk", LocalVersion::Dev("v1.2.3junk".into())), // 锚定结尾
            ("v1.2", LocalVersion::Dev("v1.2".into())), // 段数不足
            ("v1.2.3.4", LocalVersion::Dev("v1.2.3.4".into())), // 段数过多
            ("v1.2.3junk-dirty", LocalVersion::Dev("v1.2.3junk-dirty".into())),
            // 🔴 空格不 trim：TS 与 bash 两边都拒绝这两个形态，我这里也必须判 Dev。
            ("v1.2.3 ", LocalVersion::Dev("v1.2.3 ".into())),
            (" v1.2.3", LocalVersion::Dev(" v1.2.3".into())),
        ];
        for (raw, want) in cases {
            assert_eq!(normalize_version(raw), want, "规范化 `{raw}` 结果不对");
        }
        // Dev 必须**原样回显**输入串（九.2 第 1 支的文案要带 `<原始值>`）：
        match normalize_version("v9.9.9-7-gdeadbeef-dirty") {
            LocalVersion::Dev(raw) => assert_eq!(raw, "v9.9.9-7-gdeadbeef-dirty"),
            other => panic!("不该被判成正式版: {other:?}"),
        }
    }

    /// 🔴 比较必须是数字逐段，不是字典序。`0.10.0` vs `0.9.0` 是这条判据的唯一杀手：
    /// 字典序下 `"0.10.0" < "0.9.0"` ⇒ 一次正常升级会被判成"manager 落后、拒绝降级"，
    /// 而这个错误结论**看起来完全像是设计如此**（九.2 第 4 支确实存在）。
    #[test]
    fn comparison_is_numeric_not_lexicographic_and_survives_double_digit_minor() {
        let a = LocalVersion::Release("0.10.0".to_string());
        let action = decide(&a, &latest_is("0.9.0"), false, false).expect("应该能决策");
        assert!(
            matches!(action, Action::WarnManagerBehind { .. }),
            "0.10.0 比 0.9.0 新；按字符串比会得出 Upgrade，实际决策: {action:?}"
        );
        let b = LocalVersion::Release("0.9.0".to_string());
        let action2 = decide(&b, &latest_is("0.10.0"), false, false).expect("应该能决策");
        assert_eq!(action2, Action::Upgrade { from: "0.9.0".into(), to: "0.10.0".into() });
        // patch 位同理：0.9.10 > 0.9.9
        assert_eq!(
            decide(&LocalVersion::Release("0.9.10".into()), &latest_is("0.9.9"), false, false).unwrap(),
            Action::WarnManagerBehind { local: "0.9.10".into(), latest: "0.9.9".into() }
        );
    }

    /// 九.2 的四支 × 两个 flag 的完整矩阵。
    ///
    /// 🔴 三条"笨实现"在这里各自露馅：① "不一致就下载"（会把第 4 支也拿去下载）；
    /// ② `--force` 顺手允许降级（第 4 支 + force 会变成 Downgrade）；③ 开发构建照比不误。
    #[test]
    fn decide_covers_four_branches_and_force_does_not_mean_downgrade() {
        // 第 1 支：开发构建，默认跳过
        assert_eq!(
            decide(&LocalVersion::Dev("v0.9.6-3-g3641187".into()), &latest_is("9.9.9"), false, false).unwrap(),
            Action::SkipDevBuild { raw: "v0.9.6-3-g3641187".into() }
        );
        // 第 1 支 + --force：纳入比较（拿串里的 v0.9.6 去比）
        assert_eq!(
            decide(&LocalVersion::Dev("v0.9.6-3-g3641187".into()), &latest_is("9.9.9"), true, false).unwrap(),
            Action::Upgrade { from: "0.9.6".into(), to: "9.9.9".into() }
        );
        // 第 3 支：相等 ⇒ no-op
        assert_eq!(
            decide(&LocalVersion::Release("1.2.3".into()), &latest_is("v1.2.3"), false, false).unwrap(),
            Action::UpToDate { version: "1.2.3".into() }
        );
        // 第 4 支：本地更新 ⇒ 只警告
        assert_eq!(
            decide(&LocalVersion::Release("9.9.9".into()), &latest_is("1.0.0"), false, false).unwrap(),
            Action::WarnManagerBehind { local: "9.9.9".into(), latest: "1.0.0".into() }
        );
        // 🔴 第 4 支 + --force **仍然只警告**：--force 只属于第 1 支
        assert_eq!(
            decide(&LocalVersion::Release("9.9.9".into()), &latest_is("1.0.0"), true, false).unwrap(),
            Action::WarnManagerBehind { local: "9.9.9".into(), latest: "1.0.0".into() },
            "--force 不得顺手允许降级（design/24 九.2）"
        );
        // 第 4 支 + 显式降级 flag ⇒ 才允许
        assert_eq!(
            decide(&LocalVersion::Release("9.9.9".into()), &latest_is("1.0.0"), false, true).unwrap(),
            Action::Downgrade { from: "9.9.9".into(), to: "1.0.0".into() }
        );
    }

    /// manager 自己返回非法 latest 时**必须报错**，不能拿它去做决策。
    /// 不拦的话："latest=v1.2" 会流进比较并解析失败，最后把服务端的缺陷报成"manager 落后"。
    #[test]
    fn non_normalized_latest_from_manager_is_an_error_not_a_decision() {
        for bad in ["", "v1.2", "latest", "v1.2.3junk", "nightly-42"] {
            let err = decide(&LocalVersion::Release("0.9.6".into()), &latest_is(bad), false, false)
                .expect_err(&format!("latest={bad:?} 必须被拒绝"));
            assert!(
                err.to_string().contains("非规范版本号"),
                "latest={bad:?} 的报错要说明是服务端给的值不对，实际: {err}"
            );
        }
    }

    /// 🔴 CI #188 根因 A 的回归：**Linux 的判活不得依赖 `/bin/kill` 存在**。
    /// 这条在任何宿主上都能跑（喂的是纯事实），因此"另一条平台分支"不再是没测过的代码——
    /// 而这次红掉的一条线恰恰全在"没测过的那条分支"上（macOS 全绿是必然，不是证据）。
    #[test]
    fn linux_liveness_needs_no_external_kill_binary() {
        // /proc 说没有 ⇒ Dead，哪怕这台机器上根本没有 /bin/kill（CI 镜像的真实形态）。
        assert_eq!(
            classify_pid("4242", Some(false), KillProbe::Unavailable),
            PidLiveness::Dead,
            "Linux 上残留锁必须识别得出来，否则 forge update 会永远拒绝自更新且看起来像设计如此"
        );
        assert_eq!(classify_pid("1", Some(true), KillProbe::Unavailable), PidLiveness::Alive);
    }

    /// 🔴 Windows 判活的判据面（**纯函数，在 macOS 上跑**）。这是本次 major 的正主：
    /// 修之前 Windows 上根本没有 Win32 判活这一步（走 `/bin/kill` ⇒ 恒 `Unavailable` ⇒ 恒 Unknown）。
    ///
    /// 正负例都要在，尤其**反向**那两条：一个"永远返回 Alive"的实现（修之前的行为类别）与一个
    /// "拿不准就算死"的实现（会放行两个安装同时改文件）都必须在这里变红。
    #[test]
    fn windows_pid_probe_is_decided_by_openprocess_and_exit_code() {
        const ERROR_ACCESS_DENIED: i32 = 5;
        const ERROR_INVALID_PARAMETER: i32 = 87;
        const STILL_ACTIVE: u32 = 259;

        // ① 目标不存在 ⇒ 残留（这是唯一允许判 Dead 的一格）
        assert_eq!(
            classify_windows_probe(Some(ERROR_INVALID_PARAMETER), None),
            PidLiveness::Dead,
            "ERROR_INVALID_PARAMETER(87) 是 Windows 上「没有这个进程」的既定报法"
        );
        // ② 进程存在但查不了（属于别人 / 更高完整性级别）⇒ **Alive**，不是 Unknown、更不是 Dead。
        //    判 Dead 会去放行更新，而持锁的是别人的活进程。
        assert_eq!(
            classify_windows_probe(Some(ERROR_ACCESS_DENIED), None),
            PidLiveness::Alive,
            "ERROR_ACCESS_DENIED(5) 说明**进程在**，只是我们查不了它"
        );
        // ③ 没见过的错误码 ⇒ Unknown（不当事实用，与 classify_pid 同一条纪律）
        assert_eq!(classify_windows_probe(Some(6), None), PidLiveness::Unknown);
        // ④ 句柄拿到了、退出码是 STILL_ACTIVE ⇒ 活着
        assert_eq!(classify_windows_probe(None, Some(STILL_ACTIVE)), PidLiveness::Alive);
        // ⑤ 句柄拿到了、退出码别的值 ⇒ 已退出（Windows 没有僵尸态）
        for code in [0u32, 1, 137] {
            assert_eq!(
                classify_windows_probe(None, Some(code)),
                PidLiveness::Dead,
                "退出码 {code} ⇒ 那个 pid 已经结束了"
            );
        }
        // ⑥ 只有一半事实 ⇒ Unknown（"只拥有一半事实时如实说不知道"）
        assert_eq!(classify_windows_probe(None, None), PidLiveness::Unknown);

        // ⑦ 反证：修之前的行为类别（Windows 上恒 Unknown）在这里必须**先**被前五条排除掉——
        //    也就是说这组用例不是"随便什么实现都能过"。
        let all_alive = |_o: Option<i32>, _e: Option<u32>| PidLiveness::Alive;
        assert_ne!(
            all_alive(Some(ERROR_INVALID_PARAMETER), None),
            classify_windows_probe(Some(ERROR_INVALID_PARAMETER), None),
            "把恒 Alive 的实现接进来，这条用例必须红（否则它没有判别力）"
        );
        assert_ne!(
            all_alive(None, None),
            classify_windows_probe(None, None),
            "把恒 Alive 的实现接进来，Unknown 那一格也必须红"
        );
    }

    /// 🔴 **三态 → 用户可见的 `LockBusy` 的映射：「`Unknown` 绝不并进 `Occupied`」。**
    ///
    /// 这条是整个 major 的用户可见面：合并两态之后，`Unknown` 会被说成"另一次更新正在进行、
    /// 等它结束"，而那个下一步动作在这个分支上**永远无效**（判活手段缺失是环境属性）。
    #[test]
    fn unknown_never_collapses_into_occupied() {
        let pid = || "4242".to_string();
        assert_eq!(
            lock_busy_from(pid(), PidLiveness::Dead),
            LockBusy::Stale { pid: pid() },
            "确认已消失 ⇒ 残留，并且必须保留那条可照抄的清理路径"
        );
        assert_eq!(
            lock_busy_from(pid(), PidLiveness::Alive),
            LockBusy::Occupied { pid: Some(pid()) }
        );
        let unknown = lock_busy_from(pid(), PidLiveness::Unknown);
        assert_eq!(unknown, LockBusy::Unknown { pid: pid() });
        assert_ne!(
            unknown,
            LockBusy::Occupied { pid: Some(pid()) },
            "Unknown 并进 Occupied 之后，用户被告知的下一步（等它结束）在这个分支上永远无效——这正是本次 major"
        );
        assert_ne!(
            unknown,
            LockBusy::Stale { pid: pid() },
            "也不能并进 Stale：那是拿猜测当事实（我们**没有**确认持有者已消失），会让用户照着一个不该删的锁去删"
        );
    }

    /// 端到端（**在 macOS 上也能跑**）：锁文件里写着一个**非数字** pid 时，真正的
    /// `acquire_update_lock` 必须给出 `Unknown` 而不是 `Occupied`。
    ///
    /// 用非数字 pid 是因为它是**唯一**能在任何平台上稳定构造出 `Unknown` 的输入
    /// （数字 pid 在 macOS 上会走 `/bin/kill -0`，拿到明确的"没有这个进程" ⇒ Dead）。这条同时钉住
    /// "Unknown 这条路真的能从真实入口走出来"，而不只是纯函数层面成立。
    #[test]
    fn a_non_numeric_pid_yields_unknown_not_occupied() {
        let dir = short_temp_dir("upd-lock-unknown");
        let path = dir.join(".update.lock");
        std::fs::write(&path, "not-a-pid\n").unwrap();
        let got = acquire_update_lock(&path).expect("读锁不该是 Infra 错").expect_err("必须拿不到锁");
        assert_eq!(
            got,
            LockBusy::Unknown { pid: "not-a-pid".to_string() },
            "非数字 pid 说明不了任何事 ⇒ Unknown（并进 Occupied 会把「等它结束」这条无效建议说给用户）"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 判不出来时必须**不**放行更新，且 `Unknown` 与 `Dead` 不能混为一谈。
    #[test]
    fn unreadable_liveness_is_unknown_and_never_silently_dead() {
        // 没有 /proc、又没有可用的 kill ⇒ Unknown（不是 Dead！判成 Dead 会放行两个安装同时改文件）
        assert_eq!(classify_pid("4242", None, KillProbe::Unavailable), PidLiveness::Unknown);
        // EPERM（进程属于别人）绝不是"进程不存在"
        assert_eq!(
            classify_pid("4242", None, KillProbe::FailedWith("Operation not permitted".into())),
            PidLiveness::Unknown
        );
        assert_eq!(
            classify_pid("4242", None, KillProbe::FailedWith("kill: No such process".into())),
            PidLiveness::Dead
        );
        // 非数字 pid：什么都说明不了，不能当成"某个不存在的进程已死"
        assert_eq!(classify_pid("abc", Some(false), KillProbe::Exited), PidLiveness::Unknown);
        assert_eq!(classify_pid("", Some(false), KillProbe::Exited), PidLiveness::Unknown);
    }

    /// 🔴 CI #188 根因 B 的回归：`ECONNREFUSED` 只有在"那本来是个 socket"时才算"对面不在了"。
    /// Linux 连普通文件也回 ECONNREFUSED，只看错误码就会把垃圾文件占位判成"daemon 没在跑"，
    /// 进而继续换二进制与软链——违反本模块写下的"认不出来必须中止"。
    #[test]
    fn connection_refused_only_means_gone_when_the_path_is_really_a_socket() {
        let refused = std::io::Error::from(std::io::ErrorKind::ConnectionRefused);
        assert!(
            socket_is_gone_error(&refused, true),
            "真 socket 没人听 = daemon 已退出，必须认得（否则残留 socket 会让每次更新都卡住）"
        );
        assert!(
            !socket_is_gone_error(&refused, false),
            "路径不是 socket 时不能判成已退出——Linux 上普通文件也回这个码"
        );
        let not_found = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert!(socket_is_gone_error(&not_found, false), "路径不存在就是没有 daemon");
        assert!(
            !socket_is_gone_error(&std::io::Error::from(std::io::ErrorKind::PermissionDenied), true),
            "权限错误说明不了对面在不在，必须走保守支"
        );
    }

    /// **自替换能力表**：unix 三个平台放行；windows 必须被拦下，且理由要具体。
    ///
    /// 🔴 这条测试的价值全在**能在 macOS 上跑到 windows 那一支**——用 `cfg!(windows)`
    /// 写实现的话，这个分支在本仓库唯一的开发机上永远不会被执行，而它恰恰是唯一需要被
    /// 验证的分支（同族：`release_platform_for` 拆成纯函数也是这个理由）。
    #[test]
    fn self_replace_support_covers_the_three_shipped_platforms_and_refuses_the_unknown_ones() {
        // 三个已发布平台**都能**自替换（2026-09-14 批次 4 起 windows 也是）：unix 靠软链、
        // windows 靠 `current` 元数据文件——两者共同的原理是"换的是一个小指针，不碰正在运行的
        // 可执行文件"。
        for os in ["macos", "linux", "windows"] {
            assert_eq!(
                self_replace_support_for(os),
                SelfReplaceSupport::Supported,
                "{os} 上应该能自替换；判成不支持会让用户白白去重装"
            );
        }

        // 反方向（这条才是这个函数现在的判别力所在）：**没考虑过的平台必须被拒绝**，
        // 而且要说出拒绝的**判据**（没有定义指针机制），不是笼统一句"不支持"。
        let SelfReplaceSupport::Unsupported(reason) = self_replace_support_for("freebsd") else {
            panic!("没考虑过的平台必须拒绝——放行会在停掉 daemon、落好新二进制之后才发现没有指针可翻");
        };
        for needle in ["freebsd", "指针", "安装脚本"] {
            assert!(
                reason.contains(needle),
                "拒绝理由里必须提到 `{needle}`（用户要照着它判断下一步）: {reason}"
            );
        }
    }

    /// 平台闸门**二**（manager 上有没有产物可下）与平台闸门**一**（这台机器换不换得动自己）
    /// 回答的是两个问题。这条钉住它们**互不替代**：只补一条不够。
    #[test]
    fn the_two_platform_gates_answer_different_questions() {
        // 闸门二（有没有产物可下）：今天每个平台都**有**产物之后，"没产物"这一支就只能用一个
        // 真实不存在的平台来触发——这正是这条测试的价值：它钉的是**两个闸门互不替代**这个结构
        // 性质，不是某一个平台的当前取值。
        let artifact_err = release_platform_for("freebsd", "x86_64")
            .expect_err("没有这个平台的产物")
            .to_string();
        let SelfReplaceSupport::Unsupported(replace_reason) = self_replace_support_for("freebsd")
        else {
            panic!("未知平台必须判为不支持（两个闸门同时拒绝，才说明它们管的是不同的问题）");
        };
        assert!(
            artifact_err.contains("没有 forge CLI 发布产物"),
            "闸门二说的是「没这个产物」: {artifact_err}"
        );
        assert!(
            !replace_reason.contains("没有 forge CLI 发布产物"),
            "闸门一说的是「换不了自己」，不能借闸门二的措辞——两者的下一步动作完全不同: {replace_reason}"
        );
        // 反过来：一个**有产物**的平台如果换不了自己，闸门二放行也救不回来（三个平台现在
        // 都是 Supported，所以这里钉住"闸门一不是闸门二的函数"这个结构性质——它的取值只
        // 取决于 os / 指针机制，与产物表无关）。
        assert_eq!(
            self_replace_support_for("linux"),
            SelfReplaceSupport::Supported
        );
        assert_eq!(
            release_platform_for("linux", "aarch64").unwrap(),
            "linux-aarch64"
        );
        // 🔴 2026-09-14 批次 4：**windows 现在两个闸门都放行**——它是一个正常平台了。
        // 这条断言的存在意义是防止有人"顺手"把它退回半套状态：产物表里加了、
        // 闸门二放行了，闸门一却还拒绝，那条路径会在停掉 daemon 之后才失败。
        assert_eq!(
            release_platform_for("windows", "x86_64").unwrap(),
            "windows-x86_64"
        );
        assert_eq!(
            self_replace_support_for("windows"),
            SelfReplaceSupport::Supported
        );
    }
    /// `address_is_listener_endpoint` 得真分得清（跨宿主可跑：一边是真 socket，一边是普通文件）。
    #[test]
    #[cfg(unix)]
    fn ipc_address_is_backed_by_a_listener_endpoint_tells_a_real_socket_from_a_regular_file() {
        let dir = short_temp_dir("upd-kind-socket");
        let sock = dir.join("d.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).expect("bind");
        assert!(
            ipc_address_is_backed_by_a_listener_endpoint(&sock),
            "刚 bind 的必须是 socket"
        );
        drop(listener);
        let regular = dir.join("regular");
        std::fs::write(&regular, b"x").unwrap();
        assert!(
            !ipc_address_is_backed_by_a_listener_endpoint(&regular),
            "普通文件不是 socket（Linux 上它 connect 也回 ECONNREFUSED）"
        );
        assert!(
            !ipc_address_is_backed_by_a_listener_endpoint(&dir.join("nope")),
            "不存在的路径不是 socket"
        );
    }

    /// 非 unix 上这个探针**故意**恒为 true（命名管道没有文件类型这一层，见函数注释）——
    /// 钉住这个方向：它一旦被改成 `false`，`socket_is_gone_error` 就会把"名字在、实例忙"
    /// 判成"daemon 已消失"，从而在 daemon 还活着的时候去换它正在用的二进制。
    #[cfg(not(unix))]
    #[test]
    fn ipc_address_is_backed_by_a_listener_endpoint_is_conservatively_true_off_unix() {
        assert!(ipc_address_is_backed_by_a_listener_endpoint(
            &std::path::PathBuf::from(r"C:\nowhere\d.sock")
        ));
    }

    /// 平台表：**五个** CI 平台各映射对，其余一律在**下载之前**被拦下。
    ///
    /// 🔴 顺带把"报错文案里列的平台清单"也断言上。文案同步是最容易漏的一步：它漏改了
    /// **不报错、格式也对**，只是列出来的可用平台少一个——而用户就是照着这句话决定下一步
    /// 干什么的（"没有这个产物"和"代码没移植"指向完全不同的动作）。写成断言，漏改就当场红。
    #[test]
    fn platform_map_names_the_five_ci_platforms_and_says_no_artifact_otherwise() {
        assert_eq!(release_platform_for("macos", "aarch64").unwrap(), "macos-arm64");
        assert_eq!(release_platform_for("macos", "x86_64").unwrap(), "macos-x86_64");
        assert_eq!(release_platform_for("linux", "x86_64").unwrap(), "linux-x86_64");
        assert_eq!(release_platform_for("linux", "aarch64").unwrap(), "linux-aarch64");
        assert_eq!(release_platform_for("windows", "x86_64").unwrap(), "windows-x86_64");
        // 七.1 要求说清"没有这个产物"，不能含糊成"不支持"。
        // ⚠️ 用 "freebsd" 而不是 "windows" 来触发这一支：windows 现在**有**产物了，
        // 拿它当反例会在这一行就红（而那正是这条测试要防的"文案没跟着平台表走"）。
        let err = release_platform_for("freebsd", "x86_64").unwrap_err().to_string();
        assert!(err.contains("没有 forge CLI 发布产物"), "实际: {err}");
        assert!(err.contains("freebsd-x86_64"), "要带上检测到的平台串，实际: {err}");
        // 文案里那份清单必须与上面的 match 臂一致（少列一个就是把那个平台的用户指错方向）
        for p in ["macos-arm64", "macos-x86_64", "linux-x86_64", "linux-aarch64", "windows-x86_64"] {
            assert!(err.contains(p), "报错文案漏了 {p}，实际: {err}");
        }
    }

    /// Windows 布局的形状（三条路径 + 一个指针）必须与安装器写出来的完全一致。
    /// 这是"安装器与 update 之间唯一的契约"，两边任何一处漂移都表现为"更新成功了但 `forge`
    /// 还是旧的"——**静默**。
    #[test]
    fn the_windows_layout_matches_what_the_installer_writes() {
        let base = PathBuf::from("/tmp/fake-localappdata");
        let layout = Layout::windows_from_local_appdata(&base);
        assert_eq!(layout.install_root, base.join("Programs").join("forge"));
        assert_eq!(layout.current_pointer_path(), base.join("Programs/forge/current"));
        // 版本目录多一层 `versions/`、文件名带 `.exe`（与 unix 的 `<root>/<版本>/forge` 不同）。
        assert_eq!(
            layout.versioned_binary("1.2.3"),
            base.join("Programs/forge/versions/1.2.3/forge.exe")
        );
        // 垫片路径只用于日志/闸门；`forge update` **从不写它**（它不随版本变）。
        assert_eq!(layout.link, base.join("Programs/forge/bin/forge.cmd"));
        // 与位置闸门那条判据必须自洽：布局给出的 exe 路径必须被判成"安装器管的那份"。
        assert_eq!(
            windows_managed_exe_version(&layout.versioned_binary("1.2.3"), &layout.install_root)
                .as_deref(),
            Some("1.2.3"),
            "布局推导与位置闸门判据必须互为逆：一处改了另一处没改，会在 Windows 上表现为「所有更新都被闸门拒掉」"
        );
    }

    /// 两个平台的版本目录形状**必须不同**，而且都要能被测到（所以它是纯函数、吃一个布尔）。
    #[test]
    fn versioned_binary_shape_differs_between_platforms() {
        let root = PathBuf::from("/r");
        assert_eq!(versioned_binary_path(&root, "1.0.0", false), PathBuf::from("/r/1.0.0/forge"));
        assert_eq!(
            versioned_binary_path(&root, "1.0.0", true),
            PathBuf::from("/r/versions/1.0.0/forge.exe")
        );
    }

    /// unix 布局的四条新路径必须**与安装脚本 `install-core.sh` 写出来的逐字一致**
    /// （docs/design/37 §2.3.3）。两边任何一处漂移都表现为"安装器装到 A、自更新写 B"——
    /// 于是每升一次级换个路径，LNP 记录作废，**而两边各自看起来都正常**。
    #[test]
    fn the_unix_layout_matches_what_the_installer_writes() {
        let home = PathBuf::from("/home/me");
        let layout = Layout::from_home(&home);
        let root = home.join(".local/lib/forge");
        assert_eq!(layout.install_root, root);
        assert_eq!(layout.live_binary(), root.join("forge"), "live = 稳定真身路径（= LNP 键的路径半边）");
        assert_eq!(layout.staging_binary("9.9.9"), root.join("staging/9.9.9/forge"));
        assert_eq!(layout.staging_dir("9.9.9"), root.join("staging/9.9.9"));
        assert_eq!(layout.versions_dir(), root.join("versions"));
        assert_eq!(layout.archive_binary("0.9.6"), root.join("versions/0.9.6/forge"));
        assert_eq!(layout.link, home.join(".local/bin/forge"), "PATH 入口那条软链");
        // 🔴 live 与 staging / versions 里那两份是**不同的路径**——live 是稳定键，
        // 后两者每版一变。这条断言是"D4 到底改了什么"的最小表述。
        assert_ne!(layout.live_binary(), layout.archive_binary("0.9.6"));
        assert_ne!(layout.live_binary(), layout.staging_binary("9.9.9"));
    }

    /// 四条新的 accessor 只在 unix 布局上有定义。**Windows 上必须响亮地炸**（文档 §2.3 明写
    /// "应当是编译期或断言级错误，不是静默回退"）——静默回退会给出一个 unix 形状的路径，
    /// 而 Windows 那条链路会照着它去写文件，**写到一个永远没人读的位置**。
    #[test]
    #[should_panic(expected = "只在 unix 布局上有定义")]
    fn unix_only_layout_accessors_do_not_silently_fall_back_on_windows() {
        let layout = Layout::windows_from_local_appdata(&PathBuf::from("/tmp/fake-localappdata"));
        let _ = layout.live_binary();
    }

    /// 🔴 指针写的**字节**必须正好是版本号：**不带换行、不带 BOM**。
    ///
    /// 读它的有两方：我们的回读校验、以及安装器放下的 `bin\forge.cmd` 垫片（它把内容当版本号
    /// 拼路径）。多一个字节，两边都会去拼一个不存在的路径——而报错出现在**下一次调用 forge 时**，
    /// 离这次更新很远。⇒ 这条断言直接比字节，不比字符串（`trim` 之后相等会把换行放过去）。
    #[tokio::test]
    async fn the_pointer_is_written_as_bare_version_bytes() {
        let dir = short_temp_dir("upd-pointer");
        let pointer = dir.join("current");
        point_current_at(&pointer, "1.2.3").await.expect("写指针应成功");

        let raw = std::fs::read(&pointer).expect("读回指针");
        assert_eq!(raw, b"1.2.3", "指针内容必须正好是版本号的字节（无换行、无 BOM）");
        assert!(!raw.starts_with(&[0xef, 0xbb, 0xbf]), "不许带 UTF-8 BOM");
        assert!(!raw.contains(&b'\n') && !raw.contains(&b'\r'), "不许带换行");

        // 覆盖写：第二次必须替换掉第一次（temp+rename 的语义），且不能留下临时文件。
        point_current_at(&pointer, "1.2.4").await.expect("再写一次应成功");
        assert_eq!(std::fs::read(&pointer).unwrap(), b"1.2.4");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n != "current")
            .collect();
        assert!(leftovers.is_empty(), "不该留下临时文件: {leftovers:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 回读：**普通文件读，不是 read_link**；版本不符要红；容忍写方补的尾部空白。
    #[tokio::test]
    async fn pointer_readback_uses_a_plain_read_and_tolerates_a_trailing_newline() {
        let dir = short_temp_dir("upd-pointer-readback");
        let pointer = dir.join("current");
        point_current_at(&pointer, "2.0.0").await.unwrap();

        verify_current_points_at(&pointer, "2.0.0").expect("指向正确时必须通过");
        let err = verify_current_points_at(&pointer, "2.0.1").unwrap_err().to_string();
        assert!(err.contains("回读不一致"), "版本不符必须响亮失败: {err}");

        // 反证：`read_link` 在这上面必定失败——那条路是给 unix 软链的，用错地方的失败点会在
        // "更新完成了但回读校验报错"这个最困惑的位置。
        assert!(
            std::fs::read_link(&pointer).is_err(),
            "前提：`current` 是普通文件，read_link 应当失败（这条断言是「别拿 read_link 读它」的判据）"
        );

        // 写方是安装器时可能补一个换行（PowerShell `Set-Content` 的默认行为）⇒ 读要容忍它，
        // 否则每次更新都会在回读这一步失败，而原因（一个字节）与现象毫无相似处。
        std::fs::write(&pointer, b"2.0.0\n").unwrap();
        verify_current_points_at(&pointer, "2.0.0").expect("容忍写方补的尾部换行");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 🔴 Windows 位置闸门的判据面：**恰好** `<root>\versions\<版本>\forge.exe` 才算"安装器管的"。
    ///
    /// 这条判据的全部风险都集中在"松"的那一侧：只要判松了，`forge update` 会翻 `current`
    /// 指针、报成功，而**当前进程跑的那个文件根本没换**（下一次调用还是旧的）——静默。
    /// 所以反例要成组出现：父目录像但形状不对的、深一层的、名字不对的、压根在根目录下的。
    #[test]
    fn windows_managed_layout_is_recognized_by_exact_shape_not_by_prefix() {
        use std::path::PathBuf;
        let root = PathBuf::from(r"C:\Users\me\AppData\Local\Programs\forge");

        // 正例：安装器写出来的形状。
        assert_eq!(
            windows_managed_exe_version(&root.join(r"versions\1.2.3\forge.exe"), &root).as_deref(),
            Some("1.2.3")
        );
        // 大小写不敏感（Windows 文件系统语义），版本串原样带回。
        assert_eq!(
            windows_managed_exe_version(&root.join(r"versions\1.2.3\FORGE.EXE"), &root).as_deref(),
            Some("1.2.3")
        );

        // 反例 ①：**只是字符串前缀像**——`versions2` 不是 `versions`。
        // （用字符串前缀比会在这里中招，而那条路径上翻指针是翻不动的。）
        assert_eq!(
            windows_managed_exe_version(&root.join(r"versions2\1.2.3\forge.exe"), &root),
            None,
            "`versions2` 不是 `versions`：判成受管 ⇒ 翻指针报成功但当前进程根本没换（静默）"
        );
        // 反例 ②：直接躺在根目录下（用户手工复制的）。
        assert_eq!(
            windows_managed_exe_version(&root.join("forge.exe"), &root),
            None
        );
        // 反例 ③：`versions\` 下但文件名不对（垫片/别的工具）。
        assert_eq!(
            windows_managed_exe_version(&root.join(r"versions\1.2.3\forge.cmd"), &root),
            None
        );
        // 反例 ④：比安装器的布局深一层。
        assert_eq!(
            windows_managed_exe_version(&root.join(r"versions\1.2.3\sub\forge.exe"), &root),
            None,
            "深一层的路径不是安装器写的布局"
        );
        // 反例 ⑤：压根不在安装根目录下（开发构建）。
        assert_eq!(
            windows_managed_exe_version(
                &PathBuf::from(r"D:\code\target\debug\forge.exe"),
                &root
            ),
            None
        );
    }

    // ── 九.1 provenance 文件 ───────────────────────────────────────────────────

    /// 🔴 文件缺失时的文案必须给出**能照抄的下一步**（`--manager-url`），而且不许猜默认值。
    #[test]
    fn manager_url_prefers_flag_parses_file_and_refuses_to_guess_when_absent() {
        let dir = short_temp_dir("upd-source");
        let path = dir.join("install-source.toml");

        // ① 显式 flag 优先，且不碰文件（这里根本不放文件）
        let (url, channel) = resolve_manager_url(Some("https://other.example/"), &path).unwrap();
        assert_eq!(url, "https://other.example", "flag 的值要剥掉尾斜杠: {url}");
        assert_eq!(channel, None, "走 flag 时不该冒充读到了 channel");

        // ② 都没有 ⇒ 报错，文案要能照抄
        let err = resolve_manager_url(None, &path).expect_err("缺 provenance 文件必须报错");
        let msg = format!("{err}");
        assert!(msg.contains("--manager-url"), "必须给出可照抄的下一步，实际:\n{msg}");
        assert!(msg.contains("forge update"), "必须指明是哪条命令，实际:\n{msg}");
        assert!(!msg.contains("https://forge-manager"), "绝不能内置一个默认地址当兜底，实际:\n{msg}");

        // ③ 文件在 ⇒ 两个字段都读出来
        std::fs::write(&path, "manager_url = \"https://m.example/\"\nchannel = \"stable\"\n").unwrap();
        let (url, channel) = resolve_manager_url(None, &path).unwrap();
        assert_eq!(url, "https://m.example");
        assert_eq!(channel.as_deref(), Some("stable"));

        // ④ 内容坏 ⇒ 报错带路径（不能当"没有文件"退化去猜）
        std::fs::write(&path, "manager_url = ").unwrap();
        let err = resolve_manager_url(None, &path).expect_err("坏 TOML 必须报错");
        assert!(format!("{err}").contains(&path.display().to_string()), "实际: {err}");
    }
    #[cfg(unix)]
    #[test]
    fn layout_gate_uses_canonical_paths_so_symlinked_home_still_counts_as_managed() {
        let real = short_temp_dir("upd-layout-real");
        let layout_dir = real.join(".local/lib/forge");
        std::fs::create_dir_all(&layout_dir).unwrap();
        let exe = layout_dir.join("0.9.6/forge");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"x").unwrap();

        assert!(layout_owns_exe(&exe, &layout_dir), "字面路径在管区内必须判 true");

        // `$HOME`/父目录是 symlink 的机器（macOS 上 /tmp → /private/tmp 就是这种）：
        // 只比字面路径会把装对了的判成没装对，然后**拒绝一次本该成功的升级**。
        let link_base = short_temp_dir("upd-layout-link");
        let alias = link_base.join("home-alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let via_alias = alias.join(".local/lib/forge/0.9.6/forge");
        let root_via_alias = alias.join(".local/lib/forge");
        assert!(
            layout_owns_exe(&via_alias, &root_via_alias),
            "两侧都走 symlink 时也必须判 true（这就是先 canonicalize 的理由）"
        );

        // 反向：cargo build 出来的位置必须判 false（九.3 的"不管理不受控位置"）
        let outside = short_temp_dir("upd-layout-outside").join("debug/forge");
        std::fs::create_dir_all(outside.parent().unwrap()).unwrap();
        std::fs::write(&outside, b"x").unwrap();
        assert!(!layout_owns_exe(&outside, &layout_dir), "管区外的 exe 必须拒绝");
    }

    // ── 下载校验与自检 ─────────────────────────────────────────────────────────

    #[test]
    fn sha_mismatch_names_both_hashes_so_truncation_is_visible() {
        let binary = fake_binary("9.9.9");
        let (gz, sha) = gunzip_ready(&binary);
        // 正例：口径是 **gzip 字节**的 sha（不是解压后的）
        assert_eq!(verify_and_gunzip(&gz, &sha).unwrap(), binary, "解压结果必须逐字节等于原二进制");
        // 大写也接受（服务端可能给大写 hex）
        assert!(verify_and_gunzip(&gz, &sha.to_uppercase()).is_ok());

        let err = verify_and_gunzip(&gz, &"0".repeat(64)).unwrap_err().to_string();
        assert!(err.contains(&sha), "必须把实算值打出来（只说\"不一致\"看不出是截断还是全错），实际: {err}");
        assert!(err.contains(&"0".repeat(64)), "必须把期望值也打出来，实际: {err}");
        assert!(err.contains("未改动任何文件"), "要当场说明什么都没动，实际: {err}");

        // 不是 gzip 流 ⇒ 解压失败，不能当"空产物"放过
        let err2 = verify_and_gunzip(b"obviously not gzip", &sha256_hex_of(b"obviously not gzip"))
            .unwrap_err()
            .to_string();
        assert!(err2.contains("解压"), "实际: {err2}");
    }

    /// 🔴 `should_retry` 的决策本身——**不需要 `#[cfg(target_os = "linux")]`**：
    /// 它是纯函数、不碰 execve，所以在 macOS 上也能断言"哪些 error kind 会被重试"。
    /// 这补的正是那两条 Linux-only 行为测试的结构性盲区：它们只能证明"ETXTBSY 会被重试"，
    /// 证明不了"**别的错误不会被重试**"（那条命题在 macOS 上根本没有行为侧可测）。
    ///
    /// 三条断言各钉一个命题：
    ///   · `NotFound + 0` ⇒ false：非 ETXTBSY 一律不重试（这条失守的话，ENOENT/EACCES/ENOEXEC
    ///     都会被重试盖住，真问题退化成"30 秒后才报"）；
    ///   · `ExecutableFileBusy + 3` ⇒ true：上界的**下界侧**（第 4 次失败仍要试）；
    ///   · `ExecutableFileBusy + 4` ⇒ false：上界本身（第 5 次不再试，交给 `self_check` 报错）。
    #[test]
    fn should_retry_only_ever_retries_etxtbsy_and_only_within_the_limit() {
        use std::io::ErrorKind;
        assert!(
            !should_retry(ErrorKind::NotFound, 0),
            "非 ETXTBSY（如 ENOENT）绝不能被重试——那会把真错误盖成「30 秒后才报」"
        );
        assert!(
            should_retry(ErrorKind::ExecutableFileBusy, 3),
            "第 4 次失败（attempt=3）仍在重试预算内"
        );
        assert!(
            !should_retry(ErrorKind::ExecutableFileBusy, 4),
            "第 5 次失败（attempt=4）必须停下来报错，不能无限重试"
        );
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn self_check_accepts_right_version_and_rejects_wrong_or_broken_binary() {
        let dir = short_temp_dir("upd-selfcheck");
        // ① 版本对得上（带 `v` 前缀也算对——规范化同一套）
        let good = dir.join("good");
        std::fs::write(&good, fake_binary("9.9.9")).unwrap();
        std::fs::set_permissions(&good, PermissionsExt::from_mode(0o755)).unwrap();
        self_check(&good, "9.9.9").await.expect("正确版本应通过");

        // ② 能跑但报另一个版本 ⇒ 拒绝。🔴 只看"退出码 0"的实现在这里会通过，
        //    而装上一个能跑的错版本比装不上更糟（它会把下次 latest 判断也带偏）。
        let wrong = dir.join("wrong");
        std::fs::write(&wrong, fake_binary("8.8.8")).unwrap();
        std::fs::set_permissions(&wrong, PermissionsExt::from_mode(0o755)).unwrap();
        let err = self_check(&wrong, "9.9.9").await.unwrap_err().to_string();
        assert!(err.contains("不一致"), "实际: {err}");

        // ③ 根本跑不起来
        let broken = dir.join("broken");
        std::fs::write(&broken, fake_binary_broken()).unwrap();
        std::fs::set_permissions(&broken, PermissionsExt::from_mode(0o755)).unwrap();
        let err3 = self_check(&broken, "9.9.9").await.unwrap_err().to_string();
        assert!(err3.contains("退出码非零"), "跑不起来的新二进制要报退出码问题，实际: {err3}");
    }
    #[cfg(unix)]

    /// ETXTBSY 是**可越过**的：持写句柄的那一瞬间过去之后，退避重试应当能成功。
    /// 这条直接钉住 `self_check` 里那段重试——**删掉重试它必红**。
    ///
    /// 注意这里不需要并发 fork 去"撞"窗口：自己持一个写句柄就足以让第一次 execve 必然
    /// ETXTBSY（内核保证，不是概率事件），比依赖竞态稳定得多。
    ///
    /// 🔴 `#[cfg(target_os = "linux")]` 是**必须**的，不是保守：**macOS 上 execve 一个被写句柄
    /// 打开着的文件照样成功**（本机实测 `self_check` 直接返回 `Ok`）⇒ 这条在 macOS 上会
    /// 「绿，但根本没测到重试」——那比红更坏（看着有覆盖，实际零判别力）。
    /// 这也正是「CI（Linux）稳定复现、开发机（macOS）从不复现」的原因。
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn self_check_retries_past_a_transient_txtbsy_holder() {
        let dir = short_temp_dir("upd-selfcheck-txtbsy-transient");
        let bin = dir.join("forge");
        std::fs::write(&bin, fake_binary("9.9.9")).unwrap();
        std::fs::set_permissions(&bin, PermissionsExt::from_mode(0o755)).unwrap();
        let held = std::fs::OpenOptions::new().write(true).open(&bin).unwrap();
        // 8ms 后释放：在第一次重试（≈2ms）之后、重试预算耗尽（累计 ≈20ms）之前。
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(8)).await;
            drop(held);
        });

        self_check(&bin, "9.9.9")
            .await
            .expect("短暂的 ETXTBSY 应当被退避重试越过");
        let _ = std::fs::remove_dir_all(dir);
    }
    #[cfg(unix)]

    /// 🔴 ETXTBSY **持续存在**时（真有人一直持着写句柄），重试必须放弃并把真实原因报出来。
    /// 这是那个修法的边界：它只该越过**瞬时**竞态，不该把真问题盖成静默——
    /// 用重试盖住真问题，正是本仓库点名要避免的「把会响的东西改成不响」。
    ///
    /// 顺带钉住 `{err:#}`：报出来的文本里必须有真实 errno。用 `{err}` 只打顶层 context 时，
    /// CI 上就只剩「执行新二进制自检失败：<路径>」一行，排查时看不到任何原因。
    ///
    /// 🔴 同 `self_check_retries_past_a_transient_txtbsy_holder`：macOS 上 execve 不会被写句柄
    /// 挡住（`self_check` 直接返回 `Ok`）⇒ 这条在 macOS 上必红，必须平台限定。
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn self_check_surfaces_a_persistent_txtbsy_instead_of_retrying_it_away() {
        let dir = short_temp_dir("upd-selfcheck-txtbsy-persistent");
        let bin = dir.join("forge");
        std::fs::write(&bin, fake_binary("9.9.9")).unwrap();
        std::fs::set_permissions(&bin, PermissionsExt::from_mode(0o755)).unwrap();
        // 整个测试期间都持着写句柄 ⇒ 重试 4 次也越不过去
        let held = std::fs::OpenOptions::new().write(true).open(&bin).unwrap();

        let err = self_check(&bin, "9.9.9")
            .await
            .expect_err("持续 ETXTBSY 必须报错，不能被重试掩盖");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("执行新二进制自检失败"),
            "要保留人话 context：{msg}"
        );
        assert!(
            msg.contains("Text file busy") || msg.contains("os error 26"),
            "必须把真实 errno 带出来（`{{err:#}}` 而不是 `{{err}}`）：{msg}"
        );

        drop(held);
        let _ = std::fs::remove_dir_all(dir);
    }

    // ── 九.3 顺序与失败分支（端到端，全在 temp dir + 假 manager 上跑）────────────

    #[cfg(unix)]
    /// 组装一次 `perform_update` 的全部输入。
    struct Harness {
        layout: Layout,
        exe: PathBuf,
        home: PathBuf,
    }
    #[cfg(unix)]
    fn harness(local_version: &str) -> Harness {
        let (layout, exe) = temp_layout_with_exe(local_version);
        let home = layout.install_root.ancestors().nth(2).expect("~/.local/lib/forge 往上两级就是 home").to_path_buf();
        Harness { layout, exe, home }
    }

    /// 默认注入的假 `DaemonRestarter`：什么都不做、直接成功。绝大多数用例根本不关心
    /// "重启 daemon 这一步"（升级前多半没起假 daemon ⇒ 状态是 `WasNotRunning`，本来就不
    /// 会被调用），给它们一个能编译、不真的 fork 子进程的默认值即可——真正要断言"有没有
    /// 被调用/传了什么 exe/失败时会怎样"的用例走下面 `RecordingDaemonRestarter`。
    struct NoopDaemonRestarter;
    #[async_trait]
    impl DaemonRestarter for NoopDaemonRestarter {
        async fn restart(&self, _sock_path: &Path, _exe: &Path) -> Result<()> {
            Ok(())
        }
    }
    static NOOP_DAEMON_RESTARTER: NoopDaemonRestarter = NoopDaemonRestarter;

    /// 能记录"被调用过几次、每次传了哪个 (sock, exe)"、且能配置成功/失败的假 `DaemonRestarter`。
    /// 不真的 fork 子进程——`DaemonRestarter` 这一层存在的理由就是让这三支分支不需要真的
    /// spawn 一个 `forge daemon run` 才能测（见该 trait 的文档）。
    #[derive(Default)]
    struct RecordingDaemonRestarter {
        calls: Mutex<Vec<(PathBuf, PathBuf)>>,
        fail_with: Option<String>,
    }
    impl RecordingDaemonRestarter {
        fn failing(reason: &str) -> Self {
            Self { calls: Mutex::new(Vec::new()), fail_with: Some(reason.to_string()) }
        }
        fn calls(&self) -> Vec<(PathBuf, PathBuf)> {
            self.calls.lock().unwrap().clone()
        }
    }
    #[async_trait]
    impl DaemonRestarter for RecordingDaemonRestarter {
        async fn restart(&self, sock_path: &Path, exe: &Path) -> Result<()> {
            self.calls.lock().unwrap().push((sock_path.to_path_buf(), exe.to_path_buf()));
            match &self.fail_with {
                Some(reason) => Err(anyhow!("{reason}")),
                None => Ok(()),
            }
        }
    }

    #[cfg(unix)]
    fn run_on<'a>(
        h: &'a Harness,
        mgr: &'a ManagerClient,
        local: LocalVersion,
        force: bool,
        force_downgrade: bool,
        sock: &'a Path,
    ) -> UpdateRun<'a> {
        run_on_with_restarter(h, mgr, local, force, force_downgrade, sock, &NOOP_DAEMON_RESTARTER)
    }

    #[cfg(unix)]
    /// `run_on` 的可注入替身版本——**只有需要断言"daemon 重启这一步做了什么"的用例**才
    /// 直接调它，其余照旧调 `run_on`（内部默认接 `NoopDaemonRestarter`，行为不变）。
    fn run_on_with_restarter<'a>(
        h: &'a Harness,
        mgr: &'a ManagerClient,
        local: LocalVersion,
        force: bool,
        force_downgrade: bool,
        sock: &'a Path,
        daemon_restarter: &'a dyn DaemonRestarter,
    ) -> UpdateRun<'a> {
        UpdateRun {
            mgr,
            layout: &h.layout,
            daemon_sock: sock,
            current_exe: &h.exe,
            local,
            platform: "macos-arm64".to_string(),
            force,
            force_downgrade,
            daemon_timeout: Duration::from_millis(400),
            daemon_restarter,
        }
    }

    #[cfg(unix)]
    /// 软链现在指向哪里（测试用它当"到底换没换"的唯一判据）。
    fn link_target(layout: &Layout) -> PathBuf {
        std::fs::read_link(&layout.link).expect("软链应存在")
    }

    #[cfg(unix)]
    /// 记一次初始软链目标，用于断言"什么都没换"。
    fn initial_target(h: &Harness) -> PathBuf {
        link_target(&h.layout)
    }

    #[cfg(unix)]
    /// `(dev, ino)`。用来判"这两条路径是不是**同一个文件**"——`hard_link` 的性质不能靠
    /// "内容相同"来推断（两条独立的拷贝内容也相同），必须看 inode。
    fn inode_of(p: &Path) -> (u64, u64) {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(p).unwrap_or_else(|e| panic!("stat {} 失败: {e}", p.display()));
        (m.dev(), m.ino())
    }
    #[cfg(unix)]

    /// 🔴 **主路径**：下载→校验→解压→chmod→落 staging→自检→（无 daemon 也照常继续）→归档→
    /// 提交到 live→软链回读。
    ///
    /// 🔴 **这条测试的核心断言在 D4 之后反转了**（docs/design/37 §2.3）：以前要证明的是
    /// "软链换到了新版本目录"，现在要证明的是**软链目标逐字不变**——live 路径就是 LNP 持久
    /// 记录的键的一半，路径一变就多一条记录、多弹一次窗，那正是这次改动要消灭的东西。
    /// 光断言"live 里是新二进制"是不够的：那对"又换了路径"的实现同样成立。
    #[tokio::test]
    async fn upgrade_happy_path_keeps_the_stable_path_and_only_swaps_in_place() {
        let h = harness("0.9.6");
        let (mgr, state) = mock_manager().await;
        let (gz, sha) = gunzip_ready(&fake_binary("9.9.9"));
        *state.latest.lock().unwrap() = "9.9.9".to_string();
        *state.body.lock().unwrap() = gz;
        *state.sha_header.lock().unwrap() = Some(sha);
        *state.version_header.lock().unwrap() = Some("v9.9.9".to_string()); // 带 v 前缀也要认

        let live = h.layout.live_binary();
        let before = initial_target(&h);
        assert_eq!(before, live, "D4 的稳态：软链本来就该指着 live");
        let old_inode = inode_of(&live);
        let sock = sock_in(&h.home);
        let outcome = run_on(&h, &mgr, LocalVersion::Release("0.9.6".into()), false, false, &sock)
            .perform()
            .await
            .expect("happy path 不该失败");

        match outcome {
            UpdateOutcome::Updated { from, to, .. } => {
                assert_eq!((from.as_str(), to.as_str()), ("0.9.6", "9.9.9"));
            }
            other => panic!("该走升级支，实际: {other:?}"),
        }
        // 🔴 ① **软链目标逐字不变**（D4 的全部目的）
        assert_eq!(
            link_target(&h.layout),
            live,
            "升级后软链必须仍指同一条稳定路径——路径一变，LNP 就多一条记录、多弹一次窗"
        );
        assert_eq!(link_target(&h.layout), before, "逐字比较，不能只是看起来一样");
        // ② live 原地换成了新版本（**换了内容，没换名字**）
        assert_eq!(std::fs::read(&live).unwrap(), fake_binary("9.9.9"), "live 内容必须是新二进制");
        self_check(&live, "9.9.9").await.expect("换完之后 live 必须真的能跑出 9.9.9");
        assert_ne!(inode_of(&live), old_inode, "live 是被 rename 换成新 inode 的，不是原地改写");
        // ③ 旧的那一份被**归档**（升级前 live 的硬链接，回滚靠它）
        let archived = h.layout.archive_binary("0.9.6");
        assert!(archived.exists(), "升级前那份必须归档到 versions/0.9.6/forge：{}", archived.display());
        assert_eq!(
            std::fs::read(&archived).unwrap(),
            fake_binary("0.9.6"),
            "归档的必须是**旧**版本（名字取自 live 自报的版本，不是目标版本号）"
        );
        assert_eq!(inode_of(&archived), old_inode, "归档是硬链接：必须与替换前的 live 同 inode（零拷贝）");
        // ④ 新版本**绝不能**落进版本目录——那正是 D4 要消灭的形态。
        //    ⚠️ 判别力边界（mutation 实测）：把落点换回版本目录的实现同样能让这条照绿，
        //    因为 ⑩ 会把那个文件也删掉。真正抓住它的是下面 `failing_self_check_...` 里
        //    那条"安装根目录不许出现多余目录"。
        assert!(
            !h.layout.versioned_binary("9.9.9").exists(),
            "新二进制落进了 lib/forge/9.9.9/forge：那是旧布局，等于把 LNP 记录又打回每版一变"
        );
        // ⑤ staging 清干净（文件与目录都不留）
        assert!(!h.layout.staging_binary("9.9.9").exists(), "staging 文件必须清掉");
        assert!(!h.layout.staging_dir("9.9.9").exists(), "staging 目录必须清掉");
        // 下载走的是**精确版本**端点，不是 latest 别名（防查询与下载之间被 activate 顶掉，十）
        let hits = state.hits.lock().unwrap().clone();
        assert_eq!(hits.len(), 2, "应当恰好一次 latest + 一次下载，实际: {hits:?}");
        assert!(hits[0] == "latest", "实际: {hits:?}");
        assert!(hits[1].starts_with("download 9.9.9 "), "实际: {hits:?}");
    }
    #[cfg(unix)]

    /// 🔴 校验不过 ⇒ **一个文件都不换**，软链原样。这是最容易写错的一支：
    /// 先落盘再校验的实现同样会让 happy path 通过。
    #[tokio::test]
    async fn sha_mismatch_leaves_link_and_versions_untouched() {
        let h = harness("0.9.6");
        let (mgr, state) = mock_manager().await;
        let (gz, _) = gunzip_ready(&fake_binary("9.9.9"));
        *state.body.lock().unwrap() = gz;
        *state.sha_header.lock().unwrap() = Some("f".repeat(64)); // 故意错的
        *state.version_header.lock().unwrap() = Some("9.9.9".to_string());

        let before = initial_target(&h);
        let err = run_on(&h, &mgr, LocalVersion::Release("0.9.6".into()), false, false, &sock_in(&h.home))
            .perform()
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("sha256 校验不通过"), "实际: {err}");
        assert_eq!(link_target(&h.layout), before, "校验失败绝不能碰软链");
        // D4 后新版本先落 staging（旧断言查的是版本目录，那形态已经不写了 ⇒ 会**恒真**地通过）
        assert!(!h.layout.staging_binary("9.9.9").exists(), "校验失败的产物不该留在 staging 里");
        assert!(!h.layout.staging_dir("9.9.9").exists(), "校验失败的 staging 目录要一起收走");
    }
    #[cfg(unix)]

    /// 响应头缺失（没有 sha256 / 没有 version）⇒ 同样什么都不做。
    /// 断言"头缺失"而不是"内容不对"，是因为**没有期望值的下载看起来是最正常的一次成功**。
    #[tokio::test]
    async fn missing_verification_headers_aborts_without_touching_anything() {
        for (name, with_sha, with_ver) in [
            ("缺 sha256 头", false, true),
            ("缺 version 头", true, false),
        ] {
            let h = harness("0.9.6");
            let (mgr, state) = mock_manager().await;
            let (gz, sha) = gunzip_ready(&fake_binary("9.9.9"));
            *state.body.lock().unwrap() = gz;
            *state.sha_header.lock().unwrap() = with_sha.then_some(sha);
            *state.version_header.lock().unwrap() =
                with_ver.then_some("9.9.9".to_string());
            let before = initial_target(&h);
            let err = run_on(&h, &mgr, LocalVersion::Release("0.9.6".into()), false, false, &sock_in(&h.home))
                .perform()
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("必需的"), "{name} 应报缺头，实际: {err}");
            assert_eq!(link_target(&h.layout), before, "{name}: 不该换软链");
        }
    }
    #[cfg(unix)]

    /// 响应头报的版本 ≠ 请求的那个 ⇒ 中止（中间有人换了内容）。
    #[tokio::test]
    async fn version_header_disagreement_aborts() {
        let h = harness("0.9.6");
        let (mgr, state) = mock_manager().await;
        let (gz, sha) = gunzip_ready(&fake_binary("9.9.9"));
        *state.body.lock().unwrap() = gz;
        *state.sha_header.lock().unwrap() = Some(sha);
        *state.version_header.lock().unwrap() = Some("7.7.7".to_string()); // 说一套做一套
        let before = initial_target(&h);
        let err = run_on(&h, &mgr, LocalVersion::Release("0.9.6".into()), false, false, &sock_in(&h.home))
            .perform()
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("不一致"), "实际: {err}");
        assert_eq!(link_target(&h.layout), before);
    }
    #[cfg(unix)]

    /// 🔴 自检失败 ⇒ 落下来的文件要被收走，且软链不动。
    /// 这一支是"下载的东西跑不起来"的真实形态：没有它，坏二进制会留在盘上并被下次误认为是"已装好"。
    #[tokio::test]
    async fn failing_self_check_removes_the_staged_binary_and_keeps_old_link() {
        let h = harness("0.9.6");
        let (mgr, state) = mock_manager().await;
        // sha/版本都"对"，但脚本自己非零退出
        let (gz, sha) = gunzip_ready(&fake_binary_broken());
        *state.body.lock().unwrap() = gz;
        *state.sha_header.lock().unwrap() = Some(sha);
        *state.version_header.lock().unwrap() = Some("9.9.9".to_string());
        let before = initial_target(&h);
        let err = run_on(&h, &mgr, LocalVersion::Release("0.9.6".into()), false, false, &sock_in(&h.home))
            .perform()
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("退出码非零"), "实际: {err}");
        // D4 后自检不过删的是 staging（文档 §2.3.4 ④：删 staging/<version>/）
        assert!(!h.layout.staging_binary("9.9.9").exists(), "自检不过的产物必须收走");
        assert!(!h.layout.staging_dir("9.9.9").exists(), "自检不过的 staging 目录要一起收走");
        assert_eq!(link_target(&h.layout), before, "现用的仍是旧版本");
        // 🔴 而且 live **必须原封不动**：这一支最危险的写法是"先把 live 覆盖掉再自检"
        // （文档 §2.3.4 开头点名的那个危险写法），它会留下一个跑不起来的 live + 一条死链。
        self_check(&h.layout.live_binary(), "0.9.6")
            .await
            .expect("自检失败时 live 必须仍是能跑的旧版本");
        assert!(
            !h.layout.versions_dir().exists(),
            "自检就失败了，不该已经动过归档（归档必须排在自检之后）"
        );
        // 🔴 这一条才是"落点走错地方"的唯一判别力所在（mutation 实测：把 staging 换成版本目录
        // 之后，本测试里其它断言**全部照绿**——因为 ⑩ 会把那个文件也删掉，只剩一个空目录）。
        // 允许的目录只有 `staging/`（它的空壳是"走过 staging"的痕迹，留着无害）。
        let stray: Vec<String> = entry_names(&h.layout.install_root)
            .into_iter()
            .filter(|n| n != "staging" && h.layout.install_root.join(n).is_dir())
            .collect();
        assert!(
            stray.is_empty(),
            "自检失败后安装根目录里出现了不该有的目录（版本目录形态的残留）: {stray:?}"
        );
    }
    #[cfg(unix)]

    /// 🔴 **daemon 超时 = 整体失败，不换软链**（九.3 明写"不能反正等了就当它好了"）。
    /// 用"会应答 stop 但永不退出"的假 daemon 复现——真 daemon 卡住没法在 CI 里稳定造，
    /// 而这个假对象恰好只需要满足"应答了、还在"这两个条件。
    #[tokio::test]
    async fn daemon_that_never_exits_aborts_the_swap_and_says_the_old_one_is_still_live() {
        let h = harness("0.9.6");
        let (mgr, state) = mock_manager().await;
        let (gz, sha) = gunzip_ready(&fake_binary("9.9.9"));
        *state.body.lock().unwrap() = gz;
        *state.sha_header.lock().unwrap() = Some(sha);
        *state.version_header.lock().unwrap() = Some("9.9.9".to_string());
        let before = initial_target(&h);

        let sock = sock_in(&h.home);
        let stub = stub_daemon_that_stays(sock.clone()).await;
        // 等 socket 可见（bind 已经在 spawn 前同步做过，这里只是消除竞态）
        assert!(socket_reachable(&sock).await, "假 daemon 应该已经能连上");

        let outcome = run_on(&h, &mgr, LocalVersion::Release("0.9.6".into()), false, false, &sock)
            .perform()
            .await
            .expect("daemon 卡住是「暂时性中止」，不是基础设施故障，不该 Err");
        // 断言变体而不只是文案：这一支是全实现里唯一会走到 NotReady 的地方，退化成
        // Err⇒Infra(3) 的话，脚本按码分支时会把"处理掉 daemon 再试"误读成"命令本身坏了"。
        let UpdateOutcome::AbortedTransient(msg) = &outcome else {
            panic!("该走暂时性中止，实际: {outcome:?}")
        };
        assert_eq!(outcome.exit_code(), ExitCode::NotReady);
        assert!(msg.contains("没有退出"), "实际: {msg}");
        assert!(msg.contains("中止本次更新") || msg.contains("没有换软链"), "要说明什么都没换，实际: {msg}");
        assert!(msg.contains("forge daemon status"), "要给出下一步能照做的动作，实际: {msg}");
        assert_eq!(link_target(&h.layout), before, "daemon 卡住时绝不能换软链");
        stub.abort();
        let _ = std::fs::remove_file(&sock);
    }
    #[cfg(unix)]

    /// daemon 正常退出（socket 变得不可连接）⇒ 更新继续。
    /// 这条是上一条的反面，缺了它"永远在超时"的实现也能通过——不，那条会红，但**反过来**
    /// "收到 ack 就直接换"的笨实现能同时通过上一条失败、这一条成功，所以两半都得在。
    #[tokio::test]
    async fn daemon_that_exits_after_ack_lets_the_update_finish() {
        let h = harness("0.9.6");
        let (mgr, state) = mock_manager().await;
        let (gz, sha) = gunzip_ready(&fake_binary("9.9.9"));
        *state.body.lock().unwrap() = gz;
        *state.sha_header.lock().unwrap() = Some(sha);
        *state.version_header.lock().unwrap() = Some("9.9.9".to_string());
        let sock = sock_in(&h.home);
        let stub = stub_daemon_that_exits(sock.clone()).await;

        let outcome = run_on(&h, &mgr, LocalVersion::Release("0.9.6".into()), false, false, &sock)
            .perform()
            .await
            .expect("daemon 正常退出就该完成更新");
        assert!(matches!(outcome, UpdateOutcome::Updated { .. }), "实际: {outcome:?}");
        // D4：目标路径是稳定的 live，不是"每版一换"的版本目录
        assert_eq!(link_target(&h.layout), h.layout.live_binary());
        self_check(&h.layout.live_binary(), "9.9.9").await.expect("live 上应当是 9.9.9");
        stub.abort();
    }
    #[cfg(unix)]
    /// 🔴 **本次改动的核心行为**：升级前 daemon 确实在跑（`stop_daemon_and_wait` 报
    /// `Stopped`）⇒ 换链、回读校验通过之后必须把它重新拉起来——而且传给
    /// `DaemonRestarter::restart` 的必须是**新**二进制（live 路径），不是旧的 `h.exe`。
    #[tokio::test]
    async fn daemon_running_before_upgrade_triggers_restart_with_the_new_binary() {
        let h = harness("0.9.6");
        let (mgr, state) = mock_manager().await;
        let (gz, sha) = gunzip_ready(&fake_binary("9.9.9"));
        *state.body.lock().unwrap() = gz;
        *state.sha_header.lock().unwrap() = Some(sha);
        *state.version_header.lock().unwrap() = Some("9.9.9".to_string());
        let sock = sock_in(&h.home);
        let stub = stub_daemon_that_exits(sock.clone()).await;
        let restarter = RecordingDaemonRestarter::default();

        let outcome = run_on_with_restarter(
            &h,
            &mgr,
            LocalVersion::Release("0.9.6".into()),
            false,
            false,
            &sock,
            &restarter,
        )
        .perform()
        .await
        .expect("daemon 正常退出、重启也成功 ⇒ 更新照常完成");

        let UpdateOutcome::Updated { daemon_restart, .. } = &outcome else {
            panic!("该走升级支，实际: {outcome:?}")
        };
        assert_eq!(*daemon_restart, DaemonRestart::Restarted, "升级前在跑 ⇒ 必须尝试重启且报成功");
        let calls = restarter.calls();
        assert_eq!(calls.len(), 1, "只该拉起一次：{calls:?}");
        assert_eq!(calls[0].0, sock, "必须冲着同一个 IPC 端点拉");
        assert_eq!(
            calls[0].1,
            h.layout.live_binary(),
            "必须传**新**二进制（live 路径），不是升级前那个旧 exe：{calls:?}"
        );
        // 🔴 D4 的稳态是"live 路径本身不换"（`h.exe` 一开始就是这条路径），所以光比路径
        // 证明不了"传的是新二进制"——真正要证明的是**内容**：调用 restart 时 live 上已经是
        // 换完之后的新版本（提交发生在停 daemon 之后、拉起之前，见 perform_update_inner
        // ⑦.5→⑦→⑨ 的顺序），不是还没被替换的旧内容。
        self_check(&calls[0].1, "9.9.9")
            .await
            .expect("拉起时传的路径上必须已经是新二进制，不是升级前那份旧内容");
        stub.abort();
    }
    #[cfg(unix)]
    /// 升级前 daemon 本来就没在跑（`WasNotRunning`）⇒ 不替用户凭空开一个新习惯：
    /// `DaemonRestarter::restart` 一次都不该被调用。
    #[tokio::test]
    async fn daemon_not_running_before_upgrade_never_triggers_restart() {
        let h = harness("0.9.6");
        let (mgr, state) = mock_manager().await;
        let (gz, sha) = gunzip_ready(&fake_binary("9.9.9"));
        *state.body.lock().unwrap() = gz;
        *state.sha_header.lock().unwrap() = Some(sha);
        *state.version_header.lock().unwrap() = Some("9.9.9".to_string());
        // 不起任何假 daemon：sock 路径连不上 ⇒ `stop_daemon_and_wait` 报 `WasNotRunning`。
        let sock = sock_in(&h.home);
        let restarter = RecordingDaemonRestarter::default();

        let outcome = run_on_with_restarter(
            &h,
            &mgr,
            LocalVersion::Release("0.9.6".into()),
            false,
            false,
            &sock,
            &restarter,
        )
        .perform()
        .await
        .expect("没有 daemon 在跑不该让升级失败");

        let UpdateOutcome::Updated { daemon_restart, .. } = &outcome else {
            panic!("该走升级支，实际: {outcome:?}")
        };
        assert_eq!(*daemon_restart, DaemonRestart::NotAttempted, "升级前没在跑 ⇒ 不该尝试重启");
        assert!(restarter.calls().is_empty(), "不该调用重启策略：{:?}", restarter.calls());
    }
    #[cfg(unix)]
    /// 🔴 重启失败**不能**把这次升级判失败——二进制已经落盘、软链也回读校验过了，真正的
    /// 升级已经完成。这里只留一句能看见的警告，退出码仍是 `Success`。
    #[tokio::test]
    async fn daemon_restart_failure_does_not_fail_the_upgrade_but_warns() {
        let h = harness("0.9.6");
        let (mgr, state) = mock_manager().await;
        let (gz, sha) = gunzip_ready(&fake_binary("9.9.9"));
        *state.body.lock().unwrap() = gz;
        *state.sha_header.lock().unwrap() = Some(sha);
        *state.version_header.lock().unwrap() = Some("9.9.9".to_string());
        let sock = sock_in(&h.home);
        let stub = stub_daemon_that_exits(sock.clone()).await;
        let restarter = RecordingDaemonRestarter::failing("拉起后仍连接失败（重试 10 次）");

        let outcome = run_on_with_restarter(
            &h,
            &mgr,
            LocalVersion::Release("0.9.6".into()),
            false,
            false,
            &sock,
            &restarter,
        )
        .perform()
        .await
        .expect("daemon 重启失败不该让整次升级返回 Err");

        assert_eq!(outcome.exit_code(), ExitCode::Success, "二进制已经换好，退出码必须仍是成功");
        let UpdateOutcome::Updated { daemon_restart, .. } = &outcome else {
            panic!("该走升级支，实际: {outcome:?}")
        };
        let DaemonRestart::Failed(reason) = daemon_restart else {
            panic!("该报重启失败，实际: {daemon_restart:?}")
        };
        assert!(reason.contains("拉起后仍连接失败"), "必须带上真实失败原因：{reason}");

        // 渲染层：警告必须落到 stderr，且**不受 `--quiet` 抑制**（约束⑥同款：可见但不改结论）。
        for quiet in [false, true] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let code = render_update_outcome(&outcome, quiet, &mut stdout, &mut stderr);
            assert_eq!(code, ExitCode::Success, "quiet={quiet}");
            let stderr = String::from_utf8(stderr).unwrap();
            assert!(
                stderr.contains("daemon 未能重新启动"),
                "quiet={quiet}: 警告必须可见，实际 stderr: {stderr:?}"
            );
            assert!(
                stderr.contains("forge daemon start"),
                "quiet={quiet}: 必须给出下一步能照做的动作，实际 stderr: {stderr:?}"
            );
        }
        stub.abort();
    }

    /// 没在跑的 daemon **不是错误**：全新装好、从没触发过自动拉起的机器是最常见的一种。
    #[tokio::test]
    async fn absent_daemon_is_not_a_failure() {
        let dir = short_temp_dir("upd-no-daemon");
        let sock = dir.join("definitely-absent.sock");
        let state = stop_daemon_and_wait(&sock, Duration::from_millis(200)).await.unwrap();
        assert_eq!(state, DaemonStop::WasNotRunning);
    }
    #[cfg(unix)]

    /// 真正的"残留 socket 文件"（daemon 被 kill -9 后没人清理）：文件是个 socket，但没人在
    /// 听 ⇒ `connect` 得到 ECONNREFUSED，含义是"没在跑"。判成"卡住"会让这台机器**永远升不了级**
    /// （每次 update 都卡在等一个不存在的进程退出）。
    ///
    /// ⚠️ fixture 必须是**真 socket**：我上一版往这个路径写了个普通文件，那得到的是
    /// `ENOTSOCK`，测的根本不是"残留 socket"这件事——一个错的 fixture 会让错误的实现通过。
    ///
    /// 【unix-only】"残留 socket 文件"这个概念本身只存在于 unix：命名管道是内核对象，
    /// 最后一个句柄关闭时就消失，不存在"文件在、监听者已销毁"这种形态（见
    /// `daemon/windows_transport.rs` 文件头第 1 条）。
    #[cfg(unix)]
    #[tokio::test]
    async fn genuine_stale_socket_counts_as_not_running_not_as_hang() {
        let dir = short_temp_dir("upd-stale-sock");
        let sock = dir.join("stale.sock");
        // bind 之后**正常 drop**：std 的 UnixListener 只关 fd、不会去 unlink 路径，
        // 于是留下"文件在、监听者已销毁"的形态——daemon 被 kill -9 之后就是这个样子。
        // ⚠️ 先前我用 `mem::forget` 留住 fd，那等于监听者还活着，connect 当然成功——
        // 是 fixture 造错了对象，不是实现错。（ECONNREFUSED 由 python 侧对照核实过。）
        let listener = std::os::unix::net::UnixListener::bind(&sock).expect("bind 真 socket");
        drop(listener);
        assert!(sock.exists(), "fixture 没造出残留 socket（std 若哪天改成 drop 时 unlink，这条要换个造法）");
        let state = stop_daemon_and_wait(&sock, Duration::from_millis(200)).await.unwrap();
        // 🔴 断言的是**性质**而不是具体分支：`WasNotRunning`（第一次 connect 就被拒）和
        // `Stopped`（连上了→等不到应答→轮询确认已不可连接）在这条路径上都是正确答案，
        // 区别只是内核把那个"文件在、监听者已销毁"的 socket 拆到哪一步了。
        // 我上一版写的是 `assert_eq!(state, WasNotRunning)`，在满载跑整套时**真的会偶发红**
        // （复现到一次 `left: Stopped`）——那是 fixture 在跟内核拆除竞态，不是实现的缺陷。
        // 把它写回精确等值 = 制造一条 flaky 测试；真正的不变量是下面这两句：
        // **不许挂死、不许报错**（挂死就是把一次 `forge update` 永久卡在一个不存在的进程上）。
        assert!(
            matches!(state, DaemonStop::WasNotRunning | DaemonStop::Stopped),
            "残留 socket 必须被认定为「已经不在了」（两种认定方式都算），实际: {state:?}"
        );
    }

    /// 🔴 反过来那一半：**认不出的错误一律当"还活着"**（⇒ 等不到就中止，绝不换软链）。
    /// 路径上是个普通文件（ENOTSOCK）是这一支最容易真实遇到的形态。fail-open 的方向
    /// 只能是"什么都不改"，不能是"当它停了"——team-lead 转来的那条 daemon status 恒退 0
    /// 就是 fail-open 反了方向的同款事故。
    #[tokio::test]
    async fn unrecognized_socket_error_is_treated_as_alive_and_aborts_the_swap() {
        let dir = short_temp_dir("upd-not-a-socket");
        let path = dir.join("regular-file");
        std::fs::write(&path, "not a socket".as_bytes()).unwrap();
        assert!(socket_reachable(&path).await, "判不出来的错误必须算「还活着」");
        let err = stop_daemon_and_wait(&path, Duration::from_millis(200))
            .await
            .expect_err("判不出来时不许当成已停，必须中止");
        let msg = err.to_string();
        // 走的是"第一次连接就认不出错误 ⇒ 直接中止"这条支，不必等满超时（更快也更准确）。
        assert!(msg.contains("无法判断 daemon 是否在跑"), "实际: {msg}");
        assert!(msg.contains("按「还没停」处理"), "要说明保守方向，实际: {msg}");
        assert!(!msg.contains("WasNotRunning"), "绝不能报成没在跑，实际: {msg}");
    }
    /// 换完软链的回读校验（shell 侧实现额外加的那一层）：不一致必须报失败。
    #[test]
    #[cfg(unix)]
    fn link_readback_verification_catches_a_wrong_target() {
        let dir = short_temp_dir("upd-readlink");
        let link = dir.join("bin/forge");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        let want = dir.join("9.9.9/forge");
        std::fs::create_dir_all(want.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(dir.join("someone-elses/forge"), &link).unwrap();
        let err = verify_link_points_at(&link, &want).unwrap_err().to_string();
        assert!(err.contains("回读不一致"), "实际: {err}");
        assert!(err.contains("停止继续"), "要明说不再往下走，实际: {err}");
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&want, &link).unwrap();
        verify_link_points_at(&link, &want).expect("指向正确时必须通过");
    }
    #[cfg(unix)]

    /// 开发构建：默认跳过 ⇒ **连下载请求都不该发**（只问一次 latest 就返回）。
    /// 这条把九.2 第 1 支保护成"什么都不发生"，而不是"发生完了再告诉你不该发生"。
    #[tokio::test]
    async fn dev_build_skips_before_any_download_and_its_message_carries_the_raw_version() {
        let h = harness("0.9.6");
        let (mgr, state) = mock_manager().await;
        let before = initial_target(&h);
        let outcome = run_on(
            &h,
            &mgr,
            LocalVersion::Dev("v0.9.6-3-g3641187-dirty".into()),
            false,
            false,
            &sock_in(&h.home),
        )
        .perform()
        .await
        .expect("开发构建跳过不该是错误");
        let UpdateOutcome::NothingToDo(msg) = outcome else { panic!("应走跳过支: {outcome:?}") };
        assert!(msg.contains("开发构建"), "实际: {msg}");
        assert!(msg.contains("v0.9.6-3-g3641187-dirty"), "文案必须原样回显用户的版本串，实际: {msg}");
        assert!(msg.contains("--force"), "要指出下一步能怎么办，实际: {msg}");
        assert_eq!(&state.hits.lock().unwrap()[..], ["latest"], "不该发生任何下载: {:?}", state.hits.lock().unwrap());
        assert_eq!(link_target(&h.layout), before);
    }
    #[cfg(unix)]

    /// 🔴 十/验收点名那条：**本地比 latest 新 ⇒ 只打印警告、不做任何文件替换**；
    /// 而且 `--force` 也不能把它变成替换（force 只属于开发构建那一档）。
    #[tokio::test]
    async fn newer_than_latest_touches_nothing_even_with_force() {
        for force in [false, true] {
            let h = harness("9.9.9");
            let (mgr, state) = mock_manager().await;
            let (gz, sha) = gunzip_ready(&fake_binary("1.0.0"));
            *state.latest.lock().unwrap() = "1.0.0".to_string();
            *state.body.lock().unwrap() = gz;
            *state.sha_header.lock().unwrap() = Some(sha);
            *state.version_header.lock().unwrap() = Some("1.0.0".to_string());
            let before = initial_target(&h);

            let outcome = run_on(
                &h,
                &mgr,
                LocalVersion::Release("9.9.9".into()),
                force,
                false,
                &sock_in(&h.home),
            )
            .perform()
            .await
            .expect("拒绝降级不是错误");
            let UpdateOutcome::NothingToDo(msg) = outcome else {
                panic!("force={force} 时也该只警告，实际: {outcome:?}")
            };
            assert!(msg.contains("不做任何替换"), "force={force}，实际: {msg}");
            assert!(msg.contains("--force-downgrade"), "要给出真要降级时的正确 flag，实际: {msg}");
            assert_eq!(&state.hits.lock().unwrap()[..], ["latest"], "force={force}: 不该下载，实际 {:?}", state.hits.lock().unwrap());
            assert_eq!(link_target(&h.layout), before, "force={force}: 软链不能动");
        }
    }
    #[cfg(unix)]

    /// 显式降级 flag ⇒ 真的换（上面那条的反面，缺了它"永远拒绝"也能全绿）。
    #[tokio::test]
    async fn explicit_downgrade_flag_actually_swaps() {
        let h = harness("9.9.9");
        let (mgr, state) = mock_manager().await;
        let (gz, sha) = gunzip_ready(&fake_binary("1.0.0"));
        *state.latest.lock().unwrap() = "1.0.0".to_string();
        *state.body.lock().unwrap() = gz;
        *state.sha_header.lock().unwrap() = Some(sha);
        *state.version_header.lock().unwrap() = Some("1.0.0".to_string());
        let outcome = run_on(
            &h,
            &mgr,
            LocalVersion::Release("9.9.9".into()),
            false,
            true,
            &sock_in(&h.home),
        )
        .perform()
        .await
        .expect("--force-downgrade 应放行");
        assert!(matches!(outcome, UpdateOutcome::Updated { .. }), "实际: {outcome:?}");
        assert_eq!(link_target(&h.layout), h.layout.live_binary());
        self_check(&h.layout.live_binary(), "1.0.0").await.expect("降级后 live 应当是 1.0.0");
    }
    #[cfg(unix)]

    /// 🔴 位置闸门：不在 `~/.local/lib/forge/` 下 ⇒ **一次网络请求都不发**就拒绝。
    /// 断言"零请求"而不是"报错了"——先闸门后请求才叫闸门，否则开发构建已经把自己的
    /// `~/.local` 改了才发现不该动。
    #[tokio::test]
    async fn unmanaged_location_is_rejected_before_any_request() {
        let (layout, _) = temp_layout_with_exe("0.9.6");
        let outside = short_temp_dir("upd-outside-exe").join("target/debug/forge");
        std::fs::create_dir_all(outside.parent().unwrap()).unwrap();
        std::fs::write(&outside, b"x").unwrap();
        let (mgr, state) = mock_manager().await;
        let outcome = run_on(
            &Harness { layout: layout.clone(), exe: outside, home: layout.install_root.ancestors().nth(2).unwrap().to_path_buf() },
            &mgr,
            LocalVersion::Release("0.9.6".into()),
            false,
            false,
            &layout.link.parent().unwrap().join("nope.sock"),
        )
        .perform()
        .await
        .expect("位置闸门是用法拒绝（Usage），不是基础设施故障（Infra）");
        let UpdateOutcome::RefusedUsage(msg) = &outcome else {
            panic!("该走用法拒绝，实际: {outcome:?}")
        };
        assert_eq!(outcome.exit_code(), ExitCode::Usage, "重试同一条命令永远不会变好");
        assert!(msg.contains("不在自更新管理的位置"), "实际: {msg}");
        assert!(msg.contains("拒绝执行"), "要明说拒绝了，实际: {msg}");
        assert!(state.hits.lock().unwrap().is_empty(), "位置闸门之前不该有请求: {:?}", state.hits.lock().unwrap());
    }

    // ── `--check` / `--quiet`（design/37 §3.8）────────────────────────────────────
    //
    // 🔴 这一组要钉住的**不是六个字符串长什么样**（那是 `token_line` 自己的事，一条纯函数
    //    用例就够），而是**每一格由哪条输入产生**——尤其：
    //    ① 闸门那两格必须由**真实的判据函数**产生（不是重写一遍判据）；
    //    ② 一台换不动自己的机器，即使 manager 上有更新的版本，也绝不输出 `update_available`；
    //    ③ `Downgrade` 归 `manager_behind`（归错格是**语义相反**的错）。

    /// 闸门 → token 的**整条链**，用真实判据喂进去（不是把判据重写一遍再断言）。
    ///
    /// 🔴 这条是上一版缺的那个注入点：`unsupported_platform` 原来的判定读的是编译期常量
    /// `std::env::consts::OS`，而能跑测试的宿主永远是受支持的那三个 ⇒ 那一格只能靠人工验。
    /// `gate_check` 把 `os` / `arch` 收成参数之后，"未声明平台"这一格可以在这里被钉住。
    #[cfg(unix)]
    #[test]
    fn check_gate_tokens_come_from_the_real_gate_predicates() {
        let (layout, exe) = temp_layout_with_exe("0.9.6");
        let outside = short_temp_dir("upd-gate-outside").join("target/debug/forge");
        std::fs::create_dir_all(outside.parent().unwrap()).unwrap();
        std::fs::write(&outside, b"x").unwrap();

        // ① 位置闸门：exe 在受管位置内 ⇒ 放行；不在 ⇒ `unmanaged`（且 token 里是安装根目录）。
        assert_eq!(gate_check(&exe, &layout, "macos", "aarch64"), GateOutcome::Pass);
        let unmanaged = gate_check(&outside, &layout, "macos", "aarch64");
        assert!(matches!(unmanaged, GateOutcome::Unmanaged(_)), "实际: {unmanaged:?}");
        assert_eq!(
            gate_check_report(&unmanaged, &layout, "macos", "aarch64"),
            Some(CheckReport::Unmanaged(layout.install_root.clone())),
            "位置闸门那一格必须是 unmanaged，且带安装根目录"
        );
        assert_eq!(
            gate_check_report(&GateOutcome::Pass, &layout, "macos", "aarch64"),
            None,
            "放行时不该有 token"
        );
    }

    /// 🔴 **闸门顺序**：两格同时不过时，**位置闸门必须先于平台闸门**——这条钉的是**顺序**，
    /// 不是某一格的内容。顺序反了的话，同一台机器 `--check` 说 `unsupported_platform`、
    /// 真跑 `forge update` 说"不在受管位置"，**同一个事实两个理由**（§㉞ 那一族：说了但说错了）。
    ///
    /// ⚠️ **它必须单独成一个用例，而且理由烧在名字里**（§㊸ 附则）：这条顺序断言**只由这一条
    /// 承重**（`M-ORDER` 全量只红这里），而"只有一条承重"的加固方式不是再补一条测试，
    /// 是**让它难以被误删**——注释在改测试时容易被漏读，名字改动时反而更容易被看到。
    /// 本文件里 `unsupported_platform_token_keeps_arch_...` 用的就是同一个写法，这里对齐它。
    ///
    /// §118：写成一个"合理但相反"的顺序（先平台后位置），**两格各自的断言都照样通过**
    /// ——它们只验单格 ⇒ 必须有"两格都不过"这个输入才分得开。
    ///
    /// （正对照在哪：平台闸门那两格的 token 形状由上面那条**专用**用例钉，见它的名字——
    /// 本条不重复验它，只验"同时不过时谁赢"。）
    #[cfg(unix)]
    #[test]
    fn gate_order_location_must_precede_platform_when_both_fail() {
        let (layout, _) = temp_layout_with_exe("0.9.6");
        let outside = short_temp_dir("upd-gate-order-outside").join("target/debug/forge");
        std::fs::create_dir_all(outside.parent().unwrap()).unwrap();
        std::fs::write(&outside, b"x").unwrap();

        // 两格同时不过：不在受管位置 **且** 平台未声明。
        let both = gate_check(&outside, &layout, "freebsd", "x86_64");
        assert!(
            matches!(both, GateOutcome::Unmanaged(_)),
            "位置闸门必须排在平台闸门之前（顺序反了会让同一台机器出现两个理由），实际: {both:?}"
        );
    }

    /// 🔴 **测试名里带着"为什么"**（本仓库的既有做法：注释在改测试时容易被漏读，名字更容易
    /// 被看到，所以把理由烧进名字，而不是只写在旁边）：`unsupported_platform` 的载荷必须是
    /// `${os}-${arch}`。
    ///
    /// 平台闸门挡的是**两件不同的事**，而它们的下一步动作完全不同：
    /// ```
    /// 这个 OS 没有自替换机制      ⇒ "换平台"        （freebsd 这类未声明平台）
    /// 这个架构没有发布产物        ⇒ "换机器 / 等产物"（例如 linux-riscv64）
    /// ```
    /// 只带 `os` 就会把两者抹成同一句 `unsupported_platform linux`——无产物的架构看起来像
    /// 整个 OS 不受支持，用户被指向一个**错误的下一步**。这正是 A5 里"换不动的机器要说清
    /// 换不动的原因"那半。
    ///
    /// ⚠️ 本条**替换**了上一版那条断言（它断言的正是错的 `"macos"`，会保护这个错形状：
    /// 将来有人把代码改对，那条断言先红，下一个人很可能把它"修"回去）。
    #[cfg(unix)]
    #[test]
    fn unsupported_platform_token_keeps_arch_else_two_different_causes_collapse_into_one_line() {
        let (layout, exe) = temp_layout_with_exe("0.9.6");

        // ① 自替换闸门：未声明的平台（`self_replace_support_for` 的 Unsupported 支）。
        let unsupported = gate_check(&exe, &layout, "freebsd", "x86_64");
        assert!(matches!(unsupported, GateOutcome::Platform(_)), "实际: {unsupported:?}");
        assert_eq!(
            gate_check_report(&unsupported, &layout, "freebsd", "x86_64"),
            Some(CheckReport::UnsupportedPlatform("freebsd-x86_64".into())),
            "自替换闸门那一支同样要带 arch（两支同形状，消费方才能按同一套解析）"
        );

        // ② 产物闸门：OS 认识但**这个架构没有产物**（`release_platform_for` 的 Err 支）。
        //    `linux` 是受支持的 OS，问题在 `riscv64`——报 `linux` 是错话。
        let no_artifact = gate_check(&exe, &layout, "linux", "riscv64");
        assert!(matches!(no_artifact, GateOutcome::Platform(_)), "实际: {no_artifact:?}");
        let report = gate_check_report(&no_artifact, &layout, "linux", "riscv64")
            .expect("闸门拦下必有 token");
        assert_eq!(
            report,
            CheckReport::UnsupportedPlatform("linux-riscv64".into()),
            "丢掉 arch 的话，'OS 不受支持'与'这个架构没有产物'就分不开了"
        );
        assert_eq!(report.token_line(), "unsupported_platform linux-riscv64");
        // 正对照：受支持平台（含 Intel Mac `macos-x86_64` 与 `linux-aarch64`），闸门**不该**拦
        assert_eq!(gate_check(&exe, &layout, "macos", "x86_64"), GateOutcome::Pass);
        assert_eq!(gate_check(&exe, &layout, "linux", "aarch64"), GateOutcome::Pass);
    }

    /// 🔴 A5 的核心：**换不动自己的机器，即使 manager 上有更新的版本，也不得报 update_available**。
    ///
    /// 用**真实判据**喂进闸门（本地 `0.9.6` < latest `9.9.9`，本来会判成 `Upgrade`），
    /// 断言闸门那一格赢，而且它与 `update_available` **是不同类型**——所以"闸门不过却报有新版本"
    /// 在类型上就表达不出来（§㊽ 第 3 档），不靠谁记得。
    /// 对"更笨的实现"（只看版本号就下结论）有判别力（§㊸）。
    #[cfg(unix)]
    #[test]
    fn a_machine_that_cannot_update_is_never_told_update_available() {
        let (layout, _) = temp_layout_with_exe("0.9.6");
        let outside = short_temp_dir("upd-cannot-outside").join("target/debug/forge");
        std::fs::create_dir_all(outside.parent().unwrap()).unwrap();
        std::fs::write(&outside, b"x").unwrap();

        // 版本那一格**确实**会判成"有新版本"——否则这条用例什么都没在测。
        let would_upgrade = CheckReport::from_action(&Action::Upgrade {
            from: "0.9.6".into(),
            to: "9.9.9".into(),
        });
        assert_eq!(would_upgrade, CheckReport::UpdateAvailable("9.9.9".into()));

        // 但闸门先说话，而这台机器过不去。
        let gate = gate_check(&outside, &layout, "macos", "aarch64");
        let report = gate_check_report(&gate, &layout, "macos", "aarch64").expect("闸门拦下必有 token");
        assert_eq!(report, CheckReport::Unmanaged(layout.install_root.clone()));
        assert_ne!(
            report,
            CheckReport::UpdateAvailable("9.9.9".into()),
            "一台换不动自己的机器报 update_available 是**一句错话**"
        );
        assert!(report.token_line().starts_with("unmanaged "), "实际: {}", report.token_line());
    }

    #[cfg(unix)]
    /// `--check` 那一侧的 `UpdateArgs`（本地版本由用例显式传，见 `check_report`）。
    fn check_args(force: bool, force_downgrade: bool) -> UpdateArgs {
        UpdateArgs {
            manager_url: None,
            force,
            force_downgrade,
            check: true,
            quiet: false,
        }
    }

    /// `update_available`：有新版本 **且** 换得动。断言里最要紧的是**没有下发下载请求**。
    ///
    /// ⚠️ 另两条性质是**类型上**的，不靠断言：`check_report` 的参数里既没有 `Layout` 也没有
    /// daemon socket ⇒ "不落版本目录、不停 daemon"它做不到（§㊽ 第 3 档）。
    #[cfg(unix)]
    #[tokio::test]
    async fn check_reports_update_available_without_downloading() {
        let (mgr, state) = mock_manager().await;
        *state.latest.lock().unwrap() = "9.9.9".to_string();
        // 故意**不**给下载端点配 body：真去下载就会拿到空包，下面的断言/后续动作会当场露馅。
        let outcome = check_report(&mgr, &check_args(false, false), &LocalVersion::Release("0.9.6".into()))
            .await
            .expect("--check 不该失败");
        let UpdateOutcome::Check(report) = &outcome else {
            panic!("--check 必须产出 Check，实际: {outcome:?}")
        };
        assert_eq!(report.token_line(), "update_available 9.9.9", "实际: {report:?}");
        assert_eq!(outcome.exit_code(), ExitCode::Success, "--check 恒 0");
        assert_eq!(
            &state.hits.lock().unwrap()[..],
            ["latest"],
            "只该问一次 latest，不能有 download 请求: {:?}",
            state.hits.lock().unwrap()
        );
    }

    /// 四支 `decide()` 的 token。表驱动：几行各自只差两个输入，写成四条用例反而更难读，
    /// 而这条用例的价值恰恰是**几支都在**。
    #[cfg(unix)]
    #[tokio::test]
    async fn check_maps_every_decide_branch_to_its_token() {
        for (label, local, latest, force_downgrade, expect) in [
            ("up_to_date", LocalVersion::Release("9.9.9".into()), "9.9.9", false, "up_to_date 9.9.9"),
            (
                "manager_behind",
                LocalVersion::Release("10.0.0".into()),
                "9.9.9",
                false,
                "manager_behind 10.0.0 9.9.9",
            ),
            (
                "dev_build",
                LocalVersion::Dev("v0.9.6-3-g3641187".into()),
                "9.9.9",
                false,
                "dev_build v0.9.6-3-g3641187",
            ),
            // 🔴 `Downgrade`（`--force-downgrade` + 本地更新）**也归 manager_behind**：
            //    带这个 flag 问 `--check`，答案仍然是"本地比 manager 新"，不是"有新版本可升"。
            (
                "downgrade 归 manager_behind 而不是 update_available",
                LocalVersion::Release("10.0.0".into()),
                "9.9.9",
                true,
                "manager_behind 10.0.0 9.9.9",
            ),
        ] {
            let (mgr, state) = mock_manager().await;
            *state.latest.lock().unwrap() = latest.to_string();
            let outcome = check_report(
                &mgr,
                &check_args(false, force_downgrade),
                &local,
            )
            .await
            .unwrap_or_else(|err| panic!("{label}: --check 不该失败: {err:#}"));
            let UpdateOutcome::Check(report) = &outcome else {
                panic!("{label}: 必须产出 Check，实际: {outcome:?}")
            };
            assert_eq!(report.token_line(), expect, "{label}");
            assert_eq!(outcome.exit_code(), ExitCode::Success, "{label}: --check 恒 0");
            assert_eq!(&state.hits.lock().unwrap()[..], ["latest"], "{label}: 只该问 latest");
        }
    }

    /// 🔴 错误路径**不适用"恒 0"**：manager 连不上是**检查失败**，不是"查到某个状态"。
    /// 为了凑恒 0 把错误吞掉、打一行空 token，等于把一次失败的查询汇报成一次成功的查询。
    ///
    /// 这里用一条必然连不上的地址（回环高位端口，没有任何东西在听）跑真实的传输路径。
    #[tokio::test]
    async fn check_transport_failure_is_an_error_not_a_token() {
        let mgr = ManagerClient::new("http://127.0.0.1:1/".to_string());
        let err = check_report(&mgr, &check_args(false, false), &LocalVersion::Release("0.9.6".into()))
            .await
            .expect_err("连不上 manager 必须是错误，不能变成一格 token");
        // 只断言"是错误"（不是某个具体文案）：文案由传输层决定，钉死它会把这条用例变成
        // 传输层实现的复述。真正要钉的是**它没有变成 `Ok(Check(...))`**。
        assert!(!format!("{err:#}").is_empty(), "错误要带得上上下文，实际: {err:?}");
    }

    /// 六个 token 的**格式**（design/37 §3.8 那张表逐字）。纯函数，任何平台都跑。
    #[test]
    fn check_token_table_matches_the_design_line_for_line() {
        for (report, expect) in [
            (CheckReport::UpdateAvailable("0.15.0".into()), "update_available 0.15.0"),
            (CheckReport::UpToDate("0.15.0".into()), "up_to_date 0.15.0"),
            (CheckReport::DevBuild("v0.9.6-3-g3641187-dirty".into()), "dev_build v0.9.6-3-g3641187-dirty"),
            (
                CheckReport::ManagerBehind { local: "10.0.0".into(), latest: "9.9.9".into() },
                "manager_behind 10.0.0 9.9.9",
            ),
            (CheckReport::Unmanaged(PathBuf::from("/home/u/.local/lib/forge")), "unmanaged /home/u/.local/lib/forge"),
            (
                CheckReport::UnsupportedPlatform("freebsd-x86_64".into()),
                "unsupported_platform freebsd-x86_64",
            ),
        ] {
            assert_eq!(report.token_line(), expect);
            assert!(!report.token_line().contains('\n'), "token 必须是**一行**: {expect}");
        }
    }

    /// `--quiet` 要盖住**两条通路**：进度行（`TerminalProgress::stderr()`）与成功输出
    /// （`render_update_outcome`）。
    ///
    /// 🔴 进度行那条只在 tty 上写，测试里天然看不见 ⇒ "有人漏了 `--quiet`"不会自然变红。
    /// 所以这里直接钉**选择本身**：删掉 `args.quiet` 这个判断，本用例当场红。
    #[test]
    fn quiet_silences_the_progress_path_too_not_just_the_success_line() {
        let base = UpdateArgs {
            manager_url: None,
            force: false,
            force_downgrade: false,
            check: false,
            quiet: false,
        };
        assert!(!update_progress_is_silent(&base), "不传 --quiet 时进度行照常走终端");
        assert!(
            update_progress_is_silent(&UpdateArgs { quiet: true, ..base }),
            "--quiet 必须让进度行走空 sink"
        );
    }

    /// `--check` 的输出形态：stdout **恰好一行** token、stderr 干净、退出码 0。
    /// `--quiet` 那一格单独钉住：它抑制的是**更新路径**上的进度行与成功输出，
    /// **不抑制 token**——token 是这次查询的结果本身，抑制了它 `--check --quiet` 就成了一条
    /// 什么都不输出却恒 0 的命令（那是把查询做成静默默认，过不了 §㊽）。
    #[test]
    fn check_prints_exactly_one_token_on_stdout_and_quiet_does_not_swallow_it() {
        for quiet in [false, true] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let code = render_update_outcome(
                &UpdateOutcome::Check(CheckReport::UpdateAvailable("0.15.0".into())),
                quiet,
                &mut stdout,
                &mut stderr,
            );
            assert_eq!(code, ExitCode::Success, "quiet={quiet}");
            assert_eq!(
                String::from_utf8(stdout).unwrap(),
                "update_available 0.15.0\n",
                "quiet={quiet}: stdout 必须恰好是那一行 token"
            );
            assert!(stderr.is_empty(), "quiet={quiet}: token 不走 stderr");
        }

        // 另一半（`--quiet` 真的在抑制别的输出）：成功结论静音、失败照打。
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        render_update_outcome(
            &UpdateOutcome::NothingToDo("已是最新：forge 0.15.0".into()),
            true,
            &mut stdout,
            &mut stderr,
        );
        assert!(stdout.is_empty(), "--quiet 要抑制成功输出");
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        render_update_outcome(
            &UpdateOutcome::RefusedUsage("不在自更新管理的位置".into()),
            true,
            &mut stdout,
            &mut stderr,
        );
        assert!(
            String::from_utf8(stderr).unwrap().contains("不在自更新管理的位置"),
            "--quiet 只留非零退出码的**信息**，不是把失败也静音"
        );
    }

    /// manager 的确定性否决在 `--check` 下**也不变成 0**：走既有退出码表 + stderr。
    #[test]
    fn check_rejection_keeps_the_shared_exit_code_and_says_it_on_stderr() {
        let outcome = UpdateOutcome::Rejected {
            stage: "latest",
            rejected: crate::api::Rejected {
                http_status: Some(503),
                code: Some("RELEASE_STORE_EMPTY".to_string()),
                message: "empty".into(),
                retryable: None,
            },
        };
        assert_ne!(outcome.exit_code(), ExitCode::Success, "检查失败不能被汇报成恒 0");
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = render_update_outcome(&outcome, false, &mut stdout, &mut stderr);
        assert_eq!(code, outcome.exit_code());
        assert!(stdout.is_empty(), "错误不该在 stdout 上打 token");
        assert!(
            !String::from_utf8(stderr).unwrap().is_empty(),
            "错误必须有一条给人看的话落到 stderr"
        );
    }

    /// 🔴 锁必须走**安装核心那套协议**（O_EXCL + 内容 pid + 只删自己的），而且要能拦住
    /// "内容是一个还活着的 pid"的锁文件——那正是 shell 入口留下锁的样子。只测"第二次拿不到"
    /// 是不够的：flock 实现同样能过，而它对 shell 留的锁文件**完全无感**（flock 只看 fd）。
    #[test]
    fn update_lock_uses_the_installers_protocol_not_just_flock() {
        let dir = short_temp_dir("upd-proto-lock");
        let path = dir.join(".update.lock");

        // ① 模拟"另一个活着的进程持有锁"：文件内容写一个确定活着的 pid（本测试进程自己）。
        std::fs::write(&path, format!("{}\n", std::process::id())).unwrap();
        let busy = acquire_update_lock(&path).unwrap().expect_err("活着的 pid 必须挡住");
        match busy {
            LockBusy::Occupied { pid } => assert_eq!(
                pid.as_deref(),
                Some(std::process::id().to_string().as_str()),
                "要把持有者 pid 报给用户，实际: {pid:?}"
            ),
            other => panic!("活着的 pid 不该被判成残留: {other:?}"),
        }
        assert!(path.exists(), "被占用时不许动这个文件（删了就等于放行两个安装同时改文件）");

        // ② 残留（pid 已死）：**报错并给出可照抄的 rm，但不自动删**。
        let dead = {
            let mut child = std::process::Command::new("/usr/bin/true").spawn().expect("起子进程");
            let pid = child.id().to_string();
            drop(child.wait());
            pid
        };
        assert_eq!(probe_pid(&dead), PidLiveness::Dead, "fixture 没拿到一个已退出的 pid");
        std::fs::write(&path, format!("{dead}\n")).unwrap();
        let stale = acquire_update_lock(&path).unwrap().expect_err("残留锁也要拒绝本次更新");
        assert_eq!(stale, LockBusy::Stale { pid: dead.clone() }, "实际: {stale:?}");
        assert!(path.exists(), "不许自动清理残留（安装核心同一个决定，理由抄在实现上）");

        // ③ 人清掉之后能正常拿到，并且**内容是本进程 pid**（格式要跟 shell 一致，
        //    否则另一边读不出来，第 ① ② 两步的判断对 shell 就是不可见的）。
        std::fs::remove_file(&path).unwrap();
        let lock = acquire_update_lock(&path).unwrap().expect("清掉残留后应该能拿到");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap().trim(),
            std::process::id().to_string(),
            "锁内容必须是本进程 pid（shell 靠 kill -0 判活）"
        );
        // ④ 拿着的时候第二个拿不到；释放后能拿到，且**只删自己那把**。
        assert!(acquire_update_lock(&path).unwrap().is_err(), "同一时刻只能有一个持有者");
        drop(lock);
        assert!(!path.exists(), "释放必须删掉文件（否则下次永远被自己挡住）");
        assert!(acquire_update_lock(&path).unwrap().is_ok(), "释放后应可重入");
    }

    // ── 跨实现互斥：跟**队友真实的 shell 函数**互相挡（不是自己造个文件自己读）──────────
    //
    // 【为什么这批测试必须存在】design/24 §9.3 这把锁的全部意义是"安装脚本与 `forge update`
    // 不撞车"。两侧用的是**同一套文件协议**（O_EXCL 创建 + 内容写 pid + 只删自己的），
    // 而"我这边读得懂自己写的格式"对这件事零证明力——真正的风险是两边格式悄悄差一点
    // （换行、大小写、多一个字段），那种差异不会报错，只会让两边**都以为自己拿到了锁**。
    // ⇒ 唯一有效的测法是：一边真的去挡另一边。
    //
    // 【为什么断言文案+文件状态，不只断言退出码】我在手动验证的第一版上踩过：awk 从函数
    // 中间切了片段、`forge_die` 没定义、subshell 里 `$HOME` 是空的，结果 shell 回的是
    // 127「command not found」——而我那行判定是"非 0 = 挡住了"，于是坏掉的探针输出和一个
    // 成功的结论完全同形。所以现在：① source 仓库里真实的那份文件（不切片、不复制）；
    // ② 用**环境变量**传 HOME/路径，避开引号与空格；③ 断言的是拒绝**文案**、报出的 **pid**、
    // 以及"不许删别人的锁"这个文件状态；退出码只作为额外的第三个断言，不当主判据。

    /// `install-core.sh` 的路径。**存在性必须断言**——找不到就静默 skip 的测试，
    /// 等于把"两边不互斥"这个真实缺陷伪装成"测试通过了"。
    fn install_core_path() -> PathBuf {
        let p = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../forge-cc-plugin/skills/forge/install-core.sh");
        let p = p.canonicalize().unwrap_or(p);
        assert!(
            p.is_file(),
            "没找到安装核心 {p:?}——这批跨实现测试失去意义，宁可失败也不要跳过"
        );
        p
    }

    /// 用 `/bin/sh` source 真实实现，调用它自己的 `forge_lock_acquire`。
    /// 返回 `(退出码, stdout, stderr)`；`forge_die` 走 stderr 且 `exit 1`。
    fn shell_lock_acquire(home: &Path) -> (Option<i32>, String, String) {
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            // 只有函数定义、顶层无副作用（核过）⇒ source 安全。HOME 与路径都走 env，
            // 不在命令行里拼引号——路径含空格时拼引号写法会静默改变行为。
            .arg(r#"HOME="$FORGE_TEST_HOME"; . "$FORGE_TEST_CORE"; forge_lock_acquire"#)
            .env("FORGE_TEST_HOME", home)
            .env("FORGE_TEST_CORE", install_core_path())
            .output()
            .expect("起 /bin/sh 跑安装核心的 forge_lock_acquire 失败");
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    /// 🔴 **方向 B**：Rust 真的持有锁（内容=本进程 pid，活的），安装脚本必须认得并拒绝。
    fn rust_side_holds_lock(home: &Path) -> std::path::PathBuf {
        let layout = Layout::from_home(home);
        let path = layout.lock_path();
        let lock = acquire_update_lock(&path)
            .expect("Rust 侧拿锁不该 IO 失败")
            .expect("空目录里 Rust 应该能拿到锁");
        // 故意不让它在这里 drop：模拟"另一次安装正在跑"。用 Box::leak 把 guard 留在堆上，
        // 测试结束进程还在、pid 还活着、锁文件还在——正是我们要给对方判的那个状态。
        std::mem::forget(lock);
        path
    }

    #[test]
    fn install_script_refuses_a_lock_held_by_rust_and_never_steals_it() {
        let home = short_temp_dir("upd-xproc-rust-holds");
        let path = rust_side_holds_lock(&home);
        let own_pid = std::process::id().to_string();
        // 原始事实：Rust 写的锁内容就是"一行 pid"，与 shell 的 `printf '%s\n' "$$"` 同形
        assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), own_pid, "锁内容格式要跟 shell 一致");

        let (code, stdout, stderr) = shell_lock_acquire(&home);
        let both = format!("{stdout}{stderr}");
        assert!(
            stderr.contains("另一次 forge 安装/更新正在进行"),
            "shell 没认出 Rust 持有的锁（它会不会把锁当残留？），stderr: {stderr}"
        );
        assert!(both.contains(&own_pid), "要报出 Rust 那一侧的 pid，实际: {both}");
        assert_eq!(code, Some(1), "forge_die 应退出 1（这次把返回码也钉住，别只靠文案）");
        assert!(path.exists(), "被占用时 shell 不许删掉 Rust 的锁文件");
        let _ = std::fs::remove_file(&path);
    }

    /// 同一把锁换成"里面记的 pid 已经不存在"⇒ shell 报**残留**并给出 `rm -f`，
    /// 但**同样不自动删**（这条决定两边必须一致：一边自动清、一边要人手工删，
    /// 就等于两个人对着同一个文件做不同假设）。
    #[test]
    fn install_script_reports_dead_pid_lock_as_stale_without_auto_cleaning() {
        let home = short_temp_dir("upd-xproc-stale");
        let layout = Layout::from_home(&home);
        let path = layout.lock_path();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let dead = {
            let mut c = std::process::Command::new("/usr/bin/true").spawn().expect("起子进程");
            let pid = c.id().to_string();
            c.wait().expect("等子进程退出");
        assert_eq!(probe_pid(&pid), PidLiveness::Dead, "fixture 没拿到一个已退出的 pid");
            pid
        };
        std::fs::write(&path, format!("{dead}\n")).unwrap();

        let (code, _stdout, stderr) = shell_lock_acquire(&home);
        assert!(stderr.contains("残留"), "要报成残留而不是'有人在跑'，stderr: {stderr}");
        assert!(stderr.contains("rm -f"), "要给出可照抄的手工清理命令，stderr: {stderr}");
        assert_eq!(code, Some(1));
        assert!(path.exists(), "两边一致的决定：不自动删（pid 复用会误伤）");
        // Rust 侧对同一份文件也必须判成 Stale（同一输入，两边同一个结论）
        let busy = acquire_update_lock(&path).unwrap().expect_err("Rust 也该拒绝");
        assert_eq!(busy, LockBusy::Stale { pid: dead }, "两侧对残留的判定必须一致");
        assert!(path.exists(), "Rust 同样不许自动删");
    }

    /// 🔴 **方向 A**：一个**真实的 shell 进程**用安装核心的函数占住锁并活着，
    /// Rust 必须挡下来。这是跨进程 + 跨语言的互斥，不是"同一进程里自己骗自己"。
    #[tokio::test]
    async fn rust_refuses_a_lock_actually_held_by_the_installer_process() {
        let home = short_temp_dir("upd-xproc-shell-holds");
        std::fs::create_dir_all(Layout::from_home(&home).lock_path().parent().unwrap()).unwrap();
        let core = install_core_path();

        // 起一个真实持有者：sh 进程 source 安装核心 → forge_lock_acquire（写进文件的 $$ 就是它）
        // → sleep 保持活着。有界等待锁文件出现，超时就直接失败（不许"没等到就当通过"）。
        let mut child = tokio::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(r#"HOME="$FORGE_TEST_HOME"; . "$FORGE_TEST_CORE"; forge_lock_acquire; sleep 30"#)
            .env("FORGE_TEST_HOME", &home)
            .env("FORGE_TEST_CORE", &core)
            .kill_on_drop(true)
            .spawn()
            .expect("起持有锁的 shell 进程失败");

        let path = Layout::from_home(&home).lock_path();
        let mut waited = 0;
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(50)).await;
            waited += 50;
            assert!(
                child.try_wait().ok().flatten().is_none(),
                "持有者提前退出了——forge_lock_acquire 可能根本没成功（看 shell_lock_acquire 那两条测试）"
            );
            assert!(waited < 3000, "等 3s 锁文件还没出现，fixture 没造出来（不是实现问题，别放行）");
        }
        let holder = std::fs::read_to_string(&path).unwrap().trim().to_string();
        assert!(!holder.is_empty(), "锁文件里没有 pid，shell 那边写错了格式？");

        // `acquire_update_lock` 是同步函数（flock/O_EXCL 都不需要 await），这里直接调；
        // 用 match 而不是 `expect_err`，是为了把"居然拿到了锁"这个失败写得比 panic 更有信息量。
        let busy = match acquire_update_lock(&path) {
            Ok(Ok(_)) => panic!("Rust 拿到了 shell 正持有的锁 ⇒ 两边不互斥，锁形同虚设"),
            Ok(Err(busy)) => busy,
            Err(err) => panic!("IO 失败: {err}"),
        };
        match busy {
            LockBusy::Occupied { pid } => assert_eq!(pid.as_deref(), Some(holder.as_str()), "应报出 shell 写的 pid"),
            other => panic!("活着的持有者不该被判成残留: {other:?}"),
        }
        assert!(path.exists(), "Rust 不许删掉 shell 的锁");
        child.kill().await.ok();
    }

    /// 路径过长这一支：只加诊断，**不改判据**（仍然中止、仍然"什么都不改"）。
    /// 上限本身用纯函数断言，免得整条测试依赖真去 bind 一个超长路径（那在 CI 上行为不稳）。
    ///
    /// 【unix-only】**这条限制在 Windows 上不存在**（命名管道没有 `sun_path` 那一层，
    /// `path_length_hint` 在那里恒为 `None`），所以没有"Windows 版"可写——不是被跳过的
    /// 一条可以跨平台的用例。
    #[cfg(unix)]
    #[test]
    fn overlong_socket_path_adds_a_diagnosis_without_changing_the_verdict() {
        let short = std::path::Path::new("/tmp/a/daemon.sock");
        assert_eq!(path_length_hint(short), None, "短路径不该冒出路径提示");
        // 精确到边界：正好到上限才算超（`>=`），差一字节不算——避免把一个真的 daemon 问题
        // 误报成路径问题，那同样是"说了但说错了"。
        // 长度由常量反推，不手写偏移（这一版最初写 `-19` 算错了：`/tmp/` 是 5 字节不是 8，
        // 于是 assert 立刻红——是断言里的算术错，不是被测代码错，改的是 fixture）。
        let fill = |total: usize| -> String {
            let head = "/tmp/";
            let tail = "daemon.sock";
            format!("{head}{}{tail}", "x".repeat(total - head.len() - tail.len()))
        };
        let edge_s = fill(SUN_PATH_LIMIT);
        assert_eq!(edge_s.len(), SUN_PATH_LIMIT, "fixture 自己的算术要先对得上");
        assert!(
            path_length_hint(std::path::Path::new(&edge_s)).is_some(),
            "刚好到上限必须给提示"
        );
        let under_s = fill(SUN_PATH_LIMIT - 1);
        assert_eq!(under_s.len(), SUN_PATH_LIMIT - 1);
        assert!(
            path_length_hint(std::path::Path::new(&under_s)).is_none(),
            "差一字节就不该提路径——那会把一个真的 daemon 问题误报成路径问题"
        );

        // 判据没被这条提示改弱：超长的、认不出的错误仍然要中止（不是"当它停了"）。
        let dir = short_temp_dir("upd-longpath-verdict");
        let long = dir.join("d".repeat(SUN_PATH_LIMIT + 40));
        std::fs::create_dir_all(long.parent().unwrap()).ok();
        assert!(path_length_hint(&long).is_some(), "fixture 得真的构造出超长路径");
    }

    /// 真机复现那一条的自动化版：超长路径下的 daemon.sock ⇒ 仍然中止（判据不变）。
    /// 用 `stop_daemon_and_wait` 直接跑，断言的是"它报错"，不断言 errno（各系统不同）。
    ///
    /// 【unix-only】同上：Windows 上"超长路径"不是一个既有概念（管道名不落盘），
    /// 这条要验的那个失败模式在那里不存在。
    #[cfg(unix)]
    #[tokio::test]
    async fn overlong_socket_path_still_aborts_instead_of_assuming_stopped() {
        let dir = short_temp_dir("upd-longpath-live");
        let sock = dir.join(format!("{}.sock", "d".repeat(SUN_PATH_LIMIT + 30)));
        let outcome = stop_daemon_and_wait(&sock, Duration::from_millis(200)).await;
        match outcome {
            // 系统如果在路径检查前就回了 ENOENT，那走的是"没在跑"支，也是正确行为——
            // 这条测试钉的是**绝不允许**在认不出错误时当"已停"继续往下（Err 才是安全侧）。
            Ok(DaemonStop::WasNotRunning) => {}
            Err(err) => {
                let msg = err.to_string();
                assert!(msg.contains("无法判断 daemon 是否在跑"), "实际: {msg}");
                assert!(msg.contains("上限") || msg.contains("不是 daemon 卡住"), "超长路径要给出准确诊断，实际: {msg}");
            }
            other => panic!("不该在没确认的情况下报 Stopped（那等于当它停了）: {other:?}"),
        }
    }

    /// 🔴 退出码必须走**全仓库那一张表**（`cli/exit_codes.rs`），不能 `forge update` 自己
    /// 判一套。这里逐条钉住的是"同一种事实在四条命令里给出同一个码"：
    /// manager 的确定性否决 ⇒ 2；暂时性 ⇒ 4；位置闸门（重试永远不会变好）⇒ 2；
    /// daemon 卡住（处理掉之后重发会成功）⇒ 4；跳过/已最新/成功 ⇒ 0。
    #[test]
    fn exit_codes_come_from_the_shared_table_not_a_local_opinion() {
        let rejected = |code: &str| UpdateOutcome::Rejected {
            stage: "latest",
            rejected: crate::api::Rejected {
                http_status: Some(503),
                code: Some(code.to_string()),
                message: "x".into(),
                retryable: None,
            },
        };
        assert_eq!(
            rejected("RELEASE_STORE_EMPTY").exit_code(),
            ExitCode::NotReady,
            "还没人 activate 是暂时态，脚本按退出码分支时不该把它当用法错误"
        );
        assert_eq!(rejected("BAD_RELEASE_KEY").exit_code(), ExitCode::Usage);
        assert_eq!(UpdateOutcome::RefusedUsage("x".into()).exit_code(), ExitCode::Usage);
        assert_eq!(
            UpdateOutcome::AbortedTransient("x".into()).exit_code(),
            ExitCode::NotReady,
            "daemon 卡住属于「处理完重发就好」，不是基础设施故障"
        );
        assert_eq!(UpdateOutcome::NothingToDo("x".into()).exit_code(), ExitCode::Success);
    }

    /// 🔴 每一条"带文案的结论"都必须真能拿到文案。这条是**我自己写出来的一版实现的回归测试**：
    /// 那一版只为 `Rejected` 生成文案、其余走 `unreachable!()` ⇒ 一旦走到就是 panic，
    /// 而那三条路径全都只在"出错了"的时候被调用。判据：把 `user_line` 里任一分支删掉，
    /// 这条测试当场炸，而不是等到用户在终端看见 panic。
    #[test]
    fn every_outcome_kind_produces_user_text_and_code_specific_advice() {
        for (label, outcome, needle) in [
            ("NothingToDo", UpdateOutcome::NothingToDo("开发构建 v1".into()), "开发构建 v1"),
            ("RefusedUsage", UpdateOutcome::RefusedUsage("不在自更新管理的位置".into()), "不在自更新管理的位置"),
            ("AbortedTransient", UpdateOutcome::AbortedTransient("daemon 没退出".into()), "daemon 没退出"),
        ] {
            assert_eq!(user_line(&outcome), needle, "{label} 的文案不该被加工丢内容");
        }
        // 逐码补的下一步要真补上（通用一句会把"等 activate"和"换凭据"两种下一步糊掉）
        let empty = UpdateOutcome::Rejected {
            stage: "latest",
            rejected: crate::api::Rejected {
                http_status: Some(503),
                code: Some("RELEASE_STORE_EMPTY".into()),
                message: "empty".into(),
                retryable: None,
            },
        };
        let line = user_line(&empty);
        assert!(line.contains("activate"), "要告诉用户这是人工闸门还没开，实际: {line}");
        assert!(line.contains("latest"), "要说明挂在哪一步，实际: {line}");
        let key = UpdateOutcome::Rejected {
            stage: "download",
            rejected: crate::api::Rejected {
                http_status: Some(401),
                code: Some("BAD_RELEASE_KEY".into()),
                message: "bad".into(),
                retryable: None,
            },
        };
        assert!(user_line(&key).contains("download"), "实际: {}", user_line(&key));
        assert!(
            !user_line(&key).contains("activate"),
            "凭据问题不该被塞进「等 activate」的建议，实际: {}",
            user_line(&key)
        );
    }

    /// 🔴 只加 `--force-downgrade` 的开发构建回显必须点名"它单独用不生效"，并给出真正
    /// 有效的组合。这是真机演示（装一个 `v0.9.7-…-dirty` 的开发构建、只加
    /// `--force-downgrade`）暴露的空档，不是设想出来的。
    #[test]
    fn dev_build_message_names_force_downgrade_when_it_did_nothing() {
        let plain = dev_skip_message("v0.9.7-5-gca5e78b-dirty", false);
        assert!(plain.contains("开发构建") && plain.contains("v0.9.7-5-gca5e78b-dirty"), "实际: {plain}");
        assert!(!plain.contains("--force-downgrade"), "没加那个 flag 时不该凭空提它，实际: {plain}");

        let both = dev_skip_message("v0.9.7-5-gca5e78b-dirty", true);
        assert!(both.contains("--force-downgrade"), "实际: {both}");
        assert!(both.contains("不生效"), "要说明为什么它没起作用，实际: {both}");
        assert!(
            both.contains("--force --force-downgrade"),
            "要给出真正有效的组合（不是只让他再加一次同一个没用的 flag），实际: {both}"
        );
    }
    #[cfg(unix)]

    /// 换软链：dest 已经是软链时必须**替换链接本身**，不能写穿它去改旧版本文件。
    /// （`stage_via_tmp` 有同一条性质的测试；这里是软链→软链，写穿一次的代价是旧版本被覆盖，
    /// 那是"回滚能力"的直接损失，所以不能只靠那边测过就不测这里。）
    #[tokio::test]
    async fn symlink_swap_replaces_the_link_and_never_writes_through_it() {
        let dir = short_temp_dir("upd-swap");
        let old_target = dir.join("0.9.6/forge");
        std::fs::create_dir_all(old_target.parent().unwrap()).unwrap();
        std::fs::write(&old_target, b"OLD BYTES").unwrap();
        let link = dir.join("bin/forge");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&old_target, &link).unwrap();

        let new_target = dir.join("9.9.9/forge");
        std::fs::create_dir_all(new_target.parent().unwrap()).unwrap();
        std::fs::write(&new_target, b"NEW").unwrap();

        swap_symlink_atomically(&link, &new_target).await.unwrap();
        assert_eq!(std::fs::read_link(&link).unwrap(), new_target, "链接必须改指新目标");
        assert_eq!(std::fs::read(&old_target).unwrap(), b"OLD BYTES", "旧文件一个字节都不能被动过");
        // 中间产物不能留在盘上
        let leftovers: Vec<_> = std::fs::read_dir(link.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".forge.tmp"))
            .collect();
        assert!(leftovers.is_empty(), "临时软链没清掉: {leftovers:?}");
    }
    // ── D4（docs/design/37 §2.3）：stable live 路径 + staging + 归档 ────────────

    #[cfg(unix)]
    fn write_exec(path: &Path, bytes: &[u8]) {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p).expect("建父目录");
        }
        std::fs::write(path, bytes).expect("写假二进制");
        std::fs::set_permissions(path, PermissionsExt::from_mode(0o755)).expect("chmod");
    }

    #[cfg(unix)]
    /// 用 rename 把路径上的文件**换成另一个 inode**（而不是原地改写）。
    /// 需要它是因为：live 与 `versions/` 里那份是同一 inode 的两个名字，原地改写会连带改掉归档。
    fn replace_exec(path: &Path, bytes: &[u8]) {
        let tmp = path.with_file_name(format!(".{}.fixture", path.file_name().unwrap().to_string_lossy()));
        write_exec(&tmp, bytes);
        std::fs::rename(&tmp, path).expect("rename 覆盖");
    }

    #[cfg(unix)]
    fn entry_names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .expect("列目录")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[cfg(unix)]
    fn inode_of_symlink(p: &Path) -> (u64, u64) {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::symlink_metadata(p).expect("lstat 软链");
        (m.dev(), m.ino())
    }

    /// 🔴 **R2 迁移**（docs/design/37 §2.3.5 表里第二轮）：老用户第一次跑新 updater。
    ///
    /// 旧 updater 把 vN 落在 `lib/forge/<版本>/forge`、软链指过去，**live 根本不存在**
    /// ⇒ ⑥ 没有东西可归档（不是错误），⑧ 把软链从版本目录切到 live。
    /// 这是本次改动**唯一**改变既有路径形态的时刻，也是老用户要多点的那一次弹窗；
    /// 之后再升级就走 R3（同路径、不弹）。**这条必须与稳态升级分开测**——两者的 ⑥⑦⑧
    /// 走的是不同分支，合成一条会互相掩盖。
    #[tokio::test]
    async fn old_layout_upgrade_migrates_the_symlink_onto_live_and_keeps_the_old_dir() {
        let home = short_temp_dir("upd-old-layout");
        let layout = Layout::from_home(&home);
        let old = layout.versioned_binary("0.9.6");
        write_exec(&old, &fake_binary("0.9.6"));
        std::fs::create_dir_all(layout.link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&old, &layout.link).unwrap();
        assert!(!layout.live_binary().exists(), "前置：旧布局机器上 live 不存在");

        let (mgr, state) = mock_manager().await;
        let (gz, sha) = gunzip_ready(&fake_binary("9.9.9"));
        *state.latest.lock().unwrap() = "9.9.9".to_string();
        *state.body.lock().unwrap() = gz;
        *state.sha_header.lock().unwrap() = Some(sha);
        *state.version_header.lock().unwrap() = Some("9.9.9".to_string());

        let h = Harness { layout: layout.clone(), exe: old.clone(), home: home.clone() };
        let outcome = run_on(&h, &mgr, LocalVersion::Release("0.9.6".into()), false, false, &sock_in(&home))
            .perform()
            .await
            .expect("旧布局也必须能升级——否则老用户永远出不来（卡在每版换路径的那条路上）");
        assert!(matches!(outcome, UpdateOutcome::Updated { .. }), "实际: {outcome:?}");

        assert_eq!(link_target(&layout), layout.live_binary(), "⑧：软链要从版本目录切到 live");
        self_check(&layout.live_binary(), "9.9.9").await.expect("live 上应当是 9.9.9");
        // ⑥ 无事可做 ⇒ **不该**凭空造出一个 versions/（"没有可归档的对象"与"归档成功了"要能分开）
        assert!(!layout.versions_dir().exists(), "live 不存在时不该产生归档");
        // 🔴 旧版本目录这一次**仍然保留**——但保留的理由变了：不是"没有回收机制"，
        //    而是它落在"最近的 2 个"这个窗口里（这台机器上候选只有它一个）。
        //    回收机制本身存在且有专门用例覆盖，见
        //    `run_version_gc_` 开头那批测试；这一条只断言"这一格不该被误删"。
        assert!(old.exists(), "候选只有它一个，落在最近 2 个的窗口内，必须保留");
        self_check(&old, "0.9.6").await.expect("旧的那份必须原封不动");
    }

    /// 归档的三条命名规则（docs/design/37 §2.3.6）：目录名取 **live 自报的版本**；
    /// 同名同内容跳过、同名不同内容追加 sha 前 8 位且**绝不覆盖**；自报版本取不到时内容寻址 + ORIGIN。
    #[tokio::test]
    async fn archive_live_binary_names_by_self_reported_version_and_never_overwrites() {
        let home = short_temp_dir("upd-archive");
        let layout = Layout::from_home(&home);
        std::fs::create_dir_all(&layout.install_root).unwrap();
        let live = layout.live_binary();
        write_exec(&live, &fake_binary("0.9.6"));

        // ① 首次：名字取自**自报版本**，不是目标版本号（初稿那个 bug 就是拿目标版本号当目录名，
        //    于是归档进去的是旧二进制却挂着新版本号，降级/重装时新旧颠倒）
        archive_live_binary(&layout).await.expect("归档应成功");
        let first = layout.archive_binary("0.9.6");
        assert!(first.exists(), "归档名必须是自报版本 0.9.6：{}", first.display());
        assert_eq!(inode_of(&first), inode_of(&live), "归档是硬链接：必须同 inode（零拷贝）");

        // ② 同名且内容相同（重装同一版本）⇒ 跳过，且**不动**已有归档
        let kept = inode_of(&first);
        archive_live_binary(&layout).await.expect("第二次应成功（且走跳过支）");
        assert_eq!(inode_of(&first), kept, "内容相同必须跳过，不能重建归档");
        assert_eq!(entry_names(&layout.versions_dir()), vec!["0.9.6".to_string()], "跳过时不该多出目录");

        // ③ 同名但内容不同 ⇒ 追加 sha 前 8 位；**已有归档一个字节都不能被覆盖**
        //
        // ⚠️ 这里必须 `replace_exec`（写到旁边再 rename 覆盖）而**不能** `write_exec` 原地改写：
        // live 与归档是**同一 inode 的两个名字**，原地改写会把归档一起改掉——那不是被测行为
        // 出错，是我的 fixture 用错了手法。真实流程里 live 永远是被 ⑦ 的 rename 换掉的，
        // 这条硬链接也正是靠 rename 才保住了旧内容。
        let mut changed = fake_binary("0.9.6");
        changed.extend_from_slice(b"# same version string, different bytes\n");
        replace_exec(&live, &changed);
        let sha8 = sha256_hex_of(&changed)[..8].to_string();
        archive_live_binary(&layout).await.expect("第三次应成功");
        assert_eq!(inode_of(&first), kept, "已有归档被覆盖了——回滚时会拿到一份错误的\"旧版本\"");
        assert_eq!(std::fs::read(&first).unwrap(), fake_binary("0.9.6"), "旧归档内容必须原样");
        let renamed = layout.archive_binary(&format!("0.9.6-{sha8}"));
        assert!(renamed.exists(), "同名不同内容要改名到 {}：{:?}", renamed.display(), entry_names(&layout.versions_dir()));
        assert_eq!(std::fs::read(&renamed).unwrap(), changed);

        // ④ 自报版本取不到（跑不起来 / 不可执行）⇒ 内容寻址，并写 ORIGIN 记下自报原文。
        //    这一支不是理论：`0.1.0-unknown` 那类旧产物、以及被 chmod 掉执行位的副本都会走到。
        let mut not_exec = b"# not executable at all\n".to_vec();
        not_exec.extend_from_slice(b"# 4\n");
        replace_exec(&live, &not_exec);
        std::fs::set_permissions(&live, PermissionsExt::from_mode(0o644)).unwrap();
        archive_live_binary(&layout).await.expect("第四次应成功");
        let sha_dir = entry_names(&layout.versions_dir())
            .into_iter()
            .find(|n| n.starts_with("sha256-"))
            .expect("自报版本取不到时必须退化成内容寻址命名");
        let origin = layout.versions_dir().join(&sha_dir).join("ORIGIN");
        assert!(origin.exists(), "退化命名必须留 ORIGIN，否则没人知道这个目录本来对应哪个版本");
    }

    /// ⑦ 提交：`ln staging → live 同目录临时名` + `rename(临时名, live)`。
    /// **断言 inode 相等**——这是"没有发生拷贝"的唯一证据（内容相同也可能是拷贝）。
    #[tokio::test]
    async fn commit_staging_to_live_is_a_hardlink_plus_same_dir_rename() {
        let home = short_temp_dir("upd-commit");
        let layout = Layout::from_home(&home);
        std::fs::create_dir_all(&layout.install_root).unwrap();
        let live = layout.live_binary();
        write_exec(&live, &fake_binary("0.9.6"));
        let old_inode = inode_of(&live);
        let staging = layout.staging_binary("9.9.9");
        write_exec(&staging, &fake_binary("9.9.9"));

        commit_staging_to_live(&layout, &staging).await.expect("提交应成功");

        assert_eq!(std::fs::read(&live).unwrap(), fake_binary("9.9.9"), "live 内容必须换成新版本");
        assert_ne!(inode_of(&live), old_inode, "live 必须换成了新 inode（rename 覆盖）");
        assert_eq!(
            inode_of(&live),
            inode_of(&staging),
            "live 与 staging 必须同 inode——不同就说明中间发生了拷贝（rename 退化成 copy+unlink）"
        );
        let leftovers = entry_names(&layout.install_root)
            .into_iter()
            .filter(|n| n.starts_with(".forge.tmp"))
            .collect::<Vec<_>>();
        assert!(leftovers.is_empty(), "临时名必须被 rename 带走，不能留残留: {leftovers:?}");
    }

    /// ⑧ 切软链**幂等**：已经指着 live 时，连"重写一遍"都不该发生。
    /// 判据用**软链自身的 inode**——"目标没变"对"重写了一条内容相同的软链"同样成立。
    #[tokio::test]
    async fn switching_the_symlink_is_a_noop_when_it_already_points_at_live() {
        let home = short_temp_dir("upd-symlink-idem");
        let layout = Layout::from_home(&home);
        std::fs::create_dir_all(&layout.install_root).unwrap();
        let live = layout.live_binary();
        write_exec(&live, &fake_binary("0.9.6"));
        std::fs::create_dir_all(layout.link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&live, &layout.link).unwrap();

        let ino_before = inode_of_symlink(&layout.link);
        switch_symlink_to_live_if_needed(&layout).await.expect("已经指对了必须成功");
        assert_eq!(
            inode_of_symlink(&layout.link),
            ino_before,
            "已经指向 live 时必须一个字节都不动（不是\"重写成一样的内容\"）"
        );

        // 指错时才切（R2 迁移那一支就是从这里进来的）
        let other = layout.versioned_binary("0.9.6");
        write_exec(&other, &fake_binary("0.9.6"));
        swap_symlink_atomically(&layout.link, &other).await.unwrap();
        assert_eq!(link_target(&layout), other, "前置：先把它指歪");
        switch_symlink_to_live_if_needed(&layout).await.expect("指歪了要切回来");
        assert_eq!(link_target(&layout), live);
    }

    #[cfg(unix)]

    /// 真实更新编排必须把每个阶段接到进度 sink，并保持“先证明新东西、再动旧东西”的顺序。
    /// 这条跑完整的 fake manager/layout/daemon pipeline；删除任一 `perform_update_inner` 阶段
    /// 调用都会让序列断掉，而不是靠 helper 层测试间接覆盖。
    #[tokio::test]
    async fn perform_update_reports_all_phases_in_safe_order() {
        let h = harness("0.9.6");
        let (mgr, state) = mock_manager().await;
        let (gz, sha) = gunzip_ready(&fake_binary("9.9.9"));
        *state.body.lock().unwrap() = gz;
        *state.sha_header.lock().unwrap() = Some(sha);
        *state.version_header.lock().unwrap() = Some("9.9.9".to_string());
        let sock = sock_in(&h.home);
        let run = run_on(
            &h,
            &mgr,
            LocalVersion::Release("0.9.6".to_string()),
            false,
            false,
            &sock,
        );
        let mut progress = RecordingProgress::default();

        let outcome = perform_update_with_progress(&run, &mut progress)
            .await
            .expect("完整更新 pipeline 不应失败");
        assert!(matches!(outcome, UpdateOutcome::Updated { .. }), "实际: {outcome:?}");
        assert_eq!(
            progress.phases,
            [
                "检查最新版本",
                "下载 CLI 发布物",
                "校验并解压下载内容",
                "写入新版本",
                "自检新版本",
                "等待旧 daemon 退出",
                // D4 新增的两步（docs/design/37 §2.3.4 ⑥⑦）——**它们的位置本身就是安全边界**：
                // 都必须排在"自检新版本"与"等待旧 daemon 退出"之后，live 直到这里才第一次被写。
                "归档当前版本",
                "提交新版本",
                "切换软链",
            ]
            .map(str::to_string),
            "进度阶段必须完整且按安全顺序出现"
        );
        assert_eq!(progress.finish, Some(ProgressFinish::Updated));
    }

    /// 非 TTY（CI/管道）按百分比周期性输出真实累计进度，不能把每个响应块刷成一行；
    /// 最终失败另起明确收尾行。
    #[test]
    fn non_tty_progress_uses_periodic_static_updates_and_explicit_failure() {
        let mut progress = TerminalProgress::new(Vec::new(), false);
        progress.phase("下载 CLI 发布物");
        progress.download_started();
        for received in [0, 5, 12, 24, 52, 100] {
            progress.download(DownloadProgress { received, total: Some(100) });
        }
        progress.finish(ProgressFinish::Failed);

        let output = String::from_utf8(progress.writer).expect("测试输出应是 UTF-8");
        let lines: Vec<_> = output.lines().collect();
        assert_eq!(lines.first(), Some(&"forge update: 下载 CLI 发布物"));
        assert_eq!(lines.last(), Some(&"forge update: 更新失败"));
        assert_eq!(
            lines.iter().filter(|line| line.contains("/ 100 B")).count(),
            4,
            "非 TTY 应按周期输出，而不是每个响应块一行: {output:?}"
        );
        assert!(output.contains("下载 12 B / 100 B (12%)"), "要输出真实累计字节: {output:?}");
        assert!(output.contains("下载 100 B / 100 B (100%)"), "完成块必须输出: {output:?}");
        assert!(!output.contains("下载 5 B / 100 B"), "小于周期阈值的块不应刷屏: {output:?}");
    }

    /// TTY 的下载行必须携带累计字节/总量/吞吐，且失败或成功都要换行收尾，不能留下停住的
    /// 动态行。响应块次数由 api/manager.rs 的慢速流测试单独钉住。
    #[test]
    fn tty_progress_renders_download_details_and_final_status() {
        let mut progress = TerminalProgress::new(Vec::new(), true);
        progress.phase("下载 CLI 发布物");
        progress.download_started();
        progress.download(DownloadProgress { received: 0, total: Some(2048) });
        // 模拟慢速下载已经跨过渲染节流窗口，避免测试依赖真实时钟睡眠。
        progress.last_render = Some(Instant::now() - Duration::from_secs(1));
        progress.download(DownloadProgress { received: 1024, total: Some(2048) });
        progress.download(DownloadProgress { received: 2048, total: Some(2048) });
        progress.finish(ProgressFinish::Updated);

        let output = String::from_utf8(progress.writer).expect("测试输出应是 UTF-8");
        assert!(output.contains('\r'), "TTY 必须使用动态覆盖行: {output:?}");
        assert!(output.contains("1.0 KiB / 2.0 KiB (50%)"), "必须显示累计进度: {output:?}");
        assert!(output.contains("forge update: 更新完成"), "最终成功状态必须可见: {output:?}");
        assert!(output.ends_with('\n'), "动态行最终必须换行收尾: {output:?}");

        let mut failed = TerminalProgress::new(Vec::new(), true);
        failed.phase("下载 CLI 发布物");
        failed.download(DownloadProgress { received: 1024, total: Some(2048) });
        failed.finish(ProgressFinish::Failed);
        let failed_output = String::from_utf8(failed.writer).expect("测试输出应是 UTF-8");
        assert!(failed_output.contains("forge update: 更新失败"), "动态行失败也必须显式收尾: {failed_output:?}");
        assert!(failed_output.ends_with('\n'), "失败动态行也必须换行收尾: {failed_output:?}");
    }

    /// 把终端接到已关闭的管道时，展示层的 BrokenPipe 不能让更新结果码变成 101。
    /// 同时覆盖成功、无需更新和失败结果：输出可能丢，但更新语义必须原样保留。
    #[test]
    fn broken_pipe_in_update_output_does_not_change_update_result() {
        let outcomes = vec![
            UpdateOutcome::Updated {
                from: "0.14.1".to_string(),
                to: "0.14.2".to_string(),
                origin: Some("ci".to_string()),
                link: PathBuf::from("/tmp/forge"),
                // 三个都非空：这一格要同时覆盖"有回收数字要打""有回收失败要打"和"daemon 重启
                // 失败要打"三条展示分支在 BrokenPipe 下都不改变结果码。
                gc: VersionGcReport {
                    removed: 2,
                    bytes_freed: 52 * 1024 * 1024,
                    kept: 3,
                    failures: vec!["/tmp/forge/0.9.0（版本 0.9.0）：permission denied".to_string()],
                },
                daemon_restart: DaemonRestart::Failed("连接 daemon IPC 端点失败".to_string()),
            },
            UpdateOutcome::NothingToDo("已是最新".to_string()),
            UpdateOutcome::AbortedTransient("daemon 未退出".to_string()),
            UpdateOutcome::Rejected {
                stage: "download",
                rejected: crate::api::Rejected {
                    http_status: Some(503),
                    code: Some("RELEASE_STORE_EMPTY".to_string()),
                    message: "empty".to_string(),
                    retryable: None,
                },
            },
        ];

        for outcome in outcomes {
            let expected = outcome.exit_code();
            let actual = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut stdout = BrokenPipeWriter;
                let mut stderr = BrokenPipeWriter;
                render_update_outcome(&outcome, false, &mut stdout, &mut stderr)
            }))
            .expect("BrokenPipe 只能丢展示，不能让渲染 panic");
            assert_eq!(actual, expected, "展示失败不能改变更新结果码: {outcome:?}");
        }
    }

    // ── ⑪ 旧版本目录回收：约束①–⑪ 逐条验收 ────────────────────────────────────────
    //
    // 这一批测试**全部在临时目录里造 fixture**，不碰任何真实安装根目录。理由不是"谨慎"
    // 而是具体的：`~/.local/lib/forge` 没有备份，误删一个目录就是 `forge` 直接不能用，
    // 而这条路径的默认动作是**真删**（不是 `trash`，见 `run_version_gc_inner` 的取舍）。
    // ⇒ 任何"在真机上试一下"的验证方式，本身就是这条改动要防的事故。

    /// 环境变量是**进程级**状态，而 `cargo test` 默认在同一个进程里并发跑全部测试
    /// ⇒ 凡是要读写 `FORGE_UPDATE_VERSION_GC_*` 的用例，必须**共用同一把锁**。
    ///
    /// 🔴 第一版是在每个测试函数体里各声明一个 `static ENV_TEST_LOCK`——**那不是一把锁，
    /// 是若干把互不相干的锁**（函数体内的 `static` 各自独立，互不阻塞），两个用例照样会
    /// 并发改同一个变量，而那种 flake 只在机器调度恰好交错时出现。⇒ 提到模块级。
    static ENV_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 拿那把共用锁，**忽略中毒**。
    ///
    /// ⚠️ 为什么不直接 `lock().unwrap()`：做 mutation 时某条用例会在持锁期间断言失败 ⇒ 锁被
    /// poison ⇒ 后面每一条 `.unwrap()` 都 panic 成 `PoisonError`，**一个与本次变异毫无关系
    /// 的用例跟着变红**（实测：MUT-1/P2/P3 三条变异的红集里都混着
    /// `version_gc_读取环境变量_默认值与显式覆盖`，它红在 `.lock().unwrap()` 那一行）。
    /// 那正是 §107 说的假红——红了，但红在别的断言上，真实红集被撑大、承重的那条反而被淹没。
    /// 中毒本身只说明"上一条用例断言失败了"，而那件事已经有人报了。
    fn env_test_guard() -> std::sync::MutexGuard<'static, ()> {
        ENV_TEST_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 把一个目录的 mtime 拨到 `age_secs` 秒之前。
    ///
    /// **刻意不用 sleep**：排序键是"谁更新"，用真实时间差得等 1 秒级（部分文件系统
    /// mtime 精度是秒），一条测试要好几秒；显式设置是确定性的，而且能把"当前版本恰好
    /// 是最旧的那个"这种极端排布精确造出来——约束②那条测试的前提就靠它，靠 sleep
    /// 只能靠运气撞上。
    #[cfg(unix)]
    fn set_dir_age(dir: &Path, age_secs: u64) {
        let when = std::time::SystemTime::now() - std::time::Duration::from_secs(age_secs);
        std::fs::File::open(dir).expect("打开目录").set_modified(when).expect("设置目录 mtime");
    }

    /// 造一个名字像版本、内容也像版本目录的目录（卸载测试用的 canonical 形态）。
    fn make_version_dir(root: &Path, name: &str, exe_name: &str, payload: &[u8]) -> PathBuf {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).expect("建版本目录");
        std::fs::write(dir.join(exe_name), payload).expect("写版本二进制");
        dir
    }

    /// 一个指向"安装根目录里某个版本"的软链布局（R1 的历史形态，也是"当前版本在候选
    /// 集合里"的唯一形态——稳态下软链指着 `live` 这个文件，父目录是根目录本身）。
    #[cfg(unix)]
    fn link_at(layout: &Layout, version: &str) {
        std::fs::create_dir_all(layout.link.parent().expect("bin 目录")).expect("建 bin");
        let _ = std::fs::remove_file(&layout.link);
        std::os::unix::fs::symlink(layout.versioned_binary(version), &layout.link).expect("建软链");
    }

    /// 递归列出 `root` 之下的**全部路径**（不含 `root` 自己）。
    ///
    /// 用来做"真跑前后比差集"。🔴 **刻意不解析命令自己打印出来的文本**：那等于拿同一个来源
    /// 自证（打印的清单本来就是它自己说的）。文件系统快照是**独立**的证据——它不知道
    /// 谁打算删什么，只知道"这些东西真的不在了"。
    ///
    /// 遇软链不下降（`file_type()` 对链接返回 symlink，不是 dir），与 `remove_dir_all`
    /// 不跟随链接的行为一致。
    fn gc_snapshot(root: &Path) -> std::collections::BTreeSet<PathBuf> {
        let mut out = std::collections::BTreeSet::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            for entry in entries.flatten() {
                let path = entry.path();
                if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    stack.push(path.clone());
                }
                out.insert(path);
            }
        }
        out
    }

    /// 从 `--dry-run` 的输出里抠出"将删除"的路径。
    ///
    /// 前缀**引用生产代码里的常量**，不在这里重拼一遍字面量——重拼的话，改文案时两边会一起
    /// 变成空集、而断言仍然通过（§㊺：判定语句与它声称判定的事实之间失去因果连接）。
    fn gc_dry_run_paths(stdout: &str) -> std::collections::BTreeSet<PathBuf> {
        stdout
            .lines()
            .filter_map(|line| line.strip_prefix(PRUNE_WOULD_DELETE_PREFIX))
            .map(PathBuf::from)
            .collect()
    }

    /// 差集里"**直接被扫描根收纳的那一层**"——即真正被 `remove_dir_all` 点到名的目录。
    ///
    /// 差集里还有它们的**内容**（`<版本>/forge` 之类），那些是跟着目录一起消失的，不构成
    /// 独立的删除项。用它而不是"差集全集"，是为了让比较落在"删了哪几个版本目录"这个
    /// 用户能读懂的量上。
    fn gc_vanished_top_dirs(
        layout: &Layout,
        vanished: &std::collections::BTreeSet<PathBuf>,
    ) -> std::collections::BTreeSet<PathBuf> {
        let roots = version_gc_scan_roots(layout);
        vanished
            .iter()
            .filter(|p| p.parent().is_some_and(|parent| roots.iter().any(|r| r == parent)))
            .cloned()
            .collect()
    }

    /// 一个**非平凡**的回收 fixture：6 个真版本目录（新旧分明）+ 2 个"名字或位置像、其实
    /// 不是"的目录 + 一条指向当前版本的软链。
    ///
    /// 两条比较 `--dry-run` 与真跑的测试**共用它**（§67：同一个动作别写两遍——测试装置同理）。
    /// 那 2 个形态不符的目录是反方向的哨兵：它们既不该出现在清单里，也不该在差集里。
    #[cfg(unix)]
    fn gc_comparison_fixture(home: &Path) -> Layout {
        let layout = Layout::from_home(home);
        let root = layout.install_root.clone();
        std::fs::create_dir_all(&root).expect("建安装根目录");
        // 每份 10 字节，方便人工核对字节数。0.9.0 最旧 …… 0.9.5 最新。
        for (name, age) in [
            ("0.9.0", 900u64),
            ("0.9.1", 800),
            ("0.9.2", 700),
            ("0.9.3", 600),
            ("0.9.4", 500),
            ("0.9.5", 400),
        ] {
            let dir = make_version_dir(&root, name, "forge", b"0123456789");
            set_dir_age(&dir, age);
        }
        link_at(&layout, "0.9.5"); // 当前版本 = 最新的那个（不出界，也不占窗口配额）
        // ① 名字不以数字开头，底下却有 `forge`（真机上实测见过的那个形状）。
        make_version_dir(&root, "ios-artifact-pull-test", "forge", b"precious");
        // ② `staging/`：本流程自己的临时区，里面那个才是版本目录形态（孙目录，永不进扫描）。
        make_version_dir(&root.join("staging"), "0.9.9", "forge", b"precious");
        layout
    }

    /// 纯函数：名字白名单。**白名单与排除法在这里的差别是"会不会静默放行"**——安装根
    /// 目录底下真的住着 `staging` / `versions` / 以及用户自己丢进去的任何东西（真机上见过
    /// 一个 `ios-artifact-pull-test/`，它底下也有一份 `forge`）。
    #[test]
    fn looks_like_version_dir_name_是白名单不是排除法() {
        for ok in ["0.22.3", "0.18.11-79-g8f46414f", "0.18.11-79-g8f46414f-5ea912ad", "0.1.0-unknown", "sha256-abcdef012345", "1", "9.9.9+build7"] {
            assert!(looks_like_version_dir_name(ok), "{ok} 应当被认成版本目录名");
        }
        for bad in [
            "staging",              // 本流程自己的临时区
            "versions",             // 归档根（unix 上是扫描根之一，不是候选）
            "bin",                  // windows 垫片所在目录
            "ios-artifact-pull-test", // 真机上实际见过的、底下也有一份 forge 的目录
            "forge",                // live 那个文件（它是文件不是目录，但名字也不该放行）
            "v0.22.3",              // 带 v 前缀的形态：没见过，不认识就不动手（保守方向）
            ".DS_Store",
            "",
            "sha256-",              // 前缀之后必须有内容
            "sha256-zzzz",          // 不是十六进制
            "0.22.3/../etc",        // 含分隔符（dirent 名字理论上不会有，但判据不留这个口子）
        ] {
            assert!(!looks_like_version_dir_name(bad), "{bad:?} 不该被认成版本目录名");
        }
    }

    /// 🔴 **约束②③的靶子**：当前版本**即使是最旧的那个也必须保留**。
    ///
    /// 这一条是这次交付里被 mutation 点名的闸门——把 `run_version_gc_inner` 里
    /// 「当前版本不出界」那一段删掉，本测试必须变红（红在"0.9.0 被删了"这条断言上）。
    /// ⚠️ 光看"删了几个"是发现不了的：拿掉那道闸后 **删除个数仍然是 2**，变的只是
    /// **删的是哪几个** ⇒ 断言必须落在**身份**上，不能落在计数上。
    #[cfg(unix)]
    #[test]
    fn run_version_gc_当前版本即使最旧也不删_去掉这道闸就会红() {
        let home = short_temp_dir("upd-gc-current-oldest");
        let layout = Layout::from_home(&home);
        std::fs::create_dir_all(&layout.install_root).unwrap();
        // 0.9.0 最旧（age 400），往后越来越新——**当前版本恰好排最后**。
        for (name, age) in [("0.9.0", 400u64), ("0.9.1", 300), ("0.9.2", 200), ("0.9.3", 100)] {
            let dir = make_version_dir(&layout.install_root, name, "forge", b"fake-forge-bytes");
            set_dir_age(&dir, age);
        }
        link_at(&layout, "0.9.0"); // 当前 = 最旧的那个

        let report = run_version_gc_inner(&layout, true, DEFAULT_KEEP_RECENT_VERSIONS);

        assert_eq!(report.failures, Vec::<String>::new(), "这一格不该有任何失败");
        assert!(layout.versioned_binary("0.9.0").exists(), "🔴 当前版本（也是创建时间最旧的那个）被删了——这正是约束②要防的结局：删掉之后 `forge` 直接不能用");
        assert!(layout.versioned_binary("0.9.3").exists(), "最新的那个在保留窗口内");
        assert!(layout.versioned_binary("0.9.2").exists(), "第 2 新的那个也在窗口内");
        assert!(!layout.versioned_binary("0.9.1").exists(), "出界的那个（第 3 新）应当被回收");
        // 🔴 计数与身份分开断言：拿掉「当前版本不出界」那道闸之后，**留下的身份变了**
        // （0.9.0 被删、0.9.1 被留），而这两个数也随之各差 1——两种断言都会红，
        // 但红在不同地方：身份断言说的是"删错了对象"，计数断言说的是"删多了"。
        assert_eq!(report.removed, 1, "4 个候选、当前版本不占配额、窗口留最近 2 个 ⇒ 只删 1 个");
        assert_eq!(report.kept, 3, "当前版本 + 窗口内 2 个 = 3，正是约束③那句『当前 + 2 个最新 = 3』");
        assert!(report.bytes_freed > 0, "必须报出真实回收字节数，不能是 0 或摆设");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 约束④：**非版本目录一个都不进候选**——不删、也不参与"最近 2 个"的排序。
    ///
    /// 逐个造出"看起来可能被误判"的形态，每一条都带反证（它的内容必须原封不动）。
    /// 用 `keep_recent = 0`（直接传参，不经环境变量；环境变量那条读取路径有单独用例）
    /// ⇒ **除当前版本外，凡是进了候选的都会被删**，于是"没被删"就等于"没进候选"，
    /// 判据干净。
    #[cfg(unix)]
    #[test]
    fn run_version_gc_非版本目录一个都不进候选() {
        let home = short_temp_dir("upd-gc-non-version");
        let layout = Layout::from_home(&home);
        let root = layout.install_root.clone();
        std::fs::create_dir_all(&root).unwrap();

        // 三个货真价实的版本目录（会被 0 窗口全部回收）。
        for name in ["0.9.1", "0.9.2", "0.9.3"] {
            make_version_dir(&root, name, "forge", b"real");
        }
        // ① 名字不以数字开头，底下却有 forge（真机实测过的那个形状）。
        make_version_dir(&root, "ios-artifact-pull-test", "forge", b"precious-A");
        // ② `staging/`：本流程自己的临时区，名字含 forge 的是它的**孙目录**。
        make_version_dir(&root.join("staging"), "0.9.9", "forge", b"precious-B");
        // ③ 名字像版本，但底下没有 forge（只有别的文件）。
        let no_exe = root.join("0.9.5");
        std::fs::create_dir_all(&no_exe).unwrap();
        std::fs::write(no_exe.join("README"), b"precious-C").unwrap();
        // ④ 名字像版本、内容也像，但它是**软链**不是目录。
        let outside = home.join("outside-target");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("forge"), b"precious-D").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("0.9.4")).unwrap();

        let report = run_version_gc_inner(&layout, true, 0);

        assert_eq!(report.removed, 3, "只有那 3 个货真价实的版本目录该被回收");
        assert_eq!(report.failures, Vec::<String>::new());
        for (path, why) in [
            (root.join("ios-artifact-pull-test/forge"), "名字白名单必须挡住它——只按『有没有 forge』判就会把它删掉"),
            (root.join("staging/0.9.9/forge"), "`staging` 不在扫描根的直接子项里，且名字被白名单拒掉（约束⑨：不下潜）"),
            (root.join("0.9.5/README"), "没有可执行文件 ⇒ 内容形状判断必须拒绝它"),
            (outside.join("forge"), "软链不算目录——按目录删会删到链接目标那边去"),
        ] {
            assert!(path.exists(), "{} 必须原封不动：{why}", path.display());
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 约束⑨：候选目录里**有子目录就整个跳过**。
    ///
    /// 这条守卫承担的是"`remove_dir_all` 虽然本质递归，但实际永远只删到一层"这个性质
    /// ——形态不对的目录连候选都进不了，于是不可能顺着它下面的子目录跑到别处。
    /// 反证：被跳过的那个目录里那棵子树必须原封不动。
    #[test]
    fn run_version_gc_候选里有子目录时跳过_递归永远只走一层() {
        let home = short_temp_dir("upd-gc-nested");
        let layout = Layout::from_home(&home);
        let root = layout.install_root.clone();
        std::fs::create_dir_all(&root).unwrap();

        let flat = make_version_dir(&root, "0.9.1", "forge", b"flat");
        let nested = make_version_dir(&root, "0.9.2", "forge", b"nested");
        std::fs::create_dir_all(nested.join("nested-sub")).unwrap();
        std::fs::write(nested.join("nested-sub/precious.txt"), b"do-not-delete").unwrap();

        let report = run_version_gc_inner(&layout, true, 0);

        assert_eq!(report.removed, 1, "只有『平的』那个该被回收");
        assert!(!flat.exists());
        assert!(nested.exists(), "含有子目录的候选必须整个跳过");
        assert!(nested.join("nested-sub/precious.txt").exists(), "🔴 子树必须原封不动——这条守卫的全部意义就在这里");
        assert_eq!(report.kept, 0, "0.9.2 形态不符、**从来没进过候选池**，池里只有 0.9.1 且它被删 ⇒ 池内保留 0 个（`kept` 数的是池内，不是根目录里一共有几个目录）");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 约束③⑦：保留窗口的**数量**与回收字节数是删除**前**实测的。
    ///
    /// ⚠️ 保留窗口是"当前版本 + 最近 N 个"，当前版本**不占** N 的配额（上面那条测试已经
    /// 钉住了这一点）；这一条钉的是**没有当前版本时**的形态——稳态下软链指着 `live`
    /// 这个文件，父目录是根目录本身，于是保护集合为空（这也正是约束⑪说的"根目录里没有
    /// 需要保护的对象"，只不过这里的成因是稳态而不是指向外部）。
    #[cfg(unix)]
    #[test]
    fn run_version_gc_保留窗口是最近n个_字节数是删除前实测的() {
        let home = short_temp_dir("upd-gc-window");
        let layout = Layout::from_home(&home);
        let root = layout.install_root.clone();
        std::fs::create_dir_all(&root).unwrap();
        // 每份 8 字节，方便人工核对 bytes_freed。
        let names = ["0.9.0", "0.9.1", "0.9.2", "0.9.3", "0.9.4"];
        for (i, name) in names.iter().enumerate() {
            let dir = make_version_dir(&root, name, "forge", b"12345678");
            // 逐个拨旧：0.9.0 最旧、0.9.4 最新。
            set_dir_age(&dir, (names.len() - i) as u64 * 100);
        }

        let report = run_version_gc_inner(&layout, true, 2);

        assert_eq!(report.removed, 3, "5 个候选、留最近 2 个 ⇒ 删 3 个");
        assert_eq!(report.kept, 2);
        assert_eq!(report.bytes_freed, 24, "3 × 8 字节——必须是删除前实测的和，不是估算");
        // 反证：留下的必须是**最新的**两个，不是随便剩两个。
        assert!(root.join("0.9.4").exists() && root.join("0.9.3").exists(), "留下的必须是最近的两个");
        for name in ["0.9.0", "0.9.1", "0.9.2"] {
            assert!(!root.join(name).exists(), "{name} 是最旧的三个之一，应当被回收");
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 同上那条的跨平台替身：`set_dir_age` 依赖"能对目录 `File::open`"（unix 才有）。
    /// 这个版本用**递增的创建顺序**配合 `sleep` 造出稳定的新旧关系，任何平台可跑——
    /// 上面那些断言在 unix 上已经覆盖过，这里只跑最少的一格，不重复抄一遍。
    #[test]
    fn run_version_gc_保留窗口在任何平台上都按新旧排序() {
        let home = short_temp_dir("upd-gc-window-portable");
        let layout = Layout::from_home(&home);
        let root = layout.install_root.clone();
        std::fs::create_dir_all(&root).unwrap();
        for name in ["0.9.0", "0.9.1", "0.9.2"] {
            make_version_dir(&root, name, "forge", b"x");
            std::thread::sleep(std::time::Duration::from_millis(1100)); // 秒级 mtime 精度也够
        }
        let report = run_version_gc_inner(&layout, true, 1);
        assert_eq!(report.removed, 2, "3 个候选、留最近 1 个 ⇒ 删 2 个");
        assert!(root.join("0.9.2").exists(), "最新那个必须留下");
        assert!(!root.join("0.9.0").exists() && !root.join("0.9.1").exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 约束⑧：开关默认开启、关掉之后**一个字节都不动**。
    #[test]
    fn run_version_gc_关闭开关时不删任何东西() {
        let home = short_temp_dir("upd-gc-disabled");
        let layout = Layout::from_home(&home);
        std::fs::create_dir_all(&layout.install_root).unwrap();
        make_version_dir(&layout.install_root, "0.9.0", "forge", b"x");

        let report = run_version_gc_inner(&layout, false, DEFAULT_KEEP_RECENT_VERSIONS);

        assert_eq!((report.removed, report.bytes_freed, report.kept), (0, 0, 0), "关掉时报告必须逐字是『什么都没做』，不是一个看起来跑过了的读数");
        assert!(layout.versioned_binary("0.9.0").exists(), "关掉开关时任何东西都不该被删，包括本该出界的目录");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 约束⑥⑩：**删不掉不影响其余候选、也不变成错误，但必须记进报告**。
    ///
    /// 🔴 **失败是"构造"出来的，不是"权限挡住"出来的**（2026-09-20 改，CI 红换来）。
    /// 原来靠 `chmod 0o500` 造一个删不掉的目录，而**那只在非 root 下成立**：CI 的 docker
    /// executor 就是 root，`remove_dir_all` 直接成功 ⇒ 这条测试在 CI 上以"断言失败"的形式
    /// 报出来，看起来像产品缺陷（`docs/testing/09` §㊽：前提绑在运行身份上的测试不成立）。
    ///
    /// **修法不是放宽断言，是换掉诱导方式**：`execute_version_gc_plan` **不区分错误类型**
    /// （只把 `Err` 的字符串记进报告），所以"路径不存在"（`NotFound`）与"权限不足"覆盖的是
    /// 同一段代码，而前者**对任何 uid 都成立**。配合把报告装配抽成
    /// [`version_gc_report_from`]，这条测试在任何身份下测到的都是同一段代码。
    ///
    /// ⚠️ **代价，说清楚**：`plan` 是手工构造的 ⇒ 这条测试不再经过 `compute_version_gc_plan`，
    /// 也不再断言"删不掉的那个原样留在盘上"（那是 FS 级的，root 下诱导不出来）。它测的是
    /// **执行器 + 报告装配**；`compute` 那一半由别的用例覆盖，真删那一半由
    /// `prune_dry_run_的清单与真跑删掉的逐项一致` 覆盖。
    ///
    /// ⚠️ 刻意让**失败的那个排在最前面**——只有这样，"后面那个照样被删了"才能证明逐条失败
    /// 没有中断整个循环；调换顺序这条测试就失去判别力。Windows 上"删一个正在被运行的
    /// `forge.exe`"落的就是这条路径。
    #[cfg(unix)]
    #[test]
    fn run_version_gc_删不掉时记进报告且不影响其余候选() {
        let home = short_temp_dir("upd-gc-undeletable");
        let layout = Layout::from_home(&home);
        let root = layout.install_root.clone();
        std::fs::create_dir_all(&root).unwrap();
        let deletable = make_version_dir(&root, "0.9.8", "forge", b"fine");
        // 一个**从来没存在过**的路径：`remove_dir_all` 对它返回 `Err(NotFound)`，与权限失败
        // 落进同一个分支。**这是这条测试与运行身份无关的全部理由。**
        let vanished = root.join("0.9.9");
        let plan = VersionGcPlan {
            doomed: vec![
                VersionGcCandidate { name: "0.9.9".into(), path: vanished.clone(), bytes: 100 },
                VersionGcCandidate { name: "0.9.8".into(), path: deletable.clone(), bytes: 50 },
            ],
            candidates: 3, // 0.9.7 是当前版本（受保护、不进 doomed）⇒ 池里一共 3 个
            kept: 1,
            protected: Some("0.9.7".to_string()),
        };

        let results = execute_version_gc_plan(&plan);
        let report = version_gc_report_from(&plan, &results);

        assert_eq!(report.failures.len(), 1, "删不掉的那一个必须记进报告，不能悄悄跳过：{:?}", report.failures);
        assert!(report.failures[0].contains("0.9.9"), "报告里要带上是哪个目录：{:?}", report.failures[0]);
        assert!(
            matches!(results[0], VersionGcDeletion::Failed { .. }),
            "🔴 失败的那一个不许被记成「删成功」（约束⑩：尽力而为，不是假装成功）"
        );
        assert_eq!(report.removed, 1, "🔴 失败排在最前面，后面那个仍然被删了 ⇒ 一次失败没有中断整个循环");
        assert!(!deletable.exists(), "排在失败项后面的那一个必须真的被删掉");
        assert_eq!(report.bytes_freed, 50, "失败的目录**不计入**回收字节数（它没被回收）");
        assert_eq!(
            report.kept, 2,
            "候选池 3 个 − 真删掉 1 个 = 2；🔴 删不掉的那个**不算活下来**（口径见 `VersionGcReport::kept`）"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 约束⑪：软链**指向安装根目录之外**时，答案是"根目录里没有需要保护的对象"，
    /// **不是错误、也不拒绝清理**。
    ///
    /// 用一对**只差软链目标**的 fixture 做对照（§㊸）：两边其余部分逐字相同，
    /// 唯一变的是软链指哪里——于是"删的是哪几个"这个差异只能由它解释。
    #[cfg(unix)]
    #[test]
    fn run_version_gc_软链指向根目录之外时没有需要保护的对象_不是错误() {
        // A：软链指向安装根目录之外的一个版本目录。
        let (home_a, report_a) = {
            let home = short_temp_dir("upd-gc-link-outside");
            let layout = Layout::from_home(&home);
            std::fs::create_dir_all(&layout.install_root).unwrap();
            for (name, age) in [("0.9.0", 400u64), ("0.9.1", 300), ("0.9.2", 200), ("0.9.3", 100)] {
                let dir = make_version_dir(&layout.install_root, name, "forge", b"x");
                set_dir_age(&dir, age);
            }
            let outside = home.join("elsewhere").join("0.9.0");
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(outside.join("forge"), b"out-of-tree").unwrap();
            std::fs::create_dir_all(layout.link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(outside.join("forge"), &layout.link).unwrap();
            let report = run_version_gc_inner(&layout, true, DEFAULT_KEEP_RECENT_VERSIONS);
            (home, report)
        };

        // B：同一台机器、同一批版本目录，只把软链改成指向根目录里的 0.9.0。
        let (home_b, report_b) = {
            let home = short_temp_dir("upd-gc-link-inside");
            let layout = Layout::from_home(&home);
            std::fs::create_dir_all(&layout.install_root).unwrap();
            for (name, age) in [("0.9.0", 400u64), ("0.9.1", 300), ("0.9.2", 200), ("0.9.3", 100)] {
                let dir = make_version_dir(&layout.install_root, name, "forge", b"x");
                set_dir_age(&dir, age);
            }
            link_at(&layout, "0.9.0");
            let report = run_version_gc_inner(&layout, true, DEFAULT_KEEP_RECENT_VERSIONS);
            (home, report)
        };

        assert_eq!(report_a.failures, Vec::<String>::new(), "指向根目录之外**不是错误**：不该产生任何失败记录");
        assert_eq!(report_a.removed, 2, "A：没有需要保护的对象 ⇒ 4 个候选里按窗口删掉最旧的 2 个");
        assert_eq!(report_b.removed, 1, "B：软链指着 0.9.0 ⇒ 它不出界且不占配额，四选二只剩 1 个出界");
        // 🔴 这一对才是这条测试的判别力所在：同一个 0.9.0，A 里被删、B 里被留。
        //    ⚠️ 只比 `removed` 那个数是不够的（A=2、B=1 也可能由别的原因造成）——
        //    真正钉住"保护集合由软链决定"的是下面这两行**身份**断言。
        assert!(!Layout::from_home(&home_a).versioned_binary("0.9.0").exists(), "A：软链指向外面 ⇒ 根目录里的 0.9.0 只是普通候选，按窗口该出界");
        assert!(Layout::from_home(&home_b).versioned_binary("0.9.0").exists(), "B：软链指着它 ⇒ 当前版本不出界");
        assert!(home_b.join(".local/lib/forge/0.9.3").exists(), "B：最新那个也在窗口内");
        assert!(home_a.join("elsewhere/0.9.0/forge").exists(), "根目录之外的软链目标必须原封不动——它压根不在扫描范围内");
        let _ = std::fs::remove_dir_all(&home_a);
        let _ = std::fs::remove_dir_all(&home_b);
    }

    /// 约束⑤：Windows 布局的"当前"是 `current` **指针文件**的内容，不是软链。
    ///
    /// 这台测试跑在 macOS 上（纯路径/文件操作，与宿主平台无关）——`Layout` 的形态由
    /// "怎么造出来的"决定而不是 `cfg!(windows)`，所以这一格在任何平台上都能被测到
    /// （`Layout` 上那段注释讲的正是这件事）。
    #[test]
    fn run_version_gc_windows布局按current指针保护当前版本() {
        let base = short_temp_dir("upd-gc-windows-pointer");
        let layout = Layout::windows_from_local_appdata(&base);
        let versions = layout.install_root.join("versions");
        std::fs::create_dir_all(&versions).unwrap();
        for name in ["0.9.0", "0.9.1", "0.9.2", "0.9.3"] {
            make_version_dir(&versions, name, "forge.exe", b"fake-exe");
        }
        // 🔴 mtime **必须显式钉死**，不能靠"后建的更新"（2026-09-20 CI 红换来）：
        // 窗口是按 mtime 排序取最近 N 个，而那是**稳定排序**——mtime 打平时保序的是
        // `read_dir` 的顺序，**那个顺序由文件系统决定，不是创建序**。本机实测 APFS 返回的是
        // `["0.9.0","0.9.1","0.9.3","0.9.2"]`（0.9.2/0.9.3 是反的）⇒ 这条断言在本机是**侥幸**
        // 绿的，在 CI 容器的文件系统上就落空了，而它看起来像产品缺陷。
        // 同文件别的用例都用 `set_dir_age` 钉 mtime，这里当时漏了。
        set_dir_age(&versions.join("0.9.0"), 400);
        set_dir_age(&versions.join("0.9.1"), 300);
        set_dir_age(&versions.join("0.9.2"), 200);
        set_dir_age(&versions.join("0.9.3"), 100); // 最新 ⇒ 必须进保留窗口
        // `current` 里写的是**最旧**的那个版本号（`point_current_at` 写的就是这个形状：
        // 内容就是版本号本身，不带换行）。
        std::fs::write(layout.current_pointer_path(), "0.9.0").unwrap();

        let report = run_version_gc_inner(&layout, true, DEFAULT_KEEP_RECENT_VERSIONS);

        assert_eq!(report.failures, Vec::<String>::new());
        assert!(versions.join("0.9.0").join("forge.exe").exists(), "🔴 `current` 指着它 ⇒ 它是当前版本，即使最旧也不出界");
        assert!(versions.join("0.9.3").exists(), "最新的进保留窗口");
        assert!(versions.join("0.9.2").exists(), "第 2 新的也在窗口内");
        assert!(!versions.join("0.9.1").exists(), "出界的那个该被回收");
        assert_eq!(report.removed, 1, "4 个候选、当前版本不占配额、窗口留 2 个 ⇒ 删 1 个");
        assert_eq!(report.kept, 3);
        // 反证：判据认的是**形态**不是宿主平台——同一个 `versions/` 在 Windows 布局下
        // 是版本目录的**直接父目录**，而 unix 布局下它是"归档根"（另一个扫描根）。
        assert_eq!(
            layout.versioned_binary("0.9.3"),
            versions.join("0.9.3").join("forge.exe"),
            "Windows 布局的版本目录形状是 `versions\\<版本>\\forge.exe`（多一层 versions/、且必须带 .exe 扩展名）"
        );
        assert!(!looks_like_version_dir_name("forge.exe"), "可执行文件名不是版本目录名，别把内容判据当名字判据用");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 🔴 **用户点名的那条验收**：`--dry-run` 打印的"将删除"清单，必须与真跑实际删掉的
    /// 那些**逐项一致**（路径相等）。
    ///
    /// 做法：真跑前后各取一次**目录树快照**，比差集——而不是解析命令自己的输出（那等于拿
    /// 同一个来源自证）。差集里"直接被扫描根收纳的那一层"就是真删掉的版本目录集合。
    ///
    /// 判据有两个方向，缺一不可：
    /// - 清单里的每一个都真的被删了（`printed == vanished_top`）；
    /// - **没有任何清单之外的路径被删**（每个消失的路径都落在清单里某个目录的子树之内）
    ///   ——只看前一条的话，"清单说 3 个、实际删了 5 个"照样通过，而那正是最坏的方向。
    #[cfg(unix)]
    #[test]
    fn prune_dry_run_的清单与真跑删掉的逐项一致() {
        let home = short_temp_dir("prune-dryrun-eq-real");
        let layout = gc_comparison_fixture(&home);

        // ① `--dry-run`：先证明它**一个字节都没动**。
        let before = gc_snapshot(&home);
        let mut dry_out = Vec::new();
        let mut dry_err = Vec::new();
        let dry = run_prune_inner(&layout, true, DEFAULT_KEEP_RECENT_VERSIONS, true, &mut dry_out, &mut dry_err);
        let dry_out = String::from_utf8(dry_out).expect("输出必须是 UTF-8");
        assert_eq!(gc_snapshot(&home), before, "🔴 --dry-run 必须一个字节都不删（这是它唯一的存在理由）");
        assert!(dry.results.is_empty(), "--dry-run 不该产生任何删除结果");
        assert!(dry_err.is_empty(), "--dry-run 不该往 stderr 写东西: {:?}", String::from_utf8_lossy(&dry_err));
        let printed = gc_dry_run_paths(&dry_out);
        assert_eq!(dry.plan.doomed.len(), 3, "6 个候选、当前版本不出界也不占配额、窗口 2 ⇒ 出界 3 个（fixture 造错了的话这条先红）");
        // ⚠️ 这里**只要求"打了东西"**，不要求"打了 3 条"——写成 `printed.len() == 3` 的话，
        // "清单少打一条"那类 mutation 会先炸在这一行，**下面那条真正承载这条验收的身份断言
        // 就永远不会被执行到**（§107 的假红形态：红了，但红在别的断言上，等于没测到）。
        assert!(!printed.is_empty(), "清单必须逐条打出来，不是只报个数: {dry_out}");

        // ② 真跑。实际删掉了什么，从文件系统差集里取。
        let mut real_out = Vec::new();
        let mut real_err = Vec::new();
        let real = run_prune_inner(&layout, true, DEFAULT_KEEP_RECENT_VERSIONS, false, &mut real_out, &mut real_err);
        let after = gc_snapshot(&home);
        let vanished: std::collections::BTreeSet<PathBuf> = before.difference(&after).cloned().collect();

        assert_eq!(
            printed,
            gc_vanished_top_dirs(&layout, &vanished),
            "🔴 dry-run 打印的清单必须与真跑删掉的逐项相等（路径相等，不是个数相等）"
        );
        assert_eq!(real.removed(), printed.len(), "真跑的删除个数必须等于清单长度");

        // ③ **反方向**：真跑没有删掉任何清单之外的东西。
        //    ⚠️ 落点是"差集的**构成**"而不是"文件数相等"——形态不符的那两个目录本来就不该
        //    消失，而它们消没消失已经被这条包含关系覆盖了。
        for path in &vanished {
            assert!(
                printed.iter().any(|dir| path.starts_with(dir)),
                "真跑删掉了清单之外的路径：{}（清单：{:?}）",
                path.display(),
                printed.iter().map(|p| p.display().to_string()).collect::<Vec<_>>()
            );
        }

        // ④ 那 2 个反方向哨兵必须原封不动。
        assert!(layout.install_root.join("ios-artifact-pull-test/forge").exists(), "名字白名单必须挡住它");
        assert!(layout.install_root.join("staging/0.9.9/forge").exists(), "孙目录永不进扫描（约束⑨）");
        assert!(layout.versioned_binary("0.9.5").exists(), "当前版本必须原封不动");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 🔴 **交付时被点名要的证据**：`forge prune` 的删除集与 `forge update` 自动回收的删除集
    /// **在同一份目录上逐条相同**。
    ///
    /// 做法刻意选成"两条**不同的**入口跑在**同一份** directory 上"（`--dry-run` 天然不动盘
    /// ⇒ 它可以在真跑之前跑），而不是"造两个逐字相同的 fixture 各跑一条"——后者要靠"两份
    /// fixture 真的一模一样"这个额外前提，而那个前提本身就是又一个可能出错的地方。
    ///
    /// 自动路径那一侧用的是 `run_version_gc_inner`，也就是 `forge update` 成功之后那**唯一**
    /// 一个调用点调的函数。
    #[cfg(unix)]
    #[test]
    fn prune_与_update自动回收对同一份目录给出逐条相同的删除集() {
        let home = short_temp_dir("prune-eq-update-gc");
        let layout = gc_comparison_fixture(&home);

        // ① 手动路径：只算，不删。
        let before = gc_snapshot(&home);
        let mut dry_out = Vec::new();
        let mut dry_err = Vec::new();
        run_prune_inner(&layout, true, DEFAULT_KEEP_RECENT_VERSIONS, true, &mut dry_out, &mut dry_err);
        assert_eq!(gc_snapshot(&home), before, "dry-run 不许动盘——否则下面这两条比较的前提就不成立了");
        let printed = gc_dry_run_paths(&String::from_utf8(dry_out).expect("UTF-8"));

        // ② 自动路径：真删（`forge update` 换链成功之后调的就是它）。
        let report = run_version_gc_inner(&layout, true, DEFAULT_KEEP_RECENT_VERSIONS);
        let after = gc_snapshot(&home);
        let vanished: std::collections::BTreeSet<PathBuf> = before.difference(&after).cloned().collect();

        assert_eq!(report.failures, Vec::<String>::new());
        assert_eq!(
            printed,
            gc_vanished_top_dirs(&layout, &vanished),
            "🔴 prune 的删除集与 update 自动回收的删除集，在同一份目录上必须逐项相等"
        );
        assert_eq!(report.removed, printed.len(), "自动路径的计数也必须等于那份清单的长度");
        assert_eq!(report.bytes_freed, 3 * 10, "3 个 × 10 字节，两个入口对同一份目录报出的字节数必须一致");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 🔴 用户点名的第一条：**能在不检查/不下载更新的情况下独立跑**（离线也能清）。
    ///
    /// 用**构造**证明，而不是"声明一句它不联网"：这个 fixture 里**没有** `install-source.toml`、
    /// 也**没有**任何全局配置——`forge update` 那条路在 `resolve_manager_url` 那一步就会因为
    /// 找不到 manager 地址而失败，而 `run_prune_inner` 连参数里都没有 manager 地址这个东西。
    ///
    /// ⚠️ 先把"这两个文件确实不存在"作为**基础事实**断言出来再下结论（§㊺：探针要打原始事实，
    /// 不能只打结论——否则"没有配置"和"我没检查"在输出上同形）。
    ///
    /// ⚠️ **边界**：这证明的是"不需要任何 manager 配置"，**不是**"真断网下跑通了"。真断网那一格
    /// 本机没造（要拔网/放防火墙），留给 VM。
    #[cfg(unix)]
    #[test]
    fn prune_不需要任何_manager_配置_离线也能跑() {
        let home = short_temp_dir("prune-offline");
        let layout = Layout::from_home(&home);
        std::fs::create_dir_all(&layout.install_root).unwrap();
        make_version_dir(&layout.install_root, "0.9.0", "forge", b"x");
        make_version_dir(&layout.install_root, "0.9.1", "forge", b"y");

        // 基础事实：这台"机器"上没有任何一处能给出 manager 地址。
        assert!(!home.join(".forge/install-source.toml").exists(), "这个 fixture 里本就不该有 install-source");
        assert!(!home.join(".forge/config.toml").exists(), "这个 fixture 里本就不该有全局配置");
        assert!(!layout.link.exists(), "连当前版本指针都没建——prune 不该依赖它存在");

        let mut out = Vec::new();
        let mut err = Vec::new();
        let outcome = run_prune_inner(&layout, true, 0, false, &mut out, &mut err);

        assert_eq!(outcome.failed(), 0, "不该有失败: {:?}", String::from_utf8_lossy(&err));
        assert_eq!(outcome.removed(), 2, "保留 0 个 ⇒ 两个候选都被回收。能跑到这里就说明它没有依赖任何 manager 配置");
        assert!(!layout.versioned_binary("0.9.0").exists());
        assert!(!layout.versioned_binary("0.9.1").exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 没东西可删时必须是**一句明确的话**，而不是一段空白。
    ///
    /// "清理了 0 个"和"这段代码没跑到"在空白输出上完全同形（§㊽ 的形状）；`--dry-run` 更
    /// 要紧——它是用户拿来做决策的那一次调用，什么都不打印会让人以为命令坏了。
    #[cfg(unix)]
    #[test]
    fn prune_没东西可删时也要说清楚_且开关语义与自动路径一致() {
        let home = short_temp_dir("prune-nothing-to-do");
        let layout = Layout::from_home(&home);
        std::fs::create_dir_all(&layout.install_root).unwrap();
        make_version_dir(&layout.install_root, "0.9.0", "forge", b"x");
        make_version_dir(&layout.install_root, "0.9.1", "forge", b"x");

        for dry_run in [true, false] {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let outcome = run_prune_inner(&layout, true, DEFAULT_KEEP_RECENT_VERSIONS, dry_run, &mut out, &mut err);
            let out = String::from_utf8(out).expect("UTF-8");
            assert!(outcome.plan.doomed.is_empty(), "2 个候选、窗口 2 ⇒ 一个都不出界");
            assert!(out.contains("无需回收"), "dry_run={dry_run} 时必须明确说「没有东西可回收」，实际输出：{out}");
            assert!(!out.contains("已删除"), "dry_run={dry_run} 时不许出现「已删除」（没删过）");
            assert!(out.contains("保留最近 2 个"), "要把判定口径打出来，用户才知道「为什么留着」：{out}");
        }
        assert!(layout.versioned_binary("0.9.0").exists() && layout.versioned_binary("0.9.1").exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 手动入口与自动路径**读同一份保留窗口**：`FORGE_UPDATE_VERSION_GC_KEEP` 是唯一的旋钮，
    /// `forge prune` 刻意没有 `--keep`。
    ///
    /// 这条钉的是"两条路不会按不同窗口算出两个删除集"——那是 `--dry-run` 最不该有的分歧。
    /// 判据落在**行为**上：改了那个环境变量，手动路径的删除集必须跟着变。
    #[cfg(unix)]
    #[test]
    fn prune_的保留窗口与自动路径共用同一个环境变量() {
        let _guard = env_test_guard();

        let home = short_temp_dir("prune-shared-window");
        let layout = gc_comparison_fixture(&home);

        unsafe { std::env::remove_var(VERSION_GC_KEEP_ENV) };
        assert_eq!(keep_recent_versions(), DEFAULT_KEEP_RECENT_VERSIONS, "默认窗口");

        unsafe { std::env::set_var(VERSION_GC_KEEP_ENV, "4") };
        let mut out = Vec::new();
        let mut err = Vec::new();
        let outcome = run_prune_inner(&layout, true, keep_recent_versions(), true, &mut out, &mut err);
        unsafe { std::env::remove_var(VERSION_GC_KEEP_ENV) };

        assert_eq!(outcome.plan.doomed.len(), 1, "6 个候选、当前版本不占配额、窗口 4 ⇒ 只出界 1 个（默认窗口下是 3 个）");
        assert_eq!(outcome.plan.kept, 5);
        assert!(layout.versioned_binary("0.9.0").exists(), "--dry-run 不许动盘");
        let _ = std::fs::remove_dir_all(&home);
    }


    /// 🔴 **手动入口不受那个"自动回收"开关约束**——team-lead 2026-09-20 拍板，论证在
    /// `run_prune_inner` 的文档注释里（要点：开关防的是**自动**行为、`prune` 是**显式**行为；
    /// 而"用户一旦设了就再也清不掉"正是这次要修的那类问题在另一个入口上重演）。
    ///
    /// 判据是**两半都要成立**：
    /// ① 照常删（不能退化成"什么都不做"）；
    /// ② 那件事**可见**（打印出是哪个变量、并说明这次为什么照常跑）——静默绕过不合格，
    ///    静默不干活更不合格。
    ///
    /// 反证在另一条测试上：同一个开关在**自动路径**上仍然真的把回收关掉
    /// （`run_version_gc_关闭开关时不删任何东西`）。**两条合起来才是这个开关的语义边界**：
    /// 自动路径被它拦住、手动路径不被它拦住、但被拦与没被拦都看得见。
    ///
    /// ⚠️ 这条测试是**第一版的反面**：第一版写的名字是
    /// `prune_关闭开关时也什么都不删_与自动路径共用同一个开关`，断言的是"关掉时连集合都不算"。
    /// 那个设计被驳回了（见上），所以**不是**把断言调松，是整条换掉。
    #[cfg(unix)]
    #[test]
    fn prune_不受自动回收开关约束_但要说出来() {
        let home = short_temp_dir("prune-autogc-off");
        let layout = gc_comparison_fixture(&home);

        // ① 先证明"照常算"：dry-run 下不动盘。
        let before = gc_snapshot(&home);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let dry = run_prune_inner(&layout, false, DEFAULT_KEEP_RECENT_VERSIONS, true, &mut out, &mut err);
        let out = String::from_utf8(out).expect("UTF-8");
        assert_eq!(dry.plan.doomed.len(), 3, "开关关着也照样算出删除集——这正是「不受约束」那一半");
        assert!(out.contains(VERSION_GC_DISABLE_ENV), "要把「是哪个变量」说出来：{out}");
        assert!(out.contains("照常执行"), "要说清这次为什么照常跑：{out}");
        assert!(!out.contains("什么都不做"), "第一版那句「这次什么都不做」必须消失：{out}");
        assert!(dry.results.is_empty(), "--dry-run 仍然不许删");
        assert_eq!(gc_snapshot(&home), before, "--dry-run 仍然一个字节都不动");

        // ② 再证明"照常删"：真跑，窗口 0（除当前版本外全删）。
        let mut out2 = Vec::new();
        let mut err2 = Vec::new();
        let real = run_prune_inner(&layout, false, 0, false, &mut out2, &mut err2);
        assert_eq!(real.failed(), 0, "不该有失败：{:?}", String::from_utf8_lossy(&err2));
        assert_eq!(real.removed(), 5, "6 个候选里 0.9.5 是当前版本（不出界）、窗口 0 ⇒ 其余 5 个全删");
        assert!(!layout.versioned_binary("0.9.0").exists(), "🔴 开关关着也必须真的删——否则「设了就再也清不掉」原样重演");
        assert!(layout.versioned_binary("0.9.5").exists(), "当前版本照旧不出界");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 手动路径上的**失败形态**：逐条可见、失败数如实、退出码非 0。
    ///
    /// ⚠️ 与自动路径**刻意不同**（约束⑥）：那条路上"删不掉"只是报告里的一列，因为升级本身
    /// 已经完成；这条路上"清理"就是用户敲这条命令要的全部，把部分成功报成全成功就是 §㊽
    /// 那一族（用户以为盘清了，实际没有）。参照实现是 `cli/history.rs::gc` 的同一条取舍。
    ///
    /// 🔴 **与 `run_version_gc_删不掉时记进报告且不影响其余候选` 同一处改造**（2026-09-20 CI 红）：
    /// 失败**不再靠 `chmod 0o500` 诱导**（那挡不住 root，而 CI 就是 root），而是把
    /// `results` 当**入参**交给 [`render_prune_outcome`] —— 覆盖的是同一段渲染 + 计数代码，
    /// 却**不依赖运行身份**。
    ///
    /// ⚠️ 代价同样要说清楚：这条测试现在测的是**渲染与计数**，「删不掉的原样留在盘上」那句
    /// 从"确实删不掉"退化成"渲染没有碰盘"；真实的部分失败（unix 上的权限、Windows 上正在
    /// 运行的 `.exe`）在本机的非 root 与 CI 的 root 之间**没有共同的诱导方式**（见 §5.1 的边界）。
    #[cfg(unix)]
    #[test]
    fn prune_删不掉时逐条可见且退出码非0() {
        let home = short_temp_dir("prune-partial-failure");
        let layout = Layout::from_home(&home);
        let root = layout.install_root.clone();
        std::fs::create_dir_all(&root).unwrap();
        let deletable = make_version_dir(&root, "0.9.8", "forge", b"fine");
        // 失败项用**从来没存在过**的路径（`Err(NotFound)`），与权限失败落进同一分支，
        // 却与运行身份无关——理由见上。
        let vanished = root.join("0.9.9");
        let plan = VersionGcPlan {
            doomed: vec![
                VersionGcCandidate { name: "0.9.9".into(), path: vanished.clone(), bytes: 100 },
                VersionGcCandidate { name: "0.9.8".into(), path: deletable.clone(), bytes: 50 },
            ],
            candidates: 3,
            kept: 1,
            protected: Some("0.9.7".to_string()),
        };

        let mut out = Vec::new();
        let mut err = Vec::new();
        // 🔴 **仍然真走执行器**（不手工构造 `results`）：否则这条测试会变成纯渲染测试，
        // 而 `MUT-P4`（「删不掉也记成删成功」）就只剩下另一条测试能抓——防线宽度会被悄悄砍掉一半。
        let results = execute_version_gc_plan(&plan);
        let outcome = render_prune_outcome(&plan, results, false, &mut out, &mut err);

        let out = String::from_utf8(out).expect("UTF-8");
        let err = String::from_utf8(err).expect("UTF-8");
        assert_eq!(outcome.failed(), 1, "失败数必须如实记 1：{err}");
        assert_eq!(outcome.removed(), 1, "另一个照删——一次失败不中断整轮");
        assert!(err.contains("删除失败") && err.contains("0.9.9"), "失败的目录名与原因必须出现在 stderr：{err}");
        assert!(out.contains("另有 1 个没能删除"), "汇总不许把部分成功说成全成功：{out}");
        assert!(
            !out.contains("删除失败"),
            "逐条失败只走 stderr、不许混进机器面 stdout：{out}"
        );
        assert!(!deletable.exists(), "排在失败项后面的那一个必须真的被删掉");
        // 退出码只能靠这个纯函数测（`run_prune` 自己读真 HOME，注入不了）。
        assert_eq!(prune_exit_code(0), ExitCode::Success);
        assert_eq!(prune_exit_code(1), ExitCode::Infra, "🔴 有删不掉的就不许报成功");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 🔴 **一个待用户拍板的口径，先钉死成"当前行为"——这条测试不评判对错，只记录事实。**
    ///
    /// unix 上 `version_gc_scan_roots` 返回**两个**扫描根（安装根目录 + `versions/` 归档根），
    /// 而它们在**同一个候选池、同一个窗口**里按 mtime 排序。于是有这么一个有副作用的情形：
    /// 归档比**所有**安装版本都新时，**窗口会被归档占满，被删的反而是较新的"安装版本"**。
    ///
    /// ```
    /// versions/<归档A>（09-17）· versions/<归档B>（09-16）
    /// <root>/0.18.1（09-14）  · <root>/0.15.1（09-11）
    /// ⇒ 窗口 2 ⇒ 保留两个归档、删掉 0.18.1 与 0.15.1（**这两个是安装版本**）
    /// ```
    ///
    /// 上面那个形状是 2026-09-20 在**用户本机只读实测**到的（不是本机构造的），team-lead 拿给
    /// 用户之后**用户还没回答**：「窗口该按全部候选的 mtime 算，还是只按根目录下安装的版本算」。
    ///
    /// **这条测试的用处就在这里**：让那个决定有一个**落点**。用户选另一边时，改动落在
    /// `version_gc_scan_roots`（两个根合成一个池）或排序/闸门那一段，**这条会当场变红**
    /// 并把我回引到这个问题上——否则"改了窗口语义"这件事不会有任何东西提醒。
    /// ⚠️ **别把它的通过读成"这个口径已被认可"**：它只说"这是今天的行为"。
    #[cfg(unix)]
    #[test]
    fn run_version_gc_归档与安装目录共用一个窗口_记录当前口径_待用户拍板() {
        let home = short_temp_dir("upd-gc-merged-window");
        let layout = Layout::from_home(&home);
        let root = layout.install_root.clone();
        std::fs::create_dir_all(&root).unwrap();
        // 安装根：两个安装版本。
        for (name, age) in [("0.15.1", 900u64), ("0.18.1", 600)] {
            let dir = make_version_dir(&root, name, "forge", b"install");
            set_dir_age(&dir, age);
        }
        // 归档根：两个比上面【所有】安装版本都新的归档（真机上实测到的那个形状）。
        for (name, age) in [("0.18.11-79-g8f46414f", 300u64), ("0.18.11-79-g8f46414f-5ea912ad", 100)] {
            let dir = make_version_dir(&layout.versions_dir(), name, "forge", b"archive");
            set_dir_age(&dir, age);
        }

        let report = run_version_gc_inner(&layout, true, DEFAULT_KEEP_RECENT_VERSIONS);

        assert_eq!(report.failures, Vec::<String>::new());
        assert_eq!(report.removed, 2, "4 个候选、窗口 2 ⇒ 删 2 个");
        // 🔴 这两条记录的正是那个"有副作用的情形"，不是"期望它这样"：
        assert!(
            !root.join("0.18.1").exists() && !root.join("0.15.1").exists(),
            "当前口径下：两个【安装版本】都被删了（它们的 mtime 比归档旧）"
        );
        assert!(
            layout.archive_binary("0.18.11-79-g8f46414f").exists()
                && layout.archive_binary("0.18.11-79-g8f46414f-5ea912ad").exists(),
            "当前口径下：窗口被两个【归档】占满，它们被保留"
        );
        assert_eq!(report.kept, 2);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 环境变量那一层的默认值与显式覆盖——**只在这一条测试里读写这两个变量**，
    /// 其它编排测试一律走 `run_version_gc_inner` 显式传参（环境变量是进程级状态，
    /// `cargo test` 并发跑同一进程里的全部测试，靠 `set_var` 触发分支会污染同时跑的
    /// 其它测试，与 `hooks::gc` 那条同源）。
    #[test]
    fn version_gc_读取环境变量_默认值与显式覆盖() {
        let _guard = env_test_guard();

        unsafe { std::env::remove_var(VERSION_GC_DISABLE_ENV) };
        unsafe { std::env::remove_var(VERSION_GC_KEEP_ENV) };
        assert!(version_gc_enabled(), "默认（未设置环境变量）时必须是**开启**状态");
        assert_eq!(keep_recent_versions(), DEFAULT_KEEP_RECENT_VERSIONS, "默认时必须是内置默认值");

        unsafe { std::env::set_var(VERSION_GC_DISABLE_ENV, "1") };
        assert!(!version_gc_enabled(), "设置为 1 之后必须报告为关闭");
        unsafe { std::env::set_var(VERSION_GC_DISABLE_ENV, "0") };
        assert!(version_gc_enabled(), "设置为 0（不在真值集合里）之后必须仍是开启——不是任何非空值都算关闭");

        unsafe { std::env::set_var(VERSION_GC_KEEP_ENV, "5") };
        assert_eq!(keep_recent_versions(), 5);
        unsafe { std::env::set_var(VERSION_GC_KEEP_ENV, "0") };
        assert_eq!(keep_recent_versions(), DEFAULT_KEEP_RECENT_VERSIONS, "0 不是合法的保留数量，必须回退默认值而不是变成『保留 0 个』（那等于清空一切）");
        unsafe { std::env::set_var(VERSION_GC_KEEP_ENV, "not-a-number") };
        assert_eq!(keep_recent_versions(), DEFAULT_KEEP_RECENT_VERSIONS, "解析失败必须回退默认值，不是 panic 或者返回 0");

        unsafe { std::env::remove_var(VERSION_GC_DISABLE_ENV) };
        unsafe { std::env::remove_var(VERSION_GC_KEEP_ENV) };
    }

    /// 🔴 **约束①的端到端验收**：回收真的接在"换链成功 + 回读校验通过之后"，
    /// 而且它的原始事实（个数 + 字节数）真的走到了 `UpdateOutcome::Updated` 上。
    ///
    /// 这条是**唯一**能证明调用点接通了的证据——上面那一批全部直接调
    /// `run_version_gc_inner`，它们证明函数对，证明不了它被调用。
    /// 反证同时在这里：`live` 与软链必须逐字不变（回收没碰当前正在被解析的那一个）。
    #[cfg(unix)]
    #[tokio::test]
    async fn upgrade_happy_path_reclaims_out_of_window_version_dirs() {
        let h = harness("0.9.6");
        let (mgr, state) = mock_manager().await;
        let (gz, sha) = gunzip_ready(&fake_binary("9.9.9"));
        *state.latest.lock().unwrap() = "9.9.9".to_string();
        *state.body.lock().unwrap() = gz;
        *state.sha_header.lock().unwrap() = Some(sha);
        *state.version_header.lock().unwrap() = Some("9.9.9".to_string());

        // 老布局攒下来的 4 个版本目录，mtime 全都远早于"刚才造的归档"。
        for (name, age) in [("0.8.0", 400u64), ("0.8.1", 300), ("0.8.2", 200), ("0.8.3", 100)] {
            let dir = make_version_dir(&h.layout.install_root, name, "forge", b"fake-forge-bytes");
            set_dir_age(&dir, age);
        }
        let link_before = initial_target(&h);
        let live = h.layout.live_binary();

        let sock = sock_in(&h.home);
        let outcome = run_on(&h, &mgr, LocalVersion::Release("0.9.6".into()), false, false, &sock)
            .perform()
            .await
            .expect("happy path 不该失败");

        let gc = match &outcome {
            UpdateOutcome::Updated { gc, .. } => gc.clone(),
            other => panic!("该走升级支，实际: {other:?}"),
        };
        // 候选 = 4 个旧版本目录 + 本次归档（`versions/0.9.6`，刚建出来 ⇒ 最新）。
        // 留最近 2 个 ⇒ 归档 + 0.8.3；删 0.8.0/0.8.1/0.8.2。
        assert_eq!(gc.failures, Vec::<String>::new(), "这一格不该有失败: {:?}", gc.failures);
        assert_eq!(gc.removed, 3, "应当回收 3 个出界的版本目录，实际报告 {gc:?}");
        assert_eq!(gc.bytes_freed, 3 * b"fake-forge-bytes".len() as u64, "字节数必须是删除前实测的: {gc:?}");
        assert!(!h.layout.versioned_binary("0.8.0").exists(), "最旧的该被回收");
        assert!(!h.layout.versioned_binary("0.8.1").exists());
        assert!(!h.layout.versioned_binary("0.8.2").exists());
        assert!(h.layout.versioned_binary("0.8.3").exists(), "最近的一个仍在窗口内");
        assert!(h.layout.archive_binary("0.9.6").exists(), "本次刚造的归档是最新的一个，必须保留（回滚靠它）");
        // 🔴 反证：回收绝不能碰到"当前真正被解析到的那一个"。
        assert_eq!(link_target(&h.layout), link_before, "软链必须逐字不变");
        assert_eq!(link_target(&h.layout), live);
        self_check(&live, "9.9.9").await.expect("live 必须仍然是刚换上去的新版本");
        let _ = std::fs::remove_dir_all(&h.home);
    }

    /// 源码级哨兵：更新模块不能重新引入会在 BrokenPipe 下 panic 的直接打印宏；所有终端
    /// 文字必须经过可注入且吞掉展示写入错误的 `write_line`。
    #[test]
    fn update_output_has_no_direct_print_macros() {
        let source = include_str!("update.rs");
        let println_macro = ["println", "!", "("].concat();
        let eprintln_macro = ["eprintln", "!", "("].concat();
        assert!(!source.contains(&println_macro), "update.rs 不得直接使用 println!: {println_macro}");
        assert!(!source.contains(&eprintln_macro), "update.rs 不得直接使用 eprintln!: {eprintln_macro}");
    }

}
