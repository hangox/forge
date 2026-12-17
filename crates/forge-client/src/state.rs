//! 工作目录状态：`~/.forge/state/<工作目录绝对路径 hash>.toml`（docs/design/15 §四 决策 C）。
//!
//! 一个概念两处用：`workspaceTag`（工作目录分片 id）与 `replaceJobId` 需要的 `last_job_id`
//! 都记在这一个文件里——**不另造第二个 id**。workspaceTag 稳定地按「工作目录绝对路径」派生
//! （不是分支名、不是机器 id，理由见定稿 §四：两个 worktree 可停同一分支、同一台机器），
//! 所以同一工作目录反复构建拿到同一个 tag，换个工作目录就换 tag。
//!
//! 文件内容（TOML）：
//! ```toml
//! workspace_tag = "wst_<hash 前 12 位>"
//! project       = "acme_android"
//! last_job_id   = "job_…"
//! submitted_at  = 1787…
//! ```

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::forge_home;

/// 工作目录绝对路径的 sha256 hex（64 位）——既是 state 文件名，也是 workspaceTag 的前缀来源。
/// state 文件名用的工作目录哈希。
///
/// **`pub` 是给集成测试用的**（`tests/resolve_job_id_cli.rs`）：那些测试要在一个隔离的
/// `$HOME` 下**预先放好** state 文件，再用真实子进程验证 `pull`/`cancel`/`attach` 省略
/// job id 时确实读到了它。子进程的 `$HOME` 可以用 `Command::env` 干净地设，但测试进程
/// 自己得先算出文件名——而 `forge_home()` 读的是进程级 `$HOME`，在共享的 cargo test 进程
/// 里改它会影响并行跑的其它用例。⇒ 暴露这个纯函数，比让测试自己抄一遍 sha256 逻辑安全
/// （抄一份就会跟这里分叉，然后测试会开始验证一个不存在的文件路径、并且照样"通过"）。
pub fn workdir_hash(workdir: &Path) -> String {
    let abs = if workdir.is_absolute() {
        workdir.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(workdir))
            .unwrap_or_else(|_| workdir.to_path_buf())
    };
    // 规范化：去掉 `..`/`.`（不用 canonicalize——目录可能还没被创建，且我们不想要 symlink 展开）。
    let normalized = normalize_path(&abs);
    Sha256::digest(normalized.as_os_str().to_string_lossy().as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// 极简路径规范化：折叠 `a/../b` → `b`、`./` → 去掉。不做 symlink 解析（那不是分片 id 该依赖的）。
fn normalize_path(path: &Path) -> PathBuf {
    let mut out: Vec<std::ffi::OsString> = Vec::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str().to_os_string()),
        }
    }
    out.iter().collect()
}

/// 稳定的 workspaceTag：`wst_<sha256(工作目录绝对路径) 前 12 位>`。同一工作目录恒等、换目录即变。
pub fn workspace_tag_for(workdir: &Path) -> String {
    let hash = workdir_hash(workdir);
    format!("wst_{}", &hash[..12])
}

/// state 文件路径：`~/.forge/state/{sha256 hex}.toml`。
fn state_path_for(workdir: &Path) -> Result<PathBuf> {
    Ok(forge_home()?.join("state").join(format!("{}.toml", workdir_hash(workdir))))
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WorkspaceState {
    #[serde(default)]
    pub workspace_tag: String,
    #[serde(default)]
    pub project: String,
    #[serde(default)]
    pub last_job_id: Option<String>,
    #[serde(default)]
    pub submitted_at: Option<u64>,
}

impl WorkspaceState {
    /// 读 state（不存在返回 None）。workspace_tag 以文件里记的为准；文件里没有（旧版本/首次）
    /// 时由调用方用 `workspace_tag_for` 现算补上，保证与路径派生一致。
    pub fn load(workdir: &Path) -> Result<Option<WorkspaceState>> {
        let path = state_path_for(workdir)?;
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).context("读取工作目录状态失败"),
        };
        let mut state: WorkspaceState = toml::from_str(&text).context("解析工作目录状态失败")?;
        if state.workspace_tag.is_empty() {
            state.workspace_tag = workspace_tag_for(workdir);
        }
        Ok(Some(state))
    }

    /// **本工作目录上一次提交的 job id**（没有记录 / state 文件不存在都返回 `Ok(None)`）。
    ///
    /// 【为什么单独一个函数】`load(root)?.and_then(|s| s.last_job_id)` 这条链 2026-09-03 长到了
    /// 四处（`cli/pull.rs`、`cli/attach.rs`、`cli/cancel.rs`、`cli/run.rs` 的 `--replace`）。
    /// 按仓库"重复代码抽到统一的地方引用"的约定收在这里。
    ///
    /// 🔴 **它承载的是一条安全语义，不只是省几行**：`pull` / `cancel` / `attach` 省略 job id 时
    /// **必须**从这里取，**不许**去问 manager「本项目最近活跃/最新的那个 job」。后者是
    /// 2026-09-03 事故的形状——`GET /v1/builds` 只按 projectId 过滤，一个 project token 下所有
    /// 机器的 job 混在一张列表里，"最新那条"随时可能是别人的。**本地 state 在结构上不可能是
    /// 别人的**（文件按本工作目录绝对路径的 sha256 寻址，只由本机 `forge run` 成功提交时写入）。
    ///
    /// ⚠️ **`cli/run.rs` 不是本函数的调用方，这不是漏改**：它 `--replace` 时已经为了
    /// `workspace_tag` 把整个 `WorkspaceState` 读出来了，再走一遍这里等于把同一个文件读两次。
    /// 判据是"输入是不是同一个"——这里的入参是**路径**，`run.rs` 手上已经是**读好的 state**。
    pub fn last_job_id_for(workdir: &Path) -> Result<Option<String>> {
        Ok(Self::load(workdir)?.and_then(|s| s.last_job_id))
    }

    /// 写 state（原子：`crate::fs_atomic::write` 保证同一工作目录被多个并发 `forge run`
    /// 进程写同一个 state 文件时不会互相踩踏——见该模块文件头，2026-09-09 从"确定性 tmp
    /// 路径"改过来的，原因是它会在并发下产生 rename ENOENT，回归测试见
    /// `tests/workdir_state_concurrent_save.rs`）。
    pub fn save(&self, workdir: &Path) -> Result<()> {
        let path = state_path_for(workdir)?;
        let text = toml::to_string_pretty(self).context("序列化工作目录状态失败")?;
        crate::fs_atomic::write(&path, text.as_bytes()).context("落盘工作目录状态失败")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_tag_is_stable_for_same_path_and_prefixes_with_wst() {
        let tag1 = workspace_tag_for(Path::new("/a/b/c"));
        let tag2 = workspace_tag_for(Path::new("/a/b/c"));
        assert_eq!(tag1, tag2, "同一路径必须产出同一 tag");
        assert!(tag1.starts_with("wst_"), "tag 必须以 wst_ 开头: {tag1}");
        assert_eq!(tag1.len(), "wst_".len() + 12, "tag 是 wst_ + 12 位 hex: {tag1}");
    }

    #[test]
    fn workspace_tag_differs_for_different_paths() {
        assert_ne!(
            workspace_tag_for(Path::new("/a/b/worktree1")),
            workspace_tag_for(Path::new("/a/b/worktree2")),
            "不同工作目录必须产出不同 tag（分片的根本）"
        );
    }

    #[test]
    fn normalize_collapses_dot_and_dotdot() {
        // /a/b/../c 和 /a/c 归一化后等价 → 同一 tag（路径语义相同）。
        assert_eq!(
            workspace_tag_for(Path::new("/a/b/../c")),
            workspace_tag_for(Path::new("/a/c"))
        );
    }
}
