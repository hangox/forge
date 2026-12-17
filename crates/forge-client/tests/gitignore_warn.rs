//! `crate::config::ensure_forge_gitignore` 的端到端契约测试——**必须 `cargo test` 才能跑，
//! 依赖真实编译出的 `forge` 二进制**（`CARGO_BIN_EXE_forge` 只在集成测试里设置）。
//!
//! 【为什么不能只用单测】`config/project.rs` 里的单测已经覆盖了"文件该不该被重写"这条纯逻辑，
//! 但 2026-09-02 复核抓到的真缺陷恰恰是**"保守不碰"分支完全静默**——`eprintln!` 写的是这个
//! 进程真实的 stderr，单元测试跑在共享的 `cargo test` 进程里，没有干净的办法只捕获某一条
//! `#[test]` 自己那次调用产生的 stderr（会跟同进程里并行跑的其它用例混在一起）。真正验证
//! "这条提示用户看得见"，只能像这里一样跑一个**真实的独立子进程**、拿它自己的 `Output.stderr`
//! ——这也是本仓库既有的 `machine_output.rs` 用的同一套手法，不是这里新发明的。
//!
//! 【为什么两条用例都用，不是只测其中一种】`ensure_forge_gitignore` 有两个调用点
//! （`cli/pull.rs` 和 `clientlog.rs::log_dir()`），这里选 `forge capabilities`——它不碰
//! 网络、不需要真实 manager，但会经 `clientlog::init()` → `log_dir()` 无条件触发
//! `ensure_forge_gitignore`（`main.rs` 在分发到具体子命令之前就调用了 `clientlog::init()`）。
//! 这条路径正是复核指出的、`eprintln!` 之所以不能放在 `tracing::warn!` 里的那个调用点——
//! 它发生在 `clientlog::init()` **还没装上全局 tracing 订阅者**的时刻，用真实子进程跑一遍
//! 才能证明"就算在那个时间点，这条提示也真的到了用户的终端"，不是纸面推理。

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

/// 真实内容取自 `tests/ci-smoke/project/.forge/.gitignore`（2026-09-02，复核抓到缺陷时的
/// 现场快照）——**不是简化样本**。团队复核明确要求："这个缺陷正是因为真实内容比样本复杂
/// 才漏掉的"，所以这里逐字节照抄，不重新编一份"看起来差不多"的内容。
const CI_SMOKE_REAL_GITIGNORE: &str = "\
# forge 运行期产物不进 git：本地手动跑冒烟时，产物/日志会落在这里（.forge/outputs、.forge/logs）。
# config.toml 必须进仓库（接入信息），这两样不能。
outputs/
logs/
";

/// macOS `$TMPDIR` 路径太长会撞 unix socket 路径限制（`machine_output.rs`/`daemon_auto_spawn.rs`
/// 同一个理由），这里同样用 `/tmp` 短前缀，虽然这条测试本身不用 socket，但保持一致更省心。
fn short_temp_dir(name: &str) -> PathBuf {
    static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
    let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
    let dir = PathBuf::from("/tmp").join(format!("forge-gw-{name}-{}-{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("创建测试用临时目录失败");
    dir
}

fn write_minimal_project(dir: &std::path::Path, gitignore: &str) {
    std::fs::create_dir_all(dir.join(".forge")).expect("创建 .forge 失败");
    // `ProjectConfig::discover` 只要求 `name` 必填，其它字段都有 default——这条测试完全
    // 不碰网络，manager_url/token 用不上，不写反而更能证明"这个提示不依赖工程配置完整"。
    std::fs::write(dir.join(".forge/config.toml"), "name = \"gitignore-warn-test\"\n").expect("写 .forge/config.toml 失败");
    std::fs::write(dir.join(".forge/.gitignore"), gitignore).expect("写 .forge/.gitignore 失败");
}

/// 起一次真实 `forge`（`capabilities` 不碰网络，正好只验配置层）。
///
/// 🔴 **必须给假 HOME**：`capabilities` 与其它命令一样会在启动早期往 `$HOME/.forge/` 落
/// 客户端日志（`clientlog::init` 的 `log_dir()`），不隔离就是往开发机真实 `~/.forge/` 里写
/// 东西——`machine_output.rs` 上就是这么被发现的（reviewer 2026-09-11）。这里能直接给子进程
/// 设 `HOME`（`Command::env`），不需要像 `daemon_auto_spawn.rs` 那样改本进程环境。
fn run_capabilities_in(dir: &std::path::Path, home: &std::path::Path) -> std::process::Output {
    let exe = env!("CARGO_BIN_EXE_forge");
    Command::new(exe)
        .args(["capabilities", "--output", "json"])
        .current_dir(dir)
        .env("HOME", home)
        .output()
        .expect("运行 forge capabilities 失败")
}

/// 【复核抓到的真缺陷，本条锁定修复】真实的、带手写注释的 `.forge/.gitignore`（内容跟
/// `tests/ci-smoke/project/.forge/.gitignore` 逐字节一致）现在应该被**迁移**成白名单形态，
/// 而不是被误判成"用户手改过"保守跳过——这是 `is_legacy_blacklist_form` 放宽注释判据后
/// 直接的行为验证，不只是看返回值，是看磁盘上的真实文件内容。
#[test]
fn real_ci_smoke_gitignore_with_comments_gets_migrated_and_prints_no_warning() {
    let dir = short_temp_dir("migrate");
    let home = short_temp_dir("migrate-home");
    write_minimal_project(&dir, CI_SMOKE_REAL_GITIGNORE);

    let out = run_capabilities_in(&dir, &home);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("未自动升级为白名单"),
        "带注释的旧黑名单形态现在应该被迁移，不应该走到'保守不碰'分支、也不应该打印这条警告，实际 stderr: {stderr}"
    );

    let content = std::fs::read_to_string(dir.join(".forge/.gitignore")).expect("读回 .forge/.gitignore 失败");
    assert_eq!(
        content,
        forge_client::config::FORGE_GITIGNORE_CONTENT,
        "应该被整体重写成白名单目标内容，实际内容: {content}"
    );
}

/// 【复核抓到的真缺陷，本条锁定修复】真正"用户手改过、不该被动"的内容（在旧黑名单基础上
/// 多加了一条自己的规则，不是纯注释）——**必须仍然保守不动**（这条方向没有变），但**不再是
/// 静默的**：真实子进程的 stderr 必须出现明确提示，且提示里点名了具体是哪个文件。
#[test]
fn genuinely_customized_gitignore_is_left_untouched_but_warns_on_real_stderr() {
    let dir = short_temp_dir("warn");
    let home = short_temp_dir("warn-home");
    let customized = "# forge 运行期产物不进 git\noutputs/\nlogs/\n*.local.json\n";
    write_minimal_project(&dir, customized);

    let out = run_capabilities_in(&dir, &home);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("未自动升级为白名单"), "手改过的内容应该打印提示，实际 stderr: {stderr}");
    assert!(
        stderr.contains(".forge/.gitignore") || stderr.contains(&dir.join(".forge/.gitignore").display().to_string()),
        "提示里应该点名具体是哪个文件，实际 stderr: {stderr}"
    );

    let content = std::fs::read_to_string(dir.join(".forge/.gitignore")).expect("读回 .forge/.gitignore 失败");
    assert_eq!(content, customized, "手改过的内容不应该被覆盖，实际内容: {content}");
}

/// 【2026-09-17 真实误报，本条锁定修复】acme_iOS 工程 `.forge/.gitignore` 的真实内容：
/// 白名单结构不变，只是额外放行了 `recipe.md`、改了注释。它已经达到"默认全部忽略"的目标，
/// 真实 `forge` 子进程**不应再打印"像是手改过"的警告**，也不应改动文件。
#[test]
fn whitelist_with_extra_allowed_files_prints_no_warning_and_is_left_as_is() {
    let dir = short_temp_dir("superset");
    let home = short_temp_dir("superset-home");
    let ios_real = "\
# .forge/ 下默认全部不进 git：运行期产物（logs/ outputs/ state/）、
# 本机缓存（range-probe-cache.json）都不该提交。
# 只有接入信息（config.toml）、工程说明书（recipe.md）和本文件自身需要进仓库。
# ⚠️ 采用【默认忽略 + 白名单放行】而不是逐个列黑名单——
#    黑名单每加一个新产物就要记得补一条，已经因此漏过 range-probe-cache.json 和 state/。
*
!.gitignore
!config.toml
!recipe.md
";
    write_minimal_project(&dir, ios_real);

    let out = run_capabilities_in(&dir, &home);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("未自动升级为白名单"), "白名单超集不应打印手改警告，实际 stderr: {stderr}");

    let content = std::fs::read_to_string(dir.join(".forge/.gitignore")).expect("读回 .forge/.gitignore 失败");
    assert_eq!(content, ios_real, "额外放行的条目不应被改写，实际内容: {content}");
}
