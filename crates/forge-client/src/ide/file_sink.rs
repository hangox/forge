//! 本机构建历史落盘（SPEC-local-ui.md S1~S6）——事件信封 + 构建日志镜像 + meta.json。
//!
//! **意图**：`forge run` / `forge attach` 期间产生的一切协议事件与构建日志，除了现有出口
//! （stdout / `.forge/logs/`）之外，再落一份到 `~/.forge/history/<jobId>/`，让本机 UI
//! （daemon 内嵌的 axum server）有东西可读。「卡在哪」「产物在哪」只有本地知道——manager
//! 管理页永远答不了，这就是这份落盘存在的理由。
//!
//! **为什么是全局 `OnceLock` 而不是 `Emitter` 的成员字段**（🔴 结构约束，不是实现偏好）：
//! `Emitter` 是 `#[derive(Debug, Clone, Copy)]`、全仓 94 处按值传递——加一个非 `Copy` 的
//! 成员字段会连锁破坏所有传递点。所以 sink 是进程级单例，`Emitter::event` 顺手调
//! `event_file_sink()`。模式照搬 `clientlog.rs:60` 的 `static SESSION: OnceLock<Mutex<Session>>`。
//!
//! **为什么包信封而不给事件加字段**：AS 插件的 `ForgeCliSchemaValidator` 加载的是**打包进
//! 插件的那份** `ide-protocol/schema/ideEvent.json`（17 处 `additionalProperties:false`，
//! fail-closed）——给 `IdeEvent` 加字段会让未升级的插件判协议破坏、终止解析。信封在外层，
//! 根本不进它的校验范围。判据全文见 `ide/mod.rs` 模块注释。
//!
//! ```json
//! {"localSeq":17,"recvAtMs":1788000000000,"invocationId":"sess_1788_12345","event":{…原样 IdeEvent…}}
//! ```
//!
//! `localSeq` 是文件内单调的 0 起行号（init 时数一遍已有行数接着数）——同一 jobId 被
//! 多个进程**先后**追加（`forge run` 一段、后来 `forge attach` 又一段，SPEC S5）时全文件
//! 唯一。⚠️ 实际保证的语义比「全局唯一」弱，如实写清（reviewer m1）：**并发**追加（同 job
//! 双进程同时跑）时各进程的 init 行数快照可能相同，localSeq 可能重号——保证的是「单写入方
//! 下唯一 + 全文件单调」。build.log 那一路的并发已由 flock 判重收敛为单写入方（见
//! `append_build_log`）；events.ndjson 的并发追加仍可能重号，SSE 续传在那种场景下的序号
//! 不保证精确，页面靠 recvAtMs/事件内容兜底。
//!
//! ## 🔴 失败纪律（SPEC S1）
//!
//! `write()` / `append_build_log()` 内部**禁止 `let _ =` 丢弃写结果**：序列化失败与 I/O
//! 失败都要计数（`fail_count`），**首次**失败往 stderr 打一次（不是每行都打——磁盘满时
//! 每行打一条会把 stderr 也灌满），并置 `meta.truncated`。**写失败绝不能影响构建**
//! （磁盘满、权限、只读 HOME 都是合法环境，写失败不改变任何退出码）。
//!
//! ## 🔴 不要加 `catch_unwind`
//!
//! 已核实无 panic 路径：`events.rs` 全 `#[derive(Serialize)]` 零手写 impl；唯一 f64 字段
//! `throughput_bytes_per_second` 在 `run.rs` 已显式守卫除零；serde_json 遇 NaN 返回 `Ok`
//! 写成 `null`。防一个不存在的 panic，代价是把真 bug 一起吞掉（§68：正确的问题是
//! 「崩 vs 静默」，不是「崩 vs 不崩」）。
//!
//! ## 目录与生命周期（SPEC S5/S6）
//!
//! ```text
//! ~/.forge/history/
//!   pending/<runId>/   ← jobId 出现前（forge run 提交前），runId = clientlog invocation id
//!   <jobId>/           ← job_submitted 后 promote（rename）而来；attach 直接打开这里追加
//! 每个目录三件套：events.ndjson（信封事件）/ build.log（原始 ANSI 日志镜像）/ meta.json
//! ```
//!
//! meta.json **原子写**（tmp + rename）且只在内容真的变化时重写（log 事件一行一条、不改
//! meta——不能每行都写一次盘）。清理策略「最近 50 条 / 7 天」：超出**先删 `build.log`
//! 正文、保留 meta + events**——左栏历史不能凭空少一行（少一行和「没构建过」同形）。
//!
//! 🔴 **meta 里有两个字段不派生自事件**（`forgeArgv` / `invocationId`，2026-09-11 阶段 0.1
//! 新增，理由见 `JobMeta` 与其字段注释）：它们由 [`init_pending`] 的 [`Invocation`] 参数
//! 写入，**先写者胜**（`forge attach` 不能覆盖）。这是这条"全部派生自事件"的纪律**唯一**
//! 的例外，加字段前先看一眼那两个注释里写的原因。

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use super::events::{IdeEvent, JobStatus, TerminalJobStatus};

const EVENTS_FILE: &str = "events.ndjson";
const BUILD_LOG_FILE: &str = "build.log";
/// 镜像判重用的**专用锁文件**（job 目录内，与 `build.log` 并列）。
/// 🔴 **锁必须锁在它自己身上，不能锁 `build.log`**——理由见 `append_build_log_locked` 开头。
/// 内容永远是空的，只作为 `LockFileEx` / `flock` 的目标存在；不进 `usage` 统计、不参与清理判据。
const BUILD_LOG_LOCK_FILE: &str = "build.log.lock";
const META_FILE: &str = "meta.json";
/// 这次同步的改动摘要（`sync/manifest.rs::summarize` 产出，界面「同步文件」面板的数据源）。
/// **UI 侧读同一个常量**（`ui/mod.rs` 从 here 引），避免两处各写一遍字符串。
pub const SYNC_FILES_FILE: &str = "sync-files.json";

/// 单条 `events.ndjson` 上界。超限即截断（后续行丢弃）并置 `truncated`。
/// 20 MiB ≈ 数万条事件；真实构建的量级远够，上限防的是失控循环刷事件。
const EVENTS_FILE_LIMIT_BYTES: u64 = 20 * 1024 * 1024;
/// 单条 `build.log` 上界。50 MiB ≈ 一个超长全量构建的输出体量。
const BUILD_LOG_LIMIT_BYTES: u64 = 50 * 1024 * 1024;
/// `history/` 总量上界——超限时清理（见 [`cleanup_history`]）。
const HISTORY_TOTAL_LIMIT_BYTES: u64 = 1024 * 1024 * 1024;
/// 清理策略：保留最近 50 条 job 目录（超出先删 `build.log` 正文、保留 meta + events）。
const KEEP_RECENT_JOBS: usize = 50;
/// 清理策略：7 天前的 job 目录同样只删正文。
const KEEP_DAYS: u64 = 7;

static EVENT_SINK: OnceLock<EventFileSink> = OnceLock::new();

/// 进程级事件 sink；`Emitter::event` 每发一条事件顺手写文件。未初始化（没走 run/attach
/// 路径、或初始化失败）返回 `None`——不落盘是合法状态，不影响任何命令本身。
///
/// 测试注记：`#[cfg(test)]` 下线程本地的 override 优先——sink 的测试（含跨模块的镜像
/// 接线测试）通过 `test_support::install` 装一个**本线程私有**的 sink 实例（临时目录），
/// 其他测试线程完全看不到它，从根上消掉「全局单例 + 并行测试」的串扰（tokio::test 默认
/// current_thread 调度器，一个异步测试的全部 await 都在同一线程上，线程本地恰好覆盖）。
/// ⚠️ 那份线程私有实例**由生产的 [`init_with_base`] 自己发布**（见 [`sink_slot`]）——
/// 测试基建不再自己复制一份初始化逻辑，否则生产那份怎么改都测不到。
pub(crate) fn event_file_sink() -> Option<&'static EventFileSink> {
    #[cfg(test)]
    if let Some(sink) = test_override_current_thread() {
        return Some(sink);
    }
    EVENT_SINK.get()
}

#[cfg(test)]
fn test_override_current_thread() -> Option<&'static EventFileSink> {
    TEST_OVERRIDE.with(|c| *c.borrow())
}

#[cfg(test)]
thread_local! {
    static TEST_OVERRIDE: std::cell::RefCell<Option<&'static EventFileSink>> =
        const { std::cell::RefCell::new(None) };
}

fn placeholder_sink() -> EventFileSink {
    EventFileSink {
        inner: Mutex::new(SinkState::placeholder()),
        seq: AtomicU64::new(0),
        fail_count: AtomicU64::new(0),
    }
}

/// sink 实例挂到哪儿：生产 = 进程级单例；测试 = 本线程私有的一份（见 [`test_support`]）。
///
/// 【为什么需要这个分支，而不是让测试自己复制初始化逻辑】2026-09-11 之前，`test_support`
/// 把 [`init_with_base`] 整份抄了一遍（自己建 SinkState、自己读回旧 meta、自己发到线程本地），
/// 于是**生产那份逻辑零覆盖**——reviewer 实测：把生产里「先写者胜」那个判断改成 `if false`，
/// file_sink 的 18 条用例照样全绿。现在测试基建直接调生产函数，两边**唯一**的差异就是
/// 「发到哪个 sink」，而这个差异被显式写在这里。同一个 mutation 现在会让 3 条用例红
/// （`invocation_fields…` / `second_init…` / `attach_appending…`，本机实测）。
#[cfg(test)]
fn sink_slot() -> &'static EventFileSink {
    if let Some(slot) = test_support::local_slot() {
        let leaked: &'static EventFileSink = Box::leak(Box::new(placeholder_sink()));
        slot.set(leaked);
        return leaked;
    }
    EVENT_SINK.get_or_init(placeholder_sink)
}

#[cfg(not(test))]
fn sink_slot() -> &'static EventFileSink {
    EVENT_SINK.get_or_init(placeholder_sink)
}

/// 把一次初始化好的状态发布出去（生产与测试共用；差异只在 [`sink_slot`] 选哪个实例）。
fn publish_sink(state: SinkState) -> &'static EventFileSink {
    let sink = sink_slot();
    {
        let mut guard = sink.inner.lock().unwrap();
        *guard = state;
        sink.seq.store(0, Ordering::SeqCst);
        // m3（reviewer）：init 后立即落一次 meta——否则零事件的 pending 目录（init 后
        // 立刻崩，比如配置阶段就失败且没来得及发事件）连 meta.json 都没有，UI 扫描
        // 根本看不见它，「落了盘却列不出来等于没落」。
        guard.meta_dirty = true;
        sink.persist_meta(&mut guard);
    }
    sink
}

/// sink 是否已初始化——run 侧 promote 调用点的 gate（F3，qa 实测：init 失败时
/// init 与 promote 两个调用点各打一条 warning，同一根因产生两条告警，用户会以为
/// 发生了两个问题。SPEC 修订为「同一根因只告警一次」：init 已经响过，promote 侧
/// 降级为 tracing::debug）。测试注记：线程本地 override 优先，语义一致。
pub fn is_initialized() -> bool {
    event_file_sink().is_some()
}

/// `~/.forge/history/`——只算路径不做 IO（跟 `config::forge_home` 同一约定）。
fn history_base() -> Result<PathBuf> {
    Ok(crate::config::forge_home()?.join("history"))
}

/// 这次运行的 run id = clientlog 的 invocation id（`sess_<millis>_<pid>`）——每个进程全局
/// 唯一，天然可用作 pending 目录名；信封里的 `invocationId` 用同一个值，让 UI 能区分
/// 「这条事件是哪个进程写的」。clientlog 在 `main()` 最先初始化，正常一定有值；取不到时
/// 现造一个（同格式），不给落盘初始化制造失败路径。
pub fn current_run_id() -> String {
    crate::clientlog::current_invocation_id().unwrap_or_else(|| {
        let millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        format!("sess_{millis}_{}", std::process::id())
    })
}

/// init 时显式写入的、**非事件来源**的那两项 meta 数据（[`JobMeta::forge_argv`] /
/// [`JobMeta::invocation_id`]，例外与理由见那两个字段的注释）。
#[derive(Debug, Clone, Copy, Default)]
pub struct Invocation<'a> {
    /// 这次调用 `forge` 的完整参数（不含程序名）。
    pub forge_argv: &'a [String],
    /// 调用方预分配、经 `FORGE_INVOCATION_ID` 交给本进程的运行 id。
    pub invocation_id: Option<&'a str>,
}

impl<'a> Invocation<'a> {
    /// 不记录任何东西——`forge attach` 走这条：它续写的是**别人的**运行记录，不该把
    /// 自己的命令行写进去（`JobMeta::forge_argv` 的"先写者胜"另有兜底，但 attach 连
    /// "写"这个动作都不发起，语义更干净）。
    pub const fn none() -> Self {
        Self { forge_argv: &[], invocation_id: None }
    }
}

/// `forge run` 用：jobId 出现前先落 `~/.forge/history/pending/<runId>/`。
/// 初始化失败**不阻断构建**——落盘是可观测性设施（与 `clientlog::init` 的调用方约定
/// 一致），调用方对 `Err` 只记警告。
pub fn init_pending(run_id: &str, invocation: Invocation<'_>) -> Result<()> {
    let base = history_base()?;
    let limits = Limits::default();
    cleanup_history(&base, &limits);
    init_with_base(&base, run_id, None, limits, invocation)
}

/// `forge attach` 用：jobId 已知，直接打开（必要时创建）`~/.forge/history/<jobId>/` 追加。
/// 同一 jobId 的多次写入是**追加**不是冲突（SPEC S5）——append-only 汇聚，靠信封里的
/// `invocationId` 区分来源。⚠️ 它传 [`Invocation::none()`]：见该函数的注释。
pub fn init_for_job(job_id: &str) -> Result<()> {
    let base = history_base()?;
    let run_id = current_run_id();
    let limits = Limits::default();
    cleanup_history(&base, &limits);
    init_with_base(&base, &run_id, Some(job_id), limits, Invocation::none())
}

/// 拿到 jobId 后把 pending 目录原地改名成 `~/.forge/history/<jobId>/`。
///
/// 照搬 `clientlog::promote_to_job` 的同一前提：jobId 在 `submit_build` 成功前不存在，
/// 目标目录此刻必然不存在 ⇒ `rename` 原子改名即可，不影响已打开的 fd（继续写的是
/// 同一个 inode），一行不丢。防御分支：万一目标已存在（不该发生），退化为把 pending 的
/// 事件追加进已有目录后删掉 pending——append-only 语义不因防御路径而破坏。
///
/// 🔴 **改名/删除之前必须先把本进程在这个目录里的句柄全部关掉**（2026-09-16 修，见下面
/// 那段的实测机制）。POSIX 无此约束，所以这条在这台机器上从来没有现象。
pub fn promote_to_job(job_id: &str) -> Result<PathBuf> {
    let Some(sink) = event_file_sink() else {
        anyhow::bail!("历史 sink 尚未初始化（file_sink::init_pending 未被调用）");
    };
    let mut state = sink.inner.lock().unwrap();
    let target = state.base.join(job_id);
    if state.dir == target {
        return Ok(target);
    }

    // 🔴 **Windows：目录里只要有【任何一个被打开的文件句柄】，`MoveFileEx` / `remove_dir_all`
    //    对该目录就一律返回 `ERROR_ACCESS_DENIED(5)`。** 2026-09-16 用一个 std-only 的最小
    //    实验隔离出来的（`A` 不持句柄 ⇒ 改名成功；`B` 持 append 句柄 / `C` 持 create+write
    //    句柄 / `D` 持只读句柄 ⇒ 三种**全部** os error 5）——
    //    ⇒ 它与 Rust std 默认带的 `FILE_SHARE_DELETE` **无关**（那条管的是"这个文件自己能不能
    //    被删/改名"，不管"它所在的目录能不能改名"），与是读还是写也无关，**只看有没有开着的句柄**。
    //    为什么在 macOS/Linux 上从未暴露：POSIX 的 `rename` 不理会已打开的 fd（fd 跟 inode 走），
    //    所以这条约束**只**在 Windows 上发作，而它**每次 `forge run` 必中**——sink 在 promote
    //    之前一定已经开过 `events.ndjson`。
    //    ⇒ 动作前置：**先把本进程在这个目录里的句柄全部关掉，做完 rename / remove_dir_all
    //    再重开**（events 用 `open_events_handle()` 重开、**记账不重算**；`log_file` 与锁
    //    留 `None`，由下一条日志行惰性重建）。
    //    ⚠️ **不要因为"这里出现了一个没持锁的窗口"就把这三行删掉或改回持锁改名**——
    //    不关就必然失败；而那个窗口**结构上不可达**：目标目录名（jobId）在 rename 落地之前
    //    对任何其它进程都不存在，别的 `attach` 根本找不到这个目录，抢不走锁。
    state.events_file = None;
    state.log_file = None;
    state.log_lock_guard = None;

    // 🔴 **从这里到函数返回之间的【每一条】早返回路径，都必须先 `state.restore_events_handle()`。**
    //    不恢复的后果不是"少写一次"，而是**这次构建之后的所有事件都不再落盘**：
    //    `write()` 遇到 `events_file == None` 走的是 `note_failure` + **直接 return**，
    //    连 build.log 的进度行都不会有；而它的提示是**温的**（计数 + 只在第一次打印一行 ⚠）。
    //    ⇒ 2026-09-16 实测过这个退化的形状（reviewer 用超长 job_id 逼 `ENAMETOOLONG`）：
    //       只关不恢复：before=163 after=163（**完全停摆**）
    //       加了回滚三行：before=163 after=326（链路保住，事件继续写进 pending）
    //    两条早返回路径 = 防御分支的 append 失败、rename 失败。**新增任何一条都要一起改。**

    if target.exists() {
        // 防御分支（reviewer M1 指认实际可达：attach 对刚 submit 还没 promote 的 job
        // 先创建了 history/<jobId>/，run 随后 promote 撞上目标已存在）。
        // 🔴 S1 失败纪律在这里必须同样成立：append 失败**绝不删 pending 目录**——
        // 宁可留一个孤儿 pending（页面显示为提交失败/中断），不能删掉还没成功搬走的数据。
        let appended = (|| -> std::io::Result<()> {
            let data = std::fs::read(state.events_path())?;
            let mut f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(target.join(EVENTS_FILE))?;
            f.write_all(&data)?;
            f.flush()
        })();
        match appended {
            Ok(()) => {
                if let Err(err) = std::fs::remove_dir_all(&state.dir) {
                    let count = sink.fail_count.fetch_add(1, Ordering::SeqCst) + 1;
                    if count == 1 {
                        eprintln!("⚠ 清理 pending 历史目录失败（不影响构建；页面上可能出现同一构建的两条记录）: {err}");
                    }
                }
                state.dir = target.clone();
                state.is_job_dir = true;
                state.reopen_files()?;
                state.promote_progress(job_id);
            }
            Err(err) => {
                let count = sink.fail_count.fetch_add(1, Ordering::SeqCst) + 1;
                if count == 1 {
                    eprintln!("⚠ pending 历史合并进已有目录失败（不影响构建；pending 目录保留，数据不丢）: {err}");
                }
                state.meta.truncated = true;
                state.meta_dirty = true;
                sink.persist_meta(&mut state);
                // 早返回路径 ①：目录**还在原地**（`state.dir` 没改）⇒ 把句柄开回去。
                state.restore_events_handle();
                anyhow::bail!("pending 历史合并失败（数据已保留在 {}）: {err}", state.dir.display());
            }
        }
        return Ok(target);
    }
    if let Err(err) = std::fs::rename(&state.dir, &target) {
        // 早返回路径 ②：同上——**目录还在原地**，句柄必须在返回前开回去。
        state.restore_events_handle();
        return Err(err).with_context(|| {
            format!(
                "把历史目录从 {} 改名到 {} 失败",
                state.dir.display(),
                target.display()
            )
        });
    }
    state.dir = target.clone();
    // 从这一刻起在**最终 job 目录**里 ⇒ 下一条日志行会在这个目录里建锁文件
    // （pending 阶段刻意不建，理由见 `append_build_log_locked` 里 `is_job_dir` 那段）。
    state.is_job_dir = true;
    // 句柄在上面被显式关掉了（Windows 那条约束），这里在新路径上重开。
    // 🔴 **必须是 `open_events_handle()` 而不是 `reopen_files()`**：后者会按新文件重算
    // `existing_seq`，而这里是**同一个文件**、基线不能动（见两个函数的文档）。
    // `log_file` / 锁留 `None`，由下一条日志行惰性重建。
    state.open_events_handle()?;
    state.promote_progress(job_id);
    Ok(target)
}

/// run/attach 最外层返回时显式关闭观察；不能依赖进程 exit 执行 Drop。
pub(crate) fn finish_observation() {
    let Some(sink) = event_file_sink() else {
        return;
    };
    let Ok(mut state) = sink.inner.lock() else {
        return;
    };
    if let Some(progress) = state.progress.as_mut()
        && let Err(err) = progress.finish(EventFileSink::now_ms())
    {
        sink.note_failure(&mut state, format!("结束进度观察失败: {err}"));
    }
}

/// 信封——事件落盘的外层包装（协议一个字节不动，见模块头）。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Envelope<'a> {
    local_seq: u64,
    recv_at_ms: u64,
    invocation_id: &'a str,
    event: &'a IdeEvent,
}

/// `meta.json` 的字段（SPEC S4）——**基本上全部派生自事件**，不另立真相源：sink 在 `write()`
/// 里观察每条事件顺手更新，`forge run`/`forge attach` 不需要为 meta 单独传值。
///
/// 🔴 **例外（2026-09-11，docs/client/13 §四 阶段 0.1）：`forge_argv` 与 `invocation_id`
/// 不是派生自任何事件的**，它们由 init 接口显式写入（[`init_pending`] 的 [`Invocation`]
/// 参数），理由各见字段自己的注释。加这两个字段时**刻意没有走 `IdeEvent`**：事件是 AS 插件
/// 按 schema 严格解析的协议面（`additionalProperties:false`），给事件加字段会让未升级的插件
/// 判协议破坏；而这两个值对插件没有任何用处，它们只服务本机观察台。
/// ⚠️ 因此这两个字段**不得**在 `derive_meta` 里被触碰——那份"全部派生自事件"的纪律仍然
/// 管着其它所有字段。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JobMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    job_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    command: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    git_head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dirty: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    started_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    finished_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    runner_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    exit_code: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error_code: Option<String>,
    #[serde(default)]
    truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    child_state: Option<String>,
    /// 最后一条事件的真实接收时刻（recvAtMs，**含 log 事件**）——徽标「最后一条事件
    /// N 秒前」的数据源。以前用 events.ndjson 的 mtime 充当心跳，但 mtime 是实现
    /// 细节（rsync/touch/备份都会让它假新鲜 ⇒ 界面显示「3 秒前」而构建早停了），
    /// 换成真实接收时刻后两个错误方向（假新鲜/假停滞）都消失。
    /// ⚠️ 旧 meta 文件没有这个字段（§㊻：从未执行过的路径第一次执行也是本次改动
    /// 的一部分）——UI 侧必须容忍缺失并回退 mtime，不能变成 NaN/1970。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_event_at_ms: Option<u64>,
    /// 失败时的「下一步」提示（由 [`crate::ide::hints::action_hint`] 按 `error_code` 查表，
    /// 查不到就是 `None`）。与 `error_code` 同生命周期：都只由 `Error` 事件写入。
    ///
    /// 🔴 **非事件来源之外的第二类"派生"字段**：它派生自 `error_code`（而 `error_code` 派生自
    /// 事件），所以它仍然不引入新的真相源——只是把"码 → 人话"这一步放在落盘时做一次，
    /// 而不是让每个读方（界面、`forge report`、以后的管理页）各自维护一张表。
    /// ⚠️ 因此它**不写进 `IdeEvent`**（协议面一个字节不动，理由同 `forge_argv` 那一段）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    action_hint: Option<String>,
    /// 这次调用 `forge` 的**完整参数**（不含程序名，含 `run` 与 `--task`/`--tag`/`--artifact`
    /// 等所有 flag）——本机观察台「重跑」重放的就是它。
    ///
    /// 【为什么不能只留 `command`】`command` 是**远端命令**（`["./gradlew",":app:assembleDebug"]`），
    /// 而重跑要起的是 `forge run ./gradlew :app:assembleDebug`——少了 `run` 子命令这件事
    /// 在 `34a3dfad`（2026-09-04，`run` 变成显式子命令）之后是硬错误；`--task` 发起的构建
    /// 更是 `command` 为空（远端命令在 task 定义里），拿 `command` 重跑一律无从下手。
    /// ⇒ 存**调用参数**而不是"从远端命令反推调用参数"，因为反推是可以错的（`--task`/`--tag`
    /// 这类信息根本不在 `command` 里），而记录本身不会错。见 docs/client/13 §二。
    ///
    /// 🔴 **非事件来源**（见 JobMeta 的注释），**先写者胜**：`forge attach` 续写同一个
    /// history 目录时不覆盖（重跑要重放的是当初那条命令，不是后来那次 attach 的命令行）。
    /// 旧记录没有这个字段 ⇒ 读方兜底 `["run", …command]`（UI 侧的实现见
    /// `ui::rerun`），**不在这里回填**：回填会把"推断值"写成"当初真发生过的事实"。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    forge_argv: Vec<String>,
    /// 调用方**预分配**的运行 id（`FORGE_INVOCATION_ID`，格式同 `current_run_id()`）——
    /// 也就是这次运行在 `history/pending/<它>/` 里的目录名。
    ///
    /// 【为什么单独存一份】pending 目录名天然带着它，但 job 提交成功后目录会被 rename 成
    /// `<jobId>/`，那一刻这个 id 只剩信封的 `invocationId` 里有（每条事件都带）；观察台要
    /// 在**列表接口**上按 runId 关联"前端乐观插入的那一行"，逐条扫事件流拿它不值得。
    ///
    /// 旧记录没有这个字段（`Option`），缺失时 UI 侧没有可关联的 runId，如实留空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    invocation_id: Option<String>,
}

/// 落盘上界（字段化是为了测试能塞极小值，生产用 [`Limits::default()`] 的常量）。
/// `pub(crate)`：test_support::install_with_limits 的参数类型（比模块更宽的可见性）。
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    events_file_bytes: u64,
    build_log_bytes: u64,
    history_total_bytes: u64,
    keep_recent_jobs: usize,
    keep_days: u64,
}

impl Limits {
    #[cfg(test)]
    pub(crate) fn with_events_bytes(bytes: u64) -> Self {
        Self {
            events_file_bytes: bytes,
            ..Self::default()
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            events_file_bytes: EVENTS_FILE_LIMIT_BYTES,
            build_log_bytes: BUILD_LOG_LIMIT_BYTES,
            history_total_bytes: HISTORY_TOTAL_LIMIT_BYTES,
            keep_recent_jobs: KEEP_RECENT_JOBS,
            keep_days: KEEP_DAYS,
        }
    }
}

struct SinkState {
    /// history 根目录（`~/.forge/history/`）——promote 的改名目标在这里拼（`base/<jobId>`），
    /// 不能从 `dir.parent()` 推：pending 目录的 parent 是 `pending/`，推出来会错。
    base: PathBuf,
    /// 当前历史目录（pending 或最终 job 目录）。
    dir: PathBuf,
    /// **这个 `dir` 是不是最终 job 目录**（`false` = 还在 `pending/<会话id>/`）。
    ///
    /// 唯一用途：决定 `build.log.lock` 建不建（`append_build_log_locked`）。**pending 阶段必须不建**——
    /// 理由见那里（Windows 上"目录里有开着的句柄就改不了名"，而 fd_lock 的 `Box::leak` 让锁句柄
    /// **永远关不掉**）。`init_with_base` 按有没有 jobId 初始化，`promote_to_job` 在改名后置 `true`。
    is_job_dir: bool,
    invocation_id: String,
    limits: Limits,
    /// 已打开的追加句柄；`None` = init 时打开失败——后续 write 全部走失败计数路径（不静默）。
    events_file: Option<File>,
    /// 当前 events.ndjson 字节数（含历史行），上界判断用它，不反复 stat。
    events_bytes: u64,
    /// localSeq 起点 = 已有行数（文件内 0 起行号，见模块头）。
    existing_seq: u64,
    /// `build.log` 懒创建：第一条日志行到达才打开（很多 run 一条日志都没有）。
    /// **写句柄**，普通 `O_APPEND` 打开——追加语义由 `O_APPEND` 提供，
    /// 与下面那把锁**分属两个不同的文件**（见 `BUILD_LOG_LOCK_FILE`）。
    log_bytes: u64,
    /// build.log 的**写句柄**（`O_APPEND`）。与 `log_lock_guard` 不是同一个文件：
    /// 锁锁在 `build.log.lock` 上，写写在 `build.log` 上 ⇒ 两者互不干扰。
    log_file: Option<File>,
    /// build.log 镜像用的独占 flock guard（blocker 修复，2026-09-02）：**拿到锁才镜像**。
    /// run 与 attach 并发看同一个活跃 job 时，只有一个进程能拿到锁——按「实际情况」
    /// （谁先拿到）而不是「角色」决定谁写；本机只有 attach、没有 run 的场景它拿得到，
    /// 照常镜像（不漏）。
    /// 🔴 **锁文件是 job 目录里的 `build.log.lock`，不是 `build.log` 自己**
    /// （2026-09-16 在 Windows 真机上四次迭代后定的形态，理由见 `append_build_log_locked` 开头）；
    /// promote 改名不影响（锁的是那个锁文件自己的 inode / 句柄）；
    /// guard 存在 state 里，进程退出 / 状态重置时自动释放。
    /// `mirror_log = false` 表示拿锁失败（另一进程正在写），本次会话不再镜像——
    /// 终端照常显示，历史由持锁方负责。
    log_lock_guard: Option<fd_lock::RwLockWriteGuard<'static, File>>,
    mirror_log: bool,
    /// 各自的截断标记——`meta.truncated` 是它们的析取。分开记账：「哪一路截的」可考。
    events_truncated: bool,
    log_truncated: bool,
    meta: JobMeta,
    /// 🔴 **终态时间戳是否已"定稿"**——`true` ⇒ 后续终态事件**不许**再动 `meta.finished_at`
    /// （2026-09-12 修 `forge attach` 重写它的缺陷）。
    ///
    /// **为什么需要**：`forge attach` 一个**已终态**的构建时，`cli/attach.rs::finish_terminal`
    /// 会再发一条 `Completed`（回放形态，不是"它刚刚跑完"），而本 sink 原先把它当成新信息、
    /// 无条件把 `finished_at` 写成"现在" ⇒ **每 attach 一次，这条记录的结束时刻被推到现在**。
    /// 真机实测三条：`started 09-11 23:10:38 → finished 09-12 03:16:43`（界面「已用 246.1 分钟」，
    /// 而它 09-11 23:17 就跑完了），并把总览 KPI 的「平均耗时」一起拉高。
    ///
    /// ⚠️ **为什么不直接写成"`finished_at.is_none()` 才写"**：那会连带废掉
    /// **`Completed` 覆盖 `Error`** 这条既有优先级——`Error` 分支先落过一次时间戳，真正的
    /// `Completed` 就再也写不进去了。而那条优先级是刻意的（见 `derive_meta` 两个分支的注释：
    /// `LOG_STREAM_INTERRUPTED` 这类**中途可恢复**的 error 也会落一次终态三件套）。
    /// 所以本字段记的是"**写下的是哪一类终态**"：`Error` 落的还能被 `Completed` 覆盖（未定稿），
    /// `Completed` 落的即定稿。
    ///
    /// ⚠️ **打开已有 meta 时若已带 `finished_at`，一律视为已定稿**（见 `init_with_base`）。
    /// 已知的保守边界：若那一次是 **`Error` 落的**、而真正的 `Completed` 发生在**另一个会话**里，
    /// 我们会保留更早的那个时刻 ⇒ 时长偏短（但 `status`/`exit_code` 仍会被修正成终态真值）。
    /// 这条边界由 `a_provisional_error_timestamp_survives_into_a_later_session` 钉住，
    /// 是**有意为之的取舍**，不是遗漏。
    finished_at_final: bool,
    /// `[forge]` 进度行的节流状态（阶段 2B）：上一次写行的时间戳与同步百分比。
    /// 判据见 [`forge_progress_line`]——纯按事件节流会在慢速同步里刷屏，纯按时间节流会让
    /// 30 秒内跑完的同步一条进度都没有。
    last_forge_line_ms: u64,
    last_forge_pct: u8,
    /// meta 内容有变化才重写 meta.json（log 事件一行一条、不改 meta）。
    meta_dirty: bool,
    /// last_event_at_ms 的节流记账（毫秒）：log 行把它每条都改，但不能每行写一次盘
    /// ——距上次落盘 ≥5s 才随事件落盘；终态（completed/error）无条件立即落盘。
    last_meta_flush_ms: u64,
    /// 进度单写者投影；初始化失败仍保留历史，HTTP 显式报告缺快照。
    progress: Option<super::progress::Projection>,
}

impl SinkState {
    fn promote_progress(&mut self, job_id: &str) {
        if let Some(progress) = self.progress.as_mut()
            && let Err(err) = progress.promote(&self.dir, job_id)
        {
            eprintln!("⚠ 进度投影 promote 失败（不影响构建）: {err}");
        }
    }

    fn events_path(&self) -> PathBuf {
        self.dir.join(EVENTS_FILE)
    }

    fn log_path(&self) -> PathBuf {
        self.dir.join(BUILD_LOG_FILE)
    }

    /// 打开（追加模式）events.ndjson，数已有字节数与行数作为记账起点。
    /// 失败不 panic——`events_file` 落 `None`，write 走失败计数路径。
    ///
    /// ⚠️ **只在"换了一个文件"时用**（新目录 / 采纳别人的目录）。同一个文件、只是句柄被
    /// 关过又开（`promote_to_job` 那条 Windows 路径），必须用 [`Self::open_events_handle`]：
    /// 重算会把 `existing_seq` 抬到**当前行数**，而 `localSeq = existing_seq + 本进程已写计数`
    /// ⇒ localSeq 当场跳号（本地实测：3 条之后 promote，第 4 条拿到 6 而不是 3）。
    fn reopen_files(&mut self) -> Result<()> {
        let events_path = self.events_path();
        let (bytes, lines) = if events_path.exists() {
            (
                std::fs::metadata(&events_path).map(|m| m.len()).unwrap_or(0),
                std::fs::read_to_string(&events_path).map(|s| s.lines().count() as u64).unwrap_or(0),
            )
        } else {
            (0, 0)
        };
        self.events_bytes = bytes;
        self.existing_seq = lines;
        self.open_events_handle()
    }

    /// **只开句柄，一个记账字段都不动。** 与 [`Self::reopen_files`] 的分工见它的文档。
    fn open_events_handle(&mut self) -> Result<()> {
        let events_path = self.events_path();
        self.events_file = Some(
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(&events_path)
                .with_context(|| format!("打开 {} 失败", events_path.display()))?,
        );
        Ok(())
    }

    /// `promote_to_job` 关了句柄之后、**提前返回时**把 events 句柄开回去。
    /// 调用点与"不调会怎样"见那个函数里那段注释（不调 ⇒ 这次之后的事件全都不落盘，且提示很温）。
    ///
    /// 这里**不再额外报警**：开不回去时 `events_file` 留在 `None`，下一条事件会走
    /// `note_failure` —— 那条路径本身是响的（计数 + 首次 eprintln），比在这里再打一行
    /// 更容易被看见（而且这里报了反而会淹没真正的那个错误原因，那个由调用方负责报）。
    fn restore_events_handle(&mut self) {
        let _ = self.open_events_handle();
    }

    /// get_or_init 竞争时先落的占位状态——随后无条件被真实状态覆盖，永不参与生产路径。
    fn placeholder() -> Self {
        Self {
            base: PathBuf::new(),
            dir: PathBuf::new(),
            is_job_dir: false,
            invocation_id: String::new(),
            limits: Limits::default(),
            events_file: None,
            events_bytes: 0,
            existing_seq: 0,
            log_bytes: 0,
            log_file: None,
            log_lock_guard: None,
            mirror_log: true,
            events_truncated: false,
            log_truncated: false,
            meta: JobMeta::default(),
            finished_at_final: false,
            meta_dirty: false,
            last_meta_flush_ms: 0,
            last_forge_line_ms: 0,
            last_forge_pct: 0,
            progress: None,
        }
    }
}

pub(crate) struct EventFileSink {
    inner: Mutex<SinkState>,
    /// 本次进程已写事件数（localSeq = existing_seq + 这个计数）。
    seq: AtomicU64,
    /// 写失败累计（stderr 只在第一次打，SPEC S1）。
    fail_count: AtomicU64,
}

/// 统一初始化入口（`init_pending` / `init_for_job` 的公共实现）。
/// 已初始化时**重置**内部状态（换目录重开文件）——同一进程内 `forge run` 只会 init 一次，
/// 重置主要是给测试用。
fn init_with_base(
    base: &Path,
    run_id: &str,
    job_id: Option<&str>,
    limits: Limits,
    invocation: Invocation<'_>,
) -> Result<()> {
    let dir = match job_id {
        Some(id) => base.join(id),
        None => base.join("pending").join(run_id),
    };
    std::fs::create_dir_all(&dir).with_context(|| format!("创建 {} 失败", dir.display()))?;

    let mut state = SinkState {
        base: base.to_path_buf(),
        dir: dir.clone(),
        is_job_dir: job_id.is_some(),
        invocation_id: run_id.to_string(),
        limits,
        events_file: None,
        events_bytes: 0,
        existing_seq: 0,
        log_bytes: 0,
        log_file: None,
        log_lock_guard: None,
        mirror_log: true,
        events_truncated: false,
        log_truncated: false,
        meta: JobMeta {
            job_id: job_id.map(str::to_string),
            ..JobMeta::default()
        },
        // 由下面读回已有 meta 之后按"有没有 `finished_at`"定（见字段注释）。
        finished_at_final: false,
        meta_dirty: true,
        last_meta_flush_ms: 0,
        last_forge_line_ms: 0,
        last_forge_pct: 0,
        progress: None,
    };
    state.reopen_files()?;
    match super::progress::Projection::open(base, &dir, run_id, job_id) {
        Ok(progress) => state.progress = Some(progress),
        Err(err) => eprintln!("⚠ 进度投影初始化失败（不影响构建，HTTP 将显式降级）: {err}"),
    }
    // 已有 meta.json（attach 追加场景）先读回来——append-only 汇聚，不能把上一段记录抹掉。
    // truncated 保留文件里的历史值（曾经截断过的事实不因重新打开而消失）。
    if let Ok(raw) = std::fs::read_to_string(dir.join(META_FILE))
        && let Ok(existing) = serde_json::from_str::<JobMeta>(&raw)
    {
        state.meta = existing;
    }
    // 🔴 **终态时间戳定稿**：磁盘上已经有 `finished_at` ⇒ 本次会话再看到的终态事件只能是回放。
    // 同一个 jobId 的终态不会回头（新一次构建走新 jobId / 新 pending 目录），所以这个值
    // 只可能是"这条构建真正的结束时刻"，不允许被"现在"覆盖掉。见字段注释里的取舍与边界。
    state.finished_at_final = state.meta.finished_at.is_some();
    // 🔴 两个非事件来源字段的写入点，**先写者胜**（字段注释里写明了理由）：
    // 已有值 ⇒ 本进程一个字都不改。`forge attach` 续写同一个 history 目录时正是靠这条
    // 保住原记录——它传的是 `Invocation::none()`，于是连判断都不会走到"有值可写"那一支。
    // ⚠️ 判据是"字段有没有值"而不是"这次是谁在 init"：后者要求在这里区分 run/attach，
    // 而那是个会随调用方增加而腐坏的口径（新加一个 `forge pull` 续写就不对了）。
    if state.meta.invocation_id.is_none()
        && let Some(id) = invocation.invocation_id
    {
        state.meta.invocation_id = Some(id.to_string());
    }
    if state.meta.forge_argv.is_empty() && !invocation.forge_argv.is_empty() {
        state.meta.forge_argv = invocation.forge_argv.to_vec();
    }

    // 发布（生产 = 进程级单例；测试 = 本线程私有的一份，见 `sink_slot`）。占位实例先落、
    // 随后无条件在锁内换上本次的真实状态——单线程场景下这是「创建后立刻覆盖」，正确且简单。
    publish_sink(state);
    Ok(())
}

impl EventFileSink {
    fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    /// 写一条事件（信封）。**任何失败都不向上传播**：计数 + 首次 stderr + 置 truncated。
    pub(crate) fn write(&self, ev: &IdeEvent) {
        let recv_at_ms = Self::now_ms();
        let Ok(mut state) = self.inner.lock() else {
            // Mutex 中毒（持锁线程 panic 过）——按失败计数走，不静默。
            self.note_failure_no_state();
            return;
        };
        // 投影消费真实事件，必须在 events.ndjson 的所有超限/失败早返回之前。
        if let Some(progress) = state.progress.as_mut()
            && let Err(err) = progress.observe(ev, recv_at_ms)
        {
            self.note_failure(&mut state, format!("写进度投影失败: {err}"));
        }
        // meta 派生（先做——即使文件写失败，内存里的 meta 也保持最新，下次成功落盘时带上）。
        // ⚠️ 必须先拆字段再用（`let SinkState { .. } = &mut *state`）：`state` 是 `MutexGuard`，
        // 借用检查器**看不穿 Deref**，写成 `derive_meta(&mut state.a, &mut state.b, …)` 会被
        // 当成对同一个 `state` 的两次可变借用（E0499）。拆出来的是两个真正不相交的字段。
        let meta_changed = {
            let SinkState { meta, finished_at_final, .. } = &mut *state;
            derive_meta(meta, finished_at_final, ev, recv_at_ms)
        };
        if meta_changed {
            state.meta_dirty = true;
        }
        // 徽标心跳源（team-lead 批准的修法）：最后一条事件的**真实接收时刻**，含 log。
        // 内存恒更新；落盘节流（≥5s）——log 行一行一条、不能每行写一次盘。
        state.meta.last_event_at_ms = Some(recv_at_ms);
        let terminal = matches!(ev, IdeEvent::Completed(_) | IdeEvent::Error(_));
        let throttle_elapsed = recv_at_ms.saturating_sub(state.last_meta_flush_ms) >= 5000;
        if terminal || throttle_elapsed {
            // 🔴 终态无条件落盘（team-lead 注意点①）：「构建什么时候完的」是用户最常
            // 看的字段，不能被 5s 节流吃掉最多 5 秒的误差。
            state.meta_dirty = true;
            state.last_meta_flush_ms = recv_at_ms;
        }
        state.meta.truncated = state.events_truncated || state.log_truncated || state.meta.truncated;

        // 序列化到缓冲（先缓冲再落盘：写到一半失败的半行比整行丢弃更糟）。
        let local_seq = state.existing_seq + self.seq.fetch_add(1, Ordering::SeqCst);
        let mut buf = Vec::with_capacity(256);
        {
            let env = Envelope {
                local_seq,
                recv_at_ms,
                invocation_id: &state.invocation_id,
                event: ev,
            };
            if let Err(err) = serde_json::to_writer(&mut buf, &env) {
                self.note_failure(&mut state, format!("序列化事件失败: {err}"));
                return;
            }
        }
        buf.push(b'\n');

        // 上界：超限截断（丢弃这条），置 truncated。这不是"失败"（fail_count 不动），
        // 但同样必须可见（meta.truncated）。
        if state.events_bytes + buf.len() as u64 > state.limits.events_file_bytes {
            state.events_truncated = true;
            state.meta.truncated = true;
            state.meta_dirty = true;
            self.persist_meta(&mut state);
            return;
        }

        let Some(file) = state.events_file.as_mut() else {
            // 🔴 **文案不许写死成因**（reviewer 2026-09-16 指出，原话是"（初始化时打开失败）"）：
            // 走到这里时 `events_file == None` 至少有**三种**成因——
            //   ① 初始化时打开失败；
            //   ② `promote_to_job` 关掉句柄之后回滚失败（`5cc3c377` 新增的那条路径）；
            //   ③ 防御分支 `reopen_files()` 失败。
            // 写死 ① ⇒ 在 ②③ 那条路上会把运维指向**错误的排查方向**（照着"查初始化"去查，
            // 查不出还会怀疑自己）——§㉞：**说了但说错了，比什么都不说更危险**。
            // ⇒ 这里只陈述**观察到的事实**（句柄是 None），成因交给各自那条更早的 ⚠ 去说。
            // ⚠️ 三条路径上更早都有 ⚠：①init 调用点、②③ 由 `promote_to_job` 的调用方打。
            self.note_failure(
                &mut state,
                "events.ndjson 没有打开的句柄（成因见本次运行更早的那条 ⚠：\
                 初始化失败 / promote 回滚失败 / 重新打开失败）——这条及其后的事件都不会落盘"
                    .to_string(),
            );
            return;
        };
        match file.write_all(&buf).and_then(|()| file.flush()) {
            Ok(()) => {
                state.events_bytes += buf.len() as u64;
                // 阶段 2B：`[forge]` 进度行（写进 build.log，日志面板直接显示；也是 attach 之后
                // 仍能看到"这次运行做过什么"的途径）。
                if let Some(line) = forge_progress_line(ev, &mut state, recv_at_ms) {
                    // `[forge]` 进度行也打戳，用**同一个** `recv_at_ms`（= 这一帧的接收时刻）。
                    // 🔴 不是"顺手加上"：runner 侧修时间戳那次漏掉的正是这类行——
                    //    同一个文件里两种行混排，看起来像"有的行掉了时间戳"。
                    self.append_build_log_locked(&mut state, &line, Stamp::At(recv_at_ms));
                }
            }
            Err(err) => {
                self.note_failure(&mut state, format!("写 events.ndjson 失败: {err}"));
            }
        }
        self.persist_meta(&mut state);
    }

    /// 构建日志镜像（原始 ANSI 原样保留，SPEC S3）。同样失败不向上传播。
    ///
    /// `stamp` 是**必填**——调用方必须回答"这一行代表哪个时刻"，
    /// 详见 [`Stamp`] 与 [`append_build_log_locked`]。
    fn append_build_log(&self, line: &str, stamp: Stamp) {
        let Ok(mut state) = self.inner.lock() else {
            self.note_failure_no_state();
            return;
        };
        self.append_build_log_locked(&mut state, line, stamp);
    }

    /// [`append_build_log`] 的已持锁版本——`write()` 里已经拿着 `state` 的 guard，
    /// 再调上面那个会**自己跟自己抢同一把锁**（死锁，且不报错只是卡住）。
    ///
    /// 🔴 **这里是全仓唯一给 `build.log` 的行加 `[HH:MM:SS] ` 前缀的地方**，而且是**写盘前**加。
    ///    见 [`Stamp`] 的文档：把打戳放在更靠近调用方的那一层，就是 runner 侧踩过的那个坑
    ///    （`[forge]` 提示行漏戳、两种行混排），所以这里做成**必填参数**而不是"记得调用方自己拼"。
    fn append_build_log_locked(&self, state: &mut SinkState, line: &str, stamp: Stamp) {
        // 🔴 **先判再开店**（2026-09-16 加，promote 会关句柄之后才需要）：`mirror_log=false`
        //    表示"另一个进程正在镜像这份日志"，本次会话从此不写。放在开头是因为
        //    `promote_to_job` 会把 `log_file` 置 `None`（Windows 那条"目录里有开着的句柄就
        //    改不了名"）——若不在开头拦住，下一条日志行会**重新打开并抢回那把锁**，
        //    于是"我不写"变成"我拿着锁却不写"，另一个进程直接被饿死（它拿不到锁就整段跳过）。
        if !state.mirror_log {
            return;
        }
        // 🔴 **锁的是一个【专用锁文件】，不是 `build.log` 自己的字节**
        //    （2026-09-16 在 Windows 真机上四次迭代后定下的形态——此前 Windows 上 `build.log`
        //     一行都写不出来，而 macOS/Linux 上一切正常，所以从未暴露）。
        //    Windows 的 `LockFileEx` 是**字节范围锁**，会挡住**所有其它句柄**对该区间的访问
        //    （含同进程）；fd-lock 锁的是**偏移 0 处的 1 个字节**，而"从头读整个文件"的读必然命中它。
        //    实测三次，每一次都换了个错误号：
        //      ① 原实现（锁句柄用 `append(true)`）⇒ **拿不到锁**：`append` 的访问掩码是
        //         `FILE_APPEND_DATA`（不含 `GENERIC_WRITE`），而 `LockFileEx` 要求句柄带
        //         `GENERIC_READ` 或 `GENERIC_WRITE` ⇒ `ERROR_ACCESS_DENIED(5)`；
        //      ② 改成 `write(true)` 加锁 ⇒ 能加锁了，但**写**被自己的锁挡住 ⇒ `ERROR_LOCK_VIOLATION(33)`；
        //      ③ 合成单句柄（`write(true)` + 去掉 `O_APPEND`，因为 Rust 只要 `append(true)` 就用
        //         append-only 掩码、叠加 `write(true)` 也不变）⇒ 锁与写都成功，但**读**被挡住：
        //         测试自己 `read_to_string` 报 33 —— **生产里 UI（另一个进程）读 `build.log` 同样会被挡**。
        //    ⇒ 结论：**"锁 `build.log` 自己的字节"在 Windows 上结构性不可用**。锁一个独立文件后，
        //    锁与写天然分属两个文件、互不干扰，且两个平台语义一致（POSIX `flock` 同理）。
        //    ⚠️ **不要改回锁 `build.log` 自己**；也不要因为 Windows 上这条测试红了就去放宽
        //    `concurrent_mirror_only_one_writer_wins` 的断言（§㊱）。
        if state.log_file.is_none() {
            match OpenOptions::new().create(true).append(true).open(state.log_path()) {
                Ok(f) => {
                    state.log_bytes = std::fs::metadata(state.log_path()).map(|m| m.len()).unwrap_or(0);
                    // 🔴 镜像判重：对**专用锁文件**拿独占锁，**拿到才镜像**。拿不到 = 另一个进程
                    // （本机 run 或另一个 attach）正在镜像同一份日志——本次会话 mirror_log=false，
                    // 后续整段跳过，终端照常显示。
                    // 🔴 **锁只在【job 目录】里拿，pending 阶段不建锁文件**（2026-09-16 修）。
                    //    两个理由，第二个是硬的：
                    //    ① pending 阶段的目录名是**会话 id**，别的进程根本找不到它
                    //       （`attach` 只认 jobId）⇒ 那里结构上只有一个写者，这把锁没有要防的东西；
                    //    ② 🔴 **它建在目录里就有代价**：Windows 上"目录里有开着的句柄就改不了名"，
                    //       而 `fd_lock` 的 guard 需要 `'static` ⇒ 只能 `Box::leak` 那个 `RwLock<File>`，
                    //       **leak 出去的那个 File 永远关不掉**（`into_inner` 要所有权，而 leak 之后
                    //       我们只有 `&'static mut`）。⇒ 一旦它在 pending 目录里被建出来，那个目录就
                    //       **永远**改不了名了——这一条是结构性的，跟"是谁先开的"无关。
                    //       🔴 **但"生产里会走到这条路"是错的**（2026-09-16 qa 用生产读数顶回来的；
                    //       本注释的上一版正是那么写的）：`forge run` 里 sync 排在 submit/promote
                    //       **之后**（基准 `5cc3c377`：`cli/run.rs:926` → `:964`/`:974` → `:1351`），pending 阶段一行
                    //       build.log 都不会开；`attach` 走 `init_for_job`，从一开始就是 job 目录。
                    //       ⇒ **今天 `is_job_dir` 恒为 true，这道守卫没有正在生效的路径**，它是防御性的
                    //       （唯一到得了的是 promote 失败之后、sync 进度行在 pending 里开 build.log
                    //       ——那条路上不会再改名）。判据只能是**结构断言**（锁文件在不在那个目录里）：
                    //       POSIX 不理已打开的 fd ⇒ 靠"在 Windows 上跑一遍"永远测不到它。
                    //    ⇒ 移到 job 目录之后：改名时目录里只剩 events / build.log 两个**我们自己持有的**
                    //       句柄（能关、也已经关了），锁文件是改名**之后**才在 job 目录里新建的。
                    //       job 目录此后不会再被改名，所以它永远不会挡住谁。
                    //    ⚠️ 代价（写下来，不藏）：job 目录里那把锁是"谁先拿到谁镜像"，而 run 侧要等到
                    //       promote 之后的下一条日志行才去拿 ⇒ 理论上存在一个窗口，让**恰好此刻**起来的
                    //       attach 先拿到。后果是 run 这次会话不再镜像（别人的进程在写），与既有
                    //       「按谁先拿到而不是按角色」的语义一致，不产生重复行。
                    if state.is_job_dir {
                        let lock_file = match OpenOptions::new()
                            .create(true)
                            .write(true)
                            .truncate(false)
                            .open(state.dir.join(BUILD_LOG_LOCK_FILE))
                        {
                            Ok(lf) => lf,
                            Err(err) => {
                                self.note_failure(state, format!("打开 build.log 锁文件失败: {err}"));
                                return;
                            }
                        };
                        let lock: &'static mut fd_lock::RwLock<File> =
                            Box::leak(Box::new(fd_lock::RwLock::new(lock_file)));
                        match lock.try_write() {
                            // guard 持有对 leaked box 的 'static 借用，存进 state
                            // 即持有锁；drop（状态重置/进程退出）即释放。
                            Ok(guard) => state.log_lock_guard = Some(guard),
                            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                                state.mirror_log = false;
                            }
                            Err(err) => {
                                state.mirror_log = false;
                                self.note_failure(state, format!("build.log 加锁失败: {err}"));
                            }
                        }
                    }
                    state.log_file = Some(f);
                }
                Err(err) => {
                    self.note_failure(state, format!("打开 build.log 失败: {err}"));
                    return;
                }
            }
        }
        if !state.mirror_log {
            // 另一个进程持有 build.log 的锁——镜像让给它，这里什么都不写。
            return;
        }
        // 🔴 **打戳只在这一处**（唯一写入口的最后一道），调用方只负责说明"用哪个时刻"。
        //    `Cow` 是为了不给 `KeepOriginal`（回放路径）平白多一次分配。
        let line = match stamp {
            Stamp::At(at_ms) => std::borrow::Cow::Owned(stamp_line(line, at_ms)),
            Stamp::KeepOriginal => std::borrow::Cow::Borrowed(line),
        };
        let mut payload = line.as_bytes().to_vec();
        payload.push(b'\n');
        if state.log_bytes + payload.len() as u64 > state.limits.build_log_bytes {
            state.log_truncated = true;
            state.meta.truncated = true;
            state.meta_dirty = true;
            self.persist_meta(state);
            return;
        }
        // 写走**自己的 `O_APPEND` 句柄**，锁在另一个文件上（`build.log.lock`），两者互不干扰。
        // ⚠️ 不要改回「写加锁的那个句柄」或「锁 build.log 自己」——两个平台都会坏，见函数开头。
        if let Some(f) = state.log_file.as_mut() {
            let res = f.write_all(&payload).and_then(|()| f.flush());
            if let Err(err) = res {
                self.note_failure(state, format!("写 build.log 失败: {err}"));
                return;
            }
        }
        state.log_bytes += payload.len() as u64;
    }

    /// detach 退出前的显式 meta 落盘（docs/client/11 Q2 注意 2）：退出不是终态，
    /// lastEventAtMs 的节流（≥5s）可能还没到——不补这一次，观察台徽标会短暂显示旧时间。
    /// 只 flush 已在内存里的状态，不产生任何新事实。
    pub fn flush_meta(&self) {
        let Ok(mut state) = self.inner.lock() else { return };
        state.meta_dirty = true;
        self.persist_meta(&mut state);
    }

    /// 显式标记截断（SPEC S1 四方法之一，钉在 API 面上）——当前生产路径在 sink 内部
    /// （write/append_build_log 的失败与上界分支）自行置位，这个入口留给外部路径
    /// （如 P1 的 UI server 在发现历史文件损坏时标注）。暂时无调用方。
    #[allow(dead_code)]
    pub fn mark_truncated(&self) {
        let Ok(mut state) = self.inner.lock() else { return };
        state.meta.truncated = true;
        state.meta_dirty = true;
        self.persist_meta(&mut state);
    }

    /// 失败记账：计数 + 首次 stderr + 置 truncated + meta 落盘（best-effort）。
    fn note_failure(&self, state: &mut SinkState, reason: String) {
        let count = self.fail_count.fetch_add(1, Ordering::SeqCst) + 1;
        if count == 1 {
            eprintln!("⚠ 本机历史落盘失败（不影响构建；本次运行后续失败不再提示）: {reason}");
        }
        state.meta.truncated = true;
        state.meta_dirty = true;
        self.persist_meta(state);
    }

    fn note_failure_no_state(&self) {
        let count = self.fail_count.fetch_add(1, Ordering::SeqCst) + 1;
        if count == 1 {
            eprintln!("⚠ 本机历史落盘锁异常（不影响构建；后续失败不再提示）");
        }
    }

    /// meta.json 原子写（SPEC S4）。只在 meta_dirty 时才真正写盘。
    ///
    /// 🔴 2026-09-09 复核发现：这里原来手写 `{META_FILE}.tmp` 固定临时路径再 rename——
    /// 跟批次一修的 `state::WorkspaceState::save` 是同一个 bug 模式。这个函数的目标路径
    /// 是 `state.dir`（`base/<jobId>/`），当 `state.dir` 来自 `init_for_job`（`forge attach`
    /// 直接打开 job 目录，见该函数文档）时，**两个 `forge attach <同一 job>` 进程会撞同一个
    /// `meta.json.tmp`**——先完成 rename 的那个会把另一个还没来得及 rename 的临时文件"消费"
    /// 掉，后者的 `rename()` 就会拿到 ENOENT。改用 `crate::fs_atomic::write`（临时文件名带
    /// `{pid}-{原子计数器}`，结构上不可能撞车）消掉这个洞；回归测试见下面
    /// `concurrent_persist_meta_from_independent_sinks_never_fails`。
    fn persist_meta(&self, state: &mut SinkState) {
        if !state.meta_dirty {
            return;
        }
        let path = state.dir.join(META_FILE);
        let write = || -> std::io::Result<()> {
            let mut buf = Vec::new();
            serde_json::to_writer_pretty(&mut buf, &state.meta)?;
            buf.push(b'\n');
            crate::fs_atomic::write(&path, &buf)
        };
        match write() {
            Ok(()) => state.meta_dirty = false,
            Err(err) => {
                // meta 写失败同样计数提示，但不递归（note_failure 会再调 persist_meta → 死循环）。
                let count = self.fail_count.fetch_add(1, Ordering::SeqCst) + 1;
                if count == 1 {
                    eprintln!("⚠ 写 meta.json 失败（不影响构建）: {err}");
                }
                state.meta_dirty = true; // 留着，下次事件再试
            }
        }
    }
}

/// 把这次同步的改动摘要写进**当前历史目录**（`sync-files.json`）。
///
/// 调用点在同步**推送成功之后**（`sync/orchestrate.rs`）——清单说的是"这次真的传了什么"，
/// 推送失败时写它等于报告一批没落地的改动。（本函数不判断这件事，是调用点的责任。）
///
/// 与其它落盘路径同一纪律：sink 未初始化（没走 run/attach）⇒ 静默跳过；写失败计数 +
/// **首次**往 stderr 打一次（磁盘满时每行都打会把 stderr 也灌满），**绝不影响同步本身**。
pub fn write_sync_files<T: serde::Serialize>(summary: &T) {
    let Some(sink) = event_file_sink() else { return };
    let state = sink.inner.lock().unwrap();
    let path = state.dir.join(SYNC_FILES_FILE);
    let mut buf = Vec::new();
    let wrote = serde_json::to_writer(&mut buf, summary)
        .map_err(std::io::Error::other)
        .and_then(|()| {
            buf.push(b'\n');
            crate::fs_atomic::write(&path, &buf)
        });
    match wrote {
        Ok(()) => {}
        Err(err) => {
            let count = sink.fail_count.fetch_add(1, Ordering::SeqCst) + 1;
            if count == 1 {
                eprintln!("⚠ 写 {} 失败（不影响同步）: {err}", path.display());
            }
        }
    }
}

/// **实时路径**的镜像入口：用"此刻"（本机时区）给这一行打戳。sink 未初始化时静默跳过
/// （不落盘是合法状态）。
///
/// 只有两条实时收帧路径该调它（`cli/run.rs` 的 iroh `on_frame` 与 HTTP 帧处理）；
/// 历史回放走 [`append_build_log_line_replay`]，理由见那条的文档。
pub fn append_build_log_line_live(line: &str) {
    if let Some(sink) = event_file_sink() {
        sink.append_build_log(line, Stamp::At(EventFileSink::now_ms()));
    }
}

/// **历史回放**的镜像入口：**原样保留**行内既有的戳，不带"现在"进去。
///
/// 回放的是**别的机器 / 升级前**留下的日志（`attach.rs::replay_history_logs`）。用"现在"
/// 覆盖它的时间戳是**编造**——比时区不对更糟。⇒ 那一格保持 runner 原戳，这是**决定**不是遗漏。
pub fn append_build_log_line_replay(line: &str) {
    if let Some(sink) = event_file_sink() {
        sink.append_build_log(line, Stamp::KeepOriginal);
    }
}

/// 事件 → 一行 `[forge]` 进度（阶段 2B，写进 `build.log`）。
///
/// **覆盖的是用户看不出进度的那几段**：同步 / 建链（数据面路径）/ 分配 runner / 产物 / 错误。
/// 不覆盖 `log`（构建自己的输出本来就在这份日志里）、`status`/`queue`（高频，写进来只会把真实
/// 输出顶上去）、`context`/`completed`（界面有自己的状态卡）。**新增事件时不自动产出行**——
/// 判断标准是"界面上有没有别的地方能看出它发生了"，有就别加。
///
/// 同步进度**节流**：判据是「距上次 ≥2 秒 **或** 百分比变化 ≥10（或到 100%）」。
/// 纯按事件节流会在慢速同步里刷屏（进度事件可达 10Hz），纯按时间节流会让 30 秒内跑完的
/// 同步一条进度都没有——两个条件取或，两种极端都覆盖。
fn forge_progress_line(ev: &IdeEvent, state: &mut SinkState, now_ms: u64) -> Option<String> {
    use crate::format::format_bytes;
    match ev {
        IdeEvent::SyncProgress(p) => {
            // `checked_div` 而不是 `if bytes_total > 0 { … } else { 0 }`：后者是
            // clippy 的 `manual_checked_ops`（本地 1.95 会报，CI 钉住的 1.91 不报——
            // 存量 `sync/progress.rs:304` 就是同一形状）。⚠️ 我第一版写的正是那个形状，
            // 而验收时用了 `-A clippy::manual-checked-ops`，把**自己刚引入的那一条**一起
            // 放行了 ⇒ 差点把"新增了一条 lint"报成"没有新增"。除掉零就是 `unwrap_or(0)`。
            let pct = p
                .bytes_sent
                .saturating_mul(100)
                .checked_div(p.bytes_total)
                .unwrap_or(0)
                .min(100) as u8;
            let by_time = now_ms.saturating_sub(state.last_forge_line_ms) >= 2000;
            let by_progress = pct >= state.last_forge_pct.saturating_add(10) || pct == 100;
            if !(by_time || by_progress) {
                return None;
            }
            state.last_forge_line_ms = now_ms;
            state.last_forge_pct = pct;
            Some(format!(
                "[forge] 同步中 {pct}%（{}/{} · {}/s）",
                format_bytes(p.bytes_sent),
                format_bytes(p.bytes_total),
                format_bytes(p.throughput_bytes_per_second.max(0.0) as u64),
            ))
        }
        IdeEvent::SyncCompleted(c) => Some(format!(
            "[forge] 同步完成（{}）：{} 个文件 · {} · {}",
            sync_mode_label(&c.mode),
            c.files,
            format_bytes(c.bytes),
            format_duration_ms(c.duration_ms),
        )),
        IdeEvent::RunnerAllocated(r) => Some(format!("[forge] 已分配 runner：{}（{}）", r.runner_name, r.runner_id)),
        IdeEvent::NetworkPathReported(n) => Some(format!(
            "[forge] 数据面路径：{}（候选 {} 条）",
            n.transport_kind,
            n.final_paths.len()
        )),
        IdeEvent::ArtifactCompleted(a) => Some(format!(
            "[forge] 产物：{}（{}）→ {}",
            a.name,
            format_bytes(a.bytes_transferred),
            a.local_path
        )),
        IdeEvent::Error(e) => Some(format!("[forge] 错误（{}）：{}", e.code, e.message)),
        _ => None,
    }
}

fn sync_mode_label(mode: &crate::ide::events::SyncMode) -> &'static str {
    use crate::ide::events::SyncMode;
    match mode {
        SyncMode::Full => "全量",
        SyncMode::Incremental => "增量",
        // git 基线（bundle）路径：与增量/全量并列的第三种传输方式，界面上不该被并进前两者。
        SyncMode::GitBase => "git 基线",
        SyncMode::None => "无需同步",
    }
}

fn format_duration_ms(ms: u64) -> String {
    crate::format::format_duration(std::time::Duration::from_millis(ms))
}

/// 从事件派生 meta（SPEC S4：字段全部来自事件，这里不发明任何新事实）。
/// 返回「meta 是否真的变了」——log/artifact 这类高频事件必须返回 false，
/// 否则每行日志都会重写一次 meta.json。
fn derive_meta(
    meta: &mut JobMeta,
    finished_at_final: &mut bool,
    ev: &IdeEvent,
    now_ms: u64,
) -> bool {
    match ev {
        IdeEvent::SessionStarted(s) => {
            if meta.cwd.is_none() {
                meta.cwd = Some(s.cwd.clone());
                meta.command = s.command.clone();
                if meta.started_at.is_none() {
                    meta.started_at = Some(now_ms);
                }
                return true;
            }
            false
        }
        IdeEvent::Context(c) => {
            let changed = meta.project.as_deref() != Some(c.project.as_str())
                || meta.workspace_tag != c.workspace_tag
                || meta.git_head != c.git_head
                || meta.dirty != Some(c.dirty);
            meta.project = Some(c.project.clone());
            meta.workspace_tag = c.workspace_tag.clone();
            meta.git_head = c.git_head.clone();
            meta.dirty = Some(c.dirty);
            changed
        }
        IdeEvent::JobSubmitted(j) => {
            let mut changed = meta.job_id.as_deref() != Some(j.job_id.as_str())
                || meta.child_state.as_deref() != Some(job_status_str(j.status).as_str());
            meta.job_id = Some(j.job_id.clone());
            meta.child_state = Some(job_status_str(j.status));
            if meta.started_at.is_none() {
                meta.started_at = Some(now_ms);
                changed = true;
            }
            changed
        }
        IdeEvent::RunnerAllocated(r) => {
            let changed = meta.runner_name.as_deref() != Some(r.runner_name.as_str());
            meta.runner_name = Some(r.runner_name.clone());
            changed
        }
        IdeEvent::Status(s) => {
            let status = job_status_str(s.job_status);
            let changed = meta.status.as_deref() != Some(status.as_str())
                || (s.error_code.is_some() && meta.error_code != s.error_code);
            meta.status = Some(status.clone());
            meta.child_state = Some(status);
            if let Some(code) = &s.error_code {
                meta.error_code = Some(code.clone());
            }
            changed
        }
        IdeEvent::Queue(_) => {
            let changed = meta.child_state.as_deref() != Some("queued");
            meta.child_state = Some("queued".to_string());
            changed
        }
        IdeEvent::Uncertain(_) => {
            let changed = meta.child_state.as_deref() != Some("uncertain");
            meta.child_state = Some("uncertain".to_string());
            changed
        }
        IdeEvent::Error(e) => {
            // 🔴 终态三件套（qa G2-9 缺陷修复）：提交/同步阶段失败的构建**不会发
            // Completed**（进程直接退出）——meta 必须在 Error 这一刻就有终态标记，
            // 否则页面把已失败的构建一直显示成「进行中」（少一条终态和没构建过同形）。
            // status 用 "failed"（与 JobStatus::Failed 的 serde 字面量对齐，页面状态灯
            // 直接命中）；具体错误在 error_code / 事件流里。
            //
            // 🔴 优先级（显式约定，不靠「谁后到谁赢」的隐式行为）：**Completed > Error**
            // ——error 之后流程仍可能走到终态（某些 error 事件后构建继续），Completed
            // 更权威；Completed 分支无条件覆盖本分支写入的 status/exit_code/finished_at。
            meta.status = Some("failed".to_string());
            meta.child_state = Some("failed".to_string());
            meta.exit_code = Some(e.exit_code);
            // ⚠️ **不置定稿**：Error 是"临时终态"（中途可恢复的 error 也走这里），
            // 真正的 Completed 仍应覆盖它——见 `SinkState::finished_at_final`。
            if !*finished_at_final {
                meta.finished_at = Some(now_ms);
            }
            meta.error_code = Some(e.code.clone());
            // 与 error_code 同时写：提示是"这个码的下一步"，两个字段分开写迟早对不上
            // （码换了提示没换 = 界面给出一条指向另一个错误的建议，§㉞ 那一族）。
            meta.action_hint = crate::ide::hints::action_hint(&e.code).map(str::to_string);
            true
        }
        IdeEvent::Completed(c) => {
            let status = terminal_status_str(c.job_status);
            let changed = meta.status.as_deref() != Some(status.as_str())
                || meta.exit_code != Some(c.exit_code)
                || meta.finished_at.is_none();
            meta.status = Some(status.clone());
            meta.child_state = Some(status);
            meta.exit_code = Some(c.exit_code);
            // `status`/`exit_code` **无条件覆盖**：Completed 是终态的最权威来源
            // （优先级高于 Error 分支写的值——error 之后仍可能走到终态，见 Error 分支注释）。
            // 但 `finished_at` 只在**未定稿**时写：已定稿 ⇒ 本次是 `forge attach` 的回放，
            // 改写它会把"这条构建什么时候结束的"变成"我什么时候 attach 的"（见字段注释）。
            if !*finished_at_final {
                meta.finished_at = Some(now_ms);
                *finished_at_final = true;
            }
            changed
        }
        // log/artifact/sync/execution_stats 不改 meta——高频或与「到哪一步」的概要无关
        // （产物路径 UI 从 events 流里取）。返回 false 是性能护栏：log 一行一条，
        // 改了 meta 就意味着每行日志重写一次 meta.json。
        _ => false,
    }
}

pub(crate) fn job_status_str(s: JobStatus) -> String {
    // 与 serde 的 snake_case 序列化字面量一致（手写而不是 serde_json::to_value：
    // 这里要的是 &str，为一条字符串走整个 Value 分配不值）。
    match s {
        JobStatus::Waiting => "waiting",
        JobStatus::Leased => "leased",
        JobStatus::Syncing => "syncing",
        JobStatus::Ready => "ready",
        JobStatus::Queued => "queued",
        JobStatus::Assigned => "assigned",
        JobStatus::Running => "running",
        JobStatus::Succeeded => "succeeded",
        JobStatus::Failed => "failed",
        JobStatus::Expired => "expired",
        JobStatus::Canceled => "canceled",
        JobStatus::Uncertain => "uncertain",
    }
    .to_string()
}

pub(crate) fn terminal_status_str(s: TerminalJobStatus) -> String {
    match s {
        TerminalJobStatus::Succeeded => "succeeded",
        TerminalJobStatus::Failed => "failed",
        TerminalJobStatus::Expired => "expired",
        TerminalJobStatus::Canceled => "canceled",
    }
    .to_string()
}

/// attach 回放前判重（SPEC S3 特殊规则）：`build.log` 已存在且非空 ⇒ 回放不写盘
/// （无脑 tee 会把已有内容重复追加一遍）；不存在（别的机器发起的/升级前的历史）⇒ 回放
/// 可以落盘，那正好是补全。
///
/// 判重的目录以**已初始化 sink 的 base** 为准（attach 用的就是同一个 base）；sink 未初始化
/// 时退回真实 `~/.forge/history/`——两个来源必须一致，否则判重查的是另一个世界。
pub fn build_log_exists_and_nonempty(job_id: &str) -> bool {
    if let Some(sink) = event_file_sink() {
        let state = sink.inner.lock().unwrap();
        return build_log_nonempty_in(&state.base, job_id);
    }
    match history_base() {
        Ok(base) => build_log_nonempty_in(&base, job_id),
        Err(_) => false,
    }
}

/// [`build_log_exists_and_nonempty`] 的可注入版本——生产走真实 `~/.forge/history/`，
/// 测试用临时目录。
///
/// 🔴 **判据是"有没有非 `[forge]` 的内容"，不是"文件非空"**（阶段 2B 改）。这个函数回答的是
/// attach 的那个问题——「这次运行有没有已经镜像过远端日志？」——而 `[forge]` 进度行是**本机**
/// 写的（同步/分配/产物…），跟远端构建日志没有关系。用"文件非空"当判据的话，一次只写过
/// `[forge]` 行的 `forge run` 会让随后 `forge attach` **静默不再镜像**：日志面板里只剩本机那
/// 几行，构建输出一行都看不到，而两边都不报错。
///
/// 实现上是逐行扫到第一个非 `[forge]` 行为止（早退）：真实构建日志通常开头就有输出，
/// 代价是一次读；`[forge]` 行只出现在开头那一段，最坏情形（整份只有进度行）才读全文件。
pub(crate) fn build_log_nonempty_in(base: &Path, job_id: &str) -> bool {
    let path = base.join(job_id).join(BUILD_LOG_FILE);
    let Ok(file) = std::fs::File::open(&path) else {
        return false;
    };
    use std::io::BufRead as _;
    for line in std::io::BufReader::new(file).lines() {
        match line {
            Ok(line) => {
                if !is_forge_progress_line(&line) {
                    return true;
                }
            }
            // 读失败（文件被轮换/权限）：按"有内容"处理——宁可多镜像一次，也不要静默不镜像。
            Err(_) => return true,
        }
    }
    false
}

/// 这一行是不是 `[forge]` 进度行。
/// ⚠️ 注意 `Log` 事件里远端也可能打出以 `[forge]` 开头的内容（用户在构建脚本里 echo 的）。
/// 那种情况下我们会把它当成进度行——**已知的、可接受的误判**：它只影响"要不要镜像远端日志"
/// 这一个判断，而误判方向是"更倾向镜像"（多镜像一次不会丢数据，少镜像一次会丢整段日志）。
///
/// 🔴 **2026-09-16：行首可能是 `[HH:MM:SS] ` 时间戳，不能只认行首的 `[forge]`。**
/// runner 从这天起给**每一行**打时间戳（`JobLog::append` 是它唯一的写入口，所以 runner 自己
/// 写的 `[forge] …` 提示行也带上了），而这一函数判的正是**行首**。只认 `[forge]` 的话，
/// 远端那批 `[forge]` 行会被归成"真实构建输出"⇒ `build_log_nonempty_in` 提前返回 true ⇒
/// **`forge attach` 静默不再镜像**——正是上面那段文档防的那个故障，只是换了个触发方式
/// （时间戳把行首挪走了）。所以先把前缀剥掉再判。
fn is_forge_progress_line(line: &str) -> bool {
    let line = line.trim_start();
    let line = strip_timestamp_prefix(line).unwrap_or(line);
    line.starts_with("[forge]")
}

/// 去掉行首的 `[HH:MM:SS] `（与 `crates/forge-runner/src/exec/logs.rs::format_timestamp_prefix`
/// 同形；那边改格式这里要跟着改）。不是时间戳就原样返回。
fn strip_timestamp_prefix(line: &str) -> Option<&str> {
    // 11 = `[HH:MM:SS] ` 的字节数。
    //
    // 🔴 **权威定义点在 `crates/forge-runner/src/exec/logs.rs` 的 `TIMESTAMP_PREFIX_LEN`**
    // （那边是 `#[cfg(test)]` 的测试用常量，量的是同一个前缀）。**两处必须一起改**：
    // 跨 crate，forge-client 拿不到 forge-runner 的常量（也不该为了一个 11 多一条依赖），
    // 所以这里是**刻意的重复**而不是抽取。
    //
    // ⚠️ 改宽度时不会响：这里只做字节形状校验，宽度错了**大多仍然能通过**（比如 12 会去看
    // 第 11 字节是不是 `]`），结果是前缀没剥干净、`[forge]` 行被归成真实构建输出 ⇒ 又回到
    // 本函数上面那段文档说的"attach 静默不镜像"。所以改那边时务必回来核对这个数字。
    const PREFIX_LEN: usize = 11; // `[HH:MM:SS] `
    let bytes = line.as_bytes();
    let stamped = bytes.len() > PREFIX_LEN
        && bytes[0] == b'['
        && bytes[PREFIX_LEN - 2] == b']'
        && bytes[PREFIX_LEN - 1] == b' '
        && bytes[3] == b':'
        && bytes[6] == b':'
        && [1, 2, 4, 5, 7, 8].iter().all(|i| bytes[*i].is_ascii_digit());
    if stamped { Some(&line[PREFIX_LEN..]) } else { None }
}

/// 落盘时给这一行打什么戳。**必填参数**，见 [`stamp_line`]。
///
/// 🔴 **为什么做成"唯一入口的必填参数"，而不是在调用点各加一遍**：
/// runner 侧刚从同一个坑里爬出来——时间戳原先加在 `forward_lines` 里、`[forge]` 提示行则没有，
/// 两种行在同一份文件里混排；他们用一次 `rg 'append("\[forge\]'` **只找到 16 处、漏了另外 13 处**，
/// 而那句注释的结论是「靠"每处都记得改"来维持的格式一致性，下一个人（包括我自己）同样会漏」
/// （`crates/forge-runner/src/exec/logs.rs` 的 `append` 上方，2026-09-16 收口成唯一入口）。
/// ⇒ 这里照同一条纪律：**"忘了打戳"是编译错误，不是"少一个前缀"。**
#[derive(Clone, Copy)]
enum Stamp {
    /// 用这个 **client 本机**时刻重渲染行首的 `[HH:MM:SS] `；**没有前缀就补一个**。
    At(u64),
    /// **原样保留**行内既有的戳（历史回放专用，见 [`append_build_log_line_replay`]）。
    KeepOriginal,
}

/// 毫秒时间戳 → 本机时区的 `HH:MM:SS`。形态照抄 `cli/debug.rs::format_clock`。
fn local_hms(at_ms: u64) -> String {
    use chrono::TimeZone;
    match chrono::Local.timestamp_millis_opt(at_ms as i64).single() {
        Some(t) => t.format("%H:%M:%S").to_string(),
        // 拿不到本地时刻（时钟越界那种）⇒ 给一个显式的占位，**不要造一个假时间**。
        None => "--:--:--".to_owned(),
    }
}

/// 给一行打上 `[HH:MM:SS] ` 前缀。**全仓唯一加这个前缀的地方**（`append_build_log_locked` 调它）。
///
/// 两种输入都覆盖：
/// - 行首**已有** runner 打的 `[HH:MM:SS] ` ⇒ 换成 `at_ms` 的本机时区渲染
///   （runner 打的是**它那台机器**的本地时间；Linux docker 容器里是 UTC ⇒ 否则用户看到早 8 小时）
/// - 行首**没有**（client 本地写的 `[forge]` 进度行、同步进度行）⇒ **补一个**
///   （不补的话同一份 build.log 里两种行混排——正是 runner 侧修掉的那个形态）
fn stamp_line(line: &str, at_ms: u64) -> String {
    let rest = strip_timestamp_prefix(line).unwrap_or(line);
    format!("[{}] {rest}", local_hms(at_ms))
}

/// 清理（SPEC S6）：「最近 50 条 / 7 天」+ history 总量上界。超出**先删 `build.log`
/// 正文、保留 meta + events**——左栏历史不能凭空少一行（少一行和「没构建过」同形）。
/// 目录年龄按 `meta.json` 的 mtime 算（最后活动时间；目录 mtime 在子文件增删时漂移，
/// 不可靠）。幂等、无锁（百条量级扫描 + unlink，成本可忽略）；任何一步失败静默跳过——
/// 清理是防膨胀的兜底，不该反过来打断构建，更不该因此丢掉别的记录。
fn cleanup_history(base: &Path, limits: &Limits) {
    let Ok(entries) = std::fs::read_dir(base) else { return };
    let mut jobs: Vec<(PathBuf, Option<std::time::SystemTime>)> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir() && p.file_name().map(|n| n != "pending").unwrap_or(false))
        .map(|p| {
            let mtime = history_dir_mtime(&p);
            (p, mtime)
        })
        .collect();
    // 新的在前；mtime 拿不到的排最后（最可能被清）。
    jobs.sort_by_key(|b| std::cmp::Reverse(b.1));

    // 「进行中」豁免（reviewer m2）：判据在 `is_recently_active`（与界面「清理」按钮同一份）。
    let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(limits.keep_days * 86400);
    for (idx, (path, mtime)) in jobs.iter().enumerate() {
        if is_recently_active(*mtime) {
            continue;
        }
        let stale_by_age = mtime.map(|t| t < cutoff).unwrap_or(false);
        let stale_by_count = idx >= limits.keep_recent_jobs;
        if stale_by_age || stale_by_count {
            let _ = std::fs::remove_file(path.join(BUILD_LOG_FILE));
        }
    }

    // 总量上界：仍然超限 ⇒ 从最老开始删正文；还不够 ⇒ 整目录删（更老的先走）。
    let total: u64 = jobs.iter().map(|(p, _)| dir_size(p)).sum();
    if total <= limits.history_total_bytes {
        return;
    }
    let mut excess = total - limits.history_total_bytes;
    for (path, mtime) in jobs.iter().rev() {
        if excess == 0 {
            break;
        }
        if is_recently_active(*mtime) {
            continue;
        }
        let log = path.join(BUILD_LOG_FILE);
        let size = std::fs::metadata(&log).map(|m| m.len()).unwrap_or(0);
        if size > 0 && std::fs::remove_file(&log).is_ok() {
            excess = excess.saturating_sub(size);
        }
    }
    if excess > 0 {
        for (path, mtime) in jobs.iter().rev() {
            if excess == 0 {
                break;
            }
            if is_recently_active(*mtime) {
                continue;
            }
            let size = dir_size(path);
            if std::fs::remove_dir_all(path).is_ok() {
                excess = excess.saturating_sub(size);
            }
        }
    }
}

/// 目录总字节数（递归）。`pub(crate)`：`ui::history_manage` 的回收站列表端点复用它算每条
/// 记录的体积，不重新发明一份（同一件事两处各写一遍迟早分叉）。
pub(crate) fn dir_size(path: &Path) -> u64 {
    let mut total = 0;
    if let Ok(entries) = std::fs::read_dir(path) {
        for e in entries.filter_map(|e| e.ok()) {
            let p = e.path();
            if p.is_dir() {
                total += dir_size(&p);
            } else if let Ok(m) = e.metadata() {
                total += m.len();
            }
        }
    }
    total
}

/// 「这个历史目录还在被写吗」——**唯一的判据**，自动回收（`cleanup_history`）与界面上的
/// 「清理」按钮（[`cleanup_log_bodies`]）共用同一份。
///
/// 取 `meta.json` 的 mtime（拿不到退目录 mtime）比 `now - ACTIVE_GRACE` 新即视为活跃。
/// ⚠️ 豁免窗口取 1 小时：一次远程构建（含 10GiB 级同步）实测上限在小时量级，超过它还没动静
/// 的目录不算活跃。**不能删正在写的 `build.log`**——fd 会继续往 unlinked inode 写，
/// 静默且不置 truncated，比不清理更糟（reviewer m2 的现场）。
fn is_recently_active(mtime: Option<std::time::SystemTime>) -> bool {
    const ACTIVE_GRACE: std::time::Duration = std::time::Duration::from_secs(3600);
    mtime.is_some_and(|t| t > std::time::SystemTime::now() - ACTIVE_GRACE)
}

/// 历史目录的 mtime：优先 `meta.json`（目录 mtime 在子文件增删时漂移，meta 才代表"最后一次
/// 活动"），拿不到退目录本身。
fn history_dir_mtime(dir: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(dir.join(META_FILE))
        .or_else(|_| std::fs::metadata(dir))
        .and_then(|m| m.modified())
        .ok()
}

/// 历史占用的真实值 + 自动回收的三条上限（`GET /api/history/usage`）。
///
/// 🔴 上限**从 `Limits` 现取**，不在 UI 侧另写一份常量：两份迟早分叉，而分叉的表现是
/// 「页面说还能放，实际已经被回收了」——用户据此判断要不要清理，得到的是错的。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryUsage {
    pub total_bytes: u64,
    /// `build.log` 正文占的部分（「清理」按钮能回收的就是它）。
    pub log_bytes: u64,
    pub job_count: usize,
    pub pending_count: usize,
    pub limit_bytes: u64,
    pub limit_jobs: usize,
    pub limit_days: u64,
}

/// `~/.forge/history/` 的占用。**base 由调用方给**（UI server 用 `state.home`——
/// 生产就是 `~/.forge`，测试是临时目录；这里自己去算 `$HOME` 会让那条路径不可测）。
/// 目录不存在 ⇒ 全 0（不是错误：没跑过构建）。
pub fn history_usage(history_base: &Path) -> HistoryUsage {
    usage_of(history_base, &Limits::default())
}

fn usage_of(base: &Path, limits: &Limits) -> HistoryUsage {
    let mut usage = HistoryUsage {
        total_bytes: 0,
        log_bytes: 0,
        job_count: 0,
        pending_count: 0,
        limit_bytes: limits.history_total_bytes,
        limit_jobs: limits.keep_recent_jobs,
        limit_days: limits.keep_days,
    };
    let Ok(entries) = std::fs::read_dir(base) else {
        return usage;
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if path.file_name().map(|n| n == crate::ui::history_manage::TRASH_DIR_NAME).unwrap_or(false) {
            // 回收站不计入「历史占用」——它有自己的独立占用口径（`GET /api/trash` 的
            // `bytes`），混进这里会让「历史 X GB」和「回收站 Y GB」加起来对不上账。
            continue;
        }
        if path.file_name().map(|n| n == "pending").unwrap_or(false) {
            // pending/ 下每个 runId 目录都算一份记录（与 `list_jobs` 的口径一致：
            // 左栏列得出来的就计入占用，否则"占用很小"和"我们没数它"同形）。
            if let Ok(runs) = std::fs::read_dir(&path) {
                for run in runs.filter_map(|e| e.ok()) {
                    if !run.path().is_dir() {
                        continue;
                    }
                    usage.pending_count += 1;
                    usage.total_bytes += dir_size(&run.path());
                    usage.log_bytes += file_len(&run.path().join(BUILD_LOG_FILE));
                }
            }
            continue;
        }
        usage.job_count += 1;
        usage.total_bytes += dir_size(&path);
        usage.log_bytes += file_len(&path.join(BUILD_LOG_FILE));
    }
    usage
}

fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// 界面「清理」按钮的动作报告。
#[derive(Debug, Clone, Serialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CleanupReport {
    /// 被删掉正文的 `build.log` 个数。
    pub removed_logs: usize,
    /// 回收的字节数（删成功后按实际大小累计）。
    pub freed_bytes: u64,
    /// 因为「看起来还在跑」而跳过的目录数——**不是失败**，是刻意不动（见 `is_recently_active`）。
    pub skipped_active: usize,
}

/// 界面「清理」：**只删 `build.log` 正文**，`meta.json` / `events.ndjson` 一行不少。
///
/// 为什么不删整目录：左栏历史不能凭空少一行（少一行和"没构建过"同形，SPEC S6 的既定口径）。
/// 为什么不看 `keep_recent`/`keep_days`：这两个是**后台自动回收**的策略（悄悄删），而按钮是
/// 用户明确要求"腾空间"——两个意图不同，判据也不同。唯一的共同约束是"别碰正在跑的"。
/// `history_base` 与 [`history_usage`] 同一约定（由调用方给，生产传 `~/.forge/history`）。
pub fn cleanup_log_bodies(history_base: &Path) -> CleanupReport {
    cleanup_logs_of(history_base)
}

fn cleanup_logs_of(base: &Path) -> CleanupReport {
    let mut report = CleanupReport::default();
    let Ok(entries) = std::fs::read_dir(base) else {
        return report;
    };
    let mut dirs: Vec<PathBuf> = Vec::new();
    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if path.file_name().map(|n| n == crate::ui::history_manage::TRASH_DIR_NAME).unwrap_or(false) {
            // 不清回收站里的 build.log——那些记录已经被明确删除，用户可能还想在撤销窗口内
            // 完整还原；「清理日志正文」不该替回收站做减法（两个功能的意图不一样）。
            continue;
        }
        if path.file_name().map(|n| n == "pending").unwrap_or(false) {
            if let Ok(runs) = std::fs::read_dir(&path) {
                dirs.extend(runs.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.is_dir()));
            }
            continue;
        }
        dirs.push(path);
    }
    for dir in dirs {
        if is_recently_active(history_dir_mtime(&dir)) {
            report.skipped_active += 1;
            continue;
        }
        let log = dir.join(BUILD_LOG_FILE);
        let size = file_len(&log);
        if size == 0 {
            continue;
        }
        // 删不掉（权限/竞态）不报错也不计入——报告里的数字必须是真的回收量，
        // 报一个"以为删了"的数比不报更糟（用户据此判断空间够不够）。
        if std::fs::remove_file(&log).is_ok() {
            report.removed_logs += 1;
            report.freed_bytes += size;
        }
    }
    report
}

/// 跨模块（cli/attach.rs、cli/run.rs）与内部的 sink 测试支持：装一个**本线程私有**的
/// sink 实例（临时目录），线程本地 override 让 `event_file_sink()` 返回它——并行测试
/// 线程互不可见，不需要任何锁。生产代码不许调用。
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

    pub(crate) fn temp_base(name: &str) -> PathBuf {
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "forge-client-test-file_sink-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// RAII：drop 时摘掉本线程的 override——同一个测试线程被复用时不残留上一个测试的
    /// sink（残留会把后续测试的事件写进已删除的临时目录）。
    pub(crate) struct OverrideGuard;
    impl Drop for OverrideGuard {
        fn drop(&mut self) {
            LOCAL_BRANCH.with(|c| c.set(false));
            TEST_OVERRIDE.with(|c| *c.borrow_mut() = None);
        }
    }

    thread_local! {
        /// 本线程要不要走「发到线程本地」那条分支——由 [`install`] 打开，
        /// [`sink_slot`] 读它。
        static LOCAL_BRANCH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// [`sink_slot`] 的挂点：本线程开了局部分支时返回"把 sink 挂到本线程"的入口。
    pub(super) fn local_slot() -> Option<LocalSlot> {
        LOCAL_BRANCH.with(|c| c.get()).then_some(LocalSlot)
    }

    pub(super) struct LocalSlot;

    impl LocalSlot {
        pub(super) fn set(self, sink: &'static EventFileSink) {
            TEST_OVERRIDE.with(|c| *c.borrow_mut() = Some(sink));
        }
    }

    /// 🔴 **薄封装**：直接跑生产的 [`init_with_base`]，不复制它的任何逻辑。
    ///
    /// 这与 2026-09-11 之前的形态是**有意相反**的：那时这里把初始化逻辑整份抄了一遍
    /// （自己建状态、自己读回旧 meta、自己发线程本地），代价是生产那份零覆盖——reviewer
    /// 把生产里「先写者胜」改成 `if false`，本文件的 18 条用例照样全绿。现在两份只有
    /// 一个差异点（`sink_slot` 选哪个实例），而那个差异被显式写在生产代码里；
    /// 同一个 mutation 今天会让 3 条红（本机实测）。
    ///
    /// 覆盖边界（如实写清，别把它读成"生产路径全覆盖"）：这里走的是 `init_with_base`，
    /// **不含** `init_pending`/`init_for_job` 里那两行前置（`history_base()` 取路径、
    /// `cleanup_history` 清理）——那两行由 `tests/pending_meta_argv.rs` 用真二进制端到端覆盖。
    fn install(
        base: &Path,
        run_id: &str,
        job_id: Option<&str>,
        limits: Limits,
        invocation: Invocation<'_>,
    ) -> OverrideGuard {
        LOCAL_BRANCH.with(|c| c.set(true));
        super::init_with_base(base, run_id, job_id, limits, invocation)
            .expect("临时 base 上初始化不该失败");
        OverrideGuard
    }

    /// run 场景：pending 目录（`base/pending/<runId>/`）。
    pub(crate) fn init_pending_in(base: &Path, run_id: &str) -> OverrideGuard {
        install(base, run_id, None, Limits::default(), Invocation::none())
    }

    /// run 场景 + 两个非事件字段（`forge_argv` / `invocation_id`）——`forge run` 的调用形态。
    pub(crate) fn init_pending_with_in(
        base: &Path,
        run_id: &str,
        invocation: Invocation<'_>,
    ) -> OverrideGuard {
        install(base, run_id, None, Limits::default(), invocation)
    }

    /// 自带自定义 Limits 的 install（上界测试塞极小值用）。
    /// 不记录 [`Invocation`]（这两个字段与上界无关，需要它们的测试走 `init_pending_with_in`）。
    pub(crate) fn install_with_limits(
        base: &Path,
        run_id: &str,
        job_id: Option<&str>,
        limits: Limits,
    ) -> OverrideGuard {
        install(base, run_id, job_id, limits, Invocation::none())
    }

    /// attach 场景：直接落在 job 目录（`base/<jobId>/`）。
    pub(crate) fn init_job_in(base: &Path, run_id: &str, job_id: &str) -> OverrideGuard {
        install(base, run_id, Some(job_id), Limits::default(), Invocation::none())
    }

    /// job 目录里的 build.log 路径（断言用）。
    pub(crate) fn build_log_path_in(base: &Path, job_id: &str) -> PathBuf {
        base.join(job_id).join(BUILD_LOG_FILE)
    }

    /// 当前线程的 override sink（拿到实例好直接调 write/内部字段断言）。
    pub(crate) fn current() -> &'static EventFileSink {
        TEST_OVERRIDE.with(|c| *c.borrow()).expect("先调用 init_*_in 安装 override")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ide::events::{
        ArtifactCompletedEvent, ArtifactMode, CompletedEvent, ContextEvent, ErrorEvent,
        JobSubmittedEvent, LogEvent, LogSource, RunnerAllocatedEvent, SessionStartedEvent,
        SyncCompletedEvent, SyncMode, SyncProgressEvent,
    };
    use std::sync::atomic::AtomicUsize;

    static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

    /// 测试里给 [`super::Stamp::At`] 用的固定时刻——**不用 `now()`**，
    /// 这样"戳里是什么"这件事在断言里是确定的（与"现在"相关的判据由
    /// `live_entry_writes_local_time_into_build_log` 那条专门的用例负责）。
    const TEST_STAMP_MS: u64 = 1_700_000_000_000;

    fn temp_base(name: &str) -> PathBuf {
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "forge-client-test-file_sink-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_events() -> Vec<IdeEvent> {
        vec![
            IdeEvent::SessionStarted(SessionStartedEvent {
                protocol_version: 1,
                client_version: "test".into(),
                cwd: "/ws/app".into(),
                command: vec!["./gradlew".into(), ":app:assembleDebug".into()],
            }),
            IdeEvent::Context(ContextEvent {
                project: "acme-app".into(),
                workspace_tag: Some("ws_x".into()),
                git_head: Some("abc".into()),
                dirty: true,
            }),
            IdeEvent::JobSubmitted(JobSubmittedEvent {
                job_id: "job_t1".into(),
                status: JobStatus::Waiting,
                workspace_queue_position: Some(0),
                runner_queue_position: None,
                eta_seconds: None,
            }),
            IdeEvent::Completed(CompletedEvent {
                job_id: Some("job_t1".into()),
                job_status: TerminalJobStatus::Succeeded,
                exit_code: 0,
                duration_ms: 100,
            }),
        ]
    }

    /// 🔴 绊线（reviewer）：fast_local_seq（ui/mod.rs）依赖信封序列化后以
    /// {"localSeq": 开头（serde 按声明顺序）。现有 envelope 测试用 Value 索引断言、
    /// 与字段顺序无关，钉不住——将来有人给 Envelope 调字段序（一次无害的重构）
    /// 会让 fast_local_seq 全返回 None ⇒ unwrap_or(0) ⇒ resume 时 0 <= last
    /// 每行静默跳掉。这条让当场红。
    #[test]
    fn envelope_starts_with_localseq_for_fast_extraction() {
        let ev = IdeEvent::Completed(CompletedEvent {
            job_id: Some("job_x".into()),
            job_status: TerminalJobStatus::Succeeded,
            exit_code: 0,
            duration_ms: 1,
        });
        let line = serde_json::to_string(&Envelope {
            local_seq: 5,
            recv_at_ms: 1,
            invocation_id: "sess",
            event: &ev,
        })
        .unwrap();
        assert!(
            line.starts_with("{\"localSeq\":"),
            "信封字节形状被改动——fast_local_seq 依赖这个前缀做廉价提取"
        );
    }

    /// 信封形态：外层四字段 + 原样 event；信封不进 ideEvent.json 校验范围（协议零改动）。
    #[test]
    fn envelope_wraps_event_without_touching_it() {
        let ev = IdeEvent::SyncCompleted(SyncCompletedEvent {
            job_id: "job_x".into(),
            mode: SyncMode::Incremental,
            files: 1,
            bytes: 2,
            duration_ms: 3,
            throughput_bytes_per_second: 4.0,
        });
        let env = Envelope {
            local_seq: 17,
            recv_at_ms: 1788000000000,
            invocation_id: "sess_1",
            event: &ev,
        };
        let v: serde_json::Value = serde_json::to_value(&env).unwrap();
        assert_eq!(v["localSeq"], 17);
        assert_eq!(v["recvAtMs"], 1788000000000u64);
        assert_eq!(v["invocationId"], "sess_1");
        // event 字段与裸事件序列化逐值一致——信封只是外层壳，协议类型一个字节不动。
        assert_eq!(v["event"], serde_json::to_value(&ev).unwrap());
        assert_eq!(v["event"]["event"], "sync_completed");
    }

    /// 完整生命周期（SPEC S5）：pending → 事件落盘 → promote → attach 追加。
    /// localSeq 全文件单调、meta 被事件派生、镜像日志保留原始 ANSI。
    #[test]
    fn lifecycle_pending_promote_and_attach_append() {
        let base = temp_base("lifecycle");

        // ① pending：写 session_started + context + job_submitted（暂不 promote）。
        let _g1 = test_support::init_pending_in(&base, "sess_run1");
        let sink = test_support::current();
        let events = sample_events();
        sink.write(&events[0]);
        sink.write(&events[1]);
        sink.write(&events[2]);

        let pending_dir = base.join("pending").join("sess_run1");
        assert!(pending_dir.join(EVENTS_FILE).exists(), "pending 目录应有 events.ndjson");
        let meta_raw = std::fs::read_to_string(pending_dir.join(META_FILE)).unwrap();
        let meta: serde_json::Value = serde_json::from_str(&meta_raw).unwrap();
        assert_eq!(meta["project"], "acme-app");
        assert_eq!(meta["cwd"], "/ws/app");
        assert_eq!(meta["command"], serde_json::json!(["./gradlew", ":app:assembleDebug"]));
        assert_eq!(meta["workspaceTag"], "ws_x");
        assert_eq!(meta["childState"], "waiting");
        assert_eq!(meta["jobId"], "job_t1");
        assert!(meta["startedAt"].as_u64().is_some(), "首条事件应记 startedAt");

        // ② promote：目录改名，fd 不丢（继续写同一个 inode）。
        promote_to_job("job_t1").unwrap();
        let job_dir = base.join("job_t1");
        assert!(job_dir.join(EVENTS_FILE).exists(), "promote 后 events 在 job 目录");
        assert!(!pending_dir.exists(), "pending 目录已改名走");
        sink.write(&events[3]); // promote 后继续写——一行不丢

        // ③ attach 追加（新 invocation）：镜像一条带 ANSI 的日志行。
        let _g2 = test_support::init_job_in(&base, "sess_run2", "job_t1");
        let sink2 = test_support::current();
        sink2.append_build_log("\x1b[32mraw ansi line\x1b[0m", Stamp::At(TEST_STAMP_MS));

        let raw = std::fs::read_to_string(job_dir.join(EVENTS_FILE)).unwrap();
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 4, "pending 3 条 + promote 后 1 条 = 4 行");
        let parsed: Vec<serde_json::Value> =
            lines.iter().map(|l| serde_json::from_str(l).unwrap()).collect();
        // localSeq 全文件单调（0 起文件行号），跨 invocation 不重置。
        for (i, v) in parsed.iter().enumerate() {
            assert_eq!(v["localSeq"], i as u64, "localSeq 应为文件内行号 {i}");
        }
        assert_eq!(parsed[0]["invocationId"], "sess_run1");
        // 镜像日志在 build.log 且保留原始 ANSI。
        // ⚠️ 行首**多了**一个本机时区戳（`stamp_line` 是唯一加戳处）——所以这里断言的是
        //    「戳之外的部分逐字保留」，**不是**整行等于输入（那条断言在加戳之后必假）。
        let log = std::fs::read_to_string(job_dir.join(BUILD_LOG_FILE)).unwrap();
        let (prefix, body) = log.split_once("] ").expect("这一行必须带 [HH:MM:SS] 前缀");
        assert!(prefix.starts_with('[') && prefix.len() == 9, "前缀形状: {prefix:?}");
        assert_eq!(body, "\x1b[32mraw ansi line\x1b[0m\n", "戳之外必须逐字保留原始 ANSI: {log:?}");
        // meta.json 被 attach 读回（append-only 汇聚，project 不丢），promote 后写的
        // completed 已进 meta。
        let meta: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(job_dir.join(META_FILE)).unwrap()).unwrap();
        assert_eq!(meta["project"], "acme-app");
        assert_eq!(meta["jobId"], "job_t1");
        assert_eq!(meta["status"], "succeeded");
        assert_eq!(meta["exitCode"], 0);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 🔴 **回归（2026-09-16 reviewer 实测出来的真实退化，`dd8994fa` 引入、已进 main）**：
    /// `promote_to_job` 为了在 Windows 上能改名，会**先把本进程在该目录里的句柄全关掉**；
    /// rename 失败时若不用 [`SinkState::restore_events_handle`] 开回去，`events_file` 就留在
    /// `None`，而 `write()` 遇到它是 `note_failure` + **直接 return** ⇒ **这次构建之后的所有事件
    /// 都不再落盘**（连 build.log 的进度行都没有），且提示是**温的**（计数 + 只在第一次打一行 ⚠）。
    ///
    /// reviewer 的对照读数：只关不恢复 `before=163 after=163`（完全停摆）；加回滚三行
    /// `before=163 after=326`（链路保住）。本条测试就是那个判据的自动化版本。
    ///
    /// **造失败的办法：让 job_id 超长**——`rename` 必然失败（两个平台都失败，只是错误码不同，
    /// 所以断言只要求 `is_err()`，**不 pin 具体错误码**，否则这条测试会变成平台断言）。
    ///
    /// 🔴 **这条是那个不变量【唯一】的防线，动它之前先读这段**（reviewer 2026-09-16 的 mutation：
    /// 删掉两处 `restore_events_handle()` ⇒ **全仓只有这一条红**，且红在 `lines().count() == 2`
    /// 上，不是前面那句 `is_err()`）。⇒ **删掉它、或把那条计数断言放宽，这道防线就归零了，
    /// 没有第二条补位**（§㊸ 的下一层：覆盖"够不够"和"每条各自的判别力"是两件事）。
    #[test]
    fn promote_failure_keeps_writing_events_into_pending() {
        let base = temp_base("promote-fail");
        let _g = test_support::init_pending_in(&base, "sess_pf");
        let sink = test_support::current();
        let events = sample_events();
        sink.write(&events[0]);

        let long_job_id = "j".repeat(300);
        assert!(
            promote_to_job(&long_job_id).is_err(),
            "超长 jobId 居然改名成功了——那这条测试没有判别力，先修测试再修代码"
        );

        // 失败之后事件必须**继续**写进 pending。这一行就是那个退化的判据。
        sink.write(&events[1]);
        let pending_events = base.join("pending").join("sess_pf").join(EVENTS_FILE);
        let raw = std::fs::read_to_string(&pending_events).unwrap();
        assert_eq!(
            raw.lines().count(),
            2,
            "promote 失败后事件仍须继续写进 pending（只关句柄不恢复 = 这次之后完全停摆）；\
             文件在 {}",
            pending_events.display()
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 🔴 **不变量（2026-09-16）**：`build.log.lock` **不许建在 pending 目录里**。
    ///
    /// 这是那条 Windows 缺陷的判据，而且**两平台都能判**（所以它比"在 Windows 上跑一遍"更耐用）。
    /// 机制：Windows 上"目录里有任何开着的句柄就改不了名"，而 `fd_lock` 的 guard 需要 `'static`
    /// ⇒ 只能 `Box::leak` 那个 `RwLock<File>`，而 **leak 出去的 `File` 永远关不掉**
    /// （`into_inner` 要所有权，`Box::leak` 之后我们只有 `&'static mut`）。
    /// ⇒ 一旦锁文件在 pending 目录里被建出来，那个目录就**永远**改不了名了。
    ///
    /// 🔴 **本注释的上一版把"生产会走到这条路"写成了事实，那是错的**（qa 2026-09-16 顶回来的；
    /// 现场与决定性行号见 `append_build_log_locked` 里那段更正）：`forge run` 的 sync 排在
    /// submit/promote **之后** ⇒ pending 阶段根本不会开 build.log ⇒ **今天 `is_job_dir` 恒为
    /// true，这道守卫没有正在生效的路径**。它留着的价值是"一行 if 换一个结构不变量"。
    ///
    /// ⚠️ 所以这条测试用的是**合成写入**（下面那句 `append_build_log("BEFORE PROMOTE")`）：
    /// **它测的不是"生产会走到那里"，是"走到了也不许建"**——两个不同的命题，
    /// 别把这条绿读成"生产上验过"。
    /// POSIX 不理会已打开的 fd，所以"锁文件建在 pending 里"在 macOS/Linux 上不会让任何测试变红
    /// ⇒ 只能靠这条**结构断言**兜住（不看平台行为差异，只看"锁文件在不在那个目录里"）。
    ///
    /// 🔴 **这条是那个不变量【唯一】的防线，动它之前先读这段**（reviewer 2026-09-16 的 mutation：
    /// 把 `if state.is_job_dir` 改成 `if true` ⇒ **全仓只有这一条红**，且红在下面那句"不许出现
    /// `build.log.lock`"上，不是前面那句"build.log 存在"）。⇒ **删掉它，这道防线就归零**。
    #[test]
    fn build_log_lock_file_is_never_created_in_the_pending_dir() {
        let base = temp_base("lock-placement");
        let _g = test_support::init_pending_in(&base, "sess_lp");
        let sink = test_support::current();

        sink.append_build_log("BEFORE PROMOTE", Stamp::At(TEST_STAMP_MS));
        let pending_dir = base.join("pending").join("sess_lp");
        assert!(
            pending_dir.join(BUILD_LOG_FILE).exists(),
            "前提没成立：promote 之前 build.log 应当已经真的被打开过（否则这条测试测不到那个场景）"
        );
        assert!(
            !pending_dir.join(BUILD_LOG_LOCK_FILE).exists(),
            "pending 目录里不许出现 {} —— 它的句柄永远关不掉，会在 Windows 上把改名钉死",
            BUILD_LOG_LOCK_FILE
        );

        promote_to_job("job_lp").unwrap();
        sink.append_build_log("AFTER PROMOTE", Stamp::At(TEST_STAMP_MS));
        let job_dir = base.join("job_lp");
        assert!(
            job_dir.join(BUILD_LOG_LOCK_FILE).exists(),
            "进了 job 目录就必须有锁（镜像判重靠它）"
        );
        // 判据是"promote 前后都要写进**同一份** build.log（改名不换文件）"——
        // 逐字比输入已不再是有效形态（行首现在带戳，见 `stamp_line`），
        // 改成"两行都在、且各自只有一行"，语义不变。
        let log = std::fs::read_to_string(job_dir.join(BUILD_LOG_FILE)).unwrap();
        assert_eq!(log.lines().count(), 2, "promote 前后各该一行: {log:?}");
        assert!(
            log.contains("BEFORE PROMOTE") && log.contains("AFTER PROMOTE"),
            "promote 前后都要写进同一份 build.log（改名不换文件）: {log:?}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 阶段 0.1：两个**非事件来源**字段（`forgeArgv` / `invocationId`）由 init 接口写入。
    /// 它们是 JobMeta「全部派生自事件」这条纪律的**唯一**例外（理由写在字段注释里）。
    ///
    /// 三个方向都钉住：写进去的样子、**不传时字段根本不出现**（旧记录的形状，读方靠字段
    /// 缺席走兜底）、以及一条事件都不发时它们也在（证明它们不走事件流）。
    #[test]
    fn invocation_fields_are_written_by_init_and_absent_when_not_passed() {
        let base = temp_base("invocation-fields");
        let argv = vec!["run".to_string(), "--task".to_string(), "export-ipa".to_string()];
        let _g = test_support::init_pending_with_in(
            &base,
            "sess_pre1",
            Invocation { forge_argv: &argv, invocation_id: Some("sess_pre1") },
        );
        let pending = base.join("pending").join("sess_pre1");
        let meta: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(pending.join(META_FILE)).unwrap()).unwrap();
        assert_eq!(meta["forgeArgv"], serde_json::json!(["run", "--task", "export-ipa"]));
        assert_eq!(meta["invocationId"], "sess_pre1");
        assert!(
            std::fs::read_to_string(pending.join(EVENTS_FILE)).unwrap().is_empty(),
            "这条用例里一条事件都没有——两个字段仍然要在 meta 里"
        );

        let _g2 = test_support::init_pending_in(&base, "sess_plain");
        let plain =
            std::fs::read_to_string(base.join("pending").join("sess_plain").join(META_FILE)).unwrap();
        assert!(!plain.contains("forgeArgv"), "不传时字段不该出现（旧记录就是这个形状）: {plain}");
        assert!(!plain.contains("invocationId"), "不传时字段不该出现: {plain}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// **先写者胜**：同一个 history 目录被第二次 init 时，两个非事件字段一个字都不改。
    /// 这是 `forge attach` 续写同一个 job 时的实际形态——重跑要重放的是**当初那条命令**，
    /// 不是后来那次 attach 的命令行。
    #[test]
    fn second_init_does_not_overwrite_recorded_invocation() {
        let base = temp_base("invocation-first-wins");
        let first = vec!["run".to_string(), "./gradlew".to_string(), "assembleDebug".to_string()];
        let second = vec!["attach".to_string(), "job_x".to_string()];
        {
            let _g1 = test_support::init_pending_with_in(
                &base,
                "sess_run1",
                Invocation { forge_argv: &first, invocation_id: Some("sess_run1") },
            );
        }
        {
            let _g2 = test_support::init_pending_with_in(
                &base,
                "sess_run1",
                Invocation { forge_argv: &second, invocation_id: Some("sess_run2") },
            );
        }
        let meta: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(base.join("pending").join("sess_run1").join(META_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(meta["forgeArgv"], serde_json::json!(["run", "./gradlew", "assembleDebug"]));
        assert_eq!(meta["invocationId"], "sess_run1", "第二个 init 不得改写原记录的 runId");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `forge attach` 的真实路径：promote 到 job 目录之后 attach 打开同一个目录追加，
    /// 原记录的 `forgeArgv` / `invocationId` 必须一个字节不变（否则重跑会重放 attach 的命令行）。
    #[test]
    fn attach_appending_to_promoted_job_keeps_forge_argv() {
        let base = temp_base("invocation-attach");
        let argv = vec!["run".to_string(), "--tag".to_string(), "macos".to_string()];
        let _g1 = test_support::init_pending_with_in(
            &base,
            "sess_run1",
            Invocation { forge_argv: &argv, invocation_id: Some("sess_run1") },
        );
        promote_to_job("job_keep").unwrap();
        // attach：新的 invocation、**不传** Invocation（`init_for_job` 的形态）。
        let _g2 = test_support::init_job_in(&base, "sess_attach2", "job_keep");
        let meta: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(base.join("job_keep").join(META_FILE)).unwrap())
                .unwrap();
        assert_eq!(meta["forgeArgv"], serde_json::json!(["run", "--tag", "macos"]));
        assert_eq!(meta["invocationId"], "sess_run1");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 旧记录（没有这两个字段）继续能读——`serde(default)` 的意义在这里，而读方的兜底
    /// （`ui::rerun` 的 `["run", …command]`）不在这里回填：**回填会把推断值写成事实**。
    #[test]
    fn legacy_meta_without_invocation_fields_still_parses_and_is_not_backfilled() {
        let base = temp_base("invocation-legacy");
        let dir = base.join("job_legacy");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(META_FILE),
            r#"{"jobId":"job_legacy","cwd":"/ws/app","command":["./gradlew",":app:assembleDebug"],"status":"succeeded"}"#,
        )
        .unwrap();
        let _g = test_support::init_job_in(&base, "sess_new", "job_legacy");
        let raw = std::fs::read_to_string(dir.join(META_FILE)).unwrap();
        assert!(!raw.contains("forgeArgv"), "旧记录不该被回填出一个 forgeArgv: {raw}");
        let meta: JobMeta = serde_json::from_str(&raw).unwrap();
        assert!(meta.forge_argv.is_empty());
        assert!(meta.invocation_id.is_none());
        assert_eq!(meta.command, vec!["./gradlew", ":app:assembleDebug"], "旧字段一个不少");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `[forge]` 进度行（阶段 2B）：同步/分配/产物/错误各写一行进 build.log，**并且**同步进度
    /// 受节流约束（这是它不刷屏的唯一保证）。
    #[test]
    fn forge_progress_lines_land_in_build_log_with_sync_throttling() {
        let base = temp_base("forge-lines");
        let _g = test_support::init_pending_in(&base, "sess_lines");
        let sink = test_support::current();
        let log = base.join("pending").join("sess_lines").join(BUILD_LOG_FILE);
        let read_log = || std::fs::read_to_string(&log).unwrap_or_default();

        // ① 分配 runner / 产物 / 错误：一条一行，不需要节流。
        sink.write(&IdeEvent::RunnerAllocated(RunnerAllocatedEvent {
            job_id: "job_x".into(),
            runner_id: "run_1".into(),
            runner_name: "runner-a".into(),
        }));
        sink.write(&IdeEvent::ArtifactCompleted(ArtifactCompletedEvent {
            job_id: "job_x".into(),
            index: 0,
            name: "app.apk".into(),
            relative_path: "app.apk".into(),
            local_path: "/tmp/app.apk".into(),
            mode: ArtifactMode::Delta,
            bytes_transferred: 1024,
            saved_bytes: 0,
            sha256: "0".repeat(64),
        }));
        sink.write(&IdeEvent::Error(ErrorEvent {
            job_id: Some("job_x".into()),
            stage: "sync".into(),
            code: "INFRA".into(),
            message: "连接中断".into(),
            retryable: true,
            exit_code: 3,
        }));
        let text = read_log();
        assert!(text.contains("[forge] 已分配 runner：runner-a（run_1）"), "{text}");
        assert!(text.contains("[forge] 产物：app.apk"), "{text}");
        assert!(text.contains("[forge] 错误（INFRA）：连接中断"), "{text}");

        // ② 同步进度：连续三条 10% 级别的推进里，只有达到阈值的那条会落行。
        let progress = |sent: u64| {
            IdeEvent::SyncProgress(SyncProgressEvent {
                job_id: "job_x".into(),
                phase: "sync".into(),
                mode: Some(SyncMode::Incremental),
                bytes_sent: sent,
                bytes_total: 1000,
                elapsed_ms: 100,
                throughput_bytes_per_second: 10.0,
                eta_ms: None,
            })
        };
        let before = read_log().lines().filter(|l| l.contains("同步中")).count();
        sink.write(&progress(10)); // 1%
        sink.write(&progress(20)); // 2%：与上次只差 1，且距上次 0ms ⇒ 不该写
        sink.write(&progress(50)); // 5%：仍不该写
        let after_small = read_log().lines().filter(|l| l.contains("同步中")).count();
        assert_eq!(after_small, before + 1, "小幅推进必须被节流掉: {}", read_log());
        sink.write(&progress(200)); // 20%：跨过 10 个百分点 ⇒ 该写
        let after_jump = read_log().lines().filter(|l| l.contains("同步中")).count();
        assert_eq!(after_jump, before + 2, "跨 10 个百分点应该写一行: {}", read_log());
        assert!(read_log().contains("同步中 20%"), "{}", read_log());

        // ③ 不产出行的事件类型：log/status 不该被写成 `[forge]` 行（真实输出已经在日志里）。
        let lines_before = read_log().lines().count();
        sink.write(&IdeEvent::Log(LogEvent {
            job_id: Some("job_x".into()),
            source: LogSource::Runner,
            transport: None,
            stream: crate::ide::events::LogStream::Stdout,
            seq: 1,
            line: "BUILD SUCCEEDED".into(),
        }));
        assert_eq!(read_log().lines().count(), lines_before, "log 事件不该产生 [forge] 行");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `bytes_total == 0` 那条分支（`checked_div(..).unwrap_or(0)`）：总量未知时百分比算 0
    /// ——既不能除零 panic，也不能把它当成 100% 触发一次假的"完成"行。reviewer 指出这一格
    /// 原先零覆盖，而它正是我修 clippy `manual_checked_ops` 时动过的那一行。
    #[test]
    fn sync_progress_with_unknown_total_reports_zero_percent() {
        let base = temp_base("forge-lines-zero-total");
        let _g = test_support::init_pending_in(&base, "sess_zero");
        let sink = test_support::current();
        sink.write(&IdeEvent::SyncProgress(SyncProgressEvent {
            job_id: "job_x".into(),
            phase: "sync".into(),
            mode: Some(SyncMode::Incremental),
            bytes_sent: 123,
            bytes_total: 0,
            elapsed_ms: 10,
            throughput_bytes_per_second: 0.0,
            eta_ms: None,
        }));
        let text = std::fs::read_to_string(base.join("pending").join("sess_zero").join(BUILD_LOG_FILE))
            .unwrap_or_default();
        assert!(text.contains("同步中 0%"), "总量未知时百分比必须是 0（不能除零、也不能算成 100%）: {text}");
        assert!(!text.contains("同步中 100%"), "不能把「总量未知」当成「已完成」: {text}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 🔴 attach 的镜像判据（阶段 2B 改）：**只写过 `[forge]` 行的 build.log 仍然算"没有远端
    /// 日志"**，attach 必须照常镜像。
    ///
    /// 老判据是"文件非空"——阶段 2B 起 `forge run` 会往 `build.log` 里写本机进度行，于是
    /// attach 会**静默不再镜像远端日志**：日志面板只剩本机那几行、构建输出一行看不到，
    /// 两边都不报错（这是本次改动最容易漏掉的一处）。
    #[test]
    fn build_log_with_only_forge_lines_still_counts_as_missing_remote_log() {
        let base = temp_base("forge-lines-mirror");
        let job = "job_lines";
        let dir = base.join(job);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join(BUILD_LOG_FILE);

        // 只有本机进度行 ⇒ 仍然"需要镜像"。
        std::fs::write(&log, "[forge] 同步完成（增量）：3 个文件 · 1.2 KB · 0.3s\n[forge] 已分配 runner：a（run_1）\n").unwrap();
        assert!(
            !build_log_nonempty_in(&base, job),
            "只有 [forge] 行时不该认为已有远端日志（否则 attach 静默不镜像）"
        );

        // 混进一行真实输出 ⇒ 认为已有远端日志（不重复镜像）。
        std::fs::write(&log, "[forge] 已分配 runner：a（run_1）\n> Task :app:assembleDebug\n").unwrap();
        assert!(build_log_nonempty_in(&base, job), "有真实输出时才算已有远端日志");

        // 🔴 2026-09-16 新增：runner 的 `[forge]` 行现在**带时间戳前缀**（它给每一行都打时间戳）。
        // 只认行首 `[forge]` 的话，这几行会被当成"真实构建输出" ⇒ 一次只产出这类行的构建会让
        // attach 静默不镜像（就是本条测的那个故障）。这里必须仍然判为"没有远端日志"。
        std::fs::write(
            &log,
            "[12:34:56] [forge] 计划容器 job-1 已启动，共 2 步\n[12:34:57] [forge] ▶ build[0] ./gradlew\n",
        )
        .unwrap();
        assert!(
            !build_log_nonempty_in(&base, job),
            "带时间戳的 [forge] 行同样是本机/runner 的进度行，不能当成远端构建输出"
        );

        // 带时间戳的**真实**输出仍然算内容（这一半是反例：别把整行都当进度行吞掉）。
        std::fs::write(&log, "[12:34:56] [forge] ▶ build[0] ./gradlew\n[12:34:58] > Task :app:assembleDebug\n").unwrap();
        assert!(build_log_nonempty_in(&base, job), "带时间戳的真实输出同样算已有远端日志");

        // 文件不存在 ⇒ 没有日志。
        std::fs::remove_file(&log).unwrap();
        assert!(!build_log_nonempty_in(&base, job));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `actionHint`（阶段 2B）：`Error` 事件按码写入提示，且**与 `errorCode` 同时出现**。
    /// 不可知的码不写（宁可没有提示，也不要编一条指向别处的建议）。
    #[test]
    fn error_event_writes_action_hint_next_to_the_code() {
        let base = temp_base("action-hint");
        let _g = test_support::init_pending_in(&base, "sess_hint");
        let sink = test_support::current();
        sink.write(&IdeEvent::Error(ErrorEvent {
            job_id: None,
            stage: "submit".into(),
            code: "BAD_TOKEN".into(),
            message: "token 无效".into(),
            retryable: false,
            exit_code: 2,
        }));
        let meta: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(base.join("pending").join("sess_hint").join(META_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(meta["errorCode"], "BAD_TOKEN");
        let hint = meta["actionHint"].as_str().expect("应按码写入提示");
        assert!(hint.starts_with("下一步：") && hint.contains("token"), "{hint}");

        // 同一个 sink 再写一条**不认识**的码：提示必须消失（不能留着上一条码的建议）。
        sink.write(&IdeEvent::Error(ErrorEvent {
            job_id: None,
            stage: "infra".into(),
            code: "SOME_FUTURE_CODE".into(),
            message: "未知".into(),
            retryable: false,
            exit_code: 1,
        }));
        let meta: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(base.join("pending").join("sess_hint").join(META_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(meta["errorCode"], "SOME_FUTURE_CODE");
        assert!(meta["actionHint"].is_null(), "不认识的码不该留提示: {meta}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `write_sync_files`：写进**当前历史目录**的 `sync-files.json`；sink 未装（或初始化失败）时
    /// 静默跳过——那是合法状态，不是错误（与 `append_build_log_line_live` 同一约定）。
    #[test]
    fn write_sync_files_lands_in_the_history_dir_and_is_a_noop_without_a_sink() {
        let base = temp_base("sync-files");
        let summary = serde_json::json!({
            "entries": [{"path": "a.txt", "op": "A", "bytes": 3}],
            "added": 1, "modified": 0, "deleted": 0, "truncated": false,
        });
        // 未装 sink 时不 panic、不落盘。
        write_sync_files(&summary);
        let _g = test_support::init_pending_in(&base, "sess_syncfiles");
        write_sync_files(&summary);
        let path = base.join("pending").join("sess_syncfiles").join(SYNC_FILES_FILE);
        let written: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written["entries"][0]["op"], "A");
        assert_eq!(written["added"], 1);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// meta 派生只认事件（SPEC S4「不另立真相源」）：completed → status/exitCode/finishedAt。
    #[test]
    fn meta_derives_terminal_fields_from_completed() {
        let mut meta = JobMeta::default();
        let mut finished_at_final = false;
        derive_meta(
            &mut meta,
            &mut finished_at_final,
            &IdeEvent::Completed(CompletedEvent {
                job_id: Some("job_x".into()),
                job_status: TerminalJobStatus::Failed,
                exit_code: 1,
                duration_ms: 5,
            }),
            12345,
        );
        assert_eq!(meta.status.as_deref(), Some("failed"));
        assert_eq!(meta.exit_code, Some(1));
        assert_eq!(meta.finished_at, Some(12345));
        assert_eq!(meta.child_state.as_deref(), Some("failed"));
    }

    /// log 事件不改 meta（性能护栏）：derive_meta 返回 false，否则每行日志重写一次 meta。
    #[test]
    fn log_events_do_not_dirty_meta() {
        let mut meta = JobMeta::default();
        let ev = IdeEvent::Log(crate::ide::events::LogEvent::client(
            crate::ide::events::LogStream::Stdout,
            1,
            "some gradle output",
        ));
        let mut finished_at_final = false;
        assert!(!derive_meta(&mut meta, &mut finished_at_final, &ev, 1));
        assert!(!finished_at_final, "log 事件连定稿状态都不该碰");
    }

    /// 🔴 失败纪律（SPEC S1）：写失败必须计数 + 置 truncated，绝不向上传播。
    /// 用「拿走文件句柄」注入 I/O 失败（chmod 对已打开 fd 无效，模拟不了）。
    #[test]
    fn write_failure_is_counted_and_marked_not_propagated() {
        let base = temp_base("failure");
        let _guard = test_support::init_pending_in(&base, "sess_fail");
        let sink = test_support::current();
        {
            let mut state = sink.inner.lock().unwrap();
            state.events_file = None; // 模拟 I/O 故障
        }
        let ev = IdeEvent::Completed(CompletedEvent {
            job_id: None,
            job_status: TerminalJobStatus::Succeeded,
            exit_code: 0,
            duration_ms: 0,
        });
        sink.write(&ev); // 必须不 panic、不返回错误
        sink.write(&ev);
        let state = sink.inner.lock().unwrap();
        assert!(state.meta.truncated, "写失败应置 truncated");
        assert!(sink.fail_count.load(Ordering::SeqCst) >= 2, "写失败应计数");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 上界（SPEC S6）：events.ndjson 超限即截断并置 truncated（极小 Limits 注入）。
    #[test]
    fn events_file_limit_truncates_and_marks() {
        let base = temp_base("limit");
        // 上界 200 字节 + 单条约 160 字节：前 1 条写成功、之后超限——保证测试真的
        // 覆盖了「先成功后截断」两段，而不是从头就写不进（那样测不到上界语义）。
        let limits = Limits { events_file_bytes: 200, ..Limits::default() };
        let _guard = test_support::install_with_limits(&base, "sess_lim", None, limits);
        let sink = test_support::current();
        let ev = IdeEvent::Context(ContextEvent {
            project: "x".repeat(30),
            workspace_tag: None,
            git_head: None,
            dirty: false,
        });
        let mut wrote = 0;
        for _ in 0..50 {
            let before = sink.events_bytes_snapshot();
            sink.write(&ev);
            if sink.events_bytes_snapshot() > before {
                wrote += 1;
            }
        }
        let state = sink.inner.lock().unwrap();
        assert!(wrote > 0, "前几条应该写成功（否则测试没测到上界）");
        assert!(state.events_truncated, "超限应置截断标记");
        assert!(state.events_bytes <= limits.events_file_bytes + 512, "字节数应贴近上界");
        assert!(state.meta.truncated);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 清理（SPEC S6）：超出「最近 N 条」与 7 天的目录删 build.log、保留 meta + events。
    /// 年龄锚点是 meta.json 的 mtime（cleanup 的实现选择，测试据此构造）。
    #[test]
    fn cleanup_keeps_meta_and_events_drops_old_log_bodies() {
        use std::fs::FileTimes;
        let base = temp_base("cleanup");
        // 造 4 个 job 目录，mtime 逐个错开（mtime 相同时排序不稳定，「保留哪两个」会跟着
        // 随机——测试必须给确定性输入）：job_new / job_keep1 都在 1 小时「进行中豁免」
        // 窗口内（m2，绝不动正文）；job_old_count 在豁免窗口外（2 小时）且超出保留数；
        // job_old_age 8 天前。
        for (name, age_secs) in [
            ("job_new", 0u64),
            ("job_keep1", 60),
            ("job_old_count", 2 * 3600),
            ("job_old_age", 8 * 86400),
        ] {
            let d = base.join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join(EVENTS_FILE), "{}\n").unwrap();
            std::fs::write(d.join(META_FILE), "{}\n").unwrap();
            std::fs::write(d.join(BUILD_LOG_FILE), "log body").unwrap();
            let t = std::time::SystemTime::now() - std::time::Duration::from_secs(age_secs);
            let f = OpenOptions::new().append(true).open(d.join(META_FILE)).unwrap();
            f.set_times(FileTimes::new().set_modified(t)).unwrap();
        }
        let limits = Limits { keep_recent_jobs: 2, ..Limits::default() };
        cleanup_history(&base, &limits);

        for (name, expect_log) in
            [("job_new", true), ("job_keep1", true), ("job_old_count", false), ("job_old_age", false)]
        {
            let d = base.join(name);
            assert_eq!(
                d.join(BUILD_LOG_FILE).exists(),
                expect_log,
                "{name} 的 build.log 存在性应为 {expect_log}"
            );
            assert!(d.join(META_FILE).exists(), "{name} 的 meta 必须保留（历史不能少一行）");
            assert!(d.join(EVENTS_FILE).exists(), "{name} 的 events 必须保留");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// F3 依赖的 gate 语义：is_initialized 在未安装 override 的线程上为 false、
    /// install 后为 true——run 侧 promote 调用点据此把「未初始化」降级为 debug
    /// （init 已告警过，同一根因只响一次）。
    #[test]
    fn is_initialized_reflects_override() {
        // 全新测试线程：无 override、全局 EVENT_SINK 在测试里从不初始化 ⇒ false。
        assert!(!is_initialized(), "未 init 的线程必须是 false（F3 gate 的前提）");
        let base = temp_base("isinit");
        let _g = test_support::init_pending_in(&base, "sess_isinit");
        assert!(is_initialized());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 🔴 lastEventAtMs（team-lead 批准的修法）：log 事件也更新真实接收时刻；
    /// 终态（completed/error）无条件落盘、不被 5s 节流吃掉。
    #[tokio::test]
    async fn log_events_update_last_event_at_and_terminal_flushes_unconditionally() {
        let base = temp_base("lastevent");
        let _g = test_support::init_pending_in(&base, "sess_le");
        let sink = test_support::current();
        sink.append_build_log("LOG LINE", Stamp::At(TEST_STAMP_MS)); // log 路径（不进 meta 派生，但心跳要动）
        // 用一条 log 事件驱动心跳（emit 侧 log 事件走 write()）。
        sink.write(&IdeEvent::Log(crate::ide::events::LogEvent::client(
            crate::ide::events::LogStream::Stdout,
            1,
            "heartbeat line",
        )));
        let meta: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(base.join("pending").join("sess_le").join(META_FILE)).unwrap()).unwrap();
        assert!(meta["lastEventAtMs"].as_u64().is_some(), "log 事件应更新心跳字段");
        // 终态无条件落盘：completed 后 finishedAt 与 lastEventAtMs 同现。
        sink.write(&IdeEvent::Completed(CompletedEvent {
            job_id: Some("job_le".into()),
            job_status: TerminalJobStatus::Succeeded,
            exit_code: 0,
            duration_ms: 1,
        }));
        let meta: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(base.join("pending").join("sess_le").join(META_FILE)).unwrap()).unwrap();
        assert_eq!(meta["status"], "succeeded");
        assert_eq!(meta["lastEventAtMs"], meta["finishedAt"], "终态的 lastEventAtMs 应与 finishedAt 一致（同一条事件的 recvAtMs）");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// §㊻ 回归：旧 meta（无 lastEventAtMs 字段）读回来不炸、不产生 NaN/1970。
    #[tokio::test]
    async fn old_meta_without_heartbeat_field_loads_cleanly() {
        let base = temp_base("oldmeta");
        let d = base.join("job_old");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(META_FILE), "{\"project\":\"demo\"}\n").unwrap();
        let _g = test_support::init_job_in(&base, "sess_old", "job_old");
        let sink = test_support::current();
        sink.write(&IdeEvent::Completed(CompletedEvent {
            job_id: Some("job_old".into()),
            job_status: TerminalJobStatus::Succeeded,
            exit_code: 0,
            duration_ms: 0,
        }));
        let meta: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(d.join(META_FILE)).unwrap()).unwrap();
        assert_eq!(meta["project"], "demo", "旧字段必须保留");
        assert!(meta["lastEventAtMs"].as_u64().is_some(), "新字段应被写入");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 🔴 blocker 回归：并发镜像判重——同 job 两个 sink（两个进程的替身），先到者拿
    /// flock 写镜像，后到者拿不到锁、不写（build.log 不出现重复行）。
    #[test]
    fn concurrent_mirror_only_one_writer_wins() {
        let base = temp_base("flock");
        let job = "job_flock";
        std::fs::create_dir_all(base.join(job)).unwrap();
        let _g1 = test_support::init_job_in(&base, "sess_f1", job);
        let sink1 = test_support::current();
        sink1.append_build_log("LINE FROM 1", Stamp::At(TEST_STAMP_MS));
        // 第二个「进程」：换 override，同一个 build.log。
        let _g2 = test_support::init_job_in(&base, "sess_f2", job);
        let sink2 = test_support::current();
        sink2.append_build_log("LINE FROM 2", Stamp::At(TEST_STAMP_MS));
        let log = std::fs::read_to_string(base.join(job).join(BUILD_LOG_FILE)).unwrap();
        // 🔴 判据仍是"先到者独占镜像"——**逐字比输入已经不再是有效判据**（行首现在带戳，
        //    见 `stamp_line`）。改成"只有 1 行 + 内容归属正确"，语义与原断言等价。
        assert_eq!(log.lines().count(), 1, "只该有先到者那一行: {log:?}");
        assert!(
            log.contains("LINE FROM 1") && !log.contains("LINE FROM 2"),
            "先到者独占镜像；后到者拿不到 flock 必须整段跳过（重复行 = UI 同屏两遍）: {log:?}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 🔴 2026-09-09 复核发现的真实缺陷回归：`persist_meta` 曾经手写固定的
    /// `meta.json.tmp` 临时路径——跟批次一修的 `state.rs` 同一个 bug，只是"多个写者"
    /// 这次不是同一进程的线程，是「`forge attach` 同一个 job 两次」，两个进程各自独立的
    /// `EventFileSink` 都往同一个 `<jobId>/meta.json.tmp` 写。这里构造两个**独立**的
    /// `EventFileSink`（各自的 `Mutex<SinkState>`，不共享，模拟"两个进程"）指向同一个
    /// job 目录，多线程交替调用两边的 `write()`（每次都是 `Completed` 终态事件，保证
    /// 触发 `persist_meta` 落盘），断言两边 `fail_count` 都是 0。
    #[test]
    fn concurrent_persist_meta_from_independent_sinks_never_fails() {
        let base = temp_base("concurrent-meta");
        let job_id = "job_concurrent_meta";
        let job_dir = base.join(job_id);
        std::fs::create_dir_all(&job_dir).unwrap();

        fn make_sink(base: &Path, dir: PathBuf, job_id: &str) -> EventFileSink {
            let mut state = SinkState {
                base: base.to_path_buf(),
                dir,
                is_job_dir: true,
                invocation_id: "sess_test".to_string(),
                limits: Limits::default(),
                events_file: None,
                events_bytes: 0,
                existing_seq: 0,
                log_bytes: 0,
                log_file: None,
                log_lock_guard: None,
                mirror_log: true,
                events_truncated: false,
                log_truncated: false,
                meta: JobMeta { job_id: Some(job_id.to_string()), ..JobMeta::default() },
                finished_at_final: false,
                meta_dirty: true,
                last_meta_flush_ms: 0,
                last_forge_line_ms: 0,
                last_forge_pct: 0,
                progress: None,
            };
            state.reopen_files().unwrap();
            EventFileSink { inner: Mutex::new(state), seq: AtomicU64::new(0), fail_count: AtomicU64::new(0) }
        }

        let sink_a = std::sync::Arc::new(make_sink(&base, job_dir.clone(), job_id));
        let sink_b = std::sync::Arc::new(make_sink(&base, job_dir.clone(), job_id));

        const THREADS: usize = 8;
        const ITERS_PER_THREAD: i64 = 100;
        let mut handles = Vec::new();
        for t in 0..THREADS {
            // 偶数线程打 sink_a，奇数线程打 sink_b——两边真正交替竞争同一个 meta.json.tmp。
            let sink = if t % 2 == 0 { sink_a.clone() } else { sink_b.clone() };
            handles.push(std::thread::spawn(move || {
                for i in 0..ITERS_PER_THREAD {
                    sink.write(&IdeEvent::Completed(CompletedEvent {
                        job_id: Some(job_id.to_string()),
                        job_status: TerminalJobStatus::Succeeded,
                        exit_code: i,
                        duration_ms: 1,
                    }));
                }
            }));
        }
        for h in handles {
            h.join().expect("测试线程 panic");
        }

        // 原始事实先打出来，不只打结论（§79/§91）。
        let fails_a = sink_a.fail_count.load(Ordering::SeqCst);
        let fails_b = sink_b.fail_count.load(Ordering::SeqCst);
        eprintln!(
            "原始事实：{} 次并发 write()（两个独立 sink 各 {} 次）—— sink_a.fail_count={fails_a}, sink_b.fail_count={fails_b}",
            THREADS as i64 * ITERS_PER_THREAD,
            THREADS as i64 * ITERS_PER_THREAD / 2
        );
        assert_eq!(fails_a, 0, "两个独立 sink 并发写同一个 meta.json 不应该失败（sink_a 侧计数）");
        assert_eq!(fails_b, 0, "两个独立 sink 并发写同一个 meta.json 不应该失败（sink_b 侧计数）");

        // 反证：这次跑真的写过东西，不是空转——meta.json 必须存在且能解析。
        let meta_text = std::fs::read_to_string(job_dir.join(META_FILE)).expect("meta.json 必须存在");
        let _: JobMeta = serde_json::from_str(&meta_text).expect("meta.json 必须是合法 JSON");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 🔴 qa G2-9 回归：Error 事件必须写终态三件套（提交阶段失败的构建不发 Completed），
    /// 且 Completed 后到时覆盖 Error 写的值（优先级：Completed > Error）。
    #[test]
    fn error_event_writes_terminal_trio_and_completed_overrides() {
        let mut meta = JobMeta::default();
        let mut finished_at_final = false;
        derive_meta(
            &mut meta,
            &mut finished_at_final,
            &IdeEvent::Error(crate::ide::events::ErrorEvent {
                job_id: None,
                stage: "submit".into(),
                code: "BAD_TOKEN".into(),
                message: "提交构建被拒绝".into(),
                retryable: false,
                exit_code: 2,
            }),
            1000,
        );
        assert_eq!(meta.status.as_deref(), Some("failed"), "Error 必须写终态 status（否则页面显示成进行中）");
        assert_eq!(meta.exit_code, Some(2));
        assert_eq!(meta.finished_at, Some(1000));
        assert_eq!(meta.child_state.as_deref(), Some("failed"));
        assert_eq!(meta.error_code.as_deref(), Some("BAD_TOKEN"));

        // error 之后仍走到终态：Completed 更权威——**status/exit_code 无条件覆盖**；
        // finished_at 也在这一支被覆盖，但只因为它此刻**还没定稿**（`finished_at_final=false`）。
        // ⚠️ "未定稿"这一条是本用例与 `reattach...` 用例的分界，别把它顺手删掉。
        derive_meta(
            &mut meta,
            &mut finished_at_final,
            &IdeEvent::Completed(CompletedEvent {
                job_id: None,
                job_status: TerminalJobStatus::Succeeded,
                exit_code: 0,
                duration_ms: 5,
            }),
            2000,
        );
        assert_eq!(meta.status.as_deref(), Some("succeeded"));
        assert_eq!(meta.exit_code, Some(0));
        assert_eq!(meta.finished_at, Some(2000));
        let _ = ();
    }

    /// 读回磁盘上的 meta.json（**不是内存里的那份**）——UI 读的就是它，所以断言打在这里。
    fn read_meta_from_disk(base: &Path, job_id: &str) -> JobMeta {
        let raw = std::fs::read_to_string(base.join(job_id).join(META_FILE)).expect("meta.json 必须存在");
        serde_json::from_str(&raw).expect("meta.json 必须是合法 JSON")
    }

    fn completed_succeeded() -> IdeEvent {
        IdeEvent::Completed(CompletedEvent {
            job_id: None,
            job_status: TerminalJobStatus::Succeeded,
            exit_code: 0,
            duration_ms: 5,
        })
    }

    /// 🔴 **回归：`forge attach` 一个已终态的构建，不得改写它的终态时间戳**（2026-09-12 真机发现）。
    ///
    /// 现场（dev-web-shell 冒烟 + 我独立复核磁盘原始事实）：`cli/attach.rs::finish_terminal` 对
    /// 已终态的目标会**再发一条 `Completed`**（回放形态，不是"它刚刚跑完"），而本 sink 原先把它
    /// 当新信息、把 `finished_at` 写成"现在" ⇒ 每 attach 一次，结束时刻就被推到现在。三条真实记录
    /// 的 `finishedAt` 全部等于 attach 时刻（`job_9y3nnPtuGSj2`：`started 09-11 23:10:38 →
    /// finished 09-12 03:16:43`，界面「已用 246.1 分钟」，而它 09-11 23:17 就跑完了）。
    #[test]
    fn reattaching_a_finished_job_does_not_move_its_finished_at() {
        let base = test_support::temp_base("reattach-finished-at");
        let job = "job_reattach";

        // 第一次「会话」：构建跑完，落终态。
        let _g1 = test_support::init_job_in(&base, "sess_first", job);
        test_support::current().write(&completed_succeeded());
        let first = read_meta_from_disk(&base, job);
        let first_finished = first.finished_at.expect("第一次会话必须落 finished_at");

        // 让时钟前进（>1ms 才分辨得出两次写入）。
        std::thread::sleep(std::time::Duration::from_millis(5));

        // 第二次「会话」：新进程打开**同一个** job 目录 —— 就是 `forge attach` 的形态。
        let _g2 = test_support::init_job_in(&base, "sess_attach", job);
        test_support::current().write(&completed_succeeded());
        let second = read_meta_from_disk(&base, job);

        // 🔴 先打原始事实（§㊺）：第二条终态事件**确实**落在了更晚的时刻——否则本用例没有判别力
        // （两次写入落在同一毫秒时，"没改写"与"改写了但值恰好相同"同形）。
        let later = second.last_event_at_ms.expect("第二条事件必须更新 lastEventAtMs");
        assert!(
            later > first_finished,
            "前提不成立：两条终态事件落在同一毫秒（{later} vs {first_finished}），本用例失去判别力"
        );
        assert_eq!(
            second.finished_at,
            Some(first_finished),
            "attach 回放不得改写终态时间戳（原始事实：首次 finished={first_finished}，本次终态事件的接收时刻={later}）"
        );
        // 终态真值仍然照常（回放不是"什么都不能写"）：status/exit_code 该写就写。
        assert_eq!(second.status.as_deref(), Some("succeeded"));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// ⚠️ **有意为之的保守边界，不是遗漏**（见 `SinkState::finished_at_final` 的注释）：
    /// 若磁盘上那次 `finished_at` 是 **`Error` 落的**（`LOG_STREAM_INTERRUPTED` 这类中途可恢复的
    /// error 也走 Error 分支），而真正的 `Completed` 在**另一个会话**里才到，我们**保留更早的那个
    /// 时刻**——因为跨进程时无从区分"这个值是 provisional"和"这个值是回放带出来的"。
    /// 代价只有"时长可能偏短"；`status`/`exit_code` 仍会被 Completed 修正成终态真值（下面断言了）。
    /// 钉住它是因为**下一个改这里的人必须看到这条边界是被选择过的**，而不是把它当 bug 顺手改掉。
    #[test]
    fn a_provisional_error_timestamp_survives_into_a_later_session() {
        let base = test_support::temp_base("provisional-error-ts");
        let job = "job_provisional";

        let _g1 = test_support::init_job_in(&base, "sess_a", job);
        test_support::current().write(&IdeEvent::Error(crate::ide::events::ErrorEvent {
            job_id: None,
            stage: "stream".into(),
            code: "LOG_STREAM_INTERRUPTED".into(),
            message: "日志流中断（不代表构建失败）".into(),
            retryable: true,
            exit_code: 0,
        }));
        let first = read_meta_from_disk(&base, job);
        let provisional = first.finished_at.expect("Error 必须落一次终态时间戳（qa G2-9）");
        assert_eq!(first.status.as_deref(), Some("failed"), "Error 先落 provisional 的 failed");

        std::thread::sleep(std::time::Duration::from_millis(5));

        let _g2 = test_support::init_job_in(&base, "sess_b", job);
        test_support::current().write(&completed_succeeded());
        let second = read_meta_from_disk(&base, job);

        let later = second.last_event_at_ms.expect("必须有 lastEventAtMs");
        assert!(later > provisional, "前提不成立：两次写入落在同一毫秒，本用例失去判别力");
        // 终态真值被修正：
        assert_eq!(second.status.as_deref(), Some("succeeded"), "Completed 必须修正 provisional 的 status");
        assert_eq!(second.exit_code, Some(0), "Completed 必须修正 exit_code");
        // 时间戳保留更早的那个（**这就是那条取舍**）：
        assert_eq!(
            second.finished_at,
            Some(provisional),
            "跨会话时保留更早的终态时刻（时长可能偏短，但不许被推到 attach 时刻）"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    // ── 行首 `[HH:MM:SS] `：client 侧按**本机时区**重渲染（没有的则补上）──────────────
    //
    // 🔴 这些断言**刻意与机器时区无关**：CI 跑在 UTC 容器里、开发机在 CST，
    //    任何"输出前缀 == 某个固定字符串"的断言都会在其中一边假红。
    //    "显示出来的到底是不是本地时间"由真机验收负责（跑一次真实构建，比对 build.log
    //    与 events.ndjson 同序号事件的 recvAtMs），**不由单测负责**——单测这里能证的只是
    //    "戳的形状对、用的是传入的时刻、正文与回放时机不被改动"。

    #[test]
    fn stamp_rewrites_only_the_timestamp_prefix_and_keeps_the_body() {
        let line = "[03:45:55] \x1b[31m编译失败\x1b[0m";
        let out = super::stamp_line(line, 1_700_000_000_000);
        // 正文（含 ANSI 转义）逐字保留——这是本函数最容易顺手弄坏的地方。
        assert!(out.ends_with(" \x1b[31m编译失败\x1b[0m"), "正文必须原样保留，实际: {out:?}");
        // 前缀仍是 `[HH:MM:SS] ` 这一种形状（`ui-app/src/lib/log-color.ts` 的剥前缀正则依赖它）。
        assert!(out.starts_with('[') && out.len() > 11, "前缀形状被破坏: {out:?}");
        assert_eq!(out.as_bytes()[9], b']', "第 9 字节应是 ']'，实际 {:?}", out.as_bytes()[9] as char);
        assert_eq!(out.as_bytes()[10], b' ', "第 10 字节应是空格，实际 {:?}", out.as_bytes()[10] as char);
        for (i, b) in out.as_bytes()[1..9].iter().enumerate() {
            if i == 2 || i == 5 {
                assert_eq!(*b, b':', "第 {i} 位应是冒号");
            } else {
                assert!(b.is_ascii_digit(), "第 {i} 位应是数字，实际 {:?}", *b as char);
            }
        }
    }

    #[test]
    fn stamp_uses_the_given_instant_not_a_constant() {
        // 相隔 1 小时 ⇒ 必须给出不同的前缀。这条抓的是"没用传入的 at_ms"
        // （写成 `Local::now()`、或直接把输入前缀回显出来）——那种实现在上面那条断言下全绿。
        let a = super::stamp_line("[00:00:00] x", 1_700_000_000_000);
        let b = super::stamp_line("[00:00:00] x", 1_700_003_600_000);
        assert_ne!(a, b, "两个相隔 1 小时的时刻给出了同一个前缀 ⇒ 没用传入的 at_ms");
    }

    /// 🔴 **"每一行都有戳，0 例外"——这条是本设计的核心判据，走【三条真实入口】。**
    ///
    /// 只断言 `stamp_line` 这个纯函数是不够的：真正会出的差错**不在函数里，在"有没有人漏了
    /// 那个入口"**——runner 侧留下过的形态就是"日志行走 `forward_lines`、`[forge]` 提示行不走，
    /// 于是提示行没有戳、两种行在同一份文件里混排"（`crates/forge-runner/src/exec/logs.rs`
    /// 的 `append` 上方那段注释）。所以这里逐条覆盖：无戳行 / 有戳行 / `[forge]` 进度行。
    ///
    /// ⚠️ **这条【替代】了旧版的 `localize_leaves_every_other_shape_alone`**——那条断言
    /// 「这些行一律不被碰」，而按现设计**它们必须被补上戳**。语义相反，是替换不是放宽。
    #[test]
    fn every_line_in_build_log_carries_a_stamp() {
        let base = temp_base("every-line-stamped");
        let _g = test_support::init_pending_in(&base, "sess_el");
        let sink = test_support::current();

        // ① 用户输出：行首本来没有戳（`run.rs` 收帧走的公共入口）。
        super::append_build_log_line_live("BUILD SUCCEEDED");
        // ② runner 打的日志行：行首**有**戳，且是**另一个时区**的（会被重渲染）。
        super::append_build_log_line_live("[09:00:00] Compiling foo");
        // ③ `[forge]` 进度行：client 自己写进 build.log 的那类——**旧实现里它没有戳**。
        sink.write(&IdeEvent::SyncProgress(SyncProgressEvent {
            job_id: "job_el".into(),
            phase: "sync".into(),
            mode: Some(SyncMode::Incremental),
            bytes_sent: 1000,
            bytes_total: 1000, // 100% ⇒ 必然越过节流，不受"距上次 ≥2 秒"影响
            elapsed_ms: 100,
            throughput_bytes_per_second: 10.0,
            eta_ms: None,
        }));

        let text = std::fs::read_to_string(base.join("pending").join("sess_el").join(BUILD_LOG_FILE))
            .expect("build.log 应被创建");
        assert_eq!(text.lines().count(), 3, "前提没成立：三条路径各该落一行: {text:?}");
        for (i, line) in text.lines().enumerate() {
            assert!(line.len() > 11, "第 {i} 行太短、不像带前缀: {line:?}");
            assert_eq!(line.as_bytes()[0], b'[', "第 {i} 行没有以 '[' 开头: {line:?}");
            assert_eq!(line.as_bytes()[9], b']', "第 {i} 行第 9 字节不是 ']': {line:?}");
            assert_eq!(line.as_bytes()[10], b' ', "第 {i} 行第 10 字节不是空格: {line:?}");
            for (j, b) in line.as_bytes()[1..9].iter().enumerate() {
                if j == 2 || j == 5 {
                    assert_eq!(*b, b':', "第 {i} 行第 {j} 位应是冒号: {line:?}");
                } else {
                    assert!(b.is_ascii_digit(), "第 {i} 行第 {j} 位应是数字，实际 {:?}: {line:?}", *b as char);
                }
            }
        }
        // 戳是"加/换"，不是"替换掉整行"——三行正文各自都还在。
        for body in ["BUILD SUCCEEDED", "Compiling foo", "[forge]"] {
            assert!(text.contains(body), "正文 {body:?} 丢了: {text:?}");
        }
        // ⚠️ **刻意不断言**"`[09:00:00]` 一定不在了"：本机时区恰好渲染成 `09:00:00` 时
        //    它会合法地留下 ⇒ 那种断言在那些机器上假红。时区语义由
        //    `stamp_renders_in_local_time_not_utc` 专门负责。
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 🔴 **补戳分支**：行首**没有** `[HH:MM:SS] ` 的行也必须拿到一个戳。
    ///
    /// 覆盖的是这些形态——client 自己写的 `[forge]` 进度行、同步进度行、行首是别的形状
    /// （缩进 / 宽度不对 / 少个空格）的输出、空行。**旧实现把这些一律原样放行**，
    /// 于是同一份 `build.log` 里出现"有的行有戳、有的没有"——正是 runner 侧修时间戳那次
    /// 留下的形态（`crates/forge-runner/src/exec/logs.rs` 的 `append` 上方那段注释）。
    ///
    /// ⚠️ **这条替代了旧版的 `localize_leaves_every_other_shape_alone`**（那条断言
    /// "这些行一律不被碰"）——现设计下**它们必须被补上戳**，语义相反，是替换不是放宽。
    /// 判据写成"**只加前缀**，正文逐字不变"，因为补戳最容易顺手犯的错是把行本身也改了。
    #[test]
    fn stamp_adds_a_prefix_where_there_is_none() {
        for line in [
            "[forge] 同步中 42%",                  // 本地进度行（`forge_progress_line` 产出）
            "[forge] 已分配 runner：runner-linux-1",   // 同上
            "raw ansi line \x1b[0m",              // 用户输出（无前缀）
            "  [12:00:00] 缩进了的",               // 行首不是时间戳
            "[1:2:3] 宽度不对",                    // 形状不合法
            "[12:00:00]没有空格",                  // 少一个空格
            "",                                   // 空行
        ] {
            let out = super::stamp_line(line, 1_700_000_000_000);
            assert!(out.starts_with('['), "没补上 '[', 实际: {out:?}");
            assert_eq!(out.as_bytes()[9], b']', "'[' 起第 9 字节应是 ']': {out:?}");
            assert_eq!(out.as_bytes()[10], b' ', "第 10 字节应是空格: {out:?}");
            assert_eq!(
                &out[11..],
                line,
                "补戳只能【加】前缀，不许改动行本身：{line:?} → {out:?}"
            );
        }
    }

    #[test]
    fn stamp_renders_in_local_time_not_utc() {
        // 🔴 **这条是唯一能钉住"用的是本机时区"的断言**——上面几条都刻意与时区无关，
        //    `Local` 写成 `Utc` 它们全绿（而那个改动正是这次要修的那个 bug）。
        //
        // 期望值在这里**独立**地按 `Local` 算一遍：实现若换成 `Utc`，本机不是 UTC 时
        // 这条必红（CI 容器是 UTC ⇒ 在 CI 上它同样绿——**机器时区一致时两者本就无差别**，
        // 这是这条断言的诚实边界）。真正的端到端判据是真机验收。
        use chrono::TimeZone;
        let ms = 1_700_000_000_000u64;
        let expected = format!(
            "[{}] 正文",
            chrono::Local
                .timestamp_millis_opt(ms as i64)
                .single()
                .expect("固定的 ms 一定可解析")
                .format("%H:%M:%S")
        );
        assert_eq!(
            super::stamp_line("[00:00:00] 正文", ms),
            expected,
            "必须是【本机时区】的渲染，不是 UTC"
        );
    }

    /// 走**真实写入口**（`append_build_log_line_live` → sink → flock → build.log）落一行，
    /// 断言**落在盘上的**前缀是本机时区、且在"刚刚"附近。
    ///
    /// 🔴 与上面几条的分工：那几条只测纯函数，**这条覆盖接线**（公共入口 → sink → 文件）。
    /// 判据刻意写成"与 `Local::now()` 相差 ≤5 秒"、而不是某个固定串——这样用
    /// `TZ=<别的时区>` 跑这条测试时期望值跟着变，**换成 UTC 实现在非 UTC 机器上必红**
    /// （在 UTC 机器上两者无差别，这是这条判据的诚实边界）。
    ///
    /// ⚠️ 理论上的假绿窗口：本机恰好在 `03:45:5x` 时，"原样不换"这个错误实现也能通过
    /// （每天约 1 分钟）。要彻底消掉得把输入前缀也参数化，代价大于收益——**真机验收
    /// （client 与 runner 不同时区下跑真实构建）才是这条的终局判据**。
    #[test]
    fn live_entry_writes_local_time_into_build_log() {
        use chrono::Timelike;
        let base = temp_base("live-entry");
        let _g = test_support::init_pending_in(&base, "sess_tz");
        let log = base.join("pending").join("sess_tz").join(BUILD_LOG_FILE);

        super::append_build_log_line_live("[03:45:55] TZACCEPT 正文");

        let text = std::fs::read_to_string(&log).expect("build.log 应被创建");
        assert!(text.contains("TZACCEPT 正文"), "正文必须原样落盘: {text:?}");
        let line = text.lines().next().expect("至少一行");
        assert!(line.len() > 11, "行太短，不像带前缀: {line:?}");
        let hh: u32 = line[1..3].parse().expect("前缀应是 [HH:");
        let mm: u32 = line[4..6].parse().expect("前缀应是 HH:MM");
        let ss: u32 = line[7..9].parse().expect("前缀应是 HH:MM:SS");
        let written = hh * 3600 + mm * 60 + ss;

        let now = chrono::Local::now();
        let cur = now.hour() * 3600 + now.minute() * 60 + now.second();
        let raw = written.abs_diff(cur);
        let d = raw.min(86_400 - raw); // 跨零点取环形距离
        assert!(
            d <= 5,
            "落盘前缀 {hh:02}:{mm:02}:{ss:02} 与本机现在 {cur} 秒差了 {d} 秒 ⇒ \
             不是本机时区（UTC 会差 28800 秒；保持 runner 原戳会差到小时级）"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// [`super::Stamp::KeepOriginal`] 的**唯一**使用者是历史回放
    /// （`attach.rs::replay_history_logs`）：那几行是**别的机器 / 升级前**留下的，
    /// 行首的戳就是当时的真实时刻。用"现在"覆盖它 = **编造**（比时区不对更糟）。
    ///
    /// 🔴 这条也是**本实现与"0 例外全部重渲染"那条建议的分歧点**：它把"回放保留原戳"
    ///    这个**决定**固化下来。将来谁要改成 0 例外，必须显式改掉这条测试，
    ///    而不是顺手改完没人发现。分歧与理由见验收文档 §5 第 3 条。
    ///
    /// 断言是**逐字相等**——那正是"没有被重渲染过"的唯一有判别力的形态。
    #[test]
    fn replay_entry_keeps_the_original_stamp_verbatim() {
        let base = temp_base("replay-stamp");
        let _g = test_support::init_pending_in(&base, "sess_rp");
        let log = base.join("pending").join("sess_rp").join(BUILD_LOG_FILE);

        super::append_build_log_line_replay("[03:45:55] TZREPLAY 正文");

        let text = std::fs::read_to_string(&log).expect("build.log 应被创建");
        assert_eq!(
            text, "[03:45:55] TZREPLAY 正文\n",
            "回放必须【逐字】保留原戳——用「现在」覆盖它是编造: {text:?}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    impl EventFileSink {
        fn events_bytes_snapshot(&self) -> u64 {
            self.inner.lock().unwrap().events_bytes
        }
    }
}
