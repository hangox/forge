//! `#[cfg(test)]` 专用——`apk_delta`/`orchestrate` 两边的测试都需要"构造一个已知内容的
//! 小 ZIP"这个夹具，抽到一个地方，不重复写两份（重复的测试夹具本身也是一种出错面：两份
//! 稍微写岔了，测试断言的"预期"就不再可信）。
//!
//! 【与 team-lead 无关的顺手修复】`#![cfg(test)]` 原来在这里重复了一遍 `pull/mod.rs` 的
//! `mod test_support` 声明处已经有的 `#[cfg(test)]`——clippy 新版本的 `duplicated_attributes`
//! lint 会把这个判成 error，挡住 `--all-targets` 整个跑不起来（在 HEAD 上不带任何改动也能
//! 复现，不是这次改动引入的）。两个 cfg 属性语义完全等价（都是"只在 test 构建时编译这个
//! 模块"），删掉这一份不改变任何行为，只是去重。
use std::io::Write;

const EOCD_SIGNATURE: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
const CD_SIGNATURE: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
const LOCAL_HEADER_SIGNATURE: [u8; 4] = [0x50, 0x4b, 0x03, 0x04];

/// 手写的标准 CRC-32（IEEE 802.3 多项式）——**故意不用 `crc32fast`/`flate2` 这类外部
/// crate**，避免测试夹具跟生产代码/其它测试可能共享的实现产生"自证"关系（团队长在 #57
/// 评审里点名的独立验证原则，对测试夹具本身同样适用）。
pub(crate) fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFFFFFF;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB88320 & mask);
        }
    }
    !crc
}

/// 构造一个只用 `Stored`（不压缩）方式的小 ZIP——我们的生产代码从不关心压缩算法本身，
/// 只搬运字节，`Stored` 最简单、最不容易在测试夹具自己身上引入 bug。
pub(crate) fn build_test_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    build_test_zip_with_trailing_gap(entries, &[])
}

/// 跟 `build_test_zip` 一样，但在"最后一个条目"和"中央目录"之间插入 `trailing_gap` 这段
/// 原始字节——专门用来复现真实 APK 里 APK Signing Block 那种"中央目录完全不引用、物理上
/// 卡在条目区和中央目录之间"的结构（#57 real-world 测试撞见过、修过的那个真 bug：组装时
/// 完全丢弃这段区间会导致 sha256 100% 对不上，见 `apk_delta::trailing_gap` 文档注释）。
pub(crate) fn build_test_zip_with_trailing_gap(entries: &[(&str, &[u8])], trailing_gap: &[u8]) -> Vec<u8> {
    let with_extra: Vec<(&str, &[u8], &[u8])> = entries.iter().map(|&(name, data)| (name, data, &[][..])).collect();
    build_test_zip_with_local_extra(&with_extra, trailing_gap)
}

/// 跟 `build_test_zip_with_trailing_gap` 一样，但每个条目的 **local file header** 额外带一段
/// 可指定的 `extra` 字段字节——真实 APK 里 zipalign 就是靠这个字段给条目塞对齐 padding，
/// **padding 长度/内容由条目在文件里的绝对物理偏移决定，不是条目内容的函数**：同一份内容
/// （因此 CRC32 相同）在两次构建之间，只要前面随便哪个条目大小变了、导致这个条目的物理偏移
/// 跟着变，zipalign 为了维持对齐就要重新算 padding，算出来的字节大概率跟旧文件里的不一样。
/// 用来复现/验证"diff_entries 只比较 CRC32，`Reuse` 时却把旧文件的完整原始字节（含这段
/// extra）直接搬过去"这类 bug——中央目录记录里的 extra 字段是独立的一份（`extra_len` 固定
/// 传 0，不跟着 local header 变），这本来就是标准 ZIP 格式里 local header 和 central
/// directory 的 extra 字段互相独立这个事实，不是测试夹具的简化。
pub(crate) fn build_test_zip_with_local_extra(entries: &[(&str, &[u8], &[u8])], trailing_gap: &[u8]) -> Vec<u8> {
    build_test_zip_with_gaps(entries, &[], trailing_gap)
}

/// 【2026-08-27 真机 checksum_mismatch 排查加的第三个夹具变体】跟 `build_test_zip_with_local_extra`
/// 一样，但额外支持在"某个条目写完之后、下一个条目开始之前"插入一段任意字节——专门用来复现
/// 真实 APK 里"条目与条目之间也可能有中央目录完全不认识的孤儿数据"这种结构（AGP/zipflinger
/// 增量打包"追加写新条目、不删旧条目物理字节"留下的残留，真机验证过：12859 个条目里 7 处
/// 这种间隙，起始字节都是孤儿 `PK\x03\x04` 本地头，总计 9,110,799 字节——`docs/client/07`
/// 记录的"已知限制 #68"）。旧的 `build_test_zip_with_trailing_gap` 只能在**最后一个条目之后**
/// 插入间隙（对应 APK Signing Block 那种结构），完全没有能力构造"条目中间"的间隙，
/// 这正是那次真机 bug 的盲区——`interior_gaps` 就是为了补上这个盲区加的。
///
/// `interior_gaps`：`(insert_after_entry_index, gap_bytes)` 列表，`insert_after_entry_index`
/// 是 0-based 的条目下标，`gap_bytes` 会紧跟在该条目的本地头+数据之后、下一个条目（或
/// `trailing_gap`）之前原样写入。
pub(crate) fn build_test_zip_with_gaps(entries: &[(&str, &[u8], &[u8])], interior_gaps: &[(usize, &[u8])], trailing_gap: &[u8]) -> Vec<u8> {
    let mut buf = std::io::Cursor::new(Vec::new());
    let mut local_offsets = Vec::new();
    for (index, (name, data, extra)) in entries.iter().enumerate() {
        local_offsets.push(buf.position());
        let crc = crc32(data);
        buf.write_all(&LOCAL_HEADER_SIGNATURE).unwrap();
        buf.write_all(&20u16.to_le_bytes()).unwrap();
        buf.write_all(&0u16.to_le_bytes()).unwrap();
        buf.write_all(&0u16.to_le_bytes()).unwrap();
        buf.write_all(&0u16.to_le_bytes()).unwrap();
        buf.write_all(&0u16.to_le_bytes()).unwrap();
        buf.write_all(&crc.to_le_bytes()).unwrap();
        buf.write_all(&(data.len() as u32).to_le_bytes()).unwrap();
        buf.write_all(&(data.len() as u32).to_le_bytes()).unwrap();
        buf.write_all(&(name.len() as u16).to_le_bytes()).unwrap();
        buf.write_all(&(extra.len() as u16).to_le_bytes()).unwrap();
        buf.write_all(name.as_bytes()).unwrap();
        buf.write_all(extra).unwrap();
        buf.write_all(data).unwrap();
        for &(gap_index, gap_bytes) in interior_gaps {
            if gap_index == index {
                buf.write_all(gap_bytes).unwrap();
            }
        }
    }
    buf.write_all(trailing_gap).unwrap();
    let cd_start = buf.position();
    for ((name, data, _extra), &offset) in entries.iter().zip(local_offsets.iter()) {
        let crc = crc32(data);
        buf.write_all(&CD_SIGNATURE).unwrap();
        buf.write_all(&20u16.to_le_bytes()).unwrap();
        buf.write_all(&20u16.to_le_bytes()).unwrap();
        buf.write_all(&0u16.to_le_bytes()).unwrap();
        buf.write_all(&0u16.to_le_bytes()).unwrap();
        buf.write_all(&0u16.to_le_bytes()).unwrap();
        buf.write_all(&0u16.to_le_bytes()).unwrap();
        buf.write_all(&crc.to_le_bytes()).unwrap();
        buf.write_all(&(data.len() as u32).to_le_bytes()).unwrap();
        buf.write_all(&(data.len() as u32).to_le_bytes()).unwrap();
        buf.write_all(&(name.len() as u16).to_le_bytes()).unwrap();
        buf.write_all(&0u16.to_le_bytes()).unwrap();
        buf.write_all(&0u16.to_le_bytes()).unwrap();
        buf.write_all(&0u16.to_le_bytes()).unwrap();
        buf.write_all(&0u16.to_le_bytes()).unwrap();
        buf.write_all(&0u32.to_le_bytes()).unwrap();
        buf.write_all(&(offset as u32).to_le_bytes()).unwrap();
        buf.write_all(name.as_bytes()).unwrap();
    }
    let cd_size = buf.position() - cd_start;
    buf.write_all(&EOCD_SIGNATURE).unwrap();
    buf.write_all(&0u16.to_le_bytes()).unwrap();
    buf.write_all(&0u16.to_le_bytes()).unwrap();
    buf.write_all(&(entries.len() as u16).to_le_bytes()).unwrap();
    buf.write_all(&(entries.len() as u16).to_le_bytes()).unwrap();
    buf.write_all(&(cd_size as u32).to_le_bytes()).unwrap();
    buf.write_all(&(cd_start as u32).to_le_bytes()).unwrap();
    buf.write_all(&0u16.to_le_bytes()).unwrap();
    buf.into_inner()
}
