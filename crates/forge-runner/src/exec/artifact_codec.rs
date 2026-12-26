//! 产物编码协商、流式 `zstd` / `zstd-patch` 编码与短时 Spool 管理。
//!
//! HTTP（`api/jobs.rs::get_artifact`）与 Iroh（`network/dispatch.rs::DataOperation::JobArtifact`）
//! **共用**本模块的 `ArtifactCodec::prepare_artifact` 决策入口，确保两条通道的协商语义、
//! 并发信号量、Spool 复用、压缩收益门槛与降级原因完全一致，不产生协议分叉。

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use forge_proto::artifact_encoding::{
    AcceptedArtifactEncodings, ArtifactEncoding, FULL_ZSTD_COMPRESSION_LEVEL,
    MAX_PATCH_BASE_BYTES, compute_patch_window_log, is_already_compressed_artifact,
    is_encoding_beneficial, is_valid_sha256_hex, select_patch_compression_level,
    supports_zstd_patch,
};
use tokio::sync::Semaphore;

use super::artifact_base_store::ArtifactBaseStore;

/// 流式编解码 I/O 缓冲区大小（256 KiB）。
const CODEC_IO_BUF_SIZE: usize = 256 * 1024;

/// 启用多线程全量 zstd 压缩的最小文件体积（小文件单线程更快且不浪费线程池开销）。
const ZSTD_MT_MIN_BYTES: u64 = 1024 * 1024;

/// 客户端未显式携带 `max_window_log` 时的保守上限（128 MiB），防止未声明窗口的客户端 OOM。
const DEFAULT_UNSPECIFIED_CLIENT_MAX_WINDOW_LOG: u8 = 27;

/// 产物编码协商请求（HTTP 头与 Iroh metadata 解析后归一到此结构）。
#[derive(Debug, Clone, Default)]
pub struct ArtifactEncodingRequest {
    pub accept_encoding: Option<String>,
    pub base_sha256: Option<String>,
    pub max_window_log: Option<u8>,
}

/// 编解码决策所需的产物输入（来自 `JobDataService::open_artifact*`）。
pub struct ArtifactSource {
    pub file: tokio::fs::File,
    pub path: PathBuf,
    pub name: String,
    pub size: u64,
    pub project_id: String,
    pub sha256: Option<String>,
}

/// 编解码后的响应载体：调用方只需按 `wire_size` 写精确长度头/帧并流式发送 `file`。
pub struct EncodedArtifact {
    pub encoding: ArtifactEncoding,
    pub fallback_reason: Option<&'static str>,
    pub file: tokio::fs::File,
    pub wire_size: u64,
    pub raw_size: u64,
    pub name: String,
}

/// 编码器配置。
#[derive(Debug, Clone)]
pub struct ArtifactCodecConfig {
    pub spool_dir: PathBuf,
    pub spool_max_bytes: u64,
    pub max_concurrent_patches: usize,
}

impl ArtifactCodecConfig {
    pub fn from_runner_config(
        workspace_root: &Path,
        cfg: &crate::config::ArtifactsConfig,
    ) -> Self {
        Self {
            spool_dir: cfg.resolved_spool_dir(workspace_root),
            spool_max_bytes: cfg.spool_max_bytes,
            max_concurrent_patches: cfg.max_concurrent_patches,
        }
    }

    #[cfg(test)]
    pub fn for_test(spool_dir: PathBuf, spool_max_bytes: u64, max_concurrent_patches: usize) -> Self {
        Self {
            spool_dir,
            spool_max_bytes,
            max_concurrent_patches,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SpoolKey {
    new_sha256: String,
    base_sha256: Option<String>,
    encoding: ArtifactEncoding,
}

impl SpoolKey {
    fn file_name(&self) -> String {
        match (&self.encoding, &self.base_sha256) {
            (ArtifactEncoding::ZstdPatch, Some(base)) => {
                format!("patch_{}_{}.zst", self.new_sha256, base)
            }
            (ArtifactEncoding::Zstd, _) => format!("full_{}.zst", self.new_sha256),
            _ => format!("raw_{}.bin", self.new_sha256),
        }
    }
}

#[derive(Debug, Clone)]
struct SpoolEntry {
    path: PathBuf,
    size: u64,
    last_accessed_ms: u64,
}

#[derive(Default)]
struct SpoolIndex {
    entries: HashMap<SpoolKey, SpoolEntry>,
    total_bytes: u64,
    clock_seq: u64,
}

impl SpoolIndex {
    fn next_stamp(&mut self) -> u64 {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let next = now.max(self.clock_seq.saturating_add(1));
        self.clock_seq = next;
        next
    }
}

/// 短时编码 Spool：启动清扫历史残留，运行期按 `(new_sha256, base_sha256, algo)` 复用并执行有界 4 GiB LRU 淘汰。
pub struct ArtifactSpool {
    root_dir: PathBuf,
    max_bytes: u64,
    index: Mutex<SpoolIndex>,
}

impl ArtifactSpool {
    pub fn new(root_dir: PathBuf, max_bytes: u64) -> Self {
        let spool = Self {
            root_dir,
            max_bytes,
            index: Mutex::new(SpoolIndex::default()),
        };
        spool.sweep_on_startup();
        spool
    }

    /// 启动清扫：清空短时 Spool 目录内所有历史遗留普通文件与临时文件。
    fn sweep_on_startup(&self) {
        if let Err(err) = std::fs::create_dir_all(&self.root_dir) {
            tracing::warn!(
                dir = %self.root_dir.display(),
                error = %err,
                "创建产物编码 Spool 目录失败"
            );
            return;
        }
        let Ok(entries) = std::fs::read_dir(&self.root_dir) else {
            return;
        };
        let mut cleaned = 0usize;
        for entry in entries.flatten() {
            let path = entry.path();
            if let Ok(meta) = std::fs::symlink_metadata(&path)
                && (meta.file_type().is_file() || meta.file_type().is_symlink())
                && std::fs::remove_file(&path).is_ok()
            {
                cleaned += 1;
            }
        }
        if cleaned > 0 {
            tracing::info!(
                dir = %self.root_dir.display(),
                cleaned,
                "启动清扫产物编码短时 Spool 历史残留完成"
            );
        }
    }

    fn temp_path(&self, hint: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        self.root_dir
            .join(format!(".{hint}.tmp.{}.{seq}", std::process::id()))
    }

    fn open_cached(&self, key: &SpoolKey) -> Option<(File, u64)> {
        let (path, expected_size) = {
            let mut guard = self.index.lock().unwrap_or_else(|e| e.into_inner());
            let entry = guard.entries.get(key)?;
            let path = entry.path.clone();
            let size = entry.size;
            let stamp = guard.next_stamp();
            if let Some(e) = guard.entries.get_mut(key) {
                e.last_accessed_ms = stamp;
            }
            (path, size)
        };

        let file = match open_readonly_nofollow(&path) {
            Ok(f) => f,
            Err(_) => {
                self.remove_key(key);
                return None;
            }
        };
        if file.metadata().map(|m| m.len()).ok() != Some(expected_size) {
            self.remove_key(key);
            return None;
        }
        Some((file, expected_size))
    }

    /// 原子提交已编码完成的临时文件；若单文件超出 `max_bytes` 或未提供缓存键，则打开只读 fd 后立刻 unlink，
    /// 保证传输完毕随 fd 关闭自动回收磁盘空间。
    fn commit_or_ephemeral(
        &self,
        key: Option<SpoolKey>,
        tmp_path: PathBuf,
        size: u64,
    ) -> io::Result<(File, u64)> {
        let Some(key) = key else {
            let file = open_readonly_nofollow(&tmp_path)?;
            let _ = std::fs::remove_file(&tmp_path);
            return Ok((file, size));
        };

        if self.max_bytes == 0 || size > self.max_bytes {
            let file = open_readonly_nofollow(&tmp_path)?;
            let _ = std::fs::remove_file(&tmp_path);
            return Ok((file, size));
        }

        // 先打开 tmp_path 锁定本次写出的精确 inode（与 size 强绑定），防止并发 rename 覆盖或
        // 并发 LRU 淘汰导致读到其它 inode 的不同长度（引发 Content-Length/body_length 失配或 ENOENT）。
        let file = match open_readonly_nofollow(&tmp_path) {
            Ok(file) => file,
            Err(err) => {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(err);
            }
        };

        let final_path = self.root_dir.join(key.file_name());
        // 在 index 锁内串行完成 rename + 索引更新 + 受害者出队，保证磁盘目录项与 SpoolIndex 永不倒挂。
        let evicted = {
            let mut guard = self.index.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(err) = std::fs::rename(&tmp_path, &final_path) {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(err);
            }
            let stamp = guard.next_stamp();
            if let Some(prev) = guard.entries.remove(&key) {
                guard.total_bytes = guard.total_bytes.saturating_sub(prev.size);
            }
            guard.total_bytes = guard.total_bytes.saturating_add(size);
            guard.entries.insert(
                key.clone(),
                SpoolEntry {
                    path: final_path,
                    size,
                    last_accessed_ms: stamp,
                },
            );
            let mut victims = Vec::new();
            while guard.total_bytes > self.max_bytes {
                let oldest = guard
                    .entries
                    .iter()
                    .filter(|(k, _)| *k != &key)
                    .min_by_key(|(_, e)| e.last_accessed_ms)
                    .map(|(k, _)| k.clone());
                let Some(victim_key) = oldest else {
                    break;
                };
                if let Some(removed) = guard.entries.remove(&victim_key) {
                    guard.total_bytes = guard.total_bytes.saturating_sub(removed.size);
                    victims.push(removed.path);
                }
            }
            victims
        };

        for path in evicted {
            let _ = std::fs::remove_file(path);
        }

        Ok((file, size))
    }

    fn remove_key(&self, key: &SpoolKey) {
        let mut guard = self.index.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = guard.entries.remove(key) {
            guard.total_bytes = guard.total_bytes.saturating_sub(prev.size);
        }
    }

    #[cfg(test)]
    fn stats(&self) -> (usize, u64) {
        let guard = self.index.lock().unwrap_or_else(|e| e.into_inner());
        (guard.entries.len(), guard.total_bytes)
    }
}

/// 产物编解码调度器（HTTP 与 Iroh 共用）。
pub struct ArtifactCodec {
    base_store: Arc<ArtifactBaseStore>,
    spool: Arc<ArtifactSpool>,
    patch_semaphore: Arc<Semaphore>,
}

impl ArtifactCodec {
    pub fn new(base_store: Arc<ArtifactBaseStore>, config: ArtifactCodecConfig) -> Self {
        let spool = Arc::new(ArtifactSpool::new(config.spool_dir, config.spool_max_bytes));
        Self {
            base_store,
            spool,
            patch_semaphore: Arc::new(Semaphore::new(config.max_concurrent_patches)),
        }
    }

    /// 供测试与默认环境从 `workspace_root` 构造默认有界编码器。
    #[cfg(test)]
    pub fn with_defaults(workspace_root: &Path) -> Self {
        let cfg = crate::config::ArtifactsConfig::default();
        let base_store = Arc::new(ArtifactBaseStore::new(
            super::artifact_base_store::ArtifactBaseStoreConfig::from_runner_config(
                workspace_root,
                &cfg,
            ),
        ));
        Self::new(
            base_store,
            ArtifactCodecConfig::from_runner_config(workspace_root, &cfg),
        )
    }

    #[cfg(test)]
    pub fn base_store(&self) -> &Arc<ArtifactBaseStore> {
        &self.base_store
    }

    #[cfg(test)]
    pub fn patch_semaphore(&self) -> &Arc<Semaphore> {
        &self.patch_semaphore
    }

    /// 统一编码决策入口：HTTP 与 Iroh 共用，按协商参数返回 `zstd-patch` / `zstd` / `identity`。
    pub async fn prepare_artifact(
        &self,
        source: ArtifactSource,
        req: &ArtifactEncodingRequest,
    ) -> Result<EncodedArtifact> {
        let accepted = req
            .accept_encoding
            .as_deref()
            .map(AcceptedArtifactEncodings::parse)
            .unwrap_or_default();

        // 1. 老 Client 或未请求编码协商 → 直接原样返回。
        if !accepted.wants_any_encoding() {
            return Ok(identity_response(source, None));
        }

        // 2. 空文件不压缩。
        if source.size == 0 {
            let reason = if accepted.zstd_patch && req.base_sha256.is_some() {
                Some("too_small")
            } else {
                None
            };
            return Ok(identity_response(source, reason));
        }

        // 3. 已压缩格式（.zip/.gz/.zst/.apk/.ipa/.tgz/.xz/.tzst）直接跳过走 identity。
        if is_already_compressed_artifact(&source.name) {
            return Ok(identity_response(source, Some("incompressible")));
        }

        let mut patch_fallback: Option<&'static str> = None;

        // 4. 尝试 zstd-patch（需客户端同时声明 zstd-patch 并提供合法 base_sha256）。
        if accepted.zstd_patch
            && let Some(base_sha_raw) = req.base_sha256.as_deref()
        {
            match self.try_prepare_patch(&source, base_sha_raw, req.max_window_log).await {
                PatchAttempt::Ready(encoded) => return Ok(encoded),
                PatchAttempt::NotBeneficial => {
                    // patch 已经涵盖完整 zstd 压缩与前缀引用；若仍 >= 95% 原大小，普通 zstd 也不会更有收益。
                    return Ok(identity_response(source, Some("not_beneficial")));
                }
                PatchAttempt::FallbackToFull(reason) => {
                    patch_fallback = Some(reason);
                }
            }
        }

        // 5. 尝试 zstd 全量压缩。
        if accepted.zstd {
            match self.try_prepare_full_zstd(&source, patch_fallback).await {
                FullZstdAttempt::Ready(encoded) => return Ok(encoded),
                FullZstdAttempt::NotBeneficial => {
                    return Ok(identity_response(
                        source,
                        patch_fallback.or(Some("not_beneficial")),
                    ));
                }
                FullZstdAttempt::Failed => {
                    return Ok(identity_response(
                        source,
                        patch_fallback.or(Some("encode_error")),
                    ));
                }
            }
        }

        // 6. 兜底返回 identity。
        Ok(identity_response(source, patch_fallback))
    }

    async fn try_prepare_patch(
        &self,
        source: &ArtifactSource,
        base_sha_raw: &str,
        client_max_window_log: Option<u8>,
    ) -> PatchAttempt {
        if !supports_zstd_patch() {
            return PatchAttempt::FallbackToFull("unsupported_platform");
        }
        let base_sha = base_sha_raw.trim();
        if !is_valid_sha256_hex(base_sha) {
            return PatchAttempt::FallbackToFull("base_miss");
        }
        if source.project_id.is_empty() {
            return PatchAttempt::FallbackToFull("base_miss");
        }
        let Some(new_sha) = source.sha256.as_deref().filter(|s| is_valid_sha256_hex(s)) else {
            return PatchAttempt::FallbackToFull("base_miss");
        };

        let Some(opened_base) = self.base_store.lookup(&source.project_id, base_sha) else {
            return PatchAttempt::FallbackToFull("base_miss");
        };

        if opened_base.size > MAX_PATCH_BASE_BYTES {
            return PatchAttempt::FallbackToFull("window_exceeded");
        }
        let window_log = compute_patch_window_log(opened_base.size, source.size);
        let max_allowed_window = client_max_window_log.unwrap_or(DEFAULT_UNSPECIFIED_CLIENT_MAX_WINDOW_LOG);
        if window_log > max_allowed_window {
            return PatchAttempt::FallbackToFull("window_exceeded");
        }

        let spool_key = SpoolKey {
            new_sha256: new_sha.to_string(),
            base_sha256: Some(base_sha.to_string()),
            encoding: ArtifactEncoding::ZstdPatch,
        };

        // 命中短时 Spool：零 CPU、不占并发信号量，直接流式发送。
        if let Some((cached_file, wire_size)) = self.spool.open_cached(&spool_key) {
            if is_encoding_beneficial(wire_size, source.size) {
                tracing::info!(
                    artifact = %source.name,
                    raw_size = source.size,
                    wire_size,
                    encoding = "zstd-patch",
                    spool_hit = true,
                    "产物命中 zstd-patch Spool 缓存"
                );
                return PatchAttempt::Ready(EncodedArtifact {
                    encoding: ArtifactEncoding::ZstdPatch,
                    fallback_reason: None,
                    file: tokio::fs::File::from_std(cached_file),
                    wire_size,
                    raw_size: source.size,
                    name: source.name.clone(),
                });
            }
            return PatchAttempt::NotBeneficial;
        }

        // 未命中 Spool：非阻塞争抢并发信号量，拿不到立即降级 zstd 全量。
        let Ok(_permit) = self.patch_semaphore.try_acquire() else {
            tracing::info!(
                artifact = %source.name,
                fallback = "busy",
                "zstd-patch 并发编码槽位已满，立即降级为 zstd 全量"
            );
            return PatchAttempt::FallbackToFull("busy");
        };

        let spool = Arc::clone(&self.spool);
        let src_path = source.path.clone();
        let raw_size = source.size;
        let artifact_name = source.name.clone();
        let started = std::time::Instant::now();

        let encoded = tokio::task::spawn_blocking(move || {
            let tmp_path = spool.temp_path("patch");
            let encoded_size = match encode_zstd_patch_blocking(
                &opened_base.file,
                opened_base.size,
                &src_path,
                &tmp_path,
                window_log,
            ) {
                Ok(n) => n,
                Err(err) => {
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err(err);
                }
            };
            if !is_encoding_beneficial(encoded_size, raw_size) {
                let _ = std::fs::remove_file(&tmp_path);
                return Ok(None);
            }
            let (file, final_size) = spool.commit_or_ephemeral(Some(spool_key), tmp_path, encoded_size)?;
            Ok(Some((file, final_size)))
        })
        .await;

        match encoded {
            Ok(Ok(Some((file, wire_size)))) => {
                tracing::info!(
                    artifact = %artifact_name,
                    raw_size,
                    wire_size,
                    window_log,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    encoding = "zstd-patch",
                    spool_hit = false,
                    "产物 zstd-patch 编码完成"
                );
                PatchAttempt::Ready(EncodedArtifact {
                    encoding: ArtifactEncoding::ZstdPatch,
                    fallback_reason: None,
                    file: tokio::fs::File::from_std(file),
                    wire_size,
                    raw_size,
                    name: source.name.clone(),
                })
            }
            Ok(Ok(None)) => {
                tracing::info!(
                    artifact = %artifact_name,
                    raw_size,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "zstd-patch 产出体积未达 95% 门槛，退回 identity"
                );
                PatchAttempt::NotBeneficial
            }
            Ok(Err(err)) => {
                tracing::warn!(
                    artifact = %artifact_name,
                    error = %format!("{err:#}"),
                    "zstd-patch 编码失败，降级为 zstd 全量"
                );
                PatchAttempt::FallbackToFull("encode_error")
            }
            Err(join_err) => {
                tracing::warn!(
                    artifact = %artifact_name,
                    error = %join_err,
                    "zstd-patch 编码任务异常中止，降级为 zstd 全量"
                );
                PatchAttempt::FallbackToFull("encode_error")
            }
        }
    }

    async fn try_prepare_full_zstd(
        &self,
        source: &ArtifactSource,
        patch_fallback: Option<&'static str>,
    ) -> FullZstdAttempt {
        let spool_key = source
            .sha256
            .as_deref()
            .filter(|s| is_valid_sha256_hex(s))
            .map(|sha| SpoolKey {
                new_sha256: sha.to_string(),
                base_sha256: None,
                encoding: ArtifactEncoding::Zstd,
            });

        if let Some(ref key) = spool_key
            && let Some((cached_file, wire_size)) = self.spool.open_cached(key)
        {
            if is_encoding_beneficial(wire_size, source.size) {
                tracing::info!(
                    artifact = %source.name,
                    raw_size = source.size,
                    wire_size,
                    encoding = "zstd",
                    spool_hit = true,
                    fallback_reason = patch_fallback,
                    "产物命中 zstd 全量 Spool 缓存"
                );
                return FullZstdAttempt::Ready(EncodedArtifact {
                    encoding: ArtifactEncoding::Zstd,
                    fallback_reason: patch_fallback,
                    file: tokio::fs::File::from_std(cached_file),
                    wire_size,
                    raw_size: source.size,
                    name: source.name.clone(),
                });
            }
            return FullZstdAttempt::NotBeneficial;
        }

        let spool = Arc::clone(&self.spool);
        let src_path = source.path.clone();
        let raw_size = source.size;
        let artifact_name = source.name.clone();
        let started = std::time::Instant::now();

        let encoded = tokio::task::spawn_blocking(move || {
            let tmp_path = spool.temp_path("full");
            let encoded_size = match encode_zstd_full_blocking(&src_path, raw_size, &tmp_path) {
                Ok(n) => n,
                Err(err) => {
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err(err);
                }
            };
            if !is_encoding_beneficial(encoded_size, raw_size) {
                let _ = std::fs::remove_file(&tmp_path);
                return Ok(None);
            }
            let (file, final_size) = spool.commit_or_ephemeral(spool_key, tmp_path, encoded_size)?;
            Ok(Some((file, final_size)))
        })
        .await;

        match encoded {
            Ok(Ok(Some((file, wire_size)))) => {
                tracing::info!(
                    artifact = %artifact_name,
                    raw_size,
                    wire_size,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    encoding = "zstd",
                    spool_hit = false,
                    fallback_reason = patch_fallback,
                    "产物 zstd 全量编码完成"
                );
                FullZstdAttempt::Ready(EncodedArtifact {
                    encoding: ArtifactEncoding::Zstd,
                    fallback_reason: patch_fallback,
                    file: tokio::fs::File::from_std(file),
                    wire_size,
                    raw_size,
                    name: source.name.clone(),
                })
            }
            Ok(Ok(None)) => {
                tracing::info!(
                    artifact = %artifact_name,
                    raw_size,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "zstd 全量压缩产出体积未达 95% 门槛，退回 identity"
                );
                FullZstdAttempt::NotBeneficial
            }
            Ok(Err(err)) => {
                tracing::warn!(
                    artifact = %artifact_name,
                    error = %format!("{err:#}"),
                    "zstd 全量编码失败，退回 identity"
                );
                FullZstdAttempt::Failed
            }
            Err(join_err) => {
                tracing::warn!(
                    artifact = %artifact_name,
                    error = %join_err,
                    "zstd 全量编码任务异常中止，退回 identity"
                );
                FullZstdAttempt::Failed
            }
        }
    }
}

enum PatchAttempt {
    Ready(EncodedArtifact),
    NotBeneficial,
    FallbackToFull(&'static str),
}

enum FullZstdAttempt {
    Ready(EncodedArtifact),
    NotBeneficial,
    Failed,
}

fn identity_response(source: ArtifactSource, fallback_reason: Option<&'static str>) -> EncodedArtifact {
    EncodedArtifact {
        encoding: ArtifactEncoding::Identity,
        fallback_reason,
        file: source.file,
        wire_size: source.size,
        raw_size: source.size,
        name: source.name,
    }
}

/// 64 位目标专用：`CCtx::ref_prefix` + LDM + 动态 `WindowLog` 流式编码 `zstd-patch`。
#[cfg(target_pointer_width = "64")]
fn encode_zstd_patch_blocking(
    base_file: &File,
    base_size: u64,
    src_path: &Path,
    out_path: &Path,
    window_log: u8,
) -> Result<u64> {
    use zstd::stream::raw::CParameter;

    let level = select_patch_compression_level(base_size);
    // SAFETY: `base_file` 是 runner 受管 `.artifact-bases/` 内只读打开的文件；映射视图仅在本函数
    // 栈帧内作为只读 `ref_prefix` 传入 zstd 编码器。即使极端场景下外部原位篡改底层文件，
    // 客户端解码后仍会校验权威 SHA-256，绝不会静默接受错误字节。
    let mmap = if base_size > 0 {
        Some(unsafe { memmap2::Mmap::map(base_file) }.context("只读 mmap 基线文件失败")?)
    } else {
        None
    };
    let prefix_slice: &[u8] = mmap.as_deref().unwrap_or(&[]);

    let src_file = open_readonly_nofollow(src_path)
        .with_context(|| format!("打开待编码产物文件失败: {}", src_path.display()))?;
    let out_file = File::create(out_path)
        .with_context(|| format!("创建 zstd-patch Spool 临时文件失败: {}", out_path.display()))?;

    let mut encoder = zstd::stream::write::Encoder::with_ref_prefix(
        BufWriter::with_capacity(CODEC_IO_BUF_SIZE, out_file),
        level,
        prefix_slice,
    )
    .context("初始化 zstd-patch 编码器失败")?;
    encoder
        .set_parameter(CParameter::EnableLongDistanceMatching(true))
        .context("启用 zstd LDM 失败")?;
    encoder
        .set_parameter(CParameter::WindowLog(u32::from(window_log)))
        .with_context(|| format!("设置 zstd WindowLog({window_log}) 失败"))?;
    encoder
        .set_parameter(CParameter::ChecksumFlag(true))
        .context("启用 zstd 帧校验失败")?;

    let mut reader = BufReader::with_capacity(CODEC_IO_BUF_SIZE, src_file);
    let mut buf = vec![0u8; CODEC_IO_BUF_SIZE];
    loop {
        let n = reader.read(&mut buf).context("读取待编码产物失败")?;
        if n == 0 {
            break;
        }
        encoder.write_all(&buf[..n]).context("写入 zstd-patch 编码流失败")?;
    }
    let mut writer = encoder.finish().context("收尾 zstd-patch 编码流失败")?;
    writer.flush().context("刷新 zstd-patch Spool 临时文件失败")?;
    let file = writer.into_inner().map_err(|e| e.into_error())?;
    let len = file.metadata().context("读取 zstd-patch 输出大小失败")?.len();
    Ok(len)
}

#[cfg(not(target_pointer_width = "64"))]
fn encode_zstd_patch_blocking(
    _base_file: &File,
    _base_size: u64,
    _src_path: &Path,
    _out_path: &Path,
    _window_log: u8,
) -> Result<u64> {
    anyhow::bail!("32 位目标不支持 zstd-patch 大窗口编码")
}

/// 通用 `zstd` 全量编码：level 3 + 多线程（大文件 >= 1 MiB）。
fn encode_zstd_full_blocking(src_path: &Path, raw_size: u64, out_path: &Path) -> Result<u64> {
    let src_file = open_readonly_nofollow(src_path)
        .with_context(|| format!("打开待压缩产物文件失败: {}", src_path.display()))?;
    let out_file = File::create(out_path)
        .with_context(|| format!("创建 zstd Spool 临时文件失败: {}", out_path.display()))?;

    let mut encoder = zstd::stream::write::Encoder::new(
        BufWriter::with_capacity(CODEC_IO_BUF_SIZE, out_file),
        FULL_ZSTD_COMPRESSION_LEVEL,
    )
    .context("初始化 zstd 全量编码器失败")?;
    encoder.include_checksum(true).context("启用 zstd 帧校验失败")?;

    if raw_size >= ZSTD_MT_MIN_BYTES {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 8) as u32)
            .unwrap_or(2);
        if let Err(err) = encoder.multithread(workers) {
            tracing::debug!(workers, error = %err, "启用 zstd 多线程失败，退回单线程编码");
        }
    }

    let mut reader = BufReader::with_capacity(CODEC_IO_BUF_SIZE, src_file);
    let mut buf = vec![0u8; CODEC_IO_BUF_SIZE];
    loop {
        let n = reader.read(&mut buf).context("读取待压缩产物失败")?;
        if n == 0 {
            break;
        }
        encoder.write_all(&buf[..n]).context("写入 zstd 编码流失败")?;
    }
    let mut writer = encoder.finish().context("收尾 zstd 编码流失败")?;
    writer.flush().context("刷新 zstd Spool 临时文件失败")?;
    let file = writer.into_inner().map_err(|e| e.into_error())?;
    let len = file.metadata().context("读取 zstd 输出大小失败")?.len();
    Ok(len)
}

fn open_readonly_nofollow(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::artifact_base_store::ArtifactBaseStoreConfig;
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncReadExt;

    fn temp_dir(name: &str) -> PathBuf {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "forge-runner-test-codec-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    /// 确定性伪随机高熵字节流（单文件几乎不可压缩，可清晰检验 zstd-patch 相对 zstd 全量的真实差量省流）。
    fn deterministic_high_entropy(len: usize, seed: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        let mut x = seed | 1;
        while out.len() < len {
            // xorshift64*
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            let v = x.wrapping_mul(0x2545F4914F6CDD1D);
            let bytes = v.to_le_bytes();
            let take = (len - out.len()).min(8);
            out.extend_from_slice(&bytes[..take]);
        }
        out
    }

    fn decode_with_prefix(patch: &[u8], prefix: &[u8]) -> Vec<u8> {
        use zstd::stream::raw::DParameter;
        let mut raw = zstd::stream::raw::Decoder::with_ref_prefix(prefix).unwrap();
        raw.set_parameter(DParameter::WindowLogMax(31)).unwrap();
        let mut out = Vec::new();
        let mut writer = zstd::stream::zio::Writer::new(&mut out, raw);
        writer.write_all(patch).unwrap();
        writer.finish().unwrap();
        out
    }

    async fn make_source(path: &Path, name: &str, project_id: &str, bytes: &[u8]) -> ArtifactSource {
        tokio::fs::write(path, bytes).await.unwrap();
        let file = tokio::fs::File::open(path).await.unwrap();
        ArtifactSource {
            file,
            path: path.to_path_buf(),
            name: name.to_string(),
            size: bytes.len() as u64,
            project_id: project_id.to_string(),
            sha256: Some(sha256_hex(bytes)),
        }
    }

    #[tokio::test]
    async fn zstd_patch_handles_17kb_header_shift_and_roundtrips_bit_for_bit() {
        let dir = temp_dir("shift-17kb");
        let mut base_cfg =
            ArtifactBaseStoreConfig::for_test(dir.join(".artifact-bases"), 64 * 1024 * 1024, 6);
        base_cfg.min_entry_bytes = 1024 * 1024;
        let base_store = Arc::new(ArtifactBaseStore::new(base_cfg));
        let codec = ArtifactCodec::new(
            Arc::clone(&base_store),
            ArtifactCodecConfig::for_test(dir.join(".artifact-spool"), 64 * 1024 * 1024, 2),
        );

        // 精确 2 MiB 高熵基线（2^21，考验 WindowLog 动态窗口计算能否覆盖 +17 KiB 头部插入错位）。
        let base_bytes = deterministic_high_entropy(2 * 1024 * 1024, 0x1234_5678);
        let base_sha = sha256_hex(&base_bytes);
        let base_path = dir.join("old.tar");
        std::fs::write(&base_path, &base_bytes).unwrap();
        base_store
            .record_artifact("prj_ios", "app.tar", &base_sha, &base_path, base_bytes.len() as u64)
            .unwrap();

        // 构造新文件：头部插入 17 KiB 新高熵数据 + 原 2 MiB 主体，再在尾部追加 4 KiB 新数据。
        let insert_head = deterministic_high_entropy(17 * 1024, 0xABCD_EF01);
        let insert_tail = deterministic_high_entropy(4 * 1024, 0x9999_1111);
        let mut new_bytes = Vec::with_capacity(insert_head.len() + base_bytes.len() + insert_tail.len());
        new_bytes.extend_from_slice(&insert_head);
        new_bytes.extend_from_slice(&base_bytes);
        new_bytes.extend_from_slice(&insert_tail);

        let src = make_source(&dir.join("new.tar"), "app.tar", "prj_ios", &new_bytes).await;
        let req = ArtifactEncodingRequest {
            accept_encoding: Some("zstd-patch,zstd".to_string()),
            base_sha256: Some(base_sha.clone()),
            max_window_log: Some(31),
        };
        let mut encoded = codec.prepare_artifact(src, &req).await.unwrap();
        assert_eq!(encoded.encoding, ArtifactEncoding::ZstdPatch);
        assert_eq!(encoded.fallback_reason, None);
        assert!(
            encoded.wire_size < 128 * 1024,
            "2 MiB 基线 + 17 KiB 错位的 zstd-patch 应远小于原体积（预期 <128 KiB），实际 {} 字节",
            encoded.wire_size
        );

        let mut wire = Vec::new();
        encoded.file.read_to_end(&mut wire).await.unwrap();
        assert_eq!(wire.len() as u64, encoded.wire_size);

        let restored = decode_with_prefix(&wire, &base_bytes);
        assert_eq!(restored, new_bytes, "zstd-patch 解码结果必须与新文件逐字节一致");

        // 第二次相同请求应直接命中 Spool
        let src2 = make_source(&dir.join("new.tar"), "app.tar", "prj_ios", &new_bytes).await;
        let encoded2 = codec.prepare_artifact(src2, &req).await.unwrap();
        assert_eq!(encoded2.encoding, ArtifactEncoding::ZstdPatch);
        assert_eq!(encoded2.wire_size, encoded.wire_size);
        assert_eq!(codec.spool.stats().0, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cross_project_patch_request_degrades_to_full_zstd_with_base_miss() {
        let dir = temp_dir("cross-project");
        let mut base_cfg =
            ArtifactBaseStoreConfig::for_test(dir.join(".artifact-bases"), 16 * 1024 * 1024, 6);
        base_cfg.min_entry_bytes = 1024;
        let base_store = Arc::new(ArtifactBaseStore::new(base_cfg));
        let codec = ArtifactCodec::new(
            Arc::clone(&base_store),
            ArtifactCodecConfig::for_test(dir.join(".artifact-spool"), 16 * 1024 * 1024, 2),
        );

        let base_bytes = vec![b'A'; 64 * 1024];
        let base_sha = sha256_hex(&base_bytes);
        let base_path = dir.join("old.tar");
        std::fs::write(&base_path, &base_bytes).unwrap();
        base_store
            .record_artifact("prj_owner", "app.tar", &base_sha, &base_path, base_bytes.len() as u64)
            .unwrap();

        // 另一项目 prj_other 带着 prj_owner 的 base_sha256 请求 patch：必须严格隔离，报 base_miss 降级全量 zstd
        let mut new_bytes = vec![b'A'; 64 * 1024];
        new_bytes[0] = b'B';
        let src = make_source(&dir.join("new.tar"), "app.tar", "prj_other", &new_bytes).await;
        let req = ArtifactEncodingRequest {
            accept_encoding: Some("zstd-patch,zstd".to_string()),
            base_sha256: Some(base_sha),
            max_window_log: Some(31),
        };
        let mut encoded = codec.prepare_artifact(src, &req).await.unwrap();
        assert_eq!(encoded.encoding, ArtifactEncoding::Zstd);
        assert_eq!(encoded.fallback_reason, Some("base_miss"));

        let mut wire = Vec::new();
        encoded.file.read_to_end(&mut wire).await.unwrap();
        let decoded = zstd::stream::decode_all(wire.as_slice()).unwrap();
        assert_eq!(decoded, new_bytes);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn busy_patch_semaphore_immediately_falls_back_to_full_zstd() {
        let dir = temp_dir("busy");
        let mut base_cfg =
            ArtifactBaseStoreConfig::for_test(dir.join(".artifact-bases"), 16 * 1024 * 1024, 6);
        base_cfg.min_entry_bytes = 1024;
        let base_store = Arc::new(ArtifactBaseStore::new(base_cfg));
        let codec = ArtifactCodec::new(
            Arc::clone(&base_store),
            ArtifactCodecConfig::for_test(dir.join(".artifact-spool"), 16 * 1024 * 1024, 1),
        );

        let base_bytes = vec![b'X'; 32 * 1024];
        let base_sha = sha256_hex(&base_bytes);
        let base_path = dir.join("old.tar");
        std::fs::write(&base_path, &base_bytes).unwrap();
        base_store
            .record_artifact("prj_busy", "app.tar", &base_sha, &base_path, base_bytes.len() as u64)
            .unwrap();

        // 占满唯一并发槽位
        let _held = codec.patch_semaphore().try_acquire().unwrap();

        let src = make_source(&dir.join("new.tar"), "app.tar", "prj_busy", &vec![b'Y'; 32 * 1024]).await;
        let req = ArtifactEncodingRequest {
            accept_encoding: Some("zstd-patch,zstd".to_string()),
            base_sha256: Some(base_sha),
            max_window_log: Some(31),
        };
        let encoded = codec.prepare_artifact(src, &req).await.unwrap();
        assert_eq!(encoded.encoding, ArtifactEncoding::Zstd);
        assert_eq!(encoded.fallback_reason, Some("busy"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn empty_compressed_and_incompressible_artifacts_return_identity() {
        let dir = temp_dir("identity-cases");
        let codec = ArtifactCodec::with_defaults(&dir);
        let req = ArtifactEncodingRequest {
            accept_encoding: Some("zstd-patch,zstd".to_string()),
            base_sha256: None,
            max_window_log: Some(31),
        };

        // 1. 空文件
        let empty = make_source(&dir.join("empty.tar"), "empty.tar", "prj_a", b"").await;
        let res_empty = codec.prepare_artifact(empty, &req).await.unwrap();
        assert_eq!(res_empty.encoding, ArtifactEncoding::Identity);
        assert_eq!(res_empty.wire_size, 0);

        // 2. 已压缩后缀直接跳过
        let zip_like = make_source(&dir.join("app.zip"), "app.zip", "prj_a", &vec![b'A'; 65536]).await;
        let res_zip = codec.prepare_artifact(zip_like, &req).await.unwrap();
        assert_eq!(res_zip.encoding, ArtifactEncoding::Identity);
        assert_eq!(res_zip.fallback_reason, Some("incompressible"));

        // 3. 不可压缩高熵数据（压缩后 >= 95% 原体积）退回 identity
        let random_bytes = deterministic_high_entropy(64 * 1024, 0xFEED_FACE);
        let rand_src = make_source(&dir.join("rand.tar"), "rand.tar", "prj_a", &random_bytes).await;
        let res_rand = codec.prepare_artifact(rand_src, &req).await.unwrap();
        assert_eq!(res_rand.encoding, ArtifactEncoding::Identity);
        assert_eq!(res_rand.fallback_reason, Some("not_beneficial"));
        assert_eq!(res_rand.wire_size, random_bytes.len() as u64);

        // 4. 老 Client（无 accept_encoding）直接返回 identity
        let compressible = make_source(&dir.join("plain.tar"), "plain.tar", "prj_a", &vec![b'Z'; 65536]).await;
        let res_legacy = codec
            .prepare_artifact(compressible, &ArtifactEncodingRequest::default())
            .await
            .unwrap();
        assert_eq!(res_legacy.encoding, ArtifactEncoding::Identity);
        assert_eq!(res_legacy.fallback_reason, None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn spool_sweeps_leftovers_on_startup_and_evicts_over_budget() {
        let dir = temp_dir("spool");
        let spool_dir = dir.join(".artifact-spool");
        std::fs::create_dir_all(&spool_dir).unwrap();
        let leftover = spool_dir.join("stale.zst");
        std::fs::write(&leftover, b"old-data").unwrap();

        let spool = ArtifactSpool::new(spool_dir.clone(), 100);
        assert!(!leftover.exists(), "启动清扫必须清理历史残留文件");

        let k1 = SpoolKey {
            new_sha256: "1".repeat(64),
            base_sha256: None,
            encoding: ArtifactEncoding::Zstd,
        };
        let k2 = SpoolKey {
            new_sha256: "2".repeat(64),
            base_sha256: None,
            encoding: ArtifactEncoding::Zstd,
        };
        let t1 = spool.temp_path("a");
        std::fs::write(&t1, vec![1u8; 60]).unwrap();
        let _ = spool.commit_or_ephemeral(Some(k1.clone()), t1, 60).unwrap();
        assert_eq!(spool.stats(), (1, 60));

        // 写入 60 字节使总量超过 100 → 应淘汰 k1
        let t2 = spool.temp_path("b");
        std::fs::write(&t2, vec![2u8; 60]).unwrap();
        let _ = spool.commit_or_ephemeral(Some(k2.clone()), t2, 60).unwrap();
        assert_eq!(spool.stats(), (1, 60));
        assert!(spool.open_cached(&k1).is_none());
        assert!(spool.open_cached(&k2).is_some());

        // 并发同 key 写入不同大小 payload（模拟多线程 zstd 长度略有差异）：
        // 每个调用方返回的 File 句柄实际长度必须严格等于其返回的 size，且索引与磁盘文件一致。
        let spool = Arc::new(ArtifactSpool::new(dir.join(".artifact-spool-race"), 1024 * 1024));
        let shared_key = SpoolKey {
            new_sha256: "3".repeat(64),
            base_sha256: None,
            encoding: ArtifactEncoding::Zstd,
        };
        let mut handles = Vec::new();
        for i in 0u64..8 {
            let spool_c = Arc::clone(&spool);
            let key_c = shared_key.clone();
            handles.push(std::thread::spawn(move || {
                let payload_len = 100 + i * 37;
                let payload = vec![(i as u8).wrapping_add(1); payload_len as usize];
                let tmp = spool_c.temp_path(&format!("race-{i}"));
                std::fs::write(&tmp, &payload).unwrap();
                let (mut file, returned_size) =
                    spool_c.commit_or_ephemeral(Some(key_c), tmp, payload_len).unwrap();
                assert_eq!(returned_size, payload_len);
                let mut read_back = Vec::new();
                file.read_to_end(&mut read_back).unwrap();
                assert_eq!(
                    read_back.len() as u64,
                    returned_size,
                    "并发提交同一 SpoolKey 时，返回的 fd 实际字节数必须与声明 wire_size 精确一致"
                );
                assert_eq!(read_back, payload);
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let (mut cached_file, cached_size) = spool.open_cached(&shared_key).unwrap();
        let mut cached_bytes = Vec::new();
        cached_file.read_to_end(&mut cached_bytes).unwrap();
        assert_eq!(
            cached_bytes.len() as u64,
            cached_size,
            "并发提交结束后 SpoolIndex 登记的 size 必须与磁盘最终文件长度一致"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 跨默认 8 MiB 窗口判别力测试（仅 64 位）：
    /// libzstd level 6 默认 windowLog 为 22~23（4~8 MiB）。这里构造 12 MiB 高熵伪随机基线 +
    /// 头部插入 17 KiB 错位的新文件（匹配距离 12 MiB + 17 KiB > 8 MiB 默认窗口）：
    /// 若缺失 `EnableLongDistanceMatching(true)` 或未动态抬升 `WindowLog(24)`，patch 体积将退化到 >= 12 MiB；
    /// 正确启用后 patch 体积应远小于 512 KiB 且流式解码逐字节一致。
    #[cfg(target_pointer_width = "64")]
    #[tokio::test]
    async fn zstd_patch_exceeds_default_8mib_window_with_ldm_and_window_log() {
        let dir = temp_dir("patch-12mib-window");
        let base_size = 12 * 1024 * 1024usize;
        let base_bytes = deterministic_high_entropy(base_size, 0x0fed_cba9_8765_4321);
        let mut new_bytes = Vec::with_capacity(base_size + 17 * 1024);
        new_bytes.extend(std::iter::repeat_n(b'W', 17 * 1024));
        new_bytes.extend_from_slice(&base_bytes);

        let base_path = dir.join("base-12m.tar");
        std::fs::write(&base_path, &base_bytes).unwrap();
        let base_sha = sha256_hex(&base_bytes);

        let store = Arc::new(ArtifactBaseStore::new(ArtifactBaseStoreConfig::for_test(
            dir.join(".artifact-bases"),
            64 * 1024 * 1024,
            4,
        )));
        store
            .record_artifact("prj_bigwin", "big.tar", &base_sha, &base_path, base_bytes.len() as u64)
            .unwrap();
        let codec = ArtifactCodec::new(
            store,
            ArtifactCodecConfig::for_test(dir.join(".artifact-spool"), 64 * 1024 * 1024, 2),
        );

        let src = make_source(&dir.join("new-12m.tar"), "big.tar", "prj_bigwin", &new_bytes).await;
        let req = ArtifactEncodingRequest {
            accept_encoding: Some("zstd-patch,zstd".to_string()),
            base_sha256: Some(base_sha),
            max_window_log: Some(31),
        };
        let encoded = codec.prepare_artifact(src, &req).await.unwrap();
        assert_eq!(encoded.encoding, ArtifactEncoding::ZstdPatch);
        assert_eq!(encoded.fallback_reason, None);
        assert!(
            encoded.wire_size < 512 * 1024,
            "12 MiB 跨默认 8 MiB 窗口的 zstd-patch 必须借助 LDM+WindowLog 压到 < 512 KiB，实际 {}",
            encoded.wire_size
        );

        let mut wire = Vec::new();
        let mut f = encoded.file;
        tokio::io::AsyncReadExt::read_to_end(&mut f, &mut wire).await.unwrap();
        assert_eq!(wire.len() as u64, encoded.wire_size);

        let restored = decode_with_prefix(&wire, &base_bytes);
        assert_eq!(restored, new_bytes, "12 MiB 跨窗口 zstd-patch 解码后必须逐字节一致");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
