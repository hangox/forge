//! 2026-09-09 复核（A8，fix2-reviewer 追时序发现的真实竞态）：下载阶段跟本地执行锁之间
//! 曾经存在一段结构性无保护窗口——旧代码里锁要等到 `client.after` 内部（下载完成之后）
//! 才去拿，`hooks::gc` 顶层淘汰的两道闸门（锁 + journal 非终态检查）在下载期间都会放行。
//!
//! ⚠️ **这条测试的定位（第三轮复核明确要求写清楚）：锁生命周期接线验证，不是覆盖真实
//! 生产传输路径的完整 E2E**。它验证的是"下载还没完成时，锁确实已经被持有、完成后确实
//! 被释放"这个属性，用的是真二进制子进程 + 真实 HTTP 往返，但**强制走 `mode="http-only"`
//! 跳过了 Iroh 传输协商**——这是合理的（锁获取发生在 `select_transport` 协商传输方式之前，
//! 不改变被测的锁生命周期属性），但也意味着**这条测试不能被当成证明 Iroh 传输路径下这个
//! 保护同样生效**（原理上应该一样，因为锁获取在传输选择之前、跟走哪条传输无关，但那是
//! 推理，不是这条测试测出来的）。
//!
//! 【为什么必须是真二进制的子进程测试，不能是单测】`cli::pull::run_inner` 用的是
//! `std::env::current_dir()` 读工程根，不接受注入的测试路径，也没有任何单测能把它从头到尾
//! 跑一遍真实下载——这正是这条竞态之前一直没有测试网住的原因。这里用一个会**故意拖慢**的
//! 产物下载端点，验证子进程在下载还没完成时，本机执行锁真的已经被这个子进程持有
//! （另一个"进程"——这里是测试进程自己直接调用 `try_lock_job`——拿不到锁），下载完成之后
//! 锁被正确释放。

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Json;
use axum::response::IntoResponse;
use axum::routing::get;
use sha2::{Digest, Sha256};

fn short_temp_dir(name: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let id = NEXT.fetch_add(1, Ordering::SeqCst);
    let dir = PathBuf::from("/tmp").join(format!("forge-gld-{name}-{}-{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("创建测试临时目录失败");
    dir
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// 起一个本地监听端口跑给定的 axum router，返回 `http://127.0.0.1:<port>`——跟仓库其它
/// 集成测试（`machine_output.rs`/`native_artifact_pull.rs`）同一个手法，不用
/// `api::test_support::spawn`（那个只在 lib 内部 `#[cfg(test)]` 可见，集成测试拿不到）。
async fn spawn_router(router: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("绑定测试端口失败");
    let addr = listener.local_addr().expect("取测试端口地址失败");
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    format!("http://{addr}")
}

/// 下载期间本机执行锁必须被子进程持有——验证的正是 A8 修复的核心属性：拿锁这一步被挪到
/// 了下载开始之前，不再是下载完成之后才拿。产物下载端点故意 `sleep(2.5s)` 才回应，
/// 拖出一个足够宽、能稳定观察到的窗口。
#[tokio::test]
async fn job_lock_is_held_by_the_subprocess_while_its_artifact_download_is_still_in_flight() {
    const JOB_ID: &str = "job_gld1";
    let payload = b"artifact bytes";
    let digest = sha256_hex(payload);

    let runner_router = axum::Router::new().route(
        "/v1/jobs/{id}/artifacts/0",
        get(move || async move {
            // 故意拖慢——模拟真实场景里网络停顿/大文件慢传导致的"下载中"窗口。
            tokio::time::sleep(Duration::from_millis(2500)).await;
            payload.to_vec()
        }),
    );
    let runner_base = spawn_router(runner_router).await;

    let manager_router = {
        let runner_base = runner_base.clone();
        let digest = digest.clone();
        axum::Router::new().route(
            "/v1/builds/{id}",
            get(move || {
                let runner_base = runner_base.clone();
                let digest = digest.clone();
                async move {
                    Json(serde_json::json!({
                        "jobId": JOB_ID, "project": "acme-app", "command": ["true"],
                        "artifacts": [
                            {"downloadUrl": "http://ignored", "index": 0, "name": "app.apk", "relativePath": "app.apk", "sha256": digest, "size": payload_len()},
                        ],
                        "status": "succeeded", "timeline": {"createdAt": 1_700_000_000_u64},
                        "jobSecret": "js_gld1",
                        "runner": {"httpUrl": runner_base, "id": "run_gld1", "name": "test-runner"}
                    }))
                    .into_response()
                }
            }),
        )
    };
    let manager_base = spawn_router(manager_router).await;

    let root = short_temp_dir("root");
    let project = root.join("project");
    let home = root.join("home");
    std::fs::create_dir_all(project.join(".forge")).unwrap();
    std::fs::create_dir_all(home.join(".forge")).unwrap();
    // 全局配置强制 HTTP-only——这个测试只关心下载期间的锁状态，跟走 Iroh 还是 HTTP
    // 传输无关；不设这个，`select_transport` 会先去打 `/v1/devices/me/network-parameters`
    // 协商传输方式，这个端点没有被 mock（跟这条测试想验证的属性无关），会以 404 失败
    // 整个命令。同样的手法此前 F3 信号探针（`/tmp/forge-f3-*.py`）也用过。
    std::fs::write(home.join(".forge/config.toml"), "[network]\nmode=\"http-only\"\n").unwrap();
    // client.after 的钩子脚本本身很快（`true`）——这条测试要拖慢的是下载，不是钩子执行；
    // 钩子存在只是为了让 `task_will_trigger_client_after` 判真，走到独占 raw/ 下载这条路径
    // （A8 修复只对这条路径生效，见 `pull.rs` 里 `raw_dir` 那段注释）。
    let config = format!(
        r#"
name = "gld-test"
token = "test-token"
manager_url = "{manager_base}"
[tasks.sign]
script = [["true"]]
[[tasks.sign.hooks]]
on = "client"
phase = "after"
script = [["true"]]
timeout_secs = 30
"#
    );
    std::fs::write(project.join(".forge/config.toml"), config).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_forge"))
        .args(["pull", JOB_ID, "--task", "sign"])
        .current_dir(&project)
        .env("HOME", &home)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("启动 forge pull 子进程失败");

    // 给子进程留出时间：解析配置 + 请求 /v1/builds + 开始下载（下载端点会在收到请求后
    // 立刻进入 2.5s 的 sleep，不是先攒够时间再响应）。轮询 raw/ 目录出现，而不是赌一个
    // 固定 sleep——子进程启动开销（尤其是没优化过的 debug 构建）在不同机器/负载下差异
    // 明显，固定 sleep 容易在慢机器上还没走到"正在下载"就去查锁，得到一个假的"没锁"。
    let raw_dir_marker = project.join(".forge/local-actions").join(JOB_ID);
    let poll_deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !raw_dir_marker.exists() && std::time::Instant::now() < poll_deadline {
        if let Ok(Some(status)) = child.try_wait() {
            panic!("子进程在 raw/ 目录出现之前就退出了（status={status:?}）——没走到独占下载这条路径，这条测试的前提不成立");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(raw_dir_marker.exists(), "等了 10 秒，子进程也没有创建 .forge/local-actions/{JOB_ID}/ ——它可能根本没有走上独占 raw/ 下载这条路径");

    // 关键断言：这一刻，子进程应该已经持有了这个 job 的本地执行锁——`try_lock_job` 从
    // 测试进程（相当于"另一个进程"）的视角尝试获取，必须失败（锁被占用）。原始事实
    // （raw/ 目录已经出现、还没等到子进程退出）已经在上面的轮询循环里核实过，这里
    // 直接断言不重复打印。
    let lock_during_download = forge_client::hooks::journal::try_lock_job(&project, JOB_ID).expect("查询锁状态本身不应该出错");
    assert!(
        lock_during_download.is_none(),
        "下载还在进行中的时候，本地执行锁应该已经被子进程持有——如果这里能拿到锁，说明 A8 的修复失效了（锁又变成下载完成之后才拿）"
    );

    let output = tokio::task::spawn_blocking(move || child.wait_with_output()).await.expect("等待子进程失败").expect("子进程 I/O 失败");
    assert!(
        output.status.success(),
        "子进程应该正常完成整个 pull+client.after 流程；stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // 子进程退出之后，flock 由 OS 自动释放——这是选 flock 而不是 marker/lease 方案的
    // 关键理由之一（进程崩溃/正常退出都不会留下需要人工清理的痕迹）。
    let lock_after_exit = forge_client::hooks::journal::try_lock_job(&project, JOB_ID).expect("查询锁状态本身不应该出错");
    assert!(lock_after_exit.is_some(), "子进程退出之后，锁应该已经被 OS 释放，测试进程应该能重新拿到");

    let _ = std::fs::remove_dir_all(&root);
}

fn payload_len() -> u64 {
    b"artifact bytes".len() as u64
}
