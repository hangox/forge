//! 同步进度的本地字节计量与观察台 reporter。
//!
//! `ByteMeter` 只记录 client 从磁盘读出并交给传输层的字节数；它不代表对端已经收到
//! 或应用。`CountingReader` 是读侧唯一的计数包装，供 Iroh 的 File 请求路径使用。
//! `SyncProgressReporter` 把计量器投影到本地 file sink 与人类可读日志，不进入 machine stdout。

use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::io::{AsyncRead, ReadBuf};

use crate::cli::output::{Emitter, emit_local};
use crate::ide::events::{IdeEvent, SyncProgressEvent};
use crate::ide::file_sink::append_build_log_line_live;

pub(crate) const PROGRESS_INTERVAL: Duration = Duration::from_secs(1);
const PREPARING_EVENT_DELAY: Duration = Duration::from_secs(5);
const LOG_INTERVAL: Duration = Duration::from_secs(5);
pub(crate) const MIN_PROGRESS_BYTES: u64 = 1024 * 1024;
const PROGRESS_PERCENT_STEP: u64 = 2;
const LOG_PERCENT_STEP: u64 = 10;

/// 同步阶段。phase 由 reporter 根据 meter 的当前事实推导，不单独持久化状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SyncPhase {
    Preparing,
    Transferring,
    Applying,
}

/// 同步期间共享的字节计量器。
///
/// `sent` 的语义是“已经从本地文件读出、交给传输层的字节数”，不是 runner ACK、落盘或
/// 应用完成的字节数。`total == 0` 表示仍处于准备阶段，传输总量尚未设置。
#[derive(Debug)]
pub struct ByteMeter {
    sent: AtomicU64,
    total: AtomicU64,
    preparation_expected: AtomicBool,
    progress_expected: AtomicBool,
    transfer_active: AtomicBool,
    started: Instant,
    xfer_started: Mutex<Option<Instant>>,
}

impl ByteMeter {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            sent: AtomicU64::new(0),
            total: AtomicU64::new(0),
            preparation_expected: AtomicBool::new(false),
            progress_expected: AtomicBool::new(false),
            transfer_active: AtomicBool::new(false),
            started: Instant::now(),
            xfer_started: Mutex::new(None),
        })
    }

    pub(crate) fn sent(&self) -> u64 {
        self.sent.load(Ordering::Relaxed)
    }

    pub(crate) fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    pub(crate) fn phase(&self, sent: u64, total: u64) -> SyncPhase {
        if self.transfer_active.load(Ordering::Relaxed) && total > 0 && sent >= total {
            SyncPhase::Applying
        } else if self.transfer_active.load(Ordering::Relaxed) && total > 0 {
            SyncPhase::Transferring
        } else {
            SyncPhase::Preparing
        }
    }

    pub(crate) fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// 标记当前同步有一个尚未形成 File body 的准备阶段。no-op 同步不会设置它。
    pub(crate) fn set_preparation_expected(&self, expected: bool) {
        self.preparation_expected.store(expected, Ordering::Relaxed);
    }

    pub(crate) fn progress_expected(&self) -> bool {
        self.progress_expected.load(Ordering::Relaxed)
    }

    pub(crate) fn preparation_expected(&self) -> bool {
        self.preparation_expected.load(Ordering::Relaxed)
    }

    /// 新请求开始读 body。`set_total` 只在 Iroh File 读循环开始前调用。
    pub(crate) fn set_total(&self, total: u64) {
        self.total.store(total, Ordering::Relaxed);
        self.preparation_expected.store(false, Ordering::Relaxed);
        self.progress_expected.store(total >= MIN_PROGRESS_BYTES, Ordering::Relaxed);
        self.transfer_active.store(total > 0, Ordering::Relaxed);
        if total > 0
            && let Ok(mut started) = self.xfer_started.lock()
            && started.is_none()
        {
            *started = Some(Instant::now());
        }
    }

    /// retry 前清除当前 attempt 的读数和传输起点；total 保留，下一次 set_total 会重用它。
    pub(crate) fn reset_sent(&self) {
        self.sent.store(0, Ordering::Relaxed);
        self.transfer_active.store(false, Ordering::Relaxed);
        if let Ok(mut started) = self.xfer_started.lock() {
            *started = None;
        }
    }

    /// 请求 future 返回后清除当前传输，避免下一次本地打包/回退工作继续显示 applying。
    pub(crate) fn finish_transfer(&self) {
        self.transfer_active.store(false, Ordering::Relaxed);
        self.preparation_expected.store(false, Ordering::Relaxed);
        self.progress_expected.store(false, Ordering::Relaxed);
        if let Ok(mut started) = self.xfer_started.lock() {
            *started = None;
        }
    }

    pub(crate) fn add_sent(&self, bytes: u64) {
        self.sent.fetch_add(bytes, Ordering::Relaxed);
    }

    pub(crate) fn transfer_elapsed(&self) -> Option<Duration> {
        self.xfer_started.lock().ok().and_then(|started| started.map(|at| at.elapsed()))
    }
}

/// 统计 `AsyncRead` 实际成功填入 `ReadBuf` 的字节数。
#[derive(Debug)]
pub(crate) struct CountingReader<R> {
    inner: R,
    meter: Option<Arc<ByteMeter>>,
}

impl<R> CountingReader<R> {
    pub(crate) fn new(inner: R, meter: Option<Arc<ByteMeter>>) -> Self {
        Self { inner, meter }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for CountingReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let poll = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &poll {
            let bytes = buf.filled().len().saturating_sub(before);
            if let Some(meter) = &self.meter {
                meter.add_sent(bytes as u64);
            }
        }
        poll
    }
}

/// 进度采样任务的 RAII 句柄。drop 会停止 reporter，不会影响同步 future 本身。
pub(crate) struct SyncProgressReporter {
    handle: tokio::task::JoinHandle<()>,
}

impl SyncProgressReporter {
    pub(crate) fn spawn(emitter: Emitter, job_id: String, meter: Arc<ByteMeter>) -> Self {
        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(PROGRESS_INTERVAL);
            let mut last_event: Option<(Instant, u64, SyncPhase)> = None;
            let mut last_log: Option<(Instant, u64)> = Some((Instant::now(), 0));
            loop {
                ticker.tick().await;
                let now = Instant::now();
                let sent = meter.sent();
                let total = meter.total();
                let phase = meter.phase(sent, total);

                if should_emit_event(now, meter.elapsed(), meter.preparation_expected(), meter.progress_expected(), sent, total, phase, last_event.as_ref()) {
                    let event = make_event(&job_id, &meter, sent, total, phase);
                    emit_local(&IdeEvent::SyncProgress(event));
                    last_event = Some((now, sent, phase));
                }
                if should_emit_log(now, meter.preparation_expected(), meter.progress_expected(), sent, total, phase, last_log.as_ref()) {
                    let line = format_progress_line(&meter, sent, total, phase);
                    emitter.human_stdout(&line);
                    // 实时路径：这一行就发生在"此刻"，用本机时刻打戳。
                    append_build_log_line_live(&line);
                    last_log = Some((now, sent));
                }
            }
        });
        Self { handle }
    }
}

impl Drop for SyncProgressReporter {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

// 8 个参数都是一次"要不要发事件"判定的真实输入（时间、阶段、字节数、上一次发送状态），
// 拆成 struct 只是把同样的字段换个地方写，不减少调用方要准备的东西。
#[allow(clippy::too_many_arguments)]
fn should_emit_event(
    now: Instant,
    elapsed: Duration,
    preparation_expected: bool,
    progress_expected: bool,
    sent: u64,
    total: u64,
    phase: SyncPhase,
    last: Option<&(Instant, u64, SyncPhase)>,
) -> bool {
    if total == 0 {
        return preparation_expected && elapsed >= PREPARING_EVENT_DELAY;
    }
    if !progress_expected || total < MIN_PROGRESS_BYTES {
        return false;
    }
    let Some((last_at, last_sent, last_phase)) = last else {
        return true;
    };
    if *last_phase != phase {
        return true;
    }
    now.duration_since(*last_at) >= PROGRESS_INTERVAL || percent_delta(*last_sent, sent, total) >= PROGRESS_PERCENT_STEP
}

fn should_emit_log(now: Instant, preparation_expected: bool, progress_expected: bool, sent: u64, total: u64, phase: SyncPhase, last: Option<&(Instant, u64)>) -> bool {
    let Some((last_at, last_sent)) = last else {
        return false;
    };
    if phase == SyncPhase::Preparing {
        return preparation_expected && now.duration_since(*last_at) >= LOG_INTERVAL;
    }
    if !preparation_expected && !progress_expected {
        return false;
    }
    if !preparation_expected && progress_expected && phase != SyncPhase::Transferring {
        return now.duration_since(*last_at) >= LOG_INTERVAL;
    }
    if now.duration_since(*last_at) >= LOG_INTERVAL {
        return true;
    }
    total > 0 && percent_delta(*last_sent, sent, total) >= LOG_PERCENT_STEP
}

fn percent_delta(previous: u64, current: u64, total: u64) -> u64 {
    if total == 0 {
        return 0;
    }
    let before = previous.saturating_mul(100) / total;
    let after = current.saturating_mul(100) / total;
    before.abs_diff(after)
}

fn make_event(job_id: &str, meter: &ByteMeter, sent: u64, total: u64, phase: SyncPhase) -> SyncProgressEvent {
    let transfer_elapsed = meter.transfer_elapsed();
    let throughput = transfer_elapsed
        .filter(|elapsed| elapsed.as_secs_f64() > 0.0)
        .map(|elapsed| sent as f64 / elapsed.as_secs_f64())
        .unwrap_or(0.0);
    let eta_ms = if phase == SyncPhase::Transferring && sent >= 1024 * 1024 {
        transfer_elapsed.filter(|elapsed| *elapsed >= Duration::from_secs(2)).and_then(|_| {
            (throughput > 0.0 && total >= sent).then(|| ((total - sent) as f64 / throughput * 1000.0) as u64)
        })
    } else {
        None
    };
    SyncProgressEvent {
        job_id: job_id.to_string(),
        phase: match phase {
            SyncPhase::Preparing => "preparing",
            SyncPhase::Transferring => "transferring",
            SyncPhase::Applying => "applying",
        }
        .to_string(),
        mode: None,
        bytes_sent: sent,
        bytes_total: total,
        elapsed_ms: meter.elapsed().as_millis() as u64,
        throughput_bytes_per_second: if transfer_elapsed.is_some() { throughput } else { 0.0 },
        eta_ms,
    }
}

fn format_progress_line(meter: &ByteMeter, sent: u64, total: u64, phase: SyncPhase) -> String {
    let elapsed = format_duration(meter.elapsed());
    match phase {
        SyncPhase::Preparing => format!("… 正在准备同步，已用 {elapsed}"),
        SyncPhase::Transferring => {
            let pct = sent.saturating_mul(100).checked_div(total).unwrap_or(0);
            let speed = meter
                .transfer_elapsed()
                .filter(|d| d.as_secs_f64() > 0.0)
                .map(|d| sent as f64 / d.as_secs_f64())
                .unwrap_or(0.0);
            format!("… 同步传输 {pct}%（{} / {}，{}），已用 {elapsed}", format_bytes(sent), format_bytes(total), format_speed(speed),)
        }
        SyncPhase::Applying => format!("… 同步数据已发送，等待 runner 落盘，已用 {elapsed}"),
    }
}

fn format_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds < 60 {
        format!("{seconds}s")
    } else {
        format!("{}分{}秒", seconds / 60, seconds % 60)
    }
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 { format!("{}B", bytes) } else { format!("{value:.1}{}", UNITS[unit]) }
}

fn format_speed(bytes_per_second: f64) -> String {
    if !bytes_per_second.is_finite() || bytes_per_second <= 0.0 {
        return "—".to_string();
    }
    format_bytes(bytes_per_second as u64) + "/s"
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn counting_reader_counts_actual_bytes_read() {
        let meter = ByteMeter::new();
        let mut reader = CountingReader::new(&b"abcdef"[..], Some(meter.clone()));
        let mut output = Vec::new();
        reader.read_to_end(&mut output).await.unwrap();

        assert_eq!(output, b"abcdef");
        assert_eq!(meter.sent(), 6);
        assert_eq!(meter.total(), 0);
        assert_eq!(meter.phase(meter.sent(), meter.total()), SyncPhase::Preparing);
    }

    #[tokio::test]
    async fn counting_reader_without_meter_preserves_reads() {
        let mut reader = CountingReader::new(&b"abcdef"[..], None);
        let mut output = Vec::new();
        reader.read_to_end(&mut output).await.unwrap();
        assert_eq!(output, b"abcdef");
    }

    #[tokio::test]
    async fn meter_can_reset_and_change_phase() {
        let meter = ByteMeter::new();
        meter.add_sent(80);
        meter.set_total(100);
        meter.reset_sent();

        assert_eq!(meter.sent(), 0);
        assert_eq!(meter.total(), 100);
        assert_eq!(meter.phase(meter.sent(), meter.total()), SyncPhase::Preparing);
        meter.set_total(100);
        assert_eq!(meter.phase(meter.sent(), meter.total()), SyncPhase::Transferring);
    }

    #[test]
    fn preparing_without_transfer_does_not_emit_progress() {
        let now = Instant::now();
        let meter = ByteMeter::new();
        assert!(!should_emit_event(now, Duration::from_secs(10), meter.preparation_expected(), meter.progress_expected(), 0, 0, SyncPhase::Preparing, None));
        meter.set_preparation_expected(true);
        meter.set_total(MIN_PROGRESS_BYTES);
        meter.finish_transfer();
        assert!(!should_emit_event(now, Duration::from_secs(10), meter.preparation_expected(), meter.progress_expected(), meter.sent(), meter.total(), meter.phase(meter.sent(), meter.total()), None));
    }

    #[test]
    fn fake_zero_sampler_does_not_satisfy_progress_event_data() {
        let meter = ByteMeter::new();
        meter.set_preparation_expected(true);
        meter.set_total(2 * MIN_PROGRESS_BYTES);
        meter.add_sent(MIN_PROGRESS_BYTES);
        let event = make_event("job", &meter, meter.sent(), meter.total(), SyncPhase::Transferring);
        assert_eq!(event.bytes_sent, MIN_PROGRESS_BYTES, "采样器必须读取 meter.sent，固定 0 的假实现应失败");
        assert!(event.throughput_bytes_per_second >= 0.0);
    }
}
