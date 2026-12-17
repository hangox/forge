//! `forge report [jobId]`——上传本机客户端诊断报告给 manager（2026-08-27）。
//!
//! **动机**：今天一个 job 失败，job 日志 0 字节、runner 日志无错误、`forge logs` 说"还没有
//! 输出"，排查者只能 SSH 登三台机器逐台比对——同事做不到这件事。目标形态：同事跑
//! `forge report <jobId>` 把这一侧的完整信息传上去，排查者跑 `forge logs <jobId> --client`
//! 直接看到。
//!
//! - `forge report <jobId>`：挂在这次构建的 jobId 上（不新造 id）。`forge run`/`forge pull`/
//!   `forge cancel <jobId>` 等只要带着这个 jobId 运行过，都会往同一份 `.forge/logs/<jobId>.log`
//!   和配套的 `.meta.jsonl` 里写（见 `clientlog.rs`/`report::meta` 文件头），这里原样用同一
//!   个号找回去，收进的是**这个 jobId 下所有独立进程留下的全部记录，不只是最近一次**
//!   （2026-08-27 QA 提前设计评审明确要求的一条：先跑构建、隔很久再单独 `forge pull` 排查，
//!   是两个独立进程，关键信息往往在后者）。
//! - `forge report`（不带参数）：没有 jobId 的失败（`forge register` 失败等）——挑
//!   `.forge/logs/` 下 mtime 最新的一份日志上传。
//!
//! **不做脱敏**：project token、代理密码这类敏感信息会原样出现在 `client.log`/`config.toml`
//! 里——用户明确要求的取舍（内部系统，脱敏反而妨碍定位），不在这里自作主张加过滤。
//!
//! ## 打包与发送的本体不在这里（2026-09-15）
//! 它们搬到了 [`crate::report::upload`]——本机观察台的「上报诊断报告」卡片走的是**同一个**
//! `pack` + `send`。本文件只剩命令面该管的事：解析 cwd / 取 token / 选日志、把结果渲染成
//! 终端文案与退出码。**不要再把打包或发送的逻辑写回这里**：两处各一份的话，"挑哪份日志"
//! 或"413/507/503 怎么分"迟早会漂移，而漂移不会报错（§67 那条纪律）。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Args;

use crate::api::ManagerClient;
use crate::config::ProjectConfig;
use crate::format::format_bytes;
use crate::report::upload::{self, UploadFailure, UploadRequest, UploadSuccess};

use super::output::{Emitter, OutputFormat};
use super::ExitCode;

#[derive(Args, Debug)]
pub struct ReportArgs {
    /// 挂在哪个 job 上；不传 = 上传 `.forge/logs/` 下最新一份日志（没有拿到 jobId 的失败，
    /// 比如 `forge register` 失败）。
    pub job_id: Option<String>,
}

pub async fn run(args: ReportArgs, output: Option<OutputFormat>) -> ExitCode {
    let emitter = match output {
        Some(OutputFormat::Json) => Emitter::machine(OutputFormat::Json),
        Some(OutputFormat::Ndjson) => {
            eprintln!("✕ report 只支持 --output json（单文档结果，不是流式事件）");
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

async fn run_inner(args: &ReportArgs, emitter: Emitter) -> Result<ExitCode> {
    let cwd = std::env::current_dir().context("获取当前目录失败")?;
    let project = ProjectConfig::discover(&cwd).ok();
    let Some((token, manager_url)) = project
        .as_ref()
        // 决策 D/E：token 与 manager 地址都随工程走——`token_and_manager_url` 是这一对的唯一
        // 组装点（`forge debug network` 用的是同一个方法，不是照抄一遍两行解析）。token 缺失是
        // Usage（引导到工程里跑），manager_url 缺失由它内部报错指路（项目侧唯一来源、必填不回退）。
        .map(|(_, cfg)| cfg.token_and_manager_url())
        .transpose()?
    else {
        eprintln!("✕ 当前目录不在一个已配置 token 的 forge 工程内——上传报告需要 project token 鉴权，请在工程根目录下运行");
        return Ok(ExitCode::Usage);
    };

    let Some(log_path) = upload::resolve_log_path(args.job_id.as_deref())? else {
        let dir = crate::clientlog::resolve_log_dir();
        match &args.job_id {
            Some(id) => eprintln!("✕ 没找到 job {id} 的客户端日志（{}/{id}.log 不存在）——这次运行可能没有跑到拿到 jobId 那一步，或者日志已经被清理", dir.display()),
            None => eprintln!("✕ {} 下没有任何客户端日志可上传", dir.display()),
        }
        return Ok(ExitCode::Usage);
    };

    let mgr = ManagerClient::new(manager_url);
    let hostname = crate::hostinfo::hostname().ok();
    // 机器级身份——决策 X 后从 key 文件只读派生（不存在则 None，绝不生成）；损坏时
    // helper 内部 warn 后取 None。不发空串、不编占位值（见 `upload_report` 文档注释）。
    let endpoint_id = crate::network::identity::local_endpoint_id();
    // 🔴 **尽力而为的连通性自诊断（macOS 本地网络隐私策略 LNP）——它失败绝不能让 `forge
    // report` 本身失败。** report 的核心价值是"排查者不用远程访问用户机器就能拿到日志"，
    // 诊断只是锦上添花；反过来（诊断跑不出来就不传报告）是把主次倒过来。所以这里既不 `?`
    // 也不传播：`render_diagnosis` 已经把"跑出了结论 / 本平台不支持 / 诊断没跑成"三种情形
    // 压成一句如实的文本，塞进包里比整个上传失败有用得多。
    //
    // 放在这一层（而不是 `execute` 里）是刻意的：`execute` 是单测覆盖的纯编排层，不该在它
    // 内部发网络请求——测试拿一份现成文本当参数就够了。
    let network_diagnosis = crate::network::diagnostics::render_diagnosis(
        &crate::network::diagnostics::diagnose_current_project(&mgr, &token).await,
    )
    .message;
    execute(args.job_id.as_deref(), &log_path, &project.map(|(root, _)| root), &token, hostname.as_deref(), endpoint_id.as_deref(), &network_diagnosis, &mgr, emitter).await
}

/// 【跟别的命令的 `execute` 同一条拆分理由】`run_inner` 里读 `~/.forge/`/`.forge/config.toml`
/// 依赖真实文件系统状态，测试只想验证"给定一份日志和 token，上传请求打得对不对"。
///
/// `network_diagnosis`：随包带上的连通性自诊断结论文本——**由 `run_inner` 跑好并渲染后传进来**，
/// 本函数只负责装进包 + 打印给人看，自己不发起任何探测（单测因此不需要网络）。
///
/// 打包与发送的本体都在 [`crate::report::upload`]（`pack` → `send`）；本函数只做两件命令面的事：
/// **在发送之前**把"这份包里装了什么"打给用户，以及把结果翻译成终端文案与退出码。
#[allow(clippy::too_many_arguments)]
async fn execute(job_id: Option<&str>, log_path: &Path, project_root: &Option<PathBuf>, token: &str, hostname: Option<&str>, endpoint_id: Option<&str>, network_diagnosis: &str, mgr: &ManagerClient, emitter: Emitter) -> Result<ExitCode> {
    let req = UploadRequest {
        job_id,
        log_path,
        project_root: project_root.as_deref(),
        token,
        hostname,
        endpoint_id,
        network_diagnosis,
    };
    // ⚠️ **先打包、再打这几行、最后才 `send`**，顺序是这段代码的语义本身：`↑ 正在上传诊断报告…`
    // 如果打在上传之后，用户读到的是"上传完成后告诉他在上传"。这也是 `report::upload` 拆成
    // `pack`/`send` 两段的原因（见那个文件的头注）。
    let prepared = upload::pack(&req)?;
    if prepared.truncated {
        emitter.human_stdout("⚠ 日志过大，已截断前面的内容后再上传（保留了末尾部分，包里的 client.log 开头有明确标注，没有静默丢内容）");
    }
    if prepared.in_progress {
        // QA 明确要求：这是一次仍在进行中的构建的快照，不能让排查者误判成"已经跑完的最终
        // 结果"——比如构建其实还在跑、或者进程中途被杀，report 只是拿到了目前为止的记录。
        emitter.human_stdout("⚠ 这是一次仍在进行中的构建的快照（还没有观测到 forge run 结束），后续可能还会有更新");
    }
    // team-lead 明确要求：不做终端 stdout/stderr tee 这条边界，不能只留在源码注释里——
    // 上传的人也该在当下就知道"这份报告里没有 println!/eprintln! 的内容"，不是等排查者
    // 事后打开包才发现。同样的话也写进了 meta.json（`bundle.rs::CLIENT_LOG_CAVEAT`），
    // 两处一起看：上传时提醒上传的人，包里提醒收到包的人。
    emitter.human_stdout("ℹ client.log 只包含完整 tracing 事件（不受 RUST_LOG 门控），不包含终端 println!/eprintln! 打印的内容");
    // 把随包带上的那条连通性自诊断结论也打在终端上——上传的人当场就知道这份报告里有什么。
    // **无论结论是什么都打**（含"全部可达"与"本平台不支持"）：只在异常时打的话，"没看到这一行"
    // 与"压根没跑这项诊断"在用户眼里完全同形（§108：只在一种情况下出现的信号，缺席时分不清
    // 是条件不成立还是探针没跑）。
    emitter.human_stdout(format!("ℹ 这份报告里附带的连通性自诊断：{network_diagnosis}"));
    emitter.human_stdout(format!("↑ 正在上传诊断报告（{}）…", format_bytes(prepared.size_bytes())));

    // 进度：CLI 不报进度（终端上一条 `↑ 正在上传…` 之后卡住几十秒本来就正常，而 CLI 自己
    // 没有渲染进度条的载体）——本机观察台那条路径才传 `Some(..)`。
    let outcome = upload::send(&req, prepared, mgr, None).await?;

    match outcome {
        Ok(success) => {
            print_success(&success, emitter)
        }
        Err(failure) => {
            match &failure {
                // 2026-08-27 QA 真机排查实测发现：网络不可达时上传失败——报错本身是对的（"网络，
                // 视为瞬时"，不是裸的 connection refused），数据也确实安全（日志已经落在本地，
                // 这次上传失败不会清掉它，网络恢复后重跑同一条命令直接成功、无副作用）。
                // **但用户只能靠自己猜到这些**，工具没有主动说——这里在把错误抛出去之前先拦一道。
                // 只对这一类（传输层失败）这么说；507/413/503 那些"重试也不会立刻好"的确定性
                // 拒绝走下面的分支，不会经过这里。
                UploadFailure::Transport(detail) => {
                    eprintln!("✕ {detail}");
                    eprintln!("  日志已保留在本地 {}", log_path.display());
                    eprintln!("  网络恢复后重跑同一条命令即可，不会丢失内容");
                    return Ok(ExitCode::Infra);
                }
                // 413/507/503 要给人看得懂的话，不是裸状态码（team-lead 明确要求）。503 尤其
                // 要说清楚"是服务端没配，不是你的问题"——否则同事会以为自己哪里错了，开始瞎试。
                // ⚠️ 提示语说"找管理员"仍然是对的（用户自己重试救不了 507/503），但后面那句
                // 要按协议修正半句：507/503 在管理员处理（清盘/扩盘/配目录）之后，同一份报告重传
                // **会**成功——协议 ERROR_RETRYABLE 把这两个码标 true，退出码因此按默认表落
                // NotReady(4)（"稍后同样输入重试会成功"），跟 413（TOO_LARGE 语义、retryable
                // false → Usage）分开。这套退出码映射由 `exit_code_for_rejected` 统一决定，
                // 这里不自己编数字。
                UploadFailure::TooLarge(rejected) => eprintln!(
                    "✕ 报告超过服务端单份上限（200MB）——本地已经做过截断仍然超限，这不该发生，请联系 forge 维护者: {rejected}"
                ),
                UploadFailure::StorageFull(rejected) => eprintln!("✕ 服务端报告存储已满，请联系 forge 维护者清理（清理后重传即可）: {rejected}"),
                UploadFailure::StorageUnconfigured(rejected) => eprintln!(
                    "✕ forge report 功能当前不可用：manager 没有配置报告存储目录（这是服务端的配置问题，不是你这边的操作错误），请联系 forge 维护者: {rejected}"
                ),
                UploadFailure::Rejected(rejected) => eprintln!("✕ 上传诊断报告被拒绝: {rejected}"),
            }
            Ok(match failure.into_rejected() {
                Some(rejected) => super::exit_codes::exit_code_for_rejected(&rejected),
                // `Transport` 在上面的分支里已经 return 了；走到这里只可能是将来新增了一种
                // "没有 Rejected 可算"的失败——按基础设施失败报，不编一个退出码。
                None => ExitCode::Infra,
            })
        }
    }
}

/// 成功分支的终端输出（machine 模式那份 JSON 也在这里）。
fn print_success(success: &UploadSuccess, emitter: Emitter) -> Result<ExitCode> {
    // machine 模式：`{reportId, jobId}` 单文档——插件拿 reportId 落会话记录。jobId 用响应里
    // 真正落库的那个（`success.job_id`），不是外层请求想挂的（JOB_NOT_FOUND 退化重传后两者
    // 不同，见 `report::upload::send` 的文档注释）。
    let result = serde_json::json!({
        "reportId": success.report_id,
        "jobId": success.job_id,
    });
    // 【S0】json 写失败 = reportId 没送出去（插件落不了会话记录、排查者找不回报告），
    // 按基础设施失败报，不再静默吞掉。
    if let Err(err) = emitter.json(&result) {
        eprintln!("✕ 输出诊断报告结果失败: {err:#}");
        return Ok(ExitCode::Infra);
    }
    if success.retried_without_job {
        // 这行原来在发送路径里打（那时候还没拿到响应）——搬到这里是为了让"退化重传发生过"
        // 这个事实只有一个来源（`UploadSuccess::retried_without_job`），不用在发送前后各记一次。
        eprintln!("⚠ 这份报告没有挂在请求时的 jobId 上，manager 不认识它，已改成不挂 jobId 重新上传");
    }
    emitter.human_stdout(format!("✓ 已上传（reportId {}）", success.report_id));
    // QA 明确要求：不能只打一个 id 就完事——上传的人和排查者都得知道"接下来怎么办"。
    // 没有 jobId 的场景更要写清楚：这个 reportId 是唯一能找回这份报告的钥匙。
    // `success.job_id` 而不是外层 `job_id`：manager 不认识 jobId 时上面已经退化成"不挂 jobId
    // 重传"，这次响应里真正落库的 `jobId` 是 `None`，得按它来判断。
    match success.job_id.as_deref() {
        Some(jid) => emitter.human_stdout(format!("  查看：forge logs {jid} --client")),
        None => {
            emitter.human_stdout("  这次报告没有挂在任何 jobId 上，只能靠这个 reportId 找回：");
            emitter.human_stdout(format!("  把它发给排查者，对方用 forge logs --report {} 查看", success.report_id));
        }
    }
    Ok(ExitCode::Success)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::test_support::spawn;
    use axum::body::Bytes;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::{Json, Router};

    /// 多数用例不关心诊断文本的内容，只关心"它被原样带下去了"——用一个共享常量，避免每个
    /// 用例各写一遍字面量。**需要断言内容的用例（`execute_carries_the_network_diagnosis_...`）
    /// 自己写字面量**，不引这个常量：否则改常量会顺手改掉那条断言，判据变成同义反复。
    const DIAG_TEXT: &str = "LNP 自诊断：测试用结论";

    fn temp_dir(name: &str) -> PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("forge-client-test-report-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 【任务本体】真实起一个假 manager，验证 `execute` 真的打了 `POST /v1/reports`、
    /// body 是 gzip（能被 `bundle::extract_client_log` 读回原始日志内容）、`job_id`/`hostname`
    /// 有值时分别带 `X-Forge-Job-Id`/`X-Forge-Client-Hostname`。
    #[tokio::test]
    async fn execute_uploads_gzip_body_and_reports_success() {
        let root = temp_dir("execute-success");
        let log_path = root.join("job_x1.log");
        std::fs::write(&log_path, "构建开始\n同步完成\n").unwrap();

        let seen_headers: std::sync::Arc<std::sync::Mutex<(Option<String>, Option<String>)>> = Default::default();
        let router = Router::new().route(
            "/v1/reports",
            post({
                let seen = seen_headers.clone();
                move |headers: HeaderMap, body: Bytes| {
                    let seen = seen.clone();
                    async move {
                        *seen.lock().unwrap() = (
                            headers.get("x-forge-job-id").and_then(|v| v.to_str().ok()).map(str::to_string),
                            headers.get("x-forge-client-hostname").and_then(|v| v.to_str().ok()).map(str::to_string),
                        );
                        let extracted = crate::report::bundle::extract_client_log(&body).expect("body 应该是能被解出 client.log 的 gzip 包");
                        assert_eq!(extracted, "构建开始\n同步完成\n", "上传的 client.log 内容应该跟本地日志文件一致");
                        (StatusCode::CREATED, Json(serde_json::json!({"reportId": "rep_x1", "jobId": "job_x1", "sizeBytes": body.len(), "createdAt": 1_700_000_000_u64})))
                    }
                }
            }),
        );
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);

        let code = execute(Some("job_x1"), &log_path, &Some(root.clone()), "proj-token-1", Some("mac-dev1"), Some("ep_test1"), DIAG_TEXT, &mgr, Emitter::human()).await.expect("上传不应该失败");
        assert_eq!(code, ExitCode::Success);
        assert_eq!(*seen_headers.lock().unwrap(), (Some("job_x1".to_string()), Some("mac-dev1".to_string())));

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 【任务本体，接缝判据】`execute` 必须把调用方跑出来的连通性自诊断文本**原样**带进上传的
    /// 包里（`meta.json.network_diagnosis`）。
    ///
    /// 为什么单独有这一条：`report/bundle.rs` 的单测只能证明"给了它一个字段，它能装进包"，
    /// 证明不了"`forge report` 这条路径真的把诊断结果传下来了"——两步各自都对、接缝上断开时，
    /// 两份单测都还是绿的（§115）。这里直接拿上传请求的 body 解包核对，走的是完整接线。
    ///
    /// ⚠️ 字面量**故意不复用 `DIAG_TEXT`**：复用的话改常量会连带改掉断言，这条测试就变成
    /// 同义反复，永远绿。
    #[tokio::test]
    async fn execute_carries_the_network_diagnosis_into_the_uploaded_bundle() {
        let root = temp_dir("execute-network-diagnosis");
        let log_path = root.join("job_diag.log");
        std::fs::write(&log_path, "log\n").unwrap();

        let captured_body: std::sync::Arc<std::sync::Mutex<Vec<u8>>> = Default::default();
        let router = Router::new().route(
            "/v1/reports",
            post({
                let captured = captured_body.clone();
                move |body: Bytes| {
                    let captured = captured.clone();
                    async move {
                        *captured.lock().unwrap() = body.to_vec();
                        (StatusCode::CREATED, Json(serde_json::json!({"reportId": "rep_diag", "jobId": "job_diag", "sizeBytes": body.len(), "createdAt": 1_700_000_000_u64})))
                    }
                }
            }),
        );
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);

        let diagnosis = "LNP 自诊断：本用例专用的结论文本";
        let code = execute(Some("job_diag"), &log_path, &Some(root.clone()), "proj-token-1", None, None, diagnosis, &mgr, Emitter::human())
            .await
            .expect("上传不应该失败");
        assert_eq!(code, ExitCode::Success);

        let body = captured_body.lock().unwrap().clone();
        let decoder = flate2::read::GzDecoder::new(&body[..]);
        let mut archive = tar::Archive::new(decoder);
        let mut meta_json = None;
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            if entry.path().unwrap().to_string_lossy() == "meta.json" {
                let mut buf = String::new();
                std::io::Read::read_to_string(&mut entry, &mut buf).unwrap();
                meta_json = Some(serde_json::from_str::<serde_json::Value>(&buf).unwrap());
            }
        }
        let meta_json = meta_json.expect("包里应该有 meta.json");
        assert_eq!(
            meta_json["network_diagnosis"], serde_json::json!(diagnosis),
            "上传的包里必须带上这次跑出来的诊断结论（否则排查者拿不到这台机器的连通性现场）"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 【任务本体，2026-08-28 e2e-report 真机实测的真事故】manager 不认识这次带的 jobId
    /// （`JOB_NOT_FOUND`，比如这个"job"从来没有真正提交成功过）时，`execute` 必须自动退化
    /// 成不挂 jobId 重新上传一次，不能让这份诊断信息因为 jobId 无效就彻底白传——这正是
    /// "命令失败了想补传诊断"这个最典型场景当时会撞上的第二条死路（第一条是 mtime 挑错
    /// 文件，见 `resolve_log_path_in_excludes_its_own_session_log...`）。
    #[tokio::test]
    async fn execute_retries_without_job_id_when_manager_rejects_it_as_job_not_found() {
        let root = temp_dir("execute-job-not-found-retry");
        let log_path = root.join("job_ghost.log");
        std::fs::write(&log_path, "从来没有真正提交成功过的 job 留下的日志\n").unwrap();

        let seen_job_id_headers: std::sync::Arc<std::sync::Mutex<Vec<Option<String>>>> = Default::default();
        let router = Router::new().route(
            "/v1/reports",
            post({
                let seen = seen_job_id_headers.clone();
                move |headers: HeaderMap, body: Bytes| {
                    let seen = seen.clone();
                    async move {
                        let job_id_header = headers.get("x-forge-job-id").and_then(|v| v.to_str().ok()).map(str::to_string);
                        seen.lock().unwrap().push(job_id_header.clone());
                        if job_id_header.is_some() {
                            (StatusCode::NOT_FOUND, Json(serde_json::json!({"error": "job 不存在或不属于当前 project: job_ghost", "code": "JOB_NOT_FOUND"}))).into_response()
                        } else {
                            // 重试（不带 jobId）应该成功——`extract_client_log` 能验证 body
                            // 确实是同一份内容，不是重试时不小心传了个空包。
                            let extracted = crate::report::bundle::extract_client_log(&body).expect("重试的 body 也应该是能解出 client.log 的合法 gzip 包");
                            assert_eq!(extracted, "从来没有真正提交成功过的 job 留下的日志\n", "重试应该带着跟第一次完全相同的日志内容，不是一份阉割过的");
                            (StatusCode::CREATED, Json(serde_json::json!({"reportId": "rep_retry", "jobId": null, "sizeBytes": body.len(), "createdAt": 1_700_000_000_u64}))).into_response()
                        }
                    }
                }
            }),
        );
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);

        let code = execute(Some("job_ghost"), &log_path, &Some(root.clone()), "proj-token-1", None, None, DIAG_TEXT, &mgr, Emitter::human()).await.expect("退化重传不应该失败");
        assert_eq!(code, ExitCode::Success, "manager 拒绝了带 jobId 的第一次尝试后，退化重传应该成功");

        let seen = seen_job_id_headers.lock().unwrap();
        assert_eq!(seen.as_slice(), [Some("job_ghost".to_string()), None], "应该先带 jobId 试一次，被拒后再不带 jobId 重试一次，不是别的顺序或次数");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 【任务本体，QA 明确要求】没有 jobId 时上传成功的提示必须把"唯一能找回这份报告的
    /// 方式是这个 reportId"说清楚——这类报告没有 jobId 索引，`forge logs <jobId> --client`
    /// 那条路走不通，`forge logs --report <reportId>` 是唯一入口，不能只打一个 id 就完事。
    /// 这里没法断言 stdout 文本（`execute` 用 `println!` 不是可注入的 writer），但至少锁住
    /// "没有 jobId 时依然返回 Success、且 `job_id: None` 这条路径真的被走到了"。
    #[tokio::test]
    async fn execute_succeeds_without_job_id_when_uploading_a_report_that_has_no_job() {
        let root = temp_dir("execute-no-job");
        let log_path = root.join("sess_orphan.log");
        std::fs::write(&log_path, "register 失败留下的日志\n").unwrap();

        let seen_job_id_header: std::sync::Arc<std::sync::Mutex<Option<String>>> = Default::default();
        let router = Router::new().route(
            "/v1/reports",
            post({
                let seen = seen_job_id_header.clone();
                move |headers: HeaderMap| {
                    let seen = seen.clone();
                    async move {
                        *seen.lock().unwrap() = headers.get("x-forge-job-id").and_then(|v| v.to_str().ok()).map(str::to_string);
                        (StatusCode::CREATED, Json(serde_json::json!({"reportId": "rep_orphan", "jobId": null, "sizeBytes": 10, "createdAt": 1_700_000_000_u64})))
                    }
                }
            }),
        );
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);

        let code = execute(None, &log_path, &None, "proj-token-1", None, None, DIAG_TEXT, &mgr, Emitter::human()).await.expect("上传不应该失败");
        assert_eq!(code, ExitCode::Success);
        assert_eq!(seen_job_id_header.lock().unwrap().as_deref(), None, "没有 jobId 时不该发明一个出来");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 【任务本体，QA 明确要求】网络不可达（传输层失败，`upload_report` 内部 `?` 冒泡出的
    /// `Err`）应该落 `Infra(3)`——跟之前的行为一致，这条测试要守住的是"提示里说清楚了下一步"，
    /// 用退出码间接验证走的是新加的那个显式 `Err(err)` 分支（不是意外落进别的路径）。
    /// 真正的文案内容（"日志已保留在本地"/"网络恢复后重跑同一条命令"）在源码里能读到，
    /// stdout/stderr 不可注入，这条测试验证的是"这条路径确实存在且返回值正确"。
    #[tokio::test]
    async fn execute_returns_infra_when_upload_fails_at_the_network_layer() {
        let root = temp_dir("execute-network-failure");
        let log_path = root.join("job_net.log");
        std::fs::write(&log_path, "log").unwrap();

        // 端口 0 不是一个可连接的地址——`connect` 立刻失败，不需要真的制造网络中断，
        // 确定性地复现"传输层失败"这条路径（跟 `status.rs` 测试同一个手法）。
        let mgr = ManagerClient::new("http://127.0.0.1:0");

        let code = execute(Some("job_net"), &log_path, &Some(root.clone()), "proj-token-1", None, None, DIAG_TEXT, &mgr, Emitter::human())
            .await
            .expect("网络失败不应该让 execute 本身返回 Err——已经在内部拦截并转成 Infra 退出码");
        assert_eq!(code, ExitCode::Infra, "传输层失败应该落 Infra(3)，且不能带崩整个函数");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 【任务本体，QA 挖出的场景】`forge run`（invocation A）和后续独立的 `forge pull`
    /// （invocation B）分别往同一个 `<jobId>.meta.jsonl` 追加过一行——`execute` 上传的报告
    /// 必须两条都收进去，不能因为只认"日志文件本身"就漏掉后一次独立进程的诊断记录。
    #[tokio::test]
    async fn execute_bundles_meta_from_every_invocation_that_touched_the_job() {
        let root = temp_dir("execute-multi-invocation");
        let log_path = root.join("job_multi.log");
        std::fs::write(&log_path, "run 和 pull 各自的输出\n").unwrap();
        let meta_path = crate::report::meta::meta_path_for_log(&log_path);
        let run_line = serde_json::json!({
            "invocation_id": "sess_1_100", "subcommand": "run", "command_line": ["forge", "assembleDebug"],
            "forge_version": "v0.7.7", "os": "macos", "arch": "aarch64", "started_at_ms": 1_000, "exit_code": 0,
            "stage_timings": {}
        });
        let pull_line = serde_json::json!({
            "invocation_id": "sess_2_200", "subcommand": "pull", "command_line": ["forge", "pull", "job_multi"],
            "forge_version": "v0.7.7", "os": "macos", "arch": "aarch64", "started_at_ms": 5_000, "exit_code": 0,
            "stage_timings": {}
        });
        std::fs::write(&meta_path, format!("{run_line}\n{pull_line}\n")).unwrap();

        let captured_body: std::sync::Arc<std::sync::Mutex<Vec<u8>>> = Default::default();
        let router = Router::new().route(
            "/v1/reports",
            post({
                let captured = captured_body.clone();
                move |body: Bytes| {
                    let captured = captured.clone();
                    async move {
                        *captured.lock().unwrap() = body.to_vec();
                        (StatusCode::CREATED, Json(serde_json::json!({"reportId": "rep_multi", "jobId": "job_multi", "sizeBytes": body.len(), "createdAt": 1_700_000_000_u64})))
                    }
                }
            }),
        );
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);

        let code = execute(Some("job_multi"), &log_path, &Some(root.clone()), "proj-token-1", None, None, DIAG_TEXT, &mgr, Emitter::human()).await.expect("上传不应该失败");
        assert_eq!(code, ExitCode::Success);

        let body = captured_body.lock().unwrap().clone();
        let decoder = flate2::read::GzDecoder::new(&body[..]);
        let mut archive = tar::Archive::new(decoder);
        let mut meta_json = None;
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            if entry.path().unwrap().to_string_lossy() == "meta.json" {
                let mut buf = String::new();
                std::io::Read::read_to_string(&mut entry, &mut buf).unwrap();
                meta_json = Some(serde_json::from_str::<serde_json::Value>(&buf).unwrap());
            }
        }
        let meta_json = meta_json.expect("包里应该有 meta.json");
        let invocations = meta_json["invocations"].as_array().expect("invocations 应该是数组");
        assert_eq!(invocations.len(), 2, "run 和 pull 两次独立调用的记录都应该被收进最终上传的报告里");
        let subcommands: Vec<&str> = invocations.iter().map(|v| v["subcommand"].as_str().unwrap()).collect();
        assert!(subcommands.contains(&"run") && subcommands.contains(&"pull"));

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 413 应该落 `Usage(2)`，不是 `Infra(3)`——这是一个确定性拒绝（同样大小的报告重试还是
    /// 会 413），不是瞬时基础设施错误。
    #[tokio::test]
    async fn execute_returns_usage_when_report_is_rejected_as_too_large() {
        let root = temp_dir("execute-413");
        let log_path = root.join("job_x2.log");
        std::fs::write(&log_path, "log").unwrap();

        let router = Router::new().route(
            "/v1/reports",
            post(|| async { (StatusCode::PAYLOAD_TOO_LARGE, Json(serde_json::json!({"error": "太大了", "code": "REPORT_TOO_LARGE"}))) }),
        );
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);

        let code = execute(Some("job_x2"), &log_path, &Some(root.clone()), "proj-token-1", None, None, DIAG_TEXT, &mgr, Emitter::human()).await.expect("请求本身不应失败（4xx 是确定拒绝）");
        assert_eq!(code, ExitCode::Usage);

        let _ = std::fs::remove_dir_all(&root);
    }
}
