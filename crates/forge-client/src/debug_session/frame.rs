//! 帧的编解码（docs/design/36 §7.3 线上帧、§8 明文帧）。
//!
//! # 两个层次，别混
//!
//! ```text
//! ┌─ 线上帧（manager 看得见、能路由，但解不开）──────────────┐
//! │  求助方连接： [16B connId][8B 计数器][密文]                │
//! │  协助方连接： [        8B 计数器][密文]                    │
//! └──────────────────────────────────────────────────────┘
//!                          ↓ 解密后
//! ┌─ 明文帧（端到端，manager 看不到）───────────────────────┐
//! │  [1B 类型][载荷]                                          │
//! └──────────────────────────────────────────────────────┘
//! ```
//!
//! 两层都有"错了不响"的地方，各自的防线写在下面：线上帧靠**长度前缀**把截断变成显式
//! 错误（而不是"少读几个字节照样能解出一段垃圾明文"），明文帧靠**类型字节白名单**把
//! 未知类型变成错误（而不是"忽略这个字段继续跑"）。
//!
//! 计数器一律**大端 8 字节**，跟 `crypto::nonce_for` 的取值一致——这两处字节序一旦不一致，
//! 症状是"所有帧都解不开"，而根因要跨两个文件看。

use serde::{Deserialize, Serialize};

use super::crypto::ConnId;

/// 求助方连接上的帧头长度：16 字节 connId（明文，manager 靠它路由）+ 8 字节计数器。
pub const HOST_FRAME_HEADER: usize = 16 + 8;
/// 协助方连接上的帧头长度：只有 8 字节计数器（connId 由 manager 在转发时补上/去掉）。
pub const JOINER_FRAME_HEADER: usize = 8;

/// 单帧上限（§7.5）。超过由**发送端自行分片**——不是接收端拒收。
///
/// 这里只声明常量：分片是执行器的职责（`Stdout` 可能一次产出远多于 64 KiB），
/// 而 manager 侧还有一条独立的"单连接积压 8 MiB 就断开"的兜底。
pub const MAX_FRAME_BYTES: usize = 64 * 1024;

// ─────────────────────────────────────────────
// 明文帧类型（§8）
// ─────────────────────────────────────────────

/// 帧的类型字节。**数值是协议的一部分**，两端都按文档写死。
mod ty {
    /// 协助方 → 求助方：请求开场信息。
    pub const INFO_REQUEST: u8 = 0x01;
    /// 协助方 → 求助方：请求执行一条命令。
    pub const EXEC_REQUEST: u8 = 0x02;
    /// 协助方 → 求助方：取消本连接上正在跑的命令。
    pub const CANCEL: u8 = 0x03;
    /// 求助方 → 协助方：开场信息。
    pub const INFO: u8 = 0x11;
    /// 求助方 → 协助方：命令的标准输出（原始字节）。
    pub const STDOUT: u8 = 0x12;
    /// 求助方 → 协助方：命令的标准错误（原始字节）。
    pub const STDERR: u8 = 0x13;
    /// 求助方 → 协助方：命令结束。
    pub const EXIT: u8 = 0x14;
    /// 求助方 → 协助方：这一帧请求本身有问题（并发已满、格式错误等）。
    pub const ERROR: u8 = 0x1F;
}

/// 一个明文帧。
#[derive(Debug, Clone, PartialEq)]
pub enum Frame {
    /// 协助方 → 求助方。载荷为空。
    InfoRequest,
    /// 协助方 → 求助方。
    ExecRequest(ExecRequest),
    /// 协助方 → 求助方。载荷为空；取消**本连接**上正在运行的命令。
    Cancel,
    /// 求助方 → 协助方。
    Info(Box<InfoPayload>),
    /// 求助方 → 协助方。原始字节，**不做 UTF-8 校验**——命令输出可能是任意字节序列，
    /// 按字符串处理会在遇到非法 UTF-8 时要么报错、要么静默替换成 `�`，两者都在改用户的数据。
    Stdout(Vec<u8>),
    /// 求助方 → 协助方。同上。
    Stderr(Vec<u8>),
    /// 求助方 → 协助方。
    Exit(ExitPayload),
    /// 求助方 → 协助方。
    Error(ErrorMessage),
}

/// `0x02 ExecRequest` 的载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecRequest {
    pub command: String,
    pub timeout_seconds: u32,
}

/// `0x11 Info` 的载荷。
///
/// 字段选择沿用 §8 的列举：这些是协助方**看一眼就知道往哪查**的东西（哪台机器、什么系统、
/// 哪个工程目录、shell 和 PATH 长什么样、会话还有多久、开场网络诊断）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InfoPayload {
    pub hostname: String,
    /// 系统版本（uname -a 一类）。
    pub os: String,
    pub forge_version: String,
    /// 会话工程目录。
    pub project_dir: String,
    /// `$SHELL`（执行器用它跑登录 shell）。
    pub shell: String,
    /// 执行环境的 PATH。
    pub path: String,
    pub daemon_pid: u32,
    pub daemon_started_at_ms: i64,
    /// 会话到期时刻（manager 说了算，见 §六）。
    pub session_expires_at_ms: i64,
    /// 开场网络诊断文本，复用 `network::diagnostics::render_diagnosis` 的产物。
    pub network_diagnosis: String,
}

/// `0x14 Exit` 的载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExitPayload {
    /// 远端退出码，**原样透传**（§10：这是独立约定，不复用 `ExitCode` 枚举）。
    pub exit_code: i32,
    /// 被信号杀死时的信号号。
    pub signal: Option<i32>,
    /// 是否因超时被杀。
    pub timed_out: bool,
    /// 输出是否被截断（超过单次输出上限）。
    pub truncated: bool,
    pub duration_ms: u64,
}

/// `0x1F Error` 的载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorMessage {
    pub message: String,
}

/// 解码失败的原因。
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum FrameError {
    #[error("帧太短：至少需要 {need} 字节，实际 {got} 字节")]
    TooShort { need: usize, got: usize },

    #[error("未知的帧类型字节 0x{0:02X}")]
    UnknownType(u8),

    #[error("帧载荷解析失败：{0}")]
    BadPayload(String),

    #[error("这个方向不该出现该帧：{0}")]
    WrongDirection(&'static str),
}

impl Frame {
    /// 编码成 `[1B 类型][载荷]`。
    pub fn encode(&self) -> Result<Vec<u8>, FrameError> {
        let mut out = Vec::new();
        match self {
            Frame::InfoRequest => out.push(ty::INFO_REQUEST),
            Frame::ExecRequest(payload) => {
                out.push(ty::EXEC_REQUEST);
                out.extend_from_slice(
                    &serde_json::to_vec(payload)
                        .map_err(|e| FrameError::BadPayload(format!("序列化 ExecRequest 失败: {e}")))?,
                );
            }
            Frame::Cancel => out.push(ty::CANCEL),
            Frame::Info(payload) => {
                out.push(ty::INFO);
                out.extend_from_slice(
                    &serde_json::to_vec(payload.as_ref())
                        .map_err(|e| FrameError::BadPayload(format!("序列化 Info 失败: {e}")))?,
                );
            }
            Frame::Stdout(bytes) => {
                out.push(ty::STDOUT);
                out.extend_from_slice(bytes);
            }
            Frame::Stderr(bytes) => {
                out.push(ty::STDERR);
                out.extend_from_slice(bytes);
            }
            Frame::Exit(payload) => {
                out.push(ty::EXIT);
                out.extend_from_slice(
                    &serde_json::to_vec(payload)
                        .map_err(|e| FrameError::BadPayload(format!("序列化 Exit 失败: {e}")))?,
                );
            }
            Frame::Error(payload) => {
                out.push(ty::ERROR);
                out.extend_from_slice(
                    &serde_json::to_vec(payload)
                        .map_err(|e| FrameError::BadPayload(format!("序列化 Error 失败: {e}")))?,
                );
            }
        }
        Ok(out)
    }

    /// 从 `[1B 类型][载荷]` 解出一帧。
    ///
    /// **未知类型直接报错**，不做"跳过不认识的类型"的容错：这条链路上两端是同版本发布的
    /// 同一个二进制，出现未知类型只有两种可能——串错了连接（把别的协议的数据喂进来了）
    /// 或者有 bug。两种都该当场断，而不是让一个"看起来在跑、其实已经错位"的会话继续。
    pub fn decode(bytes: &[u8]) -> Result<Self, FrameError> {
        let (type_byte, payload) = match bytes.split_first() {
            Some((t, rest)) => (*t, rest),
            None => {
                return Err(FrameError::TooShort { need: 1, got: 0 });
            }
        };
        // 不能写成闭包：闭包不是泛型的，第一个使用点（ExecRequest）会把它的返回类型钉死，
        // 后面三处再拿它解 Info/Exit/Error 就是类型不匹配——**而且要等到 add 第四个载荷
        // 类型时才会暴露**。写成泛型函数，每个调用点各自推断。
        Ok(match type_byte {
            ty::INFO_REQUEST => Self::InfoRequest,
            ty::EXEC_REQUEST => Self::ExecRequest(decode_json("ExecRequest", payload)?),
            ty::CANCEL => Self::Cancel,
            ty::INFO => Self::Info(Box::new(decode_json("Info", payload)?)),
            ty::STDOUT => Self::Stdout(payload.to_vec()),
            ty::STDERR => Self::Stderr(payload.to_vec()),
            ty::EXIT => Self::Exit(decode_json("Exit", payload)?),
            ty::ERROR => Self::Error(decode_json("Error", payload)?),
            other => return Err(FrameError::UnknownType(other)),
        })
    }

    /// 这一帧是协助方发的还是求助方发的（用于"连接两端各自只看自己该处理的方向"）。
    pub fn from_joiner(&self) -> bool {
        matches!(
            self,
            Frame::InfoRequest | Frame::ExecRequest(_) | Frame::Cancel
        )
    }
}

/// 解一个 JSON 载荷。`what` 只用于错误文案——两端同版本的协议里，一个字段缺失的载荷
/// 报出来的信息必须能指出**是哪一种帧**的载荷坏了，否则接收方只看到"JSON 解析失败"。
fn decode_json<'a, T: Deserialize<'a>>(what: &str, payload: &'a [u8]) -> Result<T, FrameError> {
    serde_json::from_slice(payload)
        .map_err(|e| FrameError::BadPayload(format!("解析 {what} 失败: {e}")))
}

// ─────────────────────────────────────────────
// 线上帧（§7.3）
// ─────────────────────────────────────────────

/// 编码求助方连接上的线上帧：`[16B connId][8B 计数器][密文]`。
pub fn encode_host_frame(conn_id: &ConnId, counter: u64, ciphertext: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HOST_FRAME_HEADER + ciphertext.len());
    out.extend_from_slice(conn_id.as_bytes());
    out.extend_from_slice(&counter.to_be_bytes());
    out.extend_from_slice(ciphertext);
    out
}

/// 解出求助方连接上的线上帧。
///
/// 长度不足时报 `TooShort` 而不是"尽力而为地切一段"——截断的帧如果被当成完整帧送进
/// AEAD，结果是"认证失败"，而那会被误读成"对方在篡改"，把一次链路问题诊断成安全问题。
pub fn decode_host_frame(bytes: &[u8]) -> Result<(ConnId, u64, &[u8]), FrameError> {
    if bytes.len() < HOST_FRAME_HEADER {
        return Err(FrameError::TooShort {
            need: HOST_FRAME_HEADER,
            got: bytes.len(),
        });
    }
    let mut id = [0u8; 16];
    id.copy_from_slice(&bytes[..16]);
    let mut counter = [0u8; 8];
    counter.copy_from_slice(&bytes[16..24]);
    Ok((
        ConnId::from_bytes(id),
        u64::from_be_bytes(counter),
        &bytes[HOST_FRAME_HEADER..],
    ))
}

/// 编码协助方连接上的线上帧：`[8B 计数器][密文]`。
pub fn encode_joiner_frame(counter: u64, ciphertext: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(JOINER_FRAME_HEADER + ciphertext.len());
    out.extend_from_slice(&counter.to_be_bytes());
    out.extend_from_slice(ciphertext);
    out
}

/// 解出协助方连接上的线上帧。
pub fn decode_joiner_frame(bytes: &[u8]) -> Result<(u64, &[u8]), FrameError> {
    if bytes.len() < JOINER_FRAME_HEADER {
        return Err(FrameError::TooShort {
            need: JOINER_FRAME_HEADER,
            got: bytes.len(),
        });
    }
    let mut counter = [0u8; 8];
    counter.copy_from_slice(&bytes[..8]);
    Ok((u64::from_be_bytes(counter), &bytes[JOINER_FRAME_HEADER..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(frame: Frame) {
        let bytes = frame.encode().expect("编码失败");
        let back = Frame::decode(&bytes).expect("解码失败");
        assert_eq!(back, frame, "往返不一致（原始 {frame:?}）");
    }

    #[test]
    fn 明文帧往返() {
        roundtrip(Frame::InfoRequest);
        roundtrip(Frame::Cancel);
        roundtrip(Frame::ExecRequest(ExecRequest {
            command: "df -h".to_owned(),
            timeout_seconds: 60,
        }));
        roundtrip(Frame::Info(Box::new(InfoPayload {
            hostname: "mac-host-01".to_owned(),
            os: "Darwin 25.6.0".to_owned(),
            forge_version: "0.19.0".to_owned(),
            project_dir: "/tmp/proj".to_owned(),
            shell: "/bin/zsh".to_owned(),
            path: "/usr/bin:/bin".to_owned(),
            daemon_pid: 42,
            daemon_started_at_ms: 1_700_000_000_000,
            session_expires_at_ms: 1_700_003_600_000,
            network_diagnosis: "全部可达".to_owned(),
        })));
        roundtrip(Frame::Exit(ExitPayload {
            exit_code: 0,
            signal: None,
            timed_out: false,
            truncated: false,
            duration_ms: 12,
        }));
        roundtrip(Frame::Error(ErrorMessage {
            message: "并发已满".to_owned(),
        }));
    }

    /// 输出帧承载**任意字节**，不是字符串。
    ///
    /// mutation 自检：把 `Stdout(Vec<u8>)` 换成 `Stdout(String)`（`from_utf8_lossy` 那种），
    /// 这条红——非 UTF-8 的字节序列会被替换成 `�`，而**接收方看不出内容变过**。
    #[test]
    fn 输出帧承载任意字节而不是_utf8_字符串() {
        let raw = vec![0xff, 0xfe, 0x00, 0x80, b'h', b'i'];
        let bytes = Frame::Stdout(raw.clone()).encode().expect("编码失败");
        assert_eq!(
            Frame::decode(&bytes).expect("解码失败"),
            Frame::Stdout(raw),
            "非 UTF-8 字节没有被原样保住"
        );

        // 空输出也要能往返（`stdout` 没东西时不该变成一个解析错误）
        let empty = Frame::Stdout(Vec::new()).encode().expect("编码失败");
        assert_eq!(empty.len(), 1, "空载荷的帧只有类型字节");
        assert_eq!(Frame::decode(&empty).expect("解码失败"), Frame::Stdout(Vec::new()));
    }

    #[test]
    fn 未知类型被拒而不是被忽略() {
        // 0x7F 不在任何一张表里。
        match Frame::decode(&[0x7F, 0x00]) {
            Err(FrameError::UnknownType(0x7F)) => {}
            other => panic!("应当报 UnknownType(0x7F)，实际 {other:?}"),
        }
    }

    #[test]
    fn 空输入报帧太短而不是_unknown() {
        assert_eq!(
            Frame::decode(&[]),
            Err(FrameError::TooShort { need: 1, got: 0 })
        );
    }

    #[test]
    fn 载荷坏掉时报_bad_payload_而不是静默取默认值() {
        // ExecRequest 的载荷要求两个字段，这里给一个缺字段的 JSON。
        match Frame::decode(&[ty::EXEC_REQUEST, b'{', b'}']) {
            Err(FrameError::BadPayload(_)) => {}
            other => panic!("应当报 BadPayload，实际 {other:?}"),
        }
    }

    #[test]
    fn 方向判定与文档一致() {
        assert!(Frame::InfoRequest.from_joiner());
        assert!(Frame::ExecRequest(ExecRequest {
            command: "x".to_owned(),
            timeout_seconds: 1
        })
        .from_joiner());
        assert!(Frame::Cancel.from_joiner());
        assert!(!Frame::Info(Box::new(InfoPayload {
            hostname: String::new(),
            os: String::new(),
            forge_version: String::new(),
            project_dir: String::new(),
            shell: String::new(),
            path: String::new(),
            daemon_pid: 0,
            daemon_started_at_ms: 0,
            session_expires_at_ms: 0,
            network_diagnosis: String::new(),
        }))
        .from_joiner());
    }

    #[test]
    fn 线上帧往返_求助方侧带_connid() {
        let id = ConnId::generate();
        let ct = vec![1u8, 2, 3, 4];
        let bytes = encode_host_frame(&id, 0x0102_0304_0506_0708, &ct);
        assert_eq!(bytes.len(), HOST_FRAME_HEADER + ct.len());

        let (got_id, counter, payload) = decode_host_frame(&bytes).expect("解码失败");
        assert_eq!(got_id, id);
        assert_eq!(counter, 0x0102_0304_0506_0708, "计数器必须是大端");
        assert_eq!(payload, &ct[..]);
    }

    #[test]
    fn 线上帧往返_协助方侧不带_connid() {
        let ct = vec![9u8, 8, 7];
        let bytes = encode_joiner_frame(5, &ct);
        assert_eq!(bytes.len(), JOINER_FRAME_HEADER + ct.len());

        let (counter, payload) = decode_joiner_frame(&bytes).expect("解码失败");
        assert_eq!(counter, 5);
        assert_eq!(payload, &ct[..]);
    }

    /// 截断的线上帧必须**大声**报太短。
    ///
    /// 如果这里"尽力切一段"，一段被截断的密文会被送进 AEAD，报出来的是"认证失败"——
    /// 一次链路层问题会被诊断成"有人在篡改"。两种失败必须能分开。
    #[test]
    fn 截断的线上帧报太短而不是认证失败() {
        assert_eq!(
            decode_host_frame(&[0u8; HOST_FRAME_HEADER - 1]),
            Err(FrameError::TooShort {
                need: HOST_FRAME_HEADER,
                got: HOST_FRAME_HEADER - 1
            })
        );
        assert_eq!(
            decode_joiner_frame(&[0u8; JOINER_FRAME_HEADER - 1]),
            Err(FrameError::TooShort {
                need: JOINER_FRAME_HEADER,
                got: JOINER_FRAME_HEADER - 1
            })
        );
        // 正好等于头长度时是合法的"密文为空"，不该报错——空密文随后会在 AEAD 那步失败。
        assert!(decode_host_frame(&[0u8; HOST_FRAME_HEADER]).is_ok());
    }

    /// 计数器 0 与 2^64-1 都要能原样往返（`to_be_bytes`/`from_be_bytes` 的边界）。
    #[test]
    fn 计数器边界值往返() {
        for c in [0u64, 1, u64::MAX] {
            let bytes = encode_joiner_frame(c, b"x");
            assert_eq!(decode_joiner_frame(&bytes).expect("解码失败").0, c);
        }
    }
}
