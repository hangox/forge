//! `forge capabilities --output json` 的唯一握手结构（对齐 `ide-protocol/src/common.ts`）。
//!
//! 语义（05-CLI与IDE协议.md §三）：
//! - `clientVersion` **只作展示/诊断**，插件兼容性判定绝不能拿它当硬依据——它真相源是 git
//!   tag（`build.rs` 的 `FORGE_VERSION`），会随整仓 tag 走，不反映组件级变更。
//! - `ideProtocolVersion` + `features` 才是兼容性真相。
//! - features 9 个枚举值，不得重复（`IdeFeature` 是枚举，重复在类型层面就不可能）。

use serde::{Deserialize, Serialize};

/// CLI↔IDE 协议版本。与 `IDE_PROTOCOL_VERSION`（TS 侧）字面一致，两端各自维护、
/// 靠 capability fixture 往返测试钉住（见下方测试）。
///
/// 🔴 2026-09-08：1 → 2（docs/design/28 统一钩子，新增 `hook_step_started`/
/// `hook_step_finished` 两类事件，见 `ide/events.rs`）。用户明确决定"目前的激进开发阶段，
/// 不考虑向前兼容性"——这不是可选升级：所有仍按 v1 握手的既有 Android Studio 插件安装，
/// 下一次连接会在 `capabilityHandshake` 校验这个字面量的一步直接失败退出，不会尝试兼容
/// 解析新事件、也不会静默忽略它们。这是已知且接受的后果（`ForgeCliEventParser.kt` 的
/// `KNOWN_EVENT_NAMES` 白名单是 fail-closed 设计，未知事件让整条 NDJSON 解析当场终止——
/// 这正是这次选择"提升版本号"而不是"复用现有事件类型"的原因：让旧插件在握手这一步就
/// 干净拒绝，而不是让它带着一份不完整的事件理解继续跑）。插件侧协议升级由另一条线
/// （as-plugin）协调，不在本次 forge CLI 契约层改动范围内。
pub const IDE_PROTOCOL_VERSION: u64 = 2;

/// 9 个 feature 枚举值（05 §三握手示例的顺序，插件按此集合判定兼容性）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IdeFeature {
    #[serde(rename = "build.ndjson")]
    BuildNdjson,
    #[serde(rename = "inspect.json")]
    InspectJson,
    #[serde(rename = "attach.ndjson")]
    AttachNdjson,
    #[serde(rename = "jobs.json")]
    JobsJson,
    #[serde(rename = "cancel.json")]
    CancelJson,
    #[serde(rename = "cancel.force.json")]
    CancelForceJson,
    #[serde(rename = "logs.ndjson")]
    LogsNdjson,
    #[serde(rename = "pull.ndjson")]
    PullNdjson,
    #[serde(rename = "artifacts.local-path")]
    ArtifactsLocalPath,
}

/// 握手结构。`features` 存字符串——`IdeFeature` 是类型层防重复的手段，序列化时我们只需要
/// 稳定的字符串数组；反向用 `IdeFeature` 收（反序列化 fixture）会重复维护 rename 映射。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityHandshake {
    pub client_version: String,
    pub ide_protocol_version: u64,
    pub features: Vec<String>,
}

/// 全部 9 个 feature 的字符串形式（05 §三示例顺序）。
///
/// 本轮统一钩子未新增 feature：这 9 项各自门禁的是"某条命令/输出模式能不能用"
/// （`build.ndjson`、`pull.ndjson` 等），不是"某条已开放的流里会出现哪些事件类型"。
/// hook_step_started/finished 只会出现在已经因 `pull.ndjson`（client.after）而开放的流里，
/// 是否出现取决于工程 task 有没有配置 hooks，不是 IDE 需要提前握手声明的能力开关；真正的
/// 兼容性信号是 `IDE_PROTOCOL_VERSION` 本身。若未来某个钩子相关能力需要 IDE 主动探测
/// "这个 CLI 支不支持某种钩子用法"（而不是"这次调用有没有配置钩子"），再补 feature，
/// 不要现在预先占位。
pub fn all_features() -> Vec<String> {
    [
        "build.ndjson",
        "inspect.json",
        "attach.ndjson",
        "jobs.json",
        "cancel.json",
        "cancel.force.json",
        "logs.ndjson",
        "pull.ndjson",
        "artifacts.local-path",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

/// 必需 feature（缺任一项插件整体禁用 Run/Debug）。
pub fn required_run_features() -> Vec<String> {
    [
        "build.ndjson",
        "inspect.json",
        "attach.ndjson",
        "cancel.json",
        "pull.ndjson",
        "artifacts.local-path",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn capability_fixture_round_trips_exactly() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../ide-protocol/fixtures/valid/capability-v2-full-feature-set.json");
        let raw = std::fs::read_to_string(&path).expect("capability fixture 必须存在");
        let original: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let hs: CapabilityHandshake = serde_json::from_str(&raw).expect("应反序列化成功");

        assert_eq!(hs.ide_protocol_version, IDE_PROTOCOL_VERSION);
        assert_eq!(hs.features, all_features(), "features 集合/顺序与 05 §三 漂移");
        assert_eq!(
            hs.features.len(),
            9,
            "9 个 feature，不得重复、不得增删"
        );

        let round: serde_json::Value = serde_json::to_value(&hs).unwrap();
        assert_eq!(round, original, "capability 往返不等——与 TS 侧漂移");
    }
}
