//! `forge inspect <job_id> --output json` —— 单文档快照查询（05-CLI与IDE协议.md §二）。
//!
//! 与 `status` 事件的区别：inspect 是**拉取时点的一次性快照**，返回 manager 的 client-facing
//! `BuildSnapshot`（project token 归属校验通过后才可见），单份 JSON，不是流式事件。
//! 插件用它回答「当前远端 job 是什么状态」，再决定重新订阅 / 取消 / 忽略。

use clap::Args;

use crate::api::ManagerClient;
use crate::cli::output::{Emitter, OutputFormat};
use forge_proto::generated::build_snapshot::{BuildSnapshot, BuildSnapshotStatus};

use super::ExitCode;

#[derive(Args, Debug)]
pub struct InspectArgs {
    /// 要查询的构建 job id。
    pub job_id: String,
}

pub async fn run(args: InspectArgs, output: Option<OutputFormat>) -> ExitCode {
    let emitter = match output {
        Some(OutputFormat::Json) => Emitter::machine(OutputFormat::Json),
        Some(OutputFormat::Ndjson) => {
            // inspect 是单文档快照，ndjson 没有意义——明确拒绝而不是悄悄按 json 输出。
            eprintln!("✕ inspect 只支持 --output json（单文档快照，不是流式事件）");
            return ExitCode::Usage;
        }
        None => Emitter::human(),
    };
    match run_inner(&emitter, &args).await {
        Ok(code) => code,
        Err(err) => {
            super::report_infra_failure(&err);
            ExitCode::Infra
        }
    }
}

async fn run_inner(emitter: &Emitter, args: &InspectArgs) -> anyhow::Result<ExitCode> {
    // 决策 D/E：token 与 manager 地址都随工程走。discover 工程（cwd 向上）拿
    // project 名 + token + manager_url（项目侧唯一来源，缺失即报错指路，不回退全局）。
    let cwd = std::env::current_dir()?;
    let (_root, project_cfg) = match super::discover_project_or_version_gate(
        &cwd,
        Some("定位工程根失败（当前目录及上级都没有 .forge/config.toml 或 gradlew）"),
    )? {
        Ok(found) => found,
        Err(msg) => {
            eprintln!("✕ {msg}");
            return Ok(ExitCode::Usage);
        }
    };
    let mgr = ManagerClient::new(crate::config::resolve_manager_url(&project_cfg)?);
    let token = project_cfg.token()?;
    execute(emitter, args, token, &mgr).await
}

/// 【跟 jobs.rs 的 `execute` 同一个拆分理由】`run_inner` 里读 `~/.forge/`/`.forge/config.toml`
/// 依赖真实文件系统状态，测试只想验证"给定 token 和假 manager，快照映射对不对"。
async fn execute(
    emitter: &Emitter,
    args: &InspectArgs,
    token: &str,
    mgr: &ManagerClient,
) -> anyhow::Result<ExitCode> {
    let snapshot = match mgr.get_build(token, &args.job_id).await? {
        Ok(snapshot) => snapshot,
        Err(rejected) => {
            // 统一退出码规则：结构化拒绝（JOB_NOT_FOUND / 归属校验失败）按默认映射表。
            eprintln!("✕ 查询构建被拒绝: {rejected}");
            return Ok(super::exit_codes::exit_code_for_rejected(&rejected));
        }
    };

    // machine 模式：把 manager 的 client-facing 快照原样序列化成单份 JSON。typify 生成的
    // BuildSnapshot 本身就带 camelCase serde，序列化出来的就是 manager 的响应形状——不另造
    // 一套 inspect 结构体去跟它漂移。human 模式给一个够用的摘要（状态 + runner + 队列位次）。
    // 【S0】json 写失败 = 快照没送到消费方手里，按基础设施失败报（不再静默吞掉）。
    if let Err(err) = emitter.json(&snapshot) {
        eprintln!("✕ 输出构建快照失败: {err:#}");
        return Ok(ExitCode::Infra);
    }

    // human 摘要（machine 模式不打印，stdout 只留 JSON）。
    for line in human_lines(&snapshot) {
        emitter.human_stdout(line);
    }
    Ok(ExitCode::Success)
}

/// 人类摘要的每一行。**刻意做成纯函数**：这次要修的两个缺陷都在文案里，而文案内联在
/// `execute` 里时测试只能断言退出码——**退出码对"说了但说错了"这一类缺陷是完全盲的**
/// （渲染错了它照样 Success）。
fn human_lines(snapshot: &BuildSnapshot) -> Vec<String> {
    let status = format!("{:?}", snapshot.status).to_lowercase();
    let runner = snapshot
        .runner
        .as_ref()
        .map(|r| r.name.to_string())
        .unwrap_or_else(|| "-".to_string());
    let mut lines = vec![format!("{status}  runner={runner}  {}", position_label(snapshot))];
    if let Some(plan) = &snapshot.execution_plan {
        for (index, argv) in plan.before_script.iter().enumerate() { lines.push(format!("准备 {}: {:?}", index + 1, argv)); }
        for (index, argv) in plan.script.iter().enumerate() { lines.push(format!("主步骤 {}: {:?}", index + 1, argv)); }
    }
    lines.extend(super::failure::describe(
        &snapshot.status,
        &super::failure::FailureInfo::of(snapshot),
    ));
    lines
}

/// 🔴 位次那一栏必须**按状态分档**——这一行原来是 `forge inspect` 上唯一一句"说了但说错了"
/// 的话。
///
/// 原实现是 `match (workspaceQueuePosition, runnerQueuePosition) { …, (None,None) => "已分配" }`，
/// 而 manager 对**已经结束的 job** 两个位次都给 null（终态 job 不在任何队列里）⇒ 每一条
/// `succeeded`/`failed`/`canceled` 的历史 job 都会被渲染成「已分配」。用户读到"已分配"会
/// 以为它还占着 runner，下一步动作就是去 `forge cancel` 一个早就结束的任务。
///
/// 判据（§㉞）：**同一个事实在各条路径上必须给出一致的"下一步"**。这里宁可少说一句
/// （终态就报用时），也不许用一个兜底分支去猜。
fn position_label(snapshot: &BuildSnapshot) -> String {
    if super::run::is_terminal(&snapshot.status) {
        // 终态：位次无意义，报"提交→结束"的全程（与 `forge jobs` 的 duration 列同一口径、
        // 同一个格式化函数，不另写一份）。没有 finishedAt 就只说已结束，不编时长。
        return match snapshot.timeline.finished_at {
            Some(finished) => {
                let dur = super::jobs::format_duration_ms(finished.saturating_sub(snapshot.timeline.created_at));
                format!("已结束，用时 {dur}")
            }
            None => "已结束".to_string(),
        };
    }
    // 非终态才谈位次。
    match (
        snapshot.workspace_queue_position,
        snapshot.runner_queue_position,
    ) {
        (Some(w), _) => format!("排队中：workspace 位次 {w}"),
        (_, Some(r)) => format!("排队中：runner 位次 {r}"),
        // 两个位次都没有、但还没终态：可能是刚 assigned/running（manager 只在队列里计数时
        // 给位次）。按状态说清楚它在干什么，而不是笼统一句"已分配"。
        (None, None) => match snapshot.status {
            BuildSnapshotStatus::Running => "构建中".to_string(),
            BuildSnapshotStatus::Assigned => "已分配（不在队列里）".to_string(),
            BuildSnapshotStatus::Syncing => "同步源码中".to_string(),
            BuildSnapshotStatus::Leased => "已分配（正在取租约）".to_string(),
            BuildSnapshotStatus::Ready => "已就绪（等 runner 领取）".to_string(),
            // waiting/queued 之外兜住"还不知道在干什么"：**明说自己不知道**，不猜一个状态。
            _ => "排队中（manager 未给位次）".to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::test_support::spawn;
    use axum::Router;
    use axum::http::StatusCode;
    use axum::routing::get;
    use axum::{Json, response::IntoResponse};

    fn snapshot_body(status: &str) -> serde_json::Value {
        serde_json::json!({
            "jobId": "job_test1", "project": "acme-app", "command": ["true"], "artifacts": [],
            "status": status, "timeline": {"createdAt": 1_700_000_000_u64},
            "jobSecret": "js_test1",
            "runner": {"httpUrl": "http://127.0.0.1:1", "id": "run_test1", "name": "test-runner"},
            "workspaceQueuePosition": null, "runnerQueuePosition": null, "etaSeconds": null,
            "uncertainSince": null, "syncStats": null, "allocationStats": null,
            "executionStats": null, "error": null, "errorCode": null, "jobSecretExpiresAt": null
        })
    }

    /// 把 fixture 解析成真的 `BuildSnapshot`，这样这些测试测的是**渲染函数对协议类型的处理**，
    /// 不是对一段手写字符串的处理（后者会跟协议一起漂移而照样绿）。
    fn snapshot_from(body: serde_json::Value) -> BuildSnapshot {
        serde_json::from_value(body).expect("fixture 应能反序列化成 BuildSnapshot")
    }

    /// 🔴 **终态 job 不许被渲染成「已分配」**（本次修的第二个缺陷）。
    /// 原实现是 `(None,None) => "已分配"` 兜底，而 manager 对终态 job 两个位次都给 null
    /// ⇒ 每一条历史记录都显示"已分配"。用户据此会去 cancel 一个早就结束的任务。
    /// 反证：把 `position_label` 改回那个兜底，三条断言里"不含已分配"当场红。
    #[test]
    fn terminal_jobs_are_never_labelled_as_assigned() {
        for status in ["succeeded", "failed", "canceled", "expired"] {
            let mut body = snapshot_body(status);
            body["timeline"]["finishedAt"] = serde_json::json!(1_700_000_123_000_u64);
            let lines = human_lines(&snapshot_from(body));
            let joined = lines.join("\n");
            assert!(
                !joined.contains("已分配"),
                "`{status}` 是终态，不能显示成『已分配』（那会让人以为还占着 runner），实际:\n{joined}"
            );
            assert!(joined.contains("已结束"), "终态要说明它已经结束了，实际:\n{joined}");
            // createdAt=1_700_000_000_000 → finishedAt=…123_000 ⇒ 2m03s，与 forge jobs 同一口径。
            assert!(joined.contains("2m03s"), "终态要给出用时，实际:\n{joined}");
        }
    }

    /// 没有 finishedAt 的终态（极少见：manager 写了状态还没写时间）⇒ 只说已结束，**不编时长**。
    #[test]
    fn terminal_without_finished_at_says_ended_but_invents_no_duration() {
        let lines = human_lines(&snapshot_from(snapshot_body("canceled")));
        let joined = lines.join("\n");
        assert!(joined.contains("已结束"), "实际:\n{joined}");
        assert!(!joined.contains("用时"), "没有 finishedAt 就不许算一个时长出来，实际:\n{joined}");
    }

    /// 非终态才谈位次；`running` 要说"构建中"而不是"已分配"。
    #[test]
    fn running_without_positions_says_building_not_assigned() {
        let lines = human_lines(&snapshot_from(snapshot_body("running")));
        let joined = lines.join("\n");
        assert!(joined.contains("构建中"), "实际:\n{joined}");
        assert!(!joined.contains("已分配"), "实际:\n{joined}");
    }

    /// 位次存在时仍要报位次（别为了修 bug 把原有信息删掉——那会让"更少的覆盖"也能通过）。
    #[test]
    fn queued_still_reports_position() {
        let mut body = snapshot_body("queued");
        body["runnerQueuePosition"] = serde_json::json!(3);
        let joined = human_lines(&snapshot_from(body)).join("\n");
        assert!(joined.contains("runner 位次 3"), "实际:\n{joined}");
    }

    /// 🔴 **人类路径必须带 errorCode 和下一步**（本次修的第一个缺陷：`IMAGE_FAILED` 在整个
    /// `forge-client` 里出现 0 次 ⇒ 人看到的只有 `failed` 两个字）。
    #[test]
    fn human_summary_of_a_failed_job_carries_the_code_the_raw_text_and_a_next_step() {
        let mut body = snapshot_body("failed");
        body["errorCode"] = serde_json::json!("IMAGE_FAILED");
        body["error"] = serde_json::json!("No such image: acme-build-env:latest");
        body["runnerPhase"] = serde_json::json!("image-build");
        let joined = human_lines(&snapshot_from(body)).join("\n");
        assert!(joined.contains("IMAGE_FAILED"), "协议原码必须出现在人类摘要里，实际:\n{joined}");
        assert!(joined.contains("No such image"), "原文也要照抄，实际:\n{joined}");
        assert!(joined.contains("下一步"), "要给能照做的下一步，实际:\n{joined}");
        assert!(joined.contains("构建镜像阶段"), "阶段是独立事实，实际:\n{joined}");
        // 与 --output json 的一致性：这些信息在机器路径里本来就有 ⇒ 人类路径不许更少
        // （§㉞：同一个事实到各条路径，原因和下一步要一致）。
        assert!(joined.contains("调度已把这台机器判为机器侧失败"), "实际:\n{joined}");
    }

    /// 失败但**没有** errorCode（构建自身非零退出这一大类）⇒ 不许编一个原因，但要给"去看日志"。
    #[test]
    fn failed_without_error_code_points_at_logs_instead_of_guessing() {
        let mut body = snapshot_body("failed");
        body["error"] = serde_json::json!("exit code 1");
        let joined = human_lines(&snapshot_from(body)).join("\n");
        assert!(joined.contains("没有分类信息"), "实际:\n{joined}");
        assert!(joined.contains("forge logs"), "实际:\n{joined}");
    }

    #[tokio::test]
    async fn execute_returns_success_when_get_build_succeeds() {
        let router = Router::new().route(
            "/v1/builds/{id}",
            get(|| async { Json(snapshot_body("succeeded")) }),
        );
        let mgr = ManagerClient::new(spawn(router).await);

        let code = execute(&Emitter::human(), &InspectArgs { job_id: "job_test1".into() }, "tok", &mgr)
            .await
            .expect("请求本身不应失败");
        assert_eq!(code, ExitCode::Success);
    }

    /// 统一退出码规则锁定：归属校验失败 / job 不存在（JOB_NOT_FOUND）→ Usage(2)，不是 Infra。
    #[tokio::test]
    async fn execute_returns_usage_when_get_build_is_rejected() {
        let router = Router::new().route(
            "/v1/builds/{id}",
            get(|| async {
                (
                    StatusCode::NOT_FOUND,
                    Json(serde_json::json!({"error": "not found", "code": "JOB_NOT_FOUND"})),
                )
                    .into_response()
            }),
        );
        let mgr = ManagerClient::new(spawn(router).await);

        let code = execute(&Emitter::human(), &InspectArgs { job_id: "job_test1".into() }, "tok", &mgr)
            .await
            .expect("请求本身不应失败");
        assert_eq!(code, ExitCode::Usage);
    }
}
