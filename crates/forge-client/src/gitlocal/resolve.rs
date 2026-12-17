//! 工程是不是 git 工程、git_dir/common_dir 在哪、要不要禁用 git 层
//! （docs/client/03「worktree 指针解析」）。**实现优先走 `git rev-parse --git-dir
//! --git-common-dir`**（文档原话"git 是权威解析器"）——不手工读 `.git` 指针文件、不手工解析
//! `commondir`，那套算法只在文档里作为"没有 git 二进制时报错的依据"存在，不是这里的主路径：
//! git 自己对 worktree/嵌套/`.git` 指向相对路径这些边界情况处理得比手写解析器可靠得多，
//! 重新实现一遍等于给自己找一个"git 修了个 edge case，我们的手写解析器没跟上"的维护负担。

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};

use super::git::run_git_in;

/// `rev-parse` 是本地毫秒级操作（不碰网络），给一个宽松但有限的超时——真卡住时不该让
/// 整个同步流程无限期挂起（docs 对"git 层"的定位本来就是可选加速层，不该比它想加速的
/// 東西还不可靠）。
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitStatus {
    /// 没有 `.git`，或本机没有 `git` 二进制，或 `rev-parse` 本身失败——三种情况 client 侧
    /// 的应对完全相同：禁用 git 层，走全量 tar，所以这里不再细分成三个变体（细分了也没有
    /// 不同的调用方处理逻辑，纯粹增加匹配分支）。具体原因只用于日志文案，不放进类型里。
    Unavailable,
    /// shallow clone——docs/runner/04「保守策略」：git 层禁用，回落纯 manifest 同步，
    /// CLI 应该明示原因（不是静默退化成看起来一样的全量 tar 路径）。
    Shallow,
    Available(GitDirs),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitDirs {
    /// worktree 私有——`HEAD` 在这里，见 docs「HEAD = git_dir/HEAD」。
    pub git_dir: PathBuf,
    /// 对象/refs 的真身——`objects` 在这里，`git bundle create` 的对象来源。
    pub common_dir: PathBuf,
}

pub async fn resolve(project_root: &Path) -> Result<GitStatus> {
    if !project_root.join(".git").exists() {
        return Ok(GitStatus::Unavailable);
    }

    let output = match run_git_in(project_root, &["rev-parse", "--git-dir", "--git-common-dir"], RESOLVE_TIMEOUT).await {
        Ok(output) => output,
        // 没有 git 二进制、或这个目录其实不是一个合法 git 工程（`.git` 存在但内容损坏/不是
        // 预期格式）——都归入"git 层不可用"，不当成硬错误中断整个同步流程，调用方应该
        // 静默降级到全量 tar，这是文档明确的"决策树"分支之一，不是异常路径。
        Err(_) => return Ok(GitStatus::Unavailable),
    };

    let mut lines = output.lines();
    let git_dir_raw = lines.next().context("git rev-parse 输出缺少 git-dir 行——不是预期的 git 版本行为")?;
    let common_dir_raw = lines.next().context("git rev-parse 输出缺少 git-common-dir 行——不是预期的 git 版本行为")?;

    let git_dir = resolve_relative(project_root, git_dir_raw);
    let common_dir = resolve_relative(project_root, common_dir_raw);

    if common_dir.join("shallow").exists() {
        return Ok(GitStatus::Shallow);
    }

    Ok(GitStatus::Available(GitDirs { git_dir, common_dir }))
}

/// `git rev-parse --git-dir`/`--git-common-dir` 的输出可能是相对路径（相对当前工作目录，
/// 这里就是 `project_root`，因为 `run_git_in` 隐式带了 `-C project_root`），也可能是绝对
/// 路径（worktree 的 `.git` 指针文件里写的常常是绝对路径）——两种都要处理，不能假设只有
/// 一种形式。
fn resolve_relative(project_root: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw.trim());
    if p.is_absolute() { p.to_path_buf() } else { project_root.join(p) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command as StdCommand;

    fn temp_dir(name: &str) -> PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("forge-client-test-gitresolve-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = StdCommand::new("git").arg("-C").arg(dir).args(args).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t").status().unwrap();
        assert!(status.success(), "git {args:?} 应该成功");
    }

    #[tokio::test]
    async fn returns_unavailable_when_there_is_no_git_dir_at_all() {
        let dir = temp_dir("non-git");
        let status = resolve(&dir).await.expect("resolve 本身不应该失败——非 git 是正常分支不是错误");
        assert_eq!(status, GitStatus::Unavailable);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn resolves_a_normal_repository() {
        let dir = temp_dir("normal-repo");
        git(&dir, &["init", "-q"]);
        std::fs::write(dir.join("a.txt"), "hello").unwrap();
        git(&dir, &["add", "a.txt"]);
        git(&dir, &["commit", "-q", "-m", "init"]);

        let status = resolve(&dir).await.expect("resolve 不应失败");
        match status {
            GitStatus::Available(dirs) => {
                // 普通仓库：git_dir 应该就是 `<dir>/.git`（规范化后可能带尾部差异，
                // 用 canonicalize 消掉符号链接/大小写这些跟本测试无关的平台差异）。
                let expected = dir.join(".git").canonicalize().unwrap();
                assert_eq!(dirs.git_dir.canonicalize().unwrap(), expected);
                // 普通仓库 common_dir == git_dir（没有独立的 .bare）。
                assert_eq!(dirs.common_dir.canonicalize().unwrap(), expected);
            }
            other => panic!("普通仓库应该解析成 Available，实际: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 【这是 worktree 指针解析要处理的真实场景，不是普通仓库的简化版】用 `git worktree
    /// add` 真的建一个 worktree（`.git` 是指针文件，不是目录），验证 `resolve()` 能正确
    /// 找到共享的 common_dir（bare/主仓库的 objects/refs），而不是把 worktree 私有的
    /// `git_dir` 误当成 common_dir。
    #[tokio::test]
    async fn resolves_a_worktree_pointer_file_to_the_shared_common_dir() {
        let main_repo = temp_dir("worktree-main");
        git(&main_repo, &["init", "-q"]);
        std::fs::write(main_repo.join("a.txt"), "hello").unwrap();
        git(&main_repo, &["add", "a.txt"]);
        git(&main_repo, &["commit", "-q", "-m", "init"]);

        let worktree_dir = temp_dir("worktree-secondary");
        let _ = std::fs::remove_dir_all(&worktree_dir); // git worktree add 要求目标不存在
        git(&main_repo, &["worktree", "add", "-q", "--detach", worktree_dir.to_str().unwrap()]);

        assert!(worktree_dir.join(".git").is_file(), "worktree 的 .git 应该是指针文件，不是目录——这是这条测试要验证的前提");

        let status = resolve(&worktree_dir).await.expect("resolve 不应失败");
        match status {
            GitStatus::Available(dirs) => {
                let expected_common = main_repo.join(".git").canonicalize().unwrap();
                assert_eq!(dirs.common_dir.canonicalize().unwrap(), expected_common, "worktree 的 common_dir 应该指向主仓库的 .git（真正的 objects/refs 所在），不是 worktree 自己的私有 git_dir");
                assert_ne!(dirs.git_dir, dirs.common_dir, "worktree 场景下 git_dir（私有）和 common_dir（共享）必须是两个不同的目录");
            }
            other => panic!("worktree 应该解析成 Available，实际: {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&main_repo);
        let _ = std::fs::remove_dir_all(&worktree_dir);
    }

    #[tokio::test]
    async fn detects_shallow_clone_and_reports_it_distinctly() {
        let origin = temp_dir("shallow-origin");
        git(&origin, &["init", "-q"]);
        for i in 0..3 {
            std::fs::write(origin.join(format!("f{i}.txt")), "x").unwrap();
            git(&origin, &["add", "."]);
            let msg = format!("commit {i}");
            git(&origin, &["commit", "-q", "-m", &msg]);
        }

        let shallow = temp_dir("shallow-clone");
        let _ = std::fs::remove_dir_all(&shallow);
        // 【实测踩坑】本地路径的 `git clone --depth` 会被静默忽略（git 自己会警告
        // "--depth is ignored in local clones; use file:// instead."）——必须显式用
        // `file://` scheme 才能真的产出一个 shallow clone，不然这条测试会在断言那一步
        // 才发现自己根本没测到 shallow 场景（第一版就是这样栽的，加 `file://` 后修好）。
        let origin_url = format!("file://{}", origin.display());
        let status = StdCommand::new("git").args(["clone", "-q", "--depth", "1", &origin_url, shallow.to_str().unwrap()]).status().unwrap();
        assert!(status.success(), "shallow clone 应该成功");

        let result = resolve(&shallow).await.expect("resolve 不应失败");
        assert_eq!(result, GitStatus::Shallow, "shallow clone 应该被明确识别，不是当成普通仓库处理");

        let _ = std::fs::remove_dir_all(&origin);
        let _ = std::fs::remove_dir_all(&shallow);
    }
}
