//! 产物拉取的**字节计量 + 本地观察台 reporter**（2026-10-09 新增，设计 41 §8）。
//!
//! 形态照抄同步侧现成的 [`crate::sync::progress::SyncProgressReporter`]：1 秒 ticker +
//! 百分比变化 ≥2 才发一条 `artifact_progress`。区别只有一处，而且是刻意的——
//! **差量模式没有总数**：差量传的是 EOCD 尾窗 + 中央目录 + 变更条目 + 间隙，跟产物大小没有
//! 可比关系，这里因此在 `delta` 期间不带 `bytes_total`、也不算 ETA，band 只能显示已传字节
//! 与「差量」。给一个拿 `size` 当分母的百分比就是编数字。
//!
//! 计量口径：`received` 是**已经从网络收下并交给目标文件的 payload 字节数**（HTTP 是 chunk
//! 循环里的 `received`，Iroh 是 `CountingWriter` 的 `written`）。它不代表对端已发完，也不代表
//! sha256 已校验通过——落盘走 tmp+rename，校验在下载之后。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::cli::output::emit_local;
use crate::ide::events::{ArtifactMode, ArtifactProgressEvent, IdeEvent};

/// 采样间隔——与同步侧同值：再密只会让 band 每秒重画而看不出差别。
pub(crate) const PROGRESS_INTERVAL: Duration = Duration::from_secs(1);
/// 百分比每变化这么多就补发一条（大文件慢速下载时，1 秒一条会淹掉别的信息）。
const PROGRESS_PERCENT_STEP: u64 = 2;

/// 一条产物拉取期间共享的字节计量器。
///
/// `delta` 是**当前这一段的模式**，不是"这个产物最终走了哪条路"：差量探测失败会退回全量，
/// 那时 `begin_full` 会把模式与计数一起重置（理由见该方法的文档）。
#[derive(Debug)]
pub(crate) struct PullMeter {
    received: AtomicU64,
    /// `0` = 未知（差量模式，或还不知道总大小）——跟 `sync::ByteMeter::total` 同一约定。
    total: AtomicU64,
    delta: AtomicBool,
    started: Instant,
    /// 当前这一段的起点。差量→全量切换时重置，`throughput` 与 `eta` 都只用这一段算。
    segment_started: Mutex<Instant>,
}

impl PullMeter {
    pub(crate) fn new() -> Arc<Self> {
        let now = Instant::now();
        Arc::new(Self {
            received: AtomicU64::new(0),
            total: AtomicU64::new(0),
            delta: AtomicBool::new(false),
            started: now,
            segment_started: Mutex::new(now),
        })
    }

    /// 进入差量阶段：没有总数，只有已传字节。
    pub(crate) fn begin_delta(&self) {
        self.delta.store(true, Ordering::Relaxed);
        self.total.store(0, Ordering::Relaxed);
        self.reset_segment();
    }

    /// 进入（或退回）全量阶段：总量就是产物大小。
    ///
    /// 🔴 **计数一起清零**，不是"接着上次继续加"。差量阶段已经传掉的探测字节与全量字节没有
    /// 可比关系：不清零的话，一次"差量探测 5 MiB → 退回全量 197 MiB"的拉取会先显示一个巨大的
    /// 已传值，然后百分比从 2.5% 开始往下掉、最后停在 >100%（5+197 > 197）——那是编的。
    /// 清零后这一段的口径变成「这份全量已经下了多少」，百分比与 ETA 都成立。
    /// ⚠️ 这只影响**过程中的显示**：最终计数口径不变，仍由 `artifact_completed` 的
    /// `bytesTransferred`（= 探测字节 + 全量，允许大于产物大小）给出。
    pub(crate) fn begin_full(&self, total: u64) {
        self.delta.store(false, Ordering::Relaxed);
        self.total.store(total, Ordering::Relaxed);
        self.received.store(0, Ordering::Relaxed);
        self.reset_segment();
    }

    fn reset_segment(&self) {
        if let Ok(mut started) = self.segment_started.lock() {
            *started = Instant::now();
        }
    }

    /// 交给传输层的**共享计数器句柄**：`RunnerTransport::download_artifact` 收的是
    /// `&AtomicU64`，实现方每交付一段 payload 就 `fetch_add`。返回值与 [`Self::received`] 同源。
    pub(crate) fn counter(&self) -> &AtomicU64 {
        &self.received
    }

    pub(crate) fn received(&self) -> u64 {
        self.received.load(Ordering::Relaxed)
    }

    /// `None` = 差量（或还没确定总量）。
    pub(crate) fn total(&self) -> Option<u64> {
        match self.total.load(Ordering::Relaxed) {
            0 => None,
            total => Some(total),
        }
    }

    pub(crate) fn mode(&self) -> ArtifactMode {
        if self.delta.load(Ordering::Relaxed) {
            ArtifactMode::Delta
        } else {
            ArtifactMode::Full
        }
    }

    fn segment_elapsed(&self) -> Duration {
        self.segment_started
            .lock()
            .map(|started| started.elapsed())
            .unwrap_or_else(|_| self.started.elapsed())
    }
}

/// 进度采样任务的 RAII 句柄。drop 会停掉 reporter，不影响下载本身。
pub(crate) struct PullProgressReporter {
    handle: tokio::task::JoinHandle<()>,
}

impl PullProgressReporter {
    /// `index`/`name` 进事件正文——band 的产物段要能说清"在下哪一个产物"。
    ///
    /// ⚠️ 这里**不收 `Emitter`**（与同步侧的 `SyncProgressReporter::spawn` 不同）：同步侧还要
    /// 往人类 stdout 打一行进度，产物拉取已经有了"开始/结束各一行"的两行口径（`cli/pull.rs`
    /// 文件头那条"非 tty 降级"），再按秒插一行只会把 `forge pull` 的输出搅浑。
    /// 本 reporter 只写 file sink（`emit_local`），machine/human stdout 一个字都不加。
    pub(crate) fn spawn(job_id: String, index: u64, name: String, meter: Arc<PullMeter>) -> Self {
        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(PROGRESS_INTERVAL);
            let mut last: Option<(Instant, u64, ArtifactMode)> = None;
            loop {
                ticker.tick().await;
                let now = Instant::now();
                let received = meter.received();
                let total = meter.total();
                let mode = meter.mode();
                if !should_emit(now, received, total, mode, last.as_ref()) {
                    continue;
                }
                let event = make_event(&job_id, index, &name, &meter, received, total, mode);
                // 只进 file sink：与 sync_progress 同一条通道，禁止污染 machine stdout。
                emit_local(&IdeEvent::ArtifactProgress(event));
                last = Some((now, received, mode));
            }
        });
        Self { handle }
    }

    /// 显式停掉 ticker。**必须在发 `artifact_completed` 之前调用**：否则一次迟到的采样会在
    /// 终态事件之后把 `pull` 重新点亮（reducer 刚按终态清过它）。
    pub(crate) fn stop(self) {
        self.handle.abort();
    }
}

impl Drop for PullProgressReporter {
    fn drop(&mut self) {
        // 覆盖所有提前 return / `?` 出去的错误路径——它们不会走到 `stop()`。
        self.handle.abort();
    }
}

fn should_emit(
    now: Instant,
    received: u64,
    total: Option<u64>,
    mode: ArtifactMode,
    last: Option<&(Instant, u64, ArtifactMode)>,
) -> bool {
    // 还没有字节可说就不发：一条「已传 0 B」既没信息量，又会让 band 在真正开始之前先亮一格。
    if received == 0 {
        return false;
    }
    let Some((last_at, last_received, last_mode)) = last else {
        return true;
    };
    // 模式切换（差量 → 退回全量）立刻发一条：进程内的显示口径刚变了，等满 1 秒会让
    // band 上挂着一段"上一段的数字"讲另一件事。
    if *last_mode != mode {
        return true;
    }
    if now.duration_since(*last_at) >= PROGRESS_INTERVAL {
        return true;
    }
    match total {
        // 差量没有总数 ⇒ 没有百分比可用，只按时间节流（`percent_delta` 会恒为 0）。
        None => false,
        Some(total) => percent_delta(*last_received, received, total) >= PROGRESS_PERCENT_STEP,
    }
}

fn percent_delta(previous: u64, current: u64, total: u64) -> u64 {
    if total == 0 {
        return 0;
    }
    let before = previous.saturating_mul(100) / total;
    let after = current.saturating_mul(100) / total;
    before.abs_diff(after)
}

fn make_event(
    job_id: &str,
    index: u64,
    name: &str,
    meter: &PullMeter,
    received: u64,
    total: Option<u64>,
    mode: ArtifactMode,
) -> ArtifactProgressEvent {
    let elapsed = meter.segment_elapsed();
    let throughput = if elapsed.as_secs_f64() > 0.0 {
        received as f64 / elapsed.as_secs_f64()
    } else {
        0.0
    };
    // ETA 只在**有总数、且已经有可观样本**时给：拿开头 200 毫秒的速度外推整份产物的剩余
    // 时间，在真实网络里误差可以到几倍——那种数字比没有更糟。判据与同步侧同源（≥2 秒样本）。
    let eta_ms = match total {
        Some(total) if elapsed >= Duration::from_secs(2) && throughput > 0.0 && total >= received => {
            Some(((total - received) as f64 / throughput * 1000.0) as u64)
        }
        _ => None,
    };
    ArtifactProgressEvent {
        job_id: job_id.to_string(),
        index,
        name: name.to_string(),
        bytes_received: received,
        // 差量恒 `None`：不是"忘了填"，是这一格在差量下没有意义（见事件类型文档）。
        bytes_total: if mode == ArtifactMode::Delta { None } else { total },
        mode,
        throughput_bytes_per_second: throughput,
        eta_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meter_full(total: u64) -> Arc<PullMeter> {
        let meter = PullMeter::new();
        meter.begin_full(total);
        meter
    }

    /// 生产代码里"收到字节"这一步由传输层直接 `fetch_add` 到 `counter()` 上（trait 传的就是
    /// 那个 `&AtomicU64`）；测试用同一个入口，不额外给 `PullMeter` 开一个只有测试用的方法。
    fn feed(meter: &PullMeter, bytes: u64) {
        meter.counter().fetch_add(bytes, Ordering::Relaxed);
    }

    #[test]
    fn full_mode_reports_total_and_delta_never_does() {
        let meter = meter_full(1000);
        feed(&meter, 250);
        assert_eq!(meter.mode(), ArtifactMode::Full);
        assert_eq!(meter.total(), Some(1000));
        let event = make_event("job_x", 0, "app.apk", &meter, meter.received(), meter.total(), meter.mode());
        assert_eq!(event.bytes_received, 250);
        assert_eq!(event.bytes_total, Some(1000));

        let meter = PullMeter::new();
        meter.begin_delta();
        feed(&meter, 250);
        let event = make_event("job_x", 0, "app.apk", &meter, meter.received(), meter.total(), meter.mode());
        assert_eq!(event.mode, ArtifactMode::Delta);
        assert_eq!(
            event.bytes_total, None,
            "差量必须没有总数——有总数就会有百分比，而差量字节与产物大小不可比"
        );
        assert_eq!(event.eta_ms, None, "差量没有总数就没有 ETA");
    }

    #[test]
    fn switching_back_to_full_resets_the_counter_so_percent_never_exceeds_100() {
        let meter = PullMeter::new();
        meter.begin_delta();
        feed(&meter, 500);
        assert_eq!(meter.received(), 500);
        // 退回全量：计数清零，这一段的口径是"这份全量下了多少"。
        meter.begin_full(1000);
        assert_eq!(meter.received(), 0, "退回全量必须清掉差量阶段的探测字节");
        assert_eq!(meter.mode(), ArtifactMode::Full);
        feed(&meter, 1000);
        assert_eq!(meter.received(), 1000);
        assert!(meter.received() <= meter.total().unwrap(), "百分比不可能超过 100%");
    }

    #[test]
    fn emit_rules_mirror_sync_throttle() {
        let now = Instant::now();
        let total = Some(1000);
        // 一个字节都没有：不发。
        assert!(!should_emit(now, 0, total, ArtifactMode::Full, None));
        // 第一条有字节的采样：立刻发。
        assert!(should_emit(now, 10, total, ArtifactMode::Full, None));
        let last = (now, 10, ArtifactMode::Full);
        // 同一秒内、百分比变化 1（10→19，都还是 1%）：不发。
        assert!(!should_emit(now, 19, total, ArtifactMode::Full, Some(&last)));
        // 百分比变化到 2（10 → 30）：发。
        assert!(should_emit(now, 30, total, ArtifactMode::Full, Some(&last)));
        // 差量没有总数 ⇒ 不按百分比发，只按时间发。
        let delta_last = (now, 10, ArtifactMode::Delta);
        assert!(!should_emit(now, 900, None, ArtifactMode::Delta, Some(&delta_last)));
        assert!(should_emit(now + PROGRESS_INTERVAL, 900, None, ArtifactMode::Delta, Some(&delta_last)));
        // 模式切换立刻发：差量 → 全量那一刻不能让 band 挂着上一段的数字。
        assert!(should_emit(now, 30, total, ArtifactMode::Full, Some(&delta_last)));
    }

    #[test]
    fn eta_needs_a_usable_sample_not_just_a_total() {
        let meter = meter_full(10 * 1024 * 1024);
        feed(&meter, 1024);
        let event = make_event("job_x", 0, "app.apk", &meter, meter.received(), meter.total(), meter.mode());
        assert_eq!(
            event.eta_ms, None,
            "刚开始就外推 ETA 会给出一个误差几倍的数字，宁可没有"
        );
        assert!(event.throughput_bytes_per_second > 0.0, "速度是同段已传字节/耗时，可以立刻给");
    }
}
