//! per-job 历史日志与附属元数据（`{workspace_root}/logs/`）的动态自动回收（TTL + 总容量上限 LRU）。
//!
//! ## 背景与目标
//! `logs/` 按 `job_id` 存放每次执行的日志及辅助清单（`.log` / `.log.secret` / `.log.generation` /
//! `.artifacts.json` / `.sync-files.json` / `.{execution_id}.native-artifacts.json`）。由于
//! runner 侧不维护 `workspace -> job_id` 反向索引，workspace 回收不会清理这些文件，长期运行会持续累积。
//! 本模块在独立后台低频循环中按 `job_id` 整组扫描与回收，绝不阻塞心跳与领活主链路。
//!
//! ## 4 条硬保护守卫（缺一不可）
//! 1. 当前处于 `active_jobs` 集合中的 `job_id` 绝不删；
//! 2. 存在 `{job_id}.result.json`（或其 `.tmp`，即尚未完成上报的 pending_result）绝不删；
//! 3. 存在 `{job_id}.recovery.json`（或其 `.tmp`，即在飞/待启动恢复记录）绝不删；
//! 4. 组内最新 `mtime` 位于最近安全保护窗口（默认 10 分钟；含未来时间戳以防时钟回拨）的 `job_id` 绝不删，
//!    避免刚完结的构建仍在被 `forge pull` 或日志读者消费时被误删。
//!
//! ## 淘汰顺序与边界
//! - 仅识别并回收已知受管后缀的普通文件（跳过目录、符号链接与未知第三方文件）；
//! - 阶段 ①（TTL）：若 `max_age_days > 0`，先按整组删除最新 `mtime` 超过 `max_age_days` 天的未受保护组；
//! - 阶段 ②（总容量 LRU）：若 `max_total_bytes > 0` 且剩余受管总字节仍超上限，按组内最新 `mtime`
//!   从旧到新整组删除未受保护组，直至 `<= max_total_bytes` 或无可回收组。
//! - 容错：目录不存在直接跳过；单文件 `ENOENT` 记 `debug`，权限不足（如 root 遗留文件 `EACCES`）记
//!   `warn` 跳过并继续清理其余文件，绝不 panic。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use tokio_util::sync::CancellationToken;

use super::ActiveJobs;

/// 默认 per-job 日志 TTL 保留天数（30 天）。
pub const DEFAULT_JOB_LOGS_MAX_AGE_DAYS: u64 = 30;

/// 默认 `logs/` 受管文件总容量上限（2 GiB）。
pub const DEFAULT_JOB_LOGS_MAX_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// 刚完结任务的安全保护窗口（10 分钟），避免与 `forge pull` / 尾日志读取发生竞态。
pub const DEFAULT_RECENT_PROTECT_WINDOW: Duration = Duration::from_secs(10 * 60);

/// 后台循环启动后首次扫描前的延时（60 秒），避开 runner 启动恢复与首轮建连高峰。
const DEFAULT_INITIAL_DELAY: Duration = Duration::from_secs(60);

/// 后台低频扫描周期（1 小时）。
const DEFAULT_SCAN_INTERVAL: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobLogReclaimPolicy {
    /// 超过该天数的未受保护 job 整组淘汰；`0` 表示关闭按时间淘汰。
    pub max_age_days: u64,
    /// `logs/` 下受管文件总容量上限（字节）；`0` 表示关闭按容量 LRU 淘汰。
    pub max_total_bytes: u64,
    /// 近期修改保护窗口（默认 10 分钟）。
    pub recent_protect_window: Duration,
    /// 启动后首次扫描延时（默认 60 秒）。
    pub initial_delay: Duration,
    /// 扫描周期（默认 1 小时）。
    pub scan_interval: Duration,
}

impl JobLogReclaimPolicy {
    pub fn from_limits(max_age_days: u64, max_total_bytes: u64) -> Self {
        Self {
            max_age_days,
            max_total_bytes,
            recent_protect_window: DEFAULT_RECENT_PROTECT_WINDOW,
            initial_delay: DEFAULT_INITIAL_DELAY,
            scan_interval: DEFAULT_SCAN_INTERVAL,
        }
    }
}

impl Default for JobLogReclaimPolicy {
    fn default() -> Self {
        Self::from_limits(DEFAULT_JOB_LOGS_MAX_AGE_DAYS, DEFAULT_JOB_LOGS_MAX_TOTAL_BYTES)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct JobLogReclaimStats {
    pub ttl_removed_groups: usize,
    pub ttl_removed_files: usize,
    pub ttl_removed_bytes: u64,
    pub lru_removed_groups: usize,
    pub lru_removed_files: usize,
    pub lru_removed_bytes: u64,
    pub remaining_groups: usize,
    pub remaining_bytes: u64,
    pub skipped_errors: usize,
}

impl JobLogReclaimStats {
    pub fn any_removed(&self) -> bool {
        self.ttl_removed_files > 0 || self.lru_removed_files > 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    /// 已知受管的 per-job 日志或附属元数据文件，允许按整组策略回收。
    ManagedFile,
    /// 保护哨兵文件（`.result.json` / `.recovery.json` 及对应 `.tmp`）：本模块绝不删除，
    /// 只要存在即将所属 `job_id` 整组标为受保护豁免。
    ProtectedSentinel,
}

/// 校验提取出的 `job_id` 片段合法且非空（不含路径分隔符或相对段）。
fn is_valid_id_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && !segment.contains('/')
        && !segment.contains('\\')
}

/// 将 `log_dir` 下单个文件名解析为 `(job_id, EntryKind)`；未知第三方文件返回 `None`（绝不触碰）。
fn parse_log_dir_entry(file_name: &str) -> Option<(String, EntryKind)> {
    const PROTECTED_SUFFIXES: &[&str] = &[
        ".result.json",
        ".result.json.tmp",
        ".recovery.json",
        ".recovery.json.tmp",
    ];
    for suffix in PROTECTED_SUFFIXES {
        if let Some(job_id) = file_name.strip_suffix(suffix) {
            return is_valid_id_segment(job_id).then(|| (job_id.to_string(), EntryKind::ProtectedSentinel));
        }
    }

    // native 叶子清单格式固定为 `{job_id}.{execution_id}.native-artifacts.json[.tmp]`。
    const NATIVE_ARTIFACT_SUFFIXES: &[&str] = &[
        ".native-artifacts.json",
        ".native-artifacts.json.tmp",
    ];
    for suffix in NATIVE_ARTIFACT_SUFFIXES {
        if let Some(stem) = file_name.strip_suffix(suffix) {
            let (job_id, execution_id) = stem.rsplit_once('.')?;
            if is_valid_id_segment(job_id) && is_valid_id_segment(execution_id) {
                return Some((job_id.to_string(), EntryKind::ManagedFile));
            }
            return None;
        }
    }

    // 注意长后缀优先于 `.log`，防止 `{job_id}.log.secret` 被错配为 `job_id = "{job_id}.log"`。
    const MANAGED_SUFFIXES: &[&str] = &[
        ".log.secret.tmp",
        ".log.secret",
        ".log.generation.tmp",
        ".log.generation",
        ".artifacts.json.tmp",
        ".artifacts.json",
        ".sync-files.json.tmp",
        ".sync-files.json",
        ".log",
    ];
    for suffix in MANAGED_SUFFIXES {
        if let Some(job_id) = file_name.strip_suffix(suffix) {
            return is_valid_id_segment(job_id).then(|| (job_id.to_string(), EntryKind::ManagedFile));
        }
    }

    None
}

struct ManagedFileEntry {
    path: PathBuf,
    bytes: u64,
}

struct JobLogGroup {
    job_id: String,
    files: Vec<ManagedFileEntry>,
    total_bytes: u64,
    latest_mtime: Option<SystemTime>,
    has_protected_sentinel: bool,
}

impl JobLogGroup {
    fn new(job_id: String) -> Self {
        Self {
            job_id,
            files: Vec::new(),
            total_bytes: 0,
            latest_mtime: None,
            has_protected_sentinel: false,
        }
    }

    fn observe_mtime(&mut self, mtime: SystemTime) {
        match self.latest_mtime {
            Some(prev) if prev >= mtime => {}
            _ => self.latest_mtime = Some(mtime),
        }
    }
}

/// 删除单个组内的所有受管文件，返回 `(已删文件数, 本轮实删字节数, 盘上已释放总字节含并发消失, 跳过错误数, 组是否已清空)`。
fn remove_group_files(group: &JobLogGroup) -> (usize, u64, u64, usize, bool) {
    let mut removed_files = 0usize;
    let mut removed_bytes = 0u64;
    let mut freed_bytes = 0u64;
    let mut skipped_errors = 0usize;

    for file in &group.files {
        match std::fs::remove_file(&file.path) {
            Ok(()) => {
                removed_files += 1;
                removed_bytes = removed_bytes.saturating_add(file.bytes);
                freed_bytes = freed_bytes.saturating_add(file.bytes);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                tracing::debug!(
                    job_id = %group.job_id,
                    path = %file.path.display(),
                    "历史日志回收：文件已被并发删除，跳过"
                );
                // 磁盘上已不存在该文件，不再计入剩余占用，也不虚报为本轮删除字节。
                freed_bytes = freed_bytes.saturating_add(file.bytes);
            }
            Err(err) => {
                skipped_errors += 1;
                tracing::warn!(
                    job_id = %group.job_id,
                    path = %file.path.display(),
                    error = %err,
                    "历史日志回收：删除文件失败（可能为权限不足或属主异常），跳过并继续"
                );
            }
        }
    }

    let fully_cleared = skipped_errors == 0;
    (removed_files, removed_bytes, freed_bytes, skipped_errors, fully_cleared)
}

/// 执行一次同步 `logs/` 扫描与整组回收（供后台 `spawn_blocking` 与单测直接调用）。
pub fn reclaim_job_logs_once(
    log_dir: &Path,
    active_job_ids: &HashSet<String>,
    policy: &JobLogReclaimPolicy,
    now: SystemTime,
) -> JobLogReclaimStats {
    let mut stats = JobLogReclaimStats::default();

    let entries = match std::fs::read_dir(log_dir) {
        Ok(it) => it,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return stats,
        Err(err) => {
            tracing::warn!(dir = %log_dir.display(), error = %err, "历史日志回收：读取 logs 目录失败，跳过本轮");
            stats.skipped_errors += 1;
            return stats;
        }
    };

    let mut groups: HashMap<String, JobLogGroup> = HashMap::new();
    for entry_res in entries {
        let entry = match entry_res {
            Ok(e) => e,
            Err(err) => {
                tracing::warn!(dir = %log_dir.display(), error = %err, "历史日志回收：枚举目录条目失败，跳过");
                stats.skipped_errors += 1;
                continue;
            }
        };
        let Some(file_name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Some((job_id, kind)) = parse_log_dir_entry(&file_name) else {
            continue;
        };
        let path = entry.path();
        // 使用 symlink_metadata 避免跟随外部符号链接误删目标。
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                tracing::warn!(path = %path.display(), error = %err, "历史日志回收：读取文件元数据失败，跳过");
                stats.skipped_errors += 1;
                continue;
            }
        };
        if !meta.file_type().is_file() {
            continue;
        }

        let group = groups
            .entry(job_id.clone())
            .or_insert_with(|| JobLogGroup::new(job_id));
        if let Ok(mtime) = meta.modified() {
            group.observe_mtime(mtime);
        }

        match kind {
            EntryKind::ProtectedSentinel => {
                group.has_protected_sentinel = true;
            }
            EntryKind::ManagedFile => {
                let bytes = meta.len();
                group.total_bytes = group.total_bytes.saturating_add(bytes);
                group.files.push(ManagedFileEntry { path, bytes });
            }
        }
    }

    let mut total_managed_bytes: u64 = 0;
    let mut protected_groups = 0usize;
    let mut reclaimable: Vec<JobLogGroup> = Vec::new();

    for group in groups.into_values() {
        if group.files.is_empty() {
            continue;
        }
        total_managed_bytes = total_managed_bytes.saturating_add(group.total_bytes);

        let is_active = active_job_ids.contains(&group.job_id);
        let is_recent = match group.latest_mtime {
            // 无法读 mtime 或文件时间晚于 now（时钟回拨）均保守保护。
            None => true,
            Some(mtime) => match now.duration_since(mtime) {
                Ok(age) => age < policy.recent_protect_window,
                Err(_) => true,
            },
        };

        if is_active || group.has_protected_sentinel || is_recent {
            protected_groups += 1;
            continue;
        }
        reclaimable.push(group);
    }

    // 按组最新 mtime 从旧到新排序（相等时按 job_id 确定性排序）。
    reclaimable.sort_by(|a, b| {
        let ta = a.latest_mtime.unwrap_or(SystemTime::UNIX_EPOCH);
        let tb = b.latest_mtime.unwrap_or(SystemTime::UNIX_EPOCH);
        ta.cmp(&tb).then_with(|| a.job_id.cmp(&b.job_id))
    });

    let mut remaining_bytes = total_managed_bytes;
    let mut survivors: Vec<JobLogGroup> = Vec::new();
    let ttl = if policy.max_age_days > 0 {
        Some(Duration::from_secs(policy.max_age_days.saturating_mul(86_400)))
    } else {
        None
    };

    // 阶段 ①：按 TTL 淘汰最新 mtime 超过 max_age_days 的整组。
    let mut unremoved_groups = 0usize;
    for group in reclaimable {
        let expired = ttl.is_some_and(|max_age| {
            group
                .latest_mtime
                .and_then(|mtime| now.duration_since(mtime).ok())
                .is_some_and(|age| age > max_age)
        });
        if expired {
            let (files, bytes, freed, errs, cleared) = remove_group_files(&group);
            stats.ttl_removed_files += files;
            stats.ttl_removed_bytes = stats.ttl_removed_bytes.saturating_add(bytes);
            stats.skipped_errors += errs;
            remaining_bytes = remaining_bytes.saturating_sub(freed);
            if cleared {
                stats.ttl_removed_groups += 1;
            } else {
                unremoved_groups += 1;
            }
        } else {
            survivors.push(group);
        }
    }

    // 阶段 ②：若剩余受管总字节仍超上限，按最旧 mtime 整组 LRU 淘汰直至 <= max_total_bytes。
    for group in survivors {
        if policy.max_total_bytes > 0 && remaining_bytes > policy.max_total_bytes {
            let (files, bytes, freed, errs, cleared) = remove_group_files(&group);
            stats.lru_removed_files += files;
            stats.lru_removed_bytes = stats.lru_removed_bytes.saturating_add(bytes);
            stats.skipped_errors += errs;
            remaining_bytes = remaining_bytes.saturating_sub(freed);
            if cleared {
                stats.lru_removed_groups += 1;
            } else {
                unremoved_groups += 1;
            }
        } else {
            unremoved_groups += 1;
        }
    }

    stats.remaining_groups = protected_groups + unremoved_groups;
    stats.remaining_bytes = remaining_bytes;
    stats
}

/// 启动独立后台低频回收循环（默认启动延时 60s 后首扫，之后每 1h 扫一次，响应 `shutdown` 退出）。
/// 绝不阻塞 `heartbeat_loop` 与 `slot_loop`，且不在磁盘 I/O 期间持有 `active_jobs` 锁。
pub fn spawn_background_log_reclaim(
    log_dir: PathBuf,
    active_jobs: ActiveJobs,
    policy: JobLogReclaimPolicy,
    shutdown: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if policy.max_age_days == 0 && policy.max_total_bytes == 0 {
            tracing::info!(
                dir = %log_dir.display(),
                "[log-reclaim] job_logs_max_age_days 与 job_logs_max_total_bytes 均为 0，跳过后台历史日志自动回收"
            );
            return;
        }
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(policy.initial_delay) => {}
        }

        loop {
            let active_snapshot: HashSet<String> = {
                let guard = active_jobs.lock().await;
                guard.keys().cloned().collect()
            };
            let dir_for_scan = log_dir.clone();
            let res = tokio::task::spawn_blocking(move || {
                reclaim_job_logs_once(&dir_for_scan, &active_snapshot, &policy, SystemTime::now())
            })
            .await;

            match res {
                Ok(stats) => {
                    if stats.any_removed() || stats.skipped_errors > 0 {
                        tracing::info!(
                            dir = %log_dir.display(),
                            ttl_removed_groups = stats.ttl_removed_groups,
                            ttl_removed_files = stats.ttl_removed_files,
                            ttl_removed_bytes = stats.ttl_removed_bytes,
                            lru_removed_groups = stats.lru_removed_groups,
                            lru_removed_files = stats.lru_removed_files,
                            lru_removed_bytes = stats.lru_removed_bytes,
                            remaining_groups = stats.remaining_groups,
                            remaining_bytes = stats.remaining_bytes,
                            skipped_errors = stats.skipped_errors,
                            "[log-reclaim] 历史 job 日志后台回收完成"
                        );
                    }
                }
                Err(err) => {
                    tracing::error!(error = %err, "[log-reclaim] 历史 job 日志后台回收任务 panic");
                }
            }

            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(policy.scan_interval) => {}
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use filetime::{FileTime, set_file_mtime};

    fn temp_log_dir(tag: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "forge-runner-log-reclaim-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_sized_file_with_mtime(path: &Path, len: usize, mtime: SystemTime) {
        std::fs::write(path, vec![b'x'; len]).unwrap();
        set_file_mtime(path, FileTime::from_system_time(mtime)).unwrap();
    }

    fn create_full_job_group(dir: &Path, job_id: &str, log_bytes: usize, mtime: SystemTime) -> Vec<PathBuf> {
        let files = vec![
            (dir.join(format!("{job_id}.log")), log_bytes),
            (dir.join(format!("{job_id}.log.secret")), 16),
            (dir.join(format!("{job_id}.log.generation")), 32),
            (dir.join(format!("{job_id}.artifacts.json")), 64),
            (dir.join(format!("{job_id}.sync-files.json")), 48),
            (dir.join(format!("{job_id}.exe_01.native-artifacts.json")), 80),
        ];
        for (path, size) in &files {
            write_sized_file_with_mtime(path, *size, mtime);
        }
        files.into_iter().map(|(p, _)| p).collect()
    }

    #[test]
    fn parse_log_dir_entry_recognizes_known_files_and_ignores_unknown_ones() {
        assert_eq!(parse_log_dir_entry("job_abc.log"), Some(("job_abc".into(), EntryKind::ManagedFile)));
        assert_eq!(parse_log_dir_entry("job_abc.log.secret"), Some(("job_abc".into(), EntryKind::ManagedFile)));
        assert_eq!(parse_log_dir_entry("job_abc.log.generation"), Some(("job_abc".into(), EntryKind::ManagedFile)));
        assert_eq!(parse_log_dir_entry("job_abc.artifacts.json"), Some(("job_abc".into(), EntryKind::ManagedFile)));
        assert_eq!(parse_log_dir_entry("job_abc.sync-files.json"), Some(("job_abc".into(), EntryKind::ManagedFile)));
        assert_eq!(
            parse_log_dir_entry("job_abc.exe_123.native-artifacts.json"),
            Some(("job_abc".into(), EntryKind::ManagedFile))
        );
        assert_eq!(
            parse_log_dir_entry("job_abc.result.json"),
            Some(("job_abc".into(), EntryKind::ProtectedSentinel))
        );
        assert_eq!(
            parse_log_dir_entry("job_abc.recovery.json"),
            Some(("job_abc".into(), EntryKind::ProtectedSentinel))
        );
        // 未知第三方文件或畸形名称一律忽略
        assert_eq!(parse_log_dir_entry("README.txt"), None);
        assert_eq!(parse_log_dir_entry(".log"), None);
        assert_eq!(parse_log_dir_entry("onlyone.native-artifacts.json"), None);
        assert_eq!(parse_log_dir_entry("custom.json"), None);
    }

    /// 验收 ①：超过 TTL（max_age_days）的整组已知关联文件全部删除，未过期组与未知第三方文件完好保留。
    #[test]
    fn reclaim_removes_expired_job_group_atomically_and_keeps_fresh_and_unknown_files() {
        let dir = temp_log_dir("ttl");
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let expired_mtime = now - Duration::from_secs(31 * 86_400);
        let fresh_mtime = now - Duration::from_secs(5 * 86_400);

        let expired_files = create_full_job_group(&dir, "job_expired_01", 1000, expired_mtime);
        let fresh_files = create_full_job_group(&dir, "job_fresh_01", 1000, fresh_mtime);
        let unknown_file = dir.join("third-party-note.txt");
        write_sized_file_with_mtime(&unknown_file, 256, expired_mtime);

        let policy = JobLogReclaimPolicy::from_limits(30, 1024 * 1024);
        let stats = reclaim_job_logs_once(&dir, &HashSet::new(), &policy, now);

        assert_eq!(stats.ttl_removed_groups, 1);
        assert_eq!(stats.ttl_removed_files, expired_files.len());
        assert_eq!(stats.lru_removed_groups, 0);
        assert_eq!(stats.remaining_groups, 1);
        for p in &expired_files {
            assert!(!p.exists(), "过期组的受管关联文件应被整组删除: {}", p.display());
        }
        for p in &fresh_files {
            assert!(p.exists(), "未过期组文件应完整保留: {}", p.display());
        }
        assert!(unknown_file.exists(), "未知第三方文件绝不能被删除");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验收 ②：未过 TTL 但总字节超 `max_total_bytes` 时，严格按组最新 mtime 从旧到新整组 LRU 淘汰至 <= 上限。
    #[test]
    fn reclaim_evicts_oldest_groups_by_lru_until_within_max_total_bytes() {
        let dir = temp_log_dir("lru");
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);

        // 三组均未超 30 天 TTL 且均已离开 10 分钟保护窗，每组总字节 = 1000 + 16 + 32 + 64 + 48 + 80 = 1240B
        let oldest = create_full_job_group(&dir, "job_lru_oldest", 1000, now - Duration::from_secs(10 * 86_400));
        let middle = create_full_job_group(&dir, "job_lru_middle", 1000, now - Duration::from_secs(5 * 86_400));
        let newest = create_full_job_group(&dir, "job_lru_newest", 1000, now - Duration::from_secs(3600));

        // 上限设为 1500B（仅容得下 1 组 1240B，容不下 2 组 2480B）⇒ 必淘汰 oldest 和 middle，保留 newest。
        let policy = JobLogReclaimPolicy::from_limits(30, 1500);
        let stats = reclaim_job_logs_once(&dir, &HashSet::new(), &policy, now);

        assert_eq!(stats.ttl_removed_groups, 0);
        assert_eq!(stats.lru_removed_groups, 2);
        assert_eq!(stats.lru_removed_files, oldest.len() + middle.len());
        assert_eq!(stats.remaining_groups, 1);
        assert_eq!(stats.remaining_bytes, 1240);
        assert!(stats.remaining_bytes <= policy.max_total_bytes);

        for p in oldest.iter().chain(middle.iter()) {
            assert!(!p.exists(), "较旧组应被 LRU 整组删除: {}", p.display());
        }
        for p in &newest {
            assert!(p.exists(), "最新组应被保留: {}", p.display());
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验收 ③：4 条硬保护守卫全部豁免——即便全部已超过 TTL 且总容量上限极小（1 字节），
    /// 4 类受保护组也绝不能删除任何一个文件。
    #[test]
    fn reclaim_enforces_all_four_hard_protection_guards() {
        let dir = temp_log_dir("guards");
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let very_old = now - Duration::from_secs(90 * 86_400);
        let within_10m = now - Duration::from_secs(3 * 60);

        // 守卫 1：在 active_jobs 中
        let active_files = create_full_job_group(&dir, "job_guard_active", 2000, very_old);
        let active_set = HashSet::from(["job_guard_active".to_string()]);

        // 守卫 2：存在 {job_id}.result.json
        let pending_files = create_full_job_group(&dir, "job_guard_pending", 2000, very_old);
        let pending_sentinel = dir.join("job_guard_pending.result.json");
        write_sized_file_with_mtime(&pending_sentinel, 64, very_old);

        // 守卫 3：存在 {job_id}.recovery.json
        let recovery_files = create_full_job_group(&dir, "job_guard_recovery", 2000, very_old);
        let recovery_sentinel = dir.join("job_guard_recovery.recovery.json");
        write_sized_file_with_mtime(&recovery_sentinel, 64, very_old);

        // 守卫 4：组内有文件最新 mtime 在 10 分钟保护窗内（即便同组 .log 文件很旧，应取组内最新 mtime）
        let recent_files = create_full_job_group(&dir, "job_guard_recent", 2000, very_old);
        set_file_mtime(&recent_files[3], FileTime::from_system_time(within_10m)).unwrap();

        // 对照组：不受任何守卫保护的过期组，证明本次扫描真的在干活（防空实现假绿）
        let victim_files = create_full_job_group(&dir, "job_unprotected_victim", 2000, very_old);

        // 极端激进策略：1 天 TTL + 1 字节总上限
        let policy = JobLogReclaimPolicy::from_limits(1, 1);
        let stats = reclaim_job_logs_once(&dir, &active_set, &policy, now);

        assert_eq!(stats.ttl_removed_groups, 1, "仅未受保护的对照组应被淘汰");
        assert_eq!(stats.lru_removed_groups, 0);
        assert_eq!(stats.remaining_groups, 4, "4 条守卫保护的 4 组必须全部留存");

        for p in &victim_files {
            assert!(!p.exists(), "未受保护对照组必须被删除以证伪空实现");
        }
        for p in active_files
            .iter()
            .chain(pending_files.iter())
            .chain(recovery_files.iter())
            .chain(recent_files.iter())
        {
            assert!(p.exists(), "受 4 条硬守卫保护的文件绝不能被删: {}", p.display());
        }
        assert!(pending_sentinel.exists(), "result.json 哨兵文件绝不能被删");
        assert!(recovery_sentinel.exists(), "recovery.json 哨兵文件绝不能被删");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 验收 ④：缺失目录与权限不足（`EACCES`）均优雅降级、零 panic。
    #[test]
    fn reclaim_handles_missing_dir_and_unwritable_entries_without_panicking() {
        let missing = std::env::temp_dir().join(format!("forge-runner-log-reclaim-nonexistent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&missing);
        let stats = reclaim_job_logs_once(&missing, &HashSet::new(), &JobLogReclaimPolicy::default(), SystemTime::now());
        assert_eq!(stats, JobLogReclaimStats::default());

        #[cfg(unix)]
        if crate::ownership::current_identity().0 != 0 {
            use std::os::unix::fs::PermissionsExt;
            let dir = temp_log_dir("eacces");
            let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
            let old = now - Duration::from_secs(60 * 86_400);
            let log_path = dir.join("job_readonly.log");
            write_sized_file_with_mtime(&log_path, 512, old);
            // 去掉目录写权限，使 remove_file 返回 EACCES
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();

            let stats = reclaim_job_logs_once(&dir, &HashSet::new(), &JobLogReclaimPolicy::from_limits(30, 1), now);
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

            assert_eq!(stats.skipped_errors, 1, "权限不足删除失败应记录跳过错误而不 panic");
            assert!(log_path.exists(), "删除失败的文件仍存在且被计入剩余容量");
            assert_eq!(stats.remaining_bytes, 512);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// 验收 ⑤：后台循环 `spawn_background_log_reclaim` 在 `initial_delay` 后自动执行回收，
    /// 且收到 `shutdown.cancel()` 时立即优雅退出不挂起。
    #[tokio::test]
    async fn background_log_reclaim_loop_runs_and_stops_on_shutdown() {
        let dir = temp_log_dir("bg-loop");
        let old = SystemTime::now() - Duration::from_secs(45 * 86_400);
        let expired = create_full_job_group(&dir, "job_bg_expired", 512, old);

        let active_jobs = crate::exec::new_active_jobs();
        let shutdown = CancellationToken::new();
        let policy = JobLogReclaimPolicy {
            max_age_days: 30,
            max_total_bytes: 2 * 1024 * 1024 * 1024,
            recent_protect_window: DEFAULT_RECENT_PROTECT_WINDOW,
            initial_delay: Duration::from_millis(10),
            scan_interval: Duration::from_secs(3600),
        };

        let handle = spawn_background_log_reclaim(dir.clone(), active_jobs, policy, shutdown.clone());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while expired.iter().any(|p| p.exists()) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        for p in &expired {
            assert!(!p.exists(), "后台回收循环应在首扫后清理过期整组文件: {}", p.display());
        }

        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("后台回收循环应在收到 shutdown 后 1s 内退出")
            .expect("后台回收任务不应 panic");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
