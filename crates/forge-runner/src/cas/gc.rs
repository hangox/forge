//! 全局 CAS 无锁并发后台 GC（docs/design/47 §5.3）。
//!
//! 回收三级策略（均支持环境变量覆盖以便单测与真机验收精确验证）：
//!   1. `cas/tmp/` 孤儿临时文件：mtime 距今 > `1h`（`FORGE_CAS_TMP_MAX_AGE_SECS`，默认 3600s）清理；
//!   2. `cas/sha256/*/*` 冷对象 TTL：mtime 距今 > `14d`（`FORGE_CAS_TTL_SECS`，默认 `14 * 86400`）淘汰；
//!   3. `cas/sha256/*/*` 容量水位 LRU：总字节超过 `25 GiB`（`FORGE_CAS_MAX_BYTES`，默认 `25 * 1024^3`）
//!      时按 mtime 升序（最久未访问优先）逐个 `unlink` 至水位以下。
//!
//! 无锁并发安全性：
//!   - 临时文件只清理 >1h 的陈旧孤儿，活跃流式上传（<=64 MiB/批）mtime 持续更新绝不会被误删；
//!   - CAS 对象只做原子 `unlink` 永不原地改写：已打开 fd 的并发物化线程由 POSIX 引用计数保证完整读完，
//!     未打开的后续线程只会观测到 `NotFound` 并自动走 `missingBlobs` 补传。

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use tokio_util::sync::CancellationToken;

use super::store::CasStore;

pub const DEFAULT_CAS_TMP_MAX_AGE_SECS: u64 = 60 * 60; // 1 小时
pub const DEFAULT_CAS_TTL_SECS: u64 = 14 * 24 * 60 * 60; // 14 天
pub const DEFAULT_CAS_MAX_BYTES: u64 = 25 * 1024 * 1024 * 1024; // 25 GiB
pub const DEFAULT_CAS_GC_INTERVAL_SECS: u64 = 30 * 60; // 30 分钟

#[derive(Debug, Clone, Copy)]
pub struct CasGcPolicy {
    pub tmp_max_age: Duration,
    pub blob_ttl: Duration,
    pub max_bytes: u64,
    pub interval: Duration,
}

impl Default for CasGcPolicy {
    fn default() -> Self {
        Self {
            tmp_max_age: Duration::from_secs(DEFAULT_CAS_TMP_MAX_AGE_SECS),
            blob_ttl: Duration::from_secs(DEFAULT_CAS_TTL_SECS),
            max_bytes: DEFAULT_CAS_MAX_BYTES,
            interval: Duration::from_secs(DEFAULT_CAS_GC_INTERVAL_SECS),
        }
    }
}

impl CasGcPolicy {
    pub fn from_env() -> Self {
        let mut p = Self::default();
        if let Some(v) = parse_env_u64("FORGE_CAS_TMP_MAX_AGE_SECS") {
            p.tmp_max_age = Duration::from_secs(v);
        }
        if let Some(v) = parse_env_u64("FORGE_CAS_TTL_SECS") {
            p.blob_ttl = Duration::from_secs(v);
        }
        if let Some(v) = parse_env_u64("FORGE_CAS_MAX_BYTES") {
            p.max_bytes = v;
        }
        if let Some(v) = parse_env_u64("FORGE_CAS_GC_INTERVAL_SECS") {
            p.interval = Duration::from_secs(v.max(1));
        }
        p
    }
}

fn parse_env_u64(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.trim().parse::<u64>().ok()
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CasGcStats {
    pub removed_tmp_files: u64,
    pub expired_blobs: u64,
    pub expired_bytes: u64,
    pub lru_evicted_blobs: u64,
    pub lru_evicted_bytes: u64,
    pub remaining_blobs: u64,
    pub remaining_bytes: u64,
}

struct LiveBlobRecord {
    path: PathBuf,
    size: u64,
    modified: SystemTime,
}

/// 执行单轮无锁 CAS 垃圾回收（同步阻塞 IO，生产中由 `spawn_blocking` 调用）。
pub fn run_gc_once(store: &CasStore, policy: &CasGcPolicy, now: SystemTime) -> CasGcStats {
    let mut stats = CasGcStats::default();

    // 1. 清理 cas/tmp/ 中超过 tmp_max_age（默认 1h）的孤儿临时文件
    let tmp_root = store.tmp_root();
    if let Ok(entries) = std::fs::read_dir(&tmp_root) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.file_type().is_file() {
                continue;
            }
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let age = now.duration_since(modified).unwrap_or(Duration::ZERO);
            if age > policy.tmp_max_age
                && std::fs::remove_file(&path).is_ok()
            {
                stats.removed_tmp_files += 1;
            }
        }
    }

    // 2. 扫描 cas/sha256/*/*：清理超过 TTL（默认 14d）的冷对象，并收集剩余存活对象
    let blobs_root = store.blobs_root();
    let mut live_blobs: Vec<LiveBlobRecord> = Vec::new();
    let mut total_live_bytes = 0u64;

    if let Ok(shards) = std::fs::read_dir(&blobs_root) {
        for shard in shards.flatten() {
            let shard_path = shard.path();
            let Ok(shard_meta) = std::fs::symlink_metadata(&shard_path) else {
                continue;
            };
            if !shard_meta.file_type().is_dir() {
                continue;
            }
            let Ok(files) = std::fs::read_dir(&shard_path) else {
                continue;
            };
            for file_entry in files.flatten() {
                let blob_path = file_entry.path();
                let Ok(meta) = std::fs::symlink_metadata(&blob_path) else {
                    continue;
                };
                if !meta.file_type().is_file() {
                    continue;
                }
                let size = meta.len();
                let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                let age = now.duration_since(modified).unwrap_or(Duration::ZERO);
                if age > policy.blob_ttl {
                    if std::fs::remove_file(&blob_path).is_ok() {
                        stats.expired_blobs += 1;
                        stats.expired_bytes = stats.expired_bytes.saturating_add(size);
                    }
                    continue;
                }
                total_live_bytes = total_live_bytes.saturating_add(size);
                live_blobs.push(LiveBlobRecord {
                    path: blob_path,
                    size,
                    modified,
                });
            }
        }
    }

    // 3. 若存活对象总大小超过水位（默认 25 GiB），按 mtime 升序（最老优先）淘汰至 <= max_bytes
    if total_live_bytes > policy.max_bytes {
        live_blobs.sort_by(|a, b| {
            a.modified
                .cmp(&b.modified)
                .then_with(|| a.path.cmp(&b.path))
        });
        let mut kept_blobs = 0u64;
        for rec in live_blobs {
            if total_live_bytes > policy.max_bytes {
                match std::fs::remove_file(&rec.path) {
                    Ok(()) => {
                        total_live_bytes = total_live_bytes.saturating_sub(rec.size);
                        stats.lru_evicted_blobs += 1;
                        stats.lru_evicted_bytes = stats.lru_evicted_bytes.saturating_add(rec.size);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        total_live_bytes = total_live_bytes.saturating_sub(rec.size);
                    }
                    Err(_) => {
                        kept_blobs += 1;
                    }
                }
            } else {
                kept_blobs += 1;
            }
        }
        stats.remaining_blobs = kept_blobs;
        stats.remaining_bytes = total_live_bytes;
    } else {
        stats.remaining_blobs = live_blobs.len() as u64;
        stats.remaining_bytes = total_live_bytes;
    }

    stats
}

/// 启动后台定期 CAS GC 任务（不阻塞 Runner 上线注册，随 `shutdown` 优雅停止）。
pub fn spawn_background_gc(
    workspace_root: PathBuf,
    shutdown: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    let policy = CasGcPolicy::from_env();
    let store = CasStore::new(&workspace_root);
    tokio::spawn(async move {
        loop {
            let store_for_tick = store.clone();
            let res = tokio::task::spawn_blocking(move || {
                run_gc_once(&store_for_tick, &policy, SystemTime::now())
            })
            .await;
            match res {
                Ok(stats) => {
                    if stats.removed_tmp_files > 0
                        || stats.expired_blobs > 0
                        || stats.lru_evicted_blobs > 0
                    {
                        tracing::info!(
                            removed_tmp_files = stats.removed_tmp_files,
                            expired_blobs = stats.expired_blobs,
                            expired_bytes = stats.expired_bytes,
                            lru_evicted_blobs = stats.lru_evicted_blobs,
                            lru_evicted_bytes = stats.lru_evicted_bytes,
                            remaining_blobs = stats.remaining_blobs,
                            remaining_bytes = stats.remaining_bytes,
                            "[cas-gc] 后台回收完成"
                        );
                    }
                }
                Err(err) => {
                    tracing::error!(error = %err, "[cas-gc] 后台回收任务 panic");
                }
            }

            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(policy.interval) => {}
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn sha_hex(data: &[u8]) -> String {
        Sha256::digest(data)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn set_age_ago(path: &std::path::Path, now: SystemTime, age: Duration) {
        let target = now - age;
        let ft = filetime::FileTime::from_system_time(target);
        filetime::set_file_mtime(path, ft).unwrap();
    }

    #[test]
    fn gc_cleans_stale_tmp_evicts_ttl_expired_and_enforces_lru_watermark() {
        let root = std::env::temp_dir().join(format!(
            "forge-cas-gc-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let store = CasStore::new(&root);
        std::fs::create_dir_all(store.tmp_root()).unwrap();
        let now = SystemTime::now();

        // 1. tmp 文件：一个 2h 前（应清理），一个 5min 前（活跃上传中，必须保留）
        let old_tmp = store.tmp_root().join("stale.tmp");
        let fresh_tmp = store.tmp_root().join("active.tmp");
        std::fs::write(&old_tmp, b"orphan").unwrap();
        std::fs::write(&fresh_tmp, b"uploading").unwrap();
        set_age_ago(&old_tmp, now, Duration::from_secs(2 * 3600));
        set_age_ago(&fresh_tmp, now, Duration::from_secs(300));

        // 2. CAS blobs：
        //   - expired_blob (15d 前 -> TTL 淘汰)
        //   - cold_blob (3d 前, 60B -> LRU 水位淘汰)
        //   - hot_blob (10min 前, 60B -> 保留)
        let expired_data = [b'e'; 60];
        let cold_data = [b'c'; 60];
        let hot_data = [b'h'; 60];
        let p_expired = store
            .ingest_single_reader(&sha_hex(&expired_data), 60, &expired_data[..], 1024)
            .unwrap();
        let p_cold = store
            .ingest_single_reader(&sha_hex(&cold_data), 60, &cold_data[..], 1024)
            .unwrap();
        let p_hot = store
            .ingest_single_reader(&sha_hex(&hot_data), 60, &hot_data[..], 1024)
            .unwrap();

        set_age_ago(&p_expired, now, Duration::from_secs(15 * 86400));
        set_age_ago(&p_cold, now, Duration::from_secs(3 * 86400));
        set_age_ago(&p_hot, now, Duration::from_secs(600));

        let policy = CasGcPolicy {
            tmp_max_age: Duration::from_secs(3600),
            blob_ttl: Duration::from_secs(14 * 86400),
            max_bytes: 80, // 只够容纳 1 个 60B 对象
            interval: Duration::from_secs(60),
        };
        let stats = run_gc_once(&store, &policy, now);

        assert_eq!(stats.removed_tmp_files, 1);
        assert!(!old_tmp.exists());
        assert!(fresh_tmp.exists(), "活跃 tmp 文件绝不可被误删");

        assert_eq!(stats.expired_blobs, 1);
        assert!(!p_expired.exists());

        assert_eq!(stats.lru_evicted_blobs, 1);
        assert!(!p_cold.exists(), "更久未访问的冷对象应优先被 LRU 淘汰");
        assert!(p_hot.exists(), "最近命中的热对象必须保留");
        assert_eq!(stats.remaining_blobs, 1);
        assert_eq!(stats.remaining_bytes, 60);

        let _ = std::fs::remove_dir_all(&root);
    }
}
