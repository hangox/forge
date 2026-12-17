//! `imp` 的 unix 实现——**进程组**（`setpgid(0, 0)` + `kill(-pgid, ...)`）。
//!
//! 这套机制是从 `hooks/exec.rs` 原样搬过来的（连同注释），行为一字未改：`forge-runner::
//! exec::host::HostExecutor` 已经真机验收过同一形态，client 侧只是独立维护一份（两边是独立
//! 部署单元，client 不依赖 forge-runner）。宽限期取值也照旧（10 秒 TERM 宽限）。
//!
//! ⚠️ **两个已知缺口，本次搬迁不解决**（原文在 `exec.rs`，一并搬到这里，免得跟着代码走丢）：
//! ① **父进程（forge 自身）死亡时没有独立监督者去清理**——清理逻辑只在 forge 自己还活着、
//!    跑到收尾那一步时才执行；forge 被 SIGKILL 时子进程组会变成孤儿继续跑。
//! ② **PID 复用窗口**——`child.wait()` 已经 reap 组长之后，`pgid` 这个数字理论上可能被系统
//!    回收给一个无关的新进程，此时 `kill(-pgid, ...)` 会打中那个无关的组。复核者本人说
//!    "没有实测到误杀"，所以不当成已发生的事故记录，但它是真实存在的窄窗口，跟
//!    `forge-runner::exec::host::HostExecutor` 里完全同构的既有代码共享同一个限制。
//!
//! 这两条在 Windows 侧**性质相反**：Job Object 的 `KILL_ON_JOB_CLOSE` 天然覆盖 ①，
//! 而 ② 在 Windows 上不存在（拿的是 job 句柄，不是可被复用的数字）。见 `supervision.rs`
//! 文件头那张表。

use std::time::Duration;

use tokio::process::{Child, Command};

use super::super::exec::HookExecError;

/// SIGTERM 之后等多久再上 SIGKILL——与 `forge-runner::exec::host::SIGTERM_GRACE` 取同一个
/// 值。两边各自独立选定，不是共享常量，恰好都是"给构建/脚本一个体面退出机会，但不无限等"
/// 这条判断下的同一个合理默认，取值一致只是让两侧体感一致，不是巧合以外还有别的含义。
///
/// 放在这里（而不是 `exec.rs`）是因为**它的唯一消费者就是本文件**：Windows 侧没有可以
/// "先礼貌地请一次"的信号（见 `supervision.rs` 文件头那张差异表），常量留在共享位置会在
/// 那个平台上变成一条 `never used` 警告——而那种警告会训练人忽略警告。
const HOOK_TERM_GRACE: Duration = Duration::from_secs(10);

pub(crate) struct ProcessTree {
    /// 子进程自己当组长的那个进程组 id（`setpgid(0, 0)` 保证 `pgid == pid`）。
    /// `adopt` 之前是 0，任何在 adopt 之前使用它的路径都是编程错误——`terminate`/
    /// `reap_survivors` 都以 0 直接返回，因为"还没认领"意味着根本没有子进程在跑。
    pgid: i32,
}

impl ProcessTree {
    pub(crate) fn prepare(_step_index: u32) -> Result<Self, HookExecError> {
        // unix 侧这一步无状态：进程组是**子进程自己**在 exec 前建的（`configure_command`），
        // 父进程这边只是等着从 `child.id()` 记下 pgid（`adopt`）。
        Ok(Self { pgid: 0 })
    }

    pub(crate) fn configure_command(&self, command: &mut Command) {
        // SAFETY：跟 `forge-runner::exec::host::HostExecutor::spawn_in_workspace` 同一形态——
        // setpgid 是 async-signal-safe，是 fork 出的子进程在 exec 前唯一执行的操作，让
        // pid==pgid 与子进程创建原子发生，不存在"进程已经跑起来、还没来得及记下 pgid"的窗口。
        // client 侧同样需要这一步：28 号 §四明确"独立可控组，不…改用户整个终端进程组"——
        // 不隔离的话，子进程会继承 forge 自己的进程组（也就是用户终端的前台组），这里的超时
        // kill 或者用户在终端里 Ctrl-C 就可能带上不该带的东西。
        unsafe {
            command.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    pub(crate) fn adopt(
        &mut self,
        child: &mut Child,
        _program: &str,
        _step_index: u32,
    ) -> Result<(), HookExecError> {
        // `setpgid(0, 0)` 保证了 pid == pgid（子进程用自己的 pid 当新组的组 id）。
        // `expect` 而不是兜底：刚 spawn 成功、还没被 wait 过的子进程必须有 pid，拿不到
        // 说明加了新写法绕过了这条路径，应该当场暴露（同族判断见 `exec.rs` 里 step_index
        // 的 `u32::try_from`）。
        let pid = child
            .id()
            .expect("刚 spawn 成功、还没被 wait 过的子进程必须有 pid");
        self.pgid = pid as i32;
        Ok(())
    }

    pub(crate) fn describe(&self) -> String {
        format!("pgid={}", self.pgid)
    }

    /// unix 侧**恒等**：这里的退出码不需要翻译。
    ///
    /// 理由不是"unix 没这个问题"，而是"unix 的形态天然就对"：我们是发信号（`cancel_process_group`），
    /// 内核把被信号杀死的子进程记成 `code()=None` + `signal()=Some(9)` ——**本来就没有伪造的码**。
    /// 而 Windows 侧的 `TerminateJobObject` 会把我们给的值写进子进程的退出码里（那才有翻译的必要）。
    ///
    /// ⚠️ **不要在这里"顺手对齐"成"被终止就报 None"**：`we_terminated` 与"脚本自己正好在那一刻
    /// 退出"是竞争关系（脚本 trap 了 TERM 体面退出 0 是最常见的形态），那时 `exit_code=Some(0)` 是
    /// **它自己的**码，本仓库有测试刻意钉着这个组合（`exec.rs` 里那条"超时不能被 exit_code=0 洗白"）。
    pub(crate) fn normalize_observed_exit_code(
        &self,
        observed: Option<i32>,
        _we_terminated: bool,
    ) -> Option<i32> {
        observed
    }

    pub(crate) async fn terminate(&self) {
        if self.pgid == 0 {
            return;
        }
        cancel_process_group(self.pgid).await;
    }

    pub(crate) async fn reap_survivors(&self) {
        if self.pgid == 0 {
            return;
        }
        // 廉价检查：`kill(-pgid, 0)` 只是信号 0，不实际发送任何信号，组已经空了（绝大多数
        // 守规矩的脚本）立刻返回 ESRCH，不额外花一点时间。只有真的检测到组内还有幸存者，
        // 才走完整 TERM→10s 宽限→KILL 流程——不能对每一次正常成功都无条件支付那 10 秒。
        //
        // SAFETY：signal 0 不投递任何信号，只检查目标（这里是整个进程组）是否存在——
        // 不涉及内存操作。
        let group_has_survivors = unsafe { libc::kill(-self.pgid, 0) } == 0;
        if group_has_survivors {
            tracing::warn!(
                pgid = self.pgid,
                "钩子步骤主进程已正常退出，但进程组里仍有存活的后台进程，执行收尾清理"
            );
            cancel_process_group(self.pgid).await;
        }
    }
}

/// 负 pgid 指向整个进程组——覆盖"钩子脚本自己又 fork 出子进程"这类场景，只杀最外层 pid
/// 会留下孤儿。先 TERM 给个体面退出的机会，`HOOK_TERM_GRACE` 之后不管有没有退出都补一记
/// KILL——跟 `forge-runner::exec::host::HostExecutor::cancel_process_group` 同一套时序，
/// 不发明第二种。
async fn cancel_process_group(pgid: i32) {
    for (signal, label) in [(libc::SIGTERM, "TERM"), (libc::SIGKILL, "KILL")] {
        // SAFETY：只是发信号，不涉及内存操作；ESRCH（进程组已经不存在，比如已经跑完）
        // 是预期的良性结果，不是错误。
        if unsafe { libc::kill(-pgid, signal) } != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::ESRCH) {
                tracing::warn!(pgid, signal = label, error = %err, "钩子步骤超时取消信号发送失败，后代可能仍在运行");
            }
        }
        if signal == libc::SIGTERM {
            tokio::time::sleep(HOOK_TERM_GRACE).await;
        }
    }
}
