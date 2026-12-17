//! forge CLI ↔ IDE 的独立协议（docs/as-plugin/05-CLI与IDE协议.md）。
//!
//! **为什么手写而不是复用 forge-proto 的 typify 生成链**：ide-protocol 是 CLI 与 AS 插件之间
//! 的**输出侧**协议，权威真相源是 `ide-protocol/src/*.ts`（zod）。forge-proto 的 build.rs 只扫描
//! manager 控制面 schema（ADR-05 明确「不扫描 ide-protocol」），把 ide-protocol 挂进 typify 会
//! 把 CLI↔IDE 协议污染进 manager↔runner 控制面生成链——这正是 ADR 用独立 `ide-protocol/` 目录
//! 要隔离的那件事。
//!
//! 所以这里**手写 serde 结构体**，与 TS 侧的字段名（camelCase）、枚举字面量、可空性逐一对齐，
//! 并靠两类测试钉住漂移：
//! 1. `events.rs` 的 fixture 往返测试——把 `ide-protocol/fixtures/valid/*.json` 反序列化进本模块
//!    类型再重新序列化，必须与原始 JSON **逐值相等**（serde 默认忽略未知字段，字段名一旦漂移，
//!    重新序列化就会缺字段/变 null，往返不等，当场红）；
//! 2. 每个事件的「期望 JSON」快照测试——15 类事件各有一份手写的期望 JSON，序列化结果必须相等。
//!
//! # 🔴 要给 IDE 事件加字段之前，先读这段（2026-09-01）
//!
//! **判据是「插件里打包的那份 `ide-protocol/schema/ideEvent.json`」，不是本模块的 Rust 类型。**
//!
//! 本模块是手写 serde、**没有** `deny_unknown_fields`（见上文），所以只看 Rust 侧会得出
//! 「加字段安全」——**这个结论是错的**。真正的硬约束在消费方：
//!
//! ```text
//! ForgeCliSchemaValidator.kt  RESOURCE_PATH = "ide-protocol/schema/ideEvent.json"
//!                             ← schema 作为资源【打包进插件】，用的是插件构建时那一份
//!                             ← 「schema 资源缺失/加载失败一律返回失败，不允许降级」= fail-closed
//! ideEvent.json               17 处 "additionalProperties": false
//! ForgeCliEventParser.kt      先 schema 校验，Invalid → ParseResult.Failed（终止解析），
//!                             之后才轮到 Gson（Gson 本身是忽略未知字段的）
//! ```
//!
//! ⇒ **旧插件拿它自己打包的旧 schema 去校验新 CLI 的输出**：多一个字段 → `additionalProperties:
//! false` → Invalid → 协议破坏。**加字段会炸所有未升级的插件。**
//!
//! ⚠️ 不要把这条跟 manager 控制面的 typify + `deny_unknown_fields` 混为一谈（`forge-proto/
//! src/semantics.rs:285-292` 讲的是 `Runner`/`ListApiRunnersResponse`，另一套东西）。
//! **两套协议的兼容性机制完全不同，而它们的失败现象都是「对端拒收」，很容易张冠李戴。**
//!
//! **要加诊断信息又不想动协议**：在外层包一个信封（`{"localSeq":…, "event":{…原样…}}`），
//! 信封字段根本不进 `ideEvent.json` 的校验范围。
//!
//! 注意方向：CLI 只会**序列化**这些类型（往外发事件），不会反序列化插件回传的内容——反序列化
//! 仅用于上述契约测试，是漂移检测手段，不是运行时功能。

pub mod capability;
pub mod emit;
pub mod events;
pub mod file_sink;
pub mod hints;
pub(crate) mod progress;

pub use capability::{
    CapabilityHandshake, IDE_PROTOCOL_VERSION, all_features, required_run_features,
};
pub use events::{ArtifactMode, IdeEvent, JobStatus, LogSource, LogStream, RunnerPhase, SyncMode};
