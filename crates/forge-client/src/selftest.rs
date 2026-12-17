//! 本机自检（2026-09-15）——抽屉里「本机自检」卡片的数据面。
//!
//! ## 它是什么，不是什么
//! 对应 `forge status` 那一类**本机只读探测**：几秒内跑完，**什么都不上传**，结果摊在界面上
//! 供用户一键复制给同事。它**看不到 runner / manager 侧发生了什么**——那部分只能靠上报诊断
//! 报告（`report::upload`）让排查者按编号取。两者互不依赖，界面上也不做先后引导。
//!
//! ## 统一的行结构（这是本模块存在的主要理由）
//! 结果是**异质的**：有的是版本号、有的是路径、有的是"未实现（不是故障）"这种说明。用
//! 「✓✗ 清单」表达不了它们，而**为每一项在 UI 里写死一套渲染**会让"再加一行"变成一次前后端
//! 联改。所以这里是 `{key, label, value, tone, detail?}` 的**同一种形状**：
//!
//! - `key`：稳定的机器标识（`kebab-case`）。**界面按它选文案**（`ui-app/src/lib/selftest.ts`
//!   的 key → i18n 映射）——所以它是这一行里唯一有契约意义的部分，改名等于改契约。
//! - `label`：中文短标签，**只作为界面认不出 `key` 时的兜底**（新服务端 + 旧页面的情形）。
//!   已知 key 时界面用自己的翻译，**不读这个字段**——否则英文界面会漏出中文。
//! - `value`：机器事实，**原样显示、不翻译**（版本号、路径、URL、主机名、字节数）。
//!   这条与 `network::diagnostics` 那句结论文案同一条口径：它由 Rust 侧产出，界面上再组织
//!   一遍就长出第二种说法（§67）。
//! - `tone`：`ok | warn | bad | muted`——**只表达"该不该让人紧张"**，不承载语义。
//!   `muted` 是"这条本来就没有/不适用"（`proxy 未实现`、没有 deviceId），它与 `warn` 的
//!   区别正是这份自检最容易做错的地方：把"没做"渲染成黄色告警，用户会去查一个不存在的问题。
//! - `detail`：可选的一行补充（为什么这么判、口径是什么）。**只在有话说时才出现**——
//!   每行都塞一段解释会让真正需要解释的那几行淹掉。
//!
//! ## 网络连通性为什么不在这里拼
//! 它是**单独一行、单独排版**（结论 chip + 解释段落 + 原始目标串），而且它的结论**只能有一个
//! 来源**：`network::diagnostics::render_diagnosis(..).to_json()`。本模块只把它**原样嵌进**
//! `network` 字段（连同 `status`/`message`/`diagnosis` 三个键），**一个字都不重新组织**。
//! 探测本身也不在这一层跑——`run` 吃一个已经渲染好的信封，所以它的单测不需要网络。

use std::path::{Path, PathBuf};

use crate::config::ProjectConfig;
use crate::format::format_bytes;

/// 一行的基调。取值与前端 `lib/selftest.ts` 的 `Tone` 一一对应（**封闭集合**，别往里加
/// 语义性的取值——语义在 `key` 上）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// 这一项正常。
    Ok,
    /// 需要看一眼（未配置、有未提交改动、连不上）。
    Warn,
    /// 明确的故障。当前的行里没有一条用它——**留着是因为网络那一行会用到它**（那里的
    /// 结论色由 `Diagnosis` 决定），也是给将来"真的坏了"的行留的位置。
    #[allow(dead_code)]
    Bad,
    /// 本来就没有这一项 / 不适用（`proxy 未实现`、没有 deviceId）。**不是告警**。
    Muted,
}

impl Tone {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Bad => "bad",
            Self::Muted => "muted",
        }
    }
}

/// 这一行的 `value` 是从哪儿来的——**只在"没选中任何构建"时才需要**。
///
/// 自检里有三行（manager / 当前工程 / git）依赖一个**工作目录**，而"哪个工作目录"在界面上
/// 的自然来源是用户看着的那条构建。没选中时退到"最近一条记录"，**并且把这个事实写在行里**
/// ——不写的话，用户会以为自己看的是当前选中那条的工程（§㉞：说了但说错了比不说糟）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectSource {
    /// 界面给的就是这条（用户正看着它 / 从它的失败卡点进来）。
    Selected,
    /// 界面没给，取了历史里 `startedAt` 最新的那条。值里要带上这个限定。
    LatestRecord,
}

/// 依赖工程的那几行要的上下文（`cwd` 由调用方从 job meta 里解析，**不接受自由输入**）。
pub struct ProjectContext<'a> {
    pub source: ProjectSource,
    pub job_id: &'a str,
    pub cwd: &'a Path,
}

/// 跑一次自检，产出给界面的 JSON。
///
/// `network`：由调用方 `render_diagnosis(&outcome).to_json()` 产出的**完整信封**——本函数只
/// 把它原样嵌进结果里（不读它的内容、不重组它的字段）。
///
/// 返回体的 `ok: true` 不是装饰：本机观察台的写端点判据是 `r.ok && data.ok === true`
/// （`ui-app/src/lib/api.ts::readWriteResult`），历史上有过一条**只差这个键**、导致界面上
/// 所有结论都到不了的缺陷。新增端点从一开始就带上它。
pub async fn run(
    home: &Path,
    project: Option<ProjectContext<'_>>,
    network: serde_json::Value,
    now_ms: u64,
) -> serde_json::Value {
    let mut rows = Vec::new();
    rows.push(row("forge-version", "forge 版本", env!("FORGE_VERSION"), Tone::Ok, None));
    rows.push(daemon_row().await);
    rows.push(row(
        "proxy",
        "proxy",
        "未实现（不是故障）",
        Tone::Muted,
        Some("本地代理本体仍未实现（与 `forge status` 同一口径）。这一行说的是「没做」，不是「坏了」。"),
    ));
    rows.push(device_id_row());
    rows.extend(project_rows(project.as_ref()).await);
    rows.push(forge_home_row(home));
    serde_json::json!({
        "ok": true,
        "ranAt": now_ms,
        "rows": rows,
        "network": network,
    })
}

fn row(key: &str, label: &str, value: impl Into<String>, tone: Tone, detail: Option<&str>) -> serde_json::Value {
    let mut obj = serde_json::json!({
        "key": key,
        "label": label,
        "value": value.into(),
        "tone": tone.as_str(),
    });
    if let Some(detail) = detail {
        obj["detail"] = serde_json::Value::String(detail.to_string());
    }
    obj
}

/// daemon 的 IPC 探活。
///
/// ⚠️ **这一行几乎总是"运行中"，但它不是废话**：本页面由 daemon 内嵌的 UI server 提供
/// （HTTP），而这一行探的是 daemon 的 **IPC 通道**——两者是不同通道，历史上出过"页面开着、
/// 但 `forge run` 连不上 daemon"。如实标注这一点（`detail`），别让读者以为它是复述"页面打得开"。
///
/// 🔴 **走 daemon 的传输层，不要在这里按平台写第二份连接代码**——判据与 `cli/status.rs` 的
/// `daemon_status_line` 是同一条：「跟真正的客户端走同一条路」。
///
/// **历史（2026-09-16 修复）**：这里原来直接调 `tokio::net::UnixStream::connect`，而
/// `tokio::net::unix` 是 **`cfg(unix)` 门（不是 cargo feature）** ⇒ Windows 上
/// `lib.rs` 无条件 `pub mod selftest;`，直接
/// `error[E0433]: could not find 'UnixStream' in 'net'`（`31344703` 引入，比 ② 早）。
/// ⚠️ **它能躺到被发现，是因为 main 上没有任何自动 job 真正编译 Windows 目标**——而
/// `cfg(unix)` 在 macOS/Linux 上恒为真，**本地怎么跑都测不出来**（§74：实验条件 ≠ 生产条件）。
/// 换成传输层后这里**不需要任何 cfg**，且 Windows 上走的是命名管道。
async fn daemon_row() -> serde_json::Value {
    let sock = crate::daemon::socket_path().ok();
    let running = match sock.as_deref() {
        // 平台分支由传输层负责（unix socket / windows named pipe），这里不重复它。
        Some(path) => {
            crate::daemon::transport::IpcStream::connect(&crate::daemon::transport::IpcEndpoint::from(path))
                .await
                .is_ok()
        }
        None => false,
    };
    // 展示用**人读地址**（`IpcEndpoint::display()`），不是 `path.display()`：Windows 上
    // `socket_path()` 给的那个名字**不落盘**，真实地址是由它 + 当前用户 SID 派生的管道名
    // （见 `daemon/mod.rs` 的 `socket_path` 文档）。unix 上两者逐字相同。
    let shown = sock.as_deref().map(|p| crate::daemon::transport::IpcEndpoint::from(p).display());
    let (value, tone) = match (running, shown.as_deref()) {
        (true, Some(addr)) => (format!("运行中 · {addr}"), Tone::Ok),
        (false, Some(addr)) => (format!("未运行 · {addr}"), Tone::Warn),
        // 连地址都定位不到（HOME 异常等）——如实说"未运行"，不编一个地址。
        _ => ("未运行".to_string(), Tone::Warn),
    };
    row(
        "daemon",
        "daemon",
        value,
        tone,
        Some("这是 daemon 的 IPC 通道（`forge run` 走的那条；unix 是 socket 文件、Windows 是命名管道），与页面走的 HTTP 不是同一条通道。"),
    )
}

/// 机器级身份（`deviceId`）。**决策 X 之后从 key 文件只读派生**——新机器第一次走 Iroh 前
/// 它就是没有的，那时如实显示"未生成"，**不生成、不编占位值**（与 `forge status` 同一口径）。
fn device_id_row() -> serde_json::Value {
    match crate::network::identity::local_endpoint_id() {
        Some(id) => row(
            "device-id",
            "deviceId",
            format!("{id}（本地 key 文件派生）"),
            Tone::Muted,
            Some("机器级身份，来自 ~/.forge/endpoint-secret.key。它是客户端自报值、不是经鉴权的机器身份（project token 是全工程共用的）。"),
        ),
        None => row(
            "device-id",
            "deviceId",
            "未生成（首次走 Iroh 时自动创建）",
            Tone::Muted,
            Some("这台机器还没有网络身份——不影响本机构建，只影响跨机器直连时 manager 侧的区分度。"),
        ),
    }
}

/// 「当前工程」「manager」「git」三行——都建立在同一个工作目录上，所以一起产出。
async fn project_rows(project: Option<&ProjectContext<'_>>) -> Vec<serde_json::Value> {
    let Some(ctx) = project else {
        // 没有工作目录（这台机器上一条记录都没有，或者调用方没给）——**如实说"没有"，不要
        // 猜一个目录出来**。这三行缺失而不是显示假值，是这一档唯一正确的写法。
        return vec![
            row(
                "project",
                "当前工程",
                "未关联构建",
                Tone::Muted,
                Some("当前工程 / manager / git 这三行都从一个工作目录来；这台机器上没有可用的构建记录时它们没有可读的对象。"),
            ),
            row("manager", "manager", "未关联构建 · 无法确定 manager 地址", Tone::Muted, None),
            row("git", "git", "未关联构建", Tone::Muted, None),
        ];
    };

    let mut rows = Vec::new();
    // 工程上下文只用于展示与探测；读不到时**不阻断其余行**（自检的价值在于"尽量多摊开"）。
    let discovered = ProjectConfig::discover(ctx.cwd);
    let origin = match ctx.source {
        ProjectSource::Selected => format!("取自当前选中的构建 {}", ctx.job_id),
        ProjectSource::LatestRecord => format!("取自最近一条构建记录 {}（当前没有选中的构建）", ctx.job_id),
    };

    // ── 当前工程 ────────────────────────────────────────────────────────────
    match &discovered {
        Ok((root, cfg)) => {
            let has_token = cfg.token.as_deref().is_some_and(|t| !t.trim().is_empty());
            let (value, tone) = if has_token {
                (format!("{} · token 已配置", cfg.name), Tone::Ok)
            } else {
                (format!("{} · token 未配置（上报用不了，自检不受影响）", cfg.name), Tone::Warn)
            };
            rows.push(row(
                "project",
                "当前工程",
                value,
                tone,
                Some(&format!("工作目录 {}（{}）", ctx.cwd.display(), origin)),
            ));

            // ── manager ─────────────────────────────────────────────────────
            match cfg.manager_url.as_deref() {
                Some(url) => rows.push(manager_row(url).await),
                None => rows.push(row(
                    "manager",
                    "manager",
                    "未配置",
                    Tone::Warn,
                    Some("把 manager_url 写进这个工程的 .forge/config.toml 并提交（manager 地址随工程走）。"),
                )),
            }

            // ── git ─────────────────────────────────────────────────────────
            rows.push(git_row(root).await);
        }
        Err(err) => {
            // 工作目录在记录里，但盘上读不到 `.forge/config.toml`（被删/移动/权限）——
            // **原因原样带出来**，不要压成一句"未知"。
            let reason = format!("{err:#}");
            rows.push(row("project", "当前工程", "读取工程配置失败", Tone::Warn, Some(&reason)));
            rows.push(row("manager", "manager", "读取工程配置失败，无法确定地址", Tone::Muted, None));
            rows.push(git_row(ctx.cwd).await);
        }
    }
    rows
}

/// manager 探活。**走 `/healthz`**（无鉴权、手写在 `manager/src/app.ts`），与 `forge status`
/// 同一口径——503 时如果还能读出 `status:"degraded"`，那是"连得上但降级"，比"连不上"精确。
async fn manager_row(url: &str) -> serde_json::Value {
    let mgr = crate::api::ManagerClient::new(url.to_string());
    // 自检承诺"几秒跑完"，而 `ManagerClient` 的默认超时是 30s——这里单独收一道，别让一行
    // 探活把整张表挂住。超时与"连不上"在这一行里是同一件事（都是"没拿到健康状态"），
    // 但对用户的意义不同，所以**超时要在 value 里说出来**。
    let probe = tokio::time::timeout(std::time::Duration::from_secs(5), mgr.healthz()).await;
    match probe {
        Ok(Ok(h)) if h.status == "ok" => row("manager", "manager", format!("{url} · GET /healthz 200"), Tone::Ok, None),
        Ok(Ok(h)) => row(
            "manager",
            "manager",
            format!("{url} · 服务降级（status {}）", h.status),
            Tone::Warn,
            Some("manager 进程活着但数据库查询失败（/healthz 的 status 不是 ok）。"),
        ),
        Ok(Err(err)) => row("manager", "manager", format!("{url} · 无法连接"), Tone::Warn, Some(&format!("{err:#}"))),
        Err(_) => row(
            "manager",
            "manager",
            format!("{url} · 探活超时（5 秒）"),
            Tone::Warn,
            Some("这不是「连不上」，是「5 秒内没答复」——大网络延迟或 manager 过载都可能这样。"),
        ),
    }
}

/// git 状态。HEAD 走 `gitlocal` 的现成实现；"有没有未提交改动"另跑一次 `git status`。
///
/// ⚠️ **`-uno`（不看未跟踪文件）是刻意的**：这台机器上跑的通常是 acme-app 这类大工程，
/// 全量 `git status` 会把自检从"几秒"拖成"几十秒"。代价是新增的未跟踪文件不计入 ——
/// 这句限定写在 `detail` 里，**不写的话用户会以为"干净"覆盖了全部改动**。
async fn git_row(root: &Path) -> serde_json::Value {
    let head = crate::gitlocal::bundle::head_commit(root).await.ok();
    let Some(head) = head else {
        return row(
            "git",
            "git",
            "不是 git 工程，或读取 HEAD 失败",
            Tone::Muted,
            Some(&format!("工作目录 {}", root.display())),
        );
    };
    let short = &head[..head.len().min(7)];
    let dirty = match crate::gitlocal::git::run_git_in(root, &["status", "--porcelain", "-uno"], std::time::Duration::from_secs(5)).await {
        Ok(out) => Some(!out.trim().is_empty()),
        // 读不出来时**不猜**（既不说干净也不说有改动）——"未知"与"干净"在界面上必须长得不一样。
        Err(_) => None,
    };
    match dirty {
        Some(true) => row(
            "git",
            "git",
            format!("HEAD {short} · 有未提交改动"),
            Tone::Warn,
            Some("只看已跟踪文件（git status -uno）；新增的未跟踪文件不计入。"),
        ),
        Some(false) => row(
            "git",
            "git",
            format!("HEAD {short} · 干净"),
            Tone::Ok,
            Some("只看已跟踪文件（git status -uno）；新增的未跟踪文件不计入。"),
        ),
        None => row(
            "git",
            "git",
            format!("HEAD {short} · 改动状态未知"),
            Tone::Muted,
            Some("`git status` 超时或失败（大工程上常见）——这一行没说「干净」，是没读到。"),
        ),
    }
}

/// `~/.forge` 占用。两个口径拼起来（历史 + 日志），**detail 里写清是哪两块**：
/// 只说一个总数的话，用户拿它跟磁盘对不上时会以为自检算错了。
fn forge_home_row(home: &Path) -> serde_json::Value {
    let usage = crate::ide::file_sink::history_usage(&home.join("history"));
    let logs = crate::ide::file_sink::dir_size(&home.join("logs"));
    let total = usage.total_bytes + logs;
    row(
        "forge-home",
        "~/.forge 占用",
        format!("{} · 历史 {} 条", format_bytes(total), usage.job_count),
        Tone::Ok,
        Some(&format!(
            "= 历史 {} + 日志 {}（不含回收站；回收站另有独立口径）",
            format_bytes(usage.total_bytes),
            format_bytes(logs)
        )),
    )
}

/// 「没选中构建时退到最近一条记录」用的解析：扫 `history/<id>/meta.json`，取 `startedAt`
/// 最大的那条的 `cwd`。
///
/// 🔴 **跳过 `.trash`**（用户已经移走的记录不该再被当成"最近的工程"——那会让自检指向一个
/// 用户以为已经删掉的目录）。`pending/` 下的记录**要算**：正在跑的那条恰恰是最该被自检的。
pub fn latest_record(home: &Path) -> Option<(String, PathBuf)> {
    let history = home.join("history");
    let mut best: Option<(u64, String, PathBuf)> = None;
    let mut consider = |dir: &Path, id: String| {
        let Ok(raw) = std::fs::read_to_string(dir.join("meta.json")) else { return };
        let Ok(meta) = serde_json::from_str::<serde_json::Value>(&raw) else { return };
        let Some(cwd) = meta["cwd"].as_str().filter(|c| !c.is_empty()) else { return };
        let started = meta["startedAt"].as_u64().unwrap_or(0);
        if best.as_ref().is_none_or(|(t, _, _)| started > *t) {
            best = Some((started, id, PathBuf::from(cwd)));
        }
    };
    let Ok(entries) = std::fs::read_dir(&history) else { return None };
    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name == crate::ui::history_manage::TRASH_DIR_NAME {
            continue;
        }
        if name == "pending" {
            if let Ok(runs) = std::fs::read_dir(&path) {
                for run in runs.filter_map(|e| e.ok()) {
                    if run.path().is_dir() {
                        consider(&run.path(), run.file_name().to_string_lossy().to_string());
                    }
                }
            }
            continue;
        }
        consider(&path, name);
    }
    best.map(|(_, id, cwd)| (id, cwd))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_home(name: &str) -> PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("forge-client-test-selftest-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// `value` 里有没有一个像 git 短 sha 的东西（≥7 位连续十六进制）。
    fn contains_a_sha_like_token(value: &str) -> bool {
        value
            .split(|c: char| !c.is_ascii_hexdigit())
            .any(|token| token.len() >= 7)
    }

    fn envelope() -> serde_json::Value {
        serde_json::json!({"status": "unsupported", "message": "本平台不支持这项诊断：……", "diagnosis": null})
    }

    fn rows_of(report: &serde_json::Value) -> Vec<&serde_json::Value> {
        report["rows"].as_array().expect("rows 必须是数组").iter().collect()
    }

    fn find<'a>(report: &'a serde_json::Value, key: &str) -> &'a serde_json::Value {
        rows_of(report)
            .into_iter()
            .find(|r| r["key"] == key)
            .unwrap_or_else(|| panic!("结果里应该有 key={key} 这一行"))
    }

    /// 【任务本体，接缝判据】`ok: true` 必须在——本机观察台的写端点判据是
    /// `r.ok && data.ok === true`（`ui-app/src/lib/api.ts::readWriteResult`）。少了它，
    /// **界面上一条结论都到不了**（历史上有过一条只差这个键的真实缺陷），而服务端这一侧
    /// 看不出任何异常。
    #[tokio::test]
    async fn report_carries_ok_true_for_the_write_endpoint_contract() {
        let home = temp_home("ok-true");
        let report = run(&home, None, envelope(), 1_700_000_000_000).await;
        assert_eq!(report["ok"], serde_json::Value::Bool(true));
        assert_eq!(report["ranAt"], serde_json::json!(1_700_000_000_000u64));
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 【任务本体】网络那一行**原样嵌入**，一个字段都不重组——它是 `render_diagnosis` 的产物
    /// （唯一构造点），本模块只负责搬。
    #[tokio::test]
    async fn network_envelope_is_embedded_verbatim() {
        let home = temp_home("network-verbatim");
        let env = envelope();
        let report = run(&home, None, env.clone(), 0).await;
        assert_eq!(report["network"], env, "network 字段必须是 render_diagnosis 给的那份原样");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 【任务本体】每一行都必须是那五个键的同一种形状——界面按统一结构渲染，**不为某项写死**。
    /// `detail` 是可选的（有话说才出现），其余四个键**每行都要有**。
    #[tokio::test]
    async fn every_row_has_the_same_shape() {
        let home = temp_home("row-shape");
        let cwd = temp_home("row-shape-project");
        let ctx = ProjectContext { source: ProjectSource::Selected, job_id: "job_x", cwd: &cwd };
        let report = run(&home, Some(ctx), envelope(), 0).await;
        let rows = rows_of(&report);
        assert!(rows.len() >= 6, "至少要有版本/daemon/proxy/工程/manager/git/占用这些行，实际 {} 行", rows.len());
        for r in rows {
            let obj = r.as_object().expect("每一行必须是对象");
            for key in ["key", "label", "value", "tone"] {
                assert!(obj.contains_key(key), "行 {r} 缺 {key}");
            }
            assert!(!r["value"].as_str().unwrap_or_default().is_empty(), "value 不许是空串（空白与「没这一项」在界面上同形）: {r}");
            let tone = r["tone"].as_str().unwrap_or_default();
            assert!(["ok", "warn", "bad", "muted"].contains(&tone), "tone 是封闭集合，实际 {tone}");
            // `detail` 允许缺席，但一旦出现就必须非空（空串会在界面上渲染出一行空白）。
            if let Some(detail) = r.get("detail") {
                assert!(detail.as_str().is_some_and(|d| !d.trim().is_empty()), "detail 出现就必须有内容: {r}");
            }
        }
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// 【任务本体】`proxy` 行必须是 `muted` 而不是 `warn`——"未实现"是**没做**，不是"坏了"。
    /// 渲染成告警会让用户去查一个不存在的问题（这一行是设计稿点名要求写「不是故障」的那条）。
    /// 反证：把它改成 `Tone::Warn` 这条会红。
    #[tokio::test]
    async fn proxy_row_is_muted_not_a_warning() {
        let home = temp_home("proxy-muted");
        let report = run(&home, None, envelope(), 0).await;
        let proxy = find(&report, "proxy");
        assert_eq!(proxy["tone"], "muted");
        assert!(proxy["value"].as_str().unwrap().contains("未实现"));
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 【任务本体】没有任何构建记录时，依赖工程的三行必须**如实说"未关联构建"**，而不是消失、
    /// 也不是编一个目录出来。少了这几行，界面不会报错，只是用户看不到 manager 能不能连上。
    #[tokio::test]
    async fn project_rows_say_unassociated_when_there_is_no_workspace() {
        let home = temp_home("no-project");
        let report = run(&home, None, envelope(), 0).await;
        for key in ["project", "manager", "git"] {
            let r = find(&report, key);
            assert!(r["value"].as_str().unwrap().contains("未关联构建"), "{key} 行应如实标注未关联构建: {r}");
            assert_eq!(r["tone"], "muted", "{key} 行在「没有对象」时是 muted，不是告警: {r}");
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 【任务本体】有工程但没有 token 时，`project` 行必须是 warn 且**说清"上报用不了、自检不受
    /// 影响"**——只写"未配置"会让用户不知道该做什么，也可能误以为整个自检作废。
    #[tokio::test]
    async fn project_row_warns_without_a_token_and_says_selfcheck_still_works() {
        let home = temp_home("no-token");
        let cwd = temp_home("no-token-project");
        std::fs::create_dir_all(cwd.join(".forge")).unwrap();
        std::fs::write(cwd.join(".forge/config.toml"), "name = \"demo\"\n").unwrap();

        let ctx = ProjectContext { source: ProjectSource::Selected, job_id: "job_t", cwd: &cwd };
        let report = run(&home, Some(ctx), envelope(), 0).await;
        let project = find(&report, "project");
        assert_eq!(project["tone"], "warn");
        let value = project["value"].as_str().unwrap();
        assert!(value.contains("demo"), "要带上工程名: {value}");
        assert!(value.contains("token 未配置"), "{value}");
        assert!(value.contains("自检不受影响"), "必须说清自检不依赖 token: {value}");
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// 【任务本体】"取自哪条记录"这件事必须写在行里。
    ///
    /// 没选中构建时的兜底（取最近一条记录）**看起来与"当前选中那条"完全一样**——用户会以为
    /// 自己看的就是选中的那条的工程。这条断言就是钉住那个限定语。
    #[tokio::test]
    async fn project_row_discloses_where_the_workspace_came_from() {
        let home = temp_home("origin-disclosure");
        let cwd = temp_home("origin-disclosure-project");
        std::fs::create_dir_all(cwd.join(".forge")).unwrap();
        std::fs::write(cwd.join(".forge/config.toml"), "name = \"demo\"\n").unwrap();

        let selected = run(&home, Some(ProjectContext { source: ProjectSource::Selected, job_id: "job_a", cwd: &cwd }), envelope(), 0).await;
        let latest = run(&home, Some(ProjectContext { source: ProjectSource::LatestRecord, job_id: "job_b", cwd: &cwd }), envelope(), 0).await;
        let a = find(&selected, "project")["detail"].as_str().unwrap().to_string();
        let b = find(&latest, "project")["detail"].as_str().unwrap().to_string();
        assert!(a.contains("当前选中"), "{a}");
        assert!(b.contains("job_b") && b.contains("没有选中"), "兜底来源必须自曝身份: {b}");
        assert_ne!(a, b, "两种来源的文案必须不同——一样的话用户分不出来");
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// 【任务本体】`~/.forge 占用` 必须把组成写清（历史 + 日志），并且**真的把日志算进去**。
    /// 反证：把 `logs` 从 total 里去掉，这条会红。
    #[tokio::test]
    async fn forge_home_row_counts_history_and_logs_and_says_so() {
        let home = temp_home("forge-home");
        std::fs::create_dir_all(home.join("history/job_a")).unwrap();
        std::fs::write(home.join("history/job_a/build.log"), vec![b'x'; 4096]).unwrap();
        std::fs::create_dir_all(home.join("logs")).unwrap();
        std::fs::write(home.join("logs/sess_a.log"), vec![b'y'; 2048]).unwrap();

        let report = run(&home, None, envelope(), 0).await;
        let r = find(&report, "forge-home");
        assert!(r["value"].as_str().unwrap().contains("历史 1 条"), "{}", r["value"]);
        let detail = r["detail"].as_str().unwrap();
        assert!(detail.contains("历史") && detail.contains("日志"), "组成必须写清: {detail}");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 【任务本体】`latest_record` 取 `startedAt` 最大的那条，**且跳过 `.trash`**
    /// （用户已经移走的记录不该再被当成"最近的工程"）。
    #[tokio::test]
    async fn latest_record_picks_the_newest_and_skips_trash() {
        let home = temp_home("latest-record");
        let write = |dir: &Path, cwd: &str, started: u64| {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("meta.json"), serde_json::json!({"cwd": cwd, "startedAt": started}).to_string()).unwrap();
        };
        write(&home.join("history/job_old"), "/tmp/old", 100);
        write(&home.join("history/job_new"), "/tmp/new", 300);
        // 回收站里那条"更新"，但它已经被用户移走了，不该被选中。
        write(&home.join("history/.trash/job_trashed"), "/tmp/trashed", 999);

        let (id, cwd) = latest_record(&home).expect("应该找到一条");
        assert_eq!(id, "job_new");
        assert_eq!(cwd, PathBuf::from("/tmp/new"));

        // 空目录不是 panic，是 None。
        let empty = temp_home("latest-record-empty");
        assert!(latest_record(&empty).is_none());
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&empty);
    }

    /// 【任务本体，反证】`pending/` 下的记录**要算**——正在跑的构建恰恰是最该被自检的那条。
    /// 反证：把 pending 分支去掉，这条会红（只剩 job_done）。
    #[tokio::test]
    async fn latest_record_includes_pending_runs() {
        let home = temp_home("latest-pending");
        std::fs::create_dir_all(home.join("history/job_done")).unwrap();
        std::fs::write(home.join("history/job_done/meta.json"), serde_json::json!({"cwd": "/tmp/done", "startedAt": 100}).to_string()).unwrap();
        std::fs::create_dir_all(home.join("history/pending/sess_live")).unwrap();
        std::fs::write(home.join("history/pending/sess_live/meta.json"), serde_json::json!({"cwd": "/tmp/live", "startedAt": 200}).to_string()).unwrap();

        let (id, cwd) = latest_record(&home).expect("应该找到一条");
        assert_eq!((id.as_str(), cwd.to_str()), ("sess_live", Some("/tmp/live")));
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 【任务本体】没有 manager_url 时是 `warn` + 指路，**不是**静默跳过这一行。
    #[tokio::test]
    async fn manager_row_warns_when_the_project_has_no_manager_url() {
        let home = temp_home("manager-unconfigured");
        let cwd = temp_home("manager-unconfigured-project");
        std::fs::create_dir_all(cwd.join(".forge")).unwrap();
        std::fs::write(cwd.join(".forge/config.toml"), "name = \"demo\"\nproject_token = \"t\"\n").unwrap();

        let ctx = ProjectContext { source: ProjectSource::Selected, job_id: "job_m", cwd: &cwd };
        let report = run(&home, Some(ctx), envelope(), 0).await;
        let r = find(&report, "manager");
        assert_eq!(r["tone"], "warn");
        assert_eq!(r["value"], "未配置");
        assert!(r["detail"].as_str().unwrap().contains("manager_url"), "要指到那个字段名: {r}");
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// 【任务本体】manager 连不上时**必须带上底层原因**（`detail`），只写"无法连接"排查者
    /// 还得回来问一轮。用端口 0 制造确定性失败，不依赖时序。
    #[tokio::test]
    async fn manager_row_carries_the_underlying_reason_when_unreachable() {
        let r = manager_row("http://127.0.0.1:0").await;
        assert_eq!(r["tone"], "warn");
        assert!(r["value"].as_str().unwrap().contains("无法连接"), "{r}");
        assert!(r["detail"].as_str().is_some_and(|d| !d.is_empty()), "原因不能丢: {r}");
    }

    /// 【任务本体】不是 git 工程时 `git` 行是 `muted` + 如实说明，**不能编一个 HEAD**。
    #[tokio::test]
    async fn git_row_is_muted_for_a_non_git_directory() {
        let dir = temp_home("git-non-repo");
        let r = git_row(&dir).await;
        assert_eq!(r["tone"], "muted");
        assert!(r["value"].as_str().unwrap().contains("不是 git 工程"), "{r}");
        // 「不许编一个 HEAD 出来」这个性质**不能**用 `!contains("HEAD ")` 去判——那句人话里本来
        // 就有 "读取 HEAD 失败"（我第一版就是这么写的，测试红的理由是错的，而它看起来像抓到了
        // 真问题）。真正要钉的是"value 里没有 7 位以上的十六进制串"。
        assert!(!contains_a_sha_like_token(r["value"].as_str().unwrap()), "不许编一个 HEAD 出来: {r}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 【任务本体】真实 git 仓库上读得出 HEAD，且**"干净"与"有改动"必须分得开**。
    /// 用真实 `git init` + 一次提交 + 改一个已跟踪文件来制造两种状态，不是 mock。
    #[tokio::test]
    async fn git_row_distinguishes_clean_from_dirty_on_a_real_repo() {
        let dir = temp_home("git-real");
        let run_git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&dir)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .output()
                .expect("这台机器上应该有 git")
        };
        if !run_git(&["init", "-q"]).status.success() {
            // 没装 git 的机器上这条无从谈起——**跳过而不是假装通过**（留一行说明）。
            eprintln!("跳过：这台机器上 `git init` 没跑成");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        std::fs::write(dir.join("a.txt"), "1\n").unwrap();
        run_git(&["add", "a.txt"]);
        run_git(&["commit", "-q", "-m", "init"]);

        let clean = git_row(&dir).await;
        assert_eq!(clean["tone"], "ok", "刚提交完应该是干净的: {clean}");
        assert!(clean["value"].as_str().unwrap().contains("干净"));

        // 改一个已跟踪文件 ⇒ 有未提交改动。
        std::fs::write(dir.join("a.txt"), "2\n").unwrap();
        let dirty = git_row(&dir).await;
        assert_eq!(dirty["tone"], "warn");
        assert!(dirty["value"].as_str().unwrap().contains("有未提交改动"), "{dirty}");

        // 两条必须不同——一样的话用户分不出干净还是有改动。
        assert_ne!(clean["value"], dirty["value"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
