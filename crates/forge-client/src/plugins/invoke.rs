//! FPP v2 插件受控执行器：凭据最小权限遮蔽、分级超时、stdout 有界读取、stderr 按行实时流式透传、
//! 五大 Capability 强类型契约、`deliverables.json` 路径守卫与 `cli.tool` 透传执行（docs/design/48 §4.1–§4.3）。

use std::collections::{BTreeMap, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use forge_proto::cas_sync::CasWireEncoding;
use forge_proto::plugin_runtime::CommandShimSnapshot;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;

use crate::cli::output::Emitter;
use crate::config::SyncEngineMode;
use crate::hooks::context::ArtifactRef;
use crate::ide::events::{IdeEvent, LogEvent, LogStream};

use super::manifest::{PluginCapability, PluginManifest};
use super::source::{ResolvedPluginExec, hash_file_sha256};

/// 47 号 FPP v1 既有默认硬限额（保留兼容导出）。
pub const PLUGIN_EXEC_TIMEOUT: Duration = Duration::from_secs(10);
pub const MAX_PLUGIN_STDOUT_BYTES: usize = 512 * 1024;
pub const MAX_PLUGIN_STDERR_BYTES: usize = 64 * 1024;

/// 已知敏感凭据环境变量名（docs/design/48 §4.3.2，spawn 前统一 `env_remove`）。
const SENSITIVE_ENV_NAMES: &[&str] = &[
    "FORGE_TOKEN",
    "FORGE_PROJECT_TOKEN",
    "FORGE_RELEASE_TOKEN",
    "FORGE_JOB_SECRET",
    "FORGE_ADMIN_PASSWORD",
];

/// 对即将启动的插件子进程实施最小权限凭据遮蔽（所有插件调用路径共用同一处实现）：
/// 1. 移除全部已知敏感变量名（`FORGE_TOKEN` 等）；
/// 2. 扫描当前环境，移除任意值以 `fgp_` 或 `fgr_` 开头的环境变量，防止 token 意外透传与日志泄漏。
pub fn apply_sanitized_plugin_env(cmd: &mut tokio::process::Command) {
    for name in SENSITIVE_ENV_NAMES {
        cmd.env_remove(name);
    }
    for (key, val) in std::env::vars_os() {
        let lossy = val.to_string_lossy();
        if lossy.starts_with("fgp_") || lossy.starts_with("fgr_") {
            cmd.env_remove(key);
        }
    }
}

/// 供 `cli.tool` 传递上下文的环境变量名（docs/design/48 §4.1）。
pub const FORGE_PLUGIN_CONTEXT_FILE_ENV: &str = "FORGE_PLUGIN_CONTEXT_FILE";

// ── FPP v1 兼容结构体 ──────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PluginV1CollectRequest<'a> {
    protocol_version: u32,
    plugin_name: &'a str,
    project_root: &'a str,
    options: &'a BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PluginV1CollectResponse {
    #[serde(default = "default_proto_v1")]
    protocol_version: u32,
    #[serde(default)]
    shims: Vec<CommandShimSnapshot>,
}

fn default_proto_v1() -> u32 {
    1
}

// ── FPP v2 六大 Capability 强类型契约 ──────────────────────────────────────────

fn is_slice_empty<T>(slice: &[T]) -> bool {
    slice.is_empty()
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteGuardRequest<'a> {
    pub protocol_version: u32,
    pub plugin_name: &'a str,
    pub project_root: &'a str,
    pub task_name: &'a str,
    pub variant_name: Option<&'a str>,
    pub explicit_variant: bool,
    pub candidate_tags: &'a [String],
    pub options: &'a BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteGuardDecision {
    Allow,
    SkipVariant,
    Abort,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteGuardResponse {
    pub decision: RouteGuardDecision,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncPlanRequest<'a> {
    pub protocol_version: u32,
    pub plugin_name: &'a str,
    pub project_root: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant_name: Option<&'a str>,
    #[serde(skip_serializing_if = "is_slice_empty")]
    pub target_tags: &'a [String],
    pub options: &'a BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginCasEncoding {
    Zstd,
    Identity,
}

impl PluginCasEncoding {
    pub fn into_wire(self) -> CasWireEncoding {
        match self {
            Self::Zstd => CasWireEncoding::Zstd,
            Self::Identity => CasWireEncoding::Identity,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Zstd => "zstd",
            Self::Identity => "identity",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DirectoryCachePolicy {
    Auto,
    Disabled,
}

impl DirectoryCachePolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Disabled => "disabled",
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncPlanResponse {
    #[serde(default)]
    pub extra_excludes: Vec<String>,
    #[serde(default)]
    pub sync_engine: Option<SyncEngineMode>,
    #[serde(default)]
    pub cas_encoding: Option<PluginCasEncoding>,
    #[serde(default)]
    pub zstd_level: Option<i32>,
    #[serde(default)]
    pub directory_cache: Option<DirectoryCachePolicy>,
    #[serde(default)]
    pub notes: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncAuditRequest<'a> {
    pub protocol_version: u32,
    pub plugin_name: &'a str,
    pub project_root: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant_name: Option<&'a str>,
    pub manifest_paths_file: &'a str,
    pub options: &'a BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncAuditDecision {
    Allow,
    Deny,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncAuditViolation {
    pub path: String,
    #[serde(default)]
    pub rule: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncAuditResponse {
    pub decision: SyncAuditDecision,
    #[serde(default)]
    pub violations: Vec<SyncAuditViolation>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShimCollectRequest<'a> {
    pub protocol_version: u32,
    pub plugin_name: &'a str,
    pub project_root: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant_name: Option<&'a str>,
    pub options: &'a BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShimCollectResponse {
    #[serde(default)]
    pub shims: Vec<CommandShimSnapshot>,
    /// Phase 3 预留字段（Phase 2 允许缺省或为空）。
    #[serde(default)]
    #[allow(dead_code)]
    pub runtime_files: Vec<serde_json::Value>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactProcessRequest<'a> {
    pub protocol_version: u32,
    pub plugin_name: &'a str,
    pub project_root: &'a str,
    pub job_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant_name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<&'a str>,
    pub attempt_id: &'a str,
    pub work_dir: &'a str,
    pub result_dir: &'a str,
    pub artifacts: &'a [ArtifactRef],
    pub options: &'a BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeliverableInput {
    pub id: String,
    pub kind: String,
    pub relative_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactProcessResponse {
    #[serde(default)]
    pub deliverables: Vec<DeliverableInput>,
    #[serde(default)]
    pub summary: Option<String>,
}

/// 宿主强校验并原子落盘的 `<attempt_dir>/result/deliverables.json` 结构（docs/design/48 §4.1）。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeliverablesDocument {
    pub schema_version: u32,
    pub job_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant_name: Option<String>,
    pub attempt_id: String,
    pub produced_at_ms: u64,
    pub items: Vec<VerifiedDeliverable>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifiedDeliverable {
    pub id: String,
    pub kind: String,
    pub relative_path: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CliToolContextFile<'a> {
    pub schema_version: u32,
    pub plugin_name: &'a str,
    pub tool_name: &'a str,
    pub project_root: &'a str,
    pub options: &'a BTreeMap<String, serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_deliverables_file: Option<String>,
}

// ── FPP v1 兼容采集执行 ───────────────────────────────────────────────────────

/// 以 `10s` 硬超时与 `512 KiB` stdout 硬上限执行 FPP v1 插件 `collect` 子命令（已接入统一凭据遮蔽）。
pub async fn execute_plugin_collect(
    bin_path: &Path,
    plugin_name: &str,
    project_root: &Path,
    options: &BTreeMap<String, serde_json::Value>,
) -> Result<Vec<CommandShimSnapshot>> {
    execute_plugin_collect_with_args(bin_path, &[], plugin_name, project_root, options).await
}

/// 同 [`execute_plugin_collect`]，支持附带 `ResolvedPluginExec.base_args`（保持与 `manifest` 探测调用形态对称）。
pub async fn execute_plugin_collect_with_args(
    program: &Path,
    base_args: &[String],
    plugin_name: &str,
    project_root: &Path,
    options: &BTreeMap<String, serde_json::Value>,
) -> Result<Vec<CommandShimSnapshot>> {
    let req_bytes = serde_json::to_vec(&PluginV1CollectRequest {
        protocol_version: 1,
        plugin_name,
        project_root: &project_root.to_string_lossy(),
        options,
    })
    .context("序列化插件 stdin 请求失败")?;

    let mut cmd = tokio::process::Command::new(program);
    cmd.args(base_args)
        .arg("collect")
        .current_dir(project_root)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    apply_sanitized_plugin_env(&mut cmd);

    let mut child = cmd
        .spawn()
        .with_context(|| format!("启动插件进程失败: {}", program.display()))?;
    let pid = child.id();

    let mut stdin = child.stdin.take().context("无法获取插件 stdin 管道")?;
    let stdout = child.stdout.take().context("无法获取插件 stdout 管道")?;
    let stderr = child.stderr.take().context("无法获取插件 stderr 管道")?;

    let io_fut = async {
        let write_fut = async move {
            let _ = stdin.write_all(&req_bytes).await;
            let _ = stdin.shutdown().await;
            drop(stdin);
        };
        let (_, out_res, err_res) = tokio::join!(
            write_fut,
            read_bounded_stream(stdout, MAX_PLUGIN_STDOUT_BYTES),
            read_bounded_stream(stderr, MAX_PLUGIN_STDERR_BYTES),
        );
        let (stdout_bytes, stdout_overflow) = out_res?;
        let (stderr_bytes, _) = err_res?;
        if stdout_overflow {
            kill_child_process_group(&mut child, pid).await;
            bail!(
                "插件 `{plugin_name}` 输出超过 {} KiB 硬上限，已中止",
                MAX_PLUGIN_STDOUT_BYTES / 1024
            );
        }
        let status = child.wait().await.context("等待插件子进程退出失败")?;
        Ok::<_, anyhow::Error>((status, stdout_bytes, stderr_bytes))
    };

    let (status, stdout_bytes, stderr_bytes) =
        match tokio::time::timeout(PLUGIN_EXEC_TIMEOUT, io_fut).await {
            Ok(res) => res?,
            Err(_) => {
                kill_pid_group(pid);
                bail!(
                    "插件 `{plugin_name}` 执行超过 {}s 硬超时，已强杀中止",
                    PLUGIN_EXEC_TIMEOUT.as_secs()
                );
            }
        };

    if !status.success() {
        let stderr_text = String::from_utf8_lossy(&stderr_bytes);
        bail!(
            "插件 `{plugin_name}` 采集失败（exit={}）：{}",
            status.code().unwrap_or(-1),
            stderr_text.trim()
        );
    }

    let parsed: PluginV1CollectResponse = serde_json::from_slice(&stdout_bytes).with_context(|| {
        format!(
            "解析插件 `{plugin_name}` 输出 JSON 失败（stderr: {}）",
            String::from_utf8_lossy(&stderr_bytes).trim()
        )
    })?;
    if parsed.protocol_version != 1 {
        bail!(
            "插件 `{plugin_name}` 返回了不支持的协议版本: {}",
            parsed.protocol_version
        );
    }
    Ok(parsed.shims)
}

// ── FPP v2 受控流式 invoke 通用内核 ──────────────────────────────────────────

#[derive(Debug, Clone, Copy, Default)]
pub struct InvokeStreamCtx<'a> {
    pub emitter: Option<Emitter>,
    pub job_id: Option<&'a str>,
    pub override_timeout_secs: Option<u64>,
    pub cancel: Option<&'a CancellationToken>,
}

#[derive(Debug)]
pub enum InvokeError {
    Canceled,
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for InvokeError {
    fn from(err: anyhow::Error) -> Self {
        Self::Failed(err)
    }
}

/// 调用 FPP v2 插件的 `<cmd...> invoke <capability>`：
/// - 写 JSON 请求至 stdin 并立刻关闭；
/// - stdout 有界读取（按 Capability 分级上限），单文档反序列化为 `Resp`；
/// - stderr 按行实时流式透传（人类 `[plugin:<name>]` / 机器 `LogEvent::client`）并保留有界尾部诊断缓冲；
/// - 支持分级超时天花板与 `CancellationToken` 强杀进程组。
pub async fn invoke_v2_capability<Req, Resp>(
    plugin_name: &str,
    exec: &ResolvedPluginExec,
    manifest: &PluginManifest,
    capability: PluginCapability,
    project_root: &Path,
    request: &Req,
    ctx: InvokeStreamCtx<'_>,
) -> std::result::Result<Resp, InvokeError>
where
    Req: Serialize,
    Resp: for<'de> Deserialize<'de>,
{
    let budget = capability.limits();
    let timeout = manifest.effective_timeout(capability, ctx.override_timeout_secs);
    let req_bytes = serde_json::to_vec(request)
        .with_context(|| format!("序列化插件 `{plugin_name}` `{}` 请求失败", capability.as_str()))?;

    let mut cmd = tokio::process::Command::new(&exec.program);
    cmd.args(&exec.base_args)
        .arg("invoke")
        .arg(capability.as_str())
        .current_dir(project_root)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    apply_sanitized_plugin_env(&mut cmd);

    let mut child = cmd.spawn().with_context(|| {
        format!(
            "启动插件 `{plugin_name}`（{}）失败: {}",
            capability.as_str(),
            exec.display_command()
        )
    })?;
    let pid = child.id();

    let mut stdin = child.stdin.take().context("无法获取插件 stdin 管道")?;
    let stdout = child.stdout.take().context("无法获取插件 stdout 管道")?;
    let stderr = child.stderr.take().context("无法获取插件 stderr 管道")?;

    let plugin_name_owned = plugin_name.to_string();
    let job_id_owned = ctx.job_id.map(str::to_string);
    let emitter_opt = ctx.emitter;
    let tail_cap = budget.max_stderr_tail_bytes;
    let line_cap = budget.max_stderr_line_bytes;

    let io_fut = async {
        let write_fut = async move {
            let _ = stdin.write_all(&req_bytes).await;
            let _ = stdin.shutdown().await;
            drop(stdin);
        };
        let stderr_fut = stream_plugin_stderr_lines(
            stderr,
            plugin_name_owned,
            job_id_owned,
            emitter_opt,
            line_cap,
            tail_cap,
        );
        let (_, out_res, err_res) = tokio::join!(
            write_fut,
            read_bounded_stream(stdout, budget.max_stdout_bytes),
            stderr_fut,
        );
        let (stdout_bytes, stdout_overflow) = out_res?;
        let stderr_tail = err_res?;
        if stdout_overflow {
            kill_child_process_group(&mut child, pid).await;
            bail!(
                "插件 `{plugin_name}`（{}）stdout 超过 {} KiB 上限，已中止",
                capability.as_str(),
                budget.max_stdout_bytes / 1024
            );
        }
        let status = child.wait().await.context("等待插件子进程退出失败")?;
        Ok::<_, anyhow::Error>((status, stdout_bytes, stderr_tail))
    };

    let (status, stdout_bytes, stderr_tail) = match ctx.cancel {
        Some(token) => {
            tokio::select! {
                _ = token.cancelled() => {
                    kill_pid_group(pid);
                    return Err(InvokeError::Canceled);
                }
                timed = tokio::time::timeout(timeout, io_fut) => {
                    match timed {
                        Ok(res) => res.map_err(InvokeError::Failed)?,
                        Err(_) => {
                            kill_pid_group(pid);
                            return Err(InvokeError::Failed(anyhow!(
                                "插件 `{plugin_name}`（{}）执行超过 {}s 超时，已强杀中止",
                                capability.as_str(),
                                timeout.as_secs()
                            )));
                        }
                    }
                }
            }
        }
        None => match tokio::time::timeout(timeout, io_fut).await {
            Ok(res) => res.map_err(InvokeError::Failed)?,
            Err(_) => {
                kill_pid_group(pid);
                return Err(InvokeError::Failed(anyhow!(
                    "插件 `{plugin_name}`（{}）执行超过 {}s 超时，已强杀中止",
                    capability.as_str(),
                    timeout.as_secs()
                )));
            }
        },
    };

    if !status.success() {
        return Err(InvokeError::Failed(anyhow!(
            "插件 `{plugin_name}` 执行 `{}` 失败（exit={:?}）{}",
            capability.as_str(),
            status.code(),
            if stderr_tail.is_empty() {
                String::new()
            } else {
                format!("：\n{stderr_tail}")
            }
        )));
    }

    let parsed: Resp = serde_json::from_slice(&stdout_bytes).with_context(|| {
        format!(
            "解析插件 `{plugin_name}` `{}` 响应 JSON 失败（stderr: {}）",
            capability.as_str(),
            stderr_tail.trim()
        )
    })?;
    Ok(parsed)
}

/// 按行实时流式消费插件 stderr：
/// - 单行硬截断 `max_line_bytes`（4 KiB），防止无换行输出导致内存膨胀；
/// - 人类模式立刻打印 `  [plugin:<name>] <line>` 到 stderr；
/// - 机器模式封装为 `IdeEvent::Log(LogEvent { source: Client, stream: Stderr, ... })`，绝不裸写 stdout；
/// - 同时在有界环形缓冲 `VecDeque` 中保留末尾最多 `max_tail_bytes` 供失败诊断与日志留痕。
async fn stream_plugin_stderr_lines<R: AsyncRead + Unpin>(
    reader: R,
    plugin_name: String,
    job_id: Option<String>,
    emitter: Option<Emitter>,
    max_line_bytes: usize,
    max_tail_bytes: usize,
) -> Result<String> {
    let mut buf_reader = BufReader::new(reader);
    let mut tail_lines: VecDeque<String> = VecDeque::new();
    let mut tail_bytes: usize = 0;
    let mut seq: u64 = 0;

    loop {
        let Some(line) = read_bounded_line(&mut buf_reader, max_line_bytes).await? else {
            break;
        };
        tracing::debug!(plugin = %plugin_name, line = %line, "plugin stderr");
        match emitter {
            Some(em) if em.is_machine() => {
                let mut ev = LogEvent::client(
                    LogStream::Stderr,
                    seq,
                    &format!("[plugin:{plugin_name}] {line}"),
                );
                ev.job_id = job_id.clone();
                em.event(&IdeEvent::Log(ev));
            }
            _ => {
                eprintln!("  [plugin:{plugin_name}] {line}");
            }
        }
        seq = seq.saturating_add(1);

        if max_tail_bytes > 0 {
            let line_len = line.len().saturating_add(1);
            tail_lines.push_back(line);
            tail_bytes = tail_bytes.saturating_add(line_len);
            while tail_bytes > max_tail_bytes && tail_lines.len() > 1 {
                if let Some(evicted) = tail_lines.pop_front() {
                    tail_bytes = tail_bytes.saturating_sub(evicted.len().saturating_add(1));
                }
            }
        }
    }

    let joined: Vec<&str> = tail_lines.iter().map(String::as_str).collect();
    Ok(joined.join("\n"))
}

/// 有界读一行（遇到 `\n` 或 EOF 返回；超过 `max_line_bytes` 后继续消耗至换行但只保留前缀并标 `[truncated]`）。
async fn read_bounded_line<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    max_line_bytes: usize,
) -> Result<Option<String>> {
    let limit = max_line_bytes.max(128);
    let mut collected = Vec::new();
    let mut truncated = false;
    let mut any_bytes = false;

    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if !any_bytes {
                return Ok(None);
            }
            break;
        }
        any_bytes = true;
        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            let slice = &available[..nl_pos];
            if !truncated {
                let rem = limit.saturating_sub(collected.len());
                if slice.len() > rem {
                    collected.extend_from_slice(&slice[..rem]);
                    truncated = true;
                } else {
                    collected.extend_from_slice(slice);
                }
            }
            reader.consume(nl_pos + 1);
            break;
        } else {
            if !truncated {
                let rem = limit.saturating_sub(collected.len());
                if available.len() > rem {
                    collected.extend_from_slice(&available[..rem]);
                    truncated = true;
                } else {
                    collected.extend_from_slice(available);
                }
            }
            let len = available.len();
            reader.consume(len);
        }
    }

    if collected.last() == Some(&b'\r') {
        collected.pop();
    }
    let mut text = String::from_utf8_lossy(&collected).into_owned();
    if truncated {
        text.push_str("...[truncated]");
    }
    Ok(Some(text))
}

pub(crate) async fn read_bounded_stream<R: AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
) -> Result<(Vec<u8>, bool)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            return Ok((buf, false));
        }
        if buf.len() + n > limit {
            let take = limit.saturating_sub(buf.len());
            buf.extend_from_slice(&chunk[..take]);
            return Ok((buf, true));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

async fn kill_child_process_group(child: &mut tokio::process::Child, pid: Option<u32>) {
    kill_pid_group(pid);
    let _ = child.kill().await;
}

fn kill_pid_group(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(raw_pid) = pid
        && let Ok(pgid) = i32::try_from(raw_pid)
        && pgid > 0
    {
        unsafe {
            let _ = libc::kill(-pgid, libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
}

// ── deliverables.json 路径守卫、SHA-256 核验与原子落盘 ───────────────────────

/// 强校验插件 `artifact.process` 返回的 `deliverables` 清单，并原子落盘 `<result_dir>/deliverables.json`
/// （docs/design/48 §4.1 & P2-4）：
/// 1. `relativePath` 禁止为空、绝对路径或包含 `..`；
/// 2. 经 `canonicalize` 后必须严格位于 `result_dir` 内部（禁止软链逃逸与悬空软链），且实体真实存在；
/// 3. 对普通文件：宿主独立计算真实 SHA-256；若插件声明了 `sha256` 则强校验一致，未声明则补算写入；
/// 4. 校验全部通过后原子写盘 `result/deliverables.json`。
pub fn verify_and_write_deliverables(
    result_dir: &Path,
    job_id: &str,
    task_name: Option<&str>,
    variant_name: Option<&str>,
    attempt_id: &str,
    inputs: &[DeliverableInput],
) -> Result<(PathBuf, DeliverablesDocument)> {
    let canon_result = std::fs::canonicalize(result_dir)
        .with_context(|| format!("规范化 resultDir 失败: {}", result_dir.display()))?;

    let mut verified_items = Vec::with_capacity(inputs.len());
    for item in inputs {
        if item.id.trim().is_empty() {
            bail!("deliverable 缺少非空 id");
        }
        if item.kind.trim().is_empty() {
            bail!("deliverable `{}` 缺少非空 kind", item.id);
        }
        let rel = item.relative_path.trim();
        if rel.is_empty() {
            bail!("deliverable `{}` 的 relativePath 不能为空", item.id);
        }
        let rel_path = Path::new(rel);
        if rel_path.is_absolute() || rel.starts_with('\\') {
            bail!(
                "🔴 deliverable `{}` 的 relativePath (`{rel}`) 禁止使用绝对路径",
                item.id
            );
        }
        for comp in rel_path.components() {
            if matches!(
                comp,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            ) {
                bail!(
                    "🔴 deliverable `{}` 的 relativePath (`{rel}`) 包含非法路径段，禁止逃逸 resultDir",
                    item.id
                );
            }
        }

        let candidate = canon_result.join(rel_path);
        // 先检查 symlink_metadata 存在，再 canonicalize 防悬空软链与目录逃逸
        std::fs::symlink_metadata(&candidate).with_context(|| {
            format!(
                "deliverable `{}` 声明的路径不存在: {}",
                item.id,
                candidate.display()
            )
        })?;
        let canon_target = std::fs::canonicalize(&candidate).with_context(|| {
            format!(
                "deliverable `{}` 指向的路径不可访问或为悬空符号链接: {}",
                item.id,
                candidate.display()
            )
        })?;
        if !canon_target.starts_with(&canon_result) || canon_target == canon_result {
            bail!(
                "🔴 deliverable `{}` 的路径 `{rel}` 解析为 `{}`，逃逸出 resultDir `{}`，已拒绝",
                item.id,
                canon_target.display(),
                canon_result.display()
            );
        }

        let sha256 = if canon_target.is_file() {
            let actual = hash_file_sha256(&canon_target).with_context(|| {
                format!(
                    "计算 deliverable `{}` SHA-256 失败: {}",
                    item.id,
                    canon_target.display()
                )
            })?;
            if let Some(declared) = item.sha256.as_deref()
                && !declared.trim().is_empty()
                && !declared.trim().eq_ignore_ascii_case(&actual)
            {
                bail!(
                    "🔴 deliverable `{}` SHA-256 校验不符：插件声明 {}，宿主实算 {actual}",
                    item.id,
                    declared.trim()
                );
            }
            Some(actual)
        } else if canon_target.is_dir() {
            item.sha256.clone()
        } else {
            bail!(
                "deliverable `{}` 必须是常规文件或目录: {}",
                item.id,
                canon_target.display()
            );
        };

        verified_items.push(VerifiedDeliverable {
            id: item.id.clone(),
            kind: item.kind.clone(),
            relative_path: rel.to_string(),
            path: canon_target.display().to_string(),
            sha256,
            metadata: item.metadata.clone(),
        });
    }

    let produced_at_ms = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let doc = DeliverablesDocument {
        schema_version: 1,
        job_id: job_id.to_string(),
        task_name: task_name.map(str::to_string),
        variant_name: variant_name.map(str::to_string),
        attempt_id: attempt_id.to_string(),
        produced_at_ms,
        items: verified_items,
    };

    let tmp_path = canon_result.join(format!(".deliverables.json.tmp.{}", std::process::id()));
    let final_path = canon_result.join("deliverables.json");
    let bytes = serde_json::to_vec_pretty(&doc).context("序列化 deliverables.json 失败")?;
    std::fs::write(&tmp_path, bytes)
        .with_context(|| format!("写入临时 deliverables.json 失败: {}", tmp_path.display()))?;
    std::fs::rename(&tmp_path, &final_path)
        .with_context(|| format!("原子落盘 deliverables.json 失败: {}", final_path.display()))?;

    Ok((final_path, doc))
}

/// 扫描 `<project_root>/.forge/local-actions/` 找到最新一次成功产出的 `result/deliverables.json`。
pub fn find_latest_deliverables_file(project_root: &Path) -> Option<PathBuf> {
    let base = project_root.join(".forge").join("local-actions");
    let Ok(jobs) = std::fs::read_dir(&base) else {
        return None;
    };
    let mut best: Option<(u64, PathBuf)> = None;
    for job_entry in jobs.flatten() {
        let job_path = job_entry.path();
        if !job_path.is_dir() {
            continue;
        }
        let Ok(attempts) = std::fs::read_dir(&job_path) else {
            continue;
        };
        for att_entry in attempts.flatten() {
            let cand = att_entry.path().join("result").join("deliverables.json");
            if !cand.is_file() {
                continue;
            }
            let ts = std::fs::read_to_string(&cand)
                .ok()
                .and_then(|s| serde_json::from_str::<DeliverablesDocument>(&s).ok())
                .map(|doc| doc.produced_at_ms)
                .or_else(|| {
                    std::fs::metadata(&cand)
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_millis() as u64)
                })
                .unwrap_or(0);
            if best.as_ref().is_none_or(|(best_ts, _)| ts >= *best_ts) {
                best = Some((ts, cand));
            }
        }
    }
    best.map(|(_, path)| path)
}

// ── cli.tool 透传执行 ──────────────────────────────────────────────────────────

/// 执行 `forge tool <plugin>:<cmd> [-- <args...>]`：
/// - 将上下文写入临时 `FORGE_PLUGIN_CONTEXT_FILE`（退出时自动清理）；
/// - 统一遮蔽凭据环境变量；
/// - 继承标准输入输出流，原样透传子进程退出码（`CommandExit::Passthrough(i32)`）。
pub async fn run_cli_tool(
    plugin_name: &str,
    tool_name: &str,
    exec: &ResolvedPluginExec,
    project_root: &Path,
    options: &BTreeMap<String, serde_json::Value>,
    tool_args: &[String],
) -> Result<i32> {
    let latest_deliverables_file =
        find_latest_deliverables_file(project_root).map(|p| p.display().to_string());
    let ctx_payload = CliToolContextFile {
        schema_version: 1,
        plugin_name,
        tool_name,
        project_root: &project_root.to_string_lossy(),
        options,
        latest_deliverables_file,
    };
    let ctx_path = std::env::temp_dir().join(format!(
        "forge-plugin-tool-ctx-{}-{}-{}.json",
        plugin_name,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::write(&ctx_path, serde_json::to_vec_pretty(&ctx_payload)?)
        .with_context(|| format!("写入工具上下文文件失败: {}", ctx_path.display()))?;

    struct TempCleanup(PathBuf);
    impl Drop for TempCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _cleanup = TempCleanup(ctx_path.clone());

    let mut cmd = tokio::process::Command::new(&exec.program);
    cmd.args(&exec.base_args)
        .arg("tool")
        .arg(tool_name)
        .args(tool_args)
        .current_dir(project_root)
        .env(FORGE_PLUGIN_CONTEXT_FILE_ENV, &ctx_path)
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit());
    apply_sanitized_plugin_env(&mut cmd);

    let status = cmd.status().await.with_context(|| {
        format!(
            "启动插件工具 `{plugin_name}:{tool_name}` 失败: {}",
            exec.display_command()
        )
    })?;
    Ok(status.code().unwrap_or(1))
}
