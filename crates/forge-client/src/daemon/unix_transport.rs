//! `imp` 的 unix 实现（macOS / Linux）——**原有行为，语义零改动**，只是从 `server.rs` /
//! `client.rs` 搬进来（那段代码连同它的注释一起搬，别在这里重新发明）。
//!
//! 搬家的唯一目的是让"哪些是 Unix 独有的东西"有一个明确的家：清陈旧 socket 文件、
//! `chmod 0600`、`sockaddr_un` 路径长度限制——这些在 Windows 上都不存在（命名管道没有
//! 文件系统实体），它们不该散落在 `server.rs` 的 accept 循环里跟协议逻辑混在一起。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use tokio::net::{UnixListener, UnixStream};

use super::IpcEndpoint;

pub type Stream = UnixStream;
/// `UnixStream::into_split()` 的读半——零锁（对比 `tokio::io::split` 的内部 Mutex），
/// 这是 unix 侧继续用它的理由。
pub type ReadHalf = tokio::net::unix::OwnedReadHalf;
pub type WriteHalf = tokio::net::unix::OwnedWriteHalf;

pub struct Listener {
    listener: UnixListener,
    path: PathBuf,
}

impl Listener {
    pub async fn bind(endpoint: &IpcEndpoint) -> Result<Self> {
        let path = endpoint.identity().to_path_buf();
        // 上次崩溃可能留下一个陈旧的 socket 文件，`bind` 对已存在的路径会直接失败，这里先
        // 清掉；能拿到实例锁（调用方的 flock）本身就是"可以安全清理"的凭证，不需要额外
        // 判断"这个 socket 是不是真的没人在用"。
        let _ = std::fs::remove_file(&path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("创建 {} 失败", parent.display()))?;
        }
        let listener =
            UnixListener::bind(&path).with_context(|| format!("绑定 {} 失败", path.display()))?;
        set_socket_permissions_0600(&path)?;
        Ok(Self { listener, path })
    }

    pub async fn accept(&mut self) -> Result<Stream> {
        let (stream, _addr) = self.listener.accept().await.context("accept 失败")?;
        Ok(stream)
    }

    pub fn cleanup(&self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub async fn connect(endpoint: &IpcEndpoint) -> std::io::Result<Stream> {
    UnixStream::connect(endpoint.identity()).await
}

pub fn into_split(stream: Stream) -> (ReadHalf, WriteHalf) {
    stream.into_split()
}

pub fn display(endpoint: &IpcEndpoint) -> String {
    endpoint.identity().display().to_string()
}

/// socket 文件只能是本用户的——0600 是这套 IPC 的第二道防线（第一道是 `~/.forge/` 本身的
/// 目录权限）。Windows 侧的对应物是命名管道的安全描述符（见 `windows_transport.rs`），
/// 两者都**不能依赖默认值**。
fn set_socket_permissions_0600(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("设置 {} 权限失败", path.display()))
}
