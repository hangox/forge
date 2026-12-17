// manager/src/lib/tunnel-registry.ts —— runner↔manager 反向隧道（#54）的 manager 侧状态。
//
// 【一句话】runner 主动连过来的每一条隧道 WS，manager 这边用一个按 runner_id 索引的
// 内存态 Map 记着（`TunnelRegistry`）；manager 想访问某个 runner 的 HTTP 端点时，通过
// `proxyHttpRequest` 借这条已经建立的连接发一个 `Open`，把原始 HTTP 请求字节当 `Data`
// 发过去，再把 runner 回传的响应字节原样吐出来——调用方（目前是 `/api/jobs/:id/logs`）
// 不需要理解隧道协议本身的任何细节，只用管"给一段请求字节，拿一个响应字节的流"。
//
// 【为什么不落库、只用内存 Map】这个状态天然是"当前这一刻谁连着"，manager 重启后这份状态
// 本来就该清空——runner 那边无限退避重连，几秒到几十秒内会自然重新连上，不需要 manager
// 记住"重启前谁连过"。落库反而要处理"重启后一条陈旧记录"的问题，纯粹增加复杂度。
//
// 【重连语义，跟 #36 `RelaySession` 故意不同】#36 的 `relay::RelaySession` 是单次 job
// 生命周期，第二条连接尝试直接拒绝（那是 bug 的信号，不是正常场景）；这里"同一个
// runner_id 又来一条新连接"是**预期内的正常重连**（网络抖动、runner 进程重启），必须
// 接受并**替换**旧 entry——见 `TunnelRegistry.register` 的文档注释。

import { EventEmitter, on } from 'node:events'
import { decodeRelayMessage, encodeRelayMessage, type RelayMessage, type StreamId } from './relay-protocol.ts'

/** 隧道 WS 连接需要暴露的最小接口——不直接依赖 `@hono/node-server`/`ws` 的具体类型，
 * route 层负责把真实 WS 连接适配成这个形状。好处：`TunnelSession`/`TunnelRegistry` 的
 * 单测可以用一个手写的假 socket 驱动，不需要真的起 HTTP 服务器做 WS 握手。 */
export interface TunnelSocket {
  send(bytes: Uint8Array): void
  close(): void
}

export class TunnelUnavailableError extends Error {
  constructor(public readonly runnerId: string) {
    super(`没有 runner ${runnerId} 的活跃隧道会话（runner 可能离线，或者还没升级到支持这条隧道的版本）`)
    this.name = 'TunnelUnavailableError'
  }
}

export class TunnelRequestFailedError extends Error {
  constructor(
    public readonly runnerId: string,
    message: string,
  ) {
    super(message)
    this.name = 'TunnelRequestFailedError'
  }
}

const ACK_TIMEOUT_MS = 15_000

/** manager 侧一条隧道连接的完整会话——每条 WS 连接一个实例，管理这条连接上所有当前打开
 * 的 stream，负责把 runner 发来的 `Data`/`Close`（理论上不会是 `Open`——那个方向只有
 * manager 会发）按 streamId 分发。结构上是 forge-runner `tunnel::stream::StreamRegistry`
 * 的 TS 镜像，但反过来（这里是"发起方"，runner 那边才是"拨号方"）。 */
export class TunnelSession {
  private nextStreamId = 0
  private readonly streams = new Map<StreamId, EventEmitter>()
  private closed = false

  constructor(private readonly socket: TunnelSocket) {}

  /** route 层收到一帧二进制 WS 消息时调用。 */
  handleInbound(bytes: Uint8Array): void {
    let msg: RelayMessage
    try {
      msg = decodeRelayMessage(bytes)
    } catch (err) {
      console.warn(`[tunnel] 收到无法解码的消息，忽略: ${err instanceof Error ? err.message : String(err)}`)
      return
    }
    const emitter = this.streams.get(msg.streamId)
    if (!emitter) return
    // 找不到就默默丢——这个 stream 在 manager 这边可能已经自然结束了（`proxyHttpRequest`
    // 已经把 entry 摘掉），runner 侧的消息只是"来晚了"，不是协议错误，跟 forge-runner/
    // forge-client 两侧 `dispatch_inbound` 同一个理由。
    emitter.emit('message', msg)
  }

  /** 连接断开（或者被 `TunnelRegistry.register` 的新连接替换）时调用——让所有还挂着的
   * per-stream 消费者（`proxyHttpRequest` 内部的异步迭代）能收到一个"这条 stream 结束了"
   * 的信号，不是永远挂起等一个再也不会来的消息。 */
  shutdown(): void {
    if (this.closed) return
    this.closed = true
    for (const [streamId, emitter] of this.streams) {
      emitter.emit('message', { type: 'close', streamId } satisfies RelayMessage)
    }
    this.streams.clear()
    try {
      this.socket.close()
    } catch {
      // 已经在关闭路径上，忽略二次关闭可能抛出的错误（比如 socket 已经先一步断了）。
    }
  }

  /** 开一条新 stream：分配 streamId、登记分发表、发 `Open`。返回的异步迭代器会依次产出
   * 这条 stream 之后收到的每一条消息（`OpenOk`/`OpenFailed` 先到，然后是若干 `Data`，
   * 最后是 `Close`），直到连接/stream 结束才终止迭代——`proxyHttpRequest` 是唯一的
   * 消费方，这里不做更高层的语义解释（要不要重试、怎么判断"失败"），纯粹是隧道协议的
   * 消息泵。 */
  openStream(host: string, port: number): { streamId: StreamId; messages: AsyncIterableIterator<[RelayMessage]> } {
    const streamId = this.nextStreamId++
    const emitter = new EventEmitter()
    this.streams.set(streamId, emitter)
    // 【关键：`on()` 必须在这里就调，不能包一层 `async function*` 再拖到第一次 `.next()`
    // 才执行】`events.on(emitter, 'message')` 会立刻把监听器挂到 `emitter` 上——它返回的
    // 异步迭代器内部会缓冲监听器挂上之后收到的每一个事件，即使消费方还没开始 `.next()`
    // 拉取。但如果这一步被包进一个 `async function*`（异步生成器函数体在第一次 `.next()`
    // 之前根本不会开始执行，这是 JS 生成器的惰性求值语义），`on()` 的调用本身也会被推迟，
    // 监听器在那之前根本不存在——`handleInbound` 这段时间发的任何 `emit()` 都没有监听者
    // 接收，直接凭空消失，消费方第一次 `.next()` 时只会挂起等一个已经错过的事件，永远
    // 等不到。这是本模块开发时用单测真实撞上过的一个 bug（表现为测试挂起超时），不是
    // 预防性写法——之前的实现就是这样，被测试当场抓到。
    const messages = on(emitter, 'message') as AsyncIterableIterator<[RelayMessage]>
    this.send({ type: 'open', streamId, host, port })
    return { streamId, messages }
  }

  send(msg: RelayMessage): void {
    this.socket.send(encodeRelayMessage(msg))
  }

  /** `proxyHttpRequest` 处理完一条 stream（无论成功/失败/对端提前断开）后调用，摘掉分发
   * 表条目，避免内存无限增长。 */
  closeStream(streamId: StreamId): void {
    this.streams.delete(streamId)
  }
}

/** job_id/runner_id → 当前这一刻的隧道会话，见文件头"为什么不落库"。进程内单例——main
 * 装配一次，塞进 `AppDeps`，`routes/tunnel.ts`（WS 路由，写会话）和 `routes/api-jobs.ts`
 * （日志代理，读会话）共用同一个实例。 */
export class TunnelRegistry {
  private readonly sessions = new Map<string, TunnelSession>()

  /** runner 的隧道 WS 连上时调用。同一个 runner_id 再来一条新连接是**预期内的正常重连**
   * （网络抖动、runner 进程重启），不是错误——直接替换旧 entry，替换前对旧会话调
   * `shutdown()`（清理它的 stream 表、关掉底层 socket），避免两条"看起来都活着"的会话
   * 同时挂在同一个 key 下、后续请求随机选中一条已经死掉的。 */
  register(runnerId: string, socket: TunnelSocket): TunnelSession {
    const existing = this.sessions.get(runnerId)
    if (existing) {
      console.warn(`[tunnel] runner ${runnerId} 的隧道被新连接替换（正常重连场景：网络抖动或 runner 进程重启，不是异常）`)
      existing.shutdown()
    }
    const session = new TunnelSession(socket)
    this.sessions.set(runnerId, session)
    return session
  }

  /** WS 连接的 onClose 回调里调用。**只有当前登记的还是这一个 session 实例才摘掉**——
   * 如果这条连接已经被一条更新的连接替换过（`register` 已经把 map 指向了新 session），
   * 这条旧连接迟到的 onClose 事件不该把新 session 顶掉。这不是防御性过度设计：`register`
   * 替换旧连接时是同步调用 `existing.shutdown()`，但旧连接自己的 WS `onClose` 回调是
   * 异步触发的（底层 socket 真正关闭需要时间），两者之间存在一个真实的时间窗口。 */
  unregister(runnerId: string, session: TunnelSession): void {
    if (this.sessions.get(runnerId) === session) {
      this.sessions.delete(runnerId)
    }
  }

  get(runnerId: string): TunnelSession | undefined {
    return this.sessions.get(runnerId)
  }
}

function withTimeout<T>(promise: Promise<T>, ms: number, onTimeout: () => Error): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    const timer = setTimeout(() => reject(onTimeout()), ms)
    promise.then(
      (value) => {
        clearTimeout(timer)
        resolve(value)
      },
      (err) => {
        clearTimeout(timer)
        reject(err)
      },
    )
  })
}

function abortError(): Error {
  const err = new Error('代理请求已被客户端取消')
  err.name = 'AbortError'
  return err
}

/** 等待隧道消息时同时观察 HTTP 请求的 AbortSignal；页面关闭不能留下一个永远等待
 * `messages.next()` 的上游 stream。onAbort 负责发送协议 close 并结束本地 async iterator，
 * finally 仍会再次执行幂等清理。 */
function withAbort<T>(promise: Promise<T>, signal: AbortSignal | undefined, onAbort: () => void): Promise<T> {
  if (!signal) return promise
  if (signal.aborted) {
    onAbort()
    return Promise.reject(abortError())
  }
  return new Promise<T>((resolve, reject) => {
    const abort = () => {
      onAbort()
      reject(abortError())
    }
    signal.addEventListener('abort', abort, { once: true })
    promise.then(
      (value) => {
        signal.removeEventListener('abort', abort)
        resolve(value)
      },
      (err) => {
        signal.removeEventListener('abort', abort)
        reject(err)
      },
    )
  })
}

/**
 * 通过隧道代理一次到 runner 自己 HTTP 端点的原始请求——manager 侧唯一需要理解"隧道协议
 * 内部细节"的入口，其它调用方（目前是 `GET /api/jobs/:id/logs`，将来可能是产物下载/
 * CLI pull）只需要给一段拼好的原始 HTTP 请求字节，拿回一个"响应字节到达就 yield 一次"的
 * 异步生成器，不需要自己碰 `RelayMessage`/`streamId` 这些隧道内部概念——#54 设计明确
 * 要求抽成独立函数、不写死在具体路由 handler 里，就是为了让第二个消费方接入时不用重新
 * 理解一遍隧道协议。
 *
 * `targetPort` 传的是 runner `runner.toml` 里 `[runner] bind` 的端口——**runner 那边会
 * 忽略这里传的 host/port，永远只拨自己**（见 `relay-protocol.ts` 头注释"信任边界"），
 * 这里仍然按协议要求填一个值（host 固定 `127.0.0.1`），不是留空，保持协议字段语义完整、
 * 也方便日后如果 runner 侧真的需要利用这两个字段时不需要改协议只需要改 runner 的处理。
 *
 * 抛出的两种错误对应用户能看懂的两种不同状态（呼应 #54 的核心要求"能区分'真没日志'和
 * '连不上 runner'，以及'runner 没连'和'runner 连了但这次请求失败'"）：
 * - `TunnelUnavailableError`：这个 runner_id 当前完全没有活跃隧道会话——runner 离线，
 *   或者还没升级。
 * - `TunnelRequestFailedError`：隧道本身是通的，但这次具体的代理请求失败了（runner 侧
 *   拨号自己失败、等 ack 超时、连接在中途断开）。
 */
export async function* proxyHttpRequest(
  registry: TunnelRegistry,
  runnerId: string,
  requestBytes: Buffer,
  targetPort: number,
  // 只有测试需要传一个比 15 秒短的值，让"等 ack 超时"这条路径的测试不用真的等 15 秒——
  // 跟 Rust 侧 `RelayRegistry::with_wait_timeout` 同一个理由，生产代码永远用默认值。
  ackTimeoutMs = ACK_TIMEOUT_MS,
  signal?: AbortSignal,
): AsyncGenerator<Buffer> {
  if (signal?.aborted) throw abortError()
  const session = registry.get(runnerId)
  if (!session) throw new TunnelUnavailableError(runnerId)

  const { streamId, messages } = session.openStream('127.0.0.1', targetPort)
  const abortStream = () => {
    try {
      session.send({ type: 'close', streamId })
    } catch {
      // 请求本身已经在取消路径上；底层隧道断开时发不出去即可。
    }
    void messages.return?.(undefined)
  }
  try {
    const first = await withAbort(
      withTimeout(
        messages.next(),
        ackTimeoutMs,
        () => new TunnelRequestFailedError(runnerId, `等待 runner 应答这次代理请求超过 ${ackTimeoutMs}ms 仍未收到`),
      ),
      signal,
      abortStream,
    )
    if (first.done) {
      throw new TunnelRequestFailedError(runnerId, '隧道连接在收到 runner 应答之前就断开了')
    }
    // `events.on()` 每次产出的是一个"这次触发监听器时传的全部参数"组成的数组——
    // `emitter.emit('message', msg)` 只带一个参数，所以是单元素数组，这里解构取出来。
    const [ack] = first.value
    if (ack.type === 'openFailed') {
      throw new TunnelRequestFailedError(runnerId, `runner 无法访问自己的本地端口: ${ack.reason}`)
    }
    if (ack.type !== 'openOk') {
      throw new TunnelRequestFailedError(runnerId, `隧道协议错误：期望收到 openOk/openFailed，实际收到: ${ack.type}`)
    }

    session.send({ type: 'data', streamId, bytes: requestBytes })

    while (true) {
      const next = await withAbort(messages.next(), signal, abortStream)
      if (next.done) return // 连接断了，当成对端提前结束处理——已经产出的内容不重复报错，交给调用方按"响应不完整"自行判断
      const [msg] = next.value
      if (msg.type === 'data') {
        yield msg.bytes
      } else if (msg.type === 'close') {
        return
      }
      // openOk/openFailed 协议上不会再出现第二次；出现也直接忽略，不是致命错误。
    }
  } finally {
    // 【reviewer 实测揪出的真实 bug，这是修复点，#63】不管这个函数是正常收尾（收到
    // runner 发来的 `close`）、ack 超时放弃、runner 拨号失败，还是协议错误提前退出——
    // 只要走到这里，都必须主动给 runner 回一条 `close`，不能只清自己的 `streams` 表。
    // 原因：runner 那边 `serve_one_stream` 的主循环只认从 `in_rx`（也就是 manager→runner
    // 这个方向）收到的消息决定要不要退出；runner 自己因为本地目标关闭而对外发的那条
    // `close`（reader_task 那条，方向是 runner→manager）根本不会反过来让它自己的主循环
    // 退出。之前的实现只有 manager 侧清了自己的 `streams` 表、从来没有回一条 `close` 给
    // runner，导致 runner 那条 per-stream 任务和它占着的本地 TCP 连接永久挂着——
    // 不是只有 ack 超时那条边缘路径会撞上，是**每一次**正常、成功的代理请求，只要收尾
    // 走的是"runner 先发 close"这条路径，都会 100% 泄漏（reviewer 用真实的
    // `serve_one_stream` 代码+真实本地 TCP 目标复现过，不是靠推理）。
    //
    // 用 try/catch 包一层：如果这个时间点底层 WS 连接本身已经断了（`next.done` 那条分支
    // 触发的收尾），`session.send` 大概率会抛错——这种情况下 runner 那边的整条隧道连接
    // 也已经不通了，runner 会通过它自己的 `connect_and_serve` 读循环感知到连接结束
    // （虽然目前 `connect_and_serve` 并不会因此清理遗留的 per-stream 任务，这是一个独立
    // 的、范围更大的问题，这次不在这里解决），发不出去这条 close 不应该掩盖/顶替原本
    // 正在传播的真实错误。
    try {
      session.send({ type: 'close', streamId })
    } catch {
      // 连接已经不在了，发不出去也不需要额外处理——见上面的注释。
    }
    void messages.return?.(undefined)
    session.closeStream(streamId)
  }
}
