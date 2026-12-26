//! 产物差量基线存储（`<workspace_root>/.artifact-bases/`）。
//!
//! 负责在构建产物收集完成后，将符合条件的未压缩 `.tar` 产物零拷贝归档进同分区基线池，
//! 供后续下载请求在 `zstd-patch` 编码时作为 `CCtx::ref_prefix` 字典使用。
//!
//! ## 安全与资源不变量
//! 1. **严格项目隔离**：索引与磁盘路径按 `(project_id, sha256)` 强隔离，绝不跨项目命中，
//!    防止某项目通过提交猜测的 `base_sha256` 探测其它项目的构建产物内容。
//! 2. **零拷贝优先**：默认落在 `workspace_root` 同分区，优先使用 `std::fs::hard_link` 零拷贝、
//!    零额外磁盘占用；跨分区或底层文件系统不支持 hardlink 时自动降级原子 `copy + rename`。
//! 3. **防淘汰竞态**：`lookup` 直接返回已打开的只读 `std::fs::File`（且使用 `O_NOFOLLOW`），
//!    即使并发 LRU 淘汰移除了路径目录项，正在编码的 `mmap` 与 fd 在整个生命周期内依然有效。
//! 4. **有界 LRU**：默认上限 8 GiB / 最多 6 份，超出后按最近访问时间淘汰最老条目。

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use forge_proto::artifact_encoding::{
    MAX_PATCH_BASE_BYTES, MIN_PATCH_BASE_BYTES, is_valid_sha256_hex, is_zstd_delta_candidate,
};

/// 基线存储配置。
#[derive(Debug, Clone)]
pub struct ArtifactBaseStoreConfig {
    pub root_dir: PathBuf,
    pub max_bytes: u64,
    pub max_entries: usize,
    pub min_entry_bytes: u64,
    pub max_entry_bytes: u64,
}

impl ArtifactBaseStoreConfig {
    pub fn from_runner_config(
        workspace_root: &Path,
        cfg: &crate::config::ArtifactsConfig,
    ) -> Self {
        Self {
            root_dir: cfg.resolved_base_store_dir(workspace_root),
            max_bytes: cfg.base_store_max_bytes,
            max_entries: cfg.base_store_max_entries,
            min_entry_bytes: MIN_PATCH_BASE_BYTES,
            max_entry_bytes: MAX_PATCH_BASE_BYTES,
        }
    }

    #[cfg(test)]
    pub fn for_test(root_dir: PathBuf, max_bytes: u64, max_entries: usize) -> Self {
        Self {
            root_dir,
            max_bytes,
            max_entries,
            min_entry_bytes: MIN_PATCH_BASE_BYTES,
            max_entry_bytes: MAX_PATCH_BASE_BYTES,
        }
    }
}

/// 命中基线后的只读文件句柄。
pub struct OpenedBase {
    pub file: File,
    pub size: u64,
}

/// 基线写入结果，供日志与单测核查。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseRecordOutcome {
    /// 不符合准入条件（非 `.tar`、尺寸不在范围、ID/哈希非法、或容量配额关闭）已跳过。
    Skipped,
    /// 同 `(project_id, sha256)` 基线已存在且有效，已刷新 LRU 时间。
    AlreadyPresent,
    /// 新写入成功。
    Stored { hard_linked: bool },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct BaseKey {
    project_id: String,
    sha256: String,
}

#[derive(Debug, Clone)]
struct BaseEntry {
    path: PathBuf,
    size: u64,
    last_accessed_ms: u64,
}

#[derive(Default)]
struct BaseStoreIndex {
    entries: HashMap<BaseKey, BaseEntry>,
    total_bytes: u64,
    /// 单调递增逻辑序号，避免同一毫秒内多次写入时 LRU 排序出现平局抖动。
    clock_seq: u64,
}

impl BaseStoreIndex {
    fn next_access_stamp(&mut self) -> u64 {
        let now_ms = now_unix_ms();
        let next = now_ms.max(self.clock_seq.saturating_add(1));
        self.clock_seq = next;
        next
    }
}

/// 按 `(project_id, sha256)` 严格隔离的有界 LRU 基线池。
pub struct ArtifactBaseStore {
    config: ArtifactBaseStoreConfig,
    index: Mutex<BaseStoreIndex>,
}

impl ArtifactBaseStore {
    /// 初始化基线池：创建目录、清理残留 `.tmp.*` 临时文件、扫描已有基线并执行一次有界淘汰。
    pub fn new(config: ArtifactBaseStoreConfig) -> Self {
        let store = Self {
            config,
            index: Mutex::new(BaseStoreIndex::default()),
        };
        store.init_and_scan();
        store
    }

    /// 供测试与默认环境从 `workspace_root` 构造默认有界基线池。
    #[cfg(test)]
    pub fn with_defaults(workspace_root: &Path) -> Self {
        let cfg = crate::config::ArtifactsConfig::default();
        Self::new(ArtifactBaseStoreConfig::from_runner_config(
            workspace_root,
            &cfg,
        ))
    }

    fn init_and_scan(&self) {
        if let Err(err) = std::fs::create_dir_all(&self.config.root_dir) {
            tracing::warn!(
                dir = %self.config.root_dir.display(),
                error = %err,
                "创建产物基线目录失败，zstd-patch 基线缓存暂不可用"
            );
            return;
        }

        let mut scanned: Vec<(BaseKey, BaseEntry)> = Vec::new();
        let Ok(project_dirs) = std::fs::read_dir(&self.config.root_dir) else {
            return;
        };
        for dir_entry in project_dirs.flatten() {
            let path = dir_entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.file_type().is_dir() {
                // 清理根目录意外残留的临时文件。
                if let Some(name) = path.file_name().and_then(|n| n.to_str())
                    && name.contains(".tmp.")
                {
                    let _ = std::fs::remove_file(&path);
                }
                continue;
            }
            let Some(project_id) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !is_safe_project_id(project_id) {
                continue;
            }
            let Ok(files) = std::fs::read_dir(&path) else {
                continue;
            };
            for file_entry in files.flatten() {
                let file_path = file_entry.path();
                let Some(file_name) = file_path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if file_name.starts_with('.') || file_name.contains(".tmp.") {
                    let _ = std::fs::remove_file(&file_path);
                    continue;
                }
                let Some(sha256) = file_name.strip_suffix(".tar") else {
                    continue;
                };
                if !is_valid_sha256_hex(sha256) {
                    continue;
                }
                let Ok(fmeta) = std::fs::symlink_metadata(&file_path) else {
                    continue;
                };
                if !fmeta.file_type().is_file() {
                    continue;
                }
                let size = fmeta.len();
                if size < self.config.min_entry_bytes || size > self.config.max_entry_bytes {
                    let _ = std::fs::remove_file(&file_path);
                    continue;
                }
                let mtime_ms = fmeta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                scanned.push((
                    BaseKey {
                        project_id: project_id.to_string(),
                        sha256: sha256.to_string(),
                    },
                    BaseEntry {
                        path: file_path,
                        size,
                        last_accessed_ms: mtime_ms,
                    },
                ));
            }
        }

        let mut guard = self.index.lock().unwrap_or_else(|e| e.into_inner());
        for (key, entry) in scanned {
            guard.total_bytes = guard.total_bytes.saturating_add(entry.size);
            guard.clock_seq = guard.clock_seq.max(entry.last_accessed_ms);
            guard.entries.insert(key, entry);
        }
        let evicted = self.evict_locked(&mut guard, None);
        if !evicted.is_empty() {
            drop(guard);
            remove_evicted_files(&evicted, &self.config.root_dir);
        }
    }

    /// 尝试把一次成功构建的产物归档为差量基线（同步阻塞，请在 `spawn_blocking` 中调用）。
    pub fn record_artifact(
        &self,
        project_id: &str,
        artifact_name: &str,
        sha256: &str,
        source_path: &Path,
        size: u64,
    ) -> io::Result<BaseRecordOutcome> {
        if !is_zstd_delta_candidate(artifact_name) {
            return Ok(BaseRecordOutcome::Skipped);
        }
        if size < self.config.min_entry_bytes || size > self.config.max_entry_bytes {
            return Ok(BaseRecordOutcome::Skipped);
        }
        if !is_safe_project_id(project_id) || !is_valid_sha256_hex(sha256) {
            return Ok(BaseRecordOutcome::Skipped);
        }
        if self.config.max_entries == 0 || self.config.max_bytes < size {
            return Ok(BaseRecordOutcome::Skipped);
        }

        let key = BaseKey {
            project_id: project_id.to_string(),
            sha256: sha256.to_string(),
        };
        let final_path = self.entry_path(project_id, sha256);

        // 若索引与磁盘均已存在相同条目且尺寸一致，只刷新 LRU 时间戳，零额外 IO。
        {
            let mut guard = self.index.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = guard.entries.get(&key)
                && existing.size == size
                && std::fs::symlink_metadata(&existing.path)
                    .map(|m| m.file_type().is_file() && m.len() == size)
                    .unwrap_or(false)
            {
                let stamp = guard.next_access_stamp();
                if let Some(entry) = guard.entries.get_mut(&key) {
                    entry.last_accessed_ms = stamp;
                }
                return Ok(BaseRecordOutcome::AlreadyPresent);
            }
        }

        let project_dir = self.config.root_dir.join(project_id);
        std::fs::create_dir_all(&project_dir)?;
        let tmp_path = unique_tmp_path(&project_dir, sha256);

        let hard_linked = match std::fs::hard_link(source_path, &tmp_path) {
            Ok(()) => true,
            Err(_) => {
                // 跨分区（EXDEV）或底层文件系统不支持 hardlink：降级为原子 copy + rename。
                let _ = std::fs::remove_file(&tmp_path);
                if let Err(copy_err) = std::fs::copy(source_path, &tmp_path) {
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err(copy_err);
                }
                false
            }
        };

        if let Err(rename_err) = std::fs::rename(&tmp_path, &final_path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(rename_err);
        }

        let evicted = {
            let mut guard = self.index.lock().unwrap_or_else(|e| e.into_inner());
            let stamp = guard.next_access_stamp();
            if let Some(prev) = guard.entries.remove(&key) {
                guard.total_bytes = guard.total_bytes.saturating_sub(prev.size);
            }
            guard.total_bytes = guard.total_bytes.saturating_add(size);
            guard.entries.insert(
                key.clone(),
                BaseEntry {
                    path: final_path,
                    size,
                    last_accessed_ms: stamp,
                },
            );
            self.evict_locked(&mut guard, Some(&key))
        };

        if !evicted.is_empty() {
            remove_evicted_files(&evicted, &self.config.root_dir);
        }

        Ok(BaseRecordOutcome::Stored { hard_linked })
    }

    /// 按 `(project_id, sha256)` 严格隔离查找基线，命中后直接返回只读 `OpenedBase`。
    /// 任何非法入参、跨项目查询、磁盘缺失或尺寸漂移均返回 `None`。
    pub fn lookup(&self, project_id: &str, sha256: &str) -> Option<OpenedBase> {
        if !is_safe_project_id(project_id) || !is_valid_sha256_hex(sha256) {
            return None;
        }
        let key = BaseKey {
            project_id: project_id.to_string(),
            sha256: sha256.to_string(),
        };

        let (path, expected_size) = {
            let mut guard = self.index.lock().unwrap_or_else(|e| e.into_inner());
            let entry = guard.entries.get(&key)?;
            let path = entry.path.clone();
            let size = entry.size;
            let stamp = guard.next_access_stamp();
            if let Some(e) = guard.entries.get_mut(&key) {
                e.last_accessed_ms = stamp;
            }
            (path, size)
        };

        let file = match open_readonly_nofollow(&path) {
            Ok(f) => f,
            Err(_) => {
                self.remove_stale_key(&key);
                return None;
            }
        };

        let Ok(meta) = file.metadata() else {
            self.remove_stale_key(&key);
            return None;
        };
        if !meta.file_type().is_file() || meta.len() != expected_size {
            tracing::warn!(
                project_id,
                sha256,
                expected_size,
                actual_size = meta.len(),
                "基线文件尺寸与索引不符（疑似共享 inode 被原位改写），已剔除并按 base_miss 处理"
            );
            self.remove_stale_key(&key);
            let _ = std::fs::remove_file(&path);
            return None;
        }

        Some(OpenedBase {
            file,
            size: expected_size,
        })
    }

    #[cfg(test)]
    pub fn stats(&self) -> (usize, u64) {
        let guard = self.index.lock().unwrap_or_else(|e| e.into_inner());
        (guard.entries.len(), guard.total_bytes)
    }

    fn entry_path(&self, project_id: &str, sha256: &str) -> PathBuf {
        self.config
            .root_dir
            .join(project_id)
            .join(format!("{sha256}.tar"))
    }

    fn remove_stale_key(&self, key: &BaseKey) {
        let mut guard = self.index.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = guard.entries.remove(key) {
            guard.total_bytes = guard.total_bytes.saturating_sub(prev.size);
        }
    }

    /// 锁内按最久未访问顺序淘汰超出份数或字节上限的条目；保留 `protected`（本次刚写入条目）。
    fn evict_locked(
        &self,
        index: &mut BaseStoreIndex,
        protected: Option<&BaseKey>,
    ) -> Vec<PathBuf> {
        let mut evicted = Vec::new();
        while index.entries.len() > self.config.max_entries
            || index.total_bytes > self.config.max_bytes
        {
            let victim = index
                .entries
                .iter()
                .filter(|(k, _)| Some(*k) != protected)
                .min_by_key(|(_, v)| v.last_accessed_ms)
                .map(|(k, _)| k.clone());
            let Some(victim_key) = victim else {
                break;
            };
            if let Some(entry) = index.entries.remove(&victim_key) {
                index.total_bytes = index.total_bytes.saturating_sub(entry.size);
                evicted.push(entry.path);
            }
        }
        evicted
    }
}

fn is_safe_project_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn unique_tmp_path(dir: &Path, sha256: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(".{sha256}.tmp.{}.{seq}", std::process::id()))
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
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

fn remove_evicted_files(paths: &[PathBuf], root_dir: &Path) {
    for path in paths {
        let _ = std::fs::remove_file(path);
        if let Some(parent) = path.parent()
            && parent != root_dir
        {
            // 空项目目录顺带清理，非空时 remove_dir 会安全返回 ENOTEMPTY 忽略。
            let _ = std::fs::remove_dir(parent);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn temp_dir(name: &str) -> PathBuf {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "forge-runner-test-base-store-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sha_tag(ch: char) -> String {
        ch.to_string().repeat(64)
    }

    #[test]
    fn enforces_project_isolation_and_blocks_cross_project_lookup() {
        let dir = temp_dir("isolation");
        let src = dir.join("app.tar");
        let payload = vec![0x42u8; 4096];
        std::fs::write(&src, &payload).unwrap();

        let mut cfg = ArtifactBaseStoreConfig::for_test(dir.join(".artifact-bases"), 1024 * 1024, 6);
        cfg.min_entry_bytes = 1024;
        let store = ArtifactBaseStore::new(cfg);

        let sha = sha_tag('a');
        let outcome = store
            .record_artifact("prj_alpha", "app.tar", &sha, &src, payload.len() as u64)
            .unwrap();
        assert_eq!(outcome, BaseRecordOutcome::Stored { hard_linked: true });

        // 同项目命中且字节完整
        let mut hit = store.lookup("prj_alpha", &sha).expect("同项目必须命中基线");
        assert_eq!(hit.size, payload.len() as u64);
        let mut buf = Vec::new();
        hit.file.read_to_end(&mut buf).unwrap();
        assert_eq!(buf, payload);

        // 跨项目绝不可命中，防跨项目哈希探测
        assert!(
            store.lookup("prj_beta", &sha).is_none(),
            "跨 project_id 查询同 sha256 必须返回 None，绝不可越权命中"
        );
        // 路径穿越 ID 必须拒绝
        assert!(store.lookup("../prj_alpha", &sha).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn filters_non_tar_and_out_of_bounds_sizes_and_uses_same_partition_hardlink() {
        let dir = temp_dir("filters");
        let tar_ok = dir.join("ok.tar");
        let tar_gz = dir.join("skip.tar.gz");
        let tar_small = dir.join("small.tar");
        std::fs::write(&tar_ok, vec![1u8; 4096]).unwrap();
        std::fs::write(&tar_gz, vec![2u8; 4096]).unwrap();
        std::fs::write(&tar_small, vec![3u8; 512]).unwrap();

        let mut cfg = ArtifactBaseStoreConfig::for_test(dir.join(".artifact-bases"), 1024 * 1024, 6);
        cfg.min_entry_bytes = 2048;
        cfg.max_entry_bytes = 8192;
        let store = ArtifactBaseStore::new(cfg);

        assert_eq!(
            store.record_artifact("prj_a", "skip.tar.gz", &sha_tag('1'), &tar_gz, 4096).unwrap(),
            BaseRecordOutcome::Skipped
        );
        assert_eq!(
            store.record_artifact("prj_a", "small.tar", &sha_tag('2'), &tar_small, 512).unwrap(),
            BaseRecordOutcome::Skipped
        );
        assert_eq!(
            store.record_artifact("prj_a", "huge.tar", &sha_tag('3'), &tar_ok, 16384).unwrap(),
            BaseRecordOutcome::Skipped
        );

        let res = store
            .record_artifact("prj_a", "ok.tar", &sha_tag('4'), &tar_ok, 4096)
            .unwrap();
        assert_eq!(res, BaseRecordOutcome::Stored { hard_linked: true });

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let src_ino = std::fs::metadata(&tar_ok).unwrap().ino();
            let base_ino = store
                .lookup("prj_a", &sha_tag('4'))
                .unwrap()
                .file
                .metadata()
                .unwrap()
                .ino();
            assert_eq!(src_ino, base_ino, "同分区基线写入必须走 hard_link 零拷贝共享 inode");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn evicts_least_recently_used_by_entry_count_and_byte_budget_and_recovers_on_restart() {
        let dir = temp_dir("lru");
        let base_dir = dir.join(".artifact-bases");
        let mut cfg = ArtifactBaseStoreConfig::for_test(base_dir.clone(), 10_000, 2);
        cfg.min_entry_bytes = 1024;
        let store = ArtifactBaseStore::new(cfg.clone());

        let f1 = dir.join("1.tar");
        let f2 = dir.join("2.tar");
        let f3 = dir.join("3.tar");
        std::fs::write(&f1, vec![1u8; 4000]).unwrap();
        std::fs::write(&f2, vec![2u8; 4000]).unwrap();
        std::fs::write(&f3, vec![3u8; 4000]).unwrap();

        let s1 = sha_tag('1');
        let s2 = sha_tag('2');
        let s3 = sha_tag('3');

        store.record_artifact("prj_a", "1.tar", &s1, &f1, 4000).unwrap();
        store.record_artifact("prj_a", "2.tar", &s2, &f2, 4000).unwrap();
        // 访问 s1 刷新其 LRU 时间，使 s2 成为最久未访问者
        assert!(store.lookup("prj_a", &s1).is_some());

        // 写入 s3（超出 max_entries=2 且超出 max_bytes=10000）→ 应淘汰 s2，保留 s1 和 s3
        store.record_artifact("prj_a", "3.tar", &s3, &f3, 4000).unwrap();
        assert!(store.lookup("prj_a", &s2).is_none(), "最久未访问的 s2 应被淘汰");
        assert!(store.lookup("prj_a", &s1).is_some(), "最近访问过的 s1 应保留");
        assert!(store.lookup("prj_a", &s3).is_some(), "新写入的 s3 应保留");
        assert_eq!(store.stats(), (2, 8000));

        // 模拟重启恢复 + 残留 tmp 清理
        let stray_tmp = base_dir.join("prj_a").join(".stray.tmp.1.0");
        std::fs::write(&stray_tmp, b"partial").unwrap();
        let restarted = ArtifactBaseStore::new(cfg);
        assert!(!stray_tmp.exists(), "重启扫描必须清理残留 .tmp 文件");
        assert_eq!(restarted.stats(), (2, 8000));
        assert!(restarted.lookup("prj_a", &s1).is_some());
        assert!(restarted.lookup("prj_a", &s3).is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
