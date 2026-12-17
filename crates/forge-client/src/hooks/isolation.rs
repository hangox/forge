//! raw/work/result 三层产物隔离（docs/design/28 §五.1）。
//!
//! **意图**：签名/后处理钩子会原地改字节，而这些字节可能同时是下次差量同步的比对基线——
//! 让钩子直接操作 pull 落地的那份文件，等于让"这次执行的副作用"污染"下次同步的真相"
//! （跟 mtime 截断 bug `b21f0a5` 是同一个病：本地字节被悄悄改动，下次同步拿它当基线，
//! 从此永远对不上真实远端字节）。三层隔离把"钩子能碰的东西"和"pull 的真相"物理分开：
//!
//! - `raw/`    ：pull 产物的不可变快照，钩子从不触碰、context.json 从不引用它。
//! - `work/`   ：raw 的独立副本，钩子读/写这里的文件——**独立**是关键，跟 raw 共享
//!   inode（hardlink）的话，钩子原地写 work 就等于写 raw，隔离形同虚设。
//! - `result/` ：钩子的衍生成果目录（`FORGE_RESULT_DIR`），初始为空。
//!
//! 🔴 2026-09-08 复核（第三轮）之后，`raw/` **不再由这个模块创建/拥有**——它就是
//! `cli::pull::run_inner` 给这次调用分配的、按 invocation 独占的下载目标目录本身
//! （见该函数文档："每次调用独占下载/seed 空间 + 稳定 raw 路径"）：产物下载完成、
//! sha256 校验通过的那一刻，字节已经躺在一个稳定、不会被其它调用触碰、也不会被清理的
//! 位置——不需要再有一次"从下载目标复制进 raw/"的额外搬运。这个模块现在只管
//! `work/`/`result/` 这两层：`publish_work` 从**已经在稳定位置**的产物（调用方传入的
//! `artifacts` 参数，其 `path` 已经指向那个稳定位置）复制出 work 副本，不再产出/返回
//! 一份"raw_artifacts"——调用方（`cli::pull::run_client_after_hook`）如果需要"耐久路径"，
//! 直接用传进来的 `artifacts` 自己（它们的 `path` 从一开始就是耐久的），不需要问这个
//! 模块要一份复制品。
//!
//! **复制手段**：优先同文件系统内的 CoW 克隆（macOS `clonefile(2)`、Linux `reflink`），
//! 不可用时退化到整字节复制——**绝不 hardlink**（28 号 §五.1 原话）。CoW 复制的经济性
//! 只是好处，不是这里为什么选它的原因；选它是因为"独立字节"这条安全属性，全量复制同样
//! 满足这条属性，只是更占磁盘、更慢。

use crate::hooks::context::{ArtifactKind, ArtifactRef};
use std::io;
use std::path::{Path, PathBuf};

/// 一次复制实际用的手段，复用 client/runner 共用的 CoW 原语。
pub use forge_proto::cow::CopyMode;

pub struct HookIsolationDirs {
    pub work: PathBuf,
    pub result: PathBuf,
}

/// 这次执行专属的隔离根目录——`job_id`/`id` 由调用方给定。`id` 历史上一直是 journal
/// 的 attempt_id；2026-09-08 复核（第三轮）之后，调用方按用途各自选择：`work/`/`result/`
/// 仍然用 attempt_id（`cli::pull::run_client_after_hook` 只有拿到锁、算出 attempt_id
/// 之后才需要它们）；下载目标（现在直接充当"raw"）改用调用发起时就能拿到的
/// invocation_id（`cli::pull::run_inner` 顶部的 `new_pull_id()`）——两者都是"某个
/// (job_id, 字符串 id) 对应一个独占目录"这同一个概念的实例，这个函数本身不关心调用方
/// 传的是哪一种 id。
pub fn isolation_root(project_root: &Path, job_id: &str, id: &str) -> PathBuf {
    project_root
        .join(".forge")
        .join("local-actions")
        .join(job_id)
        .join(id)
}

/// 建出 `work/`/`result/` 两个空目录（`raw/` 不再是这个函数的职责，见文件头注释）。
/// **必须在 pull 完成后立刻调用**（28 号 §五.1 原话讲的是"不能等共享 outputs 解锁后再
/// 复制，防并发 pull 换成别的 job"——这条时机要求现在由"下载目标本身就是 raw/"满足，
/// 不再需要这个函数额外抢时间）——调用方负责这个时机，这个函数本身只管把目录建出来，
/// 不做任何"稍后再说"的延迟。
pub fn prepare_isolation_dirs(root: &Path) -> io::Result<HookIsolationDirs> {
    let dirs = HookIsolationDirs {
        work: root.join("work"),
        result: root.join("result"),
    };
    std::fs::create_dir_all(&dirs.work)?;
    std::fs::create_dir_all(&dirs.result)?;
    Ok(dirs)
}

/// 把 `artifacts`（`path` 字段已经指向稳定、耐久的下载位置——即概念上的"raw"，
/// 由 `cli::pull::run_inner` 在下载之前就已经分配好，不是这个函数负责建出来的）复制进
/// 这次执行专属的 `work/`，返回 `work_artifacts`：指向 `work/` 目录的新 `ArtifactRef`
/// 列表。**context.artifacts 必须用这份返回值，不是原始的 `artifacts` 参数**（28 号
/// §五.1："runner.after…context.artifacts指向副本"，client.after 同一原则——钩子只能碰
/// work，不能碰 raw）。`relative_path` 保持不变（产物的逻辑身份，不因为落到隔离目录而
/// 改变），只有 `path` 更新为 `work/` 目录下的绝对路径。
///
/// 2026-09-08 复核（第三轮）之前，这个函数还会先把 `artifacts` 复制进一份独立的 `raw/`
/// （`isolation_root(job_id, attempt_id)` 下），再从那份 raw 复制出 work——这是历史上
/// 解决"F4 新回归①：返回的产物路径在进程结束后不存在"的办法。复核者指出那个办法本身
/// 有问题：调用方（`run_client_after_hook`）算出 attempt_id 之前不知道这个 raw/ 该建在
/// 哪，于是下载目标只能先落在另一个（job 级或 invocation 级）暂存目录，形成"两个稳定
/// 路径，事件通道说一个，最终记录说另一个"的不一致；差量基线 seed 复制还证明了这类共享
/// 暂存目录本身也不安全。现在的办法是从根上解决："raw" 从一开始就是下载目标本身
/// （`run_inner` 用 invocation_id 分配、下载前就已确定、之后从不清理）——传进来的
/// `artifacts` 因此天然已经耐久，这个函数不需要再替它们复制一份"更耐久"的副本，只需要
/// 完成 work 这一半：钩子要改的是它自己的副本，不是这份已经耐久的原始产物。
pub fn publish_work(
    dirs: &HookIsolationDirs,
    artifacts: &[ArtifactRef],
) -> io::Result<Vec<ArtifactRef>> {
    let mut work_artifacts = Vec::with_capacity(artifacts.len());
    for artifact in artifacts {
        let work_dst = safe_join(&dirs.work, artifact);
        if let Some(parent) = work_dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        copy_artifact(artifact.kind, Path::new(&artifact.path), &work_dst)?;
        work_artifacts.push(ArtifactRef {
            path: work_dst.display().to_string(),
            ..artifact.clone()
        });
    }
    Ok(work_artifacts)
}

/// `relative_path` 来自 manager 转发的上报，不是完全可信的本地输入（跟 `cli::pull::
/// safe_artifact_dest` 面对的是同一个不可信来源）——分段含 `..`/绝对路径，或者会创建的
/// 目录经符号链接逃逸 `root`，都退化成 `root/<artifact.id>`：`id` 是这个模块的调用方
/// （`cli::pull`）自己合成的（`art_<index>`），保证唯一、保证不含任何路径分隔符或 `..`，
/// 不需要再从不可信的 relative_path 里"抽取一个看起来还算干净的名字"——直接用它就是
/// 逃逸不可能发生的答案，比 `cli::pull::fallback_artifact_dest` 那套从 name 里
/// `file_name()` 的做法更简单，因为这里有一个 `cli::pull` 当时还没有的、天然安全的
/// 字段可以直接用。
fn safe_join(root: &Path, artifact: &ArtifactRef) -> PathBuf {
    let candidate = Path::new(&artifact.relative_path);
    let is_safe = !artifact.relative_path.is_empty()
        && !candidate.is_absolute()
        && candidate
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)));
    if is_safe {
        let joined = root.join(candidate);
        if let Some(parent) = joined.parent()
            && crate::cli::pull::dir_creation_stays_within(root, parent)
        {
            return joined;
        }
    }
    root.join(&artifact.id)
}

/// 复制单个产物条目（当前只会是 `File`——`kind` 恒 `ArtifactKind::File`，见
/// `pull::result::PullResult` 构造处；`Symlink` 分支是给 28 号 §八"目录产物"那批预留的
/// 完整实现，本批没有生产者会产出它，但既然 `ArtifactKind` 已经有这个变体，这个函数就
/// 应该对它给出正确行为，不是留一个只在未来某天才会暴露的半成品）。
pub fn copy_artifact(kind: ArtifactKind, src: &Path, dst: &Path) -> io::Result<CopyMode> {
    match kind {
        ArtifactKind::Symlink => {
            let target = std::fs::read_link(src)?;
            let _ = std::fs::remove_file(dst); // 目标可能是上一次残留的同名文件/链接。
            // 两个平台两条**互斥的出口**，各自写完整——不要写成"unix 建链接、非 unix 早返回、
            // 后面再放一个无条件的 `Ok`"：那样在非 unix 上会得到 `unreachable expression`
            // 警告（编译器在说"这行永远到不了"），而那个警告恰好就是这条边界的正确性证据，
            // 拿 `#[allow]` 压掉它等于把证据扔了。
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&target, dst)?;
                // 符号链接没有"CoW 克隆 vs 整字节复制"的区分——重建链接本身就是唯一手段，
                // 这里统一报 FullCopy（字面意思是"不是 CoW 克隆"，不代表低效：重建一个符号
                // 链接的成本本来就是常数级的，跟文件大小无关）。
                Ok(CopyMode::FullCopy)
            }
            #[cfg(not(unix))]
            {
                // **明确失败**，不静默降级成"复制一份普通文件"（§3.3 点名的三条禁止之一：
                // 不允许静默跟随 symlink / 复制目标内容 / 把 symlink 当普通文件）。
                // `target` 在这里没有消费方，显式丢弃以免警告盖住这段代码真正的意图。
                let _ = target;
                Err(io::Error::other(
                    "符号链接产物复制在当前平台不支持（见 docs/design/34 §3.3：不允许把 symlink 当普通文件）",
                ))
            }
        }
        ArtifactKind::File => copy_file(src, dst),
    }
}

fn copy_file(src: &Path, dst: &Path) -> io::Result<CopyMode> {
    let mode = forge_proto::cow::copy_file_cow(src, dst)?;
    if mode == CopyMode::FullCopy {
        tracing::debug!(
            src = %src.display(), dst = %dst.display(),
            "产物复制退化为整字节复制（CoW 不可用：跨文件系统、目标文件系统不支持克隆，或非 macOS/Linux 平台）\
             ——这不是错误，只是磁盘占用会比 CoW 路径更高"
        );
    }
    Ok(mode)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "forge-hooks-isolation-test-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn artifact(relative_path: &str, id: &str) -> ArtifactRef {
        ArtifactRef {
            id: id.to_string(),
            relative_path: relative_path.to_string(),
            path: String::new(), // 调用方每个测试自己填 path 再用。
            kind: ArtifactKind::File,
            size: 0,
            digest: None,
        }
    }

    #[test]
    fn isolation_root_按job_attempt分层且不与pull的共享输出目录混用() {
        let project_root = Path::new("/tmp/proj");
        let root = isolation_root(project_root, "job_x", "att_1");
        assert_eq!(
            root,
            PathBuf::from("/tmp/proj/.forge/local-actions/job_x/att_1")
        );
    }

    #[test]
    fn prepare_isolation_dirs_建出两个空目录() {
        let base = temp_dir("prepare");
        let dirs = prepare_isolation_dirs(&base).unwrap();
        assert!(dirs.work.is_dir());
        assert!(dirs.result.is_dir());
        assert_eq!(
            std::fs::read_dir(&dirs.result).unwrap().count(),
            0,
            "result 初始必须为空"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 核心安全属性：work 是独立字节，不是源产物（"raw"，2026-09-08 复核第三轮之后不再由
    /// 这个模块创建，这里用 `src_dir` 模拟调用方已经准备好的耐久位置）的 hardlink——
    /// mutate work 之后源文件必须原样不变。这是"绝不 hardlink"这条设计要求在测试里唯一
    /// 有判别力的验证方式：读内容相同不能区分 hardlink 和真复制，只有"改一份、看另一份
    /// 变不变"才能。
    #[test]
    fn publish_work_修改work不影响源产物_不是hardlink() {
        let base = temp_dir("not-hardlink");
        let src_dir = base.join("pull-out"); // 模拟调用方已经分配好的耐久下载位置。
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(src_dir.join("app.apk"), b"original bytes").unwrap();

        let dirs = prepare_isolation_dirs(&base.join("isolation")).unwrap();
        let mut a = artifact("app.apk", "art_0");
        a.path = src_dir.join("app.apk").display().to_string();

        let work_artifacts = publish_work(&dirs, &[a]).unwrap();
        assert_eq!(work_artifacts.len(), 1);
        assert_eq!(
            work_artifacts[0].relative_path, "app.apk",
            "relative_path 不因隔离而改变"
        );
        assert_eq!(
            work_artifacts[0].path,
            dirs.work.join("app.apk").display().to_string()
        );

        // 反证：改之前源文件和 work 内容相同，先确认这一点没错（§㊸）。
        let src_before = std::fs::read(src_dir.join("app.apk")).unwrap();
        assert_eq!(src_before, b"original bytes");

        // 原地"签名"：改写 work 里的字节。
        std::fs::write(
            dirs.work.join("app.apk"),
            b"signed bytes, different length!",
        )
        .unwrap();

        let src_after = std::fs::read(src_dir.join("app.apk")).unwrap();
        assert_eq!(
            src_after, b"original bytes",
            "源产物必须原样不变——如果这里失败，说明复制其实是 hardlink"
        );

        let work_after = std::fs::read(dirs.work.join("app.apk")).unwrap();
        assert_eq!(work_after, b"signed bytes, different length!");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn safe_join_relative_path含dotdot时退化成artifact_id_不逃逸root() {
        let base = temp_dir("escape-dotdot");
        let dirs = prepare_isolation_dirs(&base.join("isolation")).unwrap();
        let mut a = artifact("../../etc/passwd", "art_7");
        let src_dir = base.join("pull-out");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(src_dir.join("evil"), b"payload").unwrap();
        a.path = src_dir.join("evil").display().to_string();

        let work_artifacts = publish_work(&dirs, &[a]).unwrap();
        assert_eq!(work_artifacts.len(), 1);
        let path = PathBuf::from(&work_artifacts[0].path);
        assert!(
            path.starts_with(&dirs.work),
            "退化路径必须仍在 work/ 内部: {path:?}"
        );
        assert_eq!(
            path,
            dirs.work.join("art_7"),
            "退化成 artifact.id，不尝试从不可信输入里抽取名字"
        );
        assert!(
            !dirs
                .work
                .join("..")
                .join("..")
                .join("etc")
                .join("passwd")
                .exists()
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn safe_join_absolute_relative_path同样退化成artifact_id() {
        let base = temp_dir("escape-absolute");
        let dirs = prepare_isolation_dirs(&base.join("isolation")).unwrap();
        let mut a = artifact("/etc/passwd", "art_9");
        let src_dir = base.join("pull-out");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(src_dir.join("evil"), b"payload").unwrap();
        a.path = src_dir.join("evil").display().to_string();

        let work_artifacts = publish_work(&dirs, &[a]).unwrap();
        assert_eq!(
            PathBuf::from(&work_artifacts[0].path),
            dirs.work.join("art_9")
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn copy_artifact_symlink_重建链接而不是复制目标内容() {
        let base = temp_dir("symlink");
        let target_dir = base.join("target-dir");
        std::fs::create_dir_all(&target_dir).unwrap();
        std::fs::write(target_dir.join("real.txt"), b"real content").unwrap();
        let link_src = base.join("link-src");
        std::os::unix::fs::symlink(target_dir.join("real.txt"), &link_src).unwrap();

        let dst = base.join("link-dst");
        let mode = copy_artifact(ArtifactKind::Symlink, &link_src, &dst).unwrap();
        assert_eq!(mode, CopyMode::FullCopy);
        assert!(
            dst.symlink_metadata().unwrap().file_type().is_symlink(),
            "目标应该仍是一个符号链接，不是被解引用复制的普通文件"
        );
        assert_eq!(
            std::fs::read_link(&dst).unwrap(),
            target_dir.join("real.txt")
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn publish_work_多个产物各自独立不互相干扰() {
        let base = temp_dir("multi");
        let src_dir = base.join("pull-out");
        std::fs::create_dir_all(src_dir.join("flavorA")).unwrap();
        std::fs::create_dir_all(src_dir.join("flavorB")).unwrap();
        std::fs::write(src_dir.join("flavorA/app.apk"), b"flavor A").unwrap();
        std::fs::write(src_dir.join("flavorB/app.apk"), b"flavor B").unwrap();

        let dirs = prepare_isolation_dirs(&base.join("isolation")).unwrap();
        let mut a = artifact("flavorA/app.apk", "art_0");
        a.path = src_dir.join("flavorA/app.apk").display().to_string();
        let mut b = artifact("flavorB/app.apk", "art_1");
        b.path = src_dir.join("flavorB/app.apk").display().to_string();

        let work_artifacts = publish_work(&dirs, &[a, b]).unwrap();
        assert_eq!(work_artifacts.len(), 2);
        assert_eq!(
            std::fs::read(dirs.work.join("flavorA/app.apk")).unwrap(),
            b"flavor A"
        );
        assert_eq!(
            std::fs::read(dirs.work.join("flavorB/app.apk")).unwrap(),
            b"flavor B"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
