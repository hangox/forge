//! `forge prune` 的**命令面**性质——只能拿真二进制 + 假 `HOME` 验的那几条。
//!
//! ## 为什么这几条必须是集成测试
//!
//! `crates/forge-client/src/cli/update.rs` 里的 `prune_*` 单测直接在 `run_prune_inner` 上跑，
//! 它们证明得了"算得对、删之前先算"，**证明不了下面这两件事**：
//!
//! 1. **`prune` 真的出现在 `forge --help` 里**（用户点名的第三条要求：别做成隐藏 flag）。
//!    这是 `main.rs` 里那个 `Command` 枚举的性质，单测看不见它。
//! 2. **`--dry-run` 这个 flag 真的被接到了"不执行删除"那一条分支上**，而且真跑在假 `HOME`
//!    上**确实一个字节都没动**。单测里那个 bool 是测试自己传的——它证明不了 CLI 传进来的
//!    是同一个 bool。
//!
//! ## 🔴 这一条**不做真删**
//!
//! 真删的那一格（真的删掉一批版本目录、逐项核对）按用户 2026-09-20 的指示放在 **Tart VM** 里
//! 做——那需要造一个像真机那样的 `~/.local/lib/forge`。这里只跑 `--dry-run`：它按定义
//! 不删任何东西，而"它确实没删"正是本文件第 2 条要证的事。
//!
//! ## 判别力（§㊸：有没有一个更笨的实现也能通过这些用例）
//!
//! - `Command::Prune` 从枚举里删掉（或加上 `hide = true`）⇒ 第 1 条当场红。
//! - `run_prune` 把 `args.dry_run` 写死成 `false`（即"dry-run 其实也真删"）⇒ 第 2 条的
//!   快照断言当场红，而**第 2 条的清单断言仍然会绿**——这正是要把两者分开断言的原因。
//! - `run_prune` 改回用 `Layout::from_home`（unix 布局）⇒ 在 unix 上仍然绿。⚠️ 这一格
//!   **本文件覆盖不了**（它只在 Windows 上会红），如实标注。
#![cfg(unix)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

/// macOS 的 `$TMPDIR` 路径太长（`sockaddr_un` 限制），这里用 `/tmp` 短前缀
///（同 `update_check_control_flow.rs` / `machine_output.rs`）。
fn short_temp_dir(name: &str) -> PathBuf {
    static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
    let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
    let dir = PathBuf::from("/tmp").join(format!("forge-prune-{name}-{}-{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("创建测试用临时目录失败");
    dir
}

/// 🔴 每个用例都必须带假 `HOME`：`forge` 会往 `$HOME` 落日志与状态，不重定向就写进开发机真实的
/// `~/.forge`（`machine_output.rs` 里有这条的实测记录：真实历史里攒了 10 个测试目录）。
fn run_forge(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_forge"))
        .args(args)
        .env("HOME", home)
        .env_remove("FORGE_INVOCATION_ID")
        .output()
        .expect("启动 forge 二进制失败")
}

/// 把一个目录的 mtime 拨到 `age_secs` 秒之前——造出"哪个版本更新"这个排序键。
/// **刻意不用 sleep**：8 个目录要等 8 秒，而且只能靠运气撞上"当前版本恰好最旧"这种排布。
fn set_dir_age(dir: &Path, age_secs: u64) {
    let when = std::time::SystemTime::now() - std::time::Duration::from_secs(age_secs);
    std::fs::File::open(dir)
        .expect("打开目录")
        .set_modified(when)
        .expect("设置目录 mtime");
}

/// 递归列出 `root` 之下的全部路径（不含 `root` 自己）。遇软链不下降。
fn snapshot(root: &Path) -> BTreeSet<PathBuf> {
    let mut out = BTreeSet::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                stack.push(path.clone());
            }
            out.insert(path);
        }
    }
    out
}

/// 造一个**像用户真机那样**的安装根目录：N 个版本目录 + `versions/` 归档根 + `staging/` 空目录
/// + 顶层 `live` 文件 + 一个"名字不像版本、底下却有 forge"的目录（真机上实测见过它）。
///
/// 返回 `(home, 预期会被回收的那几个路径)`。
///
/// 新旧关系用 mtime 造：`0.22.0` 最旧 …… `0.22.7` 最新。软链指向 `0.22.7`（当前版本），
/// 于是候选池 = 8 个顶层版本目录 + `versions/0.22.7` 那份归档 = **9 个**（归档的名字与当前
/// 版本相同，闸门一按名字跳过它）⇒ 保留当前 + 最近 2 个 = 3，出界 5 个。
fn user_shaped_home() -> (PathBuf, Vec<PathBuf>) {
    let home = short_temp_dir("cli-surface");
    let root = home.join(".local/lib/forge");
    std::fs::create_dir_all(&root).expect("建安装根目录");

    let mut doomed = Vec::new();
    for i in 0..8u64 {
        let name = format!("0.22.{i}");
        let dir = root.join(&name);
        std::fs::create_dir_all(&dir).expect("建版本目录");
        std::fs::write(dir.join("forge"), vec![b'x'; 16]).expect("写版本二进制");
        set_dir_age(&dir, (8 - i) * 100); // 0.22.0 最旧（800s），0.22.7 最新（100s）
        if i < 5 {
            doomed.push(dir);
        }
    }

    // 归档根：一份与当前版本同名的归档（`archive_live_binary` 造出来的形状）。
    let archive = root.join("versions/0.22.7");
    std::fs::create_dir_all(&archive).expect("建归档目录");
    std::fs::write(archive.join("forge"), b"archived").expect("写归档二进制");
    // 本流程自己的临时区（正常路径上每次都被清掉，这里留一个空目录）。
    std::fs::create_dir_all(root.join("staging")).expect("建 staging");
    // 顶层 `live` 稳定路径（D4 之后真正被执行的那个**文件**）。
    std::fs::write(root.join("forge"), vec![b'l'; 32]).expect("写 live 二进制");
    // 真机上实测见过的那个目录：名字不以数字开头，底下却有 `forge`。
    let stray = root.join("ios-artifact-pull-test");
    std::fs::create_dir_all(&stray).expect("建杂项目录");
    std::fs::write(stray.join("forge"), b"precious").expect("写杂项内容");

    // PATH 上那条软链 —— unix 的"当前版本指针"，指向最新的那个版本目录。
    let bin = home.join(".local/bin");
    std::fs::create_dir_all(&bin).expect("建 bin");
    std::os::unix::fs::symlink(root.join("0.22.7/forge"), bin.join("forge")).expect("建软链");

    (home, doomed)
}

/// 从"Commands:"那一段里取字——避免拿一个恰好出现在别处（例如 `--help` 的说明文字里）的词
/// 当命中。取不到那一段就直接失败（说不清为什么，就别说"通过了"）。
fn commands_section(help: &str) -> String {
    let start = help.find("Commands:").expect("`forge --help` 里必须有 Commands 段");
    let rest = &help[start..];
    let end = rest.find("Options:").unwrap_or(rest.len());
    rest[..end].to_string()
}

/// 🔴 用户点名的第三条：**`forge prune` 在 `--help` 里可见**，不是隐藏 flag。
///
/// ⚠️ 正对照（§104）：同一段里必须还能看到 `update` 与 `run`——否则"找得到 prune"可能只是
/// 因为这段根本是别的东西，"命令表存在"这件事本身没被证明。
#[test]
fn forge_help_里能看见_prune_不是隐藏_flag() {
    let home = short_temp_dir("cli-help");
    let out = run_forge(&home, &["--help"]);
    assert!(out.status.success(), "`forge --help` 必须成功退出：{:?}", out);
    let help = String::from_utf8_lossy(&out.stdout).to_string();
    let commands = commands_section(&help);

    // 正对照：这一段确实是命令表。
    for anchor in ["update", "run", "jobs"] {
        assert!(commands.contains(anchor), "正对照失败：命令表里看不到 `{anchor}`，那这一段不是命令表：\n{commands}");
    }
    // 被判定的那一个：命令表里必须有一条以 `prune` 开头的行。
    assert!(
        commands.lines().any(|line| line.trim_start().starts_with("prune")),
        "🔴 `forge --help` 的命令表里必须有 `prune` 这一条（不许 hide）：\n{commands}"
    );

    // 同一件事的第二半：**它自己的 flag 也得看得见**——`--dry-run` 正是用户拿来做决策的
    // 那一次调用，藏起来这条命令就没有存在的意义了。
    let sub = run_forge(&home, &["prune", "--help"]);
    assert!(sub.status.success(), "`forge prune --help` 必须成功退出：{:?}", sub);
    let sub_help = String::from_utf8_lossy(&sub.stdout).to_string();
    assert!(
        sub_help.contains("--dry-run"),
        "🔴 `forge prune --help` 里必须看得见 `--dry-run`（它不是隐藏 flag）：\n{sub_help}"
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// 🔴 `--dry-run` 真的接在"不执行删除"那一条分支上，而且**一个字节都没动**。
///
/// 两件事分开断言，因为它们会因不同的错误实现变红（见文件头那条判别力）：
/// - **清单**对不对 ⇒ 证明它认出了该回收哪些；
/// - **快照**一不一样 ⇒ 证明它没删。把一个写死 `dry_run = false` 的实现塞进来，清单那半
///   仍然是绿的，只有快照那半会红。
///
/// 同时顺手验了用户点名的第一条：**不需要任何 manager 配置**——这个 `HOME` 里没有
/// `install-source.toml`，而且 `FORGE_MANAGER_URL` 被显式指向一个必然连不上的地址
/// （1 号端口是特权端口，普通用户进程不可能占用）。真去联网的话这一步会挂。
#[test]
fn dry_run_在真二进制上不改动文件系统且不需要_manager() {
    let (home, doomed) = user_shaped_home();
    let install_root = home.join(".local/lib/forge");
    let before = snapshot(&home.join(".local"));

    // 基础事实（§㊺：探针要先打原始事实，不能只打结论）——这台"机器"上没有任何一处能给出
    // manager 地址，而且环境变量被显式指向一个**必然连不上**的地址。
    assert!(
        !home.join(".forge/install-source.toml").exists(),
        "前提：这个 HOME 里本来就没有 install-source"
    );
    let out = Command::new(env!("CARGO_BIN_EXE_forge"))
        .args(["prune", "--dry-run"])
        .env("HOME", &home)
        .env("FORGE_MANAGER_URL", "http://127.0.0.1:1/")
        .env_remove("FORGE_INVOCATION_ID")
        .output()
        .expect("启动 forge 二进制失败");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(out.status.success(), "`forge prune --dry-run` 必须成功退出\nstdout:\n{stdout}\nstderr:\n{stderr}");

    // ① 清单：逐条列出，且恰好是预期的那几个。
    //    ⚠️ **不加 `trim_start`**：逐条行的标识就是那两个前导空格（见生产代码里那两个常量
    //    的注释）；汇总行以 `合计：` 开头，因此在第一个字上就能与逐条行分开。第一版这里
    //    加了 `trim_start`，于是汇总行也被当成一条"将被删除的路径"混进来——**本测试当场
    //    抓到**，修的是生产代码的输出形态，不是这个解析。
    let listed: BTreeSet<PathBuf> = stdout
        .lines()
        .filter_map(|line| line.strip_prefix("  将删除 "))
        .map(PathBuf::from)
        .collect();
    assert_eq!(
        listed,
        doomed.iter().cloned().collect::<BTreeSet<_>>(),
        "dry-run 列出的必须恰好是出界的 5 个版本目录\nstdout:\n{stdout}"
    );
    assert!(stdout.contains("合计：将删除 5 个旧版本目录"), "汇总要报个数\nstdout:\n{stdout}");
    assert!(stdout.contains("一个字节都没有删"), "汇总要说清这次没删\nstdout:\n{stdout}");
    assert!(!stdout.contains("已删除"), "🔴 `--dry-run` 的输出里不许出现「已删除」——它会被用户贴进聊天/文档\nstdout:\n{stdout}");

    // ② 快照：`.local` 下一棵树必须逐条不变。
    let after = snapshot(&home.join(".local"));
    assert_eq!(
        before,
        after,
        "🔴 `--dry-run` 一个字节都不许动——`--dry-run` 与真跑的分界线就在这里"
    );
    // 那 2 个反方向哨兵：它们本来就不该被碰，这里再钉一次（快照相等已经蕴含了，但显式
    // 断言的失败信息能直接说出"是谁错了"，比一大坨差集好读）。
    assert!(install_root.join("ios-artifact-pull-test/forge").exists(), "名字白名单必须挡住它");
    assert!(install_root.join("0.22.7/forge").exists(), "当前版本必须原封不动");
    assert!(install_root.join("forge").exists(), "live 那个文件必须原封不动");
    let _ = std::fs::remove_dir_all(&home);
}
