//! `forge runners [--all]` —— 只读查询池内 v1 runner 及可用 tags，供排障与定向测试前确认目标机器名。

use clap::Args;
use serde::Serialize;

use crate::api::ManagerClient;
use crate::api::manager::ProjectRunnerSummary;

use super::ExitCode;
use super::output::{Emitter, OutputFormat};

#[derive(Args, Debug)]
pub struct RunnersArgs {
    /// 显示池内全部 v1 runner（默认仅展示满足当前工程 tags 子集匹配的 runner）。
    #[arg(long = "all")]
    pub all: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RunnersOutput<'a> {
    project_tags: &'a [String],
    filtered: bool,
    items: Vec<&'a ProjectRunnerSummary>,
}

/// 与 `manager/src/lib/tags.ts::runnerSatisfiesJobTags` 保持逐字一致的集合语义：
/// 空 `project_tags` 只匹配同样空 `runner_tags` 的 runner；非空时要求 `project_tags ⊆ runner_tags`。
pub(crate) fn runner_matches_project_tags(project_tags: &[String], runner_tags: &[String]) -> bool {
    if project_tags.is_empty() {
        return runner_tags.is_empty();
    }
    project_tags.iter().all(|tag| runner_tags.contains(tag))
}

fn filter_runners<'a>(
    items: &'a [ProjectRunnerSummary],
    project_tags: &[String],
    all: bool,
) -> Vec<&'a ProjectRunnerSummary> {
    if all {
        items.iter().collect()
    } else {
        items
            .iter()
            .filter(|item| runner_matches_project_tags(project_tags, &item.tags))
            .collect()
    }
}

pub async fn run(args: RunnersArgs, output: Option<OutputFormat>) -> ExitCode {
    let emitter = match output {
        Some(OutputFormat::Json) => Emitter::machine(OutputFormat::Json),
        Some(OutputFormat::Ndjson) => {
            eprintln!("✕ runners 只支持 --output json（单文档列表，不是流式事件）");
            return ExitCode::Usage;
        }
        None => Emitter::human(),
    };
    match run_inner(&args, emitter).await {
        Ok(code) => code,
        Err(err) => {
            super::report_infra_failure(&err);
            ExitCode::Infra
        }
    }
}

async fn run_inner(args: &RunnersArgs, emitter: Emitter) -> anyhow::Result<ExitCode> {
    let cwd = std::env::current_dir()?;
    let (_root, project_cfg) = match crate::config::ProjectConfig::discover(&cwd) {
        Ok(found) => found,
        Err(err) => {
            eprintln!("✕ 未找到或无法读取工程配置: {err:#}");
            return Ok(ExitCode::Usage);
        }
    };
    let manager_url = match crate::config::resolve_manager_url(&project_cfg) {
        Ok(url) => url,
        Err(err) => {
            eprintln!("✕ 缺少 manager_url 配置: {err:#}");
            return Ok(ExitCode::Usage);
        }
    };
    let token = match project_cfg.token() {
        Ok(tok) => tok,
        Err(err) => {
            eprintln!("✕ 缺少工程 token 配置: {err:#}");
            return Ok(ExitCode::Usage);
        }
    };
    let mgr = ManagerClient::new(manager_url);
    execute(&mgr, token, &project_cfg.tags, args.all, emitter).await
}

async fn execute(
    mgr: &ManagerClient,
    token: &str,
    project_tags: &[String],
    all: bool,
    emitter: Emitter,
) -> anyhow::Result<ExitCode> {
    let resp = match mgr.list_runners(token).await? {
        Ok(resp) => resp,
        Err(rejected) => {
            eprintln!("✕ 查询 runner 列表被拒绝: {rejected}");
            return Ok(super::exit_codes::exit_code_for_rejected(&rejected));
        }
    };

    let matched = filter_runners(&resp.items, project_tags, all);
    if emitter.is_machine() {
        let payload = RunnersOutput {
            project_tags,
            filtered: !all,
            items: matched,
        };
        if let Err(err) = emitter.json(&payload) {
            eprintln!("✕ 输出 runner 列表失败: {err:#}");
            return Ok(ExitCode::Infra);
        }
        return Ok(ExitCode::Success);
    }

    let total = resp.items.len();
    let tag_desc = if project_tags.is_empty() {
        "（空）".to_string()
    } else {
        format!("[{}]", project_tags.join(", "))
    };
    if all {
        emitter.human_stdout(format!("· 池内共 {total} 台 runner（当前工程 tags：{tag_desc}）。"));
    } else {
        emitter.human_stdout(format!(
            "· 当前工程 tags {tag_desc} 匹配的 runner 共 {} 台（池内共 {total} 台；用 --all 查看全部）。",
            matched.len()
        ));
    }

    if matched.is_empty() {
        emitter.human_stdout("（没有匹配的 runner）");
        return Ok(ExitCode::Success);
    }

    for item in matched {
        emitter.human_stdout(render_row(item));
    }

    Ok(ExitCode::Success)
}

fn render_row(item: &ProjectRunnerSummary) -> String {
    let icon = if item.online { "●" } else { "○" };
    let status = if item.online {
        item.state.as_str()
    } else if item.state == "active" {
        "offline"
    } else {
        item.state.as_str()
    };
    let disk = match item.disk_free_pct {
        Some(pct) => format!("disk={pct:.0}%"),
        None => "disk=-".to_string(),
    };
    let tags = if item.tags.is_empty() {
        "tags=[]".to_string()
    } else {
        format!("tags=[{}]", item.tags.join(", "))
    };
    format!(
        "{icon}  {:<22}  {:<8}  slots={}/{}  {:<9}  {}",
        item.name, status, item.active_jobs, item.max_concurrent, disk, tags
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::test_support::spawn;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::get;
    use axum::{Json, Router};

    fn sample_runner(name: &str, online: bool, state: &str, tags: Vec<&str>) -> ProjectRunnerSummary {
        ProjectRunnerSummary {
            id: format!("run_{name}"),
            name: name.to_string(),
            state: state.to_string(),
            online,
            tags: tags.into_iter().map(str::to_string).collect(),
            active_jobs: 0,
            max_concurrent: 1,
            disk_free_pct: Some(42.0),
        }
    }

    #[test]
    fn filter_matches_subset_and_empty_tag_rules_and_all_flag() {
        let items = vec![
            sample_runner("android-1", true, "active", vec!["acme-app-android", "linux", "android-1"]),
            sample_runner("ios-1", true, "active", vec!["acme-app-ios", "macos", "ios-1"]),
            sample_runner("untagged", true, "active", vec![]),
        ];

        let android = filter_runners(&items, &["acme-app-android".to_string()], false);
        assert_eq!(android.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), vec!["android-1"]);

        // 空 project_tags 只匹配同样空 tags 的 runner（不匹配配了 tags 的机器）
        let empty = filter_runners(&items, &[], false);
        assert_eq!(empty.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), vec!["untagged"]);

        // --all 显示全部
        let all = filter_runners(&items, &["acme-app-android".to_string()], true);
        assert_eq!(all.len(), 3);
    }

    #[test]
    fn render_row_includes_status_slots_disk_and_tags() {
        let row = render_row(&ProjectRunnerSummary {
            id: "run_gl2".to_string(),
            name: "runner-linux-2-forge-a".to_string(),
            state: "active".to_string(),
            online: true,
            tags: vec!["acme-app-android".to_string(), "runner-linux-2".to_string()],
            active_jobs: 1,
            max_concurrent: 2,
            disk_free_pct: Some(25.4),
        });
        assert!(row.starts_with("●"));
        assert!(row.contains("runner-linux-2-forge-a"));
        assert!(row.contains("active"));
        assert!(row.contains("slots=1/2"));
        assert!(row.contains("disk=25%"));
        assert!(row.contains("tags=[acme-app-android, runner-linux-2]"));

        let offline_row = render_row(&ProjectRunnerSummary {
            id: "run_gl5".to_string(),
            name: "runner-mac-2-ios-host".to_string(),
            state: "active".to_string(),
            online: false,
            tags: vec!["acme-app-ios".to_string()],
            active_jobs: 0,
            max_concurrent: 1,
            disk_free_pct: None,
        });
        assert!(offline_row.starts_with("○"));
        assert!(offline_row.contains("offline"));
        assert!(offline_row.contains("disk=-"));
    }

    #[tokio::test]
    async fn execute_queries_endpoint_filters_and_outputs_json() {
        let seen_auth = std::sync::Arc::new(std::sync::Mutex::new(None));
        let seen_auth_clone = seen_auth.clone();
        let router = Router::new().route(
            "/v1/runners",
            get(move |headers: HeaderMap| {
                let seen_auth = seen_auth_clone.clone();
                async move {
                    let auth = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    *seen_auth.lock().unwrap() = auth;
                    Json(serde_json::json!({
                        "items": [
                            {
                                "id": "run_1",
                                "name": "runner-linux-1-forge-a",
                                "state": "active",
                                "online": true,
                                "tags": ["acme-app-android", "runner-linux-1"],
                                "activeJobs": 0,
                                "maxConcurrent": 1,
                                "diskFreePct": 25.0
                            },
                            {
                                "id": "run_4",
                                "name": "runner-mac-1-ios-host",
                                "state": "active",
                                "online": true,
                                "tags": ["acme-app-ios", "runner-mac-1"],
                                "activeJobs": 0,
                                "maxConcurrent": 1,
                                "diskFreePct": 24.0
                            }
                        ]
                    }))
                }
            }),
        );
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);
        let code = execute(
            &mgr,
            "fgp_test_tok",
            &["acme-app-android".to_string()],
            false,
            Emitter::machine(OutputFormat::Json),
        )
        .await
        .unwrap();
        assert_eq!(code, ExitCode::Success);
        assert_eq!(seen_auth.lock().unwrap().as_deref(), Some("Bearer fgp_test_tok"));
    }

    #[tokio::test]
    async fn execute_returns_usage_exit_code_on_401() {
        let router = Router::new().route(
            "/v1/runners",
            get(|| async {
                (
                    StatusCode::UNAUTHORIZED,
                    Json(serde_json::json!({"code": "BAD_TOKEN", "error": "invalid token"})),
                )
                    .into_response()
            }),
        );
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);
        let code = execute(&mgr, "bad_tok", &[], false, Emitter::human()).await.unwrap();
        assert_eq!(code, ExitCode::Usage);
    }
}
