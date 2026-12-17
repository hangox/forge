//! 回归测试：同一工作目录被多个并发的 `WorkspaceState::save()` 写入时不应该失败。
//!
//! 【历史】这条测试原名 `workdir_state_race_repro.rs`，2026-09-09 最初写它是为了**复现**
//! 一个真实事故——同一目录下几乎同时跑两个 `forge run`，其中一个本地崩溃：
//! "落盘工作目录失败: 落盘工作目录状态失败: No such file or directory (os error 2)"。
//! 根因：旧实现的临时文件路径（`path.with_extension("toml.tmp")`）只由**目标路径**决定，
//! 不含任何区分写者身份的信息——单个写者时完全正确，但同一路径被多个进程/线程并发写时，
//! `rename()` 的"移动"语义会让先完成的那个把后完成的那个还没来得及 `rename` 的 tmp 文件
//! 一并"消费"掉，后者的 `rename(&tmp, &path)` 就会在 tmp 已经不存在的情况下拿到 ENOENT
//! （不是 qa 最初猜测的"读端撞见原子替换中间态"，是两个**写端**互相踩踏）。
//!
//! 复现当时用同样的参数（16 线程 × 200 次迭代）跑出 72% 的失败率。修复（改用
//! `crate::fs_atomic::write`，临时文件名带 `{pid}-{原子计数器}`，见该模块文件头）落地后，
//! 这条测试反过来断言"不应该再失败"——**留作永久回归测试**，不删（team-lead 明确要求：
//! 隔离在文件系统层复现，不涉及网络/manager/runner，跑起来快且稳定，没有理由只跑一次）。
//!
//! 【为什么是线程不是子进程】竞态点在文件系统层（write tmp → rename tmp→path），
//! 跟发起它的是同一进程内的线程还是不同进程无关——两者都只是并发发起相同的
//! write()/rename() 系统调用序列，内核不区分。线程复现更快、更稳定（没有子进程启动
//! 开销和调度抖动带来的额外不确定性）。
//!
//! 这个文件是这个测试二进制里【唯一】的测试——cargo 的每个 `tests/*.rs` 文件各自编译成
//! 独立的测试二进制/进程，这里 `unsafe set_var("HOME", ...)` 只影响这一个进程，不会
//! 泄漏到其它测试文件并行跑的用例（同一仓库 `tests/resolve_job_id_cli.rs` 的文件头注释
//! 记录过同一条纪律，这里的理由和它一致）。

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

fn short_temp_dir(name: &str) -> PathBuf {
    static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
    let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
    let dir = PathBuf::from("/tmp").join(format!("forge-workdir-race-{name}-{}-{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("创建测试用临时目录失败");
    // macOS `/tmp` 是 `/private/tmp` 的 symlink——不影响这条测试（直接把这个具体的
    // PathBuf 传给 save()，跟它内部会不会 canonicalize 无关），但保留这一步与
    // resolve_job_id_cli.rs 的既有做法一致，避免以后有人复制这个 helper 时忘记。
    std::fs::canonicalize(&dir).expect("canonicalize 测试目录失败")
}

#[test]
fn concurrent_save_on_same_workdir_never_fails() {
    let workdir = short_temp_dir("workdir");
    let home = short_temp_dir("home");
    // SAFETY: 这个测试二进制里只有这一个测试函数，不会跟别的用例并发改 $HOME
    // （每个 `tests/*.rs` 文件是独立进程，见文件头注释）。
    unsafe { std::env::set_var("HOME", &home) };

    // 跟当年复现时同样的参数（16 线程 × 200 次迭代 = 3200 次并发写）——修复前这组参数
    // 能稳定打出 72% 的失败率，修复后应该是精确的 0 次失败，不是"降低到很少"。
    const THREADS: usize = 16;
    const ITERS_PER_THREAD: usize = 200;

    let errors: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let mut handles = Vec::new();
    for t in 0..THREADS {
        let workdir = workdir.clone();
        let errors = Arc::clone(&errors);
        handles.push(std::thread::spawn(move || {
            for i in 0..ITERS_PER_THREAD {
                // 内容本身不重要——真实场景里两个并发的 `forge run` 各自算出的
                // WorkspaceState 内容大概率也不同（不同 job_id），但这条竞态从不依赖
                // 内容不同，纯粹是"同一个 tmp 路径被多个写者共享"这一件事。
                let state = forge_client::state::WorkspaceState {
                    workspace_tag: forge_client::state::workspace_tag_for(&workdir),
                    project: "concurrent-save-regression".to_string(),
                    last_job_id: Some(format!("job_t{t}_{i}")),
                    submitted_at: Some(i as u64),
                };
                if let Err(err) = state.save(&workdir) {
                    errors.lock().unwrap().push(format!("{err:#}"));
                }
            }
        }));
    }
    for h in handles {
        h.join().expect("测试线程 panic");
    }

    let errors = errors.lock().unwrap();
    // 原始事实先打出来，不只打结论（本仓库 §79/§91 的固定动作）——失败时能立刻看到
    // 实际报了什么错，不用另外重跑一遍加 --nocapture。
    eprintln!(
        "原始事实：{} 次并发 save() 里有 {} 次报错",
        THREADS * ITERS_PER_THREAD,
        errors.len()
    );
    for (i, e) in errors.iter().take(5).enumerate() {
        eprintln!("  样例 #{i}: {e}");
    }

    assert!(
        errors.is_empty(),
        "{} 次并发 save() 里有 {} 次报错——同一工作目录并发写不应该再失败（这正是\
         2026-09-09 那次事故的根因，修复见 crate::fs_atomic），样例: {:?}",
        THREADS * ITERS_PER_THREAD,
        errors.len(),
        errors.iter().take(5).collect::<Vec<_>>()
    );

    // 反证：这次跑真的写过东西，不是空转——state 文件必须存在且内容合法可解析，
    // 不能只满足"没报错"就宣布通过（§91：结论符合预期时更要提高复查强度）。
    let saved = forge_client::state::WorkspaceState::load(&workdir)
        .expect("最终读取 state 应该成功")
        .expect("并发写了 3200 次之后 state 文件必须存在");
    assert_eq!(saved.project, "concurrent-save-regression");

    let _ = std::fs::remove_dir_all(&workdir);
    let _ = std::fs::remove_dir_all(&home);
}
