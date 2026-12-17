//! 本机 → manager/relay 连通性自诊断的 client 侧封装（macOS 本地网络隐私策略 LNP 排查）。
//!
//! 判据本体在 [`forge_proto::network_diag`]（runner 启动期自检用的是同一份实现——两边各写
//! 一份的话，同一个现象会得出两种结论而且不会报错）。这里只做三件 client 特有的事：
//!
//! 1. **拿到要探的目标**：relay 列表来自 `GET /v1/devices/me/network-parameters`，对照
//!    目标用 manager 自己的 base URL（**不保证在公网**，见 [`diagnose_current_project`]）。
//! 2. **诚实区分"不适用"与"探过了"**：非 macOS 上这项诊断**不存在**（LNP 是 macOS 专有
//!    机制，Linux 上 `EHOSTUNREACH` 就是真实网络问题），此时返回 `Ok(None)` —— 🔴 **不能
//!    用"跑了一遍、结论是全部可达"来冒充**：那会让调用方（`forge debug network`、
//!    `forge report`）对着一个无从核实的结论说话，而这正是本仓库反复记过的"说了但说错了"。
//! 3. **把结果渲染成一句到处都能复用的文本/JSON**（[`render_diagnosis`]，纯函数）。
//!
//! **性能**：探测本身要发若干个 TCP connect（每个 `PROBE_TIMEOUT` = 3 秒，并发跑，总耗时
//! 约等于最慢的那个）。⇒ 只在**已经确认失败**的路径上调用（`connect_iroh` 的 Err 分支、
//! 用户显式敲的 `forge debug network`、用户显式敲的 `forge report`），不要在成功路径上顺带
//! 跑一遍浪费时间。

use anyhow::Result;
use forge_proto::network_diag::Diagnosis;

use crate::api::ManagerClient;

#[cfg(target_os = "macos")]
use anyhow::Context;
#[cfg(target_os = "macos")]
use forge_proto::network_diag::{self, ProbeTarget};

/// 一次诊断的三种可能——**三态，不是两态**：`None`（平台不适用）与 `Failed`（跑了但没跑成）
/// 必须分得开，否则"本平台没有这个机制"会被读成"探测失败、情况不妙"，或者反过来被读成
/// "探测过了、没问题"。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiagnosisStatus {
    /// 真的跑完了一轮探测，`diagnosis` 里有一个明确结论（可能是"全部可达"，也可能是"疑似 LNP"）。
    Ok,
    /// 当前平台没有这项诊断（非 macOS）——**没有可观测的数据，不是一个结论**。
    Unsupported,
    /// 这项诊断本该能跑，但没跑成（拉 network parameters 失败/被拒、没有可探的目标、…）。
    /// 失败原因本身是有价值的信息，但不构成任何连通性结论。
    Failed,
}

impl DiagnosisStatus {
    /// 对外的字符串 —— **唯一映射点**（`forge debug network --json` 与 UI 端点共用同一份）。
    ///
    /// **刻意不收窄成 bool**（`supported: true/false`）：那样"本平台不支持"与"跑了但失败"会挤进
    /// 同一个取值，而这恰恰是这项诊断最不能让消费方混淆的一对——照那个设计，调用方会把一次
    /// **失败的探测**读成"这台机器上没有这个机制"（`cli/debug.rs` 的模块注释与
    /// `DiagnosisStatus` 的定义都是为这一对写的）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Unsupported => "unsupported",
            Self::Failed => "failed",
        }
    }
}

/// [`render_diagnosis`] 的结果：一句人读文本 + 结构化结论 + 状态。
#[derive(Debug)]
pub struct DiagnosisReport<'a> {
    pub status: DiagnosisStatus,
    /// 只有 `status == Ok` 时才是 `Some`。
    pub diagnosis: Option<&'a Diagnosis>,
    /// 人读文本——**两个消费者（`forge debug network`、`forge report`）共用同一份措辞**，
    /// 不各自再拼一遍（同一结论两处长出两种说法，是把排查者引偏的最省事的办法，§67/§㉞）。
    pub message: String,
}

impl DiagnosisReport<'_> {
    /// 是不是那条"唯一值得在没设 `RUST_LOG` 时也打到 stderr"的强指控。其余三种结论（含
    /// "全部可达"）都只走 `tracing`：全部可达是健康确认，`PartialFailure` 明确不下结论，
    /// 把它们也 `eprintln!` 出去会变成"每次都刷一行没人看的提示"，等于没说。
    pub fn is_suspected_lnp(&self) -> bool {
        matches!(self.diagnosis, Some(Diagnosis::SuspectedLnp { .. }))
    }

    /// 对外的 JSON 形态 `{status, message, diagnosis}` —— **唯一构造点**。
    ///
    /// 两个消费者：`forge debug network --json`（脚本 / AS 插件）与**本机观察台的
    /// `POST /api/jobs/{id}/network-diagnosis`**（`ui/mod.rs`，浏览器消费）。**同一个结论在两处
    /// 长出两种形状**是让消费方按"哪个入口"分别写一遍解析的最省事的办法（§67：同一个动作的
    /// N 个调用点，先让它们形态一致）——所以它在这里，不在任一个调用方里。
    ///
    /// 三态产出**同一个形状**，靠 `status` 区分：`diagnosis` 键**永远在场**（不适用 / 失败时是
    /// `null`），消费方不必先判"键在不在"、再判 JSON 类型（`Diagnosis` 带 `tag = "kind"`，
    /// 有结论时恒是一个对象）。
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "status": self.status.as_str(),
            "message": self.message,
            "diagnosis": self.diagnosis,
        })
    }
}

/// 把一次诊断调用（`Result<Option<Diagnosis>>`）压成 [`DiagnosisReport`]。
///
/// 🔴 **纯函数——不发网络请求、不看当前平台**。这正是关键：`Unsupported` 与 `Failed` 两条
/// 分支在 macOS 上永远走不到（macOS 上 `Ok(None)` 不会出现），如果它们只能在非 macOS 上
/// 测，这两条文案就永远没有测试盯着。做成"吃一个已经拿到的结果"，就可以直接构造
/// `Ok(None)`/`Err(..)` 喂进来，在任何平台上都能断言。
///
/// ⚠️ **`DiagnosisReport` 借用了它吃的那份结果**，所以"能不能直接写成一个表达式"取决于调用方
/// 之后还要不要用这个报告：
/// - **当场消费掉**（`.message` 这类取走 owned String，语句结束就不再引用）⇒ 直接写
///   `render_diagnosis(&diagnose_current_project(..).await).message` 是合法的，
///   `cli/report.rs` 就是这么用的；
/// - **把报告本身绑成变量留着用** ⇒ 必须先把结果绑成一个变量再取引用，否则临时值在语句结束
///   时析构、borrow 逃逸，编译不过（E0716）。
///
/// 换句话说这是 borrow checker 在提醒"报告借用了那个结论"，不是这个写法本身非法
/// （reviewer 指出早期注释把这一条说得太绝对）。
pub fn render_diagnosis(outcome: &Result<Option<Diagnosis>>) -> DiagnosisReport<'_> {
    match outcome {
        Ok(Some(diagnosis)) => DiagnosisReport {
            status: DiagnosisStatus::Ok,
            diagnosis: Some(diagnosis),
            message: forge_proto::network_diag::format_diagnosis_message(diagnosis),
        },
        Ok(None) => DiagnosisReport {
            status: DiagnosisStatus::Unsupported,
            diagnosis: None,
            message: "本平台不支持这项诊断：macOS 本地网络隐私策略（LNP）是 macOS 专有机制，\
                      本机没有它的适用对象——这是「没有可观测的数据」，不是「探测过了、结论是没问题」。"
                .to_string(),
        },
        Err(err) => DiagnosisReport {
            status: DiagnosisStatus::Failed,
            diagnosis: None,
            message: format!("连通性自诊断未能完成：{err:#}（这不构成任何连通性结论）"),
        },
    }
}

/// 探测并归因"本机 → manager/relay"的连通性。
///
/// `Ok(None)` = **本平台没有这项诊断**（见模块头第 2 点）；`Err` = 本该能跑但没跑成。
/// 调用方必须区分处理，不能都当成"没有结论"一句话带过——前者要说清"这里是空白的，不是
/// 通过"，后者要把失败原因带出去。
///
/// 目标的两个来源：
/// - **relay 列表**：`device_network_parameters` 下发的 `relay_urls`。一条都解析不出来的
///   情形按 `Err` 报（"没有可诊断的目标"是一个真实事实，不是 `None`）——**绝不拿对照目标
///   凑一条"结论"出来**：那会给出一个看起来像"检测过了"的读数，而实际上什么都没测。
/// - **对照目标**：manager 自己的 base URL。它是"这台机器的出网到底通不通"的对照物，
///   没有它就无法把"LNP 挡住了局域网"与"整个网络都断了"分开。
///   ⚠️ **不保证它在公网**（manager 完全可以是私网地址，loopback 更天然如此）——所以本文件与
///   `network_diag.rs` 的文案一律只说"对照目标"；"它自己在本地网段时，它连不上证明不了真实
///   网络故障"那一层判断在 `network_diag::diagnose_with_target_locality` 里。
#[cfg(target_os = "macos")]
pub async fn diagnose_current_project(manager: &ManagerClient, project_token: &str) -> Result<Option<Diagnosis>> {
    let parameters = manager
        .device_network_parameters(project_token)
        .await
        .context("获取 network parameters 失败")?
        .map_err(|rejected| anyhow::anyhow!("获取 network parameters 被拒绝: {rejected}"))?;

    let targets = network_diag::probe_targets_from_urls(&parameters.relay_urls);
    if targets.is_empty() {
        anyhow::bail!(
            "manager 下发的 relay 列表为空、或一条都解析不出 host/port（{} 条），没有可诊断的目标",
            parameters.relay_urls.len()
        );
    }

    let public_target = ProbeTarget::from_url(manager.base_url(), manager.base_url());
    if public_target.is_none() {
        // 解析不出来时不能阻断诊断，也不能默认"对照失败"（见 `diagnose_connectivity` 的
        // 文档注释），只记一笔——这里能打出原始 URL，正是把日志放在这一层的原因。
        tracing::debug!(manager_url = manager.base_url(), "LNP 自诊断：manager URL 解析不出 host/port，跳过对照目标");
    }

    Ok(network_diag::diagnose_connectivity(targets, public_target).await)
}

/// 非 macOS：本平台不存在 LNP 这个机制，**不跑任何网络请求、直接返回"不适用"**。
/// 不返回 `Some(AllReachable)` 的理由见模块头第 2 点——那是一个伪造的结论。
#[cfg(not(target_os = "macos"))]
pub async fn diagnose_current_project(_manager: &ManagerClient, _project_token: &str) -> Result<Option<Diagnosis>> {
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造三种输入的小助手——`render_diagnosis` 借用了它吃的那份结果，所以每个用例都必须
    /// 先把它绑成一个变量再取引用（见 `render_diagnosis` 文档注释里的 E0716 说明）。
    fn ok(diagnosis: Diagnosis) -> Result<Option<Diagnosis>> {
        Ok(Some(diagnosis))
    }

    fn unsupported() -> Result<Option<Diagnosis>> {
        Ok(None)
    }

    fn failed(reason: &str) -> Result<Option<Diagnosis>> {
        Err(anyhow::anyhow!(reason.to_string()))
    }

    #[test]
    fn render_diagnosis_of_all_reachable_is_ok_status_not_a_silent_none() {
        let outcome = ok(Diagnosis::AllReachable);
        let report = render_diagnosis(&outcome);
        assert_eq!(report.status, DiagnosisStatus::Ok);
        assert!(!report.is_suspected_lnp(), "全部可达不是需要惊动用户的那条结论");
        assert!(report.message.contains("全部可达"), "文案应该来自 proto 侧那一份（单一来源），实际: {}", report.message);
    }

    /// 【任务本体】`Ok(None)`（平台不支持）**必须**与"结论是全部可达"分开——这条断言的就是
    /// 模块头第 2 点那条纪律本身。反证：把 `Ok(None)` 也映射成 `DiagnosisStatus::Ok`（或让
    /// 它落进 `all_reachable` 的文案）会让这条红。
    #[test]
    fn render_diagnosis_of_none_is_unsupported_and_never_claims_reachability() {
        let outcome = unsupported();
        let report = render_diagnosis(&outcome);
        assert_eq!(report.status, DiagnosisStatus::Unsupported);
        assert!(report.diagnosis.is_none(), "不适用时不该凭空造一个结论出来");
        assert!(!report.is_suspected_lnp());
        assert!(report.message.contains("不支持"), "必须明说本平台不支持，实际: {}", report.message);
        assert!(
            !report.message.contains("全部可达") && !report.message.contains("可达"),
            "不适用绝不能被写成「探过了、没问题」，实际: {}",
            report.message
        );
    }

    #[test]
    fn render_diagnosis_of_error_is_failed_and_carries_the_original_reason() {
        let outcome = failed("获取 network parameters 被拒绝: HTTP 401 UNAUTHORIZED");
        let report = render_diagnosis(&outcome);
        assert_eq!(report.status, DiagnosisStatus::Failed);
        assert!(report.diagnosis.is_none());
        assert!(!report.is_suspected_lnp());
        assert!(report.message.contains("未能完成"), "失败要说清是失败，不是没有结论", );
        assert!(
            report.message.contains("HTTP 401 UNAUTHORIZED"),
            "必须带上底层原因，否则排查者只知道「失败了」而不知道失败在哪一步: {}",
            report.message
        );
        assert!(!report.message.contains("可达"), "失败同样不能被写成连通性结论: {}", report.message);
    }

    /// 三种状态两两不同——用集合大小断言，比手写三对 `assert_ne!` 不容易漏。
    #[test]
    fn three_statuses_are_mutually_distinct() {
        let statuses = [
            render_diagnosis(&ok(Diagnosis::AllReachable)).status,
            render_diagnosis(&unsupported()).status,
            render_diagnosis(&failed("x")).status,
        ];
        let unique: std::collections::HashSet<DiagnosisStatus> = statuses.iter().copied().collect();
        assert_eq!(unique.len(), 3, "三种状态必须互不相同，实际: {statuses:?}");
    }

    /// 只有 `SuspectedLnp` 是"值得在没设 RUST_LOG 时也打到 stderr"的那条——其余三档
    /// 若也 `is_suspected_lnp()` 为真，`connect_iroh` 的失败路径就会在正常机器上刷噪音。
    #[test]
    fn only_suspected_lnp_is_flagged_as_the_loud_one() {
        let suspected_outcome = ok(Diagnosis::SuspectedLnp { failed_relays: vec!["r1".to_string()] });
        let suspected = render_diagnosis(&suspected_outcome);
        assert!(suspected.is_suspected_lnp());
        assert_eq!(suspected.status, DiagnosisStatus::Ok);

        for other in [
            Diagnosis::AllReachable,
            Diagnosis::PartialFailure { failed_relays: vec!["r1".to_string()], total_relays: 2 },
            Diagnosis::RealNetworkIssue { failed_relays: vec!["r1".to_string()], public_target_label: "mgr".to_string() },
        ] {
            let outcome = ok(other);
            assert!(!render_diagnosis(&outcome).is_suspected_lnp());
        }
    }

    /// 【任务本体】非 macOS 上 `diagnose_current_project` 必须是 `Ok(None)` 且**不发任何网络
    /// 请求**——manager 指向一个连不上的地址也一样返回 `Ok(None)`（真发了请求就会是 `Err`）。
    /// 反证：把非 macOS 分支改成去拉 network parameters，这条会红（那个地址连不上）。
    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn diagnose_current_project_is_ok_none_on_non_macos_without_touching_the_network() {
        let manager = ManagerClient::new("http://127.0.0.1:0");
        let outcome = diagnose_current_project(&manager, "proj-token").await.expect("不适用不该是一个错误");
        assert!(outcome.is_none(), "非 macOS 上这项诊断不存在，必须返回 None 而不是某个结论");
    }

    /// 【任务本体，macOS 侧】端到端走一遍**真实**的目标组装：假 manager 下发两条 relay URL +
    /// 一条解析不出来的，`diagnose_current_project` 必须真的去探那两条、并给出一个结论
    /// （而不是 `None`/`Err`）。
    ///
    /// ⚠️ 诚实边界：这里断言的是"目标组装与调用链真的接通了、返回了一个 `Some` 结论"，
    /// **不**断言结论内容——结论取决于本机此刻的真实网络状态（探针打的是 localhost 端口），
    /// 那不是被测代码能决定的。结论分类本身由 `forge-proto::network_diag` 的纯函数测试覆盖。
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn diagnose_current_project_probes_the_relays_from_parameters_and_returns_a_conclusion() {
        use crate::api::test_support::spawn;
        use axum::{Router, routing::get};

        let router = Router::new().route(
            "/v1/devices/me/network-parameters",
            get(|| async {
                axum::Json(serde_json::json!({
                    "alpn": "forge/data/1",
                    "capabilityKeys": [],
                    "dataPlaneWireVersion": 1,
                    "endpointAddressTtlSeconds": 120,
                    "relayUrls": ["http://127.0.0.1:1/", "http://127.0.0.1:2/", "这不是一个 URL"],
                }))
            }),
        );
        let base = spawn(router).await;
        let manager = ManagerClient::new(base);

        let outcome = diagnose_current_project(&manager, "proj-token").await.expect("假 manager 下发的参数应该能被解析");
        assert!(outcome.is_some(), "macOS 上跑完必须有一个结论（`None` 只表示本平台不支持）");
    }

    /// 【任务本体，macOS 侧】relay 列表为空时是 `Err`（"没有可诊断的目标"是一个真实事实），
    /// **不是** `Ok(None)`——后者专属"本平台不适用"，混用会让排查者以为这台机器是 Linux。
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn diagnose_current_project_errors_when_there_is_no_probe_target_at_all() {
        use crate::api::test_support::spawn;
        use axum::{Router, routing::get};

        let router = Router::new().route(
            "/v1/devices/me/network-parameters",
            get(|| async {
                axum::Json(serde_json::json!({
                    "alpn": "forge/data/1",
                    "capabilityKeys": [],
                    "dataPlaneWireVersion": 1,
                    "endpointAddressTtlSeconds": 120,
                    "relayUrls": [],
                }))
            }),
        );
        let base = spawn(router).await;
        let manager = ManagerClient::new(base);

        let err = diagnose_current_project(&manager, "proj-token").await.expect_err("没有可探目标时应该是 Err，不是 Ok(None)");
        assert!(format!("{err:#}").contains("没有可诊断的目标"), "报错要说清是「没有目标」而不是别的: {err:#}");
    }
}
