//! 日志历史的有界 reader。
//!
//! 这里故意不依赖 `forge-proto`：历史页的 wire 字段由 manager/schema 统一定义，runner
//! 只提供两个 transport-neutral 能力：
//!
//! 1. `read_page` 从 EOF（或历史游标）反向读取，磁盘扫描和返回内容都受行数/字节双限；
//! 2. `SequentialLogReader` 给旧 SSE 逐行回放，保持旧端“全文回放”的语义，但不再先把
//!    整个文件读成 `Vec`。
//!
//! 历史游标只表示“下一个更老的 byte offset”，不把物理行号冒充实时 seq。文件里的截断
//! 提示、未落盘的 live 行、以及同一 job 重新打开时的 append 都会让两者不再等价；新接口
//! 应使用 `HistoryCursor` 与 live seq 两套独立游标。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use tokio::fs::File;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, BufReader, Lines, SeekFrom};

/// 反向扫描的固定块大小。长行不会因为寻找上一个换行符而无限扩大内存或扫描预算。
const REVERSE_SCAN_BLOCK_BYTES: usize = 64 * 1024;

/// 页面硬上限。manager 可以使用更小的产品默认值，但 runner 不接受绕过有界 reader 的超大请求。
pub const MAX_HISTORY_LINES: usize = 5_000;
pub const MAX_HISTORY_BYTES: usize = 4 * 1024 * 1024;

/// UTF-8 最小完整 code point 的保守下限。产品默认远大于这个值；拒绝更小的预算是为了
/// 避免一个 4 字节字符在每一页都只能返回空片段、游标无法前进。
const MIN_HISTORY_BYTES: usize = 4;

pub fn file_identity(metadata: &std::fs::Metadata) -> u64 {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageLimits {
    pub max_lines: usize,
    /// 只计算返回正文的 UTF-8 字节，不把换行和 JSON/SSE framing 算入这里。
    pub max_bytes: usize,
}

impl PageLimits {
    pub const fn new(max_lines: usize, max_bytes: usize) -> Self {
        Self {
            max_lines,
            max_bytes,
        }
    }

    fn validate(self) -> Result<()> {
        if self.max_lines == 0 {
            bail!("日志页 max_lines 必须大于 0");
        }
        if self.max_bytes < MIN_HISTORY_BYTES {
            bail!("日志页 max_bytes 必须至少为 {MIN_HISTORY_BYTES}，以保证 UTF-8 游标能前进");
        }
        if self.max_lines > MAX_HISTORY_LINES {
            bail!("日志页 max_lines 超过 runner 上限 {MAX_HISTORY_LINES}");
        }
        if self.max_bytes > MAX_HISTORY_BYTES {
            bail!("日志页 max_bytes 超过 runner 上限 {MAX_HISTORY_BYTES}");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryCursor {
    /// 日志文件代际。文件替换或重新注册后，旧游标必须 reset，不能静默解释成新文件的 offset。
    pub generation: u64,
    /// 下一个更老记录的边界；这个 offset 本身不再属于下一页。
    pub byte_offset: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryRecord {
    pub text: String,
    /// 返回片段在文件中的起点（不含 CRLF 的换行字节）。
    pub start_offset: u64,
    /// 返回片段在文件中的终点（exclusive；不含 CRLF 的 `\r\n`）。
    pub end_offset: u64,
    /// 该记录前面还有同一超长行的字节，完整正文应通过 raw download 获取。
    pub truncated_prefix: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReadStats {
    /// reader 从文件实际读入用户态 buffer 的字节数；用于防止“看似只返回尾部，实际扫描全文”。
    pub bytes_read: u64,
    pub read_calls: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryPage {
    pub generation: u64,
    pub records: Vec<HistoryRecord>,
    pub before: Option<HistoryCursor>,
    pub has_more_before: bool,
    /// 本次读取所依据的已提交文件水位。writer 协调层应传入完整记录水位，而不是瞬时 file size。
    pub committed_end: u64,
    pub stats: ReadStats,
}

/// 逐行 reader：旧 SSE 仍然回放全文，但每次只保留当前一行。
pub struct SequentialLogReader {
    lines: Lines<BufReader<File>>,
    next_seq: u64,
    from_seq: u64,
}

impl SequentialLogReader {
    pub(crate) async fn next_line(&mut self) -> Result<Option<(u64, String)>> {
        loop {
            let Some(line) = self.lines.next_line().await.context("读取日志行失败")? else {
                return Ok(None);
            };
            let seq = self.next_seq;
            self.next_seq = self.next_seq.saturating_add(1);
            if seq >= self.from_seq {
                return Ok(Some((seq, line)));
            }
        }
    }
}

/// 打开旧 SSE 的顺序 reader。缺失文件返回 `Ok(None)`，保持历史 `read_from` 的“暂无日志”语义。
pub async fn open_sequential(
    path: impl Into<PathBuf>,
    from_seq: u64,
) -> Result<Option<SequentialLogReader>> {
    let path = path.into();
    let file = match File::open(&path).await {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| format!("打开日志文件失败: {}", path.display()));
        }
    };
    Ok(Some(SequentialLogReader {
        lines: BufReader::new(file).lines(),
        next_seq: 1,
        from_seq: from_seq.max(1),
    }))
}

/// 读取一个 EOF/历史游标页面。
///
/// `committed_end` 由 writer 协调层提供，必须是“正文与换行均已成功写入”的完整记录水位。
/// 静态旧文件可传 `metadata().len()`；follow 快照不能把正在两次 `write_all` 之间的瞬时
/// 文件长度当成水位。
#[allow(dead_code)]
pub async fn read_page(
    path: impl AsRef<Path>,
    generation: u64,
    before: Option<HistoryCursor>,
    committed_end: u64,
    limits: PageLimits,
) -> Result<HistoryPage> {
    read_page_with_identity(path, generation, before, committed_end, limits, None).await
}

pub async fn read_page_with_identity(
    path: impl AsRef<Path>,
    generation: u64,
    before: Option<HistoryCursor>,
    committed_end: u64,
    limits: PageLimits,
    expected_identity: Option<u64>,
) -> Result<HistoryPage> {
    limits.validate()?;
    if let Some(cursor) = before {
        if cursor.generation != generation {
            bail!(
                "日志历史游标代际不匹配：cursor={} current={generation}",
                cursor.generation
            );
        }
        if cursor.byte_offset > committed_end {
            bail!(
                "日志历史游标超出已提交水位：offset={} committed_end={committed_end}",
                cursor.byte_offset
            );
        }
    }

    let path = path.as_ref();
    let scanner_file = File::open(path)
        .await
        .with_context(|| format!("打开日志扫描文件失败: {}", path.display()))?;
    let metadata = scanner_file.metadata().await.context("读取日志文件元数据失败")?;
    let metadata_len = metadata.len();
    if let Some(expected_identity) = expected_identity
        && expected_identity != 0
        && file_identity(&metadata) != expected_identity
    {
        bail!("日志文件 identity 已变化，要求 reset");
    }
    // ⚠️ **已知、未修的暴露面（2026-09-14 实测记档，不要误读成"这里没问题"）**：
    // 本机 APFS 上 `stat` 报的 **size 会滞后于刚写完的写入**——紧循环里实测 200/200 次在
    // `write_all` 返回后立刻按路径 stat 拿到写入**之前**的长度（写 6 字节读到 3），而同一时刻的
    // `read` **不受影响**（100/100 读满 6 字节，滞后的是 vnode 属性缓存不是 I/O），文件未关闭时
    // 会自己收敛（avg 1.5ms / max 2.6ms；`fsync` 或 `close` 之后 stat 立刻正确，各 20/20）。
    //
    // ⇒ 下面这条 `committed_end > metadata_len` 在"刚 append 完就来读"这一格**理论上**可能
    // 误报（把一次正常读变成假的 `history_unavailable` reset）。**但本轮没能把它复现到这一层**：
    // 直接构造那一格（写完后不 sync 不关闭、立刻读页）时 stat 已经是正确值（0/1 次滞后），
    // 对本条加"等属性收敛"的守卫后也**没有任何测试能变红**，所以**没有加**——一条我无法演示
    // 它拦住了什么的守卫，与"为想象中的缺陷加防线"没有区别。
    //
    // 🔴 真正的缺陷在**调用方**那一侧，且已复现并修掉：log-view 曾经用
    // `min(watermark.committed_bytes, 刚 stat 到的长度)` 当快照边界，于是这个滞后值**把边界
    // 切短**、快照少给若干行，而 `lastSeq` 仍报 writer 的水位 ⇒ live 流按 seq 去重把它们吞掉
    // ⇒ **静默丢行**（见 `api/log_view.rs` 里 `committed_end` 那段注释与
    // `follow_handshake_publishes_one_replayable_watermark_across_all_events`）。
    // 谁哪天把这条 bail 真的复现出来了，判据是：**先证明它会在这一层误报，再加收敛等待**。
    if committed_end > metadata_len {
        bail!("日志已提交水位超过文件大小：committed_end={committed_end} file_len={metadata_len}");
    }

    let boundary = before
        .map(|cursor| cursor.byte_offset)
        .unwrap_or(committed_end);
    if boundary == 0 {
        return Ok(HistoryPage {
            generation,
            records: Vec::new(),
            before: None,
            has_more_before: false,
            committed_end,
            stats: ReadStats::default(),
        });
    }

    let data_file = scanner_file.try_clone().await.context("克隆日志数据文件句柄失败")?;
    let mut scanner = ReverseScanner::new(scanner_file, boundary);
    let mut data = CountedFile::new(data_file);
    let mut boundary = boundary;
    let mut remaining_bytes = limits.max_bytes;
    let mut records_reversed = Vec::with_capacity(limits.max_lines.min(64));

    while records_reversed.len() < limits.max_lines && boundary > 0 && remaining_bytes > 0 {
        let search_limit = remaining_bytes.saturating_add(3) as u64;
        let previous_lf = scanner.find_previous_lf(search_limit).await?;
        let Some(previous_lf) = previous_lf.position else {
            let record_start = scanner.position();
            if previous_lf.reached_start {
                // 没有换行符，整个剩余前缀是一个合法的“无末尾换行”记录。
                let record =
                    read_record(&mut data, record_start, boundary, false, remaining_bytes).await?;
                records_reversed.push(record);
            } else {
                // 在固定扫描预算内没有找到换行符：这是超长行片段。游标推进到 UTF-8
                // 安全片段起点，下一页可以继续读取更老的片段，绝不为了找换行倒扫整行。
                let record =
                    read_record(&mut data, record_start, boundary, false, remaining_bytes).await?;
                records_reversed.push(record);
            }
            break;
        };

        if previous_lf + 1 < boundary {
            // boundary 后面是一个没有末尾换行的当前记录（文件尾部或历史 cursor 前的片段）。
            let record =
                read_record(&mut data, previous_lf + 1, boundary, false, remaining_bytes).await?;
            remaining_bytes = remaining_bytes.saturating_sub(record.text.len());
            boundary = previous_lf;
            records_reversed.push(record);
            continue;
        }

        // boundary 紧跟在 LF 后面：这个 LF 是上一条记录的 terminator，不能凭空制造一个
        // 额外的空行。继续在它之前找上一条 LF。
        let previous_previous = scanner.find_previous_lf(search_limit).await?;
        let record_start = previous_previous
            .position
            .map(|position| position + 1)
            .unwrap_or(0);
        let record =
            read_record(&mut data, record_start, previous_lf, true, remaining_bytes).await?;
        remaining_bytes = remaining_bytes.saturating_sub(record.text.len());
        boundary = previous_previous.position.unwrap_or(0);
        records_reversed.push(record);
        if previous_previous.position.is_none() {
            break;
        }
    }

    records_reversed.reverse();
    let before_offset = records_reversed.first().map(|record| record.start_offset);
    let has_more_before = before_offset.is_some_and(|offset| offset > 0);
    let before = before_offset
        .filter(|offset| *offset > 0)
        .map(|byte_offset| HistoryCursor {
            generation,
            byte_offset,
        });

    let mut stats = scanner.stats();
    let data_stats = data.stats();
    stats.bytes_read = stats.bytes_read.saturating_add(data_stats.bytes_read);
    stats.read_calls = stats.read_calls.saturating_add(data_stats.read_calls);

    Ok(HistoryPage {
        generation,
        records: records_reversed,
        before,
        has_more_before,
        committed_end,
        stats,
    })
}

#[derive(Debug, Clone, Copy)]
struct PreviousLf {
    position: Option<u64>,
    reached_start: bool,
}

struct ReverseScanner {
    file: File,
    position: u64,
    buffer: Vec<u8>,
    buffer_start: u64,
    index: usize,
    stats: ReadStats,
}

impl ReverseScanner {
    fn new(file: File, end: u64) -> Self {
        Self {
            file,
            position: end,
            buffer: Vec::new(),
            buffer_start: end,
            index: 0,
            stats: ReadStats::default(),
        }
    }

    fn position(&self) -> u64 {
        self.position
    }

    fn stats(&self) -> ReadStats {
        self.stats
    }

    async fn next_byte(&mut self) -> Result<Option<(u64, u8)>> {
        if self.index == 0 {
            if self.position == 0 {
                return Ok(None);
            }
            let read_start = self
                .position
                .saturating_sub(REVERSE_SCAN_BLOCK_BYTES as u64);
            let read_len = (self.position - read_start) as usize;
            self.file
                .seek(SeekFrom::Start(read_start))
                .await
                .context("日志反向扫描 seek 失败")?;
            self.buffer.resize(read_len, 0);
            self.file
                .read_exact(&mut self.buffer)
                .await
                .context("日志反向扫描 read 失败")?;
            self.stats.bytes_read = self.stats.bytes_read.saturating_add(read_len as u64);
            self.stats.read_calls = self.stats.read_calls.saturating_add(1);
            self.buffer_start = read_start;
            self.index = read_len;
            self.position = read_start;
        }
        self.index -= 1;
        let offset = self.buffer_start + self.index as u64;
        Ok(Some((offset, self.buffer[self.index])))
    }

    async fn find_previous_lf(&mut self, max_scan: u64) -> Result<PreviousLf> {
        let mut scanned = 0_u64;
        while scanned < max_scan {
            let Some((position, byte)) = self.next_byte().await? else {
                return Ok(PreviousLf {
                    position: None,
                    reached_start: true,
                });
            };
            scanned += 1;
            if byte == b'\n' {
                return Ok(PreviousLf {
                    position: Some(position),
                    reached_start: false,
                });
            }
        }
        Ok(PreviousLf {
            position: None,
            reached_start: self.position == 0,
        })
    }
}

struct CountedFile {
    file: File,
    stats: ReadStats,
}

impl CountedFile {
    fn new(file: File) -> Self {
        Self {
            file,
            stats: ReadStats::default(),
        }
    }

    fn stats(&self) -> ReadStats {
        self.stats
    }

    async fn read_range(&mut self, start: u64, end: u64) -> Result<Vec<u8>> {
        if end < start {
            return Err(anyhow!("日志记录范围反向：start={start} end={end}"));
        }
        let len = (end - start) as usize;
        if len == 0 {
            return Ok(Vec::new());
        }
        self.file
            .seek(SeekFrom::Start(start))
            .await
            .context("日志正文 seek 失败")?;
        let mut bytes = vec![0_u8; len];
        self.file
            .read_exact(&mut bytes)
            .await
            .context("日志正文 read 失败")?;
        self.stats.bytes_read = self.stats.bytes_read.saturating_add(len as u64);
        self.stats.read_calls = self.stats.read_calls.saturating_add(1);
        Ok(bytes)
    }
}

async fn read_record(
    data: &mut CountedFile,
    start: u64,
    raw_end: u64,
    terminated: bool,
    max_bytes: usize,
) -> Result<HistoryRecord> {
    if raw_end < start {
        return Err(anyhow!("日志记录范围反向：start={start} raw_end={raw_end}"));
    }

    let mut content_end = raw_end;
    if terminated && content_end > start {
        // CRLF 的 `\r` 不属于正文；只有确认存在 LF terminator 时才剥离 CR，避免把无末尾
        // 换行的正文中的孤立 CR 误当换行。
        let last = data.read_range(content_end - 1, content_end).await?;
        if last == [b'\r'] {
            content_end -= 1;
        }
    }

    let content_len = (content_end - start) as usize;
    if content_len <= max_bytes {
        let bytes = data.read_range(start, content_end).await?;
        let text = decode_utf8(bytes)?;
        return Ok(HistoryRecord {
            text,
            start_offset: start,
            end_offset: content_end,
            truncated_prefix: false,
        });
    }

    // 只读取尾部窗口。`+3` 足够跨过一个 UTF-8 code point 的最多 3 个 continuation
    // bytes；返回文本仍然不超过 max_bytes。
    let probe_start = start.max(content_end.saturating_sub(max_bytes as u64 + 3));
    let bytes = data.read_range(probe_start, content_end).await?;
    let (offset_in_window, text) = utf8_suffix(&bytes, max_bytes)?;
    let actual_start = probe_start + offset_in_window as u64;
    Ok(HistoryRecord {
        text,
        start_offset: actual_start,
        end_offset: content_end,
        truncated_prefix: true,
    })
}

fn decode_utf8(bytes: Vec<u8>) -> Result<String> {
    String::from_utf8(bytes).map_err(|err| anyhow!("日志文件包含非法 UTF-8：{err}"))
}

fn utf8_suffix(bytes: &[u8], max_bytes: usize) -> Result<(usize, String)> {
    let mut start = bytes.len().saturating_sub(max_bytes);
    while start < bytes.len() && (bytes[start] & 0b1100_0000) == 0b1000_0000 {
        start += 1;
    }
    let selected = &bytes[start..];
    if selected.is_empty() {
        // PageLimits 已保证 max_bytes >= 4；只有非法/空输入才会走这里。空片段仍明确报错，
        // 避免把不前进的 cursor 当成成功返回。
        bail!("UTF-8 片段没有可返回的完整 code point");
    }
    Ok((start, decode_utf8(selected.to_vec())?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn limits(lines: usize, bytes: usize) -> PageLimits {
        PageLimits::new(lines, bytes)
    }

    fn temp_path(label: &str) -> PathBuf {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        std::env::temp_dir().join(format!(
            "forge-runner-log-reader-{label}-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn write_bytes(bytes: &[u8]) -> PathBuf {
        let path = temp_path("bytes");
        let mut file = std::fs::File::create(&path).expect("创建临时日志文件失败");
        file.write_all(bytes).expect("写入临时日志文件失败");
        file.flush().expect("刷新临时日志文件失败");
        path
    }

    #[tokio::test]
    async fn reads_tail_backwards_with_line_and_byte_limits() {
        let file = write_bytes(b"one\ntwo\nthree\nfour\n");
        let page = read_page(&file, 7, None, 19, limits(2, 9)).await.unwrap();
        assert_eq!(
            page.records
                .iter()
                .map(|record| record.text.as_str())
                .collect::<Vec<_>>(),
            vec!["three", "four"]
        );
        assert!(page.has_more_before);
        assert_eq!(
            page.before,
            Some(HistoryCursor {
                generation: 7,
                byte_offset: 8
            })
        );
        assert!(
            page.records
                .iter()
                .map(|record| record.text.len())
                .sum::<usize>()
                <= 9
        );
    }

    #[tokio::test]
    async fn pages_reconstruct_crlf_and_no_final_newline_without_extra_empty_line() {
        let contents = "一\r\n二\r\n三".as_bytes();
        let file = write_bytes(contents);
        let mut cursor = None;
        let mut pages = Vec::new();
        loop {
            let page = read_page(&file, 1, cursor, contents.len() as u64, limits(1, 16))
                .await
                .unwrap();
            pages.extend(page.records.iter().map(|record| record.text.clone()));
            cursor = page.before;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(pages, vec!["三", "二", "一"]);
    }

    #[tokio::test]
    async fn utf8_long_line_returns_safe_suffix_and_advancing_cursor() {
        let mut bytes = "前缀-".repeat(100_000).into_bytes();
        bytes.extend_from_slice("-尾部🙂\nolder\n".as_bytes());
        let file = write_bytes(&bytes);
        let end = bytes.len() as u64;
        let page = read_page(&file, 3, None, end, limits(1, 64)).await.unwrap();
        assert_eq!(page.records.len(), 1);
        assert_eq!(page.records[0].text, "older");
        let older_page = read_page(&file, 3, page.before, end, limits(1, 64))
            .await
            .unwrap();
        assert_eq!(older_page.records.len(), 1);
        assert!(older_page.records[0].truncated_prefix);
        assert!(older_page.records[0].text.ends_with("尾部🙂"));
        assert!(std::str::from_utf8(older_page.records[0].text.as_bytes()).is_ok());
        assert!(
            older_page.before.is_some(),
            "超长片段必须推进到更老的 byte cursor"
        );
        assert!(
            older_page.stats.bytes_read < 128 * 1024,
            "不能为了找超长行起点倒扫整文件: {:?}",
            older_page.stats
        );
    }

    #[tokio::test]
    async fn rejects_stale_generation_and_out_of_range_cursor() {
        let file = write_bytes(b"one\ntwo\n");
        let stale = read_page(
            &file,
            2,
            Some(HistoryCursor {
                generation: 1,
                byte_offset: 4,
            }),
            8,
            limits(10, 64),
        )
        .await;
        assert!(stale.is_err());
        let out_of_range = read_page(
            &file,
            2,
            Some(HistoryCursor {
                generation: 2,
                byte_offset: 9,
            }),
            8,
            limits(10, 64),
        )
        .await;
        assert!(out_of_range.is_err());
    }

    #[tokio::test]
    async fn same_tail_window_cost_for_one_fifty_and_five_hundred_twelve_mib_files() {
        let sizes = [1_u64 << 20, 50_u64 << 20, 512_u64 << 20];
        let mut stats = Vec::new();
        for size in sizes {
            let path = temp_path("sparse");
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .read(true)
                .write(true)
                .open(&path)
                .expect("创建稀疏日志文件失败");
            file.set_len(size).expect("创建稀疏日志长度失败");
            file.seek(std::io::SeekFrom::Start(size - 6))
                .expect("定位尾部失败");
            file.write_all(b"\ntail\n").expect("写入尾部失败");
            file.flush().expect("刷新尾部失败");
            let page = read_page(&path, 1, None, size, limits(1, 512 * 1024))
                .await
                .unwrap();
            assert_eq!(page.records[0].text, "tail");
            stats.push(page.stats.bytes_read);
            let _ = std::fs::remove_file(path);
        }
        let spread = stats.iter().copied().max().unwrap() - stats.iter().copied().min().unwrap();
        assert!(
            spread < 2 * REVERSE_SCAN_BLOCK_BYTES as u64,
            "尾部窗口读取量不应随总文件尺寸线性增长: {stats:?}"
        );
    }

    #[tokio::test]
    async fn sequential_reader_does_not_require_full_file_vec() {
        let file = write_bytes(b"a\r\nb\n");
        let mut reader = open_sequential(file.to_path_buf(), 2)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            reader.next_line().await.unwrap(),
            Some((2, "b".to_string()))
        );
        assert_eq!(reader.next_line().await.unwrap(), None);
    }

    /// 写完之后**立刻**读页：内容必须完整——`read` 不受 `stat` 属性滞后影响。
    ///
    /// ⚠️ **这条测试的判别力边界（实测，别当成 reader 侧那道 bail 的回归测试）**：
    /// 我原本想用它钉"stat 报的 size 滞后 ⇒ 读页必须等属性收敛"，但**去掉那个收敛等待之后
    /// 它仍然全绿** —— 在这个位置（几次 await 之后）stat 已经是对的（实测 0/1 次滞后），
    /// 而紧循环里同样的 API 实测 200/200 次滞后。⇒ 它证明的是"写完之后立刻读，内容完整"
    /// 这条**不变量**，**不是**"收敛等待有效"。收敛等待因此**没有加进 reader**（理由与实测
    /// 记在 `read_page_with_identity` 里那条注释）。
    #[tokio::test]
    async fn page_read_immediately_after_a_write_returns_the_full_content() {
        let dir = std::env::temp_dir().join(format!("forge-log-reader-immediate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join("immediate.log");
        let mut file = tokio::fs::File::options()
            .create(true)
            .append(true)
            .open(&path)
            .await
            .unwrap();
        use tokio::io::AsyncWriteExt;
        file.write_all(b"line0\n").await.unwrap();
        file.write_all(b"line1\n").await.unwrap();

        // committed_end 用 writer 的**权威计数**（12 = 两条记录 + 两个换行），不是此刻的 stat 值。
        let page = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            read_page_with_identity(&path, 1, None, 12, PageLimits::new(10, 4096), None),
        )
        .await
        .expect("读页不应该挂起")
        .unwrap_or_else(|error| panic!("写完之后立刻读页不得失败: {error:#}"));
        assert_eq!(
            page.records.iter().map(|record| record.text.as_str()).collect::<Vec<_>>(),
            vec!["line0", "line1"],
            "两条记录都必须读出来"
        );
        assert_eq!(page.committed_end, 12);
        drop(file);
        let _ = std::fs::remove_dir_all(&dir);
    }
}