//! 真 CLI 的 task 解析/预览契约：监听器验证零管理请求，磁盘原始状态验证零日志/daemon副作用。
use std::{
    net::{TcpListener, TcpStream},
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};
static NEXT: AtomicUsize = AtomicUsize::new(0);
struct Fixture {
    root: PathBuf,
    project: PathBuf,
    home: PathBuf,
    listener: TcpListener,
}
impl Fixture {
    fn new(extra: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "forge-task-preview-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let project = root.join("project");
        let home = root.join("home");
        std::fs::create_dir_all(project.join(".forge")).unwrap();
        std::fs::create_dir(&home).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let raw = format!(
            r#"
name = "preview"
token = "NEVER_PRINT_PROJECT_TOKEN"
manager_url = "http://{}"
tags = ["legacy"]
[images.build]
source = "registry"
image = "example/build:1"
[run]
image = "build"
artifacts = ["legacy.apk"]
[run.env]
PASSWORD = "NEVER_PRINT_ENV_VALUE"
[tasks.sim]
script = [["first"], ["second"]]
before_script = [["bash", "prepare.sh"]]
tags = ["ios"]
artifacts = ["*.app"]
[tasks.ls]
script = [["not-ls"]]
{extra}
"#,
            listener.local_addr().unwrap()
        );
        std::fs::write(project.join(".forge/config.toml"), raw).unwrap();
        Self {
            root,
            project,
            home,
            listener,
        }
    }
    fn run(&self, args: &[&str]) -> Output {
        let output = Command::new(env!("CARGO_BIN_EXE_forge"))
            .args(args)
            .current_dir(&self.project)
            .env("HOME", &self.home)
            .output()
            .unwrap();
        assert_eq!(
            self.listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "预览不得发管理请求"
        );
        // 正对照：监听器真的可观测连接，不拿坏监听器的空结果冒充零网络。
        use std::io::{Read, Write};
        let mut control = TcpStream::connect(self.listener.local_addr().unwrap()).unwrap();
        control.write_all(b"control").unwrap();
        self.listener.set_nonblocking(false).unwrap();
        let (mut accepted, _) = self.listener.accept().unwrap();
        accepted
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        let mut marker = [0u8; 7];
        accepted.read_exact(&mut marker).unwrap();
        assert_eq!(&marker, b"control");
        self.listener.set_nonblocking(true).unwrap();
        assert_eq!(
            self.listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        drop(control);
        assert_eq!(
            std::fs::read_dir(&self.home).unwrap().count(),
            0,
            "不得生成全局状态或启动daemon"
        );
        assert_eq!(
            std::fs::read_dir(self.project.join(".forge"))
                .unwrap()
                .count(),
            1,
            "不得生成日志/报告/产物"
        );
        output
    }
    /// [`Fixture::run`] 的宽松版：**不做**"零副作用"断言。
    /// 给"这次真的会去提交"的用例用——真实执行会起 daemon、连 manager、写历史，
    /// 那几条断言对它们本来就不成立（它们是给预览/拒绝路径立的规矩）。
    fn run_loose(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_forge"))
            .args(args)
            .current_dir(&self.project)
            .env("HOME", &self.home)
            .output()
            .unwrap()
    }

    /// 把 manager 指向黑洞端口（`127.0.0.1:1`，连接立即被拒）——真实提交打到"绑定了但从不应答"
    /// 的监听器上会一直等响应（测试挂死），黑洞端口立刻失败。
    /// ⚠️ 调用之后只能用 [`Fixture::run_loose`]，且那几条"预览不得发管理请求"的断言不再适用。
    fn point_manager_at_blackhole(&self) {
        let path = self.project.join(".forge/config.toml");
        let raw = std::fs::read_to_string(&path).unwrap();
        let addr = self.listener.local_addr().unwrap().to_string();
        std::fs::write(&path, raw.replace(&addr, "127.0.0.1:1")).unwrap();
    }

    fn preview(&self, args: &[&str]) -> serde_json::Value {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(!text.contains("NEVER_PRINT_PROJECT_TOKEN"));
        assert!(!text.contains("NEVER_PRINT_ENV_VALUE"));
        serde_json::from_str(&text).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn cli_empty_tasks_and_unselected_bad_image_do_not_change_dynamic_defaults() {
    let f = Fixture::new("\n[tasks.bad]\nscript = [['true']]\nimage = 'missing'\n");
    let with_tasks = f.preview(&["run", "--dry-run", "ls"]);
    let out = f.run(&["run", "--task", "bad", "--dry-run"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("image 引用"));
    let corrected = f.preview(&["run", "--task", "bad", "--dry-run", "--image", "build"]);
    assert_eq!(corrected["image"]["origin"], "CLI --image");
    let path = f.project.join(".forge/config.toml");
    let raw = std::fs::read_to_string(&path).unwrap();
    let base = raw.split("[tasks.sim]").next().unwrap();
    std::fs::write(&path, base).unwrap();
    assert_eq!(f.preview(&["run", "--dry-run", "ls"]), with_tasks);
    std::fs::write(&path, format!("{base}\n[tasks]\n")).unwrap();
    assert_eq!(f.preview(&["run", "--dry-run", "ls"]), with_tasks);
}

#[test]
fn cli_duplicate_and_invalid_task_names_are_not_silently_normalized() {
    let duplicate = Fixture::new("\n[tasks.sim]\nscript = [['other']]\n");
    let out = duplicate.run(&["run", "--task", "sim", "--dry-run"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("duplicate"));
    for name in ["has space", "../sim", "-sim"] {
        let invalid = Fixture::new(&format!("\n[tasks.'{name}']\nscript = [['true']]\n"));
        let out = invalid.run(&["run", "--task", "sim", "--dry-run"]);
        assert_eq!(out.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&out.stderr).contains("task 名须为"));
    }
    let distinct = Fixture::new("\n[tasks.SIM]\nscript = [['upper']]\n");
    let upper = distinct.preview(&["run", "--task", "SIM", "--dry-run"]);
    assert_eq!(upper["script"], serde_json::json!([["upper"]]));
    let lower = distinct.preview(&["run", "--task", "sim", "--dry-run"]);
    assert_eq!(lower["script"], serde_json::json!([["first"], ["second"]]));
    let unknown_case = distinct.run(&["run", "--task", "Sim", "--dry-run"]);
    assert_eq!(unknown_case.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&unknown_case.stderr).contains("是否指 SIM、sim"));
}

#[test]
fn task_default_summary_exposes_sources_not_command_or_environment_secrets() {
    let f = Fixture::new("");
    let out = f.run(&[
        "run",
        "--task",
        "sim",
        "--before",
        r#"["NEVER_PRINT_PREPARE_ARG"]"#,
        "NEVER_PRINT_MAIN_ARG",
    ]);
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("○ 调用配置: source=tasks.sim"));
    assert!(stderr.contains("image=none（task 配置，不继承 [run]）"));
    assert!(stderr.contains("before=1 · script=1"));
    for secret in [
        "NEVER_PRINT_PREPARE_ARG",
        "NEVER_PRINT_MAIN_ARG",
        "NEVER_PRINT_PROJECT_TOKEN",
        "NEVER_PRINT_ENV_VALUE",
    ] {
        assert!(!stderr.contains(secret), "摘要泄漏: {secret}");
    }
    assert!(stderr.contains("未创建 job"));
}

#[test]
fn task_preview_is_explicit_and_does_not_change_same_named_external_command() {
    let f = Fixture::new("");
    let dynamic = f.preview(&["run", "--dry-run", "ls"]);
    assert_eq!(dynamic["source"], "dynamic/run");
    assert_eq!(dynamic["script"], serde_json::json!([["ls"]]));
    assert_eq!(dynamic["image"]["key"], "build");
    assert_eq!(dynamic["tags"], serde_json::json!(["legacy"]));
    assert_eq!(dynamic["envKeys"], serde_json::json!(["PASSWORD"]));
    let task = f.preview(&["run", "--task", "sim", "--dry-run"]);
    assert_eq!(task["source"], "tasks.sim");
    assert_eq!(task["inheritsRun"], false);
    assert_eq!(task["image"]["source"], "none");
    assert_eq!(task["tags"], serde_json::json!(["ios"]));
    assert_eq!(task["envKeys"], serde_json::json!([]));
    assert_eq!(task["script"], serde_json::json!([["first"], ["second"]]));
}

#[test]
fn before_replacement_append_clear_and_main_override_preserve_exact_argv() {
    let f = Fixture::new("");
    let json = r#"["bash","a b","","$value;not-shell","quote\"single'","line\nbreak"]"#;
    let replaced = f.preview(&[
        "run",
        "--task",
        "sim",
        "--dry-run",
        "--before",
        json,
        "--before",
        r#"["next"]"#,
    ]);
    assert_eq!(
        replaced["beforeScript"],
        serde_json::json!([
            serde_json::from_str::<serde_json::Value>(json).unwrap(),
            ["next"]
        ])
    );
    let appended = f.preview(&["run", "--task", "sim", "--dry-run", "--append-before", json]);
    assert_eq!(
        appended["beforeScript"][0],
        serde_json::json!(["bash", "prepare.sh"])
    );
    assert_eq!(
        appended["beforeScript"][1],
        serde_json::from_str::<serde_json::Value>(json).unwrap()
    );
    let cleared = f.preview(&["run", "--task", "sim", "--dry-run", "--no-before"]);
    assert_eq!(cleared["beforeScript"], serde_json::json!([]));
    let main = f.preview(&[
        "run",
        "--task",
        "sim",
        "--dry-run",
        "--",
        "xcodebuild",
        "--task",
        "literal",
    ]);
    assert_eq!(
        main["script"],
        serde_json::json!([["xcodebuild", "--task", "literal"]])
    );
    assert_eq!(
        main["beforeScript"],
        serde_json::json!([["bash", "prepare.sh"]])
    );
    let dynamic = f.preview(&["run", "--dry-run", "--before", r#"["prepare"]"#, "true"]);
    assert_eq!(dynamic["beforeScript"], serde_json::json!([["prepare"]]));
}

#[test]
fn cli_before_modes_are_mutually_exclusive_in_both_orders() {
    let f = Fixture::new("");
    let modes = [
        vec!["--before", "[\"true\"]"],
        vec!["--append-before", "[\"true\"]"],
        vec!["--no-before"],
    ];
    for a in 0..3 {
        for b in 0..3 {
            if a == b {
                continue;
            }
            let mut args = vec!["run", "--task", "sim", "--dry-run"];
            args.extend(&modes[a]);
            args.extend(&modes[b]);
            let out = f.run(&args);
            assert_eq!(out.status.code(), Some(2));
            assert!(String::from_utf8_lossy(&out.stderr).contains("cannot be used with"));
        }
    }
}

#[test]
fn invalid_overrides_and_case_mismatch_fail_locally_with_correct_reason() {
    let f = Fixture::new("");
    for (value, reason) in [
        ("bash foo", "JSON argv"),
        ("[]", "程序名不能为空"),
        (r#"["x","\u0000"]"#, "NUL"),
    ] {
        let out = f.run(&["run", "--task", "sim", "--dry-run", "--before", value]);
        assert_eq!(out.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&out.stderr).contains(reason));
    }
    let out = f.run(&["run", "--task", "Sim", "--dry-run"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("是否指 sim"));
    // 阶段1不能接受task后静默调用旧runner路径；未来执行接线时应替换此临时门禁测试。
    let out = f.run(&["run", "--task", "sim"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("未创建 job"));
}

#[test]
fn cli_checks_combined_final_budget_and_runtime_overrides() {
    let before = std::iter::repeat_n("['true']", 30)
        .collect::<Vec<_>>()
        .join(",");
    let extra = format!("\n[tasks.limit]\nscript = [['true']]\nbefore_script = [{before}]\n");
    let f = Fixture::new(&extra);
    f.preview(&[
        "run",
        "--task",
        "limit",
        "--dry-run",
        "--append-before",
        "[\"one\"]",
    ]);
    let out = f.run(&[
        "run",
        "--task",
        "limit",
        "--dry-run",
        "--append-before",
        "[\"one\"]",
        "--append-before",
        "[\"two\"]",
    ]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("合计最多"));
    let large = serde_json::to_string(&vec!["x", &"a".repeat(65530)]).unwrap();
    let out = f.run(&["run", "--task", "sim", "--dry-run", "--before", &large]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("合计最多"));
    let plan = f.preview(&[
        "run",
        "--task",
        "sim",
        "--dry-run",
        "--image",
        "build",
        "--tag",
        "override",
        "--artifact",
        "new.bin",
        "--relay",
    ]);
    assert_eq!(plan["image"]["key"], "build");
    assert_eq!(plan["tags"], serde_json::json!(["override"]));
    assert_eq!(plan["artifacts"], serde_json::json!(["new.bin"]));
    assert_eq!(plan["relay"]["enabled"], true);
}

/// 🔴 **这条是发布前 gate 的专属回归锚点，不要跟别的测试合并。**
///
/// `task_default_summary_exposes_sources_not_command_or_environment_secrets` 之前也
/// 是非 `--dry-run` 调用（能通过 `Fixture::run` 的零网络/零磁盘断言），但它的名字和主张点
/// 是"摘要不泄密"——gate 本身的拒绝行为只是顺带被验证到，不是这条测试宣称要守住的契约。
/// 2026-09-08 打 tag 前实测复核发现：全仓搜索 gate 的精确拒绝文案，**测试文件里只有一次
/// 命中，且是被"顺带"覆盖，不是有意钉住**——`main.rs:129-134` 这个 gate 一旦被人重排到
/// `clientlog::init()`之后、或 `config_only` 分支前面插了新逻辑，没有任何一条测试的名字
/// 会提醒维护者"这会破坏发布前必须成立的契约"。这条测试的存在本身就是那个提醒。
///
/// 断言的是完整契约，不只是退出码（§㊸：退出码单独达标，"gate 在发起网络请求之后才 exit"
/// 这种更笨的实现也能通过）：
/// ① 退出码 2；② 拒绝文案**逐字**匹配源码常量（不只是子串）；③④ 零网络、零磁盘副作用——
/// 这两条由 `Fixture::run` 内建断言（真实监听器 + 正对照，见该函数注释），不必重复写。
///
/// 🔴 **2026-09-09 合并 `feature/unified-hooks-batch1` 时的有意选择（§66 现场）**：
/// 这条测试在两边各自独立存在，git 没有报告文本冲突（改的不是同一行），但两边的字面量
/// 分叉了——main 侧常量在分叉点之后保持"执行**协议**尚未接通"，`feature/unified-hooks-batch1`
/// 分支在 `067af31`（`feat(protocol): 贯穿任务执行计划与不可变调用快照`）里把
/// `crates/forge-client/src/cli/task.rs` 的常量改成了"执行**链路**尚未接通"，改动本身
/// 不在这条测试的分叉范围内，合并后如果对两边各取一半（常量取分支的"链路"、断言取 main
/// 的"协议"），这条**逐字匹配**的发布 gate 锚点会必然常红。**选定沿用分支的"链路"**：
/// 那次改动发生在往这段代码里接入执行计划/不可变调用快照（`CreateBuildRequest`、
/// `executionPlan` 序列化）的同一个提交里——协议层的字段结构本身已经在被搭建，而
/// 真正欠缺、这句话原本想说的其实是"从这里到 runner 真正执行"这条**完整链路**还没接通
/// （`config_only` 分支下依然"未创建 job"）；"链路"比"协议"更准确地描述了当前仍然
/// 欠缺的那部分。断言字面量同步改成"链路"，不是保留 main 的旧措辞。
/// 形态**跑不了**的 task（多步 / 有 before / 有钩子）仍然必须在提交前拒绝，且零协议副作用。
///
/// 🔴 **2026-09-11 阶段 2B 起这条判定的语义变了**：它以前覆盖"所有非 dry-run 的 task"，
/// 现在只覆盖**跑不了的形态**——单步、无 before、无钩子的 task 已经能真跑（见下面两条）。
/// `sim`（2 步 script + 1 步 before）恰好落在"跑不了"这一侧，所以它还在这条用例里。
/// 拒绝**文案**也换了（旧文案"执行链路尚未接通"已作废），逐字断言随之更新——这是本轮唯一
/// 需要独立复核的测试语义变更。
#[test]
fn non_runnable_task_shape_is_rejected_before_any_protocol_side_effect() {
    let f = Fixture::new("");
    let out = f.run(&["run", "--task", "sim"]);
    assert_eq!(out.status.code(), Some(2), "跑不了的 task 必须以 Usage(2) 退出");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("需要执行计划"), "要说清为什么跑不了: {stderr}");
    assert!(stderr.contains("before 1 步 · script 2 步"), "要给出具体形状: {stderr}");
    assert!(stderr.contains("未创建 job"), "{stderr}");
    assert!(
        !stderr.contains("执行链路尚未接通"),
        "旧文案已作废（阶段 2B 起单步 task 能真跑）: {stderr}"
    );
}

/// 拒绝分支的**另一半**：多步但**没有** before。
///
/// 🔴 `runnable_rejection` 的条件是 `!before_script.is_empty() || script.len() != 1`，而
/// `[tasks.sim]`（2 步 + 1 步 before）**两半同时触发** ⇒ 只把 `script.len() != 1` 这一半删掉，
/// 全部用例照样绿（reviewer 实测：21 passed / 0 failed）。这条用"多步、无 before"的形态把那一半
/// 单独钉住。零协议副作用由 `Fixture::run` 自身的断言保证（不起 daemon、不连 manager、不落文件）。
#[test]
fn multi_step_task_without_before_is_also_rejected() {
    let f = Fixture::new("\n[tasks.multi]\nscript = [[\"a\"], [\"b\"]]\n");
    let out = f.run(&["run", "--task", "multi"]);
    assert_eq!(out.status.code(), Some(2), "多步但无 before 也必须拒");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("before 0 步 · script 2 步"), "要给出具体形状: {stderr}");
    assert!(stderr.contains("未创建 job"), "{stderr}");
}

/// 48 号 Phase 1 起放行任务级 `client.before` / `client.after` 钩子闭环，仍拒绝 `runner` 侧钩子。
#[test]
fn task_with_hooks_is_rejected_with_a_slot_specific_reason() {
    let client_hook = Fixture::new("\n[[tasks.ls.hooks]]\non = \"client\"\nphase = \"after\"\nscript = [[\"echo\", \"x\"]]\n");
    client_hook.point_manager_at_blackhole();
    let out = client_hook.run_loose(&["run", "--task", "ls"]);
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_ne!(out.status.code(), Some(2), "48 号 Phase 1 起 client.after 钩子已放行，不应再被 runnable_rejection 拒绝: {stderr}");
    assert!(stderr.contains("/v1/builds"), "client.after 任务应走到提交层: {stderr}");

    let runner_hook = Fixture::new("\n[[tasks.ls.hooks]]\non = \"runner\"\nphase = \"before\"\nscript = [[\"echo\", \"x\"]]\n");
    let out = runner_hook.run(&["run", "--task", "ls"]);
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("声明了 1 个钩子"), "{stderr}");
    assert!(stderr.contains("阶段 6"), "runner 钩子要说清等哪一段: {stderr}");
}

#[test]
fn ndjson_is_rejected_only_for_preview_and_streams_real_task_events() {
    let f = Fixture::new("");
    let preview = f.run(&["run", "--task", "ls", "--output", "ndjson", "--dry-run"]);
    assert_eq!(preview.status.code(), Some(2));
    assert!(preview.stdout.is_empty());
    assert!(String::from_utf8_lossy(&preview.stderr).contains("--dry-run 不产生构建事件流"));

    let multi = f.run(&["run", "--task", "sim", "--output", "ndjson"]);
    assert_eq!(multi.status.code(), Some(2));
    assert!(multi.stdout.is_empty());
    assert!(String::from_utf8_lossy(&multi.stderr).contains("before 1 步 · script 2 步"));

    f.point_manager_at_blackhole();
    for format in ["ndjson", "json"] {
        let out = f.run_loose(&["run", "--task", "ls", "--output", format]);
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(3), "{format}: {stderr}");
        let events: Vec<serde_json::Value> = String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(events[0]["event"], "session_started");
        assert_eq!(events[0]["command"], serde_json::json!(["not-ls"]));
        let error = events.last().unwrap();
        assert_eq!(error["event"], "error");
        assert_eq!(error["stage"], "infra");
        assert!(error["message"].as_str().unwrap().contains("/v1/builds"));
    }
}

/// 🔴 阶段 2B 第 1 段的正面证据：**单步、无 before、无钩子**的 task 走真实执行链路，
/// 而且用的是 `cli::task` 解析出的那份计划（远端命令就是 task 的那一步）。
///
/// 判据落在三件可核查的事上，而不是"没有报错"：
/// ① `forgeArgv` 记的是 `run --task ls`（界面重跑要重放的就是它）；
/// ② `command` 是 `not-ls`（单步 task 走的是**旧的 command 线路**，不是 executionPlan）；
/// ③ 本机历史里真的落下了这次运行的 pending 目录（落盘在 run 的早期，证明真跑到了那儿）。
#[test]
fn single_step_task_without_hooks_now_reaches_the_real_run_path() {
    let f = Fixture::new("");
    f.point_manager_at_blackhole();
    let out = f.run_loose(&["run", "--task", "ls"]);
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(!stderr.contains("执行链路尚未接通"), "这条路径必须真跑: {stderr}");
    assert!(!stderr.contains("未创建 job"), "{stderr}");
    assert_ne!(out.status.code(), Some(2), "不该再以用法错误退出: {stderr}");
    // "没被拒绝"还不等于"真的去提交了"——把提交层被调用过也钉住（同 `pending_meta_argv.rs`
    // 里那条 `all.contains("/v1/builds")` 的形态）。
    assert!(
        stderr.contains("/v1/builds") || String::from_utf8_lossy(&out.stdout).contains("/v1/builds"),
        "这条路径必须真的走到提交层: stdout={:?} stderr={stderr}",
        String::from_utf8_lossy(&out.stdout)
    );

    let pending = f.home.join(".forge").join("history").join("pending");
    let dirs: Vec<_> = std::fs::read_dir(&pending)
        .unwrap_or_else(|err| panic!("应当落下 pending 目录（{err}）: {stderr}"))
        .filter_map(|e| e.ok())
        .collect();
    assert_eq!(dirs.len(), 1, "这次运行应该留下恰好一条 pending 记录");
    let meta: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dirs[0].path().join("meta.json")).unwrap()).unwrap();
    assert_eq!(meta["forgeArgv"], serde_json::json!(["run", "--task", "ls"]), "重跑要能重放 task 那条命令行");
    assert_eq!(meta["command"], serde_json::json!(["not-ls"]), "单步 task 的远端命令就是它的那一步");
}

// ============================================================================
// dry-run 的钩子相关字段（28 号 §二："输出四槽、cwd、预算与执行位置"）——
// team-lead 2026-09-08 追加要求：workspaceTag 必须打进去（今天的真实生产事故：换发起
// 目录会得到全新 workspaceTag，对应 runner 上是空 workspace，同步必然全量，但这件事在
// 命令输出里完全看不出来，只能从"等了 20 分钟"这个体感去猜）。
// ============================================================================

#[test]
fn dry_run_显示四槽_没配置的槽也显式标出而不是省略() {
    let f = Fixture::new("\n[tasks.signer]\nscript = [['true']]\n[[tasks.signer.hooks]]\non = \"client\"\nphase = \"after\"\nscript = [[\"bash\", \"export.sh\"]]\ntimeout_secs = 900\n");
    let plan = f.preview(&["run", "--task", "signer", "--dry-run"]);
    let hooks = plan["hooks"].as_array().expect("hooks 应该是数组");
    assert_eq!(hooks.len(), 4, "四槽必须全部出现，不是只列配置了的那几个");

    let configured: Vec<_> = hooks.iter().filter(|h| h["configured"] == true).collect();
    assert_eq!(configured.len(), 1, "这个 task 只配了一个槽");
    assert_eq!(configured[0]["on"], "client");
    assert_eq!(configured[0]["phase"], "after");
    assert_eq!(configured[0]["steps"], 1);
    assert_eq!(configured[0]["timeoutSecs"], 900);
    assert_eq!(configured[0]["executionPosition"], "本机（发起构建的这台机器）");

    let unconfigured: Vec<_> = hooks.iter().filter(|h| h["configured"] == false).collect();
    assert_eq!(unconfigured.len(), 3, "没配置的三个槽也要显式出现，不是被省略");
    for slot in &unconfigured {
        assert_eq!(slot["steps"], 0);
        assert_eq!(slot["timeoutSecs"], serde_json::Value::Null);
    }
    // runner 侧槽位的执行位置说明必须跟 client 侧不同——不能对四槽打印同一句话。
    let runner_slot = hooks.iter().find(|h| h["on"] == "runner").unwrap();
    assert_eq!(runner_slot["executionPosition"], "远端构建机");
}

#[test]
fn dry_run_没有配置client_after时该槽依然出现且configured为false() {
    // 用已有的 ls task（`script = [["not-ls"]]`，没有 before_script、没有 hooks 声明）——
    // ⚠️ 不能用 sim（它有 before_script，会被归一化成 runner.before 的 HookSpec，那个槽
    // 反而应该显示 configured=true——这条测试第一版就是拿 sim 写的，实际跑出来才发现
    // 这个前提是错的：before_script 归一化本身工作正常，是测试的前提想错了，不是实现的
    // bug，见 §91"结论越符合预期越该复查"）。反证：如果实现漏了"没配置也要显式列出"
    // 这条要求，四槽数组这里会是空的，而不是 4 个 configured=false 的条目。
    let f = Fixture::new("");
    let plan = f.preview(&["run", "--task", "ls", "--dry-run"]);
    let hooks = plan["hooks"].as_array().unwrap();
    assert_eq!(hooks.len(), 4);
    assert!(hooks.iter().all(|h| h["configured"] == false), "hooks={hooks:?}");
}

#[test]
fn dry_run_before_script归一化后runner_before槽显示为已配置() {
    // sim task 有 before_script 但没有显式 [[tasks.sim.hooks]]——归一化（28 号 §二）
    // 应该让 dry-run 的 runner.before 槽显示 configured=true、steps=1，不是"因为原始
    // TOML 里没写 hooks 段就当没配置"。这条正是上面那条测试第一版的错误假设，反过来
    // 补一条测试钉住"归一化确实在 dry-run 预览里生效"。
    let f = Fixture::new("");
    let plan = f.preview(&["run", "--task", "sim", "--dry-run"]);
    let hooks = plan["hooks"].as_array().unwrap();
    let runner_before = hooks.iter().find(|h| h["on"] == "runner" && h["phase"] == "before").unwrap();
    assert_eq!(runner_before["configured"], true);
    assert_eq!(runner_before["steps"], 1);
    // 其余三槽（含 client.after）仍然未配置。
    let others: Vec<_> = hooks.iter().filter(|h| !(h["on"] == "runner" && h["phase"] == "before")).collect();
    assert!(others.iter().all(|h| h["configured"] == false), "others={others:?}");
}

#[test]
fn dry_run_预算数字与配置的钩子步骤数一致_runner与client两侧分开报() {
    let f = Fixture::new(
        "\n[tasks.signer]\nscript = [['true']]\nbefore_script = [['prepare']]\n\
         [[tasks.signer.hooks]]\non = \"runner\"\nphase = \"after\"\nscript = [[\"sign\"]]\ntimeout_secs = 60\n\
         [[tasks.signer.hooks]]\non = \"client\"\nphase = \"after\"\nscript = [[\"export\", \"ipa\"]]\ntimeout_secs = 900\n",
    );
    let plan = f.preview(&["run", "--task", "signer", "--dry-run"]);
    // runner 侧：before_script(1) + script(1) + runner hook(1) = 3 步。
    assert_eq!(plan["budget"]["runner"]["steps"]["used"], 3);
    assert_eq!(plan["budget"]["runner"]["steps"]["limit"], 32);
    // client 侧：只有一个 hook 一步，且预算池跟 runner 侧的用量互不影响
    // （反证：如果两个池子被錯误合并，这里可能被 runner 侧的用量污染）。
    assert_eq!(plan["budget"]["client"]["steps"]["used"], 1);
    assert_eq!(plan["budget"]["client"]["steps"]["limit"], 32);
    assert!(plan["budget"]["runner"]["bytes"]["used"].as_u64().unwrap() > 0);
    assert!(plan["budget"]["client"]["bytes"]["used"].as_u64().unwrap() > 0);
}

#[test]
fn dry_run_输出cwd与workspacetag_且workspacetag与本地算法一致() {
    let f = Fixture::new("");
    let plan = f.preview(&["run", "--task", "sim", "--dry-run"]);
    let cwd = plan["cwd"].as_str().expect("cwd 应该是字符串");
    // cwd 必须是这次调用真实的工程根（Fixture::run 里 current_dir 设的就是 f.project）。
    assert_eq!(std::path::PathBuf::from(cwd), f.project.canonicalize().unwrap());

    let tag = plan["workspaceTag"].as_str().expect("workspaceTag 应该是字符串");
    assert!(tag.starts_with("wst_"), "workspaceTag 格式应该是 wst_<hash>: {tag}");
    assert!(plan["workspaceTagNote"].as_str().unwrap().contains("全量"), "必须明确提示换目录等于全量同步这件事");

    // 反证 §67：同一个工程目录反复 dry-run，tag 必须保持不变（不是每次算出一个新的）。
    let plan2 = f.preview(&["run", "--task", "sim", "--dry-run"]);
    assert_eq!(plan["workspaceTag"], plan2["workspaceTag"], "同一个发起目录必须得到同一个 workspaceTag");
}

// ── `--hook`/`--append-hook`/`--no-hook`（28 号 §二 通用 CLI 覆盖）在真实 `forge` 二进制
// 上的 dry-run 表现——`crates/forge-client/src/cli/pull.rs` 那边的单测已经证明这三个 flag
// 真的影响 `pull --task` 的实际执行，这里补的是"dry-run 预览也如实反映同一份被覆盖后的
// 配置"，两条路径分开证明，不是因为其中一条测过了就假定另一条也对。

#[test]
fn dry_run_hook覆盖真的替换了预览里的槽内容() {
    let f = Fixture::new("\n[tasks.signer]\nscript = [['true']]\n[[tasks.signer.hooks]]\non = \"client\"\nphase = \"after\"\nscript = [[\"bash\", \"export.sh\"]]\ntimeout_secs = 900\n");
    let plan = f.preview(&[
        "run",
        "--task",
        "signer",
        "--dry-run",
        "--hook",
        r#"{"on":"client","phase":"after","script":[["bash","export2.sh"]],"timeout_secs":100}"#,
    ]);
    let hooks = plan["hooks"].as_array().unwrap();
    let client_after = hooks.iter().find(|h| h["on"] == "client" && h["phase"] == "after").unwrap();
    assert_eq!(client_after["configured"], true);
    assert_eq!(client_after["timeoutSecs"], 100, "--hook 应该真的替换了原配置的 timeout（900 → 100）");
    // 具体 argv 不在这份四槽概览里展示（那是 hooks_preview 只报槽级摘要），但预算数字要
    // 能证明脚本内容确实换了——原脚本 "bash export.sh" 与新脚本 "bash export2.sh" 字节数
    // 不同（21 vs 22，各含终止 NUL），预算用量应该反映新脚本，不是旧脚本。
    assert_eq!(plan["budget"]["client"]["bytes"]["used"], "bash".len() as u64 + 1 + "export2.sh".len() as u64 + 1);
}

#[test]
fn dry_run_append_hook追加步骤体现在预览里_且不改变timeout() {
    let f = Fixture::new("\n[tasks.signer]\nscript = [['true']]\n[[tasks.signer.hooks]]\non = \"client\"\nphase = \"after\"\nscript = [[\"bash\", \"export.sh\"]]\ntimeout_secs = 900\n");
    let plan = f.preview(&[
        "run",
        "--task",
        "signer",
        "--dry-run",
        "--append-hook",
        r#"{"on":"client","phase":"after","script":[["bash","notarize.sh"]]}"#,
    ]);
    let hooks = plan["hooks"].as_array().unwrap();
    let client_after = hooks.iter().find(|h| h["on"] == "client" && h["phase"] == "after").unwrap();
    assert_eq!(client_after["steps"], 2, "追加之后应该是两步：原有 export.sh + 追加的 notarize.sh");
    assert_eq!(client_after["timeoutSecs"], 900, "追加不允许隐式修改已有槽的 timeout");
}

#[test]
fn dry_run_no_hook清空槽体现在预览里() {
    let f = Fixture::new("\n[tasks.signer]\nscript = [['true']]\n[[tasks.signer.hooks]]\non = \"client\"\nphase = \"after\"\nscript = [[\"bash\", \"export.sh\"]]\ntimeout_secs = 900\n");
    let plan = f.preview(&["run", "--task", "signer", "--dry-run", "--no-hook", "client.after"]);
    let hooks = plan["hooks"].as_array().unwrap();
    let client_after = hooks.iter().find(|h| h["on"] == "client" && h["phase"] == "after").unwrap();
    assert_eq!(client_after["configured"], false, "--no-hook client.after 应该让这个槽在预览里显式变回未配置");
    assert_eq!(client_after["steps"], 0);
}

#[test]
fn cli_hook_override_json解析失败时本地报错_退出码2() {
    let f = Fixture::new("\n[tasks.signer]\nscript = [['true']]\n");
    let out = f.run(&["run", "--task", "signer", "--dry-run", "--hook", "not json"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("JSON"), "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn cli_hook_override_同槽多操作互斥时本地报错_退出码2() {
    let f = Fixture::new("\n[tasks.signer]\nscript = [['true']]\n");
    let out = f.run(&[
        "run",
        "--task",
        "signer",
        "--dry-run",
        "--hook",
        r#"{"on":"client","phase":"after","script":[["a"]]}"#,
        "--no-hook",
        "client.after",
    ]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("互斥"), "{}", String::from_utf8_lossy(&out.stderr));
}

// ── 48 号 Phase 1 真实 CLI 黑盒测试（P1-1 / P1-2）─────────────────────────────

#[test]
fn p1_1_cli_min_forge_version_gate_fails_with_usage_and_upgrade_hint_before_unknown_field() {
    let f = Fixture::new("");
    let path = f.project.join(".forge").join("config.toml");
    let addr = f.listener.local_addr().unwrap();
    let raw = format!(
        r#"
min_forge_version = "99.0.0"
name = "demo"
manager_url = "http://{addr}"
token = "fgp_test"
[tasks.future]
script = [["true"]]
some_future_field = "abc"
"#
    );
    std::fs::write(&path, raw).unwrap();

    // 1. task 入口严格零副作用（零网络 + 零日志/状态落盘）
    for argv in [
        &["run", "--task", "future", "--dry-run"][..],
        &["run", "--task", "future"][..],
    ] {
        let out = f.run(argv);
        assert_eq!(out.status.code(), Some(2), "版本门禁不足必须退出 Usage(2)");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("forge update") && stderr.contains("99.0.0"),
            "必须提示运行 forge update: {stderr}"
        );
        assert!(
            !stderr.contains("unknown field"),
            "版本门禁必须优先于 unknown field 触发: {stderr}"
        );
    }

    // 2. 其余需要工程配置的子命令同样退出 Usage(2)、零网络且不套用缺失 config 误导文案
    for argv in [
        &["jobs"][..],
        &["inspect", "job_1"][..],
        &["cancel", "job_1"][..],
        &["logs", "job_1"][..],
        &["attach", "job_1"][..],
        &["pull", "job_1"][..],
        &["runners"][..],
    ] {
        let out = f.run_loose(argv);
        assert_eq!(
            out.status.code(),
            Some(2),
            "版本门禁不足在子命令 {:?} 下也必须退出 Usage(2)，实际 stderr: {}",
            argv,
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            f.listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "子命令 {:?} 命中版本门禁不得发出任何网络请求",
            argv
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("forge update") && stderr.contains("99.0.0"),
            "必须提示运行 forge update ({:?}): {stderr}",
            argv
        );
        assert!(
            !stderr.contains("unknown field") && !stderr.contains("当前目录及上级都没有"),
            "版本门禁必须优先于 unknown field 且不得套用缺失 config 误导文案 ({:?}): {stderr}",
            argv
        );
    }
}

#[test]
fn p1_2_cli_dry_run_supports_auto_all_variants_and_single_variant_lock() {
    let f = Fixture::new(
        r#"
[images.r5]
source = "registry"
image = "example/r5:1"

[images.r4]
source = "registry"
image = "example/r4:1"

[tasks.multi-base]
default_variants = ["linux", "macos"]

[tasks.multi-base.variants.linux]
image = "r5"
tags = ["linux", "pool-a"]
script = [["bash", "build-linux.sh"]]
artifacts = ["out/linux.tar.gz"]

[tasks.multi-base.variants.r4]
extends = "linux"
image = "r4"

[tasks.multi-base.variants.macos]
tags = ["macos-pool"]
script = [["bash", "build-macos.sh"]]
artifacts = ["out/macos.zip"]

[tasks.multi-child]
extends = "multi-base"

[[tasks.multi-child.hooks]]
on = "client"
phase = "after"
script = [["bash", "post.sh"]]
timeout_secs = 300
"#,
    );

    // 1. 不传 --variant 时输出全部变体（含不在 default_variants 里的 r4）
    let auto_plan = f.preview(&["run", "--task", "multi-child", "--dry-run"]);
    assert_eq!(auto_plan["mode"], "auto");
    assert_eq!(auto_plan["defaultVariants"], serde_json::json!(["linux", "macos"]));
    assert_eq!(auto_plan["variants"]["r4"]["image"]["key"], "r4");
    assert_eq!(auto_plan["variants"]["r4"]["tags"], serde_json::json!(["linux", "pool-a"]));
    assert_eq!(auto_plan["variants"]["macos"]["script"], serde_json::json!([["bash", "build-macos.sh"]]));

    // 2. 传 --variant r4 时输出单变体展开预览
    let single = f.preview(&["run", "--task", "multi-child", "--variant", "r4", "--dry-run"]);
    assert_eq!(single["variant"], "r4");
    assert_eq!(single["explicitVariant"], true);
    assert_eq!(single["image"]["key"], "r4");
    assert_eq!(single["tags"], serde_json::json!(["linux", "pool-a"]));
    assert_eq!(single["script"], serde_json::json!([["bash", "build-linux.sh"]]));

    // 3. 对未定义 variants 的 task 传 --variant 报 Usage(2)
    let bad = f.run(&["run", "--task", "ls", "--variant", "linux", "--dry-run"]);
    assert_eq!(bad.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad.stderr).contains("未定义 variants"));
}
