//! workspace 属主管理（docs/runner/01「workspace 所有权（uid/gid）」）——2026-08-28 生产缺陷
//! 的修复主体。设计契约（该文档的「方案（已定）」表）是：runner 配置显式声明 workspace 身份
//! （`workspace_uid`/`workspace_gid`），**所有产生文件的动作都以该身份落地**：目录创建时即
//! chown、changeset/full 落盘后显式 chown（含新建的中间目录）、tar 内自带的 uid/gid 一律忽略。
//!
//! 【为什么这个缺陷能潜伏十天】runner 建 workspace 的每一处都不 chown ⇒ 目录属主 = runner
//! 进程的身份。cc 两台 runner 以 uid 1000 跑（恰好等于构建容器的 --user）⇒ 天然正确；gl 三台
//! 以 root 跑 ⇒ 新建 workspace 全是 root 属主 ⇒ 容器写不进。长期被"构建容器也以 0:0 跑"这个
//! 错误配置掩盖，直到提交端换回正确的 `user = "1000:1000"` 才第一次暴露——**在同一台机器上
//! "对"与"错"不产生任何不同表现**，这正是它十天没人发现的原因（§㊿：runner 池不是同质的）。
//!
//! 【为什么是"事后 chown"而不是"以目标身份 spawn 写入进程"】docs/runner/01 原表的 git 子进程
//! 一栏写的是 `CommandExt::uid/gid` 身份 spawn。本实现选择"照常以 runner 身份写、写完 chown"：
//! 同步落盘逻辑（changeset/full/manifest）是纯 `std::fs` 代码，为切身份全部改成子进程会让
//! "落盘 + 校验 + manifest 最后写"这套崩溃安全顺序穿过进程边界，代价远超收益；chown 是
//! 原子 syscall，且所有调用点都在 `sync_lock` 持有期间，不存在"别人读到 root 属主中间态"的
//! 并发窗口。git 子进程同理（checkout/worktree 以 runner 身份跑，完成后 `chown_tree`）。
//!
//! 【非 root runner 的行为】chown(2) 需要 CAP_CHOWN。runner 以 uid 1000 跑、目标也是
//! 1000 ⇒ `chown_path` 内部先 stat 比对、属主已正确就直接跳过，一个多余的 syscall 都不会发；
//! runner 非 root 且目标 ≠ 自身 ⇒ chown 返回 EPERM，错误**原样向上传播**让同步请求失败——
//! 这是刻意的"会响"（§㊽）：这种配置（非 root runner + 不同的 workspace_uid）自相矛盾，
//! 静默跳过等于把 08-28 的事故换一个形态重新埋回去。
//!
//! 【作用域边界（2026-08-28 qa 现场扫描钉死的口径）】构建容器挂载的是**整个
//! workspace_root**（`docker run -v {workspace_root}:{workspace_root}`），所以 chown 契约
//! 的作用域不是"workspace 目录"，而是 **workspace_root 下构建工具（git/gradle）会读写的
//! 一切路径**。逐项口径：
//! - `ws/…/src` 与其 worktree 元数据、`repos/{project}.git`（含 `worktrees/<name>/`）——
//!   chown（本模块 + `gitbase` 各调用点）。
//! - **bind 挂载源路径**（如 `/srv/forge/cache/<prj>`）——docker 对不存在的源路径会**默默
//!   以 root 建目录**（08-26 runner-pool-1 实测，表现为一个完全不像权限问题的
//!   `FileNotFoundException …lck`），由 `exec/container.rs::ensure_bind_mount_sources`
//!   在 docker run 之前确保存在并 chown。
//! - **`logs/` 明确不 chown**（决策，不是遗漏）：构建容器从不读写 logs/——它是 runner
//!   的私有输出（runner 写、HTTP 出口给人读），把它交给容器身份反而扩大面。契约的意图
//!   是"容器要读写的路径必须以容器身份可用"，不是字面"runner 写的一切"。

use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// runner.toml `[runner]` 段的 `workspace_uid`/`workspace_gid` 解析后的形态。
/// `None/None`（未配置）= 保持现状：目录属主就是 runner 进程自己的身份，不做任何 chown。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkspaceOwner {
    pub uid: Option<u32>,
    pub gid: Option<u32>,
}

impl WorkspaceOwner {
    pub fn from_config(uid: Option<u32>, gid: Option<u32>) -> Self {
        Self { uid, gid }
    }

    /// 未配置 ⇒ 所有 chown 动作都是 no-op（保持 2026-08-28 修复前的行为，现有部署零变化）。
    pub fn is_noop(&self) -> bool {
        self.uid.is_none() && self.gid.is_none()
    }

    fn owns(&self, md: &std::fs::Metadata) -> bool {
        let uid_ok = self.uid.is_none_or(|u| md.uid() == u);
        let gid_ok = self.gid.is_none_or(|g| md.gid() == g);
        uid_ok && gid_ok
    }

    /// 把单个路径（文件或目录）chown 成目标属主。幂等：属主已正确就跳过；路径消失
    /// （并发删改）也不算错——chown 关心的是"现在还在磁盘上的东西"。错误（典型：非 root
    /// runner 配了不同的 uid ⇒ EPERM）原样返回，由调用方决定怎么响。
    pub fn chown_path(&self, path: &Path) -> io::Result<()> {
        if self.is_noop() {
            return Ok(());
        }
        match std::fs::symlink_metadata(path) {
            Ok(md) if self.owns(&md) => return Ok(()),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        }
        std::os::unix::fs::chown(path, self.uid, self.gid)
    }

    /// `create_dir_all` + 把**这次实际新建的那一截目录链**（含所有中间目录）逐级 chown。
    ///
    /// 边界刻意收紧：只 chown「调用前不存在、因此是本次新建」的层级，**绝不**因为"属主
    /// 不对"就向上攀爬去 chown 已存在的祖先——那会把 /srv/forge、甚至文件系统根目录一起
    /// 改掉属主。已存在但属主不对的祖先由 `chown_tree`（显式调用）负责，不由这里顺手扩大
    /// 作用域（§㊶：每一个命令的作用域都大于使用者的意图）。
    pub fn create_dir_all_owned(&self, path: &Path) -> io::Result<()> {
        // 先找出最深的「已存在」祖先——create_dir_all 之后，从它到 path 之间每一级都是新建的。
        let first_existing: Option<&Path> = path.ancestors().skip(1).find(|a| a.symlink_metadata().is_ok());
        std::fs::create_dir_all(path)?;
        if self.is_noop() {
            return Ok(());
        }
        // ancestors() 从深到浅；chown 到「本来就存在的第一级」之前停住。
        for p in path.ancestors() {
            if Some(p) == first_existing || p.parent().is_none() {
                break; // 前者：已存在的祖先不动；后者：文件系统根，永远不 chown
            }
            self.chown_path(p)?;
        }
        Ok(())
    }

    /// 递归把 root（含自身）下所有条目 chown 成目标属主。只对"属主不匹配"的条目发
    /// chown 系统调用（stat 比对在 `chown_path` 内部）——重复调用天然幂等且增量便宜。
    ///
    /// 🔴 **symlink 条目跳过——这条注释 2026-09-07 之前写的是"同步范围内按设计不该有
    /// symlink"，现在已经不成立**（docs/design/26 阶段 2 任务 1：symlink 现在被正式同步，
    /// `sync/changeset.rs`/`sync/full.rs` 都会在 staging/`.incoming/` 里创建真实符号链接，
    /// 这个函数会真的 walk 到它们）。**跳过的真实理由没变，只是不再是"不该出现"**：
    /// `chown(2)` 会**跟随**符号链接去改它指向的目标（而不是符号链接自身），而 symlink
    /// 的目标字符串未必指向一个当前存在的路径（POSIX 允许悬空链接，`Versions/Current`
    /// 这类骨架符号链接在构建早期阶段本来就可能悬空）——对着一个可能不存在的目标发
    /// `chown` 只会白白失败一次，且就算目标存在，跟随过去 chown 的也是完全另一个文件，
    /// 不是这次落盘要处理的对象。用 `lchown`（不跟随）逐个改 symlink 自身属主本可以做得
    /// 更"完整"，但 symlink 自身的属主在这套系统里从未被任何代码读取或依赖（POSIX 权限位
    /// 对 symlink 本身也基本不生效）——不做是"没有消费者就不做"，不是遗漏。
    pub fn chown_tree(&self, root: &Path) -> anyhow::Result<()> {
        self.chown_tree_excluding(root, &[])
    }

    /// 与 [`Self::chown_tree`] 语义相同，但对 `root` 下命中 `skip_top_level_dirs` 的顶层目录
    /// 在深度 1 直接剪枝跳过（不下钻、不 chown），用于 bare 仓库跳过由 `worktree.rs` 独立维护的
    /// `worktrees/` 子树。`root` 自身、其余全部非跳过路径的 symlink 规则与 `EPERM` 向上传播保持不变。
    pub fn chown_tree_excluding(
        &self,
        root: &Path,
        skip_top_level_dirs: &[&str],
    ) -> anyhow::Result<()> {
        if self.is_noop() {
            return Ok(());
        }
        self.chown_path(root)?;
        let walker = walkdir::WalkDir::new(root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| {
                if entry.depth() == 1
                    && entry.file_type().is_dir()
                    && !entry.file_type().is_symlink()
                    && let Some(name) = entry.file_name().to_str()
                    && skip_top_level_dirs.contains(&name)
                {
                    return false;
                }
                true
            });
        for entry in walker {
            let entry = entry.map_err(|e| anyhow::anyhow!("walk {} 失败: {e}", root.display()))?;
            if entry.file_type().is_symlink() {
                continue;
            }
            self.chown_path(entry.path())?;
        }
        Ok(())
    }

    /// 与 [`Self::chown_tree`] 同一入口，但**尊重 sync 受管域 exclude**：命中 GlobSet 的
    /// 排除缓存不 chown，避免 DooD root 产物在非 root runner 上把 `chown(2)` 打成 EPERM
    /// 并把整个 GitBase 打成 INTERNAL。
    ///
    /// 边界（Leader 裁定 2026-10-24，否决合成子路径探针）：
    /// - 叶子/任意路径 `exclude.is_match(rel)` 命中 → 跳过（B3 叶子合同，同一 GlobSet）。
    /// - **目录是否 chown 由真实受管后代决定**，不由 glob 探针猜：
    ///   有任一受管后代 → 严格 chown（含 `build` 配 `build/x` 但存在 `build/source.c`）；
    ///   后代全部被 exclude → 纯缓存目录，目录及其子树均不 chown。
    ///   禁止 `rel/x` 探针：`build/x` 恰命中探针却不排除 `build/source.c`，会误跳目录。
    /// - 空目录**保守严格**（无法证明是缓存）→ 照常 chown。
    /// - 受管路径上的属主错误**仍原样传播**，不全局吞 EPERM。
    /// - `root` 自身（src 根）始终严格 chown；git 元数据由调用方用 [`Self::chown_tree`]
    ///   单独严格处理，不走本方法。
    /// - symlink 仍跳过不跟随；walk 错误原样传播。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn chown_tree_managed(&self, root: &Path, exclude: &globset::GlobSet) -> anyhow::Result<()> {
        self.chown_tree_managed_with_prune(root, exclude, None)
    }

    /// 与 [`Self::chown_tree_managed`] 语义完全等价，但对 `dir_prune` 命中且非空的纯缓存目录整棵剪枝。
    pub fn chown_tree_managed_with_prune(
        &self,
        root: &Path,
        exclude: &globset::GlobSet,
        dir_prune: Option<&globset::GlobSet>,
    ) -> anyhow::Result<()> {
        if self.is_noop() {
            return Ok(());
        }
        self.chown_path(root)?;

        let items = collect_tree_items_with_prune(root, exclude, dir_prune)?;
        let rels: Vec<(String, bool, bool)> = items.iter().map(|it| (it.rel.clone(), it.is_dir, it.is_symlink)).collect();
        let marks = compute_managed_marks(&rels, exclude);

        for (i, it) in items.iter().enumerate() {
            // symlink 永不 chown、不跟随（chown(2) 会改到目标）。但它们已参与结构标记。
            if it.is_symlink {
                continue;
            }
            if it.is_dir {
                if !marks.dir_chown[i] {
                    continue;
                }
                self.chown_path(&it.path)?;
                continue;
            }
            if !marks.file_managed[i] {
                continue;
            }
            self.chown_path(&it.path)?;
        }
        Ok(())
    }
}

/// WalkDir 收集（生产与测试共用）：**含 symlink**（只记标志、不 follow），供受管结构判定
/// 看见真实子项；应用阶段再跳过 symlink 本身。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn collect_tree_items(root: &Path) -> anyhow::Result<Vec<TreeItem>> {
    let empty_exclude = globset::GlobSetBuilder::new().build()?;
    collect_tree_items_with_prune(root, &empty_exclude, None)
}

pub(crate) fn collect_tree_items_with_prune(
    root: &Path,
    exclude: &globset::GlobSet,
    dir_prune: Option<&globset::GlobSet>,
) -> anyhow::Result<Vec<TreeItem>> {
    let mut items = Vec::new();
    let walker = walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            if entry.path() == root || !entry.file_type().is_dir() || entry.file_type().is_symlink() {
                return true;
            }
            let Ok(rel) = entry.path().strip_prefix(root) else {
                return true;
            };
            let Some(rel_str) = rel.to_str() else {
                return true;
            };
            if !crate::sync::should_prune_dir(rel_str, dir_prune, exclude) {
                return true;
            }
            // 严格遵守空目录保守契约：仅当被安全剪枝的目录确认至少存在 1 个子项（非空缓存目录）时才剪掉。
            let is_non_empty = std::fs::read_dir(entry.path())
                .ok()
                .and_then(|mut it| it.next())
                .is_some();
            !is_non_empty
        });
    for entry in walker {
        let entry = entry.map_err(|e| anyhow::anyhow!("walk {} 失败: {e}", root.display()))?;
        if entry.path() == root {
            continue;
        }
        let ft = entry.file_type();
        let rel = entry.path().strip_prefix(root).unwrap_or(entry.path());
        items.push(TreeItem {
            rel: rel.to_string_lossy().into_owned(),
            is_dir: ft.is_dir(),
            is_symlink: ft.is_symlink(),
            path: entry.path().to_path_buf(),
        });
    }
    Ok(items)
}

pub(crate) struct TreeItem {
    pub(crate) rel: String,
    pub(crate) is_dir: bool,
    pub(crate) is_symlink: bool,
    pub(crate) path: std::path::PathBuf,
}

/// 受管域标记（纯函数）。entries 三元：`(rel, is_dir, is_symlink)`。
///
/// - `file_managed[i]`：非目录条目是否受管（含 symlink；`!exclude.is_match(rel)`）
/// - `dir_has_managed`：目录 rel 是否有任一受管后代（**含受管 symlink**）
/// - `dir_has_any_child`：目录 rel 是否有任意真实子项（**含 symlink**，防 symlink-only 目录被当空）
/// - `dir_chown[i]`：目录最终是否参与 chown
pub(crate) struct ManagedMarks {
    pub(crate) file_managed: Vec<bool>,
    pub(crate) dir_chown: Vec<bool>,
    #[cfg(test)]
    pub(crate) dir_has_managed: std::collections::HashSet<String>,
    #[cfg(test)]
    pub(crate) dir_has_any_child: std::collections::HashSet<String>,
}

pub(crate) fn compute_managed_marks(entries: &[(String, bool, bool)], exclude: &globset::GlobSet) -> ManagedMarks {
    let mut dir_has_managed: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut dir_has_any_child: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut file_managed = vec![false; entries.len()];

    for (i, (rel, is_dir, _is_symlink)) in entries.iter().enumerate() {
        // 任意真实子项（文件/目录/symlink）都算——空目录判定不能漏。
        if let Some((parent, _)) = rel.rsplit_once('/') {
            dir_has_any_child.insert(parent.to_string());
        }
        if *is_dir {
            continue;
        }
        if exclude.is_match(rel) {
            continue;
        }
        // 非目录（文件或 symlink）受管：标祖先严格。
        file_managed[i] = true;
        let mut prefix = String::new();
        for comp in rel.split('/') {
            if !prefix.is_empty() {
                dir_has_managed.insert(prefix.clone());
            }
            if prefix.is_empty() {
                prefix = comp.to_string();
            } else {
                prefix.push('/');
                prefix.push_str(comp);
            }
        }
    }

    let mut dir_chown = vec![false; entries.len()];
    for (i, (rel, is_dir, _is_symlink)) in entries.iter().enumerate() {
        if !*is_dir {
            continue;
        }
        // 🔴 有受管后代必须优先于目录自身 exclude：B3 裸规则（如 `build`）只匹配
        // 字面路径不排子孙，`build/source.c` 受管时 `build` 仍须严格 chown。
        let has_managed = dir_has_managed.contains(rel);
        if has_managed {
            dir_chown[i] = true;
            continue;
        }
        if exclude.is_match(rel) {
            continue;
        }
        // 无受管后代：空目录保守严格；纯缓存目录（有子项但全排除）跳过。
        let is_empty = !dir_has_any_child.contains(rel);
        dir_chown[i] = is_empty;
    }

    ManagedMarks {
        file_managed,
        dir_chown,
        #[cfg(test)]
        dir_has_managed,
        #[cfg(test)]
        dir_has_any_child,
    }
}

pub fn current_identity() -> (u32, u32) {
    // SAFETY: geteuid/getegid 是无副作用的只读 syscall，无安全前提。
    unsafe { (libc::geteuid(), libc::getegid()) }
}

/// 测试辅助（root 分支专用）：模拟生产 host 侧 `git config --system --add
/// safe.directory '*'`（docs/runner/06 清单 1.5 的部署前提——chown 之后 runner 自己
/// 的 root git 读 1000 属主的 src/bare 也会触发 dubious ownership，生产靠这条配置兜）。
/// 用 GIT_CONFIG_* 环境变量达到同一效果（等价 system gitconfig）。
///
/// SAFETY（set_var 在 edition 2024 是 unsafe）：只在测试进程内设置；影响面已分析——
/// safe.directory=* 只放宽 git 的属主检查，并行的其它测试操作的仓库都由当前用户自己
/// 拥有（检查本来就通过），不会被这个放宽改变结果。
///
/// 🔴 **写入顺序不是风格，是正确性**（2026-09-02 实测事故）：
/// `GIT_CONFIG_*` 是**进程级全局**状态，而测试是并行跑的。原来的写入顺序是
/// `COUNT → KEY_0 → VALUE_0`，于是存在**两个**无效中间态，**别的测试**的 git
/// 子进程在这两个窗口里 fork 出来就会炸（退出码 128，`fatal: unable to parse
/// command-line config`）——两种都在对照组里实测复现过，不是推演：
/// ```text
///   窗口一：COUNT=1 已写，KEY_0   还没写  ⇒ error: missing config key   GIT_CONFIG_KEY_0
///   窗口二：COUNT=1 已写，VALUE_0 还没写  ⇒ error: missing config value GIT_CONFIG_VALUE_0
/// ```
/// 这个竞态最难查的地方是**失败的不是调用方，是受害者**：本函数只有两个调用点，
/// 而 2026-09-02 在 Linux 上并行跑 `cargo test --workspace` 时挂掉的是
/// `align_to_commit_rejects_unknown_commit_with_need_objects`、
/// `git_base_diff_excludes_paths_matching_sync_exclude_rules` 这些**根本没调用它**的测试
/// （单线程跑则 277 全过）。
///
/// ⇒ 修法是**按构造消除无效中间态**，不是加重试或加锁：
/// git 只在 `i < GIT_CONFIG_COUNT` 时才去看 `GIT_CONFIG_KEY_i`/`VALUE_i`，
/// 所以**先写 KEY/VALUE、最后写 COUNT**——COUNT 落地之前那两个变量对 git 完全惰性
/// （等价 count=0，git 根本不去查），并发读者只可能看到「还没生效」或「已完整生效」，
/// 上面那两个窗口在构造上都不存在。子进程拿的是 fork 那一刻的环境快照，
/// 不存在「git 跑到一半看到变量突变」这回事，所以窗口只有 fork 的那一瞬。
/// 外面再套一个 `Once`：全进程只写一次，把本就不健全的 setenv/getenv 并发窗口压到最小。
///
/// ⚠️ **`Once` 和顺序各修一半，缺一不可**：`Once` 堵的是「两个调用点同时是第一次调用者、
/// 互相打断」；顺序堵的是「写者与**读者**（别的测试 fork git）的交错」——后者 `Once` 管不了。
/// ⚠️ 诚实边界：`set_var` 在多线程下并发修改 environ 数组本身仍有 Rust 官方点名的风险
/// （edition 2024 把它标 unsafe 正是为此）。`Once` 把写者收窄到全进程恰好一次，
/// 大幅压缩但**不可能清零**这层理论风险——那不是本修复的责任范围，别把实测全过
/// 当成对这一层的证明。
///
/// ⚠️ 顺带记一条同族教训：这段代码**只在 `euid == 0` 时被调用**（见 gitbase/worktree.rs
/// 两处调用点），所以开发机（macOS 非 root）上**永远重现不出这个竞态**——
/// 跟同日 `native/facts.rs` 那个「macOS 上不可能出现的 clippy dead_code」是同一族：
/// **在结构上不可能表现出问题的机器上验证，"通过"没有证明力**（docs/testing/09 §73）。
/// 改这里之后，验证必须在 Linux + root 下并行跑。
#[cfg(test)]
pub(crate) fn emulate_production_host_safe_directory() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        // 顺序见上：COUNT 必须最后写。
        std::env::set_var("GIT_CONFIG_KEY_0", "safe.directory");
        std::env::set_var("GIT_CONFIG_VALUE_0", "*");
        std::env::set_var("GIT_CONFIG_COUNT", "1");
    });
}

/// 测试辅助：以 root 运行时，chmod 权限位对 root **没有约束力**（root 绕过 DAC）——
/// "把目录设成 0o555 来制造『当前身份写不进』"这个测试手法在 root 下不成立。
/// 依赖它的测试必须在 root 环境整条跳过（CI 的 rust job 就是 root：.gitlab-ci.yml 无
/// useradd/su、rust:1.91-slim-bookworm 默认用户即 root，2026-08-28 infra 核实——同一天
/// CI 上探针测试五连红正是因为这个）。
///
/// 【为什么是跳过而不是削弱断言】这些测试测的是"目录不可写 ⇒ 探针必须拦住"，前提
/// （不可写目录）在 root 下造不出来就是造不出来——诚实地跳过并说明原因；把断言改弱
/// 让它"通过"才是 §㊱ 那条（"修好测试"和"让测试不再测任何东西"在改的人眼里长得
/// 一模一样）。root 形态下同一个不变量由
/// `child_identity_probe_really_drops_to_another_uid_when_running_as_root` 用
/// "切到别的 uid + root 属主目录"的构造覆盖（非 root 的目标身份不绕过 DAC）。
///
/// 返回 true 表示"当前是 root，调用方应跳过"（原因已打印）。
#[cfg(test)]
pub(crate) fn root_bypasses_dac_skip(test_name: &str) -> bool {
    let (euid, _) = current_identity();
    if euid == 0 {
        eprintln!(
            "跳过 {test_name}：以 root 运行时 0o555 对 DAC 无约束力，造不出『当前身份写不进』\
             的目录——测试前提在 root 下不成立（CI 的 rust job 就是 root，见 .gitlab-ci.yml）。\
             这不是功能缺陷；同一不变量在 root 形态下由 \
             child_identity_probe_really_drops_to_another_uid_when_running_as_root \
             以『切到别的 uid』的构造覆盖。"
        );
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("forge-runner-test-own-{tag}-{}-{}", std::process::id(), id));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn owner_of_current_process() -> WorkspaceOwner {
        let (uid, gid) = current_identity();
        WorkspaceOwner { uid: Some(uid), gid: Some(gid) }
    }

    #[test]
    fn noop_owner_never_touches_anything() {
        let dir = temp_dir("noop");
        std::fs::create_dir_all(&dir).unwrap();
        // noop owner：所有方法必须 Ok 且不产生任何 IO 副作用（这里能验证的只是"不报错"，
        // "没有副作用"由下面 mismatch 分支的对照测试保证）。
        let noop = WorkspaceOwner::default();
        assert!(noop.chown_path(&dir).is_ok());
        assert!(noop.create_dir_all_owned(&dir.join("a/b/c")).is_ok());
        assert!(noop.chown_tree(&dir).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// chown 到当前进程身份（非 root 环境也合法——chown(2) 允许属主把文件 chown 给自己）
    /// 必须成功，且**新建的中间目录逐级都被 chown**——这是"含新建的所有中间目录"那条
    /// 要求的直接验证：只 chown 最末一级的实现对这条测试不成立。
    #[test]
    fn create_dir_all_owned_chowns_every_newly_created_level() {
        let root = temp_dir("chain");
        std::fs::create_dir_all(&root).unwrap();
        let owner = owner_of_current_process();

        let deep = root.join("lv1/lv2/lv3");
        owner.create_dir_all_owned(&deep).expect("chown 到自身身份应当成功");

        for level in [&root.join("lv1"), &root.join("lv1/lv2"), &deep] {
            let md = std::fs::symlink_metadata(level).unwrap();
            assert!(owner.owns(&md), "{} 应该已被 chown（新建的每一级都要 chown，不只最末一级）", level.display());
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 已存在的祖先**必须**保持原样——create_dir_all_owned 的作用域只有"本次新建的那一截"，
    /// 向上攀爬去 chown 已存在目录（哪怕属主"不对"）是明确禁止的行为（§㊶）。
    #[test]
    fn create_dir_all_owned_never_chowns_pre_existing_ancestors() {
        let root = temp_dir("scope");
        std::fs::create_dir_all(&root).unwrap();
        // 把祖先设成一个（对当前进程而言）必然不匹配的属主目标——非 root 下这个 chown 会
        // EPERM 失败，所以这里反过来验证：给 owner 一个与 root 目录属主不同的 uid，
        // create_dir_all_owned 必须**只**在新建层级上失败（错误来自 lv1 的 chown），
        // 而不是把 root 自己也 chown 了。root 下用"root 属主"判定：先记下 root 原属主。
        let root_md_before = std::fs::symlink_metadata(&root).unwrap();
        let (before_uid, before_gid) = (root_md_before.uid(), root_md_before.gid());

        // 一个当前进程（若非 root）必然无权 chown 的目标：uid = 自身+1。root 进程下这个
        // chown 会成功——所以断言按 euid 区分对待（见下），两种环境各自锁住"root 不被改属主"
        // 这条不变量，CI 不需要 root。
        let (euid, _) = current_identity();
        let owner = WorkspaceOwner { uid: Some(euid.wrapping_add(1)), gid: None };
        let _ = owner.create_dir_all_owned(&root.join("new/child"));

        let root_md_after = std::fs::symlink_metadata(&root).unwrap();
        assert_eq!((root_md_after.uid(), root_md_after.gid()), (before_uid, before_gid), "已存在的祖先绝不能被顺手 chown");
        // 新建的那一截（new/、new/child）：非 root 下 chown 会 EPERM（上面的返回值被忽略是
        // 有意的——这条测试只锁"作用域不含已存在祖先"）；root 进程下则真被 chown，同样
        // 不涉及 root 自身。
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 非 root 进程 chown 给别的 uid 必须**响**（EPERM 向上传播），不能静默吞掉——静默吞掉
    /// 等于把 08-28 的事故换个形态埋回去（错误配置的 runner 看起来一切正常）。
    /// root 进程下这条测试退化为"chown 成功且属主真的变了"——同样是有信息的断言。
    #[test]
    fn chown_path_propagates_eperm_for_mismatched_owner_on_non_root() {
        let root = temp_dir("eperm");
        std::fs::create_dir_all(&root).unwrap();
        let (euid, _) = current_identity();
        let owner = WorkspaceOwner { uid: Some(euid.wrapping_add(1)), gid: None };
        let result = owner.chown_path(&root);
        if euid == 0 {
            // root：chown 应当真的生效（这是修复在生产 gl 三台上的主路径）。
            result.expect("root 进程 chown 应当成功");
            let md = std::fs::symlink_metadata(&root).unwrap();
            assert_eq!(md.uid(), euid.wrapping_add(1), "root 下 chown 必须真的改属主，不是静默 no-op");
        } else {
            let err = result.expect_err("非 root 进程 chown 给别的 uid 必须报 EPERM，不能静默跳过");
            assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "应当是权限错误，实际: {err}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// chown_tree 覆盖嵌套的文件和目录（不只根目录自己）。
    #[test]
    fn chown_tree_covers_nested_files_and_directories() {
        let root = temp_dir("tree");
        std::fs::create_dir_all(root.join("d1/d2")).unwrap();
        std::fs::write(root.join("d1/f.txt"), b"x").unwrap();
        std::fs::write(root.join("d1/d2/g.txt"), b"y").unwrap();
        // chmod 不影响属主断言，这里只关心 chown。
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();

        let owner = owner_of_current_process();
        owner.chown_tree(&root).expect("chown 到自身身份应当成功");

        for p in [&root, &root.join("d1"), &root.join("d1/d2"), &root.join("d1/f.txt"), &root.join("d1/d2/g.txt")] {
            let md = std::fs::symlink_metadata(p).unwrap();
            assert!(owner.owns(&md), "{} 应该已被 chown", p.display());
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// chown_tree 遇到 symlink 跳过、不跟随（chown(2) 跟随符号链接会改到目标文件去）。
    #[test]
    fn chown_tree_skips_symlinks() {
        let root = temp_dir("symlink");
        std::fs::create_dir_all(&root).unwrap();
        let target = root.join("real.txt");
        std::fs::write(&target, b"x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, root.join("link")).unwrap();

        let owner = owner_of_current_process();
        owner.chown_tree(&root).expect("symlink 不该让 chown_tree 失败");

        let _ = std::fs::remove_dir_all(&root);
    }

    fn exclude_set(patterns: &[&str]) -> globset::GlobSet {
        let mut builder = globset::GlobSetBuilder::new();
        for p in patterns {
            builder.add(globset::Glob::new(p).unwrap());
        }
        builder.build().unwrap()
    }

    fn marks_for(entries: &[(&str, bool)], exclude: &globset::GlobSet) -> ManagedMarks {
        let v: Vec<(String, bool, bool)> = entries.iter().map(|(r, d)| (r.to_string(), *d, false)).collect();
        compute_managed_marks(&v, exclude)
    }

    fn marks_for_full(entries: &[(&str, bool, bool)], exclude: &globset::GlobSet) -> ManagedMarks {
        let v: Vec<(String, bool, bool)> = entries.iter().map(|(r, d, s)| (r.to_string(), *d, *s)).collect();
        compute_managed_marks(&v, exclude)
    }

    /// 纯函数结构断言：Leader 反例 `build/x` 排除 + `build/source.c` 受管 → build 目录必须 chown。
    #[test]
    fn managed_marks_partial_exclude_marks_dir_for_managed_descendant() {
        let exclude = exclude_set(&["build/x"]);
        let m = marks_for(&[("build", true), ("build/x", false), ("build/source.c", false)], &exclude);
        assert!(m.file_managed[2], "source.c 受管");
        assert!(!m.file_managed[1], "x 被排除");
        assert!(m.dir_chown[0], "build 有受管后代 → 必须 chown");
    }

    /// 裸规则反例：exclude=["build"] 只排字面 build，不排子孙；build/source.c 受管 → 目录仍严格。
    #[test]
    fn managed_marks_bare_exclude_dir_with_managed_descendant_still_strict() {
        let exclude = exclude_set(&["build"]);
        let m = marks_for(&[("build", true), ("build/source.c", false)], &exclude);
        assert!(m.file_managed[1], "B3 裸规则不排子孙，source.c 受管");
        assert!(m.dir_has_managed.contains("build"), "祖先已标受管后代");
        assert!(m.dir_chown[0], "有受管后代时目录自身 exclude 不得压过严格性");
    }

    /// 负向锁定：无受管后代且自身被 exclude 命中 → 仍排除域不碰（防修正过头）。
    #[test]
    fn managed_marks_bare_exclude_dir_without_managed_descendant_stays_excluded() {
        let exclude = exclude_set(&["build", "build/**"]);
        let m = marks_for(&[("build", true), ("build/guard", false)], &exclude);
        assert!(!m.file_managed[1], "guard 被排除");
        assert!(!m.dir_chown[0], "无受管后代+本体命中 → 不 chown");
    }

    /// `build/**` 全排除 → build / build/deep 均不 chown。
    #[test]
    fn managed_marks_full_exclude_leaves_dir_unmarked() {
        let exclude = exclude_set(&["build/**"]);
        let m = marks_for(
            &[("build", true), ("build/guard", false), ("build/deep", true), ("build/deep/a.o", false)],
            &exclude,
        );
        assert!(!m.dir_chown[0], "纯缓存 build 不 chown");
        assert!(!m.dir_chown[2], "纯缓存 build/deep 不 chown");
    }

    /// 深层受管文件 → 所有祖先目录严格。
    #[test]
    fn managed_marks_deep_managed_file_marks_all_ancestors() {
        let exclude = exclude_set(&["build/**"]);
        let m = marks_for(&[("a", true), ("a/b", true), ("a/b/c.txt", false)], &exclude);
        assert!(m.dir_chown[0] && m.dir_chown[1], "祖先目录均严格");
    }

    /// mixed/cache/** 布局：mixed 严格、mixed/cache 跳过。
    #[test]
    fn managed_marks_mixed_layout_splits_managed_vs_cache() {
        let exclude = exclude_set(&["mixed/cache/**"]);
        let m = marks_for(
            &[("mixed", true), ("mixed/keep.txt", false), ("mixed/cache", true), ("mixed/cache/c.bin", false)],
            &exclude,
        );
        assert!(m.dir_chown[0], "mixed 有受管后代 → 严格");
        assert!(!m.dir_chown[2], "mixed/cache 纯缓存 → 跳过");
    }

    /// 空目录保守严格。
    #[test]
    fn managed_marks_empty_dir_conservative_strict() {
        let exclude = exclude_set(&["build/**"]);
        let m = marks_for(&[("empty", true)], &exclude);
        assert!(!m.dir_has_any_child.contains("empty"));
        assert!(m.dir_chown[0], "空目录保守严格 chown");
    }

    /// QA 强化护栏所依赖的 GlobSet 边界：`symlink-only-cache/**` 对目录本体 false、对叶子 true。
    /// 若目录本体也被 exclude 直接命中，会绕过"symlink-only 被当空目录"的误判面。
    #[test]
    fn managed_marks_qa_guard_glob_boundary_dir_false_leaf_true() {
        let exclude = exclude_set(&["symlink-only-cache/**"]);
        assert!(!exclude.is_match("symlink-only-cache"), "目录本体不得被 symlink-only-cache/** 命中");
        assert!(exclude.is_match("symlink-only-cache/guard-link"), "叶子必须命中");
        let m = marks_for_full(
            &[
                ("symlink-only-cache", true, false),
                ("symlink-only-cache/guard-link", false, true),
            ],
            &exclude,
        );
        assert!(m.dir_has_any_child.contains("symlink-only-cache"), "symlink 算子项");
        assert!(!m.dir_chown[0], "纯缓存 symlink-only 目录不 chown");
    }

    /// symlink-only 纯缓存目录不得被当空目录：build/ 仅含被排除 symlink → dir_chown=false。
    #[test]
    fn managed_marks_symlink_only_cache_dir_not_treated_as_empty() {
        let exclude = exclude_set(&["build/**"]);
        let m = marks_for_full(
            &[("build", true, false), ("build/link.o", false, true)],
            &exclude,
        );
        assert!(m.dir_has_any_child.contains("build"), "symlink 算真实子项");
        assert!(!m.file_managed[1], "被排除 symlink 不受管");
        assert!(!m.dir_chown[0], "symlink-only 排除缓存目录不得当空目录保守 chown");
    }

    /// 未排除 symlink 作为受管条目 → 祖先目录严格。
    #[test]
    fn managed_marks_unexcluded_symlink_marks_ancestor_strict() {
        let exclude = exclude_set(&["build/**"]);
        let m = marks_for_full(
            &[("lib", true, false), ("lib/keep.link", false, true)],
            &exclude,
        );
        assert!(m.file_managed[1], "未排除 symlink 受管");
        assert!(m.dir_chown[0], "受管 symlink 祖先必须严格");
    }

    /// 真 WalkDir 收集（生产同一 collect_tree_items）：symlink-only 纯缓存目录不 EPERM。
    #[test]
    fn chown_tree_managed_real_walk_symlink_only_cache_dir() {
        let root = temp_dir("sym-cache");
        std::fs::create_dir_all(root.join("build")).unwrap();
        std::fs::write(root.join("target.bin"), b"t").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("target.bin"), root.join("build/link.o")).unwrap();
        std::fs::write(root.join("Main.java"), b"class M {}").unwrap();

        let exclude = exclude_set(&["build/**"]);
        // 生产同一收集管线：真 WalkDir → items → marks。
        let items = collect_tree_items(&root).expect("collect");
        let rels: Vec<(String, bool, bool)> = items.iter().map(|it| (it.rel.clone(), it.is_dir, it.is_symlink)).collect();
        let link_idx = items.iter().position(|it| it.rel == "build/link.o").expect("symlink 必须被收集");
        assert!(items[link_idx].is_symlink, "链接条目确存在且 is_symlink");
        let build_idx = items.iter().position(|it| it.rel == "build").expect("build 目录");
        let m = compute_managed_marks(&rels, &exclude);
        assert!(m.dir_has_any_child.contains("build") || rels.iter().any(|(r, _d, s)| *s && r.starts_with("build/")), "any_child 计入 symlink");
        assert!(!m.dir_chown[build_idx], "纯缓存 build any_child=true ∧ dir_chown=false");
        assert!(!m.file_managed[link_idx], "被排除 symlink 不受管");

        let owner = owner_of_current_process();
        owner.chown_tree_managed(&root, &exclude).expect("symlink-only 缓存目录不得触发错误");
        assert!(root.join("build/link.o").symlink_metadata().unwrap().file_type().is_symlink(), "symlink 保留");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 真 WalkDir + 受管 symlink：祖先目录结构判定严格（同 UID 不证明 chown 未发生）。
    #[test]
    fn chown_tree_managed_real_walk_managed_symlink_ancestor() {
        let root = temp_dir("sym-mixed");
        std::fs::create_dir_all(root.join("lib")).unwrap();
        std::fs::write(root.join("real.txt"), b"r").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("real.txt"), root.join("lib/keep.link")).unwrap();
        let exclude = exclude_set(&["build/**"]);

        let items = collect_tree_items(&root).expect("collect");
        let rels: Vec<(String, bool, bool)> = items.iter().map(|it| (it.rel.clone(), it.is_dir, it.is_symlink)).collect();
        let link_idx = items.iter().position(|it| it.rel == "lib/keep.link").expect("symlink 必须被收集");
        assert!(items[link_idx].is_symlink);
        let lib_idx = items.iter().position(|it| it.rel == "lib").expect("lib 目录");
        let m = compute_managed_marks(&rels, &exclude);
        assert!(m.file_managed[link_idx], "未排除 symlink 受管");
        assert!(m.dir_has_managed.contains("lib"), "受管 symlink 祖先 has_managed=true");
        assert!(m.dir_chown[lib_idx], "受管 lib dir_chown=true");

        let owner = owner_of_current_process();
        owner.chown_tree_managed(&root, &exclude).expect("受管 symlink 祖先处理不应失败");
        // ⚠️ 同 UID：chown/跳过结果无错误级判别力；结构判定已由上面 marks 断言承担。
        assert!(root.join("lib/keep.link").symlink_metadata().unwrap().file_type().is_symlink());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 行为级结构回归（同 UID）：只锁"缓存不删、受管文件在、函数 Ok"。
    /// ⚠️ 同 UID 下 stat 短路，对「build 本体是否被 chown」无错误级判别力；
    /// 该判别由 QA empty-src 真 root 护栏承担（旧实现 EPERM 红已归档为反例）。
    #[test]
    fn chown_tree_managed_same_uid_structure_regression() {
        let root = temp_dir("excl-dir");
        std::fs::create_dir_all(root.join("build/deep")).unwrap();
        std::fs::write(root.join("build/guard"), b"x").unwrap();
        std::fs::write(root.join("Main.java"), b"class M {}").unwrap();

        let exclude = exclude_set(&["build/**"]);
        let owner = owner_of_current_process();
        owner.chown_tree_managed(&root, &exclude).expect("同 UID 结构回归不应失败");
        assert!(root.join("build/guard").exists(), "排除缓存不得被删除");
        let main = std::fs::symlink_metadata(root.join("Main.java")).unwrap();
        assert!(owner.owns(&main), "受管文件在树内");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// root 严格点传播合同：euid+1 下 chown_tree_managed 必 Err。
    /// ⚠️ 错误来源 = root 无条件 chown_path(root) 先行 EPERM，不是树内逻辑。
    #[test]
    fn chown_tree_managed_root_entry_strict_propagates() {
        let root = temp_dir("root-strict");
        std::fs::create_dir_all(root.join("lib")).unwrap();
        std::fs::write(root.join("lib/keep.txt"), b"x").unwrap();
        let exclude = exclude_set(&["build/**"]);
        let (euid, _) = current_identity();
        let owner = WorkspaceOwner { uid: Some(euid.wrapping_add(1)), gid: None };
        let result = owner.chown_tree_managed(&root, &exclude);
        if euid == 0 {
            result.expect("root 进程 chown 应当成功");
        } else {
            let err = result.expect_err("非 root 对异主 root 根必须 Err");
            assert_eq!(err.downcast_ref::<io::Error>().map(|e| e.kind()), Some(io::ErrorKind::PermissionDenied));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn chown_tree_managed_with_prune_skips_non_empty_cache_and_keeps_empty_dir_and_bare_build() {
        let root = temp_dir("prune-parity");
        std::fs::create_dir_all(root.join("app/build/intermediates")).unwrap();
        std::fs::write(root.join("app/build/intermediates/x.dex"), b"dex").unwrap();
        std::fs::create_dir_all(root.join("empty_build")).unwrap();
        std::fs::create_dir_all(root.join("build")).unwrap();
        std::fs::write(root.join("build/source.c"), b"int x;").unwrap();

        // 1) 安全递归规则：`app/build/**` 与非空 `build/**` 必须被剪掉，而空目录 `empty_build` 仍保守保留。
        let patterns = vec!["**/build/**".to_string(), "empty_build/**".to_string()];
        let exclude = exclude_set(&["**/build/**", "empty_build/**"]);
        let dir_prune = crate::sync::build_safe_dir_prune_set(&patterns);
        assert!(dir_prune.is_some());

        let items_pruned = super::collect_tree_items_with_prune(&root, &exclude, dir_prune.as_ref()).unwrap();
        assert!(!items_pruned.iter().any(|it| it.rel.starts_with("app/build/intermediates")), "非空缓存子树必须被剪掉");
        assert!(!items_pruned.iter().any(|it| it.rel.starts_with("build/source.c")), "**/build/** 匹配根级非空 build/ 时也应安全剪枝");
        assert!(items_pruned.iter().any(|it| it.rel == "empty_build"), "空目录必须保守保留以执行 strict chown");

        let owner = owner_of_current_process();
        owner.chown_tree_managed_with_prune(&root, &exclude, dir_prune.as_ref()).unwrap();

        // 2) 非递归规则 `build/` 不进入剪枝集合，`build/source.c` 必须完整保留。
        let bare_patterns = vec!["build/".to_string()];
        let bare_exclude = exclude_set(&["build/"]);
        let bare_prune = crate::sync::build_safe_dir_prune_set(&bare_patterns);
        assert!(bare_prune.is_none());
        let items_bare = super::collect_tree_items_with_prune(&root, &bare_exclude, bare_prune.as_ref()).unwrap();
        assert!(items_bare.iter().any(|it| it.rel == "build/source.c"), "非递归规则 build/ 下受管叶子 build/source.c 绝不可丢失");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 验证 `chown_tree_excluding`：
    /// 1. 跳过顶层 `worktrees/` 子树（不进入扫描、不改其下文件属主）；
    /// 2. 仍严格处理 `root` 自身及其他非跳过路径（含 `EPERM` 向上传播 / root 属主变更）。
    #[test]
    fn chown_tree_excluding_skips_named_top_level_dir_while_covering_other_paths() {
        let root = temp_dir("excluding-worktrees");
        let objects_file = root.join("objects/aa/obj1");
        let slot_ref_file = root.join("refs/forge/ws/prj_1/wst_1");
        let wt_locked_dir = root.join("worktrees/wt1/locked");
        let wt_nested_file = wt_locked_dir.join("nested.txt");
        std::fs::create_dir_all(objects_file.parent().unwrap()).unwrap();
        std::fs::create_dir_all(slot_ref_file.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&wt_locked_dir).unwrap();
        std::fs::write(&objects_file, b"obj").unwrap();
        std::fs::write(&slot_ref_file, b"ref").unwrap();
        std::fs::write(&wt_nested_file, b"wt").unwrap();

        let (euid, _) = current_identity();
        if euid == 0 {
            let target_uid = euid.wrapping_add(1);
            let owner = WorkspaceOwner { uid: Some(target_uid), gid: None };
            owner
                .chown_tree_excluding(&root, &["worktrees"])
                .expect("root 下 chown_tree_excluding 应成功");
            assert_eq!(std::fs::symlink_metadata(&root).unwrap().uid(), target_uid);
            assert_eq!(std::fs::symlink_metadata(&objects_file).unwrap().uid(), target_uid);
            assert_eq!(std::fs::symlink_metadata(&slot_ref_file).unwrap().uid(), target_uid);
            assert_eq!(
                std::fs::symlink_metadata(&wt_nested_file).unwrap().uid(),
                0,
                "被跳过的 worktrees/ 下文件属主绝不能被修改"
            );
        } else {
            // 非 root：给 worktrees 下的子目录设 0o000，若 WalkDir 进入必报 PermissionDenied。
            std::fs::set_permissions(&wt_locked_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
            let current_owner = owner_of_current_process();
            let excl_res = current_owner.chown_tree_excluding(&root, &["worktrees"]);
            let full_res = current_owner.chown_tree(&root);
            // 无论断言结果如何先恢复权限，避免临时目录删不掉。
            std::fs::set_permissions(&wt_locked_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

            excl_res.expect("chown_tree_excluding 跳过 worktrees/ 后不得触发其下不可读目录的 walk 错误");
            assert!(
                full_res.is_err(),
                "对照：不跳过的 chown_tree 必须因进入 worktrees/ 不可读目录而报错"
            );

            // 非跳过路径上的 EPERM 必须继续向上传播。
            let mismatch = WorkspaceOwner { uid: Some(euid.wrapping_add(1)), gid: None };
            let err = mismatch
                .chown_tree_excluding(&root, &["worktrees"])
                .expect_err("非跳过路径的 EPERM 必须向上传播");
            assert!(
                err.chain().any(|c| {
                    c.downcast_ref::<std::io::Error>()
                        .is_some_and(|ioe| ioe.kind() == std::io::ErrorKind::PermissionDenied)
                }),
                "预期 PermissionDenied，实际: {err:#}"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}
