//! `reserve` 的 `ALREADY_RESERVED` 退避重试（docs/client/03「reserve 的 409 要分开处理」）。
//!
//! **两个 409 码含义完全不同，只有一个该重试**：`VERSION_MOVED`（自己的 daemon 又推了
//! 东西，版本变了）意味着这次 reserve 的前提已经不成立，重试同一个请求没有意义，调用方
//! 应该重新走一轮同步再 reserve；`ALREADY_RESERVED` 是"前一个 job 的预留还没被 runner
//! 清除"这一种正常的短暂竞态（manager 释放是即时的，但 runner 要到下一次心跳，≤10s，才
//! 收到通知）——**这一种才该退避重试**，这里只处理这一种，别的 4xx 一律直接透传失败。
//!
//! 退避序列 **1s/2s/4s，此后维持 4s，累计等待上限 30s**（文档原话）：`delay` 每次翻倍，
//! 封顶在 `max_delay`；`waited` 累计到 `max_total_wait` 仍未成功就放弃，不再继续等到
//! runner 侧本地 `expires_at_ms` 兜底可能长达 30 分钟的窗口——这是文档明确的取舍，不是
//! 疏漏（把一个低概率覆盖缺口的等待成本转嫁给每一次正常重试，比让用户多等 30 分钟更差）。
//!
//! 【测试可以不用真的等 30 秒】退避参数（起始延迟/单步封顶/累计上限）做成显式参数而不是
//! 硬编码常量——生产调用点传文档给的真实值（`ReserveBackoff::default()`），单测传毫秒级
//! 的小值验证退避序列本身的逻辑（该不该继续重试、该不该翻倍封顶），不需要 `tokio::time::pause`
//! 那套虚拟时钟基础设施，也不会让 `cargo test` 真的卡 30 秒。

use std::time::Duration;

use anyhow::{Context, Result, bail};
use forge_proto::generated::reserve_request::ReserveRequest;
use forge_proto::generated::reserve_response::ReserveResponse;

use crate::network::transport::RunnerTransport;

#[derive(Debug, Clone, Copy)]
pub struct ReserveBackoff {
    pub initial_delay: Duration,
    pub max_delay: Duration,
    pub max_total_wait: Duration,
}

impl Default for ReserveBackoff {
    /// docs/client/03 给的真实值：1s 起、封顶 4s、累计上限 30s。
    fn default() -> Self {
        Self { initial_delay: Duration::from_secs(1), max_delay: Duration::from_secs(4), max_total_wait: Duration::from_secs(30) }
    }
}

pub async fn reserve_with_backoff(
    runner: &dyn RunnerTransport,
    project: &str,
    req: ReserveRequest,
    backoff: ReserveBackoff,
) -> Result<ReserveResponse> {
    let mut waited = Duration::ZERO;
    let mut delay = backoff.initial_delay;
    loop {
        match runner.reserve(project, req.clone()).await.context("reserve 请求失败")? {
            Ok(resp) => return Ok(resp),
            Err(rejected) if rejected.code.as_deref() == Some("ALREADY_RESERVED") && waited < backoff.max_total_wait => {
                tracing::info!(waited_ms = waited.as_millis() as u64, delay_ms = delay.as_millis() as u64, "reserve 撞上 ALREADY_RESERVED，退避重试");
                tokio::time::sleep(delay).await;
                waited += delay;
                delay = (delay * 2).min(backoff.max_delay);
            }
            Err(rejected) => bail!("reserve 被拒绝: {rejected}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::extract::{Path, State};
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::{Json, Router};

    use super::*;
    use crate::api::HttpRunnerTransport;
    use crate::api::test_support::spawn;

    /// 单测专用的极小退避参数——验证的是"退避该不该继续/该不该封顶"这个逻辑本身，不是
    /// "1s 到底等没等"，没有理由让这条测试真的跑 30 秒。
    fn tiny_backoff() -> ReserveBackoff {
        ReserveBackoff { initial_delay: Duration::from_millis(1), max_delay: Duration::from_millis(2), max_total_wait: Duration::from_millis(20) }
    }

    fn sample_req() -> ReserveRequest {
        serde_json::from_value(serde_json::json!({"jobId": "job_test1", "jobSecret": "secret1", "manifestVersion": 7})).unwrap()
    }

    #[tokio::test]
    async fn succeeds_immediately_without_retry_when_reserve_succeeds_on_first_try() {
        let hits = Arc::new(AtomicUsize::new(0));
        let router = Router::new().route(
            "/v1/sync/{project}/reserve",
            post({
                let hits = hits.clone();
                move |State(_): State<()>, Path(_): Path<String>, Json(_): Json<serde_json::Value>| {
                    let hits = hits.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"reservationId": "rsv_1", "manifestVersion": 7, "expiresAt": 1_700_000_000_u64}))
                    }
                }
            }),
        );
        let base = spawn(router.with_state(())).await;
        let transport = HttpRunnerTransport::new(base, "run_test", "dev-token-1", None);

        let resp = reserve_with_backoff(&transport, "acme-app", sample_req(), tiny_backoff()).await.expect("首次成功不应该报错");
        assert_eq!(resp.reservation_id.as_str(), "rsv_1");
        assert_eq!(hits.load(Ordering::SeqCst), 1, "首次就成功，不应该重试");
    }

    #[tokio::test]
    async fn retries_on_already_reserved_and_succeeds_once_it_clears() {
        let hits = Arc::new(AtomicUsize::new(0));
        let router = Router::new().route(
            "/v1/sync/{project}/reserve",
            post({
                let hits = hits.clone();
                move |State(_): State<()>, Path(_): Path<String>, Json(_): Json<serde_json::Value>| {
                    let hits = hits.clone();
                    async move {
                        let n = hits.fetch_add(1, Ordering::SeqCst);
                        if n < 2 {
                            (axum::http::StatusCode::CONFLICT, Json(serde_json::json!({"error": "reserved", "code": "ALREADY_RESERVED"}))).into_response()
                        } else {
                            Json(serde_json::json!({"reservationId": "rsv_2", "manifestVersion": 7, "expiresAt": 1_700_000_000_u64})).into_response()
                        }
                    }
                }
            }),
        );
        let base = spawn(router.with_state(())).await;
        let transport = HttpRunnerTransport::new(base, "run_test", "dev-token-1", None);

        let resp = reserve_with_backoff(&transport, "acme-app", sample_req(), tiny_backoff()).await.expect("退避几次之后应该成功");
        assert_eq!(resp.reservation_id.as_str(), "rsv_2");
        assert_eq!(hits.load(Ordering::SeqCst), 3, "前两次 ALREADY_RESERVED，第三次才成功，应该正好打 3 次");
    }

    #[tokio::test]
    async fn gives_up_after_max_total_wait_when_still_reserved() {
        let hits = Arc::new(AtomicUsize::new(0));
        let router = Router::new().route(
            "/v1/sync/{project}/reserve",
            post({
                let hits = hits.clone();
                move |State(_): State<()>, Path(_): Path<String>, Json(_): Json<serde_json::Value>| {
                    let hits = hits.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        (axum::http::StatusCode::CONFLICT, Json(serde_json::json!({"error": "reserved", "code": "ALREADY_RESERVED"})))
                    }
                }
            }),
        );
        let base = spawn(router.with_state(())).await;
        let transport = HttpRunnerTransport::new(base, "run_test", "dev-token-1", None);

        let result = reserve_with_backoff(&transport, "acme-app", sample_req(), tiny_backoff()).await;
        assert!(result.is_err(), "一直 ALREADY_RESERVED 超过累计上限后应该放弃并报错");
        assert!(hits.load(Ordering::SeqCst) > 1, "放弃之前应该至少重试过，不是一撞上就放弃");
    }

    #[tokio::test]
    async fn does_not_retry_on_version_moved_even_though_it_is_also_a_409() {
        let hits = Arc::new(AtomicUsize::new(0));
        let router = Router::new().route(
            "/v1/sync/{project}/reserve",
            post({
                let hits = hits.clone();
                move |State(_): State<()>, Path(_): Path<String>, Json(_): Json<serde_json::Value>| {
                    let hits = hits.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        (axum::http::StatusCode::CONFLICT, Json(serde_json::json!({"error": "moved", "code": "VERSION_MOVED"})))
                    }
                }
            }),
        );
        let base = spawn(router.with_state(())).await;
        let transport = HttpRunnerTransport::new(base, "run_test", "dev-token-1", None);

        let result = reserve_with_backoff(&transport, "acme-app", sample_req(), tiny_backoff()).await;
        assert!(result.is_err(), "VERSION_MOVED 不该被这套退避吞掉");
        assert_eq!(hits.load(Ordering::SeqCst), 1, "VERSION_MOVED 和 ALREADY_RESERVED 含义不同，不该重试，应该立即失败");
    }
}
