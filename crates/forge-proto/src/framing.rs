//! Iroh 数据面 JSON frame 编解码（13-01 §7.2）。
//!
//! 所有控制 header 用「4 字节无符号大端长度前缀 + UTF-8 JSON body」的帧格式。这是手写模块
//! （同 `relay_protocol.rs`），不套本 crate 其它模块那套「zod → JSON Schema → typify」生成链——
//! 理由同 relay_protocol.rs 文件头：这是自定义的二进制帧格式，不是 JSON REST 端点。
//!
//! 关键安全约束（13-01 §7.2）：**禁止用 `read_to_end` 接收未校验的任意 body**。长度前缀先于
//! body 校验，`MAX_JSON_FRAME_BYTES` 封顶，超限/截断/非法 UTF-8 都返回 `FrameError` 而不是
//! 静默吞掉或无限分配。

use std::io;

use serde::{de::DeserializeOwned, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// 单个 JSON frame 的长度上限（13-01 §7.2）。控制 header 都很小，64 KiB 足够；上限的存在是为了
/// 让「声明长度」先于「分配」被校验，避免对端报一个天文数字就 OOM。
pub const MAX_JSON_FRAME_BYTES: usize = 64 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("JSON frame 长度 {size} 超过上限 {MAX_JSON_FRAME_BYTES}")]
    FrameTooLarge { size: usize },
    #[error("JSON frame 被截断（读长度前缀或 body 时流提前结束）")]
    Truncated,
    #[error("JSON frame body 不是合法 UTF-8: {0}")]
    InvalidUtf8(#[from] std::str::Utf8Error),
    #[error("body 声明长度 {length} 超过读取上限 {limit}")]
    BodyTooLarge { length: u64, limit: u64 },
    #[error("body 被截断：期望 {expected} 字节，流提前结束")]
    BodyTruncated { expected: u64 },
    #[error("底层 IO 错误: {0}")]
    Io(#[from] io::Error),
    #[error("JSON 序列化/反序列化失败: {0}")]
    Json(#[from] serde_json::Error),
}

/// 把一个 `io::Error` 分类：`UnexpectedEof` 是「流提前结束」的截断，其余原样透传。
fn map_eof(e: io::Error) -> FrameError {
    if e.kind() == io::ErrorKind::UnexpectedEof {
        FrameError::Truncated
    } else {
        FrameError::Io(e)
    }
}

/// 写一个 JSON frame：先写 4 字节大端长度，再写序列化后的 JSON bytes。序列化后先校验长度
/// 是否超限，超限直接拒绝（不写任何字节到 writer）。
pub async fn write_json_frame<W, T>(writer: &mut W, value: &T) -> Result<(), FrameError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > MAX_JSON_FRAME_BYTES {
        return Err(FrameError::FrameTooLarge { size: bytes.len() });
    }
    let len = (bytes.len() as u32).to_be_bytes();
    writer.write_all(&len).await?;
    writer.write_all(&bytes).await?;
    Ok(())
}

/// 读一个 JSON frame：先读 4 字节长度前缀（先校验 ≤ 上限再分配），再精确读 body、校验 UTF-8、
/// 反序列化。只读一个 frame 的精确字节数，绝不 over-read 到下一个 frame。
pub async fn read_json_frame<R, T>(reader: &mut R) -> Result<T, FrameError>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).await.map_err(map_eof)?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_JSON_FRAME_BYTES {
        return Err(FrameError::FrameTooLarge { size: len });
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await.map_err(map_eof)?;
    let text = std::str::from_utf8(&buf)?;
    Ok(serde_json::from_str(text)?)
}

/// 精确复制 `length` 字节的 body：先校验 `length ≤ limit`（拒绝超限），再精确读满 `length` 字节
/// 写到 writer。流在 `length` 之前结束 → `BodyTruncated`。返回实际复制的字节数（成功时 == length）。
///
/// 这是 13-01 §7.2「禁止 read_to_end 接收未校验 body」的落点：调用方先声明长度、过 limit 闸，
/// 这里只按声明长度精确读，不把整条流无界读进内存。
pub async fn copy_exact_with_limit<R, W>(
    reader: &mut R,
    writer: &mut W,
    length: u64,
    limit: u64,
) -> Result<u64, FrameError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    if length > limit {
        return Err(FrameError::BodyTooLarge { length, limit });
    }
    let mut remaining = length;
    let mut buf = [0u8; 8192];
    while remaining > 0 {
        let to_read = remaining.min(buf.len() as u64) as usize;
        let n = reader.read(&mut buf[..to_read]).await?;
        if n == 0 {
            return Err(FrameError::BodyTruncated { expected: length });
        }
        writer.write_all(&buf[..n]).await?;
        remaining -= n as u64;
    }
    Ok(length)
}

/// `decode_meta_then_bytes` 的错误：body 结构不对（缺长度前缀/声明长度越界/JSON 解析失败）。
#[derive(Debug, thiserror::Error)]
pub enum MetaThenBytesError {
    #[error("body 不足 4 字节（缺 meta 长度前缀）")]
    TooShort,
    #[error("meta 声明长度 {declared} 超过 body 剩余 {available} 字节")]
    MetaTooLong { declared: usize, available: usize },
    #[error("meta JSON 反序列化失败: {0}")]
    Json(#[from] serde_json::Error),
}

/// 把「长度前缀的 JSON 段 + 原始字节段」拼成一个复合 body（**不**套 `MAX_JSON_FRAME_BYTES`）。
///
/// changeset 的 wire 格式：`ChangesetMeta`（大工程全量 diff 时 upserts 列表会超过 64KiB）拼在
/// tar 前面作为 body，header 只留 `{project, rulesHash}` 小字段——meta 的尺寸上限由调用方的
/// `max_sync_bytes`（2 GiB）约束，而不是 framing 层的 64KiB。
pub fn encode_meta_then_bytes<T: Serialize>(meta: &T, bytes: &[u8]) -> Result<Vec<u8>, serde_json::Error> {
    let meta_json = serde_json::to_vec(meta)?;
    let mut body = Vec::with_capacity(4 + meta_json.len() + bytes.len());
    body.extend_from_slice(&(meta_json.len() as u32).to_be_bytes());
    body.extend_from_slice(&meta_json);
    body.extend_from_slice(bytes);
    Ok(body)
}

/// 拆回 `(meta, 剩余字节)`。长度前缀按 4 字节大端（与 `write_json_frame` 同款），但**不**校验
/// `MAX_JSON_FRAME_BYTES`——允许 meta 超过 64KiB（这正是它跟 `read_json_frame` 的区别）。
pub fn decode_meta_then_bytes<T: DeserializeOwned>(body: &[u8]) -> Result<(T, &[u8]), MetaThenBytesError> {
    if body.len() < 4 {
        return Err(MetaThenBytesError::TooShort);
    }
    let meta_len = u32::from_be_bytes(body[0..4].try_into().expect("body.len() >= 4")) as usize;
    let meta_end = 4usize.checked_add(meta_len).ok_or(MetaThenBytesError::MetaTooLong {
        declared: meta_len,
        available: body.len() - 4,
    })?;
    if meta_end > body.len() {
        return Err(MetaThenBytesError::MetaTooLong {
            declared: meta_len,
            available: body.len() - 4,
        });
    }
    let meta: T = serde_json::from_slice(&body[4..meta_end])?;
    Ok((meta, &body[meta_end..]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt, duplex};

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Sample {
        name: String,
        n: u32,
    }

    /// 只接受不超过 `max_write` 的单次写入。它不是性能基准：用途是区分
    /// 「边读边写」和「先整块读完、最后一次性写盘」两种实现；生产接收路径必须复用
    /// `copy_exact_with_limit`，否则这条反证只是在测一个没人调用的 helper。
    struct MaxWriteSizeWriter {
        max_write: usize,
        write_sizes: Vec<usize>,
        bytes: Vec<u8>,
    }

    impl MaxWriteSizeWriter {
        fn new(max_write: usize) -> Self {
            Self {
                max_write,
                write_sizes: Vec::new(),
                bytes: Vec::new(),
            }
        }
    }

    impl AsyncWrite for MaxWriteSizeWriter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            if buf.len() > self.max_write {
                return Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("单次写入 {} 字节超过测试允许的 {} 字节", buf.len(), self.max_write),
                )));
            }
            self.write_sizes.push(buf.len());
            self.bytes.extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// 注入 ENOSPC：复制 helper 必须保留原始 IO kind，接收 service 才能精确将它
    /// 映射为 `DISK_FULL`，而不是把磁盘满误报成 body 截断或无信息的成功。
    #[derive(Default)]
    struct StorageFullWriter {
        attempts: usize,
    }

    impl AsyncWrite for StorageFullWriter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            self.attempts += 1;
            Poll::Ready(Err(std::io::Error::from(std::io::ErrorKind::StorageFull)))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn 往返_正常帧() {
        let (mut a, mut b) = duplex(1024);
        write_json_frame(
            &mut a,
            &Sample {
                name: "hello".into(),
                n: 42,
            },
        )
        .await
        .unwrap();
        let got: Sample = read_json_frame(&mut b).await.unwrap();
        assert_eq!(got, Sample { name: "hello".into(), n: 42 });
    }

    #[tokio::test]
    async fn 零字节帧_空_body_不是合法_json() {
        // 长度前缀 = 0 是合法长度（≤ 上限），不会误报 FrameTooLarge/Truncated；但空 body 不是
        // 合法 JSON，反序列化阶段报 Json 错误。证明 0 字节边界被正确处理、不 panic。
        let (mut a, mut b) = duplex(1024);
        a.write_all(&0u32.to_be_bytes()).await.unwrap();
        drop(a);
        let err: FrameError = read_json_frame::<_, serde_json::Value>(&mut b).await.unwrap_err();
        assert!(matches!(err, FrameError::Json(_)), "空 body 应报 Json 错误: {err}");
    }

    #[tokio::test]
    async fn 恰好_64k_帧_合法() {
        let (mut a, mut b) = duplex(MAX_JSON_FRAME_BYTES * 2 + 8);
        // 字符串值序列化成 `"xxx..."`，前后引号 2 字节开销，65534 字符 → 恰好 65536 字节边界。
        let value = serde_json::Value::String("x".repeat(MAX_JSON_FRAME_BYTES - 2));
        assert_eq!(serde_json::to_vec(&value).unwrap().len(), MAX_JSON_FRAME_BYTES);
        write_json_frame(&mut a, &value).await.unwrap();
        let got: serde_json::Value = read_json_frame(&mut b).await.unwrap();
        assert_eq!(got.as_str().unwrap().len(), MAX_JSON_FRAME_BYTES - 2);
    }

    #[tokio::test]
    async fn 超过_64k_帧_写端拒绝() {
        let (mut a, _b) = duplex(MAX_JSON_FRAME_BYTES * 2 + 16);
        let big = Sample {
            name: "x".repeat(MAX_JSON_FRAME_BYTES + 1),
            n: 1,
        };
        let err = write_json_frame(&mut a, &big).await.unwrap_err();
        assert!(matches!(err, FrameError::FrameTooLarge { .. }), "应报 FrameTooLarge: {err}");
    }

    #[tokio::test]
    async fn 读端长度前缀超限_拒绝() {
        let (mut a, mut b) = duplex(1024);
        // 手写一个「声明长度 = MAX+1」的长度前缀，不写 body。
        let len = (MAX_JSON_FRAME_BYTES as u32 + 1).to_be_bytes();
        a.write_all(&len).await.unwrap();
        let err: FrameError = read_json_frame::<_, serde_json::Value>(&mut b).await.unwrap_err();
        assert!(matches!(err, FrameError::FrameTooLarge { .. }), "应报 FrameTooLarge: {err}");
    }

    #[tokio::test]
    async fn 截断_长度前缀不全_报截断() {
        let (mut a, mut b) = duplex(1024);
        a.write_all(&[0x00, 0x00]).await.unwrap(); // 只写 2 字节长度前缀就关流
        drop(a);
        let err: FrameError = read_json_frame::<_, serde_json::Value>(&mut b).await.unwrap_err();
        assert!(matches!(err, FrameError::Truncated), "应报 Truncated: {err}");
    }

    #[tokio::test]
    async fn 截断_body不足声明长度_报截断() {
        let (mut a, mut b) = duplex(1024);
        // 声明 10 字节 body，只写 3 字节就关流。
        a.write_all(&10u32.to_be_bytes()).await.unwrap();
        a.write_all(b"abc").await.unwrap();
        drop(a);
        let err: FrameError = read_json_frame::<_, serde_json::Value>(&mut b).await.unwrap_err();
        assert!(matches!(err, FrameError::Truncated), "应报 Truncated: {err}");
    }

    #[tokio::test]
    async fn 非法_utf8_body_报错() {
        let (mut a, mut b) = duplex(1024);
        let bad = [0xffu8, 0xfe, 0xfd];
        a.write_all(&(bad.len() as u32).to_be_bytes()).await.unwrap();
        a.write_all(&bad).await.unwrap();
        let err: FrameError = read_json_frame::<_, serde_json::Value>(&mut b).await.unwrap_err();
        assert!(matches!(err, FrameError::InvalidUtf8(_)), "应报 InvalidUtf8: {err}");
    }

    #[tokio::test]
    async fn trailing_bytes_不被下一帧吞掉() {
        // 连续写两帧，读第一帧后，第二帧仍能被精确读回——证明 read_json_frame 不 over-read。
        let (mut a, mut b) = duplex(1024);
        write_json_frame(&mut a, &Sample { name: "first".into(), n: 1 }).await.unwrap();
        write_json_frame(&mut a, &Sample { name: "second".into(), n: 2 }).await.unwrap();
        drop(a);
        let first: Sample = read_json_frame(&mut b).await.unwrap();
        assert_eq!(first.name, "first");
        let second: Sample = read_json_frame(&mut b).await.unwrap();
        assert_eq!(second.name, "second");
    }

    #[tokio::test]
    async fn copy_exact_with_limit_精确长度() {
        let (mut a, mut b) = duplex(1024);
        a.write_all(b"0123456789abcdef").await.unwrap();
        drop(a);
        let mut out = Vec::new();
        let n = copy_exact_with_limit(&mut b, &mut out, 8, 100).await.unwrap();
        assert_eq!(n, 8);
        assert_eq!(out, b"01234567");
        // 剩余 8 字节仍在流里，可继续读。
        let mut rest = Vec::new();
        b.read_to_end(&mut rest).await.unwrap();
        assert_eq!(rest, b"89abcdef");
    }

    #[tokio::test]
    async fn copy_exact_with_limit_声明长度超限_拒绝且零写入() {
        let (mut a, mut b) = duplex(1024);
        a.write_all(b"0123456789").await.unwrap();
        let mut writer = MaxWriteSizeWriter::new(8 * 1024);
        let err = copy_exact_with_limit(&mut b, &mut writer, 100, 10).await.unwrap_err();
        assert!(matches!(err, FrameError::BodyTooLarge { .. }), "应报 BodyTooLarge: {err}");
        assert!(writer.write_sizes.is_empty(), "声明长度超限必须在读写前拒绝，实际已写入 {:?}", writer.write_sizes);
        assert!(writer.bytes.is_empty(), "声明长度超限时落盘目标必须保持空");
    }

    /// 反证「先整块读入 Vec，最后一次写盘」：writer 拒绝任何超过 8KiB 的单次写。
    /// 撤销 `copy_exact_with_limit` 的生产复用、退回 `read_exact(Vec)` 后一次写盘时，
    /// 此处会在单次写入大小上当场失败，而不是靠机器 RSS/耗时这种环境相关信号猜测。
    #[tokio::test]
    async fn copy_exact_with_limit_大_body_分块写入而非整块写入() {
        const CHUNK: usize = 8 * 1024;
        let payload: Vec<u8> = (0..(CHUNK * 3 + 17)).map(|i| (i % 251) as u8).collect();
        let (mut sender, mut receiver) = duplex(64 * 1024);
        sender.write_all(&payload).await.unwrap();
        drop(sender);

        let mut writer = MaxWriteSizeWriter::new(CHUNK);
        let copied = copy_exact_with_limit(&mut receiver, &mut writer, payload.len() as u64, payload.len() as u64)
            .await
            .expect("大 body 应按固定小块完整写入");

        assert_eq!(copied, payload.len() as u64);
        assert_eq!(writer.bytes, payload, "分块写入后的字节必须逐字节保持一致");
        assert!(writer.write_sizes.len() >= 4, "{} 字节应拆成至少四次写入，实际 {:?}", writer.bytes.len(), writer.write_sizes);
        assert!(writer.write_sizes.iter().all(|&n| n <= CHUNK), "任一次写入都不能超过 {CHUNK} 字节，实际 {:?}", writer.write_sizes);
    }

    #[tokio::test]
    async fn copy_exact_with_limit_写入磁盘满错误原样上抛() {
        let (mut sender, mut receiver) = duplex(1024);
        sender.write_all(b"body").await.unwrap();
        drop(sender);

        let mut writer = StorageFullWriter::default();
        let err = copy_exact_with_limit(&mut receiver, &mut writer, 4, 4).await.unwrap_err();
        assert!(matches!(err, FrameError::Io(ref io_err) if io_err.kind() == std::io::ErrorKind::StorageFull), "应保留 StorageFull，实际 {err}");
        assert_eq!(writer.attempts, 1, "首次写失败后不应继续尝试写入");
    }

    #[tokio::test]
    async fn copy_exact_with_limit_流提前结束_报截断() {
        let (mut a, mut b) = duplex(1024);
        a.write_all(b"abc").await.unwrap();
        drop(a);
        let err = copy_exact_with_limit(&mut b, &mut Vec::new(), 10, 100).await.unwrap_err();
        assert!(matches!(err, FrameError::BodyTruncated { .. }), "应报 BodyTruncated: {err}");
    }

    /// 反证：`encode/decode_meta_then_bytes` 的复合 body 不受 64KiB 上限约束——meta 序列化后超过
    /// `MAX_JSON_FRAME_BYTES` 也能 round-trip（大工程全量 diff 的 ChangesetMeta 场景）。撤销「meta
    /// 挪进 body」的修复（回到把 ChangesetMeta 塞 header、走 write_json_frame 的旧 wire），这里
    /// 大于 64KiB 的 meta 会 FrameTooLarge、断言失败。
    #[test]
    fn meta_then_bytes_超过_64k_往返() {
        let meta = Sample { name: "x".repeat(MAX_JSON_FRAME_BYTES + 1024), n: 7 };
        let tar = vec![0u8, 1, 2, 3, 4];
        let body = encode_meta_then_bytes(&meta, &tar).unwrap();
        assert!(body.len() > MAX_JSON_FRAME_BYTES, "复合 body 应超过 64KiB，实际 {}", body.len());
        let (back, rest): (Sample, &[u8]) = decode_meta_then_bytes(&body).unwrap();
        assert_eq!(back, meta, "meta round-trip 后应相等");
        assert_eq!(rest, tar.as_slice(), "剩余字节应是原 tar");
    }

    #[test]
    fn meta_then_bytes_结构坏_报错() {
        // 空 body / 不足 4 字节 → TooShort。
        assert!(matches!(decode_meta_then_bytes::<Sample>(&[]), Err(MetaThenBytesError::TooShort)));
        assert!(matches!(decode_meta_then_bytes::<Sample>(&[0, 1, 2]), Err(MetaThenBytesError::TooShort)));
        // 声明 meta 长度 100 但 body 只有 6 字节 → MetaTooLong（不是截断 meta JSON 后误判）。
        let mut body = Vec::new();
        body.extend_from_slice(&100u32.to_be_bytes());
        body.extend_from_slice(&[0u8; 6]);
        assert!(
            matches!(decode_meta_then_bytes::<Sample>(&body), Err(MetaThenBytesError::MetaTooLong { .. })),
            "声明 meta 长度超过 body 实际长度应报 MetaTooLong"
        );
    }
}
