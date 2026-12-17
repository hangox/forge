//! 执行计划必须既读得回也写得出；只测读取无法抓到序列化漏字段。
use forge_proto::generated::{create_build_request::CreateBuildRequest, job_spec::JobSpec};
use forge_proto::semantics::{ValidateSemantics, validate_command_source};

#[test]
fn execution_plan_round_trips_complete_before_and_main_lists() {
    let raw: serde_json::Value = serde_json::from_str(include_str!("../../../fixtures/protocol/valid/manager-runner/job-spec-execution-plan.json")).unwrap();
    let spec: JobSpec = serde_json::from_value(raw.clone()).unwrap();
    spec.validate_semantics().unwrap();
    let written = serde_json::to_value(spec).unwrap();
    assert_eq!(written["executionPlan"], raw["executionPlan"]);
    assert_eq!(written["command"], serde_json::json!([]));
    let raw: serde_json::Value = serde_json::from_str(include_str!("../../../fixtures/protocol/valid/manager-client/create-build-execution-plan.json")).unwrap();
    let req: CreateBuildRequest = serde_json::from_value(raw.clone()).unwrap();
    req.validate_semantics().unwrap();
    let written = serde_json::to_value(req).unwrap();
    assert_eq!(written["config"]["executionPlan"], raw["config"]["executionPlan"]);
}

#[test]
fn legacy_job_spec_serialization_omits_execution_plan() {
    let spec: JobSpec = serde_json::from_str(include_str!("../../../fixtures/protocol/valid/manager-runner/job-spec-dockerfile.json")).unwrap();
    spec.validate_semantics().unwrap();
    let written = serde_json::to_value(spec).unwrap();
    assert!(written.get("executionPlan").is_none());
}

#[test]
fn plan_semantics_enforce_combined_steps_and_utf8_bytes_without_restricting_legacy_argv() {
    let script = vec![vec!["x".into()]];
    let before = vec![vec!["x".into()];31];
    assert!(validate_command_source(&[],Some((&before,&script))).is_ok());
    let before = vec![vec!["x".into()];32];
    assert!(validate_command_source(&[],Some((&before,&script))).is_err());
    let before = vec![vec!["x".into(),"a".repeat(65531)]];
    assert!(validate_command_source(&[],Some((&before,&script))).is_ok());
    let before = vec![vec!["x".into(),"a".repeat(65532)]];
    assert!(validate_command_source(&[],Some((&before,&script))).is_err());
    let before = vec![vec!["x".into(),"界".repeat(21845)]];
    assert!(validate_command_source(&[],Some((&before,&script))).is_err());
    assert!(validate_command_source(&["tool".into(),"x".repeat(70_000)],None).is_ok());
}
