//! 钩子子进程的**进程树监督**边界（docs/design/34 §3.2）。
//!
//! ## 先讲意图
//!
//! 钩子执行的正确性有一条硬要求：**超时/取消/正常退出之后，不能留下还在跑的后代进程**。
//! Unix 上这件事靠进程组（`setpgid(0, 0)` + `kill(-pgid, ...)`），Windows 上没有进程组
//! 这个概念，对应物是 **Job Object**（内核级的进程容器，`TerminateJobObject` 一次终止
//! 整棵树，`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 连"父进程被强杀"那种情况都能覆盖）。
//!
//! 两者机制完全不同，但**接口必须只有一个**：调用方（`hooks/exec.rs`）要说的只是
//! "把这棵树管起来" / "终止这棵树" / "正常跑完之后还有没有幸存者"，不该按平台分叉出一套
//! 执行循环（那样两个平台的行为会各自漂移，而漂移点恰恰都在"进程泄漏"这类不响的地方）。
//!
//! ## 两个平台的能力差异（写在这里，不要以为漏做了）
//!
//! | | unix | windows |
//! |---|---|---|
//! | 覆盖孙进程 | 进程组 | Job Object |
//! | 终止时序 | TERM → 宽限 → KILL | `TerminateJobObject`（**没有宽限期**） |
//! | 父进程被强杀时 | ❌ 后代成孤儿（`exec.rs` 记着这个已知缺口） | ✅ `KILL_ON_JOB_CLOSE` 兜住 |
//!
//! ⚠️ **Windows 没有 SIGTERM 的等价物**（控制台 `CTRL_BREAK_EVENT` 只在特定条件下有效，
//! 且要求子进程以 `CREATE_NEW_PROCESS_GROUP` 创建、父进程有控制台），所以第一版直接强制
//! 终止——这也是 GitLab Runner 等在 Windows 上的既有做法。**这是有意的行为差异，不是降级**：
//! 一个不存在的信号机制没法"降级实现"。要补的是"宽限期"本身，见 docs/design/34 §3.2 的
//! Windows 原生验收项。
//!
//! ⚠️ **Windows 侧"加入 Job"有一个很窄的窗口**（见 `supervision/windows.rs` 的
//! `adopt`）：先 `CreateProcess` 再 `AssignProcessToJobObject`，两步之间子进程若已 fork 出
//! 孙进程，那个孙进程不在 job 里。关掉它需要 `CREATE_SUSPENDED` + 手工 resume 主线程
//! （Rust std 不暴露线程句柄，得自己枚举线程）或 `STARTUPINFOEX` 的 job list 属性
//! （Rust std 不暴露）。本轮**没有**用这些手段，如实记在这里，不假装窗口不存在。

use tokio::process::{Child, Command};

use super::exec::HookExecError;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as imp;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as imp;

#[cfg(not(any(unix, windows)))]
compile_error!(
    "钩子的进程树监督只实现了 unix（进程组）与 windows（Job Object）两条路径——\
     新增平台时必须显式实现，不允许静默退化（那会表现为'超时之后后代还在跑'这种不响的失败）"
);

/// Job Object 里**与平台 API 无关**的那一半：`LimitFlags` 的判据与 adopt 失败的诊断文案。
///
/// 与 `daemon/pipe_policy.rs` 同一形状、同一理由（那个文件头把理由写全了）：`windows.rs` 整块是
/// `cfg(windows)`，写在那里的单测在本仓库现有 CI（Linux + macOS）上一次都不会被执行，而这里放的
/// 两样东西恰好都是"判错了不响"的类型。条件编译只在需要它的地方编：Windows 上必须有
/// （`windows.rs` 用它），其它平台只在跑单测时要。
#[cfg(any(windows, test))]
mod job_policy;

/// 一个钩子步骤的进程树。
///
/// 生命周期严格是三步：`prepare` →（`configure_command` → `spawn`）→ `adopt`。顺序反了
/// 就得不到正确的覆盖范围（unix 上 `setpgid` 必须在 exec 之前，windows 上只有 spawn 出来
/// 的进程才能被放进 job）。
pub(crate) struct ProcessTree {
    inner: imp::ProcessTree,
}

impl ProcessTree {
    /// spawn 之前建好监督器。
    ///
    /// windows 侧这一步真的做事（建 Job Object 并设 `KILL_ON_JOB_CLOSE`）；unix 侧无状态。
    /// **仍然保留这一步**而不是让 `adopt` 内部惰性建 job：`CreateJobObject` 失败必须发生在
    /// "子进程被启动"之前——否则我们会启动一个没人管的子进程，再去报错（`§46`：一个从未
    /// 执行过的路径第一次执行也是这次改动的一部分，这里要的正是"失败要早"）。
    pub(crate) fn prepare(step_index: u32) -> Result<Self, HookExecError> {
        Ok(Self {
            inner: imp::ProcessTree::prepare(step_index)?,
        })
    }

    /// 把平台需要的东西挂到 `Command` 上（在 `spawn` 之前调用）。
    pub(crate) fn configure_command(&self, command: &mut Command) {
        self.inner.configure_command(command);
    }

    /// 认领刚 spawn 出来的子进程（在 `spawn` 之后**立刻**调用）。
    ///
    /// 失败时**调用方必须终止这个子进程**——`adopt` 自己尽力处理（windows 侧失败路径会
    /// 终止掉那个还没被管起来的进程），返回 `Err` 意味着"这一步不能继续跑"。
    ///
    /// 取 `&mut Child`（而不是 `&Child`）是因为 windows 的失败路径要调 `Child::start_kill`，
    /// 它按签名就是可变借用；为了迁就这点让 unix 侧也接 `&mut` 是**有意的**——两个平台
    /// 共用同一个签名，调用点就不会长出两套写法。
    pub(crate) fn adopt(
        &mut self,
        child: &mut Child,
        program: &str,
        step_index: u32,
    ) -> Result<(), HookExecError> {
        self.inner.adopt(child, program, step_index)
    }

    /// 终止整棵树怎么打日志（unix：`pgid=...`；windows：`job=...`）。两条日志用同一个字段名
    /// 会让排障的人以为两个平台的语义一样。
    pub(crate) fn describe(&self) -> String {
        self.inner.describe()
    }

    /// **规范化"这一步是我们叫停的"时的退出码**（`we_terminated` = 本步因超时/取消被终止）。
    ///
    /// 存在的理由只有一个平台差异：Windows 的 `TerminateJobObject` 会**把我们给的终止码写进
    /// 被终止进程的退出码里**，于是 `exit_code` 会以 `Some(<我们那个码>)` 的形态冒充"脚本自己的
    /// 退出码"——而上层有一条逐字契约（`ide/events.rs` 的 `HookStepFinishedEvent::exit_code`）：
    /// "拿不到真实退出码时为 `None`，**不伪造 0/1**"。unix 侧发了信号、内核记 `code()=None`，
    /// 本来就不需要翻译（恒等实现）。
    ///
    /// ⚠️ **判据不只是 `we_terminated`**：只有"我们终止了它" **且** "拿到的码正是我们写进去的
    /// 那个" 才藏。理由见 `job_policy::exit_code_was_written_by_forge`（可移植、有单测）——
    /// 超时/取消与"脚本自己正好在那一刻退出"是竞争关系，那时 `Some(0)` 是**它自己的**码，
    /// 必须如实上报（unix 侧有测试刻意钉着 `Some(0)+timed_out`）。
    pub(crate) fn normalize_observed_exit_code(
        &self,
        observed: Option<i32>,
        we_terminated: bool,
    ) -> Option<i32> {
        self.inner.normalize_observed_exit_code(observed, we_terminated)
    }

    /// 超时/取消时的终止：**覆盖整棵树**（含孙进程）。
    pub(crate) async fn terminate(&self) {
        self.inner.terminate().await;
    }

    /// 主进程正常退出之后的收尾：树里还有幸存者（脚本自己 `sleep 90 &` 出去的后台进程）
    /// 才清理——便宜的那种检查（unix `kill(-pgid, 0)` / windows 查 job 的活跃进程数）不该
    /// 让最常见的路径（脚本正常跑完、没有后台进程）平白变慢。
    pub(crate) async fn reap_survivors(&self) {
        self.inner.reap_survivors().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        crate::daemon::test_support::short_temp_dir(name)
    }

    /// **孙进程也必须被终止**——这是整个模块存在的理由（docs/design/34 §3.2）。
    ///
    /// 构造：脚本先起一个后台孙进程（写一个标记文件），再自己挂住不退。终止之后断言
    /// **孙进程也死了**（它本来会在若干秒后写第二个标记文件，等够时间之后那个文件必须不存在）。
    ///
    /// ⚠️ 这条测试在两个平台上跑的是两套完全不同的机制（进程组 / Job Object），它在哪一边
    /// 绿都只证明那一边——**不能用"macOS 上绿了"推断 Windows 也能回收孙进程**。
    /// Windows 上的原生验收见 docs/design/34 §5.2 第 7 项。
    #[tokio::test]
    async fn terminate_kills_the_whole_tree_including_grandchildren() {
        let dir = temp_dir("supervision-grandchild");
        let started = dir.join("grandchild-started");
        let late = dir.join("grandchild-survived");

        let mut tree = ProcessTree::prepare(0).expect("prepare 应成功");
        let mut command = script_command(&["started", "late"], &started, &late);
        tree.configure_command(&mut command);
        let mut child = command.spawn().expect("spawn 应成功");
        tree.adopt(&mut child, "test-script", 0)
            .expect("adopt 应成功");

        // 等孙进程真的起来（它写 started 标记），否则下面的断言会因为"还没来得及起"而假绿。
        wait_for_file(&started).await;

        tree.terminate().await;
        // 孙进程本应在 started 之后 3 秒写 late；终止之后它必须再也写不出来。
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        assert!(
            !late.exists(),
            "孙进程在 terminate 之后仍然活着（它写出了 {}）——进程树没有被整棵终止",
            late.display()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 正常跑完、没有后台进程时，`reap_survivors` 是廉价的无操作——不能对最常见的路径
    /// （脚本正常退出）平白加一次长等待。
    #[tokio::test]
    async fn reap_survivors_is_cheap_when_the_script_left_nothing_behind() {
        let dir = temp_dir("supervision-clean-exit");
        let done = dir.join("done");
        let never = dir.join("never");

        let mut tree = ProcessTree::prepare(0).expect("prepare 应成功");
        let mut command = script_command(&["done"], &done, &never);
        tree.configure_command(&mut command);
        let mut child = command.spawn().expect("spawn 应成功");
        tree.adopt(&mut child, "test-script", 0)
            .expect("adopt 应成功");
        child.wait().await.expect("wait 应成功");

        let started = std::time::Instant::now();
        tree.reap_survivors().await;
        // 10 秒是 unix 侧的 TERM 宽限；这里要求"没有幸存者时远快于它"。留足余量避免负载
        // 波动造成 flaky（真正要排除的是"无条件走完整套 TERM→宽限→KILL"）。
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "没有幸存者时不该付出宽限期代价，实际耗时 {:?}",
            started.elapsed()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 起一个"写 started 标记 → 起后台孙进程（延迟写 late 标记）→ 自己挂住"的脚本。
    ///
    /// 两个平台各用各自的 shell（unix `sh` / windows `cmd`），**不是为了省事**：这里测的
    /// 恰恰是"平台自己的进程创建机制"能不能被整棵终止，用一个跨平台的中间层（比如
    /// 内嵌的 python）会把被测对象换成那个中间层。
    /// ⚠️ **`first` 这个标记必须由孙进程写**（不是由主脚本写）——理由见 windows 分支的注释：
    /// 由主脚本写的话，"孙进程压根没起来"时那条 `late` 不存在的断言**恒真**，测试会假绿。
    #[cfg(unix)]
    fn script_command(args: &[&str], first: &std::path::Path, second: &std::path::Path) -> Command {
        let body = if args.first() == Some(&"started") {
            // 子 shell 是**孙进程**：它先写 first（证明它真的起来了），等 3 秒再写 second。
            format!(
                "( touch '{}'; sleep 3; touch '{}' ) & sleep 60",
                first.display(),
                second.display()
            )
        } else {
            format!("touch '{}'", first.display())
        };
        let mut command = Command::new("sh");
        command.arg("-c").arg(body);
        command
    }

    /// Windows fixture：**写成两个真实的 `.bat` 文件**（主脚本也落文件，不走 `cmd /c "<内联体>"`
    /// ——那条路上的引号/路径规则正是真机报 "Windows filename syntax incorrect" 的地方）。
    ///
    /// 🔴 **真机 job 2088071 教出来的两条**：
    /// 1. 旧版把 unix 的 sh 语法思路带到了 Windows（内联 body + `start` + 引号），真机上脚本
    ///    **根本没起来**（`grandchild-started` 未产生，日志里是 "Windows filename syntax incorrect"）；
    /// 2. 更要紧的是**旧断言结构上是空的**：`first` 由**主**脚本写、"孙进程没起来"时 `late` 不存在
    ///    照样通过 ⇒ 一条**恒真**的断言。现在 `first` 由**孙进程**写 ⇒ "孙进程真的起来了"有了正对照，
    ///    `late` 不存在才真正说明"它被终止了"。
    ///
    /// ⚠️ 用 `ping -n N 127.0.0.1 >nul` 当 sleep（不是 `timeout /t`：后者在 stdin 被重定向时会
    /// 直接报 "Input redirection is not supported" ⇒ 脚本提前结束 ⇒ 又变成测一个空场景）。
    #[cfg(windows)]
    fn script_command(args: &[&str], first: &std::path::Path, second: &std::path::Path) -> Command {
        let dir = first.parent().expect("标记文件必须在某个目录里");
        if args.first() == Some(&"started") {
            // 孙进程：先写 first（**证明它真的起来了**），等约 3 秒再写 second。
            let grandchild = dir.join("grandchild.bat");
            std::fs::write(
                &grandchild,
                format!(
                    "@echo off\r\necho x > \"{}\"\r\nping -n 4 127.0.0.1 >nul\r\necho x > \"{}\"\r\n",
                    first.display(),
                    second.display()
                ),
            )
            .expect("写孙进程脚本失败");
            // 主脚本：起孙进程（`start "" /b`：第一个引号参数是窗口标题，`/b` 不新开窗口），
            // 然后自己挂住（约 60 秒）等被 terminate。
            let main = dir.join("main.bat");
            std::fs::write(
                &main,
                format!(
                    "@echo off\r\nstart \"\" /b \"{}\"\r\nping -n 61 127.0.0.1 >nul\r\n",
                    grandchild.display()
                ),
            )
            .expect("写主脚本失败");
            let mut command = Command::new("cmd");
            command.arg("/c").arg(&main);
            command
        } else {
            // "廉价回收"那条用例只需要一个**马上正常退出**的脚本。
            let main = dir.join("quick.bat");
            std::fs::write(
                &main,
                format!("@echo off\r\necho x > \"{}\"\r\n", first.display()),
            )
            .expect("写快脚本失败");
            let mut command = Command::new("cmd");
            command.arg("/c").arg(&main);
            command
        }
    }

    /// 🔴 **正对照**：不 terminate 时，孙进程必须真的写得出 `late`。
    ///
    /// 为什么必须有这一条：上面那条测试的结论是"`late` **不存在**"，而"存在一个让 `late` 永远
    /// 不存在的原因（孙进程没起来）"与"我们把它终止了"**输出完全同形**（§㊺）。真机 job 2088071
    /// 就是在这个形状上假绿的（同时日志里躺着 "Windows filename syntax incorrect"）。
    /// ⇒ 这条先把 fixture 自己的前提证明掉，再让那条去断言"终止有效"。
    ///
    /// ⚠️ 它在两个平台上都跑（unix 用 sh、windows 用 .bat），代价是几秒钟。
    #[tokio::test]
    async fn the_fixture_really_starts_a_grandchild_that_can_write_its_late_marker() {
        let dir = temp_dir("supervision-fixture-control");
        let started = dir.join("grandchild-started");
        let late = dir.join("grandchild-late");

        let mut tree = ProcessTree::prepare(0).expect("prepare 应成功");
        let mut command = script_command(&["started", "late"], &started, &late);
        tree.configure_command(&mut command);
        let mut child = command.spawn().expect("spawn 应成功");
        tree.adopt(&mut child, "test-script", 0).expect("adopt 应成功");

        // 孙进程真的起来了（它自己写的标记）。
        wait_for_file(&started).await;
        // 不被终止 ⇒ 它必须活到写出 late（约 3 秒后）。
        tokio::time::sleep(std::time::Duration::from_secs(6)).await;
        assert!(
            late.exists(),
            "孙进程写出了 {} 却写不出 {}——fixture 的时序/接线有问题，\
             那么「terminate 之后 late 不存在」那条断言就是恒真的（假绿）",
            started.display(),
            late.display()
        );

        // 收尾：把整棵树清掉（不然这条测试自己会留一个挂着的进程）。
        tree.terminate().await;
        let _ = child.wait().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn wait_for_file(path: &std::path::Path) {
        for _ in 0..200 {
            if path.exists() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("等待标记文件出现超时: {}（脚本没跑起来？）", path.display());
    }
}
