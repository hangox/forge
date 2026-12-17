//! git 基线路径的编排（docs/client/03「git bundle negotiation」④⑤，把 `bundle.rs` 的本地
//! 原语跟 runner 的三个 git 端点接起来）：①GET refs → ②③本地过滤+打包（`bundle.rs`）→
//! ④POST git-bundle（`422 BUNDLE_INVALID` 退化重推一次）→ ⑤POST git-base
//! （`409 NEED_OBJECTS` 回到②重新协商一次、`409 CHECKOUT_CONFLICT` 放弃 git 层）。
//!
//! **调用前提**：调用方已经用 `gitlocal::resolve()` 确认过 git 层可用（`GitStatus::
//! Available`）——这个函数不重新做那层判断，`project_root` 直接传给本地 git 命令的
//! `-C`，不需要额外传 `GitDirs`（`git -C <worktree 内任意路径>` 会自己找到正确的
//! common_dir，不需要调用方替它算好，见 `resolve.rs` 文件头"git 是权威解析器"的同一条
//! 理由——手动传 git_dir/common_dir 反而多一处可能传错的地方）。

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result, anyhow, bail};

use crate::network::transport::{BodySource, RunnerTransport};
use crate::sync::progress::ByteMeter;
use crate::sync::{ReserveBackoff, retry_transient_workspace};

use super::bundle;

// 【已知未解决的边界，不假装处理了】`RunnerClient` 内部的 `reqwest::Client` 是所有方法共用
// 同一个 30s 超时（`api/mod.rs::DEFAULT_REQUEST_TIMEOUT`），这里的 `git_bundle`/`full` 上传
// 对大仓库（docs 提到 acme-app 全量 bundle 7.6G）可能远超 30s——阶段 0 建那个共享 client 时
// 就已经是这个特征，不是这批引入的新问题，这里也没有单独给它加超时豁免（那需要
// `RunnerClient` 支持按调用覆盖超时，是一个真实的设计改动，不是这条编排函数该顺手做的
// 事）。先如实标注，不假装已经解决。

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitSyncOutcome {
    /// git-base 成功对齐到某个 commit，`manifest_version` 是对齐后 runner 重建的版本——
    /// 调用方接下来该做 manifest 比对，把"对齐后到现在"的未提交差异当 changeset 推
    /// （docs④⑤"拉新 manifest → 计算未提交差异 → changeset"）。
    Aligned { manifest_version: u64 },
    /// git 层放弃（bundle 退化重推仍败，或 `CHECKOUT_CONFLICT`）——调用方应该走全量 tar，
    /// 不是把这当成硬错误中断整个同步。
    FallBackToFullTar { reason: String },
    /// 远端已有非 git 管理树，GitBase 对齐不适用。调用方应走正常 manifest reconciliation
    /// （changeset 路径），不走 full tar，不替换远端 src/。
    NotApplicable { reason: String },
}

pub async fn sync_via_git(
    runner: &dyn RunnerTransport,
    project: &str,
    rules_hash: &str,
    project_root: &Path,
    meter: Option<Arc<ByteMeter>>,
) -> Result<GitSyncOutcome> {
    let head = bundle::head_commit(project_root).await.context("读取本地 HEAD 失败")?;

    // docs⑤「NEED_OBJECTS → 回到 ③（一次；防循环）」——最多两轮：第一轮正常协商，
    // 第二轮只在 NEED_OBJECTS 时触发，触发过一次之后不管结果如何都不再进第三轮。
    //
    // 【维护陷阱，reviewer 实测复现过】下面 `0..2` 和第 59 行的 `attempt == 0`，看起来像
    // 两道独立防线，实测证明不是——单独放宽任一处（循环上限改成 0..5，或去掉
    // `attempt == 0` guard），另一处没改的那个照样把重试次数锁在同一个上限，行为完全
    // 不变。这两处是同一个常量（"重试一次"）的两种表达，不是互相独立的双重保险。将来
    // 如果要改成"重试 N 次"，必须**同时**改 `0..2` → `0..(N+1)` 和 `attempt == 0` →
    // `attempt < N`——改漏一个不会报错、现有测试也测不出来（测试验证的是 N=1 这个具体
    // 场景，不会验证"改了 N 之后两处是否同步跟上"）。
    for attempt in 0..2 {
        let refs_resp = runner.git_refs(project).await.context("查询 git refs 失败")?.map_err(|r| anyhow!("git refs 被拒绝: {r}"))?;
        let remote_tips = refs_resp.refs;

        if !bundle::head_already_known(&head, &remote_tips) {
            match push_bundle(runner, project, rules_hash, project_root, &remote_tips, meter.clone()).await? {
                PushOutcome::Applied => {}
                PushOutcome::GiveUp(reason) => return Ok(GitSyncOutcome::FallBackToFullTar { reason }),
            }
        }

        let git_base_req: forge_proto::generated::git_base_request::GitBaseRequest =
            serde_json::from_value(serde_json::json!({"baseCommit": head})).context("构造 GitBaseRequest 失败")?;
        match retry_transient_workspace("git-base", ReserveBackoff::default(), || {
            runner.git_base(project, rules_hash, git_base_req.clone())
        })
        .await
        .context("git-base 请求失败")?
        {
            Ok(resp) => return Ok(GitSyncOutcome::Aligned { manifest_version: resp.manifest_version }),
            Err(rejected) if rejected.code.as_deref() == Some("NEED_OBJECTS") && attempt == 0 => {
                tracing::info!(project, "git-base 报 NEED_OBJECTS，回到 refs 协商重新推一次 bundle（只重试这一次）");
                continue;
            }
            Err(rejected) if rejected.code.as_deref() == Some("CHECKOUT_CONFLICT") => {
                let detail = rejected.message.trim();
                let reason = if detail.is_empty() {
                    "CHECKOUT_CONFLICT：本地未提交改动与 checkout 冲突".to_string()
                } else if detail.starts_with("CHECKOUT_CONFLICT") {
                    detail.to_string()
                } else {
                    format!("CHECKOUT_CONFLICT：{detail}")
                };
                return Ok(GitSyncOutcome::FallBackToFullTar { reason });
            }
            Err(rejected) if rejected.code.as_deref() == Some("NON_GIT_WORKSPACE") => {
                return Ok(GitSyncOutcome::NotApplicable { reason: "远端已有非 git 管理树，GitBase 对齐不适用".to_string() });
            }
            Err(rejected) => bail!("git-base 被拒绝: {rejected}"),
        }
    }

    bail!("git-base 在 NEED_OBJECTS 重试一次之后仍然失败——放弃，防止无限循环（docs「回到 ③（一次；防循环）」）")
}

enum PushOutcome {
    Applied,
    GiveUp(String),
}

/// docs②③④：过滤本地已知的 tips → 打包 bundle → 推送，`422 BUNDLE_INVALID` 时退化成
/// 自包含 bundle 重推一次，仍败就放弃 git 层。拆成独立函数纯粹是让 `sync_via_git` 的主
/// 循环不至于因为这段"退化重试"逻辑显得更难读——不是不同的职责边界。
async fn push_bundle(
    runner: &dyn RunnerTransport,
    project: &str,
    rules_hash: &str,
    project_root: &Path,
    remote_tips: &std::collections::HashMap<String, String>,
    meter: Option<Arc<ByteMeter>>,
) -> Result<PushOutcome> {
    let known = bundle::known_locally(project_root, remote_tips).await.context("过滤本地已知 tips 失败")?;
    if runner.kind() == crate::network::transport::TransportKind::Iroh
        && let Some(meter) = &meter
    {
        meter.set_preparation_expected(true);
    }
    let bundle_path = temp_bundle_path();
    match bundle::create_bundle(project_root, &bundle_path, &known).await.context("构造 bundle 失败")? {
        bundle::BundleCreateOutcome::NothingToBundle => {
            if let Some(meter) = &meter {
                meter.set_preparation_expected(false);
            }
            // 【#33】HEAD 不是任何 ref 的 tip（checkout 到历史中间某个 commit——逐提交
            // 回放的常态），但它的全部可达历史已经被 `known` 覆盖——语义上等价于
            // `head_already_known=true` 命中时的效果：远端早就有了，不需要推送任何东西，
            // 直接让调用方（`sync_via_git`）继续走 git-base 对齐即可。没有文件产出，
            // 不需要清理。
            return Ok(PushOutcome::Applied);
        }
        bundle::BundleCreateOutcome::Created => {}
    }
    let result = upload_bundle(runner, project, rules_hash, &bundle_path, meter.clone()).await;
    let _ = tokio::fs::remove_file(&bundle_path).await;
    let rejected = match result? {
        Ok(()) => return Ok(PushOutcome::Applied),
        Err(rejected) if rejected.code.as_deref() == Some("BUNDLE_INVALID") => rejected,
        Err(rejected) => bail!("git-bundle 被拒绝: {rejected}"),
    };
    tracing::warn!(project, %rejected, "git-bundle 报 BUNDLE_INVALID，退化为自包含全量 bundle 重推一次");
    if runner.kind() == crate::network::transport::TransportKind::Iroh
        && let Some(meter) = &meter
    {
        meter.set_preparation_expected(true);
    }

    // docs④「422 BUNDLE_INVALID → 退化：bundle create HEAD（自包含）重推一次 → 仍败 →
    // 放弃 git 层，全量 tar」——`exclude_tips` 传空切片就是自包含写法（跟 create_bundle
    // 「T' 为空 = 自包含全量」同一条语义，不是另写一个"自包含"分支）。自包含 bundle
    // （exclude_tips 为空）理论上只有 HEAD 自己完全没有任何可达提交时才会撞上
    // `NothingToBundle`（一个空仓库），极端情况但不是不可能，同样按"远端已经有了、
    // 不需要推送"处理，不特殊化。
    let fallback_bundle_path = temp_bundle_path();
    match bundle::create_bundle(project_root, &fallback_bundle_path, &[]).await.context("构造自包含 bundle 失败")? {
        bundle::BundleCreateOutcome::NothingToBundle => {
            if let Some(m) = &meter {
                m.set_preparation_expected(false);
            }
            return Ok(PushOutcome::Applied);
        }
        bundle::BundleCreateOutcome::Created => {}
    }
    let fallback_result = upload_bundle(runner, project, rules_hash, &fallback_bundle_path, meter.clone()).await;
    let _ = tokio::fs::remove_file(&fallback_bundle_path).await;
    match fallback_result? {
        Ok(()) => Ok(PushOutcome::Applied),
        Err(rejected) => Ok(PushOutcome::GiveUp(format!("BUNDLE_INVALID，自包含重推仍被拒绝: {rejected}"))),
    }
}

async fn upload_bundle(
    runner: &dyn RunnerTransport,
    project: &str,
    rules_hash: &str,
    bundle_path: &Path,
    meter: Option<Arc<ByteMeter>>,
) -> Result<Result<(), crate::api::Rejected>> {
    // #29：不在这里把整个 bundle 读进内存了——`BodySource::File` 让 transport 自己流式发送
    // （HTTP 侧的 `ReaderStream` + `reqwest::Body::wrap_stream`），acme-app 7.6G 级别的全量
    // bootstrap bundle 也不会把内存占满。"body 太大导致连接被中途拒绝"这种失败模式的清晰化
    // 提示也在 `git_bundle` 内部做（`describe_bundle_send_failure`），这里不需要重复处理。
    let length = tokio::fs::metadata(bundle_path)
        .await
        .with_context(|| format!("读取 bundle 文件大小失败: {}", bundle_path.display()))?
        .len();
    if let Some(meter) = &meter {
        meter.reset_sent();
    }
    let body = BodySource::file(bundle_path.to_path_buf(), length);
    let body = if runner.kind() == crate::network::transport::TransportKind::Iroh {
        body.with_optional_meter(meter)
    } else {
        body
    };
    let outcome = runner
        .git_bundle(project, rules_hash, body)
        .await
        .context("上传 bundle 请求失败")?;
    Ok(outcome.map(|_resp| ()))
}

fn temp_bundle_path() -> std::path::PathBuf {
    static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
    let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!("forge-bundle-{}-{id}.bundle", std::process::id()))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::process::Command as StdCommand;
    use std::sync::Mutex;

    use axum::extract::Path as AxumPath;
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use axum::{Json, Router};

    use super::*;
    use crate::api::HttpRunnerTransport;
    use crate::api::test_support::spawn;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("forge-client-test-orchestrate-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = StdCommand::new("git").arg("-C").arg(dir).args(args).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t").status().unwrap();
        assert!(status.success(), "git {args:?} 应该成功");
    }

    fn init_repo_with_one_commit(name: &str) -> (std::path::PathBuf, String) {
        let dir = temp_dir(name);
        git(&dir, &["init", "-q"]);
        std::fs::write(dir.join("a.txt"), "hello").unwrap();
        git(&dir, &["add", "a.txt"]);
        git(&dir, &["commit", "-q", "-m", "init"]);
        let head = String::from_utf8(StdCommand::new("git").arg("-C").arg(&dir).args(["rev-parse", "HEAD"]).output().unwrap().stdout).unwrap().trim().to_string();
        (dir, head)
    }

    /// 一个响应队列——每次对应端点被调用就从队头弹一个，弹空了就用最后一个重复（避免
    /// 测试因为"到底该调几次"这种细节而 panic on None，各测试自己在断言里核对调用次数）。
    #[derive(Clone)]
    struct RespQueue<T>(std::sync::Arc<Mutex<Vec<T>>>);
    impl<T: Clone> RespQueue<T> {
        fn new(items: Vec<T>) -> Self {
            Self(std::sync::Arc::new(Mutex::new(items)))
        }
        fn next(&self) -> T {
            let mut items = self.0.lock().unwrap();
            if items.len() > 1 { items.remove(0) } else { items[0].clone() }
        }
    }

    #[derive(Clone)]
    enum FakeReply {
        GitBaseOk { manifest_version: u64 },
        GitBaseRejected { status: u16, code: &'static str },
        GitBaseRejectedWithMessage { status: u16, code: &'static str, message: &'static str },
        BundleOk,
        BundleRejected { status: u16, code: &'static str },
    }

    struct FakeServer {
        refs: HashMap<String, String>,
        bundle_replies: RespQueue<FakeReply>,
        git_base_replies: RespQueue<FakeReply>,
        bundle_calls: std::sync::Arc<AtomicUsize>,
        git_base_calls: std::sync::Arc<AtomicUsize>,
        refs_calls: std::sync::Arc<AtomicUsize>,
    }

    async fn spawn_fake_runner(server: FakeServer) -> HttpRunnerTransport {
        let refs = server.refs;
        let bundle_replies = server.bundle_replies;
        let git_base_replies = server.git_base_replies;
        let bundle_calls = server.bundle_calls;
        let git_base_calls = server.git_base_calls;
        let refs_calls = server.refs_calls;

        let router = Router::new()
            .route(
                "/v1/sync/{project}/git/refs",
                get(move |AxumPath(_): AxumPath<String>| {
                    let refs = refs.clone();
                    let refs_calls = refs_calls.clone();
                    async move {
                        refs_calls.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"refs": refs}))
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/git-bundle",
                post(move |AxumPath(_): AxumPath<String>, _body: axum::body::Bytes| {
                    let bundle_replies = bundle_replies.clone();
                    let bundle_calls = bundle_calls.clone();
                    async move {
                        bundle_calls.fetch_add(1, Ordering::SeqCst);
                        match bundle_replies.next() {
                            FakeReply::BundleOk => Json(serde_json::json!({"applied": true, "tip": "cccd3a8"})).into_response(),
                            FakeReply::BundleRejected { status, code } => {
                                (axum::http::StatusCode::from_u16(status).unwrap(), Json(serde_json::json!({"error": "rejected", "code": code}))).into_response()
                            }
                            _ => unreachable!("bundle_replies 队列里混进了非 bundle 回复"),
                        }
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/git-base",
                post(move |AxumPath(_): AxumPath<String>, Json(_body): Json<serde_json::Value>| {
                    let git_base_replies = git_base_replies.clone();
                    let git_base_calls = git_base_calls.clone();
                    async move {
                        git_base_calls.fetch_add(1, Ordering::SeqCst);
                        match git_base_replies.next() {
                            FakeReply::GitBaseOk { manifest_version } => Json(serde_json::json!({"manifestVersion": manifest_version})).into_response(),
                            FakeReply::GitBaseRejected { status, code } => {
                                (axum::http::StatusCode::from_u16(status).unwrap(), Json(serde_json::json!({"error": "rejected", "code": code}))).into_response()
                            }
                            FakeReply::GitBaseRejectedWithMessage { status, code, message } => {
                                (axum::http::StatusCode::from_u16(status).unwrap(), Json(serde_json::json!({"error": message, "code": code}))).into_response()
                            }
                            _ => unreachable!("git_base_replies 队列里混进了非 git-base 回复"),
                        }
                    }
                }),
            );
        let base = spawn(router).await;
        HttpRunnerTransport::new(base, "run_test", "dev-token-1", None)
    }

    #[tokio::test]
    async fn head_already_known_skips_bundle_push_and_goes_straight_to_git_base() {
        let (dir, head) = init_repo_with_one_commit("known-head");
        let mut refs = HashMap::new();
        refs.insert("refs/forge/dev_x".to_string(), head.clone());

        let bundle_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let git_base_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let runner = spawn_fake_runner(FakeServer {
            refs,
            bundle_replies: RespQueue::new(vec![FakeReply::BundleOk]),
            git_base_replies: RespQueue::new(vec![FakeReply::GitBaseOk { manifest_version: 5 }]),
            bundle_calls: bundle_calls.clone(),
            git_base_calls: git_base_calls.clone(),
            refs_calls: std::sync::Arc::new(AtomicUsize::new(0)),
        })
        .await;

        let outcome = sync_via_git(&runner, "acme-app", "sha256:abc", &dir, None).await.expect("不应失败");
        assert_eq!(outcome, GitSyncOutcome::Aligned { manifest_version: 5 });
        assert_eq!(bundle_calls.load(Ordering::SeqCst), 0, "HEAD 已经在 runner 已知的 tips 里，不应该推 bundle");
        assert_eq!(git_base_calls.load(Ordering::SeqCst), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 🔴 守卫测试（team-lead 点名，2026-08-31）：方案 A（被动重开）的安全性**完全悬在**
    /// `sync_via_git` 那句 `if !bundle::head_already_known(...)` 上——而它跟 `cli/run.rs` 的重开壳
    /// 之间没有任何机械联系。这条测试把两者串起来：构造「bundle 已在远端」→ 触发一次
    /// capability 过期重开（第一次 `run` 返回 `SessionRejectedError{CapabilityExpired}`）→
    /// 第二次 `run` 走**真实的** `sync_via_git`，断言 `git_bundle` 从未被调用（0 次）。
    ///
    /// 它要拦的负优化：哪天有人动了 `head_already_known`（或 runner 侧 ref 的落定时机），
    /// 重开后的重跑会把 22 分钟 bundle 再传一遍——而且只在真实长同步场景才发作、验收时极难
    /// 发现（表现跟"修复前卡住"几乎一样）。没有这条，那个负优化会静默回来。
    #[tokio::test]
    async fn reopen_after_capability_expiry_does_not_reupload_a_known_bundle() {
        use crate::network::session::SessionRejectedError;
        use forge_proto::data_plane::DataErrorCode;

        let (dir, head) = init_repo_with_one_commit("reopen-known-bundle");
        let mut refs = HashMap::new();
        refs.insert("refs/forge/dev_x".to_string(), head.clone());

        let bundle_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let git_base_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let makes = std::sync::Arc::new(AtomicUsize::new(0));
        let runs = std::sync::Arc::new(AtomicUsize::new(0));

        // make：每次产出一个全新 fake runner（模拟重建 session）。refs 每次都已含 head——即
        // "bundle 已经落在 runner 上"这个前提状态。
        let result: anyhow::Result<GitSyncOutcome> = crate::cli::run::with_capability_reopen(
            {
                let bundle_calls = bundle_calls.clone();
                let git_base_calls = git_base_calls.clone();
                let makes = makes.clone();
                let refs = refs.clone();
                move || {
                    let bundle_calls = bundle_calls.clone();
                    let git_base_calls = git_base_calls.clone();
                    let makes = makes.clone();
                    let refs = refs.clone();
                    async move {
                        makes.fetch_add(1, Ordering::SeqCst);
                        Ok(spawn_fake_runner(FakeServer {
                            refs,
                            bundle_replies: RespQueue::new(vec![FakeReply::BundleOk]), // 永不该被弹
                            git_base_replies: RespQueue::new(vec![FakeReply::GitBaseOk { manifest_version: 5 }]),
                            bundle_calls,
                            git_base_calls,
                            refs_calls: std::sync::Arc::new(AtomicUsize::new(0)),
                        })
                        .await)
                    }
                }
            },
            {
                let dir = dir.clone();
                let runs = runs.clone();
                // 【生产漏传缺陷止血方案第③层第②步】`run` 的签名从拿走 `HttpRunnerTransport`
                // 所有权改成借用——这里必须用真正的 `async move |args| { .. }` 闭包字面量
                // 语法，不能写成"普通闭包返回一个 async 块"（`move |args| { async move {..} }`），
                // 后者在这个"闭包体要在 .await 期间继续持有借用参数"的场景下编译不过（rustc:
                // "lifetime may not live long enough"）。`sync_via_git` 本来就只要
                // `&dyn RunnerTransport`，`&HttpRunnerTransport` 直接强制转换，不需要再手写
                // 一次 `&`。
                async move |transport: &HttpRunnerTransport| {
                    // 第一次 run：session 已过期（真机形态：bundle 传完后下一条新 stream 被拒）。
                    // 第二次 run：走真实 sync_via_git——它必须先 git_refs、发现 head 已知、跳过
                    // push_bundle，否则这里会推 bundle、bundle_calls 变 1、下面的断言红掉。
                    if runs.fetch_add(1, Ordering::SeqCst) == 0 {
                        Err(SessionRejectedError {
                            code: DataErrorCode::CapabilityExpired,
                            retryable: false,
                            message: "session 已到期".into(),
                        }
                        .into())
                    } else {
                        sync_via_git(transport, "acme-app", "sha256:abc", &dir, None).await
                    }
                }
            },
            // 这条测试关心的是"重开逻辑+git 层是否跳过重传"，不关心 transport 关闭行为——
            // `HttpRunnerTransport` 也没有网络资源需要优雅关闭（真正需要的是 `SelectedTransport`
            // 的 Iroh 变体，这里传空操作。
            |_transport: HttpRunnerTransport| async {},
            3,
        )
        .await;

        assert_eq!(
            result.expect("第二次 sync 应成功"),
            GitSyncOutcome::Aligned { manifest_version: 5 }
        );
        assert_eq!(makes.load(Ordering::SeqCst), 2, "过期后应重建一次 transport（make 调 2 次）");
        assert_eq!(
            bundle_calls.load(Ordering::SeqCst),
            0,
            "bundle 已在远端时，重开后的重跑绝不能再次推 bundle——否则 22 分钟会被重传"
        );
        assert_eq!(git_base_calls.load(Ordering::SeqCst), 1, "只有第二次 sync 才真正走到 git_base");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #33 核心回归——deploy-runner 真实环境复测发现的阻塞性 bug（阶段③每一个 checkpoint
    /// 都会撞上）：HEAD 不是任何 ref 的 tip（checkout 到历史中间某个 commit——逐提交回放
    /// 的常态，也是"切到旧 commit 再构建"的日常场景），但它的全部可达历史已经被 runner
    /// 已知的某个 tip 完全覆盖（`base` 是 `tip` 的祖先）时，`head_already_known` 判据本身
    /// 命中不了（HEAD ≠ tip），会走到 `push_bundle`；`known_locally` 把这个 tip 判成本地
    /// 已知，`create_bundle` 因此撞上 "Refusing to create empty bundle"——**不应该硬
    /// 失败**，应该跟 `head_already_known` 命中时效果等价，直接跳过推送、走 git-base。
    #[tokio::test]
    async fn head_is_a_non_tip_commit_fully_covered_by_a_known_tip_skips_bundle_push_via_nothing_to_bundle() {
        let dir = temp_dir("non-tip-head-covered");
        git(&dir, &["init", "-q"]);
        std::fs::write(dir.join("a.txt"), "base").unwrap();
        git(&dir, &["add", "a.txt"]);
        git(&dir, &["commit", "-q", "-m", "base"]);
        let base = String::from_utf8(StdCommand::new("git").arg("-C").arg(&dir).args(["rev-parse", "HEAD"]).output().unwrap().stdout).unwrap().trim().to_string();
        std::fs::write(dir.join("b.txt"), "tip").unwrap();
        git(&dir, &["add", "b.txt"]);
        git(&dir, &["commit", "-q", "-m", "tip"]);
        let tip = String::from_utf8(StdCommand::new("git").arg("-C").arg(&dir).args(["rev-parse", "HEAD"]).output().unwrap().stdout).unwrap().trim().to_string();
        git(&dir, &["checkout", "-q", "--detach", &base]); // HEAD 现在是 base，不是任何 ref 的 tip（逐提交回放的真实姿势）

        let mut refs = HashMap::new();
        refs.insert("refs/forge/dev_x".to_string(), tip); // 远端已知的 tip 覆盖了 HEAD(base) 的全部可达历史

        let bundle_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let git_base_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let runner = spawn_fake_runner(FakeServer {
            refs,
            bundle_replies: RespQueue::new(vec![FakeReply::BundleOk]), // 不应该被调用，纯占位
            git_base_replies: RespQueue::new(vec![FakeReply::GitBaseOk { manifest_version: 9 }]),
            bundle_calls: bundle_calls.clone(),
            git_base_calls: git_base_calls.clone(),
            refs_calls: std::sync::Arc::new(AtomicUsize::new(0)),
        })
        .await;

        let outcome = sync_via_git(&runner, "acme-app", "sha256:abc", &dir, None).await.expect("HEAD 全部历史已被已知 tip 覆盖时不应该硬失败——这正是 #33 要修的 bug");
        assert_eq!(outcome, GitSyncOutcome::Aligned { manifest_version: 9 });
        assert_eq!(bundle_calls.load(Ordering::SeqCst), 0, "git bundle create 本地就该识别出 NothingToBundle，根本不应该发起 HTTP 上传");
        assert_eq!(git_base_calls.load(Ordering::SeqCst), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn head_unknown_pushes_bundle_then_git_base_succeeds() {
        let (dir, _head) = init_repo_with_one_commit("unknown-head");

        let bundle_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let git_base_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let runner = spawn_fake_runner(FakeServer {
            refs: HashMap::new(), // runner 完全没见过这个 repo——HEAD 不在其中
            bundle_replies: RespQueue::new(vec![FakeReply::BundleOk]),
            git_base_replies: RespQueue::new(vec![FakeReply::GitBaseOk { manifest_version: 1 }]),
            bundle_calls: bundle_calls.clone(),
            git_base_calls: git_base_calls.clone(),
            refs_calls: std::sync::Arc::new(AtomicUsize::new(0)),
        })
        .await;

        let outcome = sync_via_git(&runner, "acme-app", "sha256:abc", &dir, None).await.expect("不应失败");
        assert_eq!(outcome, GitSyncOutcome::Aligned { manifest_version: 1 });
        assert_eq!(bundle_calls.load(Ordering::SeqCst), 1, "HEAD 未知，应该推一次 bundle");
        assert_eq!(git_base_calls.load(Ordering::SeqCst), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn bundle_invalid_degrades_to_self_contained_retry_and_succeeds() {
        let (dir, _head) = init_repo_with_one_commit("bundle-degrade-success");

        let bundle_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let runner = spawn_fake_runner(FakeServer {
            refs: HashMap::new(),
            bundle_replies: RespQueue::new(vec![FakeReply::BundleRejected { status: 422, code: "BUNDLE_INVALID" }, FakeReply::BundleOk]),
            git_base_replies: RespQueue::new(vec![FakeReply::GitBaseOk { manifest_version: 2 }]),
            bundle_calls: bundle_calls.clone(),
            git_base_calls: std::sync::Arc::new(AtomicUsize::new(0)),
            refs_calls: std::sync::Arc::new(AtomicUsize::new(0)),
        })
        .await;

        let outcome = sync_via_git(&runner, "acme-app", "sha256:abc", &dir, None).await.expect("退化重推一次之后应该成功");
        assert_eq!(outcome, GitSyncOutcome::Aligned { manifest_version: 2 });
        assert_eq!(bundle_calls.load(Ordering::SeqCst), 2, "第一次 BUNDLE_INVALID，应该恰好退化重推一次");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn bundle_invalid_twice_falls_back_to_full_tar() {
        let (dir, _head) = init_repo_with_one_commit("bundle-degrade-fail");

        let bundle_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let runner = spawn_fake_runner(FakeServer {
            refs: HashMap::new(),
            bundle_replies: RespQueue::new(vec![FakeReply::BundleRejected { status: 422, code: "BUNDLE_INVALID" }]),
            git_base_replies: RespQueue::new(vec![FakeReply::GitBaseOk { manifest_version: 99 }]), // 不应该被调到
            bundle_calls: bundle_calls.clone(),
            git_base_calls: std::sync::Arc::new(AtomicUsize::new(0)),
            refs_calls: std::sync::Arc::new(AtomicUsize::new(0)),
        })
        .await;

        let outcome = sync_via_git(&runner, "acme-app", "sha256:abc", &dir, None).await.expect("不应该是硬错误，应该是 FallBackToFullTar");
        match outcome {
            GitSyncOutcome::FallBackToFullTar { reason } => assert!(reason.contains("BUNDLE_INVALID"), "降级理由应该提到 BUNDLE_INVALID，实际: {reason}"),
            other => panic!("两次 BUNDLE_INVALID 之后应该放弃 git 层降级到全量 tar，实际: {other:?}"),
        }
        assert_eq!(bundle_calls.load(Ordering::SeqCst), 2, "自包含重推仍失败之后不应该有第三次尝试");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn checkout_conflict_falls_back_to_full_tar_without_retrying() {
        let (dir, head) = init_repo_with_one_commit("checkout-conflict");
        let mut refs = HashMap::new();
        refs.insert("refs/forge/dev_x".to_string(), head);

        let git_base_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let runner = spawn_fake_runner(FakeServer {
            refs,
            bundle_replies: RespQueue::new(vec![FakeReply::BundleOk]),
            git_base_replies: RespQueue::new(vec![FakeReply::GitBaseRejected { status: 409, code: "CHECKOUT_CONFLICT" }]),
            bundle_calls: std::sync::Arc::new(AtomicUsize::new(0)),
            git_base_calls: git_base_calls.clone(),
            refs_calls: std::sync::Arc::new(AtomicUsize::new(0)),
        })
        .await;

        let outcome = sync_via_git(&runner, "acme-app", "sha256:abc", &dir, None).await.expect("不应该是硬错误");
        match outcome {
            GitSyncOutcome::FallBackToFullTar { reason } => assert!(reason.contains("CHECKOUT_CONFLICT")),
            other => panic!("CHECKOUT_CONFLICT 应该直接降级到全量 tar，不重试，实际: {other:?}"),
        }
        assert_eq!(git_base_calls.load(Ordering::SeqCst), 1, "CHECKOUT_CONFLICT 不该重试");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn need_objects_retries_the_negotiation_exactly_once_then_gives_up_if_still_failing() {
        let (dir, head) = init_repo_with_one_commit("need-objects-persistent");
        let mut refs = HashMap::new();
        refs.insert("refs/forge/dev_x".to_string(), head);

        let refs_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let git_base_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let runner = spawn_fake_runner(FakeServer {
            refs,
            bundle_replies: RespQueue::new(vec![FakeReply::BundleOk]),
            git_base_replies: RespQueue::new(vec![FakeReply::GitBaseRejected { status: 409, code: "NEED_OBJECTS" }]),
            bundle_calls: std::sync::Arc::new(AtomicUsize::new(0)),
            git_base_calls: git_base_calls.clone(),
            refs_calls: refs_calls.clone(),
        })
        .await;

        let result = sync_via_git(&runner, "acme-app", "sha256:abc", &dir, None).await;
        assert!(result.is_err(), "持续 NEED_OBJECTS 应该在重试一次之后放弃，不是无限循环");
        assert_eq!(refs_calls.load(Ordering::SeqCst), 2, "应该恰好协商两轮：第一轮 + NEED_OBJECTS 触发的重试那一轮");
        assert_eq!(git_base_calls.load(Ordering::SeqCst), 2, "git-base 应该恰好被调两次，不多不少（防循环的核心断言）");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn need_objects_retries_once_and_succeeds_on_second_attempt() {
        let (dir, head) = init_repo_with_one_commit("need-objects-recovers");
        let mut refs = HashMap::new();
        refs.insert("refs/forge/dev_x".to_string(), head);

        let runner = spawn_fake_runner(FakeServer {
            refs,
            bundle_replies: RespQueue::new(vec![FakeReply::BundleOk]),
            git_base_replies: RespQueue::new(vec![FakeReply::GitBaseRejected { status: 409, code: "NEED_OBJECTS" }, FakeReply::GitBaseOk { manifest_version: 7 }]),
            bundle_calls: std::sync::Arc::new(AtomicUsize::new(0)),
            git_base_calls: std::sync::Arc::new(AtomicUsize::new(0)),
            refs_calls: std::sync::Arc::new(AtomicUsize::new(0)),
        })
        .await;

        let outcome = sync_via_git(&runner, "acme-app", "sha256:abc", &dir, None).await.expect("第二轮应该成功");
        assert_eq!(outcome, GitSyncOutcome::Aligned { manifest_version: 7 });

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn checkout_conflict_preserves_server_detail_and_falls_back_when_empty() {
        let (dir, head) = init_repo_with_one_commit("checkout-conflict-detail");
        let mut refs = HashMap::new();
        refs.insert("refs/forge/dev_x".to_string(), head);

        let runner_with_detail = spawn_fake_runner(FakeServer {
            refs: refs.clone(),
            bundle_replies: RespQueue::new(vec![FakeReply::BundleOk]),
            git_base_replies: RespQueue::new(vec![FakeReply::GitBaseRejectedWithMessage {
                status: 409,
                code: "CHECKOUT_CONFLICT",
                message: "checkout 冲突: Your local changes would be overwritten",
            }]),
            bundle_calls: std::sync::Arc::new(AtomicUsize::new(0)),
            git_base_calls: std::sync::Arc::new(AtomicUsize::new(0)),
            refs_calls: std::sync::Arc::new(AtomicUsize::new(0)),
        })
        .await;
        let outcome = sync_via_git(&runner_with_detail, "acme-app", "sha256:abc", &dir, None).await.unwrap();
        assert_eq!(
            outcome,
            GitSyncOutcome::FallBackToFullTar {
                reason: "CHECKOUT_CONFLICT：checkout 冲突: Your local changes would be overwritten".to_string(),
            }
        );

        let runner_prefixed = spawn_fake_runner(FakeServer {
            refs: refs.clone(),
            bundle_replies: RespQueue::new(vec![FakeReply::BundleOk]),
            git_base_replies: RespQueue::new(vec![FakeReply::GitBaseRejectedWithMessage {
                status: 409,
                code: "CHECKOUT_CONFLICT",
                message: "CHECKOUT_CONFLICT: already prefixed",
            }]),
            bundle_calls: std::sync::Arc::new(AtomicUsize::new(0)),
            git_base_calls: std::sync::Arc::new(AtomicUsize::new(0)),
            refs_calls: std::sync::Arc::new(AtomicUsize::new(0)),
        })
        .await;
        let outcome_prefixed = sync_via_git(&runner_prefixed, "acme-app", "sha256:abc", &dir, None).await.unwrap();
        assert_eq!(
            outcome_prefixed,
            GitSyncOutcome::FallBackToFullTar {
                reason: "CHECKOUT_CONFLICT: already prefixed".to_string(),
            }
        );

        let runner_empty = spawn_fake_runner(FakeServer {
            refs,
            bundle_replies: RespQueue::new(vec![FakeReply::BundleOk]),
            git_base_replies: RespQueue::new(vec![FakeReply::GitBaseRejectedWithMessage {
                status: 409,
                code: "CHECKOUT_CONFLICT",
                message: "   \n  ",
            }]),
            bundle_calls: std::sync::Arc::new(AtomicUsize::new(0)),
            git_base_calls: std::sync::Arc::new(AtomicUsize::new(0)),
            refs_calls: std::sync::Arc::new(AtomicUsize::new(0)),
        })
        .await;
        let outcome_empty = sync_via_git(&runner_empty, "acme-app", "sha256:abc", &dir, None).await.unwrap();
        assert_eq!(
            outcome_empty,
            GitSyncOutcome::FallBackToFullTar {
                reason: "CHECKOUT_CONFLICT：本地未提交改动与 checkout 冲突".to_string(),
            }
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn git_base_internal_error_returns_err_with_detail_and_never_falls_back() {
        let (dir, head) = init_repo_with_one_commit("internal-repo-corrupt");
        let mut refs = HashMap::new();
        refs.insert("refs/forge/dev_x".to_string(), head.clone());

        let detail = "runner bare 仓库对象损坏（需运维修复或重建）: error: packed object abc is corrupt";
        let git_base_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let runner = spawn_fake_runner(FakeServer {
            refs: refs.clone(),
            bundle_replies: RespQueue::new(vec![FakeReply::BundleOk]),
            git_base_replies: RespQueue::new(vec![FakeReply::GitBaseRejectedWithMessage {
                status: 500,
                code: "INTERNAL",
                message: detail,
            }]),
            bundle_calls: std::sync::Arc::new(AtomicUsize::new(0)),
            git_base_calls: git_base_calls.clone(),
            refs_calls: std::sync::Arc::new(AtomicUsize::new(0)),
        })
        .await;

        let err = sync_via_git(&runner, "acme-app", "sha256:abc", &dir, None)
            .await
            .expect_err("git-base 返回 HTTP 500 INTERNAL 时绝不能降级 FallBackToFullTar");
        let msg = format!("{err:#}");
        assert!(msg.contains("runner bare 仓库对象损坏"), "错误链应包含服务端损坏提示，实际: {msg}");
        assert!(msg.contains("packed object abc is corrupt"), "错误链应包含具体损坏详情，实际: {msg}");
        assert_eq!(git_base_calls.load(Ordering::SeqCst), 1, "INTERNAL 不应被当成瞬态工作区锁重试");

        // 同时验证 Iroh 数据面返回 `INTERNAL`（即使携带 retryable=true）时的行为：不重试、不降级，保留服务端消息。
        struct DataPlaneInternalStub {
            head: String,
            detail: String,
            calls: std::sync::Arc<AtomicUsize>,
        }

        #[async_trait::async_trait]
        impl crate::network::transport::RunnerTransport for DataPlaneInternalStub {
            fn runner_id(&self) -> &str {
                "run_iroh_stub"
            }
            fn kind(&self) -> crate::network::transport::TransportKind {
                crate::network::transport::TransportKind::Iroh
            }
            async fn workspace_init(
                &self,
                _project: &str,
                _req: forge_proto::generated::workspace_init_request::WorkspaceInitRequest,
            ) -> anyhow::Result<std::result::Result<forge_proto::generated::workspace_init_response::WorkspaceInitResponse, crate::api::Rejected>> {
                unreachable!()
            }
            async fn manifest_version(
                &self,
                _project: &str,
                _rules_hash: &str,
            ) -> anyhow::Result<std::result::Result<forge_proto::generated::manifest_version_response::ManifestVersionResponse, crate::api::Rejected>> {
                unreachable!()
            }
            async fn manifest(
                &self,
                _project: &str,
                _rules_hash: &str,
            ) -> anyhow::Result<std::result::Result<forge_proto::generated::manifest_response::ManifestResponse, crate::api::Rejected>> {
                unreachable!()
            }
            async fn changeset(
                &self,
                _project: &str,
                _rules_hash: &str,
                _meta: forge_proto::generated::changeset_meta::ChangesetMeta,
                _tar: crate::network::transport::BodySource,
            ) -> anyhow::Result<std::result::Result<forge_proto::generated::changeset_response::ChangesetResponse, crate::api::Rejected>> {
                unreachable!()
            }
            async fn full(
                &self,
                _project: &str,
                _rules_hash: &str,
                _body: crate::network::transport::BodySource,
                _encoding: crate::network::transport::ContentEncoding,
            ) -> anyhow::Result<std::result::Result<forge_proto::generated::changeset_response::ChangesetResponse, crate::api::Rejected>> {
                unreachable!()
            }
            async fn reserve(
                &self,
                _project: &str,
                _req: forge_proto::generated::reserve_request::ReserveRequest,
            ) -> anyhow::Result<std::result::Result<forge_proto::generated::reserve_response::ReserveResponse, crate::api::Rejected>> {
                unreachable!()
            }
            async fn git_refs(
                &self,
                _project: &str,
            ) -> anyhow::Result<std::result::Result<forge_proto::generated::git_refs_response::GitRefsResponse, crate::api::Rejected>> {
                let mut refs = HashMap::new();
                refs.insert("refs/forge/dev_x".to_string(), self.head.clone());
                Ok(Ok(forge_proto::generated::git_refs_response::GitRefsResponse { refs }))
            }
            async fn git_bundle(
                &self,
                _project: &str,
                _rules_hash: &str,
                _body: crate::network::transport::BodySource,
            ) -> anyhow::Result<std::result::Result<forge_proto::generated::git_bundle_apply_response::GitBundleApplyResponse, crate::api::Rejected>> {
                unreachable!()
            }
            async fn git_base(
                &self,
                _project: &str,
                _rules_hash: &str,
                _req: forge_proto::generated::git_base_request::GitBaseRequest,
            ) -> anyhow::Result<std::result::Result<forge_proto::generated::git_base_response::GitBaseResponse, crate::api::Rejected>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(Err(crate::api::Rejected {
                    http_status: None,
                    code: Some("INTERNAL".to_string()),
                    message: self.detail.clone(),
                    retryable: Some(true),
                }))
            }
            async fn stream_logs(&self, _job_id: &str, _last_seq: u64, _sink: &mut dyn crate::network::transport::LogSink) -> anyhow::Result<()> {
                unreachable!()
            }
            async fn download_artifact(
                &self,
                _job_id: &str,
                _index: u64,
                _received: Option<&std::sync::atomic::AtomicU64>,
                _dest: &Path,
                _expected_sha256: &str,
            ) -> anyhow::Result<std::result::Result<crate::network::transport::DownloadOutcome, crate::api::Rejected>> {
                unreachable!()
            }
            async fn fetch_artifact_range(
                &self,
                _job_id: &str,
                _index: u64,
                _start: u64,
                _end: u64,
            ) -> anyhow::Result<std::result::Result<crate::network::transport::RangeFetch, crate::api::Rejected>> {
                unreachable!()
            }
        }

        let iroh_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let iroh_stub = DataPlaneInternalStub {
            head,
            detail: detail.to_string(),
            calls: iroh_calls.clone(),
        };
        let iroh_err = sync_via_git(&iroh_stub, "acme-app", "sha256:abc", &dir, None)
            .await
            .expect_err("Iroh 数据面返回 INTERNAL 时绝不能降级 FallBackToFullTar");
        let iroh_msg = format!("{iroh_err:#}");
        assert!(iroh_msg.contains("runner bare 仓库对象损坏"), "Iroh 错误链应包含服务端损坏提示，实际: {iroh_msg}");
        assert!(iroh_msg.contains("packed object abc is corrupt"), "Iroh 错误链应包含具体损坏详情，实际: {iroh_msg}");
        assert_eq!(iroh_calls.load(Ordering::SeqCst), 1, "Iroh INTERNAL 即使 retryable=true 也不应进 retry_transient_workspace");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
