//! `forge cancel [job_id]`（docs/client/04）——带 `job_id` 直接取消；不带则取消**本工作目录
//! 上一次提交的那个构建**（读本地 state，不问 manager）。
//!
//! 🔴 **2026-09-03 起不再有"取消本工程最近活跃的 job"这个语义**（用户裁决删除）。
//! 那条路径会去 `GET /v1/builds` 取"最新一条活跃的"，而 project token 全项目共享 ⇒
//! 可能取消同事正在跑的构建。详见 `resolve_job_id` 的文档注释。
//!
//! ```text
//! $ forge cancel
//! ✓ 已取消 job_9ef2…
//! ```

use std::path::Path;

use clap::Args;

use anyhow::Context;
use forge_proto::generated::cancel_build_response::CancelBuildResponseStatus;

use crate::api::ManagerClient;

use super::output::{Emitter, OutputFormat};
use super::ExitCode;

#[derive(Args, Debug)]
pub struct CancelArgs {
    /// 要取消的构建 job id；缺省时取消本工作目录上一次提交的构建。
    pub job_id: Option<String>,
    /// 强制释放（runner uncertain 时）：走 force-release，只有返回 fenced=true 才算成功。
    #[arg(long)]
    pub force: bool,
}

pub async fn run(args: CancelArgs, output: Option<OutputFormat>) -> ExitCode {
    let emitter = match output {
        Some(OutputFormat::Json) => Emitter::machine(OutputFormat::Json),
        Some(OutputFormat::Ndjson) => {
            eprintln!("✕ cancel 只支持 --output json（单文档结果，不是流式事件）");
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

async fn run_inner(args: &CancelArgs, emitter: Emitter) -> anyhow::Result<ExitCode> {
    // 决策 D/E：token 与 manager 地址都随工程走。discover 工程（cwd 向上）拿
    // project 名 + token + manager_url（项目侧唯一来源，缺失即报错指路，不回退全局）。
    let cwd = std::env::current_dir().context("获取当前目录失败")?;
    let (root, project_cfg) = match super::discover_project_or_version_gate(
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
    execute(args, token, &mgr, &root, emitter).await
}

/// 【reviewer 指出的测试缺口，已补】从 `run_inner` 拆出来——理由跟 `jobs.rs::execute` 同一条：
/// "读本地凭据/配置"依赖真实 `~/.forge/`，不值得为了测试去碰全局状态；这次改动真正的风险点
/// （`Err(rejected)` → `ExitCode` 的映射）拆出来之后，测试只需要一个假 `ManagerClient`，
/// 传 `job_id` 直接绕开下面 `None` 分支才会碰的 `std::env::current_dir()`/`ProjectConfig::
/// discover`（同样的道理：不为了测试去 `chdir` 全局工作目录）。
#[allow(clippy::too_many_arguments)]
async fn execute(
    args: &CancelArgs,
    token: &str,
    mgr: &ManagerClient,
    project_root: &Path,
    emitter: Emitter,
) -> anyhow::Result<ExitCode> {
    let job_id = match resolve_job_id(args, project_root)? {
        Some(id) => id,
        None => return Ok(ExitCode::Usage),
    };

    if args.force {
        return execute_force(&job_id, token, mgr, emitter).await;
    }

    match mgr.cancel_build(token, &job_id).await? {
        Ok(resp) => {
            // machine 模式：把 CancelBuildResponse（jobId + status）原样序列化。
            // 【S0】json 写失败 = 这次命令的最终结果没送出去，按基础设施失败报（不再静默吞掉）。
            if let Err(err) = emitter.json(&resp) {
                eprintln!("✕ 输出取消结果失败: {err:#}");
                return Ok(ExitCode::Infra);
            }
            match resp.status {
                CancelBuildResponseStatus::Canceled => emitter.human_stdout(format!("✓ 已取消 {job_id}")),
                // docs/client/04「Ctrl+C 在排队/构建中」的同一条语义：容器已经起来时，取消是
                // 异步的（manager 要等 runner 真的停掉容器才算数）——如实告诉用户"已经在停"，
                // 不是谎称"已经取消"。
                CancelBuildResponseStatus::CancelRequested => {
                    emitter.human_stdout(format!("✓ 已请求取消 {job_id}（构建可能仍在停止中）"))
                }
            }
            Ok(ExitCode::Success)
        }
        // 【统一退出码规则，team-lead 决策】结构化拒绝按默认映射表（cli/exit_codes.rs）。
        Err(rejected) => {
            eprintln!("✕ 取消被拒绝: {rejected}");
            Ok(super::exit_codes::exit_code_for_rejected(&rejected))
        }
    }
}

/// `--force`：强制释放 runner uncertain 的 job。**唯一成功判据是 force-release 返回
/// `fenced=true`**（ADR-07：只有 force-release 返回 fenced=true 才显示已强制取消）。
/// 返回 `{jobId, status:"canceled", fenced:true}` 单文档 JSON（manager 的 ForceReleaseResponse
/// 只有 status+fenced，没有 jobId，这里补上 jobId 让插件知道取消的是哪个）。
async fn execute_force(
    job_id: &str,
    token: &str,
    mgr: &ManagerClient,
    emitter: Emitter,
) -> anyhow::Result<ExitCode> {
    match mgr.force_release(token, job_id).await? {
        Ok(resp) => {
            if !resp.fenced {
                // schema 里 fenced 是 const true（typify 生成了 bool，运行时可能拿到 false）——
                // 拿到 false 说明协议假设被打破，按 Infra 报，而不是谎称已强制取消。
                eprintln!("✕ force-release 返回 fenced=false（协议假设被打破）——job {job_id} 未被强制释放");
                return Ok(ExitCode::Infra);
            }
            let result = serde_json::json!({
                "jobId": job_id,
                "status": "canceled",
                "fenced": true,
            });
            // 【S0】json 写失败 = 插件拿不到"已强制释放"这个最终结果，按基础设施失败报。
            if let Err(err) = emitter.json(&result) {
                eprintln!("✕ 输出强制释放结果失败: {err:#}");
                return Ok(ExitCode::Infra);
            }
            emitter.human_stdout(format!("✓ 已强制释放 {job_id}（fenced）"));
            Ok(ExitCode::Success)
        }
        // 统一退出码规则：NOT_UNCERTAIN 等确定性拒绝按默认映射表（NOT_UNCERTAIN → Usage(2)）。
        Err(rejected) => {
            eprintln!("✕ 强制释放被拒绝: {rejected}");
            Ok(super::exit_codes::exit_code_for_rejected(&rejected))
        }
    }
}

/// 解析这次要取消的 job id。**三档，跟 `cli/pull.rs::resolve_job_id` 是同一套形态**
/// （§67：已经做对的那一处就是参照实现，不发明第二种）：
///
/// ```text
/// ① 显式 job id                  ⇒ 用它
/// ② 无参数 + 本目录有 last_job_id ⇒ 用它（读【本地】state，不问 manager）
/// ③ 无参数 + 本目录无记录         ⇒ 报错，要求带 job id
/// ```
///
/// 🔴 **2026-09-03 用户裁决：删掉原来那条「问 manager 要本项目最近一条活跃 job」的路径。**
/// 不是"过滤得不够细"，是**这个形态本身就是错的**。用户原话：「你要知道你的 job ID 是什么
/// 才可以取消吧？你这个东西本来就很危险的，不应该发生这种事情。」
///
/// 被删掉那条路径的实际危害：`GET /v1/builds` 只按 projectId 过滤，而 project token 是
/// 全项目共享的（多台机器同一个 token）⇒ **此刻最新的活跃 job 是同事的，`forge cancel`
/// 就取消同事正在跑的构建**。跟 2026-09-03 那次"pull 拿到别人的产物"同一个根因（共享
/// token + 列表无归属过滤），但后果是破坏性的（别人的构建被杀）而不是只拿错数据，
/// 且受害者只看到 job 变 `canceled`、无从追查是谁干的。
///
/// **本地 state 在结构上不可能是别人的**（`~/.forge/state/<sha256(本目录绝对路径)>.toml`，
/// 只由本机 `forge run` 成功提交时写入）——这是这次换形态的全部理由。
///
/// ⚠️ **③ 是显式报错，不是静默失效**，这一点是有意的：换目录之后 cancel 找不到目标时，
/// 如果只说"没有正在进行的构建"，用户会以为构建已经结束了，**而它可能还在烧 runner**。
/// 所以文案必须给出下一步能照抄的命令（有测试钉住这一点）。
///
/// 返回 `Ok(None)` = 已经把该说的话打印给用户了，调用方直接以 Usage 退出。
fn resolve_job_id(args: &CancelArgs, project_root: &Path) -> anyhow::Result<Option<String>> {
    if let Some(id) = &args.job_id {
        return Ok(Some(id.clone()));
    }

    // `--force` 仍然要求显式 job id。**这不是漏改，是有意保留的一处不对称**：force-release
    // 会 fence 掉 runner 的一个 epoch，比普通取消重得多；原注释的深层判据（"强制释放需要
    // 明确知道目标是哪个 job"）在换成本地 state 之后依然成立——`last_job_id` 虽然结构上
    // 一定是本目录的，但仍然是"工具替你挑的"，不是用户亲手确认过的那一个。
    // ⇒ 放宽它属于把一个破坏性操作变得更宽松，不在本次授权范围内。
    if args.force {
        eprintln!("✕ --force 需要显式指定 <job_id>（强制释放会 fence runner，不能作用于工具替你挑的目标）");
        return Ok(None);
    }

    match crate::state::WorkspaceState::last_job_id_for(project_root)? {
        Some(id) => {
            // 说清楚"这个 id 是哪来的"——省略参数时用户没有亲手输入 id，必须让他能核对。
            eprintln!("· 未指定 job id，使用本工作目录上一次提交的构建：{id}");
            Ok(Some(id))
        }
        None => {
            // 🔴 这三行的措辞有测试钉住。判据：**用户读完知道下一步该敲什么**——
            // "没找到活跃构建"做不到这一点，而且会让人误以为构建已经结束了。
            eprintln!("✕ 本工作目录没有提交过构建记录，无法确定要取消哪一个。");
            eprintln!("  请显式指定：forge cancel <job_id>");
            eprintln!("  用 forge jobs 查看本机器提交的构建（--all 查看全项目）。");
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ⚠️ 2026-09-03 这里删掉了两条测试（`is_active_distinguishes_terminal_from_non_terminal_states`
    // 和 `most_recent_active_job_propagates_rejected_instead_of_swallowing_it`）。
    // **删除理由是它们的被测对象整个不存在了**（`is_active` / `most_recent_active_job` 随
    // "问 manager 要最近活跃 job"那条路径一起删除），不是它们失败了、也不是为了让 CI 变绿。
    // 留着会是编译错误（引用已删除的函数）。⇒ 按 §㊱，改测试语义这件事需要另一个人独立复核：
    // 判据是「这两个函数在当前代码里还存在吗」——`grep -c most_recent_active_job` 应为 0。

    // 【reviewer 指出的测试缺口，已补】以下几条直接对 `execute` 断言最终 `ExitCode`，
    // 之前完全没有测试锁住"响应内容 → 退出码"这条映射。显式传 `job_id` 绕开
    // `std::env::current_dir()`/`ProjectConfig::discover`——不为了测试去 `chdir` 全局
    // 工作目录（跟不为了测本地凭据去改 `$HOME` 是同一条理由）。

    use crate::api::test_support::spawn;
    use axum::Router;
    use axum::http::StatusCode;
    use axum::routing::{delete, get};
    use axum::{Json, response::IntoResponse};

    /// 显式传了 `job_id` 的用例里 `project_root` 走不到（`resolve_job_id` 第一档就返回了），
    /// 给一个刻意不存在的路径——**万一哪天它真被读了，测试会以"读不到 state"的形式炸出来，
    /// 而不是悄悄读到跑测试那台机器上的真实 `~/.forge/state/`**。
    fn unused_root() -> &'static Path {
        Path::new("/nonexistent/forge-cancel-test-root")
    }

    fn cancel_args(job_id: &str) -> CancelArgs {
        CancelArgs {
            job_id: Some(job_id.to_string()),
            force: false,
        }
    }

    #[tokio::test]
    async fn execute_returns_success_when_cancel_build_succeeds() {
        let router = Router::new().route(
            "/v1/builds/{id}",
            delete(|| async {
                Json(serde_json::json!({"jobId": "job_test1", "status": "canceled"}))
            }),
        );
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);

        let code = execute(&cancel_args("job_test1"), "test-token", &mgr, unused_root(), Emitter::human())
            .await
            .expect("不应该出错");
        assert_eq!(code, ExitCode::Success);
    }

    /// 【统一退出码规则锁定】这正是这次改动实际改掉的那条分支（改之前是 `Infra`）——
    /// 悄悄改回去编译不会报错，只有跑真实二进制或者这条测试才会发现。
    #[tokio::test]
    async fn execute_returns_usage_when_cancel_build_is_rejected() {
        let router = Router::new().route(
            "/v1/builds/{id}",
            delete(|| async { (StatusCode::CONFLICT, Json(serde_json::json!({"error": "already terminal", "code": "ALREADY_TERMINAL"}))).into_response() }),
        );
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);

        let code = execute(&cancel_args("job_test1"), "test-token", &mgr, unused_root(), Emitter::human())
            .await
            .expect("请求本身不应失败（4xx 是确定拒绝，不是传输错误）");
        assert_eq!(code, ExitCode::Usage);
    }

    /// 【T6 --force 反证】`--force` 必须调用 `/v1/builds/{id}/force-release`，只有返回
    /// `fenced=true` 才算成功——只调用普通 DELETE 的笨实现必须被这条测试拦住（它会去
    /// 打不存在的 force-release 路由、或拿普通 cancel 的响应冒充 fenced，都会被下面断言抓出来）。
    #[tokio::test]
    async fn execute_force_calls_force_release_and_requires_fenced() {
        let router = Router::new().route(
            "/v1/builds/{id}/force-release",
            axum::routing::post(|| async {
                Json(serde_json::json!({"status": "canceled", "fenced": true}))
            }),
        );
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);

        let args = CancelArgs { job_id: Some("job_test1".to_string()), force: true };
        let code = execute(&args, "test-token", &mgr, unused_root(), Emitter::human())
            .await
            .expect("不应该出错");
        assert_eq!(code, ExitCode::Success);
    }

    /// 【T6 --force 反证另一半】force-release 返回 `fenced=false`（协议假设被打破）时
    /// 不能谎称"已强制取消"，落 Infra(3)。
    #[tokio::test]
    async fn execute_force_returns_infra_when_fenced_is_false() {
        let router = Router::new().route(
            "/v1/builds/{id}/force-release",
            axum::routing::post(|| async {
                Json(serde_json::json!({"status": "canceled", "fenced": false}))
            }),
        );
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);

        let args = CancelArgs { job_id: Some("job_test1".to_string()), force: true };
        let code = execute(&args, "test-token", &mgr, unused_root(), Emitter::human())
            .await
            .expect("请求本身不应失败");
        assert_eq!(code, ExitCode::Infra);
    }

    /// 🔴 **这条测试要钉的不是"过滤对不对"，是那次调用根本不发生。**
    ///
    /// 2026-09-03 用户裁决删掉「问 manager 要本项目最近一条活跃 job」那条路径。删掉之后，
    /// 过滤逻辑写对了但调用还在，是最容易被下一个人"优化"回来的形态——所以断言的是
    /// **`GET /v1/builds` 这个路由一次都没有被打到**，而不是断言它返回了什么。
    ///
    /// 反证：改回旧实现（无参数时 `most_recent_active_job(mgr, token)`）⇒ 计数变成 1 ⇒ 本条变红。
    /// 已实测验证过红绿两侧。
    #[tokio::test]
    async fn execute_without_job_id_never_asks_manager_for_the_build_list() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let list_hits = Arc::new(AtomicUsize::new(0));
        let counter = list_hits.clone();
        let router = Router::new()
            .route(
                "/v1/builds",
                get(move || {
                    let counter = counter.clone();
                    async move {
                        counter.fetch_add(1, Ordering::SeqCst);
                        // 故意返回一条"看起来很像用户想取消的"活跃 job：旧实现会挑中它并去
                        // DELETE 掉，于是这条测试在旧实现上不仅计数非 0，行为也确实是错的。
                        Json(serde_json::json!({"items": [{
                            "jobId": "job_someoneelse", "project": "p", "command": ["x"],
                            "status": "running", "createdAt": 1
                        }]}))
                    }
                }),
            )
            .route(
                "/v1/builds/{id}",
                delete(|| async { Json(serde_json::json!({"jobId": "job_x", "status": "canceled"})) }),
            );
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);

        let args = CancelArgs { job_id: None, force: false };
        // 一个刻意不存在的工作目录 ⇒ 本地无 state ⇒ 走第三档（报错要求显式 id）。
        // **无论走第二档还是第三档，都不该去问 manager**——这正是本条断言的内容。
        let code = execute(&args, "test-token", &mgr, unused_root(), Emitter::human())
            .await
            .expect("请求本身不应失败");

        assert_eq!(
            list_hits.load(Ordering::SeqCst),
            0,
            "forge cancel 不带参数时【绝不能】去问 manager 要构建列表——那条路径会取消同事的构建"
        );
        assert_eq!(code, ExitCode::Usage, "本目录没有构建记录时应当报用法错误，不是静默成功");
    }

    /// `--force` 不带 job id 时仍然要求显式指定（有意保留的不对称，见 `resolve_job_id`）。
    /// 同样断言它不去问 manager。
    #[tokio::test]
    async fn execute_force_without_job_id_is_rejected_and_asks_manager_nothing() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let router = Router::new().route(
            "/v1/builds",
            get(move || {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Json(serde_json::json!({"items": []}))
                }
            }),
        );
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);

        let args = CancelArgs { job_id: None, force: true };
        let code = execute(&args, "test-token", &mgr, unused_root(), Emitter::human())
            .await
            .expect("请求本身不应失败");
        assert_eq!(code, ExitCode::Usage);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }
}
