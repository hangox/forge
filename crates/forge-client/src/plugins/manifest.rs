//! FPP v2 `manifest` 握手探测、版本门禁、分级限额表与缓存（docs/design/48 §4.2 & §2.2）。
//!
//! 关键契约：
//! 1. 执行 `<cmd...> manifest`（空 stdin，2s 默认 / 5s 上限，64 KiB stdout 上限）：
//!    - exit 0 → 解析 `PluginManifest`（校验 `protocolVersion == 2` 与 `name`）；
//!    - exit 2 → 自动降级为 FPP v1（兼容存量 `forge-plugin-git`，无需改旧二进制）；
//!    - 其他非零/超时 → 明确报错，绝不把崩溃静默降级为 v1；
//! 2. 缓存策略：
//!    - Manager 源：回写 `<cache>/<name>/<version>/meta.json`（锚定 `binarySha256`）；
//!    - 非 Manager 源（`workspace` / `FORGE_PLUGIN_PATH`）：写入 `<cache_base>/.probe-cache/<sha>.json`
//!      （锚定 `canonicalPath + size + mtimeNs + fileSha256` 四元组防陈旧缓存）；
//! 3. `manifest.minClientVersion` 第二道版本门禁：复用 `config::project::check_plugin_min_client_version`。

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::invoke::apply_sanitized_plugin_env;
use super::source::{CachedPluginMeta, ResolvedPluginExec, ResolvedPluginSource, hash_file_sha256, hex_encode};

// manifest 结果会落盘缓存，默认放宽至 10s 以兼容高并发压测与脚本解释器冷启动抖动。
pub const MANIFEST_DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
pub const MANIFEST_MAX_TIMEOUT: Duration = Duration::from_secs(10);
pub const MANIFEST_MAX_STDOUT_BYTES: usize = 64 * 1024;
pub const MANIFEST_MAX_STDERR_BYTES: usize = 16 * 1024;

/// FPP v2 六大正交 Capability（docs/design/48 §4.1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PluginCapability {
    #[serde(rename = "route.guard")]
    RouteGuard,
    #[serde(rename = "sync.plan")]
    SyncPlan,
    #[serde(rename = "sync.audit")]
    SyncAudit,
    #[serde(rename = "shim.collect")]
    ShimCollect,
    #[serde(rename = "artifact.process")]
    ArtifactProcess,
    #[serde(rename = "cli.tool")]
    CliTool,
}

impl PluginCapability {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RouteGuard => "route.guard",
            Self::SyncPlan => "sync.plan",
            Self::SyncAudit => "sync.audit",
            Self::ShimCollect => "shim.collect",
            Self::ArtifactProcess => "artifact.process",
            Self::CliTool => "cli.tool",
        }
    }

    /// 宿主按 Capability 强制执行的默认超时、超时天花板、stdout 上限与 stderr 诊断尾缓冲上限
    /// （docs/design/48 §4.2 表 3）。
    pub fn limits(self) -> CapabilityBudget {
        match self {
            Self::RouteGuard => CapabilityBudget {
                default_timeout_secs: 10,
                max_timeout_secs: 30,
                max_stdout_bytes: 256 * 1024,
                max_stderr_tail_bytes: 64 * 1024,
                max_stderr_line_bytes: 4 * 1024,
            },
            Self::SyncPlan => CapabilityBudget {
                default_timeout_secs: 10,
                max_timeout_secs: 30,
                max_stdout_bytes: 256 * 1024,
                max_stderr_tail_bytes: 64 * 1024,
                max_stderr_line_bytes: 4 * 1024,
            },
            Self::SyncAudit => CapabilityBudget {
                default_timeout_secs: 15,
                max_timeout_secs: 60,
                max_stdout_bytes: 512 * 1024,
                max_stderr_tail_bytes: 64 * 1024,
                max_stderr_line_bytes: 4 * 1024,
            },
            Self::ShimCollect => CapabilityBudget {
                default_timeout_secs: 10,
                max_timeout_secs: 30,
                max_stdout_bytes: 512 * 1024,
                max_stderr_tail_bytes: 64 * 1024,
                max_stderr_line_bytes: 4 * 1024,
            },
            Self::ArtifactProcess => CapabilityBudget {
                default_timeout_secs: 300,
                max_timeout_secs: 3600,
                max_stdout_bytes: 2 * 1024 * 1024,
                max_stderr_tail_bytes: 256 * 1024,
                max_stderr_line_bytes: 4 * 1024,
            },
            Self::CliTool => CapabilityBudget {
                default_timeout_secs: 0,
                max_timeout_secs: 0,
                max_stdout_bytes: 0,
                max_stderr_tail_bytes: 0,
                max_stderr_line_bytes: 0,
            },
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct CapabilityBudget {
    pub default_timeout_secs: u64,
    pub max_timeout_secs: u64,
    pub max_stdout_bytes: usize,
    pub max_stderr_tail_bytes: usize,
    pub max_stderr_line_bytes: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityLimitDecl {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginToolDecl {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// FPP v2 自描述 `manifest` 单文档 JSON 结构（docs/design/48 §4.2）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PluginManifest {
    pub protocol_version: u32,
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_client_version: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<PluginCapability>,
    #[serde(default)]
    pub actions: Vec<String>,
    #[serde(default)]
    pub capability_limits: BTreeMap<String, CapabilityLimitDecl>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options_schema: Option<serde_json::Value>,
    #[serde(default)]
    pub tools: Vec<PluginToolDecl>,
}

impl PluginManifest {
    pub fn supports(&self, cap: PluginCapability) -> bool {
        self.capabilities.contains(&cap)
    }

    /// 计算该 Capability 生效的硬超时：`effective = min(requested, host_ceiling)`。
    /// 若调用方（如 `HookSpec.timeout_secs`）显式指定 `override_timeout_secs`，优先采用该值，
    /// 否则采用 `manifest.capabilityLimits[cap].timeoutSecs`，再回退默认超时；最终均受宿主天花板夹紧。
    pub fn effective_timeout(
        &self,
        cap: PluginCapability,
        override_timeout_secs: Option<u64>,
    ) -> Duration {
        let budget = cap.limits();
        let requested = override_timeout_secs
            .filter(|s| *s > 0)
            .or_else(|| {
                self.capability_limits
                    .get(cap.as_str())
                    .and_then(|c| c.timeout_secs)
                    .filter(|s| *s > 0)
            })
            .unwrap_or(budget.default_timeout_secs);
        let clamped = requested.min(budget.max_timeout_secs).max(1);
        Duration::from_secs(clamped)
    }

    /// 校验 manifest 基本结构与 `minClientVersion` 第二道版本门禁。
    pub fn validate(&self, expected_name: &str, current_forge_version: &str) -> Result<()> {
        if self.protocol_version != 2 {
            bail!(
                "插件 `{expected_name}` manifest 声明了不支持的 protocolVersion={}（期望 2）",
                self.protocol_version
            );
        }
        if self.name != expected_name {
            bail!(
                "插件 `{expected_name}` 的 manifest.name=`{}` 与配置名不一致，已拒绝加载",
                self.name
            );
        }
        if let Some(min_ver) = self.min_client_version.as_deref() {
            let plugin_ver = if self.version.trim().is_empty() {
                "unknown"
            } else {
                self.version.trim()
            };
            crate::config::project::check_plugin_min_client_version(
                expected_name,
                plugin_ver,
                min_ver,
                current_forge_version,
            )?;
        }
        Ok(())
    }
}

/// 探测到的插件协议形态：
/// - `V1`：存量 47 号插件（`manifest` 子命令返回 exit 2），仅具备 `shim.collect`（通过 `collect` 子命令）；
/// - `V2(manifest)`：FPP v2 自描述插件。
#[derive(Debug, Clone, PartialEq)]
pub enum PluginProtocol {
    V1,
    V2(Box<PluginManifest>),
}

impl PluginProtocol {
    pub fn version_number(&self) -> u32 {
        match self {
            Self::V1 => 1,
            Self::V2(_) => 2,
        }
    }

    pub fn supports(&self, cap: PluginCapability) -> bool {
        match self {
            Self::V1 => cap == PluginCapability::ShimCollect,
            Self::V2(m) => m.supports(cap),
        }
    }

    pub fn manifest(&self) -> Option<&PluginManifest> {
        match self {
            Self::V1 => None,
            Self::V2(m) => Some(m.as_ref()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProbeCacheEntry {
    canonical_path: String,
    size: u64,
    mtime_ns: u128,
    file_sha256: String,
    detected_protocol: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    manifest: Option<PluginManifest>,
}

/// 探测（或命中缓存读取）插件协议与 `manifest`，并在 FPP v2 时立刻执行 `minClientVersion` 门禁校验。
/// - `write_cache = false` 时（供 `--dry-run` 零落盘预览使用）仅只读已有缓存、不写盘。
///
/// 返回 `(PluginProtocol, from_cache)`。
pub async fn probe_or_load_protocol_with_options(
    plugin_name: &str,
    project_root: &Path,
    cache_base: &Path,
    exec: &ResolvedPluginExec,
    current_forge_version: &str,
    write_cache: bool,
) -> Result<(PluginProtocol, bool)> {
    // 1. 先尝试命中持久化缓存
    if let Some(cached) = try_read_cached_protocol(cache_base, exec)? {
        if let PluginProtocol::V2(ref m) = cached {
            m.validate(plugin_name, current_forge_version)?;
        }
        return Ok((cached, true));
    }

    // 2. 缓存未命中，执行 `<cmd...> manifest` 握手探测
    let probed = run_manifest_probe(plugin_name, project_root, exec).await?;

    // 3. 格式校验与按需落盘缓存
    if let PluginProtocol::V2(ref m) = probed {
        if m.protocol_version != 2 {
            bail!(
                "插件 `{plugin_name}` manifest 声明了不支持的 protocolVersion={}（期望 2）",
                m.protocol_version
            );
        }
        if m.name != plugin_name {
            bail!(
                "插件 `{plugin_name}` 的 manifest.name=`{}` 与配置名不一致，已拒绝加载",
                m.name
            );
        }
    }
    if write_cache
        && let Err(err) = write_cached_protocol(cache_base, exec, &probed)
    {
        tracing::warn!(plugin = plugin_name, error = %err, "写入插件 manifest 探测缓存失败（不影响本次执行）");
    }

    // 4. 校验第二道门禁 `minClientVersion`
    if let PluginProtocol::V2(ref m) = probed {
        m.validate(plugin_name, current_forge_version)?;
    }

    Ok((probed, false))
}

pub async fn probe_or_load_protocol(
    plugin_name: &str,
    project_root: &Path,
    cache_base: &Path,
    exec: &ResolvedPluginExec,
    current_forge_version: &str,
) -> Result<(PluginProtocol, bool)> {
    probe_or_load_protocol_with_options(
        plugin_name,
        project_root,
        cache_base,
        exec,
        current_forge_version,
        true,
    )
    .await
}

async fn run_manifest_probe(
    plugin_name: &str,
    project_root: &Path,
    exec: &ResolvedPluginExec,
) -> Result<PluginProtocol> {
    let mut cmd = tokio::process::Command::new(&exec.program);
    cmd.args(&exec.base_args)
        .arg("manifest")
        .current_dir(project_root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    apply_sanitized_plugin_env(&mut cmd);

    let mut child = cmd.spawn().with_context(|| {
        format!(
            "启动插件 `{plugin_name}` 执行 manifest 握手失败: {}",
            exec.display_command()
        )
    })?;

    let stdout = child.stdout.take().context("无法获取插件 manifest stdout 管道")?;
    let stderr = child.stderr.take().context("无法获取插件 manifest stderr 管道")?;

    let io_fut = async {
        let (out_res, err_res) = tokio::join!(
            super::invoke::read_bounded_stream(stdout, MANIFEST_MAX_STDOUT_BYTES),
            super::invoke::read_bounded_stream(stderr, MANIFEST_MAX_STDERR_BYTES),
        );
        let (stdout_bytes, stdout_overflow) = out_res?;
        let (stderr_bytes, _) = err_res?;
        if stdout_overflow {
            let _ = child.kill().await;
            bail!(
                "插件 `{plugin_name}` manifest 输出超过 {} KiB 上限，已中止",
                MANIFEST_MAX_STDOUT_BYTES / 1024
            );
        }
        let status = child.wait().await.context("等待插件 manifest 进程退出失败")?;
        Ok::<_, anyhow::Error>((status, stdout_bytes, stderr_bytes))
    };

    let (status, stdout_bytes, stderr_bytes) =
        match tokio::time::timeout(MANIFEST_DEFAULT_TIMEOUT, io_fut).await {
            Ok(res) => res?,
            Err(_) => {
                bail!(
                    "插件 `{plugin_name}` manifest 握手超过 {}s 超时，已强杀中止",
                    MANIFEST_DEFAULT_TIMEOUT.as_secs()
                );
            }
        };

    match status.code() {
        Some(0) => {
            let manifest: PluginManifest = serde_json::from_slice(&stdout_bytes).with_context(|| {
                format!(
                    "解析插件 `{plugin_name}` manifest JSON 失败（stderr: {}）",
                    String::from_utf8_lossy(&stderr_bytes).trim()
                )
            })?;
            Ok(PluginProtocol::V2(Box::new(manifest)))
        }
        // docs/design/48 §2.2 & P2-1：存量 FPP v1 插件（如 forge-plugin-git）不认识 `manifest` 子命令
        // 时按 clap / 约定以 exit 2 退出，自动降级为 FPP v1。
        Some(2) => Ok(PluginProtocol::V1),
        other => {
            let stderr_text = String::from_utf8_lossy(&stderr_bytes);
            bail!(
                "插件 `{plugin_name}` manifest 握手失败（exit={:?}）：{}",
                other,
                stderr_text.trim()
            );
        }
    }
}

fn try_read_cached_protocol(
    cache_base: &Path,
    exec: &ResolvedPluginExec,
) -> Result<Option<PluginProtocol>> {
    match &exec.source {
        ResolvedPluginSource::Manager {
            meta_path,
            binary_sha256,
            ..
        } => {
            let Ok(raw) = std::fs::read_to_string(meta_path) else {
                return Ok(None);
            };
            let Ok(meta) = serde_json::from_str::<CachedPluginMeta>(&raw) else {
                return Ok(None);
            };
            if meta.binary_sha256 != *binary_sha256 {
                return Ok(None);
            }
            match (meta.detected_protocol, meta.manifest) {
                (Some(1), _) => Ok(Some(PluginProtocol::V1)),
                (Some(2), Some(m)) => Ok(Some(PluginProtocol::V2(Box::new(m)))),
                _ => Ok(None),
            }
        }
        ResolvedPluginSource::Workspace { .. } | ResolvedPluginSource::EnvOverride { .. } => {
            let Some((cache_file, expected_fp)) = probe_cache_location(cache_base, exec)? else {
                return Ok(None);
            };
            let Ok(raw) = std::fs::read_to_string(&cache_file) else {
                return Ok(None);
            };
            let Ok(entry) = serde_json::from_str::<ProbeCacheEntry>(&raw) else {
                return Ok(None);
            };
            if entry.canonical_path != expected_fp.canonical_path
                || entry.size != expected_fp.size
                || entry.mtime_ns != expected_fp.mtime_ns
                || entry.file_sha256 != expected_fp.file_sha256
            {
                return Ok(None);
            }
            match (entry.detected_protocol, entry.manifest) {
                (1, _) => Ok(Some(PluginProtocol::V1)),
                (2, Some(m)) => Ok(Some(PluginProtocol::V2(Box::new(m)))),
                _ => Ok(None),
            }
        }
    }
}

fn write_cached_protocol(
    cache_base: &Path,
    exec: &ResolvedPluginExec,
    protocol: &PluginProtocol,
) -> Result<()> {
    match &exec.source {
        ResolvedPluginSource::Manager {
            meta_path,
            binary_sha256,
            ..
        } => {
            let raw = std::fs::read_to_string(meta_path)
                .with_context(|| format!("读取 meta.json 失败: {}", meta_path.display()))?;
            let mut meta: CachedPluginMeta = serde_json::from_str(&raw)
                .with_context(|| format!("解析 meta.json 失败: {}", meta_path.display()))?;
            if meta.binary_sha256 != *binary_sha256 {
                return Ok(());
            }
            meta.detected_protocol = Some(protocol.version_number());
            meta.manifest = protocol.manifest().cloned();
            let tmp_path = meta_path.with_extension(format!("json.probe.{}.tmp", std::process::id()));
            std::fs::write(&tmp_path, serde_json::to_vec_pretty(&meta)?)
                .with_context(|| format!("写临时 meta.json 失败: {}", tmp_path.display()))?;
            std::fs::rename(&tmp_path, meta_path)
                .with_context(|| format!("原子更新 meta.json 失败: {}", meta_path.display()))?;
            Ok(())
        }
        ResolvedPluginSource::Workspace { .. } | ResolvedPluginSource::EnvOverride { .. } => {
            let Some((cache_file, fp)) = probe_cache_location(cache_base, exec)? else {
                return Ok(());
            };
            if let Some(parent) = cache_file.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let entry = ProbeCacheEntry {
                canonical_path: fp.canonical_path,
                size: fp.size,
                mtime_ns: fp.mtime_ns,
                file_sha256: fp.file_sha256,
                detected_protocol: protocol.version_number(),
                manifest: protocol.manifest().cloned(),
            };
            let tmp_path = cache_file.with_extension(format!("tmp.{}", std::process::id()));
            std::fs::write(&tmp_path, serde_json::to_vec_pretty(&entry)?)?;
            std::fs::rename(&tmp_path, &cache_file)?;
            Ok(())
        }
    }
}

struct FileFingerprint {
    canonical_path: String,
    size: u64,
    mtime_ns: u128,
    file_sha256: String,
}

fn probe_cache_location(
    cache_base: &Path,
    exec: &ResolvedPluginExec,
) -> Result<Option<(PathBuf, FileFingerprint)>> {
    let target = &exec.fingerprint_file;
    let Ok(canon) = std::fs::canonicalize(target) else {
        return Ok(None);
    };
    let meta = std::fs::metadata(&canon)
        .with_context(|| format!("读取插件文件元数据失败: {}", canon.display()))?;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let sha = hash_file_sha256(&canon)?;
    let canonical_path = canon.to_string_lossy().into_owned();
    let mut hasher = Sha256::new();
    hasher.update(exec.program.to_string_lossy().as_bytes());
    hasher.update(b"\0");
    for arg in &exec.base_args {
        hasher.update(arg.as_bytes());
        hasher.update(b"\0");
    }
    hasher.update(canonical_path.as_bytes());
    let key = hex_encode(hasher.finalize());
    let file = cache_base.join(".probe-cache").join(format!("{key}.json"));
    Ok(Some((
        file,
        FileFingerprint {
            canonical_path,
            size: meta.len(),
            mtime_ns,
            file_sha256: sha,
        },
    )))
}

#[allow(dead_code)]
fn _read_small_file(path: &Path) -> Result<Vec<u8>> {
    let mut f = File::open(path)?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_limits_are_clamped_by_host_ceiling() {
        let mut limits = BTreeMap::new();
        limits.insert(
            "route.guard".to_string(),
            CapabilityLimitDecl { timeout_secs: Some(9999) },
        );
        limits.insert(
            "artifact.process".to_string(),
            CapabilityLimitDecl { timeout_secs: Some(1800) },
        );
        let m = PluginManifest {
            protocol_version: 2,
            name: "demo".to_string(),
            version: "0.1.0".to_string(),
            min_client_version: None,
            capabilities: vec![PluginCapability::RouteGuard, PluginCapability::ArtifactProcess],
            actions: vec![],
            capability_limits: limits,
            options_schema: None,
            tools: vec![],
        };
        assert_eq!(
            m.effective_timeout(PluginCapability::RouteGuard, None),
            Duration::from_secs(30),
            "route.guard 超时不得突破宿主 30s 天花板"
        );
        assert_eq!(
            m.effective_timeout(PluginCapability::ArtifactProcess, None),
            Duration::from_secs(1800)
        );
        assert_eq!(
            m.effective_timeout(PluginCapability::ArtifactProcess, Some(99999)),
            Duration::from_secs(3600),
            "hook override 超时同样不得突破宿主 3600s 天花板"
        );
        assert_eq!(
            m.effective_timeout(PluginCapability::SyncAudit, None),
            Duration::from_secs(15),
            "未在 manifest 声明时采用默认 15s"
        );
        assert_eq!(PluginCapability::SyncPlan.as_str(), "sync.plan");
        let sp_budget = PluginCapability::SyncPlan.limits();
        assert_eq!(sp_budget.default_timeout_secs, 10);
        assert_eq!(sp_budget.max_timeout_secs, 30);
        assert_eq!(sp_budget.max_stdout_bytes, 256 * 1024);
        assert_eq!(sp_budget.max_stderr_tail_bytes, 64 * 1024);
        assert_eq!(sp_budget.max_stderr_line_bytes, 4 * 1024);
    }

    #[test]
    fn manifest_min_client_version_gate_rejects_old_client_with_version_gate_error() {
        let m = PluginManifest {
            protocol_version: 2,
            name: "demo".to_string(),
            version: "0.1.0".to_string(),
            min_client_version: Some("0.31.0".to_string()),
            capabilities: vec![],
            actions: vec![],
            capability_limits: BTreeMap::new(),
            options_schema: None,
            tools: vec![],
        };
        let err = m.validate("demo", "v0.30.0").unwrap_err();
        assert!(
            err.downcast_ref::<crate::config::project::VersionGateError>().is_some(),
            "minClientVersion 不足必须返回类型化 VersionGateError: {err:#}"
        );
        assert!(m.validate("demo", "v0.31.0").is_ok());
        assert!(m.validate("demo", "v0.31.0-3-gabcdef-dirty").is_ok());
    }
}
