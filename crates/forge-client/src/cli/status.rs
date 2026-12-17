//! `forge status`（docs/client/04）——展示本机 forge 状态的只读快照，不驱动任何操作。
//!
//! ```text
//! $ forge status
//! daemon    ● 运行中（/Users/example/.forge/daemon.sock）
//! proxy     ○ 未实现
//! acme-app   HEAD cccd3a8
//! manager   ● http://127.0.0.1:7878（deviceId dev_k3jf9s02mfk1）
//! ```
//!
//! **这条命令的边界，逐行说明真实能拿到什么，不为了凑出跟文档一样的字段数硬编**：
//!
//! - **daemon 行**：只对 `~/.forge/daemon.sock` 指向的 IPC 端点做一次纯连接探测，不发送
//!   IPC 请求，也不自动拉起 daemon。连接成功才显示"运行中"；socket 不存在、拒绝连接或
//!   其他连接失败都如实显示"未运行"。这只判断当前是否有 daemon 在监听，不把"未运行"
//!   写成"未实现"。
//! - **proxy 行**：代理本体仍未实现，保留当前的"未实现"文案；不能因为 Iroh
//!   `proxy.tcp` 存在就把本行改成已实现。
//! - **工程行**（如 `acme-app`）：文档示例给了"manifest v44 · 首选 runner-host-01 · 待推事件 0 ·
//!   HEAD cccd3a8"四个字段，但目前只有 **HEAD** 能拿到真实值（`gitlocal::bundle::
//!   head_commit`，本地操作，不需要网络）。manifest version 需要知道"这个工程该问哪个
//!   runner"，而当前没有这层持久化绑定（`TODO.md` 里"`preferred-runner` 无调用方"记的
//!   正是这个缺口）；待推事件数依赖 daemon 的文件监听队列，但当前协议没有这个展示字段。
//!   两个字段都做不出来，不硬凑，等对应机制落地后再加。
//! - **manager 行**：`deviceId` 从本地 endpoint key 文件只读派生（决策 X，register 已删），不需要网络。
//!   "运行中"这个可达性判断需要真的打一次 `GET /healthz`（无鉴权，`manager/src/app.ts`）。
//!
//! **退出码**：这条命令的目的是"如实展示信息"，不是"验证一切正常"——即使 daemon 未运行、
//! manager 连不上，只要把这些状态如实打印出来了，就是 `Success(0)`；`Usage(2)` 只留给
//! "根本没法展示"的情况（未注册）。不能因为某一行显示"不可用"就让整个命令退出码变成
//! `Infra(3)`，那会把"status 命令本身运行失败"和"status 汇报的某项服务当前不可用"混成
//! 同一件事。

use std::path::Path;

use anyhow::{Context, Result};
use clap::Args;

use crate::api::ManagerClient;
use crate::config::ProjectConfig;
use crate::gitlocal::{self, GitStatus};

use super::ExitCode;

#[derive(Args, Debug)]
pub struct StatusArgs {}

pub async fn run(args: StatusArgs) -> ExitCode {
    match run_inner(&args).await {
        Ok(code) => code,
        Err(err) => {
            super::report_infra_failure(&err);
            ExitCode::Infra
        }
    }
}

async fn run_inner(_args: &StatusArgs) -> Result<ExitCode> {
    let cwd = std::env::current_dir().context("获取当前目录失败")?;
    // 决策 X：endpointId 从 key 文件只读派生（register 已删；不存在则 None——新机器
    // 第一次走 Iroh 前就是这个状态，展示"未生成"而不是拦截整条命令）。
    let endpoint_id = crate::network::identity::local_endpoint_id();
    // 决策 E：manager 地址随工程走（项目侧唯一来源）。status 的定位是"如实展示"——
    // 缺 manager_url 不算命令失败，manager 行如实展示"未配置 + 指路"，退出码仍是 Success。
    let manager_url = ProjectConfig::discover(&cwd)
        .ok()
        .and_then(|(_, cfg)| cfg.manager_url.clone());
    execute(endpoint_id.as_deref(), manager_url.as_deref(), &cwd).await
}

/// 【reviewer 指出的测试缺口，已补】从 `run_inner` 拆出来——理由跟 `pull.rs`/`jobs.rs`/
/// `cancel.rs` 的 `execute` 同一条：`run_inner` 里"读本地凭据/配置 + 拿 cwd"依赖真实
/// `~/.forge/`，不值得为了测试碰全局状态。这次要锁住的性质（"manager 探活失败时依然
/// `Success`，不能因为某一行信息展示不了就让整个命令退出码变成 `Infra`"）之前只做过
/// CLI 层面的手动 revert-then-confirm-fail（临时把 `.ok()` 改回 `?`，真的观察到退出码
/// 变 3），拆出来之后可以让这条验证变成一条真正跑在 `cargo test` 里、以后谁不小心改回
/// `?` 就会立刻挂红的测试，不再只靠代码审查/人工复查。
async fn execute(
    endpoint_id: Option<&str>,
    manager_url: Option<&str>,
    cwd: &Path,
) -> Result<ExitCode> {
    let daemon_socket_path = crate::daemon::socket_path().ok();
    println!(
        "{}",
        daemon_status_line(daemon_socket_path.as_deref()).await
    );
    println!("{:<9} ○ 未实现", "proxy");

    match ProjectConfig::discover(cwd) {
        Ok((root, cfg)) => {
            let head = match gitlocal::resolve(&root).await {
                // shallow clone 一样能读出 HEAD（`git rev-parse HEAD` 不依赖完整历史）——
                // 这条命令只是展示当前 HEAD，跟 orchestrate.rs 里"shallow 就禁用 git 层、
                // 退化全量 tar"是不同的判断，那条是关于增量同步能不能用，这里只是读一个值。
                Ok(GitStatus::Available(_)) | Ok(GitStatus::Shallow) => {
                    gitlocal::bundle::head_commit(&root).await.ok()
                }
                Ok(GitStatus::Unavailable) | Err(_) => None,
            };
            println!("{}", render_project_line(&cfg.name, head.as_deref()));
        }
        Err(_) => println!("{:<9} -（当前目录不在 forge 工程内）", "project"),
    }

    match manager_url {
        Some(url) => {
            let mgr = ManagerClient::new(url.to_string());
            // 【不能让 `?` 把这条错误冒泡上去】manager 连不上是这条命令要如实展示的信息之
            // 一，不是命令本身失败——`.ok()` 吞掉具体错误，转换成"没拿到健康状态"这个更粗
            // 粒度的展示状态，退出码依然是 Success。
            let healthz_status = mgr.healthz().await.ok().map(|r| r.status);
            println!(
                "{}",
                render_manager_line(
                    url,
                    endpoint_id.unwrap_or("未生成（首次走 Iroh 时自动创建）"),
                    healthz_status.as_deref()
                )
            );
        }
        None => println!(
            "{:<9} ○ 未配置（请把 manager_url 写进工程 .forge/config.toml 并提交）",
            "manager"
        ),
    }

    Ok(ExitCode::Success)
}

/// 只探测 daemon socket 是否有实例在监听，不发送 IPC 请求，也不会自动拉起 daemon。
///
/// `connect` 失败时统一按"未运行"展示：socket 文件不存在、实例已退出和连接被拒绝对
/// `forge status` 都是同一个用户可行动状态，而把连接错误升级成 `Infra` 会让只读快照
/// 失去"如实展示"的语义。真正需要区分协议错误的 `forge daemon status` 仍走
/// `connect_and_send(Request::Status)`，两条命令的职责不同。
async fn daemon_status_line(sock_path: Option<&Path>) -> String {
    let running = match sock_path {
        // 走 daemon 的传输层（unix socket / windows named pipe），不在这里按平台写第二份
        // 连接代码——这条探测的全部要求就是"跟真正的客户端走同一条路"。
        Some(path) => crate::daemon::transport::IpcStream::connect(
            &crate::daemon::transport::IpcEndpoint::from(path),
        )
        .await
        .is_ok(),
        None => false,
    };
    render_daemon_line(sock_path, running)
}

fn render_daemon_line(sock_path: Option<&Path>, running: bool) -> String {
    match (running, sock_path) {
        (true, Some(path)) => format!("{:<9} ● 运行中（{}）", "daemon", path.display()),
        (true, None) => format!("{:<9} ● 运行中", "daemon"),
        (false, _) => format!("{:<9} ○ 未运行", "daemon"),
    }
}

fn render_project_line(name: &str, head_sha: Option<&str>) -> String {
    match head_sha {
        Some(sha) => format!("{:<9} HEAD {}", name, short_sha(sha)),
        None => format!("{:<9} HEAD -（非 git 工程，或读取失败）", name),
    }
}

fn render_manager_line(url: &str, device_id: &str, healthz_status: Option<&str>) -> String {
    match healthz_status {
        Some("ok") => format!("{:<9} ● {url}（deviceId {device_id}）", "manager"),
        Some(_other) => format!("{:<9} ○ {url}（服务降级，deviceId {device_id}）", "manager"),
        None => format!("{:<9} ○ 无法连接 {url}（deviceId {device_id}）", "manager"),
    }
}

/// git 默认缩写长度是 7（`cccd3a8` 这类），跟文档示例一致——`head_commit` 返回的是
/// `git rev-parse HEAD` 的完整 40 位 sha，这里只截取展示用的前 7 位，不改变底层存的值。
fn short_sha(sha: &str) -> &str {
    &sha[..sha.len().min(7)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_sha_truncates_to_seven_chars() {
        assert_eq!(
            short_sha("cccd3a8cdd91234567890abcdef1234567890ab"),
            "cccd3a8"
        );
    }

    #[test]
    fn short_sha_leaves_shorter_input_untouched() {
        assert_eq!(short_sha("abc"), "abc");
    }

    #[test]
    fn render_project_line_shows_head_when_available() {
        let line = render_project_line("acme-app", Some("cccd3a8cdd91234567890abcdef1234567890ab"));
        assert_eq!(line, "acme-app  HEAD cccd3a8");
    }

    #[test]
    fn render_project_line_is_honest_when_head_is_unavailable() {
        let line = render_project_line("acme-app", None);
        assert!(
            line.contains("HEAD -"),
            "拿不到 HEAD 时不应该显示假数据，应该如实标注: {line}"
        );
    }

    #[test]
    fn render_manager_line_shows_filled_dot_when_healthz_reports_ok() {
        let line = render_manager_line("http://127.0.0.1:7878", "dev_abc", Some("ok"));
        assert_eq!(
            line,
            "manager   ● http://127.0.0.1:7878（deviceId dev_abc）"
        );
    }

    #[test]
    fn render_manager_line_distinguishes_degraded_from_unreachable() {
        let degraded = render_manager_line("http://127.0.0.1:7878", "dev_abc", Some("degraded"));
        let unreachable = render_manager_line("http://127.0.0.1:7878", "dev_abc", None);
        assert!(degraded.contains("服务降级"));
        assert!(unreachable.contains("无法连接"));
        assert_ne!(
            degraded, unreachable,
            "「连得上但降级」和「完全连不上」是两种不同的信息，不该渲染成一样的文案"
        );
    }

    /// 【reviewer 指出的测试缺口，已补】之前只在真实二进制上手动做过 revert-then-confirm-fail
    /// （临时把 `.ok()` 改回 `?`，观察到退出码变成 3），现在把这条性质固化成测试：manager
    /// 探活失败（这里连一个不存在的端口，制造真实的连接失败，不是 mock 一个"失败"值）不应该
    /// 让整个命令的退出码变成 `Infra`——`status` 的目的是"如实展示"，某一行信息展示不了
    /// 不等于命令本身运行失败。
    #[tokio::test]
    async fn execute_returns_success_even_when_manager_is_unreachable() {
        // 端口 0 本身不是一个可连接的地址（`connect` 会立刻失败），不需要真的起一个监听
        // 然后再关掉它——直接、确定性地制造"连不上"，不依赖时序。
        let manager_url = "http://127.0.0.1:0".to_string();
        let cwd = std::env::temp_dir(); // 不是 forge 工程，走"当前目录不在 forge 工程内"那条分支，同样不应该影响退出码

        // endpoint_id=None 模拟"key 未生成的新机器"——决策 X 后 status 不再因此拦截。
        let code = execute(None, Some(&manager_url), &cwd)
            .await
            .expect("不应该出错——manager 连不上是要展示的信息，不是命令失败");
        assert_eq!(code, ExitCode::Success);
    }

    async fn wait_for_daemon_socket(sock_path: &Path) {
        for _ in 0..50 {
            if crate::daemon::transport::IpcStream::connect(
                &crate::daemon::transport::IpcEndpoint::from(sock_path),
            )
            .await
            .is_ok()
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("等待真实 daemon IPC 端点就绪超时: {}", sock_path.display());
    }

    /// 这条测试启动真实 `daemon::server::run_with_paths`，不是只起一个能 accept 的假 listener：
    /// 顶层 `forge status` 的探测必须在 daemon 真正完成 bind 后显示运行中。测试结束通过真实
    /// `Request::Stop` 收尾，避免把临时 daemon 留在测试进程之外。
    #[tokio::test(flavor = "multi_thread")]
    async fn daemon_status_line_reports_running_for_a_real_daemon() {
        let dir = crate::daemon::test_support::short_temp_dir("status-running");
        let sock_path = dir.join("daemon.sock");
        let lock_path = dir.join("daemon.lock");
        let sock_path_for_server = sock_path.clone();
        let lock_path_for_server = lock_path.clone();
        let server = tokio::spawn(async move {
            crate::daemon::server::run_with_paths(
                &sock_path_for_server,
                &lock_path_for_server,
                7997,
                None,
                0.4,
            )
            .await
        });

        wait_for_daemon_socket(&sock_path).await;
        let line = daemon_status_line(Some(&sock_path)).await;
        assert_eq!(
            line,
            format!("daemon    ● 运行中（{}）", sock_path.display())
        );

        let response = crate::daemon::client::connect_and_send(
            &sock_path,
            crate::daemon::protocol::Request::Stop,
        )
        .await
        .expect("真实 daemon 应该能处理 Stop");
        assert_eq!(response["ok"], true);
        assert_eq!(
            server
                .await
                .expect("真实 daemon task 不应该 panic")
                .expect("真实 daemon 应该正常退出"),
            crate::daemon::server::RunOutcome::Stopped
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 不存在 socket 时必须显示当前未运行，而不是把已经实现的 daemon 报成"未实现"。
    #[tokio::test]
    async fn daemon_status_line_reports_not_running_for_a_missing_socket() {
        let dir = crate::daemon::test_support::short_temp_dir("status-missing");
        let sock_path = dir.join("daemon.sock");

        let line = daemon_status_line(Some(&sock_path)).await;
        assert_eq!(line, "daemon    ○ 未运行");
        assert!(
            !line.contains("未实现"),
            "daemon 已实现但未启动时不能显示假状态: {line}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
