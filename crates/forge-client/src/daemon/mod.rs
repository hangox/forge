//! daemon 骨架 + IPC 传输层（阶段4 第一片，docs/client/02「Daemon 与文件监听」）。
//!
//! **这次交付的范围**（team-lead 按风险/依赖拆分的第一片）：`forge daemon run` 起 unix
//! socket、newline-delimited JSON 一问一答，先接 `status`/`ensure-watch`/`stop`/
//! `debug-state` 四个命令（`ensure-watch`/`debug-state` 这次只是接受调用、返回结构对但
//! 内容空的骨架——真正的文件监听还没实现）；`~/.forge/daemon.lock` flock 单实例保证；
//! `forge daemon start/stop/status` 手动管理三个 CLI 子命令；`client::ensure_running_and_
//! connect()`——自动拉起 + 重连的独立能力，这次**不接入任何现有命令**（`pull`/`jobs`/
//! `cancel`/`status` 四个都不需要改），只交付能力本身 + 测试，接入是下一片的事。
//!
//! **明确不在这片范围内**：文件监听（`notify` 集成）、git HEAD watch、`sync-now`/
//! `proxy-info`、job-reserve/job-bind/job-release 这套 job 生命周期 IPC（耦合代理阶段5）、
//! `local_manifest` 落盘校准。`protocol::Request` 只声明这次实现的四个变体——协议里其它
//! 命令字符串打到这个 daemon 上会被 serde 内部标签枚举自然拒绝成"未知 cmd"的结构化错误
//! 响应，不是 panic，也不是被静默接受又什么都不做。
//!
//! **平台范围**（2026-09-14，docs/design/34 批次 1）：IPC 的**传输层**已经抽出跨平台边界
//! ——`transport` 模块给出 `IpcEndpoint`/`IpcListener`/`IpcStream` 三个类型，unix 侧落到
//! AF_UNIX domain socket（原有行为，语义未改），windows 侧落到命名管道 + 只允许当前用户的
//! 安全描述符。协议层（JSON Lines 一问一答）一行未改，两个平台共用同一份。
//!
//! ⚠️ **这不等于"Windows daemon 已经验收"**：Windows 侧在真机上要验的项（ACL 是否真的
//! 挡住别的用户、stale/异常退出恢复、auto-spawn）见 docs/design/34 §5.2，本仓库目前没有
//! Windows CI，那些项**一条都没有取到证据**。

pub mod client;
/// 命名管道里**与平台 API 无关**的那一半：判据表、文案、名字推导、时序常数，以及有界重试。
///
/// 单独一个模块的理由是**可测性**：命名管道的实现整块是 `cfg(windows)`
/// （`transport.rs` 里的 `windows_transport`），在 macOS/Linux 上不参与编译 ⇒ 写在那里的
/// 单测本仓库现有 CI（Linux + macOS）一次都不会执行。而"这些 Windows-only 用例到底测没测
/// 东西"正是没有被回答过的问题（docs/design/34 批次 5 前置、`docs/testing/09` §㊸）。
/// 把"输入 → 输出"能判定的那一半搬到这里之后，它们在任何平台上都能跑；Windows 侧只负责把
/// 真实的 API 返回值接上去。
///
/// ⚠️ **不改变"真机语义还没验"**：`CreateNamedPipeW` / `GetNamedPipeServerProcessId` 是否真的
/// 按这里假设的方式返回，只有真机项能回答（docs/design/34 §5.2）。
///
/// 条件编译的取向是"只在需要它的时候编译"：Windows 上（`cfg(windows)`，即
/// `windows_transport` 存在时）必须有；其它平台只在跑单测时要（`cfg(test)`），
/// 否则会留下一个纯为测试而存在的空壳模块。
#[cfg(any(windows, test))]
pub(crate) mod pipe_policy;
pub mod protocol;
pub mod server;
pub mod transport;

use std::path::PathBuf;

use anyhow::{Context, Result};

/// `~/.forge/daemon.sock`——**一台机器上一个 IPC 实例的标识**，两个平台都用它寻址。
///
/// - unix：它就是 socket 文件的路径。
/// - windows：**这个名字不落盘**。命名管道没有文件系统实体，"地址"是由这个路径 + 当前用户
///   SID 派生出的管道名（`transport::IpcEndpoint::display()` 能看到实际的）。它仍然必须存
///   在，因为它是 `--sock` 覆盖、`daemon.lock`/`daemon.log` 落点这三件事的推导基准——三者
///   在两个平台上都要同一套语义，否则"父子进程对 daemon 到底该监听哪个地址"就又会长出
///   两套判据（`client.rs::spawn_daemon_detached` 记着那个真实 bug）。
///
/// 跟 `forge_home()` 同一套"只算路径，不隐式建目录"的约定（`config::global::forge_home`
/// 文件头）。
pub fn socket_path() -> Result<PathBuf> {
    Ok(crate::config::forge_home()?.join("daemon.sock"))
}

/// `~/.forge/daemon.lock`（docs/client/02「单实例保证」）。
pub fn lock_path() -> Result<PathBuf> {
    Ok(crate::config::forge_home()?.join("daemon.lock"))
}

/// `~/.forge/daemon.log`（docs/client/02「CLI 自动拉起」："detach、日志入
/// `~/.forge/daemon.log`"）。
pub fn log_path() -> Result<PathBuf> {
    Ok(crate::config::forge_home()?.join("daemon.log"))
}

/// 三个路径共享同一个父目录（`~/.forge/`），调用方（`server::run`/`client::
/// spawn_daemon_detached`）都需要"这个目录存在"这个前提，抽出来避免每处各写一遍
/// `create_dir_all`。
pub(crate) fn ensure_forge_home() -> Result<PathBuf> {
    let dir = crate::config::forge_home()?;
    std::fs::create_dir_all(&dir).with_context(|| format!("创建 {} 失败", dir.display()))?;
    Ok(dir)
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::path::PathBuf;

    /// daemon 测试专用临时目录。
    ///
    /// **unix 分支为什么必须是 `/tmp` 而不是 `std::env::temp_dir()`**：unix socket 路径有长度
    /// 上限（`sockaddr_un.sun_path`，macOS 104 / Linux 108 字节），而 macOS 的 `$TMPDIR` 形如
    /// `/var/folders/xx/xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx/T/`，本身就已经超过 60 字节 ⇒
    /// `UnixListener::bind`/`UnixStream::connect` 在字符串长度这一步就失败（`InvalidInput: path
    /// must be shorter than SUN_LEN`）。产品代码的真实路径（`~/.forge/daemon.sock`）远比这短，
    /// 不受影响，纯粹是测试 fixture 的问题。
    ///
    /// **windows 分支用 `std::env::temp_dir()`**：命名管道没有 `sun_path` 这个上限，而
    /// `PathBuf::from("/tmp")` 在 Windows 上会解析成**当前盘的根目录** `\tmp`，
    /// `create_dir_all` 在没有管理员权限时可能直接失败。
    pub(crate) fn short_temp_dir(name: &str) -> PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let dir = temp_root().join(format!("fgd-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建测试用临时目录失败");
        dir
    }

    #[cfg(unix)]
    fn temp_root() -> PathBuf {
        PathBuf::from("/tmp")
    }

    #[cfg(not(unix))]
    fn temp_root() -> PathBuf {
        std::env::temp_dir()
    }
}
