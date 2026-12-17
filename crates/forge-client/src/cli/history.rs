//! `forge history rm/restore/gc/trash`——**本机** `~/.forge/history/` 的删除 / 还原 / 真删 /
//! 列表。与观察台（daemon 里的 `/api/jobs`、`/api/trash`）是同一份数据的两个入口。
//!
//! **别跟 `forge jobs` 搞混**：`forge jobs` 走远端 manager API，看的是**整个项目**的构建；
//! 这一组只碰**这台机器上的记录目录**，不发网络请求、不影响 manager 侧任何数据
//! （同 `ui/history_manage.rs` 模块头那条设计前提：隐藏与删除都是纯 client 侧动作）。
//!
//! **为什么不去打自己的 HTTP 端点**：daemon 里已经有形状完全一样的四个端点了，最省事的
//! 写法是 CLI 去 `POST http://127.0.0.1:<port>/api/...`。没这么做，因为那会让"管理本机历史"
//! 依赖"daemon 恰好正在跑"——而这条命令管的恰恰是这台机器上的那堆目录，它跟 daemon 的存活
//! 没有关系；更糟的是 daemon 没起时那条路径的失败长得像"没有这条记录"（CLAUDE.md §㉟：
//! 在错误的地方找不到，和真的不存在，现象一模一样）。⇒ 直接调 `ui::history_manage` 的
//! `*_core`，**与 HTTP handler 是同一份实现，不是第二份**。
//! ⚠️ 代价是 `cli` 依赖 `ui` 这个层级——那是刻意的取舍：共享安全闸（`open_job` →
//! `safe_job_id`）比层间洁癖重要，两条入口各写一遍"拼路径 + 校验 id"正是真路径穿越的来源。
//!
//! **CSRF**：HTTP 写端点有 `same_origin_write` 闸，这里没有、也不需要——那道闸防的是
//! **浏览器跨站**冒用已登录身份，同机命令行进程不在那个威胁模型里。
//!
//! **退出码**（沿用 `cli/mod.rs` 既有的分类，不新发明语义）：
//! - `Success(0)`：动作完成。`trash` 空列表也是 0——"如实展示"优先于"用退出码表达空"
//!   （同 `forge status`：某一行没有内容不等于命令失败）。
//! - `Usage(2)`：对**这次输入**的确定性否决——没有这条记录（404 那一类）、记录还在进行中、
//!   回收站里已有同 id、还原目标已存在（409 那一类）。判据是"重发同一条命令永远不会成功，
//!   得换输入或先处理另一条"，与协议码 `PROJECT_HAS_ACTIVE_JOBS` 在
//!   `cli/exit_codes.rs` 里归 Usage 是同一条理由。
//! - `Infra(3)`：本地落盘失败（建目录 / `rename` / `remove_dir_all` 报错）、或记录状态
//!   本身坏了（meta.json 解析不了，HTTP 那边同样回 500）。
//!
//! **`gc` 会真删字节**（`remove_dir_all`），且**不可撤销**——所以它的默认窗口是 7 天，
//! 且对"读不出删除时间"的记录一律保留（见 `gc_trash_core` 的文档）。

use std::path::Path;

use chrono::{DateTime, Local, Utc};
use clap::{Args, Subcommand};

use crate::config::forge_home;
use crate::format::format_bytes;
use crate::ui::history_manage::{
    self, DeleteJobError, GcOutcome, RestoreJobError, TrashListing,
};

use super::ExitCode;

#[derive(Args, Debug)]
pub struct HistoryArgs {
    #[command(subcommand)]
    pub command: HistoryCommand,
}

#[derive(Subcommand, Debug)]
pub enum HistoryCommand {
    /// 把一条记录移入回收站（不删磁盘字节，可随时 restore）
    Rm {
        /// jobId（提交阶段就失败、没有 jobId 的记录用它自己的 runId）
        id: String,
    },
    /// 从回收站还原一条记录
    Restore {
        /// 回收站里的 id（`forge history trash` 能看到）
        id: String,
    },
    /// 真正删除回收站里删除时间超过 N 天的记录（不可撤销）
    Gc {
        /// 只删删除时间早于 N 天的记录。0 = 所有能确定删除时间的都删
        #[arg(long, default_value_t = 7)]
        days: u64,
    },
    /// 列出回收站里的记录
    Trash,
}

pub fn run(args: HistoryArgs) -> ExitCode {
    let home = match forge_home() {
        Ok(home) => home,
        Err(err) => {
            // `forge_home` 只在 HOME/USERPROFILE 都没有时失败——环境坏了，不是用法错。
            super::report_infra_failure(&err);
            return ExitCode::Infra;
        }
    };
    execute(args.command, &home)
}

/// 从 `run` 拆出来，单测据此传一个临时目录当 `home`——**不碰真实 `~/.forge/`**，也不去改
/// `HOME` 环境变量（那是进程级全局状态，并行跑的测试会互相踩）。同 `cli/status.rs` 的
/// `execute` / `run_inner` 拆分，理由相同。
fn execute(command: HistoryCommand, home: &Path) -> ExitCode {
    match command {
        HistoryCommand::Rm { id } => rm(home, &id),
        HistoryCommand::Restore { id } => restore(home, &id),
        HistoryCommand::Gc { days } => gc(home, days),
        HistoryCommand::Trash => {
            println!("{}", render_trash(&history_manage::list_trash_core(home)));
            ExitCode::Success
        }
    }
}

fn rm(home: &Path, id: &str) -> ExitCode {
    match history_manage::delete_job_core(home, id) {
        Ok(outcome) => {
            if outcome.was_pending {
                println!("✓ 已移入回收站：{}（它原本在 pending/ 下，还原时会放回那里）", outcome.id);
            } else {
                println!("✓ 已移入回收站：{}", outcome.id);
            }
            println!(
                "  `forge history restore {}` 可还原；`forge history gc` 到期后才会真删",
                outcome.id
            );
            ExitCode::Success
        }
        Err(err) => {
            eprintln!("✕ {}", delete_error_message(&err));
            delete_error_exit_code(&err)
        }
    }
}

fn restore(home: &Path, id: &str) -> ExitCode {
    match history_manage::restore_job_core(home, id) {
        Ok(outcome) => {
            if outcome.was_pending {
                println!("✓ 已还原：{}（放回 history/pending/）", outcome.id);
            } else {
                println!("✓ 已还原：{}", outcome.id);
            }
            ExitCode::Success
        }
        Err(err) => {
            eprintln!("✕ {}", restore_error_message(&err));
            restore_error_exit_code(&err)
        }
    }
}

fn gc(home: &Path, days: u64) -> ExitCode {
    let outcome = history_manage::gc_trash_core(home, days, Utc::now());
    println!("{}", render_gc(&outcome, days));
    if outcome.failures.is_empty() {
        // ⚠️ `gone_elsewhere`（清理时已被别处移走）**不算失败**——那条记录确实不在回收站了，
        // 只是不是这一次删的。把它也算成失败会让"网页点了还原 + 终端跑 gc"这种正常并发
        // 退 `Infra(3)`，用户去查一个不存在的问题。
        return ExitCode::Success;
    }
    // 有删不掉的：逐条给原因，并以 Infra 退出——**不能让"部分成功"看起来像"全清干净了"**
    // （用户以为回收站空了，实际还占着盘）。
    for (id, reason) in &outcome.failures {
        eprintln!("✕ 删除失败：{id}（{reason}）");
    }
    ExitCode::Infra
}

/// 用户可读的失败措辞。**核心函数只给分类**（`DeleteJobError`），措辞在入口这一层——
/// HTTP 那边有自己的说法（`ui::history_manage::delete_failure`），因为两条入口的上下文不同
/// （页面上的按钮 vs 命令行下一条该敲什么）。
fn delete_error_message(err: &DeleteJobError) -> String {
    match err {
        DeleteJobError::NotFound => {
            "没有这条记录（`forge history trash` 能看到回收站里有哪些）".to_string()
        }
        DeleteJobError::CorruptMeta => {
            "这条记录的 meta.json 解析不了，判断不出它是不是还在跑，已跳过".to_string()
        }
        DeleteJobError::InProgress => {
            "这条记录还在进行中——先取消它（或在界面上取消）或等它跑完，再删".to_string()
        }
        DeleteJobError::TrashOccupied => {
            "回收站里已经有一条同 id 的记录，先处理它（restore 或 gc）再删".to_string()
        }
        DeleteJobError::Io(message) => message.clone(),
    }
}

/// 与 HTTP 那边的状态码类别同构：404/409 这类"确定性否决" ⇒ `Usage(2)`；
/// 500 那类（meta 坏了 / 落盘失败）⇒ `Infra(3)`。
fn delete_error_exit_code(err: &DeleteJobError) -> ExitCode {
    match err {
        DeleteJobError::NotFound | DeleteJobError::InProgress | DeleteJobError::TrashOccupied => {
            ExitCode::Usage
        }
        DeleteJobError::CorruptMeta | DeleteJobError::Io(_) => ExitCode::Infra,
    }
}

fn restore_error_message(err: &RestoreJobError) -> String {
    match err {
        RestoreJobError::NotFound => "回收站里没有这条记录（`forge history trash` 看有哪些）".to_string(),
        RestoreJobError::DestOccupied => {
            "原位置已经有同 id 的记录，无法还原——先处理它（删掉或改名）再试".to_string()
        }
        RestoreJobError::Io(message) => message.clone(),
    }
}

fn restore_error_exit_code(err: &RestoreJobError) -> ExitCode {
    match err {
        RestoreJobError::NotFound | RestoreJobError::DestOccupied => ExitCode::Usage,
        RestoreJobError::Io(_) => ExitCode::Infra,
    }
}

/// 回收站列表。格式照 `cli/jobs.rs::render_row` 的既有约定（图标 + 空格分列 + 缺失用 `-`）：
/// `⊘  {删除时间}  {id}  {项目}  {命令}  {体积}`。
///
/// **`id` 放在第三列**（紧跟图标与时间）：它是 `restore` 唯一的入参，得能一眼抄走。
/// **命令放最后**：那是最长、每行又最像的一段，放前面会让真正要看的列被挤开——同
/// `jobs.rs` 把归属两列提前的理由。
fn render_trash(listing: &TrashListing) -> String {
    if listing.items.is_empty() {
        // 与 `forge jobs` 的「（没有构建记录）」同一形状：空列表要有一句话，不能什么都不打
        // （什么都没打和"命令挂了"在终端上同形）。
        return "（回收站是空的）".to_string();
    }
    let mut lines = vec![format!(
        "回收站 {} 条 · {}",
        listing.items.len(),
        format_bytes(listing.bytes)
    )];
    for item in &listing.items {
        let time = item
            .deleted_at
            .as_deref()
            .map(format_deleted_at)
            .unwrap_or_else(|| "-".to_string());
        let project = item.project.as_str().unwrap_or("-");
        let command = match item.command.as_array() {
            Some(args) => args.iter().filter_map(|a| a.as_str()).collect::<Vec<_>>().join(" "),
            None => "-".to_string(),
        };
        let id = &item.id;
        let size = format_bytes(item.bytes);
        lines.push(format!("⊘  {time}  {id}  {project}  {command}  {size}"));
    }
    lines.join("\n")
}

/// `deleted_at`（RFC3339，由 `delete_job_core` 的 `Utc::now().to_rfc3339()` 写）→ 本地时间
/// `MM/DD HH:MM`。**带上时分**（不像 `forge jobs` 那样只给 `MM/DD`）：这一列是 `gc` 会不会
/// 删它的判据，只看日期分不出"刚过窗口/还差几小时"。
///
/// 三种"没有时间"必须互相区分（CLAUDE.md §117：不要二元判定把一个值悄悄并进另一类）：
/// - 文件缺失 ⇒ `-`（本文件既有的"没有这个值"约定）；
/// - 文件在但内容不是 RFC3339 ⇒ **原样回显**（有一个值、只是不认识它——渲染成 `-` 会让
///   一个真问题看起来像一条老记录的常态）；
/// - 文件在但是空的 ⇒ `（空）`（空白会跟"这一列不存在"同形）。
fn format_deleted_at(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "（空）".to_string();
    }
    DateTime::parse_from_rfc3339(trimmed)
        .map(|dt| dt.with_timezone(&Local).format("%m/%d %H:%M").to_string())
        .unwrap_or_else(|_| trimmed.to_string())
}

/// `gc` 的结果摘要。**每个"没删"的桶分开打**——它们的成因和用户下一步动作完全不同
/// （等几天 / 把 `--days` 改小 / 得看一眼 / 得去查权限 / 是别人动的），合成一个数字
/// 就等于把这些情况都说成"没删"。
fn render_gc(outcome: &GcOutcome, days: u64) -> String {
    let mut lines = vec![format!(
        "✓ 已清理 {} 条（释放 {}）",
        outcome.removed.len(),
        format_bytes(outcome.freed_bytes())
    )];
    // 🔴 窗口无效时**不打印**「保留 N 条未满 X 天」那半句：那时 X 是个天文数字，
    // 而这半句会让用户以为自己要等——真实原因在下面那行（要改的是 `--days`）。
    // 这条是本文件测试 `render_gc_says_the_window_was_unusable_instead_of_calling_it_too_young`
    // 当场撞出来的：第一版把它留在上面，输出成了「保留 0 条未满 18446744073709551615 天」。
    if outcome.kept_uncapped == 0 {
        lines[0].push_str(&format!("；保留 {} 条未满 {days} 天", outcome.kept_recent));
    }
    for item in &outcome.removed {
        lines.push(format!("  - {}", item.id));
    }
    // 🔴 「窗口算不出来」单独一行说**它自己的原因**（CLAUDE.md §117：二元判定的"否则"分支
    // 吞掉了第三类值，吞得悄无声息——用户对着「未满 18446744073709551615 天」无从下手）。
    // ⚠️ 这里**不给"最大多少天"**：可表达的天数上限同时受 `chrono::Duration` 与
    // `now - cutoff` 两边约束，印一个静态常量会在某些 now 下不准确。
    if outcome.kept_uncapped > 0 {
        lines.push(format!(
            "⚠ {} 条未清理：`--days {days}` 太大（超出可表达的时间范围），这次一条都没删——把天数改小再跑",
            outcome.kept_uncapped
        ));
    }
    if !outcome.kept_undated.is_empty() {
        lines.push(format!(
            "⚠ {} 条读不出删除时间，已保留（判断不了老不老）：{}",
            outcome.kept_undated.len(),
            outcome.kept_undated.join(", ")
        ));
    }
    // 不是失败（那条记录确实不在回收站了），但也不该沉默——用户需要知道"条数变化不全是
    // gc 干的"，否则下一次对账时这会被当成"gc 多删了一条"。
    if !outcome.gone_elsewhere.is_empty() {
        lines.push(format!(
            "ℹ {} 条在清理时已被别处移走（还原或删除），不算这次删的：{}",
            outcome.gone_elsewhere.len(),
            outcome.gone_elsewhere.join(", ")
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// 解析用的小外壳。`HistoryArgs` 派生的是 `clap::Args`（不是 `Parser`），
    /// `try_parse_from` 来自 `Parser`——所以测试要自己提供一个顶层 `Parser` 再把子命令枚举
    /// 挂上去，形状与 `main.rs` 里 `Command::History(HistoryArgs)` 一致（子命令枚举是同一个，
    /// 不是另写一份平行定义，否则测的就不是真实那条路径了）。
    #[derive(clap::Parser, Debug)]
    struct HistoryCli {
        #[command(subcommand)]
        command: HistoryCommand,
    }

    /// 与 `ui::history_manage::tests::fresh_home` 同一套约定：`std::env::temp_dir()` 下按
    /// pid+序号 拼唯一目录，先 `remove_dir_all` 保证干净（本仓库到目前为止全部测试都用
    /// 这一种手写方式，不引 `tempfile`）。
    fn fresh_home(tag: &str) -> PathBuf {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let home = std::env::temp_dir().join(format!(
            "forge-client-test-cli-history-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        home
    }

    /// 造一条终态记录（字段取 `ui/mod.rs` 测试的 `write_terminal_job` 同一形状）。
    fn write_job(home: &Path, id: &str, status: &str) -> PathBuf {
        let dir = home.join("history").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("meta.json"),
            serde_json::json!({
                "jobId": id,
                "project": "demo",
                "cwd": home.display().to_string(),
                "command": ["echo", "done"],
                "status": status,
                "startedAt": 1788000000000u64,
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(dir.join("build.log"), "done\n").unwrap();
        dir
    }

    fn trash_dir(home: &Path, id: &str) -> PathBuf {
        home.join("history").join(".trash").join(id)
    }

    // ── 参数解析 ───────────────────────────────────────────────────────────────

    /// `gc` 的 `--days` 缺省必须是 7——这是"真删字节"那条命令唯一的护栏，静默落成 0（删光）
    /// 的代价不可逆。反证锚点：显式给值时必须用它，否则这条断言在"恒为 7"的实现下也过（§㊸）。
    #[test]
    fn gc_days_defaults_to_seven_and_honours_an_explicit_value() {
        let default = HistoryCli::try_parse_from(["forge", "gc"]).unwrap();
        match default.command {
            HistoryCommand::Gc { days } => assert_eq!(days, 7, "不传 --days 时必须是 7 天窗口"),
            other => panic!("期望 Gc，实际: {other:?}"),
        }

        let explicit = HistoryCli::try_parse_from(["forge", "gc", "--days", "30"]).unwrap();
        match explicit.command {
            HistoryCommand::Gc { days } => assert_eq!(days, 30, "显式传的值必须被用上"),
            other => panic!("期望 Gc，实际: {other:?}"),
        }
    }

    /// 四个子命令的解析 + `id` 落到正确的字段（不是"语法能过"就够——把 `restore` 的 id
    /// 接成 `rm` 的实现同样能通过一条"解析成功"的断言）。
    #[test]
    fn subcommands_parse_with_their_own_id() {
        match HistoryCli::try_parse_from(["forge", "rm", "job_a"]).unwrap().command {
            HistoryCommand::Rm { id } => assert_eq!(id, "job_a"),
            other => panic!("期望 Rm，实际: {other:?}"),
        }
        match HistoryCli::try_parse_from(["forge", "restore", "job_b"]).unwrap().command {
            HistoryCommand::Restore { id } => assert_eq!(id, "job_b"),
            other => panic!("期望 Restore，实际: {other:?}"),
        }
        assert!(matches!(
            HistoryCli::try_parse_from(["forge", "trash"]).unwrap().command,
            HistoryCommand::Trash
        ));
        // 缺 id 必须被 clap 当场拒掉（本地、零副作用），不是跑到一半才报。
        assert!(HistoryCli::try_parse_from(["forge", "rm"]).is_err());
    }

    // ── 退出码映射 ─────────────────────────────────────────────────────────────

    #[test]
    fn delete_error_exit_codes_match_the_http_status_classes() {
        for err in [
            DeleteJobError::NotFound,
            DeleteJobError::InProgress,
            DeleteJobError::TrashOccupied,
        ] {
            assert_eq!(
                delete_error_exit_code(&err),
                ExitCode::Usage,
                "{err:?} 是「换输入 / 先处理另一条」才能继续的确定性否决（HTTP 那侧 404/409），必须 Usage(2)"
            );
        }
        assert_eq!(delete_error_exit_code(&DeleteJobError::CorruptMeta), ExitCode::Infra);
        assert_eq!(
            delete_error_exit_code(&DeleteJobError::Io("移入回收站失败: x".to_string())),
            ExitCode::Infra
        );
        assert_eq!(restore_error_exit_code(&RestoreJobError::NotFound), ExitCode::Usage);
        assert_eq!(restore_error_exit_code(&RestoreJobError::DestOccupied), ExitCode::Usage);
        assert_eq!(
            restore_error_exit_code(&RestoreJobError::Io("还原失败: x".to_string())),
            ExitCode::Infra
        );
    }

    // ── 端到端（真目录，不 mock）───────────────────────────────────────────────

    /// `rm` → `trash` → `restore` 走一遍真实目录：每一步的**磁盘状态**都要断言，不只看退出码
    /// ——"命令返回 0"和"记录真的进了回收站"是两件事，只看退出码的实现照样能通过。
    #[test]
    fn rm_trash_restore_round_trip_on_real_directories() {
        let home = fresh_home("roundtrip");
        write_job(&home, "job_a", "succeeded");

        assert_eq!(execute(HistoryCommand::Rm { id: "job_a".to_string() }, &home), ExitCode::Success);
        assert!(trash_dir(&home, "job_a").is_dir(), "应该真的进了回收站");
        assert!(!home.join("history").join("job_a").exists(), "原位置不该再有它");
        assert!(
            trash_dir(&home, "job_a").join("deleted_at").is_file(),
            "回收站条目要带删除时间——gc 的判据全靠它"
        );

        let listing = history_manage::list_trash_core(&home);
        assert_eq!(listing.items.len(), 1);
        assert!(listing.bytes > 0, "体积要算出来（展示 + gc 的摘要都用它）");

        assert_eq!(
            execute(HistoryCommand::Restore { id: "job_a".to_string() }, &home),
            ExitCode::Success
        );
        assert!(home.join("history").join("job_a").is_dir(), "应该还原回原位置");
        assert!(!trash_dir(&home, "job_a").exists(), "回收站里不该再留着它");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 进行中的记录拒删 ⇒ `Usage(2)`，且**原目录一个字节都不许动**（拒绝时不能留半个动作）。
    #[test]
    fn rm_rejects_a_running_record_without_touching_it() {
        let home = fresh_home("running");
        write_job(&home, "job_running", "running");
        assert_eq!(
            execute(HistoryCommand::Rm { id: "job_running".to_string() }, &home),
            ExitCode::Usage
        );
        assert!(home.join("history").join("job_running").is_dir(), "拒绝时原目录必须原封不动");
        assert!(!trash_dir(&home, "job_running").exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 不存在的 id（含路径穿越形状）⇒ `Usage(2)`，不是 panic、也不是把别的东西删了。
    #[test]
    fn rm_and_restore_report_usage_for_ids_that_are_not_there() {
        let home = fresh_home("missing");
        for id in ["nope", "../escape", "", "."] {
            assert_eq!(
                execute(HistoryCommand::Rm { id: id.to_string() }, &home),
                ExitCode::Usage,
                "id={id:?} 应该如实报「没有这条记录」"
            );
            assert_eq!(
                execute(HistoryCommand::Restore { id: id.to_string() }, &home),
                ExitCode::Usage,
                "id={id:?} 应该如实报「回收站里没有」"
            );
        }
        // 反证锚点：`../escape` 不能真的在临时目录里造出东西来（这条命令没有任何"创建"路径，
        // 但路径闸失效的表现正是"外面多了一个目录"，值得钉一条）。
        assert!(!home.join("escape").exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    /// `trash` 空列表也是 `Success(0)`——"如实展示"优先，空不是失败（同 `forge status`）。
    #[test]
    fn trash_on_empty_recycle_bin_succeeds() {
        let home = fresh_home("empty");
        assert_eq!(execute(HistoryCommand::Trash, &home), ExitCode::Success);
        // 连 history 目录都不存在时同样不该失败。
        let bare = fresh_home("bare");
        assert_eq!(execute(HistoryCommand::Trash, &bare), ExitCode::Success);
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&bare);
    }

    /// `gc --days 0` 的端到端：能确定删除时间的都真删（磁盘上真的没了），没有删除时间的留下。
    #[test]
    fn gc_zero_days_removes_dated_records_and_keeps_undated_ones() {
        let home = fresh_home("gc0");
        write_job(&home, "job_a", "succeeded");
        write_job(&home, "job_b", "succeeded");
        assert_eq!(execute(HistoryCommand::Rm { id: "job_a".to_string() }, &home), ExitCode::Success);
        assert_eq!(execute(HistoryCommand::Rm { id: "job_b".to_string() }, &home), ExitCode::Success);
        // 把 job_b 的删除时间抹掉（模拟"读不出它老不老"）。
        std::fs::remove_file(trash_dir(&home, "job_b").join("deleted_at")).unwrap();

        assert_eq!(execute(HistoryCommand::Gc { days: 0 }, &home), ExitCode::Success);
        assert!(!trash_dir(&home, "job_a").exists(), "--days 0 时能确定时间的应被真删");
        assert!(trash_dir(&home, "job_b").is_dir(), "读不出删除时间的必须保留");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 🔴 有删不掉的条目时必须退 `Infra(3)`——**不能让"部分成功"看起来像"全清干净了"**。
    ///
    /// 这条钉的是 `gc()` 里 `if outcome.failures.is_empty() { return Success }` 那个分支。
    /// 没有它的话，把那个判断改成"永远返回 Success"在**全部**测试上都是绿的，而真实后果是：
    /// 回收站里某条因权限/占用删不掉时 `forge history gc` 回 0，用户和 CI 据此以为盘腾出来了。
    /// （重建方式：把 `.trash` 设成只读 ⇒ 每条的 `rename` 都拿不到写权限。）
    ///
    /// 🔴 **这条防线只有这一条测试**（mutation 实测：把 `if outcome.failures.is_empty()`
    /// 改成 `if true` ⇒ 全 crate 1001 passed / **1 failed，就是这条**）。
    /// 它是"gc 报成功了但其实没删掉"这件事上**唯一**会响的东西。
    ///
    /// 🔴 **`#[cfg(unix)]` 的理由：这条测试靠 `chmod` 造"删不掉"**（`PermissionsExt::set_mode(0o555)`），
    /// 而这个语义在 Windows 上**不存在**（`std::os::unix::fs::PermissionsExt` 编不出来，
    /// 且只读属性并不阻止删除）⇒ 不 gate 的话 Windows 的 lib 测试目标**编不过**
    /// （`E0433` + `E0599`，2026-09-16 在 winTestHost 上实测，`cargo test -p forge-client --lib
    /// --no-run --target x86_64-pc-windows-msvc`）。**这不是削弱覆盖**：gate 掉的是"Windows 上
    /// 没有可测之物"，不是"这条难以测"。
    /// ⚠️ 代价要写明白（**2026-09-16 reviewer 复核后改准**，原文把它说大了）：
    /// - **CI 上代价为零**：`test-client-windows` 跑的是 **10 组白名单过滤器**
    ///   （`.gitlab-ci.yml` 里 `Invoke-ForgeClientTest` 的调用点），本条**不在任何一组里**
    ///   ⇒ 它本来就不会在 Windows CI 上运行。
    /// - **真实代价只在一个场景**：有人**手动**在 Windows 上跑全量 `lib` 测试时，这条不参与。
    ///   ⚠️ 这仍是相对"修好之后"而言的——**在 gate 之前整个 lib 测试目标编不过**，
    ///   连手动全量跑都跑不了 ⇒ **没有牺牲任何此前存在的能力**。
    /// - 若将来要在 Windows 上覆盖这条性质，需要**另一套造"删不掉"的机制**（占用 / 拒绝权限；
    ///   只读属性并不阻止删除），**不是把这里改成 `cfg(windows)` 就有的**。
    #[cfg(unix)]
    #[test]
    fn gc_exits_infra_and_keeps_the_entry_when_it_cannot_delete() {
        use std::os::unix::fs::PermissionsExt;

        let home = fresh_home("gc-perm");
        write_job(&home, "job_a", "succeeded");
        assert_eq!(execute(HistoryCommand::Rm { id: "job_a".to_string() }, &home), ExitCode::Success);
        let trash = home.join("history").join(".trash");

        let set_mode = |mode: u32| {
            let mut perms = std::fs::metadata(&trash).unwrap().permissions();
            perms.set_mode(mode);
            std::fs::set_permissions(&trash, perms).unwrap();
        };
        set_mode(0o555);

        // 🔴 正对照：先证明"权限真的拦住了"。**以 root 跑时 chmod 拦不住任何东西**
        //（root 无视权限位），那种情况下本用例会静默给出假绿——与其如此，不如当场说清楚。
        if std::fs::write(trash.join("__probe"), b"x").is_ok() {
            let _ = std::fs::remove_file(trash.join("__probe"));
            set_mode(0o755);
            let _ = std::fs::remove_dir_all(&home);
            eprintln!(
                "⚠ gc_exits_infra_and_keeps_the_entry…: 当前身份无视权限位（多半是 root），\
                 「真删不掉 ⇒ Infra」这一支测不了——跳过，本次不产生结论"
            );
            return;
        }

        assert_eq!(
            execute(HistoryCommand::Gc { days: 0 }, &home),
            ExitCode::Infra,
            "有删不掉的条目时必须如实退 Infra(3)，不能让「部分成功」看起来像「全清干净了」"
        );
        assert!(trash_dir(&home, "job_a").is_dir(), "删不掉的那条必须留在盘上");

        set_mode(0o755); // 收尾：恢复写权限，否则 remove_dir_all 自己也会失败、临时目录残留
        let _ = std::fs::remove_dir_all(&home);
    }

    // ── 纯渲染 ─────────────────────────────────────────────────────────────────

    #[test]
    fn render_trash_distinguishes_missing_from_unparsable_deleted_at() {
        assert_eq!(format_deleted_at(""), "（空）", "空内容不能渲染成空白（会跟「没有这一列」同形）");
        assert_eq!(
            format_deleted_at("not-a-timestamp"),
            "not-a-timestamp",
            "不认识的格式要原样回显——渲染成 `-` 会让一个真问题看起来像一条老记录的常态"
        );
        let formatted = format_deleted_at("2026-09-14T03:04:05+00:00");
        assert!(
            formatted.starts_with("09/1"),
            "能解析的要渲染成本地时间 MM/DD HH:MM，实际: {formatted}"
        );
        assert_eq!(formatted.len(), 11, "含时分（gc 的窗口判据按小时算），实际: {formatted}");
    }

    #[test]
    fn render_trash_says_so_explicitly_when_empty() {
        let listing = TrashListing { items: Vec::new(), bytes: 0 };
        assert_eq!(render_trash(&listing), "（回收站是空的）");
    }

    #[test]
    fn render_gc_reports_the_not_removed_buckets_separately() {
        let outcome = GcOutcome {
            removed: vec![history_manage::GcRemovedItem {
                id: "job_old".to_string(),
                bytes: 2048,
                deleted_at: "2026-01-01T00:00:00+00:00".to_string(),
            }],
            kept_recent: 2,
            kept_uncapped: 0,
            kept_undated: vec!["job_x".to_string()],
            failures: Vec::new(),
            gone_elsewhere: Vec::new(),
        };
        let rendered = render_gc(&outcome, 7);
        assert!(rendered.contains("已清理 1 条"), "{rendered}");
        assert!(rendered.contains("2.0 KiB"), "释放体积要给人读的量级: {rendered}");
        assert!(rendered.contains("保留 2 条未满 7 天"), "{rendered}");
        assert!(rendered.contains("job_x"), "读不出时间的条目必须列出来，不能只留一个数字: {rendered}");
        // 没触发的那两个桶不该在输出里出现（否则用户会去找一件没发生的事）。
        assert!(!rendered.contains("--days 7` 太大"), "{rendered}");
        assert!(!rendered.contains("已被别处移走"), "{rendered}");
    }

    /// 🔴 「窗口算不出来」必须**说成它自己的原因**，不能写成"未满 N 天"——后者会让用户
    /// 以为自己要等，而实际要改的是 `--days`（§117：二元判定的"否则"分支吞掉第三类值）。
    /// ⚠️ 第一版就是错的：`render_gc` 把 `kept_recent` 那半句原样留着，输出成了
    /// 「保留 0 条未满 18446744073709551615 天」——**是本条断言当场撞出来的**。
    #[test]
    fn render_gc_says_the_window_was_unusable_instead_of_calling_it_too_young() {
        let outcome = GcOutcome {
            removed: Vec::new(),
            kept_recent: 0,
            kept_uncapped: 3,
            kept_undated: Vec::new(),
            failures: Vec::new(),
            gone_elsewhere: Vec::new(),
        };
        let rendered = render_gc(&outcome, u64::MAX);
        assert!(rendered.contains("3 条未清理"), "{rendered}");
        assert!(rendered.contains("把天数改小再跑"), "要给下一步动作: {rendered}");
        // 反证锚点：不能把这类条目说成"未满 N 天"。
        assert!(!rendered.contains("未满 18446744073709551615 天"), "{rendered}");
    }

    /// 清理时被别处移走的那一批：**不是失败**（退出码仍是 0），但也必须说出来——
    /// 沉默会让下一次对账把它读成"gc 多删了一条"。
    #[test]
    fn render_gc_mentions_entries_that_were_moved_away_concurrently() {
        let outcome = GcOutcome {
            removed: Vec::new(),
            kept_recent: 0,
            kept_uncapped: 0,
            kept_undated: Vec::new(),
            failures: Vec::new(),
            gone_elsewhere: vec!["job_restored".to_string()],
        };
        let rendered = render_gc(&outcome, 7);
        assert!(rendered.contains("已被别处移走"), "{rendered}");
        assert!(rendered.contains("job_restored"), "要列出是哪几条: {rendered}");
    }
}
