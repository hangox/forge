//! `GET /v1/sync/:project/git/refs`（docs/runner/02:212-220）——negotiation 的第一步。
//! bare 不存在时 runner 顺手 `git init --bare` 并返回空表；存在则列出全部 refs。

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};

/// bare 仓库是否已初始化——用 `HEAD` 文件是否存在判断，而不是 `dir.exists()`：
/// `git init --bare` 建出来的目录一定有这个文件，用它判断能排除"目录存在但只是个空目录
/// （或上一次 init 中途失败留下的半成品）"被误判成"已初始化"的情况。
fn is_initialized(dir: &Path) -> bool {
    dir.join("HEAD").is_file()
}

/// 返回 `{refname: sha}`。**调用前提：调用方已经持有该 repo 的 `GitRepo::lock`**——本函数
/// 不加锁，串行化由调用方负责（跟 `sync::changeset::apply_blocking` 要求持有 `sync_lock`
/// 是同一个模式）。
///
/// `owner`：首次 `git init --bare` 建出的目录 chown 成目标属主（docs/runner/01「workspace
/// 目录本身、`repos/{project}.git`｜创建时即 chown」）。bare 仓库是**容器内 git 的读取
/// 对象**（`src/.git` 指针指到这里的 worktree 元数据，构建脚本里的 `git rev-parse` 会顺着
/// 读进来）——root 属主的 bare 元数据会让容器内 git 报 dubious ownership（08-25 真机
/// 踩过，docs/runner/06 核对清单 1.5），所以这里不是"顺手统一"，是有真实消费方的。
pub async fn list_refs(repo_dir: &Path, owner: &crate::ownership::WorkspaceOwner) -> Result<HashMap<String, String>> {
    if !is_initialized(repo_dir) {
        if let Some(parent) = repo_dir.parent() {
            tokio::fs::create_dir_all(parent).await.with_context(|| format!("创建 {} 失败", parent.display()))?;
        }
        // `git init --bare` 建目录本身，不需要先手动 mkdir repo_dir。元数据类操作，30 秒档。
        super::run_git(&["init", "--bare", &repo_dir.display().to_string()], super::GIT_META_TIMEOUT).await?;
        let repo_dir = repo_dir.to_path_buf();
        let owner = *owner;
        tokio::task::spawn_blocking(move || owner.chown_tree(&repo_dir))
            .await
            .expect("chown_tree 任务 panic")
            .context("chown bare 仓库失败")?;
        return Ok(HashMap::new()); // docs 原话「bare 不存在时 runner 顺手 git init --bare 并返回空表」。
    }

    // 空仓库（刚 init、还没有任何 ref）对 `for-each-ref` 不是错误，输出就是空字符串——
    // 不需要对"没有 ref"单独判空分支，`output.lines()` 在空字符串上天然产出零次迭代。
    let output = super::run_git_in(repo_dir, &["for-each-ref", "--format=%(refname) %(objectname)"], super::GIT_META_TIMEOUT).await?;
    let mut refs = HashMap::new();
    for line in output.lines() {
        let Some((name, sha)) = line.split_once(' ') else {
            // 理论上不会发生（`for-each-ref` 的 `--format` 是我们自己定的，一定带空格分隔）；
            // 真出现说明 git 版本/输出格式有出入，跳过这一行而不是让整个请求失败——这是列
            // refs 场景，少列一条比整体炸掉更安全，且会在日志里留痕。
            tracing::warn!(line, repo = %repo_dir.display(), "for-each-ref 输出格式不符预期，跳过这一行");
            continue;
        };
        refs.insert(name.to_string(), sha.to_string());
    }
    Ok(refs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn list_refs_initializes_bare_repo_and_returns_empty_table_on_first_call() {
        let dir = std::env::temp_dir().join(format!("forge-runner-test-gitrefs-init-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let refs = list_refs(&dir, &crate::ownership::WorkspaceOwner::default()).await.expect("首次调用应该成功");
        assert!(refs.is_empty(), "刚 init 的空仓库应该返回空表");
        assert!(dir.join("HEAD").is_file(), "应该真的执行了 git init --bare，不是假装成功");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn list_refs_returns_existing_refs_from_a_real_repo() {
        let dir = std::env::temp_dir().join(format!("forge-runner-test-gitrefs-existing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        // 先建一个非 bare 的临时工作区提交一次，再把它当 remote push 进 bare——比手写
        // packfile/直接写 refs 文件更贴近真实场景，且复用的是我们自己的 `run_git` 系列
        // 函数（间接验证它们本身可用，不是只测 list_refs 这一层）。
        let work = std::env::temp_dir().join(format!("forge-runner-test-gitrefs-work-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&work);
        std::fs::create_dir_all(&work).unwrap();
        super::super::run_git(&["init", "--bare", &dir.display().to_string()], super::super::GIT_META_TIMEOUT).await.unwrap();
        super::super::run_git_in(&work, &["init", "-q"], super::super::GIT_META_TIMEOUT).await.unwrap();
        super::super::run_git_in(&work, &["config", "user.email", "test@example.com"], super::super::GIT_META_TIMEOUT).await.unwrap();
        super::super::run_git_in(&work, &["config", "user.name", "test"], super::super::GIT_META_TIMEOUT).await.unwrap();
        std::fs::write(work.join("a.txt"), b"hello").unwrap();
        super::super::run_git_in(&work, &["add", "a.txt"], super::super::GIT_META_TIMEOUT).await.unwrap();
        super::super::run_git_in(&work, &["commit", "-q", "-m", "init"], super::super::GIT_META_TIMEOUT).await.unwrap();
        super::super::run_git_in(&work, &["push", &dir.display().to_string(), "HEAD:refs/forge/dev_test0000000000"], super::super::GIT_META_TIMEOUT).await.unwrap();

        let refs = list_refs(&dir, &crate::ownership::WorkspaceOwner::default()).await.expect("已存在的仓库应该能正常列出 refs");
        assert_eq!(refs.len(), 1);
        let sha = refs.get("refs/forge/dev_test0000000000").expect("应该能看到刚 push 的 ref");
        assert_eq!(sha.len(), 40, "应该是完整的 40 位 sha1（这批工程不太可能用 sha256 仓库）");

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&work);
    }
}
