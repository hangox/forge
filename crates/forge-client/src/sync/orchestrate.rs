//! 同步引擎的编排层：`sync_inline`（workspace-init → manifest → git 判定 → changeset|full
//! 传输）从 `cli/run.rs` 抽出到这里，供 Android v1 与 iOS native v2 两条路径共用。
//!
//! 抽取理由（不是提前架构）：native v2 的 canary 采用 gpt-sol 裁决的「先同步、后核对、再
//! submit」顺序（正式协议没有 reserve/ready，runner 会在 poll `next` 时立刻领走 leased job，
//! 先提交再同步会让 runner 在空 workspace 上执行）。同步这一步跟 Android v1 是同一套引擎，
//! 唯一的差异是时序（native 在 submit 前调用、Android 在 submit 后调用）与产物回传形态
//! （native 是目录，Android 是单文件）。把引擎留在一份地方，避免两条路径各抄一份后语义分叉。

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use forge_proto::generated::manifest_response::ManifestResponse;
use forge_proto::generated::post_ready_request::PostReadyRequestSyncStatsMode;
use forge_proto::generated::workspace_init_request::WorkspaceInitRequest;

use crate::api::Rejected;
use crate::config::project::MANDATORY_SYNC_EXCLUDES;
use crate::config::{ProjectConfig, SyncEngineMode};
use crate::gitlocal::{GitStatus, resolve, sync_via_git};
use crate::network::transport::{BodySource, ContentEncoding, RunnerTransport, WorkspaceInitResult};
use crate::sync::manifest::{LocalEntry, default_client_stat_cache_path};
use crate::sync::progress::ByteMeter;
use crate::sync::{
    ChangesetInlinePayload, LocalManifest, ManifestDiff, ReserveBackoff, build_compact_changeset,
    build_full_tar_from_manifest, build_local_with_options, build_safe_dir_prune_set,
    compute_rules_hash, diff_manifest, requires_full_staging, retry_transient_workspace,
    should_use_full,
};

/// 同步阶段细粒度子耗时分解（毫秒），供 `StageBreakdown` 日志排障定位热点。
#[derive(Debug, Clone, Default)]
pub(crate) struct SyncStageBreakdown {
    pub(crate) init_ms: u64,
    pub(crate) git_resolve_ms: u64,
    pub(crate) git_sync_ms: u64,
    pub(crate) local_scan_ms: u64,
    pub(crate) remote_manifest_ms: u64,
    pub(crate) diff_ms: u64,
    pub(crate) changeset_build_ms: u64,
    pub(crate) upload_ms: u64,
}

/// 一次同步的统计结果——`mode` 描述这次同步实际走的路径（None=无需传输 / Full=全量 /
/// Incremental=changeset），供终端展示与 `ready` 的 syncStats 上报；与执行器种类无关，
/// native 同步后不做 ready，但统计本身仍有展示价值。
#[derive(Debug)]
pub(crate) struct SyncStats {
    pub(crate) manifest_version: u64,
    pub(crate) mode: PostReadyRequestSyncStatsMode,
    pub(crate) bytes: u64,
    pub(crate) files: u64,
    pub(crate) materialization: crate::sync::MaterializationReport,
    pub(crate) breakdown: SyncStageBreakdown,
}

#[derive(Debug)]
pub(crate) enum SyncFailure {
    /// 携带 `Rejected` 结构体而不是 String：退出码要按 code 查默认映射表
    /// （cli/exit_codes.rs）——WORKSPACE_RESERVED/LOCKED、ALREADY_RESERVED、NEED_OBJECTS
    /// 这些暂时性码必须落 NotReady(4)，把 code 提前拍平成字符串就丢了这层信息。
    Rejected(Rejected),
    /// FPP v2 `sync.plan` 同步前规划或护栏校验失败：0 字节进网络，映射 `LocalActionFailed(6)`。
    PlanFailed(String),
    /// FPP v2 `sync.audit` 插件拦截（docs/design/48 §4.1）：源码 0 字节进网络，映射 `LocalActionFailed(6)`。
    AuditDenied(String),
    Infra(anyhow::Error),
}

/// 同步阶段传给 FPP v2 插件（`sync.plan` / `shim.collect` / `sync.audit`）的可选任务、变体与目标标签上下文。
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SyncPluginContext<'a> {
    pub(crate) task_name: Option<&'a str>,
    pub(crate) variant_name: Option<&'a str>,
    pub(crate) target_tags: &'a [String],
    pub(crate) variant_plugins:
        Option<&'a BTreeMap<String, BTreeMap<String, serde_json::Value>>>,
}

/// 同步在本地计划形成后，所有后续拒绝都必须携带同一份物化报告。报告不塞进 manager
/// wire，也不依赖每个新增 rejection 分支手工记住复制字段；`sync_inline` 在一个边界
/// 上统一包装，`sync_reserve_ready` 在一个出口统一打印。
#[derive(Debug)]
pub(crate) struct SyncFailureWithReport {
    pub(crate) failure: SyncFailure,
    pub(crate) materialization: crate::sync::MaterializationReport,
}

impl From<SyncFailure> for SyncFailureWithReport {
    fn from(failure: SyncFailure) -> Self {
        Self { failure, materialization: Default::default() }
    }
}

fn estimate_entry_bytes(entry: &LocalEntry) -> u64 {
    match entry {
        LocalEntry::File { size, .. } => size.saturating_add(512),
        LocalEntry::Symlink { link_target } => (link_target.len() as u64).saturating_add(128),
    }
}

fn estimate_manifest_bytes(local: &LocalManifest) -> u64 {
    local.entries.values().map(estimate_entry_bytes).sum()
}

fn estimate_diff_bytes(local: &LocalManifest, diff: &ManifestDiff) -> u64 {
    let upserts = diff
        .upserts
        .iter()
        .filter_map(|path| local.entries.get(path))
        .map(estimate_entry_bytes)
        .sum::<u64>();
    upserts.saturating_add((diff.deletes.len() as u64).saturating_mul(128))
}

pub(crate) fn is_source_changed(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| cause.downcast_ref::<crate::sync::manifest::SourceChanged>().is_some())
}

/// full 编码期间源文件变化时只允许一次“重新规划→重新编码”。第二次仍变化就把
/// `SOURCE_CHANGED` 原样交给调用方，禁止把两个 attempt 的内容拼成一个 body。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn build_full_tar_with_replan(
    root: &Path,
    exclude: &globset::GlobSet,
    max_materialized_bytes: u64,
    local: &LocalManifest,
) -> Result<(crate::sync::FullTarBuild, LocalManifest)> {
    let (build, refreshed, _) =
        build_full_tar_with_replan_options(root, exclude, None, None, max_materialized_bytes, local)?;
    Ok((build, refreshed))
}

/// 同 [`build_full_tar_with_replan`]，额外返回是否经历了 `SourceChanged` 重扫（供 `sync.audit` 复审）。
pub(crate) fn build_full_tar_with_replan_flag(
    root: &Path,
    exclude: &globset::GlobSet,
    max_materialized_bytes: u64,
    local: &LocalManifest,
) -> Result<(crate::sync::FullTarBuild, LocalManifest, bool)> {
    build_full_tar_with_replan_options(root, exclude, None, None, max_materialized_bytes, local)
}

fn build_full_tar_with_replan_options(
    root: &Path,
    exclude: &globset::GlobSet,
    dir_prune: Option<&globset::GlobSet>,
    stat_cache_path: Option<&Path>,
    max_materialized_bytes: u64,
    local: &LocalManifest,
) -> Result<(crate::sync::FullTarBuild, LocalManifest, bool)> {
    match build_full_tar_from_manifest(root, local) {
        Ok(build) => Ok((build, local.clone(), false)),
        Err(err) if is_source_changed(&err) => {
            let refreshed = build_local_with_options(root, exclude, max_materialized_bytes, dir_prune, stat_cache_path)?;
            let build = build_full_tar_from_manifest(root, &refreshed)?;
            Ok((build, refreshed, true))
        }
        Err(err) => Err(err),
    }
}

/// 公共 `sync.audit` 门禁执行封装：任一插件 `deny` 时映射为 `SyncFailure::AuditDenied`，
/// 确保在任何源码内容发往网络之前中断（含 `SourceChanged` 重扫复审与 `sync_via_git` HEAD 跟踪集）。
async fn audit_sync_manifest(
    root: &Path,
    project: &ProjectConfig,
    local: &LocalManifest,
    include_git_head: bool,
    plugin_ctx: SyncPluginContext<'_>,
) -> std::result::Result<(), SyncFailureWithReport> {
    if !project.plugins.values().any(|p| p.enabled) {
        return Ok(());
    }
    let git_tracked = if include_git_head {
        crate::plugins::collect_git_head_tracked_paths(root)
            .await
            .map_err(|e| SyncFailureWithReport {
                failure: SyncFailure::Infra(e),
                materialization: local.materialization.clone(),
            })?
    } else {
        Vec::new()
    };
    match crate::plugins::run_sync_audits_for_manifest(
        root,
        project,
        local,
        &git_tracked,
        plugin_ctx.task_name,
        plugin_ctx.variant_name,
        plugin_ctx.variant_plugins,
    )
    .await
    {
        Ok(()) => Ok(()),
        Err(err) if err.downcast_ref::<crate::plugins::SyncAuditDenied>().is_some() => {
            Err(SyncFailureWithReport {
                failure: SyncFailure::AuditDenied(format!("{err:#}")),
                materialization: local.materialization.clone(),
            })
        }
        Err(err) => Err(SyncFailureWithReport {
            failure: SyncFailure::Infra(err),
            materialization: local.materialization.clone(),
        }),
    }
}

async fn scan_local_async(
    root: &Path,
    exclude: Arc<globset::GlobSet>,
    dir_prune: Option<Arc<globset::GlobSet>>,
    stat_cache_path: Option<std::path::PathBuf>,
    max_materialized_bytes: u64,
) -> Result<(LocalManifest, u64)> {
    let root_owned = root.to_path_buf();
    let started = std::time::Instant::now();
    let manifest = tokio::task::spawn_blocking(move || {
        build_local_with_options(
            &root_owned,
            &exclude,
            max_materialized_bytes,
            dir_prune.as_deref(),
            stat_cache_path.as_deref(),
        )
    })
    .await
    .map_err(|err| anyhow::anyhow!("本地扫描任务异常退出: {err}"))??;
    Ok((manifest, started.elapsed().as_millis() as u64))
}

fn build_sync_exclude_pair(
    project: &ProjectConfig,
    pods_path: Option<&str>,
    pods_cache_hit: bool,
) -> Result<(Arc<globset::GlobSet>, Option<Arc<globset::GlobSet>>)> {
    let mut sync = project.sync.clone();
    if pods_cache_hit && let Some(path) = pods_path {
        crate::sync::pods_cache::append_dynamic_exclude(&mut sync.exclude, path);
    }
    let mut effective_patterns: Vec<String> =
        MANDATORY_SYNC_EXCLUDES.iter().map(|s| (*s).to_string()).collect();
    effective_patterns.extend(sync.exclude.iter().cloned());
    let prune = build_safe_dir_prune_set(&effective_patterns).map(Arc::new);
    let exclude = Arc::new(sync.build_exclude_globset()?);
    Ok((exclude, prune))
}

/// 判断本次同步是否切换单轨单文件 CAS（不传 `.git`）模式。
///
/// 门控规则（docs/design/47 向后兼容兜底）：
///   1. 对端 Runner 必须支持 `casSyncSupported == true`；
///   2. 工程显式声明 `sync_engine = "cas"` 时走 CAS；
///   3. 工程启用 `[plugins.git]` 且对端 Runner 支持 `pluginShimsSupported == true` 时走 CAS；
///   4. 本地不是完整可用 Git 仓（非 Git 或 shallow）时自动走 CAS；
///   5. 其余完整 Git 仓（例如未同步 `[plugins.git]` 的旧业务分支，或对端未装 `forge-shim`）
///      平滑回退既有 `sync_via_git`（保留远端 `.git`）。
fn should_use_cas_sync(
    project: &ProjectConfig,
    init_result: &WorkspaceInitResult,
    git_status: &GitStatus,
) -> bool {
    if init_result.cas_sync_supported != Some(true) {
        return false;
    }
    if project.sync_engine == Some(SyncEngineMode::Cas) {
        return true;
    }
    let git_plugin_enabled = project.plugins.get("git").is_some_and(|p| p.enabled);
    if git_plugin_enabled && init_result.plugin_shims_supported == Some(true) {
        return true;
    }
    !matches!(git_status, GitStatus::Available(_))
}

#[allow(clippy::too_many_arguments)]
async fn sync_via_cas(
    runner: &dyn RunnerTransport,
    root: &Path,
    project: &ProjectConfig,
    rules_hash: &str,
    initial_base_version: u64,
    initial_local: LocalManifest,
    exclude: &Arc<globset::GlobSet>,
    dir_prune: &Option<Arc<globset::GlobSet>>,
    stat_cache_path: &Option<std::path::PathBuf>,
    meter: Option<Arc<ByteMeter>>,
    mut breakdown: SyncStageBreakdown,
    cas_encoding: crate::sync::cas::CasUploadEncoding,
    plugin_ctx: SyncPluginContext<'_>,
) -> std::result::Result<SyncStats, SyncFailureWithReport> {
    let mut active_local = initial_local;
    let mut current_base_version = initial_base_version;
    let mut total_uploaded_bytes = 0u64;
    let mut refreshed_once = false;

    'replan: loop {
        for round in 0..2 {
            let build_started = std::time::Instant::now();
            let reconcile_pkt =
                match crate::sync::cas::build_reconcile_packet(current_base_version, &active_local)
                {
                    Ok(pkt) => pkt,
                    Err(err) if is_source_changed(&err) && !refreshed_once => {
                        refreshed_once = true;
                        let (next_local, scan_ms) = scan_local_async(
                            root,
                            exclude.clone(),
                            dir_prune.clone(),
                            stat_cache_path.clone(),
                            project.sync.max_materialized_bytes,
                        )
                        .await
                        .map_err(|e| SyncFailureWithReport {
                            failure: SyncFailure::Infra(e),
                            materialization: active_local.materialization.clone(),
                        })?;
                        breakdown.local_scan_ms = breakdown.local_scan_ms.saturating_add(scan_ms);
                        audit_sync_manifest(root, project, &next_local, false, plugin_ctx).await?;
                        active_local = next_local;
                        continue 'replan;
                    }
                    Err(err) => {
                        return Err(SyncFailureWithReport {
                            failure: SyncFailure::Infra(err),
                            materialization: active_local.materialization.clone(),
                        });
                    }
                };
            breakdown.diff_ms = breakdown
                .diff_ms
                .saturating_add(build_started.elapsed().as_millis() as u64);

            let reconcile_started = std::time::Instant::now();
            let resp = match retry_transient_workspace(
                "cas-reconcile",
                ReserveBackoff::default(),
                || {
                    let body = match runner.kind() {
                        crate::network::transport::TransportKind::Http => {
                            BodySource::Bytes(Vec::new())
                        }
                        crate::network::transport::TransportKind::Iroh => {
                            BodySource::Bytes(reconcile_pkt.iroh_body_bytes.clone())
                        }
                    };
                    runner.changeset_wire(
                        &project.name,
                        rules_hash,
                        reconcile_pkt.meta_wire.clone(),
                        body,
                    )
                },
            )
            .await
            .map_err(|err| SyncFailureWithReport {
                failure: SyncFailure::Infra(err),
                materialization: active_local.materialization.clone(),
            })? {
                Ok(resp) => resp,
                Err(rejected) => {
                    return Err(SyncFailureWithReport {
                        failure: SyncFailure::Rejected(rejected),
                        materialization: active_local.materialization.clone(),
                    });
                }
            };
            breakdown.remote_manifest_ms = breakdown
                .remote_manifest_ms
                .saturating_add(reconcile_started.elapsed().as_millis() as u64);
            current_base_version = resp.base.manifest_version;

            if resp.missing_blobs.is_empty() {
                let applied = resp.applied_files.unwrap_or(0);
                let mode = if applied == 0 && total_uploaded_bytes == 0 {
                    PostReadyRequestSyncStatsMode::None
                } else {
                    PostReadyRequestSyncStatsMode::Incremental
                };
                return Ok(SyncStats {
                    manifest_version: resp.base.manifest_version,
                    mode,
                    bytes: total_uploaded_bytes,
                    files: applied,
                    materialization: active_local.materialization,
                    breakdown,
                });
            }

            if round == 1 {
                return Err(SyncFailureWithReport {
                    failure: SyncFailure::Infra(anyhow::anyhow!(
                        "CAS 同步在补传后二次对账仍缺失 {} 个对象，已中止以防死循环",
                        resp.missing_blobs.len()
                    )),
                    materialization: active_local.materialization,
                });
            }

            let batches = crate::sync::cas::plan_upload_batches(
                &resp.missing_blobs,
                &active_local,
                crate::sync::cas::MAX_CAS_UPLOAD_BATCH_RAW_BYTES,
            )
            .map_err(|err| SyncFailureWithReport {
                failure: SyncFailure::Infra(err),
                materialization: active_local.materialization.clone(),
            })?;

            if runner.kind() == crate::network::transport::TransportKind::Iroh
                && let Some(meter) = &meter
            {
                let total_missing_raw: u64 = batches
                    .iter()
                    .flat_map(|b| b.iter())
                    .map(|item| item.size)
                    .sum();
                meter.set_preparation_expected(
                    total_missing_raw >= crate::sync::progress::MIN_PROGRESS_BYTES,
                );
            }

            let mut need_replan = false;
            for batch in batches {
                let batch_build_started = std::time::Instant::now();
                let root_owned = root.to_path_buf();
                let local_snapshot = active_local.clone();
                let base_ver = current_base_version;
                let batch_res = tokio::task::spawn_blocking(move || {
                    crate::sync::cas::build_upload_batch_spool_with_encoding(
                        &root_owned,
                        &local_snapshot,
                        base_ver,
                        &batch,
                        cas_encoding,
                    )
                })
                .await
                .map_err(|join_err| anyhow::anyhow!("CAS 批次打包任务异常退出: {join_err}"))
                .and_then(|inner| inner);
                breakdown.changeset_build_ms = breakdown
                    .changeset_build_ms
                    .saturating_add(batch_build_started.elapsed().as_millis() as u64);

                let batch_build = match batch_res {
                    Ok(build) => build,
                    Err(err) if is_source_changed(&err) && !refreshed_once => {
                        refreshed_once = true;
                        need_replan = true;
                        break;
                    }
                    Err(err) => {
                        return Err(SyncFailureWithReport {
                            failure: SyncFailure::Infra(err),
                            materialization: active_local.materialization.clone(),
                        });
                    }
                };

                let upload_started = std::time::Instant::now();
                let upload_resp = match retry_transient_workspace(
                    "cas-upload-blobs",
                    ReserveBackoff::default(),
                    || {
                        if let Some(meter) = &meter {
                            meter.reset_sent();
                        }
                        let body = match runner.kind() {
                            crate::network::transport::TransportKind::Http => BodySource::file(
                                batch_build.payload_spool.path().to_path_buf(),
                                batch_build.payload_len,
                            ),
                            crate::network::transport::TransportKind::Iroh => BodySource::file(
                                batch_build.iroh_body_spool.path().to_path_buf(),
                                batch_build.iroh_body_len,
                            )
                            .with_optional_meter(meter.clone()),
                        };
                        runner.changeset_wire(
                            &project.name,
                            rules_hash,
                            batch_build.meta_wire.clone(),
                            body,
                        )
                    },
                )
                .await
                .map_err(|err| SyncFailureWithReport {
                    failure: SyncFailure::Infra(err),
                    materialization: active_local.materialization.clone(),
                })? {
                    Ok(resp) => resp,
                    Err(rejected) => {
                        return Err(SyncFailureWithReport {
                            failure: SyncFailure::Rejected(rejected),
                            materialization: active_local.materialization.clone(),
                        });
                    }
                };
                breakdown.upload_ms = breakdown
                    .upload_ms
                    .saturating_add(upload_started.elapsed().as_millis() as u64);
                total_uploaded_bytes = total_uploaded_bytes.saturating_add(batch_build.payload_len);
                current_base_version = upload_resp.base.manifest_version;
            }

            if need_replan {
                let (next_local, scan_ms) = scan_local_async(
                    root,
                    exclude.clone(),
                    dir_prune.clone(),
                    stat_cache_path.clone(),
                    project.sync.max_materialized_bytes,
                )
                .await
                .map_err(|e| SyncFailureWithReport {
                    failure: SyncFailure::Infra(e),
                    materialization: active_local.materialization.clone(),
                })?;
                breakdown.local_scan_ms = breakdown.local_scan_ms.saturating_add(scan_ms);
                audit_sync_manifest(root, project, &next_local, false, plugin_ctx).await?;
                active_local = next_local;
                continue 'replan;
            }
        }
    }
}

async fn sync_inline(
    runner: &dyn RunnerTransport,
    root: &Path,
    project: &ProjectConfig,
    full_sync_threshold: f64,
    meter: Option<Arc<ByteMeter>>,
    plugin_ctx: SyncPluginContext<'_>,
) -> std::result::Result<SyncStats, SyncFailureWithReport> {
    let mut breakdown = SyncStageBreakdown::default();
    let sync_plan = if project.plugins.values().any(|p| p.enabled) {
        Box::pin(crate::plugins::run_sync_plans_for_context(
            root,
            project,
            plugin_ctx.task_name,
            plugin_ctx.variant_name,
            plugin_ctx.target_tags,
            plugin_ctx.variant_plugins,
        ))
        .await
        .map_err(|err| SyncFailure::PlanFailed(format!("{err:#}")))?
    } else {
        crate::plugins::EffectiveSyncPlan::default()
    };
    // 用 `Option<Box<ProjectConfig>>` 避免在跨 `.await` 的大 Future 状态机内平铺整个 `ProjectConfig`（防 debug 2MiB 线程栈溢出）。
    let effective_project: Option<Box<ProjectConfig>> = if sync_plan.has_project_overrides() {
        Some(Box::new(sync_plan.apply_to_project(project)))
    } else {
        None
    };
    let project: &ProjectConfig = effective_project.as_deref().unwrap_or(project);
    let cas_encoding = sync_plan.cas_upload_encoding();
    for (plugin_name, note) in &sync_plan.notes {
        eprintln!("· [plugin:{plugin_name}] {note}");
    }

    let rules_hash = compute_rules_hash(&project.sync.exclude);
    let pods_input =
        if sync_plan.directory_cache == Some(crate::plugins::DirectoryCachePolicy::Disabled) {
            None
        } else {
            let pods_discovery =
                crate::sync::pods_cache::discover(root).map_err(SyncFailure::Infra)?;
            // Pods 缓存协商的异常/降级必须打到**终端**，不能只走 tracing（详见 clientlog.rs）。
            for notice in &pods_discovery.notices {
                eprintln!("{}", notice.render_for_terminal());
                tracing::warn!(notice = ?notice, "Pods 缓存协商状态变化");
            }
            pods_discovery.input
        };
    let stat_cache_path = default_client_stat_cache_path(root);
    let init: WorkspaceInitRequest = serde_json::from_value(serde_json::json!({
        "syncRules": {"exclude": project.sync.exclude},
        "syncRulesHash": rules_hash,
    }))
    .map_err(|err| SyncFailure::Infra(err.into()))?;

    // 时序契约（docs/design/47 §4.2 & §5.4）：
    // - 无 Pods 输入时（绝大多数 Android / 通用工程）：排除集在 workspace-init 前已完全确定，
    //   并发执行「按需插件元数据采集」与「本地源码扫描」，用一次扫描窗口同时掩盖两边耗时；
    // - 含 Pods 输入时：动态排除集取决于 workspace-init 返回的 `podsCache.hit`，因此先完成插件采集
    //   与 workspace-init，拿到动态 `exclude` 后再执行本地扫描，避免把命中的 `Pods/` 扫入目标树。
    let (plugin_runtime, init_result, exclude, dir_prune, mut pre_scanned_local) =
        if pods_input.is_none() {
            let (static_exclude, static_prune) =
                build_sync_exclude_pair(project, None, false).map_err(SyncFailure::Infra)?;
            let (plugin_res, scan_res) = tokio::join!(
                crate::plugins::collect_enabled_plugins_for_context(
                    root,
                    project,
                    plugin_ctx.task_name,
                    plugin_ctx.variant_name,
                    plugin_ctx.variant_plugins,
                ),
                scan_local_async(
                    root,
                    static_exclude.clone(),
                    static_prune.clone(),
                    stat_cache_path.clone(),
                    project.sync.max_materialized_bytes,
                )
            );
            let plugin_runtime = plugin_res.map_err(SyncFailure::Infra)?;
            let (scanned_local, scanned_ms) = scan_res.map_err(SyncFailure::Infra)?;
            let init_started = std::time::Instant::now();
            let init_result = match retry_transient_workspace(
                "workspace-init",
                ReserveBackoff::default(),
                || {
                    let init = init.clone();
                    let project_name = project.name.clone();
                    let plugin_rt = plugin_runtime.clone();
                    async move {
                        runner
                            .workspace_init_full(&project_name, init, None, plugin_rt)
                            .await
                    }
                },
            )
            .await
            {
                Ok(Ok(result)) => result,
                Ok(Err(rejected)) => {
                    return Err(SyncFailureWithReport {
                        failure: SyncFailure::Rejected(rejected),
                        materialization: scanned_local.materialization,
                    });
                }
                Err(err) => {
                    return Err(SyncFailureWithReport {
                        failure: SyncFailure::Infra(err),
                        materialization: scanned_local.materialization,
                    });
                }
            };
            breakdown.init_ms = init_started.elapsed().as_millis() as u64;
            (
                plugin_runtime,
                init_result,
                static_exclude,
                static_prune,
                Some((scanned_local, scanned_ms)),
            )
        } else {
            let plugin_runtime = crate::plugins::collect_enabled_plugins_for_context(
                root,
                project,
                plugin_ctx.task_name,
                plugin_ctx.variant_name,
                plugin_ctx.variant_plugins,
            )
            .await
            .map_err(SyncFailure::Infra)?;
            let init_started = std::time::Instant::now();
            let init_result = match retry_transient_workspace(
                "workspace-init",
                ReserveBackoff::default(),
                || {
                    let pods_cache = pods_input.as_ref().map(|input| input.request.clone());
                    let init = init.clone();
                    let project_name = project.name.clone();
                    let plugin_rt = plugin_runtime.clone();
                    async move {
                        runner
                            .workspace_init_full(&project_name, init, pods_cache, plugin_rt)
                            .await
                    }
                },
            )
            .await
            .map_err(SyncFailure::Infra)?
            {
                Ok(result) => result,
                Err(rejected) => {
                    return Err(SyncFailureWithReport::from(SyncFailure::Rejected(rejected)));
                }
            };
            breakdown.init_ms = init_started.elapsed().as_millis() as u64;
            let pods_cache_hit = init_result.pods_cache_hit == Some(true);
            let pods_path = pods_input.as_ref().map(|input| input.request.pods_path.as_str());
            let (exclude, dir_prune) =
                build_sync_exclude_pair(project, pods_path, pods_cache_hit)
                    .map_err(SyncFailure::Infra)?;
            (plugin_runtime, init_result, exclude, dir_prune, None)
        };

    if plugin_runtime.is_some() && init_result.plugin_shims_supported != Some(true) {
        eprintln!(
            "⚠ 目标 runner 不支持插件化命令虚拟化（pluginShimsSupported != true），远端构建将不会注入命令垫片。"
        );
    }

    let git_resolve_started = std::time::Instant::now();
    let git_status = resolve(root).await.map_err(SyncFailure::Infra)?;
    breakdown.git_resolve_ms = git_resolve_started.elapsed().as_millis() as u64;

    if should_use_cas_sync(project, &init_result, &git_status) {
        let (local, local_ms) = match pre_scanned_local.take() {
            Some(pair) => pair,
            None => scan_local_async(
                root,
                exclude.clone(),
                dir_prune.clone(),
                stat_cache_path.clone(),
                project.sync.max_materialized_bytes,
            )
            .await
            .map_err(SyncFailure::Infra)?,
        };
        breakdown.local_scan_ms = local_ms;
        // CAS Reconcile / UploadBlobs 发出任何字节前强审完整目标树（docs/design/48 §4.1）
        Box::pin(audit_sync_manifest(root, project, &local, false, plugin_ctx)).await?;
        return Box::pin(sync_via_cas(
            runner,
            root,
            project,
            &rules_hash,
            init_result.response.manifest_version,
            local,
            &exclude,
            &dir_prune,
            &stat_cache_path,
            meter,
            breakdown,
            cas_encoding,
            plugin_ctx,
        ))
        .await;
    }

    match &git_status {
        GitStatus::Shallow => {
            eprintln!(
                "⚠ 本地是 shallow clone（`--depth` 克隆），git 基线同步已禁用，本次走全量同步。"
            );
            eprintln!(
                "  后果：runner 上的 workspace 不会有 .git，依赖 git 命令取版本号/分支名的构建脚本会失败。"
            );
            eprintln!("  解法：用完整 clone（去掉 --depth），或 `git fetch --unshallow`。");
        }
        GitStatus::Unavailable => {
            eprintln!(
                "⚠ 未找到可用的 git 仓库（没有 .git、或本机没有 git、或 rev-parse 失败），本次走全量同步。"
            );
            eprintln!("  后果同上：runner 上没有 .git，依赖 git 命令的构建脚本会失败。");
        }
        GitStatus::Available(_) => {}
    }
    let mut pre_scan_audited = false;
    if matches!(git_status, GitStatus::Available(_)) {
        // docs/design/48 §4.1.2：启用插件时必须在 `sync_via_git` 推送任何 git 对象前完成扫描与
        // `sync.audit`（含 git HEAD 跟踪文件集合），杜绝已 commit 或未排除的敏感文件经 bundle 泄漏。
        if project.plugins.values().any(|p| p.enabled) {
            if pre_scanned_local.is_none() {
                let pair = scan_local_async(
                    root,
                    exclude.clone(),
                    dir_prune.clone(),
                    stat_cache_path.clone(),
                    project.sync.max_materialized_bytes,
                )
                .await
                .map_err(SyncFailure::Infra)?;
                pre_scanned_local = Some(pair);
            }
            if let Some((local_ref, _)) = pre_scanned_local.as_ref() {
                audit_sync_manifest(root, project, local_ref, true, plugin_ctx).await?;
                pre_scan_audited = true;
            }
        }
        let git_sync_started = std::time::Instant::now();
        let outcome = sync_via_git(runner, &project.name, &rules_hash, root, meter.clone())
            .await
            .map_err(SyncFailure::Infra)?;
        breakdown.git_sync_ms = git_sync_started.elapsed().as_millis() as u64;
        match outcome {
            crate::gitlocal::GitSyncOutcome::Aligned { manifest_version } => {
                // git-base 对齐完成后，并发执行本地扫描（含单机 Stat-Cache 与安全子树剪枝）
                // 和 runner manifest 拉取，用一个 RTT 窗口掩盖两边的磁盘 stat 开销。
                let manifest_started = std::time::Instant::now();
                let had_pre_scan = pre_scanned_local.is_some();
                let (local_res, remote_res) = match pre_scanned_local.take() {
                    Some(pair) => (
                        Ok(pair),
                        runner.manifest(&project.name, &rules_hash).await,
                    ),
                    None => tokio::join!(
                        scan_local_async(
                            root,
                            exclude.clone(),
                            dir_prune.clone(),
                            stat_cache_path.clone(),
                            project.sync.max_materialized_bytes,
                        ),
                        runner.manifest(&project.name, &rules_hash)
                    ),
                };
                let remote_ms = manifest_started.elapsed().as_millis() as u64;
                let (local, local_ms) = local_res.map_err(SyncFailure::Infra)?;
                let materialization = local.materialization.clone();
                breakdown.local_scan_ms = local_ms;
                breakdown.remote_manifest_ms = remote_ms;
                if !(had_pre_scan && pre_scan_audited) {
                    audit_sync_manifest(root, project, &local, false, plugin_ctx).await?;
                }
                let remote = match remote_res.map_err(SyncFailure::Infra) {
                    Ok(Ok(remote)) => remote,
                    Ok(Err(rejected)) => {
                        return Err(SyncFailureWithReport { failure: SyncFailure::Rejected(rejected), materialization });
                    }
                    Err(err) => {
                        return Err(SyncFailureWithReport { failure: err, materialization });
                    }
                };
                let diff_started = std::time::Instant::now();
                let diff = diff_manifest(&local, &remote);
                breakdown.diff_ms = diff_started.elapsed().as_millis() as u64;
                let ctx = ChangesetPushCtx {
                    runner,
                    project,
                    rules_hash: &rules_hash,
                    meter: meter.clone(),
                    root,
                    local: &local,
                    exclude: &exclude,
                    dir_prune: dir_prune.as_deref(),
                    stat_cache_path: stat_cache_path.as_deref(),
                    max_materialized_bytes: project.sync.max_materialized_bytes,
                    remote: &remote,
                    breakdown,
                    plugin_ctx,
                };
                return push_changeset_or_none(ctx, diff, manifest_version)
                    .await
                    .map_err(|failure| SyncFailureWithReport { failure, materialization });
            }
            crate::gitlocal::GitSyncOutcome::FallBackToFullTar { reason } => {
                eprintln!("⚠ git 基线同步不可用，降级为全量同步：{reason}");
                eprintln!(
                    "  注意：全量同步的 workspace 里没有 .git，依赖 git 命令的构建脚本（如取版本号）会失败。"
                );
            }
            crate::gitlocal::GitSyncOutcome::NotApplicable { reason } => {
                eprintln!("⚠ git 加速不适用：{reason}");
                eprintln!("  继续走正常增量同步（manifest reconciliation）。");
            }
        }
    }

    let manifest_started = std::time::Instant::now();
    let had_pre_scan = pre_scanned_local.is_some();
    let (local_res, remote_res) = match pre_scanned_local.take() {
        Some(pair) => (
            Ok(pair),
            runner.manifest(&project.name, &rules_hash).await,
        ),
        None => tokio::join!(
            scan_local_async(
                root,
                exclude.clone(),
                dir_prune.clone(),
                stat_cache_path.clone(),
                project.sync.max_materialized_bytes,
            ),
            runner.manifest(&project.name, &rules_hash)
        ),
    };
    let remote_ms = manifest_started.elapsed().as_millis() as u64;
    let (local, local_ms) = local_res.map_err(SyncFailure::Infra)?;
    let materialization = local.materialization.clone();
    breakdown.local_scan_ms = local_ms;
    breakdown.remote_manifest_ms = remote_ms;
    if !(had_pre_scan && pre_scan_audited) {
        audit_sync_manifest(root, project, &local, false, plugin_ctx).await?;
    }
    let remote = match remote_res.map_err(SyncFailure::Infra) {
        Ok(Ok(remote)) => remote,
        Ok(Err(rejected)) => {
            return Err(SyncFailureWithReport { failure: SyncFailure::Rejected(rejected), materialization });
        }
        Err(err) => {
            return Err(SyncFailureWithReport { failure: err, materialization });
        }
    };
    let diff_started = std::time::Instant::now();
    let diff = diff_manifest(&local, &remote);
    let requires_full = requires_full_staging(&local, &remote);
    breakdown.diff_ms = diff_started.elapsed().as_millis() as u64;
    if diff.is_empty() && !requires_full {
        return Ok(SyncStats {
            manifest_version: remote.manifest_version,
            mode: PostReadyRequestSyncStatsMode::None,
            bytes: 0,
            files: 0,
            materialization,
            breakdown,
        });
    }
    if should_use_full(&diff, &local, &remote, full_sync_threshold) || requires_full {
        if runner.kind() == crate::network::transport::TransportKind::Iroh
            && let Some(meter) = &meter
        {
            meter.set_preparation_expected(estimate_manifest_bytes(&local) >= crate::sync::progress::MIN_PROGRESS_BYTES);
        }
        let build_started = std::time::Instant::now();
        let (full, local, replanned) = build_full_tar_with_replan_options(
            root,
            &exclude,
            dir_prune.as_deref(),
            stat_cache_path.as_deref(),
            project.sync.max_materialized_bytes,
            &local,
        )
        .map_err(|err| SyncFailureWithReport { failure: SyncFailure::Infra(err), materialization: materialization.clone() })?;
        if replanned {
            audit_sync_manifest(root, project, &local, false, plugin_ctx).await?;
        }
        breakdown.changeset_build_ms = build_started.elapsed().as_millis() as u64;
        let bytes = full.len;
        if runner.kind() == crate::network::transport::TransportKind::Iroh
            && let Some(meter) = &meter
        {
            meter.set_preparation_expected(full.len >= crate::sync::progress::MIN_PROGRESS_BYTES);
        }
        let upload_started = std::time::Instant::now();
        let response = match retry_transient_workspace("full", ReserveBackoff::default(), || {
            if let Some(meter) = &meter {
                meter.reset_sent();
            }
            let body = BodySource::file(full.spool.path().to_path_buf(), full.len);
            let body = if runner.kind() == crate::network::transport::TransportKind::Iroh {
                body.with_optional_meter(meter.clone())
            } else {
                body
            };
            runner.full(&project.name, &rules_hash, body, ContentEncoding::Identity)
        })
        .await
        .map_err(|err| SyncFailureWithReport { failure: SyncFailure::Infra(err), materialization: local.materialization.clone() })?
        {
            Ok(response) => response,
            Err(rejected) => {
                return Err(SyncFailureWithReport {
                    failure: SyncFailure::Rejected(rejected),
                    materialization: local.materialization.clone(),
                });
            }
        };
        breakdown.upload_ms = upload_started.elapsed().as_millis() as u64;
        return Ok(SyncStats {
            manifest_version: response.manifest_version,
            mode: PostReadyRequestSyncStatsMode::Full,
            bytes,
            files: full.entry_count,
            materialization: local.materialization,
            breakdown,
        });
    }
    let ctx = ChangesetPushCtx {
        runner,
        project,
        rules_hash: &rules_hash,
        meter: meter.clone(),
        root,
        local: &local,
        exclude: &exclude,
        dir_prune: dir_prune.as_deref(),
        stat_cache_path: stat_cache_path.as_deref(),
        max_materialized_bytes: project.sync.max_materialized_bytes,
        remote: &remote,
        breakdown,
        plugin_ctx,
    };
    push_changeset_or_none(ctx, diff, remote.manifest_version)
        .await
        .map_err(|failure| SyncFailureWithReport { failure, materialization })
}

/// 同步引擎的公共入口——Android v1（submit 后调用）与 native v2（submit 前调用）共用。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn sync_to_runner(
    runner: &dyn RunnerTransport,
    root: &Path,
    project: &ProjectConfig,
    full_sync_threshold: f64,
    meter: Option<Arc<ByteMeter>>,
) -> std::result::Result<SyncStats, SyncFailureWithReport> {
    Box::pin(sync_inline(
        runner,
        root,
        project,
        full_sync_threshold,
        meter,
        SyncPluginContext::default(),
    ))
    .await
}

/// 带任务/变体上下文的同步入口（供 `cli/run.rs` 透传给 FPP v2 `sync.plan` / `shim.collect` / `sync.audit`）。
pub(crate) async fn sync_to_runner_with_context(
    runner: &dyn RunnerTransport,
    root: &Path,
    project: &ProjectConfig,
    full_sync_threshold: f64,
    meter: Option<Arc<ByteMeter>>,
    plugin_ctx: SyncPluginContext<'_>,
) -> std::result::Result<SyncStats, SyncFailureWithReport> {
    Box::pin(sync_inline(
        runner,
        root,
        project,
        full_sync_threshold,
        meter,
        plugin_ctx,
    ))
    .await
}

/// 两条同步分支最终都只是“按既有 diff 推 changeset”；固定上下文收进这个结构，避免调用
/// 参数表膨胀，同时不混入 `diff`/`base_version`（它们才是各分支真正不同的输入）。
struct ChangesetPushCtx<'a> {
    runner: &'a dyn RunnerTransport,
    project: &'a ProjectConfig,
    rules_hash: &'a str,
    meter: Option<Arc<ByteMeter>>,
    root: &'a Path,
    local: &'a LocalManifest,
    exclude: &'a globset::GlobSet,
    dir_prune: Option<&'a globset::GlobSet>,
    stat_cache_path: Option<&'a Path>,
    max_materialized_bytes: u64,
    remote: &'a ManifestResponse,
    breakdown: SyncStageBreakdown,
    plugin_ctx: SyncPluginContext<'a>,
}

async fn push_changeset_or_none(
    ctx: ChangesetPushCtx<'_>,
    diff: ManifestDiff,
    base_version: u64,
) -> std::result::Result<SyncStats, SyncFailure> {
    let ChangesetPushCtx {
        runner,
        project,
        rules_hash,
        meter,
        root,
        local,
        exclude,
        dir_prune,
        stat_cache_path,
        max_materialized_bytes,
        remote,
        mut breakdown,
        plugin_ctx,
    } = ctx;
    let mut active_diff = diff;
    let mut refreshed: Option<LocalManifest> = None;
    let build_started = std::time::Instant::now();
    let build = loop {
        let active_local = refreshed.as_ref().unwrap_or(local);
        if runner.kind() == crate::network::transport::TransportKind::Iroh
            && let Some(meter) = &meter
        {
            meter.set_preparation_expected(!active_diff.is_empty() && estimate_diff_bytes(active_local, &active_diff) >= crate::sync::progress::MIN_PROGRESS_BYTES);
        }
        if active_diff.is_empty() {
            return Ok(SyncStats {
                manifest_version: base_version,
                mode: PostReadyRequestSyncStatsMode::None,
                bytes: 0,
                files: 0,
                materialization: active_local.materialization.clone(),
                breakdown,
            });
        }
        match build_compact_changeset(root, active_local, &active_diff, base_version) {
            Ok(build) => break build,
            Err(err) if is_source_changed(&err) && refreshed.is_none() => {
                let next = build_local_with_options(
                    root,
                    exclude,
                    max_materialized_bytes,
                    dir_prune,
                    stat_cache_path,
                )
                .map_err(SyncFailure::Infra)?;
                // 重扫产生的新清单必须重新通过 `sync.audit` 才允许打包上传
                audit_sync_manifest(root, project, &next, false, plugin_ctx)
                    .await
                    .map_err(|w| w.failure)?;
                // 成套刷新：新 L 对同一个 R 重新做完整 L∪R 对账，禁止把新 L 与旧
                // changed 集合混用（design/43 §4.3）。
                active_diff = diff_manifest(&next, remote);
                refreshed = Some(next);
            }
            Err(err) => return Err(SyncFailure::Infra(err)),
        }
    };
    breakdown.changeset_build_ms = build_started.elapsed().as_millis() as u64;
    let active_local = refreshed.as_ref().unwrap_or(local);
    let files = active_diff.total_changed() as u64;
    let bytes = build.tar_len();
    if runner.kind() == crate::network::transport::TransportKind::Iroh
        && let Some(meter) = &meter
    {
        meter.set_preparation_expected(estimate_diff_bytes(active_local, &active_diff) >= crate::sync::progress::MIN_PROGRESS_BYTES);
    }
    let upload_started = std::time::Instant::now();
    let response = match retry_transient_workspace("changeset", ReserveBackoff::default(), || {
        if let Some(meter) = &meter {
            meter.reset_sent();
        }
        // 小 changeset 走内存 BodySource::Bytes 零落盘；大 changeset 沿用 SyncSpool 仅重开文件。
        let body = match (&build.payload, runner.kind()) {
            (ChangesetInlinePayload::Memory { tar_bytes, .. }, crate::network::transport::TransportKind::Http) => {
                BodySource::Bytes(tar_bytes.clone())
            }
            (ChangesetInlinePayload::Memory { body_bytes, .. }, crate::network::transport::TransportKind::Iroh) => {
                BodySource::Bytes(body_bytes.clone())
            }
            (ChangesetInlinePayload::Spool(spool_build), crate::network::transport::TransportKind::Http) => {
                BodySource::file(spool_build.tar_spool.path().to_path_buf(), spool_build.tar_len)
            }
            (ChangesetInlinePayload::Spool(spool_build), crate::network::transport::TransportKind::Iroh) => {
                BodySource::file(spool_build.body_spool.path().to_path_buf(), spool_build.body_len)
                    .with_optional_meter(meter.clone())
            }
        };
        runner.changeset(&project.name, rules_hash, build.meta.clone(), body)
    })
    .await
    .map_err(SyncFailure::Infra)?
    {
        Ok(response) => response,
        Err(rejected) => return Err(SyncFailure::Rejected(rejected)),
    };
    breakdown.upload_ms = upload_started.elapsed().as_millis() as u64;
    // 阶段 2B：把这次的 A/M/D 摘要写进本机历史目录（界面「同步文件」面板的数据源）。
    // 🔴 位置在**推送成功之后**：这份清单声明的是"这次真的传了什么"，推送失败时写它等于
    // 报告一批没有落地的改动（§㉞：说了但说错了比不说糟）。写失败不影响同步本身。
    crate::ide::file_sink::write_sync_files(&crate::sync::manifest::summarize(&active_diff, active_local, remote));
    Ok(SyncStats {
        manifest_version: response.manifest_version,
        mode: PostReadyRequestSyncStatsMode::Incremental,
        bytes,
        files,
        materialization: active_local.materialization.clone(),
        breakdown,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{HttpRunnerTransport, test_support::spawn};
    use crate::config::{ImageSource, ProjectConfig};
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::{get, post, put};
    use axum::{Json, Router};

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("forge-client-test-sync-orchestrate-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn project() -> ProjectConfig {
        ProjectConfig {
            min_forge_version: None,
            name: "demo".to_string(),
            manager_url: None,
            token: None,
            zero_config: false,
            images: std::collections::HashMap::<String, ImageSource>::new(),
            sync: Default::default(),
            cache: Vec::new(),
            run: Default::default(),
            relay: Default::default(),
            tags: Vec::new(),
            tasks: std::collections::HashMap::new(),
            hooks: Vec::new(),
            plugins: Default::default(),
            sync_engine: None,
        }
    }

    /// 命中由 runner 返回后，client 侧必须把同一 Pods 路径动态排除在 full tar 外；否则
    /// 协商虽然显示 hit，仍会再次传输整个 Pods 目录，缓存没有节省任何带宽。
    #[tokio::test]
    async fn sync_hit_dynamically_excludes_pods_from_the_transmitted_full_tar() {
        let captured_body: std::sync::Arc<std::sync::Mutex<Option<Vec<u8>>>> =
            std::sync::Arc::new(std::sync::Mutex::new(None));
        let captured_for_route = captured_body.clone();
        let router = Router::new()
            .route(
                "/v1/sync/{project}/workspace-init",
                put(|| async {
                    Json(serde_json::json!({
                        "syncRulesHash": "sha256:test",
                        "manifestVersion": 1,
                        "rebuilt": true,
                        "podsCache": {"hit": true}
                    }))
                }),
            )
            .route(
                "/v1/sync/{project}/manifest",
                get(|| async { Json(serde_json::json!({"manifestVersion": 1, "entries": []})) }),
            )
            .route(
                "/v1/sync/{project}/full",
                post(move |body: axum::body::Bytes| {
                    let captured = captured_for_route.clone();
                    async move {
                        *captured.lock().unwrap() = Some(body.to_vec());
                        Json(serde_json::json!({"manifestVersion": 2}))
                    }
                }),
            );
        let runner_url = spawn(router).await;
        let root = temp_dir("pods-dynamic-exclude");
        let ios = root.join("acme_iOS");
        std::fs::create_dir_all(ios.join("Pods")).unwrap();
        let lock = b"PODS:\n  - AFoo\nPODFILE CHECKSUM: checksum-1\n";
        std::fs::write(ios.join("Podfile.lock"), lock).unwrap();
        std::fs::write(ios.join("Pods/Manifest.lock"), lock).unwrap();
        std::fs::write(ios.join("Pods/AFoo.pod"), b"large pod content").unwrap();

        let project = project();
        let transport = HttpRunnerTransport::new(runner_url, "run_test", "project-token", None);
        let stats = sync_to_runner(&transport, &root, &project, 0.4, None)
            .await
            .expect("命中 Pods 缓存时同步应该成功");
        assert_eq!(stats.mode, PostReadyRequestSyncStatsMode::Full);
        assert_eq!(stats.files, 1, "命中后只应传 Podfile.lock，不应把 Pods 条目算进 tar");

        let body = captured_body
            .lock()
            .unwrap()
            .clone()
            .expect("full 端点应该收到一次同步 body");
        assert!(body.windows(b"acme_iOS/Podfile.lock".len()).any(|w| w == b"acme_iOS/Podfile.lock"));
        assert!(!body
            .windows(b"acme_iOS/Pods/AFoo.pod".len())
            .any(|w| w == b"acme_iOS/Pods/AFoo.pod"), "命中 cache 后 full tar 不得再次包含 Pods 文件");
        let _ = std::fs::remove_dir_all(root);
    }

    /// 🔴 **接线用例**（阶段 2B）：走 **changeset** 分支的同步，必须把这次的 A/M/D 摘要落到
    /// `~/.forge/history/pending/<runId>/sync-files.json`。
    ///
    /// 【为什么必须有这一条】`sync::manifest::summarize` 与 `file_sink::write_sync_files` 各自
    /// 都有单测，但**它们之间的那一行调用**（`push_changeset_or_none` 里）在此之前零覆盖——
    /// 把那一行删掉，全部测试照样绿（`docs/testing/09` §115 那个形状：验收粒度等于代码改动
    /// 粒度，缺陷长在接缝上；真机上撞过一次代价很大的实例）。这里从**同步入口**跑一次，断言
    /// 磁盘上真的出现了那份文件，且内容与本次 diff 一致。
    ///
    /// 两个刻意的构造：
    /// - `full_sync_threshold: 2.0` —— 占比恒 ≤ 2.0，`> 2.0` 恒 false，强制走 changeset
    ///   （daemon 侧既有用例同一手法），否则这条会把全量分支也顺带测了、看不出接线通没通。
    /// - 文件 sink 用 `test_support` 装一份**本线程私有**的（临时目录），于是"落到哪个目录"
    ///   可断言，且不碰真实 `~/.forge/`。
    #[tokio::test]
    async fn changeset_sync_writes_the_sync_files_summary_into_history() {
        let captured_changeset: std::sync::Arc<std::sync::Mutex<Option<usize>>> =
            std::sync::Arc::new(std::sync::Mutex::new(None));
        let router = Router::new()
            .route(
                "/v1/sync/{project}/workspace-init",
                put(|| async {
                    Json(serde_json::json!({"syncRulesHash": "sha256:test", "manifestVersion": 1, "rebuilt": true}))
                }),
            )
            // 远端清单：`a.txt` 有（与本地 mtime 不同 ⇒ M）、`gone.txt` 有而本地没有（⇒ D）。
            .route(
                "/v1/sync/{project}/manifest",
                get(|| async {
                    Json(serde_json::json!({
                        "manifestVersion": 1,
                        "entries": [
                            {"kind": "file", "path": "a.txt", "mode": 420, "mtimeMs": 1, "size": 1},
                            {"kind": "file", "path": "gone.txt", "mode": 420, "mtimeMs": 1, "size": 1}
                        ]
                    }))
                }),
            )
            // 🔴 handler **必须把请求体读掉**再回响应：body 是 changeset 的 tar，而我们
            // 立刻回 200 时 hyper 会关连接，客户端那边的 body 还在写 ⇒ `Broken pipe (os error 32)`
            // ——一个只在负载/背压下才现的 flake（本机 `--test-threads=32` 实测撞到过）。
            // 既有那条 full 路径的用例正是靠捕获 body 避开的（`|body: Bytes|`），这里照做，
            // 顺带断言"这次上传真的带了东西"。
            .route(
                "/v1/sync/{project}/changeset",
                post({
                    let captured = captured_changeset.clone();
                    move |body: axum::body::Bytes| {
                        let captured = captured.clone();
                        async move {
                            *captured.lock().unwrap() = Some(body.len());
                            Json(serde_json::json!({"manifestVersion": 2}))
                        }
                    }
                }),
            );
        let runner_url = spawn(router).await;

        let root = temp_dir("sync-files-summary");
        std::fs::write(root.join("a.txt"), b"changed-on-disk").unwrap();
        std::fs::write(root.join("b.txt"), b"brand-new").unwrap();

        let base = crate::ide::file_sink::test_support::temp_base("sync-files-summary");
        let _sink = crate::ide::file_sink::test_support::init_pending_in(&base, "sess_syncfiles");

        let project = project();
        let transport = HttpRunnerTransport::new(runner_url, "run_test", "project-token", None);
        let stats = sync_to_runner(&transport, &root, &project, 2.0, None)
            .await
            .expect("changeset 分支的同步应该成功");
        assert_eq!(stats.mode, PostReadyRequestSyncStatsMode::Incremental, "这条用例的前提是走 changeset");

        let path = base.join("pending").join("sess_syncfiles").join("sync-files.json");
        let raw = std::fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("接线断了：同步成功但没写下 {}（{err}）", path.display()));
        let summary: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(summary["added"], 1, "b.txt 远端没有 ⇒ A: {raw}");
        assert_eq!(summary["modified"], 1, "a.txt 远端有且内容/meta 不同 ⇒ M: {raw}");
        assert_eq!(summary["deleted"], 1, "gone.txt 本地没有 ⇒ D: {raw}");
        assert_eq!(summary["truncated"], false);
        let by_path = |p: &str| {
            summary["entries"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["path"] == p)
                .unwrap_or_else(|| panic!("清单里应有 {p}: {raw}"))
        };
        assert_eq!(by_path("b.txt")["op"], "A");
        assert_eq!(by_path("a.txt")["op"], "M");
        assert_eq!(by_path("gone.txt")["op"], "D");
        // 顺带：这次上传真的带了 tar 体（读空 body 也回 200 的实现能过上面所有断言，
        // 却会让这条用例对"上传路径是否真的发了东西"完全瞎）。
        assert!(
            captured_changeset.lock().unwrap().is_some_and(|len| len > 0),
            "changeset 请求必须带非空 tar 体"
        );

        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 反证：重规划判定必须依赖 `SourceChanged` 类型，而不是错误展示文案中的字面量；新出口
    /// 若忘记使用该类型仍需人工/测试发现，但改文案不会再静默破坏已有重规划路径。
    #[test]
    fn source_changed_detection_uses_error_type_not_display_text() {
        let typed = anyhow::Error::new(crate::sync::manifest::SourceChanged::new("展示文案可以变化"));
        assert!(is_source_changed(&typed), "SourceChanged 类型必须触发重规划");

        let marker_only = anyhow::anyhow!("SOURCE_CHANGED: 只有文案没有类型");
        assert!(!is_source_changed(&marker_only), "仅带旧 marker 文案的错误不应触发重规划");
    }

    /// 读取前发现 external target 已被删除时，类型化的 SourceChanged 必须让 full builder 进入
    /// 一次 fresh replan；fresh plan 随后仍因目标不存在失败，不能把第一次 IO 错误直接原样返回。
    #[test]
    #[cfg(unix)]
    fn deleted_external_target_triggers_full_replan_before_final_failure() {
        let root = temp_dir("deleted-external-target-replan");
        let external = temp_dir("deleted-external-target-replan-source");
        let source = external.join("source.bin");
        std::fs::write(&source, b"old").unwrap();
        std::os::unix::fs::symlink(&source, root.join("dep-link")).unwrap();
        let exclude = globset::GlobSetBuilder::new().build().unwrap();
        let local = crate::sync::manifest::build_local_with_materialization(&root, &exclude, 1024).unwrap();

        std::fs::remove_file(source).unwrap();
        let err = match super::build_full_tar_with_replan(&root, &exclude, 1024, &local) {
            Ok(_) => panic!("目标删除后不应成功构造旧计划"),
            Err(err) => err,
        };
        let failure = err
            .downcast_ref::<crate::sync::manifest::EffectiveSourcePlanError>()
            .expect("SourceChanged 后必须重新规划；目标仍不存在时最终错误应来自 fresh plan");
        assert_eq!(failure.report.external_links.len(), 1);
        assert_eq!(failure.report.external_links[0].outcome, "failed");

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&external);
    }

    /// 反证失败出口：本地外链已经完成计划，但 runner 随后的 manifest 请求返回 PATH_ESCAPE。
    /// 报告必须随 `SyncFailureWithReport` 保留下来；如果恢复成逐分支手工附带报告的旧实现，
    /// 这条会重新变成“只有 ErrorEvent、没有物化报告”的失败。
    #[tokio::test]
    async fn runner_rejection_after_materialization_preserves_the_plan_report() {
        let root = temp_dir("rejection-report");
        let external = temp_dir("rejection-report-source");
        std::fs::write(external.join("dep.bin"), b"dependency").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(external.join("dep.bin"), root.join("dep-link")).unwrap();

        let runner_router = Router::new()
            .route(
                "/v1/sync/{project}/workspace-init",
                put(|| async {
                    Json(serde_json::json!({
                        "syncRulesHash": "sha256:test",
                        "manifestVersion": 1,
                        "rebuilt": true
                    }))
                }),
            )
            .route(
                "/v1/sync/{project}/manifest",
                get(|| async {
                    (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        Json(serde_json::json!({"code": "PATH_ESCAPE", "error": "path escaped"})),
                    )
                        .into_response()
                }),
            );
        let runner_url = spawn(runner_router).await;
        let runner = HttpRunnerTransport::new(runner_url, "run_test", "token_test", None);
        let result = sync_to_runner(&runner, &root, &project(), 0.4, None).await;

        // 下面那段断言的是 unix 上的权限/符号链接语义，非 unix 上不成立。显式消费掉 `result`，
        // 免得留一条"未使用变量"警告——**不是**把断言删了：那段在 unix 上照跑。
        #[cfg(not(unix))]
        let _ = &result;
        #[cfg(unix)]
        match result {
            Err(SyncFailureWithReport {
                failure: SyncFailure::Rejected(rejected),
                materialization,
            }) => {
                assert_eq!(rejected.code.as_deref(), Some("PATH_ESCAPE"));
                assert_eq!(materialization.external_links.len(), 1);
                assert_eq!(materialization.external_links[0].logical_path, "dep-link");
                assert_eq!(materialization.logical_expanded_bytes, 10);
            }
            other => panic!("runner 拒绝后必须同时返回 rejection 与物化报告: {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&external);
    }

    /// 回归单测：`SOURCE_CHANGED` 触发重算后，`push_changeset_or_none` 在构建完成与上传之间
    /// 必须使用刷新后的 `active_local` 估算字节数设置 `preparation_expected`；若误用旧 `local`，
    /// 当文件从小于 `MIN_PROGRESS_BYTES` 增长到超过阈值时会把 `preparation_expected` 误覆写为 `false`。
    #[tokio::test]
    async fn source_changed_refresh_updates_preparation_expected_from_refreshed_manifest() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use crate::api::Rejected;
        use crate::network::transport::{
            BodySource, ContentEncoding, DownloadOutcome, LogSink, RangeFetch,
            RunnerTransport, TransportKind,
        };
        use forge_proto::generated::changeset_meta::ChangesetMeta;
        use forge_proto::generated::changeset_response::ChangesetResponse;
        use forge_proto::generated::git_base_request::GitBaseRequest;
        use forge_proto::generated::git_base_response::GitBaseResponse;
        use forge_proto::generated::git_bundle_apply_response::GitBundleApplyResponse;
        use forge_proto::generated::git_refs_response::GitRefsResponse;
        use forge_proto::generated::manifest_version_response::ManifestVersionResponse;
        use forge_proto::generated::reserve_request::ReserveRequest;
        use forge_proto::generated::reserve_response::ReserveResponse;
        use forge_proto::generated::workspace_init_request::WorkspaceInitRequest;
        use forge_proto::generated::workspace_init_response::WorkspaceInitResponse;

        struct FakeIrohChangesetRunner {
            meter: Arc<ByteMeter>,
            observed_preparation_expected: Arc<AtomicBool>,
        }

        #[async_trait::async_trait]
        impl RunnerTransport for FakeIrohChangesetRunner {
            fn runner_id(&self) -> &str {
                "run_fake_iroh"
            }
            fn kind(&self) -> TransportKind {
                TransportKind::Iroh
            }
            async fn workspace_init(
                &self,
                _project: &str,
                _req: WorkspaceInitRequest,
            ) -> anyhow::Result<Result<WorkspaceInitResponse, Rejected>> {
                unimplemented!()
            }
            async fn manifest_version(
                &self,
                _project: &str,
                _rules_hash: &str,
            ) -> anyhow::Result<Result<ManifestVersionResponse, Rejected>> {
                unimplemented!()
            }
            async fn manifest(
                &self,
                _project: &str,
                _rules_hash: &str,
            ) -> anyhow::Result<Result<ManifestResponse, Rejected>> {
                unimplemented!()
            }
            async fn changeset(
                &self,
                _project: &str,
                _rules_hash: &str,
                _meta: ChangesetMeta,
                _tar: BodySource,
            ) -> anyhow::Result<Result<ChangesetResponse, Rejected>> {
                self.observed_preparation_expected
                    .store(self.meter.preparation_expected(), Ordering::SeqCst);
                Ok(Ok(ChangesetResponse { manifest_version: 2 }))
            }
            async fn full(
                &self,
                _project: &str,
                _rules_hash: &str,
                _body: BodySource,
                _encoding: ContentEncoding,
            ) -> anyhow::Result<Result<ChangesetResponse, Rejected>> {
                unimplemented!()
            }
            async fn reserve(
                &self,
                _project: &str,
                _req: ReserveRequest,
            ) -> anyhow::Result<Result<ReserveResponse, Rejected>> {
                unimplemented!()
            }
            async fn git_refs(
                &self,
                _project: &str,
            ) -> anyhow::Result<Result<GitRefsResponse, Rejected>> {
                unimplemented!()
            }
            async fn git_bundle(
                &self,
                _project: &str,
                _rules_hash: &str,
                _body: BodySource,
            ) -> anyhow::Result<Result<GitBundleApplyResponse, Rejected>> {
                unimplemented!()
            }
            async fn git_base(
                &self,
                _project: &str,
                _rules_hash: &str,
                _req: GitBaseRequest,
            ) -> anyhow::Result<Result<GitBaseResponse, Rejected>> {
                unimplemented!()
            }
            async fn stream_logs(
                &self,
                _job_id: &str,
                _last_seq: u64,
                _sink: &mut dyn LogSink,
            ) -> anyhow::Result<()> {
                unimplemented!()
            }
            async fn download_artifact(
                &self,
                _job_id: &str,
                _index: u64,
                _received: Option<&std::sync::atomic::AtomicU64>,
                _dest: &Path,
                _expected_sha256: &str,
            ) -> anyhow::Result<Result<DownloadOutcome, Rejected>> {
                unimplemented!()
            }
            async fn fetch_artifact_range(
                &self,
                _job_id: &str,
                _index: u64,
                _start: u64,
                _end: u64,
            ) -> anyhow::Result<Result<RangeFetch, Rejected>> {
                unimplemented!()
            }
        }

        let root = temp_dir("source-changed-prep-expected");
        let file = root.join("growing.bin");
        // 初始 manifest：文件仅 10 B（远小于 MIN_PROGRESS_BYTES）。
        std::fs::write(&file, b"small-init").unwrap();
        let exclude = globset::GlobSetBuilder::new().build().unwrap();
        let initial_local =
            crate::sync::manifest::build_local_with_materialization(&root, &exclude, 4 * 1024 * 1024)
                .unwrap();
        let remote = ManifestResponse { manifest_version: 1, entries: Vec::new() };
        let initial_diff = diff_manifest(&initial_local, &remote);

        // 在进入 changeset 构建前修改磁盘文件至超过 MIN_PROGRESS_BYTES，确定性触发 SourceChanged 重算。
        let large_size = (crate::sync::progress::MIN_PROGRESS_BYTES + 4096) as usize;
        std::fs::write(&file, vec![b'X'; large_size]).unwrap();

        let meter = ByteMeter::new();
        let observed = Arc::new(AtomicBool::new(false));
        let runner = FakeIrohChangesetRunner {
            meter: meter.clone(),
            observed_preparation_expected: observed.clone(),
        };

        let stats = push_changeset_or_none(
            ChangesetPushCtx {
                runner: &runner,
                project: &project(),
                rules_hash: "sha256:test",
                meter: Some(meter.clone()),
                root: &root,
                local: &initial_local,
                exclude: &exclude,
                dir_prune: None,
                stat_cache_path: None,
                max_materialized_bytes: 4 * 1024 * 1024,
                remote: &remote,
                breakdown: SyncStageBreakdown::default(),
                plugin_ctx: SyncPluginContext::default(),
            },
            initial_diff,
            1,
        )
        .await
        .expect("SOURCE_CHANGED 重算后应成功推送 changeset");

        assert_eq!(stats.files, 1);
        assert!(
            observed.load(Ordering::SeqCst),
            "SOURCE_CHANGED 刷新后文件已超过 MIN_PROGRESS_BYTES，preparation_expected 必须依据 active_local 为 true"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn cas_single_track_reconcile_upload_reconcile_skips_git_and_applies_blobs() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use forge_proto::cas_sync::{CasChangesetOp, ChangesetMetaWire};

        type RecordedCasOps = Vec<(ChangesetMetaWire, Vec<u8>)>;
        let git_refs_calls = Arc::new(AtomicUsize::new(0));
        let changeset_ops: Arc<std::sync::Mutex<RecordedCasOps>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));

        let git_refs_for_route = git_refs_calls.clone();
        let ops_for_route = changeset_ops.clone();

        let router = Router::new()
            .route(
                "/v1/sync/{project}/workspace-init",
                put(|| async {
                    Json(serde_json::json!({
                        "syncRulesHash": "sha256:test",
                        "manifestVersion": 1,
                        "rebuilt": false,
                        "casSyncSupported": true,
                        "pluginShimsSupported": true
                    }))
                }),
            )
            .route(
                "/v1/sync/{project}/git/refs",
                get(move || {
                    let counter = git_refs_for_route.clone();
                    async move {
                        counter.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"refs": {}}))
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/changeset",
                post(move |mut multipart: axum::extract::Multipart| {
                    let ops = ops_for_route.clone();
                    async move {
                        let mut meta_wire: Option<ChangesetMetaWire> = None;
                        let mut files_bytes: Vec<u8> = Vec::new();
                        while let Some(field) = multipart.next_field().await.unwrap() {
                            match field.name() {
                                Some("meta") => {
                                    let raw = field.bytes().await.unwrap();
                                    meta_wire = Some(serde_json::from_slice(&raw).unwrap());
                                }
                                Some("files") => {
                                    files_bytes = field.bytes().await.unwrap().to_vec();
                                }
                                _ => {}
                            }
                        }
                        let meta = meta_wire.expect("multipart 必须携带 meta");
                        let call_idx = {
                            let mut guard = ops.lock().unwrap();
                            guard.push((meta.clone(), files_bytes));
                            guard.len()
                        };
                        match (&meta.cas_op, call_idx) {
                            (Some(CasChangesetOp::Reconcile), 1) => {
                                // 第一轮对账：挑选首个文件的 sha256 作为缺失对象请求客户端补传。
                                let missing_sha = meta
                                    .base
                                    .upserts
                                    .iter()
                                    .find_map(|item| match item {
                                        forge_proto::generated::changeset_meta::ChangesetMetaUpsertsItem::File { sha256, .. } => {
                                            Some(sha256.to_string())
                                        }
                                        _ => None,
                                    })
                                    .expect("目标树至少应有 1 个文件");
                                Json(serde_json::json!({
                                    "manifestVersion": 1,
                                    "missingBlobs": [missing_sha]
                                }))
                            }
                            (Some(CasChangesetOp::UploadBlobs { .. }), 2) => {
                                Json(serde_json::json!({
                                    "manifestVersion": 1,
                                    "missingBlobs": []
                                }))
                            }
                            (Some(CasChangesetOp::Reconcile), 3) => {
                                Json(serde_json::json!({
                                    "manifestVersion": 2,
                                    "missingBlobs": [],
                                    "appliedFiles": 2
                                }))
                            }
                            other => panic!("非预期的 CAS 请求序列: {other:?}"),
                        }
                    }
                }),
            );

        let runner_url = spawn(router).await;
        let root = temp_dir("cas-single-track");
        std::fs::write(root.join("main.kt"), b"fun main() = println(\"cas\")\n").unwrap();
        std::fs::write(root.join("build.gradle"), b"plugins { id 'kotlin' }\n").unwrap();

        let transport = HttpRunnerTransport::new(runner_url, "run_cas", "project-token", None);
        let stats = sync_to_runner(&transport, &root, &project(), 0.4, None)
            .await
            .expect("单轨 CAS 同步闭环应成功");

        assert_eq!(
            git_refs_calls.load(Ordering::SeqCst),
            0,
            "casSyncSupported=true 时必须彻底跳过 gitlocal 协商，不得请求 git-refs"
        );
        assert_eq!(stats.manifest_version, 2);
        assert_eq!(stats.mode, PostReadyRequestSyncStatsMode::Incremental);
        assert_eq!(stats.files, 2);
        assert!(stats.bytes > 0, "补传了缺失 CAS 对象时上传字节数必须 > 0");

        let recorded = changeset_ops.lock().unwrap();
        assert_eq!(recorded.len(), 3, "应精确执行 Reconcile -> UploadBlobs -> Reconcile 三步");
        assert!(recorded[0].1.is_empty(), "HTTP Reconcile 的 files part 必须为 0 字节");
        assert!(!recorded[1].1.is_empty(), "UploadBlobs 的 files part 必须携带压缩流");
        let decoded = zstd::stream::decode_all(std::io::Cursor::new(&recorded[1].1))
            .expect("UploadBlobs payload 必须是合法 zstd 流");
        let mut archive = tar::Archive::new(std::io::Cursor::new(decoded));
        assert_eq!(archive.entries().unwrap().count(), 1, "tar 应包含 1 个缺失 CAS 对象");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn cas_reconcile_distinguishes_zero_change_none_from_100_percent_cas_hit_incremental() {
        use std::sync::atomic::{AtomicU64, Ordering};

        let applied_to_return = Arc::new(AtomicU64::new(0));
        let applied_for_route = applied_to_return.clone();
        let router = Router::new()
            .route(
                "/v1/sync/{project}/workspace-init",
                put(|| async {
                    Json(serde_json::json!({
                        "syncRulesHash": "sha256:test",
                        "manifestVersion": 5,
                        "rebuilt": false,
                        "casSyncSupported": true,
                        "pluginShimsSupported": true
                    }))
                }),
            )
            .route(
                "/v1/sync/{project}/changeset",
                post(move |mut multipart: axum::extract::Multipart| {
                    let applied = applied_for_route.clone();
                    async move {
                        while let Some(field) = multipart.next_field().await.unwrap() {
                            let _ = field.bytes().await.unwrap();
                        }
                        let count = applied.load(Ordering::SeqCst);
                        let next_ver = if count == 0 { 5 } else { 6 };
                        Json(serde_json::json!({
                            "manifestVersion": next_ver,
                            "missingBlobs": [],
                            "appliedFiles": count
                        }))
                    }
                }),
            );

        let runner_url = spawn(router).await;
        let root = temp_dir("cas-zero-vs-hit");
        std::fs::write(root.join("a.rs"), b"pub fn a() {}\n").unwrap();
        let transport = HttpRunnerTransport::new(runner_url, "run_cas", "project-token", None);

        // 1. 真正零变更（appliedFiles = 0, bytes = 0）=> Mode::None
        applied_to_return.store(0, Ordering::SeqCst);
        let zero_stats = sync_to_runner(&transport, &root, &project(), 0.4, None)
            .await
            .expect("零变更 CAS 对账应成功");
        assert_eq!(zero_stats.mode, PostReadyRequestSyncStatsMode::None);
        assert_eq!(zero_stats.files, 0);
        assert_eq!(zero_stats.bytes, 0);
        assert_eq!(zero_stats.manifest_version, 5);

        // 2. 100% 命中远端 CAS 池（0 字节上传，但 Runner 物化/删除了 3 个文件）=> Mode::Incremental
        applied_to_return.store(3, Ordering::SeqCst);
        let hit_stats = sync_to_runner(&transport, &root, &project(), 0.4, None)
            .await
            .expect("100% CAS 命中对账应成功");
        assert_eq!(hit_stats.mode, PostReadyRequestSyncStatsMode::Incremental);
        assert_eq!(hit_stats.files, 3);
        assert_eq!(hit_stats.bytes, 0);
        assert_eq!(hit_stats.manifest_version, 6);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn cas_pods_cache_hit_scans_after_dynamic_exclude_and_omits_pods_from_reconcile() {
        use forge_proto::cas_sync::ChangesetMetaWire;

        let captured_meta: Arc<std::sync::Mutex<Option<ChangesetMetaWire>>> =
            Arc::new(std::sync::Mutex::new(None));
        let captured_for_route = captured_meta.clone();

        let router = Router::new()
            .route(
                "/v1/sync/{project}/workspace-init",
                put(|| async {
                    Json(serde_json::json!({
                        "syncRulesHash": "sha256:test",
                        "manifestVersion": 1,
                        "rebuilt": false,
                        "podsCache": {"hit": true},
                        "casSyncSupported": true,
                        "pluginShimsSupported": true
                    }))
                }),
            )
            .route(
                "/v1/sync/{project}/changeset",
                post(move |mut multipart: axum::extract::Multipart| {
                    let captured = captured_for_route.clone();
                    async move {
                        while let Some(field) = multipart.next_field().await.unwrap() {
                            if field.name() == Some("meta") {
                                let raw = field.bytes().await.unwrap();
                                *captured.lock().unwrap() =
                                    Some(serde_json::from_slice(&raw).unwrap());
                            } else {
                                let _ = field.bytes().await.unwrap();
                            }
                        }
                        Json(serde_json::json!({
                            "manifestVersion": 2,
                            "missingBlobs": [],
                            "appliedFiles": 1
                        }))
                    }
                }),
            );

        let runner_url = spawn(router).await;
        let root = temp_dir("cas-pods-dynamic-exclude");
        let ios = root.join("acme_iOS");
        std::fs::create_dir_all(ios.join("Pods")).unwrap();
        let lock = b"PODS:\n  - AFoo\nPODFILE CHECKSUM: checksum-cas\n";
        std::fs::write(ios.join("Podfile.lock"), lock).unwrap();
        std::fs::write(ios.join("Pods/Manifest.lock"), lock).unwrap();
        std::fs::write(ios.join("Pods/AFoo.pod"), b"large pod payload").unwrap();

        let transport = HttpRunnerTransport::new(runner_url, "run_cas", "project-token", None);
        let stats = sync_to_runner(&transport, &root, &project(), 0.4, None)
            .await
            .expect("CAS + Pods 缓存命中应成功");
        assert_eq!(stats.files, 1);

        let meta = captured_meta
            .lock()
            .unwrap()
            .clone()
            .expect("CAS Reconcile 必须收到 meta");
        assert_eq!(
            meta.base.upserts.len(),
            1,
            "Pods 命中后必须在动态排除生效后才扫描，Reconcile 目标树只应包含 Podfile.lock"
        );
        match &meta.base.upserts[0] {
            forge_proto::generated::changeset_meta::ChangesetMetaUpsertsItem::File { path, .. } => {
                assert_eq!(path.as_str(), "acme_iOS/Podfile.lock");
            }
            other => panic!("预期 Podfile.lock 文件条目，实际: {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cas_plan_upload_batches_splits_strictly_at_64mib_and_allows_oversize_singleton() {
        let mut entries = std::collections::BTreeMap::new();
        let sha_a = "a".repeat(64);
        let sha_b = "b".repeat(64);
        let sha_c = "c".repeat(64);
        let sha_huge = "d".repeat(64);
        let mib = 1024 * 1024;

        entries.insert(
            "a.bin".to_string(),
            LocalEntry::File {
                mtime_ms: 1,
                size: 40 * mib,
                mode: 0o644,
                content_hash: Some(sha_a.clone()),
            },
        );
        entries.insert(
            "b.bin".to_string(),
            LocalEntry::File {
                mtime_ms: 1,
                size: 30 * mib,
                mode: 0o644,
                content_hash: Some(sha_b.clone()),
            },
        );
        entries.insert(
            "c.bin".to_string(),
            LocalEntry::File {
                mtime_ms: 1,
                size: 20 * mib,
                mode: 0o644,
                content_hash: Some(sha_c.clone()),
            },
        );
        entries.insert(
            "huge.bin".to_string(),
            LocalEntry::File {
                mtime_ms: 1,
                size: 90 * mib,
                mode: 0o644,
                content_hash: Some(sha_huge.clone()),
            },
        );
        let local = LocalManifest {
            entries,
            directories: Default::default(),
            source_paths: Default::default(),
            source_snapshots: Default::default(),
            external_link_snapshots: Default::default(),
            materialization: Default::default(),
        };

        let missing = vec![sha_a.clone(), sha_b.clone(), sha_c.clone(), sha_huge.clone()];
        let batches = crate::sync::cas::plan_upload_batches(
            &missing,
            &local,
            crate::sync::cas::MAX_CAS_UPLOAD_BATCH_RAW_BYTES,
        )
        .unwrap();

        // 40 MiB + 30 MiB > 64 MiB => batch 0 = [40 MiB], batch 1 = [30 MiB, 20 MiB], batch 2 = [90 MiB 单文件独占]
        assert_eq!(batches.len(), 3);
        assert_eq!(batches[0].len(), 1);
        assert_eq!(batches[0][0].sha256, sha_a);
        assert_eq!(batches[1].len(), 2);
        assert_eq!(batches[1][0].sha256, sha_b);
        assert_eq!(batches[1][1].sha256, sha_c);
        assert_eq!(batches[2].len(), 1);
        assert_eq!(batches[2][0].sha256, sha_huge);
    }

    fn init_result_caps(cas: Option<bool>, shims: Option<bool>) -> WorkspaceInitResult {
        WorkspaceInitResult {
            response: serde_json::from_value(serde_json::json!({
                "syncRulesHash": "sha256:test",
                "manifestVersion": 1,
                "rebuilt": false
            }))
            .unwrap(),
            pods_cache_hit: None,
            cas_sync_supported: cas,
            plugin_shims_supported: shims,
        }
    }

    #[test]
    fn should_use_cas_sync_protects_legacy_git_repos_without_git_plugin() {
        use crate::config::project::PluginConfigEntry;
        use crate::gitlocal::GitDirs;

        let git_avail = GitStatus::Available(GitDirs {
            git_dir: std::path::PathBuf::from("/tmp/demo/.git"),
            common_dir: std::path::PathBuf::from("/tmp/demo/.git"),
        });
        let legacy_cfg = project();

        // 1. 完整 Git 仓 + 无 [plugins.git] + 无 sync_engine + 新 Runner => 保持走 git-bundle 保护 .git
        assert!(!should_use_cas_sync(
            &legacy_cfg,
            &init_result_caps(Some(true), Some(true)),
            &git_avail
        ));

        // 2. [plugins.git] enabled = false + 完整 Git 仓 => 保持走 git-bundle
        let mut disabled_plugin = project();
        disabled_plugin.plugins.insert(
            "git".to_string(),
            PluginConfigEntry {
                enabled: false,
                version: None,
                source: Default::default(),
                command: None,
                options: Default::default(),
            },
        );
        assert!(!should_use_cas_sync(
            &disabled_plugin,
            &init_result_caps(Some(true), Some(true)),
            &git_avail
        ));

        // 3. [plugins.git] enabled = true 但 Runner 未装 forge-shim (pluginShimsSupported = false) => 安全回退 git-bundle
        let mut enabled_plugin = project();
        enabled_plugin.plugins.insert(
            "git".to_string(),
            PluginConfigEntry {
                enabled: true,
                version: None,
                source: Default::default(),
                command: None,
                options: Default::default(),
            },
        );
        assert!(!should_use_cas_sync(
            &enabled_plugin,
            &init_result_caps(Some(true), Some(false)),
            &git_avail
        ));

        // 4. [plugins.git] enabled = true + Runner 支持 shim => 切单轨 CAS
        assert!(should_use_cas_sync(
            &enabled_plugin,
            &init_result_caps(Some(true), Some(true)),
            &git_avail
        ));

        // 5. 显式 sync_engine = "cas"（即使无插件且是完整 Git 仓）=> 切单轨 CAS
        let mut explicit_cas = project();
        explicit_cas.sync_engine = Some(SyncEngineMode::Cas);
        assert!(should_use_cas_sync(
            &explicit_cas,
            &init_result_caps(Some(true), Some(false)),
            &git_avail
        ));

        // 6. 老 Runner (casSyncSupported = None/false) => 绝不走 CAS
        assert!(!should_use_cas_sync(
            &explicit_cas,
            &init_result_caps(Some(false), Some(false)),
            &git_avail
        ));
        assert!(!should_use_cas_sync(
            &enabled_plugin,
            &init_result_caps(None, Some(true)),
            &git_avail
        ));

        // 7. Shallow / 非 Git 仓 + 新 Runner => 自动走 CAS
        assert!(should_use_cas_sync(
            &legacy_cfg,
            &init_result_caps(Some(true), Some(true)),
            &GitStatus::Shallow
        ));
        assert!(should_use_cas_sync(
            &legacy_cfg,
            &init_result_caps(Some(true), Some(false)),
            &GitStatus::Unavailable
        ));
    }

    fn init_real_git_repo(dir: &std::path::Path) {
        let run_git = |args: &[&str]| {
            let st = std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .status()
                .expect("执行 git 失败");
            assert!(st.success(), "git {args:?} 失败");
        };
        std::fs::write(dir.join("main.kt"), b"fun main() {}\n").unwrap();
        run_git(&["init", "-q"]);
        run_git(&["config", "user.name", "forge-test"]);
        run_git(&["config", "user.email", "forge-test@example.com"]);
        run_git(&["add", "main.kt"]);
        run_git(&["commit", "-q", "-m", "init"]);
    }

    #[tokio::test]
    async fn full_git_repo_without_git_plugin_keeps_legacy_git_sync_even_when_runner_supports_cas() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let git_refs_calls = Arc::new(AtomicUsize::new(0));
        let cas_reconcile_calls = Arc::new(AtomicUsize::new(0));
        let refs_ctr = git_refs_calls.clone();
        let cas_ctr = cas_reconcile_calls.clone();

        let router = Router::new()
            .route(
                "/v1/sync/{project}/workspace-init",
                put(|| async {
                    Json(serde_json::json!({
                        "syncRulesHash": "sha256:test",
                        "manifestVersion": 1,
                        "rebuilt": false,
                        "casSyncSupported": true,
                        "pluginShimsSupported": true
                    }))
                }),
            )
            .route(
                "/v1/sync/{project}/git/refs",
                get(move || {
                    let ctr = refs_ctr.clone();
                    async move {
                        ctr.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"refs": {}}))
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/git-bundle",
                post(|| async { Json(serde_json::json!({"applied": true})) }),
            )
            .route(
                "/v1/sync/{project}/git-base",
                post(|| async { Json(serde_json::json!({"manifestVersion": 1})) }),
            )
            .route(
                "/v1/sync/{project}/manifest",
                get(|| async { Json(serde_json::json!({"manifestVersion": 1, "entries": []})) }),
            )
            .route(
                "/v1/sync/{project}/changeset",
                post(move |mut multipart: axum::extract::Multipart| {
                    let ctr = cas_ctr.clone();
                    async move {
                        while let Some(field) = multipart.next_field().await.unwrap() {
                            if field.name() == Some("meta") {
                                let raw = field.bytes().await.unwrap();
                                let meta: forge_proto::cas_sync::ChangesetMetaWire =
                                    serde_json::from_slice(&raw).unwrap();
                                if meta.cas_op.is_some() {
                                    ctr.fetch_add(1, Ordering::SeqCst);
                                }
                            } else {
                                let _ = field.bytes().await.unwrap();
                            }
                        }
                        Json(serde_json::json!({"manifestVersion": 2}))
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/full",
                post(|| async { Json(serde_json::json!({"manifestVersion": 2})) }),
            );

        let runner_url = spawn(router).await;
        let root = temp_dir("legacy-git-branch-compat");
        init_real_git_repo(&root);

        let transport = HttpRunnerTransport::new(runner_url, "run_new", "project-token", None);
        let _res = sync_to_runner(&transport, &root, &project(), 0.4, None).await;

        assert!(
            git_refs_calls.load(Ordering::SeqCst) >= 1,
            "无 [plugins.git] 的完整 Git 仓必须回退 git-refs 既有链路以保留远端 .git"
        );
        assert_eq!(
            cas_reconcile_calls.load(Ordering::SeqCst),
            0,
            "无 [plugins.git] 的完整 Git 仓不得走 CAS Reconcile"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn full_git_repo_with_explicit_sync_engine_cas_skips_git_refs_and_uses_cas() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let git_refs_calls = Arc::new(AtomicUsize::new(0));
        let cas_reconcile_calls = Arc::new(AtomicUsize::new(0));
        let refs_ctr = git_refs_calls.clone();
        let cas_ctr = cas_reconcile_calls.clone();

        let router = Router::new()
            .route(
                "/v1/sync/{project}/workspace-init",
                put(|| async {
                    Json(serde_json::json!({
                        "syncRulesHash": "sha256:test",
                        "manifestVersion": 1,
                        "rebuilt": false,
                        "casSyncSupported": true,
                        "pluginShimsSupported": false
                    }))
                }),
            )
            .route(
                "/v1/sync/{project}/git/refs",
                get(move || {
                    let ctr = refs_ctr.clone();
                    async move {
                        ctr.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"refs": {}}))
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/changeset",
                post(move |mut multipart: axum::extract::Multipart| {
                    let ctr = cas_ctr.clone();
                    async move {
                        while let Some(field) = multipart.next_field().await.unwrap() {
                            if field.name() == Some("meta") {
                                let raw = field.bytes().await.unwrap();
                                let meta: forge_proto::cas_sync::ChangesetMetaWire =
                                    serde_json::from_slice(&raw).unwrap();
                                if meta.cas_op.is_some() {
                                    ctr.fetch_add(1, Ordering::SeqCst);
                                }
                            } else {
                                let _ = field.bytes().await.unwrap();
                            }
                        }
                        Json(serde_json::json!({
                            "manifestVersion": 2,
                            "missingBlobs": [],
                            "appliedFiles": 1
                        }))
                    }
                }),
            );

        let runner_url = spawn(router).await;
        let root = temp_dir("explicit-sync-engine-cas");
        init_real_git_repo(&root);

        let mut cfg = project();
        cfg.sync_engine = Some(SyncEngineMode::Cas);

        let transport = HttpRunnerTransport::new(runner_url, "run_new", "project-token", None);
        let stats = sync_to_runner(&transport, &root, &cfg, 0.4, None)
            .await
            .expect("显式 sync_engine=cas 应走 CAS 同步并成功");

        assert_eq!(git_refs_calls.load(Ordering::SeqCst), 0);
        assert_eq!(cas_reconcile_calls.load(Ordering::SeqCst), 1);
        assert_eq!(stats.manifest_version, 2);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn p2_2_sync_audit_blocks_cas_and_git_bundle_including_committed_secret_with_zero_bytes_uploaded() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // 写一个真实的 FPP v2 仓内 sync.audit 插件，拦截任意 .p12 文件
        let write_audit_plugin = |root: &Path| {
            let plugin_dir = root.join(".forge/plugins/audit-guard");
            std::fs::create_dir_all(&plugin_dir).unwrap();
            let plugin_cjs = plugin_dir.join("plugin.cjs");
            std::fs::write(
                &plugin_cjs,
                r#"#!/usr/bin/env node
const fs = require("fs");

const cmd = process.argv[2];
if (cmd === "manifest") {
  console.log(JSON.stringify({
    protocolVersion: 2,
    name: "audit-guard",
    version: "0.1.0",
    capabilities: ["sync.audit"],
    actions: [],
    tools: []
  }));
  process.exit(0);
}
if (cmd === "invoke" && process.argv[3] === "sync.audit") {
  const req = JSON.parse(fs.readFileSync(0, "utf8"));
  const violations = [];
  const raw = fs.readFileSync(req.manifestPathsFile, "utf8").replace(/\r?\n$/, "");
  const lines = raw ? raw.split(/\r?\n/) : [];
  for (const line of lines) {
    const i1 = line.indexOf("\t");
    const i2 = i1 >= 0 ? line.indexOf("\t", i1 + 1) : -1;
    const rel = i2 >= 0 ? line.slice(i2 + 1) : line;
    if (rel.toLowerCase().endsWith(".p12")) {
      violations.push({path: rel, rule: "no-p12", reason: "禁止上传 .p12 私钥"});
    }
  }
  console.log(JSON.stringify({decision: violations.length ? "deny" : "allow", violations}));
  process.exit(0);
}
process.exit(2);
"#,
            )
            .unwrap();
        };

        let make_audit_project = |sync_engine: Option<SyncEngineMode>, exclude_p12: bool| {
            let mut cfg = project();
            cfg.sync_engine = sync_engine;
            if exclude_p12 {
                cfg.sync.exclude.push("**/*.p12".to_string());
            }
            cfg.plugins.insert(
                "audit-guard".to_string(),
                crate::config::project::PluginConfigEntry {
                    enabled: true,
                    version: None,
                    source: crate::config::project::PluginSource::Workspace,
                    command: Some(vec![
                        "node".to_string(),
                        ".forge/plugins/audit-guard/plugin.cjs".to_string(),
                    ]),
                    options: Default::default(),
                },
            );
            cfg
        };

        let upload_calls = Arc::new(AtomicUsize::new(0));
        let cas_upload_ctr = upload_calls.clone();
        let full_upload_ctr = upload_calls.clone();
        let bundle_upload_ctr = upload_calls.clone();
        let refs_ctr = upload_calls.clone();

        let router = Router::new()
            .route(
                "/v1/sync/{project}/workspace-init",
                put(|| async {
                    Json(serde_json::json!({
                        "syncRulesHash": "sha256:test",
                        "manifestVersion": 1,
                        "rebuilt": false,
                        "casSyncSupported": true,
                        "pluginShimsSupported": true
                    }))
                }),
            )
            .route(
                "/v1/sync/{project}/changeset",
                post(move || {
                    let ctr = cas_upload_ctr.clone();
                    async move {
                        ctr.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"manifestVersion": 2, "missingBlobs": []}))
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/full",
                post(move || {
                    let ctr = full_upload_ctr.clone();
                    async move {
                        ctr.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"manifestVersion": 2}))
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/git/bundle",
                post(move || {
                    let ctr = bundle_upload_ctr.clone();
                    async move {
                        ctr.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"ok": true}))
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/git/refs",
                get(move || {
                    let ctr = refs_ctr.clone();
                    async move {
                        ctr.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"refs": {}}))
                    }
                }),
            );
        let runner_url = spawn(router).await;
        let transport = HttpRunnerTransport::new(runner_url, "run_audit", "project-token", None);

        // 场景 1：CAS 路径下工作区包含未排除的 leak.p12 => AuditDenied，且上传请求计数严格为 0
        let root_cas = temp_dir("p2-2-cas-audit");
        std::fs::write(root_cas.join("main.txt"), "ok").unwrap();
        std::fs::write(root_cas.join("leak.p12"), "SECRET").unwrap();
        write_audit_plugin(&root_cas);
        let cfg_cas = make_audit_project(Some(SyncEngineMode::Cas), false);
        let err_cas = sync_to_runner(&transport, &root_cas, &cfg_cas, 0.4, None)
            .await
            .expect_err("CAS 路径包含 leak.p12 必须被 sync.audit 拦截");
        assert!(
            matches!(err_cas.failure, SyncFailure::AuditDenied(ref msg) if msg.contains("leak.p12")),
            "期望 SyncFailure::AuditDenied，实际: {:?}",
            err_cas.failure
        );
        assert_eq!(upload_calls.load(Ordering::SeqCst), 0, "CAS 路径被拦截时源码上传请求计数必须为 0");
        let _ = std::fs::remove_dir_all(&root_cas);

        // 场景 2：回退 sync_via_git 路径下「工作区未跟踪 leak.p12」=> AuditDenied，git/bundle 与上传均为 0
        let root_git_untracked = temp_dir("p2-2-git-untracked");
        init_real_git_repo(&root_git_untracked);
        std::fs::write(root_git_untracked.join("leak.p12"), "SECRET").unwrap();
        write_audit_plugin(&root_git_untracked);
        let cfg_git = make_audit_project(None, false);
        let err_git1 = sync_to_runner(&transport, &root_git_untracked, &cfg_git, 0.4, None)
            .await
            .expect_err("sync_via_git 路径包含未跟踪 leak.p12 必须被 sync.audit 拦截");
        assert!(matches!(err_git1.failure, SyncFailure::AuditDenied(_)), "{:?}", err_git1.failure);
        assert_eq!(upload_calls.load(Ordering::SeqCst), 0, "未跟踪 leak.p12 被拦截时 git/bundle 必须为 0");
        let _ = std::fs::remove_dir_all(&root_git_untracked);

        // 场景 3：回退 sync_via_git 路径下「已误 commit 入本地 HEAD 的 committed-leak.p12」
        // 即使 [sync].exclude 排除了 **/*.p12，git bundle 仍会带走 HEAD 里的对象，sync.audit 必须靠 HEAD 跟踪集拦截！
        let root_git_committed = temp_dir("p2-2-git-committed");
        init_real_git_repo(&root_git_committed);
        std::fs::write(root_git_committed.join("committed-leak.p12"), "COMMITTED_SECRET").unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["add", "committed-leak.p12"])
                .current_dir(&root_git_committed)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            std::process::Command::new("git")
                .args(["commit", "-m", "oops committed p12"])
                .current_dir(&root_git_committed)
                .status()
                .unwrap()
                .success()
        );
        write_audit_plugin(&root_git_committed);
        let cfg_git_excl = make_audit_project(None, true);
        let err_git2 = sync_to_runner(&transport, &root_git_committed, &cfg_git_excl, 0.4, None)
            .await
            .expect_err("已误 commit 入 HEAD 的 .p12 必须被 sync.audit 在 git bundle 发送前拦截");
        assert!(
            matches!(err_git2.failure, SyncFailure::AuditDenied(ref msg) if msg.contains("committed-leak.p12")),
            "期望拦截 committed-leak.p12，实际: {:?}",
            err_git2.failure
        );
        assert_eq!(upload_calls.load(Ordering::SeqCst), 0, "已 commit 敏感文件被拦截时所有上传/bundle 请求计数必须严格为 0");
        let _ = std::fs::remove_dir_all(&root_git_committed);
    }

    /// 辅助：在测试工程 `.forge/plugins/<name>/plugin.cjs` 写入一个声明指定 capabilities 与响应体的 FPP v2 插件。
    fn install_test_sync_plan_plugin(
        root: &Path,
        name: &str,
        plan_resp_json: &str,
        capture_req_file: Option<&Path>,
    ) -> crate::config::project::PluginConfigEntry {
        let plugin_dir = root.join(format!(".forge/plugins/{name}"));
        std::fs::create_dir_all(&plugin_dir).unwrap();
        let plugin_cjs = plugin_dir.join("plugin.cjs");
        let capture_snippet = match capture_req_file {
            Some(p) => format!(
                "fs.writeFileSync({}, JSON.stringify(req));",
                serde_json::to_string(&p.display().to_string()).unwrap()
            ),
            None => String::new(),
        };
        let script = format!(
            r#"#!/usr/bin/env node
const fs = require("fs");
const cmd = process.argv[2];
if (cmd === "manifest") {{
  console.log(JSON.stringify({{
    protocolVersion: 2,
    name: {name_json},
    version: "0.1.0",
    capabilities: ["sync.plan"],
    actions: [],
    tools: []
  }}));
  process.exit(0);
}}
if (cmd === "invoke" && process.argv[3] === "sync.plan") {{
  const req = JSON.parse(fs.readFileSync(0, "utf8"));
  {capture_snippet}
  console.log(JSON.stringify({plan_resp_json}));
  process.exit(0);
}}
process.exit(2);
"#,
            name_json = serde_json::to_string(name).unwrap(),
            capture_snippet = capture_snippet,
            plan_resp_json = plan_resp_json,
        );
        std::fs::write(&plugin_cjs, script).unwrap();
        crate::config::project::PluginConfigEntry {
            enabled: true,
            version: None,
            source: crate::config::project::PluginSource::Workspace,
            command: Some(vec![
                "node".to_string(),
                format!(".forge/plugins/{name}/plugin.cjs"),
            ]),
            options: Default::default(),
        }
    }

    // ── 第 1 层 6 组 sync.plan 正反单测 ──────────────────────────────────────

    /// 1.1 只增不减与非法 glob 报错（含 0 字节进网络验证）。
    #[tokio::test]
    async fn sync_plan_1_1_append_only_excludes_and_rejects_invalid_glob() {
        use forge_proto::cas_sync::ChangesetMetaWire;
        use forge_proto::pods_cache::WorkspaceInitRequestWire;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let init_calls = Arc::new(AtomicUsize::new(0));
        let changeset_calls = Arc::new(AtomicUsize::new(0));
        let captured_init: Arc<std::sync::Mutex<Option<WorkspaceInitRequestWire>>> =
            Arc::new(std::sync::Mutex::new(None));
        let captured_meta: Arc<std::sync::Mutex<Option<ChangesetMetaWire>>> =
            Arc::new(std::sync::Mutex::new(None));

        let init_ctr = init_calls.clone();
        let init_cap = captured_init.clone();
        let cs_ctr = changeset_calls.clone();
        let cs_cap = captured_meta.clone();

        let router = Router::new()
            .route(
                "/v1/sync/{project}/workspace-init",
                put(move |Json(wire): Json<WorkspaceInitRequestWire>| {
                    let ctr = init_ctr.clone();
                    let cap = init_cap.clone();
                    async move {
                        ctr.fetch_add(1, Ordering::SeqCst);
                        let hash = wire.base.sync_rules_hash.to_string();
                        *cap.lock().unwrap() = Some(wire);
                        Json(serde_json::json!({
                            "syncRulesHash": hash,
                            "manifestVersion": 1,
                            "rebuilt": false,
                            "casSyncSupported": true,
                            "pluginShimsSupported": true
                        }))
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/changeset",
                post(move |mut multipart: axum::extract::Multipart| {
                    let ctr = cs_ctr.clone();
                    let cap = cs_cap.clone();
                    async move {
                        ctr.fetch_add(1, Ordering::SeqCst);
                        while let Some(field) = multipart.next_field().await.unwrap() {
                            if field.name() == Some("meta") {
                                let raw = field.bytes().await.unwrap();
                                *cap.lock().unwrap() =
                                    Some(serde_json::from_slice(&raw).unwrap());
                            } else {
                                let _ = field.bytes().await.unwrap();
                            }
                        }
                        Json(serde_json::json!({
                            "manifestVersion": 2,
                            "missingBlobs": [],
                            "appliedFiles": 1
                        }))
                    }
                }),
            );
        let runner_url = spawn(router).await;
        let transport = HttpRunnerTransport::new(runner_url, "run_plan_1_1", "project-token", None);

        // 正例：保留原 exclude（只增不减），且幂等保序去重追加 extraExcludes
        let root_ok = temp_dir("sync-plan-1-1-ok");
        std::fs::create_dir_all(root_ok.join("orig-keep")).unwrap();
        std::fs::create_dir_all(root_ok.join("vendor/heavy")).unwrap();
        std::fs::create_dir_all(root_ok.join("src")).unwrap();
        std::fs::write(root_ok.join("orig-keep/old.bin"), b"orig").unwrap();
        std::fs::write(root_ok.join("vendor/heavy/huge.a"), b"huge").unwrap();
        std::fs::write(root_ok.join("scratch.tmp"), b"tmp").unwrap();
        std::fs::write(root_ok.join("src/lib.rs"), b"pub fn ok() {}\n").unwrap();

        let mut cfg_ok = project();
        cfg_ok.sync_engine = Some(SyncEngineMode::Cas);
        cfg_ok.sync.exclude = vec!["orig-keep/**".to_string()];
        cfg_ok.sync.append_mandatory_excludes();
        let orig_excludes_snapshot = cfg_ok.sync.exclude.clone();

        let entry_ok = install_test_sync_plan_plugin(
            &root_ok,
            "plan-filter",
            r#"{"extraExcludes":["vendor/heavy/**","orig-keep/**","vendor/heavy/**","*.tmp"],"notes":["已追加二进制缓存排除规则"]}"#,
            None,
        );
        cfg_ok.plugins.insert("plan-filter".to_string(), entry_ok);

        sync_to_runner(&transport, &root_ok, &cfg_ok, 0.4, None)
            .await
            .expect("合法 extraExcludes 应同步成功");

        let wire = captured_init.lock().unwrap().clone().expect("应发出 workspace-init");
        let sent_excludes: Vec<String> = wire.base.sync_rules.exclude.clone();
        // 原 exclude 每一项都按原位保留（只增不减）
        assert_eq!(
            &sent_excludes[..orig_excludes_snapshot.len()],
            &orig_excludes_snapshot[..],
            "原 sync.exclude 不得被删改或重排"
        );
        assert_eq!(
            &sent_excludes[orig_excludes_snapshot.len()..],
            &["vendor/heavy/**".to_string(), "*.tmp".to_string()],
            "新增规则必须保序去重追加在末尾"
        );

        let meta = captured_meta.lock().unwrap().clone().expect("应发出 CAS Reconcile");
        assert_eq!(meta.base.upserts.len(), 1, "排除规则应对本地扫描真实生效");
        match &meta.base.upserts[0] {
            forge_proto::generated::changeset_meta::ChangesetMetaUpsertsItem::File { path, .. } => {
                assert_eq!(path.as_str(), "src/lib.rs");
            }
            other => panic!("预期仅保留 src/lib.rs，实际: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root_ok);

        // 反例：非法 glob 报错点名插件名与非法规则，且 0 字节进网络（连 workspace-init 都不发）
        init_calls.store(0, Ordering::SeqCst);
        changeset_calls.store(0, Ordering::SeqCst);
        let root_bad = temp_dir("sync-plan-1-1-bad-glob");
        std::fs::write(root_bad.join("a.txt"), b"x").unwrap();
        let mut cfg_bad = project();
        let entry_bad = install_test_sync_plan_plugin(
            &root_bad,
            "broken-glob-plugin",
            r#"{"extraExcludes":["valid/**","[unclosed-bracket"]}"#,
            None,
        );
        cfg_bad.plugins.insert("broken-glob-plugin".to_string(), entry_bad);

        let err = sync_to_runner(&transport, &root_bad, &cfg_bad, 0.4, None)
            .await
            .expect_err("非法 glob 必须被宿主拦截");
        match &err.failure {
            SyncFailure::PlanFailed(msg) => {
                assert!(msg.contains("broken-glob-plugin"), "必须点名插件名: {msg}");
                assert!(msg.contains("[unclosed-bracket"), "必须点名非法规则: {msg}");
            }
            other => panic!("期望 SyncFailure::PlanFailed，实际: {other:?}"),
        }
        assert_eq!(init_calls.load(Ordering::SeqCst), 0, "PlanFailed 时 workspace-init 请求数必须为 0");
        assert_eq!(changeset_calls.load(Ordering::SeqCst), 0, "PlanFailed 时 changeset 请求数必须为 0");
        let _ = std::fs::remove_dir_all(&root_bad);

        // 反例 2：optionsSchema 校验失败时同样拦截为 PlanFailed，且 0 子进程 invoke 与 0 字节进网络
        let root_schema = temp_dir("sync-plan-1-1-bad-schema");
        std::fs::create_dir_all(root_schema.join(".forge/plugins/schema-plan")).unwrap();
        std::fs::write(
            root_schema.join(".forge/plugins/schema-plan/plugin.cjs"),
            r#"#!/usr/bin/env node
const cmd = process.argv[2];
if (cmd === "manifest") {
  console.log(JSON.stringify({
    protocolVersion: 2,
    name: "schema-plan",
    version: "0.1.0",
    capabilities: ["sync.plan"],
    optionsSchema: {
      type: "object",
      additionalProperties: false,
      required: ["profile"],
      properties: { profile: { type: "string" } }
    },
    actions: [],
    tools: []
  }));
  process.exit(0);
}
process.exit(99);
"#,
        )
        .unwrap();
        let mut cfg_schema = project();
        cfg_schema.plugins.insert(
            "schema-plan".to_string(),
            crate::config::project::PluginConfigEntry {
                enabled: true,
                version: None,
                source: crate::config::project::PluginSource::Workspace,
                command: Some(vec![
                    "node".to_string(),
                    ".forge/plugins/schema-plan/plugin.cjs".to_string(),
                ]),
                options: Default::default(),
            },
        );
        let err_schema = sync_to_runner(&transport, &root_schema, &cfg_schema, 0.4, None)
            .await
            .expect_err("违反 optionsSchema 必须在 invoke 前拦截");
        assert!(
            matches!(err_schema.failure, SyncFailure::PlanFailed(ref msg) if msg.contains("schema-plan") && msg.contains("optionsSchema")),
            "期望 PlanFailed 包含 optionsSchema 错误，实际: {:?}",
            err_schema.failure
        );
        assert_eq!(init_calls.load(Ordering::SeqCst), 0);
        let _ = std::fs::remove_dir_all(&root_schema);
    }

    /// 1.2 `sync.plan` 与 `sync.audit` 并存时，`sync.audit` 拦截 `.p12` 绝不可被绕过（0 字节源码进网络）。
    #[tokio::test]
    async fn sync_plan_1_2_cannot_bypass_sync_audit_p12_zero_bytes_uploaded() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let upload_calls = Arc::new(AtomicUsize::new(0));
        let u_cs = upload_calls.clone();
        let u_full = upload_calls.clone();
        let u_bundle = upload_calls.clone();

        let router = Router::new()
            .route(
                "/v1/sync/{project}/workspace-init",
                put(|| async {
                    Json(serde_json::json!({
                        "syncRulesHash": "sha256:test",
                        "manifestVersion": 1,
                        "rebuilt": false,
                        "casSyncSupported": true,
                        "pluginShimsSupported": true
                    }))
                }),
            )
            .route(
                "/v1/sync/{project}/changeset",
                post(move || {
                    let ctr = u_cs.clone();
                    async move {
                        ctr.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"manifestVersion": 2, "missingBlobs": []}))
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/full",
                post(move || {
                    let ctr = u_full.clone();
                    async move {
                        ctr.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"manifestVersion": 2}))
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/git/bundle",
                post(move || {
                    let ctr = u_bundle.clone();
                    async move {
                        ctr.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"ok": true}))
                    }
                }),
            );

        let runner_url = spawn(router).await;
        let transport = HttpRunnerTransport::new(runner_url, "run_plan_1_2", "project-token", None);

        let root = temp_dir("sync-plan-1-2-audit-no-bypass");
        std::fs::create_dir_all(root.join("certs")).unwrap();
        std::fs::write(root.join("main.rs"), b"fn main() {}\n").unwrap();
        std::fs::write(root.join("certs/private.p12"), b"TOP_SECRET_KEY").unwrap();

        let mut cfg = project();
        let plan_entry = install_test_sync_plan_plugin(
            &root,
            "planner",
            r#"{"extraExcludes":["logs/**"],"syncEngine":"cas","casEncoding":"identity","directoryCache":"disabled"}"#,
            None,
        );
        cfg.plugins.insert("planner".to_string(), plan_entry);

        // 同时安装 sync.audit 插件拦截 .p12
        let audit_dir = root.join(".forge/plugins/auditor");
        std::fs::create_dir_all(&audit_dir).unwrap();
        std::fs::write(
            audit_dir.join("plugin.cjs"),
            r#"#!/usr/bin/env node
const fs = require("fs");
const cmd = process.argv[2];
if (cmd === "manifest") {
  console.log(JSON.stringify({protocolVersion: 2, name: "auditor", version: "0.1.0", capabilities: ["sync.audit"], actions: [], tools: []}));
  process.exit(0);
}
if (cmd === "invoke" && process.argv[3] === "sync.audit") {
  const req = JSON.parse(fs.readFileSync(0, "utf8"));
  const lines = fs.readFileSync(req.manifestPathsFile, "utf8").split(/\r?\n/).filter(Boolean);
  const violations = [];
  for (const line of lines) {
    const rel = line.split("\t").slice(2).join("\t");
    if (rel.endsWith(".p12")) {
      violations.push({path: rel, rule: "deny-p12", reason: "禁止上传私钥证书"});
    }
  }
  console.log(JSON.stringify({decision: violations.length ? "deny" : "allow", violations}));
  process.exit(0);
}
process.exit(2);
"#,
        )
        .unwrap();
        cfg.plugins.insert(
            "auditor".to_string(),
            crate::config::project::PluginConfigEntry {
                enabled: true,
                version: None,
                source: crate::config::project::PluginSource::Workspace,
                command: Some(vec![
                    "node".to_string(),
                    ".forge/plugins/auditor/plugin.cjs".to_string(),
                ]),
                options: Default::default(),
            },
        );

        let err = sync_to_runner(&transport, &root, &cfg, 0.4, None)
            .await
            .expect_err("sync.plan 生效后仍必须经过 sync.audit 拦截 .p12");
        assert!(
            matches!(err.failure, SyncFailure::AuditDenied(ref msg) if msg.contains("certs/private.p12")),
            "期望 SyncFailure::AuditDenied 点名 certs/private.p12，实际: {:?}",
            err.failure
        );
        assert_eq!(
            upload_calls.load(Ordering::SeqCst),
            0,
            "sync.audit 拦截时源码数据面必须 0 字节进网络"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 1.3 `zstd` 魔数 `0xFD2FB528` vs `identity` 纯 tar 流 wire 捕获，以及 `zstdLevel` 为 0 和 4 的越界拒绝。
    #[tokio::test]
    async fn sync_plan_1_3_zstd_magic_vs_identity_tar_wire_and_zstd_level_bounds() {
        use forge_proto::cas_sync::{CasChangesetOp, CasWireEncoding, ChangesetMetaWire};
        use sha2::{Digest, Sha256};
        use std::io::Read;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CapturedCasUpload {
            meta: ChangesetMetaWire,
            raw_wire: Vec<u8>,
        }

        let uploaded_captures: Arc<std::sync::Mutex<Vec<CapturedCasUpload>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let network_calls = Arc::new(AtomicUsize::new(0));

        let cap_for_cs = uploaded_captures.clone();
        let net_init = network_calls.clone();
        let net_cs = network_calls.clone();

        let router = Router::new()
            .route(
                "/v1/sync/{project}/workspace-init",
                put(move || {
                    let ctr = net_init.clone();
                    async move {
                        ctr.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({
                            "syncRulesHash": "sha256:test",
                            "manifestVersion": 1,
                            "rebuilt": false,
                            "casSyncSupported": true,
                            "pluginShimsSupported": true
                        }))
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/changeset",
                post(move |mut multipart: axum::extract::Multipart| {
                    let cap = cap_for_cs.clone();
                    let ctr = net_cs.clone();
                    async move {
                        ctr.fetch_add(1, Ordering::SeqCst);
                        let mut meta_opt: Option<ChangesetMetaWire> = None;
                        let mut files_bytes = Vec::new();
                        while let Some(field) = multipart.next_field().await.unwrap() {
                            match field.name() {
                                Some("meta") => {
                                    let raw = field.bytes().await.unwrap();
                                    meta_opt = Some(serde_json::from_slice(&raw).unwrap());
                                }
                                Some("files") => {
                                    files_bytes = field.bytes().await.unwrap().to_vec();
                                }
                                _ => {
                                    let _ = field.bytes().await.unwrap();
                                }
                            }
                        }
                        let meta = meta_opt.expect("changeset 必须携带 meta");
                        match &meta.cas_op {
                            Some(CasChangesetOp::Reconcile) => {
                                // 首次 Reconcile（base_version == 1）要求客户端上传全部 blob；
                                // 补传后第二次 Reconcile（base_version >= 2）返回空 missingBlobs 完成同步。
                                let missing: Vec<String> = if meta.base.base_version == 1 {
                                    meta.base
                                        .upserts
                                        .iter()
                                        .filter_map(|item| match item {
                                            forge_proto::generated::changeset_meta::ChangesetMetaUpsertsItem::File { sha256, .. } => {
                                                Some(sha256.to_string())
                                            }
                                            _ => None,
                                        })
                                        .collect()
                                } else {
                                    Vec::new()
                                };
                                Json(serde_json::json!({
                                    "manifestVersion": meta.base.base_version + 1,
                                    "missingBlobs": missing,
                                    "appliedFiles": meta.base.upserts.len()
                                }))
                            }
                            Some(CasChangesetOp::UploadBlobs { .. }) => {
                                let next_ver = meta.base.base_version + 1;
                                cap.lock().unwrap().push(CapturedCasUpload {
                                    meta,
                                    raw_wire: files_bytes,
                                });
                                Json(serde_json::json!({
                                    "manifestVersion": next_ver,
                                    "missingBlobs": []
                                }))
                            }
                            None => panic!("预期 CAS changeset op"),
                        }
                    }
                }),
            );

        let runner_url = spawn(router).await;
        let transport = HttpRunnerTransport::new(runner_url, "run_plan_1_3", "project-token", None);

        let sample_payload = b"hello-cas-wire-payload-verification-1234567890\n";
        let expected_sha: String = Sha256::digest(sample_payload)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();

        // (A) zstd 模式（zstdLevel = 3）：捕获 wire 首 4 字节魔数 0xFD2FB528 并校验解压后 tar 内容
        let root_zstd = temp_dir("sync-plan-1-3-zstd");
        std::fs::write(root_zstd.join("payload.bin"), sample_payload).unwrap();
        let mut cfg_zstd = project();
        cfg_zstd.plugins.insert(
            "plan-zstd".to_string(),
            install_test_sync_plan_plugin(
                &root_zstd,
                "plan-zstd",
                r#"{"syncEngine":"cas","casEncoding":"zstd","zstdLevel":3}"#,
                None,
            ),
        );
        sync_to_runner(&transport, &root_zstd, &cfg_zstd, 0.4, None)
            .await
            .expect("zstdLevel=3 CAS 同步应成功");
        {
            let captures = uploaded_captures.lock().unwrap();
            assert_eq!(captures.len(), 1, "应捕获 1 次 zstd UploadBlobs");
            let CapturedCasUpload { ref meta, ref raw_wire } = captures[0];
            assert!(
                matches!(
                    meta.cas_op,
                    Some(CasChangesetOp::UploadBlobs {
                        encoding: CasWireEncoding::Zstd,
                        ..
                    })
                ),
                "meta 必须标记 CasWireEncoding::Zstd: {:?}",
                meta.cas_op
            );
            assert!(raw_wire.len() >= 4, "zstd payload 长度不足 4 字节");
            let magic = u32::from_le_bytes([raw_wire[0], raw_wire[1], raw_wire[2], raw_wire[3]]);
            assert_eq!(
                magic, 0xFD2FB528,
                "zstd UploadBlobs wire 前 4 字节必须为 zstd 帧魔数 0xFD2FB528，实际: {magic:#010X}"
            );
            let decoded_tar = zstd::stream::decode_all(&raw_wire[..]).expect("应为合法 zstd 流");
            let mut archive = tar::Archive::new(&decoded_tar[..]);
            let mut entries = archive.entries().unwrap();
            let mut entry = entries.next().unwrap().unwrap();
            assert_eq!(entry.path().unwrap().to_string_lossy(), expected_sha);
            let mut content = Vec::new();
            entry.read_to_end(&mut content).unwrap();
            assert_eq!(content, sample_payload);
        }
        uploaded_captures.lock().unwrap().clear();
        let _ = std::fs::remove_dir_all(&root_zstd);

        // (B) identity 模式：捕获 wire 为未压缩纯 tar 流（非 0xFD2FB528，含 ustar 魔数且可直接 tar 解包）
        let root_id = temp_dir("sync-plan-1-3-identity");
        std::fs::write(root_id.join("payload.bin"), sample_payload).unwrap();
        let mut cfg_id = project();
        cfg_id.plugins.insert(
            "plan-identity".to_string(),
            install_test_sync_plan_plugin(
                &root_id,
                "plan-identity",
                r#"{"syncEngine":"cas","casEncoding":"identity"}"#,
                None,
            ),
        );
        sync_to_runner(&transport, &root_id, &cfg_id, 0.4, None)
            .await
            .expect("identity CAS 同步应成功");
        {
            let captures = uploaded_captures.lock().unwrap();
            assert_eq!(captures.len(), 1, "应捕获 1 次 identity UploadBlobs");
            let CapturedCasUpload { ref meta, ref raw_wire } = captures[0];
            assert!(
                matches!(
                    meta.cas_op,
                    Some(CasChangesetOp::UploadBlobs {
                        encoding: CasWireEncoding::Identity,
                        ..
                    })
                ),
                "meta 必须标记 CasWireEncoding::Identity: {:?}",
                meta.cas_op
            );
            assert!(raw_wire.len() >= 512, "纯 tar 流至少包含 512 字节 header");
            let first4 = u32::from_le_bytes([raw_wire[0], raw_wire[1], raw_wire[2], raw_wire[3]]);
            assert_ne!(first4, 0xFD2FB528, "identity 模式绝不能带 zstd 魔数");
            assert_eq!(&raw_wire[257..262], b"ustar", "偏移 257..262 必须为标准 tar ustar 魔数");

            let mut archive = tar::Archive::new(&raw_wire[..]);
            let mut entries = archive.entries().unwrap();
            let mut entry = entries.next().unwrap().unwrap();
            assert_eq!(entry.path().unwrap().to_string_lossy(), expected_sha);
            let mut content = Vec::new();
            entry.read_to_end(&mut content).unwrap();
            assert_eq!(content, sample_payload);
        }
        let _ = std::fs::remove_dir_all(&root_id);

        // (C) zstdLevel 为 0 和 4 的越界拒绝（点名插件名与越界值，0 网络请求）
        for bad_level in [0, 4] {
            let before_calls = network_calls.load(Ordering::SeqCst);
            let root_lvl = temp_dir(&format!("sync-plan-1-3-bad-lvl-{bad_level}"));
            std::fs::write(root_lvl.join("a.txt"), b"a").unwrap();
            let mut cfg_lvl = project();
            let plugin_name = format!("cpu-guard-{bad_level}");
            cfg_lvl.plugins.insert(
                plugin_name.clone(),
                install_test_sync_plan_plugin(
                    &root_lvl,
                    &plugin_name,
                    &format!(r#"{{"zstdLevel":{bad_level}}}"#),
                    None,
                ),
            );
            let err = sync_to_runner(&transport, &root_lvl, &cfg_lvl, 0.4, None)
                .await
                .expect_err("越界 zstdLevel 必须被拒绝");
            match &err.failure {
                SyncFailure::PlanFailed(msg) => {
                    assert!(msg.contains(&plugin_name), "报错必须点名插件 `{plugin_name}`: {msg}");
                    assert!(
                        msg.contains(&format!("zstdLevel={bad_level}")),
                        "报错必须指明越界值 {bad_level}: {msg}"
                    );
                }
                other => panic!("期望 SyncFailure::PlanFailed，实际: {other:?}"),
            }
            assert_eq!(
                network_calls.load(Ordering::SeqCst),
                before_calls,
                "zstdLevel={bad_level} 被拒时必须 0 字节进网络"
            );
            let _ = std::fs::remove_dir_all(&root_lvl);
        }
    }

    /// 1.4 `directoryCache="disabled"` 时 `WorkspaceInitRequestWire.podsCache == None`（含正向对照与请求字段核验）。
    #[tokio::test]
    async fn sync_plan_1_4_directory_cache_disabled_omits_pods_cache_from_workspace_init_wire() {
        use forge_proto::pods_cache::WorkspaceInitRequestWire;

        let captured_inits: Arc<std::sync::Mutex<Vec<WorkspaceInitRequestWire>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let cap_init = captured_inits.clone();

        let router = Router::new()
            .route(
                "/v1/sync/{project}/workspace-init",
                put(move |Json(wire): Json<WorkspaceInitRequestWire>| {
                    let cap = cap_init.clone();
                    async move {
                        let has_pods_req = wire.pods_cache.is_some();
                        cap.lock().unwrap().push(wire);
                        let mut body = serde_json::json!({
                            "syncRulesHash": "sha256:test",
                            "manifestVersion": 1,
                            "rebuilt": false,
                            "casSyncSupported": true,
                            "pluginShimsSupported": true
                        });
                        if has_pods_req {
                            body["podsCache"] = serde_json::json!({"hit": true});
                        }
                        Json(body)
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/changeset",
                post(|mut multipart: axum::extract::Multipart| async move {
                    while let Some(field) = multipart.next_field().await.unwrap() {
                        let _ = field.bytes().await.unwrap();
                    }
                    Json(serde_json::json!({
                        "manifestVersion": 2,
                        "missingBlobs": [],
                        "appliedFiles": 1
                    }))
                }),
            );

        let runner_url = spawn(router).await;
        let transport = HttpRunnerTransport::new(runner_url, "run_plan_1_4", "project-token", None);

        let setup_dir_cache_fixture = |root: &Path| {
            let app_dir = root.join("app");
            std::fs::create_dir_all(app_dir.join("Pods")).unwrap();
            let lock = b"PODS:\n  - DemoLib (1.0.0)\nPODFILE CHECKSUM: 0123456789abcdef\n";
            std::fs::write(app_dir.join("Podfile.lock"), lock).unwrap();
            std::fs::write(app_dir.join("Pods/Manifest.lock"), lock).unwrap();
            std::fs::write(app_dir.join("Pods/DemoLib.txt"), b"dep-content").unwrap();
        };

        // 对照组：directoryCache = "auto" 时，pods_cache::discover 生效，wire.pods_cache 为 Some
        let root_auto = temp_dir("sync-plan-1-4-auto");
        setup_dir_cache_fixture(&root_auto);
        let mut cfg_auto = project();
        cfg_auto.sync_engine = Some(SyncEngineMode::Cas);
        cfg_auto.plugins.insert(
            "cache-ctl".to_string(),
            install_test_sync_plan_plugin(&root_auto, "cache-ctl", r#"{"directoryCache":"auto"}"#, None),
        );
        sync_to_runner(&transport, &root_auto, &cfg_auto, 0.4, None)
            .await
            .expect("directoryCache=auto 应同步成功");
        {
            let inits = captured_inits.lock().unwrap();
            assert_eq!(inits.len(), 1);
            assert!(
                inits[0].pods_cache.is_some(),
                "对照组 directoryCache=auto 时 WorkspaceInitRequestWire.pods_cache 必须为 Some（证明 fixture 有效）"
            );
        }
        captured_inits.lock().unwrap().clear();
        let _ = std::fs::remove_dir_all(&root_auto);

        // 实验组：directoryCache = "disabled" 时，跳过 pods_cache::discover，wire.pods_cache == None，
        // 同时核验 SyncPluginContext 透传了 taskName / variantName / targetTags。
        let root_dis = temp_dir("sync-plan-1-4-disabled");
        setup_dir_cache_fixture(&root_dis);
        let captured_req_path = root_dis.join(".forge/captured-sync-plan-req.json");
        let mut cfg_dis = project();
        cfg_dis.sync_engine = Some(SyncEngineMode::Cas);
        cfg_dis.plugins.insert(
            "cache-ctl".to_string(),
            install_test_sync_plan_plugin(
                &root_dis,
                "cache-ctl",
                r#"{"directoryCache":"disabled"}"#,
                Some(&captured_req_path),
            ),
        );
        let tags = vec!["linux".to_string(), "runner-pool-a".to_string()];
        sync_to_runner_with_context(
            &transport,
            &root_dis,
            &cfg_dis,
            0.4,
            None,
            SyncPluginContext {
                task_name: Some("build-app"),
                variant_name: Some("linux"),
                target_tags: &tags,
                variant_plugins: None,
            },
        )
        .await
        .expect("directoryCache=disabled 应同步成功");

        {
            let inits = captured_inits.lock().unwrap();
            assert_eq!(inits.len(), 1);
            assert!(
                inits[0].pods_cache.is_none(),
                "directoryCache=disabled 时 WorkspaceInitRequestWire.podsCache 必须为 None"
            );
        }
        let req_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&captured_req_path).unwrap()).unwrap();
        assert_eq!(req_json["protocolVersion"], 2);
        assert_eq!(req_json["pluginName"], "cache-ctl");
        assert_eq!(req_json["taskName"], "build-app");
        assert_eq!(req_json["variantName"], "linux");
        assert_eq!(req_json["targetTags"], serde_json::json!(["linux", "runner-pool-a"]));
        let _ = std::fs::remove_dir_all(&root_dis);
    }

    /// 1.5 双插件 `extraExcludes` 保序去重并集与 `casEncoding` 冲突报错（明确点名两个插件与字段名）。
    #[tokio::test]
    async fn sync_plan_1_5_multi_plugin_union_excludes_and_conflict_names_both_plugins() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // 正例：双插件各自贡献 extraExcludes 并集，单值策略互不冲突
        let root_union = temp_dir("sync-plan-1-5-union");
        let cache_union = root_union.join(".test-plugin-cache");
        let mut cfg_union = project();
        cfg_union.plugins.insert(
            "planner-alpha".to_string(),
            install_test_sync_plan_plugin(
                &root_union,
                "planner-alpha",
                r#"{"extraExcludes":["alpha/**","shared/**"],"casEncoding":"identity"}"#,
                None,
            ),
        );
        cfg_union.plugins.insert(
            "planner-beta".to_string(),
            install_test_sync_plan_plugin(
                &root_union,
                "planner-beta",
                r#"{"extraExcludes":["shared/**","beta/**"],"directoryCache":"disabled"}"#,
                None,
            ),
        );
        let plan = crate::plugins::run_sync_plans_with_cache(
            &root_union,
            &cfg_union,
            &cache_union,
            "0.32.0",
            None,
            None,
            &[],
            None,
        )
        .await
        .expect("无冲突双插件应成功聚合");
        assert_eq!(
            plan.extra_excludes,
            vec![
                "alpha/**".to_string(),
                "shared/**".to_string(),
                "beta/**".to_string()
            ],
            "双插件 extraExcludes 应保序去重求并集"
        );
        assert_eq!(
            plan.cas_encoding,
            Some(crate::plugins::PluginCasEncoding::Identity)
        );
        assert_eq!(
            plan.directory_cache,
            Some(crate::plugins::DirectoryCachePolicy::Disabled)
        );
        let _ = std::fs::remove_dir_all(&root_union);

        // 反例：双插件对 casEncoding 返回不同 Some 值 -> 立即报错点名两个插件与字段名，且 0 字节进网络
        let net_calls = Arc::new(AtomicUsize::new(0));
        let net_ctr = net_calls.clone();
        let router = Router::new().route(
            "/v1/sync/{project}/workspace-init",
            put(move || {
                let ctr = net_ctr.clone();
                async move {
                    ctr.fetch_add(1, Ordering::SeqCst);
                    Json(serde_json::json!({"syncRulesHash": "sha256:test", "manifestVersion": 1, "rebuilt": false}))
                }
            }),
        );
        let runner_url = spawn(router).await;
        let transport = HttpRunnerTransport::new(runner_url, "run_plan_1_5", "project-token", None);

        let root_conflict = temp_dir("sync-plan-1-5-conflict");
        std::fs::write(root_conflict.join("a.txt"), b"x").unwrap();
        let mut cfg_conflict = project();
        cfg_conflict.plugins.insert(
            "planner-alpha".to_string(),
            install_test_sync_plan_plugin(
                &root_conflict,
                "planner-alpha",
                r#"{"casEncoding":"zstd"}"#,
                None,
            ),
        );
        cfg_conflict.plugins.insert(
            "planner-beta".to_string(),
            install_test_sync_plan_plugin(
                &root_conflict,
                "planner-beta",
                r#"{"casEncoding":"identity"}"#,
                None,
            ),
        );

        let err = sync_to_runner(&transport, &root_conflict, &cfg_conflict, 0.4, None)
            .await
            .expect_err("双插件 casEncoding 冲突必须报错");
        match &err.failure {
            SyncFailure::PlanFailed(msg) => {
                assert!(msg.contains("planner-alpha"), "冲突报错必须点名第一个插件: {msg}");
                assert!(msg.contains("planner-beta"), "冲突报错必须点名第二个插件: {msg}");
                assert!(msg.contains("casEncoding"), "冲突报错必须指明冲突字段名 casEncoding: {msg}");
            }
            other => panic!("期望 SyncFailure::PlanFailed，实际: {other:?}"),
        }
        assert_eq!(net_calls.load(Ordering::SeqCst), 0, "多插件冲突报错时必须 0 字节进网络");
        let _ = std::fs::remove_dir_all(&root_conflict);
    }

    /// 1.6 FPP v1 与未声明 `sync.plan` 的 FPP v2 插件 0 额外子进程调用。
    #[tokio::test]
    async fn sync_plan_1_6_v1_and_non_sync_plan_v2_incur_zero_extra_subprocess_calls() {
        let root = temp_dir("sync-plan-1-6-zero-subprocess");
        let cache_base = root.join(".test-plugin-cache");
        let log_file = root.join(".forge/plugin-invocations.log");
        std::fs::create_dir_all(root.join(".forge/plugins/v1-git-like")).unwrap();
        std::fs::create_dir_all(root.join(".forge/plugins/v2-guard-only")).unwrap();

        // 1) FPP v1 插件（manifest 返回 exit 2）
        let v1_script = root.join(".forge/plugins/v1-git-like/plugin.sh");
        std::fs::write(
            &v1_script,
            format!(
                "#!/bin/sh\nprintf 'v1:%s\\n' \"$*\" >> '{}'\nif [ \"$1\" = \"manifest\" ]; then exit 2; fi\ncat >/dev/null\nprintf '%s\\n' '{{\"protocolVersion\":1,\"shims\":[]}}'\n",
                log_file.display()
            ),
        )
        .unwrap();

        // 2) 未声明 sync.plan 的 FPP v2 插件（仅声明 route.guard）
        let v2_script = root.join(".forge/plugins/v2-guard-only/plugin.sh");
        std::fs::write(
            &v2_script,
            format!(
                "#!/bin/sh\nprintf 'v2:%s\\n' \"$*\" >> '{}'\nif [ \"$1\" = \"manifest\" ]; then\n  printf '%s\\n' '{{\"protocolVersion\":2,\"name\":\"v2-guard-only\",\"version\":\"0.1.0\",\"capabilities\":[\"route.guard\"],\"actions\":[],\"tools\":[]}}'\n  exit 0\nfi\nexit 99\n",
                log_file.display()
            ),
        )
        .unwrap();

        let mut cfg = project();
        cfg.plugins.insert(
            "v1-git-like".to_string(),
            crate::config::project::PluginConfigEntry {
                enabled: true,
                version: None,
                source: crate::config::project::PluginSource::Workspace,
                command: Some(vec![
                    "sh".to_string(),
                    ".forge/plugins/v1-git-like/plugin.sh".to_string(),
                ]),
                options: Default::default(),
            },
        );
        cfg.plugins.insert(
            "v2-guard-only".to_string(),
            crate::config::project::PluginConfigEntry {
                enabled: true,
                version: None,
                source: crate::config::project::PluginSource::Workspace,
                command: Some(vec![
                    "sh".to_string(),
                    ".forge/plugins/v2-guard-only/plugin.sh".to_string(),
                ]),
                options: Default::default(),
            },
        );

        // 首次调用：仅完成一次性协议探测并写入缓存，绝不调用 `collect` 或 `invoke sync.plan`
        let first_plan = crate::plugins::run_sync_plans_with_cache(
            &root,
            &cfg,
            &cache_base,
            "0.32.0",
            Some("demo-task"),
            None,
            &[],
            None,
        )
        .await
        .expect("FPP v1 与无 sync.plan 的 FPP v2 插件应无感跳过");
        assert_eq!(first_plan, crate::plugins::EffectiveSyncPlan::default());

        let cold_log = std::fs::read_to_string(&log_file).unwrap_or_default();
        let cold_lines: Vec<&str> = cold_log.lines().collect();
        assert_eq!(
            cold_lines,
            vec!["v1:manifest", "v2:manifest"],
            "冷探测期绝不得调用 collect 或 invoke sync.plan，实际: {cold_lines:?}"
        );

        // 缓存热态下再次执行 sync.plan（以及紧接的 shim.collect）：
        // - run_sync_plans_with_cache 必须严格 0 次子进程调用；
        // - collect_enabled_plugins_with_cache 复用已缓存协议，仅对 v1-git-like 执行 1 次 collect，0 次重复 manifest！
        std::fs::write(&log_file, "").unwrap();
        let warm_plan = crate::plugins::run_sync_plans_with_cache(
            &root,
            &cfg,
            &cache_base,
            "0.32.0",
            Some("demo-task"),
            None,
            &[],
            None,
        )
        .await
        .unwrap();
        assert_eq!(warm_plan, crate::plugins::EffectiveSyncPlan::default());
        let after_warm_plan = std::fs::read_to_string(&log_file).unwrap_or_default();
        assert!(
            after_warm_plan.is_empty(),
            "已探测缓存的 FPP v1 与无 sync.plan 的 FPP v2 插件在 sync.plan 阶段必须严格 0 子进程调用，实际: {after_warm_plan:?}"
        );

        let _ = crate::plugins::collect_enabled_plugins_with_cache(
            &root,
            &cfg,
            &cache_base,
            "0.32.0",
            Some("demo-task"),
            None,
            None,
        )
        .await
        .unwrap();
        let after_collect = std::fs::read_to_string(&log_file).unwrap_or_default();
        assert_eq!(
            after_collect.lines().collect::<Vec<_>>(),
            vec!["v1:collect"],
            "后续 shim.collect 直接复用探测缓存，全程 0 额外子进程调用"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
