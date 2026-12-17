//! `imp` 的 windows 实现——**Job Object**（docs/design/34 §3.2）。
//!
//! ## 先讲意图
//!
//! Windows 没有进程组。与"能一次终止整棵进程树"对应的是 Job Object：把子进程放进一个 job，
//! 之后 `TerminateJobObject` 一次终止**整个 job 里的所有进程**（含它之后 fork 出来的孙进程
//! ——新进程默认会继承父进程所属的 job）。这正是 `kill(-pgid, ...)` 在 unix 上的等价物。
//!
//! 额外白拿的一条：`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 让"job 的最后一个句柄被关闭"变成
//! 一次终止 ⇒ **forge 自己被强杀时，它起的钩子子进程也会一起死**。这条恰好在 unix 侧是
//! 一个**已知未解决的缺口**（见 `unix.rs` 文件头缺口 ① 与 `supervision.rs` 的对照表）。
//!
//! ## 与 unix 的两条明确差异（不要当成漏做）
//!
//! 1. **没有宽限期**：Windows 上没有可移植的"礼貌终止"信号（`GenerateConsoleCtrlEvent`
//!    只在"子进程以 `CREATE_NEW_PROCESS_GROUP` 创建 + 调用方有控制台 + 目标是控制台进程"
//!    这个交集里有效），所以 `terminate` 直接 `TerminateJobObject`。GitLab Runner 等在
//!    Windows 上也是这个做法。**这不是"降级了一个实现"，是那个机制在这里不存在。**
//! 2. **认领有一个很窄的窗口**：`adopt` 是"先 `CreateProcess`、再
//!    `AssignProcessToJobObject`"。两步之间子进程若已经 fork 出孙进程，那个孙进程不在 job
//!    里（退出时不会被一起终止）。关掉这个窗口需要 `CREATE_SUSPENDED` + 手工 resume 主线程
//!    （Rust std 不暴露线程句柄，得自己枚举线程）或 `STARTUPINFOEX` 的
//!    `PROC_THREAD_ATTRIBUTE_JOB_LIST`（Rust std 不暴露 `STARTUPINFOEX`），**本轮都没有做**。
//!    它能被接受的前提是：钩子脚本的惯例是"被调用后先做正事"，不会在 exec 完成后的微秒级
//!    窗口里就 fork 出需要独立存活的进程。⚠️ **这是本轮明确的未闭合项**，见 docs/design/34
//!    §5.2 第 7 项（Windows 原生验收要专门验"孙进程回收"）。

use std::ffi::c_void;

use tokio::process::{Child, Command};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAccountingInformation,
    JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
    TerminateJobObject,
};

use super::super::exec::HookExecError;
// 标志位、退出码判据、受限 taskkill 的 argv 与文案都在平台无关的 `job_policy` 里（那边有单测，
// 且有一条**编译期断言**钉住"不许打开 breakaway 位"——那是孙进程逃出 job 的唯一出路）。见该文件头。
use super::job_policy::{
    HOOK_JOB_LIMIT_FLAGS, HOOK_TERMINATED_EXIT_CODE, adopt_failure_message,
    exit_code_was_written_by_forge, orphan_escape_warning, taskkill_argv,
};

pub(crate) struct ProcessTree {
    /// Job Object 的内核句柄。`Drop` 时关闭——因为设了 `KILL_ON_JOB_CLOSE`，这一步顺带
    /// 终止 job 里还在跑的任何进程（这是我们要的收尾语义，不是副作用）。
    job: HANDLE,
}

// SAFETY：`HANDLE` 是一个不透明的指针类型（`*mut c_void`），本身不指向 Rust 管理的内存；
// job 句柄由内核持有，跨线程使用是它的正常用法——所有 Win32 API 都接受别的线程传来的句柄，
// 内核对象本身是线程安全的。`ProcessTree` 需要 `Send` **和 `Sync`** 是因为它会被创建在
// `run_one_step` 的栈上，而 `tree.terminate()` 是 `async fn`（里面要 `.await`）：
// `&ProcessTree` 会被跨 `.await` 持有，于是这个 future 只在 `ProcessTree: Sync` 时才 `Send`
// ——`tokio::spawn` 要求 `Send`（2026-09-14 在 windows target 上被编译器逐字指出来的，
// 只加 `Send` 时会报 "captured value is not Send because & references cannot be sent
// unless their referent is Sync"）。
unsafe impl Send for ProcessTree {}
unsafe impl Sync for ProcessTree {}

impl ProcessTree {
    pub(crate) fn prepare(step_index: u32) -> Result<Self, HookExecError> {
        // SAFETY：两个参数都是 null——`lpJobAttributes` 为 null 表示"不需要句柄可继承"
        // （默认不可继承，正是我们要的：钩子子进程不该顺手拿到 daemon 的 job 句柄）；
        // `lpName` 为 null 表示匿名 job（不进入命名对象命名空间，也就没有"别的进程按名字
        // 打开它"这条路）。
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            return Err(supervision_error(
                step_index,
                "CreateJobObjectW",
                std::io::Error::last_os_error(),
            ));
        }

        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        // 🔴 **只开 KILL_ON_JOB_CLOSE**（判据、以及"为什么不许开 breakaway 那两位"在
        // `job_policy::HOOK_JOB_LIMIT_FLAGS` 的文档里）。这里不写字面量、也不在这里加 flag：
        // 那个常量有一条**编译期断言**钉着"不许含 breakaway 位"，而在这一行直接加一个
        // flag 会绕过它。要加 flag 请去 `job_policy` 并先把那条断言的理由读一遍。
        limits.BasicLimitInformation.LimitFlags = HOOK_JOB_LIMIT_FLAGS;
        // SAFETY：`limits` 是上面刚初始化好的结构体，长度按它自己的 `size_of` 传；job 是本
        // 函数刚创建、还没交给任何人的合法句柄。
        let ok = unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION as *const c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            // 不设 `KILL_ON_JOB_CLOSE` 的 job 也能用（照样能 `TerminateJobObject`），但会丢掉
            // "forge 被强杀时后代一起死"这条性质——**静默丢掉它比失败更坏**，所以这里直接
            // 报错，让调用方停在这一步（子进程还没起，什么都没弄脏）。
            unsafe { CloseHandle(job) };
            return Err(supervision_error(
                step_index,
                "SetInformationJobObject",
                err,
            ));
        }
        Ok(Self { job })
    }

    pub(crate) fn configure_command(&self, _command: &mut Command) {
        // 有意为空：Job 的归属是"进程创建之后"才建立的，`Command` 这一层没有可挂的东西。
        // 保留这个空实现（而不是让调用方 `#[cfg]` 掉这一行）是为了让两个平台的调用序列
        // 完全一致——顺序一旦分叉，"哪个平台在什么时候认领"就会各自漂移。
    }

    pub(crate) fn adopt(
        &mut self,
        child: &mut Child,
        program: &str,
        step_index: u32,
    ) -> Result<(), HookExecError> {
        let handle = child.raw_handle().ok_or_else(|| {
            supervision_error(
                step_index,
                "Child::raw_handle",
                std::io::Error::other(
                    "子进程已经被 wait/reap 过，拿不到进程句柄（adopt 必须紧跟 spawn）",
                ),
            )
        })?;
        // SAFETY：两个都是本进程持有的合法内核句柄（job 是本结构体的，进程句柄来自刚 spawn
        // 出来的 child）。`AssignProcessToJobObject` 只登记归属，不接管任何所有权。
        if unsafe { AssignProcessToJobObject(self.job, handle as HANDLE) } == 0 {
            let err = std::io::Error::last_os_error();
            let raw = err.raw_os_error();
            // 🔴 失败时这个子进程**还没被管起来**：必须自己收拾，不能让它以"没人管"的状态继续
            // 跑（那正是漏进程的那一类失败）。
            //
            // 两件事都做，因为它们覆盖的范围不同：
            // ① 受限 `taskkill /T /F /PID <child>` —— 我们**没有任何内核机制**能收拢这个进程的
            //    后代（它不在我们的 job 里），只剩"按父子关系遍历"这条路，而 taskkill 是系统
            //    自带的那个实现；
            // ② `start_kill()` —— 直系子进程**一定**死（不依赖 taskkill 存在、也不依赖父子关系
            //    快照是否还准）。
            //
            // ⚠️ 两者合起来仍是**尽力而为**：taskkill 建快照与那个子进程的 fork 之间是竞争关系，
            // 期间新起/改挂父进程的后代逃得掉，且事后无法枚举。这条如实写进警告（见
            // `orphan_escape_warning`），不把"清理过了"说成"清干净了"。
            best_effort_reclaim_unmanaged_tree(child, step_index, program);
            // 诊断文案（含两种成因 + 原始码 + "这不是 forge 的 bug"）由 `job_policy` 提供，
            // 那份文案有可移植单测。**不要在这里另写一句更短的**：短文案（只有原始码）会把
            // 人送去查权限，而这条路径上 `ERROR_ACCESS_DENIED` 几乎从不意味着权限问题。
            return Err(supervision_error(
                step_index,
                adopt_failure_message(step_index, program, raw),
                err,
            ));
        }
        Ok(())
    }

    /// 规范化"这一步是我们叫停的"时的退出码：**我们写进去的那个码不是脚本的退出码，报 `None`**。
    ///
    /// 判据在 `job_policy::exit_code_was_written_by_forge`（可移植、有单测）：只有
    /// "我们确实终止了它" **且** "拿到的码就是我们自己写的那个" 才藏掉。竞争情形（脚本正好在
    /// 那一刻自己退出）拿到的是**它自己的**码，照常上报——unix 侧对这个组合有刻意保留的语义。
    ///
    /// 对齐的契约是 `ide/events.rs` 那句逐字要求："因信号终止、spawn 失败等原因拿不到真实退出码
    /// 时为 `None`，**不伪造 0/1**"——而 `TerminateJobObject` 恰恰会把我们给的码写进子进程的退出
    /// 码里，不翻译就会以 `Some(<我们那个码>)` 的形式冒充"脚本自己的失败码"。
    pub(crate) fn normalize_observed_exit_code(
        &self,
        observed: Option<i32>,
        we_terminated: bool,
    ) -> Option<i32> {
        if exit_code_was_written_by_forge(observed, we_terminated) {
            // 原始码进日志，不丢：它是"这一步到底被谁终止"的唯一机器可读痕迹，
            // 而报给上层的必须是 `None`（见上面那段契约）。
            tracing::debug!(
                job = ?self.job,
                raw_code = ?observed,
                "这一步是被 forge 终止的（超时/取消），Job 里的退出码是我们写进去的，按契约上报 None"
            );
            None
        } else {
            observed
        }
    }

    pub(crate) fn describe(&self) -> String {
        format!("job={:p}", self.job)
    }

    pub(crate) async fn terminate(&self) {
        // SAFETY：job 是本结构体持有的合法句柄。
        //
        // 🔴 退出码用 `HOOK_TERMINATED_EXIT_CODE`（不是 1）：`TerminateJobObject` 会把这个值
        // 写进被终止进程的**退出码**里，而上层（`StepResult.exit_code` → IDE 事件 → journal）
        // 有一条逐字契约"拿不到真实退出码时为 `None`，**不伪造 0/1**"。所以这个值必须能被
        // `exit_code_was_written_by_forge` **无歧义地**认出来（用 1 的话，"脚本自己 exit 1"与
        // "我们终止了它"无法区分），并且由 `normalize_observed_exit_code` 翻译成 `None`。
        let ok = unsafe { TerminateJobObject(self.job, HOOK_TERMINATED_EXIT_CODE) };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            // 终止失败意味着后代可能仍在运行——这条必须响（对齐 unix 侧 `cancel_process_group`
            // 里那句同族 warn）。
            tracing::warn!(job = ?self.job, error = %err, "TerminateJobObject 失败，后代可能仍在运行");
        }
    }

    pub(crate) async fn reap_survivors(&self) {
        let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
        let mut returned = 0u32;
        // SAFETY：info 是上面初始化的结构体，长度按自身 size 传；job 合法。
        let ok = unsafe {
            QueryInformationJobObject(
                self.job,
                JobObjectBasicAccountingInformation,
                &mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION as *mut c_void,
                std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                &mut returned,
            )
        };
        if ok == 0 {
            // 查不出来就**不乱杀**：这条路径的正常语义是"确认有幸存者才清理"，查不到不等于
            // 没有也不等于有。如实记一条警告，让"漏清理"这件事至少留下痕迹。
            tracing::warn!(job = ?self.job, error = %std::io::Error::last_os_error(), "查询 Job 活跃进程数失败，跳过幸存者清理");
            return;
        }
        if info.ActiveProcesses > 0 {
            tracing::warn!(job = ?self.job, active = info.ActiveProcesses, "钩子步骤主进程已正常退出，但 Job 里仍有存活进程，执行收尾清理");
            self.terminate().await;
        }
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        if !self.job.is_null() {
            // SAFETY：job 由 CreateJobObjectW 创建，必须 CloseHandle。因为设了
            // `KILL_ON_JOB_CLOSE`，这一步同时是"这一步结束了，job 里不该再有活着的进程"的
            // 最后一道保证——即便 `reap_survivors` 因为查询失败而跳过了清理。
            unsafe { CloseHandle(self.job) };
        }
    }
}

fn supervision_error(
    step_index: u32,
    what: impl Into<String>,
    source: std::io::Error,
) -> HookExecError {
    HookExecError::Supervision {
        step_index,
        what: what.into(),
        source,
    }
}

/// 尽力收拢一个**没能加进 job** 的进程树（adopt 失败路径）。
///
/// 为什么用 `taskkill /T /F /PID <child>`：`Child::start_kill()` 走 `TerminateProcess`，
/// **只杀直系子进程**；而这个子进程恰恰不在我们的 job 里，所以没有任何内核机制能一次收拢它的
/// 后代——只剩"按父子关系遍历"这一条路，`taskkill` 正是系统自带的那个实现（argv 的形状由
/// `job_policy::taskkill_argv` 钉住：**只有** `/T /F /PID`，不许 `/S` 连远程、不许 `/IM` 按
/// 镜像名群杀）。
///
/// **不等待它**（`spawn` 而不是 `status`）：这里是在 async 任务里的一条同步错误路径上，
/// 为一个外部进程阻塞 runtime 工作线程的代价，比"不知道 taskkill 的退出码"更大；而我们真正
/// 要报的是**竞争窗口**（无论 taskkill 成功与否它都存在），不是它的判决。直系子进程的死亡由
/// 紧随其后的 `start_kill()` 保证，不依赖 taskkill。
fn best_effort_reclaim_unmanaged_tree(child: &mut Child, step_index: u32, program: &str) {
    let pid = child.id();
    if let Some(pid) = pid {
        let argv = taskkill_argv(pid);
        let spawned = std::process::Command::new("taskkill")
            .args(&argv)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        match spawned {
            Ok(_) => tracing::warn!(
                step = step_index,
                pid,
                program,
                args = ?argv,
                warning = %orphan_escape_warning(step_index, pid),
                "认领 Job 失败，已尽力收拢该子进程的子树"
            ),
            // 起不来（PATH 异常、被安全软件拦）也要响亮：此时连"尽力"都没做到。
            Err(err) => tracing::warn!(
                step = step_index,
                pid,
                program,
                error = %err,
                warning = %orphan_escape_warning(step_index, pid),
                "认领 Job 失败且起不了 taskkill，该子进程的后代完全不受监督"
            ),
        }
    }
    // 兜底那一刀：直系子进程一定死，不依赖 taskkill 是否可用、也不依赖父子关系快照是否还准。
    if let Err(kill_err) = child.start_kill() {
        tracing::warn!(
            step = step_index,
            error = %kill_err,
            "认领 Job 失败后终止子进程也失败，可能留下一个没人管的进程"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::JobObjects::{
        JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
    };

    /// 🔴 **回读**：问内核"我们刚才设的 LimitFlags 到底是什么"，而不是只看我们传了什么。
    ///
    /// 为什么必须要这一条（而 `job_policy` 里那些断言不够）：那边证明的是"我们**打算**传什么"，
    /// 而 `SetInformationJobObject` 的调用形状（结构体布局、长度、`JobObjectExtendedLimitInformation`
    /// 这个枚举值本身）任何一处抄错，都可能让它**成功返回但设的却是别的东西**——那时"孙进程能逃出
    /// job"是静默的。这里把内核的答案拿回来直接比。
    ///
    /// ⚠️ 两个方向都断言：等于我们要的那组；**且**不含 breakaway 那两位（后者单独再写一遍不是
    /// 冗余——它对应的是"这个性质为什么成立"这件事本身，见 `job_policy::HOOK_JOB_LIMIT_FLAGS`）。
    ///
    /// ⚠️ **本仓库没有 Windows 机器，这条从未执行过**（docs/design/34 §5.2 第 7 项）。
    #[test]
    fn the_job_is_actually_created_without_any_breakaway_flag() {
        let tree = ProcessTree::prepare(0).expect("建 job 应成功");

        let mut read_back: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        let mut returned = 0u32;
        // SAFETY：`read_back` 是刚初始化的结构体、长度按自身 size 传；job 由上面 prepare 创建。
        let ok = unsafe {
            QueryInformationJobObject(
                tree.job,
                JobObjectExtendedLimitInformation,
                &mut read_back as *mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION as *mut c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                &mut returned,
            )
        };
        assert_ne!(ok, 0, "回读 job 的 LimitFlags 失败: {}", std::io::Error::last_os_error());
        let actual = read_back.BasicLimitInformation.LimitFlags;
        assert_eq!(
            actual, HOOK_JOB_LIMIT_FLAGS,
            "内核里 job 的 LimitFlags 与我们声明的不是同一组（我们声明 {HOOK_JOB_LIMIT_FLAGS:#x}，\
             内核里是 {actual:#x}）——**这条红了说明孙进程可能逃出 job**，先看 `SetInformationJobObject` \
             那几行的结构体/长度/枚举值"
        );
        assert_eq!(
            actual & (JOB_OBJECT_LIMIT_BREAKAWAY_OK | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK),
            0,
            "job 上出现了 breakaway 位（{actual:#x}）⇒ `terminate()` 会杀一棵不完整的树，\
             而 TerminateJobObject 照样返回成功、什么都不报"
        );
    }

    /// 正对照：`prepare` 拿到的句柄必须是活的、能查的——否则上面那条断言可能因为"查询根本
    /// 失败"而以另一种方式变红（§㊺：探针坏了和被测对象坏了同形）。这里断言句柄非空且
    /// `describe()` 与它自洽。
    #[test]
    fn a_prepared_tree_exposes_a_live_job_handle() {
        let tree = ProcessTree::prepare(3).expect("建 job 应成功");
        assert!(!tree.job.is_null(), "prepare 成功却拿不到句柄");
        assert!(tree.describe().starts_with("job="), "describe 应报 job 句柄: {}", tree.describe());
    }

    /// 🔴 **端到端**：被 job 终止的子进程，其退出码必须被规范化成 `None`（"不伪造 0/1"）。
    ///
    /// 这条**先钉前提、再验结论**：第一步断言"`TerminateJobObject` 确实会把它写进子进程的退出码"
    /// ——这一步是本仓库**在 Mac 上无法验证**的那半（`job_policy` 的判据只证明"如果拿到那个码就
    /// 藏掉"）。前提若不成立（比如将来 Windows 改了行为、或那个码被内核改写），这条会以
    /// "前提不成立"的方式变红，而不是让结论静默地变得无关紧要（§㊺）。
    ///
    /// ⚠️ **本仓库没有 Windows 机器，这条从未执行过**（docs/design/34 §5.2 第 23 项）。
    #[tokio::test]
    async fn a_job_terminated_child_reports_no_exit_code() {
        let mut tree = ProcessTree::prepare(0).expect("建 job 应成功");
        let mut command = Command::new("cmd");
        // `ping -n 61` ≈ 60 秒：够长，保证它是在我们 terminate 时还活着的那一个。
        command.arg("/c").arg("ping -n 61 127.0.0.1 >nul");
        let mut child = command.spawn().expect("spawn 应成功");
        tree.adopt(&mut child, "cmd", 0).expect("adopt 应成功");

        tree.terminate().await;
        let status = child.wait().await.expect("wait 应成功");
        assert_eq!(
            status.code(),
            Some(HOOK_TERMINATED_EXIT_CODE as i32),
            "前提：`TerminateJobObject(job, code)` 会把 code 写进被终止进程的退出码里。\
             这一条不成立 ⇒ 下面那条断言的结论就与真实行为无关了（先查这个，别改下面那条）"
        );
        assert_eq!(
            tree.normalize_observed_exit_code(status.code(), true),
            None,
            "被 forge 终止的步骤必须报 `exit_code=None`——`ide/events.rs` 的契约逐字要求\
             「拿不到真实退出码时为 None，不伪造 0/1」，而那个码正是我们自己写进去的"
        );
        // 反方向（同一函数、同一进程，只是没有"我们终止"这个事实）：脚本自己的退出码必须原样
        // 上报，不许被洗掉。
        assert_eq!(
            tree.normalize_observed_exit_code(Some(3), false),
            Some(3),
            "没有终止过就不能藏退出码——否则一次真实的失败会被说成「没有退出码」"
        );
    }
}
