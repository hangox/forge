//! 本地有效源码计划 + 与 runner 侧 manifest 的差异比对（docs/client/03「同步引擎的决策树」①②）。
//! 一次扫描同时决定普通文件、内部 symlink 和外部 symlink 的物化结果；full tar 与 changeset
//! 共同消费这份计划，避免各自重新解引用后语义分叉。计划中的 source path 与物化统计只留在
//! client，不进入 runner wire；runner 仍只接收既有 File/Symlink 条目。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use serde::ser::SerializeStruct;
use forge_proto::generated::manifest_response::{ManifestResponse, ManifestResponseEntriesItem};
use walkdir::WalkDir;

/// docs/design/26 阶段 2（任务 1，2026-09-07）：本地条目现在有两种形状——普通文件（原有的
/// mtime/size/mode 三元组）和符号链接（自身存的目标字符串）。用 enum 而不是"摊平成一堆
/// Option 字段"（§67：镜像协议侧 `manifestEntry` 的 discriminated union 设计，
/// `manager/schema/entities.ts` 已经有同构先例 `imageSourceConfig`），编译器强制每个
/// 消费点显式处理两个分支，不会有人漏写一个分支还能编译通过。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalEntry {
    File {
        mtime_ms: u64,
        size: u64,
        /// POSIX 权限位低 9 位（`& 0o777`，跟 `full_tar.rs` 同一个掩码理由：docs/runner/01
        /// 「B7-a：mode 必须参与比对」，且 setuid/setgid/sticky 不该参与、也不该被发送）。
        mode: i64,
        /// 实测内容 sha256（小写 hex，无 `sha256:` 前缀）。design/43 §4.2：可信内容身份，
        /// 用于判同（mtime 不同但 hash 相同 ⇒ 不重传）。`None` = 未计算/读失败 ⇒ unknown，
        /// 不得当作字节一致。`build_local` 构建计划时计算；单测可直接填充。
        content_hash: Option<String>,
    },
    /// 工程内部符号链接自身存的目标字符串，**原样保留**——不 canonicalize、不解析、不判断
    /// 目标是否存在（`std::fs::read_link` 天然就是这个语义：读的是链接自身的内容，不会跟随它）。
    /// 相对路径（`Versions/Current/Headers` 这类 iOS framework 骨架用的写法）必须原样传，
    /// 转成绝对路径会让 runner 侧重建出一个指向宿主机绝对路径、而不是工程内相对结构的链接。
    /// 没有 mtime/size/mode——比较"相同"只看 `link_target` 是否相等（见 `entry_matches`）。
    Symlink {
        link_target: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct MaterializedLinkReport {
    pub logical_path: String,
    pub link_target: PathBuf,
    pub resolved_source: PathBuf,
    pub output_files: u64,
    pub logical_bytes: u64,
    pub unique_source_bytes: u64,
    pub outcome: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
pub struct MaterializationReport {
    pub external_links: Vec<MaterializedLinkReport>,
    pub unique_source_bytes: u64,
    pub logical_expanded_bytes: u64,
}

fn report_path(path: &Path) -> (String, bool) {
    (path.to_string_lossy().into_owned(), path.to_str().is_none())
}

impl serde::Serialize for MaterializedLinkReport {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let (link_target, target_lossy) = report_path(&self.link_target);
        let (resolved_source, source_lossy) = report_path(&self.resolved_source);
        let mut state = serializer.serialize_struct("MaterializedLinkReport", 9)?;
        state.serialize_field("logical_path", &self.logical_path)?;
        state.serialize_field("link_target", &link_target)?;
        state.serialize_field("resolved_source", &resolved_source)?;
        state.serialize_field("output_files", &self.output_files)?;
        state.serialize_field("logical_bytes", &self.logical_bytes)?;
        state.serialize_field("unique_source_bytes", &self.unique_source_bytes)?;
        state.serialize_field("outcome", &self.outcome)?;
        state.serialize_field("error", &self.error)?;
        state.serialize_field("path_lossy", &(target_lossy || source_lossy))?;
        state.end()
    }
}

impl serde::Serialize for MaterializationReport {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let paths_lossy = self.external_links.iter().any(|link| {
            link.link_target.to_str().is_none() || link.resolved_source.to_str().is_none()
        });
        let mut state = serializer.serialize_struct("MaterializationReport", 4)?;
        state.serialize_field("external_links", &self.external_links)?;
        state.serialize_field("unique_source_bytes", &self.unique_source_bytes)?;
        state.serialize_field("logical_expanded_bytes", &self.logical_expanded_bytes)?;
        state.serialize_field("paths_lossy", &paths_lossy)?;
        state.end()
    }
}

/// 标记同步编码期间源快照失效。它是 client 内部的控制流类型，不进入 wire；调用方用类型
/// 判定是否可以重新规划，不能依赖展示文案中的字面量。
#[derive(Debug)]
pub(crate) struct SourceChanged {
    message: String,
}

impl SourceChanged {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self { message: message.into() }
    }
}

impl std::fmt::Display for SourceChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SOURCE_CHANGED: {}", self.message)
    }
}

impl std::error::Error for SourceChanged {}

pub(crate) fn source_changed(message: impl Into<String>) -> anyhow::Error {
    SourceChanged::new(message).into()
}

fn source_changed_with_context(context: impl Into<String>, source: anyhow::Error) -> anyhow::Error {
    source_changed(format!("{}: {source:#}", context.into()))
}

#[derive(Debug)]
pub struct EffectiveSourcePlanError {
    pub report: MaterializationReport,
    pub source: anyhow::Error,
}

impl std::fmt::Display for EffectiveSourcePlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "有效源码计划失败: {:#}", self.source)
    }
}

impl std::error::Error for EffectiveSourcePlanError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

#[derive(Debug, Clone, Default)]
pub struct LocalManifest {
    pub entries: BTreeMap<String, LocalEntry>,
    /// 物化文件的 client-side source path；普通工程文件不填，编码时回退到 project_root/path。
    pub source_paths: BTreeMap<String, PathBuf>,
    /// 物化目录的逻辑路径；full tar 需要它表达空目录和目录形态，runner manifest 仍只记录叶子。
    pub(crate) directories: BTreeSet<String>,
    /// 编码前后校验源文件身份与元数据；只存在于 client，不进入 runner wire。
    pub(crate) source_snapshots: BTreeMap<String, SourceSnapshot>,
    /// 外部逻辑链接自身与 resolved source 的身份快照；只存在于 client，不进入 runner wire。
    pub(crate) external_link_snapshots: BTreeMap<String, ExternalLinkSnapshot>,
    pub materialization: MaterializationReport,
}

/// 单条目比对：这是 `diff()` 与内容判同的**唯一**判据（design/43 §4.2）。
///
/// 写成共享函数而不是各处各写一遍，是因为"该跳过的没跳过"和"该传的没传"是两类方向相反、
/// 且都"错了但什么都不响"的缺陷。让各处引用同一个函数，保证语义永远一致。
///
/// **类型不同（file↔symlink）本身就是"不匹配"**——一个路径从普通文件被替换成符号链接
/// （或反过来），直接落进"需要重推"这一个桶。
///
/// **文件内容判同（design/43 REQ-03）**：
/// - 远端有可信 `sha256`：与本地 `content_hash` 比。相等 ⇒ 相同（mtime 可不同，S08
///   checkout/touch 不重传正文）；不等 ⇒ 不同（即使 metadata 全同，S09 同长度改内容）。
/// - 远端无 `sha256`（未计算 / 构建后已失效 / 旧 runner）：**不把 metadata 相同当字节一致**，
///   按 unknown 处理 ⇒ 不允许 skip。调用方应把该路径放进 upsert 重新建立内容身份。
/// - mtime **不能单独授权跳过**：它只是元数据，不是内容证明。
/// - 本地 `content_hash` 为 `None`（未计算/读失败）同样按 unknown，不猜相同。
///
/// symlink 分支不看 hash——它的"内容"就是 `link_target` 字符串。
pub fn entry_matches(remote: &ManifestResponseEntriesItem, local: &LocalEntry) -> bool {
    match (remote, local) {
        (
            ManifestResponseEntriesItem::File { mode, size, sha256, .. },
            LocalEntry::File { mode: local_mode, size: local_size, content_hash, .. },
        ) => {
            if *mode != *local_mode || *size != *local_size {
                return false;
            }
            match (sha256, content_hash) {
                (Some(remote_hash), Some(local_hash)) => remote_hash.as_str() == local_hash.as_str(),
                // 任一侧 hash 缺失 ⇒ unknown，不把 metadata 相同当字节一致。
                _ => false,
            }
        }
        (ManifestResponseEntriesItem::Symlink { link_target, .. }, LocalEntry::Symlink { link_target: local_target }) => {
            **link_target == *local_target
        }
        _ => false,
    }
}

/// `dev+inode` 在当前递归展开栈内用于发现回到祖先目录的循环；它不是全局去重键。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum SourceIdentity {
    #[cfg(unix)]
    Unix { dev: u64, ino: u64 },
    #[cfg(not(unix))]
    Path(PathBuf),
}

/// 规划时记录的文件身份与元数据。`LocalEntry` 的 size/mtime/mode 用于 runner manifest
/// 比对；这里额外保存 dev+ino，防止规划后文件被原子替换成“大小和时间恰好一样”的另一份内容。
/// 该信息只在 client 内部使用，不进入同步协议；ctime 是 Unix/macOS 文件系统的变更时间，
/// 用来捕获内容被原子替换后又把 mtime/size/mode 伪造成旧值的情况。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SourceSnapshot {
    pub(crate) len: u64,
    pub(crate) mtime_ms: u64,
    pub(crate) ctime_ns: Option<i128>,
    pub(crate) mode: i64,
    #[cfg(unix)]
    pub(crate) dev: u64,
    #[cfg(unix)]
    pub(crate) ino: u64,
    #[cfg(not(unix))]
    pub(crate) path: PathBuf,
}

/// 外部逻辑链接的两端身份：链接自身保留原始 target 与 lstat 快照，解析后源保留 canonical
/// 路径与 metadata 快照；两者都只在本次同步的 client 计划内使用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExternalLinkSnapshot {
    pub(crate) target: PathBuf,
    pub(crate) link_metadata: SourceSnapshot,
    pub(crate) resolved_source: PathBuf,
    pub(crate) resolved_metadata: SourceSnapshot,
}

fn metadata_mtime_ms(metadata: &std::fs::Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn metadata_ctime_ns(metadata: &std::fs::Metadata) -> Option<i128> {
    #[cfg(unix)]
    {
        Some(metadata.ctime() as i128 * 1_000_000_000 + metadata.ctime_nsec() as i128)
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        None
    }
}

pub(crate) fn source_snapshot(_path: &Path, metadata: &std::fs::Metadata) -> SourceSnapshot {
    #[cfg(unix)]
    {
        SourceSnapshot {
            len: metadata.len(),
            mtime_ms: metadata_mtime_ms(metadata),
            ctime_ns: metadata_ctime_ns(metadata),
            mode: super::full_tar::unix_mode(metadata) as i64 & 0o777,
            dev: metadata.dev(),
            ino: metadata.ino(),
        }
    }
    #[cfg(not(unix))]
    {
        SourceSnapshot {
            len: metadata.len(),
            mtime_ms: metadata_mtime_ms(metadata),
            ctime_ns: metadata_ctime_ns(metadata),
            mode: super::full_tar::unix_mode(metadata) as i64 & 0o777,
            path: _path.to_path_buf(),
        }
    }
}

/// 验证所有外部逻辑链接及其有效源码仍与计划一致。除了链接自身的 target/dev/ino/ctime
/// 外，还检查 canonicalized 的 resolved source 身份与元数据，并检查该外链展开出的每个叶子源。
/// full/changeset 在编码前后各调用一次；叶子读取期间仍由 `ensure_source_stable` 做前后检查。
/// 覆盖边界：本函数只验证**计划内**的链接与叶子源没变。plan 之后在外部树里新增的文件不在
/// 计划内，因此不会被这里发现——那不是漏检，是快照的时间点：manifest 与 tar 都不含它，
/// 两份账本一致，下一次同步会带上（2026-09-10 独立复核走到这里三次，故记下）。
pub(crate) fn ensure_external_links_stable(
    local: &LocalManifest,
    project_root: &Path,
    phase: &str,
) -> Result<()> {
    for (logical_path, planned) in &local.external_link_snapshots {
        let link_path = project_root.join(logical_path);
        let metadata = match std::fs::symlink_metadata(&link_path) {
            Ok(metadata) => metadata,
            Err(err) => {
                return Err(source_changed_with_context(
                    format!("读取外部符号链接元数据失败: logical={logical_path} link={}", link_path.display()),
                    anyhow::Error::new(err),
                ));
            }
        };
        if !metadata.file_type().is_symlink() {
            return Err(source_changed(format!("外部符号链接自身不再是 symlink: logical={logical_path} phase={phase}")));
        }
        let target = match std::fs::read_link(&link_path) {
            Ok(target) => target,
            Err(err) => {
                return Err(source_changed_with_context(
                    format!("读取外部符号链接 target 失败: logical={logical_path} link={}", link_path.display()),
                    anyhow::Error::new(err),
                ));
            }
        };
        let current_link = source_snapshot(&link_path, &metadata);
        if target != planned.target || current_link != planned.link_metadata {
            return Err(source_changed(format!("外部符号链接自身在{phase}阶段发生变化: logical={logical_path} link={}", link_path.display())));
        }

        let attempted_source = link_path
            .parent()
            .unwrap_or(&link_path)
            .join(&target);
        let resolved_source = match attempted_source.canonicalize() {
            Ok(resolved_source) => resolved_source,
            Err(err) => {
                return Err(source_changed_with_context(
                    format!("重新解析外部符号链接失败: logical={logical_path} target={}", target.display()),
                    anyhow::Error::new(err),
                ));
            }
        };
        if resolved_source != planned.resolved_source {
            return Err(source_changed(format!("外部符号链接解析源在{phase}阶段发生变化: logical={logical_path} planned={} actual={}", planned.resolved_source.display(), resolved_source.display())));
        }
        let resolved_metadata = match std::fs::symlink_metadata(&resolved_source) {
            Ok(metadata) => metadata,
            Err(err) => {
                return Err(source_changed_with_context(
                    format!("读取解析后外部源元数据失败: logical={logical_path} source={}", resolved_source.display()),
                    anyhow::Error::new(err),
                ));
            }
        };
        let current_resolved = source_snapshot(&resolved_source, &resolved_metadata);
        if current_resolved != planned.resolved_metadata {
            return Err(source_changed(format!("外部解析源在{phase}阶段发生变化: logical={logical_path} source={}", resolved_source.display())));
        }

        let logical_prefix = format!("{logical_path}/");
        for (leaf_logical, source_path) in &local.source_paths {
            if leaf_logical != logical_path && !leaf_logical.starts_with(&logical_prefix) {
                continue;
            }
            let leaf_metadata = match std::fs::symlink_metadata(source_path) {
                Ok(metadata) => metadata,
                Err(err) => {
                    return Err(source_changed_with_context(
                        format!("读取物化叶子源元数据失败: logical={leaf_logical} source={}", source_path.display()),
                        anyhow::Error::new(err),
                    ));
                }
            };
            ensure_source_stable(local, leaf_logical, source_path, &leaf_metadata, phase)?;
        }
    }
    Ok(())
}

/// 在编码前后校验同一份计划对应的源文件仍是同一个文件、长度和元数据没有变化。
/// 规划后源被原子替换或在读取期间增长/缩短都返回 `SOURCE_CHANGED`；调用方可据此最多
/// 重新规划一次，不能把两个版本拼进同一份 tar/body。
pub(crate) fn ensure_source_stable(
    local: &LocalManifest,
    logical_path: &str,
    source_path: &Path,
    metadata: &std::fs::Metadata,
    phase: &str,
) -> Result<()> {
    if !metadata.file_type().is_file() {
        return Err(source_changed(format!("源文件不再是普通文件: logical={logical_path} source={} phase={phase}", source_path.display())));
    }
    let Some(LocalEntry::File { size, .. }) = local.entries.get(logical_path) else {
        return Err(source_changed(format!("计划中找不到普通文件: logical={logical_path} phase={phase}")));
    };
    let current = source_snapshot(source_path, metadata);
    let planned_snapshot_matches = local.source_snapshots.get(logical_path).is_none_or(|planned| planned == &current);
    if current.len != *size || !planned_snapshot_matches {
        return Err(source_changed(format!("源文件在{phase}阶段发生变化: logical={logical_path} source={} planned_size={} actual_size={}", source_path.display(), size, current.len)));
    }
    Ok(())
}

fn source_identity(path: &Path, metadata: &std::fs::Metadata) -> SourceIdentity {
    #[cfg(unix)]
    {
        let _ = path;
        SourceIdentity::Unix { dev: metadata.dev(), ino: metadata.ino() }
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        SourceIdentity::Path(path.to_path_buf())
    }
}

/// 复用 runner `sync/fsmeta.rs` 的纯词法判据：只判断 target 从 link 的相对父目录出发是否
/// 走出当前复制域，不触碰目标文件系统。内部悬空链接因此仍保持旧行为。
pub(crate) fn symlink_target_within_root(link_rel: &Path, target: &Path) -> bool {
    if target.is_absolute() {
        return false;
    }
    let mut depth = link_rel
        .parent()
        .into_iter()
        .flat_map(Path::components)
        .filter(|component| matches!(component, std::path::Component::Normal(_)))
        .count() as i64;
    for component in target.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => depth -= 1,
            std::path::Component::Normal(_) => depth += 1,
            std::path::Component::RootDir | std::path::Component::Prefix(_) => return false,
        }
        if depth < 0 {
            return false;
        }
    }
    true
}

fn file_metadata(path: &Path, logical_path: &str) -> Result<std::fs::Metadata> {
    let metadata = std::fs::symlink_metadata(path)
        .with_context(|| format!("读取物化源元数据失败: logical={logical_path} source={}", path.display()))?;
    if !metadata.file_type().is_file() {
        bail!("物化源不是普通文件: logical={logical_path} source={}", path.display());
    }
    Ok(metadata)
}

fn logical_child(parent: &str, child: &std::ffi::OsStr) -> Result<String> {
    let child = child
        .to_str()
        .with_context(|| format!("物化源文件名包含非 UTF-8 字符: {child:?}"))?;
    Ok(if parent.is_empty() { child.to_string() } else { format!("{parent}/{child}") })
}

fn add_materialized_file(
    plan: &mut LocalManifest,
    logical_path: &str,
    source_path: &Path,
    index: &super::mode::GitIndex,
    seen_sources: &mut BTreeSet<SourceIdentity>,
    link_report: &mut MaterializedLinkReport,
    max_materialized_bytes: u64,
) -> Result<()> {
    let metadata = file_metadata(source_path, logical_path)?;
    let next_total = plan
        .materialization
        .logical_expanded_bytes
        .checked_add(metadata.len())
        .ok_or_else(|| anyhow!("物化字节数溢出: logical={logical_path}"))?;
    if next_total > max_materialized_bytes {
        bail!(
            "物化字节数超过上限: logical={logical_path} source={} contribution={} cumulative={} limit={}",
            source_path.display(),
            metadata.len(),
            next_total,
            max_materialized_bytes,
        );
    }
    let mtime_ms = metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    // 单一 mode 来源（docs/design/34 §3.3）：物化出来的叶子文件与工程内的普通文件走**同一个**
    // 判定函数，否则 manifest 说 0644、tar 说 0755 这种分叉会从两条路径各自的"局部正确"里长出来。
    let mode = super::mode::resolve_file_mode(logical_path, source_path, &metadata, index) as i64;
    let content_hash = hash_file_sha256(source_path);
    plan.entries.insert(logical_path.to_string(), LocalEntry::File { mtime_ms, size: metadata.len(), mode, content_hash });
    plan.source_paths.insert(logical_path.to_string(), source_path.to_path_buf());
    plan.source_snapshots.insert(logical_path.to_string(), source_snapshot(source_path, &metadata));
    plan.materialization.logical_expanded_bytes = next_total;
    let identity = source_identity(source_path, &metadata);
    if seen_sources.insert(identity) {
        plan.materialization.unique_source_bytes = plan.materialization.unique_source_bytes.saturating_add(metadata.len());
        link_report.unique_source_bytes += metadata.len();
    }
    link_report.output_files += 1;
    link_report.logical_bytes += metadata.len();
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn expand_external_node(
    source_root: &Path,
    source_path: &Path,
    logical_path: &str,
    exclude: &globset::GlobSet,
    index: &super::mode::GitIndex,
    plan: &mut LocalManifest,
    stack: &mut BTreeSet<SourceIdentity>,
    seen_sources: &mut BTreeSet<SourceIdentity>,
    link_report: &mut MaterializedLinkReport,
    max_materialized_bytes: u64,
) -> Result<()> {
    let metadata = std::fs::symlink_metadata(source_path)
        .with_context(|| format!("读取物化源失败: logical={logical_path} source={}", source_path.display()))?;
    if metadata.file_type().is_file() {
        return add_materialized_file(plan, logical_path, source_path, index, seen_sources, link_report, max_materialized_bytes);
    }
    if metadata.file_type().is_symlink() {
        let target = std::fs::read_link(source_path)
            .with_context(|| format!("读取嵌套符号链接目标失败: logical={logical_path} source={}", source_path.display()))?;
        let source_rel = source_path
            .strip_prefix(source_root)
            .with_context(|| format!("计算嵌套物化路径失败: source={}", source_path.display()))?;
        if symlink_target_within_root(source_rel, &target) {
            let target = target
                .to_str()
                .with_context(|| format!("内部符号链接目标包含非 UTF-8 字符: logical={logical_path}"))?
                .to_string();
            if !exclude.is_match(logical_path) {
                plan.entries.insert(logical_path.to_string(), LocalEntry::Symlink { link_target: target });
            }
            return Ok(());
        }
        let resolved = source_path
            .parent()
            .unwrap_or(source_path)
            .join(&target)
            .canonicalize()
            .with_context(|| format!("解析嵌套外部符号链接失败: logical={logical_path} target={}", target.display()))?;
        let next_source_root = if resolved.is_dir() {
            resolved.clone()
        } else {
            resolved.parent().unwrap_or(&resolved).to_path_buf()
        };
        // 复用当前外部目录展开栈；重新调用 materialize_external_link 会新建一套 stack，
        // `link -> ..` 这类嵌套外链就能绕过 cycle 检测并无限递归。
        return expand_external_node(
            &next_source_root,
            &resolved,
            logical_path,
            exclude,
            index,
            plan,
            stack,
            seen_sources,
            link_report,
            max_materialized_bytes,
        );
    }
    if !metadata.is_dir() {
        bail!("物化源不是普通文件或目录: logical={logical_path} source={}", source_path.display());
    }

    let identity = source_identity(source_path, &metadata);
    plan.directories.insert(logical_path.to_string());
    if !stack.insert(identity.clone()) {
        bail!("物化外部依赖出现目录循环: logical={logical_path} source={}", source_path.display());
    }
    let mut children = std::fs::read_dir(source_path)
        .with_context(|| format!("读取物化源目录失败: logical={logical_path} source={}", source_path.display()))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    children.sort_by_key(|entry| entry.file_name().to_string_lossy().into_owned());
    for child in children {
        let child_logical = logical_child(logical_path, &child.file_name())?;
        if exclude.is_match(&child_logical) {
            continue;
        }
        expand_external_node(
            source_root,
            &child.path(),
            &child_logical,
            exclude,
            index,
            plan,
            stack,
            seen_sources,
            link_report,
            max_materialized_bytes,
        )?;
    }
    stack.remove(&identity);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn materialize_external_link(
    resolved_source: &Path,
    logical_path: &str,
    link_target: &Path,
    exclude: &globset::GlobSet,
    index: &super::mode::GitIndex,
    plan: &mut LocalManifest,
    seen_sources: &mut BTreeSet<SourceIdentity>,
    max_materialized_bytes: u64,
) -> Result<()> {
    let source_root = if resolved_source.is_dir() {
        resolved_source.to_path_buf()
    } else {
        resolved_source.parent().unwrap_or(resolved_source).to_path_buf()
    };
    let mut link_report = MaterializedLinkReport {
        logical_path: logical_path.to_string(),
        link_target: link_target.to_path_buf(),
        resolved_source: resolved_source.to_path_buf(),
        output_files: 0,
        logical_bytes: 0,
        unique_source_bytes: 0,
        outcome: "ok".to_string(),
        error: None,
    };
    let mut stack = BTreeSet::new();
    let result = expand_external_node(
        &source_root,
        resolved_source,
        logical_path,
        exclude,
        index,
        plan,
        &mut stack,
        seen_sources,
        &mut link_report,
        max_materialized_bytes,
    )
    .with_context(|| {
        format!(
            "物化外部符号链接失败: logical={logical_path} target={} resolved={}",
            link_target.display(),
            resolved_source.display(),
        )
    });
    match result {
        Ok(()) => {
            plan.materialization.external_links.push(link_report);
            Ok(())
        }
        Err(err) => {
            link_report.outcome = "failed".to_string();
            link_report.error = Some(format!("{err:#}"));
            plan.materialization.external_links.push(link_report);
            Err(err)
        }
    }
}

/// 拦截"符号链接被检出成普通文件"（docs/design/34 §3.3、批次 2.5）。
///
/// 为什么必须**失败**而不是继续：Windows 上 `core.symlinks=false`（不带开发者模式的默认值）
/// 时，Git 把符号链接检出一个**普通文件，内容是链接目标字符串**。此时本机 `is_symlink()` 是
/// `false`，只看文件系统会把它当普通文件上传 ⇒ 远端凭空多出一个内容为 `../foo` 的普通文件。
/// 那是**静默的错误产物**：构建可能照样成功，只是产物里多/少了一些东西，没人会去查。
/// 所以这里宁可让同步明确失败，也不猜（也不能猜——"该重建成本地链接还是远端链接"没有可靠答案）。
fn ensure_not_a_materialized_symlink(index: &super::mode::GitIndex, logical_path: &str) -> Result<()> {
    if !super::mode::symlink_materialized_as_file(logical_path, index) {
        return Ok(());
    }
    bail!(
        "符号链接被检出成了普通文件，不能安全同步: {logical_path}\n  \
         Git index 记录这条路径是符号链接（mode 120000），但工作区里它是一个普通文件——\n  \
         内容很可能就是链接目标字符串本身。把它当普通文件传上去，远端会凭空多出一个内容为\n  \
         目标路径的文件，而且不会报任何错。\n  \
         两种成因，对应两种修法：\n  \
         · **Windows 上 `core.symlinks=false` 的检出结果**（默认值，需要开发者模式才能改）：\n  \
           `git config --global core.symlinks true` 之后重新检出这条路径；或换一个符号链接能\n  \
           正常检出的平台同步这个工程。\n  \
         · **你确实是有意把链接换成了普通文件**：那就在本地 `git add {logical_path}` 让 index\n  \
           记下这个新身份（mode 会变成 100644），同步即可继续——本判据看的就是 index。"
    )
}

/// 拦截"只差大小写的两条路径在当前文件系统上其实是同一个文件"。
///
/// index 里同时存在 `Foo.txt` 与 `foo.txt` 时，大小写不敏感的卷（Windows 默认、macOS 默认）
/// 只能存下一份，两条 index 条目都映射到它 ⇒ 继续同步就是在**猜**这条路径对应哪个内容，
/// 而猜错不会有任何提示。这里用一个直接的文件身份探针（不是猜平台）来判：两条路径在本机
/// 是否真的指向同一个文件；大小写敏感的文件系统上是两个独立文件，因此不会误报（Linux CI）。
fn ensure_no_case_collision(
    index: &super::mode::GitIndex,
    project_root: &Path,
    path: &Path,
    logical_path: &str,
    exclude: &globset::GlobSet,
) -> Result<()> {
    if exclude.is_match(logical_path) {
        return Ok(());
    }
    let Some(twin) = index.case_twin(logical_path) else { return Ok(()) };
    if !super::mode::same_directory_entry(path, &project_root.join(twin)) {
        return Ok(());
    }
    bail!(
        "大小写不一致的两条路径在当前文件系统上是同一个文件，无法如实同步: {logical_path} / {twin}\n  \
         两条都记在 Git index 里，但本机不区分大小写 ⇒ 工作区里只有一份文件，两条路径都指向它。\n  \
         继续同步只能二选一，runner 上的产物会与你看到的不一致，而且不会有任何提示。\n  \
         请把其中一条移动/重命名到不冲突的名字后重新提交。"
    )
}

/// 根据原始 exclude 规则构造**严格等价**的安全目录剪枝 `GlobSet`。
///
/// 严格边界：
/// - 只要规则列表存在任意以 `!` 开头的否定规则，保守返回 `None`（不做目录剪枝），避免否定规则重新放行子孙路径时被父目录整棵剪掉；
/// - 仅纳入以 `/**` 结尾且截掉末尾 `/**` 后非空、不以 `/` 结尾的模式（如 `.git/**`、`**/build/**`、`.gradle/**`、`.forge/*/**`）；
/// - 绝不把裸目录规则 `build/` 或 `build` 纳入剪枝集合，严守 "`build/` 不隐式递归排除子文件" 的契约。
pub fn build_safe_dir_prune_set(patterns: &[String]) -> Option<globset::GlobSet> {
    if patterns.iter().any(|p| p.trim_start().starts_with('!')) {
        return None;
    }
    let mut builder = globset::GlobSetBuilder::new();
    let mut added = 0usize;
    for raw in patterns {
        let Some(prefix) = raw.strip_suffix("/**") else {
            continue;
        };
        if prefix.is_empty() || prefix.ends_with('/') {
            continue;
        }
        if let Ok(glob) = globset::Glob::new(prefix) {
            builder.add(glob);
            added += 1;
        }
    }
    if added == 0 {
        return None;
    }
    builder.build().ok()
}

pub(crate) fn should_prune_dir(
    rel_dir: &str,
    dir_prune: Option<&globset::GlobSet>,
    exclude: &globset::GlobSet,
) -> bool {
    let Some(prune) = dir_prune else {
        return false;
    };
    if !prune.is_match(rel_dir) {
        return false;
    }
    // 运行期二次确认：保证在该目录名下追加子路径同样命中真实 exclude GlobSet。
    exclude.is_match(format!("{rel_dir}/__forge_prune_probe__"))
}

pub(crate) fn sync_stat_cache_enabled() -> bool {
    match std::env::var("FORGE_NO_SYNC_CACHE") {
        Ok(v) => !matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"),
        Err(_) => true,
    }
}

pub(crate) fn default_client_stat_cache_path(project_root: &Path) -> Option<PathBuf> {
    use sha2::{Digest, Sha256};
    if !sync_stat_cache_enabled() {
        return None;
    }
    let canonical = project_root.canonicalize().unwrap_or_else(|_| project_root.to_path_buf());
    let digest = Sha256::digest(canonical.to_string_lossy().as_bytes());
    let key: String = digest.iter().take(12).map(|b| format!("{b:02x}")).collect();
    #[cfg(test)]
    {
        Some(std::env::temp_dir().join(format!("forge-client-test-stat-cache-{}", std::process::id())).join(format!("{key}.v1")))
    }
    #[cfg(not(test))]
    {
        let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
        Some(PathBuf::from(home).join(".forge").join("cache").join("sync-stat").join(format!("{key}.v1")))
    }
}

const STAT_CACHE_HEADER: &str = "#forge-stat-cache-v1";
const RACY_CACHE_GUARD_NS: i64 = 5_000_000; // 5ms 窗口，覆盖 Linux 常见 4ms jiffy 滴答下同 tick 覆写竞态

#[derive(Debug, Clone, PartialEq, Eq)]
struct RawFileStat {
    dev: u64,
    ino: u64,
    ctime_ns: i64,
    mtime_ns: i64,
    size: u64,
    fs_mode: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StatCacheRecord {
    dev: u64,
    ino: u64,
    ctime_ns: i64,
    mtime_ns: i64,
    size: u64,
    fs_mode: u32,
    sha256: String,
}

struct ClientStatCache {
    prev_snapshot_started_ns: i64,
    current_snapshot_started_ns: i64,
    entries: HashMap<String, StatCacheRecord>,
}

fn now_unix_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

#[cfg(unix)]
fn extract_raw_file_stat(metadata: &std::fs::Metadata) -> Option<RawFileStat> {
    let ctime_ns = (metadata.ctime() as i128)
        .saturating_mul(1_000_000_000)
        .saturating_add(metadata.ctime_nsec() as i128)
        .clamp(i64::MIN as i128, i64::MAX as i128) as i64;
    let mtime_ns = (metadata.mtime() as i128)
        .saturating_mul(1_000_000_000)
        .saturating_add(metadata.mtime_nsec() as i128)
        .clamp(i64::MIN as i128, i64::MAX as i128) as i64;
    Some(RawFileStat {
        dev: metadata.dev(),
        ino: metadata.ino(),
        ctime_ns,
        mtime_ns,
        size: metadata.len(),
        fs_mode: super::full_tar::unix_mode(metadata),
    })
}

#[cfg(not(unix))]
fn extract_raw_file_stat(_metadata: &std::fs::Metadata) -> Option<RawFileStat> {
    None
}

fn is_cacheable_path(rel: &str) -> bool {
    !rel.contains('\t') && !rel.contains('\n') && !rel.contains('\r')
}

impl ClientStatCache {
    fn load(path: &Path, current_snapshot_started_ns: i64) -> Self {
        let mut out = Self {
            prev_snapshot_started_ns: 0,
            current_snapshot_started_ns,
            entries: HashMap::new(),
        };
        let Ok(raw) = std::fs::read_to_string(path) else {
            return out;
        };
        let mut lines = raw.lines();
        let Some(first) = lines.next() else {
            return out;
        };
        let Some(ts_str) = first.strip_prefix(&format!("{STAT_CACHE_HEADER}\t")) else {
            return out;
        };
        let Ok(prev_ts) = ts_str.parse::<i64>() else {
            return out;
        };
        out.prev_snapshot_started_ns = prev_ts;
        for line in lines {
            if line.is_empty() {
                continue;
            }
            let mut parts = line.split('\t');
            let (Some(rel), Some(dev), Some(ino), Some(ctime_ns), Some(mtime_ns), Some(size), Some(fs_mode), Some(sha256)) = (
                parts.next(),
                parts.next().and_then(|s| s.parse::<u64>().ok()),
                parts.next().and_then(|s| s.parse::<u64>().ok()),
                parts.next().and_then(|s| s.parse::<i64>().ok()),
                parts.next().and_then(|s| s.parse::<i64>().ok()),
                parts.next().and_then(|s| s.parse::<u64>().ok()),
                parts.next().and_then(|s| s.parse::<u32>().ok()),
                parts.next(),
            ) else {
                continue;
            };
            if sha256.len() == 64 && parts.next().is_none() {
                out.entries.insert(
                    rel.to_string(),
                    StatCacheRecord {
                        dev,
                        ino,
                        ctime_ns,
                        mtime_ns,
                        size,
                        fs_mode,
                        sha256: sha256.to_string(),
                    },
                );
            }
        }
        out
    }

    fn lookup(&self, rel: &str, stat: &RawFileStat) -> Option<&str> {
        let rec = self.entries.get(rel)?;
        if rec.dev != stat.dev
            || rec.ino != stat.ino
            || rec.ctime_ns != stat.ctime_ns
            || rec.mtime_ns != stat.mtime_ns
            || rec.size != stat.size
            || rec.fs_mode != stat.fs_mode
        {
            return None;
        }
        // Racy-Cache 防护：文件 ctime 若落在上次扫描时间附近 50ms 内，保守重算一次 sha256。
        if stat.ctime_ns.saturating_add(RACY_CACHE_GUARD_NS) > self.prev_snapshot_started_ns {
            return None;
        }
        Some(rec.sha256.as_str())
    }

    fn store_atomic(&self, path: &Path) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut buf = String::with_capacity(self.entries.len() * 128 + 64);
        use std::fmt::Write as _;
        let _ = writeln!(buf, "{STAT_CACHE_HEADER}\t{}", self.current_snapshot_started_ns);
        for (rel, rec) in &self.entries {
            if !is_cacheable_path(rel) {
                continue;
            }
            let _ = writeln!(
                buf,
                "{rel}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                rec.dev, rec.ino, rec.ctime_ns, rec.mtime_ns, rec.size, rec.fs_mode, rec.sha256
            );
        }
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        if std::fs::write(&tmp, buf.as_bytes()).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

struct PendingFileEntry {
    rel_str: String,
    full_path: PathBuf,
    mtime_ms: u64,
    size: u64,
    mode: i64,
    raw_stat: Option<RawFileStat>,
    source_snapshot: SourceSnapshot,
}

fn parallel_hash_files(paths: &[PathBuf]) -> Vec<Option<String>> {
    if paths.len() < 16 {
        return paths.iter().map(|p| hash_file_sha256(p)).collect();
    }
    let workers = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 8))
        .unwrap_or(4)
        .min(paths.len());
    let next = AtomicUsize::new(0);
    let mut results: Vec<Option<String>> = vec![None; paths.len()];
    let mut chunks: Vec<Vec<(usize, Option<String>)>> = vec![Vec::new(); workers];
    std::thread::scope(|scope| {
        for slot in &mut chunks {
            let next_ref = &next;
            scope.spawn(move || {
                loop {
                    let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                    if idx >= paths.len() {
                        break;
                    }
                    slot.push((idx, hash_file_sha256(&paths[idx])));
                }
            });
        }
    });
    for chunk in chunks {
        for (idx, hash) in chunk {
            results[idx] = hash;
        }
    }
    results
}

/// walk `project_root`，构造一次统一有效源码计划：普通文件、内部 symlink 和外部 symlink
/// 物化后的普通文件都进入同一个 `LocalManifest`；`source_paths` 只在 client 侧记录真实读取源。
/// exclude 必须先于 read_link，内部链接不解析、不 stat，外部链接才会读取并受物化预算约束。
pub fn build_local_with_materialization(
    project_root: &Path,
    exclude: &globset::GlobSet,
    max_materialized_bytes: u64,
) -> Result<LocalManifest> {
    build_local_with_options(project_root, exclude, max_materialized_bytes, None, None)
}

/// 带严格子树剪枝与可选单机 Stat-Cache 的有效源码计划构建入口。
/// 保证在剪枝/缓存命中场景下与无缓存全扫产出 100% 一致的 `LocalManifest`。
pub fn build_local_with_options(
    project_root: &Path,
    exclude: &globset::GlobSet,
    max_materialized_bytes: u64,
    dir_prune: Option<&globset::GlobSet>,
    stat_cache_path: Option<&Path>,
) -> Result<LocalManifest> {
    // 单一 mode 来源（docs/design/34 §3.3 批次 2.5）：一次同步读一次 Git index，之后
    // manifest / changeset / full tar / watch 全部只经 `sync::mode::resolve_file_mode` 取
    // mode，因此同一个路径不可能在四条路径上得到不同的值。
    let index = super::mode::GitIndex::load(project_root);
    // 非 unix 上索引是 mode 的**唯一**可靠来源：读不到就明确失败，不静默降级成 0644
    // （否则远端要到几十秒后才用一句 `Permission denied` 报出来，没人会想到是 mode 的问题）。
    super::mode::ensure_mode_source_trustworthy(project_root, &index)?;

    let effective_cache_path = stat_cache_path.filter(|_| sync_stat_cache_enabled());
    let snapshot_started_ns = now_unix_ns();
    let prev_cache = effective_cache_path.map(|p| ClientStatCache::load(p, snapshot_started_ns));

    let mut plan = LocalManifest::default();
    let mut pending_files: Vec<PendingFileEntry> = Vec::new();
    let mut next_cache_entries: HashMap<String, StatCacheRecord> =
        prev_cache.as_ref().map_or_else(HashMap::new, |c| HashMap::with_capacity(c.entries.len()));
    let mut cache_dirty = false;
    let mut seen_regular_keys: usize = 0;

    let result: Result<()> = (|| -> Result<()> {
        let mut seen_sources = BTreeSet::new();
        // 固定目录遍历次序，使失败前的部分物化报告不依赖文件系统的枚举顺序。
        let walker = WalkDir::new(project_root)
            .follow_links(false)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|entry| {
                if entry.path() == project_root || !entry.file_type().is_dir() || entry.file_type().is_symlink() {
                    return true;
                }
                let Ok(rel) = entry.path().strip_prefix(project_root) else {
                    return true;
                };
                let Ok(rel_str) = super::full_tar::forward_slash_path(rel) else {
                    return true;
                };
                !should_prune_dir(&rel_str, dir_prune, exclude)
            });

        for entry in walker {
            let entry = entry.context("walk 工程目录失败")?;
            let rel = entry.path().strip_prefix(project_root).context("计算相对路径失败")?;
            let rel_str = super::full_tar::forward_slash_path(rel).context("路径包含非 UTF-8 字符")?;

            if entry.file_type().is_symlink() {
                if exclude.is_match(&rel_str) {
                    continue;
                }
                let link_target = std::fs::read_link(entry.path())
                    .with_context(|| format!("读取符号链接目标失败: {}", entry.path().display()))?;
                let link_metadata = std::fs::symlink_metadata(entry.path())
                    .with_context(|| format!("读取符号链接自身元数据失败: {}", entry.path().display()))?;
                if symlink_target_within_root(rel, &link_target) {
                    let link_target = link_target
                        .to_str()
                        .with_context(|| format!("符号链接目标包含非 UTF-8 字符: {}", entry.path().display()))?
                        .to_string();
                    plan.entries.insert(rel_str, LocalEntry::Symlink { link_target });
                } else {
                    let link_snapshot = source_snapshot(entry.path(), &link_metadata);
                    let attempted_source = entry
                        .path()
                        .parent()
                        .unwrap_or(entry.path())
                        .join(&link_target);
                    let resolved = match attempted_source.canonicalize() {
                        Ok(resolved) => resolved,
                        Err(source) => {
                            plan.materialization.external_links.push(MaterializedLinkReport {
                                logical_path: rel_str.clone(),
                                link_target: link_target.clone(),
                                resolved_source: attempted_source,
                                output_files: 0,
                                logical_bytes: 0,
                                unique_source_bytes: 0,
                                outcome: "failed".to_string(),
                                error: Some(format!("{source:#}")),
                            });
                            return Err(source).with_context(|| format!("解析外部符号链接失败: logical={rel_str} target={}", link_target.display()));
                        }
                    };
                    let resolved_metadata = match std::fs::symlink_metadata(&resolved) {
                        Ok(metadata) => metadata,
                        Err(source) => {
                            let error = anyhow::Error::new(source).context(format!(
                                "读取解析后外部源元数据失败: logical={rel_str} source={}",
                                resolved.display()
                            ));
                            plan.materialization.external_links.push(MaterializedLinkReport {
                                logical_path: rel_str.clone(),
                                link_target: link_target.clone(),
                                resolved_source: resolved.clone(),
                                output_files: 0,
                                logical_bytes: 0,
                                unique_source_bytes: 0,
                                outcome: "failed".to_string(),
                                error: Some(format!("{error:#}")),
                            });
                            return Err(error);
                        }
                    };
                    plan.external_link_snapshots.insert(
                        rel_str.clone(),
                        ExternalLinkSnapshot {
                            target: link_target.clone(),
                            link_metadata: link_snapshot,
                            resolved_source: resolved.clone(),
                            resolved_metadata: source_snapshot(&resolved, &resolved_metadata),
                        },
                    );
                    materialize_external_link(&resolved, &rel_str, &link_target, exclude, &index, &mut plan, &mut seen_sources, max_materialized_bytes)?;
                }
                continue;
            }
            if entry.file_type().is_dir() {
                ensure_no_case_collision(&index, project_root, entry.path(), &rel_str, exclude)?;
            }
            if !entry.file_type().is_file() || exclude.is_match(&rel_str) {
                continue;
            }
            // 🔴 符号链接**身份**失配：index 说是链接、工作区里却是普通文件。必须在把它当普通
            // 文件之前拦下来（详见函数说明与 docs/design/34 §3.3）。
            ensure_not_a_materialized_symlink(&index, &rel_str)?;
            ensure_no_case_collision(&index, project_root, entry.path(), &rel_str, exclude)?;
            let metadata = entry.metadata().context("读取文件元数据失败")?;
            let mtime_ms = metadata
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            // 与 `add_materialized_file`、`watch/engine.rs` 同一个函数——单一 mode 来源。
            let mode = super::mode::resolve_file_mode(&rel_str, entry.path(), &metadata, &index) as i64;
            let raw_stat = extract_raw_file_stat(&metadata);
            let snap = source_snapshot(entry.path(), &metadata);
            let size = metadata.len();

            if let (Some(cache), Some(rs)) = (&prev_cache, &raw_stat) {
                seen_regular_keys += 1;
                if let Some(hit_sha) = cache.lookup(&rel_str, rs) {
                    let sha = hit_sha.to_string();
                    next_cache_entries.insert(
                        rel_str.clone(),
                        StatCacheRecord {
                            dev: rs.dev,
                            ino: rs.ino,
                            ctime_ns: rs.ctime_ns,
                            mtime_ns: rs.mtime_ns,
                            size: rs.size,
                            fs_mode: rs.fs_mode,
                            sha256: sha.clone(),
                        },
                    );
                    plan.entries.insert(
                        rel_str.clone(),
                        LocalEntry::File { mtime_ms, size, mode, content_hash: Some(sha) },
                    );
                    plan.source_snapshots.insert(rel_str, snap);
                    continue;
                }
            }

            cache_dirty = true;
            pending_files.push(PendingFileEntry {
                rel_str,
                full_path: entry.path().to_path_buf(),
                mtime_ms,
                size,
                mode,
                raw_stat,
                source_snapshot: snap,
            });
        }

        if !pending_files.is_empty() {
            let paths: Vec<PathBuf> = pending_files.iter().map(|p| p.full_path.clone()).collect();
            let hashes = parallel_hash_files(&paths);
            for (item, content_hash) in pending_files.into_iter().zip(hashes) {
                if let (Some(_), Some(rs), Some(sha)) = (&prev_cache, &item.raw_stat, &content_hash) {
                    next_cache_entries.insert(
                        item.rel_str.clone(),
                        StatCacheRecord {
                            dev: rs.dev,
                            ino: rs.ino,
                            ctime_ns: rs.ctime_ns,
                            mtime_ns: rs.mtime_ns,
                            size: rs.size,
                            fs_mode: rs.fs_mode,
                            sha256: sha.clone(),
                        },
                    );
                }
                plan.entries.insert(
                    item.rel_str.clone(),
                    LocalEntry::File {
                        mtime_ms: item.mtime_ms,
                        size: item.size,
                        mode: item.mode,
                        content_hash,
                    },
                );
                plan.source_snapshots.insert(item.rel_str, item.source_snapshot);
            }
        }

        Ok(())
    })();
    match result {
        Ok(()) => {
            if let (Some(path), Some(prev)) = (effective_cache_path, prev_cache)
                && (cache_dirty || prev.entries.len() != seen_regular_keys)
            {
                let sealed_ns = now_unix_ns();
                let next_cache = ClientStatCache {
                    prev_snapshot_started_ns: sealed_ns,
                    current_snapshot_started_ns: sealed_ns,
                    entries: next_cache_entries,
                };
                next_cache.store_atomic(path);
            }
            Ok(plan)
        }
        Err(source) => Err(EffectiveSourcePlanError { report: plan.materialization.clone(), source }.into()),
    }
}

/// 统一有效源码计划的公开语义别名。计划内容目前由 `LocalManifest` 承载，避免为 source path
/// 和统计报告再复制一份条目模型；三种编码路径只接收这一份计划。
pub type EffectiveSourcePlan = LocalManifest;

pub fn build_effective_source_plan(
    project_root: &Path,
    exclude: &globset::GlobSet,
    max_materialized_bytes: u64,
) -> Result<EffectiveSourcePlan> {
    build_local_with_materialization(project_root, exclude, max_materialized_bytes)
}

/// 默认物化预算由 client 统一持有；实际工程配置通过 `build_local_with_materialization` 传入。
pub fn build_local(project_root: &Path, exclude: &globset::GlobSet) -> Result<LocalManifest> {
    build_local_with_materialization(project_root, exclude, crate::config::project::DEFAULT_MAX_MATERIALIZED_BYTES)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ManifestDiff {
    /// 新增或有差异（mtime/size/mode 任一不同）的路径，按路径升序——顺序稳定是为了
    /// `changeset.rs` 打包时可预测，不是必需但方便测试断言。
    pub upserts: Vec<String>,
    /// 本地已经没有、但 runner 侧还记着的路径。
    pub deletes: Vec<String>,
}

impl ManifestDiff {
    pub fn total_changed(&self) -> usize {
        self.upserts.len() + self.deletes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.upserts.is_empty() && self.deletes.is_empty()
    }
}

/// `ManifestResponseEntriesItem` 的 `path` 在两个分支里都存在，但作为 enum 字段不能直接
/// `e.path` 取——typify 对 discriminated union 生成的是两个变体各自的匿名字段集合，没有
/// 跨变体共享字段的直接访问语法，这个函数把"取 path"这个动作收在一个地方。
pub fn remote_entry_path(entry: &ManifestResponseEntriesItem) -> &str {
    match entry {
        ManifestResponseEntriesItem::File { path, .. } => path,
        ManifestResponseEntriesItem::Symlink { path, .. } => path,
    }
}

/// `local` 是"应该是什么"的权威（本地磁盘的当前状态），`remote` 是 runner 通过
/// `GET .../manifest` 返回的"runner 认为现在是什么"——diff 的方向永远是"把 remote 变成
/// local"，跟 docs/client/03「sync-now 的成功条件」里"`local_manifest` 是本地是什么的
/// 真相"这句话一致。
///
/// **比较域是 `keys(L) ∪ keys(R)`**（design/43 §4.1）：本地有、远端无 ⇒ upsert；远端有、
/// 本地无 ⇒ delete；两边都有 ⇒ 按 [`entry_matches`] 内容判同。Git 状态不得裁剪这个候选域。
pub fn diff(local: &LocalManifest, remote: &ManifestResponse) -> ManifestDiff {
    let remote_entries: BTreeMap<&str, &ManifestResponseEntriesItem> =
        remote.entries.iter().map(|e| (remote_entry_path(e), e)).collect();

    let mut upserts = Vec::new();
    for (path, entry) in &local.entries {
        match remote_entries.get(path.as_str()) {
            Some(remote_entry) if entry_matches(remote_entry, entry) => {
                // 内容身份证明一致，不需要重推。
            }
            _ => upserts.push(path.clone()),
        }
    }

    let mut deletes = Vec::new();
    for path in remote_entries.keys() {
        if !local.entries.contains_key(*path) {
            deletes.push((*path).to_string());
        }
    }

    ManifestDiff { upserts, deletes }
}

/// 读取文件内容并算 sha256（十六进制小写，无 `sha256:` 前缀，与 changeset meta 同一口径）。
/// 读失败返回 `None`——调用方必须把 `None` 当 unknown，不能当"空内容"或"相同"。
pub(crate) fn hash_file_sha256(path: &Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher).ok()?;
    Some(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// `sync-files.json` 的单条操作类型（阶段 2B，界面「同步文件」面板的数据源）。
/// 字面量就是 `A`/`M`/`D`——与设计稿的行首标记一致，前端不必再映射一次。
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub enum SyncFileOp {
    /// 远端没有这个路径（新增）。
    #[serde(rename = "A")]
    Added,
    /// 远端有、但内容/元数据不同（修改）。
    #[serde(rename = "M")]
    Modified,
    /// 远端有、本地已经没了（删除）。
    #[serde(rename = "D")]
    Deleted,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SyncFileEntry {
    pub path: String,
    pub op: SyncFileOp,
    /// 本地清单里的字节数。⚠️ 符号链接**记 0**：它在清单里没有 size 字段（比较只看
    /// `link_target`），编一个数字会让"字节合计"对不上任何真实的东西。
    pub bytes: u64,
}

/// 一次同步的改动摘要（写进 `~/.forge/history/<id>/sync-files.json`）。
///
/// **为什么除 `entries` 之外还要三个计数**：`entries` 会被 [`SYNC_FILES_CAP`] 截断，
/// 截断后前端仍要显示"这次同步了 1200 个文件"——只给截断后的列表，用户会以为同步只动了
/// 500 个（§105：截断/采样撑不起全称命题，那就把全称计数单独交出去）。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SyncFilesSummary {
    pub entries: Vec<SyncFileEntry>,
    pub added: usize,
    pub modified: usize,
    pub deleted: usize,
    /// `entries` 是否被截断（真值时 `added + modified + deleted` 才是全量）。
    pub truncated: bool,
}

/// 清单条数上限：那个面板本来就只展示一部分，而大工程（几万文件）写一份完整清单会让
/// `sync-files.json` 变成 MB 级负担（按每条约 100 字节估算，几万条就是数 MB）。
///
/// 🔴 **2026-09-14 更正一处曾经写在这里、已被实测推翻的理由**：原文写的是
/// 「它会被页面**定期拉取**」——**不成立**。前端只在**选中这条 job 时 fetch 一次**，
/// 没有轮询（`ui-app/src/components/detail/useSyncFiles.ts` 的 effect 依赖只有 `jobId`；
/// 移动端同一处：`ui-app/src/mobile/useMobileModel.ts` 的 `useSyncFiles(...)`）。
/// ⇒ 提高这个上限的真实代价比原注释说的小得多：**每个历史目录多一个文件、每次打开这条 job 多传一点**。
/// ⚠️ 写这条更正不是要主张现在就调高它——而是**别拿那句话当判据**（它会让人以为"一提就每秒多传一次"）。
///
/// ⚠️ 另一半仍然成立、而且更要紧：**被截断丢弃的那些条目根本没有落盘**，只写了计数。
/// ⇒ 后端再也拿不出那几条 ⇒ 「还有 N 个文件 · 查看全部」这类展开功能**对老记录永远补不回来**，
/// 调高/去掉上限也**只能对新记录生效**（会得到"新记录能展开、老记录不能"的不一致体验）。
/// ⇒ 真要支持展开，得先决定"全量清单落在哪里"，而不是先动这个常量。
pub const SYNC_FILES_CAP: usize = 500;

/// 把 `diff` + 两侧清单压成一份可展示的摘要（**纯函数**，不落盘、不读盘）。
///
/// 判据与 [`diff`] 的分桶一一对应，**不发明第三类**：`upserts` 里远端已有该路径 ⇒ M，
/// 远端没有 ⇒ A；`deletes` 一律 D。字节取**本地清单**（远端那份的 size 是"runner 认为的"，
/// 而用户想知道的是"这次从本机传了多少"）。
pub fn summarize(diff: &ManifestDiff, local: &LocalManifest, remote: &ManifestResponse) -> SyncFilesSummary {
    let remote_paths: std::collections::HashSet<&str> =
        remote.entries.iter().map(remote_entry_path).collect();
    let bytes_of = |path: &str| match local.entries.get(path) {
        Some(LocalEntry::File { size, .. }) => *size,
        _ => 0,
    };
    let mut added = 0;
    let mut modified = 0;
    let mut entries: Vec<SyncFileEntry> = Vec::new();
    for path in &diff.upserts {
        let op = if remote_paths.contains(path.as_str()) {
            modified += 1;
            SyncFileOp::Modified
        } else {
            added += 1;
            SyncFileOp::Added
        };
        if entries.len() < SYNC_FILES_CAP {
            entries.push(SyncFileEntry { path: path.clone(), op, bytes: bytes_of(path) });
        }
    }
    let deleted = diff.deletes.len();
    for path in diff.deletes.iter().take(SYNC_FILES_CAP.saturating_sub(entries.len())) {
        entries.push(SyncFileEntry { path: path.clone(), op: SyncFileOp::Deleted, bytes: 0 });
    }
    let truncated = entries.len() < added + modified + deleted;
    SyncFilesSummary { entries, added, modified, deleted, truncated }
}

/// docs/client/03「② 差异集大小判定」：差异文件占比 > `full_sync_threshold`（默认 0.4，
/// docs/client/01 `[sync] full_sync_threshold`）→ 走 full，否则走 changeset。
///
/// **"占比"的分母，docs 没有给出精确公式，这里的选择是一个需要标注的判断**：用
/// `local.entries.len().max(remote_total).max(1)`——取本地和 runner 两侧条目数的较大值
/// （较大值代表"这次同步涉及的文件总量的更保守估计"，用较小值会在"本地文件大量减少"
/// 这种场景下把占比算得虚高，进而不必要地触发 full；`.max(1)` 只是避免除零，不代表
/// "有 1 个文件"的场景有特殊语义）。
pub fn should_use_full(diff: &ManifestDiff, local: &LocalManifest, remote: &ManifestResponse, full_sync_threshold: f64) -> bool {
    let denom = local.entries.len().max(remote.entries.len()).max(1) as f64;
    let ratio = diff.total_changed() as f64 / denom;
    ratio > full_sync_threshold
}

/// changeset 先写 upserts、后做 deletes，不能安全处理 remote 的 File/Symlink 路径被本地
/// 物化目录占用的形态变化；full tar 会在 `.incoming` 中先完整构造再原子切换。runner
/// manifest 不记录目录条目，因此空物化目录也必须强制 full，不能因叶子集合为空而假装
/// runner 上已经有这个目录。
pub fn requires_full_staging(local: &LocalManifest, remote: &ManifestResponse) -> bool {
    let remote_by_path: BTreeMap<&str, &ManifestResponseEntriesItem> =
        remote.entries.iter().map(|entry| (remote_entry_path(entry), entry)).collect();

    for directory in &local.directories {
        if remote_by_path.contains_key(directory.as_str()) {
            return true;
        }
        let prefix = format!("{directory}/");
        if !local.entries.keys().any(|path| path.starts_with(&prefix)) {
            return true;
        }
    }

    for path in local.entries.keys() {
        let mut candidate = path.as_str();
        while let Some((parent, _)) = candidate.rsplit_once('/') {
            if remote_by_path.contains_key(parent) {
                return true;
            }
            candidate = parent;
        }
    }

    // 本地把远端目录根替换成 file/symlink 时，changeset 的“先 upsert、后 delete”
    // 同样不安全：写入根节点前远端子节点仍占着目录位置，必须走 full staging。
    for (path, local_entry) in &local.entries {
        if !matches!(local_entry, LocalEntry::File { .. } | LocalEntry::Symlink { .. }) {
            continue;
        }
        let prefix = format!("{path}/");
        if remote_by_path.keys().any(|remote_path| remote_path.starts_with(&prefix)) {
            return true;
        }
    }

    for (path, remote_entry) in &remote_by_path {
        if let Some(local_entry) = local.entries.get(*path) {
            let type_changed = matches!(
                (remote_entry, local_entry),
                (ManifestResponseEntriesItem::File { .. }, LocalEntry::Symlink { .. })
                    | (ManifestResponseEntriesItem::Symlink { .. }, LocalEntry::File { .. })
            );
            if type_changed {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("forge-client-test-manifest-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_file(root: &Path, rel: &str, content: &[u8]) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::File::create(&path).unwrap().write_all(content).unwrap();
    }

    fn remote_response(entries: Vec<(&str, i64, u64, u64)>) -> ManifestResponse {
        let entries_json: Vec<_> = entries
            .into_iter()
            .map(|(path, mode, mtime_ms, size)| serde_json::json!({"kind": "file", "path": path, "mode": mode, "mtimeMs": mtime_ms, "size": size}))
            .collect();
        serde_json::from_value(serde_json::json!({"manifestVersion": 1, "entries": entries_json})).unwrap()
    }

    /// 内容身份测试用：构造带 sha256 的远端 file 条目（design/43 §4.2 判同合同）。
    fn remote_response_with_hash(entries: Vec<(&str, i64, u64, u64, &str)>) -> ManifestResponse {
        let entries_json: Vec<_> = entries
            .into_iter()
            .map(|(path, mode, mtime_ms, size, sha256)| {
                serde_json::json!({"kind": "file", "path": path, "mode": mode, "mtimeMs": mtime_ms, "size": size, "sha256": sha256})
            })
            .collect();
        serde_json::from_value(serde_json::json!({"manifestVersion": 1, "entries": entries_json})).unwrap()
    }

    /// 内容身份测试用：本地 file 条目 + 预置 content_hash（不必造真实文件）。
    fn local_file(path: &str, mtime_ms: u64, size: u64, mode: i64, content_hash: Option<&str>) -> (String, LocalEntry) {
        (
            path.to_string(),
            LocalEntry::File {
                mtime_ms,
                size,
                mode,
                content_hash: content_hash.map(str::to_string),
            },
        )
    }

    /// 常量假 hash（测试只要"两边相同/不同"，不要求真内容）。
    const HASH_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const HASH_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn remote_symlink_response(entries: Vec<(&str, &str)>) -> ManifestResponse {
        let entries_json: Vec<_> = entries
            .into_iter()
            .map(|(path, link_target)| serde_json::json!({"kind": "symlink", "path": path, "linkTarget": link_target}))
            .collect();
        serde_json::from_value(serde_json::json!({"manifestVersion": 1, "entries": entries_json})).unwrap()
    }

    /// 🔴 【这条测试的语义 2026-09-07 被反转，触发 §㊱：改测试语义的人不能是唯一看过这个
    /// 改动的人，已发给 reviewer 复核】旧版本断言"symlink 被跳过、只剩 1 个条目"——那正是
    /// design/18 §九 P2 记录的静默数据丢失路径本身（iOS 179 个 tracked symlink，9 个是
    /// 真正参与构建的 framework 骨架，两端 manifest 都不记它 ⇒ diff 恒等于"一致"）。
    /// 新语义：symlink 现在必须被正确纳入，且携带它自己的目标字符串。
    #[test]
    fn build_local_includes_symlinks_with_their_target_and_still_respects_exclude() {
        let root = temp_dir("build-local");
        write_file(&root, "main/src/Foo.kt", b"hello");
        write_file(&root, ".git/HEAD", b"ref: refs/heads/main");
        #[cfg(unix)]
        std::os::unix::fs::symlink("Foo.kt", root.join("main/src/link.kt")).unwrap();

        let mut builder = globset::GlobSetBuilder::new();
        builder.add(globset::Glob::new(".git/**").unwrap());
        let exclude = builder.build().unwrap();

        let manifest = build_local(&root, &exclude).expect("build_local 不应失败");
        assert_eq!(manifest.entries.len(), 2, ".git 内容被排除，symlink 现在应该被纳入而不是跳过");
        assert!(manifest.entries.contains_key("main/src/Foo.kt"));
        match manifest.entries.get("main/src/link.kt") {
            Some(LocalEntry::Symlink { link_target }) => assert_eq!(link_target, "Foo.kt", "相对目标必须原样保留，不能被解析成绝对路径"),
            other => panic!("main/src/link.kt 应该是一个 Symlink 条目，实际: {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// §㊸ 自查："只特判 framework 那 9 个已知路径"这种更笨的实现也能让上一条测试通过——
    /// 这条测试专门覆盖上一条没覆盖到的形状：**指向目录**的符号链接（iOS framework 骨架
    /// 里 `Versions/Current -> A` 就是这种），以及**多级路径**下的符号链接。
    #[test]
    fn build_local_handles_symlinks_to_directories_and_multi_level_paths() {
        let root = temp_dir("build-local-dir-symlink");
        std::fs::create_dir_all(root.join("Framework.framework/Versions/A")).unwrap();
        write_file(&root, "Framework.framework/Versions/A/Framework", b"binary");
        #[cfg(unix)]
        {
            // Versions/Current -> A（目录），Headers -> Versions/Current/Headers（多级、
            // 目标当前甚至不存在也无所谓——symlink 的"内容"就是目标字符串本身，不要求目标
            // 存在，这跟真实 framework 骨架里链接顺序无关也不影响同步语义）。
            std::os::unix::fs::symlink("A", root.join("Framework.framework/Versions/Current")).unwrap();
            std::os::unix::fs::symlink("Versions/Current/Headers", root.join("Framework.framework/Headers")).unwrap();
        }

        let manifest = build_local(&root, &globset::GlobSetBuilder::new().build().unwrap()).expect("build_local 不应失败");
        match manifest.entries.get("Framework.framework/Versions/Current") {
            Some(LocalEntry::Symlink { link_target }) => assert_eq!(link_target, "A", "指向目录的符号链接也必须被记录，目标原样保留"),
            other => panic!("期望 Symlink 条目: {other:?}"),
        }
        match manifest.entries.get("Framework.framework/Headers") {
            Some(LocalEntry::Symlink { link_target }) => assert_eq!(link_target, "Versions/Current/Headers", "多级相对路径必须原样保留"),
            other => panic!("期望 Symlink 条目: {other:?}"),
        }
        assert!(manifest.entries.contains_key("Framework.framework/Versions/A/Framework"), "符号链接指向的目录内容本身仍然要正常遍历（follow_links(false) 只影响遍历方式，不影响目录本身作为普通目录被 walk）");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 🔴 【headline 约束，2026-09-07 独立复核点名】`build_local` 和 `full_tar::build` 是
    /// 两个独立实现的 walk（本文件头部注释："两者独立实现（不是一次 walk 两用），各自的
    /// 正确性不该互相耦合"）——首次同步（全新 clone / workspace 被 LRU 回收后）必然走
    /// `full_tar::build`，不是这里的 `build_local`（`should_use_full` 在 remote manifest
    /// 为空时恒真）。只改一边、另一边悄悄漏掉某类 symlink，第一次同步就会 100% 丢失，
    /// 而在只改一边之前这个分叉是不可能触发的（改之前两边都是空集，天然一致）——本测试
    /// 就是补住这个"改的时候没有任何东西会报错"的盲区。
    ///
    /// 【为什么两组断言都写死字面量，而不是互相比较】只断言 `A == B` 挡不住"两边共享同一个
    /// 错误数据源"：如果 `build_local` 和 `full_tar::build` 内部悄悄调用了同一个 helper
    /// 去判定"这是不是 symlink / target 是什么"，这个 helper 本身若有 bug（比如某条
    /// exclude 规则没套用到 symlink 上），两边会一起错、一起通过"A==B"这条断言——因为
    /// 它们从同一个错误源头拿数据，互相印证不了对错，只能印证"一致"。所以下面先分别对着
    /// 独立写死的期望值断言，最后才加一条"两者互相一致"的交叉检查（那一条是补充，不是主检查）。
    ///
    /// 天花板如实说：这条测试挡不住"两边巧合地对这五类 fixture 给出相同结果、但对没测到的
    /// 第六种形状会分裂"——fixture 覆盖面不是无限的。
    #[test]
    #[cfg(unix)]
    fn build_local_and_full_tar_build_agree_on_which_paths_are_symlinks_and_their_targets() {
        let root = temp_dir("cross-consistency-symlinks");
        write_file(&root, "main/src/Foo.kt", b"hello");
        std::fs::create_dir_all(root.join("Framework.framework/Versions/A")).unwrap();
        write_file(&root, ".git/HEAD", b"ref: refs/heads/main");
        // ① 指向文件的 symlink。
        std::os::unix::fs::symlink("main/src/Foo.kt", root.join("link_to_file.txt")).unwrap();
        // ② 指向目录的 symlink（真实 iOS framework 骨架形状）。
        std::os::unix::fs::symlink("A", root.join("Framework.framework/Versions/Current")).unwrap();
        // ③ 落在 exclude 范围内的 symlink——两边都不能把它记进结果。
        std::os::unix::fs::symlink("../main/src/Foo.kt", root.join(".git/ignored_link")).unwrap();
        // ④ target 含合法 `..` 的 symlink（真实数据形状：`.codex/skills/X -> ../../.claude/skills/X`，
        // 跳出两级回项目根再进另一个目录）——两边都只负责原样透传这个字符串，不做任何解析
        // /校验（校验是 runner 收到之后的事，client 只负责如实记录本地磁盘上有什么）。
        std::fs::create_dir_all(root.join(".codex/skills")).unwrap();
        std::os::unix::fs::symlink("../../.claude/skills/DocsSync", root.join(".codex/skills/DocsSync")).unwrap();

        let mut builder = globset::GlobSetBuilder::new();
        builder.add(globset::Glob::new(".git/**").unwrap());
        let exclude = builder.build().unwrap();

        // --- build_local() 这一侧：断言写死的期望集合，不引用 full_tar 的任何输出 ---
        let local = build_local(&root, &exclude).expect("build_local 不应失败");
        match local.entries.get("link_to_file.txt") {
            Some(LocalEntry::Symlink { link_target }) => assert_eq!(link_target, "main/src/Foo.kt"),
            other => panic!("build_local: 期望 link_to_file.txt 是 Symlink，实际 {other:?}"),
        }
        match local.entries.get("Framework.framework/Versions/Current") {
            Some(LocalEntry::Symlink { link_target }) => assert_eq!(link_target, "A"),
            other => panic!("build_local: 期望 Framework.framework/Versions/Current 是 Symlink，实际 {other:?}"),
        }
        assert!(!local.entries.contains_key(".git/ignored_link"), "build_local: exclude 必须对 symlink 同样生效");
        match local.entries.get(".codex/skills/DocsSync") {
            Some(LocalEntry::Symlink { link_target }) => assert_eq!(link_target, "../../.claude/skills/DocsSync", "含合法 .. 的 target 必须原样保留，不能被解析或拒绝"),
            other => panic!("build_local: 期望 .codex/skills/DocsSync 是 Symlink，实际 {other:?}"),
        }

        // --- full_tar::build() 这一侧：完全独立地重新断言一遍，直接解析 tar 字节本身，
        // 不复用上面 local 的任何数据 ---
        let tar_build = super::super::full_tar::build(&root, &exclude).expect("full_tar::build 不应失败");
        let mut archive = tar::Archive::new(std::fs::File::open(tar_build.spool.path()).unwrap());
        let tar_symlinks: BTreeMap<String, String> = archive
            .entries()
            .unwrap()
            .map(|e| e.unwrap())
            .filter(|e| e.header().entry_type() == tar::EntryType::Symlink)
            .map(|e| {
                let path = e.path().unwrap().to_string_lossy().to_string();
                let target = e.link_name().unwrap().unwrap().to_string_lossy().to_string();
                (path, target)
            })
            .collect();
        assert_eq!(tar_symlinks.get("link_to_file.txt").map(String::as_str), Some("main/src/Foo.kt"));
        assert_eq!(tar_symlinks.get("Framework.framework/Versions/Current").map(String::as_str), Some("A"));
        assert!(!tar_symlinks.contains_key(".git/ignored_link"), "full_tar::build: exclude 必须对 symlink 同样生效");
        assert_eq!(tar_symlinks.get(".codex/skills/DocsSync").map(String::as_str), Some("../../.claude/skills/DocsSync"));

        // --- 交叉检查：补充，不是主检查——两边识别出的 symlink 路径集合必须完全一致。
        let local_symlink_paths: std::collections::BTreeSet<&String> =
            local.entries.iter().filter_map(|(k, v)| matches!(v, LocalEntry::Symlink { .. }).then_some(k)).collect();
        let tar_symlink_paths: std::collections::BTreeSet<&String> = tar_symlinks.keys().collect();
        assert_eq!(local_symlink_paths, tar_symlink_paths, "build_local 与 full_tar::build 识别出的 symlink 路径集合必须完全一致，不能一边多一边少");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// `summarize`（阶段 2B 的 `sync-files.json`）：A/M/D 的判据与 `diff` 的分桶一一对应，
    /// 字节取**本地**清单，符号链接记 0（它在清单里没有 size，编一个数会让合计对不上任何真东西）。
    #[test]
    fn summarize_maps_the_diff_onto_added_modified_deleted() {
        let mut local = LocalManifest::default();
        let (p, e) = local_file("unchanged.txt", 1000, 10, 0o644, Some(HASH_A));
        local.entries.insert(p, e);
        let (p, e) = local_file("changed.txt", 2000, 20, 0o644, Some(HASH_A));
        local.entries.insert(p, e);
        let (p, e) = local_file("new.txt", 3000, 30, 0o644, Some(HASH_A));
        local.entries.insert(p, e);
        local.entries.insert("moved-link".to_string(), LocalEntry::Symlink { link_target: "a.txt".to_string() });
        let remote = remote_response_with_hash(vec![
            // 内容身份相同 ⇒ unchanged 跳过（mtime 相同也走 hash）。
            ("unchanged.txt", 0o644, 1000, 10, HASH_A),
            // 远端 hash 与本地不同 ⇒ M（内容身份优先于 mtime）。
            ("changed.txt", 0o644, 1999, 20, HASH_B),
            ("gone.txt", 0o644, 4000, 40, HASH_A),   // 本地没了 ⇒ D
            ("moved-link", 0o644, 5000, 50, HASH_A), // 远端是普通文件、本地是符号链接 ⇒ M（类型变化）
        ]);

        let d = diff(&local, &remote);
        let s = summarize(&d, &local, &remote);
        assert_eq!((s.added, s.modified, s.deleted), (1, 2, 1), "new=1 / changed+moved-link=2 / gone=1");
        assert!(!s.truncated);
        let by_path = |p: &str| s.entries.iter().find(|e| e.path == p).expect(p);
        assert_eq!(by_path("new.txt").op, SyncFileOp::Added);
        assert_eq!(by_path("new.txt").bytes, 30, "字节取本地清单");
        assert_eq!(by_path("changed.txt").op, SyncFileOp::Modified);
        assert_eq!(by_path("gone.txt").op, SyncFileOp::Deleted);
        assert_eq!(by_path("gone.txt").bytes, 0, "删除的条目没有本地字节");
        assert_eq!(by_path("moved-link").op, SyncFileOp::Modified);
        assert_eq!(by_path("moved-link").bytes, 0, "符号链接记 0 字节（清单里没有 size）");
        // 序列化的字面量就是设计稿的行首标记（`op` 是 "A"/"M"/"D" 单字母，前端不再映射）。
        let json = serde_json::to_value(&s).unwrap();
        let json_entry = |p: &str| {
            json["entries"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["path"] == p)
                .unwrap_or_else(|| panic!("清单里应有 {p}"))
        };
        assert_eq!(json_entry("new.txt")["op"], "A");
        assert_eq!(json_entry("gone.txt")["op"], "D");
        assert_eq!(json["truncated"], false);
        assert_eq!(json["added"], 1);
    }

    /// 超过上限 ⇒ 截断，但**计数仍是全量**（只给截断后的列表，用户会以为同步只动了 500 个）。
    #[test]
    fn summarize_truncates_entries_but_keeps_full_counts() {
        let mut local = LocalManifest::default();
        let mut remote_entries = Vec::new();
        for i in 0..(SYNC_FILES_CAP + 7) {
            let path = format!("f{i:04}.txt");
            local.entries.insert(path.clone(), LocalEntry::File { mtime_ms: 1, size: 1, mode: 0o644, content_hash: None });
            // ⚠️ 远端必须与本地**不同**（这里 mtime 不同）——否则 diff 为空，
            // 这条用例就变成在断言一个空清单（"测试通过"和"没测到东西"同形）。
            remote_entries.push((path, 0o644, 2u64, 1u64));
        }
        let remote = remote_response(remote_entries.iter().map(|(p, m, mt, sz)| (p.as_str(), *m, *mt, *sz)).collect());
        let d = diff(&local, &remote);
        assert!(d.upserts.len() > SYNC_FILES_CAP, "这条用例的前提是改动数超过上限");
        let s = summarize(&d, &local, &remote);
        assert_eq!(s.entries.len(), SYNC_FILES_CAP, "entries 必须截断到上限");
        assert!(s.truncated, "截断必须显式标出");
        // 这些路径远端**都存在**（只是内容不同）⇒ 全部记 M，不是 A——这正是 `summarize`
        // 与 `diff` 的分桶一致的地方。
        assert_eq!(s.added, 0);
        assert_eq!(s.modified, d.upserts.len(), "计数是全量，不是截断后的条数");
    }

    #[test]
    fn diff_classifies_new_changed_unchanged_and_deleted_correctly() {
        let mut local = LocalManifest::default();
        let (p, e) = local_file("unchanged.txt", 1000, 10, 0o644, Some(HASH_A));
        local.entries.insert(p, e);
        let (p, e) = local_file("changed.txt", 2000, 20, 0o644, Some(HASH_A));
        local.entries.insert(p, e);
        let (p, e) = local_file("new.txt", 3000, 30, 0o644, Some(HASH_A));
        local.entries.insert(p, e);

        let remote = remote_response_with_hash(vec![
            ("unchanged.txt", 0o644, 1000, 10, HASH_A),
            ("changed.txt", 0o644, 1999, 20, HASH_B), // 内容身份不同
            ("gone.txt", 0o644, 4000, 40, HASH_A),    // 本地已经没有
        ]);

        let d = diff(&local, &remote);
        assert_eq!(d.upserts, vec!["changed.txt".to_string(), "new.txt".to_string()], "changed 和 new 都应该进 upserts，unchanged 不应该");
        assert_eq!(d.deletes, vec!["gone.txt".to_string()]);
    }

    #[test]
    fn diff_detects_mode_only_change_as_a_difference() {
        // docs/runner/01「B7-a：mode 必须参与比对」——内容/mtime/size 都没变，只有 mode 变了
        // （比如 chmod +x），也必须被判成需要重推，不能只比 mtime+size。
        // 两侧同 HASH_A：mode 分支是唯一判别力来源（不能被 hash-None 的 unknown 分支掩盖）。
        let mut local = LocalManifest::default();
        let (p, e) = local_file("script.sh", 1000, 10, 0o755, Some(HASH_A));
        local.entries.insert(p, e);

        let remote = remote_response_with_hash(vec![("script.sh", 0o644, 1000, 10, HASH_A)]);

        let d = diff(&local, &remote);
        assert_eq!(d.upserts, vec!["script.sh".to_string()], "mode 从 0o644 变成 0o755，即使内容/mtime/size 不变也应该判为需要重推");
        assert!(d.deletes.is_empty());
    }

    #[test]
    fn diff_of_identical_manifests_is_empty() {
        let mut local = LocalManifest::default();
        let (p, e) = local_file("a.txt", 1000, 10, 0o644, Some(HASH_A));
        local.entries.insert(p, e);
        let remote = remote_response_with_hash(vec![("a.txt", 0o644, 1000, 10, HASH_A)]);

        let d = diff(&local, &remote);
        assert!(d.is_empty(), "完全一致的两份 manifest（含内容身份），diff 应该是空的");
    }

    /// S08（design/43）：相同内容但 mtime 不同（touch / checkout 时间戳）不重传正文。
    /// 内容身份 hash 相等 ⇒ 跳过，mtime 不参与判定。
    #[test]
    fn same_content_with_different_mtime_is_not_re_sent() {
        let mut local = LocalManifest::default();
        let (p, e) = local_file("a.txt", 9999, 10, 0o644, Some(HASH_A));
        local.entries.insert(p, e);
        // 远端 mtime 不同但内容 hash 相同。
        let remote = remote_response_with_hash(vec![("a.txt", 0o644, 1111, 10, HASH_A)]);

        let d = diff(&local, &remote);
        assert!(d.is_empty(), "内容身份相同但 mtime 不同时不该重传正文（S08），实际: {d:?}");
    }

    /// S09（design/43）：同长度改内容并保持原 metadata——必须识别内容差异，不盲信元数据。
    #[test]
    fn different_content_with_identical_metadata_is_detected() {
        let mut local = LocalManifest::default();
        let (p, e) = local_file("a.txt", 1000, 10, 0o644, Some(HASH_B));
        local.entries.insert(p, e);
        // 远端 metadata 完全相同但内容 hash 不同。
        let remote = remote_response_with_hash(vec![("a.txt", 0o644, 1000, 10, HASH_A)]);

        let d = diff(&local, &remote);
        assert_eq!(d.upserts, vec!["a.txt".to_string()], "同 metadata 但内容不同时必须 upsert（S09），实际: {d:?}");
    }

    /// S08 互补：内容不同时即使 mtime 也不同，也必须 upsert。
    #[test]
    fn different_content_with_different_mtime_is_upserted() {
        let mut local = LocalManifest::default();
        let (p, e) = local_file("a.txt", 2000, 10, 0o644, Some(HASH_B));
        local.entries.insert(p, e);
        let remote = remote_response_with_hash(vec![("a.txt", 0o644, 1000, 10, HASH_A)]);

        let d = diff(&local, &remote);
        assert_eq!(d.upserts, vec!["a.txt".to_string()], "内容不同的文件必须 upsert，实际: {d:?}");
    }

    /// 未知 hash 不授权跳过（design/43 REQ-08）：远端无 sha256 时即使 metadata 全同也按
    /// unknown 处理，upsert 重新建立内容身份。
    #[test]
    fn missing_remote_hash_is_treated_as_unknown_not_equal() {
        let mut local = LocalManifest::default();
        let (p, e) = local_file("a.txt", 1000, 10, 0o644, Some(HASH_A));
        local.entries.insert(p, e);
        // 远端 metadata 完全一致但没有 sha256。
        let remote = remote_response(vec![("a.txt", 0o644, 1000, 10)]);

        let d = diff(&local, &remote);
        assert_eq!(d.upserts, vec!["a.txt".to_string()], "远端无内容身份时不能把 metadata 相同当字节一致（S09/S12），实际: {d:?}");
    }

    /// 本地 hash 缺失（读失败）同样按 unknown，不猜相同。
    #[test]
    fn missing_local_hash_is_treated_as_unknown_not_equal() {
        let mut local = LocalManifest::default();
        let (p, e) = local_file("a.txt", 1000, 10, 0o644, None);
        local.entries.insert(p, e);
        let remote = remote_response_with_hash(vec![("a.txt", 0o644, 1000, 10, HASH_A)]);

        let d = diff(&local, &remote);
        assert_eq!(d.upserts, vec!["a.txt".to_string()], "本地 hash 缺失时不能猜相同，实际: {d:?}");
    }

    /// S02 回归（design/43 §1.2）：A→dirty B→恢复 A，L∪R 对账必须把恢复的 A 送上去。
    /// 旧实现用 git status 裁剪候选，clean A 不在三桶里被漏出。
    #[test]
    fn restored_head_content_is_upserted_even_when_git_would_report_clean() {
        let mut local = LocalManifest::default();
        // 恢复后的 A（clean tracked）：hash 是 A 的内容。
        let (p, e) = local_file("src/Main.kt", 5000, 20, 0o644, Some(HASH_A));
        local.entries.insert(p, e);
        // 远端仍停在 dirty B。
        let remote = remote_response_with_hash(vec![("src/Main.kt", 0o644, 4000, 25, HASH_B)]);

        let d = diff(&local, &remote);
        assert!(
            d.upserts.contains(&"src/Main.kt".to_string()),
            "恢复 HEAD 的 clean 文件必须出现在 upserts（S02 核心缺陷），实际: {d:?}"
        );
        assert!(d.deletes.is_empty(), "同一路径内容不同不是删除，实际: {d:?}");
    }

    /// S02 末轮：A→dirty B→恢复 A→不改 A，最后一轮内容身份一致时不重传正文。
    #[test]
    fn settled_state_after_restore_does_not_re_send() {
        let mut local = LocalManifest::default();
        let (p, e) = local_file("src/Main.kt", 6000, 20, 0o644, Some(HASH_A));
        local.entries.insert(p, e);
        // 上一轮已把 A 推上去，远端现在也是 A。
        let remote = remote_response_with_hash(vec![("src/Main.kt", 0o644, 6000, 20, HASH_A)]);

        let d = diff(&local, &remote);
        assert!(d.is_empty(), "恢复后不再改动时不该重传正文（S02 末轮），实际: {d:?}");
    }

    #[test]
    fn diff_of_identical_symlinks_is_empty_but_a_changed_target_is_an_upsert() {
        let mut local = LocalManifest::default();
        local.entries.insert("link".to_string(), LocalEntry::Symlink { link_target: "a.txt".to_string() });

        let same = remote_symlink_response(vec![("link", "a.txt")]);
        assert!(diff(&local, &same).is_empty(), "目标相同的 symlink 不应该被判定为需要重推");

        let changed = remote_symlink_response(vec![("link", "b.txt")]);
        assert_eq!(diff(&local, &changed).upserts, vec!["link".to_string()], "目标变了必须判定为需要重推");
    }

    /// 类型变化（file↔symlink）必须被判定为"需要重推"——不需要单独的第三种结果，落进
    /// `upserts` 就够了，调用方（changeset/full 的应用逻辑）会按 local 的当前类型正确处理。
    #[test]
    fn diff_detects_a_type_change_between_file_and_symlink_as_an_upsert() {
        let mut local_now_symlink = LocalManifest::default();
        local_now_symlink.entries.insert("p".to_string(), LocalEntry::Symlink { link_target: "target".to_string() });
        let remote_was_file = remote_response(vec![("p", 0o644, 1000, 10)]);
        assert_eq!(diff(&local_now_symlink, &remote_was_file).upserts, vec!["p".to_string()], "本地从文件变成了 symlink，必须判定为需要重推");

        let mut local_now_file = LocalManifest::default();
        local_now_file.entries.insert("p".to_string(), LocalEntry::File { mtime_ms: 1000, size: 10, mode: 0o644, content_hash: None });
        let remote_was_symlink = remote_symlink_response(vec![("p", "target")]);
        assert_eq!(diff(&local_now_file, &remote_was_symlink).upserts, vec!["p".to_string()], "本地从 symlink 变成了文件，必须判定为需要重推");
    }

    #[test]
    fn should_use_full_respects_the_threshold() {
        let mut local = LocalManifest::default();
        for i in 0..10 {
            let (p, e) = local_file(&format!("f{i}.txt"), 1000, 10, 0o644, Some(HASH_A));
            local.entries.insert(p, e);
        }
        // remote 跟 local 内容身份一致，除了 3 个文件 hash 不同——3/10 = 0.3，低于默认阈值 0.4。
        let remote_low = remote_response_with_hash(
            (0..10)
                .map(|i| {
                    let p = format!("f{i}.txt");
                    let h = if i < 3 { HASH_B } else { HASH_A };
                    (p, 0o644, 1000, 10, h)
                })
                .map(|(p, m, mt, s, h)| (Box::leak(p.into_boxed_str()) as &str, m, mt, s, h))
                .collect(),
        );
        let d_low = diff(&local, &remote_low);
        assert!(!should_use_full(&d_low, &local, &remote_low, 0.4), "占比 0.3 低于阈值 0.4，应该走 changeset");

        // 6/10 = 0.6，高于阈值 0.4。
        let remote_high = remote_response_with_hash(
            (0..10)
                .map(|i| {
                    let p = format!("f{i}.txt");
                    let h = if i < 6 { HASH_B } else { HASH_A };
                    (p, 0o644, 1000, 10, h)
                })
                .map(|(p, m, mt, s, h)| (Box::leak(p.into_boxed_str()) as &str, m, mt, s, h))
                .collect(),
        );
        let d_high = diff(&local, &remote_high);
        assert!(should_use_full(&d_high, &local, &remote_high, 0.4), "占比 0.6 高于阈值 0.4，应该走 full");
    }

    #[cfg(unix)]
    #[test]
    fn materializes_external_file_and_directory_links_with_reported_sizes() {
        let root = temp_dir("external-materialization");
        let external = temp_dir("external-materialization-source");
        std::fs::create_dir_all(external.join("Framework/empty")).unwrap();
        write_file(&external, "Framework/Versions/A/Binary", b"binary");
        std::os::unix::fs::symlink(external.join("Framework"), root.join("Framework.framework")).unwrap();
        std::os::unix::fs::symlink(external.join("Framework/Versions/A/Binary"), root.join("binary-link")).unwrap();

        let exclude = globset::GlobSetBuilder::new().build().unwrap();
        let manifest = build_local_with_materialization(&root, &exclude, 1024).expect("外部文件和目录都应该能物化");
        assert!(!manifest.entries.contains_key("Framework.framework/empty"));
        assert!(manifest.entries.contains_key("Framework.framework/Versions/A/Binary"));
        assert!(manifest.entries.contains_key("binary-link"));
        assert!(manifest.directories.contains("Framework.framework"));
        assert!(manifest.directories.contains("Framework.framework/empty"));
        assert_eq!(manifest.materialization.external_links.len(), 2);
        assert_eq!(manifest.materialization.logical_expanded_bytes, 12);
        assert_eq!(manifest.materialization.unique_source_bytes, 6);
        assert_eq!(manifest.source_paths["binary-link"], external.join("Framework/Versions/A/Binary").canonicalize().unwrap());

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&external);
    }

    #[cfg(unix)]
    #[test]
    fn external_missing_target_fails_with_partial_materialization_report() {
        let root = temp_dir("external-missing");
        let external = temp_dir("external-missing-source");
        write_file(&external, "present.txt", b"present");
        std::os::unix::fs::symlink(external.join("present.txt"), root.join("a-present-link")).unwrap();
        std::os::unix::fs::symlink(external.join("missing.txt"), root.join("z-missing-link")).unwrap();

        let exclude = globset::GlobSetBuilder::new().build().unwrap();
        let err = build_local_with_materialization(&root, &exclude, 1024).unwrap_err();
        let failure = err.downcast_ref::<EffectiveSourcePlanError>().expect("失败应携带有效源码计划报告");
        assert_eq!(failure.report.external_links.len(), 2);
        assert!(failure.report.external_links.iter().any(|link| link.outcome == "ok" && link.logical_path == "a-present-link"));
        assert!(failure.report.external_links.iter().any(|link| link.outcome == "failed" && link.logical_path == "z-missing-link"));
        assert!(format!("{:#}", failure.source).contains("z-missing-link"));

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&external);
    }

    #[cfg(unix)]
    #[test]
    fn nested_external_directory_cycle_fails_with_bounded_report() {
        let root = temp_dir("external-cycle");
        let external = temp_dir("external-cycle-source");
        std::fs::create_dir_all(external.join("dir")).unwrap();
        std::os::unix::fs::symlink("..", external.join("dir/loop")).unwrap();
        std::os::unix::fs::symlink(external.join("dir"), root.join("deps")).unwrap();

        let exclude = globset::GlobSetBuilder::new().build().unwrap();
        let err = build_local_with_materialization(&root, &exclude, 1024).unwrap_err();
        let failure = err.downcast_ref::<EffectiveSourcePlanError>().expect("循环必须带物化失败报告");
        assert_eq!(failure.report.external_links.len(), 1);
        assert_eq!(failure.report.external_links[0].outcome, "failed");
        assert!(format!("{:#}", failure.source).contains("循环"));

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&external);
    }

    #[cfg(unix)]
    #[test]
    fn duplicate_external_targets_count_logical_bytes_twice_but_unique_bytes_once() {
        let root = temp_dir("external-duplicate");
        let external = temp_dir("external-duplicate-source");
        write_file(&external, "shared.bin", b"shared");
        std::os::unix::fs::symlink(external.join("shared.bin"), root.join("first.bin")).unwrap();
        std::os::unix::fs::symlink(external.join("shared.bin"), root.join("second.bin")).unwrap();

        let exclude = globset::GlobSetBuilder::new().build().unwrap();
        let manifest = build_local_with_materialization(&root, &exclude, 1024).unwrap();
        assert_eq!(manifest.materialization.logical_expanded_bytes, 12);
        assert_eq!(manifest.materialization.unique_source_bytes, 6);

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&external);
    }

    #[cfg(unix)]
    #[test]
    fn requires_full_staging_for_empty_dirs_and_shape_conflicts() {
        let mut local = LocalManifest::default();
        local.directories.insert("deps".to_string());
        let remote_empty = remote_response(vec![]);
        assert!(requires_full_staging(&local, &remote_empty));

        local.entries.insert("deps/a".to_string(), LocalEntry::File { mtime_ms: 1, size: 1, mode: 0o644, content_hash: None });
        let remote_with_files = remote_response(vec![("deps/a", 0o644, 1, 1)]);
        assert!(!requires_full_staging(&local, &remote_with_files));

        let remote_old_link = remote_symlink_response(vec![("deps", "../outside")]);
        assert!(requires_full_staging(&local, &remote_old_link));
    }

    #[cfg(unix)]
    #[test]
    fn source_snapshot_detects_replaced_file_even_when_path_is_unchanged() {
        let root = temp_dir("source-snapshot");
        write_file(&root, "source.txt", b"old");
        let exclude = globset::GlobSetBuilder::new().build().unwrap();
        let local = build_local(&root, &exclude).unwrap();
        std::fs::rename(root.join("source.txt"), root.join("old.txt")).unwrap();
        write_file(&root, "source.txt", b"new");
        let file = std::fs::File::open(root.join("source.txt")).unwrap();
        let metadata = file.metadata().unwrap();
        let err = ensure_source_stable(&local, "source.txt", &root.join("source.txt"), &metadata, "test").unwrap_err();
        assert!(err.to_string().contains("SOURCE_CHANGED"));
        assert!(err.chain().any(|cause| cause.downcast_ref::<SourceChanged>().is_some()), "稳定性失败必须带 SourceChanged 类型");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 🔴 覆盖边界：本测试验证的是【身份比较逻辑】，不是“重建 symlink 一定会被检测到”。
    /// 后者取决于文件系统是否给出新的 inode/ctime——2026-09-10 CI 实测【可能完全不变】
    /// （pipeline #539845 job 2080135：同 target 重建后元数据一字未变，
    /// 于是旧测试 `..._detects_recreated_link_with_same_target` 的 unwrap_err() 拿到了 Ok）。
    /// ⇒ 同 target 重建检测不到【不要紧】：链指向同一个 target，物化出来的内容相同；
    ///    检测的意义在“指向变了”，而那由 retarget 与 resolved-source 替换两条测试覆盖。
    #[cfg(unix)]
    #[test]
    fn external_link_snapshot_detects_ctime_mismatch_with_same_target() {
        let root = temp_dir("external-link-snapshot");
        let external = temp_dir("external-link-snapshot-source");
        write_file(&external, "source.txt", b"content");
        let target = external.join("source.txt");
        std::os::unix::fs::symlink(&target, root.join("dep-link")).unwrap();
        let exclude = globset::GlobSetBuilder::new().build().unwrap();
        let mut local = build_local_with_materialization(&root, &exclude, 1024).unwrap();
        let planned_target = std::fs::read_link(root.join("dep-link")).unwrap();
        assert_eq!(std::fs::read_link(root.join("dep-link")).unwrap(), planned_target, "反证必须保持 target 字符串不变");

        let planned = local.external_link_snapshots.get_mut("dep-link").expect("外链自身快照必须存在");
        planned.link_metadata.ctime_ns = Some(planned.link_metadata.ctime_ns.expect("Unix 外链必须有 ctime") + 1);
        let err = ensure_external_links_stable(&local, &root, "test").unwrap_err();
        assert!(err.to_string().contains("SOURCE_CHANGED"), "同 target 但 ctime 快照变化时必须失败: {err:#}");

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&external);
    }

    #[cfg(unix)]
    #[test]
    fn external_link_snapshot_detects_replaced_resolved_source() {
        let root = temp_dir("external-resolved-snapshot");
        let external = temp_dir("external-resolved-snapshot-source");
        write_file(&external, "source.txt", b"old");
        std::os::unix::fs::symlink(external.join("source.txt"), root.join("dep-link")).unwrap();
        let exclude = globset::GlobSetBuilder::new().build().unwrap();
        let local = build_local_with_materialization(&root, &exclude, 1024).unwrap();

        std::fs::rename(external.join("source.txt"), external.join("old.txt")).unwrap();
        write_file(&external, "source.txt", b"new");
        let err = ensure_external_links_stable(&local, &root, "test").unwrap_err();
        assert!(err.to_string().contains("SOURCE_CHANGED"), "resolved source 被原子替换后必须失败: {err:#}");

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&external);
    }

    // ── 批次 2.5（docs/design/34 §3.3）：跨平台单一 mode 来源 + 同步语义 ──────────

    fn git(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("测试需要可用的 git");
        assert!(status.success(), "git {args:?} 应该成功");
    }

    /// `git rev-parse <spec>`（如 `:path` 取 index 里那条 blob 的 sha）——给"用 index 手术
    /// 造出 `120000` / 大小写冲突条目"的用例共用。平台无关：不依赖任何文件系统特性。
    fn git_rev_parse(dir: &Path, spec: &str) -> String {
        let out = std::process::Command::new("git").arg("-C").arg(dir).args(["rev-parse", spec]).output().unwrap();
        assert!(out.status.success(), "git rev-parse {spec} 应该成功");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// 空 exclude——这些用例都在空目录里造工程，没有要排除的东西。
    fn no_exclude() -> globset::GlobSet {
        globset::GlobSetBuilder::new().build().unwrap()
    }

    /// 把本地计划反过来当成"runner 侧已有的 manifest"⇒ `diff` 必须为空。
    /// 这就是"第二次同步不重传"要验的那件事：同一个工程、同一份磁盘状态，第二轮不该产生任何 upsert。
    /// 条目带 content_hash/sha256：内容身份是判同的一部分（design/43 §4.2），不带 hash 会被
    /// 判 unknown 而进入 upsert，那样"第二次不重传"根本测不到。
    fn response_from_local(local: &LocalManifest) -> ManifestResponse {
        let entries_json: Vec<_> = local
            .entries
            .iter()
            .map(|(path, entry)| match entry {
                LocalEntry::File { mode, mtime_ms, size, content_hash, .. } => {
                    let mut json = serde_json::json!({"kind": "file", "path": path, "mode": mode, "mtimeMs": mtime_ms, "size": size});
                    if let Some(hash) = content_hash {
                        json["sha256"] = serde_json::Value::String(hash.clone());
                    }
                    json
                }
                LocalEntry::Symlink { link_target } => serde_json::json!({"kind": "symlink", "path": path, "linkTarget": link_target}),
            })
            .collect();
        serde_json::from_value(serde_json::json!({"manifestVersion": 1, "entries": entries_json})).unwrap()
    }

    fn file_mode(local: &LocalManifest, path: &str) -> i64 {
        match local.entries.get(path) {
            Some(LocalEntry::File { mode, .. }) => *mode,
            other => panic!("{path} 应该是普通文件条目，实际 {other:?}"),
        }
    }

    /// 读 full tar 里每个条目的 mode（tar header 第 100..108 字节，八进制）。
    /// 刻意直接从文件读、不引用 `full_tar` 的任何内部类型——否则这条测试会跟着被测实现一起漂。
    fn tar_modes(spool_path: &Path) -> std::collections::BTreeMap<String, u32> {
        let mut out = std::collections::BTreeMap::new();
        let file = std::fs::File::open(spool_path).unwrap();
        let mut archive = tar::Archive::new(file);
        for entry in archive.entries().unwrap() {
            let entry = entry.unwrap();
            let mode = entry.header().mode().unwrap();
            let path = entry.path().unwrap().to_string_lossy().into_owned();
            out.insert(path, mode);
        }
        out
    }

    #[test]
    fn one_mode_source_makes_manifest_changeset_and_full_tar_agree_on_gradlew() {
        let root = temp_dir("single-mode-source");
        git(&root, &["init", "-q"]);
        write_file(&root, "gradlew", b"#!/bin/sh\necho hi\n");
        write_file(&root, "src/Main.kt", b"fun main() {}\n");
        git(&root, &["add", "-A"]);
        // 🔴 可执行位用 **index 手术**设置，不能靠 `chmod`（2026-09-14 QA 在 Windows 上实测
        // 到这条用例红）：Windows 没有 POSIX 权限位，`set_permissions(0o755)` 是空操作 ⇒
        // `git add` 记 100644，于是"tracked 的 gradlew 是 100755"这个前提在那边**根本不成立**。
        // 而"以 index 为准"正是 Windows 侧唯一的 mode 来源，最该被这条用例钉住。
        // `update-index --chmod=+x` 直接写 index 的 mode，两个平台都生效。
        git(&root, &["update-index", "--chmod=+x", "gradlew"]);

        let local = build_local(&root, &no_exclude()).unwrap();
        assert_eq!(file_mode(&local, "gradlew"), 0o755, "tracked 的 gradlew 在 index 里是 100755 ⇒ 远端必须能直接执行它");
        assert_eq!(file_mode(&local, "src/Main.kt"), 0o644);

        // ② changeset：meta 里逐条带上 mode（取 JSON 是为了不在这里复制一遍生成类型的字段名）
        let delta = diff(&local, &remote_response(vec![]));
        let changeset = super::super::changeset::build(&root, &local, &delta, 0).unwrap();
        let meta = serde_json::to_value(&changeset.meta).unwrap();
        let cs_mode = |path: &str| {
            meta["upserts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|u| u["path"] == path)
                .unwrap_or_else(|| panic!("changeset meta 里应该有 {path}: {meta}"))["mode"]
                .as_i64()
                .unwrap()
        };
        assert_eq!(cs_mode("gradlew"), 0o755);
        assert_eq!(cs_mode("src/Main.kt"), 0o644);

        // ③ full tar：tar header 里的 mode（真正决定 runner 上 `./gradlew` 能不能跑的那个字节）
        let full = super::super::full_tar::build_from_manifest(&root, &local).unwrap();
        let modes = tar_modes(full.spool.path());
        assert_eq!(modes.get("gradlew").copied(), Some(0o755));
        assert_eq!(modes.get("src/Main.kt").copied(), Some(0o644));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn second_plan_of_an_unchanged_git_checkout_yields_an_empty_diff() {
        let root = temp_dir("second-sync-empty");
        git(&root, &["init", "-q"]);
        write_file(&root, "gradlew", b"#!/bin/sh\necho hi\n");
        write_file(&root, "src/Main.kt", b"fun main() {}\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(root.join("gradlew"), std::fs::Permissions::from_mode(0o755)).unwrap();
            std::os::unix::fs::symlink("src/Main.kt", root.join("linked.kt")).unwrap();
        }
        git(&root, &["add", "-A"]);

        // 第一轮：把计划当成 runner 侧已有的 manifest
        let first = build_local(&root, &no_exclude()).unwrap();
        let remote = response_from_local(&first);

        // 第二轮：同一份磁盘状态重新扫一次，diff 必须为空（不重传）
        let second = build_local(&root, &no_exclude()).unwrap();
        let delta = diff(&second, &remote);
        assert!(delta.is_empty(), "第二轮不该有任何变化，实际 upserts={:?} deletes={:?}", delta.upserts, delta.deletes);

        // 顺带把"第一轮看起来有变化"也钉住：否则上面那条断言可能只是因为两边都空
        let empty_remote = remote_response(vec![]);
        assert!(!diff(&first, &empty_remote).is_empty(), "前提：第一轮相对空 manifest 必须非空");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn symlink_checked_out_as_a_regular_file_is_rejected_instead_of_silently_uploaded() {
        let root = temp_dir("symlink-materialized-checkout");
        git(&root, &["init", "-q"]);
        write_file(&root, "real.txt", b"content\n");
        git(&root, &["add", "-A"]);
        // 造出「index 说 `link.txt` 是符号链接（120000）、磁盘上它却是普通文件」的状态——正是
        // Windows `core.symlinks=false` 检出后的形状。
        //
        // 🔴 **用 index 手术而不是真造一条符号链接**（2026-09-14 QA 在 Windows 上跑出同源
        // fixture 缺陷之后改的）：真符号链接在 Windows 上要开发者模式才建得出来，于是这条**专门
        // 测 Windows 那一格**的用例反而会被 `#[cfg(unix)]` 排除掉、在 Windows 上永远得不到验证。
        // `--cacheinfo` 只是往 index 里写一条条目，两个平台都生效，而且更贴近真实成因
        // （真实成因是 checkout 行为，不是有人在 Windows 上手工建了链接）。
        let sha = git_rev_parse(&root, ":real.txt");
        git(&root, &["update-index", "--add", "--cacheinfo", &format!("120000,{sha},link.txt")]);
        write_file(&root, "link.txt", b"real.txt");
        assert!(!root.join("link.txt").is_symlink(), "前提：磁盘上必须是普通文件（不是链接）");

        let err = build_local(&root, &no_exclude()).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("link.txt") && msg.contains("120000"), "错误必须点明是哪条路径、以及判据来自 index 的 mode: {msg}");
        assert!(msg.contains("core.symlinks"), "错误必须给出可操作的修法（Windows 上 core.symlinks=false 是默认值）: {msg}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn case_only_collision_is_rejected_exactly_when_the_two_paths_are_one_file() {
        let root = temp_dir("case-collision");
        git(&root, &["init", "-q"]);
        write_file(&root, "Foo.txt", b"upper\n");
        // 探针必须是"另一条大小写路径能不能被解析到"，**不能**是"写 foo.txt 成不成功"
        // ——大小写不敏感的文件系统上写 `foo.txt` 一样会成功（它写的就是 Foo.txt），
        // 那样探针会把不敏感的机器误判成敏感，这条用例就变成了永远走错分支的空断言。
        let case_sensitive = !root.join("foo.txt").exists();

        if case_sensitive {
            write_file(&root, "foo.txt", b"lower\n");
            git(&root, &["add", "-A"]);
            let local = build_local(&root, &no_exclude()).expect("大小写敏感的文件系统上两条是独立文件，不该失败");
            assert!(local.entries.contains_key("Foo.txt") && local.entries.contains_key("foo.txt"));
        } else {
            git(&root, &["add", "-A"]);
            // 用 index 手术造出第二条只差大小写的条目：这正是真实形状——在大小写敏感的机器上
            // 提交过 `Foo.txt` 与 `foo.txt`，拿到大小写不敏感的机器上检出，工作区里只存得下一份。
            let sha = git_rev_parse(&root, ":Foo.txt");
            git(&root, &["update-index", "--add", "--cacheinfo", &format!("100644,{sha},foo.txt")]);

            let err = build_local(&root, &no_exclude()).expect_err("两条 index 条目在本机指向同一个文件 ⇒ 必须明确失败，不能二选一");
            let msg = format!("{err:#}");
            assert!(msg.contains("Foo.txt") && msg.contains("foo.txt"), "错误里要同时给出两条路径: {msg}");
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn crlf_working_tree_bytes_are_what_gets_reported_not_the_blob_size() {
        let root = temp_dir("autocrlf");
        git(&root, &["init", "-q"]);
        git(&root, &["config", "core.autocrlf", "true"]);
        write_file(&root, "script.sh", b"#!/bin/sh\r\necho hi\r\n");
        git(&root, &["add", "-A"]);

        // 从 index 重新检出：`core.autocrlf=true` 会把 index 里的 LF 换回工作区的 CRLF。
        std::fs::remove_file(root.join("script.sh")).unwrap();
        git(&root, &["checkout", "--", "script.sh"]);
        let worktree = std::fs::read(root.join("script.sh")).unwrap();
        let blob = {
            let out = std::process::Command::new("git").arg("-C").arg(&root).args(["cat-file", "-p", ":script.sh"]).output().unwrap();
            out.stdout
        };
        assert!(worktree.windows(2).any(|w| w == b"\r\n") && !blob.windows(2).any(|w| w == b"\r\n"), "前提：autocrlf 让工作区是 CRLF、index blob 是 LF（worktree={worktree:?} blob={blob:?}）");

        // forge 不做任何行尾转换：报的必须是**工作区**字节数，而不是 index 里那份 blob 的长度。
        let local = build_local(&root, &no_exclude()).unwrap();
        let size = match local.entries.get("script.sh") {
            Some(LocalEntry::File { size, .. }) => *size,
            other => panic!("script.sh 应该是普通文件: {other:?}"),
        };
        assert_eq!(size, worktree.len() as u64, "必须按工作区字节数同步；按 blob 长度报会让 CRT 的内容被截断/错位");
        assert_ne!(size, blob.len() as u64, "前提：两者确实不同，否则这条用例没有判别力");
        assert_eq!(file_mode(&local, "script.sh"), 0o644, "index 里是 100644 ⇒ 不做 shebang 猜测（判断只认 index）");

        // 第二次同步同样是空的：CRLF 不会让 mode/size 在两次扫描之间抖动
        assert!(diff(&local, &response_from_local(&local)).is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn stat_cache_invalidates_when_atomic_replace_keeps_same_size_and_mtime() {
        let root = temp_dir("stat-cache-atomic-replace");
        let cache = root.parent().unwrap().join(format!("cache-atomic-{}.v1", std::process::id()));
        let _ = std::fs::remove_file(&cache);
        let target = root.join("KeepSame.kt");
        write_file(&root, "KeepSame.kt", b"aaaa1111");
        let orig_meta = std::fs::metadata(&target).unwrap();
        let orig_mtime = orig_meta.modified().unwrap();

        let first = build_local_with_options(&root, &no_exclude(), 1024 * 1024, None, Some(&cache)).unwrap();
        let first_hash = match first.entries.get("KeepSame.kt") {
            Some(LocalEntry::File { content_hash: Some(h), .. }) => h.clone(),
            other => panic!("期望产出内容 sha256: {other:?}"),
        };

        // 原子替换：写新临时文件并把 mtime 伪造成完全一致，保持同 size 同 mtime，仅靠换 inode。
        let tmp = root.join(".tmp-atomic-replace");
        std::fs::write(&tmp, b"bbbb2222").unwrap();
        {
            let f = std::fs::OpenOptions::new().write(true).open(&tmp).unwrap();
            f.set_modified(orig_mtime).unwrap();
        }
        std::fs::rename(&tmp, &target).unwrap();

        let second = build_local_with_options(&root, &no_exclude(), 1024 * 1024, None, Some(&cache)).unwrap();
        let second_hash = match second.entries.get("KeepSame.kt") {
            Some(LocalEntry::File { content_hash: Some(h), .. }) => h.clone(),
            other => panic!("期望重新产出内容 sha256: {other:?}"),
        };
        assert_ne!(first_hash, second_hash, "原子替换换新 inode 时，即使 size/mtime 全同也必须失效重算 sha256");

        let _ = std::fs::remove_file(&cache);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn stat_cache_invalidates_when_inplace_overwrite_keeps_same_size_mtime_and_ino() {
        let root = temp_dir("stat-cache-inplace-ctime");
        let cache = root.parent().unwrap().join(format!("cache-inplace-{}.v1", std::process::id()));
        let _ = std::fs::remove_file(&cache);
        write_file(&root, "Inplace.kt", b"xxxx9999");
        let target = root.join("Inplace.kt");
        let orig_mtime = std::fs::metadata(&target).unwrap().modified().unwrap();
        let orig_ino = std::fs::metadata(&target).unwrap().ino();

        // 稍微拉开 >10ms 确保第一轮缓存落在 racy-guard 之外，真正考验 ctime_ns 失效。
        std::thread::sleep(std::time::Duration::from_millis(12));
        let first = build_local_with_options(&root, &no_exclude(), 1024 * 1024, None, Some(&cache)).unwrap();
        let first_hash = match first.entries.get("Inplace.kt") {
            Some(LocalEntry::File { content_hash: Some(h), .. }) => h.clone(),
            other => panic!("期望第一次得到 sha256: {other:?}"),
        };

        std::thread::sleep(std::time::Duration::from_millis(12));
        // 原地覆写相同大小的内容，再把 mtime 拨回原值，保持 ino/size/mtime/mode 全同，仅改变 ctime_ns。
        {
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new().write(true).open(&target).unwrap();
            f.write_all(b"yyyy8888").unwrap();
            f.flush().unwrap();
            f.set_modified(orig_mtime).unwrap();
        }
        assert_eq!(std::fs::metadata(&target).unwrap().ino(), orig_ino, "前提：原地覆写未改变 inode");

        let second = build_local_with_options(&root, &no_exclude(), 1024 * 1024, None, Some(&cache)).unwrap();
        let second_hash = match second.entries.get("Inplace.kt") {
            Some(LocalEntry::File { content_hash: Some(h), .. }) => h.clone(),
            other => panic!("期望第二次得到 sha256: {other:?}"),
        };
        assert_ne!(first_hash, second_hash, "原地覆写保留同 size/mtime/ino 时，ctime_ns 变化必须使缓存失效");

        let _ = std::fs::remove_file(&cache);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dir_prune_preserves_bare_build_slash_and_gitignore_while_pruning_double_star() {
        let root = temp_dir("dir-prune-boundary");
        write_file(&root, "build/source.c", b"int main() { return 0; }\n");
        write_file(&root, "app/build/outputs/app.apk", b"apk-bytes");
        write_file(&root, ".gitignore", b"local.properties\n");
        write_file(&root, "local.properties", b"sdk.dir=/opt/android\n");

        // 反证 1：`build/` 非递归规则不得把 build 目录剪掉，否则 build/source.c 静默丢失。
        let non_recursive_patterns = vec!["build/".to_string()];
        let non_recursive_exclude = {
            let mut b = globset::GlobSetBuilder::new();
            b.add(globset::Glob::new("build/").unwrap());
            b.build().unwrap()
        };
        let non_recursive_prune = build_safe_dir_prune_set(&non_recursive_patterns);
        assert!(non_recursive_prune.is_none(), "非 /** 规则不得进入安全子树剪枝集合");
        let plan_non_rec = build_local_with_options(
            &root,
            &non_recursive_exclude,
            1024 * 1024,
            non_recursive_prune.as_ref(),
            None,
        )
        .unwrap();
        assert!(plan_non_rec.entries.contains_key("build/source.c"), "build/ 不得隐式排除后代 source.c");
        assert!(plan_non_rec.entries.contains_key("local.properties"), ".gitignore 忽略文件必须照常纳入同步");

        // 反证 2：`**/build/**`（无 ! 否定规则）等价剪枝：app/build/outputs/app.apk 被排除，且与无剪枝结果逐键一致。
        let recursive_patterns = vec!["**/build/**".to_string()];
        let recursive_exclude = {
            let mut b = globset::GlobSetBuilder::new();
            b.add(globset::Glob::new("**/build/**").unwrap());
            b.build().unwrap()
        };
        let recursive_prune = build_safe_dir_prune_set(&recursive_patterns);
        assert!(recursive_prune.is_some(), "**/build/** 必须生成安全剪枝集");
        let plan_pruned = build_local_with_options(
            &root,
            &recursive_exclude,
            1024 * 1024,
            recursive_prune.as_ref(),
            None,
        )
        .unwrap();
        let plan_unpruned = build_local_with_options(&root, &recursive_exclude, 1024 * 1024, None, None).unwrap();
        assert_eq!(plan_pruned.entries, plan_unpruned.entries, "安全子树剪枝后的 LocalManifest 必须与无剪枝全扫 100% 逐键一致");
        assert!(!plan_pruned.entries.contains_key("app/build/outputs/app.apk"));
        assert!(!plan_pruned.entries.contains_key("build/source.c"));
        assert!(plan_pruned.entries.contains_key("local.properties"), "含 .gitignore 规则下仍不可漏传 local.properties");

        // 反证 3：一旦规则集含 `!` 否定规则，必须保守退回禁用剪枝。
        let negated_patterns = vec!["**/build/**".to_string(), "!**/build/keep.c".to_string()];
        assert!(build_safe_dir_prune_set(&negated_patterns).is_none(), "含 ! 否定规则时必须保守禁用剪枝");

        let _ = std::fs::remove_dir_all(&root);
    }
}
