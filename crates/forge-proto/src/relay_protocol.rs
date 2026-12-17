//! 构建流量中继（#36）的隧道二进制协议——runner 本地正向代理 ↔ client 出口代理之间，
//! 跑在一条 WebSocket 连接上的多路复用协议。**手写，不是 zod/typify 生成的**：这是一个
//! 二进制子协议（WS binary frame 的内容），不是 JSON REST 端点，不适合套本 crate 其它
//! 模块那套"zod → JSON Schema → typify"的生成流水线（那条流水线的设计目标是 JSON 请求/
//! 响应体，不是自定义的二进制帧格式）——`docker_args.rs`/`semantics.rs` 已经是这个 crate
//! 手写非生成代码的先例，这里延续同一个模式，不是破例。
//!
//! **为什么不引入 bincode/postcard 这类二进制序列化 crate**：消息集合只有 4 种、字段都是
//! 定长整数 + 变长字节串，手写编解码不到 100 行，比引入一个新依赖 + 学它的 derive 语义
//! 更直接，也更容易做到"编解码逻辑本身可以被穷举测试覆盖"（见下面的单测）——这类"消息形状
//! 极简、双端各自独立实现（Rust runner + Rust client，不需要跨语言）"的场景，手写往往比
//! 引入通用序列化框架更省心，不是为了炫技手写。
//!
//! **每条消息对应一个完整的 WS binary frame，不需要消息级的长度前缀**——WS 协议本身已经
//! 提供了消息边界（一次 `send`/`recv` 对应一条完整消息），`encode`/`decode` 只管消息内部
//! 的字段布局，不需要再发明一层"消息与消息之间怎么分割"的机制。
//!
//! ## 消息集合与方向
//!
//! - `Open { stream_id, host, port }`：**runner → client**。runner 本地代理收到构建容器
//!   发起的一次新连接（`CONNECT` 或绝对 URI 形式的普通 HTTP 请求），分配一个 `stream_id`，
//!   请求 client 侧代它拨号到 `host:port`。
//!
//!   **⚠️ `host`/`port` 的可信度由消费方自己决定，协议本身不做任何背书**：#36（本节描述的
//!   方向，client 拨号到 `host:port`）里 client 信任这两个字段，照着拨；但 #54（manager↔
//!   runner 反向隧道，同一份协议反过来复用，manager 发 `Open`、runner 拨号）里 runner 侧
//!   **故意忽略这两个字段的实际取值，永远只拨自己的本地端口**（见
//!   `forge-runner/src/tunnel` 的文档注释）——manager 不该拥有比"访问 runner 自己"更大的
//!   信任面。协议层面这两个字段就是"建议拨号目标"，不是"必须照办的指令"，新增消费方引入
//!   协议时不能想当然认为对端一定会信任这两个值。
//! - `OpenOk { stream_id }`：**client → runner**。client 侧拨号成功——runner 本地代理收到
//!   这条才知道"可以放心开始收发字节了"：对 `CONNECT` 请求，这一刻才能回一句
//!   `HTTP/1.1 200 Connection Established` 给构建容器（在这之前回复会说谎——连接根本还
//!   没建立）；对普通 HTTP 转发，这一刻才开始把已经读到的请求首行发过去。**两种请求形式都
//!   统一先等这条 ack 再动作**，不是只有 `CONNECT` 才等——这样只需要一套"等 ack → 开始收发"
//!   的代码路径，不需要为两种请求形式分别维护"要不要等"的分支。
//! - `OpenFailed { stream_id, reason }`：**client → runner**。client 侧拨号失败（目标真的
//!   连不上、DNS 解析失败等），把失败原因带回去，runner 据此给构建容器一个干净的连接失败
//!   响应，不是让它一直挂着等超时。
//! - `Data { stream_id, bytes }`：**双向**。某个 stream 的字节负载——runner 侧收到构建
//!   容器发来的字节就带 `Data` 过来；client 侧从目标服务器读到响应字节也带 `Data` 回去。
//! - `Close { stream_id }`：**双向**。这个 stream 的某一端关闭了连接（构建容器关了它那头，
//!   或者目标服务器关了它那头），通知对端跟着关掉另一头，不留半开连接。

use std::io;

/// `stream_id`：runner 本地代理每接受一个新的构建容器连接就分配一个，在这条 WS 连接的
/// 生命周期内单调递增、不复用——不需要处理"回绕后撞上还没关闭的旧 id"这种边界，一次
/// 构建的并发连接数远不到 `u32` 溢出的量级。
pub type StreamId = u32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayMessage {
    Open {
        stream_id: StreamId,
        host: String,
        port: u16,
    },
    OpenOk {
        stream_id: StreamId,
    },
    OpenFailed {
        stream_id: StreamId,
        reason: String,
    },
    Data {
        stream_id: StreamId,
        bytes: Vec<u8>,
    },
    Close {
        stream_id: StreamId,
    },
}

const TAG_OPEN: u8 = 0;
const TAG_OPEN_FAILED: u8 = 1;
const TAG_DATA: u8 = 2;
const TAG_CLOSE: u8 = 3;
const TAG_OPEN_OK: u8 = 4;

impl RelayMessage {
    /// 编码成一条完整的 WS binary frame 负载。**始终成功**（没有会失败的编码路径——所有
    /// 字段本来就是内存里已经存在的合法值，不存在"编不出来"的情况），所以不返回 `Result`。
    pub fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::new();
        match self {
            RelayMessage::Open {
                stream_id,
                host,
                port,
            } => {
                buf.push(TAG_OPEN);
                buf.extend_from_slice(&stream_id.to_be_bytes());
                buf.extend_from_slice(&port.to_be_bytes());
                let host_bytes = host.as_bytes();
                buf.extend_from_slice(&(host_bytes.len() as u32).to_be_bytes());
                buf.extend_from_slice(host_bytes);
            }
            RelayMessage::OpenFailed { stream_id, reason } => {
                buf.push(TAG_OPEN_FAILED);
                buf.extend_from_slice(&stream_id.to_be_bytes());
                let reason_bytes = reason.as_bytes();
                buf.extend_from_slice(&(reason_bytes.len() as u32).to_be_bytes());
                buf.extend_from_slice(reason_bytes);
            }
            RelayMessage::Data { stream_id, bytes } => {
                buf.push(TAG_DATA);
                buf.extend_from_slice(&stream_id.to_be_bytes());
                buf.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
                buf.extend_from_slice(bytes);
            }
            RelayMessage::Close { stream_id } => {
                buf.push(TAG_CLOSE);
                buf.extend_from_slice(&stream_id.to_be_bytes());
            }
            RelayMessage::OpenOk { stream_id } => {
                buf.push(TAG_OPEN_OK);
                buf.extend_from_slice(&stream_id.to_be_bytes());
            }
        }
        buf
    }

    /// 解码一条完整的 WS binary frame 负载。**长度字段不信任发送方**——`bytes`/`host`/
    /// `reason` 的声明长度必须跟实际剩余字节数精确匹配，任何截断/超长都报错，不会因为
    /// 读越界 panic（`io::Error` 不是 `anyhow::Error`：这是纯粹的字节解析，不需要
    /// `anyhow` 的 context 链，`io::ErrorKind::InvalidData` 已经准确表达"格式不对"这个
    /// 语义，调用方按需再包一层 context）。
    pub fn decode(bytes: &[u8]) -> io::Result<Self> {
        let mut r = Reader::new(bytes);
        let tag = r.read_u8()?;
        let stream_id = r.read_u32()?;
        let msg = match tag {
            TAG_OPEN => {
                let port = r.read_u16()?;
                let host = r.read_string()?;
                RelayMessage::Open {
                    stream_id,
                    host,
                    port,
                }
            }
            TAG_OPEN_FAILED => {
                let reason = r.read_string()?;
                RelayMessage::OpenFailed { stream_id, reason }
            }
            TAG_DATA => {
                let data = r.read_bytes()?;
                RelayMessage::Data {
                    stream_id,
                    bytes: data,
                }
            }
            TAG_CLOSE => RelayMessage::Close { stream_id },
            TAG_OPEN_OK => RelayMessage::OpenOk { stream_id },
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("relay protocol: 未知消息 tag {other}"),
                ));
            }
        };
        r.expect_exhausted()?;
        Ok(msg)
    }
}

/// 最小的手写游标读取器——只服务本文件的解码需求，不是一个通用工具。
struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let end = self.pos.checked_add(n).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "relay protocol: 长度字段溢出")
        })?;
        if end > self.buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "relay protocol: 消息在声明长度之前就截断了",
            ));
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn read_u16(&mut self) -> io::Result<u16> {
        Ok(u16::from_be_bytes(
            self.take(2)?.try_into().expect("take(2) 长度已确认"),
        ))
    }

    fn read_u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_be_bytes(
            self.take(4)?.try_into().expect("take(4) 长度已确认"),
        ))
    }

    fn read_bytes(&mut self) -> io::Result<Vec<u8>> {
        let len = self.read_u32()? as usize;
        Ok(self.take(len)?.to_vec())
    }

    fn read_string(&mut self) -> io::Result<String> {
        let bytes = self.read_bytes()?;
        String::from_utf8(bytes).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("relay protocol: 字符串字段不是合法 UTF-8: {e}"),
            )
        })
    }

    /// 解码完成后必须精确消费完所有字节——多余的尾部字节意味着格式跟预期不一致（比如
    /// 编解码两端的协议版本不一致），如实报错，不是悄悄忽略。
    fn expect_exhausted(&self) -> io::Result<()> {
        if self.pos != self.buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "relay protocol: 消息解码完成后还剩 {} 字节未消费",
                    self.buf.len() - self.pos
                ),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(msg: RelayMessage) {
        let encoded = msg.encode();
        let decoded = RelayMessage::decode(&encoded)
            .unwrap_or_else(|e| panic!("解码失败: {e}, 原始消息: {msg:?}"));
        assert_eq!(decoded, msg, "编码再解码应该精确还原原始消息");
    }

    #[test]
    fn round_trips_every_message_variant() {
        roundtrip(RelayMessage::Open {
            stream_id: 1,
            host: "10.0.7.238".to_string(),
            port: 8081,
        });
        roundtrip(RelayMessage::OpenOk { stream_id: 1 });
        roundtrip(RelayMessage::OpenFailed {
            stream_id: 2,
            reason: "connection refused".to_string(),
        });
        roundtrip(RelayMessage::Data {
            stream_id: 3,
            bytes: vec![1, 2, 3, 255, 0],
        });
        roundtrip(RelayMessage::Close { stream_id: 4 });
    }

    #[test]
    fn round_trips_empty_and_boundary_values() {
        roundtrip(RelayMessage::Open {
            stream_id: 0,
            host: String::new(),
            port: 0,
        });
        roundtrip(RelayMessage::Open {
            stream_id: u32::MAX,
            host: "x".repeat(500),
            port: u16::MAX,
        });
        roundtrip(RelayMessage::Data {
            stream_id: 1,
            bytes: Vec::new(),
        });
        // 带非 ASCII 字节的负载（构建流量本身是任意字节，不能假设都是文本）。
        roundtrip(RelayMessage::Data {
            stream_id: 1,
            bytes: vec![0xff, 0x00, 0xfe, 0x7f],
        });
    }

    #[test]
    fn decode_rejects_truncated_messages_instead_of_panicking() {
        let full = RelayMessage::Open {
            stream_id: 1,
            host: "example.com".to_string(),
            port: 443,
        }
        .encode();
        for cut in 0..full.len() {
            let result = RelayMessage::decode(&full[..cut]);
            assert!(
                result.is_err(),
                "截断到 {cut} 字节应该报解码错误，不应该 panic 或者恰好解码成功"
            );
        }
    }

    #[test]
    fn decode_rejects_unknown_tag() {
        let bytes = [255u8, 0, 0, 0, 1]; // 未知 tag=255 + 随便 4 字节 stream_id
        let result = RelayMessage::decode(&bytes);
        assert!(
            result.is_err(),
            "未知的消息 tag 应该报错，不应该被静默忽略或者 panic"
        );
    }

    #[test]
    fn decode_rejects_trailing_garbage_after_a_complete_message() {
        let mut bytes = RelayMessage::Close { stream_id: 1 }.encode();
        bytes.push(0xaa); // 多塞一个字节
        let result = RelayMessage::decode(&bytes);
        assert!(
            result.is_err(),
            "解码完一条完整消息后如果还有多余字节，应该报错，不能默默丢弃"
        );
    }

    #[test]
    fn decode_rejects_string_that_is_not_valid_utf8() {
        let mut bytes = vec![TAG_OPEN_FAILED];
        bytes.extend_from_slice(&1u32.to_be_bytes()); // stream_id
        bytes.extend_from_slice(&2u32.to_be_bytes()); // reason 声明长度 = 2
        bytes.extend_from_slice(&[0xff, 0xfe]); // 非法 UTF-8 字节
        let result = RelayMessage::decode(&bytes);
        assert!(result.is_err(), "reason 字段不是合法 UTF-8 时应该报错");
    }
}
