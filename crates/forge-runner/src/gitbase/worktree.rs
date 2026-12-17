//! `POST /v1/sync/:project/git-base` 的对齐逻辑（docs/runner/01「checkout 方式选型：git
//! worktree」「对齐的具体动作」）。**调用前提：调用方已持有 `ws.sync_lock` 和该 project 的
//! `GitRepo::lock`**（顺序：先 `sync_lock` 后 `repo.lock`，见 `api/git.rs` 文档注释）——
//! 本函数不加锁。
//!
//! 【B6 不在这批】docs/runner/04「全量 tar 之后如何恢复 git worktree（B6）」——把 `full`
//! 覆盖过的 workspace 当"未提交改动"保留——**这批不实现**（team-lead：先假设"永远是首次
//! worktree add"这条主路径）。但下面 `align_to_commit` 里**每次都无条件跑 `worktree
//! prune`**，会顺带吸收 B6 场景里最危险的那部分表现：full 覆盖后 `{ws}/src/.git` 指针
//! 丢失，但 bare 仓库那边的 worktree 注册元数据**不会跟着消失**（这是 git 自己的行为，
//! 不是我们的 bug）——不 prune 的话，下一次 `worktree add` 到同一路径会因为"已注册"报一个
//! 协议没定义的错；prune 之后再 add，最坏情况是 `full` 留下的内容跟目标 commit 冲突，
//! 会落进已经设计好的 `CHECKOUT_CONFLICT` 分支——这不是实现 B6 的算法（没有把 full 留下
//! 的内容当"未提交改动"特殊保留），只是让"首次"这条路径的行为不会在撞见陈旧注册时报一个
//! 没有归宿的错误。

use std::path::Path;

use anyhow::Result;

#[derive(Debug)]
pub enum ApplyError {
    /// docs/runner/02「409 NEED_OBJECTS：bare 中无该 commit → client 先走 git-bundle 再
    /// 重试本请求」。
    NeedObjects,
    /// docs/runner/02「409 CHECKOUT_CONFLICT：本地未提交改动与 checkout 冲突 → client
    /// 降级全量 tar」。
    CheckoutConflict { detail: String },
    /// bare 仓库对象或 pack 文件损坏（如 `packed object ... is corrupt`、`bad object`），
    /// 属于需要运维修复或重建仓库的服务端故障，绝不能误判成 CHECKOUT_CONFLICT 降级全量 tar。
    RepoCorrupt { detail: String },
    /// 旧 `src/` 既删不掉也挪不走（如父目录不可写）。通常由容器 root 属主引发且父目录权限
    /// 也异常；复用 `sync::clear_or_rotate_scratch` 把路径和原因透传给调用方。
    Scratch(crate::sync::ScratchBlocked),
    Io(anyhow::Error),
}

#[derive(Debug)]
pub struct ApplyOutcome {
    pub src_dir: std::path::PathBuf,
    /// 本次对齐是否跳过了 `git checkout`（即 `HEAD` 本身已处于 `base_commit` 且 worktree 元数据健康）。
    pub reused_same_commit: bool,
    /// 对齐前的旧 HEAD（首次创建或旧 worktree 损坏时为 `None`）。
    pub old_head: Option<String>,
}

const STAGING_DIR: &str = ".checkout-incoming";
const LOCAL_CHOWN_MAX_PATHS: usize = 1000;

/// 判断 git stderr / 错误详情是否属于 bare 仓库对象或 pack 损坏（不区分大小写）。
pub fn is_git_repo_corrupt(detail: &str) -> bool {
    const CORRUPT_PATTERNS: &[&str] = &[
        "is corrupt",
        "inflate: data stream error",
        "pack has bad object",
        "incorrect data check",
        "corrupt loose object",
        "bad object",
        "unable to read sha1 file",
        "missing blob",
        "missing tree",
        "missing commit",
    ];
    let lower = detail.to_ascii_lowercase();
    CORRUPT_PATTERNS.iter().any(|pat| lower.contains(pat))
}

/// 让 `{ws}/src` 对齐到 `base_commit`。**不负责 manifest 重建**——那是调用方
/// （`api/git.rs::git_base`）的事，这里只管 workspace 里的文件树和 git 元数据。
#[cfg_attr(not(test), allow(dead_code))]
pub async fn align_to_commit(
    repo_dir: &Path,
    ws_dir: &Path,
    base_commit: &str,
    owner: &crate::ownership::WorkspaceOwner,
    exclude: &globset::GlobSet,
) -> Result<ApplyOutcome, ApplyError> {
    align_to_commit_with_prune(repo_dir, ws_dir, base_commit, owner, exclude, None).await
}

async fn resolve_worktree_gitdir(src: &Path) -> Option<std::path::PathBuf> {
    tokio::fs::read_to_string(src.join(".git"))
        .await
        .ok()
        .and_then(|pointer| pointer.trim().strip_prefix("gitdir:").map(|p| std::path::PathBuf::from(p.trim())))
}

async fn fast_detached_head(gitdir: &Path, src: &Path) -> Option<String> {
    if let Ok(head_raw) = tokio::fs::read_to_string(gitdir.join("HEAD")).await {
        let trimmed = head_raw.trim();
        if (trimmed.len() == 40 || trimmed.len() == 64) && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(trimmed.to_string());
        }
    }
    super::run_git_in(src, &["rev-parse", "HEAD"], super::GIT_META_TIMEOUT)
        .await
        .ok()
        .map(|s| s.trim().to_string())
}

fn chown_gitdir_and_root(
    owner: &crate::ownership::WorkspaceOwner,
    src: &Path,
    gitdir: Option<&Path>,
) -> anyhow::Result<()> {
    owner.chown_path(src)?;
    if let Some(gd) = gitdir {
        owner.chown_tree(gd)?;
        if let Some(parent) = gd.parent() {
            owner.chown_path(parent)?;
        }
    }
    Ok(())
}

fn chown_changed_paths_scoped(
    owner: &crate::ownership::WorkspaceOwner,
    src: &Path,
    exclude: &globset::GlobSet,
    changed_paths: &[String],
) -> anyhow::Result<()> {
    if owner.is_noop() {
        return Ok(());
    }
    owner.chown_path(src)?;
    let mut dirs = std::collections::BTreeSet::new();
    for rel in changed_paths {
        if exclude.is_match(rel) {
            continue;
        }
        let full = src.join(rel);
        if let Ok(meta) = std::fs::symlink_metadata(&full)
            && !meta.file_type().is_symlink()
        {
            owner.chown_path(&full)?;
        }
        let mut parent = Path::new(rel.as_str()).parent();
        while let Some(p) = parent {
            if p.as_os_str().is_empty() {
                break;
            }
            if !dirs.insert(p.to_path_buf()) {
                break;
            }
            parent = p.parent();
        }
    }
    for dir_rel in dirs {
        let dir_str = dir_rel.to_string_lossy();
        if exclude.is_match(&*dir_str) {
            continue;
        }
        let full = src.join(&dir_rel);
        if let Ok(meta) = std::fs::symlink_metadata(&full)
            && meta.file_type().is_dir()
            && !meta.file_type().is_symlink()
        {
            owner.chown_path(&full)?;
        }
    }
    Ok(())
}

pub async fn align_to_commit_with_prune(
    repo_dir: &Path,
    ws_dir: &Path,
    base_commit: &str,
    owner: &crate::ownership::WorkspaceOwner,
    exclude: &globset::GlobSet,
    dir_prune: Option<&globset::GlobSet>,
) -> Result<ApplyOutcome, ApplyError> {
    // ① NEED_OBJECTS 检查——bare 里没有这个 commit，client 该先走 git-bundle。
    let exists = super::run_git_in(repo_dir, &["cat-file", "-e", &format!("{base_commit}^{{commit}}")], super::GIT_META_TIMEOUT).await;
    if exists.is_err() {
        return Err(ApplyError::NeedObjects);
    }

    let src = ws_dir.join("src");
    let git_pointer = src.join(".git");

    // P1 同 commit 快速短路：若 src/.git 存在、worktree gitdir 元数据健康、且 HEAD 已等于 base_commit，
    // 则跳过无谓的 `git worktree prune`、`git checkout --detach` 与全盘 `chown_tree_managed`，
    // 只修正 `src/` 根与 worktree metadata gitdir 属主（< 1ms）。后续 sha256/Stat-Cache 对账仍保底一致性。
    let mut old_head: Option<String> = None;
    let mut reused_same_commit = false;
    if git_pointer.exists()
        && let Some(gitdir) = resolve_worktree_gitdir(&src).await
        && gitdir.join("HEAD").exists()
        && let (Ok(canon_gitdir), Ok(canon_repo)) = (gitdir.canonicalize(), repo_dir.canonicalize())
        && canon_gitdir.starts_with(&canon_repo)
        && let Some(head) = fast_detached_head(&gitdir, &src).await
    {
        if head == base_commit {
            reused_same_commit = true;
            let owner = *owner;
            let src_for_chown = src.clone();
            tokio::task::spawn_blocking(move || chown_gitdir_and_root(&owner, &src_for_chown, Some(&gitdir)))
                .await
                .expect("chown_gitdir_and_root 任务 panic")
                .map_err(ApplyError::Io)?;
            return Ok(ApplyOutcome { src_dir: src, reused_same_commit, old_head: Some(head) });
        }
        old_head = Some(head);
    }

    // 【无条件 prune，见文件头注释】覆盖 B6 边缘表现 + 陈旧 worktree 注册自愈。
    let _ = super::run_git_in(repo_dir, &["worktree", "prune"], super::GIT_META_TIMEOUT).await;

    let is_first_time = !git_pointer.exists();
    if is_first_time {
        align_first_time(repo_dir, ws_dir, &src, base_commit).await?;
    } else {
        if old_head.is_none() {
            old_head = super::run_git_in(&src, &["rev-parse", "HEAD"], super::GIT_META_TIMEOUT)
                .await
                .ok()
                .map(|s| s.trim().to_string());
        }
        align_incremental(&src, base_commit).await?;
    }

    let worktree_gitdir = resolve_worktree_gitdir(&src).await;
    // 切换 commit 时，优先使用 git diff 变更路径进行局部精确 chown，超出阈值或首次建树再走带剪枝的全树 chown。
    let scoped_changed = if !is_first_time && !owner.is_noop() && let Some(ref old) = old_head {
        super::run_git_in(repo_dir, &["-c", "core.quotepath=false", "diff", "--name-only", old, base_commit], super::GIT_META_TIMEOUT)
            .await
            .ok()
            .and_then(|out| {
                let paths: Vec<String> = out.lines().filter(|l| !l.is_empty()).map(|l| l.to_string()).collect();
                (paths.len() <= LOCAL_CHOWN_MAX_PATHS).then_some(paths)
            })
    } else {
        None
    };

    let owner = *owner;
    let src_for_chown = src.clone();
    let exclude_for_chown = exclude.clone();
    let prune_for_chown = dir_prune.cloned();
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        if let Some(paths) = scoped_changed {
            chown_changed_paths_scoped(&owner, &src_for_chown, &exclude_for_chown, &paths)?;
        } else {
            owner.chown_tree_managed_with_prune(&src_for_chown, &exclude_for_chown, prune_for_chown.as_ref())?;
        }
        if let Some(gitdir) = worktree_gitdir.as_deref() {
            owner.chown_tree(gitdir)?;
            if let Some(parent) = gitdir.parent() {
                owner.chown_path(parent)?;
            }
        }
        Ok(())
    })
    .await
    .expect("chown_tree 任务 panic")
    .map_err(ApplyError::Io)?;

    Ok(ApplyOutcome { src_dir: src, reused_same_commit, old_head: if is_first_time { None } else { old_head } })
}

/// "首次"：staging + 原子切换。**不是裸 `worktree add` 到 `{ws}/src`**——用一个临时路径
/// 先做完整个（慢、可能耗时到 `GIT_CHECKOUT_TIMEOUT` 量级的）checkout，成功了才切换到
/// 最终路径，把 kill 风险从"慢的内容具体化阶段"移出去，跟 `full.rs` 的两次 rename 是
/// 同一个思路，但**不能直接照抄文件系统 rename**——worktree 的注册信息（bare 仓库里
/// `worktrees/{name}/gitdir` 等元数据）是按路径记的，裸 `rename` 只挪了目录，bare 那边
/// 仍然记着旧路径，之后任何 worktree 操作都会错位。**必须用 `git worktree move`**（实测
/// 验证过：它会同时更新元数据和挪目录，挪完之后 `git status` 在新路径下正常工作）。
async fn align_first_time(repo_dir: &Path, ws_dir: &Path, src: &Path, base_commit: &str) -> Result<(), ApplyError> {
    let staging = ws_dir.join(STAGING_DIR);
    // 自愈：不指望上一次中断的尝试自己清干净——`worktree add` 对一个已存在的非空目录会
    // 直接拒绝（实测过），所以这里先物理删掉残留目录（`prune` 只清 bare 那边的元数据，
    // 不清 workspace 这边的残留文件，两者要分别处理）。
    let _ = tokio::fs::remove_dir_all(&staging).await;

    if let Err(err) =
        super::run_git_in(repo_dir, &["worktree", "add", "--detach", &staging.display().to_string(), base_commit], super::GIT_CHECKOUT_TIMEOUT).await
    {
        let _ = tokio::fs::remove_dir_all(&staging).await;
        let detail = err.to_string();
        if is_git_repo_corrupt(&detail) {
            return Err(ApplyError::RepoCorrupt { detail });
        }
        return Err(ApplyError::Io(err));
    }

    // `git worktree move` 不会覆盖一个已存在的目标目录（实测过：会把 staging 挪**进**
    // 那个已存在的目录里，不是替换它）——`{ws}/src` 可能是 workspace-init 建的空目录，也可能是
    // full 同步或旧构建留下的无 `.git` 目录（甚至含构建容器写的异属主文件）。
    // 🔴 2026-11-25：复用 `clear_or_rotate_scratch` 替代裸 `remove_dir_all`，先删、删不动则整棵
    // `rename` 挪为 `src.stale-<ms>`（只需要父目录写权限，彻底规避异属主 EACCES），
    // 只有连挪都挪不动才返回 `ApplyError::Scratch`（不再一刀切拒收 `NON_GIT_WORKSPACE`）。
    let src_for_clear = src.to_path_buf();
    tokio::task::spawn_blocking(move || crate::sync::clear_or_rotate_scratch(&src_for_clear))
        .await
        .expect("clear_or_rotate_scratch 任务 panic")
        .map_err(ApplyError::Scratch)?;
    if let Err(err) = super::run_git_in(repo_dir, &["worktree", "move", &staging.display().to_string(), &src.display().to_string()], super::GIT_META_TIMEOUT).await
    {
        return Err(ApplyError::Io(err));
    }
    Ok(())
}

/// "以后"：原地 `checkout --detach`（失败时按 #35 一节的方式重试；不 clean——docs/
/// runner/01 原文里"不 clean"这半句依然成立，未跟踪文件不受影响）。
///
/// 【#34 二次修订：checkout 之后的 `git status --porcelain` 二次校验整个去掉，不只是
/// 收窄】第一版（本注释历史版本）加过一道"成功返回之后额外校验 `status --porcelain`
/// 干净"，后来收窄成"只看非 `??` 的已跟踪文件状态行"——但 deploy-runner 指出这依然不够：
/// changeset 的**职责**就是把用户本地未提交的编辑推到 workspace，这些编辑落在**已跟踪**
/// 文件上时（用户改的从来都是已经在 git 里的源码文件，不是新文件），下一轮 sync-now 对齐
/// 到**同一个** base_commit（用户还没提交，目标没变）时，这个未提交的编辑在 `git status`
/// 里天然显示成 `M`——"收窄成只拦已跟踪文件"这版依然会把这个正常状态判成冲突。也就是说：
/// "编辑→远程构建→再编辑→再构建"这个最基本的开发循环，第二轮就会断——这不是边缘场景，
/// 是 forge 存在的核心意义，为了一个从未被验证过真的会发生的风险，付出这个代价不值得。
///
/// **重新推演之后认定：这道二次校验从设计上就是在检查一件 `git checkout` 自己已经保证
/// 过的事**。git 切换 commit 时，对每个跟当前工作区内容不同的已跟踪路径做的是三方合并
/// （当前 HEAD 版本 / 工作区当前实际内容 / 目标 commit 版本）：如果目标 commit 相对当前
/// HEAD 没有改动这个路径，本地未提交的编辑原样保留，`checkout` 正常成功；如果目标 commit
/// 也改了这个路径、且会跟本地编辑冲突，`checkout` 会**拒绝**、非 0 退出（git 原话"Your
/// local changes to the following files would be overwritten by checkout"）——这正是
/// 下面第一步已经存在、且从一开始就在处理的分支。换句话说：**`checkout` 成功返回本身就
/// 已经是"没有发生危险的静默覆盖/丢失"这件事的证明**，不需要再补一道独立校验。
///
/// **原来想防的"kill 中途发生"场景，为什么现在确认防不住、也不需要单独防**：认真推演
/// 会发现，这类中途 kill 可能留下的痕迹（索引部分更新、磁盘内容部分写入）在下一次
/// `git status --porcelain` 里表现出来的形态，跟"用户对已跟踪文件做了合法的未提交
/// 修改"是**同一种** `M` 状态——git（以及这道检查）没有任何办法从 porcelain 输出本身
/// 区分"这是被 kill 中断的半吊子写入"还是"这是用户的正常工作"，因为两者在字节层面都只是
/// "工作区内容跟索引记录的不一样"。这道检查从一开始就没有能力单独抓住前者而放过后者——
/// 它要么两个都拦（就是现在暴露出的问题），要么两个都放（等价于去掉它）。原始注释自己也
/// 承认"这个场景本身很难用单测可靠构造"；认真尝试构造之后（详见测试模块），确实找不到一个
/// "checkout 成功返回、但工作区真的处于不安全状态"、且能跟"用户合法编辑"区分开的场景——
/// 这更像是一个从未被真正验证过的想象风险。
///
/// **下游会不会因此吃到脏数据**：不会——manifest 重建（调用方 `api/git.rs::git_base` 的
/// 职责，本函数不管）扫的是磁盘上此刻的真实字节，不关心这些字节是"干净地对齐到了目标
/// commit"还是"带着用户未提交的编辑"，两种情况 manifest 都会如实反映磁盘真相，不存在
/// 这道检查被去掉之后 manifest 会算错的风险。
///
/// 【#35：先试普通 checkout，失败了再补 `--force` 重试一次——不是无条件加 `--force`】
/// #34 只覆盖了"脏 + 同一个 commit"（目标没变，git 的三方合并天然不会跟本地修改冲突，
/// 普通 checkout 就会成功）；deploy-runner 复测发现"脏 + 不同 commit"是另一种边界：目标
/// commit 也改了那个已跟踪文件，git 认定会覆盖本地修改，忠实履行保护职责、非 0 退出拒绝
/// checkout（"Your local changes to the following files would be overwritten by
/// checkout"）——这次不是被 #34 移除的那道二次校验挡的，是 git 命令本身的退出码。
///
/// 但这次 git 保护的东西**没有价值**：runner workspace 从来不是一份需要保护的独立开发
/// 副本，它只是 client 上一轮 changeset 推送的下游产物——forge 的模型里 client 才是唯一
/// 真相源。这次 sync-now 紧随 git-base 之后必然会再跑一次 changeset（用 client 当前的
/// 真实状态跟对齐后的 manifest 比对差异），那一步本来就会用 client 现在的内容重新覆盖
/// workspace——git-base 这一步没有理由为了保护一份马上就要被重新覆盖的陈旧内容而拒绝
/// 切换 commit。
///
/// 【实测踩过一个坑，纠正了最初的直觉】最初想法是直接给这个 `checkout --detach` 无条件
/// 加上 `--force`——手工实测之后发现这是错的：`--force` 对"目标就是当前已经检出的
/// 同一个 commit"这种场景**同样会**无条件把本地未提交的编辑丢弃掉（`git checkout
/// --force --detach <当前所在的 commit>` 会把工作区强制拉回 HEAD 内容，不管当前有没有
/// 未提交修改），这会直接把 #34 刚修好的"编辑→构建→再编辑→再构建（同一个 commit）"这条
/// 核心场景重新破坏掉。普通（不带 `--force`）checkout 在"目标没变"时本来就会成功、且
/// 天然保留本地编辑（这正是 #34 依赖的行为），只有在"目标真的变了、且会冲突"时才会失败
/// ——所以正确的做法是**先试普通 checkout，只有它失败时才补一次 `--force` 重试**，不是
/// 一开始就带上 `--force`。这样两种场景都对：同一个 commit 时普通 checkout 直接成功、
/// 编辑原样保留（不会走到 `--force` 分支）；不同 commit 且冲突时普通 checkout 失败、
/// `--force` 重试把陈旧编辑丢弃、目标 commit 的内容正确落地。
///
/// **不精确匹配失败原因就重试，是有意的选择，不是偷懒**：不像 #33 那次必须精确匹配
/// stderr 文案才能安全处理（那边"空 bundle"和"真正的 bundle 失败"要走完全不同的返回
/// 语义），这里不管普通 checkout 具体因为什么失败，重试 `--force` 都是安全的——如果
/// `--force` 也失败，依然原样报 `CheckoutConflict`，不会把一个真正的失败悄悄吞成成功；
/// 如果 `--force` 成功，效果就是"用 client 是唯一真相源"这条模型丢弃了一份反正马上要被
/// changeset 覆盖的陈旧内容，跟这个文件"runner workspace 是可丢弃产物"的既有设计哲学
/// （无条件 `worktree prune`、B6 自愈等）是同一个方向，不需要先分辨清楚普通 checkout 到底
/// 因为什么失败。
///
/// **范围要精确到只丢弃已跟踪文件，不能连未跟踪文件一起清掉**——`--force` 天然满足这个
/// 边界：它只改变"已跟踪文件本地修改是否阻止 checkout"这一件事，未跟踪文件从设计上就
/// 不参与 checkout 的树切换逻辑，`--force` 不会碰它们（实测验证过，见测试模块；也是
/// #34 `align_to_commit_tolerates_leftover_untracked_files_after_checkout` 那条测试
/// 继续通过的原因）。没有用 deploy-runner 建议的"先 `checkout -- .` 丢弃修改、再
/// `checkout --detach`"两步方案——"先试普通、失败再 `--force` 重试"这个思路已经精确
/// 达到同样的边界，且不会像无条件两步方案那样对"同一 commit"场景引入不必要的额外子
/// 进程调用（同一 commit 场景一次普通 checkout 就结束，不需要额外操作）。
async fn align_incremental(src: &Path, base_commit: &str) -> Result<(), ApplyError> {
    if super::run_git_in(src, &["checkout", "--detach", base_commit], super::GIT_CHECKOUT_TIMEOUT).await.is_err()
        && let Err(err) = super::run_git_in(src, &["checkout", "--force", "--detach", base_commit], super::GIT_CHECKOUT_TIMEOUT).await
    {
        let detail = err.to_string();
        if is_git_repo_corrupt(&detail) {
            return Err(ApplyError::RepoCorrupt { detail });
        }
        return Err(ApplyError::CheckoutConflict { detail });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_exclude() -> globset::GlobSet {
        globset::GlobSetBuilder::new().build().unwrap()
    }

    async fn make_source_repo_with_two_commits(dir: &Path) -> (String, String) {
        std::fs::create_dir_all(dir).unwrap();
        super::super::run_git_in(dir, &["init", "-q"], super::super::GIT_META_TIMEOUT).await.unwrap();
        super::super::run_git_in(dir, &["config", "user.email", "test@example.com"], super::super::GIT_META_TIMEOUT).await.unwrap();
        super::super::run_git_in(dir, &["config", "user.name", "test"], super::super::GIT_META_TIMEOUT).await.unwrap();
        std::fs::write(dir.join("a.txt"), b"v1").unwrap();
        super::super::run_git_in(dir, &["add", "a.txt"], super::super::GIT_META_TIMEOUT).await.unwrap();
        super::super::run_git_in(dir, &["commit", "-q", "-m", "v1"], super::super::GIT_META_TIMEOUT).await.unwrap();
        let c1 = super::super::run_git_in(dir, &["rev-parse", "HEAD"], super::super::GIT_META_TIMEOUT).await.unwrap().trim().to_string();
        std::fs::write(dir.join("a.txt"), b"v2").unwrap();
        super::super::run_git_in(dir, &["commit", "-q", "-am", "v2"], super::super::GIT_META_TIMEOUT).await.unwrap();
        let c2 = super::super::run_git_in(dir, &["rev-parse", "HEAD"], super::super::GIT_META_TIMEOUT).await.unwrap().trim().to_string();
        (c1, c2)
    }

    struct TestRepo {
        bare: std::path::PathBuf,
        ws: std::path::PathBuf,
        c1: String,
        c2: String,
    }

    async fn setup() -> TestRepo {
        // 【曾经踩过的坑，记录一下】最初这里用 `line!()` 给 `src` 凑唯一性，想当然地以为它
        // 会在每个调用点求值——**它不会**，`line!()` 是在宏本身所在的源码行被求值一次，
        // `setup()` 是被多个测试函数共享调用的普通函数，所有调用点拿到的是同一个常量。
        // 并行跑测试（默认多线程）时，多个测试同时对同一个目录 `git init`/`git config`/
        // `git add`，报出的错误全是"File exists"/"could not lock config file"/"not a git
        // repository"这类典型的并发目录竞争症状——不是 git 或被测代码的 bug，是测试基础
        // 设施自己的唯一性没做对。改成 `AtomicUsize` 计数器，跟这个 crate 其它测试文件
        // （`api/sync.rs::spawn_test_server` 等）的既有模式一致。
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let src = std::env::temp_dir().join(format!("forge-runner-test-wt-src-{}-{id}", std::process::id()));
        let bare = std::env::temp_dir().join(format!("forge-runner-test-wt-bare-{}-{id}", std::process::id()));
        let ws = std::env::temp_dir().join(format!("forge-runner-test-wt-ws-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&bare);
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(ws.join("src")).unwrap(); // 模拟 workspace-init 建的空 src/

        let (c1, c2) = make_source_repo_with_two_commits(&src).await;
        super::super::run_git(&["clone", "-q", "--bare", &src.display().to_string(), &bare.display().to_string()], super::super::GIT_META_TIMEOUT)
            .await
            .unwrap();

        let _ = std::fs::remove_dir_all(&src);
        TestRepo { bare, ws, c1, c2 }
    }

    impl Drop for TestRepo {
        fn drop(&mut self) {
            #[cfg(unix)]
            unlock_all(&self.ws);
            let _ = std::fs::remove_dir_all(&self.bare);
            let _ = std::fs::remove_dir_all(&self.ws);
        }
    }

    #[cfg(unix)]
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

    #[tokio::test]
    async fn align_to_commit_first_time_creates_a_real_worktree_at_src() {
        let repo = setup().await;

        let outcome = align_to_commit(&repo.bare, &repo.ws, &repo.c1, &crate::ownership::WorkspaceOwner::default(), &no_exclude()).await.expect("首次对齐应该成功");
        assert_eq!(outcome.src_dir, repo.ws.join("src"));
        assert_eq!(std::fs::read(repo.ws.join("src/a.txt")).unwrap(), b"v1");
        assert!(repo.ws.join("src/.git").exists(), "应该真的建了 worktree 指针，不是假装");
        assert!(!repo.ws.join(".checkout-incoming").exists(), "staging 目录应该已经被 move 走，不应该残留");

        // 【强核验】worktree 的元数据要真的跟 bare 仓库对上，不是文件恰好在那而已——
        // `git status` 能在新路径下正常工作，证明 gitdir 指针跟 bare 侧元数据是一致的
        // （worktree move 的正确性验证，不只是"文件树长得对"）。
        let status = super::super::run_git_in(&repo.ws.join("src"), &["status", "--porcelain"], super::super::GIT_META_TIMEOUT).await;
        assert!(status.is_ok(), "worktree 元数据应该完整可用: {status:?}");
    }

    #[tokio::test]
    async fn align_to_commit_incremental_checks_out_a_different_commit_on_existing_worktree() {
        let repo = setup().await;
        align_to_commit(&repo.bare, &repo.ws, &repo.c1, &crate::ownership::WorkspaceOwner::default(), &no_exclude()).await.unwrap();
        assert_eq!(std::fs::read(repo.ws.join("src/a.txt")).unwrap(), b"v1");

        // 第二次调用："以后"分支——原地 checkout 到不同的 commit。
        let outcome = align_to_commit(&repo.bare, &repo.ws, &repo.c2, &crate::ownership::WorkspaceOwner::default(), &no_exclude()).await.expect("增量对齐应该成功");
        assert_eq!(outcome.src_dir, repo.ws.join("src"));
        assert_eq!(std::fs::read(repo.ws.join("src/a.txt")).unwrap(), b"v2", "应该真的切换到了新 commit 的内容");
    }

    #[tokio::test]
    async fn align_to_commit_rejects_unknown_commit_with_need_objects() {
        let repo = setup().await;
        let result = align_to_commit(&repo.bare, &repo.ws, "0000000000000000000000000000000000000a", &crate::ownership::WorkspaceOwner::default(), &no_exclude()).await;
        assert!(matches!(result, Err(ApplyError::NeedObjects)), "bare 里不存在的 commit 应该报 NeedObjects: {result:?}");
    }

    /// #34 第一版回归：changeset 推送到 workspace 的文件（比如 forge 自己的工程配置
    /// `.forge/`）天然是未跟踪状态，不应该让 git 基线路径永久退化。
    #[tokio::test]
    async fn align_to_commit_tolerates_leftover_untracked_files_after_checkout() {
        let repo = setup().await;
        align_to_commit(&repo.bare, &repo.ws, &repo.c1, &crate::ownership::WorkspaceOwner::default(), &no_exclude()).await.unwrap();

        std::fs::create_dir_all(repo.ws.join("src/.forge")).unwrap();
        std::fs::write(repo.ws.join("src/.forge/config.toml"), b"leftover from changeset").unwrap();

        let result = align_to_commit(&repo.bare, &repo.ws, &repo.c2, &crate::ownership::WorkspaceOwner::default(), &no_exclude()).await;
        assert!(result.is_ok(), "未跟踪文件残留不应该判成 CHECKOUT_CONFLICT: {result:?}");
        assert_eq!(std::fs::read(repo.ws.join("src/a.txt")).unwrap(), b"v2", "对齐本身应该真的切换到了新 commit 的内容");
        // 未跟踪文件应该跟对齐后的 git 树共存，不会被 checkout 清掉（`checkout --detach`
        // 不带 `--force`/不 clean，见函数文档）。
        assert!(repo.ws.join("src/.forge/config.toml").exists(), "未跟踪文件应该原样保留，不应该被清掉");
    }

    /// #34 二次修订的核心回归——deploy-runner 报的真实开发循环："编辑→远程构建→再编辑→
    /// 再构建"。第一轮：改一个**已跟踪**文件（changeset 把这个未提交的编辑推到
    /// workspace，这里直接写文件模拟 changeset apply 的效果，不重新搭一遍 changeset 应用
    /// 逻辑——`align_incremental` 的输入就是"此刻磁盘上有什么"，不关心它是怎么来的）、
    /// align 成功；第二轮：**再**改（模拟用户还没提交，继续本地开发），align 到**同一个**
    /// base_commit（用户没提交，目标没变）——这正是"只收窄成拦已跟踪文件"那版依然会断的
    /// 地方：checkout 到同一个 commit 时，已跟踪文件上遗留的未提交编辑会在 `git status`
    /// 里显示成 `M`，任何形式的"必须干净"校验都会在这里把合法工作误判成冲突。反复多轮
    /// （不只是"多容忍一次"）验证 align 应该始终成功，且每一轮的未提交编辑都应该原样保留
    /// ——这是 forge 存在的核心意义，开发循环不应该断。
    #[tokio::test]
    async fn align_to_commit_succeeds_repeatedly_when_a_tracked_file_has_uncommitted_edits_from_a_previous_changeset() {
        let repo = setup().await;
        align_to_commit(&repo.bare, &repo.ws, &repo.c1, &crate::ownership::WorkspaceOwner::default(), &no_exclude()).await.expect("第一次对齐应该成功");

        for round in 1..=3 {
            let content = format!("edited but not committed (round {round})");
            std::fs::write(repo.ws.join("src/a.txt"), &content).unwrap();

            // 用户还没提交，base_commit 依然是 c1——反复对齐到同一个 commit。
            let result = align_to_commit(&repo.bare, &repo.ws, &repo.c1, &crate::ownership::WorkspaceOwner::default(), &no_exclude()).await;
            assert!(
                result.is_ok(),
                "第 {round} 轮：已跟踪文件上遗留的未提交编辑不应该判成 CHECKOUT_CONFLICT（deploy-runner 报的'编辑→构建→再编辑→再构建'循环会在这里断）: {result:?}"
            );
            assert_eq!(
                std::fs::read_to_string(repo.ws.join("src/a.txt")).unwrap(),
                content,
                "第 {round} 轮：未提交的编辑应该原样保留，不应该被 checkout 覆盖成 commit 里的内容"
            );
        }
    }

    /// #35 核心回归——deploy-runner 复测发现的第二种边界（#34 只覆盖了"脏 + 同一个
    /// commit"）："脏 + 不同 commit"：workspace 带着上一轮 changeset 推送的、还没提交的
    /// 已跟踪文件修改，这次要切换到**不同**的 base_commit（目标 commit 也改了同一个
    /// 文件）——普通 checkout 会被 git 自己拒绝（"local changes would be overwritten"），
    /// 必须成功、且新目标 commit 的内容要正确落地（陈旧的本地修改被丢弃，这是预期行为：
    /// runner workspace 不是需要保护的独立副本，client 才是真相源）。
    #[tokio::test]
    async fn align_to_commit_succeeds_when_workspace_has_uncommitted_tracked_edits_and_target_commit_differs() {
        let repo = setup().await;
        align_to_commit(&repo.bare, &repo.ws, &repo.c1, &crate::ownership::WorkspaceOwner::default(), &no_exclude()).await.expect("第一次对齐应该成功");

        // 模拟上一轮 changeset 推送的、还没提交的已跟踪文件修改——跟 c2 里 a.txt 的内容
        // 不一样，确保会真的跟 checkout 到 c2 冲突（而不是碰巧一致，测不出问题）。
        std::fs::write(repo.ws.join("src/a.txt"), b"stale uncommitted edit from a previous changeset").unwrap();

        // 先确认这确实是会让普通 checkout 失败的场景——不然这条测试可能什么都没测到。
        let plain = super::super::run_git_in(&repo.ws.join("src"), &["checkout", "--detach", &repo.c2], super::super::GIT_CHECKOUT_TIMEOUT).await;
        assert!(plain.is_err(), "测试前提：普通 checkout 到不同 commit 应该会被 git 自己拒绝，不然这条测试没有测到 #35 要修的场景");
        // 上面这次探测性 checkout 失败了，git 不会改动任何东西——把脏内容写回去，确保
        // 下面真正调用 align_to_commit 时状态跟探测之前完全一致。
        std::fs::write(repo.ws.join("src/a.txt"), b"stale uncommitted edit from a previous changeset").unwrap();

        let result = align_to_commit(&repo.bare, &repo.ws, &repo.c2, &crate::ownership::WorkspaceOwner::default(), &no_exclude()).await;
        assert!(
            result.is_ok(),
            "workspace 带陈旧的已跟踪文件修改、切换到不同 commit 时不应该判成 CHECKOUT_CONFLICT（这正是 #35 要修的场景）: {result:?}"
        );
        assert_eq!(std::fs::read(repo.ws.join("src/a.txt")).unwrap(), b"v2", "陈旧的本地修改应该被丢弃，新目标 commit 的内容应该正确落地");
    }

    #[tokio::test]
    async fn align_to_commit_first_time_self_heals_a_stale_worktree_registration() {
        // 模拟 B6 的边缘表现（不是完整 B6）：先正常建一次 worktree，然后模拟 full 覆盖——
        // 直接删掉 .git 指针但不通过 worktree remove（bare 那边的注册元数据因此变陈旧）。
        let repo = setup().await;
        align_to_commit(&repo.bare, &repo.ws, &repo.c1, &crate::ownership::WorkspaceOwner::default(), &no_exclude()).await.unwrap();
        std::fs::remove_file(repo.ws.join("src/.git")).unwrap(); // 模拟 full 整体换掉了 src/

        // 不经过 prune 直接 worktree add 到同一路径会失败（陈旧注册）；align_to_commit
        // 内部无条件 prune 应该能吸收这个边缘情况，让"首次"分支重新成功。
        let outcome = align_to_commit(&repo.bare, &repo.ws, &repo.c2, &crate::ownership::WorkspaceOwner::default(), &no_exclude()).await;
        assert!(outcome.is_ok(), "prune 应该能清掉陈旧的 worktree 注册，让重新 add 成功: {outcome:?}");
    }

    /// NonGitWorkspace 检测曾经在 services/git.rs 层阻断；2026-11-25 起改为锁内通过
    /// `clear_or_rotate_scratch` 自愈。此处验证 align_to_commit 对同 UID 非空 src 的自愈行为
    /// （丢失 .git 的旧 git 树）。
    #[tokio::test]
    async fn align_to_commit_non_empty_src_without_git_still_aligns_when_called_directly() {
        let repo = setup().await;
        std::fs::create_dir_all(repo.ws.join("src/build")).unwrap();
        std::fs::write(repo.ws.join("src/build/artifact.txt"), b"artifact").unwrap();
        std::fs::write(repo.ws.join("src/a.txt"), b"content").unwrap();
        // align_to_commit 直接调用（不经 service 层检测）→ 应正常对齐
        let outcome = align_to_commit(&repo.bare, &repo.ws, &repo.c1, &crate::ownership::WorkspaceOwner::default(), &no_exclude()).await;
        assert!(outcome.is_ok(), "align_to_commit 直接调用应正常对齐（自愈）: {outcome:?}");
    }

    /// 2026-11-25 回归：旧 `src/` 无 `.git` 指针且含 runner 删不动的异属主产物时（用 0500
    /// 权限等价构造），`align_first_time` 必须整棵 `rename` 挪走为 `src.stale-*` 再完成
    /// `worktree move`，不再报 `EACCES` 或永久阻断。root 下跳过的理由同 `sync/full.rs`。
    #[tokio::test]
    #[cfg(unix)]
    async fn align_to_commit_first_time_rotates_non_deletable_src_when_git_pointer_missing() {
        use std::os::unix::fs::PermissionsExt;
        let (uid, _) = crate::ownership::current_identity();
        if uid == 0 {
            eprintln!("[SKIP] align_to_commit_first_time_rotates_non_deletable_src_when_git_pointer_missing：以 uid 0 运行，权限型构造不成立；不依赖权限的同型用例 align_to_commit_first_time_recovers_when_src_slot_is_occupied_by_a_file 会照常执行。");
            return;
        }
        let repo = setup().await;
        let locked_dir = repo.ws.join("src/build");
        std::fs::create_dir_all(&locked_dir).unwrap();
        std::fs::write(locked_dir.join("out.txt"), b"written as root").unwrap();
        std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o500)).unwrap();

        let outcome = align_to_commit(&repo.bare, &repo.ws, &repo.c1, &crate::ownership::WorkspaceOwner::default(), &no_exclude()).await;
        assert!(outcome.is_ok(), "删不动旧 src 时应整棵挪走并重建 worktree: {outcome:?}");
        assert!(repo.ws.join("src/.git").exists(), "重建后的 src 必须有 .git 指针");
        assert_eq!(std::fs::read(repo.ws.join("src/a.txt")).unwrap(), b"v1");
        let listing: Vec<String> = std::fs::read_dir(&repo.ws)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(listing.iter().any(|n| n.starts_with("src.stale-")), "旧 src 应被挪为 src.stale-*（实际条目={listing:?}）");
    }

    /// 不依赖文件系统权限的同型自愈测试（CI root 下照跑）：`src` 槽位被一个普通文件占住且
    /// 无 `.git` 指针时，`align_first_time` 必须挪走它并成功建成 worktree。
    #[tokio::test]
    async fn align_to_commit_first_time_recovers_when_src_slot_is_occupied_by_a_file() {
        let repo = setup().await;
        std::fs::remove_dir_all(repo.ws.join("src")).unwrap();
        std::fs::write(repo.ws.join("src"), b"occupied-file").unwrap();

        let outcome = align_to_commit(&repo.bare, &repo.ws, &repo.c1, &crate::ownership::WorkspaceOwner::default(), &no_exclude()).await;
        assert!(outcome.is_ok(), "src 槽位被普通文件占住时应挪走并重建 worktree: {outcome:?}");
        assert!(repo.ws.join("src/.git").exists(), "重建后的 src 必须有 .git 指针");
        assert_eq!(std::fs::read(repo.ws.join("src/a.txt")).unwrap(), b"v1");
        let listing: Vec<String> = std::fs::read_dir(&repo.ws)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(listing.iter().any(|n| n.starts_with("src.stale-")), "占位文件应被挪为 src.stale-*（实际条目={listing:?}）");
    }

    /// 非 git 空目录（workspace-init 刚建）→ 正常走 align_first_time。
    #[tokio::test]
    async fn align_to_commit_empty_src_without_git_proceeds_normally() {
        let repo = setup().await;
        std::fs::create_dir_all(repo.ws.join("src")).unwrap();
        let outcome = align_to_commit(&repo.bare, &repo.ws, &repo.c1, &crate::ownership::WorkspaceOwner::default(), &no_exclude()).await;
        assert!(outcome.is_ok(), "空 src 无 .git 应正常走 align_first_time: {outcome:?}");
    }

    /// 【🔴 2026-08-28 gl1 真机撞出的盲区回归，v0.7.11】`src/.git` 是指针，指向 bare 仓库
    /// 里的 `worktrees/<name>/` 注册元数据——**那块不在 `src/` 树里**，由 root runner 的
    /// `git worktree add`/`worktree move` 建成 `0:0`，容器内 git（uid 1000）顺着指针读到它
    /// ⇒ `fatal: detected dubious ownership`（真机：BUILD FAILED in 2s / exit 128）。
    /// 对照证据：同一台机器上 infra chown 过的旧注册全是 1000:1000，唯独新建的没人管。
    ///
    /// 断言**属主一致性**（不是"构建成功"）：align 之后，指针指向的 gitdir 属主 == owner.uid，
    /// 且**每次** align 之后都成立（增量 checkout 会以 runner 身份重写 index/HEAD，一次
    /// chown 不够）。
    ///
    /// ⚠️ **区分力说明**：非 root 下 owner=自身，断言恒真（无害但测不出 bug）；root 下
    /// owner=1000，`git worktree add` 以 root 建出的元数据若没被 chown 就是 0:0 ⇒ 红。
    /// **这条测试只有 root 环境有区分力——CI 的 rust job 是 root，正好覆盖；本地非 root
    /// 绿不等于这条路径被验过**（本地验证用 root docker 容器跑，见提交说明）。
    ///
    /// ⚠️ **顺带揭出的部署耦合（如实记录）**：root 分支下第二次 align 会以 root 的 git
    /// 操作 **1000 属主**的 src/ ⇒ runner 侧自己也报 dubious ownership。生产上这由
    /// docs/runner/06 核对清单 1.5 的 host 侧 `git config --system --add safe.directory '*'`
    /// 兜住（infra 升级时配的）——**本修复的完整生效依赖那条 host 配置存在**。测试里用
    /// GIT_CONFIG_* 环境变量模拟同一配置，等价于生产 host 的 system gitconfig。
    #[tokio::test]
    async fn align_to_commit_chowns_the_worktree_metadata_gitdir_on_every_align() {
        use std::os::unix::fs::MetadataExt;

        let repo = setup().await;
        let (euid, egid) = crate::ownership::current_identity();
        // root（CI）：owner=1000，与 runner 进程身份不同——这是 gl 三台的生产形态，
        // 断言才有区分力。非 root（开发机）：owner=自身（chown 给别的 uid 会 EPERM），
        // 断言恒真。
        let owner = if euid == 0 {
            // 模拟生产 host 侧 safe.directory（见函数文档的部署耦合说明）。
            crate::ownership::emulate_production_host_safe_directory();
            crate::ownership::WorkspaceOwner { uid: Some(1000), gid: Some(1000) }
        } else {
            crate::ownership::WorkspaceOwner { uid: Some(euid), gid: Some(egid) }
        };
        let expected_uid = owner.uid.unwrap();

        // 读 src/.git 指针拿 gitdir 绝对路径（指针文件里写的就是它，不猜命名规则）。
        let gitdir_of = |ws: &std::path::Path| -> std::path::PathBuf {
            let pointer = std::fs::read_to_string(ws.join("src/.git")).expect("worktree 指针应当存在");
            let gitdir = pointer
                .trim()
                .strip_prefix("gitdir:")
                .expect("worktree 指针格式应为 'gitdir: <path>'")
                .trim();
            std::path::PathBuf::from(gitdir)
        };

        // 第一次 align（首次分支：worktree add + move）。
        align_to_commit(&repo.bare, &repo.ws, &repo.c1, &owner, &no_exclude())
            .await
            .expect("首次对齐应当成功");
        let gitdir = gitdir_of(&repo.ws);
        let md = std::fs::metadata(&gitdir).unwrap_or_else(|e| panic!("gitdir 应当存在（{}）: {e}", gitdir.display()));
        assert_eq!(
            md.uid(),
            expected_uid,
            "🔴 gl1 真机盲区：worktree 注册元数据（{}）属主是 {}，应为 {}——\
             容器内 git 读 root 属主的 gitdir 会报 dubious ownership",
            gitdir.display(),
            md.uid(),
            expected_uid
        );

        // 第二次 align（增量分支：checkout 到不同 commit，会以 runner 身份重写
        // worktrees/<name>/index、HEAD）——chown 必须每次都做，一次性的会在这里红。
        align_to_commit(&repo.bare, &repo.ws, &repo.c2, &owner, &no_exclude())
            .await
            .expect("增量对齐应当成功");
        let md2 = std::fs::metadata(&gitdir).expect("gitdir 应当仍在");
        assert_eq!(
            md2.uid(),
            expected_uid,
            "增量 checkout 会以 runner 身份重写 index/HEAD，每次 align 之后都必须重新 chown（{}），实际属主 {}",
            gitdir.display(),
            md2.uid()
        );
    }

    /// 【qa 建议的全链路验法，v0.7.11】**全新 project** 第一次走 git 基线：
    /// refs（`git init --bare`）→ bundle（fetch objects）→ base（worktree add/move）。
    /// 这正是 gl3 当天的真实形态（干净机器、当天新建的 bare 仓库、新建 workspace ⇒
    /// dubious ownership 原样复现，双机独立确认结构性缺陷）。断言**容器会读到的每一块**
    /// 的属主：bare 本体、`worktrees/<name>/`、`src/`。
    ///
    /// 区分力同前一条测试：非 root 下 owner=自身恒真（无害）；root 下 owner=1000 有
    /// 真区分力（CI 的 rust job 是 root 正好覆盖；bare 本体 init-chown 是 b4ba230 就有
    /// 的代码，这条测试把它和 worktrees 补丁一起锁死——qa 清单 b 项"新 project 复现"
    /// 的单测形态，真机形态由验收方案 B 步覆盖）。
    #[tokio::test]
    async fn fresh_project_git_baseline_full_chain_chowns_everything_the_container_reads() {
        use std::os::unix::fs::MetadataExt;

        // ① 造一个带两个 commit 的源仓库 + bundle（模拟 client 推送物）。
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let source = std::env::temp_dir().join(format!("forge-runner-test-chain-src-{}-{id}", std::process::id()));
        let bare = std::env::temp_dir().join(format!("forge-runner-test-chain-bare-{}-{id}", std::process::id()));
        let ws = std::env::temp_dir().join(format!("forge-runner-test-chain-ws-{}-{id}", std::process::id()));
        for d in [&source, &bare, &ws] {
            let _ = std::fs::remove_dir_all(d);
        }
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(ws.join("src")).unwrap(); // workspace-init 建的空 src/
        for cmd in [
            vec!["init", "-q"],
            vec!["config", "user.email", "t@e.c"],
            vec!["config", "user.name", "t"],
        ] {
            super::super::run_git_in(&source, &cmd, super::super::GIT_META_TIMEOUT).await.unwrap();
        }
        std::fs::write(source.join("a.txt"), b"v1").unwrap();
        super::super::run_git_in(&source, &["add", "a.txt"], super::super::GIT_META_TIMEOUT).await.unwrap();
        super::super::run_git_in(&source, &["commit", "-q", "-m", "v1"], super::super::GIT_META_TIMEOUT).await.unwrap();
        let head = super::super::run_git_in(&source, &["rev-parse", "HEAD"], super::super::GIT_META_TIMEOUT).await.unwrap().trim().to_string();
        let bundle_path = std::env::temp_dir().join(format!("forge-runner-test-chain-{id}.bundle"));
        super::super::run_git_in(&source, &["bundle", "create", &bundle_path.display().to_string(), "HEAD"], super::super::GIT_META_TIMEOUT)
            .await
            .unwrap();
        let bundle_bytes = std::fs::read(&bundle_path).unwrap();

        // ② owner：root 下 = 1000（生产 gl 形态，有区分力）；非 root = 自身（恒真）。
        let (euid, egid) = crate::ownership::current_identity();
        let owner = if euid == 0 {
            // chown 后 runner 自己的 root git 要读 1000 属主的 bare/src——模拟生产
            // host 侧 safe.directory（部署耦合，见上一条测试的文档）。
            crate::ownership::emulate_production_host_safe_directory();
            crate::ownership::WorkspaceOwner { uid: Some(1000), gid: Some(1000) }
        } else {
            crate::ownership::WorkspaceOwner { uid: Some(euid), gid: Some(egid) }
        };
        let expected_uid = owner.uid.unwrap();
        let uid_of = |p: &std::path::Path| std::fs::metadata(p).unwrap().uid();

        // ③ 全新 project 全链路：refs（init --bare + chown）→ bundle（fetch + chown）→ base。
        let refs = super::super::refs::list_refs(&bare, &owner).await.expect("refs 应当成功（首次 init）");
        assert!(refs.is_empty(), "刚 init 的空仓库应返回空表");
        assert_eq!(uid_of(&bare), expected_uid, "bare 本体（init --bare 建出）属主必须是 workspace_uid");

        super::super::bundle::apply_bundle(&bare, bundle_bytes.len() as u64, &bundle_bytes[..], "prj_chain0000001", None, &owner)
            .await
            .expect("bundle apply 应当成功");
        assert_eq!(uid_of(&bare), expected_uid, "fetch 写入 objects/refs 后 bare 属主必须仍然正确");
        // objects/ 目录（容器 git 沿 commondir 读它）也得是对的属主。
        assert_eq!(uid_of(&bare.join("objects")), expected_uid, "bare/objects 属主必须是 workspace_uid");

        align_to_commit(&bare, &ws, &head, &owner, &no_exclude()).await.expect("git-base 对齐应当成功");
        assert_eq!(uid_of(&ws.join("src")), expected_uid, "src/ 属主必须是 workspace_uid");
        let pointer = std::fs::read_to_string(ws.join("src/.git")).unwrap();
        let gitdir = std::path::PathBuf::from(pointer.trim().strip_prefix("gitdir:").unwrap().trim());
        assert_eq!(uid_of(&gitdir), expected_uid, "worktrees/<name>/ 元数据属主必须是 workspace_uid");

        for d in [&source, &bare, &ws] {
            let _ = std::fs::remove_dir_all(d);
        }
        let _ = std::fs::remove_file(&bundle_path);
    }

    #[tokio::test]
    async fn align_to_commit_same_commit_short_circuits_and_preserves_uncommitted_edits() {
        let repo = setup().await;
        let first = align_to_commit_with_prune(&repo.bare, &repo.ws, &repo.c1, &crate::ownership::WorkspaceOwner::default(), &no_exclude(), None)
            .await
            .expect("首次对齐应该成功");
        assert!(!first.reused_same_commit);

        // 模拟同 commit 上一轮构建/同步留下的未跟踪文件和 tracked 修改：同 commit 短路时不得丢失。
        let src = repo.ws.join("src");
        std::fs::write(src.join("local_only.txt"), b"keep-me").unwrap();
        std::fs::write(src.join("a.txt"), b"tampered-in-build").unwrap();

        let second = align_to_commit_with_prune(&repo.bare, &repo.ws, &repo.c1, &crate::ownership::WorkspaceOwner::default(), &no_exclude(), None)
            .await
            .expect("同 commit 应该快速短路成功");
        assert!(second.reused_same_commit, "同 commit 且 worktree 健康必须命中短路路径");
        assert_eq!(std::fs::read(src.join("local_only.txt")).unwrap(), b"keep-me");
        assert_eq!(std::fs::read(src.join("a.txt")).unwrap(), b"tampered-in-build");
    }

    #[test]
    fn is_git_repo_corrupt_distinguishes_corruption_from_checkout_conflict() {
        let positives = [
            "error: packed object 0123456789abcdef0123456789abcdef01234567 (stored in /data/repos/demo.git/objects/pack/pack-abc.pack) is corrupt",
            "fatal: INFLATE: DATA STREAM ERROR (incorrect data check)",
            "fatal: pack has bad object at offset 1234",
            "error: corrupt loose object 'deadbeef'",
            "fatal: bad object HEAD",
            "fatal: unable to read sha1 file of a.txt (deadbeef)",
            "fatal: missing blob 0123456789abcdef",
            "fatal: missing tree 0123456789abcdef",
            "fatal: missing commit 0123456789abcdef",
        ];
        for sample in positives {
            assert!(is_git_repo_corrupt(sample), "应识别仓库损坏报错: {sample}");
        }

        let negatives = [
            "error: Your local changes to the following files would be overwritten by checkout:\n\ta.txt",
            "fatal: reference is not a tree: deadbeef",
            "",
        ];
        for sample in negatives {
            assert!(!is_git_repo_corrupt(sample), "不应把普通报错误判为仓库损坏: {sample}");
        }
    }

    /// 辅助：篡改 bare 仓库中指定 `<commit>:a.txt` 对应 blob（无论位于 pack 还是 loose object）。
    async fn corrupt_blob_for_commit(bare: &Path, commit: &str) {
        let blob_oid = super::super::run_git_in(bare, &["rev-parse", &format!("{commit}:a.txt")], super::super::GIT_META_TIMEOUT)
            .await
            .expect("解析 a.txt blob oid 失败")
            .trim()
            .to_string();
        let loose_path = bare.join("objects").join(&blob_oid[..2]).join(&blob_oid[2..]);
        if loose_path.exists() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&loose_path, std::fs::Permissions::from_mode(0o644));
            }
            std::fs::write(&loose_path, b"corrupted-loose-object-bytes").expect("写入损坏 loose object 失败");
            return;
        }

        let pack_dir = bare.join("objects/pack");
        for entry in std::fs::read_dir(&pack_dir).expect("读取 pack 目录失败").flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("idx") {
                continue;
            }
            let out = super::super::run_git_in(bare, &["verify-pack", "-v", &path.display().to_string()], super::super::GIT_META_TIMEOUT)
                .await
                .expect("verify-pack 失败");
            let mut offsets: Vec<(u64, String)> = out
                .lines()
                .filter_map(|line| {
                    let mut parts = line.split_whitespace();
                    let oid = parts.next()?;
                    let _kind = parts.next()?;
                    let _size = parts.next()?;
                    let _size_in_pack = parts.next()?;
                    let offset: u64 = parts.next()?.parse().ok()?;
                    Some((offset, oid.to_string()))
                })
                .collect();
            offsets.sort_by_key(|(off, _)| *off);
            if let Some(pos) = offsets.iter().position(|(_, oid)| oid == &blob_oid) {
                let pack_path = path.with_extension("pack");
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&pack_path, std::fs::Permissions::from_mode(0o644));
                }
                let mut bytes = std::fs::read(&pack_path).expect("读取 pack 文件失败");
                let start = offsets[pos].0 as usize;
                let end = offsets
                    .get(pos + 1)
                    .map(|(next_off, _)| *next_off as usize)
                    .unwrap_or_else(|| bytes.len().saturating_sub(20));
                // 跳过 pack 条目变长头（通常 1~3 字节），改写压缩 payload 字节以触发对象损坏。
                let target_idx = (start + 2).min(end.saturating_sub(1));
                for b in &mut bytes[target_idx..end] {
                    *b ^= 0xFF;
                }
                std::fs::write(&pack_path, &bytes).expect("写回损坏 pack 失败");
                return;
            }
        }
        panic!("未在 loose 或 pack 中找到目标 blob {blob_oid}");
    }

    #[tokio::test]
    async fn align_to_commit_first_time_returns_repo_corrupt_when_pack_is_corrupt() {
        let repo = setup().await;
        super::super::run_git_in(&repo.bare, &["repack", "-a", "-d", "-q"], super::super::GIT_META_TIMEOUT)
            .await
            .expect("repack 失败");
        corrupt_blob_for_commit(&repo.bare, &repo.c1).await;

        let result = align_to_commit(&repo.bare, &repo.ws, &repo.c1, &crate::ownership::WorkspaceOwner::default(), &no_exclude()).await;
        match result {
            Err(ApplyError::RepoCorrupt { detail }) => {
                assert!(is_git_repo_corrupt(&detail), "RepoCorrupt detail 应命中损坏模式: {detail}");
            }
            other => panic!("首次对齐遇到损坏 pack 应返回 RepoCorrupt 而非 CheckoutConflict，实际: {other:?}"),
        }
    }

    #[tokio::test]
    async fn align_to_commit_incremental_returns_repo_corrupt_when_object_is_corrupt() {
        let repo = setup().await;
        align_to_commit(&repo.bare, &repo.ws, &repo.c1, &crate::ownership::WorkspaceOwner::default(), &no_exclude())
            .await
            .expect("首次对齐 c1 应成功");
        corrupt_blob_for_commit(&repo.bare, &repo.c2).await;

        let result = align_to_commit(&repo.bare, &repo.ws, &repo.c2, &crate::ownership::WorkspaceOwner::default(), &no_exclude()).await;
        match result {
            Err(ApplyError::RepoCorrupt { detail }) => {
                assert!(is_git_repo_corrupt(&detail), "RepoCorrupt detail 应命中损坏模式: {detail}");
            }
            other => panic!("增量对齐遇到损坏对象应返回 RepoCorrupt 而非 CheckoutConflict，实际: {other:?}"),
        }
    }
}
