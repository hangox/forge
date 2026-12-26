//! 产物下载清单：`GET /v1/jobs/:id/artifacts/:index`（docs/runner/02）要能在构建结束、
//! `run_job` 早已返回之后，凭 `job_id` 找到"这次构建的产物在磁盘的哪，`X-Forge-Job-Secret`
//! 应该等于什么"——但这两样东西目前只活在 `run_one` 那次调用的栈帧里：`JobSpec`（含
//! `job_secret`/`workspace`）随 `run_job` 返回就丢弃，`pending_result.rs` 落的
//! `{job_id}.result.json` 一上报成功就删（见该文件文件头），产物收集的结果
//! （`exec::artifacts::collect` 返回的 `Vec<ArtifactsItem>`）从未落过盘。
//!
//! 【这是一个文档没写全的真缺口，不是照抄某处就能补上的】docs/runner/02 只定义了这个端点
//! 的协议形状（鉴权头、200 流式响应、`401 BAD_JOB_SECRET`/`404 ARTIFACT_GONE`），没有交代
//! runner 内部怎么把"构建成功那一刻算出来的东西"活到"CLI 事后来下载"这一刻——这份清单
//! 就是补这个空当的落地设计，命名/落盘方式跟着 `pending_result.rs` 已经验证过的
//! "写临时文件 + 同目录 rename" 原子写模式走，不是另起一套。
//!
//! **只存流式下载真正要用的三样**（`name`/`relative_path`/`size`），不带 `sha256`——
//! sha256 已经在构建结果里报给了 manager/client（`PostJobResultRequest.artifacts[].sha256`），
//! 下载端点自己不需要再核对一遍，装一个没有读者的字段只会在 `-D warnings` 下触发
//! `dead_code: field is never read`，不是"顺手多存一点没坏处"。
//!
//! **清理**：目前没有。docs 原文"产物生命周期跟 workspace"——workspace 回收
//! （`workspaces/report` 端点）还没实现（`api/mod.rs` 文件头已经点名是"后续批次"），
//! 这份清单因此现在也没有对应的清理时机，会跟 workspace 一样无限期留在磁盘上。这不是
//! 假装解决了、也不是这批要顺手解决的范围——等 workspace 回收那批落地，"回收 workspace
//! 时一并删这份清单"应该跟着一起补，这里先如实留白，不编一个假的 TTL 或者主动扫描。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::fs;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ArtifactManifest {
    pub job_secret: String,
    /// workspace 的 src 目录绝对路径——跟 `JobSpec.workspace` 同一个值，`relative_path`
    /// 相对它解析。
    pub workspace: String,
    /// 所属项目 ID：供 `ArtifactBaseStore` 按 `(project_id, sha256)` 严格隔离基线查询，
    /// 绝不跨项目命中。加 `#[serde(default)]` 兼容升级前落盘的旧 manifest JSON（旧清单为空串）。
    #[serde(default)]
    pub project_id: String,
    /// 顺序即 index：下载端点的 `:index` 就是这个 `Vec` 的下标，不单独存一份 index 字段——
    /// 存了反而多一个"必须等于下标"的不变量，天生可能因为将来的改动悄悄破坏。
    pub artifacts: Vec<ArtifactManifestItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ArtifactManifestItem {
    pub name: String,
    pub relative_path: String,
    pub size: u64,
    /// 产物内容 SHA-256（64 位小写 hex），供 Spool 缓存键与基线匹配使用。
    /// 加 `#[serde(default)]` 兼容升级前落盘的旧 manifest JSON。
    #[serde(default)]
    pub sha256: Option<String>,
}

fn path(log_dir: &Path, job_id: &str) -> PathBuf {
    log_dir.join(format!("{job_id}.artifacts.json"))
}

fn tmp_path(log_dir: &Path, job_id: &str) -> PathBuf {
    log_dir.join(format!("{job_id}.artifacts.json.tmp"))
}

/// 原子写（tmp + 同目录 rename），跟 `pending_result::persist` 同一个理由：半截 JSON 比
/// "文件不存在"更难处理（一个会被误判成 500，一个会被正确判成 404 ARTIFACT_GONE）。
pub async fn persist(log_dir: &Path, job_id: &str, manifest: &ArtifactManifest) -> Result<()> {
    fs::create_dir_all(log_dir).await.with_context(|| format!("创建日志目录失败: {}", log_dir.display()))?;
    let raw = serde_json::to_vec_pretty(manifest).context("序列化产物清单失败")?;
    let tmp = tmp_path(log_dir, job_id);
    fs::write(&tmp, raw).await.with_context(|| format!("写入产物清单临时文件失败: job_id={job_id}"))?;
    fs::rename(&tmp, path(log_dir, job_id)).await.with_context(|| format!("重命名产物清单临时文件失败: job_id={job_id}"))
}

/// `Ok(None)`：这个 job 没有（或从未有过）产物清单——调用方（下载端点）据此判 `404
/// ARTIFACT_GONE`。`Err`：文件存在但读/解析失败，这是内部错误（磁盘损坏、并发写入之外的
/// 异常），调用方应该判 500，不能悄悄当成"没有"——那会把一次真正的内部故障伪装成
/// "产物本来就没了"，误导排障。
pub async fn load(log_dir: &Path, job_id: &str) -> Result<Option<ArtifactManifest>> {
    let raw = match fs::read(path(log_dir, job_id)).await {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("读取产物清单失败: job_id={job_id}")),
    };
    let manifest = serde_json::from_slice(&raw).with_context(|| format!("产物清单反序列化失败: job_id={job_id}"))?;
    Ok(Some(manifest))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("forge-runner-test-artifact-manifest-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn sample() -> ArtifactManifest {
        ArtifactManifest {
            job_secret: "js_test1".to_string(),
            workspace: "/srv/forge/ws/dev_x/acme-app/src".to_string(),
            project_id: "prj_test000001".to_string(),
            artifacts: vec![ArtifactManifestItem {
                name: "app-debug.apk".to_string(),
                relative_path: "main/build/outputs/apk/debug/app-debug.apk".to_string(),
                size: 12_345,
                sha256: Some("a".repeat(64)),
            }],
        }
    }

    #[tokio::test]
    async fn load_returns_none_when_manifest_was_never_persisted() {
        let dir = temp_dir("load-none");
        let result = load(&dir, "job_never_existed").await.expect("目录不存在时读取应该正常返回，不是 Err");
        assert!(result.is_none(), "从未 persist 过的 job_id 应该是 Ok(None)，供调用方判 404 ARTIFACT_GONE");
    }

    #[tokio::test]
    async fn persist_then_load_round_trips() {
        let dir = temp_dir("round-trip");
        let manifest = sample();
        persist(&dir, "job_test1", &manifest).await.expect("persist 不应失败");

        let loaded = load(&dir, "job_test1").await.expect("load 不应失败").expect("应该能读到刚 persist 的清单");
        assert_eq!(loaded, manifest);

        // tmp 文件应该已经被 rename 掉，不应该残留在目录里。
        assert!(!tmp_path(&dir, "job_test1").exists(), "persist 完成后临时文件应该已经被 rename 成最终文件，不应该残留");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn persist_overwrites_previous_manifest_for_the_same_job_id() {
        let dir = temp_dir("overwrite");
        persist(&dir, "job_test1", &sample()).await.expect("第一次 persist 不应失败");

        let mut second = sample();
        second.artifacts.push(ArtifactManifestItem {
            name: "app-release.apk".to_string(),
            relative_path: "main/build/outputs/apk/release/app-release.apk".to_string(),
            size: 99_999,
            sha256: Some("b".repeat(64)),
        });
        persist(&dir, "job_test1", &second).await.expect("第二次 persist 不应失败");

        let loaded = load(&dir, "job_test1").await.expect("load 不应失败").expect("应该能读到最新的清单");
        assert_eq!(loaded.artifacts.len(), 2, "重复 persist 同一个 job_id 应该覆盖，不是追加/报错");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn load_remains_backward_compatible_with_legacy_manifest_json_without_project_id_or_sha256() {
        let dir = temp_dir("legacy-compat");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let legacy_json = r#"{
            "job_secret": "js_legacy",
            "workspace": "/srv/forge/ws/legacy/src",
            "artifacts": [
                {
                    "name": "legacy.apk",
                    "relative_path": "out/legacy.apk",
                    "size": 4096
                }
            ]
        }"#;
        tokio::fs::write(path(&dir, "job_legacy"), legacy_json).await.unwrap();

        let loaded = load(&dir, "job_legacy")
            .await
            .expect("旧版 manifest JSON 必须能够反序列化")
            .expect("应该读到旧清单");
        assert_eq!(loaded.job_secret, "js_legacy");
        assert_eq!(loaded.project_id, "");
        assert_eq!(loaded.artifacts.len(), 1);
        assert_eq!(loaded.artifacts[0].name, "legacy.apk");
        assert_eq!(loaded.artifacts[0].sha256, None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
