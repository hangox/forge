//! 供 client/runner 共用的文件 CoW 复制原语。
//!
//! 共享缓存和 job 隔离都需要同一个安全属性：源与目标必须拥有独立 inode，不能用
//! hardlink。macOS 优先原生 `clonefile(2)`（目录树整树单次系统调用 CoW 克隆，避免逐文件
//! fork `/bin/cp` 带来几十秒进程开销），Linux 目录树优先单次 `cp --reflink=auto`，单文件
//! 优先 `cp --reflink=always`；不支持时退化成逐项/整字节复制，功能仍正确，只是成本更高。

use std::io;
use std::path::Path;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::process::{Command, Stdio};

#[cfg(target_os = "macos")]
const CLONE_NOFOLLOW: u32 = 0x0001;

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn clonefile(
        src: *const std::ffi::c_char,
        dst: *const std::ffi::c_char,
        flags: u32,
    ) -> std::ffi::c_int;
}

#[cfg(target_os = "macos")]
fn clonefile_macos(src: &Path, dst: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let src_c = CString::new(src.as_os_str().as_bytes())
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
    let dst_c = CString::new(dst.as_os_str().as_bytes())
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
    // 使用 CLONE_NOFOLLOW，避免把符号链接解引用成副本实体
    let rc = unsafe { clonefile(src_c.as_ptr(), dst_c.as_ptr(), CLONE_NOFOLLOW) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// 一次普通文件复制使用的手段，仅用于日志和测试，不改变复制结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyMode {
    CopyOnWrite,
    FullCopy,
}

/// 复制一个普通文件，不创建 hardlink。
pub fn copy_file_cow(src: &Path, dst: &Path) -> io::Result<CopyMode> {
    #[cfg(target_os = "macos")]
    {
        let predicted_same_fs = dst
            .parent()
            .map(|parent| same_filesystem(src, parent))
            .transpose()?
            .unwrap_or(false);
        if predicted_same_fs {
            match clonefile_macos(src, dst) {
                Ok(()) => return Ok(CopyMode::CopyOnWrite),
                Err(err) => {
                    return full_copy_after_cow_failure(
                        src,
                        dst,
                        format!("clonefile(2) 失败: {err}"),
                    );
                }
            }
        }
        let result = Command::new("cp")
            .arg("-c")
            .arg(src)
            .arg(dst)
            .stderr(Stdio::null())
            .status();
        match result {
            Ok(status) if status.success() => Ok(CopyMode::FullCopy),
            Ok(status) => full_copy_after_cow_failure(src, dst, format!("cp -c 退出状态 {status}")),
            Err(err) => full_copy_after_cow_failure(
                src,
                dst,
                format!(
                    "cp -c 调用失败（kind={:?}, errno={:?}: {err})",
                    err.kind(),
                    err.raw_os_error()
                ),
            ),
        }
    }

    #[cfg(target_os = "linux")]
    {
        let result = Command::new("cp")
            .arg("--reflink=always")
            .arg(src)
            .arg(dst)
            .stderr(Stdio::null())
            .status();
        match result {
            Ok(status) if status.success() => Ok(CopyMode::CopyOnWrite),
            Ok(status) => full_copy_after_cow_failure(
                src,
                dst,
                format!("cp --reflink=always 退出状态 {status}"),
            ),
            Err(err) => full_copy_after_cow_failure(
                src,
                dst,
                format!(
                    "cp --reflink=always 调用失败（kind={:?}, errno={:?}: {err})",
                    err.kind(),
                    err.raw_os_error()
                ),
            ),
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        std::fs::copy(src, dst)?;
        Ok(CopyMode::FullCopy)
    }
}

fn full_copy_after_cow_failure(
    src: &Path,
    dst: &Path,
    cow_failure: String,
) -> io::Result<CopyMode> {
    if let Err(err) = std::fs::remove_file(dst)
        && err.kind() != io::ErrorKind::NotFound
    {
        return Err(io::Error::new(
            err.kind(),
            format!(
                "CoW 复制失败（{cow_failure}），清理 fallback 目标失败（kind={:?}, errno={:?}: {err}）",
                err.kind(),
                err.raw_os_error()
            ),
        ));
    }
    std::fs::copy(src, dst).map(|_| CopyMode::FullCopy).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!(
                "CoW 复制失败（{cow_failure}），整字节 fallback 也失败（kind={:?}, errno={:?}: {err}）",
                err.kind(),
                err.raw_os_error()
            ),
        )
    })
}

/// 递归复制一棵目录树，保留符号链接本身，不跟随链接。
///
/// `dst` 必须不存在；调用方若要替换旧树，应先在自己的原子切换流程中处理旧目录。
pub fn copy_tree_cow(src: &Path, dst: &Path) -> io::Result<()> {
    let src_meta = std::fs::symlink_metadata(src)?;
    if !src_meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("CoW 目录复制的源不是目录：{}", src.display()),
        ));
    }

    #[cfg(target_os = "macos")]
    {
        if dst.symlink_metadata().is_err() {
            let same_fs = dst
                .parent()
                .map(|parent| same_filesystem(src, parent))
                .transpose()?
                .unwrap_or(false);
            if same_fs && clonefile_macos(src, dst).is_ok() {
                return Ok(());
            }
            if dst.symlink_metadata().is_ok() {
                let _ = std::fs::remove_dir_all(dst);
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        // `dst` 尚未存在时，单进程 cp -R 可把 src 整体复制到 dst，避免逐文件 fork 进程
        if dst.symlink_metadata().is_err() {
            let status = Command::new("cp")
                .args(["-R", "--no-dereference", "--preserve=mode,timestamps", "--reflink=auto"])
                .arg(src)
                .arg(dst)
                .stderr(Stdio::null())
                .status();
            if status.is_ok_and(|s| s.success()) {
                return Ok(());
            }
            if dst.symlink_metadata().is_ok() {
                let _ = std::fs::remove_dir_all(dst);
            }
        }
    }

    std::fs::create_dir(dst)?;
    copy_tree_entries(src, dst)
}

fn copy_tree_entries(src: &Path, dst: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let source = entry.path();
        let target = dst.join(entry.file_name());
        let metadata = std::fs::symlink_metadata(&source)?;
        if metadata.file_type().is_symlink() {
            copy_symlink(&source, &target)?;
        } else if metadata.is_dir() {
            std::fs::create_dir(&target)?;
            copy_tree_entries(&source, &target)?;
        } else if metadata.is_file() {
            copy_file_cow(&source, &target)?;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("CoW 目录复制不支持的文件类型：{}", source.display()),
            ));
        }
    }
    Ok(())
}

fn copy_symlink(src: &Path, dst: &Path) -> io::Result<()> {
    let target = std::fs::read_link(src)?;
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, dst)
    }
    #[cfg(windows)]
    {
        let metadata = std::fs::metadata(src);
        if metadata.as_ref().is_ok_and(|m| m.is_dir()) {
            std::os::windows::fs::symlink_dir(target, dst)
        } else {
            std::os::windows::fs::symlink_file(target, dst)
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = target;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("当前平台不支持复制符号链接：{}", src.display()),
        ))
    }
}

#[cfg(target_os = "macos")]
fn same_filesystem(src: &Path, dst_parent: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let src_dev = std::fs::metadata(src)?.dev();
    let dst_dev = std::fs::metadata(dst_parent)?.dev();
    Ok(src_dev == dst_dev)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_dir(name: &str) -> PathBuf {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "forge-proto-cow-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn copy_tree_cow_makes_independent_regular_files() {
        let root = temp_dir("independent");
        let src = root.join("src");
        let dst = root.join("dst");
        std::fs::create_dir_all(src.join("nested")).unwrap();
        std::fs::write(src.join("nested/file"), b"before").unwrap();

        copy_tree_cow(&src, &dst).unwrap();
        std::fs::write(dst.join("nested/file"), b"after").unwrap();
        assert_eq!(std::fs::read(src.join("nested/file")).unwrap(), b"before");
        assert_eq!(std::fs::read(dst.join("nested/file")).unwrap(), b"after");

        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn copy_file_cow_falls_back_when_reflink_leaves_a_read_only_target() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::var_os("FORGE_COW_TEST_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| temp_dir("linux-fallback"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let src = root.join("src");
        let dst = root.join("dst");
        std::fs::write(&src, b"new bytes").unwrap();
        std::fs::write(&dst, b"leftover from failed CoW").unwrap();
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o444)).unwrap();
        std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o400)).unwrap();

        let mode = copy_file_cow(&src, &dst).unwrap();
        assert_eq!(mode, CopyMode::FullCopy);
        assert_eq!(std::fs::read(&dst).unwrap(), b"new bytes");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn full_copy_fallback_replaces_a_read_only_leftover_target() {
        let root = temp_dir("fallback");
        let src = root.join("src");
        let dst = root.join("dst");
        std::fs::write(&src, b"new bytes").unwrap();
        std::fs::write(&dst, b"leftover from failed CoW").unwrap();
        let mut permissions = std::fs::metadata(&dst).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&dst, permissions).unwrap();

        let mode =
            full_copy_after_cow_failure(&src, &dst, "forced unsupported".to_string()).unwrap();
        assert_eq!(mode, CopyMode::FullCopy);
        assert_eq!(std::fs::read(&dst).unwrap(), b"new bytes");

        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn copy_tree_cow_preserves_symlinks_without_following_them() {
        let root = temp_dir("symlink");
        let src = root.join("src");
        let dst = root.join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("target"), b"target").unwrap();
        std::os::unix::fs::symlink("target", src.join("link")).unwrap();

        copy_tree_cow(&src, &dst).unwrap();
        assert!(
            dst.join("link")
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_link(dst.join("link")).unwrap(),
            PathBuf::from("target")
        );
        assert_eq!(std::fs::read(dst.join("link")).unwrap(), b"target");

        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn copy_tree_cow_assigns_distinct_inodes_and_preserves_readonly_files() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let root = temp_dir("distinct-inodes");
        let src = root.join("src");
        let dst = root.join("dst");
        std::fs::create_dir_all(src.join("nested")).unwrap();
        let src_file = src.join("nested/readonly.txt");
        std::fs::write(&src_file, b"immutable-payload").unwrap();
        std::fs::set_permissions(&src_file, std::fs::Permissions::from_mode(0o444)).unwrap();

        copy_tree_cow(&src, &dst).unwrap();
        let dst_file = dst.join("nested/readonly.txt");
        assert_eq!(std::fs::read(&dst_file).unwrap(), b"immutable-payload");
        assert_ne!(
            std::fs::metadata(&src_file).unwrap().ino(),
            std::fs::metadata(&dst_file).unwrap().ino()
        );
        // 测试清理前恢复写权限以免 remove_dir_all 在受限环境失败
        let _ = std::fs::set_permissions(&src_file, std::fs::Permissions::from_mode(0o644));
        let _ = std::fs::set_permissions(&dst_file, std::fs::Permissions::from_mode(0o644));
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn copy_file_cow_uses_macos_clonefile_with_distinct_inode() {
        use std::os::unix::fs::MetadataExt;

        let root = temp_dir("macos-clonefile");
        let src = root.join("src.bin");
        let dst = root.join("dst.bin");
        std::fs::write(&src, b"hello clonefile").unwrap();

        let mode = copy_file_cow(&src, &dst).unwrap();
        assert_eq!(mode, CopyMode::CopyOnWrite);
        assert_eq!(std::fs::read(&dst).unwrap(), b"hello clonefile");
        assert_ne!(
            std::fs::metadata(&src).unwrap().ino(),
            std::fs::metadata(&dst).unwrap().ino()
        );
        let _ = std::fs::remove_dir_all(root);
    }
}
