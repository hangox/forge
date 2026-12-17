//! daemon 侧的会话管理器：**一台机器同一时刻只有一个求助会话**（§9.2/§9.3）。
//!
//! # 它替谁管什么
//!
//! `HostSession` 是**会话本身**（连接表、执行器、审计、加解密），它跑起来是 `run(self, ws)`
//! ——把 `self` 移进那个循环。所以"谁持有这次会话、怎么回答网页/CLI 的问题、什么时候算结束"
//! 必须由外面的一层负责，这一层就是本模块。三个入口共用它：
//!
//! | 入口 | 走法 |
//! |---|---|
//! | CLI `forge debug connect` | IPC `DebugSessionStart` / `DebugSessionStatus` / `DebugSessionEnd` |
//! | 观察台网页 | 同进程直接调（`ui::router` 的四个端点） |
//! | daemon 退出 | `end_all(DaemonStopped)`（§六 `daemon_stopped`） |
//!
//! # 为什么"结束之后还要留着"
//!
//! §六 的第三档状态是**已结束**，§9.4 要求界面显示"已结束 · 原因"以及这次会话的命令列表。
//! 所以 `current` 在会话结束之后**不清空**——它换成终态快照继续待在那里，直到下一次
//! `start()` 把它换掉。清空的话，用户点完"结束求助"会看到界面**整块消失**（而不是
//! "已结束 · 你结束了这次求助"），刷新页面更是彻底查不到刚才发生了什么。
//!
//! # 事件：缓冲 + 广播，两个消费者各取所需
//!
//! `HostSession` 的事件通道是 `broadcast`——**只给订阅之后的事件**。而两个消费者都需要
//! "我错过的那部分"：CLI 按 `sinceSeq` 拉增量、网页刷新后按 `Last-Event-ID` 续传。
//! 所以这里订阅一次、**两头都存**：一个 `Vec` 缓冲（补历史）+ 一个自己的 `broadcast`
//! （推实时）。缓冲有上限，滚过头时明确告诉调用方"改用 `session.commands` 重建"
//! （`DebugSessionStatusView.gap`），而不是让它以为自己拿到的增量是完整的。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use forge_proto::generated::create_debug_session_request::CreateDebugSessionRequest;
use forge_proto::generated::create_debug_session_response::CreateDebugSessionResponse;
use serde::Serialize;
use tokio::sync::{Mutex, Notify, broadcast};

use super::audit::AuditLog;
use super::code::{PairCode, generate_secret_key, generate_sid};
use super::crypto::{derive_verifier, encode_verifier};
use super::frame::InfoPayload;
use super::host::{EndReason, HostSession, SessionConfig, SessionEvent, SessionHandle, SessionSnapshot};
use super::text;
use super::transport::{Ws, to_ws_url};
use crate::api::ManagerClient;
use crate::config::ProjectConfig;

/// 时长下限（§六：5 分钟）。
pub const MIN_TTL_SECONDS: u64 = 5 * 60;
/// 时长上限（§六：24 小时）。
pub const MAX_TTL_SECONDS: u64 = 24 * 60 * 60;
/// 默认时长（§六：1 小时）。
pub const DEFAULT_TTL_SECONDS: u64 = 60 * 60;

/// 事件缓冲的条数上限。
///
/// 一场会话能产生多少事件由**协助方**决定（它每敲一条命令就是两条），所以理论上没有上界；
/// 但一场会话最多活 24 小时，而 16384 条足够装下一个人 24 小时里敲的每一条命令。
/// 真的滚过头时不丢信息——`gap` 会让调用方改用 `session.commands`（那份是全量）。
const MAX_BUFFERED_EVENTS: usize = 16_384;

/// 交给上层的一份完整视图（IPC 与 HTTP 共用；字段名与线上 JSON 一致，camelCase）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DebugSessionView {
    /// `HostSession` 的对外快照（状态、码、命令列表、`seq`……）。
    pub session: SessionSnapshot,
    /// §9.6 的求助文本（整段，含 manager 地址）。**由 Rust 侧生成**：网页与 CLI 共用同一份
    /// （前端不要再写一遍模板，见 `text.rs` 文件头）。
    pub help_text: String,
    /// §9.6 的两句风险提示。
    pub risk_lines: Vec<String>,
    /// `ttlSeconds` 的人话形态（"1 小时"）——**取整规则只在 `text::human_ttl` 一处**。
    pub ttl_text: String,
    /// 结束原因对应的那句人话（§六那张表的右列，`text::end_reason_sentence`）。
    /// 会话还在跑时是 `None`。
    ///
    /// 🔴 **由服务端给整句，前端不要自己按 `endReason` 分支**：七种原因各一句是**产品文案**，
    /// 而它必须与 CLI 横幅里那句一模一样（终端里看到的和网页上看到的是同一个事实）。
    /// 前端再写一遍七分支 = 同一份文案两个真相源，而漂移的表现是"两边说的话不一样"。
    pub end_reason_text: Option<String>,
}

/// `DebugSessionStatus` 的响应体。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DebugSessionStatusView {
    /// **会话代号**——每次 `start()` 成功 +1（daemon 启动时是 0 = 还没有过会话）。
    ///
    /// 🔴 它存在的唯一理由是 **`seq` 是会话内的序号，会归零**：一场会话结束后又发起第二场，
    /// 新会话的事件又是从 1 开始。一个一直在轮询的消费者（CLI、网页 SSE）握着上一场的
    /// `sinceSeq`（比如 57），新会话的前 57 条事件就会被它**静默跳掉**——现象是"我明明
    /// 一直在看着，界面却不更新"。有代号之后，"我错了哪一场"变成一个可判定的事实。
    pub generation: u64,
    /// 这台机器从没发起过求助（或 daemon 重启过）时是 `None`。
    pub view: Option<DebugSessionView>,
    /// `sinceSeq` 之后的事件（按 seq 升序）。
    pub events: Vec<SessionEvent>,
    /// 请求的 `sinceSeq` 比缓冲区保留的还早 ⇒ `events` **不是**完整增量。
    /// 调用方应当改用 `view.session.commands` 重建列表（那不是"信息丢了"，是"换个来源"）。
    pub gap: bool,
}

/// manager 拒了这次创建时，交给用户/界面/CLI 的那句话。
///
/// 拆成纯函数只为一件事：**404 那一档单独测得到**（它需要一个会说 404 的假 manager 才能
/// 走完整条 `start()`，而那不值得为它建一个 mock；下面那条单测直接喂 `Rejected`）。
///
/// 🔴 **404 必须给一句能照着做的话**（§十五.8）：`manager/src/routes/debug-sessions.ts`
/// 是这一版新加的，老 manager 上这个路径**根本不存在** ⇒ 404、而且响应体是空的
/// （`Rejected.message` 落成空串）。原样带出去是一句 `HTTP 404 ?`，用户完全看不出下一步
/// 该做什么——而这恰好是这条链路上**最可能发生的一次失败**（CLI 先发、manager 后上，
/// 发布顺序要求的是反过来）。其余 4xx 是 manager 的确定判断（限流 429、并发上限、
/// 时长越界……），原样带出来：用户据此才知道下一步是"等一会儿"还是"改时长"。
fn start_rejected_text(rejected: &crate::api::Rejected) -> String {
    if rejected.http_status == Some(404) {
        // ⚠️ 只说"多半是旧版本"，不说"就是旧版本"：反代配错路径也会给 404，而这一层
        // 分辨不了。判据（用户能自己确认的那一步）：这台 manager 上还有没有别的老接口。
        format!(
            "manager 上没有 /v1/debug/sessions（HTTP 404）——它多半是旧版本，暂不支持远程求助；             请维护者先升级 manager、再升级 CLI（发布顺序是反过来的）。原始响应：{rejected}"
        )
    } else {
        format!("manager 拒绝了这次求助：{rejected}")
    }
}

/// 一次创建尝试要发出去的请求体。
///
/// 🔴 **`sid` 与 `join_verifier` 必须来自同一个 `code`**，这就是这个函数存在的全部理由：
/// verifier 是 `derive_key(ctx, 密钥 ‖ sid)`，换 sid 时**必须重新派生**。写成一个函数之后，
/// "两样一起换"是**唯一能写出这句话的地方**（`create_with_sid_retry` 里的换 sid 只换
/// `PairCode`，verifier 没有第二次机会被单独赋值）。单测 `换_sid_时必须重新派生_verifier`
/// 钉着它：拿旧 verifier 拼新 sid 会让那条用例红。
///
/// 三个字符串字段在生成的类型里都是**带校验的 newtype**（`FromStr` 里跑的就是 manager 那条
/// zod 正则/长度）⇒ 这里用 `parse()` 构造：形态不对**在发请求之前**就红，而不是等一个 400。
/// 尤其是 `join_verifier`——当初发 hex 时，这里会当场报错，不会到线上变成一句看不懂的
/// "配对码不正确"（`crypto::encode_verifier` 记了那次）。
fn create_request(
    code: &PairCode,
    ttl_seconds: u64,
    host_label: &str,
) -> Result<CreateDebugSessionRequest> {
    let sid = code.sid();
    let verifier = encode_verifier(&derive_verifier(code.key(), sid));
    Ok(CreateDebugSessionRequest {
        sid: sid
            .parse()
            .context("本机生成的 sid 不满足 manager 的约束（6 位 Crockford Base32）")?,
        ttl_seconds,
        join_verifier: verifier
            .parse()
            .context("verifier 的形态不合法（应当是 base64url 的 43 字符）")?,
        host_label: host_label
            .to_owned()
            .parse()
            .context("hostname 不满足 manager 的约束（1–64 字符）")?,
        client_version: env!("FORGE_VERSION")
            .parse()
            .context("客户端版本号不满足 manager 的约束（1–64 字符）")?,
    })
}

/// manager 拒掉"sid 已经用过了"时用的码（`manager/schema/errors.ts`，409）。
///
/// ⚠️ **不能拿 HTTP 409 当判据**：同一个 409 上还挂着 `DEBUG_SESSION_TAKEN`
///（"这次求助被别人接手了"），那个码换 sid 重发一万次也不会成功，而且它会盖住真正该做的
/// 事（去问一句）。两者的用户动作相反，协议侧因此特意分成两个码。
const DEBUG_SESSION_ID_TAKEN: &str = "DEBUG_SESSION_ID_TAKEN";

/// sid 撞车时最多换几次。见 `create_with_sid_retry` 的注释（空间 2^30，8 次远超现实场景）。
const MAX_SID_ATTEMPTS: usize = 8;

/// 建会话：**sid 撞车（`DEBUG_SESSION_ID_TAKEN`）时换一个 sid 重发**。
///
/// §5.1 订正之后 **sid 由本机生成**（verifier 就派生自它，两者必须在同一个请求里一起到），
/// 于是它有可能撞上库里已用过的 sid。那个码的含义就是"**换一个 sid 重发**"：一个本地就能
/// 做完的动作，而且**重试的是不同的输入**——所以它与 `ERROR_RETRYABLE` 那套"原样重发的
/// 退避重试"是两回事（`exit_codes.rs` 把该码归 `Usage(2)`，正是这个理由）。
///
/// 空间 32^6 = 2^30 ≈ 10.7 亿；已存在 N 行时单次撞车概率约 N/2^30（N=10⁶ 时约千分之一）。
/// 给 8 次机会已远超任何现实场景——连着 8 次都撞上说明有人在往那张表里灌数据，那时把
/// manager 那句话原样抛给用户看，比继续闷头重试有用。
///
/// `create` 收一个**闭包**而不是 `&ManagerClient`：这样"重试逻辑"与"怎么发这一次请求"
/// 分开，单测可以拿一个假闭包把整条循环（含换 sid、重新派生 verifier）真的跑一遍，
/// 不必起 HTTP/WS。
async fn create_with_sid_retry<F, Fut>(
    mut code: PairCode,
    ttl_seconds: u64,
    host_label: &str,
    mut create: F,
) -> Result<(PairCode, CreateDebugSessionResponse)>
where
    F: FnMut(CreateDebugSessionRequest) -> Fut,
    Fut: std::future::Future<Output = Result<Result<CreateDebugSessionResponse, crate::api::Rejected>>>,
{
    for attempt in 1..=MAX_SID_ATTEMPTS {
        let request = create_request(&code, ttl_seconds, host_label)?;
        match create(request).await? {
            Ok(created) => return Ok((code, created)),
            Err(rejected) => {
                if rejected.code.as_deref() == Some(DEBUG_SESSION_ID_TAKEN) && attempt < MAX_SID_ATTEMPTS
                {
                    // 换一个 sid 再试。密钥**不换**：它和 sid 是两件独立的事，换密钥会让
                    // "同一场求助"的密钥来源变得不可追溯（审计日志按 sid 索引）。
                    code = PairCode::new(&generate_sid(), code.key().clone())?;
                    tracing::warn!(
                        attempt,
                        "sid 撞上了 manager 上已有的会话（DEBUG_SESSION_ID_TAKEN）——换一个重试"
                    );
                    continue;
                }
                // 认不出的码（比如旧 manager 回的 400、或那个"被别人接手了"的
                // DEBUG_SESSION_TAKEN）一律**照原样抛**，不进重试。
                return Err(anyhow::anyhow!("{}", start_rejected_text(&rejected)));
            }
        }
    }
    unreachable!("循环只会在 return 时退出")
}

/// `start()` 的两种结果。
#[derive(Debug, Clone)]
pub enum StartOutcome {
    Started(DebugSessionView),
    /// 已经有一个**还在跑**的会话（§9.3：网页端要回 409，CLI 则直接接上）。
    AlreadyRunning(DebugSessionView),
}

/// 一台机器一个：daemon 启动时建好，IPC 与 UI 共用同一个。
pub struct DebugSessions {
    inner: Mutex<Inner>,
    /// 实时事件（网页 SSE）。**在构造时就建好**——`subscribe()` 会在会话开始之前就被调用
    ///（页面开着、会话还没发起），那时没有发送端可订阅会是个很难查的空指针式故障。
    events: broadcast::Sender<SessionEvent>,
    /// 有新事件/状态变化时被唤醒（SSE 的等待者用它，不用轮询）。
    notify: Arc<Notify>,
    daemon_pid: u32,
    daemon_started_at_ms: i64,
}

struct Inner {
    current: Option<Current>,
    buffer: Vec<SessionEvent>,
    /// 会话代号（见 `DebugSessionStatusView.generation`）。
    generation: u64,
}

struct Current {
    handle: SessionHandle,
    /// 会话创建那一刻算好的求助文本。**存在这里而不是每次现算**：`manager_url` 与
    /// `host_label` 都是当时那一刻的值，而 `PairCode` 在 `HostSession` 里（拿不到）。
    help_text: String,
}

impl Current {
    /// 会话在跑吗。判据是**快照里的 phase**（不是"有没有 current"——结束之后 current 还在）。
    fn running(&self) -> bool {
        self.handle
            .snapshot()
            .map(|s| s.phase != super::host::SessionPhase::Ended)
            .unwrap_or(true)
    }

    /// 视图。`handle.snapshot()` 为 `None` 只可能发生在"构造完还没发布"那一瞬——
    /// 而 `HostSession::new` 结束时会发布一次（`host.rs` 的 `touch`），所以我们持有它时
    /// 一定有值。真的没有时退回一个"已结束"的最小快照而不是 panic：视图是给人看的，
    /// 让界面挂掉比少显示一场会话更糟。
    fn view(&self) -> DebugSessionView {
        let session = self.handle.snapshot().unwrap_or_else(|| SessionSnapshot {
            sid: String::new(),
            code: String::new(),
            phase: super::host::SessionPhase::Ended,
            project_dir: String::new(),
            ttl_seconds: 0,
            code_expires_at_ms: 0,
            session_expires_at_ms: None,
            bound_at_ms: None,
            peer_ip: None,
            end_reason: Some(EndReason::ProtocolError.as_str().to_owned()),
            audit_path: String::new(),
            commands: Vec::new(),
            seq: 0,
        });
        let ttl_text = text::human_ttl(Duration::from_secs(session.ttl_seconds));
        let end_reason_text = session.end_reason.as_deref().map(text::end_reason_sentence);
        DebugSessionView {
            session,
            help_text: self.help_text.clone(),
            risk_lines: text::risk_lines().iter().map(|s| (*s).to_owned()).collect(),
            ttl_text,
            end_reason_text,
        }
    }
}

impl DebugSessions {
    /// `daemon_pid` / `daemon_started_at_ms` 由 daemon 在启动时给一次——它们进 `Info` 帧
    /// （§8：协助方要看到"对方那个 daemon 是哪个进程、什么时候起的"，因为
    /// "那次求助是不是重启前的"只能靠它判断）。
    pub fn new(daemon_pid: u32, daemon_started_at_ms: i64) -> Arc<Self> {
        let (events, _) = broadcast::channel(256);
        Arc::new(Self {
            inner: Mutex::new(Inner {
                current: None,
                buffer: Vec::new(),
                generation: 0,
            }),
            events,
            notify: Arc::new(Notify::new()),
            daemon_pid,
            daemon_started_at_ms,
        })
    }

    /// 发起一次求助（或接上已经跑着的那一次）。
    ///
    /// **顺序是刻意的**：先建会话、连上 manager、**最后**才把 `current` 换掉。中途任何一步
    /// 失败时 `current` 都保持原样——否则一次失败的发起会把上一场（可能还在跑的）会话从
    /// 状态里抹掉，而用户看到的是"我什么都没做，会话没了"。
    /// `symptom`：求助方填的一句话"哪里不对"，**可选**（§9.6，见 `text::help_text` 的文档）。
    /// 它只影响求助文本那一段，不参与任何校验——内容好不好不是这一层要解决的问题。
    pub async fn start(
        self: &Arc<Self>,
        cwd: &Path,
        ttl_seconds: u64,
        symptom: Option<&str>,
    ) -> Result<StartOutcome> {
        // §六：范围外**报错，不静默截断**。这里与 manager 各判一次是有意的：manager 那次是
        // 权威（防绕过），这次是为了让用户在**发请求之前**就看到一句人话（而不是等一个 400）。
        if !(MIN_TTL_SECONDS..=MAX_TTL_SECONDS).contains(&ttl_seconds) {
            bail!(
                "求助时长必须在 {} 分钟到 {} 小时之间，收到 {ttl_seconds} 秒（不会被静默截断）",
                MIN_TTL_SECONDS / 60,
                MAX_TTL_SECONDS / 3600
            );
        }

        {
            let guard = self.inner.lock().await;
            if let Some(current) = &guard.current
                && current.running()
            {
                // 已经有一场在跑：不新建。CLI 会打印同一份求助文本接上去，网页端回 409。
                // 这里**不加 `cwd` 判据**：一台机器同时只能有一场求助（§9.2），请求另一个
                // 工程只是"想换一个"，不是"想开第二场"——真正该做的是先结束再发起，
                // 而按 `cwd` 不同就报错的写法会把这个决定藏进一句莫名其妙的失败里。
                return Ok(StartOutcome::AlreadyRunning(current.view()));
            }
        }

        // 工程配置（token + manager 地址）**在 daemon 这一侧读**：`DebugSessionStart`
        // 的请求体只有 `{cwd, ttlSeconds}`（§9.3 给的形状），没有 token 字段。
        // `ProjectConfig::discover` 与 `forge report` 用的是同一个入口（§9.5 指的那条）。
        let (project_dir, cfg) = ProjectConfig::discover(cwd)
            .with_context(|| format!("{} 不是一个 forge 工程（读不到 .forge/config.toml）", cwd.display()))?;
        let (token, manager_url) = cfg.token_and_manager_url()?;

        let host_label = crate::hostinfo::hostname().unwrap_or_else(|_| "unknown-host".to_owned());
        let mgr = ManagerClient::new(manager_url.clone());

        // 🔴 **配对码在这里生成**：sid 由 `generate_sid` 出、密钥由系统随机数出，两者拼成
        // 完整码之后 manager 只拿到 sid 与 verifier（§5.1"密钥永远不发给 manager"）。
        // 撞车重试（`DEBUG_SESSION_ID_TAKEN`）在 `create_with_sid_retry` 里面，那里解释了
        // 为什么 sid 由本机生成之后必须留一条重试路径。
        let initial_code = PairCode::new(&generate_sid(), generate_secret_key())?;
        let (code, created) = create_with_sid_retry(initial_code, ttl_seconds, &host_label, |req| {
            mgr.create_debug_session(&token, req)
        })
        .await?;
        // 成功那一次用的 sid（**本机生成的**，不是从响应里读回来的——见下面对照）。
        let sid = code.sid().to_owned();

        // 🔴 **自己生成的 sid 必须与 manager 回的一致**。不一致时后面**每一步都会失败**，
        // 而且全都指向错误的地方：求助文本里的码对着一个不存在的会话（协助方 410）、
        // 而 verifier 又是另一个会话的。这里当场停下，比让用户把一串死码发给同事好。
        //
        // ⚠️ **订正之后这条不再是"两种设计谁说了算"，而是一条真正的不变量检查**：
        // sid 由本机生成（§5.1 订正），manager 只负责把它原样存下来并回给我们。
        // 两者不等 ⇒ manager 那边**改写了**它（换了一个 sid、或读了别的字段），
        // 那正是这条断言要抓的东西。L3（真 manager）第一条断言就是它。
        if created.session_id.as_str() != sid {
            bail!(
                "manager 返回的会话 id（{}）与本机生成的配对码（{sid}）不一致 —— 这次求助无法继续",
                created.session_id.as_str()
            );
        }

        let audit = AuditLog::create(&sid, SystemTime::now())?;
        let info = InfoPayload {
            hostname: host_label.clone(),
            // 读不到系统版本就退回粗粒度的平台名：`Info` 是给人看的，宁可少一层精度，
            // 也不要在这里编一个"看起来精确"的串（`hostinfo::os_version` 的注释同一条）。
            os: crate::hostinfo::os_version().unwrap_or_else(|| std::env::consts::OS.to_owned()),
            forge_version: env!("FORGE_VERSION").to_owned(),
            project_dir: project_dir.display().to_string(),
            shell: std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_owned()),
            path: std::env::var("PATH").unwrap_or_default(),
            daemon_pid: self.daemon_pid,
            daemon_started_at_ms: self.daemon_started_at_ms,
            // 绑定时刻才知道（§六：计时从首次使用开始）⇒ 会话建立时是 0，
            // `HostSession` 在收到 `peer_bound` 之后填真值再回 `Info`（§8）。
            session_expires_at_ms: 0,
            network_diagnosis: self.network_diagnosis(&mgr, &token).await,
        };

        let session = HostSession::new(SessionConfig {
            code,
            project_dir: project_dir.clone(),
            ttl: Duration::from_secs(ttl_seconds),
            // ⚠️ manager 给的 `codeExpiresAt` 是 `u64`，而 `SessionConfig` 里是 `i64`
            //（毫秒时间戳在两边的类型不同：TS 侧 `number`）。转换放在这里、只此一处。
            code_expires_at_ms: created.code_expires_at as i64,
            info,
            audit,
        })?;
        if created.ttl_seconds != ttl_seconds {
            // manager 对时长有最终解释权（§六"时长由 manager 说了算"）。这里**只如实记一条**
            // 日志，不静默改成它给的值——界面上的"剩余时长"读的是 manager 的
            // `ttl_warning`/`closed`，而这一行是"我填 45 分钟、它显示 1 小时"的唯一解释。
            tracing::warn!(
                requested = ttl_seconds,
                granted = created.ttl_seconds,
                "manager 给的时长与请求的不一致（以 manager 为准）"
            );
        }
        let handle = session.handle();

        // host 连接：projectAuth（§7.1"必须是创建它的同一个 token"）⇒ 带 Bearer。
        let url = to_ws_url(&manager_url, &format!("/v1/debug/sessions/{sid}/host"))?;
        let ws = Ws::connect(&url, &[("authorization".to_owned(), format!("Bearer {token}"))])
            .await
            .context("连不上 manager 的求助通道")?;

        let snapshot = handle
            .snapshot()
            .context("HostSession::new 应当已经发布过初始快照")?;
        let help_text = text::help_text(
            &host_label,
            &snapshot.code,
            Duration::from_secs(ttl_seconds),
            &manager_url,
            symptom,
        );

        let run = tokio::spawn(async move { session.run(ws).await });
        // 只用来记一行结果日志，**不 join**（daemon 退出时不等它）。
        tokio::spawn(async move {
            // 会话结束（无论什么原因）之后**不做清理**：终态快照留在句柄里，由 `current`
            // 继续对外提供（见模块头"为什么结束之后还要留着"）。这里只记一行日志——
            // 它是"这场求助为什么停了"在 daemon 日志里的唯一线索。
            match run.await {
                Ok(Ok(reason)) => tracing::info!(reason = reason.as_str(), "求助会话已结束"),
                Ok(Err(err)) => tracing::warn!("求助会话异常结束: {err:#}"),
                Err(err) => tracing::warn!("求助会话任务 panic: {err}"),
            }
        });
        // 事件收集：订阅**在会话跑起来之前**发出的事件也拿得到（`HostSession::new` 之后
        // 到 `run` 之间没有事件，但订阅早于 `run` 这一点是"不漏"的前提）。
        self.spawn_collector(handle.subscribe());

        let view = {
            let mut guard = self.inner.lock().await;
            guard.buffer.clear();
            guard.generation += 1;
            let current = Current {
                handle,
                help_text,
            };
            let view = current.view();
            guard.current = Some(current);
            view
        };
        self.notify.notify_waiters();
        Ok(StartOutcome::Started(view))
    }

    /// 把 `HostSession` 的事件搬进缓冲并转发给 SSE 订阅者。
    ///
    /// ⚠️ **`Lagged` 不能当成"结束"**：订阅者落后超过通道容量时会收到它，那时丢的是
    /// **中间那几条**，之后的仍然收得到。把它当结束处理会让 `broadcast` 断掉、会话从此
    /// 在界面上冻住——而现象是"跑了很久的会话忽然不动了"。
    fn spawn_collector(self: &Arc<Self>, mut rx: broadcast::Receiver<SessionEvent>) {
        let me = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(evt) => {
                        {
                            let mut guard = me.inner.lock().await;
                            guard.buffer.push(evt.clone());
                            if guard.buffer.len() > MAX_BUFFERED_EVENTS {
                                let drop_to = guard.buffer.len() - MAX_BUFFERED_EVENTS;
                                guard.buffer.drain(..drop_to);
                            }
                        }
                        // 没有订阅者时 `send` 返回 Err —— 那不是错误。
                        let _ = me.events.send(evt);
                        me.notify.notify_waiters();
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(skipped, "求助会话的事件流落后了（中间若干条已丢，后续仍然收得到）");
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        });
    }

    /// 开场的网络诊断文本（§8：复用 `diagnose_current_project` + `render_diagnosis`）。
    ///
    /// **尽力而为**：诊断失败绝不能让"发起求助"失败——这条路线的用途恰恰是排查连不上的
    /// 问题，而"因为诊断跑不出来所以发起不了求助"是把主次倒过来（`cli/report.rs` 里
    /// 同一取舍，注释写着同一条理由）。
    async fn network_diagnosis(&self, mgr: &ManagerClient, token: &str) -> String {
        crate::network::diagnostics::render_diagnosis(
            &crate::network::diagnostics::diagnose_current_project(mgr, token).await,
        )
        .message
    }

    /// 当前（或最近一次）会话的视图。没有则 `None`。
    pub async fn view(&self) -> Option<DebugSessionView> {
        let guard = self.inner.lock().await;
        guard.current.as_ref().map(Current::view)
    }

    /// `sinceSeq` 之后的增量 + 当前视图。
    pub async fn status(&self, since_seq: u64) -> DebugSessionStatusView {
        let guard = self.inner.lock().await;
        let generation = guard.generation;
        let events: Vec<SessionEvent> = guard
            .buffer
            .iter()
            .filter(|e| e.seq() > since_seq)
            .cloned()
            .collect();
        // `gap` 的判据：缓冲区里最早的那条**不是** `since_seq + 1` ⇒ 中间有被滚掉的。
        // 空缓冲不算 gap（那时确实没有任何事件，而不是"丢了"）。
        let gap = guard
            .buffer
            .first()
            .is_some_and(|first| first.seq() > since_seq.saturating_add(1));
        DebugSessionStatusView {
            generation,
            view: guard.current.as_ref().map(Current::view),
            events,
            gap,
        }
    }

    /// 当前会话代号（见 `DebugSessionStatusView.generation`）。
    pub async fn generation(&self) -> u64 {
        self.inner.lock().await.generation
    }

    /// 订阅实时事件（网页 SSE）。**只给之后的事件**——补历史要用 [`Self::status`]。
    pub fn subscribe(&self) -> broadcast::Receiver<SessionEvent> {
        self.events.subscribe()
    }

    /// 状态变化（事件到达、会话开始/结束）时被唤醒。
    pub fn changed(&self) -> Arc<Notify> {
        Arc::clone(&self.notify)
    }

    /// 要求结束当前会话。返回**是否真的有一个会话被要求结束**（没有会话时是 `false`，
    /// 调用方据此给"当前没有进行中的求助"而不是一句假装成功的提示）。
    pub async fn end(&self, reason: EndReason) -> bool {
        let guard = self.inner.lock().await;
        let Some(current) = &guard.current else {
            return false;
        };
        if !current.running() {
            return false;
        }
        // ⚠️ **只置信号**：真正的收尾（杀进程组、发 `ending`、写审计、关 socket）在会话循环里
        // （`SessionHandle::request_stop` 的注释）。所以这里返回 `true` 的含义是"已经要求它结束"，
        // 不是"它已经结束了"——界面要显示"正在结束"，等 phase 变成 Ended 才是事实。
        current.handle.request_stop(reason);
        true
    }

    /// daemon 退出前调用（§六 `daemon_stopped`）。
    ///
    /// 🔴 **要等一小会儿，但不是无限等**：`ending{daemon_stopped}` 这条控制帧与"杀掉仍在跑的
    /// 进程组"都发生在会话循环里，而 daemon 一旦退出就再没机会发了——不等的话，manager
    /// 那边只能靠 WebSocket 断开推断（它会把原因记成别的），而对方机器上那条 `sleep 1000`
    /// 会**一直跑下去**（会话循环里的 cancel 路径没跑到 ⇒ 进程组没人杀）。
    /// 反过来也不能久等：用户敲 `forge daemon stop`，他等的是"停"。
    /// ⇒ 3 秒是"足够跑完一条本地收尾路径"与"不会让人觉得卡住"之间的那个值。
    pub async fn end_all(&self) {
        if !self.end(EndReason::DaemonStopped).await {
            return;
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            let ended = {
                let guard = self.inner.lock().await;
                guard.current.as_ref().is_some_and(|c| !c.running())
            };
            if ended {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tracing::warn!("求助会话没能在 3 秒内收尾（daemon 继续退出）");
    }

    /// 会话的审计日志路径（界面上要显示，§9.4"审计日志路径"）。没有会话时 `None`。
    pub async fn audit_path(&self) -> Option<PathBuf> {
        let guard = self.inner.lock().await;
        guard
            .current
            .as_ref()
            .and_then(|c| c.handle.snapshot())
            .map(|s| PathBuf::from(s.audit_path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 404 那一档要给"下一步做什么"，其余 4xx 原样带出。
    ///
    /// **拦住的笨实现**：把两者都拼成 `manager 拒绝了这次求助：{rejected}` —— 对 404 来说
    /// 得到的是 `HTTP 404 ?`（`Rejected.message` 在响应体为空时是空串），用户看不出该做什么；
    /// 而这恰恰是最可能发生的一次失败（老 manager 上没有这三个接口）。
    ///
    /// ⚠️ 反方向同样要拦住：**不能对 429/409 也说"manager 是旧版本"**——那会把一次
    /// "等一会儿就好"的限流说成"去升级服务端"，用户照着做会白跑一趟（§㉞「说了但说错了」）。
    #[test]
    fn 老_manager_的_404_要说清下一步而不是照搬_http_404() {
        let old = crate::api::Rejected {
            http_status: Some(404),
            code: None,
            message: String::new(),
            retryable: None,
        };
        let text = start_rejected_text(&old);
        assert!(text.contains("404"), "要把原始状态码留着（用户据此核对）：{text}");
        assert!(
            text.contains("旧版本") && text.contains("升级"),
            "404 是人最容易碰到的那一档，必须给出下一步：{text}"
        );
        // 只说"多半"，不把反代配错路径那种可能一口咬定成"就是版本旧"
        assert!(text.contains("多半"), "别把推测写成结论：{text}");

        // 限流 / 时长越界那一类：**原样带出**，不能也说成"版本旧"
        let limited = crate::api::Rejected {
            http_status: Some(429),
            code: Some("DEBUG_RATE_LIMITED".to_owned()),
            message: "too many sessions".to_owned(),
            retryable: Some(true),
        };
        let text = start_rejected_text(&limited);
        assert!(text.contains("429") && text.contains("too many sessions"), "原样带出：{text}");
        assert!(!text.contains("旧版本"), "限流不是版本问题，别让用户去升级：{text}");
    }

    /// 一次创建尝试的假响应。
    fn ok_response(sid: &str) -> CreateDebugSessionResponse {
        CreateDebugSessionResponse {
            session_id: sid.parse().expect("sid 形态不合法"),
            code_expires_at: 1_700_000_000_000,
            ttl_seconds: 3600,
        }
    }

    fn rejected(code: &str, status: u16) -> crate::api::Rejected {
        crate::api::Rejected {
            http_status: Some(status),
            code: Some(code.to_owned()),
            message: "manager 说的话".to_owned(),
            retryable: Some(false),
        }
    }

    /// 🔴 **换 sid 时必须重新派生 verifier**（`docs/design/36` §5.2）。
    ///
    /// 这是这次改动里唯一一处"做错了但什么都不响"的地方：verifier 是
    /// `derive_key(ctx, 密钥 ‖ sid)`，换了 sid 却把旧 verifier 发出去，manager 那一侧
    /// **一路都不会报错**（它只查 verifier 的形态与限流，不校验它与 sid 的关系——
    /// 那件事只有协助方拿到码之后才可能发现）。后果是同事拿着一个永远配不上的码，
    /// 而求助方的日志里只写着"创建成功"。
    ///
    /// 【这条用例拦住的笨实现】把 `create_request` 里那行 verifier 派生删掉、改成从调用方
    /// 传一个进来（或缓存第一次算出来的那个）⇒ 第二次请求的 verifier 与第一次相同 ⇒ 红。
    #[tokio::test]
    async fn 换_sid_时必须重新派生_verifier() {
        let key = generate_secret_key();
        let first = PairCode::new(&generate_sid(), key.clone()).expect("构造测试码失败");
        let first_sid = first.sid().to_owned();

        // 假 manager：**第一次说 sid 撞了、第二次收下**（这就是重试要走的整条路径）。
        let seen: Arc<Mutex<Vec<CreateDebugSessionRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded = seen.clone();
        let accepted_sid = Arc::new(Mutex::new(None::<String>));
        let accepted = accepted_sid.clone();
        let (code, created) = create_with_sid_retry(first, 3600, "test-host", move |req| {
            let recorded = recorded.clone();
            let accepted = accepted.clone();
            // `FnMut` 会调很多次 ⇒ `first_sid` 每次都要克隆一份进去（不是消耗掉）
            let first_sid = first_sid.clone();
            async move {
                let sid = req.sid.as_str().to_owned();
                recorded.lock().await.push(req);
                if sid == first_sid {
                    return Ok(Err(rejected("DEBUG_SESSION_ID_TAKEN", 409)));
                }
                *accepted.lock().await = Some(sid.clone());
                Ok(Ok(ok_response(&sid)))
            }
        })
        .await
        .expect("重试之后应当成功");

        let requests = seen.lock().await;
        assert_eq!(requests.len(), 2, "应当正好重试一次（这不是退避重试，是换一个输入重发）");
        assert_ne!(requests[0].sid.as_str(), requests[1].sid.as_str(), "第二个请求必须换一个 sid");

        // 正对照 + 承重断言：**每一个请求里的 verifier 都必须由该请求自己的 sid 派生**。
        // 正对照那一半（第 0 个请求）先证明这条判据本身有判别力——它算的是"与 sid 不匹配"
        // 还是"实现真的没派生"（否则一个恒 false 的断言也会让下面那句通过）。
        for (i, req) in requests.iter().enumerate() {
            let sid = req.sid.as_str();
            // ⚠️ `SecretKey` 不导出内部 String，但 `code.key()` 拿得到这次用的那把密钥
            // （重试不换密钥，见 `create_with_sid_retry`）⇒ 直接用同一把算期望值。
            let expected = encode_verifier(&derive_verifier(code.key(), sid));
            assert_eq!(
                req.join_verifier.as_str(),
                expected,
                "第 {i} 个请求（sid={sid}）里的 verifier 不是由它自己的 sid 派生的 —— \
                 协助方那边会永远配不上，而 manager 侧一路不报错"
            );
        }
        // 两个请求的 verifier 必须不同（相同说明"换了 sid 但 verifier 没跟着换"）
        assert_ne!(
            requests[0].join_verifier.as_str(),
            requests[1].join_verifier.as_str(),
            "换了 sid 之后 verifier 必须跟着变"
        );

        // 回来的那份 code 就是被接受的那一个（没有回退到撞车的那份）
        assert_eq!(code.sid(), accepted_sid.lock().await.as_deref().unwrap());
        assert_eq!(created.session_id.as_str(), code.sid());
        // ⚠️ 比的是**最开始生成的那把密钥**（不是 `code.key()` 自己跟自己比——那是恒真的）
        assert_eq!(code.key(), &key, "密钥不该在重试里被换掉（审计按 sid 索引，换密钥会让来源不可追溯）");
    }

    /// 🔴 **`409` 不等于"可以换 sid 重试"**——同一个状态码上还挂着 `DEBUG_SESSION_TAKEN`。
    ///
    /// 【拦住的笨实现】判据写成 `rejected.http_status == Some(409)`：那样"这次求助已经被
    /// 别人接手了"也会被当成撞车，于是消费者会看到 8 次一模一样的三次请求，
    /// 最后抛出来的还是一句"已被人接手"——**它重试的动作与真实原因完全无关**，
    /// 而且白等了一轮（§㉞：说了但说错了比不说更糟）。
    #[tokio::test]
    async fn 只有_sid_撞车才重发_别的_409_原样抛() {
        for (code_name, status) in [
            ("DEBUG_SESSION_TAKEN", 409),
            ("DEBUG_SESSION_LOCKED", 423),
            ("DEBUG_RATE_LIMITED", 429),
        ] {
            let calls = Arc::new(Mutex::new(0usize));
            let counter = calls.clone();
            let code = PairCode::new(&generate_sid(), generate_secret_key()).expect("构造测试码失败");
            let err = create_with_sid_retry(code, 3600, "h", move |_req| {
                let counter = counter.clone();
                async move {
                    *counter.lock().await += 1;
                    Ok(Err(rejected(code_name, status)))
                }
            })
            .await
            .expect_err("这些码都不该被重试，应当直接失败");
            assert_eq!(*calls.lock().await, 1, "{code_name} 被重试了 —— 它换 sid 重发也不会成功");
            let text = format!("{err:#}");
            assert!(text.contains(code_name), "要把 manager 那个码带出来（用户据此判断下一步）：{text}");
        }

        // 正对照：同一个假闭包换成 DEBUG_SESSION_ID_TAKEN ⇒ **会**重试（否则上面那句
        // "只调用了一次"可能只是因为这条路径压根不会重试任何东西）。
        let calls = Arc::new(Mutex::new(0usize));
        let counter = calls.clone();
        let code = PairCode::new(&generate_sid(), generate_secret_key()).expect("构造测试码失败");
        let err = create_with_sid_retry(code, 3600, "h", move |_req| {
            let counter = counter.clone();
            async move {
                *counter.lock().await += 1;
                Ok(Err(rejected("DEBUG_SESSION_ID_TAKEN", 409)))
            }
        })
        .await
        .expect_err("连着 8 次都撞车时应当停下并报错");
        assert_eq!(
            *calls.lock().await, MAX_SID_ATTEMPTS,
            "撞车那一档必须真的重试（而且是有限次，不是无限循环）"
        );
        assert!(format!("{err:#}").contains("DEBUG_SESSION_ID_TAKEN"), "最后要把 manager 那句话带出来");
    }
}
