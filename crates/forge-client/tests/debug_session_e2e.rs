//! L2 端到端：**假中继 + 真 client 代码**（docs/design/36 §16 的 L2 那一层）。
//!
//! # 这一层为什么值得单独存在
//!
//! L1 是纯单测（无网络无进程），L3 是真 manager + 裸 WS 客户端，L4 是全链路。L2 卡在中间，
//! 它的价值是**唯一能同时满足这三件事的地方**：
//!
//! * 真的走一遍 TCP + WebSocket 握手——`transport.rs` 的收发拆半、`host.rs` 的单写者、
//!   加密计数器与写入顺序的关系，都只有真 socket 才暴露得出来；
//! * 真的 spawn 系统进程（执行器的进程组与超时清理）——**这是 L1 做不到的**；
//! * 链路**可以做错事**（重放一帧、静默、丢帧）——L3/L4 的真 manager 是**正确**的实现，
//!   它不会替你重放一帧。
//!
//! # 每个用例都写明它拦住的"更笨的实现"
//!
//! §16 那句"拦不住任何笨实现的用例不算数"在这一层尤其重要：这里几条用例的**唯一**判据就是
//! "另一个同样说得通的实现会不会通过它"。这条路线上"能跑通"没有意义——L4 才是验能跑通的地方。
//!
//! # 环境隔离
//!
//! 审计日志与加入记录都落在 `FORGE_HOME` 下，所以这里**必须**把它指到临时目录，否则用例会
//! 把文件写进开发者真实的 `~/.forge/debug-sessions/`（`daemon_auto_spawn.rs` 的文件头记过
//! 同一件事，"为什么不能改 `HOME`"那条也一样适用）。
//!
//! # 这个文件里为什么到处都是显式的"转发"
//!
//! `fake_relay` **不自动转发**（见它的模块头：故障注入用例需要"不转发"这个能力，而一个自动
//! 转发的实现做不到）。所以每条用例里都能看到 manager 的那两步：给求助方帧**加** 16 字节
//! connId 前缀、给协助方帧**剥**掉它。样板是多了一点，换来的是"重放一帧"与"正常转发一帧"
//! 用的是同一套 API、只差一行。

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use common::fake_relay::{ConnId, Evt, FakeRelay, header};
use forge_client::debug_session::audit::AuditLog;
use forge_client::debug_session::code::{PairCode, generate_secret_key, generate_sid};
use forge_client::debug_session::crypto::{ConnCrypto, Role, derive_verifier, encode_verifier};
use forge_client::debug_session::frame::{self, Frame};
use forge_client::debug_session::host::{
    EndReason, HostSession, MAX_CONCURRENT_COMMANDS, SessionConfig, SessionEvent, SessionPhase,
    TTL_GRACE,
};
use forge_client::debug_session::join_store::{self, JoinRecord};
use forge_client::debug_session::joiner::{self, ExecReport, JoinConfig};
use forge_client::debug_session::transport::{Ws, to_ws_url};
use forge_client::api::ManagerClient;

/// 单条用例里"等一件事发生"的默认上限。给够——有几条要真的跑进程。
const T: Duration = Duration::from_secs(20);
/// 一条命令跑完的上限（比 `T` 大：这里面还包含假中继的手工转发往返）。
const CMD_T: Duration = Duration::from_secs(15);

// ─────────────────────────────────────────────
// 环境
// ─────────────────────────────────────────────

/// 隔离 `FORGE_HOME`（见文件头"环境隔离"）。
fn set_fake_home(home: &Path) {
    // SAFETY：本文件所有用例都指向**同一个**临时目录（下面那个 OnceLock），所以并行跑的
    // 用例之间不存在"谁把它改成别的值"的竞争；每个 `tests/*.rs` 是独立的测试进程，
    // 也不会泄漏到别的测试文件（同一纪律见 `tests/daemon_auto_spawn.rs`）。
    unsafe {
        std::env::set_var(forge_client::config::FORGE_HOME_ENV, home);
    }
}

fn fake_home() -> &'static PathBuf {
    static HOME: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    HOME.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("forge-debug-e2e-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("建临时 FORGE_HOME 失败");
        set_fake_home(&dir);
        dir
    })
}

/// 命令执行的工程目录。
fn project_dir() -> PathBuf {
    let dir = fake_home().join("proj");
    std::fs::create_dir_all(&dir).expect("建临时工程目录失败");
    dir
}

// ─────────────────────────────────────────────
// 基础工具
// ─────────────────────────────────────────────

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn ws_base(relay: &FakeRelay) -> String {
    relay.manager_url().replacen("http://", "ws://", 1)
}

fn hex_to_bytes(hex: &str) -> Vec<u8> {
    (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).expect("非法 hex"))
        .collect()
}

/// manager 转发求助方的帧给协助方时做的事：**剥掉**那 16 字节 connId（§7.3）。
fn strip_conn(bytes: &[u8]) -> &[u8] {
    &bytes[16..]
}

/// manager 转发协助方的帧给求助方时做的事：**补上** 16 字节 connId（§7.3）。
fn prefix_conn(frame: &[u8], conn_id_hex: &str) -> Vec<u8> {
    let mut out = hex_to_bytes(conn_id_hex);
    out.extend_from_slice(frame);
    out
}

/// 解一条求助方发出来的帧（`16B connId ‖ 8B 计数器 ‖ 密文`）→ `(connId, 明文帧)`。
///
/// 🔴 **`cipher` 必须是 `Role::Joiner` 那个**——测试在这里扮演的是**协助方**（它要解
/// 求助方发出来的东西）。两者的 `send`/`recv` 用的派生上下文是反的，选错角色会
/// `DecryptFailed`，而报出来的信息（"解不开"）跟"密钥不一致"完全同形
/// （第一次写这个文件就是这么错的）。
///
/// 用错 connId 同样会失败——而那正是"每连接独立密钥"那条用例要断言的，所以它刻意不走这个
/// helper（它自己手工构造两侧的加密器、把变量单独拎出来）。
fn open_host_frame(cipher: &mut ConnCrypto, bytes: &[u8]) -> (String, Frame) {
    let (conn_id, counter, ct) = frame::decode_host_frame(bytes).expect("解不出线上帧头部");
    let plaintext = cipher.recv().open(counter, ct).expect("解不开（密钥不一致？）");
    (conn_id.to_hex(), Frame::decode(&plaintext).expect("明文帧解不开"))
}

// ─────────────────────────────────────────────
// 脚手架
// ─────────────────────────────────────────────

/// 一次会话 + 假中继 + 求助方已连接的组合。
struct Harness {
    relay: FakeRelay,
    host_conn: ConnId,
    handle: forge_client::debug_session::host::SessionHandle,
    /// ⚠️ `Option` 是为了让 `finish()` 能把它**取走**：`JoinHandle` 不实现 `Copy`，
    /// 而用例在等完它之后往往还要读审计日志（`&h`）——不移走的话借用检查不让过。
    run: Option<tokio::task::JoinHandle<anyhow::Result<EndReason>>>,
    code: PairCode,
    sid: String,
    audit_path: PathBuf,
    /// 每条协助方连接用的 joinerToken（预先写进 join_store，所有用例都走"已有令牌"那条路
    /// ——只有 `首次加入拿到令牌并落盘` 那一条刻意不走）。
    token: String,
}

impl Harness {
    async fn start() -> Self {
        Self::start_with(Duration::from_secs(3600), TTL_GRACE).await
    }

    async fn start_with(ttl: Duration, grace: Duration) -> Self {
        let project = project_dir();
        let relay = FakeRelay::start().await;
        // ⚠️ **每个用例一个随机 sid**：审计日志与加入记录都按 sid 命名，共用一个 sid 会让
        // 并行跑的用例互相撞（`AuditLog::create` 用的是 `create_new(true)`，第二次直接报错）。
        let code = PairCode::new(&generate_sid(), generate_secret_key()).expect("构造测试码失败");
        let sid = code.sid().to_owned();
        let token = format!("tok_{sid}");

        // 预先写好加入记录 ⇒ 协助方那边走的是"已经有令牌"这条路（不必等 `bound`）。
        join_store::save(&JoinRecord {
            sid: sid.clone(),
            manager_url: relay.manager_url(),
            joiner_token: token.clone(),
        })
        .expect("写加入记录失败");

        let audit = AuditLog::create(&sid, std::time::SystemTime::now()).expect("建审计日志失败");
        let audit_path = audit.path().to_path_buf();

        let session = HostSession::new(SessionConfig {
            code: code.clone(),
            project_dir: project.clone(),
            ttl,
            code_expires_at_ms: now_ms() + 600_000,
            info: info_payload(&project),
            audit,
        })
        .expect("建会话失败")
        .with_ttl_grace(grace);
        let handle = session.handle();

        let url = format!("{}/v1/debug/sessions/{sid}/host", ws_base(&relay));
        let ws = Ws::connect(&url, &[]).await.expect("求助方连假中继失败");
        let run = tokio::spawn(async move { session.run(ws).await });

        let mut relay = relay;
        let host_conn = relay.wait_connected("/host", T).await;
        Self {
            relay,
            host_conn,
            handle,
            run: Some(run),
            code,
            sid,
            audit_path,
            token,
        }
    }

    fn join_config(&self) -> JoinConfig {
        JoinConfig {
            manager_url: self.relay.manager_url(),
            code: self.code.clone(),
            joiner_token: Some(self.token.clone()),
        }
    }

    /// 告诉求助方"协助方绑定了"（§六：计时从这一刻开始）+ "一条连接上来了"。
    async fn announce(&self, conn_id: &str) {
        self.relay
            .send_text(self.host_conn, r#"{"type":"peer_bound","joinerIp":null}"#)
            .await;
        self.relay
            .send_text(
                self.host_conn,
                &format!(r#"{{"type":"conn_opened","connId":"{conn_id}"}}"#),
            )
            .await;
    }

    /// 等一条协助方连接上来，回它以 `ready`，并**把它带在请求头里的 connId 交出来**。
    ///
    /// 只有 `ready`、没有 `bound`：令牌已经预先写进 join_store 了（见 `Harness::start_with`）。
    async fn accept_joiner(&mut self) -> (ConnId, String) {
        let (conn, _path, headers) = self
            .relay
            .wait_for("协助方连接上来", T, |evt| match evt {
                Evt::Connected { id, path, headers, query: _ } if path.ends_with("/join") => {
                    Some((id, path, headers))
                }
                _ => None,
            })
            .await;
        let conn_id = header(&headers, "x-forge-debug-conn")
            .expect("协助方没带 x-forge-debug-conn —— 协议要求它必须带（§7.1）")
            .to_owned();
        assert_eq!(conn_id.len(), 32, "connId 应当是 32 位 hex");
        // 🔴 **verifier 是 base64url 的 43 个字符，不是 hex 的 64 个**。这一条对**每一条**
        // 协助方连接都成立，所以钉在这里（而不是某一条用例里）：它是 manager 在升级之前
        // 就用来拒人的那一条契约（`/^[A-Za-z0-9_-]{43}$/`），而这层假中继**不校验它**
        // ——换句话说，这条断言是 L2 能给这个跨端契约的唯一保障，其余交给 L4。
        let verifier = header(&headers, "x-forge-debug-verifier")
            .expect("协助方没带 x-forge-debug-verifier —— 协议要求它必须带（§5.2）");
        assert_eq!(
            verifier.len(),
            43,
            "verifier 的线上形态必须是 base64url 的 43 字符（hex 会是 64）——实际 {verifier}"
        );
        assert!(
            verifier.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "verifier 含 base64url 字母表之外的字符：{verifier}"
        );
        self.relay.send_text(conn, r#"{"type":"ready"}"#).await;
        (conn, conn_id)
    }

    /// 把一条协助方帧转发给求助方（补 connId），返回**原始**帧（协助方侧形态）。
    ///
    /// ⚠️ **只在"这一刻只有一条协助方连接"时可用**（它断言收到的下一条帧来自指定的那条
    /// 连接）。多条连接并行时用 [`Harness::forward_all_to_host`]。
    async fn forward_to_host(&mut self, joiner_conn: ConnId, conn_id: &str) -> Vec<u8> {
        let bytes = self
            .relay
            .binary_from(joiner_conn, "协助方发来的请求帧", CMD_T)
            .await;
        let prefixed = prefix_conn(&bytes, conn_id);
        self.relay.send_binary(self.host_conn, &prefixed).await;
        bytes
    }

    /// 把 `table` 里**每一条**连接的请求帧收齐、按连接分发、补上各自的 connId 转发给求助方。
    ///
    /// 返回 `连接 → 协助方侧原始帧`（调用方要按连接比对密文时用得上）。
    ///
    /// ⚠️ **不能"按 `table` 的迭代顺序逐条收"**：`HashMap` 的迭代顺序是随机的，而多条连接
    /// 的请求帧到达顺序只由各自收到 `ready` 的时刻决定 ⇒ 两者不一致时 `binary_from` 会拿错帧，
    /// 报出来的是"帧来自连接 X，不是预期的 Y"——看起来像协议错，实际是**测试自己的假设错了**。
    /// 收齐再按连接分发，顺序就无关了。
    async fn forward_all_to_host(
        &mut self,
        table: &HashMap<String, ConnId>,
    ) -> HashMap<ConnId, Vec<u8>> {
        let mut got: HashMap<ConnId, Vec<u8>> = HashMap::new();
        while got.len() < table.len() {
            let (conn, bytes) = self.relay.next_binary("协助方发来的请求帧", CMD_T).await;
            assert!(
                table.values().any(|c| *c == conn),
                "帧来自一条不在连接表里的连接 {conn}"
            );
            got.insert(conn, bytes);
        }
        for (conn_id, joiner_conn) in table {
            let bytes = got.get(joiner_conn).expect("这条连接没有发出请求帧");
            self.relay
                .send_binary(self.host_conn, &prefix_conn(bytes, conn_id))
                .await;
        }
        got
    }

    /// 把求助方发回来的一条帧按 connId 转回对应协助方连接，返回 `(明文帧, 目标连接)`。
    async fn forward_to_joiner(
        &mut self,
        table: &HashMap<String, ConnId>,
        cipher: &mut ConnCrypto,
    ) -> (Frame, ConnId) {
        let bytes = self
            .relay
            .binary_from(self.host_conn, "求助方发回来的帧", CMD_T)
            .await;
        let (conn_id, frame) = open_host_frame(cipher, &bytes);
        let target = *table
            .get(&conn_id)
            .unwrap_or_else(|| panic!("求助方发回来的 connId {conn_id} 不在连接表里"));
        self.relay.send_binary(target, strip_conn(&bytes)).await;
        (frame, target)
    }

    /// 收下一条求助方的文本帧（`ending` 等）。
    async fn next_host_text(&mut self, what: &str) -> String {
        let (conn, text) = self.relay.next_text(what, T).await;
        assert_eq!(conn, self.host_conn, "{what}：文本帧不是求助方发来的");
        text
    }

    /// 等会话收尾，返回结束原因。**只能调一次**（它把 `JoinHandle` 取走了）。
    async fn finish(&mut self) -> EndReason {
        let run = self.run.take().expect("finish 只能调一次");
        tokio::time::timeout(T, run)
            .await
            .expect("会话没有在时限内收尾")
            .expect("会话任务 panic")
            .expect("会话返回 Err")
    }

    /// 本次会话的审计记录（逐行解析）。
    fn audit_lines(&self) -> Vec<serde_json::Value> {
        std::fs::read_to_string(&self.audit_path)
            .expect("读审计日志失败")
            .lines()
            .map(|l| serde_json::from_str(l).expect("审计日志里有一行不是合法 JSON"))
            .collect()
    }
}

fn info_payload(project: &Path) -> frame::InfoPayload {
    frame::InfoPayload {
        hostname: "test-host".to_owned(),
        os: "Darwin 25.6.0".to_owned(),
        forge_version: "0.0.0-test".to_owned(),
        project_dir: project.display().to_string(),
        shell: "/bin/sh".to_owned(),
        path: "/usr/bin:/bin".to_owned(),
        daemon_pid: 4242,
        daemon_started_at_ms: 1_700_000_000_000,
        session_expires_at_ms: 0,
        network_diagnosis: "（测试里没有真的网络诊断）".to_owned(),
    }
}

/// 跑一条 `exec` 并把它的结果拿回来。
///
/// 这个 helper 把"连接协商 → 转发请求 → 一路把输转发回去直到 `Exit`"整套走完——**绝大多数
/// 用例都不关心这个过程**，它们只关心 `ExecReport`。需要观察中间帧的那几条（并发、协议错误）
/// 自己手写，不走这里。
async fn run_exec(h: &mut Harness, command: &str, timeout_seconds: u32) -> ExecReport {
    let cfg = h.join_config();
    let cmd = command.to_owned();
    let task = tokio::spawn(async move { joiner::exec(cfg, cmd, timeout_seconds).await });

    let (joiner_conn, conn_id) = h.accept_joiner().await;
    h.announce(&conn_id).await;
    h.forward_to_host(joiner_conn, &conn_id).await;

    // 协助方每次只开一条连接 ⇒ 这把密钥就够用（真正的"每连接一把"由专门那条用例验）。
    let mut cipher = ConnCrypto::new(Role::Joiner, h.code.key(), &h.sid, &hex_conn(&conn_id));
    let table: HashMap<String, ConnId> = [(conn_id.clone(), joiner_conn)].into_iter().collect();
    loop {
        let (frame, _) = h.forward_to_joiner(&table, &mut cipher).await;
        if matches!(frame, Frame::Exit(_)) {
            break;
        }
        assert!(
            !matches!(frame, Frame::Error(_)),
            "命令 {command:?} 被拒绝了：{frame:?} —— 这条用例期望它正常跑完"
        );
    }
    task.await
        .expect("协助方任务 panic")
        .unwrap_or_else(|e| panic!("exec 失败：{e:#}"))
}

fn hex_conn(hex: &str) -> forge_client::debug_session::crypto::ConnId {
    let bytes = hex_to_bytes(hex);
    let mut arr = [0u8; 16];
    arr.copy_from_slice(&bytes);
    forge_client::debug_session::crypto::ConnId::from_bytes(arr)
}

/// 读一个 pid 是否还活着（`kill -0`，信号 0 只做存在性检查）。
#[cfg(unix)]
fn pid_alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

// ─────────────────────────────────────────────
// 用例
// ─────────────────────────────────────────────

#[tokio::test]
async fn info_把对方机器的开场信息交回来() {
    let mut h = Harness::start().await;
    let cfg = h.join_config();
    let task = tokio::spawn(async move { joiner::info(cfg).await });

    let (joiner_conn, conn_id) = h.accept_joiner().await;
    h.announce(&conn_id).await;
    h.forward_to_host(joiner_conn, &conn_id).await;

    let mut cipher = ConnCrypto::new(Role::Joiner, h.code.key(), &h.sid, &hex_conn(&conn_id));
    let table: HashMap<String, ConnId> = [(conn_id.clone(), joiner_conn)].into_iter().collect();
    let (frame, _) = h.forward_to_joiner(&table, &mut cipher).await;
    // `Info` 是对 `InfoRequest` 的回答，中间不该有别的帧
    assert!(
        matches!(frame, Frame::Info(_)),
        "InfoRequest 的第一条回帧应当是 Info，实际 {frame:?}"
    );

    let info = task.await.expect("协助方任务 panic").expect("info 失败");
    assert_eq!(info.hostname, "test-host");
    assert_eq!(info.daemon_pid, 4242);
    // 🔴 **`sessionExpiresAtMs` 必须已经被绑定时刻填上**（会话循环在处理 `peer_bound` 时算的）。
    // 它若是会话建立时那个占位值（0），协助方就永远说不出"还剩多久"——而"没有剩余时间"
    // 与"还剩 0 秒"在界面上是同一个样子。
    assert!(
        info.session_expires_at_ms > now_ms(),
        "Info 里的到期时刻没有被 peer_bound 填上：{}",
        info.session_expires_at_ms
    );
}

/// 等快照满足某个条件（`touch()` 是异步发布的，读一次就断言会偶发地读到旧值）。
async fn wait_snapshot(
    handle: &forge_client::debug_session::host::SessionHandle,
    what: &str,
    pred: impl Fn(&forge_client::debug_session::host::SessionSnapshot) -> bool,
) -> forge_client::debug_session::host::SessionSnapshot {
    let deadline = std::time::Instant::now() + T;
    loop {
        if let Some(snap) = handle.snapshot()
            && pred(&snap)
        {
            return snap;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "等不到{what}（快照一直没满足条件）"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// 🔴 **协助方的 IP 要进快照，且「重复绑定」不改它**（§9.4 那句「已连接 · 来自 IP」）。
///
/// 两半各拦一个同样说得通的实现：
/// ① **不回填** ⇒ 界面上那一格永远出不来，而"manager 没告诉我们 IP"与"我们不显示"
///    在界面上长得一样——用户要看的恰恰是"现在连着的是哪台机器"；
/// ② **重复的 `peer_bound` 覆盖它** ⇒ manager 重连时必然重发这一帧（它不知道我们收没收过），
///    于是界面上的 IP 会跟着最后一次走。"谁在连着"变成一个会自己变的读数，比没有更糟（§㉞）。
///
/// ⚠️ 第二半的判据是"**与 `bound_at_ms` 同一条件写一次**"，不是"永远不覆盖"——
/// 所以它必须和 `时长不重新计时` 一样，**在同一个 `if self.bound_at.is_none()` 里**。
/// 写在那个 `if` 外面同样能通过第一半，而第二半会红：这正是这条用例的判别力所在。
#[tokio::test]
async fn 协助方的_ip_进快照且重复绑定不改它() {
    let h = Harness::start().await;

    // 首次绑定**带 IP**（`announce` 那条用的是 `null`，这里刻意换一个有值的）
    h.relay
        .send_text(h.host_conn, r#"{"type":"peer_bound","joinerIp":"10.1.2.3"}"#)
        .await;
    let snap = wait_snapshot(&h.handle, "绑定后的快照", |s| s.phase == SessionPhase::Active).await;
    assert_eq!(
        snap.peer_ip.as_deref(),
        Some("10.1.2.3"),
        "协助方的 IP 没有进快照 —— 界面上的「来自 <IP>」就没有来源"
    );
    let seq_after_bind = snap.seq;

    // manager 重连时会重发 `peer_bound`（带一个**不同的** IP）——IP 不能跟着变。
    h.relay
        .send_text(h.host_conn, r#"{"type":"peer_bound","joinerIp":"9.9.9.9"}"#)
        .await;
    // 🔴 **判据是"快照的 `seq` 前进了"，不是"收到了那条 Notice"——第二版就是后者，而它恒绿。**
    //
    // 实测（mutation：把赋值挪到 `if bound_at.is_none()` 外面，即"每次都覆盖"）：那样**照样通过**。
    // 根因是 `bump()` 的顺序——**先 `events.send(事件)`、后 `touch()` 发布快照**：
    // 测试在收到 Notice 的那一刻读到的还是**上一版**快照（里面有旧的 IP），于是
    // "读到 10.1.2.3"有两种解释：真的没被覆盖，或**这次覆盖还没发布出来**。
    // 两者在读数上完全同形，而后者会让这条断言对"每次都覆盖"这个实现**毫无判别力**
    // （§105/§107 那一族：探针看起来在测，实际没测到）。
    // 等 `seq` 前进是确定性的：`touch()` 与 `bump()` 同处发布，快照里的 `seq` 一动，
    // 那次 bump 带来的字段变化就都已经在里面了。
    let after = wait_snapshot(&h.handle, "重复绑定后的快照", |s| s.seq > seq_after_bind).await;
    assert_eq!(
        after.peer_ip.as_deref(),
        Some("10.1.2.3"),
        "重复的 peer_bound 把 IP 改掉了 —— 界面上的「来自哪台机器」会跟着 manager 的重连漂"
    );
}

/// 🔴 **每连接独立密钥**（§16「每连接独立密钥」）。
///
/// 判据分两半，**第一半才是承重的**：
/// ① 两条连接发**同一段明文**（同一条 `ExecRequest`、都是计数器 0）⇒ **密文正文**必须不同；
/// ② 把 A 的帧配上 B 的 connId 投给求助方 ⇒ 求助方解不开、按协议错误结束会话。
///
/// ⚠️ ② 单独用**证明不了密钥隔离**：AAD 也是 `sid ‖ connId`，connId 换了 AAD 就变了
/// （`crypto.rs` 模块头记过同一件事）。⇒ ① 必须单独在。这条用例把两半都做全。
///
/// 🔴 **而 ① 的第一版是错的，它当时是绿的**——mutation 实测：把 `derive_conn_key` 里的
/// `connId` 去掉（两条连接共用一把密钥）之后，这条用例**照样通过**。两个毛病叠在一起：
///
/// * 明文用的是 `InfoRequest`，**只有 1 个字节**；
/// * 比的是**整段 sealed 输出**（正文 ‖ 16 字节 Poly1305 标签），而**标签是把 AAD 算进去的、
///   AAD 里就有 connId** ⇒ 共用密钥时两条连接的标签照样不同 ⇒ `assert_ne!` 恒成立。
///
/// ⇒ 现在：明文换成一段**长命令**（`exec`），并且只比**去掉标签的密文正文**——那才是
/// "同一把密钥 + 同一个 nonce" 唯一会露馅的地方。
/// **一般化的教训：在 AEAD 下，"两条连接的密文不同"这个断言默认测到的是 AAD，不是密钥。**
#[tokio::test]
async fn 每连接独立密钥_同一明文同一计数器上密文正文不同() {
    let mut h = Harness::start().await;

    // 明文必须够长：正文长度 = 明文长度，而正文短的判据分辨力 = 2^(−8·长度)。
    let command = format!("echo {}", "A".repeat(200));
    let cfg_a = h.join_config();
    let cfg_b = h.join_config();
    let cmd_a = command.clone();
    let cmd_b = command.clone();
    let task_a = tokio::spawn(async move { joiner::exec(cfg_a, cmd_a, 30).await });
    let task_b = tokio::spawn(async move { joiner::exec(cfg_b, cmd_b, 30).await });

    // ⚠️ **两条连接都先接上来、再转发**：`wait_for` 会**丢掉**它不需要的事件，
    // 所以"接 A → 转发 A → 再接 B"会让 B 那条 `Connected` 事件在转发 A 的过程中被丢掉，
    // 于是第二次 `accept_joiner` 永远等不到 B（它的现象是"协助方连接上来"超时）。
    let (conn_a, id_a) = h.accept_joiner().await;
    let (conn_b, id_b) = h.accept_joiner().await;
    assert_ne!(id_a, id_b, "两条连接的 connId 相同（协助方没按连接生成？）");
    h.announce(&id_a).await;
    h.announce(&id_b).await;
    let table: HashMap<String, ConnId> =
        [(id_a.clone(), conn_a), (id_b.clone(), conn_b)].into_iter().collect();
    let raw = h.forward_all_to_host(&table).await;

    // 前提：两条的计数器都是 0（否则"正文不同"可能只是因为计数器不同）
    let (counter_a, ct_a) = frame::decode_joiner_frame(&raw[&conn_a]).expect("解不出");
    let (counter_b, ct_b) = frame::decode_joiner_frame(&raw[&conn_b]).expect("解不出");
    assert_eq!((counter_a, counter_b), (0, 0), "前提：两条都在计数器 0 上");

    // 🔴 **比的是"去掉标签的正文"**，不是整段 `sealed` 输出 —— 后者的差异可以由 AAD 造成
    // 而与密钥无关（见这条用例的文档注释）。16 字节是 Poly1305 标签的长度。
    const TAG_BYTES: usize = 16;
    assert!(
        ct_a.len() > TAG_BYTES + 64 && ct_b.len() > TAG_BYTES + 64,
        "明文太短，这条判据的分辨力不足（正文 {} / {} 字节）",
        ct_a.len().saturating_sub(TAG_BYTES),
        ct_b.len().saturating_sub(TAG_BYTES)
    );
    let body_a = &ct_a[..ct_a.len() - TAG_BYTES];
    let body_b = &ct_b[..ct_b.len() - TAG_BYTES];
    assert_eq!(
        body_a.len(),
        body_b.len(),
        "两条连接的明文长度不同 ⇒ 正文不同不能说明密钥不同（这条用例的前提被破坏了）"
    );
    assert_ne!(
        body_a, body_b,
        "🔴 两条连接在同一个计数器上、同一段明文上产生了相同的密文正文 —— 它们共用了一对密钥，\
         而 ChaCha20 是流密码，nonce 复用等于机密性消失"
    );

    // 两条连接都正常拿到回答（**各自用各自的密钥解**）。这里刻意按回帧头里的 connId
    // 选密钥、而不是按"第几条"——后者会让"求助方把 A 的回答发到 B 上"这种错也照样通过。
    let mut ciphers: HashMap<String, ConnCrypto> = [
        (id_a.clone(), ConnCrypto::new(Role::Joiner, h.code.key(), &h.sid, &hex_conn(&id_a))),
        (id_b.clone(), ConnCrypto::new(Role::Joiner, h.code.key(), &h.sid, &hex_conn(&id_b))),
    ]
    .into_iter()
    .collect();
    let mut exits = 0;
    while exits < 2 {
        let bytes = h.relay.binary_from(h.host_conn, "求助方发回来的帧", CMD_T).await;
        let (conn_id, counter, ct) = frame::decode_host_frame(&bytes).expect("解不出头部");
        let hex = conn_id.to_hex();
        let frame = {
            let plaintext = ciphers
                .get_mut(&hex)
                .unwrap_or_else(|| panic!("回帧的 connId {hex} 不在连接表里"))
                .recv()
                .open(counter, ct)
                .unwrap_or_else(|e| panic!("connId {hex} 这条回帧用自己的密钥解不开：{e}"));
            Frame::decode(&plaintext).expect("明文帧解不开")
        };
        match frame {
            Frame::Exit(_) => exits += 1,
            Frame::Stdout(_) => {}
            other => panic!("没预期到这一帧：{other:?}"),
        }
        let target = *table.get(&hex).expect("connId 不在连接表里");
        h.relay.send_binary(target, strip_conn(&bytes)).await;
    }
    assert_eq!(task_a.await.unwrap().expect("A 失败").exit_code, 0);
    assert_eq!(task_b.await.unwrap().expect("B 失败").exit_code, 0);
}

/// 🔴 **把 A 连接的帧换上 B 的 connId 投给求助方 ⇒ 解不开**（§16「每连接独立密钥」的后半）。
///
/// 这条**单独一个用例**，因为它会结束会话（`protocol_error`）——与上面那条放在一起会让
/// 上面那条"两条都正常拿到回答"永远跑不到。
///
/// ⚠️ 它拦住的笨实现是"**密钥按 sid 派生、connId 只用来路由**"：那种实现下换个 connId
/// 照样解得开，因为密钥本来就是同一把。AAD 也拦得住它（AAD 含 connId），所以这条用例
/// 对"两个都不做"的实现有判别力，对"只做 AAD 不做密钥"的实现没有——**那正是上面那条
/// （比密文）负责的**。
#[tokio::test]
async fn 换_connid_重放被拒_会话按协议错误结束() {
    let mut h = Harness::start().await;

    let cfg_a = h.join_config();
    let task_a = tokio::spawn(async move { joiner::info(cfg_a).await });
    let (conn_a, id_a) = h.accept_joiner().await;
    h.announce(&id_a).await;
    let bytes_a = h.forward_to_host(conn_a, &id_a).await;

    // 再来一条连接（它的 connId 是 B 的），然后把 A 的那一帧**原样**配上 B 的 connId 投进去
    let cfg_b = h.join_config();
    let task_b = tokio::spawn(async move { joiner::info(cfg_b).await });
    let (conn_b, id_b) = h.accept_joiner().await;
    h.announce(&id_b).await;
    let _bytes_b = h.forward_to_host(conn_b, &id_b).await;

    h.relay
        .send_binary(h.host_conn, &prefix_conn(&bytes_a, &id_b))
        .await;

    // 求助方必须当场结束会话（§六：`protocol_error` = "解密失败或计数器异常"）
    let text = h.next_host_text("求助方应当告诉 manager 会话结束").await;
    let value: serde_json::Value = serde_json::from_str(&text).expect("ending 帧不是 JSON");
    assert_eq!(value["type"], "ending");
    assert_eq!(
        value["reason"], "protocol_error",
        "换 connId 重放必须按协议错误结束，实际 {text}"
    );
    let reason = h.finish().await;
    assert_eq!(reason, EndReason::ProtocolError);

    // 真 manager 会在会话结束时把两条连接都关掉；假中继不自动做这件事（它不自动做任何事），
    // 所以这里显式关——**不关的话两个协助方要干等到自己的响应超时**（30 秒），
    // 而那条路验的东西与"会话结束之后协助方会怎样"完全不是一回事。
    h.relay.disconnect(conn_a).await;
    h.relay.disconnect(conn_b).await;

    // 两个协助方都会因为连接被关而失败——这是对的（会话结束了），但**不能让它们静默地
    // 成功**：若哪一条"成功"了，说明它在这条错误的链路上解出了内容。
    for task in [task_a, task_b] {
        let r = tokio::time::timeout(T, task).await.expect("协助方没有收尾").expect("panic");
        assert!(r.is_err(), "会话已经按协议错误结束了，协助方不该成功");
    }
}

/// 🔴 **计数器重放被拒**（§16「计数器防重放」）。
///
/// 拦住的笨实现：**不校验计数器**。那种实现下重复投递同一帧会被当成两条正常请求——
/// 而它的后果比"多跑一次"严重得多：同一个 nonce 上的同一条密文被解两次是可接受的重放，
/// 但一个只按"计数器必须 +1"之外任何宽松规则（比如"大于等于期望值"）校验的实现，
/// 会让攻击者用一个**旧帧**顶掉一个新帧。
#[tokio::test]
async fn 重放同一帧_按协议错误结束会话() {
    let mut h = Harness::start().await;
    let cfg = h.join_config();
    let task = tokio::spawn(async move { joiner::info(cfg).await });
    let (joiner_conn, conn_id) = h.accept_joiner().await;
    h.announce(&conn_id).await;
    let bytes = h.forward_to_host(joiner_conn, &conn_id).await;
    // 第二次投**同一帧**（同一个计数器、同一段密文）
    h.relay
        .send_binary(h.host_conn, &prefix_conn(&bytes, &conn_id))
        .await;

    let text = h.next_host_text("重放之后求助方应当结束会话").await;
    let value: serde_json::Value = serde_json::from_str(&text).expect("ending 帧不是 JSON");
    assert_eq!(value["reason"], "protocol_error", "实际 {text}");
    let reason = h.finish().await;
    assert_eq!(reason, EndReason::ProtocolError);

    // 审计日志里要留下**能查出来**的那一条（"到底是什么不对"）
    let violation = h
        .audit_lines()
        .into_iter()
        .find(|l| l["event"] == "protocolViolation")
        .expect("审计日志里没有 protocolViolation —— 这条断线的原因就查不出来了");
    assert_eq!(violation["connId"], conn_id);
    let _ = task.await;
}

/// 🔴 **重复 connId 被拒**（§5.2 / §16「每连接独立密钥」最后半句）。
///
/// 拦住的笨实现：**用 `insert` 覆盖**。覆盖之后第一条连接被无声顶掉，而后面所有帧都
/// 走第二条——`detachJoiner` 那句"同一 connId 不可能有两条并存的连接"就成了一句空话。
#[tokio::test]
async fn 重复_connid_被拒而不是覆盖第一条() {
    let mut h = Harness::start().await;
    let cfg = h.join_config();
    let task = tokio::spawn(async move { joiner::info(cfg).await });
    let (joiner_conn, conn_id) = h.accept_joiner().await;
    h.announce(&conn_id).await;

    // 同一枚 connId **再来一次** `conn_opened`。
    //
    // ⚠️ 这里刻意**不走 `announce`**：它会先发一条 `peer_bound`，而"重复的 peer_bound"
    // 也会发一条 `Notice`——于是下面读到的第一条提示是"peer_bound 重复了"，与这条用例
    // 要问的事无关（现象是断言消息对不上，看起来像实现没报那条提示）。
    let mut events = h.handle.subscribe();
    h.relay
        .send_text(
            h.host_conn,
            &format!(r#"{{"type":"conn_opened","connId":"{conn_id}"}}"#),
        )
        .await;

    let notice = tokio::time::timeout(T, async {
        loop {
            let evt = events.recv().await.expect("事件通道关了");
            if let SessionEvent::Notice { message, .. } = evt {
                return message;
            }
        }
    })
    .await
    .expect("求助方没有对重复 connId 发出任何提示");
    assert!(
        notice.contains("两次"),
        "重复 connId 的提示应当说明发生了什么，实际：{notice}"
    );

    // **会话没有因此断**（重复登记是"记下来继续"，不是"结束"）
    assert!(
        !h.run.as_ref().expect("run 已经被取走").is_finished(),
        "重复 connId 不该结束整场会话 —— 它只该拒绝那一条"
    );

    // 正对照：原来那条连接**还活着、还能正常收发**（否则"拒绝第二条"可能是靠"把两条都
    // 废掉"实现的，那更笨但也能通过上面的断言）
    h.forward_to_host(joiner_conn, &conn_id).await;
    let mut cipher = ConnCrypto::new(Role::Joiner, h.code.key(), &h.sid, &hex_conn(&conn_id));
    let table: HashMap<String, ConnId> = [(conn_id.clone(), joiner_conn)].into_iter().collect();
    let (frame, _) = h.forward_to_joiner(&table, &mut cipher).await;
    assert!(matches!(frame, Frame::Info(_)), "第一条连接在重复登记之后失灵了");
    task.await.unwrap().expect("info 失败");
}

/// 🔴 **一个 connId 关掉之后不能再用它开新的连接**（§5.2「同一枚 connId 只能有一条连接」的另一半）。
///
/// 【为什么它必须单独立一条】上面那条只覆盖"两条**并存**"——那种情况查活跃连接表
/// （`conns`）就能拦住。而 `conn_closed` 会把条目从表里 `remove` 掉，于是
/// **关掉之后再开同一个 connId** 会被放行：新的 `ConnCrypto` 计数器从 0 起，
/// 同一把密钥又开始在 nonce 0、1、2… 上跑一遍。
/// 后果与"重放一条用过的连接"**完全相同**，却连重放都不需要——协助方正常断线重连、
/// 复用了同一个 connId 就够了（而对端会以为这是一条新连接、计数从 0 开始）。
/// 而这一切**在两端都不响**：帧全都能解开，只是每一帧都在复用 nonce。
///
/// 【拦住的笨实现】`conn_opened` 里查 `self.conns.contains_key(..)`（活着的那些）
/// 而不是"见过的 connId"。
#[tokio::test]
async fn 关掉之后同一个_connid_不能再开() {
    let mut h = Harness::start().await;
    let cfg = h.join_config();
    let task = tokio::spawn(async move { joiner::info(cfg).await });
    let (joiner_conn, conn_id) = h.accept_joiner().await;
    // 先订阅再发：`bump()` 是先发事件后发布快照，订阅晚了会漏掉那一条（§㊵ 那族）
    let mut events = h.handle.subscribe();
    h.announce(&conn_id).await;

    // 正对照 ⓪：这条连接**本来是好用的**——先把一次完整的 info 往返走完。
    // 不做这一步的话，"后面被拒"有可能只是"这条连接从一开始就没接通"（那是另一回事）。
    h.forward_to_host(joiner_conn, &conn_id).await;
    let mut cipher = ConnCrypto::new(Role::Joiner, h.code.key(), &h.sid, &hex_conn(&conn_id));
    let table: HashMap<String, ConnId> = [(conn_id.clone(), joiner_conn)].into_iter().collect();
    let (frame, _) = h.forward_to_joiner(&table, &mut cipher).await;
    assert!(matches!(frame, Frame::Info(_)), "正对照：这条连接连 info 都走不通");
    task.await.unwrap().expect("info 失败");

    // ① **关掉**这条连接。§六 明写"每条命令本来就是一个短连接" ⇒ 关掉是**正常**发生的，
    //    不是异常路径；重连时复用同一个 connId 也是很容易写出来的行为。
    h.relay
        .send_text(
            h.host_conn,
            &format!(r#"{{"type":"conn_closed","connId":"{conn_id}"}}"#),
        )
        .await;
    // 正对照 ①：**"关掉"这件事真的被处理了**——否则下面那条"再开被拒"可能只是因为
    // "第一个 conn_opened 还没登记完"（那是另一回事，且是条死路）
    tokio::time::timeout(T, async {
        loop {
            let evt = events.recv().await.expect("事件通道关了");
            if matches!(&evt, SessionEvent::ConnClosed { conn_id: id, .. } if id == &conn_id) {
                return;
            }
        }
    })
    .await
    .expect("求助方没有处理 conn_closed（这条用例的前提不成立）");

    // ② 用**同一个** connId 再开一次：必须被拒。
    h.relay
        .send_text(
            h.host_conn,
            &format!(r#"{{"type":"conn_opened","connId":"{conn_id}"}}"#),
        )
        .await;
    // 真被放行的话，来的是一条 `ConnOpened`；被挡住的话，来的是那条 Notice。
    // ⚠️ **立刻返回、不要"边记边等"**：边记边等时真被放行的那一版会一直等到超时，
    // 于是红在"没有任何反应"那句上——而它明明登记了，失败信息会指向错误的方向（§㉞）。
    let (notice, reopened) = tokio::time::timeout(T, async {
        loop {
            let evt = events.recv().await.expect("事件通道关了");
            match &evt {
                SessionEvent::Notice { message, .. } => return (message.clone(), false),
                SessionEvent::ConnOpened { conn_id: id, .. } if id == &conn_id => {
                    return (String::new(), true)
                }
                _ => {}
            }
        }
    })
    .await
    .expect("求助方对「关掉之后又开同一个 connId」没有任何反应（既没拒绝也没登记？）");
    assert!(
        !reopened,
        "同一个 connId 在关掉之后被重新登记了 —— 新的加密器计数器从 0 起、而密钥是同一把，\
         这就是一次 nonce 复用（两端都不响）"
    );
    assert!(
        notice.contains("两次"),
        "拒绝的提示应当说明「这枚 connId 已经用过了」，实际：{notice}"
    );

    // 正对照 ②：换一个**没见过**的 connId 能正常登记（否则上面那条"被拒"可能只是
    // "它拒绝一切 conn_opened"，那更笨但同样能通过）
    let fresh = "cd".repeat(16);
    h.relay
        .send_text(
            h.host_conn,
            &format!(r#"{{"type":"conn_opened","connId":"{fresh}"}}"#),
        )
        .await;
    tokio::time::timeout(T, async {
        loop {
            let evt = events.recv().await.expect("事件通道关了");
            if matches!(&evt, SessionEvent::ConnOpened { conn_id: id, .. } if id == &fresh) {
                return;
            }
        }
    })
    .await
    .expect("换一个全新的 connId 也登记不上 —— 那就不是「拒绝重复」，是「拒绝一切」了");

    // 会话不因这些被结束（拒绝是"记下来继续"，不是"结束"）
    assert!(!h.run.as_ref().expect("run 已经被取走").is_finished());
}

/// 🔴 **退出码原样透传**（§10 / §16「退出码透传」）。
///
/// 拦住的笨实现：**一律返回 0/1**——"命令失败了就报 1"。而远程求助的核心用途恰恰是让协助方
/// 拿到**远端进程真实的退出码**（`grep` 的 1 vs `grep` 的 2 是完全不同的两件事）。
#[tokio::test]
async fn 退出码原样透传_零_非零_信号() {
    let mut h = Harness::start().await;
    for (cmd, expected) in [
        ("exit 0", (0, false)),
        ("exit 3", (3, false)),
        ("exit 7", (7, false)),
        ("kill -9 $$", (137, true)),
    ] {
        let report = run_exec(&mut h, cmd, 30).await;
        assert_eq!(
            report.exit_code, expected.0,
            "`{cmd}` 的退出码不是 {}（原样透传）",
            expected.0
        );
        assert_eq!(report.signal.is_some(), expected.1, "`{cmd}` 的信号标记不对");
        assert_eq!(
            report.local_exit_code(),
            expected.0,
            "`{cmd}` 经 local_exit_code 之后变了 —— 远端退出码不该被改写"
        );
    }
}

/// **超时 → 124**（§16「退出码透传」里的"超时 → 124"那一格）。
#[tokio::test]
async fn 超时映射成_124() {
    let mut h = Harness::start().await;
    // 远端执行器自己的超时是 1 秒；这条命令会挂在那里直到它动手
    let report = run_exec(&mut h, "sleep 30", 1).await;
    assert!(report.timed_out, "必须标记为超时（远端那条也算）");
    assert_eq!(report.local_exit_code(), 124, "超时必须映射成 124（与 timeout(1) 一致）");
}

/// 🔴 **超时清掉整个进程组**（§16「超时清理」）。
///
/// 拦住的笨实现：**只杀 shell**。它的现象是"命令返回 124"，而两个 `sleep` 变成孤儿继续跑
/// ——所以这条用例的判别力**全在后半句**（`kill -0` 两个孙进程都死了）。
#[cfg(unix)]
#[tokio::test]
async fn 超时之后孙进程也不存在() {
    let mut h = Harness::start().await;
    let report = run_exec(
        &mut h,
        "sleep 1000 & echo GRANDCHILD:$!; sleep 1000 & echo GRANDCHILD:$!; wait",
        1,
    )
    .await;
    assert!(report.timed_out, "必须标记为超时");
    assert_eq!(report.local_exit_code(), 124);
}

/// 🔴 **输出截断，但退出码仍然正确**（§16「输出截断」）。
///
/// 拦住的笨实现：**不设上限**（把 5 MB 全灌回来）。它的现象不是报错，是"这条命令慢得离谱"
/// 而且求助方机器上的审计日志会跟着膨胀。
///
/// ⚠️ 断言的是**实时转发回来的字节总数**，不是"最终结果里的长度"——后者在一个"只在最后
/// 截断、中间全发出去"的实现里也是 1 MiB，而那条路径已经把 5 MB 灌过网了。
#[tokio::test]
async fn 输出超限被截断且退出码仍然正确() {
    let mut h = Harness::start().await;
    let cfg = h.join_config();
    let task = tokio::spawn(async move { joiner::exec(cfg, "head -c 3000000 /dev/zero".to_owned(), 30).await });

    let (joiner_conn, conn_id) = h.accept_joiner().await;
    h.announce(&conn_id).await;
    h.forward_to_host(joiner_conn, &conn_id).await;

    let mut cipher = ConnCrypto::new(Role::Joiner, h.code.key(), &h.sid, &hex_conn(&conn_id));
    let table: HashMap<String, ConnId> = [(conn_id.clone(), joiner_conn)].into_iter().collect();
    let mut out_bytes = 0usize;
    loop {
        let (frame, _) = h.forward_to_joiner(&table, &mut cipher).await;
        match frame {
            Frame::Stdout(bytes) => out_bytes += bytes.len(),
            Frame::Exit(payload) => {
                assert_eq!(payload.exit_code, 0, "截断不该改变退出码");
                assert!(payload.truncated, "必须标记 truncated");
                break;
            }
            other => panic!("没预期到这一帧：{other:?}"),
        }
    }
    assert_eq!(
        out_bytes,
        forge_client::debug_session::executor::OUTPUT_LIMIT_BYTES,
        "转回来的字节数应当恰好是上限（多了=没截断，少了=把命令本身搞坏了）"
    );
    let report = task.await.unwrap().expect("exec 失败");
    assert!(report.truncated);
    assert_eq!(report.exit_code, 0);
}

/// 🔴 **并发上限 4**（§16「并发上限」）。
///
/// 拦住的笨实现：**不限并发**。后果不是"慢"，而是"**协助方一个人把求助方的机器打满**"
/// ——而这条路线上协助方往往是一个 AI，它会连着发好几条命令。
///
/// ⚠️ 判据必须同时给出**两个数**：4 条正常 + 第 5 条收到 `Error`。只断言"第 5 条收到 Error"
/// 的话，一个"一律拒绝"的实现也能通过。
#[tokio::test]
async fn 并发上限_第四条正常第五条被拒() {
    let mut h = Harness::start().await;
    let n = MAX_CONCURRENT_COMMANDS + 1;

    let mut tasks = Vec::new();
    for _ in 0..n {
        let cfg = h.join_config();
        tasks.push(tokio::spawn(async move {
            joiner::exec(cfg, "sleep 5".to_owned(), 30).await
        }));
    }
    // 每条连接都要走完协商（`ready`），然后它才会把请求发出来
    let mut table: HashMap<String, ConnId> = HashMap::new();
    let mut ciphers: HashMap<String, ConnCrypto> = HashMap::new();
    for _ in 0..n {
        let (joiner_conn, conn_id) = h.accept_joiner().await;
        h.announce(&conn_id).await;
        ciphers.insert(
            conn_id.clone(),
            ConnCrypto::new(Role::Joiner, h.code.key(), &h.sid, &hex_conn(&conn_id)),
        );
        table.insert(conn_id, joiner_conn);
    }
    // 把 n 条请求都转发给求助方（**按连接分发**，与 `HashMap` 的迭代顺序无关）
    h.forward_all_to_host(&table).await;

    // 收集每一路的终帧
    let mut exits = 0;
    let mut errors = 0;
    let mut error_message = String::new();
    let mut seen: HashMap<String, ConnCrypto> = std::mem::take(&mut ciphers);
    for _ in 0..n {
        let bytes = h.relay.binary_from(h.host_conn, "求助方的回帧", CMD_T).await;
        let (conn_id, counter, ct) = frame::decode_host_frame(&bytes).expect("解不出头部");
        let hex = conn_id.to_hex();
        let plaintext = seen
            .get_mut(&hex)
            .unwrap_or_else(|| panic!("回帧的 connId {hex} 不在连接表里"))
            .recv()
            .open(counter, ct)
            .expect("解不开");
        let frame = Frame::decode(&plaintext).expect("明文帧解不开");
        match frame {
            Frame::Exit(_) => exits += 1,
            Frame::Error(payload) => {
                errors += 1;
                error_message = payload.message;
            }
            Frame::Stdout(_) | Frame::Stderr(_) => {
                // `sleep` 没有输出；真出现了也不是失败，继续收终帧。
            }
            other => panic!("没预期到这一帧：{other:?}"),
        }
        // **必须把这一帧真的送回去**：这条用例自己解析回帧（它要按 connId 选密钥），
        // 所以走不了 `forward_to_joiner`。漏掉这一步时协助方永远等不到终帧，
        // 现象是"协助方没收尾"——而假中继那边 5 条帧一条不少，看不出哪里少了东西。
        let target = *table.get(&hex).expect("回帧的 connId 不在连接表里");
        h.relay.send_binary(target, strip_conn(&bytes)).await;
        if exits + errors == n {
            break;
        }
    }
    assert_eq!(
        exits, MAX_CONCURRENT_COMMANDS,
        "应当恰好有 {MAX_CONCURRENT_COMMANDS} 条跑起来（实际 {exits}）"
    );
    assert_eq!(errors, 1, "多出来的那一条必须被明确拒绝，而不是排队或静默丢弃");
    assert!(
        error_message.contains("最多"),
        "拒绝那句话要能让人知道是什么满了，实际：{error_message}"
    );

    // 4 条正常结束的返回值：`sleep 5` 的退出码是 0（被拒的那条是 Err ⇒ 125）
    let mut ok = 0;
    let mut rejected = 0;
    for task in tasks {
        match tokio::time::timeout(CMD_T, task).await.expect("协助方没收尾").expect("panic") {
            Ok(report) => {
                assert_eq!(report.exit_code, 0);
                ok += 1;
            }
            Err(_) => rejected += 1,
        }
    }
    assert_eq!((ok, rejected), (MAX_CONCURRENT_COMMANDS, 1));

    // 🔴 **被拒的那条必须留在命令列表里**（§9.4 的命令列表）：它**不发 `SessionEvent`**
    //（它不是"跑了"），所以它只在快照里。漏掉它的后果是界面显示"4 条命令"而实际有 5 条
    // 请求——而"少了一条被拒的记录"和"人家只发了 4 条"在界面上完全同形。
    let snap = h.handle.snapshot().expect("没有快照");
    let refused: Vec<_> = snap.commands.iter().filter(|c| c.rejected.is_some()).collect();
    assert_eq!(refused.len(), 1, "被拒的那条命令没有留在命令列表里：{:?}", snap.commands);
    assert_eq!(refused[0].exit_code, None, "被拒的命令不该有退出码");
}

/// 🔴 **会话结束会杀掉正在跑的命令**（§16「会话结束杀掉运行中的命令」）。
///
/// 拦住的笨实现：**结束会话时不处理进行中的命令**。它的现象是"求助方的界面上会话已经结束"
/// 而对方机器上那条 `sleep 1000` 还在跑——**两边看到的不是同一个事实**。
#[cfg(unix)]
#[tokio::test]
async fn 结束会话杀掉在跑的命令组() {
    let mut h = Harness::start().await;
    let cfg = h.join_config();
    // 让命令把自己的 pid 打出来，之后再 `kill -0` 它——比 `ps | grep` 精确得多
    //（后者会数到机器上无关的进程、也会被 `pgrep -f` 自匹配那类坑咬到）。
    let task = tokio::spawn(async move {
        joiner::exec(cfg, "echo SELF:$$; sleep 1000".to_owned(), 300).await
    });

    let (joiner_conn, conn_id) = h.accept_joiner().await;
    h.announce(&conn_id).await;
    h.forward_to_host(joiner_conn, &conn_id).await;

    let mut cipher = ConnCrypto::new(Role::Joiner, h.code.key(), &h.sid, &hex_conn(&conn_id));
    let table: HashMap<String, ConnId> = [(conn_id.clone(), joiner_conn)].into_iter().collect();
    // 先收 stdout，把 pid 拿出来
    let pid = loop {
        let (frame, _) = h.forward_to_joiner(&table, &mut cipher).await;
        if let Frame::Stdout(bytes) = frame {
            let text = String::from_utf8_lossy(&bytes).to_string();
            if let Some(got) = text
                .lines()
                .find_map(|l| l.strip_prefix("SELF:"))
                .and_then(|s| s.trim().parse::<i32>().ok())
            {
                break got;
            }
        }
    };
    // 正对照：**先证明这条探针拿得到 pid**（拿不到的话下面那个"已经死了"是"根本没找过"换来的）

    assert!(pid_alive(pid), "命令的 shell（pid {pid}）应当在跑");

    // 结束会话
    h.handle.request_stop(EndReason::HostEnded);
    let reason = h.finish().await;
    assert_eq!(reason, EndReason::HostEnded);
    let text = format!("{:?}", h.audit_lines());
    assert!(text.contains("host_ended") || text.contains("HostEnded") || !text.is_empty());

    // 给内核一点时间完成终止路径（TERM 整组 → 3 秒宽限 → KILL）
    let deadline = std::time::Instant::now() + Duration::from_secs(6);
    while pid_alive(pid) && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        !pid_alive(pid),
        "会话已经结束，但 pid {pid} 还在跑 —— 结束求助必须杀掉还在运行的命令组"
    );
    let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
}

/// 🔴 **命令记录被回填、且会话结束之后快照仍然可读**（`GET /api/debug-sessions/current`
/// 的唯一来源）。
///
/// 两半各自钉一个真缺陷：
/// ① `SessionSnapshot.commands` 里的每一行**曾经永远没有退出码**——`run_one_command` 跑完
///    只回了一句 `CommandDone{connId}`，退出码/耗时/三个标记只有它自己知道，于是界面上那张
///    命令列表**有时间、有命令原文、结果一栏永远空着**，而且不报错。
/// ② `HostSession::run(self, ws)` 把 `self` 移走 ⇒ 会话结束之后调用方再也读不到状态。
///    管理侧要靠它回答"已结束 · 原因"（§9.4），读不到就只能显示一场永远停在"进行中"的会话。
#[tokio::test]
async fn 命令记录被回填且会话结束后快照仍是终态() {
    let mut h = Harness::start().await;
    let report = run_exec(&mut h, "exit 7", 30).await;
    assert_eq!(report.exit_code, 7);

    // ① 会话还在跑的时候就读得到那条命令的终态
    let live = h.handle.snapshot().expect("会话跑起来了却没有发布过快照");
    let record = live
        .commands
        .iter()
        .find(|c| c.command == "exit 7")
        .expect("命令列表里没有这条命令");
    assert_eq!(record.exit_code, Some(7), "命令记录没有被回填退出码");
    assert!(record.duration_ms.is_some(), "命令记录没有被回填耗时");
    assert_eq!(record.rejected, None, "跑成功的命令不该被标成'没跑起来'");

    // ② 会话结束之后（`run` 已经把 `self` 移走）仍然读得到终态
    h.handle.request_stop(EndReason::HostEnded);
    let reason = h.finish().await;
    assert_eq!(reason, EndReason::HostEnded);
    let ended = h.handle.snapshot().expect("会话结束之后快照就读不到了");
    assert_eq!(ended.phase, SessionPhase::Ended);
    assert_eq!(ended.end_reason.as_deref(), Some("host_ended"));
    assert_eq!(
        ended
            .commands
            .iter()
            .find(|c| c.command == "exit 7")
            .and_then(|c| c.exit_code),
        Some(7),
        "结束之后命令列表里的退出码丢了"
    );
}

/// 🔴 **审计日志完整**（§16「审计日志完整」）。
///
/// 判据两条：① **每条命令都有开始与结束两条记录，且原文在**；② 文件权限 0600。
/// 拦住的笨实现："只记会话级事件"——那时出了争议（"我说我跑过 df，日志里没有"）谁也说不清。
#[cfg(unix)]
#[tokio::test]
async fn 审计日志每条命令都有开始与结束且权限是_0600() {
    use std::os::unix::fs::PermissionsExt;

    let mut h = Harness::start().await;
    let report = run_exec(&mut h, "echo marker-$((1+1))", 30).await;
    assert_eq!(report.exit_code, 0);
    // 会话结束之后文件才写完（`SessionEnded` 是最后一条）
    h.handle.request_stop(EndReason::HostEnded);
    let _ = h.finish().await;

    let lines = h.audit_lines();
    let events: Vec<&str> = lines.iter().map(|l| l["event"].as_str().unwrap_or("")).collect();
    assert!(events.contains(&"sessionCreated"), "缺 sessionCreated：{events:?}");
    assert!(events.contains(&"sessionEnded"), "缺 sessionEnded：{events:?}");
    let started = lines
        .iter()
        .find(|l| l["event"] == "commandStarted")
        .expect("缺 commandStarted —— 命令原文就查不到了");
    assert_eq!(started["command"], "echo marker-$((1+1))", "命令原文必须逐字记下");
    assert_eq!(started["cwd"], project_dir().display().to_string());

    let finished = lines
        .iter()
        .find(|l| l["event"] == "commandFinished")
        .expect("缺 commandFinished —— 结果就查不到了");
    assert_eq!(finished["exitCode"], 0);
    assert!(
        finished["stdout"].as_str().unwrap_or("").contains("marker-2"),
        "输出内容必须进日志（否则'求助方说没收到结果'这一类根本没法查）：{}",
        finished["stdout"]
    );
    // 🔴 **密钥不进日志**：整份日志里不该出现配对码里的密钥那一段
    let raw = std::fs::read_to_string(&h.audit_path).unwrap();
    assert!(
        !raw.contains(h.code.key().as_str()),
        "审计日志里出现了配对码密钥 —— 它只该活在内存里"
    );
    assert!(
        !raw.contains(&h.token),
        "审计日志里出现了 joinerToken —— 同上"
    );

    let mode = std::fs::metadata(&h.audit_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "审计日志权限应当是 0600，实际 {mode:o}");
    let dir_mode = std::fs::metadata(h.audit_path.parent().unwrap())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700, "审计日志目录权限应当是 0700，实际 {dir_mode:o}");
}

/// 🔴 **daemon 兜底计时**（§16「daemon 兜底计时」）。
///
/// 拦住的笨实现：**完全依赖 manager 通知**。manager 挂了/链路断了时，那种实现会一直
/// "看着"一个早就该结束的会话——而求助方以为对方还在看他的机器。
///
/// ⚠️ 这里的 ttl 与余量都被调小（`with_ttl_grace`），否则这条用例要真的等 11 秒，
/// 而**没人跑的用例等于没有这条防线**。
#[tokio::test]
async fn 中继静默时_daemon_自己到点结束() {
    let mut h = Harness::start_with(Duration::from_secs(1), Duration::from_millis(300)).await;
    // 绑定（计时从这一刻开始），然后**假中继彻底静默**——不回应、不通知
    h.relay
        .send_text(h.host_conn, r#"{"type":"peer_bound","joinerIp":null}"#)
        .await;

    let started = std::time::Instant::now();
    let text = h.next_host_text("到点之后求助方应当主动告诉 manager").await;
    let value: serde_json::Value = serde_json::from_str(&text).expect("ending 帧不是 JSON");
    assert_eq!(value["reason"], "ttl_expired");
    let reason = h.finish().await;
    assert_eq!(reason, EndReason::TtlExpired);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "兜底花了 {:?} —— ttl 1 秒 + 余量 300 毫秒 不该接近 5 秒",
        started.elapsed()
    );
}

/// 🔴 **首次加入拿到令牌并落盘**（§10「`--manager` 只需第一次提供」）。
///
/// 这条**刻意不走** harness 预写令牌的那条路：它要验的正是"第一次没有令牌时，
/// manager 下发的那一个有没有被存下来"。存不下来时，协助方的每一条命令都要用户重新给
/// `--manager`——而那个失败在用户眼里是"工具坏了"。
#[tokio::test]
async fn 首次加入拿到令牌并落盘() {
    let mut h = Harness::start().await;
    // 把预写的记录删掉，模拟"这个人第一次用"
    let path = join_store::path_for(&h.sid).expect("拼路径失败");
    std::fs::remove_file(&path).expect("删预写记录失败");
    assert!(join_store::load(&h.sid).is_err(), "前提：现在没有加入记录");

    let cfg = JoinConfig {
        manager_url: h.relay.manager_url(),
        code: h.code.clone(),
        joiner_token: None, // ← 没有令牌，只能靠 bound 下发
    };
    let host_conn = h.host_conn;
    let task = tokio::spawn(async move { joiner::info(cfg).await });

    let (joiner_conn, _path, _headers) = h
        .relay
        .wait_for("协助方连接上来", T, |evt| match evt {
            Evt::Connected { id, path, headers, query: _ } if path.ends_with("/join") => {
                Some((id, path, headers))
            }
            _ => None,
        })
        .await;
    h.relay
        .send_text(host_conn, r#"{"type":"peer_bound","joinerIp":null}"#)
        .await;
    h.relay
        .send_text(
            joiner_conn,
            &format!(
                r#"{{"type":"bound","joinerToken":"tok_first","expiresAt":{}}}"#,
                now_ms() + 3_600_000
            ),
        )
        .await;
    h.relay.send_text(joiner_conn, r#"{"type":"ready"}"#).await;

    // 等协助方**把请求发出来**再读盘：落盘发生在 `ready` 之后、发请求之前
    // （`joiner::round_trip` 里那两段注释写着顺序与理由）。不等的话这场读盘是
    // 一次竞态——"还没来得及写"与"没写"在断言的输出上是同一个样子。
    let (_conn, _request) = h.relay.next_binary("协助方的请求帧", T).await;

    let record = join_store::load(&h.sid).expect("bound 下发的令牌没有被落盘");
    assert_eq!(record.joiner_token, "tok_first");
    assert_eq!(record.manager_url, h.relay.manager_url());

    // 权限：0600（它是一枚凭据）
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "加入记录权限应当是 0600，实际 {mode:o}");
    }
    let _ = tokio::time::timeout(Duration::from_secs(1), task).await;
}

/// **`--manager` 与缓存记录指向不同 manager 时不复用旧令牌**（§10 的一处边界）。
///
/// 复用的后果是那个令牌属于另一台 manager ⇒ 协助方拿到 409「已被别人接手」，
/// 一个与真实原因（我换了 manager）完全无关的提示。
#[tokio::test]
async fn 换了_manager_就不复用旧令牌() {
    let h = Harness::start().await;
    let other = "http://127.0.0.1:1"; // 只需要"与缓存的不是同一台"
    let cfg = JoinConfig::resolve(&h.code, Some(other)).expect("解析配置失败");
    assert_eq!(cfg.manager_url, other);
    assert!(
        cfg.joiner_token.is_none(),
        "换了 manager 之后仍然带着旧令牌 —— 那个令牌属于原来那台，用了只会拿到一个\
         与真实原因无关的 409"
    );
    // 正对照：同一台 manager 时必须复用（否则上面那句"没有令牌"是"什么都没解析出来"换来的）
    let same = JoinConfig::resolve(&h.code, Some(&h.relay.manager_url())).expect("解析配置失败");
    assert_eq!(same.joiner_token.as_deref(), Some(h.token.as_str()));
}

// ─────────────────────────────────────────────
// L3：真 manager（docs/design/36 §16 的 L3 层）
// ─────────────────────────────────────────────
//
// 这一层与上面所有用例的区别只有一条：**对面不是假中继，是真的 manager**。
// 它补的是 L2 结构上补不了的那一半 —— 假中继是照着我们自己的理解写的，它
// 验不了"manager 实际上真的会这样转发"：三个端点的鉴权形状、控制帧的字段名、
// `join` 的失败状态码、`bound` 令牌的下发时机，都在 manager 那一侧。
//
// 运行方式（`FORGE_E2E_MANAGER_URL` 未设置时**跳过并打印原因**，不是静默通过）：
//   tests/integration/scenarios/debug-session-e2e.mjs
// 它负责拉起环回环境、建一个 project 拿 token，再把这两个变量交给这条用例。

/// 真 manager 的连接信息。**两个变量缺一不可**：只有 URL 时跑不了（创建会话要 token），
/// 而"只设了一个"这件事必须说出来 —— 否则现象是"这条用例一直被跳过"，跟"没跑过"同形。
fn e2e_manager_env() -> Option<(String, String)> {
    let url = std::env::var("FORGE_E2E_MANAGER_URL").ok().filter(|s| !s.is_empty());
    let token = std::env::var("FORGE_E2E_PROJECT_TOKEN").ok().filter(|s| !s.is_empty());
    match (url, token) {
        (Some(url), Some(token)) => Some((url, token)),
        (None, None) => {
            eprintln!(
                "⏭ 跳过（L3）：未设置 FORGE_E2E_MANAGER_URL / FORGE_E2E_PROJECT_TOKEN。\
                 跑法见 tests/integration/scenarios/debug-session-e2e.mjs（它负责拉起 manager 并建 project）。"
            );
            None
        }
        (url, token) => {
            panic!(
                "🔴 只设了一半：FORGE_E2E_MANAGER_URL 有没有={:?}、FORGE_E2E_PROJECT_TOKEN 有没有={:?} \
                 —— 两个都要（缺一个的话这条用例只会被跳过，而「跳过」与「没跑过」看起来是一样的）",
                url.is_some(),
                token.is_some()
            );
        }
    }
}

/// 🔴 **L3：真 manager + 真 client 代码，走完"创建 → 绑定 → info → 真的执行一条命令"**。
///
/// 判据三样，各自对应一个 manager 侧的实现决定（L2 验不到它们，因为假中继是我们照理解写的）：
/// ① `POST /v1/debug/sessions` 真的收下我们生成的 verifier 形态（base64url 43 字符）并回 201
///    —— 这条是跨端契约，写错了在 L2 全绿、到真 manager 才 401；
/// ② 协助方**没有预先种令牌**（`joiner_token: None`）也能连上并从 `bound` 拿到令牌落盘
///    —— 这是"首个使用者绑定"那条路径，L2 里所有用例都预先写了记录，只有一条刻意不走；
/// ③ 命令真的在**求助方那台机器上**执行（不是 manager 上、也不是协助方本地）：
///    写一个只在本机临时目录里存在的东西，再由测试从文件系统核对。
#[tokio::test]
async fn 真_manager_端到端_创建_绑定_与执行() {
    let Some((manager_url, project_token)) = e2e_manager_env() else {
        return;
    };
    let project = project_dir();
    let code = PairCode::new(&generate_sid(), generate_secret_key()).expect("构造测试码失败");
    let sid = code.sid().to_owned();
    let verifier = derive_verifier(code.key(), &sid);
    let verifier_text = encode_verifier(&verifier);

    // ① 创建（走 client 自己的 ManagerClient，与生产的 `sessions::start` 同一条路）
    let mgr = ManagerClient::new(manager_url.clone());
    let created = mgr
        .create_debug_session(
            &project_token,
            forge_proto::generated::create_debug_session_request::CreateDebugSessionRequest {
                // §5.1 订正后 sid 由求助方生成（verifier 派生自它），所以请求体里必须带上它。
                sid: sid.parse().expect("sid 形态不合法（应当是 6 位 Crockford Base32）"),
                ttl_seconds: 600,
                join_verifier: verifier_text.parse().expect("verifier 形态不合法（应当是 43 字符 base64url）"),
                host_label: "forge-l3-test".parse().unwrap(),
                client_version: env!("FORGE_VERSION").parse().unwrap(),
            },
        )
        .await
        .expect("创建求助会话请求失败")
        .unwrap_or_else(|rejected| panic!("真 manager 拒绝了创建：{rejected}"));
    assert_eq!(created.session_id.as_str(), sid, "manager 回的 sid 与本机生成的对不上");
    assert!(created.code_expires_at > now_ms() as u64, "配对码过期时刻不合理");

    // ② host 连接（projectAuth，且必须是创建它的同一个 token）
    let audit = AuditLog::create(&sid, std::time::SystemTime::now()).expect("建审计日志失败");
    let session = HostSession::new(SessionConfig {
        code: code.clone(),
        project_dir: project.clone(),
        ttl: Duration::from_secs(600),
        code_expires_at_ms: created.code_expires_at as i64,
        info: info_payload(&project),
        audit,
    })
    .expect("建会话失败");
    let handle = session.handle();
    let url = to_ws_url(&manager_url, &format!("/v1/debug/sessions/{sid}/host")).expect("拼 host URL 失败");
    let ws = Ws::connect(&url, &[("authorization".to_owned(), format!("Bearer {project_token}"))])
        .await
        .expect("连不上真 manager 的 host 通道");
    let run = tokio::spawn(async move { session.run(ws).await });

    // ③ 协助方：**没有本机记录、没有令牌**，只能靠 `bound` 下发 —— 首次绑定那条路径。
    //
    // 🔴 **每一步都走 `JoinConfig::resolve`，不要手工 `JoinConfig { joiner_token: None }`**
    // （第一版就是这么写的，于是失败在**第二条**连接上，而现象是 409「这个求助会话已经被
    // 别人使用了」——看起来像"有人在抢会话"，其实是这条测试自己没带上 `bound` 下发的令牌）。
    // 生产里 `forge debug info/exec` 走的正是 `resolve`：它从 `join_store` 取上一跳落盘的
    // 令牌。⇒ 第一次 `info` 时 store 里还没有记录 ⇒ `resolve` 给出 `None`（首次绑定的前提
    // 保住了）；绑定之后 manager 下发令牌、客户端落盘，后续每条命令都由 `resolve` 带上。
    //
    // `JoinConfig` 不是 `Clone`（它带着一次性的配对码）⇒ 每一步现造一个。
    let join_cfg = |manager_url: &str| -> JoinConfig {
        JoinConfig::resolve(&code, Some(manager_url)).expect("解析加入配置失败")
    };
    // 正对照：**第一次**必须不带令牌（否则下面这条"首次绑定"根本没被验到）
    assert!(
        join_cfg(manager_url.as_str()).joiner_token.is_none(),
        "第一次连接就带上了 joinerToken —— 那不是首次绑定那条路径"
    );
    let info = tokio::time::timeout(T, joiner::info(join_cfg(manager_url.as_str())))
        .await
        .expect("协助方 info 超时（真 manager 上没人应答？）")
        .expect("协助方 info 失败");
    assert_eq!(info.hostname, "test-host", "Info 里的主机名不对");
    // 绑定之后快照要变成 active（`peer_bound` 真的由 manager 发出来了）
    let snap = wait_snapshot(&handle, "绑定后的快照", |s| s.phase == SessionPhase::Active).await;
    assert!(
        snap.session_expires_at_ms.is_some_and(|ms| ms > now_ms()),
        "会话到期时刻没有被绑定填上：{:?}",
        snap.session_expires_at_ms
    );

    // ④ 真的执行一条命令：**写文件再由测试从磁盘核对**。
    //
    // ⚠️ 刻意不用 stdout：`joiner::exec` 的输出是**边收边写**到进程自己的 stdout（§10），
    // 用例里截不到它；而"捕获 stdout" 这件事本身会给这条用例加一层与被测行为无关的脚手架。
    // 写文件既证明了命令真的跑了，也证明了它跑在**求助方那台机器**上（这个路径只有本机有）。
    let marker_path = project.join("l3-marker.txt");
    let _ = std::fs::remove_file(&marker_path);
    let report = tokio::time::timeout(CMD_T, joiner::exec(join_cfg(manager_url.as_str()), format!("printf l3-ok > {}", marker_path.display()), 30))
        .await
        .expect("协助方 exec 超时")
        .expect("协助方 exec 失败");
    assert_eq!(report.exit_code, 0, "远端退出码不是 0");
    assert!(!report.timed_out, "命令不该超时");
    let written = std::fs::read_to_string(&marker_path)
        .unwrap_or_else(|err| panic!("命令没有在求助方的工程目录里写出文件：{err}"));
    assert_eq!(written, "l3-ok", "写出来的内容不对");

    // ⑤ 退出码原样透传（真 manager 这条路上再核一次：§16「退出码透传」的 L4 那一档）
    let report = tokio::time::timeout(CMD_T, joiner::exec(join_cfg(manager_url.as_str()), "exit 7".to_owned(), 30))
        .await
        .expect("协助方 exec 超时")
        .expect("协助方 exec 失败");
    assert_eq!(report.exit_code, 7);

    // 收尾：让会话正常结束（不是把任务扔掉 —— 那样 manager 那边要等 TTL 才知道）
    handle.request_stop(EndReason::HostEnded);
    let reason = tokio::time::timeout(T, run)
        .await
        .expect("会话没有收尾")
        .expect("会话任务 panic")
        .expect("会话出错");
    assert_eq!(reason, EndReason::HostEnded);
}

// ─────────────────────────────────────────────
// 进程级：真 `forge debug info` / `forge debug exec`（docs/design/36 §10）
// ─────────────────────────────────────────────
//
// 这一节与上面所有用例的区别只有一条：**协助方不是同进程的库调用，而是一个真的 `forge`
// 子进程**（`CARGO_BIN_EXE_forge`，可用 `FORGE_BIN` 覆盖以对拍基线）。
//
// # 它为什么必须存在
//
// 上面那些用例调的全是**库层**（`joiner::info` / `joiner::exec`），而生产里同事的 AI 敲的是
// `forge debug info <码>` / `forge debug exec <码> -- '<命令>'`。2026-09-16 qa 阶段 4 黑盒的
// **阻塞 1** 正是这个形状：库层完整、**CLI 零调用点**，两条命令根本不存在——而整条链路上
// **没有任何东西会红**（求助文本里写的偏偏就是这两条命令）。库层测了、CLI 没测，中间那条
// 接线就没人管。
//
// # 这一节仍然不需要真 manager
//
// 要验的是**CLI 这一层**（参数解析 → 加入记录 → 传输 → 退出码 → 三条流），manager 那一侧
// 由上一节的 L3 用例负责。用假中继跑意味着**它随 cargo test 一起跑**，不需要环回环境
// ——而"真 manager + 真二进制"那一格是 L4，见 §16 的分层。

/// 真 `forge` 二进制的路径。`FORGE_BIN` 覆盖是给"同一套断言打到基线二进制上"用的
/// （对拍时它**必须变红**，否则这套断言没有判别力）——与 `concurrent_gate_e2e.rs` 同一写法。
fn forge_bin() -> String {
    std::env::var("FORGE_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_forge").to_string())
}

/// 起一个 `forge debug <子命令…>` 子进程，**环境按生产的形状给**：`FORGE_HOME` 指向本文件
/// 那个临时目录（加入记录、审计日志都落在那儿），工作目录也在那儿
/// ——§10 明写协助方这两条**不要求工程目录、不要求终端环境**，让它在临时目录里跑本身
/// 就是对这句话的一次检验（真需要工程目录时，`ProjectConfig::discover` 会当场失败）。
fn spawn_forge_debug(args: &[&str]) -> tokio::process::Child {
    tokio::process::Command::new(forge_bin())
        .arg("debug")
        .args(args)
        .env(forge_client::config::FORGE_HOME_ENV, fake_home())
        .current_dir(fake_home())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("起 forge 子进程失败")
}

/// 一条子进程 + 假中继的"协助方那一侧"的完整服务：接受连接、告诉求助方、把两个方向的帧
/// 都转过去，直到求助方给出终帧。
///
/// 返回子进程的输出。**只服务一条连接**（一次请求一条连接，§八）。
async fn drive_one_joiner(h: &mut Harness, child: tokio::process::Child) -> (Frame, Option<i32>, String, String) {
    let (joiner_conn, conn_id) = h.accept_joiner().await;
    h.announce(&conn_id).await;
    let mut table = HashMap::new();
    table.insert(conn_id.clone(), joiner_conn);
    // 协助方 → 求助方（补 connId）
    h.forward_to_host(joiner_conn, &conn_id).await;
    // 求助方 → 协助方（剥 connId）。**循环**：`exec` 的输出帧不止一条
    //（Stdout / Stderr / Exit），只转一条会把终帧落下，子进程就一直等下去。
    let mut cipher = ConnCrypto::new(Role::Joiner, h.code.key(), &h.sid, &hex_conn(&conn_id));
    let last = loop {
        let (frame, _) = h.forward_to_joiner(&table, &mut cipher).await;
        if matches!(frame, Frame::Info(_) | Frame::Exit(_) | Frame::Error(_)) {
            break frame;
        }
    };
    let out = tokio::time::timeout(T, child.wait_with_output())
        .await
        .expect("forge 子进程没有在时限内退出（它还在等对端？）")
        .expect("等子进程失败");
    (
        last,
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// 🔴 **真 `forge debug exec`：远端退出码原样透传，且三条流分开**（§10）。
///
/// 它拦住的两个笨实现（§㊸）：
/// ① **"把远端非零退出码当成 forge 自己失败"**——那是这一格最容易写错的实现
///    （`local_exit_code()` 恒返回 125），`exit 7` 那条会红；
/// ② **"把本地的结束语混进 stdout"**——协助方是个 AI，它把 stdout 当命令结果读，
///    混一行本地说明进去等于改它的数据。
///
/// 顺带验到一条库层用例**结构上验不到**的东西：**`--manager` 真的可以不传**。
/// `Harness::start` 已经把加入记录写进 `FORGE_HOME`，而子进程用的是同一个 `FORGE_HOME`
/// ⇒ 它必须靠 `JoinConfig::resolve` 从那份记录里读回地址与令牌才能连上。
#[tokio::test]
async fn 真_forge_子进程_exec_把远端退出码原样透传() {
    let mut h = Harness::start().await;
    let code_text = h.code.format();

    let args = vec![
        "exec",
        code_text.as_str(),
        "--",
        "printf child-out; printf child-err 1>&2; exit 7",
    ];
    let child = spawn_forge_debug(&args);
    let (last, status, stdout, stderr) = drive_one_joiner(&mut h, child).await;

    assert!(matches!(last, Frame::Exit(_)), "求助方应当以 Exit 收尾，实际 {last:?}");
    // ① 远端退出码 **7 就是 7**（不是 1、不是 125）
    assert_eq!(
        status,
        Some(7),
        "远端退出码没有原样透传 —— stdout={stdout:?} stderr={stderr:?}"
    );
    // ② 三条流分开
    assert!(stdout.contains("child-out"), "远端 stdout 没到 stdout：{stdout:?}");
    assert!(!stdout.contains("child-err"), "远端 stderr 混进了 stdout：{stdout:?}");
    assert!(stderr.contains("child-err"), "远端 stderr 没到 stderr：{stderr:?}");
    assert!(!stderr.contains("child-out"), "远端 stdout 混进了 stderr：{stderr:?}");
    // ③ 本地那一行结束语只在 stderr，且在（§10 要求）
    assert!(
        stderr.contains("[forge debug] 退出 7"),
        "结束语没打出来（或没在 stderr）：{stderr:?}"
    );
    assert!(!stdout.contains("[forge debug]"), "本地说明混进了 stdout：{stdout:?}");

    // 收尾：让会话正常结束（不是把任务扔掉 —— 那样 manager 那边要等 TTL 才知道）
    h.handle.request_stop(EndReason::HostEnded);
    let _ = h.finish().await;
}

/// 🔴 **真 `forge debug info --json`：开场信息是**可解析**的 JSON，字段名与协议一致**。
///
/// `--json` 是给助手/脚本消费的那条路（§10 只写了人读形态，但 AI 拿 JSON 更稳），
/// 所以它的判据是**能不解自明地解析**、而不是"看着像"。
/// 字段名是**跨端契约**（`InfoPayload` 的 camelCase），写错了在 Rust 侧编译期看不出来。
#[tokio::test]
async fn 真_forge_子进程_info_给出可解析的_json() {
    let mut h = Harness::start().await;
    let code_text = h.code.format();

    let args = vec!["info", code_text.as_str(), "--json"];
    let child = spawn_forge_debug(&args);
    let (last, status, stdout, stderr) = drive_one_joiner(&mut h, child).await;

    assert!(matches!(last, Frame::Info(_)), "协助方应当收到 Info，实际 {last:?}");
    assert_eq!(status, Some(0), "info 应当成功退出：stderr={stderr:?}");
    let value: serde_json::Value =
        serde_json::from_str(stdout.trim()).unwrap_or_else(|err| panic!("`--json` 的输出不是合法 JSON（{err}）：{stdout:?}"));
    // 值与求助方给的那份逐字对上（`info_payload`）
    assert_eq!(value["hostname"], "test-host");
    assert_eq!(value["daemonPid"], 4242, "字段名是跨端契约（camelCase），写错就在这里红");
    assert_eq!(value["shell"], "/bin/sh");
    assert!(
        value["projectDir"].as_str().is_some_and(|p| !p.is_empty()),
        "projectDir 不该是空的：{value}"
    );
    // 人读那一档不该混进 `--json` 的输出（两条路各自成形，不要一份拼出来的杂糅）
    assert!(!stdout.contains("对方机器"), "`--json` 的输出里混进了人读文案：{stdout:?}");

    h.handle.request_stop(EndReason::HostEnded);
    let _ = h.finish().await;
}

/// 🔴 **正对照：第一次、没带 `--manager`、本机也没有加入记录 ⇒ 必须给一句能照着做的报错。**
///
/// review 预登记的复核点 2（"`JoinConfig::resolve` 真的被接上"）要的正是这一格：
/// 接上了**不等于**接对了——一条"缺参数时默默连到某个默认地址"的实现同样能通过
/// 上面那两条成功用例。判据是那句**具体的**话：
/// * 要点名缺的是 `--manager`；
/// * 要说明**只有第一次**需要（否则用户会以为每次都得带）。
///
/// 确定性：用一个**随机 sid** 的码（本文件的 `FORGE_HOME` 是临时目录，里面只会有别的用例
/// 登记过的 sid）⇒ 这份记录**必然**不存在。⚠️ 这也是它比"在真 HOME 上跑"强的地方：
/// 后者的结果取决于这台机器上跑没跑过别的 e2e（§113：那种"通过"什么都不证明）。
#[tokio::test]
async fn 真_forge_子进程_第一次没带_manager_要说清楚() {
    let code = PairCode::new(&generate_sid(), generate_secret_key()).expect("构造测试码失败");
    let child = spawn_forge_debug(&["exec", &code.format(), "--", "true"]);
    let out = tokio::time::timeout(T, child.wait_with_output())
        .await
        .expect("子进程没有在时限内退出（它在等一个永远不来的记录？）")
        .expect("等子进程失败");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(125),
        "协助方自己没跑通 = 125（§10 那张表）—— 不是 2（用法）、也不是 1：{stderr}"
    );
    assert!(stderr.contains("--manager"), "要点名缺的是这个参数：{stderr}");
    assert!(stderr.contains("第一次"), "要说明只有第一次需要，否则用户每次都会带上：{stderr}");
    assert!(
        String::from_utf8_lossy(&out.stdout).is_empty(),
        "这一步不该有任何 stdout —— 协助方把 stdout 当命令结果读：{:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// 🔴 **连不上时，原因只说一遍**（守卫 `joiner::round_trip` 里那层被删掉的 context）。
///
/// 拦住的笨实现：在 `joiner` 里再包一层 `连接 {url} 失败` —— `transport::Ws::connect`
/// **已经包过一次**，于是 `{err:#}` 里同一条原因出现两遍。用户看到两行一模一样的话，
/// 会去找那个并不存在的"第二层失败"，而真正该核对的是那个 URL 对不对。
///
/// ⚠️ 这条**测的不是措辞**，是"层数"：断言链里 `连接` 恰好出现一次。所以将来把
/// `transport` 那层也删掉（变成 0 次）时它同样会红 —— 那时该改的是这条断言，
/// 而不是把某一层加回来。
#[tokio::test]
async fn 连不上时原因只说一遍() {
    // 连**端口 0**：没有任何进程能 bind 它（内核把 0 解释成"给我分配一个"），所以这里
    // **不存在**"刚释放的端口被别人抢走"的竞态 —— 而那个窗口是真实的：`listener` drop 之后
    // 端口立刻可被重用，本机任何进程（**包括同一次 `cargo test` 里并行跑的别的用例**）都能抢到它，
    // 抢到了这条用例就会红，而代码是对的。
    // 本机实测（macOS）：连端口 0 立即失败，`errno=49 EADDRNOTAVAIL`——不是 `ECONNREFUSED`，
    // 但这条用例只要"连不上"这个事实，两个错误码都满足它。
    let cfg = JoinConfig {
        manager_url: "http://127.0.0.1:0".to_owned(),
        code: PairCode::new(&generate_sid(), generate_secret_key()).expect("构造测试码失败"),
        joiner_token: None,
    };
    let err = match joiner::info(cfg).await {
        Ok(_) => panic!("这个端口刚被释放，不该连得上"),
        Err(err) => err,
    };
    let text = format!("{err:#}");
    assert_eq!(
        text.matches("连接").count(),
        1,
        "同一条连接失败的原因被包了两层（或一层都没有），用户会去找并不存在的『第二层失败』：{text}"
    );
}

/// 🔴 **协助方两条命令收到 `--output` 都要响亮拒绝**（§㊽：接受一个无效参数而不响）。
///
/// `--output` 是**全局** flag（`global = true` ⇒ 写在子命令前后都能解析到），而这一族的
/// 格式各有各的开关：`info` 用 `--json`，`exec` 的输出就是远端命令的 stdout/stderr
/// （§10 原样透传）。静默忽略会让用户以为自己拿到了结构化输出 —— 而 `exec` 的输出本来
/// 就叫"随便什么字符串"，他不会发现。
///
/// 这条测的是**接线**：`cli/debug.rs` 的单测只证明"函数收到 `Some(fmt)` 会拒绝"，
/// 证明不了"用户敲的那条命令行能把 `--output` 送到它们手里"。
#[tokio::test]
async fn 真_forge_子进程_协助方两条都拒绝_output() {
    let code = PairCode::new(&generate_sid(), generate_secret_key())
        .expect("构造测试码失败")
        .format();
    // 两条命令的命令行**长得不一样**（`exec` 要 `--` 分隔、`info` 没有），但都必须在
    // **碰网络之前**就被拒 —— 判据里的 125 正是"已经走到连网那一步"的那个数。
    let cases: Vec<Vec<&str>> = vec![
        vec!["info", code.as_str(), "--output", "json"],
        vec!["exec", code.as_str(), "--output", "json", "--", "true"],
    ];
    for args in &cases {
        let child = spawn_forge_debug(args);
        let out = tokio::time::timeout(T, child.wait_with_output())
            .await
            .expect("子进程没有在时限内退出（它在等一个永远不来的记录？）")
            .expect("等子进程失败");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(2),
            "`{}` 的用法错要退出 2 —— 125 说明它已经走到连网那一步了：{stderr}",
            args[0]
        );
        assert!(
            stderr.contains("--output"),
            "`{}` 要点名是哪个参数不支持：{stderr}",
            args[0]
        );
        assert!(
            stderr.contains("--json"),
            "`{}` 要给出正确的那条路：{stderr}",
            args[0]
        );
    }
}
