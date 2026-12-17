//! 插件三级来源解析与完整性/路径安全守卫（docs/design/48 §4.3 + 47 号 §4.2）。
//!
//! 优先级从高到低：
//! 1. **Level 3：`FORGE_PLUGIN_PATH` 本地开发覆盖**：告警并打标 `ReportMeta.pluginOverride = true`；
//! 2. **Level 2：`source = "workspace"` 仓内插件**：直接 exec `command` 数组（不经 shell），
//!    机械路径锁定 `project_root`（禁止绝对路径、`..` 与软链逃逸）；
//! 3. **Level 1：`source = "manager"`（默认）**：跨进程排他 `.lock` + 流式 gunzip（128 MiB 炸弹上限）+
//!    `.gz` 与二进制双层 SHA-256 强校验 + 每次执行前实读复核 SHA-256 防篡改。

use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result, anyhow, bail};
use flate2::write::GzDecoder;
use forge_proto::plugin_runtime::is_valid_plugin_name;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::api::manager::{ManagerClient, PluginReleaseMeta};
use crate::cli::update::release_platform;
use crate::config::project::{PluginConfigEntry, PluginSource, ProjectConfig, resolve_manager_url};

use super::manifest::PluginManifest;

pub const FORGE_PLUGIN_PATH_ENV: &str = "FORGE_PLUGIN_PATH";
const MAX_PLUGIN_EXPANDED_BINARY_BYTES: u64 = 128 * 1024 * 1024; // 128 MiB 解压炸弹上限

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);
static WARNED_OVERRIDES: OnceLock<Mutex<HashSet<(String, String)>>> = OnceLock::new();

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CachedPluginMeta {
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) platform: String,
    pub(crate) gz_sha256: String,
    pub(crate) binary_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) detected_protocol: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) manifest: Option<PluginManifest>,
}

/// 解析后的插件来源描述（供 `forge plugin list|doctor`、探测缓存与 `ReportMeta` 使用）。
#[derive(Debug, Clone)]
pub enum ResolvedPluginSource {
    EnvOverride {
        path: PathBuf,
    },
    Workspace {
        entry_file: PathBuf,
    },
    Manager {
        version: String,
        binary_path: PathBuf,
        meta_path: PathBuf,
        binary_sha256: String,
    },
}

impl ResolvedPluginSource {
    pub fn kind_label(&self) -> &'static str {
        match self {
            Self::EnvOverride { .. } => "env-override",
            Self::Workspace { .. } => "workspace",
            Self::Manager { .. } => "manager",
        }
    }
}

/// 可直接供宿主 `exec` 的已验证插件命令描述符。
#[derive(Debug, Clone)]
pub struct ResolvedPluginExec {
    pub source: ResolvedPluginSource,
    pub program: PathBuf,
    pub base_args: Vec<String>,
    /// 锚定 `.probe-cache/` 指纹的文件路径（Manager 二进制、覆盖二进制或 workspace 工程内入口脚本）。
    pub fingerprint_file: PathBuf,
}

impl ResolvedPluginExec {
    pub fn display_command(&self) -> String {
        let mut parts = Vec::with_capacity(1 + self.base_args.len());
        parts.push(self.program.display().to_string());
        parts.extend(self.base_args.iter().cloned());
        parts.join(" ")
    }
}

pub fn plugin_executable_filename(name: &str) -> String {
    if cfg!(windows) {
        format!("forge-plugin-{name}.exe")
    } else {
        format!("forge-plugin-{name}")
    }
}

/// 解析插件的可执行命令（遵循 Level 3 > Level 2 > Level 1 优先级）：
/// - `offline_only = true` 时（供 `--dry-run` 与只读离线体检使用）：绝不发起任何 Manager 网络下载，
///   若 Manager 缓存尚未就绪返回 `Ok(None)`。
pub async fn resolve_plugin_exec(
    project_root: &Path,
    project: &ProjectConfig,
    cache_base: &Path,
    name: &str,
    entry: &PluginConfigEntry,
    offline_only: bool,
) -> Result<Option<ResolvedPluginExec>> {
    if !is_valid_plugin_name(name) {
        bail!("非法的插件名: `{name}`");
    }

    // Level 3：FORGE_PLUGIN_PATH 本地开发覆盖（最高优先级）
    if let Some(override_bin) = lookup_plugin_path_override(name) {
        record_plugin_override(name, &override_bin);
        return Ok(Some(ResolvedPluginExec {
            source: ResolvedPluginSource::EnvOverride {
                path: override_bin.clone(),
            },
            program: override_bin.clone(),
            base_args: Vec::new(),
            fingerprint_file: override_bin,
        }));
    }

    match entry.source {
        // Level 2：仓内插件（机械路径锁定 project_root，不经 shell）
        PluginSource::Workspace => {
            let cmd = entry.command.as_deref().ok_or_else(|| {
                anyhow!("插件 `{name}` 设置了 source = \"workspace\"，但缺少 command")
            })?;
            let resolved = resolve_workspace_command(project_root, name, cmd)?;
            Ok(Some(resolved))
        }
        // Level 1：Manager 插件中心
        PluginSource::Manager => {
            let platform = release_platform()?;
            let plugin_dir = cache_base.join(name);

            if offline_only {
                let cached = match entry.version.as_deref() {
                    Some(pinned) => verify_cached_plugin_with_meta(&plugin_dir, name, pinned)?,
                    None => find_latest_cached_plugin(&plugin_dir, name)?,
                };
                return Ok(cached.map(|(ver, bin, meta_path, sha)| ResolvedPluginExec {
                    source: ResolvedPluginSource::Manager {
                        version: ver,
                        binary_path: bin.clone(),
                        meta_path,
                        binary_sha256: sha,
                    },
                    program: bin.clone(),
                    base_args: Vec::new(),
                    fingerprint_file: bin,
                }));
            }

            let (ver, bin, meta_path, sha) =
                ensure_manager_plugin_binary(project, &plugin_dir, name, entry, &platform).await?;
            Ok(Some(ResolvedPluginExec {
                source: ResolvedPluginSource::Manager {
                    version: ver,
                    binary_path: bin.clone(),
                    meta_path,
                    binary_sha256: sha,
                },
                program: bin.clone(),
                base_args: Vec::new(),
                fingerprint_file: bin,
            }))
        }
    }
}

/// 兼容 47 号原有公开 API：解析或下载单个插件的可执行文件路径（Manager / EnvOverride / 直接可执行 Workspace）。
pub async fn ensure_plugin_binary(
    project: &ProjectConfig,
    cache_base: &Path,
    name: &str,
    entry: &PluginConfigEntry,
) -> Result<PathBuf> {
    if !is_valid_plugin_name(name) {
        bail!("非法的插件名: `{name}`");
    }

    if let Some(override_bin) = lookup_plugin_path_override(name) {
        record_plugin_override(name, &override_bin);
        return Ok(override_bin);
    }

    if entry.source == PluginSource::Workspace {
        bail!("插件 `{name}` 为 source = \"workspace\"，请通过 resolve_plugin_exec 加载命令数组");
    }

    let platform = release_platform()?;
    let plugin_dir = cache_base.join(name);
    let (_ver, bin_path, _meta_path, _sha) =
        ensure_manager_plugin_binary(project, &plugin_dir, name, entry, &platform).await?;
    Ok(bin_path)
}

fn record_plugin_override(name: &str, path: &Path) {
    let path_str = path.display().to_string();
    let warned = WARNED_OVERRIDES.get_or_init(|| Mutex::new(HashSet::new()));
    let should_warn = warned
        .lock()
        .map(|mut set| set.insert((name.to_string(), path_str.clone())))
        .unwrap_or(true);
    if should_warn {
        eprintln!(
            "⚠ 插件 `{name}` 命中 {FORGE_PLUGIN_PATH_ENV} 本地开发覆盖：{path_str}（已标记 pluginOverride=true）"
        );
    }
    tracing::warn!(
        plugin = name,
        override_path = %path_str,
        "插件命中 FORGE_PLUGIN_PATH 本地覆盖"
    );
    crate::report::meta::update(|m| {
        m.plugin_override = Some(true);
        m.plugin_override_paths
            .insert(name.to_string(), path_str.clone());
    });
    crate::report::meta::flush();
}

/// 仓内插件（`source = "workspace"`）机械路径锁定（docs/design/48 §4.3）：
/// - 绝不通过 shell 解析；
/// - 若 `command[0]` 含 `/`、`\` 或以 `.` 开头：必须为相对路径、词法不含 `..`，且 `canonicalize` 后
///   严格位于 `project_root` 内部且为常规文件；其余参数中任何路径型参数同样禁止绝对路径与 `..`；
/// - 若 `command[0]` 为纯程序名（走 `PATH`，如 `python3`/`node`）：
///   ① 参数中必须至少包含一个非 `-` 开头的工程内入口文件，且 `canonicalize` 后严格在 `project_root` 内；
///   ② 所有参数中禁止出现绝对路径、`~/` 或含 `..` 的路径逃逸（含 `--flag=/abs` / `--flag=../x` 形式）。
pub(crate) fn resolve_workspace_command(
    project_root: &Path,
    plugin_name: &str,
    command: &[String],
) -> Result<ResolvedPluginExec> {
    if command.is_empty() || command[0].trim().is_empty() {
        bail!("插件 `{plugin_name}` 的 workspace command 不能为空");
    }
    let canon_root = std::fs::canonicalize(project_root).with_context(|| {
        format!(
            "规范化工程根目录失败，无法校验仓内插件 `{plugin_name}` 路径边界: {}",
            project_root.display()
        )
    })?;

    let prog = &command[0];
    let args = &command[1..];
    let prog_is_path = prog.contains('/') || prog.contains('\\') || prog.starts_with('.');

    if prog_is_path {
        let entry_file = verify_relative_path_locked_in_root(
            &canon_root,
            prog,
            plugin_name,
            "command[0]",
        )?;
        for (idx, arg) in args.iter().enumerate() {
            reject_escaping_arg(&canon_root, arg, plugin_name, idx + 1)?;
        }
        return Ok(ResolvedPluginExec {
            source: ResolvedPluginSource::Workspace {
                entry_file: entry_file.clone(),
            },
            program: entry_file.clone(),
            base_args: args.to_vec(),
            fingerprint_file: entry_file,
        });
    }

    // 纯程序名（如 python3 / node）：要求参数中至少有一个工程内入口文件，且全参数无逃逸路径
    let mut entry_file: Option<PathBuf> = None;
    for (idx, arg) in args.iter().enumerate() {
        reject_escaping_arg(&canon_root, arg, plugin_name, idx + 1)?;
        if arg.starts_with('-') {
            continue;
        }
        let candidate = canon_root.join(arg);
        if let Ok(canon) = std::fs::canonicalize(&candidate) {
            if !canon.starts_with(&canon_root) {
                bail!(
                    "🔴 插件 `{plugin_name}` 的 command[{}] (`{arg}`) 经符号链接逃逸出工程根目录 `{}`，已拒绝执行",
                    idx + 1,
                    canon_root.display()
                );
            }
            if canon.is_file() && entry_file.is_none() {
                entry_file = Some(canon);
            }
        } else if arg.contains('/') || arg.contains('\\') || arg.starts_with('.') {
            bail!(
                "插件 `{plugin_name}` 的仓内入口路径 command[{}] (`{arg}`) 不存在或无法访问（工程根: {}）",
                idx + 1,
                canon_root.display()
            );
        }
    }

    let Some(entry_file) = entry_file else {
        bail!(
            "🔴 插件 `{plugin_name}` 使用 `source = \"workspace\"` 与解释器 `{prog}`，但 command 参数中缺少位于工程根目录内的有效入口脚本文件"
        );
    };

    Ok(ResolvedPluginExec {
        source: ResolvedPluginSource::Workspace {
            entry_file: entry_file.clone(),
        },
        program: PathBuf::from(prog),
        base_args: args.to_vec(),
        fingerprint_file: entry_file,
    })
}

fn verify_relative_path_locked_in_root(
    canon_root: &Path,
    raw: &str,
    plugin_name: &str,
    label: &str,
) -> Result<PathBuf> {
    reject_lexical_escape(raw, plugin_name, label)?;
    let joined = canon_root.join(raw);
    let canon = std::fs::canonicalize(&joined).with_context(|| {
        format!(
            "插件 `{plugin_name}` 的仓内路径 {label} (`{raw}`) 不存在或无法访问（工程根: {}）",
            canon_root.display()
        )
    })?;
    if !canon.starts_with(canon_root) {
        bail!(
            "🔴 插件 `{plugin_name}` 的 {label} (`{raw}`) 经符号链接逃逸出工程根目录 `{}`，已拒绝执行",
            canon_root.display()
        );
    }
    if !canon.is_file() {
        bail!(
            "插件 `{plugin_name}` 的 {label} (`{raw}`) 必须指向常规可执行/脚本文件，而不是目录"
        );
    }
    Ok(canon)
}

fn reject_escaping_arg(
    canon_root: &Path,
    arg: &str,
    plugin_name: &str,
    index: usize,
) -> Result<()> {
    let label = format!("command[{index}]");
    if let Some((_, val)) = arg.split_once('=')
        && arg.starts_with('-')
    {
        reject_lexical_escape(val, plugin_name, &label)?;
        if (val.contains('/') || val.contains('\\') || val.starts_with('.'))
            && let Ok(canon) = std::fs::canonicalize(canon_root.join(val))
            && !canon.starts_with(canon_root)
        {
            bail!(
                "🔴 插件 `{plugin_name}` 的 {label} (`{arg}`) 经符号链接逃逸出工程根目录 `{}`，已拒绝执行",
                canon_root.display()
            );
        }
        return Ok(());
    }
    if arg.starts_with('-') {
        return Ok(());
    }
    reject_lexical_escape(arg, plugin_name, &label)?;
    Ok(())
}

fn reject_lexical_escape(raw: &str, plugin_name: &str, label: &str) -> Result<()> {
    if raw.starts_with("~/") || raw == "~" || raw.starts_with('\\') {
        bail!(
            "🔴 插件 `{plugin_name}` 的 {label} (`{raw}`) 企图引用工程外的绝对/家目录路径，已拒绝执行"
        );
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        bail!(
            "🔴 插件 `{plugin_name}` 的 {label} (`{raw}`) 禁止使用绝对路径逃逸工程根目录，已拒绝执行"
        );
    }
    for comp in path.components() {
        if matches!(
            comp,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            bail!(
                "🔴 插件 `{plugin_name}` 的 {label} (`{raw}`) 包含非法父目录/根路径段，禁止逃逸工程根目录"
            );
        }
    }
    Ok(())
}

async fn ensure_manager_plugin_binary(
    project: &ProjectConfig,
    plugin_dir: &Path,
    name: &str,
    entry: &PluginConfigEntry,
    platform: &str,
) -> Result<(String, PathBuf, PathBuf, String)> {
    // 若配置已锁定精确版本且本地缓存存在且二进制 SHA-256 完整性复核通过，直接零网络命中！
    if let Some(pinned_ver) = entry.version.as_deref()
        && let Some(valid) = verify_cached_plugin_with_meta(plugin_dir, name, pinned_ver)?
    {
        return Ok(valid);
    }

    let manager_url = resolve_manager_url(project)
        .with_context(|| format!("插件 `{name}` 需要从 Manager 下载，但工程缺少 manager_url"))?;
    let mgr = ManagerClient::new(manager_url);

    let meta: PluginReleaseMeta = match entry.version.as_deref() {
        Some(ver) => match mgr.get_plugin_release(name, ver).await? {
            Ok(m) => m,
            Err(rej) => bail!("查询插件 {name}@{ver} 被 Manager 拒绝: {rej}"),
        },
        None => match mgr.get_plugin_latest(name).await? {
            Ok(m) => m,
            Err(rej) => bail!("查询插件 {name} 最新版本被 Manager 拒绝: {rej}"),
        },
    };

    let version = &meta.version;
    if let Some(valid) = verify_cached_plugin_with_meta(plugin_dir, name, version)? {
        return Ok(valid);
    }

    let asset = meta
        .assets
        .iter()
        .find(|a| a.platform == platform)
        .ok_or_else(|| {
            anyhow!(
                "插件 {name}@{version} 未提供当前平台 `{platform}` 的发布包（可用平台: {}）",
                meta.assets
                    .iter()
                    .map(|a| a.platform.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?;

    tokio::fs::create_dir_all(plugin_dir)
        .await
        .with_context(|| format!("创建插件缓存目录失败: {}", plugin_dir.display()))?;

    download_and_install_under_lock(
        &mgr,
        plugin_dir,
        name,
        version,
        platform,
        &asset.sha256,
    )
    .await
}

/// 通过 `std::env::var_os("FORGE_PLUGIN_PATH")` 查找本地开发覆盖的插件二进制。
pub(crate) fn lookup_plugin_path_override(name: &str) -> Option<PathBuf> {
    let raw = std::env::var_os(FORGE_PLUGIN_PATH_ENV)?;
    if raw.is_empty() {
        return None;
    }
    let exe_name = plugin_executable_filename(name);
    for dir in std::env::split_paths(&raw) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = if dir.is_file()
            && dir
                .file_name()
                .is_some_and(|f| f == exe_name.as_str())
        {
            dir
        } else {
            dir.join(&exe_name)
        };
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// 离线查找本地缓存目录中某插件的最新可用版本（按 `compare_release` 降序选最高版）。
fn find_latest_cached_plugin(
    plugin_dir: &Path,
    name: &str,
) -> Result<Option<(String, PathBuf, PathBuf, String)>> {
    let Ok(entries) = std::fs::read_dir(plugin_dir) else {
        return Ok(None);
    };
    let mut versions: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|v| !v.starts_with('.'))
        .collect();
    versions.sort_by(|a, b| {
        crate::cli::update::compare_release(b, a)
            .unwrap_or_else(|| b.cmp(a))
    });
    for ver in versions {
        if let Some(valid) = verify_cached_plugin_with_meta(plugin_dir, name, &ver)? {
            return Ok(Some(valid));
        }
    }
    Ok(None)
}

/// 核验本地缓存 `<plugin_dir>/<version>/` 下的插件二进制与 `meta.json` 是否同时存在且字节 `SHA-256` 完整无篡改。
pub(crate) fn verify_cached_plugin_with_meta(
    plugin_dir: &Path,
    name: &str,
    version: &str,
) -> Result<Option<(String, PathBuf, PathBuf, String)>> {
    let ver_dir = plugin_dir.join(version);
    let bin_path = ver_dir.join(plugin_executable_filename(name));
    let meta_path = ver_dir.join("meta.json");
    if !bin_path.exists() || !meta_path.exists() {
        return Ok(None);
    }

    let meta_raw = std::fs::read_to_string(&meta_path)
        .with_context(|| format!("读取插件缓存元数据失败: {}", meta_path.display()))?;
    let meta: CachedPluginMeta = serde_json::from_str(&meta_raw)
        .with_context(|| format!("解析插件缓存元数据损坏: {}", meta_path.display()))?;
    if meta.name != name || meta.version != version || meta.binary_sha256.len() != 64 {
        bail!(
            "本地插件缓存元数据不匹配或损坏（{}），拒绝执行",
            meta_path.display()
        );
    }

    let actual_sha = hash_file_sha256(&bin_path)
        .with_context(|| format!("实读校验缓存插件二进制失败: {}", bin_path.display()))?;
    if actual_sha != meta.binary_sha256 {
        bail!(
            "🔴 本地缓存插件二进制完整性校验失败（{}）：期望 SHA-256={}，实际={}；疑似本地文件损坏或被篡改，已拒绝执行",
            bin_path.display(),
            meta.binary_sha256,
            actual_sha
        );
    }
    Ok(Some((version.to_string(), bin_path, meta_path, actual_sha)))
}

struct PluginDirLock {
    _file: File,
}

impl PluginDirLock {
    async fn acquire(plugin_dir: &Path) -> Result<Self> {
        let lock_path = plugin_dir.join(".lock");
        tokio::task::spawn_blocking(move || {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(&lock_path)
                .with_context(|| format!("打开插件缓存锁文件失败: {}", lock_path.display()))?;
            lock_file_exclusive(&file)
                .with_context(|| format!("锁定插件缓存锁文件失败: {}", lock_path.display()))?;
            Ok(Self { _file: file })
        })
        .await
        .map_err(|e| anyhow!("等待插件文件锁任务异常: {e}"))?
    }
}

#[cfg(unix)]
fn lock_file_exclusive(file: &File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
fn lock_file_exclusive(file: &File) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{LOCKFILE_EXCLUSIVE_LOCK, LockFileEx};
    use windows_sys::Win32::System::IO::OVERLAPPED;
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        LockFileEx(
            file.as_raw_handle() as _,
            LOCKFILE_EXCLUSIVE_LOCK,
            0,
            1,
            0,
            &mut overlapped,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

struct StreamingGunzipVerifier {
    gz_hasher: Sha256,
    decoder: Option<GzDecoder<BinaryTempSink>>,
    tmp_path: PathBuf,
}

struct BinaryTempSink {
    file: Option<File>,
    bin_hasher: Sha256,
    written: u64,
    max_bytes: u64,
}

impl Write for BinaryTempSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let next = self.written.saturating_add(buf.len() as u64);
        if next > self.max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("解压后的插件二进制超过 {} 字节安全上限", self.max_bytes),
            ));
        }
        self.file
            .as_mut()
            .expect("BinaryTempSink file 尚未关闭")
            .write_all(buf)?;
        self.bin_hasher.update(buf);
        self.written = next;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if let Some(f) = self.file.as_mut() {
            f.flush()?;
        }
        Ok(())
    }
}

impl StreamingGunzipVerifier {
    fn create(ver_dir: &Path, name: &str) -> Result<Self> {
        std::fs::create_dir_all(ver_dir)
            .with_context(|| format!("创建插件版本目录失败: {}", ver_dir.display()))?;
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = ver_dir.join(format!(
            ".forge-plugin-{name}.tmp.{}.{seq}",
            std::process::id()
        ));
        let file = File::create(&tmp_path)
            .with_context(|| format!("创建插件下载临时文件失败: {}", tmp_path.display()))?;
        let sink = BinaryTempSink {
            file: Some(file),
            bin_hasher: Sha256::new(),
            written: 0,
            max_bytes: MAX_PLUGIN_EXPANDED_BINARY_BYTES,
        };
        Ok(Self {
            gz_hasher: Sha256::new(),
            decoder: Some(GzDecoder::new(sink)),
            tmp_path,
        })
    }

    fn finish_and_close(mut self) -> Result<(PathBuf, String, String)> {
        let decoder = self.decoder.take().expect("decoder 仅在 finish 时消费一次");
        let mut sink = match decoder.finish() {
            Ok(s) => s,
            Err(e) => {
                let _ = std::fs::remove_file(&self.tmp_path);
                bail!("解压插件 gzip 流失败: {e}");
            }
        };
        if sink.written == 0 {
            drop(sink.file.take());
            let _ = std::fs::remove_file(&self.tmp_path);
            bail!("解压后的插件二进制为空（0 字节）");
        }

        let file = sink.file.take().expect("file 仍在 sink 中");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(e) = file.set_permissions(std::fs::Permissions::from_mode(0o755)) {
                drop(file);
                let _ = std::fs::remove_file(&self.tmp_path);
                return Err(anyhow::Error::new(e).context("设置插件 0755 可执行权限失败"));
            }
        }
        if let Err(e) = file.sync_all() {
            drop(file);
            let _ = std::fs::remove_file(&self.tmp_path);
            return Err(anyhow::Error::new(e).context("插件临时文件 sync_all 失败"));
        }
        drop(file);

        let gz_sha = hex_encode(std::mem::take(&mut self.gz_hasher).finalize());
        let bin_sha = hex_encode(sink.bin_hasher.finalize());
        Ok((self.tmp_path.clone(), gz_sha, bin_sha))
    }
}

impl Write for StreamingGunzipVerifier {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.gz_hasher.update(buf);
        self.decoder
            .as_mut()
            .expect("decoder 尚未关闭")
            .write_all(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if let Some(d) = self.decoder.as_mut() {
            d.flush()?;
        }
        Ok(())
    }
}

impl Drop for StreamingGunzipVerifier {
    fn drop(&mut self) {
        if self.decoder.is_some() {
            drop(self.decoder.take());
            let _ = std::fs::remove_file(&self.tmp_path);
        }
    }
}

async fn download_and_install_under_lock(
    mgr: &ManagerClient,
    plugin_dir: &Path,
    name: &str,
    version: &str,
    platform: &str,
    expected_asset_sha256: &str,
) -> Result<(String, PathBuf, PathBuf, String)> {
    let _lock = PluginDirLock::acquire(plugin_dir).await?;

    if let Some(valid) = verify_cached_plugin_with_meta(plugin_dir, name, version)? {
        return Ok(valid);
    }

    let ver_dir = plugin_dir.join(version);
    let dl = mgr
        .stream_plugin_release_to_writer(name, version, platform, || {
            StreamingGunzipVerifier::create(&ver_dir, name)
        })
        .await?;

    let (verifier, headers) = match dl {
        Ok(pair) => pair,
        Err(rej) => bail!("下载插件 {name}@{version}（{platform}）被拒绝: {rej}"),
    };

    let (tmp_path, actual_gz_sha, actual_bin_sha) = verifier.finish_and_close()?;

    if headers.version != version {
        let _ = std::fs::remove_file(&tmp_path);
        bail!(
            "插件 {name} 下载响应头版本 ({}) 与请求版本 ({version}) 不一致",
            headers.version
        );
    }
    if headers.sha256_expected != expected_asset_sha256 || actual_gz_sha != expected_asset_sha256 {
        let _ = std::fs::remove_file(&tmp_path);
        bail!(
            "🔴 插件 {name}@{version} SHA-256 校验失败：元数据期望 {expected_asset_sha256}，响应头 {}，实收压缩流 {actual_gz_sha}",
            headers.sha256_expected
        );
    }

    let final_bin_path = ver_dir.join(plugin_executable_filename(name));
    if let Err(e) = std::fs::rename(&tmp_path, &final_bin_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(anyhow::Error::new(e).context(format!(
            "原子安装插件二进制失败: {} -> {}",
            tmp_path.display(),
            final_bin_path.display()
        )));
    }

    let meta = CachedPluginMeta {
        name: name.to_string(),
        version: version.to_string(),
        platform: platform.to_string(),
        gz_sha256: actual_gz_sha,
        binary_sha256: actual_bin_sha.clone(),
        detected_protocol: None,
        manifest: None,
    };
    let meta_tmp = ver_dir.join(format!(".meta.json.tmp.{}", std::process::id()));
    let meta_final = ver_dir.join("meta.json");
    std::fs::write(&meta_tmp, serde_json::to_vec_pretty(&meta)?)
        .context("写入插件 meta.json 临时文件失败")?;
    std::fs::rename(&meta_tmp, &meta_final).context("原子提交插件 meta.json 失败")?;

    Ok((
        version.to_string(),
        final_bin_path,
        meta_final,
        actual_bin_sha,
    ))
}

pub(crate) fn hash_file_sha256(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_encode(hasher.finalize()))
}

pub(crate) fn hex_encode(bytes: impl AsRef<[u8]>) -> String {
    let mut s = String::with_capacity(bytes.as_ref().len() * 2);
    for b in bytes.as_ref() {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_command_locks_paths_inside_project_root_and_rejects_escapes() {
        let base = std::env::temp_dir().join(format!(
            "forge-client-ws-plugin-lock-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("proj");
        let outside = base.join("outside.py");
        let inside = root.join(".forge/plugins/demo/plugin.py");
        std::fs::create_dir_all(inside.parent().unwrap()).unwrap();
        std::fs::write(&inside, "#!/usr/bin/env python3\n").unwrap();
        std::fs::write(&outside, "print('escape')\n").unwrap();

        // 合法：解释器 + 工程内脚本
        let ok = resolve_workspace_command(
            &root,
            "demo",
            &["python3".into(), ".forge/plugins/demo/plugin.py".into()],
        )
        .unwrap();
        assert_eq!(ok.program, PathBuf::from("python3"));
        assert_eq!(ok.fingerprint_file, std::fs::canonicalize(&inside).unwrap());

        // 合法：相对路径直接可执行文件
        let ok_direct = resolve_workspace_command(
            &root,
            "demo",
            &["./.forge/plugins/demo/plugin.py".into()],
        )
        .unwrap();
        assert_eq!(ok_direct.program, std::fs::canonicalize(&inside).unwrap());

        // 拒绝：相对父目录逃逸
        assert!(resolve_workspace_command(
            &root,
            "demo",
            &["python3".into(), "../outside.py".into()]
        )
        .is_err());

        // 拒绝：绝对路径逃逸
        assert!(resolve_workspace_command(
            &root,
            "demo",
            &["python3".into(), outside.display().to_string()]
        )
        .is_err());
        assert!(resolve_workspace_command(&root, "demo", &[outside.display().to_string()]).is_err());

        // 拒绝：无工程内入口文件（如 python3 -c ...）
        assert!(resolve_workspace_command(
            &root,
            "demo",
            &["python3".into(), "-c".into(), "print(1)".into()]
        )
        .is_err());

        // 拒绝：符号链接逃逸到工程外
        #[cfg(unix)]
        {
            let sym = root.join(".forge/plugins/demo/evil-link.py");
            std::os::unix::fs::symlink(&outside, &sym).unwrap();
            assert!(resolve_workspace_command(
                &root,
                "demo",
                &["python3".into(), ".forge/plugins/demo/evil-link.py".into()]
            )
            .is_err());
        }

        let _ = std::fs::remove_dir_all(&base);
    }
}
