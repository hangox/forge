//! 同目录并发构建门禁的**进程级**端到端测试（QA 新增，2026-09-09）。
//!
//! # 这个文件在验什么（意图先讲）
//!
//! 用户拍板的修法是**串行化门禁**：同一工作目录不允许并发构建，第二次提交时**拦住、不提交**，
//! 并给出三条出路（`--replace` / `attach` / 换目录）。所以本文件的判据**不是"报错信息好不好看"**，
//! 而是那条唯一的硬事实：**假 manager 侧收到了几次 `POST /v1/builds`**。
//!
//! # 为什么必须是**进程级**（不能用同进程多线程）
//!
//! 门禁的全部价值在于**跨进程**——同一进程内的多线程共享内存，随手上个 `Mutex` 就过了，
//! 而真实场景是"两个终端 / IDE 与终端 / 两个 worktree 操作同一个目录"。⇒ 这里一律
//! `std::process::Command` 起**真实 `forge` 二进制**（`CARGO_BIN_EXE_forge`，可用 `FORGE_BIN`
//! 覆盖以对拍基线），配一个只做两件事的假 manager：如实记录每次提交、让 job 停在 `waiting`。
//!
//! # §㊸ 自查：有没有一个更笨的实现，也能通过这里的验收？
//!
//! 有——"**永远拦住**"。只验"第二个被拦住"这一半，一个把门禁写成恒 `Blocked` 的实现照样全绿。
//! 所以这里必须有反向用例 [`single_run_with_no_live_build_prints_no_gate_noise`]：
//! 本目录**没有**活跃构建时，门禁一个字都不许打印、必须照常提交。
//!
//! # 探针纪律
//!
//! * 假 manager 只回答它该回答的，不替被测对象"帮忙"（没有 runner、没有真实构建）。
//! * 每条用例都断言**原始事实**（提交条数、退出码），不只看提示文案。
//! * `FORGE_BIN` 可指向另一份二进制——用它把同一套断言打到**基线二进制**上，
//!   预期必须**变红**（否则这套断言没有判别力）。

#![cfg(unix)]
//
// 【unix-only】这个文件测的是并发闸门在 unix 上的表现：libc::flock(LOCK_NB) 抢锁、
// as_raw_fd() 直接操作 fd。两者在 Windows 上都没有对应物（那里是 LockFileEx + 句柄），
// 对应的验收属于 docs/design/34 §5.2 的 Windows 原生测试，本轮没有写。

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::routing::{get, post};

/// 门禁拦下时用的退出码（`cli::ExitCode::NotReady`）。
const NOT_READY: i32 = 4;

// ── 假 manager ────────────────────────────────────────────────────────────────

/// 只记录 `POST /v1/builds` 的 body，其余端点一律把 job 按 `waiting` 回。
///
/// **为什么回 `waiting` 而不是 `leased`**：`leased` 会把 forge 推进 sync/reserve/ready
/// 那一整段需要真实 runner 的流程；`waiting` 让进程**保持存活**（这正是"第一个构建还在跑"
/// 的可控形态），同时不牵动任何与门禁无关的代码路径。
struct FakeManager {
    addr: std::net::SocketAddr,
    submits: Arc<Mutex<Vec<serde_json::Value>>>,
}

impl FakeManager {
    fn start() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("绑定假 manager 失败");
        let addr = listener.local_addr().expect("取假 manager 地址失败");
        // 🔴 `tokio::net::TcpListener::from_std` 要求 fd 是非阻塞的，否则它 **panic**
        // （"Registering a blocking socket with the tokio runtime is unsupported"）。
        // 这个 panic 发生在后台线程里，主测试只会看到"连不上假 manager"——**探针坏了和
        // 被测对象坏了完全同形**（§㊺），第一版就是这么把 4 条用例全判成 FAILED 的。
        listener.set_nonblocking(true).expect("设置非阻塞失败");
        let submits: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));

        let app = Router::new()
            .route("/v1/builds", post(record_submit))
            .route(
                "/v1/builds/{id}",
                get(waiting_snapshot).delete(|| async { Json(serde_json::json!({"ok": true})) }),
            )
            .route(
                "/v1/builds/{id}/lease",
                axum::routing::put(|| async { Json(serde_json::json!({"ok": true})) }),
            )
            .route(
                "/v1/builds/{id}/ready",
                post(|| async { Json(serde_json::json!({"ok": true})) }),
            )
            .with_state(submits.clone());

        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("建 tokio runtime 失败");
            rt.block_on(async move {
                let listener =
                    tokio::net::TcpListener::from_std(listener).expect("转 tokio listener 失败");
                let _ = axum::serve(listener, app).await;
            });
        });

        // 探针自检（§104 正对照）：**先证明假 manager 自己能连上**，再去验被测对象。
        // 没有这一步，一个起不来的假 manager 会让每条用例都以"提交失败/连接被拒"变红，
        // 与"门禁没拦住"在输出上完全同形。
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(200)) {
                Ok(_) => break,
                Err(err) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                    let _ = err;
                }
                Err(err) => {
                    panic!("探针自检失败：假 manager 在 {addr} 起不来（{err}）——这条用例的结论无效")
                }
            }
        }

        Self { addr, submits }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn submit_count(&self) -> usize {
        self.submits.lock().expect("submits 锁中毒").len()
    }

    fn submit_bodies(&self) -> Vec<serde_json::Value> {
        self.submits.lock().expect("submits 锁中毒").clone()
    }

    /// 等到至少 `n` 次提交，或超时（返回 false）。**这是"第一个构建已经提交完"的同步点**，
    /// 不用 sleep 猜时间。
    fn wait_for_submits(&self, n: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.submit_count() >= n {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        self.submit_count() >= n
    }
}

async fn record_submit(
    State(submits): State<Arc<Mutex<Vec<serde_json::Value>>>>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let seq = {
        let mut guard = submits.lock().expect("submits 锁中毒");
        guard.push(body);
        guard.len()
    };
    Json(serde_json::json!({
        "jobId": format!("job_probe{seq}"),
        "status": "waiting",
        "runner": null,
        "wsPath": null,
        "jobSecret": "js_probe",
        "leaseUntil": null,
        "workspaceQueuePosition": 1,
        "runnerQueuePosition": null,
        "etaSeconds": null,
    }))
}

/// waiting 态的 `BuildSnapshot`——字段照抄 `cli/run.rs` 单测里那份**已被证明能解析**的 fixture。
async fn waiting_snapshot(
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "jobId": id, "project": "demo", "command": ["true"], "artifacts": [],
        "status": "waiting", "timeline": {"createdAt": 1},
        "jobSecret": "js_probe", "runner": null,
        "workspaceQueuePosition": 1, "runnerQueuePosition": null,
        "etaSeconds": null, "uncertainSince": null, "syncStats": null,
        "allocationStats": null, "executionStats": null,
        "error": null, "errorCode": null, "jobSecretExpiresAt": null
    }))
}

// ── 项目目录 / 进程 ───────────────────────────────────────────────────────────

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

/// macOS 的 `$TMPDIR` 路径太长（本仓库多个集成测试同款理由），统一用 `/tmp` 短前缀。
fn temp_project(name: &str) -> PathBuf {
    let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
    let dir = PathBuf::from("/tmp").join(format!("forge-cg-{name}-{}-{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".forge")).expect("创建项目目录失败");
    std::fs::create_dir_all(dir.join("home")).expect("创建隔离 HOME 失败");
    dir
}

fn write_config(project: &Path, manager_url: &str) {
    let config = format!(
        "name = \"qa-cg\"\nmanager_url = \"{manager_url}\"\ntoken = \"tok_probe\"\n\n[images.build]\nsource = \"registry\"\nimage = \"img:1\"\n"
    );
    std::fs::write(project.join(".forge/config.toml"), config).expect("写 .forge/config.toml 失败");
}

fn forge_bin() -> String {
    std::env::var("FORGE_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_forge").to_string())
}

fn spawn_forge(project: &Path, wait_timeout_secs: u64, replace: bool) -> Child {
    let mut args: Vec<String> = vec!["run".into()];
    if replace {
        args.push("--replace".into());
    }
    // 🔴 flag 必须在远端命令的**第一个词之前**：`run` 的远端命令是 trailing_var_arg，
    // 写在 `./gradlew` 之后的 forge flag 会被原样吞进远端命令（本仓库 §㉘）。
    args.push("--wait-timeout".into());
    args.push(wait_timeout_secs.to_string());
    args.push("./gradlew".into());
    args.push("assembleDebug".into());

    Command::new(forge_bin())
        .args(&args)
        .current_dir(project)
        .env("HOME", project.join("home"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("启动 forge 进程失败")
}

fn finish(child: Child) -> (i32, String, String) {
    let out = child.wait_with_output().expect("等待 forge 进程失败");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// 在 `project` 下种一条「活跃构建」记录，并**真的持有它的 flock**（判活靠锁，不靠 pid）。
///
/// 返回的 `File` **必须保活**——`drop` 掉它等价于"那个构建结束了"。
fn seed_live_build(project: &Path, job_id: &str) -> std::fs::File {
    use std::os::unix::io::AsRawFd;
    let locks_dir = project.join(".forge/state/builds");
    std::fs::create_dir_all(&locks_dir).expect("建锁目录失败");
    let lock_path = locks_dir.join(format!("{job_id}.lock"));
    let file = std::fs::OpenOptions::new()
        .create(true)
        // 显式 `truncate(false)`：这里只要一个能 flock 的 fd，**不能截断**——锁文件的内容
        // 归持有者管，而且生产代码的 `acquire_lock_at` 用的正是同一个形态
        // （`build_registry.rs`：`create(true).write(true).truncate(false)`，§67 不发明第二种）。
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .expect("建锁文件失败");
    // SAFETY: flock 只作用于本进程持有的这个 fd；drop 时由内核释放。
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    assert_eq!(rc, 0, "持锁失败（说明探针自己没造出「活跃构建」）");
    file
}

/// 写 `builds.json`。`records` 是 `(jobId, startedAtMs)`——**字段名用 camelCase**，跟
/// `BuildRecord` 的 serde 重命名一致；这里手写 JSON 而不构造 Rust 结构体，是为了让"门禁读的
/// 是不是这个格式"也成为被测的一部分。
fn write_registry(project: &Path, records: &[(&str, u64)]) {
    let builds: Vec<serde_json::Value> = records
        .iter()
        .map(|(job_id, started_at_ms)| {
            serde_json::json!({
                "jobId": job_id,
                "pid": 1,
                "command": ["forge", "run", "./gradlew", "assembleDebug"],
                "startedAtMs": started_at_ms,
                "finishedAtMs": null,
                "runnerId": null,
                "runnerName": null,
                "artifacts": [],
            })
        })
        .collect();
    std::fs::write(
        project.join(".forge/state/builds.json"),
        serde_json::to_string_pretty(&serde_json::json!({"version": 1, "builds": builds})).unwrap(),
    )
    .expect("写注册表失败");
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("时钟异常")
        .as_millis() as u64
}

/// RAII 收尾：`Drop` 时调 [`cleanup`]。
///
/// **为什么用 Drop 而不是在每个用例末尾手写一行 `cleanup(&project)`**：断言失败会 panic
/// 跳过末尾那行，而 panic 恰恰是最需要清理的时候——2026-09-09 实测，一次 m3 mutation 让
/// 3 条用例失败，就在系统里留了 2 个孤儿 daemon。
struct ProjectCleanup<'a>(&'a Path);

impl Drop for ProjectCleanup<'_> {
    fn drop(&mut self) {
        cleanup(self.0);
    }
}

/// 用例收尾：**先停掉本用例自动拉起的 `forge daemon`**，再删临时目录。
///
/// 为什么必须停：`run` 提交成功后会 best-effort 拉起一个常驻 daemon
/// （`cli/ui.rs::resolve_link_after_submit`），它**不会因为父进程退出而退出**——不停的话
/// 每跑一轮套件就在系统里留 6 个孤儿进程（2026-09-09 实测：跑了十几轮之后 `pgrep` 里躺着
/// 40 多个 `forge daemon run --sock /tmp/forge-cg-*`）。形态照抄
/// `tests/daemon_auto_spawn.rs` 的收尾（§67：不发明第二种）：连上它的 unix socket 发 `Stop`。
fn cleanup(project: &Path) {
    use std::io::{BufRead, BufReader, Write};
    let sock = project.join("home/.forge/daemon.sock");
    if sock.exists()
        && let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&sock)
    {
        let envelope = forge_client::daemon::protocol::RequestEnvelope::new(
            forge_client::daemon::protocol::Request::Stop,
        );
        if let Ok(line) = serde_json::to_string(&envelope) {
            let _ = stream.write_all(format!("{line}\n").as_bytes());
            let _ = stream.flush();
        }
        // 🔴 **必须把响应读回来再关连接**：daemon 侧的关闭信号是在
        // `writer.write_all(响应)?.flush()?` **成功之后**才触发的（`daemon/server.rs`
        // 那段「顺序不能反」的注释）。写完就 drop 会让对端写响应时撞 EPIPE，`?` 提前返回，
        // **关闭信号永远不发**——进程留着，socket 却被下面这行 `remove_dir_all` 删掉，
        // 变成一个谁也连不上的孤儿（2026-09-09 实测：第一版就是这么漏了 3/6 个 daemon）。
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let mut line = String::new();
        let _ = BufReader::new(&stream).read_line(&mut line);
    }
    let _ = std::fs::remove_dir_all(project);
}

/// 提交窗口锁现在空着吗？（非阻塞 flock 试一下，拿到就说明没人持有）
fn gate_lock_is_free(project: &Path) -> bool {
    use std::os::unix::io::AsRawFd;
    let path = project.join(".forge/state/builds.gate.lock");
    // 同 `seed_live_build`：只为拿一个能 flock 的 fd，显式不截断（生产代码同款形态）。
    let file = match std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
    {
        Ok(file) => file,
        Err(_) => return false,
    };
    // SAFETY: 只作用于本进程这个 fd；下面立刻解锁。
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        // SAFETY: 同上，配对解锁。
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        true
    } else {
        false
    }
}

/// 等到"第一个构建**登记完**、提交窗口也放开了"——**这才是启动第二个进程的正确同步点**。
///
/// 🔴 只等"manager 收到了提交"是不够的：那一刻第一个进程还在做
/// `print_link_after_submit`（可能拉 daemon）/ 写 `state` / `register`，**提交窗口锁还要再持有
/// 约 2 秒**（2026-09-09 实测：提交被记录后 1.98s 才释放）。此时启动的第二个进程会撞上
/// `BlockedSubmitting`，拿到的是"另一个 forge 正在提交构建"（不含三条出路），而不是
/// "本目录已有 N 个构建在进行"。**这条同步点写错时，本用例会随机变红**——而且变红的样子
/// 跟"门禁坏了"一模一样（§㊺）。
fn wait_until_first_build_registered(project: &Path, job_id: &str) {
    let registry = project.join(".forge/state/builds.json");
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut registered = false;
    while Instant::now() < deadline {
        if !registered
            && let Ok(text) = std::fs::read_to_string(&registry)
            && text.contains(job_id)
        {
            registered = true;
        }
        if registered && gate_lock_is_free(project) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "等不到「{job_id} 已登记且提交窗口已释放」（registry={}）",
        registry.display()
    );
}

// ── 用例 ─────────────────────────────────────────────────────────────────────

/// **核心用例**：同目录已有一个活跃构建时，第二个 `forge run` 必须**不提交**，
/// 并打印三条出路。
///
/// 判据是 manager 侧的提交条数（1，不是 2）——不是"有没有报错"。
#[test]
fn second_run_in_the_same_dir_does_not_submit_and_lists_the_ways_out() {
    let mgr = FakeManager::start();
    let project = temp_project("second-run");
    let _cleanup = ProjectCleanup(&project);
    write_config(&project, &mgr.url());

    // 第一个构建：长等待，保持存活。
    let mut first = spawn_forge(&project, 30, false);
    assert!(
        mgr.wait_for_submits(1, Duration::from_secs(20)),
        "第一个 forge 进程没能在 20s 内提交，探针环境有问题（不是被测对象的问题）"
    );
    // 🔴 等到它**登记完 + 提交窗口释放**再起第二个（见 `wait_until_first_build_registered`），
    // 否则第二个撞上的是 `BlockedSubmitting`（不含三条出路），本用例会随机变红。
    wait_until_first_build_registered(&project, "job_probe1");

    // 第二个构建：与第一个同目录。
    let second = spawn_forge(&project, 3, false);
    let (rc, stdout, stderr) = finish(second);

    println!("--- 第二个进程 rc={rc} ---\n[stdout]\n{stdout}\n[stderr]\n{stderr}");
    println!("--- manager 侧提交条数 = {} ---", mgr.submit_count());

    assert_eq!(
        mgr.submit_count(),
        1,
        "第二个进程**提交**了构建——门禁没拦住。manager 侧收到的 body: {:?}",
        mgr.submit_bodies()
    );
    assert_eq!(
        rc, NOT_READY,
        "被拦住时的退出码应为 NotReady(4)，实际 {rc}；stderr: {stderr}"
    );
    assert!(
        stderr.contains("本目录已有 1 个构建在进行"),
        "没有说明「为什么被拦」（缺活跃构建列表）。stderr: {stderr}"
    );
    assert!(
        stderr.contains("同一目录不并发构建"),
        "没给出原因。stderr: {stderr}"
    );
    assert!(
        stderr.contains("forge --replace run"),
        "缺「取消它并开始这次」这条出路。stderr: {stderr}"
    );
    assert!(
        stderr.contains("forge attach job_probe1"),
        "缺「等它跑完」这条出路。stderr: {stderr}"
    );
    assert!(
        stderr.contains("换一个工作目录"),
        "缺「确实要并行」这条出路。stderr: {stderr}"
    );

    let _ = first.kill();
    let _ = finish(first);
}

/// 两个进程**同时**启动时，也必须只有一个提交（提交窗口锁）。
///
/// 与上一条的区别：上一条第二个进程启动时第一个**已经登记完**（走注册表判定），
/// 这一条两个都在抢提交窗口（走窗口锁判定）。两条路径都要成立。
#[test]
fn simultaneous_start_lets_exactly_one_submit() {
    let mgr = FakeManager::start();
    let project = temp_project("simul");
    let _cleanup = ProjectCleanup(&project);
    write_config(&project, &mgr.url());

    let a = spawn_forge(&project, 3, false);
    let b = spawn_forge(&project, 3, false);
    let (rc_a, _out_a, err_a) = finish(a);
    let (rc_b, _out_b, err_b) = finish(b);

    println!("--- a rc={rc_a} err={err_a}\n--- b rc={rc_b} err={err_b}");
    println!("--- manager 侧提交条数 = {} ---", mgr.submit_count());

    assert_eq!(
        mgr.submit_count(),
        1,
        "两个同时启动的进程都提交了。manager 侧收到的 body: {:?}",
        mgr.submit_bodies()
    );
    let blocked = [rc_a, rc_b].iter().filter(|&&rc| rc == NOT_READY).count();
    assert_eq!(
        blocked, 1,
        "应当恰好一个被拦（rc=4）。rc_a={rc_a} rc_b={rc_b}"
    );
}

/// **反向用例（§㊸）**：本目录没有活跃构建时，门禁必须**完全不响**、照常提交。
///
/// 没有这一条，一个"永远拦住"的实现也能通过上面两条。
#[test]
fn single_run_with_no_live_build_prints_no_gate_noise() {
    let mgr = FakeManager::start();
    let project = temp_project("no-live");
    let _cleanup = ProjectCleanup(&project);
    write_config(&project, &mgr.url());

    let child = spawn_forge(&project, 1, false);
    let (rc, stdout, stderr) = finish(child);
    println!("--- rc={rc} ---\n[stdout]\n{stdout}\n[stderr]\n{stderr}");
    println!("--- manager 侧提交条数 = {} ---", mgr.submit_count());

    assert_eq!(mgr.submit_count(), 1, "没有并发时也把构建拦住了？");
    assert_ne!(
        rc, NOT_READY,
        "没有并发时不该返回 NotReady(4)。stderr: {stderr}"
    );
    assert!(
        !stderr.contains("本目录已有"),
        "没有并发却打了门禁提示。stderr: {stderr}"
    );
    assert!(
        !stderr.contains("本次没有提交"),
        "没有并发却打了门禁提示。stderr: {stderr}"
    );
}

/// 存量已经并发了 3 个（`builds.json` + 三把活锁）时，门禁要**把每一个都列出来**，
/// 并给出逐条 `forge cancel <job>`——否则用户只知道"被拦"，不知道还有两个要清。
#[test]
fn three_live_builds_are_all_listed_with_per_job_cancel_commands() {
    let mgr = FakeManager::start();
    let project = temp_project("three-live");
    let _cleanup = ProjectCleanup(&project);
    write_config(&project, &mgr.url());

    // 造"存量已并发 3 个"：注册表 + 三把**真的被持有**的 flock（判活靠锁，不靠 pid）。
    let started = now_ms().saturating_sub(60_000);
    let ids: Vec<String> = (1..=3).map(|i| format!("job_seed{i}")).collect();
    let mut held = Vec::new();
    for id in &ids {
        held.push(seed_live_build(&project, id));
    }
    let records: Vec<(&str, u64)> = ids.iter().map(|id| (id.as_str(), started)).collect();
    write_registry(&project, &records);

    let child = spawn_forge(&project, 1, false);
    let (rc, stdout, stderr) = finish(child);
    println!("--- rc={rc} ---\n[stdout]\n{stdout}\n[stderr]\n{stderr}");
    println!("--- manager 侧提交条数 = {} ---", mgr.submit_count());

    assert_eq!(mgr.submit_count(), 0, "有 3 个活跃构建时不该提交");
    assert_eq!(rc, NOT_READY, "应返回 NotReady(4)，实际 {rc}");
    assert!(
        stderr.contains("本目录已有 3 个构建在进行"),
        "没报出正确的活跃数。stderr: {stderr}"
    );
    for i in 1..=3 {
        assert!(
            stderr.contains(&format!("job_seed{i}")),
            "没列出 job_seed{i}。stderr: {stderr}"
        );
        assert!(
            stderr.contains(&format!("forge cancel job_seed{i}")),
            "没给 job_seed{i} 的逐条取消命令。stderr: {stderr}"
        );
    }
    // 🔴 判据（team-lead 2026-09-09 定）：**从上往下照第一条可执行命令敲必须能推进**。
    // 多个活跃构建时 `--replace` 只清一个、会被再拦一次，所以它**不能**排在 `forge cancel`
    // 前面（文案本身归 developer 改，这里只钉顺序这条语义，不钉具体措辞——钉措辞的断言在
    // 文案每次调整时都会假红）。
    let first_cancel = stderr
        .find("forge cancel job_seed1")
        .expect("缺逐条取消命令");
    if let Some(first_replace) = stderr.find("forge --replace run") {
        assert!(
            first_cancel < first_replace,
            "多活跃构建时，`forge --replace run` 排在 `forge cancel` 之前——照第一条敲会被再拦一次。stderr: {stderr}"
        );
    }
    assert!(
        stderr.contains("3 个活跃构建"),
        "没说明本目录有 3 个活跃构建。stderr: {stderr}"
    );

    drop(held);
}

/// 一条**已经跑了很久**（6 天 1 小时）的构建，只要它的锁还持有，就仍然是"活的"，门禁仍然拦。
///
/// 🔴 为什么单独立这一条：`build_registry.rs` 自带的"时间上限"单测用的是
/// `MAX_LIVE_AGE_MS + 1`——**年龄是从常量算出来的**，所以把常量改成 1 秒它照样绿（自我参照）。
/// 这条用**绝对年龄**钉住上限的另一侧：`MAX_LIVE_AGE_MS` 被改小 ⇒ 这条必须变红。
/// 它同时钉住提示里的年龄是**如实显示**的（8700 分钟 = 6 天 1 小时），而不是被静默丢掉。
#[test]
fn an_old_but_still_held_build_is_still_live_and_still_blocks() {
    const SIX_DAYS_AND_ONE_HOUR_MS: u64 = (6 * 24 + 1) * 60 * 60 * 1000;

    let mgr = FakeManager::start();
    let project = temp_project("old-live");
    let _cleanup = ProjectCleanup(&project);
    write_config(&project, &mgr.url());

    let started = now_ms().saturating_sub(SIX_DAYS_AND_ONE_HOUR_MS);
    let _held = seed_live_build(&project, "job_old");
    write_registry(&project, &[("job_old", started)]);

    let child = spawn_forge(&project, 1, false);
    let (rc, stdout, stderr) = finish(child);
    println!("--- rc={rc} ---\n[stdout]\n{stdout}\n[stderr]\n{stderr}");
    println!("--- manager 侧提交条数 = {} ---", mgr.submit_count());

    assert_eq!(
        mgr.submit_count(),
        0,
        "一条 6 天前开始、锁还持有的构建必须仍被当成活跃，第二个 forge 不该提交"
    );
    assert_eq!(rc, NOT_READY, "应返回 NotReady(4)，实际 {rc}");
    assert!(
        stderr.contains("本目录已有 1 个构建在进行"),
        "没把这条老构建列出来。stderr: {stderr}"
    );
    // 6 天 1 小时 = 145 小时 = 8700 分钟；`format_duration` 对 ≥60s 用 "{}m{:04.1}s" 形态。
    // 断言一个**绝对**量级，而不是常量派生值——常量被改小时这里会立刻暴露。
    assert!(
        stderr.contains("已跑 8700m"),
        "提示里的年龄不对（应约 8700 分钟 = 6 天 1 小时）。stderr: {stderr}"
    );
}

/// 用 `evaluate_gate` 的 `now_ms` 入参把"时间"当输入注入，钉住时间上限的**两侧**——
/// 这样不需要真的等 7 天，也不会把"判活"和"兜底"两个机制混成一个断言：
///
/// * 锁还持有 + 年龄在阈值内 ⇒ **拦**（判活生效，年龄不影响）；
/// * 锁还持有 + 年龄超过阈值 ⇒ **放行**（`MAX_LIVE_AGE_MS` 兜底生效——它防的是"卡死进程
///   长期占锁把提示变成永久噪音"，**不是**判活手段）。
#[test]
fn age_backstop_bounds_a_held_lock_without_replacing_it() {
    const SIX_DAYS_MS: u64 = 6 * 24 * 60 * 60 * 1000;
    const EIGHT_DAYS_MS: u64 = 8 * 24 * 60 * 60 * 1000;

    let project = temp_project("age-backstop");
    let _cleanup = ProjectCleanup(&project);
    // 固定时间基点：本用例不依赖真实时钟，也不 sleep。
    let t0 = 1_700_000_000_000_u64;
    let _held = seed_live_build(&project, "job_aged");
    write_registry(&project, &[("job_aged", t0)]);

    {
        let gate = forge_client::build_registry::evaluate_gate(&project, None, t0 + SIX_DAYS_MS);
        assert!(
            matches!(
                gate.decision,
                forge_client::build_registry::GateDecision::Blocked { .. }
            ),
            "锁还持有 + 年龄 6 天（未超上限）⇒ 必须判活并拦住，实际 {:?}",
            gate.decision
        );
    }
    {
        let gate = forge_client::build_registry::evaluate_gate(&project, None, t0 + EIGHT_DAYS_MS);
        assert!(
            matches!(
                gate.decision,
                forge_client::build_registry::GateDecision::Allow
            ),
            "锁还持有但年龄 8 天（超过上限）⇒ 兜底生效、放行，实际 {:?}",
            gate.decision
        );
    }
}
