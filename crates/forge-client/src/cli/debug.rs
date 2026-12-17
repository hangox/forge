//! `forge debug` 子命令组——本机调试（docs/client/02「调试与可观测」）与远程求助会话
//! （docs/design/36）**共用一个子命令组**，按下这条命令的人是谁来分：
//!
//! | 子命令 | 谁在跑 | 碰不碰本机 daemon |
//! |---|---|---|
//! | `state` | 本机用户 | 走 IPC，但**不拉起**它（见该函数的文档） |
//! | `network` | 本机用户 | 不走 IPC——直接探测，专治 LNP 那类"表面指标全正常" |
//! | `connect` | **求助方** | 走 IPC，且**会自动拉起** daemon（会话必须活在 daemon 里） |
//! | `info` / `exec` | **协助方** | **完全不走 IPC**——它们连的是对方那台机器 |
//!
//! - `state`：`debug-state` IPC 的人读封装，`--json` 输出原始结构供测试脚本断言。这一片
//!   文件监听/job 生命周期都还没做，`watches`/`jobs` 字段恒为空、`proxy` 恒是禁用状态——
//!   如实展示"当前没有可观测的数据"，不是拿假数据把这条命令的输出撑得看起来像功能已经完整。
//! - `network`：**不走 daemon、不走 IPC 的直接同步诊断**——探测本机到 manager/relay 的
//!   TCP 可达性并归因，专治 macOS 本地网络隐私策略（LNP）那种"所有表面指标都正常"的故障。
//!
//! 🔴 **协助方那两条的退出码是独立约定**（design/36 §10：远端退出码原样透传、超时 124、
//! forge 自己没跑通 125、本地 Ctrl+C 130），**装不进 [`ExitCode`]**——所以本文件里只有
//! `run` 返回的是 [`CommandExit`] 而不是 `ExitCode`。改这个签名之前先读那个类型的文档。

use std::time::Duration;

use clap::{Args, Subcommand};

use crate::api::ManagerClient;
use crate::config::ProjectConfig;
use crate::daemon::client::{connect_and_send, ensure_running_and_connect};
use crate::daemon::protocol::{Request, RequestEnvelope, err_response};
use crate::daemon::server::send_and_receive;
use crate::daemon::socket_path;
use crate::debug_session::code::PairCode;
use crate::debug_session::executor;
use crate::debug_session::frame::InfoPayload;
use crate::debug_session::host;
use crate::debug_session::joiner::{self, JoinConfig};
use crate::debug_session::text as debug_text;
use crate::network::diagnostics::{DiagnosisStatus, diagnose_current_project, render_diagnosis};

use super::output::OutputFormat;
use super::{CommandExit, ExitCode};

#[derive(Args, Debug)]
pub struct DebugArgs {
    #[command(subcommand)]
    pub command: DebugCommand,
}

#[derive(Subcommand, Debug)]
pub enum DebugCommand {
    /// daemon 内部状态快照
    State(StateArgs),
    /// 诊断本机到 manager/relay 的连通性——macOS 本地网络权限问题排查用
    Network(NetworkArgs),
    /// 发起一次远程求助（把配对码私聊给同事，他那边用 `forge debug info/exec`）
    Connect(ConnectArgs),
    /// 协助方：看一眼对方机器的概况（拿到求助文本后先跑这条）
    Info(InfoArgs),
    /// 协助方：在对方机器上执行一条命令（`--` 之后整体是一条命令）
    Exec(ExecArgs),
}

/// `forge debug connect [--ttl 1h]`（design/36 §9.5）。
///
/// **新增子命令而不是给 `forge debug` 加一个 `--connect` 标志**：`forge debug` 是一个子命令组
/// （`state`/`network`），加标志会让"`forge debug --connect` 和 `forge debug state` 是不是
/// 一个东西"变成一个要读文档才知道的问题。
#[derive(Args, Debug)]
pub struct ConnectArgs {
    /// 求助时长（如 `30m`、`2h`、`90s`；纯数字 = 秒）。默认 1 小时，范围 5 分钟 ~ 24 小时
    #[arg(long, value_parser = parse_ttl, default_value = "1h")]
    pub ttl: Duration,
    /// 一句话说明**哪里不对**（例：`--symptom "构建卡在 syncing 不动"`）。可选。
    ///
    /// 🔴 **为什么这个参数值得存在**：真机实测（2026-09-16，两轮）—— 对面的 AI 只拿到
    /// "怎么连"时会**完全不动手**（0 条命令），它反问"对方没说坏在哪"；补一句人话开场
    /// 之后才开始执行。这一句话就是给它一个**诊断起点**。
    ///
    /// ⚠️ **填得好不好不是这条命令要解决的问题**（不校验、不强制）：先补上"完全没有这个
    /// 位置"这个更基础的缺口。也不做交互式追问 —— 这条命令的输出是要**整段复制给同事**的，
    /// 多一道"回车跳过"既不省事，AI 与脚本场景也没法回答。
    #[arg(long)]
    pub symptom: Option<String>,
}

/// `forge debug info <码> [--manager <地址>] [--json]`（design/36 §10）。
#[derive(Args, Debug)]
pub struct InfoArgs {
    /// 求助文本里那串配对码
    pub code: String,
    /// manager 地址。**只有第一次必须带**——首次加入成功后本机会存下它，之后自动读
    #[arg(long)]
    pub manager: Option<String>,
    /// 输出原始 JSON（供助手/脚本消费），不是人读格式
    #[arg(long)]
    pub json: bool,
}

/// `forge debug exec <码> [--manager <地址>] [--timeout 60s] -- <命令…>`（design/36 §10）。
#[derive(Args, Debug)]
pub struct ExecArgs {
    /// 求助文本里那串配对码
    pub code: String,
    /// manager 地址。**只有第一次必须带**（同 `info`）
    #[arg(long)]
    pub manager: Option<String>,
    /// 单条命令的超时（如 `60s`、`5m`；纯数字 = 秒）。远端会在 600 秒处钳住
    #[arg(long, value_parser = parse_ttl, default_value = "60s")]
    pub timeout: Duration,
    /// 🔴 **`--` 之后的全部参数按空格拼成一条命令**（§10）。`last = true` 让 clap 只从
    /// `--` 之后取值——这正是求助文本里那句 `-- '<命令>'` 的形状：命令整体用单引号包住，
    /// 所以本机 shell **不会**替它做词分割，管道和重定向都在对方机器上执行。
    ///
    /// ⚠️ **不用 `trailing_var_arg`**：那个允许省略 `--`，于是 `forge debug exec <码> ls -l`
    /// 里的 `-l` 会被 clap 当成 exec 自己的选项去解析（今天只是报错，将来加一个 `-l` 就是
    /// 静默改语义）。`last = true` 把这条边界交给命令行本身，不靠"用户记得加 `--`"。
    #[arg(last = true, required = true)]
    pub command: Vec<String>,
}

/// 解析 `--ttl`。**只认三种后缀 + 纯秒数**：多一种写法就多一种没人测的分支，
/// 而写错的表现是"求助时长变成别的值"（用户不会立刻发现，因为时长是 1 小时后才生效的）。
fn parse_ttl(raw: &str) -> Result<Duration, String> {
    let raw = raw.trim();
    let (digits, unit_seconds) = match raw.as_bytes().last() {
        Some(b's') => (&raw[..raw.len() - 1], 1u64),
        Some(b'm') => (&raw[..raw.len() - 1], 60),
        Some(b'h') => (&raw[..raw.len() - 1], 3600),
        _ => (raw, 1),
    };
    let value: u64 = digits
        .trim()
        .parse()
        .map_err(|_| format!("`{raw}` 不是合法的时长（例：30m、2h、90s，或纯秒数）"))?;
    if value == 0 {
        return Err("求助时长不能为 0".to_owned());
    }
    Ok(Duration::from_secs(value * unit_seconds))
}

#[derive(Args, Debug)]
pub struct StateArgs {
    /// 输出原始 JSON（供测试脚本断言），不是人读格式
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct NetworkArgs {
    /// 输出原始 JSON（供测试脚本断言/插件消费），不是人读格式
    #[arg(long)]
    pub json: bool,
}

pub async fn run(args: DebugArgs, output: Option<OutputFormat>) -> CommandExit {
    match args.command {
        DebugCommand::State(sub) => state(sub).await.into(),
        DebugCommand::Network(sub) => network(sub).await.into(),
        DebugCommand::Connect(sub) => connect(sub).await.into(),
        // 🔴 这两条**不走 `.into()`**：`exec` 的退出码是远端那个（§10），装不进 `ExitCode`。
        //
        // 🔴 **判据（改这一族命令的人必经这里，所以写在这两行旁边而不是在 helper 的 doc 里）**：
        // `--output` 是**全局** flag，任何子命令都能解析到它，但它只对**输出的是 forge 自己
        // 产出的结构化数据、且有 human/json 两种形态**的命令有意义（`jobs` / `logs` / `pull` /
        // `inspect` / `cancel` / `attach` / `report` / `run` —— `main.rs:175-193` 把 `output`
        // 交给的就是这一族）。**协助方这两条不在这一族**：`info` 的格式开关是 `--json`、
        // `exec` 的输出**就是**远端命令的 stdout/stderr ⇒ 它们收到 `--output` 必须**响亮拒绝**，
        // 绝不能"收下来但不看"（那是"说了但说错了"，§㉞）。
        // **新增不消费 `output` 的子命令时，这条就是它要过的那道闸**：把 `output` 交给一个
        // 会拒绝它的入口（见 `reject_unsupported_output`）。
        // ⚠️ **"签名里不接它"不构成豁免** —— `--output` 是**全局** flag，clap **无条件解析它**，
        // 不接只是让那个值被**静默丢掉**：`state` / `network` 现在正是这个状态
        // （`run()` 里 `state(sub).await.into()`，没把 `output` 传下去）⇒ 它们和协助方那两条
        // 是**同一个病**，只是还没修（不在本轮范围，不要把它们当"做对了"的样例）。
        // ⚠️ **唯一允许忽略它的情形是「两种取值下产物逐字相同」**：`capabilities` 就是
        // （`capabilities.rs:11-12`：它没有 human 形态，一个对象就是一行 ⇒ json 与 ndjson 等价）。
        // **判据是"忽略之后产物会不会不同"，不是"签名里有没有接它"。**
        // 守卫：`协助方两条都拒绝无效的输出格式而不是静默忽略` —— 两条命令**各自**都有
        // 判别力（见那条用例的 doc 里记的 MUT-EXEC / MUT-INFO 两次读数）。
        DebugCommand::Info(sub) => info(sub, output).await,
        DebugCommand::Exec(sub) => exec(sub, output).await,
    }
}

/// 协助方两条命令的退出码（§10）。**与 `ExitCode` 无关**——它们要被原样交给进程。
mod assist_exit {
    /// forge 自身没跑通：码不对、连不上 manager、会话已结束、本地存不下记录……
    /// 与 `exec` 的 125 是**同一个语义**，所以 `info` 也用这个值：两条命令在"为什么没跑通"
    /// 上给同一个数，助手不需要记两套。
    pub const FORGE_FAILURE: i32 = 125;
}

/// **为什么两条协助方命令都不消费 `--output`、都要拒绝它**（判据与"谁该过这道闸"写在
/// `run()` 的 `DebugCommand::Info` / `Exec` 那两行旁边 —— 那里才是改这一族命令的人必经的落点）。
///
/// `--output` 是**全局** flag（`global = true`，每个命令都能解析到它），而这一族的格式
/// 各有各的开关：`info` 用 `--json`，`exec` 的输出**就是**远端命令的 stdout/stderr
/// （§10 原样透传）。静默忽略的后果是**用户以为自己拿到了结构化输出**，而且他不会发现
/// —— `exec` 的输出本来就叫"随便什么字符串"（§㊽：接受一个无效参数而不响）。
///
/// 参照物是 `--json`：它放到 `exec` 上时 clap 当场报错退出 2 —— 这里对齐那个可见性。
/// **两条命令走同一个函数**：形态一致比各自"合理"重要，否则下一个人又得判断哪个是标准。
///
/// 返回 `Some(退出结论)` = 已经拒绝并打过字，调用方直接返回它。
fn reject_unsupported_output(
    cmd: &str,
    hint: &str,
    output: Option<OutputFormat>,
) -> Option<CommandExit> {
    output.is_some().then(|| {
        eprintln!("✕ `forge debug {cmd}` 不支持 `--output`：{hint}");
        ExitCode::Usage.into()
    })
}

/// 症状**填了、但没进求助文本** —— 自检用这一个函数判定（`connect` 里两处文案由它决定走哪一条）。
///
/// 这条链路上有两个地方会把它**静默**吞掉：① 旧 daemon 不认识这个字段（`Request` 没有
/// `deny_unknown_fields` ⇒ 直接忽略）；② 复用了一场已经在跑的会话（那份文本是原来生成的）。
/// 两种情况下"发起成功"与"症状带上了"长得一模一样，而用户会以为同事能看到"坏在哪"
/// —— 那正是这个功能要解决的问题本身（§㊽：错了但什么都不响）。
///
/// 🔴 **抽成函数是为了让"自检与 `text::help_text` 对同一输入的规整一致"这件事可单测。**
/// 现在两边都是 `trim` + "空则视为没填"，但那是**碰巧一致**、不是由构造保证（§109）：
/// 谁改了其中一层，另一层不会响。下面的用例把这个一致性钉住。
///
/// 🔴 **锚在 `SYMPTOM_HEADER` 上、不锚裸的症状串**：裸串可能**本来就出现在模板正文里**
/// （用户填的任何一句话都可能与模板重合，例如"你可以在对方机器上执行命令"）⇒
/// `contains` 恒真 ⇒ **自检永远不报警**，而"不报警"与"一切正常"完全同形。
/// 症状块标题只会由症状块产生，除非填的内容自己就带那个标题（那种输入不值得为它让路）。
///
/// ⚠️ 顺带一个副作用（好的那种）：锚在标题上之后，"纯空白等于没填"这条**由这个函数自己**
/// 保证 —— 若谁把 `.filter(|s| !s.is_empty())` 删掉，`Some("  ")` 会去找空串标题而报警，
/// 用例当场红。锚裸串时删掉它反而不会红（`contains("")` 恒真），那时这条性质是靠
/// **模板里的缩进空格**在兜（§109：靠一个为别的目的存在的东西）。
fn symptom_missing_from_help_text(symptom: Option<&str>, help_text: &str) -> bool {
    let Some(s) = symptom.map(str::trim).filter(|s| !s.is_empty()) else {
        // 没填（不传 `--symptom`、传空串、传纯空白）⇒ 没有"该进却没进"这回事。
        return false;
    };
    !help_text.contains(&format!("{}{s}", debug_text::SYMPTOM_HEADER))
}

/// `forge debug connect`：让 daemon 发起求助，然后把对方执行的命令逐条打出来（§9.5）。
///
/// # 它为什么走 daemon 而不是自己起会话
///
/// §9.2/§四："会话由求助方的 daemon 持有"——因为执行器、审计日志、加解密、以及网页那张
/// 界面必须看到**同一份状态**。CLI 自己起一个会话的话，网页上就看不到这次求助，
/// 而"我明明在 CLI 里发起了求助，网页说没有"是最难解释的一类现象。
///
/// # Ctrl+C 是结束求助（横幅里写着）
///
/// 这不是"取消一次命令"，是"结束整场求助"。默认信号处理会把整个进程带走、不告诉 daemon
/// 任何事——于是 manager 那边只能靠 WebSocket 断开去猜原因（会记成别的），而这场求助
/// 还在继续。所以这里显式等 `ctrl_c()`，然后走 IPC 让会话按 `host_ended` 收尾。
async fn connect(args: ConnectArgs) -> ExitCode {
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(err) => {
            eprintln!("✕ 获取当前目录失败: {err:#}");
            return ExitCode::Infra;
        }
    };
    // 早失败：不在工程里时**不必**先拉起 daemon 再等它报错。判据与 daemon 用的是同一个
    // `ProjectConfig::discover`（权威仍在 daemon——它才是发请求的那一方），这里只是为了让
    // 用户拿到一个 `Usage` 与一句指路的话。
    if let Err(err) = ProjectConfig::discover(&cwd) {
        eprintln!("✕ 当前目录不是一个 forge 工程，无法发起求助（求助要在工程目录下运行）：{err:#}");
        return ExitCode::Usage;
    }

    let sock_path = match socket_path() {
        Ok(p) => p,
        Err(err) => {
            eprintln!("✕ {err:#}");
            return ExitCode::Infra;
        }
    };
    // **自动拉起 daemon**：会话必须活在 daemon 里（上面那段），而用户敲这条命令的意图
    // 就是"现在发起求助"——daemon 没在跑时让他先手动 `forge daemon start` 只是多一步。
    let mut stream = match ensure_running_and_connect(&sock_path).await {
        Ok(stream) => stream,
        Err(err) => {
            eprintln!("✕ 连不上（也拉不起）本机 forge 后台服务: {err:#}");
            return ExitCode::Infra;
        }
    };

    let ttl_seconds = args.ttl.as_secs();
    // 空串/纯空白等于没填（用户在命令行里很容易多打一个空格，那不该改变产物）。
    let symptom = args
        .symptom
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let started = match send_and_receive(
        &mut stream,
        &RequestEnvelope::new(Request::DebugSessionStart {
            cwd: cwd.display().to_string(),
            ttl_seconds,
            symptom: symptom.map(str::to_owned),
        }),
    )
    .await
    {
        Ok(value) => value,
        Err(err) => {
            eprintln!("✕ 发起求助失败: {err:#}");
            return ExitCode::Infra;
        }
    };
    if started["ok"] != serde_json::Value::Bool(true) {
        eprintln!("✕ 发起求助失败：{}", started["error"].as_str().unwrap_or("（没有原因）"));
        return ExitCode::Infra;
    }
    let reused = started["reused"] == serde_json::Value::Bool(true);
    let sid = started["session"]["sid"].as_str().unwrap_or_default().to_owned();

    if reused {
        println!("ℹ 本机已经有一次进行中的求助（{sid}），这次是接上它 —— 没有新建会话。");
        let project_dir = started["session"]["projectDir"].as_str().unwrap_or_default();
        if !project_dir.is_empty() && std::path::Path::new(project_dir) != cwd {
            println!("⚠ 那场求助的工程目录是 {project_dir}，不是你当前所在的目录。");
        }
    }
    // 🔴 **症状有没有真的进文本，要在这里验一次**（判定与理由见
    // `symptom_missing_from_help_text` 的 doc —— 那一条链路上有两个地方会把它静默吞掉，
    // 而"吞掉了"和"带上了"在用户眼里完全一样）。
    if symptom_missing_from_help_text(
        symptom,
        started["helpText"].as_str().unwrap_or_default(),
    ) {
        if reused {
            eprintln!(
                "⚠ 这句症状**没有**进那场已有求助的文本（它用的是原来那份）。\
                 要让同事看到它，先结束当前会话（网页上点结束，或 Ctrl+C），再发起一次。"
            );
        } else {
            eprintln!(
                "⚠ 这句症状**没有**进求助文本 —— 多半是本机正在跑的 daemon 比 CLI 旧（它不认识这个字段）。\
                 先执行 `forge daemon stop`，下一条命令会自动拉起与 CLI 同版本的新 daemon，再发起一次。"
            );
        }
    }
    for line in started["riskLines"].as_array().into_iter().flatten() {
        if let Some(text) = line.as_str() {
            println!("⚠ {text}");
        }
    }
    println!();
    // 求助文本原样打出来（用户要整段复制给同事）。**不做任何改写**：它就是
    // `text::help_text` 的产物，网页上显示的是同一份（`text.rs` 文件头写了为什么）。
    print!("{}", started["helpText"].as_str().unwrap_or_default());
    println!();
    println!("（按 Ctrl+C 结束这次求助；对方执行的每一条命令会实时打在这里）");
    println!();

    // ── 轮询事件 + 等 Ctrl+C ────────────────────────────────────────────────
    let mut cursor_seq: u64 = 0;
    let mut cursor_sid = sid.clone();
    // 每条命令打印到哪一档了（`seq` → 已打印的最深一档）。**幂等**：每轮重扫全表，
    // 只打印"比上一次更深"的那一档。这样无论命令何时开始/结束、轮询间隔多大，
    // 都不会重复打印、也不会漏掉一档（见 `print_commands`）。
    let mut printed: std::collections::HashMap<u64, PrintedCommand> = std::collections::HashMap::new();

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                println!();
                println!("⏹ 结束求助……");
                let _ = send_and_receive(&mut stream, &RequestEnvelope::new(Request::DebugSessionEnd)).await;
                // 只等一小会儿：`ending` 这条帧要由会话循环发出去（§7.2），但用户按了
                // Ctrl+C 之后等的是"停下来"，不是"确认对端知道了"。
                for _ in 0..6 {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    if let Ok(status) = poll_status(&mut stream, cursor_seq).await
                        && phase_of(&status) == Some("ended".to_owned())
                    {
                        break;
                    }
                }
                println!("✓ 已结束求助。");
                return ExitCode::Success;
            }
            _ = tokio::time::sleep(Duration::from_millis(POLL_INTERVAL_MS)) => {
                let status = match poll_status(&mut stream, cursor_seq).await {
                    Ok(status) => status,
                    Err(err) => {
                        // 连不上 daemon 时**不退出**：会话还在跑（daemon 可能只是重启了），
                        // 退出会让用户以为求助结束了，而对方还在往这台机器上发命令。
                        eprintln!("⚠ 读取求助状态失败（会话本身不受影响）: {err:#}");
                        continue;
                    }
                };
                if status["view"].is_null() {
                    // 没有会话：daemon 重启过（会话随之结束）或会话已经被别人结束了。
                    println!("✓ 求助已经结束（本机当前没有求助会话）。");
                    return ExitCode::Success;
                }
                let view = &status["view"];
                let this_sid = view["session"]["sid"].as_str().unwrap_or_default().to_owned();
                if this_sid != cursor_sid {
                    // 会话换了（别人在这台机器上又发起了一次）。**必须说一句**：
                    // 不说的话，新的 `seq` 从 1 起，而我们的游标停在上一场的几十 ——
                    // 现象是"界面不动了"，而根因是"换了一场"。
                    println!("ℹ 会话已换成 {this_sid}（上一场是 {cursor_sid}）——继续跟踪新的这一场。");
                    cursor_sid = this_sid;
                    cursor_seq = 0;
                    printed.clear();
                }
                if status["gap"] == serde_json::Value::Bool(true) {
                    // 事件缓冲滚过了我们的游标：**如实说**，然后按命令表重建（那份是全量）。
                    eprintln!("⚠ 事件流落后了，下面这段是按命令列表补齐的（可能少了中间的提示）。");
                    printed.clear();
                }
                print_events(&status["events"]);
                cursor_seq = view["session"]["seq"].as_u64().unwrap_or(cursor_seq);
                print_commands(view["session"]["commands"].as_array(), &mut printed);

                let phase = phase_of(&status).unwrap_or_default();
                if phase == "ended" {
                    let reason = view["session"]["endReason"].as_str().unwrap_or("");
                    println!();
                    println!("✓ {}", debug_text::end_reason_sentence(reason));
                    let audit = view["session"]["auditPath"].as_str().unwrap_or("");
                    if !audit.is_empty() {
                        println!("  审计日志：{audit}");
                    }
                    return ExitCode::Success;
                }
            }
        }
    }
}

/// 协助方两条命令的失败出口与它们的公共前置（§10）。
///
/// # 为什么这两条命令**不走 daemon**
///
/// 求助方那侧之所以必须走 daemon（`connect` 的注释），是因为**会话**、事件流、网页视图
/// 必须是同一份状态。协助方这里没有这个约束：它连的是**对端机器**，本机不留任何状态
/// （只有一份 `joinerToken` 缓存，见 `join_store`）。所以这两条是**普通的短连接命令**，
/// 不碰 IPC、不拉起 daemon —— 也正因为如此，它们**不要求终端环境**，助手的命令执行
/// 工具可以直接调用（§10 第一句就是这一条）。
///
/// # 退出码（§10 独立约定）
///
/// 成功 0；forge 自己没跑通 125（码不对、连不上 manager、会话已结束、本地存不下记录……）；
/// `exec` 另外还有**远端退出码原样透传**、超时 124、本地 Ctrl+C 130 —— 那些由
/// `joiner::ExecReport::local_exit_code()` 算好，这里只负责把它交给进程。
async fn info(args: InfoArgs, output: Option<OutputFormat>) -> CommandExit {
    if let Some(exit) = reject_unsupported_output(
        "info",
        "它的格式开关是 `--json`（同一件事留两种写法，只会让人猜该用哪个）",
        output,
    ) {
        return exit;
    }
    let cfg = match join_config(&args.code, args.manager.as_deref()) {
        Ok(cfg) => cfg,
        Err(err) => return forge_failure(&err),
    };
    match joiner::info(cfg).await {
        Ok(payload) => {
            if args.json {
                match serde_json::to_string(&payload) {
                    Ok(json) => println!("{json}"),
                    Err(err) => {
                        return forge_failure(&anyhow::anyhow!("开场信息序列化失败: {err}"));
                    }
                }
            } else {
                print!("{}", render_info_human(&payload));
            }
            ExitCode::Success.into()
        }
        Err(err) => forge_failure(&err),
    }
}

async fn exec(args: ExecArgs, output: Option<OutputFormat>) -> CommandExit {
    if let Some(exit) = reject_unsupported_output(
        "exec",
        "它的输出是远端命令的 stdout/stderr，按原样透传；\
         要结构化输出请用 `forge debug info <码> --json`",
        output,
    ) {
        return exit;
    }
    let cfg = match join_config(&args.code, args.manager.as_deref()) {
        Ok(cfg) => cfg,
        Err(err) => return forge_failure(&err),
    };

    // 🔴 **本机也钳一次**，而不是把原值发过去让远端钳：远端钳住之后**没有任何东西会告诉
    // 本机**，于是用户以为"我给了 15 分钟"、实际只有 10 分钟——典型的"说了但说错了"（§㉞）。
    // 钳制函数与远端**是同一个**（`host::clamp_timeout_seconds`），不各写一份。
    let requested = args.timeout.as_secs();
    let timeout_seconds = host::clamp_timeout_seconds(u32::try_from(requested).unwrap_or(u32::MAX));
    if u64::from(timeout_seconds) != requested {
        eprintln!(
            "⚠ --timeout {requested}s 超出远端允许的范围，按 {timeout_seconds}s 执行（最长 {} 秒）",
            executor::MAX_TIMEOUT_SECONDS
        );
    }

    // §10：`--` 之后的参数**用空格拼成一条命令**交给对方的登录 shell（管道与重定向都在
    // 那一侧执行，本机 shell 不参与）。
    let command = args.command.join(" ");
    match joiner::exec(cfg, command, timeout_seconds).await {
        Ok(report) => {
            // 结束语走 **stderr**：stdout 是远端命令的输出本身，混一行本地说明进去等于
            // 改助手的输入数据（§10 明写"远端 stdout → 本地 stdout"）。
            eprintln!("[forge debug] {}", exec_trailer(&report));
            CommandExit::Passthrough(report.local_exit_code())
        }
        Err(err) => forge_failure(&err),
    }
}

/// 把命令行给的配对码与 `--manager` 凑成一次连接配置（§10"`--manager` 只需第一次提供"）。
///
/// **两条命令共用**：它们在这一步上的失败模态完全相同（码抄错、第一次没带 `--manager`），
/// 各写一份会长出两套文案（§67：同一个动作的 N 个调用点先看它们一不一样）。
fn join_config(code: &str, manager: Option<&str>) -> anyhow::Result<JoinConfig> {
    let code = PairCode::parse(code).map_err(|err| {
        // 提示里点出 I/L/O/U：字母表是 Crockford Base32，不含这四个字母，
        // 抄成它们**一定是**抄错了 —— 这是抄错时最省事的一条判据。
        anyhow::anyhow!(
            "配对码不正确（{err}）。请对照同事发来的那串码逐字核对，\
             注意力集中在 I/L/O/U 上（它们不在字母表里，抄成这几个字母一定是抄错了）"
        )
    })?;
    JoinConfig::resolve(&code, manager)
}

/// 协助方两条命令共用的失败出口：一句原因 + 125（§10）。
///
/// **只打一句**：这句话会被助手直接读走，而"下一步做什么"本来就写在里面
/// （`join_failure_message` 那一族每句都带"请让同事重新发起求助"之类），再补一段
/// "提示：…"只会让同一件事长出两种说法。
fn forge_failure(err: &anyhow::Error) -> CommandExit {
    eprintln!("✕ {err:#}");
    CommandExit::Passthrough(assist_exit::FORGE_FAILURE)
}

/// §10 要求的那行结束语：`[forge debug] 退出 0 · 耗时 0.4s`（超时、截断时注明）。
fn exec_trailer(report: &joiner::ExecReport) -> String {
    let mut text = format!(
        "退出 {} · {}",
        report.local_exit_code(),
        format_duration_ms(report.duration_ms)
    );
    if report.local_interrupt {
        text.push_str("（本地中断）");
    }
    if report.timed_out {
        text.push_str("（超时）");
    } else if let Some(sig) = report.signal {
        // 超时也会带一个信号（远端是被 TERM 掉的），但那时要说的是"超时"不是"被 15 杀死"
        // ——同一件事说两遍会长出两种说法（§㉞）。
        text.push_str(&format!("（被信号 {sig} 杀死）"));
    }
    if report.truncated {
        text.push_str("（输出已截断）");
    }
    text
}

/// `forge debug info` 的人读输出。
///
/// **字段顺序即阅读顺序**：先"这是哪台机器、什么系统、哪个工程"，再"怎么连上它的"
/// （shell/PATH），最后是"还剩多久"与开场网络诊断 —— 跟着排障时的提问顺序走，
/// 不按结构体字段的字母序。
fn render_info_human(payload: &InfoPayload) -> String {
    let mut out = String::new();
    out.push_str(&format!("对方机器：{}\n", payload.hostname));
    out.push_str(&format!("系统：{}\n", payload.os));
    out.push_str(&format!("forge：{}\n", payload.forge_version));
    out.push_str(&format!("工程目录：{}\n", payload.project_dir));
    out.push_str(&format!("登录 shell：{}\n", payload.shell));
    out.push_str(&format!("PATH：{}\n", payload.path));
    out.push_str(&format!(
        "daemon：pid {}（启动于 {}）\n",
        payload.daemon_pid,
        format_clock(Some(payload.daemon_started_at_ms))
    ));
    out.push_str(&format!(
        "会话到期：{}（还剩 {}）\n",
        format_clock(Some(payload.session_expires_at_ms)),
        format_remaining_ms(payload.session_expires_at_ms, chrono::Local::now().timestamp_millis())
    ));
    out.push_str(&format!("网络诊断：{}\n", payload.network_diagnosis));
    out
}

/// 还剩多久（人能一眼用上的粒度）。
///
/// **已到期要单独说**：负数直接取绝对值会打成"还剩 3 分钟"，而那是本轮最不该出现的
/// 误导 —— 助手的下一步动作（"要不要让同事重新发起"）正好取决于它。
fn format_remaining_ms(expires_at_ms: i64, now_ms: i64) -> String {
    let left = expires_at_ms - now_ms;
    if left <= 0 {
        return "已到期".to_owned();
    }
    let seconds = left / 1000;
    if seconds < 60 {
        format!("{seconds} 秒")
    } else if seconds < 3600 {
        format!("{} 分钟", seconds / 60)
    } else {
        format!("{} 小时 {} 分", seconds / 3600, (seconds % 3600) / 60)
    }
}

/// 轮询间隔。**500 毫秒**：人读的节奏（更快只是多打 IPC 请求），而且一条命令跑完到
/// 屏幕上出现它的结果，最坏多等半秒。
const POLL_INTERVAL_MS: u64 = 500;

async fn poll_status(
    stream: &mut crate::daemon::transport::IpcStream,
    since_seq: u64,
) -> anyhow::Result<serde_json::Value> {
    let value = send_and_receive(
        stream,
        &RequestEnvelope::new(Request::DebugSessionStatus { since_seq }),
    )
    .await?;
    if value["ok"] != serde_json::Value::Bool(true) {
        anyhow::bail!("{}", value["error"].as_str().unwrap_or("daemon 拒绝了这次查询"));
    }
    Ok(value)
}

fn phase_of(status: &serde_json::Value) -> Option<String> {
    status["view"]["session"]["phase"].as_str().map(str::to_owned)
}

/// 事件流里那几档**不属于命令列表**的东西：陌生人尝试、协议层提示。
///
/// ⚠️ **`foreignJoinAttempt` 必须打**：它是"这串码可能已经外泄"的唯一现场（§7.2）。
/// 不打的话，求助方永远不知道有人拿他的码在试——而那正是他最需要立刻决定
/// "要不要结束这次求助"的时刻。
fn print_events(events: &serde_json::Value) {
    for evt in events.as_array().into_iter().flatten() {
        match evt["kind"].as_str() {
            Some("foreignJoinAttempt") => {
                let ip = evt["atMs"].as_i64().unwrap_or_default();
                println!("⚠ 有人拿着这串码在试，但不是已绑定的那位（{ip}）——如果你没有把码发给别人，请立刻按 Ctrl+C 结束求助。");
            }
            Some("notice") => {
                if let Some(message) = evt["message"].as_str() {
                    println!("⚠ {message}");
                }
            }
            _ => {}
        }
    }
}

/// 一条命令已经打印到哪一档（见 `print_commands` 的幂等说明）。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PrintedCommand {
    /// 已经打了"开始"那一行。
    Started,
    /// 已经打了"结束/被拒"那一行。
    Finished,
}

/// 把命令列表里**新出现的**那一档打出来。
///
/// 🔴 **幂等**：调用方每轮都传全表，这里按 `seq` 记住"打到哪一档了"，只打更深的那一档。
/// 这样"命令开始 → 命令结束"这两件事无论落在同一个轮询间隔里还是跨两个间隔，
/// 输出都一样——不幂等的写法（比如"只处理 seq 大于上一次的"）会**整条漏掉**那些
/// 在同一个间隔里开始并结束的命令，而它们恰恰是最常见的（`ls`、`df` 都在这类里）。
///
/// 格式（§9.5）：`▶ 15:02:11  route -n get …  → 退出 0 · 0.2s`。
/// 分成两行是在跑的命令**必须可见**（§9.5 那行是合并写法，只适合"跑得很快"的命令——
/// 一条 `sleep 60` 用合并写法会在屏幕上消失一分钟）。
fn print_commands(commands: Option<&Vec<serde_json::Value>>, printed: &mut std::collections::HashMap<u64, PrintedCommand>) {
    for cmd in commands.into_iter().flatten() {
        let Some(seq) = cmd["seq"].as_u64() else {
            continue;
        };
        let command = cmd["command"].as_str().unwrap_or_default();
        let at = format_clock(cmd["startedAtMs"].as_i64());
        let rejected = cmd["rejected"].as_str();
        let exit_code = cmd["exitCode"].as_i64();
        let finished = rejected.is_some() || exit_code.is_some();
        let depth = if finished { PrintedCommand::Finished } else { PrintedCommand::Started };
        let already = printed.get(&seq).copied();
        if already >= Some(depth) {
            continue;
        }
        match (already, depth) {
            // 第一次看到：还没跑完 ⇒ 只打命令本身，结果等它出来
            (None, PrintedCommand::Started) => println!("▶ {at}  {command}"),
            // 第一次看到就已经跑完了（轮询间隔内开始并结束）⇒ 两行一起打，
            // 形状与"先看到开始再看到结束"完全一致（顺序、缩进、内容都相同）。
            (None, PrintedCommand::Finished) => {
                println!("▶ {at}  {command}");
                println!("   {}", result_line(cmd, rejected, exit_code));
            }
            // 之前打过"开始"，现在跑完了 ⇒ 补结果那一行
            (Some(PrintedCommand::Started), PrintedCommand::Finished) => {
                println!("   {}", result_line(cmd, rejected, exit_code));
            }
            _ => {}
        }
        printed.insert(seq, depth);
    }
}

fn result_line(cmd: &serde_json::Value, rejected: Option<&str>, exit_code: Option<i64>) -> String {
    if let Some(why) = rejected {
        return format!("→ 没跑起来：{why}");
    }
    let code = exit_code.unwrap_or_default();
    let mut extra = String::new();
    if cmd["timedOut"] == serde_json::Value::Bool(true) {
        extra.push_str("（超时）");
    }
    if cmd["truncated"] == serde_json::Value::Bool(true) {
        extra.push_str("（输出已截断）");
    }
    if cmd["cancelled"] == serde_json::Value::Bool(true) {
        extra.push_str("（被取消）");
    }
    let duration = cmd["durationMs"].as_u64().unwrap_or_default();
    format!("→ 退出 {code}{extra} · {}", format_duration_ms(duration))
}

fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        let seconds = ms / 1000;
        format!("{}m{}s", seconds / 60, seconds % 60)
    }
}

/// 毫秒时间戳 → 本地 `HH:MM:SS`。与界面上的时间一致（都是本地时区）。
fn format_clock(at_ms: Option<i64>) -> String {
    use chrono::TimeZone;
    let Some(at_ms) = at_ms else {
        return "--:--:--".to_owned();
    };
    chrono::Local
        .timestamp_millis_opt(at_ms)
        .single()
        .map(|t| t.format("%H:%M:%S").to_string())
        .unwrap_or_else(|| "--:--:--".to_owned())
}

/// **不自动拉起**——理由跟 `daemon status` 相同：这是只读诊断命令，daemon 没在跑时"没有
/// 可观测的数据"本身就是一个诚实、有效的诊断结果，不该为了凑输出而先拉起一个全新实例
/// （拉起的新实例也不会有任何历史 watch 状态，凑出来的输出反而是误导性的"看起来正常"）。
async fn state(args: StateArgs) -> ExitCode {
    let sock_path = match socket_path() {
        Ok(p) => p,
        Err(err) => {
            eprintln!("✕ {err:#}");
            return ExitCode::Infra;
        }
    };
    match connect_and_send(&sock_path, Request::DebugState).await {
        Ok(resp) => {
            if args.json {
                println!("{resp}");
            } else {
                render_human(&resp);
            }
            ExitCode::Success
        }
        Err(_) => {
            if args.json {
                // 🔴 **用 `protocol::err_response` 而不是就地手写这个字面量**（2026-09-12）：
                // 这里是 CLI **代替 daemon** 发同一个 IPC 信封——上面成功那一支更是把
                // daemon 的响应 `println!("{resp}")` **原样透传**。⇒ 它与 `protocol.rs` 的
                // 响应构造是**同一份契约**，形状必须由同一个构造点保证（§㊽：靠约定 → 由构造）。
                // ⚠️ 别把它和 `ui/mod.rs` 的 `failure_body()` 合并——那是**另一份契约**
                // （消费者是浏览器/插件，不是 CLI 自己）。
                println!("{}", err_response("daemon 未运行"));
            } else {
                println!("○ daemon 未运行，没有可观测的状态");
            }
            ExitCode::Success
        }
    }
}

/// `forge debug network`——**跟 `forge report` 同一条前置：需要一个配了 token 的工程目录**
/// （探测目标来自 manager 下发的 relay 列表，公网对照目标是 manager 自己的 base URL，两者都
/// 随工程走）。token/manager 地址的解析调 [`ProjectConfig::token_and_manager_url`]——跟
/// `forge report` 是**同一个方法**，不是照抄一遍那两行（§67）。
///
/// **不需要 daemon 在跑**：这条命令自己直接发 HTTP/TCP，不走 `connect_and_send`/socket 那一套
/// ——LNP 恰恰会在"daemon/非交互身份"下发作，要求先起 daemon 才肯诊断等于把它自己最该覆盖的
/// 场景排除掉。
///
/// **退出码**：跑出了结论（哪怕结论是"全部可达"）和"本平台不支持"都是 `Success`——后者不是
/// 错误，是诚实的"这里没有可观测的数据"（见 `network::diagnostics` 模块头第 2 点）。只有
/// **诊断本该能跑却没跑成**才落 `Infra`：脚本据此区分"测过了"与"这次没测成"，不会把一次没跑成
/// 的诊断读成绿灯。
async fn network(args: NetworkArgs) -> ExitCode {
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(err) => {
            eprintln!("✕ 获取当前目录失败: {err:#}");
            return ExitCode::Infra;
        }
    };
    // 工程不在 → 与"工程在但没配 token"是两回事，分别给话，不合并成一句（后者交给
    // `token_and_manager_url` 里 `token()`/`require_manager_url()` 的既有文案）。
    let project = ProjectConfig::discover(&cwd).ok();
    let Some(project_cfg) = project.as_ref().map(|(_, cfg)| cfg) else {
        eprintln!("✕ 当前目录不在一个 forge 工程内——`forge debug network` 的探测目标（relay 列表）由 manager 下发，需要工程配置里的 token 和 manager 地址，请在工程根目录下运行");
        return ExitCode::Usage;
    };
    let (token, manager_url) = match project_cfg.token_and_manager_url() {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("✕ {err:#}");
            return ExitCode::Usage;
        }
    };

    let mgr = ManagerClient::new(manager_url);
    // 先绑定再取引用：`render_diagnosis` 的报告借用了这个结论（见它的文档注释）。
    let outcome = diagnose_current_project(&mgr, &token).await;
    let report = render_diagnosis(&outcome);

    if args.json {
        // 🔴 **信封的构造点不在本文件**：`DiagnosisReport::to_json`（`network::diagnostics`）。
        // 2026-09-15 本机观察台加了 `POST /api/jobs/{id}/network-diagnosis`，它返回的是
        // **同一个信封**——两处各写一遍 `json!({status, message, diagnosis})` 就会靠"约定一致"
        // 而不是"由构造保证"，而那正是本仓库 2026-09-12 在 `failure_body` 上当场撞到过的那一类
        // （§67：同一个动作的 N 个调用点，先让它们形态一致）。原来这里的 `json_envelope` /
        // `status_str` 两个私有函数已整体搬过去。
        println!("{}", report.to_json());
    } else {
        // 人读模式只打这一句：`message` 本身就是结论 + 下一步动作（`SuspectedLnp` 那条会带上
        // 指向 iroh-relay-deploy skill 的指引），不再另加一句"提示"——同一件事说两遍会长出
        // 两种说法（§67/§㉞）。
        println!("{}", report.message);
    }

    match report.status {
        DiagnosisStatus::Ok | DiagnosisStatus::Unsupported => ExitCode::Success,
        // 本该能跑却没跑成（拉 network parameters 失败被拒、没有可探的目标…）——**不是** Success：
        // 否则脚本无法把"这次没测成"与"测了、没问题"分开，而这正是本仓库反复记过的形态
        // （§108：缺席时分不清"条件不成立"与"探针没跑"）。失败原因已经打印在上面那句 message 里。
        DiagnosisStatus::Failed => ExitCode::Infra,
    }
}

/// `debug state` 的人读输出（本文件的 `--json` 信封收在 `network::diagnostics::to_json`，
/// 见下）。
fn render_human(resp: &serde_json::Value) {
    let watch_count = resp["watches"].as_array().map(|a| a.len()).unwrap_or(0);
    let job_count = resp["jobs"].as_array().map(|a| a.len()).unwrap_or(0);
    let proxy_enabled = resp["proxy"]["enabled"].as_bool().unwrap_or(false);
    println!("watches: {watch_count} 个工程");
    println!("jobs: {job_count} 个活跃 job");
    println!(
        "proxy: {}",
        if proxy_enabled { "enabled" } else { "disabled" }
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::debug_session::code::{generate_secret_key, generate_sid};
    use forge_proto::network_diag::Diagnosis;

    /// 参数解析测试用的最小入口：`DebugArgs` 自己 derive 的是 `clap::Args`，而 `try_parse_from`
    /// 挂在 `clap::Parser` 上（`main.rs` 的 `Cli` 是进程级的，本文件的单测够不着）。这里只声明
    /// 结构，不复制任何解析逻辑——clap 的 derive 保证它与 `Cli::Debug(DebugArgs)` 那条路径同构。
    #[derive(clap::Parser)]
    struct TestCli {
        #[command(subcommand)]
        command: DebugCommand,
    }

    /// 【任务本体】`--json` 的参数解析：`forge debug network [--json]` 两种情况都要能解析出来，
    /// 且 `--json` 只影响输出形态、不改语义。
    #[test]
    fn network_args_parse_with_and_without_json() {
        let plain = <TestCli as clap::Parser>::try_parse_from(["forge", "network"]).expect("forge debug network 应该能解析");
        match plain.command {
            DebugCommand::Network(args) => assert!(!args.json, "默认是人读模式"),
            DebugCommand::State(_) => panic!("不该解析成 state"),
            DebugCommand::Connect(_) => panic!("不该解析成 connect"),
            DebugCommand::Info(_) => panic!("不该解析成 info"),
            DebugCommand::Exec(_) => panic!("不该解析成 exec"),
        }

        let json = <TestCli as clap::Parser>::try_parse_from(["forge", "network", "--json"]).expect("--json 应该能解析");
        match json.command {
            DebugCommand::Network(args) => assert!(args.json),
            DebugCommand::State(_) => panic!("不该解析成 state"),
            DebugCommand::Connect(_) => panic!("不该解析成 connect"),
            DebugCommand::Info(_) => panic!("不该解析成 info"),
            DebugCommand::Exec(_) => panic!("不该解析成 exec"),
        }

        // 既有子命令没被这次改动影响。
        assert!(matches!(
            <TestCli as clap::Parser>::try_parse_from(["forge", "state"]).unwrap().command,
            DebugCommand::State(_)
        ));
    }

    /// 【任务本体】`--json` 信封的三态形状：`status` 三值互不相同、`message` 永远非空、
    /// `diagnosis` 只在真的跑出结论时才是对象。**`unsupported` 必须与 `failed` 分得开**——
    /// 这是这条命令最不能让调用方混淆的一对。
    ///
    /// ⚠️ 被测函数已搬到 `network::diagnostics`（`DiagnosisReport::to_json`），因为本机观察台的
    /// 诊断端点返回的是**同一个信封**。**断言一字未改**——它们钉的是这份契约本身，不是它住在
    /// 哪个文件里。
    #[test]
    fn json_envelope_distinguishes_unsupported_from_failed_and_from_ok() {
        let suspected_outcome = Ok(Some(Diagnosis::SuspectedLnp { failed_relays: vec!["r1".to_string()] }));
        let unsupported_outcome: anyhow::Result<Option<Diagnosis>> = Ok(None);
        let failed_outcome: anyhow::Result<Option<Diagnosis>> = Err(anyhow::anyhow!("拉 network parameters 失败"));
        let ok = render_diagnosis(&suspected_outcome);
        let unsupported = render_diagnosis(&unsupported_outcome);
        let failed = render_diagnosis(&failed_outcome);

        let envelopes = [ok.to_json(), unsupported.to_json(), failed.to_json()];
        let statuses: Vec<&str> = envelopes.iter().map(|e| e["status"].as_str().unwrap()).collect();
        assert_eq!(statuses, ["ok", "unsupported", "failed"]);

        for envelope in &envelopes {
            assert!(envelope["message"].as_str().is_some_and(|m| !m.is_empty()), "每一态都要有一句非空说明: {envelope}");
            assert!(envelope.get("diagnosis").is_some(), "字段永远在场（不适用/失败时是 null），消费方不必处理「键不存在」: {envelope}");
        }

        assert_eq!(envelopes[0]["diagnosis"]["kind"], serde_json::json!("SuspectedLnp"), "跑出结论时给结构化结果");
        assert_eq!(envelopes[1]["diagnosis"], serde_json::Value::Null, "不适用时不能凭空造一个结论");
        assert_eq!(envelopes[2]["diagnosis"], serde_json::Value::Null);
    }

    /// `--ttl` 的解析：三种后缀 + 纯秒数，**其余一律报错**（多认一种写法就多一种没人测的分支，
    /// 而写错的后果是"求助时长变成别的值"——1 小时后才生效，用户不会立刻发现）。
    ///
    /// mutation 自检：把后缀单位改成 1（`m`/`h` 都当秒），三条断言同时红。
    #[test]
    fn ttl_只认三种后缀加纯秒数() {
        assert_eq!(parse_ttl("90s").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_ttl("30m").unwrap(), Duration::from_secs(1800));
        assert_eq!(parse_ttl("2h").unwrap(), Duration::from_secs(7200));
        // 纯数字 = 秒（与 `--timeout` 那类参数的直觉一致）
        assert_eq!(parse_ttl("600").unwrap(), Duration::from_secs(600));
        // 空白容忍（参数常从别处粘贴过来）
        assert_eq!(parse_ttl(" 1h ").unwrap(), Duration::from_secs(3600));

        // 认不出的写法必须报错，而不是"当成 0 秒"或"当成 1 秒"
        for bad in ["", "h", "abc", "1d", "-5s", "1.5h", "0s", "0"] {
            assert!(parse_ttl(bad).is_err(), "{bad:?} 被接受了");
        }
    }

    /// 默认时长必须是 1 小时（§六）。**少写一个 `default_value` 会让 `--ttl` 的默认变成
    /// "clap 的 MissingRequiredArgument"**，也就是这条命令每次都得带 `--ttl`。
    #[test]
    fn connect_的默认时长是一小时() {
        let cli = <TestCli as clap::Parser>::try_parse_from(["forge", "connect"]).expect("forge debug connect 应该能不带 --ttl 解析");
        match cli.command {
            DebugCommand::Connect(args) => assert_eq!(args.ttl, Duration::from_secs(3600)),
            other => panic!("不该解析成别的：{other:?}"),
        }
        let cli = <TestCli as clap::Parser>::try_parse_from(["forge", "connect", "--ttl", "30m"]).expect("--ttl 应该能解析");
        match cli.command {
            DebugCommand::Connect(args) => assert_eq!(args.ttl, Duration::from_secs(1800)),
            other => panic!("不该解析成别的：{other:?}"),
        }
    }

    /// `DiagnosisStatus::as_str` 三值两两不同——用集合大小断言，比手写三对 `assert_ne!` 不容易漏。
    #[test]
    fn status_strings_are_mutually_distinct() {
        let unique: std::collections::HashSet<&str> = [DiagnosisStatus::Ok, DiagnosisStatus::Unsupported, DiagnosisStatus::Failed]
            .into_iter()
            .map(DiagnosisStatus::as_str)
            .collect();
        assert_eq!(unique.len(), 3, "三态必须映射到三个不同的字符串，否则调用方分不开它们");
    }

    // ───────────────────────── 协助方：`info` / `exec`（§10）─────────────────────────

    fn parse_exec(argv: &[&str]) -> ExecArgs {
        match <TestCli as clap::Parser>::try_parse_from(argv).unwrap_or_else(|err| panic!("{argv:?} 应该能解析：{err}")).command {
            DebugCommand::Exec(args) => args,
            other => panic!("不该解析成别的：{other:?}"),
        }
    }

    /// 🔴 **`--` 之后的整体是一条命令**（§10）。这是这两条子命令里唯一一个"参数怎么切"的问题，
    /// 而它切错的表现是**在对方机器上执行了另一条命令**——不是报错。
    ///
    /// mutation 自检：把 `#[arg(last = true, …)]` 去掉（换成普通 `trailing_var_arg`），
    /// 下面那条"不带 `--` 必须报错"红、且 `-l` 会被当成 exec 自己的选项。
    #[test]
    fn exec_的_dashdash_之后整体是一条命令() {
        // 引号包住的整条（求助文本里的形状）：本机 shell 已经替它去掉了引号，
        // 所以这里收到的就是**一个** argv 元素，原样交给对方。
        let args = parse_exec(&["forge", "exec", "7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB", "--", "ls -l | wc -l"]);
        assert_eq!(args.command, vec!["ls -l | wc -l".to_owned()]);
        assert_eq!(args.command.join(" "), "ls -l | wc -l", "整条命令必须原样，不能被本机拆开");

        // 分开写的多个参数：按空格拼回去，结果与上面**逐字相同**
        let spread = parse_exec(&["forge", "exec", "7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB", "--", "ls", "-l"]);
        assert_eq!(spread.command.join(" "), "ls -l");

        // 命令自己带 `-l` 这类"看起来像选项"的东西时，依然不会被 clap 吃掉
        let hyphen = parse_exec(&["forge", "exec", "7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB", "--", "grep", "-rn", "--color", "x"]);
        assert_eq!(hyphen.command.join(" "), "grep -rn --color x");

        // 🔴 **不带 `--` 必须报错**，而不是猜哪一段是命令：`last = true` 把这条边界交给
        // 命令行本身。放任它的话，`forge debug exec <码> ls -l` 里的 `-l` 会被 exec 的
        // 选项解析器拿走（今天只是报错，将来一旦加一个 `-l` 就是**静默改语义**）。
        assert!(
            <TestCli as clap::Parser>::try_parse_from(["forge", "exec", "7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB", "ls", "-l"]).is_err(),
            "没有 `--` 时必须报错，不能猜"
        );
        // `--` 之后什么都没有 = 没有命令，同样要报错（不是"执行一条空命令"）
        assert!(
            <TestCli as clap::Parser>::try_parse_from(["forge", "exec", "7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB", "--"]).is_err(),
            "`--` 之后必须至少有一条命令"
        );
    }

    /// `exec` 的 `--timeout` 与 `--manager`：默认 60 秒（§10 的原话"默认超时 60 秒"）。
    #[test]
    fn exec_的默认超时是_60_秒且_manager_可选() {
        let args = parse_exec(&["forge", "exec", "7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB", "--", "true"]);
        assert_eq!(args.timeout, Duration::from_secs(60), "§10：默认超时 60 秒");
        assert!(args.manager.is_none(), "第一次以外的调用不带 --manager");

        let args = parse_exec(&[
            "forge", "exec", "7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB",
            "--timeout", "5m",
            "--manager", "https://forge.example.com",
            "--", "true",
        ]);
        assert_eq!(args.timeout, Duration::from_secs(300));
        assert_eq!(args.manager.as_deref(), Some("https://forge.example.com"));
    }

    /// `info` 的参数：`--manager` 可选、`--json` 只改输出形态。
    #[test]
    fn info_的参数解析() {
        let args = match <TestCli as clap::Parser>::try_parse_from(["forge", "info", "7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB"]).unwrap().command {
            DebugCommand::Info(args) => args,
            other => panic!("不该解析成别的：{other:?}"),
        };
        assert_eq!(args.code, "7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB");
        assert!(!args.json);
        assert!(args.manager.is_none());

        let with_json = match <TestCli as clap::Parser>::try_parse_from(["forge", "info", "7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB", "--json"]).unwrap().command {
            DebugCommand::Info(args) => args,
            other => panic!("不该解析成别的：{other:?}"),
        };
        assert!(with_json.json);
    }

    /// `join_config` 的失败那一支。**写不成 `unwrap_err()`**：`JoinConfig` 刻意没有
    /// `Debug`（它带着一次性的配对码），而 `unwrap_err` 要求 `Ok` 那一侧可打印。
    fn join_err(code: &str, manager: Option<&str>) -> anyhow::Error {
        match join_config(code, manager) {
            Ok(_) => panic!("这一步本该失败"),
            Err(err) => err,
        }
    }

    /// 🔴 **坏码的正确提示是"去看 I/L/O/U"**（那四个字母不在字母表里），不是 clap 式的
    /// "参数不合法"。
    ///
    /// 这条能拦住一个很自然的笨实现：直接 `PairCode::parse(...)?` 把 `CodeError` 冒泡出去，
    /// 于是用户看到的是一句他没法照着做的技术描述。
    ///
    /// ⚠️ **它只测坏码**——好码那一支会去读本机的加入记录（`~/.forge/debug-joins/`），
    /// 那让断言取决于这台机器上跑没跑过 e2e，**不能当判据**。坏码在 `PairCode::parse`
    /// 就返回了，碰不到磁盘。
    ///
    /// ⚠️ 测试名刻意不带那四个大写字母（`non_snake_case`）。
    #[test]
    fn 抄错的码要给出四个易混字母的指引() {
        // 末位从 B 抄成 I：I 不在 Crockford 字母表里
        let err = join_err("7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQI", None);
        let text = format!("{err:#}");
        for letter in ["I", "L", "O", "U"] {
            assert!(text.contains(letter), "提示里没点出 {letter}：{text}");
        }
        assert!(text.contains("逐字核对"), "要告诉用户下一步做什么：{text}");

        // 形状完全不对的输入同样给这句话，而不是 clap 的"参数不合法"
        let err = join_err("不是码", None);
        assert!(format!("{err:#}").contains("配对码不正确"), "{}", format!("{err:#}"));
    }

    /// `exec` 的结束语：§10 那句 `[forge debug] 退出 0 · 耗时 0.4s`，超时/截断时注明。
    ///
    /// **每个数字都要能在这一行里读到**——助手据此判断"这条命令是不是失败了"，
    /// 少打一个后缀（比如超时不注明）会让它把 124 读成"命令自己返回了 124"。
    #[test]
    fn exec_结束语按第十节注明超时与截断() {
        let base = joiner::ExecReport {
            exit_code: 0,
            signal: None,
            timed_out: false,
            truncated: false,
            duration_ms: 400,
            local_interrupt: false,
        };
        let text = exec_trailer(&base);
        assert_eq!(text, "退出 0 · 400ms", "正常结束就是这两个数");

        // 远端非零：**原样打出来**，不换成人话（§10 那张表的第一行）
        assert!(exec_trailer(&joiner::ExecReport { exit_code: 7, ..base.clone() }).starts_with("退出 7 · "));

        // 超时 → 124，且注明（否则读者会以为命令自己返回了 124）
        let timed_out = joiner::ExecReport { exit_code: 143, signal: Some(15), timed_out: true, ..base.clone() };
        let text = exec_trailer(&timed_out);
        assert!(text.starts_with("退出 124 · "), "{text}");
        assert!(text.contains("（超时）"), "{text}");
        // ⚠️ 超时**不要**再补一句"被信号 15 杀死"：同一件事说两遍会长出两种说法（§㉞）
        assert!(!text.contains("信号"), "超时时只说超时：{text}");

        // 被信号杀死（非超时）→ 128+n，并说明是哪个信号
        let killed = joiner::ExecReport { exit_code: 137, signal: Some(9), ..base.clone() };
        let text = exec_trailer(&killed);
        assert!(text.contains("退出 137"), "{text}");
        assert!(text.contains("信号 9"), "{text}");

        // 本地 Ctrl+C → 130，与"远端被取消"分得开
        let interrupted = joiner::ExecReport { exit_code: 0, local_interrupt: true, ..base.clone() };
        let text = exec_trailer(&interrupted);
        assert!(text.contains("退出 130"), "{text}");
        assert!(text.contains("本地中断"), "{text}");

        // 截断只提示、不改退出码（§10 那张表里没有这一档）
        let truncated = joiner::ExecReport { exit_code: 0, truncated: true, ..base.clone() };
        let text = exec_trailer(&truncated);
        assert!(text.starts_with("退出 0 · "), "{text}");
        assert!(text.contains("截断"), "{text}");
    }

    /// 🔴 **"还剩多久"里，已到期必须单独说**：负数取绝对值会打成"还剩 3 分钟"，
    /// 而助手下一步动作（要不要让同事重新发起）正好取决于它——§㉞ 的"说了但说错了"。
    #[test]
    fn 会话剩余时间的四档() {
        assert_eq!(format_remaining_ms(1_000_000, 1_000_000), "已到期", "正好到期就是已到期");
        assert_eq!(format_remaining_ms(999_000, 1_000_000), "已到期", "已经过去也要说已到期，不能说还剩 1 秒");
        assert_eq!(format_remaining_ms(1_030_000, 1_000_000), "30 秒");
        assert_eq!(format_remaining_ms(1_000_000 + 59_000, 1_000_000), "59 秒");
        assert_eq!(format_remaining_ms(1_000_000 + 60_000, 1_000_000), "1 分钟");
        assert_eq!(format_remaining_ms(1_000_000 + 59 * 60_000, 1_000_000), "59 分钟");
        assert_eq!(format_remaining_ms(1_000_000 + 3_600_000, 1_000_000), "1 小时 0 分");
        assert_eq!(format_remaining_ms(1_000_000 + 3_600_000 + 25 * 60_000, 1_000_000), "1 小时 25 分");
    }

    /// `info` 的人读输出：**每个字段都要出现**（少打一个字段的表现是"助手以为对方那台
    /// 机器没有这个信息"，而不是报错）。判据写成"每个值都在输出里"，不是"里面有这几行字"。
    #[test]
    fn info_人读输出不漏字段() {
        let payload = InfoPayload {
            hostname: "dev-workstation-01".to_owned(),
            os: "Darwin 25.6.0".to_owned(),
            forge_version: "0.19.0".to_owned(),
            project_dir: "/Users/x/proj".to_owned(),
            shell: "/bin/zsh".to_owned(),
            path: "/usr/bin:/bin".to_owned(),
            daemon_pid: 4242,
            daemon_started_at_ms: 1_700_000_000_000,
            // 用一个**很远的未来**，这样"还剩"那一档与 now 无关，断言不会随时钟漂移。
            session_expires_at_ms: 4_000_000_000_000,
            network_diagnosis: "全部可达".to_owned(),
        };
        let text = render_info_human(&payload);
        for needle in [
            "dev-workstation-01",
            "Darwin 25.6.0",
            "0.19.0",
            "/Users/x/proj",
            "/bin/zsh",
            "/usr/bin:/bin",
            "4242",
            "全部可达",
        ] {
            assert!(text.contains(needle), "输出里没有 {needle}：\n{text}");
        }
        assert!(text.contains("还剩"), "要给出会话剩余时间：\n{text}");
        assert_eq!(text.lines().count(), 9, "字段数变了就要回头核这一条：\n{text}");
    }

    /// 协助方两条命令的"forge 自身失败"是**同一个数**（125）。
    ///
    /// mutation 自检：把 `assist_exit::FORGE_FAILURE` 改成 1，这条红——而只断言
    /// "它是非 0"的写法拦不住（§㊸：更笨的实现也能通过）。判据是 §10 那张表里那一格的字面值。
    #[test]
    fn 协助方的自身失败是_125() {
        assert_eq!(assist_exit::FORGE_FAILURE, 125);
        // 它**不能**落到 `ExitCode` 里任何一个值上——那会把它说成另一种结果
        for code in [ExitCode::Success, ExitCode::RemoteFailure, ExitCode::Usage, ExitCode::Infra, ExitCode::NotReady, ExitCode::Canceled] {
            assert_ne!(
                code.as_i32(),
                assist_exit::FORGE_FAILURE,
                "{code:?} 与 125 撞了：协助方的失败码必须是独立的一档（§10）"
            );
        }
    }

    /// 125 与 `ExitCode` 的每一档都不撞——以及**它确实经由 `CommandExit` 交给进程**，
    /// 不是被谁悄悄换成 `ExitCode::Infra`。
    #[test]
    fn 协助方的失败码经由_commandexit_原样交给进程() {
        assert_eq!(CommandExit::Passthrough(assist_exit::FORGE_FAILURE).as_i32(), 125);
        // 透传不做任何映射：远端给什么就是什么（§10 的第一行）
        for n in [0, 1, 2, 3, 4, 6, 126, 127, 137, 255] {
            assert_eq!(CommandExit::Passthrough(n).as_i32(), n, "{n} 被改写了");
        }
        // 反过来：语义化那一支仍然照旧
        assert_eq!(CommandExit::from(ExitCode::Usage).as_i32(), 2);
    }

    /// 🔴 **协助方两条命令都要对无效的输出格式响亮拒绝，不能静默忽略**（§㊽）。
    ///
    /// `--output` 是**全局** flag（`global = true`），而这一族的格式各有各的开关：`info`
    /// 用 `--json`，`exec` 的输出**就是**远端命令的 stdout/stderr。静默忽略的后果是**用户
    /// 以为自己拿到了结构化输出**，而且他不会发现 —— `exec` 的输出本来就叫"随便什么字符串"。
    ///
    /// 判据落在**退出码 2 而不是 125**：125 意味着它已经走到 `join_config()` 那一步了，
    /// 而那正是"把 `output` 收下来但没看它"那个笨实现会给出的数 ⇒ 这条测试区分的不是
    /// "有没有报错"，是"**拒绝发生在碰网络之前**"。
    ///
    /// **两条命令放在同一条测试里**（而不是各写一份）：它们共用
    /// `reject_unsupported_output`，形态统一比各自"合理"重要 —— 否则下一个人又要判断哪个是标准。
    ///
    /// 🔴 **两次 mutation 的读数**（`881df87c` 当初只验了 info 那一侧；复核指出这个缺口是
    /// "下一个改 `exec` 那侧的人不会有东西响"。2026-09-16 补齐实测，两次都以
    /// `cargo test -p forge-client --lib -- cli::debug::tests::协助方两条都拒绝无效的输出格式而不是静默忽略`
    /// 复跑，日志里都有 `Compiling forge-client` ⇒ 退出码这次是证据，不是缓存命中）：
    ///
    /// ```text
    /// MUT-EXEC   把 exec 的守卫换成 `let _ = output;`（收下来但不看它）
    ///            ⇒ 0 passed / 1 failed，红在 **exec 那条 assert**
    ///              （exec + Json 没被拒绝（退出码 125 …））；info 那两条先过了 ✅
    /// MUT-INFO   同样处理 info
    ///            ⇒ 0 passed / 1 failed，红在 **info 那条 assert**
    ///              （info + Json 没被拒绝（退出码 125 …））                        ✅
    /// ```
    ///
    /// ⇒ **两侧各自都有判别力、互不依赖**——这正是补这次 mutation 的理由：如果只有 info
    /// 那侧抓得住，那么删掉 exec 守卫时红的会是 info 那条，**那种红不构成对 exec 的证据**
    /// （§107 的假红：红在别的断言上）。
    ///
    /// ⚠️ **诚实边界**：两次都只走到 `Json` 那一轮就中止了（`for` 循环在第一次 assert
    /// 失败处中断），所以"`Ndjson` 那两格也被独立验过"这句话**没有**读数撑着 ——
    /// 它靠的是"两侧共用同一条守卫、只看 `output.is_some()`"，而不是靠这两次 mutation。
    #[tokio::test]
    async fn 协助方两条都拒绝无效的输出格式而不是静默忽略() {
        let code = PairCode::new(&generate_sid(), generate_secret_key()).expect("构造测试码失败");
        // 两个取值都挡 —— 不是"只挡 json"。
        for fmt in [OutputFormat::Json, OutputFormat::Ndjson] {
            let info_args = InfoArgs {
                code: code.format(),
                manager: None,
                json: false,
            };
            let got = info(info_args, Some(fmt)).await.as_i32();
            assert_eq!(
                got, 2,
                "info + {fmt:?} 没被拒绝（退出码 {got} —— 125 说明它已经走到连网那一步了）"
            );

            let exec_args = ExecArgs {
                code: code.format(),
                manager: None,
                timeout: Duration::from_secs(60),
                command: vec!["true".to_owned()],
            };
            let got = exec(exec_args, Some(fmt)).await.as_i32();
            assert_eq!(
                got, 2,
                "exec + {fmt:?} 没被拒绝（退出码 {got} —— 125 说明它已经走到连网那一步了）"
            );
        }
    }

    /// `--symptom` 是 `connect` **自己的**选项（写在 `--` 之前，与 `exec` 那条命令无关），
    /// 不带时是 `None`。
    ///
    /// 判据里要紧的是**两种"没填"的形态**：不传 `--symptom` 与传一个空串，在求助文本里
    /// 必须是**同一种产物**（`text::help_text` 那一侧已经把空白收掉了，这里只证明参数能到这）。
    #[test]
    fn connect_的_symptom_参数() {
        let plain = <TestCli as clap::Parser>::try_parse_from(["forge", "connect"])
            .expect("不带 --symptom 要能解析");
        match plain.command {
            DebugCommand::Connect(a) => assert!(a.symptom.is_none(), "不填时应当是 None"),
            _ => panic!("不该解析成别的子命令"),
        }

        let with =
            <TestCli as clap::Parser>::try_parse_from(["forge", "connect", "--symptom", "构建卡住了"])
                .expect("--symptom 要能解析");
        match with.command {
            DebugCommand::Connect(a) => assert_eq!(a.symptom.as_deref(), Some("构建卡住了")),
            _ => panic!("不该解析成别的子命令"),
        }
    }

    /// 🔴 **自检的判定**（`symptom_missing_from_help_text`）—— 它在"该不该报警"这个二元判定上，
    /// 必须和 `text::help_text` 用**同一套**规整（`trim` + 空则视为没填）。
    ///
    /// **为什么单测得到**（复核问过"这不该是集成测试吗"）：真旧 daemon 那种吞法确实只在集成层
    /// —— 但"**这个输入该不该进自检**"是个纯函数性质，不需要假 daemon。
    /// 把它抽出来之后，下面这些边界全部当场可判，而它们在集成层是看不见的。
    ///
    /// ⚠️ **这条用例的两个维度都不是"重新验证下层够不够狠"**（§㊸ 那半）：
    /// ① 规整一致性（`Some("  ")` 与 `Some(" 卡 ")` 两档）—— 探的是**这一层的接线**；
    /// ② 与模板正文重合的输入 —— 探的是**判定锚点的选择**，下层（`help_text`）完全无辜。
    #[test]
    fn 自检只在症状该进却没进时才报警() {
        let filled = debug_text::help_text(
            "dev-workstation-01",
            "CODE-1",
            Duration::from_secs(3600),
            "https://m.example",
            Some("构建卡在 syncing 不动"),
        );
        let plain = debug_text::help_text(
            "dev-workstation-01",
            "CODE-1",
            Duration::from_secs(3600),
            "https://m.example",
            None,
        );
        // 正对照：两份文本确实不同，否则下面「没填不报」那几档可能是因为两者根本一样（§㊸）。
        assert_ne!(filled, plain, "填了与没填的文本必须不同，否则下面几条断言没有判别力");
        assert!(plain.contains("你可以在对方机器上执行命令来排查 forge 问题"));

        // ① 没填的三档：`None` / 空串 / 纯空白 —— **都不该报**（它们与"不填"是同一个产物）。
        //    纯空白那一档尤其要紧：`text` 层不插块，自检也就不该说「没进文本」——
        //    否则会对一个**根本没填**的用户说「多半是 daemon 比 CLI 旧」，把他送去白跑一轮（§㉞）。
        for none in [None, Some(""), Some("  "), Some("\t \n")] {
            assert!(
                !symptom_missing_from_help_text(none, &plain),
                "{none:?} 被当成「填了却没进」，但它是「没填」"
            );
        }

        // ② 填了、且文本里有 ⇒ 不该报；文本里没有 ⇒ 该报。两端空白要能被收掉（与 text 层一致）。
        assert!(!symptom_missing_from_help_text(Some("构建卡在 syncing 不动"), &filled));
        assert!(
            !symptom_missing_from_help_text(Some("  构建卡在 syncing 不动  "), &filled),
            "自检必须和 text 层一样先 trim，否则填了症状的反被判成「没进文本」"
        );
        assert!(
            symptom_missing_from_help_text(Some("构建卡在 syncing 不动"), &plain),
            "文本里没有这句症状时必须报警 —— 这是这条自检存在的理由"
        );

        // ③ 🔴 **锚在症状块标题上、不锚裸症状串**：用户填的那句话完全可能**本来就出现在模板正文里**
        //    （这句就是模板第 3 条命令的开头）。锚裸串的话 `contains` 恒真 ⇒ **两个方向都判错**：
        //    「没插」也报成「插了」⇒ **永远不报警**，而「不报警」与「一切正常」同形。
        //    所以这一档要**两个方向都验**（下面两份文本只差"这一句有没有被插进去"）。
        let overlap = "你可以在对方机器上执行命令";
        let overlap_filled = debug_text::help_text(
            "dev-workstation-01",
            "CODE-1",
            Duration::from_secs(3600),
            "https://m.example",
            Some(overlap),
        );
        assert!(
            symptom_missing_from_help_text(Some(overlap), &plain),
            "症状与模板正文重合时，也要能识别出「没进文本」（锚标题才做得到）"
        );
        assert!(
            !symptom_missing_from_help_text(Some(overlap), &overlap_filled),
            "真的插进去了就不能误报 —— 上面那条与这条合起来才说明锚点选对了"
        );
    }
}
