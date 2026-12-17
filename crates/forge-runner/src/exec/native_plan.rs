//! native v2 DTO 到受控执行计划的适配。
//!
//! manager 下发的 `NativeJobsNextResponse` 与 schema 中的 `NativeJobSpecV1` 是同一 wire 形状；
//! typify 因响应 schema 名不同而生成了两个 Rust 类型。本模块只把 DTO 校验成 broker 可消费的
//! 计划，绝不在这里由 target 拼接 argv、接受客户端 env，或绕过 capability/nonce 授权直接 spawn。

use std::collections::BTreeMap;

use anyhow::{Result, anyhow};
use forge_proto::generated::native_jobs_next_response::{
    NativeJobsNextResponse, NativeJobsNextResponseSimulatorHostArch, NativeJobsNextResponseTarget,
};

/// manager schema 中固定的具名 native target。它是 catalog 的 key，不是可执行文件或命令行。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum NativeTarget {
    Preflight,
    SimulatorBuild,
    UnsignedDeviceBuild,
    DeviceBuild,
    Archive,
    ExportDevelopment,
}

impl NativeTarget {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Preflight => "ios.preflight",
            Self::SimulatorBuild => "ios.simulator-build",
            Self::UnsignedDeviceBuild => "ios.unsigned-device-build",
            Self::DeviceBuild => "ios.device-build",
            Self::Archive => "ios.archive",
            Self::ExportDevelopment => "ios.export-development",
        }
    }

    /// catalog 扫描的全集（用于目录枚举），顺序即 as_str 定义序。
    pub const fn all() -> [Self; 6] {
        [
            Self::Preflight,
            Self::SimulatorBuild,
            Self::UnsignedDeviceBuild,
            Self::DeviceBuild,
            Self::Archive,
            Self::ExportDevelopment,
        ]
    }

    fn from_wire(value: NativeJobsNextResponseTarget) -> Self {
        match value {
            NativeJobsNextResponseTarget::IosPreflight => Self::Preflight,
            NativeJobsNextResponseTarget::IosSimulatorBuild => Self::SimulatorBuild,
            NativeJobsNextResponseTarget::IosUnsignedDeviceBuild => Self::UnsignedDeviceBuild,
            NativeJobsNextResponseTarget::IosDeviceBuild => Self::DeviceBuild,
            NativeJobsNextResponseTarget::IosArchive => Self::Archive,
            NativeJobsNextResponseTarget::IosExportDevelopment => Self::ExportDevelopment,
        }
    }
}

/// simulator 产物必须匹配安装它的机器，而非只匹配构建机；该约束来自 2026-08-30 真机验证。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimulatorHostArch {
    Arm64,
    X86_64,
}

impl SimulatorHostArch {
    fn from_wire(value: NativeJobsNextResponseSimulatorHostArch) -> Self {
        match value {
            NativeJobsNextResponseSimulatorHostArch::Arm64 => Self::Arm64,
            NativeJobsNextResponseSimulatorHostArch::X8664 => Self::X86_64,
        }
    }
}

/// runner 侧本机 facts 的最小投影。完整 RunnerFactSnapshot 的采集与 broker 身份仍未接入；
/// 在那之前本结构只用于让 NativeJobSpec 的选中快照校验可独立测试，不能被伪造值替代上线。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeRunnerSnapshot {
    pub epoch: u64,
    pub facts_hash: String,
    pub target_catalog_revision: String,
    pub wrapper_digests: BTreeMap<NativeTarget, String>,
}

/// 验证通过后的、仍不含 argv 的 native 执行计划。
///
/// `wrapper_digest` 只证明 manager 选中的 catalog 内容；真正执行前 broker 还必须验证一次性
/// job capability/nonce、专用 build UID 与 durable ledger。当前协议尚未携带 capability，因此
/// 本计划不能单独作为 spawn 许可。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeExecutionPlan {
    pub job_id: String,
    pub execution_id: String,
    pub job_secret: String,
    pub project_id: String,
    pub project: String,
    pub workspace_tag: Option<String>,
    pub target: NativeTarget,
    pub simulator_host_arch: Option<SimulatorHostArch>,
    pub selected_runner_epoch: u64,
    pub selected_facts_hash: String,
    pub native_target_catalog_revision: String,
    pub wrapper_digest: String,
    /// manager 在 assignment 时从 job 拷贝来的 source digest（可选，client 提交时声明）。
    /// 上报产物 manifest 时必须原样回带，manager 校验 manifest.sourceDigest === job.sourceDigest。
    pub source_digest: Option<String>,
}

/// 将 manager 的 v2 poll DTO 绑定到 runner 当前 facts 快照。
///
/// 这不是“manager 已筛过就不用验”的重复检查：assignment 与 payload spawn 之间 facts/catalog
/// 可能漂移。任何不匹配都必须在 argv 前失败，绝不把新 wrapper/toolchain 代表旧 execution 执行。
pub fn adapt_native_job(spec: &NativeJobsNextResponse, snapshot: &NativeRunnerSnapshot) -> Result<NativeExecutionPlan> {
    let target = NativeTarget::from_wire(spec.target);
    let simulator_host_arch = spec.simulator_host_arch.map(SimulatorHostArch::from_wire);

    match (target, simulator_host_arch) {
        (NativeTarget::SimulatorBuild, Some(_)) => {}
        (NativeTarget::SimulatorBuild, None) => {
            return Err(anyhow!("native job target=ios.simulator-build 缺少 simulatorHostArch"));
        }
        (_, Some(_)) => {
            return Err(anyhow!("native job target={} 不得携带 simulatorHostArch", target.as_str()));
        }
        (_, None) => {}
    }

    if spec.selected_runner_epoch != snapshot.epoch {
        return Err(anyhow!(
            "native job 绑定的 runner epoch 已漂移：job={} runner={}",
            spec.selected_runner_epoch,
            snapshot.epoch
        ));
    }
    if **spec.selected_facts_hash != snapshot.facts_hash {
        return Err(anyhow!(
            "native job 绑定的 factsHash 已漂移：job={} runner={}",
            *spec.selected_facts_hash,
            snapshot.facts_hash
        ));
    }
    if **spec.native_target_catalog_revision != snapshot.target_catalog_revision {
        return Err(anyhow!(
            "native job 绑定的 target catalog revision 已漂移：job={} runner={}",
            *spec.native_target_catalog_revision,
            snapshot.target_catalog_revision
        ));
    }
    let Some(local_wrapper_digest) = snapshot.wrapper_digests.get(&target) else {
        return Err(anyhow!("runner facts 未声明 target {} 的 wrapper digest", target.as_str()));
    };
    if **spec.wrapper_digest != *local_wrapper_digest {
        return Err(anyhow!(
            "native job 绑定的 wrapper digest 已漂移：job={} runner={}",
            *spec.wrapper_digest,
            local_wrapper_digest
        ));
    }

    Ok(NativeExecutionPlan {
        job_id: (*spec.job_id).clone(),
        execution_id: (*spec.execution_id).clone(),
        job_secret: (*spec.job_secret).clone(),
        project_id: (*spec.project_id).clone(),
        project: (*spec.project).clone(),
        workspace_tag: spec.workspace_tag.as_ref().map(|tag| (**tag).clone()),
        target,
        simulator_host_arch,
        selected_runner_epoch: spec.selected_runner_epoch,
        selected_facts_hash: (*spec.selected_facts_hash).clone(),
        native_target_catalog_revision: (*spec.native_target_catalog_revision).clone(),
        wrapper_digest: (*spec.wrapper_digest).clone(),
        source_digest: spec.source_digest.as_ref().map(|d| (**d).clone()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH_A: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const HASH_B: &str = "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn spec(target: &str, simulator_host_arch: serde_json::Value) -> NativeJobsNextResponse {
        serde_json::from_value(serde_json::json!({
            "jobId": "job_nativeplan0001",
            "executionId": "exe_nativeplan0001",
            "jobSecret": "secret",
            "projectId": "prj_nativeplan0001",
            "project": "ios/project",
            "workspaceTag": "wst_nativeplan0001",
            "target": target,
            "simulatorHostArch": simulator_host_arch,
            "selectedRunnerEpoch": 7,
            "selectedFactsHash": HASH_A,
            "nativeTargetCatalogRevision": "catalog-r7",
            "wrapperDigest": HASH_B
        }))
        .expect("构造 NativeJobsNextResponse fixture 失败")
    }

    fn snapshot() -> NativeRunnerSnapshot {
        let mut wrapper_digests = BTreeMap::new();
        wrapper_digests.insert(NativeTarget::SimulatorBuild, HASH_B.to_string());
        wrapper_digests.insert(NativeTarget::Preflight, HASH_B.to_string());
        NativeRunnerSnapshot {
            epoch: 7,
            facts_hash: HASH_A.to_string(),
            target_catalog_revision: "catalog-r7".to_string(),
            wrapper_digests,
        }
    }

    #[test]
    fn adapts_simulator_job_only_when_all_selected_facts_match() {
        let plan = adapt_native_job(&spec("ios.simulator-build", serde_json::json!("arm64")), &snapshot())
            .expect("完全一致的 native job 应能适配为执行计划");
        assert_eq!(plan.target, NativeTarget::SimulatorBuild);
        assert_eq!(plan.simulator_host_arch, Some(SimulatorHostArch::Arm64));
        assert_eq!(plan.workspace_tag.as_deref(), Some("wst_nativeplan0001"));
    }

    #[test]
    fn rejects_simulator_without_installation_host_arch_even_if_wire_schema_accepts_it() {
        let error = adapt_native_job(&spec("ios.simulator-build", serde_json::Value::Null), &snapshot())
            .expect_err("模拟器产物的安装宿主架构不能缺失");
        assert!(error.to_string().contains("缺少 simulatorHostArch"));
    }

    #[test]
    fn rejects_non_simulator_with_simulator_host_arch() {
        let error = adapt_native_job(&spec("ios.preflight", serde_json::json!("arm64")), &snapshot())
            .expect_err("非 simulator target 不得借用 simulatorHostArch");
        assert!(error.to_string().contains("不得携带 simulatorHostArch"));
    }

    #[test]
    fn rejects_epoch_facts_catalog_and_wrapper_drift() {
        let value = spec("ios.simulator-build", serde_json::json!("x86_64"));
        let mut changed = snapshot();
        changed.epoch = 8;
        assert!(adapt_native_job(&value, &changed).unwrap_err().to_string().contains("epoch 已漂移"));

        let mut changed = snapshot();
        changed.facts_hash = HASH_B.to_string();
        assert!(adapt_native_job(&value, &changed).unwrap_err().to_string().contains("factsHash 已漂移"));

        let mut changed = snapshot();
        changed.target_catalog_revision = "catalog-r8".to_string();
        assert!(adapt_native_job(&value, &changed).unwrap_err().to_string().contains("catalog revision 已漂移"));

        let mut changed = snapshot();
        changed.wrapper_digests.insert(NativeTarget::SimulatorBuild, HASH_A.to_string());
        assert!(adapt_native_job(&value, &changed).unwrap_err().to_string().contains("wrapper digest 已漂移"));
    }
}
