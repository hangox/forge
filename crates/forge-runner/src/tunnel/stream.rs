//! 单条隧道 stream 的拨号 + 双向字节泵——`tunnel::connect_and_serve` 收到一条
//! `Open{stream_id,..}` 之后，per-stream 的后续处理全在这里。结构上几乎是
//! `forge-client::relay::stream` 的镜像（同一类"拨号 → ack → 泵 → 收尾"生命周期，同一套
//! `StreamRegistry` 同步预插入防竞态的理由），但这里**固定拨自己的本地端口**，不看
//! `Open` 里 manager 传来的 host/port——见 `tunnel` 模块头"信任边界"一节。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use forge_proto::relay_protocol::{RelayMessage, StreamId};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, mpsc};

/// 拨号 `127.0.0.1:<自己的端口>` 的超时——这是拨本机回环地址，正常情况下应该是毫秒级，
/// 10 秒已经是给"runner 这台机器此刻负载异常高、accept 队列排不上"这类极端情况的余量，
/// 跟 `forge-client::relay::stream::DIAL_TIMEOUT` 用同一个值，没有理由本地回环反而给
/// 更短的超时。
pub const DIAL_TIMEOUT: Duration = Duration::from_secs(10);

/// 只服务**一条**隧道 WS 连接的生命周期（`tunnel::connect_and_serve` 一次调用创建一个），
/// 所有当前打开的 stream 共享同一份表，用来把 manager 发来的非 `Open` 消息（`Data`/
/// `Close`，理论上 manager 不会发 `OpenOk`/`OpenFailed`——那两种只由 runner 自己发出）
/// 分发给正确的 per-stream 任务。
pub struct StreamRegistry {
    streams: Arc<Mutex<HashMap<StreamId, mpsc::UnboundedSender<RelayMessage>>>>,
}

impl StreamRegistry {
    pub fn new() -> Self {
        Self {
            streams: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// 收到一条新的 `Open` 时调用：登记这个 stream、后台拨号，不阻塞外层的 WS 读循环——
    /// 拨号本身可能要等到 `DIAL_TIMEOUT`，外层读循环这段时间还要继续处理其它 stream 的
    /// `Data`/`Close`，不能被一个正在拨号的连接卡住。
    pub fn spawn_dial(
        &self,
        stream_id: StreamId,
        local_port: u16,
        out_tx: mpsc::UnboundedSender<RelayMessage>,
    ) {
        let (in_tx, in_rx) = mpsc::unbounded_channel::<RelayMessage>();
        let streams = self.streams.clone();
        // 先同步插入表项——如果改成在 spawn 出去的任务里再插入，外层 WS 读循环紧接着收到
        // 这个 stream 的 `Data`/`Close`（理论上不会这么快，但没有理由假设它不会）会因为
        // 表里还没有这一条而被当成"来晚的消息"悄悄丢弃，跟 `forge-client::relay::stream`
        // 同一个防竞态理由。
        let streams_for_insert = streams.clone();
        tokio::spawn(async move {
            streams_for_insert.lock().await.insert(stream_id, in_tx);
            serve_one_stream(stream_id, local_port, in_rx, out_tx).await;
            streams.lock().await.remove(&stream_id);
        });
    }

    /// 外层 WS 读循环收到非 `Open` 的消息时调用，按 stream_id 分发给对应的 per-stream 任务。
    pub async fn dispatch_inbound(&self, msg: RelayMessage) {
        let stream_id = match &msg {
            RelayMessage::Open { stream_id, .. }
            | RelayMessage::OpenOk { stream_id }
            | RelayMessage::OpenFailed { stream_id, .. }
            | RelayMessage::Data { stream_id, .. }
            | RelayMessage::Close { stream_id } => *stream_id,
        };
        let streams = self.streams.lock().await;
        if let Some(tx) = streams.get(&stream_id) {
            let _ = tx.send(msg);
        }
        // 找不到就默默丢——这个 stream 在 runner 这边可能已经自然结束了（目标本地连接已
        // 关闭，对应任务已经把 entry 摘掉），manager 侧的消息只是"来晚了"，不是协议错误。
    }

    /// 【reviewer 实测揪出的真实 bug，这是修复点，#72】整条隧道 WS 连接本身结束时（网络
    /// 抖动、manager 重启，`tunnel::connect_and_serve` 的读循环退出）调用——给这一刻还挂着
    /// 的每一个 per-stream 任务都发一条 `Close`，让它们各自走正常的收尾路径（`reader_task`
    /// 被 abort、本地 TCP 连接被关掉、自己从这张表里摘除），不能放着不管。
    ///
    /// 【为什么之前会漏掉】`connect_and_serve` 收尾时只 `writer.abort()`，从没碰过
    /// `StreamRegistry`——每个 per-stream 任务的生命周期被写成完全独立于这条 WS 连接本身，
    /// 只认从 `in_rx` 收到的消息决定要不要退出（#63 那次也是同一个根因：谁都没有主动
    /// 通知它，它就会永久卡在 `in_rx.recv()` 上）。这次的触发条件不同——是**整条连接**
    /// 没了，不是某一条 stream 单独被放弃——但病根和修法是同一类：runner 这边自己的收尾
    /// 逻辑不能假设"总会有人告诉我"，连接级别的收尾必须主动把这份"通知"传递下去。
    ///
    /// 【为什么发 Close 而不是直接 abort 任务】直接拿到每个任务的 `JoinHandle` 硬 abort
    /// 会跳过 `serve_one_stream` 自己的收尾（`reader_task.abort()`）——发 `Close` 让任务
    /// 走它本来就有的、干净的退出路径，行为和"manager 主动放弃这条 stream"完全一致，不用
    /// 维护第二套收尋逻辑。`stream_id` 用 0 占位——`serve_one_stream` 的主循环只看消息
    /// 类型是不是 `Close` 就退出，不会再去比对 `stream_id`（每条任务都有自己独立的
    /// `in_rx`，天然只会收到发给它自己的消息，不需要再校验一次）。
    ///
    /// 不清空 `streams` 表本身——每个任务收到 `Close` 之后会在 `spawn_dial` 的包裹里自己
    /// 摘除自己那一条，这里只负责"通知"，不越俎代庖去摘表，避免跟任务自己的摘表逻辑产生
    /// 两边都在改同一个 key 的竞态。
    pub async fn shutdown_all(&self) {
        let senders: Vec<mpsc::UnboundedSender<RelayMessage>> =
            self.streams.lock().await.values().cloned().collect();
        for sender in senders {
            let _ = sender.send(RelayMessage::Close { stream_id: 0 });
        }
    }
}

/// 一条 stream 的完整生命周期：拨号自己的本地端口 → 上报成败 → （成功才有）双向字节泵 →
/// 收尾。
async fn serve_one_stream(
    stream_id: StreamId,
    local_port: u16,
    mut in_rx: mpsc::UnboundedReceiver<RelayMessage>,
    out_tx: mpsc::UnboundedSender<RelayMessage>,
) {
    let dial_result =
        tokio::time::timeout(DIAL_TIMEOUT, TcpStream::connect(("127.0.0.1", local_port))).await;
    let stream = match dial_result {
        Ok(Ok(stream)) => stream,
        Ok(Err(err)) => {
            let _ = out_tx.send(RelayMessage::OpenFailed {
                stream_id,
                reason: err.to_string(),
            });
            return;
        }
        Err(_) => {
            let _ = out_tx.send(RelayMessage::OpenFailed {
                stream_id,
                reason: format!("连接 127.0.0.1:{local_port} 超过 {DIAL_TIMEOUT:?} 仍未成功"),
            });
            return;
        }
    };
    if out_tx.send(RelayMessage::OpenOk { stream_id }).is_err() {
        // WS 连接本身已经没了（writer 任务已经退出）——这个 stream 不需要再继续。
        return;
    }

    let (mut read_half, mut write_half) = stream.into_split();

    let reader_out_tx = out_tx.clone();
    let reader_task = tokio::spawn(async move {
        let mut buf = [0u8; 16 * 1024];
        loop {
            match read_half.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    if reader_out_tx
                        .send(RelayMessage::Data {
                            stream_id,
                            bytes: buf[..n].to_vec(),
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = reader_out_tx.send(RelayMessage::Close { stream_id });
    });

    while let Some(msg) = in_rx.recv().await {
        match msg {
            RelayMessage::Data { bytes, .. } => {
                if write_half.write_all(&bytes).await.is_err() {
                    break;
                }
            }
            RelayMessage::Close { .. } => break,
            _ => {} // Open/OpenOk/OpenFailed 在建连阶段已经处理完，正常情况下不会再收到。
        }
    }

    reader_task.abort();
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    /// 端到端验证这一条 stream 的完整拨号+转发逻辑——起一个真实的本地"目标"echo 服务器
    /// 扮演"runner 自己的入站 HTTP 面"，验证：①能收到 `OpenOk`；②往这个 stream 写 `Data`
    /// 会真的被转发到目标；③目标的响应会通过 `Data` 消息传回来。
    #[tokio::test]
    async fn serve_one_stream_dials_localhost_relays_data_both_ways_and_reports_open_ok() {
        let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_port = target_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut conn, _) = target_listener.accept().await.unwrap();
            let mut buf = [0u8; 5];
            conn.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"hello");
            conn.write_all(b"world").await.unwrap();
        });

        let (in_tx, in_rx) = mpsc::unbounded_channel::<RelayMessage>();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<RelayMessage>();

        let handle = tokio::spawn(serve_one_stream(1, target_port, in_rx, out_tx));

        match out_rx.recv().await.expect("应该先收到一条 ack 消息") {
            RelayMessage::OpenOk { stream_id } => assert_eq!(stream_id, 1),
            other => panic!("拨号应该成功，期望 OpenOk，实际: {other:?}"),
        }

        in_tx
            .send(RelayMessage::Data {
                stream_id: 1,
                bytes: b"hello".to_vec(),
            })
            .unwrap();

        match out_rx.recv().await.expect("应该收到目标的响应数据") {
            RelayMessage::Data { stream_id, bytes } => {
                assert_eq!(stream_id, 1);
                assert_eq!(bytes, b"world");
            }
            other => panic!("期望 Data，实际: {other:?}"),
        }

        drop(in_tx);
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn serve_one_stream_reports_open_failed_when_the_local_port_has_nothing_listening() {
        // 绑一个端口再立刻关掉——拿到一个真实存在过、但现在没有任何进程监听的端口，拨号
        // 会被操作系统直接拒绝（ECONNREFUSED），不需要真的等 DIAL_TIMEOUT 超时。
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let (_in_tx, in_rx) = mpsc::unbounded_channel::<RelayMessage>();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<RelayMessage>();

        serve_one_stream(7, port, in_rx, out_tx).await;

        match out_rx.recv().await.expect("应该收到一条消息") {
            RelayMessage::OpenFailed { stream_id, reason } => {
                assert_eq!(stream_id, 7);
                assert!(!reason.is_empty(), "失败原因不应该是空字符串");
            }
            other => panic!("目标不可达时应该报 OpenFailed，实际: {other:?}"),
        }
    }

    #[tokio::test]
    async fn registry_dispatches_inbound_messages_to_the_correct_stream_by_id() {
        let registry = StreamRegistry::new();
        let (tx_a, mut rx_a) = mpsc::unbounded_channel::<RelayMessage>();
        let (tx_b, mut rx_b) = mpsc::unbounded_channel::<RelayMessage>();
        registry.streams.lock().await.insert(1, tx_a);
        registry.streams.lock().await.insert(2, tx_b);

        registry
            .dispatch_inbound(RelayMessage::Close { stream_id: 2 })
            .await;

        assert!(
            rx_a.try_recv().is_err(),
            "stream 1 不应该收到发给 stream 2 的消息"
        );
        assert_eq!(
            rx_b.try_recv().unwrap(),
            RelayMessage::Close { stream_id: 2 }
        );
    }

    #[tokio::test]
    async fn registry_silently_drops_messages_for_an_unknown_stream_id() {
        let registry = StreamRegistry::new();
        registry
            .dispatch_inbound(RelayMessage::Close { stream_id: 999 })
            .await;
    }
}
