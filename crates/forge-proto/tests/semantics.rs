//! 语义校验专项测试：不满足于 fixtures.rs 的"整体 valid/invalid 与声明一致"，
//! 这里断言失败的**类别**——结构性失败（缺字段/枚举值不对）与语义性失败
//! （字段都在、但跨字段条件不满足）必须分开验证，防止"因为无关字段拼错而碰巧失败"
//! （docs/testing/01-协议契约测试.md §5：「不能只写 is_err()；要断言失败类别」）。

mod common;

use common::{fixtures_root, load_fixture_value, load_manifest};
use forge_proto::generated::create_build_request::CreateBuildRequest;
use forge_proto::generated::create_native_build_request::CreateNativeBuildRequest;
use forge_proto::generated::create_build_response::CreateBuildResponse;
use forge_proto::generated::data_capability_payload::DataCapabilityPayload;
use forge_proto::generated::endpoint_descriptor::EndpointDescriptor;
use forge_proto::generated::manifest_entry::ManifestEntry;
use forge_proto::generated::post_job_result_request::PostJobResultRequest;
use forge_proto::generated::post_job_status_request::PostJobStatusRequest;
use forge_proto::semantics::ValidateSemantics;

fn fixture_value(id: &str) -> serde_json::Value {
    let entry = load_manifest()
        .into_iter()
        .find(|f| f.id == id)
        .unwrap_or_else(|| panic!("manifest 里找不到 fixture id={id}"));
    load_fixture_value(&entry)
}

#[test]
fn waiting_with_runner_结构合法但语义违规() {
    let value = fixture_value("invalid.conditional.waiting-with-runner.v1");
    let parsed: CreateBuildResponse =
        serde_json::from_value(value).expect("结构应能解析——只是语义不对");
    let err = parsed.validate_semantics().unwrap_err();
    assert!(err.contains("waiting"), "错误信息应指出是 waiting 语义违规: {err}");
}

#[test]
fn leased_without_runner_结构合法但语义违规() {
    let value = fixture_value("invalid.conditional.leased-without-runner.v1");
    let parsed: CreateBuildResponse =
        serde_json::from_value(value).expect("结构应能解析——只是语义不对");
    let err = parsed.validate_semantics().unwrap_err();
    assert!(err.contains("leased"), "错误信息应指出是 leased 语义违规: {err}");
}

#[test]
fn ready_without_reservation_是结构性失败_不是语义失败() {
    // reservationId 在 schema 里是必填字段（不是 optional 再靠 superRefine 校验），
    // 所以这条 fixture 应该在反序列化阶段就失败，不会走到语义校验那一步。
    let value = fixture_value("invalid.conditional.ready-without-reservation.v1");
    let result: Result<forge_proto::generated::post_ready_request::PostReadyRequest, _> =
        serde_json::from_value(value);
    assert!(result.is_err(), "缺 reservationId 应导致结构性反序列化失败");
}

#[test]
fn result_without_execution_id_是结构性失败() {
    let value = fixture_value("invalid.conditional.result-without-execution-id.v1");
    let result: Result<PostJobResultRequest, _> = serde_json::from_value(value);
    assert!(result.is_err(), "缺 executionId 应导致结构性反序列化失败");
}

#[test]
fn unsafe_mode_setuid_是语义失败_typify_不做数值范围运行时校验() {
    // typify 对纯数字类型的 minimum/maximum 只落进文档注释（见 semantics.rs 顶部说明），
    // 所以 mode=2541（0o4755，含 setuid 位）结构上能解析成功，必须靠 ValidateSemantics 拦。
    let value = fixture_value("invalid.security.unsafe-mode-setuid.v1");
    let parsed: ManifestEntry = serde_json::from_value(value).expect("结构应能解析");
    let err = parsed.validate_semantics().unwrap_err();
    assert!(err.contains("0o777") || err.contains("777"), "错误信息应指出超出 0o777: {err}");
}

#[test]
fn native_simulator_without_install_host_arch_是语义失败() {
    let value = fixture_value("native.create-simulator-without-host-arch.invalid.v2");
    let parsed: CreateNativeBuildRequest = serde_json::from_value(value).expect("结构应能解析（字段 optional）");
    let err = parsed.validate_semantics().unwrap_err();
    assert!(err.contains("simulatorHostArch"), "错误应指出安装宿主架构: {err}");
}

#[test]
fn native_device_with_simulator_host_arch_是语义失败() {
    let value = fixture_value("native.create-device-with-host-arch.invalid.v2");
    let parsed: CreateNativeBuildRequest = serde_json::from_value(value).expect("结构应能解析（字段 optional）");
    let err = parsed.validate_semantics().unwrap_err();
    assert!(err.contains("ios.simulator-build"), "错误应指出仅模拟器可带架构: {err}");
}

#[test]
fn docker_args_privileged_是语义失败_json_schema_捕捉不到_refine() {
    // dockerArgs 在 JSON Schema 里退化成普通 HashMap<String,String>，refine 的 key 白名单
    // 完全丢失，必须靠 ValidateSemantics 拦。
    let value = fixture_value("invalid.security.docker-args-privileged.v1");
    let parsed: CreateBuildRequest = serde_json::from_value(value).expect("结构应能解析");
    let err = parsed.validate_semantics().unwrap_err();
    assert!(err.contains("privileged"), "错误信息应指出违规 key 是 privileged: {err}");
}

#[test]
fn status_assigned_缺_phase_是语义失败() {
    let value = serde_json::json!({
        "executionId": "exe_x",
        "status": "assigned"
    });
    let parsed: PostJobStatusRequest = serde_json::from_value(value).expect("结构应能解析（phase 是 optional）");
    let err = parsed.validate_semantics().unwrap_err();
    assert!(err.contains("phase"));
}

#[test]
fn 有效样本全部通过语义校验() {
    // 反向确认：正常样本不会被 ValidateSemantics 误杀。
    for id in [
        "manager-client.create-build.leased.v1",
        "manager-client.create-build.waiting.v1",
        "manager-client.build-snapshot.running.v1",
        "manager-client.build-snapshot.waiting.v1",
        "manager-client.build-snapshot.queued.v1",
    ] {
        let value = fixture_value(id);
        let _ = fixtures_root(); // 仅用于确认 common 模块被正确链接
        match id.split('.').nth(1).unwrap() {
            "create-build" => {
                let parsed: CreateBuildResponse = serde_json::from_value(value).unwrap();
                parsed.validate_semantics().unwrap_or_else(|e| panic!("{id}: {e}"));
            }
            "build-snapshot" => {
                let parsed: forge_proto::generated::build_snapshot::BuildSnapshot =
                    serde_json::from_value(value).unwrap();
                parsed.validate_semantics().unwrap_or_else(|e| panic!("{id}: {e}"));
            }
            other => panic!("测试用例没覆盖到的 id 形状: {other}"),
        }
    }
}

// ─── D 档 T02：DataCapabilityPayload 的 4 条 superRefine 反证（semantic vs structural）───
// 这些直接断言「结构解析成功、语义校验失败」——证明撤销 network.ts 的 superRefine（或 Rust 侧
// 对应的 ValidateSemantics 分支）会让下面的 `unwrap_err()` 变成 panic，测试当场失败。

#[test]
fn workspace_capability_带_job_id_是语义失败_结构可解析() {
    let value = fixture_value("invalid.network.capability-workspace-with-job.v1");
    let parsed: DataCapabilityPayload = serde_json::from_value(value).expect("结构应能解析——只是语义不对");
    let err = parsed.validate_semantics().unwrap_err();
    assert!(err.contains("jobId"), "错误信息应指出是 workspace jobId 语义违规: {err}");
}

#[test]
fn workspace_capability_含越界_operation_是语义失败() {
    let value = fixture_value("invalid.network.capability-workspace-forbidden-op.v1");
    let parsed: DataCapabilityPayload = serde_json::from_value(value).expect("结构应能解析");
    let err = parsed.validate_semantics().unwrap_err();
    assert!(err.contains("越界"), "错误信息应指出 workspace 越界 operation: {err}");
}

#[test]
fn workspace_capability_含_reserve_是语义合法_t21e() {
    // T21e：reserve 迁到 workspace 级后，workspace capability 含 workspace.reserve 应该通过
    // 语义校验（不再是越界）。撤销 Rust FORBIDDEN 里删 WorkspaceReserve 那一步 → 这里
    // validate_semantics 返回 Err、断言失败。这是「reserve 是 workspace op」的 Rust 侧反证，
    // 与 TS 侧 network-capabilities.test 的「reserve 允许」测试镜像。
    let mut value = fixture_value("network.capability-workspace.v1");
    value["operations"] = serde_json::json!(["sync.manifest", "workspace.reserve"]);
    let parsed: DataCapabilityPayload =
        serde_json::from_value(value).expect("结构应能解析——workspace.reserve 是合法 operation");
    parsed
        .validate_semantics()
        .expect("workspace capability 含 reserve 应该语义合法");
}

#[test]
fn capability_expires_at_不晚于_not_before_是语义失败() {
    let value = fixture_value("invalid.network.capability-expiry-not-after.v1");
    let parsed: DataCapabilityPayload = serde_json::from_value(value).expect("结构应能解析");
    let err = parsed.validate_semantics().unwrap_err();
    assert!(err.contains("notBefore") || err.contains("expiresAt"), "错误信息应指出时间窗口违规: {err}");
}

#[test]
fn job_capability_缺_job_id_是语义失败() {
    let value = fixture_value("invalid.network.capability-job-without-job.v1");
    let parsed: DataCapabilityPayload = serde_json::from_value(value).expect("结构应能解析（jobId 是 optional）");
    let err = parsed.validate_semantics().unwrap_err();
    assert!(err.contains("jobId"), "错误信息应指出 job scope 缺 jobId: {err}");
}

#[test]
fn unknown_operation_是结构性失败_不是语义失败() {
    // typify 为 dataOperation 生成 enum，未知值在反序列化阶段就被拒，不会走到语义校验。
    let value = fixture_value("invalid.network.capability-unknown-operation.v1");
    let result: Result<DataCapabilityPayload, _> = serde_json::from_value(value);
    assert!(result.is_err(), "未知 operation 应导致结构性反序列化失败");
}

#[test]
fn bad_endpoint_id_是结构性失败_regex_newtype_拦截() {
    // endpointId 是 `^[a-f0-9]{64}$` 的 regex，typify 生成带校验的 newtype，非法 hex 在反序列化
    // 阶段就被拒。反证：若把 endpointId 的 regex 放宽成普通 string，这里会变成 Ok。
    let value = fixture_value("invalid.network.endpoint-descriptor-bad-endpoint-id.v1");
    let result: Result<EndpointDescriptor, _> = serde_json::from_value(value);
    assert!(result.is_err(), "非法 endpointId 应导致结构性反序列化失败");
}
