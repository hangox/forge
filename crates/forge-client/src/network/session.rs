//! D 档 T18：client 侧 Iroh session（13-03 §9）。
//!
//! `IrohSession` 包装一条 client↔runner 的 Iroh Connection：`connect` 完成 SessionOpen →
//! SessionAccepted 握手（control stream），之后每个 operation 走一条新的 bidi stream
//! （DataRequestHeader → body → DataResponseHeader → body）。`SessionPool` 按 `SessionKey`
//! 缓存 + singleflight 复用，避免同一 (runner, scope) 并发建 N 条 session。

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use forge_proto::data_plane::{
    ClientControlFrame, DataErrorCode, DataOperation, DataRequestHeader, DataResponseHeader,
    LogStreamFrame, ResponseMode, ResponseStatus, RunnerControlFrame, DATA_PLANE_WIRE_VERSION,
};
use forge_proto::framing::{copy_exact_with_limit, read_json_frame, write_json_frame};
use futures_util::StreamExt;
use iroh::endpoint::{Connection, Endpoint, LocalTransportAddr, Path, PathEvent, PathEventStream, RecvStream};
use iroh::{EndpointAddr, EndpointId, RelayUrl, TransportAddr};
use serde::de::DeserializeOwned;
use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};

use crate::api::Rejected;
use crate::network::transport::{BodySource, LogSink};
use crate::sync::progress::ByteMeter;

/// Fixed JSON 响应的 body 上限（防御值，控制 header 声明长度先于分配被校验）。
const MAX_RESPONSE_BODY_BYTES: u64 = 1024 * 1024 * 1024;

/// `Stopped` 之后等待同一 operation stream 的应用层拒绝响应的最长时间。
/// runner 在停止接收 body 前已经生成错误帧；给本地调度和 relay 路径 1 秒把该帧送到 client，
/// 同时保留无响应路径的有界失败。延迟行为由 `early_rejection_accepts_delayed_response` 固化。
const EARLY_REJECTION_RESPONSE_TIMEOUT: Duration = Duration::from_secs(1);

/// R0 可观测性（2026-09-08，docs/testing/09 那次 6MB changeset 上传排查）：传输进展日志的
/// 限频间隔。目的只是让"还在等/还在传"这件事在长耗时操作期间可见，不是逐包刷屏——大 payload
/// 会把日志淹掉，见 team-lead 的四条硬约束之一。
const PROGRESS_LOG_INTERVAL: Duration = Duration::from_secs(10);

/// 在 `fut` 完成前，每隔 `interval` 调一次 `on_tick(已等待时长)`——给长耗时网络操作加限频进展
/// 日志的通用包装，不改变 `fut` 本身的行为/返回值（R0：只加可观测性，不改行为）。
///
/// 【为什么不用逐字节计数】`fut` 通常是 `copy_exact_with_limit` 这类不暴露"已传字节数"中间
/// 状态的黑盒 future（forge-proto 的共享原语，不为诊断目的改造它的签名）——这里退而求其次，
/// 只报告"已经等了多久"，配合调用方自己打印的 declared length，足够定位"卡在哪个阶段"。
async fn tick_while_pending<T>(fut: impl Future<Output = T>, interval: Duration, mut on_tick: impl FnMut(Duration)) -> T {
    tokio::pin!(fut);
    let started = Instant::now();
    loop {
        tokio::select! {
            biased;
            output = &mut fut => return output,
            _ = tokio::time::sleep(interval) => on_tick(started.elapsed()),
        }
    }
}

/// 取当前 selected 路径的诊断摘要（kind/relay/RTT），供失败日志使用——**只在失败时调用**，
/// 不在成功路径上额外分配（`freeze()` 会克隆整个 state）。
fn selected_path_summary(tracker: &NetworkPathTracker) -> Option<PullNetworkPathSample> {
    tracker.freeze().final_paths.into_iter().find(|p| p.selected)
}

/// 已签发 capability（`api/manager.rs` 的 issue 响应 + expiresAt）。`job_id` 是 job scope 的
/// capability 才有的字段（workspace scope 为 None），proxy.tcp 的 jobId 校验要它。
pub struct IssuedCapability {
    pub token: String,
    pub expires_at_ms: u64,
    pub job_id: Option<String>,
}

/// runner 在 operation 流上回了 `SessionRejected` 控制帧——session 已不可用（过期/被关）。
///
/// 【为什么是类型不是字符串】2026-08-29 的缓解把 code/retryable 揉进 anyhow 错误消息里
/// （"人读得懂、程序读不懂"）。程序想判断"要不要重建 session 重开"时只能 grep 文案——文案
/// 一改，重开就静默失效，而失效的表现和"没到过期"完全一样（§㊽ 的反面教材）。这里单独提一个
/// 类型：调用方用 `err.downcast_ref::<SessionRejectedError>()` 按类型判断，人话消息保留在
/// `Display` 里一字不改。
#[derive(Debug, Clone)]
pub struct SessionRejectedError {
    pub code: DataErrorCode,
    pub retryable: bool,
    pub message: String,
}

impl SessionRejectedError {
    /// capability 过期吗——这是"要不要重建 session 重开"的唯一判据，走类型不 grep 消息。
    pub fn is_capability_expired(&self) -> bool {
        self.code == DataErrorCode::CapabilityExpired
    }
}

impl std::fmt::Display for SessionRejectedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 人话文案与 2026-08-29 缓解版一字不改（含 code/retryable/原始 message 的展开）。
        write!(
            f,
            "session 已不可用：runner 在 operation 流上回了 SessionRejected（code={:?}, retryable={}）\
             ——{}。这通常意味着 Iroh session 的 capability 已过期（workspace capability TTL 默认 300s；\
             Iroh session 目前没有自动续期，长时间同步中途过期是已知形态）——重新发起同步（会重建 session）\
             即可恢复；如果同步本身耗时异常地长（比如 git bundle 全量重传），先查那个",
            self.code, self.retryable, self.message
        )
    }
}

impl std::error::Error for SessionRejectedError {}

/// 判断一个 anyhow 错误链里是否藏着「capability 过期」的 `SessionRejected`——被动重开的唯一判据。
/// 走类型 downcast（遍历 chain，容忍 `.context(...)` 包裹），不 grep 错误消息。
pub fn is_capability_expired(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<SessionRejectedError>()
            .is_some_and(SessionRejectedError::is_capability_expired)
    })
}

/// 一条已建立的 Iroh session（13-03 §9.1）。
pub struct IrohSession {
    connection: Connection,
    session_id: String,
    wire_version: u16,
    /// SessionAccepted 返回的「允许 operation」集合——request_fixed 前校验 operation 在集合内。
    operations: HashSet<DataOperation>,
    /// capability 的 jobId（job scope 才有；proxy.tcp 校验 metadata.jobId 用）。
    job_id: Option<String>,
    expires_at_ms: AtomicU64,
    /// 网络路径观测追踪器（design/20 §4.5/§7.4）——session 建立即创建，由 `spawn_path_logger`
    /// 同一个 path_events 消费任务更新，`IrohRunnerTransport` 经 `path_tracker()` 暴露给
    /// collector，`finish()` 时冻结。**tracker 不持 `Arc<IrohSession>`**，只复用 path logger
    /// 任务手里的 `Connection` clone（见 NetworkPathTracker 文档），不重演 T18/T23 强引用泄漏。
    path_tracker: Arc<NetworkPathTracker>,
}

impl IrohSession {
    /// connect：descriptor → EndpointAddr → `endpoint.connect` → open control stream →
    /// SessionOpen → SessionAccepted（13-03 §9.1 步骤 1-6）。
    pub async fn connect(
        endpoint: &Endpoint,
        runner: &forge_proto::generated::endpoint_descriptor::EndpointDescriptor,
        capability: IssuedCapability,
        timeout: std::time::Duration,
    ) -> Result<Arc<Self>> {
        let addr = descriptor_to_endpoint_addr(runner)?;
        let connection = tokio::time::timeout(timeout, endpoint.connect(addr, forge_proto::data_plane::FORGE_DATA_ALPN))
            .await
            .context("连接 runner 超时")?
            .context("连接 runner 失败")?;

        let (mut send, mut recv) = connection.open_bi().await.context("open control stream 失败")?;
        let client_nonce = new_nonce();
        let IssuedCapability { token, job_id, .. } = capability;
        let open = ClientControlFrame::SessionOpen {
            wire_version: DATA_PLANE_WIRE_VERSION,
            capability: token,
            client_nonce,
        };
        write_json_frame(&mut send, &open).await.context("写 SessionOpen 失败")?;

        let accepted: RunnerControlFrame = read_json_frame(&mut recv).await.context("读 SessionAccepted 失败")?;
        match accepted {
            RunnerControlFrame::SessionAccepted {
                session_id,
                expires_at,
                accepted_operations,
                limits: _,
            } => {
                // 🔴 缺陷①（复核，e644646）：订阅必须先于初始快照。Iroh 的 `path_events()` 是
                // broadcast subscribe、不回放历史——若先 initialize 再订阅，两者之间的事件永久
                // 丢失，且 missedEventCount 不响（它只管订阅后的 Lagged）。begin_path_observation
                // 的签名与实现把「先订阅、后快照」钉死，窗口消失，初始快照仍非空（§7.4 #2）。
                let (path_events, path_tracker) = begin_path_observation(&connection);
                let session = Arc::new(Self {
                    connection,
                    session_id,
                    wire_version: DATA_PLANE_WIRE_VERSION,
                    operations: accepted_operations.into_iter().collect(),
                    job_id,
                    expires_at_ms: AtomicU64::new(expires_at),
                    path_tracker,
                });
                // 13-03 §13.1：session 建立后起 accept loop，处理 runner 发起的 proxy.tcp stream。
                spawn_proxy_accept_loop(&session);
                // 13-06 §七 + design/20 §7.4：pathKind 结构化日志 + NetworkPathTracker 更新，
                // 共用同一个 path_events 消费任务（禁止再起第二个订阅者）。
                spawn_path_logger(&session, path_events);
                Ok(session)
            }
            RunnerControlFrame::SessionRejected { code, message, .. } => {
                bail!("session 被拒绝: {:?} {}", code, message)
            }
            other => bail!("预期 SessionAccepted，实际 {:?}", other),
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    /// 网络路径观测追踪器（design/20 §4.5/§7.4）——`IrohRunnerTransport` 经它暴露给 collector。
    pub fn path_tracker(&self) -> &Arc<NetworkPathTracker> {
        &self.path_tracker
    }

    /// capability 的 jobId（job scope；workspace scope 为 None）。
    pub fn job_id(&self) -> Option<&str> {
        self.job_id.as_deref()
    }

    pub fn expires_at_ms(&self) -> u64 {
        self.expires_at_ms.load(Ordering::SeqCst)
    }

    pub fn allows(&self, operation: DataOperation) -> bool {
        self.operations.contains(&operation)
    }

    /// 发一个 Fixed 请求（13-03 §9.1 request_fixed）：open_bi → 写 header + body → finish →
    /// 读 response header + Fixed body → 反序列化。数据面错误映射成 `Rejected`（无 HTTP status）。
    ///
    /// 实现上只是 `request_fixed_raw` 套一层 JSON 反序列化——原始字节 + 响应 metadata 的读取
    /// 逻辑不重复一份，见该方法文档（#57 APK 差量 range 请求复用的正是这份底层实现）。
    pub async fn request_fixed<M, R>(
        &self,
        operation: DataOperation,
        metadata: &M,
        body: BodySource,
    ) -> Result<Result<R, Rejected>>
    where
        M: Serialize,
        R: DeserializeOwned,
    {
        match self.request_fixed_raw(operation, metadata, body, MAX_RESPONSE_BODY_BYTES).await? {
            Ok((buf, _metadata)) => {
                let parsed: R = serde_json::from_slice(&buf).context("反序列化响应体失败")?;
                Ok(Ok(parsed))
            }
            Err(rejected) => Ok(Err(rejected)),
        }
    }

    /// `request_fixed` 的底层实现：拿 Fixed 响应的原始字节 + 响应 header 的 `metadata`（不做
    /// JSON 反序列化）。`request_fixed<M, R>` 只需要原始字节反序列化成 `R`、丢弃 metadata；
    /// **#57 APK 差量拉取的 `job.artifact` range 请求不一样**——要的正是"这段字节本身"（不是
    /// 能反序列化成某个类型的 JSON），且需要读 `metadata.totalSize`（对应 HTTP `Content-Range`
    /// 里的总大小语义，`network/transport.rs` 的 `IrohRunnerTransport::fetch_artifact_range`
    /// 用它）——所以拆出这一层给两个调用方共用，不重复"开流、发 header+body、读 Fixed 响应"
    /// 这一整套逻辑。
    pub async fn request_fixed_raw<M>(
        &self,
        operation: DataOperation,
        metadata: &M,
        body: BodySource,
        max_len: u64,
    ) -> Result<Result<(Vec<u8>, serde_json::Value), Rejected>>
    where
        M: Serialize,
    {
        // 发请求：Bytes 走内存（整发），File 走流式（分块读文件写 SendStream，不整读内存——
        // 10GiB 级 git bundle 不能 body_to_bytes）。
        let finish_meter = match &body {
            BodySource::File { meter, .. } => meter.clone(),
            BodySource::Bytes(_) => None,
        };
        let _finish_guard = FinishTransferGuard(finish_meter);
        let outcome: Result<(RecvStream, DataResponseHeader), Rejected> = match body {
            BodySource::Bytes(bytes) => self.request_stream(operation, metadata, &bytes).await?,
            BodySource::File { path, length, meter } => {
                let file = tokio::fs::File::open(&path).await.context("打开请求体文件失败")?;
                let reader = crate::sync::progress::CountingReader::new(file, meter.clone());
                self.request_stream_core(operation, metadata, length, reader, meter).await?
            }
        };
        let (mut recv, resp) = match outcome {
            Ok(x) => x,
            Err(rejected) => return Ok(Err(rejected)),
        };
        if resp.mode != ResponseMode::Fixed {
            bail!("预期 Fixed 响应，实际 {:?}", resp.mode);
        }
        let len = resp.body_length.context("Fixed 响应缺 bodyLength")?;
        // 先按上限 clamp 再分配——copy_exact_with_limit 会校验 len ≤ 上限，但 with_capacity 在
        // 校验之前，clamp 避免 runner 报超大 body_length 时先尝试分配 10GB 再被拦下。
        let mut buf = Vec::with_capacity((len as usize).min(max_len as usize));
        // 🔴 R0：这是 2026-09-08 那次排查里真正失败的那一步——响应 header 已经合法读到（意味着
        // runner 已经处理完并开始回应），但读 body 本身在网络层被切断。request_id 用响应 header
        // 回显的那个（协议保证与请求时一致），不需要另外往下传参数。
        let body_read_started = Instant::now();
        let copy_result = tick_while_pending(copy_exact_with_limit(&mut recv, &mut buf, len, max_len), PROGRESS_LOG_INTERVAL, |elapsed| {
            tracing::info!(
                operation = ?operation, request_id = %resp.request_id,
                elapsed_ms = elapsed.as_millis() as u64, response_body_length = len,
                "sync 仍在读取响应 body"
            );
        })
        .await;
        if let Err(err) = &copy_result {
            let path = selected_path_summary(&self.path_tracker);
            tracing::warn!(
                operation = ?operation, request_id = %resp.request_id, session_id = %self.session_id,
                elapsed_ms = body_read_started.elapsed().as_millis() as u64, response_body_length = len,
                path = ?path, error = %format!("{err:#}"),
                "sync 读响应 body 失败——响应 header 已收到（说明 runner 已处理完），但 body 未读完，\
                 无法确认 runner 侧结果是否已被 client 观察到"
            );
        }
        copy_result.context("读响应 body 失败")?;
        Ok(Ok((buf, resp.metadata)))
    }

    /// Framed 流式请求（job.logs，13-01 §8.1）：读 header（Framed）后逐帧读 `LogStreamFrame`
    /// 喂给 sink，直到 `Done`。
    pub async fn request_framed_logs<M>(
        &self,
        operation: DataOperation,
        metadata: &M,
        sink: &mut dyn LogSink,
    ) -> Result<Result<(), Rejected>>
    where
        M: Serialize,
    {
        let (mut recv, resp) = match self.request_stream(operation, metadata, &[]).await? {
            Ok(x) => x,
            Err(rejected) => return Ok(Err(rejected)),
        };
        if resp.mode != ResponseMode::Framed {
            bail!("预期 Framed 响应，实际 {:?}", resp.mode);
        }
        loop {
            let frame: LogStreamFrame = read_json_frame(&mut recv).await.context("读日志帧失败")?;
            match frame {
                LogStreamFrame::Done { .. } => break,
                // 静默期保活帧：传输层细节，跳过、不进 sink（不是日志内容）。
                LogStreamFrame::Heartbeat => {}
                frame => sink.on_frame(frame).await.context("日志 sink 处理帧失败")?,
            }
        }
        Ok(Ok(()))
    }

    /// Fixed 原始字节流式请求：完成握手与 header 校验后直接返回 `(recv, body_length, metadata)`，
    /// 供调用方根据 `metadata["encoding"]` 在读流前选择流式落盘或 `zstd`/`zstd-patch` 解码器。
    pub async fn request_fixed_stream<M>(
        &self,
        operation: DataOperation,
        metadata: &M,
        body: BodySource,
        max_len: u64,
    ) -> Result<Result<(RecvStream, u64, serde_json::Value), Rejected>>
    where
        M: Serialize,
    {
        let body_bytes = body_to_bytes(body).await?;
        let (recv, resp) = match self.request_stream(operation, metadata, &body_bytes).await? {
            Ok(x) => x,
            Err(rejected) => return Ok(Err(rejected)),
        };
        if resp.mode != ResponseMode::Fixed {
            bail!("预期 Fixed 响应，实际 {:?}", resp.mode);
        }
        let len = resp.body_length.context("Fixed 响应缺 bodyLength")?;
        if len > max_len {
            bail!("Fixed 响应 bodyLength={len} 超过上限 {max_len}");
        }
        Ok(Ok((recv, len, resp.metadata)))
    }

    /// Fixed 原始字节流式请求（job.artifact）：把 Fixed body 流式写到 `writer`（不整读内存），
    /// 供大文件产物下载。`max_len` 是防御上限。
    #[allow(dead_code)]
    pub async fn request_fixed_into<M>(
        &self,
        operation: DataOperation,
        metadata: &M,
        body: BodySource,
        max_len: u64,
        writer: &mut (impl AsyncWrite + Unpin),
    ) -> Result<Result<(), Rejected>>
    where
        M: Serialize,
    {
        let (mut recv, len, _metadata) =
            match self.request_fixed_stream(operation, metadata, body, max_len).await? {
                Ok(x) => x,
                Err(rejected) => return Ok(Err(rejected)),
            };
        copy_exact_with_limit(&mut recv, writer, len, max_len)
            .await
            .context("写产物 body 失败")?;
        Ok(Ok(()))
    }

    /// 私有：发请求（open_bi → header + body → finish → 读 response header + validate + 错误映射），
    /// 成功返回 `(recv, response_header)` 让调用方决定怎么读 body（JSON / Framed / 流式写盘）。
    async fn request_stream<M>(
        &self,
        operation: DataOperation,
        metadata: &M,
        body: &[u8],
    ) -> Result<Result<(RecvStream, DataResponseHeader), Rejected>>
    where
        M: Serialize,
    {
        self.request_stream_core(operation, metadata, body.len() as u64, body, None).await
    }

    /// `request_stream` 的流式核心：body 从 `AsyncRead` 分块读、分块写进 SendStream（**不整读内存**，
    /// 供 `BodySource::File` 的 10GiB 级 git bundle 流式发送）。`body_length` 由调用方提供（已知长度）。
    async fn request_stream_core<M, B>(
        &self,
        operation: DataOperation,
        metadata: &M,
        body_length: u64,
        mut body: B,
        meter: Option<std::sync::Arc<crate::sync::progress::ByteMeter>>,
    ) -> Result<Result<(RecvStream, DataResponseHeader), Rejected>>
    where
        M: Serialize,
        B: AsyncRead + Unpin,
    {
        let request_id = new_request_id();
        let started = Instant::now();
        if let Some(meter) = &meter {
            meter.set_total(body_length);
        }
        tracing::info!(
            operation = ?operation, request_id = %request_id, session_id = %self.session_id,
            body_length, "sync 请求发起（client 侧）"
        );
        let (mut send, mut recv) = self.connection.open_bi().await.context("open operation stream 失败")?;
        let header = DataRequestHeader {
            wire_version: self.wire_version,
            request_id: request_id.clone(),
            operation,
            body_length,
            metadata: serde_json::to_value(metadata).context("序列化 metadata 失败")?,
        };
        write_json_frame(&mut send, &header).await.context("写请求 header 失败")?;
        let mut buf = [0u8; 64 * 1024];
        let mut written: u64 = 0;
        let mut last_progress_log = Instant::now();
        let write_error = loop {
            let n = body.read(&mut buf).await.context("读请求 body 失败")?;
            if n == 0 {
                break None;
            }
            if let Err(err) = send.write_all(&buf[..n]).await {
                break Some(err);
            }
            written += n as u64;
            if last_progress_log.elapsed() >= PROGRESS_LOG_INTERVAL {
                tracing::info!(
                    operation = ?operation, request_id = %request_id, written, body_length,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "sync 请求 body 写入进展（本地写入传输层，不代表对端已收到）"
                );
                last_progress_log = Instant::now();
            }
        };
        let resp = match write_error {
            Some(err) => {
                let response = read_rejection_after_write_error(&mut recv, &header.request_id, err).await?;
                tracing::info!(
                    operation = ?operation, request_id = %request_id, written, body_length,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "sync 收到 runner 提前拒绝响应"
                );
                response
            }
            None => {
                send.finish().map_err(|e| anyhow!("finish 请求流失败: {e}"))?;
                // `FinishTransferGuard` 会在整个 request future（包括等待 runner response）结束时
                // 清理 transfer_active；在此之前 reporter 可据 sent>=total 展示 applying。
                // 🔴 命名必须精确到"本地写入传输层"——不能读成"对端已收到"或"已应用"。这次排查的
                // 整个困惑就是从这类歧义来的：写完不代表 runner 收到，收到不代表落盘，落盘不代表应用，
                // 应用不代表 client 读到了响应。四者在故障时完全同形，日志字段名必须把它们分开。
                tracing::info!(
                    operation = ?operation, request_id = %request_id, session_id = %self.session_id,
                    written, body_length, elapsed_ms = started.elapsed().as_millis() as u64,
                    "sync 请求 body 已【本地写入传输层】完成——不代表 runner 已收到/已应用"
                );

                let header_wait_started = Instant::now();
                let header_result = tick_while_pending(read_response_header(&mut recv), PROGRESS_LOG_INTERVAL, |elapsed| {
                    tracing::info!(
                        operation = ?operation, request_id = %request_id,
                        elapsed_ms = elapsed.as_millis() as u64,
                        "sync 仍在等待 runner 响应 header（自本地写入完成起计时）"
                    );
                })
                .await;
                match header_result {
                    Ok(resp) => {
                        tracing::info!(
                            operation = ?operation, request_id = %request_id,
                            elapsed_ms = header_wait_started.elapsed().as_millis() as u64,
                            total_elapsed_ms = started.elapsed().as_millis() as u64,
                            "sync 收到 runner 响应 header"
                        );
                        resp
                    }
                    Err(err) => {
                        let path = selected_path_summary(&self.path_tracker);
                        tracing::warn!(
                            operation = ?operation, request_id = %request_id, session_id = %self.session_id,
                            elapsed_ms = header_wait_started.elapsed().as_millis() as u64,
                            total_elapsed_ms = started.elapsed().as_millis() as u64,
                            capability_expires_at_ms = self.expires_at_ms(),
                            path = ?path,
                            error = %format!("{err:#}"),
                            "sync 读响应 header 失败——本地写入已完成，但无法确认 runner 是否已收到/已应用这次请求"
                        );
                        return Err(err);
                    }
                }
            }
        };
        resp.validate().map_err(|e| anyhow!("响应 header 不合法: {e}"))?;
        if resp.status == ResponseStatus::Error {
            return Ok(Err(Rejected {
                http_status: None,
                code: resp.code.map(data_error_code_str),
                message: resp.message.unwrap_or_default(),
                retryable: None,
            }));
        }
        Ok(Ok((recv, resp)))
    }

    /// renew：control stream 上发 SessionRenew（13-03 §9.1），用于 capability 到期前刷新。
    pub async fn renew(&self, capability: String) -> Result<()> {
        let (mut send, mut recv) = self.connection.open_bi().await.context("open renew stream 失败")?;
        write_json_frame(&mut send, &ClientControlFrame::SessionRenew { capability })
            .await
            .context("写 SessionRenew 失败")?;
        match read_json_frame::<_, RunnerControlFrame>(&mut recv).await.context("读 SessionRenewed 失败")? {
            RunnerControlFrame::SessionRenewed { expires_at } => {
                self.expires_at_ms.store(expires_at, Ordering::SeqCst);
                // R0：留一条"最后一次成功续租"的痕迹——排查"是不是租约到期"这类问题时，
                // 不需要再去猜 client 到底续没续到最新值。
                tracing::info!(session_id = %self.session_id, lease_until_ms = expires_at, "session 续租成功");
                Ok(())
            }
            RunnerControlFrame::SessionRejected { code, message, .. } => {
                bail!("session renew 被拒绝: {:?} {}", code, message)
            }
            other => bail!("预期 SessionRenewed，实际 {:?}", other),
        }
    }
}

/// 对端提前拒绝大body时，丢弃接收流会发STOP_SENDING，而拒绝原因仍在反向流里。
/// 仅Stopped尝试取回它；真正断连不额外等待。没有有效拒绝时，保留原始写错误及其类型。
async fn read_rejection_after_write_error(
    recv: &mut RecvStream,
    request_id: &str,
    error: iroh::endpoint::WriteError,
) -> Result<DataResponseHeader> {
    let stopped = matches!(error, iroh::endpoint::WriteError::Stopped(_));
    let write_error = anyhow!(error).context("写请求 body 失败");
    if !stopped {
        return Err(write_error);
    }
    // 只等对端通常已发出的错误帧，不发新请求、不重试；无响应也必须有界失败。
    // 错误响应的 wire 形态是 Fixed + bodyLength=0，不能只靠 validate() 接受 Framed/Duplex。
    match tokio::time::timeout(EARLY_REJECTION_RESPONSE_TIMEOUT, read_response_header(recv)).await {
        Ok(Ok(response))
            if response.status == ResponseStatus::Error
                && response.mode == ResponseMode::Fixed
                && response.body_length == Some(0)
                && response.request_id == request_id
                && response.validate().is_ok() => Ok(response),
        // session级拒绝没有requestId；保留既有的类型化过期信号，让上层按原规则重开。
        Ok(Err(err)) if err.downcast_ref::<SessionRejectedError>().is_some() => Err(err),
        // 超时、截断/坏帧、不相干响应，以及body没写完却收到成功，都不能冒充真实拒绝。
        _ => Err(write_error),
    }
}

/// 读 operation 流的第一帧，并区分「响应 header」与「控制帧」（2026-08-29 真机协议报错翻译）。
///
/// 【为什么需要它】runner 侧 session 过期后对新 stream 回的是 `RunnerControlFrame::
/// SessionRejected`（`forge-runner/src/network/handler.rs` 的"到期拒新流"分支）——控制帧是
/// `#[serde(tag = "type")]` 内标签枚举，而 `DataResponseHeader` 是 `deny_unknown_fields`
/// 严格 DTO。直接 `read_json_frame::<DataResponseHeader>` 会报
/// `unknown field 'type', expected one of 'requestId','status','mode'…`——一句完全不像
/// "session 已过期"的误导性解析错误（真机实测：零状态旅程第 11 步撞上，bundle 全量重传
/// 把同步时长顶爆 capability TTL 后必现）。跟 workspace 属主那次
/// "Failed to create parent directory 掩盖权限问题"是同一族：错误信息把人带向错误方向。
///
/// 这里先按裸 `Value` 读，检测到 `type` 字段就按控制帧翻译成人话（真因 + code + 指引），
/// 否则照常解析成 `DataResponseHeader`。**只做翻译，不做重连/重试**——控制帧意味着这个
/// session 已经不可用（过期/被关），正确的下一步由调用方决定（重建 session），不是这层
/// 该悄悄兜掉的。
async fn read_response_header(recv: &mut RecvStream) -> Result<DataResponseHeader> {
    let raw: serde_json::Value = read_json_frame(recv).await.context("读响应 header 失败")?;
    if raw.get("type").is_some() {
        // 控制帧的标签字段——尝试解析成已知的 RunnerControlFrame 翻译真因；
        // 解析不出来的（未来新增的控制帧类型）原样展示，不再二次误译。
        return match serde_json::from_value::<RunnerControlFrame>(raw.clone()) {
            Ok(RunnerControlFrame::SessionRejected { code, message, retryable }) => {
                Err(SessionRejectedError { code, retryable, message }.into())
            }
            Ok(RunnerControlFrame::SessionClosing { code, message }) => Err(anyhow!(
                "session 正在被 runner 关闭（code={code:?}）：{message}——本次操作无法完成，重新发起同步重建 session"
            )),
            // SessionAccepted/SessionRenewed 只出现在控制流上，出现在 operation 流是协议违例——
            // 原样报出来让排查者看到收到的到底是什么，不猜。
            _ => Err(anyhow!(
                "读响应 header 失败：期待 DataResponseHeader，收到的却是一个控制帧（带 type 字段的 JSON：{raw}）\
                 ——这是 runner/client 之间的协议不对称，请连同原始 JSON 一起上报"
            )),
        };
    }
    serde_json::from_value(raw).context("解析 DataResponseHeader 失败")
}

/// 测试专用构造——`IrohSession` 的字段都是模块私有（合理：生产路径只应该经 `connect` 的
/// 握手拿到一个合法 session），但 `network/transport.rs` 的 `IrohRunnerTransport::
/// fetch_artifact_range` 负例测试需要一个指向手工搭建的假 runner 端点的 session，又不想为了
/// 测试把字段全放开。开一个只在测试构建里存在的侧门，不影响非测试构建的封装边界；
/// `session_id`/`job_id`/`expires_at_ms` 用固定值——这几个字段对"给一段字节响应做校验"这类
/// 测试没有意义，跟本文件内其余 8 处手写 `IrohSession { .. }` 字面量（见下面 `mod tests`）用的
/// 默认值一致，只是搬到一个跨模块可复用的位置，不用每个需要 `IrohSession` 的测试模块各写一份。
#[cfg(test)]
impl IrohSession {
    pub(crate) fn new_for_test(connection: Connection, operations: HashSet<DataOperation>) -> Arc<Self> {
        let path_tracker = Arc::new(NetworkPathTracker::new());
        let session = Arc::new(Self {
            connection,
            session_id: "ses_test".into(),
            wire_version: DATA_PLANE_WIRE_VERSION,
            operations,
            job_id: None,
            expires_at_ms: AtomicU64::new(u64::MAX),
            path_tracker,
        });
        session.path_tracker.initialize(&session.connection);
        session
    }
}

/// 13-03 §13.1：session 建立后的 incoming stream accept loop——runner 在既有 connection 上
/// `open_bi()` 发起 `proxy.tcp`，这里 accept 后读 header、只放行 proxy.tcp（其它 runner→client
/// operation 拒绝），交给 `handle_proxy_stream` 拨真实 host:port 双向转发。
///
/// 只持 `Weak<IrohSession>` + 独立的 `Connection` clone（**不持强 Arc 跨 accept**）：session 生命
/// 周期归传输层，传输层 drop 后 session 强计数归零、SessionPool 的 `Weak` 缓存失效——否则强引用
/// 让 session 永不 drop（跟 `in_flight` OnceCell 泄漏同类）。`Connection` clone 只用于 `accept_bi`，
/// 授权（jobId/allows）时才 `weak.upgrade()`；session 已 drop 就拒绝并退出。
fn spawn_proxy_accept_loop(session: &Arc<IrohSession>) {
    let connection = session.connection().clone();
    let weak = Arc::downgrade(session);
    tokio::spawn(async move {
        loop {
            let (mut send, mut recv) = match connection.accept_bi().await {
                Ok(stream) => stream,
                Err(_) => break, // 连接关闭
            };
            let header: DataRequestHeader = match read_json_frame(&mut recv).await {
                Ok(header) => header,
                Err(_) => continue, // 坏帧/截断，跳过这条 stream，别拖垮 accept loop
            };
            if header.operation != DataOperation::ProxyTcp {
                let _ = write_json_frame(
                    &mut send,
                    &DataResponseHeader {
                        request_id: header.request_id.clone(),
                        status: ResponseStatus::Error,
                        mode: ResponseMode::Fixed,
                        body_length: Some(0),
                        code: Some(DataErrorCode::OperationForbidden),
                        message: Some("runner 只能发起 proxy.tcp".into()),
                        metadata: serde_json::json!({}),
                    },
                )
                .await;
                continue;
            }
            // 授权需要 session（jobId/allows）；传输层已 drop session 就退出，不再处理 proxy.tcp。
            let session = match weak.upgrade() {
                Some(session) => session,
                None => break,
            };
            tokio::spawn(async move {
                if let Err(err) = crate::network::proxy::handle_proxy_stream(session, send, recv, header).await {
                    tracing::warn!(error = %err, "proxy.tcp 处理失败");
                }
            });
        }
    });
}

/// path 的 kind 判定（与 runner `debug_network` 同一口径）：`relay` 或 `ip`。`TransportAddr::Relay`
/// → relay，其它（Ip/Custom）→ ip；v1 不用 Custom transport。
fn path_kind(addr: &TransportAddr) -> &'static str {
    if addr.is_relay() { "relay" } else { "ip" }
}

/// 网络路径样本（design/20 §4.5 `PullNetworkPathSample`）——字段名/形状与 manager zod 一致
/// （camelCase）。**只存 IP/接口事实，不从网段推导 ZeroTier/Tailscale 品牌**（§4.5 #5）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PullNetworkPathSample {
    /// 诊断词条，当前发 ip / relay / http；开放字符串（§4.5）。
    pub kind: String,
    pub local_ip: Option<String>,
    pub remote_ip: Option<String>,
    pub relay_url: Option<String>,
    /// 操作系统里拥有 localIp 的接口名；查不到或不唯一为 null（§4.5 #3/#5）。
    pub interface_name: Option<String>,
    pub selected: bool,
    pub rtt_ms: Option<u64>,
}

/// 一次「选中路径身份真正变化」事件（§4.5 `PullSelectedPathEvent`）。`path.selected` 恒 true。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PullSelectedPathEvent {
    /// 相对本条 path tracker 建立的 monotonic 毫秒。
    pub observed_at_ms: u64,
    pub path: PullNetworkPathSample,
}

/// session 级有界路径摘要（§4.5 `PullNetworkPathSummary`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PullNetworkPathSummary {
    /// 当前发 iroh / http；诊断展示字段，不作为业务分支合同。
    pub transport_kind: String,
    pub final_paths: Vec<PullNetworkPathSample>,
    pub selected_history: Vec<PullSelectedPathEvent>,
    /// 完整计数，不因 history 截断而变小（§4.5 #2）。
    pub selected_change_count: u64,
    pub missed_event_count: u64,
    pub truncated: bool,
}

/// finalPaths / selectedHistory 的条数上限（§4.5：16 条）。
const MAX_FINAL_PATHS: usize = 16;
const MAX_SELECTED_HISTORY: usize = 16;

#[derive(Default)]
struct TrackerState {
    /// 最新的 finalPaths 快照（未排序、可能 >16，冻结时排序截断——§4.5 #1）。
    final_paths: Vec<PullNetworkPathSample>,
    selected_history: Vec<PullSelectedPathEvent>,
    selected_change_count: u64,
    missed_event_count: u64,
    truncated: bool,
    /// 最近一次 Selected 的路径身份（「连续重复 Selected 不计变化」的去重键）。
    last_selected_identity: Option<String>,
}

/// 网络路径观测追踪器（design/20 §4.5/§7.4）——session 级有界路径摘要的增量收集器。
///
/// **先讲意图**：`path_kind = ip|relay` 会把两条吞吐差 21 倍的 overlay 说成同一条路（2026-08-31
/// 真实事故），所以路径证据最小单位是 `{localIp, remoteIp/relayUrl, interfaceName, selected}`。
/// tracker 从 `connection.paths()` 快照 + `path_events` 事件流，增量维护「最终候选路径 + 选中
/// 切换历史 + 事件丢失计数」，由 `PullSessionCollector::finish()` 冻结成摘要。
///
/// **引用语义**：tracker 不持 `Arc<IrohSession>`、也不持 `Connection`——快照由 path logger 消费
/// 任务（它手里有 `Connection` clone）在每次事件时传入。tracker 自身只有 `Mutex<State>`，session
/// 生命周期归传输层，不重演 T18/T23 的强引用泄漏。
pub struct NetworkPathTracker {
    started: Instant,
    state: Mutex<TrackerState>,
}

/// transport 暴露给 collector 的网络路径来源（§7.4 #4）——Iroh 给 tracker 句柄（finish 时冻结），
/// HTTP 给固定空摘要。trait 默认返回 None（mock/未来 transport 不必实现）。
pub enum NetworkPathSource {
    /// Iroh：collector 持 Arc<tracker>，finish() 时冻结成摘要。
    Iroh(Arc<NetworkPathTracker>),
    /// HTTP：固定 transportKind=http、两个数组为空（不是 null——null 留给「旧 client/建立前失败」）。
    Http,
}

/// HTTP transport 的空路径摘要（§4.5 #4）：transportKind=http、两数组为空、全 0 计数。
pub fn http_network_path_summary() -> PullNetworkPathSummary {
    PullNetworkPathSummary {
        transport_kind: "http".to_string(),
        final_paths: Vec::new(),
        selected_history: Vec::new(),
        selected_change_count: 0,
        missed_event_count: 0,
        truncated: false,
    }
}

impl Default for NetworkPathTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl NetworkPathTracker {
    pub fn new() -> Self {
        Self { started: Instant::now(), state: Mutex::new(TrackerState::default()) }
    }

    /// 初始 snapshot：只写 finalPaths（当前候选 + selected 标志）——**不写 selectedHistory**（⑨）。
    pub fn initialize(&self, connection: &Connection) {
        self.initialize_with(snapshot_paths(connection));
    }

    /// `Opened` / `Closed`：只刷新 finalPaths（选中未变）。
    pub fn on_paths_changed(&self, connection: &Connection) {
        self.refresh_paths(snapshot_paths(connection));
    }

    /// `Selected`：用**事件自带的地址**记录选中历史 + 刷新候选快照。
    ///
    /// 🔴 缺陷②（复核，e644646）：候选快照读当前 `connection.paths()` 是对的；选中历史
    /// **必须用事件自带的 `remote_addr`/`local_addr`**。若读当前状态，队列里积压
    /// TS→ZT→TS 三个 Selected 事件时，每条读到的「当前」都已是最终的 TS ⇒ 整段切路坍缩成
    /// 「没切过」——跟 `path_kind=ip` 把两条 overlay 说成一条是同一种病。
    pub fn on_selected(
        &self,
        connection: &Connection,
        remote_addr: &TransportAddr,
        local_addr: &LocalTransportAddr,
    ) {
        // 事件 payload → 历史样本（事件自带地址）；此刻快照 → 候选（当前 paths）。
        let event_sample = sample_from_selected_event(remote_addr, local_addr, connection);
        let final_snapshot = snapshot_paths(connection);
        self.handle_selected(event_sample, final_snapshot);
    }

    /// 🔴 缺陷② 的纯函数 seam（复核第二轮）：`event_sample` 由**事件 payload** 构造，`final_snapshot`
    /// 是此刻候选快照。两者职责分离——历史只认 event_sample（事件事实，队列积压不坍缩），
    /// 候选只认 final_snapshot（点时刻事实）。单测直接喂「同一个 final_snapshot + 两个不同的
    /// event_sample」，把 handler 退回「历史从快照读」时这条测试必须红——测试经过这段会被改坏
    /// 的代码，而不是绕过它去测 `record_selected`。
    pub(crate) fn handle_selected(
        &self,
        event_sample: PullNetworkPathSample,
        final_snapshot: Vec<PullNetworkPathSample>,
    ) {
        self.refresh_paths(final_snapshot);
        self.record_selected(event_sample);
    }

    /// `Lagged { missed }`：累加 missedEventCount，并立刻重建最新快照（§4.5 #3）。
    pub fn on_lagged(&self, missed: u64, connection: &Connection) {
        self.on_lagged_with(missed, snapshot_paths(connection));
    }

    /// finalizer：冻结成摘要。**不重新读当前网络状态**（§7.4 #6）——只读已累积的 state，
    /// outbox 重放同一份 JSON 不会内容漂移。
    pub fn freeze(&self) -> PullNetworkPathSummary {
        let state = self.state.lock().unwrap();
        freeze_locked(&state)
    }

    // ── 以下方法接收「已经 snapshot 好的样本列表」，跟 connection 解耦——单测可直接注入路径
    //    事实（见 session/outbox 的 tracker 测试），不必起真实 Iroh endpoint。pub(crate) 而非
    //    私有：outbox 的 wire 形状测试要在别的模块里注入一条 selected 路径事实。 ──

    pub(crate) fn initialize_with(&self, paths: Vec<PullNetworkPathSample>) {
        let mut state = self.state.lock().unwrap();
        state.final_paths = paths;
        // ⑨（复核第二轮）：subscribe() 与 paths() 非原子——快照读到的 selected 可能是「订阅之后
        // 才发生的切换」的终态，把它写进 selected_history 会拼出 C→B→C 假历史。history 只由
        // PathEvent::Selected 事件流构造；快照的 selected 只保留在 finalPaths（点时刻事实）。
        // 也不预置 last_selected_identity：第一条 Selected 事件本身就是一次真实切换，不能因
        // 「与快照 selected 相同」被误判为重复。
    }

    pub(crate) fn refresh_paths(&self, paths: Vec<PullNetworkPathSample>) {
        let mut state = self.state.lock().unwrap();
        state.final_paths = paths;
    }

    /// 记录一次选中历史：连续重复 Selected 不计变化（§4.5 #2）。接收**已从事件地址构造好**的
    /// 样本（pub(crate) 供单测注入「队列积压 TS→ZT→TS」的时序，见缺陷② 反证测试）。
    pub(crate) fn record_selected(&self, selected: PullNetworkPathSample) {
        let mut state = self.state.lock().unwrap();
        let identity = path_identity(&selected);
        if state.last_selected_identity.as_deref() == Some(identity.as_str()) {
            return; // 连续重复 Selected 不计变化（§4.5 #2）
        }
        state.last_selected_identity = Some(identity);
        state.selected_change_count += 1;
        push_history(&mut state, PullSelectedPathEvent {
            observed_at_ms: self.started.elapsed().as_millis() as u64,
            path: selected,
        });
    }

    pub(crate) fn on_lagged_with(&self, missed: u64, paths: Vec<PullNetworkPathSample>) {
        let mut state = self.state.lock().unwrap();
        state.missed_event_count += missed;
        state.final_paths = paths;
    }
}

/// 把 tracker state 冻结成摘要：stable 排序 + 截断（§4.5 #1），不重新读当前网络。
fn freeze_locked(state: &TrackerState) -> PullNetworkPathSummary {
    let mut final_paths = state.final_paths.clone();
    let mut truncated = state.truncated;
    // §4.5 #1：冻结前按 (selected 降序, kind, localIp, remoteIp, relayUrl, interfaceName)
    // 排序，再截到 16 条——保证同一事实序列化稳定。
    final_paths.sort_by(|a, b| {
        b.selected
            .cmp(&a.selected)
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.local_ip.cmp(&b.local_ip))
            .then_with(|| a.remote_ip.cmp(&b.remote_ip))
            .then_with(|| a.relay_url.cmp(&b.relay_url))
            .then_with(|| a.interface_name.cmp(&b.interface_name))
    });
    if final_paths.len() > MAX_FINAL_PATHS {
        truncated = true;
        final_paths.truncate(MAX_FINAL_PATHS);
    }
    PullNetworkPathSummary {
        transport_kind: "iroh".to_string(),
        final_paths,
        selected_history: state.selected_history.clone(),
        selected_change_count: state.selected_change_count,
        missed_event_count: state.missed_event_count,
        truncated,
    }
}

/// selectedHistory 追加 + 有界（§4.5 #2）：保留第一条 + 最新 15 条，丢中间旧事件；
/// selectedChangeCount 是独立完整计数，不因截断变小。
fn push_history(state: &mut TrackerState, event: PullSelectedPathEvent) {
    state.selected_history.push(event);
    if state.selected_history.len() > MAX_SELECTED_HISTORY {
        let overflow = state.selected_history.len() - MAX_SELECTED_HISTORY;
        state.selected_history.drain(1..1 + overflow);
        state.truncated = true;
    }
}

/// 从 `connection.paths()` 构建一份未排序、未截断的路径样本列表。每条都带 selected 标志。
fn snapshot_paths(connection: &Connection) -> Vec<PullNetworkPathSample> {
    connection.paths().iter().map(|path| sample_from_path(&path)).collect()
}

/// `Path` → `PullNetworkPathSample`：relay 填 relayUrl、两 IP 为 null；IP 路径填 remoteIp +
/// localIp + 接口名。rtt 来自 PathStats 的当前估计（可 null 的未来 transport 由 Option 表达）。
fn sample_from_path(path: &Path<'_>) -> PullNetworkPathSample {
    sample_from_addrs(
        path.remote_addr(),
        path.local_addr(),
        path.is_selected(),
        Some(path.rtt().as_millis() as u64),
    )
}

/// 从 `PathEvent::Selected` 自带地址构造选中样本（缺陷②）：identity 用事件地址，不读当前
/// connection 的选中状态。rtt 事件里没有——按 remote_addr 在当前候选里 best-effort 找，找不到
/// 就 null（rtt 是诊断字段、不参与身份判定，找不到不猜）。
fn sample_from_selected_event(
    remote_addr: &TransportAddr,
    local_addr: &LocalTransportAddr,
    connection: &Connection,
) -> PullNetworkPathSample {
    let rtt_ms = connection
        .paths()
        .iter()
        .find(|p| p.remote_addr() == remote_addr)
        .map(|p| p.rtt().as_millis() as u64);
    sample_from_addrs(remote_addr, local_addr, true, rtt_ms)
}

/// 地址 → 样本（sample_from_path / sample_from_selected_event 共用）：relay 填 relayUrl、两 IP
/// 为 null；IP 路径填 remoteIp + localIp + 接口名。selected 由调用方给（候选路径用 is_selected，
/// 选中事件恒 true）。
fn sample_from_addrs(
    remote_addr: &TransportAddr,
    local_addr: &LocalTransportAddr,
    selected: bool,
    rtt_ms: Option<u64>,
) -> PullNetworkPathSample {
    let (kind, remote_ip, relay_url) = match remote_addr {
        TransportAddr::Relay(url) => ("relay".to_string(), None, Some(url.to_string())),
        TransportAddr::Ip(sa) => ("ip".to_string(), Some(sa.ip().to_string()), None),
        // v1 不用 Custom transport，且 TransportAddr 是 non-exhaustive——未知/custom 都如实记
        // "custom"，不谎报 "ip"（kind 是开放字符串，§4.5）。
        _ => ("custom".to_string(), None, None),
    };
    let local_ip = match local_addr {
        LocalTransportAddr::Ip(Some(ip)) => Some(ip.to_string()),
        _ => None,
    };
    let interface_name = local_ip.as_deref().and_then(interface_name_for_ip);
    PullNetworkPathSample {
        kind,
        local_ip,
        remote_ip,
        relay_url,
        interface_name,
        selected,
        rtt_ms,
    }
}

/// 按 localIp 跨平台枚举接口名（§4.5 #3，建议 if-addrs）：**匹配数不是 1 就 null，不猜**；
/// 枚举失败只进 DEBUG，不让观测失败。
fn interface_name_for_ip(local_ip: &str) -> Option<String> {
    let ip: std::net::IpAddr = local_ip.parse().ok()?;
    let interfaces = match if_addrs::get_if_addrs() {
        Ok(list) => list,
        Err(err) => {
            tracing::debug!(error = %err, local_ip, "接口枚举失败，interfaceName 留空");
            return None;
        }
    };
    let names: Vec<String> = interfaces.into_iter().filter(|i| i.ip() == ip).map(|i| i.name).collect();
    match names.len() {
        1 => names.into_iter().next(),
        n => {
            if n > 1 {
                tracing::debug!(local_ip, matched = n, "接口匹配不唯一，interfaceName 留空（不猜）");
            }
            None
        }
    }
}

/// 路径身份：kind + 四个地址/接口字段（selected 恒 true、rtt 会漂移，不参与身份）。
fn path_identity(sample: &PullNetworkPathSample) -> String {
    format!(
        "{}|{}|{}|{}|{}",
        sample.kind,
        sample.local_ip.as_deref().unwrap_or(""),
        sample.remote_ip.as_deref().unwrap_or(""),
        sample.relay_url.as_deref().unwrap_or(""),
        sample.interface_name.as_deref().unwrap_or("")
    )
}

/// 🔴 缺陷①（复核第一轮）：网络路径观测的建立顺序——**先订阅、后快照**。
///
/// Iroh 的 `path_events()` 底层是 broadcast subscribe、不回放历史：若先 `initialize()`（快照）
/// 再订阅，两者之间发生的路径事件永久丢失，且 `missedEventCount` 不响（它只管订阅后的 Lagged，
/// 标不了订阅前空窗）。这个函数把顺序钉死为「先拿 receiver、再写快照」。`connect` 与测试共用，
/// 避免两处各自手写顺序漂移。
fn begin_path_observation(connection: &Connection) -> (PathEventStream, Arc<NetworkPathTracker>) {
    begin_path_observation_inner(
        || connection.path_events(),
        || {},
        || snapshot_paths(connection),
    )
}

/// 缺陷① 的测试 seam（复核第三轮）：三步都抽成闭包，测试用 timeline 记录执行顺序。
///
/// 上两版都假绿：第一版把 close 放在函数返回后；第二版用 close 塞 seam——但 `Connection::close()`
/// 只是**异步发起**，错误顺序下 `subscribe()` 可能在 `Closed` 真正发出前完成，两种顺序都收得到。
/// 这条要验的是「subscribe 与 snapshot 的先后」这个**纯顺序性质**，不该拉真实 Iroh 的异步事件
/// 分发进来。闭包在同步调用栈里顺序执行，timeline 记录的就是真实执行顺序——退回
/// snapshot→subscribe 时顺序必乱、断言必红。
fn begin_path_observation_inner<S: futures_util::Stream<Item = PathEvent>>(
    subscribe: impl FnOnce() -> S,
    between: impl FnOnce(),
    snapshot: impl FnOnce() -> Vec<PullNetworkPathSample>,
) -> (S, Arc<NetworkPathTracker>) {
    // 1. 订阅在前——broadcast 不回放，先订才不漏。
    let events = subscribe();
    // 2. seam（测试在此记录顺序；生产为空）。
    between();
    // 3. 快照在后——只喂 finalPaths（⑨：不写 history）。
    let tracker = Arc::new(NetworkPathTracker::new());
    tracker.initialize_with(snapshot());
    (events, tracker)
}

/// 13-06 §七 + design/20 §7.4：pathKind 结构化日志 + `NetworkPathTracker` 更新——**共用同一个
/// `path_events()` 消费任务**，不再起第二个订阅者分别维护「日志事实」与「上报事实」（两套事件
/// 处理会漂移，§7.4 #1）。
///
/// 🔴 缺陷①（复核，e644646）：`events` 是 `connect` 里**已经 `path_events()` 订阅好**的 receiver，
/// 由参数传入——订阅必须先于初始快照。Iroh 的 `path_events()` 底层是 broadcast subscribe、
/// 不回放历史：若像旧实现那样先 `initialize()` 再在 task 里订阅，两者之间的事件永久丢失，且
/// `missedEventCount` 不响（它只管订阅后的 Lagged）。所以这里**绝不重新订阅**，只消费。
///
/// 与 accept loop 同一引用语义：**只持 `Connection` clone + `Weak<NetworkPathTracker>` + 值拷贝
/// （session_id/remote_id），不持 `Arc<IrohSession>`**，session 生命周期归传输层（不犯 T18/T23
/// 的强引用泄漏）。tracker 用 Weak：path logger 只是观测者，collector 持强引用；session drop 后
/// tracker 随 collector 生命周期走，path logger 不吊住它。
///
/// 只在 `PathEvent::Selected` 打 pathKind 日志；`Lagged` 打 warn 并同步累加 missedEventCount、
/// 重建快照。
///
/// 用 `warn!` 而非 `info!`：forge 默认 RUST_LOG 是 error，info 默认不可见——路径真值是 §七「结构化
/// 日志」手段的初衷，不该默认藏起来（跟 fallback 降级的 warn 同级、默认可见）。
fn spawn_path_logger(session: &Arc<IrohSession>, mut events: PathEventStream) {
    let connection = session.connection().clone();
    let tracker = Arc::downgrade(session.path_tracker());
    let session_id = session.session_id().to_string();
    let remote_id = connection.remote_id().to_string();
    tokio::spawn(async move {
        loop {
            match events.next().await {
                Some(PathEvent::Opened { .. }) => {
                    // 路径开合只刷新候选快照，不影响选中历史（§7.4 #2）。
                    if let Some(tracker) = tracker.upgrade() {
                        tracker.on_paths_changed(&connection);
                    }
                }
                Some(PathEvent::Closed { .. }) => {
                    if let Some(tracker) = tracker.upgrade() {
                        tracker.on_paths_changed(&connection);
                    }
                }
                Some(PathEvent::Selected { remote_addr, local_addr, .. }) => {
                    let kind = path_kind(&remote_addr);
                    tracing::warn!(session_id = %session_id, remote_endpoint_id = %remote_id, path_kind = kind, "Iroh 选路变化");
                    if let Some(tracker) = tracker.upgrade() {
                        // 缺陷②：用事件自带地址记录选中历史，不读当前 connection.paths()。
                        tracker.on_selected(&connection, &remote_addr, &local_addr);
                    }
                }
                Some(PathEvent::Lagged { missed, .. }) => {
                    tracing::warn!(session_id = %session_id, missed, "Iroh path 事件 lag 丢帧");
                    if let Some(tracker) = tracker.upgrade() {
                        tracker.on_lagged(missed, &connection);
                    }
                }
                None => break, // connection 关闭，path_events 流结束
                // PathEvent 是 non-exhaustive——未来新增事件类型不改变现有追踪语义。
                Some(_) => {}
            }
        }
    });
}

/// `BodySource` → 内存字节（session 请求体是固定长度字节，先读进内存再发）。`pub(crate)`：changeset
/// 需要先把 tar 转字节、再拼 `[meta][tar]` 复合 body（transport.rs 的 `changeset` 调用）。
pub(crate) async fn body_to_bytes(body: BodySource) -> Result<Vec<u8>> {
    match body {
        BodySource::Bytes(b) => Ok(b),
        BodySource::File { path, .. } => {
            tokio::fs::read(&path).await.with_context(|| format!("读取请求体文件失败: {}", path.display()))
        }
    }
}

fn descriptor_to_endpoint_addr(descriptor: &forge_proto::generated::endpoint_descriptor::EndpointDescriptor) -> Result<EndpointAddr> {
    let id: EndpointId = descriptor.endpoint_id.to_string().parse().context("endpointId 不合法")?;
    let mut addr = EndpointAddr::new(id);
    for url in &descriptor.relay_urls {
        let url: RelayUrl = url.parse().context("relayUrl 不合法")?;
        addr = addr.with_relay_url(url);
    }
    for a in &descriptor.direct_addresses {
        let sa: std::net::SocketAddr = a.to_string().parse().context("directAddress 不合法")?;
        addr = addr.with_ip_addr(sa);
    }
    Ok(addr)
}

struct FinishTransferGuard(Option<std::sync::Arc<ByteMeter>>);

impl Drop for FinishTransferGuard {
    fn drop(&mut self) {
        if let Some(meter) = self.0.take() {
            meter.finish_transfer();
        }
    }
}

fn data_error_code_str(code: DataErrorCode) -> String {
    // DataErrorCode 是 SCREAMING_SNAKE_CASE 序列化（如 "NO_WORKSPACE"），跟 HTTP 侧的
    // manager 错误码（"ALREADY_RESERVED" 等）是同一套字符串——调用方按同一 code 匹配。
    serde_json::to_value(&code).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_else(|| format!("{:?}", code))
}

/// 🔴 **本进程递增计数器，不是全局唯一 ID**——每次 `forge run` 是新进程，从 0 重新数。
/// R0 可观测性（2026-09-08）用它把 client/runner 两侧的边界日志串起来是可靠的：这个值随
/// `DataRequestHeader.request_id`（wire 字段 `requestId`）一次性写入、runner 全程只读取
/// 转发、从不生成新的（`forge-runner/src/network/dispatch.rs:411` 起），**在单次构建的
/// 生命周期内**两端日志能精确对上。
///
/// ⚠️ **但不能拿裸 `request_id` 去全量 grep 一台 runner 的历史日志**——不同时间、不同 client
/// 进程完全可能产生同名的 `req_000000000005`。跨会话/跨时间排查时要再配合 session_id 或
/// 时间窗口缩小范围，不要假设这个字符串本身就是全局唯一键。
fn new_request_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!("req_{:012}", NEXT.fetch_add(1, Ordering::SeqCst))
}

fn new_nonce() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!("nonce_{:012}", NEXT.fetch_add(1, Ordering::SeqCst))
}

/// Session 的复用键：同一 (runner, scope) 复用一条 session；workspace capability 与 job
/// capability 操作集合不同、不同 job 授权不同，不能共享（13-03 §9.2）。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SessionKey {
    Workspace { runner_id: String, project: String },
    Job { runner_id: String, job_id: String },
}

/// Session 池：按 key 缓存 `Weak<IrohSession>`，`get_or_connect` 做 singleflight（13-03 §9.3）。
pub struct SessionPool {
    sessions: Mutex<HashMap<SessionKey, std::sync::Weak<IrohSession>>>,
    in_flight: Mutex<HashMap<SessionKey, Arc<tokio::sync::OnceCell<Arc<IrohSession>>>>>,
}

impl Default for SessionPool {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionPool {
    pub fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            in_flight: Mutex::new(HashMap::new()),
        }
    }

    /// 取或建 session：已有存活 session 直接返回；否则 per-key OnceCell 保证并发只建一条。
    pub async fn get_or_connect<F>(&self, key: SessionKey, connect: F) -> Result<Arc<IrohSession>>
    where
        F: Future<Output = Result<Arc<IrohSession>>>,
    {
        // 快路径：已有存活 session。
        if let Some(session) = self.sessions.lock().unwrap().get(&key).and_then(|w| w.upgrade()) {
            return Ok(session);
        }
        // 慢路径：per-key OnceCell singleflight。
        let cell = {
            let mut in_flight = self.in_flight.lock().unwrap();
            in_flight.entry(key.clone()).or_insert_with(|| Arc::new(tokio::sync::OnceCell::new())).clone()
        };
        let session = cell.get_or_try_init(|| connect).await?.clone();
        // 缓存 Weak；连接断了 Weak::upgrade 为 None，下次 get_or_connect 会重建。
        self.sessions.lock().unwrap().insert(key.clone(), Arc::downgrade(&session));
        // 关键：移除 in_flight 里的 OnceCell，否则它永久持强引用 → session 永不 drop → Weak 永远
        // Some → 断开后快路径一直命中已断开的 session（reviewer 抓出的泄漏）。singleflight 不受
        // 影响：并发等待者已持有 OnceCell 的 Arc，get_or_try_init 仍会等第一个完成。
        self.in_flight.lock().unwrap().remove(&key);
        Ok(session)
    }

    /// 显式失效某 key 的 session（连接断开/renew 失败时调用）。
    pub fn invalidate(&self, key: &SessionKey) {
        self.sessions.lock().unwrap().remove(key);
        self.in_flight.lock().unwrap().remove(key);
    }
}

#[cfg(test)]
// `pub(crate)`：只是让 `connect_pair`（下方）能被 `network/transport.rs` 的测试模块引用，
// 模块本身仍然整体只在 `cfg(test)` 下编译，不影响非测试构建的任何可见性。
pub(crate) mod tests {
    use super::*;
    use forge_proto::data_plane::CapabilityLimits;

    /// `is_capability_expired` 走类型 downcast 判断（不是 grep 错误消息）。这四条是 §㊸ 反证：
    /// ① 只有 CapabilityExpired 判真；② 其它 SessionRejected 码判假（不能把「签错/坏 capability」
    /// 也当过期去重开）；③ 非 SessionRejected 的普通错误判假（不能把网络断也当过期去重开）；
    /// ④ Display 保留 2026-08-29 的人话文案（可诊断性不降级）。
    #[test]
    fn is_capability_expired_discriminates_by_type_not_message() {
        let expired: anyhow::Error = SessionRejectedError {
            code: DataErrorCode::CapabilityExpired,
            retryable: false,
            message: "session 已到期".into(),
        }
        .into();
        assert!(is_capability_expired(&expired));

        let malformed: anyhow::Error = SessionRejectedError {
            code: DataErrorCode::CapabilityMalformed,
            retryable: false,
            message: "token 坏".into(),
        }
        .into();
        assert!(!is_capability_expired(&malformed), "非过期的 SessionRejected 不得触发重开");

        let plain = anyhow::anyhow!("session 已不可用：runner 回了 SessionRejected（code=CapabilityExpired）——session 已到期");
        assert!(
            !is_capability_expired(&plain),
            "同文案的普通 anyhow 错误不得触发重开——判据必须是类型，不是消息字符串"
        );

        // 人话文案仍完整（2026-08-29 缓解版一字未丢）。
        let msg = format!("{}", expired);
        assert!(msg.contains("session 已不可用"));
        assert!(msg.contains("SessionRejected"));
        assert!(msg.contains("CapabilityExpired"));
        assert!(msg.contains("session 已到期"));
        assert!(msg.contains("重新发起同步"));
    }

    /// 构造一个直接连接测试用的 EndpointDescriptor：endpoint_id + direct_addresses 指向
    /// runner Endpoint，无 relay。
    fn descriptor_for(endpoint: &Endpoint) -> forge_proto::generated::endpoint_descriptor::EndpointDescriptor {
        let addr = endpoint.addr();
        let direct: Vec<String> = addr.ip_addrs().map(|a| a.to_string()).collect();
        serde_json::from_value(serde_json::json!({
            "endpointId": addr.id.to_string(),
            "relayUrls": [],
            "directAddresses": direct,
            "dataPlaneVersions": [1],
            "updatedAt": 0,
        }))
        .expect("构造测试 descriptor")
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn connect_and_request_fixed_over_real_direct_connection() {
        use iroh::address_lookup::MemoryLookup;
        use iroh::endpoint::presets;

        let disco = MemoryLookup::new();
        let client_ep = Endpoint::builder(presets::Minimal)
            .address_lookup(disco.clone())
            .alpns(vec![forge_proto::data_plane::FORGE_DATA_ALPN.to_vec()])
            .bind_addr("127.0.0.1:0")
            .unwrap()
            .bind()
            .await
            .unwrap();
        let runner_ep = Endpoint::builder(presets::Minimal)
            .address_lookup(disco.clone())
            .alpns(vec![forge_proto::data_plane::FORGE_DATA_ALPN.to_vec()])
            .bind_addr("127.0.0.1:0")
            .unwrap()
            .bind()
            .await
            .unwrap();
        disco.add_endpoint_info(client_ep.addr());
        disco.add_endpoint_info(runner_ep.addr());

        let descriptor = descriptor_for(&runner_ep);

        // runner 侧：accept 连接 → SessionOpen → SessionAccepted → op stream → 回 manifest-version。
        let runner = tokio::spawn(async move {
            let incoming = runner_ep.accept().await.unwrap();
            let conn = incoming.accept().unwrap().await.unwrap();

            let (mut cs, mut cr) = conn.accept_bi().await.unwrap();
            let open: ClientControlFrame = read_json_frame(&mut cr).await.unwrap();
            assert!(matches!(open, ClientControlFrame::SessionOpen { wire_version: 1, .. }));
            write_json_frame(
                &mut cs,
                &RunnerControlFrame::SessionAccepted {
                    session_id: "ses_test000001".into(),
                    expires_at: u64::MAX,
                    accepted_operations: vec![DataOperation::SyncManifestVersion],
                    limits: CapabilityLimits { max_concurrent_streams: 8, max_bulk_streams: 4, max_request_bytes: 1024 },
                },
            )
            .await
            .unwrap();

            let (mut os, mut or_) = conn.accept_bi().await.unwrap();
            let header: DataRequestHeader = read_json_frame(&mut or_).await.unwrap();
            assert_eq!(header.operation, DataOperation::SyncManifestVersion);
            let body = serde_json::json!({"manifestVersion": 42, "entries": []});
            let bytes = serde_json::to_vec(&body).unwrap();
            write_json_frame(
                &mut os,
                &DataResponseHeader {
                    request_id: header.request_id.clone(),
                    status: ResponseStatus::Ok,
                    mode: ResponseMode::Fixed,
                    body_length: Some(bytes.len() as u64),
                    code: None,
                    message: None,
                    metadata: serde_json::json!({}),
                },
            )
            .await
            .unwrap();
            os.write_all(&bytes).await.unwrap();
            // 让 runner_ep（及连接）多活一会儿，确保 client 读到响应——真实 handler 的 accept
            // loop 会一直持住连接，这里 test-only 用 sleep 模拟。
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        });

        let session = IrohSession::connect(
            &client_ep,
            &descriptor,
            IssuedCapability { token: "fgc1.eyJhIjoxfQ.AA".into(), expires_at_ms: u64::MAX, job_id: None },
            std::time::Duration::from_secs(5),
        )
        .await
        .expect("connect 应成功");

        assert_eq!(session.session_id(), "ses_test000001");
        assert!(session.allows(DataOperation::SyncManifestVersion));

        let resp: forge_proto::generated::manifest_version_response::ManifestVersionResponse = session
            .request_fixed(
                DataOperation::SyncManifestVersion,
                &serde_json::json!({"project": "p", "rulesHash": "h"}),
                BodySource::Bytes(vec![]),
            )
            .await
            .expect("请求本身不应失败")
            .expect("应成功");
        assert_eq!(resp.manifest_version, 42);

        runner.await.unwrap();
    }

    /// 【🔴 2026-08-29 真机协议报错回归（零状态旅程第 11 步撞上）】runner 在 session 过期后
    /// 对新 stream 回 `RunnerControlFrame::SessionRejected`（控制帧，带 `type` 标签字段），
    /// 而不是 `DataResponseHeader`——修复前 client 直接 `read_json_frame::<DataResponseHeader>`
    /// 报 `unknown field 'type', expected one of 'requestId','status','mode'…`，一句完全不像
    /// "session 已过期"的误导性解析错误。修复后必须报**人话**：点名 session 不可用、带
    /// capability 过期这个真因、给"重新发起同步"的指引。
    ///
    /// ⚠️ 断言的是**错误文案的内容**，不是错误存在本身——"还是报错"没有意义（协议不对称
    /// 本身是既有缺陷，本次只修可诊断性），有意义的是错误从"解析失败"变成"说人话的真因"。
    /// §㊸ 自查：一个"永远报错"的笨实现通不过（它报的是解析错，不含真因文案）；一个"把带
    /// type 的响应当成功"的笨实现也通不过（request_fixed 必须失败且报真因）。
    #[tokio::test(flavor = "multi_thread")]
    async fn session_rejected_control_frame_is_translated_not_parse_failed() {
        use iroh::address_lookup::MemoryLookup;
        use iroh::endpoint::presets;

        let disco = MemoryLookup::new();
        let client_ep = Endpoint::builder(presets::Minimal)
            .address_lookup(disco.clone())
            .alpns(vec![forge_proto::data_plane::FORGE_DATA_ALPN.to_vec()])
            .bind_addr("127.0.0.1:0")
            .unwrap()
            .bind()
            .await
            .unwrap();
        let runner_ep = Endpoint::builder(presets::Minimal)
            .address_lookup(disco.clone())
            .alpns(vec![forge_proto::data_plane::FORGE_DATA_ALPN.to_vec()])
            .bind_addr("127.0.0.1:0")
            .unwrap()
            .bind()
            .await
            .unwrap();
        disco.add_endpoint_info(client_ep.addr());
        disco.add_endpoint_info(runner_ep.addr());

        let descriptor = descriptor_for(&runner_ep);

        // runner 侧：正常握手 → op stream 上**不回 DataResponseHeader**，回 runner 过期分支
        // 实际会发的东西（handler.rs:131 的 SessionRejected 控制帧，code/message 与生产一致）。
        let runner = tokio::spawn(async move {
            let incoming = runner_ep.accept().await.unwrap();
            let conn = incoming.accept().unwrap().await.unwrap();

            let (mut cs, mut cr) = conn.accept_bi().await.unwrap();
            let open: ClientControlFrame = read_json_frame(&mut cr).await.unwrap();
            assert!(matches!(open, ClientControlFrame::SessionOpen { wire_version: 1, .. }));
            write_json_frame(
                &mut cs,
                &RunnerControlFrame::SessionAccepted {
                    session_id: "ses_reject00001".into(),
                    expires_at: u64::MAX,
                    accepted_operations: vec![DataOperation::SyncManifestVersion],
                    limits: CapabilityLimits { max_concurrent_streams: 8, max_bulk_streams: 4, max_request_bytes: 1024 },
                },
            )
            .await
            .unwrap();

            let (mut os, mut or_) = conn.accept_bi().await.unwrap();
            let _header: DataRequestHeader = read_json_frame(&mut or_).await.unwrap();
            // 一字不差复刻生产坏形态：操作流上回控制帧而非响应 header。
            write_json_frame(
                &mut os,
                &RunnerControlFrame::SessionRejected {
                    code: DataErrorCode::CapabilityExpired,
                    message: "session 已到期".to_string(),
                    retryable: false,
                },
            )
            .await
            .unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        });

        let session = IrohSession::connect(
            &client_ep,
            &descriptor,
            IssuedCapability { token: "fgc1.eyJhIjoxfQ.AA".into(), expires_at_ms: u64::MAX, job_id: None },
            std::time::Duration::from_secs(5),
        )
        .await
        .expect("connect 应成功");

        let result: anyhow::Result<Result<serde_json::Value, crate::api::Rejected>> = session
            .request_fixed(
                DataOperation::SyncManifestVersion,
                &serde_json::json!({"project": "p", "rulesHash": "h"}),
                BodySource::Bytes(vec![]),
            )
            .await;

        let err = result.expect_err("收到 SessionRejected 控制帧时请求必须失败");
        let msg = format!("{err:#}");
        // 【断言的是人话的内容】修复前的报错是 "unknown field `type`, expected one of
        // `requestId`,`status`,`mode`…"——下面每一条断言它都不满足：
        assert!(msg.contains("session 已不可用"), "错误必须点名 session 不可用这个真因，实际: {msg}");
        assert!(msg.contains("SessionRejected"), "错误必须带上控制帧类型让排查者可 grep，实际: {msg}");
        assert!(msg.contains("CapabilityExpired"), "错误必须带上 code（真机的 runner 回的就是它），实际: {msg}");
        assert!(msg.contains("session 已到期"), "runner 的原始 message 必须透传，实际: {msg}");
        assert!(msg.contains("重新发起同步"), "错误必须给出下一步动作，实际: {msg}");
        assert!(
            !msg.contains("unknown field"),
            "绝不能再是修复前那句误导性的解析错误，实际: {msg}"
        );

        runner.await.unwrap();
    }

    #[test]
    fn descriptor_to_endpoint_addr_maps_relay_and_direct() {
        let descriptor = serde_json::from_value::<forge_proto::generated::endpoint_descriptor::EndpointDescriptor>(
            serde_json::json!({
                "endpointId": "a".repeat(64),
                "relayUrls": ["https://relay.example.com"],
                "directAddresses": ["192.168.1.5:3340"],
                "dataPlaneVersions": [1],
                "updatedAt": 0,
            }),
        )
        .unwrap();
        let addr = descriptor_to_endpoint_addr(&descriptor).unwrap();
        assert_eq!(addr.id.to_string(), "a".repeat(64));
        assert_eq!(addr.ip_addrs().count(), 1);
        assert_eq!(addr.relay_urls().count(), 1);
    }

    /// 收集帧的测试 sink（验证 request_framed_logs 逐帧回调）。
    struct VecSink(Vec<LogStreamFrame>);
    #[async_trait::async_trait]
    impl LogSink for VecSink {
        async fn on_frame(&mut self, frame: LogStreamFrame) -> anyhow::Result<()> {
            self.0.push(frame);
            Ok(())
        }
    }

    /// 反证：Framed（job.logs）+ 流式 Fixed（job.artifact）两条流式响应形态在真实直连上跑通。
    /// 撤销 request_framed_logs 的 Done 判定（或 request_fixed_into 的 copy_exact）→ 这里卡死/字节对不上。
    #[tokio::test(flavor = "multi_thread")]
    async fn framed_logs_and_streaming_artifact_over_real_connection() {
        let (client_conn, runner_conn, _ep1, _ep2) = connect_pair().await;

        let runner = tokio::spawn(async move {
            // 本测试直接构造 session（不握手），runner 侧只 accept 两条 operation stream。

            // operation 1：job.logs → Framed（Log ×2 + Done）。
            let (mut os1, mut or1) = runner_conn.accept_bi().await.unwrap();
            let h1: DataRequestHeader = read_json_frame(&mut or1).await.unwrap();
            assert_eq!(h1.operation, DataOperation::JobLogs);
            write_json_frame(&mut os1, &DataResponseHeader { request_id: h1.request_id.clone(), status: ResponseStatus::Ok, mode: ResponseMode::Framed, body_length: None, code: None, message: None, metadata: serde_json::json!({}) }).await.unwrap();
            write_json_frame(&mut os1, &LogStreamFrame::Log { seq: 1, line: "a".into() }).await.unwrap();
            write_json_frame(&mut os1, &LogStreamFrame::Heartbeat).await.unwrap();
            write_json_frame(&mut os1, &LogStreamFrame::Log { seq: 2, line: "b".into() }).await.unwrap();
            write_json_frame(&mut os1, &LogStreamFrame::Done { final_seq: 2 }).await.unwrap();

            // operation 2：job.artifact → Fixed raw（metadata + 字节）。
            let (mut os2, mut or2) = runner_conn.accept_bi().await.unwrap();
            let h2: DataRequestHeader = read_json_frame(&mut or2).await.unwrap();
            assert_eq!(h2.operation, DataOperation::JobArtifact);
            let bytes = b"artifact-bytes".to_vec();
            write_json_frame(&mut os2, &DataResponseHeader { request_id: h2.request_id.clone(), status: ResponseStatus::Ok, mode: ResponseMode::Fixed, body_length: Some(bytes.len() as u64), code: None, message: None, metadata: serde_json::json!({"sha256": "x"}) }).await.unwrap();
            os2.write_all(&bytes).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        });

        let session = Arc::new(IrohSession {
            connection: client_conn,
            session_id: "ses_test".into(),
            wire_version: DATA_PLANE_WIRE_VERSION,
            operations: HashSet::from([DataOperation::JobLogs, DataOperation::JobArtifact]),
            job_id: None,
            expires_at_ms: AtomicU64::new(u64::MAX),
            path_tracker: Arc::new(NetworkPathTracker::new()),
        });

        // Framed logs。
        let mut sink = VecSink(vec![]);
        session
            .request_framed_logs(DataOperation::JobLogs, &serde_json::json!({"jobId": "job1", "lastSeq": 0}), &mut sink)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sink.0.len(), 2, "应收到 2 帧 Log（Heartbeat 跳过、Done 不回调）");
        assert!(matches!(sink.0[0], LogStreamFrame::Log { seq: 1, .. }));
        assert!(
            sink.0.iter().all(|f| matches!(f, LogStreamFrame::Log { .. })),
            "sink 不应收到 Heartbeat（传输层保活帧不进 sink），实际 {:?}",
            sink.0
        );

        // 流式 Fixed（产物）。
        let mut buf = Vec::new();
        session
            .request_fixed_into(DataOperation::JobArtifact, &serde_json::json!({"jobId": "job1", "index": 0, "offset": 0, "length": null}), BodySource::Bytes(vec![]), 1024 * 1024, &mut buf)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(buf, b"artifact-bytes");

        runner.await.unwrap();
    }

    /// 反证：`request_fixed` 的 `BodySource::File` 走**流式写**（分块读文件写 SendStream，不整读
    /// 内存）——撤销流式（回到 `body_to_bytes(File)` 整读）→ 10GiB git bundle 会 OOM。这里用一个
    /// > 单块（64KiB）的临时文件，钉死「文件内容被完整、正确、跨块地流式发出」。
    #[tokio::test(flavor = "multi_thread")]
    async fn request_fixed_file_streams_file_body_over_real_connection() {
        let (client_conn, runner_conn, _ep1, _ep2) = connect_pair().await;

        // 128KiB 临时文件（> 单块 64KiB，验证跨块流式）。
        let tmp = std::env::temp_dir().join(format!("forge-client-test-file-body-{}", std::process::id()));
        let content: Vec<u8> = (0..128 * 1024).map(|i| (i % 251) as u8).collect();
        let content_len = content.len() as u64;
        std::fs::write(&tmp, &content).unwrap();

        let runner = tokio::spawn(async move {
            let (mut os, mut or_) = runner_conn.accept_bi().await.unwrap();
            let h: DataRequestHeader = read_json_frame(&mut or_).await.unwrap();
            assert_eq!(h.operation, DataOperation::GitBundle);
            assert_eq!(h.body_length, content.len() as u64);
            let mut body = vec![0u8; h.body_length as usize];
            tokio::io::AsyncReadExt::read_exact(&mut or_, &mut body).await.unwrap();
            assert_eq!(body, content, "runner 收到的 body 应等于文件内容（跨块流式）");
            let resp = b"{}".to_vec();
            write_json_frame(&mut os, &DataResponseHeader { request_id: h.request_id.clone(), status: ResponseStatus::Ok, mode: ResponseMode::Fixed, body_length: Some(resp.len() as u64), code: None, message: None, metadata: serde_json::json!({}) }).await.unwrap();
            os.write_all(&resp).await.unwrap();
            // 让响应流多活一会儿，确保 client 读到响应 header + body——真实 handler 会一直持住
            // 连接，这里 test-only 用 sleep 模拟（与 `connect` 测试同一手法）。
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        });

        let session = Arc::new(IrohSession {
            connection: client_conn,
            session_id: "ses_test_file".into(),
            wire_version: DATA_PLANE_WIRE_VERSION,
            operations: HashSet::from([DataOperation::GitBundle]),
            job_id: None,
            expires_at_ms: AtomicU64::new(u64::MAX),
            path_tracker: Arc::new(NetworkPathTracker::new()),
        });

        let meter = crate::sync::progress::ByteMeter::new();
        let resp: serde_json::Value = session
            .request_fixed(
                DataOperation::GitBundle,
                &serde_json::json!({"project": "proj", "rulesHash": "h"}),
                BodySource::File { path: tmp.clone(), length: content_len, meter: Some(meter.clone()) },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resp, serde_json::json!({}));
        assert_eq!(meter.sent(), content_len, "Iroh File 请求必须累计实际读出的字节");

        runner.await.unwrap();
        let _ = std::fs::remove_file(&tmp);
    }
    #[derive(Clone, Debug)]
    enum EarlyReply {
        Reject(DataErrorCode),
        DelayedReject(DataErrorCode, std::time::Duration),
        Expired,
        NoReply,
        Malformed,
        InvalidMode,
        WrongRequest,
        Success,
        CloseConnection,
    }

    /// 真实双向QUIC流：runner读完header就提前回复并停止接收；不读大body，精确复现STOP遮蔽。
    async fn request_with_early_reply(
        size: usize,
        reply: EarlyReply,
    ) -> (Result<Result<serde_json::Value, Rejected>>, std::time::Duration) {
        let (client_conn, runner_conn, client_ep, runner_ep) =
            tokio::time::timeout(std::time::Duration::from_secs(5), connect_pair()).await.unwrap();
        let session = IrohSession::new_for_test(client_conn, HashSet::from([DataOperation::SyncFull]));
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut send, mut recv) = runner_conn.accept_bi().await.unwrap();
            let header: DataRequestHeader = read_json_frame(&mut recv).await.unwrap();
            assert_eq!(header.body_length, size as u64);
            match reply {
                EarlyReply::Expired => write_json_frame(&mut send, &RunnerControlFrame::SessionRejected {
                    code: DataErrorCode::CapabilityExpired, message: "真实过期原因".into(), retryable: false,
                }).await.unwrap(),
                EarlyReply::Malformed => write_json_frame(&mut send, &"不是响应header").await.unwrap(),
                EarlyReply::NoReply => { recv.stop(7u32.into()).unwrap(); }
                EarlyReply::CloseConnection => { runner_conn.close(42u32.into(), b"connection-test"); }
                kind => {
                    let invalid_mode = matches!(&kind, EarlyReply::InvalidMode);
                    let wrong_request = matches!(&kind, EarlyReply::WrongRequest);
                    let success = matches!(&kind, EarlyReply::Success);
                    let (code, delay) = match &kind {
                        EarlyReply::Reject(code) => (code.clone(), std::time::Duration::ZERO),
                        EarlyReply::DelayedReject(code, delay) => (code.clone(), *delay),
                        _ => (DataErrorCode::InvalidMetadata, std::time::Duration::ZERO),
                    };
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    let response = DataResponseHeader {
                        request_id: if wrong_request { "other-request".into() } else { header.request_id },
                        status: if success { ResponseStatus::Ok } else { ResponseStatus::Error },
                        mode: if invalid_mode { ResponseMode::Framed } else { ResponseMode::Fixed },
                        body_length: if invalid_mode { None } else { Some(0) },
                        code: Some(code.clone()),
                        message: Some(format!("真实拒绝-{code:?}")), metadata: serde_json::json!({}),
                    };
                    write_json_frame(&mut send, &response).await.unwrap();
                }
            }
            drop(recv);
            // 无响应场景必须保持send打开，不能用EOF冒充“对端一直不回”。连接也活到client结束。
            let _ = done_rx.await;
            drop(send);
        });
        let started = Instant::now();
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), session.request_fixed(
            DataOperation::SyncFull,
            &serde_json::json!({"project":"p", "rulesHash":"h", "contentEncoding":"identity"}),
            BodySource::Bytes(vec![0; size]),
        )).await.expect("提前拒绝或无响应都必须有界结束");
        let elapsed = started.elapsed();
        let _ = done_tx.send(());
        server.await.unwrap();
        client_ep.close().await;
        runner_ep.close().await;
        (result, elapsed)
    }

    // 本组四处4MiB不是拍定：noq-proto 1.1.1的config/transport.rs:546-557默认单流接收窗为
    // 1,250,000字节，Iroh 1.0.3未覆盖；streams/send.rs:67按max_data - pending.offset限流。
    // fake runner只读header、不消费body，4MiB（4,194,304字节）结构性大于窗口，不能提前全写完。
    #[tokio::test(flavor = "multi_thread")]
    async fn early_rejections_preserve_real_codes_for_small_and_large_bodies() {
        for size in [7680, 4 * 1024 * 1024] {
            for code in [DataErrorCode::BodyTooLarge, DataErrorCode::OperationForbidden] {
                let (result, _) = request_with_early_reply(size, EarlyReply::Reject(code.clone())).await;
                let rejected = result.expect("应读到runner拒绝，不能被写流错误遮蔽").unwrap_err();
                assert_eq!(rejected.code.as_deref(), Some(data_error_code_str(code.clone()).as_str()));
                assert_eq!(rejected.message, format!("真实拒绝-{code:?}"));
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn early_rejection_accepts_delayed_real_response_within_grace_period() {
        let delay = std::time::Duration::from_millis(400);
        let (result, elapsed) = request_with_early_reply(
            4 * 1024 * 1024,
            EarlyReply::DelayedReject(DataErrorCode::BodyTooLarge, delay),
        )
        .await;
        let rejected = result.expect("延迟的有效拒绝仍应被读到").unwrap_err();
        assert_eq!(rejected.code.as_deref(), Some(data_error_code_str(DataErrorCode::BodyTooLarge).as_str()));
        assert!(elapsed >= delay, "测试必须真的经过延迟响应：{elapsed:?}");
        assert!(elapsed < EARLY_REJECTION_RESPONSE_TIMEOUT, "有效响应不应超过等待预算：{elapsed:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn early_rejection_preserves_typed_session_expiry() {
        let (result, _) = request_with_early_reply(4 * 1024 * 1024, EarlyReply::Expired).await;
        let err = result.unwrap_err();
        assert!(is_capability_expired(&err), "必须保住既有被动重开的类型化信号：{err:#}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn early_rejection_falls_back_for_missing_malformed_or_unrelated_responses() {
        for reply in [EarlyReply::NoReply, EarlyReply::Malformed, EarlyReply::InvalidMode, EarlyReply::WrongRequest, EarlyReply::Success] {
            let (result, elapsed) = request_with_early_reply(4 * 1024 * 1024, reply.clone()).await;
            let err = result.unwrap_err();
            let expected = if matches!(&reply, EarlyReply::NoReply) { 7 } else { 0 };
            assert!(matches!(err.downcast_ref::<iroh::endpoint::WriteError>(), Some(iroh::endpoint::WriteError::Stopped(code)) if code.into_inner() == expected),
                "必须保留原始写错误，不能采信坏响应或把上传失败变成功：{reply:?} {err:#}");
            assert!(
                elapsed < EARLY_REJECTION_RESPONSE_TIMEOUT + std::time::Duration::from_millis(250),
                "无有效响应不应超过有界等待预算：{reply:?} {elapsed:?}",
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn early_rejection_keeps_actual_connection_failure() {
        let (result, elapsed) = request_with_early_reply(4 * 1024 * 1024, EarlyReply::CloseConnection).await;
        let err = result.unwrap_err();
        assert!(matches!(err.downcast_ref::<iroh::endpoint::WriteError>(), Some(iroh::endpoint::WriteError::ConnectionLost(_))),
            "真正断连必须仍是原始ConnectionLost：{err:#}");
        assert!(elapsed < std::time::Duration::from_secs(1), "真正断连不应等待恢复预算：{elapsed:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn early_rejection_does_not_poll_response_for_non_stopped_write_errors() {
        use futures_util::FutureExt;
        let (client_conn, _runner_conn, client_ep, runner_ep) = connect_pair().await;
        let (_send, mut recv) = client_conn.open_bi().await.unwrap();
        // 健康且无响应的真实流配一个非Stopped错误：若实现误等响应，第一次poll必为Pending。
        let result = read_rejection_after_write_error(&mut recv, "req_test", iroh::endpoint::WriteError::ClosedStream)
            .now_or_never().expect("非Stopped错误必须同步返回，不能等响应预算");
        assert!(matches!(result.unwrap_err().downcast_ref::<iroh::endpoint::WriteError>(), Some(iroh::endpoint::WriteError::ClosedStream)));
        client_ep.close().await;
        runner_ep.close().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn session_pool_singleflight_connects_once() {
        let (client_conn, _runner_conn, _ep1, _ep2) = connect_pair().await;
        let pool = Arc::new(SessionPool::new());
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let barrier = Arc::new(tokio::sync::Barrier::new(6));

        let mut handles = Vec::new();
        for _ in 0..6 {
            let pool = pool.clone();
            let calls = calls.clone();
            let conn = client_conn.clone();
            let barrier = barrier.clone();
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                let key = SessionKey::Workspace { runner_id: "r1".into(), project: "p".into() };
                let session = pool
                    .get_or_connect(key, async move {
                        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        // 慢 connect：确保其它 5 个任务在第一个 connect 完成前都已抓到 OnceCell。
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        Ok(Arc::new(IrohSession {
                            connection: conn,
                            session_id: "ses_test".into(),
                            wire_version: DATA_PLANE_WIRE_VERSION,
                            operations: HashSet::new(),
                            job_id: None,
                            expires_at_ms: AtomicU64::new(u64::MAX),
                            path_tracker: Arc::new(NetworkPathTracker::new()),
                        }))
                    })
                    .await
                    .unwrap();
                let _ = session; // 持有到任务结束，避免过早 drop 触发合法重建
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        // 反证：singleflight 失效（去掉 OnceCell 或锁内不 double-check）时这里会是 6。
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1, "并发同 key 只该 connect 一次");
    }

    /// 造一对直连 endpoint，返回 (client_conn, runner_conn, client_ep, runner_ep)——ep 要留着保活。
    ///
    /// `pub(crate)`：`network/transport.rs` 的 `IrohRunnerTransport::fetch_artifact_range` 负例
    /// 测试也要起一对直连 Iroh endpoint 手工构造 runner 侧响应——跟这里现有的一批测试
    /// （`framed_logs_and_streaming_artifact_over_real_connection` 等）同一个夹具需求，不重复
    /// 写第二份 endpoint 配对样板代码。
    pub(crate) async fn connect_pair() -> (Connection, Connection, Endpoint, Endpoint) {
        use iroh::address_lookup::MemoryLookup;
        use iroh::endpoint::presets;
        let disco = MemoryLookup::new();
        let ep1 = Endpoint::builder(presets::Minimal)
            .address_lookup(disco.clone())
            .alpns(vec![forge_proto::data_plane::FORGE_DATA_ALPN.to_vec()])
            .bind_addr("127.0.0.1:0")
            .unwrap()
            .bind()
            .await
            .unwrap();
        let ep2 = Endpoint::builder(presets::Minimal)
            .address_lookup(disco.clone())
            .alpns(vec![forge_proto::data_plane::FORGE_DATA_ALPN.to_vec()])
            .bind_addr("127.0.0.1:0")
            .unwrap()
            .bind()
            .await
            .unwrap();
        disco.add_endpoint_info(ep1.addr());
        disco.add_endpoint_info(ep2.addr());
        let (c1, c2) = tokio::join!(
            ep1.connect(ep2.id(), forge_proto::data_plane::FORGE_DATA_ALPN),
            async {
                let incoming = ep2.accept().await.unwrap();
                let a = incoming.accept().unwrap();
                a.await.unwrap()
            }
        );
        (c1.unwrap(), c2, ep1, ep2)
    }

    /// 反证：session drop 后（连接断了）get_or_connect 应重新 connect——撤销 `in_flight` 的 remove，
    /// 这里会因 OnceCell 泄漏导致 calls==1（快路径一直命中已断 session，reviewer 抓出的 bug）。
    #[tokio::test(flavor = "multi_thread")]
    async fn session_pool_reconnects_after_session_drop() {
        let (client_conn, _runner_conn, _ep1, _ep2) = connect_pair().await;
        let pool = SessionPool::new();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let key = SessionKey::Workspace { runner_id: "r1".into(), project: "p".into() };

        let mk = |calls: &Arc<std::sync::atomic::AtomicUsize>, conn: Connection| {
            let calls = calls.clone();
            async move {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(Arc::new(IrohSession {
                    connection: conn,
                    session_id: "ses_test".into(),
                    wire_version: DATA_PLANE_WIRE_VERSION,
                    operations: HashSet::new(),
                    job_id: None,
                    expires_at_ms: AtomicU64::new(u64::MAX),
                    path_tracker: Arc::new(NetworkPathTracker::new()),
                }))
            }
        };

        let session1 = pool.get_or_connect(key.clone(), mk(&calls, client_conn.clone())).await.unwrap();
        drop(session1); // 唯一强引用 drop → session drop → Weak::upgrade None

        let _session2 = pool.get_or_connect(key, mk(&calls, client_conn.clone())).await.unwrap();

        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2, "session drop 后应重新 connect");
    }

    /// 反证：accept loop 只持 Weak 不持强引用——drop 掉唯一强引用后 session 真正 drop、Weak 失效。
    /// 撤销 accept loop 的 Weak（改持强 Arc 跨 accept）→ session 被 accept loop 吊住、`upgrade()`
    /// 恒 Some、这里失败（iroh-auditor 抓出：不能用瞬时 `strong_count==1` 断言，会跟调度器赛跑）。
    #[tokio::test(flavor = "multi_thread")]
    async fn accept_loop_lets_session_drop_when_transport_releases() {
        let (client_conn, _runner_conn, _ep1, _ep2) = connect_pair().await;
        let session = Arc::new(IrohSession {
            connection: client_conn,
            session_id: "ses_test".into(),
            wire_version: DATA_PLANE_WIRE_VERSION,
            operations: HashSet::new(),
            job_id: None,
            expires_at_ms: AtomicU64::new(u64::MAX),
            path_tracker: Arc::new(NetworkPathTracker::new()),
        });
        spawn_proxy_accept_loop(&session);
        let weak = Arc::downgrade(&session);
        drop(session); // 唯一强引用 drop
        tokio::task::yield_now().await;
        assert!(
            weak.upgrade().is_none(),
            "accept loop 持强引用会让 session 永不 drop（SessionPool Weak 缓存失效）"
        );
    }

    /// 反证：path logger 与 accept loop 同一引用语义——只持 Connection clone + 值拷贝、不持
    /// `Arc<IrohSession>` 强引用。撤销 `spawn_path_logger` 里的 clone 改持强 Arc → session 被吊住、
    /// `upgrade()` 恒 Some、这里失败。
    #[tokio::test(flavor = "multi_thread")]
    async fn path_logger_does_not_hold_session_strong_ref() {
        let (client_conn, _runner_conn, _ep1, _ep2) = connect_pair().await;
        let session = Arc::new(IrohSession {
            connection: client_conn,
            session_id: "ses_test".into(),
            wire_version: DATA_PLANE_WIRE_VERSION,
            operations: HashSet::new(),
            job_id: None,
            expires_at_ms: AtomicU64::new(u64::MAX),
            path_tracker: Arc::new(NetworkPathTracker::new()),
        });
        // 缺陷① 修复后 events 在 connect 里订阅、作参数传入——这里模拟同一形态。
        let events = session.connection.path_events();
        spawn_path_logger(&session, events);
        let weak = Arc::downgrade(&session);
        drop(session); // 唯一强引用 drop
        tokio::task::yield_now().await;
        assert!(
            weak.upgrade().is_none(),
            "path logger 持强引用会让 session 永不 drop"
        );
    }

    /// 反证：kind 判定与 runner `debug_network` 同一口径——Relay → relay、Ip → ip。撤销
    /// `is_relay()` 判定（或反着写）→ 这里失败，两侧 pathKind 语义对不上。
    #[test]
    fn path_kind_distinguishes_ip_and_relay() {
        use iroh::TransportAddr;
        assert_eq!(path_kind(&TransportAddr::Ip("127.0.0.1:9".parse().unwrap())), "ip");
        assert_eq!(path_kind(&TransportAddr::Relay("https://relay.example.com".parse().unwrap())), "relay");
    }

    // ── 网络路径追踪器（design/20 §4.5/§7.4）── tracker 的路径注入方法与 connection 解耦，
    //    单测直接喂样本列表，不必起真实 Iroh endpoint。

    fn sample(kind: &str, local: Option<&str>, remote: Option<&str>, relay: Option<&str>, selected: bool) -> PullNetworkPathSample {
        PullNetworkPathSample {
            kind: kind.to_string(),
            local_ip: local.map(str::to_string),
            remote_ip: remote.map(str::to_string),
            relay_url: relay.map(str::to_string),
            interface_name: None,
            selected,
            rtt_ms: Some(50),
        }
    }

    /// 反证 §9.1「只记最后选路就够」+ 连续重复 Selected 不计变化：history 是纯切换日志
    /// （⑨：无初始条目），finalPaths 的 selected 与最终一致。所有 Selected 都经 handle_selected
    /// seam 注入（不绕过它直接调 record_selected）。
    #[test]
    fn tracker_records_real_changes_without_counting_duplicates() {
        let tracker = NetworkPathTracker::new();
        let snap = || vec![sample("ip", Some("100.96.64.57"), Some("10.211.219.45"), None, true)];
        // 初始快照只喂 finalPaths，不写 history（⑨）。
        tracker.initialize_with(snap());
        // 第一次 Selected：TS。
        tracker.handle_selected(sample("ip", Some("100.96.64.57"), Some("10.211.219.45"), None, true), snap());
        // 连续重复 Selected 同一身份：不计变化。
        tracker.handle_selected(sample("ip", Some("100.96.64.57"), Some("10.211.219.45"), None, true), snap());
        // 切 ZT。
        tracker.handle_selected(sample("ip", Some("192.168.183.243"), Some("192.168.183.46"), None, true), snap());
        // 再切回 TS。
        tracker.handle_selected(sample("ip", Some("100.96.64.57"), Some("10.211.219.45"), None, true), snap());

        let frozen = tracker.freeze();
        assert_eq!(frozen.selected_change_count, 3, "TS→ZT→TS 三次真实变化；连续重复 Selected 不计");
        assert_eq!(frozen.selected_history.len(), 3, "纯切换日志：三条切换");
        let remotes: Vec<&str> = frozen.selected_history.iter().filter_map(|e| e.path.remote_ip.as_deref()).collect();
        assert_eq!(remotes, vec!["10.211.219.45", "192.168.183.46", "10.211.219.45"], "历史顺序 = TS→ZT→TS，不是三条 TS");
        assert!(frozen.final_paths.iter().any(|p| p.selected && p.remote_ip.as_deref() == Some("10.211.219.45")));
    }

    /// 🔴 缺陷② 反证（复核第二轮）：同一个 final_snapshot（终态 C），喂两个不同的事件 payload
    /// B、C——历史必须反映 B 和 C，而不是两次快照值。测试经过 handle_selected（那段会被改坏的
    /// handler），不绕过它直接调 record_selected。退回「历史从快照读」时这里必红。
    #[test]
    fn handle_selected_uses_event_payload_not_final_snapshot() {
        let tracker = NetworkPathTracker::new();
        // 终态快照：C 选中。
        let final_snapshot = vec![sample("ip", Some("100.96.64.57"), Some("10.211.219.45"), None, true)];
        // 事件队列依次 B、C，但 handler 每次拿到的 final_snapshot 都是 C。
        tracker.handle_selected(sample("ip", Some("192.168.183.243"), Some("192.168.183.46"), None, true), final_snapshot.clone());
        tracker.handle_selected(sample("ip", Some("100.96.64.57"), Some("10.211.219.45"), None, true), final_snapshot.clone());

        let frozen = tracker.freeze();
        let remotes: Vec<&str> = frozen.selected_history.iter().filter_map(|e| e.path.remote_ip.as_deref()).collect();
        assert_eq!(remotes, vec!["192.168.183.46", "10.211.219.45"], "历史必须按事件 payload 记 B→C，不是两次快照 C");
        assert_eq!(frozen.selected_change_count, 2, "两次真实切换");
    }

    /// 🔴 缺陷⑨ 反证（复核第二轮）：subscribe() 与 paths() 非原子——快照可能读到「订阅后才发生
    /// 的切换」的终态 C，而事件队列里是 B、C。若把快照 selected=C 写进 history，会拼出 C→B→C
    /// 假历史。initialize_with 只喂 finalPaths，history 由事件流构造 ⇒ 历史必须 = [B, C]。
    /// 把 initialize_with 退回「快照 selected 写进 history[0]」时，这里必红。
    #[test]
    fn snapshot_selected_is_not_written_into_history() {
        let tracker = NetworkPathTracker::new();
        // 快照读到终态 C（selected）——但订阅与快照之间其实发生过 B、C 两次切换。
        tracker.initialize_with(vec![sample("ip", Some("100.96.64.57"), Some("10.211.219.45"), None, true)]);
        // 事件队列按序交付 B、C（快照始终是 C）。
        let snap = || vec![sample("ip", Some("100.96.64.57"), Some("10.211.219.45"), None, true)];
        tracker.handle_selected(sample("ip", Some("192.168.183.243"), Some("192.168.183.46"), None, true), snap());
        tracker.handle_selected(sample("ip", Some("100.96.64.57"), Some("10.211.219.45"), None, true), snap());

        let frozen = tracker.freeze();
        let remotes: Vec<&str> = frozen.selected_history.iter().filter_map(|e| e.path.remote_ip.as_deref()).collect();
        assert_eq!(remotes, vec!["192.168.183.46", "10.211.219.45"], "历史必须 = [B, C]，不得 = [C, B, C]（快照 selected 不当初始）");
        assert_eq!(frozen.selected_change_count, 2, "两次真实切换");
    }

    /// 🔴 缺陷① 反证（复核第三轮）：订阅必须先于快照。前两版假绿的根因是用真实 Iroh 连接注入
    /// 事件——`Connection::close()` 只是异步发起，错误顺序下 `subscribe()` 也可能在 `Closed` 真正
    /// 发出前完成。这条不依赖真实连接的异步行为：subscribe/between/snapshot 三步都是闭包，在同步
    /// 调用栈里顺序执行；timeline 记录真实执行顺序。正确实现 = [subscribe, between, snapshot]；
    /// 退回 snapshot→subscribe 时顺序变 [between, subscribe, snapshot] 或 [snapshot, …]，断言必红。
    /// 要验的是「subscribe 与 snapshot 的先后」这个纯顺序性质，不需要真实 Iroh 连接参与。
    #[test]
    fn begin_path_observation_subscribes_before_snapshot() {
        let timeline = std::rc::Rc::new(std::cell::RefCell::new(Vec::<&'static str>::new()));

        let subscribe = {
            let timeline = timeline.clone();
            move || {
                timeline.borrow_mut().push("subscribe");
                futures_util::stream::empty::<PathEvent>()
            }
        };
        let between = {
            let timeline = timeline.clone();
            move || {
                timeline.borrow_mut().push("between");
            }
        };
        let snapshot = {
            let timeline = timeline.clone();
            move || {
                timeline.borrow_mut().push("snapshot");
                Vec::<PullNetworkPathSample>::new()
            }
        };

        // begin_path_observation_inner 对事件流类型是泛型的——测试用自己的空流跑完整个顺序，
        // 只断言三步的执行次序。这就是它跟真实 Iroh 连接的区别：顺序是同步的、可判定的，
        // 不依赖任何异步事件分发时序。
        let (_events, _tracker) = begin_path_observation_inner(subscribe, between, snapshot);
        drop(_events);
        drop(_tracker);

        let order = timeline.borrow().clone();
        assert_eq!(
            order,
            vec!["subscribe", "between", "snapshot"],
            "订阅必须先于快照——退回 snapshot→subscribe 时此顺序必被打乱"
        );
    }

    /// 🔴 缺陷① 前提反证（负向对照）：broadcast subscribe 不回放历史。用一个「见证者」先订阅、
    /// 完整消费到 close 发出的全部 Closed 事件（证明事件确实发生了），再做一个晚订阅——晚订阅
    /// 收不到任何 Closed。这条与上面那条一正一反，共同钉住「顺序承重」：错过的事件不会在订阅后
    /// 补回来（missedEventCount 也标不了它），所以 `begin_path_observation` 的订阅先于快照是硬
    /// 约束、不是风格偏好。
    #[tokio::test(flavor = "multi_thread")]
    async fn subscribing_after_close_loses_the_close_event() {
        let (client_conn, _runner_conn, _ep1, _ep2) = connect_pair().await;
        // 见证者先订阅——完整消费到 Closed，证明 close 确实发出了事件。
        let mut witness = client_conn.path_events();
        client_conn.close(0u32.into(), b"test");
        let mut witness_saw_closed = false;
        while let Some(event) = witness.next().await {
            if matches!(event, PathEvent::Closed { .. }) {
                witness_saw_closed = true;
            }
        }
        assert!(witness_saw_closed, "前提不成立：close 应发出 Closed 事件（见证者已订阅）");

        // 事件全部发出之后才订阅：broadcast 不回放，晚订阅收不到 Closed。
        let mut late = client_conn.path_events();
        let mut late_saw_closed = false;
        while let Some(event) = late.next().await {
            if matches!(event, PathEvent::Closed { .. }) {
                late_saw_closed = true;
                break;
            }
        }
        assert!(
            !late_saw_closed,
            "订阅晚于 close，Closed 事件应当丢失——这正是缺陷①的窗口，订阅必须先于快照"
        );
    }

    /// 反证 §9.1「path event 丢帧可以忽略」：Lagged 累加 missedEventCount，页面据此显示
    /// 「路径历史不完整」，不能把丢帧显示成「从未切换」。
    #[test]
    fn tracker_accumulates_lagged_missed_events() {
        let tracker = NetworkPathTracker::new();
        tracker.on_lagged_with(3, vec![sample("ip", Some("1.2.3.4"), Some("5.6.7.8"), None, true)]);
        tracker.on_lagged_with(2, vec![sample("ip", Some("1.2.3.4"), Some("5.6.7.8"), None, true)]);
        let frozen = tracker.freeze();
        assert_eq!(frozen.missed_event_count, 5, "missedEventCount 是完整累计");
    }

    /// 反证 §9.1「只记 job 汇总就够」的同构：finalPaths 超过 16 条时冻结截断 + 标记 truncated，
    /// 且 selected 路径排在最前（stable 排序，§4.5 #1）。
    #[test]
    fn tracker_sorts_and_truncates_final_paths_to_16() {
        let tracker = NetworkPathTracker::new();
        // 17 条路径，selected 的那条排最后（构造成乱序，验证排序不依赖注入顺序）。
        let mut paths: Vec<PullNetworkPathSample> = (0..16)
            .map(|i| sample("ip", None, Some(&format!("10.0.0.{i}")), None, false))
            .collect();
        paths.push(sample("ip", Some("192.168.183.243"), Some("192.168.183.46"), None, true));
        tracker.refresh_paths(paths);

        let frozen = tracker.freeze();
        assert_eq!(frozen.final_paths.len(), 16, "截断到 16 条");
        assert!(frozen.truncated, "超过 16 条必须标记 truncated");
        assert!(frozen.final_paths[0].selected, "selected 路径必须排在最前（selected 降序）");
    }

    /// 反证 §4.5 #2「selectedChangeCount 不因截断变小」：history 超过 16 条时保留第一条 +
    /// 最新 15 条，change count 仍是完整总数。⑨：history 是纯切换日志，第一条 = 第一次切换。
    #[test]
    fn tracker_history_bounded_keeps_first_and_latest_15_with_full_change_count() {
        let tracker = NetworkPathTracker::new();
        let snap = || vec![sample("ip", Some("100.96.64.57"), Some("10.211.219.45"), None, true)];
        // 连续 20 次真实切换（经 handle_selected seam，不绕过）。
        for i in 0..20 {
            tracker.handle_selected(sample("ip", None, Some(&format!("192.168.200.{i}")), None, true), snap());
        }
        let frozen = tracker.freeze();
        assert_eq!(frozen.selected_change_count, 20, "change count 是完整总数，不因截断变小");
        assert_eq!(frozen.selected_history.len(), 16, "第一条 + 最新 15 条");
        assert!(frozen.truncated, "history 截断必须标记 truncated");
        assert!(frozen.selected_history[0].path.remote_ip.as_deref() == Some("192.168.200.0"), "第一条是第一次切换");
        assert!(frozen.selected_history[15].path.remote_ip.as_deref() == Some("192.168.200.19"), "最新一条是最后一次变化");
    }

    /// 反证 §4.5 #5「从 IP 网段猜 overlay」：interfaceName 查不到就 null，不猜。用必不存在的
    /// 网段（TEST-NET）验证 0 命中 → null；用解析不出的字符串验证 parse 失败 → null。
    #[test]
    fn interface_name_lookup_returns_none_when_no_or_ambiguous_match() {
        // 198.51.100.0/24 是 TEST-NET-2，测试环境不会真有这个 IP 的接口。
        assert_eq!(interface_name_for_ip("198.51.100.7"), None);
        // 解析不出 → null，不让观测失败。
        assert_eq!(interface_name_for_ip("not-an-ip"), None);
    }

    /// wire 形状：sample 序列化字段名/形状与 manager zod 的 PullNetworkPathSample 一致
    /// （camelCase，可空字段 null）——POST body 靠它跟 manager 对表。
    #[test]
    fn sample_serializes_to_manager_camel_case() {
        let s = sample("ip", Some("192.168.183.243"), Some("192.168.183.46"), None, true);
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["kind"], "ip");
        assert_eq!(v["localIp"], "192.168.183.243");
        assert_eq!(v["remoteIp"], "192.168.183.46");
        assert_eq!(v["relayUrl"], serde_json::Value::Null);
        assert_eq!(v["interfaceName"], serde_json::Value::Null);
        assert_eq!(v["selected"], true);
        assert_eq!(v["rttMs"], 50);
    }

    /// 反证：proxy.tcp 完整链路——client 拨真实 TCP echo server、回 Duplex 响应、双向字节隧道。
    /// 撤销任一方向拷贝（或 Duplex 响应）→ runner 读不到回显/响应。
    #[tokio::test(flavor = "multi_thread")]
    async fn proxy_tcp_dials_target_and_tunnels_bytes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // 真实 TCP echo server（client 要拨的真实目标）。
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_port = listener.local_addr().unwrap().port();
        let echo = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            loop {
                match sock.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if sock.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });

        let (client_conn, runner_conn, _ep1, _ep2) = connect_pair().await;

        // runner 侧：open_bi → 写 proxy.tcp header（等价 RunnerSession::open_proxy_stream；写才触发
        // stream-open 送达 client）→ 读 Duplex 响应 → 写 "ping" → 读回显 → finish。
        let runner = tokio::spawn(async move {
            let (mut rs, mut rr) = runner_conn.open_bi().await.unwrap();
            write_json_frame(
                &mut rs,
                &DataRequestHeader {
                    wire_version: DATA_PLANE_WIRE_VERSION,
                    request_id: "req_proxy".into(),
                    operation: DataOperation::ProxyTcp,
                    body_length: 0,
                    metadata: serde_json::json!({"jobId": "job1", "host": "127.0.0.1", "port": target_port}),
                },
            )
            .await
            .unwrap();
            let resp: DataResponseHeader = read_json_frame(&mut rr).await.unwrap();
            assert_eq!(resp.status, ResponseStatus::Ok);
            assert_eq!(resp.mode, ResponseMode::Duplex);
            rs.write_all(b"ping").await.unwrap();
            let mut buf = [0u8; 4];
            let n = rr.read(&mut buf).await.unwrap().unwrap();
            assert_eq!(&buf[..n], b"ping", "应收到 echo 回显");
            let _ = rs.finish();
        });

        // client 侧：accept → 读 header（等价 accept loop）→ handle_proxy_stream。
        let (send, mut recv) = client_conn.accept_bi().await.unwrap();
        let header: DataRequestHeader = read_json_frame(&mut recv).await.unwrap();
        let session = Arc::new(IrohSession {
            connection: client_conn,
            session_id: "ses_test".into(),
            wire_version: DATA_PLANE_WIRE_VERSION,
            operations: HashSet::from([DataOperation::ProxyTcp]),
            job_id: Some("job1".into()),
            expires_at_ms: AtomicU64::new(u64::MAX),
            path_tracker: Arc::new(NetworkPathTracker::new()),
        });
        crate::network::proxy::handle_proxy_stream(session.clone(), send, recv, header).await.unwrap();

        runner.await.unwrap();
        echo.await.unwrap();
    }

    /// 反证：jobId 不符 → CapabilityWrongJob；capability 不含 proxy.tcp → OperationForbidden。
    /// 撤销校验（或改成「照常拨号」）→ runner 会读到 Duplex 而非错误响应。
    #[tokio::test(flavor = "multi_thread")]
    async fn proxy_tcp_rejects_wrong_job_and_missing_capability() {
        let (client_conn, runner_conn, _ep1, _ep2) = connect_pair().await;

        // 子用例 1：metadata.jobId != session.job_id。
        {
            let rc = runner_conn.clone();
            let runner = tokio::spawn(async move {
                let (mut rs, mut rr) = rc.open_bi().await.unwrap();
                write_json_frame(
                    &mut rs,
                    &DataRequestHeader {
                        wire_version: DATA_PLANE_WIRE_VERSION,
                        request_id: "req_wrong_job".into(),
                        operation: DataOperation::ProxyTcp,
                        body_length: 0,
                        metadata: serde_json::json!({"jobId": "job2", "host": "127.0.0.1", "port": 1}),
                    },
                )
                .await
                .unwrap();
                let resp: DataResponseHeader = read_json_frame(&mut rr).await.unwrap();
                assert_eq!(resp.status, ResponseStatus::Error);
                assert_eq!(resp.code, Some(DataErrorCode::CapabilityWrongJob));
            });
            let (send, mut recv) = client_conn.clone().accept_bi().await.unwrap();
            let header: DataRequestHeader = read_json_frame(&mut recv).await.unwrap();
            let session = Arc::new(IrohSession {
                connection: client_conn.clone(),
                session_id: "ses_test".into(),
                wire_version: DATA_PLANE_WIRE_VERSION,
                operations: HashSet::from([DataOperation::ProxyTcp]),
                job_id: Some("job1".into()),
                expires_at_ms: AtomicU64::new(u64::MAX),
                path_tracker: Arc::new(NetworkPathTracker::new()),
            });
            crate::network::proxy::handle_proxy_stream(session.clone(), send, recv, header).await.unwrap();
            runner.await.unwrap();
        }

        // 子用例 2：session 的 accepted_operations 不含 proxy.tcp。
        {
            let rc = runner_conn.clone();
            let runner = tokio::spawn(async move {
                let (mut rs, mut rr) = rc.open_bi().await.unwrap();
                write_json_frame(
                    &mut rs,
                    &DataRequestHeader {
                        wire_version: DATA_PLANE_WIRE_VERSION,
                        request_id: "req_no_cap".into(),
                        operation: DataOperation::ProxyTcp,
                        body_length: 0,
                        metadata: serde_json::json!({"jobId": "job1", "host": "127.0.0.1", "port": 1}),
                    },
                )
                .await
                .unwrap();
                let resp: DataResponseHeader = read_json_frame(&mut rr).await.unwrap();
                assert_eq!(resp.status, ResponseStatus::Error);
                assert_eq!(resp.code, Some(DataErrorCode::OperationForbidden));
            });
            let (send, mut recv) = client_conn.clone().accept_bi().await.unwrap();
            let header: DataRequestHeader = read_json_frame(&mut recv).await.unwrap();
            let session = Arc::new(IrohSession {
                connection: client_conn.clone(),
                session_id: "ses_test".into(),
                wire_version: DATA_PLANE_WIRE_VERSION,
                operations: HashSet::from([DataOperation::JobLogs]), // 不含 ProxyTcp
                job_id: Some("job1".into()),
                expires_at_ms: AtomicU64::new(u64::MAX),
                path_tracker: Arc::new(NetworkPathTracker::new()),
            });
            crate::network::proxy::handle_proxy_stream(session.clone(), send, recv, header).await.unwrap();
            runner.await.unwrap();
        }
    }

    /// 反证：拨真实目标失败（连一个无 listener 的端口）→ TargetConnectFailed，不回 Duplex。
    #[tokio::test(flavor = "multi_thread")]
    async fn proxy_tcp_dial_failure_returns_target_connect_failed() {
        let (client_conn, runner_conn, _ep1, _ep2) = connect_pair().await;

        // 找一个没有 listener 的端口：bind 0 拿到端口后立刻 drop listener，再连必然 ECONNREFUSED。
        let dead_port = {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap().port()
        };

        let runner = tokio::spawn(async move {
            let (mut rs, mut rr) = runner_conn.open_bi().await.unwrap();
            write_json_frame(
                &mut rs,
                &DataRequestHeader {
                    wire_version: DATA_PLANE_WIRE_VERSION,
                    request_id: "req_dial_fail".into(),
                    operation: DataOperation::ProxyTcp,
                    body_length: 0,
                    metadata: serde_json::json!({"jobId": "job1", "host": "127.0.0.1", "port": dead_port}),
                },
            )
            .await
            .unwrap();
            let resp: DataResponseHeader = read_json_frame(&mut rr).await.unwrap();
            assert_eq!(resp.status, ResponseStatus::Error);
            assert_eq!(resp.code, Some(DataErrorCode::TargetConnectFailed));
        });
        let (send, mut recv) = client_conn.accept_bi().await.unwrap();
        let header: DataRequestHeader = read_json_frame(&mut recv).await.unwrap();
        let session = Arc::new(IrohSession {
            connection: client_conn,
            session_id: "ses_test".into(),
            wire_version: DATA_PLANE_WIRE_VERSION,
            operations: HashSet::from([DataOperation::ProxyTcp]),
            job_id: Some("job1".into()),
            expires_at_ms: AtomicU64::new(u64::MAX),
            path_tracker: Arc::new(NetworkPathTracker::new()),
        });
        crate::network::proxy::handle_proxy_stream(session.clone(), send, recv, header).await.unwrap();
        runner.await.unwrap();
    }
}
