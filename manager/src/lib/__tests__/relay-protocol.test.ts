// manager/src/lib/__tests__/relay-protocol.test.ts
//
// 逐条对照 `crates/forge-proto/src/relay_protocol.rs` 自己的单测——两侧必须字节级兼容，
// 这份测试套件刻意跟 Rust 那份用同样的用例（边界值、截断、未知 tag、尾部垃圾、非法
// UTF-8），不是碰巧看起来像，是故意抄同一份清单，确保没有漏掉 Rust 那边验证过的某个坑。
import { describe, expect, test } from 'vitest'
import { decodeRelayMessage, encodeRelayMessage, RelayProtocolError, type RelayMessage } from '../relay-protocol.ts'

function roundtrip(msg: RelayMessage) {
  const encoded = encodeRelayMessage(msg)
  const decoded = decodeRelayMessage(encoded)
  expect(decoded).toEqual(msg)
}

describe('relay-protocol', () => {
  test('round_trips_every_message_variant', () => {
    roundtrip({ type: 'open', streamId: 1, host: '10.0.7.238', port: 8081 })
    roundtrip({ type: 'openOk', streamId: 1 })
    roundtrip({ type: 'openFailed', streamId: 2, reason: 'connection refused' })
    roundtrip({ type: 'data', streamId: 3, bytes: Buffer.from([1, 2, 3, 255, 0]) })
    roundtrip({ type: 'close', streamId: 4 })
  })

  test('round_trips_empty_and_boundary_values', () => {
    roundtrip({ type: 'open', streamId: 0, host: '', port: 0 })
    roundtrip({ type: 'open', streamId: 0xffffffff, host: 'x'.repeat(500), port: 0xffff })
    roundtrip({ type: 'data', streamId: 1, bytes: Buffer.alloc(0) })
    // 带非 ASCII 字节的负载（构建流量本身是任意字节，不能假设都是文本）。
    roundtrip({ type: 'data', streamId: 1, bytes: Buffer.from([0xff, 0x00, 0xfe, 0x7f]) })
  })

  test('decode_rejects_truncated_messages_instead_of_throwing_an_uninformative_error', () => {
    const full = encodeRelayMessage({ type: 'open', streamId: 1, host: 'example.com', port: 443 })
    for (let cut = 0; cut < full.length; cut++) {
      expect(() => decodeRelayMessage(full.subarray(0, cut)), `截断到 ${cut} 字节应该报解码错误，不应该恰好解码成功`).toThrow(RelayProtocolError)
    }
  })

  test('decode_rejects_unknown_tag', () => {
    const bytes = Buffer.from([255, 0, 0, 0, 1]) // 未知 tag=255 + 随便 4 字节 streamId
    expect(() => decodeRelayMessage(bytes)).toThrow(RelayProtocolError)
  })

  test('decode_rejects_trailing_garbage_after_a_complete_message', () => {
    const bytes = Buffer.concat([encodeRelayMessage({ type: 'close', streamId: 1 }), Buffer.from([0xaa])])
    expect(() => decodeRelayMessage(bytes)).toThrow(RelayProtocolError)
  })

  test('decode_rejects_string_that_is_not_valid_utf8', () => {
    // 手工拼一条 OpenFailed：tag + streamId + reason 声明长度=2 + 两个非法 UTF-8 字节。
    const bytes = Buffer.concat([Buffer.from([1]), Buffer.from([0, 0, 0, 1]), Buffer.from([0, 0, 0, 2]), Buffer.from([0xff, 0xfe])])
    expect(() => decodeRelayMessage(bytes)).toThrow(RelayProtocolError)
  })

  test('decode 接受 Uint8Array / ArrayBuffer 输入，不只是 Buffer——WS 消息在 axum 侧到手时是 ArrayBuffer', () => {
    const encoded = encodeRelayMessage({ type: 'close', streamId: 7 })
    const asUint8Array = new Uint8Array(encoded)
    const asArrayBuffer = asUint8Array.buffer.slice(asUint8Array.byteOffset, asUint8Array.byteOffset + asUint8Array.byteLength)
    expect(decodeRelayMessage(asUint8Array)).toEqual({ type: 'close', streamId: 7 })
    expect(decodeRelayMessage(asArrayBuffer)).toEqual({ type: 'close', streamId: 7 })
  })
})
