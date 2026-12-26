//! runner 客户端（docs/runner/02-API设计.md「入站：对开发机」的同步组）。跟 `manager.rs`
//! 同一层次：纯传输层，diff/tar 构造是 D 块（`sync/`）的事，这里只管把已经构造好的字节
//! 发出去、按 `super::parse_response` 分类响应。
//!
//! 日志 SSE（`GET /jobs/:id/logs`）留到阶段 3（C 块全量命令，需要长连接 + 重连续传，跟这批
//! 一次性 JSON 往返的端点不是一个量级的活）；**产物下载（`GET /jobs/:id/artifacts/:index`）
//! 阶段 1 就要**——`pull` 是瘦垂直切片 register→submit→sync→reserve→ready→poll→result→pull
//! 的最后一步，`download_artifact` 就是它。两者都用 `X-Forge-Job-Secret`，不是
//! `Authorization: Bearer <device_token>`（docs/runner/02「鉴权模型」）。

use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use forge_proto::artifact_encoding::{
    ArtifactEncoding, HEADER_ACCEPT_ARTIFACT_ENCODING, HEADER_ARTIFACT_ENCODING,
    HEADER_BASE_SHA256, HEADER_DELTA_FALLBACK, HEADER_MAX_WINDOW_LOG,
};
use forge_proto::generated::changeset_meta::ChangesetMeta;
use forge_proto::generated::changeset_response::ChangesetResponse;
use forge_proto::generated::git_base_request::GitBaseRequest;
use forge_proto::generated::git_base_response::GitBaseResponse;
use forge_proto::generated::git_bundle_apply_response::GitBundleApplyResponse;
use forge_proto::generated::git_refs_response::GitRefsResponse;
use forge_proto::generated::manifest_response::ManifestResponse;
use forge_proto::generated::manifest_version_response::ManifestVersionResponse;
use forge_proto::generated::reserve_request::ReserveRequest;
use forge_proto::generated::reserve_response::ReserveResponse;
use forge_proto::generated::workspace_init_request::WorkspaceInitRequest;
use forge_proto::generated::workspace_init_response::WorkspaceInitResponse;
use forge_proto::cas_sync::{ChangesetMetaWire, ChangesetResponseWire};
use forge_proto::plugin_runtime::PluginRuntimeWire;
use forge_proto::pods_cache::{PodsCacheRequest, WorkspaceInitRequestWire, WorkspaceInitResponseWire};
use futures_util::StreamExt;
use reqwest::{Body, Client};
use reqwest::multipart::{Form, Part};
use tokio_util::io::ReaderStream;

use super::{Rejected, log_sync_transfer};
use crate::network::transport::{ArtifactDownloadError, ArtifactDownloadOptions, BodySource, ContentEncoding, DownloadFailureKind, DownloadOutcome, LogSink, RangeFetch, RunnerTransport, TransportKind, WorkspaceInitResult, stage_via_tmp};
use crate::network::session::NetworkPathSource;

const RULES_HASH_HEADER: &str = "X-Forge-Rules-Hash";
const JOB_SECRET_HEADER: &str = "X-Forge-Job-Secret";

pub struct RunnerClient {
    http: Client,
    base_url: String,
}

impl RunnerClient {
    /// `base_url` 是这台具体 runner 的 `http_url`（来自 manager `CreateBuildResponse`/
    /// `BuildSnapshot` 的 `runner` 字段），不是 manager 的地址——每个 job 可能分到不同 runner，
    /// 调用方每次都要用当次分配到的地址重新构造，这里不缓存"上一个 runner"。
    pub fn new(base_url: impl Into<String>) -> Self {
        Self { http: super::new_http_client(), base_url: base_url.into().trim_end_matches('/').to_string() }
    }

    /// #57：`try_apk_delta`（`cli/pull.rs`）用它做 `RangeProbeCache` 的 key——缓存"这个
    /// runner 最近探测到不支持 Range"要按具体 runner 区分，不能用一个全局标记。
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    /// `PUT /v1/sync/:project/workspace-init`——同步组的入口，一切同步操作之前必须先调它
    /// （docs/runner/02「同步组」）。**不带 `X-Forge-Rules-Hash`**：这个请求本身就是在
    /// 建立/校验 workspace 上持久化的规则哈希，后续六个口才需要拿它来比对。
    pub async fn workspace_init(&self, device_token: &str, project: &str, req: WorkspaceInitRequest) -> Result<Result<WorkspaceInitResponse, Rejected>> {
        let resp = self
            .http
            .put(self.url(&format!("/v1/sync/{project}/workspace-init")))
            .bearer_auth(device_token)
            .json(&req)
            .send()
            .await
            .context("workspace-init 请求失败")?;
        super::parse_response(resp).await
    }

    /// 带可选 Pods 缓存协商字段的 workspace-init；没有该字段时仍走旧 wire 形态。
    pub async fn workspace_init_with_pods(
        &self,
        device_token: &str,
        project: &str,
        req: WorkspaceInitRequest,
        pods_cache: Option<PodsCacheRequest>,
    ) -> Result<Result<WorkspaceInitResponseWire, Rejected>> {
        self.workspace_init_full(device_token, project, req, pods_cache, None)
            .await
    }

    pub async fn workspace_init_full(
        &self,
        device_token: &str,
        project: &str,
        req: WorkspaceInitRequest,
        pods_cache: Option<PodsCacheRequest>,
        plugin_runtime: Option<PluginRuntimeWire>,
    ) -> Result<Result<WorkspaceInitResponseWire, Rejected>> {
        let body = WorkspaceInitRequestWire {
            base: req,
            pods_cache,
            plugin_runtime,
        };
        let resp = self
            .http
            .put(self.url(&format!("/v1/sync/{project}/workspace-init")))
            .bearer_auth(device_token)
            .json(&body)
            .send()
            .await
            .context("workspace-init 请求失败")?;
        super::parse_response(resp).await
    }

    /// `GET /v1/sync/:project/manifest/version`——六个要求 `X-Forge-Rules-Hash` 的口之一
    /// （docs/runner/02「所有同步请求都带 X-Forge-Rules-Hash」：manifest/version、manifest、
    /// changeset、full、git-base、git-bundle，正好六个；`reserve` 和 `git/refs` 不在这份名单
    /// 里，下面两个方法据此不传该头，不是遗漏）。
    pub async fn manifest_version(&self, device_token: &str, project: &str, rules_hash: &str) -> Result<Result<ManifestVersionResponse, Rejected>> {
        let resp = self
            .http
            .get(self.url(&format!("/v1/sync/{project}/manifest/version")))
            .bearer_auth(device_token)
            .header(RULES_HASH_HEADER, rules_hash)
            .send()
            .await
            .context("查询 manifest 版本请求失败")?;
        super::parse_response(resp).await
    }

    pub async fn manifest(&self, device_token: &str, project: &str, rules_hash: &str) -> Result<Result<ManifestResponse, Rejected>> {
        let resp = self
            .http
            .get(self.url(&format!("/v1/sync/{project}/manifest")))
            .bearer_auth(device_token)
            .header(RULES_HASH_HEADER, rules_hash)
            .send()
            .await
            .context("拉取 manifest 请求失败")?;
        super::parse_response(resp).await
    }

    /// `POST /v1/sync/:project/changeset`——`multipart/form-data`：`meta` part 是 JSON，
    /// `files` part 是把 `meta.upserts` 对应内容按同一顺序打好的单个 tar 流（docs/runner/04
    /// 「changeset 的传输形态」）。**`tar_bytes` 必须是调用方按 `meta.upserts` 同一顺序、
    /// 同一次遍历打包出来的**——顺序错位是 zip-pairing 那类真实 bug 的成因，这层只负责
    /// 原样转发，不做校验（校验/构造都是 D 块的职责）。
    pub async fn changeset(
        &self,
        device_token: &str,
        project: &str,
        rules_hash: &str,
        meta: ChangesetMeta,
        tar_bytes: Vec<u8>,
    ) -> Result<Result<ChangesetResponse, Rejected>> {
        self.changeset_source(device_token, project, rules_hash, meta, BodySource::Bytes(tar_bytes)).await
    }

    /// changeset 的 multipart 上传。`File` 分支直接把 `tokio::fs::File` 包进 reqwest stream：整条
    /// HTTP 路径也不能因为 Iroh 已支持流式而退回整读 tar。每次调用重新打开同一路径，因此重试
    /// 发送的是 build 阶段落盘的同一份 tar，而不是复制一份新的内存 body。
    pub async fn changeset_source(
        &self,
        device_token: &str,
        project: &str,
        rules_hash: &str,
        meta: ChangesetMeta,
        tar: BodySource,
    ) -> Result<Result<ChangesetResponse, Rejected>> {
        let wire = ChangesetMetaWire {
            base: meta,
            cas_op: None,
        };
        self.changeset_wire_source(device_token, project, rules_hash, wire, tar)
            .await
            .map(|res| res.map(|w| w.base))
    }

    /// HTTP multipart changeset（支持 `ChangesetMetaWire` 与 CAS `Reconcile`/`UploadBlobs`）：
    /// 即使 `Reconcile` 二进制 payload 为 0 字节，也固定附带空 `"files"` part 以满足 Runner multipart 解析契约。
    pub async fn changeset_wire_source(
        &self,
        device_token: &str,
        project: &str,
        rules_hash: &str,
        meta: ChangesetMetaWire,
        tar: BodySource,
    ) -> Result<Result<ChangesetResponseWire, Rejected>> {
        let meta_json = serde_json::to_vec(&meta).context("序列化 changeset meta 失败")?;
        let (files, tar_len) = match tar {
            BodySource::Bytes(bytes) => {
                let len = bytes.len() as u64;
                (Part::bytes(bytes), len)
            }
            BodySource::File { path, length, .. } => {
                let file = tokio::fs::File::open(&path).await.with_context(|| format!("打开 changeset tar 临时文件失败: {}", path.display()))?;
                (Part::stream_with_length(Body::wrap_stream(ReaderStream::new(file)), length), length)
            }
        };
        let transferred_bytes = meta_json.len() as u64 + tar_len;
        let form = Form::new()
            .part("meta", Part::bytes(meta_json).mime_str("application/json").context("构造 meta part 失败")?)
            .part("files", files.mime_str("application/x-tar").context("构造 files part 失败")?);
        let started_at = Instant::now();
        let resp = self
            .http
            .post(self.url(&format!("/v1/sync/{project}/changeset")))
            .bearer_auth(device_token)
            .header(RULES_HASH_HEADER, rules_hash)
            .multipart(form)
            .timeout(super::LARGE_TRANSFER_TIMEOUT)
            .send()
            .await
            .context("上传 changeset 请求失败")?;
        log_sync_transfer("changeset", project, transferred_bytes, started_at.elapsed());
        super::parse_response(resp).await
    }

    /// `POST /v1/sync/:project/full`——全量 tar 覆盖，`Content-Type: application/x-tar`，
    /// `compressed=true` 时加 `Content-Encoding: zstd`（docs/runner/02）。响应同 changeset，
    /// 复用 `ChangesetResponse`（docs 原话"响应同 changeset"，不是两个并列但结构相同的类型——
    /// forge-proto 也没有单独生成 `full_response`，印证了这一点）。
    pub async fn full(&self, device_token: &str, project: &str, rules_hash: &str, tar_bytes: Vec<u8>, compressed: bool) -> Result<Result<ChangesetResponse, Rejected>> {
        self.full_source(device_token, project, rules_hash, BodySource::Bytes(tar_bytes), compressed).await
    }

    /// 全量 tar 上传的流式入口。文件 body 在这里而非调用方打开，确保每次 retry 都重新打开同一
    /// spool 文件，且不把数 GiB 的 tar 重新读进 `Vec`。
    pub async fn full_source(
        &self,
        device_token: &str,
        project: &str,
        rules_hash: &str,
        tar: BodySource,
        compressed: bool,
    ) -> Result<Result<ChangesetResponse, Rejected>> {
        let (body, transferred_bytes) = match tar {
            BodySource::Bytes(bytes) => {
                let len = bytes.len() as u64;
                (Body::from(bytes), len)
            }
            BodySource::File { path, length, .. } => {
                let file = tokio::fs::File::open(&path).await.with_context(|| format!("打开 full tar 临时文件失败: {}", path.display()))?;
                (Body::wrap_stream(ReaderStream::new(file)), length)
            }
        };
        let mut req = self
            .http
            .post(self.url(&format!("/v1/sync/{project}/full")))
            .bearer_auth(device_token)
            .header(RULES_HASH_HEADER, rules_hash)
            .header("Content-Type", "application/x-tar")
            .header(reqwest::header::CONTENT_LENGTH, transferred_bytes);
        if compressed {
            req = req.header("Content-Encoding", "zstd");
        }
        let started_at = Instant::now();
        let resp = req.body(body).timeout(super::LARGE_TRANSFER_TIMEOUT).send().await.context("上传全量 tar 请求失败")?;
        log_sync_transfer("full", project, transferred_bytes, started_at.elapsed());
        super::parse_response(resp).await
    }

    /// `POST /v1/sync/:project/reserve`——**不带 `X-Forge-Rules-Hash`**：不在文档明确列出的
    /// 六个口名单里，语义上也讲得通——reserve 冻结的是"当前 manifest 版本"，不涉及重新按
    /// 规则 walk 文件，不需要规则哈希这道校验。
    pub async fn reserve(&self, device_token: &str, project: &str, req: ReserveRequest) -> Result<Result<ReserveResponse, Rejected>> {
        let resp = self
            .http
            .post(self.url(&format!("/v1/sync/{project}/reserve")))
            .bearer_auth(device_token)
            .json(&req)
            .send()
            .await
            .context("reserve 请求失败")?;
        super::parse_response(resp).await
    }

    /// `GET /v1/sync/:project/git/refs`——negotiation 第一步，同样**不带**
    /// `X-Forge-Rules-Hash`（不在六口名单里；这一步只问 bare 仓库现有哪些 tip，跟 src/
    /// 的同步规则无关）。
    pub async fn git_refs(&self, device_token: &str, project: &str) -> Result<Result<GitRefsResponse, Rejected>> {
        let resp = self.http.get(self.url(&format!("/v1/sync/{project}/git/refs"))).bearer_auth(device_token).send().await.context("查询 git refs 请求失败")?;
        super::parse_response(resp).await
    }

    /// `POST /v1/sync/:project/git-bundle`——`Content-Type: application/octet-stream`，body
    /// 是 `git bundle create` 的原始输出。
    ///
    /// 【#29：流式发送，不整读进内存】`bundle_path` 指向磁盘上已经打包好的 bundle 文件——
    /// 之前的实现（`tokio::fs::read` 整个读进 `Vec<u8>` 再 `.body(bytes)`）对 acme-app 这种
    /// 7.6G 级别的仓库首次全量 bootstrap 场景会把整份 bundle 常驻内存。现在用
    /// `ReaderStream` 包一层文件句柄，`reqwest::Body::wrap_stream` 边读边发，内存只占
    /// 单个 chunk 的量级——跟 `download_artifact` 边流边写、`forge-runner` 侧
    /// `api/jobs.rs` 产物下载端点是同一个模式，不是这里单独发明的。
    pub async fn git_bundle(&self, device_token: &str, project: &str, rules_hash: &str, bundle_path: &Path) -> Result<Result<GitBundleApplyResponse, Rejected>> {
        let metadata = tokio::fs::metadata(bundle_path).await.with_context(|| format!("读取 bundle 文件大小失败: {}", bundle_path.display()))?;
        let bundle_len = metadata.len();
        let file = tokio::fs::File::open(bundle_path).await.with_context(|| format!("打开 bundle 文件失败: {}", bundle_path.display()))?;
        let body = reqwest::Body::wrap_stream(ReaderStream::new(file));

        let started_at = Instant::now();
        let resp = self
            .http
            .post(self.url(&format!("/v1/sync/{project}/git-bundle")))
            .bearer_auth(device_token)
            .header(RULES_HASH_HEADER, rules_hash)
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .header(reqwest::header::CONTENT_LENGTH, bundle_len)
            .body(body)
            .timeout(super::LARGE_TRANSFER_TIMEOUT)
            .send()
            .await
            .map_err(|err| describe_bundle_send_failure(err, bundle_len))?;
        log_sync_transfer("git-bundle", project, bundle_len, started_at.elapsed());
        super::parse_response(resp).await
    }

    pub async fn git_base(&self, device_token: &str, project: &str, rules_hash: &str, req: GitBaseRequest) -> Result<Result<GitBaseResponse, Rejected>> {
        let resp = self
            .http
            .post(self.url(&format!("/v1/sync/{project}/git-base")))
            .bearer_auth(device_token)
            .header(RULES_HASH_HEADER, rules_hash)
            .json(&req)
            .send()
            .await
            .context("git-base 请求失败")?;
        super::parse_response(resp).await
    }

    /// `GET /jobs/:id/artifacts/:index`——`pull` 的核心。跟其它方法不一样的地方两处：
    /// ①鉴权是 `X-Forge-Job-Secret`（不是 `bearer_auth`/device_token）；②成功响应体不是
    /// JSON，是文件字节流，不能走 `super::parse_response<T>`（它假设成功分支能反序列化成
    /// `T`），错误分支复用 `super::classify_error_response`（4xx/5xx 分类逻辑跟其它端点
    /// 一样，只是成功分支不一样，见该函数的文档注释）。
    ///
    /// **流式写入 + 边写边算 sha256**（docs/client/04「forge pull（定稿）」"边下边算 sha256
    /// 与清单比对，不符删文件报错"）——不是先把整个响应体读进内存再写文件再算一遍 hash：
    /// 产物可能有几百 MB（docs 例子 211MB 的 APK），那样会让内存峰值多出一份完整的产物
    /// 大小，流式处理没有这个代价。
    ///
    /// **落盘走 tmp+rename**（`network::transport::stage_via_tmp`，2026-08-28 0 字节产物
    /// 事故的修复）：先写同目录 tmp 文件，全部下载 + sha256 校验通过后才原子 rename 到
    /// `dest`。任何失败路径（请求失败 / 流中断 / 校验失败）都不会碰 `dest` 上可能存在的
    /// 旧产物——原来直接 `File::create(dest)`，create 即 truncate，一次失败的下载能把已
    /// 验证完好的旧产物原地清零。
    pub async fn download_artifact(&self, job_id: &str, job_secret: &str, index: u64, dest: &Path, expected_sha256: &str) -> Result<Result<DownloadOutcome, Rejected>> {
        self.download_artifact_with_progress(job_id, job_secret, index, None, dest, expected_sha256).await
    }

    /// [`Self::download_artifact`] 的带进度版本：`received` 每收下一个 chunk 就累加一次，
    /// 供调用方按秒采样 `artifact_progress`（`pull::progress::PullMeter`）。
    /// 保留上面那个不带进度的入口，是因为仓库里十余处测试都直接调它——加参数会让那些
    /// 与进度无关的用例全部跟着改一次，而它们要测的是落盘/校验/断流，不是进度。
    pub async fn download_artifact_with_progress(
        &self,
        job_id: &str,
        job_secret: &str,
        index: u64,
        received_counter: Option<&std::sync::atomic::AtomicU64>,
        dest: &Path,
        expected_sha256: &str,
    ) -> Result<Result<DownloadOutcome, Rejected>> {
        self.download_artifact_with_options(
            job_id,
            job_secret,
            index,
            received_counter,
            dest,
            expected_sha256,
            &ArtifactDownloadOptions::default(),
        )
        .await
    }

    /// 支持编码协商（`zstd-patch` / `zstd` / `identity`）的 HTTP 产物下载：
    /// 复用与 Iroh 同源的 `StreamingArtifactSink` 边收边还原边校验 SHA-256，全程落 `.tmp` 原子替换。
    #[allow(clippy::too_many_arguments)]
    pub async fn download_artifact_with_options(
        &self,
        job_id: &str,
        job_secret: &str,
        index: u64,
        received_counter: Option<&std::sync::atomic::AtomicU64>,
        dest: &Path,
        expected_sha256: &str,
        options: &ArtifactDownloadOptions<'_>,
    ) -> Result<Result<DownloadOutcome, Rejected>> {
        let mut req = self
            .http
            .get(self.url(&format!("/v1/jobs/{job_id}/artifacts/{index}")))
            .header(JOB_SECRET_HEADER, job_secret)
            .timeout(super::LARGE_TRANSFER_TIMEOUT);
        if let Some(accept) = options.accept_encoding {
            req = req.header(HEADER_ACCEPT_ARTIFACT_ENCODING, accept);
        }
        if let Some(base_sha) = options.base_sha256 {
            req = req.header(HEADER_BASE_SHA256, base_sha);
        }
        if let Some(max_wlog) = options.max_window_log {
            req = req.header(HEADER_MAX_WINDOW_LOG, max_wlog.to_string());
        }

        let resp = req.send().await.context("下载产物请求失败")?;

        if !resp.status().is_success() {
            return match super::classify_error_response(resp).await {
                Ok(rejected) => Ok(Err(rejected)),
                Err(err) => Err(err),
            };
        }

        let raw_encoding = resp
            .headers()
            .get(HEADER_ARTIFACT_ENCODING)
            .and_then(|v| v.to_str().ok());
        let encoding = crate::pull::zstd_delta::parse_response_encoding(raw_encoding).map_err(|source| {
            anyhow::Error::new(ArtifactDownloadError {
                bytes_received: 0,
                kind: DownloadFailureKind::Integrity,
                encoding: ArtifactEncoding::Identity,
                source,
            })
        })?;
        let server_fallback_reason = resp
            .headers()
            .get(HEADER_DELTA_FALLBACK)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        // 下载+解码+校验全部成功之前，只写 tmp（清理由 stage_via_tmp 统一做），dest 原封不动。
        stage_via_tmp(dest, |tmp| async move {
            let mut sink = crate::pull::zstd_delta::StreamingArtifactSink::create(
                &tmp,
                dest,
                encoding,
                options.base_path,
                expected_sha256,
                received_counter,
            )
            .await?;

            let mut stream = resp.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = match chunk {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        return Err(
                            sink.abort_with_network_error(
                                anyhow::Error::new(err).context("读取产物响应流失败"),
                            )
                            .await,
                        );
                    }
                };
                sink.write_chunk(&chunk).await?;
            }

            let bytes_transferred = sink.finish().await?;
            Ok(Ok(DownloadOutcome {
                bytes_transferred,
                encoding,
                server_fallback_reason,
            }))
        })
        .await
    }

    /// #57（`docs/client/07-APK差量拉取.md`）——对产物下载端点发一个单一 Range 请求
    /// （`bytes={start}-{end}`，闭区间），拿这段字节。
    ///
    /// 【这是防"团队长点名的那个陷阱"的地方，不是可有可无的校验】runner 侧对不支持的
    /// Range 写法会**退化成 `200` 全量返回**（`crates/forge-runner/src/api/jobs.rs` 的
    /// `RangeOutcome::Ignore` 分支，标准 RFC 7233 行为）——如果调用方不检查状态码就把
    /// body 当成"我请求的那一段"用，会把整个文件的字节错误地当成一个条目的内容拼进组装
    /// 结果，产出一个看起来完整、实际彻底损坏的 APK。**这个函数因此做两层校验，任何一层
    /// 没过直接返回 `RangeFetch::Unsupported`，绝不把不可信的 body 交给调用方**：
    /// ① 状态码必须是 `206`（不是 `200`/其它）；② 响应带的 `Content-Range` 必须精确等于
    /// 我们请求的 `{start}-{end}`（哪怕状态码是 206，如果 runner 是个我们没预料到的实现、
    /// 返回了跟请求不符的范围，同样不能信）。
    pub async fn fetch_artifact_range(&self, job_id: &str, job_secret: &str, index: u64, start: u64, end: u64) -> Result<Result<RangeFetch, Rejected>> {
        let resp = self
            .http
            .get(self.url(&format!("/v1/jobs/{job_id}/artifacts/{index}")))
            .header(JOB_SECRET_HEADER, job_secret)
            .header(reqwest::header::RANGE, format!("bytes={start}-{end}"))
            .send()
            .await
            .context("下载产物分片请求失败")?;

        if !resp.status().is_success() {
            return match super::classify_error_response(resp).await {
                Ok(rejected) => Ok(Err(rejected)),
                Err(err) => Err(err),
            };
        }

        if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
            // 200（Range 被忽略）或其它非 206 的"成功"状态码——一律当作"这个 runner
            // 不支持我们要的 Range 语义"，不读 body（避免把可能几百 MB 的整份响应流读
            // 进内存，调用方本来就只想要几十 KB/几 MB 的一段）。
            return Ok(Ok(RangeFetch::Unsupported));
        }

        let content_range = resp.headers().get(reqwest::header::CONTENT_RANGE).and_then(|v| v.to_str().ok()).map(str::to_string);
        let expected_prefix = format!("bytes {start}-{end}/");
        let Some(content_range) = content_range else {
            return Ok(Ok(RangeFetch::Unsupported));
        };
        if !content_range.starts_with(&expected_prefix) {
            // 206 但范围对不上我们请求的——同样不可信，不是我们能处理的形态。
            return Ok(Ok(RangeFetch::Unsupported));
        }
        let total_size: u64 = content_range[expected_prefix.len()..].parse().context("Content-Range 里的总大小字段不是合法数字")?;

        let bytes = resp.bytes().await.context("读取分片响应体失败")?;
        if bytes.len() as u64 != end - start + 1 {
            // 声明的 Content-Range 长度跟实际收到的字节数不一致——同样不可信，可能是
            // 连接中途被截断。
            return Ok(Ok(RangeFetch::Unsupported));
        }

        Ok(Ok(RangeFetch::Partial { bytes: bytes.to_vec(), total_size }))
    }

    /// native 目录产物的**单叶子下载**：
    /// `GET /v1/jobs/:id/executions/:executionId/artifact-leaf?path=<relativePath>`
    /// （runner 侧 `api/mod.rs:134` 注册、`api/jobs.rs:185` 实现，2026-09-04 由 runner 线补上）。
    ///
    /// 鉴权与 `download_artifact` 同一条：`X-Forge-Job-Secret`，不是 bearer/device token。
    /// 与 `download_artifact` 不同的是**这里不流式落盘**：整棵目录树的重建放在
    /// `pull::native_dir`，它需要"一个字节的完整内容"才能算 hash 并决定复用/写缓存，
    /// 所以叶子按字节返回。代价是单个叶子的内存峰值（实测 `.app` 主二进制 419MB ⇒ 峰值
    /// 约多一份 419MB）——这是**已知成本，不是没想到的**；真要改成流式，改的是
    /// `pull::native_dir::LeafFetcher::fetch` 一个签名，引擎其余部分不动。
    ///
    /// `job_id`/`execution_id` 直接拼进 URL 而不做二次转义，前提是它们**来自已按协议 pattern
    /// 反序列化过的 DTO**（`^job_[A-Za-z0-9_-]+$` / `^exe_[A-Za-z0-9_-]+$`，typify newtype 在
    /// parse 时就拦住了别的字符集）。调用方若从别处拿这两个值，必须先自己校验再用。
    pub async fn fetch_native_leaf(&self, job_id: &str, execution_id: &str, job_secret: &str, relative_path: &str) -> Result<Result<Vec<u8>, Rejected>> {
        let resp = self
            .http
            .get(self.url(&format!("/v1/jobs/{job_id}/executions/{execution_id}/artifact-leaf")))
            // `.query()` 负责百分号转义：relativePath 里出现空格/中文文件名不能把 URL 拼坏。
            .query(&[("path", relative_path)])
            .header(JOB_SECRET_HEADER, job_secret)
            .timeout(super::LARGE_TRANSFER_TIMEOUT)
            .send()
            .await
            .context("拉取产物叶子请求失败")?;
        if !resp.status().is_success() {
            return match super::classify_error_response(resp).await {
                Ok(rejected) => Ok(Err(rejected)),
                Err(err) => Err(err),
            };
        }
        Ok(Ok(resp.bytes().await.context("读取产物叶子响应体失败")?.to_vec()))
    }
}

/// #29：`git_bundle` 流式发送时 `.send()` 失败，给出比裸系统错误更明确的提示。
///
/// 【背景，deploy-runner 真实环境复测踩过】runner 侧 `git-bundle` 端点对超过
/// `max_sync_bytes` 的请求体有正确的应用层判据，会返回结构化的 413 `TOO_LARGE`——但那是
/// **对端已经收完整个请求体之后**才能给出的响应。真实场景是请求体大到服务端提前用
/// `axum::body::to_bytes(body, limit)` 读到 limit 就中止、直接断开连接，我们这边流式发送
/// 到一半的 socket 写入会直接失败——deploy-runner 实测拿到的是一个操作系统级的裸错误
/// （`os error 22`），服务端那句格式良好的 413 根本没机会被读到。deploy-runner 实测复现时
/// 第一反应是往"网络/隧道坏了"这个方向排查，跟真实原因（bundle 体积超限）差得很远——这正是
/// 本项目反复强调的"报错把人往错误方向带"那类问题。
///
/// 【没有做本地预检查，如实说明】理想情况下应该在发起请求前用已知的 `max_sync_bytes` 跟
/// 本地 bundle 大小比一比，超了直接本地报错、不发起这次上传。但 `max_sync_bytes` 是 runner
/// 侧的部署配置，检查过 `manager/schema/`、`schema/` 里的协议定义，没有任何一个 client 会
/// 收到的响应（`workspace-init`/`manifest/version` 等）带这个字段——client 没有可靠来源
/// 能提前知道这个值，也不应该硬编码一份"经验值"（那份值会跟真实部署配置静默漂移，是这个
/// 代码库反复要避免的一类问题）。所以这里退到 deploy-runner 建议的兜底方案：识别失败
/// 模式、给出可操作的提示，而不是假装能提前预判。
///
/// 【为什么不靠 `reqwest::Error::is_body()`，改成排除法——踩过坑，不是照抄文档】最初想用
/// `is_body()`（文档写的是"跟请求体收发相关的错误"）精确识别这种失败，但本地用一个不读
/// body 就直接断连的假服务器实测复现发现：这个场景下 `is_body()` 是 `false`——真正命中的
/// 是 `is_request()`（外层包装文案是"error sending request"/`client error (SendRequest)`，
/// 根因是 hyper 的 `IncompleteMessage`）。往下再深挖一层（downcast 到
/// `hyper_util::client::legacy::Error` 再到 `hyper::Error::is_incomplete_message()`）能做到
/// 精确匹配，但代价是要额外直接依赖 `hyper`/`hyper-util` 这两个 reqwest 的内部实现依赖
/// （`hyper_util` 甚至不是 reqwest 公开 API 的一部分），版本一旦跟 reqwest 内部实际用的
/// 不一致，downcast 会静默失败——而且 hyper 自己的文档原话："The wording and details may
/// change in any version. You must not depend on it"，明确说了不能靠错误文案匹配。
///
/// 权衡之后选排除法：`git_bundle` 这个调用点**只**用来流式上传一个大文件，`.send()`
/// 会失败的原因空间很窄——排除掉有明确、独立含义的"连接失败"（`is_connect()`）和"超时"
/// （`is_timeout()`）之后，剩下的失败在这个调用点上几乎全部是"body 还没发完，连接就被
/// 对端关闭/重置了"，最常见的成因就是体积超限。这不是"证明"，是"这个调用点上验证过的
/// 最大概率解释"——所以措辞里用的是"最常见的成因"而不是断言，同时原始错误文本原样带上，
/// 不隐藏真实信息，真相不是这个的话，用户也能从原始错误里继续查。
fn describe_bundle_send_failure(err: reqwest::Error, bundle_len: u64) -> anyhow::Error {
    if err.is_connect() {
        return anyhow::Error::new(err).context("上传 git bundle 请求失败：无法连接到服务端");
    }
    if err.is_timeout() {
        return anyhow::Error::new(err).context("上传 git bundle 请求超时");
    }
    anyhow!(
        "上传 git bundle 请求中途失败（bundle 大小 {bundle_len} 字节）：这类错误最常见的成因是服务端\
         判定这次请求体超过单次同步上限（max_sync_bytes），提前拒绝并中断了连接——不是连接建立失败，\
         也不是超时，很可能不是网络本身出了问题。如果这个 bundle 确实很大（比如首次向一个刚初始化的\
         空 bare 仓库做全量 bootstrap），确认一下服务端 max_sync_bytes 配置能不能覆盖这个体积。\
         原始错误: {err}"
    )
}

/// D 档 T17：`RunnerTransport` 的 HTTP 适配器（13-03 §8.3）。包一层 `RunnerClient`，把
/// `device_token`/`job_secret` 收进适配器自动注入——调用方（sync/git/pull 编排）只跟
/// `RunnerTransport` 打交道，不再到处传 token/secret。
pub struct HttpRunnerTransport {
    inner: RunnerClient,
    device_token: String,
    job_secret: Option<String>,
    runner_id: String,
}

impl HttpRunnerTransport {
    pub fn new(
        base_url: impl Into<String>,
        runner_id: impl Into<String>,
        device_token: impl Into<String>,
        job_secret: Option<String>,
    ) -> Self {
        Self {
            inner: RunnerClient::new(base_url),
            device_token: device_token.into(),
            job_secret,
            runner_id: runner_id.into(),
        }
    }
}

#[async_trait]
impl RunnerTransport for HttpRunnerTransport {
    fn runner_id(&self) -> &str {
        &self.runner_id
    }
    fn kind(&self) -> TransportKind {
        TransportKind::Http
    }

    fn network_path_source(&self) -> Option<NetworkPathSource> {
        // §4.5 #4：HTTP transport 写 transportKind=http 的空路径摘要——不是 null。
        // null 留给「旧 client / transport 建立前失败」。
        Some(NetworkPathSource::Http)
    }

    async fn workspace_init(
        &self,
        project: &str,
        req: forge_proto::generated::workspace_init_request::WorkspaceInitRequest,
    ) -> Result<Result<forge_proto::generated::workspace_init_response::WorkspaceInitResponse, Rejected>> {
        self.inner.workspace_init(&self.device_token, project, req).await
    }

    async fn workspace_init_with_pods(
        &self,
        project: &str,
        req: forge_proto::generated::workspace_init_request::WorkspaceInitRequest,
        pods_cache: Option<PodsCacheRequest>,
    ) -> Result<Result<WorkspaceInitResult, Rejected>> {
        self.workspace_init_full(project, req, pods_cache, None).await
    }

    async fn workspace_init_full(
        &self,
        project: &str,
        req: forge_proto::generated::workspace_init_request::WorkspaceInitRequest,
        pods_cache: Option<PodsCacheRequest>,
        plugin_runtime: Option<PluginRuntimeWire>,
    ) -> Result<Result<WorkspaceInitResult, Rejected>> {
        self.inner
            .workspace_init_full(&self.device_token, project, req, pods_cache, plugin_runtime)
            .await
            .map(|result| result.map(crate::network::transport::into_workspace_init_result))
    }

    async fn manifest_version(
        &self,
        project: &str,
        rules_hash: &str,
    ) -> Result<Result<forge_proto::generated::manifest_version_response::ManifestVersionResponse, Rejected>> {
        self.inner.manifest_version(&self.device_token, project, rules_hash).await
    }

    async fn manifest(
        &self,
        project: &str,
        rules_hash: &str,
    ) -> Result<Result<forge_proto::generated::manifest_response::ManifestResponse, Rejected>> {
        self.inner.manifest(&self.device_token, project, rules_hash).await
    }

    async fn changeset(
        &self,
        project: &str,
        rules_hash: &str,
        meta: forge_proto::generated::changeset_meta::ChangesetMeta,
        tar: BodySource,
    ) -> Result<Result<forge_proto::generated::changeset_response::ChangesetResponse, Rejected>> {
        self.inner.changeset_source(&self.device_token, project, rules_hash, meta, tar).await
    }

    async fn changeset_wire(
        &self,
        project: &str,
        rules_hash: &str,
        meta: ChangesetMetaWire,
        tar: BodySource,
    ) -> Result<Result<ChangesetResponseWire, Rejected>> {
        self.inner
            .changeset_wire_source(&self.device_token, project, rules_hash, meta, tar)
            .await
    }

    async fn full(
        &self,
        project: &str,
        rules_hash: &str,
        body: BodySource,
        encoding: ContentEncoding,
    ) -> Result<Result<forge_proto::generated::changeset_response::ChangesetResponse, Rejected>> {
        let compressed = matches!(encoding, ContentEncoding::Zstd);
        self.inner.full_source(&self.device_token, project, rules_hash, body, compressed).await
    }

    async fn reserve(
        &self,
        project: &str,
        req: forge_proto::generated::reserve_request::ReserveRequest,
    ) -> Result<Result<forge_proto::generated::reserve_response::ReserveResponse, Rejected>> {
        self.inner.reserve(&self.device_token, project, req).await
    }

    async fn git_refs(
        &self,
        project: &str,
    ) -> Result<Result<forge_proto::generated::git_refs_response::GitRefsResponse, Rejected>> {
        self.inner.git_refs(&self.device_token, project).await
    }

    async fn git_bundle(
        &self,
        project: &str,
        rules_hash: &str,
        body: BodySource,
    ) -> Result<Result<forge_proto::generated::git_bundle_apply_response::GitBundleApplyResponse, Rejected>> {
        match body {
            BodySource::File { path, .. } => self.inner.git_bundle(&self.device_token, project, rules_hash, &path).await,
            BodySource::Bytes(_) => bail!("git_bundle 需要 BodySource::File（当前调用方只从磁盘 bundle 文件推）"),
        }
    }

    async fn git_base(
        &self,
        project: &str,
        rules_hash: &str,
        req: forge_proto::generated::git_base_request::GitBaseRequest,
    ) -> Result<Result<forge_proto::generated::git_base_response::GitBaseResponse, Rejected>> {
        self.inner.git_base(&self.device_token, project, rules_hash, req).await
    }

    async fn stream_logs(&self, _job_id: &str, _last_seq: u64, _sink: &mut dyn LogSink) -> Result<()> {
        // 明确报错而非 unimplemented!()：HTTP transport 的实时日志走 manager 代理 / runner SSE
        //（cli/run.rs 的 stream_runner_logs），不经 RunnerTransport 的 stream_logs（那是 Iroh
        // 数据面 job.logs 专属）。reviewer 强调过这条：不能 panic。
        bail!("HTTP transport 不支持 stream_logs——实时日志走 manager 代理，不经 RunnerTransport")
    }

    async fn download_artifact(
        &self,
        job_id: &str,
        index: u64,
        received: Option<&std::sync::atomic::AtomicU64>,
        dest: &Path,
        expected_sha256: &str,
    ) -> Result<Result<DownloadOutcome, Rejected>> {
        let secret = self.job_secret.as_deref().context("HTTP transport 下载产物需要 job_secret")?;
        self.inner
            .download_artifact_with_progress(job_id, secret, index, received, dest, expected_sha256)
            .await
    }

    async fn download_artifact_with_options(
        &self,
        job_id: &str,
        index: u64,
        received: Option<&std::sync::atomic::AtomicU64>,
        dest: &Path,
        expected_sha256: &str,
        options: &ArtifactDownloadOptions<'_>,
    ) -> Result<Result<DownloadOutcome, Rejected>> {
        let secret = self.job_secret.as_deref().context("HTTP transport 下载产物需要 job_secret")?;
        self.inner
            .download_artifact_with_options(
                job_id,
                secret,
                index,
                received,
                dest,
                expected_sha256,
                options,
            )
            .await
    }

    /// #57：把之前一直独立于 `RunnerTransport` 之外、单独构造 `RunnerClient` 调用的 APK 差量
    /// Range 请求接进 trait——`job_secret` 的注入方式跟 `download_artifact` 完全一致，直接
    /// 委托给 `RunnerClient::fetch_artifact_range`（陷阱校验逻辑就长在那个方法里，见其文档）。
    async fn fetch_artifact_range(&self, job_id: &str, index: u64, start: u64, end: u64) -> Result<Result<RangeFetch, Rejected>> {
        let secret = self.job_secret.as_deref().context("HTTP transport 差量拉取需要 job_secret")?;
        self.inner.fetch_artifact_range(job_id, secret, index, start, end).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::test_support::spawn;
    use axum::extract::{Multipart, Path};
    use axum::http::HeaderMap;
    use axum::routing::{get, post, put};
    use axum::{Json, Router};

    /// 断言请求头里 `Authorization: Bearer <device_token>` 与 `X-Forge-Rules-Hash` 都对，
    /// 不对就 401——六个要求规则哈希头的口每个都靠这个共用校验，一处改错马上暴露。
    fn temp_body_file(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!("forge-client-runner-{name}-{}-{id}.body", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn assert_sync_headers(headers: &HeaderMap, expect_rules_hash: Option<&str>) {
        let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or_default();
        assert_eq!(auth, "Bearer dev-token-1");
        match expect_rules_hash {
            Some(expected) => {
                let got = headers.get("x-forge-rules-hash").and_then(|v| v.to_str().ok()).unwrap_or_default();
                assert_eq!(got, expected, "该端点在文档「六个口」名单里，必须带 X-Forge-Rules-Hash");
            }
            None => {
                assert!(headers.get("x-forge-rules-hash").is_none(), "该端点不在文档「六个口」名单里，不应该带 X-Forge-Rules-Hash");
            }
        }
    }

    #[tokio::test]
    async fn workspace_init_does_not_send_rules_hash_header() {
        let router = Router::new().route(
            "/v1/sync/{project}/workspace-init",
            put(|Path(project): Path<String>, headers: HeaderMap, Json(_body): Json<serde_json::Value>| async move {
                assert_eq!(project, "acme-app");
                assert_sync_headers(&headers, None);
                Json(serde_json::json!({"syncRulesHash": "sha256:abc", "manifestVersion": 1, "rebuilt": true}))
            }),
        );
        let base = spawn(router).await;
        let client = RunnerClient::new(base);

        let req: WorkspaceInitRequest = serde_json::from_value(serde_json::json!({
            "syncRules": {"exclude": [".git/"]}, "syncRulesHash": "sha256:abc"
        }))
        .expect("构造测试用 WorkspaceInitRequest 失败");
        let resp = client.workspace_init("dev-token-1", "acme-app", req).await.expect("请求不应失败").expect("应该成功");
        assert!(resp.rebuilt);
        assert_eq!(resp.manifest_version, 1);
    }

    #[tokio::test]
    async fn workspace_init_with_pods_sends_cache_extension_and_decodes_hit() {
        let router = Router::new().route(
            "/v1/sync/{project}/workspace-init",
            put(|Json(body): Json<serde_json::Value>| async move {
                assert_eq!(body["podsCache"]["podfileLockSha256"], "a".repeat(64));
                assert_eq!(body["podsCache"]["podfileChecksum"], "checksum-1");
                assert_eq!(body["podsCache"]["podsPath"], "acme_iOS/Pods");
                Json(serde_json::json!({
                    "syncRulesHash": "sha256:abc",
                    "manifestVersion": 2,
                    "rebuilt": true,
                    "podsCache": {"hit": true}
                }))
            }),
        );
        let base = spawn(router).await;
        let client = RunnerClient::new(base);
        let req: WorkspaceInitRequest = serde_json::from_value(serde_json::json!({
            "syncRules": {"exclude": [".git/"]},
            "syncRulesHash": "sha256:abc"
        }))
        .unwrap();
        let pods = PodsCacheRequest {
            podfile_lock_sha256: "a".repeat(64),
            podfile_checksum: "checksum-1".to_string(),
            pods_path: "acme_iOS/Pods".to_string(),
        };
        let response = client
            .workspace_init_with_pods("dev-token-1", "acme-app", req, Some(pods))
            .await
            .expect("请求不应失败")
            .expect("应该成功");
        assert!(response.pods_cache.unwrap().hit);
        assert_eq!(response.base.manifest_version, 2);
    }

    #[tokio::test]
    async fn manifest_version_and_manifest_send_rules_hash_header() {
        let router = Router::new()
            .route(
                "/v1/sync/{project}/manifest/version",
                get(move |headers: HeaderMap| async move {
                    assert_sync_headers(&headers, Some("sha256:abc"));
                    Json(serde_json::json!({"manifestVersion": 7}))
                }),
            )
            .route(
                "/v1/sync/{project}/manifest",
                get(move |headers: HeaderMap| async move {
                    assert_sync_headers(&headers, Some("sha256:abc"));
                    Json(serde_json::json!({"manifestVersion": 7, "entries": []}))
                }),
            );
        let base = spawn(router).await;
        let client = RunnerClient::new(base);

        let version = client.manifest_version("dev-token-1", "acme-app", "sha256:abc").await.expect("请求不应失败").expect("应该成功");
        assert_eq!(version.manifest_version, 7);

        let manifest = client.manifest("dev-token-1", "acme-app", "sha256:abc").await.expect("请求不应失败").expect("应该成功");
        assert_eq!(manifest.manifest_version, 7);
        assert!(manifest.entries.is_empty());
    }

    /// changeset 是唯一的 multipart 端点——这条直接解析服务端收到的 `meta`/`files` 两个 part，
    /// 且 files 从 `BodySource::File` 走 reqwest stream；验证文件路径没有在 HTTP adapter 被整读成
    /// `Vec` 后改变 wire 内容，不能只看响应码就当过关。
    #[tokio::test]
    async fn changeset_uploads_meta_and_files_as_multipart_parts() {
        let router = Router::new().route(
            "/v1/sync/{project}/changeset",
            post(|headers: HeaderMap, mut multipart: Multipart| async move {
                assert_sync_headers(&headers, Some("sha256:abc"));
                let mut meta_json: Option<serde_json::Value> = None;
                let mut files_bytes: Option<Vec<u8>> = None;
                while let Some(field) = multipart.next_field().await.expect("解析 multipart part 失败") {
                    match field.name().unwrap_or_default() {
                        "meta" => {
                            let bytes = field.bytes().await.expect("读取 meta part 失败");
                            meta_json = Some(serde_json::from_slice(&bytes).expect("meta part 不是合法 JSON"));
                        }
                        "files" => {
                            files_bytes = Some(field.bytes().await.expect("读取 files part 失败").to_vec());
                        }
                        other => panic!("意料之外的 multipart part: {other}"),
                    }
                }
                let meta = meta_json.expect("缺少 meta part");
                assert_eq!(meta.get("baseVersion").and_then(|v| v.as_u64()), Some(7));
                assert_eq!(files_bytes.expect("缺少 files part"), b"fake-tar-bytes".to_vec());
                Json(serde_json::json!({"manifestVersion": 8}))
            }),
        );
        let base = spawn(router).await;
        let client = RunnerClient::new(base);

        let meta: ChangesetMeta = serde_json::from_value(serde_json::json!({
            "baseVersion": 7,
            "upserts": [{"kind": "file", "path": "main/src/Foo.kt", "mtimeMs": 1, "size": 4, "mode": 420, "sha256": "a".repeat(64)}],
            "deletes": []
        }))
        .expect("构造测试用 ChangesetMeta 失败");
        let tar_bytes = b"fake-tar-bytes";
        let tar_path = temp_body_file("changeset-stream", tar_bytes);
        let resp = client
            .changeset_source(
                "dev-token-1",
                "acme-app",
                "sha256:abc",
                meta,
                BodySource::file(tar_path.clone(), tar_bytes.len() as u64),
            )
            .await
            .expect("请求不应失败")
            .expect("应该成功");
        assert_eq!(resp.manifest_version, 8);
        std::fs::remove_file(tar_path).unwrap();
    }

    /// 【fix②修复②复核缺口：mutation③ HTTP 那一半】`RunnerClient::changeset` 里的
    /// `serde_json::to_vec(&meta)` 是这条协议链路唯一的"写"入口——如果它（或将来任何改动）
    /// 让发出去的 JSON 丢了 `kind` 字段，那就是**完全退回 v0.10.0 之前的行为，这次修复等于
    /// 白做**：runner 侧的兼容规则再宽容也没用，因为它只解决"读到没有 kind 的老数据"，不解决
    /// "新 client 本该写 kind 却没写"。这条测试直接解析服务端**真实收到**的 multipart meta
    /// part（不是自己重新构造一份去对比，那样测的是测试代码本身，不是真实发生的序列化），
    /// 对 File 和 Symlink 两个变体分别断言 `kind` 都在——覆盖两个变体是因为一个只处理
    /// File 分支的 bug（比如手写了一段"拼 JSON 时漏了 symlink 分支的 kind"）不会被只测
    /// File 的用例挡住。
    #[tokio::test]
    async fn changeset_serializes_upserts_with_kind_tag_preserved_for_both_variants() {
        let router = Router::new().route(
            "/v1/sync/{project}/changeset",
            post(|mut multipart: Multipart| async move {
                let mut meta_json: Option<serde_json::Value> = None;
                while let Some(field) = multipart.next_field().await.expect("解析 multipart part 失败") {
                    if field.name() == Some("meta") {
                        let bytes = field.bytes().await.expect("读取 meta part 失败");
                        meta_json = Some(serde_json::from_slice(&bytes).expect("meta part 不是合法 JSON"));
                    }
                }
                let meta = meta_json.expect("缺少 meta part");
                // 【fix2-reviewer 收口建议 #4】不只挑 kind 字段比较——做完整 JSON 精确等值，
                // 防止一个"kind 字段对了、但顺手改坏了别的字段"的变异蒙混过关。
                assert_eq!(
                    meta["upserts"],
                    serde_json::json!([
                        {"kind": "file", "path": "a.txt", "mtimeMs": 1, "size": 1, "mode": 420, "sha256": "a".repeat(64)},
                        {"kind": "symlink", "path": "b.txt", "linkTarget": "a.txt"},
                    ]),
                    "序列化后的 upserts 必须跟构造时的输入逐字段精确一致（含 kind），实际: {meta:?}"
                );
                Json(serde_json::json!({"manifestVersion": 1}))
            }),
        );
        let base = spawn(router).await;
        let client = RunnerClient::new(base);

        let meta: ChangesetMeta = serde_json::from_value(serde_json::json!({
            "baseVersion": 0,
            "upserts": [
                {"kind": "file", "path": "a.txt", "mtimeMs": 1, "size": 1, "mode": 420, "sha256": "a".repeat(64)},
                {"kind": "symlink", "path": "b.txt", "linkTarget": "a.txt"},
            ],
            "deletes": []
        }))
        .expect("构造测试用 ChangesetMeta 失败");
        let resp = client.changeset("dev-token-1", "proj", "sha256:x", meta, b"tar".to_vec()).await.expect("请求不应失败").expect("应该成功");
        assert_eq!(resp.manifest_version, 1);
    }

    #[tokio::test]
    async fn full_source_file_streams_raw_tar_body_with_content_type_and_optional_zstd_encoding() {
        let router = Router::new().route(
            "/v1/sync/{project}/full",
            post(|headers: HeaderMap, body: axum::body::Bytes| async move {
                assert_sync_headers(&headers, Some("sha256:abc"));
                assert_eq!(headers.get("content-type").and_then(|v| v.to_str().ok()), Some("application/x-tar"));
                assert_eq!(headers.get("content-encoding").and_then(|v| v.to_str().ok()), Some("zstd"));
                assert_eq!(body.as_ref(), b"fake-full-tar");
                Json(serde_json::json!({"manifestVersion": 9}))
            }),
        );
        let base = spawn(router).await;
        let client = RunnerClient::new(base);

        let tar_bytes = b"fake-full-tar";
        let tar_path = temp_body_file("full-stream", tar_bytes);
        let resp = client
            .full_source(
                "dev-token-1",
                "acme-app",
                "sha256:abc",
                BodySource::file(tar_path.clone(), tar_bytes.len() as u64),
                true,
            )
            .await
            .expect("请求不应失败")
            .expect("应该成功");
        assert_eq!(resp.manifest_version, 9);
        std::fs::remove_file(tar_path).unwrap();
    }

    #[tokio::test]
    async fn reserve_and_git_refs_do_not_send_rules_hash_header() {
        let router = Router::new()
            .route(
                "/v1/sync/{project}/reserve",
                post(|headers: HeaderMap, Json(_body): Json<serde_json::Value>| async move {
                    assert_sync_headers(&headers, None);
                    Json(serde_json::json!({"reservationId": "rsv_1", "manifestVersion": 7, "expiresAt": 1_700_000_000_u64}))
                }),
            )
            .route(
                "/v1/sync/{project}/git/refs",
                get(move |headers: HeaderMap| async move {
                    assert_sync_headers(&headers, None);
                    Json(serde_json::json!({"refs": {"refs/forge/dev_x": "cccd3a8"}}))
                }),
            );
        let base = spawn(router).await;
        let client = RunnerClient::new(base);

        let reserve_req: ReserveRequest = serde_json::from_value(serde_json::json!({"jobId": "job_test1", "jobSecret": "secret1", "manifestVersion": 7}))
            .expect("构造测试用 ReserveRequest 失败");
        let reserve = client.reserve("dev-token-1", "acme-app", reserve_req).await.expect("请求不应失败").expect("应该成功");
        assert_eq!(reserve.reservation_id.as_str(), "rsv_1");

        let refs = client.git_refs("dev-token-1", "acme-app").await.expect("请求不应失败").expect("应该成功");
        assert_eq!(refs.refs.get("refs/forge/dev_x").map(String::as_str), Some("cccd3a8"));
    }

    fn temp_bundle_file(name: &str, content: &[u8]) -> std::path::PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!("forge-client-test-runner-{name}-{}-{id}.bundle", std::process::id()));
        std::fs::write(&path, content).expect("写入测试用 bundle 文件失败");
        path
    }

    #[tokio::test]
    async fn git_bundle_sends_raw_octet_stream_body_and_git_base_sends_json() {
        let router = Router::new()
            .route(
                "/v1/sync/{project}/git-bundle",
                post(|headers: HeaderMap, body: axum::body::Bytes| async move {
                    assert_sync_headers(&headers, Some("sha256:abc"));
                    assert_eq!(headers.get("content-type").and_then(|v| v.to_str().ok()), Some("application/octet-stream"));
                    // #29：流式发送前显式带上 Content-Length（从本地文件大小算出来的，
                    // 不是靠 chunked 编码隐式传输）——服务端能提前从头部知道整个 body 有
                    // 多大，不用等流读完才发现。
                    assert_eq!(headers.get("content-length").and_then(|v| v.to_str().ok()), Some("17"));
                    assert_eq!(body.as_ref(), b"fake-bundle-bytes");
                    Json(serde_json::json!({"applied": true, "tip": "cccd3a8"}))
                }),
            )
            .route(
                "/v1/sync/{project}/git-base",
                post(|headers: HeaderMap, Json(body): Json<serde_json::Value>| async move {
                    assert_sync_headers(&headers, Some("sha256:abc"));
                    assert_eq!(body.get("baseCommit").and_then(|v| v.as_str()), Some("cccd3a8"));
                    Json(serde_json::json!({"manifestVersion": 10}))
                }),
            );
        let base = spawn(router).await;
        let client = RunnerClient::new(base);

        let bundle_path = temp_bundle_file("basic", b"fake-bundle-bytes");
        let bundle = client.git_bundle("dev-token-1", "acme-app", "sha256:abc", &bundle_path).await.expect("请求不应失败").expect("应该成功");
        assert!(bundle.applied);
        assert_eq!(bundle.tip, "cccd3a8");
        let _ = std::fs::remove_file(&bundle_path);

        let git_base_req: GitBaseRequest = serde_json::from_value(serde_json::json!({"baseCommit": "cccd3a8"})).expect("构造测试用 GitBaseRequest 失败");
        let base_resp = client.git_base("dev-token-1", "acme-app", "sha256:abc", git_base_req).await.expect("请求不应失败").expect("应该成功");
        assert_eq!(base_resp.manifest_version, 10);
    }

    /// #29 核心回归：body 太大导致服务端提前中止连接时，client 侧必须得到一个明确指出
    /// "太大了"的错误，而不是裸系统/连接错误。
    ///
    /// 【怎么在测试里可靠复现"服务端中途拒绝"，不依赖真的传几个 GiB】踩过一次坑：最初用
    /// axum 起了个不读 body、直接返回响应的 handler，实测发现对几 MB 量级的 body，client
    /// 那边整个写入过程在 `.send()` 报错之前就已经全部进了本地内核 socket 缓冲区——
    /// 从 reqwest 的视角看这次请求"发送成功"，正常收到了响应，根本没有触发到我们要测的
    /// `.send()` 失败分支。改成起一个裸 `TcpListener`：只读到请求头的 `\r\n\r\n` 就直接
    /// `drop` 掉这条连接——socket 接收缓冲区里还有大量未读的请求体数据时被关闭，操作系统
    /// 会用 RST（不是优雅 FIN）中止连接，客户端这边还在写的请求体会直接失败。这跟服务端用
    /// `axum::body::to_bytes(body, limit)` 读到 limit 就中止是同一类"body 还没发完，对端
    /// 就不再收了"的失败模式，不需要真的构造一个超过 `max_sync_bytes` 的巨大文件。
    #[tokio::test]
    async fn git_bundle_gives_a_clear_error_when_server_rejects_mid_stream_instead_of_a_raw_os_error() {
        use tokio::io::AsyncReadExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口失败");
        let addr = listener.local_addr().expect("读取本地地址失败");
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    match socket.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                    }
                }
                // 只读了请求头就直接 drop——不发任何响应、不读 body 剩余部分，逼出
                // RST 式的中止关闭。
                drop(socket);
            }
        });

        let client = RunnerClient::new(format!("http://{addr}"));
        // 32MiB：远超本地 loopback 默认的内核 socket 缓冲区量级（通常几百 KB 到几 MB），
        // 确保服务端关闭连接的那一刻，client 这边确实还在写，不会因为整个 body 早就进了
        // 内核缓冲区而"假装成功"。
        let big_content = vec![b'x'; 32 * 1024 * 1024];
        let bundle_path = temp_bundle_file("too-large", &big_content);

        let result = client.git_bundle("dev-token-1", "acme-app", "sha256:abc", &bundle_path).await;
        let _ = std::fs::remove_file(&bundle_path);

        let err = result.expect_err("服务端中途断连时，git_bundle 应该返回 Err，不是 Ok(Rejected)");
        let message = format!("{err:#}");
        assert!(
            message.contains("单次同步上限") || message.contains("max_sync_bytes"),
            "错误信息必须明确指向体积超限这个最可能的原因，不能是裸系统/连接错误，实际: {message}"
        );
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
    }

    fn temp_dest(name: &str) -> std::path::PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::env::temp_dir().join(format!("forge-client-test-download-{name}-{}-{id}", std::process::id())).join("app.apk")
    }

    #[tokio::test]
    async fn download_artifact_writes_file_and_verifies_sha256_when_it_matches() {
        let content = b"fake-apk-bytes-content";
        let router = Router::new().route(
            "/v1/jobs/{id}/artifacts/{index}",
            get(move |headers: HeaderMap| async move {
                assert_eq!(headers.get("x-forge-job-secret").and_then(|v| v.to_str().ok()), Some("js_correct"));
                content.to_vec()
            }),
        );
        let base = spawn(router).await;
        let client = RunnerClient::new(base);
        let dest = temp_dest("success");

        let result = client.download_artifact("job_test1", "js_correct", 0, &dest, &sha256_hex(content)).await.expect("请求不应失败");
        assert!(result.is_ok(), "sha256 匹配时应该成功: {result:?}");
        assert_eq!(tokio::fs::read(&dest).await.unwrap(), content);

        let _ = tokio::fs::remove_dir_all(dest.parent().unwrap()).await;
    }

    #[tokio::test]
    async fn download_artifact_deletes_file_and_errors_when_sha256_mismatches() {
        let content = b"fake-apk-bytes-content";
        let router = Router::new().route("/v1/jobs/{id}/artifacts/{index}", get(move || async move { content.to_vec() }));
        let base = spawn(router).await;
        let client = RunnerClient::new(base);
        let dest = temp_dest("mismatch");

        let result = client.download_artifact("job_test1", "js_correct", 0, &dest, "0000000000000000000000000000000000000000000000000000000000000000").await;
        assert!(result.is_err(), "sha256 不匹配时应该是 Err（这是完整性问题，不是业务拒绝），实际: {result:?}");
        assert!(!dest.exists(), "sha256 校验失败后不应该留下一份内容不可信的文件");

        let _ = tokio::fs::remove_dir_all(dest.parent().unwrap()).await;
    }

    /// 【2026-08-28 tmp+rename 改造后重写】原来测的"sha256 不匹配时清理本地文件失败、消息
    /// 仍声称已删除"——那个前提（预先建好 dest、`File::create(dest)` 只 truncate 不需要
    /// 目录写权限）在 tmp+rename 下已构造不出来：tmp 是新文件名，目录不可写时
    /// `File::create(tmp)` 直接失败，根本到不了校验/清理那一步。诚实度性质本身没丢，由
    /// `transport.rs::stage_via_tmp_cleanup_failure_is_reflected_in_error_not_silently_dropped`
    /// 在 stage_via_tmp 层直接锁定。这条重写后守的是新前提下的相邻性质：**tmp 都建不出来
    /// 时，dest 上的旧产物必须原封不动**，错误消息如实指向创建失败、不声称任何删除。
    #[cfg(unix)]
    #[tokio::test]
    async fn download_artifact_fails_cleanly_when_tmp_cannot_be_created() {
        use std::os::unix::fs::PermissionsExt;
        let content = b"fake-apk-bytes-content";
        let router = Router::new().route("/v1/jobs/{id}/artifacts/{index}", get(move || async move { content.to_vec() }));
        let base = spawn(router).await;
        let client = RunnerClient::new(base);
        let dest = temp_dest("tmp-create-fails");
        let parent = dest.parent().unwrap().to_path_buf();
        tokio::fs::create_dir_all(&parent).await.unwrap();
        std::fs::write(&dest, b"old verified artifact").unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o555)).unwrap();

        // ⚠️ 探针实测前提（同原测试的纪律）：root 绕过目录写权限时跳过，不硬造失败。
        let probe = parent.join(".perm-probe");
        if std::fs::write(&probe, b"").is_ok() {
            let _ = std::fs::remove_file(&probe);
            std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
            let _ = std::fs::remove_dir_all(&parent);
            eprintln!(
                "跳过 download_artifact_fails_cleanly_when_tmp_cannot_be_created：\
                 当前环境下 0o555 的目录仍然可写（以 root 运行，或文件系统忽略权限位）。"
            );
            return;
        }

        let result = client
            .download_artifact("job_test1", "js_correct", 0, &dest, "0000000000000000000000000000000000000000000000000000000000000000")
            .await;

        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();

        let err = result.expect_err("目录不可写时创建 tmp 应该失败");
        let msg = err.to_string();
        assert!(msg.contains("创建产物文件失败"), "错误应指向创建临时文件失败，实际: {msg}");
        assert!(!msg.contains("已删除"), "什么都没删成，消息不该声称删除，实际: {msg}");
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            b"old verified artifact",
            "下载在任何阶段失败都不能动 dest 上的旧产物"
        );

        let _ = tokio::fs::remove_dir_all(dest.parent().unwrap()).await;
    }

    /// 【2026-08-28 0 字节产物事故回归，HTTP 路径】响应体中途断流：dest 上已验证完好的
    /// 旧产物必须原封不动、目录无 tmp 残留。修复前 `File::create(dest)` 先截断，流一断
    /// 旧产物就没了。反证：把 stage_via_tmp 改回直接写 dest，这条必失败。
    #[tokio::test]
    async fn download_artifact_midstream_failure_preserves_existing_dest_and_leaves_no_tmp() {
        let router = Router::new().route(
            "/v1/jobs/{id}/artifacts/{index}",
            get(|| async {
                axum::response::Response::new(axum::body::Body::from_stream(
                    futures_util::stream::iter(vec![
                        Ok::<axum::body::Bytes, std::io::Error>(axum::body::Bytes::from_static(b"partial bytes ")),
                        Err(std::io::Error::new(std::io::ErrorKind::ConnectionReset, "connection reset mid-body")),
                    ]),
                ))
            }),
        );
        let base = spawn(router).await;
        let client = RunnerClient::new(base);
        let dest = temp_dest("midstream-preserve");
        let parent = dest.parent().unwrap().to_path_buf();
        tokio::fs::create_dir_all(&parent).await.unwrap();
        std::fs::write(&dest, b"old verified artifact").unwrap();

        let result = client.download_artifact("job_test1", "js_correct", 0, &dest, "irrelevant").await;
        assert!(result.is_err(), "流中断应该是 Err（infra），实际: {result:?}");
        assert_eq!(
            tokio::fs::read(&dest).await.unwrap(),
            b"old verified artifact",
            "断流的下载不能把 dest 上的旧产物清零——0 字节事故的核心断言"
        );
        let leftovers: Vec<String> = std::fs::read_dir(&parent)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(leftovers, vec!["app.apk".to_string()], "失败后目录应只剩旧产物，无 tmp 残留，实际: {leftovers:?}");

        let _ = tokio::fs::remove_dir_all(&parent).await;
    }

    /// 同上的 dest 不存在变体：失败的下载不该凭空造出一个 0 字节文件。
    #[tokio::test]
    async fn download_artifact_midstream_failure_leaves_no_file_when_dest_absent() {
        let router = Router::new().route(
            "/v1/jobs/{id}/artifacts/{index}",
            get(|| async {
                axum::response::Response::new(axum::body::Body::from_stream(
                    futures_util::stream::iter(vec![
                        Ok::<axum::body::Bytes, std::io::Error>(axum::body::Bytes::from_static(b"partial bytes ")),
                        Err(std::io::Error::new(std::io::ErrorKind::ConnectionReset, "connection reset mid-body")),
                    ]),
                ))
            }),
        );
        let base = spawn(router).await;
        let client = RunnerClient::new(base);
        let dest = temp_dest("midstream-absent");
        // 预建目录（真实场景里 pull.rs 在 execute 前总是先建好 outputs/）；同时让下面的
        // "目录无残留"断言有固定的检查对象——连接在响应头阶段就被 reset 时，失败发生在
        // stage_via_tmp 之前，目录不会由下载方创建。
        let parent = dest.parent().unwrap().to_path_buf();
        tokio::fs::create_dir_all(&parent).await.unwrap();

        let result = client.download_artifact("job_test1", "js_correct", 0, &dest, "irrelevant").await;
        assert!(result.is_err(), "流中断应该是 Err（infra），实际: {result:?}");
        assert!(!dest.exists(), "失败的下载不应该创建 dest（更不该是 0 字节的 dest）");
        let leftovers: Vec<String> = std::fs::read_dir(&parent)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(leftovers.is_empty(), "目录应保持空，无 tmp 残留，实际: {leftovers:?}");

        let _ = tokio::fs::remove_dir_all(&parent).await;
    }

    #[tokio::test]
    async fn download_artifact_passes_through_404_artifact_gone_as_rejected() {
        let router = Router::new().route(
            "/v1/jobs/{id}/artifacts/{index}",
            get(|| async move { (axum::http::StatusCode::NOT_FOUND, Json(serde_json::json!({"error": "gone", "code": "ARTIFACT_GONE"}))) }),
        );
        let base = spawn(router).await;
        let client = RunnerClient::new(base);
        let dest = temp_dest("gone");

        let result = client.download_artifact("job_test1", "js_correct", 0, &dest, "irrelevant").await.expect("请求本身不应失败（连接是正常的，是对端明确拒绝）");
        match result {
            Err(rejected) => {
                assert_eq!(rejected.http_status, Some(404));
                assert_eq!(rejected.code.as_deref(), Some("ARTIFACT_GONE"));
            }
            Ok(_) => panic!("404 应该分类成 Ok(Err(Rejected))"),
        }
        assert!(!dest.exists(), "被拒绝的请求不应该创建目标文件");
    }

    // ── #57：`fetch_artifact_range`——team-lead 点名的陷阱防护测试 ────────────────

    #[tokio::test]
    async fn fetch_artifact_range_returns_partial_with_exact_bytes_when_server_honors_206() {
        let content = b"0123456789ABCDEFGHIJ"; // 20 字节
        let router = Router::new().route(
            "/v1/jobs/{id}/artifacts/{index}",
            get(move |headers: HeaderMap| async move {
                assert_eq!(headers.get("range").and_then(|v| v.to_str().ok()), Some("bytes=5-9"));
                (
                    axum::http::StatusCode::PARTIAL_CONTENT,
                    [(axum::http::header::CONTENT_RANGE, "bytes 5-9/20")],
                    content[5..10].to_vec(),
                )
            }),
        );
        let base = spawn(router).await;
        let client = RunnerClient::new(base);

        let result = client.fetch_artifact_range("job1", "js_correct", 0, 5, 9).await.expect("请求不应失败").expect("应该成功");
        assert_eq!(result, RangeFetch::Partial { bytes: content[5..10].to_vec(), total_size: 20 });
    }

    /// **团队长点名的核心陷阱**：runner 不理解/不支持这次 Range 请求，按 RFC 7233 允许的
    /// 方式退化成整份 `200` 返回——如果调用方不检查状态码、直接把这个 body 当成"我请求的
    /// 那 5 个字节"用，会把整份文件错误地拼进组装结果的一个条目位置。必须识别成
    /// `Unsupported`，绝不能把这个 body 当作合法分片交给调用方。
    #[tokio::test]
    async fn fetch_artifact_range_returns_unsupported_when_server_ignores_range_and_sends_200() {
        let content = b"this-is-the-entire-file-not-a-slice-of-it-at-all";
        let router = Router::new().route("/v1/jobs/{id}/artifacts/{index}", get(move || async move { content.to_vec() }));
        let base = spawn(router).await;
        let client = RunnerClient::new(base);

        let result = client.fetch_artifact_range("job1", "js_correct", 0, 5, 9).await.expect("请求不应失败").expect("不应该是 Rejected");
        assert_eq!(result, RangeFetch::Unsupported, "200 全量响应必须被识别成不支持 Range，不能当成分片使用");
    }

    /// 同样的陷阱，换一种表现形式：状态码确实是 206，但 `Content-Range` 声明的范围跟我们
    /// 请求的不一致——同样不可信，不能因为"状态码对了"就放松警惕。
    #[tokio::test]
    async fn fetch_artifact_range_returns_unsupported_when_content_range_does_not_match_request() {
        let router = Router::new().route(
            "/v1/jobs/{id}/artifacts/{index}",
            get(|| async move {
                // 声称的范围（0-19）跟请求的（5-9）对不上。
                (axum::http::StatusCode::PARTIAL_CONTENT, [(axum::http::header::CONTENT_RANGE, "bytes 0-19/20")], b"0123456789ABCDEFGHIJ".to_vec())
            }),
        );
        let base = spawn(router).await;
        let client = RunnerClient::new(base);

        let result = client.fetch_artifact_range("job1", "js_correct", 0, 5, 9).await.expect("请求不应失败").expect("不应该是 Rejected");
        assert_eq!(result, RangeFetch::Unsupported, "Content-Range 跟请求范围不符必须判定不可信");
    }

    /// 206 但压根没带 `Content-Range` 头——协议上说不通，同样不可信。
    #[tokio::test]
    async fn fetch_artifact_range_returns_unsupported_when_206_has_no_content_range_header() {
        let router = Router::new().route("/v1/jobs/{id}/artifacts/{index}", get(|| async move { (axum::http::StatusCode::PARTIAL_CONTENT, b"whatever".to_vec()) }));
        let base = spawn(router).await;
        let client = RunnerClient::new(base);

        let result = client.fetch_artifact_range("job1", "js_correct", 0, 5, 9).await.expect("请求不应失败").expect("不应该是 Rejected");
        assert_eq!(result, RangeFetch::Unsupported);
    }

    #[tokio::test]
    async fn fetch_artifact_range_passes_through_rejection_unchanged() {
        let router = Router::new().route(
            "/v1/jobs/{id}/artifacts/{index}",
            get(|| async move { (axum::http::StatusCode::UNAUTHORIZED, Json(serde_json::json!({"error": "bad secret", "code": "BAD_JOB_SECRET"}))) }),
        );
        let base = spawn(router).await;
        let client = RunnerClient::new(base);

        let result = client.fetch_artifact_range("job1", "js_wrong", 0, 5, 9).await.expect("请求本身不应失败");
        match result {
            Err(rejected) => assert_eq!(rejected.code.as_deref(), Some("BAD_JOB_SECRET")),
            Ok(_) => panic!("401 应该分类成 Ok(Err(Rejected))"),
        }
    }

    /// D 档 T17 反证：HttpRunnerTransport 必须把 `device_token`/`job_secret` 自动注入——
    /// 撤销注入逻辑，这些 header 就消失、mock 返回 401、测试失败。这是「调用方不再到处传
    /// token/secret」这条核心验收的直接钉死。
    #[tokio::test]
    async fn http_transport_injects_device_token_and_job_secret() {
        use crate::network::transport::RunnerTransport as _;

        let router = Router::new()
            .route(
                "/v1/sync/{project}/workspace-init",
                axum::routing::put(|headers: axum::http::HeaderMap, axum::Json(_): axum::Json<serde_json::Value>| async move {
                    match headers.get("authorization").and_then(|v| v.to_str().ok()) {
                        Some("Bearer dev-token-1") => (axum::http::StatusCode::OK, axum::Json(serde_json::json!({"syncRulesHash": "sha256:abc", "manifestVersion": 1, "rebuilt": false}))),
                        _ => (axum::http::StatusCode::UNAUTHORIZED, axum::Json(serde_json::json!({"error": "bad", "code": "BAD_TOKEN"}))),
                    }
                }),
            )
            .route(
                "/v1/jobs/{id}/artifacts/{index}",
                axum::routing::get(|headers: axum::http::HeaderMap| async move {
                    match headers.get("x-forge-job-secret").and_then(|v| v.to_str().ok()) {
                        Some("js_test") => (axum::http::StatusCode::OK, axum::body::Body::from(b"artifact-bytes".to_vec())),
                        _ => (axum::http::StatusCode::UNAUTHORIZED, axum::body::Body::from(b"unauthorized".to_vec())),
                    }
                }),
            );
        let base = spawn(router).await;
        let transport = HttpRunnerTransport::new(base, "run_test", "dev-token-1", Some("js_test".to_string()));

        // device_token 自动注入（workspace_init 走 bearer）。
        let init: forge_proto::generated::workspace_init_request::WorkspaceInitRequest =
            serde_json::from_value(serde_json::json!({"syncRules": {"exclude": [".git/"]}, "syncRulesHash": "sha256:abc"})).unwrap();
        let resp = transport.workspace_init("proj", init).await.expect("请求不应失败").expect("应成功");
        assert_eq!(resp.manifest_version, 1);

        // job_secret 自动注入（download_artifact 走 X-Forge-Job-Secret）。
        let dest = std::env::temp_dir().join("http-transport-artifact.bin");
        // 顺带钉住 HTTP 路径的进度接线：mock 端点固定回 `b"artifact-bytes"`（14 字节），
        // chunk 循环必须把它**逐字节**累加进调用方给的计数器。撤掉那行 `fetch_add` 这条就红。
        let received = std::sync::atomic::AtomicU64::new(0);
        let result = transport
            .download_artifact("job1", 0, Some(&received), &dest, "6521df166eb07efaf36eba5b6bedefd9d6a252e9c80bab1c99653700ec71473c")
            .await;
        assert!(result.is_ok(), "download_artifact 应因 job_secret 注入正确而成功，实际 {result:?}");
        assert_eq!(
            received.load(std::sync::atomic::Ordering::Relaxed),
            b"artifact-bytes".len() as u64,
            "HTTP 路径必须把收到的 chunk 字节累加进进度计数器"
        );
        let _ = std::fs::remove_file(&dest);
    }
}
