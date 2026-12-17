//! `forge-shim` 零依赖静态二进制的定位与安装（docs/design/47 §4.4 / §4.5）。
//!
//! 与 `pause_program.rs` 遵循同一 DooD 宿主机可见路径规则：
//!   - Runner 将 `forge-shim` 幂等安装到 `<workspace_root>/.forge-bin/forge-shim`（`0o755`）；
//!   - 单个槽位 `ws/<key>/.runtime/bin/<cmd>` 创建指向 `<workspace_root>/.forge-bin/forge-shim`
//!     的符号链接；
//!   - 构建容器以同宿主路径只读挂载 `<workspace_root>/.forge-bin:<workspace_root>/.forge-bin:ro`
//!     及 `<ws.dir>/.runtime:/run/forge:ro`，从而使该符号链接在 Docker 容器内与 macOS Host 上同时有效。

use std::path::{Path, PathBuf};

const FORGE_BIN_DIR: &str = ".forge-bin";

/// 环境变量覆盖：允许部署或测试环境显式指定 `forge-shim` 二进制路径。
pub const SHIM_BIN_ENV: &str = "FORGE_SHIM_BIN";

/// 容器内挂载 `.runtime` 的固定只读目录。
pub const CONTAINER_RUNTIME_DIR: &str = "/run/forge";
pub const CONTAINER_RUNTIME_BIN_DIR: &str = "/run/forge/bin";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShimProgram {
    /// `<workspace_root>/.forge-bin/forge-shim` 的绝对路径（容器同路径 `:ro` 挂载）。
    pub host_path: PathBuf,
    /// `<workspace_root>/.forge-bin` 目录路径。
    pub bin_dir: PathBuf,
    pub from_env: bool,
}

/// 查找 `forge-shim` 二进制：显式路径 → `FORGE_SHIM_BIN` → Runner 可执行文件同级 `forge-shim`。
pub fn locate(explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        return if p.is_file() {
            Ok(p.to_path_buf())
        } else {
            Err(format!(
                "显式指定的 forge-shim 不存在或不是文件：{}",
                p.display()
            ))
        };
    }
    if let Ok(raw) = std::env::var(SHIM_BIN_ENV)
        && !raw.is_empty()
    {
        let p = PathBuf::from(&raw);
        return if p.is_file() {
            Ok(p)
        } else {
            Err(format!("{SHIM_BIN_ENV}={raw} 指向的不是一个有效文件"))
        };
    }
    let exe = std::env::current_exe().map_err(|e| format!("读取 runner 可执行文件路径失败: {e}"))?;
    let sibling = exe.with_file_name("forge-shim");
    if sibling.is_file() {
        return Ok(sibling);
    }
    Err(format!(
        "找不到 forge-shim：未设置 {SHIM_BIN_ENV} 且同级路径 {} 不存在",
        sibling.display()
    ))
}

/// 将 `forge-shim` 原子、幂等地安装到 `<workspace_root>/.forge-bin/forge-shim`。
pub fn install(workspace_root: &Path, source: &Path) -> Result<ShimProgram, String> {
    let dir = workspace_root.join(FORGE_BIN_DIR);
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建 {} 失败: {e}", dir.display()))?;
    let target = dir.join("forge-shim");

    let same = match (std::fs::read(source), std::fs::read(&target)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if !same {
        let tmp = dir.join(format!(".forge-shim.tmp.{}", std::process::id()));
        std::fs::copy(source, &tmp)
            .map_err(|e| format!("复制 {} → {} 失败: {e}", source.display(), tmp.display()))?;
        set_executable(&tmp)?;
        std::fs::rename(&tmp, &target)
            .map_err(|e| format!("重命名 {} → {} 失败: {e}", tmp.display(), target.display()))?;
    }
    set_executable(&target)?;

    Ok(ShimProgram {
        host_path: target,
        bin_dir: dir,
        from_env: std::env::var(SHIM_BIN_ENV).is_ok_and(|v| !v.is_empty()),
    })
}

/// 一步完成定位与安装（供 `workspace_init` 激活 `.runtime/` 时按需调用）。
pub fn ensure_installed(workspace_root: &Path) -> Result<ShimProgram, String> {
    let existing = workspace_root.join(FORGE_BIN_DIR).join("forge-shim");
    match locate(None) {
        Ok(source) => install(workspace_root, &source),
        Err(err) => {
            if existing.is_file() {
                set_executable(&existing)?;
                Ok(ShimProgram {
                    host_path: existing,
                    bin_dir: workspace_root.join(FORGE_BIN_DIR),
                    from_env: false,
                })
            } else {
                Err(err)
            }
        }
    }
}

fn needs_chmod(mode: u32) -> bool {
    mode & 0o111 != 0o111
}

fn set_executable(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = std::fs::metadata(path)
            .map_err(|e| format!("读取 {} 元数据失败: {e}", path.display()))?;
        let mode = meta.permissions().mode();
        if !needs_chmod(mode) {
            return Ok(());
        }
        let mut perm = meta.permissions();
        perm.set_mode(0o755);
        std::fs::set_permissions(path, perm).map_err(|e| {
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                let (euid, _) = crate::ownership::current_identity();
                format!(
                    "给 {} 设置 0755 可执行权限失败: {e}（文件属主 uid={}，当前 euid={euid}）",
                    path.display(),
                    meta.uid()
                )
            } else {
                format!("给 {} 设置可执行权限失败: {e}", path.display())
            }
        })
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        let _ = needs_chmod(0o755);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_is_idempotent_and_marks_executable() {
        let dir = std::env::temp_dir().join(format!(
            "forge-shim-prog-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fake_src = dir.join("fake-shim-src");
        std::fs::write(&fake_src, b"#!/bin/sh\nexit 0\n").unwrap();

        let ws_root = dir.join("ws-root");
        let installed = install(&ws_root, &fake_src).unwrap();
        assert_eq!(installed.host_path, ws_root.join(".forge-bin/forge-shim"));
        assert!(installed.host_path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&installed.host_path)
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o111, 0o111);
        }

        // 第二次安装内容相同应幂等成功
        let installed_again = install(&ws_root, &fake_src).unwrap();
        assert_eq!(installed_again.host_path, installed.host_path);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
