//! `PullResult`——一次 `forge pull` 成功之后"到底产出了什么"的稳定描述
//! （docs/design/28 §五.1）。**只在拉取会话整体成功时构造**——`cli::pull::execute_inner`
//! 里任何一个 artifact 失败都会提前返回 `None`，不会走到这里；client.after 的前置条件
//! 本来就是"远端成功、最终清单全部拉回并校验后"，失败场景不需要（也不该有）这个类型的
//! 实例。
//!
//! 在这之前，`cli/pull.rs:80` 只返回 `ExitCode`——client.after 需要真实产物清单
//! （relativePath/kind/size/digest）去构造 context.json 的 `artifacts[]`，不能"exit0 后
//! glob 共享目录猜本次产物"（28 号原话）。

use sha2::{Digest, Sha256};

use crate::hooks::context::ArtifactRef;

/// 一次成功 pull 的产出描述。
#[derive(Debug, Clone, PartialEq)]
pub struct PullResult {
    pub job_id: String,
    /// 2026-09-08 复核 F11："pull exit0 不等于远端成功"——旧实现只要 job_secret/runner/
    /// artifacts 三样都在就当成 Success，从不检查 `snapshot.status`，`client.after` 的
    /// `context.preceding_result.status` 还硬编码成字面量 `"succeeded"`（不看这个字段）。
    /// 一个真实状态是 Failed/Expired/Canceled、但仍然带着（部分/陈旧）产物记录的 job，
    /// 会被当成"远端成功、可以跑 client.after"处理，钩子照跑不误。这个字段如实记住
    /// manager 上报的远端状态，`run_client_after_hook` 据此在执行任何钩子之前把关
    /// （见该函数文档注释）——**不影响普通 `forge pull`（无 `--task`）的既有行为**：
    /// 那条路径本来就允许拉取任意状态 job 的产物（比如调试一个失败构建留下的部分产物），
    /// 这个字段只被 client.after 的前置检查消费，不在这里加一道全局的"非 succeeded 就拒绝
    /// 下载"的门（那会是比这次要修的问题更大的行为变化，不在这次修复范围）。
    pub status: forge_proto::generated::build_snapshot::BuildSnapshotStatus,
    /// 🔴 措辞更正（team-lead 复核指出）：**manager 侧确实有 executionId 这个概念**——
    /// 是它自己的核心不变量之一（`manager/src/core/model/invariants.ts:52,58`：
    /// `assigned`/`running` 状态的 job 必有非空 `executionId`；`waiting` 状态必为空）。
    /// 只是它**没有通过 `BuildSnapshot` 暴露给 client**——`schema/BuildSnapshot.json`
    /// 的顶层字段列表里没有它，client 从这个接口拿不到真值。恒为 `None`，不是"这个概念
    /// 不存在所以编不出来"，是"存在但这条接口没给我，不能猜一个假的"：跟 context.json
    /// 契约"尚未产生或无权威值时 null，绝不编占位 ID"（见 `hooks/context.rs` 文件头）
    /// 同一原则，只是原因更精确——**这是一个可以补的缺口，不是设计把一个不存在的字段
    /// 写进了契约**。哪天 manager 把它加进 `BuildSnapshot`，这里就能填真值。
    pub execution_id: Option<String>,
    /// 本次成功拉取的产物集合的内容摘要，见 [`compute_manifest_digest`]。客户端自己算的，
    /// 不是 manager 下发的字段——manager 从不知道"这次到底拉到了本地哪些文件"。
    pub manifest_digest: String,
    pub artifacts: Vec<ArtifactRef>,
}

/// 按 [`ArtifactRef::relative_path`] 排序后逐条摘要 `relativePath\0digest\n`，整体 sha256——
/// 排序保证同一个产物集合无论下载顺序如何都得到同一个摘要（差量/全量/APK 分片等路径的
/// 完成顺序不保证跟 manager 下发的 `artifacts[]` 顺序一致，这里独立排一次，不依赖调用方
/// 传入顺序）。`\0` 分隔避免路径拼接产生的边界歧义（当前平台/schema 都不允许路径含 NUL，
/// 多一层保险不算过度设计——同类分隔符踩坑参见本仓库 §52 的教训）。
pub fn compute_manifest_digest(artifacts: &[ArtifactRef]) -> String {
    let mut sorted: Vec<&ArtifactRef> = artifacts.iter().collect();
    sorted.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    let mut hasher = Sha256::new();
    for a in sorted {
        hasher.update(a.relative_path.as_bytes());
        hasher.update(b"\0");
        hasher.update(a.digest.as_deref().unwrap_or("").as_bytes());
        hasher.update(b"\n");
    }
    format!("sha256:{:x}", hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::context::ArtifactKind;

    fn artifact(relative_path: &str, digest: &str) -> ArtifactRef {
        ArtifactRef {
            id: format!("art_{relative_path}"),
            relative_path: relative_path.to_string(),
            path: format!("/tmp/{relative_path}"),
            kind: ArtifactKind::File,
            size: 123,
            digest: Some(digest.to_string()),
        }
    }

    #[test]
    fn compute_manifest_digest_与顺序无关_只与内容有关() {
        let a = artifact("flavorA/app.apk", "aaa");
        let b = artifact("flavorB/app.apk", "bbb");
        let forward = compute_manifest_digest(&[a.clone(), b.clone()]);
        let backward = compute_manifest_digest(&[b, a]);
        assert_eq!(forward, backward, "同一个产物集合无论传入顺序如何，摘要必须相同");
        assert!(forward.starts_with("sha256:"));
    }

    #[test]
    fn compute_manifest_digest_内容不同则摘要不同() {
        let a = compute_manifest_digest(&[artifact("app.apk", "aaa")]);
        let b = compute_manifest_digest(&[artifact("app.apk", "bbb")]);
        assert_ne!(a, b, "digest 变了，manifest_digest 不能保持不变（反证：不能是只哈希路径的更笨实现）");
    }

    #[test]
    fn compute_manifest_digest_空集合有确定摘要不会panic() {
        let empty = compute_manifest_digest(&[]);
        assert!(empty.starts_with("sha256:"));
    }
}
