//! Docker v1 的 `Executor` 适配器。
//!
//! 现有 `container.rs` 保留 argv 构造与 docker 控制细节；本模块只把它收口到 executor trait，
//! 使 exec 主流程不再直接依赖 docker 命令。这样 native v2 接入不会触碰 JobSpecV1 的字节形状。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use async_trait::async_trait;

use super::container;
use super::executor::{ExecutionControl, ExecutionControlRef, ExecutionError, ExecutionRequest, Executor, ExecutorKind, RunOutcome};
use super::logs::JobLog;

#[derive(Debug, Default)]
pub struct DockerExecutor(pub crate::config::DockerConfig);

#[async_trait]
impl Executor for DockerExecutor {
    fn kind(&self) -> ExecutorKind {
        ExecutorKind::Docker
    }

    fn retry_preflight_failure(&self) -> bool {
        true
    }

    async fn preflight(&self) -> Result<()> {
        container::docker_reachable().await
    }

    async fn prepare(&self, request: &ExecutionRequest<'_>) -> Result<Option<String>, ExecutionError> {
        match request {
            ExecutionRequest::DockerV1(request) => container::ensure_image_present(&request.spec.image, request.timeouts.image_pull, &self.0)
                .await
                .map(Some)
                .map_err(|err| ExecutionError::with_error_code(err.to_string(), forge_proto::generated::post_job_result_request::PostJobResultRequestErrorCode::ImageFailed)),
            ExecutionRequest::NativeV2(_) => Err(ExecutionError::new("docker executor 拒绝 native v2 请求")),
        }
    }

    async fn run(
        &self,
        request: ExecutionRequest<'_>,
        log: &mut JobLog<'_>,
        cancel: Arc<AtomicBool>,
        control: ExecutionControlRef,
    ) -> Result<RunOutcome, ExecutionError> {
        let ExecutionRequest::DockerV1(request) = request else {
            return Err(ExecutionError::new("docker executor 拒绝 native v2 请求"));
        };
        let name = format!("forge-build-{}", request.job_id);
        {
            let mut guard = control.lock().await;
            *guard = ExecutionControl::DockerContainer { name };
        }
        container::run_container(
            request.job_id,
            request.runner_id,
            request.workspace_root,
            request.spec,
            request.resolved_image.as_deref().ok_or_else(|| ExecutionError::new("Docker 执行前缺少已解析的镜像引用"))?,
            request.facts,
            log,
            cancel,
            request.timeouts,
            Arc::clone(&request.termination),
            request.relay_port,
            request.proxy_advertise_addr,
        )
        .await
        .map_err(|err| ExecutionError::new(format!("docker run 编排失败: {err:#}")))
    }

    async fn cancel(&self, cancel: &Arc<AtomicBool>, control: &ExecutionControlRef) {
        cancel.store(true, Ordering::SeqCst);
        control.notify_cancel();
        let name = match control.lock().await.clone() {
            ExecutionControl::DockerContainer { name } => name,
            _ => return,
        };
        container::cancel_container(&name).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docker_executor_advertises_retryable_startup_preflight() {
        let executor = DockerExecutor::default();
        assert!(executor.retry_preflight_failure());
        assert_eq!(executor.kind(), ExecutorKind::Docker);
    }
}
