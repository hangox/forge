//! 磁盘水位读取——心跳payload 需要的 `diskFreePct`/`diskTotalBytes`（docs/runner/02 心跳字段）。
//!
//! 【T10 范围裁剪】docs/runner/00 规划的 `disk/usage.rs` + `disk/reclaim.rs` 是完整的水位决策
//! 执行模块（含 LRU 回收执行），T10 没有 workspace 台账、也不做回收（那依赖 sync 服务先落地
//! workspace 记录），这里只留心跳上报需要的最小读数：`df` 命令读可用空间，没有引入新依赖
//! （标准库不带 statvfs 绑定，加一个 crate 只为这一个数字不值得）。
//!
//! 【#77 更新】"回收执行"这一半已经落地在 `reclaim.rs`（不是 `disk/` 目录下的 `reclaim.rs`，
//! 本 crate 的磁盘代码是 `disk.rs` 单文件，不是目录）——本文件仍只负责"上报事实"（读水位），
//! "执行指令"（删 workspace）在 `reclaim::reclaim_workspace`，由 `main.rs` 的心跳循环调用。

use std::path::Path;

use anyhow::{Context, Result, anyhow};
use tokio::process::Command;

/// 返回 (磁盘空闲百分比, 磁盘总字节数)。`df -Pk` 是 POSIX 标准输出格式，跨发行版稳定。
pub async fn disk_stats(path: &Path) -> Result<(f64, u64)> {
    let output = Command::new("df")
        .args(["-Pk", &path.display().to_string()])
        .output()
        .await
        .context("执行 df 失败")?;
    if !output.status.success() {
        return Err(anyhow!("df 退出码非零: {}", output.status));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    // 第一行是表头（Filesystem 1024-blocks Used Available Capacity Mounted-on），取第二行。
    let data_line = text.lines().nth(1).ok_or_else(|| anyhow!("df 输出没有数据行: {text}"))?;
    let cols: Vec<&str> = data_line.split_whitespace().collect();
    let total_kb: u64 = cols.get(1).ok_or_else(|| anyhow!("df 输出列数不足: {data_line}"))?.parse()?;
    let avail_kb: u64 = cols.get(3).ok_or_else(|| anyhow!("df 输出列数不足: {data_line}"))?.parse()?;
    let free_pct = if total_kb == 0 { 0.0 } else { (avail_kb as f64 / total_kb as f64) * 100.0 };
    Ok((free_pct, total_kb * 1024))
}

/// 递归统计一个目录树的字节数（#92 `workspaces/report` 的 `bytes` 字段）。用 `spawn_blocking`
/// 走同步 `std::fs` walk（目录可能几百 MB、上万文件，不该占 async worker 线程）。**符号链接
/// 不追**（跟 reclaim 的 `remove_dir_all` 同一语义）：只统计实际文件，不把链接目标算进来——
/// 避免一个指向目录外的 symlink 让 `bytes` 虚高、误导 manager 的 LRU 判断。
pub async fn dir_size_bytes(path: &Path) -> Result<u64> {
    fn walk(dir: &Path, total: &mut u64) -> std::io::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let ft = entry.file_type()?;
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                walk(&entry.path(), total)?;
            } else {
                *total += entry.metadata()?.len();
            }
        }
        Ok(())
    }

    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut total = 0u64;
        walk(&path, &mut total)?;
        Ok(total)
    })
    .await
    .context("目录大小统计任务 panic")?
}
