//! Job Object 里**与平台 API 无关**的那一半：标志位判据、adopt 失败的诊断文案。
//!
//! ## 为什么单独一个文件
//!
//! 与 `daemon/pipe_policy.rs` 同一形状、同一理由：`supervision/windows.rs` 整块是
//! `cfg(windows)`，**写在它里面的单测在本仓库现有 CI（Linux + macOS）上一次都不会被执行**。
//! 而这里放的两样东西恰好都是"判错了不响"的类型——标志位少一个/多一个、文案说不清成因，
//! 现象都只是"某些情况下后代没被回收"或"用户拿着一句没用的话去查权限"。抽到这边之后，
//! 它们在**任何平台**上都能跑单测；Windows 侧只负责把真实的 Win32 调用接上去。
//!
//! ⚠️ **这不改变"真机语义还没验"**：`SetInformationJobObject` 是否真的按这里假设的方式生效，
//! 只有 `windows.rs` 里那条**回读**测试（`QueryInformationJobObject` 拿回 LimitFlags）和
//! docs/design/34 §5.2 的真机项能回答。

// ── Job Object 的 LimitFlags（硬编码理由同 `pipe_policy`：windows-sys 只在 cfg(windows) 上是依赖）
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`：job 的**最后一个句柄被关闭**时终止 job 里的所有进程。
/// 它同时覆盖三件事：正常收尾、`terminate()` 之后的兜底、以及**forge 自己被强杀**
/// （进程死了 ⇒ 句柄被关 ⇒ 后代跟着死）。unix 侧没有等价物（句柄被强杀时进程组会成孤儿）。
pub(crate) const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

/// `JOB_OBJECT_LIMIT_BREAKAWAY_OK`：**允许**子进程用 `CREATE_BREAKAWAY_FROM_JOB` 主动脱离 job。
/// 🔴 **我们不要它**——这是"孙进程逃出监督"的**唯一**出路，见下面 [`HOOK_JOB_LIMIT_FLAGS`]。
pub(crate) const JOB_OBJECT_LIMIT_BREAKAWAY_OK: u32 = 0x0000_0800;

/// `JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK`：比上面那个更松——子进程**连
/// `CREATE_BREAKAWAY_FROM_JOB` 都不用**就能脱离。**我们也不要它。**
pub(crate) const JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK: u32 = 0x0000_1000;

/// 钩子 job 的 `LimitFlags`：**只开** `KILL_ON_JOB_CLOSE`。
///
/// 🔴 **为什么"只开"这件事值得钉**：`KILL_ON_JOB_CLOSE` 是"关掉 job ⇒ 里面所有进程一起死"，
/// 而 breakaway 那两位是**相反方向**的出口——加上之后，`cmd` 里的 `start`、或任何显式用
/// `CREATE_BREAKAWAY_FROM_JOB` 起的进程就能**合法地**跑出 job，于是：
/// - `terminate()` 杀的是一棵不完整的树，**而且没有任何东西会提示**（TerminateJobObject 照常
///   返回成功）；
/// - `KILL_ON_JOB_CLOSE` 那条"forge 被强杀、后代跟着死"的保证也一起漏。
///
/// ⇔ 也就是说：**"孙进程一定回收"这个性质，实际上是由"我们没有打开那两位"保证的**，
/// 而不是由 `terminate()` 保证的。把这件事写成一个常量 + 一条编译期断言，是为了让"顺手再加
/// 一个 flag"这个动作在编译期就被拦下来（见文件末尾的 `const _` 与那条测试）。
pub(crate) const HOOK_JOB_LIMIT_FLAGS: u32 = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

/// 判据：这组 `LimitFlags` 会不会让孙进程**逃出** job。
///
/// 只看 breakaway 两位：其余位（KILL_ON_JOB_CLOSE / DIE_ON_UNHANDLED_EXCEPTION / 各种用量上限）
/// 都不影响"这棵树能不能被整棵终止"。
pub(crate) const fn job_limits_let_a_grandchild_escape(flags: u32) -> bool {
    flags & (JOB_OBJECT_LIMIT_BREAKAWAY_OK | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK) != 0
}

/// **编译期断言**：我们给 job 设的那组标志**不许**含 breakaway 位。
///
/// 这是本仓库纪律里最强的那一层（`docs/testing/09` §㊽ 的层级第 3 档：结构上无法表达那个
/// 错误）——有人"顺手"往 [`HOOK_JOB_LIMIT_FLAGS`] 里再加一个 flag（尤其那两个 breakaway，
/// 名字看着人畜无害），**编译当场失败**，而不是等到某台真机上发现孙进程没被回收。
const _: () = assert!(
    !job_limits_let_a_grandchild_escape(HOOK_JOB_LIMIT_FLAGS),
    "钩子 job 的 LimitFlags 不许含 BREAKAWAY_OK / SILENT_BREAKAWAY_OK——\
     那两位是孙进程逃出监督的唯一出路：terminate() 会杀一棵不完整的树，而且什么都不报"
);

/// 我们用 `TerminateJobObject` 终止 job 时写进去的退出码。
///
/// 🔴 **取值刻意远离脚本自己可能用到的码**（1 / 2 / 126 / 127 / 137 …）：下面那条判据要回答
/// 的问题正是"这个码是**我们写进去的**，还是脚本自己退出来的"——用 `1` 的话，两者在同一瞬间
/// 无法区分（而"被我们超时终止"与"脚本真的失败"对上层是两件事）。选 `0x464F5247`（ASCII
/// `FORG`）还有个附带好处：万一它以原始形态出现在任何日志/进程查看器里，一眼能认出是 forge
/// 写的，而不是某个脚本的失败码。
///
/// ⚠️ 它**不该**被上层看到：`normalize_observed_exit_code` 会把它翻译成 `None`。
/// 对齐的是契约 `crate::ide::events::HookStepFinishedEvent::exit_code` 那句逐字要求——
/// "因信号终止、spawn 失败等原因拿不到真实退出码时为 `None`，**不伪造 0/1**"。
pub(crate) const HOOK_TERMINATED_EXIT_CODE: u32 = 0x464F_5247;

/// 判据：观察到的这个退出码是不是**我们自己写进去的**（而不是脚本自己的退出码）。
///
/// 两个条件都要满足，而且**第二个条件比第一个更重要**：
/// - `we_terminated`：这一步确实是我们叫停的（`timed_out || canceled`）；
/// - `observed == HOOK_TERMINATED_EXIT_CODE`：拿到手的码就是我们写进去的那个。
///
/// ⇒ 只有**同时**成立才把退出码藏掉。**只按 `we_terminated` 藏是错的**：超时/取消与"脚本自己
/// 正好在那一刻退出"是竞争关系（`select!` 在两条分支都就绪时随机选一条，本仓库已有既成语义），
/// 那种情况下子进程的码是**它自己的**（可能是 0，也可能是 127），必须如实上报——unix 侧有一条
/// 测试**刻意钉着** `exit_code=Some(0) + timed_out` 这个组合（脚本 trap 了 TERM 体面退出 0）。
///
/// ⚠️ 有意**不是 `const fn`**：`Option<i32> == Option<i32>` 在 const 上下文里还没稳定
/// （`PartialEq` 不是 const trait），而这里也不需要——它是一个运行期判据，不是编译期常量。
pub(crate) fn exit_code_was_written_by_forge(observed: Option<i32>, we_terminated: bool) -> bool {
    we_terminated && observed == Some(HOOK_TERMINATED_EXIT_CODE as i32)
}

/// `taskkill` 的 argv：**受限**地尽力收拢一个我们没能认领的进程树（adopt 失败路径）。
///
/// 🔴 **"受限"是这条判据的一部分，不是形容词**：只要 `/T`（连同子树）`/F`（强制）`/PID`（这一个
/// 进程），**没有** `/S`（远程主机）、没有 `/IM`（按镜像名杀光同机所有同名进程——那会把用户
/// 自己开的同名进程一起杀掉）。写成被单测钉住的函数，是为了让"顺手多给一个参数"这件事在
/// Mac 上就能被拦下来。
///
/// ⚠️ **`/T` 的前提本身也是边界**：它靠"**父 PID 链在快照里可见**"来遍历 ⇒ 父进程**已经退出**
/// （子进程被改挂到别的父下）或那条链在快照里看不到时，那部分子树**不会被 `/T` 找到**。
/// 这与 [`orphan_escape_warning`] 里说的"快照与 fork 的竞争窗口"是**两个独立漏点**：
/// 那个是"拍完快照它才 fork"，这个是"拍快照时那条链就已经不在"。两个都拦不住"事后枚举"这件事。
pub(crate) fn taskkill_argv(pid: u32) -> Vec<String> {
    vec![
        "/T".to_string(),
        "/F".to_string(),
        "/PID".to_string(),
        pid.to_string(),
    ]
}

/// adopt 失败、`taskkill` 收拢之后留下的**结构化警告**要说的那句话。
///
/// 它必须把"竞争窗口"这件事说出来：`taskkill /T` 走的是**快照出来的父子关系**，
/// 而 `taskkill` 建快照与遍历之间，那个子进程仍可能 fork 出新的孙进程（或把已有的孙进程
/// 重新挂到别的父进程下）——那部分**逃得掉**，且我们事后无法知道逃了几个。
/// 不写这句的话，"清理过了"会被读成"清干净了"。
pub(crate) fn orphan_escape_warning(step_index: u32, pid: u32) -> String {
    format!(
        "第 {step_index} 步认领 Job 失败后已对 pid={pid} 执行受限 taskkill（/T /F）尽力收拢其子树；\
         ⚠️ 这是**尽力而为**：taskkill 走的是快照到的父子关系，与那个子进程的 fork 之间存在竞争窗口，\
         在此期间新起或已被改挂父进程的后代仍然可能逃逸，事后无法枚举"
    )
}

/// `AssignProcessToJobObject` 失败时的诊断文案。
///
/// 它存在的理由与 `daemon/pipe_policy.rs` 的 `name_in_use_message`（T1）逐字同源：**光有
/// 原始错误码会把人送去查错的方向**。这条路径上最常见的是 `ERROR_ACCESS_DENIED`(5)，而它
/// 在这里几乎从不意味着"forge 没有权限动自己的子进程"，而是"这个进程**已经在别人的 job 里**"
/// （被 CI runner / `start` / 上层 job 起的 daemon 就有这种情况）——用户去查 ACL 会一无所获。
///
/// ⚠️ **有意不按错误码分支**：这里没有 T1 那种"同一个码、两种成因、下一步动作不同"的结构
/// （两种成因的下一步动作都是"看清是谁把进程放进了 job、或换一台不在 job 里的机器跑"），
/// 所以文案统一列出成因、并**始终**带上 `raw=`——判据要靠原始码，不靠猜。
/// （对照：`pipe_policy::name_in_use_message` 是分了两支的，因为那里的成因之一
/// "另一个 daemon 在跑"和"被别的用户抢注"的下一步动作完全不同。）
pub(crate) fn adopt_failure_message(step_index: u32, program: &str, raw: Option<i32>) -> String {
    format!(
        "第 {step_index} 步的子进程（{program}）没能加入进程监督的 Job Object（raw={raw:?}）。\n  \
         这一步已经终止，不会再跑。\n  \
         两种成因：① **这个进程已经在别人的 job 里**——Windows 8 之前不支持嵌套 job，\
         被 CI runner / `start` / 上层 job 起的 forge 会撞上这一条；\
         ② 真的是权限问题（本进程没有操作该子进程的权限）。\n  \
         注意：这不是 forge 的 bug。**不要**默认去查 ACL——只有成因 ② 才和权限有关；\
         成因 ① 的下一步是看清**是哪个上层把 forge 放进了 job**（`Get-Process` 看进程树、\
         或问起它的那套系统），或者换一台不在 job 里的机器跑。\n  \
         ⚠️ 这个子进程**不在我们的 job 里**，所以我们无法用它来收拢它已经起的后代——\
         若它在那几微秒里已经 fork 出孙进程，那些孙进程不会被这一步的收尾清理掉。"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 🔴 **"孙进程一定回收"这件事的判据面**：只有 breakaway 那两位会让孙进程逃出 job。
    ///
    /// 反方向同样重要：其余位（尤其我们真正要用的 `KILL_ON_JOB_CLOSE`）**不许**被判成"会逃"，
    /// 否则这条判据会把正常配置也弄红，然后被下一个人放宽成 `return false`。
    #[test]
    fn only_the_breakaway_bits_let_a_grandchild_escape() {
        assert!(
            !job_limits_let_a_grandchild_escape(HOOK_JOB_LIMIT_FLAGS),
            "我们自己的这组标志必须判成「逃不出去」（否则编译期断言早就拦住了，这里只是可读性）"
        );
        assert!(
            !job_limits_let_a_grandchild_escape(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE),
            "KILL_ON_JOB_CLOSE 是「关掉 job 就一起死」，方向相反，不许判成会逃"
        );

        for escape in [
            JOB_OBJECT_LIMIT_BREAKAWAY_OK,
            JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
            // 混在一起时仍然要能认出来——这是最可能真的写出来的形态（"我只是多加了一个 flag"）。
            HOOK_JOB_LIMIT_FLAGS | JOB_OBJECT_LIMIT_BREAKAWAY_OK,
            HOOK_JOB_LIMIT_FLAGS | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
        ] {
            assert!(
                job_limits_let_a_grandchild_escape(escape),
                "{escape:#x} 含 breakaway 位 ⇒ 必须判成「孙进程能逃出 job」——\
                 这正是 'terminate 杀了不完整的树却什么都不报' 的入口"
            );
        }

        // 与本判据无关的位不该把它弄红（比如将来真的因为别的原因加了一个用量上限）。
        const JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION: u32 = 0x0000_0400;
        assert!(
            !job_limits_let_a_grandchild_escape(
                HOOK_JOB_LIMIT_FLAGS | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION
            ),
            "不含 breakaway 位的其它 flag 不该被判成「会逃」（否则这条判据会被人放宽掉）"
        );
    }

    /// adopt 失败的文案必须**可据以行动**：点明是哪一步、哪个程序、原始码，
    /// **说出"已经在别人的 job 里"这个主要成因**，并明确否掉"这是 forge 的 bug / 去改配置"
    /// 这个方向；最后如实交代我们收拢不了它的后代。
    ///
    /// ⚠️ 最后那句不是免责声明，是**判据的一部分**：它决定了排障的人该不该去追"为什么还有
    /// 孙进程在跑"（答案是在这条路径上追不到，因为那些进程从来不在我们的 job 里）。
    #[test]
    fn the_adopt_failure_message_is_actionable() {
        let msg = adopt_failure_message(2, "cmd.exe", Some(5));
        for needle in ["第 2 步", "cmd.exe", "raw=Some(5)", "别人的 job", "不是 forge 的 bug"] {
            assert!(msg.contains(needle), "文案里必须有 {needle:?}: {msg}");
        }
        assert!(
            msg.contains("不在我们的 job 里"),
            "必须交代「这个进程不在我们的 job 里、它的后代我们收拢不了」——\
             否则下一个人会去追一个在这条路径上不可能有答案的问题: {msg}"
        );
        assert!(
            msg.contains("ACL"),
            "必须明确否掉「查权限」这条错误方向（ACCESS_DENIED 在这里几乎从不意味着权限）: {msg}"
        );

        // 拿不到原始码时也要成立（`raw_os_error()` 在某些构造下是 None）。
        let msg = adopt_failure_message(0, "hooks.sh", None);
        assert!(msg.contains("raw=None") && msg.contains("hooks.sh"), "{msg}");
    }

    /// 🔴 **"不伪造 0/1" 的判据面**：只有"我们终止了它 **且** 拿到手的码就是我们写进去的那个"
    /// 才把退出码藏掉。
    ///
    /// 反方向那几条是这条判据真正的价值所在——**只按 `we_terminated` 藏是错的**：
    /// 超时/取消与"脚本自己正好在那一刻退出"是竞争关系（`select!` 两条分支都就绪时随机选一条），
    /// 那时子进程的码是**它自己的**，必须如实上报（unix 侧有测试刻意钉着 `Some(0)+timed_out`）。
    #[test]
    fn only_our_own_written_exit_code_is_hidden() {
        const OURS: i32 = HOOK_TERMINATED_EXIT_CODE as i32;

        assert!(
            exit_code_was_written_by_forge(Some(OURS), true),
            "我们终止 + 观测到的正是那个码 ⇒ 是我写的，藏掉"
        );

        // ① 脚本自己退出 1（没有超时/取消）：**必须如实上报 1**。把它藏成 None 会把一次真实的
        //    构建失败说成"没有退出码"，那正是 §㉞ 那一族（说了但说错了）。
        assert!(
            !exit_code_was_written_by_forge(Some(1), false),
            "脚本自己 exit 1 必须保留 1——不许因为「反正是失败」就藏掉"
        );
        // ② 我们终止了，但子进程在我们动手前就自己退了（码是它自己的）：同样必须上报。
        for own in [Some(0), Some(127), None] {
            assert!(
                !exit_code_was_written_by_forge(own, true),
                "我们终止了，但退出码是 {own:?}——那是子进程自己的码（或根本没有），必须如实上报"
            );
        }
        // ③ 没有终止、却观测到那个码（理论上不该发生：那是我们自己写进去的常量）⇒ 不藏，
        //    让异常形态露出来（藏着就把一个"别的路径也用了同一个码"的 bug 盖住了）。
        assert!(
            !exit_code_was_written_by_forge(Some(OURS), false),
            "没终止却看到我们那个码 ⇒ 有别的路径在写它，必须露出来而不是藏掉"
        );
        // ④ 那个码必须真的远离脚本常用码（这条判据的地基）。
        assert!(
            !(0..=137).contains(&OURS),
            "我们写进去的码 {OURS} 落在脚本常用退出码区间里 ⇒ 「是不是我写的」将无法判定"
        );
    }

    /// 受限 taskkill 的 argv 必须**只要** `/T /F /PID <pid>`。
    ///
    /// "受限"是判据的一部分：多一个 `/S` 就是连远程机、多一个 `/IM` 就是按镜像名杀光**同机
    /// 所有同名进程**（包括用户自己开的那些）——这两种都是"顺手加个参数"能造成的、且后果不可
    /// 撤销的破坏。这条测试让它在 Mac 上就能被拦下来。
    #[test]
    fn the_taskkill_argv_is_restricted_to_one_pid_and_its_subtree() {
        let argv = taskkill_argv(4321);
        assert_eq!(argv, vec!["/T", "/F", "/PID", "4321"], "argv 形状被钉住，不许加参数");
        let joined = argv.join(" ");
        for forbidden in ["/S", "/IM", "/U", "/P", "cmd", "/C", "powershell"] {
            assert!(
                !argv.iter().any(|a| a == forbidden),
                "受限 taskkill 不许出现 {forbidden:?}（远程主机 / 按镜像名群杀 / 借 shell）: {joined}"
            );
        }
        assert_eq!(
            argv.iter().filter(|a| a.starts_with('/')).count(),
            3,
            "只许三个开关（/T /F /PID），多了就是范围被放大了: {joined}"
        );
        // pid 必须是**那个 child 自己的**，不是任何包装进程的：形状上它只能是最后一项、且是纯数字。
        assert!(
            argv.last().unwrap().chars().all(|c| c.is_ascii_digit()),
            "最后一项必须是纯数字 pid（不要 pid 之外的任何东西）: {joined}"
        );
    }

    /// 收拢之后的警告必须**说出竞争窗口**——否则"清理过了"会被读成"清干净了"。
    #[test]
    fn the_orphan_escape_warning_names_the_race() {
        let msg = orphan_escape_warning(3, 4321);
        for needle in ["第 3 步", "4321", "taskkill", "尽力而为", "逃逸"] {
            assert!(msg.contains(needle), "警告里必须有 {needle:?}: {msg}");
        }
    }

    /// 🔴 **源级守卫**：`LimitFlags` 的每一处**赋值**都必须用那个被编译期断言钉死的常量。
    ///
    /// 它补的是编译期断言管不到的那一半：断言只管"常量本身不含 breakaway 位"，而**有人绕过常量、
    /// 在别处直接写一个字面量**（或在 `prepare()` 那一行上再 `|` 一个 flag）时，断言不会响。
    /// 不响的后果正是本模块存在的理由——`terminate()` 会杀一棵不完整的树，而
    /// `TerminateJobObject` 照样返回成功。
    ///
    /// ⚠️ **它约束的是"写法"不是"语义"，盲点写在下面**（`docs/testing/09` §110）：
    ///
    /// - 只扫 `src/hooks/` 这棵树——job 的 `LimitFlags` 只可能在这里被设，但**扫不到别的目录**；
    /// - 只看**赋值**形态（`.LimitFlags =`）⇒ 经由别的 API/结构体别名间接设值抓不到；
    /// - 逐行扫，**以 `//` 开头的整行被跳过** ⇒ 行尾注释、块注释、字符串字面量里的同名文本抓不到；
    /// - 别名/宏包装抓不到。
    ///
    /// ⇒ 它抓"顺手写错"，不抓"有意绕过"；有意绕过那一半由代码评审 + `windows.rs` 里那条
    /// **回读内核真值**的测试管。
    #[test]
    fn every_limit_flags_assignment_uses_the_verified_constant() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/hooks");
        // 🔴 needle 拆成两半拼（`docs/testing/09` §㊿：自匹配会让守卫凭空多报一处，
        // 把人送去一个不存在的位置）。**不要"化简"回一个字面量。**
        let needle = concat!(".LimitFlags", " =");
        let mut files_scanned = 0usize;
        let mut hits: Vec<(String, usize, String)> = Vec::new();
        collect_lines_containing(&root, needle, &mut files_scanned, &mut hits);

        // 抽取自检（正向对照，先做）：先证明我扫得到【已知存在】的东西，再看"没有"的那一半。
        assert!(files_scanned > 0, "一个文件都没扫到，根目录错了: {}", root.display());
        assert_eq!(
            hits.len(),
            1,
            "期望恰好有**一处**给 job 设 LimitFlags（`windows.rs` 的 `prepare()`，用的是已验证常量）。\
             实际扫到 {} 处：{:#?}\n⇒ 多了：有人在别处又设了一次（那会绕过编译期断言，可能把 breakaway \
             打开）；少了：那一处被删/被改写形态（扫描规则也得跟着看一眼）。",
            hits.len(),
            hits
        );
        for (file, line_no, text) in &hits {
            let t = text.trim();
            assert!(
                t.contains("HOOK_JOB_LIMIT_FLAGS"),
                "{file}:{line_no} 设了 LimitFlags 但用的不是已验证常量——\
                 绕过编译期断言就有可能打开 breakaway 位，而那时 terminate() 杀的是不完整的树:\n  {t}"
            );
            assert!(!t.starts_with("//"), "{file}:{line_no} 的赋值出现在注释里？扫描逻辑不该算它");
        }
    }

    /// 🔴 **源级守卫**：`normalize_observed_exit_code` 必须**恰好被调用一次**，且**不许传字面量**。
    ///
    /// 为什么需要它（而单测不够）：这个调用点在**可移植代码**（`exec.rs`）里，而它在 macOS/Linux 上
    /// 的实现是**恒等**——也就是说这里删掉那一行调用、或者把 `we_terminated` 写死成 `false`，
    /// **本仓库现有 CI 全绿**，只有 Windows 会退回"伪造退出码"的老形态。这与 §110 那条纪律是
    /// 同一个形状（扫源码约束写法），盲点同样在下面。
    ///
    /// ⚠️ 规则刻意**只禁字面量、不钉变量名**：未来重命名那个局部变量不该把这条守卫弄红
    /// （把守卫弄烦了，下一个人就会删掉它），而"传 `false`/`true` 进去"正是要拦的形态。
    ///
    /// 盲点（同 `every_limit_flags_assignment_uses_the_verified_constant`）：只看这一行、
    /// 跳过整行注释、别名/宏包装抓不到、字符串字面量里的同名文本抓不到。
    #[test]
    fn the_normalization_call_site_is_present_and_not_hardcoded() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/hooks/exec.rs");
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("读不到 {}: {e}", path.display()));
        // 抽取自检：先证明这个文件是我以为的那个（否则"扫不到"和"扫错文件"同形）。
        assert!(
            text.contains("StepResult") && text.contains("timed_out"),
            "{} 看起来不是 `exec.rs`（没扫到已知存在的标识），本次不产生任何结论",
            path.display()
        );

        let calls: Vec<(usize, String)> = text
            .lines()
            .enumerate()
            .filter(|(_, l)| !l.trim_start().starts_with("//"))
            .filter(|(_, l)| l.contains("normalize_observed_exit_code("))
            .map(|(i, l)| (i + 1, l.trim().to_string()))
            .collect();

        assert_eq!(
            calls.len(),
            1,
            "期望恰好一处调用 `normalize_observed_exit_code(`（`exec.rs` 构造 `StepResult` 那里）。\
             实际 {} 处：{calls:#?}\n⇒ 少了：Windows 会退回「把自己写进去的终止码当成脚本退出码上报」\
             （而 macOS/Linux 全绿，因为那边是恒等实现）；多了：确认那几处都该被规范化。",
            calls.len()
        );
        let (line_no, line) = &calls[0];
        for literal in ["false", "true"] {
            assert!(
                !line.contains(literal),
                "exec.rs:{line_no} 把 `{literal}` 直接传给了规范化调用——\
                 判据的一半正是「这一步确实是我们叫停的」，写死会让真实退出码被误藏或漏藏:\n  {line}"
            );
        }
    }

    /// 递归收集 `*.rs` 里含 `needle` 的**非整行注释**。抽出来只为让上面那条测试读起来是一条判据。
    fn collect_lines_containing(
        dir: &std::path::Path,
        needle: &str,
        files_scanned: &mut usize,
        out: &mut Vec<(String, usize, String)>,
    ) {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(_) => return,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_lines_containing(&path, needle, files_scanned, out);
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            *files_scanned += 1;
            for (idx, line) in text.lines().enumerate() {
                if line.trim_start().starts_with("//") {
                    continue;
                }
                if line.contains(needle) {
                    out.push((
                        path.file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("<unknown>")
                            .to_string(),
                        idx + 1,
                        line.to_string(),
                    ));
                }
            }
        }
    }

    /// 硬编码的 flag 必须与 `windows_sys` 逐项相等。
    ///
    /// 抄错一个位的后果**不响**：`SetInformationJobObject` 会接受一个"少了一位"或"错了一位"的
    /// 组合——最坏的情况是把 breakaway 打开（那正是本模块存在的理由），而现象只是"某些情况下
    /// 后代没被回收"。
    #[cfg(windows)]
    #[test]
    fn the_hardcoded_job_object_flags_match_windows_sys() {
        use windows_sys::Win32::System::JobObjects as j;

        assert_eq!(
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, j::JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            "KILL_ON_JOB_CLOSE"
        );
        assert_eq!(
            JOB_OBJECT_LIMIT_BREAKAWAY_OK, j::JOB_OBJECT_LIMIT_BREAKAWAY_OK,
            "BREAKAWAY_OK（这个抄错成别的位 ⇒ 要么白开一个出口、要么该拦的没拦）"
        );
        assert_eq!(
            JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK, j::JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
            "SILENT_BREAKAWAY_OK"
        );
        assert_eq!(HOOK_JOB_LIMIT_FLAGS, j::JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE);
    }
}
