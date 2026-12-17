//! job 终态失败 → 人类可读的「原因 + 下一步」。`forge inspect` 的人类摘要、`forge run`
//! 的终态失败行、`forge attach` 的收尾共用这一处（§67：同一个动作用同一个实现）。
//!
//! 【为什么需要这一层】`BuildSnapshot.errorCode` 是一个协议里已有的**闭集枚举**，但在
//! 2026-09-04 之前整个 `crates/forge-client/` 里对它一次都没有 match 过：
//! `IMAGE_FAILED`（这台 runner 没镜像，重跑同一台必定再败）与 `RUNNER_RESTARTED`
//! （机器半路重启，跟你的代码无关，直接重跑就好）在用户屏幕上都是同一句
//! `✕ 远端构建失败`。用户据此做出的下一个动作（重跑？改配置？找运维？）完全靠猜。
//!
//! 🔴 **分类判据不自创，抄 manager 的**：`manager/src/core/model/picker.ts:85-90` 已经把
//! "哪些码是机器侧事实、换一台就有救"钉成了一个集合，并且调度侧**已经按它换机器**。客户端
//! 这段话如果跟那个集合不一致，就会出现"调度做了 A，界面告诉你去做 B"——两条路径对同一个
//! 事实各说一套，正是 §㉞ 要防的。所以本文件的「换机器有用/没用」逐条对齐 picker 的注释。
//!
//! ⚠️ 这里**不解读 `error` 文本**。runner 侧刻意没对 docker 的 stderr 做二次解读
//! （`picker.ts:62`「区分的依据只能是结构化的 errorCode，不能去匹配错误文本」），客户端这层
//! 更不该猜——猜错会把"改配置"的建议贴在一次纯粹的网络抖动上。原文照抄出来给人看，
//! 判断依据只用有码的那些。

use forge_proto::generated::build_snapshot::{
    BuildSnapshot, BuildSnapshotErrorCode, BuildSnapshotRunnerPhase, BuildSnapshotStatus,
};

/// 一次终态里跟「为什么失败」有关的那几个字段，从 `BuildSnapshot` 摘出来。
///
/// 🔴 **owned 而不是借用**：`forge run`/`attach` 要在等循环退出**之后**才渲染这几行，
/// 那时候快照已经出了作用域——借版本要么把整个 `BuildSnapshot`（含 `jobSecret`）一路传进
/// 每条收尾路径，要么编译不过。收窄成这三个字段，"后续路径能读到凭据"这件事就从
/// "记得别读"变成结构上读不到。
#[derive(Debug, Clone, Default)]
pub(crate) struct FailureInfo {
    pub error_code: Option<BuildSnapshotErrorCode>,
    pub error: Option<String>,
    pub runner_phase: Option<BuildSnapshotRunnerPhase>,
}

impl FailureInfo {
    pub(crate) fn of(snapshot: &BuildSnapshot) -> Self {
        Self {
            error_code: snapshot.error_code,
            error: snapshot.error.clone(),
            runner_phase: snapshot.runner_phase,
        }
    }
}

/// 失败发生在哪个阶段（runner 上报的执行阶段）。协议没有提供"从 phase 推原因"的依据，
/// 这里只如实翻译阶段名——**不**用它去猜原因。
fn phase_label(phase: &BuildSnapshotRunnerPhase) -> &'static str {
    match phase {
        BuildSnapshotRunnerPhase::ImageBuild => "构建镜像阶段",
        BuildSnapshotRunnerPhase::Running => "构建执行阶段",
        BuildSnapshotRunnerPhase::Collecting => "产物收集阶段",
    }
}

/// 🔴 **原因**（这个码是什么意思、是谁判的）。判据来自 picker.ts 与 reducer.ts 的注释，
/// 逐条标注了出处——不是给枚举值编一段好听的话。
///
/// 没有 `_` 通配臂：协议新增一个 errorCode 时这里**编译失败**，强制有人来回答"这个码该
/// 告诉用户什么"。跟 `cli/exit_codes.rs` 同一套纪律（§㊽：把"忘了处理"从静默变成会响）。
fn reason_of(code: &BuildSnapshotErrorCode) -> &'static str {
    match code {
        // manager 判定（reducer.ts failJob）：runner 进程执行到一半重启了。
        BuildSnapshotErrorCode::RunnerRestarted => "runner 进程在这次构建中途重启了（manager 判定，与你的构建内容无关）",
        // manager 判定（reducer.ts:588）：执行体丢了——runner 活着但报不上来。
        BuildSnapshotErrorCode::ExecutionLost => "这次构建的执行体丢了（manager 判定：runner 没再上报，与构建内容无关）",
        // manager 判定（reducer.ts:229）：租约过期，job 进 expired。
        BuildSnapshotErrorCode::LeaseExpired => "构建租约过期（同步或执行期间 runner 没能续上租约，常见于传输慢或 runner 掉线）",
        // runner 判定：这台机器上取不到构建镜像。picker.ts:66 明确它是 per-runner 事实。
        BuildSnapshotErrorCode::ImageFailed => "这台 runner 上拿不到构建镜像（机器侧事实，不是构建内容问题）",
        // runner 判定：构建声明了 artifacts 但没匹配到产物（exec/mod.rs:676）。
        BuildSnapshotErrorCode::NoArtifact => "构建结束了，但没收集到任何声明过的产物（artifacts 表达式与真实输出路径没对上）",
        // 协议保留码：当前三端都没有产生点（全仓 grep 只出现在 schema/*.json 的枚举里）。
        BuildSnapshotErrorCode::RelayTimeout => "构建流量中继超时（协议里保留的码，当前版本没有产生点）",
        // 同上，保留码。
        BuildSnapshotErrorCode::RelayListenFailed => "构建流量中继监听失败（协议里保留的码，当前版本没有产生点）",
        // runner 判定（exec/mod.rs:364）：声明了 relay 但拿不到数据面会话。
        // ⚠️ picker.ts:106 明写它的常见成因是**客户端没连**——换机器帮不上忙。
        BuildSnapshotErrorCode::NetworkSessionRequired => "这次构建要求走中继，但数据面会话没建起来（多为发起端未在线，不是 runner 坏了）",
        // runner 判定（exec/mod.rs 可写性探针）：workspace 属主/权限与构建容器 uid 不匹配。
        BuildSnapshotErrorCode::WorkspaceNotWritable => "runner 上的 workspace 目录对构建容器不可写（这台机器的部署形态问题，2026-08-28 事故那个形状）",
    }
}

/// 🔴 **下一步**。分三档，与 picker.ts 那个集合严格对齐：
/// ① 机器侧、调度会自动避开 → 直接重跑；② 构建内容侧 → 改东西再重跑；
/// ③ 发起端侧 → 换机器无效，先修连接。
///
/// 「调度会自动避开这台」是**已在 manager 里发生的行为**（`picker.ts` 的
/// `RUNNER_SIDE_ERROR_CODES` 就是干这个的），不是承诺：只有那四个码会触发换机器，
/// 所以这一句只跟在那四个码后面。
fn next_step_of(code: &BuildSnapshotErrorCode) -> Option<&'static str> {
    Some(match code {
        BuildSnapshotErrorCode::RunnerRestarted
        | BuildSnapshotErrorCode::ExecutionLost
        | BuildSnapshotErrorCode::WorkspaceNotWritable => {
            "下一步：直接重新提交一次（调度已把这台机器判为机器侧失败，会避开它）；原文见 forge logs <job_id>"
        }
        // 单独一条臂：与上面那三个同属"机器侧、调度会自动避开"，但**只说这一半会把人引向
        // 无限重跑**——2026-09-04 用 smoke 造的真实 `docker pull` DNS 失败就是这种形态：
        // 镜像地址本身不存在，换一台照样失败。picker.ts:67 自己承认"镜像 tag 真的写错了"
        // 也走这个码，所以"每台都失败就是配置问题"这一半必须由客户端说出来。
        BuildSnapshotErrorCode::ImageFailed => {
            concat!(
                "下一步：直接重新提交一次（调度已把这台机器判为机器侧失败，会避开它）；",
                "**若每台都同样失败，那是镜像地址/tag 本身的问题，重跑不会变好** —— 核对 [images.*] 配置"
            )
        }
        BuildSnapshotErrorCode::LeaseExpired => {
            "下一步：重新提交一次；若反复如此，查这台 runner 的心跳与到 manager 的网络"
        }
        BuildSnapshotErrorCode::NoArtifact => {
            "下一步：核对工程 [run].artifacts 或 --artifact 的 glob 与真实输出路径（构建本身可能已经成功）"
        }
        BuildSnapshotErrorCode::NetworkSessionRequired => {
            "下一步：确认发起端在线（这台机器换掉帮不上忙），或先用 --no-relay 跑一次确认是不是中继问题"
        }
        BuildSnapshotErrorCode::RelayTimeout | BuildSnapshotErrorCode::RelayListenFailed => {
            "下一步：先用 --no-relay 跑一次，区分「中继问题」与「构建问题」，再把 job id 报给运维"
        }
    })
}

/// 终态失败的人类文本（`inspect` 与 `run`/`attach` 的收尾同一份）。
/// 成功/取消时返回空 `Vec`——本函数只负责"为什么没成"，不重复渲染状态行。
pub(crate) fn describe(status: &BuildSnapshotStatus, info: &FailureInfo) -> Vec<String> {
    // 🔴 **只有"这次没成"才需要原因**。调用方之一（`forge inspect`）是无条件调它的，
    // 少了这道闸门，每一条 `succeeded` 的摘要都会多出一行「原因：远端命令以非零退出…」——
    // 那是本文件要避免的那类缺陷（说了但说错了）的镜像版本：**没坏的时候编一段坏的原因**。
    // （这条闸门是我自己写的测试 `succeeded_with_no_error_fields_produces_no_lines` 抓出来的，
    // 一次就红，不是事后想起的。）
    // `Canceled` 也不算失败：原因由调用方用 `canceledByKind/canceledBy` 单独说，见 run.rs。
    if !matches!(status, BuildSnapshotStatus::Failed | BuildSnapshotStatus::Expired) {
        return Vec::new();
    }
    let mut lines = Vec::new();
    // 阶段信息单独一行：它跟 errorCode 是**两个独立事实**（一个是 runner 报的执行阶段，
    // 一个是分类码），并排放着才看得出"码说镜像失败、阶段却说 running"这类矛盾。
    if let Some(phase) = &info.runner_phase {
        lines.push(format!("· 失败阶段：{}", phase_label(phase)));
    }
    match &info.error_code {
        Some(code) => {
            lines.push(format!("· 原因：{code} — {}", reason_of(code)));
            if let Some(step) = next_step_of(code) {
                lines.push(format!("· {step}"));
            }
        }
        // 🔴 没有码 ≠ 没有原因可说。manager 的 `error` 字段（runner 上报的原文）经常还在，
        // 而这一刻用户最容易只看到"失败"两个字。这里明说"客户端没有分类信息"，
        // 并给出唯一诚实的下一步（去看日志），**不**猜原因。
        None => {
            let label = match status {
                BuildSnapshotStatus::Expired => "租约/执行超时（manager 未给出分类码）",
                _ => "远端命令以非零退出（或失败发生在分类之前），客户端这侧没有分类信息",
            };
            lines.push(format!("· 原因：{label}"));
            lines.push("· 下一步：看真实输出定位 —— forge logs <job_id>（失败原因通常只在日志里）".to_string());
        }
    }
    if let Some(text) = info.error.as_deref() {
        // 原始事实照抄，经过判断的文案在上面。§㊵ 那条"探针要打印原始事实"用在用户面上：
        // 只有分类文案时，一旦分类错了用户没有任何东西可以推翻它。
        lines.push(format!("· manager 原文：{text}"));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use forge_proto::generated::build_snapshot::BuildSnapshotStatus as S;

    fn info(
        code: Option<BuildSnapshotErrorCode>,
        error: Option<&str>,
        phase: Option<BuildSnapshotRunnerPhase>,
    ) -> FailureInfo {
        FailureInfo {
            error_code: code,
            error: error.map(str::to_string),
            runner_phase: phase,
        }
    }

    use BuildSnapshotErrorCode as C;
    use BuildSnapshotRunnerPhase as P;

    /// 九个协议码逐个断言"原因"和"下一步"都非空且带得上码名。
    /// 🔴 这条的价值在于**穷举**：新增一个码而忘了在这里加一行，上面 `reason_of` 先编译失败；
    /// 而若有人图省事给 `reason_of` 加了 `_` 通配臂，这条测试会以"该码没有文案"的形式失败
    /// ——两道防线针对的是同一件事的两个逃逸方向。
    #[test]
    fn every_protocol_error_code_gets_a_reason_and_carries_the_raw_code() {
        let all = [
            C::RunnerRestarted,
            C::ExecutionLost,
            C::LeaseExpired,
            C::ImageFailed,
            C::NoArtifact,
            C::RelayTimeout,
            C::RelayListenFailed,
            C::NetworkSessionRequired,
            C::WorkspaceNotWritable,
        ];
        assert_eq!(all.len(), 9, "协议枚举是 9 个码，这里漏了一个就会自欺");
        for code in all {
            let lines = describe(&S::Failed, &info(Some(code), None, None));
            let joined = lines.join("\n");
            let raw = code.to_string();
            assert!(
                joined.contains(&raw),
                "{raw}: 文案必须把协议原码带出来，否则用户截图给运维时对方还得猜是哪个码。实际:\n{joined}"
            );
            assert!(joined.contains("原因："), "{raw}: 必须给出原因，实际:\n{joined}");
            assert!(
                joined.contains("下一步：") || joined.contains("下一步 :"),
                "{raw}: 必须给出下一步，实际:\n{joined}"
            );
            assert!(!joined.contains("原因：\n"), "{raw}: 原因不能是空串");
        }
    }

    /// 🔴 **换机器有用 vs 没用必须分开说**——这是这条文案唯一的行为差别。
    /// 反证：给九个码贴同一句"重跑一次试试"，上一条照样全绿，而这条会红。
    /// 那恰恰是 2026-08-27（runner-linux-3 docker 组）与 2026-08-28（workspace 属主）两次事故里
    /// 用户被"重跑"误导、越重试越粘的真实形状。
    #[test]
    fn switching_machine_is_offered_only_for_codes_the_scheduler_actually_avoids() {
        let runner_side = [C::RunnerRestarted, C::ExecutionLost, C::ImageFailed, C::WorkspaceNotWritable];
        for code in runner_side {
            let joined = describe(&S::Failed, &info(Some(code), None, None)).join("\n");
            assert!(
                joined.contains("调度已把这台机器判为机器侧失败"),
                "{code} 属于 picker.ts 的 RUNNER_SIDE_ERROR_CODES，应说明会自动避开，实际:\n{joined}"
            );
        }
        // 反向：客户端侧的码**不许**暗示换机器。
        let joined = describe(
            &S::Failed,
            &info(Some(C::NetworkSessionRequired), None, None),
        )
        .join("\n");
        assert!(
            joined.contains("换掉帮不上忙"),
            "NETWORK_SESSION_REQUIRED 的成因多为发起端，说换机器是误导，实际:\n{joined}"
        );
        assert!(
            !joined.contains("调度已把这台机器判为机器侧失败"),
            "调度不会因为这个名字换机器，文案就不能承诺换机器，实际:\n{joined}"
        );
    }

    /// 没有 errorCode 时：不许编一个原因，但必须给出诚实的下一步（看日志）。
    #[test]
    fn missing_error_code_says_so_instead_of_inventing_a_reason() {
        let joined = describe(
            &S::Failed,
            &info(None, Some("Command failed with exit code 1"), None),
        )
        .join("\n");
        assert!(joined.contains("没有分类信息"), "必须承认客户端不知道，实际:\n{joined}");
        assert!(joined.contains("forge logs"), "仍要给一条能照抄的下一步，实际:\n{joined}");
        assert!(
            joined.contains("Command failed with exit code 1"),
            "manager 原文必须照抄出来（分类错了，用户还得能自己判断），实际:\n{joined}"
        );
    }

    /// 🔴 `IMAGE_FAILED` 必须**同时**给出"换一台（调度会做）"和"每台都失败就是镜像本身的问题"。
    /// 真实复现（2026-09-04 用 smoke 项目造的一次 `docker pull` DNS 失败）证明只说前者会把人
    /// 引向无限重跑——`picker.ts:67` 自己也承认"镜像 tag 真的写错了"会走这个码。
    #[test]
    fn image_failed_offers_both_the_scheduler_retry_and_the_permanent_cause() {
        let joined = describe(&S::Failed, &info(Some(C::ImageFailed), None, Some(P::ImageBuild))).join("\n");
        assert!(joined.contains("调度会把这台判为机器侧失败") || joined.contains("避开它"), "实际:\n{joined}");
        assert!(joined.contains("每台都同样失败"), "必须也给出『换机器没用』的那一半，实际:\n{joined}");
        assert!(joined.contains("[images."), "要指到能改的地方，实际:\n{joined}");
    }

    /// 阶段与码是两条独立事实，都要在。
    #[test]
    fn runner_phase_is_reported_alongside_the_code_not_merged_into_it() {
        let joined = describe(
            &S::Failed,
            &info(Some(C::ImageFailed), None, Some(P::ImageBuild)),
        )
        .join("\n");
        assert!(joined.contains("失败阶段：构建镜像阶段"), "实际:\n{joined}");
        assert!(joined.contains("IMAGE_FAILED"), "实际:\n{joined}");
    }

    /// 成功终态不该被这个函数渲染出失败文案（调用方靠它决定是否附行）。
    #[test]
    fn succeeded_with_no_error_fields_produces_no_lines() {
        assert!(describe(&S::Succeeded, &info(None, None, None)).is_empty());
    }
}
