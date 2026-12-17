//! CPU 累计计数读取（T2 主信号）。**不用 load average**——Linux 的 load 含不可中断睡眠，
//! 不是 CPU 时间比例（docs/design/32 §5.1）。
//!
//! 【解析函数是纯函数】`parse_proc_stat` / `parse_cp_time` 只吃文本，所以能在任何平台上
//! 被单测覆盖——真机上"读不到"和"解析错"是两种完全不同的失败，不该混在一个 `unsafe` 调用里。

use super::{CounterSnapshot, ReadResult};

// 【scope 不在这里——它不能由代码断言】同一份 `/proc/stat` 在裸宿主上是全机器计数，在
// lxcfs / 私有 proc 下可能被改写，**只有 T0.1 探针能逐台回答**（32 号 §5.2：「每台验证，
// 不从一台推广全池」）。⇒ 取值来自配置 `[telemetry] cpu_scope`，经 `super::verified_scope()`
// 解析；**未配置 ⇒ 该信号报 `unsupported`**，绝不默认 `execution-host`——那会让满载机器
// 显示成很闲（T2 复核 F1 的裁决）。

/// 定义 id（与 manager 侧 registry 对齐）。
pub fn definition_id() -> &'static str {
    "cpu.busy_ratio"
}

pub fn definition_revision() -> u64 {
    1
}

/// 读一次累计计数。
#[cfg(target_os = "linux")]
pub fn read() -> ReadResult {
    let text = std::fs::read_to_string("/proc/stat").map_err(|e| format!("READ_FAILED: {e}"))?;
    parse_proc_stat(&text)
}

/// macOS：`sysctl -n kern.cp_time` 给的是累计 tick（USER NICE SYS INTR IDLE），
/// 是**累计量**，符合"差分算利用率"的主源要求。用命令而不是新增 Mach 绑定，与 `disk.rs`
/// 用 `df` 同一取舍。
#[cfg(target_os = "macos")]
pub fn read() -> ReadResult {
    let out = std::process::Command::new("sysctl")
        .args(["-n", "kern.cp_time"])
        .output()
        .map_err(|e| format!("READ_FAILED: {e}"))?;
    if !out.status.success() {
        return Err(format!("READ_FAILED: sysctl 退出码 {}", out.status));
    }
    parse_cp_time(&String::from_utf8_lossy(&out.stdout))
}

/// 其他平台：明确报"没有这个能力"，不是"读失败"。
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn read() -> ReadResult {
    Err("UNSUPPORTED_PLATFORM".to_string())
}

/// 解析 Linux `/proc/stat` 的 `cpu ` 汇总行。
///
/// 字段：user nice system idle iowait irq softirq steal guest guest_nice
/// - busy = user+nice+system+irq+softirq+steal（**排除 idle 与 iowait**）
/// - total = busy + idle + iowait
/// - **不重复计 guest**：guest/guest_nice 已经包含在 user/nice 里（内核文档），再加一遍会让
///   busy 虚高。
///
/// 🔴 **`#[cfg_attr]` 不是"等 T5 接线"，是平台可达性的必然结果**（跟本文件其它 `#[allow]`
/// 性质不同，特此单独说明）：本函数**不** cfg 门控，刻意保持任何平台都能编译——目的正是
/// "能在任何平台上被单测覆盖"（文件头原话）。而它的**生产调用方**是 `read()` 的 Linux 分支
/// （§26 行下方）——只有编译到 Linux 时才会被生产代码调用；在 macOS 上编译，它天然只有
/// 测试调用方。`parse_cp_time`（macOS 分支的对应函数）情况完全对称、方向相反。
/// ⇒ 这不是"没接线"，是"接了线，但接的线只在 Linux 上存在"——`cfg_attr` 精确表达这一点，
/// 而不是用一个不分平台的裸 `#[allow(dead_code)]` 把这条判据抹平。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn parse_proc_stat(text: &str) -> ReadResult {
    let line = text
        .lines()
        .find(|l| l.starts_with("cpu "))
        .ok_or_else(|| "PARSE_FAILED: 没有 'cpu ' 汇总行".to_string())?;
    let fields: Vec<&str> = line.split_whitespace().skip(1).collect();
    if fields.len() < 8 {
        return Err(format!("PARSE_FAILED: cpu 行只有 {} 个字段（需要 ≥8）", fields.len()));
    }
    let num = |i: usize| -> Result<u64, String> {
        fields[i]
            .parse::<u64>()
            .map_err(|e| format!("PARSE_FAILED: 第 {} 个字段 {:?} 不是整数: {e}", i + 1, fields[i]))
    };
    let (user, nice, system, idle, iowait, irq, softirq, steal) =
        (num(0)?, num(1)?, num(2)?, num(3)?, num(4)?, num(5)?, num(6)?, num(7)?);
    let busy = user + nice + system + irq + softirq + steal;
    let total = busy + idle + iowait;
    Ok(CounterSnapshot { busy, total })
}

/// 解析 macOS `sysctl -n kern.cp_time` 的输出：`user nice sys intr idle`（5 个累计 tick）。
///
/// 同 `parse_proc_stat` 的 `#[cfg_attr]` 说明，方向相反：本函数的生产调用方是 `read()` 的
/// macOS 分支，只有编译到 macOS 时才被调用。
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn parse_cp_time(text: &str) -> ReadResult {
    let fields: Vec<&str> = text.split_whitespace().collect();
    if fields.len() < 5 {
        return Err(format!("PARSE_FAILED: kern.cp_time 只有 {} 个字段（需要 ≥5）", fields.len()));
    }
    let mut nums = [0u64; 5];
    for (i, slot) in nums.iter_mut().enumerate() {
        *slot = fields[i]
            .parse::<u64>()
            .map_err(|e| format!("PARSE_FAILED: 第 {} 个字段 {:?} 不是整数: {e}", i + 1, fields[i]))?;
    }
    let [user, nice, sys, intr, idle] = nums;
    let busy = user + nice + sys + intr;
    Ok(CounterSnapshot { busy, total: busy + idle })
}

/// 环境提示：本进程是否看起来在容器里。**只用于启动日志**，不参与取值——
/// 它回答不了"读到的 /proc 是宿主的还是容器的"，那是 T0.1 探针的事。
pub fn container_hint() -> Option<String> {
    let mut hints = Vec::new();
    if std::path::Path::new("/.dockerenv").exists() {
        hints.push("/.dockerenv 存在".to_string());
    }
    // 读失败按"没有标记"处理——这只是启动日志的提示，不参与取值，不必因此报错。
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    if cgroup.contains("docker") || cgroup.contains("kubepods") || cgroup.contains("containerd") {
        hints.push(format!("/proc/self/cgroup 含容器标记: {}", cgroup.trim().replace('\n', " | ")));
    }
    if hints.is_empty() { None } else { Some(hints.join("；")) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_proc_stat_排除idle与iowait不重复计guest() {
        // user nice system idle iowait irq softirq steal guest guest_nice
        let text = "cpu  100 20 30 400 50 10 5 15 7 3\ncpu0 1 2 3 4 5 6 7 8 9 10\n";
        let snap = parse_proc_stat(text).unwrap();
        // busy = 100+20+30+10+5+15 = 180（guest 的 7/3 不再加）
        assert_eq!(snap.busy, 180);
        // total = busy + idle 400 + iowait 50 = 630
        assert_eq!(snap.total, 630);
    }

    #[test]
    fn counterproof_guest_重复计入busy会被抓住() {
        let text = "cpu  100 0 0 0 0 0 0 0 40 60\n";
        let snap = parse_proc_stat(text).unwrap();
        assert_eq!(snap.busy, 100, "guest 已含在 user 里，不能再加");
    }

    #[test]
    fn parse_failure_says_which_kind() {
        assert!(parse_proc_stat("cpu0 1 2 3\n").unwrap_err().contains("没有 'cpu ' 汇总行"));
        assert!(parse_proc_stat("cpu  1 2 3\n").unwrap_err().contains("字段"));
        assert!(parse_proc_stat("cpu  a b c d e f g h\n").unwrap_err().contains("不是整数"));
    }

    #[test]
    fn parse_macos_cp_time() {
        let snap = parse_cp_time("1000 5 200 7 9000\n").unwrap();
        assert_eq!(snap.busy, 1212);
        assert_eq!(snap.total, 10_212);
        assert!(parse_cp_time("1 2 3\n").unwrap_err().contains("字段"));
    }

    #[test]
    fn delta_of_two_snapshots_is_utilization() {
        let a = parse_proc_stat("cpu  100 0 100 800 0 0 0 0 0 0\n").unwrap();
        let b = parse_proc_stat("cpu  200 0 200 1000 0 0 0 0 0 0\n").unwrap();
        let busy_delta = b.busy - a.busy;
        let total_delta = b.total - a.total;
        assert_eq!(busy_delta, 200);
        assert_eq!(total_delta, 400);
        assert!((busy_delta as f64 / total_delta as f64 - 0.5).abs() < f64::EPSILON);
    }
}
