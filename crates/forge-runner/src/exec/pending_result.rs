//! pending result 落盘续传（docs/runner/03「重启恢复：epoch 与三步顺序」的第①步）。
//!
//! 【为什么这是必达语义真正生效的那一半】`ManagerClient::report_result_until_accepted`
//! 只保证"进程活着就不放弃重试"——上报过程全部发生在内存里，如果 runner 进程在退避重试期间
//! 重启（部署 / OOM / 宿主异常），重试状态和"这里还有一份待上报的结果"这两件事会一起从内存
//! 消失，磁盘上不留痕迹。构建其实成功了、产物也还在 workspace 里，但 manager 那边永远等不到
//! 这份 result，新 epoch 的首次心跳一到，会把这个 job 判成 `RUNNER_RESTARTED` 直接判死——
//! 一个真实成功的构建，被永久性地报成了失败。
//!
//! 落盘的位置只有一个：`run_job`（`exec/mod.rs`）在拿到结果之后、上报之前先 `persist`，
//! 上报有了定论（accepted 或者 manager 4xx 永久拒绝）之后再 `remove`——中间这段窗口即使
//! 进程重启，`resume_all` 也能在下一次启动时把它重新捡起来，而且必须在第一次心跳之前跑完，
//! 否则会重蹈"新 epoch 心跳把没来得及补交的 job 误判 RUNNER_RESTARTED"的覆辙。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use forge_proto::generated::post_job_result_request::PostJobResultRequest;
use tokio::fs;

use crate::mgr::ManagerClient;

fn path(log_dir: &Path, job_id: &str) -> PathBuf {
    log_dir.join(format!("{job_id}.result.json"))
}

fn tmp_path(log_dir: &Path, job_id: &str) -> PathBuf {
    log_dir.join(format!("{job_id}.result.json.tmp"))
}

/// 【原子写，reviewer 复审时指出的 MINOR】直接 `fs::write` 到最终文件名有一个窄窗口：进程
/// 如果恰好在写这几十字节 JSON 的瞬间被硬杀（OOM killer、宿主掉电——来不及做任何清理的那种
/// SIGKILL，不是能被 `wait_for_shutdown_signal` 那种 catch 住的正常信号），会留下一份半截
/// JSON。`resume_all` 读到这种文件会 `serde_json` 反序列化失败，报一条 ERROR 后跳过，不自动
/// 删也不自动重试。这不是新引入的问题——是比"整个进程重启"窄得多的残留子窗口，而且哪怕撞上，
/// 结果也比落盘机制本身不存在时更好（至少有一条指名道姓的日志）——但既然成本很低，就用
/// "写临时文件 + 同目录 rename"这个标准套路把这个子窗口也清零：同目录内的 rename 在
/// POSIX 上是原子操作，不存在"看到一半"的中间态。
///
/// `.tmp` 文件不会被 `resume_all` 误当成待恢复的 pending result——它按 `.result.json` 后缀
/// 精确匹配，`.result.json.tmp` 对不上这个后缀，天然被忽略（真正撞上"写到一半被硬杀"的
/// 极端情况，会留一个孤儿 `.tmp` 文件在磁盘上，不影响正确性，只是需要人工清理，跟"孤儿容器
/// 扫描"是同一类被推迟到下一批的次要清理项）。
pub async fn persist(log_dir: &Path, job_id: &str, req: &PostJobResultRequest) -> Result<()> {
    fs::create_dir_all(log_dir)
        .await
        .with_context(|| format!("创建日志目录失败: {}", log_dir.display()))?;
    let raw = serde_json::to_vec_pretty(req).context("序列化 pending result 失败")?;
    let tmp = tmp_path(log_dir, job_id);
    fs::write(&tmp, raw)
        .await
        .with_context(|| format!("写入 pending result 临时文件失败: job_id={job_id}"))?;
    fs::rename(&tmp, path(log_dir, job_id))
        .await
        .with_context(|| format!("重命名 pending result 临时文件失败: job_id={job_id}"))
}

/// 上报有了定论（无论是被接受，还是被 manager 4xx 永久拒绝）之后调用——两种情况都不再需要
/// 保留这份 pending 文件：前者已经成功，后者重试也不会有不同结果，留着只会在每次重启时
/// 被重新捡起来、原样撞见同一个永久拒绝。找不到文件也无害（`persist` 本来就可能没落盘成功）。
///
/// 【B档 #86】删除结果之前 `let _ =` 全丢——若删除失败的真实原因是权限问题而非"文件本不存在"，
/// 会被静默吞掉，后果是自愈的（下次重启重复上报同一份已处理完的结果，manager 幂等重放能正确
/// 处理），唯一代价是"没有日志提示原因的多余重放"。这里把结果判掉：`NotFound` 继续无害忽略，
/// 其它错误打一条 warn，把"静默"降级成"可查"。
pub async fn remove(log_dir: &Path, job_id: &str) {
    match fs::remove_file(path(log_dir, job_id)).await {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            tracing::warn!(job_id, error = %err, "删除 pending result 文件失败（非文件不存在，可能是权限问题，下次重启会重复补交同一份结果）")
        }
    }
}

/// 启动恢复①：扫描本地残留的 `*.result.json`，逐个补交。**必须在第一次心跳之前跑完**
/// （见本文件头部说明），main.rs 负责保证这个调用顺序。
pub async fn resume_all(mgr: &ManagerClient, runner_token: &str, log_dir: &Path) {
    let mut entries = match fs::read_dir(log_dir).await {
        Ok(e) => e,
        Err(_) => return, // 目录不存在：没有待恢复的，正常情况（比如全新的 workspace_root）
    };

    loop {
        let entry = match entries.next_entry().await {
            Ok(Some(e)) => e,
            Ok(None) => break,
            Err(err) => {
                tracing::error!(error = %err, "扫描 pending result 目录失败，本轮启动恢复提前结束");
                break;
            }
        };
        let path_buf = entry.path();
        let Some(name) = path_buf.file_name().and_then(|n| n.to_str()) else { continue };
        let Some(job_id) = name.strip_suffix(".result.json") else { continue };
        let job_id = job_id.to_string();

        let raw = match fs::read(&path_buf).await {
            Ok(r) => r,
            Err(err) => {
                tracing::error!(job_id, error = %err, "读取 pending result 失败，跳过（不自动删除，需要人工核查这个文件）");
                continue;
            }
        };
        let req: PostJobResultRequest = match serde_json::from_slice(&raw) {
            Ok(r) => r,
            Err(err) => {
                tracing::error!(job_id, error = %err, "pending result 文件内容损坏，跳过（不自动删除，需要人工核查这个文件）");
                continue;
            }
        };

        tracing::info!(job_id, "补交上一次进程遗留的 pending result（启动恢复①，先于首次心跳）");
        mgr.report_result_until_accepted(runner_token, &job_id, req).await;
        // 无论是被接受还是被永久拒绝，都要清掉——理由同 `remove` 的文档注释。
        remove(log_dir, &job_id).await;
    }
}
