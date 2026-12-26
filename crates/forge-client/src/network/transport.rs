//! D 档 T16/T18：`RunnerTransport` 抽象 + `BodySource`（13-03 §8）+ `IrohRunnerTransport`（§10）。
//!
//! 为什么先抽象再接线（13-03 §8.1）：现有同步算法直接依赖具体 `RunnerClient` 方法，若 Iroh
//! 再复制一份 `sync_inline_iroh`，workspace-init / git-first / full threshold / changeset /
//! reserve / artifact hash 这些语义会立即出现两份。所以先定 trait，业务只依赖 trait，
//! HTTP（T17）与 Iroh（T18）各自实现。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, anyhow};
use async_trait::async_trait;
use forge_proto::artifact_encoding::ArtifactEncoding;
use forge_proto::cas_sync::{ChangesetMetaWire, ChangesetResponseWire};
use forge_proto::data_plane::{DataOperation, LogStreamFrame};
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
use forge_proto::plugin_runtime::{IROH_INLINE_PLUGIN_RUNTIME_THRESHOLD_BYTES, PluginRuntimeWire};
use forge_proto::pods_cache::{PodsCacheRequest, WorkspaceInitRequestWire, WorkspaceInitResponseWire};
use serde::Serialize;

use crate::api::Rejected;
use crate::network::session::{IrohSession, NetworkPathSource};
use crate::sync::progress::ByteMeter;

/// 传输实现种类（13-03 §11.1 用它判断「relay 只在 HTTP transport 启用」）。T17 落 HTTP、
/// T18 落 Iroh。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportKind {
    Http,
    Iroh,
}

/// 请求体抽象（13-03 §8.2）：避免 Iroh/HTTP 把大 bundle 整读进内存。`Bytes` 用于已经打包好
/// 的字节（changeset tar、小全量）；`File` 用于磁盘上的大文件（git bundle、大全量），`length`
/// 供 HTTP 侧 `Content-Length` 用（不必再 stat 一次）。
#[derive(Debug)]
pub enum BodySource {
    Bytes(Vec<u8>),
    File {
        path: PathBuf,
        length: u64,
        meter: Option<Arc<ByteMeter>>,
    },
}

impl BodySource {
    pub fn file(path: impl Into<PathBuf>, length: u64) -> Self {
        Self::File { path: path.into(), length, meter: None }
    }

    pub(crate) fn with_optional_meter(self, meter: Option<Arc<ByteMeter>>) -> Self {
        match self {
            Self::File { path, length, .. } => Self::File { path, length, meter },
            Self::Bytes(bytes) => Self::Bytes(bytes),
        }
    }
}

/// `full` 的内容编码（13-03 §8.2 引用了这个类型但未定义，此处按现有 HTTP 语义落定）：现有
/// `full` 的 `compressed: bool` 映射到 `Content-Encoding: zstd` 头，非压缩就是无编码（identity）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentEncoding {
    Identity,
    Zstd,
}

/// 日志流 sink（13-03 §8.2 的 `stream_logs` 引用了 `LogSink` 但未定义，此处按 13-01 §8.1 的
/// `LogStreamFrame` 落定）。Iroh 数据面 `job.logs` 逐帧发 `LogStreamFrame`，sink 逐帧收；
/// 实现方（T19/T22）负责把它们接回「重连续传 + 终态回放」的日志消费逻辑。
#[async_trait]
pub trait LogSink: Send {
    async fn on_frame(&mut self, frame: LogStreamFrame) -> anyhow::Result<()>;
}

/// workspace-init 的结果：保留既有响应，同时带回本次 Pods 缓存是否命中及 Runner 对 CAS / 插件 shim 的支持宣告。
#[derive(Debug)]
pub struct WorkspaceInitResult {
    pub response: WorkspaceInitResponse,
    pub pods_cache_hit: Option<bool>,
    pub cas_sync_supported: Option<bool>,
    pub plugin_shims_supported: Option<bool>,
}

pub(crate) fn into_workspace_init_result(wire: WorkspaceInitResponseWire) -> WorkspaceInitResult {
    WorkspaceInitResult {
        response: wire.base,
        pods_cache_hit: wire.pods_cache.map(|result| result.hit),
        cas_sync_supported: wire.cas_sync_supported,
        plugin_shims_supported: wire.plugin_shims_supported,
    }
}

/// transport-neutral 的 runner 操作面（13-03 §8.2）。业务（sync/git/pull 编排）只依赖这个
/// trait，不依赖具体 HTTP / Iroh 实现；`project_token` / `job_secret` 由适配器自动注入，
/// 调用方不再到处传（13-03 §8.3）。
///
/// 返回类型是两层 `Result`：外层是「请求本身失败」（网络/5xx，`Err`），内层是「对端给了确定
/// 判断」（4xx 或数据面错误，`Ok(Err(Rejected))`）——沿用 `api/mod.rs` 的统一分类约定。
#[async_trait]
pub trait RunnerTransport: Send + Sync {
    fn runner_id(&self) -> &str;
    fn kind(&self) -> TransportKind;

    /// 网络路径观测来源（design/20 §7.4 #4）：Iroh 给 tracker 句柄（finish 时冻结），HTTP 给
    /// 固定空摘要。默认 `None`——mock/未来 transport 不必实现无意义逻辑。
    fn network_path_source(&self) -> Option<NetworkPathSource> {
        None
    }

    async fn workspace_init(&self, project: &str, req: WorkspaceInitRequest)
        -> anyhow::Result<Result<WorkspaceInitResponse, Rejected>>;

    /// 带可选 Pods 缓存扩展的 workspace-init。默认调用旧方法，让 mock/旧 transport
    /// 保持兼容；HTTP/Iroh 适配器在请求存在时覆写并传递 `podsCache`。
    async fn workspace_init_with_pods(
        &self,
        project: &str,
        req: WorkspaceInitRequest,
        pods_cache: Option<PodsCacheRequest>,
    ) -> anyhow::Result<Result<WorkspaceInitResult, Rejected>> {
        let response = self.workspace_init(project, req).await?;
        Ok(response.map(|response| WorkspaceInitResult {
            response,
            pods_cache_hit: pods_cache.map(|_| false),
            cas_sync_supported: None,
            plugin_shims_supported: None,
        }))
    }

    /// 携带可选 Pods 缓存与插件虚拟化运行时的完整 workspace-init（默认回退 `workspace_init_with_pods` 以兼容既有测试桩）。
    async fn workspace_init_full(
        &self,
        project: &str,
        req: WorkspaceInitRequest,
        pods_cache: Option<PodsCacheRequest>,
        _plugin_runtime: Option<PluginRuntimeWire>,
    ) -> anyhow::Result<Result<WorkspaceInitResult, Rejected>> {
        self.workspace_init_with_pods(project, req, pods_cache).await
    }

    async fn manifest_version(&self, project: &str, rules_hash: &str)
        -> anyhow::Result<Result<ManifestVersionResponse, Rejected>>;
    async fn manifest(&self, project: &str, rules_hash: &str)
        -> anyhow::Result<Result<ManifestResponse, Rejected>>;
    async fn changeset(
        &self,
        project: &str,
        rules_hash: &str,
        meta: ChangesetMeta,
        tar: BodySource,
    ) -> anyhow::Result<Result<ChangesetResponse, Rejected>>;

    /// 携带 `ChangesetMetaWire`（支持单文件 CAS `Reconcile` / `UploadBlobs`）的同构入口。
    async fn changeset_wire(
        &self,
        project: &str,
        rules_hash: &str,
        meta: ChangesetMetaWire,
        tar: BodySource,
    ) -> anyhow::Result<Result<ChangesetResponseWire, Rejected>> {
        let resp = self.changeset(project, rules_hash, meta.base, tar).await?;
        Ok(resp.map(ChangesetResponseWire::from))
    }
    async fn full(
        &self,
        project: &str,
        rules_hash: &str,
        body: BodySource,
        encoding: ContentEncoding,
    ) -> anyhow::Result<Result<ChangesetResponse, Rejected>>;
    async fn reserve(&self, project: &str, req: ReserveRequest)
        -> anyhow::Result<Result<ReserveResponse, Rejected>>;
    async fn git_refs(&self, project: &str) -> anyhow::Result<Result<GitRefsResponse, Rejected>>;
    async fn git_bundle(
        &self,
        project: &str,
        rules_hash: &str,
        body: BodySource,
    ) -> anyhow::Result<Result<GitBundleApplyResponse, Rejected>>;
    async fn git_base(
        &self,
        project: &str,
        rules_hash: &str,
        req: GitBaseRequest,
    ) -> anyhow::Result<Result<GitBaseResponse, Rejected>>;
    async fn stream_logs(&self, job_id: &str, last_seq: u64, sink: &mut dyn LogSink) -> anyhow::Result<()>;
    /// 全量下载产物到 `dest`。成功返回 `DownloadOutcome`（实际接收的 payload 字节数，
    /// design/20 §5.2）；失败时外层的 `anyhow::Error` 可能下转为 `ArtifactDownloadError` 携带
    /// 部分字节。
    ///
    /// `received` 是调用方提供的**已收字节计数器**（`None` = 调用方不需要进度）：实现方每往
    /// 目标文件交付一段 payload 就累加一次，调用方用它驱动 1 秒一条的 `artifact_progress`
    /// 采样（`pull::progress::PullMeter`）。语义是"已经从网络收下并交付给目标文件的字节"，
    /// 不是"对端已发完"，更不是"sha256 已通过"——落盘走 tmp+rename、校验在下载之后。
    ///
    /// ⚠️ 为什么是**计数器**而不是回调：这条请求的写入发生在 `request_fixed_into` 的
    /// `AsyncWrite` 包装里（Iroh 的 `CountingWriter`）与 HTTP 的 chunk 循环里，两处都只能同步地
    /// 记一个数；回调会把"发事件"这件事塞进传输层的热路径。采样由调用方在别处按秒读这个数。
    async fn download_artifact(
        &self,
        job_id: &str,
        index: u64,
        received: Option<&std::sync::atomic::AtomicU64>,
        dest: &Path,
        expected_sha256: &str,
    ) -> anyhow::Result<Result<DownloadOutcome, Rejected>>;

    /// 支持编码协商（`zstd-patch` / `zstd` / `identity`）的整文件产物下载。
    /// 默认委托 `download_artifact`，保持老实现与测试桩零改动兼容。
    async fn download_artifact_with_options(
        &self,
        job_id: &str,
        index: u64,
        received: Option<&std::sync::atomic::AtomicU64>,
        dest: &Path,
        expected_sha256: &str,
        _options: &ArtifactDownloadOptions<'_>,
    ) -> anyhow::Result<Result<DownloadOutcome, Rejected>> {
        self.download_artifact(job_id, index, received, dest, expected_sha256)
            .await
    }

    /// #57 APK 差量拉取——按字节区间（闭区间 `[start, end]`）取产物的一段。
    ///
    /// **返回值语义跟 HTTP Range 一致，也带着同一条"不可信就别用"的纪律**（见
    /// `crate::api::runner::RunnerClient::fetch_artifact_range` 文档"团队长点名的陷阱"）：
    /// `Ok(Ok(RangeFetch::Partial{..}))` 才是一段可信字节；`Ok(Ok(RangeFetch::Unsupported))`
    /// 表示这次请求拿到的响应不可信任成"就是我要的这一段"（HTTP 侧是 200/206 但范围或长度
    /// 对不上；Iroh 侧是返回字节数跟请求的 `length` 对不上，或响应 metadata 缺 `totalSize`），
    /// 调用方必须整体退化成全量下载，不能把这个响应当分片拼进组装结果。
    async fn fetch_artifact_range(
        &self,
        job_id: &str,
        index: u64,
        start: u64,
        end: u64,
    ) -> anyhow::Result<Result<RangeFetch, Rejected>>;
}

/// `fetch_artifact_range` 的结果——**故意没有第三个"出错了"变体**：网络层错误已经是外层
/// `anyhow::Result` 的 `Err`，manager/runner 的结构化拒绝是 `Rejected`，这里的 `Unsupported`
/// 专门且仅表示"响应拿到了，但不是一个我们能信任的合法分片响应"，语义跟另外两层错误不
/// 是一回事，混在一起会让调用方没法区分"要不要退化成全量"和"整个请求都失败了"。
///
/// 这个类型是 `RunnerTransport` trait 的一部分（HTTP、Iroh 两个实现都要产出它），定义放在
/// 这里而不是 `api/runner.rs`（原来的位置，那时候只有 HTTP 一个实现）——D 档接 Iroh 之后它
/// 变成了 transport-neutral 的概念，不该继续挂在某一个具体实现的模块下。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RangeFetch {
    /// 合法、可信的分片响应——`bytes` 精确是请求的那一段，`total_size` 是整个资源的字节数。
    Partial { bytes: Vec<u8>, total_size: u64 },
    /// 这个 transport/这次请求不支持我们需要的分片语义——调用方应该整个放弃差量路径，
    /// 不是重试。
    Unsupported,
}

/// 产物下载编码协商参数（由 `pull::zstd_delta` 构造并经 HTTP / Iroh 传输层下发）。
#[derive(Debug, Clone, Default)]
pub struct ArtifactDownloadOptions<'a> {
    /// 客户端接受的编码列表（例如 `"zstd-patch,zstd"` 或 `"zstd"`）；`None` 表示不协商。
    pub accept_encoding: Option<&'a str>,
    /// 本地基线文件 SHA-256（仅 `zstd-patch` 请求携带）。
    pub base_sha256: Option<&'a str>,
    /// 本地基线文件路径（当服务端返回 `zstd-patch` 时用于只读 mmap 还原）。
    pub base_path: Option<&'a Path>,
    /// 客户端支持的 zstd 最大窗口对数（默认 31 = 2 GiB）。
    pub max_window_log: Option<u8>,
}

/// 产物全量/编码协商下载的观测结果——**实际接收的 wire 字节数**（design/20 §5.2：不能拿
/// `artifact.size` 冒充，尤其是压缩传输或失败时只有部分字节）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadOutcome {
    pub bytes_transferred: u64,
    /// 服务端实际返回的编码（老 Runner 未返回编码头/字段时为 `ArtifactEncoding::Identity`）。
    pub encoding: ArtifactEncoding,
    /// 服务端附带的细粒度降级原因（仅用于本地诊断日志，绝不直接上报 Manager 6 值枚举）。
    pub server_fallback_reason: Option<String>,
}

/// 产物下载 infra 失败的机器可判阶段（design/20 §3.2 的 item 级失败面）。transport 层只负责
/// 给出中性分类，不依赖 `pull::observation` 的展示语义——调用方（`cli/pull.rs`）再映射成
/// observation 的 `FailureStage`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadFailureKind {
    /// 请求建立失败/响应流中断（拿到部分字节后断流）。
    Network,
    /// 本机 tmp 创建 / write / flush 失败。
    LocalDisk,
    /// sha256 校验不过或压缩流解码/帧完整性失败。
    Integrity,
}

/// 产物下载 infra 失败——携带失败前已接收的部分字节、失败种类与当前传输编码。
#[derive(Debug)]
pub struct ArtifactDownloadError {
    pub bytes_received: u64,
    pub kind: DownloadFailureKind,
    pub encoding: ArtifactEncoding,
    pub source: anyhow::Error,
}

impl std::fmt::Display for ArtifactDownloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "产物下载失败（已接收 {} 字节，{:?}）: {:#}", self.bytes_received, self.kind, self.source)
    }
}

impl std::error::Error for ArtifactDownloadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

/// 产物落盘的 tmp+rename 收尾——HTTP/Iroh 两个 `download_artifact` 实现共用。
///
/// 【2026-08-28 0 字节产物事故】两个实现原来都直接 `File::create(dest)` 写最终路径：
/// `create` 本身就是 truncate，于是「请求失败 / 流中断 / sha256 校验失败」任何一条失败路径
/// 都可能把 dest 上一个**已验证完好的旧产物**原地清零——Iroh 实现甚至先 create 再发请求，
/// infra 错误路径还漏了清理（`request_fixed_into(...).await?` 直接上抛，0 字节文件留在原地）。
/// 真机实测形态：日志打出「产物全量下载完成 sha256_ok=true size=210200058」，事后产物却是
/// 0 字节。
///
/// 改成：`stage` 闭包只写 tmp（与 dest 同目录、带 pid+进程内序号后缀——跨进程/同进程
/// 并发 pull 都不会互踩 tmp），**全部成功后**才 `rename` 到 dest。性质：
/// - 任何失败（infra / 业务拒绝 / 校验失败）：dest 从头到尾没被打开过，旧产物原封不动；
///   清理只需要删 tmp，且集中在这一处，不用每个失败分支各补一遍。
/// - 并发 pull：rename 是原子替换，后到者生效，但落地的一定是某一次的完整文件，不会是半成品。
pub(crate) async fn stage_via_tmp<T, F, Fut>(dest: &Path, stage: F) -> anyhow::Result<Result<T, Rejected>>
where
    F: FnOnce(PathBuf) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<Result<T, Rejected>>>,
{
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|err| {
            anyhow::Error::new(ArtifactDownloadError {
                bytes_received: 0,
                kind: DownloadFailureKind::LocalDisk,
                encoding: ArtifactEncoding::Identity,
                source: anyhow::Error::new(err).context(format!("创建产物目录失败: {}", parent.display())),
            })
        })?;
    }
    let tmp = artifact_tmp_path(dest);
    match stage(tmp.clone()).await {
        Ok(Ok(value)) => {
            if let Err(err) = tokio::fs::rename(&tmp, dest).await {
                // rename 失败时 tmp 里是一份校验过的完整产物，但留在原地只会造成困惑
                // （下次 pull 前目录里多个隐藏文件），删掉并如实报错。字节数取 tmp 的实际大小
                // ——rename 发生在下载+校验全部成功之后，这份字节就是完整的 payload 计数。
                let bytes = tokio::fs::metadata(&tmp).await.map(|m| m.len()).unwrap_or(0);
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(anyhow::Error::new(ArtifactDownloadError {
                    bytes_received: bytes,
                    kind: DownloadFailureKind::LocalDisk,
                    encoding: ArtifactEncoding::Identity,
                    source: anyhow::Error::new(err).context(format!(
                        "产物落盘失败（{} → {}）",
                        tmp.display(),
                        dest.display()
                    )),
                }));
            }
            Ok(Ok(value))
        }
        outcome => {
            // 失败路径统一清 tmp。NotFound 不算清理失败——stage 可能在建 tmp 之前就失败了。
            // 清理失败不能吞掉原始错误，也不能装作清理成功——Err 追加 context 让消息如实，
            // 业务拒绝（Ok(Err)）挂不了 anyhow context，退而求其次打 warn。
            if let Err(remove_err) = tokio::fs::remove_file(&tmp).await
                && remove_err.kind() != std::io::ErrorKind::NotFound
            {
                return match outcome {
                    Err(err) => Err(err.context(format!(
                        "（附带）临时文件 {} 清理失败，请手动删除：{remove_err}",
                        tmp.display()
                    ))),
                    other => {
                        tracing::warn!(path = %tmp.display(), error = %remove_err, "清理产物临时文件失败（不影响已有产物）");
                        other
                    }
                };
            }
            outcome
        }
    }
}

/// tmp 文件名：dest 同目录下的 `.<name>.tmp<pid>-<seq>`——隐藏文件 + 进程号 + 进程内
/// 序号后缀。pid 区分进程；**进程内序号（复核 2026-08-28 点名加固）保证同进程里每次调用
/// 拿到的 tmp 路径都唯一**——目前 pull.rs 是顺序 for 循环用不上它，但将来若出现同进程
/// 并发拉同一 dest，撞名会在 sha 校验/rename 处报错而不是静默损坏；既然一行能让它结构性
/// 不可能发生，就不留这个坑。
pub(crate) fn artifact_tmp_path(dest: &Path) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "artifact".to_string());
    dest.with_file_name(format!(".{name}.tmp{}-{seq}", std::process::id()))
}

/// `sync.manifest-version` / `sync.manifest` / `git.bundle` 的 metadata（13-01 §八，camelCase）。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProjectRulesHashMeta {
    project: String,
    rules_hash: String,
}

/// `git.refs` 的 metadata。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProjectMeta {
    project: String,
}

/// `sync.full` 的 metadata。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FullMeta {
    project: String,
    rules_hash: String,
    content_encoding: &'static str, // "identity" | "zstd"
}

/// `git.base` 的 metadata。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GitBaseMeta {
    project: String,
    rules_hash: String,
    request: GitBaseRequest,
}

/// `workspace.reserve` 的 metadata。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReserveMeta {
    project: String,
    request: ReserveRequest,
}

/// `job.logs` 的 metadata（13-01 §八：jobId + lastSeq，lastSeq 是「从哪个 seq 开始重放」）。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JobLogsMeta {
    job_id: String,
    last_seq: u64,
}

/// `job.artifact` 的 metadata（13-01 §八：jobId + index + offset + length，length null 到 EOF）。
/// 编码协商可选字段全部带 `skip_serializing_if`，不协商或 Range 拉取时与旧版线格式逐字节一致。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JobArtifactMeta {
    job_id: String,
    index: usize,
    offset: u64,
    length: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    accept_encoding: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    base_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_window_log: Option<u8>,
}

/// #57 `fetch_artifact_range` 单次分片请求的防御上限——EOCD 尾窗（65557 字节）、中央目录、
/// 单个变更条目（本地头+压缩数据）都远小于这个量级；跟 `download_artifact` 用 8GiB（整个
/// 产物文件）不是同一类请求，不该共用同一个上限。
const ARTIFACT_RANGE_MAX_BYTES: u64 = 512 * 1024 * 1024;

/// D 档 T18：`IrohRunnerTransport`（13-03 §10）——trait 方法映射到数据面 operation + metadata，
/// 经 `IrohSession::request_fixed` 发。
pub struct IrohRunnerTransport {
    runner_id: String,
    session: Arc<IrohSession>,
}

impl IrohRunnerTransport {
    pub fn new(runner_id: impl Into<String>, session: Arc<IrohSession>) -> Self {
        Self { runner_id: runner_id.into(), session }
    }
}

#[async_trait]
impl RunnerTransport for IrohRunnerTransport {
    fn runner_id(&self) -> &str {
        &self.runner_id
    }
    fn kind(&self) -> TransportKind {
        TransportKind::Iroh
    }

    fn network_path_source(&self) -> Option<NetworkPathSource> {
        // §7.4 #4：暴露 tracker 共享句柄。collector 持 Arc，所以 transport 在提前 return 时
        // drop 也不丢 finalizer 读取路径摘要的能力（§7.4 #5）。
        Some(NetworkPathSource::Iroh(self.session.path_tracker().clone()))
    }

    async fn workspace_init(&self, _project: &str, req: WorkspaceInitRequest) -> anyhow::Result<Result<WorkspaceInitResponse, Rejected>> {
        // workspace-init 的 metadata 就是请求本身（project 从 capability 来，见 runner dispatch.rs）。
        self.session.request_fixed(DataOperation::SyncWorkspaceInit, &req, BodySource::Bytes(vec![])).await
    }

    async fn workspace_init_with_pods(
        &self,
        project: &str,
        req: WorkspaceInitRequest,
        pods_cache: Option<PodsCacheRequest>,
    ) -> anyhow::Result<Result<WorkspaceInitResult, Rejected>> {
        self.workspace_init_full(project, req, pods_cache, None).await
    }

    async fn workspace_init_full(
        &self,
        _project: &str,
        req: WorkspaceInitRequest,
        pods_cache: Option<PodsCacheRequest>,
        plugin_runtime: Option<PluginRuntimeWire>,
    ) -> anyhow::Result<Result<WorkspaceInitResult, Rejected>> {
        let inline_wire = WorkspaceInitRequestWire {
            base: req,
            pods_cache,
            plugin_runtime,
        };
        let inline_len = serde_json::to_vec(&inline_wire)
            .map(|v| v.len())
            .unwrap_or(usize::MAX);
        // 常规快路径（<= 48 KiB）：直接内联进 DataRequestHeader.metadata；
        // 大负载溢出路径（> 48 KiB，如较大 git diff）：将 plugin_runtime 剥离到 stream body 发送，穿透 Iroh 64 KiB 帧头限制。
        let (header_meta, stream_body) = if inline_len <= IROH_INLINE_PLUGIN_RUNTIME_THRESHOLD_BYTES {
            (inline_wire, BodySource::Bytes(vec![]))
        } else {
            let mut stripped = inline_wire;
            let overflow_rt = stripped.plugin_runtime.take();
            let body_bytes = match overflow_rt {
                Some(rt) => serde_json::to_vec(&rt).context("序列化溢出 pluginRuntime 失败")?,
                None => Vec::new(),
            };
            (stripped, BodySource::Bytes(body_bytes))
        };

        self.session
            .request_fixed(DataOperation::SyncWorkspaceInit, &header_meta, stream_body)
            .await
            .map(|result| result.map(into_workspace_init_result))
    }

    async fn manifest_version(&self, project: &str, rules_hash: &str) -> anyhow::Result<Result<ManifestVersionResponse, Rejected>> {
        self.session
            .request_fixed(
                DataOperation::SyncManifestVersion,
                &ProjectRulesHashMeta { project: project.to_string(), rules_hash: rules_hash.to_string() },
                BodySource::Bytes(vec![]),
            )
            .await
    }

    async fn manifest(&self, project: &str, rules_hash: &str) -> anyhow::Result<Result<ManifestResponse, Rejected>> {
        self.session
            .request_fixed(
                DataOperation::SyncManifest,
                &ProjectRulesHashMeta { project: project.to_string(), rules_hash: rules_hash.to_string() },
                BodySource::Bytes(vec![]),
            )
            .await
    }

    async fn changeset(
        &self,
        project: &str,
        rules_hash: &str,
        meta: ChangesetMeta,
        tar: BodySource,
    ) -> anyhow::Result<Result<ChangesetResponse, Rejected>> {
        let wire = ChangesetMetaWire {
            base: meta,
            cas_op: None,
        };
        self.changeset_wire(project, rules_hash, wire, tar)
            .await
            .map(|res| res.map(|w| w.base))
    }

    async fn changeset_wire(
        &self,
        project: &str,
        rules_hash: &str,
        _meta: ChangesetMetaWire,
        tar: BodySource,
    ) -> anyhow::Result<Result<ChangesetResponseWire, Rejected>> {
        match &tar {
            BodySource::File { .. } => {}
            BodySource::Bytes(bytes) => {
                if bytes.len() < 4 {
                    anyhow::bail!("Iroh changeset 内存复合 body 过短，缺少 4 字节 meta 长度前缀");
                }
                let meta_len = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
                let Some(meta_end) = 4usize.checked_add(meta_len) else {
                    anyhow::bail!("Iroh changeset 内存复合 body 的 meta 长度前缀溢出");
                };
                if meta_len == 0 || meta_end > bytes.len() || bytes[4] != b'{' {
                    anyhow::bail!(
                        "Iroh changeset 内存 body 必须是 [u32 BE meta_len][meta JSON][tar] 复合格式，不能传裸 tar"
                    );
                }
            }
        }
        self.session
            .request_fixed(
                DataOperation::SyncChangeset,
                &ProjectRulesHashMeta { project: project.to_string(), rules_hash: rules_hash.to_string() },
                tar,
            )
            .await
    }

    async fn full(
        &self,
        project: &str,
        rules_hash: &str,
        body: BodySource,
        encoding: ContentEncoding,
    ) -> anyhow::Result<Result<ChangesetResponse, Rejected>> {
        let content_encoding = match encoding {
            ContentEncoding::Identity => "identity",
            ContentEncoding::Zstd => "zstd",
        };
        self.session
            .request_fixed(
                DataOperation::SyncFull,
                &FullMeta { project: project.to_string(), rules_hash: rules_hash.to_string(), content_encoding },
                body,
            )
            .await
    }

    async fn reserve(&self, project: &str, req: ReserveRequest) -> anyhow::Result<Result<ReserveResponse, Rejected>> {
        self.session
            .request_fixed(
                DataOperation::WorkspaceReserve,
                &ReserveMeta { project: project.to_string(), request: req },
                BodySource::Bytes(vec![]),
            )
            .await
    }

    async fn git_refs(&self, project: &str) -> anyhow::Result<Result<GitRefsResponse, Rejected>> {
        self.session
            .request_fixed(DataOperation::GitRefs, &ProjectMeta { project: project.to_string() }, BodySource::Bytes(vec![]))
            .await
    }

    async fn git_bundle(
        &self,
        project: &str,
        rules_hash: &str,
        body: BodySource,
    ) -> anyhow::Result<Result<GitBundleApplyResponse, Rejected>> {
        self.session
            .request_fixed(
                DataOperation::GitBundle,
                &ProjectRulesHashMeta { project: project.to_string(), rules_hash: rules_hash.to_string() },
                body,
            )
            .await
    }

    async fn git_base(
        &self,
        project: &str,
        rules_hash: &str,
        req: GitBaseRequest,
    ) -> anyhow::Result<Result<GitBaseResponse, Rejected>> {
        self.session
            .request_fixed(
                DataOperation::GitBase,
                &GitBaseMeta { project: project.to_string(), rules_hash: rules_hash.to_string(), request: req },
                BodySource::Bytes(vec![]),
            )
            .await
    }

    async fn stream_logs(&self, job_id: &str, last_seq: u64, sink: &mut dyn LogSink) -> anyhow::Result<()> {
        // job.logs 是 Framed 响应（LogStreamFrame 逐帧直到 Done），request_framed_logs 逐帧喂 sink。
        match self
            .session
            .request_framed_logs(
                DataOperation::JobLogs,
                &JobLogsMeta { job_id: job_id.to_string(), last_seq },
                sink,
            )
            .await?
        {
            Ok(()) => Ok(()),
            Err(rejected) => Err(anyhow!("job.logs 被拒绝: {rejected}")),
        }
    }

    async fn download_artifact(
        &self,
        job_id: &str,
        index: u64,
        received: Option<&std::sync::atomic::AtomicU64>,
        dest: &Path,
        expected_sha256: &str,
    ) -> anyhow::Result<Result<DownloadOutcome, Rejected>> {
        self.download_artifact_with_options(
            job_id,
            index,
            received,
            dest,
            expected_sha256,
            &ArtifactDownloadOptions::default(),
        )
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
    ) -> anyhow::Result<Result<DownloadOutcome, Rejected>> {
        let meta = JobArtifactMeta {
            job_id: job_id.to_string(),
            index: index as usize,
            offset: 0,
            length: None,
            accept_encoding: options.accept_encoding.map(str::to_string),
            base_sha256: options.base_sha256.map(str::to_string),
            max_window_log: options.max_window_log,
        };

        // 产物可能几百 MB~2 GiB，防御上限 8 GiB；先收 header + metadata 再按 encoding 决定解码器。
        let (mut recv, body_len, resp_meta) = match self
            .session
            .request_fixed_stream(
                DataOperation::JobArtifact,
                &meta,
                BodySource::Bytes(vec![]),
                8 * 1024 * 1024 * 1024,
            )
            .await
        {
            Ok(Ok(stream)) => stream,
            Ok(Err(rejected)) => return Ok(Err(rejected)),
            Err(err) => {
                return Err(anyhow::Error::new(ArtifactDownloadError {
                    bytes_received: 0,
                    kind: DownloadFailureKind::Network,
                    encoding: ArtifactEncoding::Identity,
                    source: err,
                }));
            }
        };

        let encoding = crate::pull::zstd_delta::parse_response_encoding(
            resp_meta.get("encoding").and_then(|v| v.as_str()),
        )
        .map_err(|source| {
            anyhow::Error::new(ArtifactDownloadError {
                bytes_received: 0,
                kind: DownloadFailureKind::Integrity,
                encoding: ArtifactEncoding::Identity,
                source,
            })
        })?;
        let server_fallback_reason = resp_meta
            .get("fallbackReason")
            .and_then(|v| v.as_str())
            .map(str::to_string);

        // 先写 tmp、流式还原+校验全部通过后由 stage_via_tmp 原子 rename 到 dest——dest 上的旧产物
        // 在这次下载彻底成功之前不会被打开。
        stage_via_tmp(dest, |tmp| async move {
            let mut sink = crate::pull::zstd_delta::StreamingArtifactSink::create(
                &tmp,
                dest,
                encoding,
                options.base_path,
                expected_sha256,
                received,
            )
            .await?;

            let mut remaining = body_len;
            let mut buf = vec![0u8; 64 * 1024];
            while remaining > 0 {
                let to_read = remaining.min(buf.len() as u64) as usize;
                match recv.read(&mut buf[..to_read]).await {
                    Ok(None) => {
                        return Err(
                            sink.abort_with_network_error(anyhow!(
                                "Iroh 产物响应流提前结束（剩余 {remaining} 字节）"
                            ))
                            .await,
                        );
                    }
                    Ok(Some(0)) => continue,
                    Ok(Some(n)) => {
                        remaining -= n as u64;
                        sink.write_chunk(&buf[..n]).await?;
                    }
                    Err(err) => {
                        return Err(
                            sink.abort_with_network_error(
                                anyhow::Error::new(err).context("读取 Iroh 产物响应流失败"),
                            )
                            .await,
                        );
                    }
                }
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

    /// #57：`job.artifact` 的 offset/length 早就在 runner 侧（`crates/forge-runner/src/network/
    /// dispatch.rs` 的 `respond_artifact`）支持了——只是这条 trait 方法之前一直没人调用，
    /// APK delta 客户端仍走 HTTP。跟 HTTP 那个"200 全量被误当分片"的陷阱不同，Iroh 这条
    /// operation 没有"忽略 Range 退化成整份返回"这种行为：runner 无条件按请求的 `offset`/
    /// `length` seek+读，响应 metadata 固定带 `totalSize`——但仍然做跟 HTTP 同等力度的校验
    /// （返回字节数是否精确等于请求的长度、`totalSize` 是否存在），不因为"这条路径理论上更
    /// 可靠"就跳过校验，跟 HTTP 实现保持同一条纪律：不可信就返回 `Unsupported`，不猜。
    async fn fetch_artifact_range(&self, job_id: &str, index: u64, start: u64, end: u64) -> anyhow::Result<Result<RangeFetch, Rejected>> {
        let Some(length) = end.checked_sub(start).and_then(|span| span.checked_add(1)) else {
            // `end < start`——调用方传了一个空/倒转的区间，不是一个我们能满足的请求。
            return Ok(Ok(RangeFetch::Unsupported));
        };
        let meta = JobArtifactMeta {
            job_id: job_id.to_string(),
            index: index as usize,
            offset: start,
            length: Some(length),
            accept_encoding: None,
            base_sha256: None,
            max_window_log: None,
        };
        let (bytes, metadata) = match self
            .session
            .request_fixed_raw(DataOperation::JobArtifact, &meta, BodySource::Bytes(vec![]), ARTIFACT_RANGE_MAX_BYTES)
            .await?
        {
            Ok(x) => x,
            Err(rejected) => return Ok(Err(rejected)),
        };
        if bytes.len() as u64 != length {
            return Ok(Ok(RangeFetch::Unsupported));
        }
        let Some(total_size) = metadata.get("totalSize").and_then(|v| v.as_u64()) else {
            return Ok(Ok(RangeFetch::Unsupported));
        };
        Ok(Ok(RangeFetch::Partial { bytes, total_size }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一个最小 mock：只实现 `runner_id`/`kind`，其余 `unimplemented!()`——本任务只测 trait 是
    /// object-safe 的（能经 `&dyn RunnerTransport` 派发）+ 各异步方法签名可被实现（编译即证明）。
    struct MockTransport;

    #[async_trait]
    impl RunnerTransport for MockTransport {
        fn runner_id(&self) -> &str {
            "run_mock"
        }
        fn kind(&self) -> TransportKind {
            TransportKind::Http
        }
        async fn workspace_init(
            &self,
            _project: &str,
            _req: WorkspaceInitRequest,
        ) -> anyhow::Result<Result<WorkspaceInitResponse, Rejected>> {
            unimplemented!()
        }
        async fn manifest_version(
            &self,
            _project: &str,
            _rules_hash: &str,
        ) -> anyhow::Result<Result<ManifestVersionResponse, Rejected>> {
            unimplemented!()
        }
        async fn manifest(
            &self,
            _project: &str,
            _rules_hash: &str,
        ) -> anyhow::Result<Result<ManifestResponse, Rejected>> {
            unimplemented!()
        }
        async fn changeset(
            &self,
            _project: &str,
            _rules_hash: &str,
            _meta: ChangesetMeta,
            _tar: BodySource,
        ) -> anyhow::Result<Result<ChangesetResponse, Rejected>> {
            unimplemented!()
        }
        async fn full(
            &self,
            _project: &str,
            _rules_hash: &str,
            _body: BodySource,
            _encoding: ContentEncoding,
        ) -> anyhow::Result<Result<ChangesetResponse, Rejected>> {
            unimplemented!()
        }
        async fn reserve(
            &self,
            _project: &str,
            _req: ReserveRequest,
        ) -> anyhow::Result<Result<ReserveResponse, Rejected>> {
            unimplemented!()
        }
        async fn git_refs(
            &self,
            _project: &str,
        ) -> anyhow::Result<Result<GitRefsResponse, Rejected>> {
            unimplemented!()
        }
        async fn git_bundle(
            &self,
            _project: &str,
            _rules_hash: &str,
            _body: BodySource,
        ) -> anyhow::Result<Result<GitBundleApplyResponse, Rejected>> {
            unimplemented!()
        }
        async fn git_base(
            &self,
            _project: &str,
            _rules_hash: &str,
            _req: GitBaseRequest,
        ) -> anyhow::Result<Result<GitBaseResponse, Rejected>> {
            unimplemented!()
        }
        async fn stream_logs(
            &self,
            _job_id: &str,
            _last_seq: u64,
            _sink: &mut dyn LogSink,
        ) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn download_artifact(
            &self,
            _job_id: &str,
            _index: u64,
            _received: Option<&std::sync::atomic::AtomicU64>,
            _dest: &Path,
            _expected_sha256: &str,
        ) -> anyhow::Result<Result<DownloadOutcome, Rejected>> {
            unimplemented!()
        }
        async fn fetch_artifact_range(
            &self,
            _job_id: &str,
            _index: u64,
            _start: u64,
            _end: u64,
        ) -> anyhow::Result<Result<RangeFetch, Rejected>> {
            unimplemented!()
        }
    }

    /// 反证：trait 必须 object-safe（`&dyn RunnerTransport` 能派发）——这是 T17/T18 各自用
    /// `Arc<dyn RunnerTransport>` 传递、业务只依赖 trait 不依赖具体实现的前提。若将来有人给
    /// trait 加了非 object-safe 的方法（如泛型方法、或把 async fn 换成非 dyn 兼容形态），这条
    /// 会编译失败。
    #[test]
    fn transport_is_object_safe_and_dispatches_through_dyn() {
        let t: &dyn RunnerTransport = &MockTransport;
        assert_eq!(t.runner_id(), "run_mock");
        assert_eq!(t.kind(), TransportKind::Http);
    }

    /// 真实 Iroh wire 回环：workspace-init 的 `podsCache` 扩展必须进入 metadata，并能从
    /// runner 返回体解出命中结果；只测 HTTP adapter 不能覆盖生产使用的 Iroh adapter。
    #[tokio::test(flavor = "multi_thread")]
    async fn iroh_workspace_init_with_pods_round_trips_cache_hit() {
        use crate::network::session::tests::connect_pair;
        use forge_proto::data_plane::{DataRequestHeader, DataResponseHeader, ResponseMode, ResponseStatus};
        use forge_proto::framing::{read_json_frame, write_json_frame};

        let (client_conn, runner_conn, _client_endpoint, _runner_endpoint) = connect_pair().await;
        let (client_done_tx, client_done_rx) = tokio::sync::oneshot::channel();
        let runner = tokio::spawn(async move {
            let (mut send, mut recv) = runner_conn.accept_bi().await.unwrap();
            let header: DataRequestHeader = read_json_frame(&mut recv).await.unwrap();
            assert_eq!(header.operation, DataOperation::SyncWorkspaceInit);
            assert_eq!(header.metadata["podsCache"]["podsPath"], "acme_iOS/Pods");
            let body = serde_json::to_vec(&serde_json::json!({
                "syncRulesHash": "sha256:test",
                "manifestVersion": 1,
                "rebuilt": true,
                "podsCache": {"hit": true}
            }))
            .unwrap();
            write_json_frame(
                &mut send,
                &DataResponseHeader {
                    request_id: header.request_id,
                    status: ResponseStatus::Ok,
                    mode: ResponseMode::Fixed,
                    body_length: Some(body.len() as u64),
                    code: None,
                    message: None,
                    metadata: serde_json::json!({}),
                },
            )
            .await
            .unwrap();
            tokio::io::AsyncWriteExt::write_all(&mut send, &body)
                .await
                .unwrap();
            let _ = client_done_rx.await;
        });

        let session = IrohSession::new_for_test(
            client_conn,
            std::collections::HashSet::from([DataOperation::SyncWorkspaceInit]),
        );
        let transport = IrohRunnerTransport::new("run_test", session);
        let req: WorkspaceInitRequest = serde_json::from_value(serde_json::json!({
            "syncRules": {"exclude": []},
            "syncRulesHash": "sha256:test"
        }))
        .unwrap();
        let pods = PodsCacheRequest {
            podfile_lock_sha256: "a".repeat(64),
            podfile_checksum: "checksum-1".to_string(),
            pods_path: "acme_iOS/Pods".to_string(),
        };
        let result = transport
            .workspace_init_with_pods("acme-app", req, Some(pods))
            .await
            .unwrap()
            .unwrap();
        assert!(result.pods_cache_hit == Some(true));
        let _ = client_done_tx.send(());
        runner.await.unwrap();
    }

    #[test]
    fn body_source_variants_carry_their_payload() {
        match BodySource::Bytes(vec![1, 2, 3]) {
            BodySource::Bytes(bytes) => assert_eq!(bytes, vec![1, 2, 3]),
            BodySource::File { .. } => panic!("Bytes 分支不应误进 File"),
        }
        match BodySource::file(PathBuf::from("/tmp/x"), 42) {
            BodySource::File { path, length, meter } => {
                assert_eq!(path, PathBuf::from("/tmp/x"));
                assert_eq!(length, 42);
                assert!(meter.is_none());
            }
            BodySource::Bytes(_) => panic!("File 分支不应误进 Bytes"),
        }
    }

    // ── #57 复核缺口补测：`IrohRunnerTransport::fetch_artifact_range` 的负例 ──────────────
    // team-lead 复核点名：HTTP 侧 `fetch_artifact_range` 有 3 个「团队长点名的陷阱」测试
    // （见 `api/runner.rs`），Iroh 侧这条校验（下面 `fetch_artifact_range` 实现里
    // `bytes.len() as u64 != length` 与 `metadata.get("totalSize")` 两处）之前完全没有测试
    // 钉着——reviewer 用「删掉那行校验、`cargo test --workspace` 仍然全绿」验出的真实缺口，
    // 不是"测试被削弱"，是"从来没人写过"。三条测试跟 `session.rs` 里已有的 Iroh 端到端测试
    // 同一手法：`connect_pair()` 起一对真实直连 Iroh endpoint，`runner` 侧手工 accept 一条
    // operation stream、拼一个（正常或畸形的）`DataResponseHeader` + body 回给 client。

    use crate::network::session::tests::connect_pair;
    use forge_proto::data_plane::{DataRequestHeader, DataResponseHeader, ResponseMode, ResponseStatus};
    use forge_proto::framing::{read_json_frame, write_json_frame};
    use std::collections::HashSet;

    /// 正例对照：假 runner 严格按请求的 `offset`/`length` 回一段字节，metadata 带
    /// `totalSize`——应该被识别成可信分片。跟下面两条负例放在一起，确认这条校验没有"矫枉
    /// 过正"到把正常响应也一并拒绝（只写负例测试，容易测出一个"总是返回 Unsupported"的
    /// 退化实现照样通过）。
    #[tokio::test(flavor = "multi_thread")]
    async fn iroh_fetch_artifact_range_returns_partial_when_response_matches_the_request() {
        let (client_conn, runner_conn, _ep1, _ep2) = connect_pair().await;
        let runner = tokio::spawn(async move {
            let (mut os, mut or) = runner_conn.accept_bi().await.unwrap();
            let h: DataRequestHeader = read_json_frame(&mut or).await.unwrap();
            assert_eq!(h.operation, DataOperation::JobArtifact);
            let bytes = b"0123456789".to_vec(); // 请求的是闭区间 [0, 9]，共 10 字节。
            write_json_frame(
                &mut os,
                &DataResponseHeader {
                    request_id: h.request_id.clone(),
                    status: ResponseStatus::Ok,
                    mode: ResponseMode::Fixed,
                    body_length: Some(bytes.len() as u64),
                    code: None,
                    message: None,
                    metadata: serde_json::json!({"totalSize": 100, "offset": 0}),
                },
            )
            .await
            .unwrap();
            os.write_all(&bytes).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        });

        let session = IrohSession::new_for_test(client_conn, HashSet::from([DataOperation::JobArtifact]));
        let transport = IrohRunnerTransport::new("run_test", session);

        let result = transport.fetch_artifact_range("job1", 0, 0, 9).await.expect("请求不应失败").expect("不应该被拒绝");
        assert_eq!(result, RangeFetch::Partial { bytes: b"0123456789".to_vec(), total_size: 100 });

        runner.await.unwrap();
    }

    /// **负例①**：假 runner 返回的字节数与请求的 `length` 不符（请求 10 字节，只回 5
    /// 字节）——必须判定 `Unsupported`，不能把这段不完整的字节当成可信分片交给调用方（拼进
    /// 差量组装结果会产出一个悄悄损坏的 APK）。**反证**：把 `fetch_artifact_range` 里
    /// `bytes.len() as u64 != length` 那行删掉，这条测试会失败（变成
    /// `Ok(Ok(RangeFetch::Partial { bytes: b"01234".to_vec(), .. }))`，不是 `Unsupported`）。
    #[tokio::test(flavor = "multi_thread")]
    async fn iroh_fetch_artifact_range_rejects_when_returned_byte_count_does_not_match_requested_length() {
        let (client_conn, runner_conn, _ep1, _ep2) = connect_pair().await;
        let runner = tokio::spawn(async move {
            let (mut os, mut or) = runner_conn.accept_bi().await.unwrap();
            let h: DataRequestHeader = read_json_frame(&mut or).await.unwrap();
            assert_eq!(h.operation, DataOperation::JobArtifact);
            // 客户端请求的是 [0, 9]（10 字节），这里故意只回 5 字节——模拟 runner 侧对
            // offset/length 的处理有 bug，或者响应被截断成一个看似合法但长度不对的 Fixed
            // 响应（`body_length` 与实际发送的字节数一致，只是跟客户端要的数量不一致）。
            let bytes = b"01234".to_vec();
            write_json_frame(
                &mut os,
                &DataResponseHeader {
                    request_id: h.request_id.clone(),
                    status: ResponseStatus::Ok,
                    mode: ResponseMode::Fixed,
                    body_length: Some(bytes.len() as u64),
                    code: None,
                    message: None,
                    metadata: serde_json::json!({"totalSize": 100, "offset": 0}),
                },
            )
            .await
            .unwrap();
            os.write_all(&bytes).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        });

        let session = IrohSession::new_for_test(client_conn, HashSet::from([DataOperation::JobArtifact]));
        let transport = IrohRunnerTransport::new("run_test", session);

        let result = transport.fetch_artifact_range("job1", 0, 0, 9).await.expect("请求不应失败").expect("不应该被拒绝");
        assert_eq!(result, RangeFetch::Unsupported, "返回字节数（5）跟请求的 length（10）不符，必须判定不可信");

        runner.await.unwrap();
    }

    /// **负例②**：假 runner 返回的字节数正确，但响应 metadata 缺 `totalSize`——同样必须判定
    /// `Unsupported`。`orchestrate.rs` 的 `try_delta_inner` 靠 `total_size` 定位 EOCD，缺了它
    /// 没法安全继续，绝不能悄悄退化成一个假的默认值。**反证**：把 `fetch_artifact_range` 里
    /// `metadata.get("totalSize")...` 那段校验删掉（或缺失时塞一个默认值而不是拒绝），这条
    /// 测试会失败。
    #[tokio::test(flavor = "multi_thread")]
    async fn iroh_fetch_artifact_range_rejects_when_response_metadata_is_missing_total_size() {
        let (client_conn, runner_conn, _ep1, _ep2) = connect_pair().await;
        let runner = tokio::spawn(async move {
            let (mut os, mut or) = runner_conn.accept_bi().await.unwrap();
            let h: DataRequestHeader = read_json_frame(&mut or).await.unwrap();
            assert_eq!(h.operation, DataOperation::JobArtifact);
            let bytes = b"0123456789".to_vec(); // 长度正确（10 字节，对应 [0, 9]）。
            write_json_frame(
                &mut os,
                &DataResponseHeader {
                    request_id: h.request_id.clone(),
                    status: ResponseStatus::Ok,
                    mode: ResponseMode::Fixed,
                    body_length: Some(bytes.len() as u64),
                    code: None,
                    message: None,
                    // 故意不带 totalSize——只有 offset，模拟一个字段缺失/协议版本不对齐的
                    // runner 响应。
                    metadata: serde_json::json!({"offset": 0}),
                },
            )
            .await
            .unwrap();
            os.write_all(&bytes).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        });

        let session = IrohSession::new_for_test(client_conn, HashSet::from([DataOperation::JobArtifact]));
        let transport = IrohRunnerTransport::new("run_test", session);

        let result = transport.fetch_artifact_range("job1", 0, 0, 9).await.expect("请求不应失败").expect("不应该被拒绝");
        assert_eq!(result, RangeFetch::Unsupported, "metadata 缺 totalSize，必须判定不可信");

        runner.await.unwrap();
    }

    /// 【fix②修复②复核缺口：mutation③ Iroh 那一半】跟上面 `api/runner.rs` 的 HTTP 测试是
    /// 同一个诉求的另一半——`encode_meta_then_bytes(&meta, &tar_bytes)` 是这条协议链路唯一的
    /// "写"入口，如果它（或它前后新增的任何一步）让发出去的 JSON 丢了 `kind`，那就是完全退回
    /// v0.10.0 之前的行为。🔴 **合并 feature/ios-unify → main 时更正**：这段拼装以前发生在
    /// `IrohRunnerTransport::changeset` 内部，8219db3（"流式落盘大 body 避免 runner OOM"）之后
    /// 挪到了调用方（`sync::changeset::build`）——`changeset()` 现在只接 `BodySource::File`，
    /// 直接消费调用方已经拼好、落盘的 body。测试改成跟生产一致：先自己拼 body、落盘成
    /// `SyncSpool`，再把 `BodySource::File` 交给 `changeset()`——挪了位置不改变这条测试仍在验
    /// 的事实（"kind 有没有在这次拼装里丢"），只是拼装现在发生在测试代码里而不是被测函数里。
    /// 走真实 Iroh 连接
    /// （`connect_pair()`，跟本文件 `fetch_artifact_range` 那组测试同一手法），假 runner 端
    /// 精确按 `body_length` 读回真实字节、用 `forge_proto::framing::decode_meta_then_bytes`
    /// 解出**未经类型假设**的 `serde_json::Value`（不是强类型 `ChangesetMeta`——这里要看的是
    /// "线上到底传了什么字节"，用严格类型解析会把"kind 丢了"这件事在断言之前就悄悄暴露成一个
    /// panic，看不到具体差在哪），对 File 和 Symlink 两个变体分别断言 `kind` 都在。
    ///
    /// 【fix2-reviewer 第三轮复核指出的缺口，已修】原来这里在 runner 侧写完响应之后
    /// **固定 `sleep(300ms)`**，赌 client 能在这段时间内读完响应——删掉它之后单测实测
    /// **稳定 rc=101**（`读响应 header 失败 … connection lost / closed by peer`），
    /// 是同一天早些时候刚修过的"赌固定 sleep"那类 flaky 的同款陷阱，只是这次换成了 300ms、
    /// 换成了自己写的新测试。改成显式同步：client 读完响应、`transport.changeset(...)`
    /// 真正返回之后，才通过一个 oneshot 通知 runner 任务可以结束（从而可以安全 drop
    /// 连接）——runner 等待的是"client 确实读完了"这个事实本身，不是一个赌它会在多久之内
    /// 发生的数字。
    #[tokio::test(flavor = "multi_thread")]
    async fn iroh_changeset_sends_upserts_with_kind_tag_preserved_for_both_variants() {
        let (client_conn, runner_conn, _ep1, _ep2) = connect_pair().await;
        let (client_done_tx, client_done_rx) = tokio::sync::oneshot::channel::<()>();
        let runner = tokio::spawn(async move {
            let (mut os, mut or) = runner_conn.accept_bi().await.unwrap();
            let h: DataRequestHeader = read_json_frame(&mut or).await.unwrap();
            assert_eq!(h.operation, DataOperation::SyncChangeset);
            let mut body = vec![0u8; h.body_length as usize];
            tokio::io::AsyncReadExt::read_exact(&mut or, &mut body).await.unwrap();

            let (meta_value, tar): (serde_json::Value, &[u8]) =
                forge_proto::framing::decode_meta_then_bytes(&body).expect("changeset body 应该能被 framing 正常拆包");
            assert_eq!(tar, b"tar-bytes-for-kind-check", "tar 尾部字节应该原样透传");
            // 【fix2-reviewer 收口建议 #4】不只挑 kind 字段比较——做完整 JSON 精确等值，
            // 防止一个"kind 字段对了、但顺手改坏了别的字段"的变异蒙混过关。
            assert_eq!(
                meta_value["upserts"],
                serde_json::json!([
                    {"kind": "file", "path": "a.txt", "mtimeMs": 1, "size": 1, "mode": 420, "sha256": "a".repeat(64)},
                    {"kind": "symlink", "path": "b.txt", "linkTarget": "a.txt"},
                ]),
                "序列化后的 upserts 必须跟构造时的输入逐字段精确一致（含 kind），实际: {meta_value:?}"
            );

            let resp = serde_json::to_vec(&serde_json::json!({"manifestVersion": 1})).unwrap();
            write_json_frame(
                &mut os,
                &DataResponseHeader {
                    request_id: h.request_id.clone(),
                    status: ResponseStatus::Ok,
                    mode: ResponseMode::Fixed,
                    body_length: Some(resp.len() as u64),
                    code: None,
                    message: None,
                    metadata: serde_json::json!({}),
                },
            )
            .await
            .unwrap();
            os.write_all(&resp).await.unwrap();
            // 等 client 明确说"我读完了"再结束——不是赌一个固定时长。client 侧在
            // `transport.changeset(...)` 真正返回（意味着响应已经读完）之后发送这个信号。
            let _ = client_done_rx.await;
        });

        let session = IrohSession::new_for_test(client_conn, HashSet::from([DataOperation::SyncChangeset]));
        let transport = IrohRunnerTransport::new("run_test", session);

        let meta: ChangesetMeta = serde_json::from_value(serde_json::json!({
            "baseVersion": 0,
            "upserts": [
                {"kind": "file", "path": "a.txt", "mtimeMs": 1, "size": 1, "mode": 420, "sha256": "a".repeat(64)},
                {"kind": "symlink", "path": "b.txt", "linkTarget": "a.txt"},
            ],
            "deletes": []
        }))
        .expect("构造测试用 ChangesetMeta 失败");
        // 🔴 合并笔记（合并 feature/ios-unify → main）：这条测试写在 8219db3（"流式落盘大 body
        // 避免 runner OOM"）之前，当时 `IrohRunnerTransport::changeset` 自己在内部拼
        // `encode_meta_then_bytes(&meta, &tar)`（上面 923-926 行注释描述的就是那个旧实现），
        // 调用方只需传 `meta` + `BodySource::Bytes(tar)`。8219db3 把"拼 body"这一步挪到调用方
        // （`sync::changeset::build` 预先落盘），`changeset()` 现在要求 `BodySource::File`、
        // 对 `meta` 参数直接不看（生产签名里已经是 `_meta`），构造错误的调用会在真实
        // `push_changeset_diff` 里同样发生——这里改成跟生产一致的调用方式，而不是放宽实现去
        // 迁就旧调用方式，因为"meta 由调用方预先编进 body 文件"是 8219db3 特意做的决定（避免
        // 重试时重新拼一份大 Vec）。
        let tar_bytes = b"tar-bytes-for-kind-check";
        let body = forge_proto::framing::encode_meta_then_bytes(&meta, tar_bytes).expect("拼 changeset body 失败");
        let (spool, mut spool_file) = crate::sync::SyncSpool::create("changeset-kind-tag-test").expect("创建测试用临时 body 文件失败");
        std::io::Write::write_all(&mut spool_file, &body).expect("写入测试用临时 body 文件失败");
        spool_file.sync_all().expect("持久化测试用临时 body 文件失败");
        drop(spool_file);
        let body_len = body.len() as u64;
        let resp = transport
            .changeset("proj", "sha256:x", meta, BodySource::file(spool.path().to_path_buf(), body_len))
            .await
            .expect("请求不应失败")
            .expect("应该成功");
        assert_eq!(resp.manifest_version, 1);

        // 响应已经读完（上面 `.expect("应该成功")` 已经拿到了结果），现在才通知 runner
        // 任务可以结束——这个信号本身就是"client 读完了"这件事的证明，不需要猜它发生在
        // 哪个时间点。
        let _ = client_done_tx.send(());
        runner.await.unwrap();
    }

    // ── 2026-08-28 0 字节产物事故回归：tmp+rename 落盘 ─────────────────────────────
    // 真机事故形态：日志打出「产物全量下载完成 sha256_ok=true size=210200058」，事后产物
    // 却是 0 字节。根因是 download_artifact 直接 File::create(dest)（create 即 truncate），
    // 失败路径能清零旧产物。修复后所有写盘只落在 tmp，成功后才原子 rename。下面这组测试
    // 在 stage_via_tmp 层锁语义，再在 Iroh transport 层（真机事故走的正是这条路径）复现。

    fn temp_out_dir(name: &str) -> PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "forge-client-test-stage-tmp-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn dir_entry_names(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
    }

    /// 正例：stage 成功后 dest 被替换为完整新内容，tmp 不残留——只写负例会漏掉
    /// "总是失败"的退化实现（§㊸）。
    #[tokio::test]
    async fn stage_via_tmp_replaces_dest_only_after_stage_succeeds() {
        let dir = temp_out_dir("success");
        let dest = dir.join("app.apk");
        std::fs::write(&dest, b"old artifact").unwrap();

        let outcome = stage_via_tmp(&dest, |tmp| async move {
            tokio::fs::write(&tmp, b"new complete artifact").await.unwrap();
            Ok(Ok(()))
        })
        .await;

        assert!(matches!(outcome, Ok(Ok(()))), "stage 成功应该整体成功: {outcome:?}");
        assert_eq!(std::fs::read(&dest).unwrap(), b"new complete artifact");
        assert_eq!(dir_entry_names(&dir), vec!["app.apk".to_string()], "成功后目录里应只剩 dest，无 tmp 残留");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 2026-08-31（reviewer 复核 forge-client pull.rs 的 symlink 逃逸检测时指出的不对称：
    /// 目录分量有检测、最终文件名没有）：如果 `dest` 本身是指向 out_dir 之外的 symlink，
    /// `rename(tmp, dest)` 必须替换 dest 这个符号链接条目本身，绝不能顺着它把内容写到
    /// 链接指向的位置——这正是 pull.rs 的差量写入路径改用 `stage_via_tmp` 而不是直接
    /// `tokio::fs::write(dest, ...)` 所依赖的那条底线，这里直接验证这条底线本身成立。
    #[cfg(unix)]
    #[tokio::test]
    async fn stage_via_tmp_replaces_a_symlink_at_dest_instead_of_writing_through_it() {
        let dir = temp_out_dir("dest-is-symlink");
        let outside = temp_out_dir("dest-is-symlink-outside");
        std::fs::write(outside.join("real.apk"), b"outside sentinel content").unwrap();
        let dest = dir.join("app.apk");
        std::os::unix::fs::symlink(outside.join("real.apk"), &dest).expect("创建符号链接失败");

        let outcome = stage_via_tmp(&dest, |tmp| async move {
            tokio::fs::write(&tmp, b"new complete artifact").await.unwrap();
            Ok(Ok(()))
        })
        .await;

        assert!(matches!(outcome, Ok(Ok(()))), "stage 成功应该整体成功: {outcome:?}");
        assert!(!dest.is_symlink(), "dest 应该被 rename 替换成普通文件，不再是符号链接");
        assert_eq!(std::fs::read(&dest).unwrap(), b"new complete artifact", "dest 本身应该是新内容");
        assert_eq!(
            std::fs::read(outside.join("real.apk")).unwrap(),
            b"outside sentinel content",
            "符号链接原先指向的外部文件绝不能被写穿修改"
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }

    /// 事故主形态（a）：dest 上已有完好的旧产物，下载中途 infra 失败——旧产物必须原封不动
    /// （不是 0 字节、不是半成品），tmp 清掉。
    #[tokio::test]
    async fn stage_via_tmp_infra_failure_preserves_existing_dest_and_cleans_tmp() {
        let dir = temp_out_dir("infra-preserve");
        let dest = dir.join("app.apk");
        std::fs::write(&dest, b"old verified artifact").unwrap();

        let outcome = stage_via_tmp::<(), _, _>(&dest, |tmp| async move {
            // 模拟"写了一半传输断了"：tmp 里留了半截数据，然后 infra 错误上抛。
            tokio::fs::write(&tmp, b"partial new data").await.unwrap();
            Err(anyhow!("open operation stream 失败"))
        })
        .await;

        assert!(outcome.is_err(), "stage infra 失败应该整体 Err: {outcome:?}");
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            b"old verified artifact",
            "失败的下载不能动 dest 上的旧产物——0 字节事故的核心断言"
        );
        assert_eq!(dir_entry_names(&dir), vec!["app.apk".to_string()], "失败后 tmp 必须被清理，不留半成品");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 事故主形态（b）：dest 原本不存在，下载失败——事后 dest 仍不存在，不会凭空冒出一个
    /// 0 字节文件。
    #[tokio::test]
    async fn stage_via_tmp_infra_failure_leaves_no_dest_when_dest_absent() {
        let dir = temp_out_dir("infra-absent");
        let dest = dir.join("app.apk");

        let outcome = stage_via_tmp::<(), _, _>(&dest, |tmp| async move {
            tokio::fs::write(&tmp, b"partial").await.unwrap();
            Err(anyhow!("连接断开"))
        })
        .await;

        assert!(outcome.is_err());
        assert!(!dest.exists(), "失败的下载不应该创建 dest（更不该是 0 字节的 dest）");
        assert!(dir_entry_names(&dir).is_empty(), "目录应保持空，无 tmp 残留: {:?}", dir_entry_names(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 业务拒绝（Ok(Err(Rejected))）与 infra 失败同一条纪律：不碰 dest、不留 tmp。
    #[tokio::test]
    async fn stage_via_tmp_rejected_failure_preserves_dest_and_cleans_tmp() {
        let dir = temp_out_dir("rejected");
        let dest = dir.join("app.apk");
        std::fs::write(&dest, b"old verified artifact").unwrap();

        let outcome = stage_via_tmp::<(), _, _>(&dest, |tmp| async move {
            tokio::fs::write(&tmp, b"downloaded but rejected").await.unwrap();
            Ok(Err(Rejected {
                http_status: Some(404),
                code: Some("ARTIFACT_GONE".to_string()),
                message: "artifact recycled".to_string(),
                retryable: None,
            }))
        })
        .await;

        assert!(matches!(outcome, Ok(Err(_))), "业务拒绝应该是 Ok(Err(Rejected)): {outcome:?}");
        assert_eq!(std::fs::read(&dest).unwrap(), b"old verified artifact", "被拒绝的下载不能动旧产物");
        assert_eq!(dir_entry_names(&dir), vec!["app.apk".to_string()], "拒绝路径同样要清 tmp");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 【诚实度测试，接棒原 runner.rs 那条前提已失效的用例】清理 tmp 本身失败时，错误消息
    /// 必须如实追加"清理失败/请手动删除"，不能无声吞掉——reviewer 在原实现里点名的就是
    /// 这条：消息不能断言一件没真的发生的事。
    ///
    /// 构造方式：**由 stage 闭包自己在写完 tmp 之后收紧父目录权限**——tmp 的真实路径由
    /// stage_via_tmp 传给闭包（带 pid+序号后缀，外部无法预知），闭包先写 tmp、再 chmod
    /// 0o555、再返回失败，这样"tmp 存在 + unlink 必失败"两个前提同时成立。
    #[cfg(unix)]
    #[tokio::test]
    async fn stage_via_tmp_cleanup_failure_is_reflected_in_error_not_silently_dropped() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_out_dir("cleanup-fails");
        let dest = dir.join("app.apk");
        std::fs::write(&dest, b"old verified artifact").unwrap();

        // ⚠️ 先验证前提成立（root/特殊文件系统会绕过目录写权限），不成立就跳过（同
        // runner.rs 原测试的探针纪律：探针打印原始事实，不猜）。
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let probe = dir.join(".perm-probe");
        let writable_even_when_ro = std::fs::write(&probe, b"").is_ok();
        let _ = std::fs::remove_file(&probe);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        if writable_even_when_ro {
            let _ = std::fs::remove_dir_all(&dir);
            eprintln!(
                "跳过 stage_via_tmp_cleanup_failure_is_reflected_in_error_not_silently_dropped：\
                 当前环境下 0o555 的目录仍然可写（以 root 运行，或文件系统忽略权限位）。"
            );
            return;
        }

        let tighten_dir = dir.clone();
        let outcome = stage_via_tmp::<(), _, _>(&dest, move |tmp| async move {
            tokio::fs::write(&tmp, b"partial download").await.unwrap();
            // tmp 已写好——此刻收紧目录权限，stage_via_tmp 随后的 unlink 必失败。
            std::fs::set_permissions(&tighten_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
            Err(anyhow!("下载失败"))
        })
        .await;

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        let err = outcome.expect_err("stage 失败应该是 Err");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("清理失败") || msg.contains("请手动删除"),
            "清理失败时错误消息应该如实反映，实际: {msg}"
        );
        assert_eq!(std::fs::read(&dest).unwrap(), b"old verified artifact", "无论清理成败，dest 都不能被碰");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 复核点名的加固：同进程内两次调用必须拿到不同的 tmp 路径（pid 只区分进程，
    /// 进程内序号负责同进程唯一）——将来若出现同进程并发拉同一 dest，不会互踩 tmp。
    #[test]
    fn artifact_tmp_paths_are_unique_per_call_within_a_process() {
        let dest = std::path::Path::new("/tmp/forge-test/app.apk");
        let a = artifact_tmp_path(dest);
        let b = artifact_tmp_path(dest);
        assert_ne!(a, b, "同进程内两次调用必须拿到不同 tmp 路径（复核 2026-08-28 点名加固）");
        for p in [&a, &b] {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            assert!(name.starts_with(".app.apk.tmp"), "tmp 应保持隐藏文件 + 名称前缀，实际: {name}");
            assert_eq!(p.parent(), dest.parent(), "tmp 必须与 dest 同目录（rename 才是原子操作）");
        }
    }

    /// 事故级回归（Iroh 路径——真机事故走的就是这条 transport）：假 runner 声明
    /// body_length=10 但只发 5 字节就断流。修复前：File::create(dest) 先截断、infra 错误
    /// 路径漏清理 ⇒ 已验证完好的旧产物被清零。修复后：报 infra 错误，旧产物原封不动、
    /// 目录无 tmp 残留。
    #[tokio::test(flavor = "multi_thread")]
    async fn iroh_download_artifact_midstream_failure_preserves_existing_dest() {
        let (client_conn, runner_conn, _ep1, _ep2) = connect_pair().await;
        let runner = tokio::spawn(async move {
            let (mut os, mut or) = runner_conn.accept_bi().await.unwrap();
            let h: DataRequestHeader = read_json_frame(&mut or).await.unwrap();
            assert_eq!(h.operation, DataOperation::JobArtifact);
            // 声明 10 字节，只发 5 字节然后直接 drop——模拟传输中途断流。
            let bytes = b"01234".to_vec();
            write_json_frame(
                &mut os,
                &DataResponseHeader {
                    request_id: h.request_id.clone(),
                    status: ResponseStatus::Ok,
                    mode: ResponseMode::Fixed,
                    body_length: Some(10),
                    code: None,
                    message: None,
                    metadata: serde_json::json!({"totalSize": 10, "offset": 0}),
                },
            )
            .await
            .unwrap();
            os.write_all(&bytes).await.unwrap();
            drop(os); // 断流
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        });

        let dir = temp_out_dir("iroh-midstream");
        let dest = dir.join("app.apk");
        std::fs::write(&dest, b"old verified artifact").unwrap();

        let session = IrohSession::new_for_test(client_conn, HashSet::from([DataOperation::JobArtifact]));
        let transport = IrohRunnerTransport::new("run_test", session);

        let result = transport.download_artifact("job1", 0, None, &dest, "irrelevant-sha").await;
        assert!(result.is_err(), "body 截断应该是 Err（infra），实际: {result:?}");
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            b"old verified artifact",
            "断流的下载不能把 dest 上的旧产物清零——0 字节事故的核心断言"
        );
        assert_eq!(dir_entry_names(&dir), vec!["app.apk".to_string()], "失败后无 tmp 残留");

        runner.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 正例（Iroh 路径）：完整 body + sha 匹配 → dest 落盘、无 tmp 残留。
    #[tokio::test(flavor = "multi_thread")]
    async fn iroh_download_artifact_success_writes_dest_and_leaves_no_tmp() {
        let content = b"complete artifact bytes";
        let (client_conn, runner_conn, _ep1, _ep2) = connect_pair().await;
        let runner = tokio::spawn(async move {
            let (mut os, mut or) = runner_conn.accept_bi().await.unwrap();
            let h: DataRequestHeader = read_json_frame(&mut or).await.unwrap();
            assert_eq!(h.operation, DataOperation::JobArtifact);
            write_json_frame(
                &mut os,
                &DataResponseHeader {
                    request_id: h.request_id.clone(),
                    status: ResponseStatus::Ok,
                    mode: ResponseMode::Fixed,
                    body_length: Some(content.len() as u64),
                    code: None,
                    message: None,
                    metadata: serde_json::json!({"totalSize": content.len(), "offset": 0}),
                },
            )
            .await
            .unwrap();
            os.write_all(content).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        });

        let dir = temp_out_dir("iroh-success");
        let dest = dir.join("app.apk");

        let session = IrohSession::new_for_test(client_conn, HashSet::from([DataOperation::JobArtifact]));
        let transport = IrohRunnerTransport::new("run_test", session);

        // 进度计数器：实现方每交付一段 payload 就累加，调用方用它驱动 artifact_progress 采样。
        // 这条断言是这条接线唯一的机器证据——没有它，"CountingWriter 接进了进度"只是注释。
        let received = std::sync::atomic::AtomicU64::new(0);
        let result = transport
            .download_artifact("job1", 0, Some(&received), &dest, &sha256_hex(content))
            .await;
        assert!(matches!(result, Ok(Ok(_))), "完整下载 + sha 匹配应该成功: {result:?}");
        assert_eq!(
            received.load(std::sync::atomic::Ordering::Relaxed),
            content.len() as u64,
            "Iroh 路径必须把收到的 payload 字节累加进进度计数器"
        );
        assert_eq!(std::fs::read(&dest).unwrap(), content);
        assert_eq!(dir_entry_names(&dir), vec!["app.apk".to_string()], "成功后无 tmp 残留");

        runner.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 反证测试：流式边写边算 sha256 在多段分块/小 Buf 写入下必须精确匹配，且 1 字节篡改绝不能覆盖既有目标文件。
    #[tokio::test(flavor = "multi_thread")]
    async fn iroh_download_artifact_streaming_sha256_detects_single_byte_corruption_without_touching_dest() {
        let mut content: Vec<u8> = (0..180_000u32).map(|i| (i % 251) as u8).collect();
        let expected_sha = sha256_hex(&content);
        // 服务端发送时故意篡改中间 1 字节，长度完全保持一致。
        content[90_000] ^= 0x01;

        let (client_conn, runner_conn, _ep1, _ep2) = connect_pair().await;
        let runner = tokio::spawn(async move {
            let (mut os, mut or) = runner_conn.accept_bi().await.unwrap();
            let h: DataRequestHeader = read_json_frame(&mut or).await.unwrap();
            write_json_frame(
                &mut os,
                &DataResponseHeader {
                    request_id: h.request_id.clone(),
                    status: ResponseStatus::Ok,
                    mode: ResponseMode::Fixed,
                    body_length: Some(content.len() as u64),
                    code: None,
                    message: None,
                    metadata: serde_json::json!({"totalSize": content.len(), "offset": 0}),
                },
            )
            .await
            .unwrap();
            for chunk in content.chunks(13_337) {
                os.write_all(chunk).await.unwrap();
            }
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        });

        let dir = temp_out_dir("iroh-stream-corrupt");
        let dest = dir.join("app.apk");
        std::fs::write(&dest, b"intact-previous-apk").unwrap();

        let session = IrohSession::new_for_test(client_conn, HashSet::from([DataOperation::JobArtifact]));
        let transport = IrohRunnerTransport::new("run_test", session);

        let err = transport
            .download_artifact("job1", 0, None, &dest, &expected_sha)
            .await
            .expect_err("流式 sha256 必须拦截 1 字节篡改");
        assert!(format!("{err:#}").contains("sha256 校验失败"));
        assert_eq!(std::fs::read(&dest).unwrap(), b"intact-previous-apk");
        assert_eq!(dir_entry_names(&dir), vec!["app.apk".to_string()], "失败后不得残留 tmp");

        runner.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 回归测试（L2 跨边界对接修复）：`<= 512 KiB` 小增量经 `build_compact` 走 `BodySource::Bytes`
    /// 发送 `[u32 BE meta_len][meta JSON][tar]` 复合包必须正常成功；而裸 tar（缺复合前缀）必须被拦截。
    #[tokio::test(flavor = "multi_thread")]
    async fn iroh_changeset_accepts_in_memory_compact_compound_body_and_rejects_raw_tar() {
        let (client_conn, runner_conn, _ep1, _ep2) = connect_pair().await;
        let (client_done_tx, client_done_rx) = tokio::sync::oneshot::channel::<()>();

        let meta: ChangesetMeta = serde_json::from_value(serde_json::json!({
            "baseVersion": 1,
            "upserts": [
                {"kind": "file", "path": "src/main.rs", "mtimeMs": 1, "size": 5, "mode": 420, "sha256": "b".repeat(64)}
            ],
            "deletes": []
        }))
        .expect("构造测试 ChangesetMeta 失败");
        let tar_bytes = b"inline-tar-payload";
        let expected_compound =
            forge_proto::framing::encode_meta_then_bytes(&meta, tar_bytes).expect("编码复合 body 失败");
        let expected_clone = expected_compound.clone();

        let runner = tokio::spawn(async move {
            let (mut os, mut or) = runner_conn.accept_bi().await.unwrap();
            let h: DataRequestHeader = read_json_frame(&mut or).await.unwrap();
            assert_eq!(h.operation, DataOperation::SyncChangeset);
            let mut body = vec![0u8; h.body_length as usize];
            or.read_exact(&mut body).await.unwrap();
            assert_eq!(body, expected_clone, "runner 收到的内存复合 body 必须逐字节对齐 encode_meta_then_bytes");

            let resp_body = serde_json::to_vec(&serde_json::json!({"manifestVersion": 2})).unwrap();
            write_json_frame(
                &mut os,
                &DataResponseHeader {
                    request_id: h.request_id.clone(),
                    status: ResponseStatus::Ok,
                    mode: ResponseMode::Fixed,
                    body_length: Some(resp_body.len() as u64),
                    code: None,
                    message: None,
                    metadata: serde_json::json!({}),
                },
            )
            .await
            .unwrap();
            os.write_all(&resp_body).await.unwrap();
            os.finish().unwrap();
            let _ = client_done_rx.await;
        });

        let session = IrohSession::new_for_test(client_conn, HashSet::from([DataOperation::SyncChangeset]));
        let transport = IrohRunnerTransport::new("run_test", session);

        // 反例：误传裸 tar 时，应在本地防呆门禁拦截，绝不发往 runner。
        let err = transport
            .changeset("proj", "sha256:x", meta.clone(), BodySource::Bytes(tar_bytes.to_vec()))
            .await
            .expect_err("裸 tar 缺少复合前缀必须被拒绝");
        assert!(format!("{err:#}").contains("复合格式"));

        // 正例：传入合法的 [u32 BE meta_len][meta JSON][tar] 内存复合包必须正常发送成功。
        let resp = transport
            .changeset("proj", "sha256:x", meta, BodySource::Bytes(expected_compound))
            .await
            .expect("传输不应报错")
            .expect("runner 应返回成功响应");
        assert_eq!(resp.manifest_version, 2);

        let _ = client_done_tx.send(());
        runner.await.unwrap();
    }

    /// Iroh 数据面 `download_artifact_with_options` 端到端测试：
    /// 覆盖 `zstd-patch`（+17 KiB 错位）、`zstd` 全量、老 Runner 无 `encoding` 字段兼容，
    /// 以及损坏 `zstd-patch` 返回 `Integrity + ZstdPatch` 且不破坏已有 `dest`。
    #[tokio::test]
    async fn iroh_download_artifact_with_options_supports_zstd_patch_full_legacy_and_corrupt_patch() {
        use std::io::Write as _;
        use forge_proto::artifact_encoding::{
            compute_patch_window_log, select_patch_compression_level, supports_zstd_patch,
        };
        use zstd::zstd_safe::CParameter;

        let dir = std::env::temp_dir().join(format!(
            "forge-iroh-zstd-dl-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        // 构造 2 MiB 伪随机基线 + 头部插入 17 KiB 错位的新产物
        let mut base_bytes = vec![0u8; 2 * 1024 * 1024];
        let mut s: u64 = 0x9988_7766_5544_3322;
        for chunk in base_bytes.chunks_exact_mut(8) {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            chunk.copy_from_slice(&s.to_le_bytes());
        }
        let mut new_bytes = Vec::with_capacity(base_bytes.len() + 17 * 1024);
        new_bytes.extend(std::iter::repeat_n(b'Q', 17 * 1024));
        new_bytes.extend_from_slice(&base_bytes);

        let base_path = dir.join("base.tar");
        std::fs::write(&base_path, &base_bytes).unwrap();
        let base_sha = sha256_hex(&base_bytes);
        let new_sha = sha256_hex(&new_bytes);

        let patch_wire = {
            let wlog = compute_patch_window_log(base_bytes.len() as u64, new_bytes.len() as u64);
            let level = select_patch_compression_level(base_bytes.len() as u64);
            let mut out = Vec::new();
            let mut enc = zstd::stream::write::Encoder::with_ref_prefix(&mut out, level, &base_bytes).unwrap();
            enc.set_parameter(CParameter::EnableLongDistanceMatching(true)).unwrap();
            enc.set_parameter(CParameter::WindowLog(wlog as u32)).unwrap();
            enc.set_parameter(CParameter::ChecksumFlag(true)).unwrap();
            enc.write_all(&new_bytes).unwrap();
            enc.finish().unwrap();
            out
        };
        let full_wire = zstd::stream::encode_all(&new_bytes[..], 3).unwrap();
        let corrupt_patch_wire = vec![0x28, 0xb5, 0x2f, 0xfd, 0xff, 0x00, 0xde, 0xad];

        let (client_conn, runner_conn, client_ep, runner_ep) = connect_pair().await;
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

        let patch_wire_srv = patch_wire.clone();
        let full_wire_srv = full_wire.clone();
        let new_bytes_srv = new_bytes.clone();
        let corrupt_srv = corrupt_patch_wire.clone();
        let base_sha_srv = base_sha.clone();

        let runner = tokio::spawn(async move {
            // 连续处理 4 条流：index 0 = zstd-patch，1 = zstd，2 = legacy(无 encoding)，3 = 损坏 zstd-patch
            for expected_idx in 0usize..4 {
                let (mut os, mut or) = runner_conn.accept_bi().await.unwrap();
                let h: DataRequestHeader = read_json_frame(&mut or).await.unwrap();
                assert_eq!(h.operation, DataOperation::JobArtifact);
                assert_eq!(h.metadata["index"].as_u64(), Some(expected_idx as u64));

                let (meta, payload): (serde_json::Value, &[u8]) = match expected_idx {
                    0 => {
                        assert_eq!(h.metadata["acceptEncoding"].as_str(), Some("zstd-patch,zstd"));
                        assert_eq!(h.metadata["baseSha256"].as_str(), Some(base_sha_srv.as_str()));
                        assert_eq!(h.metadata["maxWindowLog"].as_u64(), Some(31));
                        (
                            serde_json::json!({
                                "totalSize": new_bytes_srv.len(),
                                "offset": 0,
                                "encoding": "zstd-patch",
                            }),
                            &patch_wire_srv,
                        )
                    }
                    1 => {
                        assert_eq!(h.metadata["acceptEncoding"].as_str(), Some("zstd"));
                        (
                            serde_json::json!({
                                "totalSize": new_bytes_srv.len(),
                                "offset": 0,
                                "encoding": "zstd",
                            }),
                            &full_wire_srv,
                        )
                    }
                    2 => {
                        // 模拟老 Runner：忽略 acceptEncoding，响应 metadata 不含 encoding 字段
                        (
                            serde_json::json!({
                                "totalSize": new_bytes_srv.len(),
                                "offset": 0,
                            }),
                            &new_bytes_srv,
                        )
                    }
                    3 => (
                        serde_json::json!({
                            "totalSize": new_bytes_srv.len(),
                            "offset": 0,
                            "encoding": "zstd-patch",
                        }),
                        &corrupt_srv,
                    ),
                    _ => unreachable!(),
                };
                write_json_frame(
                    &mut os,
                    &DataResponseHeader {
                        request_id: h.request_id,
                        status: ResponseStatus::Ok,
                        mode: ResponseMode::Fixed,
                        body_length: Some(payload.len() as u64),
                        code: None,
                        message: None,
                        metadata: meta,
                    },
                )
                .await
                .unwrap();
                os.write_all(payload).await.unwrap();
                os.finish().unwrap();
            }
            let _ = done_rx.await;
        });

        let session = IrohSession::new_for_test(client_conn, HashSet::from([DataOperation::JobArtifact]));
        let transport = IrohRunnerTransport::new("run_test", session);

        // Case 0: zstd-patch
        let dest0 = dir.join("out0.tar");
        if supports_zstd_patch() {
            let outcome = transport
                .download_artifact_with_options(
                    "job_zstd",
                    0,
                    None,
                    &dest0,
                    &new_sha,
                    &ArtifactDownloadOptions {
                        accept_encoding: Some("zstd-patch,zstd"),
                        base_sha256: Some(&base_sha),
                        base_path: Some(&base_path),
                        max_window_log: Some(31),
                    },
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(outcome.encoding, ArtifactEncoding::ZstdPatch);
            assert_eq!(outcome.bytes_transferred, patch_wire.len() as u64);
            assert_eq!(std::fs::read(&dest0).unwrap(), new_bytes);
        }

        // Case 1: zstd full
        let dest1 = dir.join("out1.tar");
        let outcome1 = transport
            .download_artifact_with_options(
                "job_zstd",
                1,
                None,
                &dest1,
                &new_sha,
                &ArtifactDownloadOptions {
                    accept_encoding: Some("zstd"),
                    base_sha256: None,
                    base_path: None,
                    max_window_log: Some(31),
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome1.encoding, ArtifactEncoding::Zstd);
        assert_eq!(outcome1.bytes_transferred, full_wire.len() as u64);
        assert_eq!(std::fs::read(&dest1).unwrap(), new_bytes);

        // Case 2: 老 Runner（无 encoding 字段）
        let dest2 = dir.join("out2.tar");
        let outcome2 = transport
            .download_artifact_with_options(
                "job_zstd",
                2,
                None,
                &dest2,
                &new_sha,
                &ArtifactDownloadOptions {
                    accept_encoding: Some("zstd"),
                    base_sha256: None,
                    base_path: None,
                    max_window_log: Some(31),
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome2.encoding, ArtifactEncoding::Identity);
        assert_eq!(outcome2.bytes_transferred, new_bytes.len() as u64);
        assert_eq!(std::fs::read(&dest2).unwrap(), new_bytes);

        // Case 3: 损坏 zstd-patch -> 返回 Integrity + ZstdPatch，且不破坏已有 dest3
        let dest3 = dir.join("out3.tar");
        std::fs::write(&dest3, b"existing-good-dest").unwrap();
        let err = transport
            .download_artifact_with_options(
                "job_zstd",
                3,
                None,
                &dest3,
                &new_sha,
                &ArtifactDownloadOptions {
                    accept_encoding: Some("zstd-patch,zstd"),
                    base_sha256: Some(&base_sha),
                    base_path: Some(&base_path),
                    max_window_log: Some(31),
                },
            )
            .await
            .unwrap_err();
        let dl_err = err.downcast_ref::<ArtifactDownloadError>().unwrap();
        assert_eq!(dl_err.kind, DownloadFailureKind::Integrity);
        assert_eq!(dl_err.encoding, ArtifactEncoding::ZstdPatch);
        assert_eq!(std::fs::read(&dest3).unwrap(), b"existing-good-dest");

        let _ = done_tx.send(());
        runner.await.unwrap();
        client_ep.close().await;
        runner_ep.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
