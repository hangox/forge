//! changeset 构造：`meta`（JSON，逐文件 sha256）+ `files`（单个 tar 流），二者必须严格
//! 按 `diff.upserts` 同一个顺序、**同一次遍历**产出（docs/runner/04「changeset 的传输
//! 形态」：runner 侧按 meta 顺序逐条从 tar 流里取内容配对）。这不是形式主义——顺序错位
//! （zip-pairing 类型的 bug）是这套协议里已经真实出现过的 bug 类型（forge-runner 早期
//! 实现踩过），meta 和 tar 各自独立构造、事后再"假设"顺序一致，正是这类 bug 的成因；
//! 这里的写法是单趟遍历 `diff.upserts`，同一次循环里既写 tar 条目也 push meta 条目，
//! 结构上不可能分叉。

use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;

use anyhow::{Context, Result};
use forge_proto::generated::changeset_meta::{ChangesetMeta, ChangesetMetaUpsertsItem};
use sha2::{Digest, Sha256};

use super::{SyncSpool, manifest::{LocalEntry, LocalManifest, ManifestDiff, ensure_source_stable}};

// ─── 测试专用 rendezvous（design/43 R05，cfg(feature = "test-hooks")）──────────
// 编译期门控：无 feature 时本段代码完全不编译，正式二进制不读任何配置/环境变量。
// 有 feature 时通过 `FORGE_TEST_RENDEZVOUS_DIR` 指定专用临时目录，进程写 `ready-{pid}-{seq}`
// 然后等 `release-{pid}-{seq}` 文件出现，有限超时明确 Err。CLI/daemon 各自独立命名（pid）。
// QA 启动真实进程后在外部 touch release 文件控制停点，不依赖 in-process 回调。

#[cfg(feature = "test-hooks")]
static RENDEZVOUS_COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// 测试专用 rendezvous 停点。仅 `test-hooks` feature 编译。
/// 返回 `Err` 时**不是** `SourceChanged`——调用方可区分"测试超时"和"源变化"。
#[cfg(feature = "test-hooks")]
fn rendezvous_point() -> Result<()> {
    use std::sync::atomic::Ordering;
    let seq = RENDEZVOUS_COUNTER.fetch_add(1, Ordering::SeqCst);
    let Ok(dir) = std::env::var("FORGE_TEST_RENDEZVOUS_DIR") else {
        return Ok(());
    };
    let dir = std::path::PathBuf::from(dir);
    let pid = std::process::id();
    let ready = dir.join(format!("ready-{pid}-{seq}"));
    let release = dir.join(format!("release-{pid}-{seq}"));
    std::fs::write(&ready, b"").map_err(|e| anyhow::anyhow!("rendezvous 写 ready 失败: {e}"))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while std::time::Instant::now() < deadline {
        if release.exists() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    anyhow::bail!("rendezvous 超时：ready-{pid}-{seq} 未收到 release-{pid}-{seq}（30s）")
}

/// 一边供 tar builder 读取、一边累积 SHA-256 的 reader。这样每个源文件只顺序读一遍：既不把
/// 文件内容塞进 `Vec`，也不会为计算 manifest 所需的 hash 再读第二遍。
struct HashingReader<R> {
    inner: R,
    hasher: Sha256,
}

impl<R: Read> HashingReader<R> {
    fn new(inner: R) -> Self {
        Self { inner, hasher: Sha256::new() }
    }

    fn finish(self) -> (R, String) {
        let hash = self.hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
        (self.inner, hash)
    }
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }
}

pub struct ChangesetBuild {
    pub meta: ChangesetMeta,
    /// legacy HTTP multipart `files` part 使用的纯 tar 文件。
    pub tar_spool: SyncSpool,
    pub tar_len: u64,
    /// Iroh `SyncChangeset` 的既有 body：`[u32 meta length][meta JSON][tar]`。
    /// 这份文件在 build 时一次写完，重试只 reopen，绝不重新拼大 Vec。
    pub body_spool: SyncSpool,
    pub body_len: u64,
}

/// 内存内联小 changeset 阈值（512 KiB）：覆盖 T0/T1/T2 等微改场景，免去双临时文件与双 `fsync`。
const INLINE_MEMORY_CHANGESET_MAX_BYTES: u64 = 512 * 1024;

pub enum ChangesetInlinePayload {
    Memory {
        tar_bytes: Vec<u8>,
        body_bytes: Vec<u8>,
        tar_len: u64,
        body_len: u64,
    },
    Spool(ChangesetBuild),
}

pub struct ChangesetCompactBuild {
    pub meta: ChangesetMeta,
    pub payload: ChangesetInlinePayload,
}

impl ChangesetCompactBuild {
    pub fn tar_len(&self) -> u64 {
        match &self.payload {
            ChangesetInlinePayload::Memory { tar_len, .. } => *tar_len,
            ChangesetInlinePayload::Spool(build) => build.tar_len,
        }
    }
}

fn estimate_compact_tar_bytes(local: &LocalManifest, diff: &ManifestDiff) -> u64 {
    diff.upserts
        .iter()
        .filter_map(|p| local.entries.get(p))
        .map(|entry| match entry {
            LocalEntry::File { size, .. } => size.saturating_add(512),
            LocalEntry::Symlink { .. } => 0,
        })
        .sum::<u64>()
        .saturating_add(1024)
}

fn encode_changeset_tar_and_meta<W: Write>(
    project_root: &Path,
    local: &LocalManifest,
    diff: &ManifestDiff,
    base_version: u64,
    tar_output: &mut W,
) -> Result<ChangesetMeta> {
    super::manifest::ensure_external_links_stable(local, project_root, "changeset读取前")?;
    // R05 测试停点：plan 完成后、第一个文件读取前。初次与重试各触达一次（static 计数器）。
    #[cfg(feature = "test-hooks")]
    rendezvous_point()?;
    let mut upserts = Vec::with_capacity(diff.upserts.len());
    {
        let mut builder = tar::Builder::new(tar_output);
        for path in &diff.upserts {
            let entry = local.entries.get(path).with_context(|| format!("diff.upserts 里的路径 {path} 在 local manifest 里找不到——diff 和 local 必须是同一次 build_local 的产物"))?;

            match entry {
                LocalEntry::Symlink { link_target } => {
                    upserts.push(ChangesetMetaUpsertsItem::Symlink {
                        path: path.parse().with_context(|| format!("path 不合法: {path}"))?,
                        link_target: link_target.parse().with_context(|| format!("linkTarget 不合法: {link_target}"))?,
                    });
                }
                LocalEntry::File { mtime_ms, mode, .. } => {
                    let full_path = local
                        .source_paths
                        .get(path.as_str())
                        .cloned()
                        .unwrap_or_else(|| project_root.join(path));
                    let file = File::open(&full_path).with_context(|| format!("打开文件失败: logical={path} source={}", full_path.display()))?;
                    // 用已打开文件的身份做第一次校验，防止路径在计划后被原子替换；不能只对
                    // pathname 重新 stat，因为那可能已经指向另一份同名文件。
                    let before = file.metadata().with_context(|| format!("读取文件元数据失败: {}", full_path.display()))?;
                    ensure_source_stable(local, path, &full_path, &before, "changeset读取前")?;
                    // header 长度与真正写进 tar/计算 sha 的字节来自同一个 reader。文件在这之后缩短时
                    // tar builder 会报 EOF；增长时只读这个快照长度，但读取后的校验会拒绝混合快照。
                    let size = before.len();
                    let mut reader = HashingReader::new(file);

                    let mut header = tar::Header::new_gnu();
                    header.set_size(size);
                    header.set_mode(*mode as u32);
                    header.set_mtime(mtime_ms / 1000);
                    header.set_cksum();
                    let append_result = builder.append_data(&mut header, path, &mut reader);
                    if let Err(err) = append_result {
                        let (file, _) = reader.finish();
                        let after = file.metadata().with_context(|| format!("读取文件读取后元数据失败: {}", full_path.display()))?;
                        ensure_source_stable(local, path, &full_path, &after, "changeset读取失败后")?;
                        super::manifest::ensure_external_links_stable(local, project_root, "changeset读取失败后")?;
                        return Err(err).with_context(|| format!("写入 tar 条目失败: {path}"));
                    }
                    let (file, sha256) = reader.finish();
                    let after = file.metadata().with_context(|| format!("读取文件读取后元数据失败: {}", full_path.display()))?;
                    ensure_source_stable(local, path, &full_path, &after, "changeset读取后")?;

                    upserts.push(ChangesetMetaUpsertsItem::File {
                        path: path.parse().with_context(|| format!("path 不合法: {path}"))?,
                        mtime_ms: *mtime_ms,
                        size,
                        mode: *mode,
                        sha256: sha256.parse().with_context(|| format!("sha256 不合法: {sha256}"))?,
                    });
                }
            }
        }
        builder.finish().context("完成 tar 构造失败")?;
    }
    // 编码后再次核验：编码期间发生的链接改指/源替换不能把旧计划内容静默送出。
    super::manifest::ensure_external_links_stable(local, project_root, "changeset读取后")?;
    Ok(ChangesetMeta { base_version, deletes: diff.deletes.clone(), upserts })
}

/// `local`：`diff.upserts` 里每个路径的 mode/mtime 都从这里取（`diff::diff()` 的产出保证
/// `upserts` 里的每个路径都存在于 `local.entries`，调用方不该传一个跟 `diff` 不对应的
/// `local`）。**`size` 不用 `local` 里 walk 时记的那份，改用读文件时的实际字节数**——两次
/// 读之间文件可能已经变化（TOCTOU），用刚读到的字节数不会有这个窗口。
///
/// 🔴 **symlink 类型的 upsert 不进 tar 流**（docs/design/26 阶段 2 任务 1，`manager/schema/
/// entities.ts` 的 `changesetUpsert` 注释有完整理由）：它的"内容"就是 `link_target` 这个
/// 短字符串，直接摊在 meta JSON 里传输、runner 侧逐字比较即可验证，不需要为几十字节的
/// 字符串走一遍 tar+sha256 的重量级校验管线——那套管线是为任意大小的**文件内容**设计的。
/// `path.parse()` 对 file/symlink 两种情况都要做（`ChangesetMetaUpsertsItemPath` 是两个
/// 变体共用的 newtype，各自独立生成但校验规则相同）。
pub fn build(project_root: &Path, local: &LocalManifest, diff: &ManifestDiff, base_version: u64) -> Result<ChangesetBuild> {
    let (tar_spool, mut tar_output) = SyncSpool::create("changeset-tar")?;
    let meta = encode_changeset_tar_and_meta(project_root, local, diff, base_version, &mut tar_output)?;
    tar_output.sync_all().context("持久化 changeset tar 临时文件失败")?;
    drop(tar_output);
    let tar_len = tar_spool.len()?;

    let meta_json = serde_json::to_vec(&meta).context("序列化 changeset meta 失败")?;
    let meta_len = u32::try_from(meta_json.len()).context("changeset meta 超过 u32 body 前缀可表示范围")?;
    let (body_spool, mut body_output) = SyncSpool::create("changeset-body")?;
    body_output.write_all(&meta_len.to_be_bytes()).context("写入 changeset meta 长度失败")?;
    body_output.write_all(&meta_json).context("写入 changeset meta 失败")?;
    let mut tar_input = File::open(tar_spool.path()).with_context(|| format!("重开 changeset tar 临时文件失败: {}", tar_spool.path().display()))?;
    std::io::copy(&mut tar_input, &mut body_output).context("拼接 changeset body 的 tar 流失败")?;
    body_output.sync_all().context("持久化 changeset body 临时文件失败")?;
    drop(body_output);
    let body_len = body_spool.len()?;
    Ok(ChangesetBuild { meta, tar_spool, tar_len, body_spool, body_len })
}

/// 紧凑构建：小 changeset（预估 <= 512 KiB）直接内存成包免双临时文件与双 `fsync`，大 changeset 退回 `SyncSpool`。
pub fn build_compact(project_root: &Path, local: &LocalManifest, diff: &ManifestDiff, base_version: u64) -> Result<ChangesetCompactBuild> {
    let estimated = estimate_compact_tar_bytes(local, diff);
    if estimated > INLINE_MEMORY_CHANGESET_MAX_BYTES {
        let spool_build = build(project_root, local, diff, base_version)?;
        return Ok(ChangesetCompactBuild {
            meta: spool_build.meta.clone(),
            payload: ChangesetInlinePayload::Spool(spool_build),
        });
    }
    let mut tar_bytes = Vec::with_capacity(estimated as usize);
    let meta = encode_changeset_tar_and_meta(project_root, local, diff, base_version, &mut tar_bytes)?;
    let meta_json = serde_json::to_vec(&meta).context("序列化 changeset meta 失败")?;
    let meta_len = u32::try_from(meta_json.len()).context("changeset meta 超过 u32 body 前缀可表示范围")?;
    let tar_len = tar_bytes.len() as u64;
    let mut body_bytes = Vec::with_capacity(4 + meta_json.len() + tar_bytes.len());
    body_bytes.extend_from_slice(&meta_len.to_be_bytes());
    body_bytes.extend_from_slice(&meta_json);
    body_bytes.extend_from_slice(&tar_bytes);
    let body_len = body_bytes.len() as u64;
    Ok(ChangesetCompactBuild {
        meta,
        payload: ChangesetInlinePayload::Memory { tar_bytes, body_bytes, tar_len, body_len },
    })
}

#[cfg(test)]
mod tests {
    use super::super::manifest::LocalEntry;
    use super::*;
    use std::collections::BTreeMap;
    use std::io::Write;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("forge-client-test-changeset-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_file(root: &Path, rel: &str, content: &[u8]) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::File::create(&path).unwrap().write_all(content).unwrap();
    }

    fn list_tar_entries(path: &Path) -> Vec<(String, Vec<u8>)> {
        let file = std::fs::File::open(path).unwrap();
        let mut archive = tar::Archive::new(file);
        archive
            .entries()
            .unwrap()
            .map(|e| {
                let mut e = e.unwrap();
                let path = e.path().unwrap().to_string_lossy().to_string();
                let mut buf = Vec::new();
                e.read_to_end(&mut buf).unwrap();
                (path, buf)
            })
            .collect()
    }

    #[test]
    fn meta_and_tar_are_in_the_same_order_and_content_matches() {
        let root = temp_dir("order");
        write_file(&root, "b.txt", b"content-b");
        write_file(&root, "a.txt", b"content-a");
        write_file(&root, "c.txt", b"content-c");

        let mut entries = BTreeMap::new();
        for (name, content) in [("b.txt", "content-b"), ("a.txt", "content-a"), ("c.txt", "content-c")] {
            entries.insert(name.to_string(), LocalEntry::File { mtime_ms: 1000, size: content.len() as u64, mode: 0o644, content_hash: None });
        }
        let local = super::super::manifest::LocalManifest { entries, ..Default::default() };
        // 故意用一个跟"字母序"不同的 upserts 顺序，验证 meta/tar 严格按这个顺序配对，
        // 不是恰好因为字母序排序才对得上。
        let diff = super::super::manifest::ManifestDiff { upserts: vec!["b.txt".to_string(), "a.txt".to_string(), "c.txt".to_string()], deletes: vec![] };

        let build = super::build(&root, &local, &diff, 7).expect("构造 changeset 不应失败");
        assert_eq!(build.meta.base_version, 7);
        assert_eq!(build.meta.upserts.len(), 3);

        let tar_entries = list_tar_entries(build.tar_spool.path());
        assert_eq!(tar_entries.len(), 3);

        // 逐一核对：meta 第 i 项的 path 必须等于 tar 第 i 个条目的 path，且 tar 里的内容
        // 必须是 meta 里声明的那个文件的真实内容——这是"顺序不能靠巧合对上"的核心断言。
        for (i, meta_item) in build.meta.upserts.iter().enumerate() {
            let (tar_path, tar_content) = &tar_entries[i];
            let ChangesetMetaUpsertsItem::File { path: meta_path, .. } = meta_item else {
                panic!("这条测试全部是普通文件 upsert，不该出现 Symlink 变体: {meta_item:?}");
            };
            assert_eq!(meta_path.as_str(), tar_path, "meta[{i}] 和 tar[{i}] 的路径必须严格对应，不能靠字母序侥幸对上");
            let expected_content = format!("content-{}", &tar_path[..1]);
            assert_eq!(tar_content, expected_content.as_bytes());
        }
        let ChangesetMetaUpsertsItem::File { path: first_path, .. } = &build.meta.upserts[0] else {
            panic!("期望 File 变体");
        };
        assert_eq!(first_path.as_str(), "b.txt", "顺序应该跟 diff.upserts 给的顺序一致（b,a,c），不是字母序（a,b,c）");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn computes_real_sha256_of_file_content() {
        let root = temp_dir("sha256");
        write_file(&root, "x.txt", b"hello world");

        let mut entries = BTreeMap::new();
        entries.insert("x.txt".to_string(), LocalEntry::File { mtime_ms: 1000, size: 11, mode: 0o644, content_hash: None });
        let local = super::super::manifest::LocalManifest { entries, ..Default::default() };
        let diff = super::super::manifest::ManifestDiff { upserts: vec!["x.txt".to_string()], deletes: vec![] };

        let build = super::build(&root, &local, &diff, 1).unwrap();
        let expected: String = Sha256::digest(b"hello world").iter().map(|b| format!("{b:02x}")).collect();
        let ChangesetMetaUpsertsItem::File { sha256, .. } = &build.meta.upserts[0] else {
            panic!("期望 File 变体");
        };
        assert_eq!(sha256.as_str(), expected);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// docs/design/26 阶段 2 任务 1：symlink 类型的 upsert 走 meta 直传，不进 tar 流。
    #[test]
    fn symlink_upserts_carry_their_target_in_meta_and_never_touch_the_tar_stream() {
        let root = temp_dir("symlink-upsert");
        // 故意不在磁盘上真的建这个符号链接——build() 处理 Symlink 分支时完全不碰磁盘
        // （不像 File 分支要打开文件读内容），这本身就是这条测试想证明的一部分：
        // symlink 的"内容"从 LocalEntry 里直接拿，不需要再去 stat/read 一次文件系统。
        let mut entries = BTreeMap::new();
        entries.insert("Headers".to_string(), LocalEntry::Symlink { link_target: "Versions/Current/Headers".to_string() });
        let local = super::super::manifest::LocalManifest { entries, ..Default::default() };
        let diff = super::super::manifest::ManifestDiff { upserts: vec!["Headers".to_string()], deletes: vec![] };

        let build = super::build(&root, &local, &diff, 1).expect("symlink upsert 不应该失败");
        assert_eq!(build.meta.upserts.len(), 1);
        match &build.meta.upserts[0] {
            ChangesetMetaUpsertsItem::Symlink { path, link_target } => {
                assert_eq!(path.as_str(), "Headers");
                assert_eq!(link_target.as_str(), "Versions/Current/Headers", "相对目标必须原样保留");
            }
            other => panic!("期望 Symlink 变体: {other:?}"),
        }
        assert!(list_tar_entries(build.tar_spool.path()).is_empty(), "symlink upsert 不应该在 tar 流里留下任何条目");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Iroh 的 wire body 必须保持既有 `[u32 meta length][meta JSON][tar]` 形态；这条不复用
    /// transport 编码 helper，直接从 spool 文件拆开验证，防止改成磁盘 spool 时悄悄把 meta 丢进
    /// header 或把长度前缀写成宿主字节序。
    #[test]
    fn body_spool_preserves_existing_meta_prefix_then_tar_wire_format() {
        let root = temp_dir("iroh-body-wire");
        write_file(&root, "x.txt", b"wire-content");
        let mut entries = BTreeMap::new();
        entries.insert("x.txt".to_string(), LocalEntry::File { mtime_ms: 1000, size: 12, mode: 0o644, content_hash: None });
        let local = super::super::manifest::LocalManifest { entries, ..Default::default() };
        let diff = super::super::manifest::ManifestDiff { upserts: vec!["x.txt".to_string()], deletes: vec![] };

        let build = super::build(&root, &local, &diff, 9).unwrap();
        let body = std::fs::read(build.body_spool.path()).unwrap();
        let meta_len = u32::from_be_bytes(body[..4].try_into().unwrap()) as usize;
        let meta: ChangesetMeta = serde_json::from_slice(&body[4..4 + meta_len]).unwrap();
        assert_eq!(
            serde_json::to_vec(&meta).unwrap(),
            serde_json::to_vec(&build.meta).unwrap(),
            "body 前缀中的 meta 必须与 HTTP multipart 使用的 meta 相同"
        );
        assert_eq!(&body[4 + meta_len..], std::fs::read(build.tar_spool.path()).unwrap().as_slice());
        assert_eq!(body.len() as u64, build.body_len);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn changeset_rejects_external_link_retarget_after_plan() {
        let root = temp_dir("external-retarget");
        let external = temp_dir("external-retarget-source");
        write_file(&external, "old.bin", b"old");
        write_file(&external, "new.bin", b"new");
        std::os::unix::fs::symlink(external.join("old.bin"), root.join("dep-link")).unwrap();
        let exclude = globset::GlobSetBuilder::new().build().unwrap();
        let local = super::super::manifest::build_local_with_materialization(&root, &exclude, 1024).unwrap();
        let diff = super::super::manifest::ManifestDiff { upserts: vec!["dep-link".to_string()], deletes: vec![] };

        std::fs::remove_file(root.join("dep-link")).unwrap();
        std::os::unix::fs::symlink(external.join("new.bin"), root.join("dep-link")).unwrap();
        let err = match super::build(&root, &local, &diff, 1) {
            Ok(_) => panic!("changeset 改指后不应成功发送旧计划"),
            Err(err) => err,
        };
        assert!(format!("{err:#}").contains("SOURCE_CHANGED"), "changeset 改指后必须拒绝旧计划: {err:#}");

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&external);
    }

    #[test]
    fn deletes_are_passed_through_verbatim() {
        let root = temp_dir("deletes");
        let local = super::super::manifest::LocalManifest::default();
        let diff = super::super::manifest::ManifestDiff { upserts: vec![], deletes: vec!["old/Foo.kt".to_string(), "old/Bar.kt".to_string()] };

        let build = super::build(&root, &local, &diff, 3).unwrap();
        assert_eq!(build.meta.deletes, vec!["old/Foo.kt".to_string(), "old/Bar.kt".to_string()]);
        assert!(build.meta.upserts.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn build_compact_uses_in_memory_payload_and_matches_spool_byte_for_byte() {
        let root = temp_dir("compact-memory");
        write_file(&root, "small.kt", b"fun main() = println(42)\n");
        let mut entries = BTreeMap::new();
        entries.insert("small.kt".to_string(), LocalEntry::File { mtime_ms: 1000, size: 25, mode: 0o644, content_hash: None });
        let local = super::super::manifest::LocalManifest { entries, ..Default::default() };
        let diff = super::super::manifest::ManifestDiff { upserts: vec!["small.kt".to_string()], deletes: vec!["gone.kt".to_string()] };

        let spool_build = super::build(&root, &local, &diff, 11).unwrap();
        let compact = super::build_compact(&root, &local, &diff, 11).unwrap();
        match compact.payload {
            super::ChangesetInlinePayload::Memory { tar_bytes, body_bytes, tar_len, body_len } => {
                assert_eq!(tar_len, spool_build.tar_len);
                assert_eq!(body_len, spool_build.body_len);
                assert_eq!(tar_bytes, std::fs::read(spool_build.tar_spool.path()).unwrap());
                assert_eq!(body_bytes, std::fs::read(spool_build.body_spool.path()).unwrap());
            }
            super::ChangesetInlinePayload::Spool(_) => panic!("小 changeset 必须走内存组包避免双临时文件 fsync"),
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}
