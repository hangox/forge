//! 本机错误码 → 「下一步做什么」的一句话（写进 `meta.actionHint`，界面失败卡直接展示）。
//!
//! **为什么不直接用 `cli/failure.rs` 那张表**：那是**另一个命名空间**的码。`failure.rs` 处理
//! 的是 `BuildSnapshotErrorCode`（`RunnerRestarted` / `LeaseExpired` / `ImageFailed`…，manager
//! 与 runner 判定的**构建失败**，类型是枚举、有 `match` 穷尽性保底）；而 `meta.errorCode` 来自
//! 本机的 `ErrorEvent.code`（`BAD_TOKEN` / `PROJECT_NOT_FOUND` / `NO_COMMAND`…，客户端自己判定
//! 的，类型是自由字符串）。两张表都叫"错误码提示"，但**没有一条码重合**——把 A 表的文案套到
//! B 表的码上，得到的是一个说得通却指错方向的建议（§㉞：说了但说错了比不说糟）。
//!
//! **为什么不能直接复用**（结构原因，不是懒得抄）：`ide/` 是被 `cli/` 使用的一层，反向依赖会
//! 成环；而且 `BuildSnapshotErrorCode` 是外部码，本模块的输入是字符串。所以这里按本机码另立
//! 一张，措辞沿用同一套格式（"下一步：…"，能给出命令的就把命令写出来）。
//!
//! ## 维护判据（新增一个本机码时）
//!
//! 这里**不会**因为多了一个码而报错（码是字符串，没有穷尽性检查）。判据是内容层面的：
//! **用户下一步能做什么，能用一句话说清就给提示；说不清就别编** —— 编出来的提示比没有提示
//! 更糟，因为它会被当成"已经给过建议了"。返回 `None` 时界面只显示错误码与原文，那是诚实的。
//!
//! 已经覆盖的码来自本仓 `ErrorEvent` 的产生点（`cli/run.rs`、`cli/attach.rs`、`cli/pull.rs`）。
//! ⚠️ **manager 侧透传的码**（`Rejected.code` 原样进 `ErrorEvent`）不在这里给提示：要写对
//! 必须先读 manager 那边产生它的语义，不能照着码名猜（那条纪律见 `docs/testing/09` §80）。

/// 本机错误码 → 提示。未覆盖的码返回 `None`（见模块头的维护判据）。
pub fn action_hint(code: &str) -> Option<&'static str> {
    Some(match code {
        "NO_COMMAND" => {
            "下一步：把远端命令补全（例如 `./gradlew :app:assembleDebug`），`forge run` 后面必须跟命令"
        }
        "PROJECT_NOT_FOUND" => {
            "下一步：确认当前目录在工程内（需要 `.forge/config.toml` 或 `gradlew`）——界面里发起的构建要在工程根目录"
        }
        "BAD_TOKEN" => {
            "下一步：核对工程 `.forge/config.toml` 里的 `token`（并与 manager 侧该工程的注册状态对照）"
        }
        "INFRA" => {
            "下一步：这是本机/网络侧的问题（不是构建内容）——看 `~/.forge/logs/` 里的客户端日志，或跑一次 `forge report`"
        }
        "JOB_SECRET_UNAVAILABLE" => {
            "下一步：本机没有这次构建的凭据（多半是在别的机器上提交的，或本机 state 被清过）——用 `forge inspect <job_id>` 看远端状态，或重新提交一次"
        }
        "CAPABILITY_ISSUANCE_FAILED" => {
            "下一步：客户端与 runner 的能力握手没建立（常见于两端版本不一致）——把 job id 与两端版本号一起报给运维"
        }
        "LOG_STREAM_INTERRUPTED" => {
            "下一步：日志流断了**不代表构建失败**——用 `forge attach <job_id>` 重新接上，或 `forge logs <job_id>` 看已落盘的日志"
        }
        "CLIENT_AFTER_STALE_EXECUTION" => {
            "下一步：本机的进度落后于远端——`forge attach <job_id>` 从远端拉齐（不要重跑，那会另起一次构建）"
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::action_hint;

    /// 每条提示都得是**祈使句 + 具体动作**，不是复述错误码。这条测试防的是"提示退化成
    /// 一句同义反复"（"下一步：检查错误"这种），那种提示比没有还糟——它让人以为已经给了建议。
    #[test]
    fn hints_are_actionable_not_restatements() {
        for code in [
            "NO_COMMAND",
            "PROJECT_NOT_FOUND",
            "BAD_TOKEN",
            "INFRA",
            "JOB_SECRET_UNAVAILABLE",
            "CAPABILITY_ISSUANCE_FAILED",
            "LOG_STREAM_INTERRUPTED",
            "CLIENT_AFTER_STALE_EXECUTION",
        ] {
            let hint = action_hint(code).unwrap_or_else(|| panic!("{code} 应有提示"));
            assert!(hint.starts_with("下一步："), "{code} 的提示要以「下一步：」开头: {hint}");
            assert!(hint.len() > 20, "{code} 的提示太短，像是复述错误码: {hint}");
        }
    }

    /// 未覆盖的码（含 manager 侧透传码）必须**返回 None**，不许编。
    #[test]
    fn unknown_codes_get_no_hint() {
        for code in ["", "runner_restarted", "SOME_FUTURE_CODE", "LEASE_EXPIRED"] {
            assert!(action_hint(code).is_none(), "{code:?} 不该有提示");
        }
    }
}
