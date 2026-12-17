//! client↔runner 的插件化命令虚拟化（Command Shim）运行时载荷（docs/design/47 §2.2）。
//!
//! 本模块不进入 manager 控制面 schema registry，不改变 `CONTROL_PROTOCOL_DIGEST`，
//! 而是通过 `WorkspaceInitRequestWire` / `WorkspaceInitResponseWire` 的可选扩展字段承载。

use serde::{Deserialize, Serialize};

/// Iroh 数据面 `SyncWorkspaceInit` 大负载溢出通道上限（2 MiB，高于单插件 512 KiB 输出上限）。
pub const MAX_PLUGIN_RUNTIME_WIRE_BYTES: u64 = 2 * 1024 * 1024;

/// Iroh 数据面 `DataRequestHeader` 内联 `plugin_runtime` 的安全阈值（48 KiB < 64 KiB 帧上限）。
pub const IROH_INLINE_PLUGIN_RUNTIME_THRESHOLD_BYTES: usize = 48 * 1024;

/// 校验被虚拟化的可执行文件名（如 `"git"`）：
/// 必须匹配 `^[a-z0-9][a-z0-9._-]{0,31}$`，且不得为 `"forge-shim"`、`.`、`..` 或含路径分隔符。
pub fn is_valid_shim_command_name(cmd: &str) -> bool {
    if cmd.is_empty() || cmd.len() > 32 || cmd == "forge-shim" || cmd == "." || cmd == ".." {
        return false;
    }
    let bytes = cmd.as_bytes();
    let first_ok = bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit();
    if !first_ok {
        return false;
    }
    bytes.iter().all(|b| {
        b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(*b, b'.' | b'_' | b'-')
    })
}

/// 校验插件短名（如 `"git"`）：必须匹配 `^[a-z0-9][a-z0-9_-]{0,31}$`。
pub fn is_valid_plugin_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 32 {
        return false;
    }
    let bytes = name.as_bytes();
    let first_ok = bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit();
    if !first_ok {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(*b, b'_' | b'-'))
}

/// 单条归一化命令参数及其预采集回放结果。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CommandShimEntry {
    /// 经双向 `${FORGE_WORKSPACE}` 归一化后的参数数组（不含命令名本身，如 `["rev-parse", "--short", "HEAD"]`）。
    pub argv: Vec<String>,
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
}

/// 单个被虚拟化命令（如 `"git"`）的完整回放数据集（对应 `<shimDir>/data/<cmd>.json`）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CommandShimSnapshot {
    pub command: String,
    pub entries: Vec<CommandShimEntry>,
}

impl CommandShimSnapshot {
    pub fn is_well_formed(&self) -> bool {
        is_valid_shim_command_name(&self.command)
    }
}

/// `WorkspaceInitRequestWire` 携带的可选插件虚拟化载荷。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct PluginRuntimeWire {
    /// 本次构建是否启用了至少一个活跃插件 shim；`false` 或空 `shims` 时 Runner 必须删除 `.runtime/`。
    pub active: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shims: Vec<CommandShimSnapshot>,
}

impl PluginRuntimeWire {
    pub fn is_effective_active(&self) -> bool {
        self.active && !self.shims.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_plugin_and_shim_command_names() {
        assert!(is_valid_plugin_name("git"));
        assert!(is_valid_plugin_name("git-meta_1"));
        assert!(!is_valid_plugin_name(""));
        assert!(!is_valid_plugin_name("Git"));
        assert!(!is_valid_plugin_name("-git"));
        assert!(!is_valid_plugin_name("../git"));
        assert!(!is_valid_plugin_name(&"a".repeat(33)));

        assert!(is_valid_shim_command_name("git"));
        assert!(!is_valid_shim_command_name("forge-shim"));
        assert!(!is_valid_shim_command_name("../git"));
        assert!(!is_valid_shim_command_name("bin/git"));
    }

    #[test]
    fn plugin_runtime_wire_round_trips_camel_case() {
        let wire = PluginRuntimeWire {
            active: true,
            shims: vec![CommandShimSnapshot {
                command: "git".to_string(),
                entries: vec![CommandShimEntry {
                    argv: vec!["symbolic-ref".into(), "-q".into(), "HEAD".into()],
                    stdout: String::new(),
                    stderr: String::new(),
                    exit_code: 1,
                }],
            }],
        };
        let raw = serde_json::to_value(&wire).unwrap();
        assert_eq!(raw["active"], true);
        assert_eq!(raw["shims"][0]["command"], "git");
        assert_eq!(raw["shims"][0]["entries"][0]["exitCode"], 1);
        let parsed: PluginRuntimeWire = serde_json::from_value(raw).unwrap();
        assert_eq!(parsed, wire);
    }
}
