//! 日志：`GET /v1/jobs/:id/logs`（docs/runner/02-API设计.md「日志（X-Forge-Job-Secret）」，
//! 规格已定稿，team-lead 授权补的这批——T10 曾明确砍掉 SSE 对外这条，见 `exec/logs.rs`
//! 文件头）。
//!
//! 鉴权跟产物下载（`jobs.rs::get_artifact`）同一个模型（`X-Forge-Job-Secret` 本地字符串
//! 比对，零外部依赖），但**真相来源不同**：产物清单只在构建**成功**那一刻落盘，日志密钥在
//! `JobLog::open()`（构建刚开始，`exec/logs.rs`）就落盘——这样日志端点在构建还在跑、或者
//! 失败/取消收尾之后都能鉴权成功，产物端点没有这个需求（失败构建没有产物可下载）。
//!
//! 事件：`log`，`data:{"seq":187,"line":"..."}`，`id:187`（SSE 标准字段，seq 即行号，1 起）。
//! `Last-Event-ID` 续传：从文件对应行开始回放，追平后切到 `LogBroadcastRegistry` 的实时
//! 广播；`?raw=1`：非 SSE，整文件下载。

use std::convert::Infallible;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures_util::stream::{self, Stream};
use serde::Deserialize;
use tokio::io::AsyncBufReadExt;
use tokio::sync::broadcast;
use tokio_util::io::ReaderStream;

use crate::exec::logs::LogLine;

use super::AppState;
use super::jobs::JobSecretHeader;
use crate::services::error::ServiceError;

#[derive(Debug, Deserialize, Default)]
pub(crate) struct LogsQuery {
    /// `?raw=1`——存在即真，值本身不重要（`Option<String>` 而不是 `bool`：查询参数缺省时
    /// serde 需要 `Option`，`?raw=1`/`?raw=true`/`?raw=` 都能落进 `Some(..)`，不必纠结
    /// 精确解析成 `bool`，这条判据只关心"这个 key 出没出现"）。
    #[serde(default)]
    pub(crate) raw: Option<String>,
    /// `?tail=N`——只在 `raw` 一起给的时候有意义：只返回日志文件尾部 N 行，不把全量正文
    /// 传回客户端（#80，`forge logs --tail N` 之前拉全量再本地取尾，大日志场景浪费网络）。
    #[serde(default)]
    pub(crate) tail: Option<usize>,
}

pub(crate) async fn get_logs(
    Path(job_id): Path<String>,
    JobSecretHeader(secret): JobSecretHeader,
    Query(query): Query<LogsQuery>,
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
) -> Result<Response, ServiceError> {
    // 鉴权下沉到 LogService（load 密钥 + 比对，先查密钥文件再比对，统一前置顺序）。
    state.services.logs.verify_secret(&job_id, secret.as_deref()).await?;

    if query.raw.is_some() {
        // 打开 `.log` 文件下沉到 LogService（含"密钥在但文件不在"的错误处理）；tail 截断和
        // response 组装是 HTTP 适配职责。
        let file = state.services.logs.open_raw(&job_id).await?;
        return raw_download(file, &job_id, query.tail).await;
    }

    let last_event_id = headers.get("last-event-id").and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
    // Last-Event-ID: 186 → 从 seq=187 起（该行还没发给这个客户端）；没有这个头 → 全量回放
    // （首次连接），from_seq=1。
    let from_seq = last_event_id.map(|id| id.saturating_add(1)).unwrap_or(1);

    // 【顺序很关键】先订阅 broadcast，再读历史文件——避免"读文件"和"订阅"之间的窗口期里
    // 写入的行被两头都漏掉。窗口期内写的行会同时出现在"历史读取的尾部"和"订阅到的前几条"
    // 里，靠 seq 去重（下面 `build_stream` 的 `last_seq` 过滤），不会重复推给客户端。
    let subscription = state.services.logs.subscribe(&job_id, from_seq).await?;
    let stream = build_stream(subscription.historical, subscription.receiver);
    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(std::time::Duration::from_secs(15)).text("ping")).into_response())
}

/// 历史回放 + 实时 tail 拼成一条流：历史部分由逐行 reader 提供，避免在建连时把整份
/// `.log` 读进 `Vec`。`receiver` 为 `None`（job 已终态、注册表已摘除）时，历史读完后直接
/// 发 `done` 收尾；旧 SSE 的事件格式和 seq 语义保持不变。
fn build_stream(
    historical: Option<crate::exec::log_reader::SequentialLogReader>,
    receiver: Option<broadcast::Receiver<LogLine>>,
) -> impl Stream<Item = Result<Event, Infallible>> {
    stream::unfold(
        (historical, receiver, 0_u64, false),
        |(historical, receiver, last_seq, done)| async move {
            if done {
                return None;
            }

            if let Some(mut reader) = historical {
                match reader.next_line().await {
                    Ok(Some((seq, line))) => {
                        let event = to_event(&LogLine { seq, line });
                        return Some((Ok(event), (Some(reader), receiver, seq, false)));
                    }
                    Ok(None) => {
                        // 历史已读完，下面同一个状态机继续消费 live；不会为每行创建一个
                        // 全文件 Vec，也不会在历史与 live 之间打开第二个订阅窗口。
                    }
                    Err(error) => {
                        tracing::error!(error = %error, "旧 SSE 历史日志读取失败，提前收尾");
                        return Some((Ok(done_event()), (None, None, last_seq, true)));
                    }
                }
            }

            let Some(mut rx) = receiver else {
                // job 早已终态、注册表里没有它——历史回放就是全部了，直接收尾。
                return Some((Ok(done_event()), (None, None, last_seq, true)));
            };
            loop {
                match rx.recv().await {
                    Ok(line) => {
                        if line.seq <= last_seq {
                            // 跟历史回放段重叠的行（订阅时机早于文件读取完成，见 get_logs 的
                            // 顺序注释）——已经发过了，跳过不重复推。
                            continue;
                        }
                        let event = to_event(&line);
                        return Some((Ok(event), (None, Some(rx), line.seq, false)));
                    }
                    // 旧 SSE 的兼容语义保持不变：broadcast 落后时跳过，客户端仍可用
                    // Last-Event-ID 重连从文件补读。新 log-view 协议另行发 gap/reset。
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    // sender 被 drop（`JobLog::drop` 摘除了这个 job_id）——这次执行不会再有
                    // 新日志了，收尾。
                    Err(broadcast::error::RecvError::Closed) => {
                        return Some((Ok(done_event()), (None, None, last_seq, true)));
                    }
                }
            }
        },
    )
}

fn to_event(line: &LogLine) -> Event {
    Event::default()
        .event("log")
        .id(line.seq.to_string())
        .data(serde_json::json!({"seq": line.seq, "line": line.line}).to_string())
}

/// `done` 事件的 payload 留空——这条端点只管日志有没有更多行，job 的最终状态（succeeded/
/// failed/...）由 manager 侧 `/api/jobs/:id/events`（另一条完全独立的 SSE）负责，两者不是
/// 同一份协议，这里不重复携带状态信息。
fn done_event() -> Event {
    Event::default().event("done").data("{}")
}

async fn raw_download(file: tokio::fs::File, job_id: &str, tail: Option<usize>) -> Result<Response, ServiceError> {

    // #80：`?tail=N` 只返回尾部 N 行——流式读文件、内存只留最后 N 行（`VecDeque` 环形缓冲），
    // 网络只发这 N 行。磁盘 I/O 仍是全量，但那是本地廉价操作；真正的大头（把全量正文传回
    // 客户端）被省掉了。`n == 0` 显式表示"一行都不要"。
    if let Some(n) = tail {
        // 不用 `VecDeque::with_capacity(n)`——`n` 来自未校验的 `?tail=N`，`--tail 1000000000`
        // 会让它前置尝试 ~24GB 分配（capacity overflow panic / OOM），干掉正在跑构建的 runner
        // 进程。`new()` 增量扩容，内存仍被 min(n, 实际行数) 约束（实际行数受 max_log_bytes
        // 512MiB 封顶），没有前置大额分配。
        let mut ring: std::collections::VecDeque<String> = std::collections::VecDeque::new();
        let reader = tokio::io::BufReader::new(file);
        let mut lines = reader.lines();
        while let Some(line) = lines.next_line().await.map_err(|e| ServiceError::io(anyhow::Error::new(e).context("读日志文件失败")))? {
            if n > 0 {
                if ring.len() == n {
                    ring.pop_front();
                }
                ring.push_back(line);
            }
        }
        let mut out = String::new();
        for line in ring {
            out.push_str(&line);
            out.push('\n');
        }
        return Ok(raw_text_response(&out, job_id));
    }

    let body = Body::from_stream(ReaderStream::new(file));
    let mut response = Response::new(body);
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
    let disposition = format!("attachment; filename=\"{job_id}.log\"");
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&disposition).unwrap_or_else(|_| HeaderValue::from_static("attachment")),
    );
    Ok(response)
}

/// 给 `?tail=N` 分支拼一个 `text/plain` + `Content-Disposition` 的整段文本响应（全量下载走的是
/// 下面 `ReaderStream` 流式那条、头 inline 设置，没有共用这个函数——两段刻意分开，避免为了
/// "共享三行头设置"把流式和无界内存的整段缓冲耦合在一起）。
fn raw_text_response(text: &str, job_id: &str) -> Response {
    let mut response = Response::new(Body::from(text.to_string()));
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
    let disposition = format!("attachment; filename=\"{job_id}.log\"");
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&disposition).unwrap_or_else(|_| HeaderValue::from_static("attachment")),
    );
    response
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use axum::Router;
    use axum::routing::get;

    use crate::exec::logs::{self, JobLog};
    use crate::exec::new_active_jobs;
    use crate::gitbase::GitRepoStore;
    use crate::mgr::ManagerClient;
    use crate::sync::WorkspaceStore;

    use super::super::ProjectAuth;
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("forge-runner-test-logs-api-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    async fn test_state(log_dir: PathBuf, log_broadcast: Arc<logs::LogBroadcastRegistry>) -> Arc<AppState> {
        let workspace_root = temp_dir("ws-unused");
        let mgr = Arc::new(ManagerClient::new("http://127.0.0.1:1".to_string()));
        let runner_token = Arc::new("test-runner-token".to_string());
        Arc::new(AppState {
            runner_id: "run_logstest0000000".to_string(),
            epoch: 1,
            max_concurrent: 1,
            active_jobs: new_active_jobs(),
            workspace_root: workspace_root.clone(),
            manager_reachable: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            project_auth: ProjectAuth::new(mgr.clone(), runner_token.clone()),
            services: Arc::new(crate::services::Services::new(Arc::new(crate::services::ServiceContext {
                runner_id: "run_logstest0000000".to_string(),
                workspace_store: Arc::new(WorkspaceStore::new(workspace_root.clone())),
                git_repos: Arc::new(GitRepoStore::new(workspace_root.clone())),
                mgr,
                runner_token,
                log_dir,
                log_broadcast,
                owner: crate::ownership::WorkspaceOwner::default(),
                limits: crate::services::ServiceLimits {
                    max_sync_bytes: 2 * 1024 * 1024 * 1024,
                    max_entries: 200_000,
                    max_expanded_bytes: 8 * 1024 * 1024 * 1024,
                },
                artifact_codec: Arc::new(crate::exec::artifact_codec::ArtifactCodec::with_defaults(&workspace_root)),
            }))),
        sessions: None,
        debug_endpoints: false,
        })
    }

    async fn spawn_server(state: Arc<AppState>) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let app = Router::new().route("/v1/jobs/{id}/logs", get(get_logs)).with_state(state);
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        format!("http://{addr}")
    }

    /// 端到端：job 已经终态（JobLog 已经 drop、密钥文件还在）——建连应该立刻拿到历史全文
    /// 的 `log` 事件 + 一个 `done`，不需要挂起等待。
    #[tokio::test]
    async fn replays_full_history_and_sends_done_for_a_finished_job() {
        let log_dir = temp_dir("finished");
        let registry = Arc::new(logs::LogBroadcastRegistry::new());
        {
            let mut log = JobLog::open(&log_dir, "job_fin", "js_correct", &registry, u64::MAX).await.unwrap();
            log.append("line one").await;
            log.append("line two").await;
            // log 在这里 drop——registry 里这个 job_id 的 sender 被摘除。
        }

        let state = test_state(log_dir.clone(), registry).await;
        let base = spawn_server(state).await;
        let client = reqwest::Client::new();

        let resp = client.get(format!("{base}/v1/jobs/job_fin/logs")).header("X-Forge-Job-Secret", "js_correct").send().await.unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers().get("content-type").unwrap().to_str().unwrap(), "text/event-stream");

        let body = resp.text().await.unwrap();
        assert!(body.contains("event: log"), "应该包含 log 事件，实际响应体: {body}");
        assert!(body.contains("\"seq\":1") && body.contains("line one"));
        assert!(body.contains("\"seq\":2") && body.contains("line two"));
        assert!(body.contains("event: done"), "已终态的 job 应该在回放完历史后发 done，实际响应体: {body}");

        let _ = std::fs::remove_dir_all(&log_dir);
    }

    #[tokio::test]
    async fn rejects_mismatched_or_missing_job_secret() {
        let log_dir = temp_dir("bad-secret");
        let registry = Arc::new(logs::LogBroadcastRegistry::new());
        {
            let mut log = JobLog::open(&log_dir, "job_x", "js_correct", &registry, u64::MAX).await.unwrap();
            log.append("hello").await;
        }

        let state = test_state(log_dir.clone(), registry).await;
        let base = spawn_server(state).await;
        let client = reqwest::Client::new();

        let wrong = client.get(format!("{base}/v1/jobs/job_x/logs")).header("X-Forge-Job-Secret", "js_wrong").send().await.unwrap();
        assert_eq!(wrong.status(), 401);
        let body: serde_json::Value = wrong.json().await.unwrap();
        assert_eq!(body.get("code").and_then(|v| v.as_str()), Some("BAD_JOB_SECRET"));

        let no_header = client.get(format!("{base}/v1/jobs/job_x/logs")).send().await.unwrap();
        assert_eq!(no_header.status(), 401);

        let _ = std::fs::remove_dir_all(&log_dir);
    }

    #[tokio::test]
    async fn returns_404_job_unknown_when_secret_file_never_existed() {
        let log_dir = temp_dir("unknown");
        let registry = Arc::new(logs::LogBroadcastRegistry::new());
        let state = test_state(log_dir.clone(), registry).await;
        let base = spawn_server(state).await;
        let client = reqwest::Client::new();

        let resp = client.get(format!("{base}/v1/jobs/job_never_ran/logs")).header("X-Forge-Job-Secret", "whatever").send().await.unwrap();
        assert_eq!(resp.status(), 404);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body.get("code").and_then(|v| v.as_str()), Some("JOB_UNKNOWN"));

        let _ = std::fs::remove_dir_all(&log_dir);
    }

    /// `Last-Event-ID` 续传：只应该拿到该行之后的部分，不是全量重放。
    #[tokio::test]
    async fn last_event_id_resumes_from_the_next_line_only() {
        let log_dir = temp_dir("resume");
        let registry = Arc::new(logs::LogBroadcastRegistry::new());
        {
            let mut log = JobLog::open(&log_dir, "job_r", "js_correct", &registry, u64::MAX).await.unwrap();
            log.append("l1").await;
            log.append("l2").await;
            log.append("l3").await;
        }

        let state = test_state(log_dir.clone(), registry).await;
        let base = spawn_server(state).await;
        let client = reqwest::Client::new();

        let resp = client
            .get(format!("{base}/v1/jobs/job_r/logs"))
            .header("X-Forge-Job-Secret", "js_correct")
            .header("Last-Event-ID", "1")
            .send()
            .await
            .unwrap();
        let body = resp.text().await.unwrap();
        assert!(!body.contains("\"seq\":1"), "Last-Event-ID:1 之后不应该重复收到 seq=1，实际响应体: {body}");
        assert!(body.contains("\"seq\":2") && body.contains("l2"));
        assert!(body.contains("\"seq\":3") && body.contains("l3"));

        let _ = std::fs::remove_dir_all(&log_dir);
    }

    #[tokio::test]
    async fn raw_download_streams_plain_text_with_attachment_headers() {
        let log_dir = temp_dir("raw");
        let registry = Arc::new(logs::LogBroadcastRegistry::new());
        {
            let mut log = JobLog::open(&log_dir, "job_raw", "js_correct", &registry, u64::MAX).await.unwrap();
            log.append("line a").await;
            log.append("line b").await;
        }

        let state = test_state(log_dir.clone(), registry).await;
        let base = spawn_server(state).await;
        let client = reqwest::Client::new();

        let resp = client.get(format!("{base}/v1/jobs/job_raw/logs?raw=1")).header("X-Forge-Job-Secret", "js_correct").send().await.unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers().get("content-type").unwrap().to_str().unwrap(), "text/plain; charset=utf-8");
        assert!(resp.headers().get("content-disposition").unwrap().to_str().unwrap().contains("job_raw.log"));
        let body = resp.text().await.unwrap();
        // 每行都带 `[HH:MM:SS] `（2026-09-16 起时间戳在 `JobLog::append` 这个唯一写入口加，
        // 见 `exec/logs.rs`）：断言"正文与顺序"而不是逐字等于带某个时刻的字符串。
        assert_eq!(
            body.lines().map(|l| crate::exec::logs::strip_timestamp_prefix(l).unwrap_or_else(|| panic!("这一行必须带时间戳: {l:?}"))).collect::<Vec<_>>(),
            vec!["line a", "line b"],
            "raw 下载必须按顺序给出两条正文（原文={body:?}）"
        );

        let _ = std::fs::remove_dir_all(&log_dir);
    }

    /// #80：`?raw=1&tail=N` 只返回尾部 N 行——核心逻辑（`VecDeque` 环形缓冲）的三态边界：
    /// 常规 `tail=1` 只回最后一行、`tail=0` 回空、`tail` 超总行数回全量。
    #[tokio::test]
    async fn raw_download_tail_returns_only_the_last_n_lines() {
        let log_dir = temp_dir("tail");
        let registry = Arc::new(logs::LogBroadcastRegistry::new());
        {
            let mut log = JobLog::open(&log_dir, "job_tail", "js_correct", &registry, u64::MAX).await.unwrap();
            log.append("line a").await;
            log.append("line b").await;
            log.append("line c").await;
        }

        let state = test_state(log_dir.clone(), registry).await;
        let base = spawn_server(state).await;
        let client = reqwest::Client::new();

        // tail=1：只回最后一行。
        let tail1 = client.get(format!("{base}/v1/jobs/job_tail/logs?raw=1&tail=1")).header("X-Forge-Job-Secret", "js_correct").send().await.unwrap();
        assert_eq!(tail1.status(), 200);
        let tail1_body = tail1.text().await.unwrap();
        assert_eq!(
            tail1_body.trim_end_matches('\n').lines().map(|l| crate::exec::logs::strip_timestamp_prefix(l).unwrap_or("")).collect::<Vec<_>>(),
            vec!["line c"],
            "tail=1 应该只回最后一行（正文）: {tail1_body:?}"
        );

        // tail=0：显式"一行都不要"。
        let tail0 = client.get(format!("{base}/v1/jobs/job_tail/logs?raw=1&tail=0")).header("X-Forge-Job-Secret", "js_correct").send().await.unwrap();
        assert_eq!(tail0.status(), 200);
        assert_eq!(tail0.text().await.unwrap(), "", "tail=0 应该回空");

        // tail 超总行数：回全量（跟无 tail 等价）。
        let tail_big = client.get(format!("{base}/v1/jobs/job_tail/logs?raw=1&tail=100")).header("X-Forge-Job-Secret", "js_correct").send().await.unwrap();
        assert_eq!(tail_big.status(), 200);
        let tail_big_body = tail_big.text().await.unwrap();
        assert_eq!(
            tail_big_body.lines().map(|l| crate::exec::logs::strip_timestamp_prefix(l).unwrap_or("")).collect::<Vec<_>>(),
            vec!["line a", "line b", "line c"],
            "tail 超总行数应该回全量（正文）: {tail_big_body:?}"
        );

        let _ = std::fs::remove_dir_all(&log_dir);
    }

    /// 实时 tail：建连时 job 还在"跑"（JobLog 还没 drop），追加的新行应该通过 broadcast
    /// 推给已经连上的订阅者，不需要等到终态。
    #[tokio::test]
    async fn tails_live_broadcast_lines_while_job_still_running() {
        let log_dir = temp_dir("live");
        let registry = Arc::new(logs::LogBroadcastRegistry::new());
        let mut log = JobLog::open(&log_dir, "job_live", "js_correct", &registry, u64::MAX).await.unwrap();
        log.append("before connect").await;

        // `test_state` 拿一份 `Arc` 克隆，`log` 继续借用原来那份——两者指向同一个注册表
        // （`Arc::clone` 只是加引用计数，不是两个独立的注册表）。
        let state = test_state(log_dir.clone(), registry.clone()).await;
        let base = spawn_server(state).await;
        let client = reqwest::Client::new();

        // `JobLog<'a>` 借用 `&registry`，不能 `tokio::spawn`（要求 `'static`）——改用
        // `tokio::join!` 在同一个 task 里并发跑这两个 future：一边发 GET 等流结束，一边延迟
        // 追加第二行再 drop（触发 done）。`join!` 不要求 `'static`，只要求两个 future
        // 活在同一个栈帧里，这里恰好满足。
        let get_body = async {
            let resp = client.get(format!("{base}/v1/jobs/job_live/logs")).header("X-Forge-Job-Secret", "js_correct").send().await.unwrap();
            assert_eq!(resp.status(), 200);
            resp.text().await.unwrap()
        };
        let append_then_finish = async {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            log.append("after connect").await;
            drop(log); // 触发 registry.finish，receiver 会收到 Closed → handler 发 done
        };
        let (body, ()) = tokio::join!(get_body, append_then_finish);

        assert!(body.contains("\"seq\":1") && body.contains("before connect"));
        assert!(body.contains("\"seq\":2") && body.contains("after connect"), "还在跑时追加的行应该通过实时 tail 收到，实际响应体: {body}");
        assert!(body.contains("event: done"));

        let _ = std::fs::remove_dir_all(&log_dir);
    }
}
