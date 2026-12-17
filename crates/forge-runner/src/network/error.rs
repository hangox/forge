//! D 档 T13：数据面错误映射（13-04 文件表的 error.rs 定位是「HTTP SyncError→data error 单一
//! 映射」，那是 T14 operation dispatch 才真正需要的；T13 阶段先落 capability 验证/session 授权
//! 这两层会用的映射）。
//!
//! 统一错误载体就是 `DataPlaneError`（`forge_proto::data_plane::DataPlaneError`，code+message+
//! retryable）——数据面错误码 `DataErrorCode` 是唯一真相源，不再新建第二套 runner 侧错误枚举。
//! 这个 `SessionError` newtype 存在的唯一理由是 Rust 的 orphan rule：`CapabilityDecodeError`/
//! `SignatureError`/`serde_json::Error` 和 `DataPlaneError` 都是外部 crate 类型，不能直接给它们
//! 写 `impl From<…> for DataPlaneError`，所以用一个本地 newtype 承载这些 From 映射，最后再
//! `.into()` 回 DataPlaneError。

use forge_proto::capability::CapabilityDecodeError;
use forge_proto::data_plane::{DataErrorCode, DataPlaneError};
use iroh::SignatureError;

use crate::services::error::ServiceError;

/// capability 验证 / session 授权的统一错误（内部就是 `DataPlaneError`）。
#[derive(Debug)]
pub struct SessionError(pub DataPlaneError);

impl SessionError {
    /// 用数据面错误码构造。
    pub fn new(code: DataErrorCode, message: impl Into<String>) -> Self {
        Self(DataPlaneError::new(code, message))
    }

    /// 解出内部 DataPlaneError。
    pub fn into_inner(self) -> DataPlaneError {
        self.0
    }
}

impl From<CapabilityDecodeError> for SessionError {
    fn from(err: CapabilityDecodeError) -> Self {
        Self::new(DataErrorCode::CapabilityMalformed, err.to_string())
    }
}

impl From<serde_json::Error> for SessionError {
    fn from(err: serde_json::Error) -> Self {
        Self::new(
            DataErrorCode::CapabilityMalformed,
            format!("capability payload 解析失败: {err}"),
        )
    }
}

impl From<SignatureError> for SessionError {
    fn from(_err: SignatureError) -> Self {
        Self::new(DataErrorCode::CapabilityBadSignature, "capability 签名验证失败")
    }
}

impl From<SessionError> for DataPlaneError {
    fn from(err: SessionError) -> Self {
        err.0
    }
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for SessionError {}

/// 把 service 层的 `ServiceError` 映射成数据面 `DataPlaneError`（13-04 文件表 error.rs 的定位
/// 「HTTP SyncError→data error 单一映射」，T14 dispatch 消费）。`code` 字符串映射到 `DataErrorCode`，
/// 未知 code 兜底 `Internal`（不是静默吞掉，是「数据面没有这个细分码」的兜底）。retryable 跟
/// HTTP 状态码走：5xx（瞬时服务端错误）才 retryable，4xx（client 错误）不 retry。
pub fn from_service_error(err: &ServiceError) -> DataPlaneError {
    let mut de = DataPlaneError::new(map_service_code(err.code()), err.message().to_string());
    de.retryable = err.status().is_server_error();
    de
}

/// `ServiceError.code`（HTTP 层业务码字符串）→ `DataErrorCode`。两侧码集合本就不一一对应：
/// HTTP 有 `BAD_JOB_SECRET`/`BAD_PROJECT`/`MANAGER_UNREACHABLE` 等数据面没有的细分，数据面有
/// `CAPABILITY_*` 等 HTTP 没有的细分；这里只映射「数据面明确有对应」的码，其余兜底 `Internal`。
/// 写路径专属码已在 T21 data-plane operation 接线；没有对应 DataErrorCode 的码仍保留
/// `Internal` 兜底，但会在这里记录其可达性与兼容边界，避免把未精确映射误读成已覆盖。
fn map_service_code(code: &str) -> DataErrorCode {
    match code {
        "NO_WORKSPACE" => DataErrorCode::NoWorkspace,
        "WORKSPACE_RESERVED" => DataErrorCode::WorkspaceReserved,
        "WORKSPACE_LOCKED" => DataErrorCode::WorkspaceLocked,
        "ALREADY_RESERVED" => DataErrorCode::AlreadyReserved,
        "VERSION_MISMATCH" => DataErrorCode::VersionMismatch,
        "HASH_MISMATCH" => DataErrorCode::HashMismatch,
        "RULES_MISMATCH" => DataErrorCode::RulesMismatch,
        "JOB_UNKNOWN" => DataErrorCode::JobUnknown,
        "ARTIFACT_GONE" => DataErrorCode::ArtifactGone,
        "NEED_OBJECTS" => DataErrorCode::NeedObjects,
        "CHECKOUT_CONFLICT" => DataErrorCode::CheckoutConflict,
        "NON_GIT_WORKSPACE" => DataErrorCode::NonGitWorkspace,
        "BUNDLE_INVALID" => DataErrorCode::BundleInvalid,
        // 流式 body 精确读少了/changeset 前缀坏了是 framing 问题，不是服务内部错误。
        "INVALID_BODY" => DataErrorCode::InvalidFrame,
        // workspace-init 的规则摘要不匹配是数据面元数据与 workspace 不一致。
        "SYNC_RULES_HASH_MISMATCH" => DataErrorCode::RulesMismatch,
        // Iroh body 接收阶段的声明长度超过 runner 限额，直接对应固定 body 上限。
        "TOO_LARGE" => DataErrorCode::BodyTooLarge,
        // 路径或符号链接目标越出 workspace 是请求元数据/内容不安全，不是 runner 内部错误。
        "PATH_ESCAPE" => DataErrorCode::InvalidMetadata,
        // 仅由同步路径识别 ENOSPC 产出；保持下面既有的 5xx→retryable 推导不动。
        "DISK_FULL" => DataErrorCode::DiskFull,
        // job secret 鉴权失败在数据面是「operation 越权」（capability 已证明身份，secret 不参与）。
        "BAD_JOB_SECRET" => DataErrorCode::OperationForbidden,
        "BAD_PROJECT" => DataErrorCode::InvalidMetadata,
        "MANAGER_UNREACHABLE" => DataErrorCode::Internal,
        // 以下错误码当前只由 HTTP adapter 产生，不经过这条 data-plane map：
        // INVALID_MULTIPART / ARTIFACT_LEAF_PATH_MISSING / SYNC_FILES_GONE。
        // TOO_MANY_ENTRIES 会经过这里，但当前没有准确的 DataErrorCode；保持 Internal，避免把
        // 条目数限制误报成字节上限或元数据错误。新增 wire 变体前必须先铺开含 Unknown 兜底的 client，
        // 否则仍在运行的旧 client 收到新 code 会在 serde 反序列化时报错并冒泡为 Infra。
        _ => DataErrorCode::Internal,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;

    #[test]
    fn sync_rejection_codes_map_to_specific_data_plane_codes_and_are_not_retryable() {
        let cases = [
            (
                "PATH_ESCAPE",
                StatusCode::UNPROCESSABLE_ENTITY,
                DataErrorCode::InvalidMetadata,
            ),
            (
                "SYNC_RULES_HASH_MISMATCH",
                StatusCode::BAD_REQUEST,
                DataErrorCode::RulesMismatch,
            ),
            (
                "TOO_LARGE",
                StatusCode::PAYLOAD_TOO_LARGE,
                DataErrorCode::BodyTooLarge,
            ),
            (
                "NON_GIT_WORKSPACE",
                StatusCode::CONFLICT,
                DataErrorCode::NonGitWorkspace,
            ),
        ];

        for (service_code, status, data_code) in cases {
            let error = ServiceError::new(status, service_code, "测试错误");
            let mapped = from_service_error(&error);
            assert_eq!(mapped.code, data_code, "{service_code} 不应落到 INTERNAL");
            assert!(
                !mapped.retryable,
                "{service_code} 是确定性请求拒绝，不应可重试"
            );
        }
    }

    #[test]
    fn path_escape_preserves_the_runner_message_for_the_client_next_step() {
        let error = ServiceError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "PATH_ESCAPE",
            "Pods/Lynx/lynx_core.js 的路径或符号链接目标逃出 workspace 范围；请检查该路径及其符号链接目标并确保它指向 workspace 内",
        );
        let mapped = from_service_error(&error);
        assert_eq!(mapped.code, DataErrorCode::InvalidMetadata);
        assert!(mapped.message.contains("Pods/Lynx/lynx_core.js"));
        assert!(mapped.message.contains("符号链接"));
        assert!(mapped.message.contains("workspace 内"));
    }
}
