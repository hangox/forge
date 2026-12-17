//! 共享的 fixture-manifest 加载与 schema 名 → 类型 的按名派发。
//! 不直接放在 tests/ 顶层（会被 cargo 当成独立测试二进制），放进 tests/common/ 供
//! fixtures.rs 与 semantics.rs 一起 `mod common;` 引入。

use std::{fs, path::PathBuf};

use forge_proto::semantics::ValidateSemantics;
use serde::de::DeserializeOwned;
use serde_json::Value;

// #[allow(dead_code)] 逐字段：tests/common/mod.rs 被 fixtures.rs 与 semantics.rs 分别
// `mod common;` 引入，各自只用到其中一部分字段/函数——每个测试二进制单独编译一份 common，
// 某个字段在其中一个二进制里没被读到是正常的，不是真的死代码。
#[derive(serde::Deserialize)]
pub struct FixtureEntry {
    pub id: String,
    pub file: String,
    #[allow(dead_code)]
    pub schema: String,
    #[allow(dead_code)]
    pub valid: bool,
    #[allow(dead_code)]
    pub assertions: Vec<String>,
}

#[derive(serde::Deserialize)]
struct Manifest {
    fixtures: Vec<FixtureEntry>,
}

pub fn fixtures_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("fixtures")
        .join("protocol")
}

pub fn load_manifest() -> Vec<FixtureEntry> {
    let path = fixtures_root().join("manifest.json");
    let raw = fs::read_to_string(&path).unwrap_or_else(|e| panic!("读取 {} 失败: {e}", path.display()));
    let manifest: Manifest = serde_json::from_str(&raw).unwrap_or_else(|e| panic!("解析 manifest.json 失败: {e}"));
    manifest.fixtures
}

pub fn load_fixture_value(entry: &FixtureEntry) -> Value {
    let path = fixtures_root().join(&entry.file);
    let raw = fs::read_to_string(&path).unwrap_or_else(|e| panic!("读取 {} 失败: {e}", path.display()));
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("解析 {} 失败: {e}", path.display()))
}

/// 按 schema 名派发：反序列化 + （若该 schema 有 superRefine 等价语义）跑语义校验。
/// 返回 Ok(()) 才算"完全有效"——结构对但语义错的（如 waiting 却带 runner）必须在这里被拦下，
/// 否则 Rust 侧就比 TS 侧弱（testing/01 §4.2）。
#[allow(dead_code)]
pub fn check_schema(schema_name: &str, value: &Value) -> Result<(), String> {
    macro_rules! basic {
        ($ty:ty) => {
            serde_json::from_value::<$ty>(value.clone())
                .map(|_| ())
                .map_err(|e| e.to_string())
        };
    }
    macro_rules! semantic {
        ($ty:ty) => {
            serde_json::from_value::<$ty>(value.clone())
                .map_err(|e| e.to_string())
                .and_then(|v| v.validate_semantics())
        };
    }

    match schema_name {
        "AllocatedEvent" => basic!(forge_proto::generated::allocated_event::AllocatedEvent),
        "ArtifactInfo" => basic!(forge_proto::generated::artifact_info::ArtifactInfo),
        "AuthVerifyRequest" => basic!(forge_proto::generated::auth_verify_request::AuthVerifyRequest),
        "AuthVerifyResponse" => semantic!(forge_proto::generated::auth_verify_response::AuthVerifyResponse),
        "BuildSnapshot" => semantic!(forge_proto::generated::build_snapshot::BuildSnapshot),
        "CancelBuildResponse" => basic!(forge_proto::generated::cancel_build_response::CancelBuildResponse),
        "ChangesetMeta" => semantic!(forge_proto::generated::changeset_meta::ChangesetMeta),
        "ChangesetResponse" => basic!(forge_proto::generated::changeset_response::ChangesetResponse),
        "CreateBuildRequest" => semantic!(forge_proto::generated::create_build_request::CreateBuildRequest),
        "CreateBuildResponse" => semantic!(forge_proto::generated::create_build_response::CreateBuildResponse),
        "CreateNativeBuildRequest" => semantic!(forge_proto::generated::create_native_build_request::CreateNativeBuildRequest),
        "CreateSessionRequest" => basic!(forge_proto::generated::create_session_request::CreateSessionRequest),
        "CreateSessionResponse" => basic!(forge_proto::generated::create_session_response::CreateSessionResponse),
        "CreateTokenRequest" => basic!(forge_proto::generated::create_token_request::CreateTokenRequest),
        "CreateTokenResponse" => basic!(forge_proto::generated::create_token_response::CreateTokenResponse),
        "DashboardResponse" => semantic!(forge_proto::generated::dashboard_response::DashboardResponse),
        "DebugJobResponse" => basic!(forge_proto::generated::debug_job_response::DebugJobResponse),
        "DebugQueuesResponse" => basic!(forge_proto::generated::debug_queues_response::DebugQueuesResponse),
        "DebugRunnerResponse" => semantic!(forge_proto::generated::debug_runner_response::DebugRunnerResponse),
        "DoneEvent" => basic!(forge_proto::generated::done_event::DoneEvent),
        "ErrorFixture" => semantic!(forge_proto::generated::error_fixture::ErrorFixture),
        "ForceReleaseResponse" => basic!(forge_proto::generated::force_release_response::ForceReleaseResponse),
        "GitBaseRequest" => basic!(forge_proto::generated::git_base_request::GitBaseRequest),
        "GitBaseResponse" => basic!(forge_proto::generated::git_base_response::GitBaseResponse),
        "GitBundleApplyResponse" => basic!(forge_proto::generated::git_bundle_apply_response::GitBundleApplyResponse),
        "GitRefsResponse" => basic!(forge_proto::generated::git_refs_response::GitRefsResponse),
        "HeartbeatRequest" => semantic!(forge_proto::generated::heartbeat_request::HeartbeatRequest),
        "HeartbeatResponse" => basic!(forge_proto::generated::heartbeat_response::HeartbeatResponse),
        "JobSpec" => semantic!(forge_proto::generated::job_spec::JobSpec),
        "JobSummary" => basic!(forge_proto::generated::job_summary::JobSummary),
        "NativeJobSpecV1" => basic!(forge_proto::generated::native_job_spec_v1::NativeJobSpecV1),
        "ListApiJobsResponse" => basic!(forge_proto::generated::list_api_jobs_response::ListApiJobsResponse),
        "ListApiRunnersResponse" => semantic!(forge_proto::generated::list_api_runners_response::ListApiRunnersResponse),
        "ListApiWorkspacesResponse" => basic!(forge_proto::generated::list_api_workspaces_response::ListApiWorkspacesResponse),
        "ListBuildsResponse" => basic!(forge_proto::generated::list_builds_response::ListBuildsResponse),
        "LogEvent" => basic!(forge_proto::generated::log_event::LogEvent),
        "ManifestEntry" => semantic!(forge_proto::generated::manifest_entry::ManifestEntry),
        "ManifestResponse" => semantic!(forge_proto::generated::manifest_response::ManifestResponse),
        "ManifestVersionResponse" => basic!(forge_proto::generated::manifest_version_response::ManifestVersionResponse),
        "PatchRunnerRequest" => basic!(forge_proto::generated::patch_runner_request::PatchRunnerRequest),
        "PostJobResultRequest" => semantic!(forge_proto::generated::post_job_result_request::PostJobResultRequest),
        "PostJobResultResponse" => semantic!(forge_proto::generated::post_job_result_response::PostJobResultResponse),
        "PostJobStatusRequest" => semantic!(forge_proto::generated::post_job_status_request::PostJobStatusRequest),
        "PostJobStatusResponse" => basic!(forge_proto::generated::post_job_status_response::PostJobStatusResponse),
        "PostReadyRequest" => basic!(forge_proto::generated::post_ready_request::PostReadyRequest),
        "PostReadyResponse" => basic!(forge_proto::generated::post_ready_response::PostReadyResponse),
        "PreferredRunnerResponse" => basic!(forge_proto::generated::preferred_runner_response::PreferredRunnerResponse),
        "PutLeaseResponse" => basic!(forge_proto::generated::put_lease_response::PutLeaseResponse),
        "QueueEvent" => semantic!(forge_proto::generated::queue_event::QueueEvent),
        "ReclaimWorkspaceRequest" => basic!(forge_proto::generated::reclaim_workspace_request::ReclaimWorkspaceRequest),
        "RegisterRunnerRequest" => basic!(forge_proto::generated::register_runner_request::RegisterRunnerRequest),
        "RegisterRunnerResponse" => basic!(forge_proto::generated::register_runner_response::RegisterRunnerResponse),
        "ReportWorkspaceRequest" => basic!(forge_proto::generated::report_workspace_request::ReportWorkspaceRequest),
        "ReserveRequest" => basic!(forge_proto::generated::reserve_request::ReserveRequest),
        "ReserveResponse" => basic!(forge_proto::generated::reserve_response::ReserveResponse),
        "Runner" => semantic!(forge_proto::generated::runner::Runner),
        "RunnerDebugStateResponse" => basic!(forge_proto::generated::runner_debug_state_response::RunnerDebugStateResponse),
        "RunnerDebugWorkspaceResponse" => basic!(forge_proto::generated::runner_debug_workspace_response::RunnerDebugWorkspaceResponse),
        "RunnerFactSnapshot" => basic!(forge_proto::generated::runner_fact_snapshot::RunnerFactSnapshot),
        "RunnerHealthz" => semantic!(forge_proto::generated::runner_healthz::RunnerHealthz),        "SnapshotEvent" => semantic!(forge_proto::generated::snapshot_event::SnapshotEvent),
        "StatusEvent" => basic!(forge_proto::generated::status_event::StatusEvent),
        "UncertainEvent" => basic!(forge_proto::generated::uncertain_event::UncertainEvent),
        "VerifyReservationRequest" => basic!(forge_proto::generated::verify_reservation_request::VerifyReservationRequest),
        "VerifyReservationResponse" => basic!(forge_proto::generated::verify_reservation_response::VerifyReservationResponse),
        "Workspace" => basic!(forge_proto::generated::workspace::Workspace),
        "WorkspaceInitRequest" => basic!(forge_proto::generated::workspace_init_request::WorkspaceInitRequest),
        "WorkspaceInitResponse" => basic!(forge_proto::generated::workspace_init_response::WorkspaceInitResponse),
        // ─── network（Iroh 数据面控制面合同，D 档 T02）───
        "EndpointDescriptor" => basic!(forge_proto::generated::endpoint_descriptor::EndpointDescriptor),
        "CapabilityLimits" => basic!(forge_proto::generated::capability_limits::CapabilityLimits),
        "CapabilityVerificationKey" => basic!(forge_proto::generated::capability_verification_key::CapabilityVerificationKey),
        "DataCapabilityPayload" => semantic!(forge_proto::generated::data_capability_payload::DataCapabilityPayload),
        "NetworkChallengeResponse" => basic!(forge_proto::generated::network_challenge_response::NetworkChallengeResponse),
        "BindNetworkEndpointRequest" => basic!(forge_proto::generated::bind_network_endpoint_request::BindNetworkEndpointRequest),
        "BindNetworkEndpointResponse" => basic!(forge_proto::generated::bind_network_endpoint_response::BindNetworkEndpointResponse),
        "NetworkParametersResponse" => basic!(forge_proto::generated::network_parameters_response::NetworkParametersResponse),
        "IssueWorkspaceCapabilityRequest" => basic!(forge_proto::generated::issue_workspace_capability_request::IssueWorkspaceCapabilityRequest),
        "IssueWorkspaceCapabilityResponse" => basic!(forge_proto::generated::issue_workspace_capability_response::IssueWorkspaceCapabilityResponse),
        "IssueJobCapabilityRequest" => basic!(forge_proto::generated::issue_job_capability_request::IssueJobCapabilityRequest),
        "IssueJobCapabilityResponse" => basic!(forge_proto::generated::issue_job_capability_response::IssueJobCapabilityResponse),
        other => panic!("fixture manifest 引用了未知 schema: {other}（forge-proto 没有对应生成类型）"),
    }
}

// basic! 宏在没有任何 semantic! 分支被选中的编译单元里可能显得"未使用类型参数受限"——
// 这行只是让 DeserializeOwned import 不因为宏内联展开方式而报 unused（typify 生成类型都 impl 了它）。
#[allow(dead_code)]
fn _assert_deserialize_owned<T: DeserializeOwned>() {}
