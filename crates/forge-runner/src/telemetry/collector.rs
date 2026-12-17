//! 采集循环的驱动层（docs/design/33 §五 T4 ②+⑤）：把 `cpu.rs`/`memory.rs` 的原始读数，经
//! scope 校验门禁，喂进 `WindowAggregator`/`GaugeAggregator`，产出的样本落进 `SampleBuffer`。
//! **不上报**——POST /samples 是 T5 的事，见 `telemetry/mod.rs` 文件头「与心跳的隔离」。
//!
//! 【为什么 ⑤ 必须在 ② 之前】（33 号文档原话）：如果先接上采集循环、scope 校验后补，中间会
//! 出现「scope 未接、信号硬编码成 ok」的窗口——**那个窗口的行为跟正确实现同形**（配置了会
//! 报值这条路径上两者确实一样；唯一能露馅的地方是"没配置会不会报值"）。本文件把 scope 判定
//! 做成**构造时就决定好、构造之后不可绕过**的形态：`Active` 模式下的聚合器只有在 scope 判定
//! 通过后才会被创建；`Unsupported` 模式下压根不存在聚合器可用，不存在"忘了查 scope 就先报
//! 了个值"这种时序漏洞——是类型结构本身挡住了它，不是靠调用顺序的约定。
//!
//! 【CPU 与内存的 scope 判定不对称，这是本模块最容易被读错的地方】
//! - **CPU**：`cpu.rs` 完全没有能力判断自己读到的是宿主还是容器视角——scope 100% 来自外部
//!   配置（T0.1 探针 + `[telemetry] cpu_scope`），不查配置就不可能知道，且这个判定在**整个
//!   进程生命周期内不会变**（配置只在启动时加载一次）。
//! - **内存**：`memory.rs::read()` 在**有 cgroup 限额**时已经自己确定用 `ContainerCgroup`
//!   （读 `/sys/fs/cgroup/memory.max`+`memory.current`，**在 `cgroupns=private` 前提下**
//!   机制上没有歧义、不依赖任何外部验证——见 `memory.rs` 里 `cgroup_memory_limit_and_current()`
//!   的文档，那里详细记了 `--cgroupns=host` 时这个前提会怎样悄悄不成立、以及这个前提当前
//!   只在 runner-linux-3 一台实测过（reviewer 2026-09-10 复核指出，此前这句话省略了前提，
//!   读者容易把"机制上"理解成"总是"）；只有**无限额、退回宿主 `/proc/meminfo`** 的分支才是
//!   T0.1 要验证的那种"我们不确定这是不是真的宿主值"。
//!   ⇒ 内存只在落到 Host 分支（或探测读失败、拿不准）时才查 `memory_scope` 配置，
//!   ContainerCgroup 分支自验证、不查配置——为了"看起来统一"而让已经自证的分支也去挡一层
//!   它不需要的门，只会在 T0.1 已经验过 cgroup 有限额的机器上，无谓地把明明可信的值判成
//!   unsupported。
//!
//! 【已知简化，会写进 T4 完成报告】内存的 Active/Unsupported 判定只在**采集器构造 /
//! `reset_for_new_plan` 那一刻**做一次探测读，此后固定，不随每次 tick 重新判定——现实里
//! cgroup 限额是容器启动时定的，运行期几乎不会变；若真的动态变化，本实现在下一次计划变更
//! 之前不会跟着切换判定。T5 若要精确处理这个边界，需要把判定挪进每个 tick。
//!
//! 【平台不支持的处理】`cpu.rs`/`memory.rs` 在非 linux/非 macos 目标上的 `read()` 无条件
//! 返回 `Err("UNSUPPORTED_PLATFORM")`。聚合器的 `observe()` 只有二态 `Result<T,String>`，
//! 若放任这个 `Err` 流进去会被归类成 `Failed`——而它的真实含义是 `Unsupported`（Failed 要
//! 查探针，Unsupported 要查适配方向，两者修复路径不同）。本文件用**编译期**
//! `cfg!(any(target_os = "linux", target_os = "macos"))` 在驱动层短路，压根不让聚合器看见
//! 这次读，不做运行时字符串嗅探（`if err == "UNSUPPORTED_PLATFORM"`）——那种写法脆弱，
//! `cpu.rs`/`memory.rs` 的错误文案一改就失配。

use std::time::{Duration, Instant};

use super::{
    GaugeAggregator, ReadResult, SCOPE_NOT_VERIFIED, Sample, SampleIdentity, SampleStatus,
    WindowAggregator, cpu, memory, new_collector_epoch, system, verified_scope,
};
use memory::{MemoryReading, ReadSource};

/// 平台是否具备这套遥测**任何一个**信号的采集能力（编译期常量，不是运行时探测）。
const PLATFORM_SUPPORTS_TELEMETRY: bool = cfg!(any(target_os = "linux", target_os = "macos"));

/// 平台不支持时统一用的错误码——直接复用 `cpu.rs`/`memory.rs` 自己 `read()` 已经在用的
/// 字符串，不再造第二个名字（同一件事只应该有一个名字，见 mod.rs 里 `SCOPE_NOT_VERIFIED`
/// 的"单一真相源"注释，同一条纪律）。
const UNSUPPORTED_PLATFORM: &str = "UNSUPPORTED_PLATFORM";

/// scope 未经验证（本地未配置 / T0.1 未做 / 平台不支持）时，wire 上填的哨兵 `scope` 值。
///
/// 🔴 **这是本文件唯一没有设计文档规定数值、由我自行判断决定的字段**：wire 要求 `scope`
/// 恒为非空 ≤32 字符（`manager/schema/telemetry.ts:129`），即使 `status=unsupported` 也不
/// 例外，但文档没写"没有 scope 时填什么"。选这个值的理由：
/// ① 与 `errorCode` 里的 `SCOPE_NOT_VERIFIED`/`UNSUPPORTED_PLATFORM` 区分开——不是把同一个
///    诊断字符串塞进两个字段；
/// ② T4 不上报（不 POST /samples），这个字符串**现在不会出现在生产 wire 上**——T5 真正开始
///    上报时如果这个选择不合适，改起来零迁移成本（没有任何已发出去的历史数据用过这个值）。
///
/// 🔴 **T5 前提（team-lead 2026-09-10 裁决，落点必须在这里——改 registry 的人不会去翻文档，
/// 但会路过这个常量）**：manager 的 definition registry 必须把 `"unverified"` 收进**合法
/// scope 值集合**，否则会产生一次自我矛盾：runner 说"这条没配置"
/// （`status=unsupported, errorCode=SCOPE_NOT_VERIFIED`），而 registry 因为不认识
/// `"unverified"` 这个 scope 值，会在接收时再打一次 `errorCode=UNKNOWN_SCOPE`
/// ——两个诊断码互相矛盾，一台"没配"的机器会在 manager 侧显示成"配错了"。
/// 两种情况用 `errorCode` 区分（`scope` 字段不承担这个职责）：
/// ```
/// 未配置    scope="unverified"   status=unsupported   errorCode=SCOPE_NOT_VERIFIED
/// 配错了    scope=<那个错值>      status=unsupported   errorCode=UNKNOWN_SCOPE
///                 ↑ scope 字段仍保留"他配的是什么"，排查时有用，不需要为此放宽 schema
/// ```
pub const UNVERIFIED_SCOPE: &str = "unverified";

/// 每次 `apply_plan` 重建/重置一个信号的采集器之后打印一行——`new_collector_epoch()`
/// 文档建议的落点（"可读性用日志解决，别把可读性编码进值本身"）。`None` 表示该信号这次
/// 没有被计划提及，采集器已被摘掉。
fn log_collector_state(signal: &str, state: Option<(&SampleIdentity, &str)>) {
    match state {
        Some((identity, collector_epoch)) => tracing::info!(
            signal,
            instance_id = identity.instance_id,
            scope = identity.scope,
            collector_epoch,
            "遥测采集器已（重）建"
        ),
        None => tracing::debug!(signal, "计划里没有该信号，采集器已摘掉"),
    }
}

/// 计划里的一条实例——从 `forge_proto` 生成的 wire 类型转换而来的本地表示（脱去 typify 的
/// newtype 包装）。驱动层不直接依赖生成类型，单测能用普通字面量构造，不用拼 wire newtype。
#[derive(Debug, Clone)]
pub struct PlanInstance {
    pub instance_id: String,
    pub definition_id: String,
    pub definition_revision: u64,
    pub interval_ms: u64,
    pub window_ms: u64,
    pub retained_windows: usize,
}

/// unsupported 诊断的重发间隔——**独立于计划的 window/interval 参数，不能借用它们**：
/// window/interval 描述的是"真实信号的聚合节奏"，这里描述的是"一条静态诊断多久重新公告
/// 一次"，是两个不同的概念；硬套 window 会让"低频"退化成跟正常 ok 值一样频繁，重新变成
/// 刷屏（team-lead 2026-09-10 明确要求：不能把"只发一次"直接改成"每窗口一次"，那个 once
/// 当初是为了避免刷屏，理由仍然成立）。
///
/// 5 分钟是显式选的折中：比正常样本节奏（通常秒级到十几秒级）慢得多，维持"降噪"的初衷；
/// 同时短到人工排障能接受——manager 一次重启，最多 5 分钟内会重新收到这条诊断，不会像
/// 原来那样永久丢失。
///
/// 🔴 **这条常量存在的直接原因**（reviewer 2026-09-10 复核 `9ed6bd9` 发现的缺陷，链路
/// 完整、逐条核实过、无反证）：
/// ```
/// ① UnsupportedOnce 原来"只发一次"（emitted: bool）
/// ② apply_plan() 在 revision 不变时直接早退，不会走到 reset()，emitted 不会被清零
/// ③ planRevision 是纯内容派生的 sha256（manager/src/routes/runner-telemetry.ts），
///    manager 重启前后对同一份 CURRENT_PLAN_INSTANCES 算出逐字节相同的 revision
/// ④ HeartbeatRequest/Response 里没有任何字段能把这条诊断捎带出来
/// ⇒ manager 一旦重启（内存态 TelemetrySampleStore 清空），这条 unsupported 诊断
///    永久消失——runner 不会再发第二次，manager 也没有别的渠道能知道这件事
/// ```
/// 这是「让计划第一次非空」这次改动**新激活**的一条路径：计划为空时根本不产生这条诊断，
/// 也就无所谓丢（§㊻ 同族：一段代码第一次真正可达，发生在另一处改动之后）。
const UNSUPPORTED_REEMIT_INTERVAL: Duration = Duration::from_secs(300);

/// 结构性不可用时的"低频重发"状态机：scope 未验证/平台不支持是一个**静态事实**，不是需要
/// 持续测量的时间序列——不必每个 tick 都重复同一句"我不知道"，但也不能真的只发一次：
/// manager 侧是内存态仓库，随时可能重启并丢光已知状态，这条诊断必须能在有界时间内被
/// 重新观察到（见 `UNSUPPORTED_REEMIT_INTERVAL` 的文档）。
///
/// ⚠️ 这与"四态设计要求非 ok 不能被静默丢弃"并不矛盾：静默丢弃指的是"该报却完全不报"，
/// 这里是"报过之后，低频地重新报同一句话"，不是"报过一次就永远不再报"。
struct UnsupportedOnce {
    code: String,
    window: Duration,
    aggregation: &'static str,
    /// 上一次产出诊断样本的时刻——`None` 表示自本采集器实例构造/换计划以来还没产出过
    /// （含刚 `reset()` 完，立即允许再发一条）。
    last_emitted_at: Option<Instant>,
    /// 下一次产出样本要用的 sample_seq——单调递增。
    ///
    /// 🔴 **这个字段要防的冲突场景，和"reset() 要不要清零它"是两件不同的事——reviewer
    /// 2026-09-10 复核指出上一版注释把两者揉在一起讲，容易让下一个读者以为"reset 不清零"
    /// 本身是防冲突所必须的，拆开说清楚**：
    ///
    /// ① **`next_seq` 真正要防的冲突，发生在 `tick()` 内部、同一个 `collector_epoch` 生命
    ///    周期之内**：manager 侧 `dedupKey` 是 `(runnerId, instanceId, definitionId,
    ///    definitionRevision, collectorEpoch, sampleSeq)` 六元组（`telemetry-sample-store.ts`）。
    ///    同一个采集器实例（同一个 `collector_epoch`）在 `UNSUPPORTED_REEMIT_INTERVAL` 之后
    ///    低频重发时，如果 `sample_seq` 恒为 1，两次重发的 dedupKey 完全相同——而每次真实
    ///    发送时 `age_ms` 由本地缓冲驻留时长现场算出、两次几乎不可能相同，`sameContent`
    ///    大概率判 false，于是重发被判 `rejected/conflicting-content`，触发一条本不该出现
    ///    的告警（runner 侧 `main.rs` 那条"部分遥测样本被 manager 拒绝"日志，语义是"真的
    ///    冲突"，被这里的正常重发误触发就是噪音）。**这才是 `next_seq` 必须递增的理由。**
    ///
    /// ② **`reset()`（换计划）时"要不要把 `next_seq` 清零回 1"，唯一性不靠它决定**——
    ///    `reset()` 同时会把 `collector_epoch` 换新（见下方字段），dedupKey 六元组因为
    ///    epoch 变了，天然不会跟换计划前的任何记录冲突，`next_seq` 从哪个数继续都不影响
    ///    这一点。选择**不清零**，理由是跟 `WindowAggregator`/`GaugeAggregator` 的 `seq`
    ///    对齐同一条既定纪律（"序号必须继续单调，不能因为换计划回到 1"，见 `mod.rs` 里
    ///    那条同名断言的测试）——这是**风格/语义一致性**的理由，不是"防冲突所必须"。
    ///
    /// 只有全新 `new()` 才从 1 开始。
    next_seq: u64,
    /// 同样遵守"实例重建必须换新 epoch"这条唯一要求——即使这里没有真正的聚合器，
    /// 每次 `reset`（=一次实例重建）也要换新，跟 `WindowAggregator`/`GaugeAggregator`
    /// 同一条纪律，不因为"没有聚合器"就把这条要求也一起省掉。
    collector_epoch: String,
}

impl UnsupportedOnce {
    fn new(code: String, window: Duration, aggregation: &'static str) -> Self {
        Self { code, window, aggregation, last_emitted_at: None, next_seq: 1, collector_epoch: new_collector_epoch() }
    }

    /// 计划变更：按「实例重建」处理——换新 epoch、立即允许再发一条（新计划下这条诊断可能
    /// 本身就是新的信息：比如换了 collector 参数但 scope 仍未验证）。`next_seq` 不清零，
    /// 理由见该字段的文档。
    fn reset(&mut self, code: String, window: Duration, aggregation: &'static str) {
        self.code = code;
        self.window = window;
        self.aggregation = aggregation;
        self.last_emitted_at = None;
        self.collector_epoch = new_collector_epoch();
    }

    /// 低频重发，不是真正的"只发一次"——`now` 由调用方传入（跟 `WindowAggregator::observe`/
    /// `GaugeAggregator::observe` 同一条可测性纪律：时间由参数传入，本方法不自己 sleep/
    /// 查系统时钟）。
    fn tick(&mut self, now: Instant, identity: &SampleIdentity) -> Option<Sample> {
        let should_emit = match self.last_emitted_at {
            None => true,
            Some(last) => now.saturating_duration_since(last) >= UNSUPPORTED_REEMIT_INTERVAL,
        };
        if !should_emit {
            return None;
        }
        self.last_emitted_at = Some(now);
        let seq = self.next_seq;
        self.next_seq += 1;
        Some(Sample {
            instance_id: identity.instance_id.clone(),
            definition_id: identity.definition_id.clone(),
            definition_revision: identity.definition_revision,
            collector_epoch: self.collector_epoch.clone(),
            sample_seq: seq,
            age_ms: 0,
            window_ms: self.window.as_millis() as u64,
            aggregation: self.aggregation.to_string(),
            scope: identity.scope.clone(),
            status: SampleStatus::Unsupported(self.code.clone()),
        })
    }
}

/// 静态事实值采集器：构造时得到一个值，之后只按低频间隔重复公告。
///
/// 它不使用窗口聚合器——核数/总内存不是时间序列。仍然递增 sample_seq、复用同一
/// collector_epoch，确保 manager 重启后重新收到的是同一实例的新公告，而不是 duplicate。
struct ConstantGauge {
    identity: SampleIdentity,
    value: f64,
    interval: Duration,
    window_ms: u64,
    aggregation: &'static str,
    last_emitted_at: Option<Instant>,
    next_seq: u64,
    collector_epoch: String,
}

impl ConstantGauge {
    fn new(identity: SampleIdentity, value: f64, interval: Duration) -> Self {
        Self {
            identity,
            value,
            interval,
            window_ms: 1,
            aggregation: "single-fresh",
            last_emitted_at: None,
            next_seq: 1,
            collector_epoch: new_collector_epoch(),
        }
    }

    fn tick(&mut self, now: Instant) -> Option<Sample> {
        let should_emit = match self.last_emitted_at {
            None => true,
            Some(last) => now.saturating_duration_since(last) >= self.interval,
        };
        if !should_emit {
            return None;
        }
        self.last_emitted_at = Some(now);
        let sample = Sample {
            instance_id: self.identity.instance_id.clone(),
            definition_id: self.identity.definition_id.clone(),
            definition_revision: self.identity.definition_revision,
            collector_epoch: self.collector_epoch.clone(),
            sample_seq: self.next_seq,
            age_ms: 0,
            window_ms: self.window_ms,
            aggregation: self.aggregation.to_string(),
            scope: self.identity.scope.clone(),
            status: SampleStatus::Ok(self.value),
        };
        self.next_seq += 1;
        Some(sample)
    }

    fn collector_epoch(&self) -> &str {
        &self.collector_epoch
    }
}

#[derive(Clone, Copy)]
enum StaticDiagnosticStatus {
    Unsupported,
    Failed,
}

struct StaticDiagnostic {
    identity: SampleIdentity,
    code: String,
    status: StaticDiagnosticStatus,
    last_emitted_at: Option<Instant>,
    next_seq: u64,
    collector_epoch: String,
}

impl StaticDiagnostic {
    fn new(identity: SampleIdentity, code: String, status: StaticDiagnosticStatus) -> Self {
        Self {
            identity,
            code,
            status,
            last_emitted_at: None,
            next_seq: 1,
            collector_epoch: new_collector_epoch(),
        }
    }

    fn tick(&mut self, now: Instant) -> Option<Sample> {
        let should_emit = match self.last_emitted_at {
            None => true,
            Some(last) => now.saturating_duration_since(last) >= UNSUPPORTED_REEMIT_INTERVAL,
        };
        if !should_emit {
            return None;
        }
        self.last_emitted_at = Some(now);
        let status = match self.status {
            StaticDiagnosticStatus::Unsupported => SampleStatus::Unsupported(self.code.clone()),
            StaticDiagnosticStatus::Failed => SampleStatus::Failed(self.code.clone()),
        };
        let sample = Sample {
            instance_id: self.identity.instance_id.clone(),
            definition_id: self.identity.definition_id.clone(),
            definition_revision: self.identity.definition_revision,
            collector_epoch: self.collector_epoch.clone(),
            sample_seq: self.next_seq,
            age_ms: 0,
            window_ms: 1,
            aggregation: "single-fresh".to_string(),
            scope: self.identity.scope.clone(),
            status,
        };
        self.next_seq += 1;
        Some(sample)
    }

    fn collector_epoch(&self) -> &str {
        &self.collector_epoch
    }
}

enum StaticFactMode {
    Active(ConstantGauge),
    PendingMemory {
        identity: SampleIdentity,
        memory_scope_config: Option<String>,
        interval: Duration,
        collector_epoch: String,
    },
    Diagnostic(StaticDiagnostic),
}

struct StaticFactCollector {
    mode: StaticFactMode,
}

impl StaticFactCollector {
    fn logical_cores(instance_id: String, definition_revision: u64, cpu_scope_config: Option<&str>, interval: Duration) -> Self {
        let identity = SampleIdentity {
            instance_id,
            definition_id: system::LOGICAL_CORES_DEFINITION_ID.to_string(),
            definition_revision,
            scope: UNVERIFIED_SCOPE.to_string(),
        };
        match resolve_cpu_scope(cpu_scope_config) {
            Ok(scope) => {
                let mut identity = identity;
                identity.scope = scope;
                Self { mode: StaticFactMode::Active(ConstantGauge::new(identity, system::logical_cores(), interval)) }
            }
            Err(code) => Self {
                mode: StaticFactMode::Diagnostic(StaticDiagnostic::new(identity, code, StaticDiagnosticStatus::Unsupported)),
            },
        }
    }

    fn total_memory(instance_id: String, definition_revision: u64, memory_scope_config: Option<&str>, interval: Duration) -> Self {
        let identity = SampleIdentity {
            instance_id,
            definition_id: memory::TOTAL_MEMORY_DEFINITION_ID.to_string(),
            definition_revision,
            scope: UNVERIFIED_SCOPE.to_string(),
        };
        Self {
            mode: StaticFactMode::PendingMemory {
                identity,
                memory_scope_config: memory_scope_config.map(str::to_string),
                interval,
                collector_epoch: new_collector_epoch(),
            },
        }
    }

    fn unsupported(instance_id: String, definition_id: &str, definition_revision: u64, code: String) -> Self {
        let identity = SampleIdentity {
            instance_id,
            definition_id: definition_id.to_string(),
            definition_revision,
            scope: UNVERIFIED_SCOPE.to_string(),
        };
        Self {
            mode: StaticFactMode::Diagnostic(StaticDiagnostic::new(identity, code, StaticDiagnosticStatus::Unsupported)),
        }
    }

    fn tick(&mut self, now: Instant, memory_read: Option<&Result<MemoryReading, String>>) -> Option<Sample> {
        match &mut self.mode {
            StaticFactMode::Active(gauge) => gauge.tick(now),
            StaticFactMode::Diagnostic(diagnostic) => diagnostic.tick(now),
            StaticFactMode::PendingMemory {
                identity,
                memory_scope_config,
                interval,
                collector_epoch,
            } => match memory_read {
                Some(Ok(reading)) => match decide_memory_scope(Some(reading.scope()), memory_scope_config.as_deref()) {
                    Ok(scope) => {
                        identity.scope = scope.to_string();
                        let gauge = ConstantGauge {
                            identity: identity.clone(),
                            value: reading.total_bytes() as f64,
                            interval: *interval,
                            window_ms: 1,
                            aggregation: "single-fresh",
                            last_emitted_at: None,
                            next_seq: 1,
                            collector_epoch: collector_epoch.clone(),
                        };
                        self.mode = StaticFactMode::Active(gauge);
                        match &mut self.mode {
                            StaticFactMode::Active(gauge) => gauge.tick(now),
                            _ => unreachable!(),
                        }
                    }
                    Err(code) => {
                        let diagnostic = StaticDiagnostic::new(identity.clone(), code, StaticDiagnosticStatus::Unsupported);
                        self.mode = StaticFactMode::Diagnostic(diagnostic);
                        match &mut self.mode {
                            StaticFactMode::Diagnostic(diagnostic) => diagnostic.tick(now),
                            _ => unreachable!(),
                        }
                    }
                },
                Some(Err(code)) => {
                    let status = if verified_scope(memory_scope_config.as_deref()).is_ok() {
                        StaticDiagnosticStatus::Failed
                    } else {
                        StaticDiagnosticStatus::Unsupported
                    };
                    let code = if matches!(status, StaticDiagnosticStatus::Unsupported) {
                        SCOPE_NOT_VERIFIED.to_string()
                    } else {
                        code.clone()
                    };
                    let diagnostic = StaticDiagnostic::new(identity.clone(), code, status);
                    self.mode = StaticFactMode::Diagnostic(diagnostic);
                    match &mut self.mode {
                        StaticFactMode::Diagnostic(diagnostic) => diagnostic.tick(now),
                        _ => unreachable!(),
                    }
                }
                None => None,
            },
        }
    }

    fn needs_memory_read(&self) -> bool {
        matches!(self.mode, StaticFactMode::PendingMemory { .. })
    }

    fn collector_epoch(&self) -> &str {
        match &self.mode {
            StaticFactMode::Active(gauge) => gauge.collector_epoch(),
            StaticFactMode::PendingMemory { collector_epoch, .. } => collector_epoch,
            StaticFactMode::Diagnostic(diagnostic) => diagnostic.collector_epoch(),
        }
    }
}

/// CPU scope 判定：100% 由本地配置决定，不依赖任何运行期探测。
fn resolve_cpu_scope(cpu_scope_config: Option<&str>) -> Result<String, String> {
    if !PLATFORM_SUPPORTS_TELEMETRY {
        return Err(UNSUPPORTED_PLATFORM.to_string());
    }
    verified_scope(cpu_scope_config).map(str::to_string)
}

/// 内存 scope 判定的**核心分支逻辑**，拆成纯函数：把"探测读的结果"作为显式参数传入，
/// 而不是在函数内部调用 `memory::read()`——这样才能脱离真实 cgroupfs/宿主环境，用确定性
/// 单测直接覆盖这条**非对称门禁本身**（`resolve_memory_scope` 只是它的一层环境接线，
/// 不应该是"能不能测到这条判据"的瓶颈：如果判定逻辑留在只能调用真实 `memory::read()` 的
/// 函数里，CI 机器有没有 cgroup 限额就会决定这条分支能不能被测到，等于把"这条不变量测没测
/// 到"这件事交给了运行 CI 的机器环境，而不是交给测试代码本身）。
///
/// `probed_scope`：探测读成功时该次读数的 `.scope()`；探测读失败传 `None`
/// （按"拿不准就当未验证"的保守默认处理，同一条不对称代价原则）。
fn decide_memory_scope(probed_scope: Option<&str>, memory_scope_config: Option<&str>) -> Result<String, String> {
    match probed_scope {
        // 🔴 这一行 `==` 就是不变量本身——mutation 请改这里（改成 `!=` 或恒 false）。
        // 改 `verified_scope` 调用点抓不住：两条分支各自都会调用 verified_scope 或不调用，
        // 真正决定"哪条分支不需要查配置"的只有这一个比较。
        Some(scope) if scope == ReadSource::ContainerCgroup.scope() => Ok(scope.to_string()),
        // Host 分支（或探测失败、拿不准来源）：需要 T0.1 验证过的本地配置兜底。
        _ => verified_scope(memory_scope_config).map(str::to_string),
    }
}

/// 内存 scope 判定：先探测一次，把结果交给 `decide_memory_scope` 做非对称门禁——
/// 见文件头「CPU 与内存的 scope 判定不对称」。
fn resolve_memory_scope(memory_scope_config: Option<&str>) -> Result<String, String> {
    if !PLATFORM_SUPPORTS_TELEMETRY {
        return Err(UNSUPPORTED_PLATFORM.to_string());
    }
    let probed_scope = memory::read().ok().map(|reading| reading.scope());
    decide_memory_scope(probed_scope, memory_scope_config)
}

// ─────────────────────────────────────────────
// CPU 采集器
// ─────────────────────────────────────────────

enum CpuMode {
    Active(WindowAggregator),
    Unsupported(UnsupportedOnce),
}

/// CPU 采集器。scope 判定在构造/换计划时做一次——对 CPU 而言这就是它的全部生命周期，
/// 因为判定只依赖进程启动期常量（配置 + 编译目标），同一进程内永远不会翻转。
pub struct CpuCollector {
    identity: SampleIdentity,
    mode: CpuMode,
}

fn build_cpu(
    instance_id: String,
    definition_revision: u64,
    decision: Result<String, String>,
    interval: Duration,
    window: Duration,
    retained: usize,
) -> CpuCollector {
    match decision {
        Ok(scope) => {
            let identity =
                SampleIdentity { instance_id, definition_id: cpu::definition_id().to_string(), definition_revision, scope };
            CpuCollector { identity, mode: CpuMode::Active(WindowAggregator::new(interval, window, retained)) }
        }
        Err(code) => {
            let identity = SampleIdentity {
                instance_id,
                definition_id: cpu::definition_id().to_string(),
                definition_revision,
                scope: UNVERIFIED_SCOPE.to_string(),
            };
            CpuCollector { identity, mode: CpuMode::Unsupported(UnsupportedOnce::new(code, window, "delta-ratio")) }
        }
    }
}

impl CpuCollector {
    /// **⑤ 的落点**：scope 校验在这里、在任何 `cpu::read()` 被真正采纳之前完成。
    pub fn new(
        instance_id: String,
        definition_revision: u64,
        interval: Duration,
        window: Duration,
        retained: usize,
        cpu_scope_config: Option<&str>,
    ) -> Self {
        let decision = resolve_cpu_scope(cpu_scope_config);
        build_cpu(instance_id, definition_revision, decision, interval, window, retained)
    }

    /// 换计划：同为 `Active` 时原地 `reset`——保留累计的 `dropped_on_plan_change`
    /// （32 号「计数累加，不因再次换计划清零」），同时换新 `collector_epoch`（聚合器内部做）。
    /// 模式发生翻转（`Active↔Unsupported`）时没有可复用的内部状态，整体重建。
    ///
    /// ⚠️ 对 CPU 而言"模式翻转"这条分支实际上不可达——scope 判定 100% 由进程启动期常量决定，
    /// 同一进程生命周期内不会翻转；保留这条分支是为了让 `MemoryCollector` 能共用同一种处理
    /// 形状（内存的判定依赖运行期探测，是可能翻转的），也避免把"CPU 不可达"这个事实悄悄
    /// 编码成看不见的假设——分支仍然是可执行、可测的代码，只是生产路径上永远走不到。
    pub fn reset_for_new_plan(
        &mut self,
        instance_id: String,
        definition_revision: u64,
        interval: Duration,
        window: Duration,
        retained: usize,
        cpu_scope_config: Option<&str>,
    ) {
        let decision = resolve_cpu_scope(cpu_scope_config);
        match (&mut self.mode, decision) {
            (CpuMode::Active(agg), Ok(scope)) => {
                agg.reset_for_new_plan(interval, window, retained);
                self.identity.instance_id = instance_id;
                self.identity.definition_revision = definition_revision;
                self.identity.scope = scope;
            }
            (CpuMode::Unsupported(u), Err(code)) => {
                u.reset(code, window, "delta-ratio");
                self.identity.instance_id = instance_id;
                self.identity.definition_revision = definition_revision;
                // scope 维持 UNVERIFIED_SCOPE 不变——未验证状态没有"具体是哪个未验证视角"这回事。
            }
            (_, decision) => {
                *self = build_cpu(instance_id, definition_revision, decision, interval, window, retained);
            }
        }
    }

    /// 喂一次读——`read` 由调用方提供（生产用 `cpu::read()`，测试注入合成序列）。
    /// `Unsupported` 模式下这次读会被直接丢弃：本来就不该被采纳，调用方不需要先判断模式
    /// 再决定要不要读——读了也没有副作用，只是被本方法内部忽略。
    pub fn tick(&mut self, now: Instant, read: ReadResult) -> Option<Sample> {
        match &mut self.mode {
            CpuMode::Active(agg) => {
                let mut sample = agg.observe(now, read)?;
                sample.bind(&self.identity);
                Some(sample)
            }
            CpuMode::Unsupported(u) => u.tick(now, &self.identity),
        }
    }

    pub fn identity(&self) -> &SampleIdentity {
        &self.identity
    }

    /// 当前这一代采集器实例的 epoch——`new_collector_epoch()` 文档建议的可读性落点：
    /// 调用方在实例创建/重建时打印日志，这里是那条日志唯一能拿到值的地方。
    pub fn collector_epoch(&self) -> &str {
        match &self.mode {
            CpuMode::Active(agg) => agg.collector_epoch(),
            CpuMode::Unsupported(u) => &u.collector_epoch,
        }
    }

    /// 换计划丢弃的待上报样本数——`Unsupported` 模式下恒 0（没有聚合器，也就没有 pending）。
    pub fn dropped_on_plan_change(&self) -> u64 {
        match &self.mode {
            CpuMode::Active(agg) => agg.dropped_on_plan_change(),
            CpuMode::Unsupported(_) => 0,
        }
    }
}

// ─────────────────────────────────────────────
// 内存采集器
// ─────────────────────────────────────────────

enum MemoryMode {
    Active(GaugeAggregator),
    Unsupported(UnsupportedOnce),
}

/// 内存采集器——判定逻辑比 CPU 多一层，见文件头「CPU 与内存的 scope 判定不对称」。
pub struct MemoryCollector {
    identity: SampleIdentity,
    mode: MemoryMode,
}

fn build_memory(
    instance_id: String,
    definition_revision: u64,
    decision: Result<String, String>,
    interval: Duration,
    window: Duration,
    retained: usize,
) -> MemoryCollector {
    match decision {
        Ok(scope) => {
            let identity = SampleIdentity {
                instance_id,
                definition_id: memory::definition_id().to_string(),
                definition_revision,
                scope,
            };
            MemoryCollector { identity, mode: MemoryMode::Active(GaugeAggregator::new(interval, window, retained)) }
        }
        Err(code) => {
            let identity = SampleIdentity {
                instance_id,
                definition_id: memory::definition_id().to_string(),
                definition_revision,
                scope: UNVERIFIED_SCOPE.to_string(),
            };
            MemoryCollector {
                identity,
                mode: MemoryMode::Unsupported(UnsupportedOnce::new(code, window, memory::aggregation())),
            }
        }
    }
}

impl MemoryCollector {
    /// **⑤ 的落点**：见 `resolve_memory_scope` 与文件头的非对称门禁说明。
    pub fn new(
        instance_id: String,
        definition_revision: u64,
        interval: Duration,
        window: Duration,
        retained: usize,
        memory_scope_config: Option<&str>,
    ) -> Self {
        let decision = resolve_memory_scope(memory_scope_config);
        build_memory(instance_id, definition_revision, decision, interval, window, retained)
    }

    /// 换计划：与 `CpuCollector::reset_for_new_plan` 同一形状，但内存的 `Active↔Unsupported`
    /// 翻转**是真实可达的**——ContainerCgroup 自验证 vs Host 需要配置这一判定依赖运行期探测
    /// （cgroup 限额理论上可以在两次计划变更之间被加上/去掉），不像 CPU 那样恒定。
    pub fn reset_for_new_plan(
        &mut self,
        instance_id: String,
        definition_revision: u64,
        interval: Duration,
        window: Duration,
        retained: usize,
        memory_scope_config: Option<&str>,
    ) {
        let decision = resolve_memory_scope(memory_scope_config);
        match (&mut self.mode, decision) {
            (MemoryMode::Active(agg), Ok(scope)) => {
                agg.reset_for_new_plan(interval, window, retained);
                self.identity.instance_id = instance_id;
                self.identity.definition_revision = definition_revision;
                self.identity.scope = scope;
            }
            (MemoryMode::Unsupported(u), Err(code)) => {
                u.reset(code, window, memory::aggregation());
                self.identity.instance_id = instance_id;
                self.identity.definition_revision = definition_revision;
            }
            (_, decision) => {
                *self = build_memory(instance_id, definition_revision, decision, interval, window, retained);
            }
        }
    }

    /// 喂一次读——`read` 由调用方提供（生产用 `memory::read()`，测试注入合成序列）。
    pub fn tick(&mut self, now: Instant, read: Result<MemoryReading, String>) -> Option<Sample> {
        match &mut self.mode {
            MemoryMode::Active(agg) => {
                let value_read: Result<f64, String> = read.map(|r| r.value());
                let mut sample = agg.observe(now, value_read)?;
                sample.bind(&self.identity);
                Some(sample)
            }
            MemoryMode::Unsupported(u) => u.tick(now, &self.identity),
        }
    }

    pub fn identity(&self) -> &SampleIdentity {
        &self.identity
    }

    /// 同 `CpuCollector::collector_epoch`。
    pub fn collector_epoch(&self) -> &str {
        match &self.mode {
            MemoryMode::Active(agg) => agg.collector_epoch(),
            MemoryMode::Unsupported(u) => &u.collector_epoch,
        }
    }

    pub fn dropped_on_plan_change(&self) -> u64 {
        match &self.mode {
            MemoryMode::Active(agg) => agg.dropped_on_plan_change(),
            MemoryMode::Unsupported(_) => 0,
        }
    }
}

// ─────────────────────────────────────────────
// 顶层驱动：拉到的计划 → 两个采集器 → 本地缓冲
// ─────────────────────────────────────────────

/// T4 顶层驱动状态：持有本地 scope 配置（进程启动期常量）+ 当前生效的 revision + 两个已知
/// 信号各自的采集器（不存在于计划里就是 `None`——manager 的 registry 决定采什么，T5 才有
/// 真实 registry；T4 只认两个写死的 definitionId，见 `apply_plan`）+ 本地样本缓冲。
pub struct TelemetryDriver {
    cpu_scope_config: Option<String>,
    memory_scope_config: Option<String>,
    current_revision: Option<String>,
    cpu: Option<CpuCollector>,
    memory: Option<MemoryCollector>,
    logical_cores: Option<StaticFactCollector>,
    total_memory: Option<StaticFactCollector>,
    buffer: super::SampleBuffer,
}

impl TelemetryDriver {
    pub fn new(cpu_scope_config: Option<String>, memory_scope_config: Option<String>) -> Self {
        Self {
            cpu_scope_config,
            memory_scope_config,
            current_revision: None,
            cpu: None,
            memory: None,
            logical_cores: None,
            total_memory: None,
            buffer: super::SampleBuffer::new(super::SAMPLE_BUFFER_CAPACITY),
        }
    }

    /// 应用一份新计划。**只在 revision 实际变化时重建/重置采集器**——这是「② 采集循环最
    /// 危险的一格」（33 号文档）：如果写成「每次拉到计划就 reset」，30s 轮询 = 30s 生效
    /// 窗口这组参数的巧合会让功能永久不生效（每次刚好在攒满证据那一刻被重置，而这个错误
    /// 实现在正常路径上和正确实现输出完全相同——都在采、都在攒窗口、都不报错）。
    ///
    /// 信号匹配是**三态**，不是"有/无采集器"两态——team-lead 2026-09-10 指出的语义缺口，
    /// 逐条说明（内存同理，CPU 举例）：
    /// ```
    /// 计划里压根没提 cpu.busy_ratio 这个 definitionId
    ///   ⇒ self.cpu = None，真的【没有样本】要报——这是唯一合法的"沉默"。
    ///
    /// definitionId 认识，但 definitionRevision 不是这台 runner 实现的版本
    ///   ⇒ 🔴 不能也是 None！必须产出 Unsupported(DEFINITION_REVISION_UNSUPPORTED)。
    ///      理由：「这台机器不理解这个 revision」与「没有样本」在 manager 侧完全同形，
    ///      而后者又跟"采集器崩了/网络断了/计划没下发"同形——四态设计要防的正是这个：
    ///      "没测到"绝不能表现成"什么都没有"。
    ///
    /// definitionId 与 definitionRevision 都认识
    ///   ⇒ 正常走 scope 判定（Active 或 SCOPE_NOT_VERIFIED 的 Unsupported）。
    /// ```
    /// 🔴 **只查 definitionId 不够**：`definitionRevision` 存在的意义就是「同一 definition
    /// 的口径变化靠抬 revision 表达，旧端不懂就明确不支持，不猜」（`manager/schema/
    /// telemetry.ts` 注释原话）——如果只比对 definitionId，manager 未来把 `cpu.busy_ratio`
    /// 升到 revision 2（口径变了）时，这台还停在 revision 1 实现的 runner 会照样把新计划
    /// 接进 Active 模式，用**旧口径**的代码去响应一个**它并不真的理解**的新 definition。
    ///
    /// 🔴 **产出 `Unsupported` 样本时，身份字段取 plan 自己声明的
    /// `instanceId`/`definitionRevision`，不是这台 runner 本地认识的版本**：manager 要能
    /// 对上它自己问的是哪一个 revision，不是被 runner 单方面替换成"我懂的那个"再报回去
    /// ——那样 manager 会以为 runner 理解了它问的东西，只是选了个诡异的低版本。
    pub fn apply_plan(&mut self, revision: &str, instances: &[PlanInstance]) {
        if self.current_revision.as_deref() == Some(revision) {
            return;
        }
        self.current_revision = Some(revision.to_string());

        match instances.iter().find(|i| i.definition_id == cpu::definition_id()) {
            None => self.cpu = None,
            // 🔴 definitionId 认识、definitionRevision 不认识：必须产出 Unsupported，
            // 不能是 None——见上方文档。身份字段用 plan 自己声明的，不是 cpu::definition_revision()。
            Some(i) if i.definition_revision != cpu::definition_revision() => {
                self.cpu = Some(build_cpu(
                    i.instance_id.clone(),
                    i.definition_revision,
                    Err(super::DEFINITION_REVISION_UNSUPPORTED.to_string()),
                    Duration::from_millis(i.interval_ms),
                    Duration::from_millis(i.window_ms),
                    i.retained_windows,
                ));
            }
            Some(i) => match &mut self.cpu {
                Some(existing) => existing.reset_for_new_plan(
                    i.instance_id.clone(),
                    i.definition_revision,
                    Duration::from_millis(i.interval_ms),
                    Duration::from_millis(i.window_ms),
                    i.retained_windows,
                    self.cpu_scope_config.as_deref(),
                ),
                None => {
                    self.cpu = Some(CpuCollector::new(
                        i.instance_id.clone(),
                        i.definition_revision,
                        Duration::from_millis(i.interval_ms),
                        Duration::from_millis(i.window_ms),
                        i.retained_windows,
                        self.cpu_scope_config.as_deref(),
                    ))
                }
            },
        }
        log_collector_state("cpu", self.cpu.as_ref().map(|c| (c.identity(), c.collector_epoch())));

        match instances.iter().find(|i| i.definition_id == memory::definition_id()) {
            None => self.memory = None,
            Some(i) if i.definition_revision != memory::definition_revision() => {
                self.memory = Some(build_memory(
                    i.instance_id.clone(),
                    i.definition_revision,
                    Err(super::DEFINITION_REVISION_UNSUPPORTED.to_string()),
                    Duration::from_millis(i.interval_ms),
                    Duration::from_millis(i.window_ms),
                    i.retained_windows,
                ));
            }
            Some(i) => match &mut self.memory {
                Some(existing) => existing.reset_for_new_plan(
                    i.instance_id.clone(),
                    i.definition_revision,
                    Duration::from_millis(i.interval_ms),
                    Duration::from_millis(i.window_ms),
                    i.retained_windows,
                    self.memory_scope_config.as_deref(),
                ),
                None => {
                    self.memory = Some(MemoryCollector::new(
                        i.instance_id.clone(),
                        i.definition_revision,
                        Duration::from_millis(i.interval_ms),
                        Duration::from_millis(i.window_ms),
                        i.retained_windows,
                        self.memory_scope_config.as_deref(),
                    ))
                }
            },
        }
        log_collector_state("memory", self.memory.as_ref().map(|c| (c.identity(), c.collector_epoch())));

        match instances.iter().find(|i| i.definition_id == system::LOGICAL_CORES_DEFINITION_ID) {
            None => self.logical_cores = None,
            Some(i) if i.definition_revision != 1 => {
                self.logical_cores = Some(StaticFactCollector::unsupported(
                    i.instance_id.clone(),
                    system::LOGICAL_CORES_DEFINITION_ID,
                    i.definition_revision,
                    super::DEFINITION_REVISION_UNSUPPORTED.to_string(),
                ));
            }
            Some(i) => {
                self.logical_cores = Some(StaticFactCollector::logical_cores(
                    i.instance_id.clone(),
                    i.definition_revision,
                    self.cpu_scope_config.as_deref(),
                    Duration::from_millis(i.interval_ms),
                ));
            }
        }
        tracing::info!(
            signal = system::LOGICAL_CORES_DEFINITION_ID,
            collector_epoch = self.logical_cores.as_ref().map(StaticFactCollector::collector_epoch),
            "静态遥测采集器已（重）建"
        );

        match instances.iter().find(|i| i.definition_id == memory::TOTAL_MEMORY_DEFINITION_ID) {
            None => self.total_memory = None,
            Some(i) if i.definition_revision != 1 => {
                self.total_memory = Some(StaticFactCollector::unsupported(
                    i.instance_id.clone(),
                    memory::TOTAL_MEMORY_DEFINITION_ID,
                    i.definition_revision,
                    super::DEFINITION_REVISION_UNSUPPORTED.to_string(),
                ));
            }
            Some(i) => {
                self.total_memory = Some(StaticFactCollector::total_memory(
                    i.instance_id.clone(),
                    i.definition_revision,
                    self.memory_scope_config.as_deref(),
                    Duration::from_millis(i.interval_ms),
                ));
            }
        }
        tracing::info!(
            signal = memory::TOTAL_MEMORY_DEFINITION_ID,
            collector_epoch = self.total_memory.as_ref().map(StaticFactCollector::collector_epoch),
            "静态遥测采集器已（重）建"
        );
    }

    /// 驱动全部已激活的采集器一次，产出的样本落进本地缓冲（T4：不上报，见文件头）。
    /// 只在对应采集器存在时才真的调用 `cpu::read()`/`memory::read()`——信号不在计划里
    /// 时不必付出一次无意义的系统调用。
    pub fn tick(&mut self, now: Instant) {
        let cpu_read = self.cpu.is_some().then(cpu::read);
        let memory_read = (self.memory.is_some()
            || self.total_memory.as_ref().is_some_and(StaticFactCollector::needs_memory_read))
            .then(memory::read);
        self.tick_inner(now, cpu_read, memory_read);
    }

    /// `tick()` 的可注入版本——生产路径只由 `tick()` 调用（真实读数），测试用它绕开
    /// `cpu::read()`/`memory::read()` 依赖真实系统状态的问题，走跟生产**完全相同**的
    /// 落缓冲逻辑（不是在测试里重新实现一遍"该不该 push"）。
    fn tick_inner(&mut self, now: Instant, cpu_read: Option<ReadResult>, memory_read: Option<Result<MemoryReading, String>>) {
        if let (Some(collector), Some(read)) = (&mut self.cpu, cpu_read)
            && let Some(sample) = collector.tick(now, read)
        {
            self.buffer.push(sample, now);
        }
        if let (Some(collector), Some(read)) = (&mut self.memory, memory_read.clone())
            && let Some(sample) = collector.tick(now, read)
        {
            self.buffer.push(sample, now);
        }
        if let Some(collector) = &mut self.total_memory
            && let Some(sample) = collector.tick(now, memory_read.as_ref())
        {
            self.buffer.push(sample, now);
        }
        if let Some(collector) = &mut self.logical_cores
            && let Some(sample) = collector.tick(now, None)
        {
            self.buffer.push(sample, now);
        }
    }

    pub fn buffer(&mut self) -> &mut super::SampleBuffer {
        &mut self.buffer
    }

    /// 两个采集器各自累计的「换计划丢弃」之和——只用于日志可观测（`必须可观测` F5）。
    pub fn dropped_on_plan_change(&self) -> u64 {
        self.cpu.as_ref().map(CpuCollector::dropped_on_plan_change).unwrap_or(0)
            + self.memory.as_ref().map(MemoryCollector::dropped_on_plan_change).unwrap_or(0)
    }

    /// 当前已应用的计划 revision——`None` 表示还没有成功应用过任何一份计划
    /// （进程刚启动、第一次拉计划还没完成之前）。T5 的上报循环用它填 POST body 的
    /// `collectionRevision` 字段：没有 revision 时本来就没有由计划驱动产生的样本，
    /// 上报循环据此天然跳过（见 `main.rs::telemetry_loop`）。
    pub fn current_revision(&self) -> Option<&str> {
        self.current_revision.as_deref()
    }
}

/// 本平台**静态**已知的采集原语 → definitionRevision。T5 用它填 POST /samples 的
/// `collectors` 字段——wire 注释「本机实际可用的采集原语，能力是自报不是远程证明」，
/// 这里报的是"这个二进制编译目标支持什么"，不是"当前计划正在采什么"（当前计划是
/// `TelemetryDriver` 的 `cpu`/`memory` 是否为 `Some` 决定的，两者是两个独立的问题：
/// "我能做什么" vs "我现在在做什么"）。
///
/// ⚠️ **已知简化**：wire 设计里 `collector`（采集原语名，如 `cpu-times`）与 `definitionId`
/// （如 `cpu.busy_ratio`）概念上是两层——一个原语理论上可以实现多个 definition。当前
/// 代码里两者恰好一一对应（`cpu.rs`/`memory.rs` 各自只有一个 definitionId），所以直接
/// 复用 `definition_id()`/`definition_revision()`；等出现"一个原语对应多个 definition"
/// 的真实需求时，再把这两层分开。
pub fn known_collectors() -> Vec<(&'static str, u64)> {
    if !PLATFORM_SUPPORTS_TELEMETRY {
        return Vec::new();
    }
    vec![
        (cpu::definition_id(), cpu::definition_revision()),
        (memory::definition_id(), memory::definition_revision()),
        (system::SYSTEM_FACTS_COLLECTOR_NAME, system::SYSTEM_FACTS_COLLECTOR_REVISION),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(busy: u64, total: u64) -> super::super::CounterSnapshot {
        super::super::CounterSnapshot { busy, total }
    }

    // ── ⑤ 的反向用例：配了 scope 的机器必须真的产出 Ok 值，不能只验"不配置→unsupported" ──
    //
    // 🔴 这条是团队要求特别设计的：一个「永远报 unsupported」的桩实现，能通过全部只验
    // "未配置 ⇒ unsupported" 的用例（那条最容易做成摆设）。本用例走完整一个窗口
    // （2s 采样 / 10s 窗口 / 5 个点），断言产出 `SampleStatus::Ok(具体数值)`——
    // 不是「not Unsupported」这种弱断言，是精确到数值的强断言，桩实现算不出这个数。

    #[test]
    fn 反向用例_cpu配置了execution_host时真的产出ok值() {
        let mut c = CpuCollector::new(
            "host-cpu".to_string(),
            1,
            Duration::from_secs(2),
            Duration::from_secs(10),
            4,
            Some("execution-host"),
        );
        let t0 = Instant::now();
        assert!(c.tick(t0, Ok(snap(1000, 10_000))).is_none());
        for i in 1..=4u64 {
            assert!(c.tick(t0 + Duration::from_secs(2 * i), Ok(snap(1000 + 100 * i, 10_000 + 1000 * i))).is_none());
        }
        let sample = c.tick(t0 + Duration::from_secs(10), Ok(snap(1500, 15_000))).expect("窗口满应产出一条样本");
        assert_eq!(sample.status, SampleStatus::Ok(0.1), "(1500-1000)/(15000-10000)=0.1——桩实现给不出这个具体数值");
        assert_eq!(sample.scope, "execution-host");
        assert_eq!(sample.instance_id, "host-cpu");
        assert_eq!(sample.definition_id, "cpu.busy_ratio");
    }

    #[test]
    fn 反向用例的另一半_同样序列未配置时必须unsupported() {
        // 与上一条用**同一段合成读序列**，只翻转 scope 配置这一个变量——两条一起才真正测到
        // "配置这个开关"本身在起作用，而不是只测了开或只测了关中的一边（单独测哪一边都可能
        // 被一个恒定实现蒙混过去）。
        let mut c = CpuCollector::new(
            "host-cpu".to_string(),
            1,
            Duration::from_secs(2),
            Duration::from_secs(10),
            4,
            None, // 未配置
        );
        let t0 = Instant::now();
        // Unsupported 模式下第一次 tick 就产出（不需要等窗口攒满——它不是聚合器驱动的）。
        let sample = c.tick(t0, Ok(snap(1000, 10_000))).expect("未验证应立即产出一条 unsupported 样本");
        assert_eq!(sample.status, SampleStatus::Unsupported(super::super::SCOPE_NOT_VERIFIED.to_string()));
        assert_eq!(sample.value(), None, "非 ok 时 value 必须缺席");
        assert_eq!(sample.scope, UNVERIFIED_SCOPE);
        // 🔴 更正（reviewer 2026-09-10 复核发现"只发一次"会让 manager 重启后永久丢失这条
        // 诊断，见 UNSUPPORTED_REEMIT_INTERVAL 的文档）：**不再是"报一次就够、永远不发第
        // 二条"**，是"低频重发"——短时间内（远小于 UNSUPPORTED_REEMIT_INTERVAL）不会重复，
        // 但不是永远不发。这条断言验的是"低频"的那一半（降噪仍然成立），"可恢复"的那一半
        // 由 `unsupported_低频重发_到达间隔后再次产出` 覆盖。
        assert!(c.tick(t0 + Duration::from_secs(2), Ok(snap(1100, 11_000))).is_none());
    }

    // ── unsupported 诊断的「可恢复」性质——reviewer 2026-09-10 复核发现的缺陷，直接对着
    //    UNSUPPORTED_REEMIT_INTERVAL 文档里记的那条根因链写测试 ──

    #[test]
    fn unsupported_低频重发_到达间隔后再次产出() {
        // 直接验证「可恢复」这条命题本身：manager 侧仓库可能在任意时刻重启并丢光已知状态，
        // 这条诊断必须能在有界时间内被重新观察到，不能像原来那样"报一次就永远不再报"。
        let mut c = CpuCollector::new("host-cpu".to_string(), 1, Duration::from_secs(2), Duration::from_secs(10), 4, None);
        let t0 = Instant::now();
        let first = c.tick(t0, Ok(snap(0, 0))).expect("首次 tick 立即产出");
        assert_eq!(first.sample_seq, 1);

        assert!(
            c.tick(t0 + UNSUPPORTED_REEMIT_INTERVAL - Duration::from_millis(1), Ok(snap(0, 0))).is_none(),
            "未到重发间隔不应产出——降噪仍然成立，这不是要把 once 改成每 tick 一次"
        );

        let second = c
            .tick(t0 + UNSUPPORTED_REEMIT_INTERVAL, Ok(snap(0, 0)))
            .expect("到达重发间隔必须再次产出——这正是「可恢复」这条命题，红了说明退化回了纯粹的只发一次");
        assert_eq!(second.status, first.status, "重发的诊断内容必须与首次一致（同一个 code）");
        assert_eq!(
            second.sample_seq, 2,
            "sample_seq 必须递增——否则 manager 侧 dedupKey 六元组不变，重发会被误判成 duplicate/rejected，\
             「可恢复」这个目的会被去重键悄悄吃掉"
        );
        assert_eq!(second.collector_epoch, first.collector_epoch, "重发不是实例重建，collector_epoch 不应该变");
    }

    #[test]
    fn unsupported_reset换计划_next_seq不清零_但collector_epoch换新() {
        // 跟 WindowAggregator::seq 同一条既定纪律（"序号必须继续单调，不能因为换计划回到
        // 1"，见 mod.rs 的 `plan_change_resets_window_序号继续单调`）——epoch 语义是"这是
        // 不是同一个采集器实例"，seq 语义是"这个实例产出过多少条"，换计划属于"实例重建"
        // （epoch 必须换新），但不代表"从零重新计数"。
        let mut c = CpuCollector::new("host-cpu".to_string(), 1, Duration::from_secs(2), Duration::from_secs(10), 4, None);
        let t0 = Instant::now();
        let first = c.tick(t0, Ok(snap(0, 0))).expect("首次 tick 立即产出");
        assert_eq!(first.sample_seq, 1);

        c.reset_for_new_plan("host-cpu".to_string(), 1, Duration::from_secs(2), Duration::from_secs(10), 4, None);
        let after_reset = c.tick(t0, Ok(snap(0, 0))).expect("reset 后立即允许再发一条——新计划下这条诊断可能是新信息");
        assert_eq!(after_reset.sample_seq, 2, "next_seq 不因换计划清零");
        assert_ne!(after_reset.collector_epoch, first.collector_epoch, "换计划仍然必须换新 collector_epoch（实例重建）");
    }

    #[test]
    fn counterproof_cpu_unsupported平台短路_不经过聚合器误判成failed() {
        // 这条测的是"驱动层短路"本身：即使配置了 cpu_scope，只要编译目标不支持，也必须是
        // Unsupported(UNSUPPORTED_PLATFORM)，不能因为 read() 报错而被聚合器判成 Failed。
        // 由于 PLATFORM_SUPPORTS_TELEMETRY 是编译期常量，这条测试在 CI 实际运行的 linux/macos
        // 机器上必然走 Active 分支——用另一种方式验证同一条不变量：直接检查
        // resolve_cpu_scope 在"假装平台不支持"这个逻辑分支上的行为（通过 UNSUPPORTED_PLATFORM
        // 常量本身与 build_cpu 的分支覆盖）。
        let decision: Result<String, String> = Err(UNSUPPORTED_PLATFORM.to_string());
        let collector = build_cpu("x".to_string(), 1, decision, Duration::from_secs(2), Duration::from_secs(10), 4);
        assert!(matches!(collector.mode, CpuMode::Unsupported(_)));
        assert_eq!(collector.identity.scope, UNVERIFIED_SCOPE);
    }

    #[test]
    fn cpu_换计划保留累计的dropped_on_plan_change_且换新epoch() {
        let mut c = CpuCollector::new(
            "host-cpu".to_string(),
            1,
            Duration::from_secs(2),
            Duration::from_secs(10),
            4,
            Some("execution-host"),
        );
        let t0 = Instant::now();
        c.tick(t0, Ok(snap(0, 0)));
        c.tick(t0 + Duration::from_secs(10), Ok(snap(100, 1000)));
        assert_eq!(c.dropped_on_plan_change(), 0);

        let epoch_before = match &c.mode {
            CpuMode::Active(agg) => agg.collector_epoch().to_string(),
            _ => panic!("应处于 Active"),
        };
        c.reset_for_new_plan(
            "host-cpu".to_string(),
            1,
            Duration::from_secs(2),
            Duration::from_secs(10),
            4,
            Some("execution-host"),
        );
        let epoch_after = match &c.mode {
            CpuMode::Active(agg) => agg.collector_epoch().to_string(),
            _ => panic!("应仍处于 Active"),
        };
        assert_ne!(epoch_before, epoch_after, "换计划必须换新 collector_epoch");
        assert_eq!(c.dropped_on_plan_change(), 1, "原地 reset 必须保留累计的丢弃数（30号:计数累加不因再次换计划清零）");
    }

    // ── 内存的非对称门禁：ContainerCgroup 自验证、Host 需要配置 ──
    //
    // 这三条测的是 `decide_memory_scope` 这个纯函数本身——不依赖真实 cgroupfs/宿主环境，
    // 在任何 CI 机器上都是确定性的（跟下面走 `build_memory`/`resolve_memory_scope` 的用例
    // 分工：那些测"判定结果如何驱动 Active/Unsupported"，这三条测"判定本身对不对"）。

    #[test]
    fn decide_memory_scope_containercgroup分支自验证_即使不传配置也通过() {
        let scope = ReadSource::ContainerCgroup.scope();
        assert_eq!(decide_memory_scope(Some(scope), None).unwrap(), scope, "自验证分支不该查配置");
    }

    #[test]
    fn counterproof_decide_memory_scope_host分支必须查配置() {
        let scope = ReadSource::Host.scope();
        assert_eq!(
            decide_memory_scope(Some(scope), None).unwrap_err(),
            super::super::SCOPE_NOT_VERIFIED,
            "Host 分支未配置必须是未验证——它不是自验证分支"
        );
        assert_eq!(
            decide_memory_scope(Some(scope), Some("execution-host")).unwrap(),
            "execution-host",
            "Host 分支配置了就应该通过"
        );
    }

    #[test]
    fn decide_memory_scope_探测失败时按需要配置处理_保守默认() {
        assert_eq!(decide_memory_scope(None, None).unwrap_err(), super::super::SCOPE_NOT_VERIFIED);
        assert_eq!(decide_memory_scope(None, Some("execution-host")).unwrap(), "execution-host");
    }

    #[test]
    fn memory_containercgroup分支自验证_不查配置() {
        // 直接走 resolve_memory_scope 的分支判断：构造一个 Ok(ContainerCgroup scope) 的决策，
        // 验证即使不传配置（None），只要判定结果的 scope 是 cgroup，就不应该落进 Unsupported。
        // （真正让 memory::read() 走到 ContainerCgroup 分支需要真实 cgroupfs，不在通用 CI 里
        // 稳定可复现；这里直接对 build_memory 的决策消费端做单测，覆盖它"收到 cgroup scope
        // 后正确建 Active"这一半——resolve 那一半的探测逻辑由 memory.rs 自己的单测覆盖。）
        let decision: Result<String, String> = Ok(ReadSource::ContainerCgroup.scope().to_string());
        let collector = build_memory("host-mem".to_string(), 1, decision, Duration::from_secs(2), Duration::from_secs(10), 4);
        assert!(matches!(collector.mode, MemoryMode::Active(_)));
        assert_eq!(collector.identity.scope, "execution-container-cgroup");
    }

    #[test]
    fn 反向用例_memory配置了execution_host时真的产出ok值() {
        // 直接用 build_memory 注入 Ok("execution-host") 的判定结果，跳过 `resolve_memory_scope`
        // 依赖真实 cgroupfs/宿主环境这一步——那一步的探测逻辑由 `memory.rs` 自己的单测
        // （`same_source_ratio_is_ok` 等）与本文件的
        // `memory_containercgroup分支自验证_不查配置` 分别覆盖，这里只验证"判定通过之后，
        // Active 模式真的能喂出一个具体的 Ok 值"，呼应 CPU 那条反向用例的同一要求。
        let decision: Result<String, String> = Ok("execution-host".to_string());
        let mut c = build_memory("host-mem".to_string(), 1, decision, Duration::from_secs(2), Duration::from_secs(10), 4);
        let t0 = Instant::now();
        c.tick(t0, Ok(MemoryReading::Gauge { value: 0.9, source: ReadSource::Host, total_bytes: 16_000 }));
        c.tick(t0 + Duration::from_secs(2), Ok(MemoryReading::Gauge { value: 0.5, source: ReadSource::Host, total_bytes: 16_000 }));
        c.tick(t0 + Duration::from_secs(4), Ok(MemoryReading::Gauge { value: 0.7, source: ReadSource::Host, total_bytes: 16_000 }));
        let sample =
            c.tick(t0 + Duration::from_secs(10), Ok(MemoryReading::Gauge { value: 0.8, source: ReadSource::Host, total_bytes: 16_000 })).unwrap();
        assert_eq!(sample.status, SampleStatus::Ok(0.5), "min 聚合——桩实现给不出这个具体数值");
        assert_eq!(sample.scope, "execution-host");
    }

    #[test]
    fn 反向用例的另一半_memory同样序列未配置时必须unsupported() {
        // 与上一条构成完整的开/关对照（同 CPU 那条的判据）：同样的判定入口
        // （build_memory），把 Ok 换成 Err，必须是 Unsupported 而不是继续报值。
        let decision: Result<String, String> = Err(super::super::SCOPE_NOT_VERIFIED.to_string());
        let mut c = build_memory("host-mem".to_string(), 1, decision, Duration::from_secs(2), Duration::from_secs(10), 4);
        let sample = c
            .tick(Instant::now(), Ok(MemoryReading::Gauge { value: 0.9, source: ReadSource::Host, total_bytes: 16_000 }))
            .expect("未验证应立即产出一条 unsupported 样本");
        assert_eq!(sample.status, SampleStatus::Unsupported(super::super::SCOPE_NOT_VERIFIED.to_string()));
        assert_eq!(sample.value(), None);
        assert_eq!(sample.scope, UNVERIFIED_SCOPE);
    }

    // ── 静态硬件事实 ──

    #[test]
    fn static_fact_首次立即公告_到间隔后重发且序号递增() {
        let mut c = StaticFactCollector::logical_cores(
            "system-logical-cores".to_string(),
            1,
            Some("execution-host"),
            Duration::from_secs(300),
        );
        let t0 = Instant::now();
        let first = c.tick(t0, None).expect("首次 tick 必须立即公告静态事实");
        assert!(matches!(first.status, SampleStatus::Ok(v) if v >= 1.0));
        assert_eq!(first.sample_seq, 1);
        assert!(c.tick(t0 + Duration::from_secs(299), None).is_none(), "低频重发间隔内不能刷屏");
        let second = c.tick(t0 + Duration::from_secs(300), None).expect("到达重发间隔必须再次公告");
        assert_eq!(second.status, first.status);
        assert_eq!(second.sample_seq, 2, "重发必须递增 sample_seq，不能被 manager 去重为 duplicate");
        assert_eq!(second.collector_epoch, first.collector_epoch, "重发不是实例重建，epoch 必须保持");
    }

    #[test]
    fn static_total_memory复用动态内存读数的同源分母() {
        let host_ratio = memory::available_ratio(
            memory::Sourced { value: 4, source: ReadSource::Host },
            memory::Sourced { value: 16, source: ReadSource::Host },
        )
        .unwrap();
        let mut host = StaticFactCollector::total_memory(
            "system-total-memory".to_string(),
            1,
            Some("execution-host"),
            Duration::from_secs(300),
        );
        let host_sample = host.tick(Instant::now(), Some(&Ok(MemoryReading::Ratio(host_ratio)))).unwrap();
        assert_eq!(host_sample.status, SampleStatus::Ok(16.0));
        assert_eq!(host_sample.scope, "execution-host");

        let cgroup_ratio = memory::available_ratio(
            memory::Sourced { value: 4, source: ReadSource::ContainerCgroup },
            memory::Sourced { value: 8, source: ReadSource::ContainerCgroup },
        )
        .unwrap();
        let mut cgroup = StaticFactCollector::total_memory(
            "system-total-memory".to_string(),
            1,
            None,
            Duration::from_secs(300),
        );
        let cgroup_sample = cgroup.tick(Instant::now(), Some(&Ok(MemoryReading::Ratio(cgroup_ratio)))).unwrap();
        assert_eq!(cgroup_sample.status, SampleStatus::Ok(8.0));
        assert_eq!(cgroup_sample.scope, "execution-container-cgroup");
    }

    #[test]
    fn driver_只有静态总内存计划时也读取一次内存并产出两条静态事实() {
        let mut d = TelemetryDriver::new(Some("execution-host".to_string()), Some("execution-host".to_string()));
        let instances = vec![
            PlanInstance {
                instance_id: "system-total-memory".to_string(),
                definition_id: memory::TOTAL_MEMORY_DEFINITION_ID.to_string(),
                definition_revision: 1,
                interval_ms: 300_000,
                window_ms: 1,
                retained_windows: 1,
            },
            PlanInstance {
                instance_id: "system-logical-cores".to_string(),
                definition_id: system::LOGICAL_CORES_DEFINITION_ID.to_string(),
                definition_revision: 1,
                interval_ms: 300_000,
                window_ms: 1,
                retained_windows: 1,
            },
        ];
        d.apply_plan("static-facts", &instances);
        assert!(d.memory.is_none(), "动态内存不在计划里，不应创建动态窗口聚合器");
        let ratio = memory::available_ratio(
            memory::Sourced { value: 4, source: ReadSource::Host },
            memory::Sourced { value: 16, source: ReadSource::Host },
        )
        .unwrap();
        d.tick_inner(Instant::now(), None, Some(Ok(MemoryReading::Ratio(ratio))));
        let samples = d.buffer().drain(Instant::now());
        assert_eq!(samples.len(), 2, "静态核数与总内存应各产出一条");
        assert!(samples.iter().any(|s| s.definition_id == system::LOGICAL_CORES_DEFINITION_ID));
        assert!(samples.iter().any(|s| {
            s.definition_id == memory::TOTAL_MEMORY_DEFINITION_ID
                && s.value() == Some(16.0)
                && s.scope == "execution-host"
        }));
    }

    // ── TelemetryDriver：② 最危险的一格——reset 必须由 revision 实际变化触发 ──

    #[test]
    fn driver_同一revision重复拉取不重建采集器() {
        let mut d = TelemetryDriver::new(Some("execution-host".to_string()), None);
        let instances = vec![PlanInstance {
            instance_id: "host-cpu".to_string(),
            definition_id: cpu::definition_id().to_string(),
            definition_revision: 1,
            interval_ms: 2000,
            window_ms: 10_000,
            retained_windows: 4,
        }];
        d.apply_plan("r1", &instances);
        let epoch_first = match &d.cpu.as_ref().unwrap().mode {
            CpuMode::Active(agg) => agg.collector_epoch().to_string(),
            _ => panic!(),
        };
        // 同一 revision 再拉一次——不该重建（否则 30s 轮询=30s 生效窗口时功能永久不生效）。
        d.apply_plan("r1", &instances);
        let epoch_second = match &d.cpu.as_ref().unwrap().mode {
            CpuMode::Active(agg) => agg.collector_epoch().to_string(),
            _ => panic!(),
        };
        assert_eq!(epoch_first, epoch_second, "同一 revision 不得重建采集器（collector_epoch 应保持不变）");
    }

    #[test]
    fn counterproof_revision变化才重建_不是每次拉到就重建() {
        // 与上一条构成反证对：证明"revision 不变不重建"不是因为 apply_plan 压根什么都不做，
        // 而是它确实会在 revision 真的变化时重建（否则上一条测试也会因为"从不重建"而通过，
        // 变成一条没有判别力的用例）。
        let mut d = TelemetryDriver::new(Some("execution-host".to_string()), None);
        let instances = vec![PlanInstance {
            instance_id: "host-cpu".to_string(),
            definition_id: cpu::definition_id().to_string(),
            definition_revision: 1,
            interval_ms: 2000,
            window_ms: 10_000,
            retained_windows: 4,
        }];
        d.apply_plan("r1", &instances);
        let epoch_r1 = match &d.cpu.as_ref().unwrap().mode {
            CpuMode::Active(agg) => agg.collector_epoch().to_string(),
            _ => panic!(),
        };
        d.apply_plan("r2", &instances);
        let epoch_r2 = match &d.cpu.as_ref().unwrap().mode {
            CpuMode::Active(agg) => agg.collector_epoch().to_string(),
            _ => panic!(),
        };
        assert_ne!(epoch_r1, epoch_r2, "revision 真的变化时必须重建（换新 collector_epoch）");
    }

    #[test]
    fn driver_信号不在计划里则不产生采集器_也不报unsupported() {
        // definitionId 匹配不上任何已知信号：当前直接忽略，不建采集器——这条边界本来就是
        // T5 registry 的职责范围，T4 不发明一个"未知信号"的四态语义。
        let mut d = TelemetryDriver::new(Some("execution-host".to_string()), Some("execution-host".to_string()));
        d.apply_plan("r1", &[]);
        d.tick(Instant::now());
        assert!(d.buffer().drain(Instant::now()).is_empty(), "空计划不应产出任何样本");
    }

    #[test]
    fn counterproof_driver_definition_revision不匹配时产出unsupported不是沉默() {
        // 光比对 definitionId 不够——manager 未来把口径升到 revision 2 时，一个只查
        // definitionId 的实现会照样把新计划接进 Active 模式，用旧口径的代码响应一个它并不
        // 真的理解的新 definition（这正是 revision 字段要防的"猜"）。
        //
        // 🔴 team-lead 2026-09-10 指出的更正：光"不建 Active 采集器"不够——那等于"没有样本"，
        // 跟"采集器崩了/网络断了/计划没下发"在 manager 侧完全同形。必须真的产出一条
        // Unsupported(DEFINITION_REVISION_UNSUPPORTED) 样本，且身份字段用 plan 自己声明的
        // instanceId/definitionRevision（不是这台 runner 本地认识的版本）。
        let mut d = TelemetryDriver::new(Some("execution-host".to_string()), None);
        let unrecognized_revision = cpu::definition_revision() + 1; // 本 runner 不认识的新口径
        let instances = vec![PlanInstance {
            instance_id: "host-cpu-v2".to_string(),
            definition_id: cpu::definition_id().to_string(),
            definition_revision: unrecognized_revision,
            interval_ms: 2000,
            window_ms: 10_000,
            retained_windows: 4,
        }];
        d.apply_plan("r1", &instances);
        let collector = d.cpu.as_mut().expect("definitionId 认识时必须建出采集器——不能因为 revision 不对就沉默");
        let sample = collector
            .tick(Instant::now(), Ok(snap(0, 0)))
            .expect("definitionRevision 不匹配是静态事实，第一次 tick 就该产出诊断样本");
        assert_eq!(
            sample.status,
            SampleStatus::Unsupported(super::super::DEFINITION_REVISION_UNSUPPORTED.to_string()),
            "必须是明确的 Unsupported + 专属诊断码，不是 Failed，也不是被吞掉"
        );
        assert_eq!(sample.value(), None);
        assert_eq!(sample.instance_id, "host-cpu-v2", "身份用 plan 自己声明的 instanceId，不是本地写死的");
        assert_eq!(
            sample.definition_revision, unrecognized_revision,
            "definitionRevision 必须回显 plan 实际问的那个版本，不能被替换成 cpu::definition_revision()——\
             否则 manager 会误以为 runner 理解了它问的东西"
        );
    }

    #[test]
    fn driver_端到端_cpu完整走一遍窗口后样本落进本地缓冲() {
        // T4 ② 的验收点：② 接上那一刻——用合成时钟 + 注入读数走**跟生产完全相同**的
        // `tick_inner` 路径，确认样本真的落进 SampleBuffer（T4 不上报，缓冲是唯一能验的终点）。
        let mut d = TelemetryDriver::new(Some("execution-host".to_string()), None);
        let instances = vec![PlanInstance {
            instance_id: "host-cpu".to_string(),
            definition_id: cpu::definition_id().to_string(),
            definition_revision: 1,
            interval_ms: 2000,
            window_ms: 10_000,
            retained_windows: 4,
        }];
        d.apply_plan("r1", &instances);
        assert!(d.buffer().is_empty(), "应用计划本身不产出样本");

        let t0 = Instant::now();
        d.tick_inner(t0, Some(Ok(snap(1000, 10_000))), None);
        for i in 1..=4u64 {
            d.tick_inner(t0 + Duration::from_secs(2 * i), Some(Ok(snap(1000 + 100 * i, 10_000 + 1000 * i))), None);
        }
        assert!(d.buffer().is_empty(), "窗口未满前不该产出样本");
        let produced_at = t0 + Duration::from_secs(10);
        d.tick_inner(produced_at, Some(Ok(snap(1500, 15_000))), None);

        // T5 复核 J：走跟生产完全相同的 tick_inner → SampleBuffer 路径，样本产出 5s 后
        // 才被"取出上报"（drain），age_ms 必须反映这 5s 的真实驻留时长，不能是 tick_inner
        // 内部构造时那个恒为 0 的占位值——这条断言直接对着 mutation J 要求的"改回硬编码 0
        // 必须变红"设计。
        let drained = d.buffer().drain(produced_at + Duration::from_secs(5));
        assert_eq!(drained.len(), 1, "一个完整窗口应恰好落进缓冲一条样本");
        assert_eq!(drained[0].status, SampleStatus::Ok(0.1));
        assert_eq!(drained[0].instance_id, "host-cpu");
        assert_eq!(drained[0].age_ms, 5_000, "落缓冲 5s 后才被取走上报，age_ms 必须是 5000，不是构造时的占位值 0");
    }

    #[test]
    fn driver_信号不存在时tick不读不写() {
        // memory 未在计划里 ⇒ tick_inner 传入 memory_read=Some(..) 也不该被采纳
        // （collector 是 None，(Some, Some) 的元组匹配会因为 collector 侧是 None 而落空）。
        let mut d = TelemetryDriver::new(Some("execution-host".to_string()), None);
        let instances = vec![PlanInstance {
            instance_id: "host-cpu".to_string(),
            definition_id: cpu::definition_id().to_string(),
            definition_revision: 1,
            interval_ms: 2000,
            window_ms: 10_000,
            retained_windows: 4,
        }];
        d.apply_plan("r1", &instances);
        assert!(d.memory.is_none(), "计划里没有内存实例，不该凭空建出内存采集器");
        d.tick_inner(
            Instant::now(),
            Some(Ok(snap(0, 0))),
            Some(Ok(MemoryReading::Gauge { value: 0.5, source: ReadSource::Host, total_bytes: 16_000 })),
        );
        assert!(d.buffer().is_empty(), "没有 cpu 没有 memory 窗口都还没攒满，且 memory 采集器压根不存在");
    }
}
