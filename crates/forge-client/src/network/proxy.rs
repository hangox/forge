//! D 档 T23 client 侧：proxy.tcp 处理（13-03 §13.2）。
//!
//! runner 在既有 session connection 上 `open_bi()` 发起 proxy.tcp（header =
//! `DataRequestHeader{operation=ProxyTcp, metadata{jobId,host,port}}`，见 runner 侧
//! `RunnerSession::open_proxy_stream`）。client 侧 accept 后（§13.1 在 session.rs），这里拨
//! 真实 host:port 建 TCP，回 Duplex 响应，然后双向字节泵。

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use forge_proto::data_plane::{
    DataErrorCode, DataOperation, DataRequestHeader, DataResponseHeader, ResponseMode, ResponseStatus,
};
use forge_proto::framing::write_json_frame;
use iroh::endpoint::{RecvStream, SendStream};
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::network::session::IrohSession;

/// `proxy.tcp` 的 metadata（13-01 §8.2）：`{jobId, host, port}`。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProxyMeta {
    job_id: String,
    host: String,
    port: u16,
}

const PROXY_DIAL_TIMEOUT: Duration = Duration::from_secs(10);

/// 13-03 §13.2 的 10 步：校验（job scope / capability 含 proxy.tcp / jobId 一致 / host·port）→
/// 拨真实目标（10s 超时）→ Duplex 响应 → 双向字节泵。
pub async fn handle_proxy_stream(
    session: Arc<IrohSession>,
    mut send: SendStream,
    mut recv: RecvStream,
    header: DataRequestHeader,
) -> Result<()> {
    // 步骤 1：operation 必须是 proxy.tcp（§13.1 的 accept loop 已拦一道，这里防御性再查，函数自包含）。
    if header.operation != DataOperation::ProxyTcp {
        return respond_proxy_error(&mut send, &header, DataErrorCode::OperationForbidden, "只接受 proxy.tcp").await;
    }
    let meta: ProxyMeta = serde_json::from_value(header.metadata.clone()).context("proxy.tcp metadata 解析失败")?;

    // 步骤 2：session scope 必须是 job（workspace capability 不能开 proxy.tcp）。
    let session_job_id = match session.job_id() {
        Some(id) => id,
        None => return respond_proxy_error(&mut send, &header, DataErrorCode::OperationForbidden, "workspace capability 不能开 proxy.tcp").await,
    };
    // 步骤 3：metadata.jobId 必须等于 capability.jobId。
    if session_job_id != meta.job_id {
        return respond_proxy_error(&mut send, &header, DataErrorCode::CapabilityWrongJob, &format!("metadata.jobId({}) 与 capability jobId({}) 不符", meta.job_id, session_job_id)).await;
    }
    if !session.allows(DataOperation::ProxyTcp) {
        return respond_proxy_error(&mut send, &header, DataErrorCode::OperationForbidden, "capability 不含 proxy.tcp").await;
    }
    // 步骤 4：host 非空、port > 0。
    if meta.host.is_empty() || meta.port == 0 {
        return respond_proxy_error(&mut send, &header, DataErrorCode::InvalidMetadata, "host 非空、port > 0").await;
    }

    // 步骤 5：10s timeout 拨真实目标。host/port 白名单 v1 不做，但日志记录（不记录流量内容）。
    tracing::info!(host = %meta.host, port = meta.port, "proxy.tcp 拨真实目标");
    let tcp = match tokio::time::timeout(PROXY_DIAL_TIMEOUT, TcpStream::connect((meta.host.as_str(), meta.port))).await {
        Ok(Ok(tcp)) => tcp,
        Ok(Err(err)) => {
            // 步骤 6：拨号失败回 error header + finish。
            return respond_proxy_error(&mut send, &header, DataErrorCode::TargetConnectFailed, &format!("拨真实目标失败: {err}")).await;
        }
        Err(_) => {
            return respond_proxy_error(&mut send, &header, DataErrorCode::TargetConnectFailed, "拨真实目标超时（10s）").await;
        }
    };

    // 步骤 7：回 Duplex 响应。之后是原始字节隧道，**不 finish** send（finish 会关写侧）。
    write_json_frame(
        &mut send,
        &DataResponseHeader {
            request_id: header.request_id.clone(),
            status: ResponseStatus::Ok,
            mode: ResponseMode::Duplex,
            body_length: None,
            code: None,
            message: None,
            metadata: serde_json::json!({}),
        },
    )
    .await
    .context("写 proxy.tcp Duplex 响应失败")?;

    // 步骤 8-10：双向字节泵。任一方向结束即收尾（另一方向 abort）。
    let (mut tcp_read, mut tcp_write) = tcp.into_split();
    let mut iroh_to_tcp = tokio::spawn(async move {
        let mut buf = [0u8; 16 * 1024];
        loop {
            match recv.read(&mut buf).await {
                Ok(None) | Ok(Some(0)) => break, // client 侧 recv EOF/reset（步骤 9）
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
    let mut tcp_to_iroh = tokio::spawn(async move {
        let mut buf = [0u8; 16 * 1024];
        loop {
            match tcp_read.read(&mut buf).await {
                Ok(0) => break, // TCP EOF
                Ok(n) => {
                    if send.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        // 步骤 10：TCP EOF ⇒ send.finish（通知 runner 这条 proxy 流写侧结束）。
        let _ = send.finish();
    });

    tokio::select! {
        _ = &mut iroh_to_tcp => {}
        _ = &mut tcp_to_iroh => {}
    }
    iroh_to_tcp.abort();
    tcp_to_iroh.abort();
    Ok(())
}

async fn respond_proxy_error(
    send: &mut SendStream,
    header: &DataRequestHeader,
    code: DataErrorCode,
    message: &str,
) -> Result<()> {
    write_json_frame(
        send,
        &DataResponseHeader {
            request_id: header.request_id.clone(),
            status: ResponseStatus::Error,
            mode: ResponseMode::Fixed,
            body_length: Some(0),
            code: Some(code),
            message: Some(message.to_string()),
            metadata: serde_json::json!({}),
        },
    )
    .await
    .context("写 proxy.tcp 错误响应失败")?;
    let _ = send.finish();
    Ok(())
}
