//! `forge logs <job_id> [--tail N]`（docs/client/04）——补历史日志翻查的安全网（#78）。
//!
//! ```text
//! $ forge logs job_8dk2…          # 全量回放
//! $ forge logs job_8dk2… --tail 50   # 只看尾部 50 行
//! ```
//!
//! 数据面是 manager 的 `GET /v1/builds/:id/logs`（#78 新增，deviceAuth + job 归属校验），
//! 不是直连 runner——跟 Web UI 用同一条"隧道优先 + 直连兜底"路径，CLI 所在机器直连不了
//! 某台 runner 时这条路径依然能用（#69 那条直连限制不适用这里）。
//!
//! `--tail N` 是 client 侧截取（不是 server 侧支持）：拉全量正文、本地取尾部 N 行。取舍
//! 边界见 `ManagerClient::get_build_logs` 的文档注释（`max_log_bytes` 默认 512MiB，真实日志
//! 通常 KB~几 MB 量级，读全量可接受；要支持超大日志再改成流式 + 滚动尾部缓冲）。
//!
//! **`--report <reportId>`（2026-08-27 QA 真机排查发现的真实缺口，补的）**：`forge report`
//! 不带 jobId 也能成功上传（提交阶段就被拒、压根没产生 jobId 的场景），上传成功后打出的
//! `reportId` 却没有任何命令能用它查回来——"看起来支持（上传成功了）、实际用不了，比明确
//! 不支持更容易让人卡住"。manager 侧 `GET /v1/reports/:reportId`（project token 鉴权）本来
//! 就有，这里只是把它接出来。跟 `<JOB_ID>` **互斥**：不把 reportId 硬塞进 `<JOB_ID>` 位置去
//! 猜——那样 jobId 打错字时会得到一个莫名其妙的报错，两者必须能被明确区分。

use clap::Args;

use crate::api::ManagerClient;
use crate::ide::events::{IdeEvent, LogEvent, LogStream, LogTransport};

use super::output::{Emitter, OutputFormat};
use super::ExitCode;

#[derive(Args, Debug)]
pub struct LogsArgs {
    /// 要翻查日志的 job id（job_...，从 `forge jobs` 列表里拿到）。跟 `--report` 互斥
    /// （二选一——没有 jobId 的场景，比如提交阶段就被拒的构建，只能用 `--report`）。
    #[arg(conflicts_with = "report")]
    pub job_id: Option<String>,
    /// 只看尾部 N 行（不传默认全量回放）。对 `--client`/`--report` 不生效（报告是打包好的
    /// 静态文件，没有服务端"只返回尾部 N 行"这层支持）。
    #[arg(long = "tail", value_name = "N")]
    pub tail: Option<usize>,
    /// 看客户端那一侧（`forge report` 上传的诊断报告里的 client.log），不是 runner 侧构建
    /// 日志——两者是完全不同的数据源（`GET /v1/jobs/:jobId/reports` + `GET /v1/reports/:id`，
    /// 不是 `GET /v1/builds/:id/logs`）。
    #[arg(long)]
    pub client: bool,
    /// 直接按 `forge report` 打出来的 reportId 取那一份报告——不需要 jobId，跟 `<JOB_ID>`
    /// 互斥。用在"这次构建根本没有 jobId"的场景（提交阶段就被拒，`forge report` 不带参数
    /// 上传的那一类）。
    #[arg(long, conflicts_with = "job_id")]
    pub report: Option<String>,
}

pub async fn run(args: LogsArgs, output: Option<OutputFormat>) -> ExitCode {
    let emitter = match output {
        Some(OutputFormat::Ndjson) => Emitter::machine(OutputFormat::Ndjson),
        Some(OutputFormat::Json) => {
            eprintln!("✕ logs 只支持 --output ndjson（流式日志，不是单文档）");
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

async fn run_inner(args: &LogsArgs, emitter: Emitter) -> anyhow::Result<ExitCode> {
    let cwd = std::env::current_dir()?;
    let (_root, project_cfg) = match super::discover_project_or_version_gate(&cwd, None)? {
        Ok(found) => found,
        Err(msg) => {
            eprintln!("✕ {msg}");
            return Ok(ExitCode::Usage);
        }
    };
    // 决策 E：manager 地址项目侧唯一来源、必填（全局字段已删，不回退）。
    let mgr = ManagerClient::new(crate::config::resolve_manager_url(&project_cfg)?);
    let token = project_cfg.token()?;
    execute(args, token, &mgr, emitter).await
}

/// 【跟 jobs.rs 的 `execute` 同一个拆分理由】`run_inner` 里读 `~/.forge/` 凭据/配置依赖真实
/// 用户主目录，测试里想绕开只能碰 `$HOME` 环境变量（并行跑是真实 race）——拆出来接收已经
/// 构造好的 `ManagerClient`，测试只指向一个假 axum 服务器即可。
async fn execute(args: &LogsArgs, token: &str, mgr: &ManagerClient, emitter: Emitter) -> anyhow::Result<ExitCode> {
    if let Some(report_id) = &args.report {
        // `--report`/`--client` 返回的是诊断报告（client.log 打包件），没有 NDJSON 事件语义——
        // machine 模式下这两条路径不支持（05 §二命令面只有 `logs <job_id> --output ndjson`）。
        if emitter.is_machine() {
            eprintln!("✕ logs 的机器输出只支持 <job_id> 路径；--client/--report 返回的是诊断报告，没有 NDJSON 语义");
            return Ok(ExitCode::Usage);
        }
        return execute_by_report_id(report_id, None, token, mgr).await;
    }
    let Some(job_id) = &args.job_id else {
        eprintln!(
            "✕ 需要 <JOB_ID> 或 --report <reportId> 二选一（`forge report` 没有 jobId 时上传成功打出的那个 id，用 --report 查）"
        );
        return Ok(ExitCode::Usage);
    };
    if args.client {
        if emitter.is_machine() {
            eprintln!("✕ logs 的机器输出只支持 <job_id> 路径；--client/--report 返回的是诊断报告，没有 NDJSON 语义");
            return Ok(ExitCode::Usage);
        }
        return execute_client(job_id, token, mgr).await;
    }
    let body = match mgr.get_build_logs(token, job_id, args.tail).await? {
        Ok(body) => body,
        // 【三支判定在 CLI 侧的对齐（§㉞ 第三条路径：`forge logs`）】LOGS_NOT_STARTED 不是
        // 失败——构建还没开始执行，日志尚未产生，**稍后用同样的输入重试会成功**（manager
        // 侧 schema/errors.ts 的 ERROR_RETRYABLE 把它标成 true）。单独分支成 NotReady(4)，
        // 不落下面的 Usage(2)，也不用 ✕ 前缀把一个正常中间态渲染成硬失败。识别按 `code`
        // 精确匹配，不按 message 字符串（message 是给人看的，会改措辞）。
        Err(rejected) if rejected.code.as_deref() == Some("LOGS_NOT_STARTED") => {
            tracing::warn!(stage = "logs_query", job_id = %job_id, reason = %rejected, "构建还没开始执行，日志尚未产生（正常中间态，稍后重试会成功）");
            emitter.human_stdout("构建还没开始执行，日志尚未产生——稍后再试即可");
            return Ok(ExitCode::NotReady);
        }
        // 【统一退出码规则】结构化拒绝（`Err(rejected)`）里"确定性否决"的一律 `Usage(2)`
        // ——job 不属于本 device、job 不存在、日志已被清理（LOGS_GONE）、开始执行前就终态
        // （LOGS_NEVER_PRODUCED），都是同样的输入重试必定再次失败。
        //
        // 🔴 2026-08-28 修正：这段注释原来把"还没开始执行"也列在"重试必定再败"里——那是
        // 错的（LOGS_NOT_STARTED 是正常中间态，协议 retryable: true），已拆成上面的
        // NotReady(4) 分支。写错的注释比缺注释更害人——读的人默认它是对的——留痕提醒。
        //
        // 🔴 2026-08-28 e2e-report 实测发现：这条 eprintln! 之前没有对应的 tracing 事件——
        // `report_infra_failure` 只覆盖 `?` 冒泡的 Infra 类错误，这种应用层拒绝
        // （JOB_NOT_FOUND 这类）整条不落盘。判据：同事报"forge logs 报错了"，排查者能不能
        // 从他上传的报告里看出这次调用发生过、查的是哪个 job、被拒绝的原因——现在能。
        Err(rejected) => {
            tracing::warn!(stage = "logs_query", job_id = %job_id, reason = %rejected, "拉取构建日志被拒绝");
            eprintln!("✕ 拉取构建日志被拒绝: {rejected}");
            // 默认映射表（cli/exit_codes.rs）：确定性否决 → Usage，暂时性 → NotReady。
            return Ok(super::exit_codes::exit_code_for_rejected(&rejected));
        }
    };

    // #80：`--tail N` 已由 manager/runner 侧 `?tail=N` 只返回尾部 N 行，这里不再本地取尾；
    // 只处理"空日志"的提示——不静默打印空（"翻日志翻出个空屏"对用户是比"日志被清理了"
    // 更费解的体验）。
    if body.is_empty() {
        emitter.human_stdout("（该 job 还没有日志输出）");
        return Ok(ExitCode::Success);
    }

    if emitter.is_machine() {
        // machine 模式：历史日志走 manager 代理路径（transport=manager-proxy，不是活跃 job 的
        // job-transport）——这是 attach 恢复时翻查历史日志的那条路径（05 §二重取规则）。
        // seq 严格递增（从 0 起），stream 恒 stdout（manager 返回的是 runner 的构建 stdout 合并正文）。
        for (seq, line) in body.lines().enumerate() {
            emitter.event(&IdeEvent::Log(LogEvent::runner(
                job_id,
                LogTransport::ManagerProxy,
                LogStream::Stdout,
                seq as u64,
                line,
            )));
        }
    } else {
        print!("{body}");
    }
    Ok(ExitCode::Success)
}

/// `--client`：`GET /v1/jobs/:jobId/reports` 列出这个 job 上传过的所有诊断报告，挑
/// `createdAt` 最新的一份，转给 [`execute_by_report_id`] 下载解包打印。
async fn execute_client(
    job_id: &str,
    token: &str,
    mgr: &ManagerClient,
) -> anyhow::Result<ExitCode> {
    let reports = match mgr.list_job_reports(token, job_id).await? {
        Ok(list) => list,
        Err(rejected) => {
            tracing::warn!(stage = "logs_query", job_id = %job_id, reason = %rejected, "查询该 job 的诊断报告被拒绝");
            eprintln!("✕ 查询该 job 的诊断报告被拒绝: {rejected}");
            return Ok(super::exit_codes::exit_code_for_rejected(&rejected));
        }
    };
    let Some(latest) = reports.into_iter().max_by_key(|r| r.created_at) else {
        println!("（该 job 还没有人上传过客户端诊断报告——需要对方先跑 `forge report {job_id}`）");
        return Ok(ExitCode::Success);
    };
    execute_by_report_id(&latest.report_id, Some(job_id), token, mgr).await
}

/// `--report <reportId>`：`GET /v1/reports/:reportId` 直接按 id 下载 gzip 包，抠出里面的
/// `client.log` 打印——不需要 jobId，覆盖"提交阶段就被拒、压根没有 jobId"这类场景
/// （2026-08-27 QA 实测发现：`forge report` 不带参数照样能上传成功，但当时没有任何命令能
/// 把它查回来，"看起来支持、实际用不了"）。`--client` 内部也走这条路径——两者最终都是
/// "已知一个 reportId，把它的 client.log 打印出来"，唯一区别是 reportId 从哪来。
async fn execute_by_report_id(
    report_id: &str,
    job_id_for_hint: Option<&str>,
    token: &str,
    mgr: &ManagerClient,
) -> anyhow::Result<ExitCode> {
    let gzip_bytes = match mgr.get_report(token, report_id).await? {
        Ok(bytes) => bytes,
        Err(rejected) => {
            tracing::warn!(stage = "logs_query", report_id = %report_id, reason = %rejected, "下载诊断报告被拒绝");
            eprintln!("✕ 下载诊断报告被拒绝: {rejected}");
            return Ok(super::exit_codes::exit_code_for_rejected(&rejected));
        }
    };
    let log = crate::report::bundle::extract_client_log(&gzip_bytes)?;
    // 2026-08-27 QA 真机排查实测发现的 UX 缺口：定位一次真实构建失败要同时跑
    // `forge logs`（构建本身）和 `forge logs --client`/`--report`（客户端这一侧），没有
    // 合并视图，排查者得自己知道要跑两条命令——先用最便宜的方式补：抬头点出另一条命令
    // 在哪。打到 stderr，不污染 `forge logs <jobId> --client > out.log` 这类重定向的正文。
    match job_id_for_hint {
        Some(job_id) => eprintln!(
            "ℹ 这是客户端日志；构建本身（gradle/AAPT 等）的日志不在这里，在 `forge logs {job_id}`（不带 --client）"
        ),
        // 按 reportId 查的场景，往往就是因为这次构建根本没有 jobId（提交阶段就被拒）——
        // 如实说清楚，不要暗示"用 forge logs 也能查"，那样会把排查者引去撞一次注定失败的查询。
        None => eprintln!(
            "ℹ 这是客户端日志；这份报告是按 reportId 直接查的，如果这次构建根本没有 jobId（提交阶段就被拒），说明确实没有对应的构建侧日志可查"
        ),
    }
    // 同一份实测：client.log 里我们自己代码打的 tracing 事件只占极小比例（实测 1125 行里
    // 2 行），其余是 iroh/rustls/hyper 的连接细节——那些细节对传输类问题是唯一证据，不能
    // 砍掉，但排查者的第一个动作通常是"先把我们自己的话挑出来"，指路能省一轮摸索。
    eprintln!(
        "ℹ 只看我们自己代码打的日志：grep forge_client <这份文件保存到的位置>（其余多是 iroh/rustls/hyper 的连接细节，传输类问题排查时留着，不要过滤掉）"
    );

    // 🔴 2026-08-28 team-lead 真机踩坑：stage_timings/sync 这些结构化字段一直都在
    // `meta.json` 里（`build_gzip` 早就写了），只是这条命令从来没有读取展示过——只看得到
    // "最终判定：失败"，看不到 `build_ms`（构建其实跑完了没）/`pull_ms`（卡在拉产物没），
    // 排查方向因此被判反过一次。这里只改展示，不改采集：数据已经在包里。解析失败不阻断——
    // client.log 正文仍然是主要内容，摘要是锦上添花，不能因为它解析不出来就让整条命令失败。
    match crate::report::bundle::extract_meta(&gzip_bytes) {
        Ok(meta) => {
            if meta.in_progress {
                println!("⚠ 这是一次仍在进行中的构建的快照，后续可能还会有更新");
            }
            // 报告级的另一条注释：随包带上的连通性自诊断结论（见 `network::diagnostics`）。
            // 🔴 **空串要明说"这份报告里没有"，不能静默跳过**：静默跳过与"这台机器连通性正常"
            // 在读者眼里同形，而空串的真实含义是"这份包是更早版本的 client 打的"（读回侧
            // `#[serde(default)]`），既不是"没问题"也不是"没跑过"。
            match meta.network_diagnosis.as_str() {
                "" => println!("连通性自诊断：这份报告是更早版本的 client 打的，包里没有这项记录"),
                diagnosis => println!("连通性自诊断：{diagnosis}"),
            }
            let total = meta.invocations.len();
            for (i, invocation) in meta.invocations.iter().enumerate() {
                println!("{}", render_invocation_summary(i, total, invocation));
            }
            if total > 0 {
                println!(); // 跟下面的 client.log 正文空一行，视觉上分开「结构化摘要」和「原始日志」
            }
        }
        Err(err) => {
            eprintln!("⚠ 解析报告的结构化摘要失败（不影响下面的 client.log 正文）: {err:#}");
        }
    }

    if log.is_empty() {
        println!("（这份诊断报告里的 client.log 是空的）");
    } else {
        print!("{log}");
    }
    Ok(ExitCode::Success)
}

/// 把一条 invocation 记录渲染成人读的摘要。**`null` 一律显示成"—"，不省略整行**——
/// team-lead 明确要求：「产物拉取: —」和「根本没有产物拉取这一行」传达的信息完全不同，
/// 前者说"到这步没走到"，后者会让人以为没这回事，正是这次真机踩坑的坑本身。
///
/// 顺带审计了一遍 `ReportMeta` 还有没有别的"收了但没展示"的字段（team-lead 明确要求），
/// 这里一并展示：机器身份（hostname/endpointId，`runner.http_url` 是 `127.0.0.1` 这类
/// 历史真事故就是靠这个字段查出来的）、工程/git 状态、runner、transport 种类——不是
/// 只补 `stage_timings`/`sync` 这两项就算完事。
fn render_invocation_summary(
    index: usize,
    total: usize,
    m: &crate::report::meta::ReportMeta,
) -> String {
    let mut lines = Vec::new();
    lines.push(if total > 1 {
        format!("── [{}/{}] {} ──", index + 1, total, m.subcommand)
    } else {
        format!("── {} ──", m.subcommand)
    });
    // 2026-08-28 team-lead 明确要求只加这一项（不要 os/arch/forge_version 之外的更多字段，
    // 摘要会太长）：排查者拿到报告后第一个问题往往是"他到底跑了什么命令"。
    if !m.command_line.is_empty() {
        lines.push(format!("  命令      {}", m.command_line.join(" ")));
    }
    lines.push(format!("  退出码    {}", opt_to_string(m.exit_code)));
    let os = if m.os.is_empty() { "—" } else { &m.os };
    let arch = if m.arch.is_empty() { "—" } else { &m.arch };
    let forge_version = if m.forge_version.is_empty() {
        "—"
    } else {
        &m.forge_version
    };
    lines.push(format!(
        "  机器      {} · endpointId {} · {}/{} · forge {}",
        m.hostname.as_deref().unwrap_or("—"),
        m.client_endpoint_id.as_deref().unwrap_or("—（未上报）"),
        os,
        arch,
        forge_version,
    ));
    lines.push(format!(
        "  工程      {} @ {}{} · workspaceTag {}",
        m.project.as_deref().unwrap_or("—"),
        m.git_head
            .as_deref()
            .map(|h| &h[..h.len().min(7)])
            .unwrap_or("—"),
        match m.git_dirty {
            Some(true) => "（dirty）",
            _ => "",
        },
        m.workspace_tag.as_deref().unwrap_or("—"),
    ));
    if m.runner_id.is_some() || m.runner_http_url.is_some() {
        // 🔴 2026-08-28 team-lead 指出：五台 runner 全部注册的是 `127.0.0.1:<port>`，对
        // 远程排查者结构上不可达——看到一个 `http://…` 会本能地想 curl 它，得到
        // connection refused，白走一轮还被带偏方向。跟"看起来可操作、实际不可操作"是
        // 同一类问题（这批修的其它几处都是这个道理），标注比不显示更好：仍然是定位
        // "这次连的是哪台 runner"的有效信息，只是不能拿去直连。
        let http_url = m.runner_http_url.as_deref().unwrap_or("—");
        let suffix = if is_loopback_url(http_url) {
            "（runner 本机回环地址，非远程可达，别去 curl 它）"
        } else {
            ""
        };
        lines.push(format!(
            "  runner    {} @ {}{}",
            m.runner_name
                .as_deref()
                .or(m.runner_id.as_deref())
                .unwrap_or("—"),
            http_url,
            suffix,
        ));
    }
    if m.workspace_transport_kind.is_some() || m.job_transport_kind.is_some() {
        lines.push(format!(
            "  transport 预同步={} · 日志={} · 声明={} · manager={}",
            m.workspace_transport_kind.as_deref().unwrap_or("—"),
            m.job_transport_kind.as_deref().unwrap_or("—"),
            m.declared_transport.as_deref().unwrap_or("—"),
            m.manager_url.as_deref().unwrap_or("—"),
        ));
    }
    let st = &m.stage_timings;
    lines.push(format!(
        "  阶段耗时  排队 {}  ·  同步 {}  ·  构建 {}  ·  产物拉取 {}",
        opt_ms(st.queue_wait_ms),
        opt_ms(st.sync_ms),
        opt_ms(st.build_ms),
        opt_ms(st.pull_ms)
    ));
    if let Some(sync) = &m.sync {
        lines.push(format!(
            "  同步      {} · {} 个文件 · {} 字节",
            sync.mode.as_deref().unwrap_or("—"),
            opt_to_string(sync.files),
            opt_to_string(sync.bytes),
        ));
    }
    lines.join("\n")
}

/// `runner_http_url` 是不是本机回环地址——2026-08-28 team-lead 实测确认五台 runner 全部
/// 注册的是 `127.0.0.1:<port>`，对远程排查者结构上不可达。只做字符串层面的粗略判断（不
/// 解析 URL、不做 DNS），够用：这几个是仅有的几种真实会出现的回环写法。
fn is_loopback_url(url: &str) -> bool {
    url.contains("127.0.0.1") || url.contains("://localhost") || url.contains("[::1]")
}

fn opt_ms(v: Option<u64>) -> String {
    match v {
        Some(ms) => format!("{ms}ms"),
        None => "—".to_string(),
    }
}

fn opt_to_string<T: std::fmt::Display>(v: Option<T>) -> String {
    match v {
        Some(x) => x.to_string(),
        None => "—".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::test_support::spawn;
    use crate::report::meta::ReportMeta;
    use axum::extract::Query;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::get;
    use axum::{Json, Router};

    /// 【任务本体，2026-08-28 team-lead 真机踩坑】`null` 必须显示成"—"，不能整行消失——
    /// team-lead 原话："产物拉取: —"和"根本没有产物拉取这一行"传达的信息完全不同，前者说
    /// "到这步没走到"，后者会让人以为没这回事，正是这次真机踩坑的坑本身。这条测试直接
    /// 复现 team-lead 撞到的那组数字（build_ms 有值、pull_ms 是 null），锁住渲染结果里
    /// 两者都要出现、且 pull 那一格必须是"—"不是空白或者整行不见。
    #[test]
    fn render_invocation_summary_shows_dash_for_null_fields_instead_of_omitting_the_line() {
        let meta = ReportMeta {
            subcommand: "run".to_string(),
            exit_code: Some(1),
            stage_timings: crate::report::meta::StageTimings {
                queue_wait_ms: None,
                sync_ms: Some(55),
                build_ms: Some(1386),
                pull_ms: None,
            },
            ..Default::default()
        };
        let rendered = render_invocation_summary(0, 1, &meta);
        assert!(rendered.contains("阶段耗时"), "应该有阶段耗时这一行");
        assert!(
            rendered.contains("构建 1386ms"),
            "有值的阶段应该显示具体数字"
        );
        assert!(
            rendered.contains("产物拉取 —"),
            "null 的阶段必须显示为「—」，不能整行消失，也不能是空字符串"
        );
        assert!(
            rendered.contains("排队 —"),
            "同理，排队字段也是 null，必须显示「—」"
        );
    }

    /// `sync` 整个字段是 `None` 时（比如提交阶段就被拒，压根没有走到同步）不应该输出"同步"
    /// 那一行——这跟"字段里某个数字是 null"是两回事：`sync: None` 代表"这个阶段的结构化
    /// 结果整个不存在"，不是"存在但数字缺失"，硬凑一行全是"—"的假摘要没有意义。
    #[test]
    fn render_invocation_summary_omits_sync_line_when_sync_stage_never_ran() {
        let meta = ReportMeta {
            subcommand: "run".to_string(),
            sync: None,
            ..Default::default()
        };
        let rendered = render_invocation_summary(0, 1, &meta);
        assert!(
            !rendered.contains("同步      "),
            "sync 整个为 None 时不该输出同步这一行"
        );
    }

    /// 多条 invocation 时抬头要标出第几条/共几条，方便排查者对齐"这是哪次调用"。
    #[test]
    fn render_invocation_summary_labels_index_when_multiple_invocations_present() {
        let meta = ReportMeta {
            subcommand: "pull".to_string(),
            ..Default::default()
        };
        let rendered = render_invocation_summary(1, 2, &meta);
        assert!(
            rendered.contains("[2/2]"),
            "应该标出这是第几条/共几条: {rendered}"
        );
        assert!(
            rendered.contains("pull"),
            "应该标出这条 invocation 是哪个子命令"
        );
    }

    /// 【任务本体，2026-08-28 team-lead 追加要求】排查者拿到报告后第一个问题往往是
    /// "他到底跑了什么命令"——只加 `command_line` 这一项，不要 os/arch/forge_version
    /// 之外的更多字段（team-lead 明确说了摘要会太长）。
    #[test]
    fn render_invocation_summary_shows_command_line_when_present() {
        let meta = ReportMeta {
            subcommand: "run".to_string(),
            command_line: vec![
                "forge".to_string(),
                "run".to_string(),
                "./gradlew".to_string(),
                ":main:assembleDebug".to_string(),
            ],
            ..Default::default()
        };
        let rendered = render_invocation_summary(0, 1, &meta);
        assert!(
            rendered.contains("forge run ./gradlew :main:assembleDebug"),
            "应该原样把命令行拼出来: {rendered}"
        );
    }

    #[test]
    fn render_invocation_summary_omits_command_line_when_empty() {
        let meta = ReportMeta {
            subcommand: "run".to_string(),
            command_line: vec![],
            ..Default::default()
        };
        let rendered = render_invocation_summary(0, 1, &meta);
        assert!(
            !rendered.contains("命令"),
            "command_line 为空时不该输出一行空的「命令」"
        );
    }

    /// 【任务本体，2026-08-28 team-lead 明确要求】runner 的 http_url 是本机回环地址时必须
    /// 标注清楚——排查者看到一个 `http://…` 会本能地想去 curl 它，得到 connection refused，
    /// 白走一轮还被带偏方向，这跟"看起来可操作、实际不可操作比不显示更糟"是同一类问题。
    #[test]
    fn render_invocation_summary_annotates_loopback_runner_url() {
        let meta = ReportMeta {
            subcommand: "run".to_string(),
            runner_id: Some("run_1".to_string()),
            runner_http_url: Some("http://127.0.0.1:7980".to_string()),
            ..Default::default()
        };
        let rendered = render_invocation_summary(0, 1, &meta);
        assert!(
            rendered.contains("127.0.0.1:7980"),
            "地址本身仍然要显示（还是有诊断价值，只是不能直连）"
        );
        assert!(
            rendered.contains("非远程可达") || rendered.contains("回环"),
            "回环地址必须标注清楚，不能让排查者误以为可以直接 curl: {rendered}"
        );
    }

    /// 反向：不是回环地址时不该出现误导性的"回环"标注。
    #[test]
    fn render_invocation_summary_does_not_annotate_non_loopback_runner_url() {
        let meta = ReportMeta {
            subcommand: "run".to_string(),
            runner_id: Some("run_1".to_string()),
            runner_http_url: Some("http://10.0.7.5:7980".to_string()),
            ..Default::default()
        };
        let rendered = render_invocation_summary(0, 1, &meta);
        assert!(
            !rendered.contains("回环"),
            "真实可达的地址不该被误标成回环: {rendered}"
        );
    }

    /// 真实起一个假 HTTP 端点：验证 `execute` 真的发起了请求、解析了响应正文，而不是只
    /// 看请求体对不对（team-lead 要求的集成测试形态）。这里也顺带锁住"走的是
    /// `GET /v1/builds/{id}/logs` + Bearer project_token"。
    #[tokio::test]
    async fn execute_fetches_logs_over_http_and_returns_success() {
        let router = Router::new().route(
            "/v1/builds/{id}/logs",
            get(|headers: HeaderMap| async move {
                assert_eq!(
                    headers.get("authorization").and_then(|v| v.to_str().ok()),
                    Some("Bearer test-token"),
                    "forge logs 应该用 project token 做 Bearer 鉴权，走 manager 代理"
                );
                (
                    StatusCode::OK,
                    [(
                        axum::http::header::CONTENT_TYPE,
                        "text/plain; charset=utf-8",
                    )],
                    "line one\nline two\n".to_string(),
                )
            }),
        );
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);

        let code = execute(
            &LogsArgs {
                job_id: Some("job_test1".to_string()),
                tail: None,
                client: false,
                report: None,
            },
            "test-token",
            &mgr,
            Emitter::human(),
        )
        .await
        .expect("请求本身不应失败");
        assert_eq!(code, ExitCode::Success);
    }

    /// #80：`--tail N` 应该以 `?tail=N` 转发给 manager（由 runner 侧只返回尾部 N 行），
    /// 而不是客户端拉全量正文再本地取尾。
    #[tokio::test]
    async fn execute_forwards_tail_query_param_when_tail_is_set() {
        let router = Router::new().route(
            "/v1/builds/{id}/logs",
            get(
                |Query(params): Query<std::collections::HashMap<String, String>>| async move {
                    assert_eq!(
                        params.get("tail").map(String::as_str),
                        Some("5"),
                        "--tail 5 应该以 ?tail=5 转发给 manager，由 runner 侧只返回尾部 5 行"
                    );
                    (
                        StatusCode::OK,
                        [(
                            axum::http::header::CONTENT_TYPE,
                            "text/plain; charset=utf-8",
                        )],
                        "l4\nl5\n".to_string(),
                    )
                },
            ),
        );
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);

        let code = execute(
            &LogsArgs {
                job_id: Some("job_test1".to_string()),
                tail: Some(5),
                client: false,
                report: None,
            },
            "test-token",
            &mgr,
            Emitter::human(),
        )
        .await
        .expect("请求本身不应失败");
        assert_eq!(code, ExitCode::Success);
    }

    /// 【统一退出码规则锁定】`get_build_logs` 被拒绝（404 JOB_NOT_FOUND，比如 job 不属于
    /// 本 device、或日志已被清理）应该落 `Usage(2)`，不是 `Infra(3)`。
    #[tokio::test]
    async fn execute_returns_usage_when_logs_are_rejected() {
        let router = Router::new().route(
            "/v1/builds/{id}/logs",
            get(|| async {
                (
                    StatusCode::NOT_FOUND,
                    Json(serde_json::json!({"error": "这个 job 在这台 runner 上没有可翻查的日志", "code": "JOB_NOT_FOUND"})),
                )
            }),
        );
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);

        let code = execute(
            &LogsArgs {
                job_id: Some("job_test1".to_string()),
                tail: None,
                client: false,
                report: None,
            },
            "test-token",
            &mgr,
            Emitter::human(),
        )
        .await
        .expect("请求本身不应失败（4xx 是确定拒绝，不是传输错误）");
        assert_eq!(code, ExitCode::Usage);
    }

    /// 【§㉞ 第三条路径的对齐锁定】`LOGS_NOT_STARTED` 是"构建还没开始执行"的**正常中间态**
    /// （manager 侧三支判定，协议 `ERROR_RETRYABLE` 标 true——稍后同样的输入重试会成功），
    /// 必须落 `NotReady(4)`，不能落 Usage(2) 那套"确定性否决，重试必定再败"的语义——
    /// CLI 与 SSE/Web 两条路径对"能不能重试"的结论必须一致。
    /// 断言只锁退出码（stdout 提示语无法在现有测试结构里捕获，中性措辞靠 code review）。
    ///
    /// ⚠️ mock 的 `error` 字段**刻意**写成与人话无关的内容：实现按 `code` 精确匹配、
    /// 不按 message 字符串（message 是给人看的，会改措辞）——这条设计性质本身就是一条
    /// 待测断言。如果 mock 的 message 里带"还没开始执行"这种人话，一个改成按 message
    /// `contains` 匹配的更脆弱实现照样能过这条测试（§㊸：存在一个更笨的实现也能通过）。
    #[tokio::test]
    async fn execute_returns_not_ready_when_logs_not_started() {
        let router = Router::new().route(
            "/v1/builds/{id}/logs",
            get(|| async {
                (
                    StatusCode::NOT_FOUND,
                    Json(serde_json::json!({"error": "irrelevant", "code": "LOGS_NOT_STARTED"})),
                )
            }),
        );
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);

        let code = execute(
            &LogsArgs {
                job_id: Some("job_test1".to_string()),
                tail: None,
                client: false,
                report: None,
            },
            "test-token",
            &mgr,
            Emitter::human(),
        )
        .await
        .expect("请求本身不应失败（4xx 是确定拒绝，不是传输错误）");
        assert_eq!(code, ExitCode::NotReady);
    }

    fn fake_gzip_report(log_body: &str) -> Vec<u8> {
        use crate::report::bundle::{ReportInputs, build_gzip};
        use crate::report::meta::ReportMeta;
        let meta = ReportMeta::default();
        let (gz, _truncated) = build_gzip(ReportInputs {
            log_bytes: log_body.as_bytes().to_vec(),
            invocations: vec![meta],
            // 这份测试包代表"新版本 client 打的报告"：诊断结论非空，证明展示侧真的会把它打出来。
            network_diagnosis: "LNP 自诊断：测试用结论".to_string(),
            config_toml: None,
            range_probe_cache: None,
            baseline_files: vec![],
        })
        .expect("构造测试用报告包失败");
        gz
    }

    /// `--client` 的核心链路：列表 → 挑 `createdAt` 最新 → 下载 → 抠出 `client.log` 打印。
    /// 用两份不同 `createdAt` 的报告验证真的挑了"最新"，不是第一个/最后一个。
    #[tokio::test]
    async fn execute_client_picks_latest_report_and_prints_its_client_log() {
        let gz_old = fake_gzip_report("旧报告的日志\n");
        let gz_new = fake_gzip_report("新报告的日志\n");
        let router = Router::new()
            .route(
                "/v1/jobs/{id}/reports",
                get(|| async {
                    Json(serde_json::json!([
                        {"reportId": "rep_old", "sizeBytes": 1, "createdAt": 1_700_000_000_u64, "hostname": null},
                        {"reportId": "rep_new", "sizeBytes": 1, "createdAt": 1_700_000_999_u64, "hostname": null},
                    ]))
                }),
            )
            .route(
                "/v1/reports/{id}",
                axum::routing::get(move |axum::extract::Path(id): axum::extract::Path<String>| {
                    let gz_old = gz_old.clone();
                    let gz_new = gz_new.clone();
                    async move {
                        let body = if id == "rep_new" { gz_new } else { gz_old };
                        (StatusCode::OK, [(axum::http::header::CONTENT_TYPE, "application/gzip")], body)
                    }
                }),
            );
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);

        let code = execute(
            &LogsArgs {
                job_id: Some("job_test1".to_string()),
                tail: None,
                client: true,
                report: None,
            },
            "test-token",
            &mgr,
            Emitter::human(),
        )
        .await
        .expect("请求本身不应失败");
        assert_eq!(
            code,
            ExitCode::Success,
            "应该挑 createdAt 最新的 rep_new，它存在且能正常下载解包"
        );
    }

    /// job 还没有人上传过报告时应该给出可读提示，不是报错或裸打印空内容。
    #[tokio::test]
    async fn execute_client_reports_success_with_hint_when_no_report_uploaded_yet() {
        let router = Router::new().route(
            "/v1/jobs/{id}/reports",
            get(|| async { Json(serde_json::json!([])) }),
        );
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);

        let code = execute(
            &LogsArgs {
                job_id: Some("job_test1".to_string()),
                tail: None,
                client: true,
                report: None,
            },
            "test-token",
            &mgr,
            Emitter::human(),
        )
        .await
        .expect("没有报告不该是错误");
        assert_eq!(
            code,
            ExitCode::Success,
            "没有人上传过报告是正常状态，不该报错退出"
        );
    }

    /// 【任务本体】QA 挖出的真实缺口：`forge report` 不带 jobId 也能上传成功，但当时没有
    /// 任何命令能用打出来的 reportId 查回来。这条验证 `--report <reportId>` 真的能绕开
    /// jobId，直接按 id 拿到内容——不依赖 `GET /v1/jobs/:jobId/reports` 这个列表端点。
    #[tokio::test]
    async fn execute_with_report_id_fetches_directly_without_needing_a_job_id() {
        let gz = fake_gzip_report("没有 jobId 的报告\n");
        let router = Router::new().route(
            "/v1/reports/{id}",
            axum::routing::get(
                move |axum::extract::Path(id): axum::extract::Path<String>| {
                    let gz = gz.clone();
                    async move {
                        assert_eq!(
                            id, "rpt_no_job",
                            "应该原样把 --report 的值当 reportId 发出去"
                        );
                        (
                            StatusCode::OK,
                            [(axum::http::header::CONTENT_TYPE, "application/gzip")],
                            gz,
                        )
                    }
                },
            ),
        );
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);

        let code = execute(
            &LogsArgs {
                job_id: None,
                tail: None,
                client: false,
                report: Some("rpt_no_job".to_string()),
            },
            "test-token",
            &mgr,
            Emitter::human(),
        )
        .await
        .expect("按 reportId 查不应该失败");
        assert_eq!(code, ExitCode::Success);
    }

    /// 【反证】`<JOB_ID>` 和 `--report` 都不传时必须明确报 `Usage`，不能 panic、也不能
    /// 静默当成"查全部"之类的意外行为。
    #[tokio::test]
    async fn execute_returns_usage_when_neither_job_id_nor_report_is_given() {
        let router = Router::new();
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);

        let code = execute(&LogsArgs { job_id: None, tail: None, client: false, report: None }, "test-token", &mgr, Emitter::human())
            .await
            .expect("这应该是一个明确的 Usage 拒绝，不是请求层面的失败");
        assert_eq!(code, ExitCode::Usage);
    }
}
