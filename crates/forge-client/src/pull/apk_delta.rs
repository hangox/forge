//! APK 条目级差量拉取（#57，方案见 `docs/client/07-APK差量拉取.md`）。
//!
//! 【这个模块只做一件事：ZIP 中央目录解析 + diff + 组装，纯同步、不碰网络】所有实际发
//! HTTP Range 请求的逻辑放在调用方（`cli/pull.rs`）——这里的函数全部是"给我字节，我告诉你
//! 结果"的纯函数（或者只在内部读写内存 `Vec<u8>`），这样每一步都能在没有真实 runner/网络
//! 的情况下直接单元测试，这也是 team-lead 点名的风险点（ZIP 组装正确性）能被真正测到的
//! 前提——如果解析/diff/组装跟"怎么把请求发出去"绑在一起，测试就只能测"发了请求、拿到
//! 200"这种表层信号，测不到"组装出来的字节到底对不对"。
//!
//! 【故意不支持 ZIP64】下面 `locate_eocd` 遇到 32 位字段的哨兵值（`0xFFFFFFFF`）会直接
//! 返回 `Error`，调用方据此退化到全量下载——不尝试解析 ZIP64 扩展结构（见方案文档「ZIP64
//! 边界」一节，216MB 的 APK 远碰不到这个边界，这是一个显式声明的范围外情况，不是漏掉的
//! 假设）。

use anyhow::{Result, anyhow, bail};
use sha2::{Digest, Sha256};

const EOCD_SIGNATURE: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
const EOCD_FIXED_SIZE: usize = 22;
const CD_SIGNATURE: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
const CD_FIXED_SIZE: usize = 46;
const LOCAL_HEADER_SIGNATURE: [u8; 4] = [0x50, 0x4b, 0x03, 0x04];
const LOCAL_HEADER_FIXED_SIZE: usize = 30;
/// EOCD 注释字段最长 65535 字节，加上 EOCD 本身固定 22 字节——从文件末尾往前读这么多，
/// 保证不管注释多长都能覆盖到 EOCD 起始位置。
pub const EOCD_SEARCH_WINDOW: u64 = 65557;
const ZIP64_SENTINEL: u32 = 0xFFFFFFFF;

/// 定位 EOCD 之后得到的关键信息——`cd_offset`/`cd_size` 用来发下一次 Range 请求精确拿到
/// 完整中央目录，`total_size` 是整个（新）文件的字节数（诊断/校验用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EocdInfo {
    pub cd_offset: u64,
    pub cd_size: u64,
    pub entry_count: u16,
    pub total_size: u64,
    pub comment: Vec<u8>,
}

/// 在文件末尾的一段字节（`tail`，其在整个文件里的绝对起始偏移是 `tail_start_in_file`，
/// 文件总大小是 `total_size`）里定位 EOCD 记录。**从后往前扫**，命中签名后还要求
/// "注释长度字段能精确解释剩余字节数"才算数（防止文件内容/注释里偶然出现的签名字节序列
/// 造成误判——这是 ZIP 工具的标准做法，不是我们发明的启发式）。
pub fn locate_eocd(tail: &[u8], tail_start_in_file: u64, total_size: u64) -> Result<EocdInfo> {
    if tail.len() < EOCD_FIXED_SIZE {
        bail!("给定的尾部数据只有 {} 字节，不足以包含 EOCD 固定部分（{EOCD_FIXED_SIZE} 字节）", tail.len());
    }
    let mut found = None;
    for start in (0..=tail.len() - EOCD_FIXED_SIZE).rev() {
        if tail[start..start + 4] != EOCD_SIGNATURE {
            continue;
        }
        let comment_len = u16::from_le_bytes([tail[start + 20], tail[start + 21]]) as usize;
        if start + EOCD_FIXED_SIZE + comment_len == tail.len() {
            found = Some(start);
            break;
        }
    }
    let start = found.ok_or_else(|| anyhow!("在给定尾部数据里没有定位到合法的 EOCD 记录（签名+注释长度对不上剩余字节数）"))?;

    let cd_size = u32::from_le_bytes(tail[start + 12..start + 16].try_into().unwrap());
    let cd_offset = u32::from_le_bytes(tail[start + 16..start + 20].try_into().unwrap());
    let entry_count = u16::from_le_bytes(tail[start + 10..start + 12].try_into().unwrap());
    let comment_len = u16::from_le_bytes(tail[start + 20..start + 22].try_into().unwrap()) as usize;

    if cd_size == ZIP64_SENTINEL || cd_offset == ZIP64_SENTINEL || entry_count == 0xFFFF {
        bail!("EOCD 字段命中 ZIP64 哨兵值，这个文件超出了 32 位 ZIP 结构能表达的范围——不支持 ZIP64，调用方应该退回全量下载");
    }

    let comment = tail[start + EOCD_FIXED_SIZE..start + EOCD_FIXED_SIZE + comment_len].to_vec();

    // EOCD 本身的绝对偏移 = tail 的绝对起点 + EOCD 在 tail 里的相对位置。
    let eocd_absolute_offset = tail_start_in_file + start as u64;
    if eocd_absolute_offset + EOCD_FIXED_SIZE as u64 + comment_len as u64 != total_size {
        bail!("EOCD 定位到的位置跟声称的文件总大小对不上（eocd_offset={eocd_absolute_offset}, comment_len={comment_len}, total_size={total_size}），数据可能不完整或被截断");
    }

    Ok(EocdInfo { cd_offset: cd_offset as u64, cd_size: cd_size as u64, entry_count, total_size, comment })
}

/// 中央目录里的一条记录——**故意保留 `raw` 整段原始字节**（含变长的文件名/extra/comment），
/// 组装新文件时原样写出这段字节，**不 patch 任何字段**（`d62a280` 之前的版本这里会 patch
/// `local_header_offset`，因为那时候条目是按写出顺序重新累加偏移的；现在 `assemble` 直接
/// 用 `local_header_offset` 本身当写出位置，offset 从解析到写出全程没有变过，patch 这一步
/// 整个不需要了）——字段越少经过"读出来再写回去"这一步，越不容易在某个没考虑到的字段上
/// 出错。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CdRecord {
    pub name: String,
    pub crc32: u32,
    pub compressed_size: u32,
    pub local_header_offset: u32,
    /// 这条记录在中央目录里的完整原始字节（`CD_FIXED_SIZE` + name + extra + comment）。
    pub raw: Vec<u8>,
}

/// 解析完整的中央目录字节块（就是 `locate_eocd` 给出的 `[cd_offset, cd_offset+cd_size)`
/// 这一段），返回按原顺序排列的记录列表。`expected_entry_count` 来自 EOCD，用来在解析完
/// 之后做一次"数出来的条目数对不对"的完整性校验。
pub fn parse_central_directory(cd_bytes: &[u8], expected_entry_count: u16) -> Result<Vec<CdRecord>> {
    let mut records = Vec::new();
    let mut pos = 0usize;
    while pos < cd_bytes.len() {
        if pos + 4 > cd_bytes.len() || cd_bytes[pos..pos + 4] != CD_SIGNATURE {
            bail!("中央目录在偏移 {pos} 处没有找到预期的记录签名，解析出的记录数={}, 数据可能损坏或截断", records.len());
        }
        if pos + CD_FIXED_SIZE > cd_bytes.len() {
            bail!("中央目录在偏移 {pos} 处剩余字节不足以包含一条记录的固定部分");
        }
        let crc32 = u32::from_le_bytes(cd_bytes[pos + 16..pos + 20].try_into().unwrap());
        let compressed_size = u32::from_le_bytes(cd_bytes[pos + 20..pos + 24].try_into().unwrap());
        let name_len = u16::from_le_bytes(cd_bytes[pos + 28..pos + 30].try_into().unwrap()) as usize;
        let extra_len = u16::from_le_bytes(cd_bytes[pos + 30..pos + 32].try_into().unwrap()) as usize;
        let comment_len = u16::from_le_bytes(cd_bytes[pos + 32..pos + 34].try_into().unwrap()) as usize;
        let local_header_offset = u32::from_le_bytes(cd_bytes[pos + 42..pos + 46].try_into().unwrap());

        let record_size = CD_FIXED_SIZE + name_len + extra_len + comment_len;
        if pos + record_size > cd_bytes.len() {
            bail!("中央目录第 {} 条记录声明的长度超出了剩余数据（name_len={name_len}, extra_len={extra_len}, comment_len={comment_len}）", records.len());
        }
        let name_bytes = &cd_bytes[pos + CD_FIXED_SIZE..pos + CD_FIXED_SIZE + name_len];
        let name = String::from_utf8_lossy(name_bytes).into_owned();
        let raw = cd_bytes[pos..pos + record_size].to_vec();

        if local_header_offset == ZIP64_SENTINEL {
            bail!("条目 {name} 的本地头偏移命中 ZIP64 哨兵值，不支持 ZIP64");
        }

        records.push(CdRecord { name, crc32, compressed_size, local_header_offset, raw });
        pos += record_size;
    }

    if records.len() != expected_entry_count as usize {
        bail!("解析出的中央目录条目数（{}）跟 EOCD 声明的条目数（{expected_entry_count}）不一致，数据可能不完整", records.len());
    }
    Ok(records)
}

/// 每条新记录对应的处理方式：从旧文件复用（字节完全没变），还是要去新文件那边拉。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryPlan {
    Reuse,
    Fetch,
}

/// 按 `name` 对齐新旧两份中央目录，逐条目比较 CRC32 **和物理偏移**——`Reuse` 当且仅当同名
/// 条目在旧文件里存在、CRC32 完全相同、**且 `local_header_offset` 也完全相同**。返回的顺序
/// 跟 `new` 的顺序一致（新文件的条目顺序就是最终输出文件的条目顺序）。
///
/// 【2026-08-27 真机 `checksum_mismatch` 排查加的第二个条件，不是原设计就有的】只比较
/// CRC32 曾经被认为够了（CRC32 覆盖的是条目**内容**，`Reuse` 时确实原样复用了整段 local
/// header + 压缩数据的**原始字节**）——但 local header 的 `extra` 字段可能装着 zipalign 对齐
/// padding，**这段 padding 的长度/内容是条目绝对物理偏移的函数，不是内容的函数**：Android
/// 打包工具（zipalign / AGP 内置的等价逻辑）按"这个条目在文件里的绝对偏移"算出需要垫多少字节
/// 才能满足对齐要求（`.so` 等未压缩条目常见 4096 页对齐，其余条目常见 4 字节对齐）。只要前面
/// 随便哪个条目的大小变了（哪怕只差 1 字节），这个条目的物理偏移就会跟着变，工具重新算出的
/// padding 大概率跟旧文件里的不一样——**哪怕这个条目自己的内容一个字节没改、CRC32 完全相同**。
/// 旧版本只比较 CRC32 就判定 `Reuse`，然后把旧文件里这个条目的完整原始字节（含可能已经过时的
/// padding）直接搬进新文件，产出的字节就跟真实新文件不一致，导致组装完 sha256 100% 校验不过
/// （真实生产复现：`checksum_mismatch`，`duration_ms=71568`，说明差量真的跑完了、传输层本身
/// 没问题，是这里的组装逻辑有 bug）。用测试 `try_delta_produces_wrong_bytes_when_a_reused_
/// entrys_local_header_extra_field_differs_from_the_new_file`（`orchestrate.rs`）复现过。
///
/// **加了偏移校验之后**：物理偏移不同的条目退化成 `Fetch`（从新文件现拉，绝对正确，代价是
/// 多一次网络请求），哪怕内容其实没变——这是"正确优先于极致的传输节省"这个权衡下唯一安全的
/// 选择：偏移校验本身零成本（`local_header_offset` 已经在中央目录记录里，不需要额外网络
/// 请求），只是让"能安全免费复用"的条目集合变小了（从"内容不变"收窄成"内容不变且没被挪动
/// 过"），不是让复用完全失效——文件开头、任何改动点之前的条目仍然零成本复用。
pub fn diff_entries(old: &[CdRecord], new: &[CdRecord]) -> Vec<EntryPlan> {
    use std::collections::HashMap;
    let old_by_name: HashMap<&str, &CdRecord> = old.iter().map(|r| (r.name.as_str(), r)).collect();
    new.iter()
        .map(|n| match old_by_name.get(n.name.as_str()) {
            Some(o) if o.crc32 == n.crc32 && o.local_header_offset == n.local_header_offset => EntryPlan::Reuse,
            _ => EntryPlan::Fetch,
        })
        .collect()
}

/// 读一段"本地头起始位置往后的字节"（至少要包含固定 30 字节 + 文件名 + extra field，调用方
/// 负责给够，给多了没关系，这个函数只读它需要的部分），返回本地头的**总字节数**（固定部分
/// + 文件名 + extra field，不含压缩数据本身）。
pub fn local_header_total_size(bytes: &[u8]) -> Result<u32> {
    if bytes.len() < LOCAL_HEADER_FIXED_SIZE {
        bail!("给定的本地头数据只有 {} 字节，不足以包含固定部分（{LOCAL_HEADER_FIXED_SIZE} 字节）", bytes.len());
    }
    if bytes[0..4] != LOCAL_HEADER_SIGNATURE {
        bail!("给定位置没有找到本地文件头签名，读到的字节是 {:02x?}", &bytes[0..4]);
    }
    let name_len = u16::from_le_bytes(bytes[26..28].try_into().unwrap()) as u32;
    let extra_len = u16::from_le_bytes(bytes[28..30].try_into().unwrap()) as u32;
    Ok(LOCAL_HEADER_FIXED_SIZE as u32 + name_len + extra_len)
}

/// 【2026-08-27 真机 checksum_mismatch 排查定位到的第二个根因，独立于偏移校验那个】
/// 给定每个新条目的物理偏移和"真实占用字节数"（已经拿到手的 `header_size + compressed_size`，
/// 不需要重新读文件），找出新文件里**所有**"不属于任何已知条目、也不属于中央目录"的物理
/// 区间——不只是"最后一个条目到中央目录"那一段（那段几乎总是 APK Signing Block，是标准
/// 结构，早就处理过），**条目与条目之间同样可能有**：AGP/zipflinger 增量打包"追加写新条目、
/// 不删旧条目物理字节"会在两个仍然有效的条目中间留下中央目录完全不引用的孤儿数据（真机
/// 实测：12859 个条目里 7 处这样的间隙，起始字节都是孤儿 `PK\x03\x04` 本地头，总计
/// 9,110,799 字节——跟 `docs/client/07` 记录的"已知限制 #68"是同一种残留，只是当时判断
/// 它是"长期复用 workspace 才会撞上的边缘情况"，真机复测证明它是当前构建产物的常态）。
///
/// **旧版本（`trailing_gap`）只找最后一个条目之后那一段，对条目之间的间隙一无所知**——
/// `assemble` 会把这些间隙悄悄压掉，产出的文件比真实文件短了整整一段，后面所有内容物理
/// 位置全部偏移，sha256 100% 校验不过。**哪怕一个条目都没变**（12859/12859 全部 `Reuse`）
/// 也会触发，因为间隙压根不是"条目"，不受 `diff_entries` 的判断影响。
///
/// 按条目物理偏移（不是中央目录列出的顺序——真机验证过两者不完全一致）排序后从 0 开始扫描，
/// 任何"上一段结束位置"到"下一段起始位置"之间的缺口都记一条；最后再补上"最后一个条目到
/// `cd_offset`"这一段（原 `trailing_gap` 覆盖的那种）。返回按物理顺序排列的 `(gap_start,
/// gap_size)` 列表，可能为空（没有任何间隙，条目严丝合缝直接接到中央目录）。
pub fn find_gaps(entries: &[(u64, u64)], cd_offset: u64) -> Vec<(u64, u64)> {
    let mut sorted: Vec<(u64, u64)> = entries.to_vec();
    sorted.sort_by_key(|&(offset, _)| offset);

    let mut gaps = Vec::new();
    let mut expected = 0u64;
    for (offset, size) in sorted {
        if offset > expected {
            gaps.push((expected, offset - expected));
        }
        expected = expected.max(offset + size);
    }
    if cd_offset > expected {
        gaps.push((expected, cd_offset - expected));
    }
    gaps
}

/// 组装新 APK 的完整字节。`entries` 跟 `new_records` 按同一顺序、一一对应——每个元素是这个
/// 条目**完整的本地头+压缩数据**字节（不管是从旧文件复用来的还是从新文件 Range 拉来的，
/// 到这一步已经没有区别，组装逻辑不关心来源）。`gaps` 是 `find_gaps` 算出的所有间隙及其
/// 对应字节（**调用方永远应该从新文件现拉**——间隙是死区，不受任何校验保护，旧文件里同一
/// 位置的死区内容无法验证是否相同，不能假设可以复用；这一点跟条目本身不一样，条目有
/// CRC32 兜底，间隙没有）。`eocd_comment` 是新文件 EOCD 的原始注释字节（通常是空的，但要
/// 如实保留，不能假设它一定为空）。
///
/// **不再重新计算/patch 条目偏移**——`new_records` 里每条记录的 `local_header_offset`
/// 本来就是从新文件的中央目录原样解析出来的权威值，是我们要精确复现的目标，不是待推导的
/// 未知数。写出时按**物理偏移**（条目 + 间隙一起排序，不是中央目录列出的顺序）把每一段放到
/// 输出流里，边写边校验"写到的位置"跟"这一段声称的物理偏移"完全一致——对不上直接报错，
/// 不能悄悄继续拼出一个物理位置早就对不上、注定 sha256 失败的文件（那种情况说明上游算 gap
/// /条目偏移的逻辑本身有 bug，是需要立刻暴露的，不是能装作没看见的）。写完所有条目+间隙后
/// （此时写入长度必然等于 `cd_offset`，用不着重新算）原样写出中央目录每条记录的 `raw`
/// （不 patch 任何字段——`local_header_offset` 已经是对的），最后写 EOCD。**不会尝试复用
/// 旧文件的中央目录/EOCD**——哪怕只有一个条目变了，唯一安全的做法是整个重新生成。
pub fn assemble(new_records: &[CdRecord], entries: &[Vec<u8>], gaps: &[(u64, Vec<u8>)], eocd_comment: &[u8]) -> Result<Vec<u8>> {
    if new_records.len() != entries.len() {
        bail!("记录数（{}）跟条目字节数（{}）不一致，调用方传参有误", new_records.len(), entries.len());
    }

    // 条目和间隙混在一起按物理偏移排序——这就是输出流的写出顺序，物理上谁在前谁先写。
    enum Segment<'a> {
        Entry(u64, &'a [u8]),
        Gap(u64, &'a [u8]),
    }
    let mut segments: Vec<Segment> = Vec::with_capacity(entries.len() + gaps.len());
    for (record, bytes) in new_records.iter().zip(entries.iter()) {
        segments.push(Segment::Entry(record.local_header_offset as u64, bytes));
    }
    for (offset, bytes) in gaps {
        segments.push(Segment::Gap(*offset, bytes));
    }
    segments.sort_by_key(|s| match s {
        Segment::Entry(offset, _) | Segment::Gap(offset, _) => *offset,
    });

    let mut out = Vec::new();
    for seg in &segments {
        let (offset, bytes) = match seg {
            Segment::Entry(offset, bytes) => (*offset, *bytes),
            Segment::Gap(offset, bytes) => (*offset, *bytes),
        };
        if out.len() as u64 != offset {
            bail!(
                "组装时物理位置校验失败：已写入 {} 字节，下一段（{}）声称起始于 {}——条目/间隙的定位算错了，\
                 不能悄悄拼出一个位置对不上的文件",
                out.len(),
                if matches!(seg, Segment::Entry(..)) { "条目" } else { "间隙" },
                offset
            );
        }
        out.extend_from_slice(bytes);
    }

    let cd_offset = out.len() as u64;
    for record in new_records {
        out.extend_from_slice(&record.raw); // 不 patch：local_header_offset 已经是权威值。
    }
    let cd_size = out.len() as u64 - cd_offset;

    // EOCD（22 字节固定部分 + comment）。
    out.extend_from_slice(&EOCD_SIGNATURE);
    out.extend_from_slice(&0u16.to_le_bytes()); // disk number
    out.extend_from_slice(&0u16.to_le_bytes()); // disk with cd start
    out.extend_from_slice(&(new_records.len() as u16).to_le_bytes()); // entries on this disk
    out.extend_from_slice(&(new_records.len() as u16).to_le_bytes()); // total entries
    out.extend_from_slice(&(cd_size as u32).to_le_bytes());
    out.extend_from_slice(&(cd_offset as u32).to_le_bytes());
    out.extend_from_slice(&(eocd_comment.len() as u16).to_le_bytes());
    out.extend_from_slice(eocd_comment);

    Ok(out)
}

/// 复用旧文件中的一个物理连续区间（可将多个相邻复用条目合并为一次顺序读，减少 syscall）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReuseSpan {
    pub new_offset: u64,
    pub old_offset: u64,
    pub len: usize,
}

/// 流式组装新 APK 并同步增量计算小写十六进制 SHA-256，消除「整读旧文件 + 12859 个 Vec + 二次 SHA-256 扫描」。
///
/// 保持与 [`assemble`] 完全相同的物理偏移不变量校验：任何段起始偏移不等于当前输出偏移立刻报错。
pub fn assemble_streaming_with_sha256<F>(
    new_records: &[CdRecord],
    expected_size: u64,
    reuse_spans: &[ReuseSpan],
    fetched_entries: &[(u64, &[u8])],
    gaps: &[(u64, &[u8])],
    eocd_comment: &[u8],
    mut read_old_into: F,
) -> Result<(Vec<u8>, String)>
where
    F: FnMut(u64, &mut [u8]) -> Result<()>,
{
    enum StreamSegment<'a> {
        Reuse(ReuseSpan),
        Fetched(u64, &'a [u8]),
        Gap(u64, &'a [u8]),
    }

    let mut segments: Vec<StreamSegment<'_>> =
        Vec::with_capacity(reuse_spans.len() + fetched_entries.len() + gaps.len());
    for &span in reuse_spans {
        segments.push(StreamSegment::Reuse(span));
    }
    for &(offset, bytes) in fetched_entries {
        segments.push(StreamSegment::Fetched(offset, bytes));
    }
    for &(offset, bytes) in gaps {
        segments.push(StreamSegment::Gap(offset, bytes));
    }
    segments.sort_by_key(|s| match s {
        StreamSegment::Reuse(span) => span.new_offset,
        StreamSegment::Fetched(offset, _) | StreamSegment::Gap(offset, _) => *offset,
    });

    let mut out = Vec::with_capacity(expected_size.min(usize::MAX as u64) as usize);
    let mut hasher = Sha256::new();

    for seg in segments {
        let (offset, label) = match &seg {
            StreamSegment::Reuse(span) => (span.new_offset, "复用条目"),
            StreamSegment::Fetched(offset, _) => (*offset, "远程条目"),
            StreamSegment::Gap(offset, _) => (*offset, "间隙"),
        };
        if out.len() as u64 != offset {
            bail!(
                "组装时物理位置校验失败：已写入 {} 字节，下一段（{label}）声称起始于 {offset}——\
                 条目/间隙的定位算错了，不能悄悄拼出一个位置对不上的文件",
                out.len()
            );
        }
        match seg {
            StreamSegment::Reuse(span) => {
                let start = out.len();
                out.resize(start + span.len, 0);
                read_old_into(span.old_offset, &mut out[start..])?;
                hasher.update(&out[start..]);
            }
            StreamSegment::Fetched(_, bytes) | StreamSegment::Gap(_, bytes) => {
                out.extend_from_slice(bytes);
                hasher.update(bytes);
            }
        }
    }

    let cd_offset = out.len() as u64;
    for record in new_records {
        out.extend_from_slice(&record.raw);
        hasher.update(&record.raw);
    }
    let cd_size = out.len() as u64 - cd_offset;

    let mut eocd = Vec::with_capacity(EOCD_FIXED_SIZE + eocd_comment.len());
    eocd.extend_from_slice(&EOCD_SIGNATURE);
    eocd.extend_from_slice(&0u16.to_le_bytes());
    eocd.extend_from_slice(&0u16.to_le_bytes());
    eocd.extend_from_slice(&(new_records.len() as u16).to_le_bytes());
    eocd.extend_from_slice(&(new_records.len() as u16).to_le_bytes());
    eocd.extend_from_slice(&(cd_size as u32).to_le_bytes());
    eocd.extend_from_slice(&(cd_offset as u32).to_le_bytes());
    eocd.extend_from_slice(&(eocd_comment.len() as u16).to_le_bytes());
    eocd.extend_from_slice(eocd_comment);

    out.extend_from_slice(&eocd);
    hasher.update(&eocd);

    let sha256 = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    Ok((out, sha256))
}

#[cfg(test)]
mod tests {
    use super::*;
    // 共享测试夹具（跟 `orchestrate` 的测试用同一份，见该模块文件头的理由）。
    use crate::pull::test_support::{build_test_zip, crc32 as crc32fast_stub};

    #[test]
    fn locate_eocd_finds_record_at_end_of_tail() {
        let zip = build_test_zip(&[("a.txt", b"hello"), ("b.txt", b"world!!")]);
        let info = locate_eocd(&zip, 0, zip.len() as u64).unwrap();
        assert_eq!(info.entry_count, 2);
        assert_eq!(info.total_size, zip.len() as u64);
        assert!(info.comment.is_empty());
    }

    #[test]
    fn locate_eocd_works_with_a_short_tail_window_not_the_whole_file() {
        let zip = build_test_zip(&[("only.txt", b"just one entry, some more padding bytes to make this longer")]);
        // 只给最后 40 字节（远小于整个文件），模拟真实场景下"只读文件尾部一小段"。
        let tail_len = 40usize.min(zip.len());
        let tail = &zip[zip.len() - tail_len..];
        let info = locate_eocd(tail, (zip.len() - tail_len) as u64, zip.len() as u64).unwrap();
        assert_eq!(info.entry_count, 1);
    }

    #[test]
    fn locate_eocd_rejects_truncated_or_inconsistent_data() {
        let zip = build_test_zip(&[("a.txt", b"hi")]);
        // 声称的 total_size 跟实际不符——必须报错，不能装作定位成功。
        let err = locate_eocd(&zip, 0, zip.len() as u64 + 100).unwrap_err();
        assert!(err.to_string().contains("对不上"), "错误信息应该提示尺寸不一致: {err}");
    }

    #[test]
    fn parse_central_directory_extracts_all_fields_and_preserves_raw_bytes() {
        let zip = build_test_zip(&[("x/y.bin", b"abcdef"), ("z.bin", b"12345")]);
        let info = locate_eocd(&zip, 0, zip.len() as u64).unwrap();
        let cd_bytes = &zip[info.cd_offset as usize..(info.cd_offset + info.cd_size) as usize];
        let records = parse_central_directory(cd_bytes, info.entry_count).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].name, "x/y.bin");
        assert_eq!(records[0].crc32, crc32fast_stub(b"abcdef"));
        assert_eq!(records[0].compressed_size, 6);
        assert_eq!(records[1].name, "z.bin");
    }

    #[test]
    fn parse_central_directory_rejects_entry_count_mismatch() {
        let zip = build_test_zip(&[("a", b"1")]);
        let info = locate_eocd(&zip, 0, zip.len() as u64).unwrap();
        let cd_bytes = &zip[info.cd_offset as usize..(info.cd_offset + info.cd_size) as usize];
        // 声称有 5 条，实际只有 1 条——必须报错。
        let err = parse_central_directory(cd_bytes, 5).unwrap_err();
        assert!(err.to_string().contains("不一致"));
    }

    #[test]
    fn diff_entries_classifies_unchanged_new_and_modified_correctly() {
        let old = build_test_zip(&[("keep.txt", b"same"), ("change.txt", b"old-content"), ("remove.txt", b"gone-soon")]);
        let new = build_test_zip(&[("keep.txt", b"same"), ("change.txt", b"NEW-CONTENT-DIFFERENT"), ("add.txt", b"brand-new")]);

        let old_info = locate_eocd(&old, 0, old.len() as u64).unwrap();
        let old_records = parse_central_directory(&old[old_info.cd_offset as usize..(old_info.cd_offset + old_info.cd_size) as usize], old_info.entry_count).unwrap();
        let new_info = locate_eocd(&new, 0, new.len() as u64).unwrap();
        let new_records = parse_central_directory(&new[new_info.cd_offset as usize..(new_info.cd_offset + new_info.cd_size) as usize], new_info.entry_count).unwrap();

        let plan = diff_entries(&old_records, &new_records);
        assert_eq!(plan, vec![EntryPlan::Reuse, EntryPlan::Fetch, EntryPlan::Fetch], "keep 复用，change 因为 CRC 不同要拉，add 是全新条目也要拉（remove 不出现在 new 里，天然被丢弃）");
    }

    /// **2026-08-27 真机 `checksum_mismatch` 排查加的回归测试**：只 CRC32 相同不够，
    /// `local_header_offset` 也必须相同才能判 `Reuse`——见 `diff_entries` 文档注释里
    /// zipalign 对齐 padding 那段解释。这里直接用 `CdRecord` 字面量构造，不需要真的走一遍
    /// ZIP 编解码，把这条纯逻辑判断单独锁死（跟 `orchestrate.rs` 里端到端验证"偏移不同确实
    /// 会导致组装出错"的那个测试互补，不重复）。
    #[test]
    fn diff_entries_requires_matching_offset_even_when_crc32_matches() {
        let rec = |name: &str, crc32: u32, offset: u32| CdRecord { name: name.to_string(), crc32, compressed_size: 4, local_header_offset: offset, raw: vec![] };

        // 同名、同 CRC32，但物理偏移不同——B 在新文件里因为前面 A 的大小变了而挪了位置。
        let old = vec![rec("A.bin", 111, 0), rec("B.bin", 222, 50)];
        let new = vec![rec("A.bin", 999 /* 内容变了 */, 0), rec("B.bin", 222 /* 内容没变 */, 67 /* 但偏移变了 */)];

        let plan = diff_entries(&old, &new);
        assert_eq!(
            plan,
            vec![EntryPlan::Fetch, EntryPlan::Fetch],
            "A 内容变了要 Fetch；B 内容没变但物理偏移变了，同样必须 Fetch——CRC32 相同不能\
             证明 local header 的 extra 字段（可能装着位置相关的 zipalign padding）也相同"
        );
    }

    /// 反例对照：物理偏移也相同时，CRC32 相同的条目仍然应该判 `Reuse`——确认加了偏移校验
    /// 之后，"真正安全"的复用场景（文件开头、任何改动点之前的条目）没有被误伤。
    #[test]
    fn diff_entries_still_reuses_when_both_crc32_and_offset_match() {
        let rec = |name: &str, crc32: u32, offset: u32| CdRecord { name: name.to_string(), crc32, compressed_size: 4, local_header_offset: offset, raw: vec![] };
        let old = vec![rec("keep.bin", 42, 0)];
        let new = vec![rec("keep.bin", 42, 0)];
        assert_eq!(diff_entries(&old, &new), vec![EntryPlan::Reuse]);
    }

    #[test]
    fn local_header_total_size_reads_name_and_extra_length() {
        let zip = build_test_zip(&[("a/pretty-long-name.bin", b"content")]);
        let header_size = local_header_total_size(&zip[0..64]).unwrap();
        assert_eq!(header_size, LOCAL_HEADER_FIXED_SIZE as u32 + "a/pretty-long-name.bin".len() as u32);
    }

    /// **核心正确性测试，team-lead 点名要求**：构造一个"旧版本"和一个"新版本"（改了一个
    /// 条目、删了一个、加了一个、其余不变），走一遍完整的 diff→组装流程，**用一个独立的
    /// 第三方 zip 库重新解析组装结果**，逐条目比对内容——不是只检查 sha256/字节相等，而是
    /// 验证"外界的标准工具能不能正确读懂我们写出来的东西"，这样出错时能精确定位到具体是
    /// 哪个条目、哪个字段错了，而不是一个笼统的"不一样"。
    #[test]
    fn assemble_produces_a_zip_that_a_third_party_library_can_correctly_parse() {
        let old = build_test_zip(&[
            ("META-INF/MANIFEST.MF", b"Manifest-Version: 1.0\n"),
            ("classes.dex", b"old-dex-bytes-unchanged-across-both-versions"),
            ("res/layout/old_only.xml", b"<LinearLayout/>"),
        ]);
        let new = build_test_zip(&[
            ("META-INF/MANIFEST.MF", b"Manifest-Version: 1.0\n"), // 完全不变
            ("classes.dex", b"NEW-dex-bytes-this-one-changed-so-must-be-fetched"), // 变了
            ("res/layout/new_only.xml", b"<FrameLayout/>"), // 新增，old_only.xml 被删掉了
        ]);

        let old_info = locate_eocd(&old, 0, old.len() as u64).unwrap();
        let old_records = parse_central_directory(&old[old_info.cd_offset as usize..(old_info.cd_offset + old_info.cd_size) as usize], old_info.entry_count).unwrap();
        let new_info = locate_eocd(&new, 0, new.len() as u64).unwrap();
        let new_records = parse_central_directory(&new[new_info.cd_offset as usize..(new_info.cd_offset + new_info.cd_size) as usize], new_info.entry_count).unwrap();
        let plan = diff_entries(&old_records, &new_records);
        assert_eq!(plan, vec![EntryPlan::Reuse, EntryPlan::Fetch, EntryPlan::Fetch]);

        // 按 plan 取每个条目完整的"本地头+数据"字节：Reuse 从旧文件按旧 offset 读，Fetch 从
        // 新文件按新 offset 读（真实实现里 Fetch 这条来自网络 Range 请求，这里直接切片模拟，
        // 因为这个测试只关心 assemble 本身的正确性，不重复测网络层）。
        let mut entry_bytes = Vec::new();
        for (plan_item, new_record) in plan.iter().zip(new_records.iter()) {
            let (source, offset) = match plan_item {
                EntryPlan::Reuse => {
                    let old_record = old_records.iter().find(|r| r.name == new_record.name).unwrap();
                    (&old, old_record.local_header_offset)
                }
                EntryPlan::Fetch => (&new, new_record.local_header_offset),
            };
            let header_size = local_header_total_size(&source[offset as usize..offset as usize + 64.min(source.len() - offset as usize)]).unwrap();
            let total = header_size as u64 + new_record.compressed_size as u64;
            entry_bytes.push(source[offset as usize..(offset as u64 + total) as usize].to_vec());
        }

        let assembled = assemble(&new_records, &entry_bytes, &[], &new_info.comment).unwrap();

        // ── 独立验证：用第三方 `zip` crate 重新解析 assembled，不信任我们自己的读取器 ──
        let mut archive = ::zip::ZipArchive::new(std::io::Cursor::new(assembled)).expect("组装结果必须是一个合法能被标准库解析的 ZIP");
        assert_eq!(archive.len(), 3);

        let expected: Vec<(&str, &[u8])> =
            vec![("META-INF/MANIFEST.MF", b"Manifest-Version: 1.0\n"), ("classes.dex", b"NEW-dex-bytes-this-one-changed-so-must-be-fetched"), ("res/layout/new_only.xml", b"<FrameLayout/>")];
        for (name, expected_content) in expected {
            let mut file = archive.by_name(name).unwrap_or_else(|_| panic!("第三方库应该能找到条目 {name}"));
            let mut actual = Vec::new();
            std::io::Read::read_to_end(&mut file, &mut actual).unwrap();
            assert_eq!(actual, expected_content, "条目 {name} 的内容跟预期不符");
        }
        // 被删掉的条目不应该出现在结果里。
        assert!(archive.by_name("res/layout/old_only.xml").is_err(), "已删除的条目不该出现在组装结果里");
    }

    #[test]
    fn find_gaps_computes_the_span_between_last_entry_end_and_central_directory() {
        // 两个条目，物理上按 offset 排序后第二个（offset=100, size=50）结束在 150，
        // cd_offset=4246——中间那 4096 字节的间隙就是"签名块"该在的位置。没有条目之间的
        // 间隙，所以结果应该只有这一条（原 trailing_gap 覆盖的那种）。
        let offsets_and_sizes = vec![(0u64, 100u64), (100u64, 50u64)];
        assert_eq!(find_gaps(&offsets_and_sizes, 4246), vec![(150, 4096)]);
    }

    #[test]
    fn find_gaps_is_empty_when_last_entry_ends_exactly_at_central_directory() {
        // 没有签名块的普通 zip：最后一个条目结束的地方就是中央目录开始的地方，不应该有
        // 任何间隙（旧版本这里返回 `(100, 0)`，新版本用空列表表示"没有间隙"更直接）。
        let offsets_and_sizes = vec![(0u64, 100u64)];
        assert_eq!(find_gaps(&offsets_and_sizes, 100), Vec::<(u64, u64)>::new());
    }

    /// **2026-08-27 真机 `checksum_mismatch` 排查加的核心回归测试**：条目与条目之间也可能有
    /// 间隙，不只是"最后一个条目到中央目录"这一段——旧版本的 `trailing_gap` 只找后者，对
    /// 条目之间的间隙完全没有概念，这正是那次真机 bug（9,110,799 字节的孤儿数据被悄悄丢弃）
    /// 的根因。这里构造三个条目、中间插一段间隙，验证 `find_gaps` 能在**物理偏移排序**（不是
    /// 参数传入顺序）之后正确识别出"条目之间"这一类间隙，跟"最后一段"那一类同时存在时也
    /// 都不漏。
    #[test]
    fn find_gaps_detects_gaps_between_entries_not_just_at_the_end() {
        // 参数顺序故意打乱（C 在前、A 在后）——`find_gaps` 内部必须按物理偏移重新排序，
        // 不能依赖调用方传入的顺序就是物理顺序，真实场景里两者不保证一致。
        // A: [0, 100)   B: [100, 150)   间隙 [150, 200)   C: [200, 260)   末尾间隙到 300。
        let offsets_and_sizes = vec![
            (200u64, 60u64), // C，最后写但物理上在最后
            (0u64, 100u64),  // A，最先写且物理上也最先
            (100u64, 50u64), // B，中间
        ];
        let gaps = find_gaps(&offsets_and_sizes, 300);
        assert_eq!(
            gaps,
            vec![(150, 50), (260, 40)],
            "应该同时找到「B 和 C 之间」以及「C 和中央目录之间」两处间隙，按物理顺序排列"
        );
    }

    /// **这是 #57 real-world 测试真正撞见过的 bug 的直接回归测试**：真实 APK 里"最后一个
    /// 条目"和"中央目录"之间几乎总是卡着一段 APK Signing Block（中央目录完全不引用），
    /// 早期版本的 `assemble` 完全忽略这段区间，导致哪怕所有条目一个没变，组装结果也永远
    /// 跟真实文件差恰好这么多字节、sha256 100% 校验不过——不是"偶尔翻车"，是每次都错。
    /// 这里手工在测试夹具里插入一段模拟签名块的字节，验证 `assemble` 加上
    /// `trailing_extra` 参数之后，组装结果**逐字节**跟"预期的完整原文件"一致（不只是
    /// sha256 相等，直接切片比较，出错时能看出差在哪）。
    #[test]
    fn assemble_preserves_the_trailing_gap_between_entries_and_central_directory() {
        let fake_signing_block: Vec<u8> = {
            let mut b = vec![0xAAu8; 4096 - 24];
            b.extend_from_slice(&4088u64.to_le_bytes()); // size-of-block（重复一次）
            b.extend_from_slice(b"APK Sig Block 42");
            b
        };
        assert_eq!(fake_signing_block.len(), 4096);

        let expected_full = super::super::test_support::build_test_zip_with_trailing_gap(&[("a.txt", b"unchanged"), ("b.txt", b"also-unchanged")], &fake_signing_block);

        // 模拟"两次构建、条目完全没变"的场景：old == new（内容层面），走 diff→组装流程，
        // 用真正的 `trailing_gap` + Range 取值逻辑（这里直接切片模拟网络请求）得到
        // `trailing_extra`，验证组装结果不再丢失这一段。
        let info = locate_eocd(&expected_full, 0, expected_full.len() as u64).unwrap();
        let records = parse_central_directory(&expected_full[info.cd_offset as usize..(info.cd_offset + info.cd_size) as usize], info.entry_count).unwrap();

        let mut entry_bytes = Vec::new();
        let mut offsets_and_sizes = Vec::new();
        for r in &records {
            let offset = r.local_header_offset as usize;
            let header_size = local_header_total_size(&expected_full[offset..offset + 64.min(expected_full.len() - offset)]).unwrap();
            let total = header_size as u64 + r.compressed_size as u64;
            entry_bytes.push(expected_full[offset..offset + total as usize].to_vec());
            offsets_and_sizes.push((r.local_header_offset as u64, total));
        }

        let gaps_found = find_gaps(&offsets_and_sizes, info.cd_offset);
        assert_eq!(gaps_found, vec![(offsets_and_sizes.iter().map(|&(o, s)| o + s).max().unwrap(), 4096)], "应该精确识别出插进去的那段模拟签名块的大小和位置");
        let (gap_start, gap_size) = gaps_found[0];
        let trailing_extra = expected_full[gap_start as usize..(gap_start + gap_size) as usize].to_vec();
        assert_eq!(trailing_extra, fake_signing_block);
        let gaps = vec![(gap_start, trailing_extra)];

        let assembled = assemble(&records, &entry_bytes, &gaps, &info.comment).unwrap();
        assert_eq!(assembled, expected_full, "带上间隙字节之后，组装结果必须逐字节等于原文件——这正是之前那个 bug 校验会失败的地方");

        // 独立验证：第三方 zip 库仍然能正常解析（签名块对标准 zip 工具本来就是"看不见"的）。
        let archive = ::zip::ZipArchive::new(std::io::Cursor::new(assembled)).unwrap();
        assert_eq!(archive.len(), 2);
    }

    /// **2026-08-27 真机 `checksum_mismatch` 排查的核心回归测试**：条目**之间**的间隙——不是
    /// 末尾那种（上面那条测试已经覆盖）。构造三个条目，在第一个和第二个之间插入一段模拟的
    /// 孤儿 `PK\x03\x04` 残留数据（真机实测过的真实模式），拿它自己当"旧文件"也当"新文件"
    /// 跑一遍 diff→组装全流程（12859/12859 全部 Reuse 的真机场景就是这样：条目一个没变，
    /// 但间隙还是要正确处理）。断言组装结果逐字节等于原文件。
    #[test]
    fn assemble_preserves_gaps_between_entries_not_just_at_the_end() {
        let orphan_residue: Vec<u8> = {
            // 模拟一个真实观察到的孤儿本地头样式：PK\x03\x04 签名开头，后面跟一段任意数据——
            // 具体字段值不重要（反正 assemble 不解析它，原样当不透明字节搬运），关键是它以
            // 合法的本地头签名开头，跟真机实测的样本一致，不是随便挑的幸运数字。
            let mut b = vec![0x50, 0x4b, 0x03, 0x04];
            b.extend_from_slice(&[0u8; 1000]);
            b
        };

        let entries: Vec<(&str, &[u8], &[u8])> = vec![("a.txt", b"unchanged-a", &[][..]), ("b.txt", b"unchanged-b", &[][..]), ("c.txt", b"unchanged-c", &[][..])];
        // 在 a.txt 和 b.txt 之间插入孤儿残留（interior_gaps 的 (0, ...) 表示"写完下标 0 的
        // 条目之后"），末尾不额外加 trailing gap（专注测"条目之间"这一类）。
        let expected_full = super::super::test_support::build_test_zip_with_gaps(&entries, &[(0, &orphan_residue)], &[]);

        let info = locate_eocd(&expected_full, 0, expected_full.len() as u64).unwrap();
        let records = parse_central_directory(&expected_full[info.cd_offset as usize..(info.cd_offset + info.cd_size) as usize], info.entry_count).unwrap();

        let mut entry_bytes = Vec::new();
        let mut offsets_and_sizes = Vec::new();
        for r in &records {
            let offset = r.local_header_offset as usize;
            let header_size = local_header_total_size(&expected_full[offset..offset + 64.min(expected_full.len() - offset)]).unwrap();
            let total = header_size as u64 + r.compressed_size as u64;
            entry_bytes.push(expected_full[offset..offset + total as usize].to_vec());
            offsets_and_sizes.push((r.local_header_offset as u64, total));
        }

        let gaps_found = find_gaps(&offsets_and_sizes, info.cd_offset);
        assert_eq!(gaps_found.len(), 1, "应该只找到一处间隙（a.txt 和 b.txt 之间那段孤儿残留）");
        let (gap_start, gap_size) = gaps_found[0];
        assert_eq!(gap_size as usize, orphan_residue.len(), "间隙大小应该精确等于插入的孤儿残留长度");
        let gap_bytes = expected_full[gap_start as usize..(gap_start + gap_size) as usize].to_vec();
        assert_eq!(gap_bytes, orphan_residue, "间隙内容应该原样等于插入的孤儿残留");

        let assembled = assemble(&records, &entry_bytes, &[(gap_start, gap_bytes)], &info.comment).unwrap();
        assert_eq!(
            assembled, expected_full,
            "组装结果必须逐字节等于原文件——这是真机 `checksum_mismatch`（0/12859 条目需重拉、\
             却仍然校验不过）的直接根因：旧版本 assemble 会把这段「条目之间」的孤儿残留悄悄压掉"
        );

        // 独立验证：第三方 zip 库仍然能正常解析（孤儿残留对标准 zip 工具本来就是"看不见"的，
        // 它不在任何条目的物理区间内，也不在中央目录列表里）。
        let archive = ::zip::ZipArchive::new(std::io::Cursor::new(assembled)).unwrap();
        assert_eq!(archive.len(), 3);
    }

    #[test]
    fn assemble_rejects_mismatched_record_and_entry_counts() {
        let zip = build_test_zip(&[("a", b"1"), ("b", b"2")]);
        let info = locate_eocd(&zip, 0, zip.len() as u64).unwrap();
        let records = parse_central_directory(&zip[info.cd_offset as usize..(info.cd_offset + info.cd_size) as usize], info.entry_count).unwrap();
        let err = assemble(&records, &[vec![1, 2, 3]], &[], &[]).unwrap_err();
        assert!(err.to_string().contains("不一致"));
    }

    /// **2026-08-27 第三轮复核点名的缺口**：`find_gaps` 对重叠区间"视而不见"（不记间隙，也
    /// 不报错——它只在 `offset > expected` 时插补偿段，负间隙/重叠不会触发这个分支），
    /// 真正兜底的是 `assemble` 里"已写入长度必须严格等于下一段声称的偏移"这条位置校验：
    /// 两个条目物理区间重叠时，写完第一个条目后 `out.len()` 必然超过第二个条目声称的
    /// `local_header_offset`，严格相等校验失败、直接报错，不会悄悄拼出一个物理位置错乱的
    /// 文件。**但这条兜底之前没有任何测试钉着**——删掉 `assemble` 里那段位置校验，
    /// `cargo test -p forge-client --lib pull::` 36 个测试 0 failed，没有一条测试会告诉你
    /// 这个防护消失了。这条测试直接构造两个物理区间重叠的条目（A: [0,100)，B 声称
    /// 偏移 50，跟 A 重叠 50 字节），断言 `assemble` 必须报错。
    #[test]
    fn assemble_rejects_overlapping_entry_ranges() {
        let rec = |name: &str, offset: u32| CdRecord { name: name.to_string(), crc32: 0, compressed_size: 0, local_header_offset: offset, raw: vec![] };
        let records = vec![rec("a", 0), rec("b", 50)];
        // A 的字节长度是 100，声称占据 [0,100)；B 声称起始于 50——跟 A 重叠 [50,100) 这 50
        // 字节。字节内容本身不重要（走不到写中央目录那一步就应该报错），只有长度要紧。
        let entries = vec![vec![0u8; 100], vec![0u8; 20]];
        let err = assemble(&records, &entries, &[], &[]).unwrap_err();
        assert!(
            err.to_string().contains("物理位置校验失败"),
            "两个条目的物理区间重叠时必须报错，不能悄悄拼出一个位置错乱的文件，实际错误: {err}"
        );
    }

    #[test]
    fn assemble_streaming_with_sha256_matches_legacy_assemble_byte_for_byte() {
        let zip = build_test_zip(&[
            ("a.bin", b"alpha-1111"),
            ("b.bin", b"beta-22222"),
            ("c.bin", b"gamma-333333"),
        ]);
        let info = locate_eocd(&zip, 0, zip.len() as u64).unwrap();
        let records = parse_central_directory(
            &zip[info.cd_offset as usize..(info.cd_offset + info.cd_size) as usize],
            info.entry_count,
        )
        .unwrap();

        let mut spans = Vec::new();
        for r in &records {
            let offset = r.local_header_offset as usize;
            let hdr = local_header_total_size(&zip[offset..]).unwrap() as usize;
            spans.push((r.local_header_offset as u64, hdr + r.compressed_size as usize));
        }
        let reuse = vec![
            ReuseSpan { new_offset: spans[0].0, old_offset: spans[0].0, len: spans[0].1 + spans[1].1 },
        ];
        let fetched = vec![(
            spans[2].0,
            &zip[spans[2].0 as usize..spans[2].0 as usize + spans[2].1],
        )];
        let gaps_found = find_gaps(&[(spans[0].0, (spans[0].1 + spans[1].1) as u64), (spans[2].0, spans[2].1 as u64)], info.cd_offset);
        let gap_slices: Vec<(u64, &[u8])> = gaps_found
            .iter()
            .map(|&(s, len)| (s, &zip[s as usize..(s + len) as usize]))
            .collect();

        let (assembled, actual_sha) = assemble_streaming_with_sha256(
            &records,
            zip.len() as u64,
            &reuse,
            &fetched,
            &gap_slices,
            &info.comment,
            |old_offset, dst| {
                dst.copy_from_slice(&zip[old_offset as usize..old_offset as usize + dst.len()]);
                Ok(())
            },
        )
        .unwrap();

        let expected_sha: String = Sha256::digest(&zip).iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(assembled, zip);
        assert_eq!(actual_sha, expected_sha);
    }
}
