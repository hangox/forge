//! 原子写一个文件，且**多个进程/线程并发写同一个目标路径时不会互相踩踏**。
//!
//! 【为什么需要这个模块，不是每处各写一份 write+rename】三处独立实现（`state.rs`/
//! `pull/outbox.rs`/`config/global.rs`）原来都是同一个错误形态：
//! ```text
//! let tmp = path.with_extension("xxx.tmp");   // 或 dir.join("{FILE}.tmp")
//! std::fs::write(&tmp, content)?;
//! std::fs::rename(&tmp, &path)?;
//! ```
//! `tmp` 只由**目标路径**决定，不含任何区分写者身份的信息。单个写者时完全正确；但当
//! 同一个目标路径被**多个进程或线程并发写**（典型场景：同一工作目录里几乎同时跑两个
//! `forge run`，两边都要落 `~/.forge/state/<hash>.toml`），`rename()` 的语义是"移动"——
//! 源路径成功后不再存在。A 完成写入+rename 之后，如果 B 恰好也在写这同一个 tmp 路径，
//! A 的 rename 会把 B 刚写好、还没来得及 rename 的内容一并"消费"走；B 随后自己的
//! `rename(&tmp, &path)` 就会在 tmp 已经不存在的情况下拿到 `ENOENT`——这正是 2026-09-09
//! 报的"落盘工作目录失败: 落盘工作目录状态失败: No such file or directory (os error 2)"
//! 的真实成因（复现/回归测试见 `tests/workdir_state_concurrent_save.rs`，不是读端撞见
//! 原子替换中间态）。
//!
//! 【修法】跟 `network/identity.rs::create_private_tmp` 同一手法（§67：已经做对的那一处
//! 是现成参照，照它抄，不发明第二种形态）：临时文件名带 `{进程 id}-{进程内原子计数器}`，
//! 结构上不可能撞车；用 `create_new(true)` 兜底（理论上仍可能撞见另一个完全不相关的、
//! 恰好残留的同名旧文件，撞了就换下一个 id 重试，不是无限循环）。
//!
//! 【只覆盖真实存在的风险，不过度设计】不加 `fsync`/0600 权限这类 `identity.rs` 才需要的
//! 额外硬化——那是私钥文件的安全要求，这三处（工作目录 state、产物拉取观测 outbox、
//! 全局配置）都不是敏感内容，加了反而是跟"修这个并发 bug"无关的行为变更。
//!
//! 🔴 **诚实边界（2026-09-09 复核补充）：不加 `fsync` 不会引入这个模块要解决的那类竞态
//! （正常运行中的半写可见 / ENOENT），但也不提供"断电后目录项/内容一定落盘"的强保证**——
//! `write()`/`rename()` 成功返回只代表内核页缓存层面完成，不代表已经刷到磁盘。三处旧实现
//! 本来也没有 `fsync`，这里维持同一有效范围，**不是新引入的弱化，是有意不扩大范围**。
//! 判据：**这个函数的名字或文档，会不会让下一个人以为它提供了 durable commit？** 不会——
//! 它只承诺"同一目标路径的多个并发写者不会互相踩踏产生 ENOENT"，不承诺持久性；真的需要
//! durable commit 的场景（目前没有）应该显式再加一层，不能默认这个函数已经包含它。
//!
//! 【哪些site不需要这个——2026-09-09 复核更正，原文见下方历史记录】`hooks/journal.rs` 的
//! `<job_id>.json` 仍然不需要这个模块，但理由不是"路径按 job_id 分文件、并发各自唯一"——
//! 那个理由本身不成立：**两个进程处理同一个 job_id 时目标路径完全相同**。真正的保护是
//! `Journal::save()` 的全部生产调用点都先经过 `journal::try_lock_job()` 拿到这个 job 的
//! 独占 flock（见 `cli/pull.rs`、`hooks/gc.rs` 的调用点，拿不到锁的分支直接不再往下走）
//! ——并发写者在锁这一层就被序列化掉了，根本轮不到 `journal.rs` 自己那段 tmp+rename 竞态
//! 发生。**这不是"路径不会撞"，是"永远只有一个写者在撞它自己"。**
//!
//! 🔴 `ide/file_sink.rs` 的 `meta.json` **曾经**被以类似的错误理由排除在外，已经改正：
//! `current_run_id()` 的"进程级唯一"只覆盖 `init_pending`（`forge run` 的 pending 目录，
//! `base/pending/<runId>/`）这一条路径；`init_for_job`（`forge attach` 直接打开
//! `base/<jobId>/`，不经过 run_id 分目录）下，**两个 `forge attach <同一 job>` 进程会撞
//! 同一个 `meta.json.tmp`**——是这个模块要解决的同一族 bug，只是批次一没测到。已经改用
//! 这个模块（`file_sink.rs::persist_meta`），不再属于"不需要"的名单。
//!
//! ab-reviewer 用真实**跨进程**探针独立复现过修复前的这个 bug（不是静态推断）：同一
//! `$HOME` 下并发跑 1000 次真实进程各自调 `init_for_job("job-race")`（500 对），
//! `init_errors=0`、**`meta_write_warnings=469`（46.9%）**，样例原文
//! `⚠ 写 meta.json 失败（不影响构建）: No such file or directory (os error 2)`——
//! 跟 `state.rs` 当初报的错误文本一致。⚠️ **失败形态跟 `state.rs` 不同**：这里不崩溃
//! （`persist_meta` 的失败路径只计数+告警，见 `file_sink.rs` 的"失败纪律"一节），只是
//! **丢一次 meta 写入**，跟 `outbox.rs` 同档；本模块内 `concurrent_persist_meta_from_
//! independent_sinks_never_fails`（同进程内两个独立 `EventFileSink` 实例）是同一根因的
//! 更快、更稳定的回归测试，跨进程探针的数字留在这里当独立佐证，不重复造一遍跨进程测试。
//!
//! <details><summary>原文（已被上面推翻，仅作参照——判据：下一个人照着这段注释判断
//! 第五处会不会判错）</summary>
//!
//! `ide/file_sink.rs` 的 `meta.json` 按 `run_id = sess_<millis>_<pid>` 分目录（进程级唯一）、
//! `hooks/journal.rs` 的 `<job_id>.json` 按 job_id 分文件（并发提交各自唯一）——两处的
//! "目标路径"本身在并发场景下就不会重合，不存在这个函数要解决的问题，换成这个函数只是
//! 徒增一次不必要的改动，所以特意不动它们（免得下一个人以为是漏改）。
//!
//! </details>

use std::io::Write;
use std::path::Path;

/// 原子写：`path` 所在目录会被创建（如果还不存在），内容写入一个进程内唯一的临时文件，
/// 成功后 `rename` 到 `path`。任何一步失败都会尽力清理掉临时文件，不留垃圾。
///
/// 调用方负责序列化（TOML/JSON 等）与自己的错误上下文包装（`.context(...)`）——这里只管
/// "写到哪、写什么字节、最终落在哪"，不关心内容格式。
pub fn write(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("路径没有父目录: {}", path.display()))
    })?;
    std::fs::create_dir_all(dir)?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("路径不是合法文件名: {}", path.display())))?;

    let (tmp, mut file) = create_unique_tmp(dir, file_name)?;

    if let Err(err) = file.write_all(contents).and_then(|_| file.flush()) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }

    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }

    Ok(())
}

/// 创建一个进程内唯一的临时文件：`<dir>/<base>.<pid>-<原子计数器>.tmp`。
///
/// 与 `network/identity.rs::create_private_tmp` 同一形态，唯一差异是不设 0600 权限
/// （这里的内容不是私钥）。`create_new(true)` + 重试是双重保险：文件名本身已经结构性
/// 不会撞车，`create_new` 只是防"恰好有个不相关的同名残留文件"这种边缘情况。
fn create_unique_tmp(dir: &Path, base: &str) -> std::io::Result<(std::path::PathBuf, std::fs::File)> {
    use std::fs::OpenOptions;
    static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    for _ in 0..32 {
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let tmp = dir.join(format!("{base}.{}-{id}.tmp", std::process::id()));
        match OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(file) => return Ok((tmp, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::other(format!("无法创建唯一的原子写临时文件（{dir:?} 下 {base}，连续 32 次撞名）")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("forge-client-test-fs-atomic-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn write_creates_parent_dir_and_lands_expected_content() {
        let dir = temp_dir("basic");
        let path = dir.join("nested").join("file.toml");
        write(&path, b"hello = 1\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello = 1\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_overwrites_existing_content() {
        let dir = temp_dir("overwrite");
        let path = dir.join("file.toml");
        write(&path, b"first\n").unwrap();
        write(&path, b"second\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 反证：不留垃圾——写完之后目录里只应该有最终文件，没有残留的 `.tmp` 碎片。
    #[test]
    fn write_leaves_no_tmp_artifacts_behind() {
        let dir = temp_dir("no-litter");
        let path = dir.join("file.toml");
        for i in 0..20 {
            write(&path, format!("n = {i}\n").as_bytes()).unwrap();
        }
        let entries: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("file.toml")], "目录里不该有残留的 tmp 文件: {entries:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 这是本模块存在的理由：多线程并发写同一个目标路径，不应该再出现
    /// "rename ENOENT"——`tests/workdir_state_concurrent_save.rs` 当年复现的正是
    /// 旧实现在这里的失败。
    #[test]
    fn concurrent_writes_to_the_same_path_never_fail() {
        let dir = temp_dir("concurrent");
        let path = std::sync::Arc::new(dir.join("shared.toml"));

        let mut handles = Vec::new();
        for t in 0..16 {
            let path = std::sync::Arc::clone(&path);
            handles.push(std::thread::spawn(move || {
                for i in 0..100 {
                    write(&path, format!("t = {t}\ni = {i}\n").as_bytes()).expect("并发写不应该失败");
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        // 收尾状态本身不重要（谁写的最后一次生效都合法，这是"同一路径被并发写"这个场景
        // 本来就有的语义——这个测试不断言"哪个赢"，只断言"没有任何一次写失败"）。
        assert!(path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
