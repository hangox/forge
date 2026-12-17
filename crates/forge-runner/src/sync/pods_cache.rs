//! runner 本地 Pods 内容寻址缓存。
//!
//! 缓存位于 `{workspace_root}/pods-cache/`，刻意不放在 `ws/` 下：workspace 回收按
//! workspace 三元组整目录处理，缓存是跨 workspace 共享的内容，不能被 reclaim 误删。
//! 只有完成构建后才允许 publish；materialize 和 publish 都使用 client/runner 共用的
//! CoW 目录复制，不使用 hardlink。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
#[cfg(test)]
use std::sync::{Arc, atomic::AtomicBool};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use forge_proto::cow::copy_tree_cow;
use forge_proto::pods_cache::PodsCacheRequest;

use crate::ownership::WorkspaceOwner;

const CACHE_DIR: &str = "pods-cache";
const PODS_DIR: &str = "Pods";
const MANIFEST_FILE: &str = "Manifest.lock";
const LAST_USED_FILE: &str = ".last-used";
/// 当前没有 manager 侧缓存台账，4 是经验上限，不是磁盘容量保证：min-age 保护期内可暂时
/// 超限，磁盘压力目前只打 runner WARN，manager 无可见字段，不能声称会被及时发现。
const DEFAULT_MAX_ENTRIES: usize = 4;
/// 新缓存至少保护一小时，避免刚完成的大同步立刻被下一次回收。
const DEFAULT_MIN_AGE: Duration = Duration::from_secs(60 * 60);

static CACHE_OPERATION_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static NEXT_TEMP_ID: AtomicUsize = AtomicUsize::new(0);
/// 仅用于 runner 日志升级的进程级计数：不按 cache key 隔离，任一 key 成功都会清零；
/// 没有 manager/health/metrics 出口，缓存长期失效目前只能靠查看 runner 日志发现。
static CACHE_FILL_FAILURES: AtomicUsize = AtomicUsize::new(0);

#[cfg(test)]
#[derive(Default)]
pub(crate) struct PublishOrderObserver {
    pub leaf_store_persisted: AtomicBool,
    pub publish_started_before_leaf_store: AtomicBool,
}

#[cfg(test)]
static TEST_PUBLISH_ORDER_OBSERVER: OnceLock<Mutex<Option<Arc<PublishOrderObserver>>>> = OnceLock::new();

#[cfg(test)]
pub(crate) fn set_test_publish_order_observer(observer: Option<Arc<PublishOrderObserver>>) {
    *TEST_PUBLISH_ORDER_OBSERVER
        .get_or_init(|| Mutex::new(None))
        .lock()
        .expect("Pods cache 测试观察器锁中毒") = observer;
}

#[cfg(test)]
pub(crate) fn mark_test_leaf_store_persisted() {
    if let Some(observer) = TEST_PUBLISH_ORDER_OBSERVER
        .get_or_init(|| Mutex::new(None))
        .lock()
        .expect("Pods cache 测试观察器锁中毒")
        .as_ref()
    {
        observer.leaf_store_persisted.store(true, Ordering::SeqCst);
    }
}

#[cfg(test)]
fn observe_test_publish_start() {
    if let Some(observer) = TEST_PUBLISH_ORDER_OBSERVER
        .get_or_init(|| Mutex::new(None))
        .lock()
        .expect("Pods cache 测试观察器锁中毒")
        .as_ref()
        && !observer.leaf_store_persisted.load(Ordering::SeqCst)
    {
        observer
            .publish_started_before_leaf_store
            .store(true, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MaterializeOutcome {
    Hit,
    Miss,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PublishOutcome {
    Published,
    AlreadyPresent,
    Skipped,
}

/// 命中后 client 与 runner 必须对同一相对目录同时排除；只加目录本身而不加 descendants
/// 会让文件继续进入 manifest，失效形态是“显示命中但仍白传”。
pub(crate) fn append_dynamic_excludes(exclude: &mut Vec<String>, pods_path: &str) {
    let base = pods_path.trim_end_matches('/');
    for pattern in [base.to_string(), format!("{base}/**")] {
        if !exclude.iter().any(|existing| existing == &pattern) {
            exclude.push(pattern);
        }
    }
}

#[derive(Debug)]
struct CacheEntry {
    root: PathBuf,
    last_used: SystemTime,
}

#[derive(Debug, Clone)]
pub(crate) struct PodsCacheStore {
    root: PathBuf,
    owner: WorkspaceOwner,
}

impl PodsCacheStore {
    pub(crate) fn new(workspace_root: &Path) -> Self {
        Self {
            root: workspace_root.join(CACHE_DIR),
            owner: WorkspaceOwner::default(),
        }
    }

    pub(crate) fn with_owner(mut self, owner: WorkspaceOwner) -> Self {
        self.owner = owner;
        self
    }

    pub(crate) fn is_valid(&self, request: &PodsCacheRequest) -> Result<bool> {
        let _guard = cache_operation_lock().lock().expect("Pods cache 锁中毒");
        if !request.is_well_formed() {
            return Ok(false);
        }
        let entry_root = self.entry_root(&request.podfile_lock_sha256);
        let cache_pods = entry_root.join(PODS_DIR);
        if !cache_pods.is_dir() {
            return Ok(false);
        }
        if !manifest_matches(&cache_pods, &request.podfile_checksum)? {
            self.invalidate_entry(&entry_root);
            tracing::warn!(key = %request.podfile_lock_sha256, "Pods 缓存 Manifest.lock 二次校验失败，已失效并按 miss 处理");
            return Ok(false);
        }
        Ok(true)
    }

    /// 命中后把 published `Pods/` 以 CoW/copy 物化进当前 workspace；任何 key/Manifest.lock
    /// 不一致都只返回 Miss，并让旧缓存失效，不把错误内容送进构建。
    pub(crate) fn materialize(
        &self,
        request: &PodsCacheRequest,
        destination: &Path,
    ) -> Result<MaterializeOutcome> {
        let _guard = cache_operation_lock().lock().expect("Pods cache 锁中毒");
        if !request.is_well_formed() {
            tracing::warn!("Pods 缓存请求字段不合法，按 miss 处理");
            return Ok(MaterializeOutcome::Miss);
        }
        let entry_root = self.entry_root(&request.podfile_lock_sha256);
        let cache_pods = entry_root.join(PODS_DIR);
        if !cache_pods.is_dir() {
            return Ok(MaterializeOutcome::Miss);
        }

        if !manifest_matches(&cache_pods, &request.podfile_checksum)? {
            self.invalidate_entry(&entry_root);
            tracing::warn!(key = %request.podfile_lock_sha256, "Pods 缓存 Manifest.lock 二次校验失败，已失效并按 miss 处理");
            return Ok(MaterializeOutcome::Miss);
        }

        let parent = destination.parent().context("Pods 目标路径没有父目录")?;
        self.owner
            .create_dir_all_owned(parent)
            .with_context(|| format!("创建 Pods 目标父目录失败: {}", parent.display()))?;
        self.owner
            .chown_path(parent)
            .with_context(|| format!("修正 Pods 目标父目录属主失败: {}", parent.display()))?;
        let staging = parent.join(unique_name("pods-materialize"));
        remove_path_if_exists(&staging)?;
        if let Err(err) = copy_tree_cow(&cache_pods, &staging) {
            let _ = remove_path_if_exists(&staging);
            return Err(err).with_context(|| {
                format!(
                    "CoW 物化 Pods 缓存失败: {} → {}",
                    cache_pods.display(),
                    staging.display()
                )
            });
        }
        if !manifest_matches(&staging, &request.podfile_checksum)? {
            let _ = remove_path_if_exists(&staging);
            self.invalidate_entry(&entry_root);
            tracing::warn!(key = %request.podfile_lock_sha256, "Pods 缓存物化后的 Manifest.lock 校验失败，已失效并按 miss 处理");
            return Ok(MaterializeOutcome::Miss);
        }
        self.owner
            .chown_tree(&staging)
            .with_context(|| format!("修正物化 Pods 属主失败: {}", staging.display()))?;
        remove_path_if_exists(destination)?;
        if let Err(err) = std::fs::rename(&staging, destination) {
            let _ = remove_path_if_exists(&staging);
            return Err(err).with_context(|| {
                format!(
                    "切换物化 Pods 目录失败: {} → {}",
                    staging.display(),
                    destination.display()
                )
            });
        }
        touch_last_used(&entry_root)?;
        Ok(MaterializeOutcome::Hit)
    }

    /// 构建和产物确认成功后才调用，把当前 workspace 的 Pods 原子发布到 cache key 下。
    /// source 仍在 workspace 内，先复制到 cache 临时目录，校验后再切换 published 目录。
    pub(crate) fn publish(
        &self,
        request: &PodsCacheRequest,
        source: &Path,
    ) -> Result<PublishOutcome> {
        let _guard = cache_operation_lock().lock().expect("Pods cache 锁中毒");
        if !request.is_well_formed() || !source.is_dir() {
            tracing::warn!(key = %request.podfile_lock_sha256, source = %source.display(), "Pods 缓存回填前置条件不满足，跳过回填");
            return Ok(PublishOutcome::Skipped);
        }
        if !manifest_matches(source, &request.podfile_checksum)? {
            tracing::warn!(key = %request.podfile_lock_sha256, source = %source.display(), "当前 workspace 的 Pods/Manifest.lock 校验不符，跳过缓存回填");
            return Ok(PublishOutcome::Skipped);
        }

        std::fs::create_dir_all(&self.root)
            .with_context(|| format!("创建 Pods 缓存根目录失败: {}", self.root.display()))?;
        let entry_root = self.entry_root(&request.podfile_lock_sha256);
        let existing_pods = entry_root.join(PODS_DIR);
        if existing_pods.is_dir() && manifest_matches(&existing_pods, &request.podfile_checksum)? {
            touch_last_used(&entry_root)?;
            return Ok(PublishOutcome::AlreadyPresent);
        }
        if entry_root.exists() {
            self.invalidate_entry(&entry_root);
        }

        let incoming_root = self.root.join(unique_name("pods-publish"));
        remove_path_if_exists(&incoming_root)?;
        std::fs::create_dir_all(&self.root)?;
        std::fs::create_dir_all(&incoming_root)?;
        if let Err(err) = copy_tree_cow(source, &incoming_root.join(PODS_DIR)) {
            let _ = remove_path_if_exists(&incoming_root);
            return Err(err)
                .with_context(|| format!("复制 Pods 到缓存临时目录失败: {}", source.display()));
        }
        self.owner
            .chown_tree(&incoming_root)
            .with_context(|| format!("修正发布 Pods 缓存属主失败: {}", incoming_root.display()))?;
        if !manifest_matches(&incoming_root.join(PODS_DIR), &request.podfile_checksum)? {
            let _ = remove_path_if_exists(&incoming_root);
            return Ok(PublishOutcome::Skipped);
        }
        touch_last_used(&incoming_root)?;
        if let Err(err) = std::fs::rename(&incoming_root, &entry_root) {
            let _ = remove_path_if_exists(&incoming_root);
            return Err(err).with_context(|| {
                format!(
                    "发布 Pods 缓存目录失败: {} → {}",
                    incoming_root.display(),
                    entry_root.display()
                )
            });
        }
        drop(_guard);
        self.evict_lru(DEFAULT_MAX_ENTRIES, DEFAULT_MIN_AGE);
        Ok(PublishOutcome::Published)
    }

    /// 供 runner 启动/测试调用的独立 LRU 回收。只回收超过 min-age 的旧条目，保护刚发布的
    /// 内容；如果保护期内条目太多，暂时超出 max 也不破坏正确性。
    pub(crate) fn evict_lru(&self, max_entries: usize, min_age: Duration) {
        let _guard = cache_operation_lock().lock().expect("Pods cache 锁中毒");
        let now = SystemTime::now();
        let mut entries = match self.read_entries() {
            Ok(entries) => entries,
            Err(err) => {
                tracing::warn!(root = %self.root.display(), error = %err, "读取 Pods 缓存目录失败，跳过 LRU 回收");
                return;
            }
        };
        entries.sort_by_key(|entry| entry.last_used);
        let mut remaining = entries.len();
        for entry in entries {
            if remaining <= max_entries {
                break;
            }
            let age = now
                .duration_since(entry.last_used)
                .unwrap_or(Duration::ZERO);
            if age < min_age {
                continue;
            }
            match std::fs::remove_dir_all(&entry.root) {
                Ok(()) => remaining -= 1,
                Err(err) => {
                    tracing::warn!(path = %entry.root.display(), error = %err, "回收 Pods 缓存条目失败")
                }
            }
        }
    }

    fn entry_root(&self, key: &str) -> PathBuf {
        self.root.join(key)
    }

    fn invalidate_entry(&self, entry_root: &Path) {
        if let Err(err) = remove_path_if_exists(entry_root) {
            tracing::warn!(path = %entry_root.display(), error = %err, "失效 Pods 缓存条目清理失败，后续仍按 miss 处理");
        }
    }

    fn read_entries(&self) -> Result<Vec<CacheEntry>> {
        let mut entries = Vec::new();
        let read_dir = match std::fs::read_dir(&self.root) {
            Ok(read_dir) => read_dir,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(entries),
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("读取 Pods 缓存目录失败: {}", self.root.display()));
            }
        };
        for item in read_dir {
            let item = item?;
            let root = item.path();
            if !item.file_type()?.is_dir()
                || root
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with('.'))
            {
                continue;
            }
            let last_used = std::fs::metadata(root.join(LAST_USED_FILE))
                .or_else(|_| std::fs::metadata(&root))
                .and_then(|metadata| metadata.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            entries.push(CacheEntry { root, last_used });
        }
        Ok(entries)
    }
}

/// 只有 `run_job` 已完成执行与产物收集并得到 succeeded 之后才调用；同步成功、构建失败或
/// 取消都不能提前污染 published cache。
pub(crate) async fn publish_after_success_for_workspace(
    store: &crate::sync::WorkspaceStore,
    job_id: &str,
    project_id: &str,
    project: &str,
    workspace_tag: Option<String>,
    build_succeeded: bool,
) {
    if !build_succeeded {
        return;
    }
    #[cfg(test)]
    observe_test_publish_start();
    let ws = store
        .get_or_create(crate::sync::WsKey {
            project_id: project_id.to_string(),
            project: project.to_string(),
            workspace_tag,
        })
        .await;
    let _workspace_guard = ws.sync_lock.lock().await;
    let meta = match ws.load_meta().await {
        Ok(meta) => meta,
        Err(err) => {
            tracing::warn!(job_id = %job_id, error = %err, "Pods 缓存回填：读取 workspace.json 失败，跳过回填");
            return;
        }
    };
    if meta.pods_cache_hit {
        return;
    }
    let (Some(key), Some(checksum), Some(path)) = (
        meta.pods_cache_key,
        meta.pods_cache_manifest_checksum,
        meta.pods_cache_path,
    ) else {
        return;
    };
    let request = PodsCacheRequest {
        podfile_lock_sha256: key,
        podfile_checksum: checksum,
        pods_path: path.clone(),
    };
    let source = ws.src_dir().join(path);
    let cache = PodsCacheStore::new(store.workspace_root()).with_owner(store.owner());
    let key_for_log = request.podfile_lock_sha256.clone();
    let result = tokio::task::spawn_blocking(move || cache.publish(&request, &source)).await;
    match result {
        Ok(Ok(PublishOutcome::Published)) => {
            reset_cache_fill_failures();
            tracing::info!(key = %key_for_log, "构建与产物确认成功，Pods 缓存已发布")
        }
        Ok(Ok(PublishOutcome::AlreadyPresent)) => {
            reset_cache_fill_failures();
            tracing::debug!(key = %key_for_log, "Pods 缓存已存在，无需重复发布")
        }
        Ok(Ok(PublishOutcome::Skipped)) => {
            record_cache_fill_failure(&key_for_log, "构建成功但缓存回填前置校验未通过")
        }
        Ok(Err(err)) => {
            let reason = format!("{err:#}");
            record_cache_fill_failure(&key_for_log, &reason)
        }
        Err(err) => {
            let reason = format!("回填任务 panic: {err}");
            record_cache_fill_failure(&key_for_log, &reason)
        }
    }
}

/// v1 JobSpec 适配入口；native v2 使用上面的 workspace 级入口复用同一回填语义。
pub(crate) async fn publish_after_success(
    store: &crate::sync::WorkspaceStore,
    spec: &forge_proto::generated::job_spec::JobSpec,
    build_succeeded: bool,
) {
    publish_after_success_for_workspace(
        store,
        &spec.job_id,
        &spec.project_id,
        &spec.project,
        spec.workspace_tag.clone().map(|tag| (*tag).clone()),
        build_succeeded,
    )
    .await;
}

fn record_cache_fill_failure(key: &str, reason: &str) {
    let consecutive = CACHE_FILL_FAILURES.fetch_add(1, Ordering::Relaxed) + 1;
    if consecutive >= 3 {
        tracing::error!(
            key,
            consecutive,
            reason,
            "Pods 缓存回填失败计数达到阈值（进程级、跨 key），缓存优化可能长期不可用；目前只能查看 runner 日志，请检查磁盘/文件系统"
        );
    } else {
        tracing::warn!(
            key,
            consecutive,
            reason,
            "Pods 缓存回填失败，构建结果不受影响"
        );
    }
}

fn reset_cache_fill_failures() {
    CACHE_FILL_FAILURES.store(0, Ordering::Relaxed);
}

fn cache_operation_lock() -> &'static Mutex<()> {
    CACHE_OPERATION_LOCK.get_or_init(|| Mutex::new(()))
}

fn unique_name(prefix: &str) -> String {
    let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    format!(".{prefix}-{}-{id}", std::process::id())
}

fn remove_path_if_exists(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_dir() && !metadata.file_type().is_symlink() => {
            std::fs::remove_dir_all(path)
        }
        Ok(_) => std::fs::remove_file(path),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn touch_last_used(entry_root: &Path) -> Result<()> {
    let marker = entry_root.join(LAST_USED_FILE);
    std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&marker)
        .with_context(|| format!("更新 Pods 缓存使用时间失败: {}", marker.display()))?;
    Ok(())
}

fn manifest_matches(pods_dir: &Path, expected_checksum: &str) -> Result<bool> {
    let path = pods_dir.join(MANIFEST_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(err)
                .with_context(|| format!("读取 Pods Manifest.lock 失败: {}", path.display()));
        }
    };
    Ok(manifest_checksum(&bytes).is_some_and(|actual| actual == expected_checksum))
}

fn manifest_checksum(bytes: &[u8]) -> Option<String> {
    String::from_utf8_lossy(bytes).lines().find_map(|line| {
        line.strip_prefix("PODFILE CHECKSUM:")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::WorkspaceMeta;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn request() -> PodsCacheRequest {
        PodsCacheRequest {
            podfile_lock_sha256: "a".repeat(64),
            podfile_checksum: "checksum-1".to_string(),
            pods_path: "acme_iOS/Pods".to_string(),
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "forge-runner-pods-cache-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_pods(dir: &Path, checksum: &str, bytes: &[u8]) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join(MANIFEST_FILE),
            format!("PODFILE CHECKSUM: {checksum}\n"),
        )
        .unwrap();
        std::fs::write(dir.join("PodFile.data"), bytes).unwrap();
    }

    #[test]
    fn miss_then_publish_then_hit_materializes_independent_tree() {
        let root = temp_dir("hit");
        let store = PodsCacheStore::new(&root);
        let req = request();
        let source = root.join("workspace/src/acme_iOS/Pods");
        write_pods(&source, &req.podfile_checksum, b"source");

        assert_eq!(
            store
                .materialize(&req, &root.join("workspace2/src/acme_iOS/Pods"))
                .unwrap(),
            MaterializeOutcome::Miss
        );
        assert_eq!(
            store.publish(&req, &source).unwrap(),
            PublishOutcome::Published
        );
        let destination = root.join("workspace2/src/acme_iOS/Pods");
        assert_eq!(
            store.materialize(&req, &destination).unwrap(),
            MaterializeOutcome::Hit
        );
        std::fs::write(destination.join("PodFile.data"), b"changed in workspace").unwrap();
        assert_eq!(
            std::fs::read(source.join("PodFile.data")).unwrap(),
            b"source"
        );
        assert_eq!(
            std::fs::read(
                root.join(CACHE_DIR)
                    .join(&req.podfile_lock_sha256)
                    .join(PODS_DIR)
                    .join("PodFile.data")
            )
            .unwrap(),
            b"source",
            "workspace 中的构建写入不能反向污染 published cache"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn materialize_applies_configured_workspace_owner() {
        if crate::ownership::current_identity().0 != 0 {
            eprintln!("跳过 root-only owner chown 回归：当前测试进程不是 root");
            return;
        }
        let root = temp_dir("owner");
        let req = request();
        let source = root.join("source/Pods");
        write_pods(&source, &req.podfile_checksum, b"source");
        let publisher = PodsCacheStore::new(&root);
        assert_eq!(
            publisher.publish(&req, &source).unwrap(),
            PublishOutcome::Published
        );

        let store = publisher.with_owner(crate::ownership::WorkspaceOwner::from_config(
            Some(1000),
            Some(1000),
        ));
        let destination = root.join("workspace/src/acme_iOS/Pods");
        assert_eq!(
            store.materialize(&req, &destination).unwrap(),
            MaterializeOutcome::Hit
        );
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::metadata(destination.join("PodFile.data")).unwrap();
        assert_eq!(metadata.uid(), 1000);
        assert_eq!(metadata.gid(), 1000);

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn manifest_checksum_mismatch_invalidates_old_cache_and_returns_miss() {
        let root = temp_dir("invalid");
        let store = PodsCacheStore::new(&root);
        let req = request();
        let source = root.join("source/Pods");
        write_pods(&source, "different", b"bad");
        let entry = root
            .join(CACHE_DIR)
            .join(&req.podfile_lock_sha256)
            .join(PODS_DIR);
        std::fs::create_dir_all(entry.parent().unwrap()).unwrap();
        write_pods(&entry, "different", b"bad");

        assert_eq!(
            store.materialize(&req, &root.join("dest/Pods")).unwrap(),
            MaterializeOutcome::Miss
        );
        assert!(
            !entry.parent().unwrap().exists(),
            "二次校验失败后旧缓存必须失效"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn publish_skips_when_build_source_manifest_does_not_match_request() {
        let root = temp_dir("publish-skip");
        let store = PodsCacheStore::new(&root);
        let req = request();
        let source = root.join("source/Pods");
        write_pods(&source, "wrong", b"bytes");
        assert_eq!(
            store.publish(&req, &source).unwrap(),
            PublishOutcome::Skipped
        );
        assert!(!root.join(CACHE_DIR).exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn failed_build_does_not_create_a_pods_cache_entry() {
        let root = temp_dir("failed-build");
        let store = crate::sync::WorkspaceStore::new(root.clone());
        let spec: forge_proto::generated::job_spec::JobSpec = serde_json::from_value(json!({
            "jobId": "job_podscachefailed1",
            "executionId": "exe_podscachefailed1",
            "jobSecret": "secret",
            "projectId": "prj_podscachefailed1",
            "project": "pod-cache-test",
            "workspaceTag": "wst_podscachefailed1",
            "workspace": root.join("ws/src").to_string_lossy(),
            "reservationId": "rsv_podscachefailed1",
            "image": {"source": "registry", "image": "unused", "tag": "unused"},
            "command": ["true"],
            "artifacts": [],
            "mounts": [],
            "dockerArgs": {},
            "env": {},
            "limits": {"maxArtifactBytes": 1}
        }))
        .unwrap();
        let ws = store
            .get_or_create(crate::sync::WsKey {
                project_id: "prj_podscachefailed1".to_string(),
                project: "pod-cache-test".to_string(),
                workspace_tag: Some("wst_podscachefailed1".to_string()),
            })
            .await;
        let source = ws.src_dir().join("acme_iOS/Pods");
        write_pods(&source, "checksum-1", b"staged Pods");
        WorkspaceMeta {
            pods_cache_key: Some("a".repeat(64)),
            pods_cache_manifest_checksum: Some("checksum-1".to_string()),
            pods_cache_path: Some("acme_iOS/Pods".to_string()),
            pods_cache_hit: false,
            ..Default::default()
        }
        .store(&ws.dir, &crate::ownership::WorkspaceOwner::default())
        .await
        .unwrap();

        publish_after_success(&store, &spec, false).await;
        assert!(
            !root.join(CACHE_DIR).exists(),
            "构建失败时不能创建 published Pods 缓存"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn repeated_cache_fill_failures_are_counted_for_an_escalated_signal() {
        reset_cache_fill_failures();
        record_cache_fill_failure("a".repeat(64).as_str(), "forced failure");
        record_cache_fill_failure("a".repeat(64).as_str(), "forced failure");
        record_cache_fill_failure("a".repeat(64).as_str(), "forced failure");
        assert_eq!(CACHE_FILL_FAILURES.load(Ordering::Relaxed), 3);
        reset_cache_fill_failures();
    }

    #[test]
    fn lru_reclaims_old_entries_but_keeps_the_configured_limit() {
        let root = temp_dir("lru");
        let store = PodsCacheStore::new(&root);
        for key in ["a", "b", "c"] {
            let entry = root.join(CACHE_DIR).join(key);
            std::fs::create_dir_all(entry.join(PODS_DIR)).unwrap();
            std::fs::write(entry.join(LAST_USED_FILE), b"").unwrap();
        }

        store.evict_lru(1, Duration::from_secs(60 * 60));
        let protected = std::fs::read_dir(root.join(CACHE_DIR)).unwrap().count();
        assert_eq!(protected, 3, "min-age 保护期内不能回收刚创建的缓存条目");

        store.evict_lru(1, Duration::ZERO);
        let remaining = std::fs::read_dir(root.join(CACHE_DIR)).unwrap().count();
        assert_eq!(remaining, 1, "保护期为零时，LRU 应该把条目收敛到配置上限");
        let _ = std::fs::remove_dir_all(root);
    }
}
