// manager/src/lib/relay-protocol.ts —— runner↔manager 反向隧道（#54）的二进制多路复用协议，
// TypeScript 这一侧的实现。
//
// 【这不是新协议，是 `crates/forge-proto/src/relay_protocol.rs` 的逐字节对照移植】#36
// （构建流量中继）已经设计并真实网络验证过这套协议：1 字节 tag + 大端定长整数字段 +
// 长度前缀的变长字节/字符串字段，5 种消息（Open/OpenOk/OpenFailed/Data/Close），每条消息
// 对应一个完整的 WS binary frame（WS 协议本身已经提供消息边界，不需要消息级长度前缀）。
// #54 把 manager 也变成这套协议的一个消费方（角色跟 #36 反过来：这里 manager 发 `Open`、
// runner 拨号并回 `OpenOk`/`OpenFailed`/`Data`/`Close`），协议本身**一个字节都不改**——
// 两侧编解码必须字节级兼容，所以这份 TS 实现不是"参考 Rust 的设计另起一份"，是照着 Rust
// 那份的 tag 值、字段顺序、字节序（大端）、长度前缀规则逐条搬过来，包括"解码完必须精确
// 消费完所有字节，多余字节报错"这条不变量。手写不引入二进制序列化库的理由跟 Rust 那份
// 文档注释一致：消息集合只有 5 种、字段都是定长整数/长度前缀字节串，手写不到 150 行，
// 比引入依赖 + 保证跨语言字节级兼容更直接。
//
// ⚠️ `Open.host`/`Open.port` 在这个方向上的语义：manager 发的这两个字段**会被 runner 侧
// 忽略**——runner 永远只拨自己的本地端口，不信任 manager 传来的拨号目标，见
// `crates/forge-runner/src/tunnel` 模块头文档"信任边界"一节。这里仍然按协议要求填两个值
// （见 `tunnel-registry.ts` 怎么填），只是如实记录这两个字段目前没有被对端使用。

export type StreamId = number

export type RelayMessage =
  | { type: 'open'; streamId: StreamId; host: string; port: number }
  | { type: 'openOk'; streamId: StreamId }
  | { type: 'openFailed'; streamId: StreamId; reason: string }
  | { type: 'data'; streamId: StreamId; bytes: Buffer }
  | { type: 'close'; streamId: StreamId }

const TAG_OPEN = 0
const TAG_OPEN_FAILED = 1
const TAG_DATA = 2
const TAG_CLOSE = 3
const TAG_OPEN_OK = 4

export class RelayProtocolError extends Error {}

export function encodeRelayMessage(msg: RelayMessage): Buffer {
  switch (msg.type) {
    case 'open': {
      const hostBytes = Buffer.from(msg.host, 'utf-8')
      const buf = Buffer.alloc(1 + 4 + 2 + 4 + hostBytes.length)
      buf.writeUInt8(TAG_OPEN, 0)
      buf.writeUInt32BE(msg.streamId, 1)
      buf.writeUInt16BE(msg.port, 5)
      buf.writeUInt32BE(hostBytes.length, 7)
      hostBytes.copy(buf, 11)
      return buf
    }
    case 'openOk': {
      const buf = Buffer.alloc(1 + 4)
      buf.writeUInt8(TAG_OPEN_OK, 0)
      buf.writeUInt32BE(msg.streamId, 1)
      return buf
    }
    case 'openFailed': {
      const reasonBytes = Buffer.from(msg.reason, 'utf-8')
      const buf = Buffer.alloc(1 + 4 + 4 + reasonBytes.length)
      buf.writeUInt8(TAG_OPEN_FAILED, 0)
      buf.writeUInt32BE(msg.streamId, 1)
      buf.writeUInt32BE(reasonBytes.length, 5)
      reasonBytes.copy(buf, 9)
      return buf
    }
    case 'data': {
      const bytes = Buffer.isBuffer(msg.bytes) ? msg.bytes : Buffer.from(msg.bytes)
      const buf = Buffer.alloc(1 + 4 + 4 + bytes.length)
      buf.writeUInt8(TAG_DATA, 0)
      buf.writeUInt32BE(msg.streamId, 1)
      buf.writeUInt32BE(bytes.length, 5)
      bytes.copy(buf, 9)
      return buf
    }
    case 'close': {
      const buf = Buffer.alloc(1 + 4)
      buf.writeUInt8(TAG_CLOSE, 0)
      buf.writeUInt32BE(msg.streamId, 1)
      return buf
    }
  }
}

/** 最小的手写游标读取器——只服务本文件的解码需求，不是通用工具（跟 Rust 那份 `Reader` 同一个定位）。 */
class Reader {
  private pos = 0
  constructor(private readonly buf: Buffer) {}

  private take(n: number): Buffer {
    if (this.pos + n > this.buf.length) {
      throw new RelayProtocolError('relay protocol: 消息在声明长度之前就截断了')
    }
    const slice = this.buf.subarray(this.pos, this.pos + n)
    this.pos += n
    return slice
  }

  readU8(): number {
    return this.take(1).readUInt8(0)
  }

  readU16(): number {
    return this.take(2).readUInt16BE(0)
  }

  readU32(): number {
    return this.take(4).readUInt32BE(0)
  }

  readBytes(): Buffer {
    const len = this.readU32()
    // Buffer.from(subarray) 拷贝一份独立内存——`take()` 返回的是对底层 buffer 的视图
    // （subarray 不拷贝），返回给调用方的字节负载不应该跟这次解码用的临时 buffer 共享
    // 存储，避免后续任何一方修改造成的隐蔽数据损坏。
    return Buffer.from(this.take(len))
  }

  /**
   * 字符串字段必须是合法 UTF-8，跟 Rust 侧 `String::from_utf8` 校验失败就报错同一个
   * 不变量——**不能用 `Buffer.toString('utf-8')`**，那个方法对非法字节序列是静默替换成
   * U+FFFD，不是报错，会让两侧的"非法 UTF-8 应该拒绝"行为不一致。`TextDecoder` 的
   * `fatal: true` 选项才是能达到"遇到非法序列就抛错"效果的标准 API。
   */
  readString(): string {
    const bytes = this.readBytes()
    try {
      return new TextDecoder('utf-8', { fatal: true }).decode(bytes)
    } catch (err) {
      throw new RelayProtocolError(`relay protocol: 字符串字段不是合法 UTF-8: ${err instanceof Error ? err.message : String(err)}`)
    }
  }

  /** 解码完成后必须精确消费完所有字节——多余的尾部字节意味着格式跟预期不一致，如实报错。 */
  expectExhausted(): void {
    if (this.pos !== this.buf.length) {
      throw new RelayProtocolError(`relay protocol: 消息解码完成后还剩 ${this.buf.length - this.pos} 字节未消费`)
    }
  }
}

export function decodeRelayMessage(input: Buffer | Uint8Array | ArrayBuffer): RelayMessage {
  const buf = Buffer.isBuffer(input) ? input : input instanceof ArrayBuffer ? Buffer.from(input) : Buffer.from(input.buffer, input.byteOffset, input.byteLength)
  const r = new Reader(buf)
  const tag = r.readU8()
  const streamId = r.readU32()
  let msg: RelayMessage
  switch (tag) {
    case TAG_OPEN: {
      const port = r.readU16()
      const host = r.readString()
      msg = { type: 'open', streamId, host, port }
      break
    }
    case TAG_OPEN_OK:
      msg = { type: 'openOk', streamId }
      break
    case TAG_OPEN_FAILED: {
      const reason = r.readString()
      msg = { type: 'openFailed', streamId, reason }
      break
    }
    case TAG_DATA: {
      const bytes = r.readBytes()
      msg = { type: 'data', streamId, bytes }
      break
    }
    case TAG_CLOSE:
      msg = { type: 'close', streamId }
      break
    default:
      throw new RelayProtocolError(`relay protocol: 未知消息 tag ${tag}`)
  }
  r.expectExhausted()
  return msg
}
