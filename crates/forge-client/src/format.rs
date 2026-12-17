//! 传输观测的人类可读格式化——字节数 / 耗时 / 速率。
//!
//! **为什么单独抽出来**：驱动 forge 的是 AI（Claude Code skill），它只能看 stdout；
//! 同步/拉取两条路径都需要在各自的终态输出里报"量 / 时间 / 速度"三要素，两处各写一份
//! 格式化逻辑会导致口径不一致（比如一边 1000 进制一边 1024 进制）。这里是唯一真相源，
//! 同步侧（`cli/run.rs`）与产物拉取侧共用。

use std::time::Duration;

/// 字节数 → 人类可读（`B` / `KiB` / `MiB` / `GiB`），二进制进制（1024），保留 1 位小数；
/// 小于 1 KiB 时按整数字节输出，不带小数点。
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    if bytes < 1024 {
        return format!("{bytes} {}", UNITS[0]);
    }
    let mut value = bytes as f64;
    let mut unit_index = 0;
    while value >= 1024.0 && unit_index < UNITS.len() - 1 {
        value /= 1024.0;
        unit_index += 1;
    }
    format!("{value:.1} {}", UNITS[unit_index])
}

/// 耗时 → 人类可读。60 秒以内直接打秒（1 位小数，如 `0.8s`）；超过 60 秒带分钟（如 `1m05.3s`）。
pub fn format_duration(elapsed: Duration) -> String {
    let secs = elapsed.as_secs_f64();
    if secs < 60.0 {
        format!("{secs:.1}s")
    } else {
        let whole_mins = (secs / 60.0).floor();
        let rem_secs = secs - whole_mins * 60.0;
        format!("{}m{rem_secs:04.1}s", whole_mins as u64)
    }
}

/// 平均吞吐 → 人类可读（如 `1.5 MiB/s`）。
///
/// **除零保护**：`elapsed` 接近 0（极快的同步、或空 diff 走 `mode=none`）时，`bytes / secs`
/// 会除零或产生失真的巨大速率，一律返回 `—` 而不是一个没有意义的数字。
pub fn format_throughput(bytes: u64, elapsed: Duration) -> String {
    let secs = elapsed.as_secs_f64();
    if secs < 0.001 {
        return "—".to_string();
    }
    format!("{}/s", format_bytes((bytes as f64 / secs).round() as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_bytes_stays_in_bytes_under_one_kib() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
    }

    #[test]
    fn format_bytes_switches_units_at_binary_boundaries() {
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(1_258_291), "1.2 MiB");
        assert_eq!(format_bytes(1024 * 1024 * 1024 * 3 / 2), "1.5 GiB");
    }

    #[test]
    fn format_bytes_caps_at_gib_for_huge_values() {
        // 10 TiB 级——不应该越界到不存在的单位，停在 GiB 继续放大数字。
        assert_eq!(format_bytes(10u64 * 1024 * 1024 * 1024 * 1024), "10240.0 GiB");
    }

    #[test]
    fn format_duration_under_a_minute_is_seconds_with_one_decimal() {
        assert_eq!(format_duration(Duration::from_millis(800)), "0.8s");
        assert_eq!(format_duration(Duration::from_secs(59)), "59.0s");
    }

    #[test]
    fn format_duration_at_or_over_a_minute_includes_minutes() {
        assert_eq!(format_duration(Duration::from_secs(65)), "1m05.0s");
        assert_eq!(format_duration(Duration::from_secs(125)), "2m05.0s");
    }

    #[test]
    fn format_throughput_computes_bytes_per_second() {
        assert_eq!(
            format_throughput(1_258_291, Duration::from_millis(800)),
            "1.5 MiB/s"
        );
    }

    #[test]
    fn format_throughput_guards_against_division_by_near_zero_elapsed() {
        assert_eq!(format_throughput(1_000_000, Duration::from_micros(0)), "—");
        assert_eq!(format_throughput(0, Duration::from_secs(0)), "—");
    }
}
