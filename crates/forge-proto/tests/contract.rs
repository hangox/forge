//! D 档 T01：增加 optional Iroh 协议能力，不改变 baseline digest（13-07 T01）。
//!
//! 这些断言验证 build.rs 从 `schema/_protocol.json` 生成的常量（`DATA_PLANE_WIRE_VERSION`、
//! `OPTIONAL_CAPABILITIES`），并锁死两条硬约束：
//!
//! 1. baseline control digest 在新增 optional 能力后保持不变（否则 enforce 模式会把所有旧
//!    runner 一次性排除，重演 #58）；
//! 2. `iroh-data-v1` optional capability 有独立 digest，且 lookup 是真实按名查找。
//!
//! 按 13-07 全局规则 5，这里同时给出反证：不是只测"新代码成功"，还证明撤销关键判断后
//! 测试会失败（digest 被硬编码、lookup 无条件返回 Some，都会被下面的断言拦住）。

use forge_proto::control_protocol::{
    optional_capability_digest, CONTROL_PROTOCOL_DIGEST, DATA_PLANE_WIRE_VERSION,
    NATIVE_CONTROL_PROTOCOL_DIGEST, NATIVE_CONTROL_PROTOCOL_MIN_PEER_REVISION,
    NATIVE_CONTROL_PROTOCOL_REVISION, OPTIONAL_CAPABILITIES,
};

/// T01 关键断言：`dataPlaneWireVersion` 生成常量 = 1（13-01 第一节，数据面当前值）。
#[test]
fn data_plane_wire_version_is_one() {
    assert_eq!(DATA_PLANE_WIRE_VERSION, 1, "数据面 wire version 当前固定为 1");
}

#[test]
fn native_control_protocol_is_independent_and_versioned() {
    assert_eq!(NATIVE_CONTROL_PROTOCOL_REVISION, 1);
    assert_eq!(NATIVE_CONTROL_PROTOCOL_MIN_PEER_REVISION, 1);
    assert!(NATIVE_CONTROL_PROTOCOL_DIGEST.starts_with("sha256:"));
    assert_ne!(NATIVE_CONTROL_PROTOCOL_DIGEST, CONTROL_PROTOCOL_DIGEST);
}

/// T01 关键断言：baseline control digest 与改动前完全一致。
/// 这个常量是改动前提交的 schema/_protocol.json 的 digest 原值（13-07 T01 关键断言）。若后续
/// baseline schema 合法演进，需人工核对「仍是纯新增、未动旧 DTO」再同步此常量。
/// 2026-08-24：T23 补 NETWORK_SESSION_REQUIRED 错误码进 jobErrorCode（真实环回发现漏码导致
/// runner 上报 panic）——「纯新增一个错误码、未动旧 DTO」的 baseline 合法演进。
/// 2026-08-25：身份模型改造（定稿 15）把 JobSpec/ReportWorkspaceRequest 的 deviceId 换成
/// projectId（+ 步骤 3 再加 workspaceTag）——「有意变更旧 DTO」的 breaking 演进，digest 从
/// 0903892a… 演进到 fa938e91…。
/// 2026-08-25（HTTP 兜底路径收口）：AuthVerifyResponse 加 kind='project' 分支 + 新增必填的
/// projectId 字段——同样是「有意变更旧 DTO」，修的是 manager `/v1/auth/verify` 一直只认
/// kind∈{device,page}、导致 runner HTTP 数据面全断 BAD_TOKEN 的真缺口（见
/// docs/testing/09-fast-follow-待办.md §⑫.2）。digest 从 6c4461f9… 演进到 99852dd3…。
/// 2026-08-28（reclaimTargets 生产缺陷修复）：HeartbeatResponse 的 reclaimTargets 从
/// `{deviceId, project}` 改成 `{projectId, project, workspaceTag}`——「有意变更旧 DTO」，
/// 跟上面身份模型改造那两条同性质。修的是 457fc96 漏改契约留下的真缺口：实现早已发
/// projectId、契约还写着 deviceId，runner 类型从契约生成 ⇒ 整个心跳响应解析失败（生产实测
/// 353 次，cancelJobIds/activeReservations 一并丢失）；同时补上 workspaceTag——没有它 runner
/// 只能退回「无 tag」路径，而那个目录在真机上不存在 ⇒ 回收会安静地删一个不存在的目录。
/// digest 从 99852dd3… 演进到 1c120fe2…。
/// 2026-08-28（workspace 属主生产缺陷修复）：jobErrorCode 纯新增 `WORKSPACE_NOT_WRITABLE`
/// （runner 在 docker run 之前的 workspace 可写性探针失败时上报），未动任何旧 DTO——与
/// 2026-08-24 T23 补 NETWORK_SESSION_REQUIRED 同性质的「纯新增」baseline 合法演进。
/// digest 从 1c120fe2… 演进到 752eb1b2…。
/// 2026-08-29（M0 devices 全家清理，docs/design/16 §M0）：AuthVerifyResponse 删 Device
/// 枚举值——**动了旧 DTO**（非纯新增），新前提下（未上线、两端同步发）已批准（D-9）。
/// digest 从 752eb1b2… 演进到 e377c62e…。
/// 2026-08-30（T7 runnerPhase 可观测性）：PostJobStatusRequest 的 phase 枚举从单值
/// `['image-build']` 扩成三值 `['image-build','running','collecting']`——**动了旧 DTO**，
/// 新前提下（未上线、两端同步发）已按 T7 任务批准；旧 runner 因 digest 不匹配在 enforce
/// 模式被排除属预期。digest 从 e377c62e… 演进到 58d374f9…。
/// 2026-08-30（T7 滚动升级容错，与 forge主仓复核后追加）：上面这版 enum 收紧发现会让
/// 滚动升级期间新 runner 先于 manager 升级时，新 phase 值被 zod 直接拒绝、整条 heartbeat/
/// postJobStatus 请求 400——不该是常态混部窗口的代价。改为 PostJobStatusRequest.phase 与
/// HeartbeatRequest.activeJobs[].phase 都放宽为裸字符串（值域校验挪到消费侧
/// manager/src/lib/runner-phase.ts::normalizeRunnerPhase，未知值记 info 日志后归一化为
/// null，不静默吞掉也不拒绝请求）——同样是**动了旧 DTO**（收紧的字段类型放宽回去），
/// 未上线、两端同步发，已批准。digest 从 58d374f9… 演进到 c8a04fb3…。
/// 2026-08-30（reviewer 复核 + qa 真机验证发现的收尾）：`HeartbeatRequest.activeJobs[].phase`
/// 仍是必填，导致从不上报 phase 的 runner（如 iOS native runner）只要心跳带 activeJobs
/// 却缺 phase 字段就会被拒 400 INVALID_BODY，跟 postJobStatus.phase 早已 optional 的容忍
/// 口径不一致——qa 用真实 HTTP 请求复现了这个缺口。改成 optional 与之对齐；同时把
/// `activeExecutionEntry.phase`（runner 自身 healthz 用，目前 manager 不轮询，非活跃路径）
/// 也从 enum 放宽为裸字符串，避免同一个坑将来在这条路径上重演。均是**动了旧 DTO**，
/// 未上线、两端同步发，已批准。digest 从 c8a04fb3… 演进到 55e3b667…。
/// 2026-09-06（docs/design/26 阶段 1，调度按 tag 匹配）：`RegisterRunnerRequest` 与
/// `HeartbeatRequest` 各新增一个 optional 的 `tags` 字段（人配置的调度归属标记）——
/// **纯新增，未动任何旧字段**，与上面几条"纯新增"演进同一类：旧 runner 不发这个字段
/// 照常通过校验，新 manager 对旧 runner 的行为完全不变。digest 从 55e3b667… 演进到 1a3281d8…。
///
/// 2026-09-07（docs/design/26 backlog①，host executor 的 job 可能没有镜像）：
/// **变更内容**——`imageSourceConfig`/`imageSpec` 两个 discriminated union 各加一个
/// `{source:"none"}` 分支；`CreateBuildRequest.imageTag` 从 `z.string().min(1)` 放宽为
/// `.nullable()`。**动了旧 DTO**（枚举值扩展 + 必填字段放宽），与上面 2026-08-30 T7
/// `PostJobStatusRequest.phase` 单值扩三值同一类，不是"纯新增"。digest 从 1a3281d8…
/// 演进到 af269fa5…。
///
/// **为什么这在滚动升级窗口里是安全的**：`image.source==="none"` 只会被新 client 的
/// host-only 项目构造出来，而这类 job 必须携带非空 `tags`（manager 侧新增的第二道
/// `.refine()` 守卫，`schema/api.ts::createBuild.req`——不声明 tags 就 400，不许提交），
/// 所以它只会被派给 tags 匹配的 runner。**这条防线依赖 tags 而不是协议版本**——它在
/// "job 的 tags 为空"这种情况下会失效（`[] ⊆ 任何集合`，历史 job 零改动继续跑的既有
/// 设计），而新加的守卫正是为了堵住这个口子：不让"不声明镜像"和"不声明 tags"同时发生。
///
/// **实测的部署状态（2026-09-07，会过期，引用前先重新查）**：6 台 runner
/// （runner-pool-1/3、runner-linux-1/2/3、runner-mac-2/mac-runner-01）仍是旧协议
/// digest=55e3b667，只有新装的 runner-mac-1-ios-host 是这次改动前一版 v0.10.0
/// digest=1a3281d8；全部 rev=1/minPeer=1。这 6 台明天才会逐台升级（无构建窗口，
/// 之前有过 SIGTERM 直接 abort 在跑构建、两台下线 30 分钟的事故，不能一次性推）。
/// 在它们升级完之前，上面那条"必须带非空 tags"的守卫就是唯一的防线。
///
/// ⚠️ 这个 digest 在**两处**硬编码（此处 + manager/schema/__tests__/protocol-coverage.test.ts），
/// 而没有任何机制保证两处同步——本次就是 TS 那份改了、这份漏了，靠这条测试在发布前拦下。
/// 新值的出处是**生成物** `schema/_protocol.json`（不是从断言失败信息里抄的），可用
/// `grep -o "sha256:[a-f0-9]\{64\}" schema/_protocol.json` 复核。
/// 「让这份常量从 schema 生成而不是手写」已记 TODO。
// tasks阶段2：JobSpec新增executionPlan、command改为互斥来源，控制面基线有意演进。
// 已核对_protocol差异仅JobSpec及能力注册表，optional Iroh摘要未变；计划由per-job门禁隔离。
#[test]
fn baseline_control_digest_unchanged_by_optional_capability() {
    assert_eq!(
        CONTROL_PROTOCOL_DIGEST,
        "sha256:3986372d0851d5f0be428166c56aeb09b0965d934a1da744ffded27f2634784a",
        "新增 optional Iroh 能力不得改变 baseline digest"
    );
}

/// T01 关键断言：`iroh-data-v1` optional capability 有独立 digest，且与 baseline digest 不同。
#[test]
fn iroh_data_v1_optional_digest_exists_and_is_distinct() {
    let digest = optional_capability_digest("iroh-data-v1")
        .expect("iroh-data-v1 应有独立 digest（build.rs 从 _protocol.json 生成）");
    assert!(digest.starts_with("sha256:"), "digest 必须是 sha256: 前缀: {digest}");
    assert_eq!(digest.len(), "sha256:".len() + 64, "sha256 hex 应为 64 位: {digest}");
    assert_ne!(digest, CONTROL_PROTOCOL_DIGEST, "optional digest 必须与 baseline digest 不同");
}

/// 反证：`OPTIONAL_CAPABILITIES` 确实含 iroh-data-v1，且生成常量是 (name, digest) 对。
#[test]
fn optional_capabilities_contains_iroh_data_v1_pair() {
    let pair = OPTIONAL_CAPABILITIES
        .iter()
        .find(|(name, _)| *name == "iroh-data-v1")
        .expect("OPTIONAL_CAPABILITIES 应含 iroh-data-v1");
    assert!(pair.1.starts_with("sha256:"), "iroh-data-v1 digest 前缀错误: {}", pair.1);
}

/// 反证：lookup 是真实按名查找，不是无条件返回 Some——否则 Manager 会把不存在的能力也当成
/// 已实现，重演「unknown capability 被当成支持」事故。
#[test]
fn optional_capability_digest_unknown_returns_none() {
    assert_eq!(optional_capability_digest("future-capability"), None);
    assert_eq!(optional_capability_digest("iroh-data-v2"), None);
    assert_eq!(optional_capability_digest(""), None);
}
