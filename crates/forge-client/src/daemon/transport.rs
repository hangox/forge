//! 跨平台 IPC 传输层（docs/design/34 §3.1）——Unix domain socket 与 Windows Named Pipe 的
//! **共用接口**。
//!
//! ## 先讲意图
//!
//! daemon 的 IPC 协议（newline-delimited JSON，一问一答）与平台无关，**只有传输层是平台
//! 相关的**。所以这里抽的是"怎么拿到一条字节流"，不是"再写一套 Windows daemon 协议"：
//! 上层（`server.rs` 的 accept 循环 / `client.rs` 的连接）看到的永远是一对
//! `AsyncRead + AsyncWrite`，协议层一行都不用改。
//!
//! ## 为什么不是"给 UnixStream 包一层皮"
//!
//! Windows 侧不是一个可以忽略的差异：命名管道**没有文件系统实体**（没有"陈旧的 socket
//! 文件"要清、没有 `chmod 0600` 可做）、**每个实例只能服务一条连接**（accept 之后必须立刻
//! 建下一个 instance）、访问控制靠**安全描述符**而不是 chmod。这些差异不能靠"路径抽象"
//! 抹平（`daemon/mod.rs` 原有注释里那句"等真要支持 Windows 再照 06 篇的定案实现"说的正是
//! 这件事），所以本模块把差异集中到 `imp::*` 两个平台实现里，接口保持最小：
//!
//! ```text
//! IpcEndpoint  ── 一个实例的标识（unix：socket 路径；windows：由该路径派生出的管道名）
//! IpcListener  ── bind / accept / cleanup
//! IpcStream    ── connect / into_split
//! IpcReadHalf / IpcWriteHalf ── AsyncRead / AsyncWrite
//! ```
//!
//! ⚠️ **`IpcEndpoint` 的 identity 路径在 Windows 上不落盘**：它只是"同一台机器上的哪个
//! 实例"这个标识，以及 lock/日志目录的推导基准（`--sock` 覆盖的语义因此两台平台一致：
//! 给不同的 identity ⇒ 得到不同的实例，测试可以并行）。真正的地址是管道名，由 identity
//! 派生，见 `windows_transport::pipe_name`（推导本身在 `pipe_policy::pipe_name_for`）。

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};

use anyhow::Result;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

#[cfg(unix)]
#[path = "unix_transport.rs"]
mod imp;
#[cfg(windows)]
#[path = "windows_transport.rs"]
mod imp;

#[cfg(not(any(unix, windows)))]
compile_error!(
    "forge 的 daemon IPC 只实现了两条传输：unix（AF_UNIX domain socket）与 windows（named pipe）。\
     新增平台时必须显式实现 imp（见 daemon/transport.rs 文件头），不允许静默退化到某个已有实现"
);

/// 一个 IPC 实例的标识。
///
/// 两个进程要谈到一起，必须算出**同一个** `IpcEndpoint`——这是 `--sock` 参数存在的全部意义
/// （`daemon/client.rs::spawn_daemon_detached` 的文档注释记着那次"父子两边各连各的"的真实
/// bug）。identity 与平台的换算规则全部在 `imp` 里，这里只负责持有它。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcEndpoint {
    identity: PathBuf,
}

impl IpcEndpoint {
    pub fn from_identity(identity: impl Into<PathBuf>) -> Self {
        Self {
            identity: identity.into(),
        }
    }

    /// `--sock` 语义 / lock 文件与日志目录的推导基准。
    pub fn identity(&self) -> &Path {
        &self.identity
    }

    /// 人读的地址，只用于日志与错误文案。
    ///
    /// 🔴 **不能拿它当判据**（不能拿去比较"两个 endpoint 是不是同一个"）：Windows 上它是一个
    /// 派生出来的管道名，unix 上是 socket 路径，两边不可比。判同一个实例用 [`IpcEndpoint`]
    /// 自身的 `PartialEq`（比 identity）。
    pub fn display(&self) -> String {
        imp::display(self)
    }
}

impl From<&Path> for IpcEndpoint {
    fn from(path: &Path) -> Self {
        Self::from_identity(path.to_path_buf())
    }
}

impl From<PathBuf> for IpcEndpoint {
    fn from(path: PathBuf) -> Self {
        Self::from_identity(path)
    }
}

/// 监听端。`bind` 成功后**已经**准备好接受第一条连接（Windows 上这一步就是建下第一个管道
/// 实例——不建的话客户端连上来会拿到 `ERROR_PIPE_BUSY`）。
pub struct IpcListener {
    inner: imp::Listener,
}

impl IpcListener {
    /// 绑定一个实例。
    ///
    /// 必须在拿到"本实例唯一"的凭证（`server.rs` 里是 `flock`）之后调用：unix 侧会**无条件
    /// 清掉已存在的 socket 文件**（上次崩溃的残留），这个动作的安全性完全来自调用方已经确认
    /// 没有别的实例在跑。
    pub async fn bind(endpoint: &IpcEndpoint) -> Result<Self> {
        Ok(Self {
            inner: imp::Listener::bind(endpoint).await?,
        })
    }

    /// 等下一条连接。可以反复调用。
    ///
    /// 🔴 **契约（两个平台实现都要守）**：`Err` 的含义是"**这个实例不能再服务任何人**"，
    /// 不是"这一次连接没成"——可恢复的连接失败必须由平台实现在内部消化（丢一条实例、
    /// 补一条、继续等），因为调用方（`server.rs` 的 accept 循环）对 `Err` 只有一种处理：
    /// 让整个 daemon 退出。Windows 侧为什么要这条、判据是什么，见
    /// `pipe_policy::is_transient_connect_failure`（判据表住在平台无关模块里，所以本仓库的
    /// Linux/macOS CI 也跑得到它；`windows_transport::Listener::accept` 只负责把真实内核
    /// 返回的码接上去）。
    ///
    /// ⚠️ **当前实现状态（2026-09-14 记录，两个平台不一致）**：windows 侧**显式**守住了
    /// 这条（有判据表 + 丢弃-重建-继续等，补建还带一次有界重试）；unix 侧仍是
    /// `UnixListener::accept()` 的 `?` 直通——那边没有把"单个连接在 accept 之前就被丢弃"
    /// 这一类错误（`ECONNABORTED`/`EPROTO`）挑出来。**它在实际内核上会不会出现、多常见，
    /// 本仓库没有实测**：这里记的是"代码里没有这一层判断"这个事实，不是"unix daemon 会因此
    /// 退出"这个结论。它跟 P1
    /// 是同一形状（只换了平台），**不在本轮修复范围**，也没有取过证据——真要动它，先按
    /// P1 的验收方式取一次真机证据，别照这条注释推断。
    pub async fn accept(&mut self) -> Result<IpcStream> {
        Ok(IpcStream {
            inner: self.inner.accept().await?,
        })
    }

    /// 正常收尾时的清理（unix：unlink socket 文件；windows：无操作）。
    pub fn cleanup(&self) {
        self.inner.cleanup();
    }
}

/// 一条已建立的 IPC 连接。
pub struct IpcStream {
    inner: imp::Stream,
}

impl IpcStream {
    /// 连到一个实例。
    ///
    /// 返回 `io::Result` 而不是 `anyhow::Result`：调用方要按 `ErrorKind` 区分"对面没在跑"
    /// 与"认不出的错误"（`cli/update.rs::socket_is_gone_error` 那条判据存在的全部理由就是
    /// 这个区分——CLI #188 在 Linux 上抓到过 `ECONNREFUSED` 与 `ENOTSOCK` 的差异），把
    /// `ErrorKind` 藏进 `anyhow` 会逼出"downcast 回 io::Error"这种更脆的写法。
    pub async fn connect(endpoint: &IpcEndpoint) -> std::io::Result<Self> {
        Ok(Self {
            inner: imp::connect(endpoint).await?,
        })
    }

    /// 拆成读写两半（服务端 `handle_connection` 要同时持 read 与 write）。
    pub fn into_split(self) -> (IpcReadHalf, IpcWriteHalf) {
        let (read, write) = imp::into_split(self.inner);
        (IpcReadHalf(read), IpcWriteHalf(write))
    }
}

/// 读半。`AsyncRead` 由下面的薄委托提供（两个平台各用自己的最优拆法：unix 用
/// `UnixStream::into_split` 的零锁 `OwnedReadHalf`，windows 用 `tokio::io::split`）。
pub struct IpcReadHalf(imp::ReadHalf);

/// 写半。
pub struct IpcWriteHalf(imp::WriteHalf);

impl AsyncRead for IpcStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for IpcStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

impl AsyncRead for IpcReadHalf {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_read(cx, buf)
    }
}

impl AsyncWrite for IpcWriteHalf {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().0).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn temp_dir(name: &str) -> PathBuf {
        crate::daemon::test_support::short_temp_dir(name)
    }

    /// 传输层自己的端到端：bind → connect → 双向各发一行 → 拆半之后仍然能读写。
    ///
    /// 这条**必须在两个平台上都跑**（它是平台边界本身的验收，不是 unix 的验收）：
    /// unix 上它覆盖"原有行为没被抽象层改变"，windows 上它覆盖"命名管道这条新路径真的能
    /// 建立连接"。Windows 上另有原生测试项（ACL / 拒绝其他用户 / stale 恢复），见
    /// docs/design/34 §5.2——本模块的单测不能替代那些。
    #[tokio::test]
    async fn bind_connect_and_exchange_lines_then_split() {
        let dir = temp_dir("ipc-roundtrip");
        let endpoint = IpcEndpoint::from_identity(dir.join("d.sock"));

        let mut listener = IpcListener::bind(&endpoint).await.expect("bind 应成功");
        let client = IpcStream::connect(&endpoint).await.expect("connect 应成功");
        let server_side = listener.accept().await.expect("accept 应成功");

        let (read, mut write) = server_side.into_split();
        write.write_all(b"hello\n").await.expect("服务端写失败");
        write.flush().await.expect("flush 失败");

        let mut client = client;
        client.write_all(b"world\n").await.expect("客户端写失败");
        client.flush().await.expect("flush 失败");

        let mut server_lines = BufReader::new(read).lines();
        let server_got = server_lines
            .next_line()
            .await
            .expect("读失败")
            .expect("应有数据");
        assert_eq!(server_got, "world");

        let mut client_lines = BufReader::new(client).lines();
        let client_got = client_lines
            .next_line()
            .await
            .expect("读失败")
            .expect("应有数据");
        assert_eq!(client_got, "hello");

        listener.cleanup();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **identity 真的参与寻址**：绑了 A 之后，连 B 必须失败——否则"同一台机器上的两个
    /// 实例"就实现不了，`--sock` 覆盖（父子进程约定非默认路径）会退化成"永远连到同一个"。
    ///
    /// 这条在 windows 上尤其不是显然的：管道名是从 identity **派生**出来的（不是直接用它），
    /// 派生函数一旦退化成常量，本测试立刻变红。
    #[tokio::test]
    async fn distinct_identities_are_distinct_instances() {
        let dir = temp_dir("ipc-distinct");
        let bound = IpcEndpoint::from_identity(dir.join("a.sock"));
        let other = IpcEndpoint::from_identity(dir.join("b.sock"));

        let listener = IpcListener::bind(&bound).await.expect("bind 应成功");
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            IpcStream::connect(&other),
        )
        .await;
        assert!(
            matches!(result, Ok(Err(_))),
            "连另一个 identity 必须失败（不能连到已绑定的实例上），实际: {:?}",
            result.map(|r| r.map(|_| "connected"))
        );

        listener.cleanup();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `cleanup` 之后同一个 identity 能重新 bind——daemon 崩溃留下的残缺状态不该让下一次
    /// 启动永久失败。unix 上这条是"bind 前无条件 unlink 陈旧 socket 文件"，windows 上由
    /// "前一个监听端已经 drop（管道实例随之关闭）"给出，两条路径的**结论**必须一致。
    #[tokio::test]
    async fn the_endpoint_can_be_rebound_after_cleanup() {
        let dir = temp_dir("ipc-rebind");
        let endpoint = IpcEndpoint::from_identity(dir.join("d.sock"));

        let listener = IpcListener::bind(&endpoint)
            .await
            .expect("第一次 bind 应成功");
        listener.cleanup();
        drop(listener);

        let second = IpcListener::bind(&endpoint).await;
        assert!(
            second.is_ok(),
            "cleanup 之后必须能重新 bind 同一个 identity，实际: {:?}",
            second.err().map(|e| format!("{e:#}"))
        );
        second.expect("上面刚断言过").cleanup();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 连一个不存在的实例必须是**可识别的**失败（`NotFound` 这一类），不能挂住等超时——
    /// `cli/status.rs`（如实展示"未运行"）、`cli/update.rs`（"根本没在跑"）、
    /// `daemon/client.rs`（自动拉起）三处都靠这个立刻返回的错误决定下一步动作。
    #[tokio::test]
    async fn connect_to_a_missing_instance_fails_fast() {
        let dir = temp_dir("ipc-missing");
        let endpoint = IpcEndpoint::from_identity(dir.join("nothing-here.sock"));

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            IpcStream::connect(&endpoint),
        )
        .await;
        let err = match result {
            Ok(Ok(_)) => panic!("不存在实例时 connect 不该成功"),
            Ok(Err(err)) => err,
            Err(_) => panic!("不存在实例时 connect 不该挂住（必须立刻返回错误）"),
        };
        // 具体 kind 各平台不同（unix：NotFound；windows：管道不存在也是 NotFound/FileNotFound），
        // 这里只钉住"它是一个立刻返回的 io 错误"，不假装能钉住某个具体 errno。
        let _ = err.kind();

        let _ = std::fs::remove_dir_all(&dir);
    }
}
