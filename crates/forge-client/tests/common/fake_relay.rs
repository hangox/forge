//! 假中继（L2）：一个**脚本化**的 WS 服务器，替 manager 站在链路中间。
//!
//! # 它替的是什么，不替的是什么
//!
//! L2 的定义是"假转发器 + **真 client 代码**"（design/36 §16）。所以这里只实现 manager 的
//! 那一半：接受 WS、读控制帧、按 connId 转发字节。**client 侧的 `HostSession` 与
//! `joiner` 都是真的**——连的不是一处 mock 出来的 trait object，是一条真正的
//! `127.0.0.1` TCP + WebSocket。这一点是刻意的：`host.rs` 与 `transport.rs` 里最容易错的
//! 东西（收发拆半、保活、加密计数器的**写入顺序**）都在真 socket 上才暴露得出来。
//!
//! # 为什么是"脚本化"而不是"自动转发"
//!
//! 有一半的 L2 验收用例要求链路**做错事**：重放同一帧、静默、丢帧、把 A 连接的密文塞进
//! B 连接。一个"自动转发"的假中继做不到这些——它只会转发。所以这里**不实现自动转发**，
//! 而是把每条连接上收到的每一条帧**交给测试**，由测试决定（要不要转发、往哪转、转几次）。
//!
//! 代价是每个用例多几行"手动转发"的样板。收益是那几条故障注入用例**不需要任何额外的
//! 开关或注解**——它们与正常用例是同一套 API，只是脚本不同（§㊽：没有"别忘打开故障注入"
//! 这种要靠人记得的东西）。
//!
//! # 它【不】校验任何东西
//!
//! 不解密、不解析明文帧、不校验 connId 的形态。**manager 也不做这些**（§7.3"manager 不解析
//! 密文，只计字节数"），所以"假中继看不到明文"这件事本身就是设计的一部分；反过来，
//! 任何"只需要通过假中继"的实现都是不够的——那正是 L3（真 manager + 裸 WS）与 L4
//! （全链路）要补的。

#![allow(dead_code)] // 每个 `tests/*.rs` 各编译一份，用不到的 helper 不该报错

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, mpsc};
use tokio_tungstenite::tungstenite::Message;

/// 一条连接的身份。测试用它指定"往哪条连接发"。
pub type ConnId = u64;

/// 假中继交给测试的事件。
#[derive(Debug, Clone)]
pub enum Evt {
    /// 有一条连接升级成功。`headers` 是**原始请求头**（小写键）——协助方那三个头
    /// （verifier / conn / joiner）就是从这里读的，也是"它们确实走请求头、没进 URL"
    /// 这条（§5.2）唯一能被观测到的地方。
    Connected {
        id: ConnId,
        path: String,
        query: String,
        headers: HashMap<String, String>,
    },
    Text { id: ConnId, text: String },
    Binary { id: ConnId, bytes: Vec<u8> },
    Closed { id: ConnId },
}

/// 往一条连接送的东西。
enum Out {
    Text(String),
    Binary(Vec<u8>),
    Close,
}

struct Shared {
    tx: mpsc::UnboundedSender<Evt>,
    /// 每条连接的出站口。连接关掉后从这里移除。
    out: Mutex<HashMap<ConnId, mpsc::UnboundedSender<Out>>>,
    next_id: std::sync::atomic::AtomicU64,
}

/// 脚本化的假中继。
pub struct FakeRelay {
    addr: SocketAddr,
    rx: mpsc::UnboundedReceiver<Evt>,
    shared: Arc<Shared>,
    /// 后台 accept 循环的句柄——`Drop` 时 abort，免得测试结束还留着监听。
    accept_task: tokio::task::JoinHandle<()>,
}

impl FakeRelay {
    /// 起在 `127.0.0.1` 的随机端口（`:0` 让内核选）。返回时**已经在监听**，不会与
    /// "connect 太快、监听还没起来"这种 flake 打交道。
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("假中继绑定 127.0.0.1:0 失败");
        let addr = listener.local_addr().expect("拿不到本地地址");
        let (tx, rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            tx,
            out: Mutex::new(HashMap::new()),
            next_id: std::sync::atomic::AtomicU64::new(1),
        });
        let accept_shared = Arc::clone(&shared);
        let accept_task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let conn_shared = Arc::clone(&accept_shared);
                tokio::spawn(async move {
                    serve(stream, conn_shared).await;
                });
            }
        });
        Self {
            addr,
            rx,
            shared,
            accept_task,
        }
    }

    /// `http://` 形态的 base（喂给 `JoinConfig.manager_url` / `to_ws_url`）。
    ///
    /// ⚠️ **是 `http://` 不是 `ws://`**：client 侧接的是 manager 的 base URL（`--manager`
    /// 就是这么给的），由 `to_ws_url` 自己转成 `ws://`。这里给 `ws://` 会让那条转换被绕过，
    /// 而它正是 `forge debug --manager` 最容易写错的地方之一。
    pub fn manager_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// 收下一个事件。**超时由调用方用 `tokio::time::timeout` 自己加**——这个 helper 不替
    /// 调用方选超时值，"等多久"在每条用例里是不一样的（等一条命令跑完 vs 等一次握手）。
    pub async fn next(&mut self) -> Option<Evt> {
        self.rx.recv().await
    }

    /// 收下一个事件，超时即 panic（带上下文，便于定位是哪一步卡住了）。
    pub async fn expect(&mut self, what: &str, timeout: std::time::Duration) -> Evt {
        match tokio::time::timeout(timeout, self.rx.recv()).await {
            Ok(Some(evt)) => evt,
            Ok(None) => panic!("假中继的通道关了，但还在等：{what}"),
            Err(_) => panic!("等 {timeout:?} 也没等到：{what}"),
        }
    }

    /// 一直收事件直到 `pick` 说"就是这个"（其余事件**丢掉**）。
    ///
    /// 存在的理由：client 侧会在不同时机发出不同数量的帧（比如 `ready` 之前可能先来
    /// `bound`，而某些用例里 connId 是随机生成的、测试事先不知道），逐个 `expect` 会把
    /// 用例写成一串对顺序的脆弱断言。丢掉的那些不是"测试没看见"，是"这条用例不关心"。
    pub async fn wait_for<T>(
        &mut self,
        what: &str,
        timeout: std::time::Duration,
        mut pick: impl FnMut(Evt) -> Option<T>,
    ) -> T {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                panic!("等 {timeout:?} 也没等到：{what}");
            }
            match tokio::time::timeout(left, self.rx.recv()).await {
                Ok(Some(evt)) => {
                    if let Some(picked) = pick(evt) {
                        return picked;
                    }
                }
                Ok(None) => panic!("假中继的通道关了，但还在等：{what}"),
                Err(_) => panic!("等 {timeout:?} 也没等到：{what}"),
            }
        }
    }

    /// 等到一条连接上来，返回它的 id（**丢掉**它之前的事件）。
    pub async fn wait_connected(&mut self, path_suffix: &str, timeout: std::time::Duration) -> ConnId {
        self.wait_for(&format!("有连接连上 {path_suffix}"), timeout, |evt| match evt {
            Evt::Connected { id, path, .. } if path.ends_with(path_suffix) => Some(id),
            _ => None,
        })
        .await
    }

    /// 等一条连接上来，并把它的路径/查询串/请求头一起交出来（验 §5.2"三个头不放 URL"用）。
    pub async fn wait_connected_full(
        &mut self,
        path_suffix: &str,
        timeout: std::time::Duration,
    ) -> (ConnId, String, HashMap<String, String>) {
        self.wait_for(&format!("有连接连上 {path_suffix}"), timeout, |evt| match evt {
            Evt::Connected {
                id, path, headers, ..
            } if path.ends_with(path_suffix) => Some((id, path, headers)),
            _ => None,
        })
        .await
    }

    /// 收下一条连接上的**文本**帧。
    pub async fn next_text(&mut self, what: &str, timeout: std::time::Duration) -> (ConnId, String) {
        self.wait_for(what, timeout, |evt| match evt {
            Evt::Text { id, text } => Some((id, text)),
            _ => None,
        })
        .await
    }

    /// 收下一条连接上的**二进制**帧。
    pub async fn next_binary(&mut self, what: &str, timeout: std::time::Duration) -> (ConnId, Vec<u8>) {
        self.wait_for(what, timeout, |evt| match evt {
            Evt::Binary { id, bytes } => Some((id, bytes)),
            _ => None,
        })
        .await
    }

    /// 收下一条连接上的二进制帧，并**断言它来自指定的那条连接**。
    pub async fn binary_from(
        &mut self,
        conn: ConnId,
        what: &str,
        timeout: std::time::Duration,
    ) -> Vec<u8> {
        let (got, bytes) = self.next_binary(what, timeout).await;
        assert_eq!(got, conn, "{what}：帧来自连接 {got}，不是预期的 {conn}");
        bytes
    }

    pub async fn send_text(&self, conn: ConnId, text: &str) {
        self.send(conn, Out::Text(text.to_owned())).await;
    }

    pub async fn send_binary(&self, conn: ConnId, bytes: &[u8]) {
        self.send(conn, Out::Binary(bytes.to_vec())).await;
    }

    /// 关掉某条连接（模拟"协助方那条连接断了"/"求助方掉线"）。
    pub async fn disconnect(&self, conn: ConnId) {
        self.send(conn, Out::Close).await;
    }

    /// 当前还活着的连接 id（升序）。
    pub async fn live_conns(&self) -> Vec<ConnId> {
        let mut ids: Vec<ConnId> = self.shared.out.lock().await.keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    async fn send(&self, conn: ConnId, out: Out) {
        let sender = {
            let guard = self.shared.out.lock().await;
            guard.get(&conn).cloned()
        };
        if let Some(sender) = sender {
            // 连接刚好在这一刻断了：丢一条出站帧不是测试失败（真正该失败的断言在
            // "等不到某个东西"那一侧，而那条会带着更清楚的信息报出来）。
            let _ = sender.send(out);
        }
    }
}

impl Drop for FakeRelay {
    fn drop(&mut self) {
        self.accept_task.abort();
    }
}

/// 一条升级上来的连接。
async fn serve(stream: TcpStream, shared: Arc<Shared>) {
    // 先把请求头与路径取出来：`accept_hdr_async` 的回调在握手那一刻能看到它们。
    let mut meta: Option<(String, String, HashMap<String, String>)> = None;
    let accepted = tokio_tungstenite::accept_hdr_async(
        stream,
        // `Result` 里的 `Response` 是握手响应的附加头；这里不需要额外头。
        // 这个回调的签名是 tokio-tungstenite 定的，`Err` 那一支装的是它自己的
        // `Response`（136 字节），**改不了**——只能在这里放行。选 `allow` 而不是
        // `Box<dyn Error>` 之类：这里根本没有错误要构造，包一层只是为了让 lint 闭嘴。
        #[allow(clippy::result_large_err)]
        |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
         resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
            let uri = req.uri().clone();
            let headers = req
                .headers()
                .iter()
                .map(|(k, v)| {
                    (
                        k.as_str().to_ascii_lowercase(),
                        v.to_str().unwrap_or("<非 UTF-8>").to_owned(),
                    )
                })
                .collect();
            meta = Some((
                uri.path().to_owned(),
                uri.query().unwrap_or_default().to_owned(),
                headers,
            ));
            Ok(resp)
        },
    )
    .await;
    let Ok(ws) = accepted else {
        // 握手失败：这条连接不该出现在测试里。不报事件——测试侧等的是"有连接上来"，
        // 等不到就会带着上下文 panic，比这里静默吞掉更有用（而且能区分"握手失败"）。
        return;
    };

    let id = shared
        .next_id
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let (path, query, headers) = meta.unwrap_or_default();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Out>();
    shared.out.lock().await.insert(id, out_tx);
    let _ = shared.tx.send(Evt::Connected {
        id,
        path,
        query,
        headers,
    });

    let (mut sink, mut incoming) = ws.split();
    loop {
        tokio::select! {
            out = out_rx.recv() => {
                match out {
                    Some(Out::Text(text)) => {
                        if sink.send(Message::Text(text.into())).await.is_err() { break; }
                    }
                    Some(Out::Binary(bytes)) => {
                        if sink.send(Message::Binary(bytes.into())).await.is_err() { break; }
                    }
                    Some(Out::Close) | None => {
                        let _ = sink.close().await;
                        break;
                    }
                }
            }
            frame = incoming.next() => {
                let Some(Ok(frame)) = frame else { break };
                let evt = match frame {
                    Message::Text(text) => Evt::Text { id, text: text.to_string() },
                    Message::Binary(bytes) => Evt::Binary { id, bytes: bytes.to_vec() },
                    Message::Close(_) => break,
                    // Ping/Pong 由 tungstenite 自动处理；假中继**不把它们交给测试**——
                    // 保活那一条（"空闲的健康连接不该被判死"）在 L2 里由 `host` 的保活
                    // 状态机单测覆盖，这里把它们报上来只会让每个用例都要多过滤一次。
                    Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => continue,
                };
                if shared.tx.send(evt).is_err() { break; }
            }
        }
    }

    shared.out.lock().await.remove(&id);
    let _ = shared.tx.send(Evt::Closed { id });
}

/// 从连接事件里取一个请求头（大小写不敏感——HTTP 头本来就大小写不敏感，而"我们发的是不是
/// 小写"这件事不该由这个 helper 决定）。
pub fn header<'a>(headers: &'a HashMap<String, String>, name: &str) -> Option<&'a str> {
    headers.get(&name.to_ascii_lowercase()).map(|s| s.as_str())
}
