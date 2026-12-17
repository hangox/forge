//! 远程求助命令的执行器（docs/design/36 §9.1）。
//!
//! # 契约（逐条来自 §9.1，改动前先回读那一节）
//!
//! * 以**求助方用户身份**、在**会话工程目录**下执行：`$SHELL -l -c '<command>'`
//!   （`$SHELL` 为空/未设时用 `/bin/sh`）。命令整体作为一个 argv 交给 shell —— **管道与
//!   重定向在对方机器上执行**，不是本地解析后逐段转义（那会让管道失效，而失效的样子是
//!   "命令跑起来了但结果是空的"，比报错难查得多）。
//! * `stdin` = `/dev/null`：不给交互式程序任何机会读到终端（这条路径上根本没有终端），
//!   也避免子进程从 daemon 的 stdin 里读到本不该给它看的东西。
//! * 环境继承 daemon 的，额外加 `FORGE_DEBUG_SESSION=<sid>`（让被执行的脚本能识别
//!   "我现在是在一次远程求助里跑的"）。
//! * 每条命令一个**独立进程组**，超时/取消时对整个组发信号（只杀 shell 本身会留下
//!   孤儿孙进程继续跑——`sleep 1000 & sleep 1000` 正是那条验收用例）。
//! * 超时：先 `SIGTERM` 整组，`TERM_GRACE` 后 `SIGKILL`。
//! * 单条命令输出上限 `OUTPUT_LIMIT_BYTES`（stdout + stderr **合计**），超出部分丢弃并
//!   标记 `truncated`。
//!
//! # 两处"看起来可以省、其实不能省"的地方
//!
//! 🔴 **① 超过上限之后必须继续把管道读空。** 停读只是不再转发，但**继续 `read` 并把字节
//! 丢掉**——否则子进程写满管道缓冲区后会永久阻塞在 `write` 上，于是"命令输出太多了"表现为
//! **命令永远不结束**（直到超时，然后报一个和真实原因无关的 `timedOut`）。这个失效形态
//! 与"命令真的卡住了"完全同形。
//!
//! 🔴 **② 主动终止之后要清整个组，不能只等组长退出。** 组长（我们直接 spawn 的那个 shell）
//! 退出**不代表**组里没别的进程了——`sh -c 'sleep 1000 & sleep 1000'` 里那两个 `sleep` 是
//! 组内的孙进程，shell 可以立刻退出而它们继续活着。所以终止路径统一是"TERM 整组 → 等组长
//! → 组内还有幸存者就 KILL 整组"。

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

/// 默认超时（§9.1）。协助方可以用 `--timeout` 覆盖。
pub const DEFAULT_TIMEOUT_SECONDS: u32 = 60;
/// 单条命令允许的最长超时（§9.1"最长 600 秒"）。
pub const MAX_TIMEOUT_SECONDS: u32 = 600;
/// 单条命令的输出上限，**stdout + stderr 合计**（§9.1）。
pub const OUTPUT_LIMIT_BYTES: usize = 1024 * 1024;
/// `SIGTERM` 之后等多久上 `SIGKILL`（§9.1"3 秒"）。
///
/// ⚠️ 与 `hooks/supervision/unix.rs` 的 `HOOK_TERM_GRACE`（10 秒）**取值不同，是刻意的**：
/// 那边是构建 hook，脚本 "trap TERM 然后体面收尾"（写日志、清理临时目录）是常态，宽限要给够；
/// 这边是**交互式排障**，协助方在等这一条命令的结果，10 秒的宽限只会让"命令卡住了"的体感
/// 更糟。两个数字各自有依据，不是一个抄另一个。
pub const TERM_GRACE: Duration = Duration::from_secs(3);

/// 命令的哪一路输出。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

/// 执行过程中**实时**产出的字节块（转发给协助方用的就是这些）。
#[derive(Debug)]
pub struct StreamChunk {
    pub stream: Stream,
    pub bytes: Vec<u8>,
}

/// 一次执行的完整结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecOutcome {
    /// **用于透传给协助方的退出码**：正常结束是进程自己的退出码；被信号杀死是 `128 + 信号号`
    /// （§10："信号杀死 → 128 + 信号编号"，与 shell 的 `$?` 一致）。
    pub exit_code: i32,
    /// 被哪个信号杀死的（正常退出是 `None`）。
    pub signal: Option<i32>,
    /// 是否因为**超时**被我们终止的。
    pub timed_out: bool,
    /// 是否因为**协助方取消**（或会话结束）被我们终止的。
    ///
    /// ⚠️ **它不进线上载荷**（§8 的 `ExitPayload` 只有 exitCode/signal/timedOut/truncated/
    /// durationMs）：取消这条路径上协助方已经自己在退出了（§10：本地 Ctrl+C → 发 Cancel →
    /// 最多等 3 秒 → 退出 130），远端这个标志是给**求助方的审计日志**用的——
    /// "这条命令是超时死的还是被取消的"在事后看日志时是两件不同的事。
    pub cancelled: bool,
    /// 输出是否被截断（触到 `OUTPUT_LIMIT_BYTES`）。
    pub truncated: bool,
    pub duration_ms: u64,
    /// 实际保留下来的输出（受上限约束）。**与实时转发出去的那些字节是同一份内容**——
    /// 审计日志要记的就是"协助方到底看到了什么"。
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// 一次执行的输入。
pub struct RunOptions<'a> {
    pub command: &'a str,
    /// 会话工程目录（§9.1：命令在求助方的工程目录下执行）。
    pub cwd: &'a Path,
    /// 会话 id，进 `FORGE_DEBUG_SESSION`。
    pub session_id: &'a str,
    pub timeout: Duration,
    /// 会话结束 / 协助方发 `Cancel` 时触发。
    pub cancel: CancellationToken,
}

/// 跑一条命令，边跑边把输出块发给 `chunks`（调用方负责转发给协助方）。
///
/// 返回时进程组已经清理干净（含孙进程），`chunks` 也已经不会再收到东西。
#[cfg(unix)]
pub async fn run_command(opts: RunOptions<'_>, chunks: UnboundedSender<StreamChunk>) -> Result<ExecOutcome> {
    let shell = std::env::var("SHELL").unwrap_or_default();
    let shell = if shell.trim().is_empty() { "/bin/sh".to_owned() } else { shell };

    let started = Instant::now();
    let mut command = tokio::process::Command::new(&shell);
    command
        .arg("-l")
        .arg("-c")
        .arg(opts.command)
        .current_dir(opts.cwd)
        .env("FORGE_DEBUG_SESSION", opts.session_id)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // 关掉 tokio 自己的"父进程退出就杀子进程"逻辑：这条命令属于**会话**，不属于我们
        // 这个进程的生命周期——由超时/取消/会话结束三条路径显式管理（`kill_on_drop` 开着
        // 的话，一次意外的 `Child` 提前 drop 会静默杀掉一个正在跑的命令）。
        .kill_on_drop(false);

    // SAFETY：`setpgid` 是 async-signal-safe，是 fork 出的子进程在 exec 前唯一执行的操作，
    // 让 pid==pgid 与子进程创建原子发生（不存在"进程已经跑起来、还没来得及记下 pgid"的
    // 窗口）。形态与 `hooks/supervision/unix.rs`、`forge-runner::exec::host` 一致。
    unsafe {
        command.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = command
        .spawn()
        .with_context(|| format!("用 {shell} 启动命令失败（工程目录 {}）", opts.cwd.display()))?;
    let pid = child.id().context("刚 spawn 的子进程没有 pid")? as i32;

    // 上限是**两路合计**的，所以计数与截断标志在所有读者之间共享。
    let used = Arc::new(AtomicUsize::new(0));
    let truncated = Arc::new(AtomicBool::new(false));
    let collect = Arc::new(tokio::sync::Mutex::new((Vec::new(), Vec::new())));

    let stdout = child.stdout.take().context("没拿到 stdout 句柄")?;
    let stderr = child.stderr.take().context("没拿到 stderr 句柄")?;
    let reader_out = tokio::spawn(pump(stdout, Stream::Stdout, chunks.clone(), Arc::clone(&used), Arc::clone(&truncated), Arc::clone(&collect)));
    let reader_err = tokio::spawn(pump(stderr, Stream::Stderr, chunks, Arc::clone(&used), Arc::clone(&truncated), Arc::clone(&collect)));

    let wake = tokio::select! {
        status = child.wait() => Wake::Exited(status.context("等待命令退出失败")?),
        () = tokio::time::sleep(opts.timeout) => Wake::Timeout,
        () = opts.cancel.cancelled() => Wake::Cancelled,
    };

    let (status, timed_out, cancelled) = match wake {
        Wake::Exited(status) => (status, false, false),
        Wake::Timeout | Wake::Cancelled => {
            // 🔴 主动终止：TERM 整组 → 等组长 → 还有幸存者就 KILL 整组（见模块头 ②）。
            signal_group(pid, libc::SIGTERM);
            let status = match tokio::time::timeout(TERM_GRACE, child.wait()).await {
                Ok(Ok(status)) => status,
                // 组长在宽限期内没退（或等它出错）：上 KILL。KILL 之后 `wait` 必然很快返回，
                // 这里再等一次不会挂——**不设第二次超时**是刻意的：SIGKILL 不可被捕获，
                // 内核一定会结束它，此时再加一层超时只会掩盖"真的没杀掉"这件事。
                _ => {
                    signal_group(pid, libc::SIGKILL);
                    child.wait().await.context("SIGKILL 之后等待命令退出失败")?
                }
            };
            // 组长退了不等于组空了（`sh -c 'sleep 1000 & sleep 1000'` 的孙进程）。
            // 先廉价探测（信号 0 不真的发信号），确认有幸存者再 KILL。
            // ⚠️ 已知窄窗口：`pgid` 这个数字理论上可能已被系统回收给一个无关的新进程，
            // 那时这里会打中那个无关的组。与 `hooks/supervision/unix.rs` 记录的同一个限制，
            // 本模块不额外解决（没有实测到误杀）。
            if group_alive(pid) {
                signal_group(pid, libc::SIGKILL);
            }
            (status, matches!(wake, Wake::Timeout), matches!(wake, Wake::Cancelled))
        }
    };

    // 两路读者必须都收尾（管道 EOF），否则下面拿不到完整输出。
    let _ = reader_out.await;
    let _ = reader_err.await;
    let (stdout_buf, stderr_buf) = std::mem::take(&mut *collect.lock().await);

    let signal = signal_of(&status);
    let exit_code = status.code().unwrap_or_else(|| 128 + signal.unwrap_or(0));

    Ok(ExecOutcome {
        exit_code,
        signal,
        timed_out,
        cancelled,
        truncated: truncated.load(Ordering::SeqCst),
        duration_ms: started.elapsed().as_millis() as u64,
        stdout: stdout_buf,
        stderr: stderr_buf,
    })
}

#[cfg(not(unix))]
pub async fn run_command(_opts: RunOptions<'_>, _chunks: UnboundedSender<StreamChunk>) -> Result<ExecOutcome> {
    // 这条路径靠 unix 的进程组（`setpgid`）+ 信号（`kill(-pgid, …)`）实现 §9.1 的
    // "独立进程组、超时杀整组、会话结束杀所有在跑的"。Windows 上对应物是 Job Object
    // （`hooks/supervision/windows.rs` 已经有一套），但**本模块没有搬过去**——
    // 明确报"未支持"而不是给一个"能跑但超时杀不掉孙进程"的实现：后者在验收里看起来是
    // 通过的（命令能执行、有输出），只在"超时清理"那条用例上静默地留下孤儿进程。
    anyhow::bail!("远程求助的命令执行尚未支持 Windows（需要把进程组换成 Job Object）")
}

enum Wake {
    Exited(std::process::ExitStatus),
    Timeout,
    Cancelled,
}

/// 读一路输出：**边读边转发，超限就只丢不发**（模块头 ①）。
async fn pump<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    stream: Stream,
    chunks: UnboundedSender<StreamChunk>,
    used: Arc<AtomicUsize>,
    truncated: Arc<AtomicBool>,
    collect: Arc<tokio::sync::Mutex<(Vec<u8>, Vec<u8>)>>,
) {
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let n = match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => n,
            // 读出错（管道被信号打断等）：这一路到此为止，不当成命令失败——退出码由
            // 进程状态决定，不是由我们读管道读得顺不顺决定。
            Err(_) => break,
        };
        let chunk = &buf[..n];
        let prev = used.fetch_add(n, Ordering::SeqCst);
        let kept: usize = if prev >= OUTPUT_LIMIT_BYTES {
            truncated.store(true, Ordering::SeqCst);
            0
        } else if prev + n > OUTPUT_LIMIT_BYTES {
            truncated.store(true, Ordering::SeqCst);
            OUTPUT_LIMIT_BYTES - prev
        } else {
            n
        };
        if kept == 0 {
            continue; // 丢掉但不停止读 —— 见模块头 ①
        }
        let kept_bytes = chunk[..kept].to_vec();
        {
            let mut guard = collect.lock().await;
            match stream {
                Stream::Stdout => guard.0.extend_from_slice(&kept_bytes),
                Stream::Stderr => guard.1.extend_from_slice(&kept_bytes),
            }
        }
        // 接收端已经走了（比如这条连接断了）不是错误：输出照样进审计日志，
        // **不能因为转发不出去就让命令本身失败**。
        let _ = chunks.send(StreamChunk {
            stream,
            bytes: kept_bytes,
        });
    }
}

#[cfg(unix)]
fn signal_group(pgid: i32, sig: i32) {
    // SAFETY：`kill` 只读 pgid、不碰内存。负的 pid 表示"发给整个进程组"。
    // 组已经不在了会返回 ESRCH，**必须忽略**：那正是"已经没有幸存者"这个正常状态。
    unsafe {
        libc::kill(-pgid, sig);
    }
}

/// 组里还有没有活着的进程。`kill(-pgid, 0)` 只做存在性检查、不真的发信号。
#[cfg(unix)]
fn group_alive(pgid: i32) -> bool {
    unsafe { libc::kill(-pgid, 0) == 0 }
}

#[cfg(unix)]
fn signal_of(status: &std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn tmp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("forge-exec-test-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).expect("建临时目录失败");
        dir
    }

    /// 跑一条命令并把实时块收集起来（测试里没人消费，用个只收不看的任务）。
    async fn run(cwd: &Path, command: &str, timeout: Duration, cancel: CancellationToken) -> (ExecOutcome, Vec<StreamChunk>) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let collector = tokio::spawn(async move {
            let mut got = Vec::new();
            while let Some(chunk) = rx.recv().await {
                got.push(chunk);
            }
            got
        });
        let outcome = run_command(
            RunOptions {
                command,
                cwd,
                session_id: "ABCDEF",
                timeout,
                cancel,
            },
            tx,
        )
        .await
        .expect("执行失败");
        let chunks = collector.await.expect("收集任务失败");
        (outcome, chunks)
    }

    #[tokio::test]
    async fn 退出码与两路输出都原样回报() {
        let dir = tmp();
        let (out, chunks) = run(&dir, "echo out; echo err 1>&2; exit 7", Duration::from_secs(DEFAULT_TIMEOUT_SECONDS.into()), CancellationToken::new()).await;
        assert_eq!(out.exit_code, 7);
        assert_eq!(out.signal, None);
        assert!(!out.timed_out && !out.truncated && !out.cancelled);
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "out");
        assert_eq!(String::from_utf8_lossy(&out.stderr).trim(), "err");
        // 实时块与最终缓冲是同一份内容（审计日志记的就是协助方看到的东西）
        let live_out: Vec<u8> = chunks.iter().filter(|c| c.stream == Stream::Stdout).flat_map(|c| c.bytes.clone()).collect();
        assert_eq!(live_out, out.stdout, "实时转发的字节必须与结果里的 stdout 逐字节一致");
    }

    #[tokio::test]
    async fn 管道在远端shell里执行而不是本地拆分() {
        // §16 验收用例「管道在远端执行」：`echo a | tr a b` 必须输出 b。
        // 一个"把 argv 逐段转义后拼回去"的实现会让管道变成字面量 ⇒ 这条红。
        let dir = tmp();
        let (out, _) = run(&dir, "echo a | tr a b", Duration::from_secs(DEFAULT_TIMEOUT_SECONDS.into()), CancellationToken::new()).await;
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "b", "管道必须在远端 shell 里生效");
    }

    #[tokio::test]
    async fn 在会话工程目录下执行且带上会话环境变量() {
        let dir = tmp();
        let (out, _) = run(&dir, "pwd; echo $FORGE_DEBUG_SESSION", Duration::from_secs(DEFAULT_TIMEOUT_SECONDS.into()), CancellationToken::new()).await;
        let text = String::from_utf8_lossy(&out.stdout);
        let mut lines = text.lines();
        let pwd = lines.next().unwrap_or_default();
        // macOS 的 /var 与 /private/var 是同一处，两边都接受
        assert!(
            pwd.ends_with(&dir.file_name().unwrap().to_string_lossy().to_string()),
            "命令必须在会话工程目录下跑，实际 pwd={pwd}"
        );
        assert_eq!(lines.next().unwrap_or_default(), "ABCDEF");
    }

    #[tokio::test]
    async fn 超时杀掉整个进程组而不是只杀_shell() {
        // §16 验收用例「超时清理」：`sleep 1000 & sleep 1000` 超时后**两个 sleep 都不能存在**。
        // 只 kill 组长（shell）的实现会让它们变成孤儿继续跑——而"命令返回 124"这件事
        // 那种实现也做得到，所以这条用例的判别力全在后半句。
        //
        // 【判据怎么做到精确】不用 `ps | grep sleep`（会数到机器上无关的 sleep，也会被
        // `pgrep -f` 匹配到自己那种坑咬到，§㊿）。让两个后台进程**把自己的 pid 打出来**，
        // 超时之后逐个 `kill -0` —— 那是二叉的、没有干扰的判据。
        let dir = tmp();
        let (out, _) = run(
            &dir,
            "sleep 1000 & echo GRANDCHILD:$!; sleep 1000 & echo GRANDCHILD:$!; wait",
            Duration::from_millis(400),
            CancellationToken::new(),
        )
        .await;
        assert!(out.timed_out, "必须标记为超时");
        assert_eq!(out.exit_code, 128 + libc::SIGTERM, "超时先 TERM，退出码应是 128+15");

        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let pids: Vec<i32> = text
            .lines()
            .filter_map(|l| l.strip_prefix("GRANDCHILD:"))
            .filter_map(|s| s.trim().parse().ok())
            .collect();
        // 正对照：**先证明这条探针拿得到 pid**。拿不到的话下面那个"一个都不剩"是
        // "根本没找过"换来的（§㊸：没有它，一个把 `$!` 打错的实现也能通过）。
        assert_eq!(pids.len(), 2, "必须拿到两个孙进程的 pid，实际输出：{text:?}");

        // 给内核一点时间完成收尸
        tokio::time::sleep(Duration::from_millis(300)).await;
        for pid in &pids {
            let alive = unsafe { libc::kill(*pid, 0) } == 0;
            assert!(!alive, "孙进程 {pid} 还活着 —— 超时必须杀掉整个进程组，不能只杀 shell");
        }
    }

    #[tokio::test]
    async fn 取消会终止命令并标记_cancelled() {
        let dir = tmp();
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            token.cancel();
        });
        let (out, _) = run(&dir, "sleep 1000", Duration::from_secs(30), cancel).await;
        assert!(out.cancelled, "必须标记为被取消");
        assert!(!out.timed_out, "取消不是超时——两者的下一步动作不同");
        assert_eq!(out.exit_code, 128 + libc::SIGTERM);
    }

    #[tokio::test]
    async fn 输出超过上限时截断且命令仍然正常结束() {
        // 🔴 这条测的是模块头 ①：**停读会让命令卡死在 write 上**，于是"输出太多"表现为
        // "命令永远不结束"。所以判据不只是 truncated，还必须**正常退出且很快返回**。
        let dir = tmp();
        let (out, _) = run(
            &dir,
            // 把 3 MiB 写进 stdout（上限 1 MiB）
            "head -c 3145728 /dev/zero | tr '\\0' 'a'",
            Duration::from_secs(30),
            CancellationToken::new(),
        )
        .await;
        assert!(!out.timed_out, "命令必须正常结束，不能因为输出多而卡死");
        assert_eq!(out.exit_code, 0);
        assert!(out.truncated, "必须标记截断");
        assert_eq!(out.stdout.len(), OUTPUT_LIMIT_BYTES, "保留的字节数应当恰好是上限");
    }

    #[tokio::test]
    async fn 上限是两路合计而不是每路各一份() {
        let dir = tmp();
        let (out, _) = run(
            &dir,
            "head -c 786432 /dev/zero | tr '\\0' 'a'; head -c 786432 /dev/zero | tr '\\0' 'b' 1>&2",
            Duration::from_secs(30),
            CancellationToken::new(),
        )
        .await;
        assert!(!out.timed_out);
        assert!(
            out.stdout.len() + out.stderr.len() <= OUTPUT_LIMIT_BYTES,
            "stdout+stderr 合计不能超过上限（实际 {} + {}）",
            out.stdout.len(),
            out.stderr.len()
        );
        assert!(out.truncated);
    }

    #[tokio::test]
    async fn 被信号杀死时报_128_加信号号() {
        let dir = tmp();
        let (out, _) = run(&dir, "kill -9 $$", Duration::from_secs(DEFAULT_TIMEOUT_SECONDS.into()), CancellationToken::new()).await;
        assert_eq!(out.signal, Some(9));
        assert_eq!(out.exit_code, 137, "§16 验收用例：kill -9 必须报 137");
    }

    #[tokio::test]
    async fn 非零退出不会被当成执行器自身的失败() {
        // §10 的退出码约定：远端退出码**原样透传**。`exit 3` 必须是 3，不能因为
        // "非零"就被当成 forge 自己的失败（那会变成 125，而 125 是另一件事的码）。
        let dir = tmp();
        let (out, _) = run(&dir, "exit 3", Duration::from_secs(DEFAULT_TIMEOUT_SECONDS.into()), CancellationToken::new()).await;
        assert_eq!(out.exit_code, 3);
    }
}
