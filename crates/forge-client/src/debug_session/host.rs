//! 求助方的会话核心 `HostSession`（docs/design/36 §9.2）。
//!
//! 负责：创建会话、维持 host 连接、**按 connId 管理连接密钥与计数器**、调度执行器、写审计
//! 日志、向前端广播事件。网页与 CLI 只订阅事件、发"开始 / 结束"指令。
//!
//! # 🔴 本文件最重要的一条：`connId` 是那张连接表的**键**，`ConnCrypto` 现场构造
//!
//! 共用密钥会让两个连接在同一个 nonce 上（计数器都从 0 起）加密不同明文 —— ChaCha20 是流
//! 密码，两段密文异或即两段明文异或，机密性当场消失（`crypto.rs` 模块头把这条写透了）。
//!
//! ⇒ 本模块的结构性保证是：**`HostSession` 上根本没有"会话级 ConnCrypto"这个字段**。
//! 唯一的 `ConnCrypto` 活在 `conns: HashMap<ConnId, Conn>` 的**值**里，与那条连接同生共死：
//!
//! * 构造它需要 `connId`（`ConnCrypto::new(Role::Host, code.key(), sid, &conn_id)`）——
//!   `connId` 同时是表的键与派生的输入；
//! * 连接被摘掉（`conn_closed` / 会话结束）时加密器一起被 drop，**下一场会话不可能捡到
//!   上一场的 nonce 计数**。
//!
//! ⚠️ **`crypto.rs` 那几条测试挡不住"谁在缓存密钥"这一层**——它们只跨单个构造。所以这条
//! 前提在这里还要再被钉一次：见 `重复_conn_id_被拒而不是覆盖`，以及假中继端到端测试里
//! "两条连接各自派生、同一计数器上密文不同"那条。
//!
//! **重复 connId 直接拒绝**（§5.2）也归这一层：`connId` 是表的键 ⇒ 重复的会被表本身挡住。
//! 但**要显式判断，不能靠 `insert` 覆盖**——覆盖会让"攻击者重放一条用过的连接"变成
//! "新连接接管旧连接"，而那**在两端都不响**（帧全都能解开，因为密钥是重新派生的、计数器
//! 也重新从 0 起）。
//!
//! # 数据流：单写者
//!
//! 会话循环是**唯一会写 WS 的人**。执行器任务不直接碰 socket，它们把明文帧推进 `out_tx`
//! 这条无界通道，由循环加密后发出去。两条理由：
//!
//! 1. 加密要在连接的 nonce 计数器上**严格串行**——两个任务各自 seal 会让锁进密文的计数器
//!    顺序与它们被写上线上的顺序不一致，而接收侧按"计数器必须严格等于期望值"校验
//!    （`crypto.rs`），于是**随机地断连接**（而且只在并发时才发作）；
//! 2. 收发两半本来就得拆开才能在 `select!` 里同时用（`transport.rs` 模块头）。
//!
//! ⚠️ **无界是有意的，而它的上界可算**：单条命令输出上限 1 MiB（`executor`），并发上限 4
//! ⇒ 最多 ~4 MiB 堆在通道里。换成有界通道会让 `pump` 在 send 上阻塞，那正是 `executor.rs`
//! 模块头 ① 说的"命令卡死"形态。
//!
//! # 时间与兜底
//!
//! * **时长由 manager 说了算**（§六）：`bound_at` 来自 `peer_bound` 控制帧；
//! * **daemon 兜底**：本机记 `bound_at + ttl + 10s`，到点无论 manager 是否响应都自己结束。
//!   防的是 manager 侧挂了/网络断了而求助方一直以为"对方还在看着我的机器"。
//!   10 秒余量的作用是**让 manager 先到点**（它会发 `closed{ttl_expired}`），这样正常路径上
//!   结束原因来自 manager；只有它没吭声时才轮到本机兜底。
//!   ⚠️ 两条路都记 `ttl_expired`：对求助方来说都是"到点了"，而区分"是谁先发现到点"
//!   对用户没有意义（它只对调试 manager 有意义，那属于 manager 侧日志的事）。
//!
//! # 时间类型
//!
//! 循环里的计时一律用 `tokio::time::Instant`（不是 `std::time::Instant`），这样测试能用
//! `#[tokio::test(start_paused = true)]` 直接把时间推过去——否则验"到点自动结束"要真的
//! 等一小时。记进协议/审计的时间戳（毫秒）另行用 `now_ms()`。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::{broadcast, Notify};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::audit::{AuditLog, AuditRecord};
use super::code::PairCode;
use super::crypto::{ConnCrypto, ConnId, Role};
use super::executor::{
    self, RunOptions, Stream, StreamChunk, DEFAULT_TIMEOUT_SECONDS, MAX_TIMEOUT_SECONDS,
};
use super::frame::{self, ErrorMessage, ExecRequest, ExitPayload, Frame, InfoPayload};
use super::transport::{Incoming, Liveness, LivenessAction, LivenessState, Ws, WsSink};

/// 同一会话的并发执行上限（§9.1"并发执行上限 4 条"）。
///
/// ⚠️ 它与 §7.5 的"协助方并发连接 4"**数值相同但是两件事**，不是冗余：manager 那道挡的是
/// 连接数，而"一条连接只承载一个请求"（§八）让两者在今天等价。**今天等价就是明天失效的
/// 理由**——哪天允许一条连接连发多个请求，manager 那道就完全挡不住命令并发了，所以这一道
/// 必须独立存在（§109：不能依赖一个"为别的目的而存在"的机制）。
pub const MAX_CONCURRENT_COMMANDS: usize = 4;

/// daemon 兜底计时相对会话时长的余量（§六"时长 + 10 秒"）。
pub const TTL_GRACE: Duration = Duration::from_secs(10);

/// 会话循环的节拍（保活判定 + 到点检查）。
const TICK: Duration = Duration::from_millis(500);

/// 会话结束原因。**七个取值是协议的一部分**（§六），字符串形态进 manager 的库表与审计日志。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndReason {
    CodeExpired,
    TtlExpired,
    HostEnded,
    DaemonStopped,
    CodeLocked,
    ProtocolError,
    ManagerRestart,
    /// **manager 报了一个本版本不认识的结束原因**（它比我们新）。
    ///
    /// 带着原文而不是退化成 `ProtocolError`：这个字符串会写进审计日志、也会显示给用户，
    /// 而"服务端说 X，但 X 在我的版本里没有对应"是一句**有用**的话；换成 `protocol_error`
    /// 会把一次正常的版本差异说成"数据校验失败"（§㉞"说了但说错了"）。
    Unknown(String),
}

impl EndReason {
    /// 线上/日志里的字符串形态。与 §六 的表逐字一致。
    pub fn as_str(&self) -> &str {
        match self {
            EndReason::CodeExpired => "code_expired",
            EndReason::TtlExpired => "ttl_expired",
            EndReason::HostEnded => "host_ended",
            EndReason::DaemonStopped => "daemon_stopped",
            EndReason::CodeLocked => "code_locked",
            EndReason::ProtocolError => "protocol_error",
            EndReason::ManagerRestart => "manager_restart",
            EndReason::Unknown(raw) => raw,
        }
    }

    pub fn from_wire(s: &str) -> Self {
        match s {
            "code_expired" => EndReason::CodeExpired,
            "ttl_expired" => EndReason::TtlExpired,
            "host_ended" => EndReason::HostEnded,
            "daemon_stopped" => EndReason::DaemonStopped,
            "code_locked" => EndReason::CodeLocked,
            "protocol_error" => EndReason::ProtocolError,
            "manager_restart" => EndReason::ManagerRestart,
            other => EndReason::Unknown(other.to_owned()),
        }
    }
}

/// manager → 求助方的控制帧（§7.2）。**文本 JSON**。
///
/// ⚠️ 解析失败**不结束会话**（见 `handle_incoming` 的注释）：未知的 `type`（manager 比我们新）
/// 与"已知 type 但字段坏了"在调用方那一侧的下一步动作**完全相同**——记一条提示、继续跑。
/// 拆开处理只会让这里多一个不可能分支。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum HostControl {
    /// 协助方首次绑定成功——**计时从这里开始**（§六）。
    PeerBound { joiner_ip: Option<String> },
    /// 一条协助方连接上来了。求助方在这里登记连接（⇒ 现场构造 `ConnCrypto`）。
    ConnOpened { conn_id: String },
    /// 协助方连接断了。**不结束会话**（§六：每条命令本来就是一个短连接）。
    ConnClosed { conn_id: String },
    /// 有人拿着码在试，但不是已绑定的那位（§7.1）。**这是"码可能外泄了"的唯一现场**。
    ForeignJoinAttempt { ip: Option<String> },
    /// 剩 5 分钟 / 1 分钟各一次（§六）。
    TtlWarning { remaining_seconds: i64 },
    /// manager 侧结束了这次会话（到点、被锁、重启……），`reason` 是 §六 的七种之一。
    Closed { reason: String },
}

/// 会话状态——网页与 CLI 要显示的那三档（§六"等待首次使用 → 进行中 → 已结束"）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionPhase {
    Waiting,
    Active,
    Ended,
}

/// 一条命令的展示用记录（界面上的命令列表、`sinceSeq` 增量拉取）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandRecord {
    pub seq: u64,
    pub conn_id: String,
    pub command: String,
    pub started_at_ms: i64,
    /// 还没结束时是 `None`。
    pub exit_code: Option<i32>,
    pub duration_ms: Option<u64>,
    pub timed_out: bool,
    pub truncated: bool,
    pub cancelled: bool,
    /// 没跑起来时的原因（并发已满等）。**界面要能区分"跑了但失败"和"压根没跑"**——
    /// 两者的 `exitCode` 都是 `None`/非零，只看它分不开。
    pub rejected: Option<String>,
}

/// 向前端广播的事件。`seq` 单调，供 `DebugSessionStatus{sinceSeq}` 增量拉取（§9.3）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum SessionEvent {
    PhaseChanged {
        seq: u64,
        phase: SessionPhase,
        reason: Option<String>,
    },
    ConnOpened {
        seq: u64,
        conn_id: String,
    },
    ConnClosed {
        seq: u64,
        conn_id: String,
    },
    CommandStarted {
        seq: u64,
        conn_id: String,
        command: String,
    },
    CommandFinished {
        seq: u64,
        conn_id: String,
        exit_code: i32,
        duration_ms: u64,
        timed_out: bool,
        truncated: bool,
        cancelled: bool,
    },
    /// 陌生人尝试（§7.2）——界面上要插一条警告。
    ForeignJoinAttempt {
        seq: u64,
        at_ms: i64,
    },
    /// 协议层的一次可疑事件（看不懂的控制帧、重复 connId……）。**不结束会话**，
    /// 但必须让求助方看见——否则"有人在做奇怪的事"会完全无声。
    Notice {
        seq: u64,
        message: String,
    },
}

impl SessionEvent {
    pub fn seq(&self) -> u64 {
        match self {
            SessionEvent::PhaseChanged { seq, .. }
            | SessionEvent::ConnOpened { seq, .. }
            | SessionEvent::ConnClosed { seq, .. }
            | SessionEvent::CommandStarted { seq, .. }
            | SessionEvent::CommandFinished { seq, .. }
            | SessionEvent::ForeignJoinAttempt { seq, .. }
            | SessionEvent::Notice { seq, .. } => *seq,
        }
    }
}

/// 会话的对外快照（`GET /api/debug-sessions/current` 与 `DebugSessionStatus` 共用）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSnapshot {
    pub sid: String,
    /// **完整配对码**。界面上要把它拼进求助文本（§9.4"发起后：求助文本 + 复制按钮"），
    /// 所以它在快照里；`GET current` 也是"刷新页面自动接回"时重新拿到求助文本的唯一来源。
    ///
    /// 🔴 **它绝不进审计日志**（`audit.rs` 模块头："不记密钥"）。两处不要图省事共用同一个
    /// 结构——审计日志是**明文落在磁盘上、会被收集**的那一份。
    pub code: String,
    pub phase: SessionPhase,
    pub project_dir: String,
    pub ttl_seconds: u64,
    /// 配对码的过期时刻（10 分钟，§六）——**与 `session_expires_at_ms` 是两件事**。
    pub code_expires_at_ms: i64,
    /// 会话到期时刻。绑定之前是 `None`（那时还不知道计时从哪算起）。
    pub session_expires_at_ms: Option<i64>,
    pub bound_at_ms: Option<i64>,
    /// 协助方的 IP（来自 manager 的 `peer_bound{joinerIp}`）。
    ///
    /// 🔴 **它进快照是为了界面上的「已连接 · 来自 <IP>」**（§9.4）——求助方要能看出
    /// "现在连着的是哪台机器"，否则同一个人开两个终端他也分不清哪个是同事。
    ///
    /// ⚠️ **可能没有**：manager 拿不到对端地址时 `joinerIp` 是 null（`HostControl::PeerBound`
    /// 的解析已经把 `null` 收成 `None`）。**界面在它是 `None` 时必须不显示这一格**，
    /// 不要兜底成"未知"或某个常量——那会让"manager 没告诉我们"看起来像"来自某台机器"。
    /// 判据与 `Health.hostname` 那条一致（`lib/api.ts`）。
    pub peer_ip: Option<String>,
    pub end_reason: Option<String>,
    pub audit_path: String,
    pub commands: Vec<CommandRecord>,
    /// 当前事件序号——下次按 `sinceSeq = seq` 拉增量。
    pub seq: u64,
}

/// 一条已登记连接的运行时状态。
struct Conn {
    /// 🔴 **每条连接一个，随这条连接一起销毁**。见模块头。
    crypto: ConnCrypto,
}

/// 会话创建时的输入。`info` 由 daemon 在会话建立时算好（含开场网络诊断，§8）。
pub struct SessionConfig {
    /// **完整的配对码（sid + 密钥）**——不是"sid 与密钥各给一个"。
    ///
    /// 刻意用 `PairCode` 而不是两个参数：`PairCode` 已经保证 sid 与密钥是**配套的**
    /// （它就是从同一个码解析出来的）。拆成两个参数会让"`sid` 填了 A 的、密钥填了 B 的"
    /// 变成一件能写出来的事，而它的症状是**两端派生出的密钥不一致** —— 也就是
    /// "自己生成的码自己用不了"，最难查的一类（`code.rs` 模块头记过同一形状）。
    pub code: PairCode,
    pub project_dir: PathBuf,
    pub ttl: Duration,
    /// 配对码的过期时刻（10 分钟，§六）——来自 manager 的创建响应。
    pub code_expires_at_ms: i64,
    pub info: InfoPayload,
    pub audit: AuditLog,
}

/// 出站消息（执行器任务 → 会话循环）。
enum Outbound {
    /// 一条要加密发出去的明文帧。
    Frame { conn_id: ConnId, frame: Frame },
    /// 一条命令跑完了：释放它的并发名额，并把终态**回填**到它的展示记录上。
    CommandDone {
        conn_id: ConnId,
        finish: CommandFinish,
    },
}

/// 一条命令的终态（回填 [`CommandRecord`]）。
///
/// 为什么要有这个类型：`run_one_command` 是**自由函数**（它不能借 `HostSession`），
/// 而"这条命令的退出码是多少"只有它知道。第一版只回了 `CommandDone { conn_id }`
/// —— 结果是 `SessionSnapshot.commands` 里每一行的 `exitCode`/`durationMs` **永远是
/// `None`**、三个标记永远是 `false`，而界面上那张"命令列表"正是拿它渲染的。
/// 更糟的是它**不报错**：列表有行、有时间、有命令原文，只有结果一栏空着。
enum CommandFinish {
    /// 真的跑起来了。
    Ran {
        exit_code: i32,
        duration_ms: u64,
        timed_out: bool,
        truncated: bool,
        cancelled: bool,
    },
    /// **压根没跑起来**（执行器起不了 shell 之类）——与"命令失败了"是两件事，界面要分开。
    /// 同一条失败在协助方那一侧表现为一帧 `Error`（它据此报 125），这里留一句原因给界面。
    NotStarted { why: String },
}

/// 会话的控制面句柄：**可以在会话跑起来之后从别的任务里用**。
///
/// 存在理由很具体：`HostSession::run(self, ws)` 要把 `self` 移进那个循环（它独占连接表与
/// 出站通道），而网页/IPC/daemon 关闭这三条路径都需要在**会话运行期间**从外面要求它结束、
/// 或者订阅它的事件。没有这个句柄的话，调用方只能把 `Arc<Mutex<HostSession>>` 一路传下去——
/// 而那会让"谁在写连接表"变得不显式，且循环里的 `&mut self` 与外面的 `lock()` 会互相等。
///
/// ⚠️ **它只带控制面，不带任何秘密**：`stop`/`stop_reason`/事件通道，一个密钥都没有
/// （密钥在 `HostSession` 自己的 `code` 里，那个不 clone 出去）。所以它可以随便传给
/// 界面层。
#[derive(Clone)]
pub struct SessionHandle {
    stop: CancellationToken,
    stop_reason: Arc<Mutex<Option<EndReason>>>,
    events: broadcast::Sender<SessionEvent>,
    changed: Arc<Notify>,
    /// 最近一次的对外快照（[`HostSession::touch`] 每次状态变化后发布）。
    ///
    /// 🔴 **它是"会话跑起来之后还能读到它"这件事的唯一来源**：`HostSession::run(self, ws)`
    /// 把 `self` 移进那个循环，而持有它的东西（daemon 的会话管理器）需要在**会话运行期间**
    /// 回答 `GET /api/debug-sessions/current`（页面刷新要接回全量命令列表），
    /// 也需要在**会话结束之后**还能说出"已结束 · 原因"。没有这个槽的话，管理侧只能自己
    /// 从事件流重建一份命令列表——而那条路重建不出 `rejected`（被拒的命令没有对应事件），
    /// 于是"第 5 条命令被拒"在界面上会**整条消失**。
    snapshot: Arc<Mutex<Option<SessionSnapshot>>>,
}

impl SessionHandle {
    /// 要求结束会话。**只置信号不做事**（真正的收尾在会话循环里，见
    /// `HostSession::request_stop` 的注释）。
    pub fn request_stop(&self, reason: EndReason) {
        if let Ok(mut slot) = self.stop_reason.lock() {
            // 先到先得：两个调用方（用户点了结束、daemon 正在关闭）撞在一起时，先到的那个
            // 才是真实原因；后到的通常是它对这次结束的**反应**，而不是原因。
            if slot.is_none() {
                *slot = Some(reason);
            }
        }
        self.stop.cancel();
    }

    /// 订阅事件流。见 `HostSession::subscribe` 关于"订阅只给之后的事件"的说明。
    pub fn subscribe(&self) -> broadcast::Receiver<SessionEvent> {
        self.events.subscribe()
    }

    /// 新事件到达时被唤醒一次。IPC 侧的等待者用它替代轮询。
    pub fn changed(&self) -> Arc<Notify> {
        Arc::clone(&self.changed)
    }

    /// 最近一次发布的快照。会话跑起来之后（以及结束之后）**这是唯一能读到状态的地方**，
    /// 见 `snapshot` 字段的注释。会话还没发布过任何状态时是 `None`（只有理论上的窗口：
    /// 构造完到第一次 `touch()` 之间）。
    pub fn snapshot(&self) -> Option<SessionSnapshot> {
        self.snapshot.lock().ok().and_then(|slot| slot.clone())
    }
}

/// 会话核心。
pub struct HostSession {
    code: PairCode,
    project_dir: PathBuf,
    ttl: Duration,
    code_expires_at_ms: i64,

    conns: HashMap<ConnId, Conn>,
    /// 🔴 **见过的 connId（只增不清）**——与 `conns` 的区别就是"连接关了之后它还在"。
    ///
    /// 【为什么非它不可】`conn_opened` 原来查的是 `conns`，而 `conn_closed` 会把条目
    /// `remove` 掉 ⇒ **同一个 connId 关掉之后可以再开一次**，于是这条路径上：
    ///   ① 新的 `ConnCrypto` 计数器从 0 起（`conn_opened` 里那句注释）；
    ///   ② 而对端如果也把计数器重置（`join_store` 的令牌还在、它的连接计数从头开始），
    ///      两边就重新在 nonce 0、1、2… 上跑**同一把密钥**——正是"每连接独立密钥"这条
    ///      设计最想避免的那种 nonce 复用。
    /// ⇒ **判据必须是"这个 connId 见过没有"，不是"它现在活着没有"**。只增不清是关键：
    /// 一个被 release 掉的 connId 不会再被合法使用（§7.3 规定它一条命令一个、只增），
    /// 所以把它永久记下来不会误伤任何正常流程。
    ///
    /// ⚠️ 它**不随 `conns.clear()` 一起清**：那里是会话收尾（不再有人连上来了）。
    seen_conns: HashSet<ConnId>,
    /// 正在跑的命令（按连接）——**并发上限就是它的长度**，取消令牌也挂在这里。
    running: HashMap<ConnId, CancellationToken>,

    info: InfoPayload,
    audit: Arc<Mutex<AuditLog>>,
    audit_path: PathBuf,
    commands: Vec<CommandRecord>,

    phase: SessionPhase,
    end_reason: Option<EndReason>,
    bound_at: Option<Instant>,
    bound_at_ms: Option<i64>,
    /// 见 `SessionSnapshot.peer_ip`（**只在首次 `peer_bound` 时写一次**）。
    peer_ip: Option<String>,
    session_expires_at_ms: Option<i64>,
    seq: u64,
    liveness: Liveness,
    /// daemon 兜底计时的余量（§六"时长 + 10 秒"）。做成字段只为一件事：**L2 测试要把它
    /// 调小**。生产默认永远是 [`TTL_GRACE`]——一条真的等 11 秒的用例没人会跑，
    /// 而"没人跑的用例"等于没有这条防线。
    ttl_grace: Duration,

    handle: SessionHandle,

    out_tx: UnboundedSender<Outbound>,
    /// ⚠️ `Option` 是因为它**只被 `run()` 取走一次**：循环是唯一该持有收端的人，
    /// 而 `run(mut self)` 之后 `self` 还活着（`finish` 要用），所以不能靠 move 解决。
    out_rx: Option<UnboundedReceiver<Outbound>>,
}

impl HostSession {
    pub fn new(cfg: SessionConfig) -> Result<Self> {
        let SessionConfig {
            code,
            project_dir,
            ttl,
            code_expires_at_ms,
            info,
            audit,
        } = cfg;
        let audit_path = audit.path().to_path_buf();
        let (events, _) = broadcast::channel(256);
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let session = Self {
            code,
            project_dir,
            ttl,
            code_expires_at_ms,
            conns: HashMap::new(),
            seen_conns: HashSet::new(),
            running: HashMap::new(),
            info,
            audit: Arc::new(Mutex::new(audit)),
            audit_path,
            commands: Vec::new(),
            phase: SessionPhase::Waiting,
            end_reason: None,
            bound_at: None,
            bound_at_ms: None,
            peer_ip: None,
            session_expires_at_ms: None,
            seq: 0,
            liveness: Liveness::default(),
            ttl_grace: TTL_GRACE,
            handle: SessionHandle {
                stop: CancellationToken::new(),
                stop_reason: Arc::new(Mutex::new(None)),
                events,
                changed: Arc::new(Notify::new()),
                snapshot: Arc::new(Mutex::new(None)),
            },
            out_tx,
            out_rx: Some(out_rx),
        };
        // `SessionCreated` 是第一条审计记录：它记的是"这次会话存在过"。
        let record = AuditRecord::SessionCreated {
            sid: session.sid().to_owned(),
            ttl_seconds: session.ttl.as_secs(),
            project_dir: session.project_dir.display().to_string(),
            code_expires_at_ms: session.code_expires_at_ms,
        };
        session.audit_record(&record);
        session.touch();
        Ok(session)
    }

    pub fn sid(&self) -> &str {
        self.code.sid()
    }

    /// 用自定义保活取值（测试用更短的取值）。
    pub fn with_liveness(mut self, liveness: Liveness) -> Self {
        self.liveness = liveness;
        self
    }

    /// 用自定义的兜底余量（**只给测试**，生产默认是 [`TTL_GRACE`]）。
    ///
    /// 为什么要有这个口子：验"manager 静默时 daemon 会自己收尾"（§16 L2「daemon 兜底计时」）
    /// 得真的等到 `ttl + 10s`。把 ttl 调到 1 秒之后还要等 11 秒——一条 11 秒的用例会被
    /// 从 CI 里摘掉，而摘掉之后这条防线就没人守了（本仓库"没人跑的用例等于没有"那条）。
    pub fn with_ttl_grace(mut self, grace: Duration) -> Self {
        self.ttl_grace = grace;
        self
    }

    /// 控制面句柄——**在 `run()` 把 `self` 移走之前取一个**，之后从别的任务里要求它结束。
    pub fn handle(&self) -> SessionHandle {
        self.handle.clone()
    }

    /// 订阅事件流（网页 SSE / CLI）。**等价于 `self.handle().subscribe()`**。
    ///
    /// ⚠️ **订阅只给"之后的"事件**——没有补历史。接回一个已经跑了一半的会话要的是
    /// [`HostSession::snapshot`]（它带全量 `commands` 与当前 `seq`），两者配合才是完整的
    /// "重开页面自动接回"（§9.4）。只订阅不取快照会丢掉这之前的命令。
    pub fn subscribe(&self) -> broadcast::Receiver<SessionEvent> {
        self.handle.subscribe()
    }

    /// 新事件到达时被唤醒一次。IPC 侧的等待者用它替代轮询。
    pub fn changed(&self) -> Arc<Notify> {
        self.handle.changed()
    }

    /// 当前状态快照。**`commands` 是全量**（调用方按 `sinceSeq` 自己裁）。
    pub fn snapshot(&self) -> SessionSnapshot {
        SessionSnapshot {
            sid: self.sid().to_owned(),
            code: self.code.format(),
            phase: self.phase,
            project_dir: self.project_dir.display().to_string(),
            ttl_seconds: self.ttl.as_secs(),
            code_expires_at_ms: self.code_expires_at_ms,
            session_expires_at_ms: self.session_expires_at_ms,
            bound_at_ms: self.bound_at_ms,
            peer_ip: self.peer_ip.clone(),
            end_reason: self.end_reason.as_ref().map(|r| r.as_str().to_owned()),
            audit_path: self.audit_path.display().to_string(),
            commands: self.commands.clone(),
            seq: self.seq,
        }
    }

    /// 要求结束会话（网页点"结束求助"、CLI Ctrl+C、daemon 要退出）。
    ///
    /// **只置信号不做事**：真正的收尾在会话循环里（杀进程组、发 `ending`、写审计、关 socket），
    /// 因为那些都需要独占循环持有的东西。这个方法是 `&self`，所以网页与 IPC 可以随时调。
    pub fn request_stop(&self, reason: EndReason) {
        self.handle.request_stop(reason);
    }

    /// 跑到底，返回结束原因。
    ///
    /// ⚠️ **`ws` 是已经连上 manager 的那条 host 连接**。连接断开不在这里重试：
    /// §7.1"断开视为求助方离开"，重连属于新的一次会话。
    pub async fn run(mut self, ws: Ws) -> Result<EndReason> {
        let outcome = self.run_loop(ws).await;
        // 🔴 **最后一次发布放在这里，而不是循环体内**：无论上面是从哪个分支返回的
        // （外部要求结束、兜底到点、协议错误、连接断开……），此刻的状态才是终态
        // （`finish` 已把 `phase` 置成 Ended、`end_reason` 写进去、在跑的命令都被 cancel）。
        // 放在循环体内会漏掉"从分支里直接 return"的那些路径，而漏掉的后果是
        // 管理侧看到一场**永远停在 Active 的已结束会话**。
        self.touch();
        outcome
    }

    /// 把当前状态发布到句柄上（见 `SessionHandle::snapshot` 的字段注释）。
    ///
    /// ⚠️ **调用点只有三个**：`new()` 末尾、`bump()` 里、以及 `run()` 的出口。
    /// 之所以够，是因为所有状态变化都发生在会话循环里 ⇒ 都要经过 `bump()`（事件）
    /// 或 `finish()`（终态，它也 `bump()`），而循环的每条退出路径都会被 `run()` 出口那次
    /// 兜住。**新增一条"改了状态但不发事件"的路径时，必须自己调一次 `touch()`**——
    /// 漏掉不会有任何东西报错，只是界面停在旧状态上（L2 的
    /// `快照在会话结束之后仍然可读且是终态` 覆盖了上面这三条的骨架）。
    fn touch(&self) {
        if let Ok(mut slot) = self.handle.snapshot.lock() {
            *slot = Some(self.snapshot());
        }
    }

    async fn run_loop(&mut self, ws: Ws) -> Result<EndReason> {
        let (mut sink, mut stream) = ws.split();
        let mut out_rx = self
            .out_rx
            .take()
            .context("HostSession::run 只能调用一次")?;
        let mut ticker = tokio::time::interval(TICK);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // 克隆成局部：`select!` 的分支 future 与分支里的处理代码**同作用域**
        // （整段是一个 async 块），所以任何被 future 借用的东西都不能在处理代码里
        // 再被 `&mut` 借用一次。把要借的四个东西都先拿出来，就没有这个约束。
        let cancel = self.handle.stop.clone();
        let mut liveness = LivenessState::new(self.liveness);
        // 兜底到点。**绑定之前不启用**（那时还不知道 TTL 从哪算起）。
        let mut fallback_deadline: Option<Instant> = None;

        loop {
            tokio::select! {
                biased;

                // ① 外部要求结束
                _ = cancel.cancelled() => {
                    let reason = self.take_stop_reason();
                    return Ok(self.finish(reason, &mut sink).await);
                }

                // ② 兜底到点（`None` 时这一档永不就绪）
                _ = sleep_until_opt(fallback_deadline) => {
                    return Ok(self.finish(EndReason::TtlExpired, &mut sink).await);
                }

                // ③ 有人要往外发一帧
                Some(out) = out_rx.recv() => {
                    if let Err(err) = self.dispatch(out, &mut sink).await {
                        self.notice(format!("往 manager 写帧失败：{err:#}"));
                        return Ok(self.finish(EndReason::ProtocolError, &mut sink).await);
                    }
                }

                // ④ manager 来了一条消息
                msg = stream.next_message() => {
                    match msg {
                        Ok(Some(incoming)) => {
                            liveness.note_rx();
                            if let Some(reason) = self.handle_incoming(incoming) {
                                return Ok(self.finish(reason, &mut sink).await);
                            }
                            if self.bound_at.is_some() && fallback_deadline.is_none() {
                                fallback_deadline = Some(Instant::now() + self.ttl + self.ttl_grace);
                            }
                        }
                        // 对端正常关闭 / 读失败：§7.1"断开视为求助方离开"。
                        Ok(None) => {
                            self.notice("manager 关掉了这条连接".to_owned());
                            return Ok(self.finish(EndReason::ProtocolError, &mut sink).await);
                        }
                        Err(err) => {
                            self.notice(format!("读 manager 的消息失败：{err:#}"));
                            return Ok(self.finish(EndReason::ProtocolError, &mut sink).await);
                        }
                    }
                }

                // ⑤ 保活节拍
                _ = ticker.tick() => {
                    match liveness.action() {
                        LivenessAction::Alive => {}
                        LivenessAction::SendPing => {
                            // ping 发不出去本身不是"连接死了"的证据（写缓冲也可能满）；
                            // 真正的判据仍然是没有入站帧 ⇒ 交给后面的 Dead 分支。
                            if sink.ping().await.is_ok() {
                                liveness.note_ping_sent();
                            }
                        }
                        LivenessAction::Dead => {
                            self.notice(format!(
                                "manager 已静默 {:?}，判定连接已死",
                                liveness.idle_for()
                            ));
                            return Ok(self.finish(EndReason::ProtocolError, &mut sink).await);
                        }
                    }
                }
            }
        }
    }

    /// 收尾：杀掉还在跑的命令、写审计、告诉 manager、关连接、广播最终状态。
    async fn finish(&mut self, reason: EndReason, sink: &mut WsSink) -> EndReason {
        self.phase = SessionPhase::Ended;
        self.end_reason = Some(reason.clone());
        // 结束原因**必须**写进审计——它是"这场会话为什么停了"唯一的权威记录。
        self.audit_record(&AuditRecord::SessionEnded {
            reason: reason.as_str().to_owned(),
        });

        // 🔴 杀掉所有仍在运行的进程组（§9.1"会话结束时杀掉所有仍在运行的进程组"）。
        // **先 cancel 再清表，且不等它们**：执行器那边的终止路径（TERM 整组 → 3 秒 →
        // KILL 整组）在它自己的任务里跑；在这里等会把"结束求助"变成"要等一条
        // `sleep 1000` 跑完才能结束"——而用户点"结束求助"的语义恰恰是"我不想等了"。
        for (_, token) in self.running.drain() {
            token.cancel();
        }
        self.conns.clear();

        let _ = sink
            .send_text(&serde_json::json!({"type": "ending", "reason": reason.as_str()}).to_string())
            .await;
        sink.close(1000, reason.as_str()).await;

        self.bump(|seq| SessionEvent::PhaseChanged {
            seq,
            phase: SessionPhase::Ended,
            reason: Some(reason.as_str().to_owned()),
        });
        reason
    }

    fn take_stop_reason(&self) -> EndReason {
        self.handle
            .stop_reason
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
            // `stop` 被 cancel 但没写原因（不该发生）时按"求助方自己结束"记：总比记
            // `protocol_error` 诚实——那个信号是我们自己内部置的，不是对方的协议问题。
            .unwrap_or(EndReason::HostEnded)
    }

    /// 把一条出站消息加密发出去。返回 `Err` = socket 写失败。
    async fn dispatch(&mut self, out: Outbound, sink: &mut WsSink) -> Result<()> {
        match out {
            Outbound::CommandDone { conn_id, finish } => {
                self.running.remove(&conn_id);
                self.finish_record(&conn_id, finish);
                Ok(())
            }
            Outbound::Frame { conn_id, frame } => {
                // 连接已经没了（manager 发了 conn_closed，或它被协议错误摘掉了）：
                // **静默丢弃**。执行器产出的字节无处可去，但这不是错误——用户关掉一条连接
                // 之后命令的输出继续发过来是正常的。
                let Some(conn) = self.conns.get_mut(&conn_id) else {
                    return Ok(());
                };
                let plaintext = frame
                    .encode()
                    .map_err(|e| anyhow::anyhow!("编码帧失败: {e}"))?;
                let (counter, ciphertext) = conn
                    .crypto
                    .send()
                    .seal(&plaintext)
                    .map_err(|e| anyhow::anyhow!("加密帧失败: {e}"))?;
                let bytes = frame::encode_host_frame(&conn_id, counter, &ciphertext);
                sink.send_binary(&bytes).await
            }
        }
    }

    /// 处理一条来自 manager 的消息。返回 `Some(reason)` = 会话应当就此结束。
    ///
    /// ⚠️ 收 `Incoming` 而不是 `&WsStream`：这个方法**不需要**流的任何东西，而让它借一个
    /// 流进来会在 `select!` 里与"这个分支的 future 正可变借用着流"打架（同一个 async 块）。
    fn handle_incoming(&mut self, incoming: Incoming) -> Option<EndReason> {
        match incoming {
            Incoming::Text(text) => {
                let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
                    self.notice("收到一条不是合法 JSON 的文本帧，已忽略".to_owned());
                    return None;
                };
                match serde_json::from_value::<HostControl>(value) {
                    Ok(control) => self.handle_control(control),
                    Err(err) => {
                        // ⚠️ **看不懂的控制帧不结束会话**：manager 可能比我们新（§15 明确
                        // 允许这种组合），它加一个新帧不是"协议错误"。记一条提示让求助方看见，
                        // 继续跑——这正是本仓库那条"新增协议枚举值前，先答一遍最老的消费方
                        // 遇到它会怎样"在 client 这一侧的答案。
                        self.notice(format!("收到一条看不懂的控制帧，已忽略：{err}"));
                        None
                    }
                }
            }
            Incoming::Binary(bytes) => {
                self.handle_data_frame(&bytes);
                None
            }
            // **保活帧：什么也不做**。但调用方已经在拿到它时 `note_rx()` 过了——
            // 那正是它的全部价值（见 `transport::Incoming::Keepalive` 的注释：
            // 一条空闲的健康会话收到的全是 ping，吞掉它会把健康连接判死）。
            Incoming::Keepalive => None,
            // manager 主动关这条 WS = 求助方该收尾了。原因若已经由 `closed` 控制帧给过，
            // 就用那个；没给过就按协议错误记——静默地把一次断开说成"你结束了"会掩盖真实原因。
            Incoming::Closed(detail) => {
                self.notice(format!("manager 关闭了连接：{detail}"));
                Some(self.end_reason.clone().unwrap_or(EndReason::ProtocolError))
            }
        }
    }

    fn handle_control(&mut self, control: HostControl) -> Option<EndReason> {
        match control {
            HostControl::PeerBound { joiner_ip } => {
                if self.bound_at.is_none() {
                    self.bound_at = Some(Instant::now());
                    self.bound_at_ms = Some(now_ms());
                    // 与 `bound_at_ms` 同一处、同一条件：**重复的 `peer_bound` 不改它**
                    //（否则 manager 重连重发时，界面上的"来自哪台机器"会跟着最后一次走）。
                    self.peer_ip = joiner_ip.clone();
                    // 到期时刻 = 绑定时刻 + 时长。它会被发给协助方（`Info` 的
                    // `sessionExpiresAtMs`），所以用本地时钟算完直接告诉他。
                    self.session_expires_at_ms =
                        Some(self.bound_at_ms.unwrap_or_else(now_ms) + self.ttl.as_millis() as i64);
                    self.phase = SessionPhase::Active;
                    self.audit_record(&AuditRecord::PeerBound {
                        joiner_ip: joiner_ip.clone(),
                    });
                    self.bump(|seq| SessionEvent::PhaseChanged {
                        seq,
                        phase: SessionPhase::Active,
                        reason: None,
                    });
                } else {
                    // 重复的 `peer_bound`：manager 重连时会重发（它不知道我们收没收过）。
                    // **不重新计时**——重发一次就顺延一小时会让"时长由 manager 说了算"失效。
                    self.notice("收到重复的 peer_bound，已忽略（时长不重新计时）".to_owned());
                }
                None
            }
            HostControl::ConnOpened { conn_id } => {
                self.conn_opened(&conn_id);
                None
            }
            HostControl::ConnClosed { conn_id } => {
                self.conn_closed(&conn_id);
                None
            }
            HostControl::ForeignJoinAttempt { ip } => {
                self.audit_record(&AuditRecord::ForeignJoinAttempt { ip: ip.clone() });
                self.bump(|seq| SessionEvent::ForeignJoinAttempt {
                    seq,
                    at_ms: now_ms(),
                });
                None
            }
            HostControl::TtlWarning { remaining_seconds } => {
                self.notice(format!("求助还剩 {remaining_seconds} 秒"));
                None
            }
            HostControl::Closed { reason } => Some(EndReason::from_wire(&reason)),
        }
    }

    /// 登记一条协助方连接（**`ConnCrypto` 在这里现场构造**——见模块头）。
    fn conn_opened(&mut self, conn_id_hex: &str) {
        let conn_id = match ConnId::from_hex(conn_id_hex) {
            Ok(id) => id,
            Err(err) => {
                // 形态就不对 ⇒ 连"哪条连接重复了"都判不了，只能记下来继续跑。
                self.notice(format!("conn_opened 里的 connId 不合法：{err}"));
                return;
            }
        };
        // 🔴 **重复的 connId 显式拒绝，不能靠 `insert` 覆盖**（§5.2）。
        // 覆盖的后果：攻击者重放一条**已经用过**的连接（连同它已经用过的计数器）会"接管"
        // 那条连接，而新的 `ConnCrypto` 计数器从 0 起 —— 对端也把计数器重置的话，两边就
        // 重新在 nonce 0、1、2… 上跑一遍**同一把密钥**。而这一切**在两端都不响**：
        // 帧全都能解开，只是每一帧都在复用 nonce。
        //
        // 🔴 **判据是 `seen_conns`（只增不清），不是 `conns`（活着的那些）**——
        // 查 `conns` 时"关掉再用同一个 connId 开一次"会被放行，而那条路径与上面描述的重放
        // **后果一模一样**（计数器从 0 重来 + 同一把密钥），却连"重放"都不需要：
        // 协助方正常断线重连、复用了同一个 connId 就够了。改动理由见 `seen_conns` 的字段注释。
        if self.seen_conns.contains(&conn_id) {
            self.audit_record(&AuditRecord::ProtocolViolation {
                conn_id: Some(conn_id_hex.to_owned()),
                detail: "同一个 connId 被登记了两次".to_owned(),
            });
            self.notice(format!(
                "connId {conn_id_hex} 被登记了两次，已拒绝第二条（同一枚 connId 只能有一条连接，关掉之后也不能再用它开新的）"
            ));
            return;
        }
        self.seen_conns.insert(conn_id);
        // ★ 现场构造，把它放进表里成为这条连接的一部分。
        let crypto = ConnCrypto::new(Role::Host, self.code.key(), self.sid(), &conn_id);
        self.conns.insert(conn_id, Conn { crypto });
        self.bump(|seq| SessionEvent::ConnOpened {
            seq,
            conn_id: conn_id_hex.to_owned(),
        });
    }

    fn conn_closed(&mut self, conn_id_hex: &str) {
        let Ok(conn_id) = ConnId::from_hex(conn_id_hex) else {
            return;
        };
        // 连接没了 ⇒ 它在跑的命令也没有接收方了。**取消掉**（而不是"让它跑完"）：
        // 那条命令是替这条连接跑的，接收方走了之后它只会在对方机器上白占资源。
        if let Some(token) = self.running.remove(&conn_id) {
            token.cancel();
        }
        if self.conns.remove(&conn_id).is_some() {
            self.bump(|seq| SessionEvent::ConnClosed {
                seq,
                conn_id: conn_id_hex.to_owned(),
            });
        }
    }

    /// 处理一条数据帧（`16B connId ‖ 8B 计数器 ‖ 密文`，§7.3）。
    fn handle_data_frame(&mut self, bytes: &[u8]) {
        let (conn_id, counter, ciphertext) = match frame::decode_host_frame(bytes) {
            Ok(parts) => parts,
            Err(err) => {
                self.audit_record(&AuditRecord::ProtocolViolation {
                    conn_id: None,
                    detail: format!("数据帧解不出头部：{err}"),
                });
                self.notice(format!("数据帧解不出头部，已忽略：{err}"));
                return;
            }
        };
        let Some(conn) = self.conns.get_mut(&conn_id) else {
            // 没登记过的连接。可能是 `conn_opened` 还在路上（顺序上不该发生，丢帧时可能），
            // 也可能是别人在往这条会话里塞字节。**记下来但不结束会话**——前者不该被惩罚，
            // 而后者也已经在加密层被挡住了（没有密钥，它造不出能解开的帧）。
            let hex = conn_id.to_hex();
            self.audit_record(&AuditRecord::ProtocolViolation {
                conn_id: Some(hex.clone()),
                detail: "数据帧来自一条没登记过的连接".to_owned(),
            });
            self.notice(format!("收到一条未登记连接（{hex}）的数据帧，已忽略"));
            return;
        };
        // 🔴 解密失败 / 计数器跳号 ⇒ **结束会话**（§六：`protocol_error` = "求助方侧解密失败
        // 或计数器异常"）。
        // ⚠️ §5.2 那句"跳号或解密失败立即断开**该连接**"与这里不一致，**此处以 §六 为准**：
        // 生命周期那一节才是"会话怎么结束"的权威。§5.2 想要的是"当场停"这个**强度**，
        // 而求助方手上没有"关掉单条协助方连接"的协议手段（host → manager 只有 `ending`
        // 一个方向），所以能做的最强动作就是结束会话。这一格偏严是对的：
        // nonce 复用与重放都必须当场停，代价只是另一次求助要重新发起。
        match conn.crypto.recv().open(counter, ciphertext) {
            Ok(plaintext) => self.handle_frame(conn_id, &plaintext),
            Err(err) => {
                let hex = conn_id.to_hex();
                self.audit_record(&AuditRecord::ProtocolViolation {
                    conn_id: Some(hex.clone()),
                    detail: err.to_string(),
                });
                self.notice(format!("连接 {hex} 的帧校验失败：{err}"));
                self.request_stop(EndReason::ProtocolError);
            }
        }
    }

    /// 处理一条解出来的明文帧。
    fn handle_frame(&mut self, conn_id: ConnId, plaintext: &[u8]) {
        let frame = match Frame::decode(plaintext) {
            Ok(frame) => frame,
            Err(err) => {
                self.audit_record(&AuditRecord::ProtocolViolation {
                    conn_id: Some(conn_id.to_hex()),
                    detail: err.to_string(),
                });
                self.notice(format!("连接 {} 上有一帧解不开，已忽略：{err}", conn_id.to_hex()));
                return;
            }
        };
        match frame {
            Frame::InfoRequest => {
                let mut info = self.info.clone();
                // 用**当前**的到期时刻，不是会话建立时那个（绑定之前是 0）。
                info.session_expires_at_ms = self.session_expires_at_ms.unwrap_or(0);
                self.reply(conn_id, Frame::Info(Box::new(info)));
            }
            Frame::ExecRequest(req) => self.start_command(conn_id, req),
            Frame::Cancel => {
                if let Some(token) = self.running.get(&conn_id) {
                    token.cancel();
                }
            }
            // 协助方方向不该发这些。**记一条但不结束会话**：一个 bug 或一个坏掉的客户端
            // 不该让求助方的会话断掉（真正危险的那类——解密失败、计数器异常——上面已经按
            // protocol_error 处理了）。
            other => {
                let hex = conn_id.to_hex();
                self.notice(format!("连接 {hex} 上收到不该由协助方发出的帧：{other:?}"));
            }
        }
    }

    /// 起一条命令（§9.1 的调度：并发上限、超时钳制、审计）。
    fn start_command(&mut self, conn_id: ConnId, req: ExecRequest) {
        let hex = conn_id.to_hex();
        // **先判后起**——先起再判的话，第 5 条已经在对端机器上跑起来了，而"拒绝"只是
        // "我们不看它的输出"。那正是"结束时会话杀掉所有进程组"这条兜底会被反复用到的写法。
        if self.running.len() >= MAX_CONCURRENT_COMMANDS {
            self.reject_command(conn_id, &hex, &req.command, "并发已满");
            return;
        }
        if self.running.contains_key(&conn_id) {
            // 一条连接只承载一个请求（§八），所以这里只可能是"上一个请求还没收尾"。
            self.reject_command(conn_id, &hex, &req.command, "这条连接上已经有一条命令在跑");
            return;
        }

        let timeout_secs = clamp_timeout_seconds(req.timeout_seconds);
        let token = CancellationToken::new();
        self.running.insert(conn_id, token.clone());
        let seq = self.next_seq();
        self.commands.push(CommandRecord {
            seq,
            conn_id: hex.clone(),
            command: req.command.clone(),
            started_at_ms: now_ms(),
            exit_code: None,
            duration_ms: None,
            timed_out: false,
            truncated: false,
            cancelled: false,
            rejected: None,
        });
        self.audit_record(&AuditRecord::CommandStarted {
            conn_id: hex.clone(),
            command: req.command.clone(),
            cwd: self.project_dir.display().to_string(),
        });
        self.bump(|seq| SessionEvent::CommandStarted {
            seq,
            conn_id: hex.clone(),
            command: req.command.clone(),
        });

        tokio::spawn(run_one_command(
            conn_id,
            req.command,
            timeout_secs,
            self.project_dir.clone(),
            self.sid().to_owned(),
            token,
            self.out_tx.clone(),
            Arc::clone(&self.audit),
            self.handle.events.clone(),
            seq,
        ));
    }

    /// 一条命令**没跑起来**：回一帧 `Error`（协助方据此报 125）+ 留一条界面记录。
    ///
    /// 回 `Error` 帧而不是别的：§8 里 `0x1F Error` 的用途逐字就是"并发已满、请求格式错误等"，
    /// 而 §10 规定协助方遇到"forge 自身失败"要报 125 —— 这两条接上之后，被拒的命令拿到的
    /// 是 125 与一句人能读懂的原因，不是"远端返回了 0 字节"。
    fn reject_command(&mut self, conn_id: ConnId, hex: &str, command: &str, why: &str) {
        self.reply(
            conn_id,
            Frame::Error(ErrorMessage {
                message: if self.running.len() >= MAX_CONCURRENT_COMMANDS {
                    format!("对方机器同时最多跑 {MAX_CONCURRENT_COMMANDS} 条命令，现在已满，请稍后重试")
                } else {
                    why.to_owned()
                },
            }),
        );
        let seq = self.next_seq();
        self.commands.push(CommandRecord {
            seq,
            conn_id: hex.to_owned(),
            command: command.to_owned(),
            started_at_ms: now_ms(),
            exit_code: None,
            duration_ms: None,
            timed_out: false,
            truncated: false,
            cancelled: false,
            rejected: Some(why.to_owned()),
        });
        // 被拒的命令**不发 `SessionEvent`**（它不是"跑了"），所以这一条状态变化不经过
        // `bump()`——必须自己发布，否则界面上的"第 5 条被拒"永远不出现。
        self.touch();
    }

    /// 往一条连接上回一帧明文（→ 出站通道）。
    fn reply(&self, conn_id: ConnId, frame: Frame) {
        // 通道关了（= 会话循环已经不在了）说明会话正在收尾，丢帧是正常的。
        let _ = self.out_tx.send(Outbound::Frame { conn_id, frame });
    }

    /// 把一条命令的终态写回它的展示记录（`SessionSnapshot.commands`）。
    ///
    /// 判据是 `conn_id`：§八"一个协助方连接只承载一个请求" ⇒ 它唯一标识一条命令。
    /// 跳过已经有终态的记录：被拒的命令（`reject_command`）也占着同一个 conn_id 的一条记录，
    /// 而它已经被标了 `rejected`，不该被后来回来的终态覆盖。
    ///
    /// ⚠️ **找不到记录就静默返回**，不 panic：会话正在收尾时 `commands` 的清理与这里的
    /// 回填之间存在一个真实窗口，而"结束会话"这个动作**不该**因为一条记账失败而崩掉。
    fn finish_record(&mut self, conn_id: &ConnId, finish: CommandFinish) {
        let hex = conn_id.to_hex();
        let Some(record) = self
            .commands
            .iter_mut()
            .find(|r| r.conn_id == hex && r.exit_code.is_none() && r.rejected.is_none())
        else {
            return;
        };
        match finish {
            CommandFinish::Ran {
                exit_code,
                duration_ms,
                timed_out,
                truncated,
                cancelled,
            } => {
                record.exit_code = Some(exit_code);
                record.duration_ms = Some(duration_ms);
                record.timed_out = timed_out;
                record.truncated = truncated;
                record.cancelled = cancelled;
            }
            CommandFinish::NotStarted { why } => record.rejected = Some(why),
        }
        self.touch();
    }

    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    fn bump<F: FnOnce(u64) -> SessionEvent>(&mut self, make: F) {
        let seq = self.next_seq();
        // 没有订阅者（网页没开）时 `send` 返回 Err —— 那不是错误。
        let _ = self.handle.events.send(make(seq));
        self.handle.changed.notify_waiters();
        // 事件与快照是**同一份状态的两个视图**（§9.3：SSE 给增量、`current` 给全量），
        // 所以它们必须在同一处发布——分两处迟早会出现"事件发了、快照还是旧的"。
        self.touch();
    }

    fn notice(&mut self, message: String) {
        self.bump(|seq| SessionEvent::Notice { seq, message });
    }

    /// 写一条审计记录。**审计写失败不结束会话**（`audit.rs` 里那条折衷）。
    fn audit_record(&self, record: &AuditRecord) {
        if let Ok(mut audit) = self.audit.lock() {
            audit.append(record);
        }
    }
}

/// 跑一条命令并把结果推回会话循环。
#[allow(clippy::too_many_arguments)]
async fn run_one_command(
    conn_id: ConnId,
    command: String,
    timeout_secs: u32,
    project_dir: PathBuf,
    sid: String,
    token: CancellationToken,
    out_tx: UnboundedSender<Outbound>,
    audit: Arc<Mutex<AuditLog>>,
    events: broadcast::Sender<SessionEvent>,
    seq: u64,
) {
    let (chunk_tx, mut chunk_rx) = mpsc::unbounded_channel::<StreamChunk>();
    // 转发任务：执行器实时产出的块 → 出站通道。**它必须与执行并行**——§9.4 的"实时看到
    // 对方执行的每一条命令"指的是实时看到**输出**，而不是"跑完了才一起给"。
    let forward_out = out_tx.clone();
    let forward = tokio::spawn(async move {
        while let Some(chunk) = chunk_rx.recv().await {
            let frame = match chunk.stream {
                Stream::Stdout => Frame::Stdout(chunk.bytes),
                Stream::Stderr => Frame::Stderr(chunk.bytes),
            };
            if forward_out.send(Outbound::Frame { conn_id, frame }).is_err() {
                break;
            }
        }
    });

    let outcome = executor::run_command(
        RunOptions {
            command: &command,
            cwd: &project_dir,
            session_id: &sid,
            timeout: Duration::from_secs(timeout_secs.into()),
            cancel: token,
        },
        chunk_tx,
    )
    .await;

    // 等转发任务结束（`chunk_tx` 已在 `run_command` 返回时被 drop）⇒ **之后**才发 `Exit`，
    // 这样协助方收到的最后一条数据帧一定排在 `Exit` 之前。
    let _ = forward.await;

    let finish = match outcome {
        Ok(outcome) => {
            if let Ok(mut audit) = audit.lock() {
                audit.append(&AuditRecord::CommandFinished {
                    conn_id: conn_id.to_hex(),
                    exit_code: outcome.exit_code,
                    signal: outcome.signal,
                    timed_out: outcome.timed_out,
                    truncated: outcome.truncated,
                    cancelled: outcome.cancelled,
                    duration_ms: outcome.duration_ms,
                    stdout: String::from_utf8_lossy(&outcome.stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&outcome.stderr).into_owned(),
                });
            }
            let _ = out_tx.send(Outbound::Frame {
                conn_id,
                frame: Frame::Exit(ExitPayload {
                    exit_code: outcome.exit_code,
                    signal: outcome.signal,
                    timed_out: outcome.timed_out,
                    truncated: outcome.truncated,
                    duration_ms: outcome.duration_ms,
                }),
            });
            let _ = events.send(SessionEvent::CommandFinished {
                seq,
                conn_id: conn_id.to_hex(),
                exit_code: outcome.exit_code,
                duration_ms: outcome.duration_ms,
                timed_out: outcome.timed_out,
                truncated: outcome.truncated,
                cancelled: outcome.cancelled,
            });
            CommandFinish::Ran {
                exit_code: outcome.exit_code,
                duration_ms: outcome.duration_ms,
                timed_out: outcome.timed_out,
                truncated: outcome.truncated,
                cancelled: outcome.cancelled,
            }
        }
        Err(err) => {
            // 执行器**自己**失败（起不来 shell 之类），不是"命令返回了非零"。前者报 `Error`
            // 帧（协助方据此报 125），后者是正常结果（`Exit` 帧 + 远端退出码）。两者混起来
            // 会让协助方把"对方机器起不了 shell"读成"命令失败了"——而这两件事的下一步
            // 动作完全不同（一个要找对方的人，一个要看命令本身）。
            if let Ok(mut audit) = audit.lock() {
                audit.append(&AuditRecord::ProtocolViolation {
                    conn_id: Some(conn_id.to_hex()),
                    detail: format!("执行器失败：{err:#}"),
                });
            }
            let _ = out_tx.send(Outbound::Frame {
                conn_id,
                frame: Frame::Error(ErrorMessage {
                    message: format!("本机执行这条命令失败：{err:#}"),
                }),
            });
            CommandFinish::NotStarted {
                why: format!("本机执行这条命令失败：{err:#}"),
            }
        }
    };
    // 释放并发名额（无论成败）——**漏了这一条会让并发额度只减不增**，跑满 4 条之后
    // 这场会话就永远拒绝新命令了（而且要等到会话结束才恢复，症状是"用着用着就不能用了"）。
    let _ = out_tx.send(Outbound::CommandDone { conn_id, finish });
}

/// 当前时刻（UTC 毫秒）。协议里的时间一律是毫秒（与 manager 的 `Date.now()` 对齐）。
fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// 一个"可能永远不 ready"的 sleep：`None` 时返回一个永不完成的 future。
///
/// 用 `pending()` 而不是"睡到很远"：后者在大时间尺度上仍然会有边界（`Instant` 的上限），
/// 而一个真的永不完成的 future 在语义上就是"这一档现在不生效"。
async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending::<()>().await,
    }
}

/// 超时钳制的判据（§9.1）。**拆成纯函数**是因为它有三个边界（0 / 正常 / 上限），而埋在
/// `start_command` 里就只能靠起一条真命令去测——那会把一个纯计算测成一个需要真实进程的用例。
///
/// ⚠️ 超过上限**钳到上限**而不是报错（§9.1 只说"最长 600 秒"）：协助方是个 AI，它给了
/// 一个超范围的值时报错会让它**完全跑不了这条命令**，而钳制让它拿到一个能用的结果加一个
/// 诚实的 `timedOut`。这是刻意的取舍，不是漏了校验。
pub fn clamp_timeout_seconds(requested: u32) -> u32 {
    match requested {
        0 => DEFAULT_TIMEOUT_SECONDS,
        n => n.min(MAX_TIMEOUT_SECONDS),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 结束原因与线上字符串逐字对应() {
        // §六 的七个取值**逐字**钉住：改一个字节，两端的结束原因就对不上了。
        assert_eq!(EndReason::CodeExpired.as_str(), "code_expired");
        assert_eq!(EndReason::TtlExpired.as_str(), "ttl_expired");
        assert_eq!(EndReason::HostEnded.as_str(), "host_ended");
        assert_eq!(EndReason::DaemonStopped.as_str(), "daemon_stopped");
        assert_eq!(EndReason::CodeLocked.as_str(), "code_locked");
        assert_eq!(EndReason::ProtocolError.as_str(), "protocol_error");
        assert_eq!(EndReason::ManagerRestart.as_str(), "manager_restart");

        for reason in [
            EndReason::CodeExpired,
            EndReason::TtlExpired,
            EndReason::HostEnded,
            EndReason::DaemonStopped,
            EndReason::CodeLocked,
            EndReason::ProtocolError,
            EndReason::ManagerRestart,
        ] {
            assert_eq!(
                EndReason::from_wire(reason.as_str()),
                reason,
                "{} 往返不一致",
                reason.as_str()
            );
        }
    }

    /// 🔴 **manager 报了一个我们不认识的原因时，原文要留着**（那条"新增协议枚举值前，
    /// 先答一遍最老的消费方遇到它会怎样"在 client 侧的落地）。
    ///
    /// mutation 自检：把 `from_wire` 的 `other =>` 改成 `_ => EndReason::ProtocolError`，
    /// 这条红——而上面那条往返测试仍然绿（它只喂七个已知值）。**这就是"两条测的是不同的
    /// 东西"**：一条守"已知值没写错"，一条守"未知值不被吞掉"。
    #[test]
    fn 未知的结束原因保留原文而不是退化成协议错误() {
        let reason = EndReason::from_wire("something_new_from_a_newer_manager");
        assert_eq!(
            reason,
            EndReason::Unknown("something_new_from_a_newer_manager".to_owned())
        );
        // 原样回传（会写进审计日志、也会显示给用户）
        assert_eq!(reason.as_str(), "something_new_from_a_newer_manager");
    }

    /// 控制帧的字段名必须与 manager 发出来的**逐字一致**——tag 是 snake_case，字段是
    /// camelCase【已核实：`manager/src/lib/debug-session-registry.ts` 的 `sendHostControl`
    /// 调用点，例如 `{ type: 'conn_opened', connId }`、`{ type: 'ttl_warning', remainingSeconds }`】。
    ///
    /// mutation 自检：把 `rename_all_fields = "camelCase"` 删掉，`conn_id`/`joiner_ip`/
    /// `remaining_seconds` 那几条红（因为线上给的是 `connId`/`joinerIp`/`remainingSeconds`）。
    #[test]
    fn 控制帧按_manager_发出的形态解析() {
        let cases: Vec<(&str, HostControl)> = vec![
            (
                r#"{"type":"peer_bound","joinerIp":"10.1.2.3"}"#,
                HostControl::PeerBound {
                    joiner_ip: Some("10.1.2.3".to_owned()),
                },
            ),
            (
                r#"{"type":"peer_bound","joinerIp":null}"#,
                HostControl::PeerBound { joiner_ip: None },
            ),
            (
                r#"{"type":"conn_opened","connId":"00112233445566778899aabbccddeeff"}"#,
                HostControl::ConnOpened {
                    conn_id: "00112233445566778899aabbccddeeff".to_owned(),
                },
            ),
            (
                r#"{"type":"conn_closed","connId":"00112233445566778899aabbccddeeff"}"#,
                HostControl::ConnClosed {
                    conn_id: "00112233445566778899aabbccddeeff".to_owned(),
                },
            ),
            (
                r#"{"type":"foreign_join_attempt","ip":null}"#,
                HostControl::ForeignJoinAttempt { ip: None },
            ),
            (
                r#"{"type":"ttl_warning","remainingSeconds":300}"#,
                HostControl::TtlWarning {
                    remaining_seconds: 300,
                },
            ),
            (
                r#"{"type":"closed","reason":"ttl_expired"}"#,
                HostControl::Closed {
                    reason: "ttl_expired".to_owned(),
                },
            ),
        ];
        for (json, expected) in cases {
            let value: serde_json::Value = serde_json::from_str(json).expect("测试素材不是 JSON");
            let got: HostControl =
                serde_json::from_value(value).unwrap_or_else(|e| panic!("{json} 解析失败：{e}"));
            assert_eq!(got, expected, "控制帧 {json} 解析结果不对");
        }
    }

    /// 超时钳制的三个边界（§9.1"默认 60 秒，最长 600 秒"）。
    #[test]
    fn 超时钳制() {
        assert_eq!(
            clamp_timeout_seconds(0),
            DEFAULT_TIMEOUT_SECONDS,
            "0（或缺失）应当是默认值，不是 0 秒超时"
        );
        assert_eq!(clamp_timeout_seconds(1), 1);
        assert_eq!(clamp_timeout_seconds(60), 60);
        assert_eq!(clamp_timeout_seconds(600), 600, "正好上限时不该被改");
        assert_eq!(clamp_timeout_seconds(601), MAX_TIMEOUT_SECONDS, "超过上限要钳住");
        assert_eq!(clamp_timeout_seconds(u32::MAX), MAX_TIMEOUT_SECONDS);
    }

    /// 🔴 事件载荷的字段名必须是 **camelCase**（IPC 与网页按 `connId`/`exitCode` 取）。
    ///
    /// 这条测试的由来是一次真实的自伤（同一天在 `audit.rs` 上踩到并被自己那条测试抓住）：
    /// **枚举级的 `rename_all` 只改变体名，字段名一个都不动** —— 于是 JSON 里是
    /// `{"kind":"commandFinished","conn_id":…}`，tag 对了、字段全错。而消费方按 `connId` 取
    /// 拿到的是 `undefined`，**不报错**（§㊽ 那一族："错了但什么都不响"）。
    ///
    /// mutation 自检：删掉 `rename_all_fields = "camelCase"`，这条红。
    #[test]
    fn 事件载荷的字段名是驼峰() {
        let started = serde_json::to_value(SessionEvent::CommandStarted {
            seq: 1,
            conn_id: "ab".repeat(16),
            command: "df -h".to_owned(),
        })
        .expect("序列化失败");
        assert_eq!(started["kind"], "commandStarted", "tag 必须是 camelCase");
        assert!(started.get("connId").is_some(), "缺 connId：{started}");
        assert!(started.get("conn_id").is_none(), "字段名泄漏成 snake_case：{started}");

        let finished = serde_json::to_value(SessionEvent::CommandFinished {
            seq: 2,
            conn_id: "ab".repeat(16),
            exit_code: 7,
            duration_ms: 12,
            timed_out: false,
            truncated: false,
            cancelled: false,
        })
        .expect("序列化失败");
        for key in ["seq", "connId", "exitCode", "durationMs", "timedOut", "truncated", "cancelled"] {
            assert!(finished.get(key).is_some(), "缺字段 {key}：{finished}");
        }

        let phase = serde_json::to_value(SessionEvent::PhaseChanged {
            seq: 3,
            phase: SessionPhase::Active,
            reason: None,
        })
        .expect("序列化失败");
        assert_eq!(phase["phase"], "active", "相位值也必须是 camelCase：{phase}");

        // 快照同理（网页直接渲染它）
        let snapshot_phase = serde_json::to_value(SessionPhase::Waiting).expect("序列化失败");
        assert_eq!(snapshot_phase, "waiting");
    }
}