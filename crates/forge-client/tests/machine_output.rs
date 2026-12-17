//! machine 模式（`--output json|ndjson`）的端到端契约测试——**必须 `cargo test` 才能跑，
//! 依赖真实编译出的 `forge` 二进制**（`CARGO_BIN_EXE_forge` 只在集成测试里设置）。
//!
//! 两条测试各自钉死 05-CLI与IDE协议.md §四「NDJSON 输出纯净性」的一侧：
//!
//! 1. `capabilities` 握手——stdout 恰好一个 JSON 对象，`ideProtocolVersion=2`
//!    （2026-09-08 统一钩子把协议版本从 1 提升到 2，见 `ide/capability.rs` 的注释）、
//!    9 个 feature。
//! 2. **stdout 纯净性 + RUST_LOG=debug**——这是 team-lead 约束 #2 点名的假绿陷阱：不设
//!    `RUST_LOG` 时 stdout 层的 `EnvFilter::from_default_env()` 只放行 error 级，测试就算
//!    tracing 没被改到 stderr 也什么都看不到。所以这里显式 `RUST_LOG=debug`，并用一个
//!    **必定触发 tracing 事件**的路径（submit 被拒 → `tracing::warn!`）证明：debug 级
//!    tracing 全开，stdout 依然只有协议 JSON 行，诊断都去了 stderr。

#![cfg(unix)]
//
// 【unix-only】这个文件的操作面里有 unix-only 的东西，Windows 上的等价验收属于
// docs/design/34 §5.2，本轮没有写。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Json;
use axum::Router;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};

/// macOS 的 `$TMPDIR` 路径太长（`sockaddr_un` 限制，daemon_auto_spawn.rs 同一个理由），
/// 这里用 `/tmp` 短前缀。
fn short_temp_dir(name: &str) -> PathBuf {
    static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
    let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
    let dir = PathBuf::from("/tmp").join(format!("forge-mo-{name}-{}-{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("创建测试用临时目录失败");
    dir
}

/// 每个用例一个**假 HOME**（`<临时目录>/home`，随临时目录一起删掉）。
///
/// 🔴 **本文件起的每个 `forge` 都必须带上它**。`forge run` 在启动早期就往
/// `$HOME/.forge/history/pending/<runId>/` 落盘（阶段 0.1 起连 runId 都是预分配进这个路径的），
/// 不重定向时写的是**开发机真实的** `~/.forge` —— reviewer 2026-09-11 实测：这个文件在真实
/// 历史里留下了 10 个"提交失败"目录（`cwd=/private/tmp/forge-mo-purity-*`），每次跑测试
/// 都会多一条。`ui.json`/`ui.token`/日志同样落 `$HOME`，同一个理由。
fn fake_home(dir: &Path) -> PathBuf {
    let home = dir.join("home");
    std::fs::create_dir_all(&home).expect("创建测试用 HOME 失败");
    home
}

/// 起一个 `forge`：统一带上假 HOME（见 [`fake_home`]）+ 清掉从外层继承的 `FORGE_INVOCATION_ID`
/// （预分配运行 id 只走一跳，测试进程不该把它带进子进程）。
fn forge_cmd(exe: &str, home: &Path) -> Command {
    let mut command = Command::new(exe);
    command.env("HOME", home).env_remove("FORGE_INVOCATION_ID");
    command
}

/// 停掉这次用例起的 daemon（`forge run`/`--detach` 都会自动拉起一个）。
///
/// 🔴 **不清理的话每个用例都在系统里留一个常驻进程**——而假 HOME 恰好让它们**不再互相冲突**
/// （各自绑自己那份 `<home>/.forge/daemon.sock`，旧行为是都挤在真实 `~/.forge/daemon.sock`
/// 上、只有一个能起得来）。2026-09-11 实测：一轮全量测试就累积 16 个孤儿 daemon。
/// 同 `daemon_auto_spawn.rs` 的收尾做法（那边是显式发 `Stop` 请求）。
fn stop_daemon(home: &Path) {
    use std::io::Write;
    let sock = home.join(".forge").join("daemon.sock");
    let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&sock) else {
        return; // 没起过 / 已经退了——都是正常情况。
    };
    let envelope = forge_client::daemon::protocol::RequestEnvelope::new(
        forge_client::daemon::protocol::Request::Stop,
    );
    if let Ok(line) = serde_json::to_string(&envelope) {
        let _ = stream.write_all(format!("{line}\n").as_bytes());
        let _ = stream.flush();
    }
    // 给它一点时间真的退出，免得下一条用例又看到一个半死的实例。
    std::thread::sleep(std::time::Duration::from_millis(200));
}

#[test]
fn capabilities_emits_the_handshake_as_a_single_json_document() {
    let exe = env!("CARGO_BIN_EXE_forge");
    let dir = short_temp_dir("capabilities");
    let home = fake_home(&dir);
    let out = forge_cmd(exe, &home)
        .args(["capabilities", "--output", "json"])
        .output()
        .expect("运行 forge capabilities 失败");

    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let hs: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("stdout 不是合法 JSON: {stdout:?}（{e}）"));
    assert_eq!(hs["ideProtocolVersion"], 2);
    let features = hs["features"].as_array().expect("features 必须是数组");
    assert_eq!(features.len(), 9, "9 个 feature 不得增删: {features:?}");
    // 必需 feature 一个不缺（插件缺任一项整体禁用 Run/Debug）。
    for required in [
        "build.ndjson",
        "inspect.json",
        "attach.ndjson",
        "cancel.json",
        "pull.ndjson",
        "artifacts.local-path",
    ] {
        assert!(
            features.iter().any(|f| f == required),
            "缺必需 feature {required}: {features:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// 反证假绿：RUST_LOG=debug 全开 + 一条必定触发 `tracing::warn!` 的路径（submit 被拒），
/// stdout 仍然每行都是合法协议 JSON——tracing 全去了 stderr。
#[tokio::test]
async fn machine_stdout_stays_pure_json_under_rust_log_debug() {
    // 假 manager：POST /v1/builds 一律 401 BAD_TOKEN，让 run 走到 submit 拒绝分支
    // （`tracing::warn!(stage="submit")` + `eprintln!`）后早退——不牵动 sync/reserve/ready
    // 那些需要 runner 的后续阶段，仍能证明"debug 级 tracing 不污染 stdout"。
    let app = Router::new().route(
        "/v1/builds",
        post(|| async {
            (
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({"error": "bad token", "code": "BAD_TOKEN"})),
            )
                .into_response()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定假 manager 失败");
    let addr = listener.local_addr().expect("取假 manager 地址失败");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let dir = short_temp_dir("purity");
    let home = fake_home(&dir);
    std::fs::create_dir_all(dir.join(".forge")).expect("创建 .forge 失败");
    let config = format!(
        "name = \"purity\"\nmanager_url = \"http://{addr}\"\ntoken = \"tok\"\n\n[images.build]\nsource = \"registry\"\nimage = \"img:1\"\n"
    );
    std::fs::write(dir.join(".forge/config.toml"), config).expect("写 .forge/config.toml 失败");

    // `Command::output()` 是阻塞调用——直接在当前 async 测试线程上跑会把上面 `tokio::spawn`
    // 的 axum 服务器饿死（单线程 runtime 上 blocking call 不 yield），表现为"operation
    // timed out"。用 `spawn_blocking` 把阻塞的子进程等待挪到阻塞线程池，主线程继续轮询
    // 服务器任务。
    let exe = env!("CARGO_BIN_EXE_forge").to_string();
    let workdir = dir.clone();
    // 闭包要 move 一份 home（`stop_daemon` 之后还要用外面这个）。
    let home_for_child = home.clone();
    let out = tokio::task::spawn_blocking(move || {
        forge_cmd(&exe, &home_for_child)
            // 新语法：远端命令必须由显式 `run` 触发（旧写法会被 clap 判成未识别子命令，stdout 全空）
            .args(["--output", "ndjson", "run", "./gradlew", "assembleDebug"])
            .current_dir(&workdir)
            .env("RUST_LOG", "debug")
            .output()
    })
    .await
    .expect("spawn_blocking join 失败")
    .expect("运行 forge run 失败");

    // 非零退出（submit 被拒 → Usage(2)）是预期的；这里测的是输出形态不是退出码。
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.is_empty(), "machine 模式 stdout 不该为空");
    for (i, line) in stdout.lines().enumerate() {
        let v: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|e| panic!("stdout 第 {i} 行不是合法 JSON: {line:?}（{e}）"));
        assert!(
            v.get("event").is_some(),
            "stdout 第 {i} 行没有 event 字段（不是协议事件）: {line:?}"
        );
    }

    // 反证 tracing 确实在跑、且确实去了 stderr：debug 级 submit 拒绝诊断必须出现在 stderr。
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("提交构建被拒绝"),
        "stderr 应包含 submit 拒绝诊断（证明 RUST_LOG=debug 生效且诊断走 stderr），实际: {stderr}"
    );

    stop_daemon(&home);
    let _ = std::fs::remove_dir_all(&dir);
}

/// 🔴 detach 的 stdout 契约（docs/client/11 Q3）：--detach 模式下 stdout 是机读面，
/// 必须含「已提交 <jobId>」与「接管命令」两行；❌job= 兼容与确认对话框不复述。
/// 假 manager：提交成功（leased）；detach 在 WorkspaceState::save 后立刻退出。
#[tokio::test]
async fn detach_prints_jobid_and_attach_hint_to_stdout() {
    let app = Router::new().route(
        "/v1/builds",
        post(|| async {
            Json(serde_json::json!({
                "jobId": "job_det1", "jobSecret": "secret1", "status": "leased",
                "runner": {"id": "run_1", "name": "runner-a", "httpUrl": "http://127.0.0.1:9"},
                "wsPath": "/tmp/ws", "leaseUntil": 9_999,
                "workspaceQueuePosition": 0, "runnerQueuePosition": null, "etaSeconds": null
            }))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定假 manager 失败");
    let addr = listener.local_addr().expect("取假 manager 地址失败");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let dir = short_temp_dir("detach-stdout");
    let home = fake_home(&dir);
    std::fs::create_dir_all(dir.join(".forge")).expect("创建 .forge 失败");
    let config = format!(
        "name = \"detach\"\nmanager_url = \"http://{addr}\"\ntoken = \"tok\"\n\n[images.build]\nsource = \"registry\"\nimage = \"img:1\"\n"
    );
    std::fs::write(dir.join(".forge/config.toml"), config).expect("写 .forge/config.toml 失败");

    let exe = env!("CARGO_BIN_EXE_forge").to_string();
    let workdir = dir.clone();
    // 闭包要 move 一份 home（`stop_daemon` 之后还要用外面这个）。
    let home_for_child = home.clone();
    let out = tokio::task::spawn_blocking(move || {
        forge_cmd(&exe, &home_for_child)
            .args(["--detach", "run", "./gradlew", "assembleDebug"])
            .current_dir(&workdir)
            .env_remove("RUST_LOG")
            .output()
    })
    .await
    .expect("spawn_blocking join 失败")
    .expect("运行 forge --detach 失败");

    assert_eq!(
        out.status.code(),
        Some(0),
        "detach 提交成功必须退出 0; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("已提交 job_det1"),
        "stdout 必须含 jobId 行: {stdout}"
    );
    assert!(
        stdout.contains("forge attach job_det1"),
        "stdout 必须含接管命令行: {stdout}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("60 秒"),
        "stderr 必须含 60s 租约提醒: {stderr}"
    );

    stop_daemon(&home);
    let _ = std::fs::remove_dir_all(&dir);
}

/// 🔴 --detach 与 --output 组合拒绝（Q4）：Usage(2) + stderr 说明，零协议事件。
#[tokio::test]
async fn detach_rejects_machine_output_combination() {
    let exe = env!("CARGO_BIN_EXE_forge");
    let dir = short_temp_dir("detach-reject");
    let home = fake_home(&dir);
    let out = forge_cmd(exe, &home)
        .args(["--detach", "--output", "ndjson", "true"])
        .env_remove("RUST_LOG")
        .output()
        .expect("运行 forge 失败");
    assert_eq!(out.status.code(), Some(2), "组合必须 Usage(2)");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--detach"),
        "stderr 应说明拒绝原因: {stderr}"
    );
    assert!(out.stdout.is_empty(), "拒绝时不得产生任何协议事件行");
    let _ = std::fs::remove_dir_all(&dir);
}

/// 单文档命令（jobs）的 machine stdout 纯净性：`--output json` + RUST_LOG=debug 下 stdout
/// 必须恰好一个 JSON 对象——证明 T6 的单文档命令跟 run 的 NDJSON 共用同一条 stdout 纯净性
/// 约定（human 的逐行渲染一行都不许漏到 stdout）。
#[tokio::test]
async fn jobs_emits_a_single_json_list_under_rust_log_debug() {
    let app = Router::new().route(
        "/v1/builds",
        get(|| async { Json(serde_json::json!({"items": []})) }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定假 manager 失败");
    let addr = listener.local_addr().expect("取假 manager 地址失败");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let dir = short_temp_dir("jobs-json");
    let home = fake_home(&dir);
    std::fs::create_dir_all(dir.join(".forge")).expect("创建 .forge 失败");
    std::fs::write(
        dir.join(".forge/config.toml"),
        format!("name = \"jobs\"\nmanager_url = \"http://{addr}\"\ntoken = \"tok\"\n"),
    )
    .expect("写 .forge/config.toml 失败");

    let exe = env!("CARGO_BIN_EXE_forge").to_string();
    let workdir = dir.clone();
    // 闭包要 move 一份 home（`stop_daemon` 之后还要用外面这个）。
    let home_for_child = home.clone();
    let out = tokio::task::spawn_blocking(move || {
        forge_cmd(&exe, &home_for_child)
            .args(["jobs", "--output", "json", "--limit", "20"])
            .current_dir(&workdir)
            .env("RUST_LOG", "debug")
            .output()
    })
    .await
    .expect("spawn_blocking join 失败")
    .expect("运行 forge jobs 失败");

    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.is_empty(), "jobs --output json 的 stdout 不该为空");
    let v: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("stdout 不是单个合法 JSON 文档: {stdout:?}（{e}）"));
    assert!(
        v.get("items").is_some(),
        "jobs 单文档应含 items 字段: {v:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// 【B1 反证】覆盖 waiting 分支的 stdout 纯净性——qa 指出的假绿缺口：现有测试只走 submit
/// 被拒的早退路径，waiting 分支里那些裸 `println!`（"⏳ 等待本机同工程的前序构建…"/
/// "⏳ 仍在排队…"）根本到不了。这条用假 manager 返回 `waiting` 快照，让 run 真的走进
/// 排队轮询循环，再靠 `--wait-timeout 1` 让它退出——断言 stdout 每一行都是合法协议 JSON，
/// 人类的排队横幅/位置提示一行都不许漏进 stdout。
#[tokio::test]
async fn run_waiting_branch_keeps_stdout_pure_json_under_rust_log_debug() {
    let app = Router::new()
        .route(
            "/v1/builds",
            post(|| async {
                Json(serde_json::json!({
                    "jobId": "job_test1", "jobSecret": "secret1", "status": "waiting",
                    "runner": null, "wsPath": null, "leaseUntil": null,
                    "workspaceQueuePosition": 1, "runnerQueuePosition": null, "etaSeconds": null
                }))
            }),
        )
        .route(
            "/v1/builds/{id}",
            get(|| async {
                Json(serde_json::json!({
                    "jobId": "job_test1", "project": "purity", "command": ["true"], "artifacts": [],
                    "status": "waiting", "timeline": {"createdAt": 1},
                    "jobSecret": "secret1", "runner": null,
                    "workspaceQueuePosition": 1, "runnerQueuePosition": null,
                    "etaSeconds": null, "uncertainSince": null, "syncStats": null,
                    "allocationStats": null, "executionStats": null,
                    "error": null, "errorCode": null, "jobSecretExpiresAt": null,
                    "runnerPhase": null
                }))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定假 manager 失败");
    let addr = listener.local_addr().expect("取假 manager 地址失败");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let dir = short_temp_dir("waiting-purity");
    let home = fake_home(&dir);
    std::fs::create_dir_all(dir.join(".forge")).expect("创建 .forge 失败");
    let config = format!(
        "name = \"purity\"\nmanager_url = \"http://{addr}\"\ntoken = \"tok\"\n\n[images.build]\nsource = \"registry\"\nimage = \"img:1\"\n"
    );
    std::fs::write(dir.join(".forge/config.toml"), config).expect("写 .forge/config.toml 失败");

    let exe = env!("CARGO_BIN_EXE_forge").to_string();
    let workdir = dir.clone();
    // 闭包要 move 一份 home（`stop_daemon` 之后还要用外面这个）。
    let home_for_child = home.clone();
    let out = tokio::task::spawn_blocking(move || {
        forge_cmd(&exe, &home_for_child)
            .args([
                "--output",
                "ndjson",
                "--wait-timeout",
                "1",
                "run",
                "./gradlew",
                "assembleDebug",
            ])
            .current_dir(&workdir)
            .env("RUST_LOG", "debug")
            .output()
    })
    .await
    .expect("spawn_blocking join 失败")
    .expect("运行 forge run 失败");

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.is_empty(),
        "waiting 分支的 machine stdout 不该为空（至少该有 session_started/job_submitted/queue）"
    );
    for (i, line) in stdout.lines().enumerate() {
        let v: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|e| panic!("stdout 第 {i} 行不是合法 JSON: {line:?}（{e}）"));
        assert!(
            v.get("event").is_some(),
            "stdout 第 {i} 行没有 event 字段（不是协议事件）: {line:?}"
        );
    }
    // 反证：确实走到了排队分支（出现了 queue 事件），不是又一条早退假绿。
    assert!(
        stdout.contains("\"event\":\"queue\""),
        "应出现 queue 事件证明真的走进了排队轮询，实际 stdout: {stdout}"
    );

    stop_daemon(&home);
    let _ = std::fs::remove_dir_all(&dir);
}

/// 🔴 工程级 `client.before` 钩子（`.forge/config.toml` 顶层 `[[hooks]]`）——调用点在
/// `cli::run::execute_resolved`（并发门禁 `evaluate_gate` 通过之后、`submit_build` 之前；
/// 不在最初的 `run_inner` 里，理由与共用 `CtrlCWatch` 的
/// 说明见该函数旁的注释）。`cli::run::tests` 里的 in-process 测试（
/// `execute_并发门禁拒绝时工程级钩子不会被执行`/`execute_cancel_during_client_before_hook_never_reaches_submit`
/// 等）已经用假 axum manager 覆盖了调用点本身的多条属性（门禁顺序、共享取消 token）——
/// 这条测试**不是**唯一覆盖调用点的测试，它的独特价值是**真实编译的 `forge` 二进制 +
/// 真实进程 stdout 字节流**：in-process 测试测的是 `Emitter` 这一层调用形态对不对，测不到
/// "整个进程真实写到 stdout 的字节里，有没有漏进裸文本"这件事本身。
///
/// 三件事一起验证，缺一条这条测试都不该通过：
/// ① 钩子非零退出 ⇒ `/v1/builds` 一次都不该被打到（没有创建 job、没有占用 runner）；
/// ② 退出码是本地失败码 6，不是别的码；
/// ③ 钩子自己 `echo` 的内容必须以协议 `log` 事件的形态出现在 stdout（证明走的是
///    `IdeEvent::Log`，不是裸 `println!`），human 可读的 `[hook] ` 前缀一个字都不许
///    漏进 stdout。
#[tokio::test]
async fn project_before_hook_nonzero_exit_blocks_submission_and_keeps_stdout_pure_json() {
    let submit_hits = std::sync::Arc::new(AtomicUsize::new(0));
    let hits_for_route = submit_hits.clone();
    let app = Router::new().route(
        "/v1/builds",
        post(move || {
            let hits = hits_for_route.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                Json(serde_json::json!({"error": "should never be called", "code": "BAD_TOKEN"}))
                    .into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定假 manager 失败");
    let addr = listener.local_addr().expect("取假 manager 地址失败");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let dir = short_temp_dir("before-hook-block");
    let home = fake_home(&dir);
    std::fs::create_dir_all(dir.join(".forge")).expect("创建 .forge 失败");
    let config = format!(
        "name = \"before-hook-block\"\nmanager_url = \"http://{addr}\"\ntoken = \"tok\"\n\n\
         [images.build]\nsource = \"registry\"\nimage = \"img:1\"\n\n\
         [[hooks]]\non = \"client\"\nphase = \"before\"\n\
         script = [[\"sh\", \"-c\", \"echo from-hook-stdout; echo from-hook-stderr >&2; exit 3\"]]\n\
         timeout_secs = 5\n"
    );
    std::fs::write(dir.join(".forge/config.toml"), config).expect("写 .forge/config.toml 失败");

    let exe = env!("CARGO_BIN_EXE_forge").to_string();
    let workdir = dir.clone();
    let home_for_child = home.clone();
    let out = tokio::task::spawn_blocking(move || {
        forge_cmd(&exe, &home_for_child)
            .args(["--output", "ndjson", "run", "./gradlew", "assembleDebug"])
            .current_dir(&workdir)
            .env("RUST_LOG", "debug")
            .output()
    })
    .await
    .expect("spawn_blocking join 失败")
    .expect("运行 forge run 失败");

    assert_eq!(
        out.status.code(),
        Some(6),
        "钩子非零退出必须是本地失败码 6（LocalActionFailed）; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        submit_hits.load(Ordering::SeqCst),
        0,
        "钩子失败时 manager 的 /v1/builds 一次都不该被打到——job 根本不该被创建"
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.is_empty(), "machine 模式 stdout 不该为空（至少有 session_started）");
    let mut saw_hook_log_event = false;
    for (i, line) in stdout.lines().enumerate() {
        let v: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|e| panic!("stdout 第 {i} 行不是合法 JSON: {line:?}（{e}）"));
        assert!(
            v.get("event").is_some(),
            "stdout 第 {i} 行没有 event 字段（不是协议事件）: {line:?}"
        );
        if v["event"] == "log"
            && v.get("line")
                .and_then(|l| l.as_str())
                .is_some_and(|s| s.contains("from-hook-stdout"))
        {
            saw_hook_log_event = true;
        }
    }
    assert!(
        saw_hook_log_event,
        "钩子自己 echo 的内容必须以协议 log 事件的形态出现在 stdout，不能被吞掉或以裸文本形态出现: {stdout}"
    );
    assert!(
        !stdout.contains("[hook]"),
        "human 可读的 `[hook] ` 前缀是 human_stdout 专用措辞，machine 模式下一个字都不该漏进 stdout: {stdout}"
    );

    stop_daemon(&home);
    let _ = std::fs::remove_dir_all(&dir);
}

/// 与上一条对照：钩子成功（exit 0）时必须正常提交——不能因为加了这个钩子就连带
/// 拦住原本该成功的构建。假 manager 对 `/v1/builds` 返回 `leased`，走到 detach 分支
/// 提前退出（不需要真的有 runner 才能证明"提交发生了"）。
#[tokio::test]
async fn project_before_hook_success_allows_submission() {
    let app = Router::new().route(
        "/v1/builds",
        post(|| async {
            Json(serde_json::json!({
                "jobId": "job_hookok1", "jobSecret": "secret1", "status": "leased",
                "runner": {"id": "run_1", "name": "runner-a", "httpUrl": "http://127.0.0.1:9"},
                "wsPath": "/tmp/ws", "leaseUntil": 9_999,
                "workspaceQueuePosition": 0, "runnerQueuePosition": null, "etaSeconds": null
            }))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定假 manager 失败");
    let addr = listener.local_addr().expect("取假 manager 地址失败");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let dir = short_temp_dir("before-hook-ok");
    let home = fake_home(&dir);
    std::fs::create_dir_all(dir.join(".forge")).expect("创建 .forge 失败");
    let config = format!(
        "name = \"before-hook-ok\"\nmanager_url = \"http://{addr}\"\ntoken = \"tok\"\n\n\
         [images.build]\nsource = \"registry\"\nimage = \"img:1\"\n\n\
         [[hooks]]\non = \"client\"\nphase = \"before\"\nscript = [[\"true\"]]\ntimeout_secs = 5\n"
    );
    std::fs::write(dir.join(".forge/config.toml"), config).expect("写 .forge/config.toml 失败");

    let exe = env!("CARGO_BIN_EXE_forge").to_string();
    let workdir = dir.clone();
    let home_for_child = home.clone();
    let out = tokio::task::spawn_blocking(move || {
        forge_cmd(&exe, &home_for_child)
            .args(["--detach", "run", "./gradlew", "assembleDebug"])
            .current_dir(&workdir)
            .env_remove("RUST_LOG")
            .output()
    })
    .await
    .expect("spawn_blocking join 失败")
    .expect("运行 forge --detach run 失败");

    assert_eq!(
        out.status.code(),
        Some(0),
        "钩子通过时应该正常提交成功; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("已提交 job_hookok1"),
        "钩子通过后应该走到正常的提交流程: {stdout}"
    );

    stop_daemon(&home);
    let _ = std::fs::remove_dir_all(&dir);
}
