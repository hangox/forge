//! 同步引擎（D 块，docs/client/03）。阶段 1（瘦垂直切片）只落 `rules_hash`——`workspace-init`
//! 是一切同步操作的入口，其它子模块（全量 tar 构造、changeset、git 基线协商）在切片跑通
//! register→submit→sync→reserve→ready→poll→result→pull 之后再补，见 developer 给
//! team-lead 的阶段排期方案。

pub mod cas;
pub mod changeset;
pub mod full_tar;
pub mod manifest;
pub(crate) mod mode;
pub mod orchestrate;
pub mod pods_cache;
pub mod progress;
pub mod reserve;
pub mod rules_hash;

pub use changeset::{ChangesetBuild, ChangesetCompactBuild, ChangesetInlinePayload, build as build_changeset, build_compact as build_compact_changeset};
pub use full_tar::{FullTarBuild, build as build_full_tar, build_from_manifest as build_full_tar_from_manifest};
pub use manifest::{EffectiveSourcePlan, EffectiveSourcePlanError, LocalManifest, ManifestDiff, MaterializationReport, build_effective_source_plan, build_local as build_local_manifest, build_local_with_materialization, build_local_with_options, build_safe_dir_prune_set, diff as diff_manifest, requires_full_staging, should_use_full};
pub use reserve::{ReserveBackoff, reserve_with_backoff};
pub use rules_hash::compute_rules_hash;

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};

use crate::api::Rejected;

/// full tar / changeset 的本地一次性 body 文件。选择系统临时目录而非工程 `.forge/`：它不是
/// 工程内容、也不该被下一次同步自身发现；Drop 负责常态清理，进程被 kill 的残留由系统临时目录
/// 生命周期处理。重试期间同一个 `SyncSpool` 保持存活，transport 每次 reopen 同一路径，绝不 clone
/// 大 Vec。
#[derive(Debug)]
pub struct SyncSpool {
    path: PathBuf,
}

impl SyncSpool {
    pub fn create(kind: &str) -> Result<(Self, File)> {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        for _ in 0..32 {
            let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!("forge-sync-{kind}-{}-{id}.body", std::process::id()));
            match OpenOptions::new().write(true).read(true).create_new(true).open(&path) {
                Ok(file) => return Ok((Self { path }, file)),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err).with_context(|| format!("创建同步临时文件失败: {}", path.display())),
            }
        }
        anyhow::bail!("无法为 {kind} 创建唯一同步临时文件（连续 32 次路径冲突）")
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 临时 body 当前的字节数。它是一次文件系统查询，因此与 `std::fs::metadata` 一样可能失败。
    pub fn len(&self) -> Result<u64> {
        Ok(std::fs::metadata(&self.path)
            .with_context(|| format!("读取同步临时文件大小失败: {}", self.path.display()))?
            .len())
    }

    /// 临时 body 是否还没有写入任何字节。跟 `len()` 同一次 stat 的失败语义，不能把读盘失败
    /// 静默伪装成“非空”或“空”。
    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }
}

impl Drop for SyncSpool {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_file(&self.path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(path = %self.path.display(), %err, "同步临时文件清理失败");
        }
    }
}

/// `WORKSPACE_RESERVED` / `WORKSPACE_LOCKED` 是"另一个 job 正占用这个 workspace"的瞬态
/// 409（docs/runner/04 把它们跟 `ALREADY_RESERVED` 同列归为暂时性错误）——跟 reserve 的
/// `ALREADY_RESERVED` 同一类"等占用结束自然解除"的竞态（runner 到下一次心跳才释放预留，
/// ≤10s），不该当硬错误中断整轮同步。判断某个 rejection 是不是这一类。
pub fn is_transient_workspace(rejected: &Rejected) -> bool {
    matches!(rejected.code.as_deref(), Some("WORKSPACE_RESERVED") | Some("WORKSPACE_LOCKED"))
}

/// 对"可能撞上 WORKSPACE_RESERVED/LOCKED 瞬态错误"的 sync 操作做原地退避重试——复用
/// `ReserveBackoff` 的退避序列（1s/2s/4s 封顶 4s、累计 30s，跟 `reserve_with_backoff` 同一套
/// 参数，不另造一套）。`operation` 只用于日志；`attempt` 是每次重新发起的异步闭包。返回
/// `Result<Result<T, Rejected>>` 两层（跟 `RunnerClient` 各方法同一个形状）：外层 Err 是
/// transport 层失败直接透传，内层 `Err(rejected)` 是"重试耗尽后仍是瞬态错误"或"非瞬态的
/// 永久拒绝"——调用方据此按原来的 `SyncFailure::Infra` / `SyncFailure::Rejected` 分类，不用
/// 在重试层就把两类错误揉成一种。
pub async fn retry_transient_workspace<T, F, Fut>(
    operation: &str,
    backoff: ReserveBackoff,
    mut attempt: F,
) -> Result<Result<T, Rejected>>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Result<T, Rejected>>>,
{
    let mut waited = Duration::ZERO;
    let mut delay = backoff.initial_delay;
    loop {
        match attempt().await? {
            Ok(value) => return Ok(Ok(value)),
            Err(rejected) if is_transient_workspace(&rejected) && waited < backoff.max_total_wait => {
                tracing::info!(operation, waited_ms = waited.as_millis() as u64, delay_ms = delay.as_millis() as u64, "sync 撞上 WORKSPACE_RESERVED/LOCKED 瞬态错误，退避重试");
                tokio::time::sleep(delay).await;
                waited += delay;
                delay = (delay * 2).min(backoff.max_delay);
            }
            Err(rejected) => return Ok(Err(rejected)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// 单测专用的极小退避参数——验证的是"该不该继续重试/该不该翻倍封顶"这个逻辑本身，不是
    /// "1s 到底等没等"，没有理由让这条测试真的跑 30 秒（跟 reserve.rs 的 tiny_backoff 同一理由）。
    fn tiny_backoff() -> ReserveBackoff {
        ReserveBackoff { initial_delay: Duration::from_millis(1), max_delay: Duration::from_millis(2), max_total_wait: Duration::from_millis(20) }
    }

    fn rejected(code: &str) -> Rejected {
        Rejected { http_status: Some(409), code: Some(code.to_string()), message: code.to_string(), retryable: None }
    }

    #[test]
    fn is_transient_workspace_only_recognizes_the_two_codes() {
        assert!(is_transient_workspace(&rejected("WORKSPACE_RESERVED")));
        assert!(is_transient_workspace(&rejected("WORKSPACE_LOCKED")));
        assert!(!is_transient_workspace(&rejected("VERSION_MOVED")), "VERSION_MOVED 是永久拒绝（前提已变），不该被当成瞬态重试");
        assert!(!is_transient_workspace(&rejected("ALREADY_RESERVED")), "ALREADY_RESERVED 由 reserve_with_backoff 单独处理，不属于这个 helper 的码");
        assert!(!is_transient_workspace(&rejected("BAD_JOB_SECRET")));
    }

    /// 反证测试的核心：第一次 WORKSPACE_LOCKED 时退避重试，第二次成功——证明"瞬态错误"这条
    /// 分支真的在重试，不是把它当硬错误直接返回。
    #[tokio::test]
    async fn retries_on_transient_workspace_error_then_succeeds() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let result = retry_transient_workspace("test", tiny_backoff(), {
            let attempts = attempts.clone();
            move || {
                let attempts = attempts.clone();
                async move {
                    let n = attempts.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        Ok::<std::result::Result<i32, Rejected>, _>(Err(rejected("WORKSPACE_LOCKED")))
                    } else {
                        Ok(Ok(42))
                    }
                }
            }
        })
        .await
        .expect("transport 层不该失败")
        .expect("第二次应该成功");
        assert_eq!(result, 42);
        assert_eq!(attempts.load(Ordering::SeqCst), 2, "第一次 WORKSPACE_LOCKED，第二次才成功，应该正好尝试 2 次");
    }

    /// 反证测试的另一半：永久拒绝（VERSION_MOVED）不该被重试，原样透传——证明这个 helper 没有
    /// 把"所有 409 都重试"。
    #[tokio::test]
    async fn does_not_retry_on_permanent_rejection() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let result = retry_transient_workspace("test", tiny_backoff(), {
            let attempts = attempts.clone();
            move || {
                let attempts = attempts.clone();
                async move {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    Ok::<std::result::Result<i32, Rejected>, _>(Err(rejected("VERSION_MOVED")))
                }
            }
        })
        .await
        .expect("transport 层不该失败");
        match result {
            Err(r) => assert_eq!(r.code.as_deref(), Some("VERSION_MOVED")),
            Ok(_) => panic!("VERSION_MOVED 不该被重试成功"),
        }
        assert_eq!(attempts.load(Ordering::SeqCst), 1, "永久拒绝不该重试，只该尝试 1 次");
    }

    /// 持续瞬态错误超过累计上限后应该放弃，返回最后一个 rejection（而不是无限循环）。
    #[tokio::test]
    async fn gives_up_after_max_total_wait_on_persistent_transient_error() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let result = retry_transient_workspace("test", tiny_backoff(), {
            let attempts = attempts.clone();
            move || {
                let attempts = attempts.clone();
                async move {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    Ok::<std::result::Result<i32, Rejected>, _>(Err(rejected("WORKSPACE_RESERVED")))
                }
            }
        })
        .await
        .expect("transport 层不该失败");
        match result {
            Err(r) => assert_eq!(r.code.as_deref(), Some("WORKSPACE_RESERVED")),
            Ok(_) => panic!("持续瞬态错误超上限后应该放弃并返回 rejection"),
        }
        assert!(attempts.load(Ordering::SeqCst) >= 2, "至少重试过一次之后才放弃");
    }
}
