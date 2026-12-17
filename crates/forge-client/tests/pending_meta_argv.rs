//! `~/.forge/history/pending/<runId>/meta.json` 里那两条**非事件来源**字段的端到端覆盖
//! （docs/client/13 §四 阶段 0.1：`forgeArgv` / `invocationId`）。
//!
//! 【为什么必须是集成测试，单测补不了】这两个字段的来源是 `std::env::args_os()` 与
//! `history_base()`——单测里前者是**测试 harness 的** argv（根本不是 forge 的命令行），
//! 后者指向真实 `$HOME`。所以 `cli/run.rs` 那半截接线（记 argv、传给 init_pending）
//! 与 `file_sink::init_pending`/`history_base` 那两行前置，只有在**真二进制 + 真 HOME**
//! 下才被真正执行。reviewer 对上一版的判词是"生产写入路径零覆盖"，这份就是那半边的答案；
//! `ide/file_sink.rs` 的 18 条单测现在直接跑生产的 `init_with_base`，是另一半。
//!
//! 【为什么不发真构建】全程只连 127.0.0.1 的黑洞端口（`127.0.0.1:1`），任何真实请求
//! 都会以 Connection refused 现身。落盘发生在提交**之前**（`cli/run.rs` 的
//! `init_pending` 早于配置发现与 manager 提交），所以"跑一次必然失败的 forge run"
//! 恰好是拿到这份 meta 的最短路径。
//!
//! ⚠️ 本文件不碰真实 `~/.forge/`：子进程的 `HOME` 指向临时目录（`Command::env`，
//! 不动本进程的环境——`set_var` 会跟同进程并行的测试互相污染）。
//!
//! 【它防的是哪个具体缺陷】`forgeArgv` 是"重跑时重放的那条命令行"。它一旦少一段
//! （比如忘了 `.skip(1)`，把程序路径也记进去），重跑起的就是
//! `forge /path/to/forge run …` ⇒ `unrecognized subcommand` ⇒ 进程当场退出——而**记录
//! 本身看起来完全正常**（JSON 合法、字段齐全、长度就多一项）。所以这里断言的是**逐项相等**
//! 的完整 argv，而不是"字段存在"。

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

static SEQ: AtomicUsize = AtomicUsize::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let i = SEQ.fetch_add(1, Ordering::SeqCst);
    let d = PathBuf::from("/tmp").join(format!("forge-pending-meta-{tag}-{}-{i}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("创建临时目录失败");
    // macOS 的 /tmp 是 symlink；不 canonicalize 会让路径比较与 `$HOME` 边界判断走偏
    // （本仓库踩过：见 tests/run_subcommand_syntax.rs 的同一句注释）。
    std::fs::canonicalize(&d).expect("canonicalize 失败")
}

/// 造一个"配置完整、但 manager 在黑洞端口"的工程 + 独立 HOME。返回 `(工程目录, HOME)`。
///
/// ⚠️ 配置必须**完整**（含 `[images.build]` 与 `[run].image`）：缺了它们，构建会在本地
/// `resolve_run_image` 就退出、走不到提交层——那时 pending 目录**仍然会存在**（落盘在更前），
/// 于是这条用例会以错误的理由通过（它想验的是正常路径上的记录，不是"崩得早也留了目录"）。
fn project_and_home(tag: &str) -> (PathBuf, PathBuf) {
    let home = temp_dir(&format!("{tag}-home"));
    let project = temp_dir(&format!("{tag}-proj"));
    std::fs::create_dir_all(project.join(".forge")).expect("建 .forge 失败");
    std::fs::write(
        project.join(".forge/config.toml"),
        "name = \"pending-meta-test\"\ntoken = \"fgp_test_not_a_real_token\"\n\
         manager_url = \"http://127.0.0.1:1\"\n\n\
         [images.build]\nsource = \"registry\"\nimage = \"alpine:latest\"\n\n\
         [run]\nimage = \"build\"\nartifacts = [\"build/out.txt\"]\n",
    )
    .expect("写配置失败");
    (project, home)
}

fn forge_at(project: &Path, home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_forge"))
        .args(args)
        .current_dir(project)
        .env("HOME", home)
        // 清掉可能从外层继承进来的预分配 id：本用例验的是"没有预分配时自己生成"这条路径
        // （那条路径才写 invocationId = 自己生成的 runId）。
        .env_remove("FORGE_INVOCATION_ID")
        .output()
        .expect("运行 forge 失败")
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// 读唯一的那个 pending 目录里的 meta.json，连同目录名（= runId）一起返回。
fn read_pending_meta(home: &Path) -> (String, serde_json::Value) {
    let root = home.join(".forge").join("history").join("pending");
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(&root)
        .unwrap_or_else(|err| panic!("读不到 {}：{err}", root.display()))
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    assert_eq!(dirs.len(), 1, "应当只有这一次运行的 pending 目录，实际 {dirs:?}");
    let run_id = dirs[0].file_name().unwrap().to_string_lossy().to_string();
    let raw = std::fs::read_to_string(dirs[0].join("meta.json")).expect("pending 目录里应有 meta.json");
    (run_id, serde_json::from_str(&raw).expect("meta.json 应是合法 JSON"))
}

fn cleanup(project: &Path, home: &Path) {
    let _ = std::fs::remove_dir_all(project);
    let _ = std::fs::remove_dir_all(home);
}

/// `forge run <flag> <远端命令…>` 落盘时：
/// - `forgeArgv` = **完整 argv**（含 `run` 与 flag），逐项相等；
/// - `invocationId` = 预分配/自己生成的那个 runId，**等于 pending 目录名**；
/// - 对照：`command` 只有**远端命令**（不含 `run`/flag）——两个字段含义不同，这正是新字段
///   存在的理由（老实现拿 `command` 当命令行去重跑，于是必然少 `run`）。
#[test]
fn pending_meta_records_full_forge_argv_and_invocation_id() {
    let (project, home) = project_and_home("argv");
    let out = forge_at(&project, &home, &["run", "--tag", "macos", "./gradlew", "help"]);
    let all = text(&out);

    let (run_id, meta) = read_pending_meta(&home);
    assert!(
        all.contains("/v1/builds"),
        "这条用例的前提是它走到了提交层（落盘在提交之前，但只有正常路径上的记录才有意义）；\
         实际输出：{all}"
    );
    assert_eq!(
        meta["forgeArgv"],
        serde_json::json!(["run", "--tag", "macos", "./gradlew", "help"]),
        "forgeArgv 必须是完整 argv（逐项相等）"
    );
    assert_eq!(
        meta["invocationId"],
        serde_json::Value::String(run_id.clone()),
        "invocationId 必须等于 pending 目录名"
    );
    assert!(
        run_id.starts_with("sess_"),
        "自身生成的 runId 应是 sess_ 前缀，实际 {run_id}"
    );
    assert_eq!(
        meta["command"],
        serde_json::json!(["./gradlew", "help"]),
        "对照：command 只有远端命令"
    );
    cleanup(&project, &home);
}

/// 外部预分配（`FORGE_INVOCATION_ID`，观察台重跑那条路径）时，落盘目录名**就是**那个预分配值
/// ——这一格断了的话，接口返回的 runId 与磁盘上的目录名会对不上，而两边都看不出异常。
#[test]
fn preallocated_invocation_id_becomes_the_pending_dir_name() {
    let (project, home) = project_and_home("preallocated");
    let preallocated = "sess_1788000000000_4242_7";
    let out = Command::new(env!("CARGO_BIN_EXE_forge"))
        .args(["run", "./gradlew", "help"])
        .current_dir(&project)
        .env("HOME", &home)
        .env("FORGE_INVOCATION_ID", preallocated)
        .output()
        .expect("运行 forge 失败");
    let all = text(&out);
    assert!(all.contains("/v1/builds"), "前提：走到了提交层；实际输出：{all}");

    let (run_id, meta) = read_pending_meta(&home);
    assert_eq!(run_id, preallocated, "pending 目录名必须是预分配的那个值");
    assert_eq!(meta["invocationId"], preallocated);
    assert_eq!(meta["forgeArgv"], serde_json::json!(["run", "./gradlew", "help"]));
    cleanup(&project, &home);
}
