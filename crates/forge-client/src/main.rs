//! forge-client —— CLI + daemon。阶段 0/1/2 的 config、API、同步与 git 基线路径，以及阶段 4 的
//! daemon 生命周期、文件监听和 `sync-now` 已落地；`pull`/`jobs`/`cancel`/`status` 等命令也已实现。
//! 当前仍未落地的是阶段 3 的 Host supervisor/执行计划和依赖代理本体等明确留白，不能把这些留白
//! 外推成整个 client 尚未实现；详见 `docs/design/27-任务执行计划阶段3实现规格.md`。

use clap::{Parser, Subcommand};
use forge_client::cli::attach::{self, AttachArgs};
use forge_client::cli::cancel::{self, CancelArgs};
use forge_client::cli::capabilities;
use forge_client::cli::CommandExit;
use forge_client::cli::daemon::{self, DaemonArgs};
use forge_client::cli::debug::{self, DebugArgs};
use forge_client::cli::history::{self, HistoryArgs};
use forge_client::cli::inspect::{self, InspectArgs};
use forge_client::cli::jobs::{self, JobsArgs};
use forge_client::cli::logs::{self, LogsArgs};
use forge_client::cli::output::OutputFormat;
use forge_client::cli::plugin::{self, PluginArgs};
use forge_client::cli::pull::{self, PullArgs};
use forge_client::cli::report::{self as report_cmd, ReportArgs};
use forge_client::cli::run::{self, RunArgs};
use forge_client::cli::runners::{self, RunnersArgs};
use forge_client::cli::status::{self, StatusArgs};
use forge_client::cli::tool::{self, ToolArgs};
use forge_client::cli::ui::{self, UiArgs};
use forge_client::cli::unknown_word_alternative;
use forge_client::cli::update::{self, PruneArgs, UpdateArgs};
use forge_client::report;

#[derive(Parser)]
// `version` 取 build.rs 注入的 FORGE_VERSION,**不是 CARGO_PKG_VERSION**——后者是
// workspace 里那个从建仓起就没动过的 `0.1.0`,而发布 tag 已经到 v0.7.1。用它会让
// `forge --version` 信心十足地报一个错版本号,比没有版本号更糟(没有时人知道去查,
// 报错时人会信)。理由全文见 `crates/forge-client/build.rs` 的文件头。
#[command(name = "forge", about = "acme-app 远程构建 client", version = env!("FORGE_VERSION"))]
struct Cli {
    /// 机器可读输出：json（单文档）或 ndjson（一行一个协议事件）。缺省 = 人类可读输出。
    #[arg(long, global = true, value_enum)]
    output: Option<OutputFormat>,
    /// 主路径的全局 flag（`--replace`/`--no-pull` 等），归 `forge run` 一家所有。
    /// 远程命令本体是 `run` 子命令的变长参数——顶层没有任何兜底位，未识别词由 clap 本地拒掉。
    #[command(flatten)]
    run: RunArgs,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// 输出 capability 握手（机器面唯一入口，配合 `--output json`）
    Capabilities,
    /// 查询某次构建的当前快照（恢复前先看远端状态）
    Inspect(InspectArgs),
    /// 恢复某次构建的会话（从当前远端状态续跑，不创建新 job）
    Attach(AttachArgs),
    /// 拉取某次构建的产物（docs/client/04「forge pull（定稿）」）
    Pull(Box<PullArgs>),
    /// 我的最近构建列表
    Jobs(JobsArgs),
    /// 查询可用 runner 与 tags（排障与定向测试用）
    Runners(RunnersArgs),
    /// 翻查某次构建的日志（走 manager 代理，不直连 runner）
    Logs(LogsArgs),
    /// 取消构建（缺省 = 本工作目录上一次提交的那一条；找不到就直接报用法错误）
    Cancel(CancelArgs),
    /// 展示本机 forge 状态快照
    Status(StatusArgs),
    /// 管理本机构建历史（rm/restore/gc/trash）——只碰这台机器上的记录目录，
    /// 不动 manager 侧的 job 记录
    History(HistoryArgs),
    /// daemon 生命周期手动管理（run/start/stop/status）
    Daemon(DaemonArgs),
    /// 调试与可观测（state / network），以及远程求助会话（connect 发起、info/exec 协助）
    Debug(DebugArgs),
    /// 上传本机客户端诊断报告（完整日志 + 结构化上下文），供排查者用 `forge logs --client` 查看
    Report(ReportArgs),
    /// 本机构建观察台：确保 daemon 在跑，打印/打开带 token 的页面链接
    /// （辅助入口——主入口是 `forge run` 打印的链接行，见 cli/ui.rs 文件头）。
    Ui(UiArgs),
    /// 自更新：连 manager 检查新发布的 CLI 版本并原子替换自己（design/24 九）
    Update(UpdateArgs),
    /// 回收安装根目录里**已经不会被任何路径解析到**的旧版本二进制（**离线可用**）
    ///
    /// 为什么它不是 `forge update` 的一部分：`forge update` 全程由**旧版本**执行，而且在
    /// "已是最新"这一支上直接返回、一个字节都不回收（`Action::UpToDate` ⇒ `NothingToDo`）
    /// ——攒下旧版本目录的机器恰恰都是这一种。它与 `forge update` 共用同一份删除集计算
    /// （`update::compute_version_gc_plan`），不另扫一遍目录。
    Prune(PruneArgs),
    /// 只读核查当前工程插件状态与配置健康度（`forge plugin list|doctor`，48 号 §4.1）
    Plugin(PluginArgs),
    /// 执行工程已启用插件声明的辅助工具（`forge tool <plugin>:<cmd> [-- <args...>]`，48 号 §4.1）
    Tool(ToolArgs),
    /// 提交一次远程构建：后面所有参数**原样**作为远端命令（不再有任何"掉进来的词"被当成构建）。
    ///
    /// 🔴 **红线的实现处**：这里必须是子命令，而不是顶层 positional 或 `external_subcommand`。
    /// 只要顶层还能接住一个词，"未识别词 = 提交构建"这个洞就原样复活——`trailing_var_arg`
    /// 把参数捕获的职责关在 `run` 这一个动作里，`forge <随机词>` 因此变成 clap 的
    /// "未识别子命令"（本地、零网络），而不是一次远端调用。
    Run {
        #[command(flatten)]
        selection: forge_client::cli::task::TaskOptions,
        #[arg(
            required_unless_present = "task",
            trailing_var_arg = true,
            allow_hyphen_values = true,
            value_name = "<远端命令…>",
            help = "要执行的远端命令与参数，原样透传（例：forge run ./gradlew :main:assembleDebug）"
        )]
        command: Vec<String>,
    },
}

#[tokio::main]
async fn main() {
    let argv: Vec<String> = std::env::args().collect();
    // `try_parse` 而不是 `parse`：parse 直接 exit，来不及在 clap 那段 Usage 之后补一句
    // "那你想敲的其实是哪个命令"。拦截本身**不依赖这段代码**——未识别的子命令由 clap 的
    // 结构直接拒掉（退出码 2、零网络请求），这里只负责把那句提示说清楚。
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            if err.kind() == clap::error::ErrorKind::InvalidSubcommand {
                // 任何未识别子命令都先给这一句：旧语法 `forge <命令> <参数>` 已经退役，
                // 不写出来的话，用户只会看到 clap 的 "unrecognized subcommand"。
                if let Some(word) = argv.get(1) {
                    if word == "--" {
                        // `forge -- <命令>` 是已退役的旧透传写法。把 `--` 当"词"回显
                        // （"没有 `forge --` 这种写法"）读着不通——它有专门的一句。
                        eprintln!("✕ 旧写法 `forge -- <命令>` 已退役——透传现在也走显式入口：forge run -- <命令> [参数…]");
                    } else {
                        eprintln!("✕ 这个版本没有 `forge {word}` 这种写法。");
                    }
                }
                eprintln!("  提交远程构建请显式写 run：forge run <命令> [参数…]");
                eprintln!("  （例：forge run ./gradlew :main:assembleDebug）");
                if let Some(hint) = unknown_word_alternative(&argv) {
                    // 表里的词额外给一条"这个版本里对应的是哪个命令"——白名单现在只剩这点
                    // 修饰作用，不再承担任何拦截职责。
                    eprintln!("  {hint}");
                }
            }
            err.exit();
        }
    };

    // task/hook 的入口必须先于日志、报告、daemon 等副作用。
    // 阶段 2B 起：形态可跑的 task 不再在这里退出，而是把**同一份**有效计划交给下面的 run 链路
    // （`task_effective`）——run 侧不许自己再解析一次，两份结果分叉的表现是"预览说一套、实际跑
    // 另一套"（§90/§66 那一族）。
    let mut task_plan = None;
    if let Some(Command::Run { command, selection }) = &cli.command
        && selection.is_active()
    {
        match forge_client::cli::task::task_entry(&cli.run, command, selection, cli.output).await {
            forge_client::cli::task::TaskEntry::Done(code) => std::process::exit(code.as_i32()),
            forge_client::cli::task::TaskEntry::Proceed(plan) => task_plan = Some(plan),
        }
    }

    // 2026-08-27：`clientlog::init()` 取代原来裸的 `tracing_subscriber::fmt().init()`——
    // stdout 那层行为逐字不变（同一个 `EnvFilter::from_default_env()`），新增一层不受这个
    // filter 影响的文件 sink，把全部 tracing 事件落到 `.forge/logs/`（`forge report` 用）。
    // 落盘本身失败（比如目录不可写）不该阻断命令——只是这次运行不会留下报告用的记录。
    //
    // 【2026-08-30 T5】`machine`：`--output json|ndjson` 时，受 `RUST_LOG` 控制的终端 fmt 层
    // 写到 stderr（stdout 纯净性，见 clientlog.rs 的 `init` 文档），文件层保持全量不变。
    //
    // 【2026-08-27 QA 提前设计评审后加】`known_job_id`：如果这条命令的 CLI 参数里已经带着
    // 明确的 jobId（`forge pull <jobId>`/`forge logs <jobId>`/显式给了 job_id 的
    // `forge cancel`/`forge report <jobId>`），直接以追加模式打开 `.forge/logs/<jobId>.log`
    // ——不是先落到一个跟这个 job 无关的临时文件、事后再想办法合并。这是 QA 挖出的真实缺口
    // 的修复：`forge pull` 经常是隔很久之后单独起的新进程，今天排查差量 bug 时最关键的信息
    // （reason、条目计数）就来自这类独立调用；旧设计里它落进的是一个跟 jobId 完全无关的
    // `sess_*.log`，`forge report` 永远找不到它。`forge run` 提交前还不知道 jobId，走的是
    // `clientlog::promote_to_job` 那条改名路径，两条路径互补，见 `clientlog.rs` 文件头。
    if let Err(err) = forge_client::clientlog::init(known_job_id(&cli.command), cli.output.is_some()) {
        eprintln!("⚠ 客户端日志落盘初始化失败（不影响本次命令本身）: {err:#}");
    }

    // 🔴 `argv` 在这里被 move 进 report::meta::init，所以"用户有没有用 `--`"必须在**这行之前**
    //      算好——放在使用点（下面的 dispatch）会编译失败。不是风格选择，是被借用检查推着走的，
    //      写在这里免得下一个人把这两行的顺序又调回去。
    report::meta::init(subcommand_label(&cli.command), argv);
    populate_common_report_meta(cli.run.force_relay).await;
    report::meta::flush();

    let Cli { output, run, command } = cli;
    // 绝大多数命令给的是语义化的 `ExitCode`，`.into()` 把它们收进同一个出口；**只有
    // `forge debug exec` 不走 `.into()`**——它要原样透传远端退出码（design/36 §10），
    // 而那个值 `ExitCode` 装不下。见 `cli::CommandExit` 的文档注释。
    let exit_code: CommandExit = match command {
        Some(Command::Capabilities) => capabilities::run(output).await.into(),
        Some(Command::Inspect(args)) => inspect::run(args, output).await.into(),
        Some(Command::Attach(mut args)) => {
            args.force_relay = run.force_relay;
            attach::run(args, output).await.into()
        }
        Some(Command::Pull(mut args)) => {
            args.force_relay = run.force_relay;
            pull::run_with_output(*args, output).await.into()
        }
        Some(Command::Jobs(args)) => jobs::run(args, output).await.into(),
        Some(Command::Runners(args)) => runners::run(args, output).await.into(),
        Some(Command::Logs(args)) => logs::run(args, output).await.into(),
        Some(Command::Cancel(args)) => cancel::run(args, output).await.into(),
        Some(Command::Status(args)) => status::run(args).await.into(),
        // 同步函数（只读写本机目录，没有需要 await 的东西）——不为了跟邻居长得一样而把它
        // 包成 async：那样只会让人以为这里有异步 IO，而它会阻塞当前线程。
        Some(Command::History(args)) => history::run(args).into(),
        Some(Command::Daemon(args)) => daemon::run(args).await.into(),
        Some(Command::Debug(args)) => debug::run(args, output).await,
        Some(Command::Report(args)) => report_cmd::run(args, output).await.into(),
        Some(Command::Ui(args)) => ui::run(args).await.into(),
        Some(Command::Update(args)) => update::run(args).await.into(),
        // 同步函数（只读写本机目录，没有需要 await 的东西）——理由同 `history::run` 那条。
        Some(Command::Prune(args)) => update::run_prune(args).into(),
        Some(Command::Plugin(args)) => plugin::run(args, output).await.into(),
        Some(Command::Tool(args)) => tool::run(args).await,
        Some(Command::Run { command, .. }) => run::run(run, command, output, task_plan).await.into(),
        None => run::run(run, Vec::new(), output, None).await.into(),
    };

    report::meta::set_exit_code(exit_code.as_i32());
    report::meta::flush();

    std::process::exit(exit_code.as_i32());
}

/// 这条命令的 CLI 参数里是否已经带着明确的 jobId——有就直接以这个 id 打开日志文件，见
/// `main()` 里 `clientlog::init` 调用点的文档注释。`forge cancel`/`pull`/`attach` 不带参数时
/// 用的是**本工作目录**上一次提交的那一条（`cancel.rs` 等内部才从本地 state 解析出具体是哪
/// 个），这里读不到就是读不到，不去重新实现那份解析逻辑——那次调用退回临时文件名。
///
/// ⚠️ 2026-09-04 改掉这句话的旧写法：它把 cancel 描述成"默认取消本工程最近活跃的 job"，
/// 而那正是 2026-09-03 被用户裁决删除的语义（会取消同事的构建）。留着它，下一个读到这里
/// 的人会把已删的行为当成前提去推理。
///
/// ⚠️ 2026-09-03 起 `forge pull` 的 jobId 也可省略（省略时用本工作目录的 `last_job_id`，
/// 在 `pull.rs` 内部解析）。**省略时这里同样读不到**，跟 cancel/attach 一样退回临时文件名
/// ——原来那句"QA 点名的关键场景是 forge pull，命令行里已经有明确 jobId"从那次改动起
/// 不再总是成立，故删去，不留一个会被当成前提的旧断言。
fn known_job_id(command: &Option<Command>) -> Option<&str> {
    match command {
        Some(Command::Pull(args)) => args.job_id.as_deref(),
        Some(Command::Inspect(args)) => Some(args.job_id.as_str()),
        // `forge attach --last` 时 jobId 还没解析出来（读 workspace state），退回临时会话名字。
        Some(Command::Attach(args)) => args.job_id.as_deref(),
        // `forge logs --report <reportId>`（没有 jobId 的场景，2026-08-27 补）时
        // `job_id` 是 `None`——这里同样 `None`，退回临时会话名字，不是这条修复要覆盖的
        // 范围（`forge logs` 本身是只读查询，不产生值得跟某个 jobId 绑定的诊断记录）。
        Some(Command::Logs(args)) => args.job_id.as_deref(),
        Some(Command::Cancel(args)) => args.job_id.as_deref(),
        Some(Command::Report(args)) => args.job_id.as_deref(),
        _ => None,
    }
}


fn subcommand_label(command: &Option<Command>) -> &'static str {
    match command {
        Some(Command::Capabilities) => "capabilities",
        Some(Command::Inspect(_)) => "inspect",
        Some(Command::Attach(_)) => "attach",
        Some(Command::Pull(_)) => "pull",
        Some(Command::Jobs(_)) => "jobs",
        Some(Command::Runners(_)) => "runners",
        Some(Command::Logs(_)) => "logs",
        Some(Command::Cancel(_)) => "cancel",
        Some(Command::Status(_)) => "status",
        Some(Command::History(_)) => "history",
        Some(Command::Daemon(_)) => "daemon",
        Some(Command::Debug(_)) => "debug",
        Some(Command::Report(_)) => "report",
        Some(Command::Ui(_)) => "ui",
        Some(Command::Update(_)) => "update",
        Some(Command::Prune(_)) => "prune",
        Some(Command::Plugin(_)) => "plugin",
        Some(Command::Tool(_)) => "tool",
        Some(Command::Run { .. }) | None => "run",
    }
}

/// `forge report` 需要的"任何命令都能提供的基础上下文"——机器身份、git 状态、manager 配置。
/// 全部 best-effort：任何一步拿不到都只是少一个字段，不该让这个纯诊断性质的准备工作反过来
/// 拖慢或搞挂真正要执行的命令。
async fn populate_common_report_meta(cli_force_relay: bool) {
    if let Ok(name) = forge_client::hostinfo::hostname() {
        report::meta::update(|m| m.hostname = Some(name));
    }
    // 决策 X（docs/design/16 §4.3.1）：register 删除后 endpointId 从 key 文件只读派生
    // （不存在则 None——见 network::identity::local_endpoint_id 的文档）。
    if let Some(endpoint_id) = forge_client::network::identity::local_endpoint_id() {
        report::meta::update(|m| m.client_endpoint_id = Some(endpoint_id));
    }
    match forge_client::config::GlobalConfig::load() {
        Ok(global) => {
            // 决策 E：manager_url 已从全局搬进项目配置——这里只保留真正的机器级网络偏好。
            report::meta::update(|m| {
                m.network_mode = Some(format!("{:?}", global.network.mode));
                m.force_relay = Some(forge_client::cli::effective_force_relay(
                    cli_force_relay,
                    global.network.force_relay,
                ));
            });
        }
        Err(_) if cli_force_relay => {
            report::meta::update(|m| m.force_relay = Some(true));
        }
        Err(_) => {}
    }
    let Ok(cwd) = std::env::current_dir() else {
        return;
    };
    report::meta::update(|m| m.workdir = Some(cwd.display().to_string()));
    let Ok((root, cfg)) = forge_client::config::ProjectConfig::discover(&cwd) else {
        return;
    };
    report::meta::update(|m| {
        m.project = Some(cfg.name.clone());
        // 决策 E：manager 地址随工程走——report meta 从项目配置取（缺失如实记 None，
        // 纯诊断字段，不值得为它让 best-effort 上下文收集失败）。
        m.manager_url = cfg.manager_url.clone();
    });
    if let Ok(status) = forge_client::gitlocal::resolve(&root).await {
        use forge_client::gitlocal::GitStatus;
        if !matches!(status, GitStatus::Unavailable) {
            if let Ok(head) = forge_client::gitlocal::bundle::head_commit(&root).await {
                report::meta::update(|m| m.git_head = Some(head));
            }
            if let Ok(changed) = forge_client::gitlocal::changed_paths_since_head(&root).await {
                // 🔴 跟 `cli/run.rs::local_git_snapshot` 同一个判据（`has_uncommitted_changes`，
                // **不是 `is_empty()`**）：两处问的是同一个用户问题"本地相对 HEAD 干不干净"。
                // 用 `is_empty()` 的后果是这里的 `git_dirty` 也几乎恒为 true——forge 自己写的
                // `.forge/logs/*.log` / `.forge/state/builds.json` 天然被 gitignore 挡住，
                // 但它们躺在 `ignored_untracked` 里。qa 的四档真机对照见
                // `GitChangedPaths::has_uncommitted_changes` 文档。
                report::meta::update(|m| m.git_dirty = Some(changed.has_uncommitted_changes()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::Cli;
    use crate::Command;
    use clap::Parser as _;

    /// `--no-pull` 是 `Cli` 上 flatten 的 `RunArgs`（`global = true`）里的一个独立字段——跟
    /// `--tag` 同一个 clap 机制，但**每个字段各自声明自己的 `global = true`**，`--tag` 那条测试
    /// 只验证了 `--tag` 字段的声明没被改坏，证明不了 `--no-pull` 字段本身的声明也没被改坏
    /// （比如漏加/删掉 `#[arg(..., global = true)]`）。两条必须分开钉：只测机制通用、不测
    /// 具体字段，等于给"这个字段的 global 声明被删掉"这类改动留了一个没有任何测试会响的口子
    /// ——而 `--no-pull` 失效的表现是"用户以为传了它，产物却照样被拉回来"，没有任何报错，
    /// 是典型的"错了但什么都不响"（§68/§79 那一族）。
    ///
    /// 这条原本由 `forge ios` 那条命令做载体（已随 `forge ios` 一起删除），现在改用 `run` 做
    /// 载体——它保护的机制本身没有变，`forge ios` 删除不该连带删掉它。
    #[test]
    fn no_pull_flag_before_or_after_run_both_reach_run_args_when_placed_before_the_remote_command() {
        // 写在 `run` 之后、远端命令之前。
        let after_run = Cli::try_parse_from([
            "forge", "run", "--no-pull", "./gradlew", "build",
        ])
        .unwrap();
        assert!(
            after_run.run.no_pull,
            "写在 run 之后、远端命令之前的 --no-pull 应该被 forge 自己解析出来，不是被吞掉"
        );
        match after_run.command {
            Some(Command::Run { command, .. }) => {
                assert_eq!(
                    command,
                    vec!["./gradlew".to_string(), "build".to_string()],
                    "远端命令不应该包含 --no-pull——它已经被 forge 自己的 RunArgs 消费掉了"
                );
            }
            other => panic!("期望 Command::Run，实际: {other:?}"),
        }

        // 写在 `run` 之前——同一个归宿（两种写法同一个归宿，§67「三处形态一致比各自合理更重要」）。
        let before_run = Cli::try_parse_from([
            "forge", "--no-pull", "run", "./gradlew", "build",
        ])
        .unwrap();
        assert!(before_run.run.no_pull, "--no-pull 写在全局位置同样要落到 cli.run");

        // 反证锚点：不传时必须是 false。否则上面两条断言在"恒为 true"的实现下也全过（§㊸）。
        let unset = Cli::try_parse_from(["forge", "run", "./gradlew", "build"]).unwrap();
        assert!(!unset.run.no_pull, "不传 --no-pull 时不能是 true，否则它静默失效");
    }

    /// `forge run --open`（docs/client/14 R1，Q2 裁定）：与 `--no-pull` 同一条机制
    /// （`global = true` 的 `RunArgs`），所以**位置同样灵活**——但那条"疑似写错位置"的预警
    /// 也是靠同一份反射名单，漏了就会让写在远端命令里的 `--open` 静默失效。
    ///
    /// 判据取两头：**能解析到**（两种写法都落到 `cli.run.open`）+ **不传时为 false**
    /// （否则"恒为 true"的笨实现也能过，§㊸）。
    #[test]
    fn open_flag_before_or_after_run_both_reach_run_args_when_placed_before_the_remote_command() {
        let after_run =
            Cli::try_parse_from(["forge", "run", "--open", "./gradlew", "build"]).unwrap();
        assert!(after_run.run.open, "写在 run 之后的 --open 要被 forge 自己解析出来");
        match after_run.command {
            Some(Command::Run { command, .. }) => assert_eq!(
                command,
                vec!["./gradlew".to_string(), "build".to_string()],
                "远端命令不该包含 --open——它已经被 RunArgs 消费掉了"
            ),
            other => panic!("期望 Command::Run，实际: {other:?}"),
        }

        let before_run =
            Cli::try_parse_from(["forge", "--open", "run", "./gradlew", "build"]).unwrap();
        assert!(before_run.run.open, "--open 写在全局位置同样要落到 cli.run");

        let unset = Cli::try_parse_from(["forge", "run", "./gradlew", "build"]).unwrap();
        assert!(!unset.run.open, "不传 --open 时不能是 true，否则它静默失效");
    }

    /// docs/design/26 阶段 1（①）：`--tag` 是否需要「必须写在 run 之前」这条限制——
    /// **实测证伪**了设计文档 26 号原本的假设（"`--tag` 不能写在 `run` 之后，会被
    /// `trailing_var_arg` 吞掉，引用 `main.rs:81-89` 的 `command: Vec<String>`"）。
    ///
    /// 真相（跟上面 `--no-pull` 那条同一个机制）：`--tag` 声明在根 `Cli` 上 flatten 的
    /// `RunArgs`（`global = true`），clap 在**远端命令的第一个词开始被 `trailing_var_arg`
    /// 吞掉之前**都能正确识别它——不管这个 flag 写在 `run` 之前还是之后，只要它出现在
    /// 远端命令的第一个词之前。真正的边界不是"run 前 / run 后"，是"远端命令的第一个词
    /// 前 / 后"——见下面 `tag_flag_placed_inside_the_remote_command_is_swallowed_not_parsed`
    /// 钉住的那条真正陷阱。
    #[test]
    fn tag_flag_before_or_after_run_both_reach_run_args_when_placed_before_the_remote_command() {
        // 写在 `run` 之后、远端命令之前——设计文档 26 号原本认为这样会被吞掉，实测不会。
        let after_run = Cli::try_parse_from([
            "forge", "run", "--tag", "macos", "./gradlew", "build",
        ])
        .unwrap();
        assert_eq!(
            after_run.run.tags,
            vec!["macos".to_string()],
            "写在 run 之后、远端命令之前的 --tag 应该被 forge 自己解析出来，不是被吞掉"
        );
        match after_run.command {
            Some(Command::Run { command, .. }) => {
                assert_eq!(
                    command,
                    vec!["./gradlew".to_string(), "build".to_string()],
                    "远端命令不应该包含 --tag/macos——它们已经被 forge 自己的 RunArgs 消费掉了"
                );
            }
            other => panic!("期望 Command::Run，实际: {other:?}"),
        }

        // 写在 `run` 之前——同一个归宿，跟 --no-pull 一样。
        let before_run = Cli::try_parse_from([
            "forge", "--tag", "macos", "run", "./gradlew", "build",
        ])
        .unwrap();
        assert_eq!(before_run.run.tags, vec!["macos".to_string()]);

        // 反证锚点 + 可重复：不传时为空；传两次都要保留。
        let unset = Cli::try_parse_from(["forge", "run", "./gradlew", "build"]).unwrap();
        assert!(unset.run.tags.is_empty(), "不传 --tag 时不能凭空出现值");

        let repeated = Cli::try_parse_from([
            "forge", "run", "--tag", "macos", "--tag", "acme-app-ios", "./gradlew", "build",
        ])
        .unwrap();
        assert_eq!(repeated.run.tags, vec!["macos".to_string(), "acme-app-ios".to_string()], "--tag 应该可重复指定");
    }

    /// 🔴 **这才是真正的陷阱**（团队交流中被笼统地描述成"不能写在 run 之后"，实测更精确的
    /// 边界是"不能写在远端命令的第一个词**之后**"）：一旦 `trailing_var_arg` 开始收纳远端
    /// 命令（见 `command: Vec<String>` 的字段文档 + `run.rs` 里既有的 §㉘ 说明、
    /// `warn_flags_likely_meant_for_forge` 机制），后面即使写着 `--tag macos` 也会被原样
    /// 当成远端命令的一部分收进 argv，`cli.run.tags` 完全看不到它——这是本次新增 `--tag`
    /// flag 自动继承的既有限制，不是新引入的缺陷；`forge_flag_names()` 的反射机制
    /// （`run.rs::forge_flag_names_cover_the_documented_set`）已经自动把 `--tag` 纳入"疑似
    /// 写错位置"的警告名单，不需要为它单独写警告代码。
    #[test]
    fn tag_flag_placed_inside_the_remote_command_is_swallowed_not_parsed() {
        let cli = Cli::try_parse_from([
            "forge", "run", "./gradlew", "build", "--tag", "macos",
        ])
        .unwrap();
        assert!(
            cli.run.tags.is_empty(),
            "写在远端命令中间/之后的 --tag 不会被 forge 自己解析到——这正是陷阱本身，\
             如果这条断言失败说明 clap 的行为变了，上面的文档需要跟着更新"
        );
        match cli.command {
            Some(Command::Run { command, .. }) => {
                assert_eq!(
                    command,
                    vec!["./gradlew".to_string(), "build".to_string(), "--tag".to_string(), "macos".to_string()],
                    "--tag 和它的值应该原样出现在远端命令里——它们被当成了 gradle 的参数，不是 forge 的"
                );
            }
            other => panic!("期望 Command::Run，实际: {other:?}"),
        }
    }

    /// docs/design/26 backlog（2026-09-07，用户点名要的临时排除）：`--exclude` 跟
    /// `--tag` 是同一种 `global = true` flag，位置灵活性同一个机制（clap 在远端命令的
    /// 第一个词开始被 `trailing_var_arg` 吞掉之前都能识别），照抄
    /// `tag_flag_before_or_after_run_both_reach_run_args_when_placed_before_the_remote_command`
    /// 的形状钉住同一条对 `--exclude` 也成立——不假设"一个 flag 验过了、结构相同的另一个
    /// 就自动成立"，两个 flag 各自成立需要各自的证据。
    #[test]
    fn exclude_flag_before_or_after_run_both_reach_run_args_when_placed_before_the_remote_command() {
        // 写在 `run` 之后、远端命令之前。
        let after_run = Cli::try_parse_from([
            "forge", "run", "--exclude", "**/Pods/**", "./gradlew", "build",
        ])
        .unwrap();
        assert_eq!(
            after_run.run.exclude,
            vec!["**/Pods/**".to_string()],
            "写在 run 之后、远端命令之前的 --exclude 应该被 forge 自己解析出来，不是被吞掉"
        );
        match after_run.command {
            Some(Command::Run { command, .. }) => {
                assert_eq!(
                    command,
                    vec!["./gradlew".to_string(), "build".to_string()],
                    "远端命令不应该包含 --exclude/**/Pods/**——它们已经被 forge 自己的 RunArgs 消费掉了"
                );
            }
            other => panic!("期望 Command::Run，实际: {other:?}"),
        }

        // 写在 `run` 之前——同一个归宿。
        let before_run = Cli::try_parse_from([
            "forge", "--exclude", "**/Pods/**", "run", "./gradlew", "build",
        ])
        .unwrap();
        assert_eq!(before_run.run.exclude, vec!["**/Pods/**".to_string()]);

        // 反证锚点 + 可重复：不传时为空；传两次都要保留。
        let unset = Cli::try_parse_from(["forge", "run", "./gradlew", "build"]).unwrap();
        assert!(unset.run.exclude.is_empty(), "不传 --exclude 时不能凭空出现值");

        let repeated = Cli::try_parse_from([
            "forge", "run", "--exclude", "**/Pods/**", "--exclude", "DerivedData/**", "./gradlew", "build",
        ])
        .unwrap();
        assert_eq!(
            repeated.run.exclude,
            vec!["**/Pods/**".to_string(), "DerivedData/**".to_string()],
            "--exclude 应该可重复指定"
        );
    }

    /// `--exclude` 继承跟 `--tag` 同一条既有限制（真正的陷阱是"远端命令第一个词之后"，
    /// 不是"run 之后"）——`forge_flag_names()` 的反射机制自动把它纳入"疑似写错位置"的
    /// 警告名单，不需要为它单独写警告代码，但位置本身的行为仍然值得单独钉一条。
    #[test]
    fn exclude_flag_placed_inside_the_remote_command_is_swallowed_not_parsed() {
        let cli = Cli::try_parse_from([
            "forge", "run", "./gradlew", "build", "--exclude", "**/Pods/**",
        ])
        .unwrap();
        assert!(
            cli.run.exclude.is_empty(),
            "写在远端命令中间/之后的 --exclude 不会被 forge 自己解析到——这正是陷阱本身"
        );
        match cli.command {
            Some(Command::Run { command, .. }) => {
                assert_eq!(
                    command,
                    vec!["./gradlew".to_string(), "build".to_string(), "--exclude".to_string(), "**/Pods/**".to_string()],
                    "--exclude 和它的值应该原样出现在远端命令里——它们被当成了 gradle 的参数，不是 forge 的"
                );
            }
            other => panic!("期望 Command::Run，实际: {other:?}"),
        }
    }

    #[test]
    fn cli_definition_has_no_clap_conflicts_and_force_relay_reaches_subcommands() {
        use clap::CommandFactory as _;
        Cli::command().debug_assert();

        // run 子命令：前后均可解析；不传时为 false
        let run_after = Cli::try_parse_from(["forge", "run", "--force-relay", "./gradlew", "help"]).unwrap();
        assert!(run_after.run.force_relay);
        let run_before = Cli::try_parse_from(["forge", "--force-relay", "run", "./gradlew", "help"]).unwrap();
        assert!(run_before.run.force_relay);
        let run_unset = Cli::try_parse_from(["forge", "run", "./gradlew", "help"]).unwrap();
        assert!(!run_unset.run.force_relay);

        // pull 子命令：前后均可解析（由 main.rs 转赋给 PullArgs.force_relay）
        let pull_after = Cli::try_parse_from(["forge", "pull", "--force-relay", "job_1"]).unwrap();
        assert!(pull_after.run.force_relay);
        assert!(matches!(pull_after.command, Some(Command::Pull(ref a)) if a.job_id.as_deref() == Some("job_1")));
        let pull_before = Cli::try_parse_from(["forge", "--force-relay", "pull", "job_1"]).unwrap();
        assert!(pull_before.run.force_relay);
        let pull_unset = Cli::try_parse_from(["forge", "pull", "job_1"]).unwrap();
        assert!(!pull_unset.run.force_relay);

        // attach 子命令：前后均可解析（由 main.rs 转赋给 AttachArgs.force_relay）
        let attach_after = Cli::try_parse_from(["forge", "attach", "--force-relay", "job_1"]).unwrap();
        assert!(attach_after.run.force_relay);
        assert!(matches!(attach_after.command, Some(Command::Attach(ref a)) if a.job_id.as_deref() == Some("job_1")));
        let attach_before = Cli::try_parse_from(["forge", "--force-relay", "attach", "job_1"]).unwrap();
        assert!(attach_before.run.force_relay);
        let attach_unset = Cli::try_parse_from(["forge", "attach", "job_1"]).unwrap();
        assert!(!attach_unset.run.force_relay);
    }
}
