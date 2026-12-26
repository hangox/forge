//! D 档 T14：operation dispatch（先 echo 后只读，13-04 §十一）。
//!
//! 一条 client 发来的 operation stream 的完整处理：读 `DataRequestHeader` → 校验 wire version
//! （T03 钩子的落点：session 协商版本）→ authorize（到期 + operation 范围）→ 解析 metadata →
//! 调 transport-neutral service → 回 `DataResponseHeader` + body。
//!
//! 【权威来源】`deviceId`/`project`/`jobId` 以 capability 为准，metadata 里的同名字段只作目标
//! 参数、不一致立即拒绝（13-01 §八）；绝不从 metadata 自报的 deviceId 拼 workspace 路径。

use std::sync::Arc;
use std::time::Duration;

use forge_proto::data_plane::{
    DataErrorCode, DataOperation, DataPlaneError, DataRequestHeader, DataResponseHeader,
    LogStreamFrame, ResponseMode, ResponseStatus,
};
use forge_proto::framing::{FrameError, read_json_frame, write_json_frame};
use iroh::endpoint::{RecvStream, SendStream};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeek, AsyncSeekExt, AsyncWrite, AsyncWriteExt};

use crate::exec::now_millis;
use crate::network::capability::VerifiedCapability;
use crate::network::error::{SessionError, from_service_error};
use crate::network::session::RunnerSession;
use crate::services::{RequestIdentity, Services};

/// job.logs Framed 流的静默期心跳间隔。连接级 QUIC idle timeout 是 noq 默认 30s，gradle 编译等
/// 阶段会长时间无日志输出，若不发任何应用数据，连接会被 idle timeout 断掉。取 10s = 30s 的
/// 1/3，给 relay 路径的抖动留足余量（13-01 §8.1 静默期保活；与 SSE keepalive 同一套思路）。
const LOG_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);

/// `sync.manifest-version` / `sync.manifest` 的 metadata：`{project, rulesHash}`（13-01 §八）。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectRulesHashMeta {
    project: String,
    rules_hash: String,
    #[serde(default)]
    workspace_tag: Option<String>,
}

/// `git.refs` 的 metadata：`{project}`（13-01 §八）。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectMeta {
    project: String,
    #[serde(default)]
    workspace_tag: Option<String>,
}

/// `sync.full` 的 metadata：`{project, rulesHash, contentEncoding}`（13-01 §八）。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FullMeta {
    project: String,
    rules_hash: String,
    content_encoding: String, // "identity" | "zstd"
    #[serde(default)]
    workspace_tag: Option<String>,
}

/// `git.base` 的 metadata：`{project, rulesHash, request: GitBaseRequest}`（13-01 §八）。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GitBaseMeta {
    project: String,
    rules_hash: String,
    request: forge_proto::generated::git_base_request::GitBaseRequest,
    #[serde(default)]
    workspace_tag: Option<String>,
}

/// `workspace.reserve` 的 metadata：`{project, request: ReserveRequest}`（13-01 §八）。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReserveMeta {
    project: String,
    request: forge_proto::generated::reserve_request::ReserveRequest,
    #[serde(default)]
    workspace_tag: Option<String>,
}

/// `job.logs` 的 metadata：`{jobId, lastSeq}`（13-01 §八）。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JobLogsMeta {
    job_id: String,
    last_seq: u64,
}

/// `job.artifact` 的 metadata：`{jobId, index, offset, length}`（13-01 §8.2，offset 默认 0、
/// length null 表示到 EOF）。可选编码协商字段（`acceptEncoding`/`baseSha256`/`maxWindowLog`）
/// 带 `#[serde(default)]`，老 Client 不发时保持原样零影响。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JobArtifactMeta {
    job_id: String,
    index: usize,
    #[serde(default)]
    offset: u64,
    length: Option<u64>,
    #[serde(default)]
    accept_encoding: Option<String>,
    #[serde(default)]
    base_sha256: Option<String>,
    #[serde(default)]
    max_window_log: Option<u8>,
}

/// 校验 metadata 自报的 project 与 capability 一致（13-01 §八权威来源优先级：不一致立即拒绝）。
/// 错误码用 `InvalidMetadata`（metadata 自报的目标参数与权威来源不符 = metadata 不合法），
/// 不是 `CapabilityWrongJob`（那个是 T13 的 scope-job 一致性语义）。
fn check_project(capability: &VerifiedCapability, meta_project: &str) -> Result<(), SessionError> {
    if meta_project != capability.project {
        return Err(SessionError::new(
            DataErrorCode::InvalidMetadata,
            format!("metadata project({meta_project}) 与 capability({}) 不一致", capability.project),
        ));
    }
    Ok(())
}

/// 校验 metadata 自报的 workspaceTag 与 capability 一致（决策 C 反证 #4）。metadata 显式带了
/// workspaceTag 但跟 capability 不符 → InvalidMetadata；metadata 没带（旧 client / HTTP 兜底）
/// 时不校验（capability 的 workspace_tag 仍是权威，metadata 缺省表示「不声明、跟随 capability」）。
fn check_workspace_tag(capability: &VerifiedCapability, meta_workspace_tag: Option<&str>) -> Result<(), SessionError> {
    if let Some(meta_tag) = meta_workspace_tag
        && Some(meta_tag) != capability.workspace_tag.as_deref()
    {
        return Err(SessionError::new(
            DataErrorCode::InvalidMetadata,
            format!("metadata workspaceTag({meta_tag}) 与 capability({:?}) 不一致", capability.workspace_tag),
        ));
    }
    Ok(())
}

/// metadata 结构解析失败 → `InvalidMetadata`（operation 目标参数不合法），不是 `CapabilityMalformed`
/// （那个是 capability token 本身格式坏）。两者都是 serde_json::Error，但语义不同，不能复用
/// error.rs 里「serde_json::Error → CapabilityMalformed」那个 From。
fn metadata_err(e: serde_json::Error) -> SessionError {
    SessionError::new(DataErrorCode::InvalidMetadata, format!("metadata 解析失败: {e}"))
}

/// 校验 metadata 自报的 jobId 与 capability 一致（**安全边界**：这是「跳过 job secret 校验」
/// 的前提——capability 是 job scope 且 jobId 匹配，才允许走 `open_artifact_authorized`。
/// 必须在调 authorized 版本之前**无条件**执行，任何「未过此校验就调 authorized」的路径都是绕过）。
fn check_job_id(capability: &VerifiedCapability, meta_job_id: &str) -> Result<(), SessionError> {
    match &capability.job_id {
        Some(job_id) if job_id == meta_job_id => Ok(()),
        _ => Err(SessionError::new(
            DataErrorCode::CapabilityWrongJob,
            format!("metadata jobId({meta_job_id}) 与 capability 的 job 身份不符"),
        )),
    }
}

/// 从 capability 构造 RequestIdentity（projectId/jobId/project 权威来源都是 capability）。
fn request_identity(capability: &VerifiedCapability) -> RequestIdentity {
    RequestIdentity {
        project_id: capability.project_id.clone(),
        workspace_tag: capability.workspace_tag.clone(),
        job_id: capability.job_id.clone(),
        project: capability.project.clone(),
    }
}

/// 回一个 Fixed JSON 响应：`DataResponseHeader{status:ok, mode:Fixed}` + JSON body 字节。
async fn respond_fixed_json<W: AsyncWrite + Unpin>(
    send: &mut W,
    request_id: &str,
    body: &serde_json::Value,
) -> Result<(), SessionError> {
    let bytes = serde_json::to_vec(body).map_err(SessionError::from)?;
    let header = DataResponseHeader {
        request_id: request_id.to_string(),
        status: ResponseStatus::Ok,
        mode: ResponseMode::Fixed,
        body_length: Some(bytes.len() as u64),
        code: None,
        message: None,
        metadata: serde_json::json!({}),
    };
    write_json_frame(send, &header)
        .await
        .map_err(|e| SessionError::new(DataErrorCode::Internal, format!("写响应 header 失败: {e}")))?;
    send.write_all(&bytes)
        .await
        .map_err(|e| SessionError::new(DataErrorCode::Internal, format!("写响应 body 失败: {e}")))?;
    Ok(())
}

/// 把对端提供的 request id 转成不泄漏原文的稳定关联键。
/// request id 本身来自不可信 header，不能原样写入 runner 日志；frame 上限保证 hash 输入有界。
fn request_id_log_key(request_id: &str) -> String {
    let digest = Sha256::digest(request_id.as_bytes());
    format!("sha256:{digest:x}/len={}", request_id.len())
}

/// 回一个错误响应：`DataResponseHeader{status:error}`（error 不发 body，13-04 §十一）。
async fn respond_error<W: AsyncWrite + Unpin>(
    send: &mut W,
    request: &DataRequestHeader,
    max_sync_bytes: u64,
    err: &DataPlaneError,
) -> Result<(), SessionError> {
    // 先留痕再回包：对端可能还在写body而没读到错误，不能把“已回包”当成“已可见”。
    // 不打印metadata、body或err.message（后者可能包含反射的输入值）。
    tracing::warn!(
        operation = ?request.operation,
        request_id_digest = %request_id_log_key(&request.request_id),
        code = ?err.code,
        body_length = request.body_length,
        max_sync_bytes,
        "拒绝数据面请求"
    );
    let header = DataResponseHeader {
        request_id: request.request_id.clone(),
        status: ResponseStatus::Error,
        mode: ResponseMode::Fixed,
        body_length: Some(0),
        code: Some(err.code.clone()),
        message: Some(err.message.clone()),
        metadata: serde_json::json!({}),
    };
    write_json_frame(send, &header)
        .await
        .map_err(|e| SessionError::new(DataErrorCode::Internal, format!("写错误响应失败: {e}")))?;
    Ok(())
}

/// 写一条 Log 帧。超长日志行（如 javac 的超长 classpath 命令行）会让 `LogStreamFrame::Log`
/// 序列化后超过 framing 的 64KiB 上限、`write_json_frame` 报 `FrameTooLarge`——那会中断整个
/// Framed 流（`respond_framed_logs` 返回 Err → `dispatch_client_stream` 补发一条 error header →
/// client 端把 error header 当 LogStreamFrame 解析、报 `missing field type` 而 desync）。这里按
/// char 边界逐次截半重试，保证日志流永不被超长行打断（截断一条超长行比中断整条流代价小得多）。
async fn write_log_frame<W: AsyncWrite + Unpin>(
    send: &mut W,
    seq: u64,
    line: &str,
) -> Result<(), SessionError> {
    let mut line = line.to_string();
    loop {
        match write_json_frame(send, &LogStreamFrame::Log { seq, line: line.clone() }).await {
            Ok(()) => return Ok(()),
            Err(FrameError::FrameTooLarge { .. }) => {
                if line.len() <= 1 {
                    // 只剩 1 个字符还塞不下（理论上不可能，防御）：跳过，不让流中断。
                    return Ok(());
                }
                let mut end = line.len() / 2;
                while !line.is_char_boundary(end) {
                    end -= 1;
                }
                line.truncate(end);
                line.push('…'); // 截断标记
            }
            Err(e) => {
                return Err(SessionError::new(DataErrorCode::Internal, format!("写日志帧失败: {e}")));
            }
        }
    }
}

/// Framed 响应：job.logs 的 `LogStreamFrame` 流（13-01 §8.1）。先写 Framed header，再逐帧发
/// historical 历史行，追平后切 broadcast 实时行（`Closed` = job 终态收尾），最后 `Done{final_seq}`。
/// broadcast 静默超过 `heartbeat_interval` 时发 `Heartbeat` 帧保活（防连接级 QUIC idle timeout）。
async fn respond_framed_logs<W: AsyncWrite + Unpin>(
    send: &mut W,
    request_id: &str,
    mut historical: Option<crate::exec::log_reader::SequentialLogReader>,
    receiver: Option<tokio::sync::broadcast::Receiver<crate::exec::logs::LogLine>>,
    heartbeat_interval: Duration,
) -> Result<(), SessionError> {
    let header = DataResponseHeader {
        request_id: request_id.to_string(),
        status: ResponseStatus::Ok,
        mode: ResponseMode::Framed,
        body_length: None,
        code: None,
        message: None,
        metadata: serde_json::json!({}),
    };
    write_json_frame(send, &header)
        .await
        .map_err(|e| SessionError::new(DataErrorCode::Internal, format!("写 Framed 响应 header 失败: {e}")))?;

    let mut last_seq = 0u64;
    if let Some(mut reader) = historical.take() {
        while let Some((seq, line)) = reader.next_line().await.map_err(|error| {
            SessionError::new(DataErrorCode::Internal, format!("读取历史日志失败: {error}"))
        })? {
            write_log_frame(send, seq, &line).await?;
            last_seq = seq;
        }
    }
    if let Some(mut receiver) = receiver {
        let mut heartbeat = tokio::time::interval(heartbeat_interval);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // 首个 tick 会立即触发；reset 一次让第一次心跳在「一个完整静默期」之后才来，
        // 避免刚追平历史行就立刻无意义地多发一帧。
        heartbeat.reset();
        loop {
            tokio::select! {
                recv = receiver.recv() => {
                    match recv {
                        Ok(line) => {
                            write_log_frame(send, line.seq, &line.line).await?;
                            last_seq = line.seq;
                            // 有活动就重置心跳，静默期重新计时。
                            heartbeat.reset();
                        }
                        // job 终态（sender 被 drop）：收尾。
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        // 落后太多：日志本就声明可丢，跳过继续（跟 api/logs.rs 同一口径）。
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    }
                }
                _ = heartbeat.tick() => {
                    write_json_frame(send, &LogStreamFrame::Heartbeat)
                        .await
                        .map_err(|e| SessionError::new(DataErrorCode::Internal, format!("写心跳帧失败: {e}")))?;
                }
            }
        }
    }
    write_json_frame(send, &LogStreamFrame::Done { final_seq: last_seq })
        .await
        .map_err(|e| SessionError::new(DataErrorCode::Internal, format!("写 Done 帧失败: {e}")))?;
    Ok(())
}

/// Fixed raw 响应：job.artifact 的文件字节切片（`docs/design/13-01-Iroh协议与Capability实现.md`
/// §8.2）。metadata 只带 `{totalSize, offset}`。
///
/// 🔴 **2026-09-03 之前这里还带一个 `sha256`（整产物 hash），已删除——历史与理由都值得记下来，
/// 不只是"我删了这段"**：
///
/// - **它是怎么来的**：最初落地这个 operation 的提交（`b476241`，2026-08-23）留白原文就是
///   "读两遍换完整 sha256（大文件开销）"——runner 每次响应都把整个产物文件重新读一遍算 hash，
///   换 header 里带一份"完整 sha256"。当时 `job.artifact` 的使用场景是**一次请求 = 一次
///   整文件下载**，2 倍 I/O 完全可接受；作者当时就把这笔账写清楚了，不是没考虑过。
/// - **它从来没有消费者**：`download_artifact` 走的 `request_fixed_into` 连 metadata 都不会
///   返回给调用方；`fetch_artifact_range` 只读 `metadata.get("totalSize")`；`git log -S`
///   核实过 client 侧从这个字段第一天出现起就没读过它。真正的完整性校验用的是 client 早就
///   从这次构建结果里拿到的权威值（`PostJobResultRequest.artifacts[].sha256`）——用被验证方
///   自己回传的 hash 去验证它自己传的数据，本来就验证不了什么，这份 metadata 里的 sha256
///   从设计上就不该被当成校验源（`crates/forge-runner/src/exec/artifact_manifest.rs` 头部
///   注释记录过同一条决定：manifest 也不存 sha256，理由完全一样）。
/// - **它是怎么变贵的**：2026-08-27 的 #57（APK 差量拉取）把 `job.artifact` 从"一次逻辑
///   操作一次请求"变成"一次 `forge pull` 里发上百次独立 Range 请求"——而 #57 的改动完全
///   没碰这段代码，"2 倍 I/O 可接受"这个判断是在旧调用频率下做的，从没有人在调用频率变了
///   之后重新审视过。真实生产事故：219MB 产物一次差量 119 次 Range 请求 = 读了 26GB，只为
///   传 57MB（page cache 命中情况会影响这段扫描本身的实际耗时，不是耗时的唯一来源——具体
///   占比以 qa 修复后的实测为准，这里不下精确数字）。
///
/// ⇒ **改变一个 operation 的调用频率，跟改变它的代码本身一样危险，而且前者在 diff 里完全
/// 不可见**——`JobArtifact` 是 `dispatch_operation`（见该函数）里目前唯一一个会在一次逻辑
/// 操作内被调用上百次的 operation，其它 9 个（sync.*/git.*/workspace.reserve/job.logs）
/// 都只调一次；下次有 operation 从"调一次"变成"调很多次"时，它原来那些"这点开销可以接受"
/// 的判断都值得重新过一遍，不能假设旧结论还成立。
async fn respond_artifact<W: AsyncWrite + Unpin, R: AsyncRead + AsyncSeek + Unpin>(
    send: &mut W,
    request_id: &str,
    mut file: R,
    offset: u64,
    length: Option<u64>,
    total_size: u64,
) -> Result<(), SessionError> {
    // 响应长度 = length，或 total_size - offset（到 EOF）。
    let resp_len = length.unwrap_or_else(|| total_size.saturating_sub(offset));

    // header（Fixed）+ metadata。
    let header = DataResponseHeader {
        request_id: request_id.to_string(),
        status: ResponseStatus::Ok,
        mode: ResponseMode::Fixed,
        body_length: Some(resp_len),
        code: None,
        message: None,
        metadata: serde_json::json!({"totalSize": total_size, "offset": offset}),
    };
    write_json_frame(send, &header)
        .await
        .map_err(|e| SessionError::new(DataErrorCode::Internal, format!("写 Fixed 响应 header 失败: {e}")))?;

    // 流式返回 body 切片（不整读进内存）。`SeekFrom::Start` 是绝对定位——不依赖调用方传入的
    // `file`/`R` 此刻处于什么位置（`open_artifact_authorized` 目前总是给一个刚 `File::open`
    // 过的新鲜句柄，位置恒为 0，但这里不依赖这个前提；见测试
    // `respond_artifact_seeks_absolutely_regardless_of_the_readers_starting_position`）。
    file.seek(std::io::SeekFrom::Start(offset))
        .await
        .map_err(|e| SessionError::new(DataErrorCode::Internal, format!("seek 产物文件失败: {e}")))?;
    let mut remaining = resp_len;
    let mut buf = [0u8; 8192];
    while remaining > 0 {
        let to_read = remaining.min(buf.len() as u64) as usize;
        let n = file
            .read(&mut buf[..to_read])
            .await
            .map_err(|e| SessionError::new(DataErrorCode::Internal, format!("读产物文件失败: {e}")))?;
        if n == 0 {
            return Err(SessionError::new(DataErrorCode::InvalidFrame, "产物文件提前结束"));
        }
        send.write_all(&buf[..n])
            .await
            .map_err(|e| SessionError::new(DataErrorCode::Internal, format!("写产物 body 失败: {e}")))?;
        remaining -= n as u64;
    }
    Ok(())
}

/// 编码协商后的 Fixed raw 响应（整文件传输，精确 `body_length = encoded.wire_size`）。
async fn respond_encoded_artifact<W: AsyncWrite + Unpin>(
    send: &mut W,
    request_id: &str,
    mut encoded: crate::exec::artifact_codec::EncodedArtifact,
) -> Result<(), SessionError> {
    let mut metadata = serde_json::json!({
        "totalSize": encoded.raw_size,
        "offset": 0,
        "encoding": encoded.encoding.as_str(),
    });
    if let Some(reason) = encoded.fallback_reason {
        metadata["fallbackReason"] = serde_json::Value::String(reason.to_string());
    }
    let header = DataResponseHeader {
        request_id: request_id.to_string(),
        status: ResponseStatus::Ok,
        mode: ResponseMode::Fixed,
        body_length: Some(encoded.wire_size),
        code: None,
        message: None,
        metadata,
    };
    write_json_frame(send, &header)
        .await
        .map_err(|e| SessionError::new(DataErrorCode::Internal, format!("写编码产物 Fixed 响应 header 失败: {e}")))?;

    encoded
        .file
        .seek(std::io::SeekFrom::Start(0))
        .await
        .map_err(|e| SessionError::new(DataErrorCode::Internal, format!("seek 编码产物文件失败: {e}")))?;
    let mut remaining = encoded.wire_size;
    let mut buf = vec![0u8; 64 * 1024];
    while remaining > 0 {
        let to_read = remaining.min(buf.len() as u64) as usize;
        let n = encoded
            .file
            .read(&mut buf[..to_read])
            .await
            .map_err(|e| SessionError::new(DataErrorCode::Internal, format!("读编码产物文件失败: {e}")))?;
        if n == 0 {
            return Err(SessionError::new(DataErrorCode::InvalidFrame, "编码产物文件提前结束"));
        }
        send.write_all(&buf[..n])
            .await
            .map_err(|e| SessionError::new(DataErrorCode::Internal, format!("写编码产物 body 失败: {e}")))?;
        remaining -= n as u64;
    }
    Ok(())
}

/// sync.changeset / sync.full 的 body 上限守卫。它只按 client 头声明的长度作**拒绝**，
/// 不分配/不读取 body；有效 body 的精确分块读取由 SyncService 直接调用
/// `copy_exact_with_limit` 写固定 incoming 文件。GitBundle 已经采用该流式形态，不经过这里。
fn ensure_sync_body_length(length: u64, max: u64) -> Result<(), SessionError> {
    if length > max {
        return Err(SessionError::new(
            DataErrorCode::BodyTooLarge,
            format!("body {length} 字节超过上限 {max}"),
        ));
    }
    Ok(())
}

/// 分发一条 client 发来的 operation stream（13-04 §十一）。任何一步失败都回 error 响应后返回
/// （不 panic，不让一条坏 stream 拖垮整个 session）。
pub async fn dispatch_client_stream(
    session: Arc<RunnerSession>,
    services: Arc<Services>,
    mut send: SendStream,
    mut recv: RecvStream,
) {
    // 读 header。读不出（frame 坏/截断）没法回 request_id，只记录安全的 session 关联并返回。
    let header: DataRequestHeader = match read_json_frame(&mut recv).await {
        Ok(h) => h,
        Err(_) => {
            tracing::warn!(session_id = %session.session_id, code = ?DataErrorCode::InvalidFrame, "读取数据面请求头失败");
            return;
        }
    };
    let request_id = header.request_id.clone();
    let request_id_digest = request_id_log_key(&request_id);
    let started = std::time::Instant::now();
    // R0 可观测性（2026-09-08）：这是 runner 侧唯一一处能钉住"这个 request_id 到底有没有到过
    // runner"的入口——只记安全字段（project/workspaceTag/capabilityId 都是已经在别处对外暴露
    // 过的标识符，不是 token）。request_id 本身来自对端，日志只保留不可逆关联键。
    tracing::info!(
        request_id_digest = %request_id_digest, operation = ?header.operation, body_length = header.body_length,
        project = %session.capability.project, workspace_tag = ?session.capability.workspace_tag,
        capability_id = %session.capability.capability_id,
        "sync 请求已收到（runner 侧，dispatch 入口）"
    );

    // 校验 wire version（session 协商版本，T03 钩子落点）。
    if let Err(err) = header.validate(session.wire_version) {
        tracing::warn!(
            request_id_digest = %request_id_digest,
            error_code = ?err.code,
            retryable = err.retryable,
            "sync 请求 header 校验失败（runner 侧）"
        );
        let _ = respond_error(&mut send, &header, services.ctx.limits.max_sync_bytes, &err).await;
        return;
    }
    // authorize（到期 + operation 范围）。
    if let Err(err) = session.authorize_operation(header.operation, now_millis()) {
        tracing::warn!(
            request_id_digest = %request_id_digest,
            error_code = ?err.0.code,
            retryable = err.0.retryable,
            "sync 请求 authorize 失败（runner 侧）"
        );
        let _ = respond_error(&mut send, &header, services.ctx.limits.max_sync_bytes, &err.into_inner()).await;
        return;
    }

    // 🔴 用安全的 request_id digest/operation 挂到整棵调用树上（含 services::sync 深处的边界日志），
    // 不需要给 apply_changeset_stream/receive_body_to_incoming 等函数逐个加参数——span 跨
    // `.await` 传播，但**不跨 `spawn_blocking`**（那是独立 OS 线程，见调用点各自的日志安排）。
    let span = tracing::info_span!("sync_dispatch", request_id_digest = %request_id_digest, operation = ?header.operation);
    let result = {
        use tracing::Instrument;
        dispatch_operation(&session.capability, &services, &header, &mut send, &mut recv).instrument(span).await
    };
    match &result {
        Ok(()) => tracing::info!(
            request_id_digest = %request_id_digest, operation = ?header.operation,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "sync 响应已【本地写入传输层】完成（runner 侧，不代表 client 已收到）"
        ),
        Err(err) => {
            let path = session
                .connection
                .paths()
                .iter()
                .find(|p| p.is_selected())
                .map(|p| (if p.is_relay() { "relay" } else { "ip" }, p.remote_addr().to_string(), p.rtt().as_millis() as u64));
            let error_message = error_message_for_log(&err.0);
            tracing::warn!(
                request_id_digest = %request_id_digest, operation = ?header.operation,
                elapsed_ms = started.elapsed().as_millis() as u64,
                path = ?path,
                error_code = ?err.0.code,
                retryable = err.0.retryable,
                error_message = error_message.as_deref(),
                "sync 处理失败（runner 侧）"
            );
        }
    }
    if let Err(err) = result {
        let _ = respond_error(&mut send, &header, services.ctx.limits.max_sync_bytes, &err.into_inner()).await;
    }
}

/// 仅对非不可信元数据反射类的错误记录 `error_message`：
/// `InvalidMetadata` / `CapabilityWrongJob` 的 message 会反射请求 `metadata` 中的原始字段，
/// 记录到 runner 日志会导致敏感输入/请求字段泄漏（见 `rejection_logs_cover_*` 守卫测试）。
fn error_message_for_log(err: &DataPlaneError) -> Option<String> {
    if matches!(err.code, DataErrorCode::InvalidMetadata | DataErrorCode::CapabilityWrongJob) {
        return None;
    }
    Some(summarize_error_message(&err.message))
}

/// 收敛换行与多余空白为单空格，并按 UTF-8 字符边界安全截断至最多 512 字符（超长追加 `…`）。
fn summarize_error_message(msg: &str) -> String {
    const MAX_CHARS: usize = 512;
    let normalized = msg.split_whitespace().collect::<Vec<_>>().join(" ");
    match normalized.char_indices().nth(MAX_CHARS) {
        Some((byte_idx, _)) => format!("{}…", &normalized[..byte_idx]),
        None => normalized,
    }
}

/// 按 operation 分派到具体 service 调用。返回 `SessionError`（已映射成数据面错误码）。
async fn dispatch_operation<W: AsyncWrite + Unpin, R: AsyncRead + Unpin>(
    capability: &VerifiedCapability,
    services: &Services,
    header: &DataRequestHeader,
    send: &mut W,
    recv: &mut R,
) -> Result<(), SessionError> {
    match header.operation {
        DataOperation::SyncManifestVersion => {
            let meta: ProjectRulesHashMeta =
                serde_json::from_value(header.metadata.clone()).map_err(metadata_err)?;
            check_project(capability, &meta.project)?;
            check_workspace_tag(capability, meta.workspace_tag.as_deref())?;
            let identity = request_identity(capability);
            let resp = services
                .sync
                .manifest_version(&identity, &meta.rules_hash)
                .await
                .map_err(|e| SessionError(from_service_error(&e)))?;
            respond_fixed_json(send, &header.request_id, &serde_json::to_value(resp).map_err(SessionError::from)?)
                .await
        }
        DataOperation::SyncManifest => {
            let meta: ProjectRulesHashMeta =
                serde_json::from_value(header.metadata.clone()).map_err(metadata_err)?;
            check_project(capability, &meta.project)?;
            check_workspace_tag(capability, meta.workspace_tag.as_deref())?;
            let identity = request_identity(capability);
            let resp = services
                .sync
                .manifest(&identity, &meta.rules_hash)
                .await
                .map_err(|e| SessionError(from_service_error(&e)))?;
            respond_fixed_json(send, &header.request_id, &serde_json::to_value(resp).map_err(SessionError::from)?)
                .await
        }
        DataOperation::GitRefs => {
            let meta: ProjectMeta =
                serde_json::from_value(header.metadata.clone()).map_err(metadata_err)?;
            check_project(capability, &meta.project)?;
            check_workspace_tag(capability, meta.workspace_tag.as_deref())?;
            let resp = services
                .git
                .git_refs(&meta.project)
                .await
                .map_err(|e| SessionError(from_service_error(&e)))?;
            respond_fixed_json(send, &header.request_id, &serde_json::to_value(resp).map_err(SessionError::from)?)
                .await
        }
        // ── 写路径（T21 runner 侧）────────────────────────────────────────
        // workspace-init 的 metadata 就是 WorkspaceInitRequest（13-01 §八，不含 project——
        // project 从 capability 来，见 13-01 §八「绝不从 metadata 自报的 deviceId 拼路径」）。
        DataOperation::SyncWorkspaceInit => {
            let mut body: forge_proto::pods_cache::WorkspaceInitRequestWire =
                serde_json::from_value(header.metadata.clone()).map_err(metadata_err)?;
            if header.body_length > 0 {
                let overflow_rt = services
                    .sync
                    .read_plugin_runtime_stream(recv, header.body_length)
                    .await
                    .map_err(|e| SessionError(from_service_error(&e)))?;
                body.plugin_runtime = Some(overflow_rt);
            }
            let identity = request_identity(capability);
            let resp = services
                .sync
                .workspace_init_full(&identity, body.base, body.pods_cache, body.plugin_runtime)
                .await
                .map_err(|e| SessionError(from_service_error(&e)))?;
            respond_fixed_json(send, &header.request_id, &serde_json::to_value(resp).map_err(SessionError::from)?)
                .await
        }
        DataOperation::SyncChangeset => {
            let meta: ProjectRulesHashMeta =
                serde_json::from_value(header.metadata.clone()).map_err(metadata_err)?;
            check_project(capability, &meta.project)?;
            check_workspace_tag(capability, meta.workspace_tag.as_deref())?;
            ensure_sync_body_length(header.body_length, services.ctx.limits.max_sync_bytes)?;
            // ChangesetMeta 仍在 body 的 `[length][JSON][tar]` 前缀，避免 >64KiB meta 塞进
            // header；service 在 workspace 锁内流写 body 文件、解析前缀，再把余下 File
            // reader 直接交给 changeset apply。
            let identity = request_identity(capability);
            let resp = services
                .sync
                .apply_changeset_stream(&identity, &meta.rules_hash, header.body_length, recv)
                .await
                .map_err(|e| SessionError(from_service_error(&e)))?;
            respond_fixed_json(send, &header.request_id, &serde_json::to_value(resp).map_err(SessionError::from)?)
                .await
        }
        DataOperation::SyncFull => {
            let meta: FullMeta =
                serde_json::from_value(header.metadata.clone()).map_err(metadata_err)?;
            check_project(capability, &meta.project)?;
            check_workspace_tag(capability, meta.workspace_tag.as_deref())?;
            let is_zstd = match meta.content_encoding.as_str() {
                "identity" => false,
                "zstd" => true,
                other => {
                    return Err(SessionError::new(
                        DataErrorCode::InvalidMetadata,
                        format!("contentEncoding 不合法: {other}"),
                    ));
                }
            };
            ensure_sync_body_length(header.body_length, services.ctx.limits.max_sync_bytes)?;
            let identity = request_identity(capability);
            let resp = services
                .sync
                .apply_full_stream(&identity, &meta.rules_hash, is_zstd, header.body_length, recv)
                .await
                .map_err(|e| SessionError(from_service_error(&e)))?;
            respond_fixed_json(send, &header.request_id, &serde_json::to_value(resp).map_err(SessionError::from)?)
                .await
        }
        DataOperation::GitBundle => {
            let meta: ProjectRulesHashMeta =
                serde_json::from_value(header.metadata.clone()).map_err(metadata_err)?;
            check_project(capability, &meta.project)?;
            check_workspace_tag(capability, meta.workspace_tag.as_deref())?;
            // GitBundle 早已是流式：先按 max_sync_bytes 检查声明长度，再直接把 recv 交给 service
            // 落盘；10GiB 级 bundle 若整块缓冲会 OOM。
            if header.body_length > services.ctx.limits.max_sync_bytes {
                return Err(SessionError::new(
                    DataErrorCode::BodyTooLarge,
                    format!("body {} 字节超过上限 {}", header.body_length, services.ctx.limits.max_sync_bytes),
                ));
            }
            let identity = request_identity(capability);
            let resp = services
                .git
                .git_bundle(&identity, &meta.rules_hash, header.body_length, recv)
                .await
                .map_err(|e| SessionError(from_service_error(&e)))?;
            respond_fixed_json(send, &header.request_id, &serde_json::to_value(resp).map_err(SessionError::from)?)
                .await
        }
        DataOperation::GitBase => {
            let meta: GitBaseMeta =
                serde_json::from_value(header.metadata.clone()).map_err(metadata_err)?;
            check_project(capability, &meta.project)?;
            check_workspace_tag(capability, meta.workspace_tag.as_deref())?;
            let identity = request_identity(capability);
            let resp = services
                .git
                .git_base(&identity, &meta.rules_hash, meta.request)
                .await
                .map_err(|e| SessionError(from_service_error(&e)))?;
            respond_fixed_json(send, &header.request_id, &serde_json::to_value(resp).map_err(SessionError::from)?)
                .await
        }
        DataOperation::WorkspaceReserve => {
            let meta: ReserveMeta =
                serde_json::from_value(header.metadata.clone()).map_err(metadata_err)?;
            check_project(capability, &meta.project)?;
            check_workspace_tag(capability, meta.workspace_tag.as_deref())?;
            let identity = request_identity(capability);
            let resp = services
                .sync
                .reserve(&identity, meta.request)
                .await
                .map_err(|e| SessionError(from_service_error(&e)))?;
            respond_fixed_json(send, &header.request_id, &serde_json::to_value(resp).map_err(SessionError::from)?)
                .await
        }
        // ── job 终态数据（T22 runner 侧）──────────────────────────────────
        // 这两个走「capability jobId 匹配」鉴权（check_job_id），不依赖 job secret（HTTP 层的
        // X-Forge-Job-Secret）。artifact 的 open_artifact_authorized 跳过 secret 校验，前提就是
        // 这里无条件先 check_job_id——顺序不能颠倒。
        DataOperation::JobLogs => {
            let meta: JobLogsMeta =
                serde_json::from_value(header.metadata.clone()).map_err(metadata_err)?;
            check_job_id(capability, &meta.job_id)?;
            let sub = services
                .logs
                .subscribe(&meta.job_id, meta.last_seq)
                .await
                .map_err(|e| SessionError(from_service_error(&e)))?;
            respond_framed_logs(
                send,
                &header.request_id,
                sub.historical,
                sub.receiver,
                LOG_HEARTBEAT_INTERVAL,
            )
            .await
        }
        DataOperation::JobArtifact => {
            let meta: JobArtifactMeta =
                serde_json::from_value(header.metadata.clone()).map_err(metadata_err)?;
            check_job_id(capability, &meta.job_id)?;
            let artifact = services
                .jobs
                .open_artifact_authorized(&meta.job_id, meta.index)
                .await
                .map_err(|e| SessionError(from_service_error(&e)))?;
            // 仅在整文件拉取（offset == 0 且未指定 length）且客户端显式携带 acceptEncoding 时启用编码协商；
            // Range 拉取（如 .apk 条目级差量）与老客户端保持原有切片传输逐字节不变。
            if meta.offset == 0 && meta.length.is_none() && meta.accept_encoding.is_some() {
                let req = crate::exec::artifact_codec::ArtifactEncodingRequest {
                    accept_encoding: meta.accept_encoding,
                    base_sha256: meta.base_sha256,
                    max_window_log: meta.max_window_log,
                };
                let encoded = services
                    .jobs
                    .prepare_encoded_artifact(artifact, &req)
                    .await
                    .map_err(|e| SessionError(from_service_error(&e)))?;
                respond_encoded_artifact(send, &header.request_id, encoded).await
            } else {
                respond_artifact(
                    send,
                    &header.request_id,
                    artifact.file,
                    meta.offset,
                    meta.length,
                    artifact.size,
                )
                .await
            }
        }
        // sync-files（T22）、proxy.tcp（T23，R→C 方向）。
        _ => Err(SessionError::new(
            DataErrorCode::OperationForbidden,
            format!("operation 尚未在数据面实现: {:?}", header.operation),
        )),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use forge_proto::data_plane::{CapabilityLimits, DATA_PLANE_WIRE_VERSION};
    use forge_proto::generated::data_capability_payload::DataCapabilityPayloadScope;
    use iroh::SecretKey;

    fn capability(project: &str, job_id: Option<&str>, operations: Vec<DataOperation>) -> VerifiedCapability {
        VerifiedCapability {
            capability_id: "cap_x".into(),
            scope: if job_id.is_some() {
                DataCapabilityPayloadScope::Job
            } else {
                DataCapabilityPayloadScope::Workspace
            },
            client_endpoint_id: SecretKey::generate().public(),
            project_id: "prj_test000001".into(),
            project: project.to_string(),
            workspace_tag: None,
            job_id: job_id.map(|s| s.to_string()),
            operations,
            limits: CapabilityLimits {
                max_concurrent_streams: 8,
                max_bulk_streams: 4,
                max_request_bytes: 1024,
            },
            expires_at: u64::MAX,
        }
    }

    #[test]
    fn check_project_拒绝_不一致() {
        let cap = capability("proj-a", None, vec![DataOperation::SyncManifestVersion]);
        let err = check_project(&cap, "proj-b").unwrap_err();
        assert!(matches!(err.0.code, DataErrorCode::InvalidMetadata));
    }

    #[test]
    fn check_project_通过_一致() {
        let cap = capability("proj-a", None, vec![DataOperation::SyncManifestVersion]);
        check_project(&cap, "proj-a").expect("一致 project 应通过");
    }

    #[test]
    fn 反证_4_workspace_tag_不符_拒绝() {
        let mut cap = capability("proj-a", None, vec![DataOperation::SyncManifestVersion]);
        cap.workspace_tag = Some("wst_worktree1".into());
        // 反证锚点：撤销 check_workspace_tag 的比对（或让 metadata 携带错误的 tag）→ 这里不报错。
        let err = check_workspace_tag(&cap, Some("wst_worktree2")).unwrap_err();
        assert!(matches!(err.0.code, DataErrorCode::InvalidMetadata));
        // 匹配 → 通过；metadata 不声明（旧 client / HTTP 兜底）→ 不校验、跟随 capability。
        check_workspace_tag(&cap, Some("wst_worktree1")).expect("一致 workspaceTag 应通过");
        check_workspace_tag(&cap, None).expect("metadata 不声明 workspaceTag 时不校验");
    }

    #[test]
    fn request_identity_从_capability_构造() {
        let cap = capability("proj-a", Some("job_x"), vec![DataOperation::JobLogs]);
        let id = request_identity(&cap);
        assert_eq!(id.project_id, "prj_test000001");
        assert_eq!(id.project, "proj-a");
        assert_eq!(id.job_id.as_deref(), Some("job_x"));
    }

    #[test]
    fn project_rules_hash_meta_解析_camel_case() {
        let meta: ProjectRulesHashMeta =
            serde_json::from_value(serde_json::json!({"project": "p", "rulesHash": "h"})).unwrap();
        assert_eq!(meta.project, "p");
        assert_eq!(meta.rules_hash, "h");
    }

    #[test]
    fn project_meta_解析_camel_case() {
        let meta: ProjectMeta =
            serde_json::from_value(serde_json::json!({"project": "p"})).unwrap();
        assert_eq!(meta.project, "p");
    }

    /// 最小 ServiceContext/Services（dispatch 测试用；「未实现 operation」分支不触 workspace）。
    ///
    /// 🔴 **已知缺口，2026-09-07 记录，尚未实施**：
    /// 1. 这个 fixture 用的是【固定共享磁盘路径】（`std::env::temp_dir().join(
    ///    "forge-runner-test-dispatch")`）——本文件调这个函数的每一处测试都指向同一份磁盘
    ///    内容，且从不清理。
    /// 2. 因此任何【真的落盘持久化状态】的新测试，必须用【专属 project 名】（不能沿用本文件
    ///    其它测试共用的 `"proj-a"`），否则会污染其它测试——2026-09-07 实际炸出过 4 条互不
    ///    相关的测试变红（报 `RulesMismatch` 而不是各自期望的错误码），其中一条完全不碰
    ///    changeset（`dispatch_client_stream_真实连接_manifest_version_返回_no_workspace`）。
    /// 3. 正解是让 `test_services()` 每次调用生成唯一临时目录，而不是靠调用方各自小心避让
    ///    project 名（"各自小心"不是规则，是"下次注意"）。**尚未实施**——这次改动的范围已经
    ///    波及本文件几十处测试，再牵一发动全身地改 fixture 本身，会让复核链路更长；留到这批
    ///    合并之后单独做。
    pub(crate) fn test_services() -> Services {
        test_services_with_max_sync(2 * 1024 * 1024 * 1024)
    }

    /// 自定义 `max_sync_bytes` 的测试 Services（BodyTooLarge 反证用）。
    fn test_services_with_max_sync(max_sync_bytes: u64) -> Services {
        static CODEC_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let root = std::env::temp_dir().join("forge-runner-test-dispatch");
        // 每个测试使用独立 codec 目录，避免并发测试中 Spool::sweep_on_startup 互相清理。
        let codec_root = root.join(format!(
            "codec-{}-{}",
            std::process::id(),
            CODEC_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let ctx = Arc::new(crate::services::ServiceContext {
            runner_id: "run_test000001".into(),
            workspace_store: Arc::new(crate::sync::WorkspaceStore::new(root.clone())),
            git_repos: Arc::new(crate::gitbase::GitRepoStore::new(root.clone())),
            mgr: Arc::new(crate::mgr::ManagerClient::new("http://127.0.0.1:1")),
            runner_token: Arc::new("test-token".into()),
            log_dir: root.clone(),
            log_broadcast: Arc::new(crate::exec::logs::LogBroadcastRegistry::new()),
                owner: crate::ownership::WorkspaceOwner::default(),
            limits: crate::services::ServiceLimits {
                max_sync_bytes,
                max_entries: 200_000,
                max_expanded_bytes: 8 * 1024 * 1024 * 1024,
            },
            artifact_codec: Arc::new(crate::exec::artifact_codec::ArtifactCodec::with_defaults(&codec_root)),
        });
        Services::new(ctx)
    }

    /// dispatch_operation 对「未实现的写路径 operation」返回 OperationForbidden（不是静默忽略）。
    #[tokio::test]
    async fn dispatch_operation_未实现_operation_返回_forbidden() {
        // 构造一个未实现的 operation（JobSyncFiles 是 T22 的，尚未实现）。
        let cap = capability("proj-a", None, vec![DataOperation::JobSyncFiles]);
        let services = test_services();
        let header = DataRequestHeader {
            wire_version: DATA_PLANE_WIRE_VERSION,
            request_id: "req_test000001".into(),
            operation: DataOperation::JobSyncFiles,
            body_length: 0,
            metadata: serde_json::json!({"jobId": "job_x"}),
        };
        let (mut send, mut recv) = tokio::io::duplex(1024);
        let err = dispatch_operation(&cap, &services, &header, &mut send, &mut recv).await.unwrap_err();
        assert!(matches!(err.0.code, DataErrorCode::OperationForbidden));
    }

    #[tokio::test]
    async fn dispatch_operation_写_changeset_metadata_缺_rules_hash_返回_invalid_metadata() {
        let cap = capability("proj-a", None, vec![DataOperation::SyncChangeset]);
        let services = test_services();
        let header = DataRequestHeader {
            wire_version: DATA_PLANE_WIRE_VERSION,
            request_id: "req_test000003".into(),
            operation: DataOperation::SyncChangeset,
            body_length: 0,
            metadata: serde_json::json!({"project": "proj-a"}), // 缺 rulesHash
        };
        let (mut send, mut recv) = tokio::io::duplex(1024);
        let err = dispatch_operation(&cap, &services, &header, &mut send, &mut recv).await.unwrap_err();
        assert!(matches!(err.0.code, DataErrorCode::InvalidMetadata));
    }

    #[tokio::test]
    async fn dispatch_operation_写_full_content_encoding_非法_返回_invalid_metadata() {
        let cap = capability("proj-a", None, vec![DataOperation::SyncFull]);
        let services = test_services();
        let header = DataRequestHeader {
            wire_version: DATA_PLANE_WIRE_VERSION,
            request_id: "req_test000004".into(),
            operation: DataOperation::SyncFull,
            body_length: 0,
            metadata: serde_json::json!({"project": "proj-a", "rulesHash": "h", "contentEncoding": "gzip"}),
        };
        let (mut send, mut recv) = tokio::io::duplex(1024);
        let err = dispatch_operation(&cap, &services, &header, &mut send, &mut recv).await.unwrap_err();
        assert!(matches!(err.0.code, DataErrorCode::InvalidMetadata));
    }

    /// SyncFull 的 wire body 也必须从 `RecvStream` 落固定 incoming 文件后才交给 tar apply。
    /// 这条用超过 3 个固定缓冲区的 tar，验证 dispatch → stream service → File reader 的全链路，
    /// 而不是只验证 `contentEncoding` 的 metadata 分支。
    #[tokio::test]
    async fn dispatch_operation_写_full_流式body_应用到_workspace() {
        let mut cap = capability("proj-a", None, vec![DataOperation::SyncFull]);
        cap.workspace_tag = Some("full-stream-body".into());
        let services = test_services();
        let rules_hash = {
            use sha2::{Digest, Sha256};
            let canonical = serde_json::to_vec(&serde_json::json!({"exclude": []})).unwrap();
            format!("sha256:{:x}", Sha256::digest(canonical))
        };
        let identity = request_identity(&cap);
        let init: forge_proto::generated::workspace_init_request::WorkspaceInitRequest =
            serde_json::from_value(serde_json::json!({"syncRules": {"exclude": []}, "syncRulesHash": rules_hash})).unwrap();
        services.sync.workspace_init(&identity, init).await.unwrap();

        let content = vec![0x6a; 3 * 64 * 1024 + 17];
        let mut body = Vec::new();
        {
            let mut tar = tar::Builder::new(&mut body);
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            header.set_mtime(1);
            header.set_cksum();
            tar.append_data(&mut header, "src/streamed.bin", content.as_slice()).unwrap();
            tar.finish().unwrap();
        }
        let header = DataRequestHeader {
            wire_version: DATA_PLANE_WIRE_VERSION,
            request_id: "req_test000004full".into(),
            operation: DataOperation::SyncFull,
            body_length: body.len() as u64,
            metadata: serde_json::json!({
                "project": "proj-a",
                "rulesHash": rules_hash,
                "contentEncoding": "identity",
                "workspaceTag": "full-stream-body",
            }),
        };
        let (mut write_side, mut read_side) = tokio::io::duplex(1024 * 1024);
        let writer = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            write_side.write_all(&body).await.unwrap();
        });
        let (mut response_sink, mut _response_drain) = tokio::io::duplex(1024);
        dispatch_operation(&cap, &services, &header, &mut response_sink, &mut read_side)
            .await
            .expect("full tar 必须通过流式 body 落盘并成功应用");
        writer.await.unwrap();
        let ws = crate::services::sync::resolve_workspace(&services.ctx, &identity).await.unwrap();
        assert_eq!(std::fs::read(ws.src_dir().join("src/streamed.bin")).unwrap(), content);
    }

    #[tokio::test]
    async fn dispatch_operation_写_changeset_project_不一致_返回_invalid_metadata() {
        let cap = capability("proj-a", None, vec![DataOperation::SyncChangeset]);
        let services = test_services();
        let header = DataRequestHeader {
            wire_version: DATA_PLANE_WIRE_VERSION,
            request_id: "req_test000005".into(),
            operation: DataOperation::SyncChangeset,
            body_length: 0,
            metadata: serde_json::json!({"project": "proj-b", "rulesHash": "h"}),
        };
        let (mut send, mut recv) = tokio::io::duplex(1024);
        let err = dispatch_operation(&cap, &services, &header, &mut send, &mut recv).await.unwrap_err();
        assert!(matches!(err.0.code, DataErrorCode::InvalidMetadata));
    }

    /// dispatch 的 recv 是 Iroh 专用 `RecvStream`，不能替换成测试 reader；这条结构哨兵因此
    /// 钉住两个不可协商的接线事实：SyncFull/SyncChangeset 必须转交 stream service，且不得重新
    /// 引入整读 `read_body`。动态大 meta 用例在下方验证被交出去的 `recv` 确实被消费并落盘。
    #[test]
    fn sync_dispatch_不许复活_read_body_必须转交_stream_service() {
        let source = include_str!("dispatch.rs");
        assert!(source.contains("apply_changeset_stream"));
        assert!(source.contains("apply_full_stream"));
        assert!(!source.contains("\nfn read_body("), "SyncFull/SyncChangeset 不得重新整读 body 到 Vec");
    }

    #[tokio::test]
    async fn dispatch_operation_写_body_超限_返回_body_too_large() {
        // max_sync_bytes 压到 10，body_length=100 必然在转交 service 之前被声明长度检查拦下。
        let cap = capability("proj-a", None, vec![DataOperation::SyncChangeset]);
        let services = test_services_with_max_sync(10);
        let header = DataRequestHeader {
            wire_version: DATA_PLANE_WIRE_VERSION,
            request_id: "req_test000006".into(),
            operation: DataOperation::SyncChangeset,
            body_length: 100,
            metadata: serde_json::json!({"project": "proj-a", "rulesHash": "h"}),
        };
        let (mut send, mut recv) = tokio::io::duplex(1024);
        let err = dispatch_operation(&cap, &services, &header, &mut send, &mut recv).await.unwrap_err();
        assert!(matches!(err.0.code, DataErrorCode::BodyTooLarge));
    }

    #[tokio::test]
    async fn dispatch_operation_写_body_不被_max_request_bytes_卡住_且业务拒绝前不读_body() {
        // max_request_bytes 压到 10、声明 body=100：sync 写只能看 max_sync_bytes，不能回退到
        // 通用 request 限制。更重要的是这里故意**不发送 body**；workspace 尚未初始化时 service
        // 必须先给 NO_WORKSPACE，而不是抢先 read_exact 卡住，证明流式读取发生在业务校验之后。
        let mut cap = capability("proj-a", None, vec![DataOperation::SyncChangeset]);
        cap.limits.max_request_bytes = 10;
        let services = test_services(); // max_sync_bytes = 2 GiB
        let header = DataRequestHeader {
            wire_version: DATA_PLANE_WIRE_VERSION,
            request_id: "req_test000007".into(),
            operation: DataOperation::SyncChangeset,
            body_length: 100,
            metadata: serde_json::json!({"project": "proj-a", "rulesHash": "h"}),
        };
        let (_write_side, mut read_side) = tokio::io::duplex(4096);
        let (mut response_sink, mut _response_drain) = tokio::io::duplex(1024);
        let err = dispatch_operation(&cap, &services, &header, &mut response_sink, &mut read_side).await.unwrap_err();
        assert!(matches!(err.0.code, DataErrorCode::NoWorkspace), "应先业务拒绝且不读 body，实际 {err:?}");
    }

    /// 反证：大工程全量 diff 的 ChangesetMeta 序列化后超过 64KiB，也必须能被正常读+拆（meta 在
    /// body 里、不套 framing 64KiB 上限）。撤销「meta 挪进 body」→ header 里的 >64KiB meta 会被
    /// write_json_frame 的 64KiB 上限拦下（或 header 读不全），到不了 apply_changeset 这一步。
    #[tokio::test]
    async fn dispatch_operation_写_changeset_大_meta_超_64k_仍能拆并应用() {
        let mut cap = capability("proj-a", None, vec![DataOperation::SyncChangeset]);
        cap.workspace_tag = Some("large-meta-stream".into());
        let services = test_services();
        let rules_hash = {
            use sha2::{Digest, Sha256};
            let canonical = serde_json::to_vec(&serde_json::json!({"exclude": []})).unwrap();
            format!("sha256:{:x}", Sha256::digest(canonical))
        };
        let identity = request_identity(&cap);
        let init: forge_proto::generated::workspace_init_request::WorkspaceInitRequest =
            serde_json::from_value(serde_json::json!({"syncRules": {"exclude": []}, "syncRulesHash": rules_hash})).unwrap();
        let init_response = services.sync.workspace_init(&identity, init).await.unwrap();
        // 构造一个 >64KiB 的 ChangesetMeta（1000 条 upsert，每条 path 约 100 字节）。
        let upserts: Vec<serde_json::Value> = (0..1000)
            .map(|i| {
                // 全部用 symlink：其内容在 meta 中，不消费 tar。这样这条测试既能把 meta 撑过
                // 64KiB，又能在空 tar 下真的 apply 成功，而不是只在 NO_WORKSPACE 提前返回。
                serde_json::json!({
                    "kind": "symlink",
                    "path": format!("link_{i}_with_a_fairly_long_name_to_pad_the_json_without_needing_tar_content"),
                    "linkTarget": "target",
                })
            })
            .collect();
        let meta: forge_proto::generated::changeset_meta::ChangesetMeta =
            serde_json::from_value(serde_json::json!({
                "baseVersion": init_response.manifest_version,
                "upserts": upserts,
                "deletes": [],
            }))
            .unwrap();
        let meta_json = serde_json::to_vec(&meta).unwrap();
        assert!(
            meta_json.len() > 64 * 1024,
            "测试前提：ChangesetMeta 应 >64KiB，实际 {}",
            meta_json.len()
        );
        // 无 file upsert 时 tar 仍必须是合法空 tar（两个 512B zero block），不能把空字节
        // 流拿去测，否则失败会来自 tar parser 而不是 >64KiB meta 的流式拆分。
        let body = forge_proto::framing::encode_meta_then_bytes(&meta, &[0u8; 1024]).unwrap();

        let header = DataRequestHeader {
            wire_version: DATA_PLANE_WIRE_VERSION,
            request_id: "req_test000008".into(),
            operation: DataOperation::SyncChangeset,
            body_length: body.len() as u64,
            metadata: serde_json::json!({"project": "proj-a", "rulesHash": rules_hash, "workspaceTag": "large-meta-stream"}),
        };
        let (mut write_side, mut read_side) = tokio::io::duplex(1024 * 1024);
        let writer = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            write_side.write_all(&body).await.unwrap();
        });
        let (mut response_sink, mut _response_drain) = tokio::io::duplex(1024);
        dispatch_operation(&cap, &services, &header, &mut response_sink, &mut read_side)
            .await
            .expect("大 meta 必须从 body 文件正确拆出并成功应用");
        // 🔴 合并笔记（合并 feature/ios-unify → main 时的冲突，取 HEAD 侧）：feature/ios-unify
        // 分支上这条测试原来用 `.unwrap_err()` + 精确断言 `NoWorkspace`（de6b24b 引入、f3e8fae
        // 收紧），这在它分叉时是对的——那时这条测试根本没调用 `workspace_init`，`apply_changeset`
        // 必然因工作区不存在而报错。main 侧 8219db3（"流式落盘大 body 避免 runner OOM"）把这条
        // 测试整体重写为先 `workspace_init` 再应用、并把函数名从 `仍能拆` 改成 `仍能拆并应用`，
        // 这个改动独立于 ios-unify 分支、发生在它之后，代表流式落盘链路修好之后的真实行为——
        // 合并后的 `workspace_init` 调用（上方非冲突区）已经证明当前代码走的是 main 这条路径，
        // 继续断言 `NoWorkspace` 会与实际行为矛盾（这条测试会失败）。ios-unify 那次"弱断言换
        // 精确断言"的方法论没有丢：它在 de6b24b/f3e8fae 触及的其它测试里原样保留，这里只是同一
        // 方法论作用的目标对象（该测试的预期结果）已被 main 的后续修复改变。
        writer.await.unwrap();
        let ws = crate::services::sync::resolve_workspace(&services.ctx, &identity).await.unwrap();
        assert!(
            std::fs::symlink_metadata(ws.src_dir().join("link_999_with_a_fairly_long_name_to_pad_the_json_without_needing_tar_content")).is_ok(),
            "最后一条 >64KiB meta 里的 symlink 必须实际落到 workspace，而不是只在 header/内存里解析"
        );
    }

    /// changeset 应用的正例：`network/dispatch.rs` 这条 Iroh 数据面入口真的把 `upserts`
    /// 里的一条 File 记录落到磁盘——不是靠一个碰巧同形的错误码去推断"拆包/解析发生过"，
    /// 而是先真实 `workspace_init`，再发一条内容真实、tar 真实匹配的 changeset，断言
    /// `dispatch_operation` 成功且直接读磁盘核对 mode/内容。
    #[tokio::test]
    async fn dispatch_operation_写_changeset_真的落盘_不是碰巧产生同一个错误码() {
        // 🔴 【本文件其它 18 处测试全部用 "proj-a"，且全部假设它的 workspace 从未初始化过】
        // `test_services()` 的 `root` 是一个**固定、跨测试共享、从不清理**的磁盘路径
        // （`std::env::temp_dir().join("forge-runner-test-dispatch")`）——每个测试拿到的
        // `WorkspaceStore` 内存对象是新的，但它们指向同一份磁盘内容。本文件此前没有任何一条
        // 测试真的调用过 `workspace_init` 并把状态持久化到磁盘（其它测试要么从不碰真实
        // workspace，要么在真正写盘之前就已经报错），这条测试是第一条——**必须用一个专用、
        // 不跟任何其它测试共享的 project 名**，否则会永久污染 "proj-a" 这个共享 fixture，
        // 导致其它 17 条依赖"workspace 从未初始化"的测试全部变红（实测踩过一次：本地跑单条
        // 测试绿，跟其它测试一起跑在同一个 `cargo test` 进程里就有 4 条不相关的测试一起变红，
        // 报的是 `RulesMismatch`——因为磁盘上已经有了一份上次运行残留的 `workspace.json`）。
        let cap = capability("proj-dispatch-legacy-changeset-real-apply", None, vec![DataOperation::SyncChangeset]);
        let services = test_services();
        let identity = request_identity(&cap);

        // 防御性清理：万一磁盘上残留了上一次运行（或崩溃的运行）留下的状态，先清空，
        // 保证这条测试本身是幂等、可重复运行的，不依赖"这是第一次跑"这个假设。
        let ws = services
            .ctx
            .workspace_store
            .get_or_create(crate::sync::WsKey {
                project_id: identity.project_id.clone(),
                project: identity.project.clone(),
                workspace_tag: identity.workspace_tag.clone(),
            })
            .await;
        let _ = tokio::fs::remove_dir_all(&ws.dir).await;

        let rules_hash = {
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(serde_json::to_vec(&serde_json::json!({ "exclude": Vec::<String>::new() })).unwrap());
            format!("sha256:{}", digest.iter().map(|b| format!("{b:02x}")).collect::<String>())
        };
        services
            .sync
            .workspace_init(
                &identity,
                forge_proto::generated::workspace_init_request::WorkspaceInitRequest {
                    sync_rules: forge_proto::generated::workspace_init_request::WorkspaceInitRequestSyncRules { exclude: vec![] },
                    sync_rules_hash: rules_hash.parse().expect("rules_hash 应该合法"),
                },
            )
            .await
            .expect("workspace_init 不应失败——这是本条测试的前置条件，不是被测对象");

        let content = b"#!/bin/sh\necho hi\n".as_slice();
        let sha256 = {
            use sha2::{Digest, Sha256};
            Sha256::digest(content).iter().map(|b| format!("{b:02x}")).collect::<String>()
        };
        // 标准协议格式（带 kind 判别式）。baseVersion=1——workspace_init 建出的空
        // manifest version 从 0 起步 +1（跟 api/sync.rs 的等价测试同一个前提）。
        let meta_json = serde_json::json!({
            "baseVersion": 1,
            "upserts": [
                { "kind": "file", "path": "gradlew", "mtimeMs": 1_700_000_000_000u64, "size": content.len(), "mode": 0o755, "sha256": sha256 },
            ],
            "deletes": [],
        });
        let meta_bytes = serde_json::to_vec(&meta_json).unwrap();
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            let mut tar_header = tar::Header::new_gnu();
            tar_header.set_path("gradlew").unwrap();
            tar_header.set_size(content.len() as u64);
            tar_header.set_mode(0o755);
            tar_header.set_cksum();
            builder.append(&tar_header, content).unwrap();
            builder.finish().unwrap();
        }
        let mut body = Vec::new();
        body.extend_from_slice(&(meta_bytes.len() as u32).to_be_bytes());
        body.extend_from_slice(&meta_bytes);
        body.extend_from_slice(&tar_bytes);

        let header = DataRequestHeader {
            wire_version: DATA_PLANE_WIRE_VERSION,
            request_id: "req_test000010".into(),
            operation: DataOperation::SyncChangeset,
            body_length: body.len() as u64,
            metadata: serde_json::json!({"project": identity.project, "rulesHash": rules_hash}),
        };
        let (mut write_side, mut read_side) = tokio::io::duplex(4096);
        let writer = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            write_side.write_all(&body).await.unwrap();
        });
        let (mut response_sink, mut _response_drain) = tokio::io::duplex(4096);
        dispatch_operation(&cap, &services, &header, &mut response_sink, &mut read_side)
            .await
            .expect("legacy changeset 应该真的应用成功，不是碰巧产生 NoWorkspace 这种同形的错误");
        writer.await.unwrap();

        // 【强核验】直接读磁盘，不信响应体——跟 `api/sync.rs` 那条 HTTP 端到端测试同一个哲学。
        // 复用前面防御性清理时已经拿到的 `ws`（同一个 WsKey，`get_or_create` 本身幂等）。
        let disk_content = tokio::fs::read(ws.src_dir().join("gradlew")).await.expect("gradlew 应该已经落盘");
        assert_eq!(disk_content, content, "落盘内容必须跟 legacy upsert 声明的一致");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = tokio::fs::metadata(ws.src_dir().join("gradlew")).await.unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755, "mode 必须落盘生效——证明这条 upsert 真的被当 File 处理，不是被吞掉/忽略");
        }
    }

    /// 反证：job.logs Framed 流在 broadcast 静默期必须发 Heartbeat 帧保活。
    /// 撤销 respond_framed_logs 的 select! 心跳分支（退回只 recv 的旧实现）→ 静默期读不到任何帧，
    /// 这里 `timeout` 等不到 Heartbeat 直接 panic，证明心跳是静默期唯一的数据来源。
    #[tokio::test]
    async fn respond_framed_logs_静默期发心跳帧() {
        let (tx, rx) = tokio::sync::broadcast::channel::<crate::exec::logs::LogLine>(8);
        let (mut send, mut recv) = tokio::io::duplex(8192);

        let task = tokio::spawn(async move {
            respond_framed_logs(&mut send, "req_heartbeat", None, Some(rx), Duration::from_millis(30))
                .await
                .unwrap();
        });

        // 1. 读 header。
        let header: DataResponseHeader = read_json_frame(&mut recv).await.unwrap();
        assert_eq!(header.mode, ResponseMode::Framed);

        // 2. 静默期：无任何日志行，也应收到 Heartbeat。
        let frame: LogStreamFrame = tokio::time::timeout(Duration::from_secs(2), read_json_frame(&mut recv))
            .await
            .expect("静默期应发心跳帧，超时未收到")
            .unwrap();
        assert!(
            matches!(frame, LogStreamFrame::Heartbeat),
            "静默期第一帧应是 Heartbeat，实际 {frame:?}"
        );

        // 3. 有日志后：心跳不吞日志，应收到 seq=1 的 Log 帧。
        tx.send(crate::exec::logs::LogLine { seq: 1, line: "build started".into() })
            .unwrap();
        let log = read_until_log_or_done(&mut recv).await;
        assert!(
            matches!(log, LogStreamFrame::Log { seq: 1, .. }),
            "应收到 seq=1 的 Log 帧，实际 {log:?}"
        );

        // 4. 终态：drop sender 后应收到 Done 收尾。
        drop(tx);
        let done = read_until_log_or_done(&mut recv).await;
        assert!(
            matches!(done, LogStreamFrame::Done { final_seq: 1 }),
            "应收到 Done{{final_seq:1}} 收尾，实际 {done:?}"
        );

        task.await.unwrap();
    }

    /// 读帧、跳过 Heartbeat，返回第一个 Log/Done 帧（测试辅助）。
    async fn read_until_log_or_done(recv: &mut tokio::io::DuplexStream) -> LogStreamFrame {
        loop {
            let frame: LogStreamFrame = tokio::time::timeout(Duration::from_secs(2), read_json_frame(recv))
                .await
                .expect("读日志帧超时")
                .unwrap();
            if matches!(frame, LogStreamFrame::Heartbeat) {
                continue;
            }
            return frame;
        }
    }

    /// 反证：超长日志行（如 javac 超长 classpath，>64KiB）序列化后超 framing 64KiB 上限。若让
    /// write_json_frame 报 FrameTooLarge 中断流 → respond_framed_logs 返回 Err → 上层补发 error
    /// header → client 把 error header 当 LogStreamFrame 解析报 missing field type（M4 真机复现）。
    /// 修复：write_log_frame 截断重试，流正常收尾（header → Log(截断) → Done），无 error header。
    #[tokio::test]
    async fn respond_framed_logs_超长日志行_截断_不中断流() {
        let huge_line = "x".repeat(70 * 1024); // 70KiB，超 64KiB 上限
        let history_path = std::env::temp_dir().join(format!(
            "forge-runner-dispatch-huge-log-{}",
            std::process::id()
        ));
        tokio::fs::write(&history_path, format!("{huge_line}\n"))
            .await
            .unwrap();
        let historical = crate::exec::log_reader::open_sequential(&history_path, 1)
            .await
            .unwrap();
        let (mut send, mut recv) = tokio::io::duplex(1024 * 1024);

        let task = tokio::spawn(async move {
            respond_framed_logs(&mut send, "req_huge", historical, None, Duration::from_secs(10))
                .await
                .unwrap();
        });

        // 1. 读 header。
        let header: DataResponseHeader = read_json_frame(&mut recv).await.unwrap();
        assert_eq!(header.mode, ResponseMode::Framed);

        // 2. 读 Log 帧：超长行被截断，仍是合法 Log 帧（有 type 字段），且序列化后 < 64KiB。
        let frame: LogStreamFrame = read_json_frame(&mut recv).await.unwrap();
        match frame {
            LogStreamFrame::Log { seq, line } => {
                assert_eq!(seq, 1);
                let bytes = serde_json::to_vec(&LogStreamFrame::Log { seq, line: line.clone() }).unwrap();
                assert!(bytes.len() < 64 * 1024, "截断后的 Log 帧应 < 64KiB，实际 {}", bytes.len());
            }
            other => panic!("应收到 Log 帧，实际 {other:?}"),
        }

        // 3. 读 Done：流正常收尾，没有中途插入 error header（那会缺 type、反序列化直接失败）。
        let done: LogStreamFrame = read_json_frame(&mut recv).await.unwrap();
        assert!(
            matches!(done, LogStreamFrame::Done { final_seq: 1 }),
            "应收到 Done 收尾，实际 {done:?}"
        );

        task.await.unwrap();
    }

    #[test]
    fn check_job_id_拒绝_job_id_不匹配() {
        let cap = capability("proj-a", Some("job_x"), vec![DataOperation::JobLogs]);
        let err = check_job_id(&cap, "job_y").unwrap_err();
        assert!(matches!(err.0.code, DataErrorCode::CapabilityWrongJob));
    }

    #[test]
    fn check_job_id_拒绝_workspace_capability_无_job_id() {
        // workspace capability（job_id=None）访问 job 资源 → 拒绝（跳过 secret 校验的前提不成立）。
        let cap = capability("proj-a", None, vec![DataOperation::JobLogs]);
        let err = check_job_id(&cap, "job_x").unwrap_err();
        assert!(matches!(err.0.code, DataErrorCode::CapabilityWrongJob));
    }

    #[test]
    fn check_job_id_通过_匹配() {
        let cap = capability("proj-a", Some("job_x"), vec![DataOperation::JobLogs]);
        check_job_id(&cap, "job_x").expect("匹配 jobId 应通过");
    }

    #[tokio::test]
    async fn dispatch_operation_job_artifact_job_id_不匹配_返回_wrong_job() {
        // 安全边界反证：job.artifact 的 metadata jobId 不匹配时，必须在调
        // open_artifact_authorized 之前被 check_job_id 拦下（CapabilityWrongJob），不能走到
        // 跳过 secret 校验的 authorized 版本——否则就是「未验 capability 就跳过 secret」的绕过。
        let cap = capability("proj-a", Some("job_x"), vec![DataOperation::JobArtifact]);
        let services = test_services();
        let header = DataRequestHeader {
            wire_version: DATA_PLANE_WIRE_VERSION,
            request_id: "req_test000007".into(),
            operation: DataOperation::JobArtifact,
            body_length: 0,
            metadata: serde_json::json!({"jobId": "job_y", "index": 0}), // job_y ≠ capability 的 job_x
        };
        let (mut send, mut recv) = tokio::io::duplex(1024);
        let err = dispatch_operation(&cap, &services, &header, &mut send, &mut recv).await.unwrap_err();
        assert!(
            matches!(err.0.code, DataErrorCode::CapabilityWrongJob),
            "jobId 不匹配应在 authorized 之前被拦下，实际 {:?}",
            err.0.code
        );
    }

    // ── respond_artifact：per-request 全文件 sha256 扫描的回归测试 ──────────────────
    // 2026-09-03 生产事故：APK 差量拉取一次 119 个 Range 请求，每次都把整个 219MB 产物
    // 重新读一遍算 sha256（没有任何 client 代码消费这个值），26GB 磁盘读换 57MB 有效传输。
    // 判据（team-lead）：「断言服务一次 Range 请求时，实际从文件读取的字节数 ≈ 请求的那一段，
    // 而不是整个文件」——只断言 metadata 里没有 sha256 键挡不住"照算只是不放进响应"这种笨
    // 实现，必须量"读了多少"。写这条测试时先在删除前的代码上跑过一遍，确认真的红
    // （bytes_read ≈ 10MB，远超下面 64KB 的上界）。

    /// 包一层 `AtomicU64` 计数器的 `AsyncRead + AsyncSeek` 转发层——测试专用，量"respond_artifact
    /// 实际从底层 reader 读了多少字节"，不依赖计时（计时在 CI 环境下天然不稳定，且测不出"读了
    /// 但很快"这种情况）。
    struct CountingReader<T> {
        inner: T,
        bytes_read: Arc<std::sync::atomic::AtomicU64>,
    }

    impl<T: AsyncRead + Unpin> AsyncRead for CountingReader<T> {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let this = self.get_mut();
            let before = buf.filled().len();
            let poll = std::pin::Pin::new(&mut this.inner).poll_read(cx, buf);
            if poll.is_ready() {
                let after = buf.filled().len();
                this.bytes_read.fetch_add((after - before) as u64, std::sync::atomic::Ordering::SeqCst);
            }
            poll
        }
    }

    impl<T: AsyncSeek + Unpin> AsyncSeek for CountingReader<T> {
        fn start_seek(self: std::pin::Pin<&mut Self>, position: std::io::SeekFrom) -> std::io::Result<()> {
            std::pin::Pin::new(&mut self.get_mut().inner).start_seek(position)
        }
        fn poll_complete(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<u64>> {
            std::pin::Pin::new(&mut self.get_mut().inner).poll_complete(cx)
        }
    }

    /// duplex 的 send 端全部收下来，从 wire 格式（4 字节大端长度前缀 + header JSON + 紧随其后
    /// 的原始 body 字节）里把 body 切出来——不需要真的走 `read_json_frame`，`respond_artifact`
    /// 在这个测试里是唯一的写入方，长度前缀足以定位 header 结束的位置。
    fn extract_body(written: &[u8]) -> &[u8] {
        let header_len = u32::from_be_bytes(written[0..4].try_into().unwrap()) as usize;
        &written[4 + header_len..]
    }

    /// 🔴 核心回归测试：反证"更笨的实现"——一个只是把 sha256 从 metadata 里拿掉、但仍然整个
    /// 文件扫一遍的实现，`bytes_read` 会 ≈ 10MB，本测试会红；只有真正不再做全文件扫描的实现
    /// 才会通过。用 10MB 假"文件"（`Cursor`，不碰真实磁盘）请求其中 1000 字节的一小段。
    #[tokio::test]
    async fn respond_artifact_only_reads_the_requested_range_not_the_whole_file() {
        let file_size: u64 = 10 * 1024 * 1024;
        let content: Vec<u8> = (0..file_size).map(|i| (i % 251) as u8).collect();
        let bytes_read = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let reader = CountingReader { inner: std::io::Cursor::new(content.clone()), bytes_read: bytes_read.clone() };

        let (mut send, mut recv) = tokio::io::duplex(64 * 1024);
        let drain = tokio::spawn(async move {
            let mut buf = Vec::new();
            recv.read_to_end(&mut buf).await.ok();
            buf
        });

        respond_artifact(&mut send, "req_range", reader, 1000, Some(1000), file_size)
            .await
            .expect("respond_artifact 不应该失败");
        drop(send); // 让 drain 端的 read_to_end 收到 EOF。
        let written = drain.await.expect("drain task 不应该 panic");

        let actually_read = bytes_read.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            actually_read < 64 * 1024,
            "respond_artifact 从底层 reader 读取的字节数应该只跟请求的 range（1000 字节）成正比，\
             不应该接近整个文件大小（{file_size} 字节）；实际读取 {actually_read} 字节——这通常\
             意味着还在做一次全文件扫描（比如算 sha256）"
        );
        assert_eq!(
            extract_body(&written),
            &content[1000..2000],
            "读得少不能以读错为代价——返回的 body 必须仍然是请求的那一段原始字节"
        );
    }

    /// reviewer 复核关注点：删掉整文件 sha256 那趟读之后，`respond_artifact` 里唯一剩下的
    /// seek 是 `file.seek(SeekFrom::Start(offset))`——这是绝对定位，正确性不依赖调用方传入的
    /// reader 此刻处于什么位置。用一个故意不是从 0 开始的 reader 验证这一点（当前生产调用点
    /// `open_artifact_authorized` 总是给一个刚 `File::open` 的新鲜句柄，位置恒为 0，但这条测试
    /// 钉住的是"就算以后不是"这个更强的不变量）。
    #[tokio::test]
    async fn respond_artifact_seeks_absolutely_regardless_of_the_readers_starting_position() {
        let file_size: u64 = 4096;
        let content: Vec<u8> = (0..file_size).map(|i| (i % 251) as u8).collect();
        let mut cursor = std::io::Cursor::new(content.clone());
        std::io::Seek::seek(&mut cursor, std::io::SeekFrom::Start(3000)).expect("测试内部 seek 不应该失败");
        let reader = CountingReader { inner: cursor, bytes_read: Arc::new(std::sync::atomic::AtomicU64::new(0)) };

        let (mut send, mut recv) = tokio::io::duplex(64 * 1024);
        let drain = tokio::spawn(async move {
            let mut buf = Vec::new();
            recv.read_to_end(&mut buf).await.ok();
            buf
        });

        respond_artifact(&mut send, "req_seek", reader, 500, Some(200), file_size)
            .await
            .expect("respond_artifact 不应该失败");
        drop(send);
        let written = drain.await.expect("drain task 不应该 panic");

        assert_eq!(
            extract_body(&written),
            &content[500..700],
            "reader 起始位置不是 0 时，respond_artifact 仍必须返回 offset=500 开始的正确字节\
             （SeekFrom::Start 是绝对定位，不依赖调用方传入 reader 时的游标位置）"
        );
    }

    /// 真实 direct 连接上跑通 dispatch（验收「真实 in-process direct」）：client 发
    /// manifest-version header → runner dispatch → client 读 error 响应（NO_WORKSPACE，因为
    /// workspace 未初始化）。验证「读 header → 授权 → 调 service → ServiceError 映射 → 回响应」
    /// 在真实 iroh 连接上全链路跑通，且 service 错误正确映射成 DataErrorCode::NoWorkspace。
    #[tokio::test(flavor = "multi_thread")]
    async fn dispatch_client_stream_真实连接_manifest_version_返回_no_workspace() {
        let (client_conn, runner_conn, _e1, _e2) = connect_pair().await;

        let cap = capability("proj-a", None, vec![DataOperation::SyncManifestVersion]);
        let session = RunnerSession::new(
            "ses_test000002".into(),
            cap,
            runner_conn.clone(),
            DATA_PLANE_WIRE_VERSION,
        );
        let services = Arc::new(test_services());

        let header = DataRequestHeader {
            wire_version: DATA_PLANE_WIRE_VERSION,
            request_id: "req_test000002".into(),
            operation: DataOperation::SyncManifestVersion,
            body_length: 0,
            metadata: serde_json::json!({"project": "proj-a", "rulesHash": "h"}),
        };

        // bidi stream 语义：initiator（client）open_bi 后必须先写数据，对端 accept_bi 才会返回。
        let (mut client_send, mut client_recv) = client_conn.open_bi().await.expect("client open_bi");
        write_json_frame(&mut client_send, &header).await.expect("写 header");
        client_send.finish().expect("client finish");

        let (runner_send, runner_recv) = runner_conn.accept_bi().await.expect("runner accept_bi");
        dispatch_client_stream(session, services, runner_send, runner_recv).await;

        let resp: DataResponseHeader =
            read_json_frame(&mut client_recv).await.expect("读 response");
        assert_eq!(resp.status, ResponseStatus::Error);
        assert_eq!(resp.code, Some(DataErrorCode::NoWorkspace));
    }

    type EventFields = std::collections::BTreeMap<String, serde_json::Value>;

    #[derive(Default)]
    struct EventVisitor(EventFields);

    impl tracing::field::Visit for EventVisitor {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.insert(field.name().into(), serde_json::json!(format!("{value:?}")));
        }
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            self.0.insert(field.name().into(), serde_json::json!(value));
        }
        fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
            self.0.insert(field.name().into(), serde_json::json!(value));
        }
    }

    #[derive(Clone)]
    pub(crate) struct CapturedEvents(pub(crate) Arc<std::sync::Mutex<Vec<EventFields>>>, &'static str);

    impl CapturedEvents {
        pub(crate) fn for_target(target: &'static str) -> Self {
            Self(Arc::default(), target)
        }
    }

    impl Default for CapturedEvents {
        fn default() -> Self {
            Self::for_target("forge_runner::network::dispatch")
        }
    }

    impl tracing_subscriber::Layer<tracing_subscriber::Registry> for CapturedEvents {
        fn on_event(&self, event: &tracing::Event<'_>, _ctx: tracing_subscriber::layer::Context<'_, tracing_subscriber::Registry>) {
            // 与常用生产info过滤一致，不能让debug/trace日志在测试中冒充已可见。
            if event.metadata().target() != self.1 || matches!(*event.metadata().level(), tracing::Level::DEBUG | tracing::Level::TRACE) {
                return;
            }
            let mut visitor = EventVisitor::default();
            event.record(&mut visitor);
            self.0.lock().unwrap().push(visitor.0);
        }
    }

    /// 判别力必须用两次变异验证：加error_message=%err.message，或把日志改成包含全部候选
    /// operation/code/请求字段的常量字符串，均应变红。正常实现全绿本身不证明这两道守卫有效。
    #[tokio::test(flavor = "multi_thread")]
    async fn rejection_logs_cover_validation_authorization_and_both_bulk_limits() {
        use tracing::instrument::WithSubscriber;
        use tracing_subscriber::prelude::*;
        const SECRET: &str = "secret-must-not-be-logged";
        for (case, (operation, wrong_version, allowed, expected)) in [
            // 把泄漏场景放第一项，保证变异因真泄漏被拦，不是先撞上后面的字段数量断言。
            (DataOperation::SyncFull, false, true, DataErrorCode::InvalidMetadata),
            (DataOperation::SyncFull, false, true, DataErrorCode::BodyTooLarge),
            (DataOperation::GitBundle, false, true, DataErrorCode::BodyTooLarge),
            (DataOperation::SyncFull, true, true, DataErrorCode::ProtocolVersion),
            (DataOperation::SyncFull, false, false, DataErrorCode::OperationForbidden),
        ].into_iter().enumerate() {
            let (client_conn, runner_conn, client_ep, runner_ep) = connect_pair().await;
            let cap = capability("proj-a", None, if allowed { vec![operation] } else { vec![] });
            let session = RunnerSession::new("ses_log_test".into(), cap, runner_conn.clone(), DATA_PLANE_WIRE_VERSION);
            let request_id = if case == 0 {
                format!("{SECRET}-request-id")
            } else {
                format!("req_log_test_{case}")
            };
            let max_sync_bytes = 10 + case as u64;
            let body_length = 100 * (case as u64 + 1);
            let project = if expected == DataErrorCode::InvalidMetadata { SECRET } else { "proj-a" };
            let services = Arc::new(test_services_with_max_sync(max_sync_bytes));
            let header = DataRequestHeader {
                wire_version: if wrong_version { DATA_PLANE_WIRE_VERSION + 1 } else { DATA_PLANE_WIRE_VERSION },
                request_id: request_id.clone(), operation, body_length,
                metadata: serde_json::json!({"project":project, "rulesHash":"h", "contentEncoding":"identity", "token":SECRET}),
            };
            let (mut send, mut recv) = client_conn.open_bi().await.unwrap();
            write_json_frame(&mut send, &header).await.unwrap();
            let (runner_send, runner_recv) = runner_conn.accept_bi().await.unwrap();
            let events = CapturedEvents::default();
            let subscriber = tracing_subscriber::registry().with(events.clone());
            tokio::time::timeout(Duration::from_secs(2), dispatch_client_stream(session, services, runner_send, runner_recv).with_subscriber(subscriber))
                .await.expect("提前拒绝不应等待未发送的body");
            let response: DataResponseHeader = read_json_frame(&mut recv).await.unwrap();
            assert_eq!(response.code, Some(expected.clone()));
            if expected == DataErrorCode::InvalidMetadata {
                // 前置必须真实成立：message确已反射哨兵，否则“不泄漏”的断言可能恒真。
                assert!(response.message.as_deref().unwrap().contains(SECRET), "夹具必须让哨兵进入真实err.message");
            }
            let recorded = serde_json::to_value(events.0.lock().unwrap().clone()).unwrap();
            eprintln!("request_id={request_id} body_length={body_length} max_sync_bytes={max_sync_bytes} response_code={expected:?} events={recorded}");
            assert!(!recorded.to_string().contains(SECRET), "日志泄漏了metadata、request_id或反射输入的err.message：{recorded}");
            // 精确比较结构化字段，不能用contains：一条串有全部候选值的常量文本不是真正的关联。
            // dispatch 入口和失败边界也会留下日志；只抽取本次要验证的拒绝事件，仍检查全量日志不泄漏。
            let rejection = recorded
                .as_array()
                .and_then(|events| {
                    events.iter().find(|event| {
                        event.get("message").and_then(serde_json::Value::as_str) == Some("拒绝数据面请求")
                    })
                })
                .expect("必须记录结构化拒绝事件");
            assert_eq!(rejection, &serde_json::json!({
                "operation": format!("{operation:?}"), "request_id_digest": request_id_log_key(&request_id),
                "code": format!("{expected:?}"), "body_length": body_length,
                "max_sync_bytes": max_sync_bytes, "message": "拒绝数据面请求",
            }));
            client_ep.close().await;
            runner_ep.close().await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rejection_logs_record_unparseable_header_without_logging_its_contents() {
        use tracing::instrument::WithSubscriber;
        use tracing_subscriber::prelude::*;
        const SECRET: &str = "secret-in-bad-header";
        let bad_header = serde_json::json!({"wireVersion":SECRET});
        let parse_error = serde_json::from_value::<DataRequestHeader>(bad_header.clone()).unwrap_err();
        assert!(parse_error.to_string().contains(SECRET), "夹具必须让serde错误详情包含哨兵");
        let (client_conn, runner_conn, client_ep, runner_ep) = connect_pair().await;
        let cap = capability("proj-a", None, vec![DataOperation::SyncFull]);
        let session = RunnerSession::new("ses_bad_header".into(), cap, runner_conn.clone(), DATA_PLANE_WIRE_VERSION);
        let (mut send, _recv) = client_conn.open_bi().await.unwrap();
        write_json_frame(&mut send, &bad_header).await.unwrap();
        let (runner_send, runner_recv) = runner_conn.accept_bi().await.unwrap();
        let events = CapturedEvents::default();
        let subscriber = tracing_subscriber::registry().with(events.clone());
        dispatch_client_stream(session, Arc::new(test_services()), runner_send, runner_recv).with_subscriber(subscriber).await;
        let recorded = serde_json::to_value(events.0.lock().unwrap().clone()).unwrap();
        assert!(!recorded.to_string().contains(SECRET), "不能把无法解析的原始header或反射输入的serde错误详情输出");
        assert_eq!(recorded, serde_json::json!([{
            "code":"InvalidFrame", "session_id":"ses_bad_header", "message":"读取数据面请求头失败",
        }]));
        client_ep.close().await;
        runner_ep.close().await;
    }

    /// 两个本地 Endpoint 直连出一对 Connection（真实 direct，复用 session.rs 测试的同一套做法）。
    pub(crate) async fn connect_pair() -> (iroh::endpoint::Connection, iroh::endpoint::Connection, iroh::Endpoint, iroh::Endpoint) {
        use iroh::address_lookup::MemoryLookup;
        use iroh::endpoint::presets;
        const TEST_ALPN: &[u8] = b"forge/dispatch-test";

        let disco = MemoryLookup::new();
        let ep1 = iroh::Endpoint::builder(presets::Minimal)
            .address_lookup(disco.clone())
            .alpns(vec![TEST_ALPN.to_vec()])
            .bind_addr("127.0.0.1:0")
            .expect("bind_addr ep1")
            .bind()
            .await
            .expect("bind ep1");
        let ep2 = iroh::Endpoint::builder(presets::Minimal)
            .address_lookup(disco.clone())
            .alpns(vec![TEST_ALPN.to_vec()])
            .bind_addr("127.0.0.1:0")
            .expect("bind_addr ep2")
            .bind()
            .await
            .expect("bind ep2");
        disco.add_endpoint_info(ep1.addr());
        disco.add_endpoint_info(ep2.addr());

        let (conn1, conn2) = tokio::join!(
            ep1.connect(ep2.id(), TEST_ALPN),
            async {
                let incoming = ep2.accept().await.expect("ep2 accept");
                let accepting = incoming.accept().expect("accept incoming");
                accepting.await.expect("await accepting")
            }
        );
        let conn1 = conn1.expect("connect ep2");
        (conn1, conn2, ep1, ep2)
    }

    // ── R0 可观测性验证（2026-09-08，team-lead 要求"造一个场景试，别只说应该可以"）───────
    //
    // 验收判据（team-lead 原话）："同一个 request_id 在两端各自最后出现在哪个边界必须能读出
    // 来"。下面三条测试用同一套真实 in-process Iroh 连接（`connect_pair`，跟上面
    // `dispatch_client_stream_真实连接_...` 同一条真实路径，不是另起一套 mock），分别造出
    // 「未收完」「已收完未应用」「完全成功（即"已提交"这一半的正对照）」三种场景，用一个
    // 全局日志捕获层验证：**这三种场景在日志里留下的边界签名互不相同、且都能用同一个
    // request_id 串起来**——而不是空口说"应该能区分"。
    //
    // 【为什么不单独测"已提交但回执丢"】那正是这次排查的真实生产现场（job_Uw8ZynUmYbNQ）：
    // runner 侧完整走完 收到→落盘→fsync→apply→manifest 提交→响应写入本地传输层，client 侧
    // 却没能读到响应。runner 侧要展示的边界签名就是"成功"用例本身（下面 `sync_r0_成功场景`）
    // ——runner 不知道、也不需要知道 client 有没有读到响应，它自己的日志只负责如实记录"我做
    // 到哪一步了"。client 侧"写完但没收到回应"这条链路已经在生产事故里被真实触发过、且
    // `request_fixed_raw`/`request_stream_core` 里新增的日志就长在那条真实失败过的代码路径
    // 上（见 `crates/forge-client/src/network/session.rs` 的改动），这里不重复造壳测它。

    /// 把 `tracing_subscriber::fmt` 的输出写进一个进程级共享 buffer，供测试断言。只装一次
    /// （`OnceLock`）——多个测试并发跑在同一进程里，`set_global_default` 只能成功一次；用
    /// 全局默认而不是 `with_default`（线程本地）是因为 `connect_pair` 内部会有真实网络 I/O
    /// 任务跑在 tokio 的其它 worker 线程上，线程本地 subscriber 会在跨线程时静默失效——这正是
    /// 「探针必须先证明自己合法」那条纪律：用错的能力（thread-local）会给出一个看似正常、
    /// 实则漏事件的假阴性。
    struct CaptureWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for CaptureWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    static LOG_BUF: std::sync::OnceLock<std::sync::Arc<std::sync::Mutex<Vec<u8>>>> = std::sync::OnceLock::new();

    fn install_log_capture() -> std::sync::Arc<std::sync::Mutex<Vec<u8>>> {
        LOG_BUF
            .get_or_init(|| {
                let buf: std::sync::Arc<std::sync::Mutex<Vec<u8>>> = Default::default();
                let buf_for_writer = buf.clone();
                let subscriber = tracing_subscriber::fmt()
                    .with_ansi(false)
                    .with_writer(move || CaptureWriter(buf_for_writer.clone()))
                    .finish();
                // 已经被别的测试装过全局默认时会返回 Err——那正是预期路径（同一进程只装一次），
                // 忽略即可，buf 本身是同一个静态单例，后装的测试仍然读得到全部历史事件。
                let _ = tracing::subscriber::set_global_default(subscriber);
                buf
            })
            .clone()
    }

    /// 只取本次测试自己那个 request_id 相关的行——多个测试共享同一个全局 buffer 时避免互相
    /// 串扰（真实并发跑测试时，另一个测试的事件会穿插在同一段文本里）。日志只保留 digest，
    /// 因此按同一个不可逆关联键过滤。
    fn lines_for(buf: &std::sync::Mutex<Vec<u8>>, request_id: &str) -> Vec<String> {
        let text = String::from_utf8_lossy(&buf.lock().unwrap()).to_string();
        let request_id_digest = super::request_id_log_key(request_id);
        text.lines().filter(|line| line.contains(&request_id_digest)).map(|s| s.to_string()).collect()
    }

    /// 造一条最小合法 changeset 请求需要的前置：workspace-init，拿到 rules_hash。抽出来是
    /// 因为三条测试（成功/未收完/已收完未应用）都要从同一个起点出发，只是之后的 body 不同。
    async fn init_workspace_for_r0_test(services: &Services, project: &str, workspace_tag: &str) -> (String, u64) {
        let cap = capability(project, None, vec![DataOperation::SyncWorkspaceInit, DataOperation::SyncChangeset]);
        let identity = super::request_identity(&{
            let mut c = cap;
            c.workspace_tag = Some(workspace_tag.to_string());
            c
        });
        let rules_hash = {
            use sha2::{Digest, Sha256};
            let canonical = serde_json::to_vec(&serde_json::json!({"exclude": []})).unwrap();
            format!("sha256:{:x}", Sha256::digest(canonical))
        };
        let init: forge_proto::generated::workspace_init_request::WorkspaceInitRequest =
            serde_json::from_value(serde_json::json!({"syncRules": {"exclude": []}, "syncRulesHash": rules_hash})).unwrap();
        let resp = services.sync.workspace_init(&identity, init).await.unwrap();
        (rules_hash, resp.manifest_version)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sync_r0_成功场景_完整边界日志链且可用同一个_request_id_串起来() {
        let buf = install_log_capture();
        let services = Arc::new(test_services());
        let (rules_hash, base_version) = init_workspace_for_r0_test(&services, "proj-r0-ok", "r0-ok").await;
        let mut cap = capability("proj-r0-ok", None, vec![DataOperation::SyncChangeset]);
        cap.workspace_tag = Some("r0-ok".into());
        let (client_conn, runner_conn, _e1, _e2) = connect_pair().await;
        let session = RunnerSession::new("ses_r0_ok".into(), cap, runner_conn.clone(), DATA_PLANE_WIRE_VERSION);

        // 空 changeset（0 upserts/deletes）——只关心边界日志链条本身，不关心业务内容。baseVersion
        // 必须是 workspace-init 返回的真实初始版本，不能猜 0（changeset::apply_blocking 会先查
        // 版本再查条目数，猜错的话会命中 VersionMismatch 而不是我们想验证的成功路径）。
        let meta = serde_json::json!({"baseVersion": base_version, "upserts": [], "deletes": []});
        let body = forge_proto::framing::encode_meta_then_bytes(&meta, &[]).unwrap();
        let request_id = "req_r0_success_0001";
        let header = DataRequestHeader {
            wire_version: DATA_PLANE_WIRE_VERSION,
            request_id: request_id.into(),
            operation: DataOperation::SyncChangeset,
            body_length: body.len() as u64,
            metadata: serde_json::json!({"project": "proj-r0-ok", "rulesHash": rules_hash, "workspaceTag": "r0-ok"}),
        };
        let (mut client_send, mut client_recv) = client_conn.open_bi().await.expect("client open_bi");
        write_json_frame(&mut client_send, &header).await.expect("写 header");
        client_send.write_all(&body).await.expect("写 body");
        client_send.finish().expect("client finish");

        let (runner_send, runner_recv) = runner_conn.accept_bi().await.expect("runner accept_bi");
        dispatch_client_stream(session, services, runner_send, runner_recv).await;

        let resp: DataResponseHeader = read_json_frame(&mut client_recv).await.expect("读 response");
        assert_eq!(resp.status, ResponseStatus::Ok, "空 changeset 应该成功应用");

        let lines = lines_for(&buf, request_id);
        let joined = lines.join("\n");
        for expected in [
            "sync 请求已收到（runner 侧，dispatch 入口）",
            "sync body 已收到并落盘（runner 侧，fsync 前）",
            "sync body fsync 完成（runner 侧）",
            "sync changeset 开始 apply（runner 侧）",
            "sync changeset apply 完成（runner 侧）",
            "sync changeset manifest 已提交（runner 侧）",
            "sync 响应已【本地写入传输层】完成",
        ] {
            assert!(joined.contains(expected), "成功场景缺少边界日志「{expected}」\n完整捕获：\n{joined}");
        }
        // 反证：确认这条 request_id 真的把它们串在一起，不是恰好全局只有一条 changeset 请求
        // 就蒙对了——`ok = true` 必须出现在 apply 完成那一行里。
        assert!(joined.contains("ok=true") || joined.contains("ok = true") || joined.contains("ok=Some(true)") || lines.iter().any(|l| l.contains("apply 完成") && l.contains("true")),
            "apply 完成那行应标注 ok=true\n{joined}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sync_r0_未收完场景_只到接收失败_不出现落盘之后的任何边界() {
        let buf = install_log_capture();
        let services = Arc::new(test_services());
        let (rules_hash, _base_version) = init_workspace_for_r0_test(&services, "proj-r0-short", "r0-short").await;
        let mut cap = capability("proj-r0-short", None, vec![DataOperation::SyncChangeset]);
        cap.workspace_tag = Some("r0-short".into());
        let (client_conn, runner_conn, _e1, _e2) = connect_pair().await;
        let session = RunnerSession::new("ses_r0_short".into(), cap, runner_conn.clone(), DATA_PLANE_WIRE_VERSION);

        let meta = serde_json::json!({"baseVersion": 0u64, "upserts": [], "deletes": []});
        let full_body = forge_proto::framing::encode_meta_then_bytes(&meta, &[0u8; 4096]).unwrap();
        // 只发一半，declared body_length 仍然是完整长度——模拟"未收完"：网络在传输中途断开，
        // 不是模拟一个格式错误的请求。
        let truncated = &full_body[..full_body.len() / 2];
        let request_id = "req_r0_truncated_0001";
        let header = DataRequestHeader {
            wire_version: DATA_PLANE_WIRE_VERSION,
            request_id: request_id.into(),
            operation: DataOperation::SyncChangeset,
            body_length: full_body.len() as u64,
            metadata: serde_json::json!({"project": "proj-r0-short", "rulesHash": rules_hash, "workspaceTag": "r0-short"}),
        };
        let (mut client_send, mut client_recv) = client_conn.open_bi().await.expect("client open_bi");
        write_json_frame(&mut client_send, &header).await.expect("写 header");
        client_send.write_all(truncated).await.expect("写 truncated body");
        // 提前 finish——模拟连接在body写完前就被切断的效果（stream 提前结束，声明长度对不上）。
        client_send.finish().expect("client finish（提前）");
        drop(client_send);

        let (runner_send, runner_recv) = runner_conn.accept_bi().await.expect("runner accept_bi");
        dispatch_client_stream(session, services, runner_send, runner_recv).await;

        // client 侧应该收到一个错误响应（body 截断映射为协议错误）；不强制具体 code，只关心
        // runner 侧日志边界。
        let _ = read_json_frame::<_, DataResponseHeader>(&mut client_recv).await;

        let lines = lines_for(&buf, request_id);
        let joined = lines.join("\n");
        assert!(joined.contains("sync 请求已收到（runner 侧，dispatch 入口）"), "至少要看到 dispatch 入口日志\n{joined}");
        assert!(joined.contains("sync body 接收失败（runner 侧）"), "应该看到接收失败边界\n{joined}");
        for must_not_appear in [
            "sync body 已收到并落盘",
            "sync body fsync 完成",
            "sync changeset 开始 apply",
            "sync changeset manifest 已提交",
        ] {
            assert!(!joined.contains(must_not_appear), "未收完场景不该出现「{must_not_appear}」（说明落盘阶段之后的代码被误执行了）\n{joined}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sync_r0_已收完未应用场景_到_apply失败_不出现_manifest已提交() {
        let buf = install_log_capture();
        let services = Arc::new(test_services());
        let (rules_hash, base_version) = init_workspace_for_r0_test(&services, "proj-r0-apply-fail", "r0-apply-fail").await;
        let mut cap = capability("proj-r0-apply-fail", None, vec![DataOperation::SyncChangeset]);
        cap.workspace_tag = Some("r0-apply-fail".into());
        let (client_conn, runner_conn, _e1, _e2) = connect_pair().await;
        let session = RunnerSession::new("ses_r0_apply_fail".into(), cap, runner_conn.clone(), DATA_PLANE_WIRE_VERSION);

        // meta 声明 1 个 file upsert，tar 里 0 个条目——EntryCountMismatch，在 body 已经完整
        // 落盘+fsync 之后才会被发现（parse 之后才知道数量对不上）。这正是"已收完，但应用失败"
        // 这一类场景的最小复现：不是网络问题，是内容问题，但发生的时间点在 fsync 之后。
        let meta = serde_json::json!({
            "baseVersion": base_version,
            "upserts": [{
                "kind": "file", "path": "will-not-exist-in-tar.bin", "mode": 0o644,
                "mtimeMs": 0u64, "size": 0u64,
                "sha256": "0".repeat(64),
            }],
            "deletes": [],
        });
        let body = forge_proto::framing::encode_meta_then_bytes(&meta, &[]).unwrap(); // 空 tar，0 条目
        let request_id = "req_r0_applyfail_0001";
        let header = DataRequestHeader {
            wire_version: DATA_PLANE_WIRE_VERSION,
            request_id: request_id.into(),
            operation: DataOperation::SyncChangeset,
            body_length: body.len() as u64,
            metadata: serde_json::json!({"project": "proj-r0-apply-fail", "rulesHash": rules_hash, "workspaceTag": "r0-apply-fail"}),
        };
        let (mut client_send, mut client_recv) = client_conn.open_bi().await.expect("client open_bi");
        write_json_frame(&mut client_send, &header).await.expect("写 header");
        client_send.write_all(&body).await.expect("写完整 body");
        client_send.finish().expect("client finish");

        let (runner_send, runner_recv) = runner_conn.accept_bi().await.expect("runner accept_bi");
        dispatch_client_stream(session, services, runner_send, runner_recv).await;

        let resp: DataResponseHeader = read_json_frame(&mut client_recv).await.expect("读 response");
        assert_eq!(resp.status, ResponseStatus::Error, "条目数不匹配必须被拒绝，不能静默通过");

        let lines = lines_for(&buf, request_id);
        let joined = lines.join("\n");
        for expected in [
            "sync 请求已收到（runner 侧，dispatch 入口）",
            "sync body 已收到并落盘（runner 侧，fsync 前）",
            "sync body fsync 完成（runner 侧）",
            "sync changeset 开始 apply（runner 侧）",
            "sync changeset apply 完成（runner 侧）",
        ] {
            assert!(joined.contains(expected), "已收完未应用场景应该走到「{expected}」\n{joined}");
        }
        assert!(
            !joined.contains("sync changeset manifest 已提交"),
            "apply 失败后绝不能出现 manifest 已提交——那会把「已收完未应用」误判成「已提交」\n{joined}"
        );
    }

    #[test]
    fn summarize_error_message_collapses_whitespace_and_truncates_on_utf8_boundary() {
        assert_eq!(summarize_error_message("  短错误\r\n\r\n  第二行\t第三段  "), "短错误 第二行 第三段");
        assert_eq!(summarize_error_message(" \r\n\t "), "");

        let exact_512 = "中".repeat(512);
        assert_eq!(summarize_error_message(&exact_512), exact_512);

        let over_512 = format!("前缀\n{}", "错".repeat(520));
        let summarized = summarize_error_message(&over_512);
        assert!(summarized.ends_with('…'), "超长消息应以省略号结尾: {summarized}");
        let body = summarized.strip_suffix('…').unwrap();
        assert_eq!(body.chars().count(), 512, "截断后正文应恰好保留 512 个 Unicode 字符");
        assert_eq!(body, format!("前缀 {}", "错".repeat(509)));

        // 不可信元数据拒绝不记录 error_message；服务错误记录收敛后的 error_message。
        let meta_err = DataPlaneError::new(DataErrorCode::InvalidMetadata, "metadata project(secret) 不一致");
        assert_eq!(error_message_for_log(&meta_err), None);
        let wrong_job = DataPlaneError::new(DataErrorCode::CapabilityWrongJob, "metadata jobId(secret) 不符");
        assert_eq!(error_message_for_log(&wrong_job), None);
        let internal = DataPlaneError::new(DataErrorCode::Internal, "runner bare 仓库损坏:\npacked object abc is corrupt");
        assert_eq!(
            error_message_for_log(&internal).as_deref(),
            Some("runner bare 仓库损坏: packed object abc is corrupt")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dispatch_logs_error_message_for_service_failure_without_leaking_metadata() {
        use tracing::instrument::WithSubscriber;
        use tracing_subscriber::prelude::*;

        let buf = install_log_capture();
        let events = CapturedEvents::default();
        let subscriber = tracing_subscriber::registry().with(events.clone());
        let services = Arc::new(test_services());
        let cap = capability("proj-dispatch-err-msg", None, vec![DataOperation::SyncManifestVersion]);
        let (client_conn, runner_conn, client_ep, runner_ep) = connect_pair().await;
        let session = RunnerSession::new("ses_dispatch_err_msg".into(), cap, runner_conn.clone(), DATA_PLANE_WIRE_VERSION);

        let request_id = "req_dispatch_err_msg_0001";
        let header = DataRequestHeader {
            wire_version: DATA_PLANE_WIRE_VERSION,
            request_id: request_id.into(),
            operation: DataOperation::SyncManifestVersion,
            body_length: 0,
            metadata: serde_json::json!({"project": "proj-dispatch-err-msg", "rulesHash": "sha256:0"}),
        };
        let (mut send, mut recv) = client_conn.open_bi().await.unwrap();
        write_json_frame(&mut send, &header).await.unwrap();
        send.finish().unwrap();

        let (runner_send, runner_recv) = runner_conn.accept_bi().await.unwrap();
        dispatch_client_stream(session, services, runner_send, runner_recv)
            .with_subscriber(subscriber)
            .await;

        let resp: DataResponseHeader = read_json_frame(&mut recv).await.unwrap();
        assert_eq!(resp.code, Some(DataErrorCode::NoWorkspace));
        drop(buf);

        let recorded = events.0.lock().unwrap().clone();
        let warn_event = recorded
            .iter()
            .find(|e| e.get("message").and_then(serde_json::Value::as_str) == Some("sync 处理失败（runner 侧）"))
            .expect("应记录 sync 处理失败（runner 侧）");
        let logged_msg = warn_event
            .get("error_message")
            .and_then(serde_json::Value::as_str)
            .expect("非元数据拒绝的服务端失败必须记录 error_message");
        assert!(logged_msg.contains("workspace 尚未初始化"), "实际 error_message: {logged_msg}");

        client_ep.close().await;
        runner_ep.close().await;
    }

    /// Iroh 数据面 `job.artifact` 编码协商测试：
    /// 1. 老客户端不带 `acceptEncoding` -> 原样 identity，metadata 不含 `encoding`；
    /// 2. 带 `offset`/`length`（Range 拉取）-> 跳过编码协商返回原字节切片；
    /// 3. 同项目命中基线（+17 KiB 错位）-> 返回 `zstd-patch`，Fixed `body_length` 精确，解码逐字节一致；
    /// 4. 跨项目提交同 `baseSha256` -> 绝不越权命中，降级 `fallbackReason: "base_miss"`；
    /// 5. 可压缩文件请求 `zstd` -> 返回 `encoding: "zstd"` 并正确解码。
    #[tokio::test]
    async fn dispatch_job_artifact_supports_zstd_patch_full_range_and_project_isolation() {
        use sha2::{Digest, Sha256};

        let uniq = format!(
            "forge-runner-iroh-zstd-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(&uniq);
        let log_dir = root.join("logs");
        let ws_dir = root.join("ws");
        std::fs::create_dir_all(&log_dir).unwrap();
        std::fs::create_dir_all(&ws_dir).unwrap();

        let ctx = Arc::new(crate::services::ServiceContext {
            runner_id: "run_iroh_zstd".into(),
            workspace_store: Arc::new(crate::sync::WorkspaceStore::new(ws_dir.clone())),
            git_repos: Arc::new(crate::gitbase::GitRepoStore::new(ws_dir.clone())),
            mgr: Arc::new(crate::mgr::ManagerClient::new("http://127.0.0.1:1")),
            runner_token: Arc::new("test-token".into()),
            log_dir: log_dir.clone(),
            log_broadcast: Arc::new(crate::exec::logs::LogBroadcastRegistry::new()),
            owner: crate::ownership::WorkspaceOwner::default(),
            limits: crate::services::ServiceLimits {
                max_sync_bytes: 2 * 1024 * 1024 * 1024,
                max_entries: 200_000,
                max_expanded_bytes: 8 * 1024 * 1024 * 1024,
            },
            artifact_codec: Arc::new(crate::exec::artifact_codec::ArtifactCodec::with_defaults(&ws_dir)),
        });
        let services = Services::new(ctx.clone());

        // 构造 2 MiB 伪随机基线 + 头部插入 17 KiB 错位的新 .tar
        let base_size = 2 * 1024 * 1024usize;
        let mut base_bytes = vec![0u8; base_size];
        let mut rng: u64 = 0x7777_8888_9999_aaaa;
        for chunk in base_bytes.chunks_exact_mut(8) {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            chunk.copy_from_slice(&rng.to_le_bytes());
        }
        let mut new_bytes = Vec::with_capacity(base_size + 17 * 1024);
        new_bytes.extend(std::iter::repeat_n(b'I', 17 * 1024));
        new_bytes.extend_from_slice(&base_bytes);

        let base_path = ws_dir.join("base.tar");
        let new_path = ws_dir.join("sim.app.tar");
        let comp_path = ws_dir.join("comp.tar");
        let comp_bytes = vec![b'Z'; 256 * 1024];
        std::fs::write(&base_path, &base_bytes).unwrap();
        std::fs::write(&new_path, &new_bytes).unwrap();
        std::fs::write(&comp_path, &comp_bytes).unwrap();

        let hex_sha = |data: &[u8]| -> String {
            Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
        };
        let base_sha = hex_sha(&base_bytes);
        let new_sha = hex_sha(&new_bytes);
        let comp_sha = hex_sha(&comp_bytes);

        ctx.artifact_codec
            .base_store()
            .record_artifact("prj_iroh_a", "sim.app.tar", &base_sha, &base_path, base_bytes.len() as u64)
            .unwrap();

        for (job_id, project_id) in [("job_iroh_a", "prj_iroh_a"), ("job_iroh_b", "prj_iroh_b")] {
            crate::exec::artifact_manifest::persist(
                &log_dir,
                job_id,
                &crate::exec::artifact_manifest::ArtifactManifest {
                    job_secret: "js_iroh".into(),
                    project_id: project_id.into(),
                    workspace: ws_dir.to_string_lossy().into_owned(),
                    artifacts: vec![
                        crate::exec::artifact_manifest::ArtifactManifestItem {
                            name: "sim.app.tar".into(),
                            relative_path: "sim.app.tar".into(),
                            size: new_bytes.len() as u64,
                            sha256: Some(new_sha.clone()),
                        },
                        crate::exec::artifact_manifest::ArtifactManifestItem {
                            name: "comp.tar".into(),
                            relative_path: "comp.tar".into(),
                            size: comp_bytes.len() as u64,
                            sha256: Some(comp_sha.clone()),
                        },
                    ],
                },
            )
            .await
            .unwrap();
        }

        async fn call_artifact(
            services: &Services,
            job_id: &str,
            metadata: serde_json::Value,
        ) -> (DataResponseHeader, Vec<u8>) {
            let cap = capability("proj-iroh", Some(job_id), vec![DataOperation::JobArtifact]);
            let req_header = DataRequestHeader {
                wire_version: DATA_PLANE_WIRE_VERSION,
                request_id: "req_art_1".into(),
                operation: DataOperation::JobArtifact,
                body_length: 0,
                metadata,
            };
            let mut out = Vec::new();
            let mut empty_in: &[u8] = &[];
            dispatch_operation(&cap, services, &req_header, &mut out, &mut empty_in)
                .await
                .unwrap();
            let mut cursor = std::io::Cursor::new(out);
            let resp_header: DataResponseHeader = read_json_frame(&mut cursor).await.unwrap();
            let body_len = resp_header.body_length.unwrap() as usize;
            let mut body = vec![0u8; body_len];
            tokio::io::AsyncReadExt::read_exact(&mut cursor, &mut body)
                .await
                .unwrap();
            (resp_header, body)
        }

        // 1. 老客户端（不带 acceptEncoding）
        let (hdr, body) = call_artifact(
            &services,
            "job_iroh_a",
            serde_json::json!({"jobId": "job_iroh_a", "index": 0}),
        )
        .await;
        assert_eq!(hdr.mode, ResponseMode::Fixed);
        assert!(hdr.metadata.get("encoding").is_none());
        assert_eq!(body, new_bytes);

        // 2. Range 请求跳过协商
        let (hdr, body) = call_artifact(
            &services,
            "job_iroh_a",
            serde_json::json!({
                "jobId": "job_iroh_a",
                "index": 0,
                "offset": 10,
                "length": 32,
                "acceptEncoding": "zstd-patch,zstd",
                "baseSha256": base_sha,
            }),
        )
        .await;
        assert!(hdr.metadata.get("encoding").is_none());
        assert_eq!(body, &new_bytes[10..42]);

        // 3. 同项目 zstd-patch（+17 KiB 错位）
        let (hdr, body) = call_artifact(
            &services,
            "job_iroh_a",
            serde_json::json!({
                "jobId": "job_iroh_a",
                "index": 0,
                "acceptEncoding": "zstd-patch,zstd",
                "baseSha256": base_sha,
                "maxWindowLog": 31,
            }),
        )
        .await;
        assert_eq!(hdr.mode, ResponseMode::Fixed);
        assert_eq!(hdr.metadata["totalSize"].as_u64(), Some(new_bytes.len() as u64));
        if forge_proto::artifact_encoding::supports_zstd_patch() {
            assert_eq!(hdr.metadata["encoding"].as_str(), Some("zstd-patch"));
            assert!(body.len() < 128 * 1024, "Iroh zstd-patch 体积应远小于原文件，实际 {}", body.len());
            let mut raw = zstd::stream::raw::Decoder::with_ref_prefix(&base_bytes).unwrap();
            raw.set_parameter(zstd::zstd_safe::DParameter::WindowLogMax(31)).unwrap();
            let mut decoded = Vec::new();
            {
                let mut writer = zstd::stream::zio::Writer::new(&mut decoded, raw);
                std::io::Write::write_all(&mut writer, &body).unwrap();
                writer.finish().unwrap();
            }
            assert_eq!(decoded, new_bytes);
        }

        // 4. 跨项目不越权命中
        let (hdr, _body) = call_artifact(
            &services,
            "job_iroh_b",
            serde_json::json!({
                "jobId": "job_iroh_b",
                "index": 0,
                "acceptEncoding": "zstd-patch,zstd",
                "baseSha256": base_sha,
                "maxWindowLog": 31,
            }),
        )
        .await;
        assert_ne!(hdr.metadata["encoding"].as_str(), Some("zstd-patch"));
        assert_eq!(hdr.metadata["fallbackReason"].as_str(), Some("base_miss"));

        // 5. 全量 zstd
        let (hdr, body) = call_artifact(
            &services,
            "job_iroh_a",
            serde_json::json!({
                "jobId": "job_iroh_a",
                "index": 1,
                "acceptEncoding": "zstd",
            }),
        )
        .await;
        assert_eq!(hdr.metadata["encoding"].as_str(), Some("zstd"));
        assert!(body.len() < 4096);
        assert_eq!(zstd::stream::decode_all(&body[..]).unwrap(), comp_bytes);

        let _ = std::fs::remove_dir_all(&root);
    }
}
