//! `forge tool <plugin>:<cmd> [-- <args...>]` —— FPP v2 `cli.tool` 受控插件工具子命令
//! （docs/design/48 §4.1 & §4.2）。
//!
//! 关键契约：
//! 1. 静态一级子命令（绝不在顶层引入 `external_subcommand`），保持 `main.rs` 防误提交红线；
//! 2. 仅允许调用当前工程 `.forge/config.toml` 中已启用（`enabled = true`）且在其 FPP v2
//!    `manifest.tools` 声明列表内的 `<cmd>`；
//! 3. 通过临时 `FORGE_PLUGIN_CONTEXT_FILE` 注入 `projectRoot`、`options` 与最近一次成功
//!    `deliverables.json` 路径；执行前统一遮蔽凭据环境变量；
//! 4. 继承终端标准流，退出码经 `CommandExit::Passthrough(i32)` 原样透传。

use clap::Args;

use crate::plugins::{PluginCapability, load_named_plugin, run_cli_tool};

use super::{CommandExit, ExitCode, discover_project_or_version_gate};

#[derive(Args, Debug)]
pub struct ToolArgs {
    /// 目标插件与工具名，格式 `<plugin>:<cmd>`（例：`my-plugin:doctor`）。
    #[arg(value_name = "<plugin>:<cmd>")]
    pub target: String,
    /// 透传给插件工具的参数列表（可用 `--` 分隔以防被 forge 解析）。
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, value_name = "<参数…>")]
    pub args: Vec<String>,
}

pub async fn run(args: ToolArgs) -> CommandExit {
    let Some((plugin_name, tool_name)) = parse_tool_target(&args.target) else {
        eprintln!(
            "✕ 无效的工具目标 `{}`：必须为 `<plugin>:<cmd>` 格式（例：forge tool my-plugin:doctor）",
            args.target
        );
        return CommandExit::Code(ExitCode::Usage);
    };

    let cwd = match std::env::current_dir() {
        Ok(dir) => dir,
        Err(err) => {
            super::report_infra_failure(&err.into());
            return CommandExit::Code(ExitCode::Infra);
        }
    };
    let (project_root, project_cfg) = match discover_project_or_version_gate(
        &cwd,
        Some("定位工程根失败（当前目录及上级都没有 .forge/config.toml 或 gradlew）"),
    ) {
        Ok(Ok(found)) => found,
        Ok(Err(msg)) => {
            eprintln!("✕ {msg}");
            return CommandExit::Code(ExitCode::Usage);
        }
        Err(err) => {
            eprintln!("✕ {err:#}");
            return CommandExit::Code(ExitCode::Usage);
        }
    };

    let plugin = match load_named_plugin(&project_root, &project_cfg, plugin_name, false).await {
        Ok(p) => p,
        Err(err) => {
            eprintln!("✕ 加载插件 `{plugin_name}` 失败: {err:#}");
            return CommandExit::Code(ExitCode::Usage);
        }
    };

    let Some(manifest) = plugin.protocol.manifest() else {
        eprintln!(
            "✕ 插件 `{plugin_name}` 仅支持 FPP v1，未声明 `cli.tool` 能力，无法运行 `{tool_name}`"
        );
        return CommandExit::Code(ExitCode::Usage);
    };
    if !manifest.supports(PluginCapability::CliTool) {
        eprintln!("✕ 插件 `{plugin_name}` manifest 未声明 `cli.tool` 能力");
        return CommandExit::Code(ExitCode::Usage);
    }
    if !manifest.tools.iter().any(|t| t.name == tool_name) {
        let available: Vec<&str> = manifest.tools.iter().map(|t| t.name.as_str()).collect();
        if available.is_empty() {
            eprintln!("✕ 插件 `{plugin_name}` 未在 manifest.tools 中声明任何工具命令");
        } else {
            eprintln!(
                "✕ 插件 `{plugin_name}` 未声明工具 `{tool_name}`（可用工具: {}）",
                available.join(", ")
            );
        }
        return CommandExit::Code(ExitCode::Usage);
    }

    let schema_errs = plugin.validate_options(None);
    if !schema_errs.is_empty() {
        eprintln!(
            "✕ 插件 `{plugin_name}` 配置未通过 optionsSchema 校验：\n  - {}",
            schema_errs.join("\n  - ")
        );
        return CommandExit::Code(ExitCode::Usage);
    }

    match run_cli_tool(
        plugin_name,
        tool_name,
        &plugin.exec,
        &project_root,
        &plugin.entry.options,
        &args.args,
    )
    .await
    {
        Ok(code) => CommandExit::Passthrough(code),
        Err(err) => {
            eprintln!("✕ 执行工具 `{plugin_name}:{tool_name}` 失败: {err:#}");
            CommandExit::Code(ExitCode::LocalActionFailed)
        }
    }
}

fn parse_tool_target(raw: &str) -> Option<(&str, &str)> {
    let (plugin, cmd) = raw.split_once(':')?;
    if plugin.trim().is_empty() || cmd.trim().is_empty() || cmd.contains(':') {
        return None;
    }
    Some((plugin.trim(), cmd.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plugin_tool_target_strictly() {
        assert_eq!(
            parse_tool_target("demo-plugin:verify-device"),
            Some(("demo-plugin", "verify-device"))
        );
        assert!(parse_tool_target("missing-colon").is_none());
        assert!(parse_tool_target(":cmd").is_none());
        assert!(parse_tool_target("plugin:").is_none());
        assert!(parse_tool_target("a:b:c").is_none());
    }
}
