//! git 基线：runner 是纯接收端（docs/runner/01「取数方向（已定）：runner 是纯接收端，
//! 永不主动 fetch origin」），git 数据全部由 client 推。bare 仓库 `repos/{project}.git`
//! **按 project 共享**（不是按 `(device_id, project)`）——docs/runner/01「所有 workspace
//! 共用 object store」，跟 `sync::WorkspaceStore` 那套按设备隔离的目录布局是两套不同的
//! key 空间，这里单独开一个 store，不往 `WorkspaceStore` 里塞。
//!
//! 【这批范围】`GET git/refs`（negotiation 第一步，纯读）+ `POST git-bundle`（接收侧，
//! `bundle.rs`）+ `POST git-base`（对齐 baseCommit，`worktree.rs`）。docs/runner/02:212-249、
//! docs/runner/04「git bundle 的接收与应用」「全量 tar 之后如何恢复 git worktree（B6）」。
//! **B6 本身不在这批**（team-lead：先假设"永远是首次 worktree add"这条主路径），但
//! `worktree.rs` 里的 `git worktree prune` 防御性调用会顺带吸收 B6 的一部分边缘表现，
//! 具体见该文件的文档注释。

pub mod bundle;
pub mod refs;
pub mod worktree;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use tokio::sync::Mutex;

/// 元数据类操作的超时——`for-each-ref`、`cat-file -e`、`bundle verify`、`init --bare`、
/// `update-ref`、`worktree prune`。这类操作**不随仓库/工作区体量变化**，只跟"仓库是否
/// 健康"有关，所以是一个固定值：30 秒，远高于正常耗时（该是秒级），但仍是"人还能等的"
/// 量级——超时主要防"子进程真的挂死了"（bare 仓库损坏导致内部死循环、磁盘 IO 卡住），
/// 不是给"正常但慢"的操作留余量。
pub const GIT_META_TIMEOUT: Duration = Duration::from_secs(30);

/// worktree add / checkout 的超时。**这是一个估计值，不是实测值**——docs 里"654M/26000
/// 文件"那个数字是 `full` 端点的网络传输时间，不是 `git checkout` 的本地磁盘写入时间，
/// 两者量级不能直接套，而这批没有一个大仓库的真实环境能测出准确基准。选了一个保守的固定
/// 天花板：**5 分钟**——按同量级本地磁盘操作应该远快于这个数字给出的安全余量，不是精确
/// 推导。如果将来观察到真实 checkout 经常逼近这个值，需要重新校准，不能假设这个数字永远
/// 够用。
pub const GIT_CHECKOUT_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// bundle fetch/unpack 的超时——**跟这次请求实际传输的字节数成比例，不是固定数**。用请求
/// 的字节数（已经被 `max_sync_bytes` 限过，这个值本身有上限）而不是仓库对象总量（没有上限，
/// 会随时间无界增长）来算：docs/runner/01 对超大项目的建议本就是"运维手动预置 bare"绕开
/// 这条自动路径，所以这个端点该按 `max_sync_bytes`（默认 10GiB）的量级设计，不是按 acme-app
/// 实测的 7.6G 设计——这样超时不会随着仓库变大而失配，因为它压根不依赖仓库大小。
/// `5MB/s` 是刻意保守的下限吞吐假设（真实磁盘/CPU 应该远高于这个），业界/本项目都没有
/// acme-app 规模的 delta 解析实测基准，宁可估宽也不要估窄——估窄会把"健康但慢"的正常操作
/// 系统性地当成"挂死"杀掉，估宽的代价只是"真挂死时要多等一会才发现"，两者不对称。
pub fn bundle_fetch_timeout(bundle_bytes: u64) -> Duration {
    const MIN_ASSUMED_THROUGHPUT_BYTES_PER_SEC: u64 = 5 * 1024 * 1024; // 5 MB/s
    const FLOOR: Duration = Duration::from_secs(60);
    let estimated = Duration::from_secs(bundle_bytes / MIN_ASSUMED_THROUGHPUT_BYTES_PER_SEC);
    estimated.max(FLOOR)
}

/// 一个 project 的 bare 仓库。
pub struct GitRepo {
    /// `{workspace_root}/repos/{project}.git`。
    pub dir: PathBuf,
    /// docs 提到的 per-repo Mutex——串行化同一个 bare 仓库上的操作（init/fetch/checkout/
    /// refs 列举），防止例如"两个请求同时触发首次 `git init --bare`"或"读 refs 时另一个
    /// 请求正在 fetch 写入"这类竞态。粒度是每个 bare repo 一把锁，不是全局一把（不同
    /// project 的 git 操作不该互相阻塞）。
    pub lock: Mutex<()>,
}

pub struct GitRepoStore {
    workspace_root: PathBuf,
    map: Mutex<HashMap<String, Arc<GitRepo>>>,
}

impl GitRepoStore {
    pub fn new(workspace_root: PathBuf) -> Self {
        Self { workspace_root, map: Mutex::new(HashMap::new()) }
    }

    pub fn dir_for(&self, project: &str) -> PathBuf {
        self.workspace_root.join("repos").join(format!("{project}.git"))
    }

    /// 跟 `sync::WorkspaceStore::get_or_create` 同一个模式：不做磁盘 IO，只保证同一个
    /// project 在进程生命周期内拿到同一个 `Arc<GitRepo>`（同一把锁），首次访问才由调用方
    /// （`refs::list_refs`）决定要不要 `git init --bare`。
    pub async fn get_or_create(&self, project: &str) -> Arc<GitRepo> {
        let mut map = self.map.lock().await;
        if let Some(repo) = map.get(project) {
            return repo.clone();
        }
        let dir = self.dir_for(project);
        let repo = Arc::new(GitRepo { dir, lock: Mutex::new(()) });
        map.insert(project.to_string(), repo.clone());
        repo
    }
}

/// 执行一次 git 子进程（不带隐式 `-C`，用于 `git init --bare <dir>` 这类"仓库还不存在"
/// 的调用）。**stderr 不吞**——失败时把它拼进错误信息返回，今天已经在别处栽过"信息被吞掉、
/// 排查时两眼一黑"的坑，这里不重复。**超时由调用方显式传入**——不同操作的正常耗时量级
/// 差异太大（见上面三个超时常量/函数），不能共用一个数字，调用方必须自己判断这次调用属于
/// 哪一档。
pub async fn run_git(args: &[&str], timeout: Duration) -> Result<String> {
    run_git_command(tokio::process::Command::new("git").args(args), args.join(" "), timeout).await
}

/// 同上，隐式带 `-C <repo_dir>`——绝大多数 git 操作都是"对某个已存在的 bare 仓库做什么"，
/// 这个变体避免每个调用点都手写 `-C`。
pub async fn run_git_in(repo_dir: &Path, args: &[&str], timeout: Duration) -> Result<String> {
    let mut command = tokio::process::Command::new("git");
    command.arg("-C").arg(repo_dir);
    command.args(args);
    run_git_command(&mut command, format!("-C {} {}", repo_dir.display(), args.join(" ")), timeout).await
}

async fn run_git_command(command: &mut tokio::process::Command, description: String, timeout: Duration) -> Result<String> {
    command.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true);

    let child = command.spawn().with_context(|| format!("启动 git 子进程失败: git {description}"))?;
    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .with_context(|| format!("git 命令超时（{timeout:?}）: git {description}"))?
        .with_context(|| format!("等待 git 子进程失败: git {description}"))?;

    if !output.status.success() {
        return Err(anyhow!(
            "git {description} 失败（退出码 {:?}）: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    String::from_utf8(output.stdout).with_context(|| format!("git {description} 的 stdout 不是合法 UTF-8"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn get_or_create_returns_the_same_instance_for_the_same_project() {
        let store = GitRepoStore::new(PathBuf::from("/tmp/forge-runner-test-gitrepo-store"));
        let a = store.get_or_create("acme-app").await;
        let b = store.get_or_create("acme-app").await;
        assert!(Arc::ptr_eq(&a, &b), "同一个 project 应该拿到同一个 GitRepo 实例（同一把锁）");
    }

    #[tokio::test]
    async fn run_git_captures_stderr_on_failure_instead_of_swallowing_it() {
        // 【reviewer 指出的真缺口】最初这里断言 `msg.contains("git")`——"git" 这个词来自
        // `run_git_command` 自己拼的错误信息前缀（`"git {description} 失败……"`），不是来自
        // stderr 内容本身；就算把 stderr 整个换成占位符，这条断言依然会通过，测不出它声称
        // 要测的"stderr 真的被透传了"。改成断言只可能来自真实 stderr 内容的文本——这里先
        // 实际跑一遍确认 git 在这个失败场景下真正写到 stderr 的原话
        // （`fatal: cannot change to '...': No such file or directory`），再断言其中一段
        // 不可能来自别处的短语。
        let result = run_git_in(Path::new("/nonexistent/definitely/not/a/repo"), &["status"], GIT_META_TIMEOUT).await;
        let err = result.expect_err("对不存在的目录跑 git status 应该失败");
        let msg = err.to_string();
        assert!(msg.contains("cannot change to"), "错误信息应该带 git 自己写到 stderr 的原话，不是被吞掉: {msg}");
        assert!(msg.contains("No such file or directory"), "同上: {msg}");
    }

    #[test]
    fn bundle_fetch_timeout_scales_with_bytes_but_never_below_the_floor() {
        assert_eq!(bundle_fetch_timeout(0), Duration::from_secs(60), "小 bundle 应该落在地板值上，不是 0");
        assert_eq!(bundle_fetch_timeout(1024), Duration::from_secs(60), "几 KB 的增量 bundle 应该落在地板值上");
        // 2GiB（max_sync_bytes 默认值）/ 5MB/s ≈ 410 秒，应该明显超过地板值。
        let two_gib = 2 * 1024 * 1024 * 1024u64;
        let t = bundle_fetch_timeout(two_gib);
        assert!(t > Duration::from_secs(60), "2GiB 应该显著超过地板值: {t:?}");
        assert!(t < Duration::from_secs(500), "但也不能离谱地大（sanity check）: {t:?}");
    }

    #[tokio::test]
    async fn run_git_times_out_instead_of_hanging_forever() {
        // `sleep 5` 模拟一个"挂死"的 git 子进程；给一个明显小于 5 秒的超时，确认它真的会
        // 被判定超时而不是傻等——用 `sleep` 而不是真的构造一个会挂死的 git 命令，因为后者
        // 很难可靠复现，这里测的是 run_git_command 的超时机制本身，不依赖 git 的具体行为。
        let start = std::time::Instant::now();
        let result = run_git_command(tokio::process::Command::new("sleep").arg("5"), "sleep 5".to_string(), Duration::from_millis(200)).await;
        assert!(result.is_err(), "应该因为超时而失败");
        assert!(start.elapsed() < Duration::from_secs(2), "应该在远小于 5 秒内就返回，证明真的是超时触发的，不是等 sleep 跑完");
    }
}
