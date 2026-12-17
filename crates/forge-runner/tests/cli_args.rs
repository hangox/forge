//! 【2026-08-28 生产事故回归，端到端】team-lead 在 runner-linux-1 上跑
//! `forge-runner --config /srv/forge/runner.toml --version` 想查版本——旧实现只认
//! `--config`、其余参数静默忽略，第二个 runner 完整启动并抢占正主隧道（同 runner_id
//! 互相顶替），manager 侧重连 7106 次、持续 7 小时。
//!
//! 这里用**真二进制**（`CARGO_BIN_EXE_forge-runner`）验证三件事：
//! 1. 未知参数 ⇒ 非零退出（exit 2），stderr 点名被拒绝的参数；
//! 2. **不启动服务**——退出发生在读配置/绑定端口之前（stderr 里只有参数错误，
//!    不出现"读取配置文件失败"这类更晚阶段的输出）；
//! 3. `--version` ⇒ 退出 0 且 stdout 有版本号——这是当时根本不存在的查版本手段。
//!
//! 参数解析的纯逻辑（哪些算未知、--config 重复等）在 config.rs 的单测里；
//! 这里只验"进程层面的行为"（退出码 + 时机）。

use std::process::Command;

fn runner_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_forge-runner"))
}

#[test]
fn unknown_argument_exits_nonzero_without_starting_the_service() {
    let output = runner_bin()
        .arg("--config")
        .arg("/nonexistent/definitely/not/runner.toml")
        .arg("--whatever")
        .output()
        .expect("spawn forge-runner 失败");

    assert!(
        !output.status.success(),
        "未知参数必须导致非零退出，实际: {:?}",
        output.status.code()
    );
    assert_eq!(output.status.code(), Some(2), "参数错误约定退出码 2，实际: {:?}", output.status.code());

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--whatever"), "stderr 必须点名被拒绝的参数，实际: {stderr}");
    assert!(stderr.contains("未知参数"), "stderr 必须说明拒绝原因，实际: {stderr}");

    // 【关键断言：没有启动服务】退出必须发生在读配置之前——给了 --whatever 的同时
    // 故意给一个必然不存在的 config 路径：如果进程活着走到了读配置那一步，stderr 里
    // 会出现"读取配置文件失败"；它没出现，证明失败点在参数解析（服务没起来）。
    assert!(
        !stderr.contains("读取配置文件失败") && !stderr.contains("解析配置文件失败"),
        "退出必须发生在读配置之前（服务未启动），stderr 却出现了配置阶段的输出: {stderr}"
    );
    assert!(
        output.stdout.is_empty(),
        "参数错误路径不应有 stdout 输出，实际: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn version_flag_prints_version_and_exits_zero() {
    let output = runner_bin().arg("--version").output().expect("spawn forge-runner 失败");

    assert!(output.status.success(), "--version 应当退出 0，实际: {:?}", output.status.code());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("forge-runner") && stdout.trim().len() > "forge-runner".len(),
        "--version 应当打印 'forge-runner <版本号>'（当时正因为查不了版本才有人乱试参数），实际: {stdout}"
    );

    // 🔴 2026-09-04：上面那条**只验"打印了点什么"**，而在它绿着的整段时间里，
    // 七台机器上 `forge-runner --version` 全都打印同一个 `forge-runner 0.1.0`
    // ——workspace 版本从建仓起就没动过、不跟发布 tag 走。
    // ⇒ 那是一个"看起来完全正常、实际什么都没告诉你"的输出：不报错、格式也对，只是恒等于常量。
    // 判断 runner 版本因此只能靠 sha256 比对 CI 产物哈希（`docs/verification` 记过这个坑）。
    //
    // 断言**最终输出**而不是 build.rs 里那个 resolve 函数：一个"函数写对了、但没接到
    // println! 里"的实现照样能通过函数级测试（§㊸——同样的坑在 hostinfo 的 pick 测试上踩过）。
    //
    // 比较值是**算出来的**不是写死的 "0.1.0"：workspace 版本哪天升到 0.2.0，
    // 这条守卫仍然盯着"是不是又退回 CARGO_PKG_VERSION 了"，不会因为常量过期而失效。
    let regressed = format!("forge-runner {}", env!("CARGO_PKG_VERSION"));
    assert_ne!(
        stdout.trim(),
        regressed.trim(),
        "版本号退回了 CARGO_PKG_VERSION（workspace 恒为 {}，不跟发布 tag 走）⇒ 又变成一个\
         恒等于常量的假版本号。应当由 build.rs 注入 FORGE_VERSION（CI_COMMIT_TAG → \
         git describe → <pkg>-unknown）。实际输出: {stdout}",
        env!("CARGO_PKG_VERSION")
    );

    // 事故现场的原样命令：--config 在前、--version 在后——旧实现解析到 --config 就
    // return，--version 从未被看到、进程照常启动。现在这条命令必须是 Version 语义。
    let combined = runner_bin()
        .arg("--config")
        .arg("/nonexistent/definitely/not/runner.toml")
        .arg("--version")
        .output()
        .expect("spawn forge-runner 失败");
    assert!(
        combined.status.success(),
        "'--config <path> --version' 应按 --version 处理并退出 0（事故现场的原样命令），实际: {:?}",
        combined.status.code()
    );
    let combined_stdout = String::from_utf8_lossy(&combined.stdout);
    assert!(
        combined_stdout.contains("forge-runner") && combined_stdout.trim().len() > "forge-runner".len(),
        "事故原样命令也应打印版本号，实际: {combined_stdout}"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// 【2026-08-28 生产事故回归·绑定失败】入站 HTTP 端口绑定失败时，旧形态把 bind 放在
// spawn 出去的 task 里、错误一直没人 await——进程**静默活着**（照常注册/心跳/抢隧道，
// manager 侧被顶得重连 7106 次、持续 7 小时；被 kill 走关停路径才补打 ERROR、退出码 0）。
// 修复后绑定在 main 最早期（早于 docker 自检与注册）。⚠️ 断言必须是"进程真的非零退出"，
// 不是"日志里有 ERROR"——后者正是旧 bug 的形态（ERROR 确实有，只是两个半小时后才打）。
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn port_already_bound_makes_the_process_exit_nonzero_immediately() {
    // 先占住一个端口（模拟"已经有一个 forge-runner 实例在跑"）。
    let holder = std::net::TcpListener::bind("127.0.0.1:0").expect("占住测试端口失败");
    let addr = holder.local_addr().expect("读取端口失败");

    // 最小 runner.toml：bind 指向被占端口；manager 指向必然不可达的地址——正确行为下
    // 进程根本走不到注册那步（下面有对应断言），这个地址只是"如果走到了也连不上"的保险。
    let tmp = std::env::temp_dir().join(format!("forge-runner-test-bindfail-{}-{}", std::process::id(), addr.port()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("ws")).unwrap();
    let config_path = tmp.join("runner.toml");
    std::fs::write(
        &config_path,
        format!(
            "[manager]\nurl = \"http://127.0.0.1:1\"\nbootstrap_key = \"bk_test\"\n\n[runner]\nname = \"run_bindfailtest01\"\nhttp_url = \"http://127.0.0.1:7979\"\nworkspace_root = \"{}\"\nbind = \"127.0.0.1:{}\"\n",
            tmp.join("ws").display(),
            addr.port()
        ),
    )
    .unwrap();

    let mut child = runner_bin()
        .arg("--config")
        .arg(&config_path)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn forge-runner 失败");

    // 【挂起保护】如果回归了（bind 又被挪回 spawn 的 task 里），进程会走过注册、
    // 卡在 manager 不可达的退避循环里永远不退——那不是"断言失败"是"测试挂死"。
    // 手动轮询 try_wait，5 秒没退出就 kill 并直接判失败，把"挂死"翻译成明确的红灯。
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait 失败") {
            break status;
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "forge-runner 在 5 秒内没有退出——端口被占用时它应当当场死；\
                 挂住说明绑定失败的退出路径回归了（旧 bug 形态：静默活着抢隧道）"
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };

    // 【核心断言】进程真的退出了、退出码非零——不是"日志里有 ERROR"（旧 bug 里 ERROR
    // 确实有，只是两个半小时后才打）。
    assert!(!status.success(), "端口被占用必须非零退出，实际: {:?}", status.code());

    // try_wait 不会收割子进程/管道，wait_with_output 在此之后仍能收净输出。
    let output = child.wait_with_output().expect("收集输出失败");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("绑定入站 HTTP 端口失败"),
        "stderr 必须点明绑定失败这个真因（含端口被占用的指引），实际: {stderr}"
    );
    assert!(stderr.contains(&addr.to_string()), "stderr 必须带上具体地址（{addr}），实际: {stderr}");
    // 【没有走远证明】绑定失败必须发生在注册之前——输出里不应当出现任何注册阶段的
    // 日志（tracing 默认走 stdout）。出现了说明进程在绑定失败后还继续跑了一段副作用。
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("首次启动") && !stdout.contains("registered"),
        "绑定失败后进程不应再走到注册阶段（那正是旧 bug 里'照常注册、照常抢隧道'的半程），实际 stdout: {stdout}"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}
