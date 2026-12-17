//! macOS 原生执行器的最小底层骨架。
//!
//! 它不替代计划中的 root-owned forge-macos-broker：正式 native v2 仍必须由 broker 消费
//! manager capability、以 forge-build UID 启动、持久化 execution ledger，并在结束时核验/清理
//! build UID 进程域。本模块先固定三个不能倒退的底层性质：payload argv 直接 exec、supervisor
//! 在 spawn 时建立独立 pgid、且 payload 要等 parent 写完 pid/pgid 台账后才越过启动闸门。

use std::collections::HashSet;
use std::ffi::CString;
use std::os::fd::{FromRawFd, RawFd};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use tokio::process::Command;
use tokio::sync::mpsc;

use super::executor::{ExecutionControl, ExecutionControlRef, ExecutionError, ExecutionRequest, Executor, ExecutorKind, NativeExecutionRequest, RunOutcome};
use super::logs::{JobLog, forward_lines};

const SUPERVISOR_ARG: &str = "--forge-native-supervisor";
const GATE_FD_ARG: &str = "--gate-fd";

/// macOS 原生执行器的最小底层骨架。
///
/// 它不替代计划中的 root-owned forge-macos-broker：正式 native v2 仍必须由 broker 消费
/// manager capability、以 forge-build UID 启动、持久化 execution ledger，并在结束时核验/清理
/// build UID 进程域。本执行器只固定三个不能倒退的底层性质：payload argv 直接 exec、supervisor
/// 在 spawn 时建立独立 pgid、且 payload 要等 parent 写完 pid/pgid 台账后才越过启动闸门。
///
/// 本阶段的授权边界（P1 前最小实现，不是删除防护）：执行器只执行**本机 wrapper catalog 里登记
/// 过的绝对路径**（构造时传入 allowed_wrappers 白名单），argv[0] 不在白名单内一律 fail-closed。
/// 这替代了"broker capability 尚未接入，拒绝一切"的占位拒绝——broker capability/nonce ledger/
/// forge-build UID 仍未接入，但"只能跑注册过的 wrapper、不能跑任意命令"这条防线是真实存在的，
/// 且由 `validate_native_request`（绝对路径）+ 白名单双重强制。
pub struct MacOSNativeExecutor {
    /// 允许执行的 wrapper 绝对路径白名单。来自本机 catalog（native/catalog.rs），不是 wire 内容。
    allowed_wrappers: Arc<HashSet<PathBuf>>,
}

impl MacOSNativeExecutor {
    pub fn new(allowed_wrappers: HashSet<PathBuf>) -> Self {
        Self {
            allowed_wrappers: Arc::new(allowed_wrappers),
        }
    }

    fn validate_wrapper_allowed(&self, program: &std::path::Path) -> Result<()> {
        if self.allowed_wrappers.is_empty() {
            return Err(anyhow!("native 执行器未配置任何 wrapper 白名单，拒绝执行（fail-closed）"));
        }
        if !self.allowed_wrappers.contains(program) {
            return Err(anyhow!(
                "argv[0] 不在本机 wrapper catalog 白名单内: {}（只能执行注册过的 wrapper，不能执行任意命令）",
                program.display()
            ));
        }
        Ok(())
    }
}

/// 启动时在任何注册/网络副作用之前调用。若当前进程是带启动闸门的 supervisor，则等待父端
/// 写入显式 `G` 后才 exec payload；返回 `Ok(true)` 时调用方必须立即退出正常 runner 初始化。
/// 父端关闭闸门而未写 `G`（崩溃/取消）会失败关闭，supervisor 直接退出。
///
/// 使用同一可执行文件的隐藏 supervisor 子命令，而不是在 `pre_exec` 内阻塞读 pipe：后者会卡住
/// `spawn()` 等待子进程 exec，父进程永远到不了记录 pid/pgid 与放行闸门的步骤。supervisor 已经
/// `exec` 成独立进程，父端得到 pid 后才能安全写台账，随后写入 `G` 再关闭 writer 才放行 payload。
pub fn run_supervisor_if_requested() -> Result<bool> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    run_supervisor_if_requested_from(&args)
}

fn run_supervisor_if_requested_from(args: &[String]) -> Result<bool> {
    if args.first().map(String::as_str) != Some(SUPERVISOR_ARG) {
        return Ok(false);
    }
    let supervisor_args = args.get(1..).ok_or_else(|| anyhow!("native supervisor 缺少参数"))?;
    run_supervisor_args(supervisor_args)?;
    Ok(true)
}

/// 独立解析/执行 supervisor 参数，使启动闸门的 EOF 与显式 `G` 可以在单元测试中直接验证，
/// 而无需重新执行测试二进制。
/// 从闸门读取一个控制字节。只有 `G` 是显式放行；EOF、其它字节或读取错误都不能执行 payload。
/// 函数拥有并关闭 `gate_fd`，使 EOF 路径和 `G` 路径的资源收口相同。
fn read_start_gate(gate_fd: RawFd) -> Result<bool> {
    // SAFETY: gate_fd 是父进程有意继承的 pipe 读端。这里只读取一个字节并关闭 fd，不通过
    // 描述符访问 Rust 状态。EOF 刻意不表示放行：父进程崩溃/取消会关闭写端，supervisor 必须
    // 在 payload exec 前失败关闭。
    let go = loop {
        let mut byte = [0_u8; 1];
        let read = unsafe { libc::read(gate_fd, byte.as_mut_ptr().cast(), 1) };
        if read == 0 {
            break false;
        }
        if read > 0 {
            break byte[0] == b'G';
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        // SAFETY: 此错误路径同样拥有继承而来的描述符。
        unsafe {
            libc::close(gate_fd);
        }
        return Err(err).context("native supervisor 等待 start gate 失败");
    };
    // SAFETY: 描述符属于当前 supervisor 进程，之后不再需要。
    unsafe {
        libc::close(gate_fd);
    }
    Ok(go)
}

fn run_supervisor_args(args: &[String]) -> Result<()> {
    if args.first().map(String::as_str) != Some(GATE_FD_ARG) {
        return Err(anyhow!("native supervisor 缺少 --gate-fd"));
    }
    let gate_fd: RawFd = args
        .get(1)
        .ok_or_else(|| anyhow!("native supervisor 缺少 gate fd"))?
        .parse()
        .context("native supervisor gate fd 非法")?;
    let payload_start = args.iter().position(|arg| arg == "--").ok_or_else(|| anyhow!("native supervisor 缺少 payload 分隔符 --"))? + 1;
    let payload = args.get(payload_start..).ok_or_else(|| anyhow!("native supervisor 缺少 payload argv"))?;
    if payload.is_empty() || payload[0].is_empty() {
        return Err(anyhow!("native supervisor payload argv 不能为空"));
    }

    if !read_start_gate(gate_fd)? {
        return Ok(());
    }

    let cstrings: Vec<CString> = payload
        .iter()
        .map(|arg| CString::new(arg.as_str()).context("native payload argv 含 NUL 字节"))
        .collect::<Result<_>>()?;
    let mut pointers: Vec<*const libc::c_char> = cstrings.iter().map(|arg| arg.as_ptr()).collect();
    pointers.push(std::ptr::null());
    // SAFETY: pointers 指向以 NUL 结尾的 C 字符串，数组末尾另有空指针。execvp 成功时不会返回；
    // 失败时将 OS 错误返回 runner 入口。
    unsafe {
        libc::execvp(cstrings[0].as_ptr(), pointers.as_ptr());
    }
    Err(std::io::Error::last_os_error()).context("native supervisor exec payload 失败")
}

struct GatedProcess {
    child: tokio::process::Child,
    gate_writer: std::fs::File,
    pid: u32,
    pgid: i32,
}

// broker capability、单次 nonce ledger 与 forge-build 身份尚未接入。以下底层原语已被 run()
// 在 wrapper 白名单校验后实际调用：validate_native_request（绝对路径 + cwd 存在）、start-gated
// supervisor（pgid 原子建立 + 启动闸门）、进程组取消。
impl MacOSNativeExecutor {
    fn validate_native_request(request: &NativeExecutionRequest<'_>) -> Result<()> {
        let Some(program) = request.argv.first() else {
            return Err(anyhow!("native argv 不能为空"));
        };
        if program.is_empty() {
            return Err(anyhow!("native argv[0] 不能为空"));
        }
        if !std::path::Path::new(program).is_absolute() {
            return Err(anyhow!("native argv[0] 必须是 broker 生成的绝对 wrapper 路径: {program}"));
        }
        if !request.cwd.is_dir() {
            return Err(anyhow!("native 工作目录不存在或不是目录: {}", request.cwd.display()));
        }
        Ok(())
    }

    fn start_gate_pipe() -> Result<(RawFd, std::fs::File)> {
        let mut fds = [-1; 2];
        // SAFETY: fds 是可供 pipe 写入两个文件描述符的有效内存。
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error()).context("创建 native start gate pipe 失败");
        }
        // 写端必须在子进程 exec 成 supervisor 时关闭，否则 supervisor 自己仍持有写端，永远
        // 等不到 EOF。读端则有意保持可继承，供 supervisor 在第一次 exec 后等待启动闸门。
        // SAFETY: fcntl 只修改刚创建且当前拥有的描述符。
        if unsafe { libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
            let err = std::io::Error::last_os_error();
            // SAFETY: 此错误路径中的两个 pipe 描述符仍由当前进程拥有。
            unsafe {
                libc::close(fds[0]);
                libc::close(fds[1]);
            }
            return Err(err).context("设置 native start gate writer CLOEXEC 失败");
        }
        // SAFETY: fds[1] 已被 File 接管；读端保持原始 fd，直到父进程在子进程 spawn 后关闭。
        let writer = unsafe { std::fs::File::from_raw_fd(fds[1]) };
        Ok((fds[0], writer))
    }

    /// 在子进程 pre-exec 分支中以新 pgid 启动 supervisor。由 supervisor 而不是 `pre_exec`
    /// 阻塞等待闸门，因此 `spawn` 能返回，而 payload 在收到 `G` 前仍不可执行。
    fn spawn_gated(request: &NativeExecutionRequest<'_>) -> Result<GatedProcess> {
        Self::validate_native_request(request)?;
        let (gate_read, gate_writer) = Self::start_gate_pipe()?;
        let current_exe = std::env::current_exe().context("读取 forge-runner 当前二进制路径失败")?;
        let mut command = Command::new(current_exe);
        command
            .arg(SUPERVISOR_ARG)
            .arg(GATE_FD_ARG)
            .arg(gate_read.to_string())
            .arg("--")
            .args(request.argv)
            .current_dir(request.cwd)
            .env_clear()
            .envs(request.env)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        // macOS Native v2 路径：若工作区父目录存在活跃插件 `.runtime/bin`，同样前置注入 PATH 与 shim 上下文。
        if let Some(slot_dir) = request.cwd.parent() {
            let runtime_dir = slot_dir.join(".runtime");
            let bin_dir = runtime_dir.join("bin");
            if std::fs::read_dir(&bin_dir)
                .ok()
                .and_then(|mut it| it.next())
                .is_some()
            {
                let base_path = request
                    .env
                    .iter()
                    .find(|(k, _)| *k == "PATH")
                    .map(|(_, v)| v.clone())
                    .or_else(|| std::env::var("PATH").ok())
                    .unwrap_or_else(|| super::container::DEFAULT_CONTAINER_PATH.to_string());
                command.env("PATH", format!("{}:{base_path}", bin_dir.display()));
                command.env("FORGE_WORKSPACE", request.cwd);
                command.env("FORGE_SHIM_RUNTIME_DIR", &runtime_dir);
            }
        }
        // SAFETY: setpgid 是 async-signal-safe，且是 fork 子进程在 exec 前唯一执行的操作；它让
        // pid == pgid 与 supervisor 创建原子发生。
        unsafe {
            command.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                // SAFETY: spawn 失败，父进程仍拥有原始读端。
                unsafe {
                    libc::close(gate_read);
                }
                return Err(err).context("spawn native start-gated supervisor 失败");
            }
        };
        // 父进程仅保留读端；关闭它，使 EOF 只由 gate_writer 的生命周期控制。
        // SAFETY: 此原始描述符尚未被包装，父进程之后也不再需要。
        unsafe {
            libc::close(gate_read);
        }
        let pid = child.id().context("native supervisor spawn 后没有 pid")?;
        let pgid = i32::try_from(pid).context("native supervisor pid 超出 pid_t 范围")?;
        Ok(GatedProcess { child, gate_writer, pid, pgid })
    }

    async fn run_native(
        &self,
        request: NativeExecutionRequest<'_>,
        log: &mut JobLog<'_>,
        cancel: Arc<AtomicBool>,
        control: ExecutionControlRef,
    ) -> Result<RunOutcome, ExecutionError> {
        if cancel.load(Ordering::SeqCst) {
            return Ok(RunOutcome::Canceled);
        }
        let mut gated = Self::spawn_gated(&request).map_err(|err| ExecutionError::new(format!("启动 native start-gated supervisor 失败: {err:#}")))?;
        {
            let mut guard = control.lock().await;
            *guard = ExecutionControl::ProcessGroup { pid: gated.pid, pgid: gated.pgid };
        }
        if cancel.load(Ordering::SeqCst) {
            // 不发送 `G`：父进程关闭写端后，supervisor 看到 EOF，在 payload exec 前退出。
            drop(gated.gate_writer);
            let _ = gated.child.wait().await;
            return Ok(RunOutcome::Canceled);
        }
        // 显式 `G` 才是放行；未写此字节就关闭是失败关闭。此时 `control` 已含进程身份；接入
        // broker 时必须在这里之前 durable-write `gated`。
        use std::io::Write;
        gated
            .gate_writer
            .write_all(b"G")
            .map_err(|err| ExecutionError::new(format!("向 native supervisor 发送 start gate 失败: {err}")))?;
        drop(gated.gate_writer);
        let stdout = gated.child.stdout.take().ok_or_else(|| ExecutionError::new("无法获取 native stdout"))?;
        let stderr = gated.child.stderr.take().ok_or_else(|| ExecutionError::new("无法获取 native stderr"))?;
        let (line_tx, mut line_rx) = mpsc::channel::<String>(256);
        let stdout_task = tokio::spawn(forward_lines(stdout, "stdout", line_tx.clone()));
        let stderr_task = tokio::spawn(forward_lines(stderr, "stderr", line_tx.clone()));
        drop(line_tx);
        let mut wait_task = tokio::spawn(async move { gated.child.wait().await });

        let status = loop {
            tokio::select! {
                line = line_rx.recv() => match line {
                    Some(line) => log.append(&line).await,
                    None => break wait_task.await.map_err(|err| ExecutionError::new(format!("等待 native payload 任务失败: {err}")))?.map_err(|err| ExecutionError::new(format!("等待 native payload 失败: {err}")))?,
                },
                waited = &mut wait_task => {
                    while let Some(line) = line_rx.recv().await {
                        log.append(&line).await;
                    }
                    break waited.map_err(|err| ExecutionError::new(format!("等待 native payload 任务失败: {err}")))?.map_err(|err| ExecutionError::new(format!("等待 native payload 失败: {err}")))?;
                }
            }
        };
        for task in [stdout_task, stderr_task] {
            if let Err(err) = task.await {
                tracing::warn!(error = %err, "native 日志转发任务异常退出");
            }
        }
        if cancel.load(Ordering::SeqCst) {
            Ok(RunOutcome::Canceled)
        } else if status.success() {
            Ok(RunOutcome::Success)
        } else {
            Ok(RunOutcome::Failed(format!("native payload 退出码: {status}")))
        }
    }

    async fn cancel_process_group(control: &ExecutionControlRef) {
        let (pid, pgid) = match control.lock().await.clone() {
            ExecutionControl::ProcessGroup { pid, pgid } => (pid, pgid),
            _ => return,
        };
        // 负 pgid 指向整个进程组。这覆盖 `zsh -c ... | tee` 一类 wrapper：只杀 supervisor/
        // payload 父进程会遗留后代。
        for (signal, label) in [(libc::SIGTERM, "TERM"), (libc::SIGKILL, "KILL")] {
            if unsafe { libc::kill(-pgid, signal) } != 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::ESRCH) {
                    tracing::warn!(pid, pgid, signal = label, error = %err, "native 进程组取消信号发送失败，后代可能仍在运行");
                }
            }
            if signal == libc::SIGTERM {
                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            }
        }
    }
}

#[async_trait]
impl Executor for MacOSNativeExecutor {
    fn kind(&self) -> ExecutorKind {
        ExecutorKind::MacOSNative
    }

    async fn preflight(&self) -> Result<()> {
        #[cfg(target_os = "macos")]
        {
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(anyhow!("macos-native executor 只能在 macOS 主机运行"))
        }
    }

    async fn run(
        &self,
        request: ExecutionRequest<'_>,
        log: &mut JobLog<'_>,
        cancel: Arc<AtomicBool>,
        control: ExecutionControlRef,
    ) -> Result<RunOutcome, ExecutionError> {
        match request {
            ExecutionRequest::NativeV2(native) => {
                // 授权边界：只能执行本机 catalog 登记过的 wrapper，不能执行任意命令。
                // broker capability/nonce ledger/forge-build UID 仍未接入，但这道白名单是真实防线，
                // 不是删掉的防护——它把"broker 尚未接入"的占位拒绝换成了"只跑注册 wrapper"。
                if let Err(err) = self.validate_wrapper_allowed(std::path::Path::new(native.argv[0].as_str())) {
                    return Err(ExecutionError::new(format!("native wrapper 白名单拒绝: {err:#}")));
                }
                self.run_native(native, log, cancel, control).await
            }
            ExecutionRequest::DockerV1(_) => Err(ExecutionError::new("macos-native executor 拒绝 Docker v1 JobSpec；native job 必须经 v2 adapter 生成受控 argv")),
        }
    }

    async fn cancel(&self, cancel: &Arc<AtomicBool>, control: &ExecutionControlRef) {
        cancel.store(true, Ordering::SeqCst);
        control.notify_cancel();
        Self::cancel_process_group(control).await;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use super::*;

    fn gate_pipe() -> (RawFd, RawFd) {
        let mut fds = [-1; 2];
        // SAFETY: 有两个整数可供 libc 写入 pipe 描述符。
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0, "创建测试 gate pipe 失败");
        (fds[0], fds[1])
    }

    #[test]
    fn start_gate_eof_fails_closed_without_running_payload() {
        let (read_fd, write_fd) = gate_pipe();
        // SAFETY: closing writer simulates parent crash/cancel; read_start_gate owns read_fd.
        unsafe {
            libc::close(write_fd);
        }
        assert!(!read_start_gate(read_fd).expect("EOF 不是系统读取错误，应 fail closed 返回 false"));
    }

    #[test]
    fn start_gate_accepts_only_explicit_go_byte() {
        let (read_fd, write_fd) = gate_pipe();
        // SAFETY: pipe writer is owned by this test and one byte is a valid buffer.
        assert_eq!(unsafe { libc::write(write_fd, b"G".as_ptr().cast(), 1) }, 1, "写入 GO 失败");
        unsafe {
            libc::close(write_fd);
        }
        assert!(read_start_gate(read_fd).expect("显式 G 应成功放行"));

        let (read_fd, write_fd) = gate_pipe();
        assert_eq!(unsafe { libc::write(write_fd, b"X".as_ptr().cast(), 1) }, 1, "写入非 GO 字节失败");
        unsafe {
            libc::close(write_fd);
        }
        assert!(!read_start_gate(read_fd).expect("非 GO 字节必须 fail closed"));
    }

    #[test]
    fn native_request_rejects_empty_argv() {
        let env = HashMap::new();
        let argv = Vec::new();
        let temp = std::env::temp_dir();
        let request = NativeExecutionRequest { argv: &argv, cwd: &temp, env: &env };
        assert!(MacOSNativeExecutor::validate_native_request(&request).is_err());
    }

    #[test]
    fn native_request_rejects_missing_working_directory() {
        let env = HashMap::new();
        let argv = vec!["/usr/bin/true".to_string()];
        let cwd = std::env::temp_dir().join(format!("forge-runner-missing-native-cwd-{}", std::process::id()));
        let request = NativeExecutionRequest { argv: &argv, cwd: &cwd, env: &env };
        assert!(MacOSNativeExecutor::validate_native_request(&request).is_err());
    }

    #[test]
    fn native_request_rejects_non_absolute_program_even_when_it_exists_in_path() {
        let env = HashMap::new();
        let argv = vec!["true".to_string()];
        let cwd = std::env::temp_dir();
        let request = NativeExecutionRequest { argv: &argv, cwd: &cwd, env: &env };
        let error = MacOSNativeExecutor::validate_native_request(&request).expect_err("native payload 必须来自 broker 的绝对 wrapper 路径");
        assert!(error.to_string().contains("绝对 wrapper 路径"));
    }

    #[test]
    fn supervisor_marker_is_not_treated_as_normal_runner_arguments() {
        let args = vec![SUPERVISOR_ARG.to_string(), GATE_FD_ARG.to_string()];
        assert!(run_supervisor_if_requested_from(&args).is_err(), "带 supervisor marker 的参数必须进入 supervisor 解析，而不是回落到正常 runner");
    }

    /// 原子 pgid/start-gate 原语已经存在，不等于已经有生产授权边界。没有 broker capability、
    /// nonce ledger 和 forge-build UID 时，执行器用**wrapper 白名单**作最小防线：argv[0] 不在
    /// catalog 白名单内的 NativeV2 request 必须被拒绝，绝不能放行任意命令。
    #[tokio::test]
    async fn native_executor_refuses_to_spawn_argv_outside_wrapper_allowlist() {
        let executor = MacOSNativeExecutor::new(HashSet::new());
        let cwd = std::env::temp_dir();
        let argv = vec!["/usr/bin/true".to_string()];
        let env = HashMap::new();
        let request = ExecutionRequest::NativeV2(NativeExecutionRequest { argv: &argv, cwd: &cwd, env: &env });
        let registry = super::super::logs::LogBroadcastRegistry::new();
        let log_dir = std::env::temp_dir().join(format!("forge-native-no-broker-log-{}", std::process::id()));
        let mut log = JobLog::open(&log_dir, "job_nativebroker0001", "secret", &registry, u64::MAX)
            .await
            .expect("打开测试日志失败");
        let cancel = Arc::new(AtomicBool::new(false));
        let control = super::super::executor::new_execution_control();

        let error = executor
            .run(request, &mut log, cancel.clone(), control)
            .await
            .expect_err("argv[0] 不在 wrapper 白名单时不能 spawn native payload");
        assert!(error.to_string().contains("白名单"), "实际错误: {error}");
        assert!(!cancel.load(Ordering::SeqCst), "拒绝授权不足的请求不应伪装成用户取消");
        let _ = std::fs::remove_dir_all(log_dir);
    }

    /// 白名单门的正向/负向直接测 `validate_wrapper_allowed`（纯函数，不涉及 spawn）：
    /// 目录里的 wrapper 放行，目录外的任意命令拒绝。`run` 的完整 spawn 正向路径由真机部署验收
    /// 覆盖（在测试 harness 里重 exec 自己这个手法不可用，见下方注释）。
    #[test]
    fn whitelist_gate_allows_only_registered_wrappers() {
        let allowed = HashSet::from([std::path::PathBuf::from("/opt/forge/wrappers/ios.simulator-build.sh")]);
        let executor = MacOSNativeExecutor::new(allowed);
        assert!(executor.validate_wrapper_allowed(std::path::Path::new("/opt/forge/wrappers/ios.simulator-build.sh")).is_ok());
        assert!(
            executor.validate_wrapper_allowed(std::path::Path::new("/bin/sh")).is_err(),
            "目录外的命令必须拒绝，哪怕它是合法绝对路径"
        );
        assert!(
            executor.validate_wrapper_allowed(std::path::Path::new("/opt/forge/wrappers/ios.archive.sh")).is_err(),
            "未登记的 target wrapper 也必须拒绝"
        );
    }
}
