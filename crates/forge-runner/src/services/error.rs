//! 统一的 service 错误类型（T10：transport-neutral services 共用同一份错误定义）。
//!
//! 从 `api/sync.rs::SyncError` 原样迁移重命名——不是新设计，是"业务语义只有一份"这个 T10
//! 目标的落地：HTTP adapter（`api/*.rs`）和将来的 Iroh adapter 都要能表达同一组业务错误，
//! 错误定义不能各自维护一份。
//!
//! 【为什么是 struct 而不是 docs/design/13-04 §7.4 里画的那个 enum】见 13-04 §7.4 的
//! "T10 实现偏差记录"——两个 enum 无法干净表达、且被现有 HTTP 测试直接断言的需求决定了这里
//! 用 struct：① `reserve` 对 manager 动态拒绝的「原样透传」（code 是运行时动态的
//! BAD_JOB_SECRET/WRONG_RUNNER/... 不可穷举）；② `extra` 附加字段（VERSION_MISMATCH 附
//! manifestVersion、HASH_MISMATCH 附 paths、RULES_MISMATCH 附 syncRulesHash）。保留 struct
//! 形态是为了守住 T10 的硬约束「不改变路由/响应」。

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

/// 统一的业务错误：`{"error": message, "code": CODE, ...extra}`。
///
/// `code` 是 `String` 而不是 `&'static str`：`reserve` 端点要把 manager 对
/// `/v1/reservations/verify` 的判定**原样透传**给 client（docs/runner/02「manager 校验未通过
/// （原样透传其判定）」），manager 那边可能回的 code 不是这个 crate 能穷举的编译期常量集合。
#[derive(Debug)]
pub struct ServiceError {
    status: StatusCode,
    code: String,
    message: String,
    extra: Vec<(&'static str, serde_json::Value)>,
}

impl ServiceError {
    pub fn new(status: StatusCode, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self { status, code: code.into(), message: message.into(), extra: Vec::new() }
    }

    pub fn with(mut self, key: &'static str, value: impl Into<serde_json::Value>) -> Self {
        self.extra.push((key, value.into()));
        self
    }

    pub fn io(err: anyhow::Error) -> Self {
        tracing::error!(error = %err, "service 内部错误");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL", "内部错误")
    }

    /// HTTP 状态码（Iroh 数据面映射用，T14）。
    pub fn status(&self) -> StatusCode {
        self.status
    }

    /// 业务错误码字符串（Iroh 数据面映射用，T14）。
    pub fn code(&self) -> &str {
        &self.code
    }

    /// 人类可读错误信息（Iroh 数据面映射用，T14）。
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl IntoResponse for ServiceError {
    fn into_response(self) -> Response {
        let mut body = serde_json::Map::new();
        body.insert("error".to_string(), serde_json::Value::String(self.message));
        body.insert("code".to_string(), serde_json::Value::String(self.code.to_string()));
        for (k, v) in self.extra {
            body.insert(k.to_string(), v);
        }
        (self.status, Json(serde_json::Value::Object(body))).into_response()
    }
}

/// 拒绝不安全的 project 名（docs/runner/02「路径拼装即隔离」的防御性校验）。
pub fn bad_project(project: &str, reason: String) -> ServiceError {
    tracing::warn!(project, reason, "拒绝不安全的 project 名");
    ServiceError::new(StatusCode::BAD_REQUEST, "BAD_PROJECT", reason)
}

/// workspace 尚未初始化（还没走 workspace-init）——404。
pub fn no_workspace() -> ServiceError {
    ServiceError::new(StatusCode::NOT_FOUND, "NO_WORKSPACE", "workspace 尚未初始化，请先调用 workspace-init")
}

/// workspace 已被某个 job 预留，源码已冻结——409。
pub fn workspace_reserved() -> ServiceError {
    ServiceError::new(StatusCode::CONFLICT, "WORKSPACE_RESERVED", "workspace 已被某个 job 预留，源码已冻结")
}

/// 该 workspace 有 job 正在 assigned/running——409。
pub fn workspace_locked() -> ServiceError {
    ServiceError::new(StatusCode::CONFLICT, "WORKSPACE_LOCKED", "该 workspace 有 job 正在 assigned/running")
}

/// `reserve` 端点撞见"已经被预留"——`ALREADY_RESERVED`（跟 `WORKSPACE_RESERVED` 是两个码，
/// 主语不同：一个是你想创建的预留跟现有冲突，一个是你想做的同步被现有预留挡住）。
pub fn already_reserved() -> ServiceError {
    ServiceError::new(StatusCode::CONFLICT, "ALREADY_RESERVED", "该 workspace 已有其他 job 的有效预留")
}

/// manager 网络不可达/5xx——502（不是内部错误，是"问不到上游"）。
pub fn manager_unreachable(err: anyhow::Error) -> ServiceError {
    tracing::warn!(error = %err, "reserve：核验请求未能问到 manager 的确定答案，视为瞬时失败");
    ServiceError::new(StatusCode::BAD_GATEWAY, "MANAGER_UNREACHABLE", "无法联系 manager 核验该 reservation，请稍后重试")
}

/// 同步链路的传输观测——changeset/full/git-bundle 完成时补一条结构化日志。只做到"事后能查"，
/// 不做实时监控/阈值告警（team-lead 明确的范围边界）。
pub fn log_sync_transfer(kind: &'static str, project: &str, bytes: u64, elapsed: std::time::Duration) {
    let duration_ms = elapsed.as_millis().max(1) as u64;
    let throughput_bytes_per_sec = (bytes as f64 * 1000.0 / duration_ms as f64) as u64;
    tracing::info!(kind, project, bytes, duration_ms, throughput_bytes_per_sec, "sync 传输完成（runner 侧）");
}
