//! 入站 HTTP 面（对开发机，docs/runner/02「入站：axum @ 7979」）。
//!
//! 【选型：axum】理由三条，不是随手选的：
//! ① 已经在用 tokio + reqwest（hyper 1.x 系）——axum 同样构建在 hyper 1.x 之上，运行时
//!    不会因为这一个服务端多出第二套 IO 栈；
//! ② docs/runner/00 的"现有代码 → 新模块映射"表本就把旧 main.rs 的 SSE 实现（axum +
//!    broadcast + KeepAlive）标为"改造复用"的起点——选它是延续既有设计决策，不是重新选型；
//! ③ 日志端点要用 SSE，`axum::response::sse` 是一等公民，不需要额外 crate 拼装（现已实现，
//!    见下）。
//!
//! 【范围】骨架 + `GET /healthz` + 同步组六个端点（`workspace-init`/`manifest/version`/
//! `manifest`/`changeset`/`reserve`/`full`，实现在 [`sync`]、协议接线在 `sync.rs`）+
//! git 组三个端点（`git/refs`/`git-bundle`/`git-base`，实现在 `gitbase`、协议接线在
//! `git.rs`）+ 产物下载（`GET /jobs/:id/artifacts/:index`，`jobs.rs`，reviewer 核实阶段 1
//! 依赖链时发现的真缺口——`pull` 要靠它，之前一直没有代码）+ 日志 SSE（`GET
//! /jobs/:id/logs`，`logs.rs`，docs/runner/02「日志」节定稿规格，team-lead 授权补的这批——
//! T10 曾明确砍掉这条，见 `exec/logs.rs` 文件头）。`workspaces/report` 仍是后续批次。

mod auth;
mod git;
mod healthz;
mod jobs;
mod log_view;
mod logs;
mod sync;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::{Context, Result};
use axum::Router;
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post, put};
use tokio::net::TcpListener;

pub use auth::{AuthedProject, ProjectAuth};

use crate::exec::ActiveJobs;
use crate::services::Services;

/// 路由 handler 共享的状态。字段全部来自 main.rs 已经持有的东西——不重新发明一套配置或
/// 状态结构（team-lead："接入现有的 config/state，不要另起"）。
///
/// 【T10 拆分】业务 service 需要的字段（workspace/git/日志/产物/mgr/limits）已经收敛进
/// `services: Arc<ServiceContext>`，这里只留三类：healthz 的只读事实（runner_id/epoch/
/// max_concurrent/active_jobs/workspace_root/manager_reachable）、HTTP 兜底数据面的鉴权
/// （`project_auth`——校验的是 project token，不是历史上的 device token，见 `api/auth.rs`
/// 文件头 2026-08-25 的改名记录）。
pub struct AppState {
    pub runner_id: String,
    pub epoch: u64,
    pub max_concurrent: u32,
    pub active_jobs: ActiveJobs,
    pub workspace_root: PathBuf,
    /// 最近一次心跳是否成功——`GET /healthz` 的 `managerReachable` 字段用。心跳循环是
    /// 唯一的写者（见 main.rs::heartbeat_loop），这里只读。
    pub manager_reachable: Arc<AtomicBool>,
    pub project_auth: ProjectAuth,
    /// transport-neutral services（T10，见 `services/mod.rs`）——业务语义唯一实现点。
    pub services: Arc<Services>,
    /// D 档 T23/§七：Iroh session registry——`GET /debug/network` 读每个活跃 session 的 paths
    /// 真值用。`None` = Iroh 未启用（Disabled 或 prefer 启动失败）。
    pub sessions: Option<Arc<crate::network::session::SessionRegistry>>,
    /// 是否开放 `/debug/*` 端点（默认 false，见 `config.rs` 该字段注释）。false 时
    /// `/debug/network` 直接 404——这些端点暴露调试期敏感信息（对端 EndpointId/真实 IP），
    /// 不能在生产 runner（0.0.0.0:7979）上默认开放。
    pub debug_endpoints: bool,
}

/// 装路由表——拆成独立函数是为了让测试能拿到一个真实的 `Router` 直接起临时端口喂请求
/// （`sync.rs` 的集成测试用它），跟 manager 侧 `app.ts` 拆 `createApp()` 出来给
/// `http-main-path.test.ts` 用是同一个理由：测试要打的是真实路由表，不是重新拼一份等价的。
/// 框架层请求体上限的兜底值——**刻意取 `max_sync_bytes` 的两倍，不是等于它**。
///
/// 理由见 `build_router` 里那段注释：真正对用户可见的尺寸拒绝必须由 application 层做出
/// （那里才有结构化的 `{"error":…,"code":"TOO_LARGE"}`），框架层只负责挡住"真正失控"的
/// 请求（比如故意发几十 GB 把 runner 内存打满）。取两倍而不是刚好相等，是为了保证
/// application 层的判据**先**命中：changeset 是 multipart，`max_sync_bytes` 只约束 files
/// 那个 part，整个 body 还要额外算上 meta part（JSON）和 multipart 的 boundary 开销——
/// 如果框架层的上限跟 `max_sync_bytes` 取同一个值，一个 files part 恰好贴着上限的合法请求
/// 会因为多了几百字节的 meta/boundary 而先撞上框架层，拿到一个裸 413，这正是要避免的情况。
///
/// 【reviewer 核实过的数字，不是拍脑袋的经验值】按 `max_entries` 的生产默认值
/// （`config.rs::default_max_entries() = 200_000`）和 `ChangesetMeta` 单条 upsert 记录
/// 的现实字段体积（`path`+`mtimeMs`+`size`+`mode`+`sha256`+JSON 标点，深层 Android 包路径
/// 场景下约 250~300 字节/条，宽松估计到 500 字节/条），`max_entries` 打满时 meta part
/// 现实上界约 58~100MB——只有 `max_sync_bytes` 默认值（10GiB）的 1% 左右。`×2` 给出的是
/// 整整一份 `max_sync_bytes` 的余量，比 meta+boundary 实际需要的宽松了约 20 倍，不是贴着
/// 够用、容易被下一次配置调整打破的量级。
fn body_limit_backstop(max_sync_bytes: u64) -> usize {
    usize::try_from(max_sync_bytes.saturating_mul(2)).unwrap_or(usize::MAX)
}

pub fn build_router(state: Arc<AppState>) -> Router {
    // 【真实部署时发现的 bug，已修】此前这里没有任何 `DefaultBodyLimit`，于是 axum 的
    // **默认 2MB** 上限对所有同步端点生效：`[limits] max_sync_bytes = "10GiB"` 这个配置项
    // 实际上是死的，任何超过 2MB 的 changeset 都会在框架层被砍掉。更糟的是报出来的错误是
    // `400 INVALID_MULTIPART`（"你的 multipart 格式不对"）而不是 413（"太大了"）——真实
    // 排查时第一反应是去查 client 侧 multipart 拼装有没有 bug，做了 2KB/1MB 通过、3MB 失败
    // 的对照实验才定位到是体积。真实工程（acme_android，587MB 首同步）因此完全传不上来。
    //
    // 为什么是"兜底"而不是"把上限抬到 max_sync_bytes"：三个大 body 端点各自都已经在
    // application 层做了**流式**的 `max_sync_bytes` 校验，且都能提前中止、返回格式正确的
    // 413 `TOO_LARGE`——`changeset` 的 files part 走 `read_field_with_limit`（边读 chunk
    // 边累加，超了立即返回，不会先把几百 MB 吃进内存），`full` 与 `git-bundle`/`git-base`
    // 走 `axum::body::to_bytes(body, max_sync_bytes)`（同样是读多少数多少）。既然真正的
    // 拒绝逻辑已经在正确的地方、以正确的格式存在了，框架层就不该抢在它前面用一个裸 413
    // （非 JSON，跟本项目其它错误响应格式不一致）把用户挡掉——那只是把"错误码不对"换成
    // "错误码对了但响应体格式不一致"，同一类"错误提示把人带偏"的问题换个更隐蔽的方式重演。
    //
    // 也**不用 `DefaultBodyLimit::disable()`**：changeset 的 meta part 用的是无上限的
    // `field.bytes()`，`workspace-init` 的 JSON body 同理，完全放开会让这两处变成没有任何
    // 约束的内存分配点。留一个明显高于业务上限的天花板，两边的职责就都清楚了。
    let body_limit = body_limit_backstop(state.services.ctx.limits.max_sync_bytes);

    Router::new()
        .route("/healthz", get(healthz::handler))
        // axum 0.8 的路径参数语法是 `{project}`，不是 axum <0.7 的 `:project`。
        .route("/v1/sync/{project}/workspace-init", put(sync::workspace_init))
        .route("/v1/sync/{project}/manifest/version", get(sync::manifest_version))
        .route("/v1/sync/{project}/manifest", get(sync::get_manifest))
        .route("/v1/sync/{project}/changeset", post(sync::changeset))
        .route("/v1/sync/{project}/reserve", post(sync::reserve))
        .route("/v1/sync/{project}/full", post(sync::full))
        .route("/v1/sync/{project}/git/refs", get(git::git_refs))
        .route("/v1/sync/{project}/git-bundle", post(git::git_bundle))
        .route("/v1/sync/{project}/git-base", post(git::git_base))
        .route("/v1/jobs/{id}/artifacts/{index}", get(jobs::get_artifact))
        // native 目录产物（`.app`/`.xcarchive`）按 manifest 的 relativePath 逐叶子拉取；
        // executionId 在路径里，同一 job 重试的多条 execution 各有各的清单，不会串。
        .route("/v1/jobs/{id}/executions/{executionId}/artifact-leaf", get(jobs::get_native_artifact_leaf))
        .route("/v1/jobs/{id}/sync-files", get(jobs::get_sync_files))
        .route("/v1/jobs/{id}/logs", get(logs::get_logs))
        .route("/v1/jobs/{id}/log-view", get(log_view::get_log_view))
        // 13-06 §七「路径真值验证」：本地 debug，读活跃 session 的 paths 真值（relay/direct ip）。
        .route("/debug/network", get(debug_network))
        .layer(axum::extract::DefaultBodyLimit::max(body_limit))
        .with_state(state)
}

/// `GET /debug/network`：读每个活跃 Iroh session 的 paths 真值（13-06 §七），供路径真值验证。
/// **默认 404**——`[runner] debug_endpoints` 打开才可用（见 `config.rs` 该字段注释：对端
/// EndpointId/真实 IP 是敏感信息，不能在生产 runner 上默认暴露）。
async fn debug_network(State(state): State<Arc<AppState>>) -> Result<Json<serde_json::Value>, StatusCode> {
    if !state.debug_endpoints {
        return Err(StatusCode::NOT_FOUND);
    }
    let sessions = match &state.sessions {
        Some(sessions) => sessions.debug_network().await,
        None => Vec::new(),
    };
    Ok(Json(serde_json::json!({ "sessions": sessions })))
}

/// 解析并绑定入站 HTTP 端口。单独拆出来是因为**绑定必须发生在 main 的一切副作用之前**
/// （2026-08-28 生产事故：绑定失败被 spawn 进 task 里、错误一直存在 task 里没人 await，
/// 进程静默活着两个半小时——照常注册、照常心跳、照常抢隧道，唯一不能做的是接受入站
/// HTTP；直到被 kill 走关停路径才补打 ERROR、退出码还是 0）。现在 main 在启动最早期
/// 调这里，绑不上 ⇒ `?` 直接带整个进程退出，见 main.rs 的调用点注释。
pub async fn bind_listener(bind_addr: &str) -> Result<TcpListener> {
    let addr: SocketAddr = bind_addr
        .parse()
        .with_context(|| format!("runner.toml 的 [runner].bind 不是合法地址: {bind_addr}"))?;
    let listener = TcpListener::bind(addr).await.with_context(|| {
        format!(
            "绑定入站 HTTP 端口失败: {addr}——端口被占用？最常见的原因是已经有一个 \
             forge-runner 实例在跑（`ps -o pid,user,cmd -C forge-runner` 查一下）；本进程\
             直接退出，不再注册/心跳/抢隧道"
        )
    })?;
    tracing::info!(%addr, "入站 HTTP 面已监听");
    Ok(listener)
}

/// 在**已绑定**的 listener 上起服务，直到 `shutdown` resolve 才返回。`shutdown` 由调用方
/// 传入——main.rs 已有的 `wait_for_shutdown_signal()` 直接传进来即可，这里不重新注册一套
/// 信号处理（SIGTERM/SIGINT 的正确捕获是今天刚踩过坑修好的那处，见 main.rs 对应注释；
/// tokio 的 unix signal 支持同一信号多个监听者，两处各自 `wait_for_shutdown_signal()`
/// 互不干扰）。
pub async fn serve_on(
    listener: TcpListener,
    state: Arc<AppState>,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let app = build_router(state);
    axum::serve(listener, app).with_graceful_shutdown(shutdown).await.context("入站 HTTP 服务异常退出")
}
