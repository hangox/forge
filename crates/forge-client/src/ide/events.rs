//! IdeEvent：协议 17 类（与 `ide-protocol/src/events.ts` 对齐）+ 观察台本地事件
//! `network_path_reported` / `sync_progress` / `artifact_progress`（2026-10-09 新增）。
//! 本地事件只走 file sink，禁止 `Emitter::event` 与 machine stdout。
//!
//! 协议事件字段名使用 camelCase、枚举字面量与 zod 完全一致、可空性一致。CLI 侧只会序列化
//! 这些类型；`Deserialize` 仅用于契约测试做往返比对。
//!
//! 🔴 2026-09-08：新增 `HookStepStartedEvent`/`HookStepFinishedEvent`（docs/design/28
//! 统一钩子），协议版本随之从 1 → 2（`capability::IDE_PROTOCOL_VERSION`，两端不兼容跳变，
//! 理由见那个常量旁的注释，这里不重复）。

use serde::{Deserialize, Serialize};

use crate::config::project::{HookOn, HookPhase};

/// 与 zod `jobStatus`（12 值，含 `uncertain`）对齐。`uncertain` 是 IDE 协议独有的
/// 「runner 失联」事实，manager 侧 11 值状态机里没有它，见 `ide-protocol/src/common.ts`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Waiting,
    Leased,
    Syncing,
    Ready,
    Queued,
    Assigned,
    Running,
    Succeeded,
    Failed,
    Expired,
    Canceled,
    Uncertain,
}

/// 与 zod `terminalJobStatus`（4 值）对齐。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalJobStatus {
    Succeeded,
    Failed,
    Expired,
    Canceled,
}

/// 与 zod `runnerPhase` 对齐（`image-build` 是 kebab-case，serde 自动处理）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RunnerPhase {
    ImageBuild,
    Running,
    Collecting,
}

/// 与 zod `syncMode` 对齐。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SyncMode {
    Incremental,
    Full,
    GitBase,
    None,
}

/// 与 zod `logSource` 对齐。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogSource {
    Client,
    Runner,
}

/// 与 zod `logStream` 对齐。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogStream {
    Stdout,
    Stderr,
}

/// runner 日志的恢复路径（zod `logEvent` runner 分支的 `transport` 枚举）。
/// 活跃 job 走原 job transport，历史翻查走 manager 代理——插件据此识别重复渲染。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LogTransport {
    JobTransport,
    ManagerProxy,
}

/// 与 zod `artifactCompleted.mode` 对齐。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactMode {
    Delta,
    Full,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStartedEvent {
    pub protocol_version: u64,
    pub client_version: String,
    pub cwd: String,
    pub command: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextEvent {
    pub project: String,
    pub workspace_tag: Option<String>,
    pub git_head: Option<String>,
    pub dirty: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobSubmittedEvent {
    pub job_id: String,
    pub status: JobStatus,
    pub workspace_queue_position: Option<u64>,
    pub runner_queue_position: Option<u64>,
    pub eta_seconds: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunnerAllocatedEvent {
    pub job_id: String,
    pub runner_id: String,
    pub runner_name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusEvent {
    pub job_id: String,
    pub job_status: JobStatus,
    pub runner_phase: Option<RunnerPhase>,
    pub timestamp: u64,
    pub error_code: Option<String>,
}

/// `queue` 事件：workspace / runner 两个位次**恰好一个非空**（zod union 的同一不变量）。
/// 用构造器 `QueueEvent::workspace` / `QueueEvent::runner` 保证，不让调用方手拼一个两头都
/// 空/两头都有的非法值。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueEvent {
    pub job_id: String,
    pub workspace_queue_position: Option<u64>,
    pub runner_queue_position: Option<u64>,
    pub eta_seconds: Option<u64>,
}

impl QueueEvent {
    pub fn workspace(job_id: &str, position: u64, eta_seconds: Option<u64>) -> Self {
        Self {
            job_id: job_id.to_string(),
            workspace_queue_position: Some(position),
            runner_queue_position: None,
            eta_seconds,
        }
    }

    pub fn runner(job_id: &str, position: u64, eta_seconds: Option<u64>) -> Self {
        Self {
            job_id: job_id.to_string(),
            workspace_queue_position: None,
            runner_queue_position: Some(position),
            eta_seconds,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UncertainEvent {
    pub job_id: String,
    pub uncertain_since: u64,
    pub last_known_status: JobStatus,
    pub runner_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncCompletedEvent {
    pub job_id: String,
    pub mode: SyncMode,
    pub files: u64,
    pub bytes: u64,
    pub duration_ms: u64,
    pub throughput_bytes_per_second: f64,
}

/// 本地观察台专属的同步进度事件。只写 `event_file_sink()`，禁止进入 machine stdout；
/// `bytesSent` 是 client 已读出并交给传输层的字节，不代表 runner 已收到或应用。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncProgressEvent {
    pub job_id: String,
    pub phase: String,
    pub mode: Option<SyncMode>,
    pub bytes_sent: u64,
    pub bytes_total: u64,
    pub elapsed_ms: u64,
    pub throughput_bytes_per_second: f64,
    pub eta_ms: Option<u64>,
}

/// 产物**拉取过程中**的本地观察台事件（2026-10-09 新增）。与 [`SyncProgressEvent`] 同类：
/// 只写 `event_file_sink()`，**禁止进入 machine stdout**（旧 AS 插件对未知事件 fail-closed），
/// 也不进 `ide-protocol` 的 `ideEvent` 联合。
///
/// `bytes_received` 的语义是"已经从网络收下并交给目标文件的 payload 字节数"，不是"远端已经
/// 发完"、更不是"已经校验通过"——落盘走 tmp+rename，校验在下载之后。
///
/// 🔴 `bytes_total` 为 `None` 表示**差量模式**（`mode == delta`）：差量传的是"EOCD 尾窗 +
/// 中央目录 + 变更条目 + 间隙"，字节数跟产物总大小没有可比关系，拿 `size` 当分母算出来的
/// 百分比是编的。差量只报已传字节，**不伪造百分比**（设计 41 §8）。
///
/// ⚠️ **分工写清楚，免得消费端各猜各的**：
/// - `throughput_bytes_per_second` **差量时照样给**（速度是"已传字节 / 这一段耗时"，与有没有
///   总数无关，差量也有速度可读）；
/// - `eta_ms` 在差量时恒为 `None`（没有总数就没有剩余时间可外推）；
/// - **「画不画百分比」由消费端按 `bytes_total` 是否存在决定**，服务端不替它决定，也不给
///   `bytes_total` 兜一个假值——`None` 本身就是"这一格没有意义"的信号。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactProgressEvent {
    pub job_id: String,
    pub index: u64,
    pub name: String,
    pub bytes_received: u64,
    pub bytes_total: Option<u64>,
    pub mode: ArtifactMode,
    pub throughput_bytes_per_second: f64,
    pub eta_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionStatsEvent {
    pub job_id: String,
    pub image_built: bool,
    pub duration_ms: u64,
    pub log_truncated: bool,
}

/// `log` 事件。zod 里按 `source` 分成两个形状（client 的 `transport` 恒 null、`jobId` 可空；
/// runner 的 `transport` 必填、`jobId` 非空），Rust 用一个带 `Option` 的结构 + 两个构造器
/// 表达同一约束——序列化结果与 zod 两个分支逐字节一致。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogEvent {
    pub job_id: Option<String>,
    pub source: LogSource,
    pub transport: Option<LogTransport>,
    pub stream: LogStream,
    pub seq: u64,
    pub line: String,
}

impl LogEvent {
    pub fn client(stream: LogStream, seq: u64, line: &str) -> Self {
        Self {
            job_id: None,
            source: LogSource::Client,
            transport: None,
            stream,
            seq,
            line: line.to_string(),
        }
    }

    pub fn runner(job_id: &str, transport: LogTransport, stream: LogStream, seq: u64, line: &str) -> Self {
        Self {
            job_id: Some(job_id.to_string()),
            source: LogSource::Runner,
            transport: Some(transport),
            stream,
            seq,
            line: line.to_string(),
        }
    }
}

/// 本地观察台的 pull 网络路径事件（design/20 §4.5）。
/// 这不是新探测：字段由 PullSessionCollector::finish() 已有的 network_path 摘要映射而来。
/// 用 IDE 事件自己的可 Deserialize 类型表达，避免把仅 Serialize 的 session 内部类型拖进
/// 协议；本地 file_sink 与 UI 因而能复用同一事件流展示 manager 已有的信息。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkPathSampleEvent {
    pub kind: String,
    pub local_ip: Option<String>,
    pub remote_ip: Option<String>,
    pub relay_url: Option<String>,
    pub interface_name: Option<String>,
    pub selected: bool,
    pub rtt_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkSelectedPathEvent {
    pub observed_at_ms: u64,
    pub path: NetworkPathSampleEvent,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkPathReportedEvent {
    pub job_id: String,
    pub transport_kind: String,
    pub final_paths: Vec<NetworkPathSampleEvent>,
    pub selected_history: Vec<NetworkSelectedPathEvent>,
    pub selected_change_count: u64,
    pub missed_event_count: u64,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactStartedEvent {
    pub job_id: String,
    pub index: u64,
    pub name: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactCompletedEvent {
    pub job_id: String,
    pub index: u64,
    pub name: String,
    pub relative_path: String,
    pub local_path: String,
    pub sha256: String,
    pub mode: ArtifactMode,
    pub bytes_transferred: u64,
    pub saved_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WarningEvent {
    pub job_id: Option<String>,
    pub code: String,
    pub message: String,
    pub retryable: bool,
    pub action_hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorEvent {
    pub job_id: Option<String>,
    pub stage: String,
    pub code: String,
    pub message: String,
    pub retryable: bool,
    pub exit_code: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletedEvent {
    pub job_id: Option<String>,
    pub job_status: TerminalJobStatus,
    pub exit_code: i64,
    pub duration_ms: u64,
}

/// 统一钩子（docs/design/28 §二/§六）的步骤级事件。**只标记"哪一步开始/结束"，不搬运
/// stdout/stderr 正文**——钩子输出捕获后进入既有 [`LogEvent`]，不新增第三条日志通道
/// （28 号 §六原话："hook stdout/stderr 捕获后进入现有日志事件，不能直接污染 NDJSON
/// stdout"）。`on`/`phase` 复用 `config::project` 里的同名类型——这是同一个概念（工程配置
/// 选的执行位置/时点），不是像 [`NetworkPathSampleEvent`] 那样需要独立演进的对外契约专用
/// 形状，复用不会把内部实现细节泄漏进协议：这两个枚举本身就是协议的一部分（config.toml
/// 里 `on`/`phase` 的取值与 context.json/这里的事件三处共用同一张有限值表）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HookStepStartedEvent {
    /// client.before 执行时尚无远端 job，为 `None`。
    pub job_id: Option<String>,
    pub on: HookOn,
    pub phase: HookPhase,
    /// 该槽内从 0 开始的步骤序号——不是全局步骤序号，四槽各自独立计数。
    pub step_index: u32,
    /// 2026-09-08 复核 F10："step 事件也缺 attemptId"——同一个 job 的同一个槽可能有多次
    /// attempt（`--rerun-hooks` 开新 attempt 重跑），没有这个字段时 IDE 收到一串
    /// `hook_step_started`/`hook_step_finished` 事件无法判断它们属于哪一次尝试。恒非空
    /// ——attempt_id 在任何步骤开始之前就已经分配好（`Journal::next_attempt_id`）。
    pub attempt_id: String,
}

/// 字段集合与 [`crate::hooks::context::StepResult`] 逐一对齐——28 号 §六："日志与
/// StepResult 共享 on/phase/stepIndex/exitCode/signal/duration/resultDir 字段"，
/// `attempt_id` 是这两个事件独有的补充字段（见 [`HookStepStartedEvent::attempt_id`]），
/// `StepResult` 本身不需要它——journal 里 attempt_id 已经是外层 `JournalEntry` 的字段。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HookStepFinishedEvent {
    pub job_id: Option<String>,
    pub on: HookOn,
    pub phase: HookPhase,
    pub step_index: u32,
    pub attempt_id: String,
    /// 因信号终止、spawn 失败等原因拿不到真实退出码时为 `None`，不伪造 0/1。
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub duration_ms: u64,
    /// 仅 after 槽非空；before 槽恒为 `None`（没有结果目录可写）。
    pub result_dir: Option<String>,
}

/// `ideEvent` 的判别联合。`#[serde(tag = "event")]` 生成与 zod `event` 字面量一致的
/// `"event": "session_started"` 之类标记；`rename_all = "snake_case"` 把 `SessionStarted`
/// 变体名转成 `session_started`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum IdeEvent {
    SessionStarted(SessionStartedEvent),
    Context(ContextEvent),
    JobSubmitted(JobSubmittedEvent),
    RunnerAllocated(RunnerAllocatedEvent),
    Status(StatusEvent),
    Queue(QueueEvent),
    Uncertain(UncertainEvent),
    SyncCompleted(SyncCompletedEvent),
    ExecutionStats(ExecutionStatsEvent),
    SyncProgress(SyncProgressEvent),
    ArtifactProgress(ArtifactProgressEvent),
    Log(LogEvent),
    ArtifactStarted(ArtifactStartedEvent),
    ArtifactCompleted(ArtifactCompletedEvent),
    NetworkPathReported(NetworkPathReportedEvent),
    Warning(WarningEvent),
    Error(ErrorEvent),
    Completed(CompletedEvent),
    HookStepStarted(HookStepStartedEvent),
    HookStepFinished(HookStepFinishedEvent),
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn fixtures_dir() -> PathBuf {
        // CARGO_MANIFEST_DIR = crates/forge-client；仓库根的 ide-protocol 在往上两级。
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../ide-protocol/fixtures")
    }

    /// 递归断言两个 JSON 值等价。数字按数学值比较而不是按表示形式：`20480.0`（Rust 的
    /// `f64` 序列化）与 `20480`（TS 的 `JSON.stringify` 输出）对 zod `z.number()` 是同一个
    /// 值，字节级 `serde_json::Value` 相等会把它们判成不等——那是表示差异，不是协议漂移。
    /// 字符串/键/结构必须逐字相等（那才是字段名与枚举字面量漂移真正会命中的地方）。
    fn assert_json_equiv(actual: &serde_json::Value, expected: &serde_json::Value) {
        use serde_json::Value;
        match (actual, expected) {
            (Value::Object(a), Value::Object(b)) => {
                assert_eq!(a.len(), b.len(), "对象键数量不同: {actual:?} vs {expected:?}");
                for (k, av) in a {
                    let bv = b.get(k).unwrap_or_else(|| panic!("对象缺键 {k}: {expected:?}"));
                    assert_json_equiv(av, bv);
                }
            }
            (Value::Array(a), Value::Array(b)) => {
                assert_eq!(a.len(), b.len(), "数组长度不同: {actual:?} vs {expected:?}");
                for (av, bv) in a.iter().zip(b) {
                    assert_json_equiv(av, bv);
                }
            }
            (Value::Number(a), Value::Number(b)) => {
                assert_eq!(a.as_f64(), b.as_f64(), "数字不同: {a} vs {b}");
            }
            _ => assert_eq!(actual, expected),
        }
    }

    /// 把 `ide-protocol/fixtures/valid/*.json` 反序列化进本模块类型再重新序列化，
    /// 必须与原始 JSON **逐值相等**——serde 默认忽略未知字段，字段名/枚举字面量一旦漂移，
    /// 重新序列化就会缺字段或变 null，往返不等、当场红。这是漂移检测的主手段。
    #[test]
    fn round_trips_all_valid_ide_fixtures() {
        let valid = fixtures_dir().join("valid");
        let mut event_files = 0;
        let mut seq_files = 0;

        for entry in std::fs::read_dir(&valid).expect("valid fixtures 目录必须存在") {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            let raw = std::fs::read_to_string(&path).expect("读 fixture 失败");
            let original: serde_json::Value = serde_json::from_str(&raw).expect("fixture 必须是合法 JSON");

            match name.as_str() {
                // capability 握手是单独的类型（见 capability.rs 的测试）。
                "capability-v2-full-feature-set.json" => continue,
                // pluginAuditEvent 是 AS 插件自身的审计 envelope，不属于 CLI 的 15 类事件。
                "plugin-audit-project-service-started.json" => continue,
                _ => {}
            }

            if original.is_array() {
                // ideEventSequence：逐个反序列化再整体重序列化。
                let events: Vec<IdeEvent> =
                    serde_json::from_str(&raw).expect("序列 fixture 应反序列化成功");
                let round: serde_json::Value = serde_json::to_value(&events).unwrap();
                assert_json_equiv(&round, &original);
                seq_files += 1;
            } else {
                let event: IdeEvent = serde_json::from_str(&raw).expect("事件 fixture 应反序列化成功");
                let round: serde_json::Value = serde_json::to_value(&event).unwrap();
                assert_json_equiv(&round, &original);
                event_files += 1;
            }
        }

        assert!(event_files > 0, "应至少覆盖一个单事件 fixture");
        assert!(seq_files > 0, "应至少覆盖一个序列 fixture");
    }

    /// 同步进度事件只供本地观察台读取；字段仍使用既有 camelCase 事件约定，但不进入协议 fixture。
    #[test]
    fn sync_progress_serializes_complete_summary_fixture() {
        let event = IdeEvent::SyncProgress(SyncProgressEvent {
            job_id: "job_x".into(),
            phase: "transferring".into(),
            mode: Some(SyncMode::Full),
            bytes_sent: 1024,
            bytes_total: 2048,
            elapsed_ms: 2300,
            throughput_bytes_per_second: 512.0,
            eta_ms: Some(2000),
        });
        let actual = serde_json::to_value(&event).unwrap();
        let expected = serde_json::json!({
            "event": "sync_progress",
            "jobId": "job_x",
            "phase": "transferring",
            "mode": "full",
            "bytesSent": 1024,
            "bytesTotal": 2048,
            "elapsedMs": 2300,
            "throughputBytesPerSecond": 512.0,
            "etaMs": 2000,
        });
        assert_eq!(actual, expected);
    }

    #[test]
    fn network_path_reported_serializes_complete_summary_fixture() {
        // 用完整期望 JSON 整体比对（不是散着断言）：字段名、null 可空性、嵌套
        // selectedHistory[].path、truncated 中任意一个漂移都会当场红。
        let event = IdeEvent::NetworkPathReported(NetworkPathReportedEvent {
            job_id: "job_x".into(),
            transport_kind: "iroh".into(),
            final_paths: vec![NetworkPathSampleEvent {
                kind: "ip".into(),
                local_ip: Some("10.0.0.2".into()),
                remote_ip: Some("10.0.0.3".into()),
                relay_url: None,
                interface_name: Some("en0".into()),
                selected: false,
                rtt_ms: Some(12),
            }],
            selected_history: vec![NetworkSelectedPathEvent {
                observed_at_ms: 7,
                path: NetworkPathSampleEvent {
                    kind: "relay".into(),
                    local_ip: Some("10.0.0.2".into()),
                    remote_ip: None,
                    relay_url: Some("https://relay.example".into()),
                    interface_name: Some("en0".into()),
                    selected: true,
                    rtt_ms: Some(34),
                },
            }],
            selected_change_count: 2,
            missed_event_count: 3,
            truncated: true,
        });
        let actual = serde_json::to_value(&event).unwrap();
        let expected = serde_json::json!({
            "event": "network_path_reported",
            "jobId": "job_x",
            "transportKind": "iroh",
            "finalPaths": [{
                "kind": "ip",
                "localIp": "10.0.0.2",
                "remoteIp": "10.0.0.3",
                "relayUrl": null,
                "interfaceName": "en0",
                "selected": false,
                "rttMs": 12
            }],
            "selectedHistory": [{
                "observedAtMs": 7,
                "path": {
                    "kind": "relay",
                    "localIp": "10.0.0.2",
                    "remoteIp": null,
                    "relayUrl": "https://relay.example",
                    "interfaceName": "en0",
                    "selected": true,
                    "rttMs": 34
                }
            }],
            "selectedChangeCount": 2,
            "missedEventCount": 3,
            "truncated": true
        });
        assert_eq!(actual, expected, "网络路径事件的字段形状与嵌套 camelCase 不得漂移");
    }

    /// 每类事件各一份「期望 JSON」快照——valid fixtures 没覆盖到的类型（job_submitted /
    /// runner_allocated / context / uncertain / execution_stats / artifact_started / warning /
    /// error）靠这里钉住字段名与可空性，不依赖 TS 侧有没有对应 fixture。
    /// `artifact_progress` **两种模式各一格**（full 有总数 / delta 恒 null）：后者的可空性
    /// 正是「差量不伪造百分比」这条口径在序列化层的表达，只测一种模式等于没测。
    #[test]
    fn serializes_each_event_to_expected_json() {
        let cases: Vec<(IdeEvent, serde_json::Value)> = vec![
            (
                IdeEvent::SessionStarted(SessionStartedEvent {
                    protocol_version: 1,
                    client_version: "0.8.0".into(),
                    cwd: "/workspace/app".into(),
                    command: vec!["forge".into(), "./gradlew".into(), ":main:assembleDebug".into()],
                }),
                serde_json::json!({
                    "event": "session_started",
                    "protocolVersion": 1,
                    "clientVersion": "0.8.0",
                    "cwd": "/workspace/app",
                    "command": ["forge", "./gradlew", ":main:assembleDebug"],
                }),
            ),
            (
                IdeEvent::Context(ContextEvent {
                    project: "acme-app".into(),
                    workspace_tag: Some("ws_abc".into()),
                    git_head: Some("deadbeef".into()),
                    dirty: true,
                }),
                serde_json::json!({
                    "event": "context",
                    "project": "acme-app",
                    "workspaceTag": "ws_abc",
                    "gitHead": "deadbeef",
                    "dirty": true,
                }),
            ),
            (
                IdeEvent::JobSubmitted(JobSubmittedEvent {
                    job_id: "job_x".into(),
                    status: JobStatus::Waiting,
                    workspace_queue_position: Some(2),
                    runner_queue_position: None,
                    eta_seconds: Some(90),
                }),
                serde_json::json!({
                    "event": "job_submitted",
                    "jobId": "job_x",
                    "status": "waiting",
                    "workspaceQueuePosition": 2,
                    "runnerQueuePosition": null,
                    "etaSeconds": 90,
                }),
            ),
            (
                IdeEvent::RunnerAllocated(RunnerAllocatedEvent {
                    job_id: "job_x".into(),
                    runner_id: "run_y".into(),
                    runner_name: "runner-linux-1".into(),
                }),
                serde_json::json!({
                    "event": "runner_allocated",
                    "jobId": "job_x",
                    "runnerId": "run_y",
                    "runnerName": "runner-linux-1",
                }),
            ),
            (
                IdeEvent::Status(StatusEvent {
                    job_id: "job_x".into(),
                    job_status: JobStatus::Running,
                    runner_phase: Some(RunnerPhase::Running),
                    timestamp: 2000,
                    error_code: None,
                }),
                serde_json::json!({
                    "event": "status",
                    "jobId": "job_x",
                    "jobStatus": "running",
                    "runnerPhase": "running",
                    "timestamp": 2000,
                    "errorCode": null,
                }),
            ),
            (
                IdeEvent::Queue(QueueEvent::workspace("job_x", 0, Some(30))),
                serde_json::json!({
                    "event": "queue",
                    "jobId": "job_x",
                    "workspaceQueuePosition": 0,
                    "runnerQueuePosition": null,
                    "etaSeconds": 30,
                }),
            ),
            (
                IdeEvent::Uncertain(UncertainEvent {
                    job_id: "job_x".into(),
                    uncertain_since: 5000,
                    last_known_status: JobStatus::Running,
                    runner_id: Some("run_y".into()),
                }),
                serde_json::json!({
                    "event": "uncertain",
                    "jobId": "job_x",
                    "uncertainSince": 5000,
                    "lastKnownStatus": "running",
                    "runnerId": "run_y",
                }),
            ),
            (
                IdeEvent::SyncCompleted(SyncCompletedEvent {
                    job_id: "job_x".into(),
                    mode: SyncMode::Incremental,
                    files: 12,
                    bytes: 3072,
                    duration_ms: 1500,
                    throughput_bytes_per_second: 2048.0,
                }),
                serde_json::json!({
                    "event": "sync_completed",
                    "jobId": "job_x",
                    "mode": "incremental",
                    "files": 12,
                    "bytes": 3072,
                    "durationMs": 1500,
                    "throughputBytesPerSecond": 2048.0,
                }),
            ),
            (
                IdeEvent::SyncProgress(SyncProgressEvent {
                    job_id: "job_x".into(),
                    phase: "transferring".into(),
                    mode: Some(SyncMode::Full),
                    bytes_sent: 2 * 1024 * 1024,
                    bytes_total: 8 * 1024 * 1024,
                    elapsed_ms: 2300,
                    throughput_bytes_per_second: 913456.0,
                    eta_ms: Some(6500),
                }),
                serde_json::json!({
                    "event": "sync_progress",
                    "jobId": "job_x",
                    "phase": "transferring",
                    "mode": "full",
                    "bytesSent": 2097152,
                    "bytesTotal": 8388608,
                    "elapsedMs": 2300,
                    "throughputBytesPerSecond": 913456.0,
                    "etaMs": 6500,
                }),
            ),
            (
                // 全量产物拉取：有总数 ⇒ 有百分比与 ETA。
                IdeEvent::ArtifactProgress(ArtifactProgressEvent {
                    job_id: "job_x".into(),
                    index: 0,
                    name: "acme_4.19.0_debug.apk".into(),
                    bytes_received: 3 * 1024 * 1024,
                    bytes_total: Some(12 * 1024 * 1024),
                    mode: ArtifactMode::Full,
                    throughput_bytes_per_second: 1572864.0,
                    eta_ms: Some(6000),
                }),
                serde_json::json!({
                    "event": "artifact_progress",
                    "jobId": "job_x",
                    "index": 0,
                    "name": "acme_4.19.0_debug.apk",
                    "bytesReceived": 3145728,
                    "bytesTotal": 12582912,
                    "mode": "full",
                    "throughputBytesPerSecond": 1572864.0,
                    "etaMs": 6000,
                }),
            ),
            (
                // 差量产物拉取：**没有总数**（`bytesTotal: null`）——差量字节与产物大小不可比，
                // 这里不许出现一个拿 `size` 当分母的百分比，ETA 同理只能是 null。
                IdeEvent::ArtifactProgress(ArtifactProgressEvent {
                    job_id: "job_x".into(),
                    index: 1,
                    name: "acme_4.19.0_debug.apk".into(),
                    bytes_received: 4096,
                    bytes_total: None,
                    mode: ArtifactMode::Delta,
                    throughput_bytes_per_second: 2048.0,
                    eta_ms: None,
                }),
                serde_json::json!({
                    "event": "artifact_progress",
                    "jobId": "job_x",
                    "index": 1,
                    "name": "acme_4.19.0_debug.apk",
                    "bytesReceived": 4096,
                    "bytesTotal": null,
                    "mode": "delta",
                    "throughputBytesPerSecond": 2048.0,
                    "etaMs": null,
                }),
            ),
            (
                IdeEvent::ExecutionStats(ExecutionStatsEvent {
                    job_id: "job_x".into(),
                    image_built: true,
                    duration_ms: 42000,
                    log_truncated: false,
                }),
                serde_json::json!({
                    "event": "execution_stats",
                    "jobId": "job_x",
                    "imageBuilt": true,
                    "durationMs": 42000,
                    "logTruncated": false,
                }),
            ),
            (
                IdeEvent::Log(LogEvent::client(LogStream::Stderr, 1, "同步工作区")),
                serde_json::json!({
                    "event": "log",
                    "jobId": null,
                    "source": "client",
                    "transport": null,
                    "stream": "stderr",
                    "seq": 1,
                    "line": "同步工作区",
                }),
            ),
            (
                IdeEvent::Log(LogEvent::runner("job_x", LogTransport::JobTransport, LogStream::Stdout, 42, "> Task :app:assembleDebug")),
                serde_json::json!({
                    "event": "log",
                    "jobId": "job_x",
                    "source": "runner",
                    "transport": "job-transport",
                    "stream": "stdout",
                    "seq": 42,
                    "line": "> Task :app:assembleDebug",
                }),
            ),
            (
                IdeEvent::ArtifactStarted(ArtifactStartedEvent {
                    job_id: "job_x".into(),
                    index: 0,
                    name: "app-debug.apk".into(),
                    size: 197,
                }),
                serde_json::json!({
                    "event": "artifact_started",
                    "jobId": "job_x",
                    "index": 0,
                    "name": "app-debug.apk",
                    "size": 197,
                }),
            ),
            (
                IdeEvent::ArtifactCompleted(ArtifactCompletedEvent {
                    job_id: "job_x".into(),
                    index: 0,
                    name: "app-debug.apk".into(),
                    relative_path: "outputs/apk/debug/app-debug.apk".into(),
                    local_path: "/tmp/forge/outputs/app-debug.apk".into(),
                    sha256: "a".repeat(64),
                    mode: ArtifactMode::Delta,
                    bytes_transferred: 1024,
                    saved_bytes: 2048,
                }),
                serde_json::json!({
                    "event": "artifact_completed",
                    "jobId": "job_x",
                    "index": 0,
                    "name": "app-debug.apk",
                    "relativePath": "outputs/apk/debug/app-debug.apk",
                    "localPath": "/tmp/forge/outputs/app-debug.apk",
                    "sha256": "a".repeat(64),
                    "mode": "delta",
                    "bytesTransferred": 1024,
                    "savedBytes": 2048,
                }),
            ),
            (
                IdeEvent::Warning(WarningEvent {
                    job_id: Some("job_x".into()),
                    code: "SYNC_FALLBACK".into(),
                    message: "git 基线不可用，降级全量同步".into(),
                    retryable: false,
                    action_hint: Some("用完整 clone（去掉 --depth）".into()),
                }),
                serde_json::json!({
                    "event": "warning",
                    "jobId": "job_x",
                    "code": "SYNC_FALLBACK",
                    "message": "git 基线不可用，降级全量同步",
                    "retryable": false,
                    "actionHint": "用完整 clone（去掉 --depth）",
                }),
            ),
            (
                IdeEvent::Error(ErrorEvent {
                    job_id: Some("job_x".into()),
                    stage: "submit".into(),
                    code: "BAD_TOKEN".into(),
                    message: "提交构建被拒绝".into(),
                    retryable: false,
                    exit_code: 2,
                }),
                serde_json::json!({
                    "event": "error",
                    "jobId": "job_x",
                    "stage": "submit",
                    "code": "BAD_TOKEN",
                    "message": "提交构建被拒绝",
                    "retryable": false,
                    "exitCode": 2,
                }),
            ),
            (
                IdeEvent::Completed(CompletedEvent {
                    job_id: Some("job_x".into()),
                    job_status: TerminalJobStatus::Succeeded,
                    exit_code: 0,
                    duration_ms: 42000,
                }),
                serde_json::json!({
                    "event": "completed",
                    "jobId": "job_x",
                    "jobStatus": "succeeded",
                    "exitCode": 0,
                    "durationMs": 42000,
                }),
            ),
            (
                IdeEvent::HookStepStarted(HookStepStartedEvent {
                    job_id: None,
                    on: HookOn::Client,
                    phase: HookPhase::Before,
                    step_index: 0,
                    attempt_id: "att_1".into(),
                }),
                serde_json::json!({
                    "event": "hook_step_started",
                    "jobId": null,
                    "on": "client",
                    "phase": "before",
                    "stepIndex": 0,
                    "attemptId": "att_1",
                }),
            ),
            (
                IdeEvent::HookStepFinished(HookStepFinishedEvent {
                    job_id: Some("job_x".into()),
                    on: HookOn::Runner,
                    phase: HookPhase::After,
                    step_index: 1,
                    attempt_id: "att_1".into(),
                    exit_code: Some(0),
                    signal: None,
                    duration_ms: 4200,
                    result_dir: Some("/srv/forge/jobs/job_x/hook-results/runner-after".into()),
                }),
                serde_json::json!({
                    "event": "hook_step_finished",
                    "jobId": "job_x",
                    "on": "runner",
                    "phase": "after",
                    "stepIndex": 1,
                    "attemptId": "att_1",
                    "exitCode": 0,
                    "signal": null,
                    "durationMs": 4200,
                    "resultDir": "/srv/forge/jobs/job_x/hook-results/runner-after",
                }),
            ),
        ];

        for (event, expected) in cases {
            let actual = serde_json::to_value(&event).expect("事件应可序列化");
            assert_eq!(actual, expected, "事件序列化与期望 JSON 不一致: {actual}");
        }
    }
}
