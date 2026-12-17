//! 阶段 1 瘦垂直切片的端到端演示脚本——**不是** CLI 的一部分，也不是 QA 的正式 E2E 测试
//! 资产（那是 QA 的职责范围）：这是 developer 按 team-lead 的要求，证明
//! register→submit→sync(全量tar)→reserve→ready→poll→result→pull 这条链路真的能拿一个
//! 玩具工程从头跑到尾拿到产物——用真实本地 manager + 真实本地 runner + 真实 docker，
//! 不 mock 任何一层。
//!
//! 跑法（先手动完成一次性的设备/runner 注册，这部分不是本次要验证的东西，正常场景下
//! 是 `forge register` 的职责，C 块还没实现）：
//!
//! ```bash
//! # 1. 起 manager（另开终端）：
//! cd manager && FORGE_BOOTSTRAP_KEY=dev-bootstrap-phase1 FORGE_DB_PATH=./data/phase1-slice.db npm run dev
//! # 2. 注册设备拿 device_token：
//! curl -s -X POST http://127.0.0.1:7878/v1/devices/register \
//!   -H "Authorization: Bearer dev-bootstrap-phase1" -H "Content-Type: application/json" \
//!   -d '{"hostname":"h","os":"macos"}'
//! # 3. 起 runner（另开终端，runner.toml 的 bootstrap_key 跟上面一致，runner 会自己注册）：
//! cargo run -p forge-runner -- --config /tmp/forge-runner-phase1.toml
//! # 4. 跑这个脚本：
//! DEVICE_TOKEN=<第 2 步拿到的 deviceToken> cargo run -p forge-client --example phase1_slice -- \
//!   /tmp/forge-toy-project
//! ```
//!
//! ⚠️ **在 runner-host-01 上手动起第 1/3 步（manager 7878 / runner 7979）之前先确认端口没被占**：
//! runner-host-01 现在同时是 forge 的生产 runner 之一（#37/#38 已把 forge-runner 部署上去，
//! 长期监听 7979；如果 manager 也部署在同一台上过，同理会占 7878），旧的
//! `legacy-remote-build`（如果还在跑）也可能占用这两个端口之一。这份脚本默认直接绑
//! `127.0.0.1:7878`/`0.0.0.0:7979`，撞上正在跑的生产实例不会报"端口被占"这种明显错误——
//! 更可能的现象是这个脚本的请求被生产 manager/runner 悄悄接住、行为看起来诡异但难定位。
//! 本地开发机（Mac）上跑这套演示脚本不受影响；真要在 runner-host-01 上跑，先 `lsof -i :7878`/
//! `:7979` 确认，或者用 `MANAGER_URL` 环境变量 + runner.toml 的 `bind` 换一组端口。

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use forge_client::api::{HttpRunnerTransport, ManagerClient};
use forge_client::network::transport::{BodySource, ContentEncoding, RunnerTransport};
use forge_client::sync;
use forge_client::sync::{build_full_tar, compute_rules_hash};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::from_default_env()).init();

    let manager_url = std::env::var("MANAGER_URL").unwrap_or_else(|_| "http://127.0.0.1:7878".to_string());
    let device_token = std::env::var("DEVICE_TOKEN").context("需要 DEVICE_TOKEN 环境变量（先手动 POST /v1/devices/register 拿到）")?;
    let project_dir: PathBuf = std::env::args().nth(1).context("用法: phase1_slice <玩具工程目录>")?.into();
    let project_name = "phase1-toy";

    let exclude = vec![".git".to_string(), ".git/**".to_string(), "**/build/**".to_string()];
    let mut exclude_builder = globset::GlobSetBuilder::new();
    for p in &exclude {
        exclude_builder.add(globset::Glob::new(p)?);
    }
    let exclude_set = exclude_builder.build()?;

    let mgr = ManagerClient::new(manager_url.clone());
    println!("① syncRulesHash");
    let rules_hash = compute_rules_hash(&exclude);
    println!("   {rules_hash}");

    println!("② POST /v1/builds（提交构建）");
    let create_req: forge_proto::generated::create_build_request::CreateBuildRequest = serde_json::from_value(serde_json::json!({
        "project": project_name,
        "command": ["sh", "-c", "mkdir -p output && printf 'hello from forge phase1 slice\\n' > output/result.txt && cat hello.txt >> output/result.txt"],
        "artifacts": ["output/result.txt"],
        "imageTag": "debian:bookworm-slim",
        "onConflict": "queue",
        "config": {
            "image": {"source": "registry", "image": "debian:bookworm-slim"},
            "mounts": [], "env": {}, "dockerArgs": {},
            "sync": {"exclude": exclude}
        }
    }))
    .context("构造 CreateBuildRequest 失败")?;
    let submit = mgr.submit_build(&device_token, create_req).await.context("提交构建请求失败")?.map_err(|r| anyhow::anyhow!("提交构建被拒绝: {r}"))?;
    let job_id = submit.job_id.to_string();
    let job_secret = submit.job_secret.to_string();
    println!("   jobId={job_id} status={:?}", submit.status);

    let runner_http_url = match &submit.runner {
        Some(r) => r.http_url.clone(),
        None => bail!("提交返回 status={:?} 但没有 runner——阶段 1 的玩具场景假设只有一台 runner，应该立即 leased", submit.status),
    };
    println!("   分配到 runner: {runner_http_url}");

    let runner = HttpRunnerTransport::new(runner_http_url.clone(), runner_http_url.clone(), device_token.clone(), Some(job_secret.clone()));

    println!("③ PUT workspace-init");
    let init_req: forge_proto::generated::workspace_init_request::WorkspaceInitRequest =
        serde_json::from_value(serde_json::json!({"syncRules": {"exclude": exclude}, "syncRulesHash": rules_hash}))?;
    let init_resp = runner.workspace_init(project_name, init_req).await.context("workspace-init 请求失败")?.map_err(|r| anyhow::anyhow!("workspace-init 被拒绝: {r}"))?;
    println!("   manifestVersion={} rebuilt={}", init_resp.manifest_version, init_resp.rebuilt);

    println!("④ 构造全量 tar 并上传");
    let tar = build_full_tar(&project_dir, &exclude_set).context("构造全量 tar 失败")?;
    println!("   {} 个文件，{} 字节", tar.entry_count, tar.len);
    let full_resp =
        runner.full(
            project_name,
            &rules_hash,
            BodySource::file(tar.spool.path().to_path_buf(), tar.len),
            ContentEncoding::Identity,
        ).await.context("上传全量 tar 失败")?.map_err(|r| anyhow::anyhow!("全量 tar 被拒绝: {r}"))?;
    println!("   manifestVersion={}", full_resp.manifest_version);

    println!("⑤ POST reserve（冻结版本）");
    let reserve_req: forge_proto::generated::reserve_request::ReserveRequest =
        serde_json::from_value(serde_json::json!({"jobId": job_id, "jobSecret": job_secret, "manifestVersion": full_resp.manifest_version}))?;
    let reserve_resp = sync::reserve_with_backoff(&runner, project_name, reserve_req, sync::ReserveBackoff::default()).await?;
    println!("   reservationId={}", *reserve_resp.reservation_id);

    println!("⑥ POST ready");
    let ready_req: forge_proto::generated::post_ready_request::PostReadyRequest = serde_json::from_value(serde_json::json!({
        "reservationId": reserve_resp.reservation_id.to_string(),
        "manifestVersion": full_resp.manifest_version,
        "syncStats": {"mode": "full", "files": tar.entry_count, "bytes": tar.len}
    }))?;
    let ready_resp = mgr.ready(&device_token, &job_id, ready_req).await.context("ready 请求失败")?.map_err(|r| anyhow::anyhow!("ready 被拒绝: {r}"))?;
    println!("   status={}", ready_resp.status);

    println!("⑦ GET /v1/builds/:id 轮询（代替 SSE）");
    let snapshot = poll_until_terminal(&mgr, &device_token, &job_id).await?;
    println!("   终态: {:?}", snapshot.status);
    if !matches!(snapshot.status, forge_proto::generated::build_snapshot::BuildSnapshotStatus::Succeeded) {
        bail!("构建没有成功: status={:?} error={:?}", snapshot.status, snapshot.error);
    }

    println!("⑧ pull 产物");
    let out_dir = std::env::temp_dir().join("forge-phase1-slice-outputs");
    tokio::fs::create_dir_all(&out_dir).await?;
    for artifact in &snapshot.artifacts {
        let dest = out_dir.join(artifact.name.to_string());
        println!("   下载 {} ({} bytes, sha256={}) -> {}", *artifact.name, artifact.size, *artifact.sha256, dest.display());
        runner
            .download_artifact(&job_id, artifact.index, None, &dest, &artifact.sha256.to_string())
            .await
            .context("下载产物请求失败")?
            .map_err(|r| anyhow::anyhow!("下载产物被拒绝: {r}"))?;
        println!("   sha256 校验通过");
    }

    println!("✓ 阶段 1 瘦垂直切片端到端跑通");
    for artifact in &snapshot.artifacts {
        let dest = out_dir.join(artifact.name.to_string());
        let content = tokio::fs::read_to_string(&dest).await?;
        println!("--- {} ---\n{content}", dest.display());
    }

    Ok(())
}

async fn poll_until_terminal(mgr: &ManagerClient, device_token: &str, job_id: &str) -> Result<forge_proto::generated::build_snapshot::BuildSnapshot> {
    use forge_proto::generated::build_snapshot::BuildSnapshotStatus as S;
    loop {
        let snapshot = mgr.get_build(device_token, job_id).await.context("查询构建状态失败")?.map_err(|r| anyhow::anyhow!("查询构建被拒绝: {r}"))?;
        println!("   status={:?}", snapshot.status);
        if matches!(snapshot.status, S::Succeeded | S::Failed | S::Canceled) {
            return Ok(snapshot);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

