//! 客户端日志落盘（`forge report` 需求，2026-08-27）。
//!
//! **动机**：`main.rs` 原来只有一层 `EnvFilter::from_default_env()`——没设 `RUST_LOG` 时
//! 什么都不打印，而且什么都不落盘。今天真实发生过一次：一个 job 失败，job 日志 0 字节、
//! runner 日志无错误，`forge logs` 说"还没有输出"，**客户端那一侧发生了什么完全没人知道**
//! （包括那条本该说明原因的 `tracing::warn!`——它一直存在，只是从来没被打印出来过）。
//!
//! **这里只做一件事**：加一层不受 `RUST_LOG` 影响的文件 sink，把全部 tracing 事件（DEBUG
//! 起步）落到 `.forge/logs/<会话>.log`，跟原来那层受 `EnvFilter` 控制的 stdout 输出并存——
//! 用户在终端看到什么完全不变，只是现在这份"完整版"多留了一份在磁盘上。
//!
//! **没有做的事**（有意的范围限定，不是遗漏）：不拦截/tee 进程的 stdout/stderr（`println!`/
//! `eprintln!` 那些用户已经能看到的输出）。那需要在 Unix 上 dup2 重定向 fd 1/2，会牵扯到
//! `register` 的交互式 `prompt()`（读 stdin、写 stdout）之类的场景，风险跟收益不成比例——
//! 今天这个具体 bug（"关键 WARN 没人看见"）根源是 tracing 事件被 `EnvFilter` 吞掉，不是
//! println 内容丢失，这里精确对症下药。`cli/run.rs` 里对几个关键里程碑额外补了
//! `tracing::info!` 镜像，让日志文件里能读出一条连贯的构建叙事，缓解这条限制，但不是
//! 100% 的终端转录。
//!
//! **生命周期，2026-08-27 QA 提前设计评审后改过一次**：
//!
//! - **调用时已经知道 jobId**（`forge pull <jobId>`/`forge logs <jobId>`/显式
//!   `forge cancel <jobId>`/`forge report <jobId>`）：直接以 **追加模式** 打开
//!   `.forge/logs/<jobId>.log`。**这是 QA 挖出的真实缺口的修复**：`forge pull` 经常是隔很久
//!   之后单独起的一个新进程，今天排查差量 bug 时最关键的信息（reason、条目计数）就来自这类
//!   独立调用——旧设计里它只会落进一个跟 jobId 完全无关的 `sess_*.log`，`forge report` 永远
//!   找不到它。现在同一个 jobId 的多次调用天然汇聚到同一个文件，靠文件系统的 append-only
//!   语义，不需要事后合并。
//! - **调用时还不知道 jobId**（`forge run` 提交前、`register`/`jobs`/`status` 等压根没有
//!   jobId 概念的命令）：先在临时名字（`sess_<毫秒时间戳>_<pid>.log`）下开始写；`forge run`
//!   拿到 jobId 后 [`promote_to_job`] 把文件原地改名——Unix 下 `rename` 不影响已经打开的
//!   文件描述符，继续写的是同一个 inode，不丢一行。这里能用"改名"而不是"追加合并"，前提是
//!   **jobId 在 `submit_build` 成功前不存在，因而目标文件此刻必然不存在**——不会有"改名
//!   覆盖掉另一个进程已经写好的内容"这种事，这个前提在 `promote_to_job` 的文档注释里重申。
//!
//! **`invocation_id`**（= 进程级 session id，`sess_<毫秒时间戳>_<pid>`）：无论日志文件叫
//! 什么名字，每个进程都有一个全局唯一的 id，`report::meta` 拿它给自己的结构化诊断记录打标——
//! 一个 job 可能被好几个独立进程先后碰过（先 `forge run`，隔很久再手动 `forge pull`），
//! `forge report` 要把这些进程各自的记录都收进去，而不是"最近一次覆盖前面的"，靠的就是
//! 这个 id 区分"这条记录是哪个进程写的"。
//!
//! **cross-project/cross-job 隔离是这个设计的直接结果，不是额外加的判断**：`.forge/logs/`
//! 本身按工程 root 分（`log_dir()`），同一工程内又按 jobId 分文件——**不存在"从一份合并的
//! 终端历史里事后按 jobId 过滤"这种做法**，那种做法才是 QA 真正担心的东西（做错了不报错，
//! 静默把 A 工程或 A job 的 token/密码混进 B 的报告）。这里从落盘的那一刻起，不同 job/不同
//! 工程的内容物理上就在不同文件里。

use std::fs::OpenOptions;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

/// 预分配运行 id 的环境变量名（docs/client/13 §四 阶段 0.2）。
///
/// **它解决的问题**：`history/pending/<runId>/` 的目录名 = 进程自己的 invocation id，
/// 而 invocation id 在进程启动时才知道 ⇒「本机观察台」的重跑接口在**拉起子进程之前**
/// 没有任何东西可以返回给前端做关联（前端要乐观插入一行并指向它）。由调用方预分配一个
/// id、经这个环境变量交给子进程，目录名在子进程启动前就已确定。
///
/// ⚠️ **这个变量必须只走一跳**：子进程读走之后，它派生的**孙进程**绝不能继承同一个值
/// （钩子里再调一次 `forge` 会撞进同一个 runId 目录，两条事件流交错进同一份
/// `events.ndjson`）。落点是各 spawn 边界的 `env_remove`（`hooks/exec.rs` 对
/// `FORGE_RESULT_DIR`/`FORGE_JOB_ID` 已有同样的先例、`daemon/client.rs` 的 daemon 拉起），
/// **不用 `std::env::remove_var`**：`main()` 是 `#[tokio::main]`，那时运行时线程已经起来了，
/// 进程级环境变量的增删在多线程下不是线程安全的，为一个"只在一跳内有意义"的值引入这种
/// 未定义行为的风险不划算。
pub const INVOCATION_ID_ENV: &str = "FORGE_INVOCATION_ID";

use anyhow::{Context, Result};
use tracing_subscriber::prelude::*;

struct Session {
    path: PathBuf,
    invocation_id: String,
}

static SESSION: OnceLock<Mutex<Session>> = OnceLock::new();

/// `.forge/logs/`：在工程内（`ProjectConfig::discover` 能找到）落工程目录下——跟
/// `.forge/outputs/` 同级，方便随手 `.gitignore`、也方便 `forge report`/`forge logs --client`
/// 按同一套路径规则找回。不在工程内（`register`/`jobs` 等可能在工程之外跑）落
/// `~/.forge/logs/`，两者都拿不到（`$HOME` 也读不出）时退回 cwd 下的 `.forge/logs/`——
/// 好过直接放弃落盘。
fn log_dir() -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    if let Ok((root, _cfg)) = crate::config::ProjectConfig::discover(&cwd) {
        // 写 `.forge/.gitignore` 失败（权限、只读文件系统之类）不应该拦住日志落盘本身，
        // 因此这里跟旧实现一样静默吞掉错误——跟 `cli/pull.rs` 那条会 `.context(...)` 往上
        // 抛的调用点是两种不同的容错策略，不是遗漏了错误处理。
        let _ = crate::config::ensure_forge_gitignore(&root);
        return root.join(".forge").join("logs");
    }
    match crate::config::forge_home() {
        Ok(home) => home.join("logs"),
        Err(_) => cwd.join(".forge").join("logs"),
    }
}

/// `forge report`/`forge logs --client` 定位日志目录用的同一套规则，公开导出，不重新实现
/// 一遍（避免两处判断"工程内还是全局"的逻辑分叉）。
pub fn resolve_log_dir() -> PathBuf {
    log_dir()
}

/// 外部预分配的运行 id 的格式判据：`sess_` + 一至若干个 `[A-Za-z0-9_-]`，总长 ≤ 128。
///
/// 🔴 **这个值是外部输入，而它会被当作目录名**（`history/pending/<它>/`，见
/// `ide/file_sink.rs::current_run_id`）——不校验就等于让 `FORGE_INVOCATION_ID=../../x`
/// 把落盘目录写到 `~/.forge/` 外面去。这里的防线是**结构性的**：允许的字符集里没有 `.`
/// 也没有路径分隔符，`..` 与绝对路径从一开始就构造不出来，不是"过滤掉危险串"。
/// 另外两条同源的理由：目录名会被 `forge report`/`forge logs` 拿去做路径拼接，任何含
/// 分隔符的值都会让那些路径的含义变掉；而控空字符/换行会让日志与 JSON 输出难以阅读。
///
/// 不合法 ⇒ 调用方忽略并自己生成（生成的值天然满足同一格式）。
fn valid_preallocated_id(raw: &str) -> Option<&str> {
    let raw = raw.trim();
    if raw.len() > 128 {
        return None;
    }
    let rest = raw.strip_prefix("sess_")?;
    if rest.is_empty() {
        return None;
    }
    rest.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        .then_some(raw)
}

fn session_id() -> String {
    session_id_from(std::env::var(INVOCATION_ID_ENV).ok().as_deref())
}

/// [`session_id`] 的决策部分——环境变量在这里是**参数**而不是全局状态，于是"预分配值被
/// 采纳 / 被忽略"这两条分支可以直接单测，不需要在测试里改进程环境（那样会跟同进程并行的
/// 其它测试互相污染，`cargo test` 的测试线程是共享一个进程的）。
fn session_id_from(preallocated: Option<&str>) -> String {
    // 调用方（UI server 的重跑）预分配的 id 优先——目录名要在子进程启动前就确定。
    // 不合法就整条忽略（不"尽量修一修"）：一个被改过的值修出来的目录名，会跟调用方
    // 以为的那个名字不一致，而那种不一致在两边都看不出来（§㉟ 那一族）。
    if let Some(raw) = preallocated {
        match valid_preallocated_id(raw) {
            Some(id) => return id.to_string(),
            None => {
                // 响亮一点：这个变量的写入方（UI server）与读取方（本函数）在不同进程里，
                // 静默忽略会让"预分配失效"表现为"重跑返回的 runId 对不上目录名"，
                // 而那种现象与"重跑本身坏了"长得一样。
                eprintln!(
                    "⚠ 忽略非法的 {INVOCATION_ID_ENV}（期望 sess_ 前缀 + 字母数字/下划线/连字符，长度 ≤128）：{raw:?}"
                );
            }
        }
    }
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("sess_{millis}_{}", std::process::id())
}

/// 在 `main()` 最开头调用一次：装 tracing 订阅者（stdout 层行为不变 + 新增文件层全量落盘），
/// 打开这次运行的日志文件。**全局订阅者只能装一次**——第二次调用会 panic，这里靠调用方
/// 自己只调一次保证（`main.rs` 是唯一调用点），不额外加防重入判断。
///
/// `known_job_id`：调用方（`main.rs`）如果从 CLI 参数里已经能确定这次运行属于哪个 job
/// （`forge pull <jobId>`/`forge logs <jobId>`/显式给了 job_id 的 `forge cancel`/
/// `forge report <jobId>`），传进来——直接以追加模式打开 `.forge/logs/<jobId>.log`，
/// 不经过临时名字再改名这一步。`None`（`forge run` 提交前、`register`/`jobs` 等没有 jobId
/// 概念的命令）时退回临时名字，`forge run` 稍后自己调 [`promote_to_job`]。
///
/// `machine`：machine 模式（`--output json|ndjson`，05-CLI与IDE协议.md §四）时，受
/// `RUST_LOG` 控制的终端 fmt 层写到 **stderr** 而不是 stdout——stdout 只留给协议 JSON 行，
/// 任何 tracing 事件（哪怕 `RUST_LOG=debug` 全开）都不允许混进去。**注意这条不依赖是否
/// 设置 `RUST_LOG`**：fmt 层的 destination 是 machine 标志决定的，不是 `EnvFilter` 决定的
/// ——`EnvFilter` 只决定"哪些级别会打印"，不决定"打印到哪"；所以验收必须显式 `RUST_LOG=debug`
/// 跑一遍，否则默认只走 error 级、看不出 stdout 有没有被污染（这正是本次改动要堵的假绿）。
pub fn init(known_job_id: Option<&str>, machine: bool) -> Result<PathBuf> {
    let dir = log_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("创建 {} 失败", dir.display()))?;
    let invocation_id = session_id();
    let path = match known_job_id {
        Some(job_id) => dir.join(format!("{job_id}.log")),
        None => dir.join(format!("{invocation_id}.log")),
    };
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("创建日志文件 {} 失败", path.display()))?;

    // 文件层：本模块存在的唯一理由——DEBUG 起步、**不受 `RUST_LOG` 影响**，终端上一言不发
    // 的 `tracing::warn!`/`info!` 照样进这个文件。`with_ansi(false)`：文件不需要颜色转义码，
    // 那会让事后用 `cat`/`grep` 翻查的人看到一堆 `\x1b[...]` 噪音。`append(true)` 打开的
    // fd——多个独立进程先后写同一个 `<jobId>.log` 时天然是追加，不是"后一个覆盖前一个"。
    let file_layer = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_writer(Mutex::new(file))
        .with_filter(tracing_subscriber::filter::LevelFilter::DEBUG);

    // 终端层：human 模式写 stdout（跟改动前逐字一致）；machine 模式写 stderr（stdout 纯净性）。
    // `EnvFilter::from_default_env()` 在两种模式都一样——它是"哪些级别打印"，跟"打印到哪"正交。
    //
    // 【类型统一的必要】human 与 machine 两个分支的 fmt 层只有 writer 类型不同（`fn() -> Stdout`
    // vs `fn() -> Stderr`）。若在两个分支里各自 `.with(terminal_layer).with(file_layer)`，
    // `file_layer` 的 `Layer<S>` impl 要求 `S` 是某个具体 subscriber 类型，两个分支的
    // terminal layer 类型不同 ⇒ `S` 不同 ⇒ 同一份 `file_layer` 无法同时满足两个 `with` 的
    // 约束（编译器在两个分支里给出互相矛盾的 trait bound）。用 `TerminalWriter` 枚举让两种
    // writer 统一成同一个类型，两个分支合成一条 `.with` 链，问题消失。
    let terminal = if machine { TerminalWriter::Stderr } else { TerminalWriter::Stdout };
    let terminal_layer = tracing_subscriber::fmt::layer()
        .with_writer(terminal)
        .with_filter(tracing_subscriber::EnvFilter::from_default_env());

    tracing_subscriber::registry()
        .with(terminal_layer)
        .with(file_layer)
        .init();

    SESSION.get_or_init(|| Mutex::new(Session { path: path.clone(), invocation_id }));
    Ok(path)
}

/// terminal fmt 层的 writer：machine 模式写 stderr、human 模式写 stdout，但两种都实现同一个
/// `TerminalWriter` 类型——让 `.with_writer` 在两个模式下类型一致（见 `init` 里的说明）。
#[derive(Debug, Clone, Copy)]
enum TerminalWriter {
    Stdout,
    Stderr,
}

impl std::io::Write for TerminalWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            TerminalWriter::Stdout => std::io::stdout().write(buf),
            TerminalWriter::Stderr => std::io::stderr().write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            TerminalWriter::Stdout => std::io::stdout().flush(),
            TerminalWriter::Stderr => std::io::stderr().flush(),
        }
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for TerminalWriter {
    type Writer = TerminalWriter;

    fn make_writer(&'a self) -> Self::Writer {
        *self
    }
}

/// 当前会话的日志文件路径——`init()` 失败或还没调用时返回 `None`（调用方按"这次运行没有
/// 可落盘的日志"处理，不该 panic：日志落盘是可观测性设施，不该反过来阻断命令本身）。
pub fn current_path() -> Option<PathBuf> {
    SESSION.get().map(|s| s.lock().unwrap().path.clone())
}

/// 这个进程的 invocation id（= session id）——`report::meta` 用它给结构化诊断记录打标，
/// 区分"这条记录是哪一次独立调用写的"（同一个 job 可能被好几个进程先后碰过）。
pub fn current_invocation_id() -> Option<String> {
    SESSION.get().map(|s| s.lock().unwrap().invocation_id.clone())
}

/// 构建拿到 jobId 后调用：把当前日志文件（以及配套的 `report::meta` jsonl）原地改名成
/// `<jobId>.*`。
///
/// **能用"改名"而不是"追加合并"的前提**：jobId 是 `submit_build` 成功后manager 才分配的，
/// 在这一刻之前**不可能已经存在**任何名为 `<jobId>.log` 的文件——不存在"改名覆盖掉另一个
/// 进程已经写好的内容"这个场景。这跟 `init(Some(job_id))` 直接追加打开是两条互补的路径：
/// 那条路径处理"调用时已经知道 jobId"，这条处理"运行到一半才第一次知道 jobId"，两者结合
/// 保证同一个 jobId 不管先后被多少个进程碰过，最终都落在同一份文件里。
pub fn promote_to_job(job_id: &str) -> Result<PathBuf> {
    let Some(session) = SESSION.get() else {
        anyhow::bail!("日志会话尚未初始化（clientlog::init 未被调用）");
    };
    let mut guard = session.lock().unwrap();
    let new_path = guard.path.with_file_name(format!("{job_id}.log"));
    if guard.path != new_path {
        std::fs::rename(&guard.path, &new_path).with_context(|| {
            format!(
                "把日志从 {} 改名到 {} 失败",
                guard.path.display(),
                new_path.display()
            )
        })?;
        let old_meta_path = crate::report::meta::meta_path_for_log(&guard.path);
        let new_meta_path = crate::report::meta::meta_path_for_log(&new_path);
        // meta jsonl 可能还没写过（这次运行第一次 flush 还没发生）——不存在就跳过，不能把
        // "这次还没落过盘"当成错误。
        if old_meta_path.exists() {
            std::fs::rename(&old_meta_path, &new_meta_path).with_context(|| {
                format!(
                    "把诊断上下文从 {} 改名到 {} 失败",
                    old_meta_path.display(),
                    new_meta_path.display()
                )
            })?;
        }
        guard.path = new_path.clone();
    }
    Ok(new_path)
}

// `.forge/.gitignore` 的生成逻辑（原来这里的 `ensure_project_gitignore`，只追加 `logs/`）
// 已经在 2026-09-02 跟 `cli/pull.rs::ensure_gitignore` 合并成共享的白名单实现
// `crate::config::ensure_forge_gitignore`——定义和测试都搬到了 `config/project.rs`，
// 这里只剩下面 `log_dir()` 里那一处调用（见上面对该调用的注释）。这也是这个模块曾经
// 唯一一段不依赖全局 tracing 订阅者、可以独立单测的逻辑，搬走之后这个文件不再需要
// `#[cfg(test)] mod tests`。
//
// 2026-09-11（docs/client/13 §四 阶段 0.2）：预分配 run id 的**判定**部分同样是可以独立
// 单测的纯逻辑（`session_id_from` 把环境变量变成了参数），于是测试模块重新出现在本文件里。

#[cfg(test)]
mod tests {
    use super::*;

    /// 合法的预分配 id：原样采纳。断言的是"整串**逐字节**返回"，不是"以 sess_ 开头"——
    /// 后者对"被修剪过/被截断过"的实现同样成立（§㊸：有没有更笨的实现也能过这条）。
    #[test]
    fn preallocated_id_is_adopted_verbatim() {
        for raw in [
            "sess_1788000000000_12345",
            "sess_ui-rerun_1",
            "sess_A",           // 最短合法：前缀 + 一个字符
            "sess_0-_-0",
            " sess_trimmed ",   // 首尾空白是 shell/配置里最常见的脏输入，修剪后合法
        ] {
            assert_eq!(
                session_id_from(Some(raw)),
                raw.trim(),
                "合法值 {raw:?} 必须原样采纳"
            );
        }
    }

    /// 🔴 不接受的值：一律忽略并自己生成（生成的值满足同一格式，且必然不等于原值）。
    /// `../../etc/x` 那条是本条的要害——这个值会被当作 `history/pending/<它>/` 的目录名，
    /// 校验缺失时它会真的把目录写到 `~/.forge/` 外面去（不是理论风险，是路径拼接的必然结果）。
    #[test]
    fn illegal_preallocated_ids_are_ignored_and_regenerated() {
        for raw in [
            "",
            "sess_",                    // 前缀后为空
            "session_1",                // 前缀不对（`sess_` 不是它的子串开头）
            "sess1_2",
            "sess_../../etc/passwd",    // 路径穿越：靠字符集结构挡掉，不靠过滤
            "sess_..%2f..%2fx",
            "sess_a/b",
            "sess_a.b",
            "sess_a\\b",
            "sess_with space",
            "sess_with\nnewline",
            "sess_带中文",
            "sess_$HOME",
        ] {
            let generated = session_id_from(Some(raw));
            assert_ne!(generated, raw, "非法值 {raw:?} 不该被采纳");
            assert!(
                generated.starts_with("sess_") && valid_preallocated_id(&generated).is_some(),
                "自己生成的值必须满足同一格式（拿到 {generated:?}）"
            );
            // 生成的形如 sess_<millis>_<pid>：再喂回去必须被采纳（自洽性——校验规则
            // 与生成规则是同一条，不是两套）。
            assert_eq!(session_id_from(Some(&generated)), generated);
        }
    }

    /// 超长（>128）被拒——它同样会被当成目录名，而多数文件系统的单个路径分量上限是 255；
    /// 拒绝的动机是"外部输入不该决定我们目录名的长度"，不是那点字节数。
    #[test]
    fn over_long_preallocated_id_is_rejected() {
        let long = format!("sess_{}", "a".repeat(124)); // 共 129 字符
        assert!(valid_preallocated_id(&long).is_none());
        let boundary = format!("sess_{}", "a".repeat(123)); // 共 128 字符
        assert_eq!(valid_preallocated_id(&boundary), Some(boundary.as_str()));
    }

    /// 没有预分配值时退回进程内生成的格式（`sess_<millis>_<pid>`）——UI 未参与的那条路径
    /// （用户直接在终端敲 `forge run`）行为不变。⚠️ 只断形状不断具体值：毫秒戳两次调用
    /// 可能落在不同的毫秒上，比较两个生成值会变成一条偶发失败的测试。
    #[test]
    fn absent_preallocated_id_falls_back_to_process_local_id() {
        for preallocated in [None, Some("")] {
            let generated = session_id_from(preallocated);
            let expected_suffix = format!("_{}", std::process::id());
            assert!(
                generated.starts_with("sess_") && generated.ends_with(&expected_suffix),
                "退回值应是 sess_<millis>_<pid>，实际 {generated:?}"
            );
        }
    }
}
