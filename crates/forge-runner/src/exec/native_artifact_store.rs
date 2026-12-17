//! Native 产物叶子清单的落盘真相源：`GET /v1/jobs/:id/executions/:executionId/artifact-leaf`
//! 要能在 native job 早已终态、`ActiveJobs` 里早已找不到它之后，凭 `jobId + executionId +
//! relativePath` 找到"这个叶子在 runner 磁盘的哪、`X-Forge-Job-Secret` 应该等于什么"。
//!
//! 【为什么必须有这份落盘清单，而不能现场扫目录】两个理由，缺一不可：
//! 1. **鉴权信息不在这儿**。`job_secret` 只随 `NativeJobSpecV1` 下发一次，runner 自己不保留
//!    任何"凭 job_id 反查 secret"的地方。产物下载端点服务的正是"CLI 事后回来拉"这个场景，
//!    所以必须有一份以 job 为键的落盘记录（与 `exec::artifact_manifest` 为 docker 路补的是
//!    同一个缺口，那个模块的文件头有完整说明）。
//! 2. **越界防护需要一个可信的查找表**。端点**从不按 client 给的路径去 open 文件**——
//!    client 给的 `relativePath` 只是一个**查表键**，命中后打开的是这份清单里 runner 自己
//!    写下的绝对路径。这样"`../../etc/passwd`"这类输入天然没有可执行形态：它要么不在表里
//!    （404），要么在表里而表里本来就只可能记着 scope 内的路径（收集时已 fail-closed）。
//!    清单同时是"这次 execution 到底有哪些叶子"的唯一权威，缺了它就无从区分
//!    "你问的东西不是产物"和"产物被回收了"。
//!
//! 【为什么 key 里带 executionId】同一个 job 重试会有多个 execution，staging 目录本身就按
//! `<stagingRoot>/<jobId>/<executionId>/` 分。若清单只按 jobId 存（docker 那份就是这样），
//! 上一条 execution 的清单会盖不住、也可能被下一次盖掉——client 拿到的就是"manifest 说 A、
//! 下载给 B"，正是 §8.1 要防的"复用上一次产物"。因此**文件名与内容都带 executionId**，
//! 请求里的 executionId 与清单不一致时直接拒绝。
//!
//! 【存哪些字段，为什么】`file` 条目额外存一份 manifest 的 `treeSha256`，**不是**给服务端自己
//! 校验用（服务端一次都不重算 hash，见 `services::jobs::open_native_leaf` 里引的
//! `docs/verification/14` 教训），而是随响应头 `X-Forge-Artifact-Sha256` 原样发给调用方，让
//! 拉取方能把自己算出来的 hash 与**清单声明值**并排比对。它有读者，所以存。
//! 不存 `factsHash`/`sourceDigest`/`mode`：下载端点用不到，多存一个没有读者的字段只会多一处
//! "以后会不会被误当成可信来源"。
//!
//! 【清理】与 docker 那份同样**目前没有**：产物生命周期跟 workspace，而 workspace 回收
//! （`workspaces/report`）还没实现（`api/mod.rs` 文件头已点名）。等那批落地，"回收 workspace 时
//! 一并删这份清单"要跟着补，这里如实留白。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::fs;

/// 清单里一条产物条目（与 `exec::native_artifact` 收集到的 manifest entry 一一对应）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StoredEntry {
    /// 相对 `<stagingRoot>/<jobId>/<executionId>/` 的路径，`/` 分隔。**下载端点的查表键**。
    pub relative_path: String,
    /// runner 本机绝对路径——协议 manifest 里的 `path`，安全绑定的载体。端点只 open 这个值。
    pub path: String,
    pub kind: EntryKind,
    /// file 的字节数；dir/symlink 为 None。端点用它做"文件是否与清单同尺寸"的廉价完整性检查。
    pub size: Option<u64>,
    /// manifest 里这条目的 `treeSha256`（file 即内容 hash）。服务端不重算，只随响应头回带给
    /// 拉取方与它自己算出的值并排比对（见文件头"存哪些字段"）。
    pub tree_sha256: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
}

/// 以 job 为键的落盘记录（transport-neutral，HTTP 与 Iroh 数据面将来共用同一份）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NativeLeafStore {
    pub job_secret: String,
    pub job_id: String,
    pub execution_id: String,
    /// `<stagingRoot>/<jobId>/<executionId>` 的绝对路径，open 之后再做一次前缀复验（纵深防御）。
    pub staging_scope: String,
    /// 顺序 = manifest 里的顺序（后序展开）。查找按 `relative_path` 精确匹配，不依赖顺序。
    pub entries: Vec<StoredEntry>,
}

impl NativeLeafStore {
    /// 由收集阶段的 manifest entry（`serde_json::Value`，字段名与协议一致）构造清单。
    ///
    /// 🔴 这里**不重新解释、不补默认值**：缺 `relativePath`/`path`/`type` 或 type 不是三选一，
    /// 一律报错。这份清单是下载端点的唯一可信查找表，"缺字段就当它没有"会让端点拿着一个
    /// 不完整的表去回答"这次 execution 有哪些产物"。
    pub fn from_entries(job_secret: &str, job_id: &str, execution_id: &str, staging_scope: &Path, entries: &[serde_json::Value]) -> Result<Self> {
        let mut stored = Vec::with_capacity(entries.len());
        let mut seen = std::collections::HashSet::new();
        for entry in entries {
            let relative_path = entry["relativePath"].as_str().with_context(|| format!("manifest entry 缺 relativePath：{entry}"))?.to_string();
            // 查表键必须唯一：两条同键条目意味着 `lookup()` 返回哪一条没有定义，而
            // "manifest 声明的 hash" 与 "端点实际发出的字节" 就会来自不同条目——那是一次静默的
            // 产物替换。收集阶段的结构上不可能重复（一个目录里不会有同名两项），所以这里判的是
            // "上游被改坏 / 清单被重放过" 这一类，与 manager 侧 `assertManifestBindsToExecution`
            // 的重复判据是**同一条不变量的两道闸**（两道各漏一类：这道也挡本地写坏的清单）。
            if !seen.insert(relative_path.clone()) {
                bail!("产物 relativePath 重复，清单无法作为查表使用：{relative_path}");
            }
            let path = entry["path"].as_str().with_context(|| format!("manifest entry 缺 path：{entry}"))?.to_string();
            let kind = match entry["type"].as_str() {
                Some("file") => EntryKind::File,
                Some("dir") => EntryKind::Dir,
                Some("symlink") => EntryKind::Symlink,
                other => bail!("manifest entry type 不是 file/dir/symlink：{other:?}（entry={entry}）"),
            };
            let size = match kind {
                EntryKind::File => Some(entry["sizeBytes"].as_u64().with_context(|| format!("file entry 缺 sizeBytes：{entry}"))?),
                _ => None,
            };
            // file 必须带 treeSha256（它就是内容 hash）；缺了就没有可比对的身份，宁可失败。
            let tree_sha256 = match kind {
                EntryKind::File => Some(entry["treeSha256"].as_str().with_context(|| format!("file entry 缺 treeSha256：{entry}"))?.to_string()),
                _ => None,
            };
            stored.push(StoredEntry { relative_path, path, kind, size, tree_sha256 });
        }
        if stored.is_empty() {
            bail!("native 产物清单为空，拒绝落盘（空清单没有可下载的叶子，只会让端点恒 404）");
        }
        Ok(NativeLeafStore {
            job_secret: job_secret.to_string(),
            job_id: job_id.to_string(),
            execution_id: execution_id.to_string(),
            staging_scope: staging_scope.to_string_lossy().into_owned(),
            entries: stored,
        })
    }

    /// 按 relativePath 精确定位一条条目。`Ok(None)` = 这份清单里没有这个叶子。
    pub fn lookup(&self, relative_path: &str) -> Option<&StoredEntry> {
        self.entries.iter().find(|e| e.relative_path == relative_path)
    }
}

/// id 形态判据，**唯一一份**：拼文件名要用，下载端点的前置校验也要用（两处各写一遍的话，
/// 一处放行一处拒绝就是"同一个动作两种形态"那个老毛病）。
///
/// 字符集刻意与协议 `common.ts::idWithPrefix` 同源，只比它多一条长度上限：协议"不锁长度"，
/// 但这里拿它当文件名，给一个明显宽于 nanoid 实际长度的天花板即可。
/// ⚠️ 允许**大写**：真实 id 形如 `job_X6QKb0LMZqKX`，只放行小写会把正常请求全判成非法。
pub fn is_safe_id(s: &str, prefix: &str) -> bool {
    s.len() > prefix.len() + 1 && s.len() <= 128 && s.starts_with(prefix) && s[prefix.len() + 1..].chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn file_name(job_id: &str, execution_id: &str) -> Result<String> {
    // 这两个值会进文件名，而文件名由 client 提供的 URL 段拼成——不校验就等于把
    // "能不能用 `../` 写到 log_dir 外面"交给调用方的正则。
    if !is_safe_id(job_id, "job_") || !is_safe_id(execution_id, "exe_") {
        bail!("jobId/executionId 不符合协议 idWithPrefix 形态，拒绝作为清单文件名：job_id={job_id} execution_id={execution_id}");
    }
    Ok(format!("{job_id}.{execution_id}.native-artifacts.json"))
}

fn path(log_dir: &Path, job_id: &str, execution_id: &str) -> Result<PathBuf> {
    Ok(log_dir.join(file_name(job_id, execution_id)?))
}

/// 原子写（tmp + 同目录 rename），跟 `artifact_manifest::persist` 同一个理由：半截 JSON 比
/// "文件不存在"更难处理（前者会被误判成 500，后者能正确判成 404 ARTIFACT_GONE）。
pub async fn persist(log_dir: &Path, store: &NativeLeafStore) -> Result<()> {
    fs::create_dir_all(log_dir).await.with_context(|| format!("创建日志目录失败: {}", log_dir.display()))?;
    let name = file_name(&store.job_id, &store.execution_id)?;
    let raw = serde_json::to_vec_pretty(store).context("序列化 native 产物清单失败")?;
    let tmp = log_dir.join(format!("{name}.tmp"));
    fs::write(&tmp, &raw).await.with_context(|| format!("写入 native 产物清单临时文件失败: {name}"))?;
    fs::rename(&tmp, log_dir.join(&name)).await.with_context(|| format!("重命名 native 产物清单临时文件失败: {name}"))
}

/// `Ok(None)`：这个 job/execution 没有清单（未成功、job_id 陌生、executionId 拼错、已回收）
/// ——调用方据此判 404。`Err`：文件存在但读/解析失败，是内部错误（磁盘损坏等），调用方应判
/// 500，不能悄悄当成"没有"——那会把一次真故障伪装成"产物本来就没了"，误导排障。
pub async fn load(log_dir: &Path, job_id: &str, execution_id: &str) -> Result<Option<NativeLeafStore>> {
    let path = path(log_dir, job_id, execution_id)?;
    let raw = match fs::read(&path).await {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("读取 native 产物清单失败: {}", path.display())),
    };
    let store: NativeLeafStore = serde_json::from_slice(&raw).with_context(|| format!("native 产物清单反序列化失败: {}", path.display()))?;
    Ok(Some(store))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::env::temp_dir().join(format!("forge-native-leaf-store-{name}-{}-{id}", std::process::id()))
    }

    fn sample_store() -> NativeLeafStore {
        NativeLeafStore {
            job_secret: "js_test".to_string(),
            job_id: "job_t1".to_string(),
            execution_id: "exe_t1".to_string(),
            staging_scope: "/srv/forge/jobs/job_t1/exe_t1".to_string(),
            entries: vec![
                StoredEntry { relative_path: "a.app/binary".to_string(), path: "/srv/forge/jobs/job_t1/exe_t1/a.app/binary".to_string(), kind: EntryKind::File, size: Some(12), tree_sha256: Some("a".repeat(64)) },
                StoredEntry { relative_path: "a.app".to_string(), path: "/srv/forge/jobs/job_t1/exe_t1/a.app".to_string(), kind: EntryKind::Dir, size: None, tree_sha256: None },
            ],
        }
    }

    #[tokio::test]
    async fn persist_then_load_round_trips() {
        let dir = scratch("round-trip");
        let store = sample_store();
        persist(&dir, &store).await.expect("persist 失败");
        let loaded = load(&dir, "job_t1", "exe_t1").await.expect("load 失败").expect("应该读得到");
        assert_eq!(loaded, store);
        // 另一个 executionId 查不到——清单是按 execution 分键的，不能串。
        assert!(load(&dir, "job_t1", "exe_other").await.unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 敌意输入：job_id/execution_id 是从 URL 段直接拿来的，带 `/` 或 `..` 时必须拒绝，
    /// 而不是把清单写到 log_dir 外面去。
    #[tokio::test]
    async fn refuses_unsafe_job_or_execution_id_in_filename() {
        let dir = scratch("unsafe-id");
        // 前缀不对、带 `/`、带 `..`、带反引号——都必须报错而不是被拼进路径。
        for bad in ["../../etc/passwd", "job/../exe", "job_a/../../etc", "job`x", "JOBBIG"] {
            let err = load(&dir, bad, "exe_ok").await.expect_err("非法 id 必须报错，不能当成没找到");
            assert!(err.to_string().contains("不符合协议"), "{err:#}");
        }
        // 反证：真实形态（含大写与小写混合的 nanoid）必须放行，否则这条校验会把正常请求全拒掉。
        assert!(load(&dir, "job_X6QKb0LMZqKX", "exe_Ab0-_9").await.unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 缺字段的 manifest entry 不允许被"宽容地"落盘成一份不完整的查找表。
    #[test]
    fn from_entries_rejects_missing_fields() {
        let entries = vec![serde_json::json!({"path": "/abs/x", "type": "file", "sizeBytes": 3, "treeSha256": "aa"})];
        let err = NativeLeafStore::from_entries("js", "job_a", "exe_a", Path::new("/abs"), &entries).expect_err("缺 relativePath 必须失败");
        assert!(err.to_string().contains("relativePath"), "{err:#}");

        let weird = vec![serde_json::json!({"path": "/abs/x", "relativePath": "x", "type": "fifo", "sizeBytes": 3, "treeSha256": "aa"})];
        assert!(NativeLeafStore::from_entries("js", "job_a", "exe_a", Path::new("/abs"), &weird).is_err());

        // 同一个查表键两条 ⇒ lookup() 返回哪一条没有定义，等价于对同一路径声明两个 hash。
        let dup = vec![
            serde_json::json!({"path": "/abs/x", "relativePath": "x", "type": "file", "sizeBytes": 3, "treeSha256": "a".repeat(64)}),
            serde_json::json!({"path": "/abs/y", "relativePath": "x", "type": "file", "sizeBytes": 9, "treeSha256": "b".repeat(64)}),
        ];
        let err = NativeLeafStore::from_entries("js", "job_a", "exe_a", Path::new("/abs"), &dup).expect_err("relativePath 重复必须失败，不能留一份含义不定的查找表");
        assert!(err.to_string().contains("重复"), "{err:#}");
    }

    #[test]
    fn lookup_is_exact_match_on_relative_path() {
        let store = sample_store();
        assert_eq!(store.lookup("a.app/binary").map(|e| e.kind), Some(EntryKind::File));
        // 目录不是文件、前缀式猜法（只给 "a.app"）也不许命中文件条目。
        assert_eq!(store.lookup("a.app").map(|e| e.kind), Some(EntryKind::Dir));
        assert!(store.lookup("../a.app/binary").is_none());
        assert!(store.lookup("").is_none());
    }
}
