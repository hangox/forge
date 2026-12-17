//! `LogService`：日志访问的 transport-neutral 业务语义（T10 从 `api/logs.rs` 下沉）。
//!
//! 【边界】`X-Forge-Job-Secret` 鉴权、历史行读取、实时订阅、`.log` 文件定位是业务；SSE stream
//! 组装（`build_stream`/`to_event`/`done_event`）、`?tail=N` 的 HTTP 语义、Response 组装留在
//! `api/logs.rs`。

use std::sync::Arc;

use crate::exec::log_reader::SequentialLogReader;

use super::error::ServiceError;
use super::ServiceContext;

/// SSE 分支的订阅结果：历史回放 + 实时 tail。`receiver` 为 `None` 表示 job 早已终态、注册表里
/// 没有它——adapter 据此在历史回放后直接 `done` 收尾（跟 `api/logs.rs::build_stream` 的判据一致）。
pub struct LogSubscription {
    /// 逐行历史 reader；`None` 表示文件尚未出现，不能把它误当成“已读完全文”。
    pub historical: Option<SequentialLogReader>,
    pub receiver: Option<tokio::sync::broadcast::Receiver<crate::exec::logs::LogLine>>,
}

pub struct LogService {
    pub ctx: Arc<ServiceContext>,
}

impl LogService {
    /// 鉴权：load 密钥文件 + 比对 `X-Forge-Job-Secret`。先查密钥文件是否存在，再比对——任何
    /// 一步不满足都不往下走（"带错密钥"和"job 不存在"统一成同一个前置校验顺序）。
    pub async fn verify_secret(&self, job_id: &str, secret: Option<&str>) -> Result<(), ServiceError> {
        let expected = crate::exec::logs::load_secret(&self.ctx.log_dir, job_id)
            .await
            .map_err(ServiceError::io)?
            .ok_or_else(|| ServiceError::new(axum::http::StatusCode::NOT_FOUND, "JOB_UNKNOWN", "runner 不认识这个 job（从未在这台机器执行过，或已重启且日志已清）"))?;

        if secret != Some(expected.as_str()) {
            return Err(ServiceError::new(axum::http::StatusCode::UNAUTHORIZED, "BAD_JOB_SECRET", "jobSecret 不匹配"));
        }
        Ok(())
    }

    /// SSE 分支的数据获取：先订阅 broadcast，再读历史文件（顺序很关键——避免"读文件"和
    /// "订阅"之间的窗口期里写入的行被两头都漏掉，靠 seq 去重）。鉴权由调用方先 `verify_secret`。
    pub async fn subscribe(&self, job_id: &str, from_seq: u64) -> Result<LogSubscription, ServiceError> {
        let receiver = self.ctx.log_broadcast.subscribe(job_id);
        let path = self.ctx.log_dir.join(format!("{job_id}.log"));
        let historical = crate::exec::log_reader::open_sequential(path, from_seq)
            .await
            .map_err(ServiceError::io)?;
        Ok(LogSubscription { historical, receiver })
    }

    /// raw 分支：打开 `.log` 文件。密钥文件存在但 `.log` 文件缺失时如实报内部错误（两者是
    /// `JobLog::open()` 里前后两步创建的，缺失意味着磁盘/状态不一致，不能伪装成"没有日志"）。
    pub async fn open_raw(&self, job_id: &str) -> Result<tokio::fs::File, ServiceError> {
        let path = self.ctx.log_dir.join(format!("{job_id}.log"));
        match tokio::fs::File::open(&path).await {
            Ok(file) => Ok(file),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                Err(ServiceError::io(anyhow::anyhow!("日志密钥文件存在但日志文件缺失: job_id={job_id}")))
            }
            Err(err) => Err(ServiceError::io(anyhow::Error::new(err).context("打开日志文件失败"))),
        }
    }
}
