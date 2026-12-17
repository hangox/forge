//! 产物收集（改造自 legacy-remote-build/src/main.rs:487-528 的 `collect_artifacts`，
//! 已实测跑通的 WalkDir + sha256 骨架保留，两处改造见 docs/runner/03-任务执行.md「产物收集」：
//! ① 硬编码 `.apk` 换成 JobSpec 的 glob 集（globset）；② 加 `limits.maxArtifactBytes` 大小上限。
//!
//! 同步改造：sha256 用 `std::io::copy` 流式喂进 `Sha256`，不把整个文件读进内存（docs 原文
//! "流式 hash，不整读进内存"——旧代码的 `std::fs::read` 整读是这次要改掉的地方，不是保留项）。

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use forge_proto::generated::post_job_result_request::{
    PostJobResultRequestArtifactsItem, PostJobResultRequestArtifactsItemName,
    PostJobResultRequestArtifactsItemRelativePath, PostJobResultRequestArtifactsItemSha256,
};
use globset::{Glob, GlobSetBuilder};
use sha2::{Digest, Sha256};
use walkdir::{DirEntry, WalkDir};

const ARTIFACT_HASH_BUF_SIZE: usize = 256 * 1024;
const ARTIFACT_HASH_MAX_THREADS: usize = 4;

fn has_glob_meta(segment: &str) -> bool {
    segment.contains('*') || segment.contains('?') || segment.contains('[') || segment.contains('{')
}

/// 若一个 glob 以非通配字面量目录段开头，则提取其静态前缀路径（至少 1 层目录）供 `WalkDir` 直达，
/// 避免遍历无关工作区目录。
fn static_dir_prefix(pattern: &str) -> Option<PathBuf> {
    let mut prefix = PathBuf::new();
    let parts: Vec<&str> = pattern.split('/').collect();
    if parts.len() <= 1 {
        return None;
    }
    for part in &parts[..parts.len() - 1] {
        if part.is_empty() || *part == "." {
            continue;
        }
        if has_glob_meta(part) {
            break;
        }
        prefix.push(part);
    }
    if prefix.as_os_str().is_empty() {
        None
    } else {
        Some(prefix)
    }
}

/// 当所有模式各自包含固定前缀时，返回去重后的遍历根列表（重叠前缀只留外层）。
fn resolve_scan_roots(ws: &Path, globs: &[String]) -> Vec<PathBuf> {
    if globs.is_empty() {
        return Vec::new();
    }
    let prefixes: Vec<Option<PathBuf>> = globs.iter().map(|g| static_dir_prefix(g)).collect();
    if prefixes.iter().any(|p| p.is_none()) {
        return vec![ws.to_path_buf()];
    }
    let mut resolved: Vec<PathBuf> = prefixes
        .into_iter()
        .flatten()
        .map(|rel| ws.join(rel))
        .filter(|p| p.exists())
        .collect();
    resolved.sort_by_key(|p| p.components().count());
    let mut deduped: Vec<PathBuf> = Vec::with_capacity(resolved.len());
    for candidate in resolved {
        if !deduped.iter().any(|existing| candidate.starts_with(existing)) {
            deduped.push(candidate);
        }
    }
    deduped
}

struct PruneRules {
    skip_dot_git: bool,
    skip_dot_gradle: bool,
    skip_node_modules: bool,
    skip_intermediates: bool,
    skip_cxx: bool,
    /// 当进入名为 `build` 的目录时，若为 `Some(set)`，仅允许进入名称在 `set` 内的直接子目录。
    allowed_build_children: Option<HashSet<String>>,
}

impl PruneRules {
    fn from_globs(globs: &[String]) -> Self {
        let any_mentions = |token: &str| {
            globs.iter().any(|g| {
                g.split('/')
                    .any(|seg| seg == token || has_glob_meta(seg) && seg.contains(token))
            })
        };

        // 仅当每条 pattern 都明确约束了 `build` 下的具体字面量子目录（或本身有固定首前缀不含 `build` 且不匹配其它位置的 `build`）时才剪枝 `build/*`。
        let mut build_children: HashSet<String> = HashSet::new();
        let mut can_restrict_build = !globs.is_empty();
        for g in globs {
            let segs: Vec<&str> = g.split('/').filter(|s| !s.is_empty() && *s != ".").collect();
            let mut found_build = false;
            for (idx, seg) in segs.iter().enumerate() {
                if *seg == "build" {
                    found_build = true;
                    match segs.get(idx + 1) {
                        Some(next) if !has_glob_meta(next) => {
                            build_children.insert((*next).to_string());
                        }
                        _ => {
                            can_restrict_build = false;
                        }
                    }
                }
            }
            if !found_build {
                // 如 pattern 形如 `**/*.apk`（无 `build` 字面段，但通配可能匹配 `build/` 内任何子目录），不可限制 `build` 子目录。
                if segs.iter().any(|s| has_glob_meta(s)) {
                    can_restrict_build = false;
                }
            }
        }

        Self {
            skip_dot_git: !any_mentions(".git"),
            skip_dot_gradle: !any_mentions(".gradle"),
            skip_node_modules: !any_mentions("node_modules"),
            skip_intermediates: !any_mentions("intermediates"),
            skip_cxx: !any_mentions(".cxx"),
            allowed_build_children: if can_restrict_build && !build_children.is_empty() {
                Some(build_children)
            } else {
                None
            },
        }
    }

    fn should_descend(&self, entry: &DirEntry, ws: &Path) -> bool {
        if !entry.file_type().is_dir() {
            return true;
        }
        if entry.path() == ws {
            return true;
        }
        let Some(name) = entry.file_name().to_str() else {
            return true;
        };
        if (self.skip_dot_git && name == ".git")
            || (self.skip_dot_gradle && name == ".gradle")
            || (self.skip_node_modules && name == "node_modules")
            || (self.skip_intermediates && name == "intermediates")
            || (self.skip_cxx && name == ".cxx")
        {
            return false;
        }
        if let Some(allowed) = &self.allowed_build_children
            && let Some(parent) = entry.path().parent()
            && parent.file_name().and_then(|s| s.to_str()) == Some("build")
            && !allowed.contains(name)
        {
            return false;
        }
        true
    }
}

struct MatchedCandidate {
    path: PathBuf,
    name: String,
    rel_str: String,
    size: u64,
}

/// 同步、阻塞——调用方在 tokio::task::spawn_blocking 里跑（WalkDir + 逐文件 IO，不是 async 友好操作）。
pub fn collect(ws: &Path, globs: &[String], max_artifact_bytes: u64) -> Result<Vec<PostJobResultRequestArtifactsItem>> {
    if globs.is_empty() {
        return Ok(Vec::new());
    }
    let mut builder = GlobSetBuilder::new();
    for pattern in globs {
        builder.add(Glob::new(pattern).with_context(|| format!("非法 glob 模式: {pattern}"))?);
    }
    let set = builder.build().context("构建 glob 集失败")?;

    let scan_roots = resolve_scan_roots(ws, globs);
    if scan_roots.is_empty() {
        return Ok(Vec::new());
    }
    let prune = PruneRules::from_globs(globs);

    let mut seen_rel = HashSet::new();
    let mut candidates = Vec::new();
    for root in scan_roots {
        let walker = WalkDir::new(&root)
            .into_iter()
            .filter_entry(|e| prune.should_descend(e, ws));
        for entry in walker.filter_map(|e| e.ok()) {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            let rel = path.strip_prefix(ws).context("产物路径不在 workspace 内")?;
            // 仅归一化用于内部去重与匹配判定；保留 `rel` 作为结果相对路径。
            let normalized_rel: PathBuf = rel
                .components()
                .filter(|c| !matches!(c, Component::CurDir))
                .collect();
            if !set.is_match(&normalized_rel) {
                continue;
            }
            let rel_str = normalized_rel.to_string_lossy().to_string();
            if !seen_rel.insert(rel_str.clone()) {
                continue;
            }

            let size = entry.metadata().with_context(|| format!("读取产物元数据失败: {}", path.display()))?.len();
            if size > max_artifact_bytes {
                return Err(anyhow!(
                    "产物 {} ({size} bytes) 超过 maxArtifactBytes 上限 {max_artifact_bytes}",
                    normalized_rel.display()
                ));
            }
            let name = path
                .file_name()
                .and_then(|v| v.to_str())
                .ok_or_else(|| anyhow!("产物文件名非法 UTF-8: {}", path.display()))?
                .to_string();
            candidates.push(MatchedCandidate {
                path: path.to_path_buf(),
                name,
                rel_str,
                size,
            });
        }
    }

    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    let hashes: Vec<Result<String>> = if candidates.len() == 1 {
        vec![sha256_file(&candidates[0].path)]
    } else {
        let worker_count = candidates.len().min(ARTIFACT_HASH_MAX_THREADS);
        let next_idx = std::sync::atomic::AtomicUsize::new(0);
        let results: Vec<std::sync::Mutex<Option<Result<String>>>> =
            (0..candidates.len()).map(|_| std::sync::Mutex::new(None)).collect();
        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                scope.spawn(|| {
                    loop {
                        let idx = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if idx >= candidates.len() {
                            break;
                        }
                        let res = sha256_file(&candidates[idx].path);
                        *results[idx].lock().unwrap() = Some(res);
                    }
                });
            }
        });
        results
            .into_iter()
            .map(|slot| slot.into_inner().unwrap().expect("所有候选产物均已计算 sha256"))
            .collect()
    };

    let mut out = Vec::with_capacity(candidates.len());
    for (idx, (cand, sha_res)) in candidates.into_iter().zip(hashes).enumerate() {
        let sha256 = sha_res?;
        out.push(PostJobResultRequestArtifactsItem {
            index: idx as u64,
            name: cand
                .name
                .parse::<PostJobResultRequestArtifactsItemName>()
                .with_context(|| format!("产物名不合法: {}", cand.name))?,
            relative_path: cand
                .rel_str
                .parse::<PostJobResultRequestArtifactsItemRelativePath>()
                .with_context(|| format!("产物相对路径不合法: {}", cand.rel_str))?,
            sha256: sha256
                .parse::<PostJobResultRequestArtifactsItemSha256>()
                .with_context(|| format!("sha256 不合法: {sha256}"))?,
            size: cand.size,
        });
    }
    Ok(out)
}

fn sha256_file(path: &Path) -> Result<String> {
    let file = File::open(path).with_context(|| format!("打开文件失败: {}", path.display()))?;
    let mut reader = BufReader::with_capacity(ARTIFACT_HASH_BUF_SIZE, file);
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; ARTIFACT_HASH_BUF_SIZE];
    loop {
        let n = reader.read(&mut buf).with_context(|| format!("读取文件失败: {}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_ws(name: &str) -> PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "forge-runner-test-artifacts-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn collect_prunes_build_intermediates_and_dot_git_without_missing_common_apk() {
        let ws = temp_ws("prune-common");
        let apk_dir = ws.join("app/build/outputs/apk/common/release");
        let debug_dir = ws.join("app/build/outputs/apk/debug");
        let inter_dir = ws.join("app/build/intermediates/classes");
        let git_dir = ws.join(".git/objects");
        std::fs::create_dir_all(&apk_dir).unwrap();
        std::fs::create_dir_all(&debug_dir).unwrap();
        std::fs::create_dir_all(&inter_dir).unwrap();
        std::fs::create_dir_all(&git_dir).unwrap();

        std::fs::write(apk_dir.join("app-common.apk"), b"real-common-apk").unwrap();
        std::fs::write(debug_dir.join("app-debug.apk"), b"ignored-debug").unwrap();
        std::fs::write(inter_dir.join("fake.apk"), b"ignored-intermediate").unwrap();
        std::fs::write(git_dir.join("pack.apk"), b"ignored-git").unwrap();

        let rules = PruneRules::from_globs(&["**/build/outputs/apk/common/**/*.apk".into()]);
        assert!(rules.skip_dot_git);
        assert!(rules.skip_intermediates);
        assert_eq!(
            rules.allowed_build_children.as_ref().map(|s| s.contains("outputs")),
            Some(true),
            "对 **/build/outputs/... 必须自动只放行 build/outputs 子目录"
        );

        let items = collect(&ws, &["**/build/outputs/apk/common/**/*.apk".into()], 1_000_000).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name.as_str(), "app-common.apk");

        // 反证：如果用户显式配了包含 intermediates 的 glob，绝对不得误剪。
        let inter_items = collect(&ws, &["**/build/intermediates/**/*.apk".into()], 1_000_000).unwrap();
        assert_eq!(inter_items.len(), 1);
        assert_eq!(inter_items[0].name.as_str(), "fake.apk");

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn collect_static_prefixes_deduplicate_overlapping_roots_and_hash_in_parallel() {
        let ws = temp_ws("static-prefix-par");
        let p1 = ws.join("app/build/outputs/apk/common");
        let p2 = ws.join("app/build/outputs/apk");
        std::fs::create_dir_all(&p1).unwrap();
        std::fs::write(p1.join("one.apk"), b"payload-one").unwrap();
        std::fs::write(p2.join("two.apk"), b"payload-two").unwrap();
        std::fs::create_dir_all(ws.join("unrelated/src")).unwrap();
        std::fs::write(ws.join("unrelated/src/main.kt"), b"ignored").unwrap();

        let roots = resolve_scan_roots(
            &ws,
            &[
                "app/build/outputs/apk/common/*.apk".into(),
                "app/build/outputs/apk/*.apk".into(),
            ],
        );
        assert_eq!(roots.len(), 1, "重叠前缀必须去重合并为外层目录");

        let mut items = collect(
            &ws,
            &[
                "app/build/outputs/apk/common/*.apk".into(),
                "app/build/outputs/apk/*.apk".into(),
            ],
            1_000_000,
        )
        .unwrap();
        items.sort_by(|a, b| a.name.as_str().cmp(b.name.as_str()));
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].name.as_str(), "one.apk");
        assert_eq!(items[1].name.as_str(), "two.apk");
        assert_ne!(items[0].sha256.as_str(), items[1].sha256.as_str());

        let _ = std::fs::remove_dir_all(&ws);
    }
}
