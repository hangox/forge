//! `forge plugin list` / `forge plugin doctor` —— 只读核查当前工程插件状态与配置健康度
//! （docs/design/48 §4.1 & §4.2）。
//!
//! 全程只读离线执行（绝不自动下载远端插件，也不执行任何 `route.guard`/`sync.audit`/`artifact.process`
//! 业务动作，仅允许对本地可用插件执行只读 `manifest` 握手与完整性/Schema/Action 静态核验）。

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;
use clap::{Args, Subcommand};
use serde::Serialize;

use crate::config::project::{PluginConfigEntry, PluginSource, ProjectConfig};
use crate::plugins::{
    LoadedPlugin, PluginCapability, PluginProtocol, ResolvedPluginSource,
    probe_or_load_protocol_with_options, resolve_plugin_exec, validate_loaded_plugins_and_hooks,
};

use super::output::{Emitter, OutputFormat};
use super::{ExitCode, discover_project_or_version_gate};

#[derive(Args, Debug)]
pub struct PluginArgs {
    #[command(subcommand)]
    pub command: PluginCommand,
}

#[derive(Subcommand, Debug)]
pub enum PluginCommand {
    /// 列出当前工程配置的全部插件来源、协议版本、能力与覆盖状态（只读离线）
    List,
    /// 体检当前工程插件完整性、minClientVersion 门禁、optionsSchema 与 task hook action（只读离线）
    Doctor,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PluginInspectItem {
    name: String,
    enabled: bool,
    configured_source: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    resolved_source: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    min_client_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    protocol_version: Option<u32>,
    capabilities: Vec<String>,
    actions: Vec<String>,
    tools: Vec<String>,
    plugin_override: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    binary_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<String>,
    cached: bool,
    status: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    issues: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PluginDoctorReport {
    project: String,
    forge_version: String,
    ok: bool,
    plugins: Vec<PluginInspectItem>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    task_hook_issues: Vec<String>,
}

pub async fn run(args: PluginArgs, output: Option<OutputFormat>) -> ExitCode {
    let emitter = match output {
        Some(OutputFormat::Json) => Emitter::machine(OutputFormat::Json),
        Some(OutputFormat::Ndjson) => {
            eprintln!("✕ plugin 只支持 --output json（单文档结果，不是流式事件）");
            return ExitCode::Usage;
        }
        None => Emitter::human(),
    };

    let cwd = match std::env::current_dir() {
        Ok(dir) => dir,
        Err(err) => {
            super::report_infra_failure(&err.into());
            return ExitCode::Infra;
        }
    };
    let (project_root, project_cfg) = match discover_project_or_version_gate(
        &cwd,
        Some("定位工程根失败（当前目录及上级都没有 .forge/config.toml 或 gradlew）"),
    ) {
        Ok(Ok(found)) => found,
        Ok(Err(msg)) => {
            eprintln!("✕ {msg}");
            return ExitCode::Usage;
        }
        Err(err) => {
            eprintln!("✕ {err:#}");
            return ExitCode::Usage;
        }
    };

    let cache_base = match crate::config::forge_home() {
        Ok(home) => home.join("plugins"),
        Err(err) => {
            super::report_infra_failure(&err);
            return ExitCode::Infra;
        }
    };

    let report = match inspect_project_plugins(&project_root, &project_cfg, &cache_base).await {
        Ok(r) => r,
        Err(err) => {
            super::report_infra_failure(&err);
            return ExitCode::Infra;
        }
    };

    match args.command {
        PluginCommand::List => {
            if emitter.is_machine() {
                if let Err(err) = serde_json::to_writer_pretty(std::io::stdout(), &report) {
                    eprintln!("✕ 输出 JSON 失败: {err}");
                    return ExitCode::Infra;
                }
                println!();
            } else {
                render_list_human(&report);
            }
            ExitCode::Success
        }
        PluginCommand::Doctor => {
            if emitter.is_machine() {
                if let Err(err) = serde_json::to_writer_pretty(std::io::stdout(), &report) {
                    eprintln!("✕ 输出 JSON 失败: {err}");
                    return ExitCode::Infra;
                }
                println!();
            } else {
                render_doctor_human(&report);
            }
            if report.ok {
                ExitCode::Success
            } else {
                ExitCode::Usage
            }
        }
    }
}

async fn inspect_project_plugins(
    project_root: &Path,
    project: &ProjectConfig,
    cache_base: &Path,
) -> Result<PluginDoctorReport> {
    let mut items = Vec::with_capacity(project.plugins.len());
    let mut loaded_ok: Vec<LoadedPlugin> = Vec::new();
    let mut all_ok = true;

    for (name, entry) in &project.plugins {
        let configured_source = match entry.source {
            PluginSource::Manager => "manager",
            PluginSource::Workspace => "workspace",
        };
        if !entry.enabled {
            items.push(PluginInspectItem {
                name: name.clone(),
                enabled: false,
                configured_source,
                resolved_source: None,
                version: entry.version.clone(),
                min_client_version: None,
                protocol_version: None,
                capabilities: Vec::new(),
                actions: Vec::new(),
                tools: Vec::new(),
                plugin_override: false,
                binary_sha256: None,
                command: entry.command.as_ref().map(|c| c.join(" ")),
                cached: false,
                status: "disabled".to_string(),
                issues: Vec::new(),
            });
            continue;
        }

        let exec = match resolve_plugin_exec(
            project_root,
            project,
            cache_base,
            name,
            entry,
            true,
        )
        .await
        {
            Ok(Some(exec)) => exec,
            Ok(None) => {
                items.push(PluginInspectItem {
                    name: name.clone(),
                    enabled: true,
                    configured_source,
                    resolved_source: Some("manager"),
                    version: entry.version.clone(),
                    min_client_version: None,
                    protocol_version: None,
                    capabilities: Vec::new(),
                    actions: Vec::new(),
                    tools: Vec::new(),
                    plugin_override: false,
                    binary_sha256: None,
                    command: None,
                    cached: false,
                    status: "not_cached".to_string(),
                    issues: vec!["本地尚未缓存该 Manager 插件二进制（首次运行构建时会自动按需下载并校验 SHA-256）".to_string()],
                });
                continue;
            }
            Err(err) => {
                all_ok = false;
                items.push(PluginInspectItem {
                    name: name.clone(),
                    enabled: true,
                    configured_source,
                    resolved_source: None,
                    version: entry.version.clone(),
                    min_client_version: None,
                    protocol_version: None,
                    capabilities: Vec::new(),
                    actions: Vec::new(),
                    tools: Vec::new(),
                    plugin_override: false,
                    binary_sha256: None,
                    command: entry.command.as_ref().map(|c| c.join(" ")),
                    cached: false,
                    status: "error".to_string(),
                    issues: vec![format!("{err:#}")],
                });
                continue;
            }
        };

        let resolved_source = Some(exec.source.kind_label());
        let plugin_override = matches!(exec.source, ResolvedPluginSource::EnvOverride { .. });
        let (version, binary_sha256) = match &exec.source {
            ResolvedPluginSource::Manager {
                version,
                binary_sha256,
                ..
            } => (Some(version.clone()), Some(binary_sha256.clone())),
            ResolvedPluginSource::Workspace { .. } | ResolvedPluginSource::EnvOverride { .. } => {
                (entry.version.clone(), None)
            }
        };

        match probe_or_load_protocol_with_options(
            name,
            project_root,
            cache_base,
            &exec,
            env!("FORGE_VERSION"),
            false,
        )
        .await
        {
            Ok((protocol, from_cache)) => {
                let loaded = LoadedPlugin {
                    name: name.clone(),
                    entry: entry.clone(),
                    exec: exec.clone(),
                    protocol: protocol.clone(),
                    from_cache,
                };
                let issues = loaded.validate_options(None);
                let (proto_ver, m_ver, min_cli, caps, actions, tools) = match &protocol {
                    PluginProtocol::V1 => (
                        1,
                        version,
                        None,
                        vec![PluginCapability::ShimCollect.as_str().to_string()],
                        Vec::new(),
                        Vec::new(),
                    ),
                    PluginProtocol::V2(m) => (
                        2,
                        if m.version.is_empty() {
                            version
                        } else {
                            Some(m.version.clone())
                        },
                        m.min_client_version.clone(),
                        m.capabilities
                            .iter()
                            .map(|c| c.as_str().to_string())
                            .collect(),
                        m.actions.clone(),
                        m.tools.iter().map(|t| t.name.clone()).collect(),
                    ),
                };
                if !issues.is_empty() {
                    all_ok = false;
                }
                let status = if issues.is_empty() { "ok" } else { "error" }.to_string();
                loaded_ok.push(loaded);
                items.push(PluginInspectItem {
                    name: name.clone(),
                    enabled: true,
                    configured_source,
                    resolved_source,
                    version: m_ver,
                    min_client_version: min_cli,
                    protocol_version: Some(proto_ver),
                    capabilities: caps,
                    actions,
                    tools,
                    plugin_override,
                    binary_sha256,
                    command: Some(exec.display_command()),
                    cached: true,
                    status,
                    issues,
                });
            }
            Err(err) => {
                all_ok = false;
                items.push(PluginInspectItem {
                    name: name.clone(),
                    enabled: true,
                    configured_source,
                    resolved_source,
                    version,
                    min_client_version: None,
                    protocol_version: None,
                    capabilities: Vec::new(),
                    actions: Vec::new(),
                    tools: Vec::new(),
                    plugin_override,
                    binary_sha256,
                    command: Some(exec.display_command()),
                    cached: true,
                    status: "error".to_string(),
                    issues: vec![format!("{err:#}")],
                });
            }
        }
    }

    // 检查所有 task 与 variant 中的插件变体覆盖 optionsSchema 及 client.after plugin/action 合法性
    let mut task_hook_issues = Vec::new();
    let mut task_names: Vec<&String> = project.tasks.keys().collect();
    task_names.sort();
    for task_name in task_names {
        let task = &project.tasks[task_name];
        if task.has_variants() {
            for (v_name, v_cfg) in &task.variants {
                if let Ok(resolved) = task.resolve_variant(v_name) {
                    let scope = format!("task `{task_name}` variant `{v_name}`");
                    if let Err(err) = validate_loaded_plugins_and_hooks(
                        project,
                        &loaded_ok,
                        &resolved.hooks,
                        Some(&v_cfg.plugins),
                        &scope,
                    ) {
                        all_ok = false;
                        task_hook_issues.push(format!("{err:#}"));
                    }
                }
            }
        } else {
            let empty: BTreeMap<String, BTreeMap<String, serde_json::Value>> = BTreeMap::new();
            let scope = format!("task `{task_name}`");
            if let Err(err) = validate_loaded_plugins_and_hooks(
                project,
                &loaded_ok,
                &task.hooks,
                Some(&empty),
                &scope,
            ) {
                all_ok = false;
                task_hook_issues.push(format!("{err:#}"));
            }
        }
    }

    Ok(PluginDoctorReport {
        project: project.name.clone(),
        forge_version: env!("FORGE_VERSION").to_string(),
        ok: all_ok,
        plugins: items,
        task_hook_issues,
    })
}

fn render_list_human(report: &PluginDoctorReport) {
    if report.plugins.is_empty() {
        println!("○ 工程 `{}` 未在 .forge/config.toml 中声明任何插件", report.project);
        return;
    }
    println!(
        "工程 `{}` 插件列表（forge {}，共 {} 个）：",
        report.project,
        report.forge_version,
        report.plugins.len()
    );
    for p in &report.plugins {
        let state = if !p.enabled {
            "disabled".to_string()
        } else {
            p.status.clone()
        };
        let proto = p
            .protocol_version
            .map(|v| format!("FPP v{v}"))
            .unwrap_or_else(|| "-".to_string());
        let src = p.resolved_source.unwrap_or(p.configured_source);
        let ver = p.version.as_deref().unwrap_or("-");
        let ov_tag = if p.plugin_override {
            " [FORGE_PLUGIN_PATH OVERRIDE]"
        } else {
            ""
        };
        println!(
            "  - {} ({state}) | source={src}{ov_tag} | version={ver} | {proto} | caps=[{}]",
            p.name,
            p.capabilities.join(", ")
        );
        if !p.tools.is_empty() {
            println!("      tools: {}", p.tools.join(", "));
        }
        if !p.actions.is_empty() {
            println!("      actions: {}", p.actions.join(", "));
        }
    }
}

fn render_doctor_human(report: &PluginDoctorReport) {
    println!(
        "Forge 插件体检（project={}, forge={}）：",
        report.project, report.forge_version
    );
    if report.plugins.is_empty() && report.task_hook_issues.is_empty() {
        println!("✓ 当前工程未声明插件，无异常");
        return;
    }
    for p in &report.plugins {
        let icon = match p.status.as_str() {
            "ok" => "✓",
            "disabled" | "not_cached" => "○",
            _ => "✕",
        };
        let src = p.resolved_source.unwrap_or(p.configured_source);
        let proto = p
            .protocol_version
            .map(|v| format!("FPP v{v}"))
            .unwrap_or_else(|| "unknown".to_string());
        println!(
            "  {icon} {} [{}] source={src} protocol={proto}{}",
            p.name,
            p.status,
            if p.plugin_override {
                " (FORGE_PLUGIN_PATH 覆盖生效)"
            } else {
                ""
            }
        );
        if let Some(min_cli) = &p.min_client_version {
            println!("      minClientVersion >= {min_cli}");
        }
        if let Some(sha) = &p.binary_sha256 {
            println!("      sha256: {sha}");
        }
        for issue in &p.issues {
            println!("      ! {issue}");
        }
    }
    for issue in &report.task_hook_issues {
        println!("  ✕ 任务钩子校验失败: {issue}");
    }
    if report.ok {
        println!("✓ 全部插件与任务钩子检查通过");
    } else {
        println!("✕ 插件体检发现问题，请按上述提示修正后重试");
    }
}

#[allow(dead_code)]
fn _assert_entry_type(_: &PluginConfigEntry) {}
