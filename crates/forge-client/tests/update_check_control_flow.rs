//! `forge update --check` 的**控制流**性质——只能拿真二进制 + 假 `HOME` 验的那几条。
//!
//! ## 为什么这些必须是集成测试
//!
//! `--check` 有一半价值在**顺序**上：位置闸门 → 平台闸门 → `resolve_manager_url` → 查 latest，
//! 而且整条路排在 `acquire_update_lock` **之前**。这是 `run()` 的**控制流**性质，不是某个函数的
//! 输入输出 ⇒ `cli/update.rs` 里的单测打不到（`run()` 读 `HOME` / `current_exe`，注入不了）。
//! 2026-09-16 reviewer 实测确认：覆盖 `HOME` 起真二进制就能端到端验，
//! **不必**退化成源码级断言（那类断言约束的是写法不是语义，见 docs/testing/09 §110）。
//!
//! ## 🔴 断言落点是 `$HOME/.local`，不是"`HOME` 下没有任何新文件"
//!
//! `clientlog::init` 是**任何子命令**都会跑的，它往 `$FORGE_HOME/logs/` 写 `sess_*.log`
//! ⇒ 断言"`HOME` 下没有新文件"会因这条**无关**原因红。真正要钉的是 `$HOME/.local`
//!（安装布局的根）：它存不存在，等价于"`acquire_update_lock` 的 `create_dir_all` 有没有跑到"。
//!
//! ## 判别力（§㊸：有没有一个更笨的实现也能通过这些用例）
//!
//! - 闸门挪到 `resolve_manager_url` **之后** ⇒ 第 1 条当场红（会先撞"找不到 install-source"）
//! - 闸门挪回 `acquire_update_lock` **之后** ⇒ 第 1 条的 `.local` 断言当场红
//! - `run()` 里 `--quiet` 那个 `if` 删掉（恒用 `TerminalProgress::stderr()`）⇒ 第 4 条当场红
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

/// 一个必然连不上的 HTTP 地址。**明知它必然失败**：只想知道"manager 打不通"这条路的行为。
/// —— 1 号端口是特权端口，普通用户进程不可能占用，所以它永远连不上（且失败得很快）。
/// 用例里会断言错误信息确实提到这个地址，防止"探针根本没打出去"也判成通过。
const DEAD_MANAGER: &str = "http://127.0.0.1:1/";

/// macOS 的 `$TMPDIR` 路径太长（`sockaddr_un` 限制），这里用 `/tmp` 短前缀
///（同 `machine_output.rs` / `daemon_auto_spawn.rs`）。
fn short_temp_dir(name: &str) -> PathBuf {
    static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
    let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
    let dir = PathBuf::from("/tmp").join(format!("forge-updcheck-{name}-{}-{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("创建测试用临时目录失败");
    dir
}

/// 一个**裸** HOME：没有 `.forge/install-source.toml`、没有 `.local/`。
/// 它对应的真实场景就是"`cargo build` 出来的开发二进制 + 从没跑过安装器" —— `unmanaged`
/// 最典型的现场，也是 A5 / qa-C5b 点名的那台机器。
fn bare_home(dir: &Path) -> PathBuf {
    let home = dir.join("home");
    std::fs::create_dir_all(&home).expect("创建测试用 HOME 失败");
    home
}

/// 🔴 每个用例都必须带假 `HOME`：`forge` 会往 `$HOME` 落日志与状态，不重定向就写进开发机真实的
/// `~/.forge`（`machine_output.rs` 里有这条的实测记录：真实历史里攒了 10 个测试目录）。
fn run_forge(home: &Path, args: &[&str]) -> Output {
    run_exe(env!("CARGO_BIN_EXE_forge"), home, args)
}

fn run_exe(exe: &str, home: &Path, args: &[&str]) -> Output {
    Command::new(exe)
        .args(args)
        .env("HOME", home)
        .env_remove("FORGE_INVOCATION_ID")
        .output()
        .expect("启动 forge 二进制失败")
}

/// 同上，但用在 `#[tokio::test]` 里：**不能**用阻塞版（当前线程 runtime 会被 `output()` 占住，
/// 而同一条 runtime 上还跑着被测的 stub manager ⇒ 子进程的请求永远等不到回应）。
async fn run_exe_async(exe: &str, home: &Path, args: &[&str]) -> Output {
    tokio::process::Command::new(exe)
        .args(args)
        .env("HOME", home)
        .env_remove("FORGE_INVOCATION_ID")
        .output()
        .await
        .expect("启动 forge 二进制失败")
}

/// 一个只回两件事的 stub manager：`latest` 正常给版本、**下载端点一律拒绝**。
///
/// 这样 `forge update` 会真的走到"下载 CLI 发布物"这一步（而不是像打不通的地址那样在第一个
/// 请求上就停），于是进度行的正对照能覆盖到**发过一轮请求之后**的那个阶段。
async fn spawn_stub_manager() -> String {
    use axum::response::IntoResponse;
    let router = axum::Router::new()
        .route(
            "/v1/client/latest",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({"version": "999.0.0", "origin": "ci"}))
            }),
        )
        .route(
            "/v1/client/releases/{version}/download/{platform}",
            axum::routing::get(|| async {
                (
                    axum::http::StatusCode::CONFLICT,
                    axum::Json(serde_json::json!({"error": "no such release"})),
                )
                    .into_response()
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定测试端口失败");
    let addr = listener.local_addr().expect("取测试端口地址失败");
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    format!("http://{addr}")
}

/// 把真二进制**拷**进假 HOME 的受管位置（`~/.local/lib/forge/<版本>/forge`），返回那份拷贝。
///
/// 🔴 **必须是拷贝，不能是软链**：位置闸门（`layout_owns_exe`）会先 `canonicalize`，
/// 软链会被解析回 `target/debug/forge` ⇒ 判成"不在受管位置"，于是这些用例测的东西**整个反过来**
///（它们要测的正是"受管位置上才继续往下走"）。
fn managed_exe(home: &Path) -> PathBuf {
    let dst = home.join(".local/lib/forge/9.9.9/forge");
    std::fs::create_dir_all(dst.parent().expect("版本目录有父目录")).expect("建受管版本目录失败");
    std::fs::copy(env!("CARGO_BIN_EXE_forge"), &dst).expect("把真二进制拷进受管位置失败");
    dst
}

fn stdout_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// 断言退出码，失败时把 stdout/stderr 一起打出来（否则 CI 上只看到"断言失败"，看不到原因）。
fn assert_code(out: &Output, expect: i32, what: &str) {
    assert_eq!(
        out.status.code(),
        Some(expect),
        "{what}：退出码不对\nstdout: {}\nstderr: {}",
        stdout_of(out),
        stderr_of(out)
    );
}

/// ① 🔴 **位置闸门早于 `resolve_manager_url`，也早于 `acquire_update_lock`**。
///
/// 一台"开发构建 + 从没跑过安装器"的机器（裸 HOME）：没有 `~/.forge/install-source.toml`。
/// 闸门顺序错了的话，它会先撞"找不到 install-source"（**exit 2** + 一句把人指去**创建那个文件**
/// 的文案），而不是这台机器真正该得到的 `unmanaged` —— 用户会照那个错误的下一步做完一圈，
/// 再发现位置还是不对。
///
/// 同时钉住"早于锁"：`acquire_update_lock` 先 `create_dir_all` 再 `create_new`
/// ⇒ 闸门排在锁后面的话，`$HOME/.local` 会被**建出来**，"`--check` 不改任何文件"当场破功。
#[test]
fn check_reports_unmanaged_on_a_bare_home_before_asking_for_a_manager_or_taking_the_lock() {
    let dir = short_temp_dir("bare-home");
    let home = bare_home(&dir);
    assert!(
        !home.join(".forge/install-source.toml").exists(),
        "前提没成立：这台机器不该有 provenance 文件"
    );

    let out = run_forge(&home, &["update", "--check"]);
    assert_eq!(
        stdout_of(&out),
        format!("unmanaged {}\n", home.join(".local/lib/forge").display()),
        "位置闸门要报它自己那一格（不是 manager 地址那一格）\nstderr: {}",
        stderr_of(&out)
    );
    assert_code(&out, 0, "`--check` 恒 0（闸门结论不是错误）");
    assert!(
        !home.join(".local").exists(),
        "闸门必须排在 acquire_update_lock 之前（它先 create_dir_all）——$HOME/.local 不该存在"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// ② 非 check 路径**同一个理由**：同一台裸 HOME 上，`forge update` 说的是"不在自更新管理的
/// 位置"，**不是**"找不到 install-source"。
///
/// 这一条与 ① 是一对：两条路径的闸门顺序统一之后，"同一台机器、两条路径、两个理由"这类分歧
///（§㉞ 那一族）在结构上不该再出现。
#[test]
fn update_without_check_refuses_with_the_same_position_gate_reason() {
    let dir = short_temp_dir("bare-home-noncheck");
    let home = bare_home(&dir);

    let out = run_forge(&home, &["update"]);
    let stderr = stderr_of(&out);
    assert_code(&out, 2, "位置闸门是用法档：重试同一条命令永远不会变好");
    assert!(stderr.contains("不在自更新管理的位置"), "实际 stderr: {stderr}");
    assert!(
        !stderr.contains("install-source"),
        "两条路径必须是同一个理由（位置闸门先说话）: {stderr}"
    );
    assert!(
        !home.join(".local").exists(),
        "非 check 路径同样要早于锁（否则未受管机器会先被建出目录、再被拒）"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// ③ manager 打不通是**检查失败**，不是"查到某个状态" ⇒ 走既有错误码 + stderr，
/// **不适用** `--check` 的"恒 0"，而且 stdout 上**一个 token 都不该有**。
///
/// 为了凑"恒 0"打一行空 token（或把错误咽掉），等于把一次**失败**的查询汇报成一次**成功**的
/// 查询——消费方会拿它当"这台机器没有新版本"。
#[test]
fn check_reports_a_manager_failure_as_an_error_not_a_token() {
    let dir = short_temp_dir("dead-manager");
    let home = bare_home(&dir);
    let exe = managed_exe(&home);

    let out = run_exe(
        exe.to_str().expect("路径是 UTF-8"),
        &home,
        &["update", "--check", "--manager-url", DEAD_MANAGER],
    );
    assert_code(&out, 3, "基础设施失败 ⇒ Infra(3)");
    assert!(
        stdout_of(&out).is_empty(),
        "stdout 上不该有 token: {:?}",
        stdout_of(&out)
    );
    let stderr = stderr_of(&out);
    assert!(!stderr.is_empty(), "错误要说清原因");
    // 探针合法性（§104 正对照）：错误信息里确实提到那个地址 ⇒ "打出去了、只是连不上"，
    // 而不是"压根没发请求"或"被别的闸门挡在前面"。
    assert!(
        stderr.contains("127.0.0.1:1"),
        "错误信息里该出现请求的地址，实际: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// ④ 🔴 **`--quiet` 抑制进度行——钉的是接线，不是那个 helper 函数**。
///
/// 进度行走 `TerminalProgress::stderr()`，非 tty 下每个阶段打一行 `forge update: <阶段>`。
/// reviewer 2026-09-16 指出：只给 `update_progress_is_silent` 写单测是不够的——把 `run()` 里
/// 那个 `if` 删掉、恒用 `TerminalProgress::stderr()`，helper 用例照样绿。**接线只能在这里测**。
///
/// 用"manager 打不通"造一个**一定会走到阶段输出**的场景，然后对照（§㊸ 要的正对照）：
/// 不加 `--quiet` 必须**看得见**那行——否则"加了就看不见"可能只是因为这个场景压根不打阶段行，
/// 与 `--quiet` 无关，那样这条用例什么都没验。
#[test]
fn quiet_silences_the_progress_lines_not_just_the_helper_function() {
    let dir = short_temp_dir("quiet-progress");
    let home = bare_home(&dir);
    let exe = managed_exe(&home);
    let exe = exe.to_str().expect("路径是 UTF-8");

    let loud = run_exe(exe, &home, &["update", "--manager-url", DEAD_MANAGER]);
    let loud_err = stderr_of(&loud);
    assert_code(&loud, 3, "基线（不加 --quiet）同样是失败");
    assert!(
        loud_err.contains("forge update:"),
        "正对照失败：这个场景本该打出阶段行，没有它的话本条用例测不到任何东西: {loud_err}"
    );

    let quiet = run_exe(exe, &home, &["update", "--quiet", "--manager-url", DEAD_MANAGER]);
    let quiet_err = stderr_of(&quiet);
    assert_code(&quiet, 3, "静音不改变结论与退出码");
    assert!(
        !quiet_err.contains("forge update:"),
        "--quiet 要连**进度行**一起压掉，而不只是成功那几行: {quiet_err}"
    );
    assert!(
        !quiet_err.is_empty(),
        "--quiet 只留非零退出码的**信息**，不是把失败也静音"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// ④b 🔴 同一格，但**把正对照做到下载阶段**——reviewer 2026-09-16 的实测口径是
/// 「不带 `--quiet` stderr 4 行、带 `--quiet` 只剩 1 行 ✕，exit 都是 2」。
///
/// 与 ④ 是**两条独立的路**，刻意保留冗余：④ 的 manager 打不通，第一个请求就停 ⇒ 只覆盖
/// 到「检查最新版本」那一行；这一条让 `/v1/client/latest` 正常回版本，于是客户端真的走到
/// **下载**（`--force` 把开发构建按基线纳入比较，本地基线必然 < `999.0.0` ⇒ `Upgrade`），
/// 下载端点回 4xx ⇒ `Rejected{stage:"download"}` ⇒ 既有退出码表里未知 code 落 `Usage(2)`。
///
/// 两条都在 ⇒ 删掉 `run()` 里那个 `if` 时**两条一起红**（§㊸ 附则：一道防线只有一条测试宽
/// 是可以接受的，但要写下来；这里不是那种情况，两条各自独立覆盖不同的阶段）。
#[tokio::test]
async fn quiet_silences_the_download_phase_too_not_only_the_first_one() {
    let dir = short_temp_dir("quiet-download-phase");
    let home = bare_home(&dir);
    let exe = managed_exe(&home);
    let exe = exe.to_str().expect("路径是 UTF-8");
    let manager = spawn_stub_manager().await;

    let loud = run_exe_async(exe, &home, &["update", "--force", "--manager-url", &manager]).await;
    let loud_err = stderr_of(&loud);
    assert_code(&loud, 2, "下载被 manager 拒绝 ⇒ 走既有退出码表（未知 code ⇒ Usage(2)）");
    // 正对照必须**走到"发过一轮请求之后"的阶段**：只有「检查最新版本」这一行说明请求在
    // 第一个阶段就断了，那条路 ④ 已经覆盖，这条就没测到要测的东西。
    for phase in ["检查最新版本", "下载 CLI 发布物"] {
        assert!(
            loud_err.contains(&format!("forge update: {phase}")),
            "正对照失败：本该打出阶段行「{phase}」，实际 stderr: {loud_err}"
        );
    }

    let quiet = run_exe_async(
        exe,
        &home,
        &["update", "--force", "--quiet", "--manager-url", &manager],
    )
    .await;
    let quiet_err = stderr_of(&quiet);
    assert_code(&quiet, 2, "静音不改变结论与退出码");
    assert!(
        !quiet_err.contains("forge update:"),
        "--quiet 要连进度行一起压掉（含下载阶段那一行）: {quiet_err}"
    );
    assert!(
        quiet_err.contains('✕'),
        "--quiet 只留非零退出码的**信息**，失败本身仍要说出来: {quiet_err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// ⑤ `--check --quiet`：**token 照打**。
///
/// token 是这次查询的**结果本身**，既不是进度行也不是成功输出 ⇒ 不受 `--quiet` 抑制。
/// 压掉它的话，`--check --quiet` 就成了一条什么都不输出、却恒返回 0 的命令——
/// 把查询做成静默默认（过不了 §㊽）。
#[test]
fn check_token_is_not_suppressed_by_quiet() {
    let dir = short_temp_dir("check-quiet");
    let home = bare_home(&dir);

    let out = run_forge(&home, &["update", "--check", "--quiet"]);
    assert_code(&out, 0, "`--check` 恒 0");
    assert_eq!(
        stdout_of(&out),
        format!("unmanaged {}\n", home.join(".local/lib/forge").display()),
        "--quiet 不能把 token 一起吞掉"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
