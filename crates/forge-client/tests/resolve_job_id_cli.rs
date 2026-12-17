//! `forge pull` / `forge cancel` / `forge attach` 省略 job id 时的三档解析——**用真实子进程**。
//!
//! 【为什么必须是子进程，不能只写单测】两个原因，都不是风格问题：
//!
//! 1. **第二档（读到本目录 `last_job_id`）的正例在单测里造不出来。** state 文件落在
//!    `forge_home()` 下，而它读进程级 `$HOME`；在共享的 `cargo test` 进程里改 `$HOME` 会
//!    影响并行跑的其它用例（edition 2024 里 `set_var` 本身也已经是 `unsafe`）。子进程可以用
//!    `Command::env("HOME", ...)` 干净隔离。
//! 2. **第三档的文案走 `eprintln!`**，写的是进程真实 stderr。单测拿不到"只属于我这条用例"
//!    的那一段 stderr（跟同进程并行的其它用例混在一起）。这跟 `gitignore_warn.rs`
//!    的理由是同一条，手法也照它抄，不是这里新发明的。
//!
//! 【这些测试真正钉住的是什么】2026-09-03 用户裁决删掉 `forge cancel` 那条「问 manager 要
//! 本项目最近一条活跃 job」的路径（project token 全项目共享 ⇒ 会取消同事正在跑的构建）。
//! 替代形态的价值全在**文案能不能让用户自己走下一步**——所以这里断言的是**具体字符串**，
//! 而不只是退出码。判据：**用户读完知道下一步该敲什么。** 只说"没找到"过不了这条。

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

/// macOS `$TMPDIR` 路径长，沿用仓库既有测试的 `/tmp` 短前缀习惯。
fn short_temp_dir(name: &str) -> PathBuf {
    static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
    let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
    let dir = PathBuf::from("/tmp").join(format!("forge-rji-{name}-{}-{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("创建测试用临时目录失败");
    // 🔴 **必须 canonicalize，否则第二档的用例会静默走到第三档。**
    // macOS 上 `/tmp` 是 `/private/tmp` 的 symlink：子进程 `current_dir()` 返回**解析后**的
    // `/private/tmp/...`，而 `workdir_hash` 有意**不** canonicalize（它的注释写明了：目录
    // 可能还不存在，且不想展开 symlink）⇒ 测试按 `/tmp/...` 算出的文件名跟子进程要找的那个
    // 不是同一个。第一次写这条测试时就踩了，现象是"state 明明写了，命令却说没有记录"。
    //
    // ⚠️ 这不只是测试的坑：**同一个目录用不同的写法进去（symlink / 相对路径），
    // `workspace_tag` 和 `last_job_id` 就是两套。** 已上报，不在本次改动范围内。
    std::fs::canonicalize(&dir).expect("canonicalize 测试目录失败")
}

/// 一个最小工程 + 一个隔离的 `$HOME`。返回 `(工程目录, 假 HOME)`。
///
/// `manager_url` 指向一个**必然连不上**的本地端口：这些用例只验"job id 是怎么定下来的"，
/// 定下来之后那次真实请求失败与否不影响断言。**故意不起 mock server**——起一个反而会让
/// 人以为断言依赖它。
fn minimal_project(name: &str) -> (PathBuf, PathBuf) {
    let root = short_temp_dir(name);
    let home = short_temp_dir(&format!("{name}-home"));
    std::fs::create_dir_all(root.join(".forge")).expect("创建 .forge 失败");
    std::fs::write(
        root.join(".forge/config.toml"),
        "name = \"resolve-job-id-test\"\ntoken = \"fgp_test_not_a_real_token\"\nmanager_url = \"http://127.0.0.1:1\"\n",
    )
    .expect("写 .forge/config.toml 失败");
    (root, home)
}

/// 把 `last_job_id` 预先写进这个隔离 `$HOME` 下、对应 `root` 的 state 文件。
///
/// 文件名用的是**库自己的** `state::workdir_hash`（不是测试抄一份 sha256）——抄一份就会
/// 跟实现分叉，然后这些测试会去验证一个不存在的路径，**并且照样"通过"**（因为第三档也是
/// 一个合法结果）。
fn seed_last_job_id(home: &Path, root: &Path, job_id: &str) {
    let dir = home.join(".forge/state");
    std::fs::create_dir_all(&dir).expect("创建 state 目录失败");
    let file = dir.join(format!("{}.toml", forge_client::state::workdir_hash(root)));
    std::fs::write(
        &file,
        format!("workspace_tag = \"wst_test\"\nproject = \"resolve-job-id-test\"\nlast_job_id = \"{job_id}\"\n"),
    )
    .expect("写 state 文件失败");
    // 自证：文件真的在我以为的位置（探针合法性优先于被测对象——§㊺）。
    assert!(file.exists(), "预置的 state 文件不存在: {}", file.display());
}

fn run_forge(root: &Path, home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_forge"))
        .args(args)
        .current_dir(root)
        .env("HOME", home)
        .output()
        .expect("运行 forge 失败")
}

// ── 第三档：本目录没有构建记录 ⇒ 报错，且文案要能照抄 ────────────────────────────

/// 🔴 三条命令的第三档文案必须都给出**可照抄的命令**。
///
/// 反证：把任意一条改成只说"没有找到构建"，本条当场变红。已实测。
#[test]
fn every_command_tells_the_user_exactly_what_to_type_when_this_workdir_has_no_record() {
    for (cmd, expected_hint) in [
        ("cancel", "forge cancel <job_id>"),
        ("pull", "forge pull <job_id>"),
        ("attach", "forge attach <job_id>"),
    ] {
        let (root, home) = minimal_project(&format!("norecord-{cmd}"));
        let out = run_forge(&root, &home, &[cmd]);
        let stderr = String::from_utf8_lossy(&out.stderr);

        assert!(
            stderr.contains(expected_hint),
            "`forge {cmd}` 在本目录没有构建记录时必须给出可照抄的命令 `{expected_hint}`，实际 stderr:\n{stderr}"
        );
        assert!(
            stderr.contains("forge jobs"),
            "`forge {cmd}` 还必须告诉用户去哪儿找 job id，实际 stderr:\n{stderr}"
        );
        // 🔴 反向断言：**不能**让用户以为"构建已经结束了"。被删掉的旧 cancel 实现在这种
        // 情况下打印的是「（本工程没有正在进行的构建）」并以 **0** 退出——那句话会让人
        // 放心地走开，而他的构建可能还在烧 runner。
        assert!(
            !stderr.contains("没有正在进行的构建"),
            "不能用「没有正在进行的构建」这种说法——它断言了一个本命令根本没有去查证的事实，实际 stderr:\n{stderr}"
        );
        assert_ne!(
            out.status.code(),
            Some(0),
            "本目录没有构建记录是用法错误，不能以成功退出（旧 cancel 实现正是 0 退出的），stderr:\n{stderr}"
        );
        // 🔴 **必须是 Usage(2)，不是"非 0 就行"**。2026-09-04 之前 `attach` 这条走的是
        // `anyhow::bail!` ⇒ 被上层当成基础设施失败退成 `Infra(3)`——上面那句 `assert_ne!(0)`
        // 对它照样通过，也就是说**这条测试当时对 attach 什么都没测**（§㊸ 的现场：只验了
        // 该做的那一半）。三个命令的同一个条件必须是同一个退出码，否则接入方要按命令各记
        // 一套规则。
        assert_eq!(
            out.status.code(),
            Some(2),
            "`forge {cmd}` 在本目录没有构建记录时必须退 Usage(2)；3 意味着被误报成基础设施失败，stderr:\n{stderr}"
        );

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&home);
    }
}

/// 🔴 **机器面（NDJSON）与人类面必须给同一语义**（§㉞：同一条事实在各路径上"能不能重试"
/// 必须一致）。`forge attach --output ndjson` 在同样条件下必须发一个
/// `retryable: false` + `exit_code: 2` 的 `error` 事件。
///
/// 【为什么单独一条而不是并进上面那个循环】只有 attach 是流式协议、才有 `retryable` 这个
/// 字段可说谎；`cancel`/`pull` 的机器面是单文档 JSON，成功才有文档、失败靠退出码表达。
/// 【反证】修复前这里发的是 `code:"INFRA"` + `retryable:true`——三条断言任何一条都能抓住它，
/// 而**只看退出码的测试抓不住**（旧实现退 3，只被上面那条 `assert_eq!(2)` 抓住）。
#[test]
fn attach_machine_path_reports_missing_record_as_non_retryable_usage_error() {
    let (root, home) = minimal_project("attach-ndjson-norecord");
    let out = run_forge(&root, &home, &["attach", "--output", "ndjson"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);

    // 原始事实先打印在断言消息里：万一探针本身没跑到发事件那一步，看得见。
    assert!(
        stdout.contains("\"error\""),
        "机器面必须给出一个结构化 error 事件（否则插件只看见流在半路断了），stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("\"retryable\":false"),
        "用法错误绝不能标成可重试——插件会对着一个不会变的事实反复重连，stdout:\n{stdout}"
    );
    assert!(
        // ⚠️ 字段名是 camelCase 的 `exitCode`（协议信封形状）。这条断言最初写成 `exit_code`，
        // 是拿真实二进制跑出的 stdout 对照才发现的——写错字段名的断言会永远失败，而没人对照
        // 真实输出时它只是"测试自己坏了"，不像被测对象坏。（§㉺：先确认探针合法。）
        stdout.contains("\"exitCode\":2"),
        "事件里写的退出码要与进程真实退出码一致，stdout:\n{stdout}"
    );
    assert!(
        !stdout.contains("INFRA"),
        "不能再报成基础设施失败，stdout:\n{stdout}"
    );
    assert_eq!(
        out.status.code(),
        Some(2),
        "真实退出码也必须是 Usage(2)，与事件里写的一致，stderr:\n{stderr}"
    );

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&home);
}

// ── 第二档：本目录有 last_job_id ⇒ 用它，并且说清 id 是哪来的 ──────────────────

/// 三条命令都必须**用本目录记下的那个 job**，并且**把 id 打出来让用户能核对**——
/// 省略参数时用户没有亲手输入 id，看不到就无从发现"它挑错了"。
#[test]
fn every_command_uses_this_workdirs_last_job_id_and_says_where_it_came_from() {
    for cmd in ["cancel", "pull", "attach"] {
        let (root, home) = minimal_project(&format!("seeded-{cmd}"));
        seed_last_job_id(&home, &root, "job_seeded1");

        let out = run_forge(&root, &home, &[cmd]);
        let stderr = String::from_utf8_lossy(&out.stderr);

        assert!(
            stderr.contains("job_seeded1"),
            "`forge {cmd}` 省略 job id 时必须用本目录的 last_job_id 并把它打出来，实际 stderr:\n{stderr}"
        );
        assert!(
            stderr.contains("未指定 job id"),
            "`forge {cmd}` 必须说明这个 id 是自己推断出来的，实际 stderr:\n{stderr}"
        );

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&home);
    }
}

/// `forge attach --last` 现在是**冗余参数**：传与不传必须完全等价。
///
/// 【为什么值得单独一条】改动前不传 `--last` 会直接报「需要 <job_id> 或 --last」、
/// 根本不去读 state。保留这个参数是为了不打断正在传它的 AS 插件——**"保留了但行为变了"
/// 和"保留了且等价"在调用方看来完全同形**，只有这条测试能区分。
#[test]
fn attach_last_flag_is_now_redundant_and_behaves_identically() {
    let (root, home) = minimal_project("attach-last-equiv");
    seed_last_job_id(&home, &root, "job_seeded2");

    let without = run_forge(&root, &home, &["attach"]);
    let with = run_forge(&root, &home, &["attach", "--last"]);

    let a = String::from_utf8_lossy(&without.stderr);
    let b = String::from_utf8_lossy(&with.stderr);
    assert!(a.contains("job_seeded2"), "不带 --last 应该读到 state，实际:\n{a}");
    assert!(b.contains("job_seeded2"), "带 --last 应该读到同一个，实际:\n{b}");
    assert_eq!(
        without.status.code(),
        with.status.code(),
        "传 --last 与不传必须等价（退出码也一样）\n不带:\n{a}\n带:\n{b}"
    );

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&home);
}
