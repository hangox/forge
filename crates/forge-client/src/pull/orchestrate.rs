//! #57 差量拉取的异步编排——真正发 Range 请求、串起 `apk_delta` 那些纯函数、决定"这次走
//! 差量还是退全量"。`apk_delta` 本身不碰网络，这个模块反过来**几乎不做 ZIP 格式判断**，
//! 判断逻辑都委托给 `apk_delta`，这里只管"发请求、把结果喂给纯函数、处理不确定性"。
//!
//! 观测是硬要求，不是锦上添花：退化路径设计得越完整，一个组装 bug 就越容易被永远藏起来
//! （sha256 不匹配 → 退全量 → 用户拿到正确 APK → 没人发现差量从来没真正生效过）。所以
//! 这里每一条退出路径都落一条结构化日志（`kind="apk_pull"`，跟 #46 的观测风格对齐），
//! `checksum_mismatch` 专门用 `tracing::warn!`，不能跟"没有缓存"这类正常情况混在一个级别。

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use futures_util::stream::{self, StreamExt};

use crate::network::transport::{RangeFetch, RunnerTransport};

use super::apk_delta::{self, CdRecord, EntryPlan, EocdInfo, ReuseSpan};

/// 变更条目数量或变更字节占比超过该阈值（45%）时，直接退回全量单流下载，
/// 避免小包高占比场景出现 Delta 倒挂慢于 Full。
pub const TOO_MANY_CHANGED_RATIO: f64 = 0.45;

/// Delta 并发 Range 拉取的默认并发度（与 RunnerSession::concurrent 8~64 对齐）。
const DELTA_FETCH_CONCURRENCY: usize = 8;

/// 相邻 Range 区间间隔不超过此值时自动合并为一次 Range 请求，削减多 RTT 往返损耗。
const COALESCE_MAX_GAP_BYTES: u64 = 16 * 1024;

/// 合并后单次 Range 请求最大跨度上限（4 MiB），防止单个请求帧过大造成内存峰值。
const COALESCE_MAX_SPAN_BYTES: u64 = 4 * 1024 * 1024;

/// 判断相邻闭区间是否满足合并间距与跨度上限。
fn can_coalesce_closed_range(last_start: u64, last_end: u64, next_start: u64, next_end: u64) -> bool {
    next_start <= last_end.saturating_add(1 + COALESCE_MAX_GAP_BYTES)
        && next_end.max(last_end).saturating_sub(last_start) < COALESCE_MAX_SPAN_BYTES
}

/// "这个 runner 探测到不支持 Range"的记忆窗口——避免同一个 runner 每次 pull 都白试一遍
/// 两次 Range 请求。不要太长（runner 可能升级），也不要太短（起不到省请求的作用）。
pub const RANGE_UNSUPPORTED_MEMORY: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackReason {
    /// 本地没有这个产物槽位的旧文件可比对。
    NoCache,
    /// runner 探测/实际请求判定不支持我们需要的 Range 语义。
    RangeUnsupported,
    /// 变更条目占比超过 `TOO_MANY_CHANGED_RATIO`。
    TooManyChanged,
    /// 组装完 sha256 跟 manifest 权威值对不上——**这一条永远不该发生，出现即意味着代码有
    /// bug**，调用方必须用 `tracing::warn!` 记录，不能跟其它几种"正常"的退化原因同等对待。
    ChecksumMismatch,
}

impl FallbackReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            FallbackReason::NoCache => "no_cache",
            FallbackReason::RangeUnsupported => "range_unsupported",
            FallbackReason::TooManyChanged => "too_many_changed",
            FallbackReason::ChecksumMismatch => "checksum_mismatch",
        }
    }
}

#[derive(Debug)]
pub enum DeltaOutcome {
    /// 差量成功，`assembled` 是完整的新 APK 字节（已经通过 sha256 校验），调用方负责落盘。
    Delta { assembled: Vec<u8>, bytes_transferred: u64, entries_changed: usize, entries_total: usize },
    /// 没有真的组装出可用结果，调用方应该退回全量下载路径。`entries` 是 `(changed, total)`——
    /// **2026-08-27 QA 真机复现 `checksum_mismatch`（8/8 稳定复现）排查加的字段**：这两个数字
    /// 之前只在 `Delta`（成功）时才有机会被观测到，`FullFallback` 分支（尤其
    /// `ChecksumMismatch`/`TooManyChanged`，两者都发生在 `diff_entries` 跑完之后，这两个数字
    /// 已经算出来了）完全没有暴露过——team-lead 需要这两个数字来判断"实际变更条目占比"和
    /// "组装出错的范围有多窄"，之前只能靠额外一轮实验去猜。`None` 表示退化发生在
    /// `diff_entries` 跑之前（`NoCache`/中央目录还没拿到就判 `RangeUnsupported`），这两个数字
    /// 那时候确实还不存在，不是漏填。
    ///
    /// `bytes_transferred` 是**回退前已经传输的 payload 字节数**（design/20 §5.2 item 1）——
    /// 之前 `FullFallback` 完全没有暴露这个值，调用方只能拿 `artifact.size` 冒充全量字节，而
    /// 差量探测/分片阶段（EOCD 尾窗 + 中央目录 + 若干 Range 条目 + 间隙）已经发出去的字节
    /// 会被漏掉——`fallback-full` 的 `transferredBytes` 必须 = 这些探测字节 + 全量，允许大于
    /// `originalBytes`。退化发生在发任何 Range 请求之前（`NoCache`）时这个值是 0。
    FullFallback { reason: FallbackReason, entries: Option<(usize, usize)>, bytes_transferred: u64 },
}

/// 尝试一次差量拉取。**任何一步不确定/不满足条件都直接返回 `FullFallback`，不 panic、
/// 不返回 `Err`**——`Err` 留给"发生了不该发生的基础设施错误"（比如本地文件读不出来），
/// 那种情况下调用方也应该退化成全量、而不是让整个 `forge pull` 失败，所以这个函数把
/// "退化"和"基础设施错误"都收敛成正常返回值，只有真正意外的东西才用 `Err`。
///
/// **这是唯一对外暴露的入口，负责在这一次尝试结束时落一条观测日志**——不管走哪条路径都
/// 会打（硬要求，见文件头说明），逻辑本身委托给 `try_delta_inner`（保持内部提前 return 的
/// 写法不用为了"顺便打日志"到处插日志语句，日志只在这一个出口处理）。
pub async fn try_delta(runner: &dyn RunnerTransport, job_id: &str, index: u64, old_apk_path: &Path, expected_size: u64, expected_sha256: &str, progress: Option<&std::sync::atomic::AtomicU64>) -> Result<DeltaOutcome> {
    let started = std::time::Instant::now();
    let result = try_delta_inner(runner, job_id, index, old_apk_path, expected_size, expected_sha256, progress).await;
    let duration_ms = started.elapsed().as_millis();

    match &result {
        Ok(DeltaOutcome::Delta { bytes_transferred, entries_changed, entries_total, .. }) => {
            let saved_bytes = expected_size.saturating_sub(*bytes_transferred);
            tracing::info!(
                kind = "apk_pull",
                mode = "delta",
                reason = "delta_ok",
                bytes_transferred,
                full_size = expected_size,
                bytes_saved = saved_bytes,
                entries_changed,
                entries_total,
                duration_ms,
                "APK 差量拉取成功"
            );
        }
        Ok(DeltaOutcome::FullFallback { reason: FallbackReason::ChecksumMismatch, entries, bytes_transferred }) => {
            // 硬要求：这一条必须是 WARN，且不能跟下面的正常退化用同一段代码路径——这条
            // 意味着组装真的跑完了但结果是错的，是代码 bug 的信号，不是"这次没条件用差量"
            // 那种正常情况。
            //
            // 【2026-08-27 QA 8/8 稳定复现 checksum_mismatch 排查加的字段】`entries_changed`/
            // `entries_total` 之前只在 `delta_ok` 时才打，这条最需要排查线索的分支反而什么都
            // 没有——team-lead 只能靠额外一轮实验去猜"变更条目占比"。`entries` 理论上在这个
            // 分支必然是 `Some`（`ChecksumMismatch` 只会在 `diff_entries` 跑完之后触发），但
            // 仍然用 `unwrap_or` 兜底而不是 `unwrap()`——观测代码本身出错不该导致整个
            // `forge pull` panic，这条纪律比"理论上不可能是 None"更重要。
            let (entries_changed, entries_total) = entries.unwrap_or((0, 0));
            tracing::warn!(
                kind = "apk_pull",
                mode = "full",
                reason = "checksum_mismatch",
                bytes_transferred,
                entries_changed,
                entries_total,
                duration_ms,
                "差量组装完成但 sha256 校验不过——这不是正常退化，意味着差量逻辑有 bug，已退回全量下载"
            );
        }
        Ok(DeltaOutcome::FullFallback { reason, entries, bytes_transferred }) => {
            match entries {
                Some((entries_changed, entries_total)) => {
                    tracing::info!(kind = "apk_pull", mode = "full", reason = reason.as_str(), bytes_transferred, entries_changed, entries_total, duration_ms, "本次未走差量，退回全量下载");
                }
                // diff_entries 还没跑到（NoCache / 拿中央目录之前就判 RangeUnsupported）——
                // 这两个数字那时候确实不存在，不硬凑一个 0/0 掩盖"还没算出来"这个事实。
                None => {
                    tracing::info!(kind = "apk_pull", mode = "full", reason = reason.as_str(), bytes_transferred, duration_ms, "本次未走差量，退回全量下载");
                }
            }
        }
        Err(err) => {
            // `?err`（Debug）而非 `%err`（Display）：`%err` 只打最外层 anyhow context（"下载
            // 产物分片请求失败"这一句），真实死因（connection refused / DNS / TLS……）被吞掉——
            // 这次 APK 差量在生产 100% 静默失效，就是靠读代码而不是靠这条日志才定位到的。
            // `?err` 打出 anyhow 完整 chain，下次同样的失败第一轮就能看到根因。
            tracing::warn!(kind = "apk_pull", mode = "full", reason = "infra_error", duration_ms, error = ?err, "差量拉取过程中出现基础设施错误，调用方应退回全量下载");
        }
    }

    result
}

/// `progress` 是可选的共享字节计数器（`None` = 调用方不要逐段进度）：**每一次成功拿到可信
/// 分片就累加一次**，与下面的 `bytes_transferred` 同源同口径——两处都加在"字节已被信任、
/// 会被算进本次传输量"的那一行，所以进度里的数字与最终 `bytes_transferred` 不会有第二种解释。
/// ⚠️ 它在**差量这条路径上只增不减**：退回全量时的清零由调用方（`PullMeter::begin_full`）做，
/// 因为"要不要清零、清零后百分比怎么解释"是显示口径，不是传输口径。
/// 记一笔**可信**的差量传输字节：同时进"本次尝试的累计值"与"调用方的进度计数器"。
///
/// 合成一个函数而不是在四处各写两行，是因为这两个数字**必须在每一处都同时更新**：
/// 只更新累计值 ⇒ 进度卡在旧值上不动；只更新进度 ⇒ `FullFallback` 带出的
/// `bytes_transferred`（design/20 §5.2：fallback-full 的传输量 = 探测字节 + 全量）少算。
/// 判据也统一在调用点：**只有"已经拿到可信字节"的那几行才记**——被拒/不支持的请求即使真的
/// 发出去过字节，也不可信、不该计入（与下面各行原有的注释同一条纪律）。
fn account(progress: Option<&std::sync::atomic::AtomicU64>, bytes_transferred: &mut u64, bytes: u64) {
    *bytes_transferred = bytes_transferred.saturating_add(bytes);
    if let Some(progress) = progress {
        progress.fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
    }
}

async fn try_delta_inner(runner: &dyn RunnerTransport, job_id: &str, index: u64, old_apk_path: &Path, expected_size: u64, expected_sha256: &str, progress: Option<&std::sync::atomic::AtomicU64>) -> Result<DeltaOutcome> {
    // 回退前已传输字节数的累计器——design/20 §5.2：`FullFallback` 必须带出"探测/分片阶段
    // 已经发出去的 payload 字节"，调用方才能算出 fallback-full 的真实 transferredBytes（探测
    // + 全量，可大于 originalBytes）。从 0 开始，每成功拿到一段（EOCD 尾窗/中央目录/条目/间隙）
    // 就累加，每个提前 return 的 FullFallback 都带上当时的累计值。
    let mut bytes_transferred: u64 = 0;

    if !tokio::fs::try_exists(old_apk_path).await.unwrap_or(false) {
        return Ok(DeltaOutcome::FullFallback { reason: FallbackReason::NoCache, entries: None, bytes_transferred });
    }
    if expected_size == 0 {
        return Ok(DeltaOutcome::FullFallback { reason: FallbackReason::RangeUnsupported, entries: None, bytes_transferred });
    }

    // ── ③ 先仅读取本地旧文件的 EOCD 尾窗与中央目录（零 208 MiB 整文件预读）──
    let old_path_owned = old_apk_path.to_path_buf();
    let old_cd_result = tokio::task::spawn_blocking(move || read_old_central_directory(&old_path_owned)).await??;
    let Some((old_len, old_records)) = old_cd_result else {
        return Ok(DeltaOutcome::FullFallback { reason: FallbackReason::NoCache, entries: None, bytes_transferred });
    };

    // ── ① 定位新文件的 EOCD ──────────────────────────────────────────
    let tail_window = apk_delta::EOCD_SEARCH_WINDOW.min(expected_size);
    let tail_start = expected_size - tail_window;
    let eocd_fetch = runner.fetch_artifact_range(job_id, index, tail_start, expected_size - 1).await?;
    let RangeFetch::Partial { bytes: tail_bytes, total_size } = (match eocd_fetch {
        Ok(f) => f,
        // 被拒/不支持发生在拿到可信字节之前——此时累计值仍是 0（那次请求即使真发了字节也
        // 不可信、不该计入）。
        Err(_rejected) => return Ok(DeltaOutcome::FullFallback { reason: FallbackReason::RangeUnsupported, entries: None, bytes_transferred }),
    }) else {
        return Ok(DeltaOutcome::FullFallback { reason: FallbackReason::RangeUnsupported, entries: None, bytes_transferred });
    };
    account(progress, &mut bytes_transferred, tail_bytes.len() as u64);
    let eocd: EocdInfo = match apk_delta::locate_eocd(&tail_bytes, tail_start, total_size) {
        Ok(e) => e,
        Err(_) => return Ok(DeltaOutcome::FullFallback { reason: FallbackReason::RangeUnsupported, entries: None, bytes_transferred }),
    };

    // ── ② 拿完整中央目录 ─────────────────────────────────────────────
    let cd_fetch = runner.fetch_artifact_range(job_id, index, eocd.cd_offset, eocd.cd_offset + eocd.cd_size - 1).await?;
    let RangeFetch::Partial { bytes: cd_bytes, .. } = (match cd_fetch {
        Ok(f) => f,
        Err(_) => return Ok(DeltaOutcome::FullFallback { reason: FallbackReason::RangeUnsupported, entries: None, bytes_transferred }),
    }) else {
        return Ok(DeltaOutcome::FullFallback { reason: FallbackReason::RangeUnsupported, entries: None, bytes_transferred });
    };
    account(progress, &mut bytes_transferred, cd_bytes.len() as u64);
    let new_records = match apk_delta::parse_central_directory(&cd_bytes, eocd.entry_count) {
        Ok(r) => r,
        Err(_) => return Ok(DeltaOutcome::FullFallback { reason: FallbackReason::RangeUnsupported, entries: None, bytes_transferred }),
    };

    // ── ④ diff + 条目/字节双维度 >45% 切 Full 门限 ──────────────────
    let plan = apk_delta::diff_entries(&old_records, &new_records);
    let changed = plan.iter().filter(|p| matches!(p, EntryPlan::Fetch)).count();
    let fetch_min_bytes: u64 = plan
        .iter()
        .zip(new_records.iter())
        .filter(|(p, _)| matches!(p, EntryPlan::Fetch))
        .map(|(_, r)| 30 + r.name_len_hint() as u64 + r.compressed_size as u64)
        .sum();
    let too_many_entries = new_records.is_empty() || (changed as f64 / new_records.len() as f64) > TOO_MANY_CHANGED_RATIO;
    let too_many_bytes = eocd.cd_offset > 0 && (fetch_min_bytes as f64 / eocd.cd_offset as f64) > TOO_MANY_CHANGED_RATIO;
    if too_many_entries || too_many_bytes {
        return Ok(DeltaOutcome::FullFallback { reason: FallbackReason::TooManyChanged, entries: Some((changed, new_records.len())), bytes_transferred });
    }

    // ── ⑤ 定位本地 Reuse 条目头长度并构造合并读区间 ──────────────────
    let old_by_name: std::collections::HashMap<&str, &CdRecord> = old_records.iter().map(|r| (r.name.as_str(), r)).collect();
    let mut reuse_targets = Vec::new();
    let mut fetch_targets = Vec::new();
    for (rec_idx, (plan_item, new_record)) in plan.iter().zip(new_records.iter()).enumerate() {
        match plan_item {
            EntryPlan::Reuse => {
                let old_record = *old_by_name.get(new_record.name.as_str()).expect("diff_entries 保证 Reuse 时同名条目在旧文件里存在");
                reuse_targets.push((rec_idx, new_record.local_header_offset as u64, old_record.local_header_offset as u64, old_record.compressed_size as u64, old_record.name_len_hint()));
            }
            EntryPlan::Fetch => {
                fetch_targets.push((rec_idx, new_record));
            }
        }
    }

    let old_path_reuse = old_apk_path.to_path_buf();
    let reuse_resolved = tokio::task::spawn_blocking(move || resolve_reuse_entries(&old_path_reuse, old_len, &reuse_targets)).await??;
    let Some(reuse_entries) = reuse_resolved else {
        return Ok(DeltaOutcome::FullFallback { reason: FallbackReason::NoCache, entries: Some((changed, new_records.len())), bytes_transferred });
    };

    // ── ⑤.1 合并相邻 Fetch 条目并发拉取（8 并发 + 16 KiB 空隙合并）──
    fetch_targets.sort_by_key(|(_, r)| r.local_header_offset);
    let max_entry_end = if eocd.cd_offset > 0 {
        eocd.cd_offset - 1
    } else {
        expected_size - 1
    };

    #[derive(Clone, Copy)]
    struct PlannedFetchItem {
        rec_idx: usize,
        offset: u64,
        compressed_size: u64,
    }
    struct CoalescedBatch {
        start: u64,
        end: u64,
        items: Vec<PlannedFetchItem>,
    }

    let mut fetch_batches: Vec<CoalescedBatch> = Vec::new();
    for (rec_idx, rec) in &fetch_targets {
        let offset = rec.local_header_offset as u64;
        let estimate = 30 + rec.name_len_hint() as u64 + 128 + rec.compressed_size as u64;
        let end = (offset + estimate - 1).min(max_entry_end).max(offset);
        let item = PlannedFetchItem { rec_idx: *rec_idx, offset, compressed_size: rec.compressed_size as u64 };
        if let Some(last) = fetch_batches.last_mut()
            && can_coalesce_closed_range(last.start, last.end, offset, end)
        {
            last.end = last.end.max(end);
            last.items.push(item);
        } else {
            fetch_batches.push(CoalescedBatch { start: offset, end, items: vec![item] });
        }
    }

    let batch_results = stream::iter(fetch_batches)
        .map(|batch| async move {
            let res = runner.fetch_artifact_range(job_id, index, batch.start, batch.end).await;
            (batch, res)
        })
        .buffer_unordered(DELTA_FETCH_CONCURRENCY)
        .collect::<Vec<_>>()
        .await;

    let mut fetched_chunks: Vec<(u64, Vec<u8>)> = Vec::with_capacity(batch_results.len());
    let mut fetched_map: std::collections::HashMap<usize, Vec<u8>> = std::collections::HashMap::with_capacity(fetch_targets.len());
    let mut refetch_items: Vec<(usize, u64, usize)> = Vec::new();
    let mut first_infra_err: Option<anyhow::Error> = None;
    let mut range_unsupported = false;

    for (batch, res) in batch_results {
        let bytes = match res {
            Ok(Ok(RangeFetch::Partial { bytes, .. })) => {
                account(progress, &mut bytes_transferred, bytes.len() as u64);
                bytes
            }
            Ok(Ok(RangeFetch::Unsupported)) | Ok(Err(_)) => {
                range_unsupported = true;
                continue;
            }
            Err(err) => {
                if first_infra_err.is_none() {
                    first_infra_err = Some(err);
                }
                continue;
            }
        };

        for item in batch.items {
            let rel_start = (item.offset - batch.start) as usize;
            let Some(slice) = bytes.get(rel_start..) else {
                range_unsupported = true;
                continue;
            };
            let Ok(header_size) = apk_delta::local_header_total_size(slice) else {
                range_unsupported = true;
                continue;
            };
            let needed = header_size as usize + item.compressed_size as usize;
            if slice.len() >= needed {
                fetched_map.insert(item.rec_idx, slice[..needed].to_vec());
            } else {
                refetch_items.push((item.rec_idx, item.offset, needed));
            }
        }
        fetched_chunks.push((batch.start, bytes));
    }

    if let Some(err) = first_infra_err {
        return Err(err);
    }
    if range_unsupported {
        return Ok(DeltaOutcome::FullFallback { reason: FallbackReason::RangeUnsupported, entries: Some((changed, new_records.len())), bytes_transferred });
    }

    if !refetch_items.is_empty() {
        let refetch_results = stream::iter(refetch_items)
            .map(|(rec_idx, offset, needed)| async move {
                let end = offset + needed as u64 - 1;
                let res = runner.fetch_artifact_range(job_id, index, offset, end).await;
                (rec_idx, needed, res)
            })
            .buffer_unordered(DELTA_FETCH_CONCURRENCY)
            .collect::<Vec<_>>()
            .await;

        for (rec_idx, needed, res) in refetch_results {
            match res {
                Ok(Ok(RangeFetch::Partial { bytes, .. })) => {
                    account(progress, &mut bytes_transferred, bytes.len() as u64);
                    if bytes.len() == needed {
                        fetched_map.insert(rec_idx, bytes);
                    } else {
                        range_unsupported = true;
                    }
                }
                Ok(_) => range_unsupported = true,
                Err(err) => {
                    if first_infra_err.is_none() {
                        first_infra_err = Some(err);
                    }
                }
            }
        }
        if let Some(err) = first_infra_err {
            return Err(err);
        }
        if range_unsupported {
            return Ok(DeltaOutcome::FullFallback { reason: FallbackReason::RangeUnsupported, entries: Some((changed, new_records.len())), bytes_transferred });
        }
    }

    // ── ⑤.5 算全间隙 + 内存切片复用 + 合并并发拉取剩余间隙 ──────────
    let mut entry_spans_for_gaps: Vec<(u64, u64)> = Vec::with_capacity(new_records.len());
    let mut fetched_segments: Vec<(u64, Vec<u8>)> = Vec::with_capacity(fetched_map.len());
    for (offset, _, total_len) in &reuse_entries {
        entry_spans_for_gaps.push((*offset, *total_len as u64));
    }
    for (rec_idx, rec) in fetch_targets {
        let bytes = fetched_map.remove(&rec_idx).expect("所有 Fetch 条目必已拉回");
        let len = bytes.len() as u64;
        let offset = rec.local_header_offset as u64;
        entry_spans_for_gaps.push((offset, len));
        fetched_segments.push((offset, bytes));
    }

    let gap_spans = apk_delta::find_gaps(&entry_spans_for_gaps, eocd.cd_offset);
    let mut gaps: Vec<(u64, Vec<u8>)> = Vec::with_capacity(gap_spans.len());
    let mut missing_gaps: Vec<(u64, u64)> = Vec::new();
    for (gap_start, gap_size) in gap_spans {
        let gap_end = gap_start + gap_size;
        if let Some((chunk_start, chunk_bytes)) = fetched_chunks.iter().find(|(c_start, c_bytes)| {
            *c_start <= gap_start && gap_end <= *c_start + c_bytes.len() as u64
        }) {
            let rel_s = (gap_start - *chunk_start) as usize;
            let rel_e = rel_s + gap_size as usize;
            gaps.push((gap_start, chunk_bytes[rel_s..rel_e].to_vec()));
        } else {
            missing_gaps.push((gap_start, gap_size));
        }
    }

    if !missing_gaps.is_empty() {
        missing_gaps.sort_by_key(|&(start, _)| start);
        struct GapBatch {
            start: u64,
            end: u64,
            spans: Vec<(u64, u64)>,
        }
        let mut gap_batches: Vec<GapBatch> = Vec::new();
        for (gs, glen) in missing_gaps {
            let ge = gs + glen - 1;
            if let Some(last) = gap_batches.last_mut()
                && can_coalesce_closed_range(last.start, last.end, gs, ge)
            {
                last.end = last.end.max(ge);
                last.spans.push((gs, glen));
            } else {
                gap_batches.push(GapBatch { start: gs, end: ge, spans: vec![(gs, glen)] });
            }
        }

        let gap_results = stream::iter(gap_batches)
            .map(|batch| async move {
                let res = runner.fetch_artifact_range(job_id, index, batch.start, batch.end).await;
                (batch, res)
            })
            .buffer_unordered(DELTA_FETCH_CONCURRENCY)
            .collect::<Vec<_>>()
            .await;

        for (batch, res) in gap_results {
            match res {
                Ok(Ok(RangeFetch::Partial { bytes, .. })) => {
                    account(progress, &mut bytes_transferred, bytes.len() as u64);
                    for (gs, glen) in batch.spans {
                        let rel_s = (gs - batch.start) as usize;
                        let rel_e = rel_s + glen as usize;
                        if let Some(slice) = bytes.get(rel_s..rel_e) {
                            gaps.push((gs, slice.to_vec()));
                        } else {
                            range_unsupported = true;
                        }
                    }
                }
                Ok(_) => range_unsupported = true,
                Err(err) => {
                    if first_infra_err.is_none() {
                        first_infra_err = Some(err);
                    }
                }
            }
        }
        if let Some(err) = first_infra_err {
            return Err(err);
        }
        if range_unsupported {
            return Ok(DeltaOutcome::FullFallback { reason: FallbackReason::RangeUnsupported, entries: Some((changed, new_records.len())), bytes_transferred });
        }
    }

    // ── ⑥ 合并连续 Reuse 区间并流式组装 + 边组装边算 sha256 ─────────────
    let entries_total = new_records.len();
    let reuse_spans = coalesce_reuse_spans(reuse_entries);
    let old_path_assemble = old_apk_path.to_path_buf();
    let assemble_res = tokio::task::spawn_blocking(move || -> Result<std::result::Result<(Vec<u8>, String), ()>> {
        let mut old_file = std::fs::File::open(&old_path_assemble)
            .with_context(|| format!("读取本地旧产物失败: {}", old_path_assemble.display()))?;
        let fetched_refs: Vec<(u64, &[u8])> = fetched_segments.iter().map(|(o, b)| (*o, b.as_slice())).collect();
        let gap_refs: Vec<(u64, &[u8])> = gaps.iter().map(|(o, b)| (*o, b.as_slice())).collect();
        match apk_delta::assemble_streaming_with_sha256(
            &new_records,
            expected_size,
            &reuse_spans,
            &fetched_refs,
            &gap_refs,
            &eocd.comment,
            |old_offset, dst| {
                old_file.seek(SeekFrom::Start(old_offset))?;
                old_file.read_exact(dst)?;
                Ok(())
            },
        ) {
            Ok(pair) => Ok(Ok(pair)),
            Err(_) => Ok(Err(())),
        }
    })
    .await??;

    let Ok((assembled, actual_sha256)) = assemble_res else {
        return Ok(DeltaOutcome::FullFallback { reason: FallbackReason::ChecksumMismatch, entries: Some((changed, entries_total)), bytes_transferred });
    };
    if actual_sha256 != expected_sha256 {
        return Ok(DeltaOutcome::FullFallback { reason: FallbackReason::ChecksumMismatch, entries: Some((changed, entries_total)), bytes_transferred });
    }

    Ok(DeltaOutcome::Delta { assembled, bytes_transferred, entries_changed: changed, entries_total })
}

/// 仅读旧 APK 尾窗 EOCD 与中央目录，不在 `NoCache`/`TooManyChanged` 早期退化时整读 208 MiB。
fn read_old_central_directory(old_apk_path: &Path) -> Result<Option<(u64, Vec<CdRecord>)>> {
    let mut file = std::fs::File::open(old_apk_path)
        .with_context(|| format!("打开本地旧产物失败: {}", old_apk_path.display()))?;
    let old_len = file.metadata()?.len();
    if old_len == 0 {
        return Ok(None);
    }
    let tail_window = apk_delta::EOCD_SEARCH_WINDOW.min(old_len);
    let tail_start = old_len - tail_window;
    file.seek(SeekFrom::Start(tail_start))?;
    let mut tail_bytes = vec![0u8; tail_window as usize];
    file.read_exact(&mut tail_bytes)?;

    let Ok(old_eocd) = apk_delta::locate_eocd(&tail_bytes, tail_start, old_len) else {
        return Ok(None);
    };
    let Some(cd_end) = old_eocd.cd_offset.checked_add(old_eocd.cd_size) else {
        return Ok(None);
    };
    if cd_end > old_len {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(old_eocd.cd_offset))?;
    let mut cd_bytes = vec![0u8; old_eocd.cd_size as usize];
    file.read_exact(&mut cd_bytes)?;

    match apk_delta::parse_central_directory(&cd_bytes, old_eocd.entry_count) {
        Ok(records) => Ok(Some((old_len, records))),
        Err(_) => Ok(None),
    }
}

/// 按物理位置顺序仅读各 Reuse 条目局部头信息（带 64 KiB 滑动读缓冲，避免上万次小 read syscall）。
fn resolve_reuse_entries(
    old_apk_path: &Path,
    old_len: u64,
    targets: &[(usize, u64, u64, u64, usize)],
) -> Result<Option<Vec<(u64, u64, usize)>>> {
    if targets.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let mut file = std::fs::File::open(old_apk_path)
        .with_context(|| format!("读取本地旧产物头失败: {}", old_apk_path.display()))?;

    let mut ordered = targets.to_vec();
    ordered.sort_by_key(|&(_, _, old_offset, _, _)| old_offset);

    let mut buf = Vec::new();
    let mut buf_start: u64 = 0;
    let mut out = Vec::with_capacity(ordered.len());

    for (_, new_offset, old_offset, compressed_size, name_len_hint) in ordered {
        let min_probe = (30 + name_len_hint + 128) as u64;
        if old_offset >= old_len {
            return Ok(None);
        }
        let avail_in_file = old_len - old_offset;
        let need_probe = min_probe.min(avail_in_file) as usize;
        let buf_end = buf_start + buf.len() as u64;
        if old_offset < buf_start || old_offset + (need_probe as u64) > buf_end {
            let read_len = (64 * 1024u64).max(need_probe as u64).min(avail_in_file) as usize;
            buf.resize(read_len, 0);
            file.seek(SeekFrom::Start(old_offset))?;
            file.read_exact(&mut buf)?;
            buf_start = old_offset;
        }
        let rel = (old_offset - buf_start) as usize;
        let Ok(header_size) = apk_delta::local_header_total_size(&buf[rel..]) else {
            return Ok(None);
        };
        let total = header_size as usize + compressed_size as usize;
        if old_offset + total as u64 > old_len {
            return Ok(None);
        }
        out.push((new_offset, old_offset, total));
    }
    Ok(Some(out))
}

/// 将新旧物理地址同时连续的相邻复用条目合并为大段连续拷贝，减少组装阶段 seek/read 次数。
fn coalesce_reuse_spans(mut entries: Vec<(u64, u64, usize)>) -> Vec<ReuseSpan> {
    if entries.is_empty() {
        return Vec::new();
    }
    entries.sort_by_key(|&(new_offset, _, _)| new_offset);
    let mut spans: Vec<ReuseSpan> = Vec::with_capacity(entries.len());
    for (new_offset, old_offset, len) in entries {
        if let Some(last) = spans.last_mut()
            && last.new_offset + last.len as u64 == new_offset
            && last.old_offset + last.len as u64 == old_offset
        {
            last.len += len;
        } else {
            spans.push(ReuseSpan { new_offset, old_offset, len });
        }
    }
    spans
}

/// 持久化的"这个 runner 最近探测到不支持 Range"记忆——避免每次 `forge pull` 都重新试一遍
/// 两次注定失败的 Range 请求。存在 `.forge/range-probe-cache.json`（跟 `outputs/` 同级，
/// 复用工程根，不单独引入一个全局位置）。**故意不做成"永久记住"**：runner 会升级，
/// `RANGE_UNSUPPORTED_MEMORY` 过期后重新探测一次成本很低（两次小请求）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default)]
pub struct RangeProbeCache {
    /// key 是 runner 的 `base_url`，value 是最近一次探测到"不支持"的时间戳（unix 毫秒）。
    #[serde(default)]
    unsupported_since_ms: std::collections::HashMap<String, u64>,
}

impl RangeProbeCache {
    pub async fn load(path: &Path) -> Self {
        match tokio::fs::read(path).await {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }

    pub async fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await.ok();
        }
        let bytes = serde_json::to_vec_pretty(self).context("序列化 range-probe-cache 失败")?;
        tokio::fs::write(path, bytes).await.with_context(|| format!("写入 {} 失败", path.display()))
    }

    /// `now` 显式传入而不是内部调用 `SystemTime::now()`——保持跟这个仓库其它"跟时间有关的
    /// 判断都接受外部时钟"的既有测试约定一致（比如 `sync::workspace_meta` 的
    /// `is_expired`），不为了这一个模块另起一套不可控时间的先例。
    pub fn is_recently_unsupported(&self, base_url: &str, now: SystemTime) -> bool {
        let Some(&since_ms) = self.unsupported_since_ms.get(base_url) else { return false };
        let now_ms = now.duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
        now_ms.saturating_sub(since_ms) < RANGE_UNSUPPORTED_MEMORY.as_millis() as u64
    }

    pub fn mark_unsupported(&mut self, base_url: &str, now: SystemTime) {
        let now_ms = now.duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
        self.unsupported_since_ms.insert(base_url.to_string(), now_ms);
    }

    pub fn clear(&mut self, base_url: &str) {
        self.unsupported_since_ms.remove(base_url);
    }
}

impl CdRecord {
    /// `name` 的字节长度——写在这里而不是内联 `record.name.len()`，因为 UTF-8 字符串的
    /// `.len()` 已经是字节数（不是字符数），容易被以后接手的人误当成需要额外换算，命名
    /// 成方法把这个"其实很直接"的事实钉在一个地方。
    fn name_len_hint(&self) -> usize {
        self.name.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_probe_cache_forgets_after_the_memory_window_expires() {
        let mut cache = RangeProbeCache::default();
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        cache.mark_unsupported("http://runner-a", t0);

        assert!(cache.is_recently_unsupported("http://runner-a", t0 + Duration::from_secs(10)), "刚标记过，应该还记得");
        assert!(
            !cache.is_recently_unsupported("http://runner-a", t0 + RANGE_UNSUPPORTED_MEMORY + Duration::from_secs(1)),
            "超过记忆窗口应该忘记，重新给它一次机会（runner 可能升级过了）"
        );
        assert!(!cache.is_recently_unsupported("http://runner-b", t0), "没标记过的 runner 不应该受影响");
    }

    #[test]
    fn range_probe_cache_clear_removes_the_entry() {
        let mut cache = RangeProbeCache::default();
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1);
        cache.mark_unsupported("http://runner-a", now);
        cache.clear("http://runner-a");
        assert!(!cache.is_recently_unsupported("http://runner-a", now));
    }

    // ── `try_delta` 端到端（真实 axum 服务器，不 mock 掉 HTTP 层）──────────────────

    use crate::pull::test_support::build_test_zip;
    use axum::Router;
    use axum::extract::State;
    use axum::http::HeaderMap;
    use axum::routing::get;
    use std::sync::Arc;

    /// 一个**真的实现 Range 语义**的假 artifact 端点——直接复用 runner 侧
    /// `crates/forge-runner/src/api/jobs.rs` 的 `parse_range` 逻辑会更贴近真实，但那边是
    /// 另一个 crate、没有互相依赖，这里手写一份最小实现（只服务单一 range，够测试用）。
    async fn serve_with_real_range(State(content): State<Arc<Vec<u8>>>, headers: HeaderMap) -> axum::response::Response {
        use axum::body::Body;
        use axum::http::{StatusCode, header};
        let len = content.len() as u64;
        let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
        match range.and_then(|r| r.strip_prefix("bytes=")).and_then(|spec| spec.split_once('-')) {
            Some((s, e)) if !s.is_empty() => {
                let start: u64 = s.parse().unwrap();
                let end: u64 = if e.is_empty() { len - 1 } else { e.parse::<u64>().unwrap().min(len - 1) };
                let slice = content[start as usize..=end as usize].to_vec();
                axum::response::Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"))
                    .header(header::CONTENT_LENGTH, slice.len())
                    .body(Body::from(slice))
                    .unwrap()
            }
            _ => axum::response::Response::builder().status(StatusCode::OK).body(Body::from(content.to_vec())).unwrap(),
        }
    }

    /// 一个**完全不理会 Range、永远整份返回**的假端点——模拟"runner 还没升级到支持
    /// Range"的真实场景，专门验证团队长点名的那个陷阱：client 不能把这个 200 响应错当成
    /// 一个分片使用。
    async fn serve_ignoring_range(State(content): State<Arc<Vec<u8>>>) -> Vec<u8> {
        content.to_vec()
    }

    fn temp_apk_path(name: &str) -> std::path::PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::env::temp_dir().join(format!("forge-client-test-delta-{name}-{}-{id}.apk", std::process::id()))
    }

    fn sha256_hex(data: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
    }

    /// 主路径：真的支持 Range 的 runner，旧文件在本地——应该走差量，组装出跟"新版本源文件"
    /// 完全一致（sha256 相等）的结果，且传输字节数明显小于新文件总大小。
    #[tokio::test]
    async fn try_delta_succeeds_and_transfers_far_fewer_bytes_than_full_size_when_range_is_supported() {
        // `keep.bin` 故意造得比 `EOCD_SEARCH_WINDOW`（65557 字节）大不少——定位 EOCD 那一步
        // 固定要读文件尾部一段，真实 APK 几百 MB，这段固定开销占比微不足道；但测试用的小
        // 夹具如果比这个窗口还小，"读 EOCD"这一步本身就会读到接近整个文件，让"差量应该比
        // 全量省字节"这个断言在小文件上失真——不是产品代码有问题，是测试夹具太小让固定
        // 开销失去了应有的比例，所以这里把没变的内容故意造大，让比例回到真实场景的量级。
        let keep_content: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let old = build_test_zip(&[("keep.bin", &keep_content), ("keep2.bin", b"small-unchanged"), ("change.bin", b"old-version-of-this-entry")]);
        let new = build_test_zip(&[("keep.bin", &keep_content), ("keep2.bin", b"small-unchanged"), ("change.bin", b"BRAND-NEW-version-of-this-entry-longer")]);
        let old_path = temp_apk_path("happy");
        tokio::fs::write(&old_path, &old).await.unwrap();

        let content = Arc::new(new.clone());
        let router = Router::new().route("/v1/jobs/{id}/artifacts/{index}", get(serve_with_real_range)).with_state(content);
        let base = crate::api::test_support::spawn(router).await;
        let runner = crate::api::HttpRunnerTransport::new(base, "run_test", "dev-token-1", Some("js_correct".to_string()));

        // 进度计数器与最终 `bytes_transferred` **必须逐字节相等**：两处都是"已经拿到可信字节"
        // 时才记（`account`），少记一处（EOCD 尾窗/中央目录/变更条目/间隙）这个断言就会红。
        // 没有它，"差量也在发进度"只是一句注释。
        let progress = std::sync::atomic::AtomicU64::new(0);
        let outcome = try_delta(&runner, "job1", 0, &old_path, new.len() as u64, &sha256_hex(&new), Some(&progress)).await.expect("不应该出基础设施错误");
        match outcome {
            DeltaOutcome::Delta { assembled, bytes_transferred, entries_changed, entries_total } => {
                assert_eq!(sha256_hex(&assembled), sha256_hex(&new), "组装结果必须跟真实新文件字节级一致");
                assert_eq!(entries_changed, 1);
                assert_eq!(entries_total, 3);
                assert!(bytes_transferred < new.len() as u64, "差量传输的字节数应该明显小于整个新文件（{bytes_transferred} vs {}）", new.len());
                assert!(bytes_transferred > 0, "差量也确实传了字节，进度不该是空的");
                assert_eq!(
                    progress.load(std::sync::atomic::Ordering::Relaxed),
                    bytes_transferred,
                    "差量路径的进度计数器必须与最终传输字节数一致（每个 account 点都要记）"
                );
            }
            other => panic!("期望差量成功，实际: {other:?}"),
        }

        let _ = tokio::fs::remove_file(&old_path).await;
    }

    /// **2026-08-27 真机 `checksum_mismatch` 第二个根因的核心回归测试**（team-lead 提出的
    /// 决定性验收：`0/12859 条目需重拉`——12859 个条目 CRC32+偏移全部相同、全部 `Reuse`，
    /// 组装结果 sha256 仍然对不上；真机逐字节比对定位到 7 处"条目之间"的间隙，起始字节都是
    /// 中央目录不认识的孤儿 `PK\x03\x04` 本地头，总计 9,110,799 字节，是 AGP/zipflinger
    /// 增量打包"追加写新条目、不删旧条目物理字节"留下的残留——`docs/client/07` 记录的
    /// "已知限制 #68"，量级和模式吻合，但当时判断"只有长期复用 workspace 才会撞上"不成立：
    /// 这是当前生产构建产物的常态）。
    ///
    /// 拿**同一份**内容当"旧文件"和"新文件"（真机复现用的就是这个手法：新旧完全相同，
    /// `entries_changed` 必然是 0，任何 `ChecksumMismatch` 都只能是组装逻辑本身的 bug，
    /// 不可能是"条目内容/偏移判断错了"这一类）——夹具里在两个条目之间插入一段模拟的孤儿
    /// 残留（`build_test_zip_with_gaps`），走一遍真实 HTTP Range 请求路径的 `try_delta`。
    ///
    /// **修复前**（`find_gaps` 还是旧版 `trailing_gap`，只找"最后一个条目到中央目录"这一段）
    /// 这个测试会 panic 在 `ChecksumMismatch` 分支——组装结果会把条目间的孤儿残留悄悄压掉，
    /// 产出的字节比原文件短、sha256 必然对不上。**修复后**必须 `delta_ok` 且组装结果逐字节
    /// 等于原文件（不只是 sha256 相等——sha256 相等理论上可能被哈希碰撞掩盖，直接切片比较
    /// 才是团队长点名要求的"逐字节"验收标准）。
    #[tokio::test]
    async fn try_delta_round_trips_a_file_with_an_interior_gap_when_old_and_new_are_identical() {
        use crate::pull::test_support::build_test_zip_with_gaps;

        let orphan_residue: Vec<u8> = {
            let mut b = vec![0x50, 0x4b, 0x03, 0x04]; // 孤儿本地头签名，跟真机实测样本一致。
            b.extend_from_slice(&[0xCCu8; 2000]);
            b
        };
        let entries: Vec<(&str, &[u8], &[u8])> =
            vec![("classes14.dex", b"unchanged-14", &[][..]), ("classes16.dex", b"unchanged-16", &[][..]), ("classes20.dex", b"unchanged-20", &[][..])];
        // 在下标 0（classes14.dex）之后插入孤儿残留，模拟真机那种"两个仍然有效的条目中间
        // 卡着中央目录不认识的死区"的结构；同一份字节既当旧文件也当新文件。
        let same_bytes = build_test_zip_with_gaps(&entries, &[(0, &orphan_residue)], &[]);

        let old_path = temp_apk_path("interior-gap-self-diff");
        tokio::fs::write(&old_path, &same_bytes).await.unwrap();

        let content = Arc::new(same_bytes.clone());
        let router = Router::new().route("/v1/jobs/{id}/artifacts/{index}", get(serve_with_real_range)).with_state(content);
        let base = crate::api::test_support::spawn(router).await;
        let runner = crate::api::HttpRunnerTransport::new(base, "run_test", "dev-token-1", Some("js_correct".to_string()));

        let outcome = try_delta(&runner, "job1", 0, &old_path, same_bytes.len() as u64, &sha256_hex(&same_bytes), None).await.expect("不应该出基础设施错误");

        match outcome {
            DeltaOutcome::Delta { assembled, entries_changed, entries_total, .. } => {
                assert_eq!(entries_changed, 0, "新旧完全相同，理应零条目需要重拉");
                assert_eq!(entries_total, 3);
                assert_eq!(assembled, same_bytes, "组装结果必须逐字节等于原文件——条目之间那段孤儿残留不能被悄悄压掉");
            }
            DeltaOutcome::FullFallback { reason, entries, .. } => {
                panic!(
                    "新旧完全相同（含条目间的孤儿残留）应该 delta_ok 且逐字节还原，却退化成 {reason:?}，\
                     entries={entries:?}——说明 find_gaps/assemble 没能正确处理条目之间的间隙"
                );
            }
        }

        let _ = tokio::fs::remove_file(&old_path).await;
    }

    /// **2026-08-27 真机 `checksum_mismatch` 排查的核心回归测试**（QA 复现日志：
    /// `reason="checksum_mismatch" duration_ms=71568`——71.5 秒说明差量真的跑完整了、发了很多
    /// Range 请求，不是传输层秒退；传输层是我这次之前修的，这是它之下暴露出来的第二个 bug）。
    ///
    /// **根因**：旧版 `diff_entries` 只按 CRC32（条目内容）判断"要不要复用旧文件字节"，
    /// `extract_local_entry` 复用时却把旧文件里这个条目**完整原始字节**（含 local header 的
    /// `extra` 字段）直接搬过去。但 `extra` 字段可能装着 zipalign 对齐 padding，**padding
    /// 长度/内容取决于条目的绝对物理偏移，不是内容的函数**——只要前面随便哪个条目大小变了，
    /// 这个"内容没变、CRC 相同"的条目在新文件里的物理偏移也会跟着变，打包工具为了维持对齐会
    /// 重新算 padding，新旧两次算出来的字节大概率不一样。用 `build_test_zip_with_local_extra`
    /// 构造这个场景：A 变了（会被 `Fetch`），B 内容不变（CRC 相同）但物理偏移因为 A 变了而
    /// 跟着变、local header 的 extra 字段也人为给了不同字节（模拟 zipalign 重新对齐的结果）。
    ///
    /// **在修复 `diff_entries` 之前**（只比较 CRC32），这个测试会 panic 在
    /// `DeltaOutcome::FullFallback { reason: ChecksumMismatch }` 分支——已经用这个分支验证过
    /// 确实复现了 bug（见 commit 历史），现在 `diff_entries` 加了偏移校验之后，B 会被正确判成
    /// `Fetch`（不再假装能安全复用），组装结果应该重新变得逐字节正确。
    #[tokio::test]
    async fn try_delta_produces_correct_bytes_when_a_same_content_entrys_offset_shifted_due_to_an_earlier_entry_changing_size() {
        use crate::pull::test_support::build_test_zip_with_local_extra;

        // 前面垫 5 个内容和物理偏移都完全不变的条目（`keep0..keep4`）——纯粹是为了不让
        // "A、B 两个都要 Fetch"把变更占比推过 `TOO_MANY_CHANGED_RATIO`（50%）触发
        // `TooManyChanged` 退化，跟测试要验证的东西（偏移校验本身）无关。7 个条目里 2 个
        // 变更，28.6%，在阈值以内。
        let keep: Vec<(&str, &[u8], &[u8])> =
            (0..5).map(|i| (["keep0.bin", "keep1.bin", "keep2.bin", "keep3.bin", "keep4.bin"][i], &b"unchanged"[..], &[][..])).collect();

        let mut old_entries = keep.clone();
        old_entries.push(("A.bin", b"old-value-for-A", &[0xAA, 0xAA, 0xAA, 0xAA]));
        old_entries.push(("B.bin", b"same-content-B", &[0x11, 0x11, 0x11, 0x11]));
        let old = build_test_zip_with_local_extra(&old_entries, &[]);

        // B 的内容（因此 crc32）跟 old 完全一样。但它的 local header extra 字段跟 old 不一样
        // （0x22 vs 0x11）——模拟 A 的大小变化导致 B 的物理偏移变了、zipalign 重新对齐后算出了
        // 不同的 padding。修复前：diff_entries 只看 crc32，会误判 B 可以 `Reuse`，进而把 old 里
        // 已经过时的 extra 字段字节搬进组装结果，产出跟真实新文件不一致。修复后：物理偏移不同
        // 直接判 `Fetch`，B 从新文件现拉，字节一定正确。
        let mut new_entries = keep;
        new_entries.push(("A.bin", b"NEW-value-for-A-different-length", &[0xBB, 0xBB, 0xBB, 0xBB]));
        new_entries.push(("B.bin", b"same-content-B", &[0x22, 0x22, 0x22, 0x22]));
        let new = build_test_zip_with_local_extra(&new_entries, &[]);

        let old_path = temp_apk_path("stale-extra-field");
        tokio::fs::write(&old_path, &old).await.unwrap();

        let content = Arc::new(new.clone());
        let router = Router::new().route("/v1/jobs/{id}/artifacts/{index}", get(serve_with_real_range)).with_state(content);
        let base = crate::api::test_support::spawn(router).await;
        let runner = crate::api::HttpRunnerTransport::new(base, "run_test", "dev-token-1", Some("js_correct".to_string()));

        let outcome = try_delta(&runner, "job1", 0, &old_path, new.len() as u64, &sha256_hex(&new), None).await.expect("不应该出基础设施错误");

        match outcome {
            DeltaOutcome::Delta { assembled, entries_changed, entries_total, .. } => {
                assert_eq!(sha256_hex(&assembled), sha256_hex(&new), "组装结果必须跟真实新文件字节级一致");
                assert_eq!(entries_changed, 2, "A 内容变了要 Fetch，B 内容没变但物理偏移变了、也必须 Fetch（不能假装能安全复用旧字节）");
                assert_eq!(entries_total, 7);
            }
            DeltaOutcome::FullFallback { reason, .. } => {
                panic!(
                    "diff_entries 的偏移校验应该已经把 B 判成 Fetch、从新文件现拉正确字节，不应该再退化成 \
                     {reason:?}——如果这里失败，说明偏移校验没生效或者拉取逻辑本身还有别的问题"
                );
            }
        }

        let _ = tokio::fs::remove_file(&old_path).await;
    }

    /// **核心陷阱测试**：runner 完全不支持 Range、对任何请求都整份返回 `200`。必须被识别成
    /// `FullFallback(RangeUnsupported)`，**绝不能把这个整份响应错当成分片、拼出一个损坏的
    /// "组装结果"**——这正是团队长点名要求专门测的场景。
    #[tokio::test]
    async fn try_delta_falls_back_cleanly_when_runner_ignores_range_and_always_returns_full_body() {
        let old = build_test_zip(&[("a.bin", b"old-a"), ("b.bin", b"old-b")]);
        let new = build_test_zip(&[("a.bin", b"old-a"), ("b.bin", b"NEW-b-content")]);
        let old_path = temp_apk_path("trap");
        tokio::fs::write(&old_path, &old).await.unwrap();

        let content = Arc::new(new.clone());
        let router = Router::new().route("/v1/jobs/{id}/artifacts/{index}", get(serve_ignoring_range)).with_state(content);
        let base = crate::api::test_support::spawn(router).await;
        let runner = crate::api::HttpRunnerTransport::new(base, "run_test", "dev-token-1", Some("js_correct".to_string()));

        let outcome = try_delta(&runner, "job1", 0, &old_path, new.len() as u64, &sha256_hex(&new), None).await.expect("不应该出基础设施错误");
        match outcome {
            DeltaOutcome::FullFallback { reason: FallbackReason::RangeUnsupported, .. } => {}
            other => panic!("runner 忽略 Range 时必须干净退化成 FullFallback(RangeUnsupported)，实际: {other:?}"),
        }

        let _ = tokio::fs::remove_file(&old_path).await;
    }

    /// 没有本地旧文件——应该在发出任何网络请求之前就判定 `NoCache`（用一个会直接 panic 的
    /// handler 断言"根本没被调用"，而不仅仅是断言最终结果，这样如果以后有人改坏了"先查缓存
    /// 再决定要不要发请求"这个顺序，测试能第一时间抓到）。
    async fn panic_if_called() -> axum::http::StatusCode {
        panic!("不应该发出任何请求：本地根本没有旧文件可比对")
    }

    #[tokio::test]
    async fn try_delta_returns_no_cache_without_making_any_network_request_when_old_file_is_missing() {
        let router = Router::new().route("/v1/jobs/{id}/artifacts/{index}", get(panic_if_called));
        let base = crate::api::test_support::spawn(router).await;
        let runner = crate::api::HttpRunnerTransport::new(base, "run_test", "dev-token-1", Some("js_correct".to_string()));
        let missing_path = temp_apk_path("missing");

        let outcome = try_delta(&runner, "job1", 0, &missing_path, 1000, "irrelevant", None).await.expect("不应该出基础设施错误");
        assert!(matches!(outcome, DeltaOutcome::FullFallback { reason: FallbackReason::NoCache, .. }));
    }

    /// `expected_sha256` 故意传一个错的——即使 Range 全程正常、组装本身也没报错，最后一道
    /// sha256 兜底必须拦下来，判 `ChecksumMismatch`，不能把一个跟权威值对不上的产物交出去。
    #[tokio::test]
    async fn try_delta_falls_back_when_final_sha256_does_not_match_expected() {
        let old = build_test_zip(&[("a.bin", b"same")]);
        let new = build_test_zip(&[("a.bin", b"same")]); // 内容故意完全相同，构造一个"本该是 delta_ok"的场景
        let old_path = temp_apk_path("badsha");
        tokio::fs::write(&old_path, &old).await.unwrap();

        let content = Arc::new(new.clone());
        let router = Router::new().route("/v1/jobs/{id}/artifacts/{index}", get(serve_with_real_range)).with_state(content);
        let base = crate::api::test_support::spawn(router).await;
        let runner = crate::api::HttpRunnerTransport::new(base, "run_test", "dev-token-1", Some("js_correct".to_string()));

        let outcome = try_delta(&runner, "job1", 0, &old_path, new.len() as u64, "0000000000000000000000000000000000000000000000000000000000000000", None).await.expect("不应该出基础设施错误");
        assert!(matches!(outcome, DeltaOutcome::FullFallback { reason: FallbackReason::ChecksumMismatch, .. }));

        let _ = tokio::fs::remove_file(&old_path).await;
    }

    /// 反证测试（1B chunk 篡改退回 Full）：传入真实合法 `expected_sha256`，服务端正常响应 Range 但在某个变更条目分片里篡改 1 个字节（保持长度不变），
    /// 组装流式 sha256 必须捕获校验不匹配并退回 `ChecksumMismatch`（绝不能交出被篡改文件）。
    #[tokio::test]
    async fn try_delta_falls_back_to_checksum_mismatch_when_one_byte_in_fetched_chunk_is_tampered() {
        let keep_content: Vec<u8> = (0..180_000u32).map(|i| (i % 251) as u8).collect();
        let old = build_test_zip(&[("keep0.bin", &keep_content), ("keep1.bin", b"keep1"), ("change.bin", b"old-value-payload")]);
        let new = build_test_zip(&[("keep0.bin", &keep_content), ("keep1.bin", b"keep1"), ("change.bin", b"NEW-value-payload-12345")]);
        let expected_sha = sha256_hex(&new);

        let info = apk_delta::locate_eocd(&new, 0, new.len() as u64).unwrap();
        let records = apk_delta::parse_central_directory(&new[info.cd_offset as usize..(info.cd_offset + info.cd_size) as usize], info.entry_count).unwrap();
        let change_offset = records[2].local_header_offset as u64;
        // 篡改变更条目数据区内的 1 个字节（长度严格不变）。
        let mut tampered_new = new.clone();
        tampered_new[(change_offset + 45) as usize] ^= 0x01;

        let old_path = temp_apk_path("1b-tamper");
        tokio::fs::write(&old_path, &old).await.unwrap();

        let content = Arc::new(tampered_new);
        let router = Router::new().route("/v1/jobs/{id}/artifacts/{index}", get(serve_with_real_range)).with_state(content);
        let base = crate::api::test_support::spawn(router).await;
        let runner = crate::api::HttpRunnerTransport::new(base, "run_test", "dev-token-1", Some("js_correct".to_string()));

        let outcome = try_delta(&runner, "job1", 0, &old_path, new.len() as u64, &expected_sha, None)
            .await
            .expect("篡改校验失败应收敛为 FullFallback 而非 Err");
        match outcome {
            DeltaOutcome::FullFallback { reason: FallbackReason::ChecksumMismatch, bytes_transferred, .. } => {
                assert!(bytes_transferred > 0, "退回前真实传输过探测和条目字节");
            }
            other => panic!("1B chunk 篡改必须触发 ChecksumMismatch 退回 Full，实际: {other:?}"),
        }

        let _ = tokio::fs::remove_file(&old_path).await;
    }

    /// 反证测试（条目占比 >45% 切 Full）：100 个条目中改动 46 个（46% > 45%），即便每条极小，也必须直接切回 `TooManyChanged`，
    /// 且拿到中央目录后不得发出任何条目 Range 请求。
    #[tokio::test]
    async fn try_delta_falls_back_when_changed_entry_ratio_exceeds_45_percent() {
        let old_entries: Vec<(String, Vec<u8>)> = (0..100).map(|i| (format!("f_{i:03}.txt"), format!("val_{i:03}").into_bytes())).collect();
        let mut new_entries = old_entries.clone();
        for (i, entry) in new_entries.iter_mut().enumerate().skip(54) {
            entry.1 = format!("NEW_{i:03}_x").into_bytes();
        }
        let old_refs: Vec<(&str, &[u8])> = old_entries.iter().map(|(k, v)| (k.as_str(), v.as_slice())).collect();
        let new_refs: Vec<(&str, &[u8])> = new_entries.iter().map(|(k, v)| (k.as_str(), v.as_slice())).collect();
        let old = build_test_zip(&old_refs);
        let new = build_test_zip(&new_refs);

        let old_path = temp_apk_path("ratio-46pct");
        tokio::fs::write(&old_path, &old).await.unwrap();

        let request_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count_clone = Arc::clone(&request_count);
        let content = Arc::new(new.clone());
        let router = Router::new().route(
            "/v1/jobs/{id}/artifacts/{index}",
            get(move |headers: HeaderMap| {
                let c = Arc::clone(&content);
                let cnt = Arc::clone(&count_clone);
                async move {
                    cnt.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    serve_with_real_range(State(c), headers).await
                }
            }),
        );
        let base = crate::api::test_support::spawn(router).await;
        let runner = crate::api::HttpRunnerTransport::new(base, "run_test", "dev-token-1", Some("js_correct".to_string()));

        let outcome = try_delta(&runner, "job1", 0, &old_path, new.len() as u64, &sha256_hex(&new), None)
            .await
            .expect("不应返回 Err");
        match outcome {
            DeltaOutcome::FullFallback { reason: FallbackReason::TooManyChanged, entries: Some((46, 100)), .. } => {}
            other => panic!("46% 条目变更必须切回 TooManyChanged，实际: {other:?}"),
        }
        assert_eq!(request_count.load(std::sync::atomic::Ordering::SeqCst), 2, "只应发 EOCD + CD 两次探测请求，不得发任何条目 Range 请求");

        let _ = tokio::fs::remove_file(&old_path).await;
    }

    /// 反证测试（字节占比 >45% 切 Full）：10 个条目仅改 1 个（10% 条目占比），但该大条目占数据区体积 >45%，同样必须切回 `TooManyChanged`。
    #[tokio::test]
    async fn try_delta_falls_back_when_changed_byte_ratio_exceeds_45_percent_even_with_few_entries() {
        let big_old = vec![0x11u8; 150_000];
        let big_new = vec![0x22u8; 150_000];
        let mut old_items: Vec<(String, Vec<u8>)> = (0..9).map(|i| (format!("small_{i}.bin"), vec![i as u8; 1_000])).collect();
        let mut new_items = old_items.clone();
        old_items.push(("classes.dex".into(), big_old));
        new_items.push(("classes.dex".into(), big_new));

        let old_refs: Vec<(&str, &[u8])> = old_items.iter().map(|(k, v)| (k.as_str(), v.as_slice())).collect();
        let new_refs: Vec<(&str, &[u8])> = new_items.iter().map(|(k, v)| (k.as_str(), v.as_slice())).collect();
        let old = build_test_zip(&old_refs);
        let new = build_test_zip(&new_refs);
        let _ = &mut old_items;

        let old_path = temp_apk_path("byte-ratio-gt45");
        tokio::fs::write(&old_path, &old).await.unwrap();

        let request_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count_clone = Arc::clone(&request_count);
        let content = Arc::new(new.clone());
        let router = Router::new().route(
            "/v1/jobs/{id}/artifacts/{index}",
            get(move |headers: HeaderMap| {
                let c = Arc::clone(&content);
                let cnt = Arc::clone(&count_clone);
                async move {
                    cnt.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    serve_with_real_range(State(c), headers).await
                }
            }),
        );
        let base = crate::api::test_support::spawn(router).await;
        let runner = crate::api::HttpRunnerTransport::new(base, "run_test", "dev-token-1", Some("js_correct".to_string()));

        let outcome = try_delta(&runner, "job1", 0, &old_path, new.len() as u64, &sha256_hex(&new), None)
            .await
            .expect("不应返回 Err");
        match outcome {
            DeltaOutcome::FullFallback { reason: FallbackReason::TooManyChanged, entries: Some((1, 10)), .. } => {}
            other => panic!("体积占比 >45% 即使条目占比仅 10% 也必须切回 TooManyChanged，实际: {other:?}"),
        }
        assert_eq!(request_count.load(std::sync::atomic::Ordering::SeqCst), 2, "只应发 EOCD + CD 两次探测请求，不得发任何条目 Range 请求");

        let _ = tokio::fs::remove_file(&old_path).await;
    }

    /// 反证测试：Range 合并 + 8 并发拉取在真实多间隔条目的 APK 上显著压缩请求数并真实并发在飞。
    #[tokio::test]
    async fn try_delta_coalesces_adjacent_ranges_and_fetches_disjoint_ranges_concurrently() {
        // 构造：前 40 个未变大条目（把改动比例压到 <= 25% 且总大小较大），紧接被 30KB 隔开的 4 组相邻改动条目（每组 2 个）。
        let mut old_items: Vec<(String, Vec<u8>)> = Vec::new();
        let mut new_items: Vec<(String, Vec<u8>)> = Vec::new();
        let big_keep = vec![0xAAu8; 30_000];
        for i in 0..32 {
            old_items.push((format!("res_{i:02}.bin"), big_keep.clone()));
            new_items.push((format!("res_{i:02}.bin"), big_keep.clone()));
            // 每隔 6 个大未变条目放一组紧邻的 2 个改动条目，组间相隔 >180KB（大于 COALESCE_MAX_GAP_BYTES），组内间距 0B（必合并）。
            if i % 8 == 7 {
                old_items.push((format!("chg_{i}_a.bin"), b"old-a".to_vec()));
                old_items.push((format!("chg_{i}_b.bin"), b"old-b".to_vec()));
                new_items.push((format!("chg_{i}_a.bin"), b"NEW-a".to_vec()));
                new_items.push((format!("chg_{i}_b.bin"), b"NEW-b".to_vec()));
            }
        }
        let old_refs: Vec<(&str, &[u8])> = old_items.iter().map(|(k, v)| (k.as_str(), v.as_slice())).collect();
        let new_refs: Vec<(&str, &[u8])> = new_items.iter().map(|(k, v)| (k.as_str(), v.as_slice())).collect();
        let old = build_test_zip(&old_refs);
        let new = build_test_zip(&new_refs);
        let expected_sha = sha256_hex(&new);

        let old_path = temp_apk_path("coalesce-concurrent");
        tokio::fs::write(&old_path, &old).await.unwrap();

        let in_flight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let max_in_flight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let total_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let in_flight_c = Arc::clone(&in_flight);
        let max_in_flight_c = Arc::clone(&max_in_flight);
        let total_requests_c = Arc::clone(&total_requests);
        let content = Arc::new(new.clone());

        let router = Router::new().route(
            "/v1/jobs/{id}/artifacts/{index}",
            get(move |headers: HeaderMap| {
                let c = Arc::clone(&content);
                let cur = Arc::clone(&in_flight_c);
                let max_f = Arc::clone(&max_in_flight_c);
                let tot = Arc::clone(&total_requests_c);
                async move {
                    tot.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let prev = cur.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    max_f.fetch_max(prev + 1, std::sync::atomic::Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    let resp = serve_with_real_range(State(c), headers).await;
                    cur.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                    resp
                }
            }),
        );
        let base = crate::api::test_support::spawn(router).await;
        let runner = crate::api::HttpRunnerTransport::new(base, "run_test", "dev-token-1", Some("js_correct".to_string()));

        let outcome = try_delta(&runner, "job1", 0, &old_path, new.len() as u64, &expected_sha, None)
            .await
            .expect("不应返回 Err");
        match outcome {
            DeltaOutcome::Delta { assembled, entries_changed, entries_total, .. } => {
                assert_eq!(entries_changed, 8);
                assert_eq!(entries_total, 40);
                assert_eq!(assembled, new, "并发+合并组装必须与真实新文件逐字节相等");
            }
            other => panic!("期望 delta_ok，实际: {other:?}"),
        }

        // 8 个变动条目原本需要 2(EOCD+CD) + 8 = 10 次请求；合并 4 组每组 2 条后只需 2 + 4 = 6 次！
        let reqs = total_requests.load(std::sync::atomic::Ordering::SeqCst);
        let peak_concurrency = max_in_flight.load(std::sync::atomic::Ordering::SeqCst);
        assert!(reqs < 10, "相邻条目合并后总请求数应 < 10，实际={reqs}");
        assert!(peak_concurrency >= 2, "离散条目 Range 请求必须真实并发在飞，实际峰值并发={peak_concurrency}");

        let _ = tokio::fs::remove_file(&old_path).await;
    }
}
