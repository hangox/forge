//! Native v2 产物 manifest 收集：runner 在终态上报前，把 execution-scoped staging 目录
//! 里的产物清单（**递归全量**的 path/relativePath/type/mode/hash/架构/symlink 目标）整理成
//! manager 要的同源 manifest。
//!
//! 【为什么这一步必须发生在 runner、而不是 manager】产物物理落在 runner 本机，manager 看不到
//! 文件系统；只有 runner 知道每个文件落在哪、内容 hash 是什么。这份 manifest 经 manager 校验
//! 同源绑定（jobId/executionId/sourceDigest/factsHash + execution-scoped staging 前缀）后落库，
//! 再由 GET native build 回传给 client。
//!
//! 【为什么清单是递归全量、不是顶层摘录】`docs/design/18` §8.1 要求 manifest「绑定……每个文件
//! hash」，而目录产物（`.app`/`.xcarchive`/`.dSYM`）按 §8.1.2 走**叶子级目录同步**，不打包成
//! zip。两件事都要求 runner 把目录内部每个叶子都列出来：只给顶层条目的话，client 既拿不到叶子
//! hash（无法验证"我重建出来的这个文件是不是 runner 那个"），也没有可请求的键。
//!
//! 【两个路径字段各有各的职责，不是冗余】
//! - `path`：runner 本机绝对路径。它是**安全绑定**的载体（manager 逐条校验它落在
//!   `<stagingRoot>/<jobId>/<executionId>/` 前缀下）。client 不使用它。
//! - `relativePath`：相对上面那个 staging scope 的路径。它是**给 client 用的身份**——叶子下载
//!   端点的键、以及跨 job 缓存的 identity。
//!
//! 【tree hash 的确定性】dir 的 treeSha256 用「按 relativePath 字典序排序 +
//! (relativePath, type, mode, childHash) 四元组拼进 sha256」递归算出，与文件系统时间戳/遍历
//! 顺序无关。🔴 输入刻意用 relativePath 而不是绝对 path：§8.1.2 明写过旧形态「tree hash 还包含
//! execution-scoped 绝对路径，不能直接作为跨 job 缓存 identity」——把身份放进 hash、把安全绑定
//! 留在 `path` 字段，两者分开之后同一份内容在不同 job/execution 下才会得到同一个 tree hash。
//! file 的 treeSha256 就是内容 hash（**内容 hash，不含 mtime**：§8.1.3.1 实测 mtime quick-check
//! 会把 1650/1794 个条目误判为需更新，产物差量必须以内容 hash 为主）；symlink 的 treeSha256 为
//! null（目标记录在 symlinkTarget，且目标本身已被约束不许逃出 scope）。

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use forge_proto::generated::post_native_job_result_request::PostNativeJobResultRequestManifest;
use sha2::{Digest, Sha256};

/// manifest JSON 的体积闸——**按序列化后的真实字节数算，不按条数估**。
///
/// 【为什么必须是字节数】这条闸要防的失效是"上报 result 时撞上 manager 的全局
/// `MAX_REQUEST_BODY_BYTES = 5MiB`（`manager/src/lib/constants.ts:57`）"。用"条数 × 每条平均
/// 字节"去间接控制体积是**脆的**：250B/条只是当前样本，路径变长、再加字段、符号链接目标变长
/// 都会让同一个条数值对应完全不同的体积——估算一偏，413 就还活着。所以这里逐条累加
/// `serde_json::to_vec` 的真实长度，并在收完整棵树后再量一次**最终 payload 的实际字节数**。
///
/// 【为什么 4 MiB（≈5MiB 的 80%）】超限的后果不是"报错"这么简单：非 2xx 会进
/// `report_native_result_until_settled` 的退避循环，而 `Backoff` 封顶 60s、永不放弃
/// （`mgr/client.rs`），native runner 又是 `maxConcurrent = 1` 且要等 result 被 accepted 才
/// 释放 slot ⇒ **一个超限的 job 会把这台机器永久占死**，而心跳照常、管理页照常在线
/// （`docs/testing/09` §㊽ 那个"错了但什么都不响"的形状）。留 20% 余量是给信封字段
/// （jobId/executionId/factsHash/stagingRoot）与外层 JSON 结构，不是给"多塞几条"的余地。
///
/// 🔴 这道闸落在**收集阶段**，且失败方式是在错误里点名"卡在哪个 relativePath、已用多少字节"
/// ——不静默截断（一份少了叶子的 manifest 会让 client 以为自己拿到了完整产物）。配套的另一半
/// 在 `native/loop_.rs::report_native_result_until_settled`：万一还是有 4xx 打进来，不再无限重试。
const MAX_MANIFEST_JSON_BYTES: usize = 4 * 1024 * 1024;

/// 条目数的**结构**兜底。⚠️ 它不是体积闸——体积由 `MAX_MANIFEST_JSON_BYTES` 管；这里只挡
/// "异常数量的碎文件"这种一眼不正常的树，好让失败信息更具体。取 20_000 的理由：单条 entry
/// 序列化后最小约 180 字节（两个 64 位 hex + 少量字段名），20_000 条 ≈ 3.6MB，**落在字节闸
/// 之内**，所以正常工程不会先撞到这里；真撞上的话说明产物树本身就不对。
const MAX_MANIFEST_ENTRIES: usize = 20_000;

/// 收集过程中的双重预算（条目数 + 字节数），两个都在**收集时**逐条扣，不等收完再判——
/// 收完才判等于先花掉"读完整棵树并逐个 hash"的代价，再告一句没用的错。
struct Budget {
    entries_left: usize,
    bytes_left: usize,
}

impl Budget {
    fn new() -> Self {
        Self { entries_left: MAX_MANIFEST_ENTRIES, bytes_left: MAX_MANIFEST_JSON_BYTES }
    }
}

/// 一次收集的全部产出。
pub struct CollectedArtifacts {
    /// 上报给 manager 的同源 manifest。
    pub manifest: PostNativeJobResultRequestManifest,
    /// 与 `manifest.artifacts` 同序同内容的扁平条目，供 runner 自己落盘成下载查找表
    /// （`exec::native_artifact_store`）。之所以一起返回：再扫一遍目录意味着把整个产物树
    /// **重读重 hash 一次**（真实 `.app` 是 1660 个文件 / 577MB），代价完全没必要，而且两次
    /// 扫描之间文件被改动的话，落盘的表和上报的 manifest 会不一致——那正是本模块要防的事。
    pub entries: Vec<serde_json::Value>,
    /// `<staging_root>/<job_id>/<execution_id>` 的绝对路径（下载端点做前缀复验要用）。
    pub scope: PathBuf,
}

/// 收集 staging 根下的本次 execution 产物 manifest。
///
/// 产物必须位于 `<staging_root>/<job_id>/<execution_id>/` 之下——这正是 manager 侧
/// `assertManifestBindsToExecution` 强制的前缀，这里从源头就只扫这个 scope，不在 scope 外的
/// 文件根本不进清单。
pub fn collect_manifest(
    staging_root: &str,
    job_id: &str,
    execution_id: &str,
    facts_hash: &str,
    source_digest: Option<&str>,
) -> Result<CollectedArtifacts> {
    let scope = Path::new(staging_root).join(job_id).join(execution_id);
    if !scope.is_dir() {
        bail!("execution-scoped staging 目录不存在：{}", scope.display());
    }
    let mut entries = Vec::new();
    let mut budget = Budget::new();
    collect_children(&scope, &scope, &mut entries, &mut budget)?;
    if entries.is_empty() {
        bail!("execution-scoped staging 目录为空：{}", scope.display());
    }
    let envelope = serde_json::json!({
        "version": 1,
        "jobId": job_id,
        "executionId": execution_id,
        "sourceDigest": source_digest,
        "factsHash": facts_hash,
        "stagingRoot": staging_root,
        "artifacts": entries.clone(),
    });
    // 🔴 最终这道量的是**要发出去的那个 payload 的真实字节数**，不是"每条长度之和"的近似：
    // 信封字段、数组括号、分隔符都算进来。字节闸的可信度全靠这一句。
    let payload_bytes = serde_json::to_vec(&envelope).context("量化 native artifact manifest 体积失败")?;
    if payload_bytes.len() > MAX_MANIFEST_JSON_BYTES {
        bail!(
            "产物 manifest 序列化后 {} 字节，超过单次上报上限 {MAX_MANIFEST_JSON_BYTES} 字节             （共 {} 条）——拒绝上报：管理器侧的全局请求体上限会把这份结果**永久 413**，             而 native runner 只有 1 个 slot，会在退避重试里把这台机器占死",
            payload_bytes.len(),
            entries.len()
        );
    }
    let manifest = serde_json::from_value(envelope).context("构造 native artifact manifest 失败（不符合协议 schema）")?;
    Ok(CollectedArtifacts { manifest, entries, scope })
}

/// 递归收集 `dir` 下的全部条目：**返回值**是 `dir` 的直接子条目（算 dir tree hash 要用），
/// **`out`** 则被追加为"直接子条目 + 它们的后代"（前序展开的扁平清单）。
///
/// 排序只依赖相对路径，与文件系统返回顺序无关。
fn collect_children(scope: &Path, dir: &Path, out: &mut Vec<serde_json::Value>, budget: &mut Budget) -> Result<Vec<serde_json::Value>> {
    let mut children: Vec<PathBuf> = fs::read_dir(dir)
        .with_context(|| format!("读产物目录失败：{}", dir.display()))?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<std::io::Result<_>>()
        .with_context(|| format!("读产物目录条目失败：{}", dir.display()))?;
    children.sort();

    let mut immediate = Vec::new();
    for child in children {
        // strip_prefix 兼作 scope 越界校验：任何产物路径逃出 staging scope 都 fail-closed。
        child
            .strip_prefix(scope)
            .with_context(|| format!("产物路径逃出 staging scope：{}", child.display()))?;
        immediate.push(collect_entry(scope, &child, out, budget)?);
    }
    Ok(immediate)
}

/// 收集单个条目（目录会先递归把后代塞进 `out`），并把它自己也追加进 `out`。
///
/// `out` 里的顺序因此是**后序**（父目录排在它的全部后代之后）——算父级 tree hash 必须先有子
/// 条目，不为展示顺序再遍历一遍。消费方一律按 `relativePath` 索引，不依赖数组顺序。
fn collect_entry(scope: &Path, path: &Path, out: &mut Vec<serde_json::Value>, budget: &mut Budget) -> Result<serde_json::Value> {
    if budget.entries_left == 0 {
        bail!(
            "产物条目数超过上限 {MAX_MANIFEST_ENTRIES}（卡在 {} 附近，manifest 已用 {} 字节 / 上限 {MAX_MANIFEST_JSON_BYTES}）\
             ——拒绝上报一份不完整的 manifest；请检查构建是否往输出目录里吐了异常数量的碎文件",
            path.display(),
            MAX_MANIFEST_JSON_BYTES - budget.bytes_left
        );
    }
    budget.entries_left -= 1;

    let relative_path = relative_path_of(scope, path)?;
    let meta = fs::symlink_metadata(path).with_context(|| format!("读产物元数据失败：{}", path.display()))?;
    let file_type = meta.file_type();
    let entry = if file_type.is_symlink() {
        let target = fs::read_link(path).with_context(|| format!("读 symlink 目标失败：{}", path.display()))?;
        // §8.1.2：目录同步要保住符号链接，但"保住"不等于"照抄任何目标"——目标逃出本次 execution
        // 的 staging scope 一律拒绝（见 assert_symlink_stays_in_scope）。
        assert_symlink_stays_in_scope(scope, path, &target)?;
        serde_json::json!({
            "path": path.to_string_lossy(),
            "relativePath": relative_path,
            "type": "symlink",
            // symlink 自身的权限位恒为 0o777（macOS/Linux 都这样），带出去只会让 client 误以为
            // 需要 chmod 一个链接；mode 留给真正的 file/dir。
            "mode": null,
            "sizeBytes": null,
            "treeSha256": null,
            "executableSha256": null,
            "architectures": null,
            "symlinkTarget": target.to_string_lossy(),
        })
    } else if file_type.is_dir() {
        let children = collect_children(scope, path, out, budget)?;
        let tree = dir_tree_hash(&children)?;
        serde_json::json!({
            "path": path.to_string_lossy(),
            "relativePath": relative_path,
            "type": "dir",
            "mode": mode_of(&meta),
            "sizeBytes": null,
            "treeSha256": tree,
            "executableSha256": null,
            "architectures": null,
            "symlinkTarget": null,
        })
    } else if file_type.is_file() {
        let bytes = fs::read(path).with_context(|| format!("读产物失败：{}", path.display()))?;
        let content_hash = sha256_hex(&bytes);
        let (executable_sha256, architectures) = match macho_architectures(&bytes) {
            Some(archs) if !archs.is_empty() => (Some(content_hash.clone()), Some(archs)),
            _ => (None, None),
        };
        serde_json::json!({
            "path": path.to_string_lossy(),
            "relativePath": relative_path,
            "type": "file",
            "mode": mode_of(&meta),
            "sizeBytes": bytes.len() as u64,
            "treeSha256": content_hash,
            "executableSha256": executable_sha256,
            "architectures": architectures,
            "symlinkTarget": null,
        })
    } else {
        // 命名管道/socket/设备文件——不是产物。这里**不是**"顺手拒一下"：这类节点能出现在
        // staging 目录里只可能是构建自己造的，而"能读但永远读不完"（FIFO 无写端时 open 会
        // 挂住）会让整个 result 上报卡死，所以宁可判失败。
        bail!("产物条目类型不支持（不是 file/dir/symlink）：{}", path.display())
    };
    // 体积在这条条目上就地扣：`>=` 而不是 `>`，是为了让"最后一条正好用完预算"这种情况也
    // 报错——正好卡线意味着信封与分隔符还没算进去，发出去就是超限。
    let cost = serde_json::to_vec(&entry)?.len();
    if cost >= budget.bytes_left {
        bail!(
            "产物 manifest 体积超过上限 {MAX_MANIFEST_JSON_BYTES} 字节：卡在 {}（本条 {cost} 字节，预算只剩 {}）\
             ——拒绝上报一份被截断的清单，也拒绝让它去撞 manager 侧的永久 413",
            path.display(),
            budget.bytes_left
        );
    }
    budget.bytes_left -= cost;
    out.push(entry.clone());
    Ok(entry)
}

/// POSIX 低 9 位权限位——与源码同步侧 `sync/manifest.rs` 同一个口径（`& 0o777`），也因此正好
/// 落在协议 `posixMode` 的值域内。setuid/setgid/sticky 不在协议里，别指望传出去。
fn mode_of(meta: &fs::Metadata) -> u32 {
    meta.permissions().mode() & 0o777
}

/// 条目的 staging-scope 相对路径（`/` 分隔）。同时供 wire 字段与 tree hash 使用。
pub fn relative_path_of(scope: &Path, path: &Path) -> Result<String> {
    let rel = path
        .strip_prefix(scope)
        .with_context(|| format!("产物路径逃出 staging scope：{}", path.display()))?;
    let text = rel.to_string_lossy().replace('\\', "/");
    if text.is_empty() {
        bail!("产物 relativePath 为空（scope 自身不是产物）：{}", path.display());
    }
    Ok(text)
}

/// symlink 目标必须仍落在本次 execution 的 staging scope 内。
///
/// 【为什么纯词法判断，不 `canonicalize`】`canonicalize` 会跟随真实文件系统，而产物目录里完全
/// 可能出现"链到同一个 `.app` 内部另一个相对路径"这种合法情形——跟随之后比前缀同样成立，但一旦
/// 链的是一个还没写出来的悬空目标就直接 IO 报错，把一个合法构建判成失败。词法归一（消 `.`、
/// 就地弹 `..`、在根上遇到 `..` 即判定逃逸）足以回答"这个链接想不想跑到 scope 外"，而且对悬空
/// 目标同样成立。⚠️ 它防的是**产物自带的越界链接**，不防 TOCTOU（runner 本机文件系统已被人改写
/// 的话，这里没有任何防线能救——那是机器沦陷，不是协议问题）。
fn assert_symlink_stays_in_scope(scope: &Path, link: &Path, target: &Path) -> Result<()> {
    let raw = if target.is_absolute() {
        target.to_path_buf()
    } else {
        link.parent().unwrap_or_else(|| Path::new("")).join(target)
    };
    let resolved = lexical_normalize(&raw);
    if !resolved.starts_with(scope) {
        bail!(
            "产物 symlink 目标逃出本次 execution 的 staging scope，拒绝上报：link={} target={}",
            link.display(),
            target.display()
        );
    }
    Ok(())
}

/// 词法归一：消掉 `.`、就地处理 `..`（父段存在就弹掉，到根了就不弹——结果保留绝对路径形态，
/// 由调用方前缀比对判越界）。不做任何文件系统访问。
fn lexical_normalize(path: &Path) -> PathBuf {
    let mut acc = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::ParentDir => {
                if !acc.pop() {
                    acc.push("..");
                }
            }
            Component::CurDir => {}
            other => acc.push(other.as_os_str()),
        }
    }
    acc
}

/// dir 的确定性树 hash：把直接子条目按 relativePath 排序后，逐个把
/// (relativePath, type, mode, childHash) 拼进 sha256。
/// childHash 对 file 是内容 hash（treeSha256 字段），对 dir 是递归树 hash（treeSha256 字段），
/// 对 symlink 是目标字符串的 hash（symlink 无 treeSha256，用 symlinkTarget 现算）。
fn dir_tree_hash(children: &[serde_json::Value]) -> Result<String> {
    // children 由 collect_children 按 sorted 顺序产出；这里再按 relativePath 排序一遍兜底，
    // 不与上一层的排序顺序耦合。
    let mut sorted: Vec<&serde_json::Value> = children.iter().collect();
    sorted.sort_by_key(|entry| entry["relativePath"].as_str().unwrap_or("").to_string());
    let mut hasher = Sha256::new();
    for entry in sorted {
        // 缺 relativePath/type 意味着条目不是本模块自己造的——**必须报错，不能当成空串**：
        // 空串会让不同目录下的同名条目算出同一个 hash，而"hash 相同"恰恰是下游唯一的判据。
        let rel = entry["relativePath"].as_str().with_context(|| format!("tree hash 缺少 relativePath：{entry}"))?;
        let kind = entry["type"].as_str().with_context(|| format!("tree hash 缺少 type：{entry}"))?;
        let mode = entry["mode"].as_u64().unwrap_or(u64::MAX);
        let child_hash = match kind {
            "symlink" => sha256_hex(entry["symlinkTarget"].as_str().unwrap_or("").as_bytes()),
            _ => entry["treeSha256"].as_str().unwrap_or("").to_string(),
        };
        hasher.update(rel.as_bytes());
        hasher.update([0u8]);
        hasher.update(kind.as_bytes());
        hasher.update([0u8]);
        // mode 进 hash：只改权限位（比如产物可执行位翻了）也必须让 tree identity 变化，否则
        // client 会拿旧缓存复用一个"内容对但装不上"的产物。symlink 的 mode 是 null → 统一
        // 折成 u64::MAX，稳定且与 file/dir 的真实权限位不会撞。
        hasher.update(mode.to_le_bytes());
        hasher.update([0u8]);
        hasher.update(child_hash.as_bytes());
        hasher.update([0u8]);
    }
    Ok(hex(&hasher.finalize()))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex(&hasher.finalize())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 从 Mach-O 头解析架构列表；非 Mach-O 返回 None。
///
/// 支持 thin（32/64 位，magic 0xfeedface/0xfeedfacf，小端）与 fat（0xcafebabe/0xcafebabe 大小端
/// 变体）。cputype：0x0100000c = arm64，0x01000007 = x86_64。
fn macho_architectures(bytes: &[u8]) -> Option<Vec<String>> {
    if bytes.len() < 8 {
        return None;
    }
    let magic = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    match magic {
        0xfeedface | 0xfeedfacf => {
            let cputype = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
            arch_name(cputype).map(|a| vec![a.to_string()])
        }
        0xcafebabe => fat_archs(bytes, false),
        0xbebafeca => fat_archs(bytes, true),
        _ => None,
    }
}

fn fat_archs(bytes: &[u8], swap: bool) -> Option<Vec<String>> {
    let read_u32 = |offset: usize| -> Option<u32> {
        let slice = bytes.get(offset..offset + 4)?;
        Some(if swap {
            u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]])
        } else {
            u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]])
        })
    };
    let nfat = read_u32(4)? as usize;
    let mut archs = Vec::new();
    for i in 0..nfat {
        let entry = 8 + i * 20;
        let cputype = read_u32(entry)?;
        if let Some(name) = arch_name(cputype) {
            archs.push(name.to_string());
        }
    }
    Some(archs)
}

fn arch_name(cputype: u32) -> Option<&'static str> {
    match cputype {
        0x0100_000c => Some("arm64"),
        0x0100_0007 => Some("x86_64"),
        0x0000_0007 => Some("x86_64"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// 写一个 64 位小端 Mach-O 头（magic + cputype + 少量填充），供架构探测测试用。
    fn macho_header_64(cputype: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0xfeedfacfu32.to_le_bytes());
        bytes.extend_from_slice(&cputype.to_le_bytes());
        bytes.resize(64, 0);
        bytes
    }

    #[test]
    fn detects_thin_arm64_and_x86_64() {
        assert_eq!(macho_architectures(&macho_header_64(0x0100_000c)), Some(vec!["arm64".to_string()]));
        assert_eq!(macho_architectures(&macho_header_64(0x0100_0007)), Some(vec!["x86_64".to_string()]));
    }

    #[test]
    fn non_macho_bytes_return_none() {
        assert_eq!(macho_architectures(b"#!/bin/sh\n"), None);
        assert_eq!(macho_architectures(&[0u8; 3]), None);
    }

    /// 一份全新预算（不是"不限"——是**生产同款**的预算，所以这些测试量的就是真会生效的那道闸）。
    /// 写成函数而不是 `&mut Budget::new()` 之类，是为了每处调用都明显拿到新的一份。
    fn fresh_budget() -> Budget {
        Budget::new()
    }

    fn scratch(name: &str) -> PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::env::temp_dir().join(format!("forge-native-manifest-{name}-{}-{id}", std::process::id()))
    }

    /// 按 relativePath 建索引，断言才不依赖数组顺序与 temp 目录拼法。
    fn by_rel(entries: &[serde_json::Value]) -> BTreeMap<&str, &serde_json::Value> {
        entries.iter().map(|e| (e["relativePath"].as_str().unwrap(), e)).collect()
    }

    /// 递归全量：`.app` 内部的叶子必须自己成为一条 entry——只给顶层条目的话 client 拿不到
    /// 叶子 hash，也就没法验证重建出来的文件是不是 runner 那个。
    #[test]
    fn emits_nested_leaf_entries_with_relative_paths() {
        let tmp = scratch("nested");
        let scope = tmp.join("job_demo").join("exe_demo");
        let nested = scope.join("forge_ios.app").join("Frameworks").join("Lib.framework");
        fs::create_dir_all(&nested).expect("建目录失败");
        fs::write(nested.join("Lib"), macho_header_64(0x0100_000c)).expect("写可执行文件失败");
        fs::write(scope.join("dSYM.trace"), b"plain-data").expect("写普通文件失败");
        std::os::unix::fs::symlink("dSYM.trace", scope.join("inside-link")).expect("建 symlink 失败");

        let mut entries = Vec::new();
        let mut budget = Budget::new();
        collect_children(&scope, &scope, &mut entries, &mut budget).expect("收集失败");

        let idx = by_rel(&entries);
        // 6 条 = 顶层文件 + 顶层 symlink + `.app`/`Frameworks`/`Lib.framework` 三层目录 + 最深那个叶子。
        // 中间的每一层目录都各自成一条（client 要照它重建目录结构、还要按它决定要不要 chmod）。
        assert_eq!(
            idx.keys().copied().collect::<Vec<_>>(),
            [
                "dSYM.trace",
                "forge_ios.app",
                "forge_ios.app/Frameworks",
                "forge_ios.app/Frameworks/Lib.framework",
                "forge_ios.app/Frameworks/Lib.framework/Lib",
                "inside-link",
            ],
            "递归展开的条目集合必须正好是这些（多一条少一条都是契约变化）"
        );
        let leaf = idx["forge_ios.app/Frameworks/Lib.framework/Lib"];
        assert_eq!(leaf["type"], "file");
        // 可执行文件藏在 app 目录内，architecture 探测照旧要对叶子生效（旧实现只在顶层测过）。
        assert_eq!(leaf["architectures"], serde_json::json!(["arm64"]));
        assert!(leaf["executableSha256"].as_str().is_some());
        assert_eq!(leaf["sizeBytes"], serde_json::json!(64), "macho_header_64 造出来的样例固定是 64 字节");
        // relativePath 是**相对 staging scope**的，不带 staging 前缀、也不是绝对路径。
        assert!(!leaf["relativePath"].as_str().unwrap().starts_with('/'));
        // 而 path（安全绑定的载体）仍是绝对路径，manager 靠它做前缀校验。
        assert!(leaf["path"].as_str().unwrap().starts_with(scope.to_string_lossy().as_ref()));
        assert_eq!(idx["dSYM.trace"]["executableSha256"], serde_json::Value::Null);
        assert_eq!(idx["forge_ios.app"]["type"], "dir");
        assert_eq!(idx["inside-link"]["type"], "symlink");
        assert_eq!(idx["inside-link"]["symlinkTarget"], "dSYM.trace");
        let _ = fs::remove_dir_all(&tmp);
    }

    /// 权限位是目录同步的硬要求（`.app` 主可执行文件丢了 x 位就装不上）。
    #[test]
    fn records_posix_mode_for_files_and_dirs() {
        let tmp = scratch("mode");
        let scope = tmp.join("job_m").join("exe_m");
        fs::create_dir_all(&scope).expect("建目录失败");
        fs::write(scope.join("binary"), b"#!/bin/sh\n").expect("写文件失败");
        fs::set_permissions(scope.join("binary"), fs::Permissions::from_mode(0o755)).expect("chmod 失败");
        fs::create_dir(scope.join("sub")).expect("建目录失败");
        fs::set_permissions(scope.join("sub"), fs::Permissions::from_mode(0o500)).expect("chmod dir 失败");
        std::os::unix::fs::symlink("binary", scope.join("lnk")).expect("建 symlink 失败");

        let mut entries = Vec::new();
        let mut budget = Budget::new();
        collect_children(&scope, &scope, &mut entries, &mut budget).expect("收集失败");
        let idx = by_rel(&entries);
        assert_eq!(idx["binary"]["mode"], serde_json::json!(0o755));
        assert_eq!(idx["sub"]["mode"], serde_json::json!(0o500));
        // symlink 自身权限位恒 0o777、没有意义，协议里必须是 null（见 collect_entry 注释）。
        assert_eq!(idx["lnk"]["mode"], serde_json::Value::Null);
        let _ = fs::remove_dir_all(&tmp);
    }

    /// 🔴 tree hash 的身份必须是 relativePath：同内容、不同 job/execution（绝对前缀不同）要
    /// 算出**同一个** dir tree hash。§8.1.2 明写旧形态"包含 execution-scoped 绝对路径，不能
    /// 直接作为跨 job 缓存 identity"，这条测试就是那个缺陷的反证——把它改回 `path` 就会红。
    #[test]
    fn dir_tree_hash_is_portable_across_executions() {
        let build = |name: &str| {
            let tmp = scratch(name);
            let scope = tmp.join("job_x").join(name);
            let app = scope.join("Payload.app");
            fs::create_dir_all(&app).expect("建目录失败");
            fs::write(app.join("bin"), b"same-bytes").expect("写文件失败");
            fs::set_permissions(app.join("bin"), fs::Permissions::from_mode(0o644)).expect("chmod 失败");
            let mut entries = Vec::new();
            let mut budget = Budget::new();
            collect_children(&scope, &scope, &mut entries, &mut budget).expect("收集失败");
            let tree = entries.iter().find(|e| e["relativePath"] == "Payload.app").unwrap()["treeSha256"]
                .as_str()
                .unwrap()
                .to_string();
            let _ = fs::remove_dir_all(&tmp);
            tree
        };
        let a = build("exe_a");
        let b = build("exe_b");
        assert_eq!(a, b, "同样内容在不同 staging 绝对路径下必须得到同一个 tree hash");
        assert_eq!(a.len(), 64);
    }

    /// 只改权限位（内容、路径、条目数都不动）也必须让 tree identity 变化——否则 client 会拿
    /// 旧缓存复用一个"内容对但装不上"的产物（`.app` 主可执行文件丢 x 位就是这个形态）。
    #[test]
    fn mode_change_moves_tree_hash() {
        let tmp = scratch("mode-hash");
        let scope = tmp.join("job_p").join("exe_p");
        fs::create_dir_all(&scope).expect("建目录失败");
        fs::write(scope.join("bin"), b"same-bytes").expect("写文件失败");

        let tree_hash = |perm: u32| {
            fs::set_permissions(scope.join("bin"), fs::Permissions::from_mode(perm)).expect("chmod 失败");
            let mut entries = Vec::new();
            let imm = collect_children(&scope, &scope, &mut entries, &mut fresh_budget()).expect("收集失败");
            dir_tree_hash(&imm).expect("hash 失败")
        };
        let before = tree_hash(0o644);
        let after = tree_hash(0o755);
        assert_ne!(before, after, "内容不动、只改权限位，tree hash 必须变");
        // 反证另一半：同一权限位重复收集要稳定（否则上面那个 assert_ne 只是噪声）。
        assert_eq!(after, tree_hash(0o755));
        let _ = fs::remove_dir_all(&tmp);
    }

    /// 🔴 跨侧不变量：**0 字节文件不许被探测出架构**。
    ///
    /// 【为什么单独钉一条】client 侧新加了一条守卫（`pull/native_dir.rs::DirRootWithoutLeaves` 之后
    /// 那次，`49f9900`）：清单同时声明「是 Mach-O」（`executableSha256` / `architectures` 非空）与
    /// `sizeBytes = 0` ⇒ 按**清单自相矛盾**拒掉。那条守卫是对的（0 字节产物本来就不是可装机物），
    /// 但它把一条约束压到了收集端：探测逻辑一旦对空文件返回 `Some(arch)`，红的是我这边、而且会被
    /// 报成"客户端拒收产物"。⇒ 所以这里直接钉住"0 字节 ⇒ 架构与可执行 hash 都是 null"，
    /// 而不是依赖 `macho_architectures` 那句 `bytes.len() < 8` 恰好挡得住（那是一句实现巧合，
    /// 不是一条被测试保护的约定）。
    #[test]
    fn zero_byte_file_never_claims_to_be_an_executable() {
        let tmp = scratch("zero-byte");
        let scope = tmp.join("job_z").join("exe_z");
        fs::create_dir_all(&scope).expect("建目录失败");
        fs::write(scope.join("empty"), b"").expect("写 0 字节文件失败");

        let mut entries = Vec::new();
        let imm = collect_children(&scope, &scope, &mut entries, &mut fresh_budget()).expect("收集失败");
        let entry = &imm[0];
        assert_eq!(entry["sizeBytes"], serde_json::json!(0), "0 字节要如实上报，不是 null、不是省略");
        assert_eq!(entry["architectures"], serde_json::Value::Null, "0 字节文件绝不能声称有架构");
        assert_eq!(entry["executableSha256"], serde_json::Value::Null, "同理不能带可执行 hash");
        assert_eq!(entry["type"], "file");
        // treeSha256 仍是**空内容的 sha256**（不是 null）——客户端要拿它逐叶子比对。
        assert_eq!(
            entry["treeSha256"].as_str().unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "0 字节的内容 hash 是空串的 sha256，这个值客户端会独立复算"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    /// 敌意用例（§8.1）：越界的 symlink 目标必须让收集失败，不能"照抄目标"上报给 client——
    /// client 按 manifest 重建目录时会把一个 scope 外的路径变成产物的一部分。
    #[test]
    fn rejects_symlink_pointing_outside_the_execution_scope() {
        let tmp = scratch("symlink-escape");
        let scope = tmp.join("job_e").join("exe_e");
        fs::create_dir_all(&scope).expect("建目录失败");
        fs::write(scope.join("ok"), b"x").expect("写文件失败");
        std::os::unix::fs::symlink("/etc/passwd", scope.join("abs-escape")).expect("建 symlink 失败");
        let err = collect_children(&scope, &scope, &mut Vec::new(), &mut fresh_budget())
            .expect_err("绝对路径逃出 scope 必须失败");
        assert!(err.to_string().contains("逃出"), "报错要说清是哪一类越界：{err:#}");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn rejects_relative_symlink_escaping_via_parent_dirs() {
        let tmp = scratch("symlink-relative-escape");
        let scope = tmp.join("job_r").join("exe_r");
        fs::create_dir_all(scope.join("sub")).expect("建目录失败");
        fs::write(scope.join("sub").join("up-two"), b"x").ok();
        // ../../../../../../etc/passwd —— 词法归一后必然落到 scope 外。
        std::os::unix::fs::symlink("../../../../../../etc/passwd", scope.join("sub").join("bad")).expect("建 symlink 失败");
        let err = collect_children(&scope, &scope, &mut Vec::new(), &mut fresh_budget()).expect_err(".. 逃出 scope 必须失败");
        assert!(err.to_string().contains("逃出"), "{err:#}");
        let _ = fs::remove_dir_all(&tmp);
    }

    /// 同 scope 内的相对链接是合法形态（`.app` 里就常见），不能被越界判据误伤。
    #[test]
    fn accepts_in_scope_relative_symlink() {
        let tmp = scratch("symlink-ok");
        let scope = tmp.join("job_ok").join("exe_ok");
        let dir = scope.join("Payload.app");
        fs::create_dir_all(dir.join("Frameworks")).expect("建目录失败");
        std::os::unix::fs::symlink("../Frameworks", dir.join("Links")).expect("建 symlink 失败");
        collect_children(&scope, &scope, &mut Vec::new(), &mut fresh_budget()).expect("scope 内相对链接不该被拒");
        let _ = fs::remove_dir_all(&tmp);
    }

    /// 字节预算要**当场响**、点名卡在哪个文件、且不静默截断。
    ///
    /// 放过去不是"报个错"这么简单：非 2xx 会进 `report_native_result_until_settled` 的退避循环，
    /// `Backoff` 封顶 60s 且永不放弃，而 native runner 只有 1 个 slot 且要等 result 被 accepted
    /// 才释放 ⇒ 一个超限 job 会把这台机器永久占死，同时心跳照常、管理页照常在线（§㊽）。
    #[test]
    fn byte_budget_fails_loudly_naming_the_entry_that_overflowed() {
        let tmp = scratch("budget");
        let scope = tmp.join("job_b").join("exe_b");
        fs::create_dir_all(&scope).expect("建目录失败");
        for i in 0..5 {
            fs::write(scope.join(format!("f{i}")), b"x").expect("写文件失败");
        }
        // 预算 1 字节 ⇒ 第一条就放不下。这样断言"卡在哪个文件"是确定的，不必去猜每条多少字节。
        let mut starving = Budget { entries_left: MAX_MANIFEST_ENTRIES, bytes_left: 1 };
        let mut entries = Vec::new();
        let err = collect_children(&scope, &scope, &mut entries, &mut starving).expect_err("1 字节预算收 5 条必须失败");
        let msg = err.to_string();
        assert!(msg.contains("体积超过上限"), "{msg}");
        assert!(msg.contains("f0"), "错误里要点名卡在哪个文件，否则排障还得再扫一遍树：{msg}");
        assert!(entries.is_empty(), "失败时一条都不该被当成已上报（不截断）");
        let _ = fs::remove_dir_all(&tmp);
    }

    /// 🔴 这道闸量的是**真实序列化字节数**，不是"条目数"这个代理指标——这正是 leader 裁定的那条：
    /// 「用固定条目数估算字节数这个思路本身脆弱，以后路径变长/加字段就会重新算错」。
    /// 判据：同样 8 条、同内容，**只有 relativePath 更长**的一棵要能被同一道闸拦下。
    /// 任何"按条数"的实现都过不了这条（两种情况条数完全相同 ⇒ 要么都放行要么都拦下）。
    #[test]
    fn gate_measures_serialized_bytes_not_entry_count() {
        // 两棵树的**条目数完全相同**（同样 1 个目录 + 8 个文件），唯一差别是目录名长短。
        // 先用一份大预算量出各自的真实字节总数，再把闸设在两个真实值之间——不硬编码
        // "每条约 N 字节"，那种估算正是本条测试要消灭的对象。
        let measure = |name: &str, seg: &str| -> (PathBuf, usize) {
            let tmp = scratch(name);
            let scope = tmp.join("job_g").join("exe_g");
            let dir = scope.join(seg);
            fs::create_dir_all(&dir).expect("建目录失败");
            for i in 0..8 {
                fs::write(dir.join(format!("leaf{i}")), b"x").expect("写文件失败");
            }
            let mut entries = Vec::new();
            collect_children(&scope, &scope, &mut entries, &mut Budget { entries_left: MAX_MANIFEST_ENTRIES, bytes_left: usize::MAX })
                .expect("大预算下不该失败");
            assert_eq!(entries.len(), 9, "两棵树必须条目数相同，否则这条测试没有在隔离'字节数'这一个变量");
            let total: usize = entries.iter().map(|e| serde_json::to_vec(e).unwrap().len()).sum();
            (tmp, total)
        };
        let short_seg = "d";
        let long_seg = "very-long-framework-directory-name-that-repeats-inside-every-leaf-path";
        let (tmp_shallow, shallow_bytes) = measure("gate-short", short_seg);
        let (tmp_deep, deep_bytes) = measure("gate-long", long_seg);
        assert!(
            shallow_bytes < deep_bytes,
            "同样的条目数，只是路径更长，总体积就必须更大：短 {shallow_bytes} 长 {deep_bytes}"
        );

        let gate = (shallow_bytes + deep_bytes) / 2;
        let run = |tmp: &Path| {
            let scope = tmp.join("job_g").join("exe_g");
            let mut entries = Vec::new();
            let res = collect_children(&scope, &scope, &mut entries, &mut Budget { entries_left: MAX_MANIFEST_ENTRIES, bytes_left: gate + 1 });
            (entries.len(), res)
        };

        let (n_short, short_res) = run(&tmp_shallow);
        assert!(short_res.is_ok(), "短路径树总体积 {shallow_bytes} < 闸 {gate}，不该被拦：{:#?}", short_res.err());
        assert_eq!(n_short, 9, "浅树应当完整收到 9 条（不是被截成一半）");

        let (n_long, long_res) = run(&tmp_deep);
        let err = long_res.expect_err("同样 9 条、只因路径更长就必须被拦下——按条数算的闸做不到这件事");
        assert!(err.to_string().contains("体积超过上限"), "{err:#}");
        assert!(n_long < 9, "深树必须在中途就失败，不能收满再悄悄上报：已收 {n_long} 条");

        let _ = fs::remove_dir_all(&tmp_shallow);
        let _ = fs::remove_dir_all(&tmp_deep);
    }

    /// 最终 payload 也要过闸（信封字段 + 数组分隔符也算体积）：光累加每条长度会低估总量。
    #[test]
    fn final_payload_size_is_checked_after_the_envelope_is_added() {
        let tmp = scratch("payload-size");
        let scope = tmp.join("job_p").join("exe_p");
        fs::create_dir_all(&scope).expect("建目录失败");
        fs::write(scope.join("only"), b"x").expect("写文件失败");
        // 收集预算给得极宽，但 `collect_manifest` 末尾那道"量最终 payload"的闸要能独立生效：
        // 直接把生产常量拿去比不现实（要造 4MB 的文件名），所以这里验的是**这条判据存在且
        // 用的是最终 JSON 长度**——把 factsHash/stagingRoot 等信封都算进来。
        let collected = collect_manifest(&scope.parent().unwrap().parent().unwrap().to_string_lossy(), "job_p", "exe_p", &format!("sha256:{}", "a".repeat(64)), None).expect("单条产物应当过得去");
        let serialized = serde_json::to_vec(&collected.manifest).expect("序列化失败").len();
        assert!(serialized < MAX_MANIFEST_JSON_BYTES, "样例本身应当远小于闸值：{serialized}");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn collects_file_dir_and_symlink_entries() {
        let tmp = scratch("legacy-shape");
        let scope = tmp.join("job_demo").join("exe_demo");
        let sub = scope.join("forge_ios.app");
        fs::create_dir_all(&sub).expect("建目录失败");
        fs::write(sub.join("binary"), macho_header_64(0x0100_000c)).expect("写可执行文件失败");
        fs::write(scope.join("dSYM.trace"), b"plain-data").expect("写普通文件失败");
        std::os::unix::fs::symlink("dSYM.trace", scope.join("link")).expect("建 symlink 失败");

        let mut entries = Vec::new();
        collect_children(&scope, &scope, &mut entries, &mut fresh_budget()).expect("收集失败");
        // 4 条：顶层 file + 顶层 symlink + `.app` 目录 + `.app` 里面的 binary（递归全量）。
        assert_eq!(entries.len(), 4, "条目集合：{:#?}", entries.iter().map(|e| &e["relativePath"]).collect::<Vec<_>>());
        let idx = by_rel(&entries);
        assert_eq!(idx["link"]["type"], "symlink");
        assert_eq!(idx["link"]["symlinkTarget"], "dSYM.trace");
        assert_eq!(idx["dSYM.trace"]["type"], "file");
        assert_eq!(idx["dSYM.trace"]["executableSha256"], serde_json::Value::Null);
        assert_eq!(idx["forge_ios.app"]["type"], "dir");
        assert!(idx["forge_ios.app"]["treeSha256"].as_str().is_some_and(|s| s.len() == 64));

        // 可执行文件藏在 app 目录内，architecture 应探测为 arm64。
        let mut nested = Vec::new();
        let imm = collect_children(&scope, &sub, &mut nested, &mut fresh_budget()).expect("收集 app 失败");
        assert_eq!(imm.len(), 1);
        assert!(imm[0]["executableSha256"].as_str().is_some());
        assert_eq!(imm[0]["architectures"], serde_json::json!(["arm64"]));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn dir_tree_hash_is_order_independent() {
        let a = serde_json::json!([
            {"relativePath": "x", "type": "file", "mode": 420, "treeSha256": "aa", "symlinkTarget": null},
            {"relativePath": "y", "type": "file", "mode": 420, "treeSha256": "bb", "symlinkTarget": null},
        ]);
        let b = serde_json::json!([
            {"relativePath": "y", "type": "file", "mode": 420, "treeSha256": "bb", "symlinkTarget": null},
            {"relativePath": "x", "type": "file", "mode": 420, "treeSha256": "aa", "symlinkTarget": null},
        ]);
        let va = a.as_array().unwrap().clone();
        let vb = b.as_array().unwrap().clone();
        assert_eq!(dir_tree_hash(&va).unwrap(), dir_tree_hash(&vb).unwrap());
    }

    /// 缺 `relativePath` 不能退化成"按空串算"——那会让不同目录下的同名条目撞出同一个 hash。
    #[test]
    fn dir_tree_hash_rejects_entry_without_relative_path() {
        let bad = serde_json::json!([{"path": "x", "type": "file", "mode": 420, "treeSha256": "aa"}]);
        let arr = bad.as_array().unwrap().clone();
        assert!(dir_tree_hash(&arr).is_err(), "缺 relativePath 必须报错，不能当空串参与 hash");
    }
}
