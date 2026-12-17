// manager/src/lib/__tests__/tunnel-registry.test.ts
import { describe, expect, test, vi } from 'vitest'
import { decodeRelayMessage, encodeRelayMessage, type RelayMessage } from '../relay-protocol.ts'
import { proxyHttpRequest, TunnelRegistry, TunnelRequestFailedError, TunnelSession, TunnelUnavailableError, type TunnelSocket } from '../tunnel-registry.ts'

/** 手写假 socket——不需要真的起 WS 服务器就能驱动 `TunnelSession`/`proxyHttpRequest` 的
 * 完整逻辑，跟 forge-runner/forge-client 侧用真实 TCP/WS 但目标是本地假服务器同一个测试
 * 哲学的 TS 版本（这里更进一步：连 WS 本身都不需要真的起，因为 `TunnelSocket` 接口本来
 * 就是为了把"隧道协议逻辑"和"具体用什么 WS 库"解耦）。`sent` 记录这个假 runner"看到"的
 * 每一条消息，测试断言直接比对协议内容，不用去抓字节。 */
class FakeSocket implements TunnelSocket {
  sent: RelayMessage[] = []
  closed = false
  send(bytes: Uint8Array): void {
    // 复用真实编解码——不是自己手搓一份"看起来像"的假消息，保证测试验证的是真协议路径。
    this.sent.push(decodeRelayMessage(bytes))
  }
  close(): void {
    this.closed = true
  }
}

describe('TunnelRegistry', () => {
  test('register 后 get 能查到，unregister 后查不到', () => {
    const registry = new TunnelRegistry()
    const session = registry.register('run_1', new FakeSocket())
    expect(registry.get('run_1')).toBe(session)
    registry.unregister('run_1', session)
    expect(registry.get('run_1')).toBeUndefined()
  })

  test('get 对没登记过的 runner_id 返回 undefined', () => {
    const registry = new TunnelRegistry()
    expect(registry.get('never-registered')).toBeUndefined()
  })

  test('同一个 runner_id 再次 register 会替换旧连接并 shutdown 它（正常重连场景）', () => {
    const registry = new TunnelRegistry()
    const oldSocket = new FakeSocket()
    const oldSession = registry.register('run_1', oldSocket)
    const newSocket = new FakeSocket()
    const newSession = registry.register('run_1', newSocket)

    expect(registry.get('run_1')).toBe(newSession)
    expect(registry.get('run_1')).not.toBe(oldSession)
    expect(oldSocket.closed, '旧连接应该被 shutdown（关掉底层 socket）').toBe(true)
    expect(newSocket.closed, '新连接不应该被动到').toBe(false)
  })

  /**
   * 【核心回归测试】unregister 必须"只有当前登记的还是这个 session 实例才摘掉"——不能
   * 无条件按 runnerId 删除。真实场景：连接 A 建立、注册；连接 B（重连）建立，`register`
   * 同步把 map 指向 B 并对 A 调 `shutdown()`；A 底层 socket 真正关闭是异步的，它自己的
   * `onClose` 回调这时候才触发、调用 `unregistry.unregister('run_1', A)`——如果这里
   * 无条件删除，会把已经登记好的 B 顶掉，B 后续完全查不到，隧道表现为"莫名其妙又断了"。
   */
  test('旧连接迟到的 unregister 不应该顶掉已经替换上去的新连接', () => {
    const registry = new TunnelRegistry()
    const oldSession = registry.register('run_1', new FakeSocket())
    const newSession = registry.register('run_1', new FakeSocket()) // 模拟重连，B 已经注册上去

    // 模拟 A 的 WS onClose 回调这时候才异步触发。
    registry.unregister('run_1', oldSession)

    expect(registry.get('run_1'), 'B（新连接）不应该被 A 迟到的 unregister 影响').toBe(newSession)
  })
})

describe('TunnelSession', () => {
  test('handleInbound 把消息按 streamId 分发给正确的 stream，找不到对应 stream 时静默丢弃不抛错', async () => {
    const socket = new FakeSocket()
    const session = new TunnelSession(socket)
    const { streamId, messages } = session.openStream('127.0.0.1', 7979)

    // 先派发一条"陌生" streamId 的消息——不应该影响下面这条 stream 的正常接收。
    session.handleInbound(encodeRelayMessage({ type: 'close', streamId: streamId + 999 }))
    session.handleInbound(encodeRelayMessage({ type: 'openOk', streamId }))

    const first = await messages.next()
    expect(first.value).toEqual([{ type: 'openOk', streamId }])
  })

  test('shutdown 让所有还挂着的 stream 消费者收到一条 close，不是永远挂起', async () => {
    const session = new TunnelSession(new FakeSocket())
    const { streamId, messages } = session.openStream('127.0.0.1', 7979)

    const pending = messages.next()
    session.shutdown()

    const result = await Promise.race([pending, new Promise((_, reject) => setTimeout(() => reject(new Error('超时——shutdown 应该让挂起的消费者立刻收到消息，不应该一直等')), 500))])
    expect(result).toEqual({ done: false, value: [{ type: 'close', streamId }] })
  })
})

describe('proxyHttpRequest', () => {
  test('runner_id 没有活跃隧道时抛 TunnelUnavailableError（不是静默返回空）', async () => {
    const registry = new TunnelRegistry()
    const gen = proxyHttpRequest(registry, 'run_never_connected', Buffer.from('GET / HTTP/1.1\r\n\r\n'), 7979)
    await expect(gen.next()).rejects.toThrow(TunnelUnavailableError)
  })

  test('端到端：open→openOk→data→close 的完整代理请求，响应字节按顺序原样产出', async () => {
    const socket = new FakeSocket()
    const registry = new TunnelRegistry()
    const session = registry.register('run_1', socket)

    const gen = proxyHttpRequest(registry, 'run_1', Buffer.from('GET /v1/jobs/x/logs HTTP/1.1\r\n\r\n'), 7979)

    // 驱动异步生成器的第一步（发 Open），拿到 socket 上收到的 Open 消息里的 streamId，
    // 再模拟"假 runner"依次回 openOk → data → data → close。
    const firstYield = gen.next()
    await vi.waitFor(() => expect(socket.sent.some((m) => m.type === 'open')).toBe(true))
    const openMsg = socket.sent.find((m) => m.type === 'open')
    if (!openMsg || openMsg.type !== 'open') throw new Error('应该已经发出 open')
    expect(openMsg.host).toBe('127.0.0.1')
    expect(openMsg.port).toBe(7979)

    session.handleInbound(encodeRelayMessage({ type: 'openOk', streamId: openMsg.streamId }))
    session.handleInbound(encodeRelayMessage({ type: 'data', streamId: openMsg.streamId, bytes: Buffer.from('HTTP/1.1 200 OK\r\n\r\n') }))
    session.handleInbound(encodeRelayMessage({ type: 'data', streamId: openMsg.streamId, bytes: Buffer.from('chunk-2') }))
    session.handleInbound(encodeRelayMessage({ type: 'close', streamId: openMsg.streamId }))

    const chunks: Buffer[] = []
    for await (const chunk of { [Symbol.asyncIterator]: () => gen }) {
      chunks.push(chunk)
    }
    // firstYield 是上面手动触发的第一次 next()，它的结果也应该是第一个 data chunk。
    const first = await firstYield
    expect(first.done).toBe(false)
    if (!first.done) chunks.unshift(first.value)

    expect(Buffer.concat(chunks).toString()).toBe('HTTP/1.1 200 OK\r\n\r\nchunk-2')

    // stream 用完应该从会话的分发表里摘掉——通过再发一条同 streamId 的消息、确认它被当成
    // "陌生 stream"默默丢弃（不抛错、不影响任何东西）来间接验证，直接读私有字段不现实。
    expect(() => session.handleInbound(encodeRelayMessage({ type: 'data', streamId: openMsg.streamId, bytes: Buffer.from('late') }))).not.toThrow()

    // 【reviewer 实测揪出的真实 bug，这是它的回归测试，#63】收到 runner 发来的 `close`
    // 之后，manager 必须主动回一条 `close` 给 runner——runner 那边 `serve_one_stream`
    // 的主循环只认从 in_rx（manager→runner 方向）收到的消息决定要不要退出，runner 自己
    // 因为本地目标关闭而对外发的那条 close 不会反过来让它自己的主循环退出。用真实的
    // forge-runner 代码复现过：如果 manager 这边不回这条 close，即使是完全正常、成功的
    // 一次代理请求，runner 侧的 per-stream 任务和它占着的本地 TCP 连接也会永久挂着，
    // 不是只有 ack 超时那条边缘路径才会泄漏。
    const outboundCloses = socket.sent.filter((m) => m.type === 'close' && m.streamId === openMsg.streamId)
    expect(outboundCloses.length, 'manager 收到 runner 的 close 之后必须主动回一条 close，不能只清自己的分发表').toBeGreaterThanOrEqual(1)
  })

  test('runner 拨号自己失败（openFailed）时抛 TunnelRequestFailedError，错误信息带上 runner 给的原因', async () => {
    const socket = new FakeSocket()
    const registry = new TunnelRegistry()
    const session = registry.register('run_1', socket)

    const gen = proxyHttpRequest(registry, 'run_1', Buffer.from('GET / HTTP/1.1\r\n\r\n'), 7979)
    const pending = gen.next()
    await vi.waitFor(() => expect(socket.sent.some((m) => m.type === 'open')).toBe(true))
    const openMsg = socket.sent[0]
    if (!openMsg || openMsg.type !== 'open') throw new Error('应该已经发出 open')
    session.handleInbound(encodeRelayMessage({ type: 'openFailed', streamId: openMsg.streamId, reason: 'connection refused' }))

    await expect(pending).rejects.toThrow(TunnelRequestFailedError)
    await expect(pending.catch((e) => e)).resolves.toMatchObject({ message: expect.stringContaining('connection refused') })
  })

  test('迟迟等不到 runner 应答时超时抛 TunnelRequestFailedError，不会永远挂起', async () => {
    const registry = new TunnelRegistry()
    registry.register('run_1', new FakeSocket()) // 假 runner 什么都不回

    const gen = proxyHttpRequest(registry, 'run_1', Buffer.from('GET / HTTP/1.1\r\n\r\n'), 7979, 50 /* 短超时，测试用 */)
    await expect(gen.next()).rejects.toThrow(TunnelRequestFailedError)
  })

  /**
   * 【reviewer 实测揪出的真实 bug，这是它的回归测试，#63】ack 超时放弃这条 stream 时，
   * 之前的实现只清自己的分发表，从来不告诉 runner——如果 runner 的拨号/ack 只是稍微慢了
   * 一点（比如网络往返本身就慢，不是拨号真的卡死），迟到的 `openOk` 到达时 manager 已经
   * 不认这条 stream 了（静默丢弃），runner 那边会认为自己"发了 openOk，该等 manager 发
   * 数据了"，永远卡在等一个不会再来的消息上，本地 TCP 连接也永久占着。ack 超时这个收尾
   * 路径必须跟正常收尾一样，主动回一条 close，不能既不重试也不通知。
   */
  test('ack 超时放弃这条 stream 时，也必须主动回一条 close 给 runner，不能只清自己的账', async () => {
    const socket = new FakeSocket()
    const registry = new TunnelRegistry()
    const session = registry.register('run_1', socket)

    const gen = proxyHttpRequest(registry, 'run_1', Buffer.from('GET / HTTP/1.1\r\n\r\n'), 7979, 20 /* 短超时，测试用 */)
    await expect(gen.next()).rejects.toThrow(TunnelRequestFailedError)

    await vi.waitFor(() => expect(socket.sent.some((m) => m.type === 'open')).toBe(true))
    const openMsg = socket.sent.find((m) => m.type === 'open')
    if (!openMsg || openMsg.type !== 'open') throw new Error('应该已经发出 open')

    const outboundCloses = socket.sent.filter((m) => m.type === 'close' && m.streamId === openMsg.streamId)
    expect(outboundCloses.length, 'ack 超时放弃时也必须主动通知 runner 收尾，不能让 runner 卡在等一条永远不会来的消息上').toBeGreaterThanOrEqual(1)
  })

  test('AbortSignal 取消等待中的代理请求时，向 runner 发 close 并清理 stream', async () => {
    const socket = new FakeSocket()
    const registry = new TunnelRegistry()
    const session = registry.register('run_1', socket)
    const controller = new AbortController()
    const gen = proxyHttpRequest(registry, 'run_1', Buffer.from('GET /log-view HTTP/1.1\r\n\r\n'), 7979, 15_000, controller.signal)
    const pending = gen.next()
    await vi.waitFor(() => expect(socket.sent.some((m) => m.type === 'open')).toBe(true))
    const openMsg = socket.sent.find((m) => m.type === 'open')
    if (!openMsg || openMsg.type !== 'open') throw new Error('应该已经发出 open')

    controller.abort()
    await expect(pending).rejects.toMatchObject({ name: 'AbortError' })
    expect(socket.sent.some((m) => m.type === 'close' && m.streamId === openMsg.streamId)).toBe(true)

    // abort 后迟到的 runner 消息不得再唤醒旧 stream，也不得留下可见消费者。
    session.handleInbound(encodeRelayMessage({ type: 'openOk', streamId: openMsg.streamId }))
    expect(() => session.handleInbound(encodeRelayMessage({ type: 'data', streamId: openMsg.streamId, bytes: Buffer.from('late') }))).not.toThrow()
  })
})
