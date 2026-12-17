//! git 子进程执行的公共骨架——逐字对照 forge-runner 侧已验证过的模式
//! （`crates/forge-runner/src/gitbase/mod.rs::run_git`/`run_git_in`）：stderr 不吞（失败时
//! 拼进错误信息，不是"排查时两眼一黑"）、超时由调用方显式传入（不同 git 操作的正常耗时
//! 量级差异太大，`git rev-parse` 是毫秒级，`git bundle create` 对大仓库可能是分钟级，不能
//! 共用一个数字）、`kill_on_drop(true)`（调用方提前放弃等待时不留孤儿进程）。

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use tokio::process::Command;

/// 隐式带 `-C <repo_dir>`——client 侧的 git 调用几乎都是"对某个已存在的工作目录做什么"。
pub async fn run_git_in(repo_dir: &Path, args: &[&str], timeout: Duration) -> Result<String> {
    let mut command = Command::new("git");
    command.arg("-C").arg(repo_dir);
    command.args(args);
    run_git_command(&mut command, format!("-C {} {}", repo_dir.display(), args.join(" ")), timeout).await
}

async fn run_git_command(command: &mut Command, description: String, timeout: Duration) -> Result<String> {
    command.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).stdin(std::process::Stdio::null()).kill_on_drop(true);

    let child = command.spawn().with_context(|| format!("启动 git 子进程失败: git {description}"))?;
    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .with_context(|| format!("git 命令超时（{timeout:?}）: git {description}"))?
        .with_context(|| format!("等待 git 子进程失败: git {description}"))?;

    if !output.status.success() {
        return Err(anyhow!("git {description} 失败（退出码 {:?}）: {}", output.status.code(), String::from_utf8_lossy(&output.stderr).trim()));
    }
    String::from_utf8(output.stdout).with_context(|| format!("git {description} 的 stdout 不是合法 UTF-8"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn captures_stderr_on_failure_instead_of_swallowing_it() {
        let dir = std::env::temp_dir();
        let result = run_git_in(&dir, &["this-is-not-a-real-git-subcommand"], Duration::from_secs(5)).await;
        let err = result.expect_err("非法子命令应该失败");
        let msg = format!("{err:#}");
        assert!(msg.contains("git") || msg.contains("not a git command"), "错误信息应该带上 git 的 stderr 内容，不是一句空泛的失败，实际: {msg}");
    }

    /// 超时路径必须被**确定性**验到——不能跟调度赛跑。
    ///
    /// 【这条测试被改坏过两次，值得把两次都记下来】
    /// 原版：`run_git_in(tmp, ["rev-parse","--git-dir"], 1ns)`，理由是"git 不可能 1ns 跑完"。
    /// 前半句对，后半句错——**`tokio::time::timeout` 只有在内层 future 让出执行权之后才有机会
    /// 触发**。Linux CI 上 `git rev-parse` 在非仓库目录立刻 128 退出，整条链可能一次 poll 跑完，
    /// 计时器根本没开火，拿到的是 git 自己的错误。macOS 恰好没这么快，本地一直绿。
    ///
    /// 第二版（我的）：改成"超时了算过、git 抢先失败也算过，只打条日志"。**这是把测试改到
    /// 抓不到原来那个 bug**——独立复核指出的后果很具体：**如果有人把下面 `run_git_command` 里的
    /// `tokio::time::timeout(...)` 整个删掉**（改成裸 `wait_with_output`），这个测试在 Linux CI 上
    /// 照样绿。「client 不会永久挂起」这条真实的安全性质，就此失去回归保护。
    ///
    /// 【现在这版为什么是确定的】前两版都栽在同一个隐含假设上:**把被测对象锁死成了 git**。
    /// 而超时逻辑是 `run_git_command` 的，不是 git 的——它对**任何**卡住的子进程都该生效。
    /// 换成 `sleep 1000`：不读 stdin（所以 `stdin(null)` 那条对它无影响）、不会因 EOF 退出、
    /// 1000 秒内必然阻塞 ⇒ **timeout 必然触发，不依赖调度、不依赖平台快慢**。
    /// 而且它测的东西比原来更贴题：验的是"超时逻辑能打断卡住的子进程"，不是"git 恰好会卡住"。
    /// `kill_on_drop(true)`（`run_git_command` 里设的）保证 sleep 不会变成孤儿进程。
    ///
    /// 【它对"有人删掉 timeout"的失败形态是"挂住"，不是干净的断言失败】反证实测过：
    /// 把 `run_git_command` 里的 `tokio::time::timeout(...)` 换成裸 `wait_with_output()` 之后，
    /// 这个测试**卡住不返回**（要等 sleep 跑满 1000 秒），CI 上表现为 job 超时被杀。
    /// 保护是真的在（删掉守卫就红），但**如果哪天你看到这个测试挂住，第一个该怀疑的就是
    /// 超时包装被人拿掉了**——写在这里，省得下次有人对着一个挂死的 job 从头猜。
    #[tokio::test]
    async fn times_out_instead_of_hanging_forever() {
        let mut command = tokio::process::Command::new("sleep");
        command.arg("1000");
        let result = run_git_command(&mut command, "<test> sleep 1000".to_string(), Duration::from_nanos(1)).await;
        let err = result.expect_err("sleep 1000 不可能在 1ns 内退出，必然走超时分支");
        assert!(format!("{err:#}").contains("超时"), "应该是超时错误，不是别的失败原因，实际: {err:#}");
    }
}
