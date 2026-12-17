//! `forge run` 显式子命令的语法契约（docs/design/24 之外的 CLI 语法改动，验收清单逐条对应）。
//!
//! 【这批改动的地基，一句话】"提交远端构建"这个动作只能由显式的 `run` 触发。
//! 旧写法 `#[command(external_subcommand)] Run(Vec<String>)` 让**任何**没被 clap 认出来的词
//! 都掉进"远端命令"里，于是 `forge whoami` / 老客户端上的 `forge update` 会真的建出一个 job，
//! 在 runner 里以"命令不存在"失败——看起来像一次坏构建，而不是用户敲错了命令。
//!
//! 【为什么这批测试必须成对】验收 1（未识别词被拒）单独过不代表洞堵上了：
//! 一个"顶层还留 catch-all、只是对某些词特殊报错"的实现同样能过它。
//! 所以每个正例旁边都放一条"这条路必须真的能提交"的反例，两边同时绿才说明
//! **入口只有 run 一个**。
//!
//! 【怎么证明"零网络请求"】两种手法，各自独立：
//! - 黑洞端口（`127.0.0.1:1`）：任何一次真实请求都会以 `Connection refused` 现身，
//!   输出里没有那句话 = 一次都没发出去。
//! - 本地捕获监听器：真的把 POST 体收下来，逐字比对 `command` 数组（用于"参数原样透传"那几条）。
//!
//! CI-safe：全程只连 127.0.0.1。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

static SEQ: AtomicUsize = AtomicUsize::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let i = SEQ.fetch_add(1, Ordering::SeqCst);
    let d = PathBuf::from("/tmp").join(format!("forge-runsyn-{tag}-{}-{i}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("创建临时目录失败");
    // macOS 的 /tmp 是 symlink；不 canonicalize 会让 `$HOME` 边界判断走偏（本仓库踩过）。
    std::fs::canonicalize(&d).expect("canonicalize 失败")
}

/// 写一份**完整**的工程配置（含 `[images.*]` 与 `[run].image`）。
/// ⚠️ 少了这两项，构建会在本地 `resolve_run_image` 就退出，一次请求都不发——
/// "到了请求层"的反例会以错误的理由失败、而"零请求"的正例会以错误的理由通过（§66 那个形状）。
fn project_dir(tag: &str, manager_url: &str) -> PathBuf {
    let home = temp_dir(&format!("{tag}-home"));
    let project = temp_dir(&format!("{tag}-proj"));
    std::fs::create_dir_all(project.join(".forge")).expect("建 .forge 失败");
    std::fs::write(
        project.join(".forge/config.toml"),
        format!(
            "name = \"run-syntax-test\"\ntoken = \"fgp_test_not_a_real_token\"\nmanager_url = \"{manager_url}\"\n\n[images.build]\nsource = \"registry\"\nimage = \"alpine:latest\"\n\n[run]\nimage = \"build\"\nartifacts = [\"build/out.txt\"]\n"
        ),
    )
    .expect("写配置失败");
    // 记一下 home 免得它被提前清理；测试结束时两个目录一起删。
    std::fs::write(home.join(".keep"), b"").ok();
    LAST_HOME.with(|h| *h.borrow_mut() = home);
    project
}

thread_local! {
    static LAST_HOME: std::cell::RefCell<PathBuf> = const { std::cell::RefCell::new(PathBuf::new()) };
}

fn home_dir() -> PathBuf {
    LAST_HOME.with(|h| h.borrow().clone())
}

fn cleanup(project: &Path) {
    let _ = std::fs::remove_dir_all(project);
    let _ = std::fs::remove_dir_all(home_dir());
}

fn forge_at(project: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_forge"))
        .args(args)
        .current_dir(project)
        .env("HOME", home_dir())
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

const BLACKHOLE: &str = "http://127.0.0.1:1";

/// "确实发出过一次请求"的指纹。
///
/// 🔴 这里刻意**不**用"提交构建"这类词面匹配：我第一版就是用它，结果被自己新写的
/// 用法提示"提交构建请显式写 run"命中，于是"零请求"的断言以错误的理由失败、
/// 而更糟的是它也可能以错误的理由通过。只有传输层错误里才会出现的 URL 才是
/// 不经判断的原始事实。
fn reached_request_layer(out: &Output) -> bool {
    text(out).contains("/v1/builds")
}

/// 黑洞端口版：用于"必须零请求"和"必须报错"这类断言。
fn blackhole_project(tag: &str) -> PathBuf {
    project_dir(tag, BLACKHOLE)
}

/// 本地捕获版：收下第一个 `POST /v1/builds` 的 body，然后回一个 4xx 让客户端停下
/// （我们只要 argv，不关心后续同步）。返回 `(远端 command 数组, 全部输出)`。
fn capture_submission(tag: &str, args: &[&str]) -> (Vec<String>, String) {
    let (body, out) = capture_submission_body(tag, args, |_| {});
    (command_array_of(&body).unwrap_or_default(), out)
}

/// 同上，但返回**原始请求体**——给"要看 body 里除 command 以外字段"的用例用
/// （任务 4 的 `clientGitDirty` 就是这一类）。
///
/// `setup` 在 `forge` 启动**之前**对工程目录做最后加工（比如 `git init` 并造出被 gitignore
/// 挡住的产物）。放在这里而不是让调用方拿到目录自己改，是因为工程目录是在本函数内部建的。
fn capture_submission_body<F: FnOnce(&Path)>(tag: &str, args: &[&str], setup: F) -> (String, String) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("绑定本地捕获端口失败");
    let addr = listener.local_addr().expect("读取端口失败");
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let server = thread::spawn(move || {
        // 允许多次连接（客户端可能重试），只认第一次拿到的 command 数组。
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if header_end.is_none()
                            && let Some(pos) = find_sub(&buf, b"\r\n\r\n")
                        {
                            header_end = Some(pos + 4);
                            content_len = parse_content_length(&buf[..pos]).unwrap_or(0);
                        }
                        if let Some(h) = header_end
                            && content_len > 0
                            && buf.len() >= h + content_len
                        {
                            break;
                        }
                    }
                }
            }
            let body = header_end.map(|h| String::from_utf8_lossy(&buf[h..]).into_owned());
            let is_builds_post = String::from_utf8_lossy(&buf)
                .lines()
                .next()
                .map(|l| l.starts_with("POST") && l.contains("/v1/builds"))
                .unwrap_or(false);
            // 回一个确定拒绝：客户端会停下，但 argv 已经被我们收下了。
            let resp = "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: 41\r\nconnection: close\r\n\r\n{\"error\":\"capture-stop\",\"code\":\"BAD_BODY\"}";
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
            if is_builds_post
                && let Some(b) = body
            {
                // 送**原始 body** 回去：提取 command 数组那一步挪到接收方做，
                // 因为现在有两种消费方（要 argv 的、要看其它字段的）。
                let _ = tx.send(b);
                return;
            }
        }
    });
    let project = project_dir(tag, &format!("http://{addr}"));
    setup(&project);
    let out = forge_at(&project, args);
    let all = text(&out);
    let got = rx.recv_timeout(std::time::Duration::from_secs(20));
    let _ = server.join();
    cleanup(&project);
    (got.unwrap_or_default(), all)
}

fn find_sub(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn parse_content_length(head: &[u8]) -> Option<usize> {
    for line in String::from_utf8_lossy(head).lines().skip(1) {
        let (k, v) = line.split_once(':')?;
        if k.trim().eq_ignore_ascii_case("content-length") {
            return v.trim().parse().ok();
        }
    }
    None
}

/// 从请求体里取 `command` 数组（不用 serde_json：集成测试里连 std 就够，避免多一层依赖）。
fn command_array_of(body: &str) -> Option<Vec<String>> {
    let marker = "\"command\":[";
    let at = body.find(marker)? + marker.len();
    let rest = &body[at..];
    let end = rest.find(']')?;
    let inner = &rest[..end];
    if inner.trim().is_empty() {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    let mut chars = inner.char_indices().peekable();
    while let Some((_, c)) = chars.next() {
        if c != '"' {
            continue;
        }
        let mut s = String::new();
        while let Some((_, c)) = chars.next() {
            match c {
                '"' => break,
                '\\' => {
                    if let Some((_, e)) = chars.next() {
                        match e {
                            'n' => s.push('\n'),
                            't' => s.push('\t'),
                            other => s.push(other),
                        }
                    }
                }
                other => s.push(other),
            }
        }
        out.push(s);
    }
    Some(out)
}

// ── 验收 1 + 2：未识别词 / 旧语法，都必须本地拒掉、零请求，并指出 `forge run` ──────────

/// 🔴 验收 1：**随机词**（不在任何表里）也必须被拒。
/// 这条专门抓"顶层还留着 catch-all，只是对白名单里的词特殊报错"的偷懒实现——
/// 那种实现下白名单外的词照样会去提交构建，而验收 7 反而会过。
#[test]
fn unrecognized_top_level_words_are_rejected_locally_with_zero_requests() {
    let project = blackhole_project("unknown-words");
    for word in [
        // 注意两件事：① `update` 不在这里——它是本版本的**真**子命令；
        // ② 以 `-` 开头的词也不在这里——clap 把它当**开关**（`-not-a-flag` → 未知选项 `-n`），
        //    那是另一条正确路径，见下面 `unknown_flag_is_also_rejected_without_a_request`。
        "frobnicate-9137", "whoami", "./gradlew", "ls", "version",
    ] {
        let out = forge_at(&project, &[word]);
        let t = text(&out);
        assert_eq!(
            out.status.code(),
            Some(2),
            "`forge {word}` 没被当成未识别子命令（退出码 {:?}）——顶层大概还留着 catch-all。输出:\n{t}",
            out.status.code()
        );
        assert!(
            !reached_request_layer(&out),
            "`forge {word}` 走到了请求层：洞还在。输出:\n{t}"
        );
        assert!(
            t.contains("forge run"),
            "报错要指出正确写法 `forge run`，输出:\n{t}"
        );
    }
    cleanup(&project);
}

/// 未知**开关**同样要本地拒掉、零请求（跟未识别子命令是 clap 的两条不同分支，
/// 但"不许悄悄提交"这个结论一致）。
#[test]
fn unknown_flag_is_also_rejected_without_a_request() {
    let project = blackhole_project("unknown-flag");
    for word in ["-not-a-flag-at-all", "--definitely-not-a-forge-flag"] {
        let out = forge_at(&project, &[word]);
        assert_eq!(
            out.status.code(),
            Some(2),
            "`forge {word}` 退出码不是 2，输出:\n{}" , text(&out)
        );
        assert!(
            !reached_request_layer(&out),
            "`forge {word}` 走到了请求层，输出:\n{}",
            text(&out)
        );
    }
    cleanup(&project);
}

/// 验收 2 的另一半：旧语法整条命令（带参数）也要被拒，且**逐字**给出新写法示例。
#[test]
fn old_bare_command_syntax_says_what_to_type_instead() {
    let project = blackhole_project("old-syntax");
    let out = forge_at(&project, &["./gradlew", ":main:assembleDebug"]);
    let t = text(&out);
    assert_eq!(out.status.code(), Some(2), "旧语法必须被拒，输出:\n{t}");
    assert!(!reached_request_layer(&out), "旧语法不该悄悄提交，输出:\n{t}");
    assert!(t.contains("forge run"), "输出:\n{t}");
    // 提示里给一个能照抄的完整例子（§㉞：读完知道下一步敲什么）
    assert!(t.contains("gradlew"), "示例要贴着他的场景，输出:\n{t}");
    cleanup(&project);
}

/// 退役的 `forge -- <命令>` 透传写法：本地拒掉 + 一句**专门**说明它已退役的话
/// （不能是通用的"没有这种写法"——把 `--` 当词回显读着不通），且零请求。
#[test]
fn retired_double_dash_syntax_is_rejected_with_its_own_message() {
    let project = blackhole_project("retired-dashdash");
    let out = forge_at(&project, &["--", "whoami"]);
    let t = text(&out);
    assert_eq!(out.status.code(), Some(2), "退役的 `forge --` 写法必须被本地拒掉，输出:\n{t}");
    assert!(!reached_request_layer(&out), "退役的 `forge --` 写法不许悄悄提交，输出:\n{t}");
    assert!(t.contains("已退役"), "文案要说清这种写法已退役，输出:\n{t}");
    assert!(t.contains("forge run --"), "要给出正确的替代写法，输出:\n{t}");
    cleanup(&project);
}

// ── 验收 3 + 4：`forge run` 真的能提交，且 argv 逐字保留 ─────────────────────────

/// 验收 3：`forge run <cmd>` 正常到达请求层（这条是"反例里的正例"——
/// 只测拒绝会诱导出一个"什么都不让提交"的实现，它也过得了验收 1/2/6）。
#[test]
fn forge_run_submits_the_remote_command() {
    let (command, out) = capture_submission("run-submits", &["run", "./gradlew", ":main:assembleDebug"]);
    assert_eq!(
        command,
        vec!["./gradlew".to_string(), ":main:assembleDebug".to_string()],
        "`forge run` 的 argv 没原样送到请求层。输出:\n{out}"
    );
}

/// 🔴 验收 4 + 逃生口：`forge run -- --ticks 1` 里那个以 `-` 开头的词必须**逐字**留在 argv 里。
/// 这条同时钉住两件事：`--` 之后的内容不被当成 forge 的 flag；以及 `allow_hyphen_values`
/// 真的生效（否则 clap 会把 `--ticks` 当未知选项直接报错，用户就没法传 `--` 开头的构建参数）。
#[test]
fn forge_run_keeps_hyphen_leading_arguments_verbatim() {
    let (command, out) = capture_submission("run-escape", &["run", "--", "--ticks", "1"]);
    assert_eq!(
        command,
        vec!["--ticks".to_string(), "1".to_string()],
        "`forge run -- …` 的透传没保住。输出:\n{out}"
    );
}

/// 词出现在远端命令**里**不能被误当 forge flag（旧白名单的同款误拦风险）。
#[test]
fn words_inside_a_run_command_are_passed_through_not_intercepted() {
    let (command, out) = capture_submission("run-inner-words", &["run", "npm", "run", "whoami-check"]);
    assert_eq!(
        command,
        vec!["npm".to_string(), "run".to_string(), "whoami-check".to_string()],
        "远端命令里含 whoami 之类的词被误处理了。输出:\n{out}"
    );
}

// ── 验收 5：§㉘ 那条已知缺陷必须**出声**，但仍然照常提交 ────────────────────────

/// 🔴 `forge run ./gradlew :x --replace` 里的 `--replace` 会被 `trailing_var_arg` 整个吞进
/// 远端 argv（本次不修行为）。要发生的是：照常提交 + **一句说清方向的警告**。
/// 断言三件事： argv 里确实还有它（证明"吞进去"这个已知事实没被偷偷改掉）、
/// 请求照发（没被阻断）、警告文案说清了"要作用于 forge 请写在 run 之前"。
#[test]
fn forge_flag_after_the_remote_command_warns_but_still_submits() {
    let project = blackhole_project("flag-swallow");
    let out = forge_at(&project, &["run", "./gradlew", ":app:x", "--replace"]);
    let t = text(&out);
    assert!(
        t.contains("不会作用于 forge"),
        "少了那条警告——用户会以为 --replace 生效了。输出:\n{t}"
    );
    assert!(t.contains("--replace"), "警告里要点名是哪个开关，输出:\n{t}");
    assert!(t.contains("forge --replace run"), "要给出正确的写法，输出:\n{t}");
    assert!(
        reached_request_layer(&out),
        "警告不该阻断提交（gradle 也可能真有同名参数），输出:\n{t}"
    );
    cleanup(&project);

    // argv 逐字含 --replace（已知行为，别在无意中被改掉而没人发现）
    let (command, _) = capture_submission("flag-swallow-argv", &["run", "./gradlew", ":app:x", "--replace"]);
    assert!(
        command.iter().any(|w| w == "--replace"),
        "远端 argv 里应当仍含 --replace（trailing_var_arg 的已知行为）：{command:?}"
    );
}

/// 写在 `run` 之前是正确用法，**不该**被警告（否则提示就成了噪音，用户会开始忽略所有警告）。
#[test]
fn flags_before_run_do_not_trigger_the_warning() {
    let project = blackhole_project("flag-before-run");
    let out = forge_at(&project, &["--replace", "run", "./gradlew", ":app:x"]);
    let t = text(&out);
    assert!(
        !t.contains("不会作用于 forge"),
        "`--replace` 写在 run 之前是正确位置，不该报警。输出:\n{t}"
    );
    assert!(reached_request_layer(&out), "正确写法必须照常提交。输出:\n{t}");
    cleanup(&project);
}

// ── 验收 6 + 7：裸 forge 与表里的词 ────────────────────────────────────────────

#[test]
fn bare_forge_prints_usage_and_makes_no_request() {
    let project = blackhole_project("bare");
    let out = forge_at(&project, &[]);
    let t = text(&out);
    assert_ne!(out.status.code(), Some(0), "裸 forge 不该当成功退出");
    assert!(!reached_request_layer(&out), "裸 forge 不该提交，输出:\n{t}");
    assert!(t.contains("缺少远端命令"), "输出:\n{t}");
    assert!(t.contains("forge run"), "文案要改用新语法示例，输出:\n{t}");
    cleanup(&project);
}

/// 验收 7：白名单里的词走的是**同一条**未识别子命令路径（不再是专门的拦截逻辑），
/// 只是额外多一句"这个版本里对应的是哪条命令"。
#[test]
fn reserved_words_get_their_specific_alternative_via_the_normal_reject_path() {
    let project = blackhole_project("reserved");
    for (word, needle) in [
        ("whoami", "forge status"),
        ("version", "forge --version"),
        ("upgrade", "forge update"),
        ("self-update", "forge update"),
        ("list", "forge jobs"),
    ] {
        let out = forge_at(&project, &[word]);
        let t = text(&out);
        assert_eq!(out.status.code(), Some(2), "{word} 应被 clap 拒掉，输出:\n{t}");
        assert!(
            t.contains("未识别的子命令") || t.contains("unrecognized subcommand") || t.contains("不是 forge"),
            "{word}: 应走未识别子命令这条路，输出:\n{t}"
        );
        assert!(t.contains(needle), "{word} 的提示要给出具体的 `{needle}`，输出:\n{t}");
        assert!(!reached_request_layer(&out), "{word} 不该提交，输出:\n{t}");
    }
    cleanup(&project);
}

// ─────────────────────────────────────────────────────────────
// 客户端环境诊断（任务 4）：真二进制到底把 `clientGitDirty` 填成了什么
// ─────────────────────────────────────────────────────────────
//
// 【为什么放在这个文件】这里已经有"真 `forge` 二进制 + 本地捕获监听器"的脚手架
// （`capture_submission_body`）。另起一个文件就得把这套 150 行的东西再抄一遍，而它们测的
// 是同一类东西：**真 CLI 真的发出去了什么**。
//
// 【背景：qa 2026-09-16 真机发现的缺陷】工作树**完全干净**时 `client_git_dirty` 也恒为 1——
// 判脏当时用的是"两个集合都空"（把被 `.gitignore` 挡住的未跟踪文件也算进来），而 forge 自己
// 每次运行都会写 `.forge/logs/*.log`、`.forge/state/builds.json` ⇒ 这一格再也区分不出
// "我是干净的"和"我真有改动"。真机四档对照见 `GitChangedPaths::has_uncommitted_changes`。
//
// 【这一组与两条单测的分工】判据本身、以及"调用点有没有选对判据"，在 `gitlocal::status` 与
// `cli::run` 里各有一条单测。**这一组守的是从工程目录到 HTTP 请求体的整条链**：有人绕过
// `client_env_for_submission` 直接填字段、或者把那个调用挪去别处，那两条单测都还是绿的。

/// 在工程目录里跑一条 git 命令。四个身份变量必须给：CI 上没有全局 git 身份，
/// 缺了 `commit` 会以 "Please tell me who you are" 失败（不是静默跳过）。
fn git_in(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "forge-test")
        .env("GIT_AUTHOR_EMAIL", "forge-test@example.com")
        .env("GIT_COMMITTER_NAME", "forge-test")
        .env("GIT_COMMITTER_EMAIL", "forge-test@example.com")
        .status()
        .expect("git 应该能跑起来");
    assert!(status.success(), "git {args:?} 应该成功");
}

/// 造一个**干净**的 git 工作树 + 一批"forge 自己会写、且天然被 gitignore 挡住"的产物。
/// 跑完之后工作区相对 HEAD 一个 tracked 文件都没动过。
fn make_clean_worktree(project: &Path) {
    git_in(project, &["init", "-q"]);
    std::fs::write(project.join(".gitignore"), ".forge/\nbuild/\n").unwrap();
    std::fs::write(project.join("main.kt"), "fun main() {}").unwrap();
    git_in(project, &["add", "."]);
    git_in(project, &["commit", "-q", "-m", "init"]);
    // forge 跑过一次之后磁盘上的样子（它自己写的日志 + 一份构建产物），全是 gitignored。
    std::fs::create_dir_all(project.join(".forge/logs")).unwrap();
    std::fs::write(project.join(".forge/logs/job_abc.log"), "log\n").unwrap();
    std::fs::create_dir_all(project.join("build")).unwrap();
    std::fs::write(project.join("build/out.bin"), "artifact").unwrap();
}

/// **正对照**：断言这个场景真的产出了"被 `.gitignore` 挡住的未跟踪文件"。
///
/// 🔴 没有这一条就全是假绿：万一 `.gitignore` 没生效（少了 `git add .` 那次提交、或 gitignore
/// 写错），`ignored_untracked` 会是空的 ⇒ **连修复前的旧判据也会给出 `false`** ⇒ 下面那条断言
/// 通过，而它其实什么都没测到（§91：探针坏了和"真的没有"输出同形）。
fn assert_scenario_has_ignored_untracked_files(project: &Path) {
    let out = Command::new("git")
        .arg("-C")
        .arg(project)
        .args(["ls-files", "--others", "--ignored", "--exclude-standard"])
        .output()
        .expect("git 应该能跑起来");
    let listed = String::from_utf8_lossy(&out.stdout);
    assert!(
        listed.contains(".forge/logs/job_abc.log"),
        "正对照失败：这个工作树没有产出被 gitignore 挡住的未跟踪文件，\
         那么本用例对'新旧判据的差别'零判别力（旧判据也会给 false）。git 的实际输出: {listed:?}"
    );
}

/// 🔴 **干净工作树 ⇒ `clientGitDirty` 必须是 `false`**（qa 那个缺陷的正中靶心）。
#[test]
fn clean_git_worktree_submits_client_git_dirty_false() {
    let (body, out) = capture_submission_body("client-env-clean", &["run", "./gradlew", ":app:assembleDebug"], |project| {
        make_clean_worktree(project);
        assert_scenario_has_ignored_untracked_files(project);
    });
    println!("捕获到的请求体: {body}"); // 先打原始事实，再看结论
    assert!(
        body.contains("\"clientGitDirty\":false"),
        "工作树干净 ⇒ 请求体里必须是 false（修复前这里恒为 true）。\n请求体: {body}\n--- CLI 输出 ---\n{out}"
    );
    // 顺带钉住另外两项确实也一起传了（否则"整个字段没接上"也会让上面的断言以另一种方式失败，
    // 而失败信息指向的是判脏——那会把人引到错误的方向）。
    assert!(body.contains("\"clientVersion\":\""), "clientVersion 也该在: {body}");
    assert!(body.contains("\"clientInvokedVia\":\"cli\""), "clientInvokedVia 也该在: {body}");
}

/// 反向对照：**真有未提交改动 ⇒ `true`**。
///
/// 没有这条，一个"恒填 false"的实现也能通过上面那条（§㊸：有没有一个更笨的实现也能通过
/// 我这条验收）。
#[test]
fn dirty_git_worktree_submits_client_git_dirty_true() {
    let (body, out) = capture_submission_body("client-env-dirty", &["run", "./gradlew", ":app:assembleDebug"], |project| {
        make_clean_worktree(project);
        // 真的改一个 tracked 文件——这才是"用户本地有未提交改动"。
        std::fs::write(project.join("main.kt"), "fun main() { println(1) }").unwrap();
    });
    println!("捕获到的请求体: {body}");
    assert!(
        body.contains("\"clientGitDirty\":true"),
        "改了 tracked 文件 ⇒ 请求体里必须是 true。\n请求体: {body}\n--- CLI 输出 ---\n{out}"
    );
}

/// 第三档：**非 git 目录 ⇒ 这个键整个缺席**（manager 侧落库为 NULL = 「未记录」）。
///
/// 「缺席」和 `false` 在页面上是两句不同的话（未记录 vs 干净），所以这条断言是
/// `!contains`，而不是"值为 falsy"。它同时挡住"把 `None` 压成 `false`"的实现。
#[test]
fn non_git_directory_omits_client_git_dirty() {
    // 不传 setup ⇒ 工程目录里没有 `.git`（`git init` 只发生在 `make_clean_worktree` 里）。
    let (body, out) = capture_submission_body("client-env-nongit", &["run", "./gradlew", ":app:assembleDebug"], |_| {});
    println!("捕获到的请求体: {body}");
    assert!(
        !body.contains("clientGitDirty"),
        "非 git 目录下这个键必须整个缺席（NULL = 未记录），不能写成 false。\n请求体: {body}\n--- CLI 输出 ---\n{out}"
    );
    // 其余五个字段照常上报（"整个 client 诊断都没接上"会让上面那条以错误的理由通过）。
    assert!(body.contains("\"clientVersion\":\""), "clientVersion 不该一起消失: {body}");
    assert!(body.contains("\"clientOsVersion\":\""), "clientOsVersion 不该一起消失: {body}");
}

/// 🔴 **反向守卫 ①（qa 按 §㊸ 提的"更笨的实现也能通过验收"）**：干净树 + 用户新建一个
/// **普通**未跟踪文件 ⇒ 必须判脏。
///
/// 挡的是"只要 `tracked_changes` 里全是点开头就放过"这类走偏的实现——真文件必须照样报。
#[test]
fn untracked_user_file_still_submits_client_git_dirty_true() {
    let (body, out) = capture_submission_body("client-env-untracked", &["run", "./gradlew", ":app:assembleDebug"], |project| {
        make_clean_worktree(project);
        std::fs::write(project.join("scratch.kt"), "fun scratch() {}\n").unwrap();
    });
    println!("捕获到的请求体: {body}");
    assert!(
        body.contains("\"clientGitDirty\":true"),
        "用户自己新增的未跟踪文件是未提交改动 ⇒ 必须 true。\n请求体: {body}\n--- CLI 输出 ---\n{out}"
    );
}

/// 🔴 **反向守卫 ②（同上，这一条是假阴性的正面靶心）**：干净树 + 用户新建一个**点文件** ⇒
/// 必须判脏。
///
/// 为什么单独一条：方案 B 的排除逻辑一旦写成 `.startsWith('.')`（或任何"点开头就跳过"的
/// 形状匹配），用户的 `.env` / `.editorconfig` / `.github/workflows/*` 就会被一起藏起来
/// ——页面显示"干净"而实际有改动。那是**假阴性**：用户会真的信任这个错误信号，比多报一次
/// 脏危险得多。这里用 `.env`（最典型、且真实工程里几乎必然存在）当靶子。
#[test]
fn dotfile_user_change_still_submits_client_git_dirty_true() {
    let (body, out) = capture_submission_body("client-env-dotfile", &["run", "./gradlew", ":app:assembleDebug"], |project| {
        make_clean_worktree(project);
        std::fs::write(project.join(".env"), "TOKEN=user-secret\n").unwrap();
        std::fs::create_dir_all(project.join(".github/workflows")).unwrap();
        std::fs::write(project.join(".github/workflows/ci.yml"), "on: push\n").unwrap();
    });
    println!("捕获到的请求体: {body}");
    assert!(
        body.contains("\"clientGitDirty\":true"),
        "用户自己的点文件/点目录是未提交改动 ⇒ 必须 true（排除逻辑只该放过 forge 自己的\
         `.forge/.gitignore`、`.forge/config.toml` 那两个具体路径，不是'点开头的一律放过'）。\
         \n请求体: {body}\n--- CLI 输出 ---\n{out}"
    );
}

/// qa 清单里的 `committed` 档：把接入文件**提交掉**之后仍必须是 `false`。
///
/// 【为什么没有单独的 `cleanx2` 档】`cleanx2`（第二次跑，接入文件已存在）与 `clean`（本次运行
/// 才写下它）对**判据的输入是等价的**——两者都是"`tracked_changes` 里恰好只有
/// `.forge/.gitignore`"这个状态，判据只读这个集合，不区分"谁在什么时候写的"。再加一条同样的
/// 断言属于重复覆盖（§㊸：它失败时指向的是这一层的接线错还是下一层的判据不够狠？——都不是，
/// 是同一层同一件事）。`cleanx2` 的价值在于"一次误报会不会变成永久误报"，那由
/// `forge_access_file_alone_submits_client_git_dirty_false` 覆盖（它跑完那一刻的状态就是
/// cleanx2 的输入）。**别为了凑档位再加一条克隆**。
#[test]
fn after_committing_the_access_file_it_is_still_client_git_dirty_false() {
    use forge_client::config::FORGE_GITIGNORE_CONTENT;
    let (body, out) = capture_submission_body("client-env-committed", &["run", "./gradlew", ":app:assembleDebug"], |project| {
        make_clean_worktree(project);
        std::fs::remove_file(project.join(".gitignore")).unwrap();
        std::fs::remove_dir_all(project.join("build")).unwrap();
        std::fs::remove_dir_all(project.join(".forge/logs")).unwrap();
        std::fs::write(project.join(".forge/.gitignore"), FORGE_GITIGNORE_CONTENT).unwrap();
        git_in(project, &["add", "-A"]);
        git_in(project, &["commit", "-q", "-m", "chore: forge 接入文件"]);
        // 正对照：提交之后树上必须是真的干净（没有这一条，"干净"可能只是别的东西没被看见）。
        let st = Command::new("git").arg("-C").arg(project).args(["status", "--porcelain=v2", "--untracked-files=all"]).output().expect("git 应能跑");
        assert!(
            String::from_utf8_lossy(&st.stdout).trim().is_empty(),
            "正对照失败：提交之后工作树应该是干净的，实际 = {:?}",
            String::from_utf8_lossy(&st.stdout)
        );
    });
    println!("捕获到的请求体: {body}");
    assert!(
        body.contains("\"clientGitDirty\":false"),
        "接入文件已提交 ⇒ 必须 false。\n请求体: {body}\n--- CLI 输出 ---\n{out}"
    );
}

/// 🔴 **方案 B 的正面靶心（真 CLI 链路）**：`make_clean_worktree` 之后，forge 自己会写下
/// `.forge/.gitignore`（未跟踪、**未被忽略**）——只有它未提交时，请求体里必须是 `false`。
///
/// 【与 `clean_git_worktree_submits_client_git_dirty_false` 的分工】那条的工程有一份**根
/// `.gitignore` 把 `.forge/` 整个挡住**（`.forge/.gitignore` 落进 `ignored_untracked`，走的是
/// "ignored 不算脏"那条路径）；这条**故意先把它删掉**，让 forge 落下的是"未跟踪且未被忽略"
/// 的文件，走的是**方案 B 新加的那条路径**（按路径排除）。两条测的是**不同的代码**，缺一条
/// 就有一条路径没有任何用例覆盖。
#[test]
fn forge_access_file_alone_submits_client_git_dirty_false() {
    let (body, out) = capture_submission_body("client-env-forge-access", &["run", "./gradlew", ":app:assembleDebug"], |project| {
        make_clean_worktree(project);
        // 去掉根 `.gitignore`（连同它的提交）+ 那批"被它挡住"的产物，复刻 qa 的 `clean` 形态：
        // 工程里没有任何东西挡住 `.forge/`。**必须连 `build/`、`.forge/logs/` 一起删**——
        // 少了这一步它们会从"被忽略"变成"未跟踪且未被忽略"，于是判脏的输入里混进了真改动，
        // 这条用例就变成在测别的东西了（§91）。
        std::fs::remove_file(project.join(".gitignore")).unwrap();
        std::fs::remove_dir_all(project.join("build")).unwrap();
        std::fs::remove_dir_all(project.join(".forge/logs")).unwrap();
        git_in(project, &["add", "-A"]);
        git_in(project, &["commit", "-q", "-m", "drop root gitignore"]);
        // 正对照：此时树上真的干净，`.forge/.gitignore` 也还没被写出来。没有这一条，下面那条
        // 断言可能只是因为"工作树本来就有别的改动"而以另一种方式失败（失败信息会指向判脏）。
        let before = Command::new("git").arg("-C").arg(project).args(["status", "--porcelain=v2", "--untracked-files=all"]).output().expect("git 应能跑");
        assert!(
            String::from_utf8_lossy(&before.stdout).trim().is_empty(),
            "前置条件：这一步之前工作树必须是干净的，实际 = {:?}",
            String::from_utf8_lossy(&before.stdout)
        );
    });
    println!("捕获到的请求体: {body}");
    assert!(
        body.contains("\"clientGitDirty\":false"),
        "只剩 forge 自己写下的 `.forge/.gitignore` 未提交 ⇒ 对用户而言是干净的，必须是 false。\
         \n请求体: {body}\n--- CLI 输出 ---\n{out}"
    );
}
