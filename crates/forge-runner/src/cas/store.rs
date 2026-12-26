//! 全局 CAS 对象入库、独立 inode 物化与单文件损坏毫秒级自愈（docs/design/47 §5.1 / §5.2）。

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Context;
use forge_proto::cas_sync::{CasBlobItem, CasWireEncoding, is_valid_lowercase_sha256};
use forge_proto::generated::changeset_meta::{ChangesetMeta, ChangesetMetaUpsertsItem};
use sha2::{Digest, Sha256};

use crate::ownership::WorkspaceOwner;
use crate::sync::fsmeta::{
    is_safe_mode, is_symlink_target_within_workspace, sanitize_relative, set_mode, set_mtime,
    validate_entry_path,
};
use crate::sync::manifest::{Entry, Manifest};
use crate::sync::{ScratchBlocked, clear_or_rotate_scratch};

static NEXT_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct CasStore {
    cas_root: PathBuf,
}

#[derive(Debug)]
pub enum CasApplyError {
    VersionMismatch { current: u64 },
    InvalidBody(String),
    TooLarge { limit: u64 },
    HashMismatch { sha256: String, actual: String },
    UnsafeMode { path: String, mode: i64 },
    PathEscape { path: String },
    ExcludedPath { path: String },
    Scratch(ScratchBlocked),
    Io(anyhow::Error),
}

#[derive(Debug)]
pub enum ReconcileOutcome {
    /// 全局 CAS 缺失部分对象（或检出损坏已被物理 unlink 隔离）：不触碰 `src/`、不推进 `manifest.version`。
    MissingBlobs {
        current_version: u64,
        missing_blobs: Vec<String>,
    },
    /// 全部对象就绪并完成收敛：`applied_files == 0`（且原 `version > 0`）时为真零变更，不自增版本。
    Applied {
        manifest_version: u64,
        applied_files: u64,
        added: Vec<String>,
        modified: Vec<String>,
        deletes: Vec<String>,
    },
}

enum PlannedTargetAction {
    ReuseInPlace {
        path: String,
        mtime_ms: u64,
        size: u64,
        mode: u32,
        sha256: String,
        mode_changed: bool,
    },
    StageFile {
        path: String,
        staged_path: PathBuf,
        mtime_ms: u64,
        size: u64,
        mode: u32,
        sha256: String,
    },
    Symlink {
        path: String,
        link_target: String,
        unchanged: bool,
    },
}

impl CasStore {
    pub fn new(workspace_root: &Path) -> Self {
        Self {
            cas_root: workspace_root.join("cas"),
        }
    }

    pub fn blobs_root(&self) -> PathBuf {
        self.cas_root.join("sha256")
    }

    pub fn tmp_root(&self) -> PathBuf {
        self.cas_root.join("tmp")
    }

    /// 计算合法小写 64-hex `sha256` 对应的不可变存储路径：`cas/sha256/{h[0..2]}/{sha256}`。
    pub fn blob_path(&self, sha256: &str) -> Result<PathBuf, CasApplyError> {
        if !is_valid_lowercase_sha256(sha256) {
            return Err(CasApplyError::InvalidBody(format!(
                "非法的 CAS sha256 键（必须是 64 位小写十六进制）: {sha256}"
            )));
        }
        Ok(self.blobs_root().join(&sha256[..2]).join(sha256))
    }

    fn next_tmp_file_path(&self, tag: &str) -> Result<PathBuf, CasApplyError> {
        let tmp_dir = self.tmp_root();
        std::fs::create_dir_all(&tmp_dir)
            .with_context(|| format!("创建 CAS tmp 目录失败: {}", tmp_dir.display()))
            .map_err(CasApplyError::Io)?;
        let seq = NEXT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        Ok(tmp_dir.join(format!("{tag}-{pid}-{seq}.tmp")))
    }

    /// 流式接收单份文件字节并强校验 `SHA-256` + `expected_size`，以 `0o444` 只读原子落盘入库。
    pub fn ingest_single_reader(
        &self,
        expected_sha256: &str,
        expected_size: u64,
        reader: impl Read,
        max_bytes: u64,
    ) -> Result<PathBuf, CasApplyError> {
        self.ingest_single_reader_with_shard_cache(
            expected_sha256,
            expected_size,
            reader,
            max_bytes,
            None,
        )
    }

    fn ingest_single_reader_with_shard_cache(
        &self,
        expected_sha256: &str,
        expected_size: u64,
        mut reader: impl Read,
        max_bytes: u64,
        ensured_shards: Option<&mut HashSet<[u8; 2]>>,
    ) -> Result<PathBuf, CasApplyError> {
        let final_path = self.blob_path(expected_sha256)?;
        // `blob_path` 已通过 `is_valid_lowercase_sha256` 强校验长度为 64 位 ASCII hex，前 2 字节安全无越界。
        let sha_bytes = expected_sha256.as_bytes();
        let shard_key: [u8; 2] = [sha_bytes[0], sha_bytes[1]];
        if expected_size > max_bytes {
            return Err(CasApplyError::TooLarge { limit: max_bytes });
        }

        // 若目标已存在且字节数一致，仍流式消费并校验上传流自身完整合法，校验通过后 touch mtime 刷新活跃度。
        if let Ok(meta) = std::fs::metadata(&final_path)
            && meta.is_file()
            && meta.len() == expected_size
        {
            let (actual_sha, actual_size) = hash_and_count_stream(&mut reader, max_bytes)?;
            if actual_size != expected_size || actual_sha != expected_sha256 {
                return Err(CasApplyError::HashMismatch {
                    sha256: expected_sha256.to_string(),
                    actual: actual_sha,
                });
            }
            touch_file_mtime_now(&final_path);
            return Ok(final_path);
        }

        let tmp_path = self.next_tmp_file_path("ingest")?;
        let mut file = std::fs::File::create(&tmp_path)
            .with_context(|| format!("创建 CAS 临时文件失败: {}", tmp_path.display()))
            .map_err(CasApplyError::Io)?;

        let mut hasher = Sha256::new();
        let mut written = 0u64;
        let mut buf = [0u8; 64 * 1024];
        let copy_res: Result<(), CasApplyError> = (|| {
            loop {
                let n = reader.read(&mut buf).map_err(|e| CasApplyError::Io(e.into()))?;
                if n == 0 {
                    break;
                }
                written = written.saturating_add(n as u64);
                if written > max_bytes {
                    return Err(CasApplyError::TooLarge { limit: max_bytes });
                }
                hasher.update(&buf[..n]);
                file.write_all(&buf[..n])
                    .map_err(|e| CasApplyError::Io(e.into()))?;
            }
            Ok(())
        })();

        if let Err(err) = copy_res {
            drop(file);
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }

        let actual_sha = hex_encode(hasher.finalize());
        if written != expected_size || actual_sha != expected_sha256 {
            drop(file);
            let _ = std::fs::remove_file(&tmp_path);
            return Err(CasApplyError::HashMismatch {
                sha256: expected_sha256.to_string(),
                actual: actual_sha,
            });
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perm = std::fs::Permissions::from_mode(0o444);
            if let Err(e) = file.set_permissions(perm) {
                drop(file);
                let _ = std::fs::remove_file(&tmp_path);
                return Err(CasApplyError::Io(e.into()));
            }
        }

        // 不在此处对每个 CAS 单文件调用 `file.sync_all()`（逐文件 fsync）：
        // 1. 全局 CAS 属于可重建内容寻址缓存，而非不可恢复的工作区账本元数据；
        // 2. 物化读端 `materialize_verified_copy` 每次都会做流式 `SHA-256` + `expected_size` 强校验，
        //    即便极端宿主机掉电留下未落盘的 0 字节或截断文件，下次 `Reconcile` 也会当场检出、物理 `unlink`
        //    隔离坏文件并退回 `missingBlobs` 由客户端同轮补传自愈；
        // 3. 在机械硬盘（HDD, ROTA=1）上对 4 万个小文件逐一 `fsync` 会将首次冷传拖慢至 ~22 分钟而无必要收益。
        // 显式关闭句柄后再原子 rename（防 Windows 文件锁与 Linux ETXTBSY / 句柄悬留）
        drop(file);

        let mut shard_cache = ensured_shards;
        let need_mkdir = match shard_cache.as_deref() {
            Some(set) => !set.contains(&shard_key),
            None => true,
        };
        if need_mkdir
            && let Some(parent) = final_path.parent()
        {
            if let Err(e) = std::fs::create_dir_all(parent) {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(CasApplyError::Io(e.into()));
            }
            if let Some(set) = shard_cache.as_deref_mut() {
                set.insert(shard_key);
            }
        }
        let rename_res = match std::fs::rename(&tmp_path, &final_path) {
            Ok(()) => Ok(()),
            // 防御极端外部并发删除了已缓存的空分片子目录：遇到 NotFound 时重建父目录再试一次
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Some(parent) = final_path.parent()
                    && let Err(mk_err) = std::fs::create_dir_all(parent)
                {
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err(CasApplyError::Io(mk_err.into()));
                }
                if let Some(set) = shard_cache {
                    set.insert(shard_key);
                }
                std::fs::rename(&tmp_path, &final_path)
            }
            Err(e) => Err(e),
        };
        if let Err(e) = rename_res {
            // 若极小概率目标刚被并发线程设成只读且父目录权限正常，同目录 rename 在 POSIX 下仍成功；
            // 若真的失败则清理自己的 tmp，不留孤儿。
            let _ = std::fs::remove_file(&tmp_path);
            return Err(CasApplyError::Io(
                anyhow::Error::new(e).context(format!("rename CAS 对象失败: {}", final_path.display())),
            ));
        }
        Ok(final_path)
    }

    /// 处理 `CasChangesetOp::UploadBlobs`：流式解压（`zstd` 或 `identity`）并解包 tar 流，
    /// 逐个强校验 `SHA-256` 并原子入库到全局 CAS。
    pub fn ingest_blobs_tar_blocking(
        &self,
        blobs: &[CasBlobItem],
        encoding: CasWireEncoding,
        payload_reader: impl Read,
        max_expanded_bytes: u64,
    ) -> Result<u64, CasApplyError> {
        for item in blobs {
            if !is_valid_lowercase_sha256(&item.sha256) {
                return Err(CasApplyError::InvalidBody(format!(
                    "UploadBlobs 包含非法 sha256: {}",
                    item.sha256
                )));
            }
        }

        match encoding {
            CasWireEncoding::Identity => {
                self.ingest_tar_entries(blobs, payload_reader, max_expanded_bytes)
            }
            CasWireEncoding::Zstd => {
                let decoder = zstd::stream::read::Decoder::new(payload_reader)
                    .map_err(|e| CasApplyError::InvalidBody(format!("初始化 zstd 解码流失败: {e}")))?;
                self.ingest_tar_entries(blobs, decoder, max_expanded_bytes)
            }
        }
    }

    fn ingest_tar_entries(
        &self,
        blobs: &[CasBlobItem],
        tar_reader: impl Read,
        max_expanded_bytes: u64,
    ) -> Result<u64, CasApplyError> {
        let mut archive = tar::Archive::new(tar_reader);
        let entries = archive
            .entries()
            .map_err(|e| CasApplyError::InvalidBody(format!("读取 UploadBlobs tar 流失败: {e}")))?;

        let mut total_expanded = 0u64;
        let mut count = 0usize;
        // 缓存本批次内已确保创建的 2 字符分片桶（最多 256 个），避免单批数千小文件重复 `create_dir_all` 系统调用。
        let mut ensured_shards: HashSet<[u8; 2]> = HashSet::with_capacity(blobs.len().min(256));
        for (idx, entry_res) in entries.enumerate() {
            count += 1;
            let mut entry = entry_res.map_err(|e| {
                CasApplyError::InvalidBody(format!("解析 UploadBlobs tar 条目 #{idx} 失败: {e}"))
            })?;
            let Some(expected) = blobs.get(idx) else {
                continue;
            };
            let entry_path = entry
                .path()
                .map_err(|e| CasApplyError::InvalidBody(format!("tar 条目路径非法: {e}")))?
                .to_string_lossy()
                .into_owned();
            let entry_name = entry_path.trim_start_matches("./");
            if !entry_name.is_empty() && entry_name != expected.sha256 {
                return Err(CasApplyError::InvalidBody(format!(
                    "UploadBlobs tar 条目 #{idx} 名称 ({entry_name}) 与声明 sha256 ({}) 不一致",
                    expected.sha256
                )));
            }
            total_expanded = total_expanded.saturating_add(expected.size);
            if total_expanded > max_expanded_bytes {
                return Err(CasApplyError::TooLarge {
                    limit: max_expanded_bytes,
                });
            }
            let remaining_budget = max_expanded_bytes
                .saturating_sub(total_expanded.saturating_sub(expected.size));
            self.ingest_single_reader_with_shard_cache(
                &expected.sha256,
                expected.size,
                &mut entry,
                remaining_budget,
                Some(&mut ensured_shards),
            )?;
        }

        if count != blobs.len() {
            return Err(CasApplyError::InvalidBody(format!(
                "UploadBlobs tar 条目数（{count}）与声明 blobs 长度（{}）不一致",
                blobs.len()
            )));
        }
        Ok(total_expanded)
    }

    /// 顺手把工作区内已校验匹配的原位文件预热进全局 CAS（失败静默跳过，不阻塞构建）。
    fn warm_from_verified_local_file(&self, sha256: &str, size: u64, src_file: &Path) {
        let Ok(final_path) = self.blob_path(sha256) else {
            return;
        };
        if final_path.is_file() {
            touch_file_mtime_now(&final_path);
            return;
        }
        if let Ok(file) = std::fs::File::open(src_file) {
            let _ = self.ingest_single_reader(sha256, size, file, u64::MAX);
        }
    }

    /// 执行 `CasChangesetOp::Reconcile`（必须在持有 `ws.sync_lock` 的 `spawn_blocking` 中调用）：
    ///   1. 校验目标树全部路径、exclude、mode、sha256 与 symlink 边界；
    ///   2. 通过 `Manifest::rebuild_from_disk_with_options` 结合 `stat-cache.v1` 获取 `src/` 真实盘面
    ///      （同时发现上轮构建产生的未跟踪脏文件，并受 `exclude` + `dir_prune` 保护不误碰 `Pods/`）；
    ///   3. 对需从 CAS 物化的文件创建**独立 inode** 并单次流式校验 `SHA-256`：
    ///      - 检出静默损坏时立即物理 `unlink` 该坏 CAS 对象、打 `WARN` 日志并归入 `missing_blobs`；
    ///   4. 若 `missing_blobs` 非空，清理 `.cas-staging` 原样退回；
    ///      若真零变更（`current_version > 0 && applied_files == 0`），不自增 `manifest.version`；
    ///      否则删除多余文件、原子 `rename` 独立 inode 文件到位、提交 `manifest.json`。
    pub fn reconcile_blocking(
        &self,
        ws_dir: &Path,
        meta: &ChangesetMeta,
        exclude: &globset::GlobSet,
        dir_prune: Option<&globset::GlobSet>,
        owner: &WorkspaceOwner,
    ) -> Result<ReconcileOutcome, CasApplyError> {
        let manifest = Manifest::load_sync(ws_dir).map_err(CasApplyError::Io)?;
        if manifest.version != meta.base_version {
            return Err(CasApplyError::VersionMismatch {
                current: manifest.version,
            });
        }
        if !meta.deletes.is_empty() {
            return Err(CasApplyError::InvalidBody(
                "CAS Reconcile 的 meta.deletes 必须为空（目标树完整集合由 meta.upserts 表达）".to_string(),
            ));
        }

        // 前置全量输入安全校验（动磁盘之前一次性拦住非法路径/权限/越界软链/重复路径）
        let mut target_paths = HashSet::with_capacity(meta.upserts.len());
        for u in &meta.upserts {
            let path = upsert_path(u);
            validate_entry_path(path).map_err(|_| CasApplyError::PathEscape {
                path: path.to_string(),
            })?;
            if exclude.is_match(path) {
                return Err(CasApplyError::ExcludedPath {
                    path: path.to_string(),
                });
            }
            if !target_paths.insert(path) {
                return Err(CasApplyError::InvalidBody(format!(
                    "CAS Reconcile 目标树包含重复路径: {path}"
                )));
            }
            match u {
                ChangesetMetaUpsertsItem::File { mode, sha256, .. } => {
                    if !is_safe_mode(*mode) {
                        return Err(CasApplyError::UnsafeMode {
                            path: path.to_string(),
                            mode: *mode,
                        });
                    }
                    if !is_valid_lowercase_sha256(sha256.as_str()) {
                        return Err(CasApplyError::InvalidBody(format!(
                            "{path} 的 sha256 格式不合法: {}",
                            sha256.as_str()
                        )));
                    }
                }
                ChangesetMetaUpsertsItem::Symlink { link_target, .. } => {
                    if !is_symlink_target_within_workspace(path, link_target) {
                        return Err(CasApplyError::PathEscape {
                            path: path.to_string(),
                        });
                    }
                }
            }
        }
        // 防御目标树内部出现「`a` 是文件且 `a/b` 也是文件」的自相矛盾路径树
        for path in &target_paths {
            let mut anc = Path::new(path).parent();
            while let Some(p) = anc {
                if p.as_os_str().is_empty() {
                    break;
                }
                if let Some(p_str) = p.to_str()
                    && target_paths.contains(p_str)
                {
                    return Err(CasApplyError::InvalidBody(format!(
                        "目标树路径冲突：'{p_str}' 既是文件/软链又是 '{path}' 的父目录"
                    )));
                }
                anc = p.parent();
            }
        }

        let src_dir = ws_dir.join("src");
        owner
            .create_dir_all_owned(&src_dir)
            .map_err(|e| CasApplyError::Io(e.into()))?;

        // 结合 stat-cache.v1 实扫当前 src/ 盘面：既避免构建后未变文件重算哈希，又抓出构建期残留脏文件
        let disk_manifest = Manifest::rebuild_from_disk_with_options(
            &src_dir,
            Some(ws_dir),
            exclude,
            dir_prune,
            manifest.version,
            Some(owner),
        )
        .map_err(CasApplyError::Io)?;

        let staging = ws_dir.join(".cas-staging");
        clear_or_rotate_scratch(&staging).map_err(CasApplyError::Scratch)?;
        owner
            .create_dir_all_owned(&staging)
            .map_err(|e| CasApplyError::Io(e.into()))?;

        let mut deletes: Vec<String> = disk_manifest
            .entries
            .keys()
            .filter(|p| !target_paths.contains(p.as_str()))
            .cloned()
            .collect();
        deletes.sort();

        let mut missing_blobs = BTreeSet::new();
        let mut verified_stage_by_sha: HashMap<String, PathBuf> = HashMap::new();
        let mut known_bad_or_missing_sha: HashSet<String> = HashSet::new();
        let mut added = Vec::new();
        let mut modified = Vec::new();
        let mut actions = Vec::with_capacity(meta.upserts.len());

        for (idx, want) in meta.upserts.iter().enumerate() {
            match want {
                ChangesetMetaUpsertsItem::File {
                    path,
                    sha256,
                    size,
                    mode,
                    mtime_ms,
                } => {
                    let sha_str = sha256.as_str();
                    let target_mode = *mode as u32;
                    let disk_entry = disk_manifest.entries.get(path.as_str());

                    if let Some(Entry::File {
                        size: cur_size,
                        mode: cur_mode,
                        sha256: Some(cur_sha),
                        ..
                    }) = disk_entry
                        && *cur_size == *size
                        && cur_sha == sha_str
                    {
                        let local_path = src_dir.join(sanitize_relative(path));
                        self.warm_from_verified_local_file(sha_str, *size, &local_path);
                        let mode_changed = *cur_mode != target_mode;
                        if mode_changed {
                            modified.push(path.to_string());
                        }
                        actions.push(PlannedTargetAction::ReuseInPlace {
                            path: path.to_string(),
                            mtime_ms: *mtime_ms,
                            size: *size,
                            mode: target_mode,
                            sha256: sha_str.to_string(),
                            mode_changed,
                        });
                        continue;
                    }

                    if disk_entry.is_some() {
                        modified.push(path.to_string());
                    } else {
                        added.push(path.to_string());
                    }

                    if known_bad_or_missing_sha.contains(sha_str) {
                        missing_blobs.insert(sha_str.to_string());
                        continue;
                    }

                    let staged_file = staging.join(format!("obj-{idx}"));
                    if let Some(first_verified_path) = verified_stage_by_sha.get(sha_str) {
                        // 同一批次内多路径共用同一 sha256：若当前尚无缺失，从已校验通过的首份文件复制出独立 inode
                        if missing_blobs.is_empty() {
                            std::fs::copy(first_verified_path, &staged_file)
                                .with_context(|| {
                                    format!(
                                        "复制同批次已校验文件失败: {} -> {}",
                                        first_verified_path.display(),
                                        staged_file.display()
                                    )
                                })
                                .map_err(CasApplyError::Io)?;
                        }
                        actions.push(PlannedTargetAction::StageFile {
                            path: path.to_string(),
                            staged_path: staged_file,
                            mtime_ms: *mtime_ms,
                            size: *size,
                            mode: target_mode,
                            sha256: sha_str.to_string(),
                        });
                        continue;
                    }

                    let cas_blob_path = self.blob_path(sha_str)?;
                    let cas_file = match std::fs::File::open(&cas_blob_path) {
                        Ok(f) => f,
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            known_bad_or_missing_sha.insert(sha_str.to_string());
                            missing_blobs.insert(sha_str.to_string());
                            continue;
                        }
                        Err(e) => {
                            // 无法读取的异常 CAS 文件同样隔离删除并请求客户端补传自愈
                            let _ = std::fs::remove_file(&cas_blob_path);
                            tracing::warn!(
                                sha256 = %sha_str,
                                path = %path.as_str(),
                                error = %e,
                                "[cas] 打开 CAS 对象失败，已 unlink 隔离并加入 missingBlobs 请求客户端补传自愈"
                            );
                            known_bad_or_missing_sha.insert(sha_str.to_string());
                            missing_blobs.insert(sha_str.to_string());
                            continue;
                        }
                    };

                    // 严禁 hardlink！创建全新独立 inode 文件并单次流式读取 CAS 对象边写边校验 SHA-256
                    match materialize_verified_copy(cas_file, &staged_file, sha_str, *size) {
                        Ok(()) => {
                            touch_file_mtime_now(&cas_blob_path);
                            verified_stage_by_sha.insert(sha_str.to_string(), staged_file.clone());
                            actions.push(PlannedTargetAction::StageFile {
                                path: path.to_string(),
                                staged_path: staged_file,
                                mtime_ms: *mtime_ms,
                                size: *size,
                                mode: target_mode,
                                sha256: sha_str.to_string(),
                            });
                        }
                        Err(actual_desc) => {
                            let _ = std::fs::remove_file(&staged_file);
                            // 🔴 毫秒级单文件损坏自愈：当场物理 unlink 坏 CAS 单文件，防止后续构建再次踩中
                            if let Err(rm_err) = std::fs::remove_file(&cas_blob_path)
                                && rm_err.kind() != std::io::ErrorKind::NotFound
                            {
                                tracing::warn!(
                                    sha256 = %sha_str,
                                    cas_path = %cas_blob_path.display(),
                                    error = %rm_err,
                                    "[cas] 尝试 unlink 损坏的 CAS 对象时遇到错误"
                                );
                            }
                            tracing::warn!(
                                sha256 = %sha_str,
                                detail = %actual_desc,
                                path = %path.as_str(),
                                "[cas] 检出全局 CAS 对象字节损坏，已物理 unlink 隔离该坏文件并加入 missingBlobs 请求客户端补传自愈"
                            );
                            known_bad_or_missing_sha.insert(sha_str.to_string());
                            missing_blobs.insert(sha_str.to_string());
                        }
                    }
                }
                ChangesetMetaUpsertsItem::Symlink { path, link_target } => {
                    let unchanged = matches!(
                        disk_manifest.entries.get(path.as_str()),
                        Some(Entry::Symlink { link_target: cur }) if cur == link_target.as_str()
                    );
                    if !unchanged {
                        if disk_manifest.entries.contains_key(path.as_str()) {
                            modified.push(path.to_string());
                        } else {
                            added.push(path.to_string());
                        }
                    }
                    actions.push(PlannedTargetAction::Symlink {
                        path: path.to_string(),
                        link_target: link_target.to_string(),
                        unchanged,
                    });
                }
            }
        }

        // 若存在任何缺失或刚隔离的损坏对象：不碰 src/、不推进版本，直接退回缺失列表
        if !missing_blobs.is_empty() {
            let _ = clear_or_rotate_scratch(&staging);
            return Ok(ReconcileOutcome::MissingBlobs {
                current_version: manifest.version,
                missing_blobs: missing_blobs.into_iter().collect(),
            });
        }

        let applied_files = added.len() as u64 + modified.len() as u64 + deletes.len() as u64;
        // 真零变更短路：已初始化过的工作区无任何增/改/删/权限/软链差异 -> 不推进 manifest.version
        if manifest.version > 0 && applied_files == 0 {
            let _ = clear_or_rotate_scratch(&staging);
            return Ok(ReconcileOutcome::Applied {
                manifest_version: manifest.version,
                applied_files: 0,
                added,
                modified,
                deletes,
            });
        }

        owner.chown_tree(&staging).map_err(CasApplyError::Io)?;

        // ① 先删除所有不在目标树中的旧文件/构建脏文件，并向上清理空目录（消除文件<->目录翻转冲突）
        for del_path in &deletes {
            let target = src_dir.join(sanitize_relative(del_path));
            remove_existing_entry(&target, del_path)?;
        }
        prune_empty_dirs(&src_dir, deletes.iter().map(String::as_str));

        // ② 逐项原子落位独立 inode 文件、同步 mode/mtime、更新符号链接，并组装新 Manifest
        let mut new_entries = BTreeMap::new();
        for action in actions {
            match action {
                PlannedTargetAction::ReuseInPlace {
                    path,
                    mtime_ms,
                    size,
                    mode,
                    sha256,
                    mode_changed,
                } => {
                    let dst = src_dir.join(sanitize_relative(&path));
                    if mode_changed {
                        set_mode(&dst, mode).map_err(CasApplyError::Io)?;
                    }
                    // 保留当前磁盘真实 mtime（若刚从 disk_manifest 读到）以避免破坏 stat-cache.v1 命中
                    let effective_mtime = match disk_manifest.entries.get(&path) {
                        Some(Entry::File { mtime_ms: disk_m, .. }) => *disk_m,
                        _ => mtime_ms as i64,
                    };
                    new_entries.insert(
                        path,
                        Entry::File {
                            mtime_ms: effective_mtime,
                            size,
                            mode,
                            sha256: Some(sha256),
                        },
                    );
                }
                PlannedTargetAction::StageFile {
                    path,
                    staged_path,
                    mtime_ms,
                    size,
                    mode,
                    sha256,
                } => {
                    let dst = src_dir.join(sanitize_relative(&path));
                    // 若目标位置原先是一个残空子目录或旧软链，先安全移除再 rename
                    if let Ok(ft) = std::fs::symlink_metadata(&dst).map(|m| m.file_type())
                        && ft.is_dir()
                    {
                        std::fs::remove_dir_all(&dst)
                            .with_context(|| format!("清理被普通文件替换的旧目录失败: {path}"))
                            .map_err(CasApplyError::Io)?;
                    }
                    if let Some(parent) = dst.parent() {
                        owner
                            .create_dir_all_owned(parent)
                            .map_err(|e| CasApplyError::Io(e.into()))?;
                    }
                    std::fs::rename(&staged_path, &dst)
                        .with_context(|| {
                            format!(
                                "CAS 物化 rename {} -> {} 失败",
                                staged_path.display(),
                                dst.display()
                            )
                        })
                        .map_err(CasApplyError::Io)?;
                    set_mtime(&dst, mtime_ms).map_err(CasApplyError::Io)?;
                    set_mode(&dst, mode).map_err(CasApplyError::Io)?;
                    new_entries.insert(
                        path,
                        Entry::File {
                            mtime_ms: mtime_ms as i64,
                            size,
                            mode,
                            sha256: Some(sha256),
                        },
                    );
                }
                PlannedTargetAction::Symlink {
                    path,
                    link_target,
                    unchanged,
                } => {
                    if !unchanged {
                        let dst = src_dir.join(sanitize_relative(&path));
                        remove_existing_any(&dst, &path)?;
                        if let Some(parent) = dst.parent() {
                            owner
                                .create_dir_all_owned(parent)
                                .map_err(|e| CasApplyError::Io(e.into()))?;
                        }
                        #[cfg(unix)]
                        {
                            std::os::unix::fs::symlink(&link_target, &dst)
                                .with_context(|| {
                                    format!(
                                        "创建符号链接失败: {} -> {link_target}",
                                        dst.display()
                                    )
                                })
                                .map_err(CasApplyError::Io)?;
                            let _ = owner.chown_path(&dst);
                        }
                    }
                    new_entries.insert(path, Entry::Symlink { link_target });
                }
            }
        }

        let new_manifest = Manifest {
            version: manifest.version + 1,
            entries: new_entries,
        };
        new_manifest
            .store_sync(ws_dir, owner)
            .map_err(CasApplyError::Io)?;

        if let Err(err) = clear_or_rotate_scratch(&staging) {
            tracing::warn!(
                path = %staging.display(),
                error = %err,
                "CAS Reconcile 已成功提交，但清理 .cas-staging 失败（不影响本次物化结果）"
            );
        }

        Ok(ReconcileOutcome::Applied {
            manifest_version: new_manifest.version,
            applied_files,
            added,
            modified,
            deletes,
        })
    }
}

/// 单次流式读取 CAS 对象、计算 `Sha256` 并写入独立 inode 暂存文件；返回 `Err(诊断描述)` 表示检出损坏。
fn materialize_verified_copy(
    mut cas_file: std::fs::File,
    staged_path: &Path,
    expected_sha256: &str,
    expected_size: u64,
) -> Result<(), String> {
    let mut out = std::fs::File::create(staged_path)
        .map_err(|e| format!("创建暂存文件失败: {e}"))?;
    let mut hasher = Sha256::new();
    let mut copied = 0u64;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = cas_file
            .read(&mut buf)
            .map_err(|e| format!("读取 CAS 对象 IO 失败: {e}"))?;
        if n == 0 {
            break;
        }
        copied = copied.saturating_add(n as u64);
        hasher.update(&buf[..n]);
        out.write_all(&buf[..n])
            .map_err(|e| format!("写入暂存文件失败: {e}"))?;
    }
    drop(out);

    let actual_sha = hex_encode(hasher.finalize());
    if copied != expected_size || actual_sha != expected_sha256 {
        return Err(format!(
            "expected=({expected_sha256}, {expected_size}B), actual=({actual_sha}, {copied}B)"
        ));
    }
    Ok(())
}

fn hash_and_count_stream(
    reader: &mut impl Read,
    max_bytes: u64,
) -> Result<(String, u64), CasApplyError> {
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf).map_err(|e| CasApplyError::Io(e.into()))?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > max_bytes {
            return Err(CasApplyError::TooLarge { limit: max_bytes });
        }
        hasher.update(&buf[..n]);
    }
    Ok((hex_encode(hasher.finalize()), total))
}

fn touch_file_mtime_now(path: &Path) {
    let now = filetime::FileTime::now();
    let _ = filetime::set_file_mtime(path, now);
}

fn upsert_path(u: &ChangesetMetaUpsertsItem) -> &str {
    match u {
        ChangesetMetaUpsertsItem::File { path, .. } => path,
        ChangesetMetaUpsertsItem::Symlink { path, .. } => path,
    }
}

fn remove_existing_entry(target: &Path, rel_display: &str) -> Result<(), CasApplyError> {
    match std::fs::remove_file(target) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => remove_existing_any(target, rel_display),
    }
}

fn remove_existing_any(target: &Path, rel_display: &str) -> Result<(), CasApplyError> {
    let meta = match std::fs::symlink_metadata(target) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(CasApplyError::Io(anyhow::anyhow!(
                "读取待删除路径 {rel_display} 元数据失败: {e}"
            )));
        }
    };
    if meta.file_type().is_dir() {
        std::fs::remove_dir_all(target)
            .with_context(|| format!("删除目录 {rel_display} 失败"))
            .map_err(CasApplyError::Io)
    } else {
        std::fs::remove_file(target)
            .with_context(|| format!("删除文件 {rel_display} 失败"))
            .map_err(CasApplyError::Io)
    }
}

fn prune_empty_dirs<'a>(src: &Path, deleted_paths: impl Iterator<Item = &'a str>) {
    for path in deleted_paths {
        let mut dir = match Path::new(path).parent() {
            Some(p) if !p.as_os_str().is_empty() => src.join(p),
            _ => continue,
        };
        loop {
            if dir == src || !dir.starts_with(src) {
                break;
            }
            match std::fs::remove_dir(&dir) {
                Ok(()) => match dir.parent() {
                    Some(parent) => dir = parent.to_path_buf(),
                    None => break,
                },
                Err(_) => break,
            }
        }
    }
}

fn hex_encode(bytes: impl AsRef<[u8]>) -> String {
    let bytes = bytes.as_ref();
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha256_of(bytes: &[u8]) -> String {
        hex_encode(Sha256::digest(bytes))
    }

    fn build_zstd_tar_payload(blobs: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tar_buf = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_buf);
            for (sha, data) in blobs {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder.append_data(&mut header, *sha, *data).unwrap();
            }
            builder.finish().unwrap();
        }
        zstd::stream::encode_all(tar_buf.as_slice(), 1).unwrap()
    }

    fn make_reconcile_meta(base_version: u64, files: &[(&str, &str, u64, i64)]) -> ChangesetMeta {
        let upserts: Vec<serde_json::Value> = files
            .iter()
            .map(|(path, sha, size, mode)| {
                serde_json::json!({
                    "kind": "file",
                    "path": path,
                    "sha256": sha,
                    "size": size,
                    "mode": mode,
                    "mtimeMs": 1_700_000_000_000u64,
                })
            })
            .collect();
        serde_json::from_value(serde_json::json!({
            "baseVersion": base_version,
            "upserts": upserts,
            "deletes": []
        }))
        .unwrap()
    }

    #[test]
    fn cas_materializes_independent_inode_and_never_pollutes_cas_when_build_mutates_src() {
        let root = std::env::temp_dir().join(format!(
            "forge-cas-inode-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let store = CasStore::new(&root);
        let content = b"public class Main { /* authentic */ }\n";
        let sha = sha256_of(content);

        let payload = build_zstd_tar_payload(&[(&sha, content)]);
        store
            .ingest_blobs_tar_blocking(
                &[CasBlobItem {
                    sha256: sha.clone(),
                    size: content.len() as u64,
                }],
                CasWireEncoding::Zstd,
                payload.as_slice(),
                10 * 1024 * 1024,
            )
            .unwrap();

        let cas_path = store.blob_path(&sha).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&cas_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o444, "入库后的 CAS 对象权限必须是 0444 只读");
        }

        let ws_dir = root.join("ws/prj_1/demo/tag1");
        std::fs::create_dir_all(ws_dir.join("src")).unwrap();
        let exclude = crate::sync::build_exclude_set(&[]).unwrap();
        let owner = WorkspaceOwner::default();
        let meta = make_reconcile_meta(0, &[("app/Main.java", &sha, content.len() as u64, 0o644)]);

        let outcome = store
            .reconcile_blocking(&ws_dir, &meta, &exclude, None, &owner)
            .unwrap();
        match outcome {
            ReconcileOutcome::Applied {
                manifest_version,
                applied_files,
                ..
            } => {
                assert_eq!(manifest_version, 1);
                assert_eq!(applied_files, 1);
            }
            other => panic!("预期物化成功，实际: {other:?}"),
        }

        let materialized = ws_dir.join("src/app/Main.java");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let cas_meta = std::fs::metadata(&cas_path).unwrap();
            let src_meta = std::fs::metadata(&materialized).unwrap();
            assert_ne!(
                cas_meta.ino(),
                src_meta.ino(),
                "🔴 严禁硬链接：物化后的源文件必须拥有独立 inode"
            );
            assert_eq!(cas_meta.nlink(), 1, "全局 CAS 对象链接计数必须保持为 1");
        }

        // 模拟构建期间脚本原地修改 src/app/Main.java + 生成未跟踪脏文件 build.tmp
        std::fs::write(&materialized, b"MUTATED_DURING_BUILD").unwrap();
        std::fs::write(ws_dir.join("src/build.tmp"), b"dirty").unwrap();
        // 验证全局 CAS 字节丝毫未受污染
        assert_eq!(std::fs::read(&cas_path).unwrap(), content);

        // 下一轮 Reconcile：0 上传即可直接从完好的全局 CAS 恢复 Main.java 并自动清理脏文件 build.tmp！
        let meta_v1 =
            make_reconcile_meta(1, &[("app/Main.java", &sha, content.len() as u64, 0o644)]);
        let outcome2 = store
            .reconcile_blocking(&ws_dir, &meta_v1, &exclude, None, &owner)
            .unwrap();
        match outcome2 {
            ReconcileOutcome::Applied {
                manifest_version,
                applied_files,
                deletes,
                ..
            } => {
                assert_eq!(manifest_version, 2);
                assert_eq!(applied_files, 2); // 1 modified + 1 dirty deleted
                assert_eq!(deletes, vec!["build.tmp".to_string()]);
            }
            other => panic!("预期收敛成功，实际: {other:?}"),
        }
        assert_eq!(std::fs::read(&materialized).unwrap(), content);
        assert!(!ws_dir.join("src/build.tmp").exists());

        // 第三轮紧接执行完全相同的 Reconcile -> 真零变更短路（applied_files == 0，不推进 version）
        let meta_v2 =
            make_reconcile_meta(2, &[("app/Main.java", &sha, content.len() as u64, 0o644)]);
        let outcome3 = store
            .reconcile_blocking(&ws_dir, &meta_v2, &exclude, None, &owner)
            .unwrap();
        match outcome3 {
            ReconcileOutcome::Applied {
                manifest_version,
                applied_files,
                ..
            } => {
                assert_eq!(manifest_version, 2, "真零变更不得自增 manifest_version");
                assert_eq!(applied_files, 0);
            }
            other => panic!("预期真零变更，实际: {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cas_detects_single_byte_corruption_unlinks_bad_blob_and_self_heals_on_reupload() {
        let root = std::env::temp_dir().join(format!(
            "forge-cas-selfheal-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let store = CasStore::new(&root);
        let good_bytes = b"critical-source-content-v1\n";
        let sha = sha256_of(good_bytes);
        let payload = build_zstd_tar_payload(&[(&sha, good_bytes)]);
        store
            .ingest_blobs_tar_blocking(
                &[CasBlobItem {
                    sha256: sha.clone(),
                    size: good_bytes.len() as u64,
                }],
                CasWireEncoding::Zstd,
                payload.as_slice(),
                10 * 1024 * 1024,
            )
            .unwrap();

        // 人为翻转 CAS 对象单字节，模拟磁盘静默位翻转（大小不变、字节已坏）
        let cas_path = store.blob_path(&sha).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&cas_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let mut corrupted = good_bytes.to_vec();
        corrupted[0] ^= 0xff;
        std::fs::write(&cas_path, &corrupted).unwrap();

        let ws_dir = root.join("ws/prj_1/demo/slot2");
        std::fs::create_dir_all(ws_dir.join("src")).unwrap();
        let exclude = crate::sync::build_exclude_set(&[]).unwrap();
        let owner = WorkspaceOwner::default();
        let meta = make_reconcile_meta(0, &[("lib.rs", &sha, good_bytes.len() as u64, 0o644)]);

        // Reconcile 必须在流式校验时当场抓出损坏、物理 unlink 坏文件，并返回 missing_blobs=[sha]
        let first = store
            .reconcile_blocking(&ws_dir, &meta, &exclude, None, &owner)
            .unwrap();
        match first {
            ReconcileOutcome::MissingBlobs {
                current_version,
                missing_blobs,
            } => {
                assert_eq!(current_version, 0);
                assert_eq!(missing_blobs, vec![sha.clone()]);
            }
            other => panic!("损坏对象必须触发 MissingBlobs 自愈退回，实际: {other:?}"),
        }
        assert!(
            !cas_path.exists(),
            "🔴 检出损坏的 CAS 单文件必须已被立即物理 unlink 删除"
        );
        assert!(
            !ws_dir.join("src/lib.rs").exists(),
            "损坏字节绝不得落入工作区 src/"
        );

        // 客户端收到 missingBlobs 后同轮补传好文件 -> 再次 Reconcile 毫秒级自愈成功！
        store
            .ingest_blobs_tar_blocking(
                &[CasBlobItem {
                    sha256: sha.clone(),
                    size: good_bytes.len() as u64,
                }],
                CasWireEncoding::Zstd,
                payload.as_slice(),
                10 * 1024 * 1024,
            )
            .unwrap();
        let healed = store
            .reconcile_blocking(&ws_dir, &meta, &exclude, None, &owner)
            .unwrap();
        match healed {
            ReconcileOutcome::Applied {
                manifest_version,
                applied_files,
                ..
            } => {
                assert_eq!(manifest_version, 1);
                assert_eq!(applied_files, 1);
            }
            other => panic!("补传后自愈物化应当成功，实际: {other:?}"),
        }
        assert_eq!(std::fs::read(ws_dir.join("src/lib.rs")).unwrap(), good_bytes);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cas_bulk_ingest_600_small_blobs_caches_shards_and_verifies_sha256_roundtrip() {
        let root = std::env::temp_dir().join(format!(
            "forge-cas-bulk-600-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let store = CasStore::new(&root);
        let blob_count = 600usize;
        let mut expected_data: Vec<(String, Vec<u8>)> = Vec::with_capacity(blob_count);
        for idx in 0..blob_count {
            let content = format!(
                "// small-cas-blob-{idx:04}\npub const VALUE_{idx}: usize = {};\n",
                idx * 37 + 13
            )
            .into_bytes();
            let sha = sha256_of(&content);
            expected_data.push((sha, content));
        }

        let expected_total_bytes: u64 = expected_data.iter().map(|(_, b)| b.len() as u64).sum();
        let blob_refs: Vec<(&str, &[u8])> = expected_data
            .iter()
            .map(|(sha, data)| (sha.as_str(), data.as_slice()))
            .collect();
        let wire_items: Vec<CasBlobItem> = expected_data
            .iter()
            .map(|(sha, data)| CasBlobItem {
                sha256: sha.clone(),
                size: data.len() as u64,
            })
            .collect();
        let payload = build_zstd_tar_payload(&blob_refs);

        let ingested_bytes = store
            .ingest_blobs_tar_blocking(
                &wire_items,
                CasWireEncoding::Zstd,
                payload.as_slice(),
                64 * 1024 * 1024,
            )
            .expect("600 个小文件批量入库应当成功");
        assert_eq!(ingested_bytes, expected_total_bytes);

        let mut distinct_shards = HashSet::new();
        for (sha, orig) in &expected_data {
            distinct_shards.insert([sha.as_bytes()[0], sha.as_bytes()[1]]);
            let cas_path = store.blob_path(sha).unwrap();
            assert!(cas_path.is_file(), "CAS 对象未落盘: {}", cas_path.display());
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&cas_path).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o444, "批量入库对象必须保持 0444 只读");
            }
            let disk_bytes = std::fs::read(&cas_path).unwrap();
            assert_eq!(&disk_bytes, orig);
            assert_eq!(sha256_of(&disk_bytes), *sha);
        }
        // 600 个 SHA-256 必然发生同分片碰撞（> 256），证明 ensured_shards 缓存路径真实命中
        assert!(
            distinct_shards.len() < blob_count && distinct_shards.len() > 100,
            "分片桶分布异常: distinct={}",
            distinct_shards.len()
        );
        // cas/tmp 下不得残留任何未 rename 的临时文件
        let leftover_tmps: Vec<_> = std::fs::read_dir(store.tmp_root())
            .unwrap()
            .flatten()
            .collect();
        assert!(
            leftover_tmps.is_empty(),
            "批量入库完成后 cas/tmp 必须零残留: {leftover_tmps:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cas_reconcile_self_heals_powerloss_zero_byte_and_truncated_blobs_while_keeping_good_blob() {
        let root = std::env::temp_dir().join(format!(
            "forge-cas-powerloss-selfheal-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let store = CasStore::new(&root);
        let ok_bytes = b"intact-healthy-blob-content-001\n";
        let zero_bytes = b"powerloss-unflushed-zero-length-target-002\n";
        let trunc_bytes = b"powerloss-partially-flushed-truncated-target-003-padding-bytes\n";

        let ok_sha = sha256_of(ok_bytes);
        let zero_sha = sha256_of(zero_bytes);
        let trunc_sha = sha256_of(trunc_bytes);

        let init_payload = build_zstd_tar_payload(&[
            (&ok_sha, ok_bytes),
            (&zero_sha, zero_bytes),
            (&trunc_sha, trunc_bytes),
        ]);
        store
            .ingest_blobs_tar_blocking(
                &[
                    CasBlobItem {
                        sha256: ok_sha.clone(),
                        size: ok_bytes.len() as u64,
                    },
                    CasBlobItem {
                        sha256: zero_sha.clone(),
                        size: zero_bytes.len() as u64,
                    },
                    CasBlobItem {
                        sha256: trunc_sha.clone(),
                        size: trunc_bytes.len() as u64,
                    },
                ],
                CasWireEncoding::Zstd,
                init_payload.as_slice(),
                10 * 1024 * 1024,
            )
            .unwrap();

        let ok_cas_path = store.blob_path(&ok_sha).unwrap();
        let zero_cas_path = store.blob_path(&zero_sha).unwrap();
        let trunc_cas_path = store.blob_path(&trunc_sha).unwrap();

        // 模拟无逐文件 fsync 下极端掉电产生的两类典型坏文件：
        // 1) 元数据已 rename 但数据块未落盘的 0 字节空文件；
        // 2) 仅刷出前一半字节的截断残缺文件；
        // 同时保留 ok_cas_path 完好作为正对照。
        for bad_path in [&zero_cas_path, &trunc_cas_path] {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(bad_path, std::fs::Permissions::from_mode(0o644)).unwrap();
            }
        }
        std::fs::write(&zero_cas_path, b"").unwrap();
        std::fs::write(&trunc_cas_path, &trunc_bytes[..trunc_bytes.len() / 2]).unwrap();
        assert_eq!(std::fs::metadata(&zero_cas_path).unwrap().len(), 0);
        assert_eq!(
            std::fs::metadata(&trunc_cas_path).unwrap().len(),
            (trunc_bytes.len() / 2) as u64
        );

        let ws_dir = root.join("ws/prj_1/demo/slot_powerloss");
        std::fs::create_dir_all(ws_dir.join("src")).unwrap();
        let exclude = crate::sync::build_exclude_set(&[]).unwrap();
        let owner = WorkspaceOwner::default();
        let meta = make_reconcile_meta(
            0,
            &[
                ("src_ok.rs", &ok_sha, ok_bytes.len() as u64, 0o644),
                ("src_zero.rs", &zero_sha, zero_bytes.len() as u64, 0o644),
                ("src_trunc.rs", &trunc_sha, trunc_bytes.len() as u64, 0o644),
            ],
        );

        // 第一轮 Reconcile：精确检出 0 字节与截断坏文件、物理 unlink 隔离，并仅退回这两项 missingBlobs（完好对象不误删）
        let first = store
            .reconcile_blocking(&ws_dir, &meta, &exclude, None, &owner)
            .unwrap();
        let mut expected_missing = vec![zero_sha.clone(), trunc_sha.clone()];
        expected_missing.sort();
        match first {
            ReconcileOutcome::MissingBlobs {
                current_version,
                missing_blobs,
            } => {
                assert_eq!(current_version, 0);
                assert_eq!(
                    missing_blobs, expected_missing,
                    "应精确要求补传 0 字节与截断文件，且不误报完好文件"
                );
            }
            other => panic!("掉电坏文件必须触发 MissingBlobs 自愈退回，实际: {other:?}"),
        }
        assert!(!zero_cas_path.exists(), "0 字节坏 CAS 文件必须已被物理 unlink");
        assert!(!trunc_cas_path.exists(), "截断坏 CAS 文件必须已被物理 unlink");
        assert!(ok_cas_path.is_file(), "完好的 CAS 对象正对照必须保留在池中");
        assert!(
            !ws_dir.join("src/src_ok.rs").exists()
                && !ws_dir.join("src/src_zero.rs").exists()
                && !ws_dir.join("src/src_trunc.rs").exists(),
            "存在缺失/损坏对象时工作区 src/ 必须保持原子零半成品写入"
        );

        // 第二轮：客户端仅补传缺失的 2 个对象，再次 Reconcile 完成全量自愈物化
        let heal_payload =
            build_zstd_tar_payload(&[(&zero_sha, zero_bytes), (&trunc_sha, trunc_bytes)]);
        store
            .ingest_blobs_tar_blocking(
                &[
                    CasBlobItem {
                        sha256: zero_sha.clone(),
                        size: zero_bytes.len() as u64,
                    },
                    CasBlobItem {
                        sha256: trunc_sha.clone(),
                        size: trunc_bytes.len() as u64,
                    },
                ],
                CasWireEncoding::Zstd,
                heal_payload.as_slice(),
                10 * 1024 * 1024,
            )
            .unwrap();

        let second = store
            .reconcile_blocking(&ws_dir, &meta, &exclude, None, &owner)
            .unwrap();
        match second {
            ReconcileOutcome::Applied {
                manifest_version,
                applied_files,
                ..
            } => {
                assert_eq!(manifest_version, 1);
                assert_eq!(applied_files, 3);
            }
            other => panic!("补传后 Reconcile 自愈应当成功，实际: {other:?}"),
        }
        assert_eq!(std::fs::read(ws_dir.join("src/src_ok.rs")).unwrap(), ok_bytes);
        assert_eq!(std::fs::read(ws_dir.join("src/src_zero.rs")).unwrap(), zero_bytes);
        assert_eq!(std::fs::read(ws_dir.join("src/src_trunc.rs")).unwrap(), trunc_bytes);

        let _ = std::fs::remove_dir_all(&root);
    }
}
