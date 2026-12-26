//! `GitService`：git 组的 transport-neutral 业务语义（T10 从 `api/git.rs` 下沉）。
//!
//! 【三个端点摸的 store 不一样】（从 `api/git.rs` 文件头原样迁移，是协议状态码表反推出的
//! 结论，不是猜的）：
//! - `git/refs`：只碰 `GitRepoStore`（project 级），不查规则、不查锁定/预留。
//! - `git-bundle`：只碰 `GitRepoStore` + 短暂碰 `WorkspaceStore.map`，不拿 `sync_lock`。
//! - `git-base`：两个 store 都要摸，**先 `sync_lock` 后 `repo.lock`**。

use std::marker::Unpin;
use std::sync::Arc;

use forge_proto::generated::git_base_request::GitBaseRequest;
use forge_proto::generated::git_base_response::GitBaseResponse;
use forge_proto::generated::git_bundle_apply_response::GitBundleApplyResponse;
use forge_proto::generated::git_refs_response::GitRefsResponse;
use tokio::io::AsyncRead;

use super::error::{ServiceError, bad_project, log_sync_transfer};
use super::sync::{check_not_locked_or_reserved, check_rules_hash, resolve_workspace};
use super::{RequestIdentity, ServiceContext};
use crate::sync::{Manifest, SyncMode, SyncSummary, build_exclude_set, validate_project_name};

pub struct GitService {
    pub ctx: Arc<ServiceContext>,
}

impl GitService {
    pub async fn git_refs(&self, project: &str) -> Result<GitRefsResponse, ServiceError> {
        validate_project_name(project).map_err(|reason| bad_project(project, reason))?;

        let repo = self.ctx.git_repos.get_or_create(project).await;
        let _guard = repo.lock.lock().await;
        let refs = crate::gitbase::refs::list_refs(&repo.dir, &self.ctx.owner).await.map_err(ServiceError::io)?;

        Ok(GitRefsResponse { refs })
    }

    /// `body` 是流式 bundle 字节（`body_length` 是总长），由 adapter 负责上限检查（HTTP `to_bytes`
    /// / Iroh `read_body` 的 `max_sync_bytes` 都在这层之上），这里直接流式落盘。
    pub async fn git_bundle<R: AsyncRead + Unpin>(
        &self,
        id: &RequestIdentity,
        rules_hash: &str,
        body_length: u64,
        body: R,
    ) -> Result<GitBundleApplyResponse, ServiceError> {
        let started_at = std::time::Instant::now();
        let ws = resolve_workspace(&self.ctx, id).await?;
        check_rules_hash(&ws, rules_hash).await?;

        let repo = self.ctx.git_repos.get_or_create(&id.project).await;
        let _guard = repo.lock.lock().await;
        let outcome = crate::gitbase::bundle::apply_bundle(&repo.dir, body_length, body, &id.project_id, id.workspace_tag.as_deref(), &self.ctx.owner).await;

        match outcome {
            Ok(o) => {
                log_sync_transfer("git-bundle", &id.project, body_length, started_at.elapsed());
                Ok(GitBundleApplyResponse { applied: true, tip: o.tip })
            }
            Err(crate::gitbase::bundle::ApplyError::Invalid { message }) => {
                Err(ServiceError::new(axum::http::StatusCode::UNPROCESSABLE_ENTITY, "BUNDLE_INVALID", message))
            }
            Err(crate::gitbase::bundle::ApplyError::Io(err)) => Err(ServiceError::io(err)),
        }
    }

    /// 同时持有 `Workspace.sync_lock`（先）和 `GitRepo.lock`（后）。
    pub async fn git_base(&self, id: &RequestIdentity, rules_hash: &str, body: GitBaseRequest) -> Result<GitBaseResponse, ServiceError> {
        let ws = resolve_workspace(&self.ctx, id).await?;
        let _ws_guard = ws.sync_lock.lock().await;
        let mut meta_ws = check_rules_hash(&ws, rules_hash).await?;
        check_not_locked_or_reserved(&ws, &meta_ws).await?;

        let repo = self.ctx.git_repos.get_or_create(&id.project).await;
        let _repo_guard = repo.lock.lock().await;

        // 受管域 exclude 与安全剪枝集合提前构建：align 的局部/剪枝 chown 与 manifest 重建共用。
        let exclude_set = build_exclude_set(&meta_ws.exclude).map_err(ServiceError::io)?;
        let dir_prune = crate::sync::build_safe_dir_prune_set(&meta_ws.exclude);

        let align_started = std::time::Instant::now();
        let base_commit: &str = &body.base_commit;
        let align_outcome = crate::gitbase::worktree::align_to_commit_with_prune(
            &repo.dir,
            &ws.dir,
            base_commit,
            &self.ctx.owner,
            &exclude_set,
            dir_prune.as_ref(),
        )
        .await;

        let aligned = match align_outcome {
            Ok(o) => o,
            Err(crate::gitbase::worktree::ApplyError::NeedObjects) => {
                return Err(ServiceError::new(axum::http::StatusCode::CONFLICT, "NEED_OBJECTS", "bare 仓库中没有该 commit，请先调用 git-bundle 推送"));
            }
            Err(crate::gitbase::worktree::ApplyError::CheckoutConflict { detail }) => {
                return Err(ServiceError::new(axum::http::StatusCode::CONFLICT, "CHECKOUT_CONFLICT", format!("checkout 冲突: {detail}")));
            }
            Err(crate::gitbase::worktree::ApplyError::RepoCorrupt { detail }) => {
                tracing::error!(project = %id.project, detail = %detail, "git-base：bare 仓库对象损坏，中止对齐");
                return Err(ServiceError::new(
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    "INTERNAL",
                    format!("runner bare 仓库对象损坏（需运维修复或重建）: {detail}"),
                ));
            }
            Err(crate::gitbase::worktree::ApplyError::Scratch(err)) => return Err(super::sync::scratch_blocked(err)),
            Err(crate::gitbase::worktree::ApplyError::Io(err)) => return Err(ServiceError::io(err)),
        };
        let align_ms = align_started.elapsed().as_millis() as u64;

        // 重建 manifest（安全子树剪枝 + Runner Stat-Cache + 并发 SHA-256，version += 1）。
        let rebuild_started = std::time::Instant::now();
        let current = Manifest::load(&ws.dir).await.map_err(ServiceError::io)?;
        let new_version = current.version + 1;
        let src = aligned.src_dir;
        let ws_dir = ws.dir.clone();
        let owner = self.ctx.owner;
        let exclude_for_rebuild = exclude_set.clone();
        let prune_for_rebuild = dir_prune.clone();
        let new_manifest = tokio::task::spawn_blocking(move || {
            Manifest::rebuild_from_disk_with_options(
                &src,
                Some(&ws_dir),
                &exclude_for_rebuild,
                prune_for_rebuild.as_ref(),
                new_version,
                Some(&owner),
            )
        })
        .await
        .expect("rebuild_from_disk 任务 panic")
        .map_err(ServiceError::io)?;
        let manifest_rebuild_ms = rebuild_started.elapsed().as_millis() as u64;

        let store_started = std::time::Instant::now();
        new_manifest.store(&ws.dir, &self.ctx.owner).await.map_err(ServiceError::io)?;
        let manifest_store_ms = store_started.elapsed().as_millis() as u64;
        let manifest_version = new_manifest.version;

        tracing::info!(
            project = %id.project,
            reused_same_commit = aligned.reused_same_commit,
            align_ms,
            manifest_rebuild_ms,
            manifest_store_ms,
            entries = new_manifest.entries.len(),
            "git-base 完成（runner 侧）"
        );

        // #52：首次对齐没有 old_head，语义上等同于全量（只报总数）。同 commit 短路直接零 diff。增量才有 git diff。
        let summary = if aligned.reused_same_commit {
            SyncSummary {
                mode: SyncMode::GitBase,
                manifest_version,
                total_files: 0,
                added: Vec::new(),
                modified: Vec::new(),
                deletes: Vec::new(),
                truncated: false,
            }
        } else {
            match aligned.old_head {
                None => count_only_summary(SyncMode::Full, manifest_version, new_manifest.entries.len() as u64),
                Some(old) => {
                    let diff_output =
                        crate::gitbase::run_git_in(&repo.dir, &["diff", "--name-status", &old, base_commit], crate::gitbase::GIT_META_TIMEOUT).await;
                    match diff_output {
                        Ok(text) => {
                            let (added_raw, modified_raw, deletes_raw) = parse_git_diff_name_status(&text);
                            // 过滤掉被 exclude 排除、从没真正同步进 workspace 的"幽灵"变更。
                            let mut added: Vec<String> = added_raw.into_iter().filter(|p| !exclude_set.is_match(p)).collect();
                            let mut modified: Vec<String> = modified_raw.into_iter().filter(|p| !exclude_set.is_match(p)).collect();
                            let mut deletes: Vec<String> = deletes_raw.into_iter().filter(|p| !exclude_set.is_match(p)).collect();
                            let total_files = added.len() as u64 + modified.len() as u64 + deletes.len() as u64;
                            let truncated = SyncSummary::truncate_list(&mut added)
                                | SyncSummary::truncate_list(&mut modified)
                                | SyncSummary::truncate_list(&mut deletes);
                            SyncSummary { mode: SyncMode::GitBase, manifest_version, total_files, added, modified, deletes, truncated }
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, old_head = old, base_commit, "git-base：无法计算 diff（old commit 可能已从 bare 仓库消失），退化为只报总数");
                            count_only_summary(SyncMode::GitBase, manifest_version, new_manifest.entries.len() as u64)
                        }
                    }
                }
            }
        };
        meta_ws.push_sync_step(summary);
        meta_ws.synced_commit = Some(base_commit.to_string());
        if let Err(err) = meta_ws.store(&ws.dir, &self.ctx.owner).await {
            tracing::warn!(error = %err, "git-base 完成但持久化 pending_sync_steps 摘要失败（不影响本次同步本身已经成功落盘）");
        }

        Ok(GitBaseResponse { manifest_version })
    }
}

/// #52：首次对齐 / 算不出 diff 两条降级路径共用的"只报总数、不列清单"摘要形状。
fn count_only_summary(mode: SyncMode, manifest_version: u64, total_files: u64) -> SyncSummary {
    SyncSummary { mode, manifest_version, total_files, added: Vec::new(), modified: Vec::new(), deletes: Vec::new(), truncated: false }
}

/// 解析 `git diff --name-status` 输出——`A`/`M`/`D` 对应新增/修改/删除；`R`/`C` 拆成
/// "旧路径删除 + 新路径新增"，不单独引入第四种"重命名"语义。
fn parse_git_diff_name_status(text: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut added = Vec::new();
    let mut modified = Vec::new();
    let mut deletes = Vec::new();
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let mut fields = line.split('\t');
        let status = fields.next().unwrap_or("");
        match status.chars().next() {
            Some('A') => {
                if let Some(p) = fields.next() {
                    added.push(p.to_string());
                }
            }
            Some('M') => {
                if let Some(p) = fields.next() {
                    modified.push(p.to_string());
                }
            }
            Some('D') => {
                if let Some(p) = fields.next() {
                    deletes.push(p.to_string());
                }
            }
            Some('R') | Some('C') => {
                if let Some(old_path) = fields.next() {
                    deletes.push(old_path.to_string());
                }
                if let Some(new_path) = fields.next() {
                    added.push(new_path.to_string());
                }
            }
            _ => {}
        }
    }
    (added, modified, deletes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-11-25 回归（替代 `f2ae28a5` 的一刀切 `NON_GIT_WORKSPACE` 阻断，改为锁内
    /// `clear_or_rotate_scratch` 自愈）：模拟全量 tar 同步后 `src/` 非空且无 `.git` 指针的
    /// 中毒槽位，验证经 `GitService::git_base` 对齐后能够恢复 `.git` 指针并重建 `manifest.json`。
    #[tokio::test]
    async fn git_base_self_heals_non_empty_src_without_git_pointer_and_rebuilds_manifest() {
        let root = std::env::temp_dir().join(format!("forge-runner-test-git-heal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let source = root.join("source");
        let ws_root = root.join("ws-root");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&ws_root).unwrap();

        for cmd in [
            vec!["init", "-q"],
            vec!["config", "user.email", "t@e.c"],
            vec!["config", "user.name", "t"],
        ] {
            crate::gitbase::run_git_in(&source, &cmd, crate::gitbase::GIT_META_TIMEOUT).await.unwrap();
        }
        std::fs::write(source.join("a.txt"), b"hello-git").unwrap();
        crate::gitbase::run_git_in(&source, &["add", "a.txt"], crate::gitbase::GIT_META_TIMEOUT).await.unwrap();
        crate::gitbase::run_git_in(&source, &["commit", "-q", "-m", "init"], crate::gitbase::GIT_META_TIMEOUT).await.unwrap();
        let head = crate::gitbase::run_git_in(&source, &["rev-parse", "HEAD"], crate::gitbase::GIT_META_TIMEOUT)
            .await
            .unwrap()
            .trim()
            .to_string();
        let bundle_path = root.join("init.bundle");
        crate::gitbase::run_git_in(&source, &["bundle", "create", &bundle_path.display().to_string(), "HEAD"], crate::gitbase::GIT_META_TIMEOUT)
            .await
            .unwrap();
        let bundle_bytes = std::fs::read(&bundle_path).unwrap();

        let ctx = Arc::new(crate::services::ServiceContext {
            runner_id: "run_test000001".to_string(),
            workspace_store: Arc::new(crate::sync::WorkspaceStore::new(ws_root.clone())),
            git_repos: Arc::new(crate::gitbase::GitRepoStore::new(ws_root.clone())),
            mgr: Arc::new(crate::mgr::ManagerClient::new("http://127.0.0.1:1")),
            runner_token: Arc::new("test-token".to_string()),
            log_dir: root.join("logs"),
            log_broadcast: Arc::new(crate::exec::logs::LogBroadcastRegistry::new()),
            owner: crate::ownership::WorkspaceOwner::default(),
            limits: crate::services::ServiceLimits {
                max_sync_bytes: 2 * 1024 * 1024 * 1024,
                max_entries: 200_000,
                max_expanded_bytes: 8 * 1024 * 1024 * 1024,
            },
            artifact_codec: Arc::new(crate::exec::artifact_codec::ArtifactCodec::with_defaults(&ws_root)),
        });
        let sync_svc = crate::services::sync::SyncService { ctx: ctx.clone() };
        let git_svc = GitService { ctx: ctx.clone() };

        let identity = RequestIdentity {
            project_id: "prj_test0001".to_string(),
            workspace_tag: Some("wst_poisoned".to_string()),
            job_id: None,
            project: "demo".to_string(),
        };
        let init_req: forge_proto::generated::workspace_init_request::WorkspaceInitRequest = {
            use sha2::{Digest, Sha256};
            let canonical = serde_json::json!({ "exclude": [".git", ".git/**"] });
            let digest = Sha256::digest(serde_json::to_vec(&canonical).unwrap());
            let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
            serde_json::from_value(serde_json::json!({
                "syncRules": { "exclude": [".git", ".git/**"] },
                "syncRulesHash": format!("sha256:{hex}")
            }))
            .unwrap()
        };
        let init_resp = sync_svc.workspace_init(&identity, init_req).await.expect("workspace_init 应成功");
        let rules_hash = init_resp.sync_rules_hash.to_string();

        // 模拟 full 同步覆盖留下的非空无 `.git` 中毒 `src/`（含残留文件）。
        let ws = ctx
            .workspace_store
            .get_or_create(crate::sync::WsKey {
                project_id: identity.project_id.clone(),
                project: identity.project.clone(),
                workspace_tag: identity.workspace_tag.clone(),
            })
            .await;
        std::fs::write(ws.src_dir().join("stale_full_only.txt"), b"no git dir").unwrap();
        assert!(!ws.src_dir().join(".git").exists(), "测试前提：src/ 不含 .git");

        git_svc
            .git_refs(&identity.project)
            .await
            .expect("git_refs 应初始化 bare 仓库");

        git_svc
            .git_bundle(&identity, &rules_hash, bundle_bytes.len() as u64, &bundle_bytes[..])
            .await
            .expect("git_bundle 应成功");

        let base_req: GitBaseRequest = serde_json::from_value(serde_json::json!({ "baseCommit": head })).unwrap();
        let base_resp = git_svc
            .git_base(&identity, &rules_hash, base_req)
            .await
            .expect("非空无 .git 的 workspace 调 git_base 应自愈而非返回 NON_GIT_WORKSPACE");
        assert!(base_resp.manifest_version > init_resp.manifest_version, "对齐后 manifest_version 应递增");
        assert!(ws.src_dir().join(".git").exists(), "自愈后 src/.git 指针必须存在");
        assert!(!ws.src_dir().join("stale_full_only.txt").exists(), "旧无 .git 内容应已被替换");
        assert_eq!(std::fs::read(ws.src_dir().join("a.txt")).unwrap(), b"hello-git");

        let manifest = Manifest::load(&ws.dir).await.unwrap();
        assert_eq!(manifest.version, base_resp.manifest_version);
        assert!(manifest.entries.contains_key("a.txt"), "manifest.json 应重建并包含 a.txt");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_git_diff_name_status_splits_into_added_modified_deleted() {
        let text = "A\tc.txt\nM\ta.txt\nD\tb.txt\n";
        let (added, modified, deletes) = parse_git_diff_name_status(text);
        assert_eq!(added, vec!["c.txt".to_string()]);
        assert_eq!(modified, vec!["a.txt".to_string()]);
        assert_eq!(deletes, vec!["b.txt".to_string()]);
    }

    #[test]
    fn parse_git_diff_name_status_treats_rename_as_delete_plus_add() {
        let text = "R100\told/path.txt\tnew/path.txt\n";
        let (added, modified, deletes) = parse_git_diff_name_status(text);
        assert_eq!(added, vec!["new/path.txt".to_string()]);
        assert!(modified.is_empty());
        assert_eq!(deletes, vec!["old/path.txt".to_string()]);
    }

    #[test]
    fn parse_git_diff_name_status_ignores_empty_lines() {
        let text = "A\ta.txt\n\n";
        let (added, modified, deletes) = parse_git_diff_name_status(text);
        assert_eq!(added, vec!["a.txt".to_string()]);
        assert!(modified.is_empty());
        assert!(deletes.is_empty());
    }

    #[test]
    fn parse_git_diff_name_status_handles_empty_input() {
        let (added, modified, deletes) = parse_git_diff_name_status("");
        assert!(added.is_empty() && modified.is_empty() && deletes.is_empty());
    }

    #[tokio::test]
    async fn git_base_same_commit_short_circuit_still_exposes_tampered_file_via_manifest() {
        let root = std::env::temp_dir().join(format!("forge-runner-test-same-commit-tamper-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let source = root.join("source");
        let ws_root = root.join("ws-root");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&ws_root).unwrap();
        crate::gitbase::run_git_in(&source, &["init", "-q"], crate::gitbase::GIT_META_TIMEOUT).await.unwrap();
        crate::gitbase::run_git_in(&source, &["config", "user.email", "test@example.com"], crate::gitbase::GIT_META_TIMEOUT).await.unwrap();
        crate::gitbase::run_git_in(&source, &["config", "user.name", "test"], crate::gitbase::GIT_META_TIMEOUT).await.unwrap();
        std::fs::write(source.join("Main.kt"), b"clean-v1").unwrap();
        crate::gitbase::run_git_in(&source, &["add", "Main.kt"], crate::gitbase::GIT_META_TIMEOUT).await.unwrap();
        crate::gitbase::run_git_in(&source, &["commit", "-q", "-m", "v1"], crate::gitbase::GIT_META_TIMEOUT).await.unwrap();
        let head = crate::gitbase::run_git_in(&source, &["rev-parse", "HEAD"], crate::gitbase::GIT_META_TIMEOUT)
            .await
            .unwrap()
            .trim()
            .to_string();
        let bundle_path = root.join("all.bundle");
        crate::gitbase::run_git_in(&source, &["bundle", "create", bundle_path.to_str().unwrap(), "HEAD"], crate::gitbase::GIT_META_TIMEOUT)
            .await
            .unwrap();
        let bundle_bytes = std::fs::read(&bundle_path).unwrap();

        let ctx = Arc::new(crate::services::ServiceContext {
            runner_id: "run_test_sc".to_string(),
            workspace_store: Arc::new(crate::sync::WorkspaceStore::new(ws_root.clone())),
            git_repos: Arc::new(crate::gitbase::GitRepoStore::new(ws_root.clone())),
            mgr: Arc::new(crate::mgr::ManagerClient::new("http://127.0.0.1:1")),
            runner_token: Arc::new("test-token".to_string()),
            log_dir: root.join("logs"),
            log_broadcast: Arc::new(crate::exec::logs::LogBroadcastRegistry::new()),
            owner: crate::ownership::WorkspaceOwner::default(),
            limits: crate::services::ServiceLimits {
                max_sync_bytes: 2 * 1024 * 1024 * 1024,
                max_entries: 200_000,
                max_expanded_bytes: 8 * 1024 * 1024 * 1024,
            },
            artifact_codec: Arc::new(crate::exec::artifact_codec::ArtifactCodec::with_defaults(&ws_root)),
        });
        let sync_svc = crate::services::sync::SyncService { ctx: ctx.clone() };
        let git_svc = GitService { ctx: ctx.clone() };
        let identity = RequestIdentity {
            project_id: "prj_same_commit".to_string(),
            workspace_tag: None,
            job_id: None,
            project: "proj_same_commit".to_string(),
        };
        let init_req: forge_proto::generated::workspace_init_request::WorkspaceInitRequest = {
            use sha2::{Digest, Sha256};
            let canonical = serde_json::json!({ "exclude": [] });
            let hex: String = Sha256::digest(serde_json::to_vec(&canonical).unwrap()).iter().map(|b| format!("{b:02x}")).collect();
            serde_json::from_value(serde_json::json!({
                "syncRules": { "exclude": [] },
                "syncRulesHash": format!("sha256:{hex}"),
            }))
            .unwrap()
        };
        let init_resp = sync_svc.workspace_init(&identity, init_req).await.unwrap();
        let rules_hash = init_resp.sync_rules_hash.to_string();
        git_svc.git_refs(&identity.project).await.unwrap();
        git_svc.git_bundle(&identity, &rules_hash, bundle_bytes.len() as u64, &bundle_bytes[..]).await.unwrap();

        let base_req: GitBaseRequest = serde_json::from_value(serde_json::json!({ "baseCommit": head })).unwrap();
        git_svc.git_base(&identity, &rules_hash, base_req.clone()).await.unwrap();

        // 模拟某次构建在 Runner 容器内篡改了 tracked 源码文件 Main.kt（保持同长度并隔 >12ms 验证 ctime_ns）。
        std::thread::sleep(std::time::Duration::from_millis(12));
        let ws = ctx
            .workspace_store
            .get_or_create(crate::sync::WsKey {
                project_id: identity.project_id.clone(),
                project: identity.project.clone(),
                workspace_tag: identity.workspace_tag.clone(),
            })
            .await;
        std::fs::write(ws.src_dir().join("Main.kt"), b"dirty-v1").unwrap();

        // 下一轮同 commit 请求跳过 git checkout，但 git_base 与随后的 manifest() 实读取证必须报出新内容 hash。
        let second_base = git_svc.git_base(&identity, &rules_hash, base_req).await.unwrap();
        let resp = sync_svc.manifest(&identity, &rules_hash).await.unwrap();
        assert_eq!(resp.manifest_version, second_base.manifest_version);
        let entry = resp
            .entries
            .into_iter()
            .find(|e| matches!(e, forge_proto::generated::manifest_response::ManifestResponseEntriesItem::File { path, .. } if path.as_str() == "Main.kt"))
            .expect("Main.kt 必须存在");
        match entry {
            forge_proto::generated::manifest_response::ManifestResponseEntriesItem::File { sha256, .. } => {
                let expected = crate::sync::manifest::hash_file_sha256(&ws.src_dir().join("Main.kt")).unwrap();
                assert_eq!(sha256.as_ref().map(|h| h.to_string()), Some(expected), "同 commit 短路后内容对账必须返回真实篡改后的 sha256");
            }
            _ => unreachable!(),
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn git_base_returns_500_internal_with_detail_when_bare_repo_object_is_corrupt() {
        let root = std::env::temp_dir().join(format!("forge-runner-test-git-corrupt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let source = root.join("source");
        let ws_root = root.join("ws-root");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&ws_root).unwrap();

        for cmd in [
            vec!["init", "-q"],
            vec!["config", "user.email", "t@e.c"],
            vec!["config", "user.name", "t"],
        ] {
            crate::gitbase::run_git_in(&source, &cmd, crate::gitbase::GIT_META_TIMEOUT).await.unwrap();
        }
        std::fs::write(source.join("a.txt"), b"hello-corrupt").unwrap();
        crate::gitbase::run_git_in(&source, &["add", "a.txt"], crate::gitbase::GIT_META_TIMEOUT).await.unwrap();
        crate::gitbase::run_git_in(&source, &["commit", "-q", "-m", "init"], crate::gitbase::GIT_META_TIMEOUT).await.unwrap();
        let head = crate::gitbase::run_git_in(&source, &["rev-parse", "HEAD"], crate::gitbase::GIT_META_TIMEOUT)
            .await
            .unwrap()
            .trim()
            .to_string();
        let blob_oid = crate::gitbase::run_git_in(&source, &["rev-parse", &format!("{head}:a.txt")], crate::gitbase::GIT_META_TIMEOUT)
            .await
            .unwrap()
            .trim()
            .to_string();
        let bundle_path = root.join("init.bundle");
        crate::gitbase::run_git_in(&source, &["bundle", "create", &bundle_path.display().to_string(), "HEAD"], crate::gitbase::GIT_META_TIMEOUT)
            .await
            .unwrap();
        let bundle_bytes = std::fs::read(&bundle_path).unwrap();

        let ctx = Arc::new(crate::services::ServiceContext {
            runner_id: "run_test_corrupt".to_string(),
            workspace_store: Arc::new(crate::sync::WorkspaceStore::new(ws_root.clone())),
            git_repos: Arc::new(crate::gitbase::GitRepoStore::new(ws_root.clone())),
            mgr: Arc::new(crate::mgr::ManagerClient::new("http://127.0.0.1:1")),
            runner_token: Arc::new("test-token".to_string()),
            log_dir: root.join("logs"),
            log_broadcast: Arc::new(crate::exec::logs::LogBroadcastRegistry::new()),
            owner: crate::ownership::WorkspaceOwner::default(),
            limits: crate::services::ServiceLimits {
                max_sync_bytes: 2 * 1024 * 1024 * 1024,
                max_entries: 200_000,
                max_expanded_bytes: 8 * 1024 * 1024 * 1024,
            },
            artifact_codec: Arc::new(crate::exec::artifact_codec::ArtifactCodec::with_defaults(&ws_root)),
        });
        let sync_svc = crate::services::sync::SyncService { ctx: ctx.clone() };
        let git_svc = GitService { ctx: ctx.clone() };
        let identity = RequestIdentity {
            project_id: "prj_corrupt_0001".to_string(),
            workspace_tag: None,
            job_id: None,
            project: "proj_corrupt".to_string(),
        };
        let init_req: forge_proto::generated::workspace_init_request::WorkspaceInitRequest = {
            use sha2::{Digest, Sha256};
            let canonical = serde_json::json!({ "exclude": [".git", ".git/**"] });
            let hex: String = Sha256::digest(serde_json::to_vec(&canonical).unwrap()).iter().map(|b| format!("{b:02x}")).collect();
            serde_json::from_value(serde_json::json!({
                "syncRules": { "exclude": [".git", ".git/**"] },
                "syncRulesHash": format!("sha256:{hex}")
            }))
            .unwrap()
        };
        let init_resp = sync_svc.workspace_init(&identity, init_req).await.expect("workspace_init 应成功");
        let rules_hash = init_resp.sync_rules_hash.to_string();

        git_svc.git_refs(&identity.project).await.unwrap();
        git_svc.git_bundle(&identity, &rules_hash, bundle_bytes.len() as u64, &bundle_bytes[..]).await.unwrap();

        // 破坏 bare 仓库中的 blob 对象文件（commit 对象仍完好，因此不会误落入 NEED_OBJECTS）。
        let bare_dir = ctx.git_repos.dir_for(&identity.project);
        let loose_blob = bare_dir.join("objects").join(&blob_oid[..2]).join(&blob_oid[2..]);
        if !loose_blob.exists() {
            // 若 fetch 时进了 pack，unpack 后删 pack 或直接写损坏字节到 loose 不会覆盖 pack，
            // 先确保 loose 对象存在以便精准破坏它。
            let pack_dir = bare_dir.join("objects/pack");
            for entry in std::fs::read_dir(&pack_dir).unwrap().flatten() {
                if entry.path().extension().and_then(|e| e.to_str()) == Some("pack") {
                    let pack_bytes = std::fs::read(entry.path()).unwrap();
                    let _ = std::fs::remove_file(entry.path());
                    let _ = std::fs::remove_file(entry.path().with_extension("idx"));
                    let mut child = std::process::Command::new("git")
                        .arg("-C")
                        .arg(&bare_dir)
                        .arg("unpack-objects")
                        .stdin(std::process::Stdio::piped())
                        .spawn()
                        .unwrap();
                    use std::io::Write;
                    child.stdin.take().unwrap().write_all(&pack_bytes).unwrap();
                    assert!(child.wait().unwrap().success());
                }
            }
        }
        assert!(loose_blob.exists(), "测试前提：loose blob 必须存在");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&loose_blob, std::fs::Permissions::from_mode(0o644));
        }
        std::fs::write(&loose_blob, b"corrupted-object-payload").unwrap();

        let base_req: GitBaseRequest = serde_json::from_value(serde_json::json!({ "baseCommit": head })).unwrap();
        let err = git_svc
            .git_base(&identity, &rules_hash, base_req)
            .await
            .expect_err("bare 仓库损坏必须中止 git_base");

        assert_eq!(err.status(), axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(err.code(), "INTERNAL", "绝不能返回 CHECKOUT_CONFLICT");
        assert!(
            err.message().contains("runner bare 仓库对象损坏"),
            "错误消息应包含中文提示，实际: {}",
            err.message()
        );
        assert!(
            crate::gitbase::worktree::is_git_repo_corrupt(err.message()),
            "错误消息应保留 git 损坏详情，实际: {}",
            err.message()
        );

        let data_err = crate::network::error::from_service_error(&err);
        assert_eq!(data_err.code, forge_proto::data_plane::DataErrorCode::Internal);
        assert!(data_err.message.contains("runner bare 仓库对象损坏"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
