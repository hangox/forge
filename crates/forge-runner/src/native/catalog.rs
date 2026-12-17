//! 本机 native wrapper catalog：target → root-owned 固定 wrapper 脚本的映射。
//!
//! 设计意图（docs/design/18 §4.5/§4.6）：client 只提交具名 target，argv 绝不来自 wire；真正
//! 执行的 xcodebuild 命令固化在 runner 本机的 root-owned wrapper 里，其内容 digest 通过 facts
//! 上报，manager 在 assignment 时把选中的 digest 回传给 runner，runner 在 argv 前校验漂移。
//! 本模块只负责"读 catalog 目录 → 算 digest → 由 target 展开受控 argv/env"，不在这里拼接
//! xcodebuild 参数——那些参数属于 wrapper 脚本本身（机器特定，部署时生成）。
//!
//! 当前形态是 P1 前的最小实现：catalog 目录由 `[native].catalog_dir` 指定，每个 target 一个
//! `<target>.sh` 脚本（`ios.simulator-build.sh` 等）。脚本内容任意（它自含 xcodebuild 命令），
//! runner 只 sha256 它、并在执行时把它作为 argv[0] 传给 executor。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use sha2::{Digest, Sha256};

use crate::exec::native_plan::{NativeExecutionPlan, NativeTarget, SimulatorHostArch};

/// 单个 target 的 wrapper 记录：绝对路径 + 内容 sha256。
#[derive(Debug, Clone)]
pub struct Wrapper {
    pub path: PathBuf,
    pub digest: String,
}

/// 本机 catalog：所有可执行 target 的 wrapper 全集。
#[derive(Debug, Clone)]
pub struct NativeCatalog {
    /// catalog 修订号——wrapper 任一内容变化都必须使 facts 漂移（§4.3）。最小实现用
    /// "所有 digest 排序拼接后的 sha256" 作修订号，内容变则修订号变。
    pub revision: String,
    wrappers: BTreeMap<NativeTarget, Wrapper>,
}

fn file_digest(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path).with_context(|| format!("读 wrapper 脚本失败: {}", path.display()))?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Ok(format!("sha256:{:x}", hasher.finalize()))
}

impl NativeCatalog {
    /// 扫描 `catalog_dir`，为每个在目录中存在的 `<target>.sh` 生成 wrapper 记录。
    pub fn load(catalog_dir: &Path) -> Result<Self> {
        if !catalog_dir.is_dir() {
            return Err(anyhow!("native catalog 目录不存在或不是目录: {}", catalog_dir.display()));
        }
        let mut wrappers = BTreeMap::new();
        for target in NativeTarget::all() {
            let script = catalog_dir.join(format!("{}.sh", target.as_str()));
            if !script.is_file() {
                // 目录中缺失该 target 的 wrapper：不报告它的 digest，manager 不会把该 target
                // 派给本机（nativeFactsSupportTarget + nativeWrapperDigest 双闸）。这是"支持
                // 哪些 target 由部署决定"的诚实表达，不是静默跳过。
                tracing::debug!(target = target.as_str(), "catalog 目录缺失该 target 的 wrapper 脚本，不注册");
                continue;
            }
            let digest = file_digest(&script)?;
            tracing::info!(target = target.as_str(), %digest, path = %script.display(), "注册 native wrapper");
            wrappers.insert(target, Wrapper { path: script, digest });
        }
        if wrappers.is_empty() {
            return Err(anyhow!("native catalog 目录里没有任何 <target>.sh wrapper: {}", catalog_dir.display()));
        }
        let revision = catalog_revision(&wrappers);
        Ok(Self { revision, wrappers })
    }

    /// 全部 wrapper 绝对路径（executor 白名单：只能执行 catalog 登记过的脚本）。
    pub fn allowed_wrapper_paths(&self) -> std::collections::HashSet<PathBuf> {
        self.wrappers.values().map(|w| w.path.clone()).collect()
    }

    /// wrapper 内容 digest（用于 facts 上报 + adapt_native_job 漂移校验）。
    pub fn digest_of(&self, target: NativeTarget) -> Option<&str> {
        self.wrappers.get(&target).map(|w| w.digest.as_str())
    }

    /// 把已验证的执行计划展开成受控 argv/env。
    ///
    /// argv = `[wrapper_path]`——wrapper 脚本自己含 xcodebuild 命令；job 上下文（jobId/
    /// executionId/project/workspaceTag/target/simulator 架构）经 env 传入，wrapper 按需读取。
    /// client 无法覆盖单个 flag，因为 flag 在 wrapper 里、不在 wire 里。
    pub fn expand(&self, plan: &NativeExecutionPlan, cwd: &Path) -> Result<(Vec<String>, std::collections::HashMap<String, String>)> {
        let wrapper = self
            .wrappers
            .get(&plan.target)
            .ok_or_else(|| anyhow!("target {} 的 wrapper 不存在于本机 catalog", plan.target.as_str()))?;

        let mut env = std::collections::HashMap::new();
        env.insert("FORGE_JOB_ID".to_string(), plan.job_id.clone());
        env.insert("FORGE_EXECUTION_ID".to_string(), plan.execution_id.clone());
        env.insert("FORGE_PROJECT".to_string(), plan.project.clone());
        env.insert("FORGE_PROJECT_ID".to_string(), plan.project_id.clone());
        env.insert("FORGE_TARGET".to_string(), plan.target.as_str().to_string());
        if let Some(tag) = &plan.workspace_tag {
            env.insert("FORGE_WORKSPACE_TAG".to_string(), tag.clone());
        }
        if let Some(arch) = plan.simulator_host_arch {
            env.insert(
                "FORGE_SIMULATOR_HOST_ARCH".to_string(),
                match arch {
                    SimulatorHostArch::Arm64 => "arm64",
                    SimulatorHostArch::X86_64 => "x86_64",
                }
                .to_string(),
            );
        }
        // wrapper 是机器特定的固定脚本，runner 不替它决定工作目录；cwd 由 slot loop 传入
        // （job-private 执行目录），wrapper 内部自行 cd 到源码/产物位置。
        let _ = cwd;
        Ok((vec![wrapper.path.to_string_lossy().into_owned()], env))
    }
}

/// 修订号 = 所有 (target, digest) 按 target 排序后拼接的 sha256。任一 wrapper 内容变化 →
/// digest 变化 → 修订号变化 → factsHash 变化 → manager 判 drift。
fn catalog_revision(wrappers: &BTreeMap<NativeTarget, Wrapper>) -> String {
    let mut hasher = Sha256::new();
    for (target, wrapper) in wrappers {
        hasher.update(target.as_str().as_bytes());
        hasher.update(b"\n");
        hasher.update(wrapper.digest.as_bytes());
        hasher.update(b"\n");
    }
    format!("catalog-{:x}", hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_script(dir: &Path, name: &str, content: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn digest_is_sha256_of_script_bytes() {
        let dir = std::env::temp_dir().join(format!("forge-native-catalog-digest-{}", std::process::id()));
        write_script(&dir, "ios.simulator-build.sh", "#!/bin/bash\necho hi\n");
        let mut hasher = Sha256::new();
        hasher.update(b"#!/bin/bash\necho hi\n");
        let expected = format!("sha256:{:x}", hasher.finalize());
        assert_eq!(file_digest(&dir.join("ios.simulator-build.sh")).unwrap(), expected);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_reports_only_present_targets_and_revision_changes_with_content() {
        let dir = std::env::temp_dir().join(format!("forge-native-catalog-load-{}", std::process::id()));
        write_script(&dir, "ios.simulator-build.sh", "v1");
        let c1 = NativeCatalog::load(&dir).unwrap();
        assert!(c1.digest_of(NativeTarget::SimulatorBuild).is_some());
        assert!(c1.digest_of(NativeTarget::DeviceBuild).is_none(), "目录里没有 device wrapper，不应注册");

        write_script(&dir, "ios.simulator-build.sh", "v2");
        let c2 = NativeCatalog::load(&dir).unwrap();
        assert_ne!(c1.revision, c2.revision, "wrapper 内容变化必须使 catalog 修订号变化");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 命名契约守卫：仓库里的模板文件名必须逐字等于 `<NativeTarget::as_str()>.sh`。
    ///
    /// 为什么这道检查值得存在——写错一个字符（`ios.device_build.sh`、大小写、多点少点）时，
    /// `NativeCatalog::load` 的行为是"这个 target 不存在，不注册"，只留一行 debug 日志：
    /// 机器上文件确实在、内容也对、runner 也在线，唯一现象是"它不支持这个 target"，和"脚本还没写"
    /// 一模一样。人肉看文件名看不出来，所以把它变成测试期当场失败。
    #[test]
    fn repo_templates_naming_matches_target_contract() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("catalog-templates");
        let valid: std::collections::HashSet<&str> = NativeTarget::all()
            .iter()
            .map(|t| t.as_str())
            .collect();
        let mut seen = std::collections::HashSet::new();
        for entry in std::fs::read_dir(&dir).with_context(|| format!("读模板目录失败: {}", dir.display())).unwrap() {
            let path = entry.unwrap().path();
            let Some(stem) = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".sh")) else {
                continue; // README 等非 wrapper 文件
            };
            assert!(
                valid.contains(stem),
                "模板 {} 的名字对不上任何 NativeTarget::as_str()（合法名: {:?}）——\
                 runner 会静默不注册它，现象与「还没写这个脚本」完全相同",
                path.display(),
                valid
            );
            seen.insert(stem.to_string());
        }
        // 反向哨兵：已经实现过的 target 不许被人误删/改名后只剩一句"runner 不注册"。
        for target in ["ios.preflight", "ios.simulator-build", "ios.unsigned-device-build", "ios.device-build"] {
            assert!(seen.contains(target), "模板目录里缺少 {target}.sh（曾经存在过）");
        }
    }

    #[test]
    fn expand_builds_argv_from_catalog_not_wire() {
        let dir = std::env::temp_dir().join(format!("forge-native-catalog-expand-{}", std::process::id()));
        let script = write_script(&dir, "ios.simulator-build.sh", "xcodebuild ...");
        let catalog = NativeCatalog::load(&dir).unwrap();

        let plan = NativeExecutionPlan {
            job_id: "job_x".into(),
            execution_id: "exe_x".into(),
            job_secret: "secret".into(),
            project_id: "prj_x".into(),
            project: "acme_iOS".into(),
            workspace_tag: Some("wst_x".into()),
            target: NativeTarget::SimulatorBuild,
            simulator_host_arch: Some(SimulatorHostArch::Arm64),
            selected_runner_epoch: 1,
            selected_facts_hash: "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            native_target_catalog_revision: "r".into(),
            wrapper_digest: "d".into(),
            source_digest: None,
        };
        let cwd = std::env::temp_dir();
        let (argv, env) = catalog.expand(&plan, &cwd).unwrap();
        assert_eq!(argv, vec![script.to_string_lossy().into_owned()], "argv[0] 必须是 catalog 里的 wrapper 路径");
        assert_eq!(env.get("FORGE_TARGET").unwrap(), "ios.simulator-build");
        assert_eq!(env.get("FORGE_SIMULATOR_HOST_ARCH").unwrap(), "arm64");
        assert_eq!(env.get("FORGE_JOB_ID").unwrap(), "job_x");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
