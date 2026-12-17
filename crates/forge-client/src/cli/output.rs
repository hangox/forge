//! CLI 输出路由：human / machine（`--output json|ndjson`）。
//!
//! 设计意图（05-CLI与IDE协议.md §四「NDJSON 输出纯净性」）：machine 模式的 stdout **只能**
//! 出现协议 JSON 行，人类可读输出一律让出 stdout——进度/结果被对应的协议事件替代，诊断走
//! stderr（stderr 在 machine 模式是允许的诊断通道，插件只读 stdout）。
//!
//! 因此整个 run 路径的 stdout 写入收敛到 [`Emitter`] 两个方法：
//! - [`Emitter::human_stdout`] —— human 模式写一行到 stdout（写失败静默丢弃，不 panic，
//!   见该方法文档注释），machine 模式丢弃；
//! - [`Emitter::event`] —— human 模式 no-op，machine 模式写一行协议 JSON。
//!
//! stderr 的 `eprintln!` 两种模式都不变（本就允许）。

use std::fmt::Display;

use crate::ide::events::IdeEvent;
use crate::ide::emit;

/// 进程生命周期内 `Emitter::event` 写 stdout 失败的累计次数——给"stderr 只打一次"的提示
/// 提供计数依据（失败计数本身也是 S0 要求的一部分：静默的反面不只是"响一次"，是"响一次
/// 且数得清响了几次"）。
static EVENT_WRITE_FAILURES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 同上，`Emitter::human_stdout` 专用——两个计数器分开，不共用一个：这两条是不同的写入
/// 通道（分别对应 machine/human 两种模式各自的主要输出路径），各自"首次失败"是独立事件，
/// 合用一个计数器会让"human 模式已经报过一次了"错误地压掉"machine 模式这是第一次报"。
static HUMAN_STDOUT_OTHER_FAILURES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `--output` 的取值。缺省（None）= human 模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum OutputFormat {
    /// 单个 JSON 文档（capabilities / inspect / jobs / cancel / report）。
    Json,
    /// 一行一个协议事件（run / attach / logs / pull）。
    Ndjson,
}

/// 输出路由器。`Copy`，异步调用链里按值传递即可。
#[derive(Debug, Clone, Copy)]
pub struct Emitter {
    format: Option<OutputFormat>,
}

impl Emitter {
    pub fn human() -> Self {
        Self { format: None }
    }

    pub fn machine(format: OutputFormat) -> Self {
        Self { format: Some(format) }
    }

    pub fn is_machine(&self) -> bool {
        self.format.is_some()
    }

    /// 当前输出格式；human 模式为 `None`。供 run 路径把格式透传给内部调用的 pull 等子命令。
    pub fn format(&self) -> Option<OutputFormat> {
        self.format
    }

    /// 人类可读的 stdout 行（进度/结果）。human 模式原样打印；machine 模式丢弃——
    /// 这些信息由协议事件承载，混进 stdout 就是协议破坏。
    ///
    /// 🔴 2026-09-09 F3（真机实测追出的问题）：`println!` 在 stdout 已经断开时不是"写失败
    /// 返回一个 `Result`"，是**直接 panic**——std 内部对 `println!`/`print!` 的写失败做了
    /// `.expect()`（见 `library/std/src/io/stdio.rs` 里 print 宏的实现）。真机复现：关闭
    /// PTY 之后触发取消清理路径，`hooks::exec` 的取消分支先调 `on_log`（这里）打一行
    /// "被取消，已终止"，`println!` 当场 panic，整个进程直接以 101 退出——**永远走不到
    /// 后面 `cancel_process_group` 那一步**，子进程组变成孤儿。不是没装信号处理器的问题，
    /// 是清理代码本身在半路崩溃了。
    ///
    /// 🔴 2026-09-09 复核（A2）指出上一版的修法收得太宽——当时不管什么原因写失败一律
    /// `let _` 完全静默，**这正是本仓库存在的理由要消灭的那种失败**：实测（带正对照）
    /// `forge run … > log.txt` 在磁盘满时 `echo` 会报错退出 1，而当时的 `forge` 退出码 0、
    /// stderr 空、日志静默截断——错了但什么都不响。修法按错误类型分流：
    /// - `BrokenPipe`（管道另一端已经关闭，比如 `forge jobs | head`）——这才是原来那次
    ///   真机复现真正要解决的情况，**保持静默**：没有任何人能看到"这行写失败了"这句话
    ///   本身，往 stderr 打印同样可能撞上同一个已经消失的终端（真实 PTY 关闭通常同时
    ///   带走 stdout 和 stderr），硬要"响"只是在一个没有听众的地方制造第二次可能的
    ///   panic；下游进程关闭管道退出通常也自带非零退出码，不靠这里的提示去发现。
    /// - **其它任何原因**——**必须响**：往 stderr 报一次（进程生命周期内首次失败才报，
    ///   后续只计数，跟 [`Emitter::event`] 同一套节流逻辑）。2026-09-09 复核补充了一份
    ///   从 Rust std 源码核实过的更精确 errno 映射（`std/sys/io/error/unix.rs`），列在
    ///   这里备查：`EPIPE→BrokenPipe`（上面那条，唯一可以静默的）、`ENOSPC→
    ///   StorageFull`、`EDQUOT→QuotaExceeded`、`EFBIG→FileTooLarge`、`EIO`/`ENXIO`
    ///   等映射到别的具体 `ErrorKind`、未知 errno 落到 `ErrorKind::Other`——**这里的
    ///   实现是单一的二分（`!= BrokenPipe` 就报），不是为每一类分别写一支 `match`**，
    ///   天然覆盖这份清单里除 `BrokenPipe` 以外的全部条目，包括"未知 errno"（保守报告，
    ///   不默认当成安全）。⚠️ **不用 `eprintln!`**——它跟 `println!` 是同一族宏，内部对
    ///   写失败同样会 `.expect()` panic；这里已经在处理"输出侧不稳定"这件事本身，不能
    ///   因为报告失败这一步本身又失败就制造第二次 panic，改用 `writeln!` + `let _`
    ///   （尽力而为，这一层不递归、不再次分流处理）。
    ///
    /// 核心分流逻辑抽成 [`write_human_line_with`]（纯函数，接受任意 `Write`），不直接
    /// 在这里操作真实 `std::io::stdout()`/`stderr()`——磁盘满/权限问题这类错误没有
    /// 便宜、可靠、跨平台的办法在测试里用真实文件系统复现，用假的 `Write` 实现精确
    /// 注入每一种 `io::ErrorKind` 才测得到、测得稳。
    pub fn human_stdout(&self, line: impl Display) {
        if !self.is_machine() {
            let stdout = std::io::stdout();
            let stderr = std::io::stderr();
            write_human_line_with(stdout.lock(), stderr.lock(), &line.to_string(), &HUMAN_STDOUT_OTHER_FAILURES);
        }
    }

    /// 协议事件。machine 模式写一行 JSON 到 stdout 并 flush；human 模式 stdout no-op
    /// ——但两种模式都先落本机历史文件（SPEC S2：sink 写在 is_machine 判断**之前**，
    /// human 模式的构建也要进 UI 的历史列表，这正是本功能存在的理由之一）。
    ///
    /// 写失败（下游插件关闭管道）不 panic、不改变构建退出码——退出码只由构建结果决定，
    /// stdout 断了只是"没人看了"，不该反过来终止一次已完成的构建。
    ///
    /// 【2026-09-02 S0，§67】"不改变退出码"不等于"静默吞掉"——原来这里的 `let _ =`
    /// 把写失败完全吞掉，丢一条事件时下游只会看到某个阶段凭空消失并归因到网络/runner，
    /// 没有任何信号说明是本进程输出侧的问题。现在：失败计数（进程生命周期累计）+ **首次**
    /// 失败往 stderr 打一次原因（stderr 是两种模式都允许的诊断通道，不污染 stdout 纯净性）。
    /// 参照 `capabilities.rs` 握手失败的处理语义（"不静默"），但**不照搬**它转
    /// `ExitCode::Infra` 的做法——event() 在事件流中间，这里的那条注释（退出码只由构建
    /// 结果决定）仍然成立。
    pub fn event(&self, ev: &IdeEvent) {
        // 本机历史落盘（SPEC S2）：在 is_machine 判断之前——human 模式也落盘。
        // sink 未初始化（没走 run/attach）时是 no-op。文件写失败在 sink 内部
        // 计数+提示，不影响这里。
        if let Some(sink) = crate::ide::file_sink::event_file_sink() {
            sink.write(ev);
        }
        if !self.is_machine() {
            return;
        }
        // 测试钩子：machine 模式的事件序列是 attach 等流式命令的验收对象（transport 唯一、
        // seq 严格递增），但真实输出写到 stdout，单测捕获不到——这里在测试构建里额外把事件
        // 副本记进 thread-local sink。🔴 必须留在 is_machine 判断**之后**：human 模式的
        // event 是 no-op，不能进 test sink（`human_mode_event_does_not_enter_test_sink`
        // 把这条约定钉死——record 挪到判断之前那条测试会红）。
        #[cfg(test)]
        test_events::record(ev);
        let stdout = std::io::stdout();
        let mut lock = stdout.lock();
        if let Err(err) = emit::write_event(&mut lock, ev) {
            let count = EVENT_WRITE_FAILURES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if count == 1 {
                eprintln!("⚠ 协议事件写入 stdout 失败（不影响构建退出码；这是首次失败，后续不再提示）: {err}");
            }
        }
    }

    /// 单文档 JSON（inspect/jobs/cancel/report 这类 `--output json` 命令）。human 模式 no-op；
    /// machine 模式把任意可序列化值写成一行 JSON 到 stdout 并 flush。
    ///
    /// 与 [`Emitter::event`] 的区别只在 payload 类型：event 是 15 类协议事件的联合，这里是
    /// 命令各自的单文档结果（BuildSnapshot / 构建列表 / 取消结果 / 报告 id）。同一个 stdout
    /// 纯净性约定同样适用。
    ///
    /// 【2026-09-02 S0，§67】返回 `io::Result` 让调用方承接失败——json() 的调用点全部在
    /// **命令末尾**（这是它与 event() 的结构性区别：event 在事件流中间，退出码已被上下文
    /// 锁定；json 是"这次命令的最终结果"本身，写丢了消费方拿到一个空的成功，比丢一条中间
    /// 事件严重）。写失败时调用方应按基础设施失败报 `ExitCode::Infra`（参照
    /// `capabilities.rs` 握手失败的处理——stdout 写坏了没有退路）。
    pub fn json<T: serde::Serialize>(&self, value: &T) -> std::io::Result<()> {
        if !self.is_machine() {
            return Ok(());
        }
        let stdout = std::io::stdout();
        let mut lock = stdout.lock();
        emit::write_json_line(&mut lock, value)
    }
}

/// 本地观察台专属事件只进 file sink，禁止走 `Emitter::event`，避免污染 machine stdout。
/// 这条通道与 machine protocol 刻意分离：旧 AS 插件对未知事件是 fail-closed。
pub(crate) fn emit_local(ev: &IdeEvent) {
    if let Some(sink) = crate::ide::file_sink::event_file_sink() {
        sink.write(ev);
    }
}

/// [`Emitter::human_stdout`] 的核心分流逻辑，抽成自由函数、接受任意 `Write` 而不是
/// 写死 `std::io::Stdout`——这样测试可以喂一个总是返回指定 `io::ErrorKind` 的假
/// writer，精确验证每一类错误的处理分支，不需要真的构造一块满盘或只读文件系统
/// （那类条件在测试环境里既不便宜也不跨平台可靠）。
///
/// `failure_count`：调用方传入自己的计数器（`human_stdout` 传的是
/// `HUMAN_STDOUT_OTHER_FAILURES`）——只在**非** `BrokenPipe` 的失败上递增，`BrokenPipe`
/// 完全不计数（它是预期状态，不是"这个进程输出侧不稳定"的信号）。
fn write_human_line_with(mut out: impl std::io::Write, mut err_out: impl std::io::Write, line: &str, failure_count: &std::sync::atomic::AtomicU64) {
    if let Err(err) = writeln!(out, "{line}")
        && err.kind() != std::io::ErrorKind::BrokenPipe
    {
        let count = failure_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if count == 1 {
            // 不用 eprintln!：它跟 println! 同族，写失败会 panic——这里已经在处理
            // "写失败了"这件事本身，报告这一步不能再制造第二次 panic，`let _` 尽力
            // 而为，不递归、不再分流处理这次报告自己会不会失败。
            let _ = writeln!(err_out, "⚠ 写 stdout 失败（不是管道关闭这类预期情况，可能是磁盘满/权限问题；这是首次失败，后续不再提示）: {err}");
        }
    }
}

/// 测试专用的事件捕获 sink：`Emitter::event` 在 machine 模式下把事件副本记进 thread-local 缓冲，
/// 让单测能断言完整事件序列（transport 唯一、seq 严格递增），而不依赖抓真实 stdout。只存在于
/// 测试构建；生产 `Emitter::event` 不调用 `record`（被 `#[cfg(test)]` 排除）。
#[cfg(test)]
pub(crate) mod test_events {
    use std::cell::RefCell;

    use crate::ide::events::IdeEvent;

    thread_local! {
        static SINK: RefCell<Vec<IdeEvent>> = const { RefCell::new(Vec::new()) };
    }

    /// 开启捕获前清空残留（同一测试线程可能被复用）。测试在跑 `resume` 之前调用。
    pub(crate) fn enable() {
        SINK.with(|s| s.borrow_mut().clear());
    }

    pub(crate) fn record(ev: &IdeEvent) {
        SINK.with(|s| s.borrow_mut().push(ev.clone()));
    }

    pub(crate) fn take() -> Vec<IdeEvent> {
        SINK.with(|s| s.borrow_mut().drain(..).collect())
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ide::events::{CompletedEvent, TerminalJobStatus};

    // ============ write_human_line_with（A2：按错误类型分流）============

    /// 每次 `write` 都失败、固定返回给定 `ErrorKind` 的假 writer——用来精确注入
    /// "磁盘满"/"权限问题"/"管道已关闭"这类真实测试环境里不便宜、不跨平台可靠去
    /// 真实构造的错误条件。
    struct AlwaysFails(std::io::ErrorKind);
    impl std::io::Write for AlwaysFails {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from(self.0))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// 收集写入内容的假 writer，`Clone` 只是共享同一块底层 buffer（`Arc<Mutex<..>>`）
    /// ——`write_human_line_with` 按值拿走 writer，调用完之后还需要能检查"到底写了
    /// 什么"，所以调用前 `.clone()` 一份留在测试里查。
    #[derive(Clone, Default)]
    struct CollectingWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl CollectingWriter {
        fn contents(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }
    impl std::io::Write for CollectingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A2 反证①：`BrokenPipe`（管道另一端已关闭，比如 `forge jobs | head`）必须静默——
    /// 不写 stderr、不 panic、不计数。这是这次改动本身要保留的原有行为，不是新增的。
    #[test]
    fn write_human_line_with_broken_pipe时静默_不写stderr不计数() {
        let counter = std::sync::atomic::AtomicU64::new(0);
        let stderr = CollectingWriter::default();
        write_human_line_with(AlwaysFails(std::io::ErrorKind::BrokenPipe), stderr.clone(), "一行输出", &counter);
        assert_eq!(stderr.contents(), "", "BrokenPipe 必须完全静默，stderr 不该有任何内容");
        assert_eq!(counter.load(std::sync::atomic::Ordering::Relaxed), 0, "BrokenPipe 不计入失败计数");
    }

    /// A2 反证②：磁盘满（`StorageFull`）必须响——stderr 有可见报错，且报错里带上原始
    /// 错误信息，不是一句笼统的"失败了"。这是本条复核裁定要收窄回来的那一半。
    #[test]
    fn write_human_line_with_storage_full时往stderr报一次() {
        let counter = std::sync::atomic::AtomicU64::new(0);
        let stderr = CollectingWriter::default();
        write_human_line_with(AlwaysFails(std::io::ErrorKind::StorageFull), stderr.clone(), "一行输出", &counter);
        let content = stderr.contents();
        assert!(!content.is_empty(), "磁盘满必须往 stderr 报一次，不能静默——这正是本仓库要消灭的『错了但什么都不响』");
        assert_eq!(counter.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    /// 同上，换成"只读目标"（`PermissionDenied`）——团队要求明确点了这个错误类型。
    #[test]
    fn write_human_line_with_permission_denied时往stderr报一次() {
        let counter = std::sync::atomic::AtomicU64::new(0);
        let stderr = CollectingWriter::default();
        write_human_line_with(AlwaysFails(std::io::ErrorKind::PermissionDenied), stderr.clone(), "一行输出", &counter);
        assert!(!stderr.contents().is_empty(), "权限问题必须往 stderr 报一次");
        assert_eq!(counter.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    /// 2026-09-09 复核补充（fix2-reviewer 从 Rust std 源码核实的更精确 errno 映射，
    /// `std/sys/io/error/unix.rs`）：`EDQUOT → QuotaExceeded`、`EFBIG → FileTooLarge`
    /// 都必须报，不只是 `StorageFull`/`PermissionDenied` 这两个我最初举的例子——这里的
    /// 实现是单一的二分（`== BrokenPipe` 才静默，其它一律报），天然覆盖这份更精确的
    /// 清单，不需要为每个 errno 单独写一支 `match` 分支；这两条测试是把清单里明确点名
    /// 的类型补进覆盖范围，不是修复代码。
    #[test]
    fn write_human_line_with_quota_exceeded与file_too_large都往stderr报一次() {
        for kind in [std::io::ErrorKind::QuotaExceeded, std::io::ErrorKind::FileTooLarge] {
            let counter = std::sync::atomic::AtomicU64::new(0);
            let stderr = CollectingWriter::default();
            write_human_line_with(AlwaysFails(kind), stderr.clone(), "一行输出", &counter);
            assert!(!stderr.contents().is_empty(), "{kind:?} 必须往 stderr 报一次");
            assert_eq!(counter.load(std::sync::atomic::Ordering::Relaxed), 1);
        }
    }

    /// 同一份清单里"未知 errno"那一档——`ErrorKind::Other`（映射不到任何具体分类的
    /// 错误）也必须保守报告，不能因为"不认识"就当成可以静默的类型。
    #[test]
    fn write_human_line_with_未知错误类型也保守报告() {
        let counter = std::sync::atomic::AtomicU64::new(0);
        let stderr = CollectingWriter::default();
        write_human_line_with(AlwaysFails(std::io::ErrorKind::Other), stderr.clone(), "一行输出", &counter);
        assert!(!stderr.contents().is_empty(), "未知/未分类的错误必须保守地报出来，不能默认当成安全可以静默的类型");
        assert_eq!(counter.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    /// 节流：同一个计数器连续两次非 BrokenPipe 失败，stderr 只应该被写入一次——跟
    /// `Emitter::event` 的"首次失败才提示，后续只计数"是同一套节流逻辑，不是每行
    /// 输出失败都刷一遍屏。
    #[test]
    fn write_human_line_with_连续失败只在首次写stderr_后续只计数() {
        let counter = std::sync::atomic::AtomicU64::new(0);
        let stderr = CollectingWriter::default();
        write_human_line_with(AlwaysFails(std::io::ErrorKind::StorageFull), stderr.clone(), "第一行", &counter);
        let after_first = stderr.contents();
        write_human_line_with(AlwaysFails(std::io::ErrorKind::StorageFull), stderr.clone(), "第二行", &counter);
        let after_second = stderr.contents();
        assert_eq!(after_first, after_second, "第二次失败不该再往 stderr 追加内容——只有首次失败才报告");
        assert_eq!(counter.load(std::sync::atomic::Ordering::Relaxed), 2, "计数必须继续累加，只是不再重复提示");
    }

    /// 反证：即使 stderr 自己也写不出去（模拟"stdout/stderr 一起断开"这种真实场景，
    /// 比如 PTY 整个关闭），这个函数也绝不能 panic——`let _` 吞掉报告本身的失败。
    #[test]
    fn write_human_line_with_stdout和stderr都写不出去也不panic() {
        let counter = std::sync::atomic::AtomicU64::new(0);
        // 用 catch_unwind 确认真的不会 panic，而不是"我读代码觉得不会"。
        let result = std::panic::catch_unwind(|| {
            write_human_line_with(AlwaysFails(std::io::ErrorKind::StorageFull), AlwaysFails(std::io::ErrorKind::BrokenPipe), "一行输出", &counter);
        });
        assert!(result.is_ok(), "stdout 和 stderr 都写不出去时，绝不能 panic");
    }

    #[test]
    fn human_emitter_is_not_machine() {
        assert!(!Emitter::human().is_machine());
        assert!(Emitter::machine(OutputFormat::Ndjson).is_machine());
        assert!(Emitter::machine(OutputFormat::Json).is_machine());
    }

    /// 钉死测试钩子的位置约定（SPEC S2）：`test_events::record` 必须留在 is_machine 判断
    /// **之后**——human 模式的 event 是 no-op，不能进 test sink。record 若被顺手挪到判断
    /// 之前，这条测试会红（§㊸：断言要有区分力，先让它对错误形态红一次再信它绿）。
    #[test]
    fn human_mode_event_does_not_enter_test_sink() {
        test_events::enable();
        let ev = &IdeEvent::Completed(CompletedEvent {
            job_id: None,
            job_status: TerminalJobStatus::Succeeded,
            exit_code: 0,
            duration_ms: 0,
        });
        Emitter::human().event(ev);
        assert!(
            test_events::take().is_empty(),
            "human 模式的 event 是 no-op，不能进 test sink"
        );
        // 对照组：machine 模式必须进 sink（否则这条测试对"两边都不进"的坏实现也是绿的）。
        Emitter::machine(OutputFormat::Ndjson).event(ev);
        assert_eq!(test_events::take().len(), 1, "machine 模式的 event 必须进 test sink");
    }

    /// 反证 stdout 纯净性的核心约定：machine 模式 `event()` 必须写 stdout（这里注入不了
    /// 真实 stdout，断言的是"human 模式 event 是 no-op、machine 模式 human_stdout 是 no-op"
    /// 这两个方向性约定）。真实 stdout 纯净性由 `tests/machine_output.rs` 子进程级验证。
    #[test]
    fn local_sync_progress_is_written_to_file_sink_but_not_machine_stdout() {
        test_events::enable();
        let base = crate::ide::file_sink::test_support::temp_base("sync-progress-output");
        let _guard = crate::ide::file_sink::test_support::init_job_in(&base, "sess_test", "job_x");
        crate::cli::output::emit_local(&IdeEvent::SyncProgress(crate::ide::events::SyncProgressEvent {
            job_id: "job_x".into(),
            phase: "transferring".into(),
            mode: None,
            bytes_sent: 1024,
            bytes_total: 2048,
            elapsed_ms: 1000,
            throughput_bytes_per_second: 1024.0,
            eta_ms: None,
        }));
        let raw = std::fs::read_to_string(base.join("job_x/events.ndjson")).expect("本地 sink 应写出事件文件");
        assert!(raw.contains("\"event\":\"sync_progress\""), "file sink 必须包含 sync_progress；原始内容: {raw}");
        assert!(test_events::take().is_empty(), "本地观察台事件不得进入 machine stdout 测试通道");
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn mode_routing_is_directional() {
        let ev = &IdeEvent::Completed(CompletedEvent {
            job_id: None,
            job_status: TerminalJobStatus::Succeeded,
            exit_code: 0,
            duration_ms: 0,
        });
        // 这些调用要么 no-op 要么写真实 stdout；能跑到这里不 panic 即通过。
        Emitter::human().event(ev);
        Emitter::machine(OutputFormat::Ndjson).human_stdout("不会出现在 stdout");
    }
}
