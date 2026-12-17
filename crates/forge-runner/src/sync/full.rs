//! 全量 tar 的应用：流式解压 + 目录级原子切换（docs/runner/04「全量 tar：流式解压 + 目录级
//! 原子切换」）。跟 changeset 的核心区别是"以我为准"语义——不做逐文件 diff/rename，做整个
//! `src/` 目录的原子替换（两次 rename），不校验 baseVersion，也没有 upserts/deletes 列表。
//!
//! 【这批范围】核心机制（① 解压到 `.incoming/` + 三重限制校验 → ② 两次 rename 原子切换 →
//! ③ 重建 manifest）全部实现。docs/runner/04「全量 tar 之后如何恢复 git worktree（B6）」
//! **明确留给 git-* 批次**——那一步依赖 bare 仓库 + worktree 管理（`git worktree remove` /
//! `prune` / `add --force --detach`），这批完全没有那套基础设施（`repos/{project}.git`
//! 甚至还不存在），提前接一半没有意义。这不是漏做：非 git workspace（或还没跑过 git-base
//! 的 workspace）完全不受影响——`src/` 里本来就没有 `.git` 指针文件。真正会被 B6 影响的是
//! "已经跑过 git-base 建立了 worktree、之后又走 full 通道"这个组合场景——**这批之后，该
//! 场景下 workspace 会退化成非-worktree 形态（`.git` 指针连同其它内容一起被整体替换掉），
//! 下一次 git-base 请求会发现 `.git` 不存在，走「首次 worktree add」路径重新建立**，不是
//! 崩溃或数据损坏，只是没有走 docs 描述的"最小化重建"捷径。已在此明确记录，不留一个看起来
//! 完整实则半成品的实现。

use std::path::Path;

use anyhow::Context;

use super::fsmeta::{is_safe_mode, is_symlink_target_within_workspace, sanitize_relative, set_mode, set_mtime, validate_entry_path};
use super::manifest::Manifest;

/// 从 tar entry 的 PAX 扩展头里取毫秒精度 mtime（2026-09-08，收敛缺陷修复，见
/// `apply_blocking` 里调用点的详细注释）。**任何解析失败都退回 `None`，不报错**——这是
/// 一条精度增强，不是协议约束；旧 client 发的 tar 没有这个扩展、或未来出现一个我们没预料到
/// 的格式，都不该让整次同步失败，退回经典 header 的整秒精度（今天的行为）就是正确的降级。
///
/// PAX `mtime` 扩展值是 POSIX 标准的 `<秒>[.<小数部分>]` 十进制字符串，小数部分位数不定
/// （GNU tar 常见 9 位纳秒，我们自己的 client 写 3 位毫秒）——这里按"取前 3 位当毫秒、
/// 不足右补 0、超过截断"处理，不假设写入方位数与我们一致。
fn pax_extension_mtime_ms(entry: &mut tar::Entry<'_, impl std::io::Read>) -> Option<u64> {
    let extensions = entry.pax_extensions().ok().flatten()?;
    for extension in extensions {
        let extension = extension.ok()?;
        if extension.key().ok()? != "mtime" {
            continue;
        }
        let value = extension.value().ok()?;
        let (secs_str, frac_str) = value.split_once('.').unwrap_or((value, ""));
        let secs: u64 = secs_str.parse().ok()?;
        // 补齐/截断到 3 位再解析——补齐后必然非空，`parse` 不会走到"空字符串"这个分支。
        let mut millis_str = frac_str.to_string();
        millis_str.truncate(3);
        while millis_str.len() < 3 {
            millis_str.push('0');
        }
        let millis: u64 = millis_str.parse().ok()?;
        return Some(secs * 1000 + millis);
    }
    None
}

#[derive(Debug)]
pub enum ApplyError {
    /// docs/runner/01「拒绝 setuid/setgid/sticky」——三条落盘路径（changeset/全量 tar/
    /// git checkout）必须结果一致，这里跟 changeset 复用同一个 `is_safe_mode`。
    UnsafeMode { path: String, mode: i64 },
    /// tar slip / 越界路径（`..`、绝对路径）——**同时覆盖两类逃逸**（docs/design/26 阶段 2
    /// 任务 1，与 `changeset::ApplyError::PathEscape` 同一个理由）：条目自己的路径越界
    /// （原有语义），以及 symlink 的目标解析后会落在 workspace 外（`path` 字段是那条
    /// symlink 自己的路径，不是它的目标）——两者都算"这批内容有问题"，不新开一个变体。
    PathEscape { path: String },
    /// 🔴 **2026-09-07 之前这个变体叫 `Symlink`、覆盖 symlink+hardlink 两类**
    /// （docs/runner/01「symlink 维持 422 SYMLINK_REJECTED」）——symlink 现在被正式接纳
    /// （见下方 `apply_blocking` 里 `entry_type.is_symlink()` 分支），旧的一刀切拒绝策略
    /// 已作废。硬链接协议里从没定义过语义，也不是同步范围内该出现的东西，继续拒收，
    /// 但不再跟 symlink 共用一个名字（共用会让新读者误以为 symlink 也还在被这里拒绝）。
    HardLink { path: String },
    /// docs/runner/04「尺寸限制的确切语义」——解压后累计字节数超过 `max_expanded_bytes`。
    ExpandedTooLarge { limit: u64 },
    /// 同上——tar 条目总数超过 `max_entries`。full 没有 upserts 长度可提前 O(1) 比对
    /// （不像 changeset 有 `meta.upserts.len()`），只能边遍历边计数，超过就中止。
    TooManyEntries { limit: u64 },
    /// 暂存/备份槽位（`.incoming` / `.old`）**既删不掉也挪不走**。见
    /// `super::clear_or_rotate_scratch` 的文档注释（2026-09-04 生产死锁）。
    ///
    /// 【为什么不塞进 `Io`】`Io` 这条路固定被 `ServiceError::io()` 渲染成
    /// `INTERNAL: 内部错误`，细节只进 runner 日志。而这一条的正确处置是"人上机器去修构建容器
    /// 属主（`[run].user`）"——不把**哪个路径**带到用户面前，接到报错的人只能猜，
    /// 而猜的默认动作（换个目录重来）恰好是在绕过问题而不是解决问题。
    Scratch(super::ScratchBlocked),
    Io(anyhow::Error),
}

#[derive(Debug)]
pub struct ApplyOutcome {
    pub new_version: u64,
    /// #52：full 模式只报总数、不列增/删/改清单（团队评审明确要求——"以我为准"整体替换
    /// 语义下逐文件 diff 没有意义，只需要让用户知道"这次是全量同步、一共这么多个文件"）。
    /// 直接取重建后 manifest 的条目数，而不是在解压循环里另开一个计数器：manifest 本身就是
    /// "最终真的落盘、没被 exclude/symlink/非文件类型过滤掉"的权威文件集合，两者语义完全
    /// 重合，没必要维护第二份计数逻辑。
    pub total_files: u64,
}

/// 【调用前提】同 changeset：必须已经持有 `ws.sync_lock`，且是同步阻塞 IO，调用方要负责
/// 包一层 `spawn_blocking`。
///
/// 崩溃窗口分析（docs/runner/04「窗口②中崩溃」）：
/// - ①中崩：`.incoming/` 残留，`src/`/manifest 未动——完全无损（下次 full 会先清掉
///   `.incoming/` 再重建，见函数开头）。
/// - ②两次 rename 之间崩：`src/` 缺失、`.old/` 存在——**这批没有实现启动时的自动回滚**
///   （docs 提到"启动清理逻辑识别该形态并回滚"，那是 main.rs 启动流程的事，不在
///   `sync::full::apply_blocking` 这个纯函数的职责内，且这批的启动恢复序列已经有①②③
///   三步固定编号，插入第④步是更大的改动，留给专门做启动恢复的批次）。
/// - ③中崩：`src/` 已经是新内容但 manifest 还没推进版本——下次任意同步请求会因为版本
///   比对失败触发重新拉取/重建，不会读到"半个 manifest"（manifest 写入本身仍是原子的）。
///
/// `tar_reader` 是泛型 `impl Read` 而不是 `&[u8]`——**这不是随手选的签名，是
/// `max_expanded_bytes` 真正生效的前提**：调用方（`api/sync.rs::full`）如果先用
/// `zstd::stream::decode_all` 把整个请求体一次性解压成 `Vec<u8>` 再传进来，`decode_all`
/// 本身不设输出大小上限，一个高压缩比的 zstd bomb 会在进这个函数之前就已经把内存吃满，
/// 下面边解压边累加的 `max_expanded_bytes` 检查形同虚设。让调用方传入
/// `zstd::stream::Decoder`（同样实现 `Read`，逐块惰性解压）而不是预解压好的字节数组，
/// 才能让"边解压边累加、超过立即中止"这句话字面成立——这正是 docs/runner/04「三个限制
/// 缺一不可：只限传输字节挡不住高压缩比的 zip bomb」想防的那类攻击。
/// 【#94】边读边计数、超限从 `read()` 内部直接返回 Err 的 `Read` 包装——把
/// `max_expanded_bytes` 的检查从"整个 entry 拷完再判"改成"逐字节判"。`remaining` 是跨 entry
/// 累计的剩余额度（每次 `read` 成功就递减）；`exceeded` 是副作用信号，让调用方知道这次 `Err`
/// 是"预算超限"而不是真实 IO 错误。
struct BudgetRead<'a, R> {
    inner: &'a mut R,
    remaining: &'a mut u64,
    exceeded: &'a mut bool,
}

impl<R: std::io::Read> std::io::Read for BudgetRead<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n as u64 > *self.remaining {
            *self.exceeded = true;
            return Err(std::io::Error::other("expanded bytes 超限"));
        }
        *self.remaining -= n as u64;
        Ok(n)
    }
}

pub fn apply_blocking(
    ws_dir: &Path,
    tar_reader: impl std::io::Read,
    exclude: &globset::GlobSet,
    max_expanded_bytes: u64,
    max_entries: u64,
    owner: &crate::ownership::WorkspaceOwner,
) -> Result<ApplyOutcome, ApplyError> {
    let incoming = ws_dir.join(".incoming");
    // 不能假设 `.incoming/` 不存在或是空的——上一次 full 请求可能中途失败（①中崩）留下了
    // 残留内容，这里先清空重来，不是"假设它是干净的"。
    // 🔴 原来这里是 `let _ = std::fs::remove_dir_all(&incoming);`——静默忽略只覆盖"残留可删"
    // 那一半；删不动（构建容器写出的异属主内容）时必须**整棵挪走**腾出槽位，而不是带着一个
    // 写不进去的目录继续往下走。见 `clear_or_rotate_scratch` 文档注释里的 2026-09-04 现场。
    super::clear_or_rotate_scratch(&incoming).map_err(ApplyError::Scratch)?;
    owner.create_dir_all_owned(&incoming).map_err(|e| ApplyError::Io(e.into()))?;

    // ① 流式解压进 .incoming/：单趟遍历，边写边做三重限制 + tar-slip/symlink/mode/exclude
    // 校验——不能像 changeset 那样先校验全部再落盘（changeset 有 upserts 列表能提前知道
    // "有几个文件、各自多大"；full 没有这份元数据，只能边读边判断，这也是为什么校验失败时
    // 要显式清理 `.incoming/`：它不是 changeset 的 staging，写失败不会被下一次覆盖前先清空）。
    let mut archive = tar::Archive::new(tar_reader);
    let entries = archive.entries().map_err(|e| ApplyError::Io(e.into()))?;

    let mut remaining_expanded: u64 = max_expanded_bytes;
    let mut entry_count: u64 = 0;
    for entry in entries {
        let mut entry = entry.map_err(|e| ApplyError::Io(e.into()))?;
        entry_count += 1;
        if entry_count > max_entries {
            let _ = std::fs::remove_dir_all(&incoming);
            return Err(ApplyError::TooManyEntries { limit: max_entries });
        }

        let entry_type = entry.header().entry_type();
        // 硬链接一律拒收——协议里从没定义过语义，也不是同步范围内该出现的东西。跟 symlink
        // 分开判断（旧版本两者共用同一个拒绝分支，见 `ApplyError::HardLink` 的文档注释）。
        if entry_type.is_hard_link() {
            let path = entry.path().map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
            let _ = std::fs::remove_dir_all(&incoming);
            return Err(ApplyError::HardLink { path });
        }

        let path_owned = entry
            .path()
            .map_err(|e| ApplyError::Io(e.into()))?
            .to_string_lossy()
            .to_string();
        if validate_entry_path(&path_owned).is_err() {
            let _ = std::fs::remove_dir_all(&incoming);
            return Err(ApplyError::PathEscape { path: path_owned });
        }

        if entry_type.is_dir() {
            // 目录条目本身：直接建目录，不参与 mode/size 校验（对目录没意义，且 tar 里的
            // 目录 mode 同样不可信——docs/runner/01「tar 内自带的 uid/gid：一律忽略，不信任」
            // 的精神延伸到目录 mode，落盘目录用默认权限即可，不是同步要跟踪的内容）。
            owner.create_dir_all_owned(&incoming.join(sanitize_relative(&path_owned))).map_err(|e| ApplyError::Io(e.into()))?;
            continue;
        }

        // 🔴 docs/design/26 阶段 2 任务 1：symlink 现在被正式接纳，不再一律拒收
        // （client 侧 `sync/full_tar.rs::build` 用 `append_link` 把 symlink 写成 tar 原生
        // symlink 条目，这里是对称的读取端）。跟 file 一样先过 exclude，再校验、再落盘——
        // 顺序与下面 file 分支一致，不是这批"顺手换了个位置"。
        if entry_type.is_symlink() {
            if exclude.is_match(&path_owned) {
                continue;
            }
            let target = entry
                .link_name()
                .map_err(|e| ApplyError::Io(e.into()))?
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            // symlink 的目标字符串就是它的"内容"——不解引用、不跟随、不 canonicalize，
            // 原样落成 `.incoming/` 里的一个真实符号链接。目标是否逃出 workspace 是真实的
            // 路径穿越面，用跟 changeset 同一个纯路径运算校验（`fsmeta::is_symlink_target_
            // within_workspace`），不信任 client 已经做过这个校验。
            if !is_symlink_target_within_workspace(&path_owned, &target) {
                let _ = std::fs::remove_dir_all(&incoming);
                return Err(ApplyError::PathEscape { path: path_owned });
            }
            let dst = incoming.join(sanitize_relative(&path_owned));
            if let Some(parent) = dst.parent() {
                owner.create_dir_all_owned(parent).map_err(|e| ApplyError::Io(e.into()))?;
            }
            std::os::unix::fs::symlink(&target, &dst)
                .with_context(|| format!("在 .incoming/ 创建符号链接失败: {} -> {}", dst.display(), target))
                .map_err(ApplyError::Io)?;
            continue;
        }

        if !entry_type.is_file() {
            // 其它类型（字符/块设备、fifo……）：静默跳过，不报错。这些类型没有先例，且
            // 现实中不会出现在源码同步场景里——报错反而是对着一个没有规范定义的情况编造行为。
            continue;
        }

        // exclude：静默跳过，不落盘——docs/runner/04「exclude 规则在 runner 侧的角色」③
        // 「全量 tar 的入口过滤：tar 里混入的 exclude 路径条目跳过不落盘」。**这跟 changeset
        // 的防御性 422 EXCLUDED_PATH 不是同一个语义**：changeset 的 upserts 是 client 显式
        // 声明要同步的文件，出现 exclude 内路径是 client 的 bug，早炸早发现；full 是整个
        // 工作区打包，client 侧的 tar 构造完全可能（也应该）已经排除了大部分 exclude 内容，
        // 但边界情况下混进来几条不该被当成协议违规，直接过滤掉即可。
        if exclude.is_match(&path_owned) {
            continue;
        }

        let mode = entry.header().mode().map_err(|e| ApplyError::Io(e.into()))? as i64;
        if !is_safe_mode(mode) {
            let _ = std::fs::remove_dir_all(&incoming);
            return Err(ApplyError::UnsafeMode { path: path_owned, mode });
        }
        let mtime_secs = entry.header().mtime().map_err(|e| ApplyError::Io(e.into()))?;
        // 2026-09-08：优先用 PAX 扩展带的毫秒精度；没有（旧 client）就退回经典字段 * 1000
        // （今天的行为）。见下面调用点旁边那段注释，讲的是为什么需要这条精度。
        let mtime_ms = pax_extension_mtime_ms(&mut entry).unwrap_or(mtime_secs * 1000);

        let dst = incoming.join(sanitize_relative(&path_owned));
        if let Some(parent) = dst.parent() {
            owner.create_dir_all_owned(parent).map_err(|e| ApplyError::Io(e.into()))?;
        }
        let mut file = std::fs::File::create(&dst).map_err(|e| ApplyError::Io(e.into()))?;
        // 【#94】边读边计数、超限从 `read()` 内部直接返回 Err——把 `max_expanded_bytes` 的检查
        // 从"整个 entry 拷完再判"改成"逐字节判"。压缩炸弹（单 entry 声明 size 极大、压缩后
        // 很小）不再先把整个 entry 写进 `.incoming/` 才触发检查。
        let mut exceeded = false;
        let copy_result = std::io::copy(
            &mut BudgetRead { inner: &mut entry, remaining: &mut remaining_expanded, exceeded: &mut exceeded },
            &mut file,
        );
        drop(file);
        if exceeded {
            let _ = std::fs::remove_dir_all(&incoming);
            return Err(ApplyError::ExpandedTooLarge { limit: max_expanded_bytes });
        }
        copy_result.map_err(|e| ApplyError::Io(e.into()))?;
        // 🔴 2026-09-08 更正：这里原来写的是"tar header 的 mtime 就是权威来源，不像
        // changeset 需要跟 client 声明的值对齐"——**这句话本身就是一个真实缺陷的自白，
        // 已经不成立，别再引用它**（ios-builder 实测：一次 full 之后，runner 侧 42792 个
        // 文件条目 100% 落在整秒边界，client 本地同一批文件 42798 个里 32941 个不是——
        // 因为 tar 经典 header 字段只能表示整秒，extraction 时这个截断值被写回磁盘变成
        // 文件的真实 mtime，之后每次 diff 用毫秒精度的本地扫描去比这个已经被削平的整秒值，
        // 永远不相等，比例超过 full_sync_threshold，判定必须 full——一次 full 之后再也
        // 收敛不到 changeset，死循环）。
        //
        // 现在的权威来源改成 PAX 扩展头（`pax_extension_mtime_ms`，本文件顶部）带的毫秒
        // 精度，经典字段 * 1000 降级为"读不到 PAX 扩展时的兜底"（旧 client 或未来任何
        // 我们没预料到的 tar 生产者）——这跟 changeset 现在站到同一条精度线上，changeset
        // 从来没有这个问题：它的 `mtimeMs` 走独立 JSON 字段，从不经过 tar header。
        //
        // ⚠️ **验收判据（别把这个误判成"没修好"）**：这次修复上线后，**已经跑过一次 full
        // 的存量 workspace，下一次同步大概率仍然会判定 full**——因为 runner 侧现有
        // manifest.json 里存的还是修复前那批整秒残留值，client 本地扫描的真实毫秒值跟它
        // 依然对不上。这次 full 本身是预期内的、修复生效前的最后一次"付费"，不是修复没生效。
        // **真正的收敛证据是这次 full 完成之后、紧跟着的下一次同步是一次真实 changeset**
        // （只传真正变化的文件），而不是又一次 full——判断这条修复有没有生效，看第二次，
        // 不要只看第一次。（没有更便宜的存量迁移路径：旧文件在磁盘上的整秒 mtime 已经是
        // 物理事实，只有 client 那份原始文件还留着真实精度，唯一办法是再传一次。）
        set_mtime(&dst, mtime_ms).map_err(ApplyError::Io)?;
        set_mode(&dst, mode as u32).map_err(ApplyError::Io)?;
    }

    // ② 校验全部通过 → 两次 rename 原子切换（docs/runner/04「全量 tar」步骤②）。
    // rename 之前先把 `.incoming/` 整棵 chown 成目标属主——rename 把属主原样带走，
    // 切换完成后的 `src/` 就是正确属主（跟 changeset 在 staging 上 chown 是同一个思路）。
    owner.chown_tree(&incoming).map_err(ApplyError::Io)?;
    let src = ws_dir.join("src");
    let old = ws_dir.join(".old");
    // 正常路径下 `.old/` 不应该存在（上次 full 成功会删掉它）；如果存在，说明上次在窗口②
    // 崩溃过、**或上次成功路径末尾没删掉它**（构建容器以 root 写出 `src/build/` 之类，换下来的
    // `.old/` 里就是异属主内容，runner 删不动——见 `clear_or_rotate_scratch` 的 2026-09-04 现场）。
    // 🔴 这里原来是一句 `let _ = std::fs::remove_dir_all(&old);`：删不动就被静默吞掉，下一行
    // `rename(src, .old)` 撞上非空目录 → ENOTEMPTY → 这台机器**永远**同步不进去。
    super::clear_or_rotate_scratch(&old).map_err(ApplyError::Scratch)?;
    if src.exists() {
        std::fs::rename(&src, &old).with_context(|| format!("rename {} → {} 失败（切换 src/ 的第 1 步）", src.display(), old.display())).map_err(ApplyError::Io)?;
    }
    std::fs::rename(&incoming, &src).with_context(|| format!("rename {} → {} 失败（切换 src/ 的第 2 步）", incoming.display(), src.display())).map_err(ApplyError::Io)?;

    // ③ 重建 manifest（walk 新 src/）+ version += 1 + 原子落盘 + 删 .old/。
    let current = Manifest::load_sync(ws_dir).map_err(ApplyError::Io)?;
    let new_manifest = Manifest::rebuild_from_disk(&src, exclude, current.version + 1).map_err(ApplyError::Io)?;
    new_manifest.store_sync(ws_dir, owner).map_err(ApplyError::Io)?;
    // 🔴 这次同步**已经成功落盘**，所以这里的清理失败绝不能把成功翻成失败（那等于用一个新的
    // 静默换掉一个静默）。但也不能再 `let _ =` 丢掉——挪不走时 `clear_or_rotate_scratch` 会
    // 自己 WARN 出路径，那是"磁盘在涨"的唯一线索。
    if let Err(err) = super::clear_or_rotate_scratch(&old) {
        tracing::warn!(path = %old.display(), error = %err, "full 同步已成功，但旧 src 的 .old/ 残留清不掉（本次结果不受影响，需人工处理构建容器属主）");
    }

    let total_files = new_manifest.entries.len() as u64;
    Ok(ApplyOutcome { new_version: new_manifest.version, total_files })
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::manifest::Entry;

    fn build_tar(files: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (path, content, mode) in files {
            let mut header = tar::Header::new_gnu();
            header.set_path(path).unwrap();
            header.set_size(content.len() as u64);
            header.set_mode(*mode);
            header.set_mtime(1_700_000_000);
            header.set_cksum();
            builder.append(&header, *content).unwrap();
        }
        builder.into_inner().unwrap()
    }

    fn no_exclude() -> globset::GlobSet {
        globset::GlobSetBuilder::new().build().unwrap()
    }

    #[test]
    fn replaces_entire_src_directory_and_rebuilds_manifest() {
        let dir = std::env::temp_dir().join(format!("forge-runner-test-full-{}-{}", std::process::id(), line!()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        // src/ 里先放一个 full 上传里不存在的旧文件——full 语义是"以我为准"，它必须消失。
        std::fs::write(dir.join("src/stale.txt"), b"should be gone").unwrap();

        let tar_bytes = build_tar(&[("main/Foo.kt", b"class Foo", 0o644), ("gradlew", b"#!/bin/sh\n", 0o755)]);
        let outcome = apply_blocking(&dir, tar_bytes.as_slice(), &no_exclude(), 8 * 1024 * 1024 * 1024, 200_000, &crate::ownership::WorkspaceOwner::default()).expect("full 应用应该成功");
        assert_eq!(outcome.new_version, 1);

        assert!(!dir.join("src/stale.txt").exists(), "full 是以我为准，旧文件必须被换掉");
        assert_eq!(std::fs::read(dir.join("src/main/Foo.kt")).unwrap(), b"class Foo");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("src/gradlew")).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755, "gradlew 的可执行位必须落盘生效");
        }
        assert!(!dir.join(".incoming").exists());
        assert!(!dir.join(".old").exists());

        let manifest = Manifest::load_sync(&dir).unwrap();
        assert_eq!(manifest.version, 1);
        assert!(manifest.entries.contains_key("main/Foo.kt"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn append_symlink(builder: &mut tar::Builder<Vec<u8>>, path: &str, target: &str) {
        let mut header = tar::Header::new_gnu();
        header.set_path(path).unwrap();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        header.set_cksum();
        builder.append_link(&mut header, path, target).unwrap();
    }

    /// 🔴 【这条测试的语义 2026-09-07 被反转，触发 §㊱：改测试语义的人不能是唯一看过这个
    /// 改动的人，已发给 reviewer 复核】旧版本断言 symlink 一律 422 拒收——那正是
    /// docs/design/26 阶段 2 任务 1 要推翻的行为（symlink 的内容就是它的 target 字符串，
    /// 跟文件内容一样应该被同步保真，不该被当成"不支持的东西"整体拒收）。新语义：symlink
    /// 现在必须被正确接纳、原样落成磁盘上的真实符号链接，且纳入重建后的 manifest。
    #[test]
    fn accepts_symlink_entries_and_reconstructs_them_as_real_symlinks_on_disk() {
        let dir = std::env::temp_dir().join(format!("forge-runner-test-full-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();

        let mut builder = tar::Builder::new(Vec::new());
        append_symlink(&mut builder, "link.txt", "real.txt");
        let tar_bytes = builder.into_inner().unwrap();

        let outcome = apply_blocking(&dir, tar_bytes.as_slice(), &no_exclude(), 8 * 1024 * 1024 * 1024, 200_000, &crate::ownership::WorkspaceOwner::default())
            .expect("symlink 条目现在应该被接纳，不再是 422");
        assert_eq!(outcome.total_files, 1);

        let link_path = dir.join("src/link.txt");
        let meta = std::fs::symlink_metadata(&link_path).expect("落盘后应该存在");
        assert!(meta.file_type().is_symlink(), "必须是真实的符号链接，不是把 target 字符串写成了普通文件内容");
        assert_eq!(std::fs::read_link(&link_path).unwrap().to_str().unwrap(), "real.txt", "不跟随、不解引用，目标字符串原样保留");

        let manifest = Manifest::load_sync(&dir).unwrap();
        match manifest.entries.get("link.txt") {
            Some(Entry::Symlink { link_target }) => assert_eq!(link_target, "real.txt"),
            other => panic!("期望 manifest 里是 Symlink 条目: {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// §㊸ 自查：「只特判 framework 那 9 个已知路径」这种更笨的实现，靠一条只测叶子文件
    /// target 的用例也能蒙混过去——这里同时覆盖目录 target、多级相对路径 target，
    /// 跟 `fsmeta.rs`/`sync/manifest.rs` 里同一形状的覆盖保持一致（同一件事在多处落地时，
    /// 覆盖形状也要一致，不是各自发明一套）。
    #[test]
    fn accepts_symlink_entries_targeting_directories_and_multi_level_relative_paths() {
        let dir = std::env::temp_dir().join(format!("forge-runner-test-full-symlink-shapes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();

        let mut builder = tar::Builder::new(Vec::new());
        append_symlink(&mut builder, "Framework.framework/Versions/Current", "A");
        append_symlink(&mut builder, "Framework.framework/Headers", "Versions/Current/Headers");
        let tar_bytes = builder.into_inner().unwrap();

        apply_blocking(&dir, tar_bytes.as_slice(), &no_exclude(), 8 * 1024 * 1024 * 1024, 200_000, &crate::ownership::WorkspaceOwner::default()).expect("多级/目录 target 的 symlink 应该成功");

        assert_eq!(std::fs::read_link(dir.join("src/Framework.framework/Versions/Current")).unwrap().to_str().unwrap(), "A", "目录 target 必须原样保留，不能被解析成别的东西");
        assert_eq!(
            std::fs::read_link(dir.join("src/Framework.framework/Headers")).unwrap().to_str().unwrap(),
            "Versions/Current/Headers",
            "多级相对路径必须原样保留"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_symlink_targets_that_escape_the_workspace_and_leaves_src_untouched() {
        let dir = std::env::temp_dir().join(format!("forge-runner-test-full-symlink-escape-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/keep.txt"), b"still here").unwrap();

        let mut builder = tar::Builder::new(Vec::new());
        append_symlink(&mut builder, "evil-link", "/etc/passwd");
        let tar_bytes = builder.into_inner().unwrap();

        let result = apply_blocking(&dir, tar_bytes.as_slice(), &no_exclude(), 8 * 1024 * 1024 * 1024, 200_000, &crate::ownership::WorkspaceOwner::default());
        assert!(matches!(result, Err(ApplyError::PathEscape { .. })), "target 是绝对路径必须被拒绝: {result:?}");
        assert!(dir.join("src/keep.txt").exists(), "校验失败不应该动 src/");
        assert!(!dir.join(".incoming").exists(), "失败路径应该清理 .incoming/");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_hard_link_entries_and_leaves_src_untouched() {
        let dir = std::env::temp_dir().join(format!("forge-runner-test-full-hardlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/keep.txt"), b"still here").unwrap();

        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_path("evil-hardlink").unwrap();
        header.set_entry_type(tar::EntryType::Link);
        header.set_size(0);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_link(&mut header, "evil-hardlink", "some-other-file").unwrap();
        let tar_bytes = builder.into_inner().unwrap();

        let result = apply_blocking(&dir, tar_bytes.as_slice(), &no_exclude(), 8 * 1024 * 1024 * 1024, 200_000, &crate::ownership::WorkspaceOwner::default());
        assert!(matches!(result, Err(ApplyError::HardLink { .. })), "硬链接仍然应该被拒绝（跟 symlink 不再共用同一个变体）: {result:?}");
        assert!(dir.join("src/keep.txt").exists(), "校验失败不应该动 src/");
        assert!(!dir.join(".incoming").exists(), "失败路径应该清理 .incoming/");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_unsafe_mode_and_leaves_src_untouched() {
        let dir = std::env::temp_dir().join(format!("forge-runner-test-full-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/keep.txt"), b"still here").unwrap();

        let tar_bytes = build_tar(&[("suid-binary", b"x", 0o4755)]);
        let result = apply_blocking(&dir, tar_bytes.as_slice(), &no_exclude(), 8 * 1024 * 1024 * 1024, 200_000, &crate::ownership::WorkspaceOwner::default());
        assert!(matches!(result, Err(ApplyError::UnsafeMode { .. })), "应该拒绝 setuid: {result:?}");
        assert!(dir.join("src/keep.txt").exists(), "校验失败不应该动 src/");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn skips_excluded_paths_without_landing_them_on_disk() {
        let dir = std::env::temp_dir().join(format!("forge-runner-test-full-exclude-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let tar_bytes = build_tar(&[("main/Foo.kt", b"class Foo", 0o644), ("build/output.bin", b"junk", 0o644)]);
        let mut builder = globset::GlobSetBuilder::new();
        builder.add(globset::Glob::new("**/build/**").unwrap());
        let exclude = builder.build().unwrap();

        let outcome = apply_blocking(&dir, tar_bytes.as_slice(), &exclude, 8 * 1024 * 1024 * 1024, 200_000, &crate::ownership::WorkspaceOwner::default()).expect("应该成功");
        assert_eq!(outcome.new_version, 1);
        assert!(dir.join("src/main/Foo.kt").exists());
        assert!(!dir.join("src/build/output.bin").exists(), "exclude 内的条目不应该落盘");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_when_expanded_bytes_exceed_limit() {
        let dir = std::env::temp_dir().join(format!("forge-runner-test-full-explode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let tar_bytes = build_tar(&[("big.bin", &[0u8; 1024], 0o644)]);
        let result = apply_blocking(&dir, tar_bytes.as_slice(), &no_exclude(), 100, 200_000, &crate::ownership::WorkspaceOwner::default()); // 上限 100 字节 < 1024
        assert!(matches!(result, Err(ApplyError::ExpandedTooLarge { limit: 100 })), "应该因解压超限被拒绝: {result:?}");
        assert!(!dir.join(".incoming").exists(), "失败路径应该清理 .incoming/");
        assert!(!dir.join("src").exists(), "校验失败不应该切换 src/");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 造一个"runner 删不动"的非空目录。
    ///
    /// 生产里它长这样：smoke 工程没声明 `[run].user` ⇒ 构建容器以 **root** 跑 ⇒ 在 `src/` 里
    /// 写出 `build/out.txt` 属主 `root:root`（2026-09-04 runner-linux-1 实测 `stat` 原样），
    /// 而 runner 是 uid 1000，**删不动 root 属主的东西**。
    ///
    /// 测试拿不到 root，所以用**等价机制**复现同一个失败：把那个子目录的**写**权限去掉。
    /// unlink `.locked/build/out.txt` 需要 `.locked` 的写权限，`0o500` 没有 ⇒ `remove_dir_all`
    /// 必然 EACCES——跟"属主不是自己"在删除这一步完全同形。
    ///
    /// 🔴 **但这个机制在 root 下无效**（root 绕过 DAC），而 CI 的 `test-rust` 是
    /// `rust:1.91-slim-bookworm` 且没有 `user:` ⇒ **以 root 跑**。所以这几个用它的测试在 CI 里
    /// 会**显式跳过**（打印 SKIP，不是静默通过——"没执行"和"执行了且通过"必须长得不一样，
    /// §73）。**不依赖权限的等价用例见 `recovers_when_old_slot_is_occupied_by_a_file`**，
    /// 那条在 root 下照样跑、照样能钉住同一个死锁。
    /// 🔴 **必须锁在最里层**，不是外层：实测 `remove_dir_all` 是**先删能删的、再报错**
    /// （部分破坏）——把 `.old` 本身设成 0500 时，它先把 `.old/build/out.txt` 删掉（unlink 需要
    /// 的是 `build` 的写权限，那时 build 还是 0755），走到 rmdir `build` 才因缺 `.old` 写权限失败
    /// ⇒ 证据已经被吃掉一半，测试就会把"helper 挪走不完整"误判成 bug。锁最里层 `build` 才等价于
    /// 生产形态（root 属主的 `out.txt`，runner 一个字节都删不动）。
    fn make_undeletable(parent: &std::path::Path, name: &str) {
        use std::os::unix::fs::PermissionsExt;
        let target = parent.join(name);
        std::fs::create_dir_all(target.join("build")).unwrap();
        std::fs::write(target.join("build/out.txt"), b"written by the build container as root").unwrap();
        std::fs::set_permissions(target.join("build"), std::fs::Permissions::from_mode(0o500)).unwrap();
    }

    /// 收尾：把测试自己设的 0o500 放开，否则临时目录删不掉（会把失败原因指错地方）。
    fn unlock_all(parent: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(entries) = std::fs::read_dir(parent) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755));
                    unlock_all(&path);
                }
            }
        }
    }

    /// root 会绕过 DAC，所以"靠权限造删不动"的用例在 root 下不成立。CI 的 `test-rust` 正是
    /// root（`rust:1.91-slim-bookworm`，无 `user:`）⇒ 这里**显式打印 SKIP 并返回**，
    /// 不静默算通过（§73："没执行"必须跟"执行了且通过"长得不一样）。
    fn skip_if_root(label: &str) -> bool {
        let (uid, _) = crate::ownership::current_identity();
        if uid == 0 {
            eprintln!("[SKIP] {label}：以 uid 0 运行，权限型构造不成立；不依赖权限的同型用例 recovers_when_old_slot_is_occupied_by_a_file 会照常执行。");
            return true;
        }
        false
    }

    /// 🔴 **不依赖任何文件系统权限**的同型死锁（root 下照样执行 ⇒ CI 里真正有效的那一条）。
    ///
    /// 槽位被一个**普通文件** `.old` 占住。修复前：`let _ = std::fs::remove_dir_all(&old)` 对
    /// 文件返回 **ENOTDIR**、被 `let _ =` 整个吞掉，紧接着 `rename(src, .old)` 是"目录 →
    /// 已存在的文件"→ 同样失败 → 同步被拒；而那个占位文件谁都不会去清 ⇒
    /// **每一次重试撞同一块石头**，与生产中 `ENOTEMPTY(39)` 是同一条形状
    /// （"rename 的目标位被一个清不掉的东西占着"），只是 errno 不同。
    ///
    /// 【为什么也要这条】上面两条靠权限造"删不动"，在 CI(root) 里会跳过；没有这条的话，
    /// 这个修复在 CI 上等于**零覆盖**——CI 绿了但什么都没测（§㉟/§73 那一族）。
    #[test]
    fn recovers_when_old_slot_is_occupied_by_a_file() {
        let dir = std::env::temp_dir().join(format!("forge-runner-test-full-oldfile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/keep.txt"), b"current").unwrap();
        // 不是目录，remove_dir_all 必然失败（ENOTDIR），且失败原因是特权无关的。
        std::fs::write(dir.join(".old"), b"something occupying the slot").unwrap();

        let t = build_tar(&[("new.txt", b"v", 0o644)]);
        let outcome = apply_blocking(&dir, t.as_slice(), &no_exclude(), 8 * 1024 * 1024 * 1024, 200_000, &crate::ownership::WorkspaceOwner::default());
        let listing: Vec<String> = std::fs::read_dir(&dir).map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
        eprintln!("[原始事实] .old 是个文件时 full 结果={outcome:?} · 目录条目={listing:?}");
        let outcome = outcome.expect("槽位被一个清不掉的东西（这里是普通文件）占住时，full 必须把它挪走继续，而不是永久失败");

        assert_eq!(std::fs::read(dir.join("src/new.txt")).unwrap(), b"v", "新内容必须落位");
        assert!(!dir.join("src/keep.txt").exists(), "full 以我为准");
        assert!(!dir.join(".old").exists(), "槽位必须腾空（否则下一次同步还是撞它）");
        assert!(listing.iter().any(|n| n.starts_with(".old.stale-")), "占位的东西要挪走、不是销毁（条目={listing:?}）");
        assert!(outcome.new_version >= 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 🔴 回归钉死 2026-09-04 的生产死锁（`forge-ci-smoke` / `wst_316128a15ee7`，
    /// runner-linux-1 + runner-linux-3 各一份）：**残留状态让一台 runner 永远同步不进去**。
    ///
    /// 完整因果链（每一环都不响）：构建容器以 root 写出 `src/build/out.txt` → 下一次 full 在
    /// 成功路径末尾 `let _ = remove_dir_all(&old)`（当时 `.old` = 刚换下来的旧 src）**删不动**
    /// root 属主内容且**错误被静默丢掉** → 于是 `.old/` 永久留在盘上 → **再下一次** full 走到
    /// `let _ = remove_dir_all(&old)` 同样删不动、同样被吞 → 紧接着
    /// `rename(src, .old)`：目标是一个**非空目录** ⇒ Linux `rename(2)` 返回
    /// **ENOTEMPTY(39)**（实测：`rename(文件→目录)` 是 EISDIR(21)，
    /// `rename(目录→非空目录)` 才是 ENOTEMPTY(39)——所以这个 39 只可能来自这两次目录级 rename）
    /// → 整个 sync 被拒 → job 永远进不了 `ready` → 60s 租约到点 → `LEASE_EXPIRED`。
    ///
    /// 现场三个观察互相咬合：① runner 日志 `Directory not empty (os error 39)` 恰好落在
    /// 两条 LEASE_EXPIRED 的 **created+1s**；② 那个 workspace 里 `.old/`(03:06) 与
    /// `.incoming/` 同时存在；③ "换个新目录就好"（新 tag ⇒ 干净槽位）。
    ///
    /// 【本测试的判别力】第一次 `apply_blocking` 在**修复前后都会成功**（ poisoned 发生在它的
    /// 成功路径末尾，那里只 `let _ =`），所以断言里特意留下"`.old/` 还在"这条原始事实；
    /// **真正失败的是第二次**——修复前它必然以 ENOTEMPTY 拒绝，修复后必须成功。
    /// 只验第一次等于什么都没验。
    #[test]
    #[cfg(unix)]
    fn recovers_when_old_directory_cannot_be_deleted() {
        if skip_if_root("recovers_when_old_directory_cannot_be_deleted") { return; }
        let dir = std::env::temp_dir().join(format!("forge-runner-test-full-oldlocked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        // 上一次构建在 src/ 里留下的、runner 删不动的东西。
        make_undeletable(&dir.join("src"), "gen");
        let owner = crate::ownership::WorkspaceOwner::default();

        // ① 第一次 full：本身就该成功（生产里这一步确实成功了——毒是在这一步**末尾**种下的：
        // 换下来的 `.old/` 里有删不动的内容，原代码 `let _ =` 把它连同失败一起吞掉）。
        let t1 = build_tar(&[("a.txt", b"v1", 0o644)]);
        apply_blocking(&dir, t1.as_slice(), &no_exclude(), 8 * 1024 * 1024 * 1024, 200_000, &owner)
            .expect("第一次 full 应该成功（死锁发生在第二次）");
        let after_first: Vec<String> = std::fs::read_dir(&dir).map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
        eprintln!("[原始事实] 第一次 full 后目录条目={after_first:?}");
        // 修复后这里的行为**优于**"把删不掉的 .old 留在原地等死"：整棵挪走 ⇒ `.old` 槽位重新干净。
        assert!(!dir.join(".old").exists(), "删不掉的 .old/ 必须被挪走，不能占着下一次 rename 的目标位（条目={after_first:?}）");
        assert!(after_first.iter().any(|n| n.starts_with(".old.stale-")), "删不掉的那棵树要整棵留在盘上供人查（条目={after_first:?}）");
        assert_eq!(std::fs::read(dir.join("src/a.txt")).unwrap(), b"v1", "第一次的新内容必须落位");

        // ② 第二次 full：修复前在这里 ENOTEMPTY 永久失败。
        let t2 = build_tar(&[("b.txt", b"v2", 0o644)]);
        let outcome = apply_blocking(&dir, t2.as_slice(), &no_exclude(), 8 * 1024 * 1024 * 1024, 200_000, &owner);
        // 探针纪律：先打印原始事实，再打印结论——失败时也得看得见盘上有什么。
        let listing: Vec<String> = std::fs::read_dir(&dir)
            .map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
            .unwrap_or_default();
        eprintln!("[原始事实] 第二次 full 结果={outcome:?} · workspace 目录条目={listing:?}");
        let outcome = outcome.expect("第二次 full 也必须成功：删不掉的 .old/ 不该让这台机器永远同步不进去");
        assert!(outcome.new_version >= 2, "version 应该推进");

        // ③ 新内容落位、full 语义"以我为准"仍然成立。
        assert_eq!(std::fs::read(dir.join("src/b.txt")).unwrap(), b"v2");
        assert!(!dir.join("src/a.txt").exists(), "full 是以我为准，上一版必须消失");

        // ④ 两次同步之后：槽位又是干净的，而删不掉的东西**整棵留在盘上**（挪走 ≠ 销毁）。
        // 这条断言防的是"用最笨的修法蒙过 ②"——把 `.old` 直接 `remove_dir_all` 失败就当没事、
        // 或者干脆 rename 失败就静默跳过 src 切换，都能让 ② 变绿，但要么还卡、要么把证据擦了。
        let after_second: Vec<String> = std::fs::read_dir(&dir).map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
        eprintln!("[原始事实] 第二次 full 后目录条目={after_second:?}");
        assert!(!dir.join(".old").exists(), "第二次之后 .old 槽位也必须腾空（条目={after_second:?}）");
        let stale: Vec<&String> = after_second.iter().filter(|n| n.starts_with(".old.stale-")).collect();
        assert!(!stale.is_empty(), "被挪走的树必须还在 workspace 里供人排查，不能被顺手销毁（条目={after_second:?}）");

        unlock_all(&dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 同一台机器**中毒之后**的样子（2026-09-04 runner-linux-1 上实测就是这个状态：
    /// `.old/`(03:06) 与 `.incoming/` 并存，`.old/build/out.txt` 属主 `root:root`）：
    /// `.old/` 已经站在那儿且删不动，来了一次新的 full。
    ///
    /// 与上一个测试的分工：上面那个验"毒是怎么被种下又不再传播"（腾槽位发生在成功路径末尾），
    /// **这一个验"槽位已经被占住时还能不能同步"**——修复前正是这一条在 ENOTEMPTY 上永久失败，
    /// 也就是生产上"每次重试撞同一块石头"的那一步。两条合起来才把死锁的两端都钉住：
    /// 只有下面这一条的话，"每次同步前先无脑 rename 走 .old"这种实现也能通过；只有上面那条
    /// 的话，`rename(src, .old)` 撞非空目录这条真实路径根本没被走到。
    #[test]
    #[cfg(unix)]
    fn succeeds_when_old_slot_is_already_blocked() {
        if skip_if_root("succeeds_when_old_slot_is_already_blocked") { return; }
        let dir = std::env::temp_dir().join(format!("forge-runner-test-full-oldplanted-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/keep.txt"), b"current").unwrap();
        // 生产里这块是"上次换下来的旧 src"，里面有构建容器以 root 写的东西；这里用 0o500 等价复现。
        make_undeletable(&dir, ".old");
        assert!(dir.join(".old").exists(), "前置条件：.old/ 必须已经站在那儿");

        let t = build_tar(&[("new.txt", b"v", 0o644)]);
        let outcome = apply_blocking(&dir, t.as_slice(), &no_exclude(), 8 * 1024 * 1024 * 1024, 200_000, &crate::ownership::WorkspaceOwner::default());
        let listing: Vec<String> = std::fs::read_dir(&dir).map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
        eprintln!("[原始事实] .old 被占住时 full 结果={outcome:?} · 目录条目={listing:?}");
        outcome.expect("槽位被一个删不掉的 .old 占住时，full 必须靠'整棵挪走'继续，而不是 ENOTEMPTY 永久失败");

        assert_eq!(std::fs::read(dir.join("src/new.txt")).unwrap(), b"v", "新内容必须落位");
        assert!(!dir.join("src/keep.txt").exists(), "full 以我为准");
        assert!(listing.iter().any(|n| n.starts_with(".old.stale-")), "原来那块删不掉的 .old 应被整棵挪走、证据保留（条目={listing:?}）");

        unlock_all(&dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 🔴 **mtime 收敛缺陷的永久回归用例（2026-09-08）**——喂的是 `forge_client::sync::
    /// full_tar::build` **真实产出**的 tar，不是这个文件里手写的 `build_tar`（那种手写法
    /// 正是 §74 记过的坑：实验输入自己构造，跟生产输入不是一回事，会给出一个测不到真实场景
    /// 的假绿灯——`Cargo.toml` 的 `[dev-dependencies] forge-client` 就是为这条测试加的）。
    ///
    /// 断言三件事：① 不报错 ② manifest 不混入 `PaxHeaders/...` 垃圾条目 ③ 新 client（带
    /// PAX 扩展）的 tar 能拿到真实毫秒精度，而"旧 client"（不带 PAX，用同一个 `apply_blocking`
    /// 走另一半分支）优雅退化到整秒——这两条分支必须在同一条测试里对照，因为它们共享同一段
    /// 生产代码（`pax_extension_mtime_ms` 的 `unwrap_or`），只测其中一半不能证明 `unwrap_or`
    /// 的两个分支都对（§㊸：有没有一个更笨的实现也能通过？只测新路径的话，答案是"有"——
    /// 一个总是返回 `None` 的坏 `pax_extension_mtime_ms` 也能让"旧路径退化到整秒"这条断言
    /// 通过）。
    #[test]
    fn mtime收敛_真实full_tar产物带pax扩展时新runner保留毫秒_不带时优雅退化到整秒() {
        // ── 新 client：真实 full_tar::build 产物 ──────────────────────────────
        let src_root = std::env::temp_dir().join(format!("forge-client-test-mtime-src-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&src_root);
        std::fs::create_dir_all(&src_root).unwrap();
        std::fs::write(src_root.join("Podfile"), b"true").unwrap();
        // 故意设一个非整秒的 mtime——这正是本条要盯住的那类真实文件（普通编辑器保存产生的
        // 时间戳几乎必然带非零毫秒）。`FileTimes`/`set_times` 是 std 稳定 API（1.75 起）。
        let precise_mtime = std::time::UNIX_EPOCH + std::time::Duration::from_millis(1_788_581_642_233);
        {
            let file = std::fs::OpenOptions::new().write(true).open(src_root.join("Podfile")).unwrap();
            file.set_times(std::fs::FileTimes::new().set_modified(precise_mtime)).unwrap();
        }
        let no_exclude_set = globset::GlobSetBuilder::new().build().unwrap();
        let built = forge_client::sync::full_tar::build(&src_root, &no_exclude_set).expect("真实 full_tar::build 不应失败");
        let new_client_tar = std::fs::File::open(built.spool.path()).expect("打开真实 full tar 产物失败");

        let dir = std::env::temp_dir().join(format!("forge-runner-test-mtime-新client-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let outcome = apply_blocking(&dir, new_client_tar, &no_exclude(), 8 * 1024 * 1024 * 1024, 200_000, &crate::ownership::WorkspaceOwner::default());
        assert!(outcome.is_ok(), "① 真实 full tar（带 PAX mtime）不该报错: {outcome:?}");
        let outcome = outcome.unwrap();
        assert_eq!(outcome.total_files, 1, "② manifest 应该恰好 1 个真实文件条目，不该被 PAX 扩展记录污染出额外条目");

        let manifest = Manifest::load_sync(&dir).unwrap();
        let keys: Vec<&String> = manifest.entries.keys().collect();
        assert!(!keys.iter().any(|k| k.contains("PaxHeaders")), "② 不该混入 PaxHeaders 垃圾条目，实际 keys={keys:?}");
        match manifest.entries.get("Podfile") {
            Some(Entry::File { mtime_ms, .. }) => {
                assert_eq!(*mtime_ms, 1_788_581_642_233, "③ 新 client 的 tar 应该让 manifest 拿到真实毫秒精度，而不是被削平成整秒");
            }
            other => panic!("Podfile 应该被记成 File 条目，实际: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&src_root);

        // ── 旧 client：不带 PAX 扩展的 tar，喂给同一个 apply_blocking ──────────────
        // 用本文件已有的 `build_tar`（纯经典 header，无 PAX）代表"还没升级的旧 client"，
        // 走的是 `pax_extension_mtime_ms` 返回 `None` 之后的 `unwrap_or` 分支。
        let old_client_tar = build_tar(&[("Podfile", b"true", 0o644)]);
        // `build_tar` 写的经典 mtime 是常量 1_700_000_000（见本文件顶部辅助函数）。
        let dir2 = std::env::temp_dir().join(format!("forge-runner-test-mtime-旧client-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir2);
        std::fs::create_dir_all(dir2.join("src")).unwrap();
        let outcome2 = apply_blocking(&dir2, old_client_tar.as_slice(), &no_exclude(), 8 * 1024 * 1024 * 1024, 200_000, &crate::ownership::WorkspaceOwner::default())
            .expect("旧 client（无 PAX）的 tar 必须继续正常工作——这条修复不能破坏向后兼容");
        assert_eq!(outcome2.total_files, 1);
        let manifest2 = Manifest::load_sync(&dir2).unwrap();
        match manifest2.entries.get("Podfile") {
            Some(Entry::File { mtime_ms, .. }) => {
                assert_eq!(*mtime_ms, 1_700_000_000_000, "③ 旧 client 没有 PAX 扩展时，必须优雅退化到经典字段整秒 * 1000（今天的行为），不能报错也不能产生奇怪的中间值");
            }
            other => panic!("Podfile 应该被记成 File 条目，实际: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir2);
    }
}
