//! Web 构建日志按需浏览：`GET /v1/jobs/:id/log-view`。
//!
//! 这是新版本化能力，故意不改变旧 `/logs`、CLI raw/tail 与 Iroh JobLogs 的事件语义。
//! 历史使用 generation + byte cursor，实时使用 generation + seq；follow 建连时先注册
//! receiver 并固定已提交水位，再读 snapshot，避免订阅窗口漏行。
//!
//! # 一次建连的"一致性握手"（三类游标语义，与 manager `ca3489b8` 的合同逐条对齐）
//!
//! **可回放水位**是 `committed_live_seq`：到这一行为止既在文件里、也在 receiver 里。
//! 写入水位 `live_seq` 含"已 broadcast 但没落盘"的行，那些行**无法**用 `Last-Event-ID` 补齐。
//! 下面三类**不能一刀切**：
//!
//! | 发布点 | 用什么 | 为什么 |
//! |---|---|---|
//! | `meta.live` / `snapshot.lastSeq+liveCursor` | `committed_live_seq` | 客户端据此续传，必须是可回放的 |
//! | `reset`（`generation_changed` / `history_unavailable`）与它的 `done` | `committed_live_seq` | 旧游标已失效，重新取历史；发布的仍应是可回放位置 |
//! | `reset`（`file_replaced`）与它的 `done` | **新代际合成水位**的 committed（当前 0 ⇒ `null` 游标） | 文件被外部改写：旧水位在新文件里没有意义，语义是"丢弃旧游标、按本事件重新取" |
//! | `done`（`eof`，`follow=0`） | `committed_live_seq` | 一次取完 |
//! | `done`（`terminal`，follow 流结束） | `state.last_seq`＝**已确认进度** | 前面出现过 `gap` 时它已推进到 `toSeq`（那段是"已明确声明丢失"的范围）⇒ **可以合法地大于 committed**；压成 committed 会丢掉已声明的进度 |
//! | `gap` | 自己的 `toSeq` | 显式声明"这段不可回放"之后，客户端可以把已知丢失之后的 `toSeq` 当续传位置 |
//! | `Last-Event-ID` 的合法上界 | `live_seq`（**写入**水位） | `[committed, live]` 那段是合法续传位置（已被 `gap(not_persisted)` 明确告知），用 committed 当上界会把合法续传判成 400 |
//! | 超上界且 **live 水位未知**（只剩 sidecar） | 不 400，发 `reset(cursor_expired)` + `done` | 重建水位恒为 0，那不是「没写过行」而是「这个读者没有 live 那一半信息」；此时 `s > 0` 是本机续传的常态（EventSource 每次重连都自动带 last event id），判 400 会把合法续传打掉。水位**已知**时超上界仍是 400 |
//!
//! 另外两条不变量：
//! * **代际**——同一个流里 meta/snapshot/batch/reset 必须一致；代际变了就发 `reset`。
//! * **文件身份**（identity/length/mtime）——writer 落盘的 token 与磁盘当前状态**同代**时，
//!   两者对不上才说明日志被外部改写（`file_replaced`）。这一步必须建立在 `snapshot_barrier`
//!   的屏障之上、且边界取 writer 权威计数，否则正常的 append 会被读成外部改写或**静默丢行**。

use std::convert::Infallible;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use futures_util::stream::{self, Stream, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::exec::log_reader::{HistoryCursor, HistoryPage, PageLimits, ReadStats};
use crate::exec::logs::{LogBroadcastRegistry, LogLine, LogWatermark, MtimeToken, WatermarkView};
use crate::services::error::ServiceError;

use super::AppState;
use super::jobs::JobSecretHeader;

const PROTOCOL_VERSION: u64 = 1;
const MAX_LINES: usize = 1_000;
const MAX_BYTES: usize = 512 * 1024;
const MAX_BATCH_LINES: usize = 256;
const MAX_BATCH_BYTES: usize = 64 * 1024;
const MAX_SNAPSHOT_FRAME_BYTES: usize = 4 * 1024 * 1024;
const MAX_BATCH_FRAME_BYTES: usize = 512 * 1024;
const MAX_CURSOR_BYTES: usize = 4_096;
/// 建连屏障的重试上限。writer 连续刷屏时可能每一轮都不稳；上限到点后按"不稳"处理
/// （`SnapshotBarrier::stable = false`），而不是把没验证过的差异当成外部改写。
const SNAPSHOT_BARRIER_ATTEMPTS: usize = 4;
static NEXT_CORRELATION_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Deserialize, Default)]
pub(crate) struct LogViewQuery {
    #[serde(default)]
    follow: Option<String>,
    #[serde(default)]
    before: Option<String>,
    #[serde(rename = "limitLines", default)]
    limit_lines: Option<usize>,
    #[serde(rename = "maxBytes", default)]
    max_bytes: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize)]
struct HistoryCursorPayload {
    j: String,
    g: u64,
    o: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct LiveCursorPayload {
    j: String,
    g: u64,
    s: u64,
}

fn encode_cursor(prefix: char, value: impl Serialize) -> String {
    let bytes = serde_json::to_vec(&value).expect("日志 cursor payload 必须可序列化");
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    format!("{prefix}{encoded}")
}

fn decode_cursor<T: for<'de> Deserialize<'de>>(cursor: &str, prefix: char) -> Result<T, String> {
    if cursor.len() > MAX_CURSOR_BYTES || !cursor.starts_with(prefix) {
        return Err("日志 cursor 格式非法".to_string());
    }
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(&cursor[prefix.len_utf8()..])
        .map_err(|_| "日志 cursor base64 非法".to_string())?;
    serde_json::from_slice(&bytes).map_err(|_| "日志 cursor payload 非法".to_string())
}

fn generation_text(generation: u64) -> String {
    generation.to_string()
}

fn history_cursor(job_id: &str, generation: u64, offset: u64) -> String {
    encode_cursor(
        'h',
        HistoryCursorPayload {
            j: job_id.to_string(),
            g: generation,
            o: offset,
        },
    )
}

fn live_cursor(job_id: &str, generation: u64, seq: u64) -> Option<String> {
    if seq == 0 {
        None
    } else {
        Some(encode_cursor(
            'l',
            LiveCursorPayload {
                j: job_id.to_string(),
                g: generation,
                s: seq,
            },
        ))
    }
}

fn error_response(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        axum::Json(serde_json::json!({"code": code, "message": message})),
    )
        .into_response()
}

fn sse_event(name: &'static str, data: serde_json::Value, id: Option<String>) -> Event {
    let mut event = Event::default().event(name).data(data.to_string());
    if let Some(id) = id {
        event = event.id(id);
    }
    event
}

/// `done` 事件。`cursor_seq` 是**中性名**，不是 `live_seq`：
///
/// `done` 按 `reason` 分三类，游标来源不同（manager `ca3489b8` 的三类合同，这里逐条对齐）：
/// * `reset`（`generation_changed` / `history_unavailable` / `cursor_expired`）⇒ **可回放水位**
///   `committed_live_seq`；
///   例外是 `file_replaced`：文件被外部改写 ⇒ 旧水位在新文件里没有意义，用**新代际合成水位**的
///   committed 值（当前实现为 0／`null` 游标），语义是"丢弃旧游标、按本事件重新取"。
/// * `eof`（`follow=0` 一次取完）⇒ `committed_live_seq`。
/// * `terminal`（follow 流结束）⇒ `state.last_seq`＝**流已确认的进度**：前面出现过 `gap` 时
///   它已经被推进到 `toSeq`（那段是"已明确声明丢失"的范围），所以它可以合法地大于
///   `committed_live_seq`。**把它压成 committed 会丢掉已声明的进度。**
///
/// 用中性命名的理由：这个位置很容易被顺手传成"当前写入水位"，而那正是要避免的那一类错
/// （见文件头"一致性握手"第一节）。
fn done_event(job_id: &str, generation: u64, reason: &'static str, cursor_seq: u64) -> Event {
    sse_event(
        "done",
        serde_json::json!({
            "jobId": job_id,
            "generation": generation_text(generation),
            "reason": reason,
            "liveCursor": live_cursor(job_id, generation, cursor_seq),
        }),
        live_cursor(job_id, generation, cursor_seq),
    )
}

fn truncate_utf8(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_string(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_string(), true)
}

fn line_body_bytes(lines: &[serde_json::Value]) -> usize {
    lines
        .iter()
        .filter_map(|line| line.get("text").and_then(serde_json::Value::as_str))
        .map(str::len)
        .sum()
}

/// JSON/SSE framing has its own budget. If escaping NUL/control characters expands a valid
/// UTF-8正文 beyond that budget, shrink displayed fragments at UTF-8 boundaries and mark omitted;
/// never emit an oversized frame and never drop the cursor-bearing record silently.
fn shrink_lines_to_frame<F>(lines: &mut [serde_json::Value], max_frame_bytes: usize, build: F) -> usize
where
    F: Fn(&[serde_json::Value]) -> serde_json::Value,
{
    loop {
        let payload = build(lines);
        let frame_bytes = serde_json::to_vec(&payload).map_or(usize::MAX, |bytes| bytes.len().saturating_add(128));
        if frame_bytes <= max_frame_bytes {
            return line_body_bytes(lines);
        }
        let Some((index, current_len)) = lines
            .iter()
            .enumerate()
            .filter_map(|(index, line)| line.get("text").and_then(serde_json::Value::as_str).map(|text| (index, text.len())))
            .max_by_key(|(_, length)| *length)
        else {
            return line_body_bytes(lines);
        };
        if current_len == 0 {
            return line_body_bytes(lines);
        }
        let current = lines[index]["text"].as_str().unwrap_or_default().to_string();
        let mut end = current_len / 2;
        while end > 0 && !current.is_char_boundary(end) {
            end -= 1;
        }
        lines[index]["text"] = serde_json::Value::String(current[..end].to_string());
        lines[index]["omitted"] = serde_json::Value::Bool(true);
    }
}

fn snapshot_event(
    job_id: &str,
    page: &HistoryPage,
    watermark: LogWatermark,
    follow: bool,
) -> (Event, usize, usize) {
    let mut lines = page
        .records
        .iter()
        .map(|record| {
            serde_json::json!({
                "key": format!("{}:{}:{}", page.generation, record.start_offset, record.end_offset),
                "text": record.text,
                "omitted": record.truncated_prefix,
            })
        })
        .collect::<Vec<_>>();
    let before = page
        .before
        .map(|cursor| history_cursor(job_id, cursor.generation, cursor.byte_offset));
    let live = if follow { live_cursor(job_id, page.generation, watermark.committed_live_seq) } else { None };
    let body_bytes = shrink_lines_to_frame(&mut lines, MAX_SNAPSHOT_FRAME_BYTES, |values| {
        serde_json::json!({
            "jobId": job_id,
            "generation": generation_text(page.generation),
            "lines": values,
            "beforeCursor": before,
            "hasMoreBefore": page.has_more_before,
            "lastSeq": watermark.committed_live_seq,
            "liveCursor": live,
        })
    });
    let line_count = lines.len();
    let event = sse_event(
        "snapshot",
        serde_json::json!({
            "jobId": job_id,
            "generation": generation_text(page.generation),
            "lines": lines,
            "beforeCursor": before,
            "hasMoreBefore": page.has_more_before,
            "lastSeq": watermark.committed_live_seq,
            "liveCursor": live,
        }),
        live.clone(),
    );
    (event, body_bytes, line_count)
}

/// follow/非 follow 的第一帧：代际、历史水位、以及**可回放**的实时水位。
///
/// 🔴 `live.lastSeq`/`live.cursor` 与 `snapshot.lastSeq`/`liveCursor` 必须是**同一个数**
/// （`committed_live_seq`），也就是 live 流的续传起点。此前 meta 用的是写入水位 `live_seq`
/// （含已 broadcast、未落盘的行），与 snapshot 报的值不同——同一个字段名在两个事件里指两种
/// 东西，客户端只要按其中任一解读就会错位；而 `live_seq` 那些行**无法**用 `Last-Event-ID`
/// 补齐（它们不在文件里），把它当游标发布等于让客户端以为自己拿到了它没有的东西。
/// 未落盘的行仍然会被送达，只是以 `gap(not_persisted)` 的形式明确"这段不可回放"。
fn meta_event(job_id: &str, page: &HistoryPage, watermark: LogWatermark) -> Event {
    sse_event(
        "meta",
        serde_json::json!({
            "jobId": job_id,
            "protocolVersion": PROTOCOL_VERSION,
            "generation": generation_text(page.generation),
            "history": {
                "beforeCursor": page.before.map(|cursor| history_cursor(job_id, cursor.generation, cursor.byte_offset)),
                "hasMore": page.has_more_before,
            },
            "live": {
                "lastSeq": watermark.committed_live_seq,
                "cursor": live_cursor(job_id, page.generation, watermark.committed_live_seq),
            },
            "retention": {"available": true, "truncated": watermark.truncated},
        }),
        None,
    )
}

fn diagnostic(
    request_id: &str,
    job_id: &str,
    mode: &'static str,
    stats: ReadStats,
    returned_lines: usize,
    output_body_bytes: usize,
    result: &'static str,
) {
    tracing::debug!(
        target: "forge_runner::log_view",
        event = "log_view_read_stats",
        correlation = request_id,
        request_id,
        job_id,
        mode,
        read_bytes = stats.bytes_read,
        read_calls = stats.read_calls,
        returned_lines,
        output_body_bytes,
        outcome = result,
        "log_view_read_stats"
    );
}

struct LiveGuard {
    request_id: String,
    job_id: String,
    read_stats: ReadStats,
    returned_lines: usize,
    output_body_bytes: usize,
    finished: bool,
}

impl Drop for LiveGuard {
    fn drop(&mut self) {
        if !self.finished {
            diagnostic(
                &self.request_id,
                &self.job_id,
                "follow",
                self.read_stats,
                self.returned_lines,
                self.output_body_bytes,
                "canceled",
            );
        }
    }
}

struct LiveState {
    job_id: String,
    generation: u64,
    receiver: Option<broadcast::Receiver<LogLine>>,
    registry: Arc<crate::exec::logs::LogBroadcastRegistry>,
    last_seq: u64,
    pending: Option<LogLine>,
    guard: LiveGuard,
}

fn live_stream(state: LiveState) -> impl Stream<Item = Result<Event, Infallible>> {
    stream::unfold(Some(state), |state| async move {
        let mut state = state?;
        let Some(mut receiver) = state.receiver.take() else {
            diagnostic(
                &state.guard.request_id,
                &state.guard.job_id,
                "follow",
                state.guard.read_stats,
                state.guard.returned_lines,
                state.guard.output_body_bytes,
                "completed",
            );
            state.guard.finished = true;
            return Some((
                Ok::<Event, Infallible>(done_event(
                    &state.job_id,
                    state.generation,
                    "terminal",
                    state.last_seq,
                )),
                None,
            ));
        };

        let mut lines = Vec::new();
        let mut body_bytes = 0_usize;
        loop {
            let line = if let Some(line) = state.pending.take() {
                line
            } else {
                match receiver.recv().await {
                    Ok(line) => line,
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        let from_seq = state.last_seq.saturating_add(1);
                        let to_seq = state.last_seq.saturating_add(skipped);
                        state.last_seq = to_seq;
                        let event = sse_event(
                            "gap",
                            serde_json::json!({
                                "jobId": state.job_id,
                                "generation": generation_text(state.generation),
                                "fromSeq": from_seq,
                                "toSeq": to_seq,
                                "reason": "broadcast_lag",
                            }),
                            live_cursor(&state.job_id, state.generation, to_seq),
                        );
                        state.receiver = Some(receiver);
                        return Some((Ok(event), Some(state)));
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        if !lines.is_empty() {
                            let first = lines.first().map(|item: &serde_json::Value| item["seq"].as_u64().unwrap()).unwrap();
                            let last = lines.last().map(|item: &serde_json::Value| item["seq"].as_u64().unwrap()).unwrap();
                            let cursor = live_cursor(&state.job_id, state.generation, last).unwrap();
                            body_bytes = shrink_lines_to_frame(&mut lines, MAX_BATCH_FRAME_BYTES, |values| {
                                serde_json::json!({"jobId": state.job_id, "generation": generation_text(state.generation), "fromSeq": first, "toSeq": last, "lines": values, "cursor": cursor})
                            });
                            state.guard.output_body_bytes = state.guard.output_body_bytes.saturating_add(body_bytes);
                            state.guard.returned_lines = state.guard.returned_lines.saturating_add(lines.len());
                            state.last_seq = last;
                            state.receiver = Some(receiver);
                            let event = sse_event(
                                "batch",
                                serde_json::json!({"jobId": state.job_id, "generation": generation_text(state.generation), "fromSeq": first, "toSeq": last, "lines": lines, "cursor": cursor}),
                                Some(cursor),
                            );
                            return Some((Ok(event), Some(state)));
                        }
                        diagnostic(
                            &state.guard.request_id,
                            &state.guard.job_id,
                            "follow",
                            state.guard.read_stats,
                            state.guard.returned_lines,
                            state.guard.output_body_bytes,
                            "completed",
                        );
                        state.guard.finished = true;
                        return Some((
                            Ok::<Event, Infallible>(done_event(
                                &state.job_id,
                                state.generation,
                                "terminal",
                                state.last_seq,
                            )),
                            None,
                        ));
                    }
                }
            };

            if line.seq <= state.last_seq {
                continue;
            }
            if line.seq > state.last_seq.saturating_add(1) {
                state.pending = Some(line);
                let from_seq = state.last_seq.saturating_add(1);
                let to_seq = state
                    .pending
                    .as_ref()
                    .map(|item| item.seq - 1)
                    .unwrap_or(from_seq);
                state.last_seq = to_seq;
                let event = sse_event(
                    "gap",
                    serde_json::json!({
                        "jobId": state.job_id,
                        "generation": generation_text(state.generation),
                        "fromSeq": from_seq,
                        "toSeq": to_seq,
                        "reason": "reconnect",
                    }),
                    live_cursor(&state.job_id, state.generation, to_seq),
                );
                state.receiver = Some(receiver);
                return Some((Ok(event), Some(state)));
            }

            let persisted = state
                .registry
                .watermark(&state.job_id)
                .map(|watermark| line.seq <= watermark.committed_live_seq)
                .unwrap_or(false);
            if !persisted {
                state.last_seq = line.seq;
                let event = sse_event(
                    "gap",
                    serde_json::json!({
                        "jobId": state.job_id,
                        "generation": generation_text(state.generation),
                        "fromSeq": line.seq,
                        "toSeq": line.seq,
                        "reason": "not_persisted",
                    }),
                    live_cursor(&state.job_id, state.generation, line.seq),
                );
                state.receiver = Some(receiver);
                return Some((Ok(event), Some(state)));
            }

            let (text, omitted) = truncate_utf8(&line.line, MAX_BATCH_BYTES);
            let line_bytes = text.len();
            if !lines.is_empty()
                && (lines.len() >= MAX_BATCH_LINES || body_bytes + line_bytes > MAX_BATCH_BYTES)
            {
                state.pending = Some(line);
                let first = lines
                    .first()
                    .map(|item: &serde_json::Value| item["seq"].as_u64().unwrap())
                    .unwrap();
                let last = lines
                    .last()
                    .map(|item: &serde_json::Value| item["seq"].as_u64().unwrap())
                    .unwrap();
                let cursor = live_cursor(&state.job_id, state.generation, last).unwrap();
                body_bytes = shrink_lines_to_frame(&mut lines, MAX_BATCH_FRAME_BYTES, |values| {
                    serde_json::json!({"jobId": state.job_id, "generation": generation_text(state.generation), "fromSeq": first, "toSeq": last, "lines": values, "cursor": cursor})
                });
                state.guard.output_body_bytes = state.guard.output_body_bytes.saturating_add(body_bytes);
                state.guard.returned_lines = state.guard.returned_lines.saturating_add(lines.len());
                let event = sse_event(
                    "batch",
                    serde_json::json!({"jobId": state.job_id, "generation": generation_text(state.generation), "fromSeq": first, "toSeq": last, "lines": lines, "cursor": cursor}),
                    Some(cursor),
                );
                state.last_seq = last;
                state.receiver = Some(receiver);
                return Some((Ok(event), Some(state)));
            }
            lines.push(serde_json::json!({"key": format!("{}:live:{}", state.generation, line.seq), "text": text, "omitted": omitted, "seq": line.seq}));
            body_bytes += line_bytes;
            state.last_seq = line.seq;
            if lines.len() >= MAX_BATCH_LINES || body_bytes >= MAX_BATCH_BYTES {
                let first = lines
                    .first()
                    .map(|item: &serde_json::Value| item["seq"].as_u64().unwrap())
                    .unwrap();
                let last = lines
                    .last()
                    .map(|item: &serde_json::Value| item["seq"].as_u64().unwrap())
                    .unwrap();
                let cursor = live_cursor(&state.job_id, state.generation, last).unwrap();
                body_bytes = shrink_lines_to_frame(&mut lines, MAX_BATCH_FRAME_BYTES, |values| {
                    serde_json::json!({"jobId": state.job_id, "generation": generation_text(state.generation), "fromSeq": first, "toSeq": last, "lines": values, "cursor": cursor})
                });
                state.guard.output_body_bytes = state.guard.output_body_bytes.saturating_add(body_bytes);
                state.guard.returned_lines = state.guard.returned_lines.saturating_add(lines.len());
                let event = sse_event(
                    "batch",
                    serde_json::json!({"jobId": state.job_id, "generation": generation_text(state.generation), "fromSeq": first, "toSeq": last, "lines": lines, "cursor": cursor}),
                    Some(cursor),
                );
                state.receiver = Some(receiver);
                return Some((Ok(event), Some(state)));
            }
        }
    })
}

/// 外部改写判定：这份日志是不是被 writer 之外的什么东西换掉了。
///
/// 抽成纯函数是为了让这条判定的**两个先决条件**能被单独钉住（见 `tests::external_rewrite_requires_stable_signal_and_inactive_writer`）：
///
/// * `writer_active` —— writer 还在写的时候文件本来就该在变，任何差异都不是"外部"改的；
/// * `stable` —— 屏障没能证明"文件信号与水位同代"时，两者之间的差异有两种互斥解释
///   （外部改写 / writer 刚 append），没有资格下这个结论。
///
/// 🔴 这两条不是"额外的保险"：**没有它们，每一次普通的 append 都可能被判成外部改写**，
/// 客户端收到假的 `reset(file_replaced)`、磁盘代际被凭空推进。这就是"构建刚结束时打开日志
/// 随机 reset"的根因。
fn is_external_rewrite(
    watermark: Option<LogWatermark>,
    signal: FileSignal,
    writer_active: bool,
    stable: bool,
) -> bool {
    if !stable || writer_active {
        return false;
    }
    watermark.is_some_and(|value| {
        value.committed_bytes != signal.len
            || value.file_identity != signal.identity
            // mtime 那一项走类型化的**对称**判定（两侧都必须是"已验证"才比较）：
            // 只比 `!=` 会把"这一侧未知"读成"时间戳不同"，凭空报一次外部改写。
            || value.modified_ns.differs_from(MtimeToken::from_nanos(signal.modified_ns))
    })
}

/// 文件侧信号：长度 + inode identity + mtime，三者一起才描述"同一个文件状态"。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileSignal {
    len: u64,
    identity: u64,
    modified_ns: u64,
}

async fn read_file_signal(path: &std::path::Path) -> std::io::Result<FileSignal> {
    let metadata = tokio::fs::metadata(path).await?;
    Ok(FileSignal {
        len: metadata.len(),
        identity: crate::exec::log_reader::file_identity(&metadata),
        modified_ns: crate::exec::logs::file_modified_ns(&metadata),
    })
}

/// 一次建连握手的产物：订阅点、writer 水位、文件信号。
struct SnapshotBarrier {
    /// follow 时的 live receiver；订阅点不晚于 `view` 的读取点（见 `snapshot_barrier`）。
    receiver: Option<broadcast::Receiver<LogLine>>,
    /// 屏障结束时读到的 writer 视角（水位 + writer 是否在册）。
    view: WatermarkView,
    /// 与 `view` 同代的文件信号。`stable = false` 时它可能来自另一个时刻，**不得**用来判外部改写。
    signal: FileSignal,
    /// 屏障有没有证明 `signal` 与 `view` 同代。
    stable: bool,
}

/// follow/终态建连的 **handler-internal barrier**：把「receiver 订阅点」「writer 水位」
/// 「文件 metadata」读成同一代。契约是两条：
///
/// 1. `receiver` 的订阅点不晚于 `view` —— writer 在 `view` 之后广播的每一行都还在 receiver 里，
///    所以"快照读文件 + receiver 读实时"两条路合起来不漏行；
/// 2. `signal` 与 `view` 描述同一时刻 —— 两者之间没有**未被观察到**的写入。
///
/// 为什么必须是屏障，而不是"先订阅、再各读各的"：`metadata()` 是异步的，writer 可以在它前后
/// 任意推进，于是"水位与文件对不上"有两种互斥的解释——
///   ① 文件被外部改写（该 `bump_generation`、该给客户端 `reset`）；
///   ② writer 就在我读 metadata 之后 append（什么都不该做）。
/// **单次比较分不开这两者**，而分错的代价是把一次普通 append 读成文件替换：客户端丢位置、
/// 磁盘代际被凭空推进。这个缺陷在真机上表现为"构建刚结束时打开日志会随机 reset"。
///
/// 实现是 seqlock：writer 每次 `append`/`finalize`/`Drop` 都会推进水位（`committed_bytes` /
/// `committed_live_seq` / `live_seq` 至少一项变化，`finish()` 还会让 `writer_active` 翻转），
/// 所以「读水位 → 读文件信号 → 再读水位，两次相等」就能证明信号与水位同代。不等 ⇒ 重读，
/// 上限 `SNAPSHOT_BARRIER_ATTEMPTS` 次；耗尽时返回 `stable = false`，调用方据此**放弃**外部
/// 改写判定（宁可这一次不做 reset，也不发一个假的 reset）。
///
/// 注意第一轮只有**一次** `metadata()`（不重试时零额外开销），重试才多读一次文件。
async fn snapshot_barrier(
    registry: &LogBroadcastRegistry,
    job_id: &str,
    path: &std::path::Path,
    subscribe: bool,
) -> std::io::Result<SnapshotBarrier> {
    // ① 先订阅：writer 在这之后广播的行一定落进 receiver，不会同时漏于 snapshot 与 live 两侧。
    let (receiver, mut view) = if subscribe {
        match registry.subscribe_with_watermark(job_id) {
            Some((receiver, watermark)) => (
                Some(receiver),
                WatermarkView {
                    watermark: Some(watermark),
                    writer_active: true,
                },
            ),
            None => (None, registry.view(job_id)),
        }
    } else {
        (None, registry.view(job_id))
    };
    let mut signal = read_file_signal(path).await?;
    for _ in 0..SNAPSHOT_BARRIER_ATTEMPTS {
        barrier_seam_hold(job_id).await;
        let after = registry.view(job_id);
        if after == view {
            return Ok(SnapshotBarrier {
                receiver,
                view,
                signal,
                stable: true,
            });
        }
        view = after;
        signal = read_file_signal(path).await?;
    }
    Ok(SnapshotBarrier {
        receiver,
        view,
        signal,
        stable: false,
    })
}

/// 单测专用接缝：让 writer 的推进**确定性地**落在屏障窗口内（读完文件信号、还没读第二次
/// 水位）。没有它，这个窗口只能靠"猜时序"去撞，而撞不到与"缺陷不存在"在输出上完全同形。
#[cfg(test)]
async fn barrier_seam_hold(job_id: &str) {
    test_seam::hold(job_id).await;
}

#[cfg(not(test))]
async fn barrier_seam_hold(_job_id: &str) {}

#[cfg(test)]
mod test_seam {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex as StdMutex};
    use tokio::sync::Semaphore;

    /// 测试侧等"屏障确实停在窗口里"的上限。**必须有**：单槽实现（或任何把接缝弄丢的实现）
    /// 会让这个等待永远不返回，而"挂死"与"通过"在 CI 汇总里都不给红——挂死的测试等于没有测试。
    const WAIT_ENTERED_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

    /// 两段式闸门：屏障进入窗口时给 `entered` 放一个许可，测试放行时给 `release` 放一个。
    pub(super) struct BarrierSeam {
        job_id: String,
        entered: Semaphore,
        release: Semaphore,
    }

    impl BarrierSeam {
        pub(super) fn new(job_id: &str) -> Arc<Self> {
            Arc::new(Self {
                job_id: job_id.to_string(),
                entered: Semaphore::new(0),
                release: Semaphore::new(0),
            })
        }

        /// 测试侧：等到屏障确实停在了窗口里。超时**当场红**并把 job_id 打进消息——否则
        /// "接缝没生效"表现为整个测试二进制挂住，而挂住不会让任何断言变红。
        pub(super) async fn wait_entered(&self) {
            let permit = tokio::time::timeout(WAIT_ENTERED_TIMEOUT, self.entered.acquire())
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "等待 job {} 的屏障进入窗口超时（{}s）：接缝没被安装、被别的 install 顶掉、或屏障没走到那一步",
                        self.job_id,
                        WAIT_ENTERED_TIMEOUT.as_secs()
                    )
                })
                .expect("seam entered semaphore 不会关闭");
            // 许可本身没有载荷：拿到就说明屏障确实进了窗口，随即释放（`release` 那侧才是闸门）。
            drop(permit);
        }

        /// 测试侧：放行屏障继续读第二次水位。
        pub(super) fn release(&self) {
            self.release.add_permits(1);
        }
    }

    /// 接缝**按 job_id 绑定并存成一张表**：`cargo test` 里所有测试跑在同一个进程里，
    /// ① 用单一全局槽位会让后 `install` 的测试把先前的接缝顶掉，先 install 的那条测试就永远
    /// 等不到 `entered` ⇒ 整个测试二进制挂死（实测在并行跑时就这样挂住过一次）；
    /// ② 不绑定 job 时别的测试的请求会把接缝吃掉，两条接缝测试变成随机红/绿。
    ///
    /// 多槽 + 重复 install 当场失败（见 `install`），两者一起才让"两条接缝同时在册"这件事
    /// 有确定性证据：`two_jobs_can_hold_their_barrier_seams_at_the_same_time`。
    static SEAM: StdMutex<Option<HashMap<String, Arc<BarrierSeam>>>> = StdMutex::new(None);

    /// 安装接缝。**同一个 job_id 重复安装直接 panic**：那一定是测试写错了（一条测试装两次，
    /// 或两个测试共用了 job_id），而"后者静默顶掉前者"正是让先装的那条测试挂死的那个缺陷形态。
    pub(super) fn install(job_id: &str, seam: Arc<BarrierSeam>) {
        let mut guard = SEAM.lock().expect("seam lock poisoned");
        let installed = guard.get_or_insert_with(HashMap::new);
        assert!(
            installed.insert(job_id.to_string(), seam).is_none(),
            "job {job_id} 已经装过一条接缝：重复 install 会静默顶掉前一条，让它的测试挂死（见 SEAM 的文档）"
        );
    }

    pub(super) async fn hold(job_id: &str) {
        let seam = SEAM
            .lock()
            .expect("seam lock poisoned")
            .as_mut()
            .and_then(|installed| installed.remove(job_id));
        let Some(seam) = seam else {
            return;
        };
        seam.entered.add_permits(1);
        let _ = seam.release.acquire().await;
    }
}

#[cfg(test)]
use test_seam::BarrierSeam as TestBarrierSeam;

pub(crate) async fn get_log_view(
    Path(job_id): Path<String>,
    JobSecretHeader(secret): JobSecretHeader,
    Query(query): Query<LogViewQuery>,
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
) -> Result<Response, ServiceError> {
    if query.limit_lines.is_some_and(|value| value != MAX_LINES)
        || query.max_bytes.is_some_and(|value| value != MAX_BYTES)
    {
        return Ok(error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_QUERY",
            "log-view 预算必须使用 manager 固定值",
        ));
    }
    let follow = match query.follow.as_deref().unwrap_or("1") {
        "0" => false,
        "1" => true,
        _ => {
            return Ok(error_response(
                StatusCode::BAD_REQUEST,
                "INVALID_QUERY",
                "follow 只能是 0 或 1",
            ));
        }
    };
    let request_id = headers
        .get("x-forge-request-id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("req_runner_log_view_{}", NEXT_CORRELATION_ID.fetch_add(1, Ordering::Relaxed)));
    let last_event_id = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok());
    if !follow && last_event_id.is_some() {
        return Ok(error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_CURSOR",
            "follow=0 不接受 Last-Event-ID",
        ));
    }
    let resume_cursor = match last_event_id {
        Some(value) => match decode_cursor::<LiveCursorPayload>(value, 'l') {
            Ok(cursor) if cursor.j == job_id => Some(cursor),
            Ok(_) => {
                return Ok(error_response(
                    StatusCode::BAD_REQUEST,
                    "INVALID_CURSOR",
                    "cursor 不属于当前 job",
                ));
            }
            Err(error) => {
                return Ok(error_response(
                    StatusCode::BAD_REQUEST,
                    "INVALID_CURSOR",
                    &error,
                ));
            }
        },
        None => None,
    };

    if let Err(error) = state
        .services
        .logs
        .verify_secret(&job_id, secret.as_deref())
        .await
    {
        if error.code() == "JOB_UNKNOWN" {
            return Ok(error_response(
                StatusCode::NOT_FOUND,
                "LOGS_GONE",
                "runner 上没有这次 job 的日志",
            ));
        }
        return Err(error);
    }
    // 先校验 opaque history cursor 的 job 绑定，再做任何文件代际/水位重建；否则一个错误
    // job 的 cursor 可能先被 reset 分支吞掉，返回 200 SSE 而不是明确 400。
    if let Some(value) = query.before.as_ref() {
        match decode_cursor::<HistoryCursorPayload>(value, 'h') {
            Ok(cursor) if cursor.j != job_id => {
                return Ok(error_response(StatusCode::BAD_REQUEST, "INVALID_CURSOR", "cursor 不属于当前 job"));
            }
            Err(error) => return Ok(error_response(StatusCode::BAD_REQUEST, "INVALID_CURSOR", &error)),
            _ => {}
        }
    }

    let path = state.services.ctx.log_dir.join(format!("{job_id}.log"));
    // 🔴 建连屏障（见 `snapshot_barrier` 的文档）：订阅点、writer 水位、文件 metadata 必须
    // 读成同一代。此前是"先 subscribe_with_watermark、再各自 metadata()/is_active()/watermark()"，
    // 三次独立读取之间 writer 的 append/finish 会让水位与文件对不上，而单次比较分不开
    // "外部改写"与"writer 刚推进"——那正是"构建刚结束时打开日志随机 reset"的根因。
    let registry = state.services.ctx.log_broadcast.clone();
    let barrier = match snapshot_barrier(&registry, &job_id, &path, follow).await {
        Ok(barrier) => barrier,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(error_response(StatusCode::NOT_FOUND, "LOGS_GONE", "日志文件不存在"));
        }
        Err(error) => {
            diagnostic(&request_id, &job_id, "history", ReadStats::default(), 0, 0, "error");
            return Err(ServiceError::io(anyhow::Error::new(error)));
        }
    };
    let SnapshotBarrier { receiver, view, signal, stable } = barrier;
    let writer_active = view.writer_active;
    let mut watermark = view.watermark;
    // 代际的唯一真相源是 registry 的水位（writer 每次重新打开日志都推进它，终态 watermark 也
    // 带着最后一次的值）；只有 registry 完全不认识这个 job（runner 重启、或终态 watermark 被
    // 有界表淘汰）才退回磁盘 sidecar。
    //
    // 🔴 不能在"registry 有水位"时也去调 `load_generation`：它会用 mtime 与 sidecar 比对，
    // **并把比对结果写回磁盘**。而 mtime 在"写入之后、尚未同步"的窗口里不可信
    //（见 `exec/logs.rs::Drop` 的实测）——一次误判就会把磁盘上的代际永久推进，让之后
    // 每一个读者都看到一次假 reset。磁盘 sidecar 只作为"没有水位可依"时的重建来源。
    // 🔴 这一格同时要拿**代际与截断状态**：registry 不认这个 job（runner 重启 / 终态表淘汰）时，
    // sidecar 是这两件事唯一的来源。截断状态只由 writer 知道（`written >= max_bytes`），它不在
    // 文件内容里——不从这里取，重建出来的水位只能填 `truncated: false`，于是一份**被截断的日志
    // 会对客户端报成未截断**（把不完整当完整显示，且什么都不响）。
    let mut sidecar_truncated = false;
    let mut generation = match watermark {
        Some(value) => value.generation,
        None => {
            let (generation, truncated) = crate::exec::logs::load_generation_and_retention(&state.services.ctx.log_dir, &job_id)
                .await
                .map_err(ServiceError::io)?;
            sidecar_truncated = truncated;
            generation
        }
    };
    // 外部改写判定只在屏障证明"文件信号与水位同代"、且 writer 已不在写时才做——
    // 两条先决条件的理由见 `is_external_rewrite` 的文档。
    //
    // 🔴 **`!writer_active` 这道门槛不能放宽**：`committed_bytes != signal.len` 这一项的合法性
    // 完全建立在"写这条数据的 fd 已经关掉"之上——关掉（或 fsync）之后属性才收敛，stat 报的
    // 长度才与 writer 的计数可比（实测见 `exec/logs.rs::token_published_mtime`：紧循环里
    // 99–100/100 次在 write 之后立刻 stat 会拿到**写入之前**的长度）。writer 还在写时这个比较
    // 没有意义，也会把正常 append 读成改写。
    if is_external_rewrite(watermark, signal, writer_active, stable) {
        let rewritten_generation = crate::exec::logs::bump_generation(
            &state.services.ctx.log_dir,
            &job_id,
            signal.identity,
            signal.modified_ns,
        )
        .await
        .map_err(ServiceError::io)?;
        state.services.ctx.log_broadcast.clear_finished_watermark(&job_id);
        generation = rewritten_generation;
        watermark = None;
        // Fresh 重建后保留当前 file_len 水位：后续同 inode rewrite 才能检测长度变化并使
        // 旧 before/Last-Event-ID cursor reset，而不会再次沿用一次性重建前的旧判断。
        state.services.ctx.log_broadcast.set_finished_watermark(
            &job_id,
            LogWatermark {
                generation,
                file_identity: signal.identity,
                modified_ns: MtimeToken::from_nanos(signal.modified_ns),
                committed_bytes: signal.len,
                committed_live_seq: 0,
                live_seq: 0,
                truncated: false,
            },
        );
        if query.before.is_some() || resume_cursor.is_some() {
            let event = sse_event(
                "reset",
                serde_json::json!({"jobId": job_id, "generation": generation_text(rewritten_generation), "reason": "file_replaced", "beforeCursor": serde_json::Value::Null, "liveCursor": live_cursor(&job_id, rewritten_generation, 0)}),
                None,
            );
            let stream = stream::iter(vec![
                Ok::<Event, Infallible>(event),
                Ok::<Event, Infallible>(done_event(&job_id, rewritten_generation, "reset", 0)),
            ]);
            return Ok(Sse::new(stream).into_response());
        }
    }
    // 🔴 快照的字节上界取 **writer 已经提交的字节数**，**不**与观察到的文件长度取 min。
    //
    // 为什么不能 min：`stat` 报的 size **会滞后于刚写完的写入**。本机 APFS 实测（200 次循环）：
    // `write_all` 返回后立刻按路径 stat，**99–100/100 次**拿到写入**之前**的长度（写 6 字节
    // 时读到 3 或 4），而同一时刻 `read` 能读到全部字节——滞后的是 vnode 属性缓存，不是 I/O。
    // 于是 `min(committed_bytes, signal.len)` 会在"刚 append 完就来读"这一格上**把边界切短**：
    // 快照少给若干行，而 `lastSeq` 仍报 writer 的水位 ⇒ live 流按 seq 去重把那几行**吞掉**
    // ⇒ **静默丢行**（2026-09-14 就是这个形状把 follow 握手测试打成随机红：`lastSeq=3` 但
    // 快照只有 2 行，第三行既不在快照里也不在 batch 里）。
    //
    // `committed_bytes` 是权威值：writer 只在正文与换行**都写成功**之后才推进它，所以
    // 「文件里至少有这么多字节」在逻辑上恒真。观察到的长度既不权威、也不是记录对齐的。
    // 真的短了（外部截断）由读者侧的收敛等待 + 那句 `bail` 兜住（见 `log_reader.rs`）。
    // 只有 registry 完全不认识这个 job（runner 重启 / 终态表淘汰）时才退回文件长度——
    // 那时 writer 早已不在，没有更权威的值可用，且此时 stat 早已收敛。
    let committed_end = match watermark {
        Some(value) => value.committed_bytes,
        None => signal.len,
    };
    // 🔴 **「live 水位已知吗」**——这一格决定下面那条上界判定是"能判"还是"不能判"：
    // registry 认识这个 job 时水位是权威的；只有磁盘 sidecar 可用时（终态表淘汰 / runner 重启，
    // 见上面 `sidecar_truncated` 同一段来源）重建出来的水位 `live_seq`/`committed_live_seq` 恒为 0，
    // 那是"这个读者没有 live 那一半信息"，不是"这次执行没有产生过任何行"。
    let live_watermark_known = watermark.is_some();
    let current_watermark = watermark.unwrap_or(LogWatermark {
        generation,
        file_identity: signal.identity,
        modified_ns: MtimeToken::from_nanos(signal.modified_ns),
        committed_bytes: committed_end,
        committed_live_seq: 0,
        live_seq: 0,
        // 来自 sidecar（见上面 `sidecar_truncated`）：这一格是"registry 不认识这个 job"，
        // 磁盘是唯一还记得"上次写到上限没有"的地方。
        truncated: sidecar_truncated,
    });
    // 续传游标的一致性检查只有**这一处**：全部对同一个 `current_watermark` 做，不再有
    // "屏障之前/之后各判一次"的两份读数（同一事实两条路径给出不同答案，见 §㉞）。
    //
    // 下面几条 reset 事件里的 `liveCursor` 一律用**可回放水位**：reset 之后的游标只用来标注
    // "你现在在哪一代"，客户端拿到 reset 会从头重取；但如果它被拿去当 Last-Event-ID，发布一个
    // 不可回放的位置会让续传静默跳过那段（live 流从 `resume_seq` 起，不会为此报 gap）。
    if let Some(cursor) = resume_cursor.as_ref() {
        if cursor.g != generation {
            let event = sse_event(
                "reset",
                serde_json::json!({"jobId": job_id, "generation": generation_text(generation), "reason": "generation_changed", "beforeCursor": serde_json::Value::Null, "liveCursor": live_cursor(&job_id, generation, current_watermark.committed_live_seq)}),
                None,
            );
            let stream = stream::iter(vec![
                Ok::<Event, Infallible>(event),
                Ok::<Event, Infallible>(done_event(&job_id, generation, "reset", current_watermark.committed_live_seq)),
            ]);
            return Ok(Sse::new(stream).into_response());
        }
        // 上界用**写入水位**（`live_seq`）而不是可回放水位：未落盘的行会以
        // `gap(not_persisted)` 的形式带着自己的 seq 发给客户端，客户端手里的 Last-Event-ID
        // 因此可能落在 [`committed_live_seq`, `live_seq`] 这一段里，那是合法的续传位置
        // （那段已经被明确告知"不可回放"）。用可回放水位当上界会把这种合法续传判成 400。
        //
        // 🔴 超过上界要分两种情况，**不能一律 400**：
        // * **live 水位已知**（registry 认识这个 job，水位是权威的）⇒ 这个 cursor 不可能来自
        //   本次执行的日志（另一台 runner 的、伪造的、或属于另一次执行）。明确 400，不静默从
        //   头开始：静默重放会让客户端以为续传成功。
        // * **live 水位未知**（终态表淘汰 / runner 重启后只剩 sidecar）⇒ 重建出来的水位
        //   `live_seq` 与 `committed_live_seq` 都是 0，那不是"日志里没有行"，而是"这个读者
        //   没有 live 那一半信息"。此时 `s > 0` 是本机续传的**常态**——EventSource 每次重连
        //   都会自动带上 last event id——把它判 400 会把**合法续传**打掉（真机表现：浏览器
        //   自动重连被拒，日志窗口停在原处不再前进）。这时发 `reset(cursor_expired)` + done：
        //   reset 的语义就是"你的游标不可用了，按本事件重取窗口"，客户端据此重开而不是被拒。
        if cursor.s > current_watermark.live_seq {
            if live_watermark_known {
                return Ok(error_response(
                    StatusCode::BAD_REQUEST,
                    "INVALID_CURSOR",
                    "Last-Event-ID 超过当前日志水位",
                ));
            }
            let event = sse_event(
                "reset",
                serde_json::json!({"jobId": job_id, "generation": generation_text(generation), "reason": "cursor_expired", "beforeCursor": serde_json::Value::Null, "liveCursor": live_cursor(&job_id, generation, current_watermark.committed_live_seq)}),
                None,
            );
            let stream = stream::iter(vec![
                Ok::<Event, Infallible>(event),
                Ok::<Event, Infallible>(done_event(&job_id, generation, "reset", current_watermark.committed_live_seq)),
            ]);
            return Ok(Sse::new(stream).into_response());
        }
    }

    let history_cursor = match query.before {
        Some(value) => match decode_cursor::<HistoryCursorPayload>(&value, 'h') {
            Err(error) => {
                return Ok(error_response(
                    StatusCode::BAD_REQUEST,
                    "INVALID_CURSOR",
                    &error,
                ));
            }
            Ok(cursor) if cursor.j != job_id => {
                return Ok(error_response(
                    StatusCode::BAD_REQUEST,
                    "INVALID_CURSOR",
                    "cursor 不属于当前 job",
                ));
            }
            Ok(cursor) if cursor.g == generation => Some(HistoryCursor {
                generation,
                byte_offset: cursor.o,
            }),
            Ok(_) => {
                let event = sse_event(
                    "reset",
                    serde_json::json!({"jobId": job_id, "generation": generation_text(generation), "reason": "generation_changed", "beforeCursor": serde_json::Value::Null, "liveCursor": live_cursor(&job_id, generation, current_watermark.committed_live_seq)}),
                    None,
                );
                let stream = stream::iter(vec![
                    Ok::<Event, Infallible>(event),
                    Ok::<Event, Infallible>(done_event(
                        &job_id,
                        generation,
                        "reset",
                        current_watermark.committed_live_seq,
                    )),
                ]);
                return Ok(Sse::new(stream).into_response());
            }
        },
        None => None,
    };

    let page = match crate::exec::log_reader::read_page_with_identity(
        &path,
        generation,
        history_cursor,
        committed_end,
        PageLimits::new(MAX_LINES, MAX_BYTES),
        // 期望的 inode：来自屏障那一侧的信号（与水位同代时）或水位自己带的 identity。
        // 文件在"读出信号"与"真正扫文件"之间被换掉时，这一步会失败并走
        // `history_unavailable` reset，而不是把新文件的内容冒充这次执行的历史。
        Some(watermark.map_or(signal.identity, |value| value.file_identity)),
    )
    .await
    {
        Ok(page) => page,
        Err(error) => {
            diagnostic(
                &request_id,
                &job_id,
                "history",
                ReadStats::default(),
                0,
                0,
                "error",
            );
            let event = sse_event(
                "reset",
                serde_json::json!({"jobId": job_id, "generation": generation_text(generation), "reason": "history_unavailable", "beforeCursor": serde_json::Value::Null, "liveCursor": live_cursor(&job_id, generation, current_watermark.committed_live_seq)}),
                None,
            );
            tracing::debug!(target: "forge_runner::log_view", request_id, job_id, error = %error, "log-view history read reset");
            // 🔴 **这一行必须是 stderr，不要"顺手统一成 tracing::debug!"**（诊断用途，无行为语义）。
            //
            // 理由是一次实测：`cargo test` 跑的是**测试二进制，里面没有装 tracing subscriber**
            //（subscriber 只在 `main.rs` 里 init；唯一例外是 `network/dispatch.rs` 里那条测试自己
            // `set_global_default`）。实测 `RUST_LOG=forge_runner::log_view=trace` 跑 log_view 测试，
            // `diagnostic()` 的 debug 行**一行都不出现** ⇒ 走 tracing 的诊断在 `test-rust` 的 CI 日志里
            // **永久不可见**。
            //
            // 而这条 reset 正是"构建日志窗口偶发重置"那个 flaky 的**唯一线索**：2026-10-08 job 2129457
            // 的失败块里只有一句 `reason:history_unavailable`，**看不出**是 identity 变了、还是
            // `committed_end > 文件长度`、还是文件打不开——三种成因的处置完全不同，于是每次复现都白红。
            //
            // stderr 是**已被证明会进 CI 日志**的通道：同族的 `JobLog::append` 用 `println!`，那几行
            // `[job_handshake] a` 就出现在失败用例的 `---- <name> stdout ----` 块里（`#[tokio::test]`
            // 默认 current_thread runtime，handler 与测试同线程，libtest 的捕获拿得到）。
            // 生产侧同样有用：runner 的 stderr 会被 `logging.rs` 接管进受管日志文件。
            //
            // 只加一行输出，不改任何控制流、不改响应内容、不动协议字段。
            // Bug 2c：生产二进制绝不使用裸 `eprintln!`，避免满盘（ENOSPC）或管道断开（EPIPE）
            // 时在 SSE handler 内 panic；仅在 `#[cfg(test)]` 保留 `eprintln!` 供 libtest 输出捕获。
            #[cfg(test)]
            eprintln!(
                "[forge-runner/log-view] history 读取失败 ⇒ 发出 reset(history_unavailable)（诊断用，不影响响应）: job={job_id} error={error:#}"
            );
            #[cfg(not(test))]
            {
                use std::io::Write;
                let mut stderr = std::io::stderr().lock();
                let _ = writeln!(
                    stderr,
                    "[forge-runner/log-view] history 读取失败 ⇒ 发出 reset(history_unavailable)（诊断用，不影响响应）: job={job_id} error={error:#}"
                );
            }
            let stream = stream::iter(vec![
                Ok::<Event, Infallible>(event),
                Ok::<Event, Infallible>(done_event(
                    &job_id,
                    generation,
                    "reset",
                    current_watermark.committed_live_seq,
                )),
            ]);
            return Ok(Sse::new(stream).into_response());
        }
    };
    let (snapshot, snapshot_body_bytes, snapshot_lines) =
        snapshot_event(&job_id, &page, current_watermark, follow);
    if !follow {
        diagnostic(
            &request_id,
            &job_id,
            "snapshot",
            page.stats,
            snapshot_lines,
            snapshot_body_bytes,
            "completed",
        );
    }
    let mut events = Vec::new();
    // meta 对 follow=0 也发送：客户端需要 generation/retention 解释 snapshot cursor，且
    // manager/Web 的事件消费逻辑对两种模式保持同一套首帧元信息。
    events.push(Ok(meta_event(&job_id, &page, current_watermark)));
    events.push(Ok(snapshot));
    if !follow {
        events.push(Ok(done_event(
            &job_id,
            generation,
            "eof",
            current_watermark.committed_live_seq,
        )));
        let stream = stream::iter(events);
        return Ok(Sse::new(stream)
            .keep_alive(
                KeepAlive::new()
                    .interval(Duration::from_secs(15))
                    .text("ping"),
            )
            .into_response());
    }

    let prefix = stream::iter(events);
    let resume_seq = resume_cursor.map(|cursor| cursor.s);
    let live = live_stream(LiveState {
        job_id: job_id.clone(),
        generation,
        receiver,
        registry: state.services.ctx.log_broadcast.clone(),
        last_seq: current_watermark
            .committed_live_seq
            .max(resume_seq.unwrap_or(0)),
        pending: None,
        guard: LiveGuard {
            request_id,
            job_id,
            read_stats: page.stats,
            returned_lines: snapshot_lines,
            output_body_bytes: snapshot_body_bytes,
            finished: false,
        },
    });
    Ok(Sse::new(prefix.chain(live))
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(15))
                .text("ping"),
        )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::routing::get;
    use crate::api::ProjectAuth;
    use crate::exec::{logs::JobLog, new_active_jobs};
    use crate::gitbase::GitRepoStore;
    use crate::mgr::ManagerClient;
    use crate::services::{ServiceContext, ServiceLimits, Services};
    use crate::sync::WorkspaceStore;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!("forge-runner-log-view-{name}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn state(log_dir: std::path::PathBuf, registry: Arc<crate::exec::logs::LogBroadcastRegistry>) -> Arc<AppState> {
        let workspace_root = temp_dir("workspace");
        let mgr = Arc::new(ManagerClient::new("http://127.0.0.1:1".to_string()));
        let runner_token = Arc::new("test-runner-token".to_string());
        let services = Services::new(Arc::new(ServiceContext {
            runner_id: "run_logviewtest0001".to_string(),
            workspace_store: Arc::new(WorkspaceStore::new(workspace_root.clone())),
            git_repos: Arc::new(GitRepoStore::new(workspace_root.clone())),
            mgr: mgr.clone(),
            runner_token: runner_token.clone(),
            log_dir,
            log_broadcast: registry,
            limits: ServiceLimits { max_sync_bytes: 2 * 1024 * 1024 * 1024, max_entries: 200_000, max_expanded_bytes: 8 * 1024 * 1024 * 1024 },
            owner: crate::ownership::WorkspaceOwner::default(),
            artifact_codec: Arc::new(crate::exec::artifact_codec::ArtifactCodec::with_defaults(&workspace_root)),
        }));
        Arc::new(AppState {
            runner_id: "run_logviewtest0001".to_string(),
            epoch: 1,
            max_concurrent: 1,
            active_jobs: new_active_jobs(),
            workspace_root,
            manager_reachable: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            project_auth: ProjectAuth::new(mgr, runner_token),
            services: Arc::new(services),
            sessions: None,
            debug_endpoints: false,
        })
    }

    async fn server(state: Arc<AppState>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, Router::new().route("/v1/jobs/{id}/log-view", get(get_log_view)).with_state(state)).await.ok();
        });
        format!("http://{address}")
    }

    /// 取同一事件名的**全部**实例。`event_data` 只给第一条，而 `gap` 这种事件一次响应里会出现
    /// 多条（每一行不可回放的行一条），只取第一条会把"有没有漏掉最后一条"这类断言做瞎。
    fn all_event_data(body: &str, event: &str) -> Vec<serde_json::Value> {
        let marker = format!("event: {event}");
        let mut found = Vec::new();
        let mut rest = body;
        while let Some(start) = rest.find(&marker) {
            let after = &rest[start..];
            let data_offset = after.find("data: ").expect("SSE data 行不存在") + "data: ".len();
            let line = after[data_offset..].lines().next().expect("SSE data 行不存在");
            found.push(serde_json::from_str(line).expect("SSE data JSON 非法"));
            rest = &after[marker.len()..];
        }
        found
    }

    fn event_data(body: &str, event: &str) -> serde_json::Value {
        let event_marker = format!("event: {event}");
        let event_start = body.find(&event_marker).unwrap_or_else(|| panic!("SSE event 不存在，body={body}"));
        let data_offset = body[event_start..].find("data: ").expect("SSE data 行不存在") + "data: ".len();
        let start = event_start + data_offset;
        let line = body[start..].lines().next().expect("SSE data 行不存在");
        serde_json::from_str(line).expect("SSE data JSON 非法")
    }

    /// 原始 SSE body 里**所有** `"text":"…"` 的值，已去掉行首的 `[HH:MM:SS] `。
    ///
    /// 为什么不能继续用 `body.contains("\"text\":\"after\"")`：2026-09-16 起每一行的文本都带
    /// 时间戳前缀（`JobLog::append` 是唯一写入口），那种逐字 `contains` 会**永远为假**——而
    /// "断言永远为假"和"这一行真的没出现"在输出上同形。这里按文本取值比对，断言才继续表达它
    /// 想表达的东西（"这一行出现过 / 恰好一次"）。
    ///
    /// ⚠️ 只按 `"` 切分取第一个字段，不做完整 JSON 反转义——这些测试里的正文都是简单 ASCII
    /// （after/c/second/lineN）。将来若有人拿带引号或换行的正文喂进来，这里会比对不中并**红**，
    /// 不会静默通过。
    fn log_text_bodies(body: &str) -> Vec<&str> {
        body.split("\"text\":\"").skip(1)
            .map(|rest| {
                let raw = rest.split('"').next().unwrap_or("");
                crate::exec::logs::strip_timestamp_prefix(raw).unwrap_or(raw)
            })
            .collect()
    }

    fn count_text_body(body: &str, expected: &str) -> usize {
        log_text_bodies(body).into_iter().filter(|t| *t == expected).count()
    }

    #[tokio::test]
    async fn non_follow_emits_meta_snapshot_done_with_live_cursor_field() {
        let log_dir = temp_dir("non-follow");
        let registry = Arc::new(crate::exec::logs::LogBroadcastRegistry::new());
        {
            let mut log = JobLog::open(&log_dir, "job_nonfollow", "secret", &registry, u64::MAX).await.unwrap();
            log.append("tail").await;
        }
        let base = server(state(log_dir, registry.clone())).await;
        let response = reqwest::Client::new().get(format!("{base}/v1/jobs/job_nonfollow/log-view?follow=0"))
            .header("X-Forge-Job-Secret", "secret").send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.text().await.unwrap();
        assert!(body.find("event: meta").unwrap() < body.find("event: snapshot").unwrap());
        assert!(body.find("event: snapshot").unwrap() < body.find("event: done").unwrap());
        assert!(body.contains("\"liveCursor\":"), "snapshot 必须包含 liveCursor: {body}");
    }

    #[tokio::test]
    async fn follow_emits_batch_after_writer_drop_and_drains_buffered_line() {
        let log_dir = temp_dir("follow");
        let registry = Arc::new(crate::exec::logs::LogBroadcastRegistry::new());
        let mut log = JobLog::open(&log_dir, "job_follow", "secret", &registry, u64::MAX).await.unwrap();
        log.append("before").await;
        let base = server(state(log_dir, registry.clone())).await;
        let client = reqwest::Client::new();
        let (connected_tx, connected_rx) = tokio::sync::oneshot::channel();
        let read = async {
            let response = client.get(format!("{base}/v1/jobs/job_follow/log-view?follow=1"))
                .header("X-Forge-Job-Secret", "secret").send().await.unwrap();
            connected_tx.send(()).unwrap();
            response.text().await.unwrap()
        };
        let write = async {
            connected_rx.await.unwrap();
            log.append("after").await;
            drop(log);
        };
        let (body, ()) = tokio::join!(read, write);
        assert!(body.contains("event: meta"));
        assert!(body.contains("event: snapshot"));
        assert!(body.contains("event: batch") && body.contains("after"), "buffered live 行不能因 writer drop 被误报 not_persisted: {body}");
        assert_eq!(count_text_body(&body, "after"), 1, "append barrier 的 live 行必须恰好出现一次: {body}");
        assert!(body.contains("event: done"));
    }


    /// 外部改写判定的真值表。**这条测试单独存在的理由**：上面那条接缝测试打的是
    /// "屏障重试 + 两个先决条件"的**合取**，而这两半各自单独删掉都拦不住它（重试拿到稳定信号后
    /// 先决条件自然成立；先决条件在 `stable=false` 时直接短路）⇒ 只靠接缝测试，
    /// 「把 `stable` 这条门槛删掉」这个改动不会有任何测试变红。所以门槛本身要在这里单独钉。
    #[test]
    fn external_rewrite_requires_stable_signal_and_inactive_writer() {
        let watermark = LogWatermark {
            generation: 1,
            file_identity: 42,
            modified_ns: MtimeToken::Known(7_000),
            committed_bytes: 13,
            committed_live_seq: 2,
            live_seq: 2,
            truncated: false,
        };
        // 信号与水位"对不上"：长度、identity、mtime 三处都不一样。
        let mismatched = FileSignal { len: 7, identity: 42, modified_ns: 6_000 };
        assert!(
            is_external_rewrite(Some(watermark), mismatched, false, true),
            "writer 已收尾 + 屏障证明同代 ⇒ 差异才是外部改写"
        );
        assert!(
            !is_external_rewrite(Some(watermark), mismatched, true, true),
            "writer 还在写时文件本来就该在变，不能判成外部改写"
        );
        assert!(
            !is_external_rewrite(Some(watermark), mismatched, false, false),
            "屏障没能证明同代时不得下这个结论（宁可这次不 reset，也不发假 reset）"
        );
        assert!(!is_external_rewrite(None, mismatched, false, true), "没有水位可比时无从判定");
        let matched = FileSignal { len: 13, identity: 42, modified_ns: 7_000 };
        assert!(!is_external_rewrite(Some(watermark), matched, false, true), "完全一致时不是改写");

        // 🔴 **对称守卫**：`fresh` 一侧未知（0 ⇒ `Unknown`）时也不得比较。
        // 只守 `stored != 0` 一侧的实现会把这一格读成"时间戳不同" ⇒ 报一次假的外部改写
        // （正好是"刚收尾就来读"那一格：writer 没能验证自己的 token 时 signal 也没有可信 mtime）。
        let fresh_unknown = FileSignal { len: 13, identity: 42, modified_ns: 0 };
        assert!(
            !is_external_rewrite(Some(watermark), fresh_unknown, false, true),
            "任一侧 mtime 未知时不得比较 —— 对称守卫，只守一侧的那版会在这里红"
        );
        // 反面：两侧都已知且不同 ⇒ 仍然是改写（别把对称守卫做成"永不报改写"）。
        let fresh_differs = FileSignal { len: 13, identity: 42, modified_ns: 9_000 };
        assert!(
            is_external_rewrite(Some(watermark), fresh_differs, false, true),
            "两侧都已知且不同时，仍然要能检出改写（对称守卫不是'永不判定'）"
        );
    }

    /// 接缝表**必须真的多槽**：两个 job 的接缝要能**同时**在册，两条请求各自停在自己的屏障里。
    ///
    /// 为什么单独一条：单槽实现（`Mutex<Option<(String, Arc<BarrierSeam>)>>`）里第二次
    /// `install()` 会**静默顶掉**第一条 ⇒ 先装的那条测试永远等不到 `entered`。那个形态的表现
    /// 是"整个测试二进制挂死"，而**挂死不会让任何断言变红**（§㊼ 那一族：看起来像慢/像卡住，
    /// 不像失败）。所以这里：① 两条接缝**同时**等 `entered`（谁先被顶掉谁就到不了）；
    /// ② `wait_entered` 自带超时，超时当场红并把 job_id 打出来；③ `install` 对同一 job_id
    /// 重复安装直接 panic（"后者顶掉前者"这个动作本身就不该能悄悄发生）。
    ///
    /// mutation（实测记档）：把 `SEAM` 改回单槽 `Option<(String, Arc<BarrierSeam>)>` ⇒ 本条
    /// **红**在 `wait_entered` 的超时断言上（第二条 install 顶掉了第一条）。
    #[tokio::test]
    async fn two_jobs_can_hold_their_barrier_seams_at_the_same_time() {
        let first_dir = temp_dir("seam-multi-first");
        let second_dir = temp_dir("seam-multi-second");
        let first_registry = Arc::new(crate::exec::logs::LogBroadcastRegistry::new());
        let second_registry = Arc::new(crate::exec::logs::LogBroadcastRegistry::new());
        {
            let mut log = JobLog::open(&first_dir, "job_seam_first", "secret", &first_registry, u64::MAX).await.unwrap();
            log.append("first").await;
        }
        {
            let mut log = JobLog::open(&second_dir, "job_seam_second", "secret", &second_registry, u64::MAX).await.unwrap();
            log.append("second").await;
        }
        let first_seam = TestBarrierSeam::new("job_seam_first");
        let second_seam = TestBarrierSeam::new("job_seam_second");
        // 两条接缝必须**同时**装得下去：单槽实现里第二句会把第一句顶掉。
        test_seam::install("job_seam_first", first_seam.clone());
        test_seam::install("job_seam_second", second_seam.clone());
        let first_base = server(state(first_dir, first_registry.clone())).await;
        let second_base = server(state(second_dir, second_registry.clone())).await;
        async fn read_log_view(base: String, job_id: &'static str) -> String {
            reqwest::Client::new()
                .get(format!("{base}/v1/jobs/{job_id}/log-view?follow=1"))
                .header("X-Forge-Job-Secret", "secret")
                .send().await.unwrap().text().await.unwrap()
        }
        let drive = async {
            // 两条**同时**等：任意一条到不了 ⇒ 超时（带 job_id）⇒ 本条红。
            let ((), ()) = tokio::join!(first_seam.wait_entered(), second_seam.wait_entered());
            first_seam.release();
            second_seam.release();
        };
        let requests = async {
            let (first, second) = tokio::join!(
                read_log_view(first_base, "job_seam_first"),
                read_log_view(second_base, "job_seam_second")
            );
            (first, second)
        };
        let ((), (first, second)) = tokio::join!(drive, requests);
        // 两条流都走完了完整握手（不是被顶掉之后的"直接过去"）。
        for (label, body, expected) in [("job_seam_first", &first, "first"), ("job_seam_second", &second, "second")] {
            assert!(body.contains("event: snapshot"), "{label} 缺 snapshot: {body}");
            assert!(body.contains(expected), "{label} 缺自己的日志行: {body}");
            assert!(body.contains("event: done"), "{label} 缺 done: {body}");
        }
    }

    /// 缺陷回归（§115 的接缝型）：writer 的推进落在**屏障窗口内部**——读完文件 metadata、
    /// 还没读第二次水位。旧实现（各读各的、只比较一次）会把这个窗口里的 append 读成
    /// "水位与文件对不上 ⇒ 文件被外部改写"，于是发一个假的 `reset(file_replaced)`：客户端
    /// 丢掉已经读到的位置，磁盘代际被凭空推进，而真相只是一次普通 append。
    ///
    /// 这是**真的**双接缝测试：接缝由 `test_seam` 打进屏障内部，不再靠"两个异步任务碰运气"。
    /// 用 `tokio::time` 之类的等待去猜时序的写法，在缺陷存在时也常常是绿的。
    ///
    /// ⚠️ **判别力边界（三个 mutation 实测，别当成"这条测试守住了整个机制"）**：
    /// ```
    /// MUT-A  只删 `stable` 先决条件                → 仅真值表测试红，本条【绿】
    /// MUT-B  只删"重读文件信号"                     → 本条【红】+ 握手测试 + same-inode 测试红
    /// MUT-C  只把 SNAPSHOT_BARRIER_ATTEMPTS 砍成 1  → 本条【绿】（重读那一步已经把信号刷新了）
    /// ```
    /// ⇒ **承重的是"重读文件信号"这一步**，不是重试次数也不是门槛本身。MUT-A 那个改动由
    /// `external_rewrite_requires_stable_signal_and_inactive_writer` 单独看守；
    /// 而"信号与水位不同代时不得用它封顶快照"这条由握手测试单独看守（MUT-B 下它会红：
    /// 陈旧信号让 `committed_bytes.min(signal.len)` 把快照边界切在记录中间，快照只剩 2 行
    /// 而水位报 3）。**改这一段之前先看这三行**，别以为删掉重试次数无所谓。
    #[tokio::test]
    async fn writer_advance_inside_barrier_window_is_not_read_as_file_replacement() {
        let log_dir = temp_dir("barrier-window");
        let registry = Arc::new(crate::exec::logs::LogBroadcastRegistry::new());
        let mut log = JobLog::open(&log_dir, "job_barrier_window", "secret", &registry, u64::MAX).await.unwrap();
        log.append("before").await;
        let seam = TestBarrierSeam::new("job_barrier_window");
        test_seam::install("job_barrier_window", seam.clone());
        let base = server(state(log_dir, registry.clone())).await;
        let client = reqwest::Client::new();
        let read = async {
            client
                .get(format!("{base}/v1/jobs/job_barrier_window/log-view?follow=1"))
                .header("X-Forge-Job-Secret", "secret")
                .send().await.unwrap().text().await.unwrap()
        };
        let drive = async {
            seam.wait_entered().await;
            log.append("after").await;
            log.finalize().await;
            drop(log);
            seam.release();
        };
        let (body, ()) = tokio::join!(read, drive);
        assert!(!body.contains("event: reset"), "屏障窗口内的正常 append+finalize 不能被读成文件替换: {body}");
        assert!(
            !body.contains("\"reason\":\"not_persisted\""),
            "窗口内已经广播出去的行必须按 persisted 交付，不能被报成不可回放: {body}"
        );
        assert!(count_text_body(&body, "after") > 0, "窗口内追加的行必须出现: {body}");
        assert_eq!(
            count_text_body(&body, "after"),
            1,
            "同一行只能交付一次（快照与 batch 两条路必须由 seq 去重）: {body}"
        );
        assert!(body.contains("event: done"), "终态必须收尾: {body}");
    }

    /// writer 在窗口内**收尾**（不调用 `finalize()`，走 `Drop`）：retention 与 buffered 行
    /// 都不能因此走样。
    ///
    /// ⚠️ 这条测试早前叫 `follow_finish_between_subscription_and_metadata_preserves_truncated_retention`，
    /// 但那时它**碰不到窗口**：客户端要等 handler 把整个响应构建完、headers 发出之后才拿到
    /// `send()` 的返回，而 handler 的两步读取在返回之前就做完了 ⇒ 名字里的接缝从来没被覆盖过
    /// （"测试名字声称的接缝"与"测试实际打到的接缝"是两件事）。现在接缝由 `test_seam` 打进屏障
    /// 内部，这条测试才真的站在它名字说的位置上。
    #[tokio::test]
    async fn writer_finish_inside_barrier_window_keeps_retention_and_buffered_lines() {
        let log_dir = temp_dir("barrier-finish");
        let registry = Arc::new(crate::exec::logs::LogBroadcastRegistry::new());
        // cap 取**正好 2 整行**的字节数（每行 = 时间戳前缀 + "lineN"(5) + LF）。
        // 🔴 别写死 12（那是按"6 字节 × 2"算出来的）：加了时间戳前缀之后 12 只够半行，
        // "两行都落盘"这个前提会静默失效——这条测试会以**另一条断言**（line1 看不到）的形式红，
        // 而读者容易把它读成"快照漏行"这种完全不同的故障。
        let line_bytes = crate::exec::logs::TIMESTAMP_PREFIX_LEN + "lineN".len() + 1;
        let mut log = JobLog::open(&log_dir, "job_barrier_finish", "secret", &registry, (2 * line_bytes) as u64).await.unwrap();
        log.append("line0").await;
        log.append("line1").await;
        let seam = TestBarrierSeam::new("job_barrier_finish");
        test_seam::install("job_barrier_finish", seam.clone());
        let base = server(state(log_dir, registry.clone())).await;
        let client = reqwest::Client::new();
        let read = async {
            client
                .get(format!("{base}/v1/jobs/job_barrier_finish/log-view?follow=1"))
                .header("X-Forge-Job-Secret", "secret")
                .send().await.unwrap().text().await.unwrap()
        };
        let drive = async {
            seam.wait_entered().await;
            // 刻意不调用 finalize()：这次要验的正是 Drop 兜底收尾落在窗口里。
            drop(log);
            seam.release();
        };
        let (body, ()) = tokio::join!(read, drive);
        assert!(
            body.contains("event: meta") && body.contains("\"truncated\":true"),
            "终态 retention 必须保留（截断过这件事不能因为 writer 刚收尾就丢失）: {body}"
        );
        assert!(!body.contains("event: reset"), "窗口内的正常收尾不能被读成文件替换: {body}");
        assert!(body.contains("event: snapshot") && body.contains("event: done"));
        assert!(body.contains("line0") && body.contains("line1"), "已落盘的行必须能看到: {body}");
        assert!(!body.contains("\"reason\":\"not_persisted\""), "已落盘的行不能被报成不可回放: {body}");
    }

    /// 一致性握手：同一个流里发布的"可回放水位"必须处处相等，且 live 流从它之后接着走。
    ///
    /// 这是 meta/snapshot/batch/done 四个事件之间的一致性问题，不是单事件内的自洽：
    /// 早前 `meta.live.lastSeq` 用的是**写入水位**（含已 broadcast、未落盘的行），而
    /// `snapshot.lastSeq` 用的是**可回放水位**——同一个字段名在两个事件里指两种东西，
    /// 客户端按任一解读都会错位，而错位方向恰好是"以为自己拿到了没有的东西"。
    ///
    /// 时序用两条硬边界钉住，不靠"碰运气"：
    /// * `c` 在**屏障窗口内**追加 ⇒ 它必须和快照、水位一起前进（屏障重读的证明）；
    /// * `d` 等**客户端真的读到 snapshot 之后**才追加（快照事件是屏障之后才产生的）⇒ 它只能
    ///   从 batch 来。早前把两次 append 背靠背写在一起，`d` 会一起落进屏障窗口里，测试就
    ///   变成"看谁先被调度"。
    #[tokio::test]
    async fn follow_handshake_publishes_one_replayable_watermark_across_all_events() {
        let log_dir = temp_dir("handshake");
        let registry = Arc::new(crate::exec::logs::LogBroadcastRegistry::new());
        let mut log = JobLog::open(&log_dir, "job_handshake", "secret", &registry, u64::MAX).await.unwrap();
        log.append("a").await;
        log.append("b").await;
        let seam = TestBarrierSeam::new("job_handshake");
        test_seam::install("job_handshake", seam.clone());
        let base = server(state(log_dir, registry.clone())).await;
        let client = reqwest::Client::new();
        let log = Arc::new(tokio::sync::Mutex::new(Some(log)));
        let read = {
            let log = Arc::clone(&log);
            async move {
                let response = client
                    .get(format!("{base}/v1/jobs/job_handshake/log-view?follow=1"))
                    .header("X-Forge-Job-Secret", "secret")
                    .send().await.unwrap();
                let mut stream = response.bytes_stream();
                let mut body = String::new();
                let mut appended = false;
                while let Some(chunk) = stream.next().await {
                    body.push_str(&String::from_utf8_lossy(&chunk.expect("SSE chunk")));
                    if !appended && body.contains("event: snapshot") {
                        appended = true;
                        log.lock().await.as_mut().expect("log 尚未收尾").append("d").await;
                        drop(log.lock().await.take());
                    }
                }
                body
            }
        };
        let drive = {
            let log = Arc::clone(&log);
            async move {
                seam.wait_entered().await;
                log.lock().await.as_mut().expect("log 尚未收尾").append("c").await;
                seam.release();
            }
        };
        let (body, ()) = tokio::join!(read, drive);
        let meta = event_data(&body, "meta");
        let snapshot = event_data(&body, "snapshot");
        assert_eq!(meta["live"]["lastSeq"], snapshot["lastSeq"], "meta 与 snapshot 必须发布同一个可回放水位: {body}");
        assert_eq!(meta["live"]["cursor"], snapshot["liveCursor"], "两处的游标必须逐字一致: {body}");
        assert_eq!(meta["live"]["lastSeq"], 3, "屏障窗口内的 append 必须一起推进快照与水位: {body}");
        assert_eq!(
            snapshot["lines"].as_array().expect("snapshot.lines").len(),
            3,
            "可回放水位必须等于快照真正覆盖到的记录数: {body}"
        );
        assert!(count_text_body(&body, "c") > 0, "窗口内追加的行必须出现在快照里: {body}");
        let batch = event_data(&body, "batch");
        assert_eq!(batch["fromSeq"], 4, "live 流必须从可回放水位之后接着走: {body}");
        assert_eq!(batch["toSeq"], 4);
        assert_eq!(
            crate::exec::logs::strip_timestamp_prefix(batch["lines"][0]["text"].as_str().expect("line.text")).unwrap_or(""),
            "d",
            "batch 只应交付建连之后的那一行: {body}"
        );
        let done = event_data(&body, "done");
        assert_eq!(done["liveCursor"], batch["cursor"], "done 的游标必须等于最后一条 batch 的游标: {body}");
        assert!(!body.contains("event: reset"), "全程不应有任何 reset: {body}");
        assert!(!body.contains("event: gap"), "全程不应有任何 gap: {body}");
    }

    /// 🔴 **判别力的前提：fixture 必须让 `committed_live_seq` 与 `live_seq` 真分叉。**
    ///
    /// 只有 `committed == live` 的 fixture 里，"发布 committed"与"发布 live"是**同一个数**，
    /// 于是所有 cursor 断言都零判别力——reviewer 对 c578 的复核结论正是这一条（那批改动的
    /// 测试当时守不住它）。这里用 `max_log_bytes = 12` 造真分叉：两行落盘后触达上限，
    /// `committed = 2`；之后继续 append 只走 broadcast，`live` 继续涨。
    ///
    /// 覆盖：meta/snapshot 发 committed（且**不等于** live）、快照正好覆盖 committed 条记录、
    /// 未落盘的行以 `gap(not_persisted)` **显式声明**（不是悄悄跳过）、用 gap 的 id 重连续传
    /// 仍被允许且 meta 诚实报 committed。
    #[tokio::test]
    async fn divergent_watermark_publishes_committed_and_declares_the_unreplayable_range() {
        const JOB: &str = "job_divergent";
        let log_dir = temp_dir("divergent");
        let registry = Arc::new(crate::exec::logs::LogBroadcastRegistry::new());
        // cap 取**正好 2 整行**的字节数（每行 = 时间戳前缀 + "line-N"(6) + LF）——理由同
        // `writer_finish_inside_barrier_window_keeps_retention_and_buffered_lines` 里那段：
        // 写死 12 在加时间戳之后会变成"一行都落不下"，真分叉变成另一副样子（fixture 自检会红，
        // 但红的原因不是它想验的那件事）。
        let line_bytes = crate::exec::logs::TIMESTAMP_PREFIX_LEN + "line-N".len() + 1;
        let mut log = JobLog::open(&log_dir, JOB, "secret", &registry, (2 * line_bytes) as u64).await.unwrap();
        log.append("line-0").await;
        log.append("line-1").await;
        let seam = TestBarrierSeam::new(JOB);
        test_seam::install(JOB, seam.clone());
        let base = server(state(log_dir.clone(), registry.clone())).await;
        let read = async {
            reqwest::Client::new()
                .get(format!("{base}/v1/jobs/{JOB}/log-view?follow=1"))
                .header("X-Forge-Job-Secret", "secret")
                .send().await.unwrap().text().await.unwrap()
        };
        let drive = async {
            seam.wait_entered().await;
            // 屏障窗口内继续 append：这两行**不落盘**（cap 已到）⇒ live 前进、committed 不动。
            log.append("line-2").await;
            log.append("line-3").await;
            seam.release();
            drop(log);
        };
        let (body, ()) = tokio::join!(read, drive);

        // fixture 自检：分叉真的成立。分叉没了这条测试就退化成零判别力，必须自己响。
        let watermark = registry.watermark(JOB).expect("终态必须保留 watermark");
        assert_eq!(watermark.committed_live_seq, 2, "fixture: 只有前两行落盘");
        assert_eq!(watermark.live_seq, 4, "fixture: 后两行走过 broadcast");
        assert_ne!(
            watermark.committed_live_seq, watermark.live_seq,
            "fixture 必须让 committed 与 live 分叉，否则本测试的每条 cursor 断言都没有判别力"
        );

        let meta = event_data(&body, "meta");
        let snapshot = event_data(&body, "snapshot");
        let committed = watermark.committed_live_seq;
        let live = watermark.live_seq;
        assert_eq!(meta["live"]["lastSeq"], committed, "meta 必须发可回放水位: {body}");
        assert_ne!(meta["live"]["lastSeq"], live, "meta 不能发写入水位（含未落盘行）: {body}");
        assert_eq!(snapshot["lastSeq"], committed, "snapshot 必须发可回放水位: {body}");
        // ⚠️ 不能断言 `lines.len() == committed`：触达落盘上限时文件里还有一行 writer 自己写的
        // "已达上限"提示（它不占 seq）。真正的判据是两半，缺一都会漏掉一类缺陷：
        let snapshot_texts: Vec<&str> = snapshot["lines"]
            .as_array()
            .expect("snapshot.lines")
            .iter()
            .map(|line| {
                let text = line["text"].as_str().expect("line.text");
                // 快照里的文本同样带时间戳前缀（`JobLog::append` 加的）⇒ 比正文。
                crate::exec::logs::strip_timestamp_prefix(text).unwrap_or(text)
            })
            .collect();
        assert!(
            snapshot_texts.contains(&"line-0") && snapshot_texts.contains(&"line-1"),
            "快照必须包含全部可回放记录（少一条 = 静默丢行）: {body}"
        );
        assert!(
            !snapshot_texts.iter().any(|text| text.contains("line-2") || text.contains("line-3")),
            "未落盘的行不得出现在快照里（多一条 = 把不可回放的内容当可回放）: {body}"
        );
        assert_eq!(meta["live"]["cursor"], snapshot["liveCursor"], "两处游标必须是同一个: {body}");

        // 未落盘的两行必须以 gap(not_persisted) **显式**声明，带着自己的 seq 作续传位置。
        let gaps = all_event_data(&body, "gap");
        assert_eq!(gaps.len(), 2, "两行不可回放的行应当各有一条 gap: {body}");
        for (index, gap) in gaps.iter().enumerate() {
            let seq = committed + 1 + index as u64;
            assert_eq!(gap["reason"], "not_persisted", "gap 必须说明是不可回放: {gap}");
            assert_eq!(gap["fromSeq"], seq);
            assert_eq!(gap["toSeq"], seq, "声明丢失之后，续传位置推进到 toSeq: {gap}");
        }
        let last_gap_id = gaps.last().expect("至少一条 gap")["toSeq"].as_u64().expect("toSeq 是数字");

        // 用 gap 的位置重连：**必须允许**（那段已被明确声明为丢失），并且新连接的 meta/snapshot
        // 依旧诚实报 committed（不能因为"客户端声称到 4"就把水位说成 4）。
        let resumed = reqwest::Client::new()
            .get(format!("{base}/v1/jobs/{JOB}/log-view?follow=1"))
            .header("X-Forge-Job-Secret", "secret")
            .header("Last-Event-ID", live_cursor(JOB, watermark.generation, last_gap_id).expect("gap 位置可编码"))
            .send().await.unwrap();
        assert_eq!(resumed.status(), StatusCode::OK, "以已声明丢失的 toSeq 续传必须被允许（不是 400）");
        let resumed_body = resumed.text().await.unwrap();
        let resumed_meta = event_data(&resumed_body, "meta");
        assert_eq!(
            resumed_meta["live"]["lastSeq"], committed,
            "续传连接的 meta 仍必须诚实报可回放水位: {resumed_body}"
        );
    }

    /// reset 的三类游标（与 manager `ca3489b8` 的合同逐条对齐）。同样要求**真分叉 fixture**：
    /// committed=2 / live=4，于是"发 committed"与"发 live"能被分开。
    ///
    /// * `generation_changed` ⇒ committed；
    /// * `file_replaced` ⇒ **新代际合成水位**的 committed（当前 0 ⇒ `null` 游标，语义是
    ///   "丢弃旧游标、按本事件重新取"）——断言落在"合成水位的值"上，不是字面量 0。
    #[tokio::test]
    async fn reset_cursors_follow_the_three_class_contract() {
        const JOB: &str = "job_reset_divergent";
        let log_dir = temp_dir("reset-divergent");
        let registry = Arc::new(crate::exec::logs::LogBroadcastRegistry::new());
        {
            let mut log = JobLog::open(&log_dir, JOB, "secret", &registry, 12).await.unwrap();
            log.append("line-0").await;
            log.append("line-1").await;
            log.append("line-2").await; // 未落盘：live 前进、committed 不动
        }
        let watermark = registry.watermark(JOB).expect("终态必须保留 watermark");
        assert_ne!(watermark.committed_live_seq, watermark.live_seq, "fixture 必须真分叉");
        let base = server(state(log_dir.clone(), registry.clone())).await;
        let client = reqwest::Client::new();

        // ① generation_changed：用一个**代际对不上**的合法游标 ⇒ reset，游标取 committed。
        let stale_generation = live_cursor(JOB, watermark.generation + 1, watermark.committed_live_seq)
            .expect("游标可编码");
        let body = client
            .get(format!("{base}/v1/jobs/{JOB}/log-view?follow=1"))
            .header("X-Forge-Job-Secret", "secret")
            .header("Last-Event-ID", stale_generation)
            .send().await.unwrap().text().await.unwrap();
        let reset = event_data(&body, "reset");
        let done = event_data(&body, "done");
        assert_eq!(reset["reason"], "generation_changed", "代际不匹配应发 generation_changed reset: {body}");
        // 注意：reset 响应里**只有** reset + done（没有 meta/snapshot），所以这里不能拿 meta 比。
        assert_eq!(done["liveCursor"], reset["liveCursor"], "done(reset) 必须与 reset 同一个游标: {body}");
        let reset_cursor = decode_cursor::<LiveCursorPayload>(
            reset["liveCursor"].as_str().expect("generation_changed 的 reset 应有游标"),
            'l',
        ).expect("游标必须可解码");
        assert_eq!(
            reset_cursor.s, watermark.committed_live_seq,
            "generation_changed 的游标必须取可回放水位（{}），不能取写入水位（{}）: {body}",
            watermark.committed_live_seq, watermark.live_seq
        );

        // ② file_replaced：把文件换掉 ⇒ reset，游标取**新代际合成水位**的 committed（当前 0 ⇒ null）。
        let replaced = log_dir.join(format!("{JOB}.log.replaced"));
        tokio::fs::rename(log_dir.join(format!("{JOB}.log")), &replaced).await.unwrap();
        tokio::fs::write(log_dir.join(format!("{JOB}.log")), b"rewritten\n").await.unwrap();
        let body = client
            .get(format!("{base}/v1/jobs/{JOB}/log-view?follow=1"))
            .header("X-Forge-Job-Secret", "secret")
            .header(
                "Last-Event-ID",
                live_cursor(JOB, watermark.generation, watermark.committed_live_seq).expect("游标可编码"),
            )
            .send().await.unwrap().text().await.unwrap();
        let reset = event_data(&body, "reset");
        assert_eq!(reset["reason"], "file_replaced", "文件被外部改写应发 file_replaced reset: {body}");
        assert!(
            reset["beforeCursor"].is_null(),
            "file_replaced 必须丢弃旧历史游标: {body}"
        );
        // 断言落在"新代际合成水位的 committed 值"上：当前实现里那个水位是
        // `{committed_live_seq: 0, live_seq: 0}`，于是游标为 null；将来它前进了这条也要跟着对。
        let synthesized = registry.watermark(JOB).expect("合成水位会被写进 finished 表");
        let expected_cursor = live_cursor(JOB, synthesized.generation, synthesized.committed_live_seq);
        assert_eq!(
            reset["liveCursor"],
            expected_cursor.map_or(serde_json::Value::Null, serde_json::Value::String),
            "file_replaced 的游标必须取【新代际合成水位】的 committed（不是旧水位的任何值）: {body}"
        );
        assert!(
            reset["beforeCursor"].is_null() && reset["liveCursor"].is_null(),
            "当前实现里合成水位的 committed 是 0 ⇒ 两个游标都是 null（语义：丢弃旧游标、重新取）: {body}"
        );
    }

    /// 【行为修复：只剩 sidecar 时，同代 `Last-Event-ID` 不得被误判 400】
    ///
    /// 终态表淘汰 / runner 重启后 registry 不认识这个 job，重建水位恒为 0；而 EventSource
    /// 每次重连都会**自动带上 last event id**（`s > 0`）——按"超过 live 水位就 400"处理会把
    /// **合法续传**打掉（真机表现：浏览器自动重连被拒，日志窗口停在原处不再前进，且没有任何
    /// 东西报错）。现在这一格改为 `reset(cursor_expired)` + done：语义是"你的游标不可用了，
    /// 按本事件重取窗口"，客户端重开而不是被拒。
    ///
    /// 同一条测试里放**正对照**：同一个 cursor 打给**认识这个 job 的 registry** 仍必须 400
    /// ——否则"永不 400"这种更笨的实现也会过（§㊸：先问有没有更笨的实现也能通过这条验收）。
    #[tokio::test]
    async fn same_generation_cursor_is_reset_when_only_the_sidecar_knows_the_job() {
        let log_dir = temp_dir("cursor-sidecar-only");
        let writing = Arc::new(crate::exec::logs::LogBroadcastRegistry::new());
        {
            let mut log = JobLog::open(&log_dir, "job_cursor_sidecar", "secret", &writing, u64::MAX).await.unwrap();
            log.append("one").await;
            log.append("two").await;
        }
        let generation = crate::exec::logs::load_generation(&log_dir, "job_cursor_sidecar").await.unwrap();
        // 3 > 本次写过的 2 行 ⇒ 在"水位已知"的 registry 眼里这是**未来** cursor；在"只剩 sidecar"
        // 那一格，重建水位是 0，同一个 cursor 则是本机续传的常态。
        let cursor = live_cursor("job_cursor_sidecar", generation, 3).unwrap();

        let client = reqwest::Client::new();
        // ① 只剩 sidecar：陌生 registry（= 终态表淘汰 / runner 重启后的内存状态）
        let restarted = Arc::new(crate::exec::logs::LogBroadcastRegistry::new());
        assert!(
            restarted.watermark("job_cursor_sidecar").is_none(),
            "这一格的前提必须是 registry 不认识这个 job，否则测的就不是这条路径"
        );
        let base = server(state(log_dir.clone(), restarted)).await;
        let response = client
            .get(format!("{base}/v1/jobs/job_cursor_sidecar/log-view?follow=1"))
            .header("X-Forge-Job-Secret", "secret")
            .header("Last-Event-ID", cursor.clone())
            .send().await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "只剩 sidecar 时同代续传不得被拒（EventSource 会自动带 last event id）"
        );
        let body = response.text().await.unwrap();
        assert!(body.contains("\"reason\":\"cursor_expired\""), "必须显式要求重取窗口，不能静默: {body}");
        assert!(body.contains("event: done"), "reset 之后必须收尾，不能把流挂着: {body}");
        assert!(!body.contains("event: batch"), "游标不可用时不得假装已接上实时流: {body}");

        // ② 正对照：水位**已知**时，同一个 cursor 仍必须 400。
        let known = server(state(log_dir, writing)).await;
        let future = client
            .get(format!("{known}/v1/jobs/job_cursor_sidecar/log-view?follow=1"))
            .header("X-Forge-Job-Secret", "secret")
            .header("Last-Event-ID", cursor)
            .send().await.unwrap();
        assert_eq!(
            future.status(),
            StatusCode::BAD_REQUEST,
            "水位已知时超越上界仍是 400（否则这条测试会被'永不 400'的实现骗过）"
        );
    }

    #[tokio::test]
    async fn wrong_job_and_future_live_cursor_are_rejected() {
        let log_dir = temp_dir("cursor");
        let registry = Arc::new(crate::exec::logs::LogBroadcastRegistry::new());
        {
            let mut log = JobLog::open(&log_dir, "job_cursor", "secret", &registry, u64::MAX).await.unwrap();
            log.append("one").await;
        }
        let generation = crate::exec::logs::load_generation(&log_dir, "job_cursor").await.unwrap();
        let base = server(state(log_dir, registry.clone())).await;
        let client = reqwest::Client::new();
        let wrong_cursor = history_cursor("other-job", generation, 0);
        let wrong = client.get(format!("{base}/v1/jobs/job_cursor/log-view?follow=1&before={wrong_cursor}"))
            .header("X-Forge-Job-Secret", "secret").send().await.unwrap();
        assert_eq!(wrong.status(), StatusCode::BAD_REQUEST);
        let future = client.get(format!("{base}/v1/jobs/job_cursor/log-view?follow=1"))
            .header("X-Forge-Job-Secret", "secret")
            .header("Last-Event-ID", live_cursor("job_cursor", generation, 99).unwrap())
            .send().await.unwrap();
        assert_eq!(future.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn replaced_file_emits_reset_and_long_nul_line_stays_frame_bounded() {
        let log_dir = temp_dir("replace-long");
        let registry = Arc::new(crate::exec::logs::LogBroadcastRegistry::new());
        {
            let mut log = JobLog::open(&log_dir, "job_replace", "secret", &registry, u64::MAX).await.unwrap();
            log.append("old").await;
        }
        let path = log_dir.join("job_replace.log");
        let base = server(state(log_dir.clone(), registry)).await;
        let first = reqwest::Client::new().get(format!("{base}/v1/jobs/job_replace/log-view?follow=0"))
            .header("X-Forge-Job-Secret", "secret").send().await.unwrap().text().await.unwrap();
        let replaced = log_dir.join("job_replace.log.replaced");
        tokio::fs::rename(&path, &replaced).await.unwrap();
        tokio::fs::write(&path, b"new\n").await.unwrap();
        let second = reqwest::Client::new().get(format!("{base}/v1/jobs/job_replace/log-view?follow=0"))
            .header("X-Forge-Job-Secret", "secret").send().await.unwrap().text().await.unwrap();
        assert!(first.contains("event: meta") && second.contains("event: snapshot") && second.contains("new"), "fresh 文件替换必须读取新内容: first={first} second={second}");
        let long = vec![0_u8; 600 * 1024];
        tokio::fs::write(&path, long).await.unwrap();
        let response = reqwest::Client::new().get(format!("{base}/v1/jobs/job_replace/log-view?follow=0"))
            .header("X-Forge-Job-Secret", "secret").send().await.unwrap();
        let bytes = response.bytes().await.unwrap();
        assert!(bytes.len() < MAX_SNAPSHOT_FRAME_BYTES + 1024, "snapshot SSE frame 必须有界: {}", bytes.len());
        assert!(String::from_utf8_lossy(&bytes).contains("\"omitted\":true"));
    }

    #[tokio::test]
    async fn atomic_rename_after_initial_snapshot_uses_new_file_for_fresh_request() {
        let log_dir = temp_dir("atomic-after-snapshot");
        let registry = Arc::new(crate::exec::logs::LogBroadcastRegistry::new());
        {
            let mut log = JobLog::open(&log_dir, "job_atomic_after", "secret", &registry, u64::MAX).await.unwrap();
            log.append("old-line-1").await;
            log.append("old-line-2").await;
        }
        let path = log_dir.join("job_atomic_after.log");
        let base = server(state(log_dir.clone(), registry.clone())).await;
        let first = reqwest::Client::new().get(format!("{base}/v1/jobs/job_atomic_after/log-view?follow=0"))
            .header("X-Forge-Job-Secret", "secret").send().await.unwrap().text().await.unwrap();
        assert!(first.contains("old-line-2"));
        let replaced = log_dir.join("job_atomic_after.log.replaced");
        tokio::fs::rename(&path, &replaced).await.unwrap();
        let new_contents = "new-line-1\nnew-line-2\n".to_string();
        tokio::fs::write(&path, new_contents).await.unwrap();
        let fresh = reqwest::Client::new().get(format!("{base}/v1/jobs/job_atomic_after/log-view?follow=0"))
            .header("X-Forge-Job-Secret", "secret").send().await.unwrap().text().await.unwrap();
        assert!(fresh.contains("new-line-2"), "atomic rename 后 fresh 请求必须读取新文件: {fresh}");
        assert!(!fresh.contains("old-line-2"), "atomic rename 后 fresh 请求不能沿用旧 snapshot");
    }

    #[tokio::test]
    async fn same_inode_ftruncate_fresh_snapshot_keeps_tail_and_old_cursor_resets() {
        let log_dir = temp_dir("same-inode");
        let registry = Arc::new(crate::exec::logs::LogBroadcastRegistry::new());
        {
            let mut log = JobLog::open(&log_dir, "job_same_inode", "secret", &registry, u64::MAX).await.unwrap();
            log.append("old").await;
        }
        let path = log_dir.join("job_same_inode.log");
        let old_contents = (0..1_200).map(|index| format!("old-{index}" )).collect::<Vec<_>>().join("\n") + "\n";
        tokio::fs::write(&path, old_contents.as_bytes()).await.unwrap();
        let base = server(state(log_dir.clone(), registry.clone())).await;
        let first = reqwest::Client::new().get(format!("{base}/v1/jobs/job_same_inode/log-view?follow=0"))
            .header("X-Forge-Job-Secret", "secret").send().await.unwrap().text().await.unwrap();
        assert!(first.contains("event: snapshot"), "首次 rewrite fresh 响应缺 snapshot: {first}");
        let old_snapshot = event_data(&first, "snapshot");
        let old_cursor = old_snapshot["beforeCursor"].as_str().expect("旧 snapshot 必须有 beforeCursor").to_string();

        let new_contents = (0..1_300).map(|index| format!("new-{index}" )).collect::<Vec<_>>().join("\n") + "\nfixed-tail-中文🙂-same-inode";
        let mut rewritten = std::fs::OpenOptions::new().write(true).truncate(true).open(&path).unwrap();
        use std::io::Write;
        rewritten.write_all(new_contents.as_bytes()).unwrap();
        rewritten.flush().unwrap();
        drop(rewritten);
        let stale = reqwest::Client::new().get(format!("{base}/v1/jobs/job_same_inode/log-view?follow=0&before={}", old_cursor))
            .header("X-Forge-Job-Secret", "secret").send().await.unwrap().text().await.unwrap();
        assert!(stale.contains("event: reset"), "同 inode rewrite 后旧 cursor 必须 reset: {stale}");
        let fresh = reqwest::Client::new().get(format!("{base}/v1/jobs/job_same_inode/log-view?follow=0"))
            .header("X-Forge-Job-Secret", "secret").send().await.unwrap().text().await.unwrap();
        assert!(fresh.contains("fixed-tail-中文🙂-same-inode"), "fresh 同 inode 重写必须保留尾串: {fresh}");
        assert!(!fresh.contains("event: reset"), "无 cursor 的 fresh 请求应重建水位后返回 snapshot");

        let active_dir = temp_dir("same-inode-active");
        let active_registry = Arc::new(crate::exec::logs::LogBroadcastRegistry::new());
        let mut active_log = JobLog::open(&active_dir, "job_active_append", "secret", &active_registry, u64::MAX).await.unwrap();
        active_log.append("first").await;
        let active_base = server(state(active_dir, active_registry.clone())).await;
        let first = reqwest::Client::new().get(format!("{active_base}/v1/jobs/job_active_append/log-view?follow=0"))
            .header("X-Forge-Job-Secret", "secret").send().await.unwrap().text().await.unwrap();
        assert!(!first.contains("event: reset"), "正常 active append 不应触发 rewrite reset: {first}");
        active_log.append("second").await;
        let second = reqwest::Client::new().get(format!("{active_base}/v1/jobs/job_active_append/log-view?follow=0"))
            .header("X-Forge-Job-Secret", "secret").send().await.unwrap().text().await.unwrap();
        // ⚠️ 这条断言曾经**不打印响应体**（`assert!(a && b)`），于是 2026-09-14 它在全量并行跑时
        // 红过一次之后，两半里到底是"漏了 second"还是"发了 reset"无从判断——§㊺：探针必须同时
        // 打出**原始事实**与结论，只打结论等于坏了自己还不知道。两半拆开、各自带 body。
        assert!(
            count_text_body(&second, "second") > 0,
            "active append 之后的 fresh 请求必须能看到第二行: {second}"
        );
        assert!(!second.contains("event: reset"), "正常 active append 不应触发 reset: {second}");
        drop(active_log);
    }

    /// 【task B-1：终态表淘汰之后，截断状态必须还在】
    ///
    /// 截断状态**只由 writer 知道**（`written >= max_bytes`），它不在日志文件内容里，而内存水位
    /// 是**有界**的（`FINISHED_WATERMARK_CAPACITY` 淘汰最旧）⇒ 淘汰之后 registry 对这个 job
    /// 一无所知，只能从磁盘 sidecar 重建水位。此前 sidecar 没存这一位，重建只能填
    /// `truncated: false` ⇒ **被截断的日志对客户端报成"未截断"**，把不完整当完整显示且不报错。
    ///
    /// 断言对准**下游读数**（`meta.retention.truncated`），不是"sidecar 里有没有那个字段"——
    /// 字段存了但没人用，与没存这件事在用户视角完全一样。
    #[tokio::test]
    async fn retention_truncated_survives_registry_eviction() {
        let log_dir = temp_dir("truncated-eviction");
        let registry = Arc::new(crate::exec::logs::LogBroadcastRegistry::new());
        {
            // 上限 12 字节、写 6 行（每行 6 字节）⇒ 必然到上限并截断。
            let mut log = JobLog::open(&log_dir, "job_trunc_evict", "secret", &registry, 12).await.unwrap();
            for i in 0..6 {
                log.append(&format!("line{i}")).await;
            }
        }
        // 先证明"淘汰真的发生了"：否则这条测试可能在一个根本没被触发的路径上通过（§㊸ 的同族
        // ——必须确认我制造的条件真的成立，而不是"看起来像"）。
        registry.clear_finished_watermark("job_trunc_evict");
        assert!(
            registry.watermark("job_trunc_evict").is_none(),
            "淘汰必须真的生效，否则这条测试什么也没测到"
        );

        let base = server(state(log_dir, registry)).await;
        let body = reqwest::Client::new()
            .get(format!("{base}/v1/jobs/job_trunc_evict/log-view?follow=0"))
            .header("X-Forge-Job-Secret", "secret")
            .send().await.unwrap().text().await.unwrap();
        let meta = event_data(&body, "meta");
        assert_eq!(
            meta["retention"]["truncated"], true,
            "终态表淘汰后必须从 sidecar 恢复截断状态，不能报成未截断: {body}"
        );
    }

    /// 【task B-2：runner 重启之后，截断状态必须还在】
    ///
    /// 与上一条的区别是"registry 完全换了一份"（进程重启的模型：内存水位全没了，磁盘还在）。
    /// 两条都要，因为它们走的是同一个重建分支但**前提不同**：上一条是同一进程内的有界表淘汰，
    /// 这一条是跨进程——后者才是真实生产里最常见的形态（runner 升级/重启后用户点开旧 job 日志）。
    #[tokio::test]
    async fn retention_truncated_survives_runner_restart() {
        let log_dir = temp_dir("truncated-restart");
        {
            let registry = Arc::new(crate::exec::logs::LogBroadcastRegistry::new());
            let mut log = JobLog::open(&log_dir, "job_trunc_restart", "secret", &registry, 12).await.unwrap();
            for i in 0..6 {
                log.append(&format!("line{i}")).await;
            }
            // **正对照**（§㊸）：同一台"重启前的 runner"上再写一个**没到上限**的 job。
            // 没有它，一个把 `truncated` 写死成 `true` 的实现也能通过上面那条断言——
            // 而"永远报已截断"正是最容易顺手写出来的错误实现（它与"永远报未截断"一样错）。
            let mut plain = JobLog::open(&log_dir, "job_plain_restart", "secret", &registry, u64::MAX).await.unwrap();
            plain.append("short").await;
        } // 这个 registry 随作用域消失 = 重启前的进程

        // 全新 registry：不认识这些 job（= 进程重启后的内存状态）。
        let restarted = Arc::new(crate::exec::logs::LogBroadcastRegistry::new());
        assert!(restarted.watermark("job_trunc_restart").is_none(), "重启后的 registry 必须是空的");
        let base = server(state(log_dir, restarted)).await;
        let client = reqwest::Client::new();
        let read = async |job: &str| {
            client
                .get(format!("{base}/v1/jobs/{job}/log-view?follow=0"))
                .header("X-Forge-Job-Secret", "secret")
                .send().await.unwrap().text().await.unwrap()
        };
        let truncated_body = read("job_trunc_restart").await;
        assert_eq!(
            event_data(&truncated_body, "meta")["retention"]["truncated"], true,
            "runner 重启后必须从 sidecar 恢复截断状态，不能报成未截断: {truncated_body}"
        );
        let plain_body = read("job_plain_restart").await;
        assert_eq!(
            event_data(&plain_body, "meta")["retention"]["truncated"], false,
            "没到上限的日志不得被报成已截断（正对照：挡住把 truncated 写死成 true 的实现）: {plain_body}"
        );
    }

    /// 【C1 跨模块 · 报告面】早退路径必须如实上报 `executionStats.logTruncated`，并配 `cap` 给足的
    /// **正对照**（否则"true"可能只是被写死，§㊸）。
    ///
    /// 与读者面**分成两条测试**：字段断言一旦在上游 panic，会把同一测试里读者侧的断言整段遮住
    /// ——"读者面没红"与"读者面根本没跑到"在输出上完全同形（§107：报结论前先看红在哪一条上）。
    #[tokio::test]
    async fn c1_early_return_result_reports_the_real_log_truncated_field() {
        let job_id = "job_c1_early_field";
        // cap=8：早退时写进第一行人话原因（几十字节）就必然越过上限。
        let (body, log_dir, _registry) =
            crate::exec::tests::run_early_return_with_shared_log_context(8, job_id).await;
        let result: serde_json::Value = serde_json::from_str(&body).expect("/result 应当是合法 JSON");
        assert_eq!(result["status"], "failed", "缺 command 的早退必须是 failed: {result}");
        assert_eq!(
            result["executionStats"]["logTruncated"], true,
            "cap=8 时早退路径必须如实上报 logTruncated=true: {result}"
        );

        // 正对照：同一条早退路径、cap 给足 ⇒ 必须是 false。
        let (body, log_dir_uncapped, _registry_uncapped) =
            crate::exec::tests::run_early_return_with_shared_log_context(u64::MAX, "job_c1_early_field_uncapped").await;
        let result: serde_json::Value = serde_json::from_str(&body).expect("/result 应当是合法 JSON");
        assert_eq!(
            result["executionStats"]["logTruncated"], false,
            "cap 给足时报 true 说明上个断言可能是写死的: {result}"
        );

        for dir in [log_dir, log_dir_uncapped] {
            let _ = std::fs::remove_dir_all(dir.parent().expect("log_dir 应当有父目录"));
        }
    }

    /// 【C1 跨模块 · 读者面】**同一个现场**（exec 跑完的 `log_dir` + **跑这次执行用的那一个**
    /// registry）上，log-view 读者必须：不把正常收尾读成文件替换、报对 retention、看得见早退原因。
    ///
    /// 🔴 请求**带一个有效的 `before` 游标**，这条测试才有判别力：`file_replaced` 只在请求方
    /// 带游标时才发事件（`get_log_view` 那条分支是 `if query.before.is_some() || resume_cursor.is_some()`）
    /// ——不带游标时，即使判定成外部改写也只是静默重建，观察不到。所以"无 reset"**不是**一条
    /// 无判别力的症状断言：把 `finalize_watermark_file_token` 那一行跳过（watermark 里留着
    /// **开档时的** mtime，与收尾后的文件不符），这条请求就会收到 `reset(file_replaced)`。
    ///
    /// 🔴 必须用**同 registry**：`is_external_rewrite(watermark, …)` 第一件事就是
    /// `watermark.is_some_and(…)`，空 registry 下它恒假 ⇒ "没有 reset"这条断言**不可能红**
    /// （它所依赖的判定根本没走到）。同 registry 让读者拿到 writer 留下的终态水位，
    /// token（identity + mtime）这一维才真的被验到。
    /// ⚠️ sidecar / 终态表淘汰 / runner 重启那一维**不在本测试**：由
    /// `retention_truncated_survives_registry_eviction` 与 `retention_truncated_survives_runner_restart` 承担。
    #[tokio::test]
    async fn c1_early_return_log_view_reader_sees_reason_and_no_false_reset() {
        let job_id = "job_c1_early_reader";
        let (body, log_dir, registry) =
            crate::exec::tests::run_early_return_with_shared_log_context(8, job_id).await;

        // 现场自证：writer 留下的终态水位必须记着这次截断过（读者面读的就是它）。
        // 本测试**不**依赖 `body`：报告面由上面那条测试负责，两条互不遮蔽。
        assert!(
            registry.watermark(job_id).is_some_and(|watermark| watermark.truncated),
            "现场自证失败：writer 的终态水位没记着截断，读者面的断言会失去意义"
        );
        let _ = body;

        // 有效历史游标：代际取磁盘 sidecar（writer 已收尾，sidecar 已是终态值），偏移取文件长度。
        let generation_before = crate::exec::logs::load_generation(&log_dir, job_id).await.unwrap();
        let file_len = std::fs::metadata(log_dir.join(format!("{job_id}.log"))).expect("job 日志应当存在").len();
        let before = history_cursor(job_id, generation_before, file_len);

        let base = server(state(log_dir.clone(), registry.clone())).await;
        let view = reqwest::Client::new()
            .get(format!("{base}/v1/jobs/{job_id}/log-view?follow=0&before={before}"))
            .header("X-Forge-Job-Secret", "test-secret")
            .send().await.unwrap().text().await.unwrap();
        let generation_after = crate::exec::logs::load_generation(&log_dir, job_id).await.unwrap();

        // ① token 维（判别力由"跳过 finalize_watermark_file_token"的 mutation 提供）：
        //    收尾刷新过的 file token 与文件同代 ⇒ 不得报外部改写。
        //    ⚠️ 同一次误判有**两个面**，这里把状态面一起打进断言消息：带游标时它表现为
        //    `reset(file_replaced)` 事件（下面这条），不带游标时那个事件被抑制（见下一条测试）
        //    ——只报"事件面"会把同一个问题的另一半说成不存在（§㉞：同一事实各路径说法要一致）。
        assert!(
            !view.contains("event: reset"),
            "带游标的请求不得把正常收尾读成文件替换（watermark 的 identity/mtime 与文件同代；\
             同一次误判的状态面 generation {generation_before} → {generation_after}）: {view}"
        );
        // ② retention 维（同一份水位，与报告面互为独立来源）。
        assert_eq!(
            event_data(&view, "meta")["retention"]["truncated"], true,
            "log-view 的 meta 必须报 retention 已截断（与报告面相反就是用户可见的不一致）: {view}"
        );
        // ③ 快照里必须有人话原因（判别力由"替换早退 append 文案"的 mutation 提供）。
        let snapshot = event_data(&view, "snapshot");
        let lines = snapshot["lines"].as_array().expect("snapshot.lines 应当是数组");
        let text = lines.iter().filter_map(|line| line["text"].as_str()).collect::<Vec<_>>().join("\n");
        assert!(
            text.contains("缺少非空 command"),
            "快照里必须有人话原因（用户点开日志要能看出为什么没跑）: {view}"
        );
        // ④ 代际维：这次请求也不得推进代际（① 在带游标条件下已由事件面覆盖，这条是状态面的
        //    同一事实；不带游标的完整覆盖在下一条测试里，那里事件面被抑制、只剩这一面可观测）。
        assert_eq!(
            generation_after, generation_before,
            "读者请求不得推进代际（同一误判的状态面；事件面见 ①）: {view}"
        );

        // ⑤ 读者面**正对照**：同一条早退路径、cap 给足 ⇒ `retention.truncated` 必须是 false。
        //    没有它，"true"可能只是被写死（§㊸：更笨的实现也能通过）；请求同样带**有效 before**
        //    游标，保证两次请求走的是同一条读路径（只是这一格不触达上限）。
        let uncapped_job = "job_c1_early_reader_uncapped";
        let (_body, log_dir_uncapped, registry_uncapped) =
            crate::exec::tests::run_early_return_with_shared_log_context(u64::MAX, uncapped_job).await;
        let generation_uncapped = crate::exec::logs::load_generation(&log_dir_uncapped, uncapped_job).await.unwrap();
        let len_uncapped = std::fs::metadata(log_dir_uncapped.join(format!("{uncapped_job}.log"))).expect("job 日志应当存在").len();
        let before_uncapped = history_cursor(uncapped_job, generation_uncapped, len_uncapped);
        let base_uncapped = server(state(log_dir_uncapped.clone(), registry_uncapped.clone())).await;
        let view_uncapped = reqwest::Client::new()
            .get(format!("{base_uncapped}/v1/jobs/{uncapped_job}/log-view?follow=0&before={before_uncapped}"))
            .header("X-Forge-Job-Secret", "test-secret")
            .send().await.unwrap().text().await.unwrap();
        assert_eq!(
            event_data(&view_uncapped, "meta")["retention"]["truncated"], false,
            "cap 给足时读者面必须报未截断（正对照：挡住把 truncated 写死成 true 的实现）: {view_uncapped}"
        );
        assert!(
            !view_uncapped.contains("event: reset"),
            "正对照同样不得报文件替换（说明上面那条 no-reset 不是'没走到'而是真的没误判）: {view_uncapped}"
        );

        let _ = std::fs::remove_dir_all(log_dir.parent().expect("log_dir 应当有父目录"));
        let _ = std::fs::remove_dir_all(log_dir_uncapped.parent().expect("log_dir 应当有父目录"));
    }

    /// 【C1 跨模块 · 读者面续】一次**不带游标**的正常早退读者请求，不得**静默**推进代际。
    ///
    /// 为什么必须单独一条：`file_replaced` 的 reset 事件只在请求方带游标时才发（`get_log_view`：
    /// `if query.before.is_some() || resume_cursor.is_some()`）⇒ 不带游标时"没收到 reset"这条观察
    /// **分不开**"没有误判"和"误判了但事件被抑制"。能分开两者的只有**磁盘上的代际本身**。
    /// 也就是说这一格证的是**全称命题**（"整次请求都没推进代际"），所以判据取终值而不是瞬时事件
    /// ——正是 §105 要的形态：轮询事件证不了"从未发生"，终值可以。
    #[tokio::test]
    async fn c1_early_return_log_view_reader_without_cursor_does_not_silently_bump_generation() {
        let job_id = "job_c1_early_reader_state";
        let (_body, log_dir, registry) =
            crate::exec::tests::run_early_return_with_shared_log_context(8, job_id).await;
        assert!(
            registry.watermark(job_id).is_some_and(|watermark| watermark.truncated),
            "现场自证失败：writer 的终态水位没记着截断，读者面的断言会失去意义"
        );

        let generation_before = crate::exec::logs::load_generation(&log_dir, job_id).await.unwrap();
        let base = server(state(log_dir.clone(), registry.clone())).await;
        let view = reqwest::Client::new()
            .get(format!("{base}/v1/jobs/{job_id}/log-view?follow=0"))
            .header("X-Forge-Job-Secret", "test-secret")
            .send().await.unwrap().text().await.unwrap();
        let generation_after = crate::exec::logs::load_generation(&log_dir, job_id).await.unwrap();

        // 原始事实与结论并排：代际的 before/after 必须同时出现在失败输出里（§㊺）。
        assert_eq!(
            generation_after, generation_before,
            "不带游标时 reset 事件被抑制，静默推进代际在这里是**唯一**可观测面：\
             generation {generation_before} → {generation_after}, body={view}"
        );
        assert_eq!(
            event_data(&view, "meta")["generation"], generation_before.to_string(),
            "响应里的 generation 必须与磁盘同代: {view}"
        );

        let _ = std::fs::remove_dir_all(log_dir.parent().expect("log_dir 应当有父目录"));
    }
}