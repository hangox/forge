//! IPC 客户端半边（docs/client/02「启动方式」「CLI 自动拉起」）——`connect_and_send()`
//! 给"手动管理"三个子命令（`forge daemon stop/status`、`forge debug state`）用，
//! `ensure_running_and_connect()` 是"自动拉起 + 重连"这个能力本身。
//!
//! **这一片明确不接入任何现有命令**（`pull`/`jobs`/`cancel`/`status` 四个都不改）——
//! `ensure_running_and_connect()` 这次只有它自己的测试在用它，`forge daemon start` 用它
//! 是例外（`start` 的职责定义就是"手动拉起"，不是"现有命令顺手接上 daemon"，两者不是
//! 同一件事）。

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};

use super::protocol::{Request, RequestEnvelope};
use super::server::send_and_receive as raw_send_and_receive;
use super::transport::{IpcEndpoint, IpcStream};

const RECONNECT_ATTEMPTS: u32 = 10;
const RECONNECT_DELAY: Duration = Duration::from_millis(500);

/// 一次连接、发一条请求、收一条响应——不复用连接（每个 CLI 命令的生命周期本来就短，
/// 复用连接换不来什么，反而要多处理"连接何时关闭"）。daemon 不在跑时，`IpcStream::
/// connect` 本身就会失败（unix：`ErrorKind::NotFound`/`ConnectionRefused`，取决于 socket
/// 文件是否存在；windows：管道名不存在时同样是 `NotFound`），调用方
/// （`cli::daemon`/`cli::debug`）据此判断"daemon 没在运行"，不特殊处理
/// 成别的错误类型——这几个命令本来就是"手动管理/只读查看"，daemon 不在跑是一种正常、
/// 需要如实告知的状态，不是这个函数自己失败了（函数本身仍然对 `Err` 一视同仁地返回，
/// 区分"没在运行"和"真的出错了"是调用方的职责，因为只有调用方知道这条命令期望哪种
/// 语义——`status`/`debug state` 遇到前者该打印"未运行"，`stop` 遇到前者该打印"已经是
/// 停止状态"，同一个 `Err` 在不同命令里对应不同的用户文案，不该在这一层就替所有调用方
/// 做统一决定）。
pub async fn connect_and_send(sock_path: &Path, request: Request) -> Result<serde_json::Value> {
    let endpoint = IpcEndpoint::from(sock_path);
    let mut stream = IpcStream::connect(&endpoint)
        .await
        .with_context(|| format!("连接 daemon IPC 端点 {} 失败", endpoint.display()))?;
    raw_send_and_receive(&mut stream, &RequestEnvelope::new(request)).await
}

/// docs「CLI 自动拉起（默认，已定）」：`forge <cmd>` 连 socket 失败 → fork 出 `forge daemon
/// run`（detach、日志入 `~/.forge/daemon.log`）→ 重连（500ms×10 退避）。
///
/// 🔴 **`setsid` 是必须的，2026-09-16 实测确认**（原文这里写的是"如果以后发现日常使用中
/// daemon 会在终端关闭时被 SIGHUP 杀掉，再补 setsid，这次不提前实现一个没有被真实症状驱动
/// 的机制"——真实症状到了，见下）。
///
/// **机制**：终端被销毁（pty 主端关闭）时，内核只向**当时的前台进程组**发 SIGHUP。不加
/// `setsid` 时 daemon 会继承拉起它那个进程的进程组，于是"会不会被带走"完全等价于
/// **"关终端那一刻它在不在前台进程组里"**——判据就是 `ps -o pid,pgid,tpgid,stat` 里
/// `tpgid == pgid`（即 `stat` 带 `+`）。三场景实测（tmux，真 pty，`FORGE_HOME` 隔离，
/// 未修复的二进制）：
///
/// | 场景 | daemon 的 pgid/tpgid | 关终端后 |
/// |---|---|---|
/// | **A1** `daemon start`（交互式 shell，**立刻**关终端） | 同组、`S+` | ❌ 死 |
/// | **A2** `daemon start`（交互式 shell，2 秒后关） | `tpgid`=shell 的组、`S` | ✅ 存活 |
/// | **B** `sh -c 'daemon start; sleep 300'`（长期占前台的进程拉起） | 同组、`S+` | ❌ 死 |
///
/// A1/A2 只差"什么时候关"，因为**有作业控制的交互式 shell 要晚一拍**才用 `tcsetpgrp`
/// 把终端拿回来（密集采样）：命令返回后的第一个瞬间前台组**仍是** daemon 那个组，
/// 约 0.5 秒后才变成 shell 自己的组。⇒ A 路径上这个暴露窗口只有亚秒级。
/// 🔴 **而 B 路径上它是整个构建时长**——真实链路正是 B：`forge run` 首次拉起 daemon 时
/// daemon 是它的子进程、与它同组，而 `forge run` 要一直驻留等构建结束 ⇒ 构建进行中关终端，
/// daemon 与 `forge run` 一起被打掉（qa 2026-09-16 用真实 `forge run` 实测确认，两条路径
/// 的结论相反，别只看到 A2 就以为"没事"）。
///
/// **修法**：子进程在 exec 前 `setsid()`——它自成一个新会话，**没有控制终端**，因此永远
/// 不在任何终端的前台进程组里。副作用是它也不再响应任何终端信号（那正是"守护进程"的定义）。
/// 三条路径一起变好，A1 那个亚秒窗口也一并消掉（不再依赖"shell 收不收回前台"）。
pub async fn ensure_running_and_connect(sock_path: &Path) -> Result<IpcStream> {
    let exe = std::env::current_exe().context("获取当前可执行文件路径失败")?;
    ensure_running_and_connect_with(sock_path, &exe).await
}

/// 【测试用可注入可执行文件路径版本，`pub` 不是 `pub(crate)`】`ensure_running_and_connect()`
/// 硬编码 `std::env::current_exe()`——在单元测试（`src/` 里的 `#[cfg(test)]`）里这个值是
/// 测试 harness 二进制，不是 `forge` 本体，没有 `daemon run` 这个子命令，直接测公开入口
/// 会在拉起那一步必然失败；而 `CARGO_BIN_EXE_forge` 这个环境变量 cargo **只保证在集成
/// 测试（`tests/` 目录）里设置**，单元测试里读不到——所以这个可注入版本必须开到集成测试
/// 能调用到的可见性，验证"自动拉起真实子进程"这个性质的测试放在
/// `tests/daemon_auto_spawn.rs`，不是这个文件的 `#[cfg(test)] mod tests`。
pub async fn ensure_running_and_connect_with(sock_path: &Path, exe: &Path) -> Result<IpcStream> {
    let endpoint = IpcEndpoint::from(sock_path);
    if let Ok(stream) = IpcStream::connect(&endpoint).await {
        return Ok(stream);
    }

    spawn_daemon_detached(exe, sock_path).context("拉起 daemon 失败")?;

    for _ in 0..RECONNECT_ATTEMPTS {
        tokio::time::sleep(RECONNECT_DELAY).await;
        if let Ok(stream) = IpcStream::connect(&endpoint).await {
            return Ok(stream);
        }
    }

    anyhow::bail!(
        "daemon 拉起后仍连接失败（重试 {RECONNECT_ATTEMPTS} 次，每次间隔 {RECONNECT_DELAY:?}）"
    )
}

/// 【`--sock` 必须显式传给子进程,不能让子进程自己猜】这里曾经有一个真实 bug：子进程
/// `forge daemon run` 不带任何参数时会绑定**真实** `~/.forge/daemon.sock`——如果调用方
/// （比如测试）传进来的 `sock_path` 是别的路径（临时目录），父子两边对"daemon 到底该
/// 监听哪个 socket"完全没有达成一致，父进程在错误的路径上重连 10 次全部失败，子进程
/// 则在真实路径上默默起了一个不会被这次调用清理的孤儿实例（真实踩到过：一次测试运行后
/// `~/.forge/daemon.sock`/`daemon.lock` 平白出现了，`ps` 一查确实有一个孤儿 `forge
/// daemon run` 进程）。修法：**始终**显式传 `--sock`，不依赖子进程的默认值——对真实
/// 生产路径（`sock_path` 就是 `~/.forge/daemon.sock`）这个参数只是显式声明了本来就相同
/// 的值，不改变行为；对测试的临时路径，这才是让父子两边真正指向同一个 socket 的关键。
/// `--lock`/日志文件同理跟着 `sock_path` 的父目录走（`cli::daemon::run_foreground` 那边
/// "给了 `--sock` 就让 lock 落在它的父目录"这个约定），不需要再单独传一个 `--lock`。
fn spawn_daemon_detached(exe: &Path, sock_path: &Path) -> Result<()> {
    let log_dir = sock_path.parent().context("sock_path 没有父目录")?;
    std::fs::create_dir_all(log_dir).with_context(|| format!("创建 {} 失败", log_dir.display()))?;
    let log_path = log_dir.join("daemon.log");
    let log_out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("打开 {} 失败", log_path.display()))?;
    let log_err = log_out.try_clone().context("克隆日志文件句柄失败")?;

    // 🔴 **Windows 专属坑（真机 job 2089083 复现，实际现象是"`daemon start` 挂起 20+
    // 分钟"）**：见下方 `prevent_inheriting_our_own_std_handles` 的文档注释——必须在
    // `.spawn()` **之前**调用，不能在之后（继承发生在 `CreateProcess` 调用那一刻）。
    #[cfg(windows)]
    prevent_inheriting_our_own_std_handles();

    let mut command = std::process::Command::new(exe);
    command
        .arg("daemon")
        .arg("run")
        .arg("--sock")
        .arg(sock_path)
        // 🔴 daemon 是**常驻**的，而拉起它的那个 `forge` 可能自己就是被 UI 重跑起来的
        // （环境里有 `FORGE_INVOCATION_ID`，docs/client/13 §四 阶段 0.2）。不清掉的话
        // 这个值会跟着 daemon 活很久，之后由它起的任何 `forge` 进程都会拿到一个**别人的**
        // 运行 id；而"拿到别人的 id"与"自己生成一个"在两边都看不出差别（§㉟ 那一族）。
        // 清掉之后，daemon 起的每个子进程要么由 `ui::spawn_forge` 显式设置新值、要么自己生成。
        .env_remove(crate::clientlog::INVOCATION_ID_ENV)
        .stdin(std::process::Stdio::null())
        .stdout(log_out)
        .stderr(log_err);

    // 🔴 **必须在 `.spawn()` 之前挂 `pre_exec`**（理由同 Windows 那句：这是控制 fork 与
    // exec 之间那一步的钩子，spawn 之后挂等于没挂，而且**不报错**）。
    // 为什么是 setsid 而不是 setpgid：`setpgid(0,0)` 只是换一个进程组，**新组仍然属于同一个
    // 会话、仍然可能被放到终端前台**（本仓库 `hooks/supervision/unix.rs` 用 `setpgid` 是为了
    // "别把用户终端的进程组当自己的"，与这里的目标不同）；这里要的是**脱离会话**，只有
    // `setsid` 能做到。见 `ensure_running_and_connect` 文档注释里那张三场景实测表。
    #[cfg(unix)]
    {
        // SAFETY：`setsid` 是 async-signal-safe 的系统调用，且是 fork 出的子进程在 exec
        // 之前唯一执行的操作（与 `hooks/supervision/unix.rs` 的 `setpgid` 同一形态）。
        // 它不会失败：调用者刚 fork 出来、pid 与继承来的 pgid 必然不同 ⇒ 不是进程组长
        // （`setsid` 唯一的失败原因是 EPERM「调用者已经是进程组组长」）。真失败了也要返回
        // Err —— 那说明我们对"刚 fork 的子进程"这个前提理解错了，宁可 spawn 失败也不要
        // 静默地把一个会被终端带走的 daemon 当成"已经守护化了"。
        unsafe {
            use std::os::unix::process::CommandExt;
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    command.spawn().context("spawn daemon 进程失败")?;
    Ok(())
}

/// **Windows 专属**：清掉本进程自己 stdin/stdout/stderr 的 `HANDLE_FLAG_INHERIT` 位，
/// 防止即将 `spawn` 的**孙进程**（常驻后台 daemon）意外继承它们。
///
/// 🔴 **真机复现过的真实 bug，不是理论推演**：`test-client-windows` 的"daemon 完整生命周期"
/// 验收里，`forge daemon status`/`stop` 立即返回，唯独 `forge daemon start` 挂起 20 分钟
/// 直到 job 被手动取消——三条命令走的是同一份 `daemon/client.rs`，唯一的区别是只有
/// `start`（经 `ensure_running_and_connect` → `spawn_daemon_detached`）会 spawn 一个
/// **常驻**的孙进程。
///
/// **根因**：Rust `std::process::Command` 在 Windows 上只要给子进程传了任何显式 stdio
/// 句柄（这里是 `Stdio::null()` + 两个日志文件），底层 `CreateProcess` 就必须整体设
/// `bInheritHandles = TRUE`——而这**不是**"只继承我明确指定的那 3 个"，是"继承本进程当前
/// **全部**标记为可继承的句柄"。当 `forge daemon start` 本身是被一个捕获了它 stdout/
/// stderr 的调用方启动时（管道，例如 `powershell & ... 2>&1`、IDE 子进程调用、CI 脚本、
/// 任何把它当子进程 spawn 并 pipe 输出的自动化），本进程自己的 `STD_OUTPUT_HANDLE`/
/// `STD_ERROR_HANDLE` 就是那个管道的**写端**；孙进程会拿到这份写端的重复句柄，而它是
/// **长期存活**的——只要它还在跑，这个写端就永远不会关闭 ⇒ 调用方等 EOF 会永久挂起，
/// **即使 `daemon start` 自己早已退出**（挂起的是调用方的读循环，不是这条命令本身）。
///
/// **修法**：`spawn` 之前把本进程自己这三个标准句柄的 `HANDLE_FLAG_INHERIT` 位清掉——
/// 这个标志只管"会不会被子进程继承"，不影响本进程自己继续读写它们（下面 `println!`
/// 之类的输出不受影响）。孙进程从此拿不到这份句柄，管道能在 daemon 存活期间正常关闭。
///
/// ⚠️ **有意收窄，不是"通用防泄漏方案"**：这里只清 3 个标准句柄，不去枚举/清理进程里
/// 其它所有可继承句柄（那需要 `STARTUPINFOEX` + `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`
/// 才能做到"精确只继承我传的这几个"，是一次更大的重写）。这是本仓库唯一已知、且真机
/// 复现过的泄漏路径；别的潜在泄漏源等真机再暴露出来再修，不要在没有证据时假装已经堵死
/// 了所有口子。
#[cfg(windows)]
fn prevent_inheriting_our_own_std_handles() {
    use windows_sys::Win32::Foundation::{
        HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
    };
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };

    // SAFETY：`GetStdHandle` 是只读查询自己进程的标准句柄；`SetHandleInformation` 只翻
    // 一个标志位，不改变句柄本身的语义/所有权。两者都是有文档的 kernel32 API，参数都是
    // Win32 定义的常量或刚查到的句柄，没有生命周期/别名问题。
    unsafe {
        for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            let handle: HANDLE = GetStdHandle(which);
            // 空/无效句柄意味着"这个标准流当前没有对应的真实句柄"（比如以 Windows 服务
            // 身份跑、没有控制台，或者这一路早被重定向到 NUL）——没有可泄漏的东西，
            // 跳过而不是硬失败：这是一次尽力而为的清理，不是必须成功的前置条件。
            if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

// 【`ensure_running_and_connect_with` 的测试在 `tests/daemon_auto_spawn.rs`，不在这里】
// 验证"真的拉起一个 `forge daemon run` 子进程"需要 `CARGO_BIN_EXE_forge`——这个环境变量
// cargo 只保证在集成测试（`tests/` 目录）里设置，单元测试（这里）里读不到；勉强在这里用
// `std::env::var` 读会在正常 `cargo test` 下静默拿不到值，测试要么被迫 panic 要么被迫
// 跳过，两者都不如把测试放到它真正能工作的地方。

#[cfg(windows)]
#[cfg(test)]
mod tests {
    use super::prevent_inheriting_our_own_std_handles;
    use windows_sys::Win32::Foundation::{
        GetHandleInformation, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
    };
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_OUTPUT_HANDLE};

    /// 🔴 **回读版正对照**——不是"调用了就当作生效"，是真的去问内核这个标志位现在是什么。
    /// 这条测试直接对应真机 job 2089083 的复现：`forge daemon start` 在输出被捕获时
    /// 挂起 20+ 分钟，根因是常驻孙进程继承了本进程的 `STD_OUTPUT_HANDLE`/
    /// `STD_ERROR_HANDLE`（那个捕获管道的写端），写端永不关闭 ⇒ 调用方等 EOF 永久挂起。
    /// 见 `prevent_inheriting_our_own_std_handles` 文档注释的完整根因分析。
    ///
    /// 收尾会把标志尽量还原——不让这条测试悄悄改变测试进程剩余部分对这个句柄的继承语义
    /// （尽管这个标志只影响"未来会不会被子进程继承"，不影响本进程自己读写它）。
    #[test]
    fn windows_prevent_inheriting_our_own_std_handles_actually_clears_the_inherit_bit() {
        // SAFETY：`GetStdHandle`/`GetHandleInformation`/`SetHandleInformation` 都是只读查询
        // 或翻一个标志位的文档化 kernel32 API；这里只操作本进程自己的标准句柄。
        unsafe {
            let handle = GetStdHandle(STD_OUTPUT_HANDLE);
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                // 测试 harness 有时没有真实的 STD_OUTPUT_HANDLE（比如被重定向到某种特殊
                // 对象、或完全没有）——这种环境下"清什么"都没有意义，如实跳过而不是硬拼一个
                // 假句柄去满足断言（那样就不是在测真实机制了）。
                eprintln!("跳过：这个测试进程没有可用的 STD_OUTPUT_HANDLE");
                return;
            }

            let mut original_flags: u32 = 0;
            assert_ne!(
                GetHandleInformation(handle, &mut original_flags),
                0,
                "GetHandleInformation 查询失败，无法建立前提（前提不成立时下面的结论也就\
                 与真实行为无关了——§㊺）"
            );

            prevent_inheriting_our_own_std_handles();

            let mut after_flags: u32 = 0;
            assert_ne!(
                GetHandleInformation(handle, &mut after_flags),
                0,
                "调用之后再次查询 GetHandleInformation 失败"
            );
            assert_eq!(
                after_flags & HANDLE_FLAG_INHERIT,
                0,
                "调用之后 STD_OUTPUT_HANDLE 的 HANDLE_FLAG_INHERIT 位必须被清掉——不清掉的话\
                 常驻 daemon 孙进程会继续继承它，真机 job 2089083 复现的 20+ 分钟挂起就是这个"
            );

            SetHandleInformation(
                handle,
                HANDLE_FLAG_INHERIT,
                original_flags & HANDLE_FLAG_INHERIT,
            );
        }
    }
}
