//! 本机进度投影（设计 41）：事件写时归约，HTTP 读时只做固定规模算术。
//!
//! NDJSON 有上限，不是可无限重建的日志；投影直接消费实时事件，不读回它。
//! 远端状态、观察生命周期和展示阶段相互独立，尤其 succeeded 之后仍可能在拉产物。

use std::collections::HashMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::events::{ArtifactMode, IdeEvent, JobStatus, LogSource, LogStream};
use super::file_sink::{job_status_str, terminal_status_str};

pub(crate) const PROGRESS_FILE: &str = "progress.json";
const SNAPSHOT_VERSION: u32 = 1;
pub(crate) const API_VERSION: u32 = 1;
const STALE_MS: u64 = 600_000;
/// 未注册写者锁的记录（升级窗口期的旧 `run`/`attach` 不持新锁）最长保留多久。
///
/// 为什么必须另有一条长上界：`§3.7` 那套「未注册锁不按年龄判死」防的是**升级窗口**误杀
/// ——窗口是**分钟级**的（`STALE_MS` 就是按它定的）。但实测本机 508 条无快照记录里，
/// 事件年龄中位数是 **491 小时**、最小 3.0 小时，全部远超该窗口；没有上界时它们会**永久**
/// 留在 `/api/progress` 里，每次轮询都返回。量级用错了，所以要新加一条时间长上界。
///
/// 判据与 `§3.7` 一致：只用**真实事件时刻**（`lastEventAtMs`），不拿 mtime 兜底；
/// 持锁者（可能正在收尾）与**没有事件时刻**的记录一律保留。
const UNREGISTERED_MAX_AGE_MS: u64 = 3_600_000;
const FLUSH_MS: u64 = 5_000;
/// 底部那一行日志最多显示多少个字符（不含截断时补的省略号）。给一个**固定上限**而不是
/// "看 band 多宽"：这是快照里的字段，写入端不知道读的人屏幕多宽；固定值让快照体积有上界
/// （设计 41 §3.3/§7 的体积口径就靠它成立）。
const LAST_LOG_MAX_CHARS: usize = 160;
const STAGES: [&str; 5] = ["submit", "sync", "queue", "build", "artifact"];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Boundaries {
    first: Option<u64>,
    session: Option<u64>,
    submitted: Option<u64>,
    sync_start: Option<u64>,
    sync_completed: Option<u64>,
    sync_fallback: Option<u64>,
    build_start: Option<u64>,
    build_end: Option<u64>,
    artifact_started: Option<u64>,
    artifact_completed_first: Option<u64>,
    artifact_completed_last: Option<u64>,
    stream_end: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SyncSample {
    phase: String,
    bytes_sent: u64,
    bytes_total: u64,
    throughput_bytes_per_second: Option<f64>,
    eta_ms: Option<u64>,
    elapsed_ms: u64,
    recv_at_ms: u64,
}

/// 产物拉取的最近一次采样（2026-10-09 新增）。**只留最新一条**：进度是"现在到哪了"，不是
/// 可回放的历史，存序列会把它变成一份需要裁剪的日志。
///
/// `bytes_total` 为 `None` = 差量模式（差量字节与产物大小不可比，见事件类型文档）——快照里
/// 保留这个 `None`，`view()` 才能如实透出"没有百分比"而不是把 `size` 当分母补一个。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PullSample {
    index: u64,
    mode: String,
    bytes_received: u64,
    bytes_total: Option<u64>,
    throughput_bytes_per_second: Option<f64>,
    eta_ms: Option<u64>,
    recv_at_ms: u64,
}

/// `sync_completed` 自带的**最终统计**（2026-10-09 新增，team-lead 裁决 B.4 走"专用字段"）。
///
/// 为什么需要它：`sync_progress` 采样在同步结束时会随 `close_sync()` 一起清掉（既有语义，
/// 「同步关闭后迟到进度不重新打开」那条场景钉着它），于是**小同步**（< 1 MiB，压根不发采样，
/// `sync/progress.rs` 的 `MIN_PROGRESS_BYTES`）与"刚同步完"的窗口里，同步段只能显示
/// 「这次响应里没有同步采样」——而 `sync_completed` 事件**恒带** bytes / duration / throughput
/// （`events.rs` 的 `SyncCompletedEvent`，发射点 `cli/run.rs`）。那些数字本来就在事件里，
/// 只是以前没进快照。
///
/// 语义（与 `sync` 那格的分工，消费端按这个读数判）：
/// - `bytesSent == bytesTotal == 这次同步实际传的字节`（同步已经完成 ⇒ 已传即总量）；
/// - `etaMs` **恒为 `None`**：已经结束的传输没有"剩余时间"。留着这一格是为了与 `sync` **同形**
///   （消费端复用同一段渲染），不是为了给它一个值——真要给只能是编的；
/// - 与 `sync` **不同时非空**：`view()` 在 `stage == 'sync'` 期间不透出它（那时有活的采样）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SyncFinal {
    bytes_sent: u64,
    bytes_total: u64,
    throughput_bytes_per_second: Option<f64>,
    eta_ms: Option<u64>,
    elapsed_ms: u64,
}

/// 最新一条日志行（2026-10-09 新增）。**O(1) 只留最新**：`log` 事件一个 job 可以有两千多条
/// （真机实测），存历史等于把快照变成日志文件。这里存的是**展示投影**——`line` 已经去掉
/// ANSI 转义并截断（见 `clean_log_line`），因为这一格的用途只有"band 底部一行"。
/// 完整原文在 `build.log` 与 `events.ndjson` 里，一个字都没少。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LastLog {
    line: String,
    at_ms: u64,
    seq: u64,
    source: String,
    stream: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QueueInfo {
    position: Option<u64>,
    scope: String,
    eta_seconds: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Terminal {
    outcome: String,
    exit_code: Option<i64>,
    finished_at_ms: u64,
}

/// 内部版本不等于 HTTP 契约版本；所有响应所需事实都在这一份原子文件内。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Snapshot {
    pub(crate) version: u32,
    pub(crate) run_id: String,
    pub(crate) job_id: Option<String>,
    pub(crate) pending: bool,
    pub(crate) status: Option<String>,
    pub(crate) project: Option<String>,
    pub(crate) command: Vec<String>,
    pub(crate) runner: Option<String>,
    pub(crate) started_at_ms: Option<u64>,
    pub(crate) last_event_at_ms: Option<u64>,
    pub(crate) updated_at_ms: u64,
    pub(crate) lifecycle: String,
    pub(crate) reason: Option<String>,
    pub(crate) legacy: bool,
    boundaries: Boundaries,
    sync: Option<SyncSample>,
    sync_closed: bool,
    /// `sync_completed` 的最终统计，`close_sync()` 清采样**之前**抄下来（见 [`SyncFinal`]）。
    #[serde(default)]
    sync_final: Option<SyncFinal>,
    /// 🔴 **升级窗口兼容**：同一个 job 目录会被新老两个 client 读写（`forge attach` 续写旧 job），
    /// 老版本写出的 progress.json 没有这两格，**必须仍能解析**——解析失败 ⇒ availability 变
    /// `unreadable` ⇒ band 上多出一张"快照损坏"的假故障卡。
    ///
    /// `Option<T>` 字段本来就被 serde 当作可缺失（缺 ⇒ `None`，已实测），所以 `#[serde(default)]`
    /// 在这里不是"让它能跑"，而是**把这条要求写在字段上**：将来谁把类型从 `Option<T>` 改成
    /// 带默认值的 `T`（或加了 `deny_unknown_fields`）时语义不变，也不会有人以为"少写一格会炸"
    /// 而跑去涨 `SNAPSHOT_VERSION`——那会让所有在飞的旧快照直接变 `unsupported`，同样是一屏假故障。
    /// 有测试逐字写一份"改动之前"的快照钉这件事。
    #[serde(default)]
    pull: Option<PullSample>,
    #[serde(default)]
    last_log: Option<LastLog>,
    /// 最近三条实际成为展示行的日志；旧快照缺字段时为空，不改变旧 last_log 的兼容语义。
    #[serde(default)]
    last_logs: Vec<LastLog>,
    queue: Option<QueueInfo>,
    terminal: Option<Terminal>,
    provisional_error: Option<i64>,
}

/// 把一条原始日志行变成"能塞进 band 那一行"的文本（2026-10-09 新增）。
///
/// 两件事，都是为了**一个展示格**服务，不是清洗数据：
/// 1. **去掉 ANSI 转义**：`build.log` 里逐字保留原始字节（`file_sink.rs` 有测试钉着这一点），
///    但控制序列在 band 那一行里只会让内容错位。这里剥三种：CSI（`ESC [ … m`）、OSC
///    （`ESC ] … BEL/ST`）、以及其余两字节 ESC 序列。
/// 2. **剥掉其余 C0 控制字符与 DEL**：一个"单行"投影里混进 `\r`（构建输出里很常见，
///    进度条就靠它原地重画）会把这一格变成多行或覆盖掉前面的字。
/// 3. 超过 [`LAST_LOG_MAX_CHARS`] 个字符就截断并加省略号——**按字符不是字节**，截在半个
///    汉字上会得到一段乱码。
///
/// ⚠️ 它**只**用于这一格：`events.ndjson` 与 `build.log` 里的原文一字不改。
fn clean_log_line(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(LAST_LOG_MAX_CHARS * 4));
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            match chars.peek() {
                // CSI：ESC [ … 直到 0x40..=0x7e 的终止字节。
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC：ESC ] … 直到 BEL 或 ST（ESC \）。两者都没出现就到串尾为止。
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' {
                            break;
                        }
                        if c == '\u{1b}' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // 其余 ESC 序列：先吃掉可选的中间字节（0x20–0x2F），再吃掉一个终止字节
                // （0x30–0x7E）。`ESC ( B`（选择字符集）是**三字节**——只吃一个字节会把
                // 那个 `B` 留成正文里的一个假字符。
                Some(c2) if ('\u{20}'..='\u{2f}').contains(c2) => {
                    while chars.peek().is_some_and(|c| ('\u{20}'..='\u{2f}').contains(c)) {
                        chars.next();
                    }
                    chars.next();
                }
                // 两字节序列（ESC + 一个终止字节）。
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        // C0 控制字符 + DEL：单行展示里没有一个是能直接用的。制表符**换成一个空格**而不是
        // 直接删——删掉会把 `foo\tbar` 粘成 `foobar`，那是比多一个空格更糟的失真。
        if c == '\t' {
            out.push(' ');
            continue;
        }
        if c < '\u{20}' || c == '\u{7f}' {
            continue;
        }
        out.push(c);
    }
    let mut truncated: String = out.chars().take(LAST_LOG_MAX_CHARS).collect();
    if out.chars().count() > LAST_LOG_MAX_CHARS {
        truncated.push('…');
    }
    truncated
}

pub(crate) fn membership(status: &str) -> Option<&'static str> {
    // 表外字符串显式 unknown；已知枚举用穷尽 match，新状态必须回答阶段归属。
    let status = JobStatus::deserialize(
        serde::de::value::StrDeserializer::<serde::de::value::Error>::new(status),
    )
    .ok()?;
    Some(match status {
        JobStatus::Waiting | JobStatus::Leased => "submit",
        JobStatus::Syncing => "sync",
        JobStatus::Ready | JobStatus::Queued | JobStatus::Assigned => "queue",
        JobStatus::Running => "build",
        JobStatus::Succeeded
        | JobStatus::Failed
        | JobStatus::Expired
        | JobStatus::Canceled
        | JobStatus::Uncertain => "terminal",
    })
}

impl Snapshot {
    pub(crate) fn new(run_id: &str, job_id: Option<&str>, legacy: bool) -> Self {
        Self {
            version: SNAPSHOT_VERSION,
            run_id: run_id.to_string(),
            job_id: job_id.map(str::to_string),
            pending: job_id.is_none(),
            status: None,
            project: None,
            command: vec![],
            runner: None,
            started_at_ms: None,
            last_event_at_ms: None,
            updated_at_ms: 0,
            lifecycle: "observing".into(),
            reason: None,
            legacy,
            boundaries: Boundaries::default(),
            sync: None,
            sync_closed: false,
            sync_final: None,
            pull: None,
            last_log: None,
            last_logs: Vec::new(),
            queue: None,
            terminal: None,
            provisional_error: None,
        }
    }

    /// 覆盖全部事件；Log/Warning/统计/网络/钩子只推进真实心跳和流尾，不推测阶段。
    pub(crate) fn observe(&mut self, ev: &IdeEvent, at: u64, replay: bool, attach_initial: bool) {
        self.last_event_at_ms = Some(at);
        self.updated_at_ms = at;
        // 历史回放的接收时间不是原构建时间，不能带进旧边界和终态耗时。
        if !replay && !attach_initial {
            if !self.legacy {
                self.boundaries.first.get_or_insert(at);
            }
            self.boundaries.stream_end = Some(at);
        }
        match ev {
            IdeEvent::SessionStarted(s) => {
                if !attach_initial && !replay {
                    self.command = s.command.clone();
                    self.started_at_ms.get_or_insert(at);
                    self.boundaries.session.get_or_insert(at);
                }
            }
            IdeEvent::Context(c) => self.project = Some(c.project.clone()),
            IdeEvent::JobSubmitted(j) => {
                self.job_id = Some(j.job_id.clone());
                self.status.get_or_insert_with(|| job_status_str(j.status));
                if !replay {
                    self.started_at_ms.get_or_insert(at);
                    self.boundaries.submitted.get_or_insert(at);
                }
                self.set_queue(
                    j.workspace_queue_position,
                    j.runner_queue_position,
                    j.eta_seconds,
                );
            }
            IdeEvent::RunnerAllocated(r) => self.runner = Some(r.runner_name.clone()),
            IdeEvent::Status(s) => {
                let status = job_status_str(s.job_status);
                self.status = Some(status.clone());
                let m = membership(&status);
                if !replay && !attach_initial {
                    if status == "syncing" {
                        self.boundaries.sync_start.get_or_insert(at);
                    }
                    if self.boundaries.sync_start.is_some_and(|start| at >= start)
                        && m != Some("sync")
                    {
                        self.boundaries.sync_fallback.get_or_insert(at);
                    }
                    if status == "running" {
                        self.boundaries.build_start.get_or_insert(at);
                    }
                    if m == Some("terminal") {
                        self.boundaries.build_end.get_or_insert(at);
                    }
                }
                if m == Some("terminal") {
                    self.close_sync();
                    self.pull = None;
                }
            }
            IdeEvent::Queue(q) => self.set_queue(
                q.workspace_queue_position,
                q.runner_queue_position,
                q.eta_seconds,
            ),
            IdeEvent::Uncertain(_) => {
                self.status = Some("uncertain".into());
                // 已知结果不确定，不把它冒充成功，也不等到 Completed 才停止观察。
                self.lifecycle = "stopped".into();
                self.last_logs.clear();
                self.reason = Some("结果不确定".into());
                self.close_sync();
                self.pull = None;
            }
            IdeEvent::SyncProgress(p) => {
                if !replay {
                    self.boundaries.sync_start.get_or_insert(at);
                    if !self.sync_closed {
                        self.sync = Some(SyncSample {
                            phase: p.phase.clone(),
                            bytes_sent: p.bytes_sent,
                            bytes_total: p.bytes_total,
                            throughput_bytes_per_second: p
                                .throughput_bytes_per_second
                                .is_finite()
                                .then_some(p.throughput_bytes_per_second),
                            eta_ms: p.eta_ms,
                            elapsed_ms: p.elapsed_ms,
                            recv_at_ms: at,
                        });
                    }
                }
            }
            IdeEvent::SyncCompleted(c) => {
                if !replay {
                    self.boundaries.sync_completed.get_or_insert(at);
                    // 抄在 `close_sync()` **之前**：那是这份统计唯一一次从事件进快照的机会。
                    // 不进回放（回放的时间戳不是当时发生的，`durationMs` 却是当时真实的——
                    // 两个不同来源混一起会产出一段对不上的耗时）。
                    self.sync_final = Some(SyncFinal {
                        // 同步已完成 ⇒ 已传即总量；事件本身只有 `bytes` 一个数。
                        bytes_sent: c.bytes,
                        bytes_total: c.bytes,
                        throughput_bytes_per_second: c
                            .throughput_bytes_per_second
                            .is_finite()
                            .then_some(c.throughput_bytes_per_second),
                        // 已结束的传输没有剩余时间，不编一个。
                        eta_ms: None,
                        elapsed_ms: c.duration_ms,
                    });
                }
                self.close_sync();
            }
            IdeEvent::ArtifactStarted(_) => {
                if !replay {
                    self.boundaries.artifact_started.get_or_insert(at);
                    self.boundaries.build_end.get_or_insert(at);
                }
            }
            IdeEvent::ArtifactProgress(p) => {
                // 与 SyncProgress 同一条纪律：只留最新一条采样，且**不在回放里写**
                // （回放的时间戳是"当时读到的"，不是"当时发生的"，用它算吞吐是编的）。
                if !replay {
                    self.pull = Some(PullSample {
                        index: p.index,
                        mode: match p.mode {
                            ArtifactMode::Delta => "delta".into(),
                            ArtifactMode::Full => "full".into(),
                        },
                        bytes_received: p.bytes_received,
                        bytes_total: p.bytes_total,
                        throughput_bytes_per_second: p
                            .throughput_bytes_per_second
                            .is_finite()
                            .then_some(p.throughput_bytes_per_second),
                        eta_ms: p.eta_ms,
                        recv_at_ms: at,
                    });
                }
            }
            IdeEvent::ArtifactCompleted(_) => {
                if !replay {
                    self.boundaries.artifact_completed_first.get_or_insert(at);
                    self.boundaries.artifact_completed_last = Some(at);
                }
                // 这个产物拉完了：进度采样随之作废（不清的话，band 会挂着一个已经完成的
                // 产物百分比——"进度"讲的是正在发生的事）。
                self.pull = None;
            }
            IdeEvent::Error(e) => {
                self.provisional_error = Some(e.exit_code);
                self.reason = Some(e.code.clone());
                // Error 不能提前结束可恢复工作流；只有明确 finish 或写者退出才能裁定。
                self.close_sync();
                // 拉取进度同理作废：这一次尝试已经出错了，挂着旧百分比是错的。
                self.pull = None;
            }
            IdeEvent::Completed(c) => {
                let status = terminal_status_str(c.job_status);
                self.status = Some(status.clone());
                self.lifecycle = "completed".into();
                self.last_logs.clear();
                self.reason = None;
                self.provisional_error = None;
                if !replay {
                    self.boundaries.build_end.get_or_insert(at);
                    self.terminal = Some(Terminal {
                        outcome: status,
                        exit_code: Some(c.exit_code),
                        finished_at_ms: at,
                    });
                } else if self.terminal.is_none() {
                    // 新机器历史回放没有原结束时刻，绝不能用现在造一份 terminal。
                    self.legacy = true;
                }
                self.close_sync();
                self.pull = None;
            }
            IdeEvent::Log(l) => {
                // runner/容器输出优先：收到过 runner 行后，本地提示不再覆盖构建输出。
                // 尚无 runner 行时仍保留最新 client 行，覆盖提交/同步阶段的回退；心跳已在 match 前推进。
                if l.source == LogSource::Client
                    && self.last_log.as_ref().is_some_and(|log| log.source == "runner")
                {
                    return;
                }
                // 只留**选中来源的最新一条**、且**只留展示需要的东西**：完整原文在 build.log 与
                // events.ndjson 里。去 ANSI + 截断是因为这一格的唯一用途是 band 底部一行——
                // 原始控制序列会让那行错位，超长行会把卡撑爆。
                // ⚠️ 不做 jobId 过滤：本投影由"这个 job 目录自己的 sink"喂（`file_sink.rs`），
                // 与 `Status`/`Completed` 等分支同一条纪律——单独给 log 加一道过滤会引入一个
                // 别处没有的口径，而它并没有多挡住什么。
                let log = LastLog {
                    line: clean_log_line(&l.line),
                    at_ms: at,
                    seq: l.seq,
                    source: match l.source {
                        LogSource::Client => "client".into(),
                        LogSource::Runner => "runner".into(),
                    },
                    stream: match l.stream {
                        LogStream::Stdout => "stdout".into(),
                        LogStream::Stderr => "stderr".into(),
                    },
                };
                // 终态之后的尾部日志不会成为展示行，不重新填回已清空的新数组；旧单行更新语义保留。
                if self.lifecycle == "observing" {
                    self.last_logs.push(log.clone());
                    if self.last_logs.len() > 3 {
                        drop(self.last_logs.drain(..self.last_logs.len() - 3));
                    }
                }
                self.last_log = Some(log);
            }
            IdeEvent::Warning(_)
            | IdeEvent::ExecutionStats(_)
            | IdeEvent::NetworkPathReported(_)
            | IdeEvent::HookStepStarted(_)
            | IdeEvent::HookStepFinished(_) => {}
        }
    }

    fn close_sync(&mut self) {
        self.sync = None;
        self.sync_closed = true;
    }

    fn set_queue(&mut self, workspace: Option<u64>, runner: Option<u64>, eta: Option<u64>) {
        if workspace.is_some() || runner.is_some() || eta.is_some() {
            self.queue = Some(QueueInfo {
                position: runner.or(workspace),
                scope: if runner.is_some() {
                    "runner"
                } else {
                    "workspace"
                }
                .into(),
                eta_seconds: eta,
            });
        }
    }

    pub(crate) fn finish(&mut self, at: u64) {
        if self.lifecycle == "completed" {
            return;
        }
        self.updated_at_ms = at;
        if let Some(code) = self.provisional_error {
            self.lifecycle = "failed".into();
            self.terminal = Some(Terminal {
                outcome: "failed".into(),
                exit_code: Some(code),
                finished_at_ms: at,
            });
        } else {
            self.lifecycle = "stopped".into();
            self.reason
                .get_or_insert_with(|| "本地观察已停止；不代表远端失败".into());
        }
        self.close_sync();
        self.pull = None;
        self.last_logs.clear();
    }

    pub(crate) fn view(&self, now: u64, writer_live: bool) -> ProgressJob {
        let mut s = self.clone();
        if s.lifecycle == "observing" && !writer_live {
            // 崩溃无法显式 finalize。锁释放是结构证据；事件年龄不是进程死亡证据。
            let last = s.last_event_at_ms.unwrap_or(s.updated_at_ms);
            s.finish(last);
        }
        let observing = s.lifecycle == "observing";
        let m = s.status.as_deref().and_then(membership);
        let unknown = s
            .status
            .as_deref()
            .is_some_and(|status| membership(status).is_none());
        let b = &s.boundaries;
        let starts = [
            b.submitted.or(b.session).or(b.first),
            b.sync_start,
            b.sync_completed.or(b.sync_fallback),
            b.build_start,
            b.artifact_started.or(b.artifact_completed_first),
        ];
        let explicit = [None, None, None, b.build_end, b.artifact_completed_last];
        let tail = if observing { Some(now) } else { b.stream_end };
        let durations: Vec<Option<u64>> = (0..5)
            .map(|i| {
                starts[i].and_then(|start| {
                    explicit[i]
                        .or_else(|| starts[i + 1..].iter().flatten().next().copied())
                        .or(tail)
                        .map(|end| end.saturating_sub(start))
                })
            })
            .collect();
        let artifact_live =
            observing && (starts[4].is_some() || s.status.as_deref() == Some("succeeded"));
        let reached = if artifact_live {
            4
        } else if let Some(stage) = m.filter(|stage| *stage != "terminal") {
            STAGES.iter().position(|key| *key == stage).unwrap()
        } else {
            starts.iter().rposition(Option::is_some).unwrap_or(0)
        };
        let stale = observing
            && s.last_event_at_ms
                .is_some_and(|at| now.saturating_sub(at) > STALE_MS);
        let failed = s.lifecycle == "failed"
            || (!observing && matches!(s.status.as_deref(), Some("failed" | "expired")));
        let canceled = !observing && s.status.as_deref() == Some("canceled");
        let steps = STAGES
            .iter()
            .enumerate()
            .map(|(i, key)| Step {
                key: (*key).into(),
                duration_ms: durations[i],
                state: if unknown || i > reached {
                    "pending"
                } else if i < reached {
                    "done"
                } else if failed {
                    "failed"
                } else if canceled {
                    "canceled"
                } else if stale || s.lifecycle == "stopped" {
                    "stale"
                } else if observing {
                    "current"
                } else {
                    "done"
                }
                .into(),
            })
            .collect();
        let stage = if unknown {
            None
        } else if observing {
            Some(STAGES[reached].to_string())
        } else {
            Some("terminal".into())
        };
        let sync = s
            .sync
            .as_ref()
            .filter(|_| observing && stage.as_deref() == Some("sync"))
            .map(|p| SyncView {
                phase: p.phase.clone(),
                bytes_sent: p.bytes_sent,
                bytes_total: p.bytes_total,
                throughput_bytes_per_second: p.throughput_bytes_per_second,
                eta_ms: p.eta_ms,
                elapsed_ms: p
                    .elapsed_ms
                    .saturating_add(now.saturating_sub(p.recv_at_ms)),
            });
        // 同步的最终统计：**仅观察中**给（终态卡不需要它），且**停在同步段时不给**——那时
        // 有活的 `sync` 采样，两格不同时非空（见 `SyncFinal` 的文档）。判据用 `stage` 而不是
        // "`self.sync` 在不在"：`stage` 是消费端看到的同一份事实，两处口径不会各说各话。
        let sync_final = s
            .sync_final
            .as_ref()
            .filter(|_| observing && stage.as_deref() != Some("sync"))
            .map(|f| SyncFinalView {
                bytes_sent: f.bytes_sent,
                bytes_total: f.bytes_total,
                throughput_bytes_per_second: f.throughput_bytes_per_second,
                eta_ms: f.eta_ms,
                elapsed_ms: f.elapsed_ms,
            });
        // 拉取进度与 `sync` 同一条口径：**只在"正在观察"且真停在产物段时给**。构建跑完了
        // （completed/failed/stopped）却还挂着一条进度，用户会以为还在下——而它不会再有下一帧了。
        let pull = s
            .pull
            .as_ref()
            .filter(|_| observing && stage.as_deref() == Some("artifact"))
            .map(|p| PullView {
                index: p.index,
                mode: p.mode.clone(),
                bytes_received: p.bytes_received,
                bytes_total: p.bytes_total,
                throughput_bytes_per_second: p.throughput_bytes_per_second,
                eta_ms: p.eta_ms,
                elapsed_ms: now.saturating_sub(p.recv_at_ms),
            });
        // 最新日志行也只在"正在观察"时给：终态之后那一行的时刻已经不代表"正在发生"，
        // 而 band 的职责是当前构建的进度显示器（口径见 41 号 §4）。
        let last_log = s
            .last_log
            .as_ref()
            .filter(|_| observing)
            .map(|l| LastLogView {
                line: l.line.clone(),
                at_ms: l.at_ms,
                seq: l.seq,
                source: l.source.clone(),
                stream: l.stream.clone(),
            });
        let last_logs = (observing && stage.as_deref() != Some("terminal") && !s.last_logs.is_empty())
            .then(|| s.last_logs.iter().map(|l| LogLineView {
                line: l.line.clone(),
                at_ms: l.at_ms,
                source: l.source.clone(),
                stream: l.stream.clone(),
            }).collect());
        ProgressJob {
            run_id: s.run_id,
            job_id: s.job_id,
            pending: s.pending,
            status: s.status,
            project: s.project,
            command: s.command,
            runner: s.runner,
            started_at_ms: s.started_at_ms,
            last_event_at_ms: s.last_event_at_ms,
            lifecycle: s.lifecycle,
            stage,
            steps,
            sync,
            sync_final,
            pull,
            last_log,
            last_logs,
            queue: if observing && matches!(m, Some("submit" | "queue")) {
                s.queue
            } else {
                None
            },
            terminal: s.terminal,
            availability: if s.legacy { "legacy" } else { "ok" }.into(),
            reason: s.reason,
            stale,
            unknown_status: unknown,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Step {
    pub(crate) key: String,
    pub(crate) state: String,
    pub(crate) duration_ms: Option<u64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SyncView {
    phase: String,
    bytes_sent: u64,
    bytes_total: u64,
    throughput_bytes_per_second: Option<f64>,
    eta_ms: Option<u64>,
    elapsed_ms: u64,
}

/// 同步最终统计的对外形状。与 `SyncView` 刻意同形（消费端复用同一段渲染），
/// `eta_ms` 恒为 `None`（同步已结束，没有剩余时间）——见 [`SyncFinal`]。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SyncFinalView {
    bytes_sent: u64,
    bytes_total: u64,
    throughput_bytes_per_second: Option<f64>,
    eta_ms: Option<u64>,
    elapsed_ms: u64,
}

/// 产物拉取进度的对外形状（设计 41 §8）。`bytes_total` 为 `None` = 差量：**没有百分比**，
/// 消费方据此只显示已传字节；`eta_ms` 同理为 `None`。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PullView {
    index: u64,
    mode: String,
    bytes_received: u64,
    bytes_total: Option<u64>,
    throughput_bytes_per_second: Option<f64>,
    eta_ms: Option<u64>,
    /// 距这条采样过去了多久——与 `sync.elapsedMs` 同一用途：让百分比/速度那一行在两次
    /// 采样之间**也能走动**，而不是冻在最后一次采样的数字上。
    elapsed_ms: u64,
}

/// 最新一条日志行的对外形状。`line` 已去 ANSI 并截断（写入时就清了，这里不再处理）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LastLogView {
    line: String,
    at_ms: u64,
    seq: u64,
    source: String,
    stream: String,
}

/// 最近展示行的对外形状；旧 lastLog 的 seq 字段保留，新增数组不把来源各自的 seq 当全局序号。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LogLineView {
    line: String,
    at_ms: u64,
    source: String,
    stream: String,
}

/// 一次 `/api/progress` 响应里的一条记录 = 快照 + 读时现算的字段。
///
/// 🔴 **展示数据的透出条件（口径冻结，真机验收按这个读数判）**——除了它们，其余字段
/// 一律照实透出（含终态记录：`terminal`/`status`/`reason` 在终态卡上照样给）：
///
/// | 字段 | 非 null 的条件 | 终态（completed/failed/stopped）时 |
/// |---|---|---|
/// | `sync` | `observing` ∧ `stage == 'sync'` | `null` |
/// | `syncFinal` | `observing` ∧ `stage != 'sync'` ⇒ **与 `sync` 不同时非空** | `null` |
/// | `pull` | `observing` ∧ `stage == 'artifact'` | `null` |
/// | `lastLog` | `observing` | `null` |
/// | `lastLogs` | `observing` ∧ 非终态 ∧ 有展示历史（最多三行） | `null` |
///
/// 为什么终态一律不给：band 是「当前构建的进度显示器」，「还在传/正在下」这类**进行时**的话
/// 在构建结束之后说就是错的（用户会以为还在下）。反过来说，`lock`/`availability`/`terminal`
/// 那些**结果与身份**字段不受此限。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProgressJob {
    pub(crate) run_id: String,
    pub(crate) job_id: Option<String>,
    pub(crate) pending: bool,
    pub(crate) status: Option<String>,
    pub(crate) project: Option<String>,
    pub(crate) command: Vec<String>,
    pub(crate) runner: Option<String>,
    pub(crate) started_at_ms: Option<u64>,
    pub(crate) last_event_at_ms: Option<u64>,
    pub(crate) lifecycle: String,
    pub(crate) stage: Option<String>,
    pub(crate) steps: Vec<Step>,
    pub(crate) sync: Option<SyncView>,
    pub(crate) sync_final: Option<SyncFinalView>,
    pub(crate) pull: Option<PullView>,
    pub(crate) last_log: Option<LastLogView>,
    pub(crate) last_logs: Option<Vec<LogLineView>>,
    pub(crate) queue: Option<QueueInfo>,
    pub(crate) terminal: Option<Terminal>,
    pub(crate) availability: String,
    pub(crate) reason: Option<String>,
    pub(crate) stale: bool,
    pub(crate) unknown_status: bool,
}

/// 独立锁放在历史目录外：Windows 不能 rename 含打开句柄的 pending 目录。
fn lock_path(base: &Path, key: &str) -> PathBuf {
    base.join(".progress-locks")
        .join(format!("{:x}.lock", Sha256::digest(key.as_bytes())))
}
fn try_writer(base: &Path, key: &str) -> io::Result<Option<File>> {
    let path = lock_path(base, key);
    std::fs::create_dir_all(path.parent().unwrap())?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .read(true)
        .open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

/// None=未注册新锁，Some(false)=已注册且空闲，Some(true)=正在持有。
/// 查询不创建锁；旧run/attach不持新锁，不能把None当死亡证据。
fn writer_state(base: &Path, key: &str) -> io::Result<Option<bool>> {
    #[cfg(test)]
    note_lock_probe();
    let path = lock_path(base, key);
    let file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    match file.try_lock() {
        Ok(()) => Ok(Some(false)),
        Err(TryLockError::WouldBlock) => Ok(Some(true)),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

pub(crate) fn writer_live(base: &Path, key: &str) -> io::Result<bool> {
    Ok(writer_state(base, key)? == Some(true))
}

pub(crate) fn read_snapshot(dir: &Path) -> io::Result<Snapshot> {
    let raw = std::fs::read(dir.join(PROGRESS_FILE))?;
    let value: serde_json::Value = serde_json::from_slice(&raw).map_err(io::Error::other)?;
    if value["version"].as_u64() != Some(u64::from(SNAPSHOT_VERSION)) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "进度快照版本不支持",
        ));
    }
    serde_json::from_value(value).map_err(io::Error::other)
}

pub(crate) struct Projection {
    base: PathBuf,
    dir: PathBuf,
    key: String,
    writer: Option<File>,
    pub(crate) snapshot: Snapshot,
    attaching: bool,
    initial_status: bool,
    replay: bool,
    dirty: bool,
    last_flush: u64,
}

impl Projection {
    pub(crate) fn open(
        base: &Path,
        dir: &Path,
        run_id: &str,
        job_id: Option<&str>,
    ) -> io::Result<Self> {
        let key = job_id.unwrap_or(run_id).to_string();
        let writer = try_writer(base, &key)?;
        let mut snapshot = match read_snapshot(dir) {
            Ok(snapshot) => snapshot,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                Snapshot::new(run_id, job_id, job_id.is_some())
            }
            Err(err) => return Err(err),
        };
        let replay = snapshot.lifecycle == "completed";
        if writer.is_some() {
            // 上一次本地失败不说明远端已终态；首个 manager Status 才能裁定回放模式。
            snapshot.lifecycle = "observing".into();
            snapshot.provisional_error = None;
            snapshot.reason = None;
            if !replay {
                snapshot.terminal = None;
            }
        }
        let mut p = Self {
            base: base.into(),
            dir: dir.into(),
            key,
            writer,
            snapshot,
            attaching: job_id.is_some(),
            initial_status: job_id.is_some(),
            replay,
            dirty: true,
            last_flush: 0,
        };
        p.persist(0, true)?;
        Ok(p)
    }

    fn acquire(&mut self) -> io::Result<bool> {
        if self.writer.is_some() {
            return Ok(true);
        }
        self.writer = try_writer(&self.base, &self.key)?;
        if self.writer.is_none() {
            return Ok(false);
        }
        match read_snapshot(&self.dir) {
            Ok(snapshot) => self.snapshot = snapshot,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                // 禁止旧进程接管时覆盖更高版本或损坏快照；显式报告而非回退旧内存。
                self.writer = None;
                return Err(err);
            }
        }
        self.replay = self.snapshot.lifecycle == "completed";
        self.snapshot.lifecycle = "observing".into();
        self.snapshot.provisional_error = None;
        self.snapshot.reason = None;
        if !self.replay {
            self.snapshot.terminal = None;
        }
        self.dirty = true;
        Ok(true)
    }

    pub(crate) fn observe(&mut self, ev: &IdeEvent, at: u64) -> io::Result<()> {
        if !self.acquire()? {
            return Ok(());
        }
        let before = self.snapshot.clone();
        let initial = self.attaching
            && (matches!(ev, IdeEvent::SessionStarted(_))
                || (self.initial_status && matches!(ev, IdeEvent::Status(_))));
        if self.initial_status
            && let IdeEvent::Status(s) = ev
        {
            self.initial_status = false;
            self.replay |= membership(&job_status_str(s.job_status)) == Some("terminal");
            if !self.replay
                && matches!(
                    s.job_status,
                    JobStatus::Waiting | JobStatus::Leased | JobStatus::Syncing
                )
            {
                // 新观察会话真正恢复同步，不与旧会话终结后迟到的进度帧混同。
                self.snapshot.sync_closed = false;
            }
        }
        self.snapshot.observe(ev, at, self.replay, initial);
        self.dirty = true;
        // 非 Log 事件立即落盘；Log 仅心跳，5 秒一刷，不让日志刷盘放大。
        let force = !matches!(ev, IdeEvent::Log(_)) || before.lifecycle != self.snapshot.lifecycle;
        self.persist(at, force)
    }

    pub(crate) fn promote(&mut self, dir: &Path, job_id: &str) -> io::Result<()> {
        self.dir = dir.into();
        if self.key != job_id {
            // 先拿目标锁再释放 pending 锁；另一个 attach 已占目标锁时放弃写，不争抢。
            let next = try_writer(&self.base, job_id)?;
            self.writer = next;
            self.key = job_id.into();
            if let Ok(existing) = read_snapshot(dir)
                && existing.run_id != self.snapshot.run_id
            {
                // attach 抢先建目录时仍保留原 run 的身份和已知边界，未知一侧不覆盖已知值。
                self.snapshot.legacy |= existing.legacy;
            }
        }
        self.snapshot.job_id = Some(job_id.into());
        self.snapshot.pending = false;
        self.dirty = true;
        self.persist(self.snapshot.updated_at_ms, true)
    }

    pub(crate) fn finish(&mut self, at: u64) -> io::Result<()> {
        if self.writer.is_some() {
            self.snapshot.finish(at);
            self.dirty = true;
            self.persist(at, true)?;
            self.writer = None;
        }
        Ok(())
    }

    fn persist(&mut self, at: u64, force: bool) -> io::Result<()> {
        if self.writer.is_none()
            || !self.dirty
            || (!force && at.saturating_sub(self.last_flush) < FLUSH_MS)
        {
            return Ok(());
        }
        let bytes = serde_json::to_vec(&self.snapshot).map_err(io::Error::other)?;
        crate::fs_atomic::write(&self.dir.join(PROGRESS_FILE), &bytes)?;
        self.dirty = false;
        self.last_flush = at;
        Ok(())
    }
}

/// 到期历史的可恢复跳过表。进程内缓存，daemon 重启清空，不落盘，不是第二份权威账。
///
/// 两档分开，因为 **fcntl 锁不改 `progress.json` / `meta.json` 的 mtime、长度或 inode**：
/// - `settled`：磁盘快照**已经**是 `completed` / `failed` / `stopped`。排除不看锁。
///   指纹未变就整段跳过（不读 JSON、不探锁）。重新 attach / 原子替换会改指纹。
/// - `lock_idle`：这一拍是因为**没人持锁**才排除（observing 被合成终态，或 unknown 降级）。
///   只记住指纹和当时的锁类别；下一拍**仍探锁**。锁变成持有，或未注册/空闲对调，就掉缓存走完整判定。
///   不能把「没人持锁」记成永久事实——那会把后来才拿锁、但还没改快照的记录藏掉。
///
/// 活条目、未过窗、持锁 unknown 不进任何一档。指纹优先 `progress.json`，没有才退到 `meta.json`；
/// 两个文件都没有就不缓存。
#[derive(Debug, Default)]
pub(crate) struct CollectCache {
    settled: HashMap<PathBuf, (u64, u64, u64)>,
    lock_idle: HashMap<PathBuf, LockIdle>,
}

#[derive(Debug)]
struct LockIdle {
    fp: (u64, u64, u64),
    /// `writer_live` / `writer_state` 用的键（jobId，pending 则是 runId）。
    key: String,
    kind: IdleKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdleKind {
    /// 磁盘快照仍是 observing，本拍因没人持锁才被合成终态后排除。
    SnapshotNotHeld,
    /// unknown 降级路径当时的 `writer_state`（`None` 未注册，`Some(false)` 已注册且空闲）。
    Writer(Option<bool>),
}

impl CollectCache {
    fn remember_settled(&mut self, dir: PathBuf, fp: Option<(u64, u64, u64)>) {
        self.lock_idle.remove(&dir);
        if let Some(fp) = fp {
            self.settled.insert(dir, fp);
        }
    }

    fn remember_lock_idle(
        &mut self,
        dir: PathBuf,
        fp: Option<(u64, u64, u64)>,
        key: &str,
        kind: IdleKind,
    ) {
        self.settled.remove(&dir);
        if matches!(kind, IdleKind::Writer(Some(true))) {
            return;
        }
        let Some(fp) = fp else { return };
        self.lock_idle.insert(
            dir,
            LockIdle {
                fp,
                key: key.to_string(),
                kind,
            },
        );
    }
}

#[cfg(test)]
thread_local! {
    static FULL_EVALS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static LOCK_PROBES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn note_full_eval() {
    FULL_EVALS.with(|n| n.set(n.get() + 1));
}

#[cfg(test)]
fn take_full_evals() -> u32 {
    FULL_EVALS.with(|n| {
        let value = n.get();
        n.set(0);
        value
    })
}

#[cfg(test)]
fn note_lock_probe() {
    LOCK_PROBES.with(|n| n.set(n.get() + 1));
}

#[cfg(test)]
fn take_lock_probes() -> u32 {
    LOCK_PROBES.with(|n| {
        let value = n.get();
        n.set(0);
        value
    })
}

/// 判定指纹：优先 `progress.json`，缺失时退到 `meta.json`；两者都没有 ⇒ `None`（不缓存）。
fn fingerprint(dir: &Path) -> Option<(u64, u64, u64)> {
    fn fp(path: &Path) -> Option<(u64, u64, u64)> {
        let meta = std::fs::metadata(path).ok()?;
        let mtime = meta
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_millis() as u64;
        Some((mtime, meta.len(), file_ino(&meta)))
    }
    fp(&dir.join(PROGRESS_FILE)).or_else(|| fp(&dir.join("meta.json")))
}

fn file_ino(meta: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        std::os::unix::fs::MetadataExt::ino(meta)
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        0
    }
}

/// 终结保留 30 秒，停止观察保留 10 分钟；不猜远端是否仍活跃。
/// 快照读不出来的记录另有两条上界：已注册且空闲的按 10 分钟、未注册锁（旧进程残留）
/// 按 `UNREGISTERED_MAX_AGE_MS`（1 小时）；持锁者一律不按年龄裁。
#[cfg(test)]
pub(crate) fn collect(home: &Path, now: u64) -> io::Result<Vec<ProgressJob>> {
    collect_with_cache(home, now, &mut CollectCache::default())
}

/// 带跳过表的采集（HTTP 每请求走这里；测试可直接调 `collect`）。
pub(crate) fn collect_with_cache(
    home: &Path,
    now: u64,
    cache: &mut CollectCache,
) -> io::Result<Vec<ProgressJob>> {
    let base = home.join("history");
    let entries = match std::fs::read_dir(&base) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
        Err(err) => return Err(err),
    };
    let mut dirs = vec![];
    for entry in entries {
        let path = entry?.path();
        if !path.is_dir() {
            continue;
        }
        match path.file_name().and_then(|n| n.to_str()) {
            Some(".trash" | ".progress-locks") => continue,
            Some("pending") => {
                for entry in std::fs::read_dir(path)? {
                    let path = entry?.path();
                    if path.is_dir() {
                        dirs.push((path, true));
                    }
                }
            }
            _ => dirs.push((path, false)),
        }
    }
    let mut jobs = vec![];
    for (dir, pending) in dirs {
        // 指纹未变才允许走捷径。变了（新 job、attach、原子替换）就掉缓存，重新完整判定。
        let fp = fingerprint(&dir);
        if let Some(fp) = fp {
            if cache.settled.get(&dir).is_some_and(|hit| *hit == fp) {
                continue;
            }
            if let Some(idle) = cache.lock_idle.get(&dir)
                && idle.fp == fp
            {
                // 负活性不能靠文件指纹续命：这一拍仍探锁。类别没变才跳过读 JSON。
                let state = writer_state(&base, &idle.key)?;
                let unchanged = match idle.kind {
                    IdleKind::SnapshotNotHeld => state != Some(true),
                    IdleKind::Writer(class) => state == class,
                };
                if unchanged {
                    continue;
                }
            }
        }
        cache.settled.remove(&dir);
        cache.lock_idle.remove(&dir);
        #[cfg(test)]
        note_full_eval();
        match read_snapshot(&dir) {
            Ok(s) => {
                let key = if s.pending {
                    s.run_id.as_str()
                } else {
                    s.job_id.as_deref().unwrap_or(&s.run_id)
                };
                let live = writer_live(&base, key)?;
                let view = s.view(now, live);
                let age = now.saturating_sub(s.updated_at_ms);
                // 磁盘上已经是终态才整段跳过。observing 被「没人持锁」合成成 stopped/failed
                // 时，下一拍还得探锁，否则重新拿锁但还没改文件的记录会消失。
                let on_disk_terminal =
                    matches!(s.lifecycle.as_str(), "completed" | "failed" | "stopped");
                let skip_terminal =
                    matches!(view.lifecycle.as_str(), "completed" | "failed") && age > 30_000;
                let skip_stopped = view.lifecycle == "stopped" && age > STALE_MS;
                if skip_terminal || skip_stopped {
                    if on_disk_terminal {
                        cache.remember_settled(dir, fp);
                    } else {
                        cache.remember_lock_idle(dir, fp, key, IdleKind::SnapshotNotHeld);
                    }
                    continue;
                }
                jobs.push(view);
            }
            Err(err) => {
                // 降级只读小 meta，绝不解析 NDJSON；损坏 meta 使整体显式失败。
                let meta = match std::fs::read(dir.join("meta.json")) {
                    Ok(raw) => serde_json::from_slice::<serde_json::Value>(&raw)
                        .map_err(io::Error::other)?,
                    Err(e)
                        if e.kind() == io::ErrorKind::NotFound
                            && err.kind() == io::ErrorKind::NotFound
                            && !pending =>
                    {
                        // 快照和 meta 都没有：没有指纹，不缓存。下一拍仍 stat。
                        continue;
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => serde_json::json!({}),
                    Err(e) => return Err(e),
                };
                let id = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
                let writer = writer_state(&base, &id)?;
                if writer != Some(true)
                    && meta["finishedAt"]
                        .as_u64()
                        .is_some_and(|at| now.saturating_sub(at) > 30_000)
                {
                    cache.remember_lock_idle(dir, fp, &id, IdleKind::Writer(writer));
                    continue;
                }
                // 只有已注册新机制、明确无持锁者且真实事件时刻超窗，才裁掉unknown。
                // 未注册legacy/未知时刻保留；不拿mtime或纯年龄冒充旧进程死亡。
                if writer == Some(false)
                    && meta["lastEventAtMs"]
                        .as_u64()
                        .is_some_and(|at| now.saturating_sub(at) > STALE_MS)
                {
                    cache.remember_lock_idle(dir, fp, &id, IdleKind::Writer(writer));
                    continue;
                }
                // 未注册锁的残留也要有上界：那条「不按年龄判死」防的是分钟级升级窗口，
                // 而残留记录的事件年龄是**小时/天**级（实测中位数 491 小时）⇒ 没有这条，
                // 它们会永久占位、每次轮询都进响应。仍只看真实事件时刻，不拿 mtime 兜底；
                // 持锁者与没有事件时刻的记录照旧保留（与上一条同一套判据）。
                if writer != Some(true)
                    && meta["lastEventAtMs"]
                        .as_u64()
                        .is_some_and(|at| now.saturating_sub(at) > UNREGISTERED_MAX_AGE_MS)
                {
                    cache.remember_lock_idle(dir, fp, &id, IdleKind::Writer(writer));
                    continue;
                }
                let run_id = meta["invocationId"].as_str().unwrap_or(&id);
                let job_id = meta["jobId"]
                    .as_str()
                    .or_else(|| (!pending).then_some(id.as_ref()));
                let mut s = Snapshot::new(run_id, job_id, true);
                s.pending = pending;
                s.status = meta["status"]
                    .as_str()
                    .or_else(|| meta["childState"].as_str())
                    .map(str::to_string);
                s.project = meta["project"].as_str().map(str::to_string);
                s.runner = meta["runnerName"].as_str().map(str::to_string);
                s.command = meta["command"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                s.started_at_ms = meta["startedAt"].as_u64();
                s.last_event_at_ms = meta["lastEventAtMs"].as_u64();
                let mut view = s.view(now, true);
                view.availability = match err.kind() {
                    io::ErrorKind::NotFound => "missing",
                    io::ErrorKind::Unsupported => "unsupported",
                    _ => "unreadable",
                }
                .into();
                view.reason = Some(err.to_string());
                view.lifecycle = "unknown".into();
                view.stage = None;
                for step in &mut view.steps {
                    step.state = "pending".into();
                    step.duration_ms = None;
                }
                jobs.push(view);
            }
        }
    }
    jobs.sort_by(|a, b| {
        b.started_at_ms
            .cmp(&a.started_at_ms)
            .then_with(|| a.run_id.cmp(&b.run_id))
    });
    Ok(jobs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ide::events::*;

    #[test]
    fn pending_is_null_and_quiet_duration_keeps_ticking() {
        let mut p = Snapshot::new("run", None, false);
        assert_eq!(p.view(100, true).status, None);
        p.observe(
            &IdeEvent::SessionStarted(SessionStartedEvent {
                protocol_version: 2,
                client_version: "test".into(),
                cwd: "project".into(),
                command: vec!["echo".into()],
            }),
            100,
            false,
            false,
        );
        assert_eq!(p.view(900, true).steps[0].duration_ms, Some(800));
        assert_eq!(p.view(1900, true).steps[0].duration_ms, Some(1800));
    }

    #[test]
    fn error_is_provisional_until_observation_really_finishes() {
        let mut p = Snapshot::new("run", None, false);
        p.observe(
            &IdeEvent::Error(ErrorEvent {
                job_id: None,
                stage: "sync".into(),
                code: "INFRA".into(),
                message: "error".into(),
                retryable: true,
                exit_code: 3,
            }),
            100,
            false,
            false,
        );
        assert_eq!(p.view(200, true).lifecycle, "observing");
        assert_eq!(p.view(200, false).lifecycle, "failed");
        p.observe(
            &IdeEvent::Completed(CompletedEvent {
                job_id: None,
                job_status: TerminalJobStatus::Succeeded,
                exit_code: 0,
                duration_ms: 10,
            }),
            300,
            false,
            false,
        );
        assert_eq!(p.view(400, false).lifecycle, "completed");
        assert_eq!(p.view(400, false).status.as_deref(), Some("succeeded"));
    }

    #[test]
    fn remote_success_does_not_hide_artifact_workflow() {
        let mut p = Snapshot::new("run", Some("job"), false);
        p.observe(
            &IdeEvent::Status(StatusEvent {
                job_id: "job".into(),
                job_status: JobStatus::Succeeded,
                runner_phase: None,
                timestamp: 100,
                error_code: None,
            }),
            100,
            false,
            false,
        );
        let view = p.view(200, true);
        assert_eq!(view.stage.as_deref(), Some("artifact"));
        assert_eq!(view.steps[4].state, "current");
    }

    fn temp_base() -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "forge-progress-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }
    fn status(status: JobStatus) -> IdeEvent {
        IdeEvent::Status(StatusEvent {
            job_id: "job".into(),
            job_status: status,
            runner_phase: None,
            timestamp: 100,
            error_code: None,
        })
    }
    fn completed() -> IdeEvent {
        IdeEvent::Completed(CompletedEvent {
            job_id: Some("job".into()),
            job_status: TerminalJobStatus::Succeeded,
            exit_code: 0,
            duration_ms: 100,
        })
    }

    fn artifact_progress(mode: ArtifactMode, received: u64, total: Option<u64>) -> IdeEvent {
        IdeEvent::ArtifactProgress(ArtifactProgressEvent {
            job_id: "job".into(),
            index: 0,
            name: "app.apk".into(),
            bytes_received: received,
            bytes_total: total,
            mode,
            throughput_bytes_per_second: 1024.0,
            // 与生成端同一条不变式：**没有总数就没有 ETA**（差量不允许外推剩余时间）。
            eta_ms: total.map(|_| 1000),
        })
    }

    fn runner_log(seq: u64, line: &str) -> IdeEvent {
        IdeEvent::Log(LogEvent::runner("job", LogTransport::JobTransport, LogStream::Stdout, seq, line))
    }

    /// 拉取进度：只在"正在观察且停在产物段"时透出；差量的 `bytesTotal` 一路保持 `null`。
    #[test]
    fn pull_is_exposed_only_while_observing_the_artifact_stage() {
        let mut p = Snapshot::new("run", Some("job"), false);
        p.observe(&artifact_progress(ArtifactMode::Full, 250, Some(1000)), 400, false, false);
        // 还没进产物段（状态还在 running 的别处）：产物段的采样不该抢在阶段之前出现。
        p.observe(&status(JobStatus::Running), 500, false, false);
        assert!(p.view(600, true).pull.is_none(), "构建段不该显示产物拉取进度");

        p.observe(&status(JobStatus::Succeeded), 550, false, false);
        p.observe(&artifact_progress(ArtifactMode::Full, 250, Some(1000)), 560, false, false);
        let view = p.view(600, true);
        assert_eq!(view.stage.as_deref(), Some("artifact"));
        let pull = view.pull.expect("观测中且停在产物段时必须透出 pull");
        assert_eq!(pull.bytes_received, 250);
        assert_eq!(pull.bytes_total, Some(1000));
        assert_eq!(pull.mode, "full");

        // 差量：没有总数 ⇒ 没有百分比（`bytesTotal` 保持 null，不是拿 size 补一个）。
        p.observe(&artifact_progress(ArtifactMode::Delta, 4096, None), 570, false, false);
        let view = p.view(600, true);
        let pull = view.pull.expect("差量同样要透出（只是没有总数）");
        assert_eq!(pull.mode, "delta");
        assert_eq!(pull.bytes_total, None, "差量不许伪造总数");
        assert_eq!(pull.eta_ms, None);

        // 产物拉完 ⇒ 进度作废（band 不该挂着一个已经结束的百分比）。
        p.observe(&artifact_completed(), 600, false, false);
        assert!(p.view(700, true).pull.is_none(), "artifact_completed 之后必须清空 pull");

        // 终态之后一律不透出（与 sync 同一条口径）。
        p.observe(&artifact_progress(ArtifactMode::Full, 999, Some(1000)), 700, false, false);
        p.observe(&completed(), 800, false, false);
        assert!(p.view(900, true).pull.is_none(), "终态之后不该再有拉取进度");
    }

    /// 最新日志行：只留最新一条、去 ANSI、按字符截断，且**只在观察中透出**。
    #[test]
    fn last_log_keeps_only_the_latest_line_and_is_hidden_after_terminal() {
        let mut p = Snapshot::new("run", Some("job"), false);
        p.observe(&runner_log(1, "第一行"), 100, false, false);
        p.observe(&runner_log(2, "\u{1b}[32m第二行\u{1b}[0m"), 200, false, false);
        let view = p.view(300, true);
        let log = view.last_log.expect("观察中必须有最新日志行");
        assert_eq!(log.line, "第二行", "ANSI 转义必须被去掉");
        assert_eq!(log.seq, 2, "只留最新一条");
        assert_eq!(log.at_ms, 200);
        assert_eq!(log.source, "runner");
        assert_eq!(log.stream, "stdout");

        p.observe(&completed(), 400, false, false);
        assert!(p.view(500, true).last_log.is_none(), "终态之后不再透出日志行");
    }

    /// runner 到达后优先于 client；忽略展示行不等于忽略心跳，快照重读后仍保留来源优先级。
    #[test]
    fn runner_log_wins_over_later_client_lines_without_losing_heartbeat() {
        let mut p = Snapshot::new("run", Some("job"), false);
        p.observe(&IdeEvent::Log(LogEvent::client(LogStream::Stdout, 99, "提交中")), 100, false, false);
        p.observe(&IdeEvent::Log(LogEvent::client(LogStream::Stdout, 100, "同步中")), 150, false, false);
        assert_eq!(p.view(160, true).last_log.unwrap().line, "同步中", "尚无 runner 行时取最新 client");
        p.observe(&runner_log(1, "编译中"), 200, false, false);
        assert_eq!(p.view(210, true).last_log.unwrap().line, "编译中", "不同来源的 seq 不能拿来排序");
        let mut p: Snapshot = serde_json::from_value(serde_json::to_value(p).unwrap()).unwrap();
        p.observe(&IdeEvent::Log(LogEvent::client(LogStream::Stderr, 101, "拉取中")), 250, false, false);
        let view = p.view(260, true);
        let log = view.last_log.unwrap();
        assert_eq!(log.line, "编译中", "后到 client 不覆盖已保存的 runner 行");
        assert_eq!(log.source, "runner");
        assert_eq!(log.at_ms, 200, "展示行时间仍对应 runner 行，而非最新心跳");
        assert_eq!(view.last_event_at_ms, Some(250), "client 行仍推进真实心跳");
        p.observe(&runner_log(2, "编译完成"), 300, false, false);
        assert_eq!(p.view(310, true).last_log.unwrap().line, "编译完成", "后到 runner 更新展示行");
    }

    #[test]
    fn last_logs_keep_three_display_lines_in_order_and_hide_after_terminal() {
        let mut p = Snapshot::new("run", Some("job"), false);
        assert!(p.view(0, true).last_logs.is_none(), "尚无展示行时不补造空历史");
        for seq in 1..=4 {
            p.observe(&runner_log(seq, &format!("第{seq}行")), seq * 100, false, false);
        }
        let view = p.view(450, true);
        let logs = view.last_logs.unwrap();
        assert_eq!(logs.iter().map(|l| l.line.as_str()).collect::<Vec<_>>(), ["第2行", "第3行", "第4行"]);
        assert_eq!(logs.iter().map(|l| l.at_ms).collect::<Vec<_>>(), [200, 300, 400]);
        assert_eq!(view.last_log.unwrap().line, "第4行", "旧插件读的单行字段保持原语义");
        p.observe(&IdeEvent::Log(LogEvent::client(LogStream::Stdout, 99, "本地提示")), 500, false, false);
        assert_eq!(p.last_logs.len(), 3, "后到 client 不进入展示历史");
        assert_eq!(p.last_logs.last().unwrap().line, "第4行");
        assert_eq!(p.last_event_at_ms, Some(500), "client 仍推进心跳");
        assert!(p.view(510, false).last_logs.is_none(), "写者退出时不再透出历史行");
        let mut stopped = p.clone();
        stopped.finish(520);
        assert!(stopped.last_logs.is_empty(), "停止观察时清空新数组");
        assert!(stopped.view(530, true).last_logs.is_none());
        p.observe(&completed(), 600, false, false);
        assert!(p.last_logs.is_empty(), "Completed 清空新数组，不改旧单行字段");
        assert!(p.view(610, true).last_logs.is_none(), "终态历史行必须为 null");
        assert!(p.view(610, true).last_log.is_none(), "旧单行终态隐藏纪律不变");
        p.observe(&runner_log(5, "终态尾部日志"), 700, false, false);
        assert!(p.last_logs.is_empty(), "终态后迟到日志不重新填回展示历史");
        assert!(p.view(710, true).last_logs.is_none());
    }

    /// 日志行的清洗规则（`clean_log_line`）：ANSI 三种序列、C0 控制字符、按**字符**截断。
    #[test]
    fn clean_log_line_strips_escapes_and_truncates_by_chars_not_bytes() {
        // CSI（颜色）+ 两字节 ESC 序列 + CR（构建进度条常用）+ OSC。
        assert_eq!(clean_log_line("\u{1b}[32m绿\u{1b}[0m"), "绿");
        assert_eq!(clean_log_line("a\u{1b}(Bb"), "ab", "两字节 ESC 序列也要剥掉");
        assert_eq!(clean_log_line("progress 10%\rprogress 20%"), "progress 10%progress 20%");
        assert_eq!(clean_log_line("标题\u{1b}]0;窗口名\u{7}正文"), "标题正文", "OSC 到 BEL 为止");
        assert_eq!(clean_log_line("标题\u{1b}]8;;https://x\u{1b}\\正文"), "标题正文", "OSC 到 ST 为止");
        assert_eq!(
            clean_log_line("制表\t保留"),
            "制表 保留",
            "制表符换成空格：直接删会把 `foo\tbar` 粘成 `foobar`"
        );
        // 按字符截断：161 个汉字必须截在 160 个字符上（按字节截会切出半个汉字）。
        let long = "汉".repeat(200);
        let cleaned = clean_log_line(&long);
        assert_eq!(cleaned.chars().count(), LAST_LOG_MAX_CHARS + 1, "160 个字符 + 一个省略号");
        assert!(cleaned.ends_with('…'), "截断了就要标出来");
        assert!(cleaned.starts_with("汉"));
    }

    /// 升级窗口的兼容性：老版本写出的 progress.json 没有 `pull`/`last_log` 两格，
    /// **必须仍然解析成功**——否则一次升级会让所有在飞的快照变成"读不出"⇒ band 上一屏假故障。
    /// （这条性质来自 `Option` 字段在 serde 里天然可缺失；测试钉的是**性质**，不是那个属性——
    /// 谁把字段类型改成非 Option、或给结构体加 `deny_unknown_fields`，这条就红。）
    #[test]
    fn snapshot_without_the_new_fields_still_parses() {
        let dir = temp_base();
        // 逐字写一份"改动之前"的快照（缺少 pull/lastLog 两格）。
        // 冻结历史版本字面 1，不跟 SNAPSHOT_VERSION：误涨版本时仍必须能读旧 v1。
        let old = serde_json::json!({
            "version": 1,
            "runId": "run",
            "jobId": "job",
            "pending": false,
            "status": "running",
            "project": null,
            "command": [],
            "runner": null,
            "startedAtMs": 100,
            "lastEventAtMs": 200,
            "updatedAtMs": 200,
            "lifecycle": "observing",
            "reason": null,
            "legacy": false,
            "boundaries": {},
            "sync": null,
            "syncClosed": false,
            "queue": null,
            "terminal": null,
            "provisionalError": null,
        });
        std::fs::write(dir.join(PROGRESS_FILE), serde_json::to_vec(&old).unwrap()).unwrap();
        let read = read_snapshot(&dir).expect("老快照必须仍可读（新字段走 serde(default)）");
        assert_eq!(read.status.as_deref(), Some("running"));
        let view = read.view(300, true);
        assert!(view.sync_final.is_none(), "旧快照没有最终统计，不能补造");
        assert!(view.pull.is_none());
        assert!(view.last_log.is_none());
        assert!(view.last_logs.is_none(), "旧快照没有最近三行，不能补造历史");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn artifact_completed() -> IdeEvent {
        IdeEvent::ArtifactCompleted(ArtifactCompletedEvent {
            job_id: "job".into(),
            index: 0,
            name: "app.apk".into(),
            relative_path: "out/app.apk".into(),
            local_path: "/tmp/app.apk".into(),
            sha256: "a".repeat(64),
            mode: ArtifactMode::Full,
            bytes_transferred: 1000,
            saved_bytes: 0,
        })
    }

    /// 同步最终统计：与 `sync` **不同时非空**，且终态之后不再透出。
    ///
    /// 这条用例的动机是真机事实：小同步（< 1 MiB）**压根不发 `sync_progress` 采样**
    /// （`sync/progress.rs` 的 `MIN_PROGRESS_BYTES`），真机样本 `job_2qYuQ6BTm_J_` 2560B/2.085s
    /// ⇒ 0 条采样；那时同步段本来只能显示「这次响应里没有同步采样」，而 `sync_completed`
    /// 恒带 bytes/duration/throughput，这一格就是唯一能说出"传了多少、多快"的地方。
    #[test]
    fn sync_final_carries_the_completed_stats_and_never_coexists_with_the_live_sample() {
        let mut p = Snapshot::new("run", Some("job"), false);
        // ① 只有 status syncing、还没 sync_completed：两个字段都是 null（没有可说的数字）。
        p.observe(&status(JobStatus::Syncing), 100, false, false);
        assert!(p.view(150, true).sync_final.is_none());
        assert!(p.view(150, true).sync.is_none());

        // ② 有采样且在同步段内 ⇒ `sync` 有值、`syncFinal` 必须**仍然为 null**（不同时非空）。
        p.observe(
            &IdeEvent::SyncProgress(SyncProgressEvent {
                job_id: "job".into(),
                phase: "transferring".into(),
                mode: Some(SyncMode::Full),
                bytes_sent: 10,
                bytes_total: 100,
                elapsed_ms: 50,
                throughput_bytes_per_second: 2.0,
                eta_ms: Some(45),
            }),
            200,
            false,
            false,
        );
        let view = p.view(250, true);
        assert_eq!(view.stage.as_deref(), Some("sync"));
        assert!(view.sync.is_some(), "同步段内必须有活采样");
        assert!(view.sync_final.is_none(), "同步段内不许同时给最终统计");

        // ③ sync_completed 之后离开同步段 ⇒ 活的采样被清、最终统计上场。
        p.observe(
            &IdeEvent::SyncCompleted(SyncCompletedEvent {
                job_id: "job".into(),
                mode: SyncMode::Full,
                files: 1,
                bytes: 2560,
                duration_ms: 2085,
                throughput_bytes_per_second: 1227.9,
            }),
            300,
            false,
            false,
        );
        // 已收到最终统计、但状态仍停在 syncing：真正验证 stage 闸门，而不是拿空槽测空。
        assert!(p.sync_final.is_some(), "原始快照必须已经保存最终统计");
        let still_syncing = p.view(305, true);
        assert_eq!(still_syncing.stage.as_deref(), Some("sync"));
        assert!(still_syncing.sync.is_none(), "完成事件必须清掉活采样");
        assert!(still_syncing.sync_final.is_none(), "停在同步段时必须隐藏已保存的最终统计");
        p.observe(&status(JobStatus::Running), 310, false, false);
        let view = p.view(400, true);
        assert!(view.sync.is_none(), "同步已关闭，采样必须清掉");
        let fin = view.sync_final.expect("离开同步段后必须有最终统计");
        assert_eq!(fin.bytes_sent, 2560);
        assert_eq!(fin.bytes_total, 2560, "同步已完成 ⇒ 已传即总量");
        assert_eq!(fin.elapsed_ms, 2085);
        assert_eq!(fin.throughput_bytes_per_second, Some(1227.9), "最终速度必须照抄事件，不能拿读时耗时重算");
        assert_eq!(fin.eta_ms, None, "已结束的传输没有剩余时间");
        assert!(p.view(450, true).sync_final.is_some(), "观察中必须仍给最终统计");
        assert!(p.view(450, false).sync_final.is_none(), "写者已退出时必须隐藏最终统计");
        let mut stopped = p.clone();
        stopped.finish(450);
        assert!(stopped.view(460, true).sync_final.is_none(), "显式停止观察时必须隐藏最终统计");

        // ④ 终态之后不透出（终态卡不需要它）。
        p.observe(&completed(), 500, false, false);
        assert!(p.view(600, true).sync_final.is_none(), "终态之后不再给同步最终统计");
    }

    #[test]
    fn one_writer_and_attach_takes_over_without_resetting_boundaries() {
        let base = temp_base();
        let pending = base.join("pending/run");
        std::fs::create_dir_all(&pending).unwrap();
        let mut run = Projection::open(&base, &pending, "run", None).unwrap();
        run.observe(&status(JobStatus::Running), 100).unwrap();
        let dir = base.join("job");
        std::fs::rename(&pending, &dir).unwrap();
        run.promote(&dir, "job").unwrap();
        assert!(writer_live(&base, "job").unwrap());
        let mut attach = Projection::open(&base, &dir, "attach", Some("job")).unwrap();
        attach.observe(&status(JobStatus::Syncing), 500).unwrap();
        assert_eq!(
            read_snapshot(&dir).unwrap().status.as_deref(),
            Some("running")
        );
        run.finish(600).unwrap();
        attach.observe(&status(JobStatus::Running), 700).unwrap();
        assert_eq!(read_snapshot(&dir).unwrap().run_id, "run");
        assert_eq!(
            read_snapshot(&dir).unwrap().boundaries.build_start,
            Some(100)
        );
        assert_eq!(read_snapshot(&dir).unwrap().lifecycle, "observing");
        attach.finish(800).unwrap();
        drop((run, attach));
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn terminal_replay_preserves_original_end_and_new_machine_keeps_unknown_times() {
        let base = temp_base();
        let pending = base.join("pending/run");
        std::fs::create_dir_all(&pending).unwrap();
        let mut run = Projection::open(&base, &pending, "run", None).unwrap();
        run.observe(&status(JobStatus::Running), 100).unwrap();
        run.observe(&completed(), 200).unwrap();
        run.finish(300).unwrap();
        let mut replay = Projection::open(&base, &pending, "attach", Some("job")).unwrap();
        replay.observe(&status(JobStatus::Succeeded), 900).unwrap();
        replay.observe(&completed(), 1000).unwrap();
        assert_eq!(
            read_snapshot(&pending)
                .unwrap()
                .terminal
                .unwrap()
                .finished_at_ms,
            200
        );
        replay.finish(1100).unwrap();
        let fresh = base.join("other");
        std::fs::create_dir_all(&fresh).unwrap();
        let mut attach = Projection::open(&base, &fresh, "fresh", Some("other")).unwrap();
        attach.observe(&status(JobStatus::Running), 1000).unwrap();
        attach
            .observe(
                &IdeEvent::Log(LogEvent::client(LogStream::Stdout, 1, "line")),
                1100,
            )
            .unwrap();
        let view = attach.snapshot.view(1200, true);
        assert_eq!(view.availability, "legacy");
        assert!(view.steps.iter().all(|s| s.duration_ms.is_none()));
        attach.finish(1300).unwrap();
        drop((run, replay, attach));
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn unknown_status_is_explicit_and_sync_never_reopens_after_close() {
        let mut p = Snapshot::new("run", Some("job"), false);
        let progress = IdeEvent::SyncProgress(SyncProgressEvent {
            job_id: "job".into(),
            phase: "preparing".into(),
            mode: None,
            bytes_sent: 0,
            bytes_total: 0,
            elapsed_ms: 10,
            throughput_bytes_per_second: 0.0,
            eta_ms: None,
        });
        p.observe(&progress, 100, false, false);
        p.observe(&status(JobStatus::Running), 200, false, false);
        p.observe(&completed(), 300, false, false);
        p.observe(&progress, 400, false, false);
        assert!(p.sync.is_none());
        p.status = Some("future-status".into());
        let view = p.view(500, true);
        assert!(view.unknown_status);
        assert_eq!(view.stage, None);
        assert!(view.steps.iter().all(|s| s.state == "pending"));
    }

    #[test]
    fn sink_projection_survives_ndjson_limit_and_promote() {
        use crate::ide::file_sink::{self, Limits, test_support};
        let base = temp_base();
        let limits = Limits::with_events_bytes(1);
        let guard = test_support::install_with_limits(&base, "run", None, limits);
        test_support::current().write(&status(JobStatus::Running));
        file_sink::promote_to_job("job").unwrap();
        test_support::current().write(&completed());
        let projection = read_snapshot(&base.join("job")).unwrap();
        assert_eq!(projection.lifecycle, "completed");
        assert_eq!(projection.status.as_deref(), Some("succeeded"));
        assert_eq!(
            std::fs::metadata(base.join("job/events.ndjson"))
                .unwrap()
                .len(),
            0
        );
        file_sink::finish_observation();
        drop(guard);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn phases_dynamic_elapsed_log_heartbeat_and_artifact_failure_are_independent() {
        let mut p = Snapshot::new("run", Some("job"), false);
        p.observe(&status(JobStatus::Syncing), 100, false, false);
        for (i, phase) in ["preparing", "transferring", "applying"].iter().enumerate() {
            let at = 200 + i as u64 * 100;
            p.observe(
                &IdeEvent::SyncProgress(SyncProgressEvent {
                    job_id: "job".into(),
                    phase: (*phase).into(),
                    mode: None,
                    bytes_sent: 10,
                    bytes_total: 100,
                    elapsed_ms: 50,
                    throughput_bytes_per_second: 2.0,
                    eta_ms: Some(45),
                }),
                at,
                false,
                false,
            );
            let sync = p.view(at + 25, true).sync.unwrap();
            assert_eq!(sync.phase, *phase);
            assert_eq!(sync.elapsed_ms, 75);
            assert_eq!(sync.bytes_sent, 10, "不外推已传字节");
            assert_eq!(sync.eta_ms, Some(45), "ETA 原样透传");
        }
        p.observe(&status(JobStatus::Running), 500, false, false);
        p.observe(
            &IdeEvent::Log(LogEvent::client(LogStream::Stdout, 1, "line")),
            1000,
            false,
            false,
        );
        assert_eq!(p.last_event_at_ms, Some(1000));
        assert!(!p.view(600_999, true).stale);
        assert!(p.view(601_001, true).stale);
        p.observe(&status(JobStatus::Succeeded), 1100, false, false);
        p.observe(
            &IdeEvent::ArtifactStarted(ArtifactStartedEvent {
                job_id: "job".into(),
                index: 0,
                name: "out".into(),
                size: 100,
            }),
            1200,
            false,
            false,
        );
        p.observe(
            &IdeEvent::Error(ErrorEvent {
                job_id: Some("job".into()),
                stage: "pull".into(),
                code: "PULL_FAILED".into(),
                message: "fixture".into(),
                retryable: true,
                exit_code: 3,
            }),
            1250,
            false,
            false,
        );
        p.finish(1300);
        let view = p.view(1400, false);
        assert_eq!(
            view.status.as_deref(),
            Some("succeeded"),
            "本地失败不能伪造远端失败"
        );
        assert_eq!(view.lifecycle, "failed");
        assert_eq!(view.steps[4].state, "failed");
        assert_eq!(view.steps[4].duration_ms, Some(50));
    }

    #[test]
    fn failed_observer_can_resume_real_sync_in_new_attach() {
        let base = temp_base();
        let dir = base.join("job");
        std::fs::create_dir_all(&dir).unwrap();
        let mut run = Projection::open(&base, &dir, "run", Some("job")).unwrap();
        run.observe(&status(JobStatus::Syncing), 100).unwrap();
        run.observe(
            &IdeEvent::Error(ErrorEvent {
                job_id: Some("job".into()),
                stage: "sync".into(),
                code: "INFRA".into(),
                message: "fixture".into(),
                retryable: true,
                exit_code: 3,
            }),
            200,
        )
        .unwrap();
        run.finish(250).unwrap();
        let mut attach = Projection::open(&base, &dir, "attach", Some("job")).unwrap();
        attach.observe(&status(JobStatus::Syncing), 300).unwrap();
        attach
            .observe(
                &IdeEvent::SyncProgress(SyncProgressEvent {
                    job_id: "job".into(),
                    phase: "transferring".into(),
                    mode: None,
                    bytes_sent: 10,
                    bytes_total: 100,
                    elapsed_ms: 20,
                    throughput_bytes_per_second: 1.0,
                    eta_ms: None,
                }),
                400,
            )
            .unwrap();
        assert_eq!(
            attach.snapshot.view(500, true).sync.unwrap().elapsed_ms,
            120
        );
        attach.finish(600).unwrap();
        assert_eq!(
            read_snapshot(&dir).unwrap().lifecycle,
            "stopped",
            "旧会话Error不能污染新观察退出"
        );
        drop((run, attach));
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn unsupported_corrupt_and_empty_pending_are_explicit_not_empty_success() {
        let root = temp_base();
        let dir = root.join("history/job");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("meta.json"), b"{}").unwrap();
        // 紧邻未来版本对照：必须拒绝 v2，防止把仅支持 v1 放宽成接受 <=2。
        std::fs::write(dir.join(PROGRESS_FILE), br#"{"version":2}"#).unwrap();
        assert_eq!(collect(&root, 100).unwrap()[0].availability, "unsupported");
        std::fs::write(dir.join(PROGRESS_FILE), b"not-json").unwrap();
        assert_eq!(collect(&root, 100).unwrap()[0].availability, "unreadable");
        std::fs::create_dir_all(root.join("history/pending/run_empty")).unwrap();
        assert!(
            collect(&root, 100)
                .unwrap()
                .iter()
                .any(|j| j.run_id == "run_empty" && j.availability == "missing")
        );
        std::fs::write(dir.join("meta.json"), b"not-json").unwrap();
        assert!(
            collect(&root, 100).is_err(),
            "损坏meta使整体显式失败，不吞成200空列表"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn expired_history_skips_reread_until_progress_file_is_replaced() {
        let root = temp_base();
        let base = root.join("history");
        let old = base.join("old-job");
        std::fs::create_dir_all(&old).unwrap();
        let mut done = Projection::open(&base, &old, "old-run", Some("old-job")).unwrap();
        done.observe(&completed(), 1_000).unwrap();
        done.finish(1_000).unwrap();
        drop(done);
        let live = base.join("live-job");
        std::fs::create_dir_all(&live).unwrap();
        let mut running = Projection::open(&base, &live, "live-run", Some("live-job")).unwrap();
        running.observe(&status(JobStatus::Running), 39_000).unwrap();
        let mut cache = CollectCache::default();
        let _ = super::take_full_evals();
        let jobs = collect_with_cache(&root, 40_000, &mut cache).unwrap();
        assert_eq!(jobs.len(), 1, "过期终态不进响应");
        assert_eq!(jobs[0].run_id, "live-run");
        assert!(super::take_full_evals() >= 2, "第一轮两条都要完整判定");
        let jobs = collect_with_cache(&root, 41_000, &mut cache).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(super::take_full_evals(), 1, "过期目录指纹未变就不再读快照");
        // 原子替换：同内容 rename 换 inode。re-attach 的 open() 也会写 progress.json。
        let path = old.join(PROGRESS_FILE);
        let bytes = std::fs::read(&path).unwrap();
        let tmp = old.join("progress.json.new");
        std::fs::write(&tmp, &bytes).unwrap();
        std::fs::rename(&tmp, &path).unwrap();
        let mut again = Projection::open(&base, &old, "old-run", Some("old-job")).unwrap();
        again.observe(&status(JobStatus::Running), 42_000).unwrap();
        let jobs = collect_with_cache(&root, 42_000, &mut cache).unwrap();
        assert!(
            jobs.iter().any(|job| job.job_id.as_deref() == Some("old-job")),
            "progress.json 被替换后下一拍必须重新出现"
        );
        drop(running);
        drop(again);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn held_lock_unknown_is_not_skipped_and_drops_only_after_unlock() {
        let root = temp_base();
        let base = root.join("history");
        let dir = base.join("job");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("meta.json"), br#"{"status":"running","lastEventAtMs":100}"#).unwrap();
        let now = STALE_MS + 500;
        let owner = try_writer(&base, "job").unwrap().unwrap();
        let mut cache = CollectCache::default();
        let _ = super::take_full_evals();
        assert_eq!(collect_with_cache(&root, now, &mut cache).unwrap().len(), 1);
        assert_eq!(super::take_full_evals(), 1);
        assert_eq!(
            collect_with_cache(&root, now, &mut cache).unwrap().len(),
            1,
            "持锁 unknown 不能按年龄进跳过表"
        );
        assert_eq!(super::take_full_evals(), 1, "持锁 unknown 每轮仍走完整路径");
        drop(owner);
        assert!(
            collect_with_cache(&root, now, &mut cache).unwrap().is_empty(),
            "锁释放且事件超龄后才裁掉"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn settled_terminal_skips_json_and_lock_until_file_changes() {
        let root = temp_base();
        let base = root.join("history");
        let dir = base.join("old-job");
        std::fs::create_dir_all(&dir).unwrap();
        let mut done = Projection::open(&base, &dir, "old-run", Some("old-job")).unwrap();
        done.observe(&completed(), 1_000).unwrap();
        done.finish(1_000).unwrap();
        drop(done);
        let mut cache = CollectCache::default();
        let _ = super::take_full_evals();
        let _ = super::take_lock_probes();
        assert!(collect_with_cache(&root, 40_000, &mut cache).unwrap().is_empty());
        assert!(super::take_full_evals() >= 1);
        assert!(super::take_lock_probes() >= 1, "第一轮仍要探锁才能判定");
        assert!(collect_with_cache(&root, 41_000, &mut cache).unwrap().is_empty());
        assert_eq!(super::take_full_evals(), 0, "磁盘已是终态且指纹未变，不再读 JSON");
        assert_eq!(super::take_lock_probes(), 0, "这一档不依赖锁，不再探锁");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn idle_unknown_reappears_when_lock_is_taken_without_rewriting_meta() {
        let root = temp_base();
        let base = root.join("history");
        let dir = base.join("job");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("meta.json"),
            br#"{"status":"running","lastEventAtMs":100}"#,
        )
        .unwrap();
        // 先注册再放开：锁文件在，但没人持有。事件已过 10 分钟窗。
        drop(try_writer(&base, "job").unwrap().unwrap());
        let now = STALE_MS + 500;
        let mut cache = CollectCache::default();
        let _ = super::take_full_evals();
        let _ = super::take_lock_probes();
        assert!(collect_with_cache(&root, now, &mut cache).unwrap().is_empty());
        assert!(super::take_full_evals() >= 1);
        let _ = super::take_lock_probes();
        assert!(collect_with_cache(&root, now, &mut cache).unwrap().is_empty());
        assert_eq!(super::take_full_evals(), 0, "指纹未变不再读 meta");
        assert!(
            super::take_lock_probes() >= 1,
            "空闲排除必须继续探锁，不能把负活性永久缓存"
        );
        let owner = try_writer(&base, "job").unwrap().unwrap();
        let jobs = collect_with_cache(&root, now, &mut cache).unwrap();
        assert_eq!(jobs.len(), 1, "不改 meta 只拿锁，下一拍必须重新出现");
        assert_eq!(jobs[0].lifecycle, "unknown");
        drop(owner);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unregistered_expired_reappears_when_lock_file_appears() {
        let root = temp_base();
        let base = root.join("history");
        let dir = base.join("job");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("meta.json"),
            br#"{"status":"running","lastEventAtMs":100}"#,
        )
        .unwrap();
        let now = 100 + UNREGISTERED_MAX_AGE_MS + 1;
        let mut cache = CollectCache::default();
        assert!(collect_with_cache(&root, now, &mut cache).unwrap().is_empty());
        let _ = super::take_full_evals();
        assert!(collect_with_cache(&root, now, &mut cache).unwrap().is_empty());
        assert_eq!(super::take_full_evals(), 0, "未注册过期记录指纹未变不再读 JSON");
        let owner = try_writer(&base, "job").unwrap().unwrap();
        assert_eq!(
            collect_with_cache(&root, now, &mut cache).unwrap().len(),
            1,
            "锁文件出现且被持有时，不能继续按未注册过期藏起来"
        );
        drop(owner);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn observing_synthesized_stopped_returns_when_relocked_without_rewrite() {
        let root = temp_base();
        let base = root.join("history");
        let dir = base.join("job");
        std::fs::create_dir_all(&dir).unwrap();
        let mut running = Projection::open(&base, &dir, "run", Some("job")).unwrap();
        running.observe(&status(JobStatus::Running), 1_000).unwrap();
        drop(running);
        let now = 1_000 + STALE_MS + 1;
        let mut cache = CollectCache::default();
        assert!(
            collect_with_cache(&root, now, &mut cache).unwrap().is_empty(),
            "没人持锁且事件超窗，observing 会被合成成 stopped 后排除"
        );
        let _ = super::take_full_evals();
        let _ = super::take_lock_probes();
        assert!(collect_with_cache(&root, now, &mut cache).unwrap().is_empty());
        assert_eq!(super::take_full_evals(), 0, "指纹未变不再读快照");
        assert!(super::take_lock_probes() >= 1, "合成排除仍要探锁");
        let owner = try_writer(&base, "job").unwrap().unwrap();
        let jobs = collect_with_cache(&root, now, &mut cache).unwrap();
        assert!(
            jobs.iter().any(|job| job.lifecycle == "observing"),
            "不改 progress.json 重新持锁后必须回到 observing，不能留在跳过表里"
        );
        drop(owner);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unknown_retention_distinguishes_held_idle_and_unregistered_legacy() {
        let root = temp_base();
        let base = root.join("history");
        let dir = base.join("job");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("meta.json"),
            br#"{"status":"running","lastEventAtMs":100}"#,
        )
        .unwrap();
        let now = STALE_MS + 101;
        assert_eq!(writer_state(&base, "job").unwrap(), None);
        assert_eq!(
            collect(&root, now).unwrap().len(),
            1,
            "未注册旧观察者不能按年龄误杀"
        );
        let owner = try_writer(&base, "job").unwrap().unwrap();
        assert_eq!(
            collect(&root, now).unwrap().len(),
            1,
            "持锁但安静的构建必须保留"
        );
        drop(owner);
        assert!(
            collect(&root, now).unwrap().is_empty(),
            "已注册且空闲的旧unknown才过期"
        );
        assert_eq!(
            collect(&root, 200).unwrap().len(),
            1,
            "空闲但仍在10分钟窗口内必须可见"
        );
        std::fs::write(dir.join("meta.json"), b"{}").unwrap();
        assert_eq!(
            collect(&root, now).unwrap().len(),
            1,
            "未知事件时刻不猜mtime"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unregistered_legacy_record_expires_only_after_the_long_bound() {
        // 用户实测：旧 CLI 被中断后 meta 停在 running、没有 progress.json、锁也没注册，
        // 于是一条「既没在跑也不会结束」的记录永久占位（本机 508 条，事件年龄中位数 491 小时）。
        // 这条测试把「分钟级窗口内保留 / 小时后裁掉 / 持锁不裁 / 无时刻不裁」四件事钉住。
        let root = temp_base();
        let base = root.join("history");
        let dir = base.join("job");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("meta.json"),
            br#"{"status":"running","lastEventAtMs":100}"#,
        )
        .unwrap();

        // ① 升级窗口内（分钟级）：未注册锁必须**保留** —— 与既有测试同一判据，不能被新上界误杀。
        assert_eq!(writer_state(&base, "job").unwrap(), None);
        assert_eq!(
            collect(&root, 100 + STALE_MS).unwrap().len(),
            1,
            "升级窗口内（10 分钟）未注册残留必须保留"
        );
        // ② 刚好压在上界上：仍保留（判据是 `>`，不是 `>=`）。
        assert_eq!(
            collect(&root, 100 + UNREGISTERED_MAX_AGE_MS).unwrap().len(),
            1,
            "等于上界那一刻保留"
        );
        // ②′ 上界之上、几小时量级（复核指出的空档：1~3 小时这一格原先没有断言）。
        //    真实残留的中位年龄是 491 小时，这一格必须和「超一点点」一样被裁掉。
        for hours in [2u64, 3, 24] {
            assert!(
                collect(&root, 100 + hours * 3_600_000).unwrap().is_empty(),
                "事件 {} 小时前的未注册残留必须裁掉" ,
                hours
            );
        }
        // ③ 超过上界：裁掉 —— 这一条正是本次新增的判据。
        assert!(
            collect(&root, 101 + UNREGISTERED_MAX_AGE_MS).unwrap().is_empty(),
            "超过1小时的未注册残留必须裁掉（否则永久占位）"
        );
        // ④ 持锁者不按年龄裁：写者可能正在收尾，快照暂时读不出来。
        let owner = try_writer(&base, "job").unwrap().unwrap();
        assert_eq!(
            collect(&root, 101 + UNREGISTERED_MAX_AGE_MS).unwrap().len(),
            1,
            "持锁的旧unknown不按年龄裁"
        );
        drop(owner);
        // ⑤ 没有事件时刻 ⇒ 不拿 mtime 或纯年龄顶替，保留（与既有纪律一致）。
        std::fs::write(dir.join("meta.json"), b"{}").unwrap();
        assert_eq!(
            collect(&root, 101 + UNREGISTERED_MAX_AGE_MS).unwrap().len(),
            1,
            "未知事件时刻不猜mtime"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn finalize_persists_before_unlock_and_failed_persist_keeps_lock() {
        let base = temp_base();
        let dir = base.join("pending/run");
        std::fs::create_dir_all(&dir).unwrap();
        let mut p = Projection::open(&base, &dir, "run", None).unwrap();
        p.observe(&status(JobStatus::Running), 100).unwrap();
        std::fs::remove_file(dir.join(PROGRESS_FILE)).unwrap();
        std::fs::create_dir(dir.join(PROGRESS_FILE)).unwrap();
        assert!(p.finish(200).is_err());
        assert!(
            writer_live(&base, "run").unwrap(),
            "finalize落盘失败不能提前放锁"
        );
        std::fs::remove_dir(dir.join(PROGRESS_FILE)).unwrap();
        p.finish(200).unwrap();
        assert!(!writer_live(&base, "run").unwrap());
        assert_eq!(
            read_snapshot(&dir).unwrap().lifecycle,
            "stopped",
            "锁已释放时终结快照必须已经可读"
        );
        drop(p);
        std::fs::remove_dir_all(base).unwrap();
    }

    /// 递归断言两个 JSON 值等价。数字按**数学值**比较而不是按表示形式：`125.0`（Rust 的
    /// `f64` 序列化）与 `125`（TS 的 `JSON.stringify`/手写 oracle 输出）是同一个值，
    /// `serde_json::Value` 的 `PartialEq` 会把 `Float(125.0)` 与 `PosInt(125)` 判成不等——
    /// 那是表示差异，不是协议漂移。字符串/键/结构/null 必须逐字相等（漂移真正会命中的地方）。
    fn assert_json_equiv(actual: &serde_json::Value, expected: &serde_json::Value, label: &str) {
        use serde_json::Value;
        match (actual, expected) {
            (Value::Object(a), Value::Object(b)) => {
                assert_eq!(a.len(), b.len(), "{label}: 对象键数量不同 {actual:?} vs {expected:?}");
                for (k, av) in a {
                    let bv = b.get(k).unwrap_or_else(|| panic!("{label}: 对象缺键 {k}（{expected:?}）"));
                    assert_json_equiv(av, bv, &format!("{label}.{k}"));
                }
            }
            (Value::Array(a), Value::Array(b)) => {
                assert_eq!(a.len(), b.len(), "{label}: 数组长度不同 {actual:?} vs {expected:?}");
                for (i, (av, bv)) in a.iter().zip(b).enumerate() {
                    assert_json_equiv(av, bv, &format!("{label}[{i}]"));
                }
            }
            (Value::Number(a), Value::Number(b)) => {
                assert_eq!(a.as_f64(), b.as_f64(), "{label}: 数字不同 {a} vs {b}");
            }
            _ => assert_eq!(actual, expected, "{label}: 不相等"),
        }
    }

    #[test]
    fn shared_prefix_oracle_matches_incremental_rust_and_generated_api_contract() {
        let raw = include_str!("../../../../fixtures/protocol/client-progress-prefixes.ndjson");
        for line in raw.lines() {
            let case: serde_json::Value = serde_json::from_str(line).unwrap();
            let mut p = Snapshot::new("run_fixture", Some("job_fixture"), false);
            let events = case["events"].as_array().unwrap();
            let mut cursor = 0;
            for check in case["checks"].as_array().unwrap() {
                let prefix = check["prefix"].as_u64().unwrap() as usize;
                while cursor < prefix {
                    let e = &events[cursor];
                    let ev: IdeEvent = serde_json::from_value(e["event"].clone()).unwrap();
                    p.observe(&ev, e["recvAtMs"].as_u64().unwrap(), false, false);
                    cursor += 1;
                }
                let mut p = p.clone();
                let now = check["nowMs"].as_u64().unwrap();
                if check["finish"] == true {
                    p.finish(now);
                }
                if let Some(status) = check["rawStatus"].as_str() {
                    p.status = Some(status.into());
                }
                let view = p.view(now, true);
                let value = serde_json::to_value(&view).unwrap();
                let label = format!("{} prefix={} now={}", case["name"], prefix, now);
                assert_eq!(value["status"], check["status"], "{label}: status");
                assert_eq!(value["lifecycle"], check["workflow"], "{label}: lifecycle");
                let states: Vec<_> = view.steps.iter().map(|s| s.state.clone()).collect();
                let durations: Vec<_> = view.steps.iter().map(|s| s.duration_ms).collect();
                assert_eq!(
                    serde_json::json!(states),
                    check["expected"]["states"],
                    "{label}: states"
                );
                assert_eq!(
                    serde_json::json!(durations),
                    check["expected"]["durations"],
                    "{label}: durations"
                );
                assert_eq!(
                    value["sync"]["phase"], check["expected"]["syncPhase"],
                    "{label}: sync phase"
                );
                // 同步最终统计（2026-10-09 新增）：与 `sync` **不同时非空**——同步段内它必须
                // 是 null（那时有活的采样），离开同步段之后它必须有值（小同步压根不发采样，
                // 这一格就是唯一能说出"同步传了多少/多快"的地方）。
                assert_json_equiv(
                    &value["syncFinal"],
                    check["expected"].get("syncFinal").unwrap_or(&serde_json::Value::Null),
                    &format!("{label}: syncFinal"),
                );
                // 拉取进度与最新日志行（2026-10-09 新增）——**没写就是断言 null**，不是"跳过"：
                // 只有显式要"这里必须没东西"时，别的用例才真的在钉「没有 artifact_progress /
                // log 事件时这两格是空的」。
                assert_json_equiv(
                    &value["pull"],
                    check["expected"].get("pull").unwrap_or(&serde_json::Value::Null),
                    &format!("{label}: pull"),
                );
                assert_json_equiv(
                    &value["lastLog"],
                    check["expected"].get("lastLog").unwrap_or(&serde_json::Value::Null),
                    &format!("{label}: lastLog"),
                );
                assert_json_equiv(
                    &value["lastLogs"],
                    &check["expected"]["lastLogs"],
                    &format!("{label}: lastLogs"),
                );
                let response =
                    serde_json::json!({"apiVersion": API_VERSION, "asOfMs": now, "jobs": [value]});
                let _: forge_proto::generated::client_progress_response::ClientProgressResponse =
                    serde_json::from_value(response)
                        .expect("生产响应必须能按单一真相源生成 DTO 解析");
            }
        }
    }
}
