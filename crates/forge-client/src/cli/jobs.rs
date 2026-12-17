//! `forge jobs [-n LIMIT]`（docs/client/04）——`GET /v1/builds?limit=` 已经在阶段 0 的 A 块
//! 实现并测过（`ManagerClient::list_builds`），这里只做渲染。
//!
//! ```text
//! $ forge jobs -n 3
//! ●  14:32  job_8dk2…  mbp-m5.local  wst_2adbf0d8fc27  acme-app  assembleCommonDebug  runner-host-01  5m38s  succeeded
//! ✕  11:47  job_7ab1…  mbp-m5.local  wst_2adbf0d8fc27  acme-app  testDebugUnitTest    runner-host-01  2m03s  failed
//! ●  昨天    job_5cd0…  dev-workstation-01   wst_3132fceed98b  acme-app  assembleCommonDebug  runner-host-01  4m51s  succeeded
//! ```
//!
//! 🔴 **hostname / workspaceTag 两列是 2026-09-03 事故的修复**（见 `render_row` 的文档
//! 注释）：这个列表按 projectId 列出**项目里所有人的 job**，而在此之前没有任何一列能看出
//! 归属——用户挑走了别人的产物。
//!
//! ⚠️ 2026-09-04：默认**筛选**维度从"本工作目录"改成"本机"（用户裁决，见 `default_filter`）。
//! 注意"显示哪几列"和"按什么筛"是两件事——上面这两列继续显示（同一台机器上仍常常有多个
//! worktree，目录列回答的是"这条在我哪个 checkout"），而 `submittedByEndpointId` **只用于
//! 校验 manager 有没有真按机器筛**（`ignored_machine_filter_notice`），不进表：64 位 hex
//! 在人读的表里是纯噪声，判断"是不是我的"有 hostname 那一列就够了。
//!
//! **文档这份示例没法字节对字节复现，几处需要自己判断，逐条标注不是随手猜的**：
//! - **runner 列**：文档示例显示"runner-host-01"（人读的 runner 名），但
//!   `ListBuildsResponseItemsItem` 只有 `runnerId`，没有 name 字段（协议本身没给，不是我
//!   漏取）——这里显示 id，没有 runner 时显示 `-`（waiting 状态、还没分配）。
//! - **duration 列**：文档示例是"5m38s"这类完成耗时，但响应里只有 `createdAt`/`finishedAt`，
//!   没有 `startedAt`——用 `finishedAt - createdAt`（提交到完成的全程，含排队等待），不是
//!   纯运行时长；还没终态的 job 没有 `finishedAt`，显示 `-`。
//! - **状态图标**：文档只给了 `●`（succeeded）和 `✕`（failed）两个例子，其余状态
//!   （waiting/leased/syncing/ready/queued/assigned/running/expired/canceled）文档没给
//!   图标，这里按语义分三类：终态成功 `●`、终态失败/过期 `✕`、终态取消 `⊘`、非终态
//!   （还在推进）`○`。

use chrono::{DateTime, Local, TimeZone};
use clap::Args;

use crate::api::ManagerClient;
use crate::api::manager::ListBuildsFilter;
use forge_proto::generated::list_builds_response::{
    ListBuildsResponse, ListBuildsResponseItemsItem,
    ListBuildsResponseItemsItemStatus as Status,
};

use super::output::{Emitter, OutputFormat};
use super::ExitCode;

#[derive(Args, Debug)]
pub struct JobsArgs {
    /// 最多显示多少条（默认 20，跟 manager 侧的默认值一致）。
    #[arg(short = 'n', long = "limit", default_value_t = 20)]
    pub limit: u32,
    /// 列出这个 project 里**所有人、所有机器**的构建（默认只列本机提交的）。
    ///
    /// 🔴 默认收窄是 2026-09-03 事故的修复：project token 全项目共享，此前这个列表混着所有
    /// 人的 job 且不标归属，用户挑错行 pull 了别人的产物。默认只列本机之后，"挑错"
    /// 这件事在常规路径上不再可能发生；需要看全项目时用这个开关。
    #[arg(long = "all")]
    pub all: bool,
}

/// 这条命令**默认按什么收窄**——2026-09-04 从"按工作目录"改成"按机器"（用户裁决）。
///
/// 用户原话：「我只是让筛选默认是按 device 去做…我要求的是筛选那一 job 要按这个来」。
/// 之前实现成了按 `workspaceTag`（目录），方向对、刻度错：同一个人常常有多个 worktree /
/// 多个 checkout，按目录筛会把他在别处提交的构建筛掉，而那些**也是他自己的**。按机器筛
/// 才是"我的构建"这个直觉的边界。
///
/// 🔴 **两个参数一起发，不是二选一**。manager 侧的语义是 OR：
/// - `submittedByEndpointId` 命中**新** job（提交时写的机器快照，写入后不被 pull 改写）；
/// - `workspaceTag` 兜住**历史**行——那批行的 `submitted_by_endpoint_id` 是 NULL（列是后加的，
///   且不回填，因为没有诚实的数据源可回填），只发机器参数会让它们整批消失。
///
/// 为什么用 `submittedByEndpointId` 而不是 `clientEndpointId`：后者会被任何一次 pull 经
/// capability 签发路径**改写成拉取方的值**，语义是"最近谁申请过凭据"，拿它筛等于
/// "谁最近拉过这个 job 就算谁提交的"。
///
/// 本机 endpoint id 取不到（这台机器还没走过 Iroh、key 文件尚未生成）时**不发机器参数**，
/// 只发目录参数，并在列表前明说退化了——静默按目录筛会被读成"按机器筛了"，那正是本项目
/// 反复出事的那类"说了但说错了"。
///
/// `workspace_tag` 由调用方算好传进来（`workspace_tag_for` 返回 `String`，在这里现算就
/// 是借一个临时值）；它同时又是纯函数，所以本函数不碰 `$HOME`、单测可直接覆盖三档。
fn default_filter<'a>(
    workspace_tag: &'a str,
    endpoint_id: Option<&'a str>,
) -> ListBuildsFilter<'a> {
    match endpoint_id {
        Some(id) => ListBuildsFilter {
            submitted_by_endpoint_id: Some(id),
            workspace_tag: Some(workspace_tag),
            ..Default::default()
        },
        None => ListBuildsFilter {
            workspace_tag: Some(workspace_tag),
            ..Default::default()
        },
    }
}

/// 提示语里"筛的是什么"的那个名词。只有一处拼写，避免同一条列表上出现第三种说法（§67）。
fn filter_scope_noun(filter: &ListBuildsFilter<'_>) -> &'static str {
    if filter.submitted_by_endpoint_id.is_some() {
        "机"
    } else {
        "工作目录"
    }
}

/// 按机器筛却**拿不到本机 endpoint id** 时的说明行（`None` = 不需要说明）。
///
/// 不静默退化的理由：用户看到"仅显示 … 20 条"会以为按机器筛了。这里明说退化成按目录筛，
/// 他才知道为什么自己在别处提交的构建没出现。
fn describe_missing_machine_filter(filter: &ListBuildsFilter<'_>) -> Option<String> {
    match (filter.submitted_by_endpoint_id, filter.workspace_tag) {
        (None, Some(tag)) => Some(format!(
            "· 本机还没有 endpoint id（首次走 Iroh 数据面时生成），这次只按工作目录（{tag}）筛选。"
        )),
        _ => None,
    }
}

/// 🔴 **manager 没照机器参数筛时的说明**（`None` = 没有矛盾，可以照实说"仅显示本机"）。
///
/// 只在确实发了机器参数时才检查（没发就无所谓生不生效）。判定用的是**逐条比对**
/// `submittedByEndpointId`，不是"条数对不对"——旧 manager 忽略未知 query 参数时返回的是
/// **全项目**列表，条数完全可能仍然小于 limit，只看条数什么都发现不了。
/// 历史行该字段为 NULL，按 OR 语义本来就该出现，所以**不算矛盾**。
///
/// 【为什么值得这一整段】新 client 配旧 manager 是真实组合（runner/manager 各自独立发布）。
/// 那种情况下拿回来的是全项目列表，而提示语若照本宣科说"仅显示本机提交的 N 条"，用户会
/// 据此放心挑行——**正是 2026-09-03 事故的形状**。"说了但说错了"比什么都不说更坏。
fn ignored_machine_filter_notice(
    filter: &ListBuildsFilter<'_>,
    list: &ListBuildsResponse,
) -> Option<String> {
    let mine = filter.submitted_by_endpoint_id?;
    let mut others: Vec<&str> = Vec::new();
    for item in &list.items {
        if let Some(id) = &item.submitted_by_endpoint_id {
            let id: &str = id.as_str();
            if id != mine && !others.contains(&id) {
                others.push(id);
            }
        }
    }
    (!others.is_empty()).then(|| {
        format!(
            "⚠ manager 未按机器过滤本列表（返回里含 {n} 台其它机器提交的 job）——这台 manager 多半还不认识 submittedByEndpointId；下面显示的是它给的全部结果，**不要当成「只是我的」**。想看全项目请用 --all。",
            n = others.len()
        )
    })
}

/// "仅显示本 X 提交的 N 条…"那一行。纯函数，所以能直接断言字符串——它承载的是"这次到底
/// 按什么筛的"，是这张表里唯一一句用户会照着做决定的话。
fn scope_summary(filter: &ListBuildsFilter<'_>, shown: usize, total: Option<u64>) -> String {
    let scope = filter_scope_noun(filter);
    match total {
        // 旧 manager 没有 projectTotal（滚动发布窗口）⇒ 省掉总数，别编一个数字。
        Some(total) if total > shown as u64 => format!(
            "· 仅显示本{scope}提交的 {shown} 条；全项目共 {total} 条，用 --all 查看全部。"
        ),
        _ => format!("· 仅显示本{scope}提交的 {shown} 条；用 --all 查看全项目。"),
    }
}

pub async fn run(args: JobsArgs, output: Option<OutputFormat>) -> ExitCode {
    let emitter = match output {
        Some(OutputFormat::Json) => Emitter::machine(OutputFormat::Json),
        Some(OutputFormat::Ndjson) => {
            eprintln!("✕ jobs 只支持 --output json（单文档列表，不是流式事件）");
            return ExitCode::Usage;
        }
        None => Emitter::human(),
    };
    match run_inner(&args, emitter).await {
        Ok(code) => code,
        Err(err) => {
            super::report_infra_failure(&err);
            ExitCode::Infra
        }
    }
}

async fn run_inner(args: &JobsArgs, emitter: Emitter) -> anyhow::Result<ExitCode> {
    let cwd = std::env::current_dir()?;
    let (root, project_cfg) = match super::discover_project_or_version_gate(&cwd, None)? {
        Ok(found) => found,
        Err(msg) => {
            eprintln!("✕ {msg}");
            return Ok(ExitCode::Usage);
        }
    };
    // 决策 E：manager 地址项目侧唯一来源、必填（全局字段已删，不回退）。
    let mgr = ManagerClient::new(crate::config::resolve_manager_url(&project_cfg)?);
    let token = project_cfg.token()?;
    // 默认按本机收窄（两个过滤维度一起发，理由见 `default_filter`）；`--all` 才是全项目。
    // 两个 owned 值必须先绑到局部：`default_filter` 返回借它们的结构体，写成一行内联表达式
    // 就是"借一个马上就被释放的临时值"（编译器会拦，这里留一句免得下一个人又试一次）。
    let workspace_tag = crate::state::workspace_tag_for(&root);
    let endpoint_id = crate::network::identity::local_endpoint_id();
    let base = if args.all {
        ListBuildsFilter::default()
    } else {
        default_filter(&workspace_tag, endpoint_id.as_deref())
    };
    let filter = ListBuildsFilter {
        limit: Some(args.limit),
        ..base
    };
    execute(&mgr, token, filter, emitter).await
}

/// 【reviewer 指出的测试缺口，已补】从 `run_inner` 拆出来的原因：`run_inner` 里"读本地
/// 配置"这部分依赖真实 `~/.forge/`（`GlobalConfig::load` 走 `forge_home()`）。
///
/// 🔴 **这句已过期，留作历史参照**：原文写的是"测试里想绕开它只能碰真实用户主目录或者跨
/// 线程改 `$HOME` 环境变量（并行跑测试时是真实的 race，不是理论风险）——不值得为了测这里，
/// 把不安全的全局状态改动引进测试"。那是在 `config/global.rs` 加上
/// `test_process_home_fallback` 那条结构性回退**之前**写的：现在 `forge_home()` 在
/// `cargo test --lib` 里本来就不会解析到真实家目录，"碰真实用户主目录"这个顾虑已经不成立。
/// 但**拆分这个决定本身仍然是对的**——`execute()` 只依赖注入进来的 `ManagerClient`，
/// 不依赖任何全局状态（包括 `forge_home()`），这比"反正现在安全了"更强：它让这段判断逻辑
/// 的单测**不必关心**家目录隔离是否生效，两者互不依赖、不要因为下半句过期就去撤上半句的
/// 拆分。这次改动量最大的其实是下面这段"响应内容 → `ExitCode`"的判断逻辑（这条统一退出码
/// 规则落地后就是这一段），拆成独立函数、接收已经构造好的 `ManagerClient`，测试只需要指向
/// 一个假 `axum` 服务器，不用碰任何全局状态。
async fn execute(
    mgr: &ManagerClient,
    token: &str,
    filter: ListBuildsFilter<'_>,
    emitter: Emitter,
) -> anyhow::Result<ExitCode> {
    let limit = filter.limit;
    let list = match mgr.list_builds(token, filter).await? {
        Ok(list) => list,
        // 【统一退出码规则，team-lead 决策】结构化拒绝（`Err(rejected)`）按默认映射表
        // （cli/exit_codes.rs）——确定性否决 Usage(2)、暂时性 NotReady(4)。
        Err(rejected) => {
            eprintln!("✕ 查询构建列表被拒绝: {rejected}");
            return Ok(super::exit_codes::exit_code_for_rejected(&rejected));
        }
    };

    // machine 模式：把 manager 的 client-facing 列表原样序列化成单份 JSON（ListBuildsResponse
    // 自带 camelCase serde）。human 模式走下面的逐行渲染。
    // 【S0】json 写失败 = 构建列表没送到消费方手里，按基础设施失败报（不再静默吞掉）。
    if let Err(err) = emitter.json(&list) {
        eprintln!("✕ 输出构建列表失败: {err:#}");
        return Ok(ExitCode::Infra);
    }

    // ── 过滤生效时的四条缓解（一条都不能省）────────────────────────────────────────
    // 背景：默认收窄之后，最主要的失败模式**不是"看到别人的"，而是"看不到自己的"**——
    // 用户在 worktree B 里跑 `forge jobs`，看不到自己在 worktree A 提交的构建，会以为数据
    // 丢了。而"缺失"比"多余"更难自查：多余的行看得见，缺失的行没有任何东西提示。
    // ⇒ ① `--all` 逃生口；② 过滤生效时**在列表之前**说清楚按什么筛的、带上总数；
    //    ③ 本机一条都没有、而项目里有 ⇒ 降级成全量并说明，不显示空列表；
    // ④（2026-09-04 新加）**manager 没照机器参数筛 ⇒ 明说，不再声称"仅显示本机"**。
    //    这条防的是新 client 配旧 manager：`submittedByEndpointId` 被当成未知参数忽略时，
    //    拿回来的其实是全项目列表，而提示语会说"仅显示本机提交的 N 条"——**说了但说错了**，
    //    比什么都不说更坏（用户会据此放心地挑行，而那正是 2026-09-03 事故的形状）。
    let mut list = list;
    if filter.submitted_by_endpoint_id.is_some() || filter.workspace_tag.is_some() {
        // ②' 退化说明：拿不到本机 endpoint id 时这次其实只按目录筛了，先明说。
        if let Some(notice) = describe_missing_machine_filter(&filter) {
            emitter.human_stdout(notice);
        }
        if list.items.is_empty() && list.project_total.unwrap_or(0) > 0 {
            // ③ 降级：本机/本目录没有构建，但这个 project 有。显示空列表会被读成"我没有
            // 构建过"（那正是 §㉞ 那类"说了但说错了"），所以退回全量并说明为什么。
            let scope = filter_scope_noun(&filter);
            emitter.human_stdout(format!(
                "· 本{scope}还没有提交过构建，已改为显示全项目的构建；\n                 　 想只看本{scope}的构建，先在这里跑一次 forge run。"
            ));
            list = match mgr
                .list_builds(token, ListBuildsFilter { limit, ..Default::default() })
                .await?
            {
                Ok(l) => l,
                Err(rejected) => {
                    eprintln!("✕ 查询构建列表被拒绝: {rejected}");
                    return Ok(super::exit_codes::exit_code_for_rejected(&rejected));
                }
            };
        } else if !list.items.is_empty() {
            match ignored_machine_filter_notice(&filter, &list) {
                // ④ 返回里出现了别的机器提交的 job ⇒ 机器维度没生效。这句话必须如实。
                Some(warning) => emitter.human_stdout(warning),
                // ② 提示放在列表**之前**（不是尾巴上的灰色小字），带筛选维度和总数：用户能
                // 一眼看出"我筛的是什么"以及"被过滤掉了多少"，而不是只看到一个变短的列表。
                None => emitter.human_stdout(scope_summary(
                    &filter,
                    list.items.len(),
                    list.project_total,
                )),
            }
        }
    }

    if list.items.is_empty() {
        emitter.human_stdout("（没有构建记录）");
        return Ok(ExitCode::Success);
    }

    let now = Local::now();
    for item in &list.items {
        emitter.human_stdout(render_row(item, now));
    }

    Ok(ExitCode::Success)
}

/// 🔴 **归属两列（hostname / workspaceTag）紧跟在 job_id 后面，不放行尾**：这个列表要回答的
/// 第一个问题是"哪一行是我的"——2026-09-03 事故里，两个 job 的 project 和 command **逐字
/// 相同**、只差 29 秒，用户按最新那行挑走了别人的产物。归属信息放在长长的 command 之后，
/// 眼睛要先扫过一大段相同的文本才能看到，等于没放。
///
/// **只显示这两个，不显示 `clientEndpointId`**：那个字段会被任何一次 pull 改写成拉取方的
/// 值（capability 签发路径），语义是"最近谁申请过凭据"而不是"谁提交的"。在一张用来判断
/// 归属的表里放一个"你看一眼它就变成你自己"的字段，是主动制造误判。
///
/// 两列的可信度也不同，`workspaceTag` 才是判断依据（提交时写入、不被改写、能对上本地目录），
/// `submittedByHostname` 只是给人读的——同一台机器换网络后主机名会变（实测：
/// `dev-workstation-01.local` 与 `dev-workstation-01.internal` 是同一台机器的两个名字）。
fn render_row(item: &ListBuildsResponseItemsItem, now: DateTime<Local>) -> String {
    let icon = status_icon(&item.status);
    let time = format_relative_time(item.created_at, now);
    let job_id = item.job_id.to_string();
    // 缺失一律 `-`（跟本文件 runner/duration 两列同一套约定）：`-` 是明确的"没有这个值"，
    // 空白会跟"值恰好是空字符串"同形。这两列对旧 job 必然是 null（后加的列）。
    let host = item
        .submitted_by_hostname
        .as_ref()
        .map(|h| h.to_string())
        .unwrap_or_else(|| "-".to_string());
    let workspace = item
        .workspace_tag
        .as_ref()
        .map(|w| w.to_string())
        .unwrap_or_else(|| "-".to_string());
    let project = item.project.to_string();
    let command = if let Some(plan) = &item.execution_plan {
        format!("执行计划：准备{} / 主步骤{}（inspect 查看全部）", plan.before_script.len(), plan.script.len())
    } else { item.command.join(" ") };
    let runner = item
        .runner_id
        .as_ref()
        .map(|r| r.to_string())
        .unwrap_or_else(|| "-".to_string());
    let duration = match item.finished_at {
        Some(finished) => format_duration_ms(finished.saturating_sub(item.created_at)),
        None => "-".to_string(),
    };
    let status = format!("{:?}", item.status).to_lowercase();
    format!("{icon}  {time}  {job_id}  {host}  {workspace}  {project}  {command}  {runner}  {duration}  {status}")
}

fn status_icon(status: &Status) -> &'static str {
    match status {
        Status::Succeeded => "●",
        Status::Failed | Status::Expired => "✕",
        Status::Canceled => "⊘",
        Status::Waiting
        | Status::Leased
        | Status::Syncing
        | Status::Ready
        | Status::Queued
        | Status::Assigned
        | Status::Running => "○",
    }
}

/// `now` 是显式参数，不是函数内部读真实时钟——单测据此不依赖运行测试那一刻的真实日期，
/// 跟 forge-runner `sync/workspace_meta.rs::is_expired` 那条"时钟由调用方传入，不是自己
/// 读"的约定同一个理由。
fn format_relative_time(created_at_ms: u64, now: DateTime<Local>) -> String {
    let Some(dt) = Local.timestamp_millis_opt(created_at_ms as i64).single() else {
        return "?".to_string();
    };
    let today = now.date_naive();
    let that_day = dt.date_naive();
    if that_day == today {
        dt.format("%H:%M").to_string()
    } else if that_day == today - chrono::Duration::days(1) {
        "昨天".to_string()
    } else {
        dt.format("%m/%d").to_string()
    }
}

/// 毫秒 → `5m38s` / `45s`。`pub(crate)` 是因为 `forge inspect` 的"用时"必须与这张表的
/// duration 列**同一口径同一实现**（§67：同一个换算写两份，早晚有一份忘记减 created_at）。
pub(crate) fn format_duration_ms(ms: u64) -> String {
    let secs = ms / 1000;
    let m = secs / 60;
    let s = secs % 60;
    if m > 0 {
        format!("{m}m{s:02}s")
    } else {
        format!("{s}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn local_at(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Local> {
        Local
            .with_ymd_and_hms(y, m, d, h, min, 0)
            .single()
            .expect("构造测试时间失败")
    }

    /// 造一个最小的列表项。三个归属字段由调用方给，其余取无关紧要的固定值。
    fn item(hostname: Option<&str>, workspace_tag: Option<&str>) -> ListBuildsResponseItemsItem {
        item_with_endpoint(hostname, workspace_tag, None)
    }

    /// 同 [`item`]，但多给一个 `submittedByEndpointId`——默认收窄改成按机器筛之后，
    /// "这条是谁提交的"是有行为的输入（④ 那条防骗检查靠它），不能再固定成 null。
    fn item_with_endpoint(
        hostname: Option<&str>,
        workspace_tag: Option<&str>,
        submitted_by_endpoint_id: Option<&str>,
    ) -> ListBuildsResponseItemsItem {
        serde_json::from_value(serde_json::json!({
            "jobId": "job_kk9MGhkJ49hZ",
            "projectId": "prj_acmeapp00001",
            "project": "acme-app",
            "clientEndpointId": "542f905d28bfee336434b477da476e1ba356529fd819dca5bd38802d3cb3f6dd",
            "submittedByEndpointId": submitted_by_endpoint_id,
            "submittedByHostname": hostname,
            "workspaceTag": workspace_tag,
            "transport": null,
            "runnerId": "run_gl1",
            "status": "succeeded",
            "command": ["./gradlew", ":main:assembleCommonDebug", "--no-daemon"],
            "createdAt": 1_760_000_000_000u64,
            "finishedAt": 1_760_000_060_000u64,
            "errorCode": null,
        }))
        .expect("测试夹具应能反序列化成列表项")
    }

    fn list_with(
        items: Vec<ListBuildsResponseItemsItem>,
        project_total: Option<u64>,
    ) -> ListBuildsResponse {
        ListBuildsResponse { items, project_total }
    }

    /// `--all` 的入参形态：只带 limit，**不带任何过滤维度**。
    fn unfiltered() -> ListBuildsFilter<'static> {
        ListBuildsFilter {
            limit: Some(20),
            ..Default::default()
        }
    }

    /// 🔴 **这条是 2026-09-03 事故的直接防线**：字段"在 API 响应里"和"在 CLI 输出里"是
    /// 两件事——事故当天的真实状态就是 `submittedByHostname` 早已在响应里（`job-summary.ts`
    /// 返回了它、Rust 类型也有），**但 `render_row` 从来没渲染过它**。只断言"API 带了"的
    /// 测试会全绿，用户仍然一个字都看不到。所以这里断言的是**渲染出来的那行字符串**。
    #[test]
    fn render_row_shows_hostname_and_workspace_tag_so_a_user_can_tell_whose_job_it_is() {
        let now = local_at(2026, 10, 9, 15, 0);
        let row = render_row(&item(Some("mac-host-01.local"), Some("wst_2adbf0d8fc27")), now);
        assert!(row.contains("mac-host-01.local"), "渲染结果里必须有提交机器名，实际: {row}");
        assert!(row.contains("wst_2adbf0d8fc27"), "渲染结果里必须有 workspaceTag，实际: {row}");
        // 归属信息必须排在 command 之前——事故当天两个 job 的 command 逐字相同，把归属放在
        // 一大段相同文本之后等于没放（见 render_row 的文档注释）。
        let host_at = row.find("mac-host-01.local").expect("上面已断言存在");
        let command_at = row.find("assembleCommonDebug").expect("command 应该被渲染");
        assert!(host_at < command_at, "归属两列必须在 command 之前，实际: {row}");
    }

    /// 🔴 `clientEndpointId` **不能**出现在这张表里：它会被任何一次 pull 改写成拉取方的值，
    /// 语义是"最近谁申请过凭据"而不是"谁提交的"。在一张用来判断归属的表里显示它，等于给
    /// 用户一个"你看一眼它就变成你自己"的字段——比不显示更糟。
    #[test]
    fn render_row_does_not_show_client_endpoint_id_because_pull_overwrites_it() {
        let now = local_at(2026, 10, 9, 15, 0);
        let row = render_row(&item(Some("mac-host-01.local"), Some("wst_2adbf0d8fc27")), now);
        assert!(
            !row.contains("542f905d28bf"),
            "clientEndpointId 不该出现在 forge jobs 的行里（它表示最近谁 pull 过，不是谁提交的），实际: {row}"
        );
    }

    // ── 2026-09-04 默认按机器收窄（B1）：判据与反证 ─────────────────────────────────
    //
    // 【这批测试真正钉住的是什么】"把默认维度从目录换成机器"这件事，最笨的实现有两种，
    // 而且**现象跟做对了一样**：① 照旧只发目录参数（列表照样变短）；② 只发机器参数
    // （列表也照样变短，但历史那批 job 整批消失）。两种都能通过"列表变短了"这种验收，
    // 所以这里断言的是**发出去的参数集合**与**提示语说的维度**，不是结果条数。

    /// 默认必须**两个维度一起发**：只发机器参数会把历史行（`submittedByEndpointId` 为
    /// NULL）整批筛掉，只发目录参数就是被本次推翻的旧行为。
    #[test]
    fn default_filter_sends_machine_and_tag_together_not_one_or_the_other() {
        let f = default_filter("wst_2adbf0d8fc27", Some("aa11bb22cc33"));
        assert_eq!(
            f.submitted_by_endpoint_id,
            Some("aa11bb22cc33"),
            "机器维度必须在（这就是本次的改动点）"
        );
        assert_eq!(
            f.workspace_tag,
            Some("wst_2adbf0d8fc27"),
            "目录维度也必须在——它兜住 submittedByEndpointId 为 NULL 的历史行"
        );
    }

    /// 拿不到本机 endpoint id 时**不能**发机器参数（发个空值会让 manager 筛出一个谁都不是
    /// 的集合），退化成只按目录筛；而**退化必须响**——静默退化会让人以为"按机器筛了"，
    /// 从而误判"我在别处提交的构建为什么没了"。
    #[test]
    fn default_filter_without_endpoint_id_drops_machine_param_and_says_so() {
        let f = default_filter("wst_2adbf0d8fc27", None);
        assert_eq!(f.submitted_by_endpoint_id, None, "没有 endpoint id 就不许发机器参数");
        assert_eq!(f.workspace_tag, Some("wst_2adbf0d8fc27"));
        let notice = describe_missing_machine_filter(&f).expect("退化时必须给出说明行");
        assert!(notice.contains("endpoint id"), "说明行要讲清为什么退化，实际: {notice}");
        assert!(
            notice.contains("wst_2adbf0d8fc27"),
            "说明行要带上这次真正生效的目录标签，实际: {notice}"
        );
        assert_eq!(
            describe_missing_machine_filter(&default_filter("wst_x", Some("aa11bb22cc33"))),
            None,
            "正常（有 endpoint id）时不该打这条"
        );
    }

    /// 🔴 提示语必须说"本机"而不是"本工作目录"（B2 四个陈述点里的一处）。
    /// 反证：实现照旧打印"本工作目录"→ 第一条断言当场失败，哪怕参数已经发对了。
    #[test]
    fn scope_summary_names_the_dimension_actually_filtered_on() {
        let machine = default_filter("wst_2adbf0d8fc27", Some("aa11bb22cc33"));
        let line = scope_summary(&machine, 7, Some(41));
        assert!(line.contains("仅显示本机提交的 7 条"), "实际: {line}");
        assert!(line.contains("全项目共 41 条"), "实际: {line}");
        assert!(!line.contains("本工作目录"), "按机器筛时不能说是按目录筛，实际: {line}");

        // 退化形态（只发了目录维度）才允许说目录。
        let dir_only = default_filter("wst_2adbf0d8fc27", None);
        let line2 = scope_summary(&dir_only, 7, None);
        assert!(line2.contains("仅显示本工作目录提交的 7 条"), "实际: {line2}");
        assert!(
            !line2.contains("全项目共"),
            "manager 没给 projectTotal 时不许编一个数字，实际: {line2}"
        );
    }

    /// 🔴 **新 client 配旧 manager 时不许说"仅显示本机"**：那种 manager 把
    /// `submittedByEndpointId` 当未知参数忽略，拿回来的是全项目列表，而这句话会让人
    /// 放心挑行——正是 2026-09-03 事故的形状（"说了但说错了"比什么都不说更坏）。
    #[test]
    fn notice_fires_when_manager_returns_other_machines_jobs_though_asked_by_machine() {
        let mine = "aa00aa00aa00aa00aa00aa00aa00aa00aa00aa00aa00aa00aa00aa00aa00aa00";
        let other = "bb11bb11bb11bb11bb11bb11bb11bb11bb11bb11bb11bb11bb11bb11bb11bb11";
        let filter = default_filter("wst_mine", Some(mine));
        let list = list_with(
            vec![item_with_endpoint(Some("other.local"), Some("wst_theirs"), Some(other))],
            Some(9),
        );
        let warning = ignored_machine_filter_notice(&filter, &list)
            .expect("返回里有别的机器的 job 时必须响");
        assert!(warning.contains("未按机器过滤"), "实际: {warning}");
        assert!(warning.contains("1 台"), "要报出涉及几台，实际: {warning}");
        assert!(
            !warning.contains("仅显示本机"),
            "这句警告必须**取代**那句声称，不能两句并存自相矛盾，实际: {warning}"
        );
    }

    /// 上一条的反证另一半：**历史行该字段为 NULL 不算矛盾**（manager 的 OR 语义本来就会
    /// 返回它们）。缺了这条，"只要看见 null 就报警"这个错误实现也能通过上一条——而那是
    /// 一台永远在喊狼来了的机器，用户很快会开始忽略所有警告。
    #[test]
    fn historical_null_rows_and_own_rows_are_not_a_contradiction() {
        let mine = "aa00aa00aa00aa00aa00aa00aa00aa00aa00aa00aa00aa00aa00aa00aa00aa00";
        let filter = default_filter("wst_mine", Some(mine));
        let list = list_with(
            vec![
                item(Some("old-machine.local"), Some("wst_old")), // submittedByEndpointId: null
                item_with_endpoint(Some("mine.local"), Some("wst_mine"), Some(mine)),
            ],
            Some(2),
        );
        assert_eq!(
            ignored_machine_filter_notice(&filter, &list),
            None,
            "null 历史行与本机自己的行都不该触发警告"
        );
    }

    /// 没发机器参数时**根本不该做这项检查**——无从谈"生不生效"。
    #[test]
    fn no_machine_contradiction_check_when_no_machine_param_was_sent() {
        let filter = default_filter("wst_mine", None);
        let list = list_with(
            vec![item_with_endpoint(Some("x"), Some("y"), Some("someoneelse"))],
            None,
        );
        assert_eq!(ignored_machine_filter_notice(&filter, &list), None);
    }

    /// 旧 job 这两列都是 null（列是后加的）——必须渲染成明确的 `-`，不能是空白：空白跟
    /// "值恰好是空字符串"在终端里同形，而 `-` 是本文件既有的"没有这个值"约定（runner/duration
    /// 两列一直这么做）。
    #[test]
    fn render_row_marks_missing_attribution_explicitly_instead_of_leaving_it_blank() {
        let now = local_at(2026, 10, 9, 15, 0);
        let row = render_row(&item(None, None), now);
        let job_id_at = row.find("job_kk9MGhkJ49hZ").expect("job id 应该被渲染");
        let project_at = row.find("acme-app").expect("project 应该被渲染");
        let between = &row[job_id_at..project_at];
        assert!(
            between.contains('-'),
            "两个归属字段为 null 时应渲染成 `-` 占位，不能留空，实际这一段: {between:?}"
        );
    }

    #[test]
    fn format_relative_time_shows_hh_mm_for_today() {
        let now = local_at(2026, 8, 19, 15, 0);
        let created = local_at(2026, 8, 19, 14, 32).timestamp_millis() as u64;
        assert_eq!(format_relative_time(created, now), "14:32");
    }

    #[test]
    fn format_relative_time_shows_yesterday_label() {
        let now = local_at(2026, 8, 19, 9, 0);
        let created = local_at(2026, 8, 18, 23, 59).timestamp_millis() as u64;
        assert_eq!(format_relative_time(created, now), "昨天");
    }

    #[test]
    fn format_relative_time_shows_month_day_for_older() {
        let now = local_at(2026, 8, 19, 9, 0);
        let created = local_at(2026, 8, 10, 8, 0).timestamp_millis() as u64;
        assert_eq!(format_relative_time(created, now), "08/10");
    }

    /// 边界：昨天 23:59 距离今天凌晨很近，但仍然应该显示"昨天"，不是被四舍五入成"今天"。
    #[test]
    fn format_relative_time_boundary_just_after_midnight_still_says_yesterday_correctly() {
        let now = local_at(2026, 8, 19, 0, 5); // 今天刚过午夜 5 分钟
        let created = local_at(2026, 8, 18, 23, 59).timestamp_millis() as u64; // 昨天最后一分钟
        assert_eq!(format_relative_time(created, now), "昨天");
    }

    #[test]
    fn format_duration_ms_formats_minutes_and_seconds() {
        assert_eq!(format_duration_ms(338_000), "5m38s");
        assert_eq!(format_duration_ms(123_000), "2m03s");
        assert_eq!(format_duration_ms(45_000), "45s");
        assert_eq!(format_duration_ms(0), "0s");
    }

    #[test]
    fn status_icon_maps_terminal_and_non_terminal_states_correctly() {
        assert_eq!(status_icon(&Status::Succeeded), "●");
        assert_eq!(status_icon(&Status::Failed), "✕");
        assert_eq!(status_icon(&Status::Expired), "✕");
        assert_eq!(status_icon(&Status::Canceled), "⊘");
        assert_eq!(status_icon(&Status::Running), "○");
        assert_eq!(status_icon(&Status::Waiting), "○");
    }

    // 【reviewer 指出的测试缺口，已补】以下两条直接对 `execute` 断言最终 `ExitCode`——
    // 之前完全没有测试锁住"响应内容 → 退出码"这条映射，重构成 `run_inner`/`execute` 分离
    // 之后才有条件在不碰真实 `~/.forge/` 的情况下做到。

    use crate::api::test_support::spawn;
    use axum::Router;
    use axum::http::StatusCode;
    use axum::routing::get;
    use axum::{Json, response::IntoResponse};

    /// 默认过滤时，请求必须真的把 `workspaceTag=` 带到 manager——**不能拿回来本地筛**
    /// （`limit` 在过滤之前应用，本地筛很可能一条自己的都没有，而用户会读成"我没有构建过"）。
    /// 用一个记录 query string 的假服务器断言这一点。
    #[tokio::test]
    async fn execute_sends_workspace_tag_to_the_server_instead_of_filtering_locally() {
        use std::sync::{Arc, Mutex};
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_for_route = seen.clone();
        let router = Router::new().route(
            "/v1/builds",
            get(move |uri: axum::http::Uri| {
                let seen = seen_for_route.clone();
                async move {
                    seen.lock().expect("锁不该被毒化").push(uri.query().unwrap_or_default().to_string());
                    Json(serde_json::json!({"items": [], "projectTotal": 0}))
                }
            }),
        );
        let mgr = ManagerClient::new(spawn(router).await);

        let code = execute(
            &mgr,
            "test-token",
            ListBuildsFilter {
                limit: Some(20),
                workspace_tag: Some("wst_2adbf0d8fc27"),
                ..Default::default()
            },
            Emitter::human(),
        )
        .await
        .expect("不应该出错");
        assert_eq!(code, ExitCode::Success);

        let queries = seen.lock().expect("锁不该被毒化").clone();
        assert_eq!(queries.len(), 1, "只该发一次请求（本目录空且项目也空，不触发降级），实际: {queries:?}");
        assert!(
            queries[0].contains("workspaceTag=wst_2adbf0d8fc27"),
            "过滤必须发到服务端，实际 query: {:?}",
            queries[0]
        );
    }

    /// 🔴 **`--all` 逃生口必须真的不带过滤**——它是"默认收窄"这个改动的唯一退路，
    /// 如果它也带上 tag，用户就永远看不到别人的 job 了（而且不会知道为什么）。
    #[tokio::test]
    async fn execute_with_all_flag_does_not_send_any_workspace_tag() {
        use std::sync::{Arc, Mutex};
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_for_route = seen.clone();
        let router = Router::new().route(
            "/v1/builds",
            get(move |uri: axum::http::Uri| {
                let seen = seen_for_route.clone();
                async move {
                    seen.lock().expect("锁不该被毒化").push(uri.query().unwrap_or_default().to_string());
                    Json(serde_json::json!({"items": [], "projectTotal": 0}))
                }
            }),
        );
        let mgr = ManagerClient::new(spawn(router).await);

        // run_inner 在 --all 时不带任何过滤维度；这里直接模拟那个入参。
        execute(&mgr, "test-token", unfiltered(), Emitter::human())
            .await
            .expect("不应该出错");

        let queries = seen.lock().expect("锁不该被毒化").clone();
        assert!(
            !queries[0].contains("workspaceTag"),
            "--all 不该带 workspaceTag，实际 query: {:?}",
            queries[0]
        );
        // 2026-09-04 加了机器维度之后，--all 也必须把它一起清掉——否则"逃生口"只逃掉一半，
        // 用户以为看的是全项目，实际还是被机器筛过的（而列表变短这件事本身没有任何提示）。
        assert!(
            !queries[0].contains("submittedByEndpointId"),
            "--all 不该带 submittedByEndpointId，实际 query: {:?}",
            queries[0]
        );
    }

    /// 🔴 **本工作目录没有构建、而项目里有 ⇒ 降级成全量并说明，不显示空列表。**
    /// 这条是"默认收窄"最主要的失败模式的兜底：用户在另一个 worktree 里看到空列表会以为
    /// 数据丢了（缺失比多余更难自查）。断言：发了**两次**请求，第二次不带过滤。
    #[tokio::test]
    async fn execute_falls_back_to_all_when_this_workdir_has_no_builds_but_the_project_does() {
        use std::sync::{Arc, Mutex};
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_for_route = seen.clone();
        let router = Router::new().route(
            "/v1/builds",
            get(move |uri: axum::http::Uri| {
                let seen = seen_for_route.clone();
                async move {
                    let q = uri.query().unwrap_or_default().to_string();
                    seen.lock().expect("锁不该被毒化").push(q.clone());
                    // 带过滤 ⇒ 空但 projectTotal=3（本目录没提交过，项目里有别人的）；
                    // 不带过滤 ⇒ 返回一条，模拟降级后的全量结果。
                    if q.contains("workspaceTag") {
                        Json(serde_json::json!({"items": [], "projectTotal": 3}))
                    } else {
                        Json(serde_json::json!({
                            "items": [{
                                "jobId": "job_other", "projectId": "prj_x", "project": "p",
                                "clientEndpointId": null, "submittedByHostname": "other.local",
                                "workspaceTag": "wst_other00000", "transport": null,
                                "runnerId": null, "status": "succeeded",
                                "command": ["gradle", "build"],
                                "createdAt": 1_760_000_000_000u64, "finishedAt": null, "errorCode": null,
                            }],
                            "projectTotal": 3,
                        }))
                    }
                }
            }),
        );
        let mgr = ManagerClient::new(spawn(router).await);

        let code = execute(
            &mgr,
            "test-token",
            ListBuildsFilter {
                limit: Some(20),
                workspace_tag: Some("wst_emptydir000"),
                ..Default::default()
            },
            Emitter::human(),
        )
        .await
        .expect("不应该出错");
        assert_eq!(code, ExitCode::Success);

        let queries = seen.lock().expect("锁不该被毒化").clone();
        assert_eq!(queries.len(), 2, "应该发两次：先带过滤、发现空之后再不带过滤降级，实际: {queries:?}");
        assert!(queries[0].contains("workspaceTag=wst_emptydir000"), "第一次应带过滤: {:?}", queries[0]);
        assert!(!queries[1].contains("workspaceTag"), "降级那次不该带过滤: {:?}", queries[1]);
    }

    #[tokio::test]
    async fn execute_returns_success_when_list_builds_succeeds() {
        let router = Router::new().route(
            "/v1/builds",
            get(|| async { Json(serde_json::json!({"items": []})) }),
        );
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);

        let code = execute(&mgr, "test-token", unfiltered(), Emitter::human())
            .await
            .expect("不应该出错");
        assert_eq!(code, ExitCode::Success);
    }

    /// 【统一退出码规则锁定】`list_builds` 被拒绝（这里用 401 模拟无效 token）应该落
    /// `Usage(2)`，不是 `Infra(3)`——这正是这次改动实际改掉的那条分支，之前没有测试锁住，
    /// 悄悄改回 `Infra` 编译不会报错，只有跑真实二进制才会发现。
    #[tokio::test]
    async fn execute_returns_usage_when_list_builds_is_rejected() {
        let router = Router::new().route(
            "/v1/builds",
            get(|| async {
                (
                    StatusCode::UNAUTHORIZED,
                    Json(serde_json::json!({"error": "bad token", "code": "BAD_TOKEN"})),
                )
                    .into_response()
            }),
        );
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);

        let code = execute(&mgr, "test-token", unfiltered(), Emitter::human())
            .await
            .expect("请求本身不应失败（4xx 是确定拒绝，不是传输错误）");
        assert_eq!(code, ExitCode::Usage);
    }
}
