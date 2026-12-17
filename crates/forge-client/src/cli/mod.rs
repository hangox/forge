//! CLI 命令面（阶段 3，docs/client/00「组件与目录结构」点名 `clap`）。docs/client/04 的
//! 主构建路径（`forge <command>`）大量依赖 daemon 的 IPC（job-reserve/job-bind/sync-now/
//! job-release），要等阶段 4 daemon 落地；`pull`/`jobs`/`cancel` 三个不依赖 daemon，数据面
//! 都是 `GET /v1/builds/:id`/`GET /v1/builds?limit=`/`DELETE /v1/builds/:id`，全部在阶段 0
//! 的 A 块实现并测过（`ManagerClient`），这几个模块只做编排 + 终端渲染 + 退出码。`status`
//! 同样不依赖 daemon IPC——daemon 没起来时按真实能拿到的数据边界如实分层展示（不硬凑
//! 文档示例里那些依赖 daemon 才有的字段），见 `status.rs` 文件头的逐行说明。

pub mod attach;
pub mod cancel;
pub mod capabilities;
pub mod daemon;
pub mod debug;
pub mod exit_codes;
/// job 终态失败 → 「原因 + 下一步」。`inspect` / `run` / `attach` 三条路径共用一份文案，
/// 避免同一个 errorCode 在三个地方长出三种说法（§67 / §㉞）。
pub mod failure;
/// `forge history rm/restore/gc/trash`——**本机** `~/.forge/history/` 的删除/还原/真删/列表。
/// 与 `jobs`（远端 manager 的项目级列表）不是一回事，见该文件头。
pub mod history;
pub mod inspect;
pub mod jobs;
pub mod logs;
pub mod output;
/// `forge plugin list|doctor` —— 只读离线检查工程插件完整性、协议版本与配置健康度（48 号 §4.1）。
pub mod plugin;
pub mod pull;
pub mod report;
pub mod run;
pub mod runners;
pub mod task;
pub mod status;
/// `forge tool <plugin>:<cmd> [-- <args...>]` —— FPP v2 受控插件工具子命令（48 号 §4.1）。
pub mod tool;
pub mod ui;
/// `forge update`（design/24 九）——CLI 自更新。manager 地址走 install-source，
/// 与构建命令的 ProjectConfig 读取路径**刻意不合并**，见该文件头。
pub mod update;

/// 合并命令行 `--force-relay` 与全局配置 `[network].force_relay`。
/// `--force-relay` 只提供“单次强制开”方向，任一为 true 即生效。
pub fn effective_force_relay(cli_force_relay: bool, global_force_relay: bool) -> bool {
    cli_force_relay || global_force_relay
}

/// 统一工程配置发现入口：若触发顶层 `min_forge_version` 版本门禁错误，返回
/// `Ok(Err(message))` 供各子命令统一按 `ExitCode::Usage(2)` 退出（避免被套上
/// "找不到 .forge/config.toml" 误导前缀或落入 `ExitCode::Infra(3)`）。
pub(crate) fn discover_project_or_version_gate(
    cwd: &std::path::Path,
    missing_context: Option<&str>,
) -> anyhow::Result<std::result::Result<(std::path::PathBuf, crate::config::ProjectConfig), String>> {
    match crate::config::ProjectConfig::discover(cwd) {
        Ok(found) => Ok(Ok(found)),
        Err(err) if err.downcast_ref::<crate::config::project::VersionGateError>().is_some() => {
            Ok(Err(format!("{err:#}")))
        }
        Err(err) => match missing_context {
            Some(ctx) => Err(anyhow::anyhow!("{ctx}：{err}")),
            None => Err(err),
        },
    }
}

/// docs/client/04「退出码语义」——**这里只放 `pull`/`jobs`/`cancel` 真的会用到的三种**
/// （0/2/3），不是把文档表里的五种全搬过来占位：`1`（远端构建失败）、`130`（用户取消）
/// 跟这几个命令的语义对不上（都不驱动构建、也没有可以 Ctrl+C 中断的长时间等待循环），
/// 加进来只是两个永远用不到的枚举成员——等真的实现会触发这两种退出码的命令（主构建
/// 路径）时再补，不提前占位。
///
/// **Usage vs Infra 的判断规则（统一规则，team-lead 决策，写给以后加新命令时直接套用，
/// 不用每次重新讨论）**：
///
/// - 任何 `api` 客户端方法返回的 `Result<Result<T, Rejected>>` 里，**内层 `Err(rejected)`
///   一律 `Usage(2)`**，不看具体 `code` 是什么——**除非这个 code 在 `cli/exit_codes.rs`
///   的默认映射表里被分到别的档**（暂时性码 → `NotReady(4)`）。判断依据不是"有没有发网络请求"（发了，
///   还等了响应），而是"这个错误的性质"：`Rejected` 代表 manager/runner 针对**这次具体
///   请求**给出的、结构化的、确定性判断——同样的输入重试必定再次失败（job_id 打错/
///   不属于本设备/已是终态/产物已回收，都不会因为重试就变好）。这跟文档「本地即拒」
///   举的例子（"未注册"“config 解析失败”"policy 拒绝"）是同一类：policy 拒绝本身也要
///   问过 manager 才知道，可文档仍把它归进了 2——说明"本地即拒"的真实含义是"对请求
///   本身的确定性否决"，不是"压根没发出网络请求"。
/// - 外层 `Result`（transport 层错误：连不上、超时、5xx、反序列化失败……）不在这里单独
///   处理，让它 `?` 冒泡到每个命令 `run()` 顶层的兜底，统一落 `Infra(3)`——这个已经是
///   现行行为，不用改。
/// - `Infra(3)` 的另一种情况：manager/runner 返回的是 `Ok`，但这个 `Ok` 违反了协议本该
///   保证的东西（例如 `forge pull` 里 `job_secret`/`runner`/`artifacts` 缺失）——这不是
///   "对请求的确定性否决"，是系统内部状态不一致，跟"重试没用"不是同一类判断，所以
///   即使表面上"看着像判断"，仍然归 Infra。
///
/// ⚠️ **范围限定（reviewer 审查发现的真反例，不是理论推演）——2026-08-28 已执行，但要说
///   准生效范围**：`cli/exit_codes.rs` 的默认映射表（编译期穷举，无 `_` 通配臂）把全部
///   暂时性码的方向定为 `NotReady(4)`，与协议 `ERROR_RETRYABLE`（manager/schema/errors.ts，
///   2026-08-28 起全集：`satisfies`，漏登记编译失败）逐码同向，有 fixtures 一致性测试钉着。
///   **但"表里定了"不等于"路径上给得出"**：`api/mod.rs::classify_error_response` 默认只认
///   4xx（5xx 一律 `Err` → `Infra(3)`，不进表）。因此——
///   - **真实路径会给 4 的**：4xx 暂时性码（LOGS_NOT_STARTED、
///     WORKSPACE_RESERVED/LOCKED、ALREADY_RESERVED、NEED_OBJECTS）+ 靠
///     `api/manager.rs::upload_report` 特意放宽判据进表的 507/503（DISK_FULL、
///     REPORT_STORAGE_FULL/UNCONFIGURED）；
///   - **表里是 NotReady、今天却到不了表的 9 个**（映射为将来按码放宽判据**预留**）：
///     NO_RUNNER、RUNNER_PROTOCOL_INCOMPATIBLE、RUNNER_CAPABILITY_UNSUPPORTED、
///     RUNNER_ENDPOINT_STALE、RUNNER_CAPABILITY_UNAVAILABLE/INCOMPATIBLE、
///     CAPABILITY_KEY_UNAVAILABLE（7 个 503）+ RUNNER_UNREACHABLE/RUNNER_REQUEST_FAILED
///     （2 个 502，语义本就是"暂时连不上/这次请求失败，可以重试"）——当前它们一律落
///     `Infra(3)`。**做"统一暂时性拒绝自动重试"的人注意：把重试挂在退出码 4 之前，必须
///     先放宽 `classify_error_response` 的判据（TODO 已记：按协议 retryable 走，而不是按
///     4xx/5xx 分），否则最该自动重试的 NO_RUNNER（等 runner 上线）永远不会给出 4。**
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitCode {
    Success = 0,
    /// 远端构建本身失败（Gradle 非零、无匹配产物、runner 执行期失败）。
    RemoteFailure = 1,
    /// 用法/配置错误，或 manager/runner 对某次具体请求给出的结构化确定性拒绝
    /// （`Err(rejected)`）——未注册、找不到工程根、job 不属于本设备、job 已是终态、
    /// 产物已回收，等等。
    Usage = 2,
    /// 基础设施错误——transport 层错误（连不上/超时/5xx），或响应本身是 `Ok` 但违反了
    /// 协议假设（协议内部状态不一致，不是"确定性否决"）。
    Infra = 3,
    /// 请求本身合法，但目标资源此刻还不存在——**稍后用同样的输入重试会成功**。
    /// 与 Usage(2) 的分界线：那个是"确定性否决，重试必定再败"，这个是正常的中间态。
    /// 使用者：`exit_codes.rs` 的默认映射表——所有协议标 retryable 的码（LOGS_NOT_STARTED、
    /// 提交期 NO_RUNNER/RUNNER_PROTOCOL_INCOMPATIBLE/RUNNER_CAPABILITY_UNSUPPORTED、
    /// 同步期 WORKSPACE_RESERVED/LOCKED、ALREADY_RESERVED、NEED_OBJECTS、DISK_FULL 等）
    /// 及命令自己的显式暂时性分支。
    NotReady = 4,
    /// 本地动作失败——client.after 钩子本地启动失败/非零退出/超时（28 号 §四："本地启动
    /// 失败/非零/超时为6"）。远端 job 本身可能已经 succeeded，这个码只反映**本地后处理**
    /// 没有干净完成，不覆盖/不混淆远端构建结果——两者是不同的记录（同一节："client.after
    /// 保持succeeded，LocalActionFailed=6，保留真实子步骤exitCode/signal"）。
    LocalActionFailed = 6,
    /// 用户主动中断（Ctrl+C）本地进程（或取消本地正在跑的 client.after 钩子——28 号
    /// §四明确"用户取消沿用 Canceled"，不能因为取消发生在本地钩子阶段就归进
    /// `LocalActionFailed`）。
    ///
    /// 🔴 **不等于"远端构建也被取消了"**（批次三，2026-09-09）：`run.rs::abandon_job`
    /// 那条边界（`drop(lease_keepalive)`）之前的 Ctrl+C 会真的请求取消远端 job，这个码
    /// 是准确的；那条边界**之后**（`wait_and_stream_logs` 内部）的 Ctrl+C 只是本地停止
    /// 观察、不取消远端构建，但退出码仍然是这个 130——它表达的是"本地进程被 Ctrl+C
    /// 中断"这个事实，不是"远端构建的最终状态"，具体是哪种情况看 stderr 打印的提示
    /// （前者打印"已放弃 job"/"未能自动取消"，后者打印"已停止查看构建进度……仍在远端运行"）。
    Canceled = 130,
}

impl ExitCode {
    pub fn as_i32(self) -> i32 {
        self as i32
    }
}

/// 一条命令最终交给进程的退出结论。
///
/// 【为什么不是直接返回 `ExitCode`】`forge debug exec` 要把**远端退出码原样透传**
/// （docs/design/36 §10 那张表：远端 7 就是 7、超时 124、forge 自己没跑通 125、本地
/// Ctrl+C 130），而 [`ExitCode`] 是一个**语义**枚举——它的每个值都在讲"这次是什么结果"，
/// 装不下一个任意整数，硬塞就会把"远端命令返回 7"说成 [`ExitCode::RemoteFailure`]（1），
/// 而那个码在协助方（往往是 AI）眼里是"这条路走不通"，与"我拿到了一个完整的答案"正好相反。
///
/// 【为什么不让 `debug::run` 自己 `std::process::exit()`】那样会绕过 `main` 里
/// `report::meta::set_exit_code` 那一句，而 `forge report` 的元数据正是靠它——
/// 症状是上报出去的退出码与实际不符，**不会有任何东西报错**。所以透传也必须**经过**
/// 同一个出口，只是这个出口能表达的值多了一种。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandExit {
    /// 绝大多数命令：语义化的退出码。
    Code(ExitCode),
    /// 原样交给进程的退出码。今天只有 `forge debug exec` 走这条（§10）。
    Passthrough(i32),
}

impl CommandExit {
    pub fn as_i32(self) -> i32 {
        match self {
            CommandExit::Code(code) => code.as_i32(),
            CommandExit::Passthrough(n) => n,
        }
    }
}

impl From<ExitCode> for CommandExit {
    fn from(code: ExitCode) -> Self {
        CommandExit::Code(code)
    }
}

/// 用户在顶层敲了一个本版没有的词时，除了"改用 `forge run`"之外还能给他的**具体替代命令**。
///
/// 🔴 **这张表的角色在 `forge run` 显式化之后降级了**（design：`Command::Run` 不再是
/// `external_subcommand`）：拦截这件事现在由 clap 的结构本身负责——**任何**未识别的顶层词
/// 都会被判成"未识别子命令"，本地退出、零网络请求，不需要白名单兜底。
/// 所以这里剩下的只是修饰：对几个"最像 CLI 内置命令"的词，额外告诉用户这个版本里对应的是
/// 哪条命令。删掉这张表不影响安全性，只影响那几条提示的贴心程度。
pub const RESERVED_CLI_WORDS: &[&str] = &[
    "whoami", "version", "upgrade", "self-update", "install", "config", "list",
];

/// 每个词一句**真能敲的**替代命令（判据：只说"没这个命令"等于没帮上忙，§㉞）。
/// 集成测试遍历 `RESERVED_CLI_WORDS` 逐个断言这条存在且含一条 forge 命令——加了词忘了配
/// 提示会当场红，不会留下"表里有词、没人管"。
pub fn reserved_cli_word_hint(word: &str) -> Option<&'static str> {
    Some(match word {
        "whoami" => "本机身份请看 `forge status`（deviceId 由 ~/.forge/endpoint-secret.key 派生）。",
        "version" => "看版本用 `forge --version`。",
        "upgrade" | "self-update" => "自更新是 `forge update`（老版本没有这条，请用安装脚本重装）。",
        "install" => "你已经在用 forge 了——升级到新版本用 `forge update`（重装才用管理页的 install.sh）。",
        "config" => "配置分两处：机器级 `~/.forge/config.toml`，项目级 `.forge/config.toml`。",
        "list" => "列最近的构建用 `forge jobs`（默认只看本机提交的，`--all` 看全项目）。",
        _ => return None,
    })
}

/// 从 argv 里取出"那个被 clap 拒掉的词"并查它的替代命令。
pub fn unknown_word_alternative(argv: &[String]) -> Option<&'static str> {
    let word = argv.get(1)?;
    // 选项（`--xxx`）不是子命令位，交给 clap 自己的报错，不在这儿贴装饰文案。
    if word.is_empty() || word.starts_with('-') {
        return None;
    }
    RESERVED_CLI_WORDS.contains(&word.as_str()).then(|| reserved_cli_word_hint(word))?
}

/// 统一的"基础设施失败"出口——每个子命令 `pub async fn run()` 顶层的 `Err(err) => {...}`
/// 分支都该调这个，不要各自裸 `eprintln!("✕ {err:#}")`。
///
/// 🔴 **这是 2026-08-27 QA 用两个完全不同类型的真实失败样本（一次构建失败/AAPT 资源缺失，
/// 一次纯客户端网络失败/`connection lost: timed out`）逼出来的修复**：两次样本横跨两类
/// 毫不相关的失败，缺口却一模一样——`client.log`（tracing 全量记录，见 `clientlog.rs`）里
/// 完全找不到失败原因，因为这条路径原来只有 `eprintln!`，从不经过 `tracing`。判据不是
/// "加了几条日志"，是"拿掉终端输出，只看 `.forge/logs/<jobId>.log`，能不能说出这次失败
/// 在哪个阶段、是什么原因"——`?` 冒泡上来的错误（网络断连、超时、IO 错误、协议解析失败……）
/// 天然经过这一个出口，只要新代码照抄现有的 `match run_inner(...).await { ... Err(err) =>
/// report_infra_failure(&err) }` 模式，就自动不会漏记，不依赖"写代码的人记得手动加一条
/// tracing"这种容易被忘、且已经被忘过的约定。
///
/// 只覆盖"顶层 `?` 冒泡的 `Err`"这一类（`Infra(3)`）；`eprintln!(...); return Ok(ExitCode::
/// Usage/RemoteFailure)` 那种业务性拒绝走的是另一条路（不经过这里），各命令按自己的语义
/// 在拒绝的当下补对应的 `tracing::warn!`（`cli/run.rs` 已经这么做：`outcome=`/提交被拒/
/// 同步被拒等）。
pub fn report_infra_failure(err: &anyhow::Error) {
    tracing::error!(error = %err, "命令因基础设施错误终止（网络/IO/协议层面），退出码 Infra(3)");
    let text = format!("{err:#}");
    eprintln!("✕ {text}");
    // macOS：`No route to host (os error 65)` 既可能是"被本地网络权限拦了"、也可能是
    // "目标真的不可达"——**两者 errno 完全一样**。而 `forge run` 开头刚做过一次本地网络
    // 自检，所以这一刻我们分得出来：自检说过"有权限"却仍然 65 ⇒ 别把用户往权限设置那边引
    // （2026-09-18 真机排查：三个人都先往权限方向查了半天，真因是虚拟机网络桥接掉线）。
    // 其它平台恒为 None；拿不准时也返回 None——**说错方向比不说更坏**。
    if let Some(hint) = crate::platform::failure_hint(&text) {
        eprintln!("  提示：{hint}");
    }
}

#[cfg(test)]
mod tests {
    use super::effective_force_relay;

    #[test]
    fn effective_force_relay_or_truth_table() {
        assert!(!effective_force_relay(false, false));
        assert!(effective_force_relay(true, false));
        assert!(effective_force_relay(false, true));
        assert!(effective_force_relay(true, true));
    }
}
