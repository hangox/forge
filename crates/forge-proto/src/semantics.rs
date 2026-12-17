//! 语义校验：JSON Schema 表达不了的条件约束（docs/testing/01-协议契约测试.md §4.2）。
//!
//! 结构由 typify 从 JSON Schema 生成、结构性正确由 serde 反序列化保证；但像
//! 「status=waiting 时 runner 必须为 null」这类跨字段条件，JSON Schema（进而生成的 Rust 结构体）
//! 表达不了——TS 侧用 zod `superRefine`/`.refine()` 编码，这里必须显式复刻同一条语义，否则
//! Rust 侧的校验强度弱于 TS 侧，两端「同一份协议只有一种解释」就不成立（testing/01 §4.2 末段）。
//!
//! ## 覆盖范围怎么定，而不是只看 api.ts 里字面写了 superRefine 的地方
//!
//! 上一版只对齐了"api.ts 里直接写了 `.superRefine()` 的 schema"，review 指出这个覆盖标准
//! 本身不够——**TS 侧的 schema 复用（`a = b`、`b.extend()`、共享同一个字段定义）在 Rust 侧
//! 会变成结构复制，但复用点承载的语义校验不会跟着复制过去**，因为 typify 对每个
//! `schema/*.json` 独立生成类型，两个"结构相同"的 schema 在 Rust 里是完全不相干的两个 struct。
//! 这里按两类系统性排查过一遍：
//!
//! 1. **schema 级复用**（`snapshotEvent = buildSnapshot`、`changesetUpsert = manifestEntry.extend()`、
//!    `dockerArgs` 同时被 `jobConfig` 与 `jobSpec` 引用）——每个复用点都要确认消费方有没有对应 impl。
//! 2. **数值范围约束**（`percentage`/`ratio`/`posixMode`/`httpStatus`）——这类约束不靠 `.refine()`
//!    而是 zod 原生 `.min()/.max()`，TS 侧全部自动生效，但 typify **完全不为数字类型生成运行时
//!    校验**（只有字符串 `pattern` 才有），所以任何用了这几个类型的字段都需要补校验。
//!    集中定义在 `crate::numeric`，这里只负责"哪个字段该调哪个函数"。
//!
//! docker run 参数白名单的校验逻辑集中在 `crate::docker_args`（同样是"两个消费口共用一份校验"
//! 的模式：`CreateBuildRequest.config.dockerArgs` 与 `JobSpec.dockerArgs` 都要过）。
//!
//! ## 规则：容器级联（数组/Option 等间接包含带约束类型时，必须级联校验元素）
//!
//! `manager/scripts/check-semantics-coverage.ts` 的数值约束检测线上线后，第一次运行就照出
//! `ListApiRunnersResponse`（`items: runner[]`）、`ManifestResponse`（`entries: manifestEntry[]`）
//! 两个缺口——这不是巧合，是同一类系统性问题的第三种表现形式：
//!
//! > **zod 的 `z.array(schema)` 会自动校验每个元素（含该元素类型自己的 `.refine()`/数值约束），
//! > Rust 侧如果只结构性反序列化容器本身、不逐个校验元素，两端对同一份报文就会给出不同结论。**
//!
//! 规则：**一个类型的字段若通过任何容器（数组、`Option`、Map 等）间接包含带语义约束的类型，
//! 该类型的 `impl ValidateSemantics` 必须级联调用元素的校验**，不能只结构性反序列化就算完事。
//!
//! 落地方式：给 `Vec<T> where T: ValidateSemantics` 提供一个 blanket impl（见下方），容器类型的
//! impl 只需要 `self.items.validate_semantics()` 一行，不必每个容器各写一遍遍历循环——这跟数值
//! 约束选 `crate::numeric` 集中定义是同一个思路：**能复用的是校验逻辑本身**，不是校验的调用点。
//! 需要 `Option<T>`/`HashMap<String, T>` 级联时，照同一个模式加 blanket impl，本文件目前没有
//! 用到就不提前加空转的泛型实现。
//!
//! 数组元素的类型名陷阱：`$refStrategy:'none'` 下每个 `schema/*.json` 独立内联生成，
//! `ListApiRunnersResponse.items` 的元素类型不是 `Runner`，是 typify 现造的
//! `ListApiRunnersResponseItemsItem`——跟 `SnapshotEvent`/`BuildSnapshot` 那对是同一个陷阱。
//! 处理方式也一致：**不重新抄一遍 `validate_percentage`/`validate_posix_mode` 调用（那是新的
//! 漂移面），而是 serde 往返转换成 `Runner`/`ManifestEntry` 再复用它们已经测过的实现**。
//!
//! `$refStrategy:'none'` 是不是这四类陷阱的根源、要不要换掉——已经用真实代码验证过两条
//! 替代方案（$ref + definitions map、shared TypeSpace），结论是都不可行，已回退。完整论证见
//! `manager/scripts/generate-schema.ts` 顶部的决策记录，不要在没读那段记录之前重新尝试。

use crate::docker_args::validate_docker_args;
use crate::generated::auth_verify_response::{AuthVerifyResponse, AuthVerifyResponseKind};
use crate::generated::build_snapshot::{BuildSnapshot, BuildSnapshotStatus};
use crate::generated::changeset_meta::{ChangesetMeta, ChangesetMetaUpsertsItem};
use crate::generated::create_build_request::CreateBuildRequest;
use crate::generated::create_native_build_request::{
    CreateNativeBuildRequest, CreateNativeBuildRequestTarget,
};
use crate::generated::create_build_response::{CreateBuildResponse, CreateBuildResponseStatus};
use crate::generated::dashboard_response::DashboardResponse;
use crate::generated::data_capability_payload::{
    DataCapabilityPayload, DataCapabilityPayloadOperationsItem, DataCapabilityPayloadScope,
};
use crate::generated::debug_runner_response::DebugRunnerResponse;
use crate::generated::error_fixture::ErrorFixture;
use crate::generated::heartbeat_request::HeartbeatRequest;
use crate::generated::job_spec::JobSpec;
use crate::generated::list_api_runners_response::{
    ListApiRunnersResponse, ListApiRunnersResponseItemsItem,
};
use crate::generated::manifest_entry::ManifestEntry;
use crate::generated::manifest_response::{ManifestResponse, ManifestResponseEntriesItem};
use crate::generated::post_job_result_request::{PostJobResultRequest, PostJobResultRequestStatus};
use crate::generated::post_job_result_response::PostJobResultResponse;
use crate::generated::post_job_status_request::{PostJobStatusRequest, PostJobStatusRequestStatus};
use crate::generated::queue_event::QueueEvent;
use crate::generated::runner::Runner;
use crate::generated::runner_healthz::RunnerHealthz;
use crate::generated::snapshot_event::SnapshotEvent;
use crate::numeric::{
    validate_http_status, validate_percentage, validate_posix_mode, validate_ratio,
};

/// 承载 JSON Schema 表达不了的条件校验。`Err` 携带人类可读的失败原因。
pub trait ValidateSemantics {
    fn validate_semantics(&self) -> Result<(), String>;
}

/// 容器级联的 blanket impl（见文件头"规则：容器级联"一节）——任何 `Vec<T>` 只要 `T` 自己实现了
/// `ValidateSemantics`，`Vec<T>` 就自动获得逐元素校验，容器类型的 impl 直接调用
/// `self.items.validate_semantics()` 即可，不需要每个容器各写一遍 `for (i, item) in ...` 循环。
impl<T: ValidateSemantics> ValidateSemantics for Vec<T> {
    fn validate_semantics(&self) -> Result<(), String> {
        for (i, item) in self.iter().enumerate() {
            item.validate_semantics()
                .map_err(|e| format!("[{i}].{e}"))?;
        }
        Ok(())
    }
}

impl ValidateSemantics for CreateBuildResponse {
    fn validate_semantics(&self) -> Result<(), String> {
        match self.status {
            CreateBuildResponseStatus::Waiting => {
                if self.runner.is_some() || self.ws_path.is_some() || self.lease_until.is_some() {
                    return Err(
                        "waiting 时 runner/wsPath/leaseUntil 必须为 null（尚未分配 runner）".into(),
                    );
                }
            }
            CreateBuildResponseStatus::Leased => {
                if self.runner.is_none() || self.ws_path.is_none() || self.lease_until.is_none() {
                    return Err("leased 时 runner/wsPath/leaseUntil 必须非空".into());
                }
            }
        }
        Ok(())
    }
}

impl ValidateSemantics for BuildSnapshot {
    fn validate_semantics(&self) -> Result<(), String> {
        validate_command_source(&self.command, self.execution_plan.as_ref().map(|plan| (&plan.before_script[..], &plan.script[..])))?;
        match self.status {
            BuildSnapshotStatus::Waiting => {
                if self.runner.is_some() {
                    return Err("waiting 时 runner 必须为 null".into());
                }
                if self.workspace_queue_position.is_none() {
                    return Err("waiting 时 workspaceQueuePosition 必须非空".into());
                }
            }
            _ => {
                if self.runner.is_none() {
                    return Err(format!("{:?} 时 runner 必须非空", self.status));
                }
            }
        }
        if matches!(self.status, BuildSnapshotStatus::Queued)
            && self.runner_queue_position.is_none()
        {
            return Err("queued 时 runnerQueuePosition 必须非空".into());
        }
        if self.workspace_queue_position.is_some() && self.runner_queue_position.is_some() {
            return Err("workspaceQueuePosition 与 runnerQueuePosition 不能同时非空".into());
        }
        Ok(())
    }
}

impl ValidateSemantics for PostJobResultRequest {
    fn validate_semantics(&self) -> Result<(), String> {
        if matches!(self.status, PostJobResultRequestStatus::Failed) && self.error.is_none() {
            return Err("failed 时 error 必填".into());
        }
        Ok(())
    }
}

impl ValidateSemantics for PostJobResultResponse {
    fn validate_semantics(&self) -> Result<(), String> {
        if self.accepted && self.stale.unwrap_or(false) {
            return Err("accepted 与 stale 不能同时为真".into());
        }
        Ok(())
    }
}

impl ValidateSemantics for PostJobStatusRequest {
    fn validate_semantics(&self) -> Result<(), String> {
        if matches!(self.status, PostJobStatusRequestStatus::Assigned) && self.phase.is_none() {
            return Err("status=assigned 时必须带 phase".into());
        }
        Ok(())
    }
}

impl ValidateSemantics for AuthVerifyResponse {
    fn validate_semantics(&self) -> Result<(), String> {
        // 【2026-08-25 加 kind=project】HTTP 数据面兜底路径（runner ProjectAuth）收口——
        // manager 的 /v1/auth/verify 现在也接受 project token，见
        // docs/testing/09-fast-follow-待办.md §⑫.2。两种 kind 各自只非空一个 id 字段。
        // 【2026-08-29 M0】Device 分支已删（docs/design/16 §M0-b：device 身份层整体下线）。
        match self.kind {
            AuthVerifyResponseKind::Page => {
                if self.project_id.is_some() {
                    return Err("kind=page 时 projectId 必须为 null".into());
                }
            }
            AuthVerifyResponseKind::Project => {
                if self.project_id.is_none() {
                    return Err("kind=project 时 projectId 必须非空".into());
                }
            }
        }
        Ok(())
    }
}

// docs/design/26 阶段 2（任务 1，2026-09-07）：manifestEntry 从扁平 object 改成
// `z.discriminatedUnion('kind', [file, symlink])`——typify 对应生成一个 enum，`mode`
// 字段只存在于 `File` 分支。`Symlink` 分支没有 mode，天然不需要过这道检查（`linkTarget`
// 只是普通字符串，没有对应的数值范围约束）。**穷举 match，不写 `_ =>` 通配臂**——
// 协议将来再加一个变体，这里编译期报错逼人决定要不要校验，不是静默放过。
impl ValidateSemantics for ManifestEntry {
    fn validate_semantics(&self) -> Result<(), String> {
        match self {
            ManifestEntry::File { mode, .. } => validate_posix_mode(*mode, "mode"),
            ManifestEntry::Symlink { .. } => Ok(()),
        }
    }
}

// changesetUpsert 同一次改动、同一个理由拆成了 discriminated union（file 分支单独摊平
// sha256，不是 `manifestEntry.extend()`——discriminated union 没有 `.extend()`，TS 侧
// entities.ts 的注释里记录了这个坑）。mode 的 posixMode 约束同样只在 `File` 分支上。
impl ValidateSemantics for ChangesetMeta {
    fn validate_semantics(&self) -> Result<(), String> {
        for (i, upsert) in self.upserts.iter().enumerate() {
            if let ChangesetMetaUpsertsItem::File { mode, .. } = upsert {
                validate_posix_mode(*mode, "mode").map_err(|e| format!("upserts[{i}].{e}"))?;
            }
        }
        Ok(())
    }
}

// 同上一个陷阱：ManifestResponse.entries 的元素类型是 typify 现造的
// ManifestResponseEntriesItem，不是 ManifestEntry，JSON 形状逐字段一致
// （manifestResponse.res 直接 `entries: z.array(manifestEntry)`），serde 往返复用
// ManifestEntry 已有的 validate_posix_mode 调用。
impl ValidateSemantics for ManifestResponseEntriesItem {
    fn validate_semantics(&self) -> Result<(), String> {
        let value = serde_json::to_value(self).map_err(|e| e.to_string())?;
        let as_entry: ManifestEntry = serde_json::from_value(value).map_err(|e| e.to_string())?;
        as_entry.validate_semantics()
    }
}

impl ValidateSemantics for ManifestResponse {
    fn validate_semantics(&self) -> Result<(), String> {
        self.entries.validate_semantics()
    }
}


/// 旧 command 与完整执行计划互斥；两端由同一份 fixture 核对生成类型之外的语义约束。
pub type ExecutionPlanSlices<'a> = (&'a [Vec<String>], &'a [Vec<String>]);

pub fn validate_command_source(command: &[String], plan: Option<ExecutionPlanSlices<'_>>) -> Result<(), String> {
    let Some((before, script)) = plan else {
        return if command.is_empty() { Err("缺少非空 command 或 executionPlan".into()) } else { Ok(()) };
    };
    if !command.is_empty() { return Err("command 与 executionPlan 必须互斥".into()); }
    if script.is_empty() || before.len() + script.len() > 32 { return Err("执行计划必须有主步骤，合计最多32步骤".into()); }
    let mut bytes = 0usize;
    for argv in before.iter().chain(script) {
        if argv.len() > 256 || argv.first().is_none_or(|program| program.trim().is_empty()) { return Err("执行计划程序名不能为空且每步最多256个argv".into()); }
        for arg in argv {
            if arg.contains('\0') { return Err("执行计划argv不得含NUL".into()); }
            bytes = bytes.saturating_add(arg.len()).saturating_add(1);
            if bytes > 65536 { return Err("执行计划argv合计不能超过65536字节".into()); }
        }
    }
    Ok(())
}

impl ValidateSemantics for CreateBuildRequest {
    fn validate_semantics(&self) -> Result<(), String> {
        validate_docker_args(&self.config.docker_args)?;
        validate_command_source(&self.command, self.config.execution_plan.as_ref().map(|plan| (&plan.before_script[..], &plan.script[..])))
    }
}

// `simulatorHostArch` 是安装目标所在 client 的架构，不是编译 Mac 的属性。该字段在 JSON Schema
// 中必须 optional（非 simulator target 不能带），因此“simulator 必填 / 非 simulator 禁止”只能在
// 两端语义层一起钉住；否则 Rust fixture runner 会把 TS 已拒绝的请求当作合法。
impl ValidateSemantics for CreateNativeBuildRequest {
    fn validate_semantics(&self) -> Result<(), String> {
        let is_simulator = matches!(self.target, CreateNativeBuildRequestTarget::IosSimulatorBuild);
        if is_simulator && self.simulator_host_arch.is_none() {
            return Err("ios.simulator-build 必须携带安装宿主 simulatorHostArch".into());
        }
        if !is_simulator && self.simulator_host_arch.is_some() {
            return Err("只有 ios.simulator-build 可以携带 simulatorHostArch".into());
        }
        Ok(())
    }
}

// dockerArgs 在 TS 侧被 jobConfig（manager 收件口）与 jobSpec（runner 消费口）共用同一个
// `dockerArgs` schema——review 指出这里原来只校验了 CreateBuildRequest 一侧，JobSpec（runner
// 真正执行 docker run 时读的那份）完全没有兜底，违反了 docs/design/04:61 "runner 侧结构性
// 安全校验不依赖 manager 是否校验对"的设计前提。两处 impl 共用同一个 validate_docker_args，
// 不是各写一份白名单判断。
impl ValidateSemantics for JobSpec {
    fn validate_semantics(&self) -> Result<(), String> {
        validate_docker_args(&self.docker_args)?;
        validate_command_source(&self.command, self.execution_plan.as_ref().map(|plan| (&plan.before_script[..], &plan.script[..])))
    }
}

impl ValidateSemantics for Runner {
    fn validate_semantics(&self) -> Result<(), String> {
        if let Some(pct) = self.disk_free_pct {
            validate_percentage(pct, "diskFreePct")?;
        }
        Ok(())
    }
}

// ListApiRunnersResponse.items 的元素类型不是 Runner，是 typify 为这个独立 schema/*.json
// 现造的 ListApiRunnersResponseItemsItem（$refStrategy:'none' 全内联的代价，见文件头"数组
// 元素的类型名陷阱"）。
//
// 【#39 加 currentJob 字段后，这里原来"序列化回 JSON 再借道 Runner 反序列化复用校验"的
// 写法失效了，已改成直接复用 validate_percentage，记录一下教训】TS 侧
// `apiRunnerItem = runner.extend({ currentJob: jobSummary.nullable() })`——`/api/runners`
// 专用的响应形状比 `runner` 实体多一个字段，两者已经不再逐字段一致。原来的写法
// `serde_json::to_value(self)` 会把 `currentJob` 也序列化出来，再 `from_value::<Runner>`
// 反序列化时 `Runner` 会吃到这个多出来的字段——"借道另一个类型的 Deserialize 复用校验
// 逻辑"这个技巧，前提是两个类型的 JSON 形状严格相等，一旦其中一个类型加了字段就会碎掉。
//
// 🔴 **2026-09-03 更正：原文写的是"typify 默认 deny_unknown_fields，会直接拒绝多出来的
// 字段，所以是显式碎、不是更危险的静默丢字段"——那句话现在不成立，而且失效方向是反的。**
// 当前生成的类型**没有** `deny_unknown_fields` ⇒ 这个技巧今天不会报错，会**静默忽略**多出
// 来的字段，正是原文说"不是那种"的那种。结论没变（直接调 `validate_percentage`、不借道别的
// 类型仍然对），但理由要换成更强的那个：**不是"会报错所以早发现"，而是"不会报错所以永远
// 发现不了"。**
//
// **为什么现在没有 deny（原因在我们自己手里，不在 typify 的版本里）**：typify 是**按每个
// schema 自己的 `additionalProperties` 逐个决定**的（`typify-impl-0.7.0/src/structs.rs:80`：
// `Some(false)` → 生成 deny，`Some(true)`/`None` → 不生成），**不是版本级的全局开关**。
// 而本仓库在 `83898a5`（#84）做过一个刻意的架构决策：`manager/scripts/lib/
// relax-additional-properties.ts` 在生成 schema 时**删掉** `additionalProperties: false`
// 这个键（不是改成 `true`——改 true 会让 typify 把 `image.source` 那类判别联合退化成
// `untagged`，改变 wire 格式）。⇒ **只要那个变换还在跑，deny 就不会回来，跟 typify 升不
// 升级无关。** 该盯的是那个脚本有没有被绕过，不是 typify 的版本号。
//
// 🔴 **这条注释被更正过三次，三次的错法都值得记住**：
//   ① 随手 grep 一份 `target/debug/build/forge-proto-*/out` 产物 → **方法错**：那里同时躺着
//      29 个目录、横跨多个年代（新批 0 处 / 旧批 132 处），`ls|head -1` 挑到哪个算哪个，
//      **两种相反的答案都长得像实测**。
//   ② 改成"看 `build.rs` 的 settings + Cargo.lock 的 typify 版本" → **方法对了、对象错了**：
//      typify 的版本不决定这件事。
//   ③ 看**喂给 typify 的 schema 里有没有 `additionalProperties: false`**、以及是谁把它删掉的
//      → 这才是原因。
// ⇒ **判据：一个解释如果指向"外部依赖的版本行为"，先问一句「这件事真的不在我们自己手里
//   吗？」** 这次答案是"在"——是我们自己的脚本在控制，而三个人都先往外部找了。改成跟 `Runner`（上面那份 impl）一样直接调
// `validate_percentage`，不再依赖两个类型形状相等这条脆弱的隐式假设；`currentJob`
// （`JobSummary` 形状）本身没有需要级联的语义校验（`common/mod.rs` 里 `JobSummary` 走的是
// `basic!` 不是 `semantic!`，全库唯一的语义校验规则就是这条 diskFreePct 范围检查）。
impl ValidateSemantics for ListApiRunnersResponseItemsItem {
    fn validate_semantics(&self) -> Result<(), String> {
        if let Some(pct) = self.disk_free_pct {
            validate_percentage(pct, "diskFreePct")?;
        }
        Ok(())
    }
}

impl ValidateSemantics for ListApiRunnersResponse {
    fn validate_semantics(&self) -> Result<(), String> {
        self.items.validate_semantics()
    }
}

impl ValidateSemantics for RunnerHealthz {
    fn validate_semantics(&self) -> Result<(), String> {
        validate_percentage(self.disk_free_pct, "diskFreePct")
    }
}

impl ValidateSemantics for HeartbeatRequest {
    fn validate_semantics(&self) -> Result<(), String> {
        validate_percentage(self.disk_free_pct, "diskFreePct")
    }
}

impl ValidateSemantics for DebugRunnerResponse {
    fn validate_semantics(&self) -> Result<(), String> {
        if let Some(pct) = self.disk_free_pct {
            validate_percentage(pct, "diskFreePct")?;
        }
        Ok(())
    }
}

impl ValidateSemantics for ErrorFixture {
    fn validate_semantics(&self) -> Result<(), String> {
        validate_http_status(self.http_status, "httpStatus")
    }
}

impl ValidateSemantics for DashboardResponse {
    fn validate_semantics(&self) -> Result<(), String> {
        validate_ratio(self.metrics.success_rate7d, "metrics.successRate7d")?;
        validate_ratio(self.metrics.queue_wait_ratio7d, "metrics.queueWaitRatio7d")?;
        validate_ratio(self.metrics.runner_switch_ratio7d, "metrics.runnerSwitchRatio7d")?;
        Ok(())
    }
}

// events.ts: `snapshotEvent = buildSnapshot`（直接别名，同一个 zod 对象，天然继承
// superRefine）。Rust 侧因为 schema/*.json 各自独立生成，SnapshotEvent 与 BuildSnapshot
// 结构相同但是名字不同的两个 struct——这是【BLOCKER】的原因：TS 侧两者共享同一份校验，
// Rust 侧原来只给 BuildSnapshot 写了 impl，SnapshotEvent 走的是纯结构反序列化（basic!），
// 能构造出 TS 拒绝、Rust 接受的报文（比如 status=waiting 但 runner 非空，经 SSE snapshot
// 通道发送）。
//
// 修法：不在这里重抄一遍 BuildSnapshot::validate_semantics 的分支逻辑（那是新的漂移面——
// 以后改一处条件容易忘另一处），而是把 SnapshotEvent 序列化再反序列化成 BuildSnapshot，
// 真正复用它的实现。两个类型的 JSON 形状逐字段一致（都源自同一个 zod 对象），这个转换
// 不会因为字段不匹配而失败；万一未来 SnapshotEvent 和 BuildSnapshot 在 TS 侧分道扬镳，
// 这里的转换会在测试里直接报错，而不是静默偏出正确性。
impl ValidateSemantics for SnapshotEvent {
    fn validate_semantics(&self) -> Result<(), String> {
        validate_command_source(&self.command, self.execution_plan.as_ref().map(|plan| (&plan.before_script[..], &plan.script[..])))?;
        let value = serde_json::to_value(self).map_err(|e| e.to_string())?;
        let as_build_snapshot: BuildSnapshot =
            serde_json::from_value(value).map_err(|e| e.to_string())?;
        as_build_snapshot.validate_semantics()
    }
}

impl ValidateSemantics for QueueEvent {
    fn validate_semantics(&self) -> Result<(), String> {
        let both_null =
            self.workspace_queue_position.is_none() && self.runner_queue_position.is_none();
        let both_set =
            self.workspace_queue_position.is_some() && self.runner_queue_position.is_some();
        if both_null || both_set {
            return Err("workspaceQueuePosition 与 runnerQueuePosition 必须恰好一个非空".into());
        }
        Ok(())
    }
}

impl ValidateSemantics for DataCapabilityPayload {
    fn validate_semantics(&self) -> Result<(), String> {
        // 复刻 TS 侧 network.ts dataCapabilityPayload 的 4 条 superRefine（13-01 §4.6）：
        // scope/jobId 关联、workspace 越界 operation、时间窗口。必须与 TS 侧逐条一致，否则
        // 两端对同一份 capability payload 给出不同结论（testing/01 §4.2）。
        match self.scope {
            DataCapabilityPayloadScope::Workspace => {
                if self.job_id.is_some() {
                    return Err("workspace capability 的 jobId 必须为 null".into());
                }
                const FORBIDDEN: &[DataCapabilityPayloadOperationsItem] = &[
                    DataCapabilityPayloadOperationsItem::JobLogs,
                    DataCapabilityPayloadOperationsItem::JobArtifact,
                    DataCapabilityPayloadOperationsItem::JobSyncFiles,
                    DataCapabilityPayloadOperationsItem::ProxyTcp,
                ];
                if self.operations.iter().any(|op| FORBIDDEN.contains(op)) {
                    return Err("workspace capability 含越界 operation".into());
                }
            }
            DataCapabilityPayloadScope::Job => {
                if self.job_id.is_none() {
                    return Err("job capability 的 jobId 必须非空".into());
                }
            }
        }
        if self.expires_at <= self.not_before {
            return Err("expiresAt 必须晚于 notBefore".into());
        }
        Ok(())
    }
}

// ⚠️ 测试模块必须放在文件【末尾】：clippy 的 `items_after_test_module` 在 `-D warnings`
// 下是 error，而 CI 的 lint job 会因此整个失败。2026-09-14 cherry-pick 时踩过一次——
// 原提交把本模块插在 `DashboardResponse` impl 之后，而内网主线在文件末尾又新增了
// SnapshotEvent/QueueEvent/DataCapabilityPayload 三个 impl ⇒ 它们落在测试模块之后。
// **两边各自的文件都是对的，合起来才错**（CLAUDE.md §66）。新增 impl 时请放在本模块之前。
#[cfg(test)]
mod dashboard_semantics_tests {
    use super::*;
    use serde_json::json;

    fn response(queue_wait_ratio: f64, runner_switch_ratio: f64, success_rate: f64) -> DashboardResponse {
        serde_json::from_value(json!({
            "metrics": {
                "builds7d": 3,
                "queuedBuilds7d": 1,
                "queueWaitAvgMs7d": 10.0,
                "queueWaitMaxMs7d": 20,
                "queueWaitRatio7d": queue_wait_ratio,
                "runnerSwitches7d": 1,
                "runnerSwitchRatio7d": runner_switch_ratio,
                "successRate7d": success_rate
            },
            "runningJobs": [],
            "recentJobs": []
        }))
        .expect("测试 DashboardResponse JSON 应符合结构 schema")
    }

    #[test]
    fn dashboard_metrics_使用当前三个_ratio_字段() {
        assert!(response(0.25, 0.5, 1.0).validate_semantics().is_ok());
        assert!(response(-0.01, 0.5, 1.0)
            .validate_semantics()
            .expect_err("queueWaitRatio7d 越界应失败")
            .contains("metrics.queueWaitRatio7d"));
        assert!(response(0.25, 1.01, 1.0)
            .validate_semantics()
            .expect_err("runnerSwitchRatio7d 越界应失败")
            .contains("metrics.runnerSwitchRatio7d"));
        assert!(response(0.25, 0.5, -0.01)
            .validate_semantics()
            .expect_err("successRate7d 越界应失败")
            .contains("metrics.successRate7d"));
    }
}
