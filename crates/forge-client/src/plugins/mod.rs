//! Forge 开放插件扩展宿主（FPP v2，向后兼容 47 号 FPP v1，docs/design/48 §四）。
//!
//! 子模块划分：
//! - [`source`]：三级插件来源解析（`FORGE_PLUGIN_PATH` 覆盖与 `ReportMeta.pluginOverride` 打标 /
//!   `source = "workspace"` 机械路径锁定 `project_root` / `source = "manager"` 双层 SHA-256 缓存）；
//! - [`manifest`]：`manifest` 握手探测、`meta.json`/`.probe-cache/` 缓存、存量 FPP v1 `exit 2` 自动降级、
//!   `minClientVersion` 第二道版本门禁与 Capability 分级超时天花板；
//! - [`schema`]：内置轻量 JSON Schema 校验器（零第三方依赖）；
//! - [`invoke`]：统一凭据环境变量遮蔽、`stderr` 按行实时流式透传（人类 + NDJSON）、
//!   六大 Capability 强类型执行器与 `deliverables.json` 路径守卫。

pub mod invoke;
pub mod manifest;
pub mod schema;
pub mod source;

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use forge_proto::plugin_runtime::PluginRuntimeWire;

use crate::cli::output::Emitter;
use crate::config::SyncEngineMode;
use crate::config::project::{HookSpec, PluginConfigEntry, ProjectConfig, TaskConfig};
use crate::hooks::context::ArtifactRef;
use crate::sync::manifest::{LocalEntry, LocalManifest};

pub use invoke::{
    ArtifactProcessRequest, ArtifactProcessResponse, DeliverableInput, DeliverablesDocument,
    DirectoryCachePolicy, FORGE_PLUGIN_CONTEXT_FILE_ENV, InvokeError, InvokeStreamCtx,
    MAX_PLUGIN_STDERR_BYTES, MAX_PLUGIN_STDOUT_BYTES, PLUGIN_EXEC_TIMEOUT, PluginCasEncoding,
    RouteGuardDecision, RouteGuardRequest, RouteGuardResponse, SyncAuditDecision, SyncAuditRequest,
    SyncAuditResponse, SyncAuditViolation, SyncPlanRequest, SyncPlanResponse, VerifiedDeliverable,
    apply_sanitized_plugin_env, execute_plugin_collect, find_latest_deliverables_file,
    run_cli_tool, verify_and_write_deliverables,
};
pub use manifest::{
    PluginCapability, PluginManifest, PluginProtocol, PluginToolDecl, probe_or_load_protocol,
    probe_or_load_protocol_with_options,
};
pub use schema::validate_options_against_schema;
pub use source::{
    FORGE_PLUGIN_PATH_ENV, ResolvedPluginExec, ResolvedPluginSource, ensure_plugin_binary,
    plugin_executable_filename, resolve_plugin_exec,
};

/// 已加载并完成协议探测（与 `minClientVersion` 校验）的单个启用插件句柄。
#[derive(Debug, Clone)]
pub struct LoadedPlugin {
    pub name: String,
    pub entry: PluginConfigEntry,
    pub exec: ResolvedPluginExec,
    pub protocol: PluginProtocol,
    pub from_cache: bool,
}

impl LoadedPlugin {
    pub fn effective_options(
        &self,
        variant_plugins: Option<&BTreeMap<String, BTreeMap<String, serde_json::Value>>>,
    ) -> BTreeMap<String, serde_json::Value> {
        let ov = variant_plugins.and_then(|m| m.get(&self.name));
        self.entry.effective_options(ov)
    }

    /// 按插件 `manifest.optionsSchema` 校验生效 `options`（FPP v1 或未声明 `optionsSchema` 时跳过）。
    pub fn validate_options(
        &self,
        variant_plugins: Option<&BTreeMap<String, BTreeMap<String, serde_json::Value>>>,
    ) -> Vec<String> {
        let Some(manifest) = self.protocol.manifest() else {
            return Vec::new();
        };
        let Some(schema) = manifest.options_schema.as_ref() else {
            return Vec::new();
        };
        let eff = self.effective_options(variant_plugins);
        validate_options_against_schema(&eff, schema)
    }
}

/// 加载工程内所有 `enabled = true` 的插件（解析来源 → 探测/读取缓存协议 → 校验 `minClientVersion`）。
/// `offline_only = true` 时（`--dry-run` / 只读离线校验）对尚未缓存的 Manager 插件跳过而不发网络请求。
pub async fn load_enabled_plugins_with_cache(
    project_root: &Path,
    project: &ProjectConfig,
    cache_base: &Path,
    current_forge_version: &str,
    offline_only: bool,
) -> Result<Vec<LoadedPlugin>> {
    let enabled: Vec<(&String, &PluginConfigEntry)> = project
        .plugins
        .iter()
        .filter(|(_, entry)| entry.enabled)
        .collect();
    if enabled.is_empty() {
        return Ok(Vec::new());
    }

    let mut loaded = Vec::with_capacity(enabled.len());
    for (name, entry) in enabled {
        let Some(exec) =
            resolve_plugin_exec(project_root, project, cache_base, name, entry, offline_only)
                .await?
        else {
            continue;
        };
        let (protocol, from_cache) = probe_or_load_protocol_with_options(
            name,
            project_root,
            cache_base,
            &exec,
            current_forge_version,
            !offline_only,
        )
        .await?;
        loaded.push(LoadedPlugin {
            name: name.clone(),
            entry: entry.clone(),
            exec,
            protocol,
            from_cache,
        });
    }
    Ok(loaded)
}

pub async fn load_enabled_plugins(
    project_root: &Path,
    project: &ProjectConfig,
    offline_only: bool,
) -> Result<Vec<LoadedPlugin>> {
    let cache_base = crate::config::forge_home()?.join("plugins");
    load_enabled_plugins_with_cache(
        project_root,
        project,
        &cache_base,
        env!("FORGE_VERSION"),
        offline_only,
    )
    .await
}

/// 加载单个指定名称的已启用插件。
pub async fn load_named_plugin(
    project_root: &Path,
    project: &ProjectConfig,
    plugin_name: &str,
    offline_only: bool,
) -> Result<LoadedPlugin> {
    let Some(entry) = project.plugins.get(plugin_name) else {
        bail!("当前工程 `.forge/config.toml` 未配置插件 `[plugins.{plugin_name}]`");
    };
    if !entry.enabled {
        bail!("插件 `{plugin_name}` 在 `.forge/config.toml` 中未启用（enabled = false）");
    }
    let cache_base = crate::config::forge_home()?.join("plugins");
    let Some(exec) = resolve_plugin_exec(
        project_root,
        project,
        &cache_base,
        plugin_name,
        entry,
        offline_only,
    )
    .await?
    else {
        bail!("插件 `{plugin_name}` 尚未下载到本地缓存，且当前处于离线模式");
    };
    let (protocol, from_cache) = probe_or_load_protocol_with_options(
        plugin_name,
        project_root,
        &cache_base,
        &exec,
        env!("FORGE_VERSION"),
        !offline_only,
    )
    .await?;
    Ok(LoadedPlugin {
        name: plugin_name.to_string(),
        entry: entry.clone(),
        exec,
        protocol,
        from_cache,
    })
}

/// 离线 / 运行前强校验（docs/design/48 §4.2）：
/// 1. 所有已加载插件满足 `manifest.minClientVersion` 与 `optionsSchema`（含变体级浅覆盖合并后）；
/// 2. 所有引用 `HookSpec.plugin` 的条目，检查：
///    - 插件在 `[plugins.<name>]` 中存在且 `enabled = true`；
///    - 若插件已本地加载：必须为 FPP v2 且声明 `artifact.process`；
///    - 若 `HookSpec` 声明了 `action` 且 `manifest.actions` 非空：必须满足 `action ∈ manifest.actions`。
pub fn validate_loaded_plugins_and_hooks(
    project: &ProjectConfig,
    loaded: &[LoadedPlugin],
    hooks: &[HookSpec],
    variant_plugins: Option<&BTreeMap<String, BTreeMap<String, serde_json::Value>>>,
    scope_label: &str,
) -> Result<()> {
    let by_name: BTreeMap<&str, &LoadedPlugin> =
        loaded.iter().map(|p| (p.name.as_str(), p)).collect();

    // 1. 校验每个已加载插件的 optionsSchema
    for plugin in loaded {
        let errs = plugin.validate_options(variant_plugins);
        if !errs.is_empty() {
            bail!(
                "插件 `{}`（{scope_label}）配置未通过 optionsSchema 校验：\n  - {}",
                plugin.name,
                errs.join("\n  - ")
            );
        }
    }

    // 2. 校验所有 plugin 形态的 HookSpec（action 合法性 + 能力声明）
    for hook in hooks {
        let Some(plugin_name) = hook.plugin.as_deref() else {
            continue;
        };
        let Some(entry) = project.plugins.get(plugin_name) else {
            bail!(
                "{scope_label} 的 client.after 引用了未配置的插件 `{plugin_name}`（请在 .forge/config.toml 中添加 [plugins.{plugin_name}]）"
            );
        };
        if !entry.enabled {
            bail!("{scope_label} 的 client.after 引用了未启用的插件 `{plugin_name}`（enabled = false）");
        }
        if let Some(plugin) = by_name.get(plugin_name) {
            let Some(manifest) = plugin.protocol.manifest() else {
                bail!(
                    "{scope_label} 的 client.after 引用了插件 `{plugin_name}`，但该插件仅支持 FPP v1（无 artifact.process 能力）"
                );
            };
            if !manifest.supports(PluginCapability::ArtifactProcess) {
                bail!(
                    "{scope_label} 的 client.after 引用了插件 `{plugin_name}`，但该插件 manifest 未声明 `artifact.process` 能力"
                );
            }
            if let Some(action) = hook.action.as_deref()
                && !manifest.actions.is_empty()
                && !manifest.actions.iter().any(|a| a == action)
            {
                bail!(
                    "{scope_label} 的 client.after 指定了未知 action `{action}`（插件 `{plugin_name}` 允许的 actions: {}）",
                    manifest.actions.join(", ")
                );
            }
        }
    }
    Ok(())
}

/// 变体级插件选项浅覆盖映射（`plugin_name -> (option_key -> value)`）。
pub type VariantPluginOptionsMap = BTreeMap<String, BTreeMap<String, serde_json::Value>>;

/// 供离线 `--dry-run` 插件校验使用的单个候选目标视图。
pub struct OfflineTaskCandidate<'a> {
    pub variant_name: Option<&'a str>,
    pub config: &'a TaskConfig,
    pub variant_plugins: &'a VariantPluginOptionsMap,
}

/// 供 `forge run --task --dry-run` 调用的离线全校验入口（不发任何网络请求）。
pub async fn validate_task_plugins_offline(
    project_root: &Path,
    project: &ProjectConfig,
    task_label: &str,
    candidates: &[OfflineTaskCandidate<'_>],
) -> Result<()> {
    let has_any_enabled = project.plugins.values().any(|p| p.enabled);
    let has_any_plugin_hook = candidates
        .iter()
        .any(|c| c.config.hooks.iter().any(|h| h.plugin.is_some()));
    if !has_any_enabled && !has_any_plugin_hook {
        return Ok(());
    }

    let loaded = load_enabled_plugins(project_root, project, true).await?;
    for cand in candidates {
        let scope = match cand.variant_name {
            Some(v) => format!("task `{task_label}` variant `{v}`"),
            None => format!("task `{task_label}`"),
        };
        validate_loaded_plugins_and_hooks(
            project,
            &loaded,
            &cand.config.hooks,
            Some(cand.variant_plugins),
            &scope,
        )?;
    }
    Ok(())
}

// ── Capability 1：shim.collect（兼容 FPP v1 与 FPP v2）────────────────────────

/// 准备并并发执行工程 `.forge/config.toml` 中所有具备 `shim.collect` 能力的启用插件。
/// - FPP v1 插件（如 `forge-plugin-git`）：沿用 `<bin> collect`；
/// - FPP v2 插件：仅当 `manifest.capabilities` 包含 `shim.collect` 时调用 `invoke shim.collect`；
///   不含 `shim.collect` 的纯本机业务插件（如 `my-plugin`）自动跳过，绝不报错。
pub async fn collect_enabled_plugins(
    project_root: &Path,
    project: &ProjectConfig,
) -> Result<Option<PluginRuntimeWire>> {
    collect_enabled_plugins_for_context(project_root, project, None, None, None).await
}

pub async fn collect_enabled_plugins_for_context(
    project_root: &Path,
    project: &ProjectConfig,
    task_name: Option<&str>,
    variant_name: Option<&str>,
    variant_plugins: Option<&BTreeMap<String, BTreeMap<String, serde_json::Value>>>,
) -> Result<Option<PluginRuntimeWire>> {
    let cache_base = crate::config::forge_home()?.join("plugins");
    collect_enabled_plugins_with_cache(
        project_root,
        project,
        &cache_base,
        env!("FORGE_VERSION"),
        task_name,
        variant_name,
        variant_plugins,
    )
    .await
}

pub async fn collect_enabled_plugins_with_cache(
    project_root: &Path,
    project: &ProjectConfig,
    cache_base: &Path,
    current_forge_version: &str,
    task_name: Option<&str>,
    variant_name: Option<&str>,
    variant_plugins: Option<&BTreeMap<String, BTreeMap<String, serde_json::Value>>>,
) -> Result<Option<PluginRuntimeWire>> {
    let loaded = load_enabled_plugins_with_cache(
        project_root,
        project,
        cache_base,
        current_forge_version,
        false,
    )
    .await?;
    if loaded.is_empty() {
        return Ok(None);
    }

    let collectors: Vec<LoadedPlugin> = loaded
        .into_iter()
        .filter(|p| p.protocol.supports(PluginCapability::ShimCollect))
        .collect();
    if collectors.is_empty() {
        return Ok(None);
    }

    let futs = collectors.into_iter().map(|plugin| async move {
        let opts = plugin.effective_options(variant_plugins);
        let errs = plugin.validate_options(variant_plugins);
        if !errs.is_empty() {
            bail!(
                "插件 `{}` 配置未通过 optionsSchema 校验：{}",
                plugin.name,
                errs.join("; ")
            );
        }
        match &plugin.protocol {
            PluginProtocol::V1 => {
                invoke::execute_plugin_collect_with_args(
                    &plugin.exec.program,
                    &plugin.exec.base_args,
                    &plugin.name,
                    project_root,
                    &opts,
                )
                .await
            }
            PluginProtocol::V2(manifest) => {
                let req = invoke::ShimCollectRequest {
                    protocol_version: 2,
                    plugin_name: &plugin.name,
                    project_root: &project_root.to_string_lossy(),
                    task_name,
                    variant_name,
                    options: &opts,
                };
                let resp: invoke::ShimCollectResponse = invoke::invoke_v2_capability(
                    &plugin.name,
                    &plugin.exec,
                    manifest,
                    PluginCapability::ShimCollect,
                    project_root,
                    &req,
                    InvokeStreamCtx::default(),
                )
                .await
                .map_err(|e| match e {
                    InvokeError::Canceled => anyhow!("插件 `{}` shim.collect 已取消", plugin.name),
                    InvokeError::Failed(err) => err,
                })?;
                Ok(resp.shims)
            }
        }
    });

    let results = futures_util::future::try_join_all(futs).await?;
    let mut merged_shims = Vec::new();
    let mut seen_commands = HashSet::new();
    for plugin_shims in results {
        for snap in plugin_shims {
            if !snap.is_well_formed() {
                bail!("插件返回了非法的虚拟化命令名: `{}`", snap.command);
            }
            if !seen_commands.insert(snap.command.clone()) {
                bail!(
                    "多个启用插件同时声明虚拟化同一命令 `{}`，存在冲突",
                    snap.command
                );
            }
            merged_shims.push(snap);
        }
    }

    if merged_shims.is_empty() {
        return Ok(None);
    }
    Ok(Some(PluginRuntimeWire {
        active: true,
        shims: merged_shims,
    }))
}

// ── Capability 2：route.guard（三态惰性选路守卫）──────────────────────────────

/// `route.guard` 对单个候选变体的聚合裁决。
#[derive(Debug, Clone)]
pub enum RouteGuardVerdict {
    Allow {
        warnings: Vec<(String, String)>,
    },
    SkipVariant {
        plugin_name: String,
        reason: String,
        warnings: Vec<(String, String)>,
    },
    Abort {
        plugin_name: String,
        reason: String,
        warnings: Vec<(String, String)>,
    },
}

/// 逐个运行声明了 `route.guard` 的 FPP v2 插件：
/// - 任一返回 `abort` 立即短路返回 `Abort`；
/// - 任一返回 `skip_variant` 立即短路返回 `SkipVariant`；
/// - 全部 `allow` 时汇总所有 `warnings` 返回 `Allow`。
#[allow(clippy::too_many_arguments)]
pub async fn run_route_guards(
    loaded: &[LoadedPlugin],
    project_root: &Path,
    task_name: &str,
    variant_name: Option<&str>,
    explicit_variant: bool,
    candidate_tags: &[String],
    variant_plugins: Option<&BTreeMap<String, BTreeMap<String, serde_json::Value>>>,
    emitter: Option<Emitter>,
) -> Result<RouteGuardVerdict> {
    let mut warnings: Vec<(String, String)> = Vec::new();
    for plugin in loaded {
        let Some(manifest) = plugin.protocol.manifest() else {
            continue;
        };
        if !manifest.supports(PluginCapability::RouteGuard) {
            continue;
        }
        let errs = plugin.validate_options(variant_plugins);
        if !errs.is_empty() {
            bail!(
                "插件 `{}` 配置未通过 optionsSchema 校验：\n  - {}",
                plugin.name,
                errs.join("\n  - ")
            );
        }
        let opts = plugin.effective_options(variant_plugins);
        let req = RouteGuardRequest {
            protocol_version: 2,
            plugin_name: &plugin.name,
            project_root: &project_root.to_string_lossy(),
            task_name,
            variant_name,
            explicit_variant,
            candidate_tags,
            options: &opts,
        };
        let resp: RouteGuardResponse = invoke::invoke_v2_capability(
            &plugin.name,
            &plugin.exec,
            manifest,
            PluginCapability::RouteGuard,
            project_root,
            &req,
            InvokeStreamCtx {
                emitter,
                job_id: None,
                override_timeout_secs: None,
                cancel: None,
            },
        )
        .await
        .map_err(|e| match e {
            InvokeError::Canceled => anyhow!("插件 `{}` route.guard 已取消", plugin.name),
            InvokeError::Failed(err) => err,
        })?;

        for w in resp.warnings {
            warnings.push((plugin.name.clone(), w));
        }

        match resp.decision {
            RouteGuardDecision::Allow => {}
            RouteGuardDecision::SkipVariant => {
                let reason = resp
                    .reason
                    .unwrap_or_else(|| "route.guard 判定当前变体不适配".to_string());
                return Ok(RouteGuardVerdict::SkipVariant {
                    plugin_name: plugin.name.clone(),
                    reason,
                    warnings,
                });
            }
            RouteGuardDecision::Abort => {
                let reason = resp
                    .reason
                    .unwrap_or_else(|| "route.guard 检出工程本地状态硬错误".to_string());
                return Ok(RouteGuardVerdict::Abort {
                    plugin_name: plugin.name.clone(),
                    reason,
                    warnings,
                });
            }
        }
    }
    Ok(RouteGuardVerdict::Allow { warnings })
}

// ── Capability 2.5：sync.plan（同步前排除规则与传输策略规划）──────────────────

/// 经宿主三大不变量校验并聚合后的本次同步有效规划（docs/design/48 §4.1）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffectiveSyncPlan {
    /// 保序去重后的新增排除 glob（只增不减，绝不删改工程原 `sync.exclude`）。
    pub extra_excludes: Vec<String>,
    /// 可选同步引擎覆盖（`"auto" | "cas"`）。
    pub sync_engine: Option<SyncEngineMode>,
    /// 可选 CAS `UploadBlobs` wire 编码覆盖（`"zstd" | "identity"`）。
    pub cas_encoding: Option<PluginCasEncoding>,
    /// 可选 CAS `zstd` 压缩级别（严格受宿主 CPU 护栏约束于 `1..=3`）。
    pub zstd_level: Option<i32>,
    /// 可选目录级依赖缓存策略（`"auto" | "disabled"`）。
    pub directory_cache: Option<DirectoryCachePolicy>,
    /// 插件附带的用户可见说明列表 `(plugin_name, note)`。
    pub notes: Vec<(String, String)>,
}

impl EffectiveSyncPlan {
    /// 是否需要对 `ProjectConfig` 做局部覆盖（无新增排除规则且无 `sync_engine` 覆盖时可零克隆复用原引用）。
    pub fn has_project_overrides(&self) -> bool {
        !self.extra_excludes.is_empty() || self.sync_engine.is_some()
    }

    /// 将 `sync.plan` 规划只增不减地应用到局部 `ProjectConfig` 副本：
    /// - 幂等保序追加 `extra_excludes`（绝不删除或重排原 `sync.exclude` 与 `MANDATORY_SYNC_EXCLUDES`）；
    /// - 若插件指定了 `sync_engine` 则覆盖 `effective.sync_engine`。
    pub fn apply_to_project(&self, base: &ProjectConfig) -> ProjectConfig {
        let mut effective = base.clone();
        for pattern in &self.extra_excludes {
            if !effective.sync.exclude.iter().any(|existing| existing == pattern) {
                effective.sync.exclude.push(pattern.clone());
            }
        }
        if let Some(engine) = self.sync_engine {
            effective.sync_engine = Some(engine);
        }
        effective
    }

    /// 导出传给 `sync/cas.rs` 的生效 `UploadBlobs` 编码参数。
    pub fn cas_upload_encoding(&self) -> crate::sync::cas::CasUploadEncoding {
        let default_enc = crate::sync::cas::CasUploadEncoding::default();
        crate::sync::cas::CasUploadEncoding {
            wire: self
                .cas_encoding
                .map(PluginCasEncoding::into_wire)
                .unwrap_or(default_enc.wire),
            zstd_level: self.zstd_level.unwrap_or(default_enc.zstd_level),
        }
    }
}

fn format_sync_engine_mode(mode: SyncEngineMode) -> &'static str {
    match mode {
        SyncEngineMode::Auto => "auto",
        SyncEngineMode::Cas => "cas",
    }
}

fn merge_plan_singleton<T: Copy + PartialEq>(
    slot: &mut Option<(String, T)>,
    incoming: Option<T>,
    plugin_name: &str,
    field_name: &str,
    fmt_val: impl Fn(T) -> String,
) -> Result<()> {
    let Some(val) = incoming else {
        return Ok(());
    };
    if let Some((prev_plugin, prev_val)) = slot.as_ref() {
        if *prev_val != val {
            bail!(
                "多个启用插件在 sync.plan 中对字段 `{field_name}` 返回了冲突配置：插件 `{prev_plugin}` 指定 `{}`，插件 `{plugin_name}` 指定 `{}`",
                fmt_val(*prev_val),
                fmt_val(val)
            );
        }
        return Ok(());
    }
    *slot = Some((plugin_name.to_string(), val));
    Ok(())
}

/// 依次调用工程内所有 `enabled = true` 且声明 `sync.plan` 的 FPP v2 插件并聚合规划。
/// - FPP v1 插件与未声明 `sync.plan` 的 FPP v2 插件绝不触发 `invoke sync.plan` 子进程；
/// - 强校验 `optionsSchema`、glob 语法合法性、`zstdLevel ∈ 1..=3` 以及多插件单值字段无冲突。
pub async fn run_sync_plans_for_context(
    project_root: &Path,
    project: &ProjectConfig,
    task_name: Option<&str>,
    variant_name: Option<&str>,
    target_tags: &[String],
    variant_plugins: Option<&BTreeMap<String, BTreeMap<String, serde_json::Value>>>,
) -> Result<EffectiveSyncPlan> {
    let has_enabled = project.plugins.values().any(|p| p.enabled);
    if !has_enabled {
        return Ok(EffectiveSyncPlan::default());
    }
    let cache_base = crate::config::forge_home()?.join("plugins");
    run_sync_plans_with_cache(
        project_root,
        project,
        &cache_base,
        env!("FORGE_VERSION"),
        task_name,
        variant_name,
        target_tags,
        variant_plugins,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn run_sync_plans_with_cache(
    project_root: &Path,
    project: &ProjectConfig,
    cache_base: &Path,
    current_forge_version: &str,
    task_name: Option<&str>,
    variant_name: Option<&str>,
    target_tags: &[String],
    variant_plugins: Option<&BTreeMap<String, BTreeMap<String, serde_json::Value>>>,
) -> Result<EffectiveSyncPlan> {
    let has_enabled = project.plugins.values().any(|p| p.enabled);
    if !has_enabled {
        return Ok(EffectiveSyncPlan::default());
    }

    let loaded = load_enabled_plugins_with_cache(
        project_root,
        project,
        cache_base,
        current_forge_version,
        false,
    )
    .await?;
    let planners: Vec<&LoadedPlugin> = loaded
        .iter()
        .filter(|p| p.protocol.supports(PluginCapability::SyncPlan))
        .collect();
    if planners.is_empty() {
        return Ok(EffectiveSyncPlan::default());
    }

    let mut extra_excludes = Vec::new();
    let mut seen_excludes = HashSet::new();
    let mut sync_engine_slot: Option<(String, SyncEngineMode)> = None;
    let mut cas_encoding_slot: Option<(String, PluginCasEncoding)> = None;
    let mut zstd_level_slot: Option<(String, i32)> = None;
    let mut directory_cache_slot: Option<(String, DirectoryCachePolicy)> = None;
    let mut notes: Vec<(String, String)> = Vec::new();

    for plugin in planners {
        let Some(manifest_meta) = plugin.protocol.manifest() else {
            continue;
        };
        let errs = plugin.validate_options(variant_plugins);
        if !errs.is_empty() {
            bail!(
                "插件 `{}` 配置未通过 optionsSchema 校验：\n  - {}",
                plugin.name,
                errs.join("\n  - ")
            );
        }
        let opts = plugin.effective_options(variant_plugins);
        let req = SyncPlanRequest {
            protocol_version: 2,
            plugin_name: &plugin.name,
            project_root: &project_root.to_string_lossy(),
            task_name,
            variant_name,
            target_tags,
            options: &opts,
        };
        let resp: SyncPlanResponse = invoke::invoke_v2_capability(
            &plugin.name,
            &plugin.exec,
            manifest_meta,
            PluginCapability::SyncPlan,
            project_root,
            &req,
            InvokeStreamCtx::default(),
        )
        .await
        .map_err(|e| match e {
            InvokeError::Canceled => anyhow!("插件 `{}` sync.plan 已取消", plugin.name),
            InvokeError::Failed(err) => err,
        })?;

        // 不变量 1（只增不减 + glob 强校验）：每条非空且通过 globset::Glob::new 校验，保序去重
        for rule in resp.extra_excludes {
            if rule.trim().is_empty() {
                bail!(
                    "插件 `{}` 在 sync.plan 中返回了空的 extraExcludes 规则",
                    plugin.name
                );
            }
            if let Err(err) = globset::Glob::new(&rule) {
                bail!(
                    "插件 `{}` 在 sync.plan 中返回了非法 glob 规则 `{rule}`：{err}",
                    plugin.name
                );
            }
            if seen_excludes.insert(rule.clone()) {
                extra_excludes.push(rule);
            }
        }

        // 不变量 2（CPU 护栏）：zstdLevel 必须严格位于 1..=3
        if let Some(lvl) = resp.zstd_level
            && !(1..=3).contains(&lvl)
        {
            bail!(
                "插件 `{}` 在 sync.plan 中返回了越界的 zstdLevel={lvl}（仅允许 1..=3）",
                plugin.name
            );
        }

        // 不变量 3（多插件冲突显式报错）：单值策略不同 Some 值立即报错点名两个插件与字段名
        merge_plan_singleton(
            &mut sync_engine_slot,
            resp.sync_engine,
            &plugin.name,
            "syncEngine",
            |v| format_sync_engine_mode(v).to_string(),
        )?;
        merge_plan_singleton(
            &mut cas_encoding_slot,
            resp.cas_encoding,
            &plugin.name,
            "casEncoding",
            |v| v.as_str().to_string(),
        )?;
        merge_plan_singleton(
            &mut zstd_level_slot,
            resp.zstd_level,
            &plugin.name,
            "zstdLevel",
            |v| v.to_string(),
        )?;
        merge_plan_singleton(
            &mut directory_cache_slot,
            resp.directory_cache,
            &plugin.name,
            "directoryCache",
            |v| v.as_str().to_string(),
        )?;

        for note in resp.notes {
            let trimmed = note.trim();
            if !trimmed.is_empty() {
                notes.push((plugin.name.clone(), trimmed.to_string()));
            }
        }
    }

    Ok(EffectiveSyncPlan {
        extra_excludes,
        sync_engine: sync_engine_slot.map(|(_, v)| v),
        cas_encoding: cas_encoding_slot.map(|(_, v)| v),
        zstd_level: zstd_level_slot.map(|(_, v)| v),
        directory_cache: directory_cache_slot.map(|(_, v)| v),
        notes,
    })
}

// ── Capability 3：sync.audit（公共双入口 0 字节防泄漏审计门禁）──────────────────

/// `sync.audit` 公共审计门禁：供 `sync/orchestrate.rs::sync_inline` 与 `daemon/server.rs::sync_now` 共用。
///
/// 将 `LocalManifest` 全部条目（及可选额外路径，如 `sync_via_git` 的 `HEAD` 跟踪文件集合）
/// 写出为只读临时清单文件（每行 `<kind>\t<size>\t<relPath>`），依次提交给所有声明 `sync.audit` 的
/// FPP v2 插件；任一返回 `deny` 立即返回 `Err(SyncAuditDenied)`，保证 0 字节源码进入网络。
#[derive(Debug, Clone)]
pub struct SyncAuditDenied {
    pub plugin_name: String,
    pub violations: Vec<SyncAuditViolation>,
}

impl std::fmt::Display for SyncAuditDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(
            f,
            "同步安全审计被插件 `{}` 拦截（共 {} 项违规，已中止上传，源码 0 字节进网络）：",
            self.plugin_name,
            self.violations.len()
        )?;
        for v in &self.violations {
            if let Some(rule) = v.rule.as_deref() {
                writeln!(f, "  - [{}] {}：{}", rule, v.path, v.reason)?;
            } else {
                writeln!(f, "  - {}：{}", v.path, v.reason)?;
            }
        }
        Ok(())
    }
}

impl std::error::Error for SyncAuditDenied {}

/// 检查当前工程是否有任意已启用插件声明了 `sync.audit` 能力，若有则对给定清单执行审计。
/// `extra_git_tracked_paths`：当同步可能触发 `sync_via_git` 时，将本地 `git ls-tree -r --name-only HEAD`
/// 得到的跟踪路径集合一并并入审计清单，防止已 commit 入 HEAD 的敏感文件经 git-bundle 绕过排除规则泄漏。
pub async fn run_sync_audits_for_manifest(
    project_root: &Path,
    project: &ProjectConfig,
    manifest: &LocalManifest,
    extra_git_tracked_paths: &[String],
    task_name: Option<&str>,
    variant_name: Option<&str>,
    variant_plugins: Option<&BTreeMap<String, BTreeMap<String, serde_json::Value>>>,
) -> Result<()> {
    let has_enabled = project.plugins.values().any(|p| p.enabled);
    if !has_enabled {
        return Ok(());
    }

    let loaded = load_enabled_plugins(project_root, project, false).await?;
    let auditors: Vec<&LoadedPlugin> = loaded
        .iter()
        .filter(|p| p.protocol.supports(PluginCapability::SyncAudit))
        .collect();
    if auditors.is_empty() {
        return Ok(());
    }

    // 构造只读临时清单文件：每行 `<kind>\t<size>\t<relPath>`（去重排序，保证确定性）
    let mut lines = Vec::with_capacity(manifest.entries.len() + extra_git_tracked_paths.len());
    let mut seen_paths = HashSet::with_capacity(manifest.entries.len());
    for (rel, entry) in &manifest.entries {
        seen_paths.insert(rel.as_str());
        match entry {
            LocalEntry::File { size, .. } => lines.push(format!("file\t{size}\t{rel}")),
            LocalEntry::Symlink { .. } => lines.push(format!("symlink\t0\t{rel}")),
        }
    }
    for git_rel in extra_git_tracked_paths {
        if seen_paths.insert(git_rel.as_str()) {
            lines.push(format!("git_tracked\t0\t{git_rel}"));
        }
    }
    lines.sort();

    let manifest_file = std::env::temp_dir().join(format!(
        "forge-sync-audit-manifest-{}-{}.tsv",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::write(&manifest_file, lines.join("\n"))
        .with_context(|| format!("写入 sync.audit 临时清单文件失败: {}", manifest_file.display()))?;

    struct TempCleanup(PathBuf);
    impl Drop for TempCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _cleanup = TempCleanup(manifest_file.clone());

    let manifest_file_str = manifest_file.display().to_string();
    for plugin in auditors {
        let Some(manifest_meta) = plugin.protocol.manifest() else {
            continue;
        };
        let errs = plugin.validate_options(variant_plugins);
        if !errs.is_empty() {
            bail!(
                "插件 `{}` 配置未通过 optionsSchema 校验：\n  - {}",
                plugin.name,
                errs.join("\n  - ")
            );
        }
        let opts = plugin.effective_options(variant_plugins);
        let req = SyncAuditRequest {
            protocol_version: 2,
            plugin_name: &plugin.name,
            project_root: &project_root.to_string_lossy(),
            task_name,
            variant_name,
            manifest_paths_file: &manifest_file_str,
            options: &opts,
        };
        let resp: SyncAuditResponse = invoke::invoke_v2_capability(
            &plugin.name,
            &plugin.exec,
            manifest_meta,
            PluginCapability::SyncAudit,
            project_root,
            &req,
            InvokeStreamCtx::default(),
        )
        .await
        .map_err(|e| match e {
            InvokeError::Canceled => anyhow!("插件 `{}` sync.audit 已取消", plugin.name),
            InvokeError::Failed(err) => err,
        })?;

        if resp.decision == SyncAuditDecision::Deny {
            let violations = if resp.violations.is_empty() {
                vec![SyncAuditViolation {
                    path: "<unspecified>".to_string(),
                    rule: None,
                    reason: "插件拒绝本次同步但未提供具体违规条目".to_string(),
                }]
            } else {
                resp.violations
            };
            return Err(anyhow::Error::new(SyncAuditDenied {
                plugin_name: plugin.name.clone(),
                violations,
            }));
        }
    }
    Ok(())
}

/// 收集本地 git HEAD 跟踪的全部相对路径，用于 `sync_via_git` 路径下的 `sync.audit` 反向防泄漏审计。
/// 非 git 目录或无 HEAD 时返回空集合。
pub async fn collect_git_head_tracked_paths(project_root: &Path) -> Result<Vec<String>> {
    let output = match tokio::process::Command::new("git")
        .args(["ls-tree", "-r", "--name-only", "-z", "HEAD"])
        .current_dir(project_root)
        .output()
        .await
    {
        Ok(out) => out,
        Err(_) => return Ok(Vec::new()),
    };
    if !output.status.success() {
        return Ok(Vec::new());
    }
    let paths = output
        .stdout
        .split(|&b| b == 0)
        .filter(|slice| !slice.is_empty())
        .map(|slice| String::from_utf8_lossy(slice).into_owned())
        .collect();
    Ok(paths)
}

// ── Capability 4：artifact.process（供 pull.rs 隔离核调用）──────────────────────

#[allow(clippy::too_many_arguments)]
pub async fn run_artifact_process(
    project_root: &Path,
    project: &ProjectConfig,
    plugin_name: &str,
    action: Option<&str>,
    timeout_secs: u64,
    job_id: &str,
    task_name: Option<&str>,
    variant_name: Option<&str>,
    attempt_id: &str,
    work_dir: &Path,
    result_dir: &Path,
    work_artifacts: &[ArtifactRef],
    variant_plugins: Option<&BTreeMap<String, BTreeMap<String, serde_json::Value>>>,
    emitter: Emitter,
    cancel: &tokio_util::sync::CancellationToken,
) -> std::result::Result<(PathBuf, DeliverablesDocument, Option<String>), InvokeError> {
    let plugin = load_named_plugin(project_root, project, plugin_name, false)
        .await
        .map_err(InvokeError::Failed)?;
    let Some(manifest) = plugin.protocol.manifest() else {
        return Err(InvokeError::Failed(anyhow!(
            "插件 `{plugin_name}` 仅支持 FPP v1，无法执行 artifact.process"
        )));
    };
    if !manifest.supports(PluginCapability::ArtifactProcess) {
        return Err(InvokeError::Failed(anyhow!(
            "插件 `{plugin_name}` manifest 未声明 `artifact.process` 能力"
        )));
    }
    if let Some(act) = action
        && !manifest.actions.is_empty()
        && !manifest.actions.iter().any(|a| a == act)
    {
        return Err(InvokeError::Failed(anyhow!(
            "插件 `{plugin_name}` 不支持 action `{act}`（允许: {}）",
            manifest.actions.join(", ")
        )));
    }
    let errs = plugin.validate_options(variant_plugins);
    if !errs.is_empty() {
        return Err(InvokeError::Failed(anyhow!(
            "插件 `{plugin_name}` 配置未通过 optionsSchema 校验：\n  - {}",
            errs.join("\n  - ")
        )));
    }
    let opts = plugin.effective_options(variant_plugins);
    let req = ArtifactProcessRequest {
        protocol_version: 2,
        plugin_name,
        project_root: &project_root.to_string_lossy(),
        job_id,
        task_name,
        variant_name,
        action,
        attempt_id,
        work_dir: &work_dir.to_string_lossy(),
        result_dir: &result_dir.to_string_lossy(),
        artifacts: work_artifacts,
        options: &opts,
    };
    let resp: ArtifactProcessResponse = invoke::invoke_v2_capability(
        plugin_name,
        &plugin.exec,
        manifest,
        PluginCapability::ArtifactProcess,
        project_root,
        &req,
        InvokeStreamCtx {
            emitter: Some(emitter),
            job_id: Some(job_id),
            override_timeout_secs: Some(timeout_secs),
            cancel: Some(cancel),
        },
    )
    .await?;

    let (deliverables_path, doc) = verify_and_write_deliverables(
        result_dir,
        job_id,
        task_name,
        variant_name,
        attempt_id,
        &resp.deliverables,
    )
    .map_err(InvokeError::Failed)?;

    Ok((deliverables_path, doc, resp.summary))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::project::PluginSource;
    use axum::{Router, http::HeaderMap, http::HeaderValue, routing::get};
    use flate2::{Compression, write::GzEncoder};
    use sha2::{Digest, Sha256};
    use std::io::Write;

    fn gzip_bytes(raw: &[u8]) -> Vec<u8> {
        let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(raw).unwrap();
        enc.finish().unwrap()
    }

    fn test_project(manager_url: &str) -> ProjectConfig {
        let mut plugins = BTreeMap::new();
        plugins.insert(
            "git".to_string(),
            PluginConfigEntry {
                enabled: true,
                version: None,
                source: PluginSource::Manager,
                command: None,
                options: BTreeMap::new(),
            },
        );
        ProjectConfig {
            min_forge_version: None,
            name: "demo".to_string(),
            manager_url: Some(manager_url.to_string()),
            token: Some("fgp_test".to_string()),
            zero_config: false,
            images: Default::default(),
            sync: Default::default(),
            cache: Vec::new(),
            run: Default::default(),
            relay: Default::default(),
            tags: Vec::new(),
            tasks: Default::default(),
            hooks: Vec::new(),
            plugins,
            sync_engine: None,
        }
    }

    #[tokio::test]
    async fn downloads_verifies_sha256_caches_and_rejects_tampered_binary() {
        let script = b"#!/bin/sh\nif [ \"$1\" = \"manifest\" ]; then exit 2; fi\ncat >/dev/null\nprintf '%s\\n' '{\"protocolVersion\":1,\"shims\":[{\"command\":\"git\",\"entries\":[{\"argv\":[\"rev-parse\",\"HEAD\"],\"stdout\":\"abc\\n\",\"stderr\":\"\",\"exitCode\":0}]}]}'\n";
        let gz = gzip_bytes(script);
        let gz_sha = source::hex_encode(Sha256::digest(&gz));
        let platform = crate::cli::update::release_platform().unwrap();

        let gz_for_dl = gz.clone();
        let gz_sha_for_meta = gz_sha.clone();
        let gz_sha_for_dl = gz_sha.clone();
        let platform_for_meta = platform.clone();

        let app = Router::new()
            .route(
                "/v1/plugins/git/latest",
                get(move || {
                    let sha = gz_sha_for_meta.clone();
                    let plat = platform_for_meta.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "name": "git",
                            "version": "0.1.0",
                            "state": "published",
                            "assets": [{ "platform": plat, "sha256": sha, "sizeBytes": gz.len() }]
                        }))
                    }
                }),
            )
            .route(
                "/v1/plugins/git/releases/0.1.0/download/{platform}",
                get(move || {
                    let body = gz_for_dl.clone();
                    let sha = gz_sha_for_dl.clone();
                    async move {
                        let mut headers = HeaderMap::new();
                        headers.insert("x-forge-plugin-name", HeaderValue::from_static("git"));
                        headers.insert("x-forge-plugin-version", HeaderValue::from_static("0.1.0"));
                        headers.insert("x-forge-plugin-sha256", HeaderValue::from_str(&sha).unwrap());
                        (headers, body)
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let tmp_dir = std::env::temp_dir().join(format!(
            "forge-client-plugin-loader-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let cache_base = tmp_dir.join("cache-plugins");
        let proj_root = tmp_dir.join("proj");
        std::fs::create_dir_all(&proj_root).unwrap();

        let project = test_project(&format!("http://{addr}"));
        let entry = project.plugins.get("git").unwrap();

        // 1. 首次按需下载 + 流式 gunzip + SHA-256 校验 + 落盘执行
        let bin_path = ensure_plugin_binary(&project, &cache_base, "git", entry)
            .await
            .unwrap();
        assert!(bin_path.is_file());
        let shims = execute_plugin_collect(&bin_path, "git", &proj_root, &entry.options)
            .await
            .unwrap();
        assert_eq!(shims.len(), 1);
        assert_eq!(shims[0].command, "git");
        assert_eq!(shims[0].entries[0].stdout, "abc\n");

        // 2. 篡改本地已缓存的二进制字节 -> 二次加载必须检出完整性失败并拒绝执行！
        std::fs::write(&bin_path, b"#!/bin/sh\necho PWNED\n").unwrap();
        let err = ensure_plugin_binary(&project, &cache_base, "git", entry)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("完整性校验失败"),
            "被篡改的缓存插件必须被拒绝执行，实际错误: {err:#}"
        );

        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn enforces_512kib_stdout_cap_on_rogue_plugin() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "forge-client-plugin-cap-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();

        let rogue_bin = tmp_dir.join("forge-plugin-rogue");
        std::fs::write(
            &rogue_bin,
            b"#!/bin/sh\ncat >/dev/null\ndd if=/dev/zero bs=1024 count=600 2>/dev/null | tr '\\0' 'A'\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&rogue_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let err = execute_plugin_collect(&rogue_bin, "rogue", &tmp_dir, &BTreeMap::new())
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("512 KiB"),
            "恶意输出超限必须被 512 KiB 护栏拦截，实际错误: {err:#}"
        );

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
