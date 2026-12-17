//! runner-telemetry-v1 的**采集侧**（docs/design/33 §五 T2）。
//!
//! 【意图】把「这台机器现在多忙」变成**带状态的样本**，而不是一个数字。
//! 样本的 wire 形态在 `manager/schema/telemetry.ts`（T1 已冻结）；本模块只负责**产生**它。
//!
//! 【三条不能违反的约束】
//! 1. **累计计数差，不用 load average**：Linux 的 load 含不可中断睡眠，不是 CPU 时间比例
//!    （32 号 §5.1）。主源是 `/proc/stat` 的 busy/total 差分。
//! 2. **参数全部来自下发的计划**：采样间隔、窗口长度、保留窗数一个都不写死默认——写死了就会
//!    被下一个人当成「已经定好的值」，而 32 号 §十一 明说这些数未经标定。
//! 3. **窗口内任意一次读失败 ⇒ 该窗口 `failed`**，不拿剩下的点凑一个值（32 号 §358：
//!    「失败位置也留下缺口，不能拼成不存在的连续成功」）。
//!
//! 【与心跳的隔离】本模块不含任何网络/心跳调用；它只被一个**独立 task** 驱动（见 `telemetry_loop`），
//! 采集失败或超时不会让心跳停摆（32 号 §230）。任务本身的接线在 T4（计划拉取）落地后完成。

pub mod collector;
pub mod cpu;
pub mod memory;
pub mod system;

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// 一次**累计**计数快照（jiffies 或等价物）。利用率只能由两次快照的差算出来。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CounterSnapshot {
    /// 累计忙碌时间（user+nice+system+irq+softirq+steal；**排除 idle 与 iowait**）。
    pub busy: u64,
    /// 累计总时间。
    pub total: u64,
}

/// 样本状态。**四态在采集侧就分开**：非 ok 时 `Sample.value` 恒为 `None`，
/// 不存在「用 0 表示没测到」这种表达（wire 契约见 T1）。
#[derive(Debug, Clone, PartialEq)]
pub enum SampleStatus {
    /// 采到了：值是**窗口内**的忙碌比例（0.0..=1.0）。0 与 1 都是合法真实值。
    ///
    /// ⚠️ 这里只装 `f64`：wire 侧（T1 判据③）已验证能过 boolean / string / 结构化值，但
    /// **内部类型还窄**。T12 要接「配置指纹」这类结构化信号时，本类型必须换成能装通用值的
    /// 形式——**这是 T12 的前置，不是 T2 的缺陷**（T2 复核 F4）。
    Ok(f64),
    /// 该测但没测到（读失败/超时/计数回退）。带机器可判的错误码，不带值。
    Failed(String),
    /// 本平台没有这个能力（例如 macOS 上读 `/proc/stat`）。**与 Failed 是两回事**：
    /// Failed 要查探针，Unsupported 要查适配方向。
    Unsupported(String),
}

/// 一条待上报的样本。字段名与 `manager/schema/telemetry.ts` 的 wire 形态逐字对应。
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub instance_id: String,
    pub definition_id: String,
    pub definition_revision: u64,
    /// 采集器**实例**的 epoch（T3·补：与 batch 级 `epoch` 是两个东西，见
    /// `new_collector_epoch()` 的文档）。**由聚合器自己填**（`WindowAggregator`/
    /// `GaugeAggregator` 在 `new()`/`reset_for_new_plan()` 时生成），不是 `bind()` 填的
    /// 外部身份字段——它跟 `sample_seq` 同类：聚合器自己的内部状态，不是调用方提供的。
    pub collector_epoch: String,
    pub sample_seq: u64,
    /// 相对**本次发送**的年龄（32 号 §321：不带墙钟时间戳，避免依赖两台机器时钟同步）。
    ///
    /// 🔴 **T5 复核 J（team-lead 2026-09-10 裁定，reviewer 发现）**：这句文档曾经说"由
    /// `drain_pending` 在取件时刻按窗口结束时间算出"——**那是错的，指向一个生产从未调用过的
    /// 机制**。T4 把驱动层的落地方式从"聚合器自己的 `pending` 冗余重传队列 + `drain_pending`
    /// 取件"换成了"`observe()`/`tick()` 的即时返回值直接落 `SampleBuffer`"（为了失败时不丢
    /// 样本，这个选择本身没错），**但没有把 `drain_pending` 原本承担的"取件时按真实驻留时长
    /// 算 age_ms"这个责任转移过去**——换机制时只看到了"我不用这条路径了"，没问"这条路径
    /// 顺带算了什么、我的新路径还欠着这笔账吗"（这是 §69「换一个做法要问它顺带做了什么」的
    /// 镜像：**换掉一个机制时要反过来问它顺带承担了什么**）。
    /// 后果：本字段在这里（`WindowAggregator::maybe_emit`/`GaugeAggregator::observe`/
    /// `UnsupportedOnce::tick`）产出时恒为 `0`，一路不变地进本地缓冲，直到转 wire 都没有
    /// 任何环节碰过它——**恒 0 比字段缺失更糟**：缺字段会让消费方处理缺失（会响），恒 0
    /// 长得像一次真实测量（不响，且系统性把 manager 侧重建的观察区间算新，退避/manager
    /// 不可达导致样本在本地积压几分钟时尤其失真）。
    /// ⇒ **这里的 `0` 只是构造时的占位值，从不是要发出去的真实值**——真正的值由
    /// `SampleBuffer::snapshot()`/`drain()` 在**即将转 wire 的那一刻**，按样本在缓冲里
    /// 实际驻留的时长重新算出（复用 `age_ms_since`，与 `drain_pending` 用的是同一段计算，
    /// 不是两份各自实现）。
    pub age_ms: u64,
    pub window_ms: u64,
    pub aggregation: String,
    /// 读数的可见域（`execution-host` / `execution-container`）。异构池里这是关键字段：
    /// 宿主满载时容器自身 cgroup 可以接近 0（32 号 §5.1）。
    pub scope: String,
    pub status: SampleStatus,
}

/// 样本身份（wire 上除了值与时刻之外的那几个字段）。**用结构体一次填全**，避免调用方漏填
/// 其中某一个——wire 侧有 `min(1)`/`positive`，漏填会 400，**不静默**，但也不该靠 400 才发现
/// （T2 复核 F3）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SampleIdentity {
    pub instance_id: String,
    pub definition_id: String,
    pub definition_revision: u64,
    pub scope: String,
}

impl Sample {
    /// 把身份字段一次写全（`aggregation` 由聚合器自己决定，不由调用方填）。
    pub fn bind(&mut self, identity: &SampleIdentity) {
        self.instance_id = identity.instance_id.clone();
        self.definition_id = identity.definition_id.clone();
        self.definition_revision = identity.definition_revision;
        self.scope = identity.scope.clone();
    }

    /// 非 ok 时值必须缺席——这是 wire 契约，在这里做成不可绕过的方法而不是靠调用方自觉。
    ///
    /// T5 接上：生产调用方是 `mgr/client.rs::to_wire_telemetry_sample()`，构造
    /// POST /samples 的 wire payload 时用它取值，不靠手动 match 自觉。
    pub fn value(&self) -> Option<f64> {
        match self.status {
            SampleStatus::Ok(v) => Some(v),
            _ => None,
        }
    }
}

/// 采集器读取一次的结果：Ok=拿到快照；Err=机器可判的错误码（进 `failed`）。
pub type ReadResult = Result<CounterSnapshot, String>;

/// 生成一个新的**采集器实例 epoch**（wire 上的 `collectorEpoch`）。
///
/// 唯一要求：同一 `instanceId` 下，**两个不同的采集器实例不能同值**（32 号 §177）。
/// 实例重建的两种情形都要覆盖：**进程重启** 与 **进程内 task 重启 / 计划变更**。
///
/// 🔴 **为什么不用现成的 `state.epoch`**（下一个人看到这里用随机值，第一反应会是这个）：
/// `<runner epoch>-<实例内计数>` 四条判据确实都过，但它的唯一性是**三环组合出来的**：
/// ```
///   ① epoch 唯一            ← 靠 runner-state.json 不丢
///   ② 文件丢了不静默复用     ← 靠 manager 的 runners_name_uq（409）——它是为【防重名】存在的
///   ③ 真重注册也不撞         ← 靠身份键含 runnerId，而 runnerId 会变——那是注册流程的副产物
/// ```
/// ⚠️ ②③ 都不是为 `collectorEpoch` 存在的 ⇒ **将来有人为了别的需求动它们时不会想到这里**
/// （例如"同名重注册复用原 runnerId"这个完全合理的运维需求会让 ②③ 同时失效）。
/// ⇒ 判据：**一个保证如果依赖两个"为别的目的而存在"的机制，它就不是保证，是巧合的稳定。**
/// ⇒ 随机值只有一环——它自己。（`rand` 本就是这个 crate 的依赖，不引入新机制。）
///
/// 可读性不进值本身，用日志解决：调用方在实例创建时打印
/// `collector epoch = <值>（创建于 <时刻>，原因：进程启动 / 计划变更）`。
///
/// 【随机源与 fork】`rand` 0.10 的 `ThreadRng` 是 ChaCha12，由 `SysRng`（getrandom）播种，
/// 每 64 kB 自动重播。🔴 **rand 文档明写：fork 后不自动重播**。
/// 本进程不 fork（全源码 grep 无 `libc::fork`；`Command` 是 fork+exec，exec 前不跑我们的代码）
/// ⇒ 当前安全。**若将来引入 fork，子进程必须 `rand::rng().reseed()`**，否则父子生成同一个值。
pub fn new_collector_epoch() -> String {
    format!("{:032x}", rand::random::<u128>())
}

/// 错误码：这台机器**没配** scope（T0.1 未验证）⇒ 修法：跑探针、填 `[telemetry]` 配置。
///
/// ⚠️ 与 `UNKNOWN_SCOPE`（配了但 registry 不认 ⇒ 改 registry/拼写）是**两个码，别合并**
/// ——两者都是 unsupported、都没有 value，但修复路径不同（§㉞：说了但说错了）。
///
/// 🔴 **单一真相源**：本常量是 runner 侧唯一定义处（此前是三处字面量）。manager 侧（T5）
/// 将来要用同一个字面量时，应走 `_protocol.json` 生成链（与 `CONTROL_CAPABILITIES` 同一机制），
/// **不要两边各手写一遍**——wire 上 `errorCode` 是开放字符串，各写一遍会静默漂移且两边都合法
/// （qa 2026-09-10 指出，§67 同族）。
pub const SCOPE_NOT_VERIFIED: &str = "SCOPE_NOT_VERIFIED";

/// 错误码：scope 值配了，但 manager 的 definition registry 不认（T5 落地；**由 manager 侧产生**）。
///
/// 等 T5 接线：这个码的产生方是 manager 的 definition registry（尚不存在），runner 侧
/// 目前唯一的角色是"单一真相源"（供 T5 时 manager 与 runner 都不各写一遍字面量，见上方
/// 文档）；T5 落地后 runner 收到带这个 errorCode 的 ack 时可能要据此打日志，那才是真正
/// 的调用点。
#[allow(dead_code)]
pub const UNKNOWN_SCOPE: &str = "UNKNOWN_SCOPE";

/// 错误码：plan instance 的 `definitionId` 这台 runner 认识，但 `definitionRevision`
/// 不是这台 runner 实现的那个版本（**由 runner 侧产生**，team-lead 2026-09-10 裁决）。
///
/// 🔴 **为什么不能只是"不建采集器、不产出任何样本"**：那样"这台机器不理解这个 revision"
/// 与"采集器崩了/网络断了/计划没下发"在 manager 侧**完全同形**——四态设计要防的正是这个：
/// **"没测到"绝不能表现成"什么都没有"。** ⇒ 必须真的产出一条
/// `SampleStatus::Unsupported(DEFINITION_REVISION_UNSUPPORTED)` 样本，让 manager 明确知道
/// "这台机器不支持这个 revision"，而不是让它去猜一个跟"信号缺失"外观相同的空白。
///
/// ⚠️ 与 `SCOPE_NOT_VERIFIED`/`UNKNOWN_SCOPE` 是**第三个码，不能并入任何一个**：
/// ```
/// SCOPE_NOT_VERIFIED             ← definitionId+definitionRevision 都认识，只是本地未配置 scope
/// UNKNOWN_SCOPE                  ← scope 配了，但 registry 不认这个 scope 值
/// DEFINITION_REVISION_UNSUPPORTED ← definitionId 认识，但 definitionRevision 对不上
/// ```
/// 三者修复路径完全不同（跑 T0.1 探针 / 改 registry 或拼写 / 升级 runner 到匹配的口径版本），
/// 合并成一个码会让运维看到"信号没了"却分不清该做哪件事。
pub const DEFINITION_REVISION_UNSUPPORTED: &str = "DEFINITION_REVISION_UNSUPPORTED";

/// 把配置里的「这台机器的视角」解析成能不能报值。
///
/// 🔴 **未配置 = 未验证 = 不报值**（`Err` 由调用方转成 `SampleStatus::Unsupported`）。
/// 默认值的选择是**不对称代价**决定的（team-lead 2026-09-09 裁决）：
///   默认 `execution-host` 而实际读到容器视角 ⇒ **满载机器恒显最闲，比没有这个功能更糟**；
///   默认未验证 ⇒ 该信号暂时不参与调度，等 T0.1 实测后填配置，**只是没收益**。
/// ⇒ 一台**未经 T0.1 验证**的机器必须表现得像「我不知道」，而不是「我读到了宿主值」。
/// 这与四态设计是同一条纪律：没测到就是没测到，不许用一个看起来合理的默认值顶上去。
///
/// ─────────────────────────────────────────────
/// 【两个错误码**不能合并**（team-lead 2026-09-10 裁决）】
/// ```
/// SCOPE_NOT_VERIFIED  ← 这台机器【没配】        ⇒ 修法：跑 T0.1 探针，填 [telemetry] 配置
/// UNKNOWN_SCOPE       ← 配了，但 registry 不认  ⇒ 修法：改 registry / 改拼写
/// ```
/// 两者都是 `unsupported`、都没有 value，但**修复路径完全不同**。合并成一个码，运维看到
/// 「内存信号没了」就分不清是没配还是配错（§㉞：说了但说错了）。
/// `UNKNOWN_SCOPE` 由 T5 的 definition registry 在**接收**该样本时给出——不是整批 400，
/// 也不是静默丢弃（前者会让滚动升级窗口里新 runner 报新值时整台机器全瞎）。
/// ─────────────────────────────────────────────
///
/// 【T5 三条前提（散在三条消息里，这里收口）】
/// 1. **分子分母必须同源**（如内存可用率）：混源 ⇒ `Err`，不出数。危险的是「分子取容器限额、
///    分母取宿主总量」那种——它算出的是**一个完全合法的百分比**（6.25%），静默把好机器摘出池子。
///    唯一证明手段是单测 + mutation（端到端验不到：混源在源头就被拦住，永远不会上 wire）。
/// 2. **来源标记不进 wire**：落在内部类型，构造 ratio 时比对；wire 用 `scope` 表达统一后的来源。
/// 3. **未注册 scope ⇒ `unsupported` + `UNKNOWN_SCOPE`**（见上）。
pub fn verified_scope(configured: Option<&str>) -> Result<&str, String> {
    match configured.map(str::trim) {
        Some(value) if !value.is_empty() => Ok(value),
        _ => Err(SCOPE_NOT_VERIFIED.to_string()),
    }
}

/// 把"样本产出时刻"到"现在"经过的真实时长换算成 wire 上的 `ageMs`。
///
/// 🔴 T5 复核 J：`WindowAggregator`/`GaugeAggregator` 的 `drain_pending`（未被生产调用，见
/// `Sample::age_ms` 的文档）与生产实际使用的 `SampleBuffer::snapshot()`/`drain()` 共用这
/// 一段计算，不是两处各自写一份 `now.saturating_duration_since(...).as_millis()`——
/// 换机制时如果各写各的，将来只改一处、另一处悄悄漂移的风险跟"手工维护第二份表"是同一条
/// 纪律（§㊽）。
fn age_ms_since(produced_at: Instant, now: Instant) -> u64 {
    now.saturating_duration_since(produced_at).as_millis() as u64
}

/// 窗口聚合器：把 `interval` 一次的累计快照读成 `window` 一个的样本。
///
/// 【为什么是「一个窗口一条样本」】manager 侧的证据模型要求「3 个连续窗口」，窗口本身就是
/// 证据单位（32 号 §7.3）；一条样本对应一个完整窗口，`windowMs` 随样本上报。
pub struct WindowAggregator {
    interval: Duration,
    window: Duration,
    retained: usize,
    seq: u64,
    window_start: Option<(Instant, CounterSnapshot)>,
    last: Option<(Instant, CounterSnapshot)>,
    /// 本窗口内是否出现过失败——一旦出现，整个窗口作废（不拼凑）。
    window_error: Option<String>,
    pending: VecDeque<(Sample, Instant)>,
    /// 换计划时被丢掉的待上报样本数。**必须可观测**：否则「计划变更造成的缺口」与「采集
    /// 正常」在 manager 侧长得一样（T2 复核 F5）。
    dropped_on_plan_change: u64,
    /// 本采集器**实例**的 epoch（T3·补：`(runnerId, instanceId, definitionRevision,
    /// collectorEpoch, sampleSeq)` 身份键的一环）。`new()` 生成一次，`reset_for_new_plan()`
    /// 换新——唯一要求是「同一 instanceId 下两个不同的采集器实例不能同值」，见
    /// `new_collector_epoch()` 的文档；换计划属于「实例重建」的一种，必须换新。
    collector_epoch: String,
}

impl WindowAggregator {
    /// 参数**全部来自计划**（32 号 §2.1：采样间隔/窗口长度/保留窗数由 manager 下发）。
    /// `retained` 为 0 时按 1 处理——保留 0 个窗口等于永远不上报，那是配置错误而不是策略。
    pub fn new(interval: Duration, window: Duration, retained: usize) -> Self {
        Self {
            interval,
            window,
            retained: retained.max(1),
            seq: 0,
            window_start: None,
            last: None,
            window_error: None,
            pending: VecDeque::new(),
            dropped_on_plan_change: 0,
            collector_epoch: new_collector_epoch(),
        }
    }

    // 等 T5 接线：`interval()`/`window()` 目前没有生产调用方——T4 的驱动层
    // （`telemetry/collector.rs`）构造聚合器时参数来自 plan instance 本身，调用方已经知道
    // 这两个值，不需要回头再问聚合器。留着是因为它们是聚合器公开状态的一部分（跟
    // `dropped_on_plan_change()`/`collector_epoch()` 同级别的只读访问器），T5 若要做诊断
    // 端点（比如"这台机器当前每个信号的实际采集参数"）会用得上。
    #[allow(dead_code)]
    pub fn interval(&self) -> Duration {
        self.interval
    }

    #[allow(dead_code)]
    pub fn window(&self) -> Duration {
        self.window
    }

    /// 当前采集器实例的 epoch——调用方在实例创建/重建时打印日志用
    /// （`new_collector_epoch()` 文档建议的可读性落点：日志，不编码进值本身）。
    pub fn collector_epoch(&self) -> &str {
        &self.collector_epoch
    }

    /// 因换计划而被丢弃的待上报样本数（单调递增，不因再次换计划清零）。
    pub fn dropped_on_plan_change(&self) -> u64 {
        self.dropped_on_plan_change
    }

    /// 喂一个采样点。窗口满时返回**恰好一条**样本（否则 `None`）。
    ///
    /// 调用方负责按 `interval` 的节奏调用；本方法不自己 sleep（可测性：时间由参数传入）。
    pub fn observe(&mut self, now: Instant, read: ReadResult) -> Option<Sample> {
        match (&mut self.window_start, read) {
            (None, Ok(snapshot)) => {
                self.window_start = Some((now, snapshot));
                self.last = Some((now, snapshot));
                // 🔴 必须清掉开窗**之前**那次失败。不清的话，窗口满时会取到它，
                // 于是报出一个 `Failed(READ_TIMEOUT)`，**而这个窗口里一次超时都没有**——
                // 「说了但说错了」比静默失效更费人：用户会去查一个不存在的超时。
                // 规则只有一条：**只有窗口内的失败作废整窗**（T2 复核 F2）。
                self.window_error = None;
                None
            }
            (None, Err(_code)) => {
                // 窗口还没开始就失败：**什么都不做**。
                // ⚠️ 这里曾写成 `self.window_error = Some(code)`，但那是【只写不读】的：
                // 唯一消费路径（maybe_emit）必须先经过 `(None, Ok)` 把它清掉（T2 复核 F2），
                // 所以那个赋值没有任何读取者。留着会让下一个人以为它有用。
                None
            }
            (Some(_), Ok(snapshot)) => {
                self.last = Some((now, snapshot));
                self.maybe_emit(now)
            }
            (Some(_), Err(code)) => {
                // 窗口内失败 ⇒ 整窗作废（32 号 §358）。不更新 last：那会让下一个窗口
                // 跨过这段缺口，拼出一段不存在的连续成功。
                self.window_error = Some(code);
                self.maybe_emit(now)
            }
        }
    }

    fn maybe_emit(&mut self, now: Instant) -> Option<Sample> {
        let (start_at, start_snapshot) = self.window_start?;
        if now.duration_since(start_at) < self.window {
            return None;
        }
        self.seq += 1;
        let status = if let Some(code) = self.window_error.take() {
            SampleStatus::Failed(code)
        } else {
            match self.last {
                Some((_, end_snapshot)) => ratio(start_snapshot, end_snapshot),
                // 结构上不该发生：窗口已开但 last 为空。宁可报失败也不编一个值。
                None => SampleStatus::Failed("WINDOW_NO_END_SNAPSHOT".to_string()),
            }
        };
        let sample = Sample {
            instance_id: String::new(), // 由调用方按计划填
            definition_id: String::new(),
            definition_revision: 0,
            collector_epoch: self.collector_epoch.clone(),
            sample_seq: self.seq,
            age_ms: 0,
            window_ms: self.window.as_millis() as u64,
            aggregation: "delta-ratio".to_string(),
            scope: String::new(),
            status,
        };
        // 开新窗：起点 = 当前快照；失败过的窗口不留 last 复用。
        self.window_start = self.last.map(|(_, snap)| (now, snap));
        self.window_error = None;
        self.pending.push_back((sample.clone(), now));
        while self.pending.len() > self.retained {
            // 超出保留量就丢最老的——丢的是历史，不是当前值（32 号 §2.1「留 4 不留 3」）。
            self.pending.pop_front();
        }
        Some(sample)
    }

    /// 取出待上报的样本，并按 `now` 计算每条相对发送时刻的 `age_ms`。
    /// 取走后不再重复给出（重传由上层按 sampleSeq 幂等处理，不靠这里保留副本）。
    ///
    /// 等 T5 接线：这是"保留窗口数=4"那套冗余重传机制的取件口——T4 驱动层
    /// （`CpuCollector::tick`）直接消费 `observe()` 的即时返回值落本地缓冲，不走这条路径
    /// （`pending` 仍在内部按 `retained` 正常累计/淘汰，只是没人来 `drain_pending`）。
    /// 真正的消费者是 T5 的上报循环：每次要发一批时从这里取，带着最近几个窗口做冗余重传。
    #[allow(dead_code)]
    pub fn drain_pending(&mut self, now: Instant) -> Vec<Sample> {
        let drained: Vec<_> = self.pending.drain(..).collect();
        drained
            .into_iter()
            .map(|(mut sample, window_end)| {
                sample.age_ms = age_ms_since(window_end, now);
                sample
            })
            .collect()
    }

    /// 计划变了（参数/revision 变化）⇒ 原始窗不再兼容，重置计数与窗口。
    /// **不重置 `seq`**：样本身份要单调，跨计划版本也不能复用旧序号（32 号 §177）。
    /// **必须换新 `collector_epoch`**：这是采集器实例的重建，`(instanceId, collectorEpoch,
    /// sampleSeq)` 身份键要求实例一换就换新 epoch，否则 manager 会把新窗口的 seq
    /// 误判成旧实例的重复/旧重发（T3·补）。
    pub fn reset_for_new_plan(&mut self, interval: Duration, window: Duration, retained: usize) {
        self.interval = interval;
        self.window = window;
        self.retained = retained.max(1);
        self.window_start = None;
        self.last = None;
        self.window_error = None;
        self.dropped_on_plan_change += self.pending.len() as u64;
        self.pending.clear();
        self.collector_epoch = new_collector_epoch();
    }
}

/// 由两个累计快照算窗口内的忙碌比例。**计数回退必须报失败**，不能算成 0.0 或负数——
/// CPU 计数倒退（热插拔、虚拟化层重置）时，「算出一个值」比「报没测到」危险得多。
fn ratio(start: CounterSnapshot, end: CounterSnapshot) -> SampleStatus {
    if end.total < start.total || end.busy < start.busy {
        return SampleStatus::Failed("COUNTER_WENT_BACKWARDS".to_string());
    }
    let total_delta = end.total - start.total;
    if total_delta == 0 {
        // 窗口内总时间没有推进：说明读的不是会动的计数（或被虚拟化成了常量）。
        return SampleStatus::Failed("COUNTER_NOT_ADVANCING".to_string());
    }
    let busy_delta = end.busy - start.busy;
    if busy_delta > total_delta {
        // busy 不可能超过 total；出现即口径错了（例如把 guest 重复计了一次）。
        return SampleStatus::Failed("BUSY_EXCEEDS_TOTAL".to_string());
    }
    SampleStatus::Ok(busy_delta as f64 / total_delta as f64)
}

/// 瞬时量（gauge）的窗口聚合：取窗口内的**最小值**（32 号 §4.2 示例里内存用 `min`）。
///
/// 与 `WindowAggregator` 共享同一条规则：**窗口内任意一次读失败 ⇒ 整窗作废**。对 min 聚合
/// 这条尤其重要——缺掉的点可能正是那个高峰，用剩下的点取 min 会系统性低估压力。
pub struct GaugeAggregator {
    interval: Duration,
    window: Duration,
    retained: usize,
    seq: u64,
    window_start: Option<Instant>,
    min: Option<f64>,
    window_error: Option<String>,
    pending: VecDeque<(Sample, Instant)>,
    /// 同 `WindowAggregator::dropped_on_plan_change`：换计划丢弃必须可观测（T2 复核 F5）。
    dropped_on_plan_change: u64,
    /// 同 `WindowAggregator::collector_epoch`：`new()` 生成一次，`reset_for_new_plan()` 换新。
    collector_epoch: String,
}

impl GaugeAggregator {
    pub fn new(interval: Duration, window: Duration, retained: usize) -> Self {
        Self {
            interval,
            window,
            retained: retained.max(1),
            seq: 0,
            window_start: None,
            min: None,
            window_error: None,
            pending: VecDeque::new(),
            dropped_on_plan_change: 0,
            collector_epoch: new_collector_epoch(),
        }
    }

    pub fn dropped_on_plan_change(&self) -> u64 {
        self.dropped_on_plan_change
    }

    /// 同 `WindowAggregator::collector_epoch()`。
    pub fn collector_epoch(&self) -> &str {
        &self.collector_epoch
    }

    /// 计划变更 ⇒ 原始窗不再兼容，重置窗口。**不重置 `seq`**（样本身份要单调）。
    /// **换新 `collector_epoch`**——理由同 `WindowAggregator::reset_for_new_plan`。
    pub fn reset_for_new_plan(&mut self, interval: Duration, window: Duration, retained: usize) {
        self.interval = interval;
        self.window = window;
        self.retained = retained.max(1);
        self.window_start = None;
        self.min = None;
        self.window_error = None;
        self.dropped_on_plan_change += self.pending.len() as u64;
        self.pending.clear();
        self.collector_epoch = new_collector_epoch();
    }

    // 等 T5 接线：同 `WindowAggregator::interval()`——调用方（T4 驱动层）构造时已经知道
    // 这个值，不需要回头再问。
    #[allow(dead_code)]
    pub fn interval(&self) -> Duration {
        self.interval
    }

    pub fn observe(&mut self, now: Instant, read: Result<f64, String>) -> Option<Sample> {
        match self.window_start {
            None => {
                if let Ok(value) = read {
                    self.window_start = Some(now);
                    self.min = Some(value);
                    // 同 WindowAggregator：开窗前的失败不得归给这个窗口（T2 复核 F2）。
                    self.window_error = None;
                } else {
                    self.window_error = read.err();
                }
                None
            }
            Some(start_at) => {
                match read {
                    Ok(value) => self.min = Some(self.min.map_or(value, |m| m.min(value))),
                    Err(code) => self.window_error = Some(code),
                }
                if now.duration_since(start_at) < self.window {
                    return None;
                }
                self.seq += 1;
                let status = if let Some(code) = self.window_error.take() {
                    SampleStatus::Failed(code)
                } else {
                    match self.min.take() {
                        Some(v) => SampleStatus::Ok(v),
                        None => SampleStatus::Failed("WINDOW_NO_READING".to_string()),
                    }
                };
                let sample = Sample {
                    instance_id: String::new(),
                    definition_id: String::new(),
                    definition_revision: 0,
                    collector_epoch: self.collector_epoch.clone(),
                    sample_seq: self.seq,
                    age_ms: 0,
                    window_ms: self.window.as_millis() as u64,
                    aggregation: "min".to_string(),
                    scope: String::new(),
                    status,
                };
                self.window_start = None;
                self.window_error = None;
                self.pending.push_back((sample.clone(), now));
                while self.pending.len() > self.retained {
                    self.pending.pop_front();
                }
                Some(sample)
            }
        }
    }

    // 等 T5 接线：同 `WindowAggregator::drain_pending()` 的理由，T4 走 `observe()` 的即时
    // 返回值落本地缓冲，不走这条冗余重传取件口。
    #[allow(dead_code)]
    pub fn drain_pending(&mut self, now: Instant) -> Vec<Sample> {
        let drained: Vec<_> = self.pending.drain(..).collect();
        drained
            .into_iter()
            .map(|(mut sample, window_end)| {
                sample.age_ms = age_ms_since(window_end, now);
                sample
            })
            .collect()
    }
}

/// 本地样本缓冲的容量。
///
/// **来源**（不是"我觉得够了"）：与 `manager/schema/telemetry.ts` 的
/// `MAX_TELEMETRY_SAMPLES_PER_BATCH` 对齐——它天然表达"一批能发多少"。
/// 推导：采样 2s / 窗口 10s ⇒ 每信号每 10s 产 1 个样本；2 个信号 ⇒ 2 样本/10s
/// ⇒ 256 ÷ 2 = 128 个窗口 ≈ 21 分钟的数据。
///
/// ⚠️ **与 TS 的 `MAX_TELEMETRY_SAMPLES_PER_BATCH` 是两个【不同的量】**（team-lead 2026-09-10 更正）：
/// ```
/// MAX_TELEMETRY_SAMPLES_PER_BATCH = wire 限制：一批最多发多少
/// SAMPLE_BUFFER_CAPACITY          = 本地缓冲：能存多少
/// ⇒ 真正的约束是不等式 SAMPLE_BUFFER_CAPACITY >= 批次上限
///   （缓冲比批次大很正常——分多批发；比批次小才是问题——一次发不满）
/// ```
/// ✅ **T5 接上报时顺手做了**（这条 TODO 写下时就说好了）：批次上限单独定义成自己的常量
/// （见下方 `TELEMETRY_MAX_SAMPLES_PER_BATCH`），不与 `SAMPLE_BUFFER_CAPACITY` 绑成"必须
/// 相等"，只用一条 `>=` 断言约束方向——两个参数还能各自独立调，漂移会在**编译期**响
/// （`const _: () = assert!(...)`），不是运行时才发现。
///
/// ✅ **T5 复核修复（team-lead 2026-09-10 实测发现的真缺陷）**：先前这里是"仍未做的那一半"
/// ——`TELEMETRY_MAX_SAMPLES_PER_BATCH` 是 Rust 侧手写的字面量，跟
/// `manager/schema/telemetry.ts::MAX_TELEMETRY_SAMPLES_PER_BATCH` 不经生成链绑定。
/// **那条"漂移只影响效率、不丢数据"的缓刑理由是错的，且是单向错的**：manager 把这个值
/// **调小**时，wire 的 `z.array().max(N)` 会拒绝整批超限样本（400），而 Rust 侧手写的旧值
/// 仍然更大 ⇒ runner 发出的批次必然超限 ⇒ **上报 100% 失败**，不是"分两批发"那种无害降级。
/// 更隐蔽的是：`SAMPLE_BUFFER_CAPACITY >= TELEMETRY_MAX_SAMPLES_PER_BATCH` 那条编译期断言
/// 比较的是 **Rust 侧两个手写字面量**（永远由同一个人同一次改，天然同步），从未真正覆盖到
/// TS↔Rust 这条会漂移的边——断言全绿、测试全绿，缺陷完全不可见。
/// ⇒ 现在 `TELEMETRY_MAX_SAMPLES_PER_BATCH` 从 `forge_proto::telemetry_limits` 现场生成
/// （`crates/forge-proto/build.rs::read_telemetry_max_samples_per_batch`，从
/// `schema/TelemetrySamplesRequest.json` 的 `samples.maxItems` 读出），不再是手写字面量。
pub const SAMPLE_BUFFER_CAPACITY: usize = 256;

/// wire 上一批最多能带多少条样本——直接复用 `forge_proto` 现场生成的值（见上方
/// `SAMPLE_BUFFER_CAPACITY` 文档），不是 Rust 侧的第二份手写副本。上报循环
/// （`main.rs::telemetry_loop`）用它把 `SampleBuffer::snapshot()` 切成不超过这个数量的一批。
pub use forge_proto::telemetry_limits::TELEMETRY_MAX_SAMPLES_PER_BATCH;

// 🔴 编译期断言，不是运行时检查：`SAMPLE_BUFFER_CAPACITY >= TELEMETRY_MAX_SAMPLES_PER_BATCH`
// 这条不等式如果被打破（manager 把批次上限调大到超过 runner 本地缓冲容量），**在这里就
// 编译不过**，不用等到生产上"缓冲永远发不满一批"才被人肉发现。方向不能反过来断言相等——
// 那会把两个本该独立的参数绑死（见上方"别把两者绑成必须相等"）。现在右边是从 schema 现场
// 生成的值，这条断言第一次真正覆盖了 TS↔Rust 这条边，不再是"两个手写字面量互相比较"。
const _: () = assert!(SAMPLE_BUFFER_CAPACITY >= TELEMETRY_MAX_SAMPLES_PER_BATCH);

/// `ageMs` 超过这个值的样本已无解释价值——直接复用 `forge_proto` 现场生成的值（源头是
/// `manager/schema/telemetry.ts` 的 `MAX_TELEMETRY_AGE_MS`），不是手写的第二份副本。
///
/// 🔴 T5 复核 J-2（team-lead 2026-09-10 裁决，方案 a）：`SampleBuffer::prune_too_old` 用它
/// 在样本转 wire **之前**本地丢弃过旧样本——manager 侧 wire schema 的 `.max()` 原样保留，
/// 但一个遵守协议的 runner 永远不该触发它（见 `manager/schema/telemetry.ts` 里
/// `MAX_TELEMETRY_AGE_MS` 的完整文档，含为什么选 runner 本地丢弃而不是 manager 逐条拒绝）。
pub use forge_proto::telemetry_limits::TELEMETRY_MAX_AGE_MS;

/// `TELEMETRY_MAX_AGE_MS` 的 `Duration` 形式，供 `main.rs::telemetry_loop` 调用
/// `SampleBuffer::prune_too_old` 时直接传入。
pub const TELEMETRY_MAX_AGE: Duration = Duration::from_millis(TELEMETRY_MAX_AGE_MS);

/// 采集侧的**本地样本缓冲**（T4：纯内存，不上报）。
///
/// 🔴 **为什么纯内存不落盘**：T4 阶段这些数据**没有任何消费者**——落盘等于
/// 「数据写下来了但没人读」，与「填了 `[telemetry]` 配置但二进制不读它」**是同一个形状**
/// （我们刚为那个理由推迟了整个部署，不该在代码里再造一个）。落盘还会额外带来
/// 一个要清理的目录、磁盘满这个新失效点、以及「重启后还在」被误读成「数据可靠」的印象。
///
/// 【溢出策略】有界 ring，**丢最老的**——遥测数据**新的更有价值**（旧窗口对当前调度已无用）。
///
/// 🔴 **`dropped_on_overflow` 涨 = 异常，不是预期状态**（T5 已接上上报消费者，
/// `main.rs::telemetry_loop` 会定期 `snapshot()`/`remove_front()` 清走已确认发出的样本）。
/// **这条结论有个已经到期的前身，写在这里防止被重新引用**：这个计数在 T4 阶段（本地缓冲
/// 还没有任何消费者，见上方"为什么纯内存不落盘"）确实必然持续增长，那时是预期状态，
/// 不该为它告警——**但那个"安静"的理由绑定在"T4 无消费者"这个前提上，T5 落地、前提
/// 消失的那一刻，理由就跟着失效了，只是没有任何机制会主动提醒**（跟批次上限常量的缓刑
/// 理由、"计划没提就沉默"那条裁决是同一个形状：一个决定的正当理由挂在另一件事的状态上）。
/// 现在它涨，说明上报跟不上采集（manager 长期不可达、或 `TELEMETRY_MAX_SAMPLES_PER_BATCH`
/// 设小了）——`main.rs::telemetry_loop` 在这个计数**真的增长**时会 `tracing::warn!`
/// （不是每轮都响，是"比上次检查时更大"才响，否则持续溢出会变成刷屏噪音）。
pub struct SampleBuffer {
    capacity: usize,
    /// 每条样本配一个**产出时刻**（T5 复核 J）：`age_ms` 在样本构造时恒为占位值 `0`
    /// （见 `Sample::age_ms` 的文档），真正的年龄要等到 `snapshot()`/`drain()` 把样本
    /// 取出来、即将转 wire 的那一刻，按这个时刻与"现在"的真实间隔重新算出——本缓冲因此
    /// 是唯一知道"这条样本在本地躺了多久"的地方，这个责任不能不接。
    items: VecDeque<(Sample, Instant)>,
    /// 因缓冲满而丢弃的样本数。**单调递增、不清零**（形态与 `dropped_on_plan_change` 对齐）。
    dropped_on_overflow: u64,
    /// 因"躺得太久"（超过 `TELEMETRY_MAX_AGE`）而在本地被丢弃、从未发送出去的样本数
    /// （T5 复核 J-2）。**单调递增、不清零**——跟 `dropped_on_overflow` 同一条纪律：
    /// 丢弃必须可观测，不能静默消失。
    dropped_too_old: u64,
}

impl SampleBuffer {
    pub fn new(capacity: usize) -> Self {
        Self { capacity: capacity.max(1), items: VecDeque::new(), dropped_on_overflow: 0, dropped_too_old: 0 }
    }

    /// 放入一个样本，记下它此刻的产出时刻（供以后算 `age_ms` 用）。满了就丢**最老的**
    /// 并计数（不静默）。
    pub fn push(&mut self, sample: Sample, now: Instant) {
        if self.items.len() >= self.capacity {
            self.items.pop_front();
            self.dropped_on_overflow += 1;
        }
        self.items.push_back((sample, now));
    }

    /// T5 复核 J-2（team-lead 2026-09-10 裁决，方案 a）：把缓冲里"已经躺得比 `max_age`
    /// 还久"的样本本地丢弃，不让它们进入下一次要发送的批次——**这是真正的防线**，不是
    /// manager 侧 wire schema 的 `.max()`（那条原样保留，只是给非遵守协议 runner 的最后
    /// 防线，见 `manager/schema/telemetry.ts` 里 `MAX_TELEMETRY_AGE_MS` 的完整文档：为
    /// 什么选"runner 本地丢弃"而不是"manager 逐条拒绝"——前者不动协议、不改 digest，
    /// 且 runner 是唯一知道"这条样本躺了多久"的一方，源头拦截比对端拦截更早、更省）。
    ///
    /// 丢弃必须可观测（`dropped_too_old`），不能静默消失——这批修复的另一个 bug
    /// （`age_ms` 曾经恒为 0）就是同一条纪律的反面教材：**错了但什么都不响，比错了但
    /// 响一声更危险**。
    ///
    /// 返回本次实际丢弃的条数（调用方决定要不要据此打日志）。
    ///
    /// 🔴 调用位置很重要：必须在 `snapshot()` 建 POST body **之前**调用（见
    /// `main.rs::telemetry_loop` 的上报分支）——顺序反了的话，当次这批里的过旧样本仍然
    /// 会被发出去，要等下一轮才生效，退化成"迟一拍"而不是"从不发生"。
    pub fn prune_too_old(&mut self, now: Instant, max_age: Duration) -> usize {
        let before = self.items.len();
        self.items.retain(|(_, produced_at)| now.saturating_duration_since(*produced_at) <= max_age);
        let pruned = before - self.items.len();
        self.dropped_too_old += pruned as u64;
        pruned
    }

    pub fn dropped_too_old(&self) -> u64 {
        self.dropped_too_old
    }

    /// **非破坏性**地取一份当前内容的快照（克隆，不移除），返回的每条样本的 `age_ms`
    /// 按 `now` 与其产出时刻的真实间隔重新算出（`age_ms_since`，与 `drain_pending`
    /// 共用同一段计算，见该函数文档）——**不是**存进缓冲时那个恒为 `0` 的占位值。
    ///
    /// T5 上报流程要用它，不能直接用 `drain()` 建 POST body——`drain()` 是破坏性的：
    /// 如果先 `drain()` 再发请求，网络失败/超时时这批样本已经从缓冲里消失，永久丢失。
    /// 正确顺序是：`snapshot()` 建 body → 发送 → **成功**收到 ack 后才 `drain()` 真正清空
    /// （见 `main.rs::telemetry_loop` 的上报分支）。本进程遥测 tick 与上报在同一个单线程
    /// 顺序循环里跑，`snapshot()` 与随后的 `drain()` 之间不会有第三方并发写入。
    pub fn snapshot(&self, now: Instant) -> Vec<Sample> {
        self.items
            .iter()
            .map(|(sample, produced_at)| {
                let mut sample = sample.clone();
                sample.age_ms = age_ms_since(*produced_at, now);
                sample
            })
            .collect()
    }

    /// 取走全部样本——**已确认对端收到之后**才调用（见 `snapshot()` 的顺序说明）。
    /// 返回的 `age_ms` 同样按 `now` 重新算出，跟 `snapshot()` 是同一段计算——`drain()`
    /// 与 `snapshot()` 除了"要不要移除"这一点之外不该有第二种年龄口径。
    ///
    /// 生产上报路径实际用的是 `remove_front(n)`（只移除这一批真的确认过的那部分，缓冲可能
    /// 比一批能发的多），不是这个"全清空"的粗粒度版本——保留 `drain()` 是因为它是更通用、
    /// 已被既有测试大量依赖的原语（"取走当前全部内容"），删掉要重写那些测试，价值不成比例。
    #[allow(dead_code)]
    pub fn drain(&mut self, now: Instant) -> Vec<Sample> {
        self.items
            .drain(..)
            .map(|(mut sample, produced_at)| {
                sample.age_ms = age_ms_since(produced_at, now);
                sample
            })
            .collect()
    }

    /// 只移除**最前面**的 `count` 条（`count > 当前长度` 时按当前长度截断，不会 panic）。
    ///
    /// 上报按 `TELEMETRY_MAX_SAMPLES_PER_BATCH` 分批时用它——`snapshot()` 可能比一批能发的
    /// 多（缓冲比批次上限大是正常状态，见 `SAMPLE_BUFFER_CAPACITY` 文档），这时只应该移除
    /// **这一批真的发出去并确认收到**的那部分，不能像 `drain()` 一样把还没尝试发送的那部分
    /// 也一起清空——那会丢数据，且丢得毫无痕迹（`dropped_on_overflow` 不会因此增长，
    /// 因为那个计数只在 `push()` 满了才涨，这里丢的话跟"发出去了"完全同形）。
    pub fn remove_front(&mut self, count: usize) {
        let n = count.min(self.items.len());
        self.items.drain(..n);
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn dropped_on_overflow(&self) -> u64 {
        self.dropped_on_overflow
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(busy: u64, total: u64) -> CounterSnapshot {
        CounterSnapshot { busy, total }
    }

    fn agg() -> WindowAggregator {
        // 参数与 32 号 §2.1 初值一致，但**是测试自己传进去的**，不是模块内置默认值。
        WindowAggregator::new(Duration::from_secs(2), Duration::from_secs(10), 4)
    }

    #[test]
    fn window_aggregates_five_points_值等于窗口内忙碌比例() {
        let mut a = agg();
        let t0 = Instant::now();
        // 窗口起点：busy=1000 total=10000
        assert!(a.observe(t0, Ok(snap(1000, 10_000))).is_none());
        for i in 1..=4 {
            let t = t0 + Duration::from_secs(2 * i);
            assert!(a.observe(t, Ok(snap(1000 + 100 * i, 10_000 + 1000 * i))).is_none());
        }
        // 第 5 个点让窗口满（10s）
        let sample = a
            .observe(t0 + Duration::from_secs(10), Ok(snap(1500, 15_000)))
            .expect("窗口满应产出一条样本");
        assert_eq!(sample.status, SampleStatus::Ok(0.1)); // (1500-1000)/(15000-10000) = 500/5000
        assert_eq!(sample.window_ms, 10_000);
        assert_eq!(sample.aggregation, "delta-ratio");
        assert_eq!(sample.sample_seq, 1);
    }

    #[test]
    fn counterproof_窗口内任一读失败_整窗作废不凑值() {
        let mut a = agg();
        let t0 = Instant::now();
        a.observe(t0, Ok(snap(1000, 10_000)));
        a.observe(t0 + Duration::from_secs(2), Ok(snap(1100, 11_000)));
        a.observe(t0 + Duration::from_secs(4), Err("READ_TIMEOUT".to_string()));
        a.observe(t0 + Duration::from_secs(6), Ok(snap(1300, 13_000)));
        let sample = a
            .observe(t0 + Duration::from_secs(10), Ok(snap(1500, 15_000)))
            .expect("窗口满应产出一条样本");
        assert_eq!(sample.status, SampleStatus::Failed("READ_TIMEOUT".to_string()));
        // 关键：失败样本**没有值**——不能退化成 Ok(0.0) 或 Ok(0.5)。
        assert_eq!(sample.value(), None);
    }

    #[test]
    fn counterproof_计数回退报失败不编值() {
        let mut a = agg();
        let t0 = Instant::now();
        a.observe(t0, Ok(snap(5000, 50_000)));
        let sample = a
            .observe(t0 + Duration::from_secs(10), Ok(snap(100, 1000))) // 计数倒退
            .expect("窗口满应产出一条样本");
        assert_eq!(sample.status, SampleStatus::Failed("COUNTER_WENT_BACKWARDS".to_string()));
        assert_eq!(sample.value(), None);
    }

    #[test]
    fn counterproof_总计数不推进报失败() {
        let mut a = agg();
        let t0 = Instant::now();
        a.observe(t0, Ok(snap(1000, 10_000)));
        let sample = a.observe(t0 + Duration::from_secs(10), Ok(snap(1000, 10_000))).unwrap();
        assert_eq!(sample.status, SampleStatus::Failed("COUNTER_NOT_ADVANCING".to_string()));
    }

    #[test]
    fn busy_超过_total_是口径错误_不是高负载() {
        let mut a = agg();
        let t0 = Instant::now();
        a.observe(t0, Ok(snap(0, 10_000)));
        let sample = a.observe(t0 + Duration::from_secs(10), Ok(snap(20_000, 15_000))).unwrap();
        assert_eq!(sample.status, SampleStatus::Failed("BUSY_EXCEEDS_TOTAL".to_string()));
    }

    #[test]
    fn retention_drops_old_windows_当前值不受影响() {
        let mut a = agg();
        let t0 = Instant::now();
        a.observe(t0, Ok(snap(0, 0)));
        for i in 1..=6 {
            a.observe(t0 + Duration::from_secs(10 * i), Ok(snap(i * 100, i * 1000))).unwrap();
        }
        let drained = a.drain_pending(t0 + Duration::from_secs(60));
        assert_eq!(drained.len(), 4, "保留 4 窗 ⇒ 最多 4 条");
        assert_eq!(drained.first().unwrap().sample_seq, 3, "丢掉的是最老的");
        assert_eq!(drained.last().unwrap().sample_seq, 6);
    }

    #[test]
    fn age_ms_按取件时刻算_不依赖墙钟() {
        let mut a = agg();
        let t0 = Instant::now();
        a.observe(t0, Ok(snap(0, 0)));
        a.observe(t0 + Duration::from_secs(10), Ok(snap(100, 1000))).unwrap();
        let drained = a.drain_pending(t0 + Duration::from_secs(13));
        assert_eq!(drained[0].age_ms, 3_000);
        // 再取一次应为空：drain 取走即不再给出（重传靠上层按 sampleSeq 幂等，不靠这里留副本）。
        assert!(a.drain_pending(t0 + Duration::from_secs(20)).is_empty());
    }

    #[test]
    fn counterproof_参数来自计划不写死默认() {
        // 换一份计划（5s 采样 / 20s 窗口）——产出节奏必须跟着变，否则说明写死了。
        let mut a = WindowAggregator::new(Duration::from_secs(5), Duration::from_secs(20), 4);
        let t0 = Instant::now();
        a.observe(t0, Ok(snap(0, 0)));
        assert!(
            a.observe(t0 + Duration::from_secs(10), Ok(snap(100, 1000))).is_none(),
            "20s 窗口在 10s 时不该产出"
        );
        let sample = a.observe(t0 + Duration::from_secs(20), Ok(snap(200, 2000))).unwrap();
        assert_eq!(sample.window_ms, 20_000);
        assert_eq!(sample.status, SampleStatus::Ok(0.1));
    }

    #[test]
    fn plan_change_resets_window_序号继续单调() {
        let mut a = agg();
        let t0 = Instant::now();
        a.observe(t0, Ok(snap(0, 0)));
        a.observe(t0 + Duration::from_secs(10), Ok(snap(100, 1000))).unwrap();
        let _ = a.drain_pending(t0);
        a.reset_for_new_plan(Duration::from_secs(2), Duration::from_secs(10), 4);
        assert!(a.drain_pending(t0).is_empty(), "重置后旧窗口不得再上报");
        a.observe(t0 + Duration::from_secs(100), Ok(snap(0, 0)));
        let s = a.observe(t0 + Duration::from_secs(110), Ok(snap(100, 1000))).unwrap();
        assert_eq!(s.sample_seq, 2, "序号必须继续单调，不能因为换计划回到 1");
    }

    fn gauge() -> GaugeAggregator {
        GaugeAggregator::new(Duration::from_secs(2), Duration::from_secs(10), 4)
    }

    #[test]
    fn gauge_取窗口内的最小值() {
        let mut a = gauge();
        let t0 = Instant::now();
        a.observe(t0, Ok(0.9));
        a.observe(t0 + Duration::from_secs(2), Ok(0.5));
        a.observe(t0 + Duration::from_secs(4), Ok(0.7));
        let s = a.observe(t0 + Duration::from_secs(10), Ok(0.8)).unwrap();
        assert_eq!(s.status, SampleStatus::Ok(0.5), "min 聚合取窗口内最小值");
        assert_eq!(s.aggregation, "min");
        assert_eq!(s.window_ms, 10_000);
    }

    #[test]
    fn counterproof_gauge_窗口内失败整窗作废() {
        // 对 min 聚合这条尤其重要：缺掉的那个点可能正是压力高峰，用剩下的点取 min 会低估压力。
        let mut a = gauge();
        let t0 = Instant::now();
        a.observe(t0, Ok(0.9));
        a.observe(t0 + Duration::from_secs(2), Err("READ_TIMEOUT".to_string()));
        let s = a.observe(t0 + Duration::from_secs(10), Ok(0.8)).unwrap();
        assert_eq!(s.status, SampleStatus::Failed("READ_TIMEOUT".to_string()));
        assert_eq!(s.value(), None);
    }

    #[test]
    fn counterproof_开窗前的失败不得归给下一个窗口() {
        // T2 复核 F2：observe(t0, Err) → observe(t2, Ok) → observe(t12, Ok) 时，第一个窗口里
        // 每一次读都成功 ⇒ 必须报 Ok。若开窗分支不清 window_error，会报 Failed(READ_TIMEOUT)
        // ——**说了但说错了**，用户会去查一个不存在的超时。
        let mut a = agg();
        let t0 = Instant::now();
        assert!(a.observe(t0, Err("READ_TIMEOUT".to_string())).is_none());
        a.observe(t0 + Duration::from_secs(2), Ok(snap(0, 0)));
        let s = a.observe(t0 + Duration::from_secs(12), Ok(snap(100, 1000))).unwrap();
        assert_eq!(s.status, SampleStatus::Ok(0.1), "窗口内每次都成功 ⇒ 必须报 Ok");
    }

    #[test]
    fn counterproof_gauge_开窗前的失败不得归给下一个窗口() {
        let mut a = gauge();
        let t0 = Instant::now();
        a.observe(t0, Err("READ_TIMEOUT".to_string()));
        a.observe(t0 + Duration::from_secs(2), Ok(0.5));
        let s = a.observe(t0 + Duration::from_secs(12), Ok(0.6)).unwrap();
        assert_eq!(s.status, SampleStatus::Ok(0.5));
    }

    #[test]
    fn counterproof_换计划丢掉的样本数必须可观测() {
        // F5：否则「计划变更造成的缺口」与「采集正常」在 manager 侧长得一样。
        let mut a = agg();
        let t0 = Instant::now();
        a.observe(t0, Ok(snap(0, 0)));
        for i in 1..=2 {
            a.observe(t0 + Duration::from_secs(10 * i), Ok(snap(i * 100, i * 1000))).unwrap();
        }
        assert_eq!(a.dropped_on_plan_change(), 0);
        a.reset_for_new_plan(Duration::from_secs(2), Duration::from_secs(10), 4);
        assert_eq!(a.dropped_on_plan_change(), 2, "丢掉的待上报样本必须可观测");
        a.observe(t0 + Duration::from_secs(100), Ok(snap(0, 0)));
        a.observe(t0 + Duration::from_secs(110), Ok(snap(100, 1000))).unwrap();
        a.reset_for_new_plan(Duration::from_secs(2), Duration::from_secs(10), 4);
        assert_eq!(a.dropped_on_plan_change(), 3, "计数累加，不因再次换计划清零");
    }

    #[test]
    fn counterproof_gauge_换计划重置窗口并记录丢弃数() {
        let mut a = gauge();
        let t0 = Instant::now();
        a.observe(t0, Ok(0.5));
        a.observe(t0 + Duration::from_secs(10), Ok(0.4)).unwrap();
        assert_eq!(a.dropped_on_plan_change(), 0);
        a.reset_for_new_plan(Duration::from_secs(2), Duration::from_secs(10), 4);
        assert_eq!(a.dropped_on_plan_change(), 1);
        assert!(a.drain_pending(t0).is_empty(), "重置后旧窗口不得再上报");
    }

    #[test]
    fn counterproof_视角未验证时不报值() {
        // F1（team-lead 2026-09-09 裁决）：默认必须是「未验证」，不是 execution-host。
        // 默认 execution-host 而实际读到容器视角 ⇒ 满载机器恒显最闲，比没有这个功能更糟。
        assert_eq!(verified_scope(Some("execution-host")).unwrap(), "execution-host");
        assert_eq!(verified_scope(Some("  execution-container ")).unwrap(), "execution-container");
        for unverified in [None, Some(""), Some("   ")] {
            assert_eq!(verified_scope(unverified).unwrap_err(), SCOPE_NOT_VERIFIED);
        }
    }

    #[test]
    fn counterproof_collector_epoch_每次生成都不同() {
        // 唯一要求：同一 instanceId 下两个实例不能同值（32 号 §177）。
        // 若实现换成"进程内递增计数"，进程重启后会与上一实例撞车 —— 这条会红。
        let a = new_collector_epoch();
        let b = new_collector_epoch();
        assert_ne!(a, b, "两次生成必须不同");
        assert_eq!(a.len(), 32, "32 位十六进制");
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        // wire 侧的约束：有界字符串 min(1) max(64)
        assert!(a.len() <= 64 && !a.is_empty());
    }

    fn sample_with_seq(seq: u64) -> Sample {
        Sample {
            instance_id: "host-cpu".into(),
            definition_id: "cpu.busy_ratio".into(),
            definition_revision: 1,
            collector_epoch: "test-epoch".into(),
            sample_seq: seq,
            age_ms: 0,
            window_ms: 10_000,
            aggregation: "delta-ratio".into(),
            scope: "execution-host".into(),
            status: SampleStatus::Ok(0.5),
        }
    }

    #[test]
    fn buffer_丢最老的且溢出可观测() {
        let mut b = SampleBuffer::new(3);
        let t0 = Instant::now();
        for i in 1..=3 {
            b.push(sample_with_seq(i), t0);
        }
        assert_eq!(b.dropped_on_overflow(), 0, "没满不丢");
        b.push(sample_with_seq(4), t0);
        assert_eq!(b.len(), 3, "容量恒定");
        assert_eq!(b.dropped_on_overflow(), 1, "溢出必须可观测");
        let items = b.drain(t0);
        assert_eq!(items.first().unwrap().sample_seq, 2, "丢的是【最老的】");
        assert_eq!(items.last().unwrap().sample_seq, 4);
        assert_eq!(b.dropped_on_overflow(), 1, "drain 不清零计数");
    }

    #[test]
    fn counterproof_snapshot不移除_后续drain仍能取到相同内容() {
        // T5 上报流程要靠这条不变量：snapshot() 建 POST body 时不能先把数据移走
        // （网络失败/超时时会把这批样本永久丢失）。
        let mut b = SampleBuffer::new(4);
        let t0 = Instant::now();
        b.push(sample_with_seq(1), t0);
        b.push(sample_with_seq(2), t0);
        // 两次 snapshot 与随后的 drain 都传同一个 `now`——这条测试验证的是"内容不因
        // snapshot 而改变"这个结构性质，不是"age_ms 会不会随时间推移变化"（那是下面
        // `age_ms_反映真实驻留时长` 那条测试的职责，两条测试的自变量不该混在一起）。
        let now = t0 + Duration::from_secs(5);
        let snap1 = b.snapshot(now);
        assert_eq!(snap1.len(), 2, "snapshot 应该看到已有的全部内容");
        let snap2 = b.snapshot(now);
        assert_eq!(snap1, snap2, "连续两次 snapshot（中间没有 push/drain）必须看到相同内容——snapshot 不改变状态");
        let drained = b.drain(now);
        assert_eq!(drained, snap1, "snapshot 之后紧跟 drain，内容必须与 snapshot 时一致（没有第三方并发写入）");
        assert!(b.is_empty(), "drain 之后才真的清空");
    }

    #[test]
    fn remove_front_只移除最前面几条_剩下的还在() {
        // 分批上报的核心不变量：一批只发了缓冲里的一部分时，remove_front 不能把没发的
        // 那部分也带走——那会造成一种没有任何计数记录的数据丢失（dropped_on_overflow
        // 只在 push() 溢出时涨，这里丢的话跟"确实发出去了"完全同形）。
        let mut b = SampleBuffer::new(8);
        let t0 = Instant::now();
        for i in 1..=5u64 {
            b.push(sample_with_seq(i), t0);
        }
        b.remove_front(2);
        let remaining = b.snapshot(t0);
        assert_eq!(remaining.len(), 3, "移除 2 条后应剩 3 条");
        assert_eq!(remaining[0].sample_seq, 3, "剩下的应该是原来第 3~5 条，不是随便哪 3 条");
        assert_eq!(remaining[2].sample_seq, 5);
    }

    #[test]
    fn counterproof_remove_front_count超过长度时按长度截断不panic() {
        let mut b = SampleBuffer::new(8);
        b.push(sample_with_seq(1), Instant::now());
        b.remove_front(99); // 不应该 panic
        assert!(b.is_empty());
    }

    #[test]
    fn age_ms_反映真实驻留时长_不是构造时那个恒为0的占位值() {
        // T5 复核 J 的核心反证：样本产出时 age_ms 恒为 0（占位），真实值要在 snapshot()/
        // drain() 转 wire 前，按它在缓冲里实际躺了多久重新算出。
        let mut b = SampleBuffer::new(4);
        let produced_at = Instant::now();
        b.push(sample_with_seq(1), produced_at);
        // 正常路径：躺了 3s（跟 32 号 §4.2 的正常上报节奏同量级）。
        let normal = b.snapshot(produced_at + Duration::from_secs(3));
        assert_eq!(normal[0].age_ms, 3_000, "躺了 3s 就应该报 3000ms，不是构造时的占位值 0");

        // 唯一有价值的场景：退避/manager 不可达导致样本在本地积压几分钟才发出去。
        let after_backoff = b.snapshot(produced_at + Duration::from_secs(180));
        assert_eq!(after_backoff[0].age_ms, 180_000, "积压 3 分钟才发出去，age_ms 必须如实反映这 3 分钟，不能看起来像刚采到的");

        // drain() 用同一段计算，口径必须与 snapshot() 一致。
        let drained = b.drain(produced_at + Duration::from_secs(3));
        assert_eq!(drained[0].age_ms, 3_000);
    }

    #[test]
    fn prune_too_old_丢弃超过阈值的样本并计数_t5复核j2方案a() {
        // 还原 team-lead 描述的死循环场景：manager 长时间不可达，样本在缓冲里越躺越久。
        let mut b = SampleBuffer::new(4);
        let produced_at = Instant::now();
        b.push(sample_with_seq(1), produced_at);
        assert_eq!(b.dropped_too_old(), 0);

        // 还没到 1 小时：不该被丢。
        let pruned = b.prune_too_old(produced_at + Duration::from_secs(3_599), Duration::from_secs(3_600));
        assert_eq!(pruned, 0, "还没超过阈值，不该被丢");
        assert_eq!(b.len(), 1);

        // 超过 1 小时：必须被丢，且计数必须可观测（不能静默消失——跟 dropped_on_overflow 同一条纪律）。
        let pruned = b.prune_too_old(produced_at + Duration::from_secs(3_601), Duration::from_secs(3_600));
        assert_eq!(pruned, 1, "超过阈值 1 秒，必须被丢");
        assert!(b.is_empty(), "缓冲必须真的清空这条样本——不是标记一下，是真的移除");
        assert_eq!(b.dropped_too_old(), 1, "丢弃必须计数，不能静默消失");
    }

    #[test]
    fn counterproof_prune_too_old_只丢过旧的_新样本原样保留() {
        // 反证：混合批次里，prune_too_old 只精确丢掉过旧的那些，不误伤仍然新鲜的样本。
        let mut b = SampleBuffer::new(4);
        let t0 = Instant::now();
        b.push(sample_with_seq(1), t0); // 会变成过旧的那条
        b.push(sample_with_seq(2), t0 + Duration::from_secs(3_601)); // 相对 t0 晚 3601s 产出，届时仍新鲜

        let now = t0 + Duration::from_secs(3_601);
        let pruned = b.prune_too_old(now, Duration::from_secs(3_600));
        assert_eq!(pruned, 1, "只有第一条超过阈值");
        assert_eq!(b.len(), 1, "第二条必须原样保留");
        let remaining = b.snapshot(now);
        assert_eq!(remaining[0].sample_seq, 2, "留下的必须是第二条，不是随便哪一条");
        assert_eq!(remaining[0].age_ms, 0, "第二条刚产出，age_ms 应该接近 0");
    }

    #[test]
    fn prune_too_old_必须在snapshot之前调用_否则当次这批仍会带着毒样本发出去_t5复核j2() {
        // 端到端还原 team-lead 描述的死循环：一批样本首次发送时完全合法（age=10s），
        // manager 不可达导致它们在缓冲里越躺越久，直到超过 1 小时——这条测试证明
        // prune_too_old 在这之后调用，能把这批"已经变毒"的样本从下一次要发送的快照里
        // 排除掉，不会让 manager 因为一条过旧样本把整批拒掉。
        let mut b = SampleBuffer::new(4);
        let t0 = Instant::now();
        b.push(sample_with_seq(1), t0);

        // 第一次尝试上报：age=10s，完全合法，snapshot 应该看到它。
        let first_attempt = t0 + Duration::from_secs(10);
        assert_eq!(b.snapshot(first_attempt)[0].age_ms, 10_000);

        // manager 不可达超过 1 小时，样本仍在缓冲里（Err 分支不调用 remove_front）。
        let now = t0 + Duration::from_secs(3_700);
        let pruned = b.prune_too_old(now, Duration::from_secs(3_600));
        assert_eq!(pruned, 1, "这条样本此刻已经超过 1 小时，必须被本地丢弃");
        assert!(b.snapshot(now).is_empty(), "prune 之后，下一次快照里不应该再看到这条毒样本");
    }

    #[test]
    // 🔴 这条断言的操作数都是编译期常量——clippy 的 assertions_on_constants 认为这种断言
    // "会被优化器直接删掉"，通常意味着写错了（该用 const _: () = assert!(...) 才对）。
    // 这次是**刻意的**：真正的强制检查就是 mod.rs 里那条 `const _: () = assert!(...)`，
    // 它已经在编译期生效；这条测试纯粹是「文档」——让读代码的人能在测试列表里看到这条
    // 不变量被显式提到过，不用去翻常量定义才知道有这回事，所以显式放行这个 lint。
    #[allow(clippy::assertions_on_constants)]
    fn compile_time_assertion_批次上限不能超过缓冲容量() {
        // 这条测试本身是「文档」而不是「验证」——真正的检查是 mod.rs 里那条
        // `const _: () = assert!(...)`，它在编译期就会失败。这里只是确保读代码的人
        // 能在测试列表里看到这条不变量被显式提到过，不用去翻常量定义才知道有这回事。
        assert!(SAMPLE_BUFFER_CAPACITY >= TELEMETRY_MAX_SAMPLES_PER_BATCH);
    }

    #[test]
    fn counterproof_缓冲溢出必须计数_不静默丢() {
        // F5 同形态：静默丢弃会让"计划变更造成的缺口"与"采集正常"在 manager 侧同形。
        let mut b = SampleBuffer::new(2);
        let t0 = Instant::now();
        for i in 1..=10 {
            b.push(sample_with_seq(i), t0);
        }
        assert_eq!(b.dropped_on_overflow(), 8, "10 个进 2 容量 ⇒ 丢 8 个，且必须数得出来");
    }

    #[test]
    fn bind_一次填全身份字段() {
        let mut s = Sample {
            instance_id: String::new(),
            definition_id: String::new(),
            definition_revision: 0,
            collector_epoch: "test-epoch".into(),
            sample_seq: 7,
            age_ms: 0,
            window_ms: 10_000,
            aggregation: "delta-ratio".to_string(),
            scope: String::new(),
            status: SampleStatus::Ok(0.5),
        };
        s.bind(&SampleIdentity {
            instance_id: "host-cpu".to_string(),
            definition_id: "cpu.busy_ratio".to_string(),
            definition_revision: 3,
            scope: "execution-host".to_string(),
        });
        assert_eq!(s.instance_id, "host-cpu");
        assert_eq!(s.definition_id, "cpu.busy_ratio");
        assert_eq!(s.definition_revision, 3);
        assert_eq!(s.scope, "execution-host");
        assert_eq!(s.sample_seq, 7, "bind 不该动序号");
        assert_eq!(s.collector_epoch, "test-epoch", "bind 不该动 collector_epoch——那是聚合器自己的内部状态，不是外部身份字段");
    }

    #[test]
    fn counterproof_同一代聚合器产出的样本共享同一个collector_epoch() {
        // collector_epoch 标识的是「采集器实例」，不是「单条样本」——同一次 new() 到下一次
        // reset_for_new_plan() 之间产出的所有样本，必须共享同一个值。
        let mut a = agg();
        let t0 = Instant::now();
        let epoch_at_construction = a.collector_epoch().to_string();
        a.observe(t0, Ok(snap(0, 0)));
        let s1 = a.observe(t0 + Duration::from_secs(10), Ok(snap(100, 1000))).unwrap();
        let s2 = a.observe(t0 + Duration::from_secs(20), Ok(snap(200, 2000))).unwrap();
        assert_eq!(s1.collector_epoch, epoch_at_construction);
        assert_eq!(s2.collector_epoch, epoch_at_construction, "同一代聚合器产出的样本必须共享同一个 collector_epoch");
    }

    #[test]
    fn counterproof_换计划必须换新collector_epoch() {
        // 唯一要求（32 号 §177）：同一 instanceId 下两个不同的采集器实例不能同值。
        // 换计划是实例重建的一种——若实现漏掉这一步，新旧两代实例会共用同一个 epoch，
        // manager 侧会把新实例第一条 seq=1 的样本误判成旧实例 seq=1 的重发（T3·补）。
        let mut a = agg();
        let epoch_before = a.collector_epoch().to_string();
        a.reset_for_new_plan(Duration::from_secs(2), Duration::from_secs(10), 4);
        let epoch_after = a.collector_epoch().to_string();
        assert_ne!(epoch_before, epoch_after, "换计划必须生成新的 collector_epoch");

        // gauge 侧同一条不变量，同一测试一并覆盖（同形态，不必拆成两个测试文件位置）。
        let mut g = gauge();
        let g_before = g.collector_epoch().to_string();
        g.reset_for_new_plan(Duration::from_secs(2), Duration::from_secs(10), 4);
        let g_after = g.collector_epoch().to_string();
        assert_ne!(g_before, g_after, "gauge 换计划同样必须生成新的 collector_epoch");
    }

    #[test]
    fn gauge_参数同样来自计划() {
        let mut a = GaugeAggregator::new(Duration::from_secs(5), Duration::from_secs(20), 4);
        let t0 = Instant::now();
        a.observe(t0, Ok(0.3));
        assert!(a.observe(t0 + Duration::from_secs(10), Ok(0.2)).is_none(), "20s 窗口在 10s 时不该产出");
        let s = a.observe(t0 + Duration::from_secs(20), Ok(0.25)).unwrap();
        assert_eq!(s.window_ms, 20_000);
        assert_eq!(s.status, SampleStatus::Ok(0.2));
    }
}
