//! 阶段 2 git 基线路径的端到端演示脚本——跟 `phase1_slice.rs` 同一类定位（**不是** CLI 的
//! 一部分，也不是 QA 的正式 E2E 测试资产），用真实本地 manager + 真实本地 runner + 真实
//! docker + 真实 `git` 二进制，走 register→submit→workspace-init→**sync_via_git（git-refs/
//! git-bundle/git-base）**→（有未提交差异则 changeset）→reserve→ready→poll→result→pull。
//!
//! **跟 phase1 的关键区别**：玩具工程是一个真实 git 仓库，有一个已提交且此后没再碰过的
//! 文件、一个刻意留着不提交的新文件、**外加一个"内容改了但 size/mode 都不变"的已提交
//! 文件**——最后这个是 team-lead 决策改用 `git status --porcelain=v2 -z`（而不是 mtime
//! 版 `sync::manifest::diff()`）之后要求专门验证的场景：mtime 版 diff 在"client 本地 vs
//! runner 刚 checkout 出来"这种跨机器时钟的比较里会漏掉这类改动（内容变了，但 mtime 在
//! 两台机器上从来不是同一回事），git status 版直接问 git 自己，不会漏。三个文件分别
//! 验证"git-base 对齐拿到的是已提交内容"、"未提交新文件靠 changeset 补上"、"已提交文件
//! 的未提交修改不会被 mtime 假信号漏判"三件事都真的发生了，不是接口调用都成功但内容
//! 其实来自别的路径。
//!
//! 跑法（同 phase1_slice 的三步，另开终端起 manager + runner）：
//!
//! ```bash
//! cd manager && FORGE_BOOTSTRAP_KEY=dev-bootstrap-phase2 FORGE_DB_PATH=./data/phase2-slice.db npm run dev
//! curl -s -X POST http://127.0.0.1:7878/v1/devices/register \
//!   -H "Authorization: Bearer dev-bootstrap-phase2" -H "Content-Type: application/json" \
//!   -d '{"hostname":"h","os":"macos"}'
//! cargo run -p forge-runner -- --config /tmp/forge-runner-phase2.toml
//! DEVICE_TOKEN=<上面拿到的 deviceToken> cargo run -p forge-client --example phase2_git_slice -- \
//!   /tmp/forge-toy-git-project
//! ```
//!
//! 玩具工程目录需要预先是一个真实 git 仓库（`git init` + 至少一次 commit），脚本自己不建
//! 仓库——git 基线路径的前提就是"这是一个 git 工程"，用一个脚本自己造的假仓库去测反而
//! 不如让调用者显式准备一个更贴近真实场景。

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use forge_client::api::{HttpRunnerTransport, ManagerClient};
use forge_client::network::transport::{BodySource, RunnerTransport};
use forge_client::gitlocal::{self, GitSyncOutcome};
use forge_client::sync::{self, compute_rules_hash};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::from_default_env()).init();

    let manager_url = std::env::var("MANAGER_URL").unwrap_or_else(|_| "http://127.0.0.1:7878".to_string());
    let device_token = std::env::var("DEVICE_TOKEN").context("需要 DEVICE_TOKEN 环境变量（先手动 POST /v1/devices/register 拿到）")?;
    let project_dir: PathBuf = std::env::args().nth(1).context("用法: phase2_git_slice <玩具 git 工程目录>")?.into();
    let project_name = "phase2-git-toy";

    match gitlocal::resolve(&project_dir).await.context("解析 git 状态失败")? {
        gitlocal::GitStatus::Available(_) => {}
        other => bail!("这个演示脚本要求 <玩具工程目录> 是一个可用的 git 仓库（非 shallow），实际状态: {other:?}"),
    }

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
        "command": ["sh", "-c", "printf 'git slice output:\\n' > output_marker.txt; for f in $(find . -maxdepth 1 -name '*.txt' ! -name 'output_marker.txt'); do cat \"$f\" >> output_marker.txt; done"],
        "artifacts": ["output_marker.txt"],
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
        None => bail!("提交返回 status={:?} 但没有 runner——这个演示假设只有一台 runner，应该立即 leased", submit.status),
    };
    println!("   分配到 runner: {runner_http_url}");
    let runner = HttpRunnerTransport::new(runner_http_url.clone(), runner_http_url.clone(), device_token.clone(), Some(job_secret.clone()));

    println!("③ PUT workspace-init");
    let init_req: forge_proto::generated::workspace_init_request::WorkspaceInitRequest =
        serde_json::from_value(serde_json::json!({"syncRules": {"exclude": exclude}, "syncRulesHash": rules_hash}))?;
    let init_resp = runner.workspace_init(project_name, init_req).await.context("workspace-init 请求失败")?.map_err(|r| anyhow::anyhow!("workspace-init 被拒绝: {r}"))?;
    println!("   manifestVersion={} rebuilt={}", init_resp.manifest_version, init_resp.rebuilt);

    println!("④ git 基线路径（git-refs → [git-bundle] → git-base）");
    let git_outcome = gitlocal::sync_via_git(&runner, project_name, &rules_hash, &project_dir, None).await.context("git 基线同步失败")?;
    let aligned_version = match git_outcome {
        GitSyncOutcome::Aligned { manifest_version } => {
            println!("   对齐成功，manifestVersion={manifest_version}");
            manifest_version
        }
        GitSyncOutcome::FallBackToFullTar { reason } => {
            bail!("git 基线路径放弃、降级到全量 tar：{reason}——这个演示脚本的目的就是验证 git 路径本身，降级说明 git 层出了问题，不是预期结果");
        }
        GitSyncOutcome::NotApplicable { reason } => {
            bail!("GitBase 对齐不适用（{reason}）——本演示脚本针对 git 管理工程，非 git 树应回到正常 reconciliation，不是预期结果");
        }
    };

    println!("⑤ 计算未提交差异（git-base 对齐后这一次，改用 git status --porcelain=v2 -z，不用 mtime 版 manifest diff）");
    // 【team-lead 的决策，替换了这里原来的实现】第一次真实跑通时，这里原来用
    // `sync::diff_manifest`（mtime+size+mode 版）比对本地 manifest 跟 runner 对齐后的
    // manifest，结果发现一个内容/size/mode 三者都跟 runner 对齐后状态完全一致的已提交
    // 文件也被判成了"有差异"——根因是 `git checkout` 把文件 mtime 设成"checkout 那一刻"，
    // 不是提交时间，client 本地 mtime 和 runner 刚 checkout 出来的 mtime 是两台机器上彼时
    // 无关的时钟，mtime 在这个特定比较里从来没提供过真实信号。改成直接问 git 自己
    // "相对 HEAD 有什么变化"（`gitlocal::changed_paths_since_head`），不会有这个问题——
    // 详细的决策过程见 `gitlocal::status` 模块文件头注释。这一步**只在 git-base 刚对齐
    // 之后用**，后续常规同步仍然走 mtime 版 diff（那时双方重新变回"同一台机器跨时间"的
    // 可靠比较）。
    let local = sync::build_local_manifest(&project_dir, &exclude_set).context("构建本地 manifest 失败")?;
    let changed_paths = gitlocal::changed_paths_since_head(&project_dir).await.context("git status 计算变化路径失败")?;
    // 【2026-09-01 删除传播修复同步】这里原来只在 `ignored_untracked` 非空时才拉
    // runner manifest（"git 路径不拉 remote 正是它的性能优势"）。那个"优势"现在被
    // 证明是错的：`diff_via_git_status` 靠 remote 账本发现"从未被 git 跟踪、又已被
    // 删除"的文件的 delete——git 对这种文件完全看不见（不在 tracked_changes 也不在
    // ignored_untracked），省一次 HTTP 的代价是这类删除被静默漏掉。跟真实 CLI/daemon
    // 同一套语义：总是拉。
    let remote = runner
        .manifest(project_name, &rules_hash)
        .await
        .context("拉取 runner manifest 失败")?
        .map_err(|r| anyhow::anyhow!("查询 runner manifest 被拒绝: {r}"))?;
    let diff = gitlocal::diff_via_git_status(&project_dir, &local, &changed_paths, &remote, &exclude_set);
    println!("   upserts={} deletes={}", diff.upserts.len(), diff.deletes.len());
    for p in &diff.upserts {
        println!("     upsert={p}");
    }
    for p in &diff.deletes {
        println!("     delete={p}");
    }

    let (final_version, sync_mode) = if diff.is_empty() {
        println!("   没有未提交差异，跳过 changeset");
        (aligned_version, "git-base")
    } else {
        println!("⑥ 未提交差异非空，POST changeset");
        let build = sync::build_changeset(&project_dir, &local, &diff, aligned_version).context("构造 changeset 失败")?;
        let resp = runner
            .changeset(
                project_name,
                &rules_hash,
                build.meta,
                BodySource::file(build.tar_spool.path().to_path_buf(), build.tar_len),
            )
            .await
            .context("上传 changeset 失败")?
            .map_err(|r| anyhow::anyhow!("changeset 被拒绝: {r}"))?;
        println!("   manifestVersion={}", resp.manifest_version);
        (resp.manifest_version, "incremental")
    };

    println!("⑦ POST reserve（冻结版本）");
    let reserve_req: forge_proto::generated::reserve_request::ReserveRequest =
        serde_json::from_value(serde_json::json!({"jobId": job_id, "jobSecret": job_secret, "manifestVersion": final_version}))?;
    let reserve_resp = sync::reserve_with_backoff(&runner, project_name, reserve_req, sync::ReserveBackoff::default()).await?;
    println!("   reservationId={}", *reserve_resp.reservation_id);

    println!("⑧ POST ready");
    let ready_req: forge_proto::generated::post_ready_request::PostReadyRequest = serde_json::from_value(serde_json::json!({
        "reservationId": reserve_resp.reservation_id.to_string(),
        "manifestVersion": final_version,
        "syncStats": {"mode": sync_mode, "files": diff.upserts.len() as u64, "bytes": 0}
    }))?;
    let ready_resp = mgr.ready(&device_token, &job_id, ready_req).await.context("ready 请求失败")?.map_err(|r| anyhow::anyhow!("ready 被拒绝: {r}"))?;
    println!("   status={}", ready_resp.status);

    println!("⑨ GET /v1/builds/:id 轮询（代替 SSE）");
    let snapshot = poll_until_terminal(&mgr, &device_token, &job_id).await?;
    println!("   终态: {:?}", snapshot.status);
    if !matches!(snapshot.status, forge_proto::generated::build_snapshot::BuildSnapshotStatus::Succeeded) {
        bail!("构建没有成功: status={:?} error={:?}", snapshot.status, snapshot.error);
    }

    println!("⑩ pull 产物");
    let out_dir = std::env::temp_dir().join("forge-phase2-slice-outputs");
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

    println!("✓ 阶段 2 git 基线路径端到端跑通");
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
