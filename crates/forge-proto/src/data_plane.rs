//! Iroh 数据面的 Rust 类型（13-01 §七/§八/§十）。
//!
//! 这些是**手写**类型，不是 zod/typify 生成的——跟 `relay_protocol.rs` 同一个理由：数据面
//! framing 是自定义协议（Session 控制帧 + operation stream header + 错误码），不是 JSON REST
//! 端点，不适合套「zod → JSON Schema → typify」生成链。`DataOperation` 的 13 个 operation 名
//! 与控制面 zod 的 `DATA_OPERATIONS`（`manager/schema/network.ts`）逐字一致——**两侧各自独立
//! 维护，改一个必须同步另一个**（这是手写协议的固有漂移面，靠两端契约 fixture 与将来的 verifier
//! 交叉测试兜底，不是靠同一份生成物）。
//!
//! 所有控制 header 一律 camelCase 到 wire（全局冻结约定，见 `manager/schema/common.ts`）。

pub use crate::control_protocol::DATA_PLANE_WIRE_VERSION;

use serde::{Deserialize, Deserializer, Serialize};

/// ALPN 标识：client↔runner 的 Iroh 连接用这个 ALPN 协商数据面（13-01 §7.1）。不使用 0-RTT。
pub const FORGE_DATA_ALPN: &[u8] = b"forge/data/1";

/// 数据面 operation（13-01 §4.5）。wire 上是点分/横线字符串（`sync.workspace-init` 等），
/// Rust 变体名不能带点/横线，逐一手写 `rename`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DataOperation {
    #[serde(rename = "sync.workspace-init")]
    SyncWorkspaceInit,
    #[serde(rename = "sync.manifest-version")]
    SyncManifestVersion,
    #[serde(rename = "sync.manifest")]
    SyncManifest,
    #[serde(rename = "sync.changeset")]
    SyncChangeset,
    #[serde(rename = "sync.full")]
    SyncFull,
    #[serde(rename = "git.refs")]
    GitRefs,
    #[serde(rename = "git.bundle")]
    GitBundle,
    #[serde(rename = "git.base")]
    GitBase,
    #[serde(rename = "workspace.reserve")]
    WorkspaceReserve,
    #[serde(rename = "job.logs")]
    JobLogs,
    #[serde(rename = "job.artifact")]
    JobArtifact,
    #[serde(rename = "job.sync-files")]
    JobSyncFiles,
    #[serde(rename = "proxy.tcp")]
    ProxyTcp,
}

/// 数据面并发限制（13-01 §4.6 的 `capabilityLimits`，手写 Rust 镜像，与控制面 zod 逐字一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityLimits {
    pub max_concurrent_streams: u32,
    pub max_bulk_streams: u32,
    pub max_request_bytes: u64,
}

/// client → runner 的 Session 控制帧（13-01 §7.3）。第一个 client-initiated bidi stream 必须是
/// control stream，首帧是 `SessionOpen`。
///
/// 内部 tagged（`type` 字段判别变体），变体名与字段名都 camelCase 到 wire（`rename_all_fields`
/// 是 serde 1.0.136+ 的字段级 rename，13-01 §7.3 的 snippet 只写了 `rename_all`——那只重命名
/// 变体名、不重命名字段，会让 `wire_version` 以 snake_case 上线，违反全局 camelCase 约定，这里
/// 补上 `rename_all_fields` 对齐意图）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum ClientControlFrame {
    SessionOpen {
        wire_version: u16,
        capability: String,
        client_nonce: String,
    },
    SessionRenew {
        capability: String,
    },
    SessionClose {
        reason: String,
    },
}

/// runner → client 的 Session 控制帧（13-01 §7.3）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum RunnerControlFrame {
    SessionAccepted {
        session_id: String,
        expires_at: u64,
        accepted_operations: Vec<DataOperation>,
        limits: CapabilityLimits,
    },
    SessionRenewed {
        expires_at: u64,
    },
    SessionRejected {
        code: DataErrorCode,
        message: String,
        retryable: bool,
    },
    SessionClosing {
        code: DataErrorCode,
        message: String,
    },
}

/// 响应状态。⚠️ 13-01 §7.4 的 `DataResponseHeader` 引用了 `ResponseStatus` 但没定义它（只有
/// `ResponseMode` 有定义）——文档缺口。按「status=error ⇒ code/message 非空」这条条件反向推断，
/// 成功值取 `ok`（与 healthz 的 `status=ok` 同一约定）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResponseStatus {
    #[serde(rename = "ok")]
    Ok,
    #[serde(rename = "error")]
    Error,
}

/// 响应体模式（13-01 §7.4）。决定 header 之后 body 的形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ResponseMode {
    /// body_length 必填，随后固定字节数。
    Fixed,
    /// 随后重复 JSON frame，直到 StreamEnd。
    Framed,
    /// 随后透明双向字节直到 FIN/reset。
    Duplex,
}

/// operation stream 的请求 header（13-01 §7.4）。严格 DTO：`deny_unknown_fields` 拒绝未知字段。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DataRequestHeader {
    pub wire_version: u16,
    pub request_id: String,
    pub operation: DataOperation,
    pub body_length: u64,
    pub metadata: serde_json::Value,
}

impl DataRequestHeader {
    /// 校验 header 自身：wire version 必须等于 **session 协商版本**（13-01 §7.4「header wire
    /// version 不等于 session version ⇒ stream 级拒绝」）。`expected_wire_version` 由调用方
    /// 从 session 传入——T03 阶段没有 session，用全局常量兜底；T13 建立 session registry 后，
    /// 基准改成 session 建立时协商定的版本（13-07 T13 钩子），不再是全局常量。
    pub fn validate(&self, expected_wire_version: u16) -> Result<(), DataPlaneError> {
        if self.wire_version != expected_wire_version {
            return Err(DataPlaneError::new(
                DataErrorCode::ProtocolVersion,
                format!(
                    "wire_version {} 不等于 session 协商版本 {}",
                    self.wire_version, expected_wire_version
                ),
            ));
        }
        Ok(())
    }
}

/// operation stream 的响应 header（13-01 §7.4）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DataResponseHeader {
    pub request_id: String,
    pub status: ResponseStatus,
    pub mode: ResponseMode,
    pub body_length: Option<u64>,
    pub code: Option<DataErrorCode>,
    pub message: Option<String>,
    pub metadata: serde_json::Value,
}

impl DataResponseHeader {
    /// 校验 header 的条件语义（13-01 §7.4）：
    /// - `Fixed` ⇒ bodyLength != null；
    /// - `Framed`/`Duplex` ⇒ bodyLength == null；
    /// - `status=error` ⇒ code/message 非空（且不再发送业务 body）。
    pub fn validate(&self) -> Result<(), DataPlaneError> {
        match self.mode {
            ResponseMode::Fixed => {
                if self.body_length.is_none() {
                    return Err(DataPlaneError::new(
                        DataErrorCode::InvalidFrame,
                        "Fixed 模式必须带 bodyLength",
                    ));
                }
            }
            ResponseMode::Framed | ResponseMode::Duplex => {
                if self.body_length.is_some() {
                    return Err(DataPlaneError::new(
                        DataErrorCode::InvalidFrame,
                        "Framed/Duplex 模式 bodyLength 必须为 null",
                    ));
                }
            }
        }
        if self.status == ResponseStatus::Error && (self.code.is_none() || self.message.is_none()) {
            return Err(DataPlaneError::new(
                DataErrorCode::InvalidFrame,
                "status=error 必须带 code 和 message",
            ));
        }
        Ok(())
    }
}

/// 日志流帧（13-01 §8.1）。`job.logs` 的 Framed 响应逐帧发这个。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum LogStreamFrame {
    Log {
        seq: u64,
        line: String,
    },
    Done {
        final_seq: u64,
    },
    Warning {
        code: String,
        message: String,
    },
    /// 静默期保活帧：无 payload。runner 在 job.logs 的 broadcast 静默超过一个心跳间隔时发出，
    /// 防止连接级 QUIC idle timeout（30s，gradle 编译等无输出阶段会触发）断掉这条长连接。
    /// client 侧 `request_framed_logs` 收到后直接跳过、不进 `LogSink`——它是传输层细节，
    /// 不是日志内容。
    Heartbeat,
}

/// 数据面错误码（13-01 §十）。Iroh stream 内错误，不复用 HTTP status。SCREAMING_SNAKE_CASE
/// 到 wire（`PROTOCOL_VERSION` 等）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum DataErrorCode {
    ProtocolVersion,
    InvalidFrame,
    InvalidMetadata,
    BodyTooLarge,
    CapabilityMalformed,
    CapabilityBadSignature,
    CapabilityUnknownKey,
    CapabilityNotYetValid,
    CapabilityExpired,
    CapabilityWrongAudience,
    CapabilityWrongClient,
    CapabilityWrongRunner,
    CapabilityWrongJob,
    OperationForbidden,
    StreamLimit,
    DuplicateRequestId,
    WorkspaceReserved,
    WorkspaceLocked,
    RulesMismatch,
    NoWorkspace,
    VersionMismatch,
    HashMismatch,
    DiskFull,
    VersionMoved,
    AlreadyReserved,
    NeedObjects,
    CheckoutConflict,
    NonGitWorkspace,
    BundleInvalid,
    ArtifactGone,
    JobUnknown,
    TargetConnectFailed,
    Internal,
    /// 未知/未来的 code：保存原始字符串，避免兼容降级时丢掉诊断信息。
    ///
    /// 兼容边界：这个兜底只保护已经升级到含此变体的 client；当前仍在运行的旧 client
    /// 遇到未来 code 仍会反序列化失败。发布顺序必须是：先铺开含 Unknown 的版本，之后
    /// 才能新增任何 DataErrorCode。
    #[serde(untagged)]
    Unknown(String),
}

impl<'de> Deserialize<'de> for DataErrorCode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Ok(match raw.as_str() {
            "PROTOCOL_VERSION" => Self::ProtocolVersion,
            "INVALID_FRAME" => Self::InvalidFrame,
            "INVALID_METADATA" => Self::InvalidMetadata,
            "BODY_TOO_LARGE" => Self::BodyTooLarge,
            "CAPABILITY_MALFORMED" => Self::CapabilityMalformed,
            "CAPABILITY_BAD_SIGNATURE" => Self::CapabilityBadSignature,
            "CAPABILITY_UNKNOWN_KEY" => Self::CapabilityUnknownKey,
            "CAPABILITY_NOT_YET_VALID" => Self::CapabilityNotYetValid,
            "CAPABILITY_EXPIRED" => Self::CapabilityExpired,
            "CAPABILITY_WRONG_AUDIENCE" => Self::CapabilityWrongAudience,
            "CAPABILITY_WRONG_CLIENT" => Self::CapabilityWrongClient,
            "CAPABILITY_WRONG_RUNNER" => Self::CapabilityWrongRunner,
            "CAPABILITY_WRONG_JOB" => Self::CapabilityWrongJob,
            "OPERATION_FORBIDDEN" => Self::OperationForbidden,
            "STREAM_LIMIT" => Self::StreamLimit,
            "DUPLICATE_REQUEST_ID" => Self::DuplicateRequestId,
            "WORKSPACE_RESERVED" => Self::WorkspaceReserved,
            "WORKSPACE_LOCKED" => Self::WorkspaceLocked,
            "RULES_MISMATCH" => Self::RulesMismatch,
            "NO_WORKSPACE" => Self::NoWorkspace,
            "VERSION_MISMATCH" => Self::VersionMismatch,
            "HASH_MISMATCH" => Self::HashMismatch,
            "DISK_FULL" => Self::DiskFull,
            "VERSION_MOVED" => Self::VersionMoved,
            "ALREADY_RESERVED" => Self::AlreadyReserved,
            "NEED_OBJECTS" => Self::NeedObjects,
            "CHECKOUT_CONFLICT" => Self::CheckoutConflict,
            "NON_GIT_WORKSPACE" => Self::NonGitWorkspace,
            "BUNDLE_INVALID" => Self::BundleInvalid,
            "ARTIFACT_GONE" => Self::ArtifactGone,
            "JOB_UNKNOWN" => Self::JobUnknown,
            "TARGET_CONNECT_FAILED" => Self::TargetConnectFailed,
            "INTERNAL" => Self::Internal,
            _ => Self::Unknown(raw),
        })
    }
}

/// 数据面错误（13-01 §十）。重试性随 response header 明确返回，不靠猜。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataPlaneError {
    pub code: DataErrorCode,
    pub message: String,
    pub retryable: bool,
}

impl DataPlaneError {
    pub fn new(code: DataErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retryable: false,
        }
    }

    pub fn retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }
}

impl std::fmt::Display for DataPlaneError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", code_str(&self.code), self.message)
    }
}

impl std::error::Error for DataPlaneError {}

/// 错误码的 wire 字符串（与 `#[serde(rename_all = "SCREAMING_SNAKE_CASE")]` 逐字一致），仅用于
/// `Display`（日志/诊断）。这确实是 serde rename 之外手写的第二份映射——靠「穷尽 match（无 `_ =>`）」
/// 兜底：加/删 variant 会编译错误强制补分支，不会静默漂移；且它不碰 wire 协议（wire 由 serde derive 负责）。
fn code_str(code: &DataErrorCode) -> &str {
    match code {
        DataErrorCode::ProtocolVersion => "PROTOCOL_VERSION",
        DataErrorCode::InvalidFrame => "INVALID_FRAME",
        DataErrorCode::InvalidMetadata => "INVALID_METADATA",
        DataErrorCode::BodyTooLarge => "BODY_TOO_LARGE",
        DataErrorCode::CapabilityMalformed => "CAPABILITY_MALFORMED",
        DataErrorCode::CapabilityBadSignature => "CAPABILITY_BAD_SIGNATURE",
        DataErrorCode::CapabilityUnknownKey => "CAPABILITY_UNKNOWN_KEY",
        DataErrorCode::CapabilityNotYetValid => "CAPABILITY_NOT_YET_VALID",
        DataErrorCode::CapabilityExpired => "CAPABILITY_EXPIRED",
        DataErrorCode::CapabilityWrongAudience => "CAPABILITY_WRONG_AUDIENCE",
        DataErrorCode::CapabilityWrongClient => "CAPABILITY_WRONG_CLIENT",
        DataErrorCode::CapabilityWrongRunner => "CAPABILITY_WRONG_RUNNER",
        DataErrorCode::CapabilityWrongJob => "CAPABILITY_WRONG_JOB",
        DataErrorCode::OperationForbidden => "OPERATION_FORBIDDEN",
        DataErrorCode::StreamLimit => "STREAM_LIMIT",
        DataErrorCode::DuplicateRequestId => "DUPLICATE_REQUEST_ID",
        DataErrorCode::WorkspaceReserved => "WORKSPACE_RESERVED",
        DataErrorCode::WorkspaceLocked => "WORKSPACE_LOCKED",
        DataErrorCode::RulesMismatch => "RULES_MISMATCH",
        DataErrorCode::NoWorkspace => "NO_WORKSPACE",
        DataErrorCode::VersionMismatch => "VERSION_MISMATCH",
        DataErrorCode::HashMismatch => "HASH_MISMATCH",
        DataErrorCode::DiskFull => "DISK_FULL",
        DataErrorCode::VersionMoved => "VERSION_MOVED",
        DataErrorCode::AlreadyReserved => "ALREADY_RESERVED",
        DataErrorCode::NeedObjects => "NEED_OBJECTS",
        DataErrorCode::CheckoutConflict => "CHECKOUT_CONFLICT",
        DataErrorCode::NonGitWorkspace => "NON_GIT_WORKSPACE",
        DataErrorCode::BundleInvalid => "BUNDLE_INVALID",
        DataErrorCode::ArtifactGone => "ARTIFACT_GONE",
        DataErrorCode::JobUnknown => "JOB_UNKNOWN",
        DataErrorCode::TargetConnectFailed => "TARGET_CONNECT_FAILED",
        DataErrorCode::Internal => "INTERNAL",
        DataErrorCode::Unknown(raw) => raw,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_operation_往返_点分字符串() {
        // wire 上是点分字符串，Rust 变体是 PascalCase——必须逐字对应。
        let json = serde_json::to_string(&DataOperation::SyncWorkspaceInit).unwrap();
        assert_eq!(json, "\"sync.workspace-init\"");
        let op: DataOperation = serde_json::from_str("\"sync.workspace-init\"").unwrap();
        assert_eq!(op, DataOperation::SyncWorkspaceInit);
        let op: DataOperation = serde_json::from_str("\"proxy.tcp\"").unwrap();
        assert_eq!(op, DataOperation::ProxyTcp);
    }

    #[test]
    fn 未知_operation_反序列化失败() {
        // 反证：撤销这个 enum 的变体（或把它退化成 String），这条就会变成 Ok。
        let r: Result<DataOperation, _> = serde_json::from_str("\"sync.nonexistent\"");
        assert!(r.is_err(), "未知 operation 应反序列化失败");
    }

    #[test]
    fn client_control_frame_内部_tag_字段_camel_case() {
        let frame = ClientControlFrame::SessionOpen {
            wire_version: 1,
            capability: "fgc1.x.y".into(),
            client_nonce: "nonce".into(),
        };
        let json = serde_json::to_string(&frame).unwrap();
        // 内部 tag：type=sessionOpen，字段 camelCase（wireVersion/clientNonce）。
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["type"], "sessionOpen");
        assert_eq!(v["wireVersion"], 1);
        assert_eq!(v["clientNonce"], "nonce");
        // 往返
        let back: ClientControlFrame = serde_json::from_str(&json).unwrap();
        assert_eq!(back, frame);
    }

    #[test]
    fn runner_control_frame_内部_tag_字段_camel_case() {
        let frame = RunnerControlFrame::SessionAccepted {
            session_id: "ses_x".into(),
            expires_at: 123,
            accepted_operations: vec![DataOperation::JobLogs],
            limits: CapabilityLimits {
                max_concurrent_streams: 64,
                max_bulk_streams: 8,
                max_request_bytes: 1024,
            },
        };
        let json = serde_json::to_string(&frame).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["type"], "sessionAccepted");
        assert_eq!(v["sessionId"], "ses_x");
        assert_eq!(v["acceptedOperations"][0], "job.logs");
        assert_eq!(v["limits"]["maxConcurrentStreams"], 64);
    }

    #[test]
    fn response_header_fixed_必须带_body_length() {
        let h = DataResponseHeader {
            request_id: "req_x".into(),
            status: ResponseStatus::Ok,
            mode: ResponseMode::Fixed,
            body_length: None,
            code: None,
            message: None,
            metadata: serde_json::json!({}),
        };
        let err = h.validate().unwrap_err();
        assert_eq!(err.code, DataErrorCode::InvalidFrame);

        // 补上 bodyLength 后合法。
        let h2 = DataResponseHeader { body_length: Some(10), ..h };
        assert!(h2.validate().is_ok());
    }

    #[test]
    fn response_header_framed_duplex_不得带_body_length() {
        for mode in [ResponseMode::Framed, ResponseMode::Duplex] {
            let h = DataResponseHeader {
                request_id: "req_x".into(),
                status: ResponseStatus::Ok,
                mode,
                body_length: Some(10),
                code: None,
                message: None,
                metadata: serde_json::json!({}),
            };
            assert_eq!(h.validate().unwrap_err().code, DataErrorCode::InvalidFrame);
        }
    }

    #[test]
    fn response_header_error_必须带_code_message() {
        let h = DataResponseHeader {
            request_id: "req_x".into(),
            status: ResponseStatus::Error,
            mode: ResponseMode::Fixed,
            body_length: Some(0),
            code: None,
            message: None,
            metadata: serde_json::json!({}),
        };
        let err = h.validate().unwrap_err();
        assert_eq!(err.code, DataErrorCode::InvalidFrame);

        // 补上 code/message 后合法。
        let h2 = DataResponseHeader {
            code: Some(DataErrorCode::JobUnknown),
            message: Some("no such job".into()),
            ..h
        };
        assert!(h2.validate().is_ok());
    }

    #[test]
    fn request_header_未知版本_拒绝() {
        let h = DataRequestHeader {
            wire_version: 2,
            request_id: "req_x".into(),
            operation: DataOperation::GitRefs,
            body_length: 0,
            metadata: serde_json::json!({}),
        };
        let err = h.validate(DATA_PLANE_WIRE_VERSION).unwrap_err();
        assert_eq!(err.code, DataErrorCode::ProtocolVersion);

        let ok = DataRequestHeader { wire_version: DATA_PLANE_WIRE_VERSION, ..h };
        assert!(ok.validate(DATA_PLANE_WIRE_VERSION).is_ok());
    }

    #[test]
    fn data_error_code_往返_screaming_snake() {
        let json = serde_json::to_string(&DataErrorCode::ProtocolVersion).unwrap();
        assert_eq!(json, "\"PROTOCOL_VERSION\"");
        let code: DataErrorCode = serde_json::from_str("\"CAPABILITY_BAD_SIGNATURE\"").unwrap();
        assert_eq!(code, DataErrorCode::CapabilityBadSignature);
    }

    #[test]
    fn unknown_data_error_code_preserves_code_and_message_through_round_trip() {
        let known: DataResponseHeader = serde_json::from_value(serde_json::json!({
            "requestId": "req_known",
            "status": "error",
            "mode": "duplex",
            "bodyLength": null,
            "code": "INTERNAL",
            "message": "known message",
            "metadata": {},
        }))
        .expect("已知错误码必须反序列化成功");
        assert_eq!(known.code, Some(DataErrorCode::Internal));

        let unknown: DataResponseHeader = serde_json::from_value(serde_json::json!({
            "requestId": "req_unknown",
            "status": "error",
            "mode": "duplex",
            "bodyLength": null,
            "code": "PATH_ESCAPE",
            "message": "原始错误消息",
            "metadata": {},
        }))
        .expect("未知错误码必须降级为 Unknown，而不是整个响应失败");
        assert_eq!(unknown.message.as_deref(), Some("原始错误消息"));
        assert!(matches!(unknown.code, Some(DataErrorCode::Unknown(ref raw)) if raw == "PATH_ESCAPE"));

        let round_trip = serde_json::to_value(&unknown).expect("Unknown 必须可重新序列化");
        assert_eq!(round_trip["code"], "PATH_ESCAPE");
        assert_eq!(round_trip["message"], "原始错误消息");
    }

    /// 反证：若把 `Unknown(String)` 换回 `#[serde(other)] Unknown` 单元变体，下面的模式匹配
    /// 与原始 code round-trip 断言都会失效，确保测试没有只测到“解析不崩”。
    #[test]
    fn unknown_variant_carries_original_wire_code_not_a_generic_label() {
        let code: DataErrorCode = serde_json::from_str("\"FUTURE_CODE\"").expect("未知码应可解析");
        let DataErrorCode::Unknown(raw) = code else {
            panic!("未知码必须保留原始字符串");
        };
        assert_eq!(raw, "FUTURE_CODE");
        assert_eq!(serde_json::to_string(&DataErrorCode::Unknown(raw)).unwrap(), "\"FUTURE_CODE\"");
    }

    #[test]
    fn log_stream_frame_内部tag() {
        let frame = LogStreamFrame::Log { seq: 7, line: "hello".into() };
        let json = serde_json::to_string(&frame).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["type"], "log");
        assert_eq!(v["seq"], 7);
        assert_eq!(v["line"], "hello");

        let done = LogStreamFrame::Done { final_seq: 9 };
        let json = serde_json::to_string(&done).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["type"], "done");
        assert_eq!(v["finalSeq"], 9);

        let hb = LogStreamFrame::Heartbeat;
        let json = serde_json::to_string(&hb).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["type"], "heartbeat");
        // 反序列化往返：heartbeat 无字段，round-trip 后仍是 Heartbeat。
        let back: LogStreamFrame = serde_json::from_str(&json).unwrap();
        assert_eq!(back, LogStreamFrame::Heartbeat);
    }

    /// 数据面 wire 样本（T04 遗留钩子，13-07 T14 落地）：`fixtures/crypto/` 下的 3 个样本
    /// （session-open / request-sync-changeset / response-error）必须能反序列化回对应手写类型，
    /// 钉住「内部 tag + camelCase」的 wire 格式，供 Rust/Node 两侧对照。
    fn data_plane_fixture(name: &str) -> serde_json::Value {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("fixtures")
            .join("crypto")
            .join(name);
        let raw = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("读 {name} 失败: {e}"));
        serde_json::from_str(&raw).unwrap()
    }

    #[test]
    fn 数据面_wire_fixture_session_open_反序列化() {
        let fixture = data_plane_fixture("session-open.json");
        let frame: ClientControlFrame =
            serde_json::from_value(fixture["frame"].clone()).expect("session-open 应反序列化");
        match frame {
            ClientControlFrame::SessionOpen { wire_version, capability, client_nonce } => {
                assert_eq!(wire_version, 1);
                assert!(capability.starts_with("fgc1."));
                assert_eq!(client_nonce, "nonce_Ab12Cd34Ef56");
            }
            _ => panic!("应为 SessionOpen"),
        }
    }

    #[test]
    fn 数据面_wire_fixture_request_changeset_反序列化() {
        let fixture = data_plane_fixture("request-sync-changeset.json");
        let header: DataRequestHeader =
            serde_json::from_value(fixture["header"].clone()).expect("request header 应反序列化");
        assert_eq!(header.operation, DataOperation::SyncChangeset);
        assert_eq!(header.wire_version, 1);
        assert_eq!(header.body_length, 123456);
        // metadata 里的 project/rulesHash/meta 是 operation 目标参数（serde_json::Value 不透传解析）。
        assert_eq!(header.metadata["project"], "forge-e2e");
    }

    #[test]
    fn 数据面_wire_fixture_response_error_反序列化() {
        let fixture = data_plane_fixture("response-error.json");
        let header: DataResponseHeader =
            serde_json::from_value(fixture["header"].clone()).expect("response header 应反序列化");
        assert_eq!(header.status, ResponseStatus::Error);
        assert_eq!(header.code, Some(DataErrorCode::NoWorkspace));
        assert_eq!(header.mode, ResponseMode::Fixed);
        // error 响应不携带业务 body（body_length=0）。
        assert_eq!(header.body_length, Some(0));
    }
}
