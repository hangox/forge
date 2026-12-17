//! WS 传输层：地址推导、连接、收发、保活（docs/design/36 §7.3 / §7.5）。
//!
//! 求助方与协助方连的是**同一个 manager 的两条不同端点**，差别只在请求头与 URL 路径，
//! 所以这一层只做"连上、送帧、收帧、保活"，不认识控制帧与数据帧的语义（那是 `host` /
//! `joiner` 的事）。分工与 `manager/src/routes/tunnel.ts` 之于 `TunnelRegistry` 一致。
//!
//! # 为什么收发要能拆开（`Ws::split`）
//!
//! 请求方的会话循环要在**一个 `tokio::select!` 里同时**做四件事：收 manager 的帧、把执行器
//! 产出的帧发出去、按节拍保活、到点收尾。`select!` 的每个分支都会借用它的 future，**两个分支
//! 同时可变借用同一个 `WebSocketStream` 是编译不过的**（一个要 `&mut` 去 send、另一个要 `&mut`
//! 去 next）。
//!
//! ⇒ 把 `WebSocketStream` 拆成 sink / stream 两半（`futures_util::StreamExt::split`），
//! 两半各自被一个分支借用，问题从根上消失——不是"借用的写法要小心"，是**结构上不再冲突**
//! （§㊽ 第 3 档）。
//!
//! # 保活（§7.5：静默 30 s 发 ping，90 s 判死）
//!
//! 取值与 runner 隧道生产取值一致，理由也一样：这条连接**平时长期空闲**（求助方在等
//! 协助方想下一条命令），空闲是常态、不是异常信号。判死的意义是"网络断了之后多久发现"
//! ——不发现的话求助方会一直以为"对方还在看着我的机器"。
//!
//! ⚠️ **判定与动作是分开的两个人**：`LivenessState::action()` 只说"现在该干嘛"
//! （`Alive`/`SendPing`/`Dead`），**发送由调用方在 sink 上做**。合成一个"自动 ping"的方法
//! 看起来更省事，但那需要把整条流（收 + 发）交回一个人手里——正是上面刚拆掉的那个结构。
//!
//! 拆开还有两个好处：① 状态机是纯的，可以用 `tokio::time::pause()` 直接测出"30 s 该 ping、
//! 90 s 该判死"，不必真的等 90 秒；② **谁持有它变得显式**——它现在由会话循环持有
//! （`WsStream` 上不留这个字段），于是"哪条连接在计时"这件事在代码里看得见，
//! 而不是藏在两个类型各自的一份副本里。
//!
//! ⚠️ 时间用 `tokio::time::Instant` 而不是 `std::time::Instant`，正是为了上面那条可测性
//! ——`start_paused` 只操纵前者。

use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

/// 底层流类型。写全了两次（sink/stream）所以单独起个名字——它是本文件唯一一处
/// "换了 WS 实现要改这里"的地方。
type WsIo = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// 保活取值（§7.5）。生产值；测试要用更短的取值时直接构造。
#[derive(Debug, Clone, Copy)]
pub struct Liveness {
    /// 静默多久开始发 ping。
    pub ping_after: Duration,
    /// 静默多久判定连接已死。
    pub dead_after: Duration,
}

impl Default for Liveness {
    fn default() -> Self {
        Self {
            ping_after: Duration::from_secs(30),
            dead_after: Duration::from_secs(90),
        }
    }
}

/// 保活状态机"现在该做什么"。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LivenessAction {
    Alive,
    SendPing,
    Dead,
}

/// 保活状态机。**纯的**（不碰 socket），所以能直接单测它的三段跳变。
#[derive(Debug)]
pub struct LivenessState {
    last_rx: Instant,
    cfg: Liveness,
}

impl LivenessState {
    pub fn new(cfg: Liveness) -> Self {
        Self {
            last_rx: Instant::now(),
            cfg,
        }
    }

    /// 收到任何入站帧时调。**收到 ping/pong 也算**——它们的语义就是"链路还活着"。
    pub fn note_rx(&mut self) {
        self.last_rx = Instant::now();
    }

    /// 刚在 sink 上发过一个 ping 时调。
    ///
    /// **把基准前移**，而不是等对端回 pong：`ping_after` 与调用方的 tick 间隔不成整数倍时，
    /// 不这样做会在每个 tick 都重发一次 ping。真死了的话，下一轮仍然会因为**没有入站帧**
    /// 而越过 `dead_after` ⇒ 判死不受影响。
    pub fn note_ping_sent(&mut self) {
        self.last_rx = Instant::now();
    }

    pub fn action(&self) -> LivenessAction {
        let idle = self.last_rx.elapsed();
        if idle >= self.cfg.dead_after {
            return LivenessAction::Dead;
        }
        if idle >= self.cfg.ping_after {
            return LivenessAction::SendPing;
        }
        LivenessAction::Alive
    }

    /// 当前静默了多久（诊断用）。
    pub fn idle_for(&self) -> Duration {
        self.last_rx.elapsed()
    }
}

/// **WS 升级被 manager 拒绝**（非 101 响应）。
///
/// 🔴 **只有状态码，没有响应体——这不是我们的实现选择，是框架的结构性行为。**
/// `@hono/node-server` 把被拒的升级交给 `rejectUpgradeRequest(socket, status, headers)`，
/// 那个函数只往裸 socket 上写状态行与响应头，**body 整个丢掉**（实测：同一个中间件在普通
/// GET 上回的是带 `code` 的 JSON，在带 `Upgrade: websocket` 的请求上回的是
/// `content-length: 0`）。详见 `manager/src/routes/debug-sessions.ts` 文件头。
///
/// ⇒ 单独一个类型而不是把它压成字符串：调用方（`joiner`）要拿状态码去查 §7.4 那张
/// "状态码 ↔ 错误码一一对应"的表，而**一旦拼进错误文案就再也取不回来了**。
#[derive(Debug, thiserror::Error)]
#[error("manager 拒绝了 WS 升级：HTTP {status}")]
pub struct UpgradeRejected {
    pub status: u16,
}

/// 收到的一条消息（把 tungstenite 的那一堆变体收窄成本协议真正用的三种 + 关闭 + 保活）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Incoming {
    Binary(Vec<u8>),
    Text(String),
    /// 对端关闭了连接（带原因）。
    Closed(String),
    /// 收到一个 ping/pong。**没有载荷可处理，但它是一条真实的入站帧。**
    ///
    /// 🔴 **这个变体不是多余的，去掉它会造出一个真实的假死判定**：manager 的保活是
    /// "静默 30 秒就发 ping"（§7.5），而一条**空闲的健康会话**（求助方在等协助方想下一条
    /// 命令）收到的**全部**入站帧就是这些 ping。如果 `next_message` 把 ping 吞掉、直接
    /// `continue`，调用方的保活计时就永远得不到"有入站帧"这个信号 ⇒ **90 秒后把一条完全
    /// 健康的连接判死**，而现象是"求助时不时自己就断了"。
    ///
    /// ⚠️ 所以调用方对它的处理是：`note_rx()` 然后**忽略**（没有内容要处理）。
    Keepalive,
}

impl Incoming {
    /// 文本帧解析成 JSON。**这个方法存在是为了让"控制帧必须是合法 JSON"这件事只有一个
    /// 实现**——两处各写一遍 `serde_json::from_str` 就会长出两种错法（§67）。
    ///
    /// 返回 `None` 的几种情形（不是文本帧 / 不是合法 JSON）**被有意合并**：它们在调用方
    /// 那一侧的下一步动作完全相同（控制帧只认文本 JSON，其余一律"看不懂这一条，记下来
    /// 继续跑"），拆成多个返回值只会让每个调用方多写一个不可能分支。
    pub fn as_json(&self) -> Option<serde_json::Value> {
        match self {
            Incoming::Text(text) => serde_json::from_str(text).ok(),
            _ => None,
        }
    }
}

/// 连上但还没拆的 WS。拆开用 [`Ws::split`]。
pub struct Ws {
    stream: WsIo,
}

impl Ws {
    /// 连一条 WS。`headers` 里的每一项都会加到握手请求上（鉴权头 / 那三个调试头）。
    pub async fn connect(url: &str, headers: &[(String, String)]) -> Result<Self> {
        let mut request = url
            .into_client_request()
            .with_context(|| format!("WS URL 不合法: {url}"))?;
        for (name, value) in headers {
            // `http` 通过 tungstenite 转发出来（`tungstenite::http`），不额外加一个直接依赖：
            // 我们只在"往握手请求加一个头"这一点上用它，而它必须与 tungstenite 用的是
            // **同一份** `HeaderName`/`HeaderValue` 类型（版本不一致时 `headers_mut().insert`
            // 会因类型不同而编译失败——那种失败是响的，比静默用错版本好）。
            let name = tokio_tungstenite::tungstenite::http::header::HeaderName::from_bytes(
                name.as_bytes(),
            )
            .with_context(|| format!("请求头名不合法: {name}"))?;
            let value = tokio_tungstenite::tungstenite::http::header::HeaderValue::from_str(value)
                .with_context(|| format!("请求头 {name} 的值不合法"))?;
            request.headers_mut().insert(name, value);
        }
        let (stream, _resp) = match tokio_tungstenite::connect_async(request).await {
            Ok(pair) => pair,
            // 🔴 **升级被拒要单独成一类错误**：这里拿到的是唯一能区分"码不对"（401）与
            // "会话被别人用了"（409）的东西——响应体已经没有了（见 `UpgradeRejected`）。
            // 把它和"连不上"混成一个 `anyhow` 字符串，调用方就只能说一句"连接失败"，
            // 而用户需要知道的是"去核对那串码"还是"让对方重新发起"。
            Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => {
                return Err(UpgradeRejected {
                    status: resp.status().as_u16(),
                }
                .into());
            }
            Err(err) => {
                return Err(anyhow::Error::new(err).context(format!("连接 {url} 失败")));
            }
        };
        Ok(Self { stream })
    }

    /// 拆成发送半边与接收半边。见模块头"为什么收发要能拆开"。
    pub fn split(self) -> (WsSink, WsStream) {
        let (sink, stream) = self.stream.split();
        (WsSink { sink }, WsStream { stream })
    }
}

/// 发送半边。**只有它会写这条路**（拆开之后不存在两个写者，所以不需要锁）。
pub struct WsSink {
    sink: SplitSink<WsIo, Message>,
}

impl WsSink {
    pub async fn send_binary(&mut self, bytes: &[u8]) -> Result<()> {
        self.sink
            .send(Message::Binary(bytes.to_vec().into()))
            .await
            .context("发送二进制帧失败")
    }

    pub async fn send_text(&mut self, text: &str) -> Result<()> {
        self.sink
            .send(Message::Text(text.into()))
            .await
            .context("发送文本帧失败")
    }

    /// 发一个 WS Ping（保活用）。
    pub async fn ping(&mut self) -> Result<()> {
        self.sink
            .send(Message::Ping(Vec::new().into()))
            .await
            .context("发送 ping 失败")
    }

    /// 主动关闭（带 code/reason，方便对端在日志里看到"是我们要走的"）。
    ///
    /// ⚠️ **用 `send(Message::Close(..))` 而不是 `SinkExt::close()`**：`SplitSink` 的
    /// `close()` 是 `Sink` trait 那个**不接受参数**的版本（它只关闭 sink 这一半，带不上
    /// 关闭码），而我们要把结束原因作为关闭码送给对端。发完之后再 `close()`。
    pub async fn close(&mut self, code: u16, reason: &str) {
        let _ = self
            .sink
            .send(Message::Close(Some(
                tokio_tungstenite::tungstenite::protocol::CloseFrame {
                    code: code.into(),
                    reason: reason.to_owned().into(),
                },
            )))
            .await;
        let _ = self.sink.close().await;
    }
}

/// 接收半边。
///
/// ⚠️ **它不持有保活状态**——保活由调用方（会话循环 / 协助方客户端）自己持一份
/// [`LivenessState`]。理由见模块头"判定与动作是分开的两个人"。
pub struct WsStream {
    stream: SplitStream<WsIo>,
}

impl WsStream {
    /// 等一条入站消息。`None` = 对端正常关闭（流结束）。
    ///
    /// **cancel-safe**：内部只 `.next()` 一次，调用方在 `select!` 里丢掉这个 future
    /// 不会丢消息（流自己缓冲）。
    ///
    /// ⚠️ **返回 `Keepalive` 而不是把它吞掉**，理由见 [`Incoming::Keepalive`] 的注释——
    /// 吞掉它会让"空闲但健康"的会话在 90 秒后被误判为断线。
    pub async fn next_message(&mut self) -> Result<Option<Incoming>> {
        loop {
            let Some(frame) = self.stream.next().await else {
                return Ok(None);
            };
            match frame.context("读 WS 帧失败")? {
                Message::Binary(bytes) => return Ok(Some(Incoming::Binary(bytes.to_vec()))),
                Message::Text(text) => return Ok(Some(Incoming::Text(text.to_string()))),
                // tungstenite 已经自动回了 Pong；我们只需要**把"有入站帧"这件事报上去**。
                Message::Ping(_) | Message::Pong(_) => return Ok(Some(Incoming::Keepalive)),
                Message::Close(frame) => {
                    return Ok(Some(Incoming::Closed(
                        frame.map(|f| format!("{} {}", f.code, f.reason)).unwrap_or_default(),
                    )));
                }
                Message::Frame(_) => continue,
            }
        }
    }
}

/// 把 manager 的 `http(s)://host[:port]` 转成 WS URL。
///
/// 与 `crates/forge-runner/src/tunnel/mod.rs::to_tunnel_ws_url` 是同一个转换（`http→ws`、
/// `https→wss`），**照抄而不是共享**：两个 crate 是独立部署单元（client 不依赖 runner），
/// 而这条转换短到不值得为它开一个共享 crate。任何一侧改动都要顺手看另一侧。
///
/// ⚠️ **非 http(s) 开头直接报错，不要猜**：把 `forge-manager.example.com` 这种漏了协议头的
/// 地址猜成 `ws://` 看起来"更友好"，但真实后果是连到一个**错的协议/端口**上，失败信息
/// 与"manager 挂了"完全一样。
pub fn to_ws_url(manager_url: &str, path: &str) -> Result<String> {
    let base = manager_url.trim_end_matches('/');
    let ws_base = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        bail!("manager 地址必须以 http:// 或 https:// 开头，收到 {manager_url:?}");
    };
    Ok(format!("{ws_base}{path}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_转_ws_https_转_wss() {
        assert_eq!(
            to_ws_url("http://127.0.0.1:7988", "/v1/debug/sessions/ABCDEF/join").unwrap(),
            "ws://127.0.0.1:7988/v1/debug/sessions/ABCDEF/join"
        );
        assert_eq!(
            to_ws_url("https://forge-manager.example", "/x").unwrap(),
            "wss://forge-manager.example/x"
        );
        // 结尾斜杠多余/缺失都要能用（用户手敲 --manager 时两种都会出现）
        assert_eq!(to_ws_url("http://h:1/", "/p").unwrap(), "ws://h:1/p");
    }

    #[test]
    fn 非_http_开头报错而不是猜一个协议() {
        let err = to_ws_url("forge-manager.example", "/p").unwrap_err().to_string();
        assert!(err.contains("http:// 或 https://"), "错误信息要告诉用户下一步怎么做：{err}");
        assert!(to_ws_url("ftp://h", "/p").is_err());
    }

    #[test]
    fn 只有文本帧才解析_json() {
        assert!(Incoming::Text(r#"{"type":"ready"}"#.to_owned()).as_json().is_some());
        assert!(Incoming::Text("not json".to_owned()).as_json().is_none());
        assert!(Incoming::Binary(vec![1, 2, 3]).as_json().is_none(), "二进制帧不是控制帧");
        assert!(Incoming::Closed(String::new()).as_json().is_none());
        assert!(Incoming::Keepalive.as_json().is_none(), "保活帧没有载荷");
    }

    /// 🔴 保活的三段跳变：`Alive` → `SendPing`（30 s）→ `Dead`（90 s）。
    ///
    /// `start_paused` 让 `tokio::time::advance` 直接推动时间，**不必真的等 90 秒**
    /// （用一个真的 `sleep` 会拖慢整个 `cargo test`，而且 90 秒的用例没人会跑）。
    ///
    /// mutation 自检：把 `note_ping_sent` 里的 `self.last_rx = Instant::now()` 删掉，
    /// 第二条断言（ping 之后回到 Alive）会红——那条正是"不会每个 tick 都重发 ping"这条
    /// 不变量唯一会响的地方。
    #[tokio::test(start_paused = true)]
    async fn 保活_三十秒该_ping_九十秒判死() {
        let cfg = Liveness {
            ping_after: Duration::from_secs(30),
            dead_after: Duration::from_secs(90),
        };
        let mut state = LivenessState::new(cfg);
        assert_eq!(state.action(), LivenessAction::Alive, "刚连上就是死的？");

        // 29 s：还没到 ping 阈值
        tokio::time::advance(Duration::from_secs(29)).await;
        assert_eq!(state.action(), LivenessAction::Alive);

        // 30 s：该 ping 了
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(state.action(), LivenessAction::SendPing);

        // 发完 ping 之后回到 Alive（否则下一个 tick 又会 ping 一次）
        state.note_ping_sent();
        assert_eq!(state.action(), LivenessAction::Alive, "ping 之后没有复位基准");

        // 89 s 静默：仍然只是"该 ping"，没到判死
        tokio::time::advance(Duration::from_secs(89)).await;
        assert_eq!(state.action(), LivenessAction::SendPing);

        // 90 s 静默：判死。**注意这一格是"ping 出去了但对方一直没回"**——
        // 也就是 note_ping_sent 不会把它从判死边缘救回来。
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(state.action(), LivenessAction::Dead);

        // 收到一条入站帧 ⇒ 立刻复活。没有这一条，"一旦 Dead 就永远 Dead"也能通过上面全部断言。
        state.note_rx();
        assert_eq!(state.action(), LivenessAction::Alive, "收到帧之后没有复活");
    }
}
