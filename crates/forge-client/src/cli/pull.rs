//! `forge pull <job_id> [--dir DIR]`（docs/client/04「forge pull（定稿）」）。
//!
//! ```text
//! $ forge pull job_8dk2m1pq0s9x
//! ⇣ 产物 acme_4.19.0_debug.apk
//!   差量 12.4 MiB / 197 MiB（省 93.7%）· 2.1s · 5.9 MiB/s   sha256 ✓
//!         条目 11203 复用 / 1252 重拉（共 12455）
//!   → .forge/outputs/acme_4.19.0_debug.apk
//! ```
//!
//! **终端进度条仍然不做，但进度本身已经能看到了**（2026-10-09）：`download_artifact`
//! 与差量那条路径现在都接受一个共享的「已收字节」计数器（`pull::progress::PullMeter`），
//! 由 `PullProgressReporter` 按 1 秒一条发 `artifact_progress` 事件进**本机观察台**
//! （`~/.forge/history/<job>/events.ndjson` → `/api/progress` → band）。
//!
//! ⚠️ 这两件事不要混为一谈：**stdout 的形态还是文档自己给的"非 tty 降级"**（`docs/client/04`
//! "非交互终端"表：开始/结束各一行），没有 tty 检测、没有动画、没有每字节重画——那是纯终端
//! UI 打磨，仍然没做。进度事件走的是另一条通道（file sink），一个字节都不进 stdout/machine。
//!
//! **观测（team-lead 交代的背景）**：驱动 forge 的是 AI（Claude Code skill），只能看
//! stdout。之前这里拉完只打 `100%  sha256 ✓` + 路径，连字节数、耗时、速度都没有，也看不出
//! 这次到底走没走差量——差量在生产 100% 静默失效了一段时间都没人发现，根源之一就是这里。
//! 现在每个产物的输出固定含"量 / 时间 / 速度 / 差量还是全量"四要素（`crate::format`，跟
//! 同步侧 `cli/run.rs` 共用同一套格式化，口径一致）；差量走不通时也明确打出原因
//! （`ApkDeltaResult::Fallback` 的 `reason`，复用 `orchestrate.rs` 的 `FallbackReason` 词汇，
//! 不再发明第二套）。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::Args;

use crate::api::ManagerClient;
use crate::config::{GlobalConfig, NetworkMode, ProjectConfig, };
use crate::format::{format_bytes, format_duration, format_throughput};
use crate::network::select::{select_transport, with_selected_transport};
use crate::network::transport::{ArtifactDownloadError, DownloadFailureKind, RunnerTransport};
use crate::pull::observation::{
    ArtifactMode, ArtifactObservation, ArtifactOutcome, FailureCode, FailureStage,
    PullSessionCollector, PullSessionSummary, SessionStatus, current_invocation_id,
    new_observation_id, new_pull_id, unix_millis,
};
use crate::pull::orchestrate::{DeltaOutcome, FallbackReason, RangeProbeCache, try_delta};
use crate::pull::outbox::PullOutbox;
use crate::pull::progress::{PullMeter, PullProgressReporter};
use crate::pull::result::{PullResult, compute_manifest_digest};
use crate::hooks::context::{ArtifactKind, ArtifactRef, ArtifactState, PrecedingResult, plan_digest_for};
// `Context` 撞名：`anyhow::Context`（`.context(...)` 错误信息扩展 trait，本文件到处在用）
// 跟 `hooks::context::Context`（context.json 类型）是两个完全不相关的东西，别名成
// `HookContext` 避免同名 import 冲突——跟本文件已有的 `IdeArtifactMode` 别名同一处理方式。
use crate::hooks::context::Context as HookContext;
use crate::config::project::{HookOn, HookPhase};

use super::output::{Emitter, OutputFormat};
use super::ExitCode;
// `ArtifactMode` 撞名：`pull::observation::ArtifactMode`（design/20 观测用，Delta/Full/
// FallbackFull 三态）跟这里的 IDE 事件用枚举（Delta/Full 两态，IDE 协议不需要区分
// fallback-full）是两个不同类型，别名成 `IdeArtifactMode` 避免同名 import 冲突/混用。
use crate::ide::events::{
    ArtifactCompletedEvent, ArtifactMode as IdeArtifactMode, ArtifactStartedEvent, CompletedEvent,
    HookStepFinishedEvent, HookStepStartedEvent, IdeEvent, LogEvent,
    NetworkPathReportedEvent, NetworkPathSampleEvent, NetworkSelectedPathEvent, TerminalJobStatus, WarningEvent,
};

/// 自动拉取（`forge run --task`）透传给 `pull.rs` 的冻结 `client.after` 计划。
/// 保证 `run.rs` 与 `pull.rs` 消费同一份配置解析结果，避免构建期间配置改动或 `--variant` 漂移。
#[derive(Debug, Clone, Default)]
pub enum FrozenClientAfter {
    /// 独立 `forge pull`：由 pull 按本地 `.forge/config.toml` + `--task` + `--variant` + CLI 覆盖现算。
    #[default]
    Unset,
    /// `forge run --task` 已冻结：明确不执行 `client.after`（未配置或已被 `--no-hook` 清空）。
    None,
    /// `forge run --task` 已冻结：明确执行这份 `HookSpec`。
    Spec(crate::config::project::HookSpec),
}

#[derive(Args, Debug)]
pub struct PullArgs {
    /// 要拉取产物的构建 job id。**可以省略**：省略时用「本工作目录上一次 `forge run` 提交的
    /// job」（`~/.forge/state/<sha256(工作目录)>.toml` 的 `last_job_id`，跟 `--replace` 用的是
    /// 同一个值）。
    ///
    /// 🔴 **省略时绝不会回退成"列表里最新那个"**——那正是 2026-09-03 事故的形状：
    /// `forge jobs` 按 project 列出所有人的 job，最新一条可能是别人的；本工作目录没有
    /// 已提交的构建时这里直接报错要求显式传 id，不猜。
    pub job_id: Option<String>,
    /// 覆盖默认输出目录（默认 `.forge/outputs/`，相对当前工程根，不是当前目录——即使
    /// 在子目录里执行这条命令，产物也落在工程根下）。
    ///
    /// ⚠️ **这次 pull 会触发 client.after 时这个选项不生效**（2026-09-08 复核 F4 之后：
    /// 下载目标改成按 job_id 隔离的暂存目录，见 `run_inner` 里那段注释）——client.after
    /// 场景下"最终产物在哪"由钩子的 `FORGE_RESULT_DIR`/隔离目录约定决定，不是一个可以
    /// 自由挪动的输出路径概念，跟普通 pull 是两套模型，`--dir` 静默被忽略而不是报错。
    #[arg(long)]
    pub dir: Option<PathBuf>,
    /// 触发方式：独立 `forge pull` 是 Manual；`forge run` 构建成功后的自动拉取是 Auto
    /// （`run.rs` 构造时显式设置）。不是 CLI 参数，clap 里跳过。
    #[arg(skip)]
    pub trigger: crate::pull::observation::PullTrigger,
    /// 单次强制 relay-only（来自顶层全局 `--force-relay` 或 `forge run` auto-pull 透传）。
    /// 必须使用 `#[arg(skip)]`：顶层 `Cli` 已通过 flatten `RunArgs` 声明全局 `--force-relay`，
    /// 此处若重复声明 `#[arg(long)]` 会导致 clap 参数冲突 panic。
    #[arg(skip)]
    pub force_relay: bool,
    /// 明确选择本地哪个 `[tasks.<name>]` 的 client.after 用于这次拉取（28 号 §五.2：
    /// "pull --task name：明确选择当前本地task的client.after用于该job，新建本地
    /// attempt；不重新编译"）。
    ///
    /// 🔴 **不要求这个 job 是用这个 task 提交的**——本地钩子处理跟远端提交是两件独立的事
    /// （目前 `forge run --task` 提交链路本身尚未接通，见 TODO；即使接通之后，这条依然
    /// 不预设 job 的来源，同一份产物可以用不同本地 task 的钩子分别后处理）。
    ///
    /// 省略这个 flag 完全等价于没有它——不执行任何钩子，纯粹的产物拉取（"普通pull/attach：
    /// 不执行钩子"）。这一批只接入 client.after 这一个槽：所选 task 若没有配置
    /// client.after（`hooks` 里没有 `on=client,phase=after` 的条目，且没有 `runner.before`
    /// 的归一化能顶替——那个槽是 runner 的，跟这里无关），本次按普通拉取处理，不报错，
    /// 打一句说明。
    #[arg(long)]
    pub task: Option<String>,
    /// 显式选择 `[tasks.<name>.variants.<variant>]` 的 `client.after` 后处理配置。
    #[arg(long)]
    pub variant: Option<String>,
    /// 由 `forge run --task` 自动拉取透传的已冻结 `client.after` 计划。
    #[arg(skip)]
    pub frozen_client_after: FrozenClientAfter,
    /// 由 `forge run --task` 自动拉取透传的 `(project_root, ProjectConfig)`，避免二次 discover 漂移。
    #[arg(skip)]
    pub project_override: Option<(PathBuf, ProjectConfig)>,
    /// 由 `forge run` 自动拉取透传的网络模式，保证同一次运行中 run 与 auto-pull 共享同一配置快照。
    #[arg(skip)]
    pub network_mode_override: Option<NetworkMode>,
    /// 由 `forge run --task` 自动拉取透传的变体级插件覆盖（Phase 2 `artifact.process` 使用）。
    #[arg(skip)]
    pub frozen_variant_plugins:
        std::collections::BTreeMap<String, std::collections::BTreeMap<String, serde_json::Value>>,
    /// 只检查/恢复本机该 job 可信 journal 中 client.after 的状态，**不重新执行**
    /// （28 号 §五.2："pull/attach --resume-hooks：只恢复本机该job可信journal中的
    /// client.after；不重新执行client.before或远端槽"）。已成功的 attempt 不重复执行；
    /// failed/unknown/canceled 只报告状态，**不自动重跑**——需要显式 `--rerun-hooks` 才会
    /// 真的重新执行（"最自然的实现是没成功就重跑，而那正是设计明确禁止的"：client.after
    /// 常见用途是签名/分发/装机这类有外部副作用的动作，不能让一个查看状态的命令意外
    /// 产生重复副作用）。跟 `--task` 一起用，省略 `--task` 时这个 flag 不生效
    /// （早期报错，不静默忽略）。
    #[arg(long, conflicts_with = "rerun_hooks")]
    pub resume_hooks: bool,
    /// 无论上次状态如何，强制开一个新的本地 attempt 从 client.after 第一步重跑（28 号
    /// §五.2）。执行前会打印一条警告——外部副作用（比如已经分发/装机的签名产物）可能被
    /// 重复触发，重跑不是分布式 exactly-once 承诺。跟 `--task` 一起用，省略 `--task` 时
    /// 这个 flag 不生效（早期报错，不静默忽略）。
    #[arg(long, conflicts_with = "resume_hooks")]
    pub rerun_hooks: bool,
    /// 28 号 §二 通用 CLI 覆盖（`--hook`/`--append-hook`/`--no-hook`）——跟 `forge run
    /// --task`/`--dry-run` 共用同一个 [`crate::cli::task::HookOverrideArgs`]，不是各自
    /// 发明一套（见该类型文档注释）。`pull --task` 是本批唯一真实执行 client.after 的
    /// 入口，这三个 flag 在这里必须真的影响即将执行的钩子，不能只在 `--dry-run` 预览里
    /// "看起来生效"。
    #[command(flatten)]
    pub hooks: crate::cli::task::HookOverrideArgs,
}

pub async fn run(args: PullArgs) -> ExitCode {
    run_with_output(args, None).await
}

/// `forge pull` 的机器面入口（T5 只借给 `run` 内部用，standalone `forge pull --output ndjson`
/// 属于 T6）。`output=None` 时与 [`run`] 完全同义——human 模式，终端渲染一字不变。
///
/// **只要退出码**的调用方（目前是 `main.rs` 的顶层命令分发）用这个；需要拿到
/// [`PullResult`]（28 号 §五.1，client.after 要用它构造 context.json）的调用方用
/// [`run_with_output_and_result`]。这个函数原样保留、内部改为委托给后者并丢弃第二个
/// 分量——**行为对现有调用方零变化**，不是重写。
pub async fn run_with_output(args: PullArgs, output: Option<OutputFormat>) -> ExitCode {
    run_with_output_and_result(args, output).await.0
}

/// 同 [`run_with_output`]，但成功时额外带回 [`PullResult`]——只在整体成功（`ExitCode::Success`）
/// 时为 `Some`，任何拒绝/基础设施失败/用法错误都是 `None`（28 号 §五.1："只在拉取会话整体
/// 成功时构造"）。
pub async fn run_with_output_and_result(args: PullArgs, output: Option<OutputFormat>) -> (ExitCode, Option<PullResult>) {
    let emitter = match output {
        Some(format) => Emitter::machine(format),
        None => Emitter::human(),
    };
    run_with_emitter_and_result(args, emitter).await
}

/// 供 `cli::run` 自动拉取直接复用同一个 `Emitter`（生产与内存测试共用同一通道）。
pub(crate) async fn run_with_emitter(args: PullArgs, emitter: Emitter) -> ExitCode {
    run_with_emitter_and_result(args, emitter).await.0
}

pub(crate) async fn run_with_emitter_and_result(args: PullArgs, emitter: Emitter) -> (ExitCode, Option<PullResult>) {
    match run_inner(&args, emitter).await {
        Ok((code, result)) => (code, result),
        Err(err) => {
            super::report_infra_failure(&err);
            (ExitCode::Infra, None)
        }
    }
}

async fn run_inner(args: &PullArgs, emitter: Emitter) -> Result<(ExitCode, Option<PullResult>)> {
    if args.rerun_hooks && args.task.is_none() {
        eprintln!("✕ --rerun-hooks 必须和 --task 一起使用（需要知道用哪个 task 的 client.after）");
        return Ok((ExitCode::Usage, None));
    }
    if args.variant.is_some() && args.task.is_none() && !args.resume_hooks {
        eprintln!("✕ --variant 必须和 --task 一起使用");
        return Ok((ExitCode::Usage, None));
    }
    if matches!(args.frozen_client_after, FrozenClientAfter::Unset)
        && args.hooks.is_active()
        && args.task.is_none()
        && !args.resume_hooks
    {
        eprintln!("✕ --hook/--append-hook/--no-hook 在 forge pull 中必须和 --task 一起使用");
        return Ok((ExitCode::Usage, None));
    }

    let (project_root, project_cfg) = match &args.project_override {
        Some((root, cfg)) => (root.clone(), cfg.clone()),
        None => {
            let cwd = std::env::current_dir().context("获取当前目录失败")?;
            match super::discover_project_or_version_gate(
                &cwd,
                Some("定位工程根失败（当前目录及上级都没有 .forge/config.toml 或 gradlew——不像是在一个 forge 工程里）"),
            )? {
                Ok(found) => found,
                Err(msg) => {
                    eprintln!("✕ {msg}");
                    return Ok((ExitCode::Usage, None));
                }
            }
        }
    };

    // job id 省略时用本工作目录记的 last_job_id（`forge run` 提交成功时写的，跟 `--replace`
    // 读的是同一个值）。**取不到就报错，不猜**——见 `resolve_job_id` 的文档注释。
    let job_id = match resolve_job_id(args, &project_root)? {
        Some(id) => id,
        None => return Ok((ExitCode::Usage, None)),
    };

    // 2026-09-08 复核 F8（续）：resume 在这里就短路返回，不往下走 token/manager_url
    // 解析、不调 `execute()`——一次真正的"只读本地 journal"，不产生任何网络请求，
    // 也不需要 `--task`（上面已经不再校验）。`resume_client_after` 只需要 job_id，
    // 不需要完整 `PullResult`（它从不读 `artifacts` 字段）。
    if args.resume_hooks {
        let code = resume_client_after(&project_root, &job_id, emitter).await?;
        return Ok((code, None));
    }

    let (network_mode, global_force_relay) = match &args.network_mode_override {
        Some(mode) => (mode.clone(), false),
        None => {
            let global = GlobalConfig::load().context("读取全局配置失败")?;
            (global.network.mode, global.network.force_relay)
        }
    };

    // 决策 D/E：token 与 manager 地址都随工程走（manager_url 项目侧唯一来源、必填不回退）。
    let token = project_cfg.token()?;
    let manager_url = crate::config::resolve_manager_url(&project_cfg)?;

    let out_dir = match &args.dir {
        Some(dir) => dir.clone(),
        None => {
            crate::config::ensure_forge_gitignore(&project_root).context("写入 .forge/.gitignore 失败")?;
            project_root.join(".forge").join("outputs")
        }
    };
    // design/20 §7.2：outbox 落在项目本地 `.forge/state/`，独立于 `out_dir`（`--dir` 覆盖
    // 产物目录时 outbox 仍留在工程内，跨命令重放不因产物目录变化而失忆）。
    let state_dir = project_root.join(".forge").join("state");

    // 2026-09-08 复核 F4："raw 快照取得太晚，能给错误字节贴上『已验证』"——28 号 §五.1
    // 原话："有client.after时，下载原子发布到 raw/……不能等共享outputs解锁后再复制，防
    // 并发pull换成别的job"。旧实现总是先把产物下载进共享 `out_dir`（`.forge/outputs/`，
    // 同一个工程内所有 job 共用同一份文件名），`run_client_after_hook` 事后才把这些文件
    // 复制进这次执行专属的隔离目录——中间那段窗口里，任何一个**别的 job**的并发 pull
    // 只要产物 relativePath 撞了同一个名字（比如都叫 `app.apk`），就能把共享 out_dir 里
    // 的字节换成别的内容；`run_client_after_hook` 复制的时候不会重新校验，会把换过的字节
    // 当成"已验证"塞进 context.json（复核者用一次原子 rename 模拟这个场景，实测复现：
    // digest 沿用旧的、raw 与 work 内容却已经不是原来 pull 验证过的那份）。
    //
    // 🔴 2026-09-08 复核（第三轮）：中间两版修法（先是"job 级共享暂存目录，事后复制进
    // raw/"，然后是"invocation 级独占暂存目录，但仍然事后复制进另一个 attempt 级 raw/、
    // 暂存目录本身永久不清理"）都被认为不够，理由三条：
    // ① 只是把不一致推迟了，没得到真正耐久的路径——`ArtifactCompleted` 事件在下载完成
    //    那一刻发出去，指向的是暂存目录；`pull_result.artifacts`/journal/context.json
    //    最终指向的是另一个、事后才复制出来的 raw/。两条通道说的是两个不同路径，即使
    //    都不删也不是"同一个稳定事实"。
    // ② 不是"短暂多一份"：每个新 job 的暂存目录只有再次 pull 同一个 job 才会被清理，
    //    日常不断产生新 job 时这些目录没有任何清理触发点，异常退出也一样——不是可以
    //    忽略的边角，是必然发生的常态。
    // ③ 差量基线 seed 复制证明了"共享（哪怕只是同一个 job 内共享）的可写路径"这件事
    //    本身不安全——`seed-race.ts` 实测复现：内容被换成旧字节，但发布步骤不重验。
    //
    // 复核者给的收口要求："每次调用独占下载/seed 空间 + 稳定 raw 路径；`ArtifactCompleted`
    // 在确定 raw 路径之后发送；种子从明确持久、已验证的原始基线选择。不要求一定提前算
    // journal 序号，唯一 invocation 目录也可等价；但不能继续保留共享 job-staging 来躲
    // 结构调整。" 这次的修法是从根上取消"暂存"和"raw"的区分——**下载目标本身就是这次
    // 调用的 raw/**：用 `new_pull_id()`（`pll_<pid>_<毫秒>`，进程级唯一，不需要等锁/
    // journal 就能算出来）当 id，复用 `hooks::isolation::isolation_root` 分配一个专属
    // 目录，下载前就把它确定下来、创建好；产物直接下载到这里，sha256 校验通过的那一刻
    // 它已经在最终、稳定、不会被清理的位置——不再有"下载完之后再复制一份到别处才算数"
    // 这一步，`ArtifactCompleted` 用的 `dest` 从下载开始就是这个稳定路径，天然满足
    // "在确定 raw 路径之后发送"（因为 raw 路径在发送之前很久就已经确定了，不需要额外
    // 挪动发送时机）。`hooks::isolation::publish_work` 因此也不再需要"发布到 raw/"这一步
    // （见该模块文件头与函数注释），只需要从这个已经耐久的位置复制出 work 副本。
    //
    // 磁盘累积——🔴 2026-09-08 复核（第五轮）要求把这里拆成明确分开的两半，不要含糊成
    // 一句"这是取舍"就带过：
    //
    // 【已保留的成果，不是可删的冗余】这次调用专属的 `raw/` 目录不会被这次进程自己清理，
    // 这是**有意的**：它是这次 pull 真正对外发布的持久位置。
    //
    // 🔴 2026-09-08 复核（第五轮）指出上一版这里的括号写宽了——"ArtifactCompleted/
    // pull_result.artifacts/journal/context.json 全都指向它"不精确，容易诱导下一个人
    // 把 context 也"修"成指向 raw（那会破坏三层隔离本身的意义）。分开说清楚，各自指向
    // 谁是**设计如此**，不是还没接好线：
    // - `ArtifactCompleted` 事件、`pull_result.artifacts` —— 指向 `raw/`（对外发布的
    //   耐久路径，这两条通道现在说的是同一件事，正是这一整轮修复要达成的属性）。
    // - `context.artifacts`（钩子实际读到的输入）—— **仍然指向 `work/`，不是 raw**，
    //   这是三层隔离本身的要点：钩子只能操作自己的独立副本，不能碰对外发布的原始产物，
    //   `raw/` 从下载完成起就不该再被任何后续步骤写入。
    // - journal —— 不存路径，存的是 `frozen_spec`（冻结的 HookSpec）与逐条产物摘要
    //   （`relativePath`+`digest`），见 [`JournalEntry`]。
    //
    // **不允许为了省磁盘，在进程退出时或下次同一个 job 被 pull 时，隐式地、作为副作用
    // 顺手把 raw/ 删掉**——那会让"ArtifactCompleted/pull_result 说的这个事实是不是稳定"
    // 这条本轮反复在修的属性重新变得不确定。
    //
    // 2026-09-09 更新：磁盘增长问题已经有了一次显式的答案——`run_inner` 末尾调用
    // `hooks::gc::run_gc`，作为一次独立、可关闭、带路径安全守卫的**显式**回收，不是
    // 这里下载完成之后顺手做的事。设计与判据见该模块文件头：按 job 目录 mtime 保留最近
    // K 个，出界的整个 job 目录删除前必须拿到本地执行锁 + 确认 journal 无非终态记录
    // （跟 §53 "动 runner 之前先查 manager 侧活跃 job"是同一个判据在本地磁盘上的版本）；
    // 保留下来的 job 内部只清理老 attempt，raw 目录本身在"热"（仍在最近 K 个之列）的
    // job 内部尚不清理——这是已知、有意接受的范围限制，不是被忽略的边角，见该模块文档。
    let invocation_id = new_pull_id();
    // 🔴 2026-09-09 复核（A8，fix2-reviewer 追时序发现的真实竞态，起初被判成"可接受的
    // 已知限制"，随后更正为阻塞项）：下载阶段（`execute()`，下面很快就会调用）跟本地
    // 执行锁/journal 之间存在一段结构性的无保护窗口——旧代码里锁要等到 `run_client_
    // after_hook` 内部（下载完成之后）才去拿，journal 也是那之后才第一次写。这段窗口
    // 期间：journal 是空的（`journal_has_non_terminal_entry` 天然查不到任何非终态
    // 记录）、锁也没人持有（`try_lock_job` 能拿到）——`hooks::gc` 顶层淘汰的两道闸门
    // 在这段时间里**都会放行**。如果这次下载恰好因为网络停顿导致 `raw/` 目录 mtime
    // 冻结（`dir_max_activity_mtime` 挡得住"持续在写"，挡不住"停顿"），又恰好有 K 个
    // 别的 job 在这段时间被处理，这个正在下载的 job 会被整体删除——这不是概率低，是
    // 这段时间里根本没有任何保护，结构性成立。
    //
    // 修法：**在下载开始之前**就拿本地执行锁，锁语义从"client.after 在执行"变成
    // "这个 job 正在被处理"（下载也算）——一路持有到 `run_client_after_hook` 返回
    // （含它内部现在也会跑的 GC，见 `run_gc` 调用点的注释）。作用域是"这次调用会不会
    // 分配独占 raw/"（`task_will_trigger_client_after`），跟 client.after 钩子最终
    // 有没有真正执行、有没有成功无关——只要会写入 `.forge/local-actions/<job_id>/`，
    // 这段窗口就需要保护。用 flock：进程崩溃时 OS 自动释放，不存在"崩溃留下永久标记、
    // GC 从此不敢删"的问题（跟 marker/lease 方案比，这是选它的关键理由）。
    //
    // 拿不到锁时的处理：**在下载之前就报错退出**，不是先浪费一次下载再发现锁不可用
    // ——跟旧行为（`run_client_after_hook` 内部下载完成后才检查）比，这是一个连带的
    // 正向改善（快速失败），不是这次修复顺带改变的行为契约（"另一个进程正在处理同一个
    // job"这个结论本来就应该尽早报告）。
    let mut job_lock: Option<crate::hooks::journal::JobLock> = None;
    let has_after_plan =
        args.task.is_some() || matches!(args.frozen_client_after, FrozenClientAfter::Spec(_));
    let raw_dir = if has_after_plan
        && task_will_trigger_client_after_with_plan(
            &project_cfg,
            args.task.as_deref(),
            args.variant.as_deref(),
            &args.hooks,
            &args.frozen_client_after,
        )
    {
        match crate::hooks::journal::try_lock_job(&project_root, &job_id)? {
            Some(lock) => job_lock = Some(lock),
            None => {
                eprintln!("✕ 另一个进程正在本机处理同一个 job（{job_id}）的 client.after，本次不会重复执行；等它结束后重试");
                return Ok((ExitCode::NotReady, None));
            }
        }
        let dir = crate::hooks::isolation::isolation_root(&project_root, &job_id, &invocation_id).join("raw");
        tokio::fs::create_dir_all(&dir).await.context("创建下载目标目录失败")?;
        Some(dir)
    } else {
        tokio::fs::create_dir_all(&out_dir)
            .await
            .with_context(|| format!("创建输出目录失败: {}", out_dir.display()))?;
        None
    };
    let download_dir: &Path = raw_dir.as_deref().unwrap_or(&out_dir);
    // 差量基线：只有走独占 raw/ 下载时才需要一个独立的、跨调用持久的基线目录（共享
    // `out_dir` 本身）——普通 pull（download_dir 本来就是 out_dir）不需要，`dest` 自己
    // 已经是持久基线，传 `Some` 反而会画蛇添足地去比较、复制一个跟自己相同的路径
    // （`execute_inner` 里已经用 `baseline_src != dest` 挡掉这种情况，这里传 `None`
    // 只是让"没有独占 raw/"这条路径连这一步比较都不用做）。
    //
    // 🔴 2026-09-08 复核（第三轮）指出的另一个真实缺口：**这个基线只有读、没有写**——
    // 一个工程如果一直只用 `pull --task`（下载只进各自独占的 raw/），共享 `out_dir`
    // 就永远不会被更新，下一次 pull 依然读到空的/陈旧的 `out_dir`，差量因此永远起不了
    // 作用，即使前面已经成功拉过很多次。修法见 `execute_inner` 里
    // `mirror_verified_artifact_to_baseline_dir` 的调用点：每次 `.apk` 产物完成校验
    // （无论是差量组装出来的还是全量下载的），都把验证过的字节 best-effort 镜像回
    // `out_dir`——`out_dir` 因此变成"任意一种 pull 方式，只要最近成功过，就会留下最新
    // 基线"的角色，不再只服务普通 pull。
    //
    // 基线来源本身的可信度——🔴 2026-09-08 复核（第五轮）收窄了这里原来的措辞："只可能是
    // 已经通过校验的完整产物"这句话说得太满，改成带前提的版本：
    //
    // **在我们自己控制的写入路径下**，`out_dir`（`.forge/outputs/`）上的每一次写入（无论
    // 是这次新增的镜像写入还是既有的下载写入）都经过 `network::transport::stage_via_tmp`
    // （HTTP/Iroh 全量下载与差量组装写盘共用同一个函数）——写到跟 `dest` 同目录的
    // pid+序号 tmp 文件，**校验通过才 `rename` 到最终路径**，任何失败都不会碰 `dest`。
    // POSIX `rename` 对已打开的文件描述符是原子的，因此这条路径下并发读者读到的都是某一个
    // 完整生成版本的字节，不会是半成品。**但 `out_dir` 是共享目录，不是我们独占的存储**
    // ——用户或其它工具完全可能在 forge 之外直接改动这个目录下的文件，那种改动不经过
    // `stage_via_tmp`，不受这条原子性保护，我们没有任何机制阻止或探测它。⇒ 这里的种子
    // 只是一份**可验证的优化输入**，不是绝对可信存储；`out_dir` 不能被当成"这份种子内容
    // 一定是对的"的证据。
    //
    // 正因为如此，安全性不依赖种子本身可信——依赖的是**消费方独立重新校验**：`.apk` 差量
    // 组装出的最终字节，`pull::orchestrate::try_delta_inner`（`orchestrate.rs:261-264`）
    // 会重新算一次 `actual_sha256` 跟 manager 下发的 `expected_sha256` 比对，不一致就整体
    // 判 `ChecksumMismatch` 退回全量，**不会把种子内容当成"验过了"直接采信**；全量下载
    // 路径同样重新校验（`network/transport.rs:605-607`，`actual != expected_sha256` 时
    // 丢弃本次下载、不影响已有文件）。种子内容错、缺失、或被外部篡改，最坏结果是这次差量
    // 白跑一趟退回全量（浪费一点比对开销），不会让错误字节被当成"已验证"交付出去。
    let delta_baseline_dir = raw_dir.is_some().then_some(out_dir.as_path());

    let mgr = ManagerClient::new(manager_url);
    let (code, pull_result) = execute(
        args,
        &job_id,
        token,
        &mgr,
        download_dir,
        &state_dir,
        network_mode,
        super::effective_force_relay(args.force_relay, global_force_relay),
        emitter,
        delta_baseline_dir,
    )
    .await?;

    // client.after 触发条件（28 号 §五.2）：① pull 这次整体成功 ② 显式给了 `--task`。
    // 这是本批唯一的触发入口——"pull --task name"不要求这个 job 是用这个 task 提交的，
    // 因此不依赖尚未接通的具名 task 提交链路（见 PullArgs::task 文档注释）。省略 --task
    // 完全不碰这段逻辑，现有 `forge pull` 行为零变化。
    //
    // 2026-09-08 复核历经三轮才收口的一点，值得在这里说清楚：`pull_result.artifacts`
    // 从 `execute()` 返回的那一刻起就已经指向耐久位置——`download_dir` 在会触发
    // client.after 时就是这次调用专属、从不清理的 raw/（见上面 `raw_dir` 那段大段注释），
    // 不再是"先下载到某个临时/共享位置，事后再复制到别处才算数"。`run_client_after_hook`
    // 返回的 `Some(raw_artifacts)` 因此现在**恒等于**调用它之前的 `pull_result.artifacts`
    // ——不是因为这一步变成了摆设，是因为它原本要解决的问题（"耐久路径要到发布完成才
    // 确定"）已经在更早的下载阶段解决了，这里的替换是一个证明了安全的无操作，不是被
    // 遗忘的死代码：`run_client_after_hook` 依然可能因为早退分支（task 不存在/没配置
    // client.after/远端未成功/锁被占用/预算超限）返回 `None`，那些分支下 `pull_result`
    // 必须保持原样，这条判断仍然是必要的防线，只是"替换"这一步不再改变任何字节。
    let result: Result<(ExitCode, Option<PullResult>)> = async {
        if args.task.is_none() && !matches!(args.frozen_client_after, FrozenClientAfter::Spec(_)) {
            // 函数最开头已经拦过"rerun/hook 但没给 --task"的独立 pull 组合，resume 也已经在更上面
            // 短路返回过——走到这里说明既没传 --task、也没有冻结的 client.after，正常的"什么都不做"分支。
            return Ok((code, pull_result));
        }
        if code != ExitCode::Success {
            // pull 本身没有整体成功——不执行钩子（28 号 §四："拉取/校验保持succeeded，
            // 既有pull失败退出码，client.after不执行"），原样透传 pull 的退出码，不覆盖
            // 成别的。
            return Ok((code, pull_result));
        }
        let mut pull_result = pull_result
            .expect("code==Success 时 execute() 必然返回 Some(PullResult)（见 pull::result::PullResult 文件头契约）");
        let (hook_code, raw_artifacts) = run_client_after_hook_with_options(
            &project_root,
            &project_cfg,
            args.task.as_deref(),
            args.variant.as_deref(),
            &pull_result,
            emitter,
            args.rerun_hooks,
            &args.hooks,
            &args.frozen_client_after,
            &args.frozen_variant_plugins,
            args.trigger == crate::pull::observation::PullTrigger::Manual,
            job_lock,
        )
        .await?;
        if let Some(raw_artifacts) = raw_artifacts {
            pull_result.artifacts = raw_artifacts;
        }
        Ok((hook_code, Some(pull_result)))
    }
    .await;

    result
}

/// 统一解析本次 pull 应执行的 `client.after` 钩子规格（支持冻结计划、`--variant` 与 CLI 覆盖）。
/// 返回 `Err` 表示配置或用户输入错误（调用方映射为 `ExitCode::Usage`）。
fn resolve_pull_client_after_spec(
    project_cfg: &ProjectConfig,
    task_name: Option<&str>,
    variant: Option<&str>,
    hook_overrides: &crate::cli::task::HookOverrideArgs,
    frozen: &FrozenClientAfter,
) -> std::result::Result<Option<crate::config::project::HookSpec>, String> {
    match frozen {
        FrozenClientAfter::None => return Ok(None),
        FrozenClientAfter::Spec(spec) => {
            if let Err(err) = crate::config::project::validate_hooks_only(std::slice::from_ref(spec)) {
                return Err(format!("冻结的 client.after 钩子校验失败: {err:#}"));
            }
            return Ok(Some(spec.clone()));
        }
        FrozenClientAfter::Unset => {}
    }

    let Some(task_name) = task_name else {
        return Ok(None);
    };

    let Some(task) = project_cfg.tasks.get(task_name) else {
        let mut near: Vec<_> = project_cfg
            .tasks
            .keys()
            .filter(|key| key.eq_ignore_ascii_case(task_name))
            .cloned()
            .collect();
        near.sort();
        return if near.is_empty() {
            Err(format!("未定义 task: {task_name}"))
        } else {
            Err(format!(
                "未定义 task: {task_name}（名称区分大小写）；是否指 {}？",
                near.join("、")
            ))
        };
    };

    let extract_after = |resolved: &crate::config::project::TaskConfig| -> std::result::Result<Option<crate::config::project::HookSpec>, String> {
        let mut hooks = resolved
            .normalized_hooks()
            .map_err(|err| format!("钩子配置解析失败: {err:#}"))?;
        hook_overrides
            .apply(&mut hooks)
            .map_err(|err| format!("钩子 CLI 覆盖解析失败: {err:#}"))?;
        crate::config::project::validate_hooks_only(&hooks)
            .map_err(|err| format!("钩子 CLI 覆盖之后超出预算: {err:#}"))?;
        Ok(hooks
            .into_iter()
            .find(|h| h.on == HookOn::Client && h.phase == HookPhase::After))
    };

    if !task.has_variants() {
        if let Some(v) = variant {
            return Err(format!("task `{task_name}` 未定义 variants，不能使用 --variant {v}"));
        }
        return extract_after(task);
    }

    if let Some(v) = variant {
        let resolved = task
            .resolve_variant(v)
            .map_err(|err| format!("{err:#}"))?;
        return extract_after(&resolved);
    }

    // 定义了 variants 但未传 --variant（例如 `forge pull --task ios-device-ipa <jobId>`）：
    // 若所有变体展开后的 client.after 一致则直接复用；若不同变体后处理不同则要求显式传 --variant。
    let mut common: Option<Option<crate::config::project::HookSpec>> = None;
    for v_name in task.variants.keys() {
        let resolved = task
            .resolve_variant(v_name)
            .map_err(|err| format!("{err:#}"))?;
        let spec = extract_after(&resolved)?;
        match &common {
            None => common = Some(spec),
            Some(prev) if prev == &spec => {}
            Some(_) => {
                return Err(format!(
                    "task `{task_name}` 的不同变体配置了不同的 client.after，请通过 --variant <NAME> 显式指定"
                ));
            }
        }
    }
    Ok(common.flatten())
}

fn task_will_trigger_client_after_with_plan(
    project_cfg: &ProjectConfig,
    task_name: Option<&str>,
    variant: Option<&str>,
    hook_overrides: &crate::cli::task::HookOverrideArgs,
    frozen: &FrozenClientAfter,
) -> bool {
    matches!(
        resolve_pull_client_after_spec(project_cfg, task_name, variant, hook_overrides, frozen),
        Ok(Some(_))
    )
}

#[cfg_attr(not(test), allow(dead_code))]
fn task_will_trigger_client_after(project_cfg: &ProjectConfig, task_name: &str, hook_overrides: &crate::cli::task::HookOverrideArgs) -> bool {
    task_will_trigger_client_after_with_plan(
        project_cfg,
        Some(task_name),
        None,
        hook_overrides,
        &FrozenClientAfter::Unset,
    )
}

/// 查询当前进程对 SIGHUP 的处置是不是 `SIG_IGN`——**必须在调用方注册 `tokio::signal::
/// unix::signal(SignalKind::hangup())` 之前调用**：那个注册本身会用 `sigaction` 装上
/// tokio 自己的 handler，把继承来的（比如 `nohup` 设置的）`SIG_IGN` 整个覆盖掉，之后
/// 再查就查不到原始值了——查询和注册的先后顺序是这个函数存在意义的一部分，不是可以
/// 随便调换的实现细节。
///
/// 用 `sigaction(signum, NULL, &mut oldact)` 只读查询：POSIX 规定第二个参数传 `NULL`
/// 时不改变当前处置，只把原来的值填进第三个参数——不会有"查询本身把处置改掉"这种
/// 副作用。
#[cfg(unix)]
fn sighup_disposition_is_ignored() -> bool {
    unsafe {
        let mut oldact: libc::sigaction = std::mem::zeroed();
        // 查询失败不应该发生（`SIGHUP` 是标准信号，`sigaction` 查询不会因为信号本身
        // 无效而失败）——万一真的失败，保守按"没有被忽略"处理，走回原来注册 handler
        // 的路径，不能因为一次查询失败就意外放弃对 HUP 的响应能力。
        if libc::sigaction(libc::SIGHUP, std::ptr::null(), &mut oldact) != 0 {
            return false;
        }
        oldact.sa_sigaction == libc::SIG_IGN
    }
}

/// `sighup` 为 `None`（当前进程继承了 SIGHUP=SIG_IGN，见 [`sighup_disposition_is_ignored`]）
/// 时返回一个永远不会 resolve 的 future——在 `tokio::select!` 里让这个分支永远选不中，
/// 效果正好是"不响应 HUP"这条要求本身要的东西，不需要额外的 `if` guard 去关闭分支。
#[cfg(unix)]
async fn recv_optional_signal(sig: Option<&mut tokio::signal::unix::Signal>) {
    match sig {
        Some(sig) => {
            sig.recv().await;
        }
        None => std::future::pending::<()>().await,
    }
}

/// `pull --task NAME` 的 client.after 编排（28 号 §五.2）：查 task 配置 → 找 client.after
/// 槽（没有就按普通拉取收尾）→ 拿本地执行锁 → 建 raw/work/result 隔离目录 → 组装
/// context.json → 调执行核 → 写 journal → 把结果映射成退出码。
///
/// 这里直接用 `Emitter`——`hooks::exec`/`hooks::isolation`/`hooks::journal` 三层刻意不
/// 依赖它（见 `hooks::exec::run_hook` 文档："不直接依赖 cli::output::Emitter，让执行核
/// 跟 CLI 输出路由解耦"），CLI 输出路由属于这一层（`cli::pull`）的职责，不是 `hooks::`
/// 模块的职责——这正是把这段编排逻辑放在这里而不是塞进 `hooks::` 的理由。
#[cfg_attr(not(test), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
async fn run_client_after_hook(
    project_root: &Path,
    project_cfg: &ProjectConfig,
    task_name: &str,
    pull_result: &PullResult,
    emitter: Emitter,
    rerun_hooks: bool,
    hook_overrides: &crate::cli::task::HookOverrideArgs,
    pre_acquired_lock: Option<crate::hooks::journal::JobLock>,
) -> Result<(ExitCode, Option<Vec<ArtifactRef>>)> {
    run_client_after_hook_with_options(
        project_root,
        project_cfg,
        Some(task_name),
        None,
        pull_result,
        emitter,
        rerun_hooks,
        hook_overrides,
        &FrozenClientAfter::Unset,
        &std::collections::BTreeMap::new(),
        true,
        pre_acquired_lock,
    )
    .await
}

#[allow(clippy::too_many_arguments)] // 同 `execute`/`run_hook` 那几处已有先例，见各自旁的注释
async fn run_client_after_hook_with_options(
    project_root: &Path,
    project_cfg: &ProjectConfig,
    task_name: Option<&str>,
    variant: Option<&str>,
    pull_result: &PullResult,
    emitter: Emitter,
    rerun_hooks: bool,
    hook_overrides: &crate::cli::task::HookOverrideArgs,
    frozen_client_after: &FrozenClientAfter,
    frozen_variant_plugins: &std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<String, serde_json::Value>,
    >,
    emit_terminal_event: bool,
    pre_acquired_lock: Option<crate::hooks::journal::JobLock>,
) -> Result<(ExitCode, Option<Vec<ArtifactRef>>)> {
    let task_label = task_name
        .map(|name| format!("task {name}"))
        .unwrap_or_else(|| "动态命令".to_string());
    let spec = match resolve_pull_client_after_spec(
        project_cfg,
        task_name,
        variant,
        hook_overrides,
        frozen_client_after,
    ) {
        Ok(Some(spec)) => spec,
        Ok(None) => {
            emitter.human_stdout(format!("· {task_label} 没有配置 client.after，本次只是普通拉取"));
            return Ok((ExitCode::Success, None));
        }
        Err(msg) => {
            eprintln!("✕ {msg}");
            return Ok((ExitCode::Usage, None));
        }
    };
    let spec = &spec;

    // 28 号 §三："after输入集合非空才执行"——这份产物清单就是 PullResult 全部产物（没有
    // 第二层筛选：task 配置里的 `artifacts` glob 是唯一的输入选择器，它决定远端收集什么，
    // 收集到的就是 PullResult 里的；这里不做二次筛选）。正常情况下一次成功的 pull 必然
    // 至少有一个产物（`execute_inner` 早就在 `snapshot.artifacts.is_empty()` 那步拦下了
    // 空产物的 job），这里的检查是防御性的，不是期待它常态触发。
    if pull_result.artifacts.is_empty() {
        eprintln!("✕ {task_label} 配置了 client.after，但这次没有可用作输入的产物（前置条件不满足）");
        return Ok((ExitCode::Usage, None));
    }

    // 2026-09-08 复核 F11："pull exit0 不等于远端成功"——之前这里完全不看远端 job 的真实
    // 状态：只要 job_secret/runner/artifacts 三样齐了就当成"可以跑 client.after"，哪怕这个
    // job 实际状态是 Failed/Expired/Canceled（还带着部分/陈旧产物）。context.json 的
    // `precedingResult.status` 曾经无条件硬编码成 `"succeeded"`——不是"读了这个字段发现是
    // succeeded"，是压根不读，字面量写死。28 号 §四明确要求
    // "runner.before/main/after"失败时"沿用远端构建失败退出码，不覆盖为本地6"——这里补上
    // 这道把关：不是 Succeeded 就拒绝执行任何钩子脚本，用 `ExitCode::RemoteFailure` 而不是
    // `LocalActionFailed`（这不是本地失败，是远端本来就没成功）。
    //
    // 只在这条 client.after 路径上把关，**不改变普通 `forge pull`（无 `--task`）的既有
    // 行为**——那条路径本来就允许拉取任意状态 job 的产物（比如调试一次失败构建留下的部分
    // 产物），改成全局拒绝是比这次要修的问题更大的行为变化，不在这次修复范围。
    if pull_result.status != forge_proto::generated::build_snapshot::BuildSnapshotStatus::Succeeded {
        eprintln!(
            "✕ {task_label} 配置了 client.after，但这个 job 的远端状态是 {:?}，不是 Succeeded——不会对着一个没有真正成功的构建执行本地后处理脚本",
            pull_result.status
        );
        return Ok((ExitCode::RemoteFailure, None));
    }

    if rerun_hooks {
        // 28 号 §五.2："提示外部副作用可能重复"——这条警告必须在真正执行任何脚本之前
        // 打出来，不能等失败了才说。
        eprintln!("⚠ 重新执行 client.after（{task_label}）——如果上一次已经产生过外部副作用（比如签名产物已经分发/装机），这次可能会重复触发；重跑不是分布式 exactly-once 承诺");
    }

    // 28 号 §五.2："同一个job的本地恢复加锁，防两个前台同时执行"。拿不到锁必须让用户
    // 看到明确原因——不是静默跳过（会被误当成"什么都没发生的成功"），也不是崩。
    //
    // 2026-09-09（A8）：优先用调用方已经在下载开始之前拿到的锁（`pre_acquired_lock`），
    // 不重新 `try_lock_job`——同一个 job 在同一进程里对同一把 flock 再拿一次会失败
    // （`try_lock_job_同一个job第二次拿锁失败` 钉死的语义），如果这里无条件重新拿锁，
    // 已经成功从 `run_inner` 传进来的那把锁反而会导致这里误判成"锁被占用"而拒绝执行。
    // 只有 `pre_acquired_lock` 是 `None`（`task_will_trigger_client_after` 在调用方
    // 判断为假，没有提前拿锁——见本函数签名处的文档）时才退回旧行为：现拿一次。
    //
    // 🔴 2026-09-09 第三轮复核确认：**按当前两处判断逻辑（`task_will_trigger_client_after`
    // 与本函数下面 `task.normalized_hooks()` 之后的实际判定）完全一致，这条 `None` 分支
    // 目前不可达**——没有专门补测试去证明"不可达"这件事本身（那没有意义）。**留着它
    // 不是死代码，是防御性的**：这两处判断逻辑一旦以后被改得不再同步（比如
    // `task_will_trigger_client_after` 漏判了 CLI 覆盖的某种新形态），这条分支就是
    // 唯一还能兜底拿锁的地方——删掉它，届时会退化回 A8 修复之前的洞（下载期间无锁）。
    let _lock = match pre_acquired_lock {
        Some(lock) => lock,
        None => {
            let Some(lock) = crate::hooks::journal::try_lock_job(project_root, &pull_result.job_id)? else {
                eprintln!(
                    "✕ 另一个进程正在本机处理同一个 job（{}）的 client.after，本次不会重复执行；等它结束后重试",
                    pull_result.job_id
                );
                return Ok((ExitCode::NotReady, None));
            };
            lock
        }
    };

    let mut journal = crate::hooks::journal::Journal::load(project_root, &pull_result.job_id)?;

    // 2026-09-09 F3（陈旧执行警告）：无论上一次的钩子子进程是怎么变成孤儿的——关闭终端
    // （SIGHUP）、SIGKILL、进程崩溃、系统断电——这里都补一道独立的事后检测，不依赖
    // 本函数下面那段信号层面的处理（SIGHUP/SIGTERM 转取消）。两者互补而不是谁替代
    // 谁：信号处理只能覆盖"可捕获的终止"，SIGKILL/进程崩溃/系统断电这类不可捕获的
    // 终止永远盖不到——① SIGKILL 等信号本身就无法被任何用户态代码捕获处理；② forge
    // 自己被 SIGKILL 时也没有代码在运行，不存在"来得及清理"这回事。这条警告因此不是
    // 信号处理的"补丁"，是独立生效、覆盖面更广的检测手段。
    //
    // 🔴 扫描范围必须是这个槽（on=Client, phase=After）里【全部】未确认终态的历史记录，
    // 不能只看最新一条——真实场景可能是 att_1=Running（那次真的被 SIGKILL 卡死）之后
    // att_2=Succeeded（后来重跑成功了），只看 `latest_attempt()` 会被新的成功掩盖旧的
    // 不确定性，看不出 att_1 那次其实可能还有一个孤儿子进程在跑。
    //
    // 🔴 措辞上"拿到了本地执行锁"只证明上一次的【控制进程】（forge 自己）不在了，证明
    // 不了上一次的【钩子子进程】已经退出——两者是完全独立的进程，`fd_lock` 锁的是 forge
    // 自己的锁文件，从来没有以任何方式追踪过钩子子进程的生死。不能把"锁已释放"说成
    // "旧执行已经结束"。
    //
    // 🔴 `result/` 目录是空的也照样警告——目录空只说明这次 attempt 没有产出任何 result
    // 文件（钩子可能还没跑到写文件那一步，或者压根不写文件），不能反推"没有副作用"：
    // 副作用完全可能只发生在子进程自己的执行过程里（比如已经把签名产物上传出去了），
    // 不会必然在 result/ 里留痕。
    let stale_attempts: Vec<&str> = journal
        .entries
        .iter()
        .filter(|e| e.on == HookOn::Client && e.phase == HookPhase::After)
        // 2026-09-09 复核：这条判断必须跟 hooks::gc 共用同一个方法
        // （`JournalStatus::is_unconfirmed`），不能各自维护一份等价的 `matches!`——
        // 两处一旦分叉，其中一处漏掉 `Unknown` 这类状态时不会有任何东西报错，
        // 参见 `JournalStatus::is_unconfirmed` 的文档。
        .filter(|e| e.status.is_unconfirmed())
        .map(|e| e.attempt_id.as_str())
        .collect();
    if !stale_attempts.is_empty() {
        // 2026-09-09 复核（A3）：措辞必须对 is_unconfirmed() 覆盖的全部三个状态
        // （Pending/Running/Unknown）都成立，不能只讲得通其中一种。上一版原话
        // "旧子进程可能仍在运行"对 Pending 是假陈述——Pending 是"写下这条记录之后、
        // 真正 spawn 子进程之前就崩溃"，那次执行可能从未启动，根本不存在一个"仍在
        // 运行的子进程"。Pending 在当前生产代码路径上不可达（唯一构造点是
        // `journal.rs` 里的单测，正常流程写完 Pending 后几乎立刻转 Running），
        // 不阻塞交付，但只要 `is_unconfirmed()` 的定义包含它，这句话就必须对它也
        // 说得通——不能因为"当前走不到"就允许一句假话留在这里等下一个人踩。
        let message = format!(
            "这个 job 的 client.after 有 {} 个之前未确认终态的尝试（{}）——刚才拿到的本地执行锁只能证明上一个控制进程已经不在了，不能证明上一次的本地执行状态是安全的：可能从未真正启动（进程在写下这条记录之后、真正 spawn 子进程之前就崩溃了），也可能是子进程仍在运行（被 SIGKILL/进程崩溃/系统断电中断）——两种情况都无法排除已经产生过外部副作用，比如已经把产物签名/上传出去（即使对应的 result/ 目录是空的，也不能反推没有副作用）",
            stale_attempts.len(),
            stale_attempts.join("、")
        );
        eprintln!("⚠ {message}");
        // 跟 `cli::run` 里 `LOG_STREAM_INTERRUPTED` 同一套既有约定（eprintln! + 对应的
        // `IdeEvent::Warning`，不发明第二种"警告"的表达方式——§67）：human 模式下这条
        // 只走 stderr，machine 模式下消费方还需要一条结构化事件才能拿到同样的信息，
        // 不能让机器面读者只能靠 grep 人类可读文案。
        emitter.event(&IdeEvent::Warning(WarningEvent {
            job_id: Some(pull_result.job_id.clone()),
            code: "CLIENT_AFTER_STALE_EXECUTION".to_string(),
            message,
            retryable: false,
            action_hint: Some("确认上一次的本地执行是否已经安全结束（是否曾经启动、子进程是否仍在运行、是否已产生外部副作用）后再继续；无法确认时不要假设它已经安全结束".to_string()),
        }));
    }

    let attempt_id = journal.next_attempt_id(HookOn::Client, HookPhase::After);
    let plan_digest = plan_digest_for(spec);
    // 2026-09-08 复核（第二轮）F9："hash 不是计划快照"——除了 plan_digest 这个哈希，
    // 把这次实际生效的 HookSpec（CLI 覆盖已经应用之后的那一份）与本次输入产物的逐条摘要
    // 一起冻结进 journal，四处 `JournalEntry` 构造（pending/running-逐步/终态）共用同一份，
    // 不是只有最后终态那条记录才有——中途被杀之后，`--resume-hooks` 读到的 Running 记录
    // 应该跟终态记录一样能回答"这次到底跑的是什么、处理了哪些产物"，不能因为进程死在
    // 中间就少了这些信息。
    let frozen_spec = spec.clone();
    let artifact_digests: Vec<crate::hooks::journal::ArtifactDigestEntry> = pull_result
        .artifacts
        .iter()
        .map(|a| crate::hooks::journal::ArtifactDigestEntry { relative_path: a.relative_path.clone(), digest: a.digest.clone() })
        .collect();

    // `iso_root` 仍然按 attempt_id 分层——它只用来放 `work/`/`result/`（钩子读写的副本、
    // 钩子的衍生产物目录），这两者天然属于"这一次 attempt"，跟"raw 在哪"是两个问题：
    // raw（`pull_result.artifacts[].path`）已经在下载阶段就定好了，见上面的大段注释。
    let iso_root = crate::hooks::isolation::isolation_root(project_root, &pull_result.job_id, &attempt_id);
    let dirs = crate::hooks::isolation::prepare_isolation_dirs(&iso_root)?;
    let work_artifacts = crate::hooks::isolation::publish_work(&dirs, &pull_result.artifacts)?;
    // 见本函数文档注释："Some(..) 内容恒等于调用它之前的 pull_result.artifacts"——raw 已经
    // 耐久，这里不需要（也没有）再复制出一份不同的路径。
    let raw_artifacts = pull_result.artifacts.clone();

    let context = HookContext {
        schema_version: crate::hooks::context::CONTEXT_SCHEMA_VERSION,
        on: HookOn::Client,
        phase: HookPhase::After,
        task_name: task_name.map(str::to_string),
        // 拿不到（`report::meta` 未初始化的测试/边缘场景）时合成一个本地占位调用 id——
        // 跟"job_id/execution_id 拿不到就 None"不同：`invocation_id` 是 `Context` 的必填
        // `String` 字段（不是 `Option`），这个字段本来就代表"这次本地调用"，本地合成一个
        // 值不是编造远端事实，跟"绝不编占位 ID"针对的是 job_id/execution_id 那类远端权威
        // 标识，不是同一类字段。
        invocation_id: current_invocation_id().unwrap_or_else(|| format!("inv_local_{}", unix_millis())),
        attempt_id: attempt_id.clone(),
        job_id: Some(pull_result.job_id.clone()),
        execution_id: pull_result.execution_id.clone(),
        project_root: project_root.display().to_string(),
        // client.after 的前置是"pull 这一步成功"（远端 succeeded 且清单已完整校验），
        // 不是整个远端 job 的终态——同一个 exit_code/signal 语义不适用于"pull"这个动作
        // 本身，这里如实置 None，只有 status 说明"前一步成功了"。
        preceding_result: Some(PrecedingResult { status: Some("succeeded".to_string()), exit_code: None, signal: None }),
        artifacts: work_artifacts,
        artifact_state: ArtifactState::Verified,
        result_dir: Some(dirs.result.display().to_string()),
        plan_digest: plan_digest.clone(),
    };
    let context_file = context.write_to_dir(&iso_root)?;

    let created_at_ms = unix_millis();
    journal.upsert(crate::hooks::journal::JournalEntry {
        on: HookOn::Client,
        phase: HookPhase::After,
        attempt_id: attempt_id.clone(),
        status: crate::hooks::journal::JournalStatus::Running,
        plan_digest: plan_digest.clone(),
        frozen_spec: Some(frozen_spec.clone()),
        artifact_digests: artifact_digests.clone(),
        steps: vec![],
        created_at_ms,
        updated_at_ms: created_at_ms,
    });
    journal.save(project_root, &pull_result.job_id)?;

    emitter.human_stdout(format!("▶ 执行 client.after（{task_label}, attempt={attempt_id}）"));
    let hook_started_at = std::time::Instant::now();

    let cancel = tokio_util::sync::CancellationToken::new();
    // 2026-09-09 F3："关终端 ⇒ forge 死 ⇒ hook 子进程因为 setpgid(0,0) 在另一个进程组，
    // 收不到那个信号 ⇒ 存活成孤儿"（真机实测：`ps` 观察到 hook 子进程 PPID 变成 1，
    // 仍在跑）——原来只监听 Ctrl-C（SIGINT），真实终端关闭（PTY 挂断）和 `kill` 默认
    // 发的都是 SIGHUP/SIGTERM，两者都没有任何处理，forge 直接以默认动作终止进程，
    // 子进程组从未被通知，变成孤儿继续跑。
    //
    // 🔴 信号监听必须在这里、在下面 spawn 钩子子进程之前就注册完成，不能有"进程已经
    // 起来、监听还没装好"的窗口——`tokio::signal::unix::signal(...)` 本身在调用的那
    // 一刻就完成 OS 级注册（底层是同步的 `sigaction`，不是等 `.recv().await` 被 poll
    // 到才注册），所以这里在 `tokio::spawn` 之前、在当前任务上同步调用它，不把注册也
    // 塞进 spawn 出去的 future 里（那样注册时机会依赖 tokio 调度器什么时候第一次
    // poll 它，不能保证先于下面 `run_hook` 里的子进程 spawn）。
    //
    // 🔴 2026-09-09 补：注册 HUP 监听之前必须先查当前进程对 SIGHUP 的处置是不是
    // `SIG_IGN`——不查会反转 `nohup` 的语义。`nohup forge pull ... &` 在 exec 之前把
    // SIGHUP 设成 `SIG_IGN`（POSIX `nohup` 的定义行为），这个处置在 exec 后按 POSIX
    // 规则原样保留；但 `tokio::signal::unix::signal(SignalKind::hangup())` 底层用
    // `sigaction` 装自己的 handler，这一步本身会把继承来的 `SIG_IGN` **整个覆盖掉**
    // ——不查就无条件注册，会让"用户明确要求关终端也继续跑"变成"关终端反而被取消"，
    // 是反向的行为改变，不是"多了一个功能"。❌ 不能用 `isatty` 代替这个判断——重定向
    // stdout 的普通前台命令也可能该响应 HUP，`isatty` 测的是"连没连终端"，不是"这个
    // HUP 该不该被响应"，两者不等价。⚠️ SIGTERM 不适用这条：TERM 就是"请你终止"，
    // 没有"继承忽略"这个语义，无 TTY 也该优雅取消，因此下面 SIGTERM 的注册不做同样
    // 的前置查询。
    #[cfg(unix)]
    let mut sighup = if sighup_disposition_is_ignored() {
        None
    } else {
        Some(tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).context("注册 SIGHUP 监听失败")?)
    };
    #[cfg(unix)]
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).context("注册 SIGTERM 监听失败")?;
    let watcher = {
        let cancel = cancel.clone();
        // 跟 `cli/attach.rs`/`cli/run.rs` 同一模式：收到终止信号时翻转 token，
        // `run_hook` 内部的 select 循环会观察到并走 TERM→宽限→KILL 收尾。
        //
        // 🔴 作用域限定在这次前台 client.after 调用，不是注册一个全局/daemon 级信号
        // 处理器：这个 watcher task 只在 `run_client_after_hook` 这一次函数调用期间
        // 存在（函数末尾 `watcher.abort()` 主动终止它）。`tokio::signal::unix::
        // signal(...)` 底层确实是进程级的 `sigaction`（tokio 在内部对同一信号的多次
        // 注册做多路复用），但只有**这个 watcher task 还活着**的时候，收到的信号才会
        // 被翻译成 `cancel.cancel()`；task 被 abort 之后，这次注册留下的只是"该信号
        // 会被 tokio 运行时接住、不会用默认动作杀死进程"这条通用行为——这本来就是
        // `tokio::signal::ctrl_c()` 从最初就有的副作用，SIGHUP/SIGTERM 现在只是加入
        // 了同一套既有机制，不是新增一种全局效应。若某天这个进程在 `run_client_
        // after_hook` 返回之后还要继续跑别的阶段，那个阶段需要知道"默认 HUP/TERM
        // 终止动作已经被 tokio 接管过"这个事实、自行决定要不要继续消费信号——当前
        // `forge pull` 这条命令里，本函数是整个进程生命周期最后一段有意义的工作，
        // 返回后进程很快退出，不存在"后续阶段被这次注册意外影响"的真实场景，因此
        // 没有为这种情况另外设计生命周期管理，如实记在这里而不是假装已经处理。
        tokio::spawn(async move {
            #[cfg(unix)]
            {
                tokio::select! {
                    result = tokio::signal::ctrl_c() => { if result.is_ok() { cancel.cancel(); } }
                    // `sighup` 为 `None`（继承了 SIG_IGN）时这个分支永远 pending，
                    // 不会被选中——不需要额外的 `if` guard，选不中就是"不响应 HUP"
                    // 这条要求本身要的效果。
                    _ = recv_optional_signal(sighup.as_mut()) => { cancel.cancel(); }
                    _ = sigterm.recv() => { cancel.cancel(); }
                }
            }
            #[cfg(not(unix))]
            {
                if tokio::signal::ctrl_c().await.is_ok() {
                    cancel.cancel();
                }
            }
        })
    };

    let mut collected_steps: Vec<crate::hooks::context::StepResult> = Vec::new();
    let job_id_for_events = pull_result.job_id.clone();

    enum AfterExecOutcome {
        Script(std::result::Result<crate::hooks::exec::HookRunOutcome, crate::hooks::exec::HookExecError>),
        Plugin {
            status: crate::hooks::journal::JournalStatus,
            exit_code: ExitCode,
            summary: String,
        },
    }

    let exec_outcome = if let Some(plugin_name) = spec.plugin.as_deref() {
        // FPP v2 `artifact.process` 隔离核执行（与传统 script 共享同一把 JobLock、raw/work/result 与 Journal）
        let effective_variant_plugins: std::collections::BTreeMap<
            String,
            std::collections::BTreeMap<String, serde_json::Value>,
        > = if !frozen_variant_plugins.is_empty() {
            frozen_variant_plugins.clone()
        } else if let (Some(t), Some(v)) = (task_name, variant) {
            project_cfg
                .tasks
                .get(t)
                .and_then(|tc| tc.variants.get(v))
                .map(|vc| vc.plugins.clone())
                .unwrap_or_default()
        } else {
            Default::default()
        };

        let action_desc = spec
            .action
            .as_deref()
            .map(|a| format!("{plugin_name}:{a}"))
            .unwrap_or_else(|| plugin_name.to_string());
        emitter.human_stdout(format!("  → 插件 artifact.process（{action_desc}）开始"));
        emitter.event(&IdeEvent::HookStepStarted(HookStepStartedEvent {
            job_id: Some(job_id_for_events.clone()),
            on: HookOn::Client,
            phase: HookPhase::After,
            step_index: 0,
            attempt_id: attempt_id.clone(),
        }));
        let step_started = std::time::Instant::now();
        let plugin_res = crate::plugins::run_artifact_process(
            project_root,
            project_cfg,
            plugin_name,
            spec.action.as_deref(),
            spec.timeout_secs.into(),
            &pull_result.job_id,
            task_name,
            variant,
            &attempt_id,
            &dirs.work,
            &dirs.result,
            &context.artifacts,
            Some(&effective_variant_plugins),
            emitter,
            &cancel,
        )
        .await;
        let duration_ms = step_started.elapsed().as_millis() as u64;
        let result_dir_str = Some(dirs.result.display().to_string());

        match plugin_res {
            Ok((deliverables_path, doc, plugin_summary)) => {
                let step = crate::hooks::context::StepResult {
                    on: HookOn::Client,
                    phase: HookPhase::After,
                    step_index: 0,
                    exit_code: Some(0),
                    signal: None,
                    timed_out: false,
                    canceled: false,
                    duration_ms,
                    result_dir: result_dir_str.clone(),
                };
                collected_steps.push(step);
                emitter.human_stdout(format!(
                    "  ✓ 插件 artifact.process（{action_desc}）完成（{duration_ms}ms，产出 {} 个交付物）",
                    doc.items.len()
                ));
                if let Some(s) = plugin_summary.as_deref()
                    && !s.trim().is_empty()
                {
                    emitter.human_stdout(format!("  · 摘要: {}", s.trim()));
                }
                for item in &doc.items {
                    emitter.human_stdout(format!(
                        "  → 交付物 [{}] ({}): {}",
                        item.id, item.kind, item.path
                    ));
                }
                emitter.human_stdout(format!("  → 交付清单: {}", deliverables_path.display()));
                emitter.event(&IdeEvent::HookStepFinished(HookStepFinishedEvent {
                    job_id: Some(job_id_for_events.clone()),
                    on: HookOn::Client,
                    phase: HookPhase::After,
                    step_index: 0,
                    attempt_id: attempt_id.clone(),
                    exit_code: Some(0),
                    signal: None,
                    duration_ms,
                    result_dir: result_dir_str,
                }));
                AfterExecOutcome::Plugin {
                    status: crate::hooks::journal::JournalStatus::Succeeded,
                    exit_code: ExitCode::Success,
                    summary: format!("✓ client.after 插件 `{action_desc}` 完成"),
                }
            }
            Err(crate::plugins::InvokeError::Canceled) => {
                let step = crate::hooks::context::StepResult {
                    on: HookOn::Client,
                    phase: HookPhase::After,
                    step_index: 0,
                    exit_code: None,
                    signal: Some(2),
                    timed_out: false,
                    canceled: true,
                    duration_ms,
                    result_dir: result_dir_str.clone(),
                };
                collected_steps.push(step);
                emitter.event(&IdeEvent::HookStepFinished(HookStepFinishedEvent {
                    job_id: Some(job_id_for_events.clone()),
                    on: HookOn::Client,
                    phase: HookPhase::After,
                    step_index: 0,
                    attempt_id: attempt_id.clone(),
                    exit_code: None,
                    signal: Some(2),
                    duration_ms,
                    result_dir: result_dir_str,
                }));
                AfterExecOutcome::Plugin {
                    status: crate::hooks::journal::JournalStatus::Canceled,
                    exit_code: ExitCode::Canceled,
                    summary: format!("✕ client.after 插件 `{action_desc}` 已取消"),
                }
            }
            Err(crate::plugins::InvokeError::Failed(err)) => {
                let step = crate::hooks::context::StepResult {
                    on: HookOn::Client,
                    phase: HookPhase::After,
                    step_index: 0,
                    exit_code: Some(1),
                    signal: None,
                    timed_out: false,
                    canceled: false,
                    duration_ms,
                    result_dir: result_dir_str.clone(),
                };
                collected_steps.push(step);
                emitter.event(&IdeEvent::HookStepFinished(HookStepFinishedEvent {
                    job_id: Some(job_id_for_events.clone()),
                    on: HookOn::Client,
                    phase: HookPhase::After,
                    step_index: 0,
                    attempt_id: attempt_id.clone(),
                    exit_code: Some(1),
                    signal: None,
                    duration_ms,
                    result_dir: result_dir_str,
                }));
                AfterExecOutcome::Plugin {
                    status: crate::hooks::journal::JournalStatus::Failed,
                    exit_code: ExitCode::LocalActionFailed,
                    summary: format!("✕ client.after 插件 `{action_desc}` 失败: {err:#}"),
                }
            }
        }
    } else {
        let run_result = crate::hooks::exec::run_hook(
            spec,
            &context,
            &context_file,
            project_root,
            |stream, seq, line| {
                emitter.human_stdout(format!("  [hook] {line}"));
                emitter.event(&IdeEvent::Log(LogEvent::client(stream, seq, &line)));
            },
            |step_index| {
                emitter.human_stdout(format!("  → 步骤 {step_index} 开始"));
                emitter.event(&IdeEvent::HookStepStarted(HookStepStartedEvent {
                    job_id: Some(job_id_for_events.clone()),
                    on: HookOn::Client,
                    phase: HookPhase::After,
                    step_index,
                    attempt_id: attempt_id.clone(),
                }));
            },
            |result| {
                collected_steps.push(result.clone());
                journal.upsert(crate::hooks::journal::JournalEntry {
                    on: HookOn::Client,
                    phase: HookPhase::After,
                    attempt_id: attempt_id.clone(),
                    status: crate::hooks::journal::JournalStatus::Running,
                    plan_digest: plan_digest.clone(),
                    frozen_spec: Some(frozen_spec.clone()),
                    artifact_digests: artifact_digests.clone(),
                    steps: collected_steps.clone(),
                    created_at_ms,
                    updated_at_ms: unix_millis(),
                });
                let persist_result = journal.save(project_root, &job_id_for_events);

                emitter.human_stdout(format!(
                    "  ✓ 步骤 {} 完成（exit={:?} signal={:?} {}ms）",
                    result.step_index, result.exit_code, result.signal, result.duration_ms
                ));
                emitter.event(&IdeEvent::HookStepFinished(HookStepFinishedEvent {
                    job_id: Some(job_id_for_events.clone()),
                    on: HookOn::Client,
                    phase: HookPhase::After,
                    step_index: result.step_index,
                    attempt_id: attempt_id.clone(),
                    exit_code: result.exit_code,
                    signal: result.signal,
                    duration_ms: result.duration_ms,
                    result_dir: result.result_dir.clone(),
                }));

                if let Err(err) = persist_result {
                    tracing::error!(job_id = %job_id_for_events, attempt_id = %attempt_id, step_index = result.step_index, error = %err, "逐步落盘 journal 失败——按设计中止后续步骤，不放行可能产生外部副作用的下一步");
                    return Err(crate::hooks::exec::HookExecError::CheckpointPersist { step_index: result.step_index, source: err });
                }
                Ok(())
            },
            &cancel,
        )
        .await;
        AfterExecOutcome::Script(run_result)
    };

    // 2026-09-09（`hooks::gc`）：`.forge/local-actions/` 的显式回收——GC 是磁盘卫生，
    // 不是构建结果的一部分，失败按警告处理，绝不覆盖/掩盖这次执行已经算出来的结果。
    //
    // 🔴 2026-09-09 复核发现的真实缺陷（A1）：GC **必须在 `watcher.abort()` 之前**调用，
    // 不能像旧版那样先 abort 再跑 GC——`tokio::signal::unix::signal(...)` 一旦注册就会
    // 把对应信号的 OS 级默认处理替换掉、持续整个进程生命周期，`watcher` 是**当前唯一
    // 在消费**那些信号的任务；一旦提前 abort，GC 期间到达的 SIGINT/SIGHUP/SIGTERM 会被
    // tokio 的全局 pending registry 无声接住、没有任何东西读它——既不触发取消，也不会
    // 恢复成"默认动作终止进程"，用户按 Ctrl-C/关终端在 GC 跑完之前**毫无反应**。
    // 复用同一个 `cancel` token（不是新建一个）：GC 内部在每处理完一个 job/一个 attempt
    // 之间检查 `cancel.is_cancelled()`（同步查询，GC 本身是同步阻塞 I/O，不能靠
    // `tokio::select!` 抢占）——GC 天然幂等，提前返回不需要回滚，剩下的留到下次 GC。
    //
    // 🔴 2026-09-09 复核（第三轮）：上一版这里只是用**注释**说明"这个机制依赖多线程
    // 运行时，`watcher` 才能在当前任务阻塞于 `run_gc` 时并发跑起来"——复核者指出
    // "只靠注释不是会响的守卫"：如果有人以后把 `main.rs` 的 `#[tokio::main]` 改成
    // `flavor = "current_thread"`，`watcher` 和这里会抢同一个线程，
    // `cancel.is_cancelled()` 在 `run_gc` 一次同步调用期间永远看不到变化——**整套取消
    // 静默失效，不会有任何东西报错**。本仓库的判据是"把错了但不响的变成会响的"，但
    // 这里能做到更强一档：**让运行时 flavor 这件事根本不再是前提**，不是去守卫它。
    //
    // 做法：把 `run_gc` 这段同步阻塞的工作放进 `tokio::task::spawn_blocking`——
    // 调用方 `.await` 这个 `JoinHandle` 时会把控制权交还给执行器，**即使是
    // `current_thread` 运行时，那唯一的线程在等待 blocking-pool 完成时也能继续
    // 轮询别的任务（包括 `watcher`）**；tokio 的 blocking 线程池是运行时级别的设施，
    // 两种 flavor 下都存在，不是 `multi_thread` 独有的能力（已用一个独立的最小复现
    // 验证过：`current_thread` 运行时下，`spawn_blocking` 里的同步循环确实能在
    // ~5ms 量级的延迟内观察到另一个并发 async 任务翻转的 flag，不是要等
    // `spawn_blocking` 整体跑完才"碰巧"看到）。`project_root`/`cancel` 各自
    // clone 一份带进闭包——`spawn_blocking` 要求 `'static`，不能借用当前函数栈上的
    // 引用；`CancellationToken` 内部是 `Arc`，clone 很便宜，克隆出来的仍然是同一个
    // 逻辑 token（`watcher` 那边 `cancel()` 之后这边 `is_cancelled()` 看到的是同一份
    // 状态）。`JoinHandle` 的外层 `Result` 处理任务 panic（GC 内部不应该 panic，
    // 真 panic 了也不能把这次 pull 的结果一起拖垮，按警告处理）。
    let gc_project_root = project_root.to_path_buf();
    let gc_cancel = cancel.clone();
    match tokio::task::spawn_blocking(move || crate::hooks::gc::run_gc(&gc_project_root, &gc_cancel)).await {
        Ok(Ok(_summary)) => {}
        Ok(Err(err)) => eprintln!("⚠ .forge/local-actions/ 磁盘回收失败（不影响这次 pull 的结果）: {err:#}"),
        Err(join_err) => eprintln!("⚠ .forge/local-actions/ 磁盘回收任务异常终止（不影响这次 pull 的结果）: {join_err}"),
    }
    watcher.abort();

    // 28 号 §四："不能用最后一条步骤成功掩盖前一步失败"——执行核本身已经在"首个非零即
    // 停"（见 hooks::exec::run_hook），这里只是如实转述它的判断，不在汇总层面重新加一层
    // "看最后一步"的（错误）逻辑。
    let (status, exit_code, summary) = match &exec_outcome {
        AfterExecOutcome::Plugin { status, exit_code, summary } => {
            (*status, *exit_code, summary.clone())
        }
        AfterExecOutcome::Script(Err(crate::hooks::exec::HookExecError::CheckpointPersist { step_index, source })) => (
            crate::hooks::journal::JournalStatus::Failed,
            ExitCode::LocalActionFailed,
            format!("✕ client.after 第 {step_index} 步已完成，但本地记录写入失败，已停止后续步骤（不放行可能有外部副作用的下一步）: {source}"),
        ),
        AfterExecOutcome::Script(Err(err)) => (
            crate::hooks::journal::JournalStatus::Failed,
            ExitCode::LocalActionFailed,
            format!("✕ client.after 本地启动失败: {err}"),
        ),
        AfterExecOutcome::Script(Ok(outcome)) if outcome.canceled => {
            (crate::hooks::journal::JournalStatus::Canceled, ExitCode::Canceled, "✕ client.after 已取消".to_string())
        }
        AfterExecOutcome::Script(Ok(outcome)) if outcome.succeeded() => {
            (crate::hooks::journal::JournalStatus::Succeeded, ExitCode::Success, "✓ client.after 完成".to_string())
        }
        AfterExecOutcome::Script(Ok(outcome)) => {
            let idx = outcome.first_failure_index().expect("succeeded()==false 时必有失败步骤下标");
            let step = &outcome.steps[idx];
            let reason = if step.timed_out {
                format!("超时（exit_code={:?}, signal={:?}——进程收到终止信号后的最终状态，不代表这一步真的按预期跑完了）", step.exit_code, step.signal)
            } else {
                format!("失败（exit_code={:?}, signal={:?}）", step.exit_code, step.signal)
            };
            (
                crate::hooks::journal::JournalStatus::Failed,
                ExitCode::LocalActionFailed,
                format!("✕ client.after 第 {idx} 步{reason}"),
            )
        }
    };

    // 2026-09-08 复核 F10："机器面缺最终 Completed/结构化错误"——之前 client.after 结束
    // 之后，机器面除了 hook_step_finished 这类逐步事件，没有任何"这个 attempt 到底是
    // 成是败"的最终信号；IDE 只能从"事件流不再有新事件了"这种消极信号去猜测，猜不出
    // 真正的最终结果（复核实测：hook exit 23 时机器面 completedCount=0/errorCount=0）。
    // 跟 `cli::run`/`cli::attach` 里"构建终态一律配一条 Completed/Error 事件"是同一套
    // 惯例（§67：同一类问题不发明第二种形态），这里补上 client.after 自己的那一条——
    // 复用既有的 `local_error_event` helper，不新造一套错误事件构造逻辑。
    // 2026-09-08 复核（第二轮）："先发 Completed/Error，才持久化最终 journal，而后者的
    // `?` 可能把退出码变 Infra"——跟"先把job标成功再跑after"同类问题：不能在一个还可能
    // 失败的最终化动作（落盘）之前，就已经向机器面宣布了这次执行的结果。这里把落盘挪到
    // 事件发送之前：落盘失败时直接 `?` 短路返回 `Err`（转成 Infra），压根不会走到下面
    // 的事件发送——不会出现"事件说成功了，但本地其实没能把这次结果记下来"这种前后
    // 矛盾的信号。
    let updated_at_ms = unix_millis();
    journal.upsert(crate::hooks::journal::JournalEntry {
        on: HookOn::Client,
        phase: HookPhase::After,
        attempt_id,
        status,
        plan_digest,
        frozen_spec: Some(frozen_spec),
        artifact_digests,
        steps: collected_steps,
        created_at_ms,
        updated_at_ms,
    });
    journal.save(project_root, &pull_result.job_id)?;

    // 两类事件的边界：`completed.jobStatus` 描述**远端 job 自己的终态**（Succeeded/
    // Failed/Expired/Canceled 四选一，`cli::run` 里 `BuildSnapshotStatus` 的四种远端结局
    // 都走这条路径）；`error` 描述**跟远端 job 生命周期无关的本地/客户端判定**（既有
    // 先例："submit rejected"/"lease rejected"，都发生在远端终态语境之外）。
    // client.after 的"某一步本地脚本失败"属于后者。
    //
    // 🔴 2026-09-08 复核（第三轮）指出这里原来的理由不成立，已换掉——原文说
    // "`TerminalJobStatus` 里没有一个『远端成功、但本地后处理失败』的取值，所以不能用
    // Completed"，但这站不住脚：`Succeeded + exitCode 非 0` 本来就能表达这个组合，跟
    // 上面 F10 取消那条"`jobStatus=Succeeded` + `exitCode=130`"是同一个道理——类型上完全
    // 编得出一个"远端成功但本地失败"的 Completed 事件，不是这个类型逼着我们只能选
    // Error。真正决定选 Error 的理由是**去查了实际消费者，不是类型推出来的**：
    //
    // - `ForgeCliCompletionValidator.kt:19-22`（`successfulExitViolation` 的文档注释）：
    //   这条"OS exit 0 必须有 Completed"的强约束**只在 OS 退出码为 0 时才检查**——
    //   "非零退出可以是尚未提交 job 的前置失败"，本来就预期非零退出可能没有 Completed。
    // - `ForgeProcessHandler.kt:189`（`exitCode != 0 -> completeSession(exitCode)`）：
    //   非零 OS 退出码走这一支，**根本不检查有没有 Completed**（`completionViolation`
    //   那条判断在它后面，只在 `exitCode == 0` 分支里才会被检查到）。
    // - `cli/run.rs:362-364`：这条注释本身写着"ndjson 流的既有契约以 **completed|error**
    //   终止"——协议从一开始就把两者当作对等的终止信号，不是"必须是 Completed，Error
    //   只是特例"。
    //
    // client.after 失败时 `ExitCode::LocalActionFailed`（6，非零）——三处消费证据都指向
    // 同一个结论：**既有协议本来就允许本地失败只发 Error、不发 Completed 终止**，不需要
    // 先在 `TerminalJobStatus` 里找到一个能装下"远端成功但本地失败"的取值才能这么做
    // （§65："结论对、理由错"——上一版的结论没错，但那条理由是编出来的，没有查过真正的
    // 消费方会不会答应）。选 Error 且不重复发 Completed 仍然成立：两条终态信号同时出现，
    // 消费方会不知道该信哪一条。
    let hook_duration_ms = u64::try_from(hook_started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    // 仅独立 `forge pull --task`（`PullTrigger::Manual`）由此处发送终态 Completed/Error；
    // `forge run --task` 自动拉取（`PullTrigger::Auto`）由外层 `run.rs` 统一发送唯一一次
    // `CompletedEvent { jobStatus: Succeeded, exitCode }`，避免双重终态事件冲突（48 号 §3.1）。
    if emit_terminal_event {
        match exit_code {
            ExitCode::Success => {
                emitter.event(&IdeEvent::Completed(CompletedEvent {
                    job_id: Some(pull_result.job_id.clone()),
                    job_status: TerminalJobStatus::Succeeded,
                    exit_code: exit_code.as_i32() as i64,
                    duration_ms: hook_duration_ms,
                }));
            }
            ExitCode::Canceled => {
                emitter.event(&IdeEvent::Completed(CompletedEvent {
                    job_id: Some(pull_result.job_id.clone()),
                    job_status: TerminalJobStatus::Succeeded,
                    exit_code: exit_code.as_i32() as i64,
                    duration_ms: hook_duration_ms,
                }));
            }
            _ => {
                let code = match &exec_outcome {
                    AfterExecOutcome::Plugin { .. } => "CLIENT_AFTER_PLUGIN_FAILED",
                    AfterExecOutcome::Script(Err(crate::hooks::exec::HookExecError::CheckpointPersist { .. })) => "CLIENT_AFTER_CHECKPOINT_FAILED",
                    AfterExecOutcome::Script(Err(_)) => "CLIENT_AFTER_START_FAILED",
                    AfterExecOutcome::Script(Ok(outcome)) => match outcome.first_failure_index() {
                        Some(idx) if outcome.steps[idx].timed_out => "CLIENT_AFTER_STEP_TIMED_OUT",
                        _ => "CLIENT_AFTER_STEP_FAILED",
                    },
                };
                emitter.event(&IdeEvent::Error(super::run::local_error_event(
                    Some(&pull_result.job_id),
                    "client.after",
                    code,
                    &summary,
                    exit_code,
                )));
            }
        }
    }

    if exit_code == ExitCode::Success {
        emitter.human_stdout(summary);
    } else {
        eprintln!("{summary}");
    }
    // 走到这里说明 publish_work 已经成功跑过（哪怕钩子脚本本身失败/被取消——那是脚本
    // 执行的结果，不影响"产物本身已经在耐久的 raw/ 里"这件事本身）；`raw_artifacts` 就是
    // 调用它之前的 `pull_result.artifacts` 原样克隆，见本函数文档注释。
    Ok((exit_code, Some(raw_artifacts)))
}

/// `--resume-hooks`：只查/恢复本机 journal 里 client.after 的状态，**不执行任何脚本**
/// （28 号 §五.2："pull/attach --resume-hooks：只恢复本机该job可信journal中的
/// client.after"）。只需要 `job_id`——journal 按 (job_id, on, phase) 记录，不看是哪个
/// task 提交/后处理的，所以这个函数**不需要 `--task`、不需要 `PullResult`、不需要联网**
/// （2026-09-08 复核 F8 之后：调用方 `run_inner` 在解析完 job_id 之后就直接调用这个
/// 函数并短路返回，不再先跑一遍完整的网络 pull）。三条分支，对应团队反复强调的那条
/// 纪律——"最自然的实现是没成功就重跑，而那正是设计明确禁止的"：
/// - `Succeeded` → 报成功，不重跑。
/// - `Failed`/`Unknown`/`Canceled` → 只报状态，**不自动重跑**，提示用 `--rerun-hooks`。
/// - `Running` → 先尝试拿锁：拿到了说明没有别的进程真的在跑，上次的 `Running` 是陈旧的
///   （client 崩溃留下的），当场落实成 `Unknown`（28 号原话："client崩溃留下running为
///   unknown"）再按上一条分支处理；拿不到锁说明确实还在跑，报 `NotReady`。
async fn resume_client_after(project_root: &Path, job_id: &str, emitter: Emitter) -> Result<ExitCode> {
    let mut journal = crate::hooks::journal::Journal::load(project_root, job_id)?;
    let Some(latest) = journal.latest_attempt(HookOn::Client, HookPhase::After).cloned() else {
        eprintln!("✕ 本机没有这个 job（{job_id}）的 client.after 执行记录，没有可恢复的状态；去掉 --resume-hooks 直接执行");
        return Ok(ExitCode::Usage);
    };

    let mut latest = latest;
    if latest.status == crate::hooks::journal::JournalStatus::Running {
        match crate::hooks::journal::try_lock_job(project_root, job_id)? {
            Some(_lock) => {
                // 🔴 2026-09-09 F3 更正：这里原来的理由"拿到锁 = 没有别的进程真的在跑这个
                // job"不准确——`try_lock_job` 锁的是 forge 自己的锁文件（`fd_lock`），
                // 证明的只是上一次的【控制进程】（forge 本身）不在了，从来没有以任何方式
                // 追踪过上一次那个【钩子子进程】的生死。如果上一次是被 SIGKILL/进程崩溃/
                // 系统断电中断的，钩子子进程完全可能变成孤儿、此刻仍在运行——拿到锁这件事
                // 本身证明不了这一点。
                //
                // 正因为如此，这里改成的目标状态是 `Unknown`（"不知道"），不是"确认已结束"
                // 的某个状态——`Unknown` 这个取值本身就是诚实的：它承认"上次记的 Running
                // 不可信了，但我们也不能断言它已经安全终止"。落盘只是把一条不再可信的
                // Running 状态更正掉，不让它继续误导下一个人以为"这次还在跑、可以指望它"，
                // 不是在宣称"已经确认安全"。
                latest.status = crate::hooks::journal::JournalStatus::Unknown;
                latest.updated_at_ms = unix_millis();
                journal.upsert(latest.clone());
                journal.save(project_root, job_id)?;
                // `_lock` 在这里出作用域自动释放——resume 不持锁去执行任何东西。
            }
            None => {
                eprintln!("✕ 另一个进程正在本机处理同一个 job（{job_id}）的 client.after，本次不会重复执行；等它结束后重试");
                return Ok(ExitCode::NotReady);
            }
        }
    }

    match latest.status {
        crate::hooks::journal::JournalStatus::Succeeded => {
            emitter.human_stdout(format!("✓ 上次已成功（attempt={}），本次不重复执行", latest.attempt_id));
            Ok(ExitCode::Success)
        }
        crate::hooks::journal::JournalStatus::Running => {
            unreachable!("上面已经处理过 Running：要么重新分类成 Unknown 继续往下走，要么已经因为拿不到锁提前 return")
        }
        other => {
            eprintln!(
                "✕ 上次尝试（attempt={}）状态是 {other:?}，不会自动重跑；确认外部副作用可以接受重复之后，用 --rerun-hooks 显式重跑",
                latest.attempt_id
            );
            Ok(ExitCode::LocalActionFailed)
        }
    }
}

/// 解析这次要拉的 job id：显式传了就用传的；没传就读**本工作目录**的 `last_job_id`。
///
/// 🔴 **取不到时必须报错，不能回退成"列表里最新那个 job"**——2026-09-03 的事故正是那个形状：
/// `GET /v1/builds` 只按 projectId 过滤，列出这个项目里所有人的 job，而当时排在第一行的是
/// 别人的（两个 job 的 project/command 逐字相同、只差 29 秒）。用户照着列表挑了一行，拿到
/// 不含自己改动的包，靠 dex 反向验证才发现。**"猜一个最可能的"在这里的失败模式是静默拿错，
/// 不是报错**——所以这里宁可要求用户显式传 id。
///
/// 返回 `Ok(None)` = 已经把该说的话打印给用户了，调用方直接以 Usage 退出（跟这个文件里
/// 其它"用法错误"分支同一套退出码语义）。
///
/// ✅ **跨命令已统一（2026-09-03，用户裁决）**：`pull` / `cancel` / `attach` 三条命令现在
/// 是同一套三档形态（显式 id → 本目录 `last_job_id` → 报错要求显式 id）。`cancel` 原来那条
/// "问 manager 要本项目最近活跃 job"已删除（会取消同事的构建）；`attach` 原来要求显式
/// `--last` 才肯读 state，现在省略即读、`--last` 保留为冗余参数。
///
/// ✅ 那条 `load(root)?.and_then(|s| s.last_job_id)` 的重复也已收进
/// `WorkspaceState::last_job_id_for(workdir)`（`state.rs`）。
fn resolve_job_id(args: &PullArgs, project_root: &Path) -> Result<Option<String>> {
    if let Some(id) = &args.job_id {
        return Ok(Some(id.clone()));
    }
    match crate::state::WorkspaceState::last_job_id_for(project_root)? {
        Some(id) => {
            // 说清楚"这个 id 是哪来的"——省略参数时用户没有亲手输入 id，必须让他能核对。
            eprintln!("· 未指定 job id，使用本工作目录上一次提交的构建：{id}");
            Ok(Some(id))
        }
        None => {
            eprintln!("✕ 本工作目录（{}）没有已提交的构建记录，无法推断要拉哪个 job。", project_root.display());
            eprintln!("  请显式指定：forge pull <job_id>");
            eprintln!("  用 forge jobs 查看本机器提交的构建（--all 查看全项目）。");
            Ok(None)
        }
    }
}

/// 【reviewer 指出的测试缺口，已补】从 `run_inner` 拆出来——理由跟 `jobs.rs`/`cancel.rs`
/// 的 `execute` 同一条：`run_inner` 里"读本地凭据/配置 + 算输出目录"依赖真实 `~/.forge/`
/// 和/或 `std::env::current_dir()`，不值得为了测试碰全局状态；这次改动真正的风险点
/// （`get_build`/`download_artifact` 的 `Err(rejected)`/`Ok` 缺字段 → `ExitCode` 的映射，
/// 一共 5 条分支）拆出来之后，测试只需要一对假 `ManagerClient`/`RunnerClient`（后者的地址
/// 直接从假 manager 返回的 `runner.httpUrl` 里带出来，不需要额外注入）。测试统一传
/// `out_dir` 为一个真实临时目录（不是 `args.dir`——`out_dir` 已经是 `run_inner` 算好的最终
/// 值，测试没有理由重新走一遍"要不要读 `.forge/config.toml`"这条已经在 `run_inner` 里
/// 验证过的判断）。
/// 【design/20 阶段 3】`execute` 的包装：创建 pull session collector，任何返回路径（成功、
/// 业务拒绝、infra 错误、多产物中途失败）都先经统一 finalizer 落一条 session 观测，再走
/// 非阻断 outbox（先原子追加、再 best-effort flush）。**上报失败绝不改变 stdout/退出码/文件**
/// （§7.1 主流程不变量）：outbox 的 append/flush 都是 catch 全部错误、只 warning 的形态，
/// `result` 原样返回。
// ⚠️ **这是压掉，不是修好**（team-lead 2026-09-01 决策，用户拍板）。
// `execute`/`execute_inner` 各 8 个参数、clippy 上限 7——纯风格问题，没有任何功能缺陷。
// 真正的修法是把这些参数收进一个 struct（`PullCtx` 之类），但那要动整条 pull 调用链，
// 风险大于收益。
//
// **为什么还是要把它压掉**：CI 的 `test-rust` 用 `-D warnings`，这两条让 Rust 侧的 lint
// 关卡长期红着。而 2026-09-01 当天实测到：`test-rust` 因为这类风格问题红了很久，于是
// **没人再点进去看它红在哪几行**，结果它悄悄从 1 条长到了 13 条，其中混着真问题。
// ⇒ **一个永远红的检查等于没有检查。** 清掉红灯的价值在于让下一个真问题能被看见。
//
// 🔴 留给下一个人：看到这条 `allow` 不要理解成「这里没问题」——它的意思是
// 「这里有个已知的风格问题，被显式压住了，谁重构 pull 调用链时顺手把它删掉」。
#[allow(clippy::too_many_arguments)]
async fn execute(
    args: &PullArgs,
    job_id: &str,
    token: &str,
    mgr: &ManagerClient,
    out_dir: &Path,
    state_dir: &Path,
    mode: NetworkMode,
    force_relay: bool,
    emitter: Emitter,
    delta_baseline_dir: Option<&Path>,
) -> Result<(ExitCode, Option<PullResult>)> {
    let outbox = PullOutbox::new(state_dir);
    // §7.2「每次 forge pull 开始和结束尝试 flush」——开始先补报上一轮积压（manager 正好
    // 不可达时留下的失败样本，恢复后在这里送出去）。
    outbox.flush(mgr, token).await;

    let mut session = start_session(args, job_id);
    // §4.1 lostObservationCount：本次上报之前、本客户端积压未送达的观测条数。在 start-flush
    // 之后读——上一轮积压已经送达的话就是 0，没送达就如实带上（丢掉的可能是别的 job 的，
    // 这是客户端级信号）。
    session.set_lost_observation_count(outbox.read_lost_count());

    let result = execute_inner(&mut session, job_id, token, mgr, out_dir, mode, force_relay, emitter, delta_baseline_dir).await;

    let summary = session.finish();
    log_pull_session(&summary);
    // manager/outbox 之外，同一份已计算好的网络路径摘要也落本地 IDE 事件流：
    // 不新增探测/计算逻辑，观察台因此无需开 manager 页面也能看实际 transport/relay/切换。
    if let Some(path) = summary.network_path.as_ref() {
        let sample = |p: &crate::network::session::PullNetworkPathSample| NetworkPathSampleEvent {
            kind: p.kind.clone(),
            local_ip: p.local_ip.clone(),
            remote_ip: p.remote_ip.clone(),
            relay_url: p.relay_url.clone(),
            interface_name: p.interface_name.clone(),
            selected: p.selected,
            rtt_ms: p.rtt_ms,
        };
        let event = IdeEvent::NetworkPathReported(NetworkPathReportedEvent {
            // 🔴 不能用 `args.job_id`（用户可能没传，这时它是 None——大多数 `forge pull`
            // 都是省略 id、从 last_job_id 状态解析出来的）。这里要用本函数参数 `job_id`，
            // 它是 resolve_job_id() 已经解析完的最终值，同一个函数里 start_session/
            // execute_inner 用的也是它。
            job_id: job_id.to_string(),
            transport_kind: path.transport_kind.clone(),
            final_paths: path.final_paths.iter().map(&sample).collect(),
            selected_history: path.selected_history.iter().map(|selected| NetworkSelectedPathEvent {
                observed_at_ms: selected.observed_at_ms,
                path: sample(&selected.path),
            }).collect(),
            selected_change_count: path.selected_change_count,
            missed_event_count: path.missed_event_count,
            truncated: path.truncated,
        });
        // 🔴 只写本地观察台的 file sink，**不要走 emitter.event()**：后者除了 sink.write
        // 还会在 machine 模式把事件吐到 stdout（IDE 插件 schema 对未知事件 fail-closed，
        // network_path_reported 未进 ide-protocol schema，混入会终止插件解析）。这项需求的
        // 初衷就是「本地已算好的信息不用开 manager 页面看」，从来没打算改 IDE 协议。
        // derive_meta 对该新事件走 _ => false：网络路径不应改构建状态/meta 概要，合理。
        crate::cli::output::emit_local(&event);
    }
    if summary.outbox_eligible {
        outbox.append(job_id, &summary);
    }
    outbox.flush(mgr, token).await;
    result
}

/// 创建 session collector——`pull_id` 在 pull 入口独立生成 `pll_...`（design/20 §4.1：不复用
/// invocation_id）；`client_invocation_id` 写入非空 invocation_id 作展示/关联字段。来源/版本
/// 等展示字段从 report meta 取，拿不到就 None/空（观测上下文缺失不该阻断测量）。
fn start_session(args: &PullArgs, job_id: &str) -> PullSessionCollector {
    let meta = crate::report::meta::snapshot();
    let (endpoint, hostname, version) = match &meta {
        Some(m) => (
            m.client_endpoint_id.clone(),
            m.hostname.clone(),
            m.forge_version.clone(),
        ),
        None => (None, None, String::new()),
    };
    PullSessionCollector::start(
        new_pull_id(),
        job_id.to_string(),
        args.trigger,
        current_invocation_id(),
        unix_millis(),
        endpoint,
        hostname,
        version,
    )
}

#[allow(clippy::too_many_arguments)] // 同上，见 execute 上方那段
async fn execute_inner(
    session: &mut PullSessionCollector,
    job_id: &str,
    token: &str,
    mgr: &ManagerClient,
    out_dir: &Path,
    mode: NetworkMode,
    force_relay: bool,
    emitter: Emitter,
    // 2026-09-08 复核 F4 新回归②：独立于 `out_dir`（本次实际下载目标，可能是不持久的
    // 暂存目录）的持久基线目录，仅用于 `.apk` 差量的"有没有旧文件可比对"这一步——见
    // `.apk` 差量分支旁的完整说明。`None` 时行为与这个参数存在之前完全一致（不做任何
    // 播种，`dest` 自己就是基线，跟普通 `forge pull` 一直以来的行为一样）。
    delta_baseline_dir: Option<&Path>,
) -> Result<(ExitCode, Option<PullResult>)> {
    let snapshot = match mgr.get_build(token, job_id).await {
        Ok(Ok(snapshot)) => snapshot,
        Ok(Err(rejected)) => {
            // docs/manager/02 总则「job 归属校验」：非归属方一律 404 JOB_NOT_FOUND，不区分
            // "不存在"与"不是你的"——这里原样透传 manager 的判断，不额外解释成别的东西。
            tracing::warn!(stage = "pull_query", job_id = %job_id, reason = %rejected, "查询构建被拒绝");
            eprintln!("✕ 查询构建被拒绝: {rejected}");
            // 查询 job 的结构化拒绝（如 JOB_NOT_FOUND）——code 归并成稳定枚举 `rejected`，
            // 不把动态文本落库（design/20 §12.1 #5）。
            session.mark_session_failure(FailureStage::QueryFailed, Some(FailureCode::Rejected));
            // design/20 §7.3：查询 job 被结构化拒绝（非归属 404）时**不允许**反向写入目标
            // job——这个 job 不属于当前 project，写进去要么被 manager 再拒一次、要么污染别的
            // project 的观测。网络失败（下面的 Err 分支）则相反：manager 只是不可达，恢复后
            // 由 manager 再校验 job，可以进 outbox。
            session.mark_outbox_ineligible();
            return Ok((super::exit_codes::exit_code_for_rejected(&rejected), None));
        }
        Err(err) => {
            session.mark_session_failure(FailureStage::QueryFailed, None);
            return Err(err.context("查询构建失败"));
        }
    };
    session.set_expected_count(snapshot.artifacts.len());

    // 【reviewer 核对 manager 侧代码后确认，退出码已改】这条分支纯粹不可达：jobSecret
    // 创建时写死不会变空，缺失只可能是 deviceId 不匹配，而那个场景已经在上一步的归属
    // 校验被 404 拦掉。理论上到不了这里，但万一协议假设真的被打破，这是"运行时才暴露的
    // 异常状态"，不是用户操作错误——跟下面 `runner`/`artifacts` 缺失两处同一类判断保持
    // 一致，都是 `Infra`，不该单独判成 `Usage`（那是这个函数内部原来的不一致）。
    let Some(job_secret) = snapshot.job_secret else {
        tracing::error!(stage = "pull_query", job_id = %job_id, "拿不到 jobSecret（协议假设被打破）");
        eprintln!(
            "✕ 拿不到 jobSecret——通常意味着这不是本设备提交的构建（理论上 manager 侧的归属校验应该已经在上一步拦掉，走到这里说明协议假设被打破了）"
        );
        session.mark_session_failure(FailureStage::SnapshotError, None);
        return Ok((ExitCode::Infra, None));
    };
    let job_secret = job_secret.to_string();

    let Some(runner) = snapshot.runner else {
        tracing::warn!(stage = "pull_query", job_id = %job_id, status = ?snapshot.status, "这次构建还没有分配到 runner，产物还没生成");
        eprintln!(
            "✕ 这次构建还没有分配到 runner（状态: {:?}），产物还没生成",
            snapshot.status
        );
        session.mark_session_failure(FailureStage::SnapshotError, None);
        return Ok((ExitCode::Infra, None));
    };

    if snapshot.artifacts.is_empty() {
        tracing::warn!(stage = "pull_query", job_id = %job_id, status = ?snapshot.status, "这次构建没有产物记录");
        eprintln!("✕ 这次构建没有产物记录（状态: {:?}）", snapshot.status);
        session.mark_session_failure(FailureStage::SnapshotError, None);
        return Ok((ExitCode::Infra, None));
    }

    // T19 起产物整包下载走 transport（Iroh 或 HTTP fallback）；#57 之前 APK delta 一直是
    // 独立构造的 `RunnerClient` 走死 HTTP——生产 100% 落在 Iroh 拓扑下，那个 `RunnerClient`
    // 连的是 runner 自己的 `http_url`（生产环境下是 `127.0.0.1:7979`，是客户端自己的
    // localhost，谁都连不通），差量因此每次都以 `infra_error` 秒退、静默转全量。现在差量的
    // Range 请求跟整包下载共用同一个 `transport`（`RunnerTransport::fetch_artifact_range`，
    // 走 Iroh 或 HTTP 由 `select_transport` 统一决定），不再单独维护一条只在 HTTP 拓扑下
    // 成立的路径。
    // design/20 §4.1 `transportSetupMs`：传输建立耗时，从 pull 入口到 select_transport 返回的
    // 单调时长。**Ok/Err 都记**（reviewer #1：失败时是"失败前耗了多久"；§9.1 反证专门杀
    // "只在成功时记"的笨实现）。顺序承重：先拿 Result → 记时长 → 再传播 Err，`?` 写在赋值
    // 之前会让失败路径永远不写这个字段。
    let t0 = std::time::Instant::now();
    let transport = match select_transport(
        &mode,
        force_relay,
        mgr,
        token,
        Some(&job_secret),
        &runner.http_url,
        &runner.id.to_string(),
        job_id,
        vec![forge_proto::data_plane::DataOperation::JobArtifact],
    )
    .await
    {
        Ok(t) => {
            session.set_transport_setup_ms(t0.elapsed().as_millis() as u64);
            t
        }
        Err(err) => {
            session.set_transport_setup_ms(t0.elapsed().as_millis() as u64);
            session.mark_session_failure(FailureStage::TransportSetup, None);
            return Err(err);
        }
    };
    // §7.4 #5：transport 建立成功后 attach 网络路径来源（collector 持 Arc<tracker>，transport
    // 在后续任何提前 return 时 drop 都不丢 finalizer 读取路径摘要的能力）。失败路径（上面的
    // Err 分支）不 attach——networkPath 保持 None，页面结合 failureStage=transport_setup 区分。
    if let Some(source) = transport.as_transport().network_path_source() {
        session.attach_network_path(source);
    }
    // #57：`range-probe-cache.json` 跟 `outputs/` 同级（`.forge/` 下），记"这个 runner 最近
    // 探测到不支持 Range"，避免每次 `forge pull` 都重新试两次注定失败的请求。
    let probe_cache_path = out_dir.parent().map(|p| p.join("range-probe-cache.json"));
    // 28 号 §五.1：随循环收集每个成功产物的 ArtifactRef，循环全部走完（闭包尾表达式
    // `Ok(ExitCode::Success)`）时才组装成 `PullResult`——半途失败的分支不产出 PullResult
    // （每个失败分支各自 `return Ok((ExitCode::X, None))`，这个变量在那些分支里未完工，
    // 不会被读取）。
    let mut collected_artifacts: Vec<ArtifactRef> = Vec::new();

    // 🔴 【生产漏传缺陷止血方案第③层第③步】纯代码搬运：把从 “需要 transport” 到函数末尾的整段（含
    // 循环里 3 个提前 return 以及最后的 `Ok(ExitCode::Success)`）包进 `with_selected_transport`，
    // 保证不管哪条分支返回都会先调 `transport.shutdown()`。除了缩进一级（闭包体），
    // 循环本身一行都没改：循环内的三个 `return Ok(...)`/`return Err(...)` 现在只返回到这个
    // 闭包自己（Rust `return` 永远只到最近的 fn/closure 边界），再由
    // `with_selected_transport` 把闭包的结果当成 `execute_inner` 本身的返回值（尾表达式）。
    // `network_path_source` 那段和 `probe_cache_path` 不需要进闭包（转移所有权之前就用完了），保持在外面不动。
    with_selected_transport(transport, async move |transport| {
        for artifact in &snapshot.artifacts {
            let name = artifact.name.to_string();
            // 2026-08-30（m2 收尾）：ArtifactInfo 已从 manager 侧补上真正的 relativePath（不再是
            // basename 兜底）——多 APK 同名产物场景下，这是插件区分产物身份的唯一可靠字段。
            let relative_path = artifact.relative_path.to_string();
            // 落盘路径按 relativePath 保留目录，避免同名不同目录的产物互相覆盖（safe_artifact_dest
            // 对不安全/为空的 relativePath 退化为 `{index}_{basename}`，见其文档注释）。
            let mut dest = safe_artifact_dest(out_dir, artifact.index, &name, &relative_path);
            // 2026-08-31（forge主仓复核发现的盲区，两轮）：component 白名单只挡得住"字面上出现
            // `..`/绝对路径"，挡不住"分量本身合法、但 out_dir 内某一级恰好是指向外部的
            // symlink"这种情况——`out_dir.join("flavorA/x.apk")` 里 `flavorA` 若是个
            // symlink，写入时系统会顺着它解析到 symlink 指向的真实位置，跳出 out_dir。
            // 第一轮修复曾把这个检测放在 `create_dir_all` **之后**——校验本身没错但时机错了：
            // 如果 symlink 指向的目标已存在，目录已经建出来（可能已经在 out_dir 外部写了东西）
            // 才校验；如果目标还不存在，POSIX `mkdir` 对已存在的路径条目（哪怕是悬空 symlink）
            // 一律 `EEXIST`，会把一个本该优雅走安全 fallback 的场景变成硬失败（见下方对应测试）。
            // 这里改成先用 `dir_creation_stays_within` 核对（只读，不创建任何东西：从 `parent`
            // 往上找第一个已存在的祖先，canonicalize 它并核对是否仍在 out_dir 内——不存在的
            // 祖先必然是 create_dir_all 会新建的普通目录，不构成逃逸风险），确认安全后再建目录。
            if let Some(parent) = dest.parent()
                && !dir_creation_stays_within(out_dir, parent)
            {
                let intended = parent.display().to_string();
                dest = fallback_artifact_dest(out_dir, artifact.index, &name);
                // 2026-08-31（forge主仓提醒）：走 fallback 这件事本身如果不出声，用户看到的只是
                // "产物落在一个奇怪的扁平文件名而不是预期的子目录里"——没有任何信号指向"out_dir
                // 里有个逃逸/悬空的 symlink"，排查者会去查网络、权限，就是不会往这个方向想
                // （跟差量不可用退回全量那条 warn 同一个理由：降级本身不是 bug，不出声才是）。
                tracing::warn!(
                    job_id = %job_id, artifact = %name, relative_path = %relative_path,
                    intended_dest = %intended, fallback_dest = %dest.display(),
                    "产物 relativePath 对应的落盘目录存在逃逸风险（可能是 symlink 指向 out_dir 之外，\
                     或指向的目标尚不存在），已改用安全 fallback 路径"
                );
            }
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("创建产物落盘目录 {} 失败", parent.display()))?;
            }
            // design/20 §5.1：单 artifact 的 duration 边界——从这个 artifact 的第一次 Range/全量
            // 请求开始，到最终落盘 + sha256 通过或失败被确定为止。差量回退全量算一整段。
            let artifact_started = std::time::Instant::now();
            // 机器面：开始拉这个产物（人类可读的 "⇣ 产物 {name}" 在 human 模式由下方 println! 输出）。
            emitter.event(&IdeEvent::ArtifactStarted(ArtifactStartedEvent {
                job_id: job_id.to_string(),
                index: artifact.index,
                name: name.clone(),
                size: artifact.size,
            }));
            // 🔴 2026-08-27 QA 真机排查明确点名：产物文件名/落盘路径/sha256 校验结论这几处
            // "结果层"信息之前只走 println!，client.log（tracing 全量记录）里一个字都没有——
            // 排查者能看出"为什么没走差量"（下面 fallback 分支的 tracing::warn! 一直都在），
            // 却看不出"这次产物到底叫什么、落在哪、校验过没过"。终端输出（下面的 println!）
            // 原样不动，只是每一处都补一条对应的 tracing 事件。
            tracing::info!(job_id = %job_id, artifact = %name, index = artifact.index, size = artifact.size, "开始拉取产物");
            emitter.human_stdout(format!("⇣ 产物 {name}"));

            // 进度计量 + 本地观察台 reporter（1 秒一条 `artifact_progress`，形态照抄同步侧）。
            //
            // **起停点（口径冻结，真机验收按这个读数判）**：
            // - 起：这个 artifact 的 `artifact_started` 之后、**第一条请求之前**（差量探测也算传输）；
            // - 停：① 差量成功分支——在发 `artifact_completed` **之前** `progress.stop()`；
            //   ② 全量下载返回后——**成功与失败都停**（`match download` 之前），让"最后一条进度"
            //   停在真实下载结束那一刻；③ 其余提前 return / `?` 出去的错误路径由 `Drop` 兜住
            //   （`PullProgressReporter` 的 RAII abort）——**每个出口都停，没有一条路径会漏**。
            // 停晚了的后果具体是什么：一次迟到的采样会在终态事件之后把 `pull` 重新点亮，
            // band 的产物段就会挂着一个已经结束的旧速度。
            let meter = PullMeter::new();
            let progress = PullProgressReporter::spawn(
                job_id.to_string(),
                artifact.index,
                name.clone(),
                Arc::clone(&meter),
            );

            // 差量探测字节 + 差量结果——`None` 表示这个 artifact 没走差量路径（非 .apk）。
            let mut delta: Option<(ApkDeltaResult, u64)> = None;

            // 非 `.apk` 产物统一走 `zstd` / `zstd-patch` 编码协商路径：
            // - `.tar`（非 `.tar.gz`/`.tar.zst`）有本地基线时尝试 `zstd-patch,zstd`，校验失败自动退回 `zstd` 全量；
            // - 其它未压缩产物直接请求 `zstd` 全量（老 Runner 自动降级 `identity`）；
            // - 已压缩格式原样 `identity` 下载；
            // `.apk` 保持下方既有的 ZIP 条目级 Range 差量逻辑完全不变。
            if !name.ends_with(".apk") {
                let tar_baseline = crate::pull::zstd_delta::find_local_tar_baseline(
                    &dest,
                    delta_baseline_dir,
                    &name,
                    |base_dir| safe_artifact_dest(base_dir, artifact.index, &name, &relative_path),
                    dir_creation_stays_within,
                );
                let sha256 = artifact.sha256.to_string();
                let zstd_result = crate::pull::zstd_delta::pull_with_zstd_negotiation(
                    transport.as_transport(),
                    job_id,
                    artifact.index,
                    &name,
                    artifact.size,
                    &sha256,
                    &dest,
                    tar_baseline,
                    &meter,
                    emitter,
                )
                .await;
                progress.stop();
                match zstd_result {
                    Ok(success) => {
                        let elapsed = success.final_elapsed;
                        let wire = success.final_wire_bytes;
                        let saved = artifact.size.saturating_sub(wire);
                        let saved_pct = if artifact.size > 0 {
                            saved as f64 / artifact.size as f64 * 100.0
                        } else {
                            0.0
                        };
                        match success.encoding {
                            forge_proto::artifact_encoding::ArtifactEncoding::ZstdPatch => {
                                emitter.human_stdout(format!(
                                    "  差量(zstd) {} / {}（省 {saved_pct:.1}%）· {} · {}   sha256 ✓",
                                    format_bytes(wire),
                                    format_bytes(artifact.size),
                                    format_duration(elapsed),
                                    format_throughput(wire, elapsed)
                                ));
                            }
                            forge_proto::artifact_encoding::ArtifactEncoding::Zstd => {
                                emitter.human_stdout(format!(
                                    "  全量(zstd) {} / {}（省 {saved_pct:.1}%）· {} · {}   sha256 ✓",
                                    format_bytes(wire),
                                    format_bytes(artifact.size),
                                    format_duration(elapsed),
                                    format_throughput(wire, elapsed)
                                ));
                            }
                            forge_proto::artifact_encoding::ArtifactEncoding::Identity => {
                                emitter.human_stdout(format!(
                                    "  {} · {} · {}   sha256 ✓",
                                    format_bytes(artifact.size),
                                    format_duration(elapsed),
                                    format_throughput(artifact.size, elapsed)
                                ));
                            }
                        }
                        emitter.human_stdout(format!("  → {}", dest.display()));
                        tracing::info!(
                            job_id = %job_id,
                            artifact = %name,
                            outcome = success.observation_mode.as_str(),
                            encoding = success.encoding.as_str(),
                            server_fallback_reason = success.server_fallback_reason.as_deref().unwrap_or(""),
                            sha256_ok = true,
                            bytes_transferred = success.total_transferred_bytes,
                            artifact_size = artifact.size,
                            path = %dest.display(),
                            elapsed_ms = elapsed.as_millis() as u64,
                            "产物编码协商拉取完成"
                        );
                        let ide_mode = if success.encoding == forge_proto::artifact_encoding::ArtifactEncoding::ZstdPatch {
                            IdeArtifactMode::Delta
                        } else {
                            IdeArtifactMode::Full
                        };
                        emitter.event(&IdeEvent::ArtifactCompleted(ArtifactCompletedEvent {
                            job_id: job_id.to_string(),
                            index: artifact.index,
                            name: name.clone(),
                            relative_path: relative_path.clone(),
                            local_path: dest.display().to_string(),
                            sha256: sha256.clone(),
                            mode: ide_mode,
                            bytes_transferred: success.total_transferred_bytes,
                            saved_bytes: artifact.size.saturating_sub(success.total_transferred_bytes),
                        }));
                        session.record_item(ArtifactObservation {
                            id: new_observation_id(),
                            artifact_index: artifact.index,
                            name: name.clone(),
                            sha256: sha256.clone(),
                            original_bytes: artifact.size,
                            ordinal: session.next_ordinal(),
                            mode: success.observation_mode,
                            outcome: ArtifactOutcome::Succeeded,
                            transferred_bytes: success.total_transferred_bytes,
                            duration_ms: artifact_started.elapsed().as_millis() as u64,
                            fallback_reason: success.fallback_reason.map(|r| r.as_str().to_string()),
                            failure_stage: None,
                            failure_code: None,
                            entries_changed: None,
                            entries_total: None,
                        });
                        collected_artifacts.push(ArtifactRef {
                            id: format!("art_{}", artifact.index),
                            relative_path: relative_path.clone(),
                            path: dest.display().to_string(),
                            kind: ArtifactKind::File,
                            size: artifact.size,
                            digest: Some(sha256),
                        });
                        if forge_proto::artifact_encoding::is_zstd_delta_candidate(&name)
                            && (forge_proto::artifact_encoding::MIN_PATCH_BASE_BYTES
                                ..=forge_proto::artifact_encoding::MAX_PATCH_BASE_BYTES)
                                .contains(&artifact.size)
                        {
                            mirror_verified_artifact_to_baseline_dir(
                                delta_baseline_dir,
                                &dest,
                                artifact.index,
                                &name,
                                &relative_path,
                            )
                            .await;
                        }
                        continue;
                    }
                    Err(failure) => {
                        let fallback_ctx = FailedFallbackContext {
                            reason: failure.fallback_reason.map(|r| r.as_str()),
                            entries: None,
                            probe_bytes: failure.probe_bytes,
                        };
                        match failure.error {
                            crate::pull::zstd_delta::ZstdPullError::Rejected(rejected)
                                if rejected.code.as_deref() == Some("ARTIFACT_GONE") =>
                            {
                                tracing::warn!(job_id = %job_id, artifact = %name, outcome = "artifact_gone", "产物已随 workspace 回收");
                                eprintln!("✕ 产物已随 workspace 回收，重新构建可再生成");
                                record_failed_item_with_context(
                                    session,
                                    artifact,
                                    fallback_ctx,
                                    artifact_started.elapsed(),
                                    FailureStage::ArtifactGone,
                                    Some(FailureCode::ArtifactGone),
                                    0,
                                );
                                return Ok((ExitCode::Usage, None));
                            }
                            crate::pull::zstd_delta::ZstdPullError::Rejected(rejected) => {
                                tracing::warn!(job_id = %job_id, artifact = %name, outcome = "rejected", reason = %rejected, "下载产物被拒绝");
                                eprintln!("✕ 下载产物被拒绝: {rejected}");
                                let exit = super::exit_codes::exit_code_for_rejected(&rejected);
                                record_failed_item_with_context(
                                    session,
                                    artifact,
                                    fallback_ctx,
                                    artifact_started.elapsed(),
                                    FailureStage::Rejected,
                                    Some(FailureCode::Rejected),
                                    0,
                                );
                                return Ok((exit, None));
                            }
                            crate::pull::zstd_delta::ZstdPullError::Infra(err) => {
                                let (stage, partial_bytes) = classify_download_infra_error(&err);
                                record_failed_item_with_context(
                                    session,
                                    artifact,
                                    fallback_ctx,
                                    artifact_started.elapsed(),
                                    stage,
                                    None,
                                    partial_bytes,
                                );
                                return Err(err);
                            }
                        }
                    }
                }
            }

            // #57：只对 `.apk` 尝试差量（这个机制专门绑定 ZIP/APK 格式，见
            // `docs/client/07-APK差量拉取.md`「明确不做的事」——不是通用文件差量框架）。
            if name.ends_with(".apk") {
                // 2026-09-08 复核 F4 新回归②："差量基线丢失"——`dest` 在 client.after 场景下
                // 落在按 invocation 隔离的下载目录，那里永远没有"上一次的旧文件"可比对，
                // 差量因此每次都退化成 `NoCache` 全量下载。
                //
                // 🔴 这里原来写着"正是 iOS 那次 4.5 GiB/37 分钟的痛点"——**这句话是错的，
                // 已被复核者点名**：那次痛点讲的是 workspace 源码同步（`sync`，走 git
                // bundle/changeset 那条链路），跟这里的 APK 产物差量【拉取】（`pull`，
                // `try_delta`/`.apk` 专属机制）是两条完全不同的链路，不能拿一个的机制去
                // 解释另一个的耗时。这条注释最初是 team-lead 在派活消息里写错、我原样抄
                // 进代码的——不留一个错误的因果在代码里，只说清这里本身要解决的问题：
                // client.after 场景下差量基线默认没有可比对的旧文件，会退化成全量下载，
                // 差量本来能省的字节完全省不到。修法（复核者认可的等价契约："差量
                // 另选已验证的原始基线"）：`try_apk_delta` 读写用的仍然是 `dest`（不改动
                // orchestrate.rs 那条已经跑通、被大量测试覆盖的比对/写回逻辑——§67），
                // 但在调用它之前，如果调用方提供了一个独立的、持久不清空的基线目录
                // （`delta_baseline_dir`，`run_inner` 传的是共享 `out_dir` 本身），且那里
                // 已经有一份同名旧文件，就先把它复制进 `dest`，让 `dest` 在这一刻"看起来"
                // 就有上一次的基线可比——复制失败/文件不存在都静默跳过，退化成今天已有的
                // `NoCache` 全量下载，不是新的失败模式。
                if let Some(baseline_dir) = delta_baseline_dir {
                    let baseline_src = safe_artifact_dest(baseline_dir, artifact.index, &name, &relative_path);
                    if baseline_src != dest && tokio::fs::try_exists(&baseline_src).await.unwrap_or(false) {
                        match tokio::fs::copy(&baseline_src, &dest).await {
                            Ok(_) => tracing::debug!(job_id = %job_id, artifact = %name, baseline = %baseline_src.display(), "差量基线已从持久目录播种到本次下载目标"),
                            Err(err) => tracing::debug!(job_id = %job_id, artifact = %name, baseline = %baseline_src.display(), error = %err, "差量基线播种失败，退化为本次无基线（NoCache）"),
                        }
                    }
                }
                let sha256 = artifact.sha256.to_string();
                // 差量阶段：**没有总数**（传的是 EOCD 尾窗 + 中央目录 + 变更条目 + 间隙，
                // 与产物大小不可比）⇒ band 只显示已传字节与「差量」，不显示百分比。
                meter.begin_delta();
                let attempt = ApkDeltaAttempt {
                    job_id,
                    index: artifact.index,
                    size: artifact.size,
                    expected_sha256: &sha256,
                    dest: &dest,
                    probe_cache_path: probe_cache_path.as_deref(),
                    progress: Some(meter.counter()),
                };
                let delta_started = std::time::Instant::now();
                match try_apk_delta(transport.as_transport(), attempt).await {
                    ApkDeltaResult::Delta { bytes_transferred, entries_changed, entries_total } => {
                        let elapsed = delta_started.elapsed();
                        let saved = artifact.size.saturating_sub(bytes_transferred);
                        // 除零保护：`size == 0` 理论上不该出现（产物元数据总有真实字节数），
                        // 出现也不该让这一行输出直接 panic，退化成 0% 而不是崩溃。
                        let saved_pct = if artifact.size > 0 { saved as f64 / artifact.size as f64 * 100.0 } else { 0.0 };
                        emitter.human_stdout(format!(
                            "  差量 {} / {}（省 {saved_pct:.1}%）· {} · {}   sha256 ✓",
                            format_bytes(bytes_transferred),
                            format_bytes(artifact.size),
                            format_duration(elapsed),
                            format_throughput(bytes_transferred, elapsed)
                        ));
                        // 【2026-08-27 team-lead 点名】"省了多少字节"看不出复用命中率——省的字节
                        // 可能只是因为变更条目本身小。这一行才是回答"差量对这种格式到底值不值得
                        // 做"的数字：条目变了就要 Fetch，而后面所有条目的物理偏移可能跟着全变
                        // （见 `orchestrate::diff_entries` 文档），复用率会不会因此长期偏低，
                        // 这个比例是唯一能看出来的地方。
                        let reused = entries_total.saturating_sub(entries_changed);
                        emitter.human_stdout(format!("        条目 {reused} 复用 / {entries_changed} 重拉（共 {entries_total}）"));
                        emitter.human_stdout(format!("  → {}", dest.display()));
                        tracing::info!(
                            job_id = %job_id, artifact = %name, outcome = "delta", sha256_ok = true,
                            bytes_transferred, artifact_size = artifact.size, entries_changed, entries_total,
                            path = %dest.display(), elapsed_ms = elapsed.as_millis() as u64,
                            "产物差量拉取完成"
                        );
                        // 先停采样：终态事件之后不该再有进度采样（否则刚被终态清掉的 `pull`
                        // 会被一条迟到的采样重新点亮）。
                        progress.stop();
                        emitter.event(&IdeEvent::ArtifactCompleted(ArtifactCompletedEvent {
                            job_id: job_id.to_string(),
                            index: artifact.index,
                            name: name.clone(),
                            relative_path: relative_path.clone(),
                            local_path: dest.display().to_string(),
                            sha256: sha256.clone(),
                            mode: IdeArtifactMode::Delta,
                            bytes_transferred,
                            saved_bytes: saved,
                        }));
                        session.record_item(ArtifactObservation {
                            id: new_observation_id(),
                            artifact_index: artifact.index,
                            name: name.clone(),
                            sha256: artifact.sha256.to_string(),
                            original_bytes: artifact.size,
                            ordinal: session.next_ordinal(),
                            mode: ArtifactMode::Delta,
                            outcome: ArtifactOutcome::Succeeded,
                            transferred_bytes: bytes_transferred,
                            duration_ms: artifact_started.elapsed().as_millis() as u64,
                            fallback_reason: None,
                            failure_stage: None,
                            failure_code: None,
                            entries_changed: Some(entries_changed),
                            entries_total: Some(entries_total),
                        });
                        collected_artifacts.push(ArtifactRef {
                            // manager 侧目前没有产物 id 概念（`schema/BuildSnapshot.json`
                            // 的产物条目只有 index/name/relativePath/size/sha256/
                            // downloadUrl）——`art_<index>` 是客户端自己合成的稳定 id，
                            // 同一个 job 内 index 不重复，足够在 context.json 里唯一标识。
                            id: format!("art_{}", artifact.index),
                            relative_path: relative_path.clone(),
                            path: dest.display().to_string(),
                            kind: ArtifactKind::File,
                            size: artifact.size,
                            digest: Some(sha256.clone()),
                        });
                        mirror_verified_artifact_to_baseline_dir(delta_baseline_dir, &dest, artifact.index, &name, &relative_path).await;
                        continue;
                    }
                    fallback @ ApkDeltaResult::Fallback { reason, entries, probe_bytes } => {
                        match entries {
                            Some((entries_changed, entries_total)) => {
                                emitter.human_stdout(format!("  差量不可用（{reason}：{entries_changed}/{entries_total} 条目需重拉），退回全量"));
                                tracing::warn!(job_id = %job_id, artifact = %name, outcome = "fallback", reason = %reason, entries_changed, entries_total, "差量不可用，退回全量");
                            }
                            // diff_entries 还没跑到（NoCache / 拿中央目录之前就判 range_unsupported /
                            // infra_error）——这两个数字那时候确实不存在，不硬凑一个占位数字。
                            None => {
                                emitter.human_stdout(format!("  差量不可用（{reason}），退回全量"));
                                tracing::warn!(job_id = %job_id, artifact = %name, outcome = "fallback", reason = %reason, "差量不可用，退回全量");
                            }
                        }
                        // design/20 §5.2：回退前差量探测/分片阶段已经传输的字节数带进 delta，供下面
                        // 全量下载分支算 fallback-full 的 transferredBytes（= probe_bytes + 全量）。
                        delta = Some((fallback, probe_bytes));
                    }
                }
            }

            // 走到这里一定是全量（差量成功的分支已经 `continue` 了）：切到 full 模式并**清零
            // 计数**——差量探测的字节与这份全量没有可比关系，不清零会让百分比从中间往下掉、
            // 最后停在 >100%（见 `PullMeter::begin_full` 的文档）。
            meter.begin_full(artifact.size);
            let download_started = std::time::Instant::now();
            let download = transport
                .as_transport()
                .download_artifact(
                    job_id,
                    artifact.index,
                    Some(meter.counter()),
                    &dest,
                    &artifact.sha256.to_string(),
                )
                .await;
            // 无论成功还是失败，下载这一段已经结束——先停采样再处理结果，让"最后一条进度"
            // 永远停在真实下载结束的那一刻，而不是某个终态事件之后的补采样。
            progress.stop();
            match download {
                Ok(Ok(outcome)) => {
                    let elapsed = download_started.elapsed();
                    emitter.human_stdout(format!(
                        "  {} · {} · {}   sha256 ✓",
                        format_bytes(artifact.size),
                        format_duration(elapsed),
                        format_throughput(artifact.size, elapsed)
                    ));
                    emitter.human_stdout(format!("  → {}", dest.display()));
                    tracing::info!(
                        job_id = %job_id, artifact = %name, outcome = "full_download", sha256_ok = true,
                        size = artifact.size, path = %dest.display(), elapsed_ms = elapsed.as_millis() as u64,
                        "产物全量下载完成"
                    );
                    emitter.event(&IdeEvent::ArtifactCompleted(ArtifactCompletedEvent {
                        job_id: job_id.to_string(),
                        index: artifact.index,
                        name: name.clone(),
                        relative_path: relative_path.clone(),
                        local_path: dest.display().to_string(),
                        sha256: artifact.sha256.to_string(),
                        mode: IdeArtifactMode::Full,
                        bytes_transferred: artifact.size,
                        saved_bytes: 0,
                    }));
                    // design/20 §5.2：fallback-full 的 transferredBytes = 差量探测字节 + 全量，
                    // 允许大于 originalBytes；直接 full = 全量字节。outcome 里的字节是实际接收的
                    // payload 计数（不是拿 artifact.size 冒充）。
                    let (mode, transferred, fallback_reason, entries) = match &delta {
                        Some((ApkDeltaResult::Fallback { reason, entries, .. }, probe_bytes)) => (
                            ArtifactMode::FallbackFull,
                            probe_bytes.saturating_add(outcome.bytes_transferred),
                            Some((*reason).to_string()),
                            *entries,
                        ),
                        _ => (ArtifactMode::Full, outcome.bytes_transferred, None, None),
                    };
                    session.record_item(ArtifactObservation {
                        id: new_observation_id(),
                        artifact_index: artifact.index,
                        name: name.clone(),
                        sha256: artifact.sha256.to_string(),
                        original_bytes: artifact.size,
                        ordinal: session.next_ordinal(),
                        mode,
                        outcome: ArtifactOutcome::Succeeded,
                        transferred_bytes: transferred,
                        duration_ms: artifact_started.elapsed().as_millis() as u64,
                        fallback_reason,
                        failure_stage: None,
                        failure_code: None,
                        entries_changed: entries.map(|(c, _)| c),
                        entries_total: entries.map(|(_, t)| t),
                    });
                    collected_artifacts.push(ArtifactRef {
                        id: format!("art_{}", artifact.index),
                        relative_path: relative_path.clone(),
                        path: dest.display().to_string(),
                        kind: ArtifactKind::File,
                        size: artifact.size,
                        digest: Some(artifact.sha256.to_string()),
                    });
                    // 镜像回差量基线缓存目录——只对 `.apk` 有意义（差量机制唯一的消费者），
                    // 其它文件类型镜像了也没有任何读取方，不做无谓的额外磁盘写入。
                    if name.ends_with(".apk") {
                        mirror_verified_artifact_to_baseline_dir(delta_baseline_dir, &dest, artifact.index, &name, &relative_path).await;
                    }
                }
                // 【统一退出码规则，team-lead 决策】`Ok(Err(rejected))` 代表 manager/runner 针对这次
                // 具体请求给出的结构化、确定性判断——同样的输入重试必定再次失败（产物已回收
                // 不会因为重试就重新出现），跟文档「本地即拒」举的 policy 拒绝是同一类，一律
                // `Usage(2)`，不再按具体 code 挑着判 Infra。
                Ok(Err(rejected)) if rejected.code.as_deref() == Some("ARTIFACT_GONE") => {
                    tracing::warn!(job_id = %job_id, artifact = %name, outcome = "artifact_gone", "产物已随 workspace 回收");
                    eprintln!("✕ 产物已随 workspace 回收，重新构建可再生成");
                    record_failed_item(session, artifact, &delta, artifact_started.elapsed(), FailureStage::ArtifactGone, Some(FailureCode::ArtifactGone), 0);
                    return Ok((ExitCode::Usage, None));
                }
                Ok(Err(rejected)) => {
                    tracing::warn!(job_id = %job_id, artifact = %name, outcome = "rejected", reason = %rejected, "下载产物被拒绝");
                    eprintln!("✕ 下载产物被拒绝: {rejected}");
                    let exit = super::exit_codes::exit_code_for_rejected(&rejected);
                    // 归并成稳定枚举 `rejected`，不把 `rejected.code` 的动态文本落库（§12.1 #5）。
                    record_failed_item(session, artifact, &delta, artifact_started.elapsed(), FailureStage::Rejected, Some(FailureCode::Rejected), 0);
                    return Ok((exit, None));
                }
                Err(err) => {
                    // infra 失败（网络/流中断/本机落盘/sha 校验）——design/20 §3.2 归并成
                    // 稳定 stage，并把部分字节带进 item（§5.2「失败结果也带已接收的部分字节」）。
                    let (stage, partial_bytes) = classify_download_infra_error(&err);
                    record_failed_item(session, artifact, &delta, artifact_started.elapsed(), stage, None, partial_bytes);
                    return Err(err);
                }
            }
        }

        let manifest_digest = compute_manifest_digest(&collected_artifacts);
        Ok((
            ExitCode::Success,
            Some(PullResult {
                job_id: job_id.to_string(),
                // manager 有 executionId 这个概念，只是没有通过 BuildSnapshot 暴露给
                // client——见 `pull::result::PullResult::execution_id` 的字段注释。
                execution_id: None,
                manifest_digest,
                artifacts: collected_artifacts,
                // 2026-09-08 复核 F11：如实记录 manager 上报的远端状态，不假设"产物下载
                // 成功=远端成功"——见 `PullResult::status` 字段注释。
                status: snapshot.status,
            }),
        ))
    })
    .await
}

#[derive(Debug, Clone, Copy, Default)]
struct FailedFallbackContext {
    reason: Option<&'static str>,
    entries: Option<(usize, usize)>,
    probe_bytes: u64,
}

fn classify_download_infra_error(err: &anyhow::Error) -> (FailureStage, u64) {
    match err.downcast_ref::<ArtifactDownloadError>() {
        Some(d) => (
            match d.kind {
                DownloadFailureKind::Network => FailureStage::Network,
                DownloadFailureKind::LocalDisk => FailureStage::LocalDisk,
                DownloadFailureKind::Integrity => FailureStage::Integrity,
            },
            d.bytes_received,
        ),
        None => (FailureStage::Network, 0),
    }
}

/// 记录一个失败 item。`full_partial` 是全量阶段失败前已接收的部分字节（design/20 §5.2
/// 「失败结果也带已接收的部分字节」）；差量回退前已经传输的探测字节从 `delta` 里取，两者相加
/// 才是这次 artifact 失败前的真实 payload 计数（fallback-full 可大于 originalBytes）。
/// `code` 为 None 时按 `stage` 归并出默认稳定码（§12.1 #5：不把动态错误文本落库）。
fn record_failed_item(
    session: &mut PullSessionCollector,
    artifact: &forge_proto::generated::build_snapshot::BuildSnapshotArtifactsItem,
    delta: &Option<(ApkDeltaResult, u64)>,
    duration: std::time::Duration,
    stage: FailureStage,
    code: Option<FailureCode>,
    full_partial: u64,
) {
    let fallback_ctx = match delta {
        Some((ApkDeltaResult::Fallback { reason, entries, .. }, probe_bytes)) => FailedFallbackContext {
            reason: Some(*reason),
            entries: *entries,
            probe_bytes: *probe_bytes,
        },
        _ => FailedFallbackContext::default(),
    };
    record_failed_item_with_context(session, artifact, fallback_ctx, duration, stage, code, full_partial);
}

fn record_failed_item_with_context(
    session: &mut PullSessionCollector,
    artifact: &forge_proto::generated::build_snapshot::BuildSnapshotArtifactsItem,
    fallback_ctx: FailedFallbackContext,
    duration: std::time::Duration,
    stage: FailureStage,
    code: Option<FailureCode>,
    full_partial: u64,
) {
    let (mode, fallback_reason) = match fallback_ctx.reason {
        Some(reason) => (ArtifactMode::FallbackFull, Some(reason.to_string())),
        None => (ArtifactMode::Full, None),
    };
    session.record_item(ArtifactObservation {
        id: new_observation_id(),
        artifact_index: artifact.index,
        name: artifact.name.to_string(),
        sha256: artifact.sha256.to_string(),
        original_bytes: artifact.size,
        ordinal: session.next_ordinal(),
        mode,
        outcome: ArtifactOutcome::Failed,
        transferred_bytes: fallback_ctx.probe_bytes.saturating_add(full_partial),
        duration_ms: duration.as_millis() as u64,
        fallback_reason,
        failure_stage: Some(stage),
        failure_code: code.or_else(|| stage.default_code()),
        entries_changed: fallback_ctx.entries.map(|(c, _)| c),
        entries_total: fallback_ctx.entries.map(|(_, t)| t),
    });
}

/// 并排打印原始计数与结论（§㊺：只打结论的探针坏了永远不会知道）——tracing 结构化字段是
/// 原始事实，message 是结论。stdout 不在这里动。
fn log_pull_session(summary: &PullSessionSummary) {
    let transport_setup_ms = summary.transport_setup_ms.map(|v| v as i64);
    match summary.status {
        SessionStatus::Succeeded => {
            tracing::info!(
                kind = "pull_session",
                pull_id = %summary.pull_id,
                client_invocation_id = %summary.client_invocation_id.as_deref().unwrap_or(""),
                job_id = %summary.job_id,
                trigger = summary.trigger.as_str(),
                status = "succeeded",
                expected = summary.expected_count.map(|v| v as i64),
                attempted = summary.attempted_count,
                succeeded = summary.succeeded_count,
                failed = summary.failed_count,
                unattempted = summary.unattempted_count,
                duration_ms = summary.duration_ms,
                transport_setup_ms,
                "产物拉取会话完成：全部成功"
            );
        }
        SessionStatus::PartialFailed => {
            tracing::warn!(
                kind = "pull_session",
                pull_id = %summary.pull_id,
                client_invocation_id = %summary.client_invocation_id.as_deref().unwrap_or(""),
                job_id = %summary.job_id,
                trigger = summary.trigger.as_str(),
                status = "partial-failed",
                expected = summary.expected_count.map(|v| v as i64),
                attempted = summary.attempted_count,
                succeeded = summary.succeeded_count,
                failed = summary.failed_count,
                unattempted = summary.unattempted_count,
                duration_ms = summary.duration_ms,
                transport_setup_ms,
                "产物拉取会话完成：部分成功（succeeded/failed/unattempted 见字段）"
            );
        }
        SessionStatus::Failed => {
            tracing::warn!(
                kind = "pull_session",
                pull_id = %summary.pull_id,
                client_invocation_id = %summary.client_invocation_id.as_deref().unwrap_or(""),
                job_id = %summary.job_id,
                trigger = summary.trigger.as_str(),
                status = "failed",
                expected = summary.expected_count.map(|v| v as i64),
                attempted = summary.attempted_count,
                succeeded = summary.succeeded_count,
                failed = summary.failed_count,
                unattempted = summary.unattempted_count,
                duration_ms = summary.duration_ms,
                transport_setup_ms,
                failure_stage = summary.failure_stage.map(|s| s.as_str()),
                failure_code = summary.failure_code.map(|c| c.as_str()),
                "产物拉取会话完成：失败"
            );
        }
    }
}

/// 2026-09-08 复核（第三轮）指出的缺口："全新工程一直用 `pull --task` 时，下载只进
/// 独占的 raw/、从不更新共享 `out_dir`，下一次仍然只查 `out_dir`，前一次的 raw 被完全
/// 忽略，依然没有种子可用"——如果一个工程从来不用普通 `forge pull`（没有 `--task`），
/// 差量基线（`out_dir`）就永远是空的，差量因此永远起不了作用，即使已经成功拉过很多次。
///
/// 这里把"已经验证过的字节"best-effort 镜像回 `out_dir`——不管这次下载是通过独占 raw/
/// 还是本来就直接写 `out_dir`（那种情况下 `mirror_dest == dest`，直接跳过，不做无意义的
/// 自拷贝），只要这次是 `.apk` 产物（差量机制的唯一消费者，见 `pull::orchestrate` 模块
/// 文档），完成之后都尝试刷新 `out_dir` 这份基线缓存，让下一次任意形式的 pull（无论是不是
/// `--task`）都能读到它。
///
/// 复用 `network::transport::stage_via_tmp`（tmp+rename 收尾），不是简单 `tokio::fs::copy`
/// 直接写最终路径——理由跟它自己文档注释里的【2026-08-28 0 字节产物事故】完全一致：直接写
/// 最终路径的话，这次镜像如果中途失败（磁盘满/权限问题），会把 `out_dir` 里上一次还完好
/// 的基线文件原地截断/清空，让下一次 pull 的差量基线从"旧但可用"退化成"损坏"——那是比
/// "没有基线"更差的结果（没有基线只是 `NoCache` 全量，损坏的基线会被后续读取但内容已经
/// 不对，虽然最终 sha256 校验会兜底纠正，但白白浪费了这次镜像本该带来的收益）。失败只
/// `tracing::debug!`，不影响这次 pull 的结果——这本来就是纯粹的优化措施，不是正确性要求。
/// 🔴 2026-09-08 复核（第四轮）实证：这个函数最初的实现在 `baseline_dir` 内某一级恰好是
/// 指向外部的 symlink 时（比如 `out_dir/flavor` 被换成指向 `/tmp/某处` 的链接），会顺着
/// symlink 把镜像字节写到工程目录之外，覆盖外部一个同名文件——`stage_via_tmp` 自己只管
/// "校验通过才 rename"这条原子性，从不检查目标目录会不会跟随 symlink 逃出安全边界，这条
/// 检查必须调用方自己做。**普通下载那条路径（本函数上方 `dest = safe_artifact_dest(...)`
/// 那段）早就有这道守卫**（`dir_creation_stays_within`，2026-08-31 那轮修的，见那段注释里
/// "component 白名单只挡得住字面上出现 `..`/绝对路径，挡不住…symlink"）——这个函数是后来
/// 新增的第二个写入点，没有复用它，导致同一类逃逸风险在新写入点上原样重现（§67：同一个
/// 动作有 N 个调用点时，要先找"它们互相不一样"，而不是逐个假设都对）。
///
/// 修法：复用同一个 `dir_creation_stays_within`，不安全就跳过这次镜像（只记一条
/// `tracing::debug!`，不写到任何地方）——不像主下载路径那样退化成一个 flatten 过的
/// fallback 路径，因为镜像的价值完全依赖"future 的 seed 读取用同一个 `safe_artifact_dest`
/// 还能找到它"，一个 fallback 位置对种子读取路径（`.apk` 差量那段同样调用
/// `safe_artifact_dest(baseline_dir, ...)`）完全不可见，写在那里没有任何意义，不如干脆
/// 跳过——这本来就是一个纯优化、可以随时跳过的 best-effort 步骤。
async fn mirror_verified_artifact_to_baseline_dir(baseline_dir: Option<&Path>, dest: &Path, index: u64, name: &str, relative_path: &str) {
    let Some(baseline_dir) = baseline_dir else { return };
    let mirror_dest = safe_artifact_dest(baseline_dir, index, name, relative_path);
    if mirror_dest == *dest {
        return;
    }
    if let Some(parent) = mirror_dest.parent()
        && !dir_creation_stays_within(baseline_dir, parent)
    {
        tracing::warn!(
            artifact = %name, relative_path = %relative_path, intended_mirror = %mirror_dest.display(),
            "差量基线缓存目录里这个产物对应的落盘目录存在逃逸风险（可能是 symlink 指向缓存目录之外，\
             或指向的目标尚不存在），本次跳过镜像——不写到任何地方（镜像本来就是可跳过的优化，\
             不像真正的下载目标那样必须落在某处）"
        );
        return;
    }
    let src = dest.to_path_buf();
    let result = crate::network::transport::stage_via_tmp(&mirror_dest, |tmp| async move {
        // 优先走 CoW 零拷贝（APFS clonefile / Linux reflink）独立 inode 镜像，
        // 避免大体积 iOS `.xcarchive.tar`（>1 GiB）镜像回基线目录时产生整文件磁盘读写。
        tokio::task::spawn_blocking(move || forge_proto::cow::copy_file_cow(&src, &tmp))
            .await
            .context("基线镜像复制任务异常退出")??;
        Ok(Result::<(), crate::api::Rejected>::Ok(()))
    })
    .await;
    match result {
        Ok(Ok(())) => tracing::debug!(artifact = %name, mirror = %mirror_dest.display(), "已验证的产物已镜像回差量基线缓存目录"),
        Ok(Err(_)) => unreachable!("闭包内部从不产生 Rejected，跟 stage_via_tmp 自身文档注释里的既有先例同理"),
        Err(err) => tracing::debug!(artifact = %name, mirror = %mirror_dest.display(), error = %err, "镜像回差量基线缓存目录失败——不影响这次 pull 结果，只是下次差量可能没有这份基线"),
    }
}

/// `try_apk_delta` 的参数——纯粹为了不让函数签名变成 8 个参数排一排（clippy
/// `too_many_arguments`），没有任何行为上的意义，字段跟原来的参数一一对应。
///
/// **不再带 `job_secret`**：#57 之前差量单独构造一个 `RunnerClient`、`job_secret` 要显式
/// 逐层传；现在差量的 Range 请求跟整包下载共用同一个 `transport`（`RunnerTransport` 的
/// HTTP/Iroh 两个实现都在构造时把 `job_secret` 收进去自动注入，见 `network/transport.rs`
/// 文档），调用方不用再到处传这个值。
struct ApkDeltaAttempt<'a> {
    job_id: &'a str,
    index: u64,
    size: u64,
    expected_sha256: &'a str,
    dest: &'a Path,
    probe_cache_path: Option<&'a Path>,
    /// 差量阶段的进度计数器（`None` = 调用方不要进度）。差量**没有总数**：传的是
    /// EOCD 尾窗 + 中央目录 + 变更条目 + 间隙，跟产物大小不可比，所以只报已传字节。
    progress: Option<&'a std::sync::atomic::AtomicU64>,
}

/// `try_apk_delta` 的结果——**这里开始跟旧版本（`Result<bool>`）分岔**：调用方现在既要知道
/// "走没走差量"，也要在走了差量时打印观测（`bytes_transferred`，跟全量大小一起算出"省了
/// 多少"），在没走通时把原因说给用户看（不能只说"退回全量"却不说为什么——这正是这次改动
/// 要修的"静默"问题的另一半，日志里有原因不够，AI 只看 stdout）。
enum ApkDeltaResult {
    /// 差量成功，产物已经落盘到 `attempt.dest`。`bytes_transferred` 是这次差量实际传输的
    /// 字节数（`orchestrate::DeltaOutcome::Delta` 算好的，含 EOCD/中央目录/变更条目全部）。
    /// `entries_changed`/`entries_total`——**2026-08-27 team-lead 点名要求上 stdout 的数字**：
    /// 差量对这种"一个条目变了、后面条目物理偏移全跟着变"的格式到底还值不值得做，只看
    /// "省了多少字节"看不出来（省的字节可能只是因为条目本身小），这个比例才是真正回答"这次
    /// 复用命中率如何"的数字，用户和排查问题的 AI 都需要直接在 stdout 看到，不能只进
    /// tracing（默认 `RUST_LOG` 不设就什么都不打）。
    Delta { bytes_transferred: u64, entries_changed: usize, entries_total: usize },
    /// 没有走通差量，调用方应该退回全量下载。`reason` 是给用户看的人话原因——复用
    /// `orchestrate::FallbackReason::as_str()` 那一套词汇（`no_cache`/`range_unsupported`/
    /// `too_many_changed`/`checksum_mismatch`），基础设施错误统一归成 `"infra_error"`（跟
    /// `orchestrate.rs` 里 `tracing::warn!` 打的 `reason` 字段同一个词，stdout 和日志不用
    /// 两套说法各猜各的）。`entries` 原样透传 `DeltaOutcome::FullFallback` 的同名字段——
    /// `diff_entries` 还没跑到时是 `None`（`NoCache`/中央目录都还没拿到），跑完之后
    /// （尤其 `too_many_changed`，这个数字正是"为什么放弃"的解释）是 `Some((changed, total))`。
    /// `probe_bytes` 是**回退前差量探测/分片阶段已经传输的 payload 字节数**（design/20 §5.2：
    /// fallback-full 的 transferredBytes = 差量探测字节 + 全量，允许大于 originalBytes）。
    Fallback {
        reason: &'static str,
        entries: Option<(usize, usize)>,
        probe_bytes: u64,
    },
}

/// #57：对一个 `.apk` 产物尝试差量拉取。**返回类型不是 `Result`——「永不失败」是类型层面
/// 的保证，不是注释里的一句承诺**：内部每一处可能失败的基础设施错误都显式吞成
/// `ApkDeltaResult::Fallback`。差量本来就是可选的性能优化，它自己出问题不该让整条
/// `forge pull` 失败，全量下载才是永远兜底的那条路。
/// 历史：曾返回 `Result<ApkDeltaResult>` 且调用方写 `try_apk_delta(...).await?`——那个 `?`
/// 是死的（§㊻），一旦函数开始返回 `Err`，session 会以 0 item、无 `session_failure` 走完
/// `finish()`，产出 `Succeeded` 的假成功。改成非 `Result` 后，这条路径在编译期就不存在了。
///
/// `probe_cache_path` 为 `None`（比如算不出工程根）时，直接跳过缓存这一层、每次都正常尝试
/// 差量——缓存只是省请求的优化，不是差量能不能跑的前提条件。
async fn try_apk_delta(
    transport: &dyn RunnerTransport,
    attempt: ApkDeltaAttempt<'_>,
) -> ApkDeltaResult {
    let ApkDeltaAttempt {
        job_id,
        index,
        size,
        expected_sha256,
        dest,
        probe_cache_path,
        progress,
    } = attempt;
    // #57：`RangeProbeCache` 的 key 从"HTTP base_url"换成 `transport.runner_id()`——旧版本
    // 只有 HTTP 一种 transport，`base_url` 就是"这个 runner"的天然标识；现在 Iroh 也走这条
    // 路径，而 Iroh transport 的 `http_url`（如果硬要问它要一个）在生产拓扑下恒是客户端自己
    // 的 `127.0.0.1:7979`（正是这次要修的那个根因），拿它当 key 会让所有 runner 的探测结果
    // 挤在同一个桶里。`runner_id()` 是 `RunnerTransport` trait 本来就有的、按具体 runner 区分
    // 的标识，两种 transport 都答得出来，语义比"问 HTTP 地址"更准确。
    let runner_key = transport.runner_id().to_string();
    let now = std::time::SystemTime::now();

    let mut cache = match probe_cache_path {
        Some(path) => RangeProbeCache::load(path).await,
        None => RangeProbeCache::default(),
    };
    if probe_cache_path.is_some() && cache.is_recently_unsupported(&runner_key, now) {
        // 最近才探测过这个 runner 不支持 Range，不用再白试一遍——本身也不算一次"差量尝试"，
        // 不额外打观测日志（`try_delta` 真正尝试时才打，这里只是省了一次注定失败的请求）。
        return ApkDeltaResult::Fallback {
            reason: FallbackReason::RangeUnsupported.as_str(),
            entries: None,
            probe_bytes: 0,
        };
    }

    let outcome = try_delta(transport, job_id, index, dest, size, expected_sha256, progress).await;
    let outcome = match outcome {
        Ok(o) => o,
        Err(_) => {
            return ApkDeltaResult::Fallback {
                reason: "infra_error",
                entries: None,
                probe_bytes: 0,
            };
        }
    };

    if let Some(path) = probe_cache_path {
        match &outcome {
            DeltaOutcome::FullFallback { reason: FallbackReason::RangeUnsupported, .. } => cache.mark_unsupported(&runner_key, now),
            DeltaOutcome::Delta { .. } => cache.clear(&runner_key),
            _ => {}
        }
        let _ = cache.save(path).await; // 缓存写失败不影响本次 pull 结果，静默忽略。
    }

    match outcome {
        DeltaOutcome::Delta { assembled, bytes_transferred, entries_changed, entries_total } => {
            // 2026-08-31（reviewer 复核 f5009ac 发现的不对称）：symlink 逃逸检测只查过
            // `parent`（目录分量），这里原来直接 `tokio::fs::write(dest, &assembled)`——
            // 如果 `dest` 这个最终文件名本身是个 symlink（目录分量本身合法，逃逸藏在最后
            // 一级），`write` 会顺着它写到指向的位置。改用 `stage_via_tmp`（跟全量下载的
            // `download_artifact` 同一个函数）：先写同目录的 tmp 文件，成功后 `rename`
            // 到 dest——POSIX `rename` 替换目标路径的条目本身，不会跟随 dest 处的 symlink
            // 写穿到别处，这条底线不依赖再检测一次 dest 是不是 symlink。
            let write_outcome = crate::network::transport::stage_via_tmp(dest, |tmp| async move {
                tokio::fs::write(&tmp, &assembled).await?;
                Ok(Result::<(), crate::api::Rejected>::Ok(()))
            })
            .await;
            match write_outcome {
                Ok(Ok(())) => ApkDeltaResult::Delta { bytes_transferred, entries_changed, entries_total },
                // 落盘失败——退回全量，不把这个当成致命错误；专门给个 reason 而不是复用
                // `FallbackReason` 的某个变体，这个失败点（写盘 IO 错误）跟差量算法本身
                // 判定的几种退化原因不是一回事，硬塞一个不准确的会误导排查方向。仍然带上
                // entries——diff 已经跑完了，这个数字是有的，不因为落盘这一步失败就丢掉。
                // `Ok(Err(_))`（Rejected）在这条纯本地写盘路径上不可达——闭包内部从不产生
                // 它，只是 `stage_via_tmp` 的签名要求处理，跟 Err(_) 同样按写盘失败处理。
                // `probe_bytes` 带上这次差量已经传输的字节（design/20 §5.2：写盘失败退回全量
                // 时，fallback-full 的 transferredBytes 仍要算上差量阶段已经发生的传输）。
                Err(_) | Ok(Err(_)) => ApkDeltaResult::Fallback {
                    reason: "write_failed",
                    entries: Some((entries_changed, entries_total)),
                    probe_bytes: bytes_transferred,
                },
            }
        }
        DeltaOutcome::FullFallback { reason, entries, bytes_transferred } => ApkDeltaResult::Fallback {
            reason: reason.as_str(),
            entries,
            probe_bytes: bytes_transferred,
        },
    }
}

/// docs「默认目录 `.forge/outputs/`（在工程内），gitignore 由 `.forge/.gitignore` 自动写
/// `outputs/`」——幂等：已经写过这一行就不重复写，不依赖"文件不存在"这个前提（用户可能
/// 已经手动往 `.forge/.gitignore` 加过别的规则，不能覆盖掉）。
///
/// 【reviewer 指出的真实数据丢失 bug，已修】原来 `read_to_string(&path).unwrap_or_default()`
/// 把"文件不存在"和"文件存在但读失败"（非法 UTF-8、瞬时 IO 错误……）混成了同一种处理：
/// 都当成空文件，往下走到"已经写过这行吗"的判断时天然判负，再把 `content` 整个覆盖写成
/// 只剩 `outputs/\n` 一行——**用户手动编辑过、混进一段非 UTF-8 字节的 `.forge/.gitignore`，
/// 下次 `forge pull` 会把原有内容整个静默冲掉，不是报错退出**。改成显式区分
/// `ErrorKind::NotFound`（继续走空文件这条正常路径）和其它任何错误（直接 `?` 传播出去
/// 中止，不能假装是空文件）。
/// 2026-08-30（m2 收尾第二部分，reviewer 复核发现：relativePath 只接进了事件字段，落盘路径
/// 仍按 basename join，同名不同目录的两个产物（比如两个 flavor 各产出 `app-debug.apk`）
/// 会在磁盘上互相覆盖，`ArtifactCompleted.local_path` 也会撞成同一个值——T13 读 localPath
/// 装机时会认错文件）。
///
/// 这里按 relativePath 保留目录结构，而不是简单加 index 前缀——保留原始目录对人工排障
/// 更友好（跟 runner workspace 里的实际产物位置对得上）。但 relativePath 来自 manager
/// 转发的 runner 上报，不是完全可信的本地输入，必须先做路径安全校验：拒绝绝对路径、
/// 拒绝含 `..` 的分段（防止跳出 `out_dir`）。校验不通过时退化为
/// `{index}_{basename}`——这个组合永远唯一（index 是 BuildSnapshot.artifacts 数组下标）
/// 且不可能逃逸 `out_dir`，保证"永不覆盖、永不逃逸"这条底线不依赖 relativePath 是否可信。
fn safe_artifact_dest(out_dir: &Path, index: u64, name: &str, relative_path: &str) -> PathBuf {
    let candidate = Path::new(relative_path);
    let is_safe = !candidate.is_absolute()
        && candidate.components().all(|c| matches!(c, std::path::Component::Normal(_)));
    if is_safe && !relative_path.is_empty() {
        return out_dir.join(candidate);
    }
    fallback_artifact_dest(out_dir, index, name)
}

/// 2026-08-31（reviewer 复核发现的既存缺口，非本次回归）：这条 fallback 分支同样要经手
/// `name`——它跟 relativePath 出自同一个不可信来源（manager 转发的 runner 上报，
/// schema 只要求 `z.string().min(1)`，没有路径约束），"永不逃逸 out_dir"这条底线
/// 不能只对 relativePath 生效、对 name 网开一面。`Path::file_name()` 天然只取最后一个
/// 非 `..` 分量：`"../../evil"` → `"evil"`、`"/etc/passwd"` → `"passwd"`、以 `..`
/// 结尾或空字符串 → `None`（退化为固定占位符），三种输入都不可能产出逃逸路径。
///
/// 单独抽出来（而不是内联在 safe_artifact_dest 里）是因为 execute() 的 symlink 逃逸检测
/// （见下方调用点）命中时也要退化到这同一条安全路径——两处 fallback 必须是同一份逻辑，
/// 不是各写一份、两份判据不小心长歪。
fn fallback_artifact_dest(out_dir: &Path, index: u64, name: &str) -> PathBuf {
    let safe_name = Path::new(name)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "artifact".to_string());
    out_dir.join(format!("{index}_{safe_name}"))
}

/// 只读判断——**不创建任何文件系统条目**：`target`（`safe_artifact_dest` 算出来的落盘
/// 目录）如果被 `create_dir_all` 建出来，最终会不会仍然在 `out_dir` 内。
///
/// 做法：从 `target` 往上找第一个已经存在的祖先（用 `symlink_metadata` 而不是 `exists()`——
/// 后者会跟随符号链接、对"指向不存在目标的悬空链接"返回 false，导致跳过这一级去查更上层，
/// 从而漏检真正的风险点：链接本身存在，只是目标还没建出来）。找到的这个祖先要么是普通
/// 目录（`canonicalize` 安全，且它以下全部是 `safe_artifact_dest` 已保证的 `Normal` 分量，
/// `create_dir_all` 不可能越界），要么本身就是一个符号链接——这种情况必须 `canonicalize`
/// 它来看真实指向，指向 out_dir 之外或者是悬空链接（`canonicalize` 报错）都按不安全处理。
// `pub(crate)`（原为私有）：`hooks::isolation` 复用同一份符号链接逃逸检测去保护
// raw/work 目录——同一类"不可信 relativePath 决定落盘路径"的风险，不发明第二种检测
// （§67）。函数本身不关心调用方是谁，`out_dir` 这个参数名对新调用方（isolation 传的是
// raw/ 或 work/ 而不是 pull 的 out_dir）仍然准确——它只是"这次复制/创建不允许逃逸的
// 根目录"，不是专属于 pull 命令的概念。
pub(crate) fn dir_creation_stays_within(out_dir: &Path, target: &Path) -> bool {
    let canon_out_dir = match out_dir.canonicalize() {
        Ok(p) => p,
        Err(_) => return false,
    };
    let mut probe = target;
    loop {
        if probe.symlink_metadata().is_ok() {
            return match probe.canonicalize() {
                Ok(canon) => canon.starts_with(&canon_out_dir),
                Err(_) => false,
            };
        }
        match probe.parent() {
            Some(parent) => probe = parent,
            None => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::project::HookSpec;

    fn temp_dir(name: &str) -> PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "forge-client-test-cli-pull-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// [`sighup_disposition_is_ignored`] 必须如实反映 OS 级处置，不能是恒真/恒假的
    /// 摆设——两个方向都要反证：设成 `SIG_IGN` 之后必须报 `true`（否则 `nohup` 语义
    /// 保护形同虚设），改回 `SIG_DFL` 之后必须报 `false`（否则一旦恒真，会连正常应该
    /// 响应 HUP 的前台调用也一并跳过注册，反向破坏了信号处理本身）。
    ///
    /// 这条测试会修改进程级信号处置（`SIGHUP` 不是线程级属性），测试结束前必须还原，
    /// 否则会污染同一进程里跑的其它测试——即使当前没有别的测试碰 SIGHUP，还原也是
    /// 纪律，不是"反正没人用就可以省"的可选步骤。
    #[cfg(unix)]
    #[test]
    fn sighup_disposition_is_ignored_如实反映os级处置_不是恒真或恒假的摆设() {
        unsafe {
            let mut original: libc::sigaction = std::mem::zeroed();
            assert_eq!(libc::sigaction(libc::SIGHUP, std::ptr::null(), &mut original), 0, "查询当前处置失败，测试环境异常");

            let mut ignore_act: libc::sigaction = std::mem::zeroed();
            ignore_act.sa_sigaction = libc::SIG_IGN;
            assert_eq!(libc::sigaction(libc::SIGHUP, &ignore_act, std::ptr::null_mut()), 0);
            assert!(sighup_disposition_is_ignored(), "刚设成 SIG_IGN，函数必须报告为 true——这是 nohup 语义保护的前提");

            let mut default_act: libc::sigaction = std::mem::zeroed();
            default_act.sa_sigaction = libc::SIG_DFL;
            assert_eq!(libc::sigaction(libc::SIGHUP, &default_act, std::ptr::null_mut()), 0);
            assert!(!sighup_disposition_is_ignored(), "改成 SIG_DFL 之后必须报告为 false，不能是恒真的实现（那样会让正常场景也跳过 HUP 注册）");

            assert_eq!(libc::sigaction(libc::SIGHUP, &original, std::ptr::null_mut()), 0, "必须还原成测试开始前的处置");
        }
    }

    #[test]
    fn safe_artifact_dest_preserves_relative_directory_when_it_is_safe() {
        let out_dir = Path::new("/out");
        let dest = safe_artifact_dest(out_dir, 0, "app.apk", "flavorA/app.apk");
        assert_eq!(dest, Path::new("/out/flavorA/app.apk"));
    }

    #[test]
    fn safe_artifact_dest_falls_back_to_index_prefixed_basename_when_relative_path_escapes_via_dotdot() {
        let out_dir = Path::new("/out");
        let dest = safe_artifact_dest(out_dir, 3, "app.apk", "../../etc/app.apk");
        assert_eq!(dest, Path::new("/out/3_app.apk"), "含 .. 的 relativePath 必须被拒绝，不能逃逸 out_dir");
    }

    #[test]
    fn safe_artifact_dest_falls_back_to_index_prefixed_basename_when_relative_path_is_absolute() {
        let out_dir = Path::new("/out");
        let dest = safe_artifact_dest(out_dir, 2, "app.apk", "/etc/passwd");
        assert_eq!(dest, Path::new("/out/2_app.apk"), "绝对路径的 relativePath 必须被拒绝");
    }

    #[test]
    fn safe_artifact_dest_falls_back_to_index_prefixed_basename_when_relative_path_is_empty() {
        let out_dir = Path::new("/out");
        let dest = safe_artifact_dest(out_dir, 1, "app.apk", "");
        assert_eq!(dest, Path::new("/out/1_app.apk"), "空 relativePath（老 manager/runner 未上报）也要有唯一落点");
    }

    // 2026-08-31（reviewer 复核发现：fallback 分支的 name 同样不可信，之前没做同级校验）。
    #[test]
    fn safe_artifact_dest_fallback_strips_dotdot_traversal_from_name_too() {
        let out_dir = Path::new("/out");
        let dest = safe_artifact_dest(out_dir, 4, "../../evil", "");
        assert_eq!(dest, Path::new("/out/4_evil"), "name 里的 .. 逃逸也必须被拒绝，不只是 relativePath");
    }

    #[test]
    fn safe_artifact_dest_fallback_strips_absolute_prefix_from_name_too() {
        let out_dir = Path::new("/out");
        let dest = safe_artifact_dest(out_dir, 5, "/etc/passwd", "");
        assert_eq!(dest, Path::new("/out/5_passwd"));
    }

    #[test]
    fn safe_artifact_dest_fallback_uses_placeholder_when_name_has_no_usable_file_name() {
        let out_dir = Path::new("/out");
        let dest = safe_artifact_dest(out_dir, 6, "..", "");
        assert_eq!(dest, Path::new("/out/6_artifact"), "name 本身就是 .. 时没有可用的 file_name，退化为固定占位符");
    }

    // `.forge/.gitignore` 的生成逻辑（原来这里的 `ensure_gitignore`，只追加 `outputs/`）
    // 已经在 2026-09-02 跟 `clientlog.rs::ensure_project_gitignore` 合并成共享的白名单实现
    // `crate::config::ensure_forge_gitignore`——完整测试搬到了 `config/project.rs` 的测试
    // 模块里（跟函数定义放在一起），这里不再重复。

    // 【reviewer 指出的测试缺口，已补】以下几条直接对 `execute` 断言最终 `ExitCode`，覆盖
    // `get_build`/`download_artifact` 两个端点全部 `Err(rejected)`/"响应缺字段" 分支——之前
    // 这批分支完全没有测试锁住，这次改动又正好是改这几处的退出码。统一用 `out_dir` 传一个
    // 真实临时目录，绕开 `run_inner` 里"要不要读 `.forge/config.toml`"那部分（已经在
    // `config/project.rs` 的 `ensure_forge_gitignore` 系列测试里单独覆盖，不重复测）。

    use crate::api::test_support::spawn;
    use axum::Router;
    use axum::http::StatusCode;
    use axum::routing::get;
    use axum::{Json, response::IntoResponse};


    // ── resolve_job_id：省略 job id 时的兜底与**不兜底** ───────────────────────────
    // 🔴 这两条测试真正要钉的是第二条：**取不到 last_job_id 时不许猜**。2026-09-03 事故的
    // 形状就是"从一个混着所有人 job 的列表里挑最新的一条"——如果这里回退成"列表里最新那个"，
    // 等于把那次事故做进产品默认行为里。

    /// 显式传了 id 就用它，且**不去读任何本地 state**（传 id 的人已经明确表达了意图）。
    #[test]
    fn resolve_job_id_uses_the_explicit_argument_as_is() {
        let args = PullArgs {
            job_id: Some("job_explicit".to_string()),
            dir: None,
            trigger: crate::pull::observation::PullTrigger::Manual,
            force_relay: false,
            task: None,
            variant: None,
            frozen_client_after: FrozenClientAfter::Unset,
            project_override: None,
            network_mode_override: None,
            frozen_variant_plugins: Default::default(),
            resume_hooks: false,
            rerun_hooks: false,
            hooks: Default::default(),
        };
        // project_root 指向一个不存在的路径：显式分支根本不该碰文件系统，碰了这里就会出错。
        let root = std::path::Path::new("/nonexistent-forge-root-for-test");
        let resolved = resolve_job_id(&args, root).expect("显式 id 不应该失败");
        assert_eq!(resolved.as_deref(), Some("job_explicit"));
    }

    /// 🔴 反证锚点：没传 id、本工作目录又没有已提交记录时，**必须返回 None（调用方以 Usage
    /// 退出）**，绝不能返回"某个猜出来的 job id"。撤销 resolve_job_id 里的 None 分支、改成
    /// 回退到"最近一个 job"，这条测试会立刻变红。
    #[test]
    fn resolve_job_id_refuses_to_guess_when_this_workdir_has_no_submitted_build() {
        let args = PullArgs {
            job_id: None,
            dir: None,
            trigger: crate::pull::observation::PullTrigger::Manual,
            force_relay: false,
            task: None,
            variant: None,
            frozen_client_after: FrozenClientAfter::Unset,
            project_override: None,
            network_mode_override: None,
            frozen_variant_plugins: Default::default(),
            resume_hooks: false,
            rerun_hooks: false,
            hooks: Default::default(),
        };
        // 全新临时目录 ⇒ ~/.forge/state/<sha256(该目录)>.toml 必然不存在（sha256 由绝对路径
        // 派生，随机目录名保证不会撞上真实用户的 state 文件）。
        let root = temp_dir("resolve-job-id-no-state");
        let resolved = resolve_job_id(&args, &root).expect("读不到 state 不算错误，是正常的一种情况");
        assert!(
            resolved.is_none(),
            "本工作目录没有已提交的构建时必须返回 None 让调用方报错退出，不能猜一个 job id \
             （猜的失败模式是静默拿到别人的产物——2026-09-03 事故正是这个形状）"
        );
    }

    fn pull_args() -> PullArgs {
        PullArgs {
            job_id: Some("job_test1".to_string()),
            dir: None,
            trigger: crate::pull::observation::PullTrigger::Manual,
            force_relay: false,
            task: None,
            variant: None,
            frozen_client_after: FrozenClientAfter::Unset,
            project_override: None,
            network_mode_override: None,
            frozen_variant_plugins: Default::default(),
            resume_hooks: false,
            rerun_hooks: false,
            hooks: Default::default(),
        }
    }

    /// 【统一退出码规则锁定】这正是这次改动实际改掉的分支之一（改之前 `get_build` 被拒绝
    /// 这条已经是 Usage，这条测试主要是给这一组分支建立一个基线，方便下面几条对照）。
    #[tokio::test]
    async fn execute_returns_usage_when_get_build_is_rejected() {
        let router = Router::new().route(
            "/v1/builds/{id}",
            get(|| async {
                (
                    StatusCode::NOT_FOUND,
                    Json(serde_json::json!({"error": "not found", "code": "JOB_NOT_FOUND"})),
                )
                    .into_response()
            }),
        );
        let mgr = ManagerClient::new(spawn(router).await);
        let out_dir = temp_dir("execute-get-build-rejected");
        let state_dir = out_dir.join("state");

        let (code, result) = execute(
            &pull_args(),
            "job_test1",
            "test-token",
            &mgr,
            &out_dir,
            &state_dir,
            NetworkMode::HttpOnly,
            false,
            Emitter::human(),
            None,
        )
            .await
            .expect("请求本身不应失败");
        assert_eq!(code, ExitCode::Usage);
        assert!(result.is_none(), "查询被拒绝，不应该有 PullResult——它只在整体成功时构造");
        // design/20 §7.3：查询 job 被结构化拒绝（非归属 404）不允许进 outbox——不能反向写入
        // 目标 job。outbox 文件根本不该被创建。
        assert!(
            !state_dir.join("artifact-pull-observations.jsonl").exists(),
            "查询被拒绝的 session 不应写入 outbox"
        );
        let _ = std::fs::remove_dir_all(&out_dir);
    }

    /// 【统一退出码规则锁定，reviewer 确认这条分支纯粹不可达但仍需要判 Infra】这正是这次
    /// 改动实际改掉的那条分支（改之前是 Usage）。
    #[tokio::test]
    async fn execute_returns_infra_when_job_secret_is_missing() {
        let router = Router::new().route(
            "/v1/builds/{id}",
            get(|| async {
                Json(serde_json::json!({
                    "jobId": "job_test1", "project": "acme-app", "command": ["true"], "artifacts": [],
                    "status": "leased", "timeline": {"createdAt": 1_700_000_000_u64}
                    // 故意不带 jobSecret
                }))
            }),
        );
        let mgr = ManagerClient::new(spawn(router).await);
        let out_dir = temp_dir("execute-job-secret-missing");
        let state_dir = out_dir.join("state");

        let (code, result) = execute(
            &pull_args(),
            "job_test1",
            "test-token",
            &mgr,
            &out_dir,
            &state_dir,
            NetworkMode::HttpOnly,
            false,
            Emitter::human(),
            None,
        )
            .await
            .expect("请求本身不应失败");
        assert_eq!(code, ExitCode::Infra);
        assert!(result.is_none(), "这个分支不该产出 PullResult——它只在整体成功时构造");
        let _ = std::fs::remove_dir_all(&out_dir);
    }

    #[tokio::test]
    async fn execute_returns_infra_when_runner_is_missing() {
        let router = Router::new().route(
            "/v1/builds/{id}",
            get(|| async {
                Json(serde_json::json!({
                    "jobId": "job_test1", "project": "acme-app", "command": ["true"], "artifacts": [],
                    "status": "leased", "timeline": {"createdAt": 1_700_000_000_u64},
                    "jobSecret": "js_test1"
                    // 故意不带 runner
                }))
            }),
        );
        let mgr = ManagerClient::new(spawn(router).await);
        let out_dir = temp_dir("execute-runner-missing");
        let state_dir = out_dir.join("state");

        let (code, result) = execute(
            &pull_args(),
            "job_test1",
            "test-token",
            &mgr,
            &out_dir,
            &state_dir,
            NetworkMode::HttpOnly,
            false,
            Emitter::human(),
            None,
        )
            .await
            .expect("请求本身不应失败");
        assert_eq!(code, ExitCode::Infra);
        assert!(result.is_none(), "这个分支不该产出 PullResult——它只在整体成功时构造");
        let _ = std::fs::remove_dir_all(&out_dir);
    }

    #[tokio::test]
    async fn execute_returns_infra_when_artifacts_is_empty() {
        let router = Router::new().route(
            "/v1/builds/{id}",
            get(|| async {
                Json(serde_json::json!({
                    "jobId": "job_test1", "project": "acme-app", "command": ["true"], "artifacts": [],
                    "status": "succeeded", "timeline": {"createdAt": 1_700_000_000_u64},
                    "jobSecret": "js_test1",
                    "runner": {"httpUrl": "http://127.0.0.1:1", "id": "run_test1", "name": "test-runner"}
                }))
            }),
        );
        let mgr = ManagerClient::new(spawn(router).await);
        let out_dir = temp_dir("execute-artifacts-empty");
        let state_dir = out_dir.join("state");

        let (code, result) = execute(
            &pull_args(),
            "job_test1",
            "test-token",
            &mgr,
            &out_dir,
            &state_dir,
            NetworkMode::HttpOnly,
            false,
            Emitter::human(),
            None,
        )
            .await
            .expect("请求本身不应失败");
        assert_eq!(code, ExitCode::Infra);
        assert!(result.is_none(), "这个分支不该产出 PullResult——它只在整体成功时构造");
        let _ = std::fs::remove_dir_all(&out_dir);
    }

    /// 【design/20 §9.1 反证落地】`select_transport` 失败时 session 的 `transportSetupMs`
    /// 必须是 `Some`（失败前耗了多久），不能只有 `failureStage` 对、字段却是 `None`——那正是
    /// 「`await?` 写在赋值之前」那个笨实现的形状（它同样产生 `failureStage=transport_setup` 的
    /// session，只是字段为 null，会让只断言 stage 的测试绿着放行）。这里直接调 `execute_inner`
    /// （同一模块，可访问私有函数），用 IrohOnly + network-parameters 404 让 `select_transport`
    /// 失败，然后对 collector `finish()` 断言字段级事实。
    #[tokio::test]
    async fn select_transport_failure_records_transport_setup_ms() {
        let router = Router::new().route(
            "/v1/builds/{id}",
            get(|| async {
                Json(serde_json::json!({
                    "jobId": "job_test1", "project": "acme-app", "command": ["true"],
                    // 合并自 origin/main 的 design/20 测试：这个 fixture 原本没有 relativePath——
                    // 在 main 自己的 schema/BuildSnapshot.json 上 relativePath 不是必填字段，测试
                    // 写的时候不需要它。合并后 schema 采用的是本分支（as-plugin-eval）已经把它列进
                    // required 的版本（origin/main 自己从没改过这个字段，`git diff c193ec9...origin/main
                    // -- schema/BuildSnapshot.json` 为空），缺这个字段会在 get_build 反序列化阶段就
                    // 失败，把这条测试的 failure_stage 从预期的 TransportSetup 错误地变成 QueryFailed。
                    // 这条测试本身跟 relativePath 无关（只测 select_transport 失败时的 transportSetupMs
                    // 记录），补上一个占位值即可，不是语义冲突。
                    "artifacts": [{"downloadUrl": "http://ignored", "index": 0, "name": "app.apk", "relativePath": "app.apk", "sha256": "d1cc3064379fca32757730461bd728cb7de430e46a0046aa59ab55c65be7ce3b", "size": 14}],
                    "status": "succeeded", "timeline": {"createdAt": 1_700_000_000_u64},
                    "jobSecret": "js_test1",
                    "runner": {"httpUrl": "http://127.0.0.1:1", "id": "run_test1", "name": "test-runner"}
                }))
            }),
        );
        let mgr = ManagerClient::new(spawn(router).await);
        let out_dir = temp_dir("select-transport-fails-ms");

        let mut session = start_session(&pull_args(), "job_test1");
        let result = execute_inner(
            &mut session,
            "job_test1",
            "test-token",
            &mgr,
            &out_dir,
            NetworkMode::IrohOnly,
            false,
            Emitter::human(),
            None,
        )
        .await;

        assert!(result.is_err(), "IrohOnly + network-parameters 404 时 select_transport 必须失败");
        let summary = session.finish();
        assert_eq!(
            summary.failure_stage,
            Some(FailureStage::TransportSetup),
            "select_transport 失败应标记 transport_setup 阶段"
        );
        assert!(
            summary.transport_setup_ms.is_some(),
            "select_transport 失败也必须记 transportSetupMs（失败前耗时）——只有 stage 对、字段为 None 正是「await? 写在赋值之前」那个笨实现的形状"
        );
        assert!(
            summary.network_path.is_none(),
            "transport 建立前失败 networkPath 必须为 None（页面结合 failureStage=transport_setup 区分，§4.5 #4）"
        );
        let _ = std::fs::remove_dir_all(&out_dir);
    }

    /// 假 manager 的 `runner.httpUrl` 直接填假 runner 服务器自己的地址——`RunnerClient` 是
    /// `execute` 内部根据这个响应字段动态构造的，测试不需要额外注入，跟真实代码路径完全
    /// 一样（不是绕过 `RunnerClient::new`，是让它指向测试起的假服务器）。
    async fn snapshot_router_pointing_to(runner_base: &str) -> Router {
        let runner_base = runner_base.to_string();
        Router::new().route(
            "/v1/builds/{id}",
            get(move || {
                let runner_base = runner_base.clone();
                async move {
                    Json(serde_json::json!({
                        "jobId": "job_test1", "project": "acme-app", "command": ["true"],
                        "artifacts": [{"downloadUrl": "http://ignored", "index": 0, "name": "app.apk", "relativePath": "app.apk", "sha256": "d1cc3064379fca32757730461bd728cb7de430e46a0046aa59ab55c65be7ce3b", "size": 14}],
                        "status": "succeeded", "timeline": {"createdAt": 1_700_000_000_u64},
                        "jobSecret": "js_test1",
                        "runner": {"httpUrl": runner_base, "id": "run_test1", "name": "test-runner"}
                    }))
                }
            }),
        )
    }

    /// 【统一退出码规则锁定】`download_artifact` 返回 `ARTIFACT_GONE` 这条——改之前是
    /// `Infra`，改之后是 `Usage`，这正是这次改动实际改掉的分支。
    #[tokio::test]
    async fn execute_returns_usage_when_download_artifact_is_rejected_with_artifact_gone() {
        let runner_router = Router::new().route(
            "/v1/jobs/{id}/artifacts/{index}",
            get(|| async {
                (
                    StatusCode::NOT_FOUND,
                    Json(serde_json::json!({"error": "gone", "code": "ARTIFACT_GONE"})),
                )
                    .into_response()
            }),
        );
        let runner_base = spawn(runner_router).await;
        let mgr = ManagerClient::new(spawn(snapshot_router_pointing_to(&runner_base).await).await);
        let out_dir = temp_dir("execute-artifact-gone");
        let state_dir = out_dir.join("state");

        let (code, result) = execute(
            &pull_args(),
            "job_test1",
            "test-token",
            &mgr,
            &out_dir,
            &state_dir,
            NetworkMode::HttpOnly,
            false,
            Emitter::human(),
            None,
        )
            .await
            .expect("请求本身不应失败");
        assert_eq!(code, ExitCode::Usage);
        assert!(result.is_none(), "这个分支不该产出 PullResult——它只在整体成功时构造");
        let _ = std::fs::remove_dir_all(&out_dir);
    }

    /// 同一组分支里"不是 ARTIFACT_GONE 的其它拒绝"——改之前也是 `Infra`，改之后同样是
    /// `Usage`，两条分支字面量不同、判断逻辑相同，各自锁一条，防止以后只改对一条。
    #[tokio::test]
    async fn execute_returns_usage_when_download_artifact_is_rejected_generically() {
        let runner_router = Router::new().route(
            "/v1/jobs/{id}/artifacts/{index}",
            get(|| async {
                (
                    StatusCode::FORBIDDEN,
                    Json(serde_json::json!({"error": "nope", "code": "SOME_OTHER_CODE"})),
                )
                    .into_response()
            }),
        );
        let runner_base = spawn(runner_router).await;
        let mgr = ManagerClient::new(spawn(snapshot_router_pointing_to(&runner_base).await).await);
        let out_dir = temp_dir("execute-download-rejected-generic");
        let state_dir = out_dir.join("state");

        let (code, result) = execute(
            &pull_args(),
            "job_test1",
            "test-token",
            &mgr,
            &out_dir,
            &state_dir,
            NetworkMode::HttpOnly,
            false,
            Emitter::human(),
            None,
        )
            .await
            .expect("请求本身不应失败");
        assert_eq!(code, ExitCode::Usage);
        assert!(result.is_none(), "这个分支不该产出 PullResult——它只在整体成功时构造");
        let _ = std::fs::remove_dir_all(&out_dir);
    }

    /// 唯一的 Success 路径——顺带验证产物真的落盘、内容正确，不只是退出码对。
    #[tokio::test]
    async fn execute_returns_success_and_writes_the_artifact_when_download_succeeds() {
        let runner_router = Router::new().route(
            "/v1/jobs/{id}/artifacts/{index}",
            get(|| async { "hello artifact" }),
        );
        let runner_base = spawn(runner_router).await;
        let mgr = ManagerClient::new(spawn(snapshot_router_pointing_to(&runner_base).await).await);
        let out_dir = temp_dir("execute-download-succeeds");
        let state_dir = out_dir.join("state");

        let (code, result) = execute(
            &pull_args(),
            "job_test1",
            "test-token",
            &mgr,
            &out_dir,
            &state_dir,
            NetworkMode::HttpOnly,
            false,
            Emitter::human(),
            None,
        )
            .await
            .expect("请求本身不应失败");
        assert_eq!(code, ExitCode::Success);
        let content = std::fs::read_to_string(out_dir.join("app.apk")).expect("产物应该已经落盘");
        assert_eq!(content, "hello artifact");
        let result = result.expect("整体成功必须产出 PullResult");
        assert_eq!(result.job_id, "job_test1");
        assert_eq!(result.execution_id, None, "manager 有 executionId 但没有通过 BuildSnapshot 暴露，client 恒拿不到，取 None");
        assert_eq!(result.artifacts.len(), 1);
        assert_eq!(result.artifacts[0].relative_path, "app.apk");
        assert_eq!(result.artifacts[0].path, out_dir.join("app.apk").display().to_string());
        assert!(result.artifacts[0].digest.is_some(), "client.after 需要 digest 非空——不是 runner.after 那种候选态");
        assert!(result.manifest_digest.starts_with("sha256:"));
        let _ = std::fs::remove_dir_all(&out_dir);
    }

    /// 2026-09-08 复核（第二轮）F4 新回归②："差量基线丢失"——client.after 场景下载目标
    /// 换成按调用独占的目录之后，delta 永远没有旧文件可比对，退化成每次都全量下载（读码
    /// 确认：`dest`（下载目标）跟差量比对读的 `old_apk_path` 是同一个变量，独占目录里
    /// 永远是空的）。修法是在尝试差量之前，如果调用方提供了一个独立的持久基线目录
    /// （`delta_baseline_dir`，`run_inner` 传的是共享 `out_dir` 本身），且那里有同名旧文件，
    /// 就先把它复制进 `dest`，让差量比对"看起来"有基线可用。
    ///
    /// ⚠️ **诚实边界**：这条测试只验证"播种步骤不会破坏正常的全量下载路径"（回归防护）——
    /// 真正验证"差量协议确实因为播种而被成功尝试"需要模拟 Iroh 数据面的二进制协议
    /// （`fetch_artifact_range` 走的是 `request_fixed_raw`，不是这个测试文件里其它测试用的
    /// 简单 HTTP GET mock），超出这条测试的搭建成本；复核者本人对这条发现的验证方式同样是
    /// "读码确认，未做吞吐实测"，这里延续同一条诚实边界，不假装验证了没有验证过的东西。
    #[tokio::test]
    async fn execute_delta_baseline_dir提供时不影响正常全量下载成功路径() {
        let runner_router = Router::new().route(
            "/v1/jobs/{id}/artifacts/{index}",
            get(|| async { "hello artifact" }),
        );
        let runner_base = spawn(runner_router).await;
        let mgr = ManagerClient::new(spawn(snapshot_router_pointing_to(&runner_base).await).await);
        let out_dir = temp_dir("execute-delta-baseline-seed");
        let state_dir = out_dir.join("state");
        let baseline_dir = temp_dir("execute-delta-baseline-seed-baseline");
        // 基线目录里放一份"旧"内容——跟这次下载的真实内容（"hello artifact"）不同，用来
        // 确认播种（如果真的发生）不会污染最终结果：sha256 校验在最终产物上把关，播种的
        // 旧字节只是给差量协议一个可比对的起点，不代表最终产物内容。
        std::fs::write(baseline_dir.join("app.apk"), b"stale baseline bytes").unwrap();

        let (code, result) = execute(
            &pull_args(),
            "job_test1",
            "test-token",
            &mgr,
            &out_dir,
            &state_dir,
            NetworkMode::HttpOnly,
            false,
            Emitter::human(),
            Some(&baseline_dir),
        )
        .await
        .expect("请求本身不应失败");
        assert_eq!(code, ExitCode::Success);
        let content = std::fs::read_to_string(out_dir.join("app.apk")).expect("产物应该已经落盘");
        assert_eq!(content, "hello artifact", "最终产物必须是这次真实下载的内容，不是播种的旧基线字节");
        let result = result.expect("整体成功必须产出 PullResult");
        assert!(result.artifacts[0].digest.is_some());

        let _ = std::fs::remove_dir_all(&out_dir);
        let _ = std::fs::remove_dir_all(&baseline_dir);
    }

    /// 2026-09-08 复核 F4 的回归："下载原子发布到 raw/……不能等共享outputs解锁后再复制，
    /// 防并发pull换成别的job"。复核者的原始反例是对共享 `out_dir` 做一次原子 rename，
    /// 模拟"另一个 job 的并发 pull 换了内容"，证明事后复制会把换过的字节当成"已验证"。
    ///
    /// 这里复现同一个攻击手法，但验证的是修复之后的隔离边界：`run_inner` 现在会把
    /// 会触发 client.after 的 pull 的下载目标换成按 job_id 划分的暂存目录（不是共享
    /// `out_dir`），所以"对共享 out_dir 做原子 rename"这个攻击面对着一个空目录打——
    /// 真正被 `run_client_after_hook` 读取的暂存目录跟共享 out_dir 是两个不同路径，
    /// 物理上不可能被这次攻击触及。
    #[tokio::test]
    async fn execute_下载到job隔离的暂存目录时_对共享out_dir的并发写入完全触及不到它() {
        // 内容必须跟 `snapshot_router_pointing_to` 里写死的 sha256（对应 "hello artifact"）
        // 匹配——这是个共享 fixture，不能在这条测试里随便换内容。
        let runner_router = Router::new().route(
            "/v1/jobs/{id}/artifacts/{index}",
            get(|| async { "hello artifact" }),
        );
        let runner_base = spawn(runner_router).await;
        let mgr = ManagerClient::new(spawn(snapshot_router_pointing_to(&runner_base).await).await);

        let project_root = temp_dir("f4-staging-isolation");
        // 2026-09-08 复核（第三轮）之后 `run_inner` 实际选用的路径形状是
        // `.forge/local-actions/<jobId>/<invocation_id>/raw/`（每次调用一份独立的、
        // 直接充当"raw"的目录，见该函数上方大段注释）——这条测试只关心"下载目标跟共享
        // out_dir 是两回事"，不关心 invocation 子目录具体叫什么，写死一个具体名字不影响
        // 测试意图。
        let staging_dir = project_root.join(".forge").join("local-actions").join("job_test1").join("pll_test_1").join("raw");
        std::fs::create_dir_all(&staging_dir).unwrap();
        // 曾经是共享输出目录的路径——现在只用来演示"攻击面打不到真正的下载目标"。
        let shared_out_dir = project_root.join(".forge").join("outputs");
        std::fs::create_dir_all(&shared_out_dir).unwrap();

        let state_dir = project_root.join(".forge").join("state");
        let (code, result) = execute(&pull_args(), "job_test1", "test-token", &mgr, &staging_dir, &state_dir, NetworkMode::HttpOnly, false, Emitter::human(), None)
            .await
            .expect("请求本身不应失败");
        assert_eq!(code, ExitCode::Success);
        let verified_content = std::fs::read_to_string(staging_dir.join("app.apk")).expect("产物应该已经落在暂存目录里");
        assert_eq!(verified_content, "hello artifact");
        let result = result.expect("整体成功必须产出 PullResult");
        assert_eq!(result.artifacts[0].path, staging_dir.join("app.apk").display().to_string(), "PullResult 里的 path 必须指向暂存目录，不是共享 out_dir——run_client_after_hook 读的就是这个字段");

        // 复核者的原始攻击：原子 rename 把共享路径下的内容换成"另一个 job"的字节——这里
        // 换的是 `shared_out_dir`（旧实现会被下载写进这里），不是 `staging_dir`。
        let another_job_dir = temp_dir("f4-staging-isolation-attacker");
        std::fs::write(another_job_dir.join("app.apk"), b"job B's completely different bytes").unwrap();
        std::fs::rename(another_job_dir.join("app.apk"), shared_out_dir.join("app.apk")).unwrap();

        // 真正会被 run_client_after_hook 读取（`result.artifacts[0].path`）的那份字节，
        // 完全不受这次"对共享 out_dir 的攻击"影响——因为它压根不在那个目录里。
        let content_after_attack = std::fs::read_to_string(&result.artifacts[0].path).unwrap();
        assert_eq!(content_after_attack, "hello artifact", "暂存目录的内容必须完全不受对共享 out_dir 的并发写入影响");

        let _ = std::fs::remove_dir_all(&project_root);
        let _ = std::fs::remove_dir_all(&another_job_dir);
    }

    /// 2026-09-08 复核（第三轮）实证的新回归："F4② 把 F4 的原始漏洞重新引入"——差量基线
    /// seed 复制本身就是一个会往下载目标写入【旧】字节的操作，如果两次调用（不管是不是
    /// 同一个 job）共享同一个下载目标目录，后一次调用的 seed 复制能在前一次调用已经完成
    /// 校验、但还没被 `run_client_after_hook` 消费之前，把前一次已验证的正确字节换回旧的
    /// ——复核者用 `seed-race.ts` 实测复现（真实并发进程，用 HTTP 响应挂起制造时序窗口）。
    /// `run_inner` 的修法是把下载目标从"按 job_id 共享"改成"按每次调用独占"（子目录名用
    /// `new_pull_id()`，进程级唯一）；这里在 `execute()` 这一层用两次【不共享下载目标目录】
    /// 的调用，验证修复依赖的那条不变量——"不同下载目标目录之间，一次调用的写入（无论是
    /// 它自己的下载还是差量基线 seed 复制）完全不会触及另一个目录"，这是 invocation 级
    /// 隔离能够生效的地基。真正的时序竞争（两次调用真实并发、其中一次卡在下载中途）需要
    /// 实际进程级并发控制，这条测试没有复现那一半（`seed-race.ts`/`seed-race-adapted.mts`
    /// 才是覆盖那一半的证据，不在 Rust 单测范围内，跟 F4② 差量协议本身吞吐验证同一档
    /// 诚实边界）。
    #[tokio::test]
    async fn execute_共享delta_baseline_dir时_两次调用只要下载目标目录不同就完全互不干扰() {
        let runner_router = Router::new().route(
            "/v1/jobs/{id}/artifacts/{index}",
            get(|| async { "hello artifact" }),
        );
        let runner_base = spawn(runner_router).await;
        let mgr = ManagerClient::new(spawn(snapshot_router_pointing_to(&runner_base).await).await);
        let state_dir = temp_dir("execute-cross-invocation-state");

        // 两次调用各自的下载目标目录——对应 `run_inner` 现在给每次调用分配的独立
        // invocation 子目录，这里手写两个不同路径模拟同样的效果。
        let dir_a = temp_dir("execute-cross-invocation-a");
        let dir_b = temp_dir("execute-cross-invocation-b");
        // 两次调用共享同一个差量基线目录（对应 `run_inner` 传的共享 `out_dir`），里面是
        // 跟这次真实下载内容（"hello artifact"）不同的旧字节——如果 seed 复制真的把它
        // 写进了"别人的"下载目标目录，这里马上能看出来。
        let shared_baseline_dir = temp_dir("execute-cross-invocation-baseline");
        std::fs::write(shared_baseline_dir.join("app.apk"), b"stale shared baseline").unwrap();

        let (code_a, result_a) = execute(&pull_args(), "job_test1", "test-token", &mgr, &dir_a, &state_dir, NetworkMode::HttpOnly, false, Emitter::human(), Some(&shared_baseline_dir))
            .await
            .expect("A 的请求本身不应失败");
        assert_eq!(code_a, ExitCode::Success);
        assert_eq!(std::fs::read_to_string(dir_a.join("app.apk")).unwrap(), "hello artifact", "A 完成下载+校验之后，自己的目录必须是真实内容");
        let _ = result_a.expect("A 整体成功必须产出 PullResult");

        // B 用一个不同的下载目标目录再跑一次（同样带着共享基线目录）——B 自己的 seed 复制
        // 会往 dir_b 里写旧字节，但 dir_a 跟 dir_b 是两个物理上不同的路径，B 的这次调用
        // 从头到尾没有理由、也没有能力碰到 dir_a。
        let (code_b, result_b) = execute(&pull_args(), "job_test1", "test-token", &mgr, &dir_b, &state_dir, NetworkMode::HttpOnly, false, Emitter::human(), Some(&shared_baseline_dir))
            .await
            .expect("B 的请求本身不应失败");
        assert_eq!(code_b, ExitCode::Success);
        let _ = result_b.expect("B 整体成功必须产出 PullResult");

        // 核心断言：B 跑完之后，A 的目录必须还是 A 自己校验过的内容——不是共享基线目录的
        // 旧字节，也不是被 B 以任何方式改写过。如果 `execute()`/`run_inner` 未来被改成
        // 两次调用共享同一个下载目标目录（重新引入 F4② 那个回归），这条断言会失败。
        assert_eq!(std::fs::read_to_string(dir_a.join("app.apk")).unwrap(), "hello artifact", "B 用另一个下载目标目录跑完之后，A 的目录内容必须完全不受影响");
        // 2026-09-08 复核（第三轮）之后：共享基线目录**应该**被更新——这是这一轮新增的
        // "差量基线要能刷新，不能永远停留在最初的旧字节"那条修复（否则一直只用
        // `pull --task` 的工程，差量基线永远是空的/陈旧的，见 `mirror_verified_artifact_
        // to_baseline_dir` 的文档注释）。A 成功之后，共享目录必须已经从"旧字节"变成
        // A 刚验证过的真实内容——这条测试原来断言"共享目录不该被写入"是上一版设计留下的
        // 反证，现在反过来是"必须被写入"，不写入才是回归。
        assert_eq!(std::fs::read_to_string(shared_baseline_dir.join("app.apk")).unwrap(), "hello artifact", "共享基线目录应该被镜像刷新成最近一次成功验证的内容，不能停留在最初的旧字节");

        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
        let _ = std::fs::remove_dir_all(&shared_baseline_dir);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    /// 2026-09-08 复核（第四轮）实证："mirror_verified_artifact_to_baseline_dir 能写到
    /// 工程目录之外"——`baseline_dir` 里某一级恰好是指向外部的 symlink 时，镜像会顺着它
    /// 把字节写到外面，覆盖一个不相关的文件。正对照（普通下载目标本身）早就有
    /// `dir_creation_stays_within` 守卫（2026-08-31 那轮修的），这里验证镜像这个后来
    /// 新增的写入点现在复用了同一道守卫：外部文件必须原样不变，且镜像目录内不出现任何
    /// 新文件（不是"写到了 fallback 位置"，是"整个跳过了这次镜像"，见函数文档注释）。
    #[cfg(unix)]
    #[tokio::test]
    async fn mirror_verified_artifact_to_baseline_dir_遇到symlink逃逸时整个跳过_不写到工程外部() {
        let runner_router = Router::new().route("/v1/jobs/{id}/artifacts/0", get(|| async { "hello artifact" }));
        let runner_base = spawn(runner_router).await;
        let manager_router = {
            let runner_base = runner_base.clone();
            Router::new().route(
                "/v1/builds/{id}",
                get(move || {
                    let runner_base = runner_base.clone();
                    async move {
                        Json(serde_json::json!({
                            "jobId": "job_test1", "project": "acme-app", "command": ["true"],
                            "artifacts": [
                                {"downloadUrl": "http://ignored", "index": 0, "name": "app.apk", "relativePath": "flavor/app.apk", "sha256": "d1cc3064379fca32757730461bd728cb7de430e46a0046aa59ab55c65be7ce3b", "size": 14},
                            ],
                            "status": "succeeded", "timeline": {"createdAt": 1_700_000_000_u64},
                            "jobSecret": "js_test1",
                            "runner": {"httpUrl": runner_base, "id": "run_test1", "name": "test-runner"}
                        }))
                    }
                }),
            )
        };
        let mgr = ManagerClient::new(spawn(manager_router).await);

        // 下载目标（对应 client.after 场景下独占的 raw/）跟基线目录是两个不同的路径——
        // 下载本身走的是一条干净目录，正常成功；问题只在基线目录那一侧。
        let download_dir = temp_dir("mirror-symlink-escape-download");
        let state_dir = download_dir.join("state");
        let baseline_dir = temp_dir("mirror-symlink-escape-baseline");
        let outside = temp_dir("mirror-symlink-escape-outside");
        std::fs::write(outside.join("app.apk"), b"DO NOT OVERWRITE").unwrap();
        std::os::unix::fs::symlink(&outside, baseline_dir.join("flavor")).expect("创建符号链接失败");

        let (code, result) = execute(&pull_args(), "job_test1", "test-token", &mgr, &download_dir, &state_dir, NetworkMode::HttpOnly, false, Emitter::human(), Some(&baseline_dir))
            .await
            .expect("请求本身不应失败");
        assert_eq!(code, ExitCode::Success, "镜像失败/跳过不该影响这次 pull 本身的结果");
        let _ = result.expect("整体成功必须产出 PullResult");

        assert_eq!(
            std::fs::read(outside.join("app.apk")).unwrap(),
            b"DO NOT OVERWRITE",
            "基线目录里的 symlink 逃逸必须被拦下，镜像不能把字节写进 baseline_dir 之外的真实目录"
        );
        // 镜像遇到不安全路径时整个跳过——不是退化成 baseline_dir 里的某个 fallback 位置
        // （那种位置对种子读取路径不可见，写在那里没有意义，见函数文档注释）：baseline_dir
        // 自己（跟随 symlink 之前的那一层）内容应该保持"只有那个 symlink 本身"，没有凭空
        // 多出别的文件。
        let baseline_entries: Vec<_> = std::fs::read_dir(&baseline_dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(baseline_entries, vec![std::ffi::OsString::from("flavor")], "baseline_dir 本身不该凭空多出任何 fallback 文件");

        let _ = std::fs::remove_dir_all(&download_dir);
        let _ = std::fs::remove_dir_all(&baseline_dir);
        let _ = std::fs::remove_dir_all(&outside);
    }

    /// 2026-08-30（reviewer 复核 m2 发现：relativePath 只接进了事件字段，落盘路径仍按
    /// basename join）——两个 name 相同、relativePath 不同的产物（两个 flavor 各产出
    /// `app-debug.apk`），落盘必须各自保留 relativePath 的目录结构，不能互相覆盖。
    /// 反证：把 `safe_artifact_dest` 改回 `out_dir.join(&name)`，这条测试会因为第二个
    /// 产物覆盖第一个、内容对不上而失败。
    #[tokio::test]
    async fn execute_writes_same_name_different_relative_path_artifacts_without_overwriting() {
        let runner_router = Router::new()
            .route("/v1/jobs/{id}/artifacts/0", get(|| async { "flavorA content" }))
            .route("/v1/jobs/{id}/artifacts/1", get(|| async { "flavorB content" }));
        let runner_base = spawn(runner_router).await;

        let manager_router = {
            let runner_base = runner_base.clone();
            Router::new().route(
                "/v1/builds/{id}",
                get(move || {
                    let runner_base = runner_base.clone();
                    async move {
                        Json(serde_json::json!({
                            "jobId": "job_test1", "project": "acme-app", "command": ["true"],
                            "artifacts": [
                                {"downloadUrl": "http://ignored", "index": 0, "name": "app-debug.apk", "relativePath": "flavorA/app-debug.apk", "sha256": "fb779ef7d2136bd0bf2620f10ea8207672af3ab73dd41a8f6aece48af65fea31", "size": 15},
                                {"downloadUrl": "http://ignored", "index": 1, "name": "app-debug.apk", "relativePath": "flavorB/app-debug.apk", "sha256": "0d99032a18a44afaf94ad3876f0dbfaeb5bf289e44e6ff3db03a3e9038433077", "size": 15},
                            ],
                            "status": "succeeded", "timeline": {"createdAt": 1_700_000_000_u64},
                            "jobSecret": "js_test1",
                            "runner": {"httpUrl": runner_base, "id": "run_test1", "name": "test-runner"}
                        }))
                    }
                }),
            )
        };
        let mgr = ManagerClient::new(spawn(manager_router).await);
        let out_dir = temp_dir("execute-dedup-relative-path");
        let state_dir = out_dir.join("state");

        let (code, result) = execute(&pull_args(), "job_test1", "test-token", &mgr, &out_dir, &state_dir, NetworkMode::HttpOnly, false, Emitter::human(), None)
            .await
            .expect("请求本身不应失败");
        assert_eq!(code, ExitCode::Success);

        let a = std::fs::read_to_string(out_dir.join("flavorA/app-debug.apk")).expect("flavorA 的产物应该落在自己的子目录");
        let b = std::fs::read_to_string(out_dir.join("flavorB/app-debug.apk")).expect("flavorB 的产物应该落在自己的子目录");
        assert_eq!(a, "flavorA content");
        assert_eq!(b, "flavorB content");
        // 同名不同路径的两个产物必须都进 PullResult，各自保留自己的 relativePath——
        // 这正是这条测试本身要防的那类缺陷（覆盖）在 PullResult 层面的对应版本：
        // 如果两条 ArtifactRef 被去重/覆盖成一条，这里就会漏一个。
        let result = result.expect("整体成功必须产出 PullResult");
        assert_eq!(result.artifacts.len(), 2, "两个产物都应该进 PullResult，不能互相覆盖");
        let paths: std::collections::HashSet<&str> = result.artifacts.iter().map(|a| a.relative_path.as_str()).collect();
        assert!(paths.contains("flavorA/app-debug.apk"));
        assert!(paths.contains("flavorB/app-debug.apk"));
        let _ = std::fs::remove_dir_all(&out_dir);
    }

    /// 2026-08-31（forge主仓复核发现的盲区）：relativePath 的分量白名单只挡字面上的
    /// `..`/绝对路径，挡不住"分量本身合法、但 out_dir 内该分量恰好是指向外部的 symlink"
    /// 这种情况。这里预先在 out_dir 里放一个 symlink（`flavorA` → 一个 out_dir 之外的
    /// 真实目录），证明 execute() 检测到落地路径被 symlink 带出 out_dir 后会改用安全
    /// fallback，产物既不会写进 symlink 指向的外部目录，也不会静默失败。
    #[cfg(unix)]
    #[tokio::test]
    async fn execute_falls_back_when_relative_path_component_is_a_symlink_escaping_out_dir() {
        let runner_router = Router::new().route("/v1/jobs/{id}/artifacts/0", get(|| async { "flavorA content" }));
        let runner_base = spawn(runner_router).await;

        let manager_router = {
            let runner_base = runner_base.clone();
            Router::new().route(
                "/v1/builds/{id}",
                get(move || {
                    let runner_base = runner_base.clone();
                    async move {
                        Json(serde_json::json!({
                            "jobId": "job_test1", "project": "acme-app", "command": ["true"],
                            "artifacts": [
                                {"downloadUrl": "http://ignored", "index": 0, "name": "app-debug.apk", "relativePath": "flavorA/app-debug.apk", "sha256": "fb779ef7d2136bd0bf2620f10ea8207672af3ab73dd41a8f6aece48af65fea31", "size": 15},
                            ],
                            "status": "succeeded", "timeline": {"createdAt": 1_700_000_000_u64},
                            "jobSecret": "js_test1",
                            "runner": {"httpUrl": runner_base, "id": "run_test1", "name": "test-runner"}
                        }))
                    }
                }),
            )
        };
        let mgr = ManagerClient::new(spawn(manager_router).await);
        let out_dir = temp_dir("execute-symlink-escape");
        let state_dir = out_dir.join("state");
        let outside = temp_dir("execute-symlink-escape-outside");
        std::os::unix::fs::symlink(&outside, out_dir.join("flavorA")).expect("创建符号链接失败");

        let (code, result) = execute(&pull_args(), "job_test1", "test-token", &mgr, &out_dir, &state_dir, NetworkMode::HttpOnly, false, Emitter::human(), None)
            .await
            .expect("请求本身不应失败");
        assert_eq!(code, ExitCode::Success);

        assert!(
            !outside.join("app-debug.apk").exists(),
            "symlink 逃逸必须被拦下，产物不能写进 out_dir 之外的真实目录"
        );
        let content = std::fs::read_to_string(out_dir.join("0_app-debug.apk"))
            .expect("逃逸被拦下后应改用安全 fallback（index_basename）落在 out_dir 本身");
        assert_eq!(content, "flavorA content");
        // PullResult 的 relative_path 必须保留 manager 原始声明的值（"flavorA/app-debug.apk"），
        // 即使本地落盘因为 symlink 逃逸改用了 fallback 路径——两个字段各自负责不同的事实
        // （relative_path 是产物的逻辑身份，path 是它这一刻在本机的实际位置），fallback
        // 不该悄悄改写前者，否则 context.json 里 hook 脚本按 relativePath 选择输入时会选错。
        let result = result.expect("整体成功必须产出 PullResult");
        assert_eq!(result.artifacts.len(), 1);
        assert_eq!(result.artifacts[0].relative_path, "flavorA/app-debug.apk");
        assert_eq!(result.artifacts[0].path, out_dir.join("0_app-debug.apk").display().to_string());

        let _ = std::fs::remove_dir_all(&out_dir);
        let _ = std::fs::remove_dir_all(&outside);
    }

    /// 2026-08-31（forge主仓复核发现的时序问题）：第一版修复把 canonicalize 校验放在
    /// `create_dir_all` **之后**，理论风险是"目标还不存在的悬空 symlink 会被顺着建到
    /// out_dir 之外"。实测（本测试的反证阶段）验证过 POSIX 语义下 `mkdir` 对"已存在的
    /// 路径条目"（哪怕是悬空 symlink）一律返回 `EEXIST`，所以旧顺序下实际表现是**整条
    /// pull 命令直接报错中止**，不是静默逃逸写文件——但这仍然是真问题：一个正常的多
    /// flavor 场景（本该走安全 fallback 优雅降级）在旧顺序下会变成硬失败。改成先查后建
    /// 之后，这个场景优雅退化为 fallback 路径，命令继续成功完成。反证法验证过：把检查挪回
    /// `create_dir_all` 之后，这条测试会因为 `execute()` 返回 `Err`（而不是继续走
    /// fallback）而失败。
    #[cfg(unix)]
    #[tokio::test]
    async fn execute_never_creates_directories_outside_out_dir_even_via_a_symlink_to_a_not_yet_existing_path() {
        let runner_router = Router::new().route("/v1/jobs/{id}/artifacts/0", get(|| async { "flavorA content" }));
        let runner_base = spawn(runner_router).await;

        let manager_router = {
            let runner_base = runner_base.clone();
            Router::new().route(
                "/v1/builds/{id}",
                get(move || {
                    let runner_base = runner_base.clone();
                    async move {
                        Json(serde_json::json!({
                            "jobId": "job_test1", "project": "acme-app", "command": ["true"],
                            "artifacts": [
                                {"downloadUrl": "http://ignored", "index": 0, "name": "app-debug.apk", "relativePath": "flavorA/app-debug.apk", "sha256": "fb779ef7d2136bd0bf2620f10ea8207672af3ab73dd41a8f6aece48af65fea31", "size": 15},
                            ],
                            "status": "succeeded", "timeline": {"createdAt": 1_700_000_000_u64},
                            "jobSecret": "js_test1",
                            "runner": {"httpUrl": runner_base, "id": "run_test1", "name": "test-runner"}
                        }))
                    }
                }),
            )
        };
        let mgr = ManagerClient::new(spawn(manager_router).await);
        let out_dir = temp_dir("execute-symlink-dangling-target");
        let state_dir = out_dir.join("state");
        let outside_base = temp_dir("execute-symlink-dangling-target-outside");
        let not_yet_created = outside_base.join("not_yet_created");
        assert!(!not_yet_created.exists(), "测试前提：这个子目录本来就不该存在");
        std::os::unix::fs::symlink(&not_yet_created, out_dir.join("flavorA")).expect("创建符号链接失败");

        let (code, result) = execute(&pull_args(), "job_test1", "test-token", &mgr, &out_dir, &state_dir, NetworkMode::HttpOnly, false, Emitter::human(), None)
            .await
            .expect("请求本身不应失败");
        assert_eq!(code, ExitCode::Success);

        assert!(
            !not_yet_created.exists(),
            "symlink 指向的目录事先不存在时，绝不能被 create_dir_all 顺着悬空链接建到 out_dir 之外"
        );
        let content = std::fs::read_to_string(out_dir.join("0_app-debug.apk"))
            .expect("逃逸被拦下后应改用安全 fallback 落在 out_dir 本身");
        assert_eq!(content, "flavorA content");
        // 同一个 relative_path-vs-path 分离不变量（详细断言见上一条 fallback 测试），
        // 这里只做轻量核对，避免跟上一条重复到没有信息量。
        let result = result.expect("整体成功必须产出 PullResult");
        assert_eq!(result.artifacts.len(), 1);
        assert_eq!(result.artifacts[0].relative_path, "flavorA/app-debug.apk");

        let _ = std::fs::remove_dir_all(&out_dir);
        let _ = std::fs::remove_dir_all(&outside_base);
    }

    /// 🔴 网络路径事件只落本地 file sink，绝不经 Emitter::event 的 stdout 协议路径。
    /// 真实 HTTP pull + machine emitter：网络摘要会被 session.finish 产出；断言它进入
    /// history events.ndjson，且 machine emitter 的 test_events（= stdout 路径调用镜像）
    /// 中没有 network_path_reported。若改回 emitter.event，新事件会混入 ndjson stdout，
    /// 旧 IDE schema fail-closed 终止解析——这个测试当场红。
    #[tokio::test]
    async fn network_path_event_is_local_sink_only_not_machine_stdout() {
        let history = crate::ide::file_sink::test_support::temp_base("network-path-local-only");
        let _sink = crate::ide::file_sink::test_support::init_job_in(&history, "sess_net", "job_test1");
        crate::cli::output::test_events::enable();
        let runner_router = Router::new().route(
            "/v1/jobs/{id}/artifacts/{index}",
            get(|| async { "hello artifact" }),
        );
        let runner_base = spawn(runner_router).await;
        let mgr = ManagerClient::new(spawn(snapshot_router_pointing_to(&runner_base).await).await);
        let out_dir = temp_dir("execute-network-path-local-only");
        let state_dir = out_dir.join("state");
        let (code, result) = execute(
            &pull_args(),
            "job_test1",
            "test-token",
            &mgr,
            &out_dir,
            &state_dir,
            NetworkMode::HttpOnly,
            false,
            Emitter::machine(OutputFormat::Ndjson),
            None,
        )
        .await
        .expect("HTTP pull 不应基础设施失败");
        assert_eq!(code, ExitCode::Success);
        assert!(result.is_some(), "整体成功必须产出 PullResult");

        let stdout_events = crate::cli::output::test_events::take();
        assert!(
            !stdout_events.iter().any(|e| matches!(e, IdeEvent::NetworkPathReported(_))),
            "network_path_reported 不得走 Emitter::event/stdout 协议路径"
        );
        let raw = std::fs::read_to_string(history.join("job_test1").join("events.ndjson"))
            .expect("本地 history 必须有事件文件");
        assert!(
            raw.contains("\"event\":\"network_path_reported\"") && raw.contains("\"transportKind\":\"http\""),
            "网络路径事件必须落本地 file sink: {raw}"
        );
        let _ = std::fs::remove_dir_all(&history);
        let _ = std::fs::remove_dir_all(&out_dir);
    }

    /// 反证 §9.1「HTTP/null 都叫没路径就行」：HTTP transport 成功拉取后，summary 的 networkPath
    /// 必须是 `transportKind=http` 的非 null 空摘要——不是 null（null 是「旧 client / 建立前失败」）。
    #[tokio::test]
    async fn http_transport_produces_http_network_path_not_null() {
        let runner_router = Router::new().route(
            "/v1/jobs/{id}/artifacts/{index}",
            get(|| async { "hello artifact" }),
        );
        let runner_base = spawn(runner_router).await;
        let mgr = ManagerClient::new(spawn(snapshot_router_pointing_to(&runner_base).await).await);
        let out_dir = temp_dir("execute-http-network-path");

        let mut session = start_session(&pull_args(), "job_test1");
        let result = execute_inner(
            &mut session,
            "job_test1",
            "test-token",
            &mgr,
            &out_dir,
            NetworkMode::HttpOnly,
            false,
            Emitter::human(),
            None,
        )
        .await;
        assert!(result.is_ok(), "HTTP 下载成功路径不应失败: {result:?}");
        let summary = session.finish();
        let network_path = summary.network_path.expect("HTTP transport 成功后 networkPath 必须非 null");
        assert_eq!(network_path.transport_kind, "http");
        assert!(network_path.final_paths.is_empty());
        assert!(network_path.selected_history.is_empty());
        assert!(!network_path.truncated);
        let _ = std::fs::remove_dir_all(&out_dir);
    }

    // ============================================================================
    // `run_client_after_hook`（28 号 §五.2 "pull --task name" 编排）——直接调用私有
    // 函数，不经过完整 HTTP mock 的 `execute()`：这里要验的是"给定一个 PullResult，
    // client.after 编排本身对不对"，不是"pull 网络链路对不对"（那部分已经被上面
    // 22 条既有测试覆盖），两者混在一起测只会让失败原因更难定位（§67 同一原则的另一面：
    // 各自测该测的那一层，不是什么都往一个大测试里塞）。
    //
    // ⚠️ **已知覆盖缺口，如实记录**：没有一条测试完整走 `run_inner`（真实
    // `ProjectConfig::discover` 读磁盘配置 + `GlobalConfig::load` 读用户全局配置 + `--task`
    // 从命令行一路到 `execute()` 之后的触发判断）——`GlobalConfig::load` 读真实
    // `~/.forge/config.toml`，在单进程内跑的单元测试里没有安全的办法隔离它（不是子进程，
    // 覆盖 `HOME` 环境变量会在并行测试之间打架），脚手架成本远高于收益。2026-09-08 复核
    // F4 之后，`run_inner` 里"要不要把下载目标换成按 job_id 隔离的暂存目录"这一段已经不
    // 再是纯粹的胶水代码——但那段判断依赖的核心逻辑已经拆成纯函数
    // `task_will_trigger_client_after`（见下方独立测试），`run_inner` 里剩下的只是"拿到
    // 这个布尔值之后选哪个目录"这几行，留给人工审查。
    // ============================================================================

    fn project_with_task(task_name: &str, task: crate::config::project::TaskConfig) -> ProjectConfig {
        ProjectConfig {
            min_forge_version: None,
            name: "demo".to_string(),
            manager_url: Some("https://manager.example.com".to_string()),
            zero_config: false,
            tasks: std::collections::HashMap::from([(task_name.to_string(), task)]),
            token: Some("test-token".to_string()),
            images: std::collections::HashMap::new(),
            sync: Default::default(),
            cache: Vec::new(),
            run: Default::default(),
            relay: Default::default(),
            tags: Vec::new(),
            hooks: Vec::new(),
            plugins: Default::default(),
            sync_engine: None,
        }
    }

    fn client_after_hook(script: Vec<Vec<&str>>, timeout_secs: u32) -> HookSpec {
        HookSpec {
            on: HookOn::Client,
            phase: HookPhase::After,
            script: script.into_iter().map(|argv| argv.into_iter().map(str::to_string).collect()).collect(),
            plugin: None,
            action: None,
            timeout_secs,
        }
    }

    // ── `task_will_trigger_client_after`（2026-09-08 复核 F4 修复的核心判断）──────────
    // `run_inner` 拿这个布尔值决定下载目标是共享 `out_dir` 还是按 job_id 隔离的暂存
    // 目录——这里独立测它本身的正确性，不需要 `run_inner` 的其余脚手架。

    #[test]
    fn task_will_trigger_client_after_task配置了client_after时返回true() {
        let task = crate::config::project::TaskConfig { hooks: vec![client_after_hook(vec![vec!["true"]], 30)], ..Default::default() };
        let project = project_with_task("sign", task);
        assert!(task_will_trigger_client_after(&project, "sign", &crate::cli::task::HookOverrideArgs::default()));
    }

    #[test]
    fn task_will_trigger_client_after_task没有配置client_after时返回false() {
        let project = project_with_task("t", crate::config::project::TaskConfig::default());
        assert!(!task_will_trigger_client_after(&project, "t", &crate::cli::task::HookOverrideArgs::default()));
    }

    #[test]
    fn task_will_trigger_client_after_task不存在时返回false_不是错误() {
        // 真正的"未定义 task"报错留给 run_client_after_hook 在下载完成之后处理——这里
        // 只是"要不要用隔离暂存区"这一个判断，拿不到确定结论就退回共享 out_dir，跟今天
        // 完全一样的行为，不在这个判断点提前报错。
        let project = project_with_task("real", crate::config::project::TaskConfig::default());
        assert!(!task_will_trigger_client_after(&project, "typo", &crate::cli::task::HookOverrideArgs::default()));
    }

    #[test]
    fn task_will_trigger_client_after_hook覆盖新增client_after时也返回true() {
        // 基础配置没有 client.after，但 --hook 覆盖新增了一个——这条判断必须看的是
        // "覆盖之后"的最终状态，不能只看 TOML 里原始写了什么，否则会漏掉这种场景，
        // 让本该走隔离下载的 pull 仍然写进共享 out_dir。
        let project = project_with_task("t", crate::config::project::TaskConfig::default());
        let overrides = crate::cli::task::HookOverrideArgs {
            hook: vec![r#"{"on":"client","phase":"after","script":[["a"]]}"#.to_string()],
            ..Default::default()
        };
        assert!(task_will_trigger_client_after(&project, "t", &overrides));
    }

    #[test]
    fn task_will_trigger_client_after_no_hook清空后返回false() {
        let task = crate::config::project::TaskConfig { hooks: vec![client_after_hook(vec![vec!["true"]], 30)], ..Default::default() };
        let project = project_with_task("sign", task);
        let overrides = crate::cli::task::HookOverrideArgs { no_hook: vec!["client.after".to_string()], ..Default::default() };
        assert!(!task_will_trigger_client_after(&project, "sign", &overrides));
    }

    #[test]
    fn task_will_trigger_client_after_覆盖解析失败时返回false_不是panic或错误() {
        let task = crate::config::project::TaskConfig { hooks: vec![client_after_hook(vec![vec!["true"]], 30)], ..Default::default() };
        let project = project_with_task("sign", task);
        let overrides = crate::cli::task::HookOverrideArgs { hook: vec!["not json".to_string()], ..Default::default() };
        // 覆盖解析失败——这里只退回 false（真正的错误留给 run_client_after_hook 之后报），
        // 不 panic、不向上传播错误。
        assert!(!task_will_trigger_client_after(&project, "sign", &overrides));
    }

    fn sample_pull_result_with_artifact(job_id: &str, artifact_path: &Path) -> PullResult {
        sample_pull_result_with_status(job_id, artifact_path, forge_proto::generated::build_snapshot::BuildSnapshotStatus::Succeeded)
    }

    /// 2026-09-08 复核 F11："pull exit0 不等于远端成功"——这个变体让测试能构造"远端状态
    /// 不是 Succeeded，但仍然带着产物"的 `PullResult`，用于验证 `run_client_after_hook`
    /// 的把关逻辑。
    fn sample_pull_result_with_status(job_id: &str, artifact_path: &Path, status: forge_proto::generated::build_snapshot::BuildSnapshotStatus) -> PullResult {
        PullResult {
            job_id: job_id.to_string(),
            execution_id: None,
            manifest_digest: "sha256:test".to_string(),
            artifacts: vec![ArtifactRef {
                id: "art_0".to_string(),
                relative_path: "app.apk".to_string(),
                path: artifact_path.display().to_string(),
                kind: ArtifactKind::File,
                size: 14,
                digest: Some("deadbeef".to_string()),
            }],
            status,
        }
    }

    /// 2026-09-09 F3（陈旧执行警告）：验证扫描范围是"这个槽全部未确认终态的历史记录"，
    /// 不是只看最新一条——按真实场景构造：`att_1=Running`（模拟真的被 SIGKILL 卡死、
    /// 从未确认终态的那次）+ `att_2=Succeeded`（后来重跑成功的那次）。一个只看
    /// `latest_attempt()` 的更笨实现同样能通过"发出过警告"这种弱断言（因为它可能誤把
    /// 最新一条 Succeeded 也报成"陈旧"），这条测试额外断言警告**只点名 att_1**、
    /// **不点名 att_2**，反证覆盖的是"新的成功记录不该掩盖旧的不确定性"这个具体属性，
    /// 不是随便发了条什么警告就算数（§㊸）。
    #[tokio::test]
    async fn run_client_after_hook_扫描本槽全部未确认状态_不被更新的成功记录掩盖() {
        crate::cli::output::test_events::enable();
        let root = temp_dir("stale-execution-warning");
        std::fs::write(root.join("app.apk"), b"original bytes").unwrap();
        seed_journal_entry(&root, "job_stale", "att_1", crate::hooks::journal::JournalStatus::Running);
        seed_journal_entry(&root, "job_stale", "att_2", crate::hooks::journal::JournalStatus::Succeeded);

        let task = crate::config::project::TaskConfig { hooks: vec![client_after_hook(vec![vec!["true"]], 30)], ..Default::default() };
        let project = project_with_task("sign", task);
        let pull_result = sample_pull_result_with_artifact("job_stale", &root.join("app.apk"));

        let (code, _) = run_client_after_hook(&root, &project, "sign", &pull_result, Emitter::machine(OutputFormat::Ndjson), false, &Default::default(), None).await.unwrap();
        assert_eq!(code, ExitCode::Success, "陈旧警告只是提醒，不应该阻止这次新的执行");

        let events = crate::cli::output::test_events::take();
        let warning = events
            .iter()
            .find_map(|e| match e {
                IdeEvent::Warning(w) if w.code == "CLIENT_AFTER_STALE_EXECUTION" => Some(w),
                _ => None,
            })
            .expect("att_1 仍是 Running，即使 att_2 已经 Succeeded，也必须发出陈旧警告——不能被新的成功记录掩盖");
        assert!(warning.message.contains("att_1"), "警告必须点名是哪个 attempt 还没确认终态");
        assert!(!warning.message.contains("att_2"), "att_2 已经是确认过的 Succeeded 终态，不该被一并点名成陈旧的");
        assert!(!warning.retryable, "这不是一个瞬时的、重试就能解决的问题");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 2026-09-09 复核发现的真实缺陷：`Unknown` 状态（恢复逻辑判定"上次留下的 Running
    /// 已经不可信"之后落盘的状态）**必须**也触发陈旧执行警告——它对
    /// `JournalStatus::is_terminal()` 是 true（恢复逻辑视角"不用再管了"），但从"这次
    /// 执行是否已经确认安全结束"的角度，`Unknown` 恰恰是"试过确认但确认不了"，跟
    /// `Succeeded`/`Failed` 那种真正确认过的终态完全不是一回事。这条测试如果用
    /// `is_terminal()` 而不是 `is_unconfirmed()` 做过滤，会错误地把 Unknown 当"安全"
    /// 处理、不发警告——本条正是钉死这一点。
    #[tokio::test]
    async fn run_client_after_hook_unknown状态同样触发陈旧警告_不是只有running() {
        crate::cli::output::test_events::enable();
        let root = temp_dir("stale-execution-warning-unknown");
        std::fs::write(root.join("app.apk"), b"original bytes").unwrap();
        seed_journal_entry(&root, "job_unknown", "att_1", crate::hooks::journal::JournalStatus::Unknown);
        seed_journal_entry(&root, "job_unknown", "att_2", crate::hooks::journal::JournalStatus::Succeeded);

        let task = crate::config::project::TaskConfig { hooks: vec![client_after_hook(vec![vec!["true"]], 30)], ..Default::default() };
        let project = project_with_task("sign", task);
        let pull_result = sample_pull_result_with_artifact("job_unknown", &root.join("app.apk"));

        let (code, _) = run_client_after_hook(&root, &project, "sign", &pull_result, Emitter::machine(OutputFormat::Ndjson), false, &Default::default(), None).await.unwrap();
        assert_eq!(code, ExitCode::Success);

        let events = crate::cli::output::test_events::take();
        let warning = events
            .iter()
            .find_map(|e| match e {
                IdeEvent::Warning(w) if w.code == "CLIENT_AFTER_STALE_EXECUTION" => Some(w),
                _ => None,
            })
            .expect("att_1 是 Unknown（曾尝试确认但确认不了），必须发出陈旧警告，不能因为它对 is_terminal() 是 true 就被当成安全");
        assert!(warning.message.contains("att_1"), "警告必须点名 att_1");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 2026-09-09 F3（陈旧执行警告）：反证——全新 job（journal 里没有任何历史记录）不该
    /// 触发这条警告，避免每次正常首次执行都被一条无意义的噪音打扰。
    #[tokio::test]
    async fn run_client_after_hook_全新job没有历史记录时不发出陈旧警告() {
        crate::cli::output::test_events::enable();
        let root = temp_dir("stale-execution-warning-fresh");
        std::fs::write(root.join("app.apk"), b"original bytes").unwrap();

        let task = crate::config::project::TaskConfig { hooks: vec![client_after_hook(vec![vec!["true"]], 30)], ..Default::default() };
        let project = project_with_task("sign", task);
        let pull_result = sample_pull_result_with_artifact("job_fresh", &root.join("app.apk"));

        let (code, _) = run_client_after_hook(&root, &project, "sign", &pull_result, Emitter::machine(OutputFormat::Ndjson), false, &Default::default(), None).await.unwrap();
        assert_eq!(code, ExitCode::Success);

        let events = crate::cli::output::test_events::take();
        assert!(
            !events.iter().any(|e| matches!(e, IdeEvent::Warning(w) if w.code == "CLIENT_AFTER_STALE_EXECUTION")),
            "全新 job 没有任何历史记录，不该被误判成有陈旧执行"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn run_client_after_hook_未定义task返回usage() {
        let root = temp_dir("hook-task-not-found");
        let project = project_with_task("real-task", crate::config::project::TaskConfig::default());
        let pull_result = sample_pull_result_with_artifact("job_x", &root.join("app.apk"));
        let (code, published_raw_artifacts) = run_client_after_hook(&root, &project, "typo-task", &pull_result, Emitter::human(), false, &Default::default(), None).await.unwrap();
        assert!(published_raw_artifacts.is_none(), "task 不存在——没走到发布那一步");
        assert_eq!(code, ExitCode::Usage);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn run_client_after_hook_task没有配置client_after时按普通拉取收尾_不产出journal() {
        let root = temp_dir("hook-no-after");
        // TaskConfig::default() 的 hooks 是空列表——这个 task 存在，但没配 client.after。
        let project = project_with_task("t", crate::config::project::TaskConfig::default());
        let pull_result = sample_pull_result_with_artifact("job_x", &root.join("app.apk"));
        let (code, published_raw_artifacts) = run_client_after_hook(&root, &project, "t", &pull_result, Emitter::human(), false, &Default::default(), None).await.unwrap();
        assert!(published_raw_artifacts.is_none(), "task 存在但没配置 client.after——没走到发布那一步");
        assert_eq!(code, ExitCode::Success);
        // 反证：不该走到锁/journal 那一步——没配钩子等于什么都不用记。
        let journal = crate::hooks::journal::Journal::load(&root, "job_x").unwrap();
        assert!(journal.entries.is_empty(), "没有配置 client.after 时不该产出任何 journal 记录");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn run_client_after_hook_产物为空时返回usage_不执行钩子() {
        let root = temp_dir("hook-empty-artifacts");
        let task = crate::config::project::TaskConfig {
            hooks: vec![client_after_hook(vec![vec!["true"]], 30)],
            ..Default::default()
        };
        let project = project_with_task("t", task);
        let pull_result = PullResult { job_id: "job_x".into(), execution_id: None, manifest_digest: "sha256:x".into(), artifacts: vec![], status: forge_proto::generated::build_snapshot::BuildSnapshotStatus::Succeeded };
        let (code, published_raw_artifacts) = run_client_after_hook(&root, &project, "t", &pull_result, Emitter::human(), false, &Default::default(), None).await.unwrap();
        assert!(published_raw_artifacts.is_none(), "产物为空——没走到发布那一步");
        assert_eq!(code, ExitCode::Usage);
        let journal = crate::hooks::journal::Journal::load(&root, "job_x").unwrap();
        assert!(journal.entries.is_empty(), "空产物集合时应该在拿锁之前就拒绝，不留下任何 journal 痕迹");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 2026-09-08 复核 F11："pull exit0 不等于远端成功"——复核原始反例：用 failed + 合法
    /// artifact 的快照，钩子照跑、CLI=0。这里构造一个远端状态为 Failed、但仍然带着一个
    /// （陈旧/部分）产物的 `PullResult`，验证 client.after 必须在执行任何脚本之前拒绝，
    /// 用 `RemoteFailure` 而不是 `LocalActionFailed`（这不是本地失败，是远端本来就没成功）。
    #[tokio::test]
    async fn run_client_after_hook_远端job状态不是succeeded时拒绝执行_不执行任何脚本() {
        for status in [
            forge_proto::generated::build_snapshot::BuildSnapshotStatus::Failed,
            forge_proto::generated::build_snapshot::BuildSnapshotStatus::Expired,
            forge_proto::generated::build_snapshot::BuildSnapshotStatus::Canceled,
        ] {
            let root = temp_dir(&format!("f11-remote-not-succeeded-{status:?}"));
            std::fs::write(root.join("app.apk"), b"stale bytes from a failed build").unwrap();
            let marker = root.join("should-not-run.marker");
            let task = crate::config::project::TaskConfig {
                hooks: vec![client_after_hook(vec![vec!["sh", "-c", &format!("touch {}", marker.display())]], 30)],
                ..Default::default()
            };
            let project = project_with_task("sign", task);
            let job_id = format!("job_f11_{status:?}");
            let pull_result = sample_pull_result_with_status(&job_id, &root.join("app.apk"), status);

            let (code, published_raw_artifacts) = run_client_after_hook(&root, &project, "sign", &pull_result, Emitter::human(), false, &Default::default(), None).await.unwrap();
            assert_eq!(code, ExitCode::RemoteFailure, "状态 {status:?}：远端没有真正成功时应该拒绝执行 client.after，退出码是远端失败，不是本地失败");
            assert!(published_raw_artifacts.is_none(), "状态 {status:?}：远端未成功——没走到发布那一步");
            assert!(!marker.exists(), "状态 {status:?}：钩子脚本不该被执行——这正是复核反例'钩子照跑'指出的问题");

            let journal = crate::hooks::journal::Journal::load(&root, &job_id).unwrap();
            assert!(journal.entries.is_empty(), "状态 {status:?}：远端状态检查失败时不该留下任何 journal 记录（还没走到拿锁那一步）");

            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[tokio::test]
    async fn run_client_after_hook_锁被占用时返回not_ready_不覆盖已有journal() {
        let root = temp_dir("hook-lock-busy");
        let task = crate::config::project::TaskConfig {
            hooks: vec![client_after_hook(vec![vec!["true"]], 30)],
            ..Default::default()
        };
        let project = project_with_task("t", task);
        std::fs::write(root.join("app.apk"), b"original bytes").unwrap();
        let pull_result = sample_pull_result_with_artifact("job_locked", &root.join("app.apk"));

        // 手动先占锁，模拟"另一个前台正在处理同一个 job"。
        let _held = crate::hooks::journal::try_lock_job(&root, "job_locked").unwrap().expect("测试前提：应该能拿到锁");

        let (code, published_raw_artifacts) = run_client_after_hook(&root, &project, "t", &pull_result, Emitter::human(), false, &Default::default(), None).await.unwrap();
        assert!(published_raw_artifacts.is_none(), "锁被占用——没走到发布那一步");
        assert_eq!(code, ExitCode::NotReady, "锁被占用时必须是 NotReady——不是静默成功，也不是当成失败");
        let journal = crate::hooks::journal::Journal::load(&root, "job_locked").unwrap();
        assert!(journal.entries.is_empty(), "拿不到锁时不该写入任何 journal 记录（还没跑到那一步）");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 2026-09-08 复核（第二轮）F4 新回归①："返回的产物路径在进程结束后不存在"——旧实现
    /// 无论钩子有没有真正发布完成都无条件清理下载暂存目录，而返回值 `pull_result.artifacts`
    /// 从始至终没有被更新过，一直指向"即将被删掉"的暂存目录（单 job、hook 成功、CLI=0
    /// 就能复现，不需要并发）。这里直接模拟"下载暂存区"（`staging_like_src`），验证发布
    /// 完成之后带回的 `raw_artifacts` 指向一个**跟原始下载来源完全独立**的耐久位置——
    /// 删掉原始来源之后，`raw_artifacts` 里的路径依然可读、内容不变。
    #[tokio::test]
    async fn run_client_after_hook_成功后返回的产物路径就是输入路径本身_不会另外复制一份() {
        // 2026-09-08 复核（第三轮）之后：这条测试原本验证"run_client_after_hook 会把
        // 产物从一个可能被清理的暂存区，重定向到一份它自己复制出来的、更耐久的 raw/
        // 副本"——那个机制已经不存在了。现在的设计是反过来的：耐久性是**调用方**
        // （`run_inner`）的责任——它把下载目标定成一个从下载前就确定、从不清理的独占
        // 目录（见 `run_inner` 里 `raw_dir` 的大段注释），`run_client_after_hook` 收到的
        // `pull_result.artifacts[].path` 因此天然已经耐久，它不需要（也不再）替调用方
        // 再复制一份"更耐久"的版本，原样信任并原样返回。
        //
        // 这条测试改为验证这个新契约本身：返回的 `raw_artifacts` 精确等于输入的
        // `pull_result.artifacts`（同一个路径，不是复制品）；如果调用方自己不负责任地
        // 删除了这个路径背后的存储，返回值当然会跟着失效——那正好反过来证明了为什么
        // `run_inner` 绝不能删除它分配的 raw_dir（这条端到端属性由
        // `docs/testing` 记录的 `seed-race.ts`/`targeted.ts` 等真实子进程探针验证，
        // 不是这条单测的职责）。
        let root = temp_dir("f4-no-redirect");
        let durable_src = root.join("already-durable-dir"); // 模拟 run_inner 分配好的独占 raw_dir。
        std::fs::create_dir_all(&durable_src).unwrap();
        std::fs::write(durable_src.join("app.apk"), b"original bytes").unwrap();

        let task = crate::config::project::TaskConfig { hooks: vec![client_after_hook(vec![vec!["true"]], 30)], ..Default::default() };
        let project = project_with_task("sign", task);
        let pull_result = sample_pull_result_with_artifact("job_durable", &durable_src.join("app.apk"));

        let (code, published_raw_artifacts) = run_client_after_hook(&root, &project, "sign", &pull_result, Emitter::human(), false, &Default::default(), None).await.unwrap();
        assert_eq!(code, ExitCode::Success);
        let published = published_raw_artifacts.expect("成功发布之后必须带回 raw_artifacts");
        assert_eq!(published, pull_result.artifacts, "raw_artifacts 必须精确等于输入，不是另外复制出来的一份");
        assert_eq!(PathBuf::from(&published[0].path), durable_src.join("app.apk"), "路径必须还是调用方传入的那个，没有被重定向到别的地方");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn run_client_after_hook_成功执行_journal记录succeeded_raw与work互相独立() {
        let root = temp_dir("hook-success");
        std::fs::write(root.join("app.apk"), b"original bytes").unwrap();
        let task = crate::config::project::TaskConfig {
            hooks: vec![client_after_hook(vec![vec!["sh", "-c", "echo hook output"]], 30)],
            ..Default::default()
        };
        let project = project_with_task("sign", task);
        let pull_result = sample_pull_result_with_artifact("job_ok", &root.join("app.apk"));

        let (code, published_raw_artifacts) = run_client_after_hook(&root, &project, "sign", &pull_result, Emitter::human(), false, &Default::default(), None).await.unwrap();
        let published_raw_artifacts = published_raw_artifacts.expect("成功执行——发布已经完成");
        assert_eq!(code, ExitCode::Success);
        // 2026-09-08 复核（第三轮）之后：raw_artifacts 恒等于调用前的 pull_result.artifacts
        // ——不是重新复制出来的一份，raw 从下载阶段起就已经耐久（见 `run_client_after_hook`
        // 文档注释）。
        assert_eq!(published_raw_artifacts, pull_result.artifacts, "raw_artifacts 必须原样等于输入的 pull_result.artifacts，不是另一份复制品");

        // journal：唯一一条 attempt，Succeeded，一步，退出码 0。
        let journal = crate::hooks::journal::Journal::load(&root, "job_ok").unwrap();
        assert_eq!(journal.entries.len(), 1);
        let entry = &journal.entries[0];
        assert_eq!(entry.on, HookOn::Client);
        assert_eq!(entry.phase, HookPhase::After);
        assert_eq!(entry.attempt_id, "att_1", "全新 job 的第一次尝试应该是 att_1");
        assert_eq!(entry.status, crate::hooks::journal::JournalStatus::Succeeded);
        assert_eq!(entry.steps.len(), 1);
        assert_eq!(entry.steps[0].exit_code, Some(0));

        // 2026-09-08 复核（第二轮）F9："hash 不是计划快照"——journal 现在必须带回冻结的
        // 实际 HookSpec（不只是 plan_digest 这个哈希）与本次输入产物的逐条摘要（不只是
        // 一个笼统的 manifest_digest）。
        let frozen = entry.frozen_spec.as_ref().expect("成功执行之后 frozen_spec 必须是 Some——这次到底跑的是什么脚本必须能读出来，不能只有一个哈希");
        assert_eq!(frozen.script, vec![vec!["sh".to_string(), "-c".to_string(), "echo hook output".to_string()]], "frozen_spec 必须是真正喂给执行核的那份脚本内容");
        assert_eq!(frozen.timeout_secs, 30);
        assert_eq!(entry.artifact_digests.len(), 1, "本次输入只有一个产物，摘要集合应该逐条对应，不多不少");
        assert_eq!(entry.artifact_digests[0].relative_path, "app.apk");
        assert_eq!(entry.artifact_digests[0].digest.as_deref(), Some("deadbeef"), "摘要必须是这次真实产物的 digest，不是编造值");

        // 2026-09-08 复核（第三轮）之后："raw" 不再是这个模块另外复制出来的一份、挂在
        // `isolation_root(job_id, attempt_id)/raw/` 下——它就是调用方传进来的
        // `pull_result.artifacts[0].path` 本身（这条测试里是 `root/app.apk`，模拟
        // `run_inner` 已经把它下载到一个耐久位置）。`work/` 仍然按 attempt_id 分层。
        let iso_root = crate::hooks::isolation::isolation_root(&root, "job_ok", "att_1");
        assert_eq!(std::fs::read(root.join("app.apk")).unwrap(), b"original bytes", "raw 就是输入产物本身，原地不变");
        assert_eq!(std::fs::read(iso_root.join("work/app.apk")).unwrap(), b"original bytes");
        assert!(iso_root.join("result").is_dir(), "result 目录应该已经建出来（即使这个钩子没往里写东西）");
        assert!(!iso_root.join("raw").exists(), "raw/ 不再是这个模块创建的子目录——不应该凭空出现一个空的 raw/");

        // 原地"签名"：直接改 work 里的字节，确认原始产物（"raw"）不受影响——这是"两者
        // 必须是独立字节，不是 hardlink"这条设计要求在【接线层】的复验（`hooks::isolation`
        // 自己的单测已经从机制层面验过，这里验证的是"经过这整条编排代码路径产出的文件，
        // 同样满足这个属性"，不是重复测试同一件事的两个不同说法）。
        std::fs::write(iso_root.join("work/app.apk"), b"signed bytes!").unwrap();
        assert_eq!(std::fs::read(root.join("app.apk")).unwrap(), b"original bytes", "原始产物必须原样不变");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 2026-09-08 复核 F9："journal 没有逐步落盘"——之前只在整个 `run_hook()` 跑完之后才
    /// 整体写一次 journal。这里构造一个两步的钩子，第二步 `sleep` 一会儿，在**第二步还没
    /// 完成、整个调用还没返回**的窗口期轮询 journal 文件，验证第一步的结果已经能被读到
    /// ——不是"钩子整体跑完之后才第一次看见任何 steps"。
    #[tokio::test]
    async fn run_client_after_hook_journal逐步落盘_不用等整个钩子跑完就能看到已完成的步骤() {
        let root = temp_dir("f9-incremental-journal");
        std::fs::write(root.join("app.apk"), b"original bytes").unwrap();
        let task = crate::config::project::TaskConfig {
            hooks: vec![client_after_hook(vec![vec!["sh", "-c", "exit 0"], vec!["sh", "-c", "sleep 2"]], 30)],
            ..Default::default()
        };
        let project = project_with_task("sign", task);
        let pull_result = sample_pull_result_with_artifact("job_incremental", &root.join("app.apk"));

        let root2 = root.clone();
        let project2 = project.clone();
        let pull_result2 = pull_result.clone();
        let handle = tokio::spawn(async move {
            run_client_after_hook(&root2, &project2, "sign", &pull_result2, Emitter::human(), false, &Default::default(), None).await
        });

        // 轮询 journal，等到能看到 steps 至少有一条——这必须发生在整个调用完成之前
        // （第二步还在 sleep 2 秒），否则说明落盘仍然是"整槽跑完才整体写一次"（F9 的原始
        // 缺陷：真实父进程死亡样本里，事件日志已经有 StepFinished0，journal 却仍是
        // running/steps=[]，跟这条测试想验证的属性正好相反）。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Ok(journal) = crate::hooks::journal::Journal::load(&root, "job_incremental")
                && journal.entries.first().is_some_and(|e| !e.steps.is_empty())
            {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "5 秒内应该能看到第一步的记录已经落盘（第二步还在 sleep 2 秒，整个调用不该已经结束）");
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        // 反证：看到第一步落盘的这一刻，整个调用确实还没完成——不是因为两步都跑得极快、
        // 轮询循环刚好在调用完成之后才第一次检查到（那样这条测试就什么都没证明）。
        assert!(!handle.is_finished(), "看到第一步落盘的时候，整个钩子调用应该还没结束（第二步仍在 sleep）");

        let (code, raw_artifacts) = handle.await.unwrap().unwrap();
        assert_eq!(code, ExitCode::Success);
        assert!(raw_artifacts.is_some(), "成功发布之后应该带回耐久的 raw_artifacts");
        let journal = crate::hooks::journal::Journal::load(&root, "job_incremental").unwrap();
        assert_eq!(journal.entries[0].steps.len(), 2, "调用完成之后 journal 应该有完整的两步");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 2026-09-08 复核（第三轮）："checkpoint 失败不能 best-effort 继续"——这里验证的是
    /// **真实接线**：第 0 步正常退出 0，但顺手把 journal 状态目录（`.forge/state/hooks`）
    /// 换成一个同名的普通文件，让紧随其后的逐步 checkpoint 落盘（`Journal::save` 内部的
    /// `create_dir_all`）必然失败——不依赖真实磁盘故障或权限操作，用一个脚本动作就能
    /// 确定性触发。`hooks::exec` 模块里已经有一条更纯粹的单测（直接注入一次 `Err`，只测
    /// `run_hook` 循环体本身的反应）；这条测试补的是"pull.rs 里的真实回调真的把落盘失败
    /// 转成了 `Err` 返回给 `run_hook`"这一半接线，两条测试合起来才是完整覆盖。
    ///
    /// 目录损坏之后，第 0 步自己的 checkpoint 落盘、以及 `run_hook` 返回之后的终态落盘
    /// 会撞上同一处损坏、两次都失败——这里不追求把两者分开断言，核心断言只有一个：
    /// **第二步（会留下 `SHOULD_NOT_RUN` 标记文件）确实从未被启动**。
    #[tokio::test]
    async fn run_client_after_hook_journal状态目录损坏导致checkpoint落盘失败时_下一步真的从未被启动() {
        let root = temp_dir("checkpoint-blocks-next-step");
        std::fs::write(root.join("app.apk"), b"original bytes").unwrap();
        let marker = root.join("SHOULD_NOT_RUN");
        let task = crate::config::project::TaskConfig {
            hooks: vec![client_after_hook(
                vec![
                    vec!["sh", "-c", "rm -rf .forge/state/hooks && touch .forge/state/hooks"],
                    vec!["sh", "-c", "touch SHOULD_NOT_RUN"],
                ],
                30,
            )],
            ..Default::default()
        };
        let project = project_with_task("sign", task);
        let pull_result = sample_pull_result_with_artifact("job_checkpoint_stop", &root.join("app.apk"));

        let result = run_client_after_hook(&root, &project, "sign", &pull_result, Emitter::human(), false, &Default::default(), None).await;
        assert!(result.is_err(), "journal 状态目录损坏时终态落盘也会失败，整条调用应该报错，不是假装成功");
        assert!(!marker.exists(), "第二步不该被启动——checkpoint 落盘失败必须在下一步开始之前拦住，不是跑完再说");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 2026-09-08 复核 F10："机器面缺最终 Completed/结构化错误"——成功时必须能看到一条
    /// `IdeEvent::Completed`，`jobStatus=Succeeded`；旧实现完全没有这条事件，机器面只能
    /// 从"事件流不再有新事件了"这种消极信号猜结果。用 `Emitter::machine` + `test_events`
    /// 捕获真实写出的事件（`Emitter::human` 的 `event()` 是 no-op，测不出这个属性——见
    /// `cli::output::test_events` 文档注释）。
    #[tokio::test]
    async fn run_client_after_hook_成功时机器面能看到completed事件_且step事件带attempt_id() {
        crate::cli::output::test_events::enable();
        let root = temp_dir("f10-completed-event");
        std::fs::write(root.join("app.apk"), b"original bytes").unwrap();
        let task = crate::config::project::TaskConfig { hooks: vec![client_after_hook(vec![vec!["true"]], 30)], ..Default::default() };
        let project = project_with_task("sign", task);
        let pull_result = sample_pull_result_with_artifact("job_f10_ok", &root.join("app.apk"));

        let (code, published_raw_artifacts) = run_client_after_hook(&root, &project, "sign", &pull_result, crate::cli::output::Emitter::machine(crate::cli::output::OutputFormat::Ndjson), false, &Default::default(), None)
            .await
            .unwrap();
        assert_eq!(code, ExitCode::Success);
        assert!(published_raw_artifacts.is_some(), "成功执行——发布已经完成");

        let events = crate::cli::output::test_events::take();
        let completed = events.iter().find_map(|e| match e {
            crate::ide::events::IdeEvent::Completed(c) => Some(c),
            _ => None,
        });
        let completed = completed.expect("成功执行 client.after 之后，机器面必须能看到一条 Completed 事件");
        assert_eq!(completed.job_status, crate::ide::events::TerminalJobStatus::Succeeded);
        assert_eq!(completed.job_id.as_deref(), Some("job_f10_ok"));
        assert_eq!(completed.exit_code, ExitCode::Success.as_i32() as i64);

        let step_finished = events.iter().find_map(|e| match e {
            crate::ide::events::IdeEvent::HookStepFinished(s) => Some(s),
            _ => None,
        });
        let step_finished = step_finished.expect("应该有 HookStepFinished 事件");
        assert_eq!(step_finished.attempt_id, "att_1", "step 事件必须带 attemptId，不然 IDE 分不清多次 attempt 的事件属于哪一次");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// F10 的失败半边：钩子失败时机器面应该看到一条**结构化**的 `Error` 事件（区分
    /// "启动失败"/"步骤超时"/"步骤失败"，不是一个笼统的退出码），不是完全沉默——复核实测
    /// "hook exit 23 时机器面 completedCount=0/errorCount=0"，本该有一条 Error 却什么都没有。
    #[tokio::test]
    async fn run_client_after_hook_失败时机器面能看到结构化error事件() {
        crate::cli::output::test_events::enable();
        let root = temp_dir("f10-error-event");
        std::fs::write(root.join("app.apk"), b"original bytes").unwrap();
        let task = crate::config::project::TaskConfig { hooks: vec![client_after_hook(vec![vec!["sh", "-c", "exit 23"]], 30)], ..Default::default() };
        let project = project_with_task("sign", task);
        let pull_result = sample_pull_result_with_artifact("job_f10_fail", &root.join("app.apk"));

        let (code, published_raw_artifacts) = run_client_after_hook(&root, &project, "sign", &pull_result, crate::cli::output::Emitter::machine(crate::cli::output::OutputFormat::Ndjson), false, &Default::default(), None)
            .await
            .unwrap();
        assert_eq!(code, ExitCode::LocalActionFailed);
        assert!(published_raw_artifacts.is_some(), "脚本失败发生在发布之后——产物仍然已经发布");

        let events = crate::cli::output::test_events::take();
        let error = events.iter().find_map(|e| match e {
            crate::ide::events::IdeEvent::Error(err) => Some(err),
            _ => None,
        });
        let error = error.expect("钩子失败时机器面必须能看到一条 Error 事件，不能完全沉默");
        assert_eq!(error.code, "CLIENT_AFTER_STEP_FAILED", "结构化错误码应该指明是'步骤失败'，不是笼统的退出码");
        assert_eq!(error.stage, "client.after");
        assert_eq!(error.exit_code, ExitCode::LocalActionFailed.as_i32() as i64);
        assert!(!error.retryable, "本地脚本失败不该被标成可重试——重跑需要用户显式 --rerun-hooks，不是插件自动重试");

        // 反证：不应该同时又发一条 Completed（两条终态信号同时出现，消费方会犯糊涂）。
        assert!(!events.iter().any(|e| matches!(e, crate::ide::events::IdeEvent::Completed(_))), "失败时不该同时发 Completed，终态信号只能有一条");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 2026-09-08 复核 F6："pull 的 CLI 追加绕过总预算"——复核原始反例：1 步（配置里已有）
    /// + `--append-hook` 32 次 = 33 步，超出 client 侧 32 步预算，旧实现真的跑了 33 步、
    /// CLI=0。这里验证超出预算时整个调用应该在**任何脚本执行之前**就被拒绝——不能"先跑了
    /// 配置里原有的那一步，发现追加之后超预算才拒绝"。
    #[tokio::test]
    async fn run_client_after_hook_append_hook追加超出预算时返回usage_不执行任何脚本() {
        let root = temp_dir("f6-budget-overflow");
        std::fs::write(root.join("app.apk"), b"original bytes").unwrap();
        let marker = root.join("should-not-run.marker");
        let task = crate::config::project::TaskConfig {
            hooks: vec![client_after_hook(vec![vec!["sh", "-c", &format!("touch {}", marker.display())]], 30)],
            ..Default::default()
        };
        let project = project_with_task("sign", task);
        let pull_result = sample_pull_result_with_artifact("job_budget", &root.join("app.apk"));

        let append: Vec<String> = (0..32).map(|_| r#"{"on":"client","phase":"after","script":[["true"]]}"#.to_string()).collect();
        let hooks = crate::cli::task::HookOverrideArgs { append_hook: append, ..Default::default() };


        let (code, published_raw_artifacts) = run_client_after_hook(&root, &project, "sign", &pull_result, Emitter::human(), false, &hooks, None).await.unwrap();
        assert_eq!(code, ExitCode::Usage, "CLI 追加之后总步数（1+32=33）超出 client 侧 32 步预算，应该被拒绝，不是真的跑 33 步");
        assert!(published_raw_artifacts.is_none(), "预算超出——没走到发布那一步");
        assert!(!marker.exists(), "超出预算时配置里原有的那一步也不该被执行——预算校验必须在任何脚本执行之前，不能'先跑了再发现超预算'");

        let journal = crate::hooks::journal::Journal::load(&root, "job_budget").unwrap();
        assert!(journal.entries.is_empty(), "预算校验失败时不该留下任何 journal 记录（还没走到拿锁/建 attempt 那一步）");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn run_client_after_hook_钩子失败时返回local_action_failed_journal记录失败步骤() {
        let root = temp_dir("hook-fail");
        std::fs::write(root.join("app.apk"), b"original bytes").unwrap();
        let task = crate::config::project::TaskConfig {
            hooks: vec![client_after_hook(vec![vec!["sh", "-c", "exit 7"]], 30)],
            ..Default::default()
        };
        let project = project_with_task("sign", task);
        let pull_result = sample_pull_result_with_artifact("job_fail", &root.join("app.apk"));


        let (code, published_raw_artifacts) = run_client_after_hook(&root, &project, "sign", &pull_result, Emitter::human(), false, &Default::default(), None).await.unwrap();
        assert_eq!(code, ExitCode::LocalActionFailed, "本地钩子非零退出必须映射到 LocalActionFailed(6)，不是 Usage/Infra");
        assert!(published_raw_artifacts.is_some(), "脚本失败发生在发布之后——产物仍然已经发布");

        let journal = crate::hooks::journal::Journal::load(&root, "job_fail").unwrap();
        assert_eq!(journal.entries.len(), 1);
        let entry = &journal.entries[0];
        assert_eq!(entry.status, crate::hooks::journal::JournalStatus::Failed);
        assert_eq!(entry.steps.len(), 1, "唯一一步失败了，应该恰好记一条——不多不少");
        assert_eq!(entry.steps[0].exit_code, Some(7), "必须保留真实子步骤退出码（28号§四原话：保留真实子步骤exitCode/signal）");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 反证 §㊸/§67 那类"更笨的实现也能通过"：一个把 `first_failure_index()` 换成
    /// "永远取最后一步"的错误实现，在只有一步的场景下无法被上面那条测试戳穿（第一步
    /// 恰好也是最后一步）。这条用两步、第一步失败，验证真正停在第一步、且 journal 里
    /// 只有一条 StepResult（第二步压根没跑），不是"跑了两步但汇总层挑错了哪个"。
    #[tokio::test]
    async fn run_client_after_hook_第一步失败时第二步不会执行_journal只有一条step() {
        let root = temp_dir("hook-fail-first-of-two");
        std::fs::write(root.join("app.apk"), b"original bytes").unwrap();
        let marker = root.join("second-step-ran.marker");
        let task = crate::config::project::TaskConfig {
            hooks: vec![client_after_hook(
                vec![vec!["sh", "-c", "exit 3"], vec!["sh", "-c", &format!("touch {}", marker.display())]],
                30,
            )],
            ..Default::default()
        };
        let project = project_with_task("sign", task);
        let pull_result = sample_pull_result_with_artifact("job_fail2", &root.join("app.apk"));


        let (code, published_raw_artifacts) = run_client_after_hook(&root, &project, "sign", &pull_result, Emitter::human(), false, &Default::default(), None).await.unwrap();
        assert_eq!(code, ExitCode::LocalActionFailed);
        assert!(published_raw_artifacts.is_some(), "第一步失败发生在发布之后——产物仍然已经发布");
        assert!(!marker.exists(), "第一步失败后第二步不该被执行");

        let journal = crate::hooks::journal::Journal::load(&root, "job_fail2").unwrap();
        assert_eq!(journal.entries[0].steps.len(), 1, "只应该记录跑过的那一步，不是配置里声明的两步");
        assert_eq!(journal.entries[0].steps[0].exit_code, Some(3));

        let _ = std::fs::remove_dir_all(&root);
    }

    // ============================================================================
    // `--resume-hooks` / `--rerun-hooks`（28 号 §五.2）——团队反复强调的陷阱："最自然的
    // 实现是没成功就重跑，而那正是设计明确禁止的"。下面这组测试的核心不是"resume/rerun
    // 返回了正确的退出码"，是**用一个会留下副作用痕迹的钩子脚本，证明它真的没有被执行**
    // ——只断言退出码，一个"看到 failed/unknown 就悄悄重跑一遍"的错误实现同样能凑出正确
    // 的退出码（重跑的脚本如果碰巧也失败，退出码照样是 LocalActionFailed）。§㊸ 自查：
    // 有没有一个更笨的实现（unknown/failed 直接重跑）也能通过只看退出码的测试？有——
    // 所以每条都额外断言 marker 文件不存在 + journal 没有新增 attempt。
    // ============================================================================

    /// 直接往 journal 文件里写一条记录，不经过真实执行——用于"模拟上次已经有一次尝试"
    /// 这个前提条件，不是在测 journal 模块本身（那个模块自己的测试已经覆盖）。
    fn seed_journal_entry(root: &Path, job_id: &str, attempt_id: &str, status: crate::hooks::journal::JournalStatus) {
        let mut journal = crate::hooks::journal::Journal::load(root, job_id).unwrap();
        journal.upsert(crate::hooks::journal::JournalEntry {
            on: HookOn::Client,
            phase: HookPhase::After,
            attempt_id: attempt_id.to_string(),
            status,
            plan_digest: "sha256:seed".to_string(),
            frozen_spec: None,
            artifact_digests: vec![],
            steps: vec![],
            created_at_ms: 1000,
            updated_at_ms: 1000,
        });
        journal.save(root, job_id).unwrap();
    }

    // 2026-09-08 复核 F8 之后：`resume_client_after` 不再需要 task/project/pull_result
    // ——只需要 `job_id`（journal 按 job_id 记，不看是哪个 task）。下面这组测试直接调用
    // 它本身，不再借道 `run_client_after_hook` 搭一套 task/hooks 脚手架去间接触发——
    // 那套脚手架现在纯属多余：resume 从不读 task 配置，连"会不会不小心执行了脚本"这类
    // marker 文件反证都不再需要，因为 resume_client_after 的签名里已经没有任何东西能让
    // 它执行脚本（没有 HookSpec，没有 hooks::exec 的调用点）。

    #[tokio::test]
    async fn resume_client_after_没有历史记录时返回usage_不创建任何记录() {
        let root = temp_dir("resume-no-history");
        let code = resume_client_after(&root, "job_resume_none", Emitter::human()).await.unwrap();
        assert_eq!(code, ExitCode::Usage, "本机没有该 job 的历史记录时应该报 Usage，不是当成成功或失败");
        let journal = crate::hooks::journal::Journal::load(&root, "job_resume_none").unwrap();
        assert!(journal.entries.is_empty(), "resume 不应该在没有历史时创建任何记录");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn resume_client_after_上次已成功_不重复执行_返回success() {
        let root = temp_dir("resume-succeeded");
        seed_journal_entry(&root, "job_resume_ok", "att_1", crate::hooks::journal::JournalStatus::Succeeded);

        let code = resume_client_after(&root, "job_resume_ok", Emitter::human()).await.unwrap();
        assert_eq!(code, ExitCode::Success);

        let journal = crate::hooks::journal::Journal::load(&root, "job_resume_ok").unwrap();
        assert_eq!(journal.entries.len(), 1, "resume 不应该新建 attempt");
        assert_eq!(journal.entries[0].attempt_id, "att_1");
        assert_eq!(journal.entries[0].status, crate::hooks::journal::JournalStatus::Succeeded);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 这是整组测试里最重要的一条——团队原话："`unknown` 那条是最容易做错的——最自然的
    /// 实现是『没成功就重跑』，而那正是设计明确禁止的"。三种状态共用同一个 match 分支
    /// （`resume_client_after` 的 `other => {...}`），一次性覆盖，不是因为偷懒合并，是
    /// 因为它们本来就该走同一条代码路径，分开写三条除了重复什么都不多验证。
    #[tokio::test]
    async fn resume_client_after_失败或未知或已取消状态不自动重跑() {
        for status in [
            crate::hooks::journal::JournalStatus::Failed,
            crate::hooks::journal::JournalStatus::Unknown,
            crate::hooks::journal::JournalStatus::Canceled,
        ] {
            let root = temp_dir(&format!("resume-no-auto-rerun-{status:?}"));
            let job_id = format!("job_resume_{status:?}");
            seed_journal_entry(&root, &job_id, "att_1", status);

            let code = resume_client_after(&root, &job_id, Emitter::human()).await.unwrap();
            assert_eq!(
                code,
                ExitCode::LocalActionFailed,
                "状态 {status:?}：resume 必须只报告状态、不自动重跑（28号§五.2明确禁止的'没成功就重跑'）"
            );

            let journal = crate::hooks::journal::Journal::load(&root, &job_id).unwrap();
            assert_eq!(journal.entries.len(), 1, "状态 {status:?}：resume 不应该新建 attempt");
            assert_eq!(journal.entries[0].attempt_id, "att_1");
            assert_eq!(journal.entries[0].status, status, "状态 {status:?}：resume 不应该改写既有终态");

            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[tokio::test]
    async fn resume_client_after_陈旧running状态被拿到锁后重新分类为unknown() {
        let root = temp_dir("resume-stale-running");
        seed_journal_entry(&root, "job_resume_stale", "att_1", crate::hooks::journal::JournalStatus::Running);
        // 刻意不持锁——模拟"上次留下 Running 的那个进程已经崩溃/被杀"，锁文件此刻是自由的。

        let code = resume_client_after(&root, "job_resume_stale", Emitter::human()).await.unwrap();
        assert_eq!(code, ExitCode::LocalActionFailed, "陈旧 Running 被识别后按 Unknown 处理，同样不自动重跑");

        let journal = crate::hooks::journal::Journal::load(&root, "job_resume_stale").unwrap();
        assert_eq!(journal.entries.len(), 1, "重新分类不应该新建 attempt，是原地更正状态");
        assert_eq!(journal.entries[0].attempt_id, "att_1");
        assert_eq!(
            journal.entries[0].status,
            crate::hooks::journal::JournalStatus::Unknown,
            "拿到锁后必须把陈旧的 Running 落盘更正成 Unknown，不能让一条误导性的 Running 继续留在 journal 里"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn resume_client_after_running且锁被真实占用时返回not_ready_不修改journal() {
        let root = temp_dir("resume-running-locked");
        seed_journal_entry(&root, "job_resume_live", "att_1", crate::hooks::journal::JournalStatus::Running);

        // 真实持锁，模拟另一个前台进程确实还在处理这个 job——跟上一条"陈旧 Running"唯一的
        //区别就是这把锁真的被占着，resume 必须能区分这两种情况，不能都当成陈旧的。
        let _held = crate::hooks::journal::try_lock_job(&root, "job_resume_live").unwrap().expect("测试前提：应该能拿到锁");

        let code = resume_client_after(&root, "job_resume_live", Emitter::human()).await.unwrap();
        assert_eq!(code, ExitCode::NotReady, "锁被真实占用时必须是 NotReady，不能猜它是陈旧的");

        let journal = crate::hooks::journal::Journal::load(&root, "job_resume_live").unwrap();
        assert_eq!(
            journal.entries[0].status,
            crate::hooks::journal::JournalStatus::Running,
            "拿不到锁时不能擅自把状态改成 Unknown——不知道它是不是陈旧的，不能猜"
        );

        drop(_held);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn rerun_hooks_无论上次状态如何都创建新attempt并真正执行() {
        let root = temp_dir("rerun-creates-new-attempt");
        std::fs::write(root.join("app.apk"), b"original bytes").unwrap();
        let task =
            crate::config::project::TaskConfig { hooks: vec![client_after_hook(vec![vec!["sh", "-c", "echo rerun output"]], 30)], ..Default::default() };
        let project = project_with_task("sign", task);
        let pull_result = sample_pull_result_with_artifact("job_rerun", &root.join("app.apk"));
        // 上一次是 Failed——如果 rerun 被做成"看到失败就跳过/复用旧记录"，这条测试会抓到。
        seed_journal_entry(&root, "job_rerun", "att_1", crate::hooks::journal::JournalStatus::Failed);


        let (code, published_raw_artifacts) = run_client_after_hook(&root, &project, "sign", &pull_result, Emitter::human(), true, &Default::default(), None).await.unwrap();
        assert_eq!(code, ExitCode::Success, "rerun 应该真正重新执行，这次的脚本会成功");
        assert!(published_raw_artifacts.is_some(), "rerun 真正执行——发布已经完成");

        let journal = crate::hooks::journal::Journal::load(&root, "job_rerun").unwrap();
        assert_eq!(journal.entries.len(), 2, "rerun 必须开一个新 attempt，不是复用/覆盖旧的那条");
        assert_eq!(journal.entries[0].attempt_id, "att_1");
        assert_eq!(journal.entries[0].status, crate::hooks::journal::JournalStatus::Failed, "旧的 attempt 记录不应该被 rerun 篡改");
        let new_entry = journal.entries.iter().find(|e| e.attempt_id == "att_2").expect("rerun 应该产出 att_2");
        assert_eq!(new_entry.status, crate::hooks::journal::JournalStatus::Succeeded);
        assert_eq!(new_entry.steps.len(), 1);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn rerun_hooks_没有历史记录时按正常首次执行处理() {
        let root = temp_dir("rerun-no-history");
        std::fs::write(root.join("app.apk"), b"original bytes").unwrap();
        let task = crate::config::project::TaskConfig { hooks: vec![client_after_hook(vec![vec!["true"]], 30)], ..Default::default() };
        let project = project_with_task("sign", task);
        let pull_result = sample_pull_result_with_artifact("job_rerun_fresh", &root.join("app.apk"));


        let (code, published_raw_artifacts) = run_client_after_hook(&root, &project, "sign", &pull_result, Emitter::human(), true, &Default::default(), None).await.unwrap();
        assert_eq!(code, ExitCode::Success, "没有历史记录时 --rerun-hooks 不应该报错，按第一次执行处理");
        assert!(published_raw_artifacts.is_some(), "rerun 首次执行——发布已经完成");

        let journal = crate::hooks::journal::Journal::load(&root, "job_rerun_fresh").unwrap();
        assert_eq!(journal.entries.len(), 1);
        assert_eq!(journal.entries[0].attempt_id, "att_1");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// `run_inner` 最开头的早期校验（在任何联网/落盘之前）：`--rerun-hooks` 离开 `--task`
    /// 直接拒绝（它要真的重新执行一遍钩子，必须知道用哪个 task 当前的 HookSpec）。
    /// `pull_args()` 默认的 `job_id=Some("job_test1")` 在真实环境下会继续往下走网络请求，
    /// 如果校验顺序被移到后面，这条测试会因为网络/IO 报错而不是拿到 Usage，从而露出来。
    #[tokio::test]
    async fn run_inner_rerun_hooks缺少task时早期拒绝() {
        let mut args = pull_args();
        args.rerun_hooks = true;
        let (code, result) = run_inner(&args, Emitter::human()).await.unwrap();
        assert_eq!(code, ExitCode::Usage);
        assert!(result.is_none());
    }

    /// 反证 2026-09-08 复核 F8 的修复：`--resume-hooks` **不再**要求 `--task`——journal
    /// 按 job_id 记录，不看是哪个 task 提交/后处理的，resume 只读本地状态，不需要知道
    /// 当前配置了什么 task。用 `run_inner` 而不是 `resume_client_after` 本身，是要连带
    /// 验证调用方（`run_inner` 最开头那条校验）真的放宽了，不是只改了
    /// `resume_client_after` 的签名、调用方还在用旧校验拦；`resume_client_after` 自己的
    /// 签名已经不接受 task_name，测它自己测不出"调用方还在拦"这类回归。
    ///
    /// 测试环境的 cwd 没有真实 `.forge/config.toml`，`ProjectConfig::discover` 会报错
    /// ——这正是"没有命中早期 Usage 拒绝、已经往下走到了下一步"的证据：如果早期校验
    /// 还在拦 resume_hooks，会干净地拿到 `Ok((ExitCode::Usage, None))`，不会走到工程
    /// 发现这一步才报错。
    #[tokio::test]
    async fn run_inner_resume_hooks不要求task_不会命中早期拒绝() {
        let mut args = pull_args();
        args.resume_hooks = true;
        args.task = None;
        // Err(_) 分支（预期：早期校验没拦，往下走到了 ProjectConfig::discover 才报错）
        // 不需要断言什么，`if let` 天然覆盖——不用 `match` 硬留一个空臂。
        if let Ok((code, _)) = run_inner(&args, Emitter::human()).await {
            assert_ne!(code, ExitCode::Usage, "resume_hooks 不该再要求 --task，不该被早期校验拒绝");
        }
    }

    // ============================================================================
    // `--hook`/`--append-hook`/`--no-hook`（28 号 §二）在 `pull --task` 真实执行时的接线——
    // `apply_hook_overrides` 本身的语义（互斥/追加/timeout 不被隐式修改）已经在
    // `config::project` 单独测过，这里只验证一件事：这三个 flag 真的改变了
    // **即将被执行的脚本**，不是只在 `forge run --task --dry-run` 的预览 JSON 里"看起来生效"
    // ——跟 dry-run 共用同一个 `HookOverrideArgs`/`apply_hook_overrides`，但两条路径各自
    // 独立接线，只测其中一条不能代表另一条也接对了（这正是本批一路遵循的判据：两条本该
    // 一致的路径，必须分别证明，不能只证明一条）。
    // ============================================================================

    #[tokio::test]
    async fn run_client_after_hook_hook覆盖真的替换了即将执行的脚本_不只是dry_run里生效() {
        let root = temp_dir("hook-override-replace");
        std::fs::write(root.join("app.apk"), b"original bytes").unwrap();
        let original_marker = root.join("original-ran.marker");
        let overridden_marker = root.join("overridden-ran.marker");
        let task = crate::config::project::TaskConfig {
            hooks: vec![client_after_hook(vec![vec!["sh", "-c", &format!("touch {}", original_marker.display())]], 30)],
            ..Default::default()
        };
        let project = project_with_task("sign", task);
        let pull_result = sample_pull_result_with_artifact("job_hook_override", &root.join("app.apk"));

        let override_json = format!(r#"{{"on":"client","phase":"after","script":[["sh","-c","touch {}"]]}}"#, overridden_marker.display());
        let hooks = crate::cli::task::HookOverrideArgs { hook: vec![override_json], ..Default::default() };


        let (code, published_raw_artifacts) = run_client_after_hook(&root, &project, "sign", &pull_result, Emitter::human(), false, &hooks, None).await.unwrap();
        assert_eq!(code, ExitCode::Success);
        assert!(published_raw_artifacts.is_some(), "hook 覆盖替换之后正常执行——发布已经完成");
        assert!(!original_marker.exists(), "配置里原来的脚本不该被执行——它已经被 --hook 替换掉了");
        assert!(overridden_marker.exists(), "--hook 覆盖的脚本应该是真正被执行的那一个");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn run_client_after_hook_append_hook真的追加了将要执行的步骤() {
        let root = temp_dir("hook-override-append");
        std::fs::write(root.join("app.apk"), b"original bytes").unwrap();
        let step1_marker = root.join("step1.marker");
        let step2_marker = root.join("step2.marker");
        let task = crate::config::project::TaskConfig {
            hooks: vec![client_after_hook(vec![vec!["sh", "-c", &format!("touch {}", step1_marker.display())]], 30)],
            ..Default::default()
        };
        let project = project_with_task("sign", task);
        let pull_result = sample_pull_result_with_artifact("job_hook_append", &root.join("app.apk"));

        let append_json = format!(r#"{{"on":"client","phase":"after","script":[["sh","-c","touch {}"]]}}"#, step2_marker.display());
        let hooks = crate::cli::task::HookOverrideArgs { append_hook: vec![append_json], ..Default::default() };


        let (code, published_raw_artifacts) = run_client_after_hook(&root, &project, "sign", &pull_result, Emitter::human(), false, &hooks, None).await.unwrap();
        assert_eq!(code, ExitCode::Success);
        assert!(published_raw_artifacts.is_some(), "append_hook 追加之后正常执行——发布已经完成");
        assert!(step1_marker.exists(), "原有步骤仍应该执行");
        assert!(step2_marker.exists(), "--append-hook 追加的步骤也应该真正被执行，不只是出现在预览里");

        let journal = crate::hooks::journal::Journal::load(&root, "job_hook_append").unwrap();
        assert_eq!(journal.entries[0].steps.len(), 2, "journal 应该记录两步：原有的 + 追加的");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn run_client_after_hook_no_hook清空client_after槽后按普通拉取收尾_不执行脚本() {
        let root = temp_dir("hook-override-no-hook");
        std::fs::write(root.join("app.apk"), b"original bytes").unwrap();
        let marker = root.join("should-not-run.marker");
        let task = crate::config::project::TaskConfig {
            hooks: vec![client_after_hook(vec![vec!["sh", "-c", &format!("touch {}", marker.display())]], 30)],
            ..Default::default()
        };
        let project = project_with_task("sign", task);
        let pull_result = sample_pull_result_with_artifact("job_hook_nohook", &root.join("app.apk"));

        let hooks = crate::cli::task::HookOverrideArgs { no_hook: vec!["client.after".into()], ..Default::default() };
        let (code, published_raw_artifacts) = run_client_after_hook(&root, &project, "sign", &pull_result, Emitter::human(), false, &hooks, None).await.unwrap();
        assert_eq!(code, ExitCode::Success, "槽被清空之后按'没有配置 client.after'处理，是正常成功，不是错误");
        assert!(published_raw_artifacts.is_none(), "槽被清空——没走到发布那一步（走的是'没有配置 client.after'的早退分支）");
        assert!(!marker.exists(), "--no-hook client.after 清空之后不该执行任何脚本");

        let journal = crate::hooks::journal::Journal::load(&root, "job_hook_nohook").unwrap();
        assert!(journal.entries.is_empty(), "没有钩子执行时不该留下任何 journal 记录");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn run_client_after_hook_hook覆盖解析失败时返回usage_不执行原有脚本() {
        let root = temp_dir("hook-override-bad-json");
        std::fs::write(root.join("app.apk"), b"original bytes").unwrap();
        let marker = root.join("should-not-run.marker");
        let task = crate::config::project::TaskConfig {
            hooks: vec![client_after_hook(vec![vec!["sh", "-c", &format!("touch {}", marker.display())]], 30)],
            ..Default::default()
        };
        let project = project_with_task("sign", task);
        let pull_result = sample_pull_result_with_artifact("job_hook_badjson", &root.join("app.apk"));

        let hooks = crate::cli::task::HookOverrideArgs { hook: vec!["not json".into()], ..Default::default() };
        let (code, published_raw_artifacts) = run_client_after_hook(&root, &project, "sign", &pull_result, Emitter::human(), false, &hooks, None).await.unwrap();
        assert_eq!(code, ExitCode::Usage, "覆盖本身解析失败是用户输入错误，Usage，不是 Infra");
        assert!(published_raw_artifacts.is_none(), "覆盖解析失败——没走到发布那一步");
        assert!(!marker.exists(), "覆盖解析失败时，原有配置里的脚本也不该被执行——不能'覆盖失败就退回原配置'");

        let journal = crate::hooks::journal::Journal::load(&root, "job_hook_badjson").unwrap();
        assert!(journal.entries.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn p1_3_resolve_pull_client_after_spec_handles_variants_and_frozen_plan() {
        let toml = r#"
name = "demo"

[tasks.same-after]
default_variants = ["linux", "macos"]
[tasks.same-after.variants.linux]
script = [["bash", "linux.sh"]]
[tasks.same-after.variants.macos]
script = [["bash", "macos.sh"]]
[[tasks.same-after.hooks]]
on = "client"
phase = "after"
script = [["bash", "common-after.sh"]]

[tasks.diff-after]
default_variants = ["linux", "macos"]
[tasks.diff-after.variants.linux]
script = [["bash", "linux.sh"]]
[[tasks.diff-after.variants.linux.hooks]]
on = "client"
phase = "after"
script = [["bash", "linux-after.sh"]]
[tasks.diff-after.variants.macos]
script = [["bash", "macos.sh"]]
[[tasks.diff-after.variants.macos.hooks]]
on = "client"
phase = "after"
script = [["bash", "macos-after.sh"]]
"#;
        let cfg: ProjectConfig = toml::from_str(toml).unwrap();
        let no_ov = crate::cli::task::HookOverrideArgs::default();

        // 所有变体共享同一 client.after 时省略 --variant 可直接解析
        let common = resolve_pull_client_after_spec(&cfg, Some("same-after"), None, &no_ov, &FrozenClientAfter::Unset)
            .unwrap()
            .expect("应解析出共享的 client.after");
        assert_eq!(common.script, vec![vec!["bash".to_string(), "common-after.sh".to_string()]]);

        // 不同变体有不同 client.after 时，省略 --variant 报错要求显式指定
        let err = resolve_pull_client_after_spec(&cfg, Some("diff-after"), None, &no_ov, &FrozenClientAfter::Unset)
            .unwrap_err();
        assert!(err.contains("--variant"), "{err}");

        // 显式传 --variant macos 精准命中 macos-after.sh
        let mac = resolve_pull_client_after_spec(&cfg, Some("diff-after"), Some("macos"), &no_ov, &FrozenClientAfter::Unset)
            .unwrap()
            .unwrap();
        assert_eq!(mac.script, vec![vec!["bash".to_string(), "macos-after.sh".to_string()]]);

        // 冻结计划 FrozenClientAfter::None 优先于 TOML 里的 client.after（例如 run --no-hook client.after 透传）
        let frozen_none = resolve_pull_client_after_spec(&cfg, Some("same-after"), None, &no_ov, &FrozenClientAfter::None)
            .unwrap();
        assert!(frozen_none.is_none());

        // 无 --task（task_name = None）但携带冻结 Spec（动态命令 + --hook client.after）必须被正常解析
        let frozen_dyn = resolve_pull_client_after_spec(
            &cfg,
            None,
            None,
            &no_ov,
            &FrozenClientAfter::Spec(common.clone()),
        )
        .unwrap()
        .expect("无 --task 的冻结 client.after 计划不得被丢弃");
        assert_eq!(frozen_dyn.script, common.script);
    }

    #[tokio::test]
    async fn p1_3_pull_run_inner_rejects_cli_hook_override_without_task() {
        let args = PullArgs {
            job_id: Some("job_dyn_pull".to_string()),
            dir: None,
            trigger: crate::pull::observation::PullTrigger::Manual,
            force_relay: false,
            task: None,
            variant: None,
            frozen_client_after: FrozenClientAfter::Unset,
            project_override: None,
            network_mode_override: None,
            frozen_variant_plugins: Default::default(),
            resume_hooks: false,
            rerun_hooks: false,
            hooks: crate::cli::task::HookOverrideArgs {
                hook: vec![r#"{"on":"client","phase":"after","script":[["true"]]}"#.to_string()],
                ..Default::default()
            },
        };
        let (code, res) = run_inner(&args, Emitter::human()).await.unwrap();
        assert_eq!(code, ExitCode::Usage, "独立 forge pull 传 --hook 但未传 --task 必须早期报 Usage(2)，绝不静默忽略");
        assert!(res.is_none());
    }

    /// 端到端 HTTP `pull` 测试：
    /// 1. `.tar` 命中 `delta_baseline_dir` 走 `zstd-patch`，落盘校验通过、镜像回 `delta_baseline_dir`，
    ///    且上报 `mode=delta`, `fallbackReason=null`；
    /// 2. 服务端返回损坏的 `zstd-patch` 帧 -> `.tmp` 丢弃、`dest` 原文件完好、自动退回 `zstd` 全量重拉成功，
    ///    且上报 `mode=fallback-full`, `fallbackReason=checksum_mismatch`（严格在 Manager 6 值内）、
    ///    `transferredBytes = corrupt_patch + full_zstd`；
    /// 3. 老 Runner 不回编码头（`identity`）与 0 字节空 `.tar` 均正常兼容。
    #[tokio::test]
    async fn pull_tar_zstd_patch_checksum_mismatch_fallback_legacy_and_baseline_mirror() {
        use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
        use axum::response::Response;
        use axum::routing::{get, post};
        use forge_proto::artifact_encoding::{
            HEADER_ACCEPT_ARTIFACT_ENCODING, HEADER_ARTIFACT_ENCODING, HEADER_BASE_SHA256,
            compute_patch_window_log, select_patch_compression_level, supports_zstd_patch,
        };
        use sha2::{Digest, Sha256};
        use std::io::Write as _;
        use std::sync::{Arc, Mutex};
        use zstd::zstd_safe::CParameter;

        let dir = std::env::temp_dir().join(format!(
            "forge-pull-zstd-e2e-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let hex = |data: &[u8]| -> String {
            Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
        };

        // 构造 2 MiB 伪随机基线 + 17 KiB 头部插入的新 .tar
        let mut base_bytes = vec![0u8; 2 * 1024 * 1024];
        let mut rng: u64 = 0x1357_9bdf_2468_ace0;
        for chunk in base_bytes.chunks_exact_mut(8) {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            chunk.copy_from_slice(&rng.to_le_bytes());
        }
        let mut new_bytes = Vec::with_capacity(base_bytes.len() + 17 * 1024);
        new_bytes.extend(std::iter::repeat_n(b'T', 17 * 1024));
        new_bytes.extend_from_slice(&base_bytes);

        let base_sha = hex(&base_bytes);
        let new_sha = hex(&new_bytes);
        let empty_sha = hex(&[]);

        let patch_wire = {
            let wlog = compute_patch_window_log(base_bytes.len() as u64, new_bytes.len() as u64);
            let level = select_patch_compression_level(base_bytes.len() as u64);
            let mut out = Vec::new();
            let mut enc = zstd::stream::write::Encoder::with_ref_prefix(&mut out, level, &base_bytes).unwrap();
            enc.set_parameter(CParameter::EnableLongDistanceMatching(true)).unwrap();
            enc.set_parameter(CParameter::WindowLog(wlog as u32)).unwrap();
            enc.set_parameter(CParameter::ChecksumFlag(true)).unwrap();
            enc.write_all(&new_bytes).unwrap();
            enc.finish().unwrap();
            out
        };
        let full_zstd_wire = zstd::stream::encode_all(&new_bytes[..], 3).unwrap();
        let corrupt_patch_wire = vec![0x28, 0xb5, 0x2f, 0xfd, 0x00, 0xba, 0xad, 0xf0, 0x0d];
        // 合法但不含帧内置 checksum 的 zstd-patch（基于原 base_bytes 编出），配合客户端被篡改 1 字节的本地基线：
        // zstd 解码器会无报错完整解完，最终由整文件 SHA-256 校验拦截触发 checksum_mismatch 回退。
        let no_checksum_patch_wire = {
            let wlog = compute_patch_window_log(base_bytes.len() as u64, new_bytes.len() as u64);
            let level = select_patch_compression_level(base_bytes.len() as u64);
            let mut out = Vec::new();
            let mut enc = zstd::stream::write::Encoder::with_ref_prefix(&mut out, level, &base_bytes).unwrap();
            enc.set_parameter(CParameter::EnableLongDistanceMatching(true)).unwrap();
            enc.set_parameter(CParameter::WindowLog(wlog as u32)).unwrap();
            enc.set_parameter(CParameter::ChecksumFlag(false)).unwrap();
            enc.write_all(&new_bytes).unwrap();
            enc.finish().unwrap();
            out
        };

        type RequestHeaderLog = Vec<(String, Option<String>, Option<String>)>;
        let observations: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let req_headers_log: Arc<Mutex<RequestHeaderLog>> = Arc::new(Mutex::new(Vec::new()));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        let obs_srv = Arc::clone(&observations);
        let req_log_srv = Arc::clone(&req_headers_log);
        let base_url_srv = base_url.clone();
        let new_sha_srv = new_sha.clone();
        let empty_sha_srv = empty_sha.clone();
        let new_len = new_bytes.len() as u64;
        let patch_srv = patch_wire.clone();
        let full_srv = full_zstd_wire.clone();
        let raw_srv = new_bytes.clone();
        let corrupt_srv = corrupt_patch_wire.clone();
        let no_cksum_patch_srv = no_checksum_patch_wire.clone();

        let app = axum::Router::new()
            .route(
                "/v1/builds/{job_id}",
                get({
                    move |axum::extract::Path(job_id): axum::extract::Path<String>| {
                        let base_url = base_url_srv.clone();
                        let new_sha = new_sha_srv.clone();
                        let empty_sha = empty_sha_srv.clone();
                        async move {
                            let (art_name, rel_path, size, sha) = if job_id == "job_empty_tar" {
                                ("empty.tar", "forge-output/empty.tar", 0u64, empty_sha)
                            } else {
                                (
                                    "sim.app.tar",
                                    "forge-output/sim.app.tar",
                                    new_len,
                                    new_sha,
                                )
                            };
                            axum::Json(serde_json::json!({
                                "jobId": job_id,
                                "project": "acme_iOS",
                                "command": ["bash", "build.sh"],
                                "status": "succeeded",
                                "jobSecret": "js_zstd_test",
                                "runner": { "id": "run_zstd_test", "name": "mock", "httpUrl": base_url },
                                "artifacts": [{
                                    "index": 0,
                                    "name": art_name,
                                    "relativePath": rel_path,
                                    "size": size,
                                    "sha256": sha,
                                    "downloadUrl": format!("/v1/jobs/{job_id}/artifacts/0"),
                                }],
                                "timeline": {
                                    "createdAt": 1, "promotedAt": 2, "readyAt": 3,
                                    "assignedAt": 4, "startedAt": 5, "finishedAt": 6
                                },
                                "workspaceQueuePosition": null,
                                "runnerQueuePosition": null,
                                "etaSeconds": null,
                                "uncertainSince": null,
                                "syncStats": null,
                                "allocationStats": null,
                                "executionStats": null,
                                "error": null,
                                "errorCode": null,
                                "jobSecretExpiresAt": null
                            }))
                        }
                    }
                }),
            )
            .route(
                "/v1/jobs/{job_id}/artifacts/{index}",
                get({
                    move |axum::extract::Path((job_id, _index)): axum::extract::Path<(String, usize)>,
                          headers: HeaderMap| {
                        let req_log = Arc::clone(&req_log_srv);
                        let patch_srv = patch_srv.clone();
                        let full_srv = full_srv.clone();
                        let raw_srv = raw_srv.clone();
                        let corrupt_srv = corrupt_srv.clone();
                        let no_cksum_patch_srv = no_cksum_patch_srv.clone();
                        async move {
                            let accept = headers
                                .get(HEADER_ACCEPT_ARTIFACT_ENCODING)
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_string);
                            let base_hdr = headers
                                .get(HEADER_BASE_SHA256)
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_string);
                            req_log.lock().unwrap().push((job_id.clone(), accept.clone(), base_hdr));

                            match job_id.as_str() {
                                "job_patch_ok" => {
                                    let mut resp = Response::new(axum::body::Body::from(patch_srv.clone()));
                                    *resp.status_mut() = StatusCode::OK;
                                    resp.headers_mut().insert(
                                        header::CONTENT_LENGTH,
                                        HeaderValue::from(patch_srv.len()),
                                    );
                                    resp.headers_mut().insert(
                                        HEADER_ARTIFACT_ENCODING,
                                        HeaderValue::from_static("zstd-patch"),
                                    );
                                    resp
                                }
                                "job_patch_corrupt" => {
                                    // 第一次带 zstd-patch 请求返回损坏帧；第二次仅带 zstd 返回正常全量 zstd
                                    if accept.as_deref().unwrap_or("").contains("zstd-patch") {
                                        let mut resp = Response::new(axum::body::Body::from(corrupt_srv.clone()));
                                        *resp.status_mut() = StatusCode::OK;
                                        resp.headers_mut().insert(
                                            header::CONTENT_LENGTH,
                                            HeaderValue::from(corrupt_srv.len()),
                                        );
                                        resp.headers_mut().insert(
                                            HEADER_ARTIFACT_ENCODING,
                                            HeaderValue::from_static("zstd-patch"),
                                        );
                                        resp
                                    } else {
                                        let mut resp = Response::new(axum::body::Body::from(full_srv.clone()));
                                        *resp.status_mut() = StatusCode::OK;
                                        resp.headers_mut().insert(
                                            header::CONTENT_LENGTH,
                                            HeaderValue::from(full_srv.len()),
                                        );
                                        resp.headers_mut().insert(
                                            HEADER_ARTIFACT_ENCODING,
                                            HeaderValue::from_static("zstd"),
                                        );
                                        resp
                                    }
                                }
                                "job_patch_sha_mismatch" => {
                                    // 第一次返回基于未篡改基线编出的合法 zstd-patch（本地篡改基线解完后触发整文件 SHA-256 失配）；
                                    // 第二次自动退回 zstd 全量返回正确完整包。
                                    if accept.as_deref().unwrap_or("").contains("zstd-patch") {
                                        let mut resp = Response::new(axum::body::Body::from(no_cksum_patch_srv.clone()));
                                        *resp.status_mut() = StatusCode::OK;
                                        resp.headers_mut().insert(
                                            header::CONTENT_LENGTH,
                                            HeaderValue::from(no_cksum_patch_srv.len()),
                                        );
                                        resp.headers_mut().insert(
                                            HEADER_ARTIFACT_ENCODING,
                                            HeaderValue::from_static("zstd-patch"),
                                        );
                                        resp
                                    } else {
                                        let mut resp = Response::new(axum::body::Body::from(full_srv.clone()));
                                        *resp.status_mut() = StatusCode::OK;
                                        resp.headers_mut().insert(
                                            header::CONTENT_LENGTH,
                                            HeaderValue::from(full_srv.len()),
                                        );
                                        resp.headers_mut().insert(
                                            HEADER_ARTIFACT_ENCODING,
                                            HeaderValue::from_static("zstd"),
                                        );
                                        resp
                                    }
                                }
                                "job_patch_sha_mismatch_retry_500" => {
                                    // 第一次合法 zstd-patch 解完触发 SHA-256 失配，第二次全量重拉故意返回 500：
                                    // 验证原 dest 文件纹丝不动且无 .tmp 残留。
                                    if accept.as_deref().unwrap_or("").contains("zstd-patch") {
                                        let mut resp = Response::new(axum::body::Body::from(no_cksum_patch_srv.clone()));
                                        *resp.status_mut() = StatusCode::OK;
                                        resp.headers_mut().insert(
                                            header::CONTENT_LENGTH,
                                            HeaderValue::from(no_cksum_patch_srv.len()),
                                        );
                                        resp.headers_mut().insert(
                                            HEADER_ARTIFACT_ENCODING,
                                            HeaderValue::from_static("zstd-patch"),
                                        );
                                        resp
                                    } else {
                                        Response::builder()
                                            .status(StatusCode::INTERNAL_SERVER_ERROR)
                                            .body(axum::body::Body::from("simulated full retry failure"))
                                            .unwrap()
                                    }
                                }
                                "job_legacy_runner" => {
                                    // 老 Runner：不认识协商头，原样返回且不带 X-Forge-Artifact-Encoding
                                    let mut resp = Response::new(axum::body::Body::from(raw_srv.clone()));
                                    *resp.status_mut() = StatusCode::OK;
                                    resp.headers_mut().insert(
                                        header::CONTENT_LENGTH,
                                        HeaderValue::from(raw_srv.len()),
                                    );
                                    resp
                                }
                                "job_empty_tar" => {
                                    let mut resp = Response::new(axum::body::Body::empty());
                                    *resp.status_mut() = StatusCode::OK;
                                    resp.headers_mut().insert(header::CONTENT_LENGTH, HeaderValue::from(0));
                                    resp.headers_mut().insert(
                                        HEADER_ARTIFACT_ENCODING,
                                        HeaderValue::from_static("identity"),
                                    );
                                    resp
                                }
                                _ => Response::builder().status(StatusCode::NOT_FOUND).body(axum::body::Body::empty()).unwrap(),
                            }
                        }
                    }
                }),
            )
            .route(
                "/v1/builds/{job_id}/artifact-pull-observations",
                post({
                    move |axum::Json(payload): axum::Json<serde_json::Value>| {
                        let obs = Arc::clone(&obs_srv);
                        async move {
                            obs.lock().unwrap().push(payload);
                            axum::Json(serde_json::json!({"ok": true}))
                        }
                    }
                }),
            );

        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let mgr = ManagerClient::new(&base_url);
        let state_dir = dir.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let make_args = |job_id: &str| PullArgs {
            job_id: Some(job_id.to_string()),
            dir: None,
            trigger: crate::pull::observation::PullTrigger::Manual,
            force_relay: false,
            task: None,
            variant: None,
            frozen_client_after: FrozenClientAfter::Unset,
            project_override: None,
            network_mode_override: None,
            frozen_variant_plugins: Default::default(),
            resume_hooks: false,
            rerun_hooks: false,
            hooks: Default::default(),
        };

        // 1. zstd-patch 成功（基线来自 delta_baseline_dir，并镜像回写）
        if supports_zstd_patch() {
            let baseline_dir = dir.join("baseline");
            let raw_dir = dir.join("raw_ok");
            std::fs::create_dir_all(baseline_dir.join("forge-output")).unwrap();
            std::fs::create_dir_all(&raw_dir).unwrap();
            std::fs::write(baseline_dir.join("forge-output/sim.app.tar"), &base_bytes).unwrap();

            let (code, pull_res) = execute(
                &make_args("job_patch_ok"),
                "job_patch_ok",
                "tok",
                &mgr,
                &raw_dir,
                &state_dir,
                NetworkMode::HttpOnly,
                false,
                Emitter::human(),
                Some(&baseline_dir),
            )
            .await
            .unwrap();
            assert_eq!(code, ExitCode::Success);
            assert!(pull_res.is_some());
            assert_eq!(std::fs::read(raw_dir.join("forge-output/sim.app.tar")).unwrap(), new_bytes);
            assert_eq!(
                std::fs::read(baseline_dir.join("forge-output/sim.app.tar")).unwrap(),
                new_bytes,
                ".tar 成功后必须镜像回 delta_baseline_dir 供下次 --task 复用"
            );
            let logs = req_headers_log.lock().unwrap();
            assert_eq!(logs[0].1.as_deref(), Some("zstd-patch,zstd"));
            assert_eq!(logs[0].2.as_deref(), Some(base_sha.as_str()));
            drop(logs);

            let obs = observations.lock().unwrap();
            let item = &obs.last().unwrap()["items"][0];
            assert_eq!(item["mode"].as_str(), Some("delta"));
            assert!(item["fallbackReason"].is_null());
            assert_eq!(item["transferredBytes"].as_u64(), Some(patch_wire.len() as u64));
        }

        // 2. zstd-patch 损坏帧 -> 丢弃 .tmp、不损原 dest、自动回退 zstd 全量成功、报 FallbackFull + checksum_mismatch
        if supports_zstd_patch() {
            let out_dir = dir.join("corrupt_fallback");
            std::fs::create_dir_all(out_dir.join("forge-output")).unwrap();
            std::fs::write(out_dir.join("forge-output/sim.app.tar"), &base_bytes).unwrap();

            let (code, _) = execute(
                &make_args("job_patch_corrupt"),
                "job_patch_corrupt",
                "tok",
                &mgr,
                &out_dir,
                &state_dir,
                NetworkMode::HttpOnly,
                false,
                Emitter::human(),
                None,
            )
            .await
            .unwrap();
            assert_eq!(code, ExitCode::Success);
            assert_eq!(std::fs::read(out_dir.join("forge-output/sim.app.tar")).unwrap(), new_bytes);

            let obs = observations.lock().unwrap();
            let item = &obs.last().unwrap()["items"][0];
            assert_eq!(item["mode"].as_str(), Some("fallback-full"));
            assert_eq!(item["fallbackReason"].as_str(), Some("checksum_mismatch"));
            assert_eq!(
                item["transferredBytes"].as_u64(),
                Some((corrupt_patch_wire.len() + full_zstd_wire.len()) as u64)
            );
        }

        // 2b. 本地基线被篡改 + 合法 zstd-patch 帧 -> 完整解完后由整文件 SHA-256 校验检出失配 ->
        // 丢弃 .tmp、自动退回 zstd 全量成功，且二次重拉失败时原 dest 完好无残留 .tmp。
        if supports_zstd_patch() {
            let mut tampered_base = base_bytes.clone();
            tampered_base[base_bytes.len() / 2] ^= 0xff;

            // (a) 自动退回 zstd 全量成功
            let out_dir = dir.join("tampered_base_fallback_ok");
            std::fs::create_dir_all(out_dir.join("forge-output")).unwrap();
            let dest_path = out_dir.join("forge-output/sim.app.tar");
            std::fs::write(&dest_path, &tampered_base).unwrap();

            let (code, _) = execute(
                &make_args("job_patch_sha_mismatch"),
                "job_patch_sha_mismatch",
                "tok",
                &mgr,
                &out_dir,
                &state_dir,
                NetworkMode::HttpOnly,
                false,
                Emitter::human(),
                None,
            )
            .await
            .unwrap();
            assert_eq!(code, ExitCode::Success);
            assert_eq!(std::fs::read(&dest_path).unwrap(), new_bytes);
            let entries: Vec<String> = std::fs::read_dir(out_dir.join("forge-output"))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(entries, vec!["sim.app.tar".to_string()], "回退成功后目录中不得残留 .tmp 文件");

            {
                let obs = observations.lock().unwrap();
                let item = &obs.last().unwrap()["items"][0];
                assert_eq!(item["mode"].as_str(), Some("fallback-full"));
                assert_eq!(item["fallbackReason"].as_str(), Some("checksum_mismatch"));
                assert_eq!(
                    item["transferredBytes"].as_u64(),
                    Some((no_checksum_patch_wire.len() + full_zstd_wire.len()) as u64)
                );
            }

            // (b) 合法 zstd-patch 触发 SHA-256 失配后，若全量重拉也失败，原有 dest 必须原封不动且无 .tmp 残留
            let out_fail_dir = dir.join("tampered_base_retry_fail");
            std::fs::create_dir_all(out_fail_dir.join("forge-output")).unwrap();
            let dest_fail_path = out_fail_dir.join("forge-output/sim.app.tar");
            std::fs::write(&dest_fail_path, &tampered_base).unwrap();

            let retry_err = execute(
                &make_args("job_patch_sha_mismatch_retry_500"),
                "job_patch_sha_mismatch_retry_500",
                "tok",
                &mgr,
                &out_fail_dir,
                &state_dir,
                NetworkMode::HttpOnly,
                false,
                Emitter::human(),
                None,
            )
            .await;
            assert!(retry_err.is_err(), "二次全量重拉 500 应返回 Err");
            assert_eq!(
                std::fs::read(&dest_fail_path).unwrap(),
                tampered_base,
                "zstd-patch 校验失败且重拉失败时，绝不可破坏已有 dest 文件"
            );
            let fail_entries: Vec<String> = std::fs::read_dir(out_fail_dir.join("forge-output"))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(
                fail_entries,
                vec!["sim.app.tar".to_string()],
                "失败退出后目录中不得残留 .tmp 文件"
            );
        }

        // 3. 老 Runner（无编码头）兼容
        {
            let out_dir = dir.join("legacy_runner");
            std::fs::create_dir_all(&out_dir).unwrap();
            let (code, _) = execute(
                &make_args("job_legacy_runner"),
                "job_legacy_runner",
                "tok",
                &mgr,
                &out_dir,
                &state_dir,
                NetworkMode::HttpOnly,
                false,
                Emitter::human(),
                None,
            )
            .await
            .unwrap();
            assert_eq!(code, ExitCode::Success);
            assert_eq!(std::fs::read(out_dir.join("forge-output/sim.app.tar")).unwrap(), new_bytes);
            let obs = observations.lock().unwrap();
            let item = &obs.last().unwrap()["items"][0];
            assert_eq!(item["mode"].as_str(), Some("full"));
            assert!(item["fallbackReason"].is_null());
        }

        // 4. 空 .tar 产物兼容
        {
            let out_dir = dir.join("empty_tar");
            std::fs::create_dir_all(&out_dir).unwrap();
            let (code, _) = execute(
                &make_args("job_empty_tar"),
                "job_empty_tar",
                "tok",
                &mgr,
                &out_dir,
                &state_dir,
                NetworkMode::HttpOnly,
                false,
                Emitter::human(),
                None,
            )
            .await
            .unwrap();
            assert_eq!(code, ExitCode::Success);
            assert_eq!(std::fs::read(out_dir.join("forge-output/empty.tar")).unwrap(), b"");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
