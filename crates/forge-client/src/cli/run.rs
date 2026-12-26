//! `forge <command...>` 的阶段 1 主路径：不依赖 daemon，直接完成一次可用的
//! `提交 → 内联同步 → reserve → ready → runner 日志 → 产物拉取`。
//!
//! 这条路径刻意不复用 daemon IPC：daemon 的职责是后台监听与预同步；一次构建只需要在
//! 拿到 runner 后把当前磁盘快照收敛到该 runner。这样首次使用不需要先起守护进程。

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use clap::Args;
use forge_proto::generated::build_snapshot::{BuildSnapshot, BuildSnapshotStatus};
use forge_proto::generated::create_build_response::CreateBuildResponseStatus;
use forge_proto::generated::post_ready_request::{PostReadyRequest, PostReadyRequestSyncStatsMode};
use forge_proto::generated::reserve_request::ReserveRequest;
use forge_proto::data_plane::DataOperation;
use futures_util::StreamExt;

use crate::api::{ManagerClient, Rejected};
use crate::clientlog;
use crate::config::{GlobalConfig, ImageSource, NetworkMode, ProjectConfig, append_mandatory_sync_excludes};
use crate::config::project::{HookOn, HookPhase};
use crate::format::{format_bytes, format_duration, format_throughput};
use crate::gitlocal::GitStatus;
use crate::hooks::context::{ArtifactState, Context as HookContext, plan_digest_for};
use crate::hostinfo::hostname;
use crate::network::select::{SelectedTransport, select_transport, select_workspace_transport, with_selected_transport};
use crate::network::session::is_capability_expired;
use crate::network::transport::{RunnerTransport, TransportKind};
use crate::report;
use crate::report::meta::SyncStageMeta;
use crate::state::{self, WorkspaceState};
use crate::sync::orchestrate::{
    SyncFailure, SyncFailureWithReport, SyncPluginContext, sync_to_runner_with_context,
};
use crate::sync::progress::ByteMeter;
use crate::sync::reserve_with_backoff;

use super::output::{Emitter, OutputFormat};
use super::{ExitCode, pull::PullArgs};
use crate::ide::events::{
    CompletedEvent, ContextEvent, ErrorEvent, ExecutionStatsEvent, IdeEvent, JobStatus,
    JobSubmittedEvent, LogEvent, LogStream, LogTransport, QueueEvent, RunnerAllocatedEvent,
    SessionStartedEvent, StatusEvent, SyncCompletedEvent, SyncMode, TerminalJobStatus,
    WarningEvent,
};

#[derive(Args, Debug, Clone)]
pub struct RunArgs {
    /// 覆盖工程 [run].artifacts；可重复指定。
    #[arg(long = "artifact", global = true)]
    pub artifacts: Vec<String>,
    /// 选择工程 [images.<name>]。
    #[arg(long, global = true)]
    pub image: Option<String>,
    /// 对同工程正在进行的构建使用替换策略。
    #[arg(long, global = true)]
    pub replace: bool,
    /// 构建成功后不自动下载产物。
    #[arg(long, global = true)]
    pub no_pull: bool,
    /// 提交成功（打印 jobId 与观察台链接）后立刻退出，不等待构建；
    /// 用 `forge attach <jobId>` 接管排队、同步与结果等待。⚠️ 与 `--output` 组合被拒。
    #[arg(long, global = true)]
    pub detach: bool,
    /// 提交后把观察台**打开**——语义按 `docs/client/14` 的 Q2 裁定（2026-09-13）：
    /// **本机有图形界面才真的弹浏览器**（PC 场景向后兼容），而**无论有没有图形界面都打印
    /// "手机上怎么打开它"**（`ssh -L` 隧道命令 + 链接 + ⚠️ 先建隧道再打开的顺序）。
    ///
    /// 🔴 **为什么"打开"的含义不只是弹浏览器**：主场景是**手机作为观察端**——用户在手机终端
    /// 里敲 `forge run … --open`，此时弹浏览器会弹在**被连的那台电脑**上，对拿手机的人没用。
    /// ⚠️ 链接本身**任何时候都打印**（`--open` 只是在它后面追加引导），所以不加这个 flag
    /// 也不会拿不到链接；它加的是"怎么让手机够得到"。
    #[arg(long, global = true)]
    pub open: bool,
    /// 构建流量中继（#36）——工程级配置默认关闭时，这次构建临时打开。跟 `--no-relay`
    /// 互斥；两者都不传就用 `.forge/config.toml` 里 `[relay] enabled` 的值（多数情况下
    /// 应该配到那边，不是每次都记得加这个 flag，见 `ProjectConfig::relay` 文档注释）。
    #[arg(long, global = true, conflicts_with = "no_relay")]
    pub relay: bool,
    /// 构建流量中继（#36）——工程级配置默认开启时，这次构建临时关闭。
    #[arg(long, global = true)]
    pub no_relay: bool,
    /// 强制 relay-only（禁用 direct 打洞，`[network] force_relay` 的单次覆盖）。CI 冒烟
    /// 依赖它：CI 容器与某台 runner 同宿主时 direct 会走 docker bridge 内网捷径，掩盖
    /// relay 链路的问题（docs/design/16 §9.0.1.d 的"假绿"）；嵌套 NAT 的生产机器也是纯
    /// relay 路径，强制后测试形态与生产一致。只有"强制开"这一个方向——关的方向由
    /// `~/.forge/config.toml` 的 `[network] force_relay`（默认 false）承担，不需要 flag。
    #[arg(long, global = true)]
    pub force_relay: bool,
    /// 等待同工程前序构建完成的最长秒数；超时则退出并提示用 `forge cancel` 取消。
    /// 不传或传 0 = 不设超时（一直等）。仅作用于「排队等 runner」阶段，不作用于构建本身。
    #[arg(long, global = true)]
    pub wait_timeout: Option<u64>,
    /// docs/design/26 阶段 1（①）：覆盖工程 `.forge/config.toml` 里的 `tags`；可重复指定
    /// （`--tag macos --tag acme-app-ios`）。**整体替换，不是追加**——跟 `--artifact` 对
    /// `run.artifacts` 同一覆盖语义（见 `resolve_tags`）。
    ///
    /// ⚠️ **这是临时覆盖，不是主要用法**：tags 表达的是"这个工程要在什么样的机器上跑"，
    /// 这件事跟着工程走、不随每次构建变化，正常应该写进 `.forge/config.toml` 提交
    /// （`ProjectConfig::tags` 文档注释），不是每次敲命令都手打一遍。
    ///
    /// ⚠️ **位置要在远端命令的第一个词之前**（写在 `run` 前后都可以，`--tag` 是
    /// `global = true` 的顶层 flag，clap 在解析到远端命令的第一个词之前都能正确识别它，
    /// 与 `--relay`/`--artifact` 等其它 global flag 完全一样，本文件的
    /// `tag_flag_before_or_after_run_both_reach_run_args_when_placed_before_the_remote_command`
    /// 钉住对 `--tag` 成立）——**真正的陷阱**是写在远端命令**中间/之后**
    /// （`forge run ./gradlew build --tag macos`），这时 `Run.command` 的
    /// `trailing_var_arg` 会把它连同值一起原样吞进远端命令，`forge` 自己完全看不到，
    /// 见本文件 `warn_flags_likely_meant_for_forge` 与 §㉘ 的既有说明（`--tag` 通过
    /// `forge_flag_names()` 的反射自动获得同一条"疑似写错位置"警告，不需要为它单独加代码）。
    #[arg(long = "tag", global = true)]
    pub tags: Vec<String>,
    /// 临时追加到工程 `.forge/config.toml` 的 `[sync].exclude`；可重复指定
    /// （`--exclude '**/Pods/**' --exclude 'DerivedData/**'`）。
    ///
    /// 🔴 **追加，不是替换**——跟 `--tag`/`--artifact` 对工程配置的"整体替换"语义刻意不同
    /// （见 `resolve_exclude` 文档注释里的理由：globset 匹配是单调收窄的，追加只会让同步
    /// 的文件集合变小或不变，不可能因为多传一条排除规则反而把配置里本来排除的东西同步
    /// 回来；而"临时不排除某个本来被排除的东西"是一个反方向、这次没人提出的需求，不为它
    /// 预先造一个 `--exclude-only` 之类的第二个 flag，真需要时再加，见准则7）。
    ///
    /// 用途：调试同步问题时做变量控制（比如怀疑 Pods 目录导致的问题，临时把它排除掉，
    /// 不用改工程的 `.forge/config.toml` 再改回来——那份配置往往是一个真实业务工程，
    /// 中断一次实验就会留下脏改动）。
    ///
    /// ⚠️ **位置跟 `--tag` 一样灵活**——`global = true`，写在 `run` 前后、只要在远端命令
    /// 的第一个词之前都能被正确解析（`main.rs` 的
    /// `exclude_flag_before_or_after_run_both_reach_run_args_when_placed_before_the_remote_command`
    /// 钉住这一点），写在远端命令中间/之后会被 `trailing_var_arg` 吞掉。
    #[arg(long = "exclude", global = true)]
    pub exclude: Vec<String>,
}

/// `/v1/builds` 提交时"声明"的 transport（docs/design/15 §三 决策 B：`'iroh'|'http'`，
/// 纯展示/排查字段，永不参与鉴权/调度/workspace 定位）。
///
/// 数据面真正走哪条路是 sync 阶段才选定的（`select_workspace_transport`，晚于本次提交），
/// 这里报的是"按配置期望走哪条路"：`HttpOnly` 声明 `http`，`IrohOnly`/`PreferIroh` 声明
/// `iroh`——`PreferIroh` 失败时会静默回落 HTTP，声明值可能与那次实际选定的不完全一致，
/// 这是自报字段的已知局限，与 `submittedByHostname` 同一个"仅供参考、不可当真"的定位。
fn declared_transport(mode: &NetworkMode) -> &'static str {
    match mode {
        NetworkMode::HttpOnly => "http",
        NetworkMode::IrohOnly | NetworkMode::PreferIroh => "iroh",
    }
}

/// `--relay`/`--no-relay`/工程配置三者的优先级：显式 flag（无论哪个）总是赢，两个都没传
/// 才落到 `.forge/config.toml`——这是"配置给默认值、flag 给临时覆盖"这个设计的唯一
/// 落地点，其余调用方不应该自己再判一次 `args.relay`/`args.no_relay`。
pub(super) fn resolve_relay_enabled(project: &ProjectConfig, args: &RunArgs) -> bool {
    if args.no_relay {
        false
    } else if args.relay {
        true
    } else {
        project.relay.enabled
    }
}

/// `--tag`/工程配置二者的优先级：**CLI 传了任意一个 `--tag`，整体替换工程配置的 tags**
/// （不是合并/追加）——跟 `resolve_run_image`/`artifacts` 覆盖既有 [run] 字段同一语义
/// （`execute()` 里 `if args.artifacts.is_empty() { project... } else { args... }` 那段是
/// 同一模式的既有先例，这里提成命名函数是为了跟 `resolve_relay_enabled` 一样可以单独
/// 单元测试，不需要每次都通过完整 `execute()` 才能验证覆盖优先级）。docs/design/26
/// 阶段 1 ①：tags 主要来源是 `.forge/config.toml`（`ProjectConfig::tags` 文档注释），
/// `--tag` 只是"这一次不想改配置文件"的临时出口。
pub(super) fn resolve_tags(project: &ProjectConfig, args: &RunArgs) -> Vec<String> {
    if args.tags.is_empty() { project.tags.clone() } else { args.tags.clone() }
}

/// `--exclude`/工程配置二者的优先级：**追加，不是替换**——跟上面 `resolve_tags`（tags 是
/// 整体替换）刻意不同的语义，用户 2026-09-07 点名要"临时排除"这个能力时，team-lead 和我
/// 都判断追加更对：globset 匹配是单调收窄的，多传一条 `--exclude` 规则只会让最终同步的
/// 文件集合变小或不变，不可能因为追加了一条规则反而把工程配置里本来就排除的东西
/// （`.git`、`xcuserdata` 这类）又同步回去；而"临时不排除某个本来被排除的东西"是一个
/// 完全相反方向的需求，调试场景里没人提出过，不为它预先造第二个 `--exclude-only` flag
/// （准则7：不为一个没有真实场景的需求预先造负担，真需要时再加）。
///
/// 🔴 **调用点只能有一处，而且必须在任何消费 `exclude` 的代码跑之前**——这不是风格偏好，
/// 是正确性要求（`ProjectConfig::sync::exclude` 同时是三处独立读取点的唯一真相源，
/// 三处必须读到完全相同的值，由统一有效配置解析器保证列出具体是哪三处）。内置规则的
/// 定义与说明收敛在 `config::MANDATORY_SYNC_EXCLUDES`，不能在 CLI 层复制另一份。
pub(super) fn resolve_exclude(project: &ProjectConfig, args: &RunArgs) -> Vec<String> {
    let mut merged = project.sync.exclude.clone();
    merged.extend(args.exclude.iter().cloned());
    // 不能只加 default_exclude：工程自己写 `[sync].exclude`（acme-app 形态）时默认列表会被
    // 整体替换。必须在 run_inner 唯一的有效规则写回点追加，才让 tar/local manifest/rules hash/
    // manager config/runner rules 五个既有消费者读到同一份列表。
    append_mandatory_sync_excludes(&mut merged);
    merged
}

/// 毫秒级 Unix 时间戳（`status` 事件的 `timestamp`、`context` 无关，纯诊断）。取不到时钟
/// 时退 0——协议只要求非负整数，0 是可接受的降级，不该为一个时间戳阻断构建。
pub(crate) fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 一次采集、两处消费的 git 工作区快照（2026-09-16，任务 4）。
///
/// 【为什么抽出来】`context` 事件（喂本地 IDE）与 `/v1/builds` 的
/// `clientGitCommit` / `clientGitDirty`（喂 manager 的 job 详情页）要的是**同一次**工作区
/// 状态。各自调一遍 `changed_paths_since_head` 不只是白跑两遍 `git status` + `git ls-files`
/// （两次子进程）：**两次读数还可能不一样**——用户在两次调用之间存了一次盘，IDE 面板与
/// manager 详情页就会对"本地是不是干净的"给出互相矛盾的说法，而两处各自看起来都很正常。
#[derive(Debug, Clone, Default)]
pub(crate) struct LocalGitSnapshot {
    /// `git rev-parse HEAD` 的**完整** sha（40 位十六进制）。非 git 工程 / git 层不可用 ⇒ None。
    pub head: Option<String>,
    /// 工作区相对 HEAD 有没有未提交改动。**`None` = 没测出来**（不是 git 工程、或 git 层
    /// 不可用）；`Some(false)` = 测过且干净。两者不是一回事，见 `context_event` 里那段。
    pub dirty: Option<bool>,
}

/// 采集一次工作区 git 状态。**best-effort**：不是 git 工程、没有 git 二进制、命令超时——
/// 全部归成 `Default`（两个 None），不报错、不阻断（跟 `hostname()` 同一个哲学）。
///
/// 🔴 **判脏用 `has_uncommitted_changes()`，不是 `is_empty()`**（2026-09-16 qa 真机实测的
/// 缺陷修复）：后者把"被 `.gitignore` 挡住的未跟踪文件"也算进来，而 forge 自己每次运行都会
/// 写 `.forge/logs/*.log` / `.forge/state/builds.json` 这类文件 ⇒ 判脏几乎恒为 true，
/// 这个字段就再也区分不出"干净"与"真有改动"。完整对照数据见
/// `GitChangedPaths::has_uncommitted_changes` 的文档注释。
///
/// ⚠️ 这个判据同时喂给 IDE 的 `context` 事件与提交请求的 `clientGitDirty`——**两处要的是
/// 同一个问题**（"本地相对 HEAD 干不干净"），所以共用同一个判据是对的，不需要拆。
/// 这里刻意不写成两个函数：拆开之后两边迟早会各长出一种口径，而"哪个才是用户看到的那个"
/// 将不再有答案。
pub(crate) async fn local_git_snapshot(root: &Path) -> LocalGitSnapshot {
    match crate::gitlocal::resolve(root).await {
        Ok(GitStatus::Available(_)) => {
            // head_commit 与 has_uncommitted_changes_since_head 并发执行，且跳过无用的 ls-files --ignored 全盘扫描。
            let (head_res, dirty_res) = tokio::join!(
                crate::gitlocal::bundle::head_commit(root),
                crate::gitlocal::status::has_uncommitted_changes_since_head(root),
            );
            LocalGitSnapshot { head: head_res.ok(), dirty: dirty_res.ok() }
        }
        _ => LocalGitSnapshot::default(),
    }
}

/// `context` 事件：project + workspaceTag + git 状态。git 信息 best-effort——拿不到就如实
/// None/false，这是展示性字段，不值得为它拖垮整次构建。
///
/// `git` 由调用方采集一次传进来（`local_git_snapshot`），不在这里再采一遍——理由见上面
/// `LocalGitSnapshot` 的注释。
pub(crate) fn context_event(project: &ProjectConfig, workspace_tag: &str, git: &LocalGitSnapshot) -> ContextEvent {
    ContextEvent {
        project: project.name.clone(),
        workspace_tag: Some(workspace_tag.to_string()),
        git_head: git.head.clone(),
        // ⚠️ `ContextEvent.dirty` 是**非空 bool**——IDE 协议那一列没有"未记录"这个取值空间，
        // 所以测不出来时只能退化成 false。**这个退化只发生在这一处**：同一个读数交给 manager 的
        // `clientGitDirty` 时传的是 None（协议那一列可空），因为在那一侧 false 会被读成
        // "这人的代码是干净的"，而事实是"没测出来"（§㉞：最危险的缺陷不是什么都不说，是说了
        // 但说错了）。两处消费的诚实度不同，是因为两边的类型允许的诚实度不同。
        dirty: git.dirty.unwrap_or(false),
    }
}

/// manager 的 `BuildSnapshotStatus`（11 值）→ IDE 协议 `JobStatus`（12 值）。`uncertain` 不在
/// manager 状态机里——runner 失联由独立的 `uncertain` 事件表达，状态事件里不会出现它。
pub(crate) fn job_status_of(status: &BuildSnapshotStatus) -> JobStatus {
    match status {
        BuildSnapshotStatus::Waiting => JobStatus::Waiting,
        BuildSnapshotStatus::Leased => JobStatus::Leased,
        BuildSnapshotStatus::Syncing => JobStatus::Syncing,
        BuildSnapshotStatus::Ready => JobStatus::Ready,
        BuildSnapshotStatus::Queued => JobStatus::Queued,
        BuildSnapshotStatus::Assigned => JobStatus::Assigned,
        BuildSnapshotStatus::Running => JobStatus::Running,
        BuildSnapshotStatus::Succeeded => JobStatus::Succeeded,
        BuildSnapshotStatus::Failed => JobStatus::Failed,
        BuildSnapshotStatus::Expired => JobStatus::Expired,
        BuildSnapshotStatus::Canceled => JobStatus::Canceled,
    }
}

/// `CreateBuildResponse.status`（leased/waiting）→ IDE `JobStatus`。
fn job_status_of_create(status: &CreateBuildResponseStatus) -> JobStatus {
    match status {
        CreateBuildResponseStatus::Leased => JobStatus::Leased,
        CreateBuildResponseStatus::Waiting => JobStatus::Waiting,
    }
}

/// `PostReadyRequestSyncStatsMode` → IDE `SyncMode`。两个枚举逐值同形，这里显式映射
/// （不派生 `Copy` 复用或写 `From`——它们是两端各自生成的类型，保持映射显式可 grep）。
fn sync_mode_of(mode: &PostReadyRequestSyncStatsMode) -> SyncMode {
    match mode {
        PostReadyRequestSyncStatsMode::None => SyncMode::None,
        PostReadyRequestSyncStatsMode::Full => SyncMode::Full,
        PostReadyRequestSyncStatsMode::Incremental => SyncMode::Incremental,
        PostReadyRequestSyncStatsMode::GitBase => SyncMode::GitBase,
    }
}

/// 把一次有效源码计划的外部物化结果压成单条摘要。详细的逻辑链接、原 target、解析源和
/// 失败原因仍保留在错误链/日志里；这里的摘要负责让 human 与 machine 都马上知道同步
/// 实际扩大了多少输入，并明确 logical/unique 两种不同口径和倍率。
fn materialization_summary(report: &crate::sync::MaterializationReport) -> Option<String> {
    if report.external_links.is_empty() {
        return None;
    }
    let output_files: u64 = report.external_links.iter().map(|link| link.output_files).sum();
    let ratio = if report.unique_source_bytes == 0 {
        "N/A".to_string()
    } else {
        format!("{:.2}x", report.logical_expanded_bytes as f64 / report.unique_source_bytes as f64)
    };
    Some(format!(
        "外部符号链接物化：{} 条链接，{} 个文件，逻辑展开 {}，唯一源 {}，倍率 {}（不代表 wire 层跨路径去重）",
        report.external_links.len(),
        output_files,
        format_bytes(report.logical_expanded_bytes),
        format_bytes(report.unique_source_bytes),
        ratio,
    ))
}

/// 成功计划与部分失败计划共用的输出出口。human 走既有 stdout 路由；machine 只通过现有
/// `WarningEvent` 进入 stdout，绝不直接写一行 JSON 或裸文本，避免破坏 NDJSON 事件流。
pub(crate) fn emit_materialization_report(
    emitter: Emitter,
    job_id: Option<&str>,
    report: &crate::sync::MaterializationReport,
    failed: bool,
) {
    let Some(summary) = materialization_summary(report) else {
        return;
    };
    emitter.human_stdout(format!("  ↳ {summary}"));
    emitter.event(&IdeEvent::Warning(WarningEvent {
        job_id: job_id.map(str::to_string),
        code: if failed {
            "EXTERNAL_SYMLINK_MATERIALIZATION_FAILED".to_string()
        } else {
            "EXTERNAL_SYMLINKS_MATERIALIZED".to_string()
        },
        message: summary,
        retryable: failed,
        action_hint: Some("检查外部符号链接目标与本地文件稳定性后重试".to_string()),
    }));
}

/// 从 anyhow 错误链中取出规划失败已经测到的部分报告。不能依赖顶层错误字符串解析：
/// 上层添加 context 后文案会变，具体类型才是失败报告的稳定边界。
fn materialization_report_from_error(err: &anyhow::Error) -> Option<crate::sync::MaterializationReport> {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<crate::sync::EffectiveSourcePlanError>())
        .map(|failure| failure.report.clone())
}

/// 失败同步也要在本地诊断上下文留一行；这里不伪造 `SyncCompleted`，只记录失败阶段和耗时。
fn record_sync_failure(elapsed: Duration, code: &str) {
    report::meta::update(|m| {
        m.sync = Some(SyncStageMeta {
            mode: Some(format!("failed:{code}")),
            files: None,
            bytes: None,
            elapsed_ms: Some(elapsed.as_millis() as u64),
        });
        m.stage_timings.sync_ms = Some(elapsed.as_millis() as u64);
    });
    report::meta::flush();
}

/// reserve/ready 之后的网络错误需要穿过 `with_capability_reopen`，所以不能在 attempt 内
/// 直接打印物化摘要。这个错误类型把失败原因与该 attempt 的报告一起带出；重开循环只
/// 重试 underlying error，最终收敛后由 run/attach 外层单发摘要。
#[derive(Debug)]
pub(crate) struct SyncReserveReadyError {
    pub(crate) source: anyhow::Error,
    pub(crate) materialization: Option<crate::sync::MaterializationReport>,
}

impl std::fmt::Display for SyncReserveReadyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "同步后续阶段失败: {:#}", self.source)
    }
}

impl std::error::Error for SyncReserveReadyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

fn sync_reserve_ready_error(
    source: anyhow::Error,
    materialization: Option<crate::sync::MaterializationReport>,
) -> anyhow::Error {
    SyncReserveReadyError { source, materialization }.into()
}

pub(crate) fn materialization_report_from_sync_error(
    err: &anyhow::Error,
) -> Option<crate::sync::MaterializationReport> {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<SyncReserveReadyError>())
        .and_then(|failure| failure.materialization.clone())
}

/// 业务拒绝 → `error` 事件。`retryable` 取协议给的显式值（Iroh 数据面会带），没有时按
/// 退出码推断：NotReady(4) 就是"稍后重试会成功"，其余确定性拒绝不重试。
pub(crate) fn rejected_error_event(
    job_id: Option<&str>,
    stage: &str,
    rejected: &Rejected,
    code: ExitCode,
) -> ErrorEvent {
    ErrorEvent {
        job_id: job_id.map(str::to_string),
        stage: stage.to_string(),
        code: rejected.code.clone().unwrap_or_else(|| "REJECTED".to_string()),
        message: rejected.message.clone(),
        retryable: rejected.retryable.unwrap_or(code == ExitCode::NotReady),
        exit_code: code.as_i32() as i64,
    }
}

/// 本地判定（**没有**协议给的 `Rejected` 可依据）产生的失败 → `error` 事件。
///
/// 与 [`rejected_error_event`] 共用同一条 retryable 判据（`NotReady(4) ⇔ 稍后重发会成功`），
/// 所以这里不重新解释一遍退出码——两处各写一份公式，迟早会对同一个退出码给出不同答案，
/// 而"人看的文案说这是用法错误、机器事件说 retryable:true"正是 §㉞ 要防的那类不一致。
/// 不直接复用 `rejected_error_event` 是因为它还要处理"协议显式给了 retryable 时以协议为准"
/// 这一半，本地判定没有那一半，硬套会让两条路径的语义混起来。
pub(crate) fn local_error_event(
    job_id: Option<&str>,
    stage: &str,
    code: &str,
    message: &str,
    exit: ExitCode,
) -> ErrorEvent {
    ErrorEvent {
        job_id: job_id.map(str::to_string),
        stage: stage.to_string(),
        code: code.to_string(),
        message: message.to_string(),
        retryable: exit == ExitCode::NotReady,
        exit_code: exit.as_i32() as i64,
    }
}

/// 由 `main.rs` 的 external subcommand 传入；其中第一个元素就是远端命令本身。
/// forge **自己**认得的长选项名（用来判断"用户是不是把 forge 的 flag 写在了远端命令里"）。
///
/// 名单从 clap 声明反射出来，不手抄：手抄的那份会在有人加新 flag 时静默失效，
/// 而"静默失效的守卫"比没有守卫更糟（它看起来在工作）。`--output` 是例外——它声明在
/// `Cli` 上（bin 里的私有类型），run.rs 反射不到，只能显式列，并由
/// `forge_flag_names_cover_the_documented_set` 钉住，加 flag 忘了同步会红。
pub(crate) fn forge_flag_names() -> Vec<String> {
    use clap::Args;
    let mut names: Vec<String> = RunArgs::augment_args(clap::Command::new("run"))
        .get_arguments()
        .filter_map(|a| a.get_long().map(|l| format!("--{l}")))
        .collect();
    names.push("--output".to_string()); // 声明在 Cli 上，见上面注释
    names.sort();
    names
}

/// 🔴 已知缺陷（§㉘，本次不修行为只加提示）：`trailing_var_arg` 会把**第一个位置参数之后**
/// 的一切原样收进远端 argv，包括 `--replace` 这种 forge 自己的 flag。于是
/// `forge run ./gradlew :app:x --replace` 里的 `--replace` 不会生效于 forge，
/// 而是被当成 gradle 的参数发到远端去——现象是"我加了 --replace 但它没换掉前一次构建"。
///
/// 只警告不阻断：`gradle --continue`、`-x test` 这类同名参数确实存在合法用法，
/// 拦下来会把正常构建变成不可用的。判据是"逐字相等"，不做前缀/子串匹配（那会误报一片）。
#[cfg(test)]
mod flag_name_tests {
    use super::*;

    /// 🔴 `forge_flag_names` 是从 clap 声明**反射**出来的，只有 `--output` 是手写的
    /// （它声明在 bin 里的 `Cli` 上，run.rs 反射不到）。这条钉住那个唯一的例外：
    /// 哪天有人把 `--output` 改名或再往 `Cli` 上加一个全局开关，这里会提醒他
    /// "警告文案的覆盖面变了"——而不是让那个开关静默地不在检查集合里。
    #[test]
    fn forge_flag_names_cover_the_documented_set() {
        let names = forge_flag_names();
        for expected in [
            "--output", "--artifact", "--image", "--replace", "--no-pull", "--detach", "--open",
            "--relay", "--no-relay", "--force-relay", "--wait-timeout",
        ] {
            assert!(
                names.iter().any(|n| n == expected),
                "`{expected}` 不在反射出来的 forge 开关名单里——那条「flag 被远端吞掉」的警告会漏报它。实际: {names:?}"
            );
        }
        assert!(names.iter().any(|n| n.starts_with("--")), "拿到的是一堆非长选项: {names:?}");
    }
}

fn warn_flags_likely_meant_for_forge(command: &[String]) {
    let flags = forge_flag_names();
    let hits: Vec<&str> = command
        .iter()
        .map(String::as_str)
        .filter(|w| flags.iter().any(|f| f == w))
        .collect();
    if hits.is_empty() {
        return;
    }
    eprintln!(
        "⚠ 远端命令里出现了 forge 自己的开关：{}。`forge run` 之后的一切都原样透传给远端，\n  \
         所以这些开关**不会作用于 forge**（要作用于 forge 请写在 `run` 之前：`forge --replace run …`）。\n  \
         若这正是你要传给构建工具的参数，忽略本行即可。",
        hits.join(" ")
    );
    tracing::warn!(flags = %hits.join(" "), "远端 argv 中含 forge 自身开关（trailing_var_arg 吞掉），已提示用户");
}

pub async fn run(
    args: RunArgs,
    command: Vec<String>,
    output: Option<OutputFormat>,
    // 48 号 Phase 1：`forge run --task` 走真实链路时，由 `cli::task::task_entry` 解析好的**同一份**
    // 任务计划（含单目标或 `auto` 多变体候选列表），run 侧不许再解析一次。
    task_plan: Option<Box<super::task::TaskPlan>>,
) -> ExitCode {
    // Q4（docs/client/11）：--detach 与 --output 组合直接拒绝——ndjson 流的既有契约以
    // completed|error 终止，detach 在 job_submitted 后断流会被消费方当异常中断；与其
    // 发明「detach 终止语义」并动 capability 握手，v1 明确不支持（AS 插件不需要 detach）。
    if args.detach && output.is_some() {
        eprintln!("✕ --detach 暂不支持 --output json|ndjson（IDE 协议的 detach 语义未定义）");
        return ExitCode::Usage;
    }

    // 🔴 macOS 本地网络权限（LNP）自检 + 回退重拉。**必须在这里，不能更晚**：
    // 本函数后面 `run_inner` 一进去就开始往 manager 发请求、提交 job，而被 LNP 拦的是
    // 再往后连 runner 那一段 ⇒ 等到那时候再重拉，等于同一条命令提交两次构建。
    // 放在这里 ⇒ 提交只发生在"自检通过的那个进程"里。非 macOS 平台是空函数。
    // 这一下可能【不返回】（父进程等子进程跑完后直接 exit，用子进程的退出码）。
    crate::platform::ensure_local_network_access_or_respawn();
    let emitter = match output {
        Some(format) => Emitter::machine(format),
        None => Emitter::human(),
    };
    // 必须在 run_inner 之前：那之后就已经在往 manager 发请求了，警告要趁还没提交时说。
    if !command.is_empty() {
        warn_flags_likely_meant_for_forge(&command);
    }
    let code = match run_inner(emitter, &args, &command, task_plan.as_deref()).await {
        Ok(code) => code,
        Err(err) => {
            // machine 模式下基础设施失败也必须有一个结构化 error 事件（stdout 只剩协议 JSON，
            // 不能让插件只看到进程退出码却不知道失败阶段）。stage 取 "infra"——真正的 stage
            // 信息在 `report_infra_failure` 的 tracing 记录和 stderr 文本里，事件里保持诚实。
            emitter.event(&IdeEvent::Error(ErrorEvent {
                job_id: None,
                stage: "infra".to_string(),
                code: "INFRA".to_string(),
                message: format!("{err:#}"),
                retryable: true,
                exit_code: ExitCode::Infra.as_i32() as i64,
            }));
            super::report_infra_failure(&err);
            ExitCode::Infra
        }
    };
    crate::ide::file_sink::finish_observation();
    code
}

async fn run_inner(
    emitter: Emitter,
    args: &RunArgs,
    command: &[String],
    task_plan: Option<&super::task::TaskPlan>,
) -> Result<ExitCode> {
    let task_command: Vec<String> = match task_plan {
        Some(plan) => plan.primary().wire_command().to_vec(),
        None => Vec::new(),
    };
    let command: &[String] = if task_plan.is_some() { &task_command } else { command };
    if command.is_empty() {
        eprintln!("✕ 缺少远端命令。提交构建请显式写 run，例如：forge run ./gradlew :main:assembleDebug");
        emitter.event(&IdeEvent::Error(ErrorEvent {
            job_id: None,
            stage: "usage".to_string(),
            code: "NO_COMMAND".to_string(),
            message: "缺少远端命令".to_string(),
            retryable: false,
            exit_code: ExitCode::Usage.as_i32() as i64,
        }));
        return Ok(ExitCode::Usage);
    }
    // 本机历史落盘（SPEC S5）：jobId 出现前先落 pending/<runId>/，job_submitted 后
    // promote_to_job 原地改名。初始化失败不阻断构建——落盘是可观测性设施，只警告
    // （与 clientlog::init 的调用方约定一致）。
    let run_id = crate::ide::file_sink::current_run_id();
    // 两个非事件来源字段（docs/client/13 §四 阶段 0.1）：把**这次调用 forge 的完整参数**
    // 与预分配进来的 runId 记进 meta。记录的是 `std::env::args()` 而不是 `RunArgs`/`command`
    // 反推出来的东西——重跑要重放的是"当初那条命令行"，任何反推都会丢掉 `run` 之外那些
    // 只有 argv 才有的东西（`--task`/`--tag`/`--replace`…），而"丢掉了什么"在重跑时
    // 表现为一次**语义不同的构建**，不报错（§㉞ 那一族）。
    // `args_os` + lossy：非 UTF-8 的 argv（路径里带奇怪字节）不该让这次构建 panic——落盘的
    // 是给人看的记录，而命令行本身已经在进程里了。
    let forge_argv: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let invocation = crate::ide::file_sink::Invocation {
        forge_argv: &forge_argv,
        // 无条件记：`run_id` **就是**这次运行的 invocation id（= pending 目录名 = 信封里的
        // `invocationId`），无论它是外部预分配的还是本进程生成的。区分二者对读方没有价值
        // （能关联上就够了），而"只记预分配的"会让同一个字段在两种调用下含义不同。
        invocation_id: Some(run_id.as_str()),
    };
    if let Err(err) = crate::ide::file_sink::init_pending(&run_id, invocation) {
        eprintln!("⚠ 本机构建历史落盘初始化失败（不影响构建）: {err:#}");
    }
    // session_started：machine 模式下第一行协议输出，命令面与人类可读输出相同（远端命令列表）。
    emitter.event(&IdeEvent::SessionStarted(SessionStartedEvent {
        protocol_version: crate::ide::capability::IDE_PROTOCOL_VERSION,
        client_version: env!("FORGE_VERSION").to_string(),
        cwd: std::env::current_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        command: command.to_vec(),
    }));
    let global = GlobalConfig::load().context("读取全局配置失败")?;
    let cwd = std::env::current_dir().context("获取当前目录失败")?;
    let (root, project) = match ProjectConfig::discover(&cwd) {
        Ok(found) => found,
        Err(err) => {
            eprintln!("✕ 定位工程配置失败: {err:#}");
            emitter.event(&IdeEvent::Error(ErrorEvent {
                job_id: None,
                stage: "discover".to_string(),
                code: "PROJECT_NOT_FOUND".to_string(),
                message: format!("{err:#}"),
                retryable: false,
                exit_code: ExitCode::Usage.as_i32() as i64,
            }));
            return Ok(ExitCode::Usage);
        }
    };
    // 工程级 client.before 钩子（`.forge/config.toml` 顶层 `[[hooks]]`）在这里**不**执行
    // ——`run_inner` 分叉进 `execute`/`execute_resolved` 之前插一次看起来是"单点覆盖两条
    // 路径"，但实际上仓库里**只有一个真正的提交点**
    // （`execute_resolved` 内部的 `manager.submit_build`，`execute()` 本身也只是解析完
    // 直接转发进 `execute_resolved`），钩子应该紧跟着并发门禁（`evaluate_gate`）之后、
    // 提交之前执行——理由见 `execute_resolved` 里那处调用点的注释（避免在明知道会被
    // 门禁拒绝时还去跑一次可能有副作用、可能很慢的钩子脚本；以及要让同一个
    // `CtrlCWatch` 覆盖钩子阶段，见同一处注释）。
    // 覆盖集中在 execute → resolve_effective；此处原始配置仅用于身份读取。
    // project_for_execution 将同一份有效 sync 规则交给同步和提交，避免重复追加 exclude。
    // 决策 E（docs/design/16 §4.3）：manager 地址随工程走、项目侧唯一来源、直接必填
    // （全局字段已删，不回退）——缺失时 resolve_manager_url 的文案会精确指路。
    let manager = ManagerClient::new(crate::config::resolve_manager_url(&project)?);
    // 决策 X（docs/design/16 §4.3.1）：register 删除后，clientEndpointId 从 key 文件
    // **只读**派生（不存在则 None，绝不在此生成——key 的懒生成在首次走 Iroh 的
    // select.rs）。它只是自报的展示字段，取不到的正确行为是"这次不带"。
    let client_endpoint_id = crate::network::identity::local_endpoint_id();
    // `--force-relay` 是 `[network] force_relay` 的单次强制开（只有这一个方向，见字段注释）。
    let force_relay = super::effective_force_relay(args.force_relay, global.network.force_relay);
    if let Some(plan) = task_plan {
        // `--task` 的真实链路（含单变体与 auto 多后端选路）：直接消费 main 解析好的同一份计划。
        return execute_plan(
            emitter,
            args,
            client_endpoint_id.as_deref(),
            &root,
            &project,
            global.sync.full_sync_threshold,
            global.network.mode.clone(),
            force_relay,
            &manager,
            None,
            plan,
        )
        .await;
    }
    execute(
        emitter,
        args,
        command,
        client_endpoint_id.as_deref(),
        &root,
        &project,
        global.sync.full_sync_threshold,
        global.network.mode.clone(),
        force_relay,
        &manager,
        // 生产路径：没有绕过。HTTP 数据面的 workspace 同步已禁用（方案 A，见 select.rs）。
        None,
    )
    .await
}

/// 构造 `forge run` 成功后的自动 `pull` 参数，完整透传 `trigger = Auto`、`force_relay`、
/// `task`、`variant`、`HookOverrideArgs` 与冻结的 `client.after` 计划（48 号 §3.1）。
fn build_auto_pull_args(
    job_id: String,
    force_relay: bool,
    effective: Option<&super::task::EffectiveInvocation>,
    project_override: Option<(std::path::PathBuf, ProjectConfig)>,
    network_mode_override: Option<NetworkMode>,
) -> PullArgs {
    let (task, variant, hooks, frozen_client_after, frozen_variant_plugins) = match effective {
        Some(eff) => {
            let frozen = match eff.config.client_after_hook() {
                Some(spec) => super::pull::FrozenClientAfter::Spec(spec.clone()),
                None => super::pull::FrozenClientAfter::None,
            };
            (
                eff.task_name.clone(),
                eff.variant_name.clone(),
                eff.hook_overrides.clone(),
                frozen,
                eff.variant_plugins.clone(),
            )
        }
        None => (
            None,
            None,
            Default::default(),
            super::pull::FrozenClientAfter::Unset,
            Default::default(),
        ),
    };
    PullArgs {
        job_id: Some(job_id),
        dir: None,
        trigger: crate::pull::observation::PullTrigger::Auto,
        force_relay,
        task,
        variant,
        frozen_client_after,
        project_override,
        network_mode_override,
        frozen_variant_plugins,
        resume_hooks: false,
        rerun_hooks: false,
        hooks,
    }
}

/// 公共 `client.before` 执行器（工程级顶层 `[[hooks]]` 与任务级 `[[tasks.<t>.hooks]]` 共用）。
async fn run_client_before_hook(
    emitter: Emitter,
    project_root: &Path,
    spec: &crate::config::project::HookSpec,
    task_name: Option<&str>,
    run_id: &str,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Option<ExitCode>> {
    let (label, dir_bucket, code_prefix) = match task_name {
        Some(name) => (
            format!("任务级 client.before 钩子（task={name}）"),
            "_task-before",
            "TASK_BEFORE_HOOK",
        ),
        None => (
            "工程级 client.before 钩子".to_string(),
            "_project-before",
            "PROJECT_BEFORE_HOOK",
        ),
    };

    emitter.human_stdout(format!("▶ 执行{label}"));

    let plan_digest = plan_digest_for(spec);
    let context = HookContext {
        schema_version: crate::hooks::context::CONTEXT_SCHEMA_VERSION,
        on: HookOn::Client,
        phase: HookPhase::Before,
        task_name: task_name.map(str::to_string),
        invocation_id: run_id.to_string(),
        attempt_id: run_id.to_string(),
        job_id: None,
        execution_id: None,
        project_root: project_root.display().to_string(),
        preceding_result: None,
        artifacts: Vec::new(),
        artifact_state: ArtifactState::None,
        result_dir: None,
        plan_digest: plan_digest.clone(),
    };
    let context_dir = project_root
        .join(".forge")
        .join("local-actions")
        .join(dir_bucket)
        .join(run_id);
    let context_file = context
        .write_to_dir(&context_dir)
        .with_context(|| format!("写{label}的 context.json 失败"))?;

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
        },
        |result| {
            emitter.human_stdout(format!(
                "  ✓ 步骤 {} 完成（exit={:?} signal={:?} {}ms）",
                result.step_index, result.exit_code, result.signal, result.duration_ms
            ));
            Ok(())
        },
        cancel,
    )
    .await;

    let _ = std::fs::remove_dir_all(&context_dir);

    match run_result {
        Err(err) => {
            let message = format!("{label}本地启动失败: {err}");
            eprintln!("✕ {message}——本次没有提交构建");
            emitter.event(&IdeEvent::Error(local_error_event(
                None,
                "client.before",
                &format!("{code_prefix}_START_FAILED"),
                &message,
                ExitCode::LocalActionFailed,
            )));
            Ok(Some(ExitCode::LocalActionFailed))
        }
        Ok(outcome) if outcome.canceled => {
            let message = format!("{label}已取消");
            eprintln!("✕ {message}——本次没有提交构建");
            emitter.event(&IdeEvent::Error(local_error_event(
                None,
                "client.before",
                &format!("{code_prefix}_CANCELED"),
                &message,
                ExitCode::Canceled,
            )));
            Ok(Some(ExitCode::Canceled))
        }
        Ok(outcome) if outcome.succeeded() => {
            emitter.human_stdout(format!("✓ {label}通过"));
            Ok(None)
        }
        Ok(outcome) => {
            let idx = outcome
                .first_failure_index()
                .expect("succeeded()==false 时必有失败步骤下标");
            let step = &outcome.steps[idx];
            let (suffix, reason) = if step.timed_out {
                (
                    "STEP_TIMED_OUT",
                    format!(
                        "超时（exit_code={:?}, signal={:?}——进程收到终止信号后的最终状态，不代表这一步真的按预期跑完了）",
                        step.exit_code, step.signal
                    ),
                )
            } else {
                (
                    "STEP_FAILED",
                    format!("失败（exit_code={:?}, signal={:?}）", step.exit_code, step.signal),
                )
            };
            let message = format!("{label}第 {idx} 步{reason}");
            eprintln!("✕ {message}——本次没有提交构建");
            emitter.event(&IdeEvent::Error(local_error_event(
                None,
                "client.before",
                &format!("{code_prefix}_{suffix}"),
                &message,
                ExitCode::LocalActionFailed,
            )));
            Ok(Some(ExitCode::LocalActionFailed))
        }
    }
}

async fn run_project_before_hook(
    emitter: Emitter,
    project_root: &Path,
    project: &ProjectConfig,
    run_id: &str,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Option<ExitCode>> {
    let Some(spec) = project.client_before_hook() else {
        return Ok(None);
    };
    run_client_before_hook(emitter, project_root, spec, None, run_id, cancel).await
}

async fn run_task_before_hook(
    emitter: Emitter,
    project_root: &Path,
    spec: &crate::config::project::HookSpec,
    task_name: Option<&str>,
    run_id: &str,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Option<ExitCode>> {
    run_client_before_hook(emitter, project_root, spec, task_name, run_id, cancel).await
}

/// 48 号 §3.2.3 全池在线标签子集匹配：
/// 要求 `variant_tags` 非空，且全池中至少存在一台 `online && state == "active"` 且
/// `variant_tags ⊆ runner.tags` 的节点（忙碌不跳槽，不探测远端镜像）。
fn runner_pool_satisfies_variant(
    runners: &[crate::api::manager::ProjectRunnerSummary],
    variant_tags: &[String],
) -> bool {
    if variant_tags.is_empty() {
        return false;
    }
    runners.iter().any(|r| {
        r.online
            && r.state == "active"
            && super::runners::runner_matches_project_tags(variant_tags, &r.tags)
    })
}

/// 判断提交期被拒的结构化错误码是否允许触发 `auto` 模式的单次无损回退（48 号 §3.2.3）。
fn is_fallback_eligible_submit_code(code: Option<&str>) -> bool {
    matches!(code, Some("NO_RUNNER" | "RUNNER_TAG_UNSATISFIED"))
}

#[allow(clippy::too_many_arguments)]
/// 被动重开的循环骨架（2026-08-31，workspace capability 过期恢复）。
///
/// `make` 每次调用产出一个**全新**的 transport（= 重建一条 Iroh session）；`run` 用它执行一次
/// sync+reserve+ready。`run` 失败且根因是 capability 过期（`is_capability_expired`，走类型
/// downcast 不 grep 消息）时，**先 `make()` 重建、再重试**，有界。
///
/// 与两类更笨实现的区别（§㊸）：
/// - 「无条件重试 N 次」：重试前**不重建**，拿同一个已过期 session 反复撞 → 每次都失败。本函数
///   每次重试前必 `make()`，测试用计数断言 `make` 被多次调用、且最终成功，才证明是「重建」而非
///   「原地重试」。
/// - 「把 TTL 调大」：第一次就不过期 → 根本不进重试分支。本函数只在命中 CapabilityExpired 时
///   才重试，测试用「第一次过期、第二次成功」断言最终成功，证明重开真的发生过（调大 TTL 的实现
///   会在第一次就成功、`make` 只调一次）。
///
/// 🔴 **2026-09-08 生产漏传缺陷止血方案第③层第②步**：`run` 的签名从"拿走 `TTransport` 的
/// 所有权"改成"借用"——之前 `run(transport)` 把所有权交给调用方闭包，闭包用完在自己的作用域
/// 内部把它 drop 掉（`run.rs:918-933` 那个 `move |transport: SelectedTransport|`），
/// `with_capability_reopen` 自己**从来没有机会**去关闭任何一个它建出来的 transport——不是
/// "忘了关最后一个"，是**从第一次调用起就没有任何一次真正关过**。新增的 `close` 参数把
/// "关闭"的职责收回到这个循环自己手上：`run` 只借用（读 `kind()`/`as_transport()` 都只需要
/// `&self`，调用方闭包不需要改动逻辑，只改参数类型），`transport` 的所有权全程留在这个函数里，
/// 每一条退出路径——重开成功前换下去的旧 transport、重开耗尽后的最后一个、`run` 非过期失败/
/// 成功后的那个——都会经过 `close(...)`，不需要调用方（`run.rs:864` 那处、或将来任何新调用点）
/// 记得做任何事。
pub(crate) async fn with_capability_reopen<TTransport, T, Make, Run, Close, MakeFut, CloseFut>(
    mut make: Make,
    mut run: Run,
    mut close: Close,
    max_reopens: u32,
) -> anyhow::Result<T>
where
    Make: FnMut() -> MakeFut,
    MakeFut: Future<Output = anyhow::Result<TTransport>>,
    // `run` 现在只借用 `TTransport`，但它返回的 future 需要在 `.await` 期间继续持有这个借用
    // （`run.rs:918-933` 那个闭包体：`transport.kind()`/`transport.as_transport()` 都在
    // async 块内部用）——这正是稳定版 `AsyncFnMut` trait（edition 2024 / rustc 1.85+）要解决
    // 的那类"闭包借用参数、返回的 future 也借用同一个参数"问题，比手写 `Fn(&T) -> Fut` +
    // 显式泛型 `Fut` 更合适：后者没有 HRTB 就没法表达"`Fut` 的生命周期跟每次调用传入的那个
    // `&TTransport` 绑定"，会在这个具体用法上编译不过。
    Run: AsyncFnMut(&TTransport) -> anyhow::Result<T>,
    Close: FnMut(TTransport) -> CloseFut,
    CloseFut: Future<Output = ()>,
{
    let mut reopens = 0u32;
    // 首次建立不算「重开」——那是正常 sync 的一部分，不观测重建代价。只有「过期后重建」才需要
    // 计时并 warning（它是 design/20 `transportSetupMs` 那条监控判据的数据来源）。
    let mut transport = make().await?;
    loop {
        match run(&transport).await {
            Err(err) if is_capability_expired(&err) => {
                if reopens >= max_reopens {
                    // 上限用完：按原失败路径报错，但说清「已重开 N 次仍过期」，不退化成一句
                    // 普通的 Infra 失败——否则用户会以为只是这次网络抖了、再试一次就好，
                    // 而真相是 capability 连续过期、重开也救不回来，需要查 TTL/时钟/manager。
                    close(transport).await;
                    return Err(err.context(format!(
                        "workspace capability 连续过期：已重建 Iroh session 重开 {reopens} 次仍失败"
                    )));
                }
                reopens += 1;
                let rebuild_started = std::time::Instant::now();
                // `run` 可能已经完成本地计划并携带物化报告，却在 reserve/ready 阶段因 capability
                // 过期失败。若此处 make() 也失败，不能让重开错误把第一次 attempt 的报告遮掉。
                let materialization = materialization_report_from_sync_error(&err);
                let fresh = match make().await.context("重建 Iroh session 失败") {
                    Ok(fresh) => fresh,
                    Err(rebuild_err) => {
                        close(transport).await;
                        return Err(sync_reserve_ready_error(rebuild_err, materialization));
                    }
                };
                // 关掉被换下去的那个——不是只关最后一个。`mem::replace` 和紧跟着的 `close`
                // 刻意挨在一起，让"这里在关旧的、不是关新的"这件事在 diff 里一眼可辨。
                let old = std::mem::replace(&mut transport, fresh);
                close(old).await;
                let rebuild_ms = rebuild_started.elapsed().as_millis() as u64;
                tracing::warn!(
                    reopen = reopens,
                    max_reopens,
                    rebuild_ms,
                    "workspace capability 过期，重建 Iroh session 重开"
                );
                eprintln!(
                    "⚠ workspace capability 过期（同步耗时超过 TTL），自动重建 Iroh session 重开（{reopens}/{max_reopens}），重建耗时 {rebuild_ms}ms"
                );
                // 不 sleep、不调 TTL：重建就是修复本身。重开次数有界，耗尽后见上面的报错。
            }
            other => {
                close(transport).await;
                return other;
            }
        }
    }
}

// 参数本来就超过 clippy 的 7 个上限（改动前 10 个），方案 A 又加了一个测试专用覆盖开关；这里不为了
// 凑数把它们打包成结构体——`execute` 是 `run()` 与测试之间的注入边界，参数逐个可见比一个大结构体更好读。
#[allow(clippy::too_many_arguments)]
async fn execute(
    emitter: Emitter,
    args: &RunArgs,
    command: &[String],
    client_endpoint_id: Option<&str>,
    root: &Path,
    project: &ProjectConfig,
    full_sync_threshold: f64,
    mode: NetworkMode,
    force_relay: bool,
    manager: &ManagerClient,
    // 方案 A（2026-09-01）：workspace 同步的 HTTP 数据面已禁用。这个参数是唯一的例外开关，只能在
    // `#[cfg(test)]` 下构造（见 `network/select.rs::HttpWorkspaceSyncTestOverride`）——生产入口 `run()`
    // **永远**传 `None`；本文件那些用假 axum runner 走完整链路的单测传 `Some(...)`。
    http_workspace_test_override: Option<crate::network::select::HttpWorkspaceSyncTestOverride>,
) -> Result<ExitCode> {
    let effective = match super::task::resolve_effective(project, args, command, &super::task::TaskOptions::default()) {
        Ok(value) => value,
        Err(error) => {
            let message = format!("{error:#}");
            eprintln!("✕ {message}");
            emitter.event(&IdeEvent::Error(local_error_event(
                None,
                "config",
                "INVALID_TASK_OR_ARGS",
                &message,
                ExitCode::Usage,
            )));
            return Ok(ExitCode::Usage);
        }
    };
    execute_resolved(emitter, args, client_endpoint_id, root, project, full_sync_threshold, mode, force_relay, manager, http_workspace_test_override, &effective).await
}

#[allow(clippy::too_many_arguments)]
async fn execute_resolved(
    emitter: Emitter,
    args: &RunArgs,
    client_endpoint_id: Option<&str>,
    root: &Path,
    project: &ProjectConfig,
    full_sync_threshold: f64,
    mode: NetworkMode,
    force_relay: bool,
    manager: &ManagerClient,
    http_workspace_test_override: Option<crate::network::select::HttpWorkspaceSyncTestOverride>,
    effective: &super::task::EffectiveInvocation,
) -> Result<ExitCode> {
    execute_plan(
        emitter,
        args,
        client_endpoint_id,
        root,
        project,
        full_sync_threshold,
        mode,
        force_relay,
        manager,
        http_workspace_test_override,
        &super::task::TaskPlan::single(effective.clone()),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn execute_plan(
    emitter: Emitter,
    args: &RunArgs,
    client_endpoint_id: Option<&str>,
    root: &Path,
    base_project: &ProjectConfig,
    full_sync_threshold: f64,
    mode: NetworkMode,
    force_relay: bool,
    manager: &ManagerClient,
    // 方案 A（2026-09-01）：workspace 同步的 HTTP 数据面已禁用。这个参数是唯一的例外开关，只能在
    // `#[cfg(test)]` 下构造（见 `network/select.rs::HttpWorkspaceSyncTestOverride`）——生产入口 `run()`
    // **永远**传 `None`；本文件那些用假 axum runner 走完整链路的单测传 `Some(...)`。
    http_workspace_test_override: Option<crate::network::select::HttpWorkspaceSyncTestOverride>,
    plan: &super::task::TaskPlan,
) -> Result<ExitCode> {
    // 预先校验候选镜像形态（保持单目标早退顺序与既有 UNSUPPORTED_IMAGE_SOURCE 契约一致）。
    if (!plan.auto_routing || plan.candidates.len() <= 1)
        && let Err(err) = image_request(plan.primary().image.as_ref())
    {
        let message = format!("{err:#}");
        eprintln!("✕ {message}");
        emitter.event(&IdeEvent::Error(local_error_event(
            None,
            "config",
            "UNSUPPORTED_IMAGE_SOURCE",
            &message,
            ExitCode::Usage,
        )));
        return Ok(ExitCode::Usage);
    }

    // 决策 C：workspaceTag 按工作目录绝对路径派生；state 记 last_job_id（replaceJobId 用）。
    let workspace_tag = state::workspace_tag_for(root);
    let project_token = base_project.token()?; // 决策 D：project token 从 .forge/config.toml 读
    let prev_state = WorkspaceState::load(root).context("读取工作目录状态失败")?;
    let replace_job_id = if args.replace {
        prev_state.as_ref().and_then(|s| s.last_job_id.clone())
    } else {
        None
    };

    let gate = crate::build_registry::evaluate_gate(root, replace_job_id.as_deref(), crate::pull::observation::unix_millis());
    for warning in &gate.warnings {
        eprintln!("⚠ {warning}");
    }
    if !matches!(gate.decision, crate::build_registry::GateDecision::Allow) {
        for line in crate::build_registry::gate_message(&gate.decision, crate::pull::observation::unix_millis()) {
            eprintln!("{line}");
        }
        emitter.event(&IdeEvent::Error(local_error_event(
            None,
            "gate",
            "LOCAL_CONCURRENT_BUILD",
            "本目录已有构建在进行，本次没有提交",
            ExitCode::NotReady,
        )));
        return Ok(ExitCode::NotReady);
    }

    let ctrl_c = CtrlCWatch::spawn();
    let cancel = ctrl_c.token();
    let run_id = crate::ide::file_sink::current_run_id();

    // 1. 工程级顶层 `client.before` 钩子（固定先于任务级 `client.before` 与任何网络选路/提交）
    if let Some(code) = run_project_before_hook(emitter, root, base_project, &run_id, &cancel).await? {
        return Ok(code);
    }

    // 1.5 加载已启用插件（校验来源/路径边界/manifest/minClientVersion；有版本门禁或配置错误直接 Usage(2) 零提交）
    let loaded_plugins = if base_project.plugins.values().any(|p| p.enabled) {
        match crate::plugins::load_enabled_plugins(root, base_project, false).await {
            Ok(list) => list,
            Err(err) => {
                let is_ver_gate = err
                    .downcast_ref::<crate::config::project::VersionGateError>()
                    .is_some();
                let code_str = if is_ver_gate {
                    "FORGE_VERSION_TOO_OLD"
                } else {
                    "PLUGIN_LOAD_FAILED"
                };
                let message = format!("{err:#}");
                eprintln!("✕ {message}");
                emitter.event(&IdeEvent::Error(local_error_event(
                    None,
                    "plugin",
                    code_str,
                    &message,
                    ExitCode::Usage,
                )));
                return Ok(ExitCode::Usage);
            }
        }
    } else {
        Vec::new()
    };

    // 2. 全池在线 Runner 标签预检 + `route.guard` 三态惰性按序求值（48 号 §3.2.3 & §4.1）
    let use_pool_routing = plan.auto_routing && plan.candidates.len() > 1;
    let pool_runners: Option<Vec<crate::api::manager::ProjectRunnerSummary>> = if use_pool_routing {
        let runners_resp = tokio::select! {
            _ = cancel.cancelled() => {
                eprintln!("⏸ 收到 Ctrl+C（查询全池 runner 阶段）——还没有提交构建");
                return Ok(ExitCode::Canceled);
            }
            res = manager.list_runners(project_token) => res,
        };
        match runners_resp.context("查询全池 runner 列表失败")? {
            Ok(resp) => Some(resp.items),
            Err(rejected) => {
                tracing::warn!(stage = "route", reason = %rejected, "查询全池 runner 被拒绝");
                eprintln!("✕ 查询全池 runner 列表被拒绝: {rejected}");
                let code = super::exit_codes::exit_code_for_rejected(&rejected);
                emitter.event(&IdeEvent::Error(rejected_error_event(None, "route", &rejected, code)));
                return Ok(code);
            }
        }
    } else {
        None
    };

    enum RoutePickOutcome<'a> {
        Selected(&'a super::task::EffectiveInvocation),
        NoCandidate,
        SkipLocked { plugin_name: String, reason: String },
        Abort { plugin_name: String, reason: String },
        PluginError(String),
    }

    let emit_guard_warnings = |warnings: Vec<(String, String)>| {
        for (pname, w) in warnings {
            eprintln!("⚠ [plugin:{pname}] {w}");
            emitter.event(&IdeEvent::Warning(WarningEvent {
                job_id: None,
                code: "ROUTE_GUARD_WARNING".to_string(),
                message: format!("[plugin:{pname}] {w}"),
                retryable: false,
                action_hint: None,
            }));
        }
    };

    let has_route_guard = loaded_plugins
        .iter()
        .any(|p| p.protocol.supports(crate::plugins::PluginCapability::RouteGuard));

    async fn pick_next_candidate_async<'a>(
        plan: &'a super::task::TaskPlan,
        use_pool_routing: bool,
        pool_runners: Option<&[crate::api::manager::ProjectRunnerSummary]>,
        loaded_plugins: &[crate::plugins::LoadedPlugin],
        has_route_guard: bool,
        root: &Path,
        emitter: Emitter,
        next_idx: &mut usize,
        skips: &mut Vec<String>,
        emit_warnings: &impl Fn(Vec<(String, String)>),
    ) -> RoutePickOutcome<'a> {
        if !use_pool_routing {
            if *next_idx > 0 {
                return RoutePickOutcome::NoCandidate;
            }
            *next_idx = 1;
            let Some(cand) = plan.candidates.first() else {
                return RoutePickOutcome::NoCandidate;
            };
            if has_route_guard && let Some(task_name) = cand.task_name.as_deref() {
                match crate::plugins::run_route_guards(
                    loaded_plugins,
                    root,
                    task_name,
                    cand.variant_name.as_deref(),
                    cand.explicit_variant,
                    &cand.config.tags,
                    Some(&cand.variant_plugins),
                    Some(emitter),
                )
                .await
                {
                    Ok(crate::plugins::RouteGuardVerdict::Allow { warnings }) => {
                        emit_warnings(warnings);
                    }
                    Ok(crate::plugins::RouteGuardVerdict::SkipVariant {
                        plugin_name,
                        reason,
                        warnings,
                    }) => {
                        emit_warnings(warnings);
                        return RoutePickOutcome::SkipLocked { plugin_name, reason };
                    }
                    Ok(crate::plugins::RouteGuardVerdict::Abort {
                        plugin_name,
                        reason,
                        warnings,
                    }) => {
                        emit_warnings(warnings);
                        return RoutePickOutcome::Abort { plugin_name, reason };
                    }
                    Err(err) => return RoutePickOutcome::PluginError(format!("{err:#}")),
                }
            }
            return RoutePickOutcome::Selected(cand);
        }

        let runners = pool_runners.unwrap_or(&[]);
        while *next_idx < plan.candidates.len() {
            let cand = &plan.candidates[*next_idx];
            *next_idx += 1;
            let v_label = cand.variant_name.as_deref().unwrap_or("default");

            // Step A（惰性）：先跑 route.guard；abort 立即终止绝不降级，skip_variant 跳过该变体
            if has_route_guard && let Some(task_name) = cand.task_name.as_deref() {
                match crate::plugins::run_route_guards(
                    loaded_plugins,
                    root,
                    task_name,
                    cand.variant_name.as_deref(),
                    false,
                    &cand.config.tags,
                    Some(&cand.variant_plugins),
                    Some(emitter),
                )
                .await
                {
                    Ok(crate::plugins::RouteGuardVerdict::Allow { warnings }) => {
                        emit_warnings(warnings);
                    }
                    Ok(crate::plugins::RouteGuardVerdict::SkipVariant {
                        plugin_name,
                        reason,
                        warnings,
                    }) => {
                        emit_warnings(warnings);
                        eprintln!("· 变体 `{v_label}` 被插件 `{plugin_name}` 跳过：{reason}");
                        skips.push(format!("变体 `{v_label}` 被插件 `{plugin_name}` 跳过：{reason}"));
                        continue;
                    }
                    Ok(crate::plugins::RouteGuardVerdict::Abort {
                        plugin_name,
                        reason,
                        warnings,
                    }) => {
                        emit_warnings(warnings);
                        return RoutePickOutcome::Abort { plugin_name, reason };
                    }
                    Err(err) => return RoutePickOutcome::PluginError(format!("{err:#}")),
                }
            }

            // Step B：全池在线且 active 的标签子集匹配（忙碌不跳槽，不探镜像）
            if cand.config.tags.is_empty() {
                skips.push(format!("变体 `{v_label}` 未配置 tags，无法按全池标签匹配"));
                continue;
            }
            if runner_pool_satisfies_variant(runners, &cand.config.tags) {
                return RoutePickOutcome::Selected(cand);
            }
            skips.push(format!(
                "变体 `{v_label}`（tags=[{}]）在全池中无同时满足 online & active 的匹配 runner",
                cand.config.tags.join(", ")
            ));
        }
        RoutePickOutcome::NoCandidate
    }

    let mut next_candidate_idx: usize = 0;
    let mut skip_reasons: Vec<String> = Vec::new();
    let mut selected = match pick_next_candidate_async(
        plan,
        use_pool_routing,
        pool_runners.as_deref(),
        &loaded_plugins,
        has_route_guard,
        root,
        emitter,
        &mut next_candidate_idx,
        &mut skip_reasons,
        &emit_guard_warnings,
    )
    .await
    {
        RoutePickOutcome::Selected(cand) => cand,
        RoutePickOutcome::Abort { plugin_name, reason } => {
            let message = format!("插件 `{plugin_name}` 检出工程本地状态异常，已中止构建：{reason}");
            eprintln!("✕ {message}");
            emitter.event(&IdeEvent::Error(local_error_event(
                None,
                "route",
                "ROUTE_GUARD_ABORT",
                &message,
                ExitCode::LocalActionFailed,
            )));
            return Ok(ExitCode::LocalActionFailed);
        }
        RoutePickOutcome::SkipLocked { plugin_name, reason } => {
            let message = format!("插件 `{plugin_name}` 拒绝当前锁定变体（禁止自动切后端）：{reason}");
            eprintln!("✕ {message}");
            emitter.event(&IdeEvent::Error(local_error_event(
                None,
                "route",
                "ROUTE_GUARD_SKIP_VARIANT",
                &message,
                ExitCode::Usage,
            )));
            return Ok(ExitCode::Usage);
        }
        RoutePickOutcome::PluginError(message) => {
            eprintln!("✕ 插件 route.guard 执行失败：{message}");
            emitter.event(&IdeEvent::Error(local_error_event(
                None,
                "route",
                "ROUTE_GUARD_ERROR",
                &message,
                ExitCode::LocalActionFailed,
            )));
            return Ok(ExitCode::LocalActionFailed);
        }
        RoutePickOutcome::NoCandidate => {
            eprintln!("✕ 所有候选变体均无可用在线 runner，本次未提交构建：");
            for reason in &skip_reasons {
                eprintln!("  · {reason}");
            }
            let message = format!(
                "没有满足条件的可用变体：{}",
                skip_reasons.join("；")
            );
            emitter.event(&IdeEvent::Error(local_error_event(
                None,
                "route",
                "NO_AVAILABLE_VARIANT",
                &message,
                ExitCode::NotReady,
            )));
            return Ok(ExitCode::NotReady);
        }
    };
    if use_pool_routing {
        let v_label = selected.variant_name.as_deref().unwrap_or("default");
        emitter.human_stdout(format!(
            "○ 自动选路命中变体: {v_label}（tags=[{}]）",
            selected.config.tags.join(", ")
        ));
    }

    // 3. 若选中的变体声明了任务级 `client.before`，在采集 git / submit 前先跑一次（单次构建失败零提交）
    let mut ran_task_before_digest: Option<String> = None;
    if let Some(spec) = selected.config.client_before_hook() {
        let digest = plan_digest_for(spec);
        if let Some(code) = run_task_before_hook(
            emitter,
            root,
            spec,
            selected.task_name.as_deref(),
            &run_id,
            &cancel,
        )
        .await?
        {
            return Ok(code);
        }
        ran_task_before_digest = Some(digest);
    }

    // 4. 采集本地 git 状态与不变的客户端环境信息（采集一次，回退复用）
    let git = tokio::select! {
        _ = cancel.cancelled() => {
            eprintln!("⏸ 收到 Ctrl+C（采集本地 git 状态阶段）——还没有联系 manager，本次没有提交构建");
            return Ok(ExitCode::Canceled);
        }
        git = local_git_snapshot_testable(root) => git,
    };
    let submitted_by_hostname = match hostname() {
        Ok(name) => Some(name),
        Err(err) => {
            eprintln!(
                "⚠ 读取本机 hostname 失败（不影响提交，仅影响 job 列表里的可读展示）: {err:#}"
            );
            None
        }
    };
    let client_env = client_env_for_submission(&git);
    let declared_transport = declared_transport(&mode);

    // 5. 提交循环（仅在 auto + stage=submit + jobId=null + code ∈ [NO_RUNNER, RUNNER_TAG_UNSATISFIED]
    //    时允许单次无损回退，总提交次数 <= 2；一旦拿到 jobId 立即跳出，永不重提）
    let mut submit_attempts: u32 = 0;
    let (selected, effective_project, build) = loop {
        // 提交前对当前候选变体的插件 optionsSchema 与 client.after plugin/action 做前置校验
        if !loaded_plugins.is_empty() || selected.config.hooks.iter().any(|h| h.plugin.is_some()) {
            let scope = match (selected.task_name.as_deref(), selected.variant_name.as_deref()) {
                (Some(t), Some(v)) => format!("task `{t}` variant `{v}`"),
                (Some(t), None) => format!("task `{t}`"),
                (None, _) => "动态命令".to_string(),
            };
            if let Err(err) = crate::plugins::validate_loaded_plugins_and_hooks(
                base_project,
                &loaded_plugins,
                &selected.config.hooks,
                Some(&selected.variant_plugins),
                &scope,
            ) {
                let message = format!("{err:#}");
                eprintln!("✕ {message}");
                emitter.event(&IdeEvent::Error(local_error_event(
                    None,
                    "config",
                    "PLUGIN_CONFIG_INVALID",
                    &message,
                    ExitCode::Usage,
                )));
                return Ok(ExitCode::Usage);
            }
        }
        let effective_project = selected.project_for_execution(base_project);
        let command = selected.wire_command();
        let (image_json, image_tag) = match image_request(selected.image.as_ref()) {
            Ok(parts) => parts,
            Err(err) => {
                let message = format!("{err:#}");
                eprintln!("✕ {message}");
                emitter.event(&IdeEvent::Error(local_error_event(
                    None,
                    "config",
                    "UNSUPPORTED_IMAGE_SOURCE",
                    &message,
                    ExitCode::Usage,
                )));
                return Ok(ExitCode::Usage);
            }
        };
        if let Some(spec) = selected.config.client_before_hook() {
            let digest = plan_digest_for(spec);
            if ran_task_before_digest.as_deref() != Some(digest.as_str()) {
                if let Some(code) = run_task_before_hook(
                    emitter,
                    root,
                    spec,
                    selected.task_name.as_deref(),
                    &run_id,
                    &cancel,
                )
                .await?
                {
                    return Ok(code);
                }
                ran_task_before_digest = Some(digest);
            }
        }
        if submit_attempts == 0 {
            emitter.event(&IdeEvent::Context(context_event(&effective_project, &workspace_tag, &git)));
        }
        let request = create_build_request(
            &effective_project,
            command,
            selected.config.artifacts.clone(),
            image_json,
            image_tag,
            &workspace_tag,
            replace_job_id.clone(),
            selected.config.relay.enabled,
            submitted_by_hostname.clone(),
            declared_transport,
            client_endpoint_id,
            &selected.config.tags,
            &client_env,
        )?;
        let request = selected.attach_execution_plan(request)?;

        submit_attempts += 1;
        let build = tokio::select! {
            _ = cancel.cancelled() => {
                eprintln!("⏸ 收到 Ctrl+C——提交请求已经发出但还没收到响应，本地还不知道这次的 job id，无法主动取消");
                eprintln!("  manager 那边可能已经创建了这个 job：如果有 runner 接手，它会在约 60 秒无人同步后被回收；如果正在排队，它会一直排着、挡住你下一次 forge run");
                eprintln!("  用 `forge jobs` 查看（刚提交的这条通常排在最上面），确认后用 `forge cancel <job_id>` 取消");
                return Ok(ExitCode::Canceled);
            }
            result = manager.submit_build(project_token, request) => result,
        };
        match build.context("提交构建失败")? {
            Ok(build) => break (selected, effective_project, build),
            Err(rejected) => {
                let can_fallback = plan.auto_routing
                    && submit_attempts == 1
                    && is_fallback_eligible_submit_code(rejected.code.as_deref());
                if can_fallback {
                    match pick_next_candidate_async(
                        plan,
                        use_pool_routing,
                        pool_runners.as_deref(),
                        &loaded_plugins,
                        has_route_guard,
                        root,
                        emitter,
                        &mut next_candidate_idx,
                        &mut skip_reasons,
                        &emit_guard_warnings,
                    )
                    .await
                    {
                        RoutePickOutcome::Selected(fallback) => {
                            let from_v = selected.variant_name.as_deref().unwrap_or("default");
                            let to_v = fallback.variant_name.as_deref().unwrap_or("default");
                            tracing::warn!(
                                stage = "submit",
                                from_variant = %from_v,
                                to_variant = %to_v,
                                reason = %rejected,
                                "首选变体提交被拒且未创建 jobId，执行单次无损回退"
                            );
                            eprintln!(
                                "⚠ 变体 `{from_v}` 提交被拒（{rejected}，未创建 job），单次无损回退至变体 `{to_v}`"
                            );
                            selected = fallback;
                            continue;
                        }
                        RoutePickOutcome::Abort { plugin_name, reason } => {
                            let message = format!(
                                "回退选路时插件 `{plugin_name}` 检出工程本地状态异常，已中止构建：{reason}"
                            );
                            eprintln!("✕ {message}");
                            emitter.event(&IdeEvent::Error(local_error_event(
                                None,
                                "route",
                                "ROUTE_GUARD_ABORT",
                                &message,
                                ExitCode::LocalActionFailed,
                            )));
                            return Ok(ExitCode::LocalActionFailed);
                        }
                        RoutePickOutcome::PluginError(message) => {
                            eprintln!("✕ 回退选路时插件 route.guard 执行失败：{message}");
                            emitter.event(&IdeEvent::Error(local_error_event(
                                None,
                                "route",
                                "ROUTE_GUARD_ERROR",
                                &message,
                                ExitCode::LocalActionFailed,
                            )));
                            return Ok(ExitCode::LocalActionFailed);
                        }
                        RoutePickOutcome::NoCandidate | RoutePickOutcome::SkipLocked { .. } => {}
                    }
                }
                tracing::warn!(stage = "submit", reason = %rejected, "提交构建被拒绝");
                eprintln!("✕ 提交构建被拒绝: {rejected}");
                let code = super::exit_codes::exit_code_for_rejected(&rejected);
                emitter.event(&IdeEvent::Error(rejected_error_event(None, "submit", &rejected, code)));
                return Ok(code);
            }
        }
    };
    let project = &effective_project;
    let relay_enabled = selected.config.relay.enabled;
    // 🔴 2026-09-06：这里曾经有一段"比对 manager 回显的 acceptedTags"的校验
    // （docs/design/26 阶段 1 ②）——用户拍板砍掉了 acceptedTags 机制本身（见
    // `manager/schema/api.ts` 的说明），这段校验随之删除，不留存根。tags 不生效的失败
    // 现在靠 manager 侧 RUNNER_TAG_UNSATISFIED（③）或运行时报错响亮暴露。
    let job_id = build.job_id.to_string();
    // job_submitted：提交成功的第一个结构化事件，把初始状态（leased/waiting）与队列位次交给插件。
    emitter.event(&IdeEvent::JobSubmitted(JobSubmittedEvent {
        job_id: job_id.clone(),
        status: job_status_of_create(&build.status),
        workspace_queue_position: match build.status {
            CreateBuildResponseStatus::Waiting => Some(build.workspace_queue_position),
            CreateBuildResponseStatus::Leased => None,
        },
        runner_queue_position: build.runner_queue_position,
        eta_seconds: build.eta_seconds,
    }));
    // 拿到 jobId 就把这次运行的客户端日志改名成 <jobId>.log（不新造 id，`forge report`/
    // `forge logs --client` 用同一个号查）；顺带把结构化诊断上下文也落盘一次——即使接下来
    // 同步/构建中途进程被杀，已经写盘的这部分信息不会跟着丢（今天真实事故就是"查不出
    // 客户端到底发生了什么"，这里是那个缺口的直接修复）。
    if let Err(err) = clientlog::promote_to_job(&job_id) {
        eprintln!(
            "⚠ 客户端日志改名失败（不影响构建，只影响事后 forge report 能否用 jobId 直接查到）: {err:#}"
        );
    }
    // 本机历史同步改名（SPEC S5）：pending/<runId>/ → history/<jobId>/，与 clientlog 的
    // 改名同一时刻、同一前提（jobId 刚分配、目标必然不存在）。失败同样只警告。
    // 🔴 F3（qa 实测）：sink 未初始化时这里**不再告警**——init 调用点已经告警过一次，
    // 同一根因只告警一次（「有且只有一次」的修订语义），promote 侧降级为 debug。
    if crate::ide::file_sink::is_initialized() {
        if let Err(err) = crate::ide::file_sink::promote_to_job(&job_id) {
            // 🔴 2026-09-16 文案改准（reviewer 指出原话把后果**说轻了**）：原文是"只影响 UI 能否
            // 按 jobId 找到这次构建"，读起来像"记录好好的、只是索引没建"。实际后果是**这次构建的
            // 目录留在 `history/pending/<会话id>/` 下**，界面按会话列得出来（`ui/mod.rs:727` 的
            // 文档 + `:784-790` 真的会扫 `history/pending/*/meta.json`，`id` 用 runId），
            // 而 `forge attach <jobId>` 与任何按 jobId 的查找都找不到它。
            // **"不影响构建"那半仍然成立**（构建本身照跑），所以只改后半句。
            // 🔴 同日第二次改准（reviewer）：上一版写的是"这次构建的**记录**留在…"，而"记录"暗示
            // **记录是完整的**——**回滚也失败时它不成立**：那时 pending 里的记录不再增长
            // （见 `restore_events_handle` 的注释）。⇒ 只留**可判定的那半**：**目录**在 pending 里。
            // ⚠️ 不写成"若随后出现另一条 ⚠ 则记录不完整"这种复合判据——§㊽：复合判据的强度等于那个
            // 为难的半，读的人会整条搁置。
            // ⚠️ **残留（如实记，本轮不修）**：回滚失败**且**之后一条事件都不来 ⇒ 用户只会看到这
            // 一条 ⚠，不会知道事件已经停了。代价有限（这句说的是"目录在哪"，没有承诺记录完整），
            // 且要两个条件同时成立；修它要么在 `restore_events_handle` 里再加一条告警（新增通道，
            // 与那个函数"同一根因只报一次"的设计冲突），要么等真出现再定。
            eprintln!(
                "⚠ 构建历史目录改名失败（不影响构建本身）: {err:#}\n  \
                 这次构建的目录留在 history/pending/ 的「会话目录」里：界面按会话列得出来，\
                 但按 jobId（含 forge attach <jobId>）找不到它。"
            );
        }
    } else {
        tracing::debug!(job_id = %job_id, "历史 sink 未初始化（init 阶段已告警），promote 跳过");
    }
    // 登记这次构建（门禁读的就是这张表）+ **立刻关闭提交窗口**。
    //
    // 🔴 **位置是性能要求，不只是顺序偏好**：`print_link_after_submit` 在 daemon 没起来时会
    // 等最多 ~4s——`cli/ui.rs:102-125` 的 `ensure_running_and_connect` 2s 超时 + 之后
    // `10 × 200ms` 轮询等 `ui.json` 出现。那段等待与"提交窗口"毫无关系，却会把窗口撑到秒级：
    // qa 2026-09-09 用真实进程实测，提交完成后窗口仍被持有 **2.04s**（与 10×200ms=2.00s 几乎
    // 逐字吻合）。窗口只该覆盖「门禁检查 → 提交 → 登记」这一段，所以登记必须排在链接解析
    // 之前。**不要把它挪回去**。
    //
    // detach **跳过登记**：提交完进程就退出，而"这个本地客户端进程还在跑"的凭证是进程持有一把 flock
    // ——进程没了，登记下来的记录立刻变成"已结束"，只会污染注册表（完整豁免清单见
    // `build_registry` 模块头）。
    //
    // 🔴 **登记失败绝不阻断构建**：它是给别人看的信息，不是这次构建的前提。失败只打一声
    // 警告——照 `cli/capabilities.rs:21` 那处做对的形态（响亮报错），不要 `let _ = ...`
    // 静默吞掉（`cli/output.rs:74`/`:89` 的教科书现场）。
    //
    // ⚠️ **两条如实记账的残留洞**（reviewer 指出，2026-09-09；都是 fail-open 的代价，
    // 本批有意不修）：
    // ① **登记在提交之后** ⇒ 进程若在「`submit_build` 返回 → 这里登记完成」之间被杀，
    //    远端 job 在跑、本地表里没有它 ⇒ 后来者的门禁**全程失明**。窗口是毫秒级，
    //    但它是结构性的（要关掉得先登记后提交，而 job id 只有提交返回才有）。
    // ② **登记失败时只警告继续** ⇒ 这次构建**整个生命周期**都不在表里，同目录的后来者
    //    看不见它。与 ① 同一类：门禁是"最好有"，不是"必须有"。
    let build_registration = if args.detach {
        None
    } else {
        // 🔴 **释放提交窗口不是单独一行**：它在 `Gate::register` 内部、**记录写成功之后**发生
        // （见 `build_registry.rs` 里 `Gate::register` 的文档——reviewer 2026-09-09 的两条
        // mutation 实测："先 close 再 register" 与 "把 close 挪到 `print_link_after_submit`
        // 之后" **都全绿**，所以只有把"写记录"和"放窗口"绑成一个不可分割的动作才拦得住）。
        // ⇒ 这里**没有 close 可调**，也挪不动；窗口的生存期由类型钉死在"到登记为止"。
        match gate.register(root, &job_id, std::env::args().skip(1).collect()) {
            Ok(registration) => {
                for warning in &registration.warnings {
                    eprintln!("⚠ {warning}");
                }
                Some(registration)
            }
            Err(err) => {
                eprintln!("⚠ 并发构建登记失败（不影响本次构建，只是别的终端看不见它）: {err}");
                None
            }
        }
    };
    // UI 链接（SPEC P1）：拿到 jobId 后**第一时间**解析——普通终端与旧 Claude 会话仍打印；
    // 支持 band 的新 Claude 会话仅省略重复行，链接主入口由 band 承接（`forge ui` 仍是辅助；
    // 旧版 client 没有 `ui` 子命令，敲它会被当时的
    // `external_subcommand` 当成远端命令提交——那正是现在改成显式 `forge run` 要根除的形态）。
    // 🔴 走 stderr（team-lead 裁定）：验收 A 要 human stdout 逐字节不变，machine 模式
    // stderr 本就是诊断通道——两种模式都不需要分支。无 jobId 的失败路径不会走到这里
    // （promote 之后才有 jobId，提交阶段就失败的构建没有可指向的页面）。函数内部
    // ensure-daemon / 读端口全部 best-effort，任何失败都静默跳过、不拖慢构建。
    //
    // 这一刻 job **已经存在**（`job_id` 已知、已经提交成功）——跟上面 git 快照/
    // submit_build 那两处不同，这里取消必须调用 `abandon_job`，不能只说"可能已创建"
    // 这种含糊话，因为这次是确定已创建。
    //
    // 🔴 **这一步是 `--detach` 与非 `--detach` 两条路径共用的**（这一行本来就在
    // `if args.detach` 判断之前，见上面的既有注释"链接主入口必须是 run 自己的这一
    // 行"——两条路径都会先走到这里）。写测试时曾经漏过这一点：以为"detach 分支专属
    // 的取消不该 abandon"只影响下面第二个 select，实际这一个 select 同样会被 `--detach`
    // 调用命中，如果这里无条件 `abandon_job`，会在用户刚刚显式要求"job 留给远端继续跑"
    // 的情况下反过来把它取消掉——跟用户的 `--detach` 请求正相反。必须在这里也按
    // `args.detach` 分流，跟下面 detach 分支内第二个 select 保持同一个语义。
    let ui_link = tokio::select! {
        _ = cancel.cancelled() => {
            if args.detach {
                eprintln!("⏸ 收到 Ctrl+C——job {job_id} 已经提交（--detach 的定义是留给远端继续跑），跳过构建页面链接解析");
                None
            } else {
                eprintln!("⏸ 收到 Ctrl+C，job {job_id} 正在放弃");
                abandon_job(manager, project_token, &job_id).await;
                return Ok(ExitCode::Canceled);
            }
        }
        link = print_link_after_submit_testable(&job_id) => link,
    };
    // `--open`：链接已经解析（重复打印由 Claude 版本闸门决定），这里给自包含的手机引导，
    // 并在本机有图形界面时真的弹浏览器。**取不到链接就整个跳过**——与链接行同一条
    // best-effort 纪律：拉不起 daemon 不该影响构建。
    if args.open
        && let Some((port, link)) = &ui_link
    {
        super::ui::announce_open(*port, link);
    }
    report::meta::update(|m| {
        m.job_id = Some(job_id.clone());
        m.workspace_tag = Some(workspace_tag.clone());
        m.declared_transport = Some(declared_transport.to_string());
    });
    report::meta::flush();
    // 提交成功即记 state（workspace_tag / last_job_id / submitted_at），下次 --replace 用它。
    let workspace_state = WorkspaceState {
        workspace_tag: workspace_tag.clone(),
        project: project.name.clone(),
        last_job_id: Some(job_id.clone()),
        submitted_at: Some(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
        ),
    };
    if let Err(err) = workspace_state.save(root) {
        // 🔴 这里同样要过一遍 --detach 例外：这一步落在 detach 分支的 `return` 之前，
        // 落盘失败时还不知道用户是不是要 detach——但 `args.detach` 这个标志已经能看到。
        // detach 时用户明确要"继续跑，我自己 attach"，本地落盘失败只影响下次 --replace
        // 能不能自动续上 last_job_id（job_id 已经在上面打印过），不该反过来把 job 取消掉；
        // 非 detach 时这是一次意料之外的本地失败，job 已经在远端占着位置，按 abandon_job
        // 的判据必须放弃它，不能留一个用户看不见的孤儿。
        if !args.detach {
            abandon_job(manager, project_token, &job_id).await;
        }
        return Err(err).context("落盘工作目录失败");
    }
    // 🔴 detach 分支（docs/client/11 Q2/Q3）：插在 6 件必做事项（JobSubmitted 事件 /
    // clientlog promote / file_sink promote / 链接 / meta flush / state save）全部完成
    // 之后。之后的一切（lease/sync/日志/pull）不执行——这正是 detach 的定义。
    // file_sink 的 lastEventAtMs 落盘是节流的（≥5s），detach 退出前显式补一次（Q2 注意 2）。
    if args.detach {
        if let Some(sink) = crate::ide::file_sink::event_file_sink() {
            sink.flush_meta();
        }
        println!("○ 已提交 {job_id}");
        // 链接行可能缺失（daemon 起不来时）——jobId 行无条件打印，skill 有兜底（Q6）。
        //
        // 🔴 这里取消的语义跟上面几处都不同——`--detach` 的定义就是"job 留在远端继续跑，
        // 客户端可以走了"，所以这里按 Ctrl+C **不调用
        // `abandon_job`**（那会跟用户刚刚显式要求的 detach 语义正相反）；job 已经提交
        // 成功这件事本身没有失败，只是"打印构建页面链接"这个锦上添花的步骤被跳过——
        // 退出码仍然是 `Success`，不是 `Canceled`（跟上面几处"取消=中止这次操作"不一样，
        // 这里的"操作"（提交并 detach）在按下 Ctrl+C 之前已经完成了）。
        let link = tokio::select! {
            _ = cancel.cancelled() => {
                eprintln!("⏸ 收到 Ctrl+C——job {job_id} 已经提交并转入后台（--detach 的定义），跳过构建页面链接解析");
                None
            }
            link = resolve_link_after_submit_testable(&job_id) => link,
        };
        if let Some((port, link)) = link {
            if !should_suppress_ui_link() {
                println!("○ 构建页面: {link}");
            }
            // `--open` 的引导走 stderr：detach 的 **stdout 是机读语义**（上面那几行），
            // 多打一行人面文案会污染它。链接本身仍按 detach 的约定走 stdout。
            if args.open {
                super::ui::announce_open(port, &link);
            }
        }
        println!("▶ 接管构建: forge attach {job_id}");
        if selected.config.client_after_hook().is_some() {
            match (selected.task_name.as_deref(), selected.variant_name.as_deref()) {
                (Some(task_name), Some(v)) => {
                    eprintln!("○ 该任务配置了 client.after，构建完成后请执行: forge pull --task {task_name} --variant {v} {job_id}");
                }
                (Some(task_name), None) => {
                    eprintln!("○ 该任务配置了 client.after，构建完成后请执行: forge pull --task {task_name} {job_id}");
                }
                (None, _) => {
                    eprintln!("○ 本次通过 --hook 配置了 client.after，--detach 不会自动执行，构建完成后请拉取产物并手动处理");
                }
            }
        }
        // 🔴 租约 60s（manager reducer LEASE_MS），无人接管会 LEASE_EXPIRED——
        // 失败响亮（attach/观察台都如实报），但 skill 要求转述完立刻 attach。
        eprintln!("⚠ 请在 60 秒内执行 attach——构建租约 60s，无人接管会因租约过期失败");
        return Ok(ExitCode::Success);
    }
    let job_secret = build.job_secret.to_string();
    // `ctrl_c`/`cancel` 已经在函数更前面（并发门禁通过之后、工程级钩子
    // 执行之前）创建，覆盖范围包含这里往后的全部代码——不在这里重新 `CtrlCWatch::
    // spawn()`（那会是本函数第二次注册 `tokio::signal::ctrl_c()`，`CtrlCWatch` 类型
    // 文档明确警告过这类"局部注册、用完就换"的反模式）。仍然是 RAII：`ctrl_c` 存活到
    // 函数结束，任何一条退出路径都会让它 drop、`abort()` 掉后台任务。
    let runner = match build.status {
        CreateBuildResponseStatus::Leased => {
            let runner = match build.runner {
                Some(runner) => runner,
                None => {
                    // 🔴 2026-09-09 复核发现的真实缺口：这里原来是 `.ok_or_else(...)?`，`?`
                    // 直接把错误抛出函数，绕过了下面所有的 abandon_job 调用点。生产 manager
                    // 的 zod 校验会拦住"leased 但缺 runner"这种形状，实际触发只可能是协议
                    // 兼容性问题或极端的服务端异常——但既然 abandon_job 的目标是覆盖"job_id
                    // 已知之后的所有放弃路径"，这条防御分支就不该是例外。job 此刻已经在
                    // manager 侧被判定 leased，放弃它前必须先尝试取消。
                    abandon_job(manager, project_token, &job_id).await;
                    return Err(anyhow!("manager 返回 leased 但缺少 runner"));
                }
            };
            // 调度可观测性（2026-08-28）：leased 响应带 allocationStats，提交完立刻能看见
            // "为什么是这台"——用户不用猜"是不是没给我优先机器"。
            print_allocation_line(
                emitter,
                &runner.name,
                build.allocation_stats.as_ref(),
                |s| s.preferred_runner_id.as_deref(),
                |s| s.allocation_reason.as_ref().map(|r| r.to_string()),
                |s| Some(s.candidate_count),
            );
            runner
        }
        CreateBuildResponseStatus::Waiting => {
            emitter.human_stdout(format!(
                "⏳ 等待本机同工程的前序构建（前面 {} 个）",
                build.workspace_queue_position
            ));
            emitter.human_stdout("   将在前序结束后，同步届时的最新源码再开始");
            let wait_timeout = args
                .wait_timeout
                .filter(|&secs| secs > 0)
                .map(std::time::Duration::from_secs);
            let queue_wait_started = std::time::Instant::now();
            let outcome = match wait_for_runner(emitter, manager, project_token, &job_id, wait_timeout, &cancel).await {
                Ok(outcome) => outcome,
                Err(err) => {
                    abandon_job(manager, project_token, &job_id).await;
                    return Err(err);
                }
            };
            report::meta::update(|m| {
                m.stage_timings.queue_wait_ms =
                    Some(queue_wait_started.elapsed().as_millis() as u64);
            });
            match outcome {
                WaitForRunnerOutcome::Assigned(runner) => runner,
                WaitForRunnerOutcome::Canceled => {
                    eprintln!("⏸ 收到 Ctrl+C，job {job_id} 仍在排队");
                    abandon_job(manager, project_token, &job_id).await;
                    return Ok(ExitCode::Canceled);
                }
                WaitForRunnerOutcome::TimedOut { waited_secs } => {
                    eprintln!("✕ 等待分配 runner 超时（{waited_secs}s），job {job_id} 仍在排队");
                    // exit Infra(3)：cli/mod.rs 注释把「超时」归 Infra。tradeoff——CI 常把 Infra
                    // 当 transient 重试，但这里重试 = 再 submit 一个新 job 排到队尾（旧 job 已经
                    // 在下面 abandon_job 里请求取消，不会继续占位）；按瞬时基础设施超时标为 retryable=true。
                    let mut error_event = local_error_event(
                        Some(&job_id),
                        "queue",
                        "QUEUE_WAIT_TIMEOUT",
                        &format!("等待分配 runner 超时（{waited_secs}s）"),
                        ExitCode::Infra,
                    );
                    error_event.retryable = true;
                    emitter.event(&IdeEvent::Error(error_event));
                    abandon_job(manager, project_token, &job_id).await;
                    return Ok(ExitCode::Infra);
                }
            }
        }
    };

    // runner_allocated：runner 到手（leased 提交即得，或 waiting 等到分配）就发，机器面与人类
    // 可读的 "▶ job @runner" 同源同刻。
    emitter.event(&IdeEvent::RunnerAllocated(RunnerAllocatedEvent {
        job_id: job_id.clone(),
        runner_id: runner.id.to_string(),
        runner_name: runner.name.to_string(),
    }));
    emitter.human_stdout(format!("▶ {job_id} @{}", *runner.name));
    report::meta::update(|m| {
        m.runner_id = Some(runner.id.to_string());
        m.runner_name = Some(runner.name.to_string());
        m.runner_http_url = Some(runner.http_url.to_string());
    });
    report::meta::flush();
    // 补记这台机器是谁——提交那一刻还不知道 runner，等分配出来再写回去，好让后来者的提示
    // 能直接说"那一台是 runner-linux-3"（best-effort，失败只 debug，见 `BuildGuard::note_runner`）。
    if let Some(registration) = &build_registration {
        registration.guard.note_runner(&runner.id, &runner.name);
    }

    // 批次三：这里之前完全没有 Ctrl+C 处理（2026-09-09 实测：lease HTTP 阻塞时发真实
    // SIGINT，3 秒后 completed=false、cancel 未触达）。加一个 `cancel.cancelled()` 分支——
    // 用的是上面 `CtrlCWatch` 那个共享 token，不是新注册一次局部消费者。
    let renew_result = tokio::select! {
        _ = cancel.cancelled() => {
            eprintln!("⏸ 收到 Ctrl+C，job {job_id} 正在放弃");
            abandon_job(manager, project_token, &job_id).await;
            return Ok(ExitCode::Canceled);
        }
        result = renew_lease_with_retry(
            manager,
            project_token,
            &job_id,
            RENEW_LEASE_RETRY_BACKOFFS,
        ) => result,
    };
    match renew_result {
        Ok(Ok(_)) => {}
        Ok(Err(rejected)) => {
            tracing::warn!(stage = "lease", job_id = %job_id, reason = %rejected, "获取同步租约被拒绝");
            eprintln!("✕ 获取同步租约被拒绝: {rejected}（job {job_id}）");
            let code = super::exit_codes::exit_code_for_rejected(&rejected);
            emitter.event(&IdeEvent::Error(rejected_error_event(Some(&job_id), "lease", &rejected, code)));
            abandon_job(manager, project_token, &job_id).await;
            return Ok(code);
        }
        Err(err) => {
            abandon_job(manager, project_token, &job_id).await;
            return Err(err).context("获取同步租约失败");
        }
    }

    // 10GiB 级 bundle 传输可能 ~20min，job 租约 TTL 只有 60s——阶段 1（sync + renew + reserve +
    // transport.shutdown()）由 `run_sync_reserve_then_ready` 统一管理 LeaseKeepalive 生命周期：
    // 先在租约保护下跑完 `with_capability_reopen`（含内部 `transport.shutdown().await`），
    // 显式停止并等待后台续租任务彻底退出后，再发控制面 `POST /v1/builds/{id}/ready`，
    // 结构性消除 `POST /ready` 在途（窗口 A）与 `transport.shutdown()` 期间（窗口 B）的
    // `PUT /lease` → `WRONG_STATE` 误杀竞态。
    //
    // T21/T21e：预同步（workspace-init/manifest/changeset/full/git/reserve）整体走 Iroh workspace
    // capability。reserve 也是 workspace 级 operation（T21e 从 job 级迁过来），跟 sync 同一层、
    // 走同一个 workspace transport。Prefer 模式下 Iroh 失败会安全回退到 HTTP（整个预同步都回退）。
    //
    // 🔴 **被动重开**（2026-08-31）：workspace capability TTL 只有 300s，而 git bundle 全量重传
    // 能跑 20+ 分钟——sync 跑到一半 session 过期，runner 对**下一条新 stream**回
    // `SessionRejected(CapabilityExpired)`（在途 stream 不受影响，能传完，死的是下一条）。修复
    // 不是「调大 TTL」（治标，且让过期窗口只是变宽不是消失），也不是「无条件重试 N 次」（旧
    // session 已死，重试仍撞同一个过期 session），而是：**识别 CapabilityExpired → 重建一个全新
    // 的 Iroh session → 整段 sync+renew+reserve 重跑**。重跑是安全的：workspace-init 幂等
    // （rules hash 没变直接返回 rebuilt:false）、manifest 只读、git 同步对齐后跳过、reserve 由
    // backoff 消化 ALREADY_RESERVED；已经传完的 bundle 不会重传（git sync 看到已对齐）。
    // `POST /ready` 走的是 manager 控制面（project token），永不产生 `CapabilityExpired`，
    // 因此不在 `with_capability_reopen` 内部执行。
    //
    // 🔴 **重开廉价（不会重传 bundle）依赖一条跨三个模块的不变量**：
    //   `crates/forge-runner/src/gitbase/bundle.rs:104` 在响应返回**前** `update-ref`（ref 落定）
    //   ⇒ `crates/forge-client/src/gitlocal/orchestrate.rs:57` 的 `head_already_known` 命中
    //   ⇒ 跳过 `push_bundle`。
    // 守卫测试两边各一条：
    //   `crates/forge-runner/src/gitbase/bundle.rs:140`（`apply_bundle_updates_refs_...`：ref 在响应前落定）
    //   `crates/forge-client/src/gitlocal/orchestrate.rs:294`（`head_already_known_skips_bundle_push_...`：`bundle_calls == 0`）。
    // ⚠️ **动 `gitbase/bundle.rs` 的 ref 落定时机之前，先看这里**——改那边不会有任何东西提醒你
    // 这边依赖它；这条不变量跨模块、没有机械联系（§㊾ 的反面教训：两条测试必须同时存在才闭环）。
    //
    // 🔴 **重开只允许发生在「没有活跃 proxy.tcp / 日志流」的阶段。** 这里的依据不是"当前恰好
    // 还没到 build 阶段"这个巧合，而是一条结构性不变量：workspace transport 的 capability 是
    // **workspace scope**（`job_id=None`），runner 只会对 job scope 的 session 发起 proxy.tcp /
    // 日志流（`allows_proxy_tcp` 要求 capability 带 job_id）；build 阶段的 job transport 是另一
    // 个 `SelectedTransport`、在下面 `wait_and_stream_logs` 里才创建。⇒ 重建 workspace session
    // 在结构上不可能打断任何 proxy.tcp/日志流。这条不变量由 `workspace_sync_operations()`
    // 不含 ProxyTcp/JobLogs 钉住，下面的 debug_assert 就是那道显式闸——将来有人把 proxy/logs
    // 塞进 workspace operations，会在这里当场炸出来，而不是等 build 阶段被静默打断。
    debug_assert!(
        workspace_sync_operations()
            .iter()
            .all(|op| !matches!(op, DataOperation::ProxyTcp | DataOperation::JobLogs)),
        "workspace sync operations 不得含 ProxyTcp/JobLogs——重开 workspace session 依赖这条不变量"
    );

    let syncing_status_emitted = std::sync::Arc::new(AtomicBool::new(false));
    let sync_result = run_sync_reserve_then_ready(
        emitter,
        manager,
        project_token,
        &job_id,
        effective_lease_keepalive_interval(),
        Some(&cancel),
        with_capability_reopen(
            {
                let mode = mode.clone();
                let manager = manager.clone();
                let project_token = project_token.to_string();
                let http_url = runner.http_url.clone();
                let runner_id = runner.id.to_string();
                let project_name = project.name.clone();
                let workspace_tag = workspace_tag.clone();
                let job_id = job_id.clone();
                move || {
                    // 每次调用现取一份克隆，外层的原始值不被 move 掉（FnMut 可多次调用）。
                    let mode = mode.clone();
                    let manager = manager.clone();
                    let project_token = project_token.clone();
                    let http_url = http_url.clone();
                    let runner_id = runner_id.clone();
                    let project_name = project_name.clone();
                    let workspace_tag = workspace_tag.clone();
                    let job_id = job_id.clone();
                    async move {
                        select_workspace_transport(
                            &mode,
                            force_relay,
                            &manager,
                            &project_token,
                            &http_url,
                            &runner_id,
                            &project_name,
                            &workspace_tag,
                            &job_id,
                            workspace_sync_operations(),
                            http_workspace_test_override,
                        )
                        .await
                    }
                }
            },
            {
                let root = root.to_path_buf();
                let project = project.clone();
                let manager = manager.clone();
                let project_token = project_token.to_string();
                let job_id = job_id.clone();
                let job_secret = job_secret.clone();
                let syncing_status_emitted = syncing_status_emitted.clone();
                let sync_task_name = selected.task_name.clone();
                let sync_variant_name = selected.variant_name.clone();
                let sync_target_tags = selected.config.tags.clone();
                let sync_variant_plugins = selected.variant_plugins.clone();
                // `Emitter` 是 `Copy`（见 cli/output.rs 文档），move 进这个可能被重开循环多次
                // 调用的 FnMut 闭包不会失效——每次调用各自拷贝一份，不是转移所有权。
                //
                // 🔴 第③层第②步：参数从拿走所有权（`SelectedTransport`）改成借用
                // （`&SelectedTransport`）——闭包体内部用到的 `kind()`/`as_transport()` 都只需要
                // `&self`，逻辑本身不用改。所有权不再由这个闭包处置，`with_capability_reopen`
                // 自己会在每条退出路径上调用下面新增的 `close` 闭包。
                //
                // ⚠️ **必须用真正的 `async move |args| { .. }` 闭包字面量语法，不能写成
                // "`move |args| { async move { .. } }`"（普通闭包返回一个 async 块）**——
                // 后者编译不过：`rustc` 报"lifetime may not live long enough"，因为普通闭包
                // 的返回类型只在第一次实例化时固定一个具体生命周期，不会像稳定版 `AsyncFnMut`
                // 语法那样对"每次调用传入的 `&TTransport` 各自的生命周期"做 HRTB 泛化——这个
                // 闭包体恰好需要在 `.await` 期间继续持有 `transport` 这个借用，撞的就是这个坑。
                async move |transport: &SelectedTransport| {
                    let root = root.clone();
                    let project = project.clone();
                    let manager = manager.clone();
                    let project_token = project_token.clone();
                    let job_id = job_id.clone();
                    let job_secret = job_secret.clone();
                    let sync_task_name = sync_task_name.clone();
                    let sync_variant_name = sync_variant_name.clone();
                    let sync_target_tags = sync_target_tags.clone();
                    let sync_variant_plugins = sync_variant_plugins.clone();
                    report::meta::update(|m| {
                        m.workspace_transport_kind = Some(format!("{:?}", transport.kind()));
                    });
                    sync_and_reserve_with_context(
                        emitter,
                        transport.as_transport(),
                        &root,
                        &project,
                        full_sync_threshold,
                        &manager,
                        &project_token,
                        &job_id,
                        &job_secret,
                        syncing_status_emitted.as_ref(),
                        SyncPluginContext {
                            task_name: sync_task_name.as_deref(),
                            variant_name: sync_variant_name.as_deref(),
                            target_tags: &sync_target_tags,
                            variant_plugins: Some(&sync_variant_plugins),
                        },
                    )
                    .await
                }
            },
            // 🔴 第③层第②步新增：这次 reopen 循环里，每一个被建出来的 `SelectedTransport`
            // （包括被重开换下去的、以及最终那一个）用完之后都经这里优雅关闭——不需要
            // `with_capability_reopen` 之外的任何人记得做这件事。
            |transport: SelectedTransport| async move { transport.shutdown().await },
            MAX_SYNC_REOPENS,
        ),
    )
    .await;
    match sync_result {
        Ok(ExitCode::Success) => {}
        Ok(other) => {
            // 覆盖租约失效、Ctrl+C（含 sync/reserve 与 POST /ready 之前/在途）、以及
            // sync/续租/ready 各自的业务拒绝：尚未成功提交 ready，统一放弃 job。
            abandon_job(manager, project_token, &job_id).await;
            return Ok(other);
        }
        Err(err) => {
            // 物化失败报告已在 `run_sync_reserve_then_ready` 内部发出（先于此处 abandon_job）。
            abandon_job(manager, project_token, &job_id).await;
            return Err(err);
        }
    }

    // job 级只读（日志）走 Iroh（或 HTTP fallback）；预同步读写已在上面走 workspace transport。
    // job capability 的签发时机在这里延后到 `wait_and_stream_logs` 内（running 分支）——因为
    // proxy.tcp 只在 assigned/running 态允许签发（见 T23 ProxyTcp 时序），不在 ready 后的 queued 态签。
    let build_started = std::time::Instant::now();
    let terminal = match wait_and_stream_logs(
        emitter,
        &mode,
        force_relay,
        manager,
        project_token,
        &runner.http_url,
        &runner.id.to_string(),
        &job_id,
        &job_secret,
        relay_enabled,
        &cancel,
    )
    .await?
    {
        WaitAndStreamOutcome::Terminal(terminal) => terminal,
        // 批次三：`drop(lease_keepalive)` 之后的 Ctrl+C——不调用 abandon_job（job 已经
        // 不靠客户端存在才能继续跑），提示已经在 `wait_and_stream_logs` 内部打印过。
        WaitAndStreamOutcome::UserStoppedWatching => return Ok(ExitCode::Canceled),
    };
    report::meta::update(|m| {
        m.stage_timings.build_ms = Some(build_started.elapsed().as_millis() as u64);
    });
    report::meta::flush();
    match terminal.status {
        BuildSnapshotStatus::Succeeded => {
            // 2026-08-27 QA 真机排查实测发现的缺口：这条"最终判定"之前只有 println!，
            // RUST_LOG 门控之外的完整日志（client.log）里完全看不出这次构建到底成没成——
            // 排查者能看出"为什么没走差量"（tracing 打的原因层信息全在），却看不出"这次
            // 到底是成是败"（println 打的结果层信息全丢）。结果层信息比原因层信息更该在，
            // 排查者第一眼要确认的就是这个。终端输出（下面那行 println!）原样不动。
            tracing::info!(outcome = "succeeded", job_id = %job_id, "远端构建最终判定：成功");
            emitter.human_stdout("✓ 构建完成");
            if args.no_pull {
                if selected.config.client_after_hook().is_some() {
                    emitter.human_stdout("· 已指定 --no-pull，跳过产物拉取与 client.after 后处理（不构成已交付产物）");
                }
                emitter.event(&IdeEvent::Completed(CompletedEvent {
                    job_id: Some(job_id),
                    job_status: TerminalJobStatus::Succeeded,
                    exit_code: ExitCode::Success.as_i32() as i64,
                    duration_ms: build_started.elapsed().as_millis() as u64,
                }));
                return Ok(ExitCode::Success);
            }
            let pull_started = std::time::Instant::now();
            // 机器面：自动拉取沿用同一个 emitter（PullTrigger::Auto 下 pull 内部不重复发终态 CompletedEvent），
            // 并透传冻结的 task/variant/client.after 计划与工程配置，保持单一真相（48 号 §3.1）。
            let pull_result = super::pull::run_with_emitter(
                build_auto_pull_args(
                    job_id.clone(),
                    force_relay,
                    Some(selected),
                    Some((root.to_path_buf(), base_project.clone())),
                    Some(mode.clone()),
                ),
                emitter,
            )
            .await;
            report::meta::update(|m| {
                m.stage_timings.pull_ms = Some(pull_started.elapsed().as_millis() as u64);
            });
            report::meta::flush();
            let code = pull_result;
            emitter.event(&IdeEvent::Completed(CompletedEvent {
                job_id: Some(job_id),
                job_status: TerminalJobStatus::Succeeded,
                exit_code: code.as_i32() as i64,
                duration_ms: build_started.elapsed().as_millis() as u64,
            }));
            code.pipe(Ok)
        }
        BuildSnapshotStatus::Failed | BuildSnapshotStatus::Expired => {
            tracing::warn!(outcome = "failed", job_id = %job_id, "远端构建最终判定：失败");
            eprintln!("✕ 远端构建失败");
            // 🔴 「失败」两个字不是一个可行动的信息。2026-09-04 之前这里就这一行，而同一份
            // 数据在 `--output json` 里齐全（errorCode/runnerPhase/error 原文）——**机器面比
            // 人面看得多**，用户只能去猜是该重跑、还是该改配置、还是该找运维。
            // 与 `forge inspect` 共用 `failure::describe`（§67）：同一个 errorCode 在两条路径上
            // 长出三种说法，就又回到 §㉞ 那个老问题。
            // ⚠️ 走 stderr 与 `✕` 那行同侧：失败原因和失败判定必须整体出现，不许一半在
            // stdout 一半在 stderr（重定向 stdout 去解析的人会只拿到判定、丢掉原因，
            // 而这正是"下一次动作做错"的那个形状）。
            for line in super::failure::describe(&terminal.status, &terminal.failure) {
                eprintln!("{line}");
            }
            emitter.event(&IdeEvent::Completed(CompletedEvent {
                job_id: Some(job_id),
                job_status: match terminal.status {
                    BuildSnapshotStatus::Expired => TerminalJobStatus::Expired,
                    _ => TerminalJobStatus::Failed,
                },
                exit_code: ExitCode::RemoteFailure.as_i32() as i64,
                duration_ms: build_started.elapsed().as_millis() as u64,
            }));
            Ok(ExitCode::RemoteFailure)
        }
        BuildSnapshotStatus::Canceled => {
            // 这里观测到的是远端终态，不代表当前进程收到用户 Ctrl+C。把它伪装成 130 会让
            // CI 把管理员/其他终端的取消误判为本进程主动中断；阶段 1 统一按远端非成功返回 1。
            tracing::warn!(outcome = "canceled", job_id = %job_id, "远端构建最终判定：已取消（非本进程发起）");
            // 「谁取消的」在协议里是有的（canceledByKind/canceledBy），原来被丢掉了：
            // 跨机器取消时用户只看到"已取消"，会以为是自己的 Ctrl+C 或超时，然后去查错方向。
            match &terminal.canceled_by {
                Some((kind, by)) => eprintln!("✕ 构建已取消（由 {kind} 发起：{by}）"),
                None => eprintln!("✕ 构建已取消"),
            }
            emitter.event(&IdeEvent::Completed(CompletedEvent {
                job_id: Some(job_id),
                job_status: TerminalJobStatus::Canceled,
                exit_code: ExitCode::RemoteFailure.as_i32() as i64,
                duration_ms: build_started.elapsed().as_millis() as u64,
            }));
            Ok(ExitCode::RemoteFailure)
        }
        other => Err(anyhow!("等待结束时得到非终态 {other:?}")),
    }
}

/// 放弃一个已创建的远端 job：主动请求 manager 取消它，释放它占着的 runner 槽位，并把
/// job_id + 后续可执行的命令原样告诉用户——不管取消本身成不成功。
///
/// 【为什么需要这个】2026-09-09 三次生产复现证实：`forge run` 在 job 创建之后、构建真正
/// 开始跑之前（排队 / 拿同步租约 / 同步 / reserve / ready 这几步）本地放弃（Ctrl+C、超时、
/// 网络/磁盘错误……），job 在 manager 侧已经存在且可能已经 lease 给了某台 runner——但本地
/// 进程一退出，这个 job 就变成一个**用户完全看不见**的孤儿，只能靠 60s 租约到期
/// （`LEASE_MS`）自愈，期间白占一个 runner 槽位、还会污染 workspace 队列位次
/// （`manager/src/lib/queue.ts` 按 `ACTIVE_JOB_STATUSES` 数活跃 job，不知道本地进程死没死）。
///
/// 【调用时机】必须是这个函数所在的 `execute`/`execute_resolved` 里，job_id 已经拿到之后、
/// `run_sync_reserve_then_ready`（即 `POST /v1/builds/{id}/ready`）成功返回 `Success` 之前的
/// 任何一条给"放弃"路径——具体是：`WorkspaceState::save` 落盘失败、排队等待被 Ctrl+C/超时/
/// 查询失败中断、拿同步租约被拒/请求失败、同步期间租约失效、`run_sync_reserve_then_ready`（含
/// sync/reserve/ready 各段）返回的任何非 Success 结果或 Err、以及 `leased` 响应本身缺 `runner`
/// 字段这种防御性异常（生产 manager 的 zod 校验会拦住这种形状，但既然目标是"所有放弃
/// 路径"就不留这一个缺口）。**唯一的例外是 `--detach`**——那是用户明确要求"继续跑，我自己
/// attach"，那条分支在这个函数存在之前就已经 `return`（docs/client/11 Q2/Q3），不会走到
/// 任何一个上述给-up 点。
///
/// 🔴 **这条边界的真实理由是"job 尚未成功提交 `POST /ready` 转入调度队列"，不是"job 转没转成 running"**
/// （2026-09-09 复核更正：这里原来写的是后者，是个假前提——`wait_and_stream_logs` 内部有自己的轮询循环，
/// 进这个函数远不等于 job 已经在 running，见该函数 `snapshot.status` 的判断）。真实情况是：
/// `LeaseKeepalive` 只覆盖 `sync + renew + reserve`（含 `transport.shutdown()`）阶段，在 `POST /ready`
/// 之前即已显式停止；一旦 `POST /ready` 成功返回 `Success`，job 从此转入 manager 自己的调度队列
/// （ready/queued，随后可能是 assigned/running），**不再需要客户端存在**才能继续存活。⇒ 这条边界本身
/// 只回答了"过早放弃会不会导致 job 被动租约到期"，**不回答"job 已经 ready/queued/running 之后，
/// 用户 Ctrl+C 要不要主动取消它"——那是另一个产品问题**，批次三（2026-09-09）已经给出答案并落地：
/// `POST /ready` 成功之后（即 `wait_and_stream_logs` 内部）收到 Ctrl+C **不调用这个函数**，只停止
/// 本地观察，见 `WaitAndStreamOutcome::UserStoppedWatching` 与 `print_stopped_watching_notice`。
///
/// 【取消失败时怎么办】不 panic、不静默吞掉——打印失败原因 + job_id + 手动 `forge cancel`
/// 兜底命令。取消请求本身可能因为 job 已经是终态（比如租约刚好在这之前就自然过期）而被拒，
/// 这不算这个函数的失败，只是没有额外收益；无论如何用户都会看到 job_id，不会两手空空。
pub(crate) async fn abandon_job(manager: &ManagerClient, token: &str, job_id: &str) {
    match manager.cancel_build(token, job_id).await {
        Ok(Ok(_)) => {
            eprintln!("○ 已放弃 job {job_id}：已请求远端取消，释放 runner 槽位");
        }
        Ok(Err(rejected)) => {
            tracing::warn!(job_id = %job_id, reason = %rejected, "放弃 job 时取消请求被拒绝");
            eprintln!(
                "⚠ job {job_id} 未能自动取消（{rejected}）——如果它仍占用 runner，请手动执行: forge cancel {job_id}"
            );
        }
        Err(err) => {
            tracing::warn!(job_id = %job_id, error = %err, "放弃 job 时取消请求失败（网络/基础设施）");
            eprintln!(
                "⚠ job {job_id} 取消请求发送失败（{err:#}）——如果它仍占用 runner，请手动执行: forge cancel {job_id}"
            );
        }
    }
}

/// 幂等续租（`PUT /v1/builds/{id}/lease`）遇到瞬时传输/5xx 错误时的短退避档位（共最多 3 次尝试）。
const RENEW_LEASE_RETRY_BACKOFFS: &[Duration] = &[
    Duration::from_millis(300),
    Duration::from_millis(1000),
];

/// 对幂等 `manager.renew_lease` 的外层瞬时错误（网络抖动 / 502 / 5xx）做短退避重试；
/// `Ok(Ok(_))` 成功与 `Ok(Err(rejected))` 确定性 4xx 拒绝均立刻返回，绝不重试。
async fn renew_lease_with_retry(
    manager: &ManagerClient,
    token: &str,
    job_id: &str,
    backoffs: &[Duration],
) -> Result<Result<forge_proto::generated::put_lease_response::PutLeaseResponse, Rejected>> {
    for attempt in 0..=backoffs.len() {
        match manager.renew_lease(token, job_id).await {
            Ok(outcome) => return Ok(outcome),
            Err(err) => {
                if attempt < backoffs.len() {
                    let delay = backoffs[attempt];
                    tracing::warn!(
                        stage = "lease",
                        job_id = %job_id,
                        attempt = attempt + 1,
                        max_attempts = backoffs.len() + 1,
                        delay_ms = delay.as_millis() as u64,
                        error = %format!("{err:#}"),
                        "续租遇到瞬时错误，短暂退避后重试"
                    );
                    tokio::time::sleep(delay).await;
                } else {
                    return Err(err);
                }
            }
        }
    }
    unreachable!("loop always returns on attempt == backoffs.len()")
}

/// sync 期间 capability 过期自动重建 Iroh session 的最大重开次数（`run.rs` 与 `attach.rs` 共用）。
pub(crate) const MAX_SYNC_REOPENS: u32 = 3;

/// sync 期间续租保活间隔——job 租约 TTL 是 60s（manager `LEASE_MS`），取 30s 留一半余量。
pub(crate) const LEASE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);

/// 实际生效的续租保活间隔：生产固定为 `LEASE_KEEPALIVE_INTERVAL`（30s）；单测可通过
/// `lease_keepalive_test_support` 覆盖为毫秒级间隔，以确定性复现高频续租与竞态窗口。
pub(crate) fn effective_lease_keepalive_interval() -> Duration {
    #[cfg(test)]
    if let Some(interval) = lease_keepalive_test_support::interval_override() {
        return interval;
    }
    LEASE_KEEPALIVE_INTERVAL
}

/// sync 期间周期性续租：10GiB 级 git bundle 的流式传输可能长达 ~20 分钟，远超 60s 租约 TTL，
/// 单次续租（sync 前/后各一次）盖不住。`renew_lease`（`PUT /v1/builds/{id}/lease`）是纯 HTTP
/// 控制面、跟 Iroh 数据面互不阻塞，起一个后台任务每 `interval` 续一次，只覆盖 `sync + renew +
/// reserve`（含 `transport.shutdown()`）阶段，绝不覆盖 `POST /v1/builds/{id}/ready`——因为
/// `POST /ready` 会把 job 推到 `queued`，之后续租会撞 `WRONG_STATE` 触发误杀。
///
/// 续租被拒（LEASE_EXPIRED / JOB_NOT_FOUND / WRONG_STATE / 其它业务拒绝）时，置 `dead_rx` 为
/// `Some(Rejected)`（保留完整 `code`/`message`/`retryable`，供主流程统一经 `exit_code_for_rejected`
/// 与 `rejected_error_event` 映射退出码并发射终态 `IdeEvent::Error`）让主流程 fail-fast 打断传输；
/// 网络/5xx 瞬时错误只 log、继续下一轮（60s 后租约自然过期、下一轮成功续租会变成拒绝 → 同样走 fail-fast）。
pub(crate) struct LeaseKeepalive {
    handle: tokio::task::JoinHandle<()>,
    /// 「租约已死」信号：`None` = 存活，`Some(Rejected)` = 续租被拒、job 已不可续租。
    pub(crate) dead_rx: tokio::sync::watch::Receiver<Option<Rejected>>,
}

impl LeaseKeepalive {
    pub(crate) fn spawn(manager: ManagerClient, device_token: String, job_id: String, interval: Duration) -> Self {
        let (dead_tx, dead_rx) = tokio::sync::watch::channel(None);
        let handle = tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                match manager.renew_lease(&device_token, &job_id).await {
                    Ok(Ok(_)) => {}
                    Ok(Err(rejected)) => {
                        tracing::warn!(job_id = %job_id, %rejected, "同步期续租被拒，租约已失效");
                        let _ = dead_tx.send(Some(rejected));
                        break;
                    }
                    Err(err) => {
                        tracing::warn!(job_id = %job_id, error = %err, "同步期续租请求失败（网络，视为瞬时）");
                    }
                }
            }
        });
        Self { handle, dead_rx }
    }

    /// 显式中止并等待后台续租任务彻底退出。
    ///
    /// 相比仅依赖 `Drop::drop` 的非阻塞 `abort()`，本方法额外 `await` 任务退出，确保在随后的
    /// `POST /v1/builds/{id}/ready` 发出前，任何在途的 `renew_lease` future 都已被 runtime 回收，
    /// 不会在 `POST /ready` 期间再产生后台 `PUT /lease` 并发。
    pub(crate) async fn stop(mut self) {
        self.handle.abort();
        let _ = (&mut self.handle).await;
    }
}

impl Drop for LeaseKeepalive {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// 仅测试用：为真实 `execute()` / `attach::resume()` 注入高频 `LeaseKeepalive` 间隔与慢
/// `SelectedTransport::shutdown()` 延迟，用于在完整生产编排链路上确定性复现竞态窗口 A/B。
/// 与 `ctrl_c_test_support` / `await_point_test_support` 同一线程本地手法，生产构建编译期裁剪。
#[cfg(test)]
pub(crate) mod lease_keepalive_test_support {
    use std::cell::Cell;
    use std::time::Duration;

    thread_local! {
        static INTERVAL_OVERRIDE: Cell<Option<Duration>> = const { Cell::new(None) };
        static TRANSPORT_SHUTDOWN_DELAY: Cell<Option<Duration>> = const { Cell::new(None) };
    }

    pub(crate) fn interval_override() -> Option<Duration> {
        INTERVAL_OVERRIDE.with(|c| c.get())
    }

    pub(crate) fn transport_shutdown_delay() -> Option<Duration> {
        TRANSPORT_SHUTDOWN_DELAY.with(|c| c.get())
    }

    enum Slot {
        Interval,
        ShutdownDelay,
    }

    pub(crate) struct OverrideGuard {
        slot: Slot,
    }

    impl Drop for OverrideGuard {
        fn drop(&mut self) {
            match self.slot {
                Slot::Interval => INTERVAL_OVERRIDE.with(|c| c.set(None)),
                Slot::ShutdownDelay => TRANSPORT_SHUTDOWN_DELAY.with(|c| c.set(None)),
            }
        }
    }

    pub(crate) fn install_interval_override(interval: Duration) -> OverrideGuard {
        INTERVAL_OVERRIDE.with(|c| c.set(Some(interval)));
        OverrideGuard { slot: Slot::Interval }
    }

    pub(crate) fn install_transport_shutdown_delay(delay: Duration) -> OverrideGuard {
        TRANSPORT_SHUTDOWN_DELAY.with(|c| c.set(Some(delay)));
        OverrideGuard { slot: Slot::ShutdownDelay }
    }
}

/// 批次三（2026-09-09）：覆盖 `execute_resolved` **从并发门禁通过之后到函数结束全程**
/// 的 Ctrl+C 消费者——不是又一个局部 `select!` 分支。
///
/// 🔴 **起点从"job_secret 拿到之后"提前到"并发门禁通过之后"**（工程级 `client.before`
/// 钩子接入时）：那个钩子在门禁通过、提交 job 给 manager
/// 之前执行，可能跑得比较久（工程自定 `timeout_secs`）——如果这个类型仍然在
/// job_secret 之后才创建，钩子执行期间就没有任何东西消费 `tokio::signal::ctrl_c()`，
/// 只能走 OS 默认终止（直接杀进程，钩子的子进程可能变成孤儿）。提前创建、把 token
/// 传给钩子共用，覆盖窗口因此从"job 已经存在"扩大到"即将开始做任何有副作用的本地/
/// 远端动作之前"。
///
/// 🔴 **为什么局部注册不行（这正是 2026-09-09 三组真机实测抓到的缺陷）**：
/// `tokio::signal::ctrl_c()` 第一次被 poll 到时，会用 `sigaction` 把 `SIGINT` 的 OS 层处置
/// 从"默认终止进程"永久替换成"转发进 tokio 内部的信号分发通道"，**这个替换在对应的
/// `Signal`/future 被 drop 之后不会恢复**。如果每个阶段各自 `let ctrl_c = ctrl_c(); select!
/// { _ = ctrl_c => ... }`（改动前 `wait_for_runner` 就是这么写的），函数一返回这个局部
/// future 就被 drop——disposition 已经不是"默认终止"了，但也没有任何东西在读内部通道，
/// 后续同一进程内到达的 SIGINT 会被静默吞掉：不响应，也不会退回默认终止（实测：排队
/// 阶段一过，之后的阶段发 SIGINT，2 秒仍不返回；不经过排队的同一进程发 SIGINT 能被
/// 默认终止——差异只在"此前有没有已经局部注册过一次消费者"）。
///
/// 修法跟 `cli/pull.rs::run_client_after_hook` 已经踩过同一个坑、已经修好的形态一致
/// （§67：已经做对的那一处是现成参照，照它抄）：**只注册一次、用一个长期存活的后台任务
/// 持续消费，通过 `CancellationToken` 广播给所有需要响应的地方**——`wait_for_runner`、
/// 排队之后的 `renew_lease`、sync+reserve+ready 那个大 `select!`、`wait_and_stream_logs`
/// 内部两个轮询循环与两处 `with_selected_transport` 调用，全部改成 `select!` 一个共享的
/// `cancel.cancelled()` 分支，不是各自重新注册一遍 `ctrl_c()`。
///
/// 【生命周期】跟同文件 `LeaseKeepalive` 同一个 RAII 手法：`spawn` 时同步起后台任务
/// （`tokio::spawn` 本身立即把 future 交给运行时，首次 `.await` 到 `tokio::signal::
/// ctrl_c()` 会在任务第一次被调度时就完成注册，早于任何一条给-up/等待路径开始等待）；
/// `Drop` 时 `abort()`。作用域覆盖 `execute_resolved` 里并发门禁通过之后的全部代码——
/// **含** `--detach` 分支（`--detach` 现在晚于这个类型创建才 `return`，跟提前版本
/// 之前"分支在这个类型存在之前就已经 return"的说法相反）：那条 `return` 之后
/// `ctrl_c` 照样按 RAII 在函数退出时被 drop、`abort()`，不需要手写清理，多存在的这一小段
/// 时间不产生任何副作用。只消费"第一次"信号：`cancel` 是一次性标记，用户连按几次
/// Ctrl+C 时，第二次及以后没有新的行为要触发（进程已经在收尾：打印提示/发起取消）。
// `pub(crate)`：`cli/attach.rs` 的 `resume()` 复用同一个类型——`forge attach` 面对的是
// 同一族"局部注册会导致后续 SIGINT 被吞掉"的问题（它自己 `wait_for_assignment` 原来的
// 局部 `ctrl_c()` 就是同一个反模式），没有理由发明第二个长期消费者实现。
pub(crate) struct CtrlCWatch {
    cancel: tokio_util::sync::CancellationToken,
    handle: tokio::task::JoinHandle<()>,
}

impl CtrlCWatch {
    pub(crate) fn spawn() -> Self {
        // 测试注入（`#[cfg(test)]` 专用，见 `ctrl_c_test_support`）：`execute_resolved`/
        // `attach::resume` 内部创建的 `CtrlCWatch` 用测试自己驱动的 token，不真的注册
        // `tokio::signal::ctrl_c()`——覆盖只在 `wait_for_runner`/`wait_and_stream_logs`
        // 这两个已经显式接受 `&CancellationToken` 参数的函数内部够不到的阶段（预同步
        // `renew_lease`、sync+reserve+ready 那个大 `select!`，两处都在 `execute_resolved`
        // 内部、没有独立暴露 token 参数）。理由跟这两个函数为什么不发真实信号一致：
        // 真实 SIGINT 是进程级的，在共享 790+ 测试的同一个测试二进制里发送会波及其它
        // 并发跑着、也可能持有自己的 `CtrlCWatch` 的用例。
        #[cfg(test)]
        if let Some(cancel) = ctrl_c_test_support::cancel_override() {
            // 占位 handle：真实分支的 handle 对应"消费 ctrl_c() 的后台任务"；这里 token
            // 由测试自己的另一个任务驱动 `.cancel()`，不需要真的监听信号，但 `Drop` 仍然
            // 要有个 handle 可以 `abort()`——用一个永不完成的 future 占位，drop 时直接
            // 被取消掉，不产生任何副作用。
            return Self { cancel, handle: tokio::spawn(std::future::pending()) };
        }
        let cancel = tokio_util::sync::CancellationToken::new();
        let handle = {
            let cancel = cancel.clone();
            tokio::spawn(async move {
                if tokio::signal::ctrl_c().await.is_ok() {
                    cancel.cancel();
                }
            })
        };
        Self { cancel, handle }
    }

    /// 克隆一份 token 给调用点用——`CancellationToken` 内部是 `Arc`，克隆廉价，多处
    /// 各自持有一份不影响它们观察的是同一个"取消"事件。
    pub(crate) fn token(&self) -> tokio_util::sync::CancellationToken {
        self.cancel.clone()
    }
}

impl Drop for CtrlCWatch {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// `CtrlCWatch::spawn()` 的测试注入点——跟 `ide/file_sink.rs::test_support` 的线程本地
/// override 同一手法、同一理由：`tokio::test` 默认 current_thread 调度器，一个异步测试
/// 的全部 `.await`（含它 `tokio::spawn` 出去的子任务）都在同一 OS 线程上跑，线程本地
/// 天然只对当前这一个测试可见，不会串扰并行跑的其它测试。
///
/// 【为什么需要这个】`wait_for_runner`/`wait_and_stream_logs` 已经显式接受
/// `&CancellationToken` 参数，可以直接构造 token 测试；但 `execute_resolved` 内部还有
/// 两处 `cancel.cancelled()` 分支（预同步 `renew_lease`、sync+reserve+ready 那个大
/// `select!`）没有独立暴露的入口——不改 `execute()`/`execute_resolved()` 的公开签名
/// （那会牵动全文件十几个既有调用点），改成让它们创建的 `CtrlCWatch` 在测试时可以
/// 换成一个测试自己驱动的 token。
#[cfg(test)]
mod ctrl_c_test_support {
    use std::cell::RefCell;

    thread_local! {
        static CANCEL_OVERRIDE: RefCell<Option<tokio_util::sync::CancellationToken>> = const { RefCell::new(None) };
    }

    pub(crate) fn cancel_override() -> Option<tokio_util::sync::CancellationToken> {
        CANCEL_OVERRIDE.with(|c| c.borrow().clone())
    }

    /// RAII：drop 时摘掉本线程的 override，避免同一线程被复用时残留上一个测试的 token。
    pub(crate) struct CancelOverrideGuard;
    impl Drop for CancelOverrideGuard {
        fn drop(&mut self) {
            CANCEL_OVERRIDE.with(|c| *c.borrow_mut() = None);
        }
    }

    pub(crate) fn install_cancel_override(token: tokio_util::sync::CancellationToken) -> CancelOverrideGuard {
        CANCEL_OVERRIDE.with(|c| *c.borrow_mut() = Some(token));
        CancelOverrideGuard
    }
}

/// 仅测试用：给几个"耗时不受这个函数自己控制"的调用点（本机 daemon 交互、本地 git
/// 子进程）注入一段可控延迟——不这么做，"cancel 能不能在这个 await 点生效"这条测试
/// 要么因为真实耗时太短而根本撞不上取消窗口（假绿：调用已经正常返回，select 走的是
/// 非取消分支，不是因为取消真的生效；`local_git_snapshot` 这类窗口通常只有几毫秒，
/// mutation 实测证实过——见 `local_git_snapshot_testable` 旁的注释），要么因为耗时
/// 不确定在不同机器上时而通过时而超时（假红，`print_link_after_submit` 这类实测过
/// ~2ms 到 ~4s 两个数量级都可能发生，取决于这台机器当时有没有别的 forge 进程起过
/// daemon）。跟 `network::select::HttpWorkspaceSyncTestOverride` 同一手法：`#[cfg(test)]`
/// 专用 thread-local 覆盖，生产路径不含这段代码（`#[cfg(test)]` 整体编译期裁剪掉），
/// 不影响真实行为。**三个调用点各自独立的 slot**（不是共用一个）：同一条测试如果只想
/// 精确延迟其中一个调用点、让其它调用点保持真实的快速返回，共用一个 slot 会连带延迟
/// 不该延迟的那个，反而让测试测不准是"取消卡在哪一步"。
#[cfg(test)]
mod await_point_test_support {
    use std::cell::Cell;
    use std::time::Duration;

    thread_local! {
        static GIT_SNAPSHOT_DELAY: Cell<Option<Duration>> = const { Cell::new(None) };
        static UI_LINK_DELAY: Cell<Option<Duration>> = const { Cell::new(None) };
    }

    pub(crate) fn install_git_snapshot_delay(delay: Duration) -> DelayOverrideGuard {
        GIT_SNAPSHOT_DELAY.with(|c| c.set(Some(delay)));
        DelayOverrideGuard { slot: Slot::GitSnapshot }
    }

    pub(crate) fn git_snapshot_delay() -> Option<Duration> {
        GIT_SNAPSHOT_DELAY.with(|c| c.get())
    }

    pub(crate) fn install_ui_link_delay(delay: Duration) -> DelayOverrideGuard {
        UI_LINK_DELAY.with(|c| c.set(Some(delay)));
        DelayOverrideGuard { slot: Slot::UiLink }
    }

    pub(crate) fn ui_link_delay() -> Option<Duration> {
        UI_LINK_DELAY.with(|c| c.get())
    }

    enum Slot {
        GitSnapshot,
        UiLink,
    }

    /// RAII：drop 时摘掉本线程对应 slot 的 override，避免同一线程被复用时残留上一个
    /// 测试的延迟。
    pub(crate) struct DelayOverrideGuard {
        slot: Slot,
    }
    impl Drop for DelayOverrideGuard {
        fn drop(&mut self) {
            match self.slot {
                Slot::GitSnapshot => GIT_SNAPSHOT_DELAY.with(|c| c.set(None)),
                Slot::UiLink => UI_LINK_DELAY.with(|c| c.set(None)),
            }
        }
    }
}

/// `execute_resolved` 唯一调用点——采集本地 git 状态。测试覆盖包一层可控延迟（默认真实
/// 耗时只有几毫秒，不这么做的话 mutation 测不出"取消到底有没有真的作用在这一步"，
/// 因为下游 `submit_build` 那个既有取消点会顶替上去——见调用点旁的 mutation 记录）；
/// 生产路径 `#[cfg(test)]` 分支整体不存在。
async fn local_git_snapshot_testable(root: &Path) -> LocalGitSnapshot {
    #[cfg(test)]
    if let Some(delay) = await_point_test_support::git_snapshot_delay() {
        tokio::time::sleep(delay).await;
    }
    local_git_snapshot(root).await
}

/// 官方 Claude Code CHANGELOG：mods 引入于 2.1.287，pane/band 绘制修复到 2.1.290。
/// 只有可确认支持 band 的 Claude 会话才省略重复链接；解析失败保持旧输出，不探测插件状态。
const MOD_MIN_CC_VERSION: semver::Version = semver::Version::new(2, 1, 290);

fn mod_session_has_build_link(claude_code_present: bool, exec_path: Option<&std::ffi::OsStr>) -> bool {
    if !claude_code_present {
        return false;
    }
    exec_path
        .and_then(|path| Path::new(path).file_name())
        .and_then(|version| version.to_str())
        .and_then(|version| semver::Version::parse(version).ok())
        .is_some_and(|version| version >= MOD_MIN_CC_VERSION)
}

fn should_suppress_ui_link() -> bool {
    let exec_path = std::env::var_os("CLAUDE_CODE_EXECPATH");
    mod_session_has_build_link(std::env::var_os("CLAUDECODE").is_some(), exec_path.as_deref())
}

/// `execute_resolved` 唯一调用点——job 已提交成功、**第一时间**解析观察台链接，按版本决定是否打印。
/// （解析的 best-effort 纪律见 `super::ui::print_link_after_submit` 文档）。测试覆盖包一层可控延迟，生产路径
/// `#[cfg(test)]` 分支整体不存在。
async fn print_link_after_submit_testable(job_id: &str) -> Option<(u16, String)> {
    #[cfg(test)]
    if let Some(delay) = await_point_test_support::ui_link_delay() {
        tokio::time::sleep(delay).await;
    }
    // 只省略重复打印，不省略解析：--open 仍需同一份 port/link 做浏览器与手机引导。
    if should_suppress_ui_link() {
        super::ui::resolve_link_after_submit(job_id).await
    } else {
        super::ui::print_link_after_submit(job_id).await
    }
}

/// 同上，`--detach` 分支专用的那一半（`resolve_link_after_submit`）。
async fn resolve_link_after_submit_testable(job_id: &str) -> Option<(u16, String)> {
    #[cfg(test)]
    if let Some(delay) = await_point_test_support::ui_link_delay() {
        tokio::time::sleep(delay).await;
    }
    super::ui::resolve_link_after_submit(job_id).await
}

/// 阶段 1（`sync_and_reserve`）完成 sync + 续租 + reserve 后，交由阶段 2（`POST /ready`）
/// 上报就绪并统一收敛事件所需的全部上下文。
#[derive(Debug)]
pub(crate) struct ReservedSync {
    pub(crate) sync_event: SyncCompletedEvent,
    pub(crate) materialization: crate::sync::MaterializationReport,
    pub(crate) ready_request: PostReadyRequest,
    pub(crate) mode_label: String,
    pub(crate) files: u64,
    pub(crate) bytes: u64,
    pub(crate) sync_elapsed: Duration,
    pub(crate) breakdown: crate::sync::orchestrate::SyncStageBreakdown,
    pub(crate) reserve_ready_started: std::time::Instant,
}

/// 阶段 1（受 `LeaseKeepalive` 与 `transport` 生命周期保护的 `sync + renew + reserve`）的结果：
/// - `Reserved`：数据面同步与版本冻结均已完成，待关闭 transport 并彻底停止 `LeaseKeepalive` 后，
///   再由外层发控制面 `POST /v1/builds/{id}/ready`；
/// - `Rejected`：sync / 同步后续租 / transport 建立阶段发生确定性拒绝或需结构化上报的早退，
///   不进入 `POST /ready`。
#[derive(Debug)]
pub(crate) enum SyncAndReserveOutcome {
    Reserved(ReservedSync),
    Rejected {
        sync_event: Option<SyncCompletedEvent>,
        materialization: Option<crate::sync::MaterializationReport>,
        error: Option<ErrorEvent>,
        code: ExitCode,
    },
}

/// 在 capability reopen 与 `POST /ready` 完整收敛后统一发出本次同步阶段的 IDE 事件。
/// 顺序严格固定为：物化 Warning → SyncCompleted（若有）→ 业务 ErrorEvent（若有，终态必在最后），
/// 避免任一事件在 attempt 闭包内提前发出后随重开重复出现，且防止机器面流在终态 `error` 后
/// 继续产出非终态 `sync_completed`。
pub(crate) fn emit_sync_stage_events(
    emitter: Emitter,
    job_id: &str,
    sync_event: Option<SyncCompletedEvent>,
    materialization: Option<crate::sync::MaterializationReport>,
    sync_error: Option<ErrorEvent>,
) {
    if let Some(report) = materialization {
        emit_materialization_report(emitter, Some(job_id), &report, false);
    }
    if let Some(event) = sync_event {
        emitter.event(&IdeEvent::SyncCompleted(event));
    }
    if let Some(error) = sync_error {
        emitter.event(&IdeEvent::Error(error));
    }
}

/// 统一编排「阶段 1：LeaseKeepalive 保护下的 sync+renew+reserve（含 transport 关闭）」
/// →「显式停止并等待 LeaseKeepalive 彻底退出」
/// →「阶段 2：POST /v1/builds/{id}/ready 与统一事件收口」。
///
/// `run.rs`（`with_capability_reopen`）与 `attach.rs`（`with_selected_transport`）共用本函数，
/// 结构性消除两类竞态窗口：
/// - 窗口 A：`POST /ready` 在途期间 `LeaseKeepalive` 仍发 `PUT /lease`，撞 manager `queued` 态
///   返回 `WRONG_STATE` 触发 `dead_rx` 误杀；
/// - 窗口 B：`transport.shutdown().await` 期间若 `POST /ready` 已发出，后台 `PUT /lease` 同样会
///   收到 `WRONG_STATE` 并在关闭收尾期打断主流程。
///
/// 拆分后：
/// 1. 阶段 1（含 `transport.shutdown().await`）期间 `POST /ready` 尚未发出，job 仍处于
///    `leased`/`syncing`，`LeaseKeepalive` 续租合法，若租约真实过期仍能经 `dead_rx` fail-fast；
/// 2. 阶段 1 结束后先调用 `lease_keepalive.stop().await` 彻底停止后台续租任务，再发 `POST /ready`，
///    确保 `POST /ready` 期间不再有任何后台 `PUT /lease` 并发；
/// 3. 若租约在 reserve → ready 间隙真实过期，`POST /ready` 直接从 manager 收到 `410 LEASE_EXPIRED`
///    并走既有拒绝出口；
/// 4. 若调用方传入 `cancel`（`run.rs`），`POST /ready` 发出前与在途期间收到取消均返回
///    `ExitCode::Canceled`（外层据此 `abandon_job`）；一旦 `POST /ready` 成功返回 `ExitCode::Success`，
///    外层不再误取消已入队的 job。
pub(crate) async fn run_sync_reserve_then_ready<SyncStage>(
    emitter: Emitter,
    manager: &ManagerClient,
    token: &str,
    job_id: &str,
    keepalive_interval: Duration,
    cancel: Option<&tokio_util::sync::CancellationToken>,
    sync_and_reserve_stage: SyncStage,
) -> Result<ExitCode>
where
    SyncStage: Future<Output = Result<SyncAndReserveOutcome>>,
{
    let mut lease_keepalive = LeaseKeepalive::spawn(
        manager.clone(),
        token.to_string(),
        job_id.to_string(),
        keepalive_interval,
    );

    // 阶段 1：受 LeaseKeepalive（及可选 CtrlCWatch）保护的 sync + renew + reserve + transport.shutdown()。
    let stage_result = tokio::select! {
        result = sync_and_reserve_stage => Ok(result),
        _ = lease_keepalive.dead_rx.changed() => {
            let rejected = lease_keepalive.dead_rx.borrow().clone();
            match rejected {
                Some(rejected) => {
                    tracing::warn!(stage = "lease", job_id = %job_id, reason = %rejected, "同步期间租约失效，传输中止");
                    eprintln!("✕ 同步期间租约失效，传输中止: {rejected}");
                    let code = super::exit_codes::exit_code_for_rejected(&rejected);
                    emitter.event(&IdeEvent::Error(rejected_error_event(Some(job_id), "lease", &rejected, code)));
                    Err(code)
                }
                None => {
                    let reason = "未知原因";
                    tracing::warn!(stage = "lease", job_id = %job_id, reason, "同步期间租约失效，传输中止");
                    eprintln!("✕ 同步期间租约失效，传输中止: {reason}");
                    emitter.event(&IdeEvent::Error(local_error_event(
                        Some(job_id),
                        "lease",
                        "LEASE_KEEPALIVE_STOPPED",
                        "同步期间租约保活异常中断",
                        ExitCode::Infra,
                    )));
                    Err(ExitCode::Infra)
                }
            }
        }
        _ = async {
            match cancel {
                Some(c) => c.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        } => {
            eprintln!("⏸ 收到 Ctrl+C，job {job_id} 正在放弃");
            Err(ExitCode::Canceled)
        }
    };

    // 显式停止并等待后台续租任务彻底退出——必须位于 `POST /ready` 之前。
    lease_keepalive.stop().await;

    let stage_outcome = match stage_result {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(err)) => {
            if let Some(report) = materialization_report_from_sync_error(&err) {
                emit_materialization_report(emitter, Some(job_id), &report, true);
            }
            return Err(err);
        }
        Err(early_exit) => return Ok(early_exit),
    };

    let reserved = match stage_outcome {
        SyncAndReserveOutcome::Reserved(reserved) => reserved,
        SyncAndReserveOutcome::Rejected {
            sync_event,
            materialization,
            error,
            code,
        } => {
            emit_sync_stage_events(emitter, job_id, sync_event, materialization, error);
            return Ok(code);
        }
    };

    // 阶段 2：控制面 `POST /v1/builds/{id}/ready`（已完全脱离 LeaseKeepalive 与 transport）。
    // 使用 `biased;` 确保若在阶段 1 收尾与阶段 2 之间 cancel 已置位，直接放弃而不发 `POST /ready`。
    let ready_call = manager.ready(token, job_id, reserved.ready_request);
    let ready_outcome = match cancel {
        Some(c) => {
            tokio::select! {
                biased;
                _ = c.cancelled() => {
                    eprintln!("⏸ 收到 Ctrl+C，job {job_id} 正在放弃");
                    return Ok(ExitCode::Canceled);
                }
                res = ready_call => res,
            }
        }
        None => ready_call.await,
    };

    let ready_result = match ready_outcome.context("上报构建就绪失败") {
        Ok(res) => res,
        Err(err) => {
            emit_materialization_report(emitter, Some(job_id), &reserved.materialization, true);
            return Err(err);
        }
    };

    let reserve_ready_ms = reserved.reserve_ready_started.elapsed().as_millis() as u64;
    tracing::info!(
        job_id = %job_id,
        mode = %reserved.mode_label,
        files = reserved.files,
        bytes = reserved.bytes,
        sync_total_ms = reserved.sync_elapsed.as_millis() as u64,
        init_ms = reserved.breakdown.init_ms,
        git_resolve_ms = reserved.breakdown.git_resolve_ms,
        git_sync_ms = reserved.breakdown.git_sync_ms,
        local_scan_ms = reserved.breakdown.local_scan_ms,
        remote_manifest_ms = reserved.breakdown.remote_manifest_ms,
        diff_ms = reserved.breakdown.diff_ms,
        changeset_build_ms = reserved.breakdown.changeset_build_ms,
        upload_ms = reserved.breakdown.upload_ms,
        reserve_ready_ms,
        "StageBreakdown sync_reserve_ready"
    );

    match ready_result {
        Ok(_) => {
            emit_sync_stage_events(
                emitter,
                job_id,
                Some(reserved.sync_event),
                Some(reserved.materialization),
                None,
            );
            Ok(ExitCode::Success)
        }
        Err(rejected) => {
            tracing::warn!(stage = "ready", job_id = %job_id, reason = %rejected, "上报构建就绪被拒绝");
            eprintln!("✕ 上报构建就绪被拒绝: {rejected}（job {job_id}）");
            let code = super::exit_codes::exit_code_for_rejected(&rejected);
            let error_event = rejected_error_event(Some(job_id), "ready", &rejected, code);
            emit_sync_stage_events(
                emitter,
                job_id,
                Some(reserved.sync_event),
                Some(reserved.materialization),
                Some(error_event),
            );
            Ok(code)
        }
    }
}

/// sync → 续租 → reserve（不含 `POST /ready`）。抽成独立函数，只包裹在 `LeaseKeepalive` 与
/// `with_capability_reopen` / `with_selected_transport` 的数据面生命周期内：
/// - 20min 级大 bundle 传输中途租约失效时，可由 `LeaseKeepalive` 的 `dead_rx` 立即中断 fail-fast；
/// - 撞上 runner 数据面 `CapabilityExpired` 时，由 `with_capability_reopen` 重建 session 重跑；
/// - 完成后只产出 `ReservedSync`，待离开 transport（完成 `transport.shutdown().await`）并彻底停止
///   `LeaseKeepalive` 之后，再由 [`run_sync_reserve_then_ready`] 发出 `POST /v1/builds/{id}/ready`。
///
/// 🔴 `sync_event` / `materialization` / `error` **均不在本函数内 `emitter.event()`**，只随返回值
/// 一路带出重开循环，由 [`run_sync_reserve_then_ready`] 在最终收敛后统一发一次，避免重开时重复通知。
#[cfg_attr(not(test), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn sync_and_reserve(
    emitter: Emitter,
    runner: &dyn RunnerTransport,
    root: &Path,
    project: &ProjectConfig,
    full_sync_threshold: f64,
    manager: &ManagerClient,
    token: &str,
    job_id: &str,
    job_secret: &str,
    syncing_status_emitted: &AtomicBool,
) -> Result<SyncAndReserveOutcome> {
    sync_and_reserve_with_context(
        emitter,
        runner,
        root,
        project,
        full_sync_threshold,
        manager,
        token,
        job_id,
        job_secret,
        syncing_status_emitted,
        SyncPluginContext::default(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn sync_and_reserve_with_context(
    emitter: Emitter,
    runner: &dyn RunnerTransport,
    root: &Path,
    project: &ProjectConfig,
    full_sync_threshold: f64,
    manager: &ManagerClient,
    token: &str,
    job_id: &str,
    job_secret: &str,
    syncing_status_emitted: &AtomicBool,
    plugin_ctx: SyncPluginContext<'_>,
) -> Result<SyncAndReserveOutcome> {
    // 计时覆盖整个 sync_inline（workspace-init/manifest/git 判定/changeset|full 传输全程），
    // 是 AI 排查"这次构建慢在哪"时唯一能定位到"同步阶段"边界的信号——它只看 stdout，
    // 之前这里只打 mode + 文件数，字节数/耗时/速度全部没有输出（见 team-lead 交代的背景）。
    let sync_started = std::time::Instant::now();
    if !syncing_status_emitted.swap(true, Ordering::SeqCst) {
        emitter.event(&IdeEvent::Status(StatusEvent {
            job_id: job_id.to_string(),
            job_status: JobStatus::Syncing,
            runner_phase: None,
            timestamp: now_millis(),
            error_code: None,
        }));
    }
    let meter = ByteMeter::new();
    let progress_reporter =
        crate::sync::progress::SyncProgressReporter::spawn(emitter, job_id.to_string(), meter.clone());
    let sync_result = sync_to_runner_with_context(
        runner,
        root,
        project,
        full_sync_threshold,
        Some(meter),
        plugin_ctx,
    )
    .await;
    drop(progress_reporter);
    let stats = match sync_result {
        Ok(stats) => stats,
        Err(SyncFailureWithReport { failure: SyncFailure::PlanFailed(message), materialization }) => {
            tracing::warn!(stage = "sync", job_id = %job_id, reason = %message, "同步前插件 sync.plan 规划失败");
            eprintln!("✕ 同步规划失败（sync.plan）: {message}");
            record_sync_failure(sync_started.elapsed(), "SYNC_PLAN_FAILED");
            let error_event = local_error_event(
                Some(job_id),
                "sync",
                "SYNC_PLAN_FAILED",
                &message,
                ExitCode::LocalActionFailed,
            );
            return Ok(SyncAndReserveOutcome::Rejected {
                sync_event: None,
                materialization: Some(materialization),
                error: Some(error_event),
                code: ExitCode::LocalActionFailed,
            });
        }
        Err(SyncFailureWithReport { failure: SyncFailure::AuditDenied(message), materialization }) => {
            tracing::warn!(stage = "sync", job_id = %job_id, reason = %message, "同步安全审计被插件拒绝");
            eprintln!("✕ {message}");
            record_sync_failure(sync_started.elapsed(), "SYNC_AUDIT_DENIED");
            let error_event = local_error_event(
                Some(job_id),
                "sync",
                "SYNC_AUDIT_DENIED",
                &message,
                ExitCode::LocalActionFailed,
            );
            return Ok(SyncAndReserveOutcome::Rejected {
                sync_event: None,
                materialization: Some(materialization),
                error: Some(error_event),
                code: ExitCode::LocalActionFailed,
            });
        }
        Err(SyncFailureWithReport { failure: SyncFailure::Rejected(rejected), materialization }) => {
            tracing::warn!(stage = "sync", job_id = %job_id, reason = %rejected, "同步被拒绝");
            eprintln!("✕ 同步被拒绝: {rejected}（job {job_id}）");
            // 默认映射表：WORKSPACE_RESERVED/LOCKED、NEED_OBJECTS 这类"占用竞态/等对象"
            // 暂时性码 → NotReady(4)，其余确定性 → Usage(2)。（ALREADY_RESERVED 走
            // reserve_with_backoff 内部重试，耗尽后才到这里。）
            let code = super::exit_codes::exit_code_for_rejected(&rejected);
            record_sync_failure(sync_started.elapsed(), rejected.code.as_deref().unwrap_or("REJECTED"));
            // 计划已经成功构造；这里的拒绝来自 runner（例如 PATH_ESCAPE），不能把一份
            // 已完成的 materialization 误标成 client 物化失败。报告随结果返回，由外层
            // 在 reopen 收敛之后统一输出。
            // ErrorEvent 也随结果返回，外层先输出物化 Warning，再输出这个原始拒绝事件。
            let error_event = rejected_error_event(Some(job_id), "sync", &rejected, code);
            // 同步自己都没成功——没有"同步完成"这回事，没有事件可发。
            return Ok(SyncAndReserveOutcome::Rejected {
                sync_event: None,
                materialization: Some(materialization),
                error: Some(error_event),
                code,
            });
        }
        Err(SyncFailureWithReport { failure: SyncFailure::Infra(err), materialization }) => {
            let partial_report = materialization_report_from_error(&err).or_else(|| {
                (!materialization.external_links.is_empty()).then_some(materialization)
            });
            record_sync_failure(sync_started.elapsed(), "INFRA");
            return Err(sync_reserve_ready_error(err, partial_report));
        }
    };
    let sync_elapsed = sync_started.elapsed();
    report::meta::update(|m| {
        m.sync = Some(SyncStageMeta {
            mode: Some(stats.mode.to_string()),
            files: Some(stats.files),
            bytes: Some(stats.bytes),
            elapsed_ms: Some(sync_elapsed.as_millis() as u64),
        });
        m.stage_timings.sync_ms = Some(sync_elapsed.as_millis() as u64);
    });
    report::meta::flush();
    // sync_completed：同步结束（mode/files/bytes/耗时/吞吐）。只构造，不在这里 emit——
    // 见函数文档：交给调用方在 with_capability_reopen 与 POST /ready 完整收敛之后才发一次。
    let sync_event = SyncCompletedEvent {
        job_id: job_id.to_string(),
        mode: sync_mode_of(&stats.mode),
        files: stats.files,
        bytes: stats.bytes,
        duration_ms: sync_elapsed.as_millis() as u64,
        throughput_bytes_per_second: if sync_elapsed.as_secs_f64() > 0.0 {
            stats.bytes as f64 / sync_elapsed.as_secs_f64()
        } else {
            0.0
        },
    };
    emitter.human_stdout(format!(
        "✓ 同步 {} → {}（{} {} 个文件，{} · {} · {}）",
        project.name,
        runner.runner_id(), // 实际 transport 的 runner（可能 ≠ job 的 runner，别打 job 的）
        stats.mode,
        stats.files,
        format_bytes(stats.bytes),
        format_duration(sync_elapsed),
        format_throughput(stats.bytes, sync_elapsed)
    ));

    // 同步期间由 LeaseKeepalive 周期性续租；这里 reserve 前再同步续一次，确保 reserve + shutdown +
    // ready 这一小段（秒级）租约新鲜——即使保活中途有瞬时网络抖动漏了一轮，这一步兜底。
    let reserve_ready_started = std::time::Instant::now();
    let renew = renew_lease_with_retry(manager, token, job_id, RENEW_LEASE_RETRY_BACKOFFS)
        .await
        .context("同步后续租失败")
        .map_err(|err| sync_reserve_ready_error(err, Some(stats.materialization.clone())))?;
    match renew {
        Ok(_) => {}
        Err(rejected) => {
            tracing::warn!(stage = "sync", job_id = %job_id, reason = %rejected, "同步后续租被拒绝");
            eprintln!("✕ 同步后续租被拒绝: {rejected}（job {job_id}）");
            let code = super::exit_codes::exit_code_for_rejected(&rejected);
            let error_event = rejected_error_event(Some(job_id), "sync", &rejected, code);
            return Ok(SyncAndReserveOutcome::Rejected {
                sync_event: Some(sync_event),
                materialization: Some(stats.materialization),
                error: Some(error_event),
                code,
            });
        }
    }

    let reserve: ReserveRequest = serde_json::from_value(serde_json::json!({
        "jobId": job_id,
        "jobSecret": job_secret,
        "manifestVersion": stats.manifest_version,
    }))
    .context("构造 reserve 请求失败")
    .map_err(|err| sync_reserve_ready_error(err, Some(stats.materialization.clone())))?;
    let reservation =
        match reserve_with_backoff(runner, &project.name, reserve, Default::default()).await {
            Ok(reservation) => reservation,
            Err(err) => {
                // reserve 的暂时性 ALREADY_RESERVED 已在 reserve_with_backoff 内处理；剩余错误无法安全
                // 重试当前步骤，保留错误文本并归基础设施失败。
                return Err(sync_reserve_ready_error(err.context("冻结同步版本失败"), Some(stats.materialization.clone())));
            }
        };
    let ready_request: PostReadyRequest = serde_json::from_value(serde_json::json!({
        "manifestVersion": reservation.manifest_version,
        "reservationId": reservation.reservation_id,
        "syncStats": {"mode": stats.mode, "bytes": stats.bytes, "files": stats.files},
    }))
    .context("构造 ready 请求失败")
    .map_err(|err| sync_reserve_ready_error(err, Some(stats.materialization.clone())))?;

    Ok(SyncAndReserveOutcome::Reserved(ReservedSync {
        sync_event,
        materialization: stats.materialization,
        ready_request,
        mode_label: stats.mode.to_string(),
        files: stats.files,
        bytes: stats.bytes,
        sync_elapsed,
        breakdown: stats.breakdown,
        reserve_ready_started,
    }))
}

/// 🔴 2026-09-07 起接受 `Option<&ImageSource>`（docs/design/26 backlog①）：`None` 表示
/// `resolve_run_image` 已经判定这个工程不需要镜像，这里直接产出协议层的
/// `{"source":"none"}` + `imageTag = None`（序列化成 JSON `null`，不是空字符串——空字符串
/// 是哨兵值，见 `manager/src/db/schema.ts` 的 `imageTag` 列注释同一个理由）。
fn image_request(image: Option<&ImageSource>) -> Result<(serde_json::Value, Option<String>)> {
    match image {
        None => Ok((serde_json::json!({"source": "none"}), None)),
        Some(ImageSource::Registry { image }) => Ok((
            serde_json::json!({"source": "registry", "image": image}),
            Some(image.clone()),
        )),
        Some(ImageSource::Dockerfile { .. }) => bail!(
            "当前 forge CLI 还不能构建或分发 Dockerfile 镜像；请先在 [images.*] 配置 source = \"registry\" 的、runner 已存在的镜像"
        ),
        Some(ImageSource::Archive { .. }) => bail!(
            "当前 forge CLI 还不能上传 archive 镜像；请先在 [images.*] 配置 source = \"registry\" 的、runner 已存在的镜像"
        ),
    }
}

/// 随 `/v1/builds` 一起上报的**客户端环境诊断**（任务 4，2026-09-16）——落在 job 详情页上，
/// 回答"这次构建是哪个 client、什么环境发起的"。
///
/// 【为什么打成结构体，而不是再往 `create_build_request` 加 6 个位置参数】那个函数已经有
/// 12 个参数，再加 6 个之后"第 9 个是 hostname 还是 osVersion"就只能靠数——这类签名里，
/// 参数写反了通常仍然编译得过（都是 `Option<String>`），只会在页面上显示出两个都说得通的
/// 错值。六个字段在这里是**同一个东西的六个面**，打成一个结构体跟它的语义一致。
///
/// 🔴 **全部是 best-effort 的展示字段**（跟 `submittedByHostname` 同一档，且比它更低——
/// 那是"机器说自己叫什么"，这些是"客户端程序说自己是啥"）：读不到就 `None`，**绝不阻断提交**，
/// 也**永不参与鉴权/调度**。manager 侧同样只接住原样入库（`routes/builds.ts` 不校验）。
pub(crate) struct ClientEnv {
    /// `env!("FORGE_VERSION")`——`forge --version` 用的同一个值（build.rs 由 `git describe`
    /// 注入，形如 `v0.14.1-3-gabc1234`，脏工作区会带 `-dirty`）。
    pub version: String,
    /// `macos-arm64` / `macos-x86_64` / `linux-x86_64` / `linux-aarch64` / `windows-x86_64`。取不到 ⇒ None。
    pub platform: Option<String>,
    /// 人类可读的系统版本，见 `crate::hostinfo::os_version()`。
    pub os_version: Option<String>,
    /// 提交那一刻 HEAD 的**完整** sha（40 位；协议里留全量，截断是页面的事）。
    pub git_commit: Option<String>,
    /// 工作区有没有未提交改动。**None = 没测出来**（非 git 工程），不是"干净"。
    pub git_dirty: Option<bool>,
    /// 这次提交是谁发起的。当前恒为 `"cli"`。
    pub invoked_via: &'static str,
}

/// 把已经采集到的原始事实组装成提交用的诊断字段。
///
/// 【为什么单独抽一个函数，而不是写在 `run_inner` 里】那几行在 `run_inner` 里**没法直接测**
/// （要跑通整条编排：假 manager、同步、reserve…），而这里恰好有一处**压平就出错**的转换——
/// `git.dirty`（`Option<bool>`）绝不能 `unwrap_or(false)`（那会把"这个目录不是 git 仓库"
/// 变成"代码是干净的"，见 `ClientEnv::git_dirty` 的注释）。抽成一个纯装配函数之后这一条才有
/// 断言守得住；留在 `run_inner` 里的话，"dirty 被压平"这个改动**没有任何测试会红**
/// （§㊸：先问有没有一个更笨的实现也能通过我这条验收）。
///
/// 系统侧的三个值（版本/平台/OS 版本）也在这里取——它们同样只应该有一个取法。
fn client_env_for_submission(git: &LocalGitSnapshot) -> ClientEnv {
    ClientEnv {
        // `forge --version` 用的同一个值（build.rs 从 git describe 注入）。
        version: env!("FORGE_VERSION").to_string(),
        // 与自更新判定产物用的是同一个串 ⇒ 详情页上的平台跟"它能更新到哪个产物"是同一件事。
        // 取不到（不支持的平台）就 None——绝不因为拿不到平台串就拦住一次构建。
        platform: match crate::cli::update::release_platform() {
            Ok(platform) => Some(platform),
            Err(err) => {
                eprintln!("⚠ 识别本机发布平台失败（不影响提交，仅影响 job 详情页的平台一格）: {err:#}");
                None
            }
        },
        os_version: crate::hostinfo::os_version(),
        git_commit: git.head.clone(),
        // 🔴 **不要 `unwrap_or(false)`**：None 是"没测出来"（不是 git 工程），false 是"测过且
        // 干净"。压平之后详情页会把"这个目录根本不是 git 仓库"显示成"代码是干净的"。
        git_dirty: git.dirty,
        // 当前只有 CLI 直发这一条路（AS 插件 / Xcode 插件这类外部发起方要与别的仓库协调
        // 之后才能自报，见 schema/api.ts 里 `clientInvokedVia` 的注释）。
        invoked_via: "cli",
    }
}

// 参数本来就超过 clippy 的 7 个上限（改动前 12 个，任务 4 加了 `client_env` 一个）；这里不为了
// 凑数把既有参数打包进结构体——它们分属不同来源（工程配置 / 这次调用解析出来的值 / 展示字段），
// 逐个可见比塞进一个大结构体更好读。新加的那六个**已经**打成了 `ClientEnv`（它们是同一个东西
// 的六个面），就是这条判断的对照：该打包的打包，不该打包的不硬凑。
#[allow(clippy::too_many_arguments)]
fn create_build_request(
    project: &ProjectConfig,
    command: &[String],
    artifacts: Vec<String>,
    image: serde_json::Value,
    image_tag: Option<String>, // None ⟺ image.source === "none"（docs/design/26 backlog①）
    workspace_tag: &str,
    replace_job_id: Option<String>,
    relay_enabled: bool,
    submitted_by_hostname: Option<String>,
    transport: &str,
    client_endpoint_id: Option<&str>,
    tags: &[String],
    client_env: &ClientEnv,
) -> Result<forge_proto::generated::create_build_request::CreateBuildRequest> {
    let mut docker_args = HashMap::new();
    if !project.run.user.is_empty() {
        docker_args.insert("user", project.run.user.as_str());
    }
    if !project.run.network.is_empty() {
        docker_args.insert("network", project.run.network.as_str());
    }
    let mounts: Vec<_> = project
        .cache
        .iter()
        .map(|cache| serde_json::json!({"volume": cache.volume, "path": cache.mount}))
        .collect();
    // 双端产物编码能力握手（老 Client 100% 兼容，Manager 零改动）：若工程配置未显式声明
    // `FORGE_CLIENT_ARTIFACT_ENCODINGS`，自动注入本客户端支持的编码列表（64 位 `zstd-patch,zstd`，
    // 32 位 `zstd`）；若用户显式设置了该变量（例如空串用于灰度关闭），则尊重配置不覆盖。
    let mut env = project.run.env.clone();
    env.entry(forge_proto::artifact_encoding::FORGE_CLIENT_ARTIFACT_ENCODINGS_ENV.to_string())
        .or_insert_with(|| forge_proto::artifact_encoding::default_supported_artifact_encodings().to_string());
    serde_json::from_value(serde_json::json!({
        "project": project.name,
        "command": command,
        "artifacts": artifacts,
        "imageTag": image_tag,
        // 决策 C：工作目录分片 id（随请求上报，manager 存 jobs.workspace_tag + 拼 JobSpec.workspace）。
        "workspaceTag": workspace_tag,
        // 替换语义：client 显式传上一次的 jobId（来自 ~/.forge/state/），服务端只精确取消指定 job。
        "replaceJobId": replace_job_id,
        // 决策 B（docs/design/15 §三）三个展示字段：均只用于 /api/jobs 列表展示与排查，
        // 永不参与鉴权/调度/workspace 定位。clientEndpointId 这里是自报值（未注册时为
        // null）——真正可信的写回发生在 capability 签发时（network-capabilities.ts /
        // build-network.ts 校验 networkEndpoints 后覆盖，见任务 2），这里只是给纯 HTTP、
        // 从不申请 capability 的路径留一个兜底展示值。
        "submittedByHostname": submitted_by_hostname,
        "transport": transport,
        "clientEndpointId": client_endpoint_id,
        // 客户端环境诊断六项（任务 4，2026-09-16）——同样只用于详情页展示与排查，永不参与
        // 鉴权/调度。全部可空：拿不到的传 null（`serde_json::json!` 把 `None` 直接写成 null），
        // manager 侧的 zod 是 `.nullable().optional()`，收得下。
        // ⚠️ `clientGitDirty` 的 null 与 false 在页面上是两句不同的话（「未记录」vs「干净」），
        // 所以这里传的是 `git_dirty` 本身（`Option<bool>`），**不要**在客户端就
        // `unwrap_or(false)` 把它压平——压平之后 manager 那边再也分不出"不是 git 工程"和
        // "工作区干净"（§㉞：最危险的缺陷不是什么都不说，是说了但说错了）。
        "clientVersion": client_env.version,
        "clientPlatform": client_env.platform,
        "clientOsVersion": client_env.os_version,
        "clientGitCommit": client_env.git_commit,
        "clientGitDirty": client_env.git_dirty,
        "clientInvokedVia": client_env.invoked_via,
        "config": {
            "mounts": mounts,
            "dockerArgs": docker_args,
            "env": env,
            "sync": {"exclude": project.sync.exclude},
            "image": image,
            // 构建流量中继（#36）——`role` 不在这里声明，manager 侧 schema 对它有
            // `.default('client')`，v1 也只有这一个合法值（见 `ProjectConfig::relay`
            // 文档注释），没必要每个调用点都重复写一遍只有一种取值的字段。
            "relay": {"enabled": relay_enabled},
            // docs/design/26 阶段 1（①）：调度维度，`ProjectConfig::tags`/`resolve_tags`
            // 已经把"配置 vs --tag 覆盖"的优先级解析完，这里只管原样传。空数组会被生成的
            // `CreateBuildRequestConfig.tags` 的 `skip_serializing_if = "Vec::is_empty"`
            // 在最终 HTTP 序列化时整体省略掉——绝大多数没用到 tags 的现存调用完全无感。
            "tags": tags,
        },
    }))
    .context("构造提交构建请求失败")
}

// 🔴 2026-09-06：这里曾经有一个 `verify_accepted_tags` 函数 + 8 条单测（docs/design/26
// 阶段 1 ②，比对 manager 回显的 acceptedTags 与请求的 tags）——用户拍板砍掉了整个
// acceptedTags 机制（详见 `manager/schema/api.ts` 与 `execute()` 调用点附近的说明），
// 随之整体删除，不留存根。

/// T21/T21e：workspace 预同步要签进 workspace capability 的 operation 集合——读（manifest/git.refs）
/// 与写（workspace-init/changeset/full/git.bundle/git.base），再加 reserve。reserve 是 T21e 从 job
/// 级迁过来的：它本就是「冻结 workspace 某 manifest 版本」的 workspace 语义（runner dispatch 用
/// check_project 鉴权），跟 sync 同一层、走同一个 workspace transport，不再单独走 HTTP。
pub(crate) fn workspace_sync_operations() -> Vec<forge_proto::data_plane::DataOperation> {
    vec![
        forge_proto::data_plane::DataOperation::SyncManifest,
        forge_proto::data_plane::DataOperation::SyncWorkspaceInit,
        forge_proto::data_plane::DataOperation::SyncChangeset,
        forge_proto::data_plane::DataOperation::SyncFull,
        forge_proto::data_plane::DataOperation::GitRefs,
        forge_proto::data_plane::DataOperation::GitBundle,
        forge_proto::data_plane::DataOperation::GitBase,
        forge_proto::data_plane::DataOperation::WorkspaceReserve,
    ]
}

/// 排队等 runner 的三种结局。`wait_for_runner` 不再直接返回 runner，而是把「分配成功 /
/// 用户 Ctrl+C / 超时」三态显式交给 `execute` 映射成不同 exit code 与提示（docs/design/15 §六 D3）。
#[derive(Debug)]
pub(crate) enum WaitForRunnerOutcome {
    Assigned(forge_proto::generated::create_build_response::CreateBuildResponseRunner),
    /// 用户按了 Ctrl+C——job 仍在排队，不是取消。
    Canceled,
    /// 排队等待超时——job 仍在排队。
    TimedOut {
        waited_secs: u64,
    },
}

/// 调度可观测性（2026-08-28）：打印一行「→ 调度：派给 X（原因）」——把"为什么是这台"从
/// 黑盒里拿出来，用户不用猜"是不是没给我优先机器"。
///
/// 【为什么不直接吃生成的 stats 类型】leased 路径（CreateBuildResponse）与轮询路径
/// （BuildSnapshot）的 allocationStats 是 typify 各自生成的**两个不同类型**（字段一致），
/// 用三个 getter 闭包把差异抹平，翻译逻辑只有这一份。
///
/// 【preferred 打印的是 runner id（run_xxx）不是名字】stats 里只有 id；client 没有 id→name
/// 的映射（为一条日志拉全量 runner 列表不值）。名字在 WebUI 的 job 详情「调度」区有——
/// 两边数据同源（allocationStats 落库字段），只是展示形态不同。
///
/// reason 的枚举语义权威定义在 manager/schema/common.ts allocationReason 注释（与
/// picker.ts 分支一一对应）；None = 旧 manager 没这两个字段（2026-08-28 之前），退化为
/// 最朴素的一行，不猜原因。
fn print_allocation_line<S>(
    emitter: Emitter,
    picked_name: &str,
    stats: Option<&S>,
    preferred: impl Fn(&S) -> Option<&str>,
    reason: impl Fn(&S) -> Option<String>,
    candidate_count: impl Fn(&S) -> Option<u64>,
) {
    emitter.human_stdout(allocation_line(picked_name, stats, preferred, reason, candidate_count));
}

/// print_allocation_line 的纯函数本体（返回整行文案，不打印）——测试断言的是这个，
/// println 在测试里没法捕获。
fn allocation_line<S>(
    picked_name: &str,
    stats: Option<&S>,
    preferred: impl Fn(&S) -> Option<&str>,
    reason: impl Fn(&S) -> Option<String>,
    candidate_count: impl Fn(&S) -> Option<u64>,
) -> String {
    let Some(stats) = stats else {
        return format!("→ 调度：派给 {picked_name}");
    };
    let reason_label = match reason(stats).as_deref() {
        Some("sticky-hit") => "粘性命中".to_string(),
        Some("preferred-queued") => "全忙，仍派给首选排队等它".to_string(),
        Some("preferred-busy") => "首选正忙，改派".to_string(),
        Some("preferred-suspect") => {
            "首选最近 runner 侧失败（镜像/属主/执行体），粘性降级改派".to_string()
        }
        Some("preferred-unavailable") => "首选不在候选（离线/不兼容/能力不足），改派".to_string(),
        Some("no-history") => "首次构建，直接负载均衡".to_string(),
        Some(other) => other.to_string(),
        None => return format!("→ 调度：派给 {picked_name}"),
    };
    let preferred_note = preferred(stats)
        .map(|id| format!("（首选 {id}）"))
        .unwrap_or_default();
    let count_note = candidate_count(stats)
        .map(|n| format!("，候选 {n} 台"))
        .unwrap_or_default();
    format!("→ 调度：派给 {picked_name}（{reason_label}{preferred_note}{count_note}）")
}

pub(crate) async fn wait_for_runner(
    emitter: Emitter,
    manager: &ManagerClient,
    token: &str,
    job_id: &str,
    wait_timeout: Option<std::time::Duration>,
    // 批次三：不再局部注册 `tokio::signal::ctrl_c()`——见 `CtrlCWatch` 文档为什么局部
    // 注册会导致"用完即弃"之后同一进程内的后续 SIGINT 被静默吞掉。改成消费调用方
    // （`execute_resolved`）传进来的、覆盖全程的共享 token。
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<WaitForRunnerOutcome> {
    let started = std::time::Instant::now();
    // 上次打印的队列位置（None 表示还没打印过）；变了才刷新，避免每秒刷屏（D3 #1）。
    let mut last_position: Option<Option<u64>> = None;

    loop {
        let snapshot = tokio::select! {
            // Ctrl+C：job 仍在排队，交 execute 打印提示后落 Canceled(130)。
            _ = cancel.cancelled() => return Ok(WaitForRunnerOutcome::Canceled),
            _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {
                match manager.get_build(token, job_id).await.context("查询等待中构建失败")? {
                    Ok(snapshot) => snapshot,
                    Err(rejected) => bail!("查询等待中构建被拒绝: {rejected}"),
                }
            }
        };

        if let Some(runner) = snapshot.runner {
            // 调度可观测性：分配发生在排队结束的那一刻，这里正好拿着带 allocationStats 的
            // 完整 snapshot——打印后照旧只把 runner 传出去（调用方不需要其余字段）。
            print_allocation_line(
                emitter,
                &runner.name,
                snapshot.allocation_stats.as_ref(),
                |s| s.preferred_runner_id.as_deref(),
                |s| s.allocation_reason.as_ref().map(|r| r.to_string()),
                |s| Some(s.candidate_count),
            );
            return serde_json::from_value(serde_json::to_value(runner)?)
                .context("转换 runner 响应失败")
                .map(WaitForRunnerOutcome::Assigned);
        }
        if is_terminal(&snapshot.status) {
            bail!("构建在等候分配 runner 时已结束: {:?}", snapshot.status);
        }

        // 队列位置变了才刷新（D3 #1）。waiting 态位置非空（schema 已约束），None 只作兜底。
        if last_position != Some(snapshot.workspace_queue_position) {
            match snapshot.workspace_queue_position {
                Some(pos) => {
                    emitter.human_stdout(format!("⏳ 仍在排队，前面还有 {pos} 个同工程前序构建"));
                    // queue 事件：workspace 位次（waiting 阶段只有这一个位次非空）。
                    emitter.event(&IdeEvent::Queue(QueueEvent::workspace(job_id, pos, snapshot.eta_seconds)));
                }
                None => emitter.human_stdout("⏳ 仍在排队，等待分配 runner…"),
            }
            last_position = Some(snapshot.workspace_queue_position);
        }

        // 超时检查（D3 #2）。仅覆盖排队阶段，不覆盖构建本身。
        if let Some(timeout) = wait_timeout
            && started.elapsed() >= timeout
        {
            return Ok(WaitForRunnerOutcome::TimedOut {
                waited_secs: timeout.as_secs(),
            });
        }
    }
}

/// job 级 capability 的 operation 集合（日志流用）。`relay_enabled` 时加 proxy.tcp——runner 侧
/// exec 在 proxy 选择上「Iroh 优先、prefer 降 legacy」，client 必须把 proxy.tcp 签进 job capability，
/// runner 才能在既有 job session 上 `open_bi()` 发 proxy.tcp 流（否则 accept loop 收到也拒 / 压根
/// 不触发）。**签发时机必须在 running 态**：proxy.tcp 只在 assigned/running 允许（manager
/// JOB_STATE_OPERATIONS），ready 后的 queued 态签发会被 `authorizeRequestedOperations` 拒。
pub(crate) fn job_stream_operations(relay_enabled: bool) -> Vec<forge_proto::data_plane::DataOperation> {
    let mut ops = vec![forge_proto::data_plane::DataOperation::JobLogs];
    if relay_enabled {
        ops.push(forge_proto::data_plane::DataOperation::ProxyTcp);
    }
    ops
}

/// 轮询 job 状态直到 running/终态，在**能签发的时机**才申请 job capability 并流日志——job
/// capability 的签发从 `execute` 挪到这里（running 分支），因为 proxy.tcp 只在 running 态合法。
/// 批次三：`wait_and_stream_logs` 里"用户按 Ctrl+C 主动停止观察"分支的落地文案——
/// 抽成一个函数而不是在四个 `select!` 分支里各写一遍（§67：同一个动作的 N 个调用点，
/// 要让它们必然一致，办法是只写一份，不是逐处保持"看起来一样"）。
fn print_stopped_watching_notice(job_id: &str) {
    eprintln!("⏸ 已停止查看构建进度（Ctrl+C）——构建仍在远端运行");
    eprintln!("  可用 forge attach {job_id} 重新接上，或 forge cancel {job_id} 取消它");
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn wait_and_stream_logs(
    emitter: Emitter,
    mode: &NetworkMode,
    force_relay: bool,
    manager: &ManagerClient,
    token: &str,
    runner_url: &str,
    runner_id: &str,
    job_id: &str,
    job_secret: &str,
    relay_enabled: bool,
    // 批次三：调用方（`execute_resolved`）传入的、覆盖全程的共享 Ctrl+C token——
    // 见 `CtrlCWatch` 文档。这个函数运行期间恒在 `drop(lease_keepalive)` 之后
    // （`abandon_job` 文档钉的那条边界），所以这里收到 Ctrl+C **不调用 `abandon_job`**，
    // 只停止观察——job 已经不靠客户端存在才能继续跑。
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<WaitAndStreamOutcome> {
    let mut last_status: Option<JobStatus> = None;
    // runner 日志的 NDJSON seq：同一 (source=runner, jobId) 内严格递增，两个日志分支
    // （Iroh sink / HTTP SSE）共用这一个计数器，任一分支流入都会接着递增。
    let mut log_seq: u64 = 0;
    loop {
        let snapshot = tokio::select! {
            _ = cancel.cancelled() => {
                print_stopped_watching_notice(job_id);
                return Ok(WaitAndStreamOutcome::UserStoppedWatching);
            }
            result = manager.get_build(token, job_id) => {
                match result.context("查询构建状态失败")? {
                    Ok(snapshot) => snapshot,
                    Err(rejected) => bail!("查询构建状态被拒绝: {rejected}"),
                }
            }
        };
        if is_terminal(&snapshot.status) {
            emit_terminal_observables(emitter, &snapshot, job_id, &mut last_status);
            // 短构建：还没观测到 running 就已终态。此时只回放历史日志，不需要 proxy.tcp（终态
            // 不允许 proxy.tcp，也不再有构建流量要代理）。
            //
            // 🔴 这里的 Ctrl+C 处理跟下面"running"分支不同：不打印"仍在远端运行"的提示——
            // 那句话会撒谎（这个分支能走到，正是因为 job **已经**是终态）。已经拿到了权威的
            // `snapshot`，直接把它当结果返回即可，跳过还没读完的日志回放不算丢失结果。
            let transport = tokio::select! {
                _ = cancel.cancelled() => return Ok(WaitAndStreamOutcome::Terminal(TerminalOutcome::of(&snapshot))),
                result = select_transport(
                    mode,
                    force_relay,
                    manager,
                    token,
                    Some(job_secret),
                    runner_url,
                    runner_id,
                    job_id,
                    vec![forge_proto::data_plane::DataOperation::JobLogs],
                ) => result?,
            };
            // 🔴 【生产漏传缺陷止血方案第③层第③步】用 `with_selected_transport` 包住"用这个
            // transport 做点什么"——用完（不管里面的日志流是不是失败了）保证会调
            // `transport.shutdown()`。选择本身（上面 `select_transport(...)`）失败的
            // 处理不受影响，还是原来的 `?`。
            //
            // ⚠️ Ctrl+C 在这里赢的话，`with_selected_transport` 整个 future 被 drop，
            // 它内部的 `transport.shutdown()` 不会被调用——跟本文件 sync 阶段
            // `lease_keepalive.dead_rx.changed()` 赢过 `with_capability_reopen(...)` 时
            // 的既有取舍一致（同一个 select! 丢弃一个持有 transport 的 future，不额外
            // 保证它的优雅关闭），不是这次新引入的例外。
            tokio::select! {
                _ = cancel.cancelled() => return Ok(WaitAndStreamOutcome::Terminal(TerminalOutcome::of(&snapshot))),
                result = with_selected_transport(transport, async |transport| {
                    report::meta::update(|m| {
                        m.job_transport_kind = Some(format!("{:?}", transport.kind()))
                    });
                    // ⚠️ **日志流失败不能带崩整条命令。** 这里原来是 `.await?`——流一断，`?` 直接把
                    // 错误抛到 `run()` 外层，于是**后面的终态查询和产物拉取一行都不会执行**，
                    // 用户拿到一个 Infra 错误、没有 APK，而**远端构建其实成功了、产物也在 runner 上**。
                    //
                    // 2026-08-26 真机实测撞到：`BUILD SUCCESSFUL in 8m32s`（162 tasks，207MB APK），
                    // 但 CLI 连 `✓ 构建完成` 都没打出来就退了；事后手敲 `forge pull <job>` 19 秒就
                    // 把 APK 取下来了——**说明产物路径一直是健康的，坏的只是"日志流断了要不要放弃"这个判断。**
                    //
                    // 【为什么这条特别不该存在】`forge-cc-plugin/skills/forge/SKILL.md` 的踩坑清单里
                    // 白纸黑字写着「**日志流断了 ≠ 构建失败，用 `forge pull <job_id>`**」——
                    // 文档已经承认这个行为、并教人手动兜底。**那就该由 CLI 自己兜，而不是让每个用户
                    // 记住一条绕行规则。** 日志是可观测性，不是交付物；交付物是 APK。
                    if let Err(err) = stream_logs_via(emitter, transport.as_transport(), runner_url, job_id, job_secret, &mut log_seq).await {
                        eprintln!("⚠ 日志流中断（不影响远端构建，继续等待终态并拉取产物）：{err:#}");
                        emitter.event(&IdeEvent::Warning(WarningEvent {
                            job_id: Some(job_id.to_string()),
                            code: "LOG_STREAM_INTERRUPTED".to_string(),
                            message: "日志流中断（不影响远端构建，继续等待终态并拉取产物）".to_string(),
                            retryable: true,
                            action_hint: Some(format!("产物路径通常不受影响，可用 forge pull {job_id} 单独拉取")),
                        }));
                    }
                    Ok(())
                }) => { result?; }
            };
            return Ok(WaitAndStreamOutcome::Terminal(TerminalOutcome::of(&snapshot)));
        }
        if matches!(snapshot.status, BuildSnapshotStatus::Running) {
            emit_terminal_observables(emitter, &snapshot, job_id, &mut last_status);
            // running：签发 [JobLogs(+ProxyTcp)]，session（含 proxy.tcp accept loop）早于 runner
            // 发 proxy.tcp 流的时刻建好；日志回放不丢（runner 只在 running 才产日志）。
            let transport = tokio::select! {
                _ = cancel.cancelled() => {
                    print_stopped_watching_notice(job_id);
                    return Ok(WaitAndStreamOutcome::UserStoppedWatching);
                }
                result = select_transport(
                    mode,
                    force_relay,
                    manager,
                    token,
                    Some(job_secret),
                    runner_url,
                    runner_id,
                    job_id,
                    job_stream_operations(relay_enabled),
                ) => result?,
            };
            // 🔴 【生产漏传缺陷止血方案第③层第③步】同上一处（"发现时已终态"分支）——用
            // `with_selected_transport` 包住"用这个 transport 做点什么"，用完保证会调
            // `transport.shutdown()`。Ctrl+C 在这里赢的取舍同上一处注释。
            tokio::select! {
                _ = cancel.cancelled() => {
                    print_stopped_watching_notice(job_id);
                    return Ok(WaitAndStreamOutcome::UserStoppedWatching);
                }
                result = with_selected_transport(transport, async |transport| {
                    report::meta::update(|m| {
                        m.job_transport_kind = Some(format!("{:?}", transport.kind()))
                    });
                    // ⚠️ **日志流失败不能带崩整条命令。** 这里原来是 `.await?`——流一断，`?` 直接把
                    // 错误抛到 `run()` 外层，于是**后面的终态查询和产物拉取一行都不会执行**，
                    // 用户拿到一个 Infra 错误、没有 APK，而**远端构建其实成功了、产物也在 runner 上**。
                    //
                    // 2026-08-26 真机实测撞到：`BUILD SUCCESSFUL in 8m32s`（162 tasks，207MB APK），
                    // 但 CLI 连 `✓ 构建完成` 都没打出来就退了；事后手敲 `forge pull <job>` 19 秒就
                    // 把 APK 取下来了——**说明产物路径一直是健康的，坏的只是"日志流断了要不要放弃"这个判断。**
                    //
                    // 【为什么这条特别不该存在】`forge-cc-plugin/skills/forge/SKILL.md` 的踩坑清单里
                    // 白纸黑字写着「**日志流断了 ≠ 构建失败，用 `forge pull <job_id>`**」——
                    // 文档已经承认这个行为、并教人手动兜底。**那就该由 CLI 自己兜，而不是让每个用户
                    // 记住一条绕行规则。** 日志是可观测性，不是交付物；交付物是 APK。
                    if let Err(err) = stream_logs_via(emitter, transport.as_transport(), runner_url, job_id, job_secret, &mut log_seq).await {
                        eprintln!("⚠ 日志流中断（不影响远端构建，继续等待终态并拉取产物）：{err:#}");
                        emitter.event(&IdeEvent::Warning(WarningEvent {
                            job_id: Some(job_id.to_string()),
                            code: "LOG_STREAM_INTERRUPTED".to_string(),
                            message: "日志流中断（不影响远端构建，继续等待终态并拉取产物）".to_string(),
                            retryable: true,
                            action_hint: Some(format!("产物路径通常不受影响，可用 forge pull {job_id} 单独拉取")),
                        }));
                    }
                    Ok(())
                }) => { result?; }
            };
            break;
        }
        emitter.human_stdout(format!("… 构建状态: {}", snapshot.status));
        emit_status_event(emitter, &snapshot, job_id, &mut last_status);
        tokio::select! {
            _ = cancel.cancelled() => {
                print_stopped_watching_notice(job_id);
                return Ok(WaitAndStreamOutcome::UserStoppedWatching);
            }
            _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
        }
    }
    loop {
        let snapshot = tokio::select! {
            _ = cancel.cancelled() => {
                print_stopped_watching_notice(job_id);
                return Ok(WaitAndStreamOutcome::UserStoppedWatching);
            }
            result = manager.get_build(token, job_id) => {
                match result.context("查询构建终态失败")? {
                    Ok(snapshot) => snapshot,
                    Err(rejected) => bail!("查询构建终态被拒绝: {rejected}"),
                }
            }
        };
        if is_terminal(&snapshot.status) {
            emit_terminal_observables(emitter, &snapshot, job_id, &mut last_status);
            return Ok(WaitAndStreamOutcome::Terminal(TerminalOutcome::of(&snapshot)));
        }
        emit_status_event(emitter, &snapshot, job_id, &mut last_status);
        tokio::select! {
            _ = cancel.cancelled() => {
                print_stopped_watching_notice(job_id);
                return Ok(WaitAndStreamOutcome::UserStoppedWatching);
            }
            _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
        }
    }
}

/// 终态快照的机器面观测：status 变化 + `uncertain`（runner 失联）+ `execution_stats`。
/// 与人类可读输出无关，只补结构化事件。
pub(crate) fn emit_terminal_observables(
    emitter: Emitter,
    snapshot: &forge_proto::generated::build_snapshot::BuildSnapshot,
    job_id: &str,
    last_status: &mut Option<JobStatus>,
) {
    emit_status_event(emitter, snapshot, job_id, last_status);
    if let Some(since) = snapshot.uncertain_since {
        emitter.event(&IdeEvent::Uncertain(crate::ide::events::UncertainEvent {
            job_id: job_id.to_string(),
            uncertain_since: since,
            last_known_status: job_status_of(&snapshot.status),
            runner_id: snapshot.runner.as_ref().map(|r| r.id.to_string()),
        }));
    }
    if let Some(stats) = &snapshot.execution_stats {
        emitter.event(&IdeEvent::ExecutionStats(ExecutionStatsEvent {
            job_id: job_id.to_string(),
            image_built: stats.image_built,
            duration_ms: stats.duration_ms,
            log_truncated: stats.log_truncated.unwrap_or(false),
        }));
    }
}

/// 只在状态变化时发 `status` 事件（去重 + 单调前进交给 manager 保证，这里只避免刷屏）。
pub(crate) fn emit_status_event(
    emitter: Emitter,
    snapshot: &forge_proto::generated::build_snapshot::BuildSnapshot,
    job_id: &str,
    last_status: &mut Option<JobStatus>,
) {
    let status = job_status_of(&snapshot.status);
    if *last_status == Some(status) {
        return;
    }
    *last_status = Some(status);
    emitter.event(&IdeEvent::Status(StatusEvent {
        job_id: job_id.to_string(),
        job_status: status,
        // runnerPhase 是 T7 的 manager 持久化字段，当前 BuildSnapshot 还没有——如实 None，
        // 不编造一个阶段。错误码终态才有，中间态 None。
        runner_phase: None,
        timestamp: now_millis(),
        error_code: snapshot.error_code.as_ref().map(ToString::to_string),
    }));
}

/// T19：按 transport 种类分流日志——Iroh 走 `stream_logs`（Framed 日志帧），HTTP 走原 SSE。
async fn stream_logs_via(
    emitter: Emitter,
    transport: &dyn RunnerTransport,
    runner_url: &str,
    job_id: &str,
    job_secret: &str,
    log_seq: &mut u64,
) -> Result<()> {
    match transport.kind() {
        TransportKind::Iroh => {
            let mut sink = TerminalLogSink { emitter, job_id: job_id.to_string(), log_seq };
            transport.stream_logs(job_id, 0, &mut sink).await
        }
        TransportKind::Http => stream_runner_logs(emitter, runner_url, job_id, job_secret, log_seq).await,
    }
}

/// Iroh 日志的终端 sink：Log 帧原样打印（machine 模式转 `log` 事件），Warning 走 stderr，
/// Done 由 request_framed_logs 处理。
struct TerminalLogSink<'a> {
    emitter: Emitter,
    job_id: String,
    log_seq: &'a mut u64,
}

#[async_trait::async_trait]
impl crate::network::transport::LogSink for TerminalLogSink<'_> {
    async fn on_frame(&mut self, frame: forge_proto::data_plane::LogStreamFrame) -> anyhow::Result<()> {
        match frame {
            forge_proto::data_plane::LogStreamFrame::Log { line, .. } => {
                self.emitter.human_stdout(&line);
                self.emitter.event(&IdeEvent::Log(LogEvent::runner(
                    &self.job_id,
                    LogTransport::JobTransport,
                    LogStream::Stdout,
                    *self.log_seq,
                    &line,
                )));
                // 本机历史镜像（SPEC S3）：原始 ANSI 进 build.log——与 log 事件并存的第二份
                // 记录，UI 的「日志」页读它。
                // 🔴 `_live`：runner 打的行内戳是**它那台机器的**本地时间（Linux docker
                // 容器里没配 TZ ⇒ 是 UTC），这里按本机时区重渲染。**只有实时路径能这么干**——
                // 历史回放用"现在"给过去打戳是编造，见 `Stamp` 的文档。
                crate::ide::file_sink::append_build_log_line_live(&line);
                *self.log_seq += 1;
            }
            forge_proto::data_plane::LogStreamFrame::Warning { code, message } => eprintln!("⚠ {code}: {message}"),
            // Done 由 request_framed_logs 处理；Heartbeat 也在那边被跳过，这里只保证 exhaustive。
            forge_proto::data_plane::LogStreamFrame::Done { .. } => {}
            forge_proto::data_plane::LogStreamFrame::Heartbeat => {}
        }
        Ok(())
    }
}

/// runner 日志是长连接，不能套通用 API 客户端的 30 秒**总**超时：正常构建没有输出超过
/// 30 秒并不代表连接坏了。这里仅限制 TCP/TLS 建连与首个 HTTP 响应头，避免地址不可达、
/// 路由黑洞或服务端不响应时 CLI 无限挂住；一旦 SSE 已建立，流持续多久由构建本身决定。
const RUNNER_LOG_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// runner 的 SSE keepalive 是 15 秒；两分钟意味着连续错过多个 keepalive 才判死，既不把
/// 正常安静的构建当故障，也不会在 NAT/防火墙静默丢包后无限挂住。
const RUNNER_LOG_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

async fn stream_runner_logs(
    emitter: Emitter,
    runner_url: &str,
    job_id: &str,
    job_secret: &str,
    log_seq: &mut u64,
) -> Result<()> {
    stream_runner_logs_with_timeouts(
        emitter,
        runner_url,
        job_id,
        job_secret,
        RUNNER_LOG_CONNECT_TIMEOUT,
        RUNNER_LOG_IDLE_TIMEOUT,
        log_seq,
    )
    .await
}

/// `reqwest::ClientBuilder::timeout` 会把响应 body 也纳入总计时；对持续几十分钟的 SSE 日志
/// 流是错误的。用 `connect_timeout` 限制 TCP/TLS，再只对 `send()`（到收到响应头为止）包
/// tokio timeout，建立 SSE 后不再施加总时限。
#[allow(clippy::too_many_arguments)]
async fn stream_runner_logs_with_timeouts(
    emitter: Emitter,
    runner_url: &str,
    job_id: &str,
    job_secret: &str,
    connect_timeout: Duration,
    idle_timeout: Duration,
    log_seq: &mut u64,
) -> Result<()> {
    let client = reqwest::Client::builder()
        .connect_timeout(connect_timeout)
        .build()
        .context("构造日志 HTTP 客户端失败")?;
    let request = client
        .get(format!(
            "{}/v1/jobs/{job_id}/logs",
            runner_url.trim_end_matches('/')
        ))
        .header("X-Forge-Job-Secret", job_secret);
    let response = match tokio::time::timeout(connect_timeout, request.send()).await {
        Ok(Ok(response)) => response,
        Ok(Err(err)) if err.is_connect() => bail!("无法连接 runner 日志流 {}：{err}", runner_url),
        Ok(Err(err)) => bail!("连接 runner 日志流失败 {}：{err}", runner_url),
        Err(_) => bail!(
            "连接 runner 日志流超时（{} 秒）：{}。请检查 runner 地址、网络连通性和端口配置",
            connect_timeout.as_secs(),
            runner_url
        ),
    };
    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        bail!("runner 日志流被拒绝（{status}）: {body}");
    }
    let mut pending = String::new();
    let mut stream = response.bytes_stream();
    loop {
        let next = match tokio::time::timeout(idle_timeout, stream.next()).await {
            Ok(next) => next,
            Err(_) => bail!(
                "runner 日志流连续 {} 秒没有任何数据：{}。连接可能被网络设备静默中断，请检查 runner 网络或重新查询构建状态",
                idle_timeout.as_secs(),
                runner_url
            ),
        };
        let Some(chunk) = next else {
            break;
        };
        pending.push_str(&String::from_utf8_lossy(
            &chunk.context("读取 runner 日志流失败")?,
        ));
        while let Some(newline) = pending.find('\n') {
            let line = pending[..newline].trim_end_matches('\r').to_string();
            pending.drain(..=newline);
            if let Some(data) = line.strip_prefix("data:")
                && let Ok(value) = serde_json::from_str::<serde_json::Value>(data.trim())
                && let Some(text) = value.get("line").and_then(serde_json::Value::as_str)
            {
                emitter.human_stdout(text);
                emitter.event(&IdeEvent::Log(LogEvent::runner(
                    job_id,
                    LogTransport::JobTransport,
                    LogStream::Stdout,
                    *log_seq,
                    text,
                )));
                // 本机历史镜像（SPEC S3）：HTTP 路径与 Iroh 的 on_frame 同一份规则，
                // 行进 build.log（三条路径都要改，别只改一条）。
                // 🔴 `_live` 与上面那条同源：实时路径才按本机时区重渲染（理由见 `Stamp`）。
                crate::ide::file_sink::append_build_log_line_live(text);
                *log_seq += 1;
                std::io::stdout().flush().ok();
            }
        }
    }
    Ok(())
}

/// [`wait_and_stream_logs`] 的结局——批次三（2026-09-09）新增第二种：`sync_reserve_ready`
/// 成功、`drop(lease_keepalive)` 之后（job 已经脱离"靠客户端续租撑着"、转入 manager 自己
/// 的调度队列，见 [`abandon_job`] 文档那条边界）用户按 Ctrl+C，此时**不取消远端构建**，
/// 只是本地停止观察——跟排队/同步阶段的 Ctrl+C（那边直接 `abandon_job`）是两种不同的
/// 用户意图后果，靠这个类型让调用方在编译期不可能把两者混在一起处理。
#[derive(Debug)]
pub(crate) enum WaitAndStreamOutcome {
    Terminal(TerminalOutcome),
    /// 用户按 Ctrl+C 主动停止观察；不调用 `abandon_job`，远端构建按原计划继续。
    UserStoppedWatching,
}

/// 等循环退出时那一次快照里，后续渲染要用的字段（见 [`super::failure::FailureInfo`] 为什么
/// 收窄成三个字段而不是把整个快照传下去）。
#[derive(Debug, Clone)]
pub(crate) struct TerminalOutcome {
    pub status: BuildSnapshotStatus,
    pub failure: super::failure::FailureInfo,
    /// 谁取消的（`canceledByKind` + `canceledBy`）。终态是 canceled 时这是**唯一**能回答
    /// "是我自己取消的还是别人/管理页取消的"的信息——2026-09-04 实测：跨机器取消后，
    /// 发起端只看到一句「✕ 构建已取消」，无任何线索指向是谁干的。
    pub canceled_by: Option<(String, String)>,
}

impl TerminalOutcome {
    pub(crate) fn of(snapshot: &BuildSnapshot) -> Self {
        Self {
            status: snapshot.status,
            failure: super::failure::FailureInfo::of(snapshot),
            canceled_by: match (&snapshot.canceled_by_kind, &snapshot.canceled_by) {
                (Some(kind), Some(by)) => Some((kind.to_string(), by.to_string())),
                _ => None,
            },
        }
    }
}

pub(crate) fn is_terminal(status: &BuildSnapshotStatus) -> bool {
    matches!(
        status,
        BuildSnapshotStatus::Succeeded
            | BuildSnapshotStatus::Failed
            | BuildSnapshotStatus::Expired
            | BuildSnapshotStatus::Canceled
    )
}

trait Pipe: Sized {
    fn pipe<T>(self, f: impl FnOnce(Self) -> T) -> T {
        f(self)
    }
}
impl<T> Pipe for T {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::test_support::spawn;
    use crate::network::select::HttpWorkspaceSyncTestOverride;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::{get, post, put};
    use axum::{Json, Router};

    #[test]
    fn build_page_link_version_gate_is_conservative_and_numeric() {
        // 注入环境读数而非修改进程环境，避免并行测试互相污染；路径均为相对样本。
        let cases = [
            (false, Some("versions/2.1.293"), false),
            (true, None, false),
            (true, Some("versions/claude"), false),
            (true, Some("versions/2.1.285"), false),
            (true, Some("versions/2.1.289"), false),
            (true, Some("versions/2.1.290"), true),
            (true, Some("versions/2.1.293"), true),
            (true, Some("versions/3.0.0"), true),
            (true, Some("versions/2.1.290-beta.1"), false),
            (true, Some("versions/2.1.290+build.1"), true),
            (true, Some("versions/2.1.290junk"), false),
        ];
        for (present, path, expected) in cases {
            assert_eq!(mod_session_has_build_link(present, path.map(std::ffi::OsStr::new)), expected,
                "CLAUDECODE存在={present}，EXECPATH={path:?}");
        }
    }

    /// 调度可观测性（2026-08-28）：`forge run` 打印的"→ 调度：派给 X（原因）"一行。
    /// 断言的是 allocation_line 纯函数（println 测试里捕获不了）——三种形态各一条：
    /// 带原因的完整行 / 改派时带首选 / 旧 manager 无 stats 时的退化行。
    #[test]
    fn allocation_line_translates_reason_and_mentions_preferred() {
        struct Stats {
            preferred: Option<&'static str>,
            reason: Option<String>,
            count: u64,
        }
        let line = |s: Option<&Stats>| {
            allocation_line(
                "runner-linux-3",
                s,
                |s| s.preferred,
                |s| s.reason.clone(),
                |s| Some(s.count),
            )
        };
        // 粘性命中：首选即派发结果，still 带出（与 WebUI 同源同义）
        assert_eq!(
            line(Some(&Stats {
                preferred: Some("run_gl3"),
                reason: Some("sticky-hit".into()),
                count: 4
            })),
            "→ 调度：派给 runner-linux-3（粘性命中（首选 run_gl3），候选 4 台）"
        );
        // 改派：首选 ≠ 派发结果，原因说清楚为什么没用它——用户问"为什么不是我常用的那台"的答案
        assert_eq!(
            line(Some(&Stats {
                preferred: Some("run_gl3"),
                reason: Some("preferred-busy".into()),
                count: 4
            })),
            "→ 调度：派给 runner-linux-3（首选正忙，改派（首选 run_gl3），候选 4 台）"
        );
        // 旧 manager（2026-08-28 之前）不带这两个字段：退化为一行，不猜原因
        assert_eq!(
            line(Some(&Stats {
                preferred: None,
                reason: None,
                count: 4
            })),
            "→ 调度：派给 runner-linux-3"
        );
        assert_eq!(line(None), "→ 调度：派给 runner-linux-3");
    }
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// 反证 T23：relay_enabled 时 job capability 必须含 proxy.tcp（runner 才能在既有 job session
    /// 上 open_bi 发 proxy.tcp 流）；relay 关闭时不带（避免无谓地扩大 capability 范围）。撤销
    /// `if relay_enabled { push ProxyTcp }` → relay_enabled 时 capability 缺 proxy.tcp、accept loop 收
    /// 到流也拒 / runner 不触发 Iroh proxy.tcp，只能走 legacy。
    #[test]
    fn job_stream_operations_includes_proxy_tcp_when_relay_enabled() {
        use forge_proto::data_plane::DataOperation;
        assert_eq!(
            job_stream_operations(false),
            vec![DataOperation::JobLogs],
            "relay 关闭时 job capability 只该含 job.logs"
        );
        assert_eq!(
            job_stream_operations(true),
            vec![DataOperation::JobLogs, DataOperation::ProxyTcp],
            "relay 开启时 job capability 必须含 proxy.tcp"
        );
    }

    /// 反证 T21/T21e：workspace 预同步的 operation 集合必须恰好覆盖「读（manifest/git.refs）+ 写
    /// （workspace-init/changeset/full/git.bundle/git.base）+ reserve」。漏一个写 op → runner dispatch
    /// 拒绝 OperationForbidden；漏 reserve → reserve 退回 HTTP（T21e 迁移不完整）。
    #[test]
    fn workspace_sync_operations_covers_all_read_and_write_ops() {
        use forge_proto::data_plane::DataOperation;
        let ops: std::collections::HashSet<_> = workspace_sync_operations().into_iter().collect();
        for expected in [
            DataOperation::SyncManifest,      // 读
            DataOperation::SyncWorkspaceInit, // 写
            DataOperation::SyncChangeset,     // 写
            DataOperation::SyncFull,          // 写
            DataOperation::GitRefs,           // 读（git）
            DataOperation::GitBundle,         // 写
            DataOperation::GitBase,           // 写
            DataOperation::WorkspaceReserve,  // 写（T21e：reserve 迁进 workspace capability）
        ] {
            assert!(
                ops.contains(&expected),
                "workspace 预同步缺 operation {expected:?}"
            );
        }
        assert_eq!(ops.len(), 8, "应恰好 8 个（读+写+reserve）");
    }

    /// §㊸ 反证：被动重开的循环骨架必须**真重建**，不是「无条件重试 N 次」也不是「调大 TTL」。
    /// 构造：第一次 attempt 返回 CapabilityExpired（session 已死），第二次成功。断言三点——
    /// ① 最终 Ok；② `make` 被调用 2 次（初始 + 一次重建）——「无条件重试同一 session」的笨实现
    /// 只会 make 一次、run 两次，这里 make=2 正好拦住它；③「调大 TTL」的笨实现第一次就成功、
    /// make=1 run=1，也被 make=2 拦住。判据走类型（`is_capability_expired`），不 grep 消息。
    #[tokio::test]
    async fn with_capability_reopen_rebuilds_then_succeeds() {
        use crate::network::session::SessionRejectedError;
        use forge_proto::data_plane::DataErrorCode;

        let makes = Arc::new(AtomicUsize::new(0));
        let runs = Arc::new(AtomicUsize::new(0));
        let result: anyhow::Result<&'static str> = with_capability_reopen(
            {
                let makes = makes.clone();
                move || {
                    let makes = makes.clone();
                    async move {
                        makes.fetch_add(1, Ordering::SeqCst);
                        Ok::<u32, anyhow::Error>(0) // 假 transport：值本身无所谓，计数才有意义
                    }
                }
            },
            {
                let runs = runs.clone();
                async move |_transport: &u32| {
                    let attempt = runs.fetch_add(1, Ordering::SeqCst);
                    if attempt == 0 {
                        Err(SessionRejectedError {
                            code: DataErrorCode::CapabilityExpired,
                            retryable: false,
                            message: "session 已到期".into(),
                        }
                        .into())
                    } else {
                        Ok("synced")
                    }
                }
            },
            // 第③层第②步：新增 close 参数，测的是重试逻辑本身（哑元 u32 transport），不关心
            // 关闭行为，传空操作——跟生产调用点的真实 close（`transport.shutdown().await`）
            // 是两回事，测试不需要断言这里做了什么。
            |_transport: u32| async {},
            3,
        )
        .await;

        assert_eq!(result.unwrap(), "synced", "第一次过期、第二次成功，最终必须成功");
        assert_eq!(makes.load(Ordering::SeqCst), 2, "重建必须真的发生（make 两次），无条件重试同一 session 的笨实现只有 1 次");
        assert_eq!(runs.load(Ordering::SeqCst), 2, "第一次过期第二次成功，正好 run 两次");
    }

    /// 反证的另一半：非 CapabilityExpired 的错误（如网络断、别的 rejection）不得触发重建——
    /// 重开只该对「session 过期」这一个事实作出反应，不能把任何 sync 失败都当过期重试。
    #[tokio::test]
    async fn with_capability_reopen_does_not_rebuild_on_other_errors() {
        let makes = Arc::new(AtomicUsize::new(0));
        let result: anyhow::Result<&'static str> = with_capability_reopen(
            {
                let makes = makes.clone();
                move || {
                    let makes = makes.clone();
                    async move {
                        makes.fetch_add(1, Ordering::SeqCst);
                        Ok::<u32, anyhow::Error>(0)
                    }
                }
            },
            async move |_transport: &u32| Err::<&'static str, _>(anyhow::anyhow!("网络断了")),
            |_transport: u32| async {},
            3,
        )
        .await;

        assert!(result.is_err(), "非过期错误应原样返回");
        assert_eq!(makes.load(Ordering::SeqCst), 1, "非过期错误不得触发重建");
    }

    /// 反证（有界）：持续 CapabilityExpired 时重开次数有界，耗尽后放弃并返回最后一个错误，
    /// 不能无限循环（否则一个「runner 每次 session 都立即过期」的缺陷会变成 client 死循环）。
    #[tokio::test]
    async fn with_capability_reopen_gives_up_after_max_reopens() {
        use crate::network::session::SessionRejectedError;
        use forge_proto::data_plane::DataErrorCode;

        let makes = Arc::new(AtomicUsize::new(0));
        let result: anyhow::Result<&'static str> = with_capability_reopen(
            {
                let makes = makes.clone();
                move || {
                    let makes = makes.clone();
                    async move {
                        makes.fetch_add(1, Ordering::SeqCst);
                        Ok::<u32, anyhow::Error>(0)
                    }
                }
            },
            async move |_transport: &u32| {
                Err::<&'static str, _>(
                    SessionRejectedError {
                        code: DataErrorCode::CapabilityExpired,
                        retryable: false,
                        message: "session 已到期".into(),
                    }
                    .into(),
                )
            },
            |_transport: u32| async {},
            3,
        )
        .await;

        assert!(result.is_err(), "持续过期耗尽重开次数后应放弃");
        assert_eq!(makes.load(Ordering::SeqCst), 4, "max_reopens=3 → make 调用 1 + 3 = 4 次");
        // 耗尽后的错误必须说清「已重开 N 次仍过期」，不退化成一句普通 Infra 失败。
        let msg = format!("{:#}", result.unwrap_err());
        assert!(
            msg.contains("已重建 Iroh session 重开 3 次仍失败"),
            "耗尽重开次数后错误消息必须说明已重开 N 次仍失败，实际: {msg}"
        );
    }

    /// 这条只验证 emitter 收到一个最终结果时只输出一条 Warning；它不调用真实
    /// `sync_reserve_ready`，因此不覆盖生产重开链路本身。真实路径的端到端重复 Warning 仍需
    /// 单独补测试，不能从这条温室测试外推。
    #[tokio::test]
    async fn materialization_warning_emits_once_in_emitter_layer_after_reopen() {
        use crate::network::session::SessionRejectedError;
        use forge_proto::data_plane::DataErrorCode;

        let report = |bytes| crate::sync::MaterializationReport {
            external_links: vec![crate::sync::manifest::MaterializedLinkReport {
                logical_path: "dep-link".to_string(),
                link_target: "dep.bin".into(),
                resolved_source: "/tmp/dep.bin".into(),
                output_files: 1,
                logical_bytes: bytes,
                unique_source_bytes: bytes,
                outcome: "ok".to_string(),
                error: None,
            }],
            unique_source_bytes: bytes,
            logical_expanded_bytes: bytes,
        };
        let first_report = report(10);
        let final_report = report(20);
        let runs = Arc::new(AtomicUsize::new(0));
        let output: SyncAndReserveOutcome = with_capability_reopen(
            || async { Ok::<u32, anyhow::Error>(0) },
            {
                let runs = runs.clone();
                let first_report = first_report.clone();
                let final_report = final_report.clone();
                async move |_: &u32| {
                    if runs.fetch_add(1, Ordering::SeqCst) == 0 {
                        Err(sync_reserve_ready_error(
                            SessionRejectedError {
                                code: DataErrorCode::CapabilityExpired,
                                retryable: false,
                                message: "session 已到期".into(),
                            }
                            .into(),
                            Some(first_report.clone()),
                        ))
                    } else {
                        Ok(SyncAndReserveOutcome::Rejected {
                            sync_event: None,
                            materialization: Some(final_report.clone()),
                            error: None,
                            code: ExitCode::Usage,
                        })
                    }
                }
            },
            |_transport: u32| async {},
            1,
        )
        .await
        .expect("第二次 attempt 应返回最终同步结果");

        crate::cli::output::test_events::enable();
        let code = match output {
            SyncAndReserveOutcome::Rejected {
                sync_event,
                materialization,
                error,
                code,
            } => {
                emit_sync_stage_events(
                    Emitter::machine(crate::cli::output::OutputFormat::Ndjson),
                    "job_test",
                    sync_event,
                    materialization,
                    error,
                );
                code
            }
            SyncAndReserveOutcome::Reserved(_) => panic!("预期 Rejected 出口"),
        };
        let events = crate::cli::output::test_events::take();
        let warnings: Vec<_> = events
            .iter()
            .filter(|event| matches!(event, IdeEvent::Warning(w) if w.code == "EXTERNAL_SYMLINKS_MATERIALIZED"))
            .collect();
        assert_eq!(code, ExitCode::Usage);
        assert_eq!(warnings.len(), 1, "多 attempt 只能输出一条最终 Warning: {events:?}");
        assert!(format!("{events:?}").contains("20 B"), "应输出最终 attempt 的报告而非旧报告: {events:?}");
    }

    /// 反证：第一次 attempt 带着物化报告因 capability 过期失败后，如果重开 make 也失败，返回的
    /// 错误仍必须同时保留“重开失败”的新原因和第一次 attempt 的报告。
    #[tokio::test]
    async fn capability_reopen_make_failure_preserves_first_attempt_materialization_report() {
        use crate::network::session::SessionRejectedError;
        use forge_proto::data_plane::DataErrorCode;

        let first_report = crate::sync::MaterializationReport {
            external_links: vec![crate::sync::manifest::MaterializedLinkReport {
                logical_path: "dep-link".to_string(),
                link_target: "dep.bin".into(),
                resolved_source: "/tmp/dep.bin".into(),
                output_files: 1,
                logical_bytes: 10,
                unique_source_bytes: 10,
                outcome: "ok".to_string(),
                error: None,
            }],
            unique_source_bytes: 10,
            logical_expanded_bytes: 10,
        };
        let makes = Arc::new(AtomicUsize::new(0));
        let result: anyhow::Result<SyncAndReserveOutcome> = with_capability_reopen(
            {
                let makes = makes.clone();
                move || {
                    let attempt = makes.fetch_add(1, Ordering::SeqCst);
                    async move {
                        if attempt == 0 {
                            Ok::<u32, anyhow::Error>(0)
                        } else {
                            Err::<u32, anyhow::Error>(anyhow::anyhow!("重开连接失败"))
                        }
                    }
                }
            },
            {
                let first_report = first_report.clone();
                async move |_: &u32| {
                    Err::<SyncAndReserveOutcome, anyhow::Error>(sync_reserve_ready_error(
                        SessionRejectedError {
                            code: DataErrorCode::CapabilityExpired,
                            retryable: false,
                            message: "session 已到期".into(),
                        }
                        .into(),
                        Some(first_report.clone()),
                    ))
                }
            },
            |_transport: u32| async {},
            1,
        )
        .await;

        assert_eq!(makes.load(Ordering::SeqCst), 2, "必须实际进入一次重开 make");
        let err = result.expect_err("重开 make 失败时应返回错误");
        let text = format!("{err:#}");
        assert!(text.contains("重建 Iroh session 失败"), "新错误必须说明重开失败: {text}");
        assert!(text.contains("重开连接失败"), "必须保留 make 的原始错误: {text}");
        let report = materialization_report_from_sync_error(&err).expect("重开失败不能丢掉第一次 attempt 的物化报告");
        assert_eq!(report.logical_expanded_bytes, 10);
        assert_eq!(report.external_links.len(), 1);
    }

    /// 反证（方案② 第一步）：sync 期间续租保活必须**周期性**续租，不是只续一次。10GiB bundle
    /// 传输 ~20min、租约 TTL 60s，只有周期续租（每 <60s 一次）才能让租约覆盖整段传输。撤销循环
    /// （spawn 里只 renew 一次就停）→ 这里只收到 0~1 次 lease、断言失败。
    #[tokio::test]
    async fn lease_keepalive_renews_periodically_until_dropped() {
        let calls = Arc::new(AtomicUsize::new(0));
        let router = Router::new().route(
            "/v1/builds/{id}/lease",
            put({
                let calls = calls.clone();
                move || {
                    let calls = calls.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"leaseUntil": 9_999}))
                    }
                }
            }),
        );
        let manager = ManagerClient::new(spawn(router).await);

        // 50ms 间隔（测试专用小值，替代生产的 30s），存活 350ms 应至少续 3 次。
        let keepalive = LeaseKeepalive::spawn(
            manager,
            "tok_test".into(),
            "job_test".into(),
            std::time::Duration::from_millis(50),
        );
        tokio::time::sleep(std::time::Duration::from_millis(350)).await;
        drop(keepalive);

        let count = calls.load(Ordering::SeqCst);
        assert!(
            count >= 3,
            "续租保活应在存活期内周期续租（实际 {count} 次），而不是只续一次"
        );
    }

    /// 反证（方案② 第二步）：续租被拒（如 LEASE_EXPIRED）时，保活必须置 dead 信号让主流程
    /// fail-fast 打断传输——而不是静默 log 后继续（那样 20min 传输白传）。撤销 `dead_tx.send`
    /// → 这里等不到 dead 信号、超时失败。
    #[tokio::test]
    async fn lease_keepalive_signals_dead_when_renew_is_rejected() {
        let router = Router::new().route(
            "/v1/builds/{id}/lease",
            put(move || async move {
                (
                    StatusCode::GONE,
                    Json(serde_json::json!({"error": "lease expired", "code": "LEASE_EXPIRED"})),
                )
                    .into_response()
            }),
        );
        let manager = ManagerClient::new(spawn(router).await);

        let mut keepalive = LeaseKeepalive::spawn(
            manager,
            "tok_test".into(),
            "job_test".into(),
            std::time::Duration::from_millis(20),
        );

        let rejected = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                keepalive.dead_rx.changed().await.ok();
                if let Some(rejected) = keepalive.dead_rx.borrow().clone() {
                    return rejected;
                }
            }
        })
        .await
        .expect("续租被拒后应在超时内收到 dead 信号");

        assert_eq!(
            rejected.code.as_deref(),
            Some("LEASE_EXPIRED"),
            "dead 信号应保留原始 Rejected.code，实际 {rejected:?}"
        );
        assert_eq!(
            rejected.http_status,
            Some(StatusCode::GONE.as_u16()),
            "dead 信号应保留原始 HTTP status，实际 {rejected:?}"
        );
        assert!(
            rejected.to_string().contains("LEASE_EXPIRED"),
            "dead 信号 Display 应携带拒绝原因，实际 {rejected}"
        );
        keepalive.stop().await;
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "forge-client-test-cli-run-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 测试用的客户端环境诊断：**六个字段全部有值**，好让"某个字段没被接上"当场现形
    /// （下面 `create_build_request_carries_the_client_env_diagnostics` 逐字段断言）。
    fn client_env() -> ClientEnv {
        ClientEnv {
            version: "v9.9.9-test".to_string(),
            platform: Some("macos-arm64".to_string()),
            os_version: Some("macOS 14.5 (23F79)".to_string()),
            git_commit: Some("0123456789abcdef0123456789abcdef01234567".to_string()),
            git_dirty: Some(false),
            invoked_via: "cli",
        }
    }

    fn project() -> ProjectConfig {
        let mut images = std::collections::HashMap::new();
        images.insert(
            "build".to_string(),
            ImageSource::Registry {
                image: "registry.example/build:1".to_string(),
            },
        );
        ProjectConfig {
            min_forge_version: None,
            name: "demo".to_string(),
            manager_url: Some("https://manager.example.com".to_string()),
            zero_config: false, tasks: std::collections::HashMap::new(),
            token: Some("test-token".to_string()),
            images,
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

    // ── 工程级 client.before 钩子（`run_project_before_hook`）─────────────────────
    // 覆盖点对应任务书列出的六条：成功放行 / 非零中止 / 超时中止 / 脚本不存在中止 /
    // （解析期报错已经在 `config::project` 那组测试覆盖，这里只测执行）/ 机器模式
    // stdout 不被污染有单独的进程级集成测试（`tests/machine_output.rs`），这里只验证
    // 本函数对 `Emitter` 两个方法的调用形态本身没有绕开路由（用 `Emitter::human()`
    // 测通过路径即可，`Emitter` 路由的正确性已经在 `cli::output` 自己的测试里钉死，
    // 不在这里重复验证"machine 模式不写 stdout"这件事——本函数完全没有自己的
    // `println!`，所有输出都经过 `emitter.human_stdout`/`emitter.event`，§67：不发明
    // 第二条输出通道）。

    fn hook_project(root: &std::path::Path, spec: crate::config::project::HookSpec) -> ProjectConfig {
        let mut p = project();
        p.hooks = vec![spec];
        let _ = root; // 目前不需要按 root 定制配置，保留参数位以便将来测试需要区分工程。
        p
    }

    fn client_before(script: Vec<Vec<&str>>, timeout_secs: u32) -> crate::config::project::HookSpec {
        crate::config::project::HookSpec {
            on: HookOn::Client,
            phase: HookPhase::Before,
            script: script.into_iter().map(|argv| argv.into_iter().map(str::to_string).collect()).collect(),
            plugin: None,
            action: None,
            timeout_secs,
        }
    }

    /// 🔴 工程级 client.before 钩子插在**并发门禁通过之后**，不是之前——理由是"已经
    /// 知道会被门禁拒绝时，不该还去跑一次可能有副作用/可能很慢的
    /// 钩子脚本"。这条测试锁死这个顺序：先模拟"这个目录已经有一个构建在跑"（拿到
    /// `Registration` 但不 drop 它——`guard` 字段持有的 liveness flock 只要不释放，
    /// 后续 `evaluate_gate` 就会认为那次构建仍然存活，跟生产代码 `execute_resolved` 里
    /// `build_registration` 存活到构建结束是同一个机制），再对同一个目录跑一次带钩子
    /// 的 `execute()`，断言：① 退出码是 `NotReady`（门禁拒绝）；② 钩子的标记文件**没有**
    /// 被创建——证明门禁真的先于钩子执行，而不是钩子先跑完才轮到门禁。
    #[tokio::test]
    async fn execute_并发门禁拒绝时工程级钩子不会被执行() {
        let root = temp_dir("gate-before-hook");
        std::fs::write(root.join("input.txt"), "source").unwrap();
        let hook_marker = root.join("hook-ran");

        let now = crate::pull::observation::unix_millis();
        let gate = crate::build_registry::evaluate_gate(&root, None, now);
        assert!(
            matches!(gate.decision, crate::build_registry::GateDecision::Allow),
            "测试前置条件：第一次（还没有任何构建登记）应该允许，不然下面的门禁拒绝断言没有意义"
        );
        // 不 drop：`_registration.guard` 持有的 liveness flock 要活到测试结束。
        let _registration = gate.register(&root, "job_other_already_running", vec!["other".to_string()]).unwrap();

        let mut project_with_hook = project();
        project_with_hook.hooks = vec![client_before(vec![vec!["touch", hook_marker.to_str().unwrap()]], 5)];

        // manager 不该被打到——门禁应该在提交请求组装之前、更在 manager.submit_build 之前
        // 就拒绝；给一个空路由，真被打到时会拿到 404，间接印证"根本没提交"。
        let manager = ManagerClient::new(spawn(Router::new()).await);

        let code = execute(
            Emitter::human(),
            &run_args(),
            &["true".to_string()],
            None,
            &root,
            &project_with_hook,
            0.4,
            NetworkMode::HttpOnly,
            false,
            &manager,
            None,
        )
        .await
        .unwrap();

        assert_eq!(code, ExitCode::NotReady, "已有并发构建时必须是 NotReady(4)，实际: {code:?}");
        assert!(
            !hook_marker.exists(),
            "并发门禁拒绝时，工程级 client.before 钩子不该被执行——如果这里钩子的标记文件出现了，\
             说明钩子被排在了门禁检查之前，会在明知道要被拒绝时白跑一次钩子"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn run_project_before_hook_未配置时直接放行() {
        let root = temp_dir("before-hook-absent");
        let project = project(); // 没有 hooks
        let no_cancel = tokio_util::sync::CancellationToken::new();
        let result = run_project_before_hook(Emitter::human(), &root, &project, "run_test", &no_cancel).await.unwrap();
        assert!(result.is_none(), "没配置钩子时必须直接放行，不产生任何中止码");
    }

    #[tokio::test]
    async fn run_project_before_hook_成功时放行且清理临时目录() {
        let root = temp_dir("before-hook-success");
        let project = hook_project(&root, client_before(vec![vec!["true"]], 5));
        let no_cancel = tokio_util::sync::CancellationToken::new();
        let result = run_project_before_hook(Emitter::human(), &root, &project, "run_ok", &no_cancel).await.unwrap();
        assert!(result.is_none(), "钩子成功（exit 0）必须放行，不能阻止提交");
        assert!(
            !root.join(".forge/local-actions/_project-before/run_ok").exists(),
            "执行完成后临时的 context.json 目录应该被清理，不留痕迹（这个钩子没有 --resume-hooks 语义）"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn run_project_before_hook_非零退出时中止且未提交() {
        let root = temp_dir("before-hook-nonzero");
        let project = hook_project(&root, client_before(vec![vec!["sh", "-c", "exit 7"]], 5));
        let no_cancel = tokio_util::sync::CancellationToken::new();
        let result = run_project_before_hook(Emitter::human(), &root, &project, "run_fail", &no_cancel).await.unwrap();
        // 「未提交」由函数签名本身保证：这个函数不持有 `ManagerClient`、不发任何网络请求
        // ——它唯一能做的"中止"就是返回 `Some(code)` 让调用方在 `manager.submit_build`
        // 之前就 `return`，没有任何代码路径能绕过这一点去提交 job。
        assert_eq!(result, Some(ExitCode::LocalActionFailed), "非零退出必须是本地失败码 6，不是别的码");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn run_project_before_hook_超时中止() {
        let root = temp_dir("before-hook-timeout");
        // 1 秒超时、脚本睡 30 秒——必须在远小于 30 秒内返回，且返回本地失败码。
        let project = hook_project(&root, client_before(vec![vec!["sleep", "30"]], 1));
        let started = std::time::Instant::now();
        let no_cancel = tokio_util::sync::CancellationToken::new();
        let result = run_project_before_hook(Emitter::human(), &root, &project, "run_timeout", &no_cancel).await.unwrap();
        assert_eq!(result, Some(ExitCode::LocalActionFailed), "超时必须中止，退出码仍是本地失败 6");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(15),
            "必须在槽超时（1s）附近返回，不能等到 sleep 30 自然结束——实际耗时 {:?}",
            started.elapsed()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn run_project_before_hook_脚本不存在时中止() {
        let root = temp_dir("before-hook-missing-binary");
        let project = hook_project(&root, client_before(vec![vec!["forge-test-binary-that-does-not-exist-xyz"]], 5));
        let no_cancel = tokio_util::sync::CancellationToken::new();
        let result = run_project_before_hook(Emitter::human(), &root, &project, "run_missing", &no_cancel).await.unwrap();
        assert_eq!(result, Some(ExitCode::LocalActionFailed), "spawn 失败（程序不存在）也必须是本地失败码 6，不是 panic 或 Infra");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn run_project_before_hook_多步时第一步失败第二步不执行() {
        let root = temp_dir("before-hook-multi-step");
        let marker = root.join("second-step-ran");
        let project = hook_project(&root, client_before(
            vec![vec!["sh", "-c", "exit 1"], vec!["touch", marker.to_str().unwrap()]],
            5,
        ));
        let no_cancel = tokio_util::sync::CancellationToken::new();
        let result = run_project_before_hook(Emitter::human(), &root, &project, "run_multi", &no_cancel).await.unwrap();
        assert_eq!(result, Some(ExitCode::LocalActionFailed));
        assert!(!marker.exists(), "第一步非零退出后，第二步不应该被执行（28 号 §四：首个非零即停）");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 🔴 `cancel` 不是"从不触发的占位 token"，钩子执行期间真的可能被
    /// `execute_resolved` 共享的 `CtrlCWatch` 取消（用户按 Ctrl+C）。这条测试
    /// 反证"取消真的被响应，不是等脚本自己跑完"：脚本睡 30 秒、槽超时给 60 秒（远大于
    /// 我们打算等待的时间），只靠外部 `cancel.cancel()` 在 1 秒后触发；必须在远小于 30
    /// 秒（也远小于 60 秒超时）内返回 `ExitCode::Canceled`，证明触发的是取消路径，不是
    /// 超时路径也不是脚本自然结束。
    ///
    /// 阈值用 20s 而不是"取消后立刻返回"：跟上面`超时中止`那条测试同一个共享执行核
    /// （`hooks::exec`）——取消/超时都走同一套 TERM→（固定宽限）→KILL 收尾时序（`sleep`
    /// 默认收到 TERM 会立即退出，但宽限期本身是这套机制的固定成本，不是按子进程配合
    /// 得多快来动态缩短），实测约 11s，`超时中止` 测试的阈值是 15s，这里用更宽松的 20s
    /// 留边际；真正要拦住的是"忽略取消、傻等 sleep 30 到自然结束"或"傻等 60s 超时"
    /// 这两种笨实现，两者都远超 20s。
    #[tokio::test]
    async fn run_project_before_hook_ctrl_c取消时中止且不等脚本自然结束() {
        let root = temp_dir("before-hook-cancel");
        let project = hook_project(&root, client_before(vec![vec!["sleep", "30"]], 60));
        let cancel = tokio_util::sync::CancellationToken::new();
        let canceller = {
            let cancel = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                cancel.cancel();
            })
        };
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(25),
            run_project_before_hook(Emitter::human(), &root, &project, "run_cancel", &cancel),
        )
        .await
        .expect("忽略取消的笨实现会在这里挂到 30s/60s——25s 超时是拦住它的判据")
        .unwrap();
        assert_eq!(result, Some(ExitCode::Canceled), "Ctrl+C 取消必须是 Canceled(130)，不是本地失败码 6，也不是继续放行");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "必须在共享执行核固定的 TERM 宽限期附近（~11s）返回，不能等到 sleep 30 自然结束或 60s 超时——实际耗时 {:?}",
            started.elapsed()
        );
        canceller.await.unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn effective_submission_keeps_full_plan_and_frozen_runtime_values() {
        let mut project = project();
        project.tasks.insert("sim".into(), crate::config::project::TaskConfig {
            before_script: vec![vec!["prepare".into(), "$literal".into()]],
            script: vec![vec!["build-one".into(), "a b".into()], vec!["check-two".into()]],
            tags: vec!["ios".into()], artifacts: vec!["original.app".into()],
            env: std::collections::HashMap::from([("MODE".into(), "original".into())]),
            ..Default::default()
        });
        let mut args = run_args(); args.tags = vec!["once".into()]; args.artifacts = vec!["once.bin".into()];
        let options = super::super::task::TaskOptions { task: Some("sim".into()), append_before: vec![r#"["extra"]"#.into()], ..Default::default() };
        let effective = super::super::task::resolve_effective(&project, &args, &[], &options).unwrap();
        project.tasks.get_mut("sim").unwrap().script = vec![vec!["changed".into()]];
        project.run.env.insert("MODE".into(), "changed".into());
        let projected = effective.project_for_execution(&project);
        let (image, tag) = image_request(effective.image.as_ref()).unwrap();
        let raw = create_build_request(&projected, effective.wire_command(), effective.config.artifacts.clone(), image, tag,
            "wst_frozen", None, effective.config.relay.enabled, None, "iroh", None, &effective.config.tags, &client_env()).unwrap();
        let request = effective.attach_execution_plan(raw).unwrap();
        let value = serde_json::to_value(&request).unwrap();
        assert_eq!(value["command"], serde_json::json!([]));
        assert_eq!(value["config"]["executionPlan"]["script"], serde_json::json!([["build-one", "a b"], ["check-two"]]));
        assert_eq!(value["config"]["executionPlan"]["beforeScript"], serde_json::json!([["prepare", "$literal"], ["extra"]]));
        assert_eq!(value["config"]["env"]["MODE"], "original");
        assert_eq!(value["config"]["tags"], serde_json::json!(["once"]));
        assert_eq!(value["artifacts"], serde_json::json!(["once.bin"]));
        assert_eq!(value["config"]["image"]["source"], "none");
        let decoded: forge_proto::generated::create_build_request::CreateBuildRequest = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), value);
    }

    /// 🔴 确认项：`cli::task::runnable_rejection` 目前会拒绝带
    /// **task 级**四槽钩子（`[[tasks.X.hooks]]`）的 `forge run --task`——那条拒绝逻辑
    /// 读的是 `effective.config.hooks`，即 `TaskConfig::hooks`。工程级钩子
    /// （`ProjectConfig::hooks`，顶层 `[[hooks]]`）是**完全独立的字段、完全独立的类型**
    /// ——`EffectiveInvocation.config: TaskConfig` 结构上就不含 `ProjectConfig` 的任何
    /// 字段，`runnable_rejection` 因此天然看不见工程级钩子，不会被它误伤，也不会被它
    /// 绕开。这条测试把两者摆在同一个工程里，逐一验证：
    /// ① 只有工程级钩子、task 没有 task 级钩子 ⇒ `forge run --task` **不被拒绝**；
    /// ② task 自己也声明了 task 级钩子 ⇒ 仍然按老逻辑被拒绝（原因是 task 级钩子，
    ///    不是"因为工程级钩子存在"这类不相关的理由）。
    #[test]
    fn runnable_rejection_不受工程级顶层hooks字段影响() {
        let mut project = project();
        project.hooks = vec![crate::config::project::HookSpec {
            on: HookOn::Client,
            phase: HookPhase::Before,
            script: vec![vec!["preflight.sh".into()]],
            plugin: None,
            action: None,
            timeout_secs: 30,
        }];
        project.tasks.insert(
            "no-task-hooks".into(),
            crate::config::project::TaskConfig { script: vec![vec!["true".into()]], ..Default::default() },
        );
        project.tasks.insert(
            "with-task-hooks".into(),
            crate::config::project::TaskConfig {
                script: vec![vec!["true".into()]],
                hooks: vec![crate::config::project::HookSpec {
                    on: HookOn::Client,
                    phase: HookPhase::After,
                    script: vec![vec!["sign.sh".into()]],
                    plugin: None,
                    action: None,
                    timeout_secs: 60,
                }],
                ..Default::default()
            },
        );
        let args = run_args();

        let options_a = super::super::task::TaskOptions { task: Some("no-task-hooks".into()), ..Default::default() };
        let effective_a = super::super::task::resolve_effective(&project, &args, &[], &options_a).unwrap();
        assert!(
            super::super::task::runnable_rejection(&effective_a).is_none(),
            "task 自己没有 task 级钩子时，不该因为工程配置了顶层 [[hooks]] 就被拒绝"
        );

        let options_b = super::super::task::TaskOptions { task: Some("with-task-hooks".into()), ..Default::default() };
        let effective_b = super::super::task::resolve_effective(&project, &args, &[], &options_b).unwrap();
        assert!(
            super::super::task::runnable_rejection(&effective_b).is_none(),
            "48 号 Phase 1 起任务级 client.after 已放行闭环"
        );

        project.tasks.insert(
            "with-runner-hooks".into(),
            crate::config::project::TaskConfig {
                script: vec![vec!["true".into()]],
                hooks: vec![crate::config::project::HookSpec {
                    on: HookOn::Runner,
                    phase: HookPhase::After,
                    script: vec![vec!["sign.sh".into()]],
                    plugin: None,
                    action: None,
                    timeout_secs: 60,
                }],
                ..Default::default()
            },
        );
        let options_c = super::super::task::TaskOptions { task: Some("with-runner-hooks".into()), ..Default::default() };
        let effective_c = super::super::task::resolve_effective(&project, &args, &[], &options_c).unwrap();
        let reason = super::super::task::runnable_rejection(&effective_c);
        assert!(reason.is_some(), "runner 侧钩子仍必须拒绝（等阶段 6 接线）");
        assert!(
            reason.unwrap().contains("声明了 1 个钩子"),
            "拒绝原因应该指向 task 自己的 runner 钩子数量"
        );
    }

    #[test]
    fn effective_legacy_submission_omits_plan_and_does_not_add_task_budget_to_old_argv() {
        let project = project(); let args = run_args();
        let command = vec!["tool".into(), "x".repeat(70_000)];
        let effective = super::super::task::resolve_effective(&project, &args, &command, &Default::default()).unwrap();
        assert!(!effective.needs_execution_plan());
        let projected = effective.project_for_execution(&project);
        let (image, tag) = image_request(effective.image.as_ref()).unwrap();
        let raw = create_build_request(&projected, effective.wire_command(), effective.config.artifacts.clone(), image, tag,
            "wst_legacy", None, false, None, "iroh", None, &effective.config.tags, &client_env()).unwrap();
        let value = serde_json::to_value(effective.attach_execution_plan(raw).unwrap()).unwrap();
        assert_eq!(value["command"], serde_json::json!(command));
        assert!(value["config"].get("executionPlan").is_none(), "必须省略而不是写null/空对象");
    }

    // ── `--hook`/`--append-hook`/`--no-hook`（28 号 §二）真的接到 `resolve_effective`，
    // 不是只在 `cli::task::config_only` 的 dry-run 预览里"看起来生效"——`apply_hook_overrides`
    // 自己的互斥/追加/timeout 语义已经在 `config::project` 里独立测过，这里只验证"接线对了"：
    // `resolve_effective` 真的把这三个 flag 传给了它，结果真的体现在 `effective.config.hooks`
    // 里（后续无论走 dry-run 展示还是走 `pull --task` 真实执行，读的都是这个字段）。

    #[test]
    fn resolve_effective_hook覆盖真的写进了effective_config_hooks() {
        let mut project = project();
        project.tasks.insert(
            "sign".into(),
            crate::config::project::TaskConfig {
                script: vec![vec!["build".into()]],
                hooks: vec![crate::config::project::HookSpec {
                    on: crate::config::project::HookOn::Client,
                    phase: crate::config::project::HookPhase::After,
                    script: vec![vec!["old-export.sh".into()]],
                    plugin: None,
                    action: None,
                    timeout_secs: 300,
                }],
                ..Default::default()
            },
        );
        let args = run_args();
        let options = super::super::task::TaskOptions {
            task: Some("sign".into()),
            hooks: super::super::task::HookOverrideArgs {
                hook: vec![r#"{"on":"client","phase":"after","script":[["new-export.sh"]],"timeout_secs":900}"#.into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let effective = super::super::task::resolve_effective(&project, &args, &[], &options).unwrap();
        assert_eq!(effective.config.hooks.len(), 1);
        assert_eq!(effective.config.hooks[0].script, vec![vec!["new-export.sh".to_string()]], "--hook 应该真的替换掉了配置里的旧脚本");
        assert_eq!(effective.config.hooks[0].timeout_secs, 900);
    }

    #[test]
    fn resolve_effective_append_hook与no_hook也接到resolve_effective() {
        let mut project = project();
        project.tasks.insert(
            "sign".into(),
            crate::config::project::TaskConfig {
                script: vec![vec!["build".into()]],
                hooks: vec![
                    crate::config::project::HookSpec { on: crate::config::project::HookOn::Client, phase: crate::config::project::HookPhase::After, script: vec![vec!["step1".into()]], plugin: None, action: None, timeout_secs: 300 },
                    crate::config::project::HookSpec { on: crate::config::project::HookOn::Runner, phase: crate::config::project::HookPhase::After, script: vec![vec!["sign".into()]], plugin: None, action: None, timeout_secs: 60 },
                ],
                ..Default::default()
            },
        );
        let args = run_args();
        let options = super::super::task::TaskOptions {
            task: Some("sign".into()),
            hooks: super::super::task::HookOverrideArgs {
                append_hook: vec![r#"{"on":"client","phase":"after","script":[["step2"]]}"#.into()],
                no_hook: vec!["runner.after".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let effective = super::super::task::resolve_effective(&project, &args, &[], &options).unwrap();
        assert_eq!(effective.config.hooks.len(), 1, "runner.after 应该被 --no-hook 清空，只剩 client.after 一个槽");
        assert_eq!(effective.config.hooks[0].on, crate::config::project::HookOn::Client);
        assert_eq!(effective.config.hooks[0].script, vec![vec!["step1".to_string()], vec!["step2".to_string()]], "--append-hook 应该在原有步骤后追加");
        assert_eq!(effective.config.hooks[0].timeout_secs, 300, "追加不应该改动原有 timeout");
    }

    #[test]
    fn resolve_effective_hook覆盖互斥错误会冒泡成resolve_effective的错误() {
        let project = project();
        let args = run_args();
        let options = super::super::task::TaskOptions {
            hooks: super::super::task::HookOverrideArgs {
                hook: vec![r#"{"on":"client","phase":"after","script":[["a"]]}"#.into()],
                no_hook: vec!["client.after".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let error = super::super::task::resolve_effective(&project, &args, &["tool".into()], &options).unwrap_err().to_string();
        assert!(error.contains("互斥"), "{error}");
    }

    /// 2026-09-08 复核 F7："--no-hook runner.before 对 before_script 别名失效"——
    /// `HookOverrideArgs::apply` 只操作 `config.hooks`，不知道 `before_script` 的存在；
    /// `normalized_hooks()` 会在 `before_script` 非空时重新合成一个 runner.before
    /// HookSpec。如果 `--no-hook runner.before` 只清 `config.hooks`、不清
    /// `config.before_script`，这个 flag 会看起来成功（不报错）、实际上下一次
    /// `normalized_hooks()` 又把这个槽变回来了——用户完全看不出来。
    #[test]
    fn resolve_effective_no_hook_runner_before连带清空before_script别名() {
        let mut project = project();
        project.tasks.insert(
            "sim".into(),
            crate::config::project::TaskConfig {
                script: vec![vec!["build".into()]],
                before_script: vec![vec!["prepare".into()]],
                ..Default::default()
            },
        );
        let args = run_args();
        let options = super::super::task::TaskOptions {
            task: Some("sim".into()),
            hooks: super::super::task::HookOverrideArgs { no_hook: vec!["runner.before".into()], ..Default::default() },
            ..Default::default()
        };
        let effective = super::super::task::resolve_effective(&project, &args, &[], &options).unwrap();
        assert!(effective.config.before_script.is_empty(), "--no-hook runner.before 必须连带清空 before_script，否则 normalized_hooks() 会把这个槽重新变回来");
        // 反证：不是只清了字段本身看起来空，归一化之后确实没有 runner.before 这个槽了。
        assert!(effective.config.normalized_hooks().unwrap().is_empty(), "归一化之后不该再凭空出现 runner.before");
    }

    /// F7 的反面：`--no-hook` 点名的是别的槽（不是 runner.before）时，`before_script`
    /// 不该被误伤——反证"连带清空"这个修复没有做过头，变成"只要用了 --no-hook 就清空
    /// before_script"这种更笨的实现。
    #[test]
    fn resolve_effective_no_hook其它槽不影响before_script() {
        let mut project = project();
        project.tasks.insert(
            "sim".into(),
            crate::config::project::TaskConfig {
                script: vec![vec!["build".into()]],
                before_script: vec![vec!["prepare".into()]],
                hooks: vec![crate::config::project::HookSpec { on: crate::config::project::HookOn::Client, phase: crate::config::project::HookPhase::After, script: vec![vec!["export".into()]], plugin: None, action: None, timeout_secs: 60 }],
                ..Default::default()
            },
        );
        let args = run_args();
        let options = super::super::task::TaskOptions {
            task: Some("sim".into()),
            hooks: super::super::task::HookOverrideArgs { no_hook: vec!["client.after".into()], ..Default::default() },
            ..Default::default()
        };
        let effective = super::super::task::resolve_effective(&project, &args, &[], &options).unwrap();
        assert_eq!(effective.config.before_script, vec![vec!["prepare".to_string()]], "--no-hook client.after 不该连带清掉 before_script");
    }

    fn run_args() -> RunArgs {
        RunArgs {
            detach: false,
            open: false,
            artifacts: Vec::new(),
            image: None,
            replace: false,
            no_pull: true,
            relay: false,
            no_relay: false,
            force_relay: false,
            wait_timeout: None,
            tags: Vec::new(),
            exclude: Vec::new(),
        }
    }

    #[test]
    fn resolve_relay_enabled_falls_back_to_project_config_when_no_flag_is_passed() {
        let mut proj = project();
        proj.relay.enabled = false;
        assert!(
            !resolve_relay_enabled(&proj, &run_args()),
            "两个 flag 都没传应该读工程配置"
        );

        proj.relay.enabled = true;
        assert!(
            resolve_relay_enabled(&proj, &run_args()),
            "工程配置打开时，没传 flag 不应该被覆盖成关"
        );
    }

    #[test]
    fn resolve_relay_enabled_cli_flag_overrides_project_config_either_direction() {
        let mut proj = project();
        proj.relay.enabled = false;
        let args = RunArgs {
            relay: true,
            ..run_args()
        };
        assert!(
            resolve_relay_enabled(&proj, &args),
            "--relay 应该临时打开，即使工程配置是关的"
        );

        proj.relay.enabled = true;
        let args = RunArgs {
            no_relay: true,
            ..run_args()
        };
        assert!(
            !resolve_relay_enabled(&proj, &args),
            "--no-relay 应该临时关闭，即使工程配置是开的"
        );
    }

    /// docs/design/26 阶段 1（①）：`resolve_tags` 与 `resolve_relay_enabled` 同一优先级
    /// 形状——没传 `--tag` 时读工程配置，是绝大多数（还没接入 tags 调度的现存工程）应该
    /// 走的默认路径。
    #[test]
    fn resolve_tags_falls_back_to_project_config_when_no_flag_is_passed() {
        let mut proj = project();
        proj.tags = vec!["macos".to_string()];
        assert_eq!(
            resolve_tags(&proj, &run_args()),
            vec!["macos".to_string()],
            "没传 --tag 时应该读工程配置的 tags"
        );

        proj.tags = Vec::new();
        assert!(
            resolve_tags(&proj, &run_args()).is_empty(),
            "工程配置本身没有 tags 时不该凭空出现"
        );
    }

    /// `--tag` 是**整体替换**，不是追加——跟 `--artifact` 对 `run.artifacts` 同一覆盖语义
    /// （execute() 里 `if args.artifacts.is_empty() { project... } else { args... }`），
    /// 不是合并成并集。这条测试同时钉住"CLI 传了就完全不看工程配置"这一点：如果实现
    /// 错误地写成合并（`project.tags` ++ `args.tags`），这里会看到工程的 "acme-app-ios"
    /// 也混进结果，断言失败。
    #[test]
    fn resolve_tags_cli_flag_replaces_project_config_entirely_not_merges() {
        let mut proj = project();
        proj.tags = vec!["acme-app-ios".to_string()];
        let args = RunArgs {
            tags: vec!["macos".to_string()],
            ..run_args()
        };
        assert_eq!(
            resolve_tags(&proj, &args),
            vec!["macos".to_string()],
            "--tag 应该整体替换工程配置的 tags，不是追加/合并"
        );
    }

    /// docs/design/26 backlog（2026-09-07 用户点名要的临时排除）：没传 `--exclude` 时
    /// 只用工程配置——绝大多数（没用到这个新 flag 的）现存调用应该走的默认路径。
    #[test]
    fn resolve_exclude_falls_back_to_project_config_when_no_flag_is_passed() {
        let mut proj = project();
        proj.sync.exclude = vec![".git".to_string(), "xcuserdata/**".to_string()];
        let mut expected = vec![".git".to_string(), "xcuserdata/**".to_string()];
        expected.extend(crate::config::project::MANDATORY_SYNC_EXCLUDES.iter().map(|pattern| (*pattern).to_string()));
        assert_eq!(
            resolve_exclude(&proj, &run_args()),
            expected,
            "没传 --exclude 时也必须补不可覆盖的源机私有文件与 Forge 运行期目录"
        );
    }

    /// `--exclude` 是**追加**，不是替换——跟 `--tag`（整体替换）刻意不同的语义，见
    /// `resolve_exclude` 文档注释里的理由（globset 单调收窄）。这条测试同时钉住"CLI 传了
    /// 之后工程配置原有的排除规则必须还在"这一点：如果实现错误地写成替换（复制 `--tag`
    /// 的形状而不是语义），这里会看到 `.git` 从结果里消失，断言失败。
    #[test]
    fn resolve_exclude_cli_flag_appends_to_project_config_not_replaces() {
        let mut proj = project();
        proj.sync.exclude = vec![".git".to_string()];
        let args = RunArgs {
            exclude: vec!["**/Pods/**".to_string()],
            ..run_args()
        };
        let mut expected = vec![".git".to_string(), "**/Pods/**".to_string()];
        expected.extend(crate::config::project::MANDATORY_SYNC_EXCLUDES.iter().map(|pattern| (*pattern).to_string()));
        assert_eq!(
            resolve_exclude(&proj, &args),
            expected,
            "--exclude 应该追加在工程配置之后；内置 Forge 运行期排除仍必须存在于最终规则"
        );
    }

    /// 反证补充：`--exclude` 传多个、工程配置也是多个，两边全部保留、顺序是"配置在前、
    /// flag 在后"——不是只测"一个配置 + 一个 flag"这种最简单的组合，防止实现用某种
    /// 只对单元素成立的写法（比如 `vec![project.sync.exclude.last(), args.exclude[0]]`
    /// 这类明显错误但可能巧合通过单元素测试的写法）。
    #[test]
    fn resolve_exclude_with_multiple_config_entries_and_multiple_flags_keeps_all_of_them() {
        let mut proj = project();
        proj.sync.exclude = vec![".git".to_string(), "xcuserdata/**".to_string()];
        let args = RunArgs {
            exclude: vec!["**/Pods/**".to_string(), "DerivedData/**".to_string()],
            ..run_args()
        };
        let mut expected = vec![
            ".git".to_string(),
            "xcuserdata/**".to_string(),
            "**/Pods/**".to_string(),
            "DerivedData/**".to_string(),
        ];
        expected.extend(crate::config::project::MANDATORY_SYNC_EXCLUDES.iter().map(|pattern| (*pattern).to_string()));
        assert_eq!(resolve_exclude(&proj, &args), expected);
    }

    /// 🔴 team-lead 复核点名的缺口：上面三条测试全部只验证 `resolve_exclude()` 这个纯函数
    /// 算得对不对——它们全部通过，仍然可能"算对了但没有真的赋值回 `project`"，这样三处
    /// 独立消费点（见下方列表）里只有巧合调用到 `resolve_exclude()` 的那个消费点才会用上
    /// 新值，其余两处继续读旧的 `project.sync.exclude`。§㊸ 自查：一个"resolve_exclude
    /// 算对了、但赋值语句被删掉/写错"的更弱实现，能不能通过上面三条？能——它们根本不碰
    /// `project` 本身。这条测试补的正是这个断链：镜像 `run_inner()` 里真实的赋值语句
    /// （不是重新发明一遍合并逻辑），断言赋值**之后** `project.sync.exclude` 就是
    /// `resolve_exclude` 的结果。
    ///
    /// `project.sync.exclude` 是三处独立读取点的唯一真相源，赋值只在 `run_inner()` 里
    /// 发生这一次，三处才能保证读到同一个值：
    ///   ① `sync/orchestrate.rs:51,53` —— workspace-init 请求体的 `syncRules.exclude` +
    ///      由它算出的 `rules_hash`（发给 runner，决定 workspace 要不要重建）
    ///   ② `sync/orchestrate.rs:68` —— 本地 walk 用的 `build_exclude_globset()`
    ///      （决定实际同步哪些文件）
    ///   ③ 本文件 `create_build_request` 里 `"sync": {"exclude": project.sync.exclude}`
    ///      （发给 manager 的 `config.sync.exclude`，manager 用它算官方 `syncRulesHash`）
    /// 将来如果有第四个消费点直接读这个字段，它会自动吃到覆盖后的值，不需要（也不应该）
    /// 在那个新调用点重新做一遍覆盖逻辑。
    #[test]
    fn exclude_override_assignment_reaches_project_sync_exclude_the_shared_source_of_truth() {
        let mut project = project();
        project.sync.exclude = vec![".git".to_string(), "xcuserdata/**".to_string()];
        let args = RunArgs { exclude: vec!["**/Pods/**".to_string()], ..run_args() };

        // 与 `run_inner()` 逐字相同的赋值语句。
        project.sync.exclude = resolve_exclude(&project, &args);

        let mut expected = vec![".git".to_string(), "xcuserdata/**".to_string(), "**/Pods/**".to_string()];
        expected.extend(crate::config::project::MANDATORY_SYNC_EXCLUDES.iter().map(|pattern| (*pattern).to_string()));
        assert_eq!(
            project.sync.exclude,
            expected,
            "project.sync.exclude 赋值之后必须等于 resolve_exclude 的结果——它是三个独立\
             消费点唯一共享的真相源，赋值断链会让部分消费点读到旧值（比没做这个功能更危险）"
        );
    }

    /// `.xcode.env.local` 不能只放 default_exclude：实际 iOS 工程自己声明 `[sync].exclude`
    /// 时默认列表被覆盖。这个测试模拟那种形态，验证唯一有效规则在 tar/local manifest/rules
    /// hash/manager config/runner rules 的共同来源 `project.sync.exclude` 上已经带 local，而同名
    /// 的仓库配置 `.xcode.env` 没有被误伤。
    #[test]
    fn mandatory_excludes_reach_shared_raw_rule_without_excluding_xcode_env() {
        let mut project = project();
        project.sync.exclude = vec![".git".to_string()];
        project.sync.exclude = resolve_exclude(&project, &run_args());

        let set = project.sync.build_exclude_globset().expect("最终同步规则应该能构建 globset");
        assert!(set.is_match(".xcode.env.local"), "源机 Node 绝对路径文件必须进入统一有效规则");
        assert!(!set.is_match(".xcode.env"), "提交进仓库的 .xcode.env 必须继续同步，不能连坐排掉");
        for path in [".forge/outputs/app.apk", ".forge/artifact-cache/leaf", ".forge/future-cache/payload", ".forge/range-probe-cache.json"] {
            assert!(set.is_match(path), "Forge 运行期状态必须进入统一有效规则: {path}");
        }
        assert!(!set.is_match(".forge/config.toml"), "根级控制文件保持既有同步契约");
        for pattern in crate::config::project::MANDATORY_SYNC_EXCLUDES {
            assert_eq!(project.sync.exclude.iter().filter(|p| p.as_str() == *pattern).count(), 1, "强制规则必须幂等，不能因 CLI override 重复改变 syncRulesHash: {pattern}");
        }
    }

    #[test]
    fn create_build_request_carries_the_resolved_relay_enabled_flag_either_way() {
        let proj = project();
        let image = serde_json::json!({"source": "registry", "image": "img:1"});

        let req_off = create_build_request(
            &proj,
            &["true".to_string()],
            vec![],
            image.clone(),
            Some("img:1".to_string()),
            "wst_test",
            None,
            false,
            None,
            "http",
            None,
            &[],
            &client_env(),
        )
        .unwrap();
        let value_off = serde_json::to_value(&req_off).unwrap();
        assert_eq!(
            value_off["config"]["relay"]["enabled"], false,
            "relay_enabled=false 应该原样反映进请求体，不是被省略掉"
        );

        let req_on = create_build_request(
            &proj,
            &["true".to_string()],
            vec![],
            image,
            Some("img:1".to_string()),
            "wst_test",
            None,
            true,
            None,
            "http",
            None,
            &[],
            &client_env(),
        )
        .unwrap();
        let value_on = serde_json::to_value(&req_on).unwrap();
        assert_eq!(value_on["config"]["relay"]["enabled"], true);
    }

    /// docs/design/26 阶段 1（①）：tags 必须真的进请求体的 `config.tags`，不是接了个
    /// schema 字段却没人填值——同 `create_build_request_carries_the_resolved_relay_enabled_flag_either_way`
    /// 同一形状的回归（撤销 `create_build_request` 里 `"tags": tags` 那一行 → 这里断言失败）。
    #[test]
    fn create_build_request_carries_the_resolved_tags() {
        let proj = project();
        let image = serde_json::json!({"source": "registry", "image": "img:1"});

        let req = create_build_request(
            &proj,
            &["true".to_string()],
            vec![],
            image.clone(),
            Some("img:1".to_string()),
            "wst_test",
            None,
            false,
            None,
            "http",
            None,
            &["macos".to_string(), "acme-app-ios".to_string()],
            &client_env(),
        )
        .unwrap();
        let value = serde_json::to_value(&req).unwrap();
        assert_eq!(value["config"]["tags"], serde_json::json!(["macos", "acme-app-ios"]));

        // 反证：空 tags 不该在最终序列化时留下一个空数组字段（`skip_serializing_if`
        // 生效）——现存不用 tags 的调用不该在请求体里凭空多出一个字段。
        let req_empty = create_build_request(
            &proj, &["true".to_string()], vec![], image, Some("img:1".to_string()), "wst_test", None,
            false, None, "http", None, &[], &client_env(),
        )
        .unwrap();
        let value_empty = serde_json::to_value(&req_empty).unwrap();
        assert!(
            value_empty["config"].get("tags").is_none(),
            "空 tags 应该被 skip_serializing_if 整体省略，不该序列化成一个空数组字段: {value_empty:?}"
        );
    }

    /// 反证（任务 1，auditor 复核发现的缺口）：`submittedByHostname`/`transport`/
    /// `clientEndpointId` 三个展示字段必须真的进请求体，不是接了个 schema 字段却没人填值。
    /// 撤销 `create_build_request` 里任意一个字段的赋值 → 这里对应断言失败。
    #[test]
    fn create_build_request_carries_the_three_display_fields_when_provided() {
        let proj = project();
        let image = serde_json::json!({"source": "registry", "image": "img:1"});

        let req = create_build_request(
            &proj,
            &["true".to_string()],
            vec![],
            image,
            Some("img:1".to_string()),
            "wst_test",
            None,
            false,
            Some("mac-dev1".to_string()),
            "iroh",
            Some("ep_abc123"),
            &[],
            &client_env(),
        )
        .unwrap();
        let value = serde_json::to_value(&req).unwrap();
        assert_eq!(value["submittedByHostname"], "mac-dev1");
        assert_eq!(value["transport"], "iroh");
        assert_eq!(value["clientEndpointId"], "ep_abc123");
    }

    #[test]
    fn create_build_request_injects_client_artifact_encodings_unless_explicitly_set() {
        let proj = project();
        let image = serde_json::json!({"source": "registry", "image": "img:1"});

        let req = create_build_request(
            &proj,
            &["true".to_string()],
            vec![],
            image.clone(),
            Some("img:1".to_string()),
            "wst_test",
            None,
            false,
            None,
            "iroh",
            None,
            &[],
            &client_env(),
        )
        .unwrap();
        let value = serde_json::to_value(&req).unwrap();
        assert_eq!(
            value["config"]["env"][forge_proto::artifact_encoding::FORGE_CLIENT_ARTIFACT_ENCODINGS_ENV],
            forge_proto::artifact_encoding::default_supported_artifact_encodings(),
            "未显式配置时必须自动注入客户端产物编码能力环境变量"
        );

        // 反证：用户显式设置了该环境变量（如空串或 identity 用于灰度关闭）时绝不覆盖。
        let mut explicit_proj = project();
        explicit_proj.run.env.insert(
            forge_proto::artifact_encoding::FORGE_CLIENT_ARTIFACT_ENCODINGS_ENV.to_string(),
            "identity".to_string(),
        );
        let req_explicit = create_build_request(
            &explicit_proj,
            &["true".to_string()],
            vec![],
            image,
            Some("img:1".to_string()),
            "wst_test",
            None,
            false,
            None,
            "iroh",
            None,
            &[],
            &client_env(),
        )
        .unwrap();
        let value_explicit = serde_json::to_value(&req_explicit).unwrap();
        assert_eq!(
            value_explicit["config"]["env"][forge_proto::artifact_encoding::FORGE_CLIENT_ARTIFACT_ENCODINGS_ENV],
            "identity",
            "显式配置的 FORGE_CLIENT_ARTIFACT_ENCODINGS 必须原样保留，不得被默认值覆盖"
        );
    }

    /// 任务 4（2026-09-16）：六个**客户端环境诊断**字段必须真的进请求体，不是接了 schema
    /// 字段却没人填值。跟上面那条"三个展示字段"同一形状的反证：撤销
    /// `create_build_request` 里任意一个字段的赋值 ⇒ 这里对应那一条断言失败。
    #[test]
    fn create_build_request_carries_the_client_env_diagnostics() {
        let proj = project();
        let image = serde_json::json!({"source": "registry", "image": "img:1"});
        let env = client_env();

        let req = create_build_request(
            &proj,
            &["true".to_string()],
            vec![],
            image,
            Some("img:1".to_string()),
            "wst_test",
            None,
            false,
            None,
            "http",
            None,
            &[],
            &env,
        )
        .unwrap();
        let value = serde_json::to_value(&req).unwrap();
        assert_eq!(value["clientVersion"], "v9.9.9-test");
        assert_eq!(value["clientPlatform"], "macos-arm64");
        assert_eq!(value["clientOsVersion"], "macOS 14.5 (23F79)");
        assert_eq!(value["clientGitCommit"], env.git_commit.clone().unwrap());
        assert_eq!(value["clientGitDirty"], false);
        assert_eq!(value["clientInvokedVia"], "cli");
    }

    /// 🔴 **回归守卫（2026-09-16，qa 真机发现的缺陷）**：在**真 git 仓库**上跑
    /// `local_git_snapshot`，一个 tracked 文件都没动、只有 `.forge/` 与 `build/` 里的产物
    /// （都被 `.gitignore` 挡住）时，`dirty` 必须是 **`Some(false)`**，一路带到提交请求体的
    /// `clientGitDirty` 也必须是 `false`。
    ///
    /// 【它守的是哪一层】`gitlocal::status::tests::a_clean_tree_with_gitignored_artifacts_is_not_dirty`
    /// 守的是"判据本身对不对"；**这条守的是"这个调用点选对了判据没有"**——qa 发现的缺陷正是
    /// 消费方把 `is_empty()` 当成了"干不干净"，判据修好而调用点没跟着改的话，缺陷原样还在。
    /// 两条各自能独立红（把 `local_git_snapshot` 里的 `has_uncommitted_changes()` 换回
    /// `is_empty()` ⇒ 只有这一条红）。
    ///
    /// 【三个状态一起钉】干净 / 真有改动 / 非 git 目录——正是 qa 那张四档对照表里的三种取值域，
    /// 少任何一档都会给"恒 true"或"恒 false"的实现留下活路。
    #[tokio::test]
    async fn local_git_snapshot_reports_clean_on_a_clean_tree_with_gitignored_artifacts() {
        let dir = temp_dir("local-git-snapshot");
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .status()
                .expect("git 应该能跑起来");
            assert!(status.success(), "git {args:?} 应该成功");
        };
        git(&["init", "-q"]);
        std::fs::write(dir.join(".gitignore"), ".forge/\nbuild/\n").unwrap();
        std::fs::write(dir.join("main.kt"), "fun main() {}").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);

        // forge 跑过之后磁盘上的样子（它自己写的日志/state + 一份构建产物），全是 gitignored。
        std::fs::create_dir_all(dir.join(".forge/logs")).unwrap();
        std::fs::write(dir.join(".forge/logs/job_abc.log"), "log\n").unwrap();
        std::fs::create_dir_all(dir.join("build")).unwrap();
        std::fs::write(dir.join("build/out.bin"), "artifact").unwrap();

        // ① 干净树 ⇒ 不脏（这一档在修复前恒为 true，qa 的真机数据就是它）。
        let snapshot = local_git_snapshot(&dir).await;
        assert!(snapshot.head.is_some(), "真 git 仓库应该能读到 HEAD：{snapshot:?}");
        assert_eq!(
            snapshot.dirty,
            Some(false),
            "工作树干净（变化全在被 gitignore 挡住的文件里）⇒ dirty 必须是 Some(false)，\
             **不是 Some(true)、也不是 None**（None 是「没测出来」，那是非 git 工程才该有的值）：{snapshot:?}"
        );
        // 一路带到请求体里的值也要是 false（装配层不许把它压平或反转）。
        assert_eq!(client_env_for_submission(&snapshot).git_dirty, Some(false));

        // ② 真有未提交改动 ⇒ 脏（否则"恒 false"的实现也能过 ①）。
        std::fs::write(dir.join("main.kt"), "fun main() { println(1) }").unwrap();
        let snapshot = local_git_snapshot(&dir).await;
        assert_eq!(snapshot.dirty, Some(true), "改了 tracked 文件 ⇒ 必须判脏：{snapshot:?}");
        git(&["checkout", "-q", "--", "main.kt"]);

        // ③ 非 git 目录 ⇒ None（"没测出来"，与"干净"是两回事——这条挡住"压平成 false"的实现）。
        let plain = temp_dir("local-git-snapshot-nongit");
        let snapshot = local_git_snapshot(&plain).await;
        assert_eq!(snapshot.dirty, None, "非 git 目录必须如实给 None，而不是 false：{snapshot:?}");
        assert_eq!(snapshot.head, None, "非 git 目录没有 HEAD：{snapshot:?}");

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&plain);
    }

    /// 🔴 装配函数必须把 `git.dirty` **原样**带过去，不压平（`None` 还是 `None`）。
    ///
    /// 【为什么这条不能被上面那条替代】上面那条测的是 `create_build_request` 拿到一个**显式
    /// 构造好的** `ClientEnv` 之后原样传下去；它证明不了装配那一刻有没有被压平。一个在装配处
    /// 写 `git_dirty: Some(git.dirty.unwrap_or(false))` 的实现能让上一条测试全绿（那条自己
    /// 构造 env），而线上每一个非 git 工程的工作目录都会被显示成「代码干净」。
    /// 这正是本仓库反复出现的形状：**错了但什么都不响**，只有"把两处分开测"才抓得到。
    #[test]
    fn client_env_for_submission_keeps_git_dirty_unflattened() {
        // ① 非 git 工程 / git 层不可用：两个 git 字段都是 None。
        let env = client_env_for_submission(&LocalGitSnapshot::default());
        println!(
            "非 git 目录的装配结果: version={:?} platform={:?} os={:?} commit={:?} dirty={:?}",
            env.version, env.platform, env.os_version, env.git_commit, env.git_dirty
        );
        assert_eq!(
            env.git_dirty, None,
            "没测出来时必须还是 None——压成 Some(false) 会让详情页把「不是 git 仓库」显示成「代码干净」"
        );
        assert_eq!(env.git_commit, None);
        // ② 客户端本地一定能确定的两项必须真的有值——**否则一个「什么都不传」的退化实现也能
        //    通过 ①**（它同样满足"没有把 None 压平"）。
        assert_eq!(env.version, env!("FORGE_VERSION"));
        assert_eq!(env.invoked_via, "cli");
        // ③ 系统侧两项与本机独立调用一次的结果一致：挡住"硬编码 None"这类退化。
        //    （两次调用取的是同一台机器的同一个值，比较是确定的。）
        assert_eq!(env.os_version, crate::hostinfo::os_version());
        assert_eq!(env.platform, crate::cli::update::release_platform().ok());
        // ④ 真的脏、也真的有 head 时如实带过去——证明前面那些 None 不是"永远给 None"。
        let env = client_env_for_submission(&LocalGitSnapshot {
            head: Some("abc123".to_string()),
            dirty: Some(true),
        });
        assert_eq!(env.git_commit.as_deref(), Some("abc123"));
        assert_eq!(env.git_dirty, Some(true));
    }

    /// 🔴 `clientGitDirty` 的 **null 与 false 必须分辨得开**：这一列在详情页上是「未记录」和
    /// 「干净」两句不同的话。一个把 `Option<bool>` 提前 `unwrap_or(false)` 压平的实现能通过
    /// 上面那条测试（那里六个字段都设了值），**只有这条能抓住它**——而压平之后的后果是：
    /// 一个根本不是 git 仓库的工作目录，在页面上显示成"代码是干净的"。
    /// 这正是 §㉞ 那一类"最危险的缺陷不是什么都不说，是说了但说错了"。
    ///
    /// 同一形状的另外五个字段（platform/osVersion/gitCommit 取不到时）也必须如实为 null，
    /// 不能填一个占位字符串——一并钉在这里。
    #[test]
    fn create_build_request_keeps_client_env_fields_null_when_they_could_not_be_measured() {
        let proj = project();
        let image = serde_json::json!({"source": "registry", "image": "img:1"});
        // 非 git 工程 / 平台识别失败 / 读不到系统版本时的真实形态：`git_dirty: None`
        // （**不是 Some(false)**），其余取不到的字段都是 None。
        let env = ClientEnv {
            platform: None,
            os_version: None,
            git_commit: None,
            git_dirty: None,
            ..client_env()
        };

        let req = create_build_request(
            &proj,
            &["true".to_string()],
            vec![],
            image,
            Some("img:1".to_string()),
            "wst_test",
            None,
            false,
            None,
            "http",
            None,
            &[],
            &env,
        )
        .unwrap();
        let value = serde_json::to_value(&req).unwrap();
        // 先打原始事实再断言（探针坏了才看得出来）。
        println!("取不到时的客户端环境字段: {value}");
        // ⚠️ 这里断言的是"**不是 false**"，不是"显式传了 null"：typify 为可空字段生成的是
        // `#[serde(skip_serializing_if = "Option::is_none")]` ⇒ `None` 时这个键在 wire 上被
        // **整个省略**（实测生成的 struct，不是推测）。省略与显式 null 对 manager 是同一件事
        // （zod 那侧是 `.nullable().optional()`，路由里 `?? null`），落库都是 NULL。
        // 真正要挡住的是另一件事：`client_git_dirty` 变成 `false`——那在详情页上是"干净"，
        // 而事实是"没测出来"。
        for key in ["clientPlatform", "clientOsVersion", "clientGitCommit", "clientGitDirty"] {
            assert!(
                value[key].is_null(),
                "{key} 取不到时不能是 false/空串（`skip_serializing_if` 会让它整个缺席，`is_null()` 对缺席与显式 null 都为真）——实际 {value:?}"
            );
        }
        // 反证：能在客户端本地确定的值仍然要在（否则上面那条断言可以被一个"什么都不传"的
        // 实现满足，而那会让详情页永远显示不出 client 版本）。
        assert_eq!(value["clientVersion"], "v9.9.9-test");
        assert_eq!(value["clientInvokedVia"], "cli");
    }

    #[test]
    fn declared_transport_maps_network_mode_to_iroh_or_http() {
        assert_eq!(declared_transport(&NetworkMode::HttpOnly), "http");
        assert_eq!(declared_transport(&NetworkMode::IrohOnly), "iroh");
        assert_eq!(declared_transport(&NetworkMode::PreferIroh), "iroh");
    }

    /// 反证 D3 #2：runner 一直不分配时，`wait_for_runner` 应在配置的超时后返回 `TimedOut`
    /// 而非无限挂起。撤销超时检查 → 该测试会挂死（无限循环）。
    #[tokio::test]
    async fn wait_for_runner_times_out_when_runner_never_assigned() {
        let router = Router::new().route(
            "/v1/builds/{id}",
            get(|| async move {
                Json(serde_json::json!({
                    "jobId": "job_test1", "project": "demo", "command": ["true"], "artifacts": [],
                    "status": "waiting", "timeline": {"createdAt": 1},
                    "jobSecret": "secret1", "runner": null,
                    "workspaceQueuePosition": 3, "runnerQueuePosition": null,
                    "etaSeconds": null, "uncertainSince": null, "syncStats": null,
                    "allocationStats": null, "executionStats": null,
                    "error": null, "errorCode": null, "jobSecretExpiresAt": null
                }))
            }),
        );
        let manager = ManagerClient::new(spawn(router).await);
        let outcome = wait_for_runner(
            Emitter::human(),
            &manager,
            "dev-token",
            "job_test1",
            Some(std::time::Duration::from_secs(1)),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(
            matches!(outcome, WaitForRunnerOutcome::TimedOut { waited_secs: 1 }),
            "runner 一直不分配时应该超时返回 TimedOut，实际 {outcome:?}"
        );
    }

    /// 反证 D3 主路径：runner 在排队期间被分配后，`wait_for_runner` 应返回 `Assigned`。
    #[tokio::test]
    async fn wait_for_runner_returns_assigned_when_runner_appears() {
        let calls = Arc::new(AtomicUsize::new(0));
        let router = Router::new().route(
            "/v1/builds/{id}",
            get({
                let calls = calls.clone();
                move || {
                    let calls = calls.clone();
                    async move {
                        let n = calls.fetch_add(1, Ordering::SeqCst);
                        if n < 2 {
                            Json(serde_json::json!({
                                "jobId": "job_test1", "project": "demo", "command": ["true"], "artifacts": [],
                                "status": "waiting", "timeline": {"createdAt": 1},
                                "jobSecret": "secret1", "runner": null,
                                "workspaceQueuePosition": 1, "runnerQueuePosition": null,
                                "etaSeconds": null, "uncertainSince": null, "syncStats": null,
                                "allocationStats": null, "executionStats": null,
                                "error": null, "errorCode": null, "jobSecretExpiresAt": null
                            }))
                        } else {
                            Json(serde_json::json!({
                                "jobId": "job_test1", "project": "demo", "command": ["true"], "artifacts": [],
                                "status": "leased", "timeline": {"createdAt": 1},
                                "jobSecret": "secret1",
                                "runner": {"id": "run_test1", "name": "runner-a", "httpUrl": "http://unused"},
                                "workspaceQueuePosition": null, "runnerQueuePosition": null,
                                "etaSeconds": null, "uncertainSince": null, "syncStats": null,
                                "allocationStats": null, "executionStats": null,
                                "error": null, "errorCode": null, "jobSecretExpiresAt": null
                            }))
                        }
                    }
                }
            }),
        );
        let manager = ManagerClient::new(spawn(router).await);
        let outcome = wait_for_runner(Emitter::human(), &manager, "dev-token", "job_test1", None, &tokio_util::sync::CancellationToken::new()).await.unwrap();
        assert!(
            matches!(outcome, WaitForRunnerOutcome::Assigned(_)),
            "runner 分配后应该返回 Assigned，实际 {outcome:?}"
        );
    }

    /// 批次三反证：`wait_for_runner` 消费的是调用方传入的共享 `CancellationToken`（不再
    /// 局部注册 `ctrl_c()`），用直接构造 token 模拟"某处收到 SIGINT 后 cancel() 被调用"，
    /// 不发真实 OS 信号——真实信号是进程级的，在共享 790+ 测试的同一个测试二进制里发送
    /// 会波及其它并发跑着、也可能持有自己的 `CtrlCWatch` 的用例（见 `CtrlCWatch` 文档）；
    /// 跨进程/真实信号的端到端验证走 team-lead 转来的复核探针，一次性人工跑，不留作
    /// 永久用例——这里测的是"select! 分支接对了没有"这件事本身，跟 tokio 信号机制是否
    /// 正确无关（那是库的责任，不是这次改动要覆盖的范围）。
    ///
    /// §㊸ 反证：manager 一直返回 `waiting`（不分配 runner），`wait_timeout` 给一个足够长
    /// （30s）的值——"忽略 cancel、只靠 wait_timeout 退出"这种笨实现会让这条测试跑 30 秒
    /// 才通过，下面的耗时断言就是拦住它的那道判据。
    #[tokio::test]
    async fn wait_for_runner_cancel_token_returns_canceled_without_waiting_for_timeout() {
        let router = Router::new().route(
            "/v1/builds/{id}",
            get(|| async {
                Json(serde_json::json!({
                    "jobId": "job_test1", "project": "demo", "command": ["true"], "artifacts": [],
                    "status": "waiting", "timeline": {"createdAt": 1},
                    "jobSecret": "secret1", "runner": null,
                    "workspaceQueuePosition": 1, "runnerQueuePosition": null,
                    "etaSeconds": null, "uncertainSince": null, "syncStats": null,
                    "allocationStats": null, "executionStats": null,
                    "error": null, "errorCode": null, "jobSecretExpiresAt": null
                }))
            }),
        );
        let manager = ManagerClient::new(spawn(router).await);
        let cancel = tokio_util::sync::CancellationToken::new();
        let canceller = {
            let cancel = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                cancel.cancel();
            })
        };
        let started = std::time::Instant::now();
        let outcome = wait_for_runner(
            Emitter::human(),
            &manager,
            "dev-token",
            "job_test1",
            Some(std::time::Duration::from_secs(30)),
            &cancel,
        )
        .await
        .unwrap();
        assert!(matches!(outcome, WaitForRunnerOutcome::Canceled), "实际: {outcome:?}");
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "cancel 应该几乎立刻生效，不该等到 30s 的 wait_timeout: {:?}",
            started.elapsed()
        );
        canceller.await.unwrap();
    }

    fn snapshot(status: &str) -> serde_json::Value {
        serde_json::json!({
            "jobId": "job_test1",
            "project": "demo",
            "command": ["true"],
            "artifacts": [],
            "status": status,
            "timeline": {"createdAt": 1, "promotedAt": null, "readyAt": null, "assignedAt": null, "startedAt": null, "finishedAt": null},
            "jobSecret": "secret1",
            "runner": {"id": "run_test1", "name": "runner-a", "httpUrl": "http://unused"},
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
        })
    }

    /// 批次三反证（同上一条同一理由：直接构造 token，不发真实信号）：`wait_and_stream_logs`
    /// 在**还没观测到 running**的轮询阶段（这里用 `queued` 卡住，永远不会自然推进到
    /// running/终态）收到 cancel，必须返回 `UserStoppedWatching` 且不等到某个更长的默认
    /// 超时——manager 永远返回 `queued` 这件事本身就是"笨实现只靠轮询自然结束"的反证：
    /// 忽略 cancel 的实现在这里会**永远卡住**，不是"慢"，是测试直接挂死（更强的判据）。
    #[tokio::test]
    async fn wait_and_stream_logs_cancel_while_polling_before_running_stops_watching() {
        let manager = ManagerClient::new(
            spawn(Router::new().route("/v1/builds/{id}", get(|| async { Json(snapshot("queued")) }))).await,
        );
        let cancel = tokio_util::sync::CancellationToken::new();
        let canceller = {
            let cancel = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                cancel.cancel();
            })
        };
        let started = std::time::Instant::now();
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            wait_and_stream_logs(
                Emitter::human(),
                &NetworkMode::HttpOnly,
                false,
                &manager,
                "dev-token",
                "http://unused",
                "run_test1",
                "job_test1",
                "secret1",
                false,
                &cancel,
            ),
        )
        .await
        .expect("忽略 cancel 的笨实现会在这里永远卡住轮询——5s 超时就是拦住它的判据")
        .unwrap();
        assert!(matches!(outcome, WaitAndStreamOutcome::UserStoppedWatching), "实际: {outcome:?}");
        assert!(started.elapsed() < std::time::Duration::from_millis(500), "耗时: {:?}", started.elapsed());
        canceller.await.unwrap();
    }

    /// 反证（与上一条同源，覆盖 running 分支而不是轮询分支）：日志正在实时流式传输
    /// （`/v1/jobs/{id}/logs` 故意挂住 30s 模拟"构建还在跑、日志还在来"）时收到 cancel，
    /// 必须立刻停止观察并返回，不等日志流自己结束——耗时断言拦住"没有真正取消 in-flight
    /// 请求"的笨实现。
    #[tokio::test]
    async fn wait_and_stream_logs_cancel_during_running_log_stream_stops_watching_promptly() {
        let runner = spawn(
            Router::new().route(
                "/v1/jobs/{id}/logs",
                get(|| async {
                    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    (StatusCode::OK, "").into_response()
                }),
            ),
        )
        .await;
        let manager =
            ManagerClient::new(spawn(Router::new().route("/v1/builds/{id}", get(|| async { Json(snapshot("running")) }))).await);
        let cancel = tokio_util::sync::CancellationToken::new();
        let canceller = {
            let cancel = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                cancel.cancel();
            })
        };
        let started = std::time::Instant::now();
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            wait_and_stream_logs(
                Emitter::human(),
                &NetworkMode::HttpOnly,
                false,
                &manager,
                "dev-token",
                &runner,
                "run_test1",
                "job_test1",
                "secret1",
                false,
                &cancel,
            ),
        )
        .await
        .expect("忽略 cancel 的笨实现会在这里等满 30s 的假日志流——5s 超时就是拦住它的判据")
        .unwrap();
        assert!(matches!(outcome, WaitAndStreamOutcome::UserStoppedWatching), "实际: {outcome:?}");
        assert!(started.elapsed() < std::time::Duration::from_millis(500), "耗时: {:?}", started.elapsed());
        canceller.await.unwrap();
    }

    /// 反证（诚实边界）：首次查询就已经是终态时，cancel 不该报成
    /// `UserStoppedWatching`（"已停止查看构建进度——构建仍在远端运行"在这个分支上是假话，
    /// 这个分支恰恰因为已经终态才会走到）——必须原样返回那个已经拿到手的权威终态。
    ///
    /// 🔴 **2026-09-09 更正（同 `execute_cancel_during_pre_sync_renew_lease_calls_
    /// abandon_job` 那条 CI 事故同一根因，这里是主动排查出来的，不是 CI 撞出来的）**：
    /// 原来"sleep 100ms 再 cancel"的定时注入有一个这条测试特有的、比 #1/#2 更隐蔽的
    /// 风险——如果 `cancel` 在 `manager.get_build(...)`（查询构建状态，瞬时响应）**解出
    /// 之前**就生效，第一个循环顶部那个 `tokio::select! { cancel.cancelled(), get_build }`
    /// 会直接选中 cancel，函数返回 `UserStoppedWatching`——**而不是本条测试断言的
    /// `Terminal(Succeeded)`**：这不是"提前退出、反证报错"那种响亮失败，是**换了一个
    /// 分支、断言从 `match` 的 `other => panic!` 臂报错**，本质上是同一类"慢机器上测的
    /// 不是声称要测的东西"。改成事件驱动：把通知锚定在 `/v1/jobs/{id}/logs`（`#6` 真正
    /// racing 的那个端点）——**只有 `get_build` 先正常解出「succeeded」、代码判定终态、
    /// 真的发出了 `/logs` 请求，这个 handler 才可能被调用**，`cancel` 在那之前从未被
    /// 触发，`get_build` 结构上不可能被抢跑。
    #[tokio::test]
    async fn wait_and_stream_logs_cancel_when_snapshot_already_terminal_returns_the_known_terminal_outcome() {
        let reached_logs = Arc::new(tokio::sync::Notify::new());
        let runner = spawn(
            Router::new().route(
                "/v1/jobs/{id}/logs",
                get({
                    let reached_logs = reached_logs.clone();
                    move || {
                        let reached_logs = reached_logs.clone();
                        async move {
                            reached_logs.notify_one();
                            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                            (StatusCode::OK, "").into_response()
                        }
                    }
                }),
            ),
        )
        .await;
        let manager =
            ManagerClient::new(spawn(Router::new().route("/v1/builds/{id}", get(|| async { Json(snapshot("succeeded")) }))).await);
        let cancel = tokio_util::sync::CancellationToken::new();
        let canceller = {
            let cancel = cancel.clone();
            let reached_logs = reached_logs.clone();
            tokio::spawn(async move {
                reached_logs.notified().await;
                cancel.cancel();
            })
        };
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            wait_and_stream_logs(
                Emitter::human(),
                &NetworkMode::HttpOnly,
                false,
                &manager,
                "dev-token",
                &runner,
                "run_test1",
                "job_test1",
                "secret1",
                false,
                &cancel,
            ),
        )
        .await
        .expect("5s 超时判据同上")
        .unwrap();
        match outcome {
            WaitAndStreamOutcome::Terminal(t) => assert_eq!(t.status, BuildSnapshotStatus::Succeeded),
            other => panic!("已经终态时 Ctrl+C 不该报成 UserStoppedWatching（那句提示在这个分支上是假话），实际: {other:?}"),
        }
        canceller.await.unwrap();
    }

    /// 批次三阶段表 ⑥（ab-reviewer 复核发现的真缺口）：终态回放分支的
    /// `tokio::select! { cancel.cancelled(), select_transport(...) }` 那个分支本身。
    ///
    /// 🔴 之前这一格标了"够不到"，理由是 `NetworkMode::HttpOnly` 下 `select_transport`
    /// 同步返回、没有真实 await 点——**这个理由本身是对的，但生产默认是 `NetworkMode::
    /// IrohOnly`（`config/global.rs` 的 `#[default]`），不是 `HttpOnly`**——"够不到"只在
    /// 生产不用的那个形态下成立，是一次没问"生产走哪条"就下结论的假绿（§74）。
    ///
    /// 换成 `IrohOnly` 之后，`select_transport` 走 `connect_iroh(...)`，第一个真实网络调用
    /// 是 `manager.device_network_parameters(...)`（`GET /v1/devices/me/network-parameters`，
    /// 参照 `network::select::tests::select_transport_prefer_falls_back_and_iroh_only_errors`
    /// 已经验证过这条路径在这台机器上能正常走到——`EndpointIdentity::load_or_create` 会用
    /// 真实 `~/.forge/endpoint-secret.key`，不存在就现生成一个，跟那条既有测试同一个既定
    /// 取舍，不是这次新引入）——把这个端点挂住，逼 cancel 赢一场有真实 await 点的竞速。
    ///
    /// 🔴 用事件驱动而不是定时注入：跟 `wait_and_stream_logs_cancel_when_snapshot_already_
    /// terminal_returns_the_known_terminal_outcome` 同一个理由——`cancel` 必须在
    /// `manager.get_build(...)` 先正常解出「succeeded」之后才生效，否则会在慢机器上被
    /// 第一循环顶部那个 get_build racing 分支抢先捕获，返回 `UserStoppedWatching` 而不是
    /// 本条断言的 `Terminal(Succeeded)`。通知锚定在 network-parameters 这个端点——
    /// 只有 get_build 先解出、判定终态、真的发起了 `connect_iroh` 请求，这个 handler
    /// 才可能被调用。
    #[tokio::test]
    async fn wait_and_stream_logs_cancel_while_connecting_iroh_for_terminal_replay() {
        let reached_network_params = Arc::new(tokio::sync::Notify::new());
        let manager = ManagerClient::new(
            spawn(
                Router::new()
                    .route("/v1/builds/{id}", get(|| async { Json(snapshot("succeeded")) }))
                    .route(
                        "/v1/devices/me/network-parameters",
                        get({
                            let reached_network_params = reached_network_params.clone();
                            move || {
                                let reached_network_params = reached_network_params.clone();
                                async move {
                                    reached_network_params.notify_one();
                                    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                                    Json(serde_json::json!({}))
                                }
                            }
                        }),
                    ),
            )
            .await,
        );
        let cancel = tokio_util::sync::CancellationToken::new();
        let canceller = {
            let cancel = cancel.clone();
            let reached_network_params = reached_network_params.clone();
            tokio::spawn(async move {
                reached_network_params.notified().await;
                cancel.cancel();
            })
        };
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            wait_and_stream_logs(
                Emitter::human(),
                &NetworkMode::IrohOnly,
                false,
                &manager,
                "dev-token",
                "http://unused",
                "run_test1",
                "job_test1",
                "secret1",
                false,
                &cancel,
            ),
        )
        .await
        .expect("忽略 cancel 的笨实现会在这里挂住 30s——5s 超时是拦住它的判据")
        .unwrap();
        match outcome {
            WaitAndStreamOutcome::Terminal(t) => assert_eq!(t.status, BuildSnapshotStatus::Succeeded),
            other => panic!("已经终态时 Ctrl+C 不该报成 UserStoppedWatching，实际: {other:?}"),
        }
        canceller.await.unwrap();
    }

    /// 批次三阶段表 ⑦（ab-reviewer 复核发现的真缺口，与上一条同一根因）：running 分支的
    /// `tokio::select! { cancel.cancelled(), select_transport(...) }`——同样换成
    /// `NetworkMode::IrohOnly` + 挂住 network-parameters（同样事件驱动：虽然这条测试的
    /// `#4`/`#7` 两个分支的 cancel 结果一样，都是 `UserStoppedWatching`，理论上不会因为
    /// 被提前捕获而断言失败，但事件驱动能保证这条测试**确实**在验 `#7` 那个分支，
    /// 不是靠 `#4` 顶替——跟定时注入统一成同一种手法，不留"这条为什么没改"的疑问）。
    #[tokio::test]
    async fn wait_and_stream_logs_cancel_while_connecting_iroh_for_running_branch() {
        let reached_network_params = Arc::new(tokio::sync::Notify::new());
        let manager = ManagerClient::new(
            spawn(
                Router::new()
                    .route("/v1/builds/{id}", get(|| async { Json(snapshot("running")) }))
                    .route(
                        "/v1/devices/me/network-parameters",
                        get({
                            let reached_network_params = reached_network_params.clone();
                            move || {
                                let reached_network_params = reached_network_params.clone();
                                async move {
                                    reached_network_params.notify_one();
                                    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                                    Json(serde_json::json!({}))
                                }
                            }
                        }),
                    ),
            )
            .await,
        );
        let cancel = tokio_util::sync::CancellationToken::new();
        let canceller = {
            let cancel = cancel.clone();
            let reached_network_params = reached_network_params.clone();
            tokio::spawn(async move {
                reached_network_params.notified().await;
                cancel.cancel();
            })
        };
        let started = std::time::Instant::now();
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            wait_and_stream_logs(
                Emitter::human(),
                &NetworkMode::IrohOnly,
                false,
                &manager,
                "dev-token",
                "http://unused",
                "run_test1",
                "job_test1",
                "secret1",
                false,
                &cancel,
            ),
        )
        .await
        .expect("忽略 cancel 的笨实现会在这里挂住 30s——5s 超时是拦住它的判据")
        .unwrap();
        assert!(matches!(outcome, WaitAndStreamOutcome::UserStoppedWatching), "实际: {outcome:?}");
        assert!(started.elapsed() < std::time::Duration::from_millis(500), "耗时: {:?}", started.elapsed());
        canceller.await.unwrap();
    }

    /// 批次三阶段表 ③：第一个轮询循环里 `tokio::select! { cancel.cancelled(),
    /// manager.get_build(...) }` 那个分支本身（不是它后面"打印状态+睡 1s"那个分支——
    /// 前面几条测试用 `queued` 状态 + 瞬时响应的假 manager，cancel 实际落在"打印+睡眠"
    /// 那个 select 里，因为 `get_build` 秒回、根本没机会被 cancel 赢）。这里把
    /// `/v1/builds/{id}` 本身挂住，让 cancel 只能靠赢下这次 HTTP 调用本身才能生效。
    #[tokio::test]
    async fn wait_and_stream_logs_cancel_while_get_build_itself_is_slow_before_running() {
        let manager = ManagerClient::new(
            spawn(Router::new().route(
                "/v1/builds/{id}",
                get(|| async {
                    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    Json(snapshot("queued"))
                }),
            ))
            .await,
        );
        let cancel = tokio_util::sync::CancellationToken::new();
        let canceller = {
            let cancel = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                cancel.cancel();
            })
        };
        let started = std::time::Instant::now();
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            wait_and_stream_logs(
                Emitter::human(),
                &NetworkMode::HttpOnly,
                false,
                &manager,
                "dev-token",
                "http://unused",
                "run_test1",
                "job_test1",
                "secret1",
                false,
                &cancel,
            ),
        )
        .await
        .expect("忽略 cancel 的笨实现会在这里挂住 30s——5s 超时是拦住它的判据")
        .unwrap();
        assert!(matches!(outcome, WaitAndStreamOutcome::UserStoppedWatching), "实际: {outcome:?}");
        assert!(started.elapsed() < std::time::Duration::from_millis(500), "耗时: {:?}", started.elapsed());
        canceller.await.unwrap();
    }

    /// 批次三阶段表 ④：running 分支的日志流**正常结束**（不是被 cancel 打断）之后，
    /// `break` 出第一个循环、落进"已经看过 running、还在等终态"的第二个循环——这个
    /// 循环整个没有任何一条既有测试覆盖过。这里让第二循环的 `get_build` 本身挂住，
    /// 逼 cancel 只能靠赢下那次 HTTP 调用本身才能生效（跟上一条测第一循环是同一个理由：
    /// 不能让"反正它总会秒回"替 cancel 打了个掩护）。
    ///
    /// 🔴 事件驱动而不是定时注入（同一批 CI 事故的排查顺带发现）：如果 `cancel` 在**第二次**
    /// `get_build` 调用真正发出之前就生效，会在第一循环（甚至更早）就被别的 cancel 分支
    /// 捕获，下面 `calls.load() >= 2`（"确实进了第二循环"）这条反证会失败——机制上跟
    /// `execute_cancel_during_pre_sync_renew_lease_calls_abandon_job` 那次 CI 失败完全
    /// 同源。通知锚定在"第二次调用被发起"这一刻。
    #[tokio::test]
    async fn wait_and_stream_logs_cancel_while_get_build_itself_is_slow_in_second_loop() {
        let runner = spawn(
            Router::new().route(
                "/v1/jobs/{id}/logs",
                get(|| async {
                    (StatusCode::OK, "event: log\ndata: {\"seq\":1,\"line\":\"BUILD OUTPUT\"}\n\nevent: done\ndata: {}\n\n")
                        .into_response()
                }),
            ),
        )
        .await;
        let calls = Arc::new(AtomicUsize::new(0));
        let reached_second_get_build = Arc::new(tokio::sync::Notify::new());
        let manager = ManagerClient::new(
            spawn(Router::new().route(
                "/v1/builds/{id}",
                get({
                    let calls = calls.clone();
                    let reached_second_get_build = reached_second_get_build.clone();
                    move || {
                        let calls = calls.clone();
                        let reached_second_get_build = reached_second_get_build.clone();
                        async move {
                            let n = calls.fetch_add(1, Ordering::SeqCst);
                            if n == 0 {
                                // 第一次：running——让代码走完第一循环的 running 分支、
                                // 日志流正常跑完、`break` 落进第二循环。
                                Json(snapshot("running"))
                            } else {
                                // 第二循环第一次查询：先通知（确认第二循环真的发起了这次
                                // 调用），再挂住，逼 cancel 只能靠赢下这次 HTTP 调用本身
                                // 才能生效。
                                reached_second_get_build.notify_one();
                                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                                Json(snapshot("running"))
                            }
                        }
                    }
                }),
            ))
            .await,
        );
        let cancel = tokio_util::sync::CancellationToken::new();
        let canceller = {
            let cancel = cancel.clone();
            let reached_second_get_build = reached_second_get_build.clone();
            tokio::spawn(async move {
                reached_second_get_build.notified().await;
                cancel.cancel();
            })
        };
        let started = std::time::Instant::now();
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            wait_and_stream_logs(
                Emitter::human(),
                &NetworkMode::HttpOnly,
                false,
                &manager,
                "dev-token",
                &runner,
                "run_test1",
                "job_test1",
                "secret1",
                false,
                &cancel,
            ),
        )
        .await
        .expect("忽略 cancel 的笨实现会在这里挂住 30s——5s 超时是拦住它的判据")
        .unwrap();
        assert!(matches!(outcome, WaitAndStreamOutcome::UserStoppedWatching), "实际: {outcome:?}");
        assert!(
            calls.load(Ordering::SeqCst) >= 2,
            "反证：必须真的进了第二循环（至少查询过两次构建状态），不是在第一循环里就退出了"
        );
        assert!(started.elapsed() < std::time::Duration::from_millis(500), "耗时: {:?}", started.elapsed());
        canceller.await.unwrap();
    }

    /// 批次三阶段表 ⑤（最后一格）：第二循环"打印状态 + 睡 1s"那个分支——跟上一条测
    /// 同一循环的 get_build racing 分支不同，这里让 `get_build` 秒回（第二循环也一直是
    /// `running`，不是终态），cancel 只能靠赢下那个 1 秒 `sleep` 才能生效。
    #[tokio::test]
    async fn wait_and_stream_logs_cancel_during_second_loop_trailing_sleep() {
        let runner = spawn(
            Router::new().route(
                "/v1/jobs/{id}/logs",
                get(|| async {
                    (StatusCode::OK, "event: log\ndata: {\"seq\":1,\"line\":\"BUILD OUTPUT\"}\n\nevent: done\ndata: {}\n\n")
                        .into_response()
                }),
            ),
        )
        .await;
        // 一直返回 running（不是终态）——两个循环都秒回，第二循环唯一能拦住 cancel 的
        // 只剩那个 1 秒 sleep。
        let manager = ManagerClient::new(spawn(Router::new().route("/v1/builds/{id}", get(|| async { Json(snapshot("running")) }))).await);
        let cancel = tokio_util::sync::CancellationToken::new();
        let canceller = {
            let cancel = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                cancel.cancel();
            })
        };
        let started = std::time::Instant::now();
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            wait_and_stream_logs(
                Emitter::human(),
                &NetworkMode::HttpOnly,
                false,
                &manager,
                "dev-token",
                &runner,
                "run_test1",
                "job_test1",
                "secret1",
                false,
                &cancel,
            ),
        )
        .await
        .expect("忽略 cancel 的笨实现会在这里等满 wait_timeout/一直不返回——5s 超时是拦住它的判据")
        .unwrap();
        assert!(matches!(outcome, WaitAndStreamOutcome::UserStoppedWatching), "实际: {outcome:?}");
        assert!(started.elapsed() < std::time::Duration::from_millis(500), "耗时: {:?}", started.elapsed());
        canceller.await.unwrap();
    }

    async fn execute_against_fake_servers(final_status: &'static str) -> ExitCode {
        let root = temp_dir(final_status);
        std::fs::write(root.join("input.txt"), "source").unwrap();
        let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

        let runner_router = Router::new()
            .route(
                "/v1/sync/{project}/workspace-init",
                put({
                    let calls = calls.clone();
                    move || {
                        let calls = calls.clone();
                        async move {
                            calls.lock().unwrap().push("workspace-init".to_string());
                            Json(serde_json::json!({"syncRulesHash": "sha256:abc", "manifestVersion": 1, "rebuilt": true}))
                        }
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/manifest",
                get({
                    let calls = calls.clone();
                    move || {
                        let calls = calls.clone();
                        async move {
                            calls.lock().unwrap().push("manifest".to_string());
                            Json(serde_json::json!({"manifestVersion": 1, "entries": []}))
                        }
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/full",
                post({
                    let calls = calls.clone();
                    move || {
                        let calls = calls.clone();
                        async move {
                            calls.lock().unwrap().push("full".to_string());
                            Json(serde_json::json!({"manifestVersion": 2}))
                        }
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/reserve",
                post({
                    let calls = calls.clone();
                    move || {
                        let calls = calls.clone();
                        async move {
                            calls.lock().unwrap().push("reserve".to_string());
                            Json(serde_json::json!({"reservationId": "rsv_1", "manifestVersion": 2, "expiresAt": 9_999}))
                        }
                    }
                }),
            )
            .route(
                "/v1/jobs/{id}/logs",
                get({
                    let calls = calls.clone();
                    move || {
                        let calls = calls.clone();
                        async move {
                            calls.lock().unwrap().push("logs".to_string());
                            (StatusCode::OK, "event: log\ndata: {\"seq\":1,\"line\":\"BUILD OUTPUT\"}\n\nevent: done\ndata: {}\n\n").into_response()
                        }
                    }
                }),
            );
        let runner_base = spawn(runner_router).await;
        let status_calls = Arc::new(AtomicUsize::new(0));
        let manager_router = Router::new()
            .route(
                "/v1/builds",
                post({
                    let runner_base = runner_base.clone();
                    let calls = calls.clone();
                    move || {
                        let runner_base = runner_base.clone();
                        let calls = calls.clone();
                        async move {
                            calls.lock().unwrap().push("create".to_string());
                            Json(serde_json::json!({
                                "jobId": "job_test1", "jobSecret": "secret1", "status": "leased",
                                "runner": {"id": "run_test1", "name": "runner-a", "httpUrl": runner_base},
                                "wsPath": "/tmp/ws", "leaseUntil": 9_999,
                                "workspaceQueuePosition": 0, "runnerQueuePosition": null, "etaSeconds": null
                            }))
                        }
                    }
                }),
            )
            .route(
                "/v1/builds/{id}/lease",
                put({
                    let calls = calls.clone();
                    move || {
                        let calls = calls.clone();
                        async move {
                            calls.lock().unwrap().push("lease".to_string());
                            Json(serde_json::json!({"leaseUntil": 9_999}))
                        }
                    }
                }),
            )
            .route(
                "/v1/builds/{id}/ready",
                post({
                    let calls = calls.clone();
                    move || {
                        let calls = calls.clone();
                        async move {
                            calls.lock().unwrap().push("ready".to_string());
                            Json(serde_json::json!({"status": "queued", "runnerQueuePosition": 0, "etaSeconds": null}))
                        }
                    }
                }),
            )
            .route(
                "/v1/builds/{id}",
                get({
                    let status_calls = status_calls.clone();
                    move || {
                        let status_calls = status_calls.clone();
                        async move {
                            if status_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                                Json(snapshot("running"))
                            } else {
                                Json(snapshot(final_status))
                            }
                        }
                    }
                }),
            );
        let manager = ManagerClient::new(spawn(manager_router).await);
        let result = execute(
            Emitter::human(),
            &run_args(),
            &["true".to_string()],
            // 决策 X：endpointId 现在由 run_inner 从 key 文件只读派生后传入，execute 只接收
            // 值——测试直接给 None（等价"key 不存在的新机器"），T4 的文件行为在 identity.rs 测。
            None,
            &root,
            &project(),
            0.4,
            NetworkMode::HttpOnly,
            false,
            &manager,
            // 方案 A 后 HTTP workspace 同步在生产里被禁；这里测的是编排链路不是 transport，用测试专用
            // 覆盖恢复旧行为（`for_tests()` 只在 cfg(test) 存在，生产代码写不出这一行）。
            Some(HttpWorkspaceSyncTestOverride::for_tests()),
        )
        .await
        .expect("假服务完整链路不应发生基础设施错误");
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            [
                "create",
                "lease",
                "workspace-init",
                "manifest",
                "full",
                "lease", // 反证：全量同步可能 > 租约 TTL，reserve 前必须再续租一次（否则 LEASE_EXPIRED）
                "reserve",
                "ready",
                "logs"
            ],
            "CLI 必须按 create→lease→内联同步→（同步后再 lease）→reserve→ready→runner 日志的顺序执行"
        );
        let _ = std::fs::remove_dir_all(&root);
        result
    }


    /// 🔴 **接线钉死（reviewer major，2026-09-09）**：`execute_resolved` 里两处接线此前
    /// **零测试**——删掉 `register(...)` ⇒ 门禁对同目录的构建完全失明；删掉
    /// `Gate::register` 里那次窗口释放（不再是单独一行）⇒ 提交窗口锁一直持到进程结束，同目录第二个 `run` 在
    /// **整个构建期间**只会看到 `BlockedSubmitting`（而它的文案说"稍等几秒原样重试"，
    /// 那个承诺永远不会成立）。两者都不响。
    ///
    /// 观察点选在 `PUT /v1/builds/{id}/lease`：按 `execute_resolved` 的顺序，它是客户端在
    /// `Gate::register`（登记 + 释放窗口，同一动作）**之后**发出的第一个请求。
    /// 探测用 `replace_job_id = Some("job_test1")`——等价于问"此刻第二个
    /// `forge --replace run` 能不能过门禁"：窗口没关就只会拿到 `BlockedSubmitting`。
    #[tokio::test]
    async fn execute_提交成功后必须登记这次构建并关闭提交窗口() {
        let root = temp_dir("gate-wiring");
        std::fs::write(root.join("input.txt"), "source").unwrap();
        let probed: Arc<std::sync::Mutex<Option<crate::build_registry::GateDecision>>> =
            Arc::new(std::sync::Mutex::new(None));

        let runner_router = Router::new()
            .route("/v1/sync/{project}/workspace-init", put(|| async { Json(serde_json::json!({"syncRulesHash": "sha256:abc", "manifestVersion": 1, "rebuilt": true})) }))
            .route("/v1/sync/{project}/manifest", get(|| async { Json(serde_json::json!({"manifestVersion": 1, "entries": []})) }))
            .route("/v1/sync/{project}/full", post(|| async { Json(serde_json::json!({"manifestVersion": 2})) }))
            .route("/v1/sync/{project}/reserve", post(|| async { Json(serde_json::json!({"reservationId": "rsv_1", "manifestVersion": 2, "expiresAt": 9_999})) }))
            .route(
                "/v1/jobs/{id}/logs",
                get(|| async { (StatusCode::OK, "event: log\ndata: {\"seq\":1,\"line\":\"BUILD OUTPUT\"}\n\nevent: done\ndata: {}\n\n").into_response() }),
            );
        let runner_base = spawn(runner_router).await;

        let status_calls = Arc::new(AtomicUsize::new(0));
        let manager_router = Router::new()
            .route(
                "/v1/builds",
                post({
                    let runner_base = runner_base.clone();
                    move || {
                        let runner_base = runner_base.clone();
                        async move {
                            Json(serde_json::json!({
                                "jobId": "job_test1", "jobSecret": "secret1", "status": "leased",
                                "runner": {"id": "run_test1", "name": "runner-a", "httpUrl": runner_base},
                                "wsPath": "/tmp/ws", "leaseUntil": 9_999,
                                "workspaceQueuePosition": 0, "runnerQueuePosition": null, "etaSeconds": null
                            }))
                        }
                    }
                }),
            )
            .route(
                "/v1/builds/{id}/lease",
                put({
                    let probed = probed.clone();
                    let root = root.clone();
                    move || {
                        let probed = probed.clone();
                        let root = root.clone();
                        async move {
                            // 探测点：此刻 `Gate::register` 该已完成（登记与释放窗口是同一个动作）。
                            let gate = crate::build_registry::evaluate_gate(
                                &root,
                                Some("job_test1"),
                                crate::pull::observation::unix_millis(),
                            );
                            *probed.lock().unwrap() = Some(gate.decision.clone());
                            Json(serde_json::json!({"leaseUntil": 9_999}))
                        }
                    }
                }),
            )
            .route("/v1/builds/{id}/ready", post(|| async { Json(serde_json::json!({"status": "queued", "runnerQueuePosition": 0, "etaSeconds": null})) }))
            .route(
                "/v1/builds/{id}",
                get({
                    let status_calls = status_calls.clone();
                    move || {
                        let status_calls = status_calls.clone();
                        async move {
                            if status_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                                Json(snapshot("running"))
                            } else {
                                Json(snapshot("succeeded"))
                            }
                        }
                    }
                }),
            );
        let manager = ManagerClient::new(spawn(manager_router).await);
        let code = execute(
            Emitter::human(),
            &run_args(),
            &["true".to_string()],
            None,
            &root,
            &project(),
            0.4,
            NetworkMode::HttpOnly,
            false,
            &manager,
            Some(HttpWorkspaceSyncTestOverride::for_tests()),
        )
        .await
        .expect("假服务完整链路不应发生基础设施错误");
        assert_eq!(code, ExitCode::Success, "这条用例的前提是一次成功提交");

        // ① `register`：提交成功后注册表里必须有这次构建——否则同目录的门禁对它是失明的。
        let registry = crate::build_registry::BuildRegistry::load(&root).unwrap();
        assert!(
            registry.builds.iter().any(|record| record.job_id == "job_test1"),
            "run.rs 必须在提交成功后 register 这次构建；实际表里的 job: {:?}",
            registry.builds.iter().map(|record| record.job_id.clone()).collect::<Vec<_>>()
        );

        // ② 窗口释放（`Gate::register` 内部）：构建期间第二个 `--replace run` 就该能过门禁。
        let probed = probed.lock().unwrap().clone();
        assert_eq!(
            probed,
            Some(crate::build_registry::GateDecision::Allow),
            "run.rs 必须在 register 之后关闭提交窗口——否则同目录的第二个 run 在整个构建期间只会看到 BlockedSubmitting，而那句文案承诺的『稍等几秒原样重试』永远不会成立"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 🔴 **W4 回归锁**：`gate.register(...)` 必须排在 `print_link_after_submit` **之前**。
    ///
    /// reviewer 2026-09-09 实测：把登记挪到链接解析之后（＝把提交窗口重新撑到秒级），
    /// 接线用例与 qa 的 6 条进程级 e2e **全绿**——因为它们的观察点 `PUT /lease` 在链接之后，
    /// 对"窗口何时释放"不敏感。而这正是本批花力气定位并修掉的那个回归
    /// （`cli/ui.rs:102-125` 的 2s ensure + `10×200ms` 轮询，qa 实测 2.04s）。
    ///
    /// **为什么这条只能查源码、不能查行为**：窗口"被多持有了"只有在 `print_link` 真的慢时
    /// 才可观测，而它在测试环境里是毫秒级。这条测试写下时（早于 `config/global.rs` 的
    /// `test_process_home_fallback` 结构性隔离）慢路径需要的"daemon socket 可连 +
    /// `~/.forge/ui.json` 不存在"两个条件都拿不到，本仓库当时又明确拒绝为了测这一条去改
    /// 进程级 `$HOME`（见 `cli/jobs.rs` 的注释：并行跑测试时那是真实的 race）。⇒ 用
    /// **调用点顺序**把这条性质钉住，而不是等它慢下来再观察。
    ///
    /// 🔴 **这半仍然成立，别删这条测试**：即使 `forge_home()` 现在已经结构性隔离
    /// （`~/.forge/ui.json` 在单测进程里天然不存在），本条要验的是「调用顺序」这个静态性质，
    /// 不是"链接解析真的变慢了"这个运行时效果——两者是不同的断言维度，补一条行为测试属于
    /// 加固而不是替换，本次改动没有去做那件事。
    ///
    /// ⚠️ **这条断言的已知盲区（reviewer 2026-09-09 实测，措辞按它给的改）**：`find` 取的是
    /// **全文第一次出现**，而 `include_str!` 把注释也读进去 ⇒ **任何更靠前的出现都会让它
    /// 失效**（辅助函数体里的 `gate.register(...)`、甚至一句提到它的注释），于是"真实调用点
    /// 被挪到链接之后"这个**行为错误**仍可能是绿的（reviewer 构造过：在**更靠前**的位置放一个
    /// dead wrapper，把真实调用挪到 `print_link` 之后，三条验证全绿）。
    /// ⚠️ 引用位置一律写性质、不写行号——本文件里改任何一行都会让行号漂移，而"grep 不到"
    /// 和"这个性质已经不存在了"长得一模一样（本条纪律本身就是这么栽过跟头的）。
    /// 注意盲区的**方向**：不是"抽进辅助函数就会红"（那是我上一版写错的），是"更靠前的任何
    /// 出现都会让断言失去判别力"。plain-W4（只挪调用点、不加 wrapper）实测**仍然红**——
    /// 所以这条别删，它守的是最常见的那种挪法。
    #[test]
    fn run_里的登记调用必须排在链接解析之前_否则提交窗口会被撑到秒级() {
        let src = include_str!("run.rs");
        let register_at = src
            .find("gate.register(")
            .expect("run.rs 里找不到 `gate.register(` 调用——重构了调用形态就更新这条断言，别删");
        let link_at = src
            .find("super::ui::print_link_after_submit(")
            .expect("run.rs 里找不到链接打印调用——同上，更新断言而不是删掉");
        assert!(
            register_at < link_at,
            "gate.register 必须排在 print_link_after_submit 之前：后者在 daemon 未起来时最长等 ~4s\
             （cli/ui.rs:102-125），排在里面会把提交窗口撑到秒级，同目录第二个 run 这段时间只会\
             看到 BlockedSubmitting，而那句文案承诺的『稍等几秒原样重试』要等到秒级之后才成立。"
        );
    }

    /// 反证（任务 1，auditor 复核发现的缺口）：`execute()` 端到端提交时，真正发到 manager 的
    /// `POST /v1/builds` 请求体里 `submittedByHostname`/`transport`/`clientEndpointId` 必须
    /// 非空——`create_build_request()` 本身把值填对不能证明这件事，曾经的漏洞恰恰是
    /// `execute()` 从没把 endpoint_id / `hostname()` 的结果传给它（参数改动前在本文件全局
    /// 零引用，编译器的 `unused variable` 警告就是物证）。撤销 `execute()` 里任一处赋值 →
    /// 这里捕获到的请求体对应字段变回 `null`。
    #[tokio::test]
    async fn execute_reports_the_three_display_fields_on_the_real_submit_request() {
        let root = temp_dir("display-fields");
        std::fs::write(root.join("input.txt"), "source").unwrap();
        let captured_create_body: Arc<std::sync::Mutex<Option<serde_json::Value>>> =
            Arc::new(std::sync::Mutex::new(None));

        let runner_router = Router::new()
            .route("/v1/sync/{project}/workspace-init", put(|| async { Json(serde_json::json!({"syncRulesHash": "sha256:abc", "manifestVersion": 1, "rebuilt": true})) }))
            .route("/v1/sync/{project}/manifest", get(|| async { Json(serde_json::json!({"manifestVersion": 1, "entries": []})) }))
            .route("/v1/sync/{project}/full", post(|| async { Json(serde_json::json!({"manifestVersion": 2})) }))
            .route("/v1/sync/{project}/reserve", post(|| async { Json(serde_json::json!({"reservationId": "rsv_1", "manifestVersion": 2, "expiresAt": 9_999})) }))
            .route(
                "/v1/jobs/{id}/logs",
                get(|| async { (StatusCode::OK, "event: log\ndata: {\"seq\":1,\"line\":\"BUILD OUTPUT\"}\n\nevent: done\ndata: {}\n\n").into_response() }),
            );
        let runner_base = spawn(runner_router).await;

        let status_calls = Arc::new(AtomicUsize::new(0));
        let manager_router = Router::new()
            .route(
                "/v1/builds",
                post({
                    let runner_base = runner_base.clone();
                    let captured_create_body = captured_create_body.clone();
                    move |Json(body): Json<serde_json::Value>| {
                        let runner_base = runner_base.clone();
                        let captured_create_body = captured_create_body.clone();
                        async move {
                            *captured_create_body.lock().unwrap() = Some(body);
                            Json(serde_json::json!({
                                "jobId": "job_test1", "jobSecret": "secret1", "status": "leased",
                                "runner": {"id": "run_test1", "name": "runner-a", "httpUrl": runner_base},
                                "wsPath": "/tmp/ws", "leaseUntil": 9_999,
                                "workspaceQueuePosition": 0, "runnerQueuePosition": null, "etaSeconds": null
                            }))
                        }
                    }
                }),
            )
            .route("/v1/builds/{id}/lease", put(|| async { Json(serde_json::json!({"leaseUntil": 9_999})) }))
            .route("/v1/builds/{id}/ready", post(|| async { Json(serde_json::json!({"status": "queued", "runnerQueuePosition": 0, "etaSeconds": null})) }))
            .route(
                "/v1/builds/{id}",
                get({
                    let status_calls = status_calls.clone();
                    move || {
                        let status_calls = status_calls.clone();
                        async move {
                            if status_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                                Json(snapshot("running"))
                            } else {
                                Json(snapshot("succeeded"))
                            }
                        }
                    }
                }),
            );
        let manager = ManagerClient::new(spawn(manager_router).await);

        let result = execute(
            Emitter::human(),
            &run_args(),
            &["true".to_string()],
            // 模拟"key 文件存在、派生出 ep_display_test1"——文件派生本身（存在→公钥一致、
            // 不存在→None 且不创建）由 identity.rs 的 T4 测试锁住，这里只验"传进来的值
            // 真的进了提交请求"。
            Some("ep_display_test1"),
            &root,
            &project(),
            0.4,
            // 用 HttpOnly（跟本文件其它端到端测试同一个选择）：PreferIroh/IrohOnly 会真的去
            // 尝试建 Iroh 连接，测试环境没有对端会拖慢/挂起——这里只关心三个展示字段有没有
            // 被正确带上，跟 transport 具体选了 iroh 还是 http 无关，declared_transport()
            // 本身的映射关系已有专门的纯函数单测覆盖。
            NetworkMode::HttpOnly,
            false,
            &manager,
            // 方案 A 后 HTTP workspace 同步在生产里被禁；这里测的是编排链路不是 transport，用测试专用
            // 覆盖恢复旧行为（`for_tests()` 只在 cfg(test) 存在，生产代码写不出这一行）。
            Some(HttpWorkspaceSyncTestOverride::for_tests()),
        )
        .await
        .expect("假服务完整链路不应发生基础设施错误");
        assert_eq!(result, ExitCode::Success);

        let body = captured_create_body
            .lock()
            .unwrap()
            .clone()
            .expect("POST /v1/builds 应该被调用过一次");
        assert_eq!(
            body["submittedByHostname"].as_str().map(|s| !s.is_empty()),
            Some(true),
            "submittedByHostname 不该是 null/空串，实际请求体: {body}"
        );
        assert_eq!(
            body["transport"], "http",
            "NetworkMode::HttpOnly 应该声明 transport=http"
        );
        assert_eq!(
            body["clientEndpointId"], "ep_display_test1",
            "clientEndpointId 应该来自传入的 endpoint_id 派生值，不是 null"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn sync_rejection_emits_materialization_warning_before_error_event() {
        let root = temp_dir("sync-rejection-materialization");
        let external = temp_dir("sync-rejection-materialization-source");
        std::fs::write(external.join("dep.bin"), b"dependency").unwrap();
        std::os::unix::fs::symlink(external.join("dep.bin"), root.join("dep-link")).unwrap();

        let runner_router = Router::new()
            .route(
                "/v1/sync/{project}/workspace-init",
                put(|| async {
                    Json(serde_json::json!({
                        "syncRulesHash": "sha256:test",
                        "manifestVersion": 1,
                        "rebuilt": true
                    }))
                }),
            )
            .route(
                "/v1/sync/{project}/manifest",
                get(|| async {
                    (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        Json(serde_json::json!({"code": "PATH_ESCAPE", "error": "path escaped"})),
                    )
                        .into_response()
                }),
            );
        let runner_url = spawn(runner_router).await;
        let manager_router = Router::new()
            .route(
                "/v1/builds",
                post({
                    let runner_url = runner_url.clone();
                    move || {
                        let runner_url = runner_url.clone();
                        async move {
                            Json(serde_json::json!({
                                "jobId": "job_test",
                                "jobSecret": "secret_test",
                                "status": "leased",
                                "runner": {"id": "run_test", "name": "runner-test", "httpUrl": runner_url},
                                "wsPath": "/tmp/ws",
                                "leaseUntil": 9_999,
                                "workspaceQueuePosition": 0,
                                "runnerQueuePosition": null,
                                "etaSeconds": null
                            }))
                        }
                    }
                }),
            )
            .route(
                "/v1/builds/{id}/lease",
                put(|| async { Json(serde_json::json!({"leaseUntil": 9_999})) }),
            );
        let manager = ManagerClient::new(spawn(manager_router).await);
        crate::cli::output::test_events::enable();

        let result = execute(
            Emitter::machine(OutputFormat::Ndjson),
            &run_args(),
            &["true".to_string()],
            None,
            &root,
            &project(),
            0.4,
            NetworkMode::HttpOnly,
            false,
            &manager,
            Some(HttpWorkspaceSyncTestOverride::for_tests()),
        )
        .await
        .expect("runner 的业务拒绝应转换成退出码，不应成为基础设施错误");
        assert_eq!(result, ExitCode::Usage);

        let events = crate::cli::output::test_events::take();
        let warning = events.iter().position(|event| {
            matches!(event, IdeEvent::Warning(w) if w.code == "EXTERNAL_SYMLINKS_MATERIALIZED")
        });
        let error = events.iter().position(|event| {
            matches!(event, IdeEvent::Error(e) if e.code == "PATH_ESCAPE")
        });
        assert!(warning.is_some(), "runner 拒绝后仍必须输出物化报告 warning: {events:?}");
        assert!(error.is_some(), "runner 拒绝后必须保留原始 ErrorEvent: {events:?}");
        assert!(warning < error, "物化报告应在原始拒绝错误之前输出: {events:?}");

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&external);
    }

    #[tokio::test]
    async fn execute_runs_the_full_inline_flow_and_returns_success_after_runner_logs_finish() {
        assert_eq!(
            execute_against_fake_servers("succeeded").await,
            ExitCode::Success
        );
    }


    #[tokio::test]
    async fn execute_maps_remote_failed_terminal_state_to_exit_code_one() {
        assert_eq!(
            execute_against_fake_servers("failed").await,
            ExitCode::RemoteFailure
        );
    }

    #[tokio::test]
    async fn execute_maps_a_remotely_canceled_build_to_remote_failure_not_user_interrupt() {
        assert_eq!(
            execute_against_fake_servers("canceled").await,
            ExitCode::RemoteFailure,
            "远端已取消不代表当前 CLI 收到了 Ctrl+C，不能伪装为 130"
        );
    }

    /// TCP 能连通但 runner 不返回 HTTP 响应头（卡在 handler、反向代理黑洞等）不能无限等待。
    /// 这是 connect_timeout 单独测不到的路径：TCP 三次握手已经成功，必须由包住 send() 的
    /// 首响应超时兜底；同时用极短超时证明测试不会真实等待生产的 10 秒。
    #[tokio::test]
    async fn runner_log_connection_times_out_when_server_never_sends_response_headers() {
        let runner = spawn(Router::new().route(
            "/v1/jobs/{id}/logs",
            get(|| async {
                tokio::time::sleep(Duration::from_millis(200)).await;
                "too late"
            }),
        ))
        .await;

        let started = std::time::Instant::now();
        let mut log_seq = 0u64;
        let err = stream_runner_logs_with_timeouts(
            Emitter::human(),
            &runner,
            "job_test1",
            "secret1",
            Duration::from_millis(10),
            Duration::from_secs(1),
            &mut log_seq,
        )
        .await
        .expect_err("runner 不回响应头时必须超时返回，不应无限挂住");

        assert!(
            started.elapsed() < Duration::from_secs(1),
            "超时保护没有及时生效: {:?}",
            started.elapsed()
        );
        let text = format!("{err:#}");
        assert!(
            text.contains("超时") && text.contains("runner"),
            "错误要明确指出 runner 日志连接超时: {text}"
        );
    }

    /// headers 已到但 body 永远不产出、不关闭（NAT/防火墙静默丢包）同样不能无限挂住。
    /// 这个 response 对 `send()` 已经成功，所以只有逐次包裹 `stream.next()` 的空闲超时
    /// 才能覆盖；用短窗口验证，不等待生产的两分钟。
    #[tokio::test]
    async fn runner_log_stream_times_out_when_headers_arrive_but_body_stalls_forever() {
        let runner = spawn(Router::new().route(
            "/v1/jobs/{id}/logs",
            get(|| async {
                axum::response::Response::new(axum::body::Body::from_stream(
                    futures_util::stream::pending::<
                        Result<axum::body::Bytes, std::convert::Infallible>,
                    >(),
                ))
            }),
        ))
        .await;

        let started = std::time::Instant::now();
        let mut log_seq = 0u64;
        let err = stream_runner_logs_with_timeouts(
            Emitter::human(),
            &runner,
            "job_test1",
            "secret1",
            Duration::from_secs(1),
            Duration::from_millis(10),
            &mut log_seq,
        )
        .await
        .expect_err("headers 已返回但 body 卡住时必须在空闲窗口后退出");

        assert!(
            started.elapsed() < Duration::from_secs(1),
            "body 空闲超时没有及时生效: {:?}",
            started.elapsed()
        );
        let text = format!("{err:#}");
        assert!(
            text.contains("连续") && text.contains("没有任何数据"),
            "错误要说明 SSE body 连续空闲，而非笼统连接失败: {text}"
        );
    }

    /// SPEC S3：HTTP 日志路径的镜像——sink 初始化时，SSE 流出的每一行原样进 build.log
    /// （Iroh 的 on_frame 是对称实现，两处都必须改，这里钉 HTTP 这条；Iroh 那条
    /// 结构上同源且更薄，靠 E2E 覆盖）。
    #[tokio::test]
    async fn http_log_stream_mirrors_lines_into_build_log() {
        let base = crate::ide::file_sink::test_support::temp_base("http-mirror");
        let _sink = crate::ide::file_sink::test_support::init_pending_in(&base, "sess_http_mirror");
        let runner = spawn(Router::new().route(
            "/v1/jobs/{id}/logs",
            get(|| async {
                (
                    axum::http::StatusCode::OK,
                    "event: log\ndata: {\"seq\":1,\"line\":\"HTTP MIRROR LINE\"}\n\nevent: done\ndata: {}\n\n",
                )
                    .into_response()
            }),
        ))
        .await;
        let mut log_seq = 0u64;
        stream_runner_logs_with_timeouts(
            Emitter::human(),
            &runner,
            "job_httpmirror",
            "secret1",
            Duration::from_secs(1),
            Duration::from_millis(100),
            &mut log_seq,
        )
        .await
        .expect("SSE 流应正常结束");
        let log = std::fs::read_to_string(
            // pending 布局：base/pending/<runId>/build.log（见 file_sink 模块头的目录图）。
            base.join("pending").join("sess_http_mirror").join("build.log"),
        )
        .expect("镜像应写出 build.log");
        // 🔴 行首现在会带**本机时区戳**（`file_sink::stamp_line` 是全仓唯一加戳处）
        //    ⇒ 逐字比输入已不再是有效判据。改成「有前缀 + 戳之外逐字等于 runner 发来的那一行」，
        //    比原断言更强（顺带把前缀形状也钉住了）。
        let (prefix, body) = log.split_once("] ").expect("这一行必须带 [HH:MM:SS] 前缀");
        assert!(prefix.starts_with('[') && prefix.len() == 9, "前缀形状: {prefix:?}");
        assert_eq!(body, "HTTP MIRROR LINE\n", "戳之外必须逐字保留: {log:?}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 🔴 detach 核心判据 1+2（docs/client/11 §3.1.5 的两条不可省略用例）：
    /// 笨实现「忽略 --detach 照旧阻塞」被「不触达 sync/lease 端点 + 立刻返回」拦；
    /// 笨实现「打印 URL 但不退出」同样被这两条拦。两条都要，缺一不可。
    #[tokio::test]
    async fn detach_submits_exits_fast_and_never_touches_later_endpoints() {
        let started = std::time::Instant::now();
        let root = temp_dir("detach");
        std::fs::write(root.join("input.txt"), "source").unwrap();
        let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        // 假 runner：**没有任何路由**——detach 模式连 sync/manifest/logs 都不该碰，
        // 碰了就是连接错误而非 Success。
        let runner_base = spawn(Router::new()).await;
        let manager_router = Router::new()
            .route(
                "/v1/builds",
                post({
                    let runner_base = runner_base.clone();
                    let calls = calls.clone();
                    move || {
                        let runner_base = runner_base.clone();
                        let calls = calls.clone();
                        async move {
                            calls.lock().unwrap().push("create".to_string());
                            Json(serde_json::json!({
                                "jobId": "job_detach1", "jobSecret": "secret1", "status": "leased",
                                "runner": {"id": "run_test1", "name": "runner-a", "httpUrl": runner_base},
                                "wsPath": "/tmp/ws", "leaseUntil": 9_999,
                                "workspaceQueuePosition": 0, "runnerQueuePosition": null, "etaSeconds": null
                            }))
                        }
                    }
                }),
            )
            // 🔴 批次二反向测试（§㊸ 双向）：--detach 是 abandon_job 唯一合法的例外——这里挂一个
            // DELETE 路由只为了"如果被误调用会被记下来"，下面沿用既有的 `calls == ["create"]`
            // 断言就同时证明了"没有触达取消端点"，不需要新开一条断言。
            .route(
                "/v1/builds/{id}",
                axum::routing::delete({
                    let calls = calls.clone();
                    move || {
                        let calls = calls.clone();
                        async move {
                            calls.lock().unwrap().push("cancel".to_string());
                            Json(serde_json::json!({"jobId": "job_detach1", "status": "canceled"}))
                        }
                    }
                }),
            );
        let manager = ManagerClient::new(spawn(manager_router).await);
        let args = RunArgs { detach: true, ..run_args() };
        let code = execute(
            Emitter::human(),
            &args,
            &["true".to_string()],
            None,
            &root,
            &project(),
            0.4,
            NetworkMode::HttpOnly,
            false,
            &manager,
            None,
        )
        .await
        .expect("detach 提交不应发生基础设施错误");
        let elapsed = started.elapsed();
        // ① 提交成功即退出 0（提交成功就是这条命令的成功）。
        assert_eq!(code, ExitCode::Success);
        // ② 耗时判据：<10s（实际应为亚秒 + daemon best-effort 的 2s 上限）。
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "detach 必须立刻退出: {:?}",
            elapsed
        );
        // ③ 只触达提交端点——lease/sync/reserve/ready/logs/**cancel（abandon_job）**一个都不许有。
        // "cancel" 出现在这里就说明 detach 分支被误接上了 abandon_job——那正是批次二反向测试要拦的。
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            ["create"],
            "detach 模式只允许触达提交端点，不能触发 abandon_job/cancel"
        );
        // ④ 6 件必做事项之 #6：WorkspaceState.last_job_id 已落盘（下次 --replace / attach --last 依赖）。
        let state = crate::state::WorkspaceState::load(&root)
            .expect("读 workspace state 失败")
            .expect("detach 后 state 必须存在");
        assert_eq!(state.last_job_id.as_deref(), Some("job_detach1"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 🔴 Q4：--detach 与 --output 组合拒绝（Usage 2）——run() 入口的守卫是真实现，
    /// 不是文档。拒绝发生在任何网络触达之前。
    #[tokio::test]
    async fn detach_with_machine_output_is_rejected_with_usage() {
        let args = RunArgs { detach: true, ..run_args() };
        let code = run(args, vec!["true".to_string()], Some(OutputFormat::Ndjson), None).await;
        assert_eq!(code, ExitCode::Usage, "--detach + --output 必须 Usage(2)");
        let code = run(RunArgs { detach: true, ..run_args() }, vec!["true".to_string()], Some(OutputFormat::Json), None).await;
        assert_eq!(code, ExitCode::Usage, "--detach + --output json 同样拒绝");
    }

    /// 🔴 批次二正向测试（§㊸ 双向，与上面 `detach_submits_exits_fast_and_never_touches_later_endpoints`
    /// 里补的反向断言配对）：非 detach 的放弃路径必须真的调用 `abandon_job`（`DELETE /v1/builds/{id}`）。
    /// 「永远不 cancel」这个笨实现能通过反向测试（因为它从不触达 DELETE），必须有这条正向测试才拦得住它。
    ///
    /// 用排队超时（`wait_timeout`）触发——runner 一直不分配，`wait_for_runner` 到点返回
    /// `TimedOut`，这是 2026-09-09 生产复现里"本地放弃、远端 job 还占着位置"最简单可复现的一条
    /// 路径（不需要伪造 sync/reserve/ready 失败链路）。
    #[tokio::test]
    async fn non_detach_timeout_abandon_path_calls_cancel_build() {
        let root = temp_dir("abandon-timeout");
        std::fs::write(root.join("input.txt"), "source").unwrap();
        let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let manager_router = Router::new()
            .route(
                "/v1/builds",
                post({
                    let calls = calls.clone();
                    move || {
                        let calls = calls.clone();
                        async move {
                            calls.lock().unwrap().push("create".to_string());
                            Json(serde_json::json!({
                                "jobId": "job_test1", "status": "waiting", "runner": null,
                                "wsPath": null, "jobSecret": "secret1", "leaseUntil": null,
                                "workspaceQueuePosition": 1, "runnerQueuePosition": null,
                                "etaSeconds": null, "allocationStats": null
                            }))
                        }
                    }
                }),
            )
            .route(
                "/v1/builds/{id}",
                get({
                    let calls = calls.clone();
                    move || {
                        let calls = calls.clone();
                        async move {
                            calls.lock().unwrap().push("poll".to_string());
                            // 一直不分配 runner——逼 wait_for_runner 走到超时分支，而不是 Assigned。
                            Json(serde_json::json!({
                                "jobId": "job_test1", "project": "demo", "command": ["true"], "artifacts": [],
                                "status": "waiting", "timeline": {"createdAt": 1},
                                "jobSecret": "secret1", "runner": null,
                                "workspaceQueuePosition": 1, "runnerQueuePosition": null,
                                "etaSeconds": null, "uncertainSince": null, "syncStats": null,
                                "allocationStats": null, "executionStats": null,
                                "error": null, "errorCode": null, "jobSecretExpiresAt": null
                            }))
                        }
                    }
                })
                .delete({
                    let calls = calls.clone();
                    move || {
                        let calls = calls.clone();
                        async move {
                            calls.lock().unwrap().push("cancel".to_string());
                            Json(serde_json::json!({"jobId": "job_test1", "status": "canceled"}))
                        }
                    }
                }),
            );
        let manager = ManagerClient::new(spawn(manager_router).await);
        let args = RunArgs { wait_timeout: Some(1), ..run_args() };
        let code = execute(
            Emitter::human(),
            &args,
            &["true".to_string()],
            None,
            &root,
            &project(),
            0.4,
            NetworkMode::HttpOnly,
            false,
            &manager,
            None,
        )
        .await
        .expect("排队超时不是基础设施错误，应该走 Ok(ExitCode::Infra) 这条分支");
        assert_eq!(code, ExitCode::Infra, "排队超时退出码不受这次改动影响");
        assert!(
            calls.lock().unwrap().contains(&"cancel".to_string()),
            "排队超时（非 detach）必须调用 DELETE /v1/builds/{{id}} 放弃远端 job，实际调用序列: {:?}",
            calls.lock().unwrap()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 🔴 类一 ①（transport-detective 复核发现的真实缺口）：`leased` 响应缺 `runner` 字段
    /// 时也必须调用 abandon_job，不能被这条路径原来的 `?` 绕过。生产 manager 的 zod 校验
    /// 会拦住这种形状（`runner` 在 `status=leased` 时应当非空），这里测的是协议异常/极端
    /// 服务端故障的防御分支——但既然 abandon_job 的目标是覆盖"job_id 已知之后的全部放弃
    /// 路径"，这条分支就不该是唯一漏网的那个。
    #[tokio::test]
    async fn leased_response_missing_runner_calls_cancel_build_before_erroring() {
        let root = temp_dir("abandon-missing-runner");
        std::fs::write(root.join("input.txt"), "source").unwrap();
        let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let manager_router = Router::new()
            .route(
                "/v1/builds",
                post({
                    let calls = calls.clone();
                    move || {
                        let calls = calls.clone();
                        async move {
                            calls.lock().unwrap().push("create".to_string());
                            Json(serde_json::json!({
                                "jobId": "job_test1", "jobSecret": "secret1", "status": "leased",
                                "runner": null,
                                "wsPath": "/tmp/ws", "leaseUntil": 9_999,
                                "workspaceQueuePosition": 0, "runnerQueuePosition": null, "etaSeconds": null
                            }))
                        }
                    }
                }),
            )
            .route(
                "/v1/builds/{id}",
                axum::routing::delete({
                    let calls = calls.clone();
                    move || {
                        let calls = calls.clone();
                        async move {
                            calls.lock().unwrap().push("cancel".to_string());
                            Json(serde_json::json!({"jobId": "job_test1", "status": "canceled"}))
                        }
                    }
                }),
            );
        let manager = ManagerClient::new(spawn(manager_router).await);
        let err = execute(
            Emitter::human(),
            &run_args(),
            &["true".to_string()],
            None,
            &root,
            &project(),
            0.4,
            NetworkMode::HttpOnly,
            false,
            &manager,
            None,
        )
        .await
        .expect_err("leased 缺 runner 是一个真实的协议异常，必须报错，不能悄悄成功");
        assert!(
            format!("{err:#}").contains("缺少 runner"),
            "错误信息应说明缺少 runner，实际: {err:#}"
        );
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            ["create", "cancel"],
            "leased 响应缺 runner 时也必须先放弃（取消）这个已经在 manager 侧存在的 job"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `WorkspaceState::save(root)` 与 `WorkspaceState::load(root)` 目标路径完全相同
    /// （`forge_home()/state/<hash(root)>.toml`）——**这才是这条测试的难点**：
    /// `execute_resolved` 先 `load()`（提交前，此刻必须干净地返回 `Ok(None)`，否则函数在
    /// job_id 都还没拿到时就报错退出，走不到本测试要覆盖的 `save()` 那条分支）、隔了一次
    /// 真实的 `submit_build(...).await` 网络往返、才轮到 `save()`。
    ///
    /// 🔴 **这条已过期，留作历史参照，读到时以此句为准**：这里原来写着"真实 `$HOME`，测试
    /// 进程共享，不能像 `tests/*.rs` 那样用 `unsafe set_var("HOME", ...)` 隔离"——那是在
    /// `config/global.rs` 加上 `test_process_home_fallback` 那条结构性回退**之前**的状态。
    /// 现在 `forge_home()` 在 `cargo test --lib` 里本来就不会解析到真实家目录，这里的
    /// `forge_home()` 调用落在一个进程私有的临时目录下——**不需要**也**没有**碰真实 `$HOME`；
    /// 之所以还要显式算出这条路径，纯粹是为了下面这个"挡路径"的构造，跟隔离无关。
    ///
    /// ⇒ 不能简单地"提前把目标路径堵上"（那样连 `load()` 都会失败）。这里借用
    /// `submit_build` 那次**真实的 async 网络往返**：`load()` 是同步函数、在
    /// `submit_build().await` 被调用之前就已经跑完并返回；把"挡路径"这个动作放进假
    /// manager 的 `POST /v1/builds` handler 里（它必然在 `load()` 完成之后才会被
    /// 调度执行），天然获得了"load 已经读过一次干净状态，之后才挡住"这个执行顺序，
    /// 不需要额外的线程间协调原语。挡法本身跟批次一同一个手法：在目标路径上放一个
    /// **目录**，让 `fs_atomic::write` 最后一步 `rename(&tmp, path)` 因为"把文件
    /// rename 到一个已存在的目录"而失败。目标路径按本次 `root` 唯一派生，不会撞上
    /// 任何其它并行测试或真实使用产生的 state 文件。
    fn blocked_state_path_for(root: &Path) -> std::path::PathBuf {
        let hash = crate::state::workdir_hash(root);
        crate::config::forge_home()
            .expect("测试环境必须能解出 forge_home（HOME 已设置）")
            .join("state")
            .join(format!("{hash}.toml"))
    }

    /// 🔴 类一 ④（transport-detective 复核指出缺测试覆盖）：`WorkspaceState::save` 落盘失败
    /// 且**非 detach** 时，必须调用 abandon_job——这是 `run.rs` 里唯一一处"给-up 判断依赖
    /// `args.detach`"的分支，此前只有 `--detach` 本身的测试（证明不了这条内部分支）。
    #[tokio::test]
    async fn workspace_state_save_failure_calls_abandon_job_when_not_detached() {
        let root = temp_dir("save-fail-non-detach");
        std::fs::write(root.join("input.txt"), "source").unwrap();
        let blocked = blocked_state_path_for(&root);
        let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let manager_router = Router::new()
            .route(
                "/v1/builds",
                post({
                    let calls = calls.clone();
                    let blocked = blocked.clone();
                    move || {
                        let calls = calls.clone();
                        let blocked = blocked.clone();
                        async move {
                            calls.lock().unwrap().push("create".to_string());
                            // 此刻 `WorkspaceState::load(root)` 必然已经跑完（它是同步函数，
                            // 在这次 `submit_build().await` 被发起之前就已经返回）——现在才
                            // 挡上目标路径，`load()` 读到的是干净的"文件不存在"。
                            std::fs::create_dir_all(&blocked).expect("挡住 state 落盘目标路径失败");
                            Json(serde_json::json!({
                                "jobId": "job_test1", "jobSecret": "secret1", "status": "leased",
                                "runner": {"id": "run_test1", "name": "runner-a", "httpUrl": "http://unused"},
                                "wsPath": "/tmp/ws", "leaseUntil": 9_999,
                                "workspaceQueuePosition": 0, "runnerQueuePosition": null, "etaSeconds": null
                            }))
                        }
                    }
                }),
            )
            .route(
                "/v1/builds/{id}",
                axum::routing::delete({
                    let calls = calls.clone();
                    move || {
                        let calls = calls.clone();
                        async move {
                            calls.lock().unwrap().push("cancel".to_string());
                            Json(serde_json::json!({"jobId": "job_test1", "status": "canceled"}))
                        }
                    }
                }),
            );
        let manager = ManagerClient::new(spawn(manager_router).await);
        let err = execute(
            Emitter::human(),
            &run_args(),
            &["true".to_string()],
            None,
            &root,
            &project(),
            0.4,
            NetworkMode::HttpOnly,
            false,
            &manager,
            None,
        )
        .await
        .expect_err("state 落盘路径被挡住时必须报错，不能悄悄成功");
        assert!(
            format!("{err:#}").contains("落盘工作目录失败"),
            "错误信息应说明落盘工作目录失败，实际: {err:#}"
        );
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            ["create", "cancel"],
            "非 detach 时 state 落盘失败也必须放弃（取消）这个已经在 manager 侧存在的 job"
        );
        let _ = std::fs::remove_dir_all(&blocked);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 反向（§㊸ 双向，与上一条配对）：同样的 state 落盘失败，**detach 时不能调用
    /// abandon_job**——用户已经明确要"继续跑，我自己 attach"，本地落盘失败不改变这个意图。
    #[tokio::test]
    async fn workspace_state_save_failure_does_not_call_abandon_job_when_detached() {
        let root = temp_dir("save-fail-detach");
        std::fs::write(root.join("input.txt"), "source").unwrap();
        let blocked = blocked_state_path_for(&root);
        let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let manager_router = Router::new()
            .route(
                "/v1/builds",
                post({
                    let calls = calls.clone();
                    let blocked = blocked.clone();
                    move || {
                        let calls = calls.clone();
                        let blocked = blocked.clone();
                        async move {
                            calls.lock().unwrap().push("create".to_string());
                            std::fs::create_dir_all(&blocked).expect("挡住 state 落盘目标路径失败");
                            Json(serde_json::json!({
                                "jobId": "job_test1", "jobSecret": "secret1", "status": "leased",
                                "runner": {"id": "run_test1", "name": "runner-a", "httpUrl": "http://unused"},
                                "wsPath": "/tmp/ws", "leaseUntil": 9_999,
                                "workspaceQueuePosition": 0, "runnerQueuePosition": null, "etaSeconds": null
                            }))
                        }
                    }
                }),
            )
            // 同上一条测试一样挂个 DELETE 路由——只为了"如果被误调用会被记下来"。
            .route(
                "/v1/builds/{id}",
                axum::routing::delete({
                    let calls = calls.clone();
                    move || {
                        let calls = calls.clone();
                        async move {
                            calls.lock().unwrap().push("cancel".to_string());
                            Json(serde_json::json!({"jobId": "job_test1", "status": "canceled"}))
                        }
                    }
                }),
            );
        let manager = ManagerClient::new(spawn(manager_router).await);
        let args = RunArgs { detach: true, ..run_args() };
        let err = execute(
            Emitter::human(),
            &args,
            &["true".to_string()],
            None,
            &root,
            &project(),
            0.4,
            NetworkMode::HttpOnly,
            false,
            &manager,
            None,
        )
        .await
        .expect_err("state 落盘失败必须报错，即使是 --detach（detach 只影响要不要 abandon）");
        assert!(
            format!("{err:#}").contains("落盘工作目录失败"),
            "错误信息应说明落盘工作目录失败，实际: {err:#}"
        );
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            ["create"],
            "detach 时 state 落盘失败不能触发 abandon_job/cancel"
        );
        let _ = std::fs::remove_dir_all(&blocked);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 🔴 门禁到 `submit_build` 之间那几个 `.await`（git 快照采集、组装并发出提交请求）
    /// 不能是裸等，必须跟共享的 `cancel` 一起 select——不这样做用户在这一段按 Ctrl+C
    /// 完全不生效：轻则提交阶段收到 Ctrl+C 被完全忽略、等到慢速响应回来才继续（退出码
    /// 跟没按过一样），重则进程被信号直接杀死。
    ///
    /// 🔴 **mutation 实测记录（务必读完再改这条测试）**：第一版直接"提前 `cancel()`
    /// 再调用 `execute()`"，把 `local_git_snapshot` 的 select 换回裸 `.await` 之后，
    /// 这条测试**依然通过**——因为 `cancel` 从一开始就是已取消状态，即使这一步的 select
    /// 被摘掉，流程往下走到 `submit_build` 那个（当时还没被这次 mutation 动过的）既有
    /// select 时，`cancel.cancelled()` 仍然立即就绪，一样能截住，把这条测试的判别力
    /// 完全架空了（同族问题见 09 号文档 §107"顶替"）。修法：跟 `print_link_after_submit`
    /// 那几条一样，用 `await_point_test_support::install_git_snapshot_delay` 注入一段
    /// 真实需要等待的延迟（本来几毫秒的真实耗时测不出"是不是真被这一步截住"），配合
    /// 一个远小于这段延迟的取消延时（50ms vs 5s，两个数量级）+ **对总耗时的断言**——
    /// 如果这一步的 select 被摘掉，流程会真的等满 5 秒延迟才往下走，被外层 5s 超时拦住
    /// （而不是"碰巧也在别处被截住、看起来一样通过"）。
    #[tokio::test]
    async fn execute_cancel_before_git_snapshot_aborts_without_contacting_manager() {
        let root = temp_dir("cancel-before-git-snapshot");
        std::fs::write(root.join("input.txt"), "source").unwrap();
        let submit_hits = Arc::new(AtomicUsize::new(0));
        let manager_router = Router::new().route(
            "/v1/builds",
            post({
                let submit_hits = submit_hits.clone();
                move || {
                    let submit_hits = submit_hits.clone();
                    async move {
                        submit_hits.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"error": "should never be called", "code": "BAD_TOKEN"}))
                    }
                }
            }),
        );
        let manager = ManagerClient::new(spawn(manager_router).await);

        let cancel = tokio_util::sync::CancellationToken::new();
        let _guard = ctrl_c_test_support::install_cancel_override(cancel.clone());
        let _delay_guard = await_point_test_support::install_git_snapshot_delay(std::time::Duration::from_secs(5));
        let canceller = {
            let cancel = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                cancel.cancel();
            })
        };

        let started = std::time::Instant::now();
        let code = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            execute(
                Emitter::human(),
                &run_args(),
                &["true".to_string()],
                None,
                &root,
                &project(), // 没有配 [[hooks]]
                0.4,
                NetworkMode::HttpOnly,
                false,
                &manager,
                None,
            ),
        )
        .await
        .expect("忽略取消的笨实现会在这里挂住注入的 5s 延迟——5s 整体超时是拦住它的判据")
        .unwrap();

        assert_eq!(code, ExitCode::Canceled, "实际: {code:?}");
        assert_eq!(
            submit_hits.load(Ordering::SeqCst),
            0,
            "取消发生在 git 快照阶段，不该继续走到组装并发出提交请求"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "必须在取消信号附近（~50ms）返回，不能等到注入的 5s 延迟结束——实际耗时 {:?}（这条断言正是拦住\
             '被下游 submit_build 顶替'那个 mutation 的关键：如果这一步的 select 被摘掉，流程会真的\
             等满 5 秒延迟）",
            started.elapsed()
        );
        canceller.await.unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 同上背景，覆盖 A3 实测的真实场景本身：`manager.submit_build(...)` 这一步。事件驱动
    /// ——`/v1/builds` 一收到请求就 notify，canceller 等这个通知再 cancel（跟
    /// `execute_cancel_during_pre_sync_renew_lease_calls_abandon_job` 同一手法，同一个
    /// "假设 CI 慢 10 倍这条测试还成立吗"的判据）。
    ///
    /// 🔴 措辞正确性是这条要验的核心：这一刻请求已经发出但还没收到响应，本地**不知道**
    /// job id、**不能**调用 `abandon_job`（那需要 job_id）——只能验证退出码是 `Canceled`
    /// 且没有产生任何 job_id 相关的后续动作（没有 promote_to_job、没有 build_registry
    /// 登记）。
    #[tokio::test]
    async fn execute_cancel_during_submit_build_aborts_without_local_job_id() {
        let root = temp_dir("cancel-during-submit-build");
        std::fs::write(root.join("input.txt"), "source").unwrap();
        let reached_submit = Arc::new(tokio::sync::Notify::new());
        let submit_hits = Arc::new(AtomicUsize::new(0));
        let manager_router = Router::new().route(
            "/v1/builds",
            post({
                let reached_submit = reached_submit.clone();
                let submit_hits = submit_hits.clone();
                move || {
                    let reached_submit = reached_submit.clone();
                    let submit_hits = submit_hits.clone();
                    async move {
                        submit_hits.fetch_add(1, Ordering::SeqCst);
                        reached_submit.notify_one();
                        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                        Json(serde_json::json!({"error": "should never resolve", "code": "BAD_TOKEN"}))
                    }
                }
            }),
        );
        let manager = ManagerClient::new(spawn(manager_router).await);

        let cancel = tokio_util::sync::CancellationToken::new();
        let _guard = ctrl_c_test_support::install_cancel_override(cancel.clone());
        let canceller = {
            let cancel = cancel.clone();
            let reached_submit = reached_submit.clone();
            tokio::spawn(async move {
                reached_submit.notified().await;
                cancel.cancel();
            })
        };

        let code = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            execute(
                Emitter::human(),
                &run_args(),
                &["true".to_string()],
                None,
                &root,
                &project(),
                0.4,
                NetworkMode::HttpOnly,
                false,
                &manager,
                None,
            ),
        )
        .await
        .expect("忽略取消的笨实现会在这里挂住 30s——5s 超时是拦住它的判据")
        .unwrap();

        assert_eq!(code, ExitCode::Canceled, "实际: {code:?}");
        // 反证：确实真正发出并到达了 submit_build 这一步（不是提前从更早的分支退出）——
        // 且只发出了一次（不是取消之后又重试提交了一次）。
        assert_eq!(
            submit_hits.load(Ordering::SeqCst),
            1,
            "应该恰好进入过一次 submit_build（用于反证不是提前退出，也不是取消后又重试）"
        );
        canceller.await.unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// job **已经提交成功**、job_id 已知之后，打印观察台链接
    /// （`print_link_after_submit`）这一步也不能裸等——
    /// 这里取消必须 `abandon_job`（跟 git 快照/submit_build 那两处"job 不存在，不能
    /// 取消"不同，这里 job 确定存在）。
    ///
    /// 耗时不可控（真实 daemon 在跑时 ~2ms，没有时最长 ~4s，取决于这台机器当时的状态）
    /// ——用 `ui_link_test_support` 注入一个 5 秒的可控延迟，替代真实的 daemon 交互，
    /// 让"取消是否在 1 秒左右生效"这件事不再依赖这台机器当时有没有别的 forge 进程。
    #[tokio::test]
    async fn execute_cancel_during_print_link_after_submit_calls_abandon_job() {
        let root = temp_dir("cancel-during-print-link");
        std::fs::write(root.join("input.txt"), "source").unwrap();
        let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let manager_router = Router::new()
            .route(
                "/v1/builds",
                post({
                    let calls = calls.clone();
                    move || {
                        let calls = calls.clone();
                        async move {
                            calls.lock().unwrap().push("create".to_string());
                            Json(serde_json::json!({
                                "jobId": "job_test1", "jobSecret": "secret1", "status": "leased",
                                "runner": {"id": "run_test1", "name": "runner-a", "httpUrl": "http://unused"},
                                "wsPath": "/tmp/ws", "leaseUntil": 9_999,
                                "workspaceQueuePosition": 0, "runnerQueuePosition": null, "etaSeconds": null
                            }))
                        }
                    }
                }),
            )
            .route(
                "/v1/builds/{id}",
                axum::routing::delete({
                    let calls = calls.clone();
                    move || {
                        let calls = calls.clone();
                        async move {
                            calls.lock().unwrap().push("cancel".to_string());
                            Json(serde_json::json!({"jobId": "job_test1", "status": "canceled"}))
                        }
                    }
                }),
            );
        let manager = ManagerClient::new(spawn(manager_router).await);

        let cancel = tokio_util::sync::CancellationToken::new();
        let _guard = ctrl_c_test_support::install_cancel_override(cancel.clone());
        let _delay_guard = await_point_test_support::install_ui_link_delay(std::time::Duration::from_secs(5));
        let canceller = {
            let cancel = cancel.clone();
            tokio::spawn(async move {
                // 5 秒延迟 vs 50 毫秒取消——两个数量级的余量，不依赖这台机器当时够不够快。
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                cancel.cancel();
            })
        };

        let code = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            execute(
                Emitter::human(),
                &run_args(),
                &["true".to_string()],
                None,
                &root,
                &project(),
                0.4,
                NetworkMode::HttpOnly,
                false,
                &manager,
                None,
            ),
        )
        .await
        .expect("忽略取消的笨实现会在这里挂住 5s 的注入延迟——5s 整体超时是拦住它的判据")
        .unwrap();

        assert_eq!(code, ExitCode::Canceled, "实际: {code:?}");
        assert!(
            calls.lock().unwrap().contains(&"cancel".to_string()),
            "job 已经提交成功（job_id 已知）之后取消，必须调用 abandon_job，实际: {:?}",
            calls.lock().unwrap()
        );
        canceller.await.unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `--detach` 分支专属：job 已经提交成功、6 件必做事项已完成，此刻取消**不应该**
    /// `abandon_job`——detach 的定义就是"job 留在远端继续跑，客户端可以走了"，在这个
    /// 语义已经生效之后再把 job 取消掉，是跟用户显式请求相反的行为。退出码也因此仍是
    /// `Success`（这次"操作"——提交并 detach——在按下 Ctrl+C 之前已经完成），不是
    /// `Canceled`。
    #[tokio::test]
    async fn execute_cancel_during_detach_link_resolution_still_succeeds_without_abandoning() {
        let root = temp_dir("cancel-during-detach-link");
        std::fs::write(root.join("input.txt"), "source").unwrap();
        let cancel_hits = Arc::new(AtomicUsize::new(0));
        let manager_router = Router::new()
            .route(
                "/v1/builds",
                post(|| async {
                    Json(serde_json::json!({
                        "jobId": "job_det1", "jobSecret": "secret1", "status": "leased",
                        "runner": {"id": "run_1", "name": "runner-a", "httpUrl": "http://127.0.0.1:9"},
                        "wsPath": "/tmp/ws", "leaseUntil": 9_999,
                        "workspaceQueuePosition": 0, "runnerQueuePosition": null, "etaSeconds": null
                    }))
                }),
            )
            .route(
                "/v1/builds/{id}",
                axum::routing::delete({
                    let cancel_hits = cancel_hits.clone();
                    move || {
                        let cancel_hits = cancel_hits.clone();
                        async move {
                            cancel_hits.fetch_add(1, Ordering::SeqCst);
                            Json(serde_json::json!({"jobId": "job_det1", "status": "canceled"}))
                        }
                    }
                }),
            );
        let manager = ManagerClient::new(spawn(manager_router).await);

        let cancel = tokio_util::sync::CancellationToken::new();
        let _guard = ctrl_c_test_support::install_cancel_override(cancel.clone());
        let _delay_guard = await_point_test_support::install_ui_link_delay(std::time::Duration::from_secs(5));
        let canceller = {
            let cancel = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                cancel.cancel();
            })
        };

        let mut args = run_args();
        args.detach = true;
        let code = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            execute(
                Emitter::human(),
                &args,
                &["true".to_string()],
                None,
                &root,
                &project(),
                0.4,
                NetworkMode::HttpOnly,
                false,
                &manager,
                None,
            ),
        )
        .await
        .expect("忽略取消的笨实现会在这里挂住 5s 的注入延迟——5s 整体超时是拦住它的判据")
        .unwrap();

        assert_eq!(code, ExitCode::Success, "--detach 的 job 已经提交完成，取消链接解析不该改变整体结果，实际: {code:?}");
        assert_eq!(
            cancel_hits.load(Ordering::SeqCst),
            0,
            "--detach 语义是让 job 留在远端继续跑，取消链接解析这一步不该反过来 abandon_job"
        );
        canceller.await.unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 批次三阶段表 ①：`execute_resolved` 里预同步 `renew_lease` 那个
    /// `tokio::select! { cancel.cancelled(), manager.renew_lease(...) }`——用
    /// `ctrl_c_test_support` 注入 token（这两个阶段在 `execute_resolved` 内部，没有独立
    /// 暴露的 `&CancellationToken` 参数，见该模块文档），配一个挂住的
    /// `PUT /v1/builds/{id}/lease` 让 cancel 有真正的对手可赢，而不是"反正它总会立刻
    /// 返回"这种碰巧通过。
    ///
    /// 🔴 **2026-09-09 CI 上真实撞过一次（pipeline 539667）的更正**：这条测试原来用
    /// "sleep 100ms 再 cancel"的定时注入——本地够快，但 CI 机器慢时，job 创建/解析/
    /// 落盘这些**在到达 renew_lease 之前**要做的事可能就超过 100ms，`cancel` 会在
    /// `manager.renew_lease(...)` 这个请求**发出之前**就已经生效，下面
    /// `lease-request-received` 那条反证直接报失败——**不是这条测试测错了东西，是它
    /// 测的时机不稳定，慢机器上会在真正到达目标阶段之前就被打断**。改成事件驱动：
    /// `/lease` handler 一收到请求就 `notify_one()`，canceller 等这个通知再 `cancel()`——
    /// 在通知到达之前 `cancel` 从未被调用过，`cancel.cancelled()` 这个 future 会一直
    /// pending，`tokio::select!` 里另一个分支（`manager.renew_lease(...)`）该等就等，
    /// 不存在"cancel 提前赢"这回事；这样无论机器多慢，`renew_lease` 请求必然先真正
    /// 发出并被 handler 收到，`cancel` 才会被触发——判据是"假设 CI 机器再慢 10 倍，
    /// 这条测试还成立吗"，事件驱动能回答"能"，定时注入回答不了。
    #[tokio::test]
    async fn execute_cancel_during_pre_sync_renew_lease_calls_abandon_job() {
        let root = temp_dir("cancel-renew-lease");
        std::fs::write(root.join("input.txt"), "source").unwrap();
        let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let reached_lease = Arc::new(tokio::sync::Notify::new());
        let manager_router = Router::new()
            .route(
                "/v1/builds",
                post({
                    let calls = calls.clone();
                    move || {
                        let calls = calls.clone();
                        async move {
                            calls.lock().unwrap().push("create".to_string());
                            Json(serde_json::json!({
                                "jobId": "job_test1", "jobSecret": "secret1", "status": "leased",
                                "runner": {"id": "run_test1", "name": "runner-a", "httpUrl": "http://unused"},
                                "wsPath": "/tmp/ws", "leaseUntil": 9_999,
                                "workspaceQueuePosition": 0, "runnerQueuePosition": null, "etaSeconds": null
                            }))
                        }
                    }
                }),
            )
            .route(
                "/v1/builds/{id}/lease",
                put({
                    let calls = calls.clone();
                    let reached_lease = reached_lease.clone();
                    move || {
                        let calls = calls.clone();
                        let reached_lease = reached_lease.clone();
                        async move {
                            calls.lock().unwrap().push("lease-request-received".to_string());
                            reached_lease.notify_one();
                            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                            Json(serde_json::json!({"leaseUntil": 9_999}))
                        }
                    }
                }),
            )
            .route(
                "/v1/builds/{id}",
                axum::routing::delete({
                    let calls = calls.clone();
                    move || {
                        let calls = calls.clone();
                        async move {
                            calls.lock().unwrap().push("cancel".to_string());
                            Json(serde_json::json!({"jobId": "job_test1", "status": "canceled"}))
                        }
                    }
                }),
            );
        let manager = ManagerClient::new(spawn(manager_router).await);

        let cancel = tokio_util::sync::CancellationToken::new();
        let _guard = ctrl_c_test_support::install_cancel_override(cancel.clone());
        let canceller = {
            let cancel = cancel.clone();
            let reached_lease = reached_lease.clone();
            tokio::spawn(async move {
                reached_lease.notified().await;
                cancel.cancel();
            })
        };

        let code = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            execute(
                Emitter::human(),
                &run_args(),
                &["true".to_string()],
                None,
                &root,
                &project(),
                0.4,
                NetworkMode::HttpOnly,
                false,
                &manager,
                None,
            ),
        )
        .await
        .expect("忽略 cancel 的笨实现会在这里挂住 30s——5s 超时是拦住它的判据")
        .unwrap();
        assert_eq!(code, ExitCode::Canceled, "实际: {code:?}");
        assert!(
            calls.lock().unwrap().contains(&"lease-request-received".to_string()),
            "反证：确实进了预同步 renew_lease 这一步，不是提前从别的分支退出"
        );
        assert!(
            calls.lock().unwrap().contains(&"cancel".to_string()),
            "预同步 renew_lease 阶段收到 cancel 必须触达 abandon_job，实际: {:?}",
            calls.lock().unwrap()
        );
        canceller.await.unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 🔴 工程级 client.before 钩子接入后，`CtrlCWatch`
    /// 从"job_secret 到手之后"提前到"并发门禁通过之后"创建，覆盖钩子执行 + 后面全部阶段
    /// ——**同一个** token，不是钩子一个、后面再来一个。这条测试跟上面
    /// `execute_cancel_during_pre_sync_renew_lease_calls_abandon_job` 几乎一样，唯一的
    /// 区别是这次的 `project()` 带了一个会**正常执行完**的 client.before 钩子：
    /// ① 钩子必须先跑完（`hook-ran` 落地，证明钩子真的执行了，不是被跳过）；
    /// ② 钩子跑完之后，同一个共享 token 在**后面**（预同步 renew_lease）被取消，必须仍然
    ///    被响应、触达 `abandon_job`——证明钩子消费这个 token 的过程没有以任何方式
    ///    "用坏"它（没有提前 `cancel()`、没有把它替换成另一个实例）。
    ///
    /// ⚠️ **这条测试证明不了什么**（如实标注边界，不要让读者以为它覆盖了更多）：它用的是
    /// `ctrl_c_test_support::install_cancel_override`——这个机制本身是"任何一次
    /// `CtrlCWatch::spawn()` 调用都返回同一个测试 token"，所以就算生产代码里意外多写了
    /// 一次 `CtrlCWatch::spawn()`（"局部注册、drop 之后出现吞信号窗口"那个
    /// 具体反模式），这条测试**依然会通过**——因为两次 spawn 在测试模式下拿到的是同一个
    /// 被覆盖的 token，测试模式绕开了真实 `tokio::signal::ctrl_c()` 注册/drop 的时序。
    /// 那个具体反模式只能靠**真实子进程 + 真实 SIGINT**才能测到（本仓库暂未补，成本收益
    /// 判断见交付报告）；这里能确认、且已经确认的是**结构性事实**：`execute_resolved`
    /// 函数体内 `CtrlCWatch::spawn()` 只出现一次（`grep -c` 验证过），所以那个具体反模式
    /// 在当前代码里根本不存在——这条测试验证的是"共享 token 在钩子前后都工作正常"这个
    /// 更窄但可测的属性。
    #[tokio::test]
    async fn execute_cancel_after_client_before_hook_succeeds_still_cancels_later_stage() {
        let root = temp_dir("cancel-after-hook");
        std::fs::write(root.join("input.txt"), "source").unwrap();
        let hook_marker = root.join("hook-ran");
        let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let reached_lease = Arc::new(tokio::sync::Notify::new());
        let manager_router = Router::new()
            .route(
                "/v1/builds",
                post({
                    let calls = calls.clone();
                    move || {
                        let calls = calls.clone();
                        async move {
                            calls.lock().unwrap().push("create".to_string());
                            Json(serde_json::json!({
                                "jobId": "job_test1", "jobSecret": "secret1", "status": "leased",
                                "runner": {"id": "run_test1", "name": "runner-a", "httpUrl": "http://unused"},
                                "wsPath": "/tmp/ws", "leaseUntil": 9_999,
                                "workspaceQueuePosition": 0, "runnerQueuePosition": null, "etaSeconds": null
                            }))
                        }
                    }
                }),
            )
            .route(
                "/v1/builds/{id}/lease",
                put({
                    let calls = calls.clone();
                    let reached_lease = reached_lease.clone();
                    move || {
                        let calls = calls.clone();
                        let reached_lease = reached_lease.clone();
                        async move {
                            calls.lock().unwrap().push("lease-request-received".to_string());
                            reached_lease.notify_one();
                            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                            Json(serde_json::json!({"leaseUntil": 9_999}))
                        }
                    }
                }),
            )
            .route(
                "/v1/builds/{id}",
                axum::routing::delete({
                    let calls = calls.clone();
                    move || {
                        let calls = calls.clone();
                        async move {
                            calls.lock().unwrap().push("cancel".to_string());
                            Json(serde_json::json!({"jobId": "job_test1", "status": "canceled"}))
                        }
                    }
                }),
            );
        let manager = ManagerClient::new(spawn(manager_router).await);

        let cancel = tokio_util::sync::CancellationToken::new();
        let _guard = ctrl_c_test_support::install_cancel_override(cancel.clone());
        let canceller = {
            let cancel = cancel.clone();
            let reached_lease = reached_lease.clone();
            tokio::spawn(async move {
                reached_lease.notified().await;
                cancel.cancel();
            })
        };

        let mut project_with_hook = project();
        project_with_hook.hooks = vec![client_before(
            vec![vec!["touch", hook_marker.to_str().unwrap()]],
            5,
        )];

        let code = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            execute(
                Emitter::human(),
                &run_args(),
                &["true".to_string()],
                None,
                &root,
                &project_with_hook,
                0.4,
                NetworkMode::HttpOnly,
                false,
                &manager,
                None,
            ),
        )
        .await
        .expect("忽略 cancel 的笨实现会在这里挂住 30s——5s 超时是拦住它的判据")
        .unwrap();

        assert!(hook_marker.exists(), "client.before 钩子必须真的执行完，不能因为后面加了取消逻辑就被跳过");
        assert_eq!(code, ExitCode::Canceled, "实际: {code:?}");
        assert!(
            calls.lock().unwrap().contains(&"lease-request-received".to_string()),
            "反证：确实进了钩子之后的预同步 renew_lease 这一步"
        );
        assert!(
            calls.lock().unwrap().contains(&"cancel".to_string()),
            "钩子正常结束之后，同一个共享 token 在后面阶段被取消，仍然必须触达 abandon_job，实际: {:?}",
            calls.lock().unwrap()
        );
        canceller.await.unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 🔴 补上一格上面那条测不到的东西：上面那条只证明"钩子跑完之后，共享 token 在后面
    /// 阶段被取消仍然有效"，**证明不了"钩子自己收到的确实是那个共享 token，不是调用点
    /// 悄悄传了一个不相干的新 token"**——用 mutation 实测过这个具体缺口：把
    /// `execute_resolved` 里传给 `run_project_before_hook` 的 `&cancel` 改成
    /// `&tokio_util::sync::CancellationToken::new()`，上面那条测试**照样全绿**（因为
    /// 它的钩子从不依赖取消，只是跑一个 `touch` 就完事），必须专门补一条**在钩子执行
    /// 期间**触发取消的测试才抓得住。
    ///
    /// 钩子脚本睡 30 秒（远大于测试超时），取消信号在钩子启动后不久触发（等
    /// `hook-started` 标记文件出现——钩子脚本自己在真正 sleep 之前先落一个标记，避免
    /// 定时 sleep 注入的"提前赢"问题，跟本文件其它 cancel 测试的事件驱动风格一致）。
    /// 必须在远小于 30 秒内拿到 `ExitCode::Canceled`，且从未进入到 `/v1/builds` 提交
    /// 阶段——证明 `execute_resolved` 调用点真的把 `CtrlCWatch` 共享出去的那个 token
    /// 传给了钩子，不是各自持有互不相干的两个 token。
    #[tokio::test]
    async fn execute_cancel_during_client_before_hook_never_reaches_submit() {
        let root = temp_dir("cancel-during-hook");
        std::fs::write(root.join("input.txt"), "source").unwrap();
        let hook_started = root.join("hook-started");
        let submit_hits = Arc::new(AtomicUsize::new(0));
        let manager_router = Router::new().route(
            "/v1/builds",
            post({
                let submit_hits = submit_hits.clone();
                move || {
                    let submit_hits = submit_hits.clone();
                    async move {
                        submit_hits.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({"error": "should never be called", "code": "BAD_TOKEN"}))
                    }
                }
            }),
        );
        let manager = ManagerClient::new(spawn(manager_router).await);

        let cancel = tokio_util::sync::CancellationToken::new();
        let _guard = ctrl_c_test_support::install_cancel_override(cancel.clone());
        let canceller = {
            let cancel = cancel.clone();
            let hook_started = hook_started.clone();
            tokio::spawn(async move {
                // 轮询等钩子脚本真的开始跑（落地 hook-started 标记），再触发取消——
                // 不是定时 sleep 猜一个"应该够了"的延迟。
                loop {
                    if hook_started.exists() {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                cancel.cancel();
            })
        };

        let mut project_with_hook = project();
        project_with_hook.hooks = vec![client_before(
            vec![vec!["sh", "-c", &format!("touch '{}' && sleep 30", hook_started.display())]],
            60,
        )];

        let code = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            execute(
                Emitter::human(),
                &run_args(),
                &["true".to_string()],
                None,
                &root,
                &project_with_hook,
                0.4,
                NetworkMode::HttpOnly,
                false,
                &manager,
                None,
            ),
        )
        .await
        .expect("忽略钩子期间取消的笨实现会在这里挂住 30s/60s——20s 超时是拦住它的判据")
        .unwrap();

        assert_eq!(code, ExitCode::Canceled, "实际: {code:?}");
        assert_eq!(
            submit_hits.load(Ordering::SeqCst),
            0,
            "钩子执行期间被取消，必须直接中止——不该继续走到 /v1/builds 提交"
        );
        canceller.await.unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 批次三阶段表 ②：`execute_resolved` 里 sync+reserve+ready 的大 `tokio::select!`
    /// （与 `lease_keepalive.dead_rx.changed()` 同一个 select 里那个 `cancel.cancelled()`
    /// 分支）——挂住 `/v1/sync/{project}/full`，模拟大 bundle 传输仍在进行时用户按 Ctrl+C，
    /// 跟 team-lead 转来的真实 SIGINT 探针（`/tmp/forge-abandon-sync-review.ts`）测的是
    /// 同一件事，这里是它的确定性版本：不依赖"信号碰巧落在这个时间点"，而是让 cancel
    /// 之外别无选择能赢。
    ///
    /// 🔴 **这条测试用的是 `NetworkMode::HttpOnly` + `HttpWorkspaceSyncTestOverride`，
    /// 不是生产默认的 `IrohOnly`——跟 `#5`/`#7` 不同，这里没有单独补一条 `IrohOnly` 版本**
    /// （复核明确认可，2026-09-09）。理由是**结构论证，不是"没空测/懒得测"**：这个 select
    /// racing 的不是"transport 的选择"这一步本身（那正是 `#5`/`#7` 的窄窗口，`HttpOnly` 下
    /// 那一步 0 个 await 点，窗口不是窄是不存在），而是 `with_capability_reopen(make, run,
    /// close, ...)` 整个组合 future（`make` 选 transport → `run` 真正做同步，两者算一个
    /// 整体被外层 select 一起 race）。就算换成 `IrohOnly` 让 `make` 里的 `select_workspace_
    /// transport` 也多出真实 await（`connect_iroh`），那也只是把"有真实等待可以让 cancel
    /// 赢"这件事从"同步阶段"提前到"选择阶段"，窗口本身不会消失——判据是"对手会不会退化成
    /// 0 个 await 点"，这里的答案是"不会，只会提前"，是一个关于**存在性**的论证，不是关于
    /// 时长分布的猜测。**如实标注：这是结构论证，没有像 `#5`/`#7` 那样在 `IrohOnly` 下单独
    /// 实测过**——不要把它跟下面那些真正在两种模式下都跑过的用例混为一谈（这正是"够不到"
    /// 和"没测"被混在一起导致这次返工的同一个教训）。
    ///
    /// 🔴 **2026-09-09 CI 上真实撞过一次（pipeline 539667）的更正**：跟 `#1` 同一个根因、
    /// 同一个修法——原来"sleep 150ms 再 cancel"的定时注入在慢 CI 机器上会在
    /// `/full` 端点真正收到数据**之前**就让 `cancel` 生效，下面 `full-body-received`
    /// 反证直接报失败。改成事件驱动：`/full` handler 收到 body 就 `notify_one()`，
    /// canceller 等这个通知再 `cancel()`——`cancel` 在通知到达前从未被调用，
    /// `with_capability_reopen(...)` 该走多久就走多久，不存在"提前赢"。
    #[tokio::test]
    async fn execute_cancel_during_sync_full_transfer_calls_abandon_job() {
        let root = temp_dir("cancel-during-sync");
        std::fs::write(root.join("input.txt"), "source").unwrap();
        let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let reached_full = Arc::new(tokio::sync::Notify::new());
        let runner_router = Router::new()
            .route(
                "/v1/sync/{project}/workspace-init",
                put({
                    let calls = calls.clone();
                    move || {
                        let calls = calls.clone();
                        async move {
                            calls.lock().unwrap().push("workspace-init".to_string());
                            Json(serde_json::json!({"syncRulesHash": "sha256:abc", "manifestVersion": 1, "rebuilt": true}))
                        }
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/manifest",
                get({
                    let calls = calls.clone();
                    move || {
                        let calls = calls.clone();
                        async move {
                            calls.lock().unwrap().push("manifest".to_string());
                            Json(serde_json::json!({"manifestVersion": 1, "entries": []}))
                        }
                    }
                }),
            )
            .route(
                "/v1/sync/{project}/full",
                post({
                    let calls = calls.clone();
                    let reached_full = reached_full.clone();
                    move |body: axum::body::Bytes| {
                        let calls = calls.clone();
                        let reached_full = reached_full.clone();
                        async move {
                            assert!(!body.is_empty());
                            calls.lock().unwrap().push("full-body-received".to_string());
                            reached_full.notify_one();
                            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                            Json(serde_json::json!({"manifestVersion": 2}))
                        }
                    }
                }),
            );
        let runner_base = spawn(runner_router).await;
        let manager_router = Router::new()
            .route(
                "/v1/builds",
                post({
                    let runner_base = runner_base.clone();
                    let calls = calls.clone();
                    move || {
                        let runner_base = runner_base.clone();
                        let calls = calls.clone();
                        async move {
                            calls.lock().unwrap().push("create".to_string());
                            Json(serde_json::json!({
                                "jobId": "job_test1", "jobSecret": "secret1", "status": "leased",
                                "runner": {"id": "run_test1", "name": "runner-a", "httpUrl": runner_base},
                                "wsPath": "/tmp/ws", "leaseUntil": 9_999,
                                "workspaceQueuePosition": 0, "runnerQueuePosition": null, "etaSeconds": null
                            }))
                        }
                    }
                }),
            )
            .route("/v1/builds/{id}/lease", put(|| async { Json(serde_json::json!({"leaseUntil": 9_999})) }))
            .route(
                "/v1/builds/{id}",
                axum::routing::delete({
                    let calls = calls.clone();
                    move || {
                        let calls = calls.clone();
                        async move {
                            calls.lock().unwrap().push("cancel".to_string());
                            Json(serde_json::json!({"jobId": "job_test1", "status": "canceled"}))
                        }
                    }
                }),
            );
        let manager = ManagerClient::new(spawn(manager_router).await);

        let cancel = tokio_util::sync::CancellationToken::new();
        let _guard = ctrl_c_test_support::install_cancel_override(cancel.clone());
        let canceller = {
            let cancel = cancel.clone();
            let reached_full = reached_full.clone();
            tokio::spawn(async move {
                reached_full.notified().await;
                cancel.cancel();
            })
        };

        let code = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            execute(
                Emitter::human(),
                &run_args(),
                &["true".to_string()],
                None,
                &root,
                &project(),
                0.4,
                NetworkMode::HttpOnly,
                false,
                &manager,
                Some(HttpWorkspaceSyncTestOverride::for_tests()),
            ),
        )
        .await
        .expect("忽略 cancel 的笨实现会在这里挂住 30s——5s 超时是拦住它的判据")
        .unwrap();
        assert_eq!(code, ExitCode::Canceled, "实际: {code:?}");
        assert!(
            calls.lock().unwrap().contains(&"full-body-received".to_string()),
            "反证：确实进了真实同步阶段（full 端点收到了数据），不是提前退出"
        );
        assert!(
            calls.lock().unwrap().contains(&"cancel".to_string()),
            "同步阶段收到 cancel 必须触达 abandon_job，实际: {:?}",
            calls.lock().unwrap()
        );
        canceller.await.unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn image_request_rejects_sources_without_a_client_side_distribution_implementation() {
        assert!(
            image_request(Some(&ImageSource::Dockerfile {
                dockerfile: "Dockerfile".to_string(),
                context: None
            }))
            .is_err()
        );
        assert!(
            image_request(Some(&ImageSource::Archive {
                archive: "image.tar".to_string()
            }))
            .is_err()
        );
    }

    /// docs/design/26 backlog①：`None`（"这个工程不需要镜像"）必须产出 `{"source":"none"}`
    /// + `imageTag = None`——不是报错，也不是编一个占位镜像。
    #[test]
    fn image_request_handles_no_image_needed() {
        let (image_json, image_tag) = image_request(None).expect("None 应该成功，不是错误");
        assert_eq!(image_json, serde_json::json!({"source": "none"}));
        assert_eq!(image_tag, None, "没有镜像就没有 tag，必须是 None（序列化成 JSON null），不是空字符串");
    }

    #[test]
    fn build_auto_pull_args_preserves_auto_trigger_and_force_relay() {
        let forced = build_auto_pull_args("job_auto_1".to_string(), true, None, None, None);
        assert_eq!(forced.job_id.as_deref(), Some("job_auto_1"));
        assert_eq!(forced.trigger, crate::pull::observation::PullTrigger::Auto);
        assert!(forced.force_relay, "auto-pull 必须继承 force_relay=true");

        let unforced = build_auto_pull_args("job_auto_2".to_string(), false, None, None, None);
        assert_eq!(unforced.job_id.as_deref(), Some("job_auto_2"));
        assert_eq!(unforced.trigger, crate::pull::observation::PullTrigger::Auto);
        assert!(!unforced.force_relay, "force_relay=false 时不得误置位");
    }

    #[tokio::test]
    async fn renew_lease_with_retry_succeeds_after_transient_502() {
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let base = spawn(Router::new().route(
            "/v1/builds/{id}/lease",
            put({
                let hits = hits.clone();
                move || {
                    let hits = hits.clone();
                    async move {
                        let n = hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if n == 0 {
                            (StatusCode::BAD_GATEWAY, "bad gateway: read ECONNRESET").into_response()
                        } else {
                            (StatusCode::OK, Json(serde_json::json!({"leaseUntil": 1_700_000_060_000_u64}))).into_response()
                        }
                    }
                }
            }),
        ))
        .await;
        let mgr = ManagerClient::new(base);
        let backoffs = [Duration::from_millis(1), Duration::from_millis(1)];
        let outcome = renew_lease_with_retry(&mgr, "tok", "job_retry_ok", &backoffs)
            .await
            .expect("第 2 次返回 200 后不应整体失败");
        let resp = outcome.expect("应拿到 PutLeaseResponse");
        assert_eq!(resp.lease_until, 1_700_000_060_000);
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn renew_lease_with_retry_does_not_retry_on_4xx_rejection() {
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let base = spawn(Router::new().route(
            "/v1/builds/{id}/lease",
            put({
                let hits = hits.clone();
                move || {
                    let hits = hits.clone();
                    async move {
                        hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        (
                            StatusCode::CONFLICT,
                            Json(serde_json::json!({"code": "LEASE_EXPIRED", "error": "expired"})),
                        )
                    }
                }
            }),
        ))
        .await;
        let mgr = ManagerClient::new(base);
        let backoffs = [Duration::from_millis(1), Duration::from_millis(1)];
        let outcome = renew_lease_with_retry(&mgr, "tok", "job_retry_409", &backoffs)
            .await
            .expect("4xx 属于结构化 Rejected，应由 Ok(Err(Rejected)) 返回");
        let rejected = outcome.expect_err("应返回 Rejected");
        assert_eq!(rejected.code.as_deref(), Some("LEASE_EXPIRED"));
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1, "4xx 确定性拒绝绝不能重试");
    }

    #[tokio::test]
    async fn renew_lease_with_retry_exhausts_budget_and_returns_err() {
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let base = spawn(Router::new().route(
            "/v1/builds/{id}/lease",
            put({
                let hits = hits.clone();
                move || {
                    let hits = hits.clone();
                    async move {
                        hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        (StatusCode::BAD_GATEWAY, "bad gateway: read ECONNRESET")
                    }
                }
            }),
        ))
        .await;
        let mgr = ManagerClient::new(base);
        let backoffs = [Duration::from_millis(1), Duration::from_millis(1)];
        let err = renew_lease_with_retry(&mgr, "tok", "job_retry_exhaust", &backoffs)
            .await
            .expect_err("全部重试耗尽后应返回 Err");
        assert!(format!("{err:#}").contains("502"), "错误链应保留 502 原貌: {err:#}");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 3, "1 次初次 + 2 次重试共 3 次");
    }

    /// 供窗口 A/B 回归测试共用的最小假 runner（workspace-init/manifest/full/reserve/logs）。
    async fn spawn_fast_sync_runner() -> String {
        let runner_router = Router::new()
            .route(
                "/v1/sync/{project}/workspace-init",
                put(|_body: axum::body::Bytes| async {
                    Json(serde_json::json!({"syncRulesHash": "sha256:abc", "manifestVersion": 1, "rebuilt": true}))
                }),
            )
            .route(
                "/v1/sync/{project}/manifest",
                get(|| async { Json(serde_json::json!({"manifestVersion": 1, "entries": []})) }),
            )
            .route(
                "/v1/sync/{project}/full",
                post(|_body: axum::body::Bytes| async { Json(serde_json::json!({"manifestVersion": 2})) }),
            )
            .route(
                "/v1/sync/{project}/reserve",
                post(|_body: axum::body::Bytes| async {
                    Json(serde_json::json!({"reservationId": "rsv_1", "manifestVersion": 2, "expiresAt": 9_999}))
                }),
            )
            .route(
                "/v1/jobs/{id}/logs",
                get(|| async {
                    (
                        StatusCode::OK,
                        "event: log\ndata: {\"seq\":1,\"line\":\"BUILD OUTPUT\"}\n\nevent: done\ndata: {}\n\n",
                    )
                        .into_response()
                }),
            );
        spawn(runner_router).await
    }

    /// 构造忠实于真实 manager 状态机的假服务端：收到 `POST /ready` 后立刻把状态切为 `queued`
    /// （`ready_started = true`），此后任何迟到/并发的 `PUT /lease` 一律返回 `409 WRONG_STATE`。
    async fn spawn_stateful_lease_ready_manager(
        runner_base: String,
        ready_delay: Duration,
    ) -> (
        ManagerClient,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
    ) {
        let ready_started = Arc::new(AtomicBool::new(false));
        let lease_before_ready = Arc::new(AtomicUsize::new(0));
        let lease_after_ready = Arc::new(AtomicUsize::new(0));
        let cancel_calls = Arc::new(AtomicUsize::new(0));
        let status_calls = Arc::new(AtomicUsize::new(0));

        let manager_router = Router::new()
            .route(
                "/v1/builds",
                post({
                    let runner_base = runner_base.clone();
                    move |_body: axum::body::Bytes| {
                        let runner_base = runner_base.clone();
                        async move {
                            Json(serde_json::json!({
                                "jobId": "job_race1", "jobSecret": "secret1", "status": "leased",
                                "runner": {"id": "run_test1", "name": "runner-a", "httpUrl": runner_base},
                                "wsPath": "/tmp/ws", "leaseUntil": 9_999,
                                "workspaceQueuePosition": 0, "runnerQueuePosition": null, "etaSeconds": null
                            }))
                        }
                    }
                }),
            )
            .route(
                "/v1/builds/{id}/lease",
                put({
                    let ready_started = ready_started.clone();
                    let lease_before_ready = lease_before_ready.clone();
                    let lease_after_ready = lease_after_ready.clone();
                    move |_body: axum::body::Bytes| {
                        let ready_started = ready_started.clone();
                        let lease_before_ready = lease_before_ready.clone();
                        let lease_after_ready = lease_after_ready.clone();
                        async move {
                            if ready_started.load(Ordering::SeqCst) {
                                lease_after_ready.fetch_add(1, Ordering::SeqCst);
                                (
                                    StatusCode::CONFLICT,
                                    Json(serde_json::json!({
                                        "error": "job already queued",
                                        "code": "WRONG_STATE"
                                    })),
                                )
                                    .into_response()
                            } else {
                                lease_before_ready.fetch_add(1, Ordering::SeqCst);
                                (
                                    StatusCode::OK,
                                    Json(serde_json::json!({"leaseUntil": 9_999})),
                                )
                                    .into_response()
                            }
                        }
                    }
                }),
            )
            .route(
                "/v1/builds/{id}/ready",
                post({
                    let ready_started = ready_started.clone();
                    move |_body: axum::body::Bytes| {
                        let ready_started = ready_started.clone();
                        async move {
                            ready_started.store(true, Ordering::SeqCst);
                            if !ready_delay.is_zero() {
                                tokio::time::sleep(ready_delay).await;
                            }
                            Json(serde_json::json!({
                                "status": "queued",
                                "runnerQueuePosition": 0,
                                "etaSeconds": null
                            }))
                        }
                    }
                }),
            )
            .route(
                "/v1/builds/{id}",
                get({
                    let status_calls = status_calls.clone();
                    move || {
                        let status_calls = status_calls.clone();
                        async move {
                            if status_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                                Json(snapshot("running"))
                            } else {
                                Json(snapshot("succeeded"))
                            }
                        }
                    }
                })
                .delete({
                    let cancel_calls = cancel_calls.clone();
                    move || {
                        let cancel_calls = cancel_calls.clone();
                        async move {
                            cancel_calls.fetch_add(1, Ordering::SeqCst);
                            Json(serde_json::json!({"jobId": "job_race1", "status": "canceled"}))
                        }
                    }
                }),
            );

        (
            ManagerClient::new(spawn(manager_router).await),
            lease_before_ready,
            lease_after_ready,
            cancel_calls,
        )
    }

    /// 窗口 A 回归测试（MUT 反证：把 `lease_keepalive.stop()` 放回 `POST /ready` 之后必红）：
    /// 慢 `POST /ready`（150ms，收到后立即推进 `queued`）+ 高频 `LeaseKeepalive`（10ms）。
    /// `POST /ready` 必须完全位于 `LeaseKeepalive` 彻底停止之后，期间 0 次 `PUT /lease`、
    /// 不触发 `WRONG_STATE` 误杀、不误调 `abandon_job`。
    #[tokio::test]
    async fn execute_slow_ready_with_high_freq_keepalive_does_not_false_abort() {
        crate::cli::output::test_events::enable();
        let root = temp_dir("race-window-a");
        std::fs::write(root.join("input.txt"), "source").unwrap();
        let runner_base = spawn_fast_sync_runner().await;
        let (manager, _lease_before_ready, lease_after_ready, cancel_calls) =
            spawn_stateful_lease_ready_manager(runner_base, Duration::from_millis(150)).await;
        let _keepalive_guard =
            lease_keepalive_test_support::install_interval_override(Duration::from_millis(10));

        let code = execute(
            Emitter::machine(OutputFormat::Ndjson),
            &run_args(),
            &["true".to_string()],
            None,
            &root,
            &project(),
            0.4,
            NetworkMode::HttpOnly,
            false,
            &manager,
            Some(HttpWorkspaceSyncTestOverride::for_tests()),
        )
        .await
        .expect("慢 POST /ready 期间不应触发基础设施错误");

        assert_eq!(code, ExitCode::Success, "慢 POST /ready 不应被 LeaseKeepalive 误杀");
        assert_eq!(
            lease_after_ready.load(Ordering::SeqCst),
            0,
            "POST /ready 发出后绝不允许再有任何后台 PUT /lease 并发"
        );
        assert_eq!(
            cancel_calls.load(Ordering::SeqCst),
            0,
            "成功链路不得误触发 abandon_job"
        );
        let events = crate::cli::output::test_events::take();
        assert!(
            events.iter().any(|e| matches!(e, IdeEvent::SyncCompleted(_))),
            "成功链路必须发出 SyncCompleted: {events:?}"
        );
        assert!(
            events.iter().any(|e| matches!(e, IdeEvent::Completed(c) if matches!(c.job_status, TerminalJobStatus::Succeeded))),
            "成功链路必须发出 Completed(Succeeded): {events:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(e, IdeEvent::Error(_))),
            "成功链路不得发出 Error: {events:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 窗口 B 回归测试（MUT 反证：把 `POST /ready` 放回 `with_capability_reopen` 内、位于
    /// `transport.shutdown()` 之前必红）：
    /// 0ms 瞬时 `POST /ready`（刻意与窗口 A 解耦，防邻居顶替 §107）+ 慢 `transport.shutdown()`（150ms）
    /// + 高频 `LeaseKeepalive`（10ms）。
    /// `transport.shutdown()` 期间 `POST /ready` 尚未发出，高频保活正常续租返回 200；
    /// `shutdown()` 结束且 `LeaseKeepalive` 停止后才发 `POST /ready`，全程不触发 `WRONG_STATE` 误杀。
    #[tokio::test]
    async fn execute_slow_transport_shutdown_with_high_freq_keepalive_does_not_false_abort() {
        crate::cli::output::test_events::enable();
        let root = temp_dir("race-window-b");
        std::fs::write(root.join("input.txt"), "source").unwrap();
        let runner_base = spawn_fast_sync_runner().await;
        let (manager, lease_before_ready, lease_after_ready, cancel_calls) =
            spawn_stateful_lease_ready_manager(runner_base, Duration::ZERO).await;
        let _keepalive_guard =
            lease_keepalive_test_support::install_interval_override(Duration::from_millis(10));
        let _shutdown_guard =
            lease_keepalive_test_support::install_transport_shutdown_delay(Duration::from_millis(150));

        let code = execute(
            Emitter::machine(OutputFormat::Ndjson),
            &run_args(),
            &["true".to_string()],
            None,
            &root,
            &project(),
            0.4,
            NetworkMode::HttpOnly,
            false,
            &manager,
            Some(HttpWorkspaceSyncTestOverride::for_tests()),
        )
        .await
        .expect("慢 transport.shutdown() 期间不应触发基础设施错误");

        assert_eq!(code, ExitCode::Success, "慢 transport.shutdown() 不应被 LeaseKeepalive 误杀");
        assert!(
            lease_before_ready.load(Ordering::SeqCst) >= 4,
            "反证：慢 shutdown 期间高频 LeaseKeepalive 确实活跃触发了多次合法续租（实际 {} 次）",
            lease_before_ready.load(Ordering::SeqCst)
        );
        assert_eq!(
            lease_after_ready.load(Ordering::SeqCst),
            0,
            "POST /ready 发出后绝不允许再有任何后台 PUT /lease 并发"
        );
        assert_eq!(
            cancel_calls.load(Ordering::SeqCst),
            0,
            "成功链路不得误触发 abandon_job"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 反向哨兵回归测试：sync 传输期间后台 `PUT /lease` 真实收到 `410 LEASE_EXPIRED` 时，
    /// 仍必须 fail-fast 中止传输、不发 `POST /ready`、不发 `SyncCompleted`、调用 `abandon_job`，
    /// 且经 `exit_code_for_rejected` + `rejected_error_event` 发出终态 `IdeEvent::Error`。
    #[tokio::test]
    async fn execute_real_lease_expired_during_sync_fails_fast_emits_error_and_abandons() {
        crate::cli::output::test_events::enable();
        let root = temp_dir("race-sentinel-expired");
        std::fs::write(root.join("input.txt"), "source").unwrap();
        let ready_calls = Arc::new(AtomicUsize::new(0));
        let cancel_calls = Arc::new(AtomicUsize::new(0));
        let lease_calls = Arc::new(AtomicUsize::new(0));

        let runner_router = Router::new()
            .route(
                "/v1/sync/{project}/workspace-init",
                put(|_body: axum::body::Bytes| async {
                    Json(serde_json::json!({"syncRulesHash": "sha256:abc", "manifestVersion": 1, "rebuilt": true}))
                }),
            )
            .route(
                "/v1/sync/{project}/manifest",
                get(|| async { Json(serde_json::json!({"manifestVersion": 1, "entries": []})) }),
            )
            .route(
                "/v1/sync/{project}/full",
                post(|| async {
                    // 模拟大文件传输长时间阻塞，若没有 LeaseKeepalive fail-fast 会挂满 30s。
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    Json(serde_json::json!({"manifestVersion": 2}))
                }),
            );
        let runner_base = spawn(runner_router).await;

        let manager_router = Router::new()
            .route(
                "/v1/builds",
                post({
                    let runner_base = runner_base.clone();
                    move |_body: axum::body::Bytes| {
                        let runner_base = runner_base.clone();
                        async move {
                            Json(serde_json::json!({
                                "jobId": "job_exp1", "jobSecret": "secret1", "status": "leased",
                                "runner": {"id": "run_test1", "name": "runner-a", "httpUrl": runner_base},
                                "wsPath": "/tmp/ws", "leaseUntil": 9_999,
                                "workspaceQueuePosition": 0, "runnerQueuePosition": null, "etaSeconds": null
                            }))
                        }
                    }
                }),
            )
            .route(
                "/v1/builds/{id}/lease",
                put({
                    let lease_calls = lease_calls.clone();
                    move |_body: axum::body::Bytes| {
                        let lease_calls = lease_calls.clone();
                        async move {
                            // 第 1 次为同步前续租，放行进入 sync；后续后台保活返回真实 410 LEASE_EXPIRED。
                            if lease_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                                (StatusCode::OK, Json(serde_json::json!({"leaseUntil": 9_999}))).into_response()
                            } else {
                                (
                                    StatusCode::GONE,
                                    Json(serde_json::json!({"error": "lease expired", "code": "LEASE_EXPIRED"})),
                                )
                                    .into_response()
                            }
                        }
                    }
                }),
            )
            .route(
                "/v1/builds/{id}/ready",
                post({
                    let ready_calls = ready_calls.clone();
                    move |_body: axum::body::Bytes| {
                        let ready_calls = ready_calls.clone();
                        async move {
                            ready_calls.fetch_add(1, Ordering::SeqCst);
                            Json(serde_json::json!({"status": "queued", "runnerQueuePosition": 0, "etaSeconds": null}))
                        }
                    }
                }),
            )
            .route(
                "/v1/builds/{id}",
                axum::routing::delete({
                    let cancel_calls = cancel_calls.clone();
                    move || {
                        let cancel_calls = cancel_calls.clone();
                        async move {
                            cancel_calls.fetch_add(1, Ordering::SeqCst);
                            Json(serde_json::json!({"jobId": "job_exp1", "status": "canceled"}))
                        }
                    }
                }),
            );
        let manager = ManagerClient::new(spawn(manager_router).await);
        let _keepalive_guard =
            lease_keepalive_test_support::install_interval_override(Duration::from_millis(15));

        let code = tokio::time::timeout(
            Duration::from_secs(3),
            execute(
                Emitter::machine(OutputFormat::Ndjson),
                &run_args(),
                &["true".to_string()],
                None,
                &root,
                &project(),
                0.4,
                NetworkMode::HttpOnly,
                false,
                &manager,
                Some(HttpWorkspaceSyncTestOverride::for_tests()),
            ),
        )
        .await
        .expect("忽略 LeaseKeepalive dead_rx 的笨实现会挂满 30s——3s 超时是 fail-fast 判据")
        .expect("LEASE_EXPIRED 应走业务拒绝出口而非 Infra Err");

        assert_eq!(code, ExitCode::Usage);
        assert_eq!(ready_calls.load(Ordering::SeqCst), 0, "租约中途失效绝不能继续发 POST /ready");
        assert_eq!(cancel_calls.load(Ordering::SeqCst), 1, "run 路径租约失效必须调用 abandon_job");

        let events = crate::cli::output::test_events::take();
        assert!(
            !events.iter().any(|e| matches!(e, IdeEvent::SyncCompleted(_))),
            "同步被租约失效打断时绝不能发 SyncCompleted: {events:?}"
        );
        let last = events.last().expect("必须产出终态 Error 事件");
        match last {
            IdeEvent::Error(err) => {
                assert_eq!(err.job_id.as_deref(), Some("job_exp1"));
                assert_eq!(err.stage, "lease");
                assert_eq!(err.code, "LEASE_EXPIRED");
                assert!(!err.retryable);
                assert_eq!(err.exit_code, ExitCode::Usage.as_i32() as i64);
            }
            other => panic!("最后一条事件必须是 IdeEvent::Error，实际: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 双向对照（§㊸）：`dead_rx` 遇到可重试拒绝码（`WORKSPACE_LOCKED` → `NotReady`）时，
    /// 必须走 `exit_code_for_rejected` 返回 `ExitCode::NotReady` 且 `ErrorEvent.retryable == true`，
    /// 防止把 `dead_rx` 硬编码成 `ExitCode::Usage` 逃过 `LEASE_EXPIRED` 单向用例。
    #[tokio::test]
    async fn run_sync_reserve_then_ready_maps_retryable_lease_rejection_to_not_ready() {
        crate::cli::output::test_events::enable();
        let manager = ManagerClient::new(
            spawn(Router::new().route(
                "/v1/builds/{id}/lease",
                put(|_body: axum::body::Bytes| async {
                    (
                        StatusCode::CONFLICT,
                        Json(serde_json::json!({"error": "locked", "code": "WORKSPACE_LOCKED"})),
                    )
                }),
            ))
            .await,
        );

        let code = tokio::time::timeout(
            Duration::from_secs(3),
            run_sync_reserve_then_ready(
                Emitter::machine(OutputFormat::Ndjson),
                &manager,
                "tok",
                "job_retryable_lease",
                Duration::from_millis(15),
                None,
                async {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    Ok(SyncAndReserveOutcome::Rejected {
                        sync_event: None,
                        materialization: None,
                        error: None,
                        code: ExitCode::Success,
                    })
                },
            ),
        )
        .await
        .expect("应在超时内被 dead_rx 打断")
        .expect("业务拒绝不应冒泡 Err");

        assert_eq!(code, ExitCode::NotReady);
        let events = crate::cli::output::test_events::take();
        match events.last() {
            Some(IdeEvent::Error(err)) => {
                assert_eq!(err.stage, "lease");
                assert_eq!(err.code, "WORKSPACE_LOCKED");
                assert!(err.retryable, "NotReady 对应错误事件必须标为 retryable=true");
                assert_eq!(err.exit_code, ExitCode::NotReady.as_i32() as i64);
            }
            other => panic!("最后一条事件必须是 IdeEvent::Error，实际: {other:?}"),
        }
    }

    /// 覆盖两条不变量：
    /// 1. 租约在 reserve → ready 间隙真实过期时，`POST /ready` 直接收到 `410 LEASE_EXPIRED` 并走拒绝出口；
    /// 2. 机器面事件严格按 `Warning(materialization，若有) → SyncCompleted → Error` 顺序发射，
    ///    终态 `Error` 必在最后（不再倒挂到 `SyncCompleted` 之前）。
    #[tokio::test]
    async fn execute_ready_rejected_with_lease_expired_emits_warning_sync_completed_then_error() {
        crate::cli::output::test_events::enable();
        let root = temp_dir("ready-lease-expired-order");
        let ext_dir = temp_dir("ready-lease-expired-ext");
        let ext_file = ext_dir.join("external.txt");
        std::fs::write(&ext_file, "external-payload").unwrap();
        std::fs::write(root.join("input.txt"), "source").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&ext_file, root.join("ext-link.txt")).unwrap();

        let runner_base = spawn_fast_sync_runner().await;
        let cancel_calls = Arc::new(AtomicUsize::new(0));
        let manager_router = Router::new()
            .route(
                "/v1/builds",
                post({
                    let runner_base = runner_base.clone();
                    move |_body: axum::body::Bytes| {
                        let runner_base = runner_base.clone();
                        async move {
                            Json(serde_json::json!({
                                "jobId": "job_ready_exp", "jobSecret": "secret1", "status": "leased",
                                "runner": {"id": "run_test1", "name": "runner-a", "httpUrl": runner_base},
                                "wsPath": "/tmp/ws", "leaseUntil": 9_999,
                                "workspaceQueuePosition": 0, "runnerQueuePosition": null, "etaSeconds": null
                            }))
                        }
                    }
                }),
            )
            .route(
                "/v1/builds/{id}/lease",
                put(|_body: axum::body::Bytes| async { Json(serde_json::json!({"leaseUntil": 9_999})) }),
            )
            .route(
                "/v1/builds/{id}/ready",
                post(|_body: axum::body::Bytes| async {
                    (
                        StatusCode::GONE,
                        Json(serde_json::json!({"error": "lease expired", "code": "LEASE_EXPIRED"})),
                    )
                }),
            )
            .route(
                "/v1/builds/{id}",
                axum::routing::delete({
                    let cancel_calls = cancel_calls.clone();
                    move || {
                        let cancel_calls = cancel_calls.clone();
                        async move {
                            cancel_calls.fetch_add(1, Ordering::SeqCst);
                            Json(serde_json::json!({"jobId": "job_ready_exp", "status": "canceled"}))
                        }
                    }
                }),
            );
        let manager = ManagerClient::new(spawn(manager_router).await);

        let code = execute(
            Emitter::machine(OutputFormat::Ndjson),
            &run_args(),
            &["true".to_string()],
            None,
            &root,
            &project(),
            0.4,
            NetworkMode::HttpOnly,
            false,
            &manager,
            Some(HttpWorkspaceSyncTestOverride::for_tests()),
        )
        .await
        .expect("POST /ready 410 应走业务拒绝出口");

        assert_eq!(code, ExitCode::Usage);
        assert_eq!(cancel_calls.load(Ordering::SeqCst), 1, "POST /ready 被拒必须调用 abandon_job");

        let events = crate::cli::output::test_events::take();
        let sync_idx = events
            .iter()
            .position(|e| matches!(e, IdeEvent::SyncCompleted(_)))
            .expect("同步已完成，应发出 SyncCompleted");
        let err_idx = events
            .iter()
            .position(|e| matches!(e, IdeEvent::Error(err) if err.stage == "ready" && err.code == "LEASE_EXPIRED"))
            .expect("POST /ready 被拒应发出 stage=ready code=LEASE_EXPIRED 的 Error");
        #[cfg(unix)]
        {
            let warn_idx = events
                .iter()
                .position(|e| matches!(e, IdeEvent::Warning(w) if w.code == "EXTERNAL_SYMLINKS_MATERIALIZED"))
                .expect("含外部符号链接时应发出物化 Warning");
            assert!(
                warn_idx < sync_idx,
                "Warning 必须在 SyncCompleted 之前（实际 warn={warn_idx}, sync={sync_idx}）: {events:?}"
            );
        }
        assert!(
            sync_idx < err_idx,
            "SyncCompleted 必须在终态 Error 之前，不再倒挂（实际 sync={sync_idx}, err={err_idx}）: {events:?}"
        );
        assert_eq!(
            err_idx + 1,
            events.len(),
            "终态 Error 必须是最后一条事件: {events:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&ext_dir);
    }

    /// 同步后续租被拒时同样必须严格按 `SyncCompleted → Error` 顺序发射，且不调用 `reserve`/`ready`。
    #[tokio::test]
    async fn execute_post_sync_renew_rejected_emits_sync_completed_before_error() {
        crate::cli::output::test_events::enable();
        let root = temp_dir("post-sync-renew-order");
        std::fs::write(root.join("input.txt"), "source").unwrap();
        let reserve_calls = Arc::new(AtomicUsize::new(0));
        let ready_calls = Arc::new(AtomicUsize::new(0));
        let lease_calls = Arc::new(AtomicUsize::new(0));

        let runner_router = Router::new()
            .route(
                "/v1/sync/{project}/workspace-init",
                put(|_body: axum::body::Bytes| async {
                    Json(serde_json::json!({"syncRulesHash": "sha256:abc", "manifestVersion": 1, "rebuilt": true}))
                }),
            )
            .route(
                "/v1/sync/{project}/manifest",
                get(|| async { Json(serde_json::json!({"manifestVersion": 1, "entries": []})) }),
            )
            .route(
                "/v1/sync/{project}/full",
                post(|_body: axum::body::Bytes| async { Json(serde_json::json!({"manifestVersion": 2})) }),
            )
            .route(
                "/v1/sync/{project}/reserve",
                post({
                    let reserve_calls = reserve_calls.clone();
                    move |_body: axum::body::Bytes| {
                        let reserve_calls = reserve_calls.clone();
                        async move {
                            reserve_calls.fetch_add(1, Ordering::SeqCst);
                            Json(serde_json::json!({"reservationId": "rsv_1", "manifestVersion": 2, "expiresAt": 9_999}))
                        }
                    }
                }),
            );
        let runner_base = spawn(runner_router).await;

        let manager_router = Router::new()
            .route(
                "/v1/builds",
                post({
                    let runner_base = runner_base.clone();
                    move |_body: axum::body::Bytes| {
                        let runner_base = runner_base.clone();
                        async move {
                            Json(serde_json::json!({
                                "jobId": "job_renew_rej", "jobSecret": "secret1", "status": "leased",
                                "runner": {"id": "run_test1", "name": "runner-a", "httpUrl": runner_base},
                                "wsPath": "/tmp/ws", "leaseUntil": 9_999,
                                "workspaceQueuePosition": 0, "runnerQueuePosition": null, "etaSeconds": null
                            }))
                        }
                    }
                }),
            )
            .route(
                "/v1/builds/{id}/lease",
                put({
                    let lease_calls = lease_calls.clone();
                    move |_body: axum::body::Bytes| {
                        let lease_calls = lease_calls.clone();
                        async move {
                            if lease_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                                (StatusCode::OK, Json(serde_json::json!({"leaseUntil": 9_999}))).into_response()
                            } else {
                                (
                                    StatusCode::GONE,
                                    Json(serde_json::json!({"error": "lease expired", "code": "LEASE_EXPIRED"})),
                                )
                                    .into_response()
                            }
                        }
                    }
                }),
            )
            .route(
                "/v1/builds/{id}/ready",
                post({
                    let ready_calls = ready_calls.clone();
                    move |_body: axum::body::Bytes| {
                        let ready_calls = ready_calls.clone();
                        async move {
                            ready_calls.fetch_add(1, Ordering::SeqCst);
                            Json(serde_json::json!({"status": "queued", "runnerQueuePosition": 0, "etaSeconds": null}))
                        }
                    }
                }),
            )
            .route(
                "/v1/builds/{id}",
                axum::routing::delete(|| async {
                    Json(serde_json::json!({"jobId": "job_renew_rej", "status": "canceled"}))
                }),
            );
        let manager = ManagerClient::new(spawn(manager_router).await);

        let code = execute(
            Emitter::machine(OutputFormat::Ndjson),
            &run_args(),
            &["true".to_string()],
            None,
            &root,
            &project(),
            0.4,
            NetworkMode::HttpOnly,
            false,
            &manager,
            Some(HttpWorkspaceSyncTestOverride::for_tests()),
        )
        .await
        .expect("同步后续租被拒应走业务出口");

        assert_eq!(code, ExitCode::Usage);
        assert_eq!(reserve_calls.load(Ordering::SeqCst), 0);
        assert_eq!(ready_calls.load(Ordering::SeqCst), 0);

        let events = crate::cli::output::test_events::take();
        let sync_idx = events
            .iter()
            .position(|e| matches!(e, IdeEvent::SyncCompleted(_)))
            .expect("sync 已完成，应发出 SyncCompleted");
        let err_idx = events
            .iter()
            .position(|e| matches!(e, IdeEvent::Error(err) if err.stage == "sync" && err.code == "LEASE_EXPIRED"))
            .expect("同步后续租被拒应发出 Error");
        assert!(sync_idx < err_idx, "SyncCompleted 必须在 Error 之前: {events:?}");
        assert_eq!(err_idx + 1, events.len(), "Error 必须是最后一条事件: {events:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// `CtrlCWatch` 在 `POST /ready` 前后边界的正反对照：
    /// 1. `POST /ready` 在途期间收到 cancel → 立即中断并调用 `abandon_job()`，返回 `ExitCode::Canceled`；
    /// 2. `POST /ready` 成功返回之后收到 cancel → 停止本地观察返回 `ExitCode::Canceled`，绝不调用 `abandon_job()`。
    #[tokio::test]
    async fn execute_cancel_during_ready_abandons_but_cancel_after_ready_does_not() {
        // 场景 A：POST /ready 在途期间取消 → 必须调用 abandon_job。
        {
            let root = temp_dir("cancel-during-ready");
            std::fs::write(root.join("input.txt"), "source").unwrap();
            let runner_base = spawn_fast_sync_runner().await;
            let reached_ready = Arc::new(tokio::sync::Notify::new());
            let cancel_calls = Arc::new(AtomicUsize::new(0));

            let manager_router = Router::new()
                .route(
                    "/v1/builds",
                    post({
                        let runner_base = runner_base.clone();
                        move |_body: axum::body::Bytes| {
                            let runner_base = runner_base.clone();
                            async move {
                                Json(serde_json::json!({
                                    "jobId": "job_cancel_ready", "jobSecret": "secret1", "status": "leased",
                                    "runner": {"id": "run_test1", "name": "runner-a", "httpUrl": runner_base},
                                    "wsPath": "/tmp/ws", "leaseUntil": 9_999,
                                    "workspaceQueuePosition": 0, "runnerQueuePosition": null, "etaSeconds": null
                                }))
                            }
                        }
                    }),
                )
                .route("/v1/builds/{id}/lease", put(|_body: axum::body::Bytes| async { Json(serde_json::json!({"leaseUntil": 9_999})) }))
                .route(
                    "/v1/builds/{id}/ready",
                    post({
                        let reached_ready = reached_ready.clone();
                        move |_body: axum::body::Bytes| {
                            let reached_ready = reached_ready.clone();
                            async move {
                                reached_ready.notify_one();
                                tokio::time::sleep(Duration::from_secs(30)).await;
                                Json(serde_json::json!({"status": "queued", "runnerQueuePosition": 0, "etaSeconds": null}))
                            }
                        }
                    }),
                )
                .route(
                    "/v1/builds/{id}",
                    axum::routing::delete({
                        let cancel_calls = cancel_calls.clone();
                        move || {
                            let cancel_calls = cancel_calls.clone();
                            async move {
                                cancel_calls.fetch_add(1, Ordering::SeqCst);
                                Json(serde_json::json!({"jobId": "job_cancel_ready", "status": "canceled"}))
                            }
                        }
                    }),
                );
            let manager = ManagerClient::new(spawn(manager_router).await);

            let cancel = tokio_util::sync::CancellationToken::new();
            let _guard = ctrl_c_test_support::install_cancel_override(cancel.clone());
            let canceller = {
                let cancel = cancel.clone();
                let reached_ready = reached_ready.clone();
                tokio::spawn(async move {
                    reached_ready.notified().await;
                    cancel.cancel();
                })
            };

            let code = tokio::time::timeout(
                Duration::from_secs(3),
                execute(
                    Emitter::human(),
                    &run_args(),
                    &["true".to_string()],
                    None,
                    &root,
                    &project(),
                    0.4,
                    NetworkMode::HttpOnly,
                    false,
                    &manager,
                    Some(HttpWorkspaceSyncTestOverride::for_tests()),
                ),
            )
            .await
            .expect("POST /ready 在途必须响应 Ctrl+C，不能挂满 30s")
            .unwrap();
            canceller.await.unwrap();
            assert_eq!(code, ExitCode::Canceled);
            assert_eq!(
                cancel_calls.load(Ordering::SeqCst),
                1,
                "POST /ready 尚未成功返回前取消必须调用 abandon_job"
            );
            let _ = std::fs::remove_dir_all(&root);
        }

        // 场景 B：POST /ready 成功返回之后取消 → 绝不调用 abandon_job。
        {
            let root = temp_dir("cancel-after-ready");
            std::fs::write(root.join("input.txt"), "source").unwrap();
            let runner_base = spawn_fast_sync_runner().await;
            let entered_wait = Arc::new(tokio::sync::Notify::new());
            let cancel_calls = Arc::new(AtomicUsize::new(0));

            let manager_router = Router::new()
                .route(
                    "/v1/builds",
                    post({
                        let runner_base = runner_base.clone();
                        move |_body: axum::body::Bytes| {
                            let runner_base = runner_base.clone();
                            async move {
                                Json(serde_json::json!({
                                    "jobId": "job_after_ready", "jobSecret": "secret1", "status": "leased",
                                    "runner": {"id": "run_test1", "name": "runner-a", "httpUrl": runner_base},
                                    "wsPath": "/tmp/ws", "leaseUntil": 9_999,
                                    "workspaceQueuePosition": 0, "runnerQueuePosition": null, "etaSeconds": null
                                }))
                            }
                        }
                    }),
                )
                .route("/v1/builds/{id}/lease", put(|_body: axum::body::Bytes| async { Json(serde_json::json!({"leaseUntil": 9_999})) }))
                .route(
                    "/v1/builds/{id}/ready",
                    post(|_body: axum::body::Bytes| async {
                        Json(serde_json::json!({"status": "queued", "runnerQueuePosition": 0, "etaSeconds": null}))
                    }),
                )
                .route(
                    "/v1/builds/{id}",
                    get({
                        let entered_wait = entered_wait.clone();
                        move || {
                            let entered_wait = entered_wait.clone();
                            async move {
                                entered_wait.notify_one();
                                Json(snapshot("queued"))
                            }
                        }
                    })
                    .delete({
                        let cancel_calls = cancel_calls.clone();
                        move || {
                            let cancel_calls = cancel_calls.clone();
                            async move {
                                cancel_calls.fetch_add(1, Ordering::SeqCst);
                                Json(serde_json::json!({"jobId": "job_after_ready", "status": "canceled"}))
                            }
                        }
                    }),
                );
            let manager = ManagerClient::new(spawn(manager_router).await);

            let cancel = tokio_util::sync::CancellationToken::new();
            let _guard = ctrl_c_test_support::install_cancel_override(cancel.clone());
            let canceller = {
                let cancel = cancel.clone();
                let entered_wait = entered_wait.clone();
                tokio::spawn(async move {
                    entered_wait.notified().await;
                    cancel.cancel();
                })
            };

            let code = tokio::time::timeout(
                Duration::from_secs(3),
                execute(
                    Emitter::human(),
                    &run_args(),
                    &["true".to_string()],
                    None,
                    &root,
                    &project(),
                    0.4,
                    NetworkMode::HttpOnly,
                    false,
                    &manager,
                    Some(HttpWorkspaceSyncTestOverride::for_tests()),
                ),
            )
            .await
            .expect("POST /ready 之后等待阶段应响应 Ctrl+C 退出本地观察")
            .unwrap();
            canceller.await.unwrap();
            assert_eq!(code, ExitCode::Canceled);
            assert_eq!(
                cancel_calls.load(Ordering::SeqCst),
                0,
                "POST /ready 成功后 job 已入队，Ctrl+C 绝不能误调 abandon_job"
            );
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// 早退点 1（`resolve_effective` 失败）：补发终态 `IdeEvent::Error`（`INVALID_TASK_OR_ARGS`）
    /// 且保持退出码 `ExitCode::Usage` 不变。
    #[tokio::test]
    async fn execute_invalid_image_arg_emits_terminal_error_and_returns_usage() {
        crate::cli::output::test_events::enable();
        let root = temp_dir("early-return-invalid-args");
        let manager = ManagerClient::new("http://127.0.0.1:1".to_string());
        let args = RunArgs { image: Some("nonexistent-image".to_string()), ..run_args() };

        let code = execute(
            Emitter::machine(OutputFormat::Ndjson),
            &args,
            &["true".to_string()],
            None,
            &root,
            &project(),
            0.4,
            NetworkMode::HttpOnly,
            false,
            &manager,
            None,
        )
        .await
        .expect("参数解析失败应走业务 Usage 出口而非 Infra Err");

        assert_eq!(code, ExitCode::Usage);
        let events = crate::cli::output::test_events::take();
        match events.last() {
            Some(IdeEvent::Error(err)) => {
                assert_eq!(err.job_id, None);
                assert_eq!(err.stage, "config");
                assert_eq!(err.code, "INVALID_TASK_OR_ARGS");
                assert!(!err.retryable);
                assert_eq!(err.exit_code, ExitCode::Usage.as_i32() as i64);
            }
            other => panic!("resolve_effective 失败必须发出终态 IdeEvent::Error，实际: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 早退点 2（`image_request` 不支持的镜像来源）：补发终态 `IdeEvent::Error`
    /// （`UNSUPPORTED_IMAGE_SOURCE`）且保持退出码 `ExitCode::Usage` 不变。
    #[tokio::test]
    async fn execute_unsupported_image_source_emits_terminal_error_and_returns_usage() {
        crate::cli::output::test_events::enable();
        let root = temp_dir("early-return-unsupported-image");
        let manager = ManagerClient::new("http://127.0.0.1:1".to_string());
        let mut proj = project();
        proj.images.insert(
            "dockerfile-img".to_string(),
            ImageSource::Dockerfile { dockerfile: "Dockerfile".to_string(), context: None },
        );
        let args = RunArgs { image: Some("dockerfile-img".to_string()), ..run_args() };

        let code = execute(
            Emitter::machine(OutputFormat::Ndjson),
            &args,
            &["true".to_string()],
            None,
            &root,
            &proj,
            0.4,
            NetworkMode::HttpOnly,
            false,
            &manager,
            None,
        )
        .await
        .expect("不支持的镜像来源应走业务 Usage 出口而非 Infra Err");

        assert_eq!(code, ExitCode::Usage);
        let events = crate::cli::output::test_events::take();
        match events.last() {
            Some(IdeEvent::Error(err)) => {
                assert_eq!(err.job_id, None);
                assert_eq!(err.stage, "config");
                assert_eq!(err.code, "UNSUPPORTED_IMAGE_SOURCE");
                assert!(!err.retryable);
                assert_eq!(err.exit_code, ExitCode::Usage.as_i32() as i64);
            }
            other => panic!("image_request 失败必须发出终态 IdeEvent::Error，实际: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 早退点 3（`wait_for_runner` `TimedOut`）：补发终态 `IdeEvent::Error`
    /// （`QUEUE_WAIT_TIMEOUT`，`retryable=true`），继续调用 `abandon_job()` 并保持 `ExitCode::Infra`。
    #[tokio::test]
    async fn execute_queue_wait_timeout_emits_terminal_error_abandons_and_returns_infra() {
        crate::cli::output::test_events::enable();
        let root = temp_dir("early-return-queue-timeout");
        std::fs::write(root.join("input.txt"), "source").unwrap();
        let cancel_calls = Arc::new(AtomicUsize::new(0));
        let manager_router = Router::new()
            .route(
                "/v1/builds",
                post(|_body: axum::body::Bytes| async {
                    Json(serde_json::json!({
                        "jobId": "job_wait_timeout", "status": "waiting", "runner": null,
                        "wsPath": null, "jobSecret": "secret1", "leaseUntil": null,
                        "workspaceQueuePosition": 1, "runnerQueuePosition": null,
                        "etaSeconds": null, "allocationStats": null
                    }))
                }),
            )
            .route(
                "/v1/builds/{id}",
                get(|| async {
                    Json(serde_json::json!({
                        "jobId": "job_wait_timeout", "project": "demo", "command": ["true"], "artifacts": [],
                        "status": "waiting", "timeline": {"createdAt": 1},
                        "jobSecret": "secret1", "runner": null,
                        "workspaceQueuePosition": 1, "runnerQueuePosition": null,
                        "etaSeconds": null, "uncertainSince": null, "syncStats": null,
                        "allocationStats": null, "executionStats": null,
                        "error": null, "errorCode": null, "jobSecretExpiresAt": null
                    }))
                })
                .delete({
                    let cancel_calls = cancel_calls.clone();
                    move || {
                        let cancel_calls = cancel_calls.clone();
                        async move {
                            cancel_calls.fetch_add(1, Ordering::SeqCst);
                            Json(serde_json::json!({"jobId": "job_wait_timeout", "status": "canceled"}))
                        }
                    }
                }),
            );
        let manager = ManagerClient::new(spawn(manager_router).await);
        let args = RunArgs { wait_timeout: Some(1), ..run_args() };

        let code = execute(
            Emitter::machine(OutputFormat::Ndjson),
            &args,
            &["true".to_string()],
            None,
            &root,
            &project(),
            0.4,
            NetworkMode::HttpOnly,
            false,
            &manager,
            None,
        )
        .await
        .expect("排队超时应走 Ok(ExitCode::Infra) 出口");

        assert_eq!(code, ExitCode::Infra);
        assert_eq!(cancel_calls.load(Ordering::SeqCst), 1, "排队超时仍须调用 abandon_job");
        let events = crate::cli::output::test_events::take();
        match events.last() {
            Some(IdeEvent::Error(err)) => {
                assert_eq!(err.job_id.as_deref(), Some("job_wait_timeout"));
                assert_eq!(err.stage, "queue");
                assert_eq!(err.code, "QUEUE_WAIT_TIMEOUT");
                assert!(err.retryable, "QUEUE_WAIT_TIMEOUT 应标为 retryable=true");
                assert_eq!(err.exit_code, ExitCode::Infra.as_i32() as i64);
                assert!(
                    err.message.contains("等待分配 runner 超时"),
                    "错误消息应包含等待超时说明，实际: {}",
                    err.message
                );
            }
            other => panic!("wait_for_runner 超时必须发出终态 IdeEvent::Error，实际: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    // ── 48 号 Phase 1（P1-3 / P1-4）端到端测试：run --task 钩子闭环 + 全池选路与单次无损回退 ──

    async fn spawn_runner_with_artifact(artifact_bytes: Vec<u8>) -> (String, String) {
        use sha2::{Digest, Sha256};
        let digest = format!("{:x}", Sha256::digest(&artifact_bytes));
        let bytes_for_route = artifact_bytes.clone();
        let runner_router = Router::new()
            .route(
                "/v1/sync/{project}/workspace-init",
                put(|_body: axum::body::Bytes| async {
                    Json(serde_json::json!({"syncRulesHash": "sha256:abc", "manifestVersion": 1, "rebuilt": true}))
                }),
            )
            .route(
                "/v1/sync/{project}/manifest",
                get(|| async { Json(serde_json::json!({"manifestVersion": 1, "entries": []})) }),
            )
            .route(
                "/v1/sync/{project}/full",
                post(|_body: axum::body::Bytes| async { Json(serde_json::json!({"manifestVersion": 2})) }),
            )
            .route(
                "/v1/sync/{project}/reserve",
                post(|_body: axum::body::Bytes| async {
                    Json(serde_json::json!({"reservationId": "rsv_1", "manifestVersion": 2, "expiresAt": 9_999}))
                }),
            )
            .route(
                "/v1/jobs/{id}/logs",
                get(|| async {
                    (
                        StatusCode::OK,
                        "event: log\ndata: {\"seq\":1,\"line\":\"BUILD OUTPUT\"}\n\nevent: done\ndata: {}\n\n",
                    )
                        .into_response()
                }),
            )
            .route(
                "/v1/jobs/{id}/artifacts/{index}",
                get(move || {
                    let body = bytes_for_route.clone();
                    async move { (StatusCode::OK, body) }
                }),
            );
        (spawn(runner_router).await, digest)
    }

    async fn spawn_e2e_manager_with_artifact(
        job_id: &str,
        runner_base: String,
        artifact_size: usize,
        artifact_sha256: String,
        terminal_status: &'static str,
    ) -> (String, Arc<AtomicUsize>) {
        let submit_calls = Arc::new(AtomicUsize::new(0));
        let status_calls = Arc::new(AtomicUsize::new(0));
        let job_id_str = job_id.to_string();

        let make_snapshot = {
            let job_id_str = job_id_str.clone();
            let runner_base = runner_base.clone();
            let artifact_sha256 = artifact_sha256.clone();
            move |status: &str| {
                let artifacts = if status == "succeeded" {
                    serde_json::json!([{
                        "downloadUrl": "http://ignored",
                        "index": 0,
                        "name": "app.bin",
                        "relativePath": "out/app.bin",
                        "size": artifact_size,
                        "sha256": artifact_sha256,
                    }])
                } else {
                    serde_json::json!([])
                };
                serde_json::json!({
                    "jobId": job_id_str,
                    "project": "demo",
                    "command": ["true"],
                    "artifacts": artifacts,
                    "status": status,
                    "timeline": {"createdAt": 1, "promotedAt": null, "readyAt": null, "assignedAt": null, "startedAt": null, "finishedAt": null},
                    "jobSecret": "sec_e2e",
                    "runner": {
                        "id": "run_1",
                        "name": "mock-runner",
                        "httpUrl": runner_base,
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
                    "jobSecretExpiresAt": null,
                })
            }
        };

        let router = Router::new()
            .route(
                "/v1/builds",
                post({
                    let submit_calls = submit_calls.clone();
                    let job_id_str = job_id_str.clone();
                    let runner_base = runner_base.clone();
                    move |_body: axum::body::Bytes| {
                        let submit_calls = submit_calls.clone();
                        let job_id_str = job_id_str.clone();
                        let runner_base = runner_base.clone();
                        async move {
                            submit_calls.fetch_add(1, Ordering::SeqCst);
                            Json(serde_json::json!({
                                "jobId": job_id_str,
                                "status": "leased",
                                "jobSecret": "sec_e2e",
                                "runner": {
                                    "id": "run_1",
                                    "name": "mock-runner",
                                    "httpUrl": runner_base,
                                },
                                "workspaceQueuePosition": 0,
                                "runnerQueuePosition": 0,
                                "etaSeconds": null,
                            }))
                        }
                    }
                }),
            )
            .route(
                "/v1/builds/{id}/lease",
                put(|| async { Json(serde_json::json!({"leaseUntil": 999_999})) }),
            )
            .route(
                "/v1/builds/{id}/ready",
                post(|| async {
                    Json(serde_json::json!({"status": "queued", "runnerQueuePosition": 0, "etaSeconds": null}))
                }),
            )
            .route(
                "/v1/builds/{id}",
                get({
                    let status_calls = status_calls.clone();
                    let make_snapshot = make_snapshot.clone();
                    move || {
                        let status_calls = status_calls.clone();
                        let make_snapshot = make_snapshot.clone();
                        async move {
                            if status_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                                Json(make_snapshot("running"))
                            } else {
                                Json(make_snapshot(terminal_status))
                            }
                        }
                    }
                }),
            )
            .route(
                "/v1/builds/{id}/pull-observations",
                post(|| async { StatusCode::NO_CONTENT }),
            );

        (spawn(router).await, submit_calls)
    }

    #[tokio::test]
    async fn p1_3_task_client_before_runs_after_project_before_and_failure_aborts_with_zero_submit() {
        crate::cli::output::test_events::enable();
        let root = temp_dir("p1-3-before-order");
        std::fs::write(root.join("input.txt"), "source").unwrap();
        let order_log = root.join("order.log");

        let submit_calls = Arc::new(AtomicUsize::new(0));
        let router = Router::new().route(
            "/v1/builds",
            post({
                let submit_calls = submit_calls.clone();
                move || {
                    let submit_calls = submit_calls.clone();
                    async move {
                        submit_calls.fetch_add(1, Ordering::SeqCst);
                        StatusCode::INTERNAL_SERVER_ERROR
                    }
                }
            }),
        );
        let mgr_url = spawn(router).await;
        let manager = ManagerClient::new(mgr_url.clone());

        let mut proj = project();
        proj.manager_url = Some(mgr_url);
        proj.hooks = vec![client_before(
            vec![vec![
                "sh",
                "-c",
                &format!("echo project >> {}", order_log.display()),
            ]],
            30,
        )];
        proj.tasks.insert(
            "build-with-before".into(),
            crate::config::project::TaskConfig {
                script: vec![vec!["true".into()]],
                hooks: vec![client_before(
                    vec![vec![
                        "sh",
                        "-c",
                        &format!("echo task >> {} && exit 17", order_log.display()),
                    ]],
                    30,
                )],
                ..Default::default()
            },
        );
        let opts = super::super::task::TaskOptions {
            task: Some("build-with-before".into()),
            ..Default::default()
        };
        let plan = super::super::task::resolve_task_plan(&proj, &run_args(), &[], &opts).unwrap();

        let code = execute_plan(
            Emitter::machine(OutputFormat::Ndjson),
            &run_args(),
            None,
            &root,
            &proj,
            0.4,
            NetworkMode::HttpOnly,
            false,
            &manager,
            Some(HttpWorkspaceSyncTestOverride::for_tests()),
            &plan,
        )
        .await
        .expect("task client.before 失败应走 LocalActionFailed 而非 Infra");

        assert_eq!(code, ExitCode::LocalActionFailed, "任务级 client.before 非零必须返回退出码 6");
        assert_eq!(submit_calls.load(Ordering::SeqCst), 0, "client.before 失败必须零提交");
        let order = std::fs::read_to_string(&order_log).unwrap();
        assert_eq!(order, "project\ntask\n", "必须固定先工程级 client.before，再任务级 client.before");
        let events = crate::cli::output::test_events::take();
        assert!(
            events.iter().any(|e| matches!(e, IdeEvent::Error(err) if err.job_id.is_none() && err.exit_code == 6)),
            "必须发出 jobId=null、exitCode=6 的 Error 事件: {events:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn p1_3_run_task_client_after_success_cow_isolation_and_single_completed_event() {
        crate::cli::output::test_events::enable();
        let root = temp_dir("p1-3-after-ok");
        std::fs::write(root.join("input.txt"), "source").unwrap();
        let payload = b"original-artifact-bytes-v1".to_vec();
        let (runner_url, sha256) = spawn_runner_with_artifact(payload.clone()).await;
        let (mgr_url, submit_calls) =
            spawn_e2e_manager_with_artifact("job_p1_3_ok", runner_url, payload.len(), sha256, "succeeded").await;
        let manager = ManagerClient::new(mgr_url.clone());

        // client.after 修改 work/ 中的副本，并在 $FORGE_RESULT_DIR 中写出衍生交付物
        let script = r#"
set -e
WORK_FILE=$(node -e 'const fs=require("fs");const d=JSON.parse(fs.readFileSync(process.env.FORGE_CONTEXT_FILE,"utf8"));console.log(d.artifacts[0].path);')
echo "mutated-in-work" > "$WORK_FILE"
echo "final-deliverable" > "$FORGE_RESULT_DIR/final.out"
"#;
        let mut proj = project();
        proj.manager_url = Some(mgr_url);
        proj.tasks.insert(
            "pkg".into(),
            crate::config::project::TaskConfig {
                script: vec![vec!["true".into()]],
                hooks: vec![crate::config::project::HookSpec {
                    on: HookOn::Client,
                    phase: HookPhase::After,
                    script: vec![vec!["sh".into(), "-c".into(), script.into()]],
                    plugin: None,
                    action: None,
                    timeout_secs: 60,
                }],
                ..Default::default()
            },
        );
        let args_pull = RunArgs { no_pull: false, ..run_args() };
        let opts = super::super::task::TaskOptions {
            task: Some("pkg".into()),
            ..Default::default()
        };
        let plan = super::super::task::resolve_task_plan(&proj, &args_pull, &[], &opts).unwrap();

        let code = execute_plan(
            Emitter::machine(OutputFormat::Ndjson),
            &args_pull,
            None,
            &root,
            &proj,
            0.4,
            NetworkMode::HttpOnly,
            false,
            &manager,
            Some(HttpWorkspaceSyncTestOverride::for_tests()),
            &plan,
        )
        .await
        .expect("run --task client.after 成功路径不应报 Infra");

        assert_eq!(code, ExitCode::Success);
        assert_eq!(submit_calls.load(Ordering::SeqCst), 1);

        // 验证 raw/ 保持原始字节未受 work/ 篡改影响，且 result/final.out 落盘
        let local_job_dir = root.join(".forge").join("local-actions").join("job_p1_3_ok");
        let mut found_raw = false;
        let mut found_result = false;
        for entry in walkdir::WalkDir::new(&local_job_dir).into_iter().flatten() {
            let p = entry.path();
            if p.ends_with("raw/out/app.bin") {
                assert_eq!(std::fs::read(p).unwrap(), payload, "raw/ 字节必须原样保留，不受 work/ 修改影响");
                found_raw = true;
            }
            if p.ends_with("result/final.out") {
                assert_eq!(std::fs::read_to_string(p).unwrap().trim(), "final-deliverable");
                found_result = true;
            }
        }
        assert!(found_raw, "必须存在隔离 raw/ 原始产物目录");
        assert!(found_result, "必须存在隔离 result/ 最终输出");

        // 严格验证全程仅发 1 次 CompletedEvent，且 jobStatus=Succeeded, exitCode=0
        let events = crate::cli::output::test_events::take();
        let completed: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                IdeEvent::Completed(c) => Some(c),
                _ => None,
            })
            .collect();
        assert_eq!(completed.len(), 1, "全程必须严格只发 1 次 CompletedEvent，实际: {completed:?}");
        assert!(matches!(completed[0].job_status, TerminalJobStatus::Succeeded));
        assert_eq!(completed[0].exit_code, 0);

        // 验证 journal 已落盘，独立 `--resume-hooks` 识别已成功且不重跑
        let journal = crate::hooks::journal::Journal::load(&root, "job_p1_3_ok").unwrap();
        let latest = journal.latest_attempt(HookOn::Client, HookPhase::After).expect("journal 应有记录");
        assert_eq!(latest.status, crate::hooks::journal::JournalStatus::Succeeded);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn p1_3_run_task_client_after_failure_emits_single_completed_with_exit_6_and_no_pull_skips_after() {
        // 1. client.after 失败 → 仅发 1 次 CompletedEvent(jobStatus=succeeded, exitCode=6)
        crate::cli::output::test_events::enable();
        let root = temp_dir("p1-3-after-fail");
        std::fs::write(root.join("input.txt"), "source").unwrap();
        let payload = b"artifact-bytes".to_vec();
        let (runner_url, sha256) = spawn_runner_with_artifact(payload.clone()).await;
        let (mgr_url, _) =
            spawn_e2e_manager_with_artifact("job_p1_3_fail", runner_url, payload.len(), sha256, "succeeded").await;
        let manager = ManagerClient::new(mgr_url.clone());

        let mut proj = project();
        proj.manager_url = Some(mgr_url);
        proj.tasks.insert(
            "pkg-fail".into(),
            crate::config::project::TaskConfig {
                script: vec![vec!["true".into()]],
                hooks: vec![crate::config::project::HookSpec {
                    on: HookOn::Client,
                    phase: HookPhase::After,
                    script: vec![vec!["sh".into(), "-c".into(), "exit 9".into()]],
                    plugin: None,
                    action: None,
                    timeout_secs: 60,
                }],
                ..Default::default()
            },
        );
        let args_pull = RunArgs { no_pull: false, ..run_args() };
        let opts = super::super::task::TaskOptions {
            task: Some("pkg-fail".into()),
            ..Default::default()
        };
        let plan = super::super::task::resolve_task_plan(&proj, &args_pull, &[], &opts).unwrap();

        let code = execute_plan(
            Emitter::machine(OutputFormat::Ndjson),
            &args_pull,
            None,
            &root,
            &proj,
            0.4,
            NetworkMode::HttpOnly,
            false,
            &manager,
            Some(HttpWorkspaceSyncTestOverride::for_tests()),
            &plan,
        )
        .await
        .expect("client.after 失败不应冒泡成 Infra");

        assert_eq!(code, ExitCode::LocalActionFailed, "client.after 失败必须返回退出码 6");
        let events = crate::cli::output::test_events::take();
        let completed: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                IdeEvent::Completed(c) => Some(c),
                _ => None,
            })
            .collect();
        assert_eq!(completed.len(), 1, "client.after 失败也必须严格只发 1 次 CompletedEvent: {completed:?}");
        assert!(matches!(completed[0].job_status, TerminalJobStatus::Succeeded));
        assert_eq!(completed[0].exit_code, 6);
        assert!(
            !events.iter().any(|e| matches!(e, IdeEvent::Error(_))),
            "auto-pull 模式下不应再多发冲突的终态 Error 事件: {events:?}"
        );
        let _ = std::fs::remove_dir_all(&root);

        // 2. --no-pull 显式跳过拉取与 client.after，即使 client.after 是 exit 9 也必须以 0 退出
        crate::cli::output::test_events::enable();
        let root2 = temp_dir("p1-3-no-pull");
        std::fs::write(root2.join("input.txt"), "source").unwrap();
        let marker = root2.join("after-should-not-run");
        let (runner_url2, sha256_2) = spawn_runner_with_artifact(payload.clone()).await;
        let (mgr_url2, _) =
            spawn_e2e_manager_with_artifact("job_p1_3_nopull", runner_url2, payload.len(), sha256_2, "succeeded").await;
        let manager2 = ManagerClient::new(mgr_url2.clone());
        let mut proj2 = project();
        proj2.manager_url = Some(mgr_url2);
        proj2.tasks.insert(
            "pkg-nopull".into(),
            crate::config::project::TaskConfig {
                script: vec![vec!["true".into()]],
                hooks: vec![crate::config::project::HookSpec {
                    on: HookOn::Client,
                    phase: HookPhase::After,
                    script: vec![vec!["sh".into(), "-c".into(), format!("touch {} && exit 9", marker.display())]],
                    plugin: None,
                    action: None,
                    timeout_secs: 60,
                }],
                ..Default::default()
            },
        );
        let args_no_pull = RunArgs { no_pull: true, ..run_args() };
        let opts2 = super::super::task::TaskOptions { task: Some("pkg-nopull".into()), ..Default::default() };
        let plan2 = super::super::task::resolve_task_plan(&proj2, &args_no_pull, &[], &opts2).unwrap();
        let code2 = execute_plan(
            Emitter::machine(OutputFormat::Ndjson),
            &args_no_pull,
            None,
            &root2,
            &proj2,
            0.4,
            NetworkMode::HttpOnly,
            false,
            &manager2,
            Some(HttpWorkspaceSyncTestOverride::for_tests()),
            &plan2,
        )
        .await
        .unwrap();
        assert_eq!(code2, ExitCode::Success);
        assert!(!marker.exists(), "--no-pull 时绝不能执行 client.after");
        let _ = std::fs::remove_dir_all(&root2);
    }

    fn make_multi_variant_project(manager_url: String) -> ProjectConfig {
        let toml = format!(
            r#"
name = "demo"
manager_url = "{manager_url}"
token = "fgp_test"

[tasks.multi]
default_variants = ["linux", "macos"]

[tasks.multi.variants.linux]
tags = ["linux", "pool-a"]
script = [["bash", "linux.sh"]]

[tasks.multi.variants.macos]
tags = ["macos-pool"]
script = [["bash", "macos.sh"]]
"#
        );
        ProjectConfig::parse_config_str_with_version(&toml, ".forge/config.toml", "v0.30.0").unwrap()
    }

    #[tokio::test]
    async fn p1_4_auto_routing_and_single_lossless_fallback_positives_and_negatives() {
        // ── 正例 1：全池有在线 linux & macos，首提 linux 瞬间 503 NO_RUNNER → auto 单次无损回退 macos（总提交=2）──
        let runner_url = spawn_fast_sync_runner().await;
        let seen_tags: Arc<std::sync::Mutex<Vec<Vec<String>>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let status_calls = Arc::new(AtomicUsize::new(0));
        let router = Router::new()
            .route(
                "/v1/runners",
                get(|| async {
                    Json(serde_json::json!({
                        "items": [
                            { "id": "r1", "name": "linux-1", "state": "active", "online": true, "tags": ["linux", "pool-a"], "activeJobs": 2, "maxConcurrent": 2, "diskFreePct": 50.0 },
                            { "id": "r2", "name": "mac-1", "state": "active", "online": true, "tags": ["macos-pool"], "activeJobs": 0, "maxConcurrent": 2, "diskFreePct": 60.0 }
                        ]
                    }))
                }),
            )
            .route(
                "/v1/builds",
                post({
                    let seen_tags = seen_tags.clone();
                    let runner_url = runner_url.clone();
                    move |Json(body): Json<serde_json::Value>| {
                        let seen_tags = seen_tags.clone();
                        let runner_url = runner_url.clone();
                        async move {
                            let tags: Vec<String> = body["config"]["tags"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .map(|v| v.as_str().unwrap().to_string())
                                .collect();
                            let call_no = {
                                let mut guard = seen_tags.lock().unwrap();
                                guard.push(tags);
                                guard.len()
                            };
                            if call_no == 1 {
                                (
                                    StatusCode::SERVICE_UNAVAILABLE,
                                    Json(serde_json::json!({ "code": "NO_RUNNER", "error": "linux 刚离线" })),
                                )
                                    .into_response()
                            } else {
                                Json(serde_json::json!({
                                    "jobId": "job_fallback_ok",
                                    "status": "leased",
                                    "jobSecret": "sec_fb",
                                    "runner": { "id": "run_r2", "name": "mac-1", "httpUrl": runner_url },
                                    "workspaceQueuePosition": 0,
                                    "runnerQueuePosition": 0,
                                    "etaSeconds": null,
                                }))
                                .into_response()
                            }
                        }
                    }
                }),
            )
            .route("/v1/builds/{id}/lease", put(|| async { Json(serde_json::json!({"leaseUntil": 999_999})) }))
            .route("/v1/builds/{id}/ready", post(|| async { Json(serde_json::json!({"status": "queued", "runnerQueuePosition": 0, "etaSeconds": null})) }))
            .route(
                "/v1/builds/{id}",
                get({
                    let status_calls = status_calls.clone();
                    let runner_url = runner_url.clone();
                    move || {
                        let status_calls = status_calls.clone();
                        let runner_url = runner_url.clone();
                        async move {
                            let st = if status_calls.fetch_add(1, Ordering::SeqCst) == 0 { "running" } else { "succeeded" };
                            Json(serde_json::json!({
                                "jobId": "job_fallback_ok",
                                "project": "demo",
                                "command": ["bash", "macos.sh"],
                                "artifacts": [],
                                "status": st,
                                "timeline": {"createdAt": 1, "promotedAt": null, "readyAt": null, "assignedAt": null, "startedAt": null, "finishedAt": null},
                                "jobSecret": "sec_fb",
                                "runner": { "id": "run_r2", "name": "mac-1", "httpUrl": runner_url },
                                "workspaceQueuePosition": null,
                                "runnerQueuePosition": null,
                                "etaSeconds": null,
                                "uncertainSince": null,
                                "syncStats": null,
                                "allocationStats": null,
                                "executionStats": null,
                                "error": null,
                                "errorCode": null,
                                "jobSecretExpiresAt": null,
                            }))
                        }
                    }
                }),
            );
        let mgr_url = spawn(router).await;
        let manager = ManagerClient::new(mgr_url.clone());
        let proj = make_multi_variant_project(mgr_url);
        let args = RunArgs { no_pull: true, ..run_args() };
        let opts = super::super::task::TaskOptions { task: Some("multi".into()), ..Default::default() };
        let plan = super::super::task::resolve_task_plan(&proj, &args, &[], &opts).unwrap();
        let root = temp_dir("p1-4-fallback-ok");
        std::fs::write(root.join("input.txt"), "src").unwrap();

        let code = execute_plan(
            Emitter::machine(OutputFormat::Ndjson),
            &args,
            None,
            &root,
            &proj,
            0.4,
            NetworkMode::HttpOnly,
            false,
            &manager,
            Some(HttpWorkspaceSyncTestOverride::for_tests()),
            &plan,
        )
        .await
        .unwrap();
        assert_eq!(code, ExitCode::Success, "503 NO_RUNNER 后回退 macos 应成功");
        let calls = seen_tags.lock().unwrap().clone();
        assert_eq!(calls.len(), 2, "总提交次数必须严格为 2");
        assert_eq!(calls[0], vec!["linux", "pool-a"], "即使 linux 节点满载（忙碌不跳槽），首提也必须先试 linux");
        assert_eq!(calls[1], vec!["macos-pool"], "单次无损回退必须切到 macos");
        let _ = std::fs::remove_dir_all(&root);

        // ── 反证 1：显式传 --variant linux 时同款 503 NO_RUNNER 立即中止，总提交=1 ──
        let lock_calls = Arc::new(AtomicUsize::new(0));
        let router_lock = Router::new().route(
            "/v1/builds",
            post({
                let lock_calls = lock_calls.clone();
                move || {
                    let lock_calls = lock_calls.clone();
                    async move {
                        lock_calls.fetch_add(1, Ordering::SeqCst);
                        (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(serde_json::json!({ "code": "NO_RUNNER", "error": "no linux" })),
                        )
                    }
                }
            }),
        );
        let mgr_url_lock = spawn(router_lock).await;
        let proj_lock = make_multi_variant_project(mgr_url_lock.clone());
        let opts_lock = super::super::task::TaskOptions {
            task: Some("multi".into()),
            variant: Some("linux".into()),
            ..Default::default()
        };
        let plan_lock = super::super::task::resolve_task_plan(&proj_lock, &args, &[], &opts_lock).unwrap();
        let root_lock = temp_dir("p1-4-locked");
        std::fs::write(root_lock.join("input.txt"), "src").unwrap();
        let code_lock = execute_plan(
            Emitter::machine(OutputFormat::Ndjson),
            &args,
            None,
            &root_lock,
            &proj_lock,
            0.4,
            NetworkMode::HttpOnly,
            false,
            &ManagerClient::new(mgr_url_lock),
            Some(HttpWorkspaceSyncTestOverride::for_tests()),
            &plan_lock,
        )
        .await
        .unwrap();
        assert_eq!(code_lock, ExitCode::NotReady, "--variant 锁定遇 503 NO_RUNNER 应返回 NotReady(4)");
        assert_eq!(lock_calls.load(Ordering::SeqCst), 1, "--variant 锁定严禁回退，总提交必须为 1");
        let _ = std::fs::remove_dir_all(&root_lock);

        // ── 反证 2：首提成功拿到 jobId 后远端构建失败，绝不切 macos 重提，总提交=1 ──
        let (runner_url2, sha2) = spawn_runner_with_artifact(b"x".to_vec()).await;
        let (mgr_url_fail, fail_submits) =
            spawn_e2e_manager_with_artifact("job_created_then_fail", runner_url2, 1, sha2, "failed").await;
        // 为该 manager 加上 /v1/runners？直接用定制 router 挂载 /v1/runners 与 failed 终态：
        let _ = (mgr_url_fail, fail_submits);
        let created_submits = Arc::new(AtomicUsize::new(0));
        let created_status_calls = Arc::new(AtomicUsize::new(0));
        let runner_url3 = spawn_fast_sync_runner().await;
        let router_after_job = Router::new()
            .route(
                "/v1/runners",
                get(|| async {
                    Json(serde_json::json!({
                        "items": [
                            { "id": "r1", "name": "linux-1", "state": "active", "online": true, "tags": ["linux", "pool-a"], "activeJobs": 0, "maxConcurrent": 2, "diskFreePct": 50.0 },
                            { "id": "r2", "name": "mac-1", "state": "active", "online": true, "tags": ["macos-pool"], "activeJobs": 0, "maxConcurrent": 2, "diskFreePct": 50.0 }
                        ]
                    }))
                }),
            )
            .route(
                "/v1/builds",
                post({
                    let created_submits = created_submits.clone();
                    let runner_url3 = runner_url3.clone();
                    move || {
                        let created_submits = created_submits.clone();
                        let runner_url3 = runner_url3.clone();
                        async move {
                            created_submits.fetch_add(1, Ordering::SeqCst);
                            Json(serde_json::json!({
                                "jobId": "job_already_created",
                                "status": "leased",
                                "jobSecret": "sec_1",
                                "runner": { "id": "run_r1", "name": "linux-1", "httpUrl": runner_url3 },
                                "workspaceQueuePosition": 0,
                                "runnerQueuePosition": 0,
                                "etaSeconds": null,
                            }))
                        }
                    }
                }),
            )
            .route("/v1/builds/{id}/lease", put(|| async { Json(serde_json::json!({"leaseUntil": 999_999})) }))
            .route("/v1/builds/{id}/ready", post(|| async { Json(serde_json::json!({"status": "queued", "runnerQueuePosition": 0, "etaSeconds": null})) }))
            .route(
                "/v1/builds/{id}",
                get({
                    let created_status_calls = created_status_calls.clone();
                    let runner_url3 = runner_url3.clone();
                    move || {
                        let created_status_calls = created_status_calls.clone();
                        let runner_url3 = runner_url3.clone();
                        async move {
                            let st = if created_status_calls.fetch_add(1, Ordering::SeqCst) == 0 { "running" } else { "failed" };
                            Json(serde_json::json!({
                                "jobId": "job_already_created",
                                "project": "demo",
                                "command": ["bash", "linux.sh"],
                                "artifacts": [],
                                "status": st,
                                "timeline": {"createdAt": 1, "promotedAt": null, "readyAt": null, "assignedAt": null, "startedAt": null, "finishedAt": null},
                                "jobSecret": "sec_1",
                                "runner": { "id": "run_r1", "name": "linux-1", "httpUrl": runner_url3 },
                                "workspaceQueuePosition": null,
                                "runnerQueuePosition": null,
                                "etaSeconds": null,
                                "uncertainSince": null,
                                "syncStats": null,
                                "allocationStats": null,
                                "executionStats": null,
                                "error": null,
                                "errorCode": null,
                                "jobSecretExpiresAt": null,
                            }))
                        }
                    }
                }),
            );
        let mgr_url_after = spawn(router_after_job).await;
        let proj_after = make_multi_variant_project(mgr_url_after.clone());
        let plan_after = super::super::task::resolve_task_plan(&proj_after, &args, &[], &opts).unwrap();
        let root_after = temp_dir("p1-4-after-jobid");
        std::fs::write(root_after.join("input.txt"), "src").unwrap();
        let code_after = execute_plan(
            Emitter::machine(OutputFormat::Ndjson),
            &args,
            None,
            &root_after,
            &proj_after,
            0.4,
            NetworkMode::HttpOnly,
            false,
            &ManagerClient::new(mgr_url_after),
            Some(HttpWorkspaceSyncTestOverride::for_tests()),
            &plan_after,
        )
        .await
        .unwrap();
        assert_eq!(code_after, ExitCode::RemoteFailure);
        assert_eq!(created_submits.load(Ordering::SeqCst), 1, "已拿到 jobId 后绝不能重提切换变体");
        let _ = std::fs::remove_dir_all(&root_after);

        // ── 反证 3：裸 502 / 裸 503（无结构化 code）落 Infra(3) 且绝不回退，总提交=1 ──
        for bare_status in [StatusCode::BAD_GATEWAY, StatusCode::SERVICE_UNAVAILABLE] {
            let bare_submits = Arc::new(AtomicUsize::new(0));
            let router_bare = Router::new()
                .route(
                    "/v1/runners",
                    get(|| async {
                        Json(serde_json::json!({
                            "items": [
                                { "id": "r1", "name": "linux-1", "state": "active", "online": true, "tags": ["linux", "pool-a"], "activeJobs": 0, "maxConcurrent": 2, "diskFreePct": 50.0 },
                                { "id": "r2", "name": "mac-1", "state": "active", "online": true, "tags": ["macos-pool"], "activeJobs": 0, "maxConcurrent": 2, "diskFreePct": 50.0 }
                            ]
                        }))
                    }),
                )
                .route(
                    "/v1/builds",
                    post({
                        let bare_submits = bare_submits.clone();
                        move || {
                            let bare_submits = bare_submits.clone();
                            async move {
                                bare_submits.fetch_add(1, Ordering::SeqCst);
                                (bare_status, "proxy error without code")
                            }
                        }
                    }),
                );
            let mgr_url_bare = spawn(router_bare).await;
            let proj_bare = make_multi_variant_project(mgr_url_bare.clone());
            let plan_bare = super::super::task::resolve_task_plan(&proj_bare, &args, &[], &opts).unwrap();
            let root_bare = temp_dir("p1-4-bare-5xx");
            std::fs::write(root_bare.join("input.txt"), "src").unwrap();
            let res = execute_plan(
                Emitter::machine(OutputFormat::Ndjson),
                &args,
                None,
                &root_bare,
                &proj_bare,
                0.4,
                NetworkMode::HttpOnly,
                false,
                &ManagerClient::new(mgr_url_bare),
                Some(HttpWorkspaceSyncTestOverride::for_tests()),
                &plan_bare,
            )
            .await;
            assert!(res.is_err(), "裸 {bare_status} 必须返回 Err（外层映射 Infra(3)）");
            assert_eq!(bare_submits.load(Ordering::SeqCst), 1, "裸 {bare_status} 绝不能回退重试");
            let _ = std::fs::remove_dir_all(&root_bare);
        }

        // ── 反证 4：3 候选变体最多回退 1 次（总提交严格 == 2），且全池无在线节点时零提交 ──
        let three_submits = Arc::new(AtomicUsize::new(0));
        let router_three = Router::new()
            .route(
                "/v1/runners",
                get(|| async {
                    Json(serde_json::json!({
                        "items": [
                            { "id": "r1", "name": "n1", "state": "active", "online": true, "tags": ["t1"], "activeJobs": 0, "maxConcurrent": 1, "diskFreePct": 50.0 },
                            { "id": "r2", "name": "n2", "state": "active", "online": true, "tags": ["t2"], "activeJobs": 0, "maxConcurrent": 1, "diskFreePct": 50.0 },
                            { "id": "r3", "name": "n3", "state": "active", "online": true, "tags": ["t3"], "activeJobs": 0, "maxConcurrent": 1, "diskFreePct": 50.0 }
                        ]
                    }))
                }),
            )
            .route(
                "/v1/builds",
                post({
                    let three_submits = three_submits.clone();
                    move || {
                        let three_submits = three_submits.clone();
                        async move {
                            three_submits.fetch_add(1, Ordering::SeqCst);
                            (
                                StatusCode::SERVICE_UNAVAILABLE,
                                Json(serde_json::json!({ "code": "RUNNER_TAG_UNSATISFIED", "error": "tag missing" })),
                            )
                        }
                    }
                }),
            );
        let mgr_url_three = spawn(router_three).await;
        let toml_three = format!(
            r#"
name = "demo"
manager_url = "{mgr_url_three}"
token = "fgp_test"
[tasks.tri]
default_variants = ["v1", "v2", "v3"]
[tasks.tri.variants.v1]
tags = ["t1"]
script = [["true"]]
[tasks.tri.variants.v2]
tags = ["t2"]
script = [["true"]]
[tasks.tri.variants.v3]
tags = ["t3"]
script = [["true"]]
"#
        );
        let proj_three = ProjectConfig::parse_config_str_with_version(&toml_three, ".forge/config.toml", "v0.30.0").unwrap();
        let opts_three = super::super::task::TaskOptions { task: Some("tri".into()), ..Default::default() };
        let plan_three = super::super::task::resolve_task_plan(&proj_three, &args, &[], &opts_three).unwrap();
        let root_three = temp_dir("p1-4-max-one-fallback");
        std::fs::write(root_three.join("input.txt"), "src").unwrap();
        let code_three = execute_plan(
            Emitter::machine(OutputFormat::Ndjson),
            &args,
            None,
            &root_three,
            &proj_three,
            0.4,
            NetworkMode::HttpOnly,
            false,
            &ManagerClient::new(mgr_url_three),
            Some(HttpWorkspaceSyncTestOverride::for_tests()),
            &plan_three,
        )
        .await
        .unwrap();
        assert_eq!(code_three, ExitCode::NotReady);
        assert_eq!(three_submits.load(Ordering::SeqCst), 2, "最多回退 1 次（总提交 <= 2）");
        let _ = std::fs::remove_dir_all(&root_three);
    }

    #[tokio::test]
    async fn p1_3_dynamic_run_with_cli_hook_client_after_executes_and_emits_single_completed_event() {
        let (runner_url, sha) = spawn_runner_with_artifact(b"dyn-artifact-payload".to_vec()).await;
        let (mgr_url_ok, _) =
            spawn_e2e_manager_with_artifact("job_p1_3_dyn_ok", runner_url.clone(), 20, sha.clone(), "succeeded").await;

        let root_ok = temp_dir("p1-3-dyn-after-ok");
        std::fs::write(root_ok.join("src.txt"), "hello").unwrap();
        let marker = root_ok.join("dyn-after.marker");
        let ctx_copy = root_ok.join("dyn-after-context.json");
        let project_ok = ProjectConfig::parse_config_str_with_version(
            &format!("name = \"demo\"\nmanager_url = \"{mgr_url_ok}\"\ntoken = \"fgp_test\"\n"),
            ".forge/config.toml",
            "v0.30.0",
        )
        .unwrap();

        let args_ok = RunArgs { no_pull: false, ..run_args() };
        let hook_json = serde_json::json!({
            "on": "client",
            "phase": "after",
            "script": [[
                "sh",
                "-c",
                format!("cp \"$FORGE_CONTEXT_FILE\" \"{}\" && echo ran > \"{}\"", ctx_copy.display(), marker.display())
            ]]
        })
        .to_string();
        let opts_ok = super::super::task::TaskOptions {
            task: None,
            hooks: super::super::task::HookOverrideArgs { hook: vec![hook_json], ..Default::default() },
            ..Default::default()
        };
        let plan_ok = super::super::task::resolve_task_plan(
            &project_ok,
            &args_ok,
            &["echo".to_string(), "hi".to_string()],
            &opts_ok,
        )
        .unwrap();
        assert!(plan_ok.primary().task_name.is_none(), "前置条件：动态命令无 task_name");

        crate::cli::output::test_events::enable();
        let code_ok = execute_plan(
            Emitter::machine(OutputFormat::Ndjson),
            &args_ok,
            None,
            &root_ok,
            &project_ok,
            0.4,
            NetworkMode::HttpOnly,
            false,
            &ManagerClient::new(mgr_url_ok),
            Some(HttpWorkspaceSyncTestOverride::for_tests()),
            &plan_ok,
        )
        .await
        .unwrap();
        assert_eq!(code_ok, ExitCode::Success);
        assert!(marker.exists(), "无 --task + --hook client.after 必须真正执行，不得在自动拉取时静默丢弃");
        let ctx_val: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&ctx_copy).unwrap()).unwrap();
        assert!(ctx_val["taskName"].is_null(), "动态命令的 HookContext.taskName 应为 null: {ctx_val}");

        let events_ok = crate::cli::output::test_events::take();
        let completed_ok: Vec<_> = events_ok
            .iter()
            .filter_map(|e| match e {
                IdeEvent::Completed(c) => Some(c),
                _ => None,
            })
            .collect();
        assert_eq!(completed_ok.len(), 1, "动态命令 + client.after 必须严格发出 1 次 CompletedEvent: {completed_ok:?}");
        assert!(matches!(completed_ok[0].job_status, TerminalJobStatus::Succeeded));
        assert_eq!(completed_ok[0].exit_code, 0);
        let _ = std::fs::remove_dir_all(&root_ok);

        // 失败分支：无 --task + --hook client.after 脚本非零退出 => jobStatus=succeeded, exitCode=6
        let (mgr_url_fail, _) =
            spawn_e2e_manager_with_artifact("job_p1_3_dyn_fail", runner_url, 20, sha, "succeeded").await;
        let root_fail = temp_dir("p1-3-dyn-after-fail");
        std::fs::write(root_fail.join("src.txt"), "hello").unwrap();
        let project_fail = ProjectConfig::parse_config_str_with_version(
            &format!("name = \"demo\"\nmanager_url = \"{mgr_url_fail}\"\ntoken = \"fgp_test\"\n"),
            ".forge/config.toml",
            "v0.30.0",
        )
        .unwrap();
        let opts_fail = super::super::task::TaskOptions {
            task: None,
            hooks: super::super::task::HookOverrideArgs {
                hook: vec![r#"{"on":"client","phase":"after","script":[["sh","-c","exit 11"]]}"#.to_string()],
                ..Default::default()
            },
            ..Default::default()
        };
        let plan_fail = super::super::task::resolve_task_plan(
            &project_fail,
            &args_ok,
            &["echo".to_string(), "hi".to_string()],
            &opts_fail,
        )
        .unwrap();
        crate::cli::output::test_events::enable();
        let code_fail = execute_plan(
            Emitter::machine(OutputFormat::Ndjson),
            &args_ok,
            None,
            &root_fail,
            &project_fail,
            0.4,
            NetworkMode::HttpOnly,
            false,
            &ManagerClient::new(mgr_url_fail),
            Some(HttpWorkspaceSyncTestOverride::for_tests()),
            &plan_fail,
        )
        .await
        .unwrap();
        assert_eq!(code_fail, ExitCode::LocalActionFailed, "动态命令的 client.after 失败应返回 LocalActionFailed(6)");
        let events_fail = crate::cli::output::test_events::take();
        let completed_fail: Vec<_> = events_fail
            .iter()
            .filter_map(|e| match e {
                IdeEvent::Completed(c) => Some(c),
                _ => None,
            })
            .collect();
        assert_eq!(completed_fail.len(), 1);
        assert!(matches!(completed_fail[0].job_status, TerminalJobStatus::Succeeded));
        assert_eq!(completed_fail[0].exit_code, 6);
        let _ = std::fs::remove_dir_all(&root_fail);
    }

    #[tokio::test]
    async fn p2_3_route_guard_three_states_and_lazy_evaluation_positives_and_negatives() {
        let submitted_tags = Arc::new(std::sync::Mutex::new(Vec::<Vec<String>>::new()));
        let tags_cap = submitted_tags.clone();
        let router = Router::new()
            .route(
                "/v1/runners",
                get(|| async {
                    Json(serde_json::json!({
                        "items": [
                            { "id": "r1", "name": "linux-1", "state": "active", "online": true, "tags": ["linux", "pool-a"], "activeJobs": 0, "maxConcurrent": 2, "diskFreePct": 50.0 },
                            { "id": "r2", "name": "mac-1", "state": "active", "online": true, "tags": ["macos-pool"], "activeJobs": 0, "maxConcurrent": 2, "diskFreePct": 50.0 }
                        ]
                    }))
                }),
            )
            .route(
                "/v1/builds",
                post(move |Json(body): Json<serde_json::Value>| {
                    let tags_cap = tags_cap.clone();
                    async move {
                        let tags: Vec<String> = body["config"]["tags"]
                            .as_array()
                            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                            .unwrap_or_default();
                        tags_cap.lock().unwrap().push(tags);
                        Json(serde_json::json!({
                            "jobId": "job_guard_ok",
                            "status": "leased",
                            "jobSecret": "sec_1",
                            "runner": { "id": "run_r1", "name": "n1", "httpUrl": "http://127.0.0.1:1" },
                            "workspaceQueuePosition": 0,
                            "runnerQueuePosition": 0,
                            "etaSeconds": null,
                        }))
                    }
                }),
            );
        let mgr_url = spawn(router).await;

        let setup_guard_workspace = |name: &str, mode: &str| {
            let root = temp_dir(name);
            let plugin_dir = root.join(".forge/plugins/guard-test");
            std::fs::create_dir_all(&plugin_dir).unwrap();
            let calls_log = root.join("guard_calls.log");
            std::fs::write(
                plugin_dir.join("plugin.cjs"),
                format!(
                    r#"#!/usr/bin/env node
const fs = require("fs");

const cmd = process.argv[2];
if (cmd === "manifest") {{
  console.log(JSON.stringify({{
    protocolVersion: 2,
    name: "guard-test",
    version: "0.1.0",
    capabilities: ["route.guard"],
    actions: [],
    tools: []
  }}));
  process.exit(0);
}}
if (cmd === "invoke" && process.argv[3] === "route.guard") {{
  const req = JSON.parse(fs.readFileSync(0, "utf8"));
  const variant = req.variantName || "";
  fs.appendFileSync({calls_log_json}, variant + "\n", "utf8");
  const mode = req.options.mode;
  if (mode === "allow") {{
    console.log(JSON.stringify({{ decision: "allow", warnings: ["ok-" + variant] }}));
  }} else if (mode === "skip_linux") {{
    if (variant === "linux") {{
      console.log(JSON.stringify({{ decision: "skip_variant", reason: "linux dep mismatch" }}));
    }} else {{
      console.log(JSON.stringify({{ decision: "allow" }}));
    }}
  }} else if (mode === "abort") {{
    console.log(JSON.stringify({{ decision: "abort", reason: "lockfile mismatch" }}));
  }}
  process.exit(0);
}}
process.exit(2);
"#,
                    calls_log_json = serde_json::to_string(&calls_log.display().to_string()).unwrap()
                ),
            )
            .unwrap();

            let toml_cfg = format!(
                r#"
name = "demo"
manager_url = "{mgr_url}"
token = "fgp_test"

[plugins.guard-test]
enabled = true
source = "workspace"
command = ["node", ".forge/plugins/guard-test/plugin.cjs"]
mode = "{mode}"

[tasks.build]
default_variants = ["linux", "macos"]

[tasks.build.variants.linux]
tags = ["linux", "pool-a"]
script = [["bash", "linux.sh"]]

[tasks.build.variants.macos]
tags = ["macos-pool"]
script = [["bash", "macos.sh"]]
"#
            );
            let proj = ProjectConfig::parse_config_str_with_version(&toml_cfg, ".forge/config.toml", "v0.30.0").unwrap();
            (root, proj, calls_log)
        };

        let detach_args = RunArgs { detach: true, ..run_args() };

        // 1. 正常命中首选 linux 变体 => 严格惰性求值，备选 macos 的 route.guard 调用次数严格为 0
        {
            submitted_tags.lock().unwrap().clear();
            let (root, proj, log_file) = setup_guard_workspace("p2-3-lazy-allow", "allow");
            let opts = super::super::task::TaskOptions { task: Some("build".into()), ..Default::default() };
            let plan = super::super::task::resolve_task_plan(&proj, &detach_args, &[], &opts).unwrap();
            let code = execute_plan(
                Emitter::machine(OutputFormat::Ndjson),
                &detach_args,
                None,
                &root,
                &proj,
                0.4,
                NetworkMode::HttpOnly,
                false,
                &ManagerClient::new(mgr_url.clone()),
                Some(HttpWorkspaceSyncTestOverride::for_tests()),
                &plan,
            )
            .await
            .unwrap();
            assert_eq!(code, ExitCode::Success);
            let calls: Vec<String> = std::fs::read_to_string(&log_file).unwrap().lines().map(str::to_string).collect();
            assert_eq!(calls, vec!["linux".to_string()], "命中首选变体后绝不预跑备选变体 route.guard");
            assert_eq!(submitted_tags.lock().unwrap().as_slice(), &[vec!["linux".to_string(), "pool-a".to_string()]]);
            let _ = std::fs::remove_dir_all(&root);
        }

        // 2. skip_variant：auto 下切 macos 提交成功；--variant linux 锁定下硬阻断 Usage(2) 且零提交
        {
            submitted_tags.lock().unwrap().clear();
            let (root, proj, log_file) = setup_guard_workspace("p2-3-skip", "skip_linux");
            let opts_auto = super::super::task::TaskOptions { task: Some("build".into()), ..Default::default() };
            let plan_auto = super::super::task::resolve_task_plan(&proj, &detach_args, &[], &opts_auto).unwrap();
            let code_auto = execute_plan(
                Emitter::machine(OutputFormat::Ndjson),
                &detach_args,
                None,
                &root,
                &proj,
                0.4,
                NetworkMode::HttpOnly,
                false,
                &ManagerClient::new(mgr_url.clone()),
                Some(HttpWorkspaceSyncTestOverride::for_tests()),
                &plan_auto,
            )
            .await
            .unwrap();
            assert_eq!(code_auto, ExitCode::Success);
            let calls: Vec<String> = std::fs::read_to_string(&log_file).unwrap().lines().map(str::to_string).collect();
            assert_eq!(calls, vec!["linux".to_string(), "macos".to_string()]);
            assert_eq!(submitted_tags.lock().unwrap().as_slice(), &[vec!["macos-pool".to_string()]]);

            submitted_tags.lock().unwrap().clear();
            let opts_lock = super::super::task::TaskOptions {
                task: Some("build".into()),
                variant: Some("linux".into()),
                ..Default::default()
            };
            let plan_lock = super::super::task::resolve_task_plan(&proj, &detach_args, &[], &opts_lock).unwrap();
            let code_lock = execute_plan(
                Emitter::machine(OutputFormat::Ndjson),
                &detach_args,
                None,
                &root,
                &proj,
                0.4,
                NetworkMode::HttpOnly,
                false,
                &ManagerClient::new(mgr_url.clone()),
                Some(HttpWorkspaceSyncTestOverride::for_tests()),
                &plan_lock,
            )
            .await
            .unwrap();
            assert_eq!(code_lock, ExitCode::Usage, "--variant 锁定遇 skip_variant 必须硬阻断返回 Usage(2)");
            assert!(submitted_tags.lock().unwrap().is_empty(), "--variant 锁定被拒必须零提交");
            let _ = std::fs::remove_dir_all(&root);
        }

        // 3. abort：auto 与 --variant 锁定下均立即硬中止返回 LocalActionFailed(6)，备选不被调用，零提交
        for explicit in [None, Some("linux".to_string())] {
            submitted_tags.lock().unwrap().clear();
            let (root, proj, log_file) = setup_guard_workspace(
                if explicit.is_some() { "p2-3-abort-lock" } else { "p2-3-abort-auto" },
                "abort",
            );
            let opts = super::super::task::TaskOptions {
                task: Some("build".into()),
                variant: explicit,
                ..Default::default()
            };
            let plan = super::super::task::resolve_task_plan(&proj, &detach_args, &[], &opts).unwrap();
            let code = execute_plan(
                Emitter::machine(OutputFormat::Ndjson),
                &detach_args,
                None,
                &root,
                &proj,
                0.4,
                NetworkMode::HttpOnly,
                false,
                &ManagerClient::new(mgr_url.clone()),
                Some(HttpWorkspaceSyncTestOverride::for_tests()),
                &plan,
            )
            .await
            .unwrap();
            assert_eq!(code, ExitCode::LocalActionFailed, "abort 必须立即返回 LocalActionFailed(6)");
            let calls: Vec<String> = std::fs::read_to_string(&log_file).unwrap().lines().map(str::to_string).collect();
            assert_eq!(calls, vec!["linux".to_string()], "abort 绝不能继续调用备选变体 route.guard");
            assert!(submitted_tags.lock().unwrap().is_empty(), "abort 必须零提交");
            let _ = std::fs::remove_dir_all(&root);
        }
    }
}
