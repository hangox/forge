//! 日志：本地文件 + stdout + SSE broadcast 三路。
//!
//! docs/runner/03-任务执行.md「日志」一节的完整设计是文件 + SSE broadcast 双路，`forward_lines`
//! 是现有 `legacy-remote-build/src/main.rs:465-485` 已实测跑通的逐行转发实现，**原样迁移**。
//! T10 明确不做 SSE 对外（team-lead："先让日志能进本地文件和 stdout 即可"），当时砍掉了
//! `broadcast::Sender` 那一路。**这一批（`GET /v1/jobs/:id/logs`，docs/runner/02"日志"节，
//! team-lead 授权）把它加回来**——文件/stdout 两路原样不动，新增的是 `LogBroadcastRegistry`
//! （给 SSE handler 订阅实时行）、`seq` 计数（协议要求 seq 就是行号，1 起，见
//! docs/runner/02"Last-Event-ID: 186 续传：从本地文件第 187 行起回放"）、以及 job_secret 的
//! 落盘（`api/logs.rs` 鉴权要用，产物下载端点的 `artifact_manifest.rs` 只在构建成功时落盘，
//! 日志端点不能照抄——构建还在跑、或者失败/取消收尾之后也要能看日志，见 `persist_secret`
//! 的文档注释）。

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex as StdMutex;

use anyhow::{Context, Result};
use chrono::{Local, Timelike};
use serde::{Deserialize, Serialize};
use tokio::fs::{self, File};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, mpsc};

/// 单个 job 的 broadcast 缓冲深度——够放几秒钟 gradle 输出的行数；订阅者（SSE handler）
/// 落后太多时会收到 `RecvError::Lagged`，按"日志本就声明可丢"的口径直接跳过（见
/// `api/logs.rs`），不是这里要解决的问题。
const LOG_BROADCAST_CAPACITY: usize = 1024;
const FINISHED_WATERMARK_CAPACITY: usize = 1024;

#[derive(Debug, Clone)]
pub struct LogLine {
    pub seq: u64,
    pub line: String,
}

/// writer 与 history/live reader 之间的已提交水位。
///
/// `committed_bytes` 只在正文和换行都成功写入后推进；`live_seq` 每次 broadcast 行都推进。
/// 两者刻意分开：达到落盘上限后的 live-only 行、写入失败的行、以及重新打开 append 的
/// 文件都不能把物理 byte offset 冒充实时 seq。
/// 日志文件的 **mtime 令牌**。`Unknown` ＝"这次执行没能验证过它"，语义是**不比较**。
///
/// 🔴 为什么必须是个类型而不是裸 `0` 约定：mtime 只在「写这条数据的 fd 自己 sync/close 过」
/// 之后才可信（实测见 `token_published_mtime`），所以"未知"是这条链上的**常态**而不是异常。
/// 用裸哨兵时，每个读者都要自己记得"0 是特殊的"，而**漏一处**的后果是：把 Unknown 当成
/// "一个真实但不同的时间戳" ⇒ 报一次假的"文件被外部改写"（假 reset + 代际凭空推进）。
/// 收成一个类型之后，"未知"只能经 [`MtimeToken::differs_from`] 判定，而那个函数**两侧都必须是
/// `Known`** 才比较 ⇒ 调用方在结构上不可能漏掉这个处理。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MtimeToken {
    Known(u64),
    Unknown,
}

impl MtimeToken {
    /// **唯一的**"纳秒值 → 令牌"入口：sidecar 里存的就是 `nanos()`，0 是 `Unknown` 的线格式。
    pub fn from_nanos(nanos: u64) -> Self {
        if nanos == 0 { Self::Unknown } else { Self::Known(nanos) }
    }

    /// 落盘/上报用的线格式（`Unknown` ⇒ 0）。与 `from_nanos` 是同一处约定的两半。
    pub fn nanos(self) -> u64 {
        match self {
            Self::Known(nanos) => nanos,
            Self::Unknown => 0,
        }
    }

    /// **两侧都 Known 才比较**；任一侧 Unknown ⇒ 无从判定 ⇒ `false`（不报"被改写"）。
    /// 这就是"对称守卫"：只守一侧的话，`stored=Known / fresh=Unknown` 那一格仍会误判。
    pub fn differs_from(self, other: Self) -> bool {
        match (self, other) {
            (Self::Known(left), Self::Known(right)) => left != right,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogWatermark {
    pub generation: u64,
    /// 打开 writer fd 时的稳定文件 identity；rename+replace 必须 reset，正常 append 不变。
    pub file_identity: u64,
    /// 见 `MtimeToken`：**未验证就是 `Unknown`**，绝不发布一个可能滞后的时间戳。
    pub modified_ns: MtimeToken,
    pub committed_bytes: u64,
    pub committed_live_seq: u64,
    pub live_seq: u64,
    pub truncated: bool,
}

struct LogChannel {
    sender: broadcast::Sender<LogLine>,
    watermark: LogWatermark,
}

/// 注册表的两张表放在**同一把锁**下。`finish()` 要从 active 搬到 finished，分两把锁会让
/// 搬运中途出现"两张表都没有这个 job"的窗口，而那个窗口在读者眼里与"这个 job 从没登记过"
/// 完全同形（见 `WatermarkView` 的文档）。
struct RegistryState {
    /// 行进中的 job → 广播通道与 writer 水位。`JobLog::open` 登记、`Drop` 摘除。
    active: HashMap<String, LogChannel>,
    /// 已收尾的 job → 最终 writer 水位。有界（`FINISHED_WATERMARK_CAPACITY`），供短窗口内的
    /// log-view 终态 snapshot 与 follow reader 判断 buffered 行是否已落盘。
    finished: HashMap<String, LogWatermark>,
}

/// 一次加锁读出来的"writer 视角"：水位 + writer 是否还在写。
///
/// 🔴 两者必须同一次加锁读出。分两次读时，`finish()` 把条目从 active 搬到 finished 的那一瞬
/// 会被读成"这个 job 没有任何水位"，而调用方对"没有水位"和"writer 还什么都没写"走的是
/// 同一个分支 ⇒ 一次正常的收尾被静默读成"这次执行没有日志"。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatermarkView {
    pub watermark: Option<LogWatermark>,
    pub writer_active: bool,
}

/// 各 job 一条 broadcast 通道的注册表——`JobLog`（写者）与 `api/logs.rs` 的 SSE handler
/// （读者）通过它握手。`main.rs` 只 `new()` 一次，`Arc` 包裹后分别喂给 `AppState`（HTTP 面订阅）
/// 与 `ExecEnv`（exec 循环登记），跟 `workspace_store` 同一个"两侧共享同一份"
/// 的模式（见 `api/mod.rs::AppState` 对应字段的注释）。
///
/// 用 `std::sync::Mutex` 不是 `tokio::sync::Mutex`：临界区只是 `HashMap` 的 get/insert/remove，
/// 从不跨 `.await`；`JobLog` 的 `Drop` 需要在同步上下文里摘除自己的 sender（`Drop::drop`
/// 不能 `.await`，这是选同步锁而不是异步锁的直接原因，不是随手选的）。
pub struct LogBroadcastRegistry {
    state: StdMutex<RegistryState>,
}

impl LogBroadcastRegistry {
    pub fn new() -> Self {
        Self {
            state: StdMutex::new(RegistryState {
                active: HashMap::new(),
                finished: HashMap::new(),
            }),
        }
    }

    /// 锁中毒时直接恢复内部状态而不 panic：本方法会被 `JobLog::drop` 同步调用，
    /// 绝不能在析构路径上因 `.expect()` 触发二次 panic 导致进程 abort。
    fn lock(&self) -> std::sync::MutexGuard<'_, RegistryState> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// `JobLog::open` 调用：为这个 job_id 开一条新通道。理论上不会撞上"同一个 job_id 已经
    /// 有一条活跃通道"（同一个 job 不会在同一台 runner 上并发执行两次）——如果真的撞上，
    /// 直接覆盖：旧的 receiver 下次 `recv()` 会拿到 `Closed`（sender 被换掉、旧的被 drop），
    /// 这是"不该发生的情况下选一个不会 panic 的行为"，不是刻意设计的功能。
    fn register(
        &self,
        job_id: &str,
        generation: u64,
        file_identity: u64,
        modified_ns: MtimeToken,
        committed_bytes: u64,
    ) -> broadcast::Sender<LogLine> {
        let (tx, _rx) = broadcast::channel(LOG_BROADCAST_CAPACITY);
        let channel = LogChannel {
            sender: tx.clone(),
            watermark: LogWatermark {
                generation,
                file_identity,
                modified_ns,
                committed_bytes,
                committed_live_seq: 0,
                live_seq: 0,
                truncated: false,
            },
        };
        let mut state = self.lock();
        state.active.insert(job_id.to_string(), channel);
        state.finished.remove(job_id);
        tx
    }

    /// HTTP 侧订阅——job 可能已经不在跑（终态，注册表里已经没有它），这时返回 `None`：
    /// 调用方据此知道"不用等 live tail，读完历史文件直接收尾"，见 `api/logs.rs::get_logs`。
    pub fn subscribe(&self, job_id: &str) -> Option<broadcast::Receiver<LogLine>> {
        self.lock()
            .active
            .get(job_id)
            .map(|channel| channel.sender.subscribe())
    }

    /// 原子取得 live receiver 与 writer 水位。二者在同一张注册表锁内读取，follow 建连可以
    /// 先拿到 receiver，再把历史读取限制在这个已提交水位，避免 snapshot 与 live 之间漏行。
    /// 返回的 `LogWatermark` 一定是 writer 在册时的水位（有 writer 才有 receiver）。
    pub fn subscribe_with_watermark(
        &self,
        job_id: &str,
    ) -> Option<(broadcast::Receiver<LogLine>, LogWatermark)> {
        self.lock()
            .active
            .get(job_id)
            .map(|channel| (channel.sender.subscribe(), channel.watermark))
    }

    /// 一次加锁读出 `WatermarkView`——log-view 建连屏障的每一次水位读数都走这里。
    pub fn view(&self, job_id: &str) -> WatermarkView {
        let state = self.lock();
        match state.active.get(job_id) {
            Some(channel) => WatermarkView {
                watermark: Some(channel.watermark),
                writer_active: true,
            },
            None => WatermarkView {
                watermark: state.finished.get(job_id).copied(),
                writer_active: false,
            },
        }
    }

    pub fn watermark(&self, job_id: &str) -> Option<LogWatermark> {
        self.view(job_id).watermark
    }

    pub fn clear_finished_watermark(&self, job_id: &str) {
        self.lock().finished.remove(job_id);
    }

    /// 登记/刷新一个终态水位；插入后超过容量就**淘汰任意一条**。
    ///
    /// 🔴 这里的 `keys().next()` 是**迭代顺序里的第一条，不是最旧的那条**（以前叫它 `oldest`
    /// 是错的）：`HashMap` 默认 hasher 每个进程随机播种、迭代顺序还随插入变化，所以"谁被淘汰"
    /// 既不可预测、也**不可依赖**——不要把它当 LRU 或按时间淘汰来用。
    ///
    /// 代价是可接受的：表只是"短窗口内给终态 reader 现成水位"的缓存，被淘汰的那条会退回磁盘
    /// sidecar 重建（历史仍可读；只是实时续传起点退化为 0，因为 sidecar 不存 live 水位）。
    /// 这是**降级**而非错误——但也正因为如此，别把它当成"等价"。
    pub fn set_finished_watermark(&self, job_id: &str, watermark: LogWatermark) {
        let mut state = self.lock();
        state.finished.insert(job_id.to_string(), watermark);
        if state.finished.len() > FINISHED_WATERMARK_CAPACITY
            && let Some(evicted) = state.finished.keys().next().cloned()
        {
            state.finished.remove(&evicted);
        }
    }

    fn finalize_watermark_file_token(&self, job_id: &str, file_identity: u64, modified_ns: MtimeToken) {
        if let Some(channel) = self.lock().active.get_mut(job_id) {
            channel.watermark.file_identity = file_identity;
            channel.watermark.modified_ns = modified_ns;
        }
    }

    fn update_watermark(&self, job_id: &str, watermark: LogWatermark) {
        if let Some(channel) = self.lock().active.get_mut(job_id) {
            channel.watermark = watermark;
        }
    }

    /// `JobLog::drop` 调用：摘掉这个 job_id 的 sender，使已有 receiver 在排空 buffer 后收到
    /// `Closed`；最终 watermark 放进一个有界 finished 表，供短窗口内的 log-view 终态 snapshot
    /// 与 follow reader 判断 buffered 行是否已落盘。超过上限时任意被淘汰的终态条目 fallback 到 sidecar。
    ///
    /// 搬运在**同一把锁**里完成：中途没有"两张表都没有它"的窗口可被读到（见 `WatermarkView`）。
    fn finish(&self, job_id: &str) {
        let mut state = self.lock();
        let Some(channel) = state.active.remove(job_id) else {
            return;
        };
        state.finished.insert(job_id.to_string(), channel.watermark);
        // 淘汰口径与 `set_finished_watermark` 完全一致：**任意一条**，不是最旧的那条
        // （`keys().next()` 是迭代顺序首条；理由与后果见那一处的文档）。
        if state.finished.len() > FINISHED_WATERMARK_CAPACITY
            && let Some(evicted) = state.finished.keys().next().cloned()
        {
            state.finished.remove(&evicted);
        }
    }
}

impl Default for LogBroadcastRegistry {
    fn default() -> Self {
        Self::new()
    }
}

fn log_path(log_dir: &Path, job_id: &str) -> PathBuf {
    log_dir.join(format!("{job_id}.log"))
}

fn secret_path(log_dir: &Path, job_id: &str) -> PathBuf {
    log_dir.join(format!("{job_id}.log.secret"))
}

fn secret_tmp_path(log_dir: &Path, job_id: &str) -> PathBuf {
    log_dir.join(format!("{job_id}.log.secret.tmp"))
}

fn generation_path(log_dir: &Path, job_id: &str) -> PathBuf {
    log_dir.join(format!("{job_id}.log.generation"))
}

fn generation_tmp_path(log_dir: &Path, job_id: &str) -> PathBuf {
    log_dir.join(format!("{job_id}.log.generation.tmp"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GenerationState {
    generation: u64,
    identity: u64,
    #[serde(default)]
    modified_ns: u64,
    /// 上次 writer 收尾时这份日志**是否已到落盘上限**（`written >= max_bytes`）。
    ///
    /// 🔴 为什么必须落进 sidecar：截断状态**只由 writer 知道**，它在内存水位里
    /// （`LogWatermark.truncated`，写入侧 `written >= max_bytes`），而内存水位是**有界**的
    /// （`FINISHED_WATERMARK_CAPACITY` 任意淘汰终态表项）且**不跨进程**。此前 sidecar 只存
    /// generation/identity/mtime ⇒ 「终态表淘汰」或「runner 重启」之后重建的 watermark 只能
    /// 填 `truncated: false` ⇒ **被截断的日志会对客户端报成"未截断"**，把不完整当完整显示，
    /// 且没有任何东西会报错（§㉞「说了但说错了」）。
    ///
    /// `#[serde(default)]` 保证**旧 sidecar 仍可读**（没有这个键 ⇒ false），所以滚动升级期
    /// 新旧 runner 混部时不会因为多一个键而解析失败——与 `modified_ns` 同一个约定。
    #[serde(default)]
    truncated: bool,
}

pub fn file_modified_ns(metadata: &std::fs::Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|value| value.as_nanos() as u64)
        .unwrap_or(0)
}

fn file_identity(metadata: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        metadata.ino()
    }
    #[cfg(not(unix))]
    {
        metadata.len()
    }
}

/// 收尾时**能不能把 mtime 当作 file token 发布**。
///
/// mtime 只有在满足特定顺序之后才可信。2026-09-14 本机三组实测（同一台机器、同一个 APFS 卷）：
/// ```
/// 紧循环：write_all 返回后立刻【按路径 stat】           → 196/200 拿到写入【之前】的 mtime
/// 同一条写入 fd 上先 fsync（或 close）再 stat          → 20/20 全部正确
/// 【另一条 fd】fsync 之后按路径 stat                    → 仍会落后 ~30ms（实测在
///                                                        Drop 那条路上把测试打成随机红）
/// ```
/// ⇒ 只有「写这条数据的那个 fd 自己 sync/close 过」才敢发布 mtime（`finalize()` 走的正是
/// 这条顺序）；`Drop` 拿不到它（不能 `.await`；`try_into_std()` 在还有 in-flight 句柄时
/// 随机返回 `Err`），所以那边一律发布 0。
///
/// 发布一个滞后 mtime 的代价是实打实的：随后**每一个**读者都会把"水位里的 mtime ≠ 文件的
/// mtime"读成"这份日志被外部改写" ⇒ `load_generation` 把磁盘代际凭空推进、log-view 给客户端
/// 一个假 `reset`。**0 的语义是"不比较"**：`is_external_rewrite` 跳过 mtime 那一项，
/// `load_generation` 的 `modified_ns == 0` 分支不推进代际、就地补写当时的 mtime（那时属性早已
/// 收敛）——于是 token 自愈，且不会有人误判。宁可少一个判据，也不要一个会让别人误判的判据。
fn token_published_mtime(metadata: &std::fs::Metadata, synced: bool) -> MtimeToken {
    if synced {
        MtimeToken::from_nanos(file_modified_ns(metadata))
    } else {
        // 唯一一处产出 `Unknown`：见 `MtimeToken` 与 `Drop` 的实测说明。
        MtimeToken::Unknown
    }
}

/// 日志端点的鉴权真相源。**为什么不复用 `exec::artifact_manifest`**：那份清单只在构建
/// **成功**那一刻落盘（`exec/mod.rs::run_job`），而日志在构建还在跑、或者失败/取消收尾之后
/// 都应该能看——`JobLog::open()` 是 `run_one` 里第一件做的事（早于知道这次构建会不会成功），
/// 在这里落一份只含 `job_secret` 的小文件，是唯一能覆盖"日志端点全生命周期都能鉴权"这个
/// 需求的落点。原子写（tmp + 同目录 rename）跟 `artifact_manifest.rs`/`pending_result.rs`
/// 同一个理由：半截文件比"文件不存在"更难处理。
///
/// **清理**：跟 `artifact_manifest.rs` 同样的已知留白——workspace 回收还没实现，这份文件
/// 目前也没有对应的清理时机，会跟日志文件一起无限期留在磁盘上，不是这批要解决的范围。
async fn persist_secret(log_dir: &Path, job_id: &str, job_secret: &str) -> Result<()> {
    let tmp = secret_tmp_path(log_dir, job_id);
    fs::write(&tmp, job_secret.as_bytes())
        .await
        .with_context(|| format!("写入日志密钥临时文件失败: job_id={job_id}"))?;
    fs::rename(&tmp, secret_path(log_dir, job_id))
        .await
        .with_context(|| format!("重命名日志密钥临时文件失败: job_id={job_id}"))
}

async fn read_generation_state(log_dir: &Path, job_id: &str) -> Result<Option<GenerationState>> {
    match fs::read_to_string(generation_path(log_dir, job_id)).await {
        Ok(value) => match serde_json::from_str::<GenerationState>(value.trim()) {
            Ok(state) => Ok(Some(state)),
            Err(_) => Ok(Some(GenerationState {
                generation: value
                    .trim()
                    .parse::<u64>()
                    .with_context(|| format!("解析日志代际失败: job_id={job_id}"))?
                    .max(1),
                identity: 0,
                modified_ns: 0,
                // 旧格式（裸数字）里没有截断信息 ⇒ 只能是 false，不能凭空声称截断。
                truncated: false,
            })),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("读取日志代际失败: job_id={job_id}")),
    }
}

async fn persist_generation_state(log_dir: &Path, job_id: &str, state: GenerationState) -> Result<()> {
    let tmp = generation_tmp_path(log_dir, job_id);
    let bytes = serde_json::to_vec(&state).context("序列化日志代际失败")?;
    fs::write(&tmp, bytes)
        .await
        .with_context(|| format!("写入日志代际临时文件失败: job_id={job_id}"))?;
    fs::rename(&tmp, generation_path(log_dir, job_id))
        .await
        .with_context(|| format!("重命名日志代际文件失败: job_id={job_id}"))?;
    Ok(())
}

/// 每次重新打开同一 job 的日志文件都推进代际。history cursor 不能跨越文件 append/替换
/// 复用；代际文件同时保存文件 identity，用于发现外部 rename+replace。
fn persist_generation_state_sync(path: &Path, state: GenerationState) -> std::io::Result<()> {
    let tmp = path.with_extension("generation.tmp");
    let bytes = serde_json::to_vec(&state).map_err(std::io::Error::other)?;
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

async fn advance_generation(log_dir: &Path, job_id: &str, identity: u64, modified_ns: u64) -> Result<u64> {
    let current = read_generation_state(log_dir, job_id).await?;
    let generation = current.map_or(1, |state| state.generation.saturating_add(1).max(1));
    // 重新打开 ⇒ 这一代才刚开始写，还没到上限；上一代的截断状态**不继承**（文件已被这一代
    // 重新接管，`open` 时以文件长度初始化计数，真的又写满时 `finalize` 会重新判定）。
    persist_generation_state(log_dir, job_id, GenerationState { generation, identity, modified_ns, truncated: false }).await?;
    Ok(generation)
}

/// 读取当前日志代际；终态 job 已不在 broadcast registry 时，log-view 仍需用同一代际
/// 解释历史 cursor。缺失 sidecar 的旧 runner/旧日志按代际 1 兼容。
pub async fn bump_generation(log_dir: &Path, job_id: &str, identity: u64, modified_ns: u64) -> Result<u64> {
    let current = read_generation_state(log_dir, job_id).await?;
    let generation = current.map_or(1, |state| state.generation.saturating_add(1).max(1));
    // 推进代际 = 换了一份文件（外部替换）⇒ 上一代的截断状态属于旧文件，不带过去。
    persist_generation_state(log_dir, job_id, GenerationState { generation, identity, modified_ns, truncated: false }).await?;
    Ok(generation)
}

/// 只取代际的便捷包装（`load_generation_and_retention` 的 `.0`）。
///
/// 🔴 **只有测试用它，因此 `#[cfg(test)]` 门禁**：`d933885b` 把读侧收口成一次读之后，
/// 生产路径（`api/log_view.rs` 重建水位那一格）一律走 `load_generation_and_retention`——
/// 它需要同一次读取里的截断状态，只取代际会丢掉那一半。于是这个包装在**非测试构建**里没有
/// 调用方，成为 `dead_code`，而 `clippy -D warnings` 会让整个 bin 编译失败（实测：
/// `error: function load_generation is never used`）。
///
/// **这不是行为变更**：门禁只是让它不参与生产编译；测试构建里它照旧存在并被三条用例使用。
/// 不选"删掉包装、把三处测试改成 `.0`"是因为那会改测试语义，而本次目的是最小修复；
/// 也不选 `#[allow(dead_code)]`——那会把"真的没人用"和"只给测试用"混成同一种静默。
#[cfg(test)]
pub async fn load_generation(log_dir: &Path, job_id: &str) -> Result<u64> {
    Ok(load_generation_and_retention(log_dir, job_id).await?.0)
}

/// 磁盘 sidecar 的两个读数：**代际**与**这份日志是否已截断**。
///
/// 🔴 必须**同一次读取**给出两个值：分两次读时，writer 收尾（`finalize` 写 sidecar）或外部替换
/// 会把两次读隔在一个变更两侧，于是调用方可能拿到"新代际 + 旧截断状态"这种实际不存在的组合
/// （§㉞ 同一事实两条路径给出互相矛盾的两个答案）。这里的两个值来自同一个
/// `GenerationState`，且下面所有分支都成对更新。
pub async fn load_generation_and_retention(log_dir: &Path, job_id: &str) -> Result<(u64, bool)> {
    let path = log_path(log_dir, job_id);
    let metadata = fs::metadata(&path)
        .await
        .with_context(|| format!("读取日志文件元数据失败: job_id={job_id}"))?;
    let identity = file_identity(&metadata);
    let modified_ns = file_modified_ns(&metadata);
    let Some(mut state) = read_generation_state(log_dir, job_id).await? else {
        let state = GenerationState { generation: 1, identity, modified_ns, truncated: false };
        persist_generation_state(log_dir, job_id, state.clone()).await?;
        return Ok((state.generation, state.truncated));
    };
    // 🔴 **对称**：两侧都必须 Known 才比较（`unknown == unknown` 不算"改过"）。
    // 只守一侧（`state.modified_ns != 0 && ...`）时，`stored=Known / fresh=0` 那一格会把
    // "fresh 未知"读成"时间戳不同" ⇒ 凭空推进一个代际，让所有旧 cursor 失效。
    if (state.identity != 0 && state.identity != identity)
        || MtimeToken::from_nanos(state.modified_ns).differs_from(MtimeToken::from_nanos(modified_ns))
    {
        state.generation = state.generation.saturating_add(1).max(1);
        state.identity = identity;
        state.modified_ns = modified_ns;
        // 换了文件（外部替换/重新打开）⇒ 上一份文件的截断状态**不带过去**：新文件里
        // 一行都还没被这一代写过，声称"已截断"会把一份完整日志说成不完整。
        state.truncated = false;
        persist_generation_state(log_dir, job_id, state.clone()).await?;
    } else if state.identity == 0 || state.modified_ns == 0 {
        state.identity = identity;
        state.modified_ns = modified_ns;
        persist_generation_state(log_dir, job_id, state.clone()).await?;
    }
    Ok((state.generation.max(1), state.truncated))
}

/// `Ok(None)`：这个 job 在这台 runner 上从没执行过（或者曾经执行过、但 runner 重启且日志
/// 已清）——调用方（`api/logs.rs`）据此判 `404 JOB_UNKNOWN`（docs/runner/02 日志节的表）。
pub async fn load_secret(log_dir: &Path, job_id: &str) -> Result<Option<String>> {
    match fs::read_to_string(secret_path(log_dir, job_id)).await {
        Ok(s) => Ok(Some(s)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("读取日志密钥失败: job_id={job_id}")),
    }
}

/// 从第 `from_seq` 行（1 起）读到文件末尾——`GET /v1/jobs/:id/logs` 的历史回放段用它；
/// `from_seq=1` 就是"回放全文"（首次连接，没有 `Last-Event-ID`）。文件不存在（比如密钥文件
/// 已经落盘但 `.log` 还没来得及创建——两者是 `open()` 里前后两步，理论窗口极短）当成"还没有
/// 任何日志行"处理，返回空列表，不是错误。
#[allow(dead_code)]
pub async fn read_from(log_dir: &Path, job_id: &str, from_seq: u64) -> Result<Vec<LogLine>> {
    let Some(mut reader) =
        crate::exec::log_reader::open_sequential(log_path(log_dir, job_id), from_seq).await?
    else {
        return Ok(Vec::new());
    };
    let mut lines = Vec::new();
    while let Some((seq, line)) = reader.next_line().await? {
        lines.push(LogLine { seq, line });
    }
    Ok(lines)
}

pub struct JobLog<'a> {
    /// 写入句柄。**`Option` 而不是裸 `File`**：收尾（`finalize` / `Drop`）必须**关掉这个写入
    /// fd** 再读 file token，而关闭只能靠把它取出来 drop（`finalize` 里那句 `self.file.take()`）。
    file: Option<File>,
    /// `finalize()` 有没有**验证过**这次执行的 file token（sync → close → stat 那条顺序）。
    /// 只有验证过的 token 才允许发布 mtime：`Drop` 那条路（panic/unwind、以及忘了调用
    /// `finalize` 的调用方）拿不到验证，就发布"mtime 未知"（0＝不比较），见 `Drop` 的注释。
    token_verified: bool,
    job_id: String,
    generation: u64,
    file_identity: u64,
    modified_ns: MtimeToken,
    generation_path: PathBuf,
    file_path: PathBuf,
    seq: u64,
    committed_live_seq: u64,
    persistence_gap: bool,
    sender: broadcast::Sender<LogLine>,
    registry: &'a LogBroadcastRegistry,
    /// 已写入文件的字节数（不含 `println!` stdout 路、不含 broadcast 路——那两路不受
    /// `max_bytes` 约束，见 `append` 的文档注释）。
    written: u64,
    /// #62：落盘路的硬上限，来自 `RunnerConfig.limits.max_log_bytes`（`runner.toml`
    /// `[limits] max_log_bytes` 可配，默认 512MiB）。
    max_bytes: u64,
}

// Tokio write_all 可能只提交后台写任务；flush 等待实际写完后才允许公开水位。
async fn write_visible_record(file: &mut File, record: &[u8]) -> std::io::Result<()> {
    file.write_all(record).await?;
    file.flush().await
}

impl<'a> JobLog<'a> {
    pub async fn open(
        log_dir: &Path,
        job_id: &str,
        job_secret: &str,
        registry: &'a LogBroadcastRegistry,
        max_bytes: u64,
    ) -> Result<Self> {
        fs::create_dir_all(log_dir)
            .await
            .with_context(|| format!("创建日志目录失败: {}", log_dir.display()))?;
        let path = log_path(log_dir, job_id);
        let file = File::options()
            .create(true)
            .append(true)
            .open(&path)
            .await
            .with_context(|| format!("打开日志文件失败: {}", path.display()))?;

        // 密钥落盘失败不阻断构建（日志本就声明可丢），但这次执行的日志端点会因此永远
        // 404 JOB_UNKNOWN——只记错误，不 early return：构建本身不该因为"事后能不能看日志"
        // 这件辅助功能而失败。
        if let Err(err) = persist_secret(log_dir, job_id, job_secret).await {
            tracing::error!(job_id, error = %err, "落盘日志密钥失败，GET /v1/jobs/:id/logs 将对这次执行返回 404 JOB_UNKNOWN（构建本身不受影响）");
        }

        // `append(true)` 打开的文件理论上应该总是空的（job_id 不重复领第二次），但用
        // 真实文件大小初始化 `written` 而不是硬编码 0——万一将来出现"同一 job_id 重新打开
        // 日志"这种边界情况（比如 runner 重启后恢复），上限判断不会因为读不到历史大小而
        // 失真、变相多给一整个 max_bytes 的免费额度。
        let metadata = file.metadata().await.ok();
        let written = metadata.as_ref().map_or(0, std::fs::Metadata::len);
        let identity = metadata.as_ref().map_or(0, file_identity);
        let published_ns = metadata.as_ref().map_or(0, file_modified_ns);
        let generation = match advance_generation(log_dir, job_id, identity, published_ns).await {
            Ok(generation) => generation,
            Err(error) => {
                tracing::error!(job_id, error = %error, "落盘日志代际失败，使用代际 1；新 log-view 游标会在本次进程内有效");
                1
            }
        };

        let sender = registry.register(job_id, generation, identity, MtimeToken::from_nanos(published_ns), written);
        Ok(Self {
            file: Some(file),
            token_verified: false,
            job_id: job_id.to_string(),
            generation,
            file_identity: identity,
            modified_ns: MtimeToken::from_nanos(published_ns),
            generation_path: generation_path(log_dir, job_id),
            file_path: path,
            seq: 0,
            committed_live_seq: 0,
            persistence_gap: false,
            sender,
            registry,
            written,
            max_bytes,
        })
    }

    /// #62：这次执行的日志有没有触达落盘上限——`run_one` 收尾时读一次，塞进
    /// `PostJobResultRequest.executionStats.logTruncated`，让"日志被截断过"这个事实
    /// 不只留在日志文件本身那行提示里，构建结果里也能看到（不用打开日志文件才发现）。
    pub fn is_truncated(&self) -> bool {
        self.written >= self.max_bytes
    }

    /// 任务终态前显式关闭 writer fd，再读取最终 file token 并更新 watermark/sidecar。
    /// `Drop` 仍保留同步 fallback，但正常 run_one 收口必须走这里，避免 close 触发的 mtime
    /// 更新发生在 watermark 快照之后。
    pub async fn finalize(&mut self) {
        let synced = match self.file.as_mut() {
            Some(file) => match file.sync_all().await {
                Ok(()) => true,
                Err(error) => {
                    tracing::warn!(job_id = %self.job_id, error = %error, "刷新日志文件失败；这次执行的 file token 不发布 mtime（见 token_published_mtime）");
                    false
                }
            },
            None => false,
        };
        // 关闭写入 fd：实测**先 sync、再关掉这个 fd、最后 stat** 才拿到稳态 token
        // （`Drop` 与 `finalize` 必须是同一条顺序，理由见 `Drop` 的注释）。
        drop(self.file.take());
        if let Ok(metadata) = fs::metadata(&self.file_path).await {
            self.file_identity = file_identity(&metadata);
            self.modified_ns = token_published_mtime(&metadata, synced);
            self.token_verified = synced;
            self.registry.finalize_watermark_file_token(&self.job_id, self.file_identity, self.modified_ns);
            let state = GenerationState {
                generation: self.generation,
                identity: self.file_identity,
                modified_ns: self.modified_ns.nanos(),
                // 权威值：与内存水位同一个判据（`written >= max_bytes`）。
                truncated: self.is_truncated(),
            };
            if let Err(error) = persist_generation_state(self.file_path.parent().unwrap_or_else(|| Path::new(".")), &self.job_id, state).await {
                tracing::warn!(job_id = %self.job_id, error = %error, "刷新日志最终代际 sidecar 失败");
            }
        }
    }

    /// #62：`max_bytes` 只约束**落盘**这一路——SSE broadcast 和 `println!` stdout 两路永远
    /// 继续，不因为文件写够了就跟着丢数据（那两路本来就分别有自己的丢弃语义：broadcast
    /// 满了丢最老的、订阅者用 `Last-Event-ID` 补；stdout 交给 `docker logs`/宿主日志轮转
    /// 管理，不归 forge 自己管）。这么分是因为三路里只有"写文件"这一件事会无界占用 runner
    /// 本地磁盘——这才是失控构建（死循环刷屏）真正会造成事故的地方，其余两路要么有界
    /// （broadcast 固定容量的环形缓冲）要么不占持久磁盘（stdout）。
    pub async fn append(&mut self, line: &str) {
        self.append_lines_impl(&[line]).await;
    }

    /// 批量追加多行日志（高刷期排空管道时将多次写盘合并为单次系统调用，显著降低 SSE 与磁盘背压，
    /// 同时严格保持单行时间戳、`max_bytes` 截断与 `committed_live_seq` 水位语义不变）。
    pub async fn append_batch(&mut self, lines: &[String]) {
        if lines.is_empty() {
            return;
        }
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        self.append_lines_impl(&refs).await;
    }

    async fn append_lines_impl(&mut self, lines: &[&str]) {
        if lines.is_empty() {
            return;
        }
        // 🔴 **时间戳在这里加，不在上游加**（2026-09-16，team-lead 批准"`[forge]` 行也打时间戳"后
        // 改成这个形态）。`append` / `append_batch` 共用这唯一入口——落盘、SSE broadcast、
        // 历史分页、下载四条路都从这里出去，保证每一行都带 `[HH:MM:SS] ` 前缀。
        let prefix = now_timestamp_prefix();
        let mut stamped: Vec<(u64, String)> = Vec::with_capacity(lines.len());
        let mut disk_buf = Vec::new();
        let mut projected_written = self.written;
        let mut last_persisted_seq: Option<u64> = None;
        let can_persist = !self.persistence_gap && self.written < self.max_bytes && self.file.is_some();
        let mut stop_persisting = !can_persist;
        let mut reached_limit_now = false;

        for raw in lines {
            let line = format!("{prefix}{raw}");
            self.seq = self.seq.saturating_add(1);
            let seq = self.seq;

            if !stop_persisting {
                let record_len = (line.len() + 1) as u64;
                disk_buf.extend_from_slice(line.as_bytes());
                disk_buf.push(b'\n');
                projected_written = projected_written.saturating_add(record_len);
                last_persisted_seq = Some(seq);

                if projected_written >= self.max_bytes {
                    reached_limit_now = true;
                    stop_persisting = true;
                    let notice = format!(
                        "{}[forge] 日志文件已达到 {} 字节上限，后续输出不再写入本地文件（仍可通过 SSE /v1/jobs/:id/logs 或 docker logs 实时查看，构建本身不受影响）\n",
                        prefix,
                        self.max_bytes
                    );
                    disk_buf.extend_from_slice(notice.as_bytes());
                    projected_written = projected_written.saturating_add(notice.len() as u64);
                }
            }

            stamped.push((seq, line));
        }

        let mut write_failed = false;
        let mut persisted_any = false;
        if !disk_buf.is_empty()
            && let Some(file) = self.file.as_mut()
        {
            match write_visible_record(file, &disk_buf).await {
                Ok(()) => {
                    self.written = projected_written;
                    persisted_any = true;
                    if reached_limit_now {
                        tracing::warn!(
                            job_id = %self.job_id,
                            max_bytes = self.max_bytes,
                            "日志文件写入达到上限，本次执行剩余输出不再落盘"
                        );
                    }
                }
                Err(error) => {
                    write_failed = true;
                    tracing::error!(job_id = %self.job_id, error = %error, "写日志文件失败");
                }
            }
        }

        if write_failed {
            // 一次 body/LF 写入失败会在 seq→offset 映射上留下洞；后续成功记录仍可落盘，
            // 但不能把 committed_live_seq 跳过洞推进，否则 resume 会错误地声称洞可补齐。
            self.persistence_gap = true;
        }
        if persisted_any
            && !self.persistence_gap
            && let Some(persisted_seq) = last_persisted_seq
        {
            self.committed_live_seq = persisted_seq;
        }

        // 先推进已提交水位，再广播 live。订阅者因此可以安全地按水位读 snapshot，随后消费
        // receiver 中的 seq；live-only 行的 seq 会大于 committed_live_seq，不能从文件补齐。
        self.registry.update_watermark(
            &self.job_id,
            LogWatermark {
                generation: self.generation,
                file_identity: self.file_identity,
                modified_ns: self.modified_ns,
                committed_bytes: self.written,
                committed_live_seq: self.committed_live_seq,
                live_seq: self.seq,
                truncated: self.written >= self.max_bytes,
            },
        );
        for (seq, line) in stamped {
            let _ = self.sender.send(LogLine {
                seq,
                line: line.clone(),
            });
            // stdout 路：运维用 `docker logs` 或受管 `runner.log` 能看；必须忽略 I/O 错误（如满盘 ENOSPC / EPIPE），
            // 绝不能用 `println!` 在满盘时直接 panic 杀掉槽位任务或引发 `JobLog::drop` 二次 panic。
            write_stdout_mirror_line(std::io::stdout().lock(), &self.job_id, &line);
        }
    }
}

/// 向 stdout 镜像写入单条 job 日志行并安全忽略所有底层 I/O 错误（`ENOSPC`/`EPIPE` 等）。
fn write_stdout_mirror_line<W: Write>(mut writer: W, job_id: &str, line: &str) {
    let _ = writeln!(writer, "[{job_id}] {line}");
}

impl Drop for JobLog<'_> {
    fn drop(&mut self) {
        // 🔴 **没有验证过 token 的收尾，不发布 mtime。**
        //
        // 为什么不能"顺手 stat 一下就发"：本机实测（200 次紧循环）`write_all` 返回后立刻按路径
        // stat，**196/200 次拿到写入之前**的 mtime；只有「sync → 关掉写入 fd → stat」这条顺序
        // （`finalize()` 走的就是它）才拿到稳态值。而 `Drop` 拿不到同一条顺序：它不能 `.await`，
        // `tokio::fs::File::try_into_std()` 在还有 in-flight 句柄时会返回 `Err`（实测随机失败），
        // 用**另一条 fd** 去 fsync 又不能刷新这条路径的属性缓存（实测仍会落后 ~30ms）。
        //
        // 发布一个滞后 mtime 的代价是实打实的：随后**每一个**读者都会把"水位里的 mtime ≠
        // 文件的 mtime"读成"这份日志被外部改写"，于是 `load_generation` 把磁盘代际凭空推进、
        // log-view 给客户端一个假 `reset`。所以这里发布 **0＝"mtime 未知，不比较"**：
        //   · `is_external_rewrite` 把 0 当"不比较"，退化成 identity + 长度判定；
        //   · `load_generation` 的 `modified_ns == 0` 分支**不推进代际**、就地补写当时的
        //     mtime —— 第一个读者跑到这里时属性早已收敛，于是 token **自愈**且不会误判。
        // 正常终态走 `finalize()`，那条路的 token 是验证过的，`Drop` 不再覆盖它。
        if !self.token_verified
            && let Ok(metadata) = std::fs::metadata(&self.file_path)
        {
            let identity = file_identity(&metadata);
            let state = GenerationState {
                generation: self.generation,
                identity,
                modified_ns: MtimeToken::Unknown.nanos(),
                // mtime 在这条路上必须 `Unknown`（fd 没 sync 过），但**截断不是**：它由
                // `written`/`max_bytes` 两个纯计数决定，与 fsync 无关 ⇒ 这里如实落盘。
                truncated: self.is_truncated(),
            };
            if let Err(error) = persist_generation_state_sync(&self.generation_path, state) {
                tracing::warn!(job_id = %self.job_id, error = %error, "刷新日志最终代际元数据失败");
            }
            self.registry.finalize_watermark_file_token(&self.job_id, identity, MtimeToken::Unknown);
        }
        // 这次执行不会再写日志了——摘掉 sender，让所有还挂着的 SSE 订阅者读完 buffer 里
        // 剩下的消息后收到 `Closed`，据此知道该发 `done` 收尾了（见 `api/logs.rs`）。
        self.registry.finish(&self.job_id);
    }
}

/// `[HH:MM:SS] ` —— 日志行前缀的**唯一**格式定义点（2026-09-15）。
///
/// 【为什么是本地时间】这是个内部工具、团队都在同一时区操作，不追求跨时区严谨性（用户
/// 2026-09-15 明确拍板走本地时间，不做 UTC 方案）。取的是**runner 进程所在机器的**本地时间：
/// ⚠️ 容器化的 runner（runner-linux-1/2/3 那批）如果没给容器配 TZ，容器内就是 UTC，这里打出来的
/// 会是 UTC——那是部署侧的事（compose 加 `TZ`/挂 `/etc/localtime`），不是这里该猜的，所以
/// 不在这层做任何"纠正"。
///
/// 【为什么单独抽一个纯函数、还只收 h/m/s】`Local::now()` 的取值和"怎么把三个数排成
/// `[HH:MM:SS] `"是两件事：后者要能被单测钉死（否则只有把整条管道跑起来才测得到格式），
/// 而前者的返回值依赖跑测试那台机器的时区，直接断言会写出"在我这台机器上通过"的测试。
fn format_timestamp_prefix(hour: u32, minute: u32, second: u32) -> String {
    format!("[{hour:02}:{minute:02}:{second:02}] ")
}

/// `[HH:MM:SS] ` 的字节数。
///
/// **只给测试用**（`#[cfg(test)]`）：生产路径的字节记账全是动态算的（`record.len()` /
/// `notice.len()`），没有任何地方该写死这个数。它的价值在测试里——那些用"几行 = 多少字节"造
/// 落盘上限 fixture 的用例（`max_log_bytes = 两整行`），加了前缀之后必须把这段算进去，否则
/// 上限会静默变成"连一行都放不下"，fixture 的前提就没了。
///
/// ⚠️ 必须是 `#[cfg(test)]`：生产编译时没有任何使用点，挂一个 `pub(crate) const` 在那里会被
/// CI 的 `clippy -D warnings` 判成 `constant is never used`（本机实测）。
#[cfg(test)]
pub(crate) const TIMESTAMP_PREFIX_LEN: usize = "[00:00:00] ".len();

/// 行首是 `[HH:MM:SS] ` 就返回正文，否则 `None`。
///
/// **只给测试用**（生产路径只写日志、不解析自己的格式）：断言"这一行的正文是什么"时，不能把
/// 期望值写成带某个具体时刻的字符串（那是拿实现验实现，还会在秒边界偶发假红）。放在这里而不是
/// 各测试文件各写一份，是因为"前缀几字节、长什么样"只有一处定义——见上面 `TIMESTAMP_PREFIX_LEN`
/// 的同款理由。
#[cfg(test)]
pub(crate) fn strip_timestamp_prefix(line: &str) -> Option<&str> {
    let bytes = line.as_bytes();
    let stamped = bytes.len() > TIMESTAMP_PREFIX_LEN
        && bytes[0] == b'['
        && bytes[TIMESTAMP_PREFIX_LEN - 2] == b']'
        && bytes[TIMESTAMP_PREFIX_LEN - 1] == b' '
        && bytes[3] == b':'
        && bytes[6] == b':'
        && [1, 2, 4, 5, 7, 8].iter().all(|i| bytes[*i].is_ascii_digit());
    if stamped { Some(&line[TIMESTAMP_PREFIX_LEN..]) } else { None }
}

/// 当前本地时间的行前缀。
fn now_timestamp_prefix() -> String {
    let now = Local::now();
    format_timestamp_prefix(now.hour(), now.minute(), now.second())
}

/// 迁移自 legacy-remote-build/src/main.rs:465-485（已实测跑通）：逐行读 stdout/stderr 塞进
/// mpsc；读到 EOF 或对端关闭就退出。
///
/// 🔴 `[source]` 前缀（`[stdout]`/`[stderr]`）**2026-09-15 按用户要求去掉了**（原话：stdout
/// 就是原本那个可以不用显示）。`source` 参数因此只剩一个用途：**错误行**里标明是哪一路读挂了
/// ——正常行两路混在一起之后本来就分不出来，而"日志读取失败"恰恰是最需要知道这一点的场合。
/// ⚠️ 去掉它之后，**落盘文件/实时流/历史分页**三路文本里都不再有 stdout/stderr 标记；
/// 依赖那个标记做展示判断的地方（如 forge client UI 的 `log-color.ts`）已同步改为剥掉
/// 时间戳前缀后判正文。
///
/// ⚠️ **时间戳不在这里加**（2026-09-16 起）：本函数的输出是"裸正文"，时间戳由下游
/// [`JobLog::append`] 这一个写入口统一加。原因见 `append` 里那段——`[forge]` 提示行不走
/// 这条管道，两边分别加就必然有一边漏。⇒ 本函数**单独看**时，发出来的行不带任何前缀。
pub async fn forward_lines<R>(reader: R, source: &'static str, tx: mpsc::Sender<String>)
where
    R: AsyncRead + Unpin,
{
    let mut lines = BufReader::new(reader).lines();
    loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                if tx.send(line).await.is_err() {
                    break;
                }
            }
            Ok(None) => break,
            Err(error) => {
                let _ = tx.send(format!("日志读取失败（{source}）: {error}")).await;
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn temp_dir(name: &str) -> PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "forge-runner-test-logs-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// 去掉行首的 `[HH:MM:SS] `——断言"正文是什么"时用它，**不要**把期望值写成带某个具体时刻
    /// 的字符串（拿实现验实现 + 秒边界假红）。实现就是 crate 里那一份 `strip_timestamp_prefix`
    /// （`#[cfg(test)]`），这里只加一个"没前缀就红"的严格外壳。
    fn body_of_stamped(line: &str) -> &str {
        strip_timestamp_prefix(line)
            .unwrap_or_else(|| panic!("这一行必须带 `[HH:MM:SS] ` 前缀: {line:?}"))
    }

    #[tokio::test]
    async fn append_writes_file_and_broadcasts_with_1_based_seq() {
        let dir = temp_dir("append-seq");
        let registry = LogBroadcastRegistry::new();
        let mut rx = {
            let mut log = JobLog::open(&dir, "job_a", "js_secret", &registry, u64::MAX)
                .await
                .unwrap();
            let rx = registry.subscribe("job_a").unwrap();
            log.append("first").await;
            log.append("second").await;
            rx
            // `log` 在这里离开作用域，Drop 会 finish("job_a")——但 rx 已经拿到了两条消息，
            // 之后 recv() 会先吐出 buffer 里剩下的，再收到 Closed。
        };

        let first = rx.recv().await.unwrap();
        // 🔴 2026-09-16 起 `append` 是**唯一**加时间戳的地方 ⇒ broadcast 出来的行、落盘的行
        // 都带 `[HH:MM:SS] `（此前时间戳加在 `forward_lines` 里，`[forge]` 提示行则完全没有）。
        assert_eq!(first.seq, 1);
        assert_eq!(body_of_stamped(&first.line), "first", "broadcast 的一行必须带时间戳且正文不变");
        let second = rx.recv().await.unwrap();
        assert_eq!(second.seq, 2);
        assert_eq!(body_of_stamped(&second.line), "second");

        let content = tokio::fs::read_to_string(dir.join("job_a.log"))
            .await
            .unwrap();
        // 文件里**每一行**都带时间戳，且换行仍然是每行一个（不得因为加前缀而多出空行）。
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 2, "两条 append 必须正好落成两行: {content:?}");
        assert_eq!(body_of_stamped(lines[0]), "first");
        assert_eq!(body_of_stamped(lines[1]), "second");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn append_stamps_every_line_including_runner_notices() {
        // 这条钉的是 2026-09-16 team-lead 批准的那个需求："`[forge]` 行也要有时间戳"。
        // 它与测试里直接 append 的普通行走同一个入口 ⇒ 用两种输入一起验：
        //   ① 普通正文（模拟 `forward_lines` 送来的行）
        //   ② runner 自己写的 `[forge] …` 提示行（29 处调用点，全都不经 forward_lines）
        // 判据：两者**都以时间戳开头**，且 `[forge]` 标记本身仍在（客户端 `log-color.ts` 与
        // `is_forge_progress_line` 都按它判）。
        let dir = temp_dir("append-stamp");
        let registry = LogBroadcastRegistry::new();
        let mut rx = {
            let mut log = JobLog::open(&dir, "job_stamp", "js_x", &registry, u64::MAX)
                .await
                .unwrap();
            let rx = registry.subscribe("job_stamp").unwrap();
            log.append("plain body line").await;
            log.append("[forge] 计划容器已清理").await;
            rx
        };

        for (expected_body, label) in [("plain body line", "普通行"), ("[forge] 计划容器已清理", "runner 提示行")] {
            let line = rx.recv().await.unwrap().line;
            assert_eq!(body_of_stamped(&line), expected_body, "{label}的正文必须原样保留");
        }

        let content = tokio::fs::read_to_string(dir.join("job_stamp.log")).await.unwrap();
        assert!(
            content.lines().all(|l| strip_timestamp_prefix(l).is_some()),
            "落盘文件里每一行都要有时间戳: {content:?}"
        );
        assert!(content.contains("[forge] 计划容器已清理"), "提示行的 `[forge]` 标记不能被时间戳挤掉");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn drop_finishes_the_registry_entry_so_receiver_gets_closed() {
        let dir = temp_dir("drop-closes");
        let registry = LogBroadcastRegistry::new();
        let mut rx = {
            let mut log = JobLog::open(&dir, "job_b", "js_x", &registry, u64::MAX)
                .await
                .unwrap();
            // 【tokio broadcast 的订阅语义】`subscribe()` 只能看到订阅**之后**发送的消息——
            // 必须先订阅再 append，顺序反过来的话 "only line" 在这个 receiver 眼里根本
            // 不存在（不是"读不到历史"，是从语义上就没发生过），下面的断言会立刻拿到
            // `Closed` 而不是这条消息。
            let rx = registry.subscribe("job_b").unwrap();
            log.append("only line").await;
            rx
        };
        // JobLog 已经 drop（离开上面那个块的作用域）——registry 里不应该再有这个 job_id。
        assert!(
            registry.subscribe("job_b").is_none(),
            "JobLog drop 后应该已经从 registry 摘除，新订阅者应该拿不到 receiver"
        );

        // 但已经拿到的这个 rx 仍然应该能读到 drop 前发的那条消息，读完之后才是 Closed。
        let line = rx.recv().await.unwrap();
        assert_eq!(body_of_stamped(&line.line), "only line");
        let after = rx.recv().await;
        assert!(
            matches!(after, Err(broadcast::error::RecvError::Closed)),
            "drop 后 receiver 排空 buffer 应该收到 Closed，不是继续挂起"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn secret_round_trips_and_missing_job_is_none() {
        let dir = temp_dir("secret");
        let registry = LogBroadcastRegistry::new();
        assert!(load_secret(&dir, "job_never_ran").await.unwrap().is_none());

        let _log = JobLog::open(&dir, "job_c", "js_abc123", &registry, u64::MAX)
            .await
            .unwrap();
        let loaded = load_secret(&dir, "job_c").await.unwrap();
        assert_eq!(loaded.as_deref(), Some("js_abc123"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn read_from_respects_from_seq_and_missing_file_is_empty() {
        let dir = temp_dir("read-from");
        let registry = LogBroadcastRegistry::new();

        assert!(
            read_from(&dir, "job_never_ran", 1)
                .await
                .unwrap()
                .is_empty()
        );

        {
            let mut log = JobLog::open(&dir, "job_d", "js_x", &registry, u64::MAX)
                .await
                .unwrap();
            log.append("l1").await;
            log.append("l2").await;
            log.append("l3").await;
        }

        let all = read_from(&dir, "job_d", 1).await.unwrap();
        assert_eq!(all.iter().map(|l| l.seq).collect::<Vec<_>>(), vec![1, 2, 3]);

        // Last-Event-ID: 1 → 续传语义是"从 seq=2 起"（from_seq = last_event_id + 1，
        // 调用方负责这个 +1，这里只测 from_seq 本身的过滤边界）。
        let from2 = read_from(&dir, "job_d", 2).await.unwrap();
        assert_eq!(from2.iter().map(|l| l.seq).collect::<Vec<_>>(), vec![2, 3]);

        let none_left = read_from(&dir, "job_d", 100).await.unwrap();
        assert!(none_left.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn watermark_keeps_committed_bytes_separate_from_live_seq() {
        let dir = temp_dir("watermark");
        let registry = LogBroadcastRegistry::new();
        let mut log = JobLog::open(&dir, "job_watermark", "js_x", &registry, 6)
            .await
            .unwrap();

        let (mut rx, initial) = registry
            .subscribe_with_watermark("job_watermark")
            .expect("活跃 job 应同时提供 receiver 与水位");
        assert_eq!(initial.generation, 1);
        assert_eq!(initial.committed_bytes, 0);
        assert_eq!(initial.live_seq, 0);

        log.append("first").await;
        let first = rx.recv().await.unwrap();
        assert_eq!(first.seq, 1);
        let after_first = registry.watermark("job_watermark").unwrap();
        assert_eq!(after_first.live_seq, 1);
        assert_eq!(after_first.committed_live_seq, 1);
        assert!(after_first.committed_bytes >= 6);
        assert!(after_first.truncated, "恰好达到落盘上限后应标记 truncated");

        // 后续行仍会广播，但不再落盘；它的 live seq 不得伪装成文件中的第二条记录。
        log.append("second").await;
        let second = rx.recv().await.unwrap();
        assert_eq!(second.seq, 2);
        let after_second = registry.watermark("job_watermark").unwrap();
        assert_eq!(after_second.live_seq, 2);
        assert_eq!(after_second.committed_live_seq, 1);
        assert_eq!(after_second.generation, after_first.generation);

        drop(log);
        let reopened = JobLog::open(&dir, "job_watermark", "js_x", &registry, 6)
            .await
            .unwrap();
        assert_eq!(registry.watermark("job_watermark").unwrap().generation, 2);
        drop(reopened);
        let path = dir.join("job_watermark.log");
        let replaced = dir.join("job_watermark.log.replaced");
        tokio::fs::rename(&path, &replaced).await.unwrap();
        tokio::fs::write(&path, b"replacement\n").await.unwrap();
        assert_eq!(load_generation(&dir, "job_watermark").await.unwrap(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn persistence_gap_does_not_skip_committed_live_seq() {
        let dir = temp_dir("persistence-gap");
        let registry = LogBroadcastRegistry::new();
        let mut log = JobLog::open(&dir, "job_gap", "js_x", &registry, u64::MAX)
            .await
            .unwrap();
        // 确定性模拟 body/LF 写失败后的状态：后续记录可以成功落盘，但 seq→offset
        // 映射已经有洞，不能把 committed_live_seq 跳过洞推进到 2。
        log.persistence_gap = true;
        log.append("after-hole").await;
        let watermark = registry.watermark("job_gap").unwrap();
        assert_eq!(watermark.live_seq, 1);
        assert_eq!(watermark.committed_live_seq, 0);
        assert_eq!(watermark.committed_bytes, 0, "出现写洞后必须停止落盘，不能留下不可解释的物理 offset");
        drop(log);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 终态水位表**有界**，且**确实发生了淘汰**。
    ///
    /// 🔴 这条测试**只声称这两件事**，因为只有这两件是实现在结构上保证的：
    /// * 淘汰是**任意一条**——`keys().next()` 取的是迭代顺序首条，`HashMap` 既不保序、默认 hasher
    ///   还每进程随机播种 ⇒ **刚插入的那条也可能被淘汰**。"被淘汰的是最旧那条"与"刚插入的那条
    ///   一定还在"**都不是实现保证的性质**（上一版这里断言过后者，那是结构上不被保证的断言，
    ///   靠概率侥幸通过——QA 的静态推理成立，已删）。
    /// * 因此能断的只有：**表有界**（`len <= CAP`）＋**淘汰真的发生了**（插入了 `CAP+1` 条而
    ///   最终只有 `CAP` 条 ⇒ 鸽笼原理，至少一条被淘汰）。这两条都不依赖任何顺序假设。
    /// * "被淘汰 ⇒ 退回 sidecar 重建"那一半**不在本条覆盖**：由 `api/log_view.rs` 的
    ///   `retention_truncated_survives_registry_eviction` / `..._runner_restart` 覆盖
    ///   （它们显式清掉表项 / 换新 registry 之后再读，验的正是 fallback）。
    #[tokio::test]
    async fn finished_watermarks_are_bounded_after_eviction() {
        let dir = temp_dir("finished-watermark-cap");
        let registry = LogBroadcastRegistry::new();
        let inserted = FINISHED_WATERMARK_CAPACITY + 1;
        for index in 0..inserted {
            let job_id = format!("job_finished_{index}");
            let log = JobLog::open(&dir, &job_id, "secret", &registry, u64::MAX).await.unwrap();
            drop(log);
        }
        let finished_len = registry.lock().finished.len();
        assert!(finished_len <= FINISHED_WATERMARK_CAPACITY, "finished watermark 表必须有界: {finished_len}");
        // 可判定的"发生了淘汰"：插入了 inserted 条、表里只剩 CAP 条 ⇒ 至少一条被淘汰。
        // **不断言"哪一条"**——淘汰是任意的，任何"某某一定还在/一定不在"的断言都不是实现保证的。
        assert_eq!(
            finished_len,
            FINISHED_WATERMARK_CAPACITY,
            "插入 {inserted} 条后应恰好收敛到容量上限（每次超限淘汰一条）: {finished_len}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn drop_preserves_truncated_watermark_and_final_file_token() {
        let dir = temp_dir("truncated-watermark");
        let registry = LogBroadcastRegistry::new();
        {
            let mut log = JobLog::open(&dir, "job_truncated_token", "secret", &registry, 12).await.unwrap();
            log.append("line0").await;
            log.append("line1").await;
            log.finalize().await;
        }
        let watermark = registry.watermark("job_truncated_token").expect("终态应保留 watermark");
        let metadata = std::fs::metadata(dir.join("job_truncated_token.log")).unwrap();
        assert!(watermark.truncated);
        assert_eq!(watermark.committed_bytes, metadata.len());
        assert_eq!(watermark.file_identity, file_identity(&metadata));
        assert_eq!(watermark.modified_ns, MtimeToken::Known(file_modified_ns(&metadata)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 【task D1：`stored × fresh` 真值表】mtime 守卫必须**两侧对称**。
    ///
    /// 四格逐一钉住，因为**每一格对应一类不同的错法**，而只守一侧的实现（历史形态：
    /// `stored != 0 && stored != fresh`）会在其中一格上静默误判：
    /// * 两侧 Known 且不同 ⇒ 报差异（真正要检测的外部改写）；
    /// * 两侧 Known 且相同 ⇒ 不报；
    /// * `stored=Unknown` ⇒ 不报（旧 sidecar / `Drop` 落下的未验证 token）；
    /// * 🔴 `fresh=Unknown`（就是这一格）⇒ 必须不报。把它当成"一个真实但不同的时间戳"
    ///   会凭空推进代际、让所有客户端手里的 cursor 全废——而**只守 stored 那一侧**的实现
    ///   恰好在这里误判，正是这个类型要消掉的错误形态。
    ///
    /// 另外单列一条对称性断言：`differs_from` 是个对称关系，交换两侧结论必须不变。
    /// 这条不是形式主义——"只守一侧"的实现在交换后结论会翻转，这一条能独立地抓住它。
    #[test]
    fn mtime_token_differs_only_when_both_sides_are_known() {
        let cases: [(u64, u64, bool, &str); 4] = [
            (100, 200, true, "两侧都 Known 且不同 ⇒ 报差异（外部改写检测的正当来源）"),
            (100, 100, false, "两侧都 Known 且相同 ⇒ 不报差异"),
            (0, 200, false, "stored 未知 ⇒ 无从判定，不得报差异"),
            (100, 0, false, "🔴 fresh 未知（fresh=0 这一格）⇒ 不得报差异；报了就凭空推进代际"),
        ];
        for (stored, fresh, expected, why) in cases {
            assert_eq!(
                MtimeToken::from_nanos(stored).differs_from(MtimeToken::from_nanos(fresh)),
                expected,
                "stored={stored} fresh={fresh}：{why}"
            );
            assert_eq!(
                MtimeToken::from_nanos(fresh).differs_from(MtimeToken::from_nanos(stored)),
                expected,
                "differs_from 必须对称：交换 stored/fresh 后结论不得变（stored={stored} fresh={fresh}）"
            );
        }
        // 线格式与令牌的往返也必须稳：0 只能是 Unknown，非 0 只能是 Known。
        assert_eq!(MtimeToken::Unknown.nanos(), 0);
        assert_eq!(MtimeToken::from_nanos(0), MtimeToken::Unknown);
        assert_eq!(MtimeToken::from_nanos(7), MtimeToken::Known(7));
    }

    /// 缺陷回归：**不调用 `finalize()`、只靠 `Drop` 收尾**的那条路（panic/unwind，以及历史上
    /// 忘记收尾的调用方）。
    ///
    /// 那条路**不能发布 mtime**：实测只有「写这条数据的 fd 自己 sync/close 过」才拿得到稳态
    /// mtime，而 `Drop` 拿不到那条顺序（见 `token_published_mtime` 的三组实测）。发布一个滞后
    /// 值会让随后每一个读者把普通 append 读成外部改写 ⇒ `load_generation` 凭空推进代际、
    /// log-view 发假 reset。
    ///
    /// 所以这条测试钉的**不是**"mtime 写对了"，而是三条可观测的契约：
    /// ① 落盘的 token 明确写 **mtime 未知（0）**，不是随便一个值；
    /// ② 读侧 `load_generation` **不得推进代际**（推进 == 客户端手里的 cursor 全废）；
    /// ③ 读侧第一次跑完就把 token **自愈**成当时（属性早已收敛）的真实 mtime——
    ///    "不发布"不能等于"永远不知道"。
    #[tokio::test]
    async fn drop_publishes_no_mtime_and_the_first_reader_heals_it_without_bumping_the_generation() {
        let dir = temp_dir("drop-unverified-token");
        let registry = LogBroadcastRegistry::new();
        let generation_before;
        {
            let mut log = JobLog::open(&dir, "job_unverified", "secret", &registry, u64::MAX).await.unwrap();
            log.append("one").await;
            generation_before = log.generation;
            // 刻意不调用 finalize()：要验的就是 Drop 这条兜底路径。
        }
        // ① 落盘 token 必须明确是"mtime 未知"。
        let sidecar = read_generation_state(&dir, "job_unverified").await.unwrap().expect("Drop 必须落 sidecar");
        assert_eq!(sidecar.generation, generation_before);
        assert_eq!(
            sidecar.modified_ns, 0,
            "Drop 这条路没验证过 mtime，必须发布 0（＝不比较），不能发布一个可能滞后的值"
        );
        let watermark = registry.watermark("job_unverified").expect("终态必须保留 watermark");
        assert_eq!(
            watermark.modified_ns,
            MtimeToken::Unknown,
            "watermark 的 token 同样不能发布未验证的 mtime"
        );
        assert_eq!(
            watermark.committed_bytes,
            (TIMESTAMP_PREFIX_LEN + "one".len() + 1) as u64,
            "长度是 writer 的权威计数，不受 stat 滞后影响（＝时间戳前缀 + 正文 + LF）"
        );

        // ② 第一个读者不得推进代际。
        let after_first_read = load_generation(&dir, "job_unverified").await.unwrap();
        assert_eq!(after_first_read, generation_before, "mtime 未知不得被读成'文件被换过'（那会让所有旧 cursor 失效）");
        // ③ 而且它把 token 自愈成真实值。
        let settled = file_modified_ns(&std::fs::metadata(dir.join("job_unverified.log")).unwrap());
        let healed = read_generation_state(&dir, "job_unverified").await.unwrap().expect("sidecar 应当还在");
        assert_eq!(healed.modified_ns, settled, "读者应当把'未知'补成当时的真实 mtime（那时属性已收敛）");
        assert_eq!(healed.generation, generation_before);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `WatermarkView` 的不变量：一个已经在册（active 或 finished）的 job，任何时刻都必须能
    /// 读到它的水位。
    ///
    /// 🔴 **诚实边界**：这是并发压力测试，不是确定性证明——它靠在 200 次 active→finished
    /// 搬运里让读者高频取样去撞那个窗口，撞不到不等于窗口不存在。写成这样是因为"搬运是原子的"
    /// 这条不变量无法从外部确定性观测（没有可插入的接缝）。它仍然有判别力：两把锁的旧实现
    /// 在这里是一个真实的竞态窗口，而单锁实现里那个窗口**不存在**（不是"很难撞到"）。
    #[tokio::test]
    async fn registered_job_always_has_a_watermark_across_finish() {
        let dir = temp_dir("atomic-finish");
        let registry = Arc::new(LogBroadcastRegistry::new());
        drop(JobLog::open(&dir, "job_atomic", "secret", &registry, u64::MAX).await.unwrap());
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader = {
            let registry = Arc::clone(&registry);
            let stop = Arc::clone(&stop);
            tokio::task::spawn_blocking(move || {
                let mut active_observations = 0_u64;
                while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    let view = registry.view("job_atomic");
                    assert!(
                        view.watermark.is_some(),
                        "已在册的 job 在 active→finished 搬运中途被读成'没有任何水位'"
                    );
                    if view.writer_active {
                        active_observations += 1;
                    }
                }
                active_observations
            })
        };
        for _ in 0..200 {
            drop(JobLog::open(&dir, "job_atomic", "secret", &registry, u64::MAX).await.unwrap());
        }
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let active_observations = reader.await.unwrap();
        assert!(active_observations > 0, "读者一次都没观察到 writer 在册状态，说明取样没覆盖到搬运过程");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #62 核心回归测试：`max_bytes` 卡住之后，文件不再无界增长（不是"文档声称有上限、
    /// 代码里其实没有"那种落差），但 broadcast 路必须完全不受影响——一次失控构建疯狂输出
    /// 不该因为落盘停了就连实时查看也跟着断流。
    #[tokio::test]
    async fn append_stops_writing_file_past_max_bytes_but_keeps_broadcasting_and_leaves_a_notice() {
        let dir = temp_dir("max-bytes-cap");
        let registry = LogBroadcastRegistry::new();
        // 每行是 `[HH:MM:SS] ` + "lineN"（5 字节）+ 换行 ⇒ 上限取**正好 2 整行**的字节数。
        // ⚠️ 别把这两个数写死（原来是 6/12）：时间戳前缀一进来，写死的期望值会变成"上限只够
        // 半行"，于是"只有前两行落盘"这个判据静默失效（文件里会是 0 行，而断言还在找一个
        // 不同的失败原因）。用常量算出来，格式再变也依然表达同一条意图。
        let line_bytes = TIMESTAMP_PREFIX_LEN + "line0".len() + 1; // 前缀 + 正文 + LF
        // `append` 的判据是"写这一行之前 written 是否已经 >= max_bytes"（写这一行会不会
        // 推过上限不看，只看写之前）：line0/line1 写完后 written=2×line_bytes，第 3 行
        // 检查时已成立，直接跳过写文件、改成追加一次提示，之后彻底停手。
        let max_bytes: u64 = (2 * line_bytes) as u64;
        let mut rx;
        {
            let mut log = JobLog::open(&dir, "job_cap", "js_x", &registry, max_bytes)
                .await
                .unwrap();
            rx = registry.subscribe("job_cap").unwrap();
            for i in 0..10 {
                log.append(&format!("line{i}")).await;
            }
            // 10 行全部发生在 JobLog 存活期间，全部应该进了 broadcast——不受落盘上限影响。
        }

        for i in 0..10 {
            let line = rx.recv().await.unwrap();
            assert_eq!(line.seq, i as u64 + 1);
            assert_eq!(body_of_stamped(&line.line), format!("line{i}"), "broadcast 不受落盘上限影响");
        }
        assert!(
            matches!(rx.recv().await, Err(broadcast::error::RecvError::Closed)),
            "10 行读完之后 JobLog 已 drop，应该收到 Closed"
        );

        let content = tokio::fs::read_to_string(dir.join("job_cap.log"))
            .await
            .unwrap();
        let lines: Vec<&str> = content.lines().collect();
        // 只有前两整行真正落盘（"line0"/"line1"，共 12 字节，写完后 written 恰好打平
        // max_bytes），第三行检查时判定已达上限、触发提示后停止——文件里不应该出现
        // "line2"..="line9" 里的任何一行。
        assert_eq!(
            lines[..2].iter().map(|l| body_of_stamped(l)).collect::<Vec<_>>(),
            vec!["line0", "line1"],
            "只有推过上限之前的整行应该留在文件里"
        );
        assert_eq!(
            lines.len(),
            3,
            "应该正好是 2 条正常日志 + 1 条截断提示，不多不少"
        );
        assert!(
            body_of_stamped(lines[2]).contains("已达到") && lines[2].contains("上限"),
            "第三行必须是人能看懂的截断提示（且同样带时间戳），不是静默丢弃: {:?}",
            lines[2]
        );
        for i in 2..10 {
            assert!(
                !content.contains(&format!("line{i}")),
                "越过上限之后的行不应该出现在文件里: line{i}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── 行前缀（2026-09-15）──────────────────────────────────────────────
    // 这两条钉的是"日志行长什么样"。它是**跨端可见**的格式：落盘文件、SSE 实时流、历史分页
    // 读取三路共用同一份文本，forge client 的 UI（`ui-app/src/lib/log-color.ts`）与 manager
    // 管理页的日志组件（`web/src/lib/log-line.ts`）都要按它解析。改这里等于改三端的输入。

    #[test]
    fn timestamp_prefix_is_zero_padded_hh_mm_ss() {
        assert_eq!(format_timestamp_prefix(0, 0, 0), "[00:00:00] ");
        assert_eq!(format_timestamp_prefix(9, 5, 3), "[09:05:03] ");
        assert_eq!(format_timestamp_prefix(14, 32, 8), "[14:32:08] ");
        // 两位数补零是**格式的一部分**（前端按 `^\[\d{2}:\d{2}:\d{2}\] ` 拆前缀），
        // 少一位会让那一行退化成"没有时间戳"，且不报任何错。
        assert_eq!(format_timestamp_prefix(23, 59, 59).len(), "[23:59:59] ".len());

        // 顺带把**生产真正调用的那个入口**（`append` 里用的就是它）也跑一遍：只验形状，
        // 不验取值——取值依赖跑测试那台机器的时区，"是不是真的本地时间"这件事**本单测证明不了**
        // （只能靠人眼看一次真实构建日志，或端到端验收）。写成断言时区/具体时刻的测试，会得到
        // 一个"在我这台机器上通过、换台机器就红"的假防线。
        let prefix = now_timestamp_prefix();
        assert_eq!(prefix.len(), 11, "生产入口的前缀长度必须与 format_timestamp_prefix 一致: {prefix:?}");
        assert!(prefix.starts_with('[') && prefix.ends_with("] "), "形状必须是 `[HH:MM:SS] `: {prefix:?}");
        assert!(
            prefix[1..9].chars().enumerate().all(|(i, c)| if i == 2 || i == 5 { c == ':' } else { c.is_ascii_digit() }),
            "`[HH:MM:SS] ` 里除两个冒号外必须全是数字: {prefix:?}"
        );
    }

    #[tokio::test]
    async fn forward_lines_emits_bare_body_and_drops_the_source_label() {
        let (tx, mut rx) = mpsc::channel::<String>(8);
        // `&[u8]` 自身实现了 tokio 的 AsyncRead ⇒ 不必起真进程，也能走完 BufReader::lines 那条路。
        forward_lines(&b"hello\nworld\n"[..], "stdout", tx).await;

        let first = rx.recv().await.unwrap();
        let second = rx.recv().await.unwrap();
        assert!(rx.recv().await.is_none(), "两行读完就该关掉，不该多出一条");

        assert!(
            !first.contains("[stdout]") && !first.contains("[stderr]"),
            "source 标签必须不再出现在文本里（2026-09-15 用户要求）: {first:?}"
        );
        // 🔴 2026-09-16 起本函数输出**裸正文**（时间戳由 `JobLog::append` 这个唯一写入口统一加，
        // 理由见 `append` 的注释）。这条断言是那个分工的钉子：谁把时间戳加回这里，日志里就会
        // 出现两个前缀，而"两个前缀"在页面上看起来只是"多了一小段字"。
        assert_eq!(first, "hello", "forward_lines 的输出必须是裸正文（不含时间戳）: {first:?}");
        assert_eq!(second, "world", "forward_lines 的输出必须是裸正文（不含时间戳）: {second:?}");
    }

    #[tokio::test]
    async fn append_batch_persists_lines_and_enforces_max_bytes_mid_batch() {
        let dir = temp_dir("append-batch");
        let registry = LogBroadcastRegistry::new();
        // 每行带前缀约 20 字节，设上限 45 字节：前 3 行会推进到 >45B 并触发截断，第 4-6 行仅广播不落盘。
        let mut rx = {
            let mut log = JobLog::open(&dir, "job_batch", "js_secret", &registry, 45)
                .await
                .unwrap();
            let rx = registry.subscribe("job_batch").unwrap();
            let batch: Vec<String> = (1..=6).map(|i| format!("line-{i:02}")).collect();
            log.append_batch(&batch).await;

            let wm = registry.watermark("job_batch").unwrap();
            assert_eq!(wm.live_seq, 6, "广播游标应包含全部 6 行");
            assert_eq!(wm.committed_live_seq, 3, "第 3 行触达上限，落盘水位应精确停在 seq=3");
            assert!(wm.truncated);
            rx
        };

        for expected in 1..=6 {
            let msg = rx.recv().await.unwrap();
            assert_eq!(msg.seq, expected as u64);
            assert_eq!(body_of_stamped(&msg.line), format!("line-{expected:02}"));
        }

        let content = tokio::fs::read_to_string(dir.join("job_batch.log"))
            .await
            .unwrap();
        let disk_lines: Vec<&str> = content.lines().collect();
        assert_eq!(disk_lines.len(), 4, "磁盘应只有前 3 行 + 1 行截断提示: {content:?}");
        assert_eq!(body_of_stamped(disk_lines[0]), "line-01");
        assert_eq!(body_of_stamped(disk_lines[2]), "line-03");
        assert!(disk_lines[3].contains("字节上限"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Bug 2c 回归：验证 `write_stdout_mirror_line` 在底层 writer 返回 `ENOSPC` 时绝不 panic，
    /// 且在底层可写时仍保持 `[job_id] line\n` 的原格式输出。
    #[test]
    fn write_stdout_mirror_line_ignores_enospc_without_panicking() {
        struct EnospcWriter {
            writes: usize,
        }

        impl Write for EnospcWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                self.writes += 1;
                Err(std::io::Error::from_raw_os_error(libc::ENOSPC))
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::from_raw_os_error(libc::ENOSPC))
            }
        }

        let mut enospc = EnospcWriter { writes: 0 };
        write_stdout_mirror_line(&mut enospc, "job_enospc", "[12:00:00] build line");
        assert!(enospc.writes >= 1, "应实际尝试向底层 writer 输出");

        let mut ok_buf = Vec::new();
        write_stdout_mirror_line(&mut ok_buf, "job_ok", "[12:00:00] build line");
        assert_eq!(String::from_utf8(ok_buf).unwrap(), "[job_ok] [12:00:00] build line\n");
    }

    /// Bug 2c 回归：当 `JobLog` 在不可写路径（sidecar tmp 写盘失败）且 `tracing` 输出流返回 `ENOSPC`
    /// 的双重满盘场景下析构（含 panic unwind 期间析构），必须零二次 panic 并正常完成 registry 收尾。
    #[tokio::test]
    async fn job_log_drop_on_unwritable_sidecar_and_enospc_tracing_does_not_double_panic() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Clone)]
        struct EnospcMakeWriter {
            attempts: Arc<AtomicUsize>,
        }
        struct EnospcWriter {
            attempts: Arc<AtomicUsize>,
        }
        impl Write for EnospcWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                self.attempts.fetch_add(1, Ordering::SeqCst);
                Err(std::io::Error::from_raw_os_error(libc::ENOSPC))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::from_raw_os_error(libc::ENOSPC))
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for EnospcMakeWriter {
            type Writer = EnospcWriter;
            fn make_writer(&'a self) -> Self::Writer {
                EnospcWriter { attempts: Arc::clone(&self.attempts) }
            }
        }

        let dir = temp_dir("drop-enospc");
        let registry = LogBroadcastRegistry::new();
        let job_id = "job_drop_enospc";
        let log = JobLog::open(&dir, job_id, "js_secret", &registry, 1024)
            .await
            .unwrap();

        // 将 sidecar 临时目标路径占为目录，确保即便以 root 运行 `persist_generation_state_sync` 也必然失败，
        // 稳定命中 `JobLog::drop` 中的 `tracing::warn!` 路径。
        let blocking_tmp = generation_tmp_path(&dir, job_id);
        std::fs::create_dir_all(&blocking_tmp).unwrap();

        let attempts = Arc::new(AtomicUsize::new(0));
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_writer(crate::logging::IgnoreIoErrorMakeWriter::new(EnospcMakeWriter {
                attempts: Arc::clone(&attempts),
            }))
            .log_internal_errors(false)
            .finish();

        tracing::subscriber::with_default(subscriber, || {
            let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let _held_log = log;
                panic!("模拟外层首个 panic 以检验 JobLog::drop 析构期绝不二次 panic");
            }));
            assert!(unwound.is_err(), "外层 panic 应干净 unwind 而不发生 double-panic abort");
        });

        assert!(
            attempts.load(Ordering::SeqCst) >= 1,
            "JobLog::drop 应确实触发了 WARN 日志写入 ENOSPC writer"
        );
        assert!(
            !registry.view(job_id).writer_active,
            "即便 sidecar 与 tracing 双双写失败，JobLog::drop 仍必须完成 registry.finish 收尾"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
