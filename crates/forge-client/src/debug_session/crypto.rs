//! 派生与按连接的加解密（docs/design/36 §5.2）。
//!
//! # 这个模块存在的唯一理由
//!
//! 密钥流**绝不能跨连接复用**。ChaCha20-Poly1305 的 nonce 是 96 bit，本模块的取值是
//! 「4 字节 0 ‖ 8 字节大端计数器」——**每个连接都从 0 开始数**。所以只要两个连接共用
//! 同一把密钥，它们就会在计数器 0 上产出**同一个 nonce 加密的两段不同明文**，而
//! ChaCha20 是流密码：两段密文异或即两段明文异或，机密性当场消失，Poly1305 也救不了
//! （它只保证完整性，不保证"同一个 nonce 用了两次"这件事能被发现）。
//!
//! ⇒ 修法是**把 connId 拌进派生输入**：每个连接一对独有的密钥（两个方向各一把）。
//! 这不是"更安全的做法"，是**正确性的前提**——协助方本来就会开很多条短连接。
//!
//! # 三条防线，对应三种"用错了但不响"
//!
//! | 危险 | 这里怎么让它响 |
//! |---|---|
//! | 两个连接共用密钥 | 密钥由 `connId` 派生（`derive_conn_key`），`conn_id_隔离` 那组测试直接断言两条连接的**同一计数器上密文不同** |
//! | 计数器跳号/重放 | 接收侧严格校验 `counter == 期望值`，不等即拒（`CounterOutOfOrder`） |
//! | 把 A 连接的密文塞进 B 连接 | AAD = `sid ‖ connId`，跨连接拼接时 AEAD 认证失败 |
//!
//! # manager 为什么解不开
//!
//! 它能拿到 verifier（用来挡错码、计失败次数），但 verifier 与连接密钥是在**不同的派生
//! 上下文**下算的，从前者推不出后者。这一点在本模块里是**结构性**的：唯一能算出连接密钥
//! 的入口 `derive_conn_key` 要求 `&SecretKey`，而密钥按设计永不离开求助方与协助方。

use blake3::derive_key;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use rand::Rng;
use thiserror::Error;

use super::code::SecretKey;

// ─────────────────────────────────────────────
// 派生
// ─────────────────────────────────────────────

/// 派生上下文字符串。**写死、带版本号、改一个字就等于换协议**。
///
/// 三段必须互不相同：如果 host→joiner 与 joiner→host 共用一段上下文，两个方向就会派出
/// **同一把密钥**，而它们各自的计数器都从 0 开始 ⇒ 同一 nonce 上出现两个方向的明文，
/// 正是本模块开头那段后果。文档 §5.2 把三段分开正是为此。
const CTX_JOIN_VERIFIER: &str = "forge debug-session v1 join-verifier";
const CTX_HOST_TO_JOINER: &str = "forge debug-session v1 host-to-joiner";
const CTX_JOINER_TO_HOST: &str = "forge debug-session v1 joiner-to-host";

/// 连接的两个方向。**存在的意义是让调用方不可能把方向搞反**——派生用的上下文不同、
/// 算出来的密钥就不同，而方向搞反的症状是"对方解不开"，在链路两端都看不出根因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// 求助方 → 协助方。
    HostToJoiner,
    /// 协助方 → 求助方。
    JoinerToHost,
}

impl Direction {
    fn context(self) -> &'static str {
        match self {
            Direction::HostToJoiner => CTX_HOST_TO_JOINER,
            Direction::JoinerToHost => CTX_JOINER_TO_HOST,
        }
    }
}

/// 会话中的一方。`ConnCrypto::new` 用它决定收发各用哪段上下文。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Host,
    Joiner,
}

/// 协助方每开一条连接随机生成的 16 字节标识。
///
/// **不是秘密**：它以明文出现在求助方连接上的数据帧头部（§7.3，manager 靠它路由），
/// 所以可以进日志。`Debug` 用短 hex，纯粹为了日志好读。
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConnId([u8; 16]);

impl ConnId {
    /// 随机生成一条新连接的 connId。
    pub fn generate() -> Self {
        let mut bytes = [0u8; 16];
        rand::rng().fill(&mut bytes);
        Self(bytes)
    }

    pub fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    /// 32 位**小写**十六进制——`X-Forge-Debug-Conn` 请求头与 `conn_opened{connId}` 控制帧的
    /// 线上形态【已核实：`manager/src/routes/debug-sessions.ts:191` 与
    /// `manager/src/lib/debug-session-registry.ts:510`，两侧都是 Node 的 `toString('hex')`】。
    ///
    /// 🔴 **2026-09-16 订正这条注释的理由（原文写的是"一个大写字母就能绕过 manager 的
    /// `joinerConns` 防线"）**：那条**今天走不通**——manager 收 `X-Forge-Debug-Conn` 时用的
    /// 正则 `debugConnId = /^[0-9a-f]{32}$/`（`manager/schema/api.ts:710`）**本身就只收小写**，
    /// 非小写当场 `DEBUG_CODE_INVALID`（`routes/debug-sessions.ts:203`），根本进不了那张 Map。
    /// ⇒ 准确的说法是**纵深防御**：两个端点各自独立地按同一条约定做，而**任意一端放宽**
    /// （比如哪天有人把那个正则改成 `[0-9a-fA-F]`、或者这里改用 `{:02X}`）就会重新打开
    /// 那条路——同一枚 connId 的大写与小写在 `joinerConns` 里是**两个不同的 key**，
    /// "重复 connId 被拒"被绕过，而**两端都不响**（连接照建，只是同一枚 connId 进了两次）。
    /// ⚠️ 不要把这条读成"这边随便写、反正 manager 会拦"：反过来更危险——**客户端**先放宽，
    /// manager 的正则会把每一次连接都拒成 401，而那看起来像"配对码不对"。
    pub fn to_hex(&self) -> String {
        self.0.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// 解 [`ConnId::to_hex`] 的产物。见 [`ConnIdError`] 为什么要区分两种失败。
    pub fn from_hex(s: &str) -> Result<Self, ConnIdError> {
        if s.len() != 32 {
            return Err(ConnIdError::BadLength { len: s.len() });
        }
        let bytes = s.as_bytes();
        let mut out = [0u8; 16];
        for (i, slot) in out.iter_mut().enumerate() {
            let hi = hex_val(bytes[i * 2]).ok_or(ConnIdError::BadChar {
                ch: bytes[i * 2] as char,
                index: i * 2 + 1,
            })?;
            let lo = hex_val(bytes[i * 2 + 1]).ok_or(ConnIdError::BadChar {
                ch: bytes[i * 2 + 1] as char,
                index: i * 2 + 2,
            })?;
            *slot = (hi << 4) | lo;
        }
        Ok(Self(out))
    }
}

/// [`ConnId::from_hex`] 的失败原因。
///
/// **两种失败分开报**不是洁癖：它们的下一步动作不同——长度不对是"这段数据被截断了"
/// （链路问题），有非 hex 字符是"这段数据根本不是 connId"（串了连接或有 bug）。
/// 混成一句"connId 非法"会让排障的人失去唯一那条能区分两者的线索。
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConnIdError {
    #[error("connId 应为 32 位十六进制字符（16 字节），实际 {len} 个字符")]
    BadLength { len: usize },

    #[error("connId 第 {index} 个字符 `{ch}` 不是十六进制字符")]
    BadChar { ch: char, index: usize },
}

/// 单个十六进制字符的值。**只收小写**（理由见 [`ConnId::to_hex`]）。
fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

impl std::fmt::Debug for ConnId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ConnId({})", hex_prefix(&self.0))
    }
}

/// 日志里只打前 6 个字节——够区分是"哪条连接"，又不会把 16 字节整串刷满每一行。
fn hex_prefix(bytes: &[u8]) -> String {
    bytes.iter().take(6).map(|b| format!("{b:02x}")).collect()
}

/// 派生 join verifier（§5.2）：`derive_key(ctx, 密钥 ‖ sid)`。
///
/// 两端都算得出它；manager 内存里**只存它的哈希**，用来挡错码、计失败次数。
pub fn derive_verifier(key: &SecretKey, sid: &str) -> [u8; 32] {
    derive_key(CTX_JOIN_VERIFIER, &joined(key, sid, None))
}

/// verifier 的**线上形态**：base64url（无 padding）的 32 字节 = **43 个字符**。
///
/// 🔴 **不是 hex——这是两端唯一的编码契约，写错的表现是"码不对"。**
/// manager 用同一个 zod 值（`manager/schema/api.ts` 的 `debugJoinVerifier`，
/// 正则 `/^[A-Za-z0-9_-]{43}$/`）校**两个地方**：创建会话请求体里的 `joinVerifier`、
/// 以及加入连接请求头 `X-Forge-Debug-Verifier`。发 hex（64 字符）会在 manager 升级
/// WebSocket **之前**被拒成 401 `DEBUG_CODE_INVALID`，而 `@hono/node-server` 拒绝升级时
/// 把响应体丢掉（见 `manager/src/routes/debug-sessions.ts` 文件头那份实测）⇒ 协助方看到的
/// 是"配对码不正确"，根因却是编码选错。
///
/// ⚠️ **客户端这一侧不会有任何东西报错**：它和一个"编成 hex"的实现的签名完全一样、
/// 都能编出非空字符串，而 L2（假中继不校验请求头）**结构性看不见它**——只有真 manager 才拒。
/// 所以这里只有一处实现（派生 verifier 的两个调用方都走它），并在单测里把"43 字符、
/// 不带 padding、不含 `+`/`/`"钉死。
pub fn encode_verifier(verifier: &[u8; 32]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(verifier)
}

/// 派生某条连接、某个方向的密钥（§5.2）：`derive_key(ctx, 密钥 ‖ sid ‖ connId)`。
///
/// **这是"每个连接一对新密钥"的落点**。`conn_id` 参与派生，所以同一个会话下不同连接的
/// 密钥互不相同、同一条连接的两个方向也互不相同。
///
/// 只有拿得到 `&SecretKey` 的一方算得出它——这就是"manager 解不开"的结构性保证。
pub fn derive_conn_key(
    key: &SecretKey,
    sid: &str,
    conn_id: &ConnId,
    direction: Direction,
) -> [u8; 32] {
    derive_key(direction.context(), &joined(key, sid, Some(conn_id)))
}

/// 把 KDF 的输入material拼起来。
///
/// **直接拼接是安全的**，因为三段的长度全部固定（密钥恒 25 字节、sid 恒 6 字节、connId
/// 恒 16 字节）——不存在 `("ab","c")` 与 `("a","bc")` 拼成同一串的歧义。加长度前缀在这里
/// 只会多一层"前缀对不对"的可错点。⚠️ 但**前提是长度真的恒定**：`SecretKey` 的类型约束
/// 保证了 25，`sid` 由 `PairCode` 校验过 6 —— 如果哪天允许变长 sid，这个拼接必须同时改成
/// 带长度前缀，否则两个不同 (sid, key) 组合会派生出同一把密钥。
fn joined(key: &SecretKey, sid: &str, conn_id: Option<&ConnId>) -> Vec<u8> {
    let mut out = Vec::with_capacity(25 + sid.len() + 16);
    out.extend_from_slice(key.as_bytes());
    out.extend_from_slice(sid.as_bytes());
    if let Some(id) = conn_id {
        out.extend_from_slice(id.as_bytes());
    }
    out
}

// ─────────────────────────────────────────────
// 计数器与 nonce
// ─────────────────────────────────────────────

/// nonce = 4 字节 0 ‖ 8 字节大端计数器（§5.2）。前 4 字节留零是给将来扩计数器的余量。
fn nonce_for(counter: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[4..].copy_from_slice(&counter.to_be_bytes());
    nonce
}

/// 解不开的原因。**每一种都要能被调用方翻译成"断开这条连接"**（§5.2：跳号或解密失败
/// 立即断开），所以这里不做"返回 Err 但继续用"的那种容错——调用方拿到 Err 只有一条路。
#[derive(Debug, Error, PartialEq, Eq)]
pub enum CryptoError {
    #[error("计数器不符：期望 {expected}，实际 {got}（跳号、重放或丢帧）")]
    CounterOutOfOrder { expected: u64, got: u64 },

    #[error("计数器已用尽（2^64 帧）")]
    CounterExhausted,

    #[error("认证解密失败：密文被篡改，或密文属于别的会话/别的连接（AAD 不匹配）")]
    DecryptFailed,
}

// ─────────────────────────────────────────────
// 单连接、单方向的加解密器
// ─────────────────────────────────────────────

/// 发送侧：每 seal 一次，计数器 +1。
pub struct SendCipher {
    cipher: ChaCha20Poly1305,
    aad: Vec<u8>,
    next: u64,
}

impl SendCipher {
    /// 用给定密钥与 AAD 建一个发送器。**生产路径请走 `ConnCrypto::new`**——它保证密钥是
    /// 按 connId 派生的。这个构造函数是 `pub(crate)` 给测试用的（要在"同一把密钥、不同
    /// AAD"这种受控条件下验证 AAD 真的生效，见测试 `aad_绑定到具体连接`）。
    pub(crate) fn with_key(key: [u8; 32], aad: Vec<u8>) -> Self {
        Self {
            cipher: ChaCha20Poly1305::new((&key).into()),
            aad,
            next: 0,
        }
    }

    /// 当前将要使用的计数器（只读，给测试与日志）。
    pub fn next_counter(&self) -> u64 {
        self.next
    }

    /// 加密一段明文，返回 `(计数器, 密文)`。
    ///
    /// 计数器由调用方写上线（求助方连接 16B connId ‖ 8B counter ‖ 密文；协助方连接
    /// 8B counter ‖ 密文，见 §7.3），接收方用它重建同一个 nonce。
    pub fn seal(&mut self, plaintext: &[u8]) -> Result<(u64, Vec<u8>), CryptoError> {
        let counter = self.next;
        let nonce = nonce_for(counter);
        let ciphertext = self
            .cipher
            .encrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: plaintext,
                    aad: &self.aad,
                },
            )
            .map_err(|_| CryptoError::DecryptFailed)?;
        // ★ 只在加密成功之后才推进计数器：加密失败说明这帧没发出去，把计数器空推一格
        // 会让对方按"期望值"校验时判定跳号，把一条好连接断掉。
        self.next = self
            .next
            .checked_add(1)
            .ok_or(CryptoError::CounterExhausted)?;
        Ok((counter, ciphertext))
    }
}

/// 接收侧：严格按计数器顺序解密，跳号/重放/篡改一律拒。
pub struct RecvCipher {
    cipher: ChaCha20Poly1305,
    aad: Vec<u8>,
    next: u64,
}

impl RecvCipher {
    pub(crate) fn with_key(key: [u8; 32], aad: Vec<u8>) -> Self {
        Self {
            cipher: ChaCha20Poly1305::new((&key).into()),
            aad,
            next: 0,
        }
    }

    pub fn next_counter(&self) -> u64 {
        self.next
    }

    /// 解密一个已收到计数器的密文。
    ///
    /// 计数器**必须严格等于期望值**：既拦跳号（中间丢了帧，说明链路有问题），也拦重放
    /// （同一个计数器再来一次——那正是 nonce 复用，必须当场断）。
    pub fn open(&mut self, counter: u64, ciphertext: &[u8]) -> Result<Vec<u8>, CryptoError> {
        if counter != self.next {
            return Err(CryptoError::CounterOutOfOrder {
                expected: self.next,
                got: counter,
            });
        }
        let nonce = nonce_for(counter);
        let plaintext = self
            .cipher
            .decrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: ciphertext,
                    aad: &self.aad,
                },
            )
            .map_err(|_| CryptoError::DecryptFailed)?;
        self.next = self
            .next
            .checked_add(1)
            .ok_or(CryptoError::CounterExhausted)?;
        Ok(plaintext)
    }
}

// ─────────────────────────────────────────────
// 一条连接的收发对
// ─────────────────────────────────────────────

/// 一条连接上两个方向的加解密器。
///
/// **构造它需要 `&SecretKey`**——这是"manager 解不开内容"在类型层面的落点：manager 手上
/// 只有 verifier 的哈希，没有密钥，所以它连一个 `ConnCrypto` 都构造不出来。
pub struct ConnCrypto {
    send: SendCipher,
    recv: RecvCipher,
}

impl ConnCrypto {
    /// 按角色建立一条连接的收发器。密钥**由 `connId` 派生**，不同连接天然不同。
    pub fn new(role: Role, key: &SecretKey, sid: &str, conn_id: &ConnId) -> Self {
        let aad = aad_for(sid, conn_id);
        let (send_dir, recv_dir) = match role {
            Role::Host => (Direction::HostToJoiner, Direction::JoinerToHost),
            Role::Joiner => (Direction::JoinerToHost, Direction::HostToJoiner),
        };
        Self {
            send: SendCipher::with_key(derive_conn_key(key, sid, conn_id, send_dir), aad.clone()),
            recv: RecvCipher::with_key(derive_conn_key(key, sid, conn_id, recv_dir), aad),
        }
    }

    pub fn send(&mut self) -> &mut SendCipher {
        &mut self.send
    }

    pub fn recv(&mut self) -> &mut RecvCipher {
        &mut self.recv
    }
}

/// 附加认证数据 = `sid ‖ connId`（§5.2）。密文不能被搬到别的会话或别的连接上。
fn aad_for(sid: &str, conn_id: &ConnId) -> Vec<u8> {
    let mut aad = Vec::with_capacity(sid.len() + 16);
    aad.extend_from_slice(sid.as_bytes());
    aad.extend_from_slice(conn_id.as_bytes());
    aad
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::debug_session::code::PairCode;

    fn key() -> SecretKey {
        // 固定密钥——测试要的是"派生是否按 connId 隔离"，不是熵。
        PairCode::parse("7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB")
            .expect("测试码应当合法")
            .key()
            .clone()
    }

    const SID: &str = "7KQ2MZ";

    fn conn(byte: u8) -> ConnId {
        ConnId::from_bytes([byte; 16])
    }

    /// 🔴 **本模块最重要的一条**：不同连接的**密钥本身**必须不同。
    ///
    /// ⚠️ **① 那条直接断言密钥的、才是承重的**，② 只是端到端后果。这个区分是实测出来的：
    /// mutation MUT-1（把 `connId` 从派生输入里拿掉 ⇒ 两个连接共用一把密钥）跑下去，
    /// **② 仍然全绿**——因为 AAD 也是 `sid ‖ connId`，两条连接的 AAD 本来就不同，密文自然
    /// 不同。**AAD 顶替了密钥隔离**（§107：mutation 变绿是因为有功能重叠的邻居替它做了
    /// 同一件事）。⇒ 少了 ①，这条测试对"共用密钥"这个真实缺陷**完全没有判别力**。
    ///
    /// mutation 自检：MUT-1 ⇒ ① 红；MUT-3（AAD 置空）⇒ ① 绿、② 也绿 —— 两条测试各自
    /// 守着不同的东西。
    #[test]
    fn conn_id_隔离_两个连接派生出不同密钥() {
        let key = key();
        let id_a = conn(0xAA);
        let id_b = conn(0xBB);

        // ① 承重：密钥值本身（不经过加密，AAD 影响不到它）。
        assert_ne!(
            derive_conn_key(&key, SID, &id_a, Direction::HostToJoiner),
            derive_conn_key(&key, SID, &id_b, Direction::HostToJoiner),
            "两个 connId 派生出同一把密钥 —— 它们会在同一个 nonce 上加密不同明文"
        );
        assert_ne!(
            derive_conn_key(&key, SID, &id_a, Direction::JoinerToHost),
            derive_conn_key(&key, SID, &id_b, Direction::JoinerToHost),
            "反方向同样必须按连接隔离"
        );

        // ② 端到端后果：两条连接在同一个计数器上的密文不同。
        let mut a = ConnCrypto::new(Role::Host, &key, SID, &id_a);
        let mut b = ConnCrypto::new(Role::Host, &key, SID, &id_b);
        let (ca, cta) = a.send().seal(b"same plaintext").expect("加密失败");
        let (cb, ctb) = b.send().seal(b"same plaintext").expect("加密失败");

        assert_eq!(ca, 0);
        assert_eq!(cb, 0, "前提：两条连接都从 0 开始数（所以密钥必须不同）");
        assert_ne!(cta, ctb, "两条连接的密文相同");
    }

    /// 同一条连接的两个方向必须不是同一把密钥。
    ///
    /// ⚠️ **这里测的是【同一端】的 send/recv 对**，不是"协助方解不开求助方发的"——后者
    /// 恰恰**应该**解得开，那是通信本身（那条由 `两端派生一致` 正向钉住）。方向隔离防的是：
    /// 求助方**发**出去用的密钥不能同时被拿来**收**——否则两个方向的计数器都从 0 起，
    /// 同一个 nonce 上会出现两个方向的明文。
    ///
    /// mutation 自检：把 `send_direction()` 改成恒返回 `Direction::HostToJoiner`（两个方向
    /// 共用上下文），这条红，而 `conn_id_隔离` 仍绿——两条测的是两个独立的隔离维度。
    #[test]
    fn 方向隔离_同一端收发用不同密钥() {
        let key = key();
        let id = conn(0xAA);
        let h2j = derive_conn_key(&key, SID, &id, Direction::HostToJoiner);
        let j2h = derive_conn_key(&key, SID, &id, Direction::JoinerToHost);
        assert_ne!(h2j, j2h, "两个方向派生出同一把密钥");

        // 端到端再验一次：求助方自己【发】出去的东西，用它自己的【收】侧解不开。
        let mut host = ConnCrypto::new(Role::Host, &key, SID, &id);
        let (c, ct) = host.send().seal(b"hello").expect("加密失败");
        assert!(
            matches!(host.recv().open(c, &ct), Err(CryptoError::DecryptFailed)),
            "求助方的 recv 侧解开了自己 send 侧发的内容 —— 两个方向共用了同一把密钥，\
             两边的计数器会从 0 撞上"
        );
    }

    /// 不同会话（sid 不同）即便 connId 相同，密钥也必须不同——否则跨会话重放成立。
    ///
    /// ⚠️ 函数名里的 `conn_id` 保持全小写：带大写字母会被 `clippy::non_snake_case` 拒掉，
    /// 而这条在 `-D warnings` 的发布门禁下是**编译失败**。
    #[test]
    fn 会话隔离_同一_conn_id_在不同_sid_下密钥不同() {
        let key = key();
        let id = conn(0xAA);
        assert_ne!(
            derive_conn_key(&key, "7KQ2MZ", &id, Direction::HostToJoiner),
            derive_conn_key(&key, "AAAAAA", &id, Direction::HostToJoiner),
        );
    }

    /// 两端在同一 (sid, connId) 上必须派生出**相同**的密钥——这是"隔离"的反面，
    /// 也需要被钉住：派生改成依赖本地状态（时间、角色）就会红，而症状是"两边永远配不上"。
    #[test]
    fn 两端派生一致_求助方与协助方算出同一对密钥() {
        let key = key();
        let id = conn(0x7F);
        let mut host = ConnCrypto::new(Role::Host, &key, SID, &id);
        let mut joiner = ConnCrypto::new(Role::Joiner, &key, SID, &id);

        let (c1, ct1) = host.send().seal(b"from host").expect("加密失败");
        assert_eq!(
            joiner.recv().open(c1, &ct1).expect("协助方解不开求助方发的内容"),
            b"from host"
        );

        let (c2, ct2) = joiner.send().seal(b"from joiner").expect("加密失败");
        assert_eq!(
            host.recv().open(c2, &ct2).expect("求助方解不开协助方发的内容"),
            b"from joiner"
        );
    }

    /// 计数器跳号、重放、乱序一律拒。
    #[test]
    fn 计数器_跳号与重放被拒() {
        let key = key();
        let id = conn(0xAA);
        let mut send = ConnCrypto::new(Role::Host, &key, SID, &id);
        let mut recv = ConnCrypto::new(Role::Joiner, &key, SID, &id);

        let (c0, ct0) = send.send().seal(b"zero").expect("加密失败");
        let (_c1, ct1) = send.send().seal(b"one").expect("加密失败");
        assert_eq!(c0, 0);

        // 先喂第 0 帧，正常解开
        assert_eq!(recv.recv().open(c0, &ct0).expect("第 0 帧应当解开"), b"zero");

        // 跳号：期望 1，直接喂 2
        assert_eq!(
            recv.recv().open(2, &ct1),
            Err(CryptoError::CounterOutOfOrder { expected: 1, got: 2 })
        );

        // 重放：第 0 帧再来一次
        assert_eq!(
            recv.recv().open(0, &ct0),
            Err(CryptoError::CounterOutOfOrder { expected: 1, got: 0 })
        );

        // 顺序正确时仍然正常——证明上面两次拒绝没有把连接本身搞坏
        assert_eq!(recv.recv().open(1, &ct1).expect("第 1 帧应当解开"), b"one");
    }

    /// 🔴 **AAD 真的参与了认证**：同一把密钥、不同 connId（⇒ 不同 AAD），解不开。
    ///
    /// 这条单独立着，是因为上面那组"conn_id 隔离"测试**证明不了 AAD 有效**——那里密钥
    /// 本来就不同，解密失败的原因分不清是密钥还是 AAD。这里刻意手工构造"同一把密钥、
    /// 只有 AAD 不同"的两端，把变量单独拎出来。
    ///
    /// mutation 自检：把 `Payload { aad: &self.aad }` 改成 `aad: b""`（两端都是），
    /// 这条红——密文就能被搬到别的连接上解开了。
    #[test]
    fn aad_绑定到具体连接() {
        let raw_key = [7u8; 32];
        let mut send = SendCipher::with_key(raw_key, aad_for(SID, &conn(0xAA)));
        let mut recv_same = RecvCipher::with_key(raw_key, aad_for(SID, &conn(0xAA)));
        let mut recv_other = RecvCipher::with_key(raw_key, aad_for(SID, &conn(0xBB)));

        let (c, ct) = send.seal(b"payload").expect("加密失败");
        assert_eq!(
            recv_same.open(c, &ct).expect("同 AAD 应当解开"),
            b"payload"
        );
        assert!(
            matches!(recv_other.open(c, &ct), Err(CryptoError::DecryptFailed)),
            "AAD 没生效：把 connId=AA 的密文原样喂给 connId=BB 的连接，居然解开了"
        );
    }

    /// 🔴 **AAD 的组装结构**（§5.2：`AAD = sid ‖ connId`）——**不依赖任何冻结向量**。
    ///
    /// 【为什么它必须独立存在】上面那条 `aad_绑定到具体连接` 证明的是"AAD 参与了认证"，
    /// 而**组装方式**（顺序、两段各是什么、有没有多/少一段）今天只被 `密文向量与实现一致`
    /// 间接守着。那是一条**为别的目的而存在**的防线，而它的维护动作恰恰是**刷新向量**：
    /// 一旦有人因为线路格式正当演进重新生成那批向量，这条守护就**静默消失**了
    /// （§109：改它的人是为向量自己的理由去改的，不会想到你这里，也不会有任何东西提示他）。
    /// ⇒ 这里直接断言组装本身，刷新向量影响不到它。
    ///
    /// mutation 自检：① 把两段顺序对调（`connId ‖ sid`）⇒ 第 ②③ 句红；
    /// ② 只取 sid（或只取 connId）⇒ 第 ① 句红；③ 加一个分隔符 ⇒ 第 ① 句红。
    /// 三种都**不影响**"同一把密钥、不同 connId 解不开"——那正是上面那条测试的盲区。
    #[test]
    fn aad_的组装是_sid_拼_conn_id() {
        let id = conn(0xAA);
        let aad = aad_for(SID, &id);

        // ① 长度 = sid 的字节数 + 16（connId 恒 16 字节）。这一句同时排除"只取一段"
        //    和"加了分隔符/长度前缀"两种写法。
        assert_eq!(
            aad.len(),
            SID.len() + 16,
            "AAD 必须是 sid 原文与 16 字节 connId 的**直接**拼接（不截断、不加分隔符）"
        );
        // ② 前一段就是 sid 原文
        assert_eq!(&aad[..SID.len()], SID.as_bytes(), "AAD 的前一段不是 sid 原文");
        // ③ 后一段就是 connId 的 16 字节 —— ②③ 合起来钉住"先 sid 后 connId"，顺序反了会红
        assert_eq!(
            &aad[SID.len()..],
            id.as_bytes(),
            "AAD 的后一段不是 connId 原文（两段顺序反了？）"
        );

        // ④ 反向对照：任何一个输入变了，AAD 就必须变（否则"绑定到具体连接/具体会话"是假的）
        assert_ne!(aad, aad_for(SID, &conn(0xBB)), "换了 connId 而 AAD 没变");
        assert_ne!(aad, aad_for("ABCDEF", &id), "换了 sid 而 AAD 没变");
        // ⑤ 两个输入互换也必须是**不同**的（排除"拼接时没区分两段的角色"这种写法——
        //    它只在 sid 长度恰好＝16 时才会撞上，所以这里用长度不同的 SID 明确钉一下）
        assert_ne!(aad.len(), 16, "这个用例的 SID 长度不能是 16，否则第 ②③ 句分不开两段");
    }

    /// 篡改任何一个字节都拒。
    #[test]
    fn 篡改被拒() {
        let key = key();
        let id = conn(0xAA);
        let mut send = ConnCrypto::new(Role::Host, &key, SID, &id);
        let mut recv = ConnCrypto::new(Role::Joiner, &key, SID, &id);
        let (c, mut ct) = send.send().seal(b"payload").expect("加密失败");

        ct[0] ^= 0x01;
        assert!(matches!(
            recv.recv().open(c, &ct),
            Err(CryptoError::DecryptFailed)
        ));
    }

    /// verifier 与连接密钥来自不同的派生上下文，值必须不同。
    ///
    /// ⚠️ **诚实边界**：这条只证明"两个值不一样"，证明不了"从 verifier 推不出连接密钥"
    /// ——后者是 KDF 的性质，不是一条断言能覆盖的。真正的保证在**类型层**：
    /// `derive_conn_key` 需要 `&SecretKey`，而 manager 侧没有这个类型。
    #[test]
    fn verifier_与连接密钥不同源() {
        let key = key();
        let v = derive_verifier(&key, SID);
        for dir in [Direction::HostToJoiner, Direction::JoinerToHost] {
            for byte in [0x00u8, 0xAA, 0xFF] {
                assert_ne!(v, derive_conn_key(&key, SID, &conn(byte), dir));
            }
        }
    }

    /// 密钥换了，同一条连接派生的东西也必须换（防止派生把 key 漏掉）。
    #[test]
    fn 密钥参与派生() {
        let other = PairCode::parse("7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQC")
            .expect("测试码应当合法")
            .key()
            .clone();
        let id = conn(0xAA);
        assert_ne!(
            derive_conn_key(&key(), SID, &id, Direction::HostToJoiner),
            derive_conn_key(&other, SID, &id, Direction::HostToJoiner),
        );
        assert_ne!(derive_verifier(&key(), SID), derive_verifier(&other, SID));
    }

    #[test]
    fn nonce_是大端计数器前面补四个零字节() {
        assert_eq!(nonce_for(0), [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(nonce_for(1), [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        assert_eq!(
            nonce_for(0x0102_0304_0506_0708),
            [0, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8],
            "大端：高字节在前"
        );
    }

    #[test]
    fn conn_id_随机且不重复() {
        let a = ConnId::generate();
        let b = ConnId::generate();
        assert_ne!(a, b, "两次生成的 connId 相同（熵源坏了？）");
        assert_eq!(a.as_bytes().len(), 16);
        let dbg = format!("{a:?}");
        assert!(dbg.starts_with("ConnId("), "{dbg}");
        assert_eq!(dbg.len(), "ConnId(123456789012)".len(), "日志里只打前 6 字节");
    }

    /// 🔴 **`from_hex` 只收小写**——大写会绕过 manager 的"重复 connId"防线（见 `to_hex` 注释：
    /// 那边拿字符串当 Map 键，大写与小写是两个 key）。这条测试是那条注释唯一会响的地方。
    ///
    /// mutation 自检：把 `hex_val` 的 `b'a'..=b'f'` 放宽成 `b'A'..=b'F'` 再补一个分支，
    /// 大写那两条断言变红。
    #[test]
    fn conn_id_十六进制往返且只收小写() {
        let id = ConnId::from_bytes([0x00, 0x11, 0xAB, 0xFF, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
        let hex = id.to_hex();
        assert_eq!(hex.len(), 32);
        assert_eq!(&hex[..8], "0011abff", "必须是【小写】——大写在 manager 侧是另一个 Map 键");
        assert_eq!(ConnId::from_hex(&hex).expect("解自己编的串失败"), id);

        // 大写：响亮报错，不静默接受
        let upper = hex.to_uppercase();
        assert!(
            matches!(ConnId::from_hex(&upper), Err(ConnIdError::BadChar { .. })),
            "大写 connId 被接受了：{upper}"
        );

        // 两种失败必须分开报（它们的下一步动作不同）
        assert_eq!(
            ConnId::from_hex("0011abff"),
            Err(ConnIdError::BadLength { len: 8 })
        );
        assert_eq!(
            ConnId::from_hex(&format!("{}zz", &hex[..30])),
            Err(ConnIdError::BadChar { ch: 'z', index: 31 })
        );
    }

    /// 🔴 **verifier 的线上编码**——它错了整条链路就是 401，而客户端拿不到响应体。
    ///
    /// 判据只能是**长度**：43（base64url 的 32 字节）vs 64（hex）。字符集检查拦不住 hex
    /// ——`[0-9a-f]` 是 `[A-Za-z0-9_-]` 的子集，两种编码都能通过"字符都合法"那一关。
    #[test]
    fn verifier_的线上形态是_base64url_的_43_个字符() {
        let key = crate::debug_session::code::PairCode::parse("7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB")
            .expect("测试码应当合法")
            .key()
            .clone();
        let wire = encode_verifier(&derive_verifier(&key, "7KQ2MZ"));

        assert_eq!(wire.len(), 43, "verifier 的线上形态必须是 43 字符（base64url 的 32 字节），实际 {wire}");
        assert!(
            wire.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "含 base64url 字母表之外的字符：{wire}"
        );
        assert!(!wire.contains('='), "base64url 不带 padding：{wire}");
        // 与 manager 侧那条正则逐字对应（`manager/schema/api.ts` 的 debugJoinVerifier）
        assert!(
            !wire.contains(['+', '/']),
            "用了标准 base64 而不是 base64url（`+`/`/` 会被 manager 拒）：{wire}"
        );
    }
}
