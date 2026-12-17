//! D 档 T12：runner 的 Iroh Endpoint 身份（13-04 §5.1）。
//!
//! 一个 Endpoint 身份 = 一个 Ed25519 secret key。**必须持久化**（否则重启后 EndpointId 变了，
//! Manager 已绑定的 Endpoint 就跟本地 key 对不上，见 `state.rs::endpoint_id` 的核对逻辑）。
//! 文件权限 0600（验收第 1 条「key 0600」）——secret key 是敏感凭据，不该被同机其它用户读。

use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use iroh::SecretKey;

/// 一个已加载/已创建的 Endpoint 身份：secret key + 它的 endpoint id（`secret_key.public()` 的
/// 字符串投影，跟 `state.rs::RunnerState.endpoint_id` 核对用）。
pub struct RunnerEndpointIdentity {
    pub secret_key: SecretKey,
    pub endpoint_id: String,
}

impl RunnerEndpointIdentity {
    /// 从 `path` 加载，不存在则生成并落盘（0600）。生成的 key 是随机的（`SecretKey::generate()`），
    /// 不预置——文档明确「不预置 Endpoint key，让注册流程真实生成」。
    pub fn load_or_create(path: &Path) -> Result<Self> {
        // 2026-08-31（排查 pull.rs 的 symlink 逃逸检测时顺手 grep 出的同类 exists() 用法，
        // 核实后性质不同，如实记录）：`exists()` 对指向不存在目标的悬空符号链接返回
        // false，会把"这里已经有一个（坏掉的）条目"误判成"什么都没有"，走到下面的生成
        // 分支。**但实测这里不会真的写穿链接**——`write()` 用 `OpenOptions::create_new(true)`
        // （下方），POSIX `open(O_CREAT|O_EXCL)` 对末端是符号链接的路径一律按"已存在"报
        // `EEXIST`、不会跟随链接去创建目标，这条底线不依赖这里的判断。改用
        // `symlink_metadata` 纯粹是让错误路径更准确（交给 `load()` 显式报"读不出来"，
        // 而不是绕一圈撞上 `write()` 的 EEXIST），不是修一个真实的越界写入漏洞。
        if path.symlink_metadata().is_ok() {
            let secret_key = Self::load(path)?;
            let endpoint_id = secret_key.public().to_string();
            return Ok(Self { secret_key, endpoint_id });
        }

        let secret_key = SecretKey::generate();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("创建 iroh endpoint key 所在目录失败: {}", parent.display()))?;
        }
        Self::write(path, &secret_key)?;
        let endpoint_id = secret_key.public().to_string();
        Ok(Self { secret_key, endpoint_id })
    }

    /// 读文件并校验权限是 0600——权限不是 0600 时报错（不是悄悄 chmod：权限异常说明文件可能
    /// 被别的东西动过，chmod 会掩盖这个事实）。
    pub fn load(path: &Path) -> Result<SecretKey> {
        Self::verify_permissions(path)?;
        let bytes = std::fs::read(path)
            .with_context(|| format!("读取 iroh endpoint key 失败: {}", path.display()))?;
        let key_bytes: [u8; 32] = bytes
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("iroh endpoint key 文件长度不是 32 字节: {}", path.display()))?;
        Ok(SecretKey::from_bytes(&key_bytes))
    }

    /// 写文件，显式 0600 权限（Unix）。`OpenOptionsExt::mode` 只在 Unix 生效，非 Unix 平台
    /// （Windows）退化成默认权限——本 runner 生产目标是 Linux 容器（13-05 §3.2），Windows 权限
    /// ACL 是文档「待验证项」之一，这里不做跨平台 ACL 处理。
    fn write(path: &Path, secret_key: &SecretKey) -> Result<()> {
        use std::io::Write;

        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(path)
            .with_context(|| format!("创建 iroh endpoint key 失败: {}", path.display()))?;
        file.write_all(&secret_key.to_bytes())
            .with_context(|| format!("写入 iroh endpoint key 失败: {}", path.display()))?;
        file.sync_all()
            .with_context(|| format!("同步 iroh endpoint key 到磁盘失败: {}", path.display()))?;
        Ok(())
    }

    /// 校验文件权限是 0600（Unix）。不是 0600 报错，不悄悄 chmod。
    fn verify_permissions(path: &Path) -> Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = std::fs::metadata(path)
                .with_context(|| format!("读取 iroh endpoint key 元数据失败: {}", path.display()))?;
            let mode = meta.permissions().mode() & 0o777;
            if mode != 0o600 {
                bail!("iroh endpoint key 权限不是 0600（当前 {mode:o}）: {}", path.display());
            }
        }
        #[cfg(not(unix))]
        {
            let _ = path;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_key_path(name: &str) -> std::path::PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::env::temp_dir().join(format!("forge-runner-test-iroh-key-{name}-{}-{id}", std::process::id()))
    }

    #[test]
    fn load_or_create_generates_then_reloads_stable_endpoint_id() {
        let path = temp_key_path("stable");

        // 第一次：生成。
        let id1 = RunnerEndpointIdentity::load_or_create(&path).unwrap();
        assert!(path.exists());

        // 第二次：从文件重新加载，endpoint_id 必须一致（「重启 Endpoint 稳定」验收）。
        let id2 = RunnerEndpointIdentity::load_or_create(&path).unwrap();
        assert_eq!(id1.endpoint_id, id2.endpoint_id, "重启后 EndpointId 必须稳定");

        let _ = std::fs::remove_file(&path);
    }

    /// 2026-08-31：`load_or_create` 用 `exists()` 判断"要不要走生成分支"，对指向不存在
    /// 目标的悬空 symlink 会误判成"路径为空"，绕到生成分支——`write()` 的 `create_new(true)`
    /// 本身会挡住真正的越界写（POSIX `O_EXCL` 对已存在的符号链接一律报 `EEXIST`，不跟随
    /// 链接创建目标，见函数上方注释），所以旧代码在这个场景下也不会静默成功，而是绕一圈
    /// 撞上 `write()` 的 EEXIST 报错。这条测试证明改用 `symlink_metadata` 之后错误路径更
    /// 直接：悬空链接被识别为"已有条目"，直接走 `load()` 报出"读不出来"，而不是绕远路。
    #[cfg(unix)]
    #[test]
    fn load_or_create_treats_a_dangling_symlink_as_an_existing_entry_and_errors_via_load() {
        let path = temp_key_path("dangling-symlink");
        let nonexistent_target = temp_key_path("dangling-symlink-target");
        assert!(!nonexistent_target.exists(), "测试前提：这个目标本来就不该存在");
        std::os::unix::fs::symlink(&nonexistent_target, &path).expect("创建符号链接失败");

        let result = RunnerEndpointIdentity::load_or_create(&path);
        assert!(result.is_err(), "悬空符号链接下必须显式报错，不能静默生成新 key");
        assert!(!nonexistent_target.exists(), "不应该在符号链接指向的位置创建任何东西");

        let _ = std::fs::remove_file(&path);
    }

    #[cfg(unix)]
    #[test]
    fn created_key_has_0600_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_key_path("perm");
        let _ = RunnerEndpointIdentity::load_or_create(&path).unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600, "key 文件必须是 0600");
        let _ = std::fs::remove_file(&path);
    }

    #[cfg(unix)]
    #[test]
    fn load_rejects_key_with_wrong_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_key_path("wrong-perm");
        let _ = RunnerEndpointIdentity::load_or_create(&path).unwrap();
        // 把权限改成 0644，load 必须拒绝（不是悄悄 chmod 回来）。
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(&path, perms).unwrap();
        assert!(RunnerEndpointIdentity::load(&path).is_err(), "权限不是 0600 时 load 必须报错");
        let _ = std::fs::remove_file(&path);
    }
}
