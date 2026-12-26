//! `JobDataService`：job 终态事后自查数据的 transport-neutral 业务语义（T10 从 `api/jobs.rs`
//! 下沉）——产物下载 + 同步文件快照。鉴权（`X-Forge-Job-Secret` 比对）和"定位文件/快照"是
//! 业务；Range 解析、响应头组装、wire 形态转换是 HTTP 适配，留在 `api/jobs.rs`。

use std::collections::{HashMap, VecDeque};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use super::error::ServiceError;
use super::ServiceContext;

const MAX_MANIFEST_CACHE_ENTRIES: usize = 64;
const MAX_NATIVE_STORE_CACHE_ENTRIES: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileFingerprint {
    dev: u64,
    ino: u64,
    len: u64,
    mtime_secs: i64,
    mtime_nanos: i64,
}

impl FileFingerprint {
    fn from_metadata(meta: &std::fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            mtime_secs: meta.mtime(),
            mtime_nanos: meta.mtime_nsec(),
        }
    }
}

struct BoundedCache<K, V> {
    map: HashMap<K, (FileFingerprint, V)>,
    order: VecDeque<K>,
    capacity: usize,
}

impl<K: Eq + std::hash::Hash + Clone, V: Clone> BoundedCache<K, V> {
    fn new(capacity: usize) -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            capacity,
        }
    }

    fn get_if_fresh(&self, key: &K, fp: FileFingerprint) -> Option<V> {
        self.map.get(key).and_then(|(cached_fp, val)| {
            if *cached_fp == fp {
                Some(val.clone())
            } else {
                None
            }
        })
    }

    fn insert(&mut self, key: K, fp: FileFingerprint, val: V) {
        if !self.map.contains_key(&key) {
            while self.order.len() >= self.capacity {
                if let Some(evicted) = self.order.pop_front() {
                    self.map.remove(&evicted);
                }
            }
            self.order.push_back(key.clone());
        }
        self.map.insert(key, (fp, val));
    }

    fn remove(&mut self, key: &K) {
        if self.map.remove(key).is_some() {
            self.order.retain(|k| k != key);
        }
    }
}

type ArtifactManifestCache =
    Mutex<BoundedCache<(PathBuf, String), Arc<crate::exec::artifact_manifest::ArtifactManifest>>>;

static MANIFEST_CACHE: OnceLock<ArtifactManifestCache> = OnceLock::new();

#[derive(Clone)]
struct CachedNativeStore {
    store: Arc<crate::exec::native_artifact_store::NativeLeafStore>,
    index_by_path: Option<Arc<HashMap<String, usize>>>,
}

type NativeLeafCacheKey = (PathBuf, String, String);
type NativeLeafCache = Mutex<BoundedCache<NativeLeafCacheKey, CachedNativeStore>>;

static NATIVE_STORE_CACHE: OnceLock<NativeLeafCache> = OnceLock::new();

#[cfg(test)]
static TEST_MANIFEST_PARSE_COUNT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
static TEST_NATIVE_STORE_PARSE_COUNT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

fn manifest_cache() -> &'static ArtifactManifestCache {
    MANIFEST_CACHE.get_or_init(|| Mutex::new(BoundedCache::new(MAX_MANIFEST_CACHE_ENTRIES)))
}

fn native_store_cache() -> &'static NativeLeafCache {
    NATIVE_STORE_CACHE.get_or_init(|| Mutex::new(BoundedCache::new(MAX_NATIVE_STORE_CACHE_ENTRIES)))
}

fn artifact_manifest_path(log_dir: &Path, job_id: &str) -> PathBuf {
    log_dir.join(format!("{job_id}.artifacts.json"))
}

fn native_store_path(log_dir: &Path, job_id: &str, execution_id: &str) -> PathBuf {
    log_dir.join(format!("{job_id}.{execution_id}.native-artifacts.json"))
}

/// 产物下载的 service 返回：已打开的文件流 + adapter 组装响应需要的元数据。
pub struct Artifact {
    pub file: tokio::fs::File,
    pub path: PathBuf,
    pub name: String,
    pub size: u64,
    pub project_id: String,
    pub sha256: Option<String>,
}

pub struct JobDataService {
    pub ctx: Arc<ServiceContext>,
}

impl JobDataService {
    /// 产物下载：load 清单 → 鉴权 → 定位 item → 打开文件。Range 语义（RFC 7233）和响应头
    /// 组装是 HTTP 适配职责，不在这里。
    pub async fn open_artifact(&self, job_id: &str, secret: Option<&str>, index: usize) -> Result<Artifact, ServiceError> {
        let manifest = self.load_manifest(job_id).await?;

        // 先鉴权，再谈 index 合不合法——不能让"index 越界"的报错差异反推出产物数量。
        if secret != Some(manifest.job_secret.as_str()) {
            return Err(ServiceError::new(axum::http::StatusCode::UNAUTHORIZED, "BAD_JOB_SECRET", "jobSecret 不匹配"));
        }

        Self::open_artifact_from_manifest(&manifest, index).await
    }

    /// 已鉴权的产物下载（Iroh 数据面用）：调用方已通过 capability 验证 job 身份（dispatch 层
    /// 无条件先 `check_job_id`），这里**跳过 job secret 校验**——capability 的 jobId 匹配已经
    /// 代替了 secret 的身份证明。⚠️ 前提必须由调用方保证，任何「未验 capability 就调本方法」
    /// 的路径都是绕过，T22 审查时重点核对。
    pub async fn open_artifact_authorized(&self, job_id: &str, index: usize) -> Result<Artifact, ServiceError> {
        let manifest = self.load_manifest(job_id).await?;
        Self::open_artifact_from_manifest(&manifest, index).await
    }

    async fn load_manifest(
        &self,
        job_id: &str,
    ) -> Result<Arc<crate::exec::artifact_manifest::ArtifactManifest>, ServiceError> {
        let key = (self.ctx.log_dir.clone(), job_id.to_string());
        let path = artifact_manifest_path(&self.ctx.log_dir, job_id);
        let fp = match tokio::fs::metadata(&path).await {
            Ok(meta) => FileFingerprint::from_metadata(&meta),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if let Ok(mut guard) = manifest_cache().lock() {
                    guard.remove(&key);
                }
                return Err(ServiceError::new(
                    axum::http::StatusCode::NOT_FOUND,
                    "ARTIFACT_GONE",
                    "该 job 没有可下载的产物清单（构建未成功过，或 workspace 已被回收）",
                ));
            }
            Err(err) => {
                return Err(ServiceError::io(
                    anyhow::Error::new(err).context(format!("读取产物清单元数据失败: job_id={job_id}")),
                ));
            }
        };

        if let Ok(guard) = manifest_cache().lock()
            && let Some(cached) = guard.get_if_fresh(&key, fp)
        {
            return Ok(cached);
        }

        #[cfg(test)]
        TEST_MANIFEST_PARSE_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        let manifest = crate::exec::artifact_manifest::load(&self.ctx.log_dir, job_id)
            .await
            .map_err(ServiceError::io)?
            .ok_or_else(|| {
                ServiceError::new(
                    axum::http::StatusCode::NOT_FOUND,
                    "ARTIFACT_GONE",
                    "该 job 没有可下载的产物清单（构建未成功过，或 workspace 已被回收）",
                )
            })?;
        let arc = Arc::new(manifest);
        if let Ok(mut guard) = manifest_cache().lock() {
            // 若读取后文件再无变化则缓存之；即便读过程中发生覆写，下次 stat 的 fp 也会立即使其失效。
            guard.insert(key, fp, Arc::clone(&arc));
        }
        Ok(arc)
    }

    /// 定位 item + 打开文件（open_artifact 与 open_artifact_authorized 共享，鉴权已由调用方完成）。
    async fn open_artifact_from_manifest(manifest: &crate::exec::artifact_manifest::ArtifactManifest, index: usize) -> Result<Artifact, ServiceError> {
        let item = manifest.artifacts.get(index).ok_or_else(|| {
            ServiceError::new(axum::http::StatusCode::NOT_FOUND, "ARTIFACT_GONE", format!("产物 index={index} 不存在（这次构建共有 {} 个产物）", manifest.artifacts.len()))
        })?;

        let path = std::path::PathBuf::from(&manifest.workspace).join(&item.relative_path);
        let file = match tokio::fs::File::open(&path).await {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(ServiceError::new(axum::http::StatusCode::NOT_FOUND, "ARTIFACT_GONE", "产物文件已不在磁盘上（workspace 可能已被回收或改动）"));
            }
            Err(err) => return Err(ServiceError::io(anyhow::Error::new(err).context("打开产物文件失败"))),
        };

        Ok(Artifact {
            file,
            path,
            name: item.name.clone(),
            size: item.size,
            project_id: manifest.project_id.clone(),
            sha256: item.sha256.clone(),
        })
    }

    /// 统一产物编码协商入口（HTTP 与 Iroh 共用）：把已鉴权打开的 `Artifact` 交给
    /// `ArtifactCodec::prepare_artifact` 执行 `zstd-patch` / `zstd` / `identity` 决策。
    pub async fn prepare_encoded_artifact(
        &self,
        artifact: Artifact,
        req: &crate::exec::artifact_codec::ArtifactEncodingRequest,
    ) -> Result<crate::exec::artifact_codec::EncodedArtifact, ServiceError> {
        let source = crate::exec::artifact_codec::ArtifactSource {
            file: artifact.file,
            path: artifact.path,
            name: artifact.name,
            size: artifact.size,
            project_id: artifact.project_id,
            sha256: artifact.sha256,
        };
        self.ctx
            .artifact_codec
            .prepare_artifact(source, req)
            .await
            .map_err(ServiceError::io)
    }

    /// 同步文件快照：load → 鉴权 → 返回落盘形态（wire 转换在 `api/jobs.rs`）。
    pub async fn sync_files(&self, job_id: &str, secret: Option<&str>) -> Result<crate::exec::sync_snapshot::JobSyncSnapshot, ServiceError> {
        let snapshot = crate::exec::sync_snapshot::load(&self.ctx.log_dir, job_id).await.map_err(ServiceError::io)?.ok_or_else(|| {
            ServiceError::new(axum::http::StatusCode::NOT_FOUND, "SYNC_FILES_GONE", "该 job 没有同步文件快照（还没有走到 reserve 那一步，或 workspace 已被回收）")
        })?;

        if secret != Some(snapshot.job_secret.as_str()) {
            return Err(ServiceError::new(axum::http::StatusCode::UNAUTHORIZED, "BAD_JOB_SECRET", "jobSecret 不匹配"));
        }

        Ok(snapshot)
    }

    /// Native 目录产物的**单个叶子**下载：load 清单 → 鉴权 → execution 比对 → 查表 → 校验
    /// 磁盘现状 → 打开文件。Range 语义与响应头组装是 HTTP 适配职责，不在这里。
    ///
    /// 【顺序即安全属性，三处都不能换】
    /// 1. 先鉴权再谈"这个路径在不在清单里"——否则一个不带 secret 的人能靠 401/404 的差异把
    ///    某次构建的产物文件名列表枚举出来（`api/jobs.rs` 的产物下载为同样的理由把鉴权提到
    ///    index 校验之前）。
    /// 2. `path` 只当**查表键**用，绝不是"拼进文件系统路径再 open"：open 的是清单里 runner 自己
    ///    写下的绝对路径。所以 `../../etc/passwd` 这种输入没有任何可执行形态——它只会查不到。
    ///    在此之上还做一次前缀复验，防的是清单文件本身被改写（磁盘上的绝对路径必须仍落在
    ///    `<stagingRoot>/<jobId>/<executionId>/` 下，与收集阶段同一个不变量）。
    /// 3. executionId 必须与清单声明的一致：同一 job 重试会有多条 execution 清单，串了就等于
    ///    把"上一次的产物"当本次的交付（§8.1 的敌意用例之一）。
    pub async fn open_native_leaf(&self, job_id: &str, execution_id: &str, secret: Option<&str>, relative_path: &str) -> Result<NativeArtifactContent, ServiceError> {
        // id 形态在这里先挡一道：它会被拼成清单文件名。用 store 里同一个判据，不另写一份正则
        // （两处不一致时，一处放行一处拒绝就是"同一个动作两种形态"那个老毛病）。
        if !crate::exec::native_artifact_store::is_safe_id(job_id, "job_") || !crate::exec::native_artifact_store::is_safe_id(execution_id, "exe_") {
            return Err(ServiceError::new(
                axum::http::StatusCode::NOT_FOUND,
                "ARTIFACT_GONE",
                "jobId/executionId 不是合法 id 形态（协议是 `job_[A-Za-z0-9_-]+` / `exe_[A-Za-z0-9_-]+`），因此没有对应清单",
            ));
        }

        let cached_store = self.load_native_store_cached(job_id, execution_id).await?;
        let store = &cached_store.store;

        if secret != Some(store.job_secret.as_str()) {
            return Err(ServiceError::new(axum::http::StatusCode::UNAUTHORIZED, "BAD_JOB_SECRET", "jobSecret 不匹配"));
        }

        if store.execution_id != execution_id {
            // 正常情况下不可能命中（文件名就带 executionId）；仍显式判一次，不靠"文件名恰好
            // 这么拼"这个隐含前提当校验。
            return Err(ServiceError::new(
                axum::http::StatusCode::NOT_FOUND,
                "ARTIFACT_GONE",
                format!("这份清单绑定的是 executionId={}，请求的是 {execution_id}", store.execution_id),
            )
            .with("boundExecutionId", store.execution_id.clone()));
        }

        let entry = match &cached_store.index_by_path {
            Some(index) => index.get(relative_path).and_then(|&idx| store.entries.get(idx)),
            None => store.lookup(relative_path),
        }
        .ok_or_else(|| {
            ServiceError::new(
                axum::http::StatusCode::NOT_FOUND,
                "ARTIFACT_GONE",
                format!("这份产物清单里没有 `{relative_path}`（清单共 {} 条；路径要按 manifest 的 relativePath 原样给，含大小写与斜杠）", store.entries.len()),
            )
        })?;

        if entry.kind != crate::exec::native_artifact_store::EntryKind::File {
            // 目录/符号链接没有可流式的字节。给一个专属码而不是 404：调用方手里有 manifest，
            // 它本来就该按 type 分流；把它报成"产物不存在"会让人去查一条根本不存在的路径。
            return Err(ServiceError::new(
                axum::http::StatusCode::BAD_REQUEST,
                "ARTIFACT_NOT_A_FILE",
                format!("`{relative_path}` 是 {:?}，没有可下载的字节内容（目录产物请逐叶子拉取，symlink 从 manifest 的 symlinkTarget 重建）", entry.kind),
            ));
        }

        let declared_size = entry.size.unwrap_or_default();
        // 🔴 这里就是"download 直接读 execution staging"的那一端：job 已经进了终态，产物仍然
        // 从这个目录读。⇒ 任何"job 收口时清掉 staging"的改动都会让这里变成 404/空目录，
        // 而且不会报错到能看见的地方（见 `native/loop_.rs` 里 `staging_scope` 创建处的同一条说明；
        // 安全回收依赖独立的 durable attempt ledger + manager 驱动的 reclaim，task #11）。
        let scope = std::path::Path::new(&store.staging_scope);
        let absolute = std::path::PathBuf::from(&entry.path);
        // 清单里的绝对路径必须仍在本次 execution 的 scope 下（收集阶段同一条不变量）。
        absolute.strip_prefix(scope).map_err(|_| {
            ServiceError::new(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "HASH_MISMATCH",
                format!("清单里记的产物路径已不在 execution staging scope 内：{}", entry.path),
            )
        })?;

        // 🔴 **不在这个路径上重算 sha256**。`docs/verification/14` 那 262 倍加速的根因就是
        // `respond_artifact` 对每个 Range 请求整读 218MB 产物去算 hash，而一次差量要发 92 次
        // 请求。内容一致性由调用方用 manifest 里的 treeSha256 自己验（它有清单）。
        // 这里只做两件常数代价的事：用 symlink_metadata 确认"磁盘上的仍是普通文件"（清单说是
        // file，现在却是 symlink/dir ⇒ 有人改过这棵树），以及尺寸一致。
        let meta = match tokio::fs::symlink_metadata(&absolute).await {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(ServiceError::new(axum::http::StatusCode::NOT_FOUND, "ARTIFACT_GONE", "产物文件已不在磁盘上（workspace 可能已被回收或被改动）"));
            }
            Err(err) => return Err(ServiceError::io(anyhow::Error::new(err).context("读产物元数据失败"))),
        };
        let diverged = |why: String| {
            ServiceError::new(
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                "HASH_MISMATCH",
                format!("磁盘上的产物与清单声明不一致：{why}（`{relative_path}`）"),
            )
            .with("relativePath", relative_path.to_string())
        };
        if !meta.file_type().is_file() {
            return Err(diverged("类型不再是普通文件".to_string()));
        }
        if meta.len() != declared_size {
            return Err(diverged(format!("清单声明 {declared_size} 字节，实际 {}", meta.len())));
        }

        // O_NOFOLLOW：上面用 symlink_metadata 判过类型，但"判完再 open"之间有一个 TOCTOU 窗口，
        // 而 open 默认会跟随 symlink —— 加了这个 flag，窗口里被换成链接时 open 直接失败
        // （ELOOP），不会顺着链接把 scope 外的文件当产物发出去。⚠️ 它挡不住"同一个 inode 被
        // 就地改写内容"（那需要 runner 本机写权限，已是机器沦陷，不是协议问题）。
        let file = tokio::fs::File::from_std(
            {
                use std::os::unix::fs::OpenOptionsExt;
                std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&absolute)
            }
            .map_err(|err| {
                    if err.kind() == std::io::ErrorKind::NotFound {
                        ServiceError::new(axum::http::StatusCode::NOT_FOUND, "ARTIFACT_GONE", "产物文件已不在磁盘上（读取瞬间）")
                    } else {
                        ServiceError::io(anyhow::Error::new(err).context(format!("打开产物文件失败: {}", absolute.display())))
                    }
                })?,
        );

        let name = absolute
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| relative_path.rsplit('/').next().unwrap_or(relative_path).to_string());
        Ok(NativeArtifactContent { file, name, size: declared_size, sha256: entry.tree_sha256.clone() })
    }
}

/// native 叶子下载的 service 返回：已打开的文件流 + adapter 组装响应需要的元数据。
///
/// **不带 relativePath**：它就是调用方自己发过来的那个查询参数，回显一遍只会多一处"以后会不会
/// 被当成服务端确认过的值"（`api/jobs.rs` 的 `get_sync_files` 因同样的理由刻意不回显
/// `job_secret`）。
///
/// `sha256` 是**清单声明值**，随响应头 `X-Forge-Artifact-Sha256` 发给调用方做端到端比对用
/// （不是服务端算完再验——服务端一次都不算，见 `open_native_leaf` 里那条 `docs/verification/14`
/// 的教训）。它来自同一份清单，所以"响应头与 manifest 不一致"这种事不会发生。
pub struct NativeArtifactContent {
    pub file: tokio::fs::File,
    pub name: String,
    pub size: u64,
    pub sha256: Option<String>,
}

impl JobDataService {
    async fn load_native_store_cached(
        &self,
        job_id: &str,
        execution_id: &str,
    ) -> Result<CachedNativeStore, ServiceError> {
        let key = (
            self.ctx.log_dir.clone(),
            job_id.to_string(),
            execution_id.to_string(),
        );
        let path = native_store_path(&self.ctx.log_dir, job_id, execution_id);
        let fp = match tokio::fs::metadata(&path).await {
            Ok(meta) => FileFingerprint::from_metadata(&meta),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if let Ok(mut guard) = native_store_cache().lock() {
                    guard.remove(&key);
                }
                return Err(ServiceError::new(
                    axum::http::StatusCode::NOT_FOUND,
                    "ARTIFACT_GONE",
                    "该 job 的这个 execution 没有可下载的产物清单（构建未成功、executionId 是旧的，或产物已被回收）",
                ));
            }
            Err(err) => {
                return Err(ServiceError::io(
                    anyhow::Error::new(err).context("读取 native 产物清单元数据失败"),
                ));
            }
        };

        if let Ok(guard) = native_store_cache().lock()
            && let Some(cached) = guard.get_if_fresh(&key, fp)
        {
            return Ok(cached);
        }

        #[cfg(test)]
        TEST_NATIVE_STORE_PARSE_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        let store = crate::exec::native_artifact_store::load(&self.ctx.log_dir, job_id, execution_id)
            .await
            .map_err(ServiceError::io)?
            .ok_or_else(|| {
                ServiceError::new(
                    axum::http::StatusCode::NOT_FOUND,
                    "ARTIFACT_GONE",
                    "该 job 的这个 execution 没有可下载的产物清单（构建未成功、executionId 是旧的，或产物已被回收）",
                )
            })?;

        let index_by_path = if store.entries.len() > 32 {
            let map: HashMap<String, usize> = store
                .entries
                .iter()
                .enumerate()
                .map(|(i, e)| (e.relative_path.clone(), i))
                .collect();
            Some(Arc::new(map))
        } else {
            None
        };
        let cached = CachedNativeStore {
            store: Arc::new(store),
            index_by_path,
        };
        if let Ok(mut guard) = native_store_cache().lock() {
            guard.insert(key, fp, cached.clone());
        }
        Ok(cached)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::artifact_manifest::{ArtifactManifest, ArtifactManifestItem, persist};
    use crate::exec::native_artifact_store::{EntryKind, NativeLeafStore, StoredEntry, persist as persist_native};
    use crate::ownership::WorkspaceOwner;
    use std::sync::atomic::Ordering;

    fn temp_test_dir(name: &str) -> PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "forge-runner-test-svc-jobs-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_service(log_dir: &Path) -> JobDataService {
        let ws_root = log_dir.join("ws");
        let repos_root = log_dir.join("repos");
        std::fs::create_dir_all(&ws_root).unwrap();
        std::fs::create_dir_all(&repos_root).unwrap();
        JobDataService {
            ctx: Arc::new(ServiceContext {
                runner_id: "run_test_jobs".into(),
                workspace_store: Arc::new(crate::sync::WorkspaceStore::new(ws_root.clone())),
                git_repos: Arc::new(crate::gitbase::GitRepoStore::new(repos_root)),
                mgr: Arc::new(crate::mgr::ManagerClient::new("http://127.0.0.1:0")),
                runner_token: Arc::new("tok_test".into()),
                log_dir: log_dir.to_path_buf(),
                log_broadcast: Arc::new(crate::exec::logs::LogBroadcastRegistry::new()),
                limits: super::super::ServiceLimits {
                    max_sync_bytes: 1024 * 1024,
                    max_entries: 10_000,
                    max_expanded_bytes: 10 * 1024 * 1024,
                },
                owner: WorkspaceOwner::default(),
                artifact_codec: Arc::new(crate::exec::artifact_codec::ArtifactCodec::with_defaults(&ws_root)),
            }),
        }
    }

    #[tokio::test]
    async fn manifest_cache_reuses_parsed_manifest_and_invalidates_on_overwrite_or_delete() {
        let dir = temp_test_dir("manifest-cache");
        let log_dir = dir.join("logs");
        let ws_dir = dir.join("workspace");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let apk_a = ws_dir.join("a.apk");
        let apk_b = ws_dir.join("b.apk");
        std::fs::write(&apk_a, b"apk-v1-bytes").unwrap();
        std::fs::write(&apk_b, b"apk-v2-bytes-longer").unwrap();

        let job_id = format!("job_cache_{}", std::process::id());
        let manifest_v1 = ArtifactManifest {
            job_secret: "js_1".into(),
            project_id: "prj_cache".into(),
            workspace: ws_dir.to_string_lossy().into_owned(),
            artifacts: vec![ArtifactManifestItem {
                name: "a.apk".into(),
                relative_path: "a.apk".into(),
                size: 12,
                sha256: None,
            }],
        };
        persist(&log_dir, &job_id, &manifest_v1).await.unwrap();

        let svc = make_service(&log_dir);
        let before = TEST_MANIFEST_PARSE_COUNT.load(Ordering::Relaxed);
        for _ in 0..8 {
            let art = svc.open_artifact_authorized(&job_id, 0).await.unwrap();
            assert_eq!(art.name, "a.apk");
        }
        let after_8 = TEST_MANIFEST_PARSE_COUNT.load(Ordering::Relaxed);
        assert_eq!(
            after_8 - before,
            1,
            "同一 manifest 指纹连续 8 次打开只应解析 1 次（剩余 7 次命中内存缓存）"
        );

        // 即使覆盖写出同一长度、同一秒 mtime 的新清单（tmp+rename 会替换 inode），指纹也必须立刻感知失效。
        let manifest_v2 = ArtifactManifest {
            job_secret: "js_1".into(),
            project_id: "prj_cache".into(),
            workspace: ws_dir.to_string_lossy().into_owned(),
            artifacts: vec![ArtifactManifestItem {
                name: "b.apk".into(),
                relative_path: "b.apk".into(),
                size: 19,
                sha256: None,
            }],
        };
        persist(&log_dir, &job_id, &manifest_v2).await.unwrap();

        let art2 = svc.open_artifact_authorized(&job_id, 0).await.unwrap();
        assert_eq!(art2.name, "b.apk", "manifest 覆写后缓存必须立即失效并读到新产物");
        assert_eq!(
            TEST_MANIFEST_PARSE_COUNT.load(Ordering::Relaxed) - after_8,
            1,
            "覆写失效后应正好重解析 1 次"
        );

        // 校验鉴权先于 index 检查在缓存命中路径上依然成立。
        let bad_secret = svc
            .open_artifact(&job_id, Some("wrong"), 999)
            .await
            .err()
            .expect("错误 secret 必须被拒绝");
        assert_eq!(bad_secret.code(), "BAD_JOB_SECRET");

        // 删除清单后缓存不得残留旧条目，必须返回 ARTIFACT_GONE。
        std::fs::remove_file(artifact_manifest_path(&log_dir, &job_id)).unwrap();
        let gone = svc
            .open_artifact_authorized(&job_id, 0)
            .await
            .err()
            .expect("删除 manifest 后必须返回 ARTIFACT_GONE");
        assert_eq!(gone.code(), "ARTIFACT_GONE");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn native_leaf_cache_hits_on_repeated_lookups_and_invalidates_on_overwrite() {
        let dir = temp_test_dir("native-cache");
        let log_dir = dir.join("logs");
        let staging = dir.join("staging");
        let job_id = format!("job_nat_{}", std::process::id());
        let exe_id = "exe_nat_01";
        let scope = staging.join(&job_id).join(exe_id);
        std::fs::create_dir_all(&scope).unwrap();
        let leaf = scope.join("App.app/Info.plist");
        std::fs::create_dir_all(leaf.parent().unwrap()).unwrap();
        std::fs::write(&leaf, b"plist-v1").unwrap();

        let store_v1 = NativeLeafStore {
            job_secret: "js_nat".into(),
            job_id: job_id.clone(),
            execution_id: exe_id.into(),
            staging_scope: scope.to_string_lossy().into_owned(),
            entries: vec![StoredEntry {
                relative_path: "App.app/Info.plist".into(),
                kind: EntryKind::File,
                path: leaf.to_string_lossy().into_owned(),
                size: Some(8),
                tree_sha256: Some("abc".into()),
            }],
        };
        persist_native(&log_dir, &store_v1).await.unwrap();

        let svc = make_service(&log_dir);
        let before = TEST_NATIVE_STORE_PARSE_COUNT.load(Ordering::Relaxed);
        for _ in 0..5 {
            let content = svc
                .open_native_leaf(&job_id, exe_id, Some("js_nat"), "App.app/Info.plist")
                .await
                .unwrap();
            assert_eq!(content.size, 8);
        }
        assert_eq!(
            TEST_NATIVE_STORE_PARSE_COUNT.load(Ordering::Relaxed) - before,
            1,
            "连续 5 次同 execution 叶子读取只应解析 1 次"
        );

        std::fs::write(&leaf, b"plist-v2-updated").unwrap();
        let mut store_v2 = store_v1;
        store_v2.entries[0].size = Some(16);
        persist_native(&log_dir, &store_v2).await.unwrap();
        let updated = svc
            .open_native_leaf(&job_id, exe_id, Some("js_nat"), "App.app/Info.plist")
            .await
            .unwrap();
        assert_eq!(updated.size, 16);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
