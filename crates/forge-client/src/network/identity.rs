//! D 档 T15：client 的 Iroh Endpoint 身份（13-03 §4.3）。
//!
//! 一个 Endpoint 身份 = 一个 Ed25519 secret key。**必须持久化**（否则重启后 EndpointId 变了，
//! Manager 已绑定的 Endpoint 就跟本地 key 对不上）。文件权限 0600（验收「endpoint key 创建
//! 瞬间 0600」）——secret key 是敏感凭据，不该被同机其它用户读。
//!
//! 存储格式（13-03 §4.2）：**小写 hex 的 32 字节 secret + newline**，不用 TOML/JSON——裸 hex
//! 没有字段名，避免"哪个字段是 key"的格式误解。注意这与 forge-runner 的 identity（存裸 32 字节）
//! 不同：两侧文件是不同机器上的不同文件，无跨端兼容要求，各自照自己的设计文档写。

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use iroh::SecretKey;

/// 一个已加载/已创建的 Endpoint 身份：secret key + 它落盘的路径。
pub struct EndpointIdentity {
    secret_key: SecretKey,
    #[allow(dead_code)] // T15：rotate 流程和将来 Endpoint 重建都要知道 key 从哪来
    path: PathBuf,
}

impl EndpointIdentity {
    /// 从 `path` 加载，不存在则生成并落盘（0600）。生成的 key 是随机的，不预置——文档明确
    /// 「不预置 Endpoint key，让注册流程真实生成」。
    pub fn load_or_create(path: &Path) -> Result<Self> {
        match Self::load(path)? {
            Some(identity) => Ok(identity),
            None => Self::generate_and_store(path),
        }
    }

    /// 读文件并解析。文件不存在 → `Ok(None)`（不是错误：表示「还没生成过 key」）；存在但
    /// 内容不是合法 32 字节 hex → 报错（内容被破坏要 fail-fast，不悄悄重生成一个 key——
    /// 那样会悄悄换掉 Manager 已绑定的 EndpointId）。
    pub fn load(path: &Path) -> Result<Option<Self>> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err).with_context(|| format!("读取 endpoint key 失败: {}", path.display())),
        };
        let hex = std::str::from_utf8(&bytes)
            .with_context(|| format!("endpoint key 不是 UTF-8: {}", path.display()))?
            .trim();
        let key_bytes: [u8; 32] = hex_decode(hex)?
            .try_into()
            .map_err(|v: Vec<u8>| anyhow::anyhow!("endpoint key 长度不是 32 字节（实际 {}）: {}", v.len(), path.display()))?;
        Ok(Some(Self {
            secret_key: SecretKey::from_bytes(&key_bytes),
            path: path.to_path_buf(),
        }))
    }

    /// 生成一个新 key 并原子落盘（0600）。若 `path` 已存在则报错——不覆盖现有 key（覆盖等于
    /// 悄悄换掉已绑定的 EndpointId，那是 `--rotate-endpoint` 显式流程才允许的事，且 rotate
    /// 是「写临时路径 + 成功后 rename」，不走这里）。
    pub fn generate_and_store(path: &Path) -> Result<Self> {
        // 2026-08-31（排查 pull.rs 的 symlink 逃逸检测时顺手 grep 出的同类 exists() 用法，
        // 核实后性质不同，如实记录）：exists() 对指向不存在目标的悬空符号链接返回 false，
        // 会让这条"拒绝覆盖"检查被当成"路径为空"跳过。**但实测不会写穿链接到别处**——
        // 下面走的是 write_private_key 的临时文件 + `rename` 落地，POSIX `rename` 直接
        // 替换目标路径上的条目本身（哪怕它是符号链接），不会跟随链接去写它指向的位置，
        // 这条底线不依赖这里的判断。改用 symlink_metadata 是为了让"拒绝覆盖"这个用户
        // 可见的语义（不悄悄换掉已绑定的 EndpointId）对悬空链接同样生效，不是修一个
        // 真实的越界写入漏洞。
        if path.symlink_metadata().is_ok() {
            bail!("endpoint key 已存在，拒绝覆盖: {}", path.display());
        }
        let secret_key = SecretKey::generate();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("创建 endpoint key 所在目录失败: {}", parent.display()))?;
        }
        write_private_key(path, &secret_key)?;
        Ok(Self {
            secret_key,
            path: path.to_path_buf(),
        })
    }

    /// EndpointId 的字符串投影——`SecretKey::public()` 的 Display，64 位小写 hex，正是
    /// Manager `endpointId` schema（`^[a-f0-9]{64}$`）与提交请求 `clientEndpointId` 要的形态。
    pub fn endpoint_id(&self) -> String {
        self.secret_key.public().to_string()
    }

    pub fn secret_key(&self) -> &SecretKey {
        &self.secret_key
    }
}

/// 从 key 文件**只读**派生本机 endpointId（决策 X / docs/design/16 §4.3.1）。
///
/// ⚠️ **load（不 create）**——这是 `forge register` 删除后各命令展示/上报 endpointId 的唯一
/// 来源：key 文件不存在 → `Ok(None)`（新机器第一次走 Iroh 之前就该是 None；HttpOnly 模式
/// 从不碰 key 文件的既有约定也由此保住——**这个函数绝不触发 key 生成**）。key 的生成时机
/// 是 `select.rs` 的 `load_or_create`（首次走 Iroh 数据面时懒生成），与这里无关。
///
/// 内容损坏 → `Err`（`EndpointIdentity::load` 的 fail-fast 语义：拒绝静默重生成），调用方
/// 决定怎么展示——展示/自报场景应 warn 后取 None，不该让一个纯展示字段挂掉整个命令。
pub fn endpoint_id_at(path: &Path) -> Result<Option<String>> {
    Ok(EndpointIdentity::load(path)?.map(|identity| identity.endpoint_id()))
}

/// [`endpoint_id_at`] 的生产包装：固定读 `~/.forge/endpoint-secret.key`，任何取不到
/// （文件不存在 / 内容损坏 / 连 home 都定位不到）都返回 `None` 并打 warn——它的消费方
/// （提交请求的 `clientEndpointId`、status/report 的展示、report 的 header）全是自报/展示
/// 字段，取不到的正确行为是"这次不带"，不是让命令失败。
pub fn local_endpoint_id() -> Option<String> {
    let path = match crate::config::endpoint_secret_path() {
        Ok(path) => path,
        Err(err) => {
            tracing::warn!(error = %err, "定位 endpoint key 路径失败，clientEndpointId 按 None 上报");
            return None;
        }
    };
    match endpoint_id_at(&path) {
        Ok(id) => id,
        Err(err) => {
            // 损坏不悄悄吞：走 Iroh 时 select.rs 的 load_or_create 会撞同一个错误并 fail-fast，
            // 这里提前留一条 warn，让"为什么这次提交没带 clientEndpointId"有迹可查。
            tracing::warn!(error = %err, key = %path.display(), "读取 endpoint key 失败，clientEndpointId 按 None 上报");
            None
        }
    }
}

/// 原子写一个 endpoint key：唯一临时文件 + `create_new` + Unix inode 创建瞬间 0600 +
/// `write_all + sync_all + rename`（13-03 §4.3）。先写临时文件再 rename，避免半写状态被读到；
/// `create_new` 保证不会覆盖已存在的 key。文件内容 = 32 字节 secret 的小写 hex + newline。
fn write_private_key(path: &Path, secret_key: &SecretKey) -> Result<()> {
    let dir = path
        .parent()
        .with_context(|| format!("endpoint key 路径没有父目录: {}", path.display()))?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .with_context(|| format!("endpoint key 路径不是合法文件名: {}", path.display()))?;

    let (tmp, mut file) = create_private_tmp(dir, file_name)?;
    let hex = hex_encode(&secret_key.to_bytes());
    if let Err(err) = file
        .write_all(hex.as_bytes())
        .and_then(|_| file.write_all(b"\n"))
        .and_then(|_| file.sync_all())
    {
        let _ = std::fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("写入 endpoint key 失败: {}", tmp.display()));
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("rename endpoint key 失败: {}", tmp.display()));
    }
    Ok(())
}

/// 创建唯一私有临时文件（0600）。与 `config::global` 里 credentials.toml 的保存是同一套
/// 「inode 创建瞬间 0600 + create_new」模式（13-03 §4.3「复用 credentials.toml 的安全模式」），
/// 这里单独一份是因为 key 文件与 TOML 凭据是不同文件、不同内容编码，抽成共享函数反而要
/// 把「临时文件名前缀」这种无关细节也耦合进来。
fn create_private_tmp(dir: &Path, base: &str) -> Result<(PathBuf, std::fs::File)> {
    use std::fs::OpenOptions;
    static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    for _ in 0..32 {
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let tmp = dir.join(format!("{base}.{}-{id}.tmp", std::process::id()));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&tmp) {
            Ok(file) => return Ok((tmp, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err).with_context(|| format!("创建私有 endpoint key 临时文件失败: {}", tmp.display())),
        }
    }
    bail!("无法创建唯一的私有 endpoint key 临时文件")
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hex_decode(s: &str) -> Result<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        bail!("hex 字符串长度不是偶数: {}", s.len());
    }
    (0..s.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&s[i..i + 2], 16)
                .with_context(|| format!("非法的 hex 字符: {:?}", &s[i..i + 2]))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_key_path(name: &str) -> PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::env::temp_dir().join(format!("forge-client-test-endpoint-key-{name}-{}-{id}", std::process::id()))
    }

    #[test]
    fn load_or_create_generates_then_reloads_stable_endpoint_id() {
        let path = temp_key_path("stable");

        let id1 = EndpointIdentity::load_or_create(&path).unwrap();
        assert!(path.exists());

        // 重新加载，endpoint_id 必须一致（「重启 Endpoint 稳定」）。
        let id2 = EndpointIdentity::load_or_create(&path).unwrap();
        assert_eq!(id1.endpoint_id(), id2.endpoint_id(), "重启后 EndpointId 必须稳定");

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_returns_none_when_file_missing() {
        let path = temp_key_path("missing");
        let loaded = EndpointIdentity::load(&path).unwrap();
        assert!(loaded.is_none(), "文件不存在应该返回 Ok(None)，不是错误");
    }

    /// 2026-08-31：`generate_and_store` 的"拒绝覆盖"防线如果用 `exists()` 判断，对指向
    /// 不存在目标的悬空 symlink 会误判成"路径为空"，跳过拒绝逻辑（`rename` 的目标替换
    /// 语义本身不会写穿链接到别处——见函数上方注释——但"拒绝覆盖"这个用户可见的行为
    /// 会被绕过）。这条测试证明悬空链接同样会被拒绝，不会静默生成新 key 换掉它。
    #[cfg(unix)]
    #[test]
    fn generate_and_store_refuses_to_overwrite_a_dangling_symlink() {
        let path = temp_key_path("dangling-symlink");
        let nonexistent_target = temp_key_path("dangling-symlink-target");
        assert!(!nonexistent_target.exists(), "测试前提：这个目标本来就不该存在");
        std::os::unix::fs::symlink(&nonexistent_target, &path).expect("创建符号链接失败");

        let result = EndpointIdentity::generate_and_store(&path);
        let Err(err) = result else { panic!("悬空符号链接下必须拒绝生成，不能静默写穿") };
        assert!(err.to_string().contains("拒绝覆盖"), "错误信息应该说明是拒绝覆盖，实际: {err}");
        assert!(!nonexistent_target.exists(), "绝不能把新 key 写到符号链接指向的位置");

        let _ = std::fs::remove_file(&path);
    }

    #[cfg(unix)]
    #[test]
    fn created_key_has_0600_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_key_path("perm");
        let _ = EndpointIdentity::load_or_create(&path).unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600, "key 文件必须是 0600");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn generate_and_store_refuses_to_overwrite_existing_key() {
        let path = temp_key_path("no-overwrite");
        let first = EndpointIdentity::generate_and_store(&path).unwrap();
        // 已存在时再 generate_and_store 必须报错（create_new 语义），而不是静默覆盖换 key。
        assert!(
            EndpointIdentity::generate_and_store(&path).is_err(),
            "已存在 key 时 generate_and_store 必须拒绝覆盖"
        );
        let reloaded = EndpointIdentity::load(&path).unwrap().unwrap();
        assert_eq!(first.endpoint_id(), reloaded.endpoint_id());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_rejects_corrupted_key_content() {
        let path = temp_key_path("corrupt");
        // 写入非法 hex（奇数长度 + 非 hex 字符），load 必须报错（fail-fast，不悄悄重生成）。
        std::fs::write(&path, "zzzz").unwrap();
        assert!(EndpointIdentity::load(&path).is_err(), "内容不是合法 32 字节 hex 时 load 必须报错");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn endpoint_id_is_64_lowercase_hex() {
        let path = temp_key_path("hex-format");
        let identity = EndpointIdentity::load_or_create(&path).unwrap();
        let id = identity.endpoint_id();
        assert_eq!(id.len(), 64, "endpoint_id 必须是 64 位 hex");
        assert!(
            id.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "endpoint_id 必须是 64 位小写 hex: {id}"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// 【T4，docs/design/16 §5.3】register 删除后 endpointId 的唯一来源是 key 文件的
    /// **只读**派生。两条断言锁住"懒派生不越权写盘"：
    /// ① key 存在 → 派生值与 key 公钥一致（等于用 `load_or_create` 读回的 endpoint_id）；
    /// ② key 不存在 → `Ok(None)` 且**不创建文件**（HttpOnly 模式不碰 key 文件的约定；
    /// 派生函数若偷偷 create，②会在 `!path.exists()` 断言上红）。
    #[test]
    fn endpoint_id_at_derives_from_existing_key_and_never_creates_one() {
        let path = temp_key_path("derive");

        // ② 缺文件：None + 不创建。
        assert!(endpoint_id_at(&path).unwrap().is_none(), "key 不存在时应返回 Ok(None)");
        assert!(!path.exists(), "endpoint_id_at 绝不能触发 key 生成——生成时机是 select.rs 首次走 Iroh 的 load_or_create");

        // ① 有文件：派生值 == 公钥投影。
        let identity = EndpointIdentity::load_or_create(&path).unwrap();
        let derived = endpoint_id_at(&path).unwrap().expect("key 存在时应派生出 Some");
        assert_eq!(derived, identity.endpoint_id(), "派生值必须与 key 公钥一致");
        assert_eq!(derived.len(), 64);

        let _ = std::fs::remove_file(&path);
    }

    /// `local_endpoint_id`（生产包装）复用 `endpoint_id_at` 的语义——这里不再重复测
    /// 文件行为，只锁它对**损坏 key** 的容错形态：warn + None，不 panic、不 Err 挂掉调用方
    /// （它的消费方全是自报/展示字段，取不到的正确行为是"这次不带"）。
    /// 用注入路径测不了它（它固定读真实 HOME），所以这条语义落在 `endpoint_id_at` 的
    /// 调用方契约上：本测试只验证 Err 传播形态本身。
    #[test]
    fn endpoint_id_at_propagates_corrupt_key_as_err_not_silent_none() {
        let path = temp_key_path("derive-corrupt");
        std::fs::write(&path, "zzzz").unwrap();
        // Err（fail-fast，不悄悄重生成）——local_endpoint_id 会把它转成 warn + None，
        // 但那一层的"容错"必须建立在"这里确实报了错"之上，不能两层都静默。
        assert!(endpoint_id_at(&path).is_err(), "损坏 key 应该 Err 而不是 Ok(None)——静默吞掉会让 Iroh 路径的 fail-fast 提前失效");
        let _ = std::fs::remove_file(&path);
    }
}
