//! 通用产物 `zstd` 全量压缩与 `zstd-patch` 差量拉取（Client 侧）。
//!
//! 本模块承担三项职责：
//! 1. [`StreamingArtifactSink`]：HTTP 与 Iroh **共用**的流式接收、边收边还原（`identity` / `zstd` /
//!    `zstd-patch`）、边写 `.tmp` 边计算 `Sha256` 落盘器，避免把大产物整读进内存；
//! 2. [`find_local_tar_baseline`] / [`compute_file_sha256`]：为 `.tar` 产物查找同构本地基线
//!    （兼容普通 `out_dir` 与 `--task` 隔离 `delta_baseline_dir`）并流式计算基线 SHA-256；
//! 3. [`pull_with_zstd_negotiation`]：执行编码协商拉取，并在 `zstd-patch` 还原/校验失败时
//!    自动丢弃 `.tmp`、保留 `dest` 原样、记 `checksum_mismatch` 警告并退回 `zstd` 全量重拉。
//!
//! ## Manager 观测红线
//! `manager/schema/common.ts` 的 `pullFallbackReason` 是严格 6 值枚举：
//! `no_cache | range_unsupported | too_many_changed | checksum_mismatch | infra_error | write_failed`。
//! 服务端返回的细粒度诊断头（如 `base_miss` / `busy` / `window_exceeded`）**只写本地 tracing 日志**，
//! 绝不直接写入 `ArtifactObservation.fallback_reason`。

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use forge_proto::artifact_encoding::{
    ArtifactEncoding, MAX_PATCH_BASE_BYTES, MIN_PATCH_BASE_BYTES,
    default_supported_artifact_encodings, is_already_compressed_artifact, is_zstd_delta_candidate,
    max_supported_window_log, supports_zstd_patch,
};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

use crate::api::Rejected;
use crate::network::transport::{
    ArtifactDownloadError, ArtifactDownloadOptions, DownloadFailureKind, DownloadOutcome,
    RunnerTransport,
};
use crate::pull::observation::ArtifactMode;

/// 流式落盘与解码 I/O 缓冲区大小（256 KiB）。
const STREAM_IO_BUF_SIZE: usize = 256 * 1024;

/// 异步网络读取与同步阻塞 zstd 解码线程之间的有界背压队列深度。
const DECODE_CHANNEL_CAPACITY: usize = 16;

/// 与 `manager/schema/common.ts` `pullFallbackReason` 严格 1:1 对齐的 6 值受检枚举。
/// 通过类型约束确保 `zstd-delta` 路径在任何分支上都不可能向 Manager 上报枚举外字符串。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum ManagerPullFallbackReason {
    NoCache,
    RangeUnsupported,
    TooManyChanged,
    ChecksumMismatch,
    InfraError,
    WriteFailed,
}

impl ManagerPullFallbackReason {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::NoCache => "no_cache",
            Self::RangeUnsupported => "range_unsupported",
            Self::TooManyChanged => "too_many_changed",
            Self::ChecksumMismatch => "checksum_mismatch",
            Self::InfraError => "infra_error",
            Self::WriteFailed => "write_failed",
        }
    }
}

/// 在本地找到的可用于 `zstd-patch` 差量还原的 `.tar` 基线文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocalTarBaseline {
    pub path: PathBuf,
    pub size: u64,
}

/// 编码协商拉取成功后的结构化结果，供 `cli/pull.rs` 统一打印终端摘要与上报观测。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ZstdPullSuccess {
    /// 最终交付成功的编码方式（`ZstdPatch` / `Zstd` / `Identity`）。
    pub encoding: ArtifactEncoding,
    /// 本次拉取实际经网络传输的总 wire 字节数（若触发 `checksum_mismatch` 自动回退，含失败 patch 字节 + 重拉全量字节）。
    pub total_transferred_bytes: u64,
    /// 最终成功这一次下载的 wire 字节数（用于终端吞吐率与单次节省率展示）。
    pub final_wire_bytes: u64,
    /// 最终成功这一次下载的耗时。
    pub final_elapsed: Duration,
    /// 映射到 Manager 协议的模式（`Delta` / `Full` / `FallbackFull`）。
    pub observation_mode: ArtifactMode,
    /// 映射到 Manager 6 值枚举的回退原因（仅在二次回退重拉时为 `Some`）。
    pub fallback_reason: Option<ManagerPullFallbackReason>,
    /// 服务端在响应头/metadata 中附带的细粒度降级原因（仅用于本地日志）。
    pub server_fallback_reason: Option<String>,
}

/// 包装失败时携带回退上下文（若在 `checksum_mismatch` 自动退回重拉阶段再次失败，
/// 需要保留第一轮失败 patch 的字节与 `checksum_mismatch` 原因，避免丢失观测事实）。
#[derive(Debug)]
pub(crate) struct ZstdPullFailure {
    pub fallback_reason: Option<ManagerPullFallbackReason>,
    pub probe_bytes: u64,
    pub error: ZstdPullError,
}

#[derive(Debug)]
pub(crate) enum ZstdPullError {
    Rejected(Rejected),
    Infra(anyhow::Error),
}

/// 为非 `.apk` 产物查找本地 `.tar` 基线。
///
/// 优先使用 `dest`（普通 `forge pull` 就地覆盖路径）；若 `dest` 不存在（例如 `--task` 独占 `raw/`
/// 目录），再检查 `delta_baseline_dir` 中通过相同安全路径映射得到的持久化基线（并复验目录边界防 symlink 逃逸）。
pub(crate) fn find_local_tar_baseline<F, G>(
    dest: &Path,
    delta_baseline_dir: Option<&Path>,
    name: &str,
    map_baseline_path: F,
    stays_within: G,
) -> Option<LocalTarBaseline>
where
    F: FnOnce(&Path) -> PathBuf,
    G: FnOnce(&Path, &Path) -> bool,
{
    if !supports_zstd_patch() || !is_zstd_delta_candidate(name) {
        return None;
    }

    if let Some(found) = inspect_tar_baseline_file(dest) {
        return Some(found);
    }

    let baseline_dir = delta_baseline_dir?;
    let candidate = map_baseline_path(baseline_dir);
    if candidate == dest {
        return None;
    }
    if let Some(parent) = candidate.parent()
        && !stays_within(baseline_dir, parent)
    {
        return None;
    }
    inspect_tar_baseline_file(&candidate)
}

fn inspect_tar_baseline_file(path: &Path) -> Option<LocalTarBaseline> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let size = meta.len();
    if !(MIN_PATCH_BASE_BYTES..=MAX_PATCH_BASE_BYTES).contains(&size) {
        return None;
    }
    Some(LocalTarBaseline {
        path: path.to_path_buf(),
        size,
    })
}

/// 在后台阻塞线程池流式计算本地基线文件 SHA-256（小写 64 位 hex），不阻塞 tokio 调度线程。
pub(crate) async fn compute_file_sha256(path: PathBuf) -> Result<String> {
    tokio::task::spawn_blocking(move || compute_file_sha256_sync(&path))
        .await
        .context("计算本地基线 SHA-256 任务异常退出")?
}

fn compute_file_sha256_sync(path: &Path) -> Result<String> {
    let file = File::open(path).with_context(|| format!("打开本地基线文件失败: {}", path.display()))?;
    let mut reader = BufReader::with_capacity(STREAM_IO_BUF_SIZE, file);
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; STREAM_IO_BUF_SIZE];
    loop {
        let n = reader
            .read(&mut buf)
            .with_context(|| format!("读取本地基线文件失败: {}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_sha256(&hasher.finalize()))
}

fn hex_sha256(digest: &[u8]) -> String {
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// 把任意单文件产物交给编码协商路径下载：
/// - `.tar`（非 `.tar.gz`/`.tar.zst`）：64 位且找到本地基线时尝试 `zstd-patch,zstd`，
///   若 `zstd-patch` 解码/校验失败（`Integrity`），丢弃 `.tmp`、记 `checksum_mismatch` 警告并自动重拉 `zstd` 全量；
/// - 其余未压缩产物：直接请求 `zstd` 全量（老 Runner 自动忽略头原样返回 `identity`）；
/// - 已压缩产物（`.zip`/`.tar.gz`/`.ipa` 等）：不发编码协商头，原样 `identity` 下载。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn pull_with_zstd_negotiation(
    transport: &dyn RunnerTransport,
    job_id: &str,
    index: u64,
    name: &str,
    artifact_size: u64,
    expected_sha256: &str,
    dest: &Path,
    baseline: Option<LocalTarBaseline>,
    meter: &crate::pull::progress::PullMeter,
    emitter: crate::cli::output::Emitter,
) -> std::result::Result<ZstdPullSuccess, ZstdPullFailure> {
    // 1. 已压缩产物不走 zstd 协商，避免任何多余请求头或协商开销。
    if is_already_compressed_artifact(name) {
        meter.begin_full(artifact_size);
        let started = Instant::now();
        let outcome = run_single_download(
            transport,
            job_id,
            index,
            Some(meter.counter()),
            dest,
            expected_sha256,
            &ArtifactDownloadOptions::default(),
            None,
            0,
        )
        .await?;
        return Ok(ZstdPullSuccess {
            encoding: outcome.encoding,
            total_transferred_bytes: outcome.bytes_transferred,
            final_wire_bytes: outcome.bytes_transferred,
            final_elapsed: started.elapsed(),
            observation_mode: ArtifactMode::Full,
            fallback_reason: None,
            server_fallback_reason: outcome.server_fallback_reason,
        });
    }

    // 2. `.tar` 且本地存在合规模基线（且当前 64 位支持 zstd-patch）：先算基线 hash 并尝试协商 `zstd-patch,zstd`。
    if let Some(base) = baseline {
        match compute_file_sha256(base.path.clone()).await {
            Ok(base_sha) => {
                meter.begin_delta();
                let started = Instant::now();
                let accept = default_supported_artifact_encodings();
                let opts = ArtifactDownloadOptions {
                    accept_encoding: Some(accept),
                    base_sha256: Some(&base_sha),
                    base_path: Some(&base.path),
                    max_window_log: Some(max_supported_window_log()),
                };
                match transport
                    .download_artifact_with_options(
                        job_id,
                        index,
                        Some(meter.counter()),
                        dest,
                        expected_sha256,
                        &opts,
                    )
                    .await
                {
                    Ok(Ok(outcome)) => {
                        let elapsed = started.elapsed();
                        let observation_mode = if outcome.encoding == ArtifactEncoding::ZstdPatch {
                            ArtifactMode::Delta
                        } else {
                            if let Some(ref reason) = outcome.server_fallback_reason {
                                tracing::info!(
                                    kind = "zstd_pull",
                                    job_id = %job_id,
                                    artifact = %name,
                                    encoding = outcome.encoding.as_str(),
                                    server_fallback_reason = %reason,
                                    "zstd-patch 协商由服务端直接降级为全量传输"
                                );
                            }
                            ArtifactMode::Full
                        };
                        return Ok(ZstdPullSuccess {
                            encoding: outcome.encoding,
                            total_transferred_bytes: outcome.bytes_transferred,
                            final_wire_bytes: outcome.bytes_transferred,
                            final_elapsed: elapsed,
                            observation_mode,
                            fallback_reason: None,
                            server_fallback_reason: outcome.server_fallback_reason,
                        });
                    }
                    Ok(Err(rejected)) => {
                        return Err(ZstdPullFailure {
                            fallback_reason: None,
                            probe_bytes: 0,
                            error: ZstdPullError::Rejected(rejected),
                        });
                    }
                    Err(err) => {
                        // 仅当 `zstd-patch` 还原/校验失败（Integrity）时，自动丢弃 .tmp（stage_via_tmp 已完成）
                        // 并退回 `zstd` 全量重拉；网络/磁盘错误不盲目掩盖，直接按常规失败上报。
                        let patch_integrity_bytes = err
                            .downcast_ref::<ArtifactDownloadError>()
                            .filter(|d| {
                                d.kind == DownloadFailureKind::Integrity
                                    && d.encoding == ArtifactEncoding::ZstdPatch
                            })
                            .map(|d| d.bytes_received);

                        if let Some(probe_bytes) = patch_integrity_bytes {
                            tracing::warn!(
                                kind = "zstd_pull",
                                reason = "checksum_mismatch",
                                job_id = %job_id,
                                artifact = %name,
                                patch_bytes = probe_bytes,
                                error = %format!("{err:#}"),
                                "zstd-patch 还原或校验失败，已丢弃临时文件并自动退回 zstd 全量重拉"
                            );
                            emitter.human_stdout(
                                "  差量(zstd) 校验失败（checksum_mismatch），自动退回全量(zstd)重拉"
                                    .to_string(),
                            );
                            meter.begin_full(artifact_size);
                            let retry_started = Instant::now();
                            let full_opts = ArtifactDownloadOptions {
                                accept_encoding: Some(ArtifactEncoding::Zstd.as_str()),
                                base_sha256: None,
                                base_path: None,
                                max_window_log: Some(max_supported_window_log()),
                            };
                            let full_outcome = run_single_download(
                                transport,
                                job_id,
                                index,
                                Some(meter.counter()),
                                dest,
                                expected_sha256,
                                &full_opts,
                                Some(ManagerPullFallbackReason::ChecksumMismatch),
                                probe_bytes,
                            )
                            .await?;
                            return Ok(ZstdPullSuccess {
                                encoding: full_outcome.encoding,
                                total_transferred_bytes: probe_bytes
                                    .saturating_add(full_outcome.bytes_transferred),
                                final_wire_bytes: full_outcome.bytes_transferred,
                                final_elapsed: retry_started.elapsed(),
                                observation_mode: ArtifactMode::FallbackFull,
                                fallback_reason: Some(ManagerPullFallbackReason::ChecksumMismatch),
                                server_fallback_reason: full_outcome.server_fallback_reason,
                            });
                        }

                        return Err(ZstdPullFailure {
                            fallback_reason: None,
                            probe_bytes: 0,
                            error: ZstdPullError::Infra(err),
                        });
                    }
                }
            }
            Err(err) => {
                tracing::warn!(
                    kind = "zstd_pull",
                    job_id = %job_id,
                    artifact = %name,
                    baseline = %base.path.display(),
                    error = %format!("{err:#}"),
                    "计算本地 .tar 基线 SHA-256 失败，跳过 zstd-patch 直接请求 zstd 全量"
                );
            }
        }
    }

    // 3. 无本地基线（或 32 位平台 / 基线哈希计算失败 / 其它非压缩通用产物）：直接请求 `zstd` 全量。
    meter.begin_full(artifact_size);
    let started = Instant::now();
    let full_opts = ArtifactDownloadOptions {
        accept_encoding: Some(ArtifactEncoding::Zstd.as_str()),
        base_sha256: None,
        base_path: None,
        max_window_log: Some(max_supported_window_log()),
    };
    let outcome = run_single_download(
        transport,
        job_id,
        index,
        Some(meter.counter()),
        dest,
        expected_sha256,
        &full_opts,
        None,
        0,
    )
    .await?;
    Ok(ZstdPullSuccess {
        encoding: outcome.encoding,
        total_transferred_bytes: outcome.bytes_transferred,
        final_wire_bytes: outcome.bytes_transferred,
        final_elapsed: started.elapsed(),
        observation_mode: ArtifactMode::Full,
        fallback_reason: None,
        server_fallback_reason: outcome.server_fallback_reason,
    })
}

#[allow(clippy::too_many_arguments)]
async fn run_single_download(
    transport: &dyn RunnerTransport,
    job_id: &str,
    index: u64,
    received: Option<&AtomicU64>,
    dest: &Path,
    expected_sha256: &str,
    options: &ArtifactDownloadOptions<'_>,
    fallback_reason: Option<ManagerPullFallbackReason>,
    probe_bytes: u64,
) -> std::result::Result<DownloadOutcome, ZstdPullFailure> {
    match transport
        .download_artifact_with_options(job_id, index, received, dest, expected_sha256, options)
        .await
    {
        Ok(Ok(outcome)) => Ok(outcome),
        Ok(Err(rejected)) => Err(ZstdPullFailure {
            fallback_reason,
            probe_bytes,
            error: ZstdPullError::Rejected(rejected),
        }),
        Err(err) => Err(ZstdPullFailure {
            fallback_reason,
            probe_bytes,
            error: ZstdPullError::Infra(err),
        }),
    }
}

/// 解析响应编码头/metadata：缺省按老 Runner 语义视为 `Identity`，未知值返回确定性错误拒绝静默写脏文件。
pub(crate) fn parse_response_encoding(raw: Option<&str>) -> Result<ArtifactEncoding> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(ArtifactEncoding::Identity);
    };
    ArtifactEncoding::from_wire(raw)
        .ok_or_else(|| anyhow!("服务端返回了不支持的产物编码 `{raw}`，已中止下载以防落盘损坏文件"))
}

// ── HTTP 与 Iroh 共用的流式还原 + SHA-256 校验落盘器 ─────────────────────────

/// 同步写盘同时计算还原后字节的 SHA-256，并区分写盘 I/O 失败与 zstd 解码失败。
struct HashingBufWriter {
    inner: BufWriter<File>,
    hasher: Sha256,
    disk_error: bool,
}

impl HashingBufWriter {
    fn new(file: File) -> Self {
        Self {
            inner: BufWriter::with_capacity(STREAM_IO_BUF_SIZE, file),
            hasher: Sha256::new(),
            disk_error: false,
        }
    }

    fn flush_and_finalize(mut self) -> Result<String, (DownloadFailureKind, anyhow::Error)> {
        if let Err(err) = self.inner.flush() {
            return Err((
                DownloadFailureKind::LocalDisk,
                anyhow::Error::new(err).context("flush 解码产物临时文件失败"),
            ));
        }
        // 在返回之前确保 File 句柄完全释放，避免后续 atomic rename 遇文件句柄占用。
        drop(self.inner);
        Ok(hex_sha256(&self.hasher.finalize()))
    }
}

impl Write for HashingBufWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.inner.write(buf) {
            Ok(n) => {
                self.hasher.update(&buf[..n]);
                Ok(n)
            }
            Err(err) => {
                self.disk_error = true;
                Err(err)
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.inner.flush() {
            Ok(()) => Ok(()),
            Err(err) => {
                self.disk_error = true;
                Err(err)
            }
        }
    }
}

enum SinkInner {
    Identity {
        writer: Box<tokio::io::BufWriter<tokio::fs::File>>,
        hasher: Sha256,
    },
    Zstd {
        tx: Option<mpsc::Sender<Vec<u8>>>,
        join: Option<tokio::task::JoinHandle<Result<String, (DownloadFailureKind, anyhow::Error)>>>,
    },
}

/// HTTP 与 Iroh 共用的流式产物落盘器：
/// - `Identity`：异步流式写入 `tmp` + 同步更新 `Sha256`；
/// - `Zstd` / `ZstdPatch`：有界通道背压喂给 `spawn_blocking` 解码线程，边收边还原边算 `Sha256`；
/// - `finish()` 在所有编码路径上校验 `actual_sha256 == expected_sha256`，不符返回
///   `ArtifactDownloadError { kind: DownloadFailureKind::Integrity, encoding, bytes_received }`。
pub(crate) struct StreamingArtifactSink<'a> {
    encoding: ArtifactEncoding,
    bytes_received: u64,
    progress: Option<&'a AtomicU64>,
    tmp_path: PathBuf,
    dest_display: String,
    expected_sha256: String,
    inner: SinkInner,
}

impl<'a> StreamingArtifactSink<'a> {
    pub(crate) async fn create(
        tmp_path: &Path,
        dest: &Path,
        encoding: ArtifactEncoding,
        base_path: Option<&Path>,
        expected_sha256: &str,
        progress: Option<&'a AtomicU64>,
    ) -> Result<Self> {
        let dest_display = dest.display().to_string();
        match encoding {
            ArtifactEncoding::Identity => {
                let file = tokio::fs::File::create(tmp_path).await.map_err(|err| {
                    anyhow::Error::new(ArtifactDownloadError {
                        bytes_received: 0,
                        kind: DownloadFailureKind::LocalDisk,
                        encoding,
                        source: anyhow::Error::new(err)
                            .context(format!("创建产物文件失败: {}", tmp_path.display())),
                    })
                })?;
                Ok(Self {
                    encoding,
                    bytes_received: 0,
                    progress,
                    tmp_path: tmp_path.to_path_buf(),
                    dest_display,
                    expected_sha256: expected_sha256.to_string(),
                    inner: SinkInner::Identity {
                        writer: Box::new(tokio::io::BufWriter::with_capacity(STREAM_IO_BUF_SIZE, file)),
                        hasher: Sha256::new(),
                    },
                })
            }
            ArtifactEncoding::Zstd | ArtifactEncoding::ZstdPatch => {
                if encoding == ArtifactEncoding::ZstdPatch {
                    if !supports_zstd_patch() {
                        return Err(anyhow::Error::new(ArtifactDownloadError {
                            bytes_received: 0,
                            kind: DownloadFailureKind::Integrity,
                            encoding,
                            source: anyhow!("当前平台不支持 zstd-patch 大窗口解码"),
                        }));
                    }
                    if base_path.is_none() {
                        return Err(anyhow::Error::new(ArtifactDownloadError {
                            bytes_received: 0,
                            kind: DownloadFailureKind::Integrity,
                            encoding,
                            source: anyhow!("服务端返回了 zstd-patch，但客户端未提供本地基线路径"),
                        }));
                    }
                }

                let tmp_owned = tmp_path.to_path_buf();
                let base_owned = base_path.map(Path::to_path_buf);
                let (tx, rx) = mpsc::channel::<Vec<u8>>(DECODE_CHANNEL_CAPACITY);
                let join = tokio::task::spawn_blocking(move || {
                    run_blocking_zstd_decode(rx, &tmp_owned, encoding, base_owned.as_deref())
                });

                Ok(Self {
                    encoding,
                    bytes_received: 0,
                    progress,
                    tmp_path: tmp_path.to_path_buf(),
                    dest_display,
                    expected_sha256: expected_sha256.to_string(),
                    inner: SinkInner::Zstd {
                        tx: Some(tx),
                        join: Some(join),
                    },
                })
            }
        }
    }

    /// 写入一段刚从网络收下的 wire 字节。
    pub(crate) async fn write_chunk(&mut self, chunk: &[u8]) -> Result<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        let len = chunk.len() as u64;
        self.bytes_received = self.bytes_received.saturating_add(len);
        if let Some(counter) = self.progress {
            counter.fetch_add(len, Ordering::Relaxed);
        }

        match &mut self.inner {
            SinkInner::Identity { writer, hasher } => {
                hasher.update(chunk);
                if let Err(err) = writer.write_all(chunk).await {
                    return Err(anyhow::Error::new(ArtifactDownloadError {
                        bytes_received: self.bytes_received,
                        kind: DownloadFailureKind::LocalDisk,
                        encoding: self.encoding,
                        source: anyhow::Error::new(err)
                            .context(format!("写入产物文件失败: {}", self.tmp_path.display())),
                    }));
                }
                Ok(())
            }
            SinkInner::Zstd { tx, join } => {
                let send_failed = match tx.as_ref() {
                    Some(sender) => sender.send(chunk.to_vec()).await.is_err(),
                    None => true,
                };
                if send_failed {
                    // 解码线程已提前退出，拉取其真实错误原因而不是报模糊的 channel closed。
                    let _ = tx.take();
                    if let Some(handle) = join.take() {
                        return Err(self.unwrap_decode_join_error(handle).await);
                    }
                    return Err(anyhow::Error::new(ArtifactDownloadError {
                        bytes_received: self.bytes_received,
                        kind: DownloadFailureKind::Integrity,
                        encoding: self.encoding,
                        source: anyhow!("zstd 解码任务已提前终止"),
                    }));
                }
                Ok(())
            }
        }
    }

    /// 网络流正常读到 EOF 后收口：刷新缓冲区、确保 zstd 帧完整、关闭文件/mmap 句柄并比对 SHA-256。
    pub(crate) async fn finish(mut self) -> Result<u64> {
        let actual_sha256 = match &mut self.inner {
            SinkInner::Identity { writer, hasher } => {
                if let Err(err) = writer.flush().await {
                    return Err(anyhow::Error::new(ArtifactDownloadError {
                        bytes_received: self.bytes_received,
                        kind: DownloadFailureKind::LocalDisk,
                        encoding: self.encoding,
                        source: anyhow::Error::new(err)
                            .context(format!("flush 产物文件失败: {}", self.tmp_path.display())),
                    }));
                }
                let digest = hasher.finalize_reset();
                hex_sha256(&digest)
            }
            SinkInner::Zstd { tx, join } => {
                // 关闭发送端通知阻塞解码线程收尾校验完整帧。
                drop(tx.take());
                let Some(handle) = join.take() else {
                    return Err(anyhow::Error::new(ArtifactDownloadError {
                        bytes_received: self.bytes_received,
                        kind: DownloadFailureKind::Integrity,
                        encoding: self.encoding,
                        source: anyhow!("zstd 解码任务句柄缺失"),
                    }));
                };
                match handle.await {
                    Ok(Ok(sha)) => sha,
                    Ok(Err((kind, source))) => {
                        return Err(anyhow::Error::new(ArtifactDownloadError {
                            bytes_received: self.bytes_received,
                            kind,
                            encoding: self.encoding,
                            source,
                        }));
                    }
                    Err(join_err) => {
                        return Err(anyhow::Error::new(ArtifactDownloadError {
                            bytes_received: self.bytes_received,
                            kind: DownloadFailureKind::Integrity,
                            encoding: self.encoding,
                            source: anyhow!("zstd 解码线程异常退出: {join_err}"),
                        }));
                    }
                }
            }
        };

        // 显式释放内部文件句柄后再校验返回（保证 rename 前句柄彻底关闭）。
        drop(self.inner);

        if actual_sha256 != self.expected_sha256 {
            return Err(anyhow::Error::new(ArtifactDownloadError {
                bytes_received: self.bytes_received,
                kind: DownloadFailureKind::Integrity,
                encoding: self.encoding,
                source: anyhow!(
                    "产物 sha256 校验失败（本次下载已丢弃，未影响 {} 上的已有文件）：期望 {}，实际 {}",
                    self.dest_display,
                    self.expected_sha256,
                    actual_sha256
                ),
            }));
        }

        Ok(self.bytes_received)
    }

    /// 构造网络断流错误，并显式关闭解码通道等待后台线程安全退出释放 fd/mmap，再交由 `stage_via_tmp` 删 `.tmp`。
    pub(crate) async fn abort_with_network_error(mut self, source: anyhow::Error) -> anyhow::Error {
        if let SinkInner::Zstd { tx, join } = &mut self.inner {
            drop(tx.take());
            if let Some(handle) = join.take() {
                let _ = handle.await;
            }
        }
        anyhow::Error::new(ArtifactDownloadError {
            bytes_received: self.bytes_received,
            kind: DownloadFailureKind::Network,
            encoding: self.encoding,
            source,
        })
    }

    async fn unwrap_decode_join_error(
        &self,
        handle: tokio::task::JoinHandle<Result<String, (DownloadFailureKind, anyhow::Error)>>,
    ) -> anyhow::Error {
        match handle.await {
            Ok(Err((kind, source))) => anyhow::Error::new(ArtifactDownloadError {
                bytes_received: self.bytes_received,
                kind,
                encoding: self.encoding,
                source,
            }),
            Ok(Ok(_)) => anyhow::Error::new(ArtifactDownloadError {
                bytes_received: self.bytes_received,
                kind: DownloadFailureKind::Integrity,
                encoding: self.encoding,
                source: anyhow!("zstd 解码线程在流结束前提前返回"),
            }),
            Err(join_err) => anyhow::Error::new(ArtifactDownloadError {
                bytes_received: self.bytes_received,
                kind: DownloadFailureKind::Integrity,
                encoding: self.encoding,
                source: anyhow!("zstd 解码线程异常退出: {join_err}"),
            }),
        }
    }
}

/// 阻塞解码线程：支持普通 `zstd` 与 64 位 `zstd-patch`（只读 mmap 本地基线 + `WindowLogMax(31)`），
/// 通过 `zio::Writer::finish()` 强制检测截断帧，并返回还原后产物的 SHA-256。
fn run_blocking_zstd_decode(
    mut rx: mpsc::Receiver<Vec<u8>>,
    tmp_path: &Path,
    encoding: ArtifactEncoding,
    base_path: Option<&Path>,
) -> Result<String, (DownloadFailureKind, anyhow::Error)> {
    let out_file = File::create(tmp_path).map_err(|err| {
        (
            DownloadFailureKind::LocalDisk,
            anyhow::Error::new(err).context(format!("创建解码产物临时文件失败: {}", tmp_path.display())),
        )
    })?;
    let hashing = HashingBufWriter::new(out_file);

    match encoding {
        ArtifactEncoding::Zstd => {
            let mut raw = zstd::stream::raw::Decoder::new().map_err(|err| {
                (
                    DownloadFailureKind::Integrity,
                    anyhow::Error::new(err).context("初始化 zstd 解码器失败"),
                )
            })?;
            raw.set_parameter(zstd::zstd_safe::DParameter::WindowLogMax(
                u32::from(max_supported_window_log()),
            ))
            .map_err(|err| {
                (
                    DownloadFailureKind::Integrity,
                    anyhow::Error::new(err).context("设置 zstd WindowLogMax 失败"),
                )
            })?;
            drive_zstd_zio_writer(&mut rx, hashing, raw)
        }
        ArtifactEncoding::ZstdPatch => {
            #[cfg(target_pointer_width = "64")]
            {
                let Some(base_path) = base_path else {
                    return Err((
                        DownloadFailureKind::Integrity,
                        anyhow!("zstd-patch 缺少本地基线文件路径"),
                    ));
                };
                let base_file = File::open(base_path).map_err(|err| {
                    (
                        DownloadFailureKind::Integrity,
                        anyhow::Error::new(err)
                            .context(format!("打开本地 zstd-patch 基线失败: {}", base_path.display())),
                    )
                })?;
                let base_meta = base_file.metadata().map_err(|err| {
                    (
                        DownloadFailureKind::Integrity,
                        anyhow::Error::new(err).context("读取本地基线元数据失败"),
                    )
                })?;
                let base_size = base_meta.len();
                if !(MIN_PATCH_BASE_BYTES..=MAX_PATCH_BASE_BYTES).contains(&base_size) {
                    return Err((
                        DownloadFailureKind::Integrity,
                        anyhow!("本地基线大小 {base_size} 超出 zstd-patch 允许窗口范围"),
                    ));
                }

                // SAFETY: 仅只读映射本地基线文件供 zstd-patch 参考前缀使用；即使基线被外部修改，
                // 还原后的字节仍会强制经过整文件 SHA-256 校验，不符立即丢弃 .tmp 并自动退回全量。
                // 并且 `mmap` 与 `base_file` 在本函数返回前显式 drop，绝不拖延到 rename 阶段。
                let mmap = unsafe { memmap2::Mmap::map(&base_file) }.map_err(|err| {
                    (
                        DownloadFailureKind::Integrity,
                        anyhow::Error::new(err)
                            .context(format!("mmap 本地基线失败: {}", base_path.display())),
                    )
                })?;

                let result = {
                    let mut raw =
                        zstd::stream::raw::Decoder::with_ref_prefix(&mmap[..]).map_err(|err| {
                            (
                                DownloadFailureKind::Integrity,
                                anyhow::Error::new(err).context("加载 zstd-patch 参考前缀失败"),
                            )
                        })?;
                    raw.set_parameter(zstd::zstd_safe::DParameter::WindowLogMax(
                        u32::from(max_supported_window_log()),
                    ))
                    .map_err(|err| {
                        (
                            DownloadFailureKind::Integrity,
                            anyhow::Error::new(err).context("设置 zstd-patch WindowLogMax 失败"),
                        )
                    })?;
                    drive_zstd_zio_writer(&mut rx, hashing, raw)
                };
                drop(mmap);
                drop(base_file);
                result
            }
            #[cfg(not(target_pointer_width = "64"))]
            {
                let _ = (base_path, hashing, &mut rx);
                Err((
                    DownloadFailureKind::Integrity,
                    anyhow!("非 64 位平台不支持 zstd-patch 大窗口解码"),
                ))
            }
        }
        ArtifactEncoding::Identity => Err((
            DownloadFailureKind::Integrity,
            anyhow!("identity 编码不应进入 zstd 解码线程"),
        )),
    }
}

fn drive_zstd_zio_writer(
    rx: &mut mpsc::Receiver<Vec<u8>>,
    hashing: HashingBufWriter,
    raw: zstd::stream::raw::Decoder<'_>,
) -> Result<String, (DownloadFailureKind, anyhow::Error)> {
    let mut writer = zstd::stream::zio::Writer::new_with_capacity(hashing, raw, STREAM_IO_BUF_SIZE);
    let mut total_wire_bytes: u64 = 0;

    while let Some(chunk) = rx.blocking_recv() {
        total_wire_bytes = total_wire_bytes.saturating_add(chunk.len() as u64);
        if let Err(err) = writer.write_all(&chunk) {
            let kind = if writer.writer().disk_error {
                DownloadFailureKind::LocalDisk
            } else {
                DownloadFailureKind::Integrity
            };
            return Err((kind, anyhow::Error::new(err).context("zstd 流式解码失败")));
        }
    }

    if total_wire_bytes == 0 {
        return Err((
            DownloadFailureKind::Integrity,
            anyhow!("zstd 响应流为空（0 字节，非合法 zstd 帧）"),
        ));
    }

    if let Err(err) = writer.finish() {
        let kind = if writer.writer().disk_error {
            DownloadFailureKind::LocalDisk
        } else {
            DownloadFailureKind::Integrity
        };
        return Err((
            kind,
            anyhow::Error::new(err).context("zstd 帧未完整结束或尾部校验失败"),
        ));
    }

    let hashing = writer.into_inner().0;
    hashing.flush_and_finalize()
}

#[cfg(test)]
mod tests {
    use super::*;
    use forge_proto::artifact_encoding::{compute_patch_window_log, select_patch_compression_level};
    use zstd::zstd_safe::CParameter;

    fn make_temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "forge-client-zstd-delta-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_pseudo_random(len: usize, seed: u64) -> Vec<u8> {
        let mut out = vec![0u8; len];
        let mut s = seed;
        for chunk in out.chunks_exact_mut(8) {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            chunk.copy_from_slice(&s.to_le_bytes());
        }
        out
    }

    fn sha256_str(data: &[u8]) -> String {
        hex_sha256(&Sha256::digest(data))
    }

    fn encode_zstd_patch(base: &[u8], new_data: &[u8]) -> Vec<u8> {
        let window_log = compute_patch_window_log(base.len() as u64, new_data.len() as u64);
        let level = select_patch_compression_level(base.len() as u64);
        let mut out = Vec::new();
        let mut enc = zstd::stream::write::Encoder::with_ref_prefix(&mut out, level, base).unwrap();
        enc.set_parameter(CParameter::EnableLongDistanceMatching(true)).unwrap();
        enc.set_parameter(CParameter::WindowLog(window_log as u32)).unwrap();
        enc.set_parameter(CParameter::ChecksumFlag(true)).unwrap();
        enc.write_all(new_data).unwrap();
        enc.finish().unwrap();
        out
    }

    /// 守卫红线：Manager `pullFallbackReason` 严格限定 6 值，永不出现枚举外值。
    #[test]
    fn manager_pull_fallback_reason_strictly_matches_six_schema_values() {
        let allowed = [
            "no_cache",
            "range_unsupported",
            "too_many_changed",
            "checksum_mismatch",
            "infra_error",
            "write_failed",
        ];
        let variants = [
            ManagerPullFallbackReason::NoCache,
            ManagerPullFallbackReason::RangeUnsupported,
            ManagerPullFallbackReason::TooManyChanged,
            ManagerPullFallbackReason::ChecksumMismatch,
            ManagerPullFallbackReason::InfraError,
            ManagerPullFallbackReason::WriteFailed,
        ];
        let rendered: Vec<&str> = variants.iter().map(|v| v.as_str()).collect();
        assert_eq!(rendered, allowed);
    }

    /// 流式 `zstd-patch` 解码：验证 +17 KiB 头部错位还原逐字节一致、SHA-256 通过且截断帧被判 Integrity。
    #[tokio::test]
    async fn streaming_sink_decodes_zstd_patch_with_17kb_shift_and_rejects_truncated_frame() {
        if !supports_zstd_patch() {
            return;
        }
        let dir = make_temp_dir("sink-patch");
        let base_bytes = make_pseudo_random(2 * 1024 * 1024, 0x1122_3344_5566_7788);
        let mut new_bytes = Vec::with_capacity(base_bytes.len() + 17 * 1024);
        new_bytes.extend(std::iter::repeat_n(b'S', 17 * 1024));
        new_bytes.extend_from_slice(&base_bytes);

        let base_path = dir.join("base.tar");
        std::fs::write(&base_path, &base_bytes).unwrap();
        let patch_wire = encode_zstd_patch(&base_bytes, &new_bytes);
        assert!(patch_wire.len() < 128 * 1024, "patch 应大幅小于原始体积");

        let expected_sha = sha256_str(&new_bytes);
        let dest = dir.join("out.tar");
        let tmp = dir.join(".out.tar.tmp1");
        let progress = AtomicU64::new(0);

        let mut sink = StreamingArtifactSink::create(
            &tmp,
            &dest,
            ArtifactEncoding::ZstdPatch,
            Some(&base_path),
            &expected_sha,
            Some(&progress),
        )
        .await
        .unwrap();
        // 分小块喂入模拟真实网络分片
        for chunk in patch_wire.chunks(4096) {
            sink.write_chunk(chunk).await.unwrap();
        }
        let received = sink.finish().await.unwrap();
        assert_eq!(received, patch_wire.len() as u64);
        assert_eq!(progress.load(Ordering::Relaxed), patch_wire.len() as u64);
        assert_eq!(std::fs::read(&tmp).unwrap(), new_bytes);

        // 反证 1：截断的 zstd-patch 帧必须被识别为 Integrity，而不是静默成功
        let tmp_trunc = dir.join(".out.tar.tmp2");
        let mut trunc_sink = StreamingArtifactSink::create(
            &tmp_trunc,
            &dest,
            ArtifactEncoding::ZstdPatch,
            Some(&base_path),
            &expected_sha,
            None,
        )
        .await
        .unwrap();
        let cut = patch_wire.len() / 2;
        let write_res = trunc_sink.write_chunk(&patch_wire[..cut]).await;
        let err = match write_res {
            Ok(()) => trunc_sink.finish().await.unwrap_err(),
            Err(e) => e,
        };
        let dl_err = err.downcast_ref::<ArtifactDownloadError>().unwrap();
        assert_eq!(dl_err.kind, DownloadFailureKind::Integrity);
        assert_eq!(dl_err.encoding, ArtifactEncoding::ZstdPatch);

        // 反证 2：错基线解码出错误字节或损坏帧，必须返回 Integrity 且编码标记为 ZstdPatch
        let wrong_base = dir.join("wrong.tar");
        std::fs::write(&wrong_base, make_pseudo_random(2 * 1024 * 1024, 0xdead_beef)).unwrap();
        let tmp_wrong = dir.join(".out.tar.tmp3");
        let mut wrong_sink = StreamingArtifactSink::create(
            &tmp_wrong,
            &dest,
            ArtifactEncoding::ZstdPatch,
            Some(&wrong_base),
            &expected_sha,
            None,
        )
        .await
        .unwrap();
        let write_res = wrong_sink.write_chunk(&patch_wire).await;
        let err = match write_res {
            Ok(()) => wrong_sink.finish().await.unwrap_err(),
            Err(e) => e,
        };
        let dl_err = err.downcast_ref::<ArtifactDownloadError>().unwrap();
        assert_eq!(dl_err.kind, DownloadFailureKind::Integrity);
        assert_eq!(dl_err.encoding, ArtifactEncoding::ZstdPatch);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 本地基线查找测试：兼容 dest 与 delta_baseline_dir，跳过非 .tar、过小文件与 symlink。
    #[test]
    fn find_local_tar_baseline_checks_dest_then_baseline_dir_and_filters_unsafe() {
        if !supports_zstd_patch() {
            return;
        }
        let dir = make_temp_dir("baseline-lookup");
        let raw_dir = dir.join("raw");
        let out_dir = dir.join("out");
        std::fs::create_dir_all(&raw_dir).unwrap();
        std::fs::create_dir_all(&out_dir).unwrap();

        let dest = raw_dir.join("sim.app.tar");
        let baseline_file = out_dir.join("sim.app.tar");
        let big = vec![0u8; MIN_PATCH_BASE_BYTES as usize];
        std::fs::write(&baseline_file, &big).unwrap();

        // dest 不存在时应回退命中 delta_baseline_dir
        let found = find_local_tar_baseline(
            &dest,
            Some(&out_dir),
            "sim.app.tar",
            |base_dir| base_dir.join("sim.app.tar"),
            |_, _| true,
        )
        .expect("应从 delta_baseline_dir 命中基线");
        assert_eq!(found.path, baseline_file);
        assert_eq!(found.size, MIN_PATCH_BASE_BYTES);

        // 存在逃逸边界风险时应拒绝
        assert!(
            find_local_tar_baseline(
                &dest,
                Some(&out_dir),
                "sim.app.tar",
                |base_dir| base_dir.join("sim.app.tar"),
                |_, _| false,
            )
            .is_none()
        );

        // .tar.gz 不作为 zstd-patch 基线
        assert!(
            find_local_tar_baseline(
                &dest,
                Some(&out_dir),
                "sim.app.tar.gz",
                |base_dir| base_dir.join("sim.app.tar"),
                |_, _| true,
            )
            .is_none()
        );

        // 过小文件（< 1 MiB）跳过
        std::fs::write(&dest, vec![1u8; 1024]).unwrap();
        let found_fallback = find_local_tar_baseline(
            &dest,
            Some(&out_dir),
            "sim.app.tar",
            |base_dir| base_dir.join("sim.app.tar"),
            |_, _| true,
        )
        .unwrap();
        assert_eq!(found_fallback.path, baseline_file);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
