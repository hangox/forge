//! runner↔manager 反向隧道（#54）——runner 侧，"主动连出去 + 拨号自己的本地端口"这一半。
//! manager 侧对应实现是 manager 的 `TunnelRegistry`/`GET /v1/runners/:id/tunnel`，两边跑
//! 的是同一套 `forge_proto::relay_protocol` 多路复用协议，跟 #36（构建流量中继）**同一份
//! 协议、反过来的方向**。
//!
//! 【为什么会有这个东西】manager 想访问某个 runner 的 HTTP 端点（当前唯一的消费场景是
//! 日志 SSE，`GET /v1/jobs/:id/logs`）时，不能假设自己能直连 runner——runner 可能在 ufw
//! 只放行 SSH 的机器上、可能在 NAT 后、可能在别人管的云网络里（#51 的真实症状：
//! `runner-linux-1`/`runner-linux-2` 的 7979 端口从 manager 那台机器根本连不上）。runner 本来就在
//! 主动连 manager（心跳、`GET /v1/jobs/next` long-poll），这里只是把这条已经存在的出站
//! 能力升级成一条常驻的多路复用隧道，manager 需要访问 runner 时，通过这条隧道"借道"runner
//! 自己已经打开的连接反向访问它自己——manager 全程不需要任何入站到 runner 的连接。
//!
//! 【本模块 vs `relay/`：故意不合并的两种状态机】`relay/`（#36）是**单次 job 生命周期**
//! 模型：登记会话、等一次连接、用完 `shutdown`，明确不支持重连（见该模块头"已知限制"，
//! 因为一次构建因网络抖动失败是可以接受的）。这里需要的是**runner 整个进程生命周期**内
//! 常驻、断了要自动重连的隧道——manager 需要在 runner 的整个在线期间随时能发起日志请求，
//! 不是"服务一次就完事"。两种生命周期语义不同，硬塞进同一个类型（或者在 `relay::RelaySession`
//! 上加一个"要不要重连"的开关）只会让两边的读者都要分心去想"这个字段在我这种场景下到底
//! 该是什么值"，所以新写一个模块，不是重造轮子。
//!
//! 【谁发起、什么时候建、断了怎么办】runner 注册成功、拿到 `runner_token` 之后立刻发起
//! （[`tunnel_loop`]，跟 `heartbeat_loop` 同一个时机点、同级 spawn）。断线（网络抖动、
//! manager 重启、manager 还没升级到支持这个端点）无限退避重连，用跟心跳/注册同一个
//! [`crate::mgr::client::Backoff`]，不重新发明；重连不阻塞心跳/领活/构建继续正常跑
//! （这是一条独立的后台任务，不是心跳循环的一部分）。manager 重启导致的旧连接失效由
//! manager 侧"新连接替换旧 entry"处理，runner 这边只管无限重试，不需要跟 manager 做任何
//! 特殊握手协调。
//!
//! 【信任边界：只拨自己，不信任 manager 传来的 host/port】收到 `Open{host,port,..}` 时
//! **忽略这两个字段的实际取值**，永远只拨 `127.0.0.1:<自己的 bind 端口>`——manager 是
//! 一等公民没错，但没必要给它比"访问 runner 自己"更大的信任面，见
//! `forge_proto::relay_protocol::RelayMessage::Open` 的文档注释。

mod stream;

use anyhow::{Context, Result, bail};
use forge_proto::control_protocol::{
    CONTROL_PROTOCOL_DIGEST, CONTROL_PROTOCOL_MIN_PEER_REVISION, CONTROL_PROTOCOL_REVISION,
    MANAGER_TUNNEL_WIRE_VERSION_HEADER, RUNNER_DIGEST_HEADER, RUNNER_MIN_PEER_REVISION_HEADER,
    RUNNER_REVISION_HEADER, RUNNER_TUNNEL_WIRE_VERSION_HEADER, TUNNEL_WIRE_VERSION,
};
use forge_proto::relay_protocol::RelayMessage;
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::ClientRequestBuilder;

use crate::mgr::client::Backoff;

/// 隧道连接的存活检测阈值。**做成参数而不是写死的常量，是为了能被测试**——生产值以分钟计，
/// 测试里等不起；而 `tokio` 的暂停时钟（`start_paused`）在有 I/O 挂起时不会自动推进，
/// 对这个"真的建一条 TCP 连接然后让它静默"的场景不适用（实测过，不是想当然）。
#[derive(Clone, Copy)]
struct Liveness {
    /// 存活检测的轮询间隔。只影响"最坏情况下多晚发现连接死了"的粒度，不影响判定阈值本身。
    tick: std::time::Duration,
    /// 静默多久开始主动发 WS Ping。**必须明显小于 `dead_after`**，否则 ping 还没来得及换回
    /// 一个 Pong 就已经判死，会把健康但空闲的连接误杀——隧道平时确实长期空闲（只有管理页
    /// 有人看日志时才有流量），空闲是常态，不是异常信号。
    ping_after: std::time::Duration,
    /// 静默多久判定连接已死。**这个值是"日志功能最长多久恢复"的上界**——真机事故里它实际
    /// 是无穷大（没有这个机制）。
    dead_after: std::time::Duration,
}

impl Liveness {
    /// 生产取值：10s 轮询、静默 30s 开始 ping、静默 90s 判死（中间有三次 ping 机会，
    /// 任何一次换回任何入站帧都会重置）。
    const PRODUCTION: Self = Self {
        tick: std::time::Duration::from_secs(10),
        ping_after: std::time::Duration::from_secs(30),
        dead_after: std::time::Duration::from_secs(90),
    };
}

/// 把 manager 的 `http(s)://host[:port]` 转成这个 runner 的隧道端点 WS URL。跟
/// `forge-client::relay::to_relay_ws_url` 同一个转换逻辑，但**这里必须支持 `wss://`**——
/// 生产环境 manager 地址是 `https://forge.example.com`（docs/runner/06 的真实
/// `runner.toml` 示例），不是 client↔runner 那种明文直连的同 LAN 场景，见 Cargo.toml 里
/// `tokio-tungstenite` 依赖的注释（这里开了 TLS，forge-client 那份故意没开）。
fn to_tunnel_ws_url(manager_url: &str, runner_id: &str) -> Result<String> {
    let base = manager_url.trim_end_matches('/');
    let ws_base = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        bail!("manager 地址不是以 http(s):// 开头，无法推导出隧道 WS URL: {manager_url:?}");
    };
    Ok(format!("{ws_base}/v1/runners/{runner_id}/tunnel"))
}

/// 从 `config.runner.bind`（形如 `"0.0.0.0:7979"`）里取出端口号——隧道拨号目标永远是
/// `127.0.0.1:<这个端口>`，不是 bind 地址本身（bind 可能是 `0.0.0.0`，拨号目标必须是一个
/// 具体能连的地址，同一台机器上 `127.0.0.1` 永远等价于"我自己"，不需要处理 `0.0.0.0`
/// 不能直接拨这件事——调用方不用关心这个细节，这个函数已经把"bind 地址"和"拨号目标"两个
///不同概念的转换做掉了）。
fn local_port_from_bind(bind: &str) -> Result<u16> {
    let (_, port_str) = bind
        .rsplit_once(':')
        .with_context(|| format!("runner.bind 不是 host:port 形式: {bind:?}"))?;
    port_str
        .parse::<u16>()
        .with_context(|| format!("runner.bind 的端口不是合法数字: {port_str:?}"))
}

/// 隧道帧版本独立于 zod 控制面 DTO；这里仅观测，避免 manager-first 灰度中旧 manager 因没回 header
/// 就让新 runner 停止重连。真正升级 wire 格式时再把不匹配收紧为拒绝会话，不能静默拿不同帧格式
/// 硬通。
fn observe_manager_tunnel_wire_version(headers: &http::HeaderMap) {
    let reported = headers
        .get(MANAGER_TUNNEL_WIRE_VERSION_HEADER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u16>().ok());
    match reported {
        Some(version) if version == TUNNEL_WIRE_VERSION => {
            tracing::debug!(version, "tunnel: manager relay wire version 匹配");
        }
        Some(version) => {
            tracing::error!(
                runner_version = TUNNEL_WIRE_VERSION,
                manager_version = version,
                "tunnel: manager relay wire version 不匹配；当前 observe 阶段仍建立会话，升级帧格式前必须先实施强制 gate"
            );
        }
        None => {
            tracing::warn!(
                "tunnel: manager 未返回 relay wire version header（旧版本或中间代理剥离）；当前仅 observe"
            );
        }
    }
}

/// 常驻循环：跟 `heartbeat_loop` 同级 spawn，断线无限退避重连，直到进程退出。不返回
/// `Result`——这条任务本来就该跑到进程结束，没有"正常完成"这个概念（对照 `heartbeat_loop`
/// 同样不返回 `Result` 的理由）。
pub async fn tunnel_loop(
    manager_url: String,
    runner_id: String,
    runner_token: String,
    bind: String,
) {
    let local_port = match local_port_from_bind(&bind) {
        Ok(port) => port,
        Err(err) => {
            // 配置错误，不是网络问题——重试也不会自己变好，打一条 ERROR 之后这条任务直接
            // 退出（不是 panic 整个进程：隧道只是"日志能不能通过 manager 代理看"这一个
            // 功能，config 里 bind 解析失败本身应该早就在别处（入站 HTTP 面启动）暴露过了，
            // 这里再报一次是防御性的，不应该真的走到这条分支）。
            tracing::error!(bind, error = %err, "tunnel: 无法从 runner.bind 解析出本地端口，隧道功能不可用（这不是网络问题，配置需要人工修）");
            return;
        }
    };

    let mut backoff = Backoff::new();
    loop {
        match connect_and_serve(
            &manager_url,
            &runner_id,
            &runner_token,
            local_port,
            &mut backoff,
            Liveness::PRODUCTION,
        )
        .await
        {
            Ok(()) => tracing::info!(
                runner_id,
                "tunnel: 连接结束（manager 主动断开或网络中断），准备重连"
            ),
            Err(err) => {
                // ⚠️ `{err:#}` 而不是 `%err`：这是 anyhow 的错误链格式化。`%err`（Display）
                // **只打最外层那句 context**，底层原因全部丢掉——2026-08-26 排查半开连接
                // 事故时，日志里躺着的就是一句光秃秃的「连接 manager 隧道端点失败」，
                // 分不清是 TLS 失败、连接被拒还是超时，**而这三者指向的原因完全不同**。
                // 一条不说清原因的错误日志，在排查时的价值接近于零。
                tracing::warn!(runner_id, error = format!("{err:#}"), "tunnel: 连接 manager 失败，准备重试")
            }
        }
        backoff.wait_and_grow().await;
    }
}

/// 跑一次完整的隧道会话：连 WS、服务到连接结束才返回。握手成功后立刻 `backoff.reset()`——
/// 退避计时器归零发生在"连上了"这一刻，不是等这个函数整体返回才归零，这样"连上很久之后
/// 才断"和"刚连上就断"不会被同一套退避序列不公平地对待（前者理应从头开始退避，不是继承
/// 上一轮失败累积的等待时间）。
async fn connect_and_serve(
    manager_url: &str,
    runner_id: &str,
    runner_token: &str,
    local_port: u16,
    backoff: &mut Backoff,
    liveness: Liveness,
) -> Result<()> {
    let ws_url = to_tunnel_ws_url(manager_url, runner_id)?;
    let uri: http::Uri = ws_url
        .parse()
        .with_context(|| format!("隧道 WS URL 不是合法 URI: {ws_url:?}"))?;
    let request = ClientRequestBuilder::new(uri)
        .with_header("Authorization", format!("Bearer {runner_token}"))
        .with_header(
            RUNNER_TUNNEL_WIRE_VERSION_HEADER,
            TUNNEL_WIRE_VERSION.to_string(),
        )
        // tunnel route 同样走 runnerAuth；若这里缺少控制面 headers，manager 会把 heartbeat
        // 已观测到的 digest 覆盖回 unknown，造成“隧道刚连上页面反而丢协议状态”。
        .with_header(RUNNER_DIGEST_HEADER, CONTROL_PROTOCOL_DIGEST)
        .with_header(
            RUNNER_REVISION_HEADER,
            CONTROL_PROTOCOL_REVISION.to_string(),
        )
        .with_header(
            RUNNER_MIN_PEER_REVISION_HEADER,
            CONTROL_PROTOCOL_MIN_PEER_REVISION.to_string(),
        );

    let (ws, response) = tokio_tungstenite::connect_async(request)
        .await
        .context("连接 manager 隧道端点失败")?;
    observe_manager_tunnel_wire_version(response.headers());
    backoff.reset();
    tracing::info!(runner_id, "tunnel: 已连上 manager，隧道就绪");

    let (mut ws_sink, mut ws_stream) = ws.split();
    let registry = stream::StreamRegistry::new();
    let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<RelayMessage>();
    // ping 走**独立的一条 channel**，不跟 `out_tx` 合并成一个 enum：`out_tx` 的类型
    // (`UnboundedSender<RelayMessage>`) 是 `stream::StreamRegistry::spawn_dial` 的入参，
    // 改它会牵动整个 per-stream 层，而这里要发的是 WS 控制帧、根本不是 RelayMessage。
    let (ping_tx, mut ping_rx) = tokio::sync::mpsc::unbounded_channel::<()>();

    // writer 任务：跟 `relay::RelaySession::bind_client`/`forge-client::relay::serve_relay_tunnel`
    // 同一个结构，两边独立实现（不同 WS 库的 `Message`/`Sink` 类型不兼容），不是遗漏了复用。
    let writer = tokio::spawn(async move {
        loop {
            let msg = tokio::select! {
                relay = out_rx.recv() => match relay {
                    Some(m) => Message::Binary(m.encode().into()),
                    None => break,
                },
                ping = ping_rx.recv() => match ping {
                    Some(()) => Message::Ping(Default::default()),
                    None => break,
                },
            };
            if ws_sink.send(msg).await.is_err() {
                break;
            }
        }
    });

    // 【#54 存活检测，2026-08-26 真机事故后补】原来这里是裸的
    // `while let Some(frame) = ws_stream.next().await`，**没有任何超时**——于是一条
    // 半开（half-open）的 TCP 连接会让这个循环永远阻塞下去，`connect_and_serve` 永不返回，
    // 外层 `tunnel_loop` 的重连逻辑**一次都不会被触发**。
    //
    // 真机怎么暴露的：manager 于 2026-08-26 00:45 重启（内存 `TunnelRegistry` 随之清空）。
    // runner-linux-1/2/3 收到了连接关闭，20 秒内各自重连成功；而两台 runner-pool 的网络路径
    // （经 nps 跳板）**没有把这次关闭传递过去**，它们的 socket 在 OS 看来仍是 ESTAB，
    // 实测**9.38 小时零收发**。结果是 manager 侧 Map 里已经没有它们、runner 侧却以为
    // 隧道还好好的——**永久脑裂**，日志功能对这两台机器彻底不可用（502 RUNNER_UNREACHABLE），
    // 而且不会自愈、没有任何告警。
    //
    // ⚠️ 关键认识：**"对端关闭"是一个需要网络配合才能送达的事件，不能当作必然会发生。**
    // 中间任何一跳（跳板、NAT、防火墙）都可能把 FIN/RST 吃掉。所以任何"断了就重连"的
    // 设计，都必须自己有一个不依赖对端的超时兜底，否则它只在网络友好的路径上成立——
    // 这次五台机器里三台成立、两台不成立，正是这条的写照。
    //
    // 修法是最朴素的一种：静默超过 `TUNNEL_PING_AFTER` 就主动发 WS Ping；再静默满
    // `TUNNEL_DEAD_AFTER` 仍无任何入站帧，就判定这条连接已死、主动结束会话交给外层重连。
    // **任何入站帧都算活着**（不止 Pong）——tungstenite 收到 Pong 也会作为 `Message::Pong`
    // 交上来，正常业务流量同样能证明连接活着，不需要区分。
    let mut last_inbound = tokio::time::Instant::now();
    let mut ticker = tokio::time::interval(liveness.tick);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await; // interval 的第一次 tick 立即返回，先消费掉

    loop {
        let frame = tokio::select! {
            frame = ws_stream.next() => frame,
            _ = ticker.tick() => {
                let idle = last_inbound.elapsed();
                if idle >= liveness.dead_after {
                    tracing::warn!(
                        runner_id,
                        idle_secs = idle.as_secs(),
                        "tunnel: 连接已静默超过存活上限（对端关闭可能被中间网络吃掉了），主动断开并重连"
                    );
                    break;
                }
                if idle >= liveness.ping_after && ping_tx.send(()).is_err() {
                    tracing::debug!(runner_id, "tunnel: writer 任务已结束，无法发送 ping，结束这次会话");
                    break;
                }
                continue;
            }
        };

        let Some(frame) = frame else { break };
        last_inbound = tokio::time::Instant::now();
        match frame {
            Ok(Message::Binary(bytes)) => match RelayMessage::decode(&bytes) {
                Ok(RelayMessage::Open { stream_id, .. }) => {
                    // 故意不看 host/port——见本模块头文档"信任边界"一节，永远只拨自己。
                    registry.spawn_dial(stream_id, local_port, out_tx.clone());
                }
                Ok(other) => registry.dispatch_inbound(other).await,
                Err(err) => tracing::warn!(%err, "tunnel: 收到无法解码的消息，忽略"),
            },
            Ok(_) => {} // Text/Ping/Pong 等：协议只用 Binary 帧，但**收到它们同样算"连接活着"**（已在上面刷新 last_inbound）。
            Err(err) => {
                tracing::debug!(%err, "tunnel: WS 连接出错，结束这次隧道会话");
                break;
            }
        }
    }

    writer.abort();
    // 【#72 修复点】整条 WS 连接到这里已经结束——这一刻 `registry` 里可能还挂着尚未收到
    // 终态的 per-stream 任务（拨号还没完成，或者已经拨通、正阻塞在等 manager 后续消息）。
    // 之前这里什么都不做，任由它们继续卡在 `in_rx.recv()` 上——它们的 `in_tx` 只被这个
    // 已经不存在的 WS 连接的读循环持有，之后再也不会有任何消息投递进来，永久泄漏（跟 #63
    // 是同一类"没人主动通知就永久卡住"的病根，这次触发条件是整条连接断开，不是单条
    // stream 被放弃）。见 `StreamRegistry::shutdown_all` 的文档注释。
    registry.shutdown_all().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 【#54 存活检测的回归测试，2026-08-26 真机事故直接对应】
    ///
    /// 事故形态：manager 重启后，两台 runner-pool 的 socket 在 OS 看来仍是 `ESTAB`，实测
    /// **9.38 小时零收发**——因为它们的网络路径（经 nps 跳板）把对端的关闭吃掉了。旧代码
    /// 那个裸的 `while let Some(frame) = ws_stream.next().await` 于是**永远不返回**，外层
    /// 重连逻辑一次都没被触发，日志功能对这两台机器永久不可用且不会自愈。
    ///
    /// 这个用例就是在复现那条半开连接：假 manager 完成 WS 握手之后**什么都不发、也不关闭**。
    /// 断言只有一条、也是唯一重要的一条：**`connect_and_serve` 必须返回**。它返回了，外层
    /// `tunnel_loop` 就会重连；它不返回，就是事故本身。
    ///
    /// ⚠️ **这个用例不能用 `start_paused = true` 跑**——tokio 的暂停时钟只在运行时完全空闲时
    /// 自动推进，而这里有一条真实的 TCP 连接挂在 I/O 驱动上，时钟不会自己走（**实测确认过，
    /// 第一版就是这么写的、卡在 timeout 上失败了**）。所以改成把存活阈值参数化、测试传毫秒级
    /// 的值：跑得快，且测的是同一段代码路径。
    #[tokio::test]
    async fn a_silent_half_open_connection_is_declared_dead_instead_of_blocking_forever() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            // 握手完就把连接"冻"在这里：不发帧、不关闭，正是真机上那条连接的样子。
            std::mem::forget(ws);
        });

        let liveness = Liveness {
            tick: Duration::from_millis(10),
            ping_after: Duration::from_millis(20),
            dead_after: Duration::from_millis(80),
        };
        let mut backoff = Backoff::new();
        // 上限给到 dead_after 的 25 倍：修好了会在 ~80ms 返回；没修好就会一直卡到这个 timeout，
        // 那正是真机上那条 9.38 小时不返回的连接的缩微版。
        let outcome = tokio::time::timeout(
            Duration::from_secs(2),
            connect_and_serve(&format!("http://{addr}"), "run_test", "tok", 1, &mut backoff, liveness),
        )
        .await;

        assert!(
            outcome.is_ok(),
            "静默的半开连接必须在存活上限内被判死并让会话返回（这样外层才会重连），而不是永久阻塞"
        );
    }

    #[test]
    fn to_tunnel_ws_url_converts_https_to_wss_and_appends_the_runner_path() {
        assert_eq!(
            to_tunnel_ws_url("https://forge.example.com", "run_abc").unwrap(),
            "wss://forge.example.com/v1/runners/run_abc/tunnel"
        );
    }

    #[test]
    fn to_tunnel_ws_url_converts_http_scheme_too() {
        assert_eq!(
            to_tunnel_ws_url("http://127.0.0.1:7878", "run_abc").unwrap(),
            "ws://127.0.0.1:7878/v1/runners/run_abc/tunnel"
        );
    }

    #[test]
    fn to_tunnel_ws_url_strips_a_trailing_slash_before_appending_the_path() {
        assert_eq!(
            to_tunnel_ws_url("https://forge.example.com/", "run_abc").unwrap(),
            "wss://forge.example.com/v1/runners/run_abc/tunnel"
        );
    }

    #[test]
    fn to_tunnel_ws_url_rejects_a_url_without_a_recognized_scheme() {
        assert!(
            to_tunnel_ws_url("forge.example.com", "run_abc").is_err(),
            "没有 http(s):// 前缀应该报错，不能悄悄拼出一个错误的 URL"
        );
    }

    #[test]
    fn local_port_from_bind_extracts_the_port() {
        assert_eq!(local_port_from_bind("0.0.0.0:7979").unwrap(), 7979);
        assert_eq!(local_port_from_bind("127.0.0.1:1").unwrap(), 1);
    }

    #[test]
    fn local_port_from_bind_rejects_malformed_input() {
        assert!(local_port_from_bind("not-a-bind-address").is_err());
        assert!(local_port_from_bind("0.0.0.0:not-a-port").is_err());
    }

    // ─────────────────────────────────────────────
    // 【端到端】用一个真实的假 manager（axum，跟 runner 自己入站 HTTP 面同一个库，不是新
    // 引入测试依赖）驱动 `connect_and_serve` 的真实握手 + 消息泵，不是分别测每一小块再
    // 假装拼得起来能工作——跟 #36 `api/relay.rs::full_relay_round_trip_through_...` 同一个
    // 测试哲学。
    // ─────────────────────────────────────────────

    use std::sync::Arc;
    use std::time::Duration;

    use axum::Router;
    use axum::extract::ws::{Message as AxumMessage, WebSocket, WebSocketUpgrade};
    use axum::response::IntoResponse;
    use axum::routing::get;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::Mutex;

    /// 起一个真实本地 TCP 回显服务器——扮演"runner 自己的入站 HTTP 面"（真实场景里这里是
    /// `127.0.0.1:<runner.bind 端口>`），收到什么就原样写回去，测试断言直接比对字节。
    async fn spawn_echo_target() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let Ok((mut conn, _)) = listener.accept().await else {
                return;
            };
            let mut buf = [0u8; 4096];
            loop {
                match conn.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if conn.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        port
    }

    /// 假 manager 这一侧的完整脚本：升级成功后发 `Open`（**故意带一个错误的 host/port**，
    /// 验证 runner 真的不看这两个字段，永远拨自己）→ 等 `OpenOk` → 发 `Data` → 等回声
    /// `Data` → 发 `Close` → 主动关闭连接（模拟 manager 这次代理请求结束）。
    ///
    /// **返回 `Result` 而不是直接 `assert!`/`panic!`**：这个函数跑在 axum 每个连接自己的
    /// 处理任务里，那个任务的 panic 不会让外层 `#[tokio::test]` 失败（tokio 生成的任务
    /// panic 默认只终止那一个任务，不会向上传播）——如果这里用 `assert_eq!`，"假 manager
    /// 的断言没通过"这件事会被悄悄吞掉，测试本身可能因为"runner 那头看到连接断了就正常
    /// 返回 Ok"而误判成通过。这不是猜测：#54 revert-then-confirm-fail 验证"runner 是否真
    /// 忽略 host/port"这条不变量时，第一版就是用 `assert!` 写的，撞上了这个陷阱——把
    /// dial 改成信任 manager 传来的 port 之后，assert 确实 panic 了（能在测试输出里看到
    /// 那条 panic 日志），但外层 `#[tokio::test]` 依然报 `ok`，测试形同虚设。改成显式
    /// `Result` + 下面的 oneshot 通道回传，才是真的能让回归让测试变红的写法。
    async fn fake_manager_script(mut socket: WebSocket) -> Result<(), String> {
        socket
            .send(AxumMessage::Binary(
                RelayMessage::Open {
                    stream_id: 1,
                    host: "10.211.255.1".to_string(),
                    port: 1,
                }
                .encode()
                .into(),
            ))
            .await
            .map_err(|e| e.to_string())?;

        loop {
            match socket.recv().await {
                Some(Ok(AxumMessage::Binary(bytes))) => {
                    match RelayMessage::decode(&bytes).map_err(|e| e.to_string())? {
                        RelayMessage::OpenOk { stream_id } => {
                            if stream_id != 1 {
                                return Err(format!(
                                    "runner 应该用假 manager 发的 stream_id 回 ack，实际: {stream_id}"
                                ));
                            }
                            socket
                                .send(AxumMessage::Binary(
                                    RelayMessage::Data {
                                        stream_id: 1,
                                        bytes: b"ping".to_vec(),
                                    }
                                    .encode()
                                    .into(),
                                ))
                                .await
                                .map_err(|e| e.to_string())?;
                        }
                        RelayMessage::Data { stream_id, bytes } => {
                            if stream_id != 1 || bytes != b"ping" {
                                return Err(format!(
                                    "runner 应该把假 manager 发的字节原样转发给本地目标、再把目标的回声传回来，实际 stream_id={stream_id} bytes={bytes:?}"
                                ));
                            }
                            socket
                                .send(AxumMessage::Binary(
                                    RelayMessage::Close { stream_id: 1 }.encode().into(),
                                ))
                                .await
                                .map_err(|e| e.to_string())?;
                            let _ = socket.close().await;
                            return Ok(());
                        }
                        other => return Err(format!("假 manager 不应该收到: {other:?}")),
                    }
                }
                other => return Err(format!("假 manager 期望收到 Binary 帧，实际: {other:?}")),
            }
        }
    }

    /// 起假 manager，返回它的 URL + 一个 oneshot receiver——`GET /v1/runners/:id/tunnel`
    /// 这次唯一一条连接的鉴权检查 + `fake_manager_script` 的最终结果都会通过它传回来，
    /// 调用方 `.await` 这个 receiver 才是真正校验假 manager 那一侧"看到的是不是预期行为"
    /// 的地方，不能只看 `connect_and_serve` 有没有报错（理由见 `fake_manager_script` 的
    /// 文档注释）。
    async fn spawn_fake_manager(
        expected_token: &'static str,
    ) -> (String, tokio::sync::oneshot::Receiver<Result<(), String>>) {
        let (outcome_tx, outcome_rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
        let outcome_tx = Arc::new(Mutex::new(Some(outcome_tx)));

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let listener = TcpListener::from_std(listener).unwrap();
        let app = Router::new().route(
            "/v1/runners/{id}/tunnel",
            get(
                move |axum::extract::Path(id): axum::extract::Path<String>,
                      headers: axum::http::HeaderMap,
                      ws: WebSocketUpgrade| {
                    let outcome_tx = outcome_tx.clone();
                    async move {
                        let precheck: Result<(), String> = (|| {
                            if id != "run_test" {
                                return Err(format!(
                                    "runner 应该把自己的 runner_id 拼进 WS 路径，实际收到: {id}"
                                ));
                            }
                            let auth = headers
                                .get("authorization")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or_default();
                            if auth != format!("Bearer {expected_token}") {
                                return Err(format!(
                                    "runner 应该用 Bearer <runner_token> 做鉴权头，实际: {auth:?}"
                                ));
                            }
                            let expected_wire_version = TUNNEL_WIRE_VERSION.to_string();
                            let wire_version = headers
                                .get(RUNNER_TUNNEL_WIRE_VERSION_HEADER)
                                .and_then(|v| v.to_str().ok());
                            if wire_version != Some(expected_wire_version.as_str()) {
                                return Err(format!(
                                    "runner 应该声明自己的 tunnel wire version，实际: {wire_version:?}"
                                ));
                            }
                            let digest = headers
                                .get(RUNNER_DIGEST_HEADER)
                                .and_then(|v| v.to_str().ok());
                            if digest != Some(CONTROL_PROTOCOL_DIGEST) {
                                return Err(format!(
                                    "tunnel 也必须携带控制面 digest，实际: {digest:?}"
                                ));
                            }
                            let revision = headers
                                .get(RUNNER_REVISION_HEADER)
                                .and_then(|v| v.to_str().ok());
                            if revision != Some(CONTROL_PROTOCOL_REVISION.to_string().as_str()) {
                                return Err(format!(
                                    "tunnel 也必须携带控制面 revision，实际: {revision:?}"
                                ));
                            }
                            Ok(())
                        })();
                        if let Err(err) = precheck {
                            if let Some(tx) = outcome_tx.lock().await.take() {
                                let _ = tx.send(Err(err));
                            }
                            return axum::http::StatusCode::BAD_REQUEST.into_response();
                        }
                        ws.on_upgrade(move |socket| async move {
                            let result = fake_manager_script(socket).await;
                            if let Some(tx) = outcome_tx.lock().await.take() {
                                let _ = tx.send(result);
                            }
                        })
                    }
                },
            ),
        );
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        (format!("http://{addr}"), outcome_rx)
    }

    #[tokio::test]
    async fn connect_and_serve_ignores_manager_supplied_host_port_and_always_dials_its_own_local_target()
     {
        let target_port = spawn_echo_target().await;
        let (manager_url, outcome_rx) = spawn_fake_manager("test-runner-token").await;
        let mut backoff = Backoff::new();

        // 5 秒超时兜底——如果这条测试因为某个环节卡死（比如 runner 真的去拨了假 manager
        // 发来的那个错误地址、永远等不到 ack），不应该让整个测试套件跟着挂住。
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            connect_and_serve(
                &manager_url,
                "run_test",
                "test-runner-token",
                target_port,
                &mut backoff,
                Liveness::PRODUCTION,
            ),
        )
        .await
        .expect("connect_and_serve 不应该超时")
        .expect("假 manager 主动正常关闭后，connect_and_serve 应该干净地返回 Ok");

        // 真正的断言在这里——见 fake_manager_script 文档注释：只看上面 connect_and_serve
        // 返回 Ok 不够，"假 manager 那一侧的期望是否真的被满足"必须显式校验这个结果。
        outcome_rx
            .await
            .expect("假 manager 的结果应该已经送达（不应该在发送前就被 drop）")
            .expect("假 manager 那一侧的期望应该全部满足");
    }

    /// 【reviewer 实测揪出的真实 bug，这是它的回归测试，#72】整条隧道 WS 连接本身断开
    /// （网络抖动、manager 重启）时，`connect_and_serve` 收尾必须清理掉 `StreamRegistry`
    /// 里还挂着的、尚未收到终态的 per-stream 任务——不能任由它们永久卡在 `in_rx.recv()`
    /// 上。验证思路：假 manager 发一次 `Open`（拨到一个真实本地目标）、等 `OpenOk`（证明
    /// runner 主循环这时候正阻塞在 `in_rx.recv()` 上），然后**不发任何 Data/Close，直接
    /// 把 WS 关掉**（模拟连接本身断开）；`connect_and_serve` 应该照常干净返回（既有行为）。
    /// 关键是**之后**：那个本地目标那头 accept 到的连接，必须被 runner 自己关掉——不是
    /// 靠对端 timeout，是 `connect_and_serve` 收尾时主动通知了这个 per-stream 任务退出。
    ///
    /// 【revert-then-confirm-fail】这条测试在 `StreamRegistry::shutdown_all` 修复之前跑
    /// 会失败（`saw_eof == false`，连接从未被关掉，见 commit 历史/#72 报告）——先用这条
    /// 测试实测确认了泄漏真实存在，加了 `shutdown_all` 之后重跑变绿，不是先写代码再编
    /// 一条配合它的测试。
    #[tokio::test]
    async fn connect_and_serve_cleans_up_in_flight_streams_when_the_whole_ws_connection_disconnects()
     {
        use tokio::sync::oneshot;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_port = listener.local_addr().unwrap().port();
        let (eof_tx, eof_rx) = oneshot::channel::<bool>();
        tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            // 有界读：连接如果被 runner 自己关掉，这里会读到 Ok(0)（EOF）；如果 runner
            // 那条 per-stream 任务还卡在等 in_rx、从来没有主动关掉这个连接，这个 read 会
            // 一直挂到测试自己的超时。
            let mut buf = [0u8; 1];
            let result =
                tokio::time::timeout(Duration::from_millis(500), conn.read(&mut buf)).await;
            let _ = eof_tx.send(matches!(result, Ok(Ok(0))));
        });

        let (outcome_tx, mut outcome_rx) = tokio::sync::oneshot::channel::<()>();
        let outcome_tx = Arc::new(Mutex::new(Some(outcome_tx)));
        let listener_mgr = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener_mgr.set_nonblocking(true).unwrap();
        let addr = listener_mgr.local_addr().unwrap();
        let listener_mgr = TcpListener::from_std(listener_mgr).unwrap();
        let app = Router::new().route(
            "/v1/runners/{id}/tunnel",
            get(
                move |_: axum::extract::Path<String>,
                      _: axum::http::HeaderMap,
                      ws: WebSocketUpgrade| {
                    let outcome_tx = outcome_tx.clone();
                    async move {
                        ws.on_upgrade(move |mut socket: WebSocket| async move {
                            // 发一次 Open，等 runner 回 OpenOk（证明它已经真正拨号成功，主循环
                            // 这会儿正阻塞在 in_rx.recv() 上），然后**什么都不再发**，直接把
                            // WS 关掉——模拟整条隧道连接本身断开（不是这次代理请求被放弃）。
                            let _ = socket
                                .send(AxumMessage::Binary(
                                    RelayMessage::Open {
                                        stream_id: 1,
                                        host: "ignored".to_string(),
                                        port: 1,
                                    }
                                    .encode()
                                    .into(),
                                ))
                                .await;
                            while let Some(Ok(AxumMessage::Binary(bytes))) = socket.recv().await {
                                if let Ok(RelayMessage::OpenOk { .. }) =
                                    RelayMessage::decode(&bytes)
                                {
                                    break;
                                }
                            }
                            let _ = socket.close().await;
                            if let Some(tx) = outcome_tx.lock().await.take() {
                                let _ = tx.send(());
                            }
                        })
                    }
                },
            ),
        );
        tokio::spawn(async move { axum::serve(listener_mgr, app).await.ok() });
        let manager_url = format!("http://{addr}");

        let mut backoff = Backoff::new();
        tokio::time::timeout(Duration::from_secs(5), connect_and_serve(&manager_url, "run_test", "test-token", target_port, &mut backoff, Liveness::PRODUCTION))
            .await
            .expect("connect_and_serve 不应该超时")
            .expect("假 manager 主动关闭 WS 后，connect_and_serve 应该干净地返回 Ok（这是既有行为，不是这条测试要验证的重点）");

        outcome_rx
            .try_recv()
            .expect("假 manager 那一侧应该已经跑完");

        let saw_eof = tokio::time::timeout(Duration::from_secs(1), eof_rx)
            .await
            .expect("目标连接的读取任务本身不应该超时（它内部已经有 500ms 的有界读）")
            .expect("目标连接读取任务的结果应该送达");
        assert!(
            saw_eof,
            "整条隧道 WS 断开之后，runner 拨给本地目标的那条连接必须被 runner 自己关掉——否则这条连接和\
             背后卡在 in_rx.recv() 的 per-stream 任务会永久泄漏（#72）"
        );
    }
}
