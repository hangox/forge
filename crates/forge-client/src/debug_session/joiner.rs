//! 协助方：`forge debug info` / `forge debug exec` 的客户端（docs/design/36 §10）。
//!
//! **一条连接只承载一个请求**（§八）。所以这个模块的形态是"连上去 → 握手 → 发一条请求 →
//! 收完 → 关掉"，不是一个长驻会话。
//!
//! # 退出码：本模块最容易被写错的一处
//!
//! `exec` 的退出码是**独立于 `cli::ExitCode` 的约定**（§10），因为它的主要用途是**透传远端
//! 退出码**：
//!
//! | 情况 | 退出码 |
//! |---|---|
//! | 命令正常结束 | **远端退出码原样返回** |
//! | 命令被信号杀死 | 128 + 信号编号（执行器已经算好了，见 `executor::ExecOutcome::exit_code`） |
//! | 超时 | 124（与 `timeout(1)` 一致） |
//! | forge 自身失败（码不对、连不上 manager、会话已结束……） | 125 |
//! | 本地 Ctrl+C | 130 |
//!
//! 🔴 **最容易写错的是"非零退出码被当成 forge 自己的失败"**：远端返回 3 是**成功的一次
//! 诊断**（协助方拿到"命令返回 3"这个事实），不是 forge 失败。把它归成 125 会让协助方
//! 的 AI 以为"这条路走不通"，而它其实拿到了完整答案。⇒ 所以：
//!
//! * 远端退出码**不进任何 `Result`**——它是 [`ExecReport`] 的一个字段；
//! * `Err` **只**代表 forge 自己没跑通（`join_failure_message` 那一族）；
//! * 二者的合流点只有一个函数：[`ExecReport::local_exit_code`]，它被单测覆盖了五个边界。
//!
//! # 升级被拒时只有状态码
//!
//! manager 拒绝 WS 升级时，客户端**拿不到响应体**（`@hono/node-server` 的结构性行为，
//! 见 `manager/src/routes/debug-sessions.ts` 文件头那份实测）。所以 401/409/410/423/429
//! 这五个码与 §7.4 的五个错误码必须**一一对应**——这是那条约束的另一半，见
//! [`join_failure_message`]。

use std::io::Write;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use super::code::PairCode;
use super::crypto::{ConnCrypto, ConnId, Role, derive_verifier, encode_verifier};
use super::frame::{self, ExecRequest, Frame, InfoPayload};
use super::join_store::{self, JoinRecord};
use super::transport::{Incoming, Liveness, LivenessState, UpgradeRejected, Ws, WsSink, WsStream};

/// 握手（连上 → 等到 `ready`）的时限。
///
/// ⚠️ **必须有**：manager 挂了但不关连接、或它把我们排在一个不前进的队列里时，没有这一条
/// 就是**无限等待**——而协助方往往是一个 AI 的自动调用，无限等待意味着它的整个回合卡死。
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// 命令执行之外的宽限：对方执行器有它自己的超时，我们等他回 `Exit` 的时间是
/// "他的超时 + 这点余量"（网络 + 他杀进程组的那 3 秒宽限）。
pub const RESPONSE_GRACE: Duration = Duration::from_secs(30);

/// 本地 Ctrl+C 之后等对端回 `Exit` 的时间（§10"最多等 3 秒"）。
pub const CANCEL_GRACE: Duration = Duration::from_secs(3);

/// `forge debug exec` 的退出码常量（§10）。**独立于 `cli::ExitCode`**。
pub mod exit {
    /// 超时（与 `timeout(1)` 一致）。
    pub const TIMEOUT: i32 = 124;
    /// forge 自身失败（码不对、连不上 manager、会话已结束……）。
    pub const FORGE_FAILURE: i32 = 125;
    /// 本地 Ctrl+C。
    pub const INTERRUPTED: i32 = 130;
}

/// 一次 `exec` 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecReport {
    /// **远端**退出码（正常结束时是进程自己的退出码；被信号杀死是 128+n）。
    pub exit_code: i32,
    pub signal: Option<i32>,
    pub timed_out: bool,
    pub truncated: bool,
    pub duration_ms: u64,
    /// **本地**按了 Ctrl+C（与远端的 `cancelled` 是两件事——后者是"对端把命令停了"，
    /// 在 `Exit` 载荷里根本没有这个字段，见 §8）。
    pub local_interrupt: bool,
}

impl ExecReport {
    /// §10 那张表在**本地**这一侧的落地：把"远端结果 + 本地发生了什么"合成一个退出码。
    ///
    /// 优先级是刻意的：本地中断 > 超时 > 远端退出码。本地中断排第一是因为**用户按了
    /// Ctrl+C 之后，他关心的是"我把它停了"，不是"对方那条命令最后返回了几"**；
    /// 而 130 正是 shell 对 SIGINT 的约定值，脚本据此能区分"我打断的"和"它自己失败的"。
    pub fn local_exit_code(&self) -> i32 {
        if self.local_interrupt {
            return exit::INTERRUPTED;
        }
        if self.timed_out {
            return exit::TIMEOUT;
        }
        self.exit_code
    }
}

/// 协助方连上 manager 需要的三样东西 + 一次请求的内容。
pub struct JoinConfig {
    pub manager_url: String,
    pub code: PairCode,
    /// 已保存的 joinerToken（没有就靠首次绑定时 manager 下发的那个）。
    pub joiner_token: Option<String>,
}

impl JoinConfig {
    /// 从 `--manager` 或本机缓存的记录里凑出配置（§10"`--manager` 只需第一次提供"）。
    ///
    /// **两边的 sid 必须一致**：`--manager` 与缓存记录指向不同的 manager 时，
    /// 缓存的 token 是无效的——而症状会是 409 `DEBUG_SESSION_TAKEN`（"会话被别人用了"），
    /// 一个与真实原因完全无关的提示。这里显式报出来。
    pub fn resolve(code: &PairCode, manager_arg: Option<&str>) -> Result<Self> {
        let sid = code.sid();
        let saved = join_store::load(sid).ok();
        let manager_url = match manager_arg {
            Some(url) => {
                if let Some(record) = &saved
                    && record.manager_url.trim_end_matches('/') != url.trim_end_matches('/')
                {
                    // 换了 manager：缓存的 token 属于原来那台，不能用。
                    return Ok(Self {
                        manager_url: url.to_owned(),
                        code: code.clone(),
                        joiner_token: None,
                    });
                }
                url.to_owned()
            }
            None => match &saved {
                Some(record) => record.manager_url.clone(),
                None => bail!(
                    "这个会话还没有加入记录，第一次使用请带上 --manager <manager 地址>\
                     （成功之后就不用再带了）"
                ),
            },
        };
        Ok(Self {
            manager_url,
            code: code.clone(),
            joiner_token: saved.map(|r| r.joiner_token),
        })
    }
}

/// `forge debug info`：取对方机器的开场信息。
pub async fn info(cfg: JoinConfig) -> Result<InfoPayload> {
    match round_trip(cfg, Request::Info).await? {
        Outcome::Info(info) => Ok(info),
        Outcome::Exec(_) => unreachable!("info 请求不可能收到 exec 结果"),
    }
}

/// `forge debug exec`：在对方机器上跑一条命令。
///
/// 输出**边收边写**（远端 stdout → 本地 stdout、远端 stderr → 本地 stderr，§10）。
pub async fn exec(cfg: JoinConfig, command: String, timeout_seconds: u32) -> Result<ExecReport> {
    match round_trip(
        cfg,
        Request::Exec {
            command,
            timeout_seconds,
        },
    )
    .await?
    {
        Outcome::Exec(report) => Ok(report),
        Outcome::Info(_) => unreachable!("exec 请求不可能收到 info 结果"),
    }
}

enum Request {
    Info,
    Exec {
        command: String,
        timeout_seconds: u32,
    },
}

enum Outcome {
    Info(InfoPayload),
    Exec(ExecReport),
}

/// manager → 协助方的控制帧（§7.2）。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum JoinerControl {
    /// 首次绑定成功，manager 把 joinerToken 发下来（**只在第一次**，§7.2）。
    Bound {
        joiner_token: String,
        /// 令牌的过期时刻（毫秒，与 `Date.now()` 同源）。
        expires_at: i64,
    },
    /// 可以发请求了。
    Ready,
    /// 会话结束了（§六 的七种原因之一）。
    Closed { reason: String },
}

/// 把"升级被拒"的 HTTP 状态码翻成一句**能照着做**的话。
///
/// ⚠️ **只能凭状态码**：`@hono/node-server` 在拒绝升级时把响应体整个丢掉
/// （`manager/src/routes/debug-sessions.ts` 文件头记了那次实测），所以那句带 `code` 的 JSON
/// 客户端根本收不到。⇒ 状态码与 §7.4 的错误码**必须一一对应**，这张表是 manager 侧那张表
/// 的另一半——改任何一边都要同时看另一边。
pub fn join_failure_message(status: u16) -> &'static str {
    match status {
        401 => {
            "配对码不正确。请对照同事发来的那串码逐字核对 —— 注意力集中在 \
             I/L/O/U 上（它们不在字母表里，抄成这几个字母一定是抄错了）"
        }
        409 => {
            "这个求助会话已经被别人使用了。可能是同事那边已经换人接手，\
             或他重新发起了一次求助 —— 请让他把新的求助文本发过来"
        }
        410 => {
            // ⚠️ **这个码一族多因**：会话结束可能是 10 分钟到期、可能是同事已经用完、也可能是
            // **他那台机器的 forge 后台服务停了**（manager 侧 `daemon_stopped`）。而 WS 升级被拒时
            // **响应体已经没有了**，只有状态码过得来（见 `UpgradeRejected`），manager 那五个失败
            // 原因里 `not_found` 也把"结束了"的各种成因合成了一档 ⇒ **在这里分不出来**。
            // 所以这句话必须把两种可能都摆出来，并且给出**分别可执行**的下一步 ——
            // 只说"让同事重新发起"会让 daemon 真停了的那种情况白跑一轮。
            // （想真正区分要改通道：响应头带结束原因。那是另一件事。）
            "这次求助已经结束了：可能是配对码过了 10 分钟有效期，也可能是 \
             同事那台机器的 forge 后台服务停了（他那边 `forge daemon status` 一眼能看出来）。\
             请让他先确认这一步，再重新发起求助"
        }
        423 => {
            "配对码被多次输错，这个会话已被锁定。请让同事重新发起求助，\
             并确认那串码没有外泄给其他人"
        }
        429 => "操作太频繁，或对方机器上同时运行的命令已经排满。稍等一会儿再试",
        _ => "manager 拒绝了这次连接",
    }
}

/// 连上 → 握手 → 发请求 → 收完。
async fn round_trip(cfg: JoinConfig, request: Request) -> Result<Outcome> {
    let sid = cfg.code.sid().to_owned();
    // connId **每条连接现场生成**（§5.2）。它与派生出的密钥一起决定"这条连接独有的 nonce
    // 序列"——复用它就等于让两条连接共用密钥，见 `host.rs` 模块头。
    let conn_id = ConnId::generate();
    let verifier = derive_verifier(cfg.code.key(), &sid);
    let path = format!("/v1/debug/sessions/{sid}/join");
    let url = super::transport::to_ws_url(&cfg.manager_url, &path)?;

    // verifier / connId / joinerToken 都放**请求头，不放 URL**（§5.2："避免进 nginx 访问日志"）。
    let mut headers = vec![
        // ⚠️ **`encode_verifier`（base64url），不是 hex**——见它的文档注释：
        // 发 hex 会被 manager 在升级之前拒成 401，而客户端拿不到响应体。
        ("x-forge-debug-verifier".to_owned(), encode_verifier(&verifier)),
        ("x-forge-debug-conn".to_owned(), conn_id.to_hex()),
    ];
    if let Some(token) = &cfg.joiner_token {
        headers.push(("x-forge-debug-joiner".to_owned(), token.clone()));
    }

    let ws = match Ws::connect(&url, &headers).await {
        Ok(ws) => ws,
        Err(err) => {
            // 升级被拒：只有状态码可用（见 `join_failure_message` 的注释）。
            if let Some(rejected) = err.downcast_ref::<UpgradeRejected>() {
                bail!("{}", join_failure_message(rejected.status));
            }
            // ⚠️ **这里【不要】再加 `连接 {url} 失败` 的 context**：`Ws::connect` 内部已经加过
            // 一次（`transport.rs` 的 `Err(err)` 分支），再加一层会让同一条失败在 `{err:#}`
            // 里打两遍 —— 用户看到两行同样的原因，会去找那个并不存在的"第二层失败"。
            // 守卫：`tests/debug_session_e2e.rs` 里那条 `连不上时原因只说一遍` 断言这段链里
            // "连接"恰好出现一次，谁把这一层加回来谁红。
            return Err(err);
        }
    };
    let (mut sink, mut stream) = ws.split();
    let mut liveness = LivenessState::new(Liveness::default());

    // ── 握手：等 `ready`，顺手接下可能下发的 joinerToken ──
    let mut issued_token: Option<String> = None;
    let ready = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        loop {
            // `Incoming::Keepalive` 也要算"有入站帧"——否则一条空闲的健康连接会被判死。
            let Some(msg) = stream.next_message().await? else {
                bail!("连接在握手完成之前就被关掉了");
            };
            liveness.note_rx();
            match msg {
                Incoming::Keepalive => continue,
                Incoming::Closed(detail) => bail!("连接在握手完成之前被关闭：{detail}"),
                Incoming::Binary(_) => {
                    // 握手期间不该有数据帧：我们还没发请求。忽略（记一条也不必——这是
                    // 一条短连接，多一行日志只会在排障时多一个噪音源）。
                    continue;
                }
                Incoming::Text(text) => {
                    let control: JoinerControl = serde_json::from_str(&text).with_context(|| {
                        format!("manager 发来一条看不懂的控制帧：{text}")
                    })?;
                    match control {
                        JoinerControl::Bound {
                            joiner_token,
                            expires_at: _,
                        } => issued_token = Some(joiner_token),
                        JoinerControl::Ready => return Ok(()),
                        JoinerControl::Closed { reason } => {
                            bail!("这次求助已经结束（{reason}）。请让同事重新发起求助")
                        }
                    }
                }
            }
        }
    })
    .await
    .context("连上 manager 之后迟迟没有等到可以发请求的通知（30 秒）")?;
    ready?;

    // **先存令牌再发请求**：令牌只在首次下发一次，而"收到了却没存下来"的后果是
    // 下一次连接被当成别人（409 taken）。存盘失败**不阻断本次请求**（它已经不需要令牌了），
    // 但要提醒——否则用户会在下一次命令上撞到一个与本次无关的 409。
    let mut store_notice = None;
    if let Some(token) = &issued_token {
        let record = JoinRecord {
            sid: sid.clone(),
            manager_url: cfg.manager_url.clone(),
            joiner_token: token.clone(),
        };
        match join_store::save(&record) {
            Ok(path) => eprintln!("[forge debug] 已保存加入记录：{}", path.display()),
            Err(err) => store_notice = Some(format!("{err:#}")),
        }
    }

    // ── 发请求 ──
    // 加密器与求助方那一侧**用同一组参数现场构造**（同一个 sid、同一个 connId、同一把密钥），
    // 所以两边派生出同一对密钥、同一段 AAD。
    let mut crypto = ConnCrypto::new(Role::Joiner, cfg.code.key(), &sid, &conn_id);
    let request_frame = match &request {
        Request::Info => Frame::InfoRequest,
        Request::Exec {
            command,
            timeout_seconds,
        } => Frame::ExecRequest(ExecRequest {
            command: command.clone(),
            timeout_seconds: *timeout_seconds,
        }),
    };
    send_frame(&mut sink, &mut crypto, request_frame).await?;

    if let Some(err) = store_notice {
        eprintln!("⚠️ 加入记录没能保存（本次请求不受影响）：{err}");
    }

    // ── 收结果 ──
    collect(&mut sink, &mut stream, &mut crypto, &mut liveness, request).await
}

/// 把一条明文帧加密发出去（协助方侧没有 connId 前缀，§7.3）。
async fn send_frame(sink: &mut WsSink, crypto: &mut ConnCrypto, frame: Frame) -> Result<()> {
    let plaintext = frame
        .encode()
        .map_err(|e| anyhow::anyhow!("编码帧失败: {e}"))?;
    let (counter, ciphertext) = crypto
        .send()
        .seal(&plaintext)
        .map_err(|e| anyhow::anyhow!("加密帧失败: {e}"))?;
    sink.send_binary(&frame::encode_joiner_frame(counter, &ciphertext))
        .await
}

/// 收完这次请求的结果。
async fn collect(
    sink: &mut WsSink,
    stream: &mut WsStream,
    crypto: &mut ConnCrypto,
    liveness: &mut LivenessState,
    request: Request,
) -> Result<Outcome> {
    // 等 `Exit` 的整体时限：远端自己的超时 + 一点网络与收尾余量。
    // ⚠️ 它**必须**比对端的超时长——短了会在对方还在跑的时候报"对方没回应"，
    // 而那会诱导协助方重试一条其实正在执行的命令。
    let deadline = match &request {
        Request::Info => HANDSHAKE_TIMEOUT,
        Request::Exec {
            timeout_seconds, ..
        } => Duration::from_secs((*timeout_seconds).max(1) as u64) + RESPONSE_GRACE,
    };

    let mut exec = ExecReport {
        exit_code: exit::FORGE_FAILURE,
        signal: None,
        timed_out: false,
        truncated: false,
        duration_ms: 0,
        local_interrupt: false,
    };
    let mut info: Option<InfoPayload> = None;
    // 远端报的错（`0x1F Error`）原文——收到它时我们要把它**原样**带出去，不能换成
    // 一句自造的文案：那句话是对方机器上产生的（"并发已满"等），转述会丢信息。
    let mut remote_error: Option<String> = None;

    // 闭包返回 `bool`：**`true` = 本地按了 Ctrl+C**。
    //
    // ⚠️ 这里刻意**不**用 `Option`（`None` 同时表示"正常收尾"和"本地中断"）——那两种情况的
    // 下一步动作完全不同（一个去读结果、一个去发 Cancel 并按 130 退出），而它们的区分方式
    // 恰好是"有没有按 Ctrl+C"这一个二元事实。用一个能表达两种含义的返回值，两种失败会
    // 长得一样（本仓库记过的那一族）。
    let outcome = tokio::time::timeout(deadline, async {
        loop {
            // Ctrl+C 与"收下一帧"同时等。**只在 exec 上装**：`info` 是一次读操作，
            // 它短到不值得让用户去想"打断了会怎样"，而多一个分支就多一处要维护的语义。
            let next = if matches!(request, Request::Exec { .. }) {
                tokio::select! {
                    msg = stream.next_message() => msg,
                    _ = tokio::signal::ctrl_c() => return Ok(true),
                }
            } else {
                stream.next_message().await
            };

            let Some(msg) = next? else {
                bail!("manager 关闭了连接，而对方还没给出结果");
            };
            liveness.note_rx();
            match msg {
                Incoming::Keepalive => continue,
                Incoming::Closed(detail) => {
                    bail!("连接被 manager 关闭：{detail}");
                }
                Incoming::Text(text) => {
                    if let Ok(JoinerControl::Closed { reason }) =
                        serde_json::from_str::<JoinerControl>(&text)
                    {
                        bail!("这次求助已经结束（{reason}）");
                    }
                    // 其余文本帧不认识就忽略（同 `host` 那一侧的理由）。
                    continue;
                }
                Incoming::Binary(bytes) => {
                    let (counter, ciphertext) = frame::decode_joiner_frame(&bytes)
                        .map_err(|e| anyhow::anyhow!("数据帧解不出头部：{e}"))?;
                    // 对协助方来说解密失败**只能报错退出**：它没有第二把密钥可试，
                    // 也修不了对方那侧的状态。原文要带上——它是"我们俩的密钥不一致"
                    // 这个事实的唯一现场证据。
                    let plaintext = crypto
                        .recv()
                        .open(counter, ciphertext)
                        .map_err(|e| anyhow::anyhow!("帧校验失败（与对方派的密钥不一致？）：{e}"))?;
                    match Frame::decode(&plaintext)
                        .map_err(|e| anyhow::anyhow!("明文帧解不开：{e}"))?
                    {
                        // 🔴 **`Info` 就是这条连接的终帧，必须在这里返回**（§八：一条协助方
                        // 连接只承载一个请求）。
                        //
                        // 早先的写法只把 payload 记下来、继续循环——于是"开场信息已经收到"
                        // 这件事要等到外层 `timeout(deadline)` 触发才被发现，而那条路径是
                        // `bail!`。结果是 `forge debug info` **必然**报"对方在预期时间内没有
                        // 回应"并白等 30 秒（信息明明早就到手了），现象与"对方压根没回"
                        // 完全同形——L2 端到端第一次跑就撞在这里。
                        Frame::Info(payload) => {
                            if !matches!(request, Request::Info) {
                                bail!(
                                    "收到开场信息，但这次请求的不是它 —— 一条连接只承载一个请求"
                                );
                            }
                            info = Some(*payload);
                            return Ok(false);
                        }
                        Frame::Stdout(bytes) => write_stream(&bytes, false)?,
                        Frame::Stderr(bytes) => write_stream(&bytes, true)?,
                        Frame::Exit(payload) => {
                            exec.exit_code = payload.exit_code;
                            exec.signal = payload.signal;
                            exec.timed_out = payload.timed_out;
                            exec.truncated = payload.truncated;
                            exec.duration_ms = payload.duration_ms;
                            return Ok(false);
                        }
                        Frame::Error(payload) => {
                            remote_error = Some(payload.message);
                            return Ok(false);
                        }
                        other => {
                            bail!("收到不该由求助方发出的帧：{other:?}");
                        }
                    }
                }
            }
        }
    })
    .await;

    let interrupted = match outcome {
        Ok(inner) => inner?,
        Err(_) => bail!("对方在预期时间内没有回应（等待 {deadline:?}）"),
    };

    if interrupted {
        // 本地 Ctrl+C：发 Cancel、最多等 CANCEL_GRACE，然后按 130 退出（§10）。
        // ⚠️ **即使 Cancel 发不出去也照样退 130**：用户按了 Ctrl+C，他等的是"停下来"，
        // 而不是"我确认对端收到了"。把它变成 125 会让脚本以为这是 forge 的故障。
        let _ = send_frame(sink, crypto, Frame::Cancel).await;
        let _ = tokio::time::timeout(CANCEL_GRACE, stream.next_message()).await;
        exec.local_interrupt = true;
        return Ok(Outcome::Exec(exec));
    }

    if let Some(message) = remote_error {
        bail!("对方机器拒绝了这条命令：{message}");
    }
    if let Some(info) = info {
        return Ok(Outcome::Info(info));
    }
    if matches!(request, Request::Info) {
        bail!("对方没有返回开场信息就结束了这条连接");
    }
    if exec.truncated {
        // 只提示，不改退出码 —— §10 那张表里没有"截断"这一档，截断的命令退出码仍然有效。
        eprintln!("[forge debug] 输出超过 1 MiB，已截断");
    }
    Ok(Outcome::Exec(exec))
}

/// 把远端输出写进本地对应的流，并**立刻 flush**。
///
/// ⚠️ **这里用的是阻塞写**（`std::io::Write`），在一个 async 函数里。刻意如此：这是 CLI，
/// 输出最终必然落到终端或管道上；把它包成 `tokio::io::stdout()` 只是把同一个阻塞系统调用
/// 挪到另一个地方，而 flush 的时机反而更难看清。**不必 flush 的话，协助方的 AI 会看到
/// "命令跑完了但输出是空的"**——那正是最难查的一类（§9.1 模块头记过同形状的一句话）。
fn write_stream(bytes: &[u8], is_stderr: bool) -> Result<()> {
    if is_stderr {
        let mut out = std::io::stderr().lock();
        out.write_all(bytes).context("写 stderr 失败")?;
        out.flush().context("flush stderr 失败")
    } else {
        let mut out = std::io::stdout().lock();
        out.write_all(bytes).context("写 stdout 失败")?;
        out.flush().context("flush stdout 失败")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 🔴 §10 那张表的**本地合流点**。五个边界各钉一条。
    ///
    /// mutation 自检：把 `local_exit_code` 改成恒返回 `self.exit_code`，`超时` 与
    /// `本地中断` 两条红；改成恒返回 `exit::FORGE_FAILURE`，五条全红。
    #[test]
    fn 退出码按第十节的那张表() {
        let base = ExecReport {
            exit_code: 0,
            signal: None,
            timed_out: false,
            truncated: false,
            duration_ms: 1,
            local_interrupt: false,
        };

        // ① 远端 0 → 0
        assert_eq!(base.local_exit_code(), 0);
        // ② **远端非零原样透传**——这一条是整张表最容易被写错的那个（把 3 当成 forge 失败）
        assert_eq!(
            ExecReport { exit_code: 3, ..base.clone() }.local_exit_code(),
            3,
            "远端退出码必须原样返回，不能因为非零就被归成 125"
        );
        // ③ 信号：执行器已经算成 128+n，这里不该再动它
        assert_eq!(
            ExecReport { exit_code: 137, signal: Some(9), ..base.clone() }.local_exit_code(),
            137
        );
        // ④ 超时 → 124（**覆盖远端那个 143**：远端被我们 TERM 掉了，它报的是信号退出码，
        //    但协助方要的是"超时"这个结论）
        assert_eq!(
            ExecReport {
                exit_code: 143,
                signal: Some(15),
                timed_out: true,
                ..base.clone()
            }
            .local_exit_code(),
            exit::TIMEOUT
        );
        // ⑤ 本地中断 → 130，且**优先级高于超时与远端码**
        assert_eq!(
            ExecReport { exit_code: 0, local_interrupt: true, ..base.clone() }.local_exit_code(),
            exit::INTERRUPTED
        );
        assert_eq!(
            ExecReport {
                exit_code: 143,
                timed_out: true,
                local_interrupt: true,
                ..base.clone()
            }
            .local_exit_code(),
            exit::INTERRUPTED,
            "本地中断与超时撞在一起时，用户关心的是「我打断了它」"
        );
        // 125 是 forge 自身失败，**不该**由这个函数产出（它只合流远端结果与本地中断）
        for report in [
            base.clone(),
            ExecReport { exit_code: 3, ..base.clone() },
            ExecReport { timed_out: true, ..base.clone() },
            ExecReport { local_interrupt: true, ..base.clone() },
        ] {
            assert_ne!(
                report.local_exit_code(),
                exit::FORGE_FAILURE,
                "125 只留给 forge 自己没跑通，{report:?} 不该产出它"
            );
        }
    }

    /// 🔴 五个状态码各给一句**不同**的话，且都得告诉用户下一步做什么。
    ///
    /// mutation 自检：把 `join_failure_message` 改成 `|_| "连接失败"`，这条红——
    /// 而一个只断言"返回非空"的写法**拦不住**那个实现（§㊸：更笨的实现也能通过）。
    #[test]
    fn 升级被拒的五个状态码各有一句能照着做的话() {
        let codes = [401u16, 409, 410, 423, 429];
        let msgs: Vec<&str> = codes.iter().map(|c| join_failure_message(*c)).collect();
        for (i, msg) in msgs.iter().enumerate() {
            assert!(!msg.is_empty(), "状态码 {} 没有文案", codes[i]);
        }
        for i in 0..msgs.len() {
            for j in (i + 1)..msgs.len() {
                assert_ne!(
                    msgs[i], msgs[j],
                    "状态码 {} 与 {} 给了同一句话 —— 用户据此分不出发生了什么",
                    codes[i], codes[j]
                );
            }
        }
        // 每句话都要点出"下一步做什么"（重新发起 / 核对码 / 稍等）
        assert!(msgs[0].contains("核对"), "401 要让人去核对那串码：{}", msgs[0]);
        assert!(msgs[2].contains("重新发起"), "410 要让人重新发起：{}", msgs[2]);
        assert!(msgs[3].contains("重新发起"), "423 要让人重新发起：{}", msgs[3]);
        assert!(msgs[4].contains("稍等"), "429 要让人等一下：{}", msgs[4]);
        // 未知状态码仍然要有话说（不是空串），且**不能**冒充上面任何一个
        let unknown = join_failure_message(500);
        assert!(!unknown.is_empty());
        assert!(!msgs.contains(&unknown), "未知状态码的兜底文案与某个已知码重合了");
    }

    /// 控制帧字段名与 manager 发出的一致（camelCase 字段 + snake_case tag）。
    ///
    /// 【已核实：`manager/src/lib/debug-session-registry.ts:455-460` 发的是
    /// `{type:'bound', joinerToken, expiresAt}` 与 `{type:'ready'}`】。
    #[test]
    fn 控制帧按_manager_发出的形态解析() {
        let bound: JoinerControl =
            serde_json::from_str(r#"{"type":"bound","joinerToken":"tok_x","expiresAt":123}"#)
                .expect("bound 解析失败");
        assert_eq!(
            bound,
            JoinerControl::Bound {
                joiner_token: "tok_x".to_owned(),
                expires_at: 123
            }
        );
        assert_eq!(
            serde_json::from_str::<JoinerControl>(r#"{"type":"ready"}"#).expect("ready 解析失败"),
            JoinerControl::Ready
        );
        assert_eq!(
            serde_json::from_str::<JoinerControl>(r#"{"type":"closed","reason":"host_ended"}"#)
                .expect("closed 解析失败"),
            JoinerControl::Closed {
                reason: "host_ended".to_owned()
            }
        );
    }

    /// 🔴 **verifier 进请求头时的形态是 base64url 的 43 个字符，不是 hex 的 64 个**。
    ///
    /// ⚠️ **这条测试原来断言的是 hex 64 字符，而且它一直是绿的**——一份把错误契约冻起来的
    /// 测试，比没有测试更糟：它让下一个人以为这个编码已经"被覆盖过了"。
    /// 能潜伏是因为**没有任何东西跨端核对过它**：L2 的假中继不校验请求头，manager 只在真的
    /// 收到连接时才按 `/^[A-Za-z0-9_-]{43}$/` 拒（`manager/schema/api.ts` 的
    /// `debugJoinVerifier`）。编码的唯一定义点在 [`encode_verifier`]（crypto.rs），
    /// 这里只测"它接上请求头之后是什么形态"。
    #[test]
    fn verifier_的请求头形态是_base64url_的_43_个字符() {
        let code = PairCode::parse("7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB").expect("测试码");
        let wire = encode_verifier(&derive_verifier(code.key(), code.sid()));
        assert_eq!(wire.len(), 43, "实际 {wire}");
        assert!(
            wire.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "含 base64url 字母表之外的字符：{wire}"
        );
        assert!(!wire.contains('='), "base64url 不带 padding：{wire}");
    }
}
