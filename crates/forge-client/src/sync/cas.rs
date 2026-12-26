//! Client 单轨单文件 `SHA-256` CAS 同步构造器（docs/design/47 §5.4）。
//!
//! 职责：
//!   1. 将 `LocalManifest` 完整目标树组装为 `CasChangesetOp::Reconcile` 请求（兼容 HTTP 0 字节 `files` 段
//!      与 Iroh `[u32 BE meta_len][meta JSON]` 流前缀）；
//!   2. 将 Runner 返回的 `missingBlobs` 按**未压缩原始字节累计 `<= 64 MiB`** 切分批次；
//!   3. 每批在 `SyncSpool` 上流式打包 `tar + zstd`，并在每个源文件读取前后执行 `ensure_source_stable`
//!      （`SourceSnapshot` dev/ino/size/mtime/ctime）与流式 `Sha256` 二次核验，一旦发现并发写盘立即抛出
//!      强类型 `SourceChanged` 触发重扫，绝不将不一致字节上传进全局 CAS。

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;

use anyhow::{Context, Result};
use forge_proto::cas_sync::{CasBlobItem, CasChangesetOp, CasWireEncoding, ChangesetMetaWire};
use forge_proto::generated::changeset_meta::{ChangesetMeta, ChangesetMetaUpsertsItem};
use sha2::{Digest, Sha256};

use super::SyncSpool;
use super::manifest::{
    LocalEntry, LocalManifest, ensure_external_links_stable, ensure_source_stable, source_changed,
};

/// 单批 `UploadBlobs` 未压缩原始字节上限：`64 MiB`（单个超大文件 `> 64 MiB` 时独占一批）。
pub const MAX_CAS_UPLOAD_BATCH_RAW_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct PlannedCasBlob {
    pub sha256: String,
    pub size: u64,
    pub logical_path: String,
}

pub struct CasReconcilePacket {
    pub meta_wire: ChangesetMetaWire,
    /// Iroh 数据面使用的 `[u32 BE meta_len][meta JSON]` 内存字节（payload 为 0 字节）。
    pub iroh_body_bytes: Vec<u8>,
}

pub struct CasUploadBatchBuild {
    pub meta_wire: ChangesetMetaWire,
    /// HTTP multipart `"files"` 段使用的压缩后 zstd-tar 或未压缩 tar 临时文件。
    pub payload_spool: SyncSpool,
    pub payload_len: u64,
    /// Iroh `SyncChangeset` 使用的 `[u32 BE meta_len][meta JSON][tar/zstd-tar]` 复合临时文件。
    pub iroh_body_spool: SyncSpool,
    pub iroh_body_len: u64,
}

/// CAS `UploadBlobs` 批次流编码策略（默认 `Zstd` level 1；可由 FPP v2 `sync.plan` 覆盖为 `1..=3` 或 `Identity` 纯 tar 流）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CasUploadEncoding {
    pub wire: CasWireEncoding,
    pub zstd_level: i32,
}

impl Default for CasUploadEncoding {
    fn default() -> Self {
        Self {
            wire: CasWireEncoding::Zstd,
            zstd_level: 1,
        }
    }
}

/// 组装 `CasChangesetOp::Reconcile` 请求包。
pub fn build_reconcile_packet(base_version: u64, local: &LocalManifest) -> Result<CasReconcilePacket> {
    let mut upserts = Vec::with_capacity(local.entries.len());
    for (path, entry) in &local.entries {
        match entry {
            LocalEntry::File {
                mtime_ms,
                size,
                mode,
                content_hash,
            } => {
                let Some(sha256) = content_hash.as_deref() else {
                    return Err(source_changed(format!(
                        "本地文件 `{path}` 缺少扫描期 SHA-256，需要重新扫描"
                    )));
                };
                upserts.push(ChangesetMetaUpsertsItem::File {
                    path: path
                        .parse()
                        .with_context(|| format!("目标树文件路径不合法: {path}"))?,
                    mtime_ms: *mtime_ms,
                    size: *size,
                    mode: *mode,
                    sha256: sha256
                        .parse()
                        .with_context(|| format!("目标树文件 sha256 不合法 ({path}): {sha256}"))?,
                });
            }
            LocalEntry::Symlink { link_target } => {
                upserts.push(ChangesetMetaUpsertsItem::Symlink {
                    path: path
                        .parse()
                        .with_context(|| format!("目标树软链路径不合法: {path}"))?,
                    link_target: link_target
                        .parse()
                        .with_context(|| format!("目标树软链 target 不合法 ({path}): {link_target}"))?,
                });
            }
        }
    }

    let meta_wire = ChangesetMetaWire {
        base: ChangesetMeta {
            base_version,
            upserts,
            deletes: Vec::new(),
        },
        cas_op: Some(CasChangesetOp::Reconcile),
    };
    let meta_json = serde_json::to_vec(&meta_wire).context("序列化 CAS Reconcile meta 失败")?;
    let meta_len = u32::try_from(meta_json.len())
        .context("CAS Reconcile meta 超过 u32 长度前缀上限")?;
    let mut iroh_body_bytes = Vec::with_capacity(4 + meta_json.len());
    iroh_body_bytes.extend_from_slice(&meta_len.to_be_bytes());
    iroh_body_bytes.extend_from_slice(&meta_json);

    Ok(CasReconcilePacket {
        meta_wire,
        iroh_body_bytes,
    })
}

/// 将 `missing_blobs` 反查回本地源文件并按 `<= max_batch_raw_bytes`（默认 64 MiB）切分批次。
pub fn plan_upload_batches(
    missing_blobs: &[String],
    local: &LocalManifest,
    max_batch_raw_bytes: u64,
) -> Result<Vec<Vec<PlannedCasBlob>>> {
    let mut by_sha: HashMap<&str, (&str, u64)> = HashMap::new();
    for (path, entry) in &local.entries {
        if let LocalEntry::File {
            size,
            content_hash: Some(sha),
            ..
        } = entry
        {
            by_sha.entry(sha.as_str()).or_insert((path.as_str(), *size));
        }
    }

    let mut batches: Vec<Vec<PlannedCasBlob>> = Vec::new();
    let mut current_batch: Vec<PlannedCasBlob> = Vec::new();
    let mut current_bytes = 0u64;

    for sha in missing_blobs {
        let Some(&(logical_path, size)) = by_sha.get(sha.as_str()) else {
            anyhow::bail!("Runner 请求补传未知的 missingBlob sha256={sha}（不在当前 LocalManifest 中）");
        };
        if !current_batch.is_empty()
            && current_bytes.saturating_add(size) > max_batch_raw_bytes
        {
            batches.push(std::mem::take(&mut current_batch));
            current_bytes = 0;
        }
        current_bytes = current_bytes.saturating_add(size);
        current_batch.push(PlannedCasBlob {
            sha256: sha.clone(),
            size,
            logical_path: logical_path.to_string(),
        });
    }
    if !current_batch.is_empty() {
        batches.push(current_batch);
    }
    Ok(batches)
}

struct HashingReader<R> {
    inner: R,
    hasher: Sha256,
    read_bytes: u64,
}

impl<R: Read> HashingReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            read_bytes: 0,
        }
    }

    fn finish(self) -> (R, String, u64) {
        let sha: String = self
            .hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        (self.inner, sha, self.read_bytes)
    }
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.hasher.update(&buf[..n]);
            self.read_bytes = self.read_bytes.saturating_add(n as u64);
        }
        Ok(n)
    }
}

fn write_cas_batch_tar<W: Write>(
    writer: W,
    project_root: &Path,
    local: &LocalManifest,
    batch: &[PlannedCasBlob],
) -> Result<(W, Vec<CasBlobItem>)> {
    let mut wire_blobs = Vec::with_capacity(batch.len());
    let mut tar_builder = tar::Builder::new(writer);
    for item in batch {
        let full_path = local
            .source_paths
            .get(item.logical_path.as_str())
            .cloned()
            .unwrap_or_else(|| project_root.join(&item.logical_path));
        let file = File::open(&full_path).map_err(|err| {
            source_changed(format!(
                "打开待上传 CAS 源文件失败（可能已被并发删除）: logical={} source={} err={err}",
                item.logical_path,
                full_path.display()
            ))
        })?;
        let before = file
            .metadata()
            .with_context(|| format!("读取源文件元数据失败: {}", full_path.display()))?;
        ensure_source_stable(
            local,
            &item.logical_path,
            &full_path,
            &before,
            "CAS上传读取前",
        )?;

        let mut reader = HashingReader::new(file);
        let mut header = tar::Header::new_gnu();
        header.set_size(item.size);
        header.set_mode(0o444);
        header.set_cksum();

        let append_res = tar_builder.append_data(&mut header, &item.sha256, &mut reader);
        let (file, actual_sha, actual_read) = reader.finish();
        let after = file
            .metadata()
            .with_context(|| format!("读取源文件读后元数据失败: {}", full_path.display()))?;
        ensure_source_stable(
            local,
            &item.logical_path,
            &full_path,
            &after,
            "CAS上传读取后",
        )?;
        if let Err(err) = append_res {
            return Err(err).with_context(|| {
                format!("写入 CAS tar 条目失败: logical={}", item.logical_path)
            });
        }
        if actual_read != item.size || actual_sha != item.sha256 {
            return Err(source_changed(format!(
                "源文件在 CAS 打包期间内容发生变化: logical={} expected=({}, {}B) actual=({}, {}B)",
                item.logical_path, item.sha256, item.size, actual_sha, actual_read
            )));
        }

        wire_blobs.push(CasBlobItem {
            sha256: item.sha256.clone(),
            size: item.size,
        });
    }
    tar_builder.finish().context("收尾 CAS UploadBlobs tar 流失败")?;
    let writer = tar_builder
        .into_inner()
        .context("取出 CAS UploadBlobs 底层写入流失败")?;
    Ok((writer, wire_blobs))
}

/// 在 `SyncSpool` 上按默认编码（`Zstd` level 1）流式打包一批缺失 CAS 对象（同步阻塞 IO，由 `spawn_blocking` 调用）。
pub fn build_upload_batch_spool(
    project_root: &Path,
    local: &LocalManifest,
    base_version: u64,
    batch: &[PlannedCasBlob],
) -> Result<CasUploadBatchBuild> {
    build_upload_batch_spool_with_encoding(
        project_root,
        local,
        base_version,
        batch,
        CasUploadEncoding::default(),
    )
}

/// 在 `SyncSpool` 上按指定编码策略（`Zstd(1..=3)` 或 `Identity` 纯 tar 流）流式打包一批缺失 CAS 对象。
pub fn build_upload_batch_spool_with_encoding(
    project_root: &Path,
    local: &LocalManifest,
    base_version: u64,
    batch: &[PlannedCasBlob],
    encoding: CasUploadEncoding,
) -> Result<CasUploadBatchBuild> {
    ensure_external_links_stable(local, project_root, "CAS上传读取前")?;

    let (payload_spool, wire_blobs) = match encoding.wire {
        CasWireEncoding::Zstd => {
            let level = encoding.zstd_level.clamp(1, 3);
            let (spool, payload_file) = SyncSpool::create("cas-upload-zst")?;
            let zstd_enc = zstd::stream::write::Encoder::new(payload_file, level)
                .context("初始化 CAS UploadBlobs zstd 压缩流失败")?;
            let (zstd_enc, blobs) = write_cas_batch_tar(zstd_enc, project_root, local, batch)?;
            let payload_file = zstd_enc
                .finish()
                .context("收尾 CAS UploadBlobs zstd 流失败")?;
            payload_file
                .sync_all()
                .context("持久化 CAS UploadBlobs 临时文件失败")?;
            drop(payload_file);
            (spool, blobs)
        }
        CasWireEncoding::Identity => {
            let (spool, payload_file) = SyncSpool::create("cas-upload-tar")?;
            let (payload_file, blobs) =
                write_cas_batch_tar(payload_file, project_root, local, batch)?;
            payload_file
                .sync_all()
                .context("持久化 CAS UploadBlobs 未压缩 tar 临时文件失败")?;
            drop(payload_file);
            (spool, blobs)
        }
    };
    ensure_external_links_stable(local, project_root, "CAS上传读取后")?;

    let payload_len = payload_spool.len()?;
    let meta_wire = ChangesetMetaWire {
        base: ChangesetMeta {
            base_version,
            upserts: Vec::new(),
            deletes: Vec::new(),
        },
        cas_op: Some(CasChangesetOp::UploadBlobs {
            blobs: wire_blobs,
            encoding: encoding.wire,
        }),
    };
    let meta_json = serde_json::to_vec(&meta_wire).context("序列化 CAS UploadBlobs meta 失败")?;
    let meta_len = u32::try_from(meta_json.len())
        .context("CAS UploadBlobs meta 超过 u32 长度前缀上限")?;

    let (iroh_body_spool, mut iroh_out) = SyncSpool::create("cas-upload-body")?;
    iroh_out
        .write_all(&meta_len.to_be_bytes())
        .context("写入 Iroh CAS body 长度前缀失败")?;
    iroh_out
        .write_all(&meta_json)
        .context("写入 Iroh CAS body meta 失败")?;
    let mut payload_in = File::open(payload_spool.path()).with_context(|| {
        format!(
            "重开 CAS UploadBlobs payload 临时文件失败: {}",
            payload_spool.path().display()
        )
    })?;
    std::io::copy(&mut payload_in, &mut iroh_out).context("拼接 Iroh CAS body payload 失败")?;
    iroh_out
        .sync_all()
        .context("持久化 Iroh CAS body 临时文件失败")?;
    drop(iroh_out);
    let iroh_body_len = iroh_body_spool.len()?;

    Ok(CasUploadBatchBuild {
        meta_wire,
        payload_spool,
        payload_len,
        iroh_body_spool,
        iroh_body_len,
    })
}
