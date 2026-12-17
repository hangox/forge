//! D 档 T13：capability verifier（13-04 §十二）。
//!
//! 验签 + 语义校验两步：先用 manager 的 capability 公钥（kid → 公钥）验 `fgc1.` token 的 Ed25519
//! 签名，再校验 payload 的语义字段（audience / runner / client endpoint / 时间窗 / scope-job 一致性）。
//! capability token 的字节解包复用 T04 的 `forge_proto::capability::decode_capability`（只做格式/
//! 长度，不做语义），这里补上「验签」和「字段校验」这两半。
#![allow(dead_code)] // 已由 network/mod.rs 构造并接入 Router；属性仅覆盖按平台裁剪的编译目标

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use arc_swap::ArcSwap;
use forge_proto::capability::{decode_capability, signing_input};
use forge_proto::data_plane::{CapabilityLimits, DataErrorCode, DataOperation};
use forge_proto::generated::data_capability_payload::{
    DataCapabilityPayload, DataCapabilityPayloadOperationsItem, DataCapabilityPayloadScope,
};
use forge_proto::generated::network_parameters_response::NetworkParametersResponse;
use iroh::{EndpointId, PublicKey, Signature};

use crate::exec::now_millis;
use crate::mgr::ManagerClient;
use crate::network::error::SessionError;

/// 验证通过的 capability 投影（session 授权用）。字段已从 typify 生成的 `DataCapabilityPayload`
/// 投影/转换成 runner 数据面自己的类型（`DataOperation` / `CapabilityLimits`），session 与 T14
/// dispatch 只跟这份投影打交道，不再碰生成的 payload 类型。
#[derive(Debug, Clone)]
pub struct VerifiedCapability {
    pub capability_id: String,
    pub scope: DataCapabilityPayloadScope,
    pub client_endpoint_id: EndpointId,
    /// capability 签发的 projectId（权威身份，dispatch 构造 RequestIdentity 用，13-01 §八：
    /// 绝不从 metadata 自报的 projectId 拼 workspace 路径）。身份模型改造后 deviceId 退场，
    /// projectId 取代其作为资源归属主体。
    pub project_id: String,
    pub project: String,
    pub workspace_tag: Option<String>,
    pub job_id: Option<String>,
    pub operations: Vec<DataOperation>,
    pub limits: CapabilityLimits,
    pub expires_at: u64,
}

/// capability verifier（13-04 §12.1）：持 manager capability 公钥集合（kid → 公钥），验签 +
/// 校验语义字段。公钥集合用 `ArcSwap` 原子替换——`refresh_parameters` 拉新参数后整表替换，
/// 不会让并发中的 verify 读到半更新状态。
#[derive(Debug)]
pub struct CapabilityVerifier {
    keys: ArcSwap<HashMap<String, EndpointId>>,
    /// refresh 的 singleflight 锁：并发 verify 同时 miss 同一个 kid 时，只有一个真正去拉参数，
    /// 其余等锁后重查缓存（13-04 §12.1「mutex/singleflight refresh」）。
    refresh_lock: tokio::sync::Mutex<()>,
    last_refresh_ms: AtomicU64,
    /// 时钟偏差容忍（13-01 §十一第 6 条：`notBefore - skew <= now < expiresAt + skew`），
    /// 默认 30 秒。验证侧加 skew，容忍 runner 与 manager 之间的时钟偏差。
    clock_skew: Duration,
    mgr: Arc<ManagerClient>,
    runner_token: Arc<String>,
    runner_id: String,
    endpoint_id: EndpointId,
}

impl CapabilityVerifier {
    pub fn new(
        mgr: Arc<ManagerClient>,
        runner_token: Arc<String>,
        runner_id: String,
        endpoint_id: EndpointId,
    ) -> Self {
        Self {
            keys: ArcSwap::from_pointee(HashMap::new()),
            refresh_lock: tokio::sync::Mutex::new(()),
            last_refresh_ms: AtomicU64::new(0),
            clock_skew: Duration::from_secs(30), // 13-01 §十一 默认 skew
            mgr,
            runner_token,
            runner_id,
            endpoint_id,
        }
    }

    /// 覆盖时钟偏差容忍（测试用；生产默认 30 秒）。
    #[allow(dead_code)] // 仅测试消费
    pub fn with_clock_skew(mut self, skew: Duration) -> Self {
        self.clock_skew = skew;
        self
    }

    /// 验证一个 capability token（13-04 §9.2 第 4 步）。`remote` 是连接的远端 EndpointId，
    /// `now_ms` 是当前毫秒时间戳（调用方传入，便于单测注入固定时间）。
    pub async fn verify(
        &self,
        token: &str,
        remote: EndpointId,
        now_ms: u64,
    ) -> Result<VerifiedCapability, SessionError> {
        // 1. 解包 token（格式/长度校验，T04）
        let decoded = decode_capability(token)?;
        // 2. payload → 生成的 DataCapabilityPayload（结构校验）
        let payload: DataCapabilityPayload = serde_json::from_slice(&decoded.payload_bytes)?;
        // 3. 查 kid → 公钥（miss 时 singleflight refresh + retry once）
        let public_key = self.lookup_key(payload.kid.as_str()).await?;
        // 4. 验签（签名输入 = CAPABILITY_DOMAIN + payload base64url 段，T04 的 signing_input）
        let signature = Signature::from_bytes(&decoded.signature);
        public_key.verify(&signing_input(&decoded.payload_segment), &signature)?;
        // 5. 语义校验（audience/runner/client endpoint/time/scope-job）
        self.check_semantics(&payload, remote, now_ms)?;
        // 6. 投影成数据面侧结构
        Ok(VerifiedCapability::from_payload(payload, remote))
    }

    /// 校验 payload 的语义字段（验收「wrong endpoint/job/time」）。验签已经证明 payload 没被
    /// 篡改，但这里仍逐字段核对——因为「签名有效」不等于「这份 capability 就是发给这台 runner、
    /// 这个 client、这个时间窗的」，签发错误（发错 runner）不能被验签兜住。
    fn check_semantics(
        &self,
        payload: &DataCapabilityPayload,
        remote: EndpointId,
        now_ms: u64,
    ) -> Result<(), SessionError> {
        // audience：必须是数据面。
        if payload.audience != "forge-data" {
            return Err(SessionError::new(
                DataErrorCode::CapabilityWrongAudience,
                format!("capability audience 不是 forge-data: {}", payload.audience),
            ));
        }
        // runner：这份 capability 必须发给本 runner（endpoint + id 双核对）。
        let runner_ep = EndpointId::from_str(payload.runner_endpoint_id.as_str()).map_err(|_| {
            SessionError::new(
                DataErrorCode::CapabilityMalformed,
                "capability runnerEndpointId 不是合法 hex",
            )
        })?;
        if runner_ep != self.endpoint_id {
            return Err(SessionError::new(
                DataErrorCode::CapabilityWrongRunner,
                "capability 目标 runner endpoint 与本 runner 不符",
            ));
        }
        if payload.runner_id.as_str() != self.runner_id {
            return Err(SessionError::new(
                DataErrorCode::CapabilityWrongRunner,
                "capability 目标 runner id 与本 runner 不符",
            ));
        }
        // client endpoint：连接对端必须是 capability 声明的那个 client。
        let client_ep = EndpointId::from_str(payload.client_endpoint_id.as_str()).map_err(|_| {
            SessionError::new(
                DataErrorCode::CapabilityMalformed,
                "capability clientEndpointId 不是合法 hex",
            )
        })?;
        if client_ep != remote {
            return Err(SessionError::new(
                DataErrorCode::CapabilityWrongClient,
                "capability client endpoint 与连接对端不符",
            ));
        }
        // 时间窗（验收「wrong time」，13-01 §十一第 6 条：`notBefore - skew <= now < expiresAt + skew`）。
        // 验证侧加 skew：容忍 runner 与 manager 的时钟偏差（早到 / 晚到各容忍一个 skew）。
        let skew_ms = self.clock_skew.as_millis() as u64;
        if now_ms.saturating_add(skew_ms) < payload.not_before {
            return Err(SessionError::new(
                DataErrorCode::CapabilityNotYetValid,
                "capability 尚未生效",
            ));
        }
        if now_ms >= payload.expires_at.saturating_add(skew_ms) {
            return Err(SessionError::new(
                DataErrorCode::CapabilityExpired,
                "capability 已过期",
            ));
        }
        // scope-job 一致性（验收「wrong job」，13-01 §4.6 的 superRefine 在 runner 侧复核）。
        match payload.scope {
            DataCapabilityPayloadScope::Workspace if payload.job_id.is_some() => {
                return Err(SessionError::new(
                    DataErrorCode::CapabilityWrongJob,
                    "workspace capability 不得携带 jobId",
                ));
            }
            DataCapabilityPayloadScope::Job if payload.job_id.is_none() => {
                return Err(SessionError::new(
                    DataErrorCode::CapabilityWrongJob,
                    "job capability 必须携带 jobId",
                ));
            }
            _ => {}
        }
        Ok(())
    }

    /// 查 kid → 公钥。miss 时 singleflight refresh 一次后重试（验收「unknown kid refresh 一次」），
    /// 仍 miss 返回 `CapabilityUnknownKey`。
    async fn lookup_key(&self, kid: &str) -> Result<EndpointId, SessionError> {
        if let Some(key) = self.keys.load().get(kid) {
            return Ok(*key);
        }
        let _guard = self.refresh_lock.lock().await;
        // 锁内重查：并发的另一个 verify 可能已经 refresh 过。
        if let Some(key) = self.keys.load().get(kid) {
            return Ok(*key);
        }
        self.refresh_parameters().await.map_err(|e| {
            SessionError::new(
                DataErrorCode::Internal,
                format!("刷新 capability 公钥失败: {e:#}"),
            )
        })?;
        self.keys
            .load()
            .get(kid)
            .copied()
            .ok_or_else(|| {
                SessionError::new(
                    DataErrorCode::CapabilityUnknownKey,
                    format!("capability key id 未知: {kid}"),
                )
            })
    }

    /// 从 Manager 拉最新 network parameters，整表替换公钥集合。失败保留旧 keys（13-04 §12.1
    /// 「失败保留旧 keys/relays」——`store` 只发生在成功之后）。
    pub async fn refresh_parameters(&self) -> Result<NetworkParametersResponse> {
        let parameters = self
            .mgr
            .runner_network_parameters(&self.runner_token)
            .await
            .context("请求 network-parameters 失败")?;
        let mut keys = HashMap::new();
        for k in &parameters.capability_keys {
            let public_key = PublicKey::from_str(k.public_key.as_str()).with_context(|| {
                format!("network parameters 里 capability 公钥不是合法 hex: kid={}", k.kid.as_str())
            })?;
            keys.insert(k.kid.as_str().to_string(), public_key);
        }
        self.keys.store(Arc::new(keys));
        self.last_refresh_ms.store(now_millis(), Ordering::Relaxed);
        Ok(parameters)
    }
}

impl VerifiedCapability {
    /// 授权一个 operation：先检查到期（session 到期 = capability 到期），再检查 operation 在
    /// 授权范围内。纯逻辑（不依赖 Connection），便于单测「wrong op」「session 到期」两条验收。
    pub fn authorizes(&self, op: DataOperation, now_ms: u64) -> Result<(), SessionError> {
        if now_ms >= self.expires_at {
            return Err(SessionError::new(
                DataErrorCode::CapabilityExpired,
                "session 已到期",
            ));
        }
        if !self.operations.contains(&op) {
            return Err(SessionError::new(
                DataErrorCode::OperationForbidden,
                format!("operation 不在 capability 授权范围: {op:?}"),
            ));
        }
        Ok(())
    }

    fn from_payload(payload: DataCapabilityPayload, remote: EndpointId) -> Self {
        let operations = payload
            .operations
            .iter()
            .map(to_data_operation)
            .collect();
        Self {
            capability_id: payload.capability_id.as_str().to_string(),
            scope: payload.scope,
            client_endpoint_id: remote,
            project_id: payload.project_id.as_str().to_string(),
            project: payload.project.as_str().to_string(),
            workspace_tag: payload.workspace_tag.map(|w| w.as_str().to_string()),
            job_id: payload.job_id.map(|j| j.as_str().to_string()),
            operations,
            limits: CapabilityLimits {
                max_concurrent_streams: payload.limits.max_concurrent_streams.get() as u32,
                max_bulk_streams: payload.limits.max_bulk_streams.get() as u32,
                max_request_bytes: payload.limits.max_request_bytes,
            },
            expires_at: payload.expires_at,
        }
    }
}

/// 生成的 operation 枚举（控制面 zod `DATA_OPERATIONS` 的 typify 镜像）→ 数据面手写 `DataOperation`。
/// 两侧都是 13 个变体、wire 字符串逐字一致；穷尽 match（无 `_ =>`）兜底：任一侧加/删 operation
/// 都会编译错误强制同步，跟 `data_plane.rs` 里 `code_str` 的兜底同一个理由。
fn to_data_operation(op: &DataCapabilityPayloadOperationsItem) -> DataOperation {
    match op {
        DataCapabilityPayloadOperationsItem::SyncWorkspaceInit => DataOperation::SyncWorkspaceInit,
        DataCapabilityPayloadOperationsItem::SyncManifestVersion => DataOperation::SyncManifestVersion,
        DataCapabilityPayloadOperationsItem::SyncManifest => DataOperation::SyncManifest,
        DataCapabilityPayloadOperationsItem::SyncChangeset => DataOperation::SyncChangeset,
        DataCapabilityPayloadOperationsItem::SyncFull => DataOperation::SyncFull,
        DataCapabilityPayloadOperationsItem::GitRefs => DataOperation::GitRefs,
        DataCapabilityPayloadOperationsItem::GitBundle => DataOperation::GitBundle,
        DataCapabilityPayloadOperationsItem::GitBase => DataOperation::GitBase,
        DataCapabilityPayloadOperationsItem::WorkspaceReserve => DataOperation::WorkspaceReserve,
        DataCapabilityPayloadOperationsItem::JobLogs => DataOperation::JobLogs,
        DataCapabilityPayloadOperationsItem::JobArtifact => DataOperation::JobArtifact,
        DataCapabilityPayloadOperationsItem::JobSyncFiles => DataOperation::JobSyncFiles,
        DataCapabilityPayloadOperationsItem::ProxyTcp => DataOperation::ProxyTcp,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;
    use serde_json::{Value, json};

    fn make_endpoint() -> (EndpointId, String) {
        let id = SecretKey::generate().public();
        let hex = id.to_string();
        (id, hex)
    }

    fn verifier_with_addr(
        base_url: String,
        runner_id: &str,
        endpoint_id: EndpointId,
    ) -> CapabilityVerifier {
        CapabilityVerifier::new(
            Arc::new(ManagerClient::new(base_url)),
            Arc::new("test-token".to_string()),
            runner_id.to_string(),
            endpoint_id,
        )
    }

    fn verifier(runner_id: &str, endpoint_id: EndpointId) -> CapabilityVerifier {
        // 端口 1 几乎总是关闭，纯逻辑测试不触网。
        verifier_with_addr("http://127.0.0.1:1".to_string(), runner_id, endpoint_id)
    }

    fn merge(base: &mut Value, overrides: Value) {
        if let (Value::Object(base), Value::Object(over)) = (base, overrides) {
            for (k, v) in over {
                base.insert(k, v);
            }
        }
    }

    /// 构造一个合法的 job capability payload，字段可被 `overrides` 覆盖（测错误分支时只改一个字段）。
    fn payload(client_hex: &str, runner_id: &str, runner_hex: &str, overrides: Value) -> DataCapabilityPayload {
        let mut v = json!({
            "version": 1,
            "capabilityId": "cap_0123456789ab",
            "kid": "cap-key-0000000000000001",
            "issuer": "forge-manager",
            "audience": "forge-data",
            "scope": "job",
            "projectId": "prj_test000001",
            "clientEndpointId": client_hex,
            "runnerId": runner_id,
            "runnerEndpointId": runner_hex,
            "project": "proj",
            "workspaceTag": null,
            "jobId": "job_test000001",
            "operations": ["job.logs"],
            "limits": {"maxConcurrentStreams": 8, "maxBulkStreams": 4, "maxRequestBytes": 1024},
            "notBefore": 0,
            "expiresAt": 9_999_999_999_999_u64
        });
        merge(&mut v, overrides);
        serde_json::from_value(v).expect("payload 应该是合法 JSON")
    }

    #[test]
    fn check_semantics_拒绝_wrong_audience() {
        let (runner_ep, runner_hex) = make_endpoint();
        let (client_ep, client_hex) = make_endpoint();
        let v = verifier("run_x", runner_ep);
        let p = payload(&client_hex, "run_x", &runner_hex, json!({"audience": "forge-ws"}));
        let err = v.check_semantics(&p, client_ep, 500).unwrap_err();
        assert!(matches!(err.0.code, DataErrorCode::CapabilityWrongAudience));
    }

    #[test]
    fn check_semantics_拒绝_wrong_runner_endpoint() {
        let (runner_ep, _runner_hex) = make_endpoint();
        let (other_ep, other_hex) = make_endpoint();
        let (client_ep, client_hex) = make_endpoint();
        let v = verifier("run_x", runner_ep);
        // runnerEndpointId 指向别的 runner 的 endpoint。
        let p = payload(&client_hex, "run_x", &other_hex, json!({}));
        let err = v.check_semantics(&p, client_ep, 500).unwrap_err();
        assert!(matches!(err.0.code, DataErrorCode::CapabilityWrongRunner));
        let _ = other_ep;
    }

    #[test]
    fn check_semantics_拒绝_wrong_runner_id() {
        let (runner_ep, runner_hex) = make_endpoint();
        let (client_ep, client_hex) = make_endpoint();
        let v = verifier("run_x", runner_ep);
        let p = payload(&client_hex, "run_y", &runner_hex, json!({}));
        let err = v.check_semantics(&p, client_ep, 500).unwrap_err();
        assert!(matches!(err.0.code, DataErrorCode::CapabilityWrongRunner));
    }

    #[test]
    fn check_semantics_拒绝_wrong_client_endpoint() {
        let (runner_ep, runner_hex) = make_endpoint();
        let (_client_ep, client_hex) = make_endpoint();
        let (other_ep, _) = make_endpoint();
        let v = verifier("run_x", runner_ep);
        let p = payload(&client_hex, "run_x", &runner_hex, json!({}));
        // 连接对端是 other_ep，不是 capability 声明的 client_ep。
        let err = v.check_semantics(&p, other_ep, 500).unwrap_err();
        assert!(matches!(err.0.code, DataErrorCode::CapabilityWrongClient));
    }

    #[test]
    fn check_semantics_拒绝_not_yet_valid() {
        let (runner_ep, runner_hex) = make_endpoint();
        let (client_ep, client_hex) = make_endpoint();
        // skew=0 隔离时钟偏差，专测「早到」本身（now 早于 notBefore）。
        let v = verifier("run_x", runner_ep).with_clock_skew(Duration::ZERO);
        let p = payload(&client_hex, "run_x", &runner_hex, json!({"notBefore": 1000}));
        let err = v.check_semantics(&p, client_ep, 500).unwrap_err();
        assert!(matches!(err.0.code, DataErrorCode::CapabilityNotYetValid));
    }

    #[test]
    fn check_semantics_拒绝_expired() {
        let (runner_ep, runner_hex) = make_endpoint();
        let (client_ep, client_hex) = make_endpoint();
        // skew=0 隔离时钟偏差，专测「晚到」本身（now 已过 expiresAt）。
        let v = verifier("run_x", runner_ep).with_clock_skew(Duration::ZERO);
        let p = payload(&client_hex, "run_x", &runner_hex, json!({"expiresAt": 1000}));
        let err = v.check_semantics(&p, client_ep, 1000).unwrap_err();
        assert!(matches!(err.0.code, DataErrorCode::CapabilityExpired));
    }

    #[test]
    fn check_semantics_容忍_skew_内_早到_晚到() {
        let (runner_ep, runner_hex) = make_endpoint();
        let (client_ep, client_hex) = make_endpoint();
        // 默认 skew 30s（30000ms）。notBefore=40000、expiresAt=200000。
        let v = verifier("run_x", runner_ep);
        let p = payload(
            &client_hex,
            "run_x",
            &runner_hex,
            json!({"notBefore": 40000, "expiresAt": 200000}),
        );
        // 早到但 skew 内：now=15000 >= notBefore - skew(10000)。
        v.check_semantics(&p, client_ep, 15000).expect("早到但 skew 内应通过");
        // 晚到但 skew 内：now=210000 < expiresAt + skew(230000)。
        v.check_semantics(&p, client_ep, 210000).expect("晚到但 skew 内应通过");
    }

    #[test]
    fn check_semantics_拒绝_workspace_带_job_id() {
        let (runner_ep, runner_hex) = make_endpoint();
        let (client_ep, client_hex) = make_endpoint();
        let v = verifier("run_x", runner_ep);
        // workspace scope 但带 jobId → wrong job。
        let p = payload(&client_hex, "run_x", &runner_hex, json!({"scope": "workspace", "jobId": "job_x"}));
        let err = v.check_semantics(&p, client_ep, 500).unwrap_err();
        assert!(matches!(err.0.code, DataErrorCode::CapabilityWrongJob));
    }

    #[test]
    fn check_semantics_拒绝_job_缺_job_id() {
        let (runner_ep, runner_hex) = make_endpoint();
        let (client_ep, client_hex) = make_endpoint();
        let v = verifier("run_x", runner_ep);
        let p = payload(&client_hex, "run_x", &runner_hex, json!({"scope": "job", "jobId": null}));
        let err = v.check_semantics(&p, client_ep, 500).unwrap_err();
        assert!(matches!(err.0.code, DataErrorCode::CapabilityWrongJob));
    }

    #[test]
    fn check_semantics_通过_合法_job_capability() {
        let (runner_ep, runner_hex) = make_endpoint();
        let (client_ep, client_hex) = make_endpoint();
        let v = verifier("run_x", runner_ep);
        let p = payload(&client_hex, "run_x", &runner_hex, json!({}));
        v.check_semantics(&p, client_ep, 500).expect("合法 capability 应通过");
    }

    #[test]
    fn authorizes_拒绝_wrong_op() {
        let cap = VerifiedCapability {
            capability_id: "cap_x".into(),
            scope: DataCapabilityPayloadScope::Job,
            client_endpoint_id: SecretKey::generate().public(),
            project_id: "prj_test000001".into(),
            workspace_tag: None,
            project: "proj".into(),
            job_id: Some("job_x".into()),
            operations: vec![DataOperation::JobLogs],
            limits: CapabilityLimits { max_concurrent_streams: 8, max_bulk_streams: 4, max_request_bytes: 1024 },
            expires_at: 10_000,
        };
        let err = cap.authorizes(DataOperation::SyncFull, 5_000).unwrap_err();
        assert!(matches!(err.0.code, DataErrorCode::OperationForbidden));
    }

    #[test]
    fn authorizes_拒绝_到期() {
        let cap = VerifiedCapability {
            capability_id: "cap_x".into(),
            scope: DataCapabilityPayloadScope::Job,
            client_endpoint_id: SecretKey::generate().public(),
            project_id: "prj_test000001".into(),
            workspace_tag: None,
            project: "proj".into(),
            job_id: Some("job_x".into()),
            operations: vec![DataOperation::JobLogs],
            limits: CapabilityLimits { max_concurrent_streams: 8, max_bulk_streams: 4, max_request_bytes: 1024 },
            expires_at: 1_000,
        };
        let err = cap.authorizes(DataOperation::JobLogs, 1_000).unwrap_err();
        assert!(matches!(err.0.code, DataErrorCode::CapabilityExpired));
    }

    #[test]
    fn authorizes_通过_合法_op() {
        let cap = VerifiedCapability {
            capability_id: "cap_x".into(),
            scope: DataCapabilityPayloadScope::Job,
            client_endpoint_id: SecretKey::generate().public(),
            project_id: "prj_test000001".into(),
            workspace_tag: None,
            project: "proj".into(),
            job_id: Some("job_x".into()),
            operations: vec![DataOperation::JobLogs, DataOperation::SyncChangeset],
            limits: CapabilityLimits { max_concurrent_streams: 8, max_bulk_streams: 4, max_request_bytes: 1024 },
            expires_at: 10_000,
        };
        cap.authorizes(DataOperation::JobLogs, 5_000).expect("授权范围内应通过");
    }

    #[test]
    fn to_data_operation_全量转换_13变体() {
        use DataCapabilityPayloadOperationsItem as Item;
        let pairs = [
            (Item::SyncWorkspaceInit, DataOperation::SyncWorkspaceInit),
            (Item::SyncManifestVersion, DataOperation::SyncManifestVersion),
            (Item::SyncManifest, DataOperation::SyncManifest),
            (Item::SyncChangeset, DataOperation::SyncChangeset),
            (Item::SyncFull, DataOperation::SyncFull),
            (Item::GitRefs, DataOperation::GitRefs),
            (Item::GitBundle, DataOperation::GitBundle),
            (Item::GitBase, DataOperation::GitBase),
            (Item::WorkspaceReserve, DataOperation::WorkspaceReserve),
            (Item::JobLogs, DataOperation::JobLogs),
            (Item::JobArtifact, DataOperation::JobArtifact),
            (Item::JobSyncFiles, DataOperation::JobSyncFiles),
            (Item::ProxyTcp, DataOperation::ProxyTcp),
        ];
        for (item, expected) in pairs {
            assert_eq!(to_data_operation(&item), expected, "operation 转换应一一对应");
        }
    }

    #[tokio::test]
    async fn lookup_key_unknown_kid_refreshes_once_then_returns_unknown_key() {
        use axum::{Router, routing::get};

        // mock manager：GET network-parameters 返回含 kid="cap-key-...0001" 的 capabilityKeys。
        let (_, key_hex) = make_endpoint();
        let response = json!({
            "dataPlaneWireVersion": 1,
            "alpn": "forge/data/1",
            "relayUrls": ["http://relay.invalid"],
            "capabilityKeys": [
                {"kid": "cap-key-0000000000000001", "publicKey": key_hex, "notBefore": 0, "notAfter": null}
            ],
            "endpointAddressTtlSeconds": 300
        });
        let app = Router::new().route(
            "/v1/runners/me/network-parameters",
            get(move || {
                let response = response.clone();
                async move { axum::Json(response) }
            }),
        );
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let _handle = tokio::spawn(async move { axum::serve(listener, app).await.ok(); });

        let (runner_ep, _) = make_endpoint();
        let v = verifier_with_addr(format!("http://{addr}"), "run_x", runner_ep);

        // 未知 kid（不在 mock 返回的 capabilityKeys 里）：miss → refresh → retry → still miss。
        let err = v.lookup_key("cap-key-0000000000000002").await.unwrap_err();
        assert!(
            matches!(err.0.code, DataErrorCode::CapabilityUnknownKey),
            "refresh 后仍 miss 应返回 CapabilityUnknownKey，实际 {:?}",
            err.0.code
        );
    }

    #[tokio::test]
    async fn verify_end_to_end_valid_token_returns_verified_capability() {
        use axum::{Router, routing::get};
        use base64::Engine;
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use forge_proto::capability::signing_input;

        // manager capability 私钥（钉死「真实签名 → verify 通过」的正向链路，非固定 fixture）。
        let cap_sk = SecretKey::generate();
        let cap_pk_hex = cap_sk.public().to_string();

        let (runner_ep, runner_hex) = make_endpoint();
        let (client_ep, client_hex) = make_endpoint();
        let payload_json = json!({
            "version": 1,
            "capabilityId": "cap_0123456789ab",
            "kid": "cap-key-0000000000000001",
            "issuer": "forge-manager",
            "audience": "forge-data",
            "scope": "job",
            "projectId": "prj_test000001",
            "workspaceTag": null,
            "clientEndpointId": client_hex,
            "runnerId": "run_x",
            "runnerEndpointId": runner_hex,
            "project": "proj",
            "jobId": "job_test000001",
            "operations": ["job.logs", "sync.changeset"],
            "limits": {"maxConcurrentStreams": 8, "maxBulkStreams": 4, "maxRequestBytes": 1024},
            "notBefore": 0,
            "expiresAt": 9_999_999_999_999_u64
        });
        let payload_bytes = serde_json::to_vec(&payload_json).unwrap();
        let payload_segment = URL_SAFE_NO_PAD.encode(&payload_bytes);
        let signature = cap_sk.sign(&signing_input(&payload_segment));
        let signature_segment = URL_SAFE_NO_PAD.encode(signature.to_bytes());
        let token = format!("fgc1.{payload_segment}.{signature_segment}");

        // mock manager：返回含该 kid 的 capabilityKeys。
        let response = json!({
            "dataPlaneWireVersion": 1,
            "alpn": "forge/data/1",
            "relayUrls": ["http://relay.invalid"],
            "capabilityKeys": [
                {"kid": "cap-key-0000000000000001", "publicKey": cap_pk_hex, "notBefore": 0, "notAfter": null}
            ],
            "endpointAddressTtlSeconds": 300
        });
        let app = Router::new().route(
            "/v1/runners/me/network-parameters",
            get(move || {
                let response = response.clone();
                async move { axum::Json(response) }
            }),
        );
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let _handle = tokio::spawn(async move { axum::serve(listener, app).await.ok(); });

        let v = verifier_with_addr(format!("http://{addr}"), "run_x", runner_ep);

        // decode → 验签 → 语义 → 投影，一条龙正向链路。
        let verified = v.verify(&token, client_ep, 5_000).await.expect("合法 token 应通过");
        assert_eq!(verified.job_id.as_deref(), Some("job_test000001"));
        assert!(verified.operations.contains(&DataOperation::JobLogs));
        assert!(verified.operations.contains(&DataOperation::SyncChangeset));
        assert_eq!(verified.scope, DataCapabilityPayloadScope::Job);
    }
}
