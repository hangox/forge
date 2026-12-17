//! `forge daemon run/start/stop/status`（docs/client/02「启动方式」）——手动管理
//! daemon 生命周期的四个子命令。**这一片不接自动拉起**：`start`/`stop`/`status` 各自直连
//! 或直接拉起，`pull`/`jobs`/`cancel`/`status`（顶层的工程状态命令，跟这里的 `daemon
//! status` 不是同一个）不改，不会因为这次改动而在背后偷偷起一个 daemon。

use std::path::PathBuf;

use clap::{Args, Subcommand};

use crate::daemon::client::{connect_and_send, ensure_running_and_connect};
use crate::daemon::protocol::Request;
use crate::daemon::server::{self, RunOutcome};
use crate::daemon::socket_path;

use super::ExitCode;

#[derive(Args, Debug)]
pub struct DaemonArgs {
    #[command(subcommand)]
    pub command: DaemonCommand,
}

#[derive(Subcommand, Debug)]
pub enum DaemonCommand {
    /// 前台运行 daemon 主体（通常由 `start`/自动拉起调用，日常不需要手动执行这条）
    Run(RunArgs),
    /// 手动拉起 daemon（已在运行则不重复拉起）
    Start,
    /// 停止 daemon
    Stop,
    /// 查看 daemon 是否在运行
    Status,
}

#[derive(Args, Debug, Default)]
pub struct RunArgs {
    /// 覆盖 socket 路径（默认 `~/.forge/daemon.sock`）——测试/自动拉起用来跟子进程约定
    /// 一个非默认路径，日常手动执行不需要传这个参数。给了这个参数时，`daemon.lock` 也
    /// 落在同一个父目录下（不单独开 `--lock`：两者永远同目录，没有必要拆成两个参数）。
    #[arg(long, hide = true)]
    pub sock: Option<PathBuf>,
}

pub async fn run(args: DaemonArgs) -> ExitCode {
    match args.command {
        DaemonCommand::Run(run_args) => run_foreground(run_args).await,
        DaemonCommand::Start => start().await,
        DaemonCommand::Stop => stop().await,
        DaemonCommand::Status => status().await,
    }
}

/// docs「拿不到 flock 说明已有实例，直接退出」——`AlreadyRunning` 不是这个进程的错误，
/// 是预期状态（典型场景：两次 `forge daemon start` 并发竞争，或者以后自动拉起接入后的
/// 并发拉起），退出码 `Success`，不是 `Infra`。
async fn run_foreground(args: RunArgs) -> ExitCode {
    let result = match args.sock {
        // 给了 `--sock` 时不走 `server::run()`（那个函数只认真实 `~/.forge/` 路径）——
        // `daemon.lock` 落在 `--sock` 的同一个父目录下，不单独开 `--lock` 参数。
        Some(sock) => match sock.parent() {
            Some(dir) => {
                if let Err(err) = std::fs::create_dir_all(dir) {
                    eprintln!("✕ 创建 {} 失败: {err}", dir.display());
                    return ExitCode::Infra;
                }
                server::run_with_paths(
                    &sock,
                    &dir.join("daemon.lock"),
                    server::resolve_proxy_port(),
                    server::resolve_device_token(),
                    server::resolve_full_sync_threshold(),
                )
                .await
            }
            None => {
                eprintln!("✕ --sock 必须包含父目录");
                return ExitCode::Infra;
            }
        },
        None => server::run().await,
    };

    match result {
        Ok(RunOutcome::Stopped) => ExitCode::Success,
        Ok(RunOutcome::AlreadyRunning) => {
            println!("已有 daemon 实例在运行，退出");
            ExitCode::Success
        }
        Err(err) => {
            eprintln!("✕ {err:#}");
            ExitCode::Infra
        }
    }
}

async fn start() -> ExitCode {
    let sock_path = match socket_path() {
        Ok(p) => p,
        Err(err) => {
            eprintln!("✕ {err:#}");
            return ExitCode::Infra;
        }
    };
    match ensure_running_and_connect(&sock_path).await {
        Ok(_stream) => {
            println!("✓ daemon 已就绪（{}）", sock_path.display());
            ExitCode::Success
        }
        Err(err) => {
            eprintln!("✕ 拉起 daemon 失败: {err:#}");
            ExitCode::Infra
        }
    }
}

/// **不自动拉起**——`stop` 的语义是"让正在跑的实例停下来"，daemon 本来就没在跑时，
/// 拉起一个新的再让它停掉是荒谬的（多做了一轮"启动又立刻关闭"，且和用户意图相反）。
async fn stop() -> ExitCode {
    let sock_path = match socket_path() {
        Ok(p) => p,
        Err(err) => {
            eprintln!("✕ {err:#}");
            return ExitCode::Infra;
        }
    };
    match connect_and_send(&sock_path, Request::Stop).await {
        Ok(resp) if resp["ok"] == true => {
            println!("✓ daemon 已停止");
            ExitCode::Success
        }
        Ok(resp) => {
            eprintln!("✕ daemon 返回了非预期的响应: {resp}");
            ExitCode::Infra
        }
        // 连不上本身不是错误——大概率是"daemon 本来就没在跑"，这条命令的目的（"确保
        // daemon 不在跑"）已经天然满足，如实告知即可，不该报错退出。
        Err(_) => {
            println!("（daemon 未运行）");
            ExitCode::Success
        }
    }
}

/// 同样**不自动拉起**——`status` 是只读查看，为了"看一眼状态"顺手拉起一个新实例，会把
/// "现在没有 daemon 在监听任何工程"这个真实情况掩盖掉，跟顶层 `forge status` 对 manager
/// 不可达的处理是同一条原则："如实展示"优先于"让这次调用看起来更完整"。
async fn status() -> ExitCode {
    let sock_path = match socket_path() {
        Ok(p) => p,
        Err(err) => {
            eprintln!("✕ {err:#}");
            return ExitCode::Infra;
        }
    };
    match connect_and_send(&sock_path, Request::Status).await {
        Ok(resp) => {
            let watching_count = resp["watching"].as_array().map(|a| a.len()).unwrap_or(0);
            let proxy_enabled = resp["proxy"]["enabled"].as_bool().unwrap_or(false);
            println!("● daemon 运行中（{}）", sock_path.display());
            println!("  watching: {watching_count} 个工程");
            println!(
                "  proxy: {}",
                if proxy_enabled { "enabled" } else { "disabled" }
            );
            ExitCode::Success
        }
        Err(_) => {
            println!("○ daemon 未运行");
            ExitCode::Success
        }
    }
}
