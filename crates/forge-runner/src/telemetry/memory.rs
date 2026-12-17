//! 内存读数（T2 第二信号）。**两个平台不是同一口径**，所以 definition 也不同
//! （docs/design/32 §5.3：manager 把原始量映射成政策惩罚，不宣称两个 OS 的量物理等价）。
//!
//! | 平台 | 定义 | 来源 | 量纲 |
//! |---|---|---|---|
//! | Linux | `memory.available_ratio` | `/proc/meminfo` MemAvailable/MemTotal | 0..1 比率 |
//! | macOS | `memory.pressure_level` | `sysctl -n kern.memorystatus_vm_pressure_level` | 1/2/4 档位 |
//!
//! ⚠️ 两个量纲**不可比**：Linux 的比率和 macOS 的档位不能放在同一根曲线上排序。manager 侧
//! registry 各自带 curve；采集侧只保证「原始量 + 单位 + 来源」如实上报。
//!
//! 🔴 **跨平台的后果（team-lead 2026-09-09 裁定，会咬到 T5 与场景表）**：
//! ```
//! Linux   memory.available_ratio   0..1 比率
//! macOS   memory.pressure_level    1/2/4 档位
//! ⇒ registry 各配一条 curve，【不能放在同一根曲线上排序】
//! ⇒ 跨平台比较内存时，比的是【各自曲线映射后的压力值】，不是原始量
//! ```
//! 硬凑成同一口径会制造一个**假的可比性**——比一个不存在的等价量，比不比更糟。
//!
//! ⚠️ macOS 回退方案（`memory_pressure -Q` → `memory.reported_free_ratio`）**本轮不实现**：
//! 它的口径与 Linux 不同，需要独立的曲线与验证（32 号 §5.3），先留白而不是先写死。

/// 本平台内存读数的定义 id。
#[cfg(target_os = "linux")]
pub fn definition_id() -> &'static str {
    "memory.available_ratio"
}
#[cfg(target_os = "macos")]
pub fn definition_id() -> &'static str {
    "memory.pressure_level"
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn definition_id() -> &'static str {
    "memory.unsupported"
}

pub fn definition_revision() -> u64 {
    1
}

/// 静态总内存事实的 definition id。Linux 上与 `memory.available_ratio` 共享同一次读取的
/// 分母；有限 cgroup 时是 cgroup limit，宿主分支时是 MemTotal。
pub const TOTAL_MEMORY_DEFINITION_ID: &str = "system.total_memory_bytes";

// 可见域与 CPU 同理：**不能由代码断言**，取自配置 `[telemetry] memory_scope`，经
// `super::verified_scope()` 解析，未配置 ⇒ `unsupported`（见 `cpu.rs` 里同一段说明）。

/// 聚合方式：内存是**瞬时量**（gauge），不是累计计数，所以取窗口内的最小值——
/// 最保守的一侧（32 号 §4.2 示例里内存用 `min`）。CPU 用 `delta-ratio`。
pub fn aggregation() -> &'static str {
    "min"
}

// ─────────────────────────────────────────────
// 来源标记（team-lead 2026-09-10 裁决：分子分母必须同源）
//
// 【为什么必须进类型而不是靠"注意"】混源的两个方向危险程度完全不同：
//   分子宿主(60G) / 分母 cgroup(8G) = 750%   ⇒ 一眼假
//   分子 cgroup(4G) / 分母宿主(64G) = 6.25%  ⇒ 🔴 **完全合法的数**，静默把好机器摘出池子
// ⇒ 用「>100% 就报错」防它只抓得住第一行。⇒ 来源进类型，**构造 ratio 时不一致就 Err**。
// ─────────────────────────────────────────────

/// 读数的来源。分子分母各带一个，**不一致时构造不出比率**。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadSource {
    /// 宿主全局（`/proc/meminfo`）。
    Host,
    /// 容器自身 cgroup（`memory.max` / `memory.current`）。
    ContainerCgroup,
}

impl ReadSource {
    /// wire 上的 `scope` 取值。
    ///
    /// ⚠️ 容器那个值**不得叫 `execution-host`**——qa 的 E8-b 交叉验证是
    /// 「`memory.max = max` ⇒ `scope == execution-host`；`memory.max = <有限值>` ⇒ `scope !=
    /// execution-host`」。新值叫什么由 runner 侧定（本条），定了同步 manager 与 qa。
    pub fn scope(self) -> &'static str {
        match self {
            ReadSource::Host => "execution-host",
            ReadSource::ContainerCgroup => "execution-container-cgroup",
        }
    }
}

/// 一个带来源的原始量。
///
/// 🔴 **`#[cfg_attr]` 不是"等 T5 接线"，是平台可达性的必然结果**（与本文件其它逻辑门禁性质
/// 不同）：本类型的唯一生产构造点在 `read()` 的 Linux 分支（分子/分母各构造一次喂
/// `available_ratio()`）——macOS 没有 cgroup、也不需要比率型读数，`read()` 的 macOS 分支
/// 从不构造它。只有编译到 Linux 时才有生产调用方；在 macOS 上编译，它天然只有测试构造点。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sourced {
    pub value: u64,
    pub source: ReadSource,
}

/// 已确认**同源**的比率。字段私有 ⇒ 只能经 `available_ratio()` 构造 ⇒ 混源在类型上就进不来。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SourcedRatio {
    ratio: f64,
    source: ReadSource,
    total_bytes: u64,
}

impl SourcedRatio {
    pub fn value(&self) -> f64 {
        self.ratio
    }
    pub fn scope(&self) -> &'static str {
        self.source.scope()
    }
    /// 比率使用的同源分母。有限 cgroup 下是 cgroup limit，宿主分支下是 MemTotal。
    /// 静态 `system.total_memory_bytes` 必须复用这个值，不能另读一个不同域的总量。
    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }
}

/// 一次内存读数。比率型才有混源风险；单值型（macOS 压力档位）没有分子分母。
///
/// 🔴 两个 variant 各自只在**对应平台**被构造（`read()` 的 Linux 分支只产
/// `Ratio`、macOS 分支只产 `Gauge`）——这是平台可达性的必然结果，不是"没接线"：
/// 在 Linux 上编译，`Gauge` 天然只有测试构造点；在 macOS 上编译，`Ratio` 天然只有测试
/// 构造点。`#[cfg_attr]` 分别精确表达各自的可达平台，不用一个不分方向的裸 allow 盖过去。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MemoryReading {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Ratio(SourcedRatio),
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Gauge { value: f64, source: ReadSource, total_bytes: u64 },
}

impl MemoryReading {
    /// 同一次内存读取所使用的总量分母。对 ratio 是动态信号的真实分母；对 macOS gauge
    /// 目前返回平台总内存，供静态事实信号复用同一采样来源。
    pub fn total_bytes(&self) -> u64 {
        match self {
            MemoryReading::Ratio(ratio) => ratio.total_bytes(),
            MemoryReading::Gauge { total_bytes, .. } => *total_bytes,
        }
    }

    /// 这次读数的口径——**Ratio 与 Gauge 用同一个取法**，调用方（T4 的驱动层）不需要
    /// 关心内部是比率还是档位。这是 T4 ⑤ 判定「Host 分支需要本地配置门禁、ContainerCgroup
    /// 分支自验证不需要」时唯一要读的字段：与 `ReadSource::Host.scope()` 比对即可，不用
    /// 匹配 enum 内部形状。
    pub fn scope(&self) -> &'static str {
        match self {
            MemoryReading::Ratio(ratio) => ratio.scope(),
            MemoryReading::Gauge { source, .. } => source.scope(),
        }
    }

    /// 这次读数的数值——同上，统一取法。
    pub fn value(&self) -> f64 {
        match self {
            MemoryReading::Ratio(ratio) => ratio.value(),
            MemoryReading::Gauge { value, .. } => *value,
        }
    }
}

/// 由分子分母构造比率。**同源是硬约束**——不一致 ⇒ `Err`，不出数（`failed`）。
///
/// 同 `Sourced` 的 `#[cfg_attr]` 说明：唯一生产调用方是 `read()` 的 Linux 分支。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn available_ratio(numerator: Sourced, denominator: Sourced) -> Result<SourcedRatio, String> {
    // 🔴 这一行就是不变量本身。mutation 请改这里（改成恒 false）——改 `Err` 的返回值
    // 是抓不住的：两个来源不同的分支可能压根走不到。
    if numerator.source != denominator.source {
        return Err("MIXED_SOURCE".to_string());
    }
    if denominator.value == 0 {
        return Err("ZERO_DENOMINATOR".to_string());
    }
    if numerator.value > denominator.value {
        return Err("NUMERATOR_EXCEEDS_DENOMINATOR".to_string());
    }
    Ok(SourcedRatio {
        ratio: numerator.value as f64 / denominator.value as f64,
        source: numerator.source,
        total_bytes: denominator.value,
    })
}

/// 读一次。
///
/// Linux：**有 cgroup 限额 ⇒ 分子分母都取 cgroup；无限额 ⇒ 都取宿主**（team-lead 裁决：
/// 调度问的是「这台还能不能承载一个新构建」，而构建跑在容器里，超过限额就 OOM，
/// 宿主剩下的内存跟它无关）。
#[cfg(target_os = "linux")]
pub fn read() -> Result<MemoryReading, String> {
    let text = std::fs::read_to_string("/proc/meminfo").map_err(|e| format!("READ_FAILED: {e}"))?;
    let (available_bytes, total_bytes) = parse_meminfo_bytes(&text)?;
    if let Some((max_bytes, current_bytes)) = cgroup_memory_limit_and_current() {
        let numerator = Sourced { value: max_bytes.saturating_sub(current_bytes), source: ReadSource::ContainerCgroup };
        let denominator = Sourced { value: max_bytes, source: ReadSource::ContainerCgroup };
        return available_ratio(numerator, denominator).map(MemoryReading::Ratio);
    }
    let numerator = Sourced { value: available_bytes, source: ReadSource::Host };
    let denominator = Sourced { value: total_bytes, source: ReadSource::Host };
    available_ratio(numerator, denominator).map(MemoryReading::Ratio)
}

/// 读容器自身的内存限额与当前用量；**无限额（`max`）或读不到 ⇒ None**（回落到宿主）。
///
/// 🔴 这一处是「分母取谁」的唯一决定点：`memory.max` 是 `max` 就取宿主，是有限值就取限额。
/// 两者**绝不能混**——混出来的 6.25% 是完全合法的数，没有任何东西会响。
///
/// 🔴 **本函数隐含依赖 `cgroupns=private`（reviewer 2026-09-10 复核指出，此前 0 处文档提及）**：
/// ```
/// 读 /sys/fs/cgroup/memory.max/current
///   ⇒ 隐含假设："进程看到的 /sys/fs/cgroup 就是【这个容器自己的】cgroup"
///   ⇒ 这个假设只在 cgroupns=private 时成立
/// 若容器以 --cgroupns=host 启动：
///   ⇒ 这里读到的是【宿主的】cgroup 视角，不是这个容器的
///   ⇒ 只要宿主本身设了任何 cgroup 限额（哪怕只是 systemd 给某个 slice 设的），
///     本函数就会误判"这是一个有限额的容器"，走自验证分支、不查任何外部配置
///   ⇒ 产出一个【看起来完全正常、自信满满的 Ok 值】，但分子分母都是宿主的、
///     跟这个容器毫无关系——这是一种此前没写过的新失效模式：
///     已知混源（分子/分母来源不同）会被 available_ratio() 的同源检查拦住；
///     这种情况分子分母【都是宿主的 cgroup】⇒ 同源检查通过 ⇒ 但【同源不蕴含正确】。
/// ```
/// ⚠️ **当前状态**：这个前提**只在 runner-linux-3 一台上实测验证过**（33 号 §七未决清单），
/// runner-linux-1/2 未查。⇒ 上面 collector.rs 文件头写的"ContainerCgroup 分支机制上没有歧义"
/// 准确表述应为「**在 cgroupns=private 前提下**机制上没有歧义」——省略前提的那句话本身
/// 没错，但读者会把"机制上"理解成"总是"，而它其实是有条件的。
/// ⚠️ **不在本次改动范围内**：确认"这确实是自己的 cgroup"（比如读 `/proc/self/ns/cgroup`
/// 跟宿主的比对）需要一个新判据，那不该在复核意见里临时定，留给需要时再设计。
#[cfg(target_os = "linux")]
fn cgroup_memory_limit_and_current() -> Option<(u64, u64)> {
    let read = |path: &str| std::fs::read_to_string(path).ok();
    let max_raw = read("/sys/fs/cgroup/memory.max")?;
    let max_raw = max_raw.trim();
    if max_raw == "max" || max_raw.is_empty() {
        return None;
    }
    let max_bytes: u64 = max_raw.parse().ok()?;
    let current_bytes: u64 = read("/sys/fs/cgroup/memory.current")?.trim().parse().ok()?;
    Some((max_bytes, current_bytes))
}

#[cfg(target_os = "macos")]
pub fn read() -> Result<MemoryReading, String> {
    let out = std::process::Command::new("sysctl")
        .args(["-n", "kern.memorystatus_vm_pressure_level"])
        .output()
        .map_err(|e| format!("READ_FAILED: {e}"))?;
    if !out.status.success() {
        return Err(format!("READ_FAILED: sysctl 退出码 {}", out.status));
    }
    let value = parse_pressure_level(&String::from_utf8_lossy(&out.stdout))?;
    let total_bytes = std::process::Command::new("sysctl")
        .args(["-n", "hw.memsize"])
        .output()
        .map_err(|e| format!("READ_FAILED: hw.memsize: {e}"))?;
    if !total_bytes.status.success() {
        return Err(format!("READ_FAILED: hw.memsize 退出码 {}", total_bytes.status));
    }
    let total_bytes = String::from_utf8_lossy(&total_bytes.stdout)
        .trim()
        .parse::<u64>()
        .map_err(|e| format!("PARSE_FAILED: hw.memsize 不是整数: {e}"))?;
    if total_bytes == 0 {
        return Err("PARSE_FAILED: hw.memsize 为 0".to_string());
    }
    // 档位是**单值**，没有分子分母 ⇒ 不存在混源风险（比率型才需要同源约束）。
    Ok(MemoryReading::Gauge { value, source: ReadSource::Host, total_bytes })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn read() -> Result<MemoryReading, String> {
    Err("UNSUPPORTED_PLATFORM".to_string())
}

/// 解析 `/proc/meminfo` 的 MemAvailable/MemTotal。
///
/// 🔴 **不拿 `MemFree + Buffers + Cached` 拼一个"等价可用量"**（32 号 §5.3 明列为"不能做的事"）：
/// 那个拼法把可回收页当成已可用，会系统性高估余量。MemAvailable 是内核自己算的估计值，
/// 口径唯一。
///
/// 同 `parse_proc_stat`（cpu.rs）的 `#[cfg_attr]` 说明：本函数不 cfg 门控（刻意保持任何
/// 平台都能编译、能被单测覆盖），但唯一生产调用方是 `read()` 的 Linux 分支。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn parse_meminfo_bytes(text: &str) -> Result<(u64, u64), String> {
    let field = |name: &str| -> Option<u64> {
        text.lines()
            .find(|l| l.starts_with(name))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse::<u64>().ok())
    };
    let total = field("MemTotal:").ok_or_else(|| "PARSE_FAILED: 没有 MemTotal".to_string())?;
    let available = field("MemAvailable:").ok_or_else(|| "PARSE_FAILED: 没有 MemAvailable".to_string())?;
    if total == 0 {
        return Err("PARSE_FAILED: MemTotal 为 0".to_string());
    }
    if available > total {
        // 内核口径异常（或读到的是被改写的 proc）——宁可报失败也不给一个 >1 的比率。
        return Err(format!("PARSE_FAILED: MemAvailable({available}) > MemTotal({total})"));
    }
    Ok((available * 1024, total * 1024))
}

/// 解析 macOS `kern.memorystatus_vm_pressure_level`：1=normal、2=warning、4=critical。
/// 其它值不是"未知档"，是**口径变了**——报失败，别猜（32 号 §5.3：值域须实测，不能先写死）。
///
/// 同 `parse_cp_time`（cpu.rs）的 `#[cfg_attr]` 说明：唯一生产调用方是 `read()` 的 macOS 分支。
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn parse_pressure_level(text: &str) -> Result<f64, String> {
    let raw = text.trim();
    match raw.parse::<u64>() {
        Ok(v @ (1 | 2 | 4)) => Ok(v as f64),
        Ok(other) => Err(format!("PARSE_FAILED: 未知的 memorystatus_vm_pressure_level={other}")),
        Err(e) => Err(format!("PARSE_FAILED: {raw:?} 不是整数: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(value: u64) -> Sourced {
        Sourced { value, source: ReadSource::Host }
    }
    fn cgroup(value: u64) -> Sourced {
        Sourced { value, source: ReadSource::ContainerCgroup }
    }

    #[test]
    fn parse_meminfo_uses_memavailable_不拼凑() {
        let text = "MemTotal:       16000000 kB\nMemFree:         1000000 kB\nMemAvailable:    4000000 kB\nBuffers:          500000 kB\nCached:          2000000 kB\n";
        let (available, total) = parse_meminfo_bytes(text).unwrap();
        let ratio = available_ratio(host(available), host(total)).unwrap();
        assert!((ratio.value() - 0.25).abs() < 1e-9);
        // 若实现改成 (MemFree+Buffers+Cached)/MemTotal = 0.21875，本断言会红。
        assert!((ratio.value() - 0.21875).abs() > 1e-6, "不能用拼凑量冒充 MemAvailable");
    }

    #[test]
    fn counterproof_缺字段与口径异常都报失败() {
        assert!(parse_meminfo_bytes("MemTotal: 100 kB\n").unwrap_err().contains("MemAvailable"));
        assert!(parse_meminfo_bytes("MemAvailable: 100 kB\n").unwrap_err().contains("MemTotal"));
        assert!(parse_meminfo_bytes("MemTotal: 0 kB\nMemAvailable: 0 kB\n").unwrap_err().contains("为 0"));
        let bad = parse_meminfo_bytes("MemTotal: 100 kB\nMemAvailable: 200 kB\n").unwrap_err();
        assert!(bad.contains("MemAvailable(200) > MemTotal(100)"));
    }

    #[test]
    fn parse_macos_pressure_level_未知值报失败() {
        assert_eq!(parse_pressure_level("1\n").unwrap(), 1.0);
        assert_eq!(parse_pressure_level("2").unwrap(), 2.0);
        assert_eq!(parse_pressure_level("4").unwrap(), 4.0);
        assert!(parse_pressure_level("3").unwrap_err().contains("未知"));
        assert!(parse_pressure_level("normal").unwrap_err().contains("不是整数"));
    }

    // ── 同源不变量（team-lead 2026-09-10 裁决）──

    #[test]
    fn same_source_ratio_is_ok() {
        let r = available_ratio(host(4_000), host(16_000)).unwrap();
        assert!((r.value() - 0.25).abs() < 1e-9);
        assert_eq!(r.scope(), "execution-host");
        let r = available_ratio(cgroup(4_000), cgroup(8_000)).unwrap();
        assert!((r.value() - 0.5).abs() < 1e-9);
        assert_eq!(r.scope(), "execution-container-cgroup");
    }

    /// 🔴 **反证：混源必须 Err，不许照算**（两个方向都测）。
    /// 危险的那个方向是「分子 cgroup / 分母宿主」——它算出 6.25% 这种**完全合法**的数，
    /// 静默把一台好机器摘出池子。
    #[test]
    fn counterproof_mixed_source_is_rejected_both_directions() {
        assert_eq!(
            available_ratio(cgroup(4_000), host(64_000)).unwrap_err(),
            "MIXED_SOURCE",
            "分子取容器、分母取宿主 ⇒ 会算出 6.25% 这种合法的假数"
        );
        assert_eq!(
            available_ratio(host(60_000), cgroup(8_000)).unwrap_err(),
            "MIXED_SOURCE",
            "分子取宿主、分母取容器 ⇒ 会算出 750%"
        );
    }

    #[test]
    fn counterproof_zero_and_over_denominator_are_rejected() {
        assert_eq!(available_ratio(host(0), host(0)).unwrap_err(), "ZERO_DENOMINATOR");
        assert_eq!(
            available_ratio(host(9_000), host(8_000)).unwrap_err(),
            "NUMERATOR_EXCEEDS_DENOMINATOR"
        );
    }

    /// E8-b 的交叉验证靠这条：容器来源的 scope **不得**等于 `execution-host`。
    #[test]
    fn cgroup_scope_differs_from_host_scope() {
        assert_ne!(ReadSource::ContainerCgroup.scope(), ReadSource::Host.scope());
        assert_eq!(ReadSource::Host.scope(), "execution-host");
    }

    // ── MemoryReading::scope()/value()（T4 ⑤ 的读取入口）──

    #[test]
    fn memory_reading_scope_and_value_统一取法_ratio分支() {
        let ratio = available_ratio(host(4_000), host(16_000)).unwrap();
        let reading = MemoryReading::Ratio(ratio);
        assert_eq!(reading.scope(), "execution-host");
        assert!((reading.value() - 0.25).abs() < 1e-9);
    }

    #[test]
    fn memory_reading_scope_and_value_统一取法_gauge分支() {
        let reading = MemoryReading::Gauge { value: 2.0, source: ReadSource::Host, total_bytes: 16_000 };
        assert_eq!(reading.scope(), "execution-host");
        assert_eq!(reading.value(), 2.0);
    }

    #[test]
    fn counterproof_cgroup来源的reading_scope不等于host() {
        // T4 ⑤ 非对称门禁的判定就靠这条不等式：ContainerCgroup 分支必须能跟 Host 分支
        // 区分开——分不开就没法只放行自验证的那一半。
        let ratio = available_ratio(cgroup(4_000), cgroup(8_000)).unwrap();
        let reading = MemoryReading::Ratio(ratio);
        assert_ne!(reading.scope(), ReadSource::Host.scope());
        assert_eq!(reading.scope(), "execution-container-cgroup");
    }
}
