//! changeset 的应用：staging + 逐文件 rename（docs/runner/04「changeset 的应用」）。
//! 这个模块只做"落盘"，不做 HTTP/multipart 解析——那是 `api/sync.rs` 的事，`apply_blocking`
//! 拿到的已经是解好的 `ChangesetMeta`（forge-proto 生成类型，协议真相源，不手写）+ tar 原始
//! 字节。
//!
//! 🔴 **2026-09-08 撤销了 ≤v0.10.0 client 的 wire 兼容层**（曾经在这个模块里，
//! `normalize_legacy_changeset_meta`/`parse_changeset_meta_compat`/
//! `decode_changeset_meta_then_bytes` 三个函数，commit `de6b24b`..`c69ffbf` 一段完整
//! 实现+多轮复核）——**用户明确拍板不做兼容，走强制升级**："不用做兼容，我记得 client
//! 是有强制升级逻辑的，我们不考虑即可，他们有问题会找我的"。旧 client 现在撞
//! `ChangesetMeta` 缺 `kind` 字段会得到 `missing field kind`（`api/sync.rs`/
//! `network/dispatch.rs` 两个入口都是直接调生成类型的严格 `Deserialize`，不再有任何
//! 归一化步骤），错误信息本身不会提示"请升级"——**这是已知的、故意接受的用户体验**，
//! 对应的动作是让用户跑 `forge update`（`cli/update.rs`，client 能自己连 manager 升级），
//! 不是在这里加兼容代码。🔴 **截至撤销时，client 侧没有版本检查会拒绝旧版本、manager
//! 侧也不会拦截旧 client 的请求**（`pull-observations` 只记录 `clientVersion`，不做
//! 强制），所以"用户会撞到这个错误码然后来问"是当前真实的、唯一的兜底路径，不是
//! 一个理论上的选项。
//!
//! 【两条硬约束，reviewer 读透三篇设计文档抠出来的，不是我自己加的】
//! 1. **tar 内文件顺序必须跟 `meta.upserts` 顺序完全一致**——docs/runner/04:49-81 的应用
//!    伪代码是 `archive.entries()?.zip(&meta.upserts)`，直接按位置配对，没有按路径查找的
//!    容错。按路径查找看起来更健壮，实际是偏离协议：sha256 校验发生在写入阶段，如果两个
//!    文件大小凑巧一致、顺序错位又没触发 sha256 不匹配，会静默把内容写进错误的文件，
//!    响应仍然是 200。这里严格用 `zip()`，不做路径匹配，且下面的实现里专门写了一段
//!    "长度先对齐"的检查，防止两个数组长度不同时 `zip()` 悄悄截断更长的那个。
//! 2. **manifest 必须最后写**——staging 目录 → 逐文件 rename → manifest 最后写
//!    （原子性方案见文件顶部引用的文档）。顺序颠倒会破坏"崩溃后只会漏宣告，不会假宣告"
//!    这条性质：manifest 若先写，崩溃后它会声称文件已同步而磁盘上没有，且下次版本号比对
//!    会认为不需要重传——一个会自我固化的错误状态。

use std::path::Path;

use anyhow::Context;
use forge_proto::generated::changeset_meta::{ChangesetMeta, ChangesetMetaUpsertsItem};
use sha2::{Digest, Sha256};

use super::fsmeta::{is_safe_mode, is_symlink_target_within_workspace, sanitize_relative, set_mode, set_mtime, validate_entry_path};
use super::manifest::{Entry, Manifest};

/// `ChangesetMetaUpsertsItem` 两个变体都有 `path` 字段，但作为 enum 不能直接 `.path`
/// 取——把"取 path"这个动作收在一个地方（跟 client 侧 `sync::manifest::remote_entry_path`
/// 同一个理由）。
fn upsert_path(u: &ChangesetMetaUpsertsItem) -> &str {
    match u {
        ChangesetMetaUpsertsItem::File { path, .. } => path,
        ChangesetMetaUpsertsItem::Symlink { path, .. } => path,
    }
}

#[derive(Debug)]
pub enum ApplyError {
    VersionMismatch { current: u64 },
    /// docs/runner/04「422 HASH_MISMATCH（响应附出错 path 列表，client 重推）」。
    HashMismatch { paths: Vec<String> },
    /// docs/runner/01「拒绝 setuid/setgid/sticky」。
    UnsafeMode { path: String, mode: i64 },
    /// tar slip / 越界路径（`..`、绝对路径）——协议没有专门给这个分支单独的 code，
    /// 复用 `422`（跟 HASH_MISMATCH 同一个状态码语义："这批内容有问题，不可重试同一份"）。
    /// **同时覆盖两类逃逸**：条目自己的路径越界（原有语义），以及 symlink 的目标解析后
    /// 会落在 workspace 外（docs/design/26 阶段 2 任务 1 新增，`path` 字段是那条 symlink
    /// 自己的路径，不是它的目标——两者都算"这批内容有问题"，不新开一个变体）。
    PathEscape { path: String },
    ExcludedPath { path: String },
    /// tar 里的条目数跟 `meta.upserts` 长度对不上——这正是【硬约束 1】要防的那类偏差，
    /// 提前在这里截断掉，不依赖 `zip()` 的静默截断行为。
    EntryCountMismatch { expected: usize, actual: usize },
    /// staging 槽位（`.staging`）既删不掉也挪不走——与 full 的 `.incoming` / `.old` 同一族，
    /// 同一个判据（见 `super::clear_or_rotate_scratch`）。单列变体而不是塞进 `Io` 的理由跟
    /// `full::ApplyError::Scratch` 一字不差：**这条需要人上机器处理，路径必须送到用户面前**。
    Scratch(super::ScratchBlocked),
    Io(anyhow::Error),
}

pub struct ApplyOutcome {
    pub new_version: u64,
    /// #52：这次 upserts 里，应用前 manifest 还没有这个路径的——即"新增"。跟 `modified`
    /// 一起是 `meta.upserts` 按"旧 manifest 是否已经有这个路径"切出来的两个子集，`ChangesetMeta`
    /// 本身不区分这两种（协议只有一个 `upserts` 数组），区分靠这里在应用前读一次旧 manifest。
    pub added: Vec<String>,
    /// #52：这次 upserts 里，应用前 manifest 已经有这个路径的——即"修改"。
    pub modified: Vec<String>,
}

/// 【调用前提】必须已经持有 `ws.sync_lock`——本函数不加锁，串行化由调用方
/// （`api/sync.rs`）负责，docs/runner/04「串行化：每 workspace 一把锁，先于一切」。
///
/// 整段落盘逻辑是同步 IO（tar 解包、sha256、chmod、rename 全部走 `std::fs`），
/// 调用方要负责包一层 `spawn_blocking`——这里不自己 spawn，因为它已经假设自己跑在
/// 一个允许阻塞的上下文里，重复包一层没有意义。
///
/// `owner`：落盘内容的目标属主（docs/runner/01「workspace 所有权」）。staging 里新建的
/// 文件/目录在校验全部通过后统一 `chown_tree`，rename 进 `src/` 时属主随之带走；`src/`
/// 下新建的父目录链由 `create_dir_all_owned` 逐级 chown。
pub fn apply_blocking(
    ws_dir: &Path,
    meta: &ChangesetMeta,
    tar_reader: impl std::io::Read,
    exclude: &globset::GlobSet,
    owner: &crate::ownership::WorkspaceOwner,
) -> Result<ApplyOutcome, ApplyError> {
    let manifest = Manifest::load_sync(ws_dir).map_err(ApplyError::Io)?;
    if manifest.version != meta.base_version {
        return Err(ApplyError::VersionMismatch { current: manifest.version });
    }

    // 校验全部在动磁盘之前做完——路径安全、exclude、mode 三类问题都不该在写了一半之后
    // 才发现（docs/runner/04 的崩溃窗口分析把"校验"和"写入"分成了两个阶段，这里对齐）。
    for u in &meta.upserts {
        let path = upsert_path(u);
        validate_entry_path(path).map_err(|_| ApplyError::PathEscape { path: path.to_string() })?;
        if exclude.is_match(path) {
            return Err(ApplyError::ExcludedPath { path: path.to_string() });
        }
        match u {
            ChangesetMetaUpsertsItem::File { mode, .. } => {
                // mode 的协议 schema 声明了 0..=511（0o777）的范围，但 typify 只对字符串
                // pattern 生成校验 newtype，数字范围约束不落进生成的 Rust 类型
                // （`mode: i64` 是裸类型）——这里必须自己补上运行时校验，不能指望协议层
                // 已经挡住（docs/runner/01「★ B7-a」BLOCKER 级要求：拒绝 setuid/setgid/
                // sticky，且这不是"信任 client 会守规矩"的地方）。
                if !is_safe_mode(*mode) {
                    return Err(ApplyError::UnsafeMode { path: path.to_string(), mode: *mode });
                }
            }
            ChangesetMetaUpsertsItem::Symlink { link_target, .. } => {
                // docs/design/26 阶段 2 任务 1：symlink 的目标是真实的路径穿越面——
                // 一个恶意/错误的 target 可以指向 workspace 外的任意路径。
                if !is_symlink_target_within_workspace(path, link_target) {
                    return Err(ApplyError::PathEscape { path: path.to_string() });
                }
            }
        }
    }
    for path in &meta.deletes {
        validate_entry_path(path).map_err(|_| ApplyError::PathEscape { path: path.clone() })?;
    }

    // 【硬约束 1 的具体落实，且是这次实现踩过的真坑，记录下来】docs/runner/04:58 的伪代码
    // `archive.entries()?.zip(&meta.upserts)` 是在同一个 `for` 循环体内当场读——**不能先
    // `.collect()` 成 `Vec<Entry>` 再事后 `zip`**：`tar` crate 的 `Entries` 迭代器在
    // `.next()` 时会顺带把上一个 entry 未读完的内容"跳过"（这样下一个 entry 才能对齐到
    // 正确的字节偏移），如果先把所有 entry 收集进 Vec 而不立刻读内容，collect 过程本身就
    // 会把每个 entry 的读游标"跳"到了各自 entry 结束之后的位置——事后再从 Vec 里取出来读，
    // 读到的是已经跳过之后的位置（往往落进结尾的全零 padding 块），内容长度可能凑巧对（都
    // 是声明的 size），但字节全是 `\0`，sha256 因此稳定不匹配。**这正是本文件头「硬约束 1」
    // 想防的那类偏差的一个变种**：不是顺序错位，是"看起来在正确的位置、实际读到垃圾数据"，
    // 而且不会被 tar crate 自己报错——完全静默。修法：直接对 `entries()` 的迭代器
    // `zip()`，在同一个 `for` 循环体内当场读，不经过中间的 `Vec`。
    //
    // 🔴 **symlink 类型的 upsert 不占用 tar 流的位置**（docs/design/26 阶段 2 任务 1）：
    // 它的"内容"是 `link_target` 这个短字符串，直接摊在 meta JSON 里，client 侧
    // `sync::changeset::build` 打包时就没有把它写进 tar——这里的硬约束 1（tar 顺序对齐
    // meta.upserts 顺序）因此收窄成"tar 顺序对齐 **file 类型** upserts 的顺序"，不是全部
    // upserts。`file_upserts` 是这批 file 变体的引用，保持在 `meta.upserts` 里的原始相对
    // 顺序（`.filter()` 不改变顺序）。
    let mut archive = tar::Archive::new(tar_reader);
    let entries = archive.entries().map_err(|e| ApplyError::Io(e.into()))?;

    let staging = ws_dir.join(".staging");
    // 🔴 原来这里**不清空**，直接 create_dir_all，靠"逐文件覆盖"消化残留。下面 ① 失败分支的
    // 注释也写着"下次同一份 changeset 重推会覆盖 staging 里的半成品"——那句只对**路径形状
    // 没变**的情况成立：上一次留下 `staging/a/b` 是**目录**、这一次同一路径要写成**文件**时，
    // `File::create` 直接 EISDIR，而这条 changeset 未必跟上次相同。跟 full 清 `.incoming`
    // 一样先腾槽位，删不动就整棵挪走（同一族、同一个 helper，不发明第二种形态）。
    super::clear_or_rotate_scratch(&staging).map_err(ApplyError::Scratch)?;
    owner.create_dir_all_owned(&staging).map_err(|e| ApplyError::Io(e.into()))?;

    let file_upserts: Vec<&ChangesetMetaUpsertsItem> = meta.upserts.iter().filter(|u| matches!(u, ChangesetMetaUpsertsItem::File { .. })).collect();

    // ① 全部内容先落 staging，边写边算 sha256——docs/runner/04 步骤①。用 `enumerate()`
    // 而不是直接 `zip()` 是为了在循环体内精确统计"tar 实际给了几个 entry"，从而能在循环
    // 结束后报出准确的 EntryCountMismatch（`zip()` 本身会在两个迭代器长度不同时静默截断
    // 到较短的那个，不看 `enumerate()` 单独计数的话就分辨不出"两边一样长"和"tar 更长但被
    // zip 截断了"这两种情况）。
    let mut hash_mismatches = Vec::new();
    let mut tar_entry_count = 0usize;
    for (i, entry) in entries.enumerate() {
        tar_entry_count += 1;
        let mut entry = entry.map_err(|e| ApplyError::Io(e.into()))?;
        let Some(ChangesetMetaUpsertsItem::File { path, sha256, .. }) = file_upserts.get(i).copied() else {
            // tar 比 file_upserts 多——继续数完剩下的 entry（为了报准确的 actual 数字），
            // 但不再落盘任何内容，避免处理"没有对应 meta 描述"的数据。
            continue;
        };
        let tmp = staging.join(sanitize_relative(path));
        if let Some(parent) = tmp.parent() {
            owner.create_dir_all_owned(parent).map_err(|e| ApplyError::Io(e.into()))?;
        }
        let mut hasher = Sha256::new();
        let mut file = std::fs::File::create(&tmp).map_err(|e| ApplyError::Io(e.into()))?;
        std::io::copy(&mut TeeRead { inner: &mut entry, hasher: &mut hasher }, &mut file).map_err(|e| ApplyError::Io(e.into()))?;
        let got = hex::encode(hasher.finalize());
        if got != sha256.as_str() {
            hash_mismatches.push(path.to_string());
        }
    }
    if tar_entry_count != file_upserts.len() {
        return Err(ApplyError::EntryCountMismatch { expected: file_upserts.len(), actual: tar_entry_count });
    }

    // symlink 类型的 upsert 直接在 staging 里建出对应的链接——不经过 tar，`link_target`
    // 已经在上面的校验阶段确认过不会逃出 workspace。
    for u in &meta.upserts {
        if let ChangesetMetaUpsertsItem::Symlink { path, link_target } = u {
            let tmp = staging.join(sanitize_relative(path));
            if let Some(parent) = tmp.parent() {
                owner.create_dir_all_owned(parent).map_err(|e| ApplyError::Io(e.into()))?;
            }
            // staging 每次都是从 `clear_or_rotate_scratch` 清空后重建的全新目录，这个
            // 路径不可能已经存在——不需要先 remove 再 symlink。
            std::os::unix::fs::symlink(&**link_target, &tmp)
                .with_context(|| format!("在 staging 创建符号链接失败: {} -> {}", tmp.display(), &**link_target))
                .map_err(ApplyError::Io)?;
        }
    }

    if !hash_mismatches.is_empty() {
        // 校验没全部通过——staging 残留，不动 src/，不写 manifest（②③都不做）。
        // 残留留在这里是可接受的：下一次请求进来时会先 `clear_or_rotate_scratch(.staging)`
        // 腾槽位（2026-09-04 补的，见函数开头那条 🔴 注释）——**原来"下次重推会覆盖半成品"
        // 那句只对路径形状没变的情况成立**，路径从目录变文件时会直接 EISDIR。进程重启时的
        // .staging 清理仍是启动逻辑的事，这里不负责（docs/runner/04「①中崩：staging 残留
        // （启动时清理 .staging）」）。
        return Err(ApplyError::HashMismatch { paths: hash_mismatches });
    }

    // 校验全部通过，staging 的内容马上要 rename 进 src/——chown 必须发生在 rename **之前**
    // （rename 之后文件已经在 src/ 里，届时再逐个 chown 要重新枚举一遍；在 staging 上一次性
    // chown_tree，属主随 rename 原样带走）。staging 是这次全新写入的，chown_tree 的代价
    // 与本次 changeset 的文件数成正比，不随 workspace 总规模增长。
    owner.chown_tree(&staging).map_err(ApplyError::Io)?;

    // #52：在旧 manifest 被 move 进 `new_manifest`（下面）之前，先按"应用前 manifest 是否
    // 已经有这个路径"把 upserts 切成 added/modified 两份——`ChangesetMeta` 协议本身不区分
    // 这两种（只有一个 `upserts` 数组），这是这次实现在这一步现算出来的，不是协议自带的。
    //
    // 【reviewer 发现的真实 bug，这里是修复点】同一个路径理论上可能同时出现在 `upserts`
    // 和 `deletes` 里——协议没有禁止这种请求，下面②的处理顺序是"先应用全部 upserts，
    // 再应用全部 deletes"，所以最终磁盘/manifest 上的真实结果是"delete 赢"（这个路径
    // 根本不存在）。如果这里只看 upserts 就把它计入 added/modified，会把一个实际上被删除
    // 的路径报告成"新增/修改"——这不是"信息不全"，是主动给错答案（跟 team-lead 反复强调的
    // "没有新同步不能显示旧列表"是同一类正确性问题）。修法：跳过任何同时出现在 `deletes`
    // 里的 upsert 路径，只让它出现在 `deletes` 列表里。
    let delete_set: std::collections::HashSet<&str> = meta.deletes.iter().map(|s| s.as_str()).collect();
    let mut added = Vec::new();
    let mut modified = Vec::new();
    for want in &meta.upserts {
        let path = upsert_path(want);
        if delete_set.contains(path) {
            continue;
        }
        if manifest.entries.contains_key(path) {
            modified.push(path.to_string());
        } else {
            added.push(path.to_string());
        }
    }

    // ② 校验全部通过后才动 src/：rename 覆盖 + 删除——docs/runner/04 步骤②。
    let src = ws_dir.join("src");
    let mut new_manifest = manifest;
    for want in &meta.upserts {
        let path = upsert_path(want);
        let rel = sanitize_relative(path);
        let dst = src.join(&rel);
        if let Some(parent) = dst.parent() {
            owner.create_dir_all_owned(parent).map_err(|e| ApplyError::Io(e.into()))?;
        }
        std::fs::rename(staging.join(&rel), &dst)
            .with_context(|| format!("rename {} → {} 失败（changeset 第 ② 步逐文件落位）", staging.join(&rel).display(), dst.display()))
            .map_err(ApplyError::Io)?;
        // 🔴 File/Symlink 在这一步分叉（docs/design/26 阶段 2 任务 1）：symlink 没有独立的
        // mtime/mode 语义——POSIX 上大多数系统的符号链接权限位被内核忽略、`lchmod` 也不是
        // 到处都有，协议里 Symlink 变体本身也没有 mtime/mode 字段，不是这里漏设，是没有
        // 可设的东西。
        match want {
            ChangesetMetaUpsertsItem::File { mtime_ms, mode, size, sha256, .. } => {
                // 🔴 **这两行是一条【跨端约定】的承重墙，不是本地实现细节**（2026-09-16 起有测试
                // 钉住）：client 侧 `gitlocal::status::classify_git_ignorant` 判"git 一无所知的
                // 未跟踪文件要不要重传"，比的就是 runner manifest 里这一份 `mtime_ms`。
                // 「照抄值进 manifest」与「真的把磁盘 mtime 设成它」**两件事都要做**——少了后
                // 者，一次 rules hash 变化（`rebuild_from_disk` 从磁盘重建 manifest）就会让两端
                // 重新对不上；少了前者则当场就错。**改这里之前先看**
                // `mod mtime_premise_tests`（文件末尾），那里有这条约定被依赖的完整链路与三条断言。
                set_mtime(&dst, *mtime_ms).map_err(ApplyError::Io)?;
                // chmod 显式设置——不能指望 tar 解包出来的权限位或 umask 碰巧对
                // （docs/runner/01「落盘后显式 chmod」）。
                set_mode(&dst, *mode as u32).map_err(ApplyError::Io)?;
                new_manifest.entries.insert(
                    path.to_string(),
                    Entry::File { mtime_ms: *mtime_ms as i64, size: *size, mode: *mode as u32, sha256: Some(sha256.to_string()) },
                );
            }
            ChangesetMetaUpsertsItem::Symlink { link_target, .. } => {
                new_manifest.entries.insert(path.to_string(), Entry::Symlink { link_target: link_target.to_string() });
            }
        }
    }
    for path in &meta.deletes {
        let target = src.join(sanitize_relative(path));
        // B2/design-43 REQ-05：删除失败必须向上返回，不得 `let _ =` 吞掉后放行 reserve/ready。
        // 正常不存在视为已达成目标（幂等）；其余 IO 错误（权限、目录顶替等）必须失败。
        match std::fs::remove_file(&target) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(ApplyError::Io(anyhow::anyhow!("删除 {path} 失败: {err}"))),
        }
        new_manifest.entries.remove(path);
    }
    prune_empty_dirs(&src, meta.deletes.iter().map(|s| s.as_str()));

    // ③ version 推进 + manifest 原子落盘——docs/runner/04 步骤③，**必须是这个函数里最后
    // 一次写盘动作**（硬约束 2）。
    new_manifest.version += 1;
    new_manifest.store_sync(ws_dir, owner).map_err(ApplyError::Io)?;
    // 本次已经成功，清理 staging 失败绝不能把成功翻成失败；但也不能再 `let _ =` 丢掉——
    // 腾不出来时 helper 自己会 WARN 出路径。
    if let Err(err) = super::clear_or_rotate_scratch(&staging) {
        tracing::warn!(path = %staging.display(), error = %err, "changeset 已成功，但 .staging 残留清不掉（不影响本次结果）");
    }

    Ok(ApplyOutcome { new_version: new_manifest.version, added, modified })
}

/// 删空目录，尽力而为（docs/runner/04「prune_empty_dirs(ws.src(), &meta.deletes)：删空目录
/// （尽力而为）」）。【这批明确实现，不留空函数】team-lead 点名过"这种措辞在本项目历史上
/// 出现过变成完全没做的情况"——所以这里是真的会遍历 deletes 涉及到的父目录链，逐级尝试
/// `remove_dir`（非空会失败，忽略错误即是"尽力而为"的字面含义，不是"什么都不干"）。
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
                Err(_) => break, // 非空、不存在、或没权限——都算"这级删不掉"，停止往上尝试
            }
        }
    }
}

struct TeeRead<'a, R, H> {
    inner: &'a mut R,
    hasher: &'a mut H,
}

impl<R: std::io::Read, H: Digest> std::io::Read for TeeRead<'_, R, H> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }
}

mod hex {
    pub fn encode(bytes: impl AsRef<[u8]>) -> String {
        bytes.as_ref().iter().map(|b| format!("{b:02x}")).collect()
    }
}

#[cfg(test)]
mod framing_tests {
    //! `forge_proto::framing::decode_meta_then_bytes` 是 `network/dispatch.rs`（Iroh 数据面）
    //! 读 changeset body 用的泛型 framing 工具，这里钉住它的完整性校验语义（长度前缀声明的
    //! 长度超过实际 body 时必须报框架层错误，不能被后续 JSON 反序列化的宽容悄悄放过）。
    //!
    //! 🔴 **2026-09-08**：本模块曾是 fix②（≤v0.10.0 client wire 兼容层）的单测模块
    //! `compat_tests`，含 `parse_changeset_meta_compat`/`decode_changeset_meta_then_bytes`/
    //! `normalize_legacy_changeset_meta` 三个函数及配套的等价类穷举测试（`kind` 值域、
    //! `upserts`/upsert 条目/顶层字段的 JSON 类型域）。用户拍板不做兼容（见本文件顶部模块
    //! 文档），三个函数连同专属测试一并删除；只留住这一条不依赖它们、纯测 framing 层本身的
    //! 反证。
    //!
    //! **TODO（已判断迁移成本过高，暂不做，先记账）**：那批等价类穷举测试测的其实是
    //! `ChangesetMeta` 生成类型自身的 `Deserialize` 行为（错误信息稳定性 + JSON 类型域
    //! 覆盖），跟这次删除的兼容逻辑本身无关，仍有潜在价值，但没有现成落点——
    //! `forge-proto/tests/semantics.rs` 是这类协议级测试的自然归宿，但它的约定是
    //! fixture-manifest 驱动（`common::{fixtures_root, load_fixture_value, load_manifest}`），
    //! 不接受内联 `serde_json::json!()` 字面量，要迁移得先为每条用例新增 fixture 文件——
    //! 成本明显高于顺手一删。如果以后需要给 `ChangesetMeta` 补错误信息稳定性/JSON 类型域
    //! 测试，去 `forge-proto/tests/semantics.rs` 按它的 fixture 约定补，不要在这里重开一个
    //! ad-hoc 测试模块。

    use super::*;

    /// 反证：真正损坏的 framing（长度前缀声明的长度超过 body 剩余字节）必须报框架层的错误。
    #[test]
    fn decode_meta_then_bytes_rejects_truncated_frame() {
        let mut body = Vec::new();
        body.extend_from_slice(&100u32.to_be_bytes()); // 声明 100 字节，但下面只给 4 字节
        body.extend_from_slice(b"{}{}");

        let err = forge_proto::framing::decode_meta_then_bytes::<ChangesetMeta>(&body).expect_err("声明长度超过实际 body，应该报错");
        assert!(matches!(err, forge_proto::framing::MetaThenBytesError::MetaTooLong { .. }), "实际: {err:?}");
    }
}

/// 🔴 **跨端约定的永久回归用例（2026-09-16）**——钉住 client 侧 ②（未跟踪文件不再无条件重传）
/// 所依赖的那条**跨端前提**：**应用一份 changeset 之后，runner 的 manifest 必须记下 client
/// 发来的那个 `mtime_ms`**（本文件 `apply_blocking` ② 步骤里 `set_mtime` 与紧随其后的
/// `Entry::File { mtime_ms: *mtime_ms as i64, .. }` 那两行）。
///
/// 【这条前提在哪儿被依赖】client 侧 `gitlocal::status::classify_git_ignorant`
/// （`crates/forge-client/src/gitlocal/status.rs`）决定一个 **git 一无所知的未跟踪文件**要不要
/// 重传时，判据正是 `entry_matches(remote, local)` 比 `mode + mtime_ms + size`，而 `remote` 那
/// 一侧的 `mtime_ms` **全部来自这里**（`services/sync.rs` 的 on-disk → wire 转换原样透传，
/// 只有 `.max(0) as u64` 这一道）。一旦 runner 不再回写 client 的 mtime，"没改过的未跟踪
/// 文件"每次都会被判成不一致 ⇒ 退回"每次重传"——**症状与 ② 修掉的那个缺陷一模一样，只是
/// 换了成因，而且不会有任何报错**。
///
/// 【为什么它此前是"只有约定、没有机制"】这条前提的全部依据就是生产路径上相邻的那两行，
/// 本次之前**没有任何测试钉住它**（§109 判据②：改掉它，不会响）。两边的测试都成立、
/// 接缝上却是空的：
/// - client 侧 `untracked_file_matching_remote_is_not_re_sent` 是**手工构造**两边账本的，
///   runner 行为一变它照样绿（§107 假绿家族：被验证的是"判据的接线"，不是"对端真的回写");
/// - `sync/manifest.rs` 自己的测试又全部是"给定一个 mtime，断言比对/序列化结果"。
///
/// 【为什么输入必须来自真实的 client build，不能手写一份 meta】（§74；也是 `full.rs`
/// 那条 mtime 收敛回归用例的同一条理由——它为此专门给 `Cargo.toml` 加了
/// `[dev-dependencies] forge-client`）实验输入自己构造、跟生产输入不是一回事，很容易给出一个
/// "看着过了、其实没测到真实场景"的假绿灯。`meta.upserts[].mtime_ms` 的真实来源是
/// `forge_client::sync::changeset::build` 从 `LocalManifest`（由 walk 磁盘元数据得来）里取的
/// 值 ⇒ 这里走**完整真实链路**：真文件 + 真 `build_local_with_materialization` + 真
/// `changeset::build` → 把它产出的 `meta` 与 `tar_spool` 原样喂给 `apply_blocking`。
///
/// 【三条断言，缺一不可（§㊸ 自查：有没有一个更笨的实现也能通过？）】
/// 1. manifest 记的就是 client 发来的那个值——"改成记 `0` / 记 `now()` / 削平成整秒"
///    全都过不了这一条；
/// 2. **磁盘上的 mtime 也是毫秒精度**——只断言 ① 的话，一个"把值照抄进 manifest、
///    但根本不调 `set_mtime`"的实现照样绿，而那是条真实的退化路径：`rebuild_from_disk`
///    （rules hash 变化时走的那条，`services/sync.rs`）是**从磁盘重新读 mtime** 重建
///    manifest 的 ⇒ 少了这一步，一次规则变更之后两端就重新对不上；
/// 3. `rebuild_from_disk` 重建出来的 manifest 与 ① 的值一致——把 ② 的后果直接摆在判据上，
///    它也是"规则变更之后这条约定仍然成立"的唯一证据。
///    ⚠️ 与 ① 的一个已知差异：`rebuild_from_disk` 不填 `sha256`（该字段是惰性的，只在
///    被推送过的条目上才有），而 changeset 应用时会填。`entry_matches` 只比
///    `mode / mtime_ms / size`，所以这个差异对这条约定无影响——这恰恰是 ③ 值得单列的理由：
///    它证明的是"换了 manifest 的来源，那三个**参与比对**的字段仍然一致"。
///
/// ⚠️ 断言 2/3 依赖文件系统支持毫秒以上精度（APFS / ext4 / tmpfs 都支持）。**不是**把判据
/// 放宽成"秒级即可"的理由——放宽之后"毫秒被削平"这个真实退化形态就再也拦不住了；真在某个
/// 精度不足的文件系统上跑红，应当在那里改用更低精度的常量，而不是删掉精度本身。
#[cfg(test)]
mod mtime_premise_tests {
    use super::*;

    /// 取一个**带非零毫秒、且超出 `u32` 表示范围**的值：前者让"削平成整秒"暴露，后者让
    /// 任何 `i32/u32` 截断暴露。
    const PRECISE_MTIME_MS: u64 = 1_788_402_929_337;

    fn set_disk_mtime(path: &Path, mtime_ms: u64) {
        let file = std::fs::OpenOptions::new().write(true).open(path).expect("以可写方式打开源文件失败");
        file.set_times(std::fs::FileTimes::new().set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_millis(mtime_ms)))
            .expect("设置源文件 mtime 失败");
    }

    fn disk_mtime_ms(path: &Path) -> u64 {
        std::fs::metadata(path)
            .expect("读取文件元数据失败")
            .modified()
            .expect("该文件应当有 mtime")
            .duration_since(std::time::UNIX_EPOCH)
            .expect("mtime 应当晚于 UNIX_EPOCH")
            .as_millis() as u64
    }

    #[test]
    fn applied_changeset_records_the_clients_mtime_ms_verbatim_and_survives_a_manifest_rebuild() {
        // ── client 侧：真工程目录 + 真 build_local + 真 changeset::build ─────────────────
        let project_root = std::env::temp_dir().join(format!("forge-runner-test-changeset-mtime-src-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&project_root);
        std::fs::create_dir_all(&project_root).unwrap();
        let source_file = project_root.join("untracked.txt");
        std::fs::write(&source_file, b"content").unwrap();
        set_disk_mtime(&source_file, PRECISE_MTIME_MS);

        let exclude = globset::GlobSetBuilder::new().build().unwrap();
        let local = forge_client::sync::manifest::build_local_with_materialization(&project_root, &exclude, 1024 * 1024).expect("真实 build_local 不应失败");

        // 前置事实先单独断言一遍（§㊺：只打结论的探针坏了也看不出来）——输入本身不是这个
        // 精确值的话，下面三条断言测的就是别的东西。
        let local_mtime_ms = match local.entries.get("untracked.txt") {
            Some(forge_client::sync::manifest::LocalEntry::File { mtime_ms, .. }) => *mtime_ms,
            other => panic!("untracked.txt 应该被记成 File 条目，实际: {other:?}"),
        };
        assert_eq!(local_mtime_ms, PRECISE_MTIME_MS, "前置事实：client 从磁盘元数据拿到的 mtime 必须就是这个带毫秒的值");

        let diff = forge_client::sync::manifest::ManifestDiff { upserts: vec!["untracked.txt".to_string()], deletes: vec![] };
        let build = forge_client::sync::changeset::build(&project_root, &local, &diff, 0).expect("真实 changeset::build 不应失败");
        let ChangesetMetaUpsertsItem::File { mtime_ms: sent_mtime_ms, .. } = &build.meta.upserts[0] else {
            panic!("这条用例只推普通文件，不该出现 Symlink 变体: {:?}", build.meta.upserts[0]);
        };
        assert_eq!(*sent_mtime_ms, PRECISE_MTIME_MS, "前置事实：client 真的把这个 mtime 放进了 meta（否则下面测的是别的东西）");

        // ── runner 侧：把真实的 meta + tar 原样喂给 apply_blocking ─────────────────────
        let ws_dir = std::env::temp_dir().join(format!("forge-runner-test-changeset-mtime-ws-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws_dir);
        std::fs::create_dir_all(ws_dir.join("src")).unwrap();

        let tar = std::fs::File::open(build.tar_spool.path()).expect("打开 changeset tar 产物失败");
        // `ApplyOutcome` 没有 `Debug`（生产类型，不为了让测试好写就给它加 derive），所以这里
        // 显式分流、只让错误路径带信息。
        let outcome = match apply_blocking(&ws_dir, &build.meta, tar, &exclude, &crate::ownership::WorkspaceOwner::default()) {
            Ok(outcome) => outcome,
            Err(err) => panic!("真实 changeset 不该应用失败: {err:?}"),
        };
        assert_eq!(outcome.added, vec!["untracked.txt".to_string()], "前置事实：这次应当是新增，不是修改");

        // ① manifest 记的就是 client 发来的那个值
        let manifest = Manifest::load_sync(&ws_dir).unwrap();
        match manifest.entries.get("untracked.txt") {
            Some(Entry::File { mtime_ms, .. }) => assert_eq!(
                *mtime_ms, PRECISE_MTIME_MS as i64,
                "① 应用 changeset 后 manifest 必须原样记下 client 发来的 mtime_ms——它是 client 侧判断'未跟踪文件要不要重传'的唯一依据，削平/改写/取当前时间都会让未跟踪文件每次重传"
            ),
            other => panic!("untracked.txt 在应用后的 manifest 里应该是 File 条目，实际: {other:?}"),
        }

        // ② 磁盘上的 mtime 也是毫秒精度（`set_mtime` 这一步真的做了，且换算没丢毫秒）
        let applied_path = ws_dir.join("src/untracked.txt");
        assert_eq!(
            disk_mtime_ms(&applied_path),
            PRECISE_MTIME_MS,
            "② 落盘 mtime 必须保留毫秒——只把值抄进 manifest 而不同步磁盘的话，一次 rules hash 变化（走 rebuild_from_disk 从磁盘重建）就会让两端重新对不上"
        );

        // ③ rules hash 变化时走的那条重建路径，重建结果与 ① 一致
        let rebuilt = Manifest::rebuild_from_disk(&ws_dir.join("src"), &exclude, 2).expect("rebuild_from_disk 不应失败");
        match rebuilt.entries.get("untracked.txt") {
            Some(Entry::File { mtime_ms, .. }) => assert_eq!(
                *mtime_ms, PRECISE_MTIME_MS as i64,
                "③ rebuild_from_disk 重建出来的 manifest 必须与 changeset 应用时记的值一致（mode/mtime_ms/size 这三个参与 entry_matches 比对的字段不能因为换了 manifest 来源而变）"
            ),
            other => panic!("untracked.txt 在重建后的 manifest 里应该是 File 条目，实际: {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&project_root);
        let _ = std::fs::remove_dir_all(&ws_dir);
    }

    /// B2/design-43 REQ-05/R04：删除失败必须向上返回，不得 `let _ = remove_file` 吞掉后
    /// 放行 reserve/ready。构造"文件被目录顶替"使 `remove_file` 报 EISDIR，断言 apply 失败。
    #[test]
    fn delete_failure_must_propagate_not_be_swallowed() {
        let ws_dir = std::env::temp_dir().join(format!("forge-runner-test-changeset-delete-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws_dir);
        let src = ws_dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        // 在 src 下建一个目录，占住将被删除的路径——`remove_file` 对目录报 EISDIR。
        std::fs::create_dir_all(src.join("ghost.txt")).unwrap();

        let meta = ChangesetMeta {
            base_version: 0,
            upserts: vec![],
            deletes: vec!["ghost.txt".to_string()],
        };
        let empty_tar = std::fs::File::open("/dev/null").expect("打开空 tar 失败");
        let exclude = globset::GlobSetBuilder::new().build().unwrap();
        let err = match apply_blocking(&ws_dir, &meta, empty_tar, &exclude, &crate::ownership::WorkspaceOwner::default()) {
            Ok(_) => panic!("删除失败必须向上返回（B2），不能 let _ = 吞掉后当成功"),
            Err(err) => err,
        };
        assert!(matches!(err, ApplyError::Io(_)), "删除 IO 失败应映射为 ApplyError::Io，实际: {err:?}");
        let _ = std::fs::remove_dir_all(&ws_dir);
    }

    /// B2 补充：目标不存在视为幂等成功（重复删除/清理场景），不误报失败。
    #[test]
    fn delete_missing_file_is_idempotent_success() {
        let ws_dir = std::env::temp_dir().join(format!("forge-runner-test-changeset-delete-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws_dir);
        std::fs::create_dir_all(ws_dir.join("src")).unwrap();

        let meta = ChangesetMeta {
            base_version: 0,
            upserts: vec![],
            deletes: vec!["never-existed.txt".to_string()],
        };
        let empty_tar = std::fs::File::open("/dev/null").expect("打开空 tar 失败");
        let exclude = globset::GlobSetBuilder::new().build().unwrap();
        let _outcome = apply_blocking(&ws_dir, &meta, empty_tar, &exclude, &crate::ownership::WorkspaceOwner::default())
            .expect("删除不存在的文件应幂等成功，不应报错");
        let _ = std::fs::remove_dir_all(&ws_dir);
    }
}
