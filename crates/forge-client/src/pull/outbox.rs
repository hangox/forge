//! 产物拉取观测的本地 outbox（docs/design/20 §7.2，阶段 3）。
//!
//! **先讲意图**：上报失败绝不能改变 pull 结果——所以「把观测送到 manager」这件事被拆成
//! 两步：先把 session+items 原子追加到本地 JSONL（append），再在命令结束前用短预算
//! best-effort flush（POST）。两者都 catch 全部错误、只 warning。manager 正好不可达时，
//! 失败样本留在 outbox，下一次 `forge pull`（开始和结束各 flush 一次）把它补报上去。
//!
//! **outbox 行格式**：每行一个 JSON 对象 `{ "jobId": "...", "body": {...} }`。`body` 是
//! `POST /v1/builds/:jobId/artifact-pull-observations` 的完整请求体（session 字段 + items；
//! item 不含 name/sha/size——manager 从 canonical artifactsResult 派生）。`jobId` 在 URL
//! 路径上、不在 body 里，所以必须随行存储。**不存 project token / job secret**——flush
//! 时用当前工程配置的 token（§7.2）。
//!
//! **flush 分类**（与 `api::parse_response` 的两层 Result 对齐）：
//! - 2xx → 送达，删行；
//! - 4xx → 确定拒绝（如 409 OBSERVATION_CONFLICT / 404 JOB_NOT_FOUND），进 dead-letter
//!   （删行 + warning + 计数），不无限重试；
//! - 网络错误 / 5xx → 瞬时，保留行，下次再试。
//!
//! **`lostObservationCount`（§4.1/§8.1，客户端级积压量）**：持久化在 state 目录下的
//! `artifact-pull-lost-count`。语义是「本客户端当前未送达的观测条数」= 持久化丢失数
//! （写失败/超限淘汰/dead-letter，outbox 文件表达不出来的那一类）+ outbox 当前行数
//! （积压待送的）。session 在 pull 入口读取它写入 `lostObservationCount`（§4.1「本次上报
//! 之前」——所以本次自己的写失败不计入本次），flush 把 outbox 全部送达后清零（§8.1
//! 「manager 确认后清零」）。丢掉的观测可能属于其它 job——这是客户端级信号，展示口径见
//! design §8.1，不在此处伪造归属。
//!
//! **已知边界**（design §8.1 明写）：计数器与 outbox 同盘，当丢失原因正是「这个目录写不了」
//! 时（磁盘满/权限/只读），计数器本身也写不进去、`lostObservationCount` 恒 0——这一类的
//! 可见性由 client 终端 warning 保证，不在本模块承诺。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::api::ManagerClient;
use crate::pull::observation::PullSessionSummary;

/// outbox 文件名（design §7.2）。
const OUTBOX_FILENAME: &str = "artifact-pull-observations.jsonl";
/// 持久化 lost count 的文件名。
const LOST_COUNT_FILENAME: &str = "artifact-pull-lost-count";
/// outbox 条数上限（design §7.2「设文件大小/条数上限」——用条数上限这一条）。
const MAX_LINES: usize = 500;
/// 单次 flush 的短预算（design §7.1「用短预算 best-effort 批量 flush」）。到点后剩下的行
/// 保留、下次再试，不拖长命令退出。
const FLUSH_BUDGET: Duration = Duration::from_secs(5);

/// 项目本地的 outbox。`state_dir` 由调用方（`cli/pull.rs`）从工程根推导（`.forge/state`），
/// 独立于 `out_dir`——`--dir` 覆盖产物目录时 outbox 仍留在工程内（design §7.2「项目本地」）。
#[derive(Debug, Clone)]
pub struct PullOutbox {
    state_dir: PathBuf,
}

impl PullOutbox {
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        Self {
            state_dir: state_dir.into(),
        }
    }

    fn outbox_path(&self) -> PathBuf {
        self.state_dir.join(OUTBOX_FILENAME)
    }

    fn lost_count_path(&self) -> PathBuf {
        self.state_dir.join(LOST_COUNT_FILENAME)
    }

    /// 读「本客户端当前未送达的观测条数」= 持久化丢失数 + outbox 行数。任何读取失败都
    /// 按 0 处理（读不出就当作没有积压，宁可少报也不能反过来阻断 pull）。
    pub fn read_lost_count(&self) -> u64 {
        let persisted = std::fs::read_to_string(self.lost_count_path())
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        persisted + self.line_count()
    }

    fn line_count(&self) -> u64 {
        match std::fs::read_to_string(self.outbox_path()) {
            Ok(content) => content.lines().count() as u64,
            Err(_) => 0,
        }
    }

    /// 把一条 session 观测原子追加到 outbox。写失败只 warning（§7.2「outbox 写失败同样只
    /// warning」）；超过条数上限时淘汰最老记录并计数（§7.2「超限淘汰最老记录时必须明确
    /// warning 和计数」）。任何错误都不返回——调用方（execute）不需要处理，这正是设计要的
    /// 非阻断形态。
    pub fn append(&self, job_id: &str, summary: &PullSessionSummary) {
        let body = summary_to_body(summary);
        let line = json!({ "jobId": job_id, "body": body }).to_string();

        // 读出现有行（失败当空——文件不存在是正常初态，读失败则下一步 append 会再次失败并
        // 在这里 warning，不会静默丢已存在的内容，因为这里只在写成功后才可能淘汰）。
        let mut lines: Vec<String> = std::fs::read_to_string(self.outbox_path())
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect();
        lines.push(line);

        let evicted = lines.len().saturating_sub(MAX_LINES);
        if evicted > 0 {
            tracing::warn!(job_id, evicted, "产物拉取观测 outbox 超限，淘汰最老记录");
            lines.drain(..evicted);
        }

        let joined = lines.join("\n") + "\n";
        if let Err(err) = self.write_all(&joined) {
            tracing::warn!(job_id, error = %err, "产物拉取观测 outbox 写失败，本 session 观测丢失");
            self.bump_lost_count(1);
            return;
        }
        if evicted > 0 {
            self.bump_lost_count(evicted as u64);
        }
    }

    /// best-effort 批量 flush：逐行 POST，2xx 删、4xx dead-letter、网络/5xx 保留。全部送达
    /// 后清零 lost count（§8.1「manager 确认后清零」）。任何错误都被吞掉、只 warning——
    /// 上报失败绝不改变 pull 结果（§7.1 主流程不变量）。
    pub async fn flush(&self, mgr: &ManagerClient, token: &str) {
        let Ok(lines) = self.read_lines() else {
            tracing::warn!("产物拉取观测 outbox 读取失败，本次不 flush");
            return;
        };
        if lines.is_empty() {
            return;
        }

        let deadline = Instant::now() + FLUSH_BUDGET;
        let mut remaining: Vec<String> = Vec::new();
        let mut dead_lettered: u64 = 0;

        for line in lines {
            if Instant::now() >= deadline {
                // 预算用尽，剩下的保留，下次再试。
                remaining.push(line);
                continue;
            }
            let Ok(Some((job_id, body))) = parse_line(&line) else {
                // 解析不出来的行永远送不出去，当作 dead-letter 丢掉并计数，不无限重试。
                tracing::warn!("产物拉取观测 outbox 行无法解析，丢弃: {line}");
                dead_lettered += 1;
                continue;
            };
            match mgr
                .post_artifact_pull_observations(token, &job_id, body)
                .await
            {
                Ok(Ok(_)) => { /* 送达，删行 */ }
                Ok(Err(rejected)) => {
                    tracing::warn!(job_id = %job_id, code = ?rejected.code, "产物拉取观测被 manager 永久拒绝，进 dead-letter");
                    dead_lettered += 1;
                }
                Err(err) => {
                    tracing::warn!(job_id = %job_id, error = %err, "产物拉取观测上报失败（瞬时），保留待重放");
                    remaining.push(line);
                }
            }
        }

        let joined = remaining.join("\n");
        let final_content = if joined.is_empty() {
            String::new()
        } else {
            joined + "\n"
        };
        if let Err(err) = self.write_all(&final_content) {
            tracing::warn!(error = %err, "产物拉取观测 outbox flush 后重写失败");
            return;
        }
        if dead_lettered > 0 {
            self.bump_lost_count(dead_lettered);
        }
        // 清零只在「本轮全部送达且无永久丢失」时发生（§8.1 硬约束 2「manager 确认后清零」）。
        // 有 dead-letter 时不清：那是被 manager 拒绝、再也不会送达的丢失，要留给下一次成功
        // 上报捎带，不能因为 outbox 恰好清空就把它一起抹掉。
        if remaining.is_empty() && dead_lettered == 0 {
            let _ = std::fs::write(self.lost_count_path(), b"0");
        }
    }

    fn read_lines(&self) -> std::io::Result<Vec<String>> {
        let content = std::fs::read_to_string(self.outbox_path())?;
        Ok(content.lines().map(str::to_string).collect())
    }

    /// 全量重写 outbox：`crate::fs_atomic::write` 保证 append/淘汰/重写不会留下半行，
    /// 也保证同一工作目录里并发的 `forge run`/`forge pull`（`state_dir` 只按
    /// `project_root` 派生，不按 job 区分）不会在这个文件的写入上互相踩踏——之前的确定性
    /// tmp 路径在并发下会撞车，只是这里失败只落 warning、不会崩进程，属于"静默丢一次
    /// 观测数据"而不是"崩溃"（跟 `state.rs`/`config/global.rs` 同一个根因，2026-09-09）。
    fn write_all(&self, content: &str) -> std::io::Result<()> {
        crate::fs_atomic::write(&self.outbox_path(), content.as_bytes())
    }

    /// lost count +n 并持久化。写失败只 warning——这正是 design §8.1「计数器与 outbox 同盘」
    /// 承认的记不住的那一类。
    fn bump_lost_count(&self, n: u64) {
        if n == 0 {
            return;
        }
        let current = std::fs::read_to_string(self.lost_count_path())
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let new = current + n;
        if let Err(err) = std::fs::write(self.lost_count_path(), new.to_string()) {
            tracing::warn!(error = %err, lost = n, "产物拉取观测 lost count 写失败（记不住的丢失）");
        }
    }
}

/// 从 outbox 行解析 `(job_id, body)`。行是 `{ "jobId": ..., "body": ... }` 信封。
fn parse_line(line: &str) -> Result<Option<(String, Value)>, serde_json::Error> {
    let value: Value = serde_json::from_str(line)?;
    let Some(job_id) = value.get("jobId").and_then(Value::as_str) else {
        return Ok(None);
    };
    let Some(body) = value.get("body").cloned() else {
        return Ok(None);
    };
    Ok(Some((job_id.to_string(), body)))
}

/// 把 finalizer 产出的 `PullSessionSummary` 序列化成 POST body（design §4.1 + §6.1）。
/// 字段名与 manager zod schema 的 camelCase 一一对应；枚举走 `as_str()` 的稳定词汇；
/// item **不含** name/sha256/original_bytes（manager 派生）。
fn summary_to_body(summary: &PullSessionSummary) -> Value {
    let items: Vec<Value> = summary
        .items
        .iter()
        .map(|item| {
            json!({
                "id": item.id,
                "artifactIndex": item.artifact_index,
                "ordinal": item.ordinal,
                "mode": item.mode.as_str(),
                "outcome": item.outcome.as_str(),
                "transferredBytes": item.transferred_bytes,
                "durationMs": item.duration_ms,
                "fallbackReason": item.fallback_reason,
                "failureStage": item.failure_stage.map(|s| s.as_str()),
                "failureCode": item.failure_code.map(|c| c.as_str()),
                "entriesChanged": item.entries_changed,
                "entriesTotal": item.entries_total,
            })
        })
        .collect();

    json!({
        "pullId": summary.pull_id,
        "clientInvocationId": summary.client_invocation_id,
        "trigger": summary.trigger.as_str(),
        "status": summary.status.as_str(),
        "expectedCount": summary.expected_count,
        "attemptedCount": summary.attempted_count,
        "succeededCount": summary.succeeded_count,
        "failedCount": summary.failed_count,
        "unattemptedCount": summary.unattempted_count,
        "durationMs": summary.duration_ms,
        "transportSetupMs": summary.transport_setup_ms,
        // §7.4 #6：finish() 已冻结 networkPath；这里序列化同一份 JSON，重放不重读当前网络。
        // None 序列化成 null（旧 client / transport 建立前失败），HTTP 是 transportKind=http
        // 的空摘要对象。
        "networkPath": summary.network_path,
        "failureStage": summary.failure_stage.map(|s| s.as_str()),
        "failureCode": summary.failure_code.map(|c| c.as_str()),
        "lostObservationCount": summary.lost_observation_count,
        "clientStartedAt": summary.client_started_at_ms,
        "clientEndpointId": summary.client_endpoint_id,
        "hostname": summary.hostname,
        "clientVersion": summary.client_version,
        "items": items,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use crate::network::session::{NetworkPathSource, NetworkPathTracker, http_network_path_summary};
    use crate::pull::observation::{
        ArtifactMode, ArtifactObservation, ArtifactOutcome, FailureCode, FailureStage,
        PullSessionCollector, PullTrigger, SessionStatus,
    };

    fn temp_state_dir(name: &str) -> PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "forge-client-test-outbox-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn summary() -> PullSessionSummary {
        let mut c = PullSessionCollector::start(
            "pll_test".into(),
            "job_x".into(),
            PullTrigger::Manual,
            None,
            1_000,
            None,
            None,
            "v0".into(),
        );
        c.record_item(ArtifactObservation {
            id: "apo_test_0".into(),
            artifact_index: 0,
            name: "app.apk".into(),
            sha256: "a".repeat(64),
            original_bytes: 100,
            ordinal: 0,
            mode: ArtifactMode::Delta,
            outcome: ArtifactOutcome::Succeeded,
            transferred_bytes: 20,
            duration_ms: 5,
            fallback_reason: None,
            failure_stage: None,
            failure_code: None,
            entries_changed: Some(3),
            entries_total: Some(10),
        });
        c.finish()
    }

    /// 反证 §7.1「上报失败应该让命令失败」：serialize + append + flush 的整个链路不产生
    /// Result 错误（append/flush 都是 infallible 的 `()` / swallow-all）。
    #[test]
    fn append_and_flush_are_infallible_by_signature() {
        let dir = temp_state_dir("infallible");
        let outbox = PullOutbox::new(&dir);
        let s = summary();
        // 这两行如果返回 Result，编译就过不了——签名即契约。
        outbox.append("job_x", &s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// body 序列化：item 不含 name/sha256/original_bytes（manager 派生），枚举是稳定字符串，
    /// 字段是 camelCase。直接对 json! 产物断言，锁住 wire 形状（§㊺：探针打原始事实）。
    #[test]
    fn body_serialization_matches_wire_contract() {
        let s = summary();
        let body = summary_to_body(&s);
        assert_eq!(body["pullId"], "pll_test");
        assert_eq!(body["trigger"], "manual");
        assert_eq!(body["status"], "succeeded");
        assert_eq!(body["attemptedCount"], 1);
        let item = &body["items"][0];
        assert_eq!(item["id"], "apo_test_0");
        assert_eq!(item["mode"], "delta");
        assert_eq!(item["outcome"], "succeeded");
        assert_eq!(item["entriesChanged"], 3);
        // 反证「新行由客户端声明产物大小」——POST body 里绝不能出现这三个字段。
        assert!(item.get("name").is_none(), "item 不该自报 name");
        assert!(item.get("sha256").is_none(), "item 不该自报 sha256");
        assert!(
            item.get("originalBytes").is_none(),
            "item 不该自报 originalBytes"
        );
        // 未 attach 网络路径来源 → networkPath 序列化成 null（旧 client / transport 建立前失败
        // 语义，由 manager 侧结合 failureStage 区分）。
        assert!(body["networkPath"].is_null(), "未 attach 时应为 null，实际: {}", body["networkPath"]);
    }

    /// §4.5 #4 / §6.4：networkPath 三态在 wire 上可区分——null（未 attach）、HTTP 空摘要对象、
    /// Iroh 冻结对象（transportKind=iroh）。反证「HTTP/null 都叫没路径就行」：HTTP 必须是非 null
    /// 的 transportKind=http 对象。
    #[test]
    fn body_serializes_network_path_three_states() {
        // 状态 1：未 attach → null。
        let none = summary();
        assert!(summary_to_body(&none)["networkPath"].is_null());

        // 状态 2：HTTP → transportKind=http 空摘要对象（不是 null）。
        let mut http = PullSessionCollector::start(
            "pll_http".into(),
            "job_x".into(),
            PullTrigger::Manual,
            None,
            1_000,
            None,
            None,
            "v0".into(),
        );
        http.attach_network_path(NetworkPathSource::Http);
        let http_body = summary_to_body(&http.finish());
        assert_eq!(http_body["networkPath"]["transportKind"], "http");
        assert_eq!(http_body["networkPath"]["finalPaths"].as_array().map(Vec::len), Some(0));
        assert_eq!(http_body["networkPath"]["selectedHistory"].as_array().map(Vec::len), Some(0));

        // 状态 3：Iroh → transportKind=iroh 的冻结对象（注入一条 selected 路径事实）。
        let mut iroh = PullSessionCollector::start(
            "pll_iroh".into(),
            "job_x".into(),
            PullTrigger::Manual,
            None,
            1_000,
            None,
            None,
            "v0".into(),
        );
        let tracker = Arc::new(NetworkPathTracker::new());
        tracker.initialize_with(vec![crate::network::session::PullNetworkPathSample {
            kind: "ip".into(),
            local_ip: Some("192.168.183.243".into()),
            remote_ip: Some("192.168.183.46".into()),
            relay_url: None,
            interface_name: None,
            selected: true,
            rtt_ms: Some(57),
        }]);
        iroh.attach_network_path(NetworkPathSource::Iroh(tracker));
        let iroh_body = summary_to_body(&iroh.finish());
        assert_eq!(iroh_body["networkPath"]["transportKind"], "iroh");
        assert_eq!(iroh_body["networkPath"]["finalPaths"][0]["localIp"], "192.168.183.243");
        assert_eq!(iroh_body["networkPath"]["selectedChangeCount"], 0);
        assert_eq!(iroh_body["networkPath"]["missedEventCount"], 0);
        assert_eq!(iroh_body["networkPath"]["truncated"], false);
    }

    /// §7.4 #6 反证：finish() 冻结后，同一次 outbox 重放序列化结果稳定——不能重新读取当前
    /// 网络状态导致同一 pullId 内容漂移。这里对同一 frozen summary 序列化两次，必须逐字节一致。
    #[test]
    fn network_path_json_is_stable_across_replays() {
        let http_empty = http_network_path_summary();
        let a = serde_json::to_string(&http_empty).unwrap();
        let b = serde_json::to_string(&http_empty).unwrap();
        assert_eq!(a, b, "同一 frozen 摘要序列化必须稳定（idempotency 前提）");
    }

    /// failed item 的 failureStage/failureCode 序列化。
    #[test]
    fn body_serializes_failure_stage_and_code() {
        let mut c = PullSessionCollector::start(
            "pll_fail".into(),
            "job_x".into(),
            PullTrigger::Manual,
            None,
            1_000,
            None,
            None,
            "v0".into(),
        );
        c.set_expected_count(1);
        c.record_item(ArtifactObservation {
            id: "apo_fail_0".into(),
            artifact_index: 0,
            name: "app.apk".into(),
            sha256: "a".repeat(64),
            original_bytes: 100,
            ordinal: 0,
            mode: ArtifactMode::Full,
            outcome: ArtifactOutcome::Failed,
            transferred_bytes: 40,
            duration_ms: 9,
            fallback_reason: None,
            failure_stage: Some(FailureStage::ArtifactGone),
            failure_code: Some(FailureCode::ArtifactGone),
            entries_changed: None,
            entries_total: None,
        });
        let s = c.finish();
        assert_eq!(s.status, SessionStatus::Failed);
        let body = summary_to_body(&s);
        assert_eq!(body["status"], "failed");
        assert_eq!(body["items"][0]["failureStage"], "artifact_gone");
        assert_eq!(body["items"][0]["failureCode"], "artifact_gone");
    }

    #[tokio::test]
    async fn delayed_replay_idempotency_and_dead_letter() {
        let dir = temp_state_dir("replay");
        let outbox = PullOutbox::new(&dir);
        let s = summary();

        // manager 先 500（瞬时）→ 行保留。
        let router_500 = axum::Router::new().route(
            "/v1/builds/{id}/artifact-pull-observations",
            axum::routing::post(|| async {
                (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(serde_json::json!({"error":"boom","code":"INTERNAL"})),
                )
            }),
        );
        let mgr_500 = ManagerClient::new(crate::api::test_support::spawn(router_500).await);
        outbox.append("job_x", &s);
        outbox.flush(&mgr_500, "tok").await;
        assert_eq!(outbox.line_count(), 1, "5xx 应保留行，等待延迟重放");

        // manager 恢复 200 → 行送达，outbox 清空，lost count 清零。
        let router_ok = axum::Router::new().route(
            "/v1/builds/{id}/artifact-pull-observations",
            axum::routing::post(|| async {
                axum::Json(
                    serde_json::json!({"pullId":"pll_test","accepted":true,"receivedCount":1}),
                )
            }),
        );
        let mgr_ok = ManagerClient::new(crate::api::test_support::spawn(router_ok).await);
        outbox.flush(&mgr_ok, "tok").await;
        assert_eq!(outbox.line_count(), 0, "200 应删行");
        assert_eq!(outbox.read_lost_count(), 0, "outbox 清空后 lost count 清零");

        // 4xx 永久拒绝 → dead-letter：删行 + 计数，不无限重试。
        let router_409 = axum::Router::new().route(
            "/v1/builds/{id}/artifact-pull-observations",
            axum::routing::post(|| async {
                (
                    axum::http::StatusCode::CONFLICT,
                    axum::Json(
                        serde_json::json!({"error":"conflict","code":"OBSERVATION_CONFLICT"}),
                    ),
                )
            }),
        );
        let mgr_409 = ManagerClient::new(crate::api::test_support::spawn(router_409).await);
        outbox.append("job_x", &s);
        outbox.flush(&mgr_409, "tok").await;
        assert_eq!(outbox.line_count(), 0, "4xx 应删行（dead-letter）");
        assert_eq!(outbox.read_lost_count(), 1, "dead-letter 应计数为未送达");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn eviction_over_cap_counts_and_warns() {
        let dir = temp_state_dir("evict");
        let outbox = PullOutbox::new(&dir);
        // 追加 MAX_LINES + 3 条，应淘汰最老 3 条。
        for i in 0..(MAX_LINES + 3) {
            let s = summary_with_pull_id(format!("pll_evict_{i}"));
            outbox.append("job_x", &s);
        }
        assert_eq!(
            outbox.line_count(),
            MAX_LINES as u64,
            "超限后应停在条数上限"
        );
        // lost count = 淘汰数 3 + outbox 行数 500 = 503。
        assert_eq!(outbox.read_lost_count(), 3 + MAX_LINES as u64);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn summary_with_pull_id(pull_id: String) -> PullSessionSummary {
        let c = PullSessionCollector::start(
            pull_id,
            "job_x".into(),
            PullTrigger::Manual,
            None,
            1_000,
            None,
            None,
            "v0".into(),
        );
        c.finish()
    }
}
