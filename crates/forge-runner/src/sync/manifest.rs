//! `manifest.json`——每个 workspace 的"账本"（docs/runner/01「manifest 的存储：JSON 文件
//! 而非 SQLite」）。**这条选型今天有过一次血淋淋的实证**：本仓库另一条线（manager）今天
//! 真出过 SQLite 在 bind mount 上多连接协调失效的事故（WAL 靠 `-shm` 的 mmap 做跨连接
//! 协调，这套协调在 bind mount 上不可靠），根因分析见当时的事故记录。workspace 元数据
//! 用纯 JSON 文件 + 临时文件 rename，从一开始就不依赖这套协调机制——qa 的测试基建现在
//! 正依赖"宿主机可以直接 `fs.readFileSync` 读 manifest.json"这个前提
//! （`tests/integration/scenarios/fake-client-verify.mjs` 文件头写明了这个安全边界），
//! **换成 SQLite 会同时打破测试基建和那条安全边界，不是纯粹的内部实现细节**。
//!
//! 【on-disk 形态与 wire 协议形态是两回事，不要混】这个模块的 `Manifest`/`Entry` 是磁盘上
//! 的存储格式，字段名照抄 docs/runner/01 给的 Rust struct（`version`、`entries: BTreeMap`、
//! `mtime_ms`，snake_case，`entries` 是按路径为 key 的**对象**不是数组）。`GET .../manifest`
//! 端点返回给 client 的是 `forge_proto::generated::manifest_response::ManifestResponse`
//! （camelCase、`entries` 是**数组**）——两者故意不共用一个类型。自 design/43 起 file 条目
//! 在 wire 上携带**可选** `sha256`（内容身份）；`None`/缺省表示未计算或已失效，不得当作
//! 字节一致。`services/sync.rs` 做显式转换，不是偷懒漏掉了统一。

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::fs;

const STAT_CACHE_FILE: &str = "stat-cache.v1";
const STAT_CACHE_HEADER: &str = "#forge-stat-cache-v1";
const RACY_CACHE_GUARD_NS: i64 = 5_000_000; // 5ms 窗口防护同 tick 覆写假命中

fn sync_stat_cache_enabled() -> bool {
    match std::env::var("FORGE_NO_SYNC_CACHE") {
        Ok(v) => !matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"),
        Err(_) => true,
    }
}

fn now_unix_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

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

struct RunnerStatCache {
    prev_sealed_ns: i64,
    entries: HashMap<String, StatCacheRecord>,
}

#[cfg(unix)]
fn extract_raw_file_stat(meta: &std::fs::Metadata) -> Option<RawFileStat> {
    use std::os::unix::fs::PermissionsExt;
    let ctime_ns = (meta.ctime() as i128)
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.ctime_nsec() as i128)
        .clamp(i64::MIN as i128, i64::MAX as i128) as i64;
    let mtime_ns = (meta.mtime() as i128)
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.mtime_nsec() as i128)
        .clamp(i64::MIN as i128, i64::MAX as i128) as i64;
    Some(RawFileStat {
        dev: meta.dev(),
        ino: meta.ino(),
        ctime_ns,
        mtime_ns,
        size: meta.len(),
        fs_mode: meta.permissions().mode() & 0o777,
    })
}

#[cfg(not(unix))]
fn extract_raw_file_stat(_meta: &std::fs::Metadata) -> Option<RawFileStat> {
    None
}

fn is_cacheable_path(rel: &str) -> bool {
    !rel.contains('\t') && !rel.contains('\n') && !rel.contains('\r')
}

impl RunnerStatCache {
    fn load(path: &Path) -> Self {
        let mut out = Self { prev_sealed_ns: 0, entries: HashMap::new() };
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
        out.prev_sealed_ns = prev_ts;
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
                    StatCacheRecord { dev, ino, ctime_ns, mtime_ns, size, fs_mode, sha256: sha256.to_string() },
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
        if stat.ctime_ns.saturating_add(RACY_CACHE_GUARD_NS) > self.prev_sealed_ns {
            return None;
        }
        Some(rec.sha256.as_str())
    }

    fn store_atomic(
        path: &Path,
        sealed_ns: i64,
        entries: &HashMap<String, StatCacheRecord>,
        owner: Option<&crate::ownership::WorkspaceOwner>,
    ) {
        let mut buf = String::with_capacity(entries.len() * 128 + 64);
        use std::fmt::Write as _;
        let _ = writeln!(buf, "{STAT_CACHE_HEADER}\t{sealed_ns}");
        for (rel, rec) in entries {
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
        if std::fs::write(&tmp, buf.as_bytes()).is_ok()
            && std::fs::rename(&tmp, path).is_ok()
            && let Some(o) = owner
        {
            let _ = o.chown_path(path);
        }
    }
}

struct PendingRunnerFile {
    rel: String,
    full_path: PathBuf,
    mtime_ms: i64,
    size: u64,
    mode: u32,
    raw_stat: Option<RawFileStat>,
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

/// 读文件内容并算 sha256（十六进制小写，无 `sha256:` 前缀，与 changeset meta 同一口径）。
/// 读失败或 IO 出错返回 `None`——调用方必须把 `None` 当 unknown，不能当”空内容”或”相同”。
pub(crate) fn hash_file_sha256(path: &Path) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher).ok()?;
    Some(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Manifest {
    pub version: u64,
    pub entries: BTreeMap<String, Entry>,
}

/// docs/design/26 阶段 2（任务 1，2026-09-07）：本地条目现在有两种形状——普通文件和
/// 符号链接。用 enum 镜像 client 侧 `sync::manifest::LocalEntry` 和协议侧
/// `manifestEntry` 的同一个设计（§67）：编译器强制每个消费点显式处理两个分支。
///
/// 🔴🔴 **2026-09-07 生产事故更正，本节原文的前提检查错了对象**（runner-linux-1/2/3 + 一台
/// 混部机四台 docker runner 升级到含这个改动的版本时，`Manifest::load` 当场报
/// `解析 manifest.json 失败: missing field kind`，另一条线的 canary 部署因此回滚）。
///
/// **原文的推理**："这套 host executor + symlink 保真机制还没有真实部署"，所以判断
/// 可以直接改这个类型、不做灰度迁移。**这个推理本身没有错，但它检查的是错误的对象**：
/// 它问的是"**写这个新格式的代码**有没有上线"（没有），而真正决定风险的是"**manifest.json
/// 这份数据**在磁盘上存在了多久"（从系统上线第一天就在，跟这次改动毫无关系）——
/// **数据比写它的代码活得久**。旧代码（`Entry` 还是摊平结构体的年代）在全部四台
/// docker runner 上写了大量存量 `manifest.json`（没有 `kind` 字段），这次改动把
/// `Entry` 换成内部标签 enum 后，`#[serde(tag = "kind")]` 派生的反序列化要求 `kind`
/// 字段必须存在才能判断走哪个分支——存量数据没有这个字段，一律解析失败。
///
/// **修法（不是回滚这个类型，是让反序列化同时接受两种形状）**：见下方手写的
/// `impl Deserialize for Entry`。`Serialize` 仍然用派生的内部标签形式（新写入的数据
/// 永远带 `kind`，这条没有变），只有 `Deserialize` 换成手写——原因见那段 impl 自己的
/// 文档注释（权衡过 `#[serde(untagged)]`，两条真实缺陷都已实测验证过，不是猜测）。
///
/// **没有变、也不许变的部分**：`Manifest::load` 遇到真正损坏的 manifest 仍然响亮报错，
/// 不静默 fallback 重建——那次事故里正是这一点让错误当场暴露、workspace 没被写坏，
/// 回滚后一次恢复；换成静默重建会得到一次"看起来成功、实际把整个 workspace 重传了"的
/// 假成功，没有人会发现。**不允许为了兼容旧格式而把这条响亮失败弱化**，兼容与"响亮"
/// 是两件不冲突的事——兼容管的是"这个形状认不认识"，响亮管的是"完全无法识别时怎么办"，
/// 下面的实现把两者都覆盖到了（含一条真正损坏数据仍然报错的测试）。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Entry {
    File {
        mtime_ms: i64,
        size: u64,
        /// POSIX 权限位，仅低 9 位（0o777）有意义——docs/runner/01「★ B7-a：必须参与比对」。
        /// `PartialEq` 因此天然覆盖了"内容没变、mode 变了"这类差异，不需要额外的比较逻辑。
        mode: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        sha256: Option<String>,
    },
    /// 符号链接自身存的目标字符串，原样保留——不解析、不 canonicalize、不判断目标是否
    /// 存在。没有 mtime/size/mode/sha256：`PartialEq` 对这个变体只比较 `link_target`，
    /// 这正是"symlink 是否相同"这件事该有的唯一判据。
    Symlink {
        link_target: String,
    },
}

/// 手写 `Deserialize`（`Serialize`仍然是上面派生的内部标签形式）——唯一的理由是要同时
/// 认识两种形状：**存量数据没有 `kind` 字段**（2026-09-07 之前所有版本写的
/// `manifest.json` 都长这样，四台生产 docker runner 上实测撞到过），**以及新数据带
/// `kind: "file"|"symlink"`**。
///
/// 🔴 **为什么不用 `#[serde(untagged)]`（两条都已实测验证，不是猜测）**：
/// 1. **序列化会把 `kind` 一起丢掉**——`#[serde(untagged)]` 只影响反序列化吗？不，它是
///    容器级属性，对 `Serialize` 同样生效：把它加到派生列表上会让**新写入的数据也退回
///    没有 `kind` 的旧形状**，倒退掉这次改动本来要做的事（symlink 需要一个字段才能跟
///    file 区分，untagged 能碰巧工作只是因为两个变体的必填字段集合不重叠——这次侥幸
///    成立不代表这是稳妥的长期形态）。
/// 2. **出错时的诊断质量更差**——实测过一个真正损坏的输入
///    （`{"mtime_ms":"not-a-number","size":35046}`），untagged 给出的是
///    `data did not match any variant of untagged enum Entry`：不说尝试了哪个变体、
///    不说具体哪个字段类型不对。这次事故正是靠一条**精确**的报错（"解析 manifest.json
///    失败: missing field kind" 精确指向 `kind` 字段）在几分钟内定位到根因——处理这次
///    事故的手法不能反过来让下一次事故的诊断变差。
///
/// 做法：先把 JSON 解析成一个所有字段都摊平成 `Option` 的中间结构，再按 `kind` 有没有
/// 出现来分派——`kind` 缺失或显式为 `"file"` 都走 File 分支（前者是存量数据，后者是
/// 新数据），必填字段（`mtime_ms`/`size`/`mode`）缺失时用 `missing_field` 报出具体是
/// 哪一个，不是一句笼统的"data did not match any variant"。
impl<'de> Deserialize<'de> for Entry {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Raw {
            kind: Option<String>,
            mtime_ms: Option<i64>,
            size: Option<u64>,
            mode: Option<u32>,
            #[serde(default)]
            sha256: Option<String>,
            link_target: Option<String>,
        }

        let raw = Raw::deserialize(deserializer)?;
        match raw.kind.as_deref() {
            // `None`：2026-09-07 之前的存量 manifest.json，没有 kind 字段，一律是 file
            // （symlink 支持是这次才加的，不可能有旧数据是 symlink 形状）。
            None | Some("file") => Ok(Entry::File {
                mtime_ms: raw.mtime_ms.ok_or_else(|| serde::de::Error::missing_field("mtime_ms"))?,
                size: raw.size.ok_or_else(|| serde::de::Error::missing_field("size"))?,
                mode: raw.mode.ok_or_else(|| serde::de::Error::missing_field("mode"))?,
                sha256: raw.sha256,
            }),
            Some("symlink") => Ok(Entry::Symlink {
                link_target: raw.link_target.ok_or_else(|| serde::de::Error::missing_field("link_target"))?,
            }),
            Some(other) => Err(serde::de::Error::custom(format!(
                "未知的 Entry.kind: {other:?}（已知取值只有 \"file\"/\"symlink\"，或完全省略 kind 表示 2026-09-07 之前的存量 file 格式）"
            ))),
        }
    }
}

const MANIFEST_FILE: &str = "manifest.json";
const MANIFEST_TMP_FILE: &str = "manifest.json.tmp";

impl Manifest {
    /// 不存在时返回一个空 manifest（version=0）——冷启动/规则重建路径的起点，
    /// 不是把"文件缺失"当错误处理。
    pub async fn load(dir: &Path) -> Result<Self> {
        let path = dir.join(MANIFEST_FILE);
        match fs::read(&path).await {
            Ok(raw) => serde_json::from_slice(&raw).with_context(|| format!("解析 manifest.json 失败: {}", path.display())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err).with_context(|| format!("读取 manifest.json 失败: {}", path.display())),
        }
    }

    /// 原子写：临时文件 + fsync + rename（docs/runner/01 的 `store()`）。**这是整个同步链路
    /// 唯一允许写 manifest.json 的入口**——changeset/full/git-base 的应用逻辑全部调它
    /// （`changeset.rs` 在 `spawn_blocking` 内调同步版 [`Self::store_sync`]，本方法是给
    /// 别处直接 `.await` 用的薄封装），不允许各自 `fs::write` 一份，否则"最后写 manifest"
    /// 这条崩溃安全性质没有统一的执行点。
    ///
    /// `owner`：写完把 manifest.json chown 成目标属主（docs/runner/01「workspace 所有权」）。
    /// 2026-08-28 生产缺陷的现场证据：有 4 个 workspace 是「`src/` 属主还是 1000（复用的老
    /// 目录）、但 `manifest.json` 属主已经翻成 root」——manifest 每次同步都被 root 进程重写。
    /// chown 收在这个唯一写入口里，而不是散在各调用点，正是为了不让"某个调用点忘了"重演。
    pub async fn store(&self, dir: &Path, owner: &crate::ownership::WorkspaceOwner) -> Result<()> {
        let this = self.clone();
        let dir = dir.to_path_buf();
        let owner = *owner;
        tokio::task::spawn_blocking(move || this.store_sync(&dir, &owner)).await.context("store 任务 panic")?
    }

    /// 同步版本——changeset 的应用（staging 写入 + 逐文件 rename + 最后写 manifest）本身是
    /// 一整段同步 IO，放在一个 `spawn_blocking` 里做，manifest 落盘复用同一套原子写逻辑，
    /// 不在异步/同步之间来回切换（那样反而更难保证"这几步是同一个 spawn_blocking 任务"）。
    pub fn store_sync(&self, dir: &Path, owner: &crate::ownership::WorkspaceOwner) -> Result<()> {
        let tmp = dir.join(MANIFEST_TMP_FILE);
        let raw = serde_json::to_vec(self).context("序列化 manifest.json 失败")?;
        std::fs::write(&tmp, &raw).with_context(|| format!("写入 {} 失败", tmp.display()))?;
        std::fs::File::open(&tmp).and_then(|f| f.sync_all()).with_context(|| format!("fsync {} 失败", tmp.display()))?;
        std::fs::rename(&tmp, dir.join(MANIFEST_FILE)).with_context(|| format!("rename {} 失败", tmp.display()))?;
        // rename 落位之后再 chown——中间态（.tmp）从未对外可见，不需要单独处理。
        owner
            .chown_path(&dir.join(MANIFEST_FILE))
            .with_context(|| format!("chown {} 失败（workspace 属主配置与 runner 进程身份不匹配？）", dir.join(MANIFEST_FILE).display()))?;
        Ok(())
    }

    /// 按 exclude 规则 walk `src/` 重建 manifest（docs/runner/02「规则变更语义」：
    /// `syncRulesHash` 变化 ⇒ 该 workspace 的 manifest 必须重建；docs/runner/04「exclude
    /// 规则在 runner 侧的角色」①：manifest 重建时的过滤器）。
    ///
    /// **sha256 在重建时计算**（design/43 §4.2 内容身份）：统一源码对账要求“mtime 不能单独
    /// 授权跳过”，client 必须能用真实内容身份判定相同/不同。旧实现这里故意留 `None`
    /// （docs/runner/01「sha256 惰性」）换取秒级 walk；对账正确性要求它不再是 None——
    /// **诚实代价**：大工程重建会从“只 stat”变成“stat + 全量读内容哈希”，是分钟级开销。
    /// 后续可用 Git blob / 并行哈希优化，但不能用假失效缓存换零读取（design/43 §4.2）。
    /// 仅在该文件内容被实际读取过时写入哈希；读失败则保留 `None`（unknown，不猜相同）。
    ///
    /// 🔴 **symlink 不再被跳过**（2026-09-07，docs/design/26 阶段 2 任务 1）——旧版本这里
    /// `continue` 且只 `warn` 一次，正是 design/18 §九 P2 记录的静默数据丢失路径本身：
    /// client 侧 `sync/full_tar.rs` 也对称跳过，两端 manifest 都不记 symlink ⇒ 比对恒为
    /// "一致"，构建照常报成功，`acme_iOS` 实测 179 个被 git 跟踪的符号链接（9 个是真正
    /// 参与构建的 framework 骨架）就这样悄悄丢失。产物回传方向早就有 typed symlink
    /// （`symlinkTarget` + mode + treeSha256，有测试）——**同一件事两个方向做法不一致，
    /// 已经做对的那一半就是现成的参照实现**（CLAUDE.md §67），这次同步方向补齐同一个能力。
    pub fn rebuild_from_disk(src_dir: &Path, exclude: &globset::GlobSet, version: u64) -> Result<Self> {
        Self::rebuild_from_disk_with_options(src_dir, None, exclude, None, version, None)
    }

    /// 带安全子树剪枝、并发 SHA-256 与单机 Stat-Cache（`ws_dir/stat-cache.v1`）的磁盘实读取证重建。
    /// `ws_dir` 为 `None` 时禁用 Stat-Cache（但仍享有剪枝与并发哈希），不破坏 `manifest.json` 单文件契约。
    pub fn rebuild_from_disk_with_options(
        src_dir: &Path,
        ws_dir: Option<&Path>,
        exclude: &globset::GlobSet,
        dir_prune: Option<&globset::GlobSet>,
        version: u64,
        owner: Option<&crate::ownership::WorkspaceOwner>,
    ) -> Result<Self> {
        let mut entries = BTreeMap::new();
        // 用 metadata 区分 NotFound（正常空清单）与 PermissionDenied 等其它 IO 错误
        // （必须 Err，不能误返回成功空 R）。
        match std::fs::metadata(src_dir) {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self { version, entries }),
            Err(err) => return Err(anyhow::anyhow!("访问 src/ 目录失败: {err}")),
        }

        let cache_path = ws_dir.filter(|_| sync_stat_cache_enabled()).map(|w| w.join(STAT_CACHE_FILE));
        let prev_cache = cache_path.as_deref().map(RunnerStatCache::load);
        let mut next_cache_entries: HashMap<String, StatCacheRecord> = HashMap::new();
        let mut cache_dirty = false;
        let mut seen_regular_keys: usize = 0;
        let mut pending: Vec<PendingRunnerFile> = Vec::new();

        // 与 client manifest、full/changeset 接收入口保持相同的路径 glob 语义：
        // build/ 或 build 不隐式排除子文件；仅对安全的 `/**` 且无 `!` 否定规则剪枝。
        let walker = walkdir::WalkDir::new(src_dir)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| {
                if entry.path() == src_dir || !entry.file_type().is_dir() || entry.file_type().is_symlink() {
                    return true;
                }
                let Ok(rel) = entry.path().strip_prefix(src_dir) else {
                    return true;
                };
                let Some(rel_str) = rel.to_str() else {
                    return true;
                };
                !crate::sync::should_prune_dir(rel_str, dir_prune, exclude)
            });

        for entry in walker {
            let entry = entry.context("walk src/ 失败")?;
            let rel = entry
                .path()
                .strip_prefix(src_dir)
                .context("计算相对路径失败")?
                .to_str()
                .context("路径包含非 UTF-8 字符")?
                .to_string();

            if exclude.is_match(&rel) {
                continue;
            }
            if entry.file_type().is_symlink() {
                let link_target = std::fs::read_link(entry.path())
                    .with_context(|| format!("读取符号链接目标失败: {}", entry.path().display()))?
                    .to_str()
                    .with_context(|| format!("符号链接目标包含非 UTF-8 字符: {}", entry.path().display()))?
                    .to_string();
                entries.insert(rel, Entry::Symlink { link_target });
                continue;
            }
            if !entry.file_type().is_file() {
                continue;
            }
            let meta = entry.metadata().context("读取文件元数据失败")?;
            let mtime_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                meta.permissions().mode() & 0o777
            };
            let size = meta.len();
            let raw_stat = extract_raw_file_stat(&meta);

            if let (Some(cache), Some(rs)) = (&prev_cache, &raw_stat) {
                seen_regular_keys += 1;
                if let Some(hit_sha) = cache.lookup(&rel, rs) {
                    let sha = hit_sha.to_string();
                    next_cache_entries.insert(
                        rel.clone(),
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
                    entries.insert(rel, Entry::File { mtime_ms, size, mode, sha256: Some(sha) });
                    continue;
                }
            }

            cache_dirty = true;
            pending.push(PendingRunnerFile {
                rel,
                full_path: entry.path().to_path_buf(),
                mtime_ms,
                size,
                mode,
                raw_stat,
            });
        }

        if !pending.is_empty() {
            let paths: Vec<PathBuf> = pending.iter().map(|p| p.full_path.clone()).collect();
            let hashes = parallel_hash_files(&paths);
            for (item, sha256) in pending.into_iter().zip(hashes) {
                if let (Some(_), Some(rs), Some(sha)) = (&prev_cache, &item.raw_stat, &sha256) {
                    next_cache_entries.insert(
                        item.rel.clone(),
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
                entries.insert(item.rel, Entry::File { mtime_ms: item.mtime_ms, size: item.size, mode: item.mode, sha256 });
            }
        }

        if let (Some(path), Some(prev)) = (cache_path.as_deref(), prev_cache)
            && (cache_dirty || prev.entries.len() != seen_regular_keys)
        {
            let sealed_ns = now_unix_ns();
            RunnerStatCache::store_atomic(path, sealed_ns, &next_cache_entries, owner);
        }

        Ok(Self { version, entries })
    }

    pub fn load_sync(dir: &Path) -> Result<Self> {
        let path = dir.join(MANIFEST_FILE);
        match std::fs::read(&path) {
            Ok(raw) => serde_json::from_slice(&raw).with_context(|| format!("解析 manifest.json 失败: {}", path.display())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err).with_context(|| format!("读取 manifest.json 失败: {}", path.display())),
        }
    }

    /// 构建可能改写源码（design/43 §4.2 S12：旧 hash 不授权 none 构建 B）。job 结束后
    /// 把全部 file 条目的 sha256 置为 `None`，使旧内容身份失效；下一轮对账按 unknown
    /// 处理，不拿构建前的哈希授权跳过。不在此处重算哈希——那需要假定构建后立刻全量读盘，
    /// 成本更高且下一次 rebuild/changeset 会重新建立可信身份。
    pub fn invalidate_content_hashes(&mut self) -> bool {
        let mut changed = false;
        for entry in self.entries.values_mut() {
            if let Entry::File { sha256, .. } = entry {
                changed |= sha256.take().is_some();
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn entry_equality_treats_mode_change_as_a_difference() {
        // docs/runner/01「★ B7-a」的字面验证：内容/大小/mtime 完全不变，只有 mode 变了，
        // 必须被判定为"不相等"——否则 chmod +x 这类改动会在 manifest 比对时被漏掉。
        let a = Entry::File { mtime_ms: 1000, size: 10, mode: 0o644, sha256: None };
        let b = Entry::File { mtime_ms: 1000, size: 10, mode: 0o755, sha256: None };
        assert_ne!(a, b, "mode 不同的两个 Entry 不应该被判定为相等");
    }

    #[test]
    fn entry_equality_for_symlinks_only_cares_about_the_target() {
        let a = Entry::Symlink { link_target: "A".to_string() };
        let b = Entry::Symlink { link_target: "A".to_string() };
        let c = Entry::Symlink { link_target: "B".to_string() };
        assert_eq!(a, b, "目标相同的 symlink 应该判定为相等");
        assert_ne!(a, c, "目标不同的 symlink 不应该判定为相等");
        assert_ne!(a, Entry::File { mtime_ms: 0, size: 0, mode: 0o644, sha256: None }, "symlink 和 file 类型不同，不应该判定为相等");
    }

    /// 🔴 2026-09-07 生产事故回归测试：这条**逐字**是事故现场 runner-linux-1 上真实存量
    /// `manifest.json` 里的一个条目（团队复核时 `head` 出来的原文，不是我编的示例），
    /// 没有 `kind` 字段——`Entry` 换成内部标签 enum 之后，这类数据在四台 docker runner
    /// 升级时全部反序列化失败（`missing field kind`），另一条线的 canary 部署因此回滚。
    #[test]
    fn deserializes_legacy_entries_without_a_kind_field_as_file() {
        let json = r#"{"mtime_ms":1788402929337,"size":35046,"mode":420}"#;
        let entry: Entry = serde_json::from_str(json).expect("存量 file 条目（无 kind 字段）必须能解析");
        assert_eq!(entry, Entry::File { mtime_ms: 1788402929337, size: 35046, mode: 420, sha256: None });
    }

    /// 新格式（带 `kind`）两个分支都要继续正确解析——这不是这次事故新增的能力，是回归
    /// 防护：修复兼容性的手写 `Deserialize` 不能把已经在用的新格式改坏。
    #[test]
    fn deserializes_new_format_entries_with_kind_for_both_variants() {
        let file: Entry = serde_json::from_str(r#"{"kind":"file","mtime_ms":1,"size":2,"mode":420,"sha256":"abc"}"#).unwrap();
        assert_eq!(file, Entry::File { mtime_ms: 1, size: 2, mode: 420, sha256: Some("abc".to_string()) });

        let symlink: Entry = serde_json::from_str(r#"{"kind":"symlink","link_target":"Versions/Current"}"#).unwrap();
        assert_eq!(symlink, Entry::Symlink { link_target: "Versions/Current".to_string() });
    }

    /// 🔴 §㊸ 自查：只测"新格式能解析"和只测"旧格式能解析"两条测试分开时，都挡不住一个
    /// "只支持其中一种、另一种走了完全不同代码路径"的更弱实现——真实场景是**同一份
    /// manifest 里混着两种**（升级后的 runner 会往存量 manifest 里追加新条目，旧条目
    /// 在下次全量重建之前不会被改写），这条测试逐条断言整份 manifest 解析出来两种条目
    /// 都对，且没有互相污染（比如把 symlink 条目的字段错拿去填 File）。
    #[test]
    fn deserializes_a_manifest_mixing_legacy_and_new_format_entries() {
        let json = r#"{
            "version": 23,
            "entries": {
                ".AI/doc/legacy.md": {"mtime_ms":1788402929337,"size":35046,"mode":420},
                "Framework.framework/Headers": {"kind":"symlink","link_target":"Versions/Current/Headers"},
                "main/NewFile.kt": {"kind":"file","mtime_ms":999,"size":1,"mode":420}
            }
        }"#;
        let manifest: Manifest = serde_json::from_str(json).expect("新旧格式混合的 manifest 必须能整体解析");
        assert_eq!(manifest.version, 23);
        assert_eq!(manifest.entries.get(".AI/doc/legacy.md"), Some(&Entry::File { mtime_ms: 1788402929337, size: 35046, mode: 420, sha256: None }));
        assert_eq!(manifest.entries.get("Framework.framework/Headers"), Some(&Entry::Symlink { link_target: "Versions/Current/Headers".to_string() }));
        assert_eq!(manifest.entries.get("main/NewFile.kt"), Some(&Entry::File { mtime_ms: 999, size: 1, mode: 420, sha256: None }));
    }

    /// 🔴 团队复核明确否掉的方案：不能为了兼容旧格式就连"真正损坏的数据也报错"这条一起
    /// 弱化——那次事故里正是响亮失败（不是静默重建）让人几分钟内定位到根因、workspace
    /// 没被写坏。这条测试覆盖两类真正的损坏：字段类型错误、以及结构完全不对的数据；
    /// 两者都必须 Err，不能被新的兼容逻辑意外放行。
    #[test]
    fn genuinely_corrupted_entries_still_fail_to_parse_not_silently_accepted() {
        let wrong_type: Result<Entry, _> = serde_json::from_str(r#"{"mtime_ms":"not-a-number","size":35046,"mode":420}"#);
        assert!(wrong_type.is_err(), "mtime_ms 类型错误的数据不应该被接受: {wrong_type:?}");

        let missing_required: Result<Entry, _> = serde_json::from_str(r#"{"totally":"unrelated","shape":true}"#);
        assert!(missing_required.is_err(), "既不是合法 file 也不是合法 symlink 的数据不应该被接受: {missing_required:?}");

        let unknown_kind: Result<Entry, _> = serde_json::from_str(r#"{"kind":"directory","path":"x"}"#);
        assert!(unknown_kind.is_err(), "未知的 kind 取值不应该被接受: {unknown_kind:?}");

        // 通过 `Manifest::load_sync` 这条真实入口再验一遍——防的是"Entry 自身的
        // Deserialize 对了，但 Manifest::load 那一层又把错误吞掉"这类断链。
        let dir = std::env::temp_dir().join(format!("forge-runner-test-manifest-corrupted-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(MANIFEST_FILE), br#"{"version":1,"entries":{"x":{"totally":"unrelated"}}}"#).unwrap();
        let result = Manifest::load_sync(&dir);
        assert!(result.is_err(), "真正损坏的 manifest.json 必须报错，不能被静默接受或重建: {result:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn store_then_load_round_trips_and_leaves_no_tmp_file() {
        let dir = std::env::temp_dir().join(format!("forge-runner-test-manifest-{}", std::process::id()));
        tokio::fs::create_dir_all(&dir).await.unwrap();

        let mut manifest = Manifest { version: 7, ..Default::default() };
        manifest
            .entries
            .insert("main/gradlew".to_string(), Entry::File { mtime_ms: 123, size: 456, mode: 0o755, sha256: Some("a".repeat(64)) });

        manifest.store(&dir, &crate::ownership::WorkspaceOwner::default()).await.expect("store 失败");

        // rename 之后临时文件不该还留着——这是"最后写 manifest"这条不变量的另一半：
        // 不仅要落到正确的文件名，中间产物也不能变成永久残留。
        assert!(!dir.join(MANIFEST_TMP_FILE).exists(), "rename 后 .tmp 文件不应该还存在");

        let loaded = Manifest::load(&dir).await.expect("load 失败");
        assert_eq!(loaded.version, 7);
        assert_eq!(loaded.entries.get("main/gradlew"), manifest.entries.get("main/gradlew"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn load_missing_file_returns_empty_manifest_not_error() {
        let dir = std::env::temp_dir().join(format!("forge-runner-test-manifest-missing-{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();

        let loaded = Manifest::load(&dir).await.expect("不存在的 manifest.json 应该返回空 manifest 而不是 Err");
        assert_eq!(loaded.version, 0);
        assert!(loaded.entries.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 🔴 【这条测试的语义 2026-09-07 被反转，触发 §㊱：改测试语义的人不能是唯一看过这个
    /// 改动的人，已发给 reviewer 复核】旧版本断言"symlink 被跳过、只剩 1 个条目"——那正是
    /// design/18 §九 P2 记录的静默数据丢失路径本身。新语义：symlink 现在必须被正确纳入。
    #[test]
    #[cfg(unix)]
    fn rebuild_from_disk_includes_symlinks_with_their_target() {
        let dir = std::env::temp_dir().join(format!("forge-runner-test-manifest-rebuild-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Framework.framework/Versions/A")).unwrap();
        std::fs::write(dir.join("Framework.framework/Versions/A/Framework"), b"binary").unwrap();
        std::os::unix::fs::symlink("A", dir.join("Framework.framework/Versions/Current")).unwrap();
        std::os::unix::fs::symlink("Versions/Current/Headers", dir.join("Framework.framework/Headers")).unwrap();

        let manifest = Manifest::rebuild_from_disk(&dir, &globset::GlobSetBuilder::new().build().unwrap(), 1).expect("rebuild_from_disk 不应失败");

        match manifest.entries.get("Framework.framework/Versions/Current") {
            Some(Entry::Symlink { link_target }) => assert_eq!(link_target, "A"),
            other => panic!("期望 Symlink 条目: {other:?}"),
        }
        match manifest.entries.get("Framework.framework/Headers") {
            Some(Entry::Symlink { link_target }) => assert_eq!(link_target, "Versions/Current/Headers", "多级相对路径必须原样保留"),
            other => panic!("期望 Symlink 条目: {other:?}"),
        }
        assert!(matches!(manifest.entries.get("Framework.framework/Versions/A/Framework"), Some(Entry::File { .. })));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// B2 专项：实际树新增受管 file 被发现、exclude 覆盖的邻近 file 不返回且磁盘不被删、version 不变。
    #[test]
    fn rebuild_from_disk_discovers_new_file_and_preserves_excluded_on_disk() {
        let dir = std::env::temp_dir().join(format!("forge-runner-test-b2-rebuild-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let src = dir.join("src");
        std::fs::create_dir_all(src.join("build/guard/deep")).unwrap();
        // 初始状态：src/a.txt + src/build/old.o + src/build/guard/deep/a.o
        // 使用既定的递归排除规则；裸 build/ 的对照在下面的 B3 测试中验证。
        std::fs::write(src.join("a.txt"), b"content-a").unwrap();
        std::fs::write(src.join("build/old.o"), b"old-object").unwrap();
        std::fs::write(src.join("build/guard/deep/a.o"), b"deep-object").unwrap();

        let exclude = globset::GlobSetBuilder::new()
            .add(globset::Glob::new("build/**").unwrap())
            .build()
            .unwrap();

        // 第一次 rebuild：只有 a.txt，递归规则排除 build 下的文件和深层子树。
        let m1 = Manifest::rebuild_from_disk(&src, &exclude, 5).unwrap();
        assert_eq!(m1.version, 5, "version 必须是传入值");
        assert!(m1.entries.contains_key("a.txt"), "a.txt 应在 manifest 中");
        assert!(!m1.entries.contains_key("build/old.o"), "build/old.o 不应在 manifest 中（build/** 叶子匹配）");
        assert!(!m1.entries.contains_key("build/guard/deep/a.o"), "build/guard/deep/a.o 不应返回（build/** 覆盖深层叶子）");
        assert!(src.join("build/old.o").exists(), "build/old.o 磁盘文件不应被删");
        assert!(src.join("build/guard/deep/a.o").exists(), "build/guard/deep/a.o 磁盘文件不应被删");

        // 新增受管文件 b.txt（模拟构建新建/失败 changeset 残留）
        std::fs::write(src.join("b.txt"), b"content-b").unwrap();
        // 新增 exclude 内文件 build/new.o（应被 exclude 覆盖）
        std::fs::write(src.join("build/new.o"), b"new-object").unwrap();

        // 第二次 rebuild：发现 b.txt，build/ 内容仍不返回，version 不变
        let m2 = Manifest::rebuild_from_disk(&src, &exclude, 5).unwrap();
        assert_eq!(m2.version, 5, "version 必须不变（只读取证不递增）");
        assert!(m2.entries.contains_key("b.txt"), "新增受管 file b.txt 必须被发现");
        assert!(m2.entries.contains_key("a.txt"), "已有 a.txt 应保留");
        assert!(!m2.entries.contains_key("build/old.o"), "build/old.o 不应返回");
        assert!(!m2.entries.contains_key("build/new.o"), "build/new.o 不应返回（exclude 覆盖）");
        assert!(!m2.entries.contains_key("build/guard/deep/a.o"), "build/guard/deep/a.o 不应返回");
        assert!(src.join("build/old.o").exists(), "build/old.o 磁盘文件不应被删");
        assert!(src.join("build/new.o").exists(), "build/new.o 磁盘文件不应被删");
        assert!(src.join("build/guard/deep/a.o").exists(), "build/guard/deep/a.o 磁盘文件不应被删");

        // 带外删除：a.txt 被外部移除后 rebuild 不得保留它，version 不变。
        std::fs::remove_file(src.join("a.txt")).unwrap();
        let m3 = Manifest::rebuild_from_disk(&src, &exclude, 5).unwrap();
        assert_eq!(m3.version, 5, "version 必须不变（只读取证不递增）");
        assert!(!m3.entries.contains_key("a.txt"), "带外删除后 a.txt 不得残留在 manifest 中");
        assert!(m3.entries.contains_key("b.txt"), "b.txt 应保留");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// B3 专项：裸 `build/` 不隐式排除子文件（globset 精确字符串匹配合同，config/project.rs）。
    /// `build/` 只匹配字面量 `"build/"`，`build/local.bin`、`build/guard/deep/a.o` 必须留在 manifest。
    /// 若父目录剪枝仍在（filter_entry + rel/ 检查），目录 `build` 会被剪掉，深层叶子消失——本测试拦截该回归。
    #[test]
    fn rebuild_from_disk_bare_trailing_slash_build_does_not_exclude_children() {
        let dir = std::env::temp_dir().join(format!("forge-runner-test-b3-bare-slash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let src = dir.join("src");
        std::fs::create_dir_all(src.join("build/guard/deep")).unwrap();
        std::fs::write(src.join("a.txt"), b"content-a").unwrap();
        std::fs::write(src.join("build/local.bin"), b"local-bin").unwrap();
        std::fs::write(src.join("build/guard/deep/a.o"), b"deep-object").unwrap();

        // 合同核对：globset 裸模式 `build/` 只匹配字面量 "build/"，不匹配任何子路径。
        let bare = globset::Glob::new("build/").unwrap().compile_matcher();
        assert!(!bare.is_match("build"), "build/ 不应匹配目录名 build");
        assert!(!bare.is_match("build/local.bin"), "build/ 不应匹配 build/local.bin");
        assert!(!bare.is_match("build/guard/deep/a.o"), "build/ 不应匹配深层叶子");

        let exclude = globset::GlobSetBuilder::new()
            .add(globset::Glob::new("build/").unwrap())
            .build()
            .unwrap();

        let m = Manifest::rebuild_from_disk(&src, &exclude, 3).unwrap();
        assert!(m.entries.contains_key("a.txt"), "a.txt 应在 manifest 中");
        assert!(
            m.entries.contains_key("build/local.bin"),
            "裸 build/ 不得隐式排除 build/local.bin（globset 精确字符串匹配合同）"
        );
        assert!(
            m.entries.contains_key("build/guard/deep/a.o"),
            "裸 build/ 不得隐式排除深层叶子 build/guard/deep/a.o"
        );
        assert!(src.join("build/local.bin").exists(), "磁盘哨兵 build/local.bin 不应被删");
        assert!(src.join("build/guard/deep/a.o").exists(), "磁盘哨兵 build/guard/deep/a.o 不应被删");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// B3 专项：精确 `build` 不隐式排除子文件。`build` 只匹配字面量 `"build"`（目录/文件名本身），
    /// 不能把整个子树排除。若父目录剪枝仍在（filter_entry），目录 `build` 会被剪掉导致深层叶子消失——本测试拦截该回归。
    #[test]
    fn rebuild_from_disk_exact_build_token_does_not_exclude_children() {
        let dir = std::env::temp_dir().join(format!("forge-runner-test-b3-exact-build-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let src = dir.join("src");
        std::fs::create_dir_all(src.join("build/guard/deep")).unwrap();
        std::fs::write(src.join("a.txt"), b"content-a").unwrap();
        std::fs::write(src.join("build/local.bin"), b"local-bin").unwrap();
        std::fs::write(src.join("build/guard/deep/a.o"), b"deep-object").unwrap();

        // 合同核对：globset 裸模式 `build` 是精确字符串匹配，只命中 "build" 本身。
        let exact = globset::Glob::new("build").unwrap().compile_matcher();
        assert!(exact.is_match("build"), "build 应匹配字面量 build");
        assert!(!exact.is_match("build/local.bin"), "build 不应匹配 build/local.bin");
        assert!(!exact.is_match("build/guard/deep/a.o"), "build 不应匹配深层叶子");

        let exclude = globset::GlobSetBuilder::new()
            .add(globset::Glob::new("build").unwrap())
            .build()
            .unwrap();

        let m = Manifest::rebuild_from_disk(&src, &exclude, 3).unwrap();
        assert!(m.entries.contains_key("a.txt"), "a.txt 应在 manifest 中");
        assert!(
            m.entries.contains_key("build/local.bin"),
            "精确 build 不得隐式排除 build/local.bin（globset 精确字符串匹配合同）"
        );
        assert!(
            m.entries.contains_key("build/guard/deep/a.o"),
            "精确 build 不得隐式排除深层叶子 build/guard/deep/a.o"
        );
        assert!(src.join("build/local.bin").exists(), "磁盘哨兵 build/local.bin 不应被删");
        assert!(src.join("build/guard/deep/a.o").exists(), "磁盘哨兵 build/guard/deep/a.o 不应被删");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// B3 专项：递归 `build/**` 排除全部深层叶子，且不删磁盘哨兵。
    /// 与 client `build_local`（叶子 is_match、无目录剪枝）同一 glob 合同，两端受管域一致。
    #[test]
    fn rebuild_from_disk_recursive_build_glob_excludes_deep_leaves_and_keeps_disk_sentinels() {
        let dir = std::env::temp_dir().join(format!("forge-runner-test-b3-recursive-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let src = dir.join("src");
        std::fs::create_dir_all(src.join("build/guard/deep")).unwrap();
        std::fs::write(src.join("a.txt"), b"content-a").unwrap();
        std::fs::write(src.join("build/local.bin"), b"local-bin").unwrap();
        std::fs::write(src.join("build/guard/deep/a.o"), b"deep-object").unwrap();

        // 合同核对：`build/**` 递归匹配 build/ 下所有叶子。
        let recursive = globset::Glob::new("build/**").unwrap().compile_matcher();
        assert!(recursive.is_match("build/local.bin"), "build/** 应匹配 build/local.bin");
        assert!(recursive.is_match("build/guard/deep/a.o"), "build/** 应匹配深层叶子");

        let exclude = globset::GlobSetBuilder::new()
            .add(globset::Glob::new("build/**").unwrap())
            .build()
            .unwrap();

        let m = Manifest::rebuild_from_disk(&src, &exclude, 3).unwrap();
        assert!(m.entries.contains_key("a.txt"), "a.txt 应在 manifest 中");
        assert!(
            !m.entries.contains_key("build/local.bin"),
            "build/** 应排除 build/local.bin"
        );
        assert!(
            !m.entries.contains_key("build/guard/deep/a.o"),
            "build/** 应排除深层叶子 build/guard/deep/a.o"
        );
        assert!(src.join("build/local.bin").exists(), "磁盘哨兵 build/local.bin 不应被删");
        assert!(src.join("build/guard/deep/a.o").exists(), "磁盘哨兵 build/guard/deep/a.o 不应被删");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 正常文件 hash 实读成功，且 mode 从磁盘元数据读取（不残留旧值）。
    /// hash 读失败保守返回 None（unknown）的语义仅源码审查确认
    /// （design/43 §4.2「None = unknown ≠ byte-identical」，entry_matches 据此保守补传），
    /// 真实读取失败场景未做专项注入覆盖。
    #[test]
    fn rebuild_from_disk_hashes_regular_files() {
        let dir = std::env::temp_dir().join(format!("forge-runner-test-b2-hash-ok-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        let f = src.join("ok.txt");
        std::fs::write(&f, b"normal").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();

        let exclude = globset::GlobSetBuilder::new().build().unwrap();
        let m = Manifest::rebuild_from_disk(&src, &exclude, 1).unwrap();
        match m.entries.get("ok.txt") {
            Some(Entry::File { sha256, mode, .. }) => {
                assert!(sha256.is_some(), "正常文件 hash 应实读");
                assert_eq!(*mode, 0o755, "mode 必须从磁盘元数据读取");
            }
            other => panic!("ok.txt 应为 File: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn runner_stat_cache_invalidates_on_atomic_replace_and_inplace_ctime_change() {
        let ws = std::env::temp_dir().join(format!("forge-runner-test-stat-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        let src = ws.join("src");
        std::fs::create_dir_all(&src).unwrap();
        let file = src.join("Mod.kt");
        std::fs::write(&file, b"alpha111").unwrap();
        let orig_mtime = std::fs::metadata(&file).unwrap().modified().unwrap();
        let exclude = globset::GlobSetBuilder::new().build().unwrap();

        std::thread::sleep(std::time::Duration::from_millis(12));
        let m1 = Manifest::rebuild_from_disk_with_options(&src, Some(&ws), &exclude, None, 1, None).unwrap();
        let h1 = match m1.entries.get("Mod.kt") {
            Some(Entry::File { sha256: Some(h), .. }) => h.clone(),
            other => panic!("期望得到 sha256: {other:?}"),
        };
        assert!(ws.join("stat-cache.v1").exists(), "stat-cache.v1 应写到 ws_dir 而非 src/ 内");
        assert!(!m1.entries.contains_key("stat-cache.v1"));

        // 1) 同 size 同 mtime 原子替换换 inode
        let tmp = ws.join("tmp-mod");
        std::fs::write(&tmp, b"beta2222").unwrap();
        std::fs::OpenOptions::new().write(true).open(&tmp).unwrap().set_modified(orig_mtime).unwrap();
        std::fs::rename(&tmp, &file).unwrap();

        std::thread::sleep(std::time::Duration::from_millis(12));
        let m2 = Manifest::rebuild_from_disk_with_options(&src, Some(&ws), &exclude, None, 2, None).unwrap();
        let h2 = match m2.entries.get("Mod.kt") {
            Some(Entry::File { sha256: Some(h), .. }) => h.clone(),
            other => panic!("期望原子替换后重算 sha256: {other:?}"),
        };
        assert_ne!(h1, h2, "同 size 同 mtime 原子换 ino 必重算 sha256");

        // 2) 同 size 同 mtime 同 inode 原地写，仅变 ctime_ns
        std::thread::sleep(std::time::Duration::from_millis(12));
        let orig_ino = std::fs::metadata(&file).unwrap().ino();
        {
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new().write(true).open(&file).unwrap();
            f.write_all(b"gamma333").unwrap();
            f.flush().unwrap();
            f.set_modified(orig_mtime).unwrap();
        }
        assert_eq!(std::fs::metadata(&file).unwrap().ino(), orig_ino);
        let m3 = Manifest::rebuild_from_disk_with_options(&src, Some(&ws), &exclude, None, 3, None).unwrap();
        let h3 = match m3.entries.get("Mod.kt") {
            Some(Entry::File { sha256: Some(h), .. }) => h.clone(),
            other => panic!("期望原地写变 ctime 后重算 sha256: {other:?}"),
        };
        assert_ne!(h2, h3, "同 size 同 mtime 同 ino 原地覆写必重算 sha256");

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn runner_dir_prune_preserves_bare_build_slash_and_matches_unpruned() {
        let ws = std::env::temp_dir().join(format!("forge-runner-test-dir-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        let src = ws.join("src");
        std::fs::create_dir_all(src.join("build")).unwrap();
        std::fs::create_dir_all(src.join("app/build/out")).unwrap();
        std::fs::write(src.join("build/source.c"), b"int x;").unwrap();
        std::fs::write(src.join("app/build/out/a.apk"), b"apk").unwrap();

        let bare_patterns = vec!["build/".to_string()];
        let bare_exclude = crate::sync::build_exclude_set(&bare_patterns).unwrap();
        let bare_prune = crate::sync::build_safe_dir_prune_set(&bare_patterns);
        assert!(bare_prune.is_none());
        let m_bare = Manifest::rebuild_from_disk_with_options(&src, None, &bare_exclude, bare_prune.as_ref(), 1, None).unwrap();
        assert!(m_bare.entries.contains_key("build/source.c"));

        let rec_patterns = vec!["**/build/**".to_string()];
        let rec_exclude = crate::sync::build_exclude_set(&rec_patterns).unwrap();
        let rec_prune = crate::sync::build_safe_dir_prune_set(&rec_patterns);
        assert!(rec_prune.is_some());
        let m_pruned = Manifest::rebuild_from_disk_with_options(&src, None, &rec_exclude, rec_prune.as_ref(), 1, None).unwrap();
        let m_unpruned = Manifest::rebuild_from_disk(&src, &rec_exclude, 1).unwrap();
        assert_eq!(m_pruned.entries.keys().collect::<Vec<_>>(), m_unpruned.entries.keys().collect::<Vec<_>>());
        assert!(!m_pruned.entries.contains_key("app/build/out/a.apk"));

        let negated = vec!["**/build/**".to_string(), "!**/build/keep.c".to_string()];
        assert!(crate::sync::build_safe_dir_prune_set(&negated).is_none());

        let _ = std::fs::remove_dir_all(&ws);
    }
}
