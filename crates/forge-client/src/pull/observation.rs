//! 产物拉取观测（docs/design/20 阶段 1：client 内部测量，不上报）。
//!
//! **先讲意图**：`forge pull` 是 job 终态之后可重复发生 0..N 次的客户端诊断事件，不是 job
//! 生命周期的一段。为了回答「拉取为什么慢、为什么失败、失败在哪一步、差量为什么没生效」，
//! 每次 pull 记一个 session（整次调用：trigger/status/计数/耗时/会话级失败原因），每个**真正
//! 尝试过**的 artifact 记一个 item（单产物：mode/outcome/实际字节/耗时/fallback 原因/失败阶段）。
//! 未尝试的 artifact 不伪造 item，由 session 的 `unattempted_count` 表达。
//!
//! **本模块的边界**：只定义数据结构 + finalizer 纯逻辑，不发任何网络请求、不碰磁盘、不打印。
//! 上报（本地 outbox）是阶段 3 的事，manager 表结构是阶段 2 的事，两者都不在这里——阶段 1
//! 的职责是「把测量做对」，产出可被后续阶段序列化的结构化事实。
//!
//! **finalizer 为什么必须覆盖提前 return**（design/20 §7.1）：`cli/pull.rs` 的 `execute` 有
//! 十几条提前退出路径（查询失败/snapshot 异常/transport 建立失败/单个 artifact 失败）。这些
//! 路径里「失败」是唯一且最重要的观测事实，漏了哪条，页面就对哪类失败失忆。所以 finalizer
//! 不放在 `execute` 的正常出口，而由外层包装函数在**任何**返回路径上都调一次。

use std::time::Instant;

use crate::network::session::{NetworkPathSource, PullNetworkPathSummary, http_network_path_summary};

/// 触发方式：`forge run` 构建成功后自动拉取 vs 独立 `forge pull`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PullTrigger {
    /// 独立 `forge pull`（clap 默认值）。
    #[default]
    Manual,
    Auto,
}

impl PullTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            PullTrigger::Auto => "auto",
            PullTrigger::Manual => "manual",
        }
    }
}

/// session 总状态——「部分成功」与「失败」是两个不同的状态，不能用一个总退出码抹平
/// （design/20 §2.1：「多产物为什么只拿到一部分」必须可见）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionStatus {
    Succeeded,
    PartialFailed,
    Failed,
}

impl SessionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            SessionStatus::Succeeded => "succeeded",
            SessionStatus::PartialFailed => "partial-failed",
            SessionStatus::Failed => "failed",
        }
    }
}

/// 三种展示模式（design/20 §5.3）。`fallback-full` 是「尝试差量后退回全量」，必须跟直接全量
/// 区分开——两者的 `transferredBytes` 口径不同（前者 = 差量探测字节 + 全量，可大于原大小）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactMode {
    Delta,
    Full,
    FallbackFull,
}

impl ArtifactMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ArtifactMode::Delta => "delta",
            ArtifactMode::Full => "full",
            ArtifactMode::FallbackFull => "fallback-full",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactOutcome {
    Succeeded,
    Failed,
}

impl ArtifactOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            ArtifactOutcome::Succeeded => "succeeded",
            ArtifactOutcome::Failed => "failed",
        }
    }
}

/// 稳定失败阶段（design/20 §3.2 的真实失败面归并）。分两层：
/// - 会话级（artifact 之前，session 无 item）：`QueryFailed`/`SnapshotError`/`TransportSetup`；
/// - item 级（单 artifact 失败）：`Network`/`LocalDisk`/`Integrity`/`Rejected`/`ArtifactGone`。
///
/// 这些是跨端稳定词汇，机器可判，不上传包含路径/凭据的原始错误栈。pre-artifact 三个值
/// 与 §7.1 的命名一致（query_failed / snapshot_error / transport_setup）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureStage {
    /// 查询 job：manager 网络失败或结构化拒绝。
    QueryFailed,
    /// snapshot 异常：缺 jobSecret / runner / artifacts。
    SnapshotError,
    /// transport 建立失败。
    TransportSetup,
    /// 全量请求的网络/连接/流中断。
    Network,
    /// 本机落盘失败（tmp 创建 / write / flush / rename）。
    LocalDisk,
    /// 完整性：sha256 校验不过。
    Integrity,
    /// 远端结构化拒绝（非 ARTIFACT_GONE 的其它 Rejected）。
    Rejected,
    /// 产物已随 workspace/retention 回收。
    ArtifactGone,
}

impl FailureStage {
    pub fn as_str(self) -> &'static str {
        match self {
            FailureStage::QueryFailed => "query_failed",
            FailureStage::SnapshotError => "snapshot_error",
            FailureStage::TransportSetup => "transport_setup",
            FailureStage::Network => "network",
            FailureStage::LocalDisk => "local_disk",
            FailureStage::Integrity => "integrity",
            FailureStage::Rejected => "rejected",
            FailureStage::ArtifactGone => "artifact_gone",
        }
    }

    /// 该 stage 的默认稳定失败码（design/20 §12.1 #5：从 §3.2 的真实分支归并稳定枚举，不把
    /// 动态错误文本落库）。`QueryFailed` 默认归为 `request_failed`——查询 job 的两种失败
    /// （网络失败 vs 结构化拒绝）里，只有结构化拒绝需要调用方覆盖成 `Rejected`，其余 stage
    /// 与 code 一一对应。
    pub fn default_code(self) -> Option<FailureCode> {
        match self {
            FailureStage::QueryFailed => Some(FailureCode::RequestFailed),
            FailureStage::SnapshotError => Some(FailureCode::SnapshotInvalid),
            FailureStage::TransportSetup => Some(FailureCode::TransportSetupFailed),
            FailureStage::Network => Some(FailureCode::RequestFailed),
            FailureStage::LocalDisk => Some(FailureCode::DiskWriteFailed),
            FailureStage::Integrity => Some(FailureCode::IntegrityMismatch),
            FailureStage::Rejected => Some(FailureCode::Rejected),
            FailureStage::ArtifactGone => Some(FailureCode::ArtifactGone),
        }
    }
}

/// 稳定失败码（design/20 §3.2 归并 + manager `pullFailureCode` 枚举镜像）——同 stage 内的机器
/// 可判原因。值域必须与 `manager/schema/common.ts` 的 `pullFailureCode` 完全一致，否则上报会
/// 被 zod 拒绝（INVALID_BODY）。这是**归并后的稳定枚举**，不是 `Rejected.code` 这类动态文本。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureCode {
    TransportSetupFailed,
    SnapshotInvalid,
    RequestFailed,
    StreamFailed,
    DiskWriteFailed,
    PermissionDenied,
    IntegrityMismatch,
    ArtifactGone,
    Rejected,
    InfraError,
}

impl FailureCode {
    pub fn as_str(self) -> &'static str {
        match self {
            FailureCode::TransportSetupFailed => "transport_setup_failed",
            FailureCode::SnapshotInvalid => "snapshot_invalid",
            FailureCode::RequestFailed => "request_failed",
            FailureCode::StreamFailed => "stream_failed",
            FailureCode::DiskWriteFailed => "disk_write_failed",
            FailureCode::PermissionDenied => "permission_denied",
            FailureCode::IntegrityMismatch => "integrity_mismatch",
            FailureCode::ArtifactGone => "artifact_gone",
            FailureCode::Rejected => "rejected",
            FailureCode::InfraError => "infra_error",
        }
    }
}

/// 单个 artifact 的观测结论。字段语义对应 design/20 §4.1 `artifact_pull_observations` 的
/// client 侧版本——`name`/`sha256`/`original_bytes` 来自 `BuildSnapshot.artifacts`（权威值，
/// 阶段 2 由 manager 再对照 canonical 校验，不信客户端重复自报）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactObservation {
    /// `apo_...` observation id——client 生成，本地 outbox 重试保持不变（幂等主键）。
    pub id: String,
    /// `snapshot.artifacts[i].index`。
    pub artifact_index: u64,
    /// 产物名（`snapshot.artifacts[i].name`）。
    pub name: String,
    /// 权威 sha256（`snapshot.artifacts[i].sha256`）。
    pub sha256: String,
    /// 权威原大小（`snapshot.artifacts[i].size`）。
    pub original_bytes: u64,
    /// 本次 pull 内的处理顺序，0 起。
    pub ordinal: usize,
    pub mode: ArtifactMode,
    pub outcome: ArtifactOutcome,
    /// 实际传输的 payload 字节：delta = 差量实际传输字节；full = 原大小（sha256 校验通过 ⟹
    /// 收到字节数 = 权威大小）；fallback-full = 差量探测字节 + 全量；失败 = 失败前已接收的
    /// 部分字节（能拿到时）。
    pub transferred_bytes: u64,
    pub duration_ms: u64,
    /// `fallback-full` 时的退化原因（复用 `orchestrate::FallbackReason` 词汇 + infra_error/
    /// write_failed）；直接 delta/full 时为 None。
    pub fallback_reason: Option<String>,
    pub failure_stage: Option<FailureStage>,
    /// 稳定失败码（design/20 §3.2 归并的稳定枚举；直接 delta/full/成功时为 None）。
    pub failure_code: Option<FailureCode>,
    pub entries_changed: Option<usize>,
    pub entries_total: Option<usize>,
}

/// 会话级失败（artifact 之前就失败了，没有 item 可挂）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionFailure {
    pub stage: FailureStage,
    pub code: Option<FailureCode>,
}

/// 拉取会话收集器——在 `execute` 入口创建，逐 artifact 追加 item，最后 `finish()` 产出汇总。
pub struct PullSessionCollector {
    pub pull_id: String,
    pub job_id: String,
    pub trigger: PullTrigger,
    /// 展示/关联字段：写入非空 `ReportMeta.invocation_id`，**不作主键**，允许多 session 共享
    /// （design/20 §4.1：一次 CLI 进程拉多个 job 时它们共享同一个值）。
    pub client_invocation_id: Option<String>,
    pub client_started_at_ms: u64,
    pub client_endpoint_id: Option<String>,
    pub hostname: Option<String>,
    pub client_version: String,
    started: Instant,
    expected_count: Option<usize>,
    /// 传输建立耗时（select_transport 的单调时长，Ok/Err 都记）；None = 没走到这一步。
    transport_setup_ms: Option<u64>,
    /// 本客户端积压未送达的观测条数（阶段 3 outbox 填，阶段 1 恒为 0）。
    lost_observation_count: u64,
    /// 是否允许进 outbox（design/20 §7.3：查询 job 被 manager 结构化拒绝——非归属 404——时
    /// **不允许**反向写入目标 job；其余路径默认允许）。
    outbox_eligible: bool,
    /// 网络路径观测来源（§4.5/§7.4）：select_transport 成功后 attach；None = 未走到 transport
    /// 建立（旧 client 语义由 manager 侧区分，client 侧 None 直接序列化成 null）。
    network_path_source: Option<NetworkPathSource>,
    items: Vec<ArtifactObservation>,
    session_failure: Option<SessionFailure>,
}

impl PullSessionCollector {
    /// `pull_id` 由调用方在 pull 入口独立生成（`pll_...`，design/20 §4.1：不复用
    /// invocation_id）；`client_invocation_id` 是 `ReportMeta.invocation_id`（可空，仅展示/
    /// 关联）。`client_started_at_ms`/`hostname`/`client_endpoint_id`/`client_version` 都是
    /// 展示/解释字段，从 `report::meta::snapshot()` 取，拿不到就留空——它们是观测上下文，
    /// 不该因为自己缺失反过来阻断测量。
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        pull_id: String,
        job_id: String,
        trigger: PullTrigger,
        client_invocation_id: Option<String>,
        client_started_at_ms: u64,
        client_endpoint_id: Option<String>,
        hostname: Option<String>,
        client_version: String,
    ) -> Self {
        Self {
            pull_id,
            job_id,
            trigger,
            client_invocation_id,
            client_started_at_ms,
            client_endpoint_id,
            hostname,
            client_version,
            started: Instant::now(),
            expected_count: None,
            transport_setup_ms: None,
            lost_observation_count: 0,
            outbox_eligible: true,
            network_path_source: None,
            items: Vec::new(),
            session_failure: None,
        }
    }

    /// snapshot 拿到后设置 canonical artifact 数量；拿不到 snapshot 就留 None（design/20 §4.1
    /// `expectedCount` 可空）。
    pub fn set_expected_count(&mut self, count: usize) {
        self.expected_count = Some(count);
    }

    /// 记录传输建立耗时（design/20 §4.1 `transportSetupMs`）。成功 = 建立耗时，失败 = 失败前
    /// 耗了多久——**Ok/Err 都记**（reviewer #1，§9.1 反证专门杀"只在成功时记"的笨实现）。
    pub fn set_transport_setup_ms(&mut self, ms: u64) {
        self.transport_setup_ms = Some(ms);
    }

    /// attach 网络路径观测来源（§7.4 #5）：`select_transport` 成功后调用。collector 持
    /// `Arc<NetworkPathTracker>`，所以 `execute_inner` 里 transport 在提前 return 时 drop，也不
    /// 丢 finalizer 读取路径摘要的能力——**不得**在每个 return 前手工 set_network_path。
    pub fn attach_network_path(&mut self, source: NetworkPathSource) {
        self.network_path_source = Some(source);
    }

    /// 追加一个已尝试 artifact 的结论。ordinal 由调用方按处理顺序传（0 起）。
    pub fn record_item(&mut self, item: ArtifactObservation) {
        self.items.push(item);
    }

    /// 会话级失败（artifact 之前）：查询失败/snapshot 异常/transport 建立失败。
    pub fn mark_session_failure(&mut self, stage: FailureStage, code: Option<FailureCode>) {
        self.session_failure = Some(SessionFailure { stage, code });
    }

    /// 本次上报之前、本客户端上积压未送达的观测条数（design/20 §4.1 `lostObservationCount`，
    /// 客户端级信号，阶段 3 由 outbox 持久化计数填入）。在 pull 入口读到后 set 一次。
    pub fn set_lost_observation_count(&mut self, count: u64) {
        self.lost_observation_count = count;
    }

    /// 标记本 session 不允许进 outbox（design/20 §7.3：查询 job 被 manager 结构化拒绝——
    /// 非归属 404——时，不能反向写入目标 job）。其余路径（网络失败、snapshot 异常、artifact
    /// 失败）保持默认 eligible。
    pub fn mark_outbox_ineligible(&mut self) {
        self.outbox_eligible = false;
    }

    /// 已尝试的 artifact 数（= 已记录 item 数）。
    pub fn attempted(&self) -> usize {
        self.items.len()
    }

    /// 下一个 item 的 ordinal——就是当前 item 数，调用方不必自己维护计数器。
    pub fn next_ordinal(&self) -> usize {
        self.items.len()
    }

    /// finalizer：任何返回路径都必须调一次（由 `execute` 的外层包装负责，不在业务分支里到处调）。
    pub fn finish(self) -> PullSessionSummary {
        let succeeded = self.items.iter().filter(|i| i.outcome == ArtifactOutcome::Succeeded).count();
        let attempted = self.items.len();
        let failed = attempted - succeeded;
        // 未尝试数：snapshot 已知时 = canonical 数 - 已尝试数；未知时为 0（没有可对照的期望值）。
        let unattempted = self.expected_count.map(|e| e.saturating_sub(attempted)).unwrap_or(0);
        // 状态判定按 design/20 §7.1 约定 2 的 item 成败计数推导（不能用外层 Result 的 Ok/Err，
        // §7.1 初版踩过：Err≠partial、Ok≠全成功）。四格：0 item → failed；全部失败 → failed；
        // 有成功且有失败/未尝试 → partial-failed；全部成功且无未尝试 → succeeded。
        // unattempted>0 && failed==0 今天不可达（循环只有失败才提前 return），但把它纳入
        // partial-failed 是为了「将来有跳过产物的优化」时给对答案，而不是静默 Succeeded（§㊻）。
        let status = if self.session_failure.is_some() || succeeded == 0 {
            SessionStatus::Failed
        } else if failed > 0 || unattempted > 0 {
            SessionStatus::PartialFailed
        } else {
            SessionStatus::Succeeded
        };

        // §7.4 #6：finish() 才冻结 networkPath——Iroh 读 tracker 累积 state（不重读当前网络，
        // 保证 outbox 重放同一份 JSON 不漂移）；HTTP 用固定空摘要；None（未走到 transport）= null。
        let network_path = match &self.network_path_source {
            Some(NetworkPathSource::Iroh(tracker)) => Some(tracker.freeze()),
            Some(NetworkPathSource::Http) => Some(http_network_path_summary()),
            None => None,
        };

        PullSessionSummary {
            pull_id: self.pull_id,
            job_id: self.job_id,
            trigger: self.trigger,
            client_invocation_id: self.client_invocation_id,
            status,
            expected_count: self.expected_count,
            attempted_count: attempted,
            succeeded_count: succeeded,
            failed_count: failed,
            unattempted_count: unattempted,
            duration_ms: self.started.elapsed().as_millis() as u64,
            transport_setup_ms: self.transport_setup_ms,
            network_path,
            failure_stage: self.session_failure.as_ref().map(|f| f.stage),
            // 会话级失败：code 优先用调用方显式给的（如查询 job 结构化拒绝 → Rejected），没给
            // 就从 stage 归并出默认码（snapshot_error → snapshot_invalid 等）。
            failure_code: self
                .session_failure
                .as_ref()
                .and_then(|f| f.code.or_else(|| f.stage.default_code())),
            lost_observation_count: self.lost_observation_count,
            client_started_at_ms: self.client_started_at_ms,
            client_endpoint_id: self.client_endpoint_id,
            hostname: self.hostname,
            client_version: self.client_version,
            outbox_eligible: self.outbox_eligible,
            items: self.items,
        }
    }
}

/// finalizer 产出的会话汇总——原始计数 + 结论都在这里，打印方（cli/pull.rs）把两者并排输出
/// （§㊺：只打结论的探针坏了永远不会知道）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullSessionSummary {
    pub pull_id: String,
    pub job_id: String,
    pub trigger: PullTrigger,
    pub client_invocation_id: Option<String>,
    pub status: SessionStatus,
    pub expected_count: Option<usize>,
    pub attempted_count: usize,
    pub succeeded_count: usize,
    pub failed_count: usize,
    pub unattempted_count: usize,
    pub duration_ms: u64,
    pub transport_setup_ms: Option<u64>,
    /// 网络路径摘要（§4.5）：Iroh = 冻结的 tracker state，HTTP = transportKind=http 空摘要，
    /// None = 旧 client / transport 建立前失败（manager 侧结合 failureStage 区分）。
    pub network_path: Option<PullNetworkPathSummary>,
    pub failure_stage: Option<FailureStage>,
    pub failure_code: Option<FailureCode>,
    pub lost_observation_count: u64,
    pub client_started_at_ms: u64,
    pub client_endpoint_id: Option<String>,
    pub hostname: Option<String>,
    pub client_version: String,
    pub outbox_eligible: bool,
    pub items: Vec<ArtifactObservation>,
}

/// 在 pull 入口独立生成 pullId（`pll_...`）——design/20 §4.1「为什么 pullId 不复用
/// invocation_id」：invocation_id 的语义是"一次 CLI 进程"，pullId 要表达的是"一次 pull"。
/// 一次进程拉多个 job 时复用 invocation_id 会让这些 pull 坍成同一行。`pll_` + unix 毫秒 +
/// 进程 id，单次 pull 内稳定、多次 pull 各自不同。
pub fn new_pull_id() -> String {
    let ms = unix_millis();
    format!("pll_{}_{}", std::process::id(), ms)
}

/// 在记录每个 artifact item 时生成 observation id（`apo_...`）——design/20 §4.1「id 固定，
/// 本地 outbox 重试保持不变」。跟 pullId 一样：`apo_` + unix 毫秒 + 进程 id，外加一个进程内
/// 自增序号保证**同一个 pull 里多个 artifact、同一个毫秒内**也不会撞（item id 是全局唯一
/// 主键，比 pullId 多一层进程内并发）。
pub fn new_observation_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("apo_{}_{}_{}", std::process::id(), unix_millis(), seq)
}

/// 当前进程的 invocation_id（`ReportMeta.invocation_id`）——session 的 `clientInvocationId`
/// 展示/关联字段。拿不到（测试直调 execute 时没有 init）为 None，不是错误。
pub fn current_invocation_id() -> Option<String> {
    crate::report::meta::snapshot().and_then(|m| {
        if m.invocation_id.is_empty() {
            None
        } else {
            Some(m.invocation_id)
        }
    })
}

/// 当前 unix 毫秒时间戳（clientStartedAt 用）。
pub fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(ordinal: usize, outcome: ArtifactOutcome) -> ArtifactObservation {
        ArtifactObservation {
            id: format!("apo_test_{ordinal}"),
            artifact_index: ordinal as u64,
            name: format!("artifact-{ordinal}.apk"),
            sha256: "a".repeat(64),
            original_bytes: 100,
            ordinal,
            mode: ArtifactMode::Full,
            outcome,
            transferred_bytes: 100,
            duration_ms: 100 + ordinal as u64,
            fallback_reason: None,
            failure_stage: None,
            failure_code: None,
            entries_changed: None,
            entries_total: None,
        }
    }

    fn collector() -> PullSessionCollector {
        PullSessionCollector::start("pull_x".into(), "job_x".into(), PullTrigger::Manual, None, 1_000, None, None, "v0".into())
    }

    /// 反证 §9.1「只记 job 汇总就够」：一次 pull 两个 artifact、耗时不同——summary 必须保留
    /// 逐 item 的 duration，不能压成一个总数。同时锁「全成功 = Succeeded」。
    #[test]
    fn finalize_keeps_per_item_duration_instead_of_a_single_total() {
        let mut c = collector();
        c.set_expected_count(2);
        c.record_item(item(0, ArtifactOutcome::Succeeded));
        c.record_item(item(1, ArtifactOutcome::Succeeded));

        let summary = c.finish();
        assert_eq!(summary.status, SessionStatus::Succeeded);
        assert_eq!(summary.items.len(), 2);
        assert_eq!(summary.items[0].duration_ms, 100);
        assert_eq!(summary.items[1].duration_ms, 101, "两个 artifact 各自耗时必须保留，不能汇总成一个");
    }

    /// 反证 §9.1「失败不需要上报」：第二个 artifact 失败 → partial-failed，成功项 + 失败项都
    /// 保留，unattempted 计数正确。
    #[test]
    fn finalize_marks_partial_failed_and_counts_unattempted_when_a_middle_item_fails() {
        let mut c = collector();
        c.set_expected_count(3);
        c.record_item(item(0, ArtifactOutcome::Succeeded));
        let mut failed = item(1, ArtifactOutcome::Failed);
        failed.failure_stage = Some(FailureStage::Network);
        c.record_item(failed);

        let summary = c.finish();
        assert_eq!(summary.status, SessionStatus::PartialFailed);
        assert_eq!(summary.succeeded_count, 1);
        assert_eq!(summary.failed_count, 1);
        assert_eq!(summary.unattempted_count, 1, "第 3 个 artifact 未尝试，应由 unattempted 表达而非伪造 item");
        assert_eq!(summary.attempted_count, 2);
    }

    /// 第一个 artifact 即失败（0 成功）→ Failed，不是 PartialFailed。
    #[test]
    fn finalize_marks_failed_when_no_item_succeeds() {
        let mut c = collector();
        c.set_expected_count(2);
        let mut failed = item(0, ArtifactOutcome::Failed);
        failed.failure_stage = Some(FailureStage::ArtifactGone);
        c.record_item(failed);

        let summary = c.finish();
        assert_eq!(summary.status, SessionStatus::Failed);
        assert_eq!(summary.succeeded_count, 0);
        assert_eq!(summary.failed_count, 1);
    }

    /// 🔴 §㊻ 防线：`unattempted > 0 && failed == 0` 必须判 `partial-failed`，不能是 Succeeded。
    /// 今天 execute_inner 的循环只有失败才提前 return，这个状态不可达；但将来加「已下载过、
    /// sha 一致的产物直接跳过」这类优化后它就可达了——届时若判 Succeeded，页面显示"全部成功"
    /// 而实际有产物没拿到，且不会报任何错。判据必须在 finalizer 里一次写对，不靠调用方记得。
    #[test]
    fn finalize_marks_partial_failed_when_some_artifacts_were_skipped_not_failed() {
        let mut c = collector();
        c.set_expected_count(3);
        c.record_item(item(0, ArtifactOutcome::Succeeded));

        let summary = c.finish();
        assert_eq!(summary.status, SessionStatus::PartialFailed, "成功但没有失败、却还有未尝试的产物，不能算 Succeeded");
        assert_eq!(summary.succeeded_count, 1);
        assert_eq!(summary.failed_count, 0);
        assert_eq!(summary.unattempted_count, 2);
    }

    /// 反证 §9.1「只有 item 表就够」：transport 建立前失败——session Failed 可见、items=0。
    #[test]
    fn finalize_marks_failed_session_with_zero_items_on_preflight_failure() {
        let mut c = collector();
        c.mark_session_failure(FailureStage::TransportSetup, None);

        let summary = c.finish();
        assert_eq!(summary.status, SessionStatus::Failed);
        assert!(summary.items.is_empty(), "artifact 前失败没有 item 可挂，页面要能靠 session 指出 transport_setup");
        assert_eq!(summary.failure_stage, Some(FailureStage::TransportSetup));
    }

    /// expectedCount 未设置（snapshot 都没拿到）时 unattempted = 0，不是负的或凭空大数。
    #[test]
    fn finalize_unattempted_is_zero_when_expected_count_unknown() {
        let mut c = collector();
        c.record_item(item(0, ArtifactOutcome::Succeeded));
        let summary = c.finish();
        assert_eq!(summary.expected_count, None);
        assert_eq!(summary.unattempted_count, 0);
    }

    /// 反证 §9.1「transferredBytes = artifact.size 冒充」：fallback-full 的 transferred 可大于
    /// original（差量探测字节 + 全量）。数据结构本身必须允许这种值，不能把 transferred 钳制
    /// 在 original 以内。
    #[test]
    fn observation_allows_transferred_larger_than_original_for_fallback() {
        let mut fallback = item(0, ArtifactOutcome::Succeeded);
        fallback.mode = ArtifactMode::FallbackFull;
        fallback.original_bytes = 100;
        fallback.transferred_bytes = 130;
        assert_eq!(fallback.transferred_bytes, 130, "fallback-full 的 transferredBytes 必须允许大于 originalBytes");
    }

    /// duration 是调用方测量的单调时钟值，summary 原样透传不重算——「固定值」反证的锚点：
    /// 两个受控 artifact 注入不同 duration，summary 必须不同（不能是个写死的 26.7s）。
    #[test]
    fn summary_preserves_injected_durations_exactly() {
        let mut c = collector();
        let mut a = item(0, ArtifactOutcome::Succeeded);
        a.duration_ms = 1;
        let mut b = item(1, ArtifactOutcome::Succeeded);
        b.duration_ms = 10_000;
        c.record_item(a);
        c.record_item(b);
        let summary = c.finish();
        assert_eq!(summary.items[0].duration_ms, 1);
        assert_eq!(summary.items[1].duration_ms, 10_000);
        assert_ne!(summary.items[0].duration_ms, summary.items[1].duration_ms);
    }
}
