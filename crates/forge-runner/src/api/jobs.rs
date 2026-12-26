//! 产物下载：`GET /v1/jobs/:id/artifacts/:index`（docs/runner/02「产物（X-Forge-Job-Secret）」）
//! 与 native 目录产物的叶子下载 `GET /v1/jobs/:id/executions/:executionId/artifact-leaf`
//! （docs/design/18 §8.1.2「目录产物优先目录同步」）。两个端点共用同一套鉴权头、Range 语义与
//! 响应组装（见 `serve_bytes`），差别只在真相文件按什么键存：docker 路按 jobId，native 路按
//! jobId+executionId。
//!
//! 【鉴权跟同步组不是同一个模型，故意不复用 `AuthedProject`】docs/runner/02「鉴权模型」表
//! 里说得很直接：日志 SSE、产物下载走 `X-Forge-Job-Secret`，"本地字符串比对，零外部依赖"——
//! 跟同步组的 `Bearer project_token`（要问 manager）是两条完全不同的信任链，理由是这个端点
//! 服务的场景根本没有机器/项目身份，只有一次性构建令牌（随 `JobSpec` 下发）。所以这里没有
//! `ProjectAuth` 那种"问 manager + 缓存"的机制，也没有必要——秘密的真相就在下面要读的这份
//! 清单文件里，不在别处。
//!
//! 【真相的来源：`exec::artifact_manifest`，不是 `AppState`/`ActiveJobs`】下载可能发生在
//! job 早已终态、`ActiveJobs` 里已经找不到它之后（CLI 事后来拉产物），所以不能指望"job 还
//! 在跑"这件事——`run_job` 在构建成功那一刻把 `job_secret`/workspace 路径/产物列表落成
//! `{job_id}.artifacts.json`，这里只读它，见该模块文件头对这个设计缺口的完整说明。
//!
//! 错误响应复用 `sync::ServiceError`（跟 git.rs 一样，同一个 `{error,code,...extra}` 信封）。
//! docs 给这个端点定义的状态码只有两个：`401 BAD_JOB_SECRET`、`404 ARTIFACT_GONE`——**这里
//! 严格按文档给的这两个码走，不额外发明一个 `JOB_UNKNOWN`**（日志 SSE 端点的表里有
//! `404 JOB_UNKNOWN`，但那是另一个端点的协议，产物下载的表里没有这一行，不能想当然搬过来）：
//! 清单文件不存在（job 没成功过 / 从没见过这个 job_id / 已被回收）统一报 `ARTIFACT_GONE`，
//! 这一个码本来就同时覆盖"曾经存在但现在没了"和"我们没法区分它是否存在过"两种情况——鉴权
//! 前置到"先看清单在不在"这一步，一个不知道 job_secret 的人也只能问到"这个 job 有没有产物
//! 清单"，问不到任何更细的信息，不构成额外的信息泄露。
//!
//! 【#57 加的 HTTP Range 支持】`docs/client/07-APK差量拉取.md`——APK 条目级差量拉取需要先
//! 用小范围 Range 请求读 ZIP 中央目录，再对变更条目分别发 Range 请求，不整份下载。这里只加
//! **单一 range**（`bytes=start-end` / `bytes=start-` / `bytes=-suffix_len`）支持，标准
//! `Accept-Ranges: bytes` 声明，`Content-Range`/`206`/`416` 全按 RFC 7233 走；**故意不支持
//! 多段 range**（`bytes=A-B,C-D`，`multipart/byteranges` 响应）——设计稿里评估过，解析复杂度
//! 跟收益不成正比，收到多段请求时按 RFC 7233 允许的"服务端可以忽略 Range、原样返回整份"处理
//! （不报错，退化成普通 `200`），不强行支持。没带 `Range` 头时行为跟之前完全一样，不影响任何
//! 现有调用方（`forge pull` 的全量下载路径）。

use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::{FromRequestParts, Path, Query, State};
use axum::http::request::Parts;
use axum::http::header::HeaderName;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use forge_proto::artifact_encoding::{
    ArtifactEncoding, HEADER_ACCEPT_ARTIFACT_ENCODING, HEADER_ARTIFACT_ENCODING,
    HEADER_BASE_SHA256, HEADER_DELTA_FALLBACK, HEADER_MAX_WINDOW_LOG,
};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

use super::AppState;
use crate::exec::artifact_codec::{ArtifactEncodingRequest, EncodedArtifact};
use crate::services::error::ServiceError;
use crate::services::jobs::NativeArtifactContent;
use crate::sync::{SyncMode, SyncSummary};

/// `X-Forge-Job-Secret` 头——**故意做成不会失败的 extractor**（`Rejection =
/// Infallible`），缺头就是 `None`，交给 handler 统一走"跟清单里的 job_secret 比对"这一条
/// 路径去拒绝（缺头等价于"提供了一个永远不匹配的空字符串"），不单独开一个"缺头"分支——
/// 少一种状态就少一处可能对不上文档表（文档表里也只有 `BAD_JOB_SECRET` 一个码，没有区分
/// "没带"和"带错了"）。
pub(crate) struct JobSecretHeader(pub Option<String>);

impl<S: Sync> FromRequestParts<S> for JobSecretHeader {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let value = parts.headers.get("x-forge-job-secret").and_then(|v| v.to_str().ok()).map(str::to_string);
        Ok(JobSecretHeader(value))
    }
}

/// 请求方带来的 `Range` 头原始值——同样做成不会失败的 extractor（缺头/不是合法 UTF-8 都当
/// 没带），解析放到 handler 里做，因为"解析失败"和"没带"要走不同分支（前者按 RFC 7233
/// 退化成忽略 Range、原样返回整份；后者从一开始就是普通请求，两者殊途同归但语义不同，写在
/// 一起容易把"我们不支持这种写法"和"你压根没写"混为一谈）。
pub(crate) struct RangeHeader(pub Option<String>);

impl<S: Sync> FromRequestParts<S> for RangeHeader {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let value = parts.headers.get(header::RANGE).and_then(|v| v.to_str().ok()).map(str::to_string);
        Ok(RangeHeader(value))
    }
}

/// 产物编码协商请求头（无头或非法值静默降级为 `None`，确保老客户端 100% 兼容）。
pub(crate) struct ArtifactEncodingHeaders(pub ArtifactEncodingRequest);

impl<S: Sync> FromRequestParts<S> for ArtifactEncodingHeaders {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let header_str = |name: &str| {
            parts
                .headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        let accept_encoding = header_str(HEADER_ACCEPT_ARTIFACT_ENCODING);
        let base_sha256 = header_str(HEADER_BASE_SHA256);
        let max_window_log = header_str(HEADER_MAX_WINDOW_LOG).and_then(|v| v.parse::<u8>().ok());
        Ok(ArtifactEncodingHeaders(ArtifactEncodingRequest {
            accept_encoding,
            base_sha256,
            max_window_log,
        }))
    }
}

/// 单一 range 解析结果——`start`/`end` 都是**闭区间**、字节偏移，`end` 已经被 clamp 到
/// `len - 1`（`bytes=start-`/开放式结尾）。
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SingleRange {
    pub start: u64,
    pub end: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RangeOutcome {
    /// 单一、合法、能被满足的 range。
    Satisfiable(SingleRange),
    /// 语法合法但语义上不可能被满足（比如 `start >= len`）——RFC 7233 要求回 `416`。
    Unsatisfiable,
    /// 没带 `Range` 头，或者带了但不是我们支持的"单一 range"形态（多段 range / 解析不出来）
    /// ——这两种统一退化成普通全量响应，不报错（RFC 7233 允许服务端忽略无法处理的 Range）。
    Ignore,
}

/// 解析 `Range: bytes=X-Y` / `bytes=X-` / `bytes=-N` 三种形态，`len` 是资源总字节数。
/// **故意不支持** `bytes=A-B,C-D` 多段写法——命中时归进 `Ignore`（含义见上面 `RangeOutcome`
/// 文档），不是 bug，是设计稿里评估过没走的那条路（见文件头注释）。
pub(crate) fn parse_range(value: &str, len: u64) -> RangeOutcome {
    let Some(spec) = value.strip_prefix("bytes=") else {
        return RangeOutcome::Ignore;
    };
    // 逗号说明是多段 range——不支持，直接退化。
    if spec.contains(',') {
        return RangeOutcome::Ignore;
    }
    let spec = spec.trim();
    let Some((raw_start, raw_end)) = spec.split_once('-') else {
        return RangeOutcome::Ignore;
    };

    if raw_start.is_empty() {
        // 后缀形式 `bytes=-N`：最后 N 个字节。
        let Ok(suffix_len) = raw_end.parse::<u64>() else {
            return RangeOutcome::Ignore;
        };
        if suffix_len == 0 || len == 0 {
            return RangeOutcome::Unsatisfiable;
        }
        let start = len.saturating_sub(suffix_len);
        return RangeOutcome::Satisfiable(SingleRange { start, end: len - 1 });
    }

    let Ok(start) = raw_start.parse::<u64>() else {
        return RangeOutcome::Ignore;
    };
    if start >= len {
        return RangeOutcome::Unsatisfiable;
    }
    let end = if raw_end.is_empty() {
        len - 1
    } else {
        match raw_end.parse::<u64>() {
            Ok(e) => e.min(len - 1),
            Err(_) => return RangeOutcome::Ignore,
        }
    };
    if end < start {
        return RangeOutcome::Ignore;
    }
    RangeOutcome::Satisfiable(SingleRange { start, end })
}

pub(crate) async fn get_artifact(
    Path((job_id, index)): Path<(String, usize)>,
    JobSecretHeader(secret): JobSecretHeader,
    RangeHeader(range): RangeHeader,
    ArtifactEncodingHeaders(encoding_req): ArtifactEncodingHeaders,
    State(state): State<Arc<AppState>>,
) -> Result<Response, ServiceError> {
    // load 清单 + 鉴权 + 定位 item + 打开文件下沉到 JobDataService；这里只拿到文件流和元数据，
    // Range 语义（RFC 7233）、编码协商响应头组装是 HTTP 适配职责。
    let artifact = state.services.jobs.open_artifact(&job_id, secret.as_deref(), index).await?;

    // 带 Range 头（例如 .apk 差量 Range 拉取）或老客户端未声明编码协商时，
    // 严格保持原样响应，不附加任何编码头、逐字节兼容既有行为。
    if range.is_some() || encoding_req.accept_encoding.is_none() {
        return serve_bytes(artifact.file, artifact.name, artifact.size, range.as_deref(), None).await;
    }

    let encoded = state
        .services
        .jobs
        .prepare_encoded_artifact(artifact, &encoding_req)
        .await?;
    Ok(respond_encoded_artifact(encoded))
}

/// 组装编码协商后的整文件 200 响应：精确 `Content-Length` + `X-Forge-Artifact-Encoding` + 可选降级头。
fn respond_encoded_artifact(encoded: EncodedArtifact) -> Response {
    let body = Body::from_stream(ReaderStream::new(encoded.file));
    let mut response = Response::new(body);
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
    if encoded.encoding == ArtifactEncoding::Identity {
        headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    }
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(encoded.wire_size));
    headers.insert(
        HeaderName::from_static(HEADER_ARTIFACT_ENCODING),
        HeaderValue::from_static(encoded.encoding.as_str()),
    );
    if let Some(reason) = encoded.fallback_reason {
        headers.insert(
            HeaderName::from_static(HEADER_DELTA_FALLBACK),
            HeaderValue::from_static(reason),
        );
    }
    put_common_headers(headers, &encoded.name, None);
    response
}

/// native 目录产物的**单叶子下载**：`GET /v1/jobs/:id/executions/:executionId/artifact-leaf?path=<relativePath>`
///
/// 【为什么必须有它，而不是复用 `artifacts/:index`】`.app` 是目录，§8.1.2 定的传输形态是
/// "typed manifest 目录同步"（保留 symlink/权限位/目录结构，不打包成 zip），那要求 client 能
/// 按 `relativePath` 逐个叶子取字节；而 index 只对 docker 路的 `{job_id}.artifacts.json` 有意义
/// （native 从来不写那份清单），拿它寻址 native 产物只会 404。
///
/// 【鉴权/真相来源跟产物下载同一个模型】同样服务"job 早已终态、事后来拉"，同样用一次性
/// `X-Forge-Job-Secret`（`createNativeBuild` 的返回值），不问 manager。区别只在于真相文件按
/// `jobId + executionId` 双键存——同一 job 重试的多条 execution 各有各的清单，不会串。
///
/// 【路径不可信这件事怎么处理的】`path` 查询参数**从不**被拼进文件系统路径：它是查表键，
/// 命中后打开的是 runner 自己在收集阶段落盘的那个绝对路径。所以 `../../` 唯一可能的结果是
/// "表里没有"。业务语义（鉴权顺序、越界复验、尺寸一致性）全在
/// `services::jobs::open_native_leaf`，这里只做 wire 适配。
///
/// 【响应额外带一头】`X-Forge-Artifact-Sha256` = 清单声明的 `treeSha256`。它是给拉取方
/// 并排比对用的原始事实（拉取方自己算一个，两个一起打出来），**不是服务端算出来的校验**——
/// 服务端在这条路径上一次 hash 都不算（见 `docs/verification/14`：每个 Range 请求整读产物算
/// sha256 正是那次 262 倍劣化的根因）。
pub(crate) async fn get_native_artifact_leaf(
    Path((job_id, execution_id)): Path<(String, String)>,
    Query(params): Query<std::collections::HashMap<String, String>>,
    JobSecretHeader(secret): JobSecretHeader,
    RangeHeader(range): RangeHeader,
    State(state): State<Arc<AppState>>,
) -> Result<Response, ServiceError> {
    let Some(relative_path) = params.get("path") else {
        return Err(ServiceError::new(StatusCode::BAD_REQUEST, "ARTIFACT_LEAF_PATH_MISSING", "缺少 `path` 查询参数（值取 manifest 条目的 relativePath 原样）"));
    };

    let content = state.services.jobs.open_native_leaf(&job_id, &execution_id, secret.as_deref(), relative_path).await?;
    let NativeArtifactContent { file, name, size, sha256 } = content;
    serve_bytes(file, name, size, range.as_deref(), sha256.as_deref()).await
}

/// 把"已打开的文件 + 声明尺寸 + 请求带来的 Range 头"组装成 `200`/`206`/`416` 响应。
///
/// 产物下载与 native 叶子下载**共用这一个函数**：两处各写一遍 RFC 7233 的分支，迟早有一处
/// 被单独改错（同一个动作有 N 个调用点时，形态必须一致——见 `CLAUDE.md`/`docs/testing/09` §67
/// 记的那类"三处出自同一个提交却三种写法"的事故）。
///
/// `artifact_sha256` 是清单声明的内容 hash，Some 时随 `X-Forge-Artifact-Sha256` 回带；docker
/// 路没有可回带的声明值，传 None，响应与引入该参数之前完全一致。
async fn serve_bytes(mut file: tokio::fs::File, name: String, size: u64, raw_range: Option<&str>, artifact_sha256: Option<&str>) -> Result<Response, ServiceError> {
    // #57：带了 Range 头才走那条分支，语义/状态码全按 RFC 7233；解析细节见 `parse_range`
    // 文档注释（`Ignore` 覆盖"没带头"和"带了但我们不支持这种写法"两种，都退化成下面的
    // 全量 `200` 路径，不额外分叉）。
    let range_outcome = match raw_range {
        Some(value) => parse_range(value, size),
        None => RangeOutcome::Ignore,
    };

    if let RangeOutcome::Unsatisfiable = range_outcome {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
        let headers = response.headers_mut();
        headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        headers.insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes */{}", size)).unwrap_or_else(|_| HeaderValue::from_static("bytes */0")),
        );
        return Ok(response);
    }

    if let RangeOutcome::Satisfiable(SingleRange { start, end }) = range_outcome {
        let len = end - start + 1;
        if let Err(err) = file.seek(std::io::SeekFrom::Start(start)).await {
            return Err(ServiceError::io(anyhow::Error::new(err).context("定位产物文件读取位置失败")));
        }
        let body = Body::from_stream(ReaderStream::new(file.take(len)));

        let mut response = Response::new(body);
        *response.status_mut() = StatusCode::PARTIAL_CONTENT;
        let headers = response.headers_mut();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
        headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
        headers.insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes {start}-{end}/{}", size)).unwrap_or_else(|_| HeaderValue::from_static("bytes */0")),
        );
        put_common_headers(headers, &name, artifact_sha256);
        return Ok(response);
    }

    // 流式返回，不整读进内存——docs/runner/02 原话点名 `tokio_util::ReaderStream`，
    // 211MB 的 APK 不该在这一步整个进内存（`full`/`changeset` 请求体受 `max_sync_bytes`
    // 约束才敢整读，这里没有类似上限，必须流式）。
    let body = Body::from_stream(ReaderStream::new(file));

    let mut response = Response::new(body);
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    put_common_headers(headers, &name, artifact_sha256);
    Ok(response)
}

/// 两条下载路径共用的响应头：下载建议名 + （有的话）清单声明 hash。
fn put_common_headers(headers: &mut axum::http::HeaderMap, name: &str, artifact_sha256: Option<&str>) {
    let disposition = format!("attachment; filename=\"{}\"", name);
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&disposition).unwrap_or_else(|_| HeaderValue::from_static("attachment")),
    );
    if let Some(sha) = artifact_sha256 {
        // 64 位小写 hex 之外的一切值都不发出去：这个头是给人和客户端做**并排比对**的原始事实，
        // 掺进一个畸形值比不带头更糟（对方会拿它去比，然后得出"对不上"的错误结论）。
        let looks_like_sha = sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if looks_like_sha {
            headers.insert("x-forge-artifact-sha256", HeaderValue::from_str(sha).unwrap_or_else(|_| HeaderValue::from_static("0")));
        }
    }
}

/// `GET /v1/jobs/:id/sync-files`（#52，用户直接提的需求："我希望可以显示每次 job 都修改了
/// 哪些文件……现在没有文件改动的显示，我不知道每个 job 是什么情况"）。
///
/// 【鉴权/真相来源跟产物下载同一个模型，不是巧合】同样服务"job 早已终态、事后来查"这个
/// 场景（详情页随时可能被打开，不能假设 job 还在 `ActiveJobs` 里），同样用一次性
/// `X-Forge-Job-Secret` 而不是设备身份——真相来自 `reserve` 那一刻冻结的
/// `exec::sync_snapshot::JobSyncSnapshot`（见该模块文件头），不是这个 handler 自己现算。
///
/// 错误码只有两个，跟产物下载对齐同一种"先鉴权、后细分"的顺序：清单不存在（这个 job 从没
/// 走到 `reserve` 那一步，或者 job_id 压根不存在）统一报 `SYNC_FILES_GONE`——不知道
/// job_secret 的人问不到任何更细的信息；`401 BAD_JOB_SECRET` 才是真正的鉴权失败。
pub(crate) async fn get_sync_files(
    Path(job_id): Path<String>,
    JobSecretHeader(secret): JobSecretHeader,
    State(state): State<Arc<AppState>>,
) -> Result<Json<SyncFilesResponse>, ServiceError> {
    // load + 鉴权下沉到 JobDataService；这里拿到落盘形态快照，做 wire 转换（SyncSummaryWire）。
    let snapshot = state.services.jobs.sync_files(&job_id, secret.as_deref()).await?;

    Ok(Json(SyncFilesResponse {
        unchanged_since_last_build: snapshot.unchanged_since_last_build,
        steps: snapshot.steps.into_iter().map(SyncSummaryWire::from).collect(),
        steps_truncated: snapshot.steps_truncated,
    }))
}

/// #52：这个端点不在 zod/typify 治理的核心协议范围内（跟 `logs.rs`/产物下载一样，是
/// "job 运行时事后自查"这一类运维向端点，不是 job 生命周期主协议的一部分），所以这里直接
/// 手写响应形状，不走 forge-proto 生成——但字段命名仍然刻意跟主协议的 wire 惯例保持一致
/// （camelCase），不因为"不受协议治理"就摆脱这个约定，前端消费的心智模型应该是统一的。
/// **故意不直接把 `exec::sync_snapshot::JobSyncSnapshot` 序列化出去**：那个类型带
/// `job_secret`（调用方自己已经知道这个值，没必要在响应体里回显一遍，多一个没有读者的字段
/// 只会增加"以后会不会被误当成可信来源"的隐患）。
///
/// `steps` 是**有序数组**，不是单个对象——同一次构建可能累积多个同步步骤（比如
/// git-base 对齐 + 紧接着一次 changeset 推未提交差异），每一步的参照系不同，不能合并成
/// 一个扁平列表，见 `sync::workspace_meta::WorkspaceMeta::pending_sync_steps` 文档注释。
/// 前端按顺序分段展示；`steps` 为空数组时配合 `unchanged_since_last_build` 判断是"确实
/// 没有新同步"还是"workspace 从没同步过"。
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SyncFilesResponse {
    pub unchanged_since_last_build: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<SyncSummaryWire>,
    /// #64：这次构建累积期间 `pending_sync_steps` 是否越过步数上限、丢过最老的几步——
    /// 见 `exec::sync_snapshot::JobSyncSnapshot::steps_truncated` 文档注释。跟
    /// `SyncSummaryWire::truncated`（单步内部文件列表被截断）是两个独立维度，前端要分开
    /// 展示两种提示，不能合并成一个笼统的"数据不全"。
    pub steps_truncated: bool,
}

/// `SyncSummary`（`sync::workspace_meta` 里定义的**落盘**形态）到这个端点 wire 形态的
/// 显式转换——跟 `sync::get_manifest` 对 `Manifest` 做的"on-disk 形态 → wire 形态"转换
/// 同一个理由：两种形态没必要绑死成同一个类型，即使目前字段集合恰好一样。
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SyncSummaryWire {
    pub mode: &'static str,
    pub manifest_version: u64,
    pub total_files: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub added: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub modified: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub deletes: Vec<String>,
    pub truncated: bool,
}

impl From<SyncSummary> for SyncSummaryWire {
    fn from(s: SyncSummary) -> Self {
        let mode = match s.mode {
            SyncMode::Changeset => "changeset",
            SyncMode::Full => "full",
            SyncMode::GitBase => "git_base",
        };
        SyncSummaryWire {
            mode,
            manifest_version: s.manifest_version,
            total_files: s.total_files,
            added: s.added,
            modified: s.modified,
            deletes: s.deletes,
            truncated: s.truncated,
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::routing::get;
    use tokio::io::AsyncWriteExt;

    use crate::exec::artifact_manifest::{ArtifactManifest, ArtifactManifestItem};
    use crate::exec::new_active_jobs;
    use crate::gitbase::GitRepoStore;
    use crate::mgr::ManagerClient;
    use crate::sync::WorkspaceStore;

    use super::super::ProjectAuth;
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("forge-runner-test-jobs-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    async fn test_state(log_dir: PathBuf, workspace_root: PathBuf) -> Arc<AppState> {
        let mgr = Arc::new(ManagerClient::new("http://127.0.0.1:1".to_string()));
        let runner_token = Arc::new("test-runner-token".to_string());
        Arc::new(AppState {
            runner_id: "run_jobstest0000000".to_string(),
            epoch: 1,
            max_concurrent: 1,
            active_jobs: new_active_jobs(),
            workspace_root: workspace_root.clone(),
            manager_reachable: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            project_auth: ProjectAuth::new(mgr.clone(), runner_token.clone()),
            services: Arc::new(crate::services::Services::new(Arc::new(crate::services::ServiceContext {
                runner_id: "run_jobstest0000000".to_string(),
                workspace_store: Arc::new(WorkspaceStore::new(workspace_root.clone())),
                git_repos: Arc::new(GitRepoStore::new(workspace_root.clone())),
                mgr,
                runner_token,
                log_dir,
                log_broadcast: Arc::new(crate::exec::logs::LogBroadcastRegistry::new()),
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
        let app = Router::new().route("/v1/jobs/{id}/artifacts/{index}", get(get_artifact)).with_state(state);
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        format!("http://{addr}")
    }

    /// 端到端主路径：清单存在、密钥对得上、index 有效、文件在磁盘上——应该 200 拿到完整
    /// 字节，且带上正确的 `Content-Length`/`Content-Disposition`。
    #[tokio::test]
    async fn downloads_artifact_bytes_with_correct_headers_when_secret_matches() {
        let log_dir = temp_dir("success-logs");
        let ws = temp_dir("success-ws");
        tokio::fs::create_dir_all(ws.join("out")).await.unwrap();
        let mut f = tokio::fs::File::create(ws.join("out/app-debug.apk")).await.unwrap();
        f.write_all(b"fake-apk-bytes").await.unwrap();

        crate::exec::artifact_manifest::persist(
            &log_dir,
            "job_test1",
            &ArtifactManifest {
                job_secret: "js_correct".to_string(),
                project_id: "prj_http_test".to_string(),
                workspace: ws.to_string_lossy().to_string(),
                artifacts: vec![ArtifactManifestItem { name: "app-debug.apk".to_string(), relative_path: "out/app-debug.apk".to_string(), size: 14, sha256: None }],
            },
        )
        .await
        .unwrap();

        let state = test_state(log_dir.clone(), ws.clone()).await;
        let base = spawn_server(state).await;
        let client = reqwest::Client::new();

        let resp = client.get(format!("{base}/v1/jobs/job_test1/artifacts/0")).header("X-Forge-Job-Secret", "js_correct").send().await.unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers().get("content-length").unwrap(), "14");
        assert!(resp.headers().get("content-disposition").unwrap().to_str().unwrap().contains("app-debug.apk"));
        let body = resp.bytes().await.unwrap();
        assert_eq!(body.as_ref(), b"fake-apk-bytes");

        let _ = std::fs::remove_dir_all(&log_dir);
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn rejects_mismatched_job_secret_with_401() {
        let log_dir = temp_dir("bad-secret-logs");
        let ws = temp_dir("bad-secret-ws");
        crate::exec::artifact_manifest::persist(
            &log_dir,
            "job_test1",
            &ArtifactManifest {
                job_secret: "js_correct".to_string(),
                project_id: "prj_http_test".to_string(),
                workspace: ws.to_string_lossy().to_string(),
                artifacts: vec![ArtifactManifestItem { name: "a.apk".to_string(), relative_path: "a.apk".to_string(), size: 1, sha256: None }],
            },
        )
        .await
        .unwrap();

        let state = test_state(log_dir.clone(), ws.clone()).await;
        let base = spawn_server(state).await;
        let client = reqwest::Client::new();

        let resp = client.get(format!("{base}/v1/jobs/job_test1/artifacts/0")).header("X-Forge-Job-Secret", "js_wrong").send().await.unwrap();
        assert_eq!(resp.status(), 401);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body.get("code").and_then(|v| v.as_str()), Some("BAD_JOB_SECRET"));

        // 完全不带头，应该走同一条拒绝路径，不是 panic 或另一种状态码。
        let resp_no_header = client.get(format!("{base}/v1/jobs/job_test1/artifacts/0")).send().await.unwrap();
        assert_eq!(resp_no_header.status(), 401);

        let _ = std::fs::remove_dir_all(&log_dir);
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn returns_404_artifact_gone_when_manifest_is_missing_or_index_out_of_range() {
        let log_dir = temp_dir("gone-logs");
        let ws = temp_dir("gone-ws");
        let state = test_state(log_dir.clone(), ws.clone()).await;
        let base = spawn_server(state.clone()).await;
        let client = reqwest::Client::new();

        // 清单从未 persist 过——job_id 完全陌生。
        let resp = client.get(format!("{base}/v1/jobs/job_never_built/artifacts/0")).header("X-Forge-Job-Secret", "whatever").send().await.unwrap();
        assert_eq!(resp.status(), 404);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body.get("code").and_then(|v| v.as_str()), Some("ARTIFACT_GONE"));

        // 清单存在，但只有 1 个产物，请求 index=5——同样是 ARTIFACT_GONE，不是别的码。
        crate::exec::artifact_manifest::persist(
            &log_dir,
            "job_test2",
            &ArtifactManifest {
                job_secret: "js_correct".to_string(),
                project_id: "prj_http_test".to_string(),
                workspace: ws.to_string_lossy().to_string(),
                artifacts: vec![ArtifactManifestItem { name: "a.apk".to_string(), relative_path: "a.apk".to_string(), size: 1, sha256: None }],
            },
        )
        .await
        .unwrap();
        let resp_oob = client.get(format!("{base}/v1/jobs/job_test2/artifacts/5")).header("X-Forge-Job-Secret", "js_correct").send().await.unwrap();
        assert_eq!(resp_oob.status(), 404);
        let body_oob: serde_json::Value = resp_oob.json().await.unwrap();
        assert_eq!(body_oob.get("code").and_then(|v| v.as_str()), Some("ARTIFACT_GONE"));

        let _ = std::fs::remove_dir_all(&log_dir);
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// 鉴权必须先于"index 越不越界"判断——一个带错密钥的请求即使猜中了合法 index，也应该
    /// 拿到 401，不能靠"是 401 还是 404"这种响应差异反推出该 job 到底有几个产物。
    #[tokio::test]
    async fn auth_check_happens_before_index_bounds_check() {
        let log_dir = temp_dir("auth-order-logs");
        let ws = temp_dir("auth-order-ws");
        crate::exec::artifact_manifest::persist(
            &log_dir,
            "job_test3",
            &ArtifactManifest {
                job_secret: "js_correct".to_string(),
                project_id: "prj_http_test".to_string(),
                workspace: ws.to_string_lossy().to_string(),
                artifacts: vec![ArtifactManifestItem { name: "a.apk".to_string(), relative_path: "a.apk".to_string(), size: 1, sha256: None }],
            },
        )
        .await
        .unwrap();

        let state = test_state(log_dir.clone(), ws.clone()).await;
        let base = spawn_server(state).await;
        let client = reqwest::Client::new();

        // index=999 越界，但密钥也是错的——应该报鉴权失败（401），不是越界（404）。
        let resp = client.get(format!("{base}/v1/jobs/job_test3/artifacts/999")).header("X-Forge-Job-Secret", "js_wrong").send().await.unwrap();
        assert_eq!(resp.status(), 401, "鉴权应该先于 index 校验，不能靠状态码差异反推出该 job 有几个产物");

        let _ = std::fs::remove_dir_all(&log_dir);
        let _ = std::fs::remove_dir_all(&ws);
    }

    // ── #57：`parse_range` 纯函数单元测试 ─────────────────────────────────

    #[test]
    fn parse_range_handles_closed_open_and_suffix_forms() {
        // bytes=X-Y：闭区间。
        assert_eq!(parse_range("bytes=0-9", 100), outcome_range(0, 9));
        // bytes=X-：开放式结尾，clamp 到 len-1。
        assert_eq!(parse_range("bytes=90-", 100), outcome_range(90, 99));
        // bytes=-N：最后 N 个字节。
        assert_eq!(parse_range("bytes=-10", 100), outcome_range(90, 99));
        // 请求的结尾超过文件大小——按 RFC 7233 clamp 到 len-1，不是不满足。
        assert_eq!(parse_range("bytes=0-999", 100), outcome_range(0, 99));
    }

    #[test]
    fn parse_range_reports_unsatisfiable_when_start_beyond_len() {
        assert!(matches!(parse_range("bytes=100-200", 100), RangeOutcome::Unsatisfiable));
        assert!(matches!(parse_range("bytes=-0", 100), RangeOutcome::Unsatisfiable));
        assert!(matches!(parse_range("bytes=0-9", 0), RangeOutcome::Unsatisfiable));
    }

    #[test]
    fn parse_range_ignores_multi_range_and_malformed_input() {
        // 多段 range——故意不支持，退化成"忽略"，不是不满足也不是报错。
        assert!(matches!(parse_range("bytes=0-9,20-29", 100), RangeOutcome::Ignore));
        // 没有 `bytes=` 前缀 / 不是 `-` 分隔 / 数字解析失败——统统退化成忽略。
        assert!(matches!(parse_range("items=0-9", 100), RangeOutcome::Ignore));
        assert!(matches!(parse_range("bytes=abc-9", 100), RangeOutcome::Ignore));
        assert!(matches!(parse_range("bytes=9-3", 100), RangeOutcome::Ignore), "end < start 是畸形请求，不是合法的空区间");
    }

    /// 测试断言用的小助手——把 `Satisfiable(SingleRange{..})` 包一层，方便直接
    /// `assert_eq!` 整个 `RangeOutcome`（比逐字段拆开断言更不容易漏检查某个字段）。
    fn outcome_range(start: u64, end: u64) -> RangeOutcome {
        RangeOutcome::Satisfiable(SingleRange { start, end })
    }

    // ── #57：端到端 Range 请求 ─────────────────────────────────────────

    async fn persist_and_write(log_dir: &std::path::Path, ws: &std::path::Path, job_id: &str, content: &[u8]) {
        tokio::fs::create_dir_all(ws).await.unwrap();
        let mut f = tokio::fs::File::create(ws.join("app.apk")).await.unwrap();
        f.write_all(content).await.unwrap();
        crate::exec::artifact_manifest::persist(
            log_dir,
            job_id,
            &ArtifactManifest {
                job_secret: "js_correct".to_string(),
                project_id: "prj_http_test".to_string(),
                workspace: ws.to_string_lossy().to_string(),
                artifacts: vec![ArtifactManifestItem { name: "app.apk".to_string(), relative_path: "app.apk".to_string(), size: content.len() as u64, sha256: None }],
            },
        )
        .await
        .unwrap();
    }

    /// 主路径：带一个合法的 `Range: bytes=X-Y`，应该拿到 `206` + 精确的字节切片 +
    /// 正确的 `Content-Range`/`Content-Length`/`Accept-Ranges`——这是 #57 差量拉取
    /// 后续读中央目录/取变更条目时实际会依赖的响应形状，不能只测状态码。
    #[tokio::test]
    async fn range_request_returns_206_with_exact_slice_and_headers() {
        let log_dir = temp_dir("range-206-logs");
        let ws = temp_dir("range-206-ws");
        let content = b"0123456789ABCDEFGHIJ"; // 20 字节，好手算切片
        persist_and_write(&log_dir, &ws, "job_range1", content).await;

        let state = test_state(log_dir.clone(), ws.clone()).await;
        let base = spawn_server(state).await;
        let client = reqwest::Client::new();

        let resp = client
            .get(format!("{base}/v1/jobs/job_range1/artifacts/0"))
            .header("X-Forge-Job-Secret", "js_correct")
            .header("Range", "bytes=5-9")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 206);
        assert_eq!(resp.headers().get("content-range").unwrap(), "bytes 5-9/20");
        assert_eq!(resp.headers().get("content-length").unwrap(), "5");
        assert_eq!(resp.headers().get("accept-ranges").unwrap(), "bytes");
        let body = resp.bytes().await.unwrap();
        assert_eq!(body.as_ref(), &content[5..10], "206 的 body 必须精确等于请求的那段字节，不多不少");

        let _ = std::fs::remove_dir_all(&log_dir);
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// 越界 range（`start` 超过文件大小）应该 `416`，带 `Content-Range: bytes */总大小`，
    /// 不应该当成"没带 Range"退化成 200 整份返回——那会让调用方以为自己拿到了完整数据。
    #[tokio::test]
    async fn range_request_beyond_file_size_returns_416() {
        let log_dir = temp_dir("range-416-logs");
        let ws = temp_dir("range-416-ws");
        persist_and_write(&log_dir, &ws, "job_range2", b"short").await;

        let state = test_state(log_dir.clone(), ws.clone()).await;
        let base = spawn_server(state).await;
        let client = reqwest::Client::new();

        let resp = client
            .get(format!("{base}/v1/jobs/job_range2/artifacts/0"))
            .header("X-Forge-Job-Secret", "js_correct")
            .header("Range", "bytes=1000-2000")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 416);
        assert_eq!(resp.headers().get("content-range").unwrap(), "bytes */5");

        let _ = std::fs::remove_dir_all(&log_dir);
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// 多段 range（我们故意不支持的形态）应该平滑退化成 `200` 整份返回，不是报错——
    /// 调用方带了一个我们看不懂的 Range 写法，最安全的行为是当作没带处理，不是拒绝服务。
    #[tokio::test]
    async fn multi_range_request_falls_back_to_full_200_response() {
        let log_dir = temp_dir("range-multi-logs");
        let ws = temp_dir("range-multi-ws");
        let content = b"0123456789";
        persist_and_write(&log_dir, &ws, "job_range3", content).await;

        let state = test_state(log_dir.clone(), ws.clone()).await;
        let base = spawn_server(state).await;
        let client = reqwest::Client::new();

        let resp = client
            .get(format!("{base}/v1/jobs/job_range3/artifacts/0"))
            .header("X-Forge-Job-Secret", "js_correct")
            .header("Range", "bytes=0-1,3-4")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "不支持的多段 range 应该退化成整份返回，不是报错");
        let body = resp.bytes().await.unwrap();
        assert_eq!(body.as_ref(), content);

        let _ = std::fs::remove_dir_all(&log_dir);
        let _ = std::fs::remove_dir_all(&ws);
    }

    // ── native 目录产物叶子下载（`/v1/jobs/:id/executions/:executionId/artifact-leaf`）────
    //
    // 🔴 这一组测试一律打 **`build_router` 的真实路由表**，不手拼一份等价 Router：手拼的话，
    // 就算我忘了在 `api/mod.rs` 注册这条路由，测试照样全绿——"实现对了但没接线"是这类测试
    // 结构性看不见的缺口（`docs/testing/09` §66 记的就是它）。
    //
    // 产物树也是**真走一遍 `exec::native_artifact::collect_manifest`** 造出来的，不是手搓
    // JSON：那样才能抓到"收集阶段写的字段名"与"落盘清单读的字段名"对不上这类错误。

    use crate::exec::native_artifact::collect_manifest;
    use crate::exec::native_artifact_store::{self, NativeLeafStore};

    /// 测试侧自己算一遍 sha256，用来证明"发出去的字节已经不是清单那个了"。
    fn sha_hex(bytes: &[u8]) -> String {
        use sha2::Digest as _;
        let mut hasher = sha2::Sha256::new();
        hasher.update(bytes);
        hasher.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }

    const FACTS: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    /// 在 `<ws>/jobs/<job>/<exe>/` 下建一棵真实产物树，走完"收集 → 落盘清单"两步，
    /// 返回收集到的条目（供断言 relativePath 用）。
    ///
    /// 树形：
    /// ```text
    /// Payload.app/binary            Mach-O arm64，内容就是 LEAF_BYTES
    /// Payload.app/Info.plist        普通文件
    /// Payload.app/Frameworks/Lib   第二层目录里的叶子
    /// nested/deep/x.txt             两层深的叶子
    /// link.plist -> Payload.app/Info.plist   scope 内的相对 symlink
    /// ```
    ///
    /// 刻意是**字节数组字面量**而不是"运行时拼出来再断言等于它自己"：前 8 个字节就是
    /// Mach-O 64 位 magic(`0xfeedfacf` 的小端字节序) + cputype(`0x0100000c` = arm64)，
    /// architecture 探测吃的是这两段，写成字面量才能一眼看出这个样例真的在测 arm64 探测。
    const LEAF_BYTES: &[u8] = &[0xcf, 0xfa, 0xed, 0xfe, 0x0c, 0x00, 0x00, 0x01, b'-', b'r', b'e', b's', b't', b'-', b'o', b'f', b'-', b'l', b'e', b'a', b'f'];

    async fn stage_native_artifacts(log_dir: &std::path::Path, ws: &std::path::Path, job_id: &str, execution_id: &str, secret: &str) -> Vec<serde_json::Value> {
        let staging_root = ws.join("jobs");
        let scope = staging_root.join(job_id).join(execution_id);
        let app = scope.join("Payload.app");
        tokio::fs::create_dir_all(app.join("Frameworks")).await.unwrap();
        tokio::fs::create_dir_all(scope.join("nested/deep")).await.unwrap();
        tokio::fs::write(app.join("binary"), LEAF_BYTES).await.unwrap();
        tokio::fs::write(app.join("Info.plist"), b"<plist/>").await.unwrap();
        tokio::fs::write(app.join("Frameworks").join("Lib"), b"framework-bytes").await.unwrap();
        tokio::fs::write(scope.join("nested/deep/x.txt"), b"deep").await.unwrap();
        std::os::unix::fs::symlink("Payload.app/Info.plist", scope.join("link.plist")).unwrap();

        let collected = collect_manifest(&staging_root.to_string_lossy(), job_id, execution_id, FACTS, None).expect("collect_manifest 失败");
        let store = NativeLeafStore::from_entries(secret, job_id, execution_id, &collected.scope, &collected.entries).expect("from_entries 失败");
        native_artifact_store::persist(log_dir, &store).await.expect("persist 失败");
        collected.entries
    }

    /// 走真实路由表的临时 server。
    async fn spawn_real_router(state: Arc<AppState>) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let app = super::super::build_router(state);
        tokio::spawn(async move { axum::serve(listener, app).await.ok(); });
        format!("http://{addr}")
    }

    fn leaf_url(base: &str, job_id: &str, execution_id: &str) -> String {
        format!("{base}/v1/jobs/{job_id}/executions/{execution_id}/artifact-leaf")
    }

    /// 主路径：目录内部第二层的叶子能按 relativePath 取到，字节精确，且带清单声明 hash。
    #[tokio::test]
    async fn downloads_nested_leaf_with_declared_sha256() {
        let log_dir = temp_dir("leaf-logs");
        let ws = temp_dir("leaf-ws");
        let entries = stage_native_artifacts(&log_dir, &ws, "job_leaf1", "exe_leaf1", "js_leaf").await;

        let state = test_state(log_dir.clone(), ws.clone()).await;
        let base = spawn_real_router(state).await;
        let client = reqwest::Client::new();

        let resp = client
            .get(leaf_url(&base, "job_leaf1", "exe_leaf1"))
            .query(&[("path", "Payload.app/binary")])
            .header("X-Forge-Job-Secret", "js_leaf")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        // 头要在读 body 之前取——`resp.bytes()` 会 consume 掉 Response。
        let content_length = resp.headers().get("content-length").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
        let accept_ranges = resp.headers().get("accept-ranges").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
        let disposition = resp.headers().get("content-disposition").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
        let declared_sha_header = resp.headers().get("x-forge-artifact-sha256").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
        let body = resp.bytes().await.unwrap();

        assert_eq!(body.as_ref(), LEAF_BYTES);
        assert_eq!(content_length, format!("{}", LEAF_BYTES.len()));
        assert_eq!(accept_ranges, "bytes");
        assert!(disposition.contains("binary"), "Content-Disposition 应该带文件名：{disposition}");

        // 声明 hash 必须与清单里那条 entry 的 treeSha256 逐字相同（这是给拉取方并排比对的原始事实）。
        let entry = entries.iter().find(|e| e["relativePath"] == "Payload.app/binary").expect("清单里没有 Payload.app/binary");
        assert_eq!(entry["architectures"], serde_json::json!(["arm64"]), "样例必须是 Mach-O arm64，否则下面这条 header 断言测不到东西");
        let declared = entry["treeSha256"].as_str().unwrap();
        assert_eq!(declared_sha_header, declared, "响应头的声明 hash 必须与清单里那条 entry 逐字相同");

        let _ = std::fs::remove_dir_all(&log_dir);
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// Range 在叶子端点同样成立——`.ipa` 的 ZIP 中央目录差量就靠它，不能只测全量。
    #[tokio::test]
    async fn leaf_range_request_returns_206_with_exact_slice() {
        let log_dir = temp_dir("leaf-range-logs");
        let ws = temp_dir("leaf-range-ws");
        stage_native_artifacts(&log_dir, &ws, "job_leaf2", "exe_leaf2", "js_leaf").await;

        let state = test_state(log_dir.clone(), ws.clone()).await;
        let base = spawn_real_router(state).await;
        let client = reqwest::Client::new();

        let resp = client
            .get(leaf_url(&base, "job_leaf2", "exe_leaf2"))
            .query(&[("path", "Payload.app/binary")])
            .header("X-Forge-Job-Secret", "js_leaf")
            .header("Range", "bytes=9-12")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 206);
        assert_eq!(resp.headers().get("content-range").unwrap(), format!("bytes 9-12/{}", LEAF_BYTES.len()).as_str());
        let body = resp.bytes().await.unwrap();
        assert_eq!(body.as_ref(), &LEAF_BYTES[9..13]);

        let _ = std::fs::remove_dir_all(&log_dir);
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// 敌意用例（越界）：`../` 形态的 path 必须被拒，而且**不能**因此把 scope 外的文件发出去。
    /// 断言里刻意把真实敏感文件放在 scope 旁边，"能读到它"才是这个测试要防的失败。
    #[tokio::test]
    async fn rejects_path_traversal_in_leaf_query() {
        let log_dir = temp_dir("leaf-traversal-logs");
        let ws = temp_dir("leaf-traversal-ws");
        let staging_root = ws.join("jobs");
        stage_native_artifacts(&log_dir, &ws, "job_leaf3", "exe_leaf3", "js_leaf").await;
        // 同 staging_root 的"上一层"放一个真实可读文件：`../secret.txt` 若被拼进路径就能读到。
        tokio::fs::write(staging_root.join("secret.txt"), b"TOP-SECRET").await.unwrap();
        let outside = ws.join("outside.txt");
        tokio::fs::write(&outside, b"OUTSIDE-SECRET").await.unwrap();

        let state = test_state(log_dir.clone(), ws.clone()).await;
        let base = spawn_real_router(state).await;
        let client = reqwest::Client::new();

        for bad in [
            "../secret.txt",
            "Payload.app/../../secret.txt",
            "../../../etc/passwd",
            "/etc/passwd",
            "Payload.app",  // 目录不是叶子，但也绝不能被当文件读
            "",
            "./Payload.app/binary", // 语义上指向真产物，但清单键是原样精确匹配，不做归一
        ] {
            let resp = client
                .get(leaf_url(&base, "job_leaf3", "exe_leaf3"))
                .query(&[("path", bad)])
                .header("X-Forge-Job-Secret", "js_leaf")
                .send()
                .await
                .unwrap();
            let status = resp.status();
            let body = resp.bytes().await.unwrap();
            assert!(
                status == reqwest::StatusCode::NOT_FOUND || status == reqwest::StatusCode::BAD_REQUEST,
                "`{bad}` 应该被拒，实际 {status} body={}",
                String::from_utf8_lossy(&body)
            );
            assert!(!String::from_utf8_lossy(&body).contains("SECRET"), "`{bad}` 竟然把敏感内容发回来了：{}", String::from_utf8_lossy(&body));
        }

        // 反证：这个清单**确实**能正常给出合法叶子——否则上面的"全被拒"可能只是因为整条路都坏了。
        let ok = client
            .get(leaf_url(&base, "job_leaf3", "exe_leaf3"))
            .query(&[("path", "Payload.app/binary")])
            .header("X-Forge-Job-Secret", "js_leaf")
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status(), 200, "反证失败：合法叶子也拿不到，上面那组断言不构成任何证据");
        let _ = std::fs::remove_dir_all(&log_dir);
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// 鉴权必须**先于**路径合法性判断：带错 secret 的请求即使猜中了合法 relativePath，也只能拿
    /// 到 401，不能靠 401/404 的差异把某次构建的产物文件名列表枚举出来。
    #[tokio::test]
    async fn leaf_auth_check_happens_before_path_lookup() {
        let log_dir = temp_dir("leaf-auth-logs");
        let ws = temp_dir("leaf-auth-ws");
        stage_native_artifacts(&log_dir, &ws, "job_leaf4", "exe_leaf4", "js_leaf").await;

        let state = test_state(log_dir.clone(), ws.clone()).await;
        let base = spawn_real_router(state).await;
        let client = reqwest::Client::new();

        for (path, want) in [("Payload.app/binary", 401), ("nope/not/a/leaf", 401)] {
            let resp = client
                .get(leaf_url(&base, "job_leaf4", "exe_leaf4"))
                .query(&[("path", path)])
                .header("X-Forge-Job-Secret", "js_wrong")
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), want, "`{path}` 带错 secret 时必须 401，不能从状态码差异反推产物存在性");
            let body: serde_json::Value = resp.json().await.unwrap();
            assert_eq!(body.get("code").and_then(|v| v.as_str()), Some("BAD_JOB_SECRET"));
        }

        let _ = std::fs::remove_dir_all(&log_dir);
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// 敌意用例（重放上一次产物）：清单按 `jobId + executionId` 双键存，用旧 executionId 问
    /// 拿不到新 execution 的产物，反之亦然——两个方向都必须 404，不能"差不多就给你"。
    #[tokio::test]
    async fn leaf_store_is_bound_to_the_execution_that_produced_it() {
        let log_dir = temp_dir("leaf-replay-logs");
        let ws = temp_dir("leaf-replay-ws");
        // 同一个 job 的两次 execution，产物内容不同。
        stage_native_artifacts(&log_dir, &ws, "job_leaf5", "exe_first", "js_leaf").await;
        stage_native_artifacts(&log_dir, &ws, "job_leaf5", "exe_second", "js_leaf").await;
        // 另一个 job 自己的 execution——它的存在必须不能被 job_leaf5 的请求"就近"命中。
        stage_native_artifacts(&log_dir, &ws, "job_OTHER", "exe_other", "js_other").await;

        let state = test_state(log_dir.clone(), ws.clone()).await;
        let base = spawn_real_router(state).await;
        let client = reqwest::Client::new();

        // 拿 job_leaf5 的 secret 去问 job_OTHER 的清单 → 401（清单不同，secret 也不同）。
        let resp = client
            .get(leaf_url(&base, "job_OTHER", "exe_other"))
            .query(&[("path", "Payload.app/binary")])
            .header("X-Forge-Job-Secret", "js_leaf")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401, "跨 job 用错 secret 必须被拒");

        // executionId 不存在 → 404（不是"退回最近一条清单"）。
        for exe in ["exe_missing", "exe_first ", "EXE_FIRST"] {
            let resp = client
                .get(leaf_url(&base, "job_leaf5", exe))
                .query(&[("path", "Payload.app/binary")])
                .header("X-Forge-Job-Secret", "js_leaf")
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 404, "陌生 executionId `{exe}` 必须 404，不能命中别的 execution 的清单");
        }

        // 两条真实 execution 各自可寻址（证明"404 不是因为整条路坏了"）。
        for exe in ["exe_first", "exe_second"] {
            let resp = client
                .get(leaf_url(&base, "job_leaf5", exe))
                .query(&[("path", "Payload.app/binary")])
                .header("X-Forge-Job-Secret", "js_leaf")
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200, "本条 execution 自己的叶子应该能拿到（{exe}）");
        }
        let _ = std::fs::remove_dir_all(&log_dir);
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// 敌意用例（manifest 与磁盘不符）：清单声明的字节数与磁盘现状不一致 ⇒ 内容必然不符，
    /// 一律拒绝，不能"照样把现在的文件发出去"。
    #[tokio::test]
    async fn rejects_leaf_whose_on_disk_size_diverged_from_manifest() {
        let log_dir = temp_dir("leaf-diverged-logs");
        let ws = temp_dir("leaf-diverged-ws");
        stage_native_artifacts(&log_dir, &ws, "job_leaf6", "exe_leaf6", "js_leaf").await;
        let macho = ws.join("jobs").join("job_leaf6").join("exe_leaf6").join("Payload.app").join("binary");
        tokio::fs::write(&macho, b"shrunk").await.unwrap(); // 换成 6 字节，清单仍声明 31

        let state = test_state(log_dir.clone(), ws.clone()).await;
        let base = spawn_real_router(state).await;
        let client = reqwest::Client::new();

        let resp = client
            .get(leaf_url(&base, "job_leaf6", "exe_leaf6"))
            .query(&[("path", "Payload.app/binary")])
            .header("X-Forge-Job-Secret", "js_leaf")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 422, "尺寸与清单声明不符必须拒绝，不能把改动后的字节当产物发出");
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body.get("code").and_then(|v| v.as_str()), Some("HASH_MISMATCH"));
        // 消息要能自证：声明值与实际值都得打出来，只说"不一致"的话排障还要再问一次。
        let msg = body.get("error").and_then(|v| v.as_str()).unwrap_or("");
        assert!(msg.contains(&LEAF_BYTES.len().to_string()) && msg.contains("6"), "错误文案应带上两个原始数字：{msg}");

        let _ = std::fs::remove_dir_all(&log_dir);
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// 同尺寸的就地篡改，服务端**测不出来**——这是刻意的设计（不在下载路径上重算 hash），
    /// 所以这条测试锁的是"声明要发到响应头里"，让调用方有机会自己发现。
    #[tokio::test]
    async fn same_size_tamper_is_detectable_only_by_client_side_hash() {
        let log_dir = temp_dir("leaf-tamper-logs");
        let ws = temp_dir("leaf-tamper-ws");
        let entries = stage_native_artifacts(&log_dir, &ws, "job_leaf7", "exe_leaf7", "js_leaf").await;
        let macho = ws.join("jobs").join("job_leaf7").join("exe_leaf7").join("Payload.app").join("binary");
        let original = std::fs::read(&macho).unwrap();
        std::fs::write(&macho, original.iter().map(|b| b ^ 0xff).collect::<Vec<u8>>()).unwrap(); // 同长度、内容全变

        let state = test_state(log_dir.clone(), ws.clone()).await;
        let base = spawn_real_router(state).await;
        let client = reqwest::Client::new();
        let resp = client
            .get(leaf_url(&base, "job_leaf7", "exe_leaf7"))
            .query(&[("path", "Payload.app/binary")])
            .header("X-Forge-Job-Secret", "js_leaf")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "同尺寸篡改服务端不拒（拒它要整读产物，见 verification/14）");
        let header = resp.headers().get("x-forge-artifact-sha256").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
        let body = resp.bytes().await.unwrap();
        assert_ne!(body.as_ref(), original, "被篡改的内容确实发出去了——所以调用方必须自己算 hash");
        let entry = entries.iter().find(|e| e["relativePath"] == "Payload.app/binary").unwrap();
        assert_eq!(header, entry["treeSha256"].as_str().unwrap(), "响应头必须给出清单声明 hash，调用方才有可能当场发现");
        assert_ne!(sha_hex(&body), header, "样例必须真的被改过，否则上面那条比对不构成证据");

        let _ = std::fs::remove_dir_all(&log_dir);
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// 目录/symlink 没有可流式字节，要报成"它不是文件"，不是"产物不存在"——调用方手里有
    /// manifest，报错了方向会把它带去查一条根本不存在的路径（§㉞：说了但说错了比不说更糟）。
    #[tokio::test]
    async fn dir_and_symlink_entries_are_not_a_file_not_missing() {
        let log_dir = temp_dir("leaf-notafile-logs");
        let ws = temp_dir("leaf-notafile-ws");
        stage_native_artifacts(&log_dir, &ws, "job_leaf8", "exe_leaf8", "js_leaf").await;

        let state = test_state(log_dir.clone(), ws.clone()).await;
        let base = spawn_real_router(state).await;
        let client = reqwest::Client::new();

        for (path, kind) in [("Payload.app", "Dir"), ("link.plist", "Symlink")] {
            let resp = client
                .get(leaf_url(&base, "job_leaf8", "exe_leaf8"))
                .query(&[("path", path)])
                .header("X-Forge-Job-Secret", "js_leaf")
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 400, "`{path}` 是 {kind}，应该报 ARTIFACT_NOT_A_FILE");
            let body: serde_json::Value = resp.json().await.unwrap();
            assert_eq!(body.get("code").and_then(|v| v.as_str()), Some("ARTIFACT_NOT_A_FILE"), "{kind}: {:?}", body);
        }

        let _ = std::fs::remove_dir_all(&log_dir);
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// 缺 `path` 参数要单独响，不能退化成"随便给一个叶子"或 500。
    #[tokio::test]
    async fn missing_path_query_param_is_rejected() {
        let log_dir = temp_dir("leaf-nopath-logs");
        let ws = temp_dir("leaf-nopath-ws");
        stage_native_artifacts(&log_dir, &ws, "job_leaf9", "exe_leaf9", "js_leaf").await;

        let state = test_state(log_dir.clone(), ws.clone()).await;
        let base = spawn_real_router(state).await;
        let client = reqwest::Client::new();
        let resp = client.get(leaf_url(&base, "job_leaf9", "exe_leaf9")).header("X-Forge-Job-Secret", "js_leaf").send().await.unwrap();
        assert_eq!(resp.status(), 400);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body.get("code").and_then(|v| v.as_str()), Some("ARTIFACT_LEAF_PATH_MISSING"));

        let _ = std::fs::remove_dir_all(&log_dir);
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// HTTP 编码协商端到端测试：
    /// 1. 老客户端不带协商头 -> 返回原样字节且不附加 `X-Forge-Artifact-Encoding`；
    /// 2. 带 `Range` 头即便同时带协商头 -> 保持 206 原样切片不编码（保 .apk 差量兼容）；
    /// 3. 请求 `zstd` 全量 -> 返回 `X-Forge-Artifact-Encoding: zstd` 且 `Content-Length` 精确匹配；
    /// 4. 同 `project_id` 基线命中（+17 KiB 错位） -> 返回 `zstd-patch`，体积显著缩小且可精确还原；
    /// 5. 跨 `project_id` 请求同一 `base_sha256` -> 绝不越权命中，降级 `zstd` + `X-Forge-Delta-Fallback: base_miss`。
    #[tokio::test]
    async fn http_artifact_encoding_negotiation_covers_patch_full_range_and_project_isolation() {
        use sha2::{Digest, Sha256};

        let log_dir = temp_dir("enc-http-logs");
        let ws = temp_dir("enc-http-ws");
        std::fs::create_dir_all(&ws).unwrap();

        // 构造 2 MiB 伪随机不可压缩基线 + 头部插入 17 KiB 错位的新 .tar
        let base_size = 2 * 1024 * 1024usize;
        let mut base_bytes = vec![0u8; base_size];
        let mut state_rng: u64 = 0x51a7_cafe_1234_9876;
        for chunk in base_bytes.chunks_exact_mut(8) {
            state_rng ^= state_rng << 13;
            state_rng ^= state_rng >> 7;
            state_rng ^= state_rng << 17;
            chunk.copy_from_slice(&state_rng.to_le_bytes());
        }
        let mut new_bytes = Vec::with_capacity(base_size + 17 * 1024);
        new_bytes.extend(std::iter::repeat_n(b'P', 17 * 1024));
        new_bytes.extend_from_slice(&base_bytes);

        let base_path = ws.join("base.tar");
        let new_path = ws.join("app.tar");
        std::fs::write(&base_path, &base_bytes).unwrap();
        std::fs::write(&new_path, &new_bytes).unwrap();

        let base_sha: String = Sha256::digest(&base_bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let new_sha: String = Sha256::digest(&new_bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();

        // job_a 属于 prj_alpha，job_b 属于 prj_beta（同一产物内容但不同项目）
        for (job_id, project_id) in [("job_enc_a", "prj_alpha"), ("job_enc_b", "prj_beta")] {
            crate::exec::artifact_manifest::persist(
                &log_dir,
                job_id,
                &ArtifactManifest {
                    job_secret: "js_enc".to_string(),
                    project_id: project_id.to_string(),
                    workspace: ws.to_string_lossy().to_string(),
                    artifacts: vec![ArtifactManifestItem {
                        name: "app.tar".to_string(),
                        relative_path: "app.tar".to_string(),
                        size: new_bytes.len() as u64,
                        sha256: Some(new_sha.clone()),
                    }],
                },
            )
            .await
            .unwrap();
        }

        let state = test_state(log_dir.clone(), ws.clone()).await;
        // 仅向 prj_alpha 写入基线
        state
            .services
            .ctx
            .artifact_codec
            .base_store()
            .record_artifact("prj_alpha", "app.tar", &base_sha, &base_path, base_bytes.len() as u64)
            .unwrap();

        let base_url = spawn_server(state).await;
        let client = reqwest::Client::new();

        // 1. 老客户端不带协商头
        let legacy = client
            .get(format!("{base_url}/v1/jobs/job_enc_a/artifacts/0"))
            .header("X-Forge-Job-Secret", "js_enc")
            .send()
            .await
            .unwrap();
        assert_eq!(legacy.status(), 200);
        assert!(legacy.headers().get(HEADER_ARTIFACT_ENCODING).is_none());
        assert_eq!(
            legacy.headers().get(header::CONTENT_LENGTH).unwrap().to_str().unwrap(),
            new_bytes.len().to_string()
        );
        assert_eq!(legacy.bytes().await.unwrap().as_ref(), new_bytes.as_slice());

        // 2. Range 请求优先于编码协商（保持 206 原样）
        let ranged = client
            .get(format!("{base_url}/v1/jobs/job_enc_a/artifacts/0"))
            .header("X-Forge-Job-Secret", "js_enc")
            .header("Range", "bytes=0-15")
            .header(HEADER_ACCEPT_ARTIFACT_ENCODING, "zstd-patch,zstd")
            .header(HEADER_BASE_SHA256, &base_sha)
            .send()
            .await
            .unwrap();
        assert_eq!(ranged.status(), 206);
        assert!(ranged.headers().get(HEADER_ARTIFACT_ENCODING).is_none());
        assert_eq!(ranged.bytes().await.unwrap().as_ref(), &new_bytes[..16]);

        // 3. 同项目 zstd-patch（64 位平台命中 patch 且体积远小于 2 MiB，且解码逐字节一致）
        let patched = client
            .get(format!("{base_url}/v1/jobs/job_enc_a/artifacts/0"))
            .header("X-Forge-Job-Secret", "js_enc")
            .header(HEADER_ACCEPT_ARTIFACT_ENCODING, "zstd-patch,zstd")
            .header(HEADER_BASE_SHA256, &base_sha)
            .header(HEADER_MAX_WINDOW_LOG, "31")
            .send()
            .await
            .unwrap();
        assert_eq!(patched.status(), 200);
        let enc_hdr = patched
            .headers()
            .get(HEADER_ARTIFACT_ENCODING)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let cl: usize = patched
            .headers()
            .get(header::CONTENT_LENGTH)
            .unwrap()
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        let wire = patched.bytes().await.unwrap();
        assert_eq!(wire.len(), cl);
        if forge_proto::artifact_encoding::supports_zstd_patch() {
            assert_eq!(enc_hdr, "zstd-patch");
            assert!(wire.len() < 128 * 1024, "2 MiB + 17 KiB 错位 patch 应远小于原文件，实际 {}", wire.len());
            let mut raw = zstd::stream::raw::Decoder::with_ref_prefix(&base_bytes).unwrap();
            raw.set_parameter(zstd::zstd_safe::DParameter::WindowLogMax(31)).unwrap();
            let mut decoded = Vec::new();
            {
                let mut writer = zstd::stream::zio::Writer::new(&mut decoded, raw);
                std::io::Write::write_all(&mut writer, &wire).unwrap();
                writer.finish().unwrap();
            }
            assert_eq!(decoded, new_bytes);
        }

        // 4. 跨项目 prj_beta 提交 prj_alpha 的 base_sha256 -> 绝不越权，降级 base_miss
        let cross = client
            .get(format!("{base_url}/v1/jobs/job_enc_b/artifacts/0"))
            .header("X-Forge-Job-Secret", "js_enc")
            .header(HEADER_ACCEPT_ARTIFACT_ENCODING, "zstd-patch,zstd")
            .header(HEADER_BASE_SHA256, &base_sha)
            .header(HEADER_MAX_WINDOW_LOG, "31")
            .send()
            .await
            .unwrap();
        assert_eq!(cross.status(), 200);
        assert_ne!(
            cross.headers().get(HEADER_ARTIFACT_ENCODING).unwrap().to_str().unwrap(),
            "zstd-patch",
            "跨项目绝不可命中 zstd-patch"
        );
        assert_eq!(
            cross.headers().get(HEADER_DELTA_FALLBACK).unwrap().to_str().unwrap(),
            "base_miss"
        );

        // 5. 高可压缩 .tar 走 zstd 全量
        let comp_data = vec![b'A'; 256 * 1024];
        let comp_sha: String = Sha256::digest(&comp_data)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        std::fs::write(ws.join("comp.tar"), &comp_data).unwrap();
        crate::exec::artifact_manifest::persist(
            &log_dir,
            "job_enc_comp",
            &ArtifactManifest {
                job_secret: "js_enc".to_string(),
                project_id: "prj_alpha".to_string(),
                workspace: ws.to_string_lossy().to_string(),
                artifacts: vec![ArtifactManifestItem {
                    name: "comp.tar".to_string(),
                    relative_path: "comp.tar".to_string(),
                    size: comp_data.len() as u64,
                    sha256: Some(comp_sha),
                }],
            },
        )
        .await
        .unwrap();
        let full_zstd = client
            .get(format!("{base_url}/v1/jobs/job_enc_comp/artifacts/0"))
            .header("X-Forge-Job-Secret", "js_enc")
            .header(HEADER_ACCEPT_ARTIFACT_ENCODING, "zstd")
            .send()
            .await
            .unwrap();
        assert_eq!(full_zstd.status(), 200);
        assert_eq!(full_zstd.headers().get(HEADER_ARTIFACT_ENCODING).unwrap(), "zstd");
        let full_cl: usize = full_zstd
            .headers()
            .get(header::CONTENT_LENGTH)
            .unwrap()
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        let full_wire = full_zstd.bytes().await.unwrap();
        assert_eq!(full_wire.len(), full_cl);
        assert!(full_wire.len() < 4096);
        let decoded_full = zstd::stream::decode_all(&full_wire[..]).unwrap();
        assert_eq!(decoded_full, comp_data);

        let _ = std::fs::remove_dir_all(&log_dir);
        let _ = std::fs::remove_dir_all(&ws);
    }
}
