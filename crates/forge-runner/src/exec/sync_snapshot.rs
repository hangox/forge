//! job 级"这次构建同步了什么"快照：`GET /v1/jobs/:id/sync-files`（#52，用户直接提的需求：
//! "我希望可以显示每次 job 都修改了哪些文件……现在没有文件改动的显示，我不知道每个 job 是
//! 什么情况"）。
//!
//! 【为什么要单开一份 per-job 文件，不直接读 `workspace.json.pending_sync_steps`】后者是
//! **累积中、尚未冻结的状态**——changeset/full/git-base 三个同步端点谁跑完就往里追加一步，
//! 它根本不知道"job_id"这个概念（这几个端点的请求里也确实没有 job_id，见 `docs/runner/02`
//! 「同步组」跟「reserve」是两组不同的端点，只有 `reserve` 同时知道 job_id 和 workspace
//! 状态）。如果 job 详情页直接读 `pending_sync_steps`，会读到"下一次构建正在累积的步骤"
//! 而不是"这个 job 构建时经历了哪些步骤"——两者在"job 构建完之后 workspace 又被下一次
//! 同步推进"这个必然会发生的场景下就会对不上。所以在 `reserve`（这批唯一同时知道 job_id
//! 和当时累积状态的时间点）把 `pending_sync_steps` **原样冻结**一份到这里、然后清空原地
//! 的累加器，job 详情页读的是这份冻结快照，不会随 workspace 后续被别的 job 推进而改变。
//!
//! 落盘方式跟 `exec::artifact_manifest`（同样是"事后要能凭 job_id 查"的 per-job 状态）
//! 完全同构：`{job_id}.sync-files.json`，tmp + 同目录 rename 原子写，`Ok(None)` 表示
//! "这个 job 没有 reserve 过"（下载端点据此判 404，不是 500）。
//!
//! **清理**：跟 `exec::artifact_manifest` 同样的留白——workspace 回收批次落地后一并清理，
//! 这批不假装解决。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::fs;

use crate::sync::SyncSummary;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct JobSyncSnapshot {
    /// 下载端点鉴权用——跟 `exec::artifact_manifest::ArtifactManifest::job_secret` 同一个
    /// 理由：这个端点的信任模型是"一次性构建令牌"，不是设备身份。
    pub job_secret: String,
    /// #52，team-lead 拍板的正确性要求：`reserve` 冻结这份快照时，如果发现 `steps` 是空的，
    /// 说明这次 reserve 之前的累积期间（上一次冻结/workspace 初始化以来）没有发生任何一次
    /// changeset/full/git-base——这个 job 必须显式标记"未发生新同步"，不能因为 `steps`
    /// 恰好是空数组就让前端误以为"这次同步了 0 个文件"（`full` 模式下 0 个文件也是合法
    /// 结果，两者语义不同，靠这个字段区分）。
    pub unchanged_since_last_build: bool,
    /// `reserve` 那一刻，workspace `pending_sync_steps` 的完整拷贝（冻结前先 `mem::take`，
    /// 冻结的同时清空原地累加器，为下一次构建重新累积腾出空间）——**有序**，第一个元素是
    /// 这次构建期间最早发生的那一步。空 `Vec` 覆盖两种情况：workspace 自初始化以来从没
    /// 真正走过任何一条同步端点，以及"确实没有发生新同步"（`unchanged_since_last_build`
    /// 已经把后者标出来了，前端不需要靠 `steps.is_empty()` 自己反推）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<SyncSummary>,
    /// #64：这次构建累积期间，`pending_sync_steps` 是否曾经越过
    /// `sync::workspace_meta::MAX_PENDING_SYNC_STEPS` 上限、被丢过最老的几步——跟
    /// `SyncSummary::truncated`（单个步骤内部路径列表被截断）是两个独立维度，不要混淆：
    /// 这个字段说的是"步骤本身丢了几步"，不是"某一步里的文件列表被截了"。`false` 既覆盖
    /// "没超限"，也覆盖"上一次冻结之后到这次冻结之前的累积期间根本没有发生过越限"——跟
    /// `unchanged_since_last_build` 同理，不需要靠别的字段反推。
    #[serde(default)]
    pub steps_truncated: bool,
}

fn path(log_dir: &Path, job_id: &str) -> PathBuf {
    log_dir.join(format!("{job_id}.sync-files.json"))
}

fn tmp_path(log_dir: &Path, job_id: &str) -> PathBuf {
    log_dir.join(format!("{job_id}.sync-files.json.tmp"))
}

/// 原子写（tmp + 同目录 rename）——`exec::artifact_manifest::persist` 同一个理由：半截
/// JSON 比"文件不存在"更难处理。
pub async fn persist(log_dir: &Path, job_id: &str, snapshot: &JobSyncSnapshot) -> Result<()> {
    fs::create_dir_all(log_dir).await.with_context(|| format!("创建日志目录失败: {}", log_dir.display()))?;
    let raw = serde_json::to_vec_pretty(snapshot).context("序列化同步文件快照失败")?;
    let tmp = tmp_path(log_dir, job_id);
    fs::write(&tmp, raw).await.with_context(|| format!("写入同步文件快照临时文件失败: job_id={job_id}"))?;
    fs::rename(&tmp, path(log_dir, job_id)).await.with_context(|| format!("重命名同步文件快照临时文件失败: job_id={job_id}"))
}

/// `Ok(None)`：这个 job 从没有成功 `reserve` 过（还没走到那一步，或者 job_id 压根不存在）
/// ——调用方据此判 404。`Err`：文件存在但读/解析失败，是内部错误，不能悄悄当成"没有"。
pub async fn load(log_dir: &Path, job_id: &str) -> Result<Option<JobSyncSnapshot>> {
    let raw = match fs::read(path(log_dir, job_id)).await {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("读取同步文件快照失败: job_id={job_id}")),
    };
    let snapshot = serde_json::from_slice(&raw).with_context(|| format!("同步文件快照反序列化失败: job_id={job_id}"))?;
    Ok(Some(snapshot))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::SyncMode;

    fn temp_dir(name: &str) -> PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("forge-runner-test-sync-snapshot-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn sample() -> JobSyncSnapshot {
        JobSyncSnapshot {
            job_secret: "js_test1".to_string(),
            unchanged_since_last_build: false,
            steps: vec![SyncSummary {
                mode: SyncMode::Changeset,
                manifest_version: 7,
                total_files: 2,
                added: vec!["a.txt".to_string()],
                modified: vec!["b.txt".to_string()],
                deletes: vec![],
                truncated: false,
            }],
            steps_truncated: false,
        }
    }

    #[tokio::test]
    async fn load_returns_none_when_snapshot_was_never_persisted() {
        let dir = temp_dir("load-none");
        let result = load(&dir, "job_never_existed").await.expect("目录不存在时读取应该正常返回，不是 Err");
        assert!(result.is_none(), "从没有 reserve 过的 job_id 应该是 Ok(None)，供调用方判 404");
    }

    #[tokio::test]
    async fn persist_then_load_round_trips() {
        let dir = temp_dir("round-trip");
        let snapshot = sample();
        persist(&dir, "job_test1", &snapshot).await.expect("persist 不应失败");

        let loaded = load(&dir, "job_test1").await.expect("load 不应失败").expect("应该能读到刚 persist 的快照");
        assert_eq!(loaded, snapshot);

        assert!(!tmp_path(&dir, "job_test1").exists(), "persist 完成后临时文件应该已经被 rename 掉，不应该残留");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn persist_overwrites_previous_snapshot_for_the_same_job_id() {
        let dir = temp_dir("overwrite");
        persist(&dir, "job_test1", &sample()).await.expect("第一次 persist 不应失败");

        let mut second = sample();
        second.unchanged_since_last_build = true;
        persist(&dir, "job_test1", &second).await.expect("第二次 persist 不应失败");

        let loaded = load(&dir, "job_test1").await.expect("load 不应失败").expect("应该能读到最新的快照");
        assert!(loaded.unchanged_since_last_build, "重复 persist 同一个 job_id 应该覆盖，不是保留第一次的值");
    }

    #[tokio::test]
    async fn round_trips_when_steps_is_empty() {
        let dir = temp_dir("no-steps");
        let snapshot = JobSyncSnapshot { job_secret: "js_test2".to_string(), unchanged_since_last_build: true, steps: vec![], steps_truncated: false };
        persist(&dir, "job_test2", &snapshot).await.expect("persist 不应失败");

        let loaded = load(&dir, "job_test2").await.expect("load 不应失败").expect("应该能读到刚 persist 的快照");
        assert_eq!(loaded, snapshot);
        assert!(loaded.steps.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 【reviewer 揪出的真实 bug，这是它的回归测试】"git-base 对齐 + 紧接着一次 changeset
    /// 推未提交差异"这个正常组合流程，两步都应该原样保留在 `steps` 里，第二步不能把第一步
    /// 吃掉——这是这次从 `Option<SyncSummary>`（覆盖）改成 `Vec<SyncSummary>`（追加）要
    /// 解决的核心问题，这里在存储层单独验证一次（HTTP 层的端到端验证在 `api/sync.rs`）。
    #[tokio::test]
    async fn round_trips_multiple_steps_in_order_without_losing_earlier_ones() {
        let dir = temp_dir("multi-step");
        let snapshot = JobSyncSnapshot {
            job_secret: "js_test3".to_string(),
            unchanged_since_last_build: false,
            steps: vec![
                SyncSummary { mode: SyncMode::GitBase, manifest_version: 5, total_files: 12, added: vec!["c.txt".to_string()], modified: vec![], deletes: vec![], truncated: false },
                SyncSummary { mode: SyncMode::Changeset, manifest_version: 6, total_files: 1, added: vec![], modified: vec!["d.txt".to_string()], deletes: vec![], truncated: false },
            ],
            steps_truncated: false,
        };
        persist(&dir, "job_test3", &snapshot).await.expect("persist 不应失败");

        let loaded = load(&dir, "job_test3").await.expect("load 不应失败").expect("应该能读到刚 persist 的快照");
        assert_eq!(loaded.steps.len(), 2, "两步都应该保留，第二步不能把第一步吃掉");
        assert_eq!(loaded.steps[0].mode, SyncMode::GitBase, "顺序应该保留——第一步是 git-base");
        assert_eq!(loaded.steps[1].mode, SyncMode::Changeset, "第二步是 changeset");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #64：`steps_truncated` 是独立于 `steps` 内容的一个标记位，专门验证它自己也会正确
    /// round-trip（不是靠上面几个恒为 `false` 的测试顺带覆盖）。
    #[tokio::test]
    async fn round_trips_steps_truncated_flag() {
        let dir = temp_dir("steps-truncated");
        let mut snapshot = sample();
        snapshot.steps_truncated = true;
        persist(&dir, "job_test4", &snapshot).await.expect("persist 不应失败");

        let loaded = load(&dir, "job_test4").await.expect("load 不应失败").expect("应该能读到刚 persist 的快照");
        assert!(loaded.steps_truncated, "steps_truncated=true 应该原样保留，不能被序列化/反序列化吞掉");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
