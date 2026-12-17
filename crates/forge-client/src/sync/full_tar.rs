//! 全量 tar 构造（docs/client/03「changeset 与全量 tar 的 client 侧」，`POST /full` 的请求体，
//! `Content-Type: application/x-tar`）。跟接收端 forge-runner 的 `sync/full.rs::apply_blocking`
//! 是同一份协议的两半——这里产出的东西必须让那边的校验全部通过，三条约束逐字对照过：
//!
//! - **mode 必须落在 `is_safe_mode` 的范围内**（`crates/forge-runner/src/sync/fsmeta.rs`：
//!   `(0..=0o777)` 且不含 setuid/setgid/sticky 位）——docs/client/03「mode（B7-a）」说
//!   "setuid/setgid 位在 client 侧就过滤掉（不发）"：这里的落地是 `mode & 0o777`，
//!   `0o777` 是 9 个二进制位，setuid(0o4000)/setgid(0o2000)/sticky(0o1000) 全部在这
//!   9 位之外，掩码天然把它们清零——不是"丢掉这个文件"，是"丢掉这几个不安全的位，文件
//!   照常同步"，被掩码的文件本身（比如意外带了 sticky 位的目录里的普通文件）不该因为
//!   一个跟同步无关的位就被整个排除在外。
//! - 🔴 **符号链接现在会打进 tar，作为原生 tar symlink 条目**（2026-09-07 之前的版本这里
//!   跳过、runner 侧对两者都是 422 SYMLINK_REJECTED——那正是 design/18 §九 P2 记录的静默
//!   数据丢失路径本身：两端都不记 symlink，diff 恒等于"一致"，构建照常报成功）。硬链接
//!   仍然不支持（tar 里没有天然区分"硬链接"和"普通文件"的必要，这套同步协议也从没打算
//!   支持它——一个 inode 被多个路径引用这件事，`WalkDir` 遍历到的每个路径本来就会被当成
//!   独立文件各自打包，不存在"硬链接被跳过"这回事，只是不会被识别/保留"这是同一个 inode"
//!   这层关系，这跟本次改动无关，维持现状）。
//! - **tar 条目路径必须用正斜杠**——docs/client/03「syncRulesHash 的精确算法」表里那条
//!   "path 分隔符" 规则同样适用在这里：tar 格式本身的路径分隔符约定就是 `/`，`tar` crate
//!   的 `Builder::append_data` 接受的 name 参数是 `impl AsRef<Path>`，Windows 下会用
//!   `\`——所以这里手工拼接字符串，不依赖 `Path` 的 `Display`/`to_str` 在 Windows 上的行为。
//!
//! **exclude 语义上的一个真实发现**：docs/client/01 给的默认 exclude 字面值
//! （`.git/`/`.gradle/`/`.kotlin/`，没有 `**` 后缀）用 `globset` 实测验证是不生效的
//! ——已经在 `config/project.rs::default_exclude` 的文档注释和已发给 team-lead 的消息里
//! 记录过，`exclude: &globset::GlobSet` 这个参数本身是通用的，正确性完全取决于调用方传
//! 进来的 `GlobSet` 是怎么构建的，这个函数不重复那条发现。

use std::fs::File;
use std::path::Path;
use anyhow::{Context, Result};
use super::SyncSpool;
use super::manifest::{LocalEntry, LocalManifest, ensure_source_stable};

pub struct FullTarBuild {
    pub spool: SyncSpool,
    pub len: u64,
    pub entry_count: u64,
}

/// 由统一有效源码计划把文件/内部符号链接打成一个 tar 流。完整 tar 写入一次性临时文件：
/// 发送前可精确知道 Content-Length，重试时 transport reopen 同一文件；不让 2.4GiB full tar
/// 常驻 client 内存。
///
/// 兼容旧调用方：先构造统一有效源码计划，再编码它。生产编排使用
/// `build_from_manifest`，因此 manifest/full/changeset 共用同一份计划，不会各自解引用。
pub fn build(project_root: &Path, exclude: &globset::GlobSet) -> Result<FullTarBuild> {
    let local = super::manifest::build_local(project_root, exclude)?;
    build_from_manifest(project_root, &local)
}

/// 按统一 `LocalManifest` 计划构造 full tar。物化文件通过 `source_paths` 从外部源读取；
/// 内部链接仍按原 target 写成 tar 原生 symlink，不重新判定链接是否外部。
pub fn build_from_manifest(project_root: &Path, local: &LocalManifest) -> Result<FullTarBuild> {
    super::manifest::ensure_external_links_stable(local, project_root, "full读取前")?;
    let (spool, mut output) = SyncSpool::create("full-tar")?;
    let mut entry_count: u64 = 0;
    {
        let mut builder = tar::Builder::new(&mut output);
        // 物化目录的叶子 manifest 无法表达空目录；先写目录条目，再写普通文件和内部
        // symlink。目录条目只进入 full tar，不进入 runner manifest，兼容既有 wire schema。
        for rel_str in &local.directories {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            header.set_mode(0o755);
            header.set_mtime(0);
            header.set_cksum();
            builder
                .append_data(&mut header, rel_str, std::io::empty())
                .with_context(|| format!("写入 tar 目录条目失败: {rel_str}"))?;
            entry_count += 1;
        }
        for (rel_str, entry) in &local.entries {
            match entry {
                LocalEntry::Symlink { link_target } => {
                    let mut header = tar::Header::new_gnu();
                    header.set_entry_type(tar::EntryType::Symlink);
                    header.set_size(0);
                    header.set_mode(0o777);
                    header.set_cksum();
                    builder
                        .append_link(&mut header, rel_str, link_target)
                        .with_context(|| format!("写入 tar symlink 条目失败: {rel_str}"))?;
                }
                LocalEntry::File { mtime_ms, size, mode, .. } => {
                    let source_path = local
                        .source_paths
                        .get(rel_str)
                        .cloned()
                        .unwrap_or_else(|| project_root.join(rel_str));
                    let mut header = tar::Header::new_gnu();
                    header.set_size(*size);
                    header.set_mode(*mode as u32);
                    let mtime_secs = *mtime_ms / 1000;
                    header.set_mtime(mtime_secs);
                    header.set_cksum();
                    if *mtime_ms > 0 {
                        let fraction = *mtime_ms % 1000;
                        builder
                            .append_pax_extensions([("mtime", format!("{mtime_secs}.{fraction:03}").as_bytes())])
                            .with_context(|| format!("写入 tar PAX mtime 扩展失败: {rel_str}"))?;
                    }
                    let mut file = File::open(&source_path)
                        .with_context(|| format!("打开文件失败: logical={rel_str} source={}", source_path.display()))?;
                    let before = file
                        .metadata()
                        .with_context(|| format!("读取文件元数据失败: {}", source_path.display()))?;
                    ensure_source_stable(local, rel_str, &source_path, &before, "full读取前")?;
                    let append_result = builder.append_data(&mut header, rel_str, &mut file);
                    if let Err(err) = append_result {
                        let after = file
                            .metadata()
                            .with_context(|| format!("读取文件读取后元数据失败: {}", source_path.display()))?;
                        ensure_source_stable(local, rel_str, &source_path, &after, "full读取失败后")?;
                        super::manifest::ensure_external_links_stable(local, project_root, "full读取失败后")?;
                        return Err(err).with_context(|| format!("写入 tar 条目失败: {rel_str}"));
                    }
                    let after = file
                        .metadata()
                        .with_context(|| format!("读取文件读取后元数据失败: {}", source_path.display()))?;
                    ensure_source_stable(local, rel_str, &source_path, &after, "full读取后")?;
                }
            }
            entry_count += 1;
        }
        builder.finish().context("完成 tar 构造失败")?;
    }
    // 编码后再次核验：编码期间发生的链接改指/源替换不能把旧计划内容静默送出。
    super::manifest::ensure_external_links_stable(local, project_root, "full读取后")?;
    output.sync_all().context("持久化 full tar 临时文件失败")?;
    drop(output);
    let len = spool.len()?;
    Ok(FullTarBuild { spool, len, entry_count })
}

/// tar 内部路径分隔符约定是 `/`，不能依赖 `Path::to_string_lossy()` 在 Windows 上的行为
/// （会产出 `\`）——逐个 component 拼接，显式用 `/` 连接，docs/client/03 对
/// `syncRulesHash` 排除规则里的同一条"必须始终产出 `/`"要求在这里同样适用。
pub(crate) fn forward_slash_path(rel: &Path) -> Result<String, std::path::StripPrefixError> {
    // 各 component 保证不含 `..`/根前缀（`strip_prefix` 的结果天然是相对路径，WalkDir 不会
    // 产出带 `..` 的条目），这里只需要把各段用 `/` 连接，不需要重新做路径穿越校验。
    let parts: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().to_string()).collect();
    Ok(parts.join("/"))
}

#[cfg(unix)]
pub(crate) fn unix_mode(metadata: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode()
}

#[cfg(not(unix))]
pub(crate) fn unix_mode(_metadata: &std::fs::Metadata) -> u32 {
    // 非 unix 平台还不是支持目标（docs/client/06；forge-runner 接收端的 fsmeta.rs 同样只有
    // unix 实现），给一个安全的默认值（0o644）而不是编译失败——先保证跨平台能编译，等
    // Windows 真正列进支持范围时再补真实实现，不在这里假装已经支持。
    0o644
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("forge-client-test-full-tar-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_file(root: &Path, rel: &str, content: &[u8]) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::File::create(&path).unwrap().write_all(content).unwrap();
    }

    fn exclude_set(patterns: &[&str]) -> globset::GlobSet {
        let mut builder = globset::GlobSetBuilder::new();
        for p in patterns {
            builder.add(globset::Glob::new(p).unwrap());
        }
        builder.build().unwrap()
    }

    fn list_entries(path: &Path) -> Vec<String> {
        let file = std::fs::File::open(path).unwrap();
        let mut archive = tar::Archive::new(file);
        archive.entries().unwrap().map(|e| e.unwrap().path().unwrap().to_string_lossy().to_string()).collect()
    }

    #[test]
    fn includes_normal_files_and_excludes_nested_git_and_build_dirs() {
        let root = temp_dir("basic");
        write_file(&root, "main/src/Foo.kt", b"class Foo");
        write_file(&root, ".git/HEAD", b"ref: refs/heads/main");
        write_file(&root, "main/build/outputs/apk/x.apk", b"junk");
        write_file(&root, ".gradle/caches/x", b"cache");

        let exclude = exclude_set(&[".git", ".git/**", "**/build/**", ".gradle/**", ".kotlin/**"]);
        let build = super::build(&root, &exclude).expect("构造 tar 不应失败");

        assert_eq!(build.entry_count, 1, "只有 main/src/Foo.kt 应该被打包，其余都在 exclude 范围内");
        let entries = list_entries(build.spool.path());
        assert_eq!(entries, vec!["main/src/Foo.kt".to_string()]);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 只验证 globset 不够：这条直接走 full tar 的生产构造，证明 artifact-cache 与未来
    /// `.forge/` 运行期目录不可能在“构造成功但实际仍进 tar”的缝隙里漏过去；根级 config
    /// 保持既有输入契约。
    ///
    /// 🔴 **2026-09-10 更正**：原来这里直接 `assert_eq!` 一个写死顺序的 `Vec`——而
    /// `super::build` 内部 `WalkDir::new(project_root)` **没有** `.sort_by_file_name()`，
    /// 条目顺序完全由文件系统 `readdir()` 返回顺序决定，`walkdir` 不保证这个顺序。
    /// 本地 Linux 容器（`rust:1.91-slim-bookworm`，与 CI 镜像一致）上实测**确定性**
    /// 产出 `["src/main.swift", ".forge/config.toml"]`（跟这里写的顺序相反），5 次全部
    /// 一样；而 CI 实际跑的 GitLab runner 上两次独立 pipeline 的 job trace 都显示这条
    /// 测试通过——即两套 Linux 环境的 `readdir` 顺序不一致，这条测试从写下那天起就是
    /// **靠 CI 那台机器恰好按字母序返回而绿的**，不是`build()`真的保证了顺序。改成排序后
    /// 比较：只看"该有的两个条目都在、不多不少"，不再断言一个从未被保证过的顺序。
    /// 保留了原有的判别力——`build()` 漏打任意一个条目、或把 exclude 该排除的目录漏
    /// 打进来、或重复打同一条目，排序后的 `Vec` 长度或内容都会跟期望值不一致，assert_eq!
    /// 照样会报错，不比原来的写法弱。
    #[test]
    fn excludes_forge_runtime_subdirectories_from_actual_full_tar() {
        let root = temp_dir("forge-runtime");
        write_file(&root, "src/main.swift", b"let value = 1");
        write_file(&root, ".forge/config.toml", b"name = 'local-only'");
        write_file(&root, ".forge/artifact-cache/sha256-leaf", b"pulled artifact");
        write_file(&root, ".forge/future-cache/payload.bin", b"future runtime cache");

        let sync = crate::config::ProjectSyncConfig { exclude: vec![".git".to_string()], ..Default::default() };
        let exclude = sync.build_exclude_globset().unwrap();
        let build = super::build(&root, &exclude).unwrap();
        let mut entries = list_entries(build.spool.path());
        entries.sort();
        assert_eq!(entries, vec![".forge/config.toml".to_string(), "src/main.swift".to_string()]);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn masks_setuid_bit_instead_of_dropping_the_file() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp_dir("setuid");
        write_file(&root, "weird.sh", b"#!/bin/sh\n");
        std::fs::set_permissions(root.join("weird.sh"), std::fs::Permissions::from_mode(0o4755)).unwrap();

        let build = super::build(&root, &exclude_set(&[])).expect("构造 tar 不应失败");
        assert_eq!(build.entry_count, 1, "带 setuid 位的文件应该照常被打包，只是位被掩掉");

        let mut archive = tar::Archive::new(std::fs::File::open(build.spool.path()).unwrap());
        let mut entries = archive.entries().unwrap();
        let entry = entries.next().unwrap().unwrap();
        let mode = entry.header().mode().unwrap();
        assert_eq!(mode, 0o755, "setuid 位应该被 mode & 0o777 清掉，文件本身仍然被打包");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 🔴 【这条测试的语义 2026-09-07 被反转，触发 §㊱：改测试语义的人不能是唯一看过这个
    /// 改动的人，已发给 reviewer 复核】旧版本断言"符号链接不应该出现在 tar 里"——那正是
    /// design/18 §九 P2 记录的静默数据丢失路径本身。新语义：符号链接现在必须以 tar 原生
    /// symlink 条目的形式出现，携带正确的 link name（目标路径），且**相对**目标必须原样
    /// 保留（不能被 `symlink()` 调用时传的绝对路径悄悄改写）。
    #[cfg(unix)]
    #[test]
    fn includes_symlinks_as_native_tar_symlink_entries_with_relative_target_preserved() {
        let root = temp_dir("symlink");
        write_file(&root, "real.txt", b"real content");
        // 故意用相对目标（"real.txt"，不是 root.join("real.txt") 那种绝对路径）——这正是
        // iOS framework 骨架实际使用的写法，也是最容易被"顺手 canonicalize 一下"悄悄破坏
        // 的地方。
        std::os::unix::fs::symlink("real.txt", root.join("link.txt")).unwrap();

        let build = super::build(&root, &exclude_set(&[])).expect("构造 tar 不应失败");
        assert_eq!(build.entry_count, 2, "普通文件和符号链接都应该被计入");

        let mut archive = tar::Archive::new(std::fs::File::open(build.spool.path()).unwrap());
        let mut by_path = archive
            .entries()
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (e.path().unwrap().to_string_lossy().to_string(), e)
            })
            .collect::<std::collections::BTreeMap<_, _>>();

        let link_entry = by_path.remove("link.txt").expect("link.txt 应该出现在 tar 里");
        assert_eq!(link_entry.header().entry_type(), tar::EntryType::Symlink, "必须是 tar 的原生 symlink 条目类型，不是普通文件");
        assert_eq!(
            link_entry.link_name().unwrap().unwrap().to_string_lossy(),
            "real.txt",
            "symlink 的目标必须原样保留成相对路径，不能被解析/规范化成绝对路径"
        );
        assert_eq!(link_entry.header().size().unwrap(), 0, "symlink 条目不应该带数据体");

        assert!(by_path.contains_key("real.txt"), "普通文件应该照常打包");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// §㊸ 自查："只特判 framework 那 9 个已知路径"这种更笨的实现也能让上一条测试通过——
    /// 这条覆盖上一条没覆盖到的形状：**指向目录**的符号链接（`Versions/Current -> A`）、
    /// 以及被 exclude 命中的符号链接必须照常被排除（不能因为改成"打进 tar"就绕过 exclude）。
    #[cfg(unix)]
    #[test]
    fn handles_symlinks_to_directories_and_still_honors_exclude() {
        let root = temp_dir("symlink-dir-and-exclude");
        std::fs::create_dir_all(root.join("Framework.framework/Versions/A")).unwrap();
        std::os::unix::fs::symlink("A", root.join("Framework.framework/Versions/Current")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::os::unix::fs::symlink("../real.txt", root.join(".git/HEAD-link")).unwrap();
        write_file(&root, "real.txt", b"x");

        let exclude = exclude_set(&[".git", ".git/**"]);
        let build = super::build(&root, &exclude).expect("构造 tar 不应失败");
        let entries = list_entries(build.spool.path());

        assert!(entries.contains(&"Framework.framework/Versions/Current".to_string()), "指向目录的符号链接必须被打包");
        assert!(!entries.iter().any(|e| e.starts_with(".git")), "exclude 命中的符号链接必须照常被排除，不能因为它是 symlink 就绕过规则");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn full_tar_preserves_empty_materialized_directories() {
        let root = temp_dir("external-empty-dir");
        let external = temp_dir("external-empty-dir-source");
        std::fs::create_dir_all(external.join("empty/inner")).unwrap();
        std::os::unix::fs::symlink(external.join("empty"), root.join("deps")).unwrap();
        let exclude = exclude_set(&[]);
        let local = super::super::manifest::build_local_with_materialization(&root, &exclude, 1024).unwrap();
        let build = build_from_manifest(&root, &local).unwrap();
        let mut archive = tar::Archive::new(std::fs::File::open(build.spool.path()).unwrap());
        let entries: Vec<_> = archive.entries().unwrap().map(|entry| {
            let entry = entry.unwrap();
            (entry.path().unwrap().to_string_lossy().to_string(), entry.header().entry_type())
        }).collect();
        assert!(entries.iter().any(|(path, kind)| path == "deps" && *kind == tar::EntryType::Directory), "entries={entries:?}");
        assert!(entries.iter().any(|(path, kind)| path == "deps/inner" && *kind == tar::EntryType::Directory), "entries={entries:?}");

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&external);
    }

    #[test]
    #[cfg(unix)]
    fn full_tar_rejects_external_link_retarget_after_plan() {
        let root = temp_dir("external-retarget");
        let external = temp_dir("external-retarget-source");
        std::fs::write(external.join("old.bin"), b"old").unwrap();
        std::fs::write(external.join("new.bin"), b"new").unwrap();
        std::os::unix::fs::symlink(external.join("old.bin"), root.join("dep-link")).unwrap();
        let exclude = exclude_set(&[]);
        let local = super::super::manifest::build_local_with_materialization(&root, &exclude, 1024).unwrap();

        std::fs::remove_file(root.join("dep-link")).unwrap();
        std::os::unix::fs::symlink(external.join("new.bin"), root.join("dep-link")).unwrap();
        let err = match build_from_manifest(&root, &local) {
            Ok(_) => panic!("改指向后不应成功发送旧目标"),
            Err(err) => err,
        };
        assert!(format!("{err:#}").contains("SOURCE_CHANGED"), "改指向后必须明确失败: {err:#}");

        let refreshed = super::super::manifest::build_local_with_materialization(&root, &exclude, 1024).unwrap();
        let build = build_from_manifest(&root, &refreshed).unwrap();
        let mut archive = tar::Archive::new(std::fs::File::open(build.spool.path()).unwrap());
        let mut dep_entry = archive
            .entries()
            .unwrap()
            .map(|entry| entry.unwrap())
            .find(|entry| entry.path().unwrap().to_string_lossy() == "dep-link")
            .expect("新 target 的物化文件必须进入 tar");
        let mut content = Vec::new();
        std::io::Read::read_to_end(&mut dep_entry, &mut content).unwrap();
        assert_eq!(content, b"new");

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&external);
    }

    #[test]
    #[cfg(unix)]
    fn full_tar_classifies_deleted_external_target_as_source_changed() {
        let root = temp_dir("external-deleted-target");
        let external = temp_dir("external-deleted-target-source");
        let source = external.join("source.bin");
        std::fs::write(&source, b"old").unwrap();
        std::os::unix::fs::symlink(&source, root.join("dep-link")).unwrap();
        let exclude = exclude_set(&[]);
        let local = super::super::manifest::build_local_with_materialization(&root, &exclude, 1024).unwrap();

        std::fs::remove_file(source).unwrap();
        let err = match build_from_manifest(&root, &local) {
            Ok(_) => panic!("删除 external target 后不应按普通错误跳过重规划判定"),
            Err(err) => err,
        };
        assert!(format!("{err:#}").contains("No such file") || format!("{err:#}").contains("os error 2"), "应保留底层删除原因: {err:#}");
        assert!(super::super::orchestrate::is_source_changed(&err), "删除 plan 后的 external target 必须触发 SourceChanged 重规划: {err:#}");

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&external);
    }

    #[test]
    fn empty_project_produces_a_valid_empty_tar() {
        let root = temp_dir("empty");
        let build = super::build(&root, &exclude_set(&[])).expect("空目录也应该能构造出合法的（空）tar");
        assert_eq!(build.entry_count, 0);
        assert!(list_entries(build.spool.path()).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }
}
