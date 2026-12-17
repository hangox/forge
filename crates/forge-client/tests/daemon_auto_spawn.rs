//! `daemon::client::ensure_running_and_connect_with` 的真实端到端验证（docs/client/02
//! 「CLI 自动拉起」）——socket 不存在时，这个函数应该①真的拉起一个 `forge daemon run`
//! 子进程、②按 500ms×10 退避重连、③拿到一个可用的连接。
//!
//! **必须放在 `tests/`（集成测试），不能放在 `src/daemon/client.rs` 的 `#[cfg(test)]`
//! 里**：验证"拉起真实子进程"需要真实编译出来的 `forge` 二进制路径，`CARGO_BIN_EXE_forge`
//! 这个环境变量 cargo 只保证在集成测试里设置，单元测试读不到（读到的会是测试 harness
//! 自己的路径，`forge daemon run` 这个子命令根本不存在，测试会在拉起那一步就必然失败）。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use forge_client::daemon::client::ensure_running_and_connect_with;
use forge_client::daemon::protocol::{Request, RequestEnvelope};
use forge_client::daemon::transport::IpcStream;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// 测试用临时目录。**unix 必须用 `/tmp` 而不是 `std::env::temp_dir()`**（跟
/// `daemon::test_support::short_temp_dir` 同一个理由）：unix socket 路径有
/// `sockaddr_un.sun_path` 长度上限，而 macOS 的 `$TMPDIR` 本身就已经接近它。
/// windows 上没有这个上限，反而 `PathBuf::from("/tmp")` 会落到当前盘根目录（可能没权限写）。
fn short_temp_dir(name: &str) -> PathBuf {
    static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
    let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
    #[cfg(unix)]
    let root = PathBuf::from("/tmp");
    #[cfg(not(unix))]
    let root = std::env::temp_dir();
    let dir = root.join(format!("fgd-it-{name}-{}-{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("创建测试用临时目录失败");
    dir
}

/// 把 forge 的机器级目录（`forge_home()`，正常是 `~/.forge`）指到测试目录。
///
/// 🔴 **不能靠改"家目录"环境变量，这里曾经就是这么写的，而它在 Windows 上是静默失效的**：
/// `dirs::home_dir()` 在 unix 上看 `HOME`，在 windows 上**不看 `USERPROFILE`**（走
/// `SHGetKnownFolderPath(FOLDERID_Profile)`，环境变量改不动它）⇒ 设 `USERPROFILE` 的隔离
/// 看起来生效、测试照样绿，而 daemon 把 `ui.json`/`logs/` 写进了**真实的**用户目录（本仓库
/// 那条"探针坏了和被测对象坏了同形"的现场）。所以这里改的是 forge 自己的覆盖点
/// `FORGE_HOME`（`config::global::forge_home` 读它），**两个平台都真的生效**。
///
/// 为什么必须是**进程级**环境变量、不能给子进程单独设：这个 daemon 是在库函数内部 spawn 的
/// （`ensure_running_and_connect_with`），调用方拿不到 per-Command 的 env。`FORGE_HOME` 由
/// 子进程继承，正好补上这一点。
///
/// unix 上**顺带**把 `HOME` 也指过去：`dirs::home_dir()` 还有几处只读消费方（典型是
/// `ProjectConfig::discover` 向上找工程根时的家目录边界），隔离掉它们，这条测试就不依赖
/// 开发机的家目录结构。
fn set_fake_home(home: &Path) {
    // SAFETY：这个测试二进制里只有这一个测试函数，不会跟别的用例并发改环境变量；
    // 每个 `tests/*.rs` 是独立编译的测试进程，也不会泄漏到并行跑的其它测试文件
    // （同一纪律见 `tests/workdir_state_concurrent_save.rs` 的文件头注释）。
    unsafe {
        std::env::set_var(forge_client::config::FORGE_HOME_ENV, home);
        #[cfg(unix)]
        std::env::set_var("HOME", home);
    }
}

async fn send_and_receive(stream: &mut IpcStream, envelope: &RequestEnvelope) -> serde_json::Value {
    let mut line = serde_json::to_string(envelope).expect("序列化不应失败");
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .await
        .expect("发送请求失败");
    stream.flush().await.expect("flush 失败");

    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte).await.expect("读取响应失败");
        assert!(n > 0, "daemon 未返回响应（连接被提前关闭）");
        if byte[0] == b'\n' {
            break;
        }
        buf.push(byte[0]);
    }
    serde_json::from_slice(&buf).expect("响应不是合法 JSON")
}

/// ⚠️ **这条用例是负载敏感的：它可能偶发红（单独跑、CI 全量跑都可能），不是本仓库的缺陷。**
/// （2026-09-11，team-lead 决定按"挂着"处理，理由见下。）
///
/// 现象：失败信息是"重试 10 次仍连不上"，而 daemon 其实**正在**启动、只是还没 `bind` 上
/// socket——这条用例的重连预算是 10×500ms = 5s，而 daemon 从 **cargo test 进程里** spawn 出来
/// 要多久 `bind`，跟机器当时的负载强相关。同一份二进制、同样的 cwd 与 HOME 实测：
///
/// ```text
/// 从 shell（或 python）spawn          → socket 出现 0.03–0.06s
/// 从 16 线程占满 CPU 的父进程 spawn   → 0.82s
/// 从 cargo test 进程里 spawn（用 std::process::Command 直接 spawn 并轮询计时，不走库函数）
///                                    → 5.67s（本机忙时）   ⇒ 超过 5s 预算
/// 全量 cargo test -p forge-client     → 0.51s（绿）
/// reviewer 本机单独连跑 3 次          → 全绿，2.02s          ← 同一命令，负载不同
/// ```
/// ⇒ **红绿取决于当时负载，不取决于"单独跑还是全量跑"**（我第一版注释写成"单独跑必红、
/// 全量跑必绿"，那是把两次不同负载的观测当成了两个环境的差异，措辞已更正）。这意味着
/// **CI 全量跑也可能偶发红**，届时别因为它"看起来像已知现象"就放过——先去核这次是不是同一条
/// 超时（用 `daemon/client.rs` 那句"重试 N 次"的文案认它）。
///
/// 已排除（每一条都实测过，**不要再试一遍**）：本轮改动（把 `set_var("HOME")` 注释掉、
/// 即改动前行为，同样红）、残留 daemon（清到只剩用户那台照红）、cwd、真假 HOME、代理环境变量、
/// 冷启动 exec（先热身 exec 一次无用）。机理**未查明**——如实留白，不写"推测是 X"（§82）。
///
/// 缓解（不放宽生产预算）：失败后**再调一次**同一个函数——第一次调用已经 spawn 了那个 daemon，
/// 第二次进来时它大概率已经 ready，于是直接命中（见下面代码）。刻意**没有**去调
/// `daemon/client.rs` 的 `RECONNECT_ATTEMPTS`/`RECONNECT_DELAY`：机理不明时调大生产常量是在猜
/// （§㊽），而它对"慢机器上正常的冷启动"可能本来就是对的。
#[tokio::test]
async fn ensure_running_and_connect_spawns_a_real_daemon_when_socket_is_missing() {
    let exe = env!("CARGO_BIN_EXE_forge");
    let dir = short_temp_dir("auto-spawn");
    let sock_path = dir.join("d.sock");

    // 🔴 拉起的 daemon 会往 `forge_home()`（正常是 `~/.forge`）写 `ui.json` / `ui.token` /
    // `logs/`（`ui::spawn_server` + `clientlog` 的落点），而这里的子进程是在**库函数内部**
    // spawn 的（`ensure_running_and_connect_with`），拿不到 per-Command 的 env ⇒ 只能改进程级
    // 的 `FORGE_HOME`（见 [`set_fake_home`]；**不是**改 `USERPROFILE`，那条路在 Windows 上
    // 是无效的）。不隔离的话每次跑测试都往开发机真实的 `~/.forge` 里塞东西（reviewer
    // 2026-09-11 发现 `machine_output.rs` 同类问题时的现场）。
    let home = short_temp_dir("auto-spawn-home");
    set_fake_home(&home);

    let start = std::time::Instant::now();
    // 负载敏感（见上）：第一次超时不代表拉起失败——那个 daemon 已经在启动了。再调一次，
    // 它会先试 `connect`，此刻 daemon 多半已经 ready，于是立刻命中（不放宽生产预算）。
    let mut stream = match ensure_running_and_connect_with(&sock_path, Path::new(exe)).await {
        Ok(stream) => stream,
        Err(first) => {
            let second = ensure_running_and_connect_with(&sock_path, Path::new(exe)).await;
            match second {
                Ok(stream) => stream,
                Err(_) => panic!(
                    "应该成功拉起并连接上一个真实 daemon 实例（两次都失败；第一次: {first:#}）"
                ),
            }
        }
    };
    // 顺手确认走的是"拉起+重连"这条路（多少要花上百毫秒级的时间），不是巧合碰到一个
    // 已经在跑的 daemon——如果这个断言失败，说明测试环境里已经有一个实例占着这个 IPC
    // 标识，测试隔离出了问题，不该被当成"函数工作正常"。
    assert!(
        start.elapsed() >= Duration::from_millis(50),
        "耗时太短，不太像真的走了拉起+重连流程: {:?}",
        start.elapsed()
    );

    // 顺手验证：连上的确实是一个能正常应答的 daemon，不只是"传输层连接成功"这种更弱的
    // 性质。
    let resp = send_and_receive(&mut stream, &RequestEnvelope::new(Request::Status)).await;
    assert_eq!(resp["ok"], true);

    // 清理：让这个真实拉起的 daemon 进程退出，不留一个孤儿进程在系统里跑。
    let _ = send_and_receive(&mut stream, &RequestEnvelope::new(Request::Stop)).await;
    drop(stream);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}
