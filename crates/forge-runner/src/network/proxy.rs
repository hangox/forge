//! D 档 T23：Iroh proxy bridge（13-04 §14.2）——构建容器的本地正向代理连接，走 Iroh
//! `proxy.tcp` Duplex 隧道到 client，而不是 legacy WS relay。
//!
//! 与 `relay/mod.rs::serve_local_proxy_connection` 是「同一条代理协议、两条 transport」：
//! 共享 `crate::proxy::http` 的 HTTP parser（CONNECT/absolute-form），区别只在「拨号请求发给谁」——
//! legacy 发 `RelayMessage::Open` 走 WS，这里调 `RunnerSession::open_proxy_stream` 走 Iroh
//! `proxy.tcp`。

use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use crate::network::session::RunnerSession;
use crate::proxy::http::{self, RequestKind};

/// 起 Iroh 版的本地正向代理监听（T23，对应 legacy `relay::RelaySession::start_local_proxy`）：
/// 绑 `0.0.0.0:0`，每个连接走 `serve_local_proxy_connection_iroh`。返回 `(port, task)`——task
/// 持有 listener，`abort` 时停止接受新连接（已在跑的字节转发不强制打断，同 legacy 的理由：
/// 容器进程已随 docker run 退出消失，那些连接会自然 EOF 收尾）。
pub async fn start_iroh_local_proxy(
    session: Arc<RunnerSession>,
) -> std::io::Result<(u16, tokio::task::JoinHandle<()>)> {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await?;
    let port = listener.local_addr()?.port();
    let task = tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((conn, _)) => {
                    let session = session.clone();
                    tokio::spawn(async move {
                        serve_local_proxy_connection_iroh(conn, session).await
                    });
                }
                Err(err) => {
                    tracing::warn!(%err, "iroh proxy: 本地代理 accept 失败，停止接受新连接");
                    break;
                }
            }
        }
    });
    Ok((port, task))
}

/// 一条构建容器发起的代理连接的完整生命周期（Iroh 版）：解析目标 → `open_proxy_stream` →
/// （CONNECT 回 200 / Forward 先发 rewritten bytes）→ 双向字节泵 → 收尾。
pub async fn serve_local_proxy_connection_iroh(conn: TcpStream, session: Arc<RunnerSession>) {
    let mut reader = BufReader::new(conn);
    let parsed = match http::read_proxy_request(&mut reader).await {
        Ok(p) => p,
        Err(err) => {
            tracing::debug!(%err, "iroh proxy: 解析构建容器的代理请求失败，关闭这条连接");
            return;
        }
    };

    // 开 proxy.tcp 流（runner 发 header，等 client 拨号并回 duplex response）。
    let (mut quic_send, mut quic_recv) = match session.open_proxy_stream(&parsed.host, parsed.port).await {
        Ok(stream) => stream,
        Err(err) => {
            tracing::warn!(error = %err, host = %parsed.host, port = parsed.port, "iroh proxy: 开 proxy.tcp 流失败（client 拨号失败或 session 不可用）");
            http::write_open_failed_response(&mut reader, &err.to_string()).await;
            return;
        }
    };

    // CONNECT：client 拨号成功，回 200 握手；Forward：先发改写后的 origin-form 字节到 QUIC。
    match &parsed.kind {
        RequestKind::Connect => {
            if http::write_connect_established(&mut reader).await.is_err() {
                return;
            }
        }
        RequestKind::Forward { rewritten } => {
            if quic_send.write_all(rewritten).await.is_err() {
                return;
            }
        }
    }

    // 双向字节泵：TCP → QUIC（构建容器 → client 目标）+ QUIC → TCP（client 目标 → 构建容器）。
    // 复用同一个 reader（BufReader 内部可能已预读首行之外的字节，不能换裸流读，见
    // proxy/http.rs::read_proxy_request 的文档）。
    let (mut tcp_read, mut tcp_write) = tokio::io::split(reader);

    let mut tcp_to_quic = tokio::spawn(async move {
        let mut buf = [0u8; 16 * 1024];
        loop {
            match tcp_read.read(&mut buf).await {
                Ok(0) => break, // 构建容器关了这一侧
                Ok(n) => {
                    if quic_send.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        // 通知 client 这条 proxy 流的写侧结束了（TCP EOF ⇒ send.finish，13-03 §13.2 步骤 10）。
        let _ = quic_send.finish();
    });

    let mut quic_to_tcp = tokio::spawn(async move {
        let mut buf = [0u8; 16 * 1024];
        loop {
            match quic_recv.read(&mut buf).await {
                Ok(None) => break, // client 关了这一侧（fin）
                Ok(Some(n)) => {
                    if tcp_write.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = tcp_write.shutdown().await;
    });

    // 任一方向结束就收尾（另一方向 abort）。构建容器/目标 TCP 连接都随 docker run 退出自然
    // EOF，这里不等两边都干净结束。
    tokio::select! {
        _ = &mut tcp_to_quic => {}
        _ = &mut quic_to_tcp => {}
    }
    tcp_to_quic.abort();
    quic_to_tcp.abort();
}
