// manager/src/__tests__/tunnel-route.test.ts
//
// runner↔manager 反向隧道（#54）的端到端集成测试——不是分别测 `relay-protocol.ts`/
// `tunnel-registry.ts`/`routes/tunnel.ts` 再假装拼得起来能工作：真起一个监听端口的
// `@hono/node-server`（`GET /v1/runners/:id/tunnel` 必须走真实 HTTP Upgrade 握手，光靠
// Hono 的 `app.request()` 喂不动这条路径，`http-main-path.test.ts` 那种手法在这里不适用），
// 用真实 `ws` 客户端（Node 生态标准 WS 库，`@hono/node-server` 底层也是同一个库）扮演
// "假 runner"，驱动真实的鉴权中间件 + `TunnelRegistry` + `proxyHttpRequest`——跟
// forge-runner `api/relay.rs::full_relay_round_trip_...` 和它自己 `tunnel/mod.rs` 里那条
// 用假 axum manager 驱动的端到端测试，是同一个测试哲学的第三次落地（manager 侧）。
import { serve } from '@hono/node-server'
import net, { type AddressInfo, type Socket } from 'node:net'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { WebSocket, WebSocketServer } from 'ws'
import { createApp } from '../app.ts'
import { closeDb, openDb, type Db } from '../db/client.ts'
import type { Config } from '../lib/config.ts'
import { decodeRelayMessage, encodeRelayMessage } from '../lib/relay-protocol.ts'
import { proxyHttpRequest, TunnelRequestFailedError, TunnelUnavailableError, type TunnelRegistry } from '../lib/tunnel-registry.ts'

const BOOTSTRAP_KEY = 'test-bootstrap-key'

let sqlite: ReturnType<typeof openDb>['sqlite']
let db: Db
let tunnelRegistry: TunnelRegistry
let server: ReturnType<typeof serve>
let baseWsUrl: string

beforeEach(async () => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
  const config: Config = { port: 0, dbPath: ':memory:', bootstrapKey: BOOTSTRAP_KEY, protocolCompatibility: 'observe' }
  const { app, deps } = createApp(db, config)
  tunnelRegistry = deps.tunnelRegistry

  const wss = new WebSocketServer({ noServer: true })
  server = serve({ fetch: app.fetch, port: 0, websocket: { server: wss } })
  await new Promise<void>((resolve) => server.once('listening', resolve))
  const addr = server.address() as AddressInfo
  baseWsUrl = `ws://127.0.0.1:${addr.port}`
})

afterEach(async () => {
  closeDb(sqlite)
  await new Promise<void>((resolve) => server.close(() => resolve()))
})

async function registerRunner(name = 'runner-a') {
  const res = await fetch(`http://127.0.0.1:${(server.address() as AddressInfo).port}/v1/runners/register`, {
    method: 'POST',
    headers: { Authorization: `Bearer ${BOOTSTRAP_KEY}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ name, hostname: 'h', httpUrl: 'http://127.0.0.1:7979', labels: [], maxConcurrent: 1, workspaceRoot: '/srv/forge' }),
  })
  return (await res.json()) as { runnerId: string; runnerToken: string }
}

/** 起一个真实的本地 TCP echo 服务器——扮演"runner 自己的入站 HTTP 面"，收到什么原样
 * 写回去、写完就主动关连接，跟 forge-runner `tunnel/stream.rs` 的测试同一个手法。**收到
 * 数据就立刻关连接**这一点是刻意的：真实 HTTP 响应结束时连接会关闭（或者对端读到
 * `Content-Length` 就知道读完了），`proxyHttpRequest` 的循环是靠"收到 `Close`"才终止
 * 迭代——纯 echo-不关闭 会让它正确地一直等下一块数据，那不是这个测试双工具该模拟的场景
 * （曾经真撞过：第一版没有 `conn.end()`，测试挂起超时，不是 `proxyHttpRequest` 的 bug，
 * 是这个假目标模拟的行为本身对不上"一次性响应"这个语义）。 */
function startEchoTarget(): Promise<{ port: number; close: () => void }> {
  return new Promise((resolve) => {
    const srv = net.createServer((conn) => {
      conn.on('data', (chunk) => conn.end(chunk))
    })
    srv.listen(0, '127.0.0.1', () => {
      const addr = srv.address() as AddressInfo
      resolve({ port: addr.port, close: () => srv.close() })
    })
  })
}

/** 假 runner 的最小实现：连上隧道 WS，收到 `Open` 后拨号 `target`（真实场景里 runner
 * 永远拨自己，测试里拨这个假 echo 目标即可），回 `OpenOk`，把后续 `Data` 转发给 target、
 * target 的响应再用 `Data` 传回来，收到 `Close` 或 target 断开时回 `Close`。跟
 * forge-client `relay::stream::serve_one_stream` 的职责一致，只是这里换成 TS + 真实
 * `net.Socket`。每个 `ws` 实例自己的 stream 表用闭包局部变量存，不污染 `ws` 对象本身。 */
function driveFakeRunner(ws: WebSocket, targetPort: number) {
  const conns = new Map<number, Socket>()
  ws.on('message', (data: Buffer) => {
    const msg = decodeRelayMessage(data)
    if (msg.type === 'open') {
      const conn = net.connect(targetPort, '127.0.0.1', () => {
        ws.send(encodeRelayMessage({ type: 'openOk', streamId: msg.streamId }))
      })
      conn.on('data', (chunk) => {
        ws.send(encodeRelayMessage({ type: 'data', streamId: msg.streamId, bytes: chunk }))
      })
      conn.on('close', () => {
        ws.send(encodeRelayMessage({ type: 'close', streamId: msg.streamId }))
      })
      conn.on('error', (err) => {
        ws.send(encodeRelayMessage({ type: 'openFailed', streamId: msg.streamId, reason: err.message }))
      })
      conns.set(msg.streamId, conn)
    } else if (msg.type === 'data') {
      conns.get(msg.streamId)?.write(msg.bytes)
    } else if (msg.type === 'close') {
      conns.get(msg.streamId)?.end()
    }
  })
}

describe('runner↔manager 反向隧道（#54）', () => {
  test('runner 用 Bearer runner_token 握手成功，manager 通过隧道代理一次到"runner 自己"的原始 HTTP 请求，响应字节原样收到', async () => {
    const runner = await registerRunner()
    const echo = await startEchoTarget()
    try {
      const ws = new WebSocket(`${baseWsUrl}/v1/runners/${runner.runnerId}/tunnel`, { headers: { Authorization: `Bearer ${runner.runnerToken}` } })
      await new Promise<void>((resolve, reject) => {
        ws.once('open', () => resolve())
        ws.once('error', reject)
      })
      driveFakeRunner(ws, echo.port)

      const chunks: Buffer[] = []
      for await (const chunk of proxyHttpRequest(tunnelRegistry, runner.runnerId, Buffer.from('hello through the tunnel'), 7979)) {
        chunks.push(chunk)
      }
      expect(Buffer.concat(chunks).toString()).toBe('hello through the tunnel')

      ws.close()
    } finally {
      echo.close()
    }
  })

  test('不带 Authorization 头的握手被拒绝', async () => {
    const runner = await registerRunner()
    const ws = new WebSocket(`${baseWsUrl}/v1/runners/${runner.runnerId}/tunnel`)
    const failed = await new Promise<boolean>((resolve) => {
      ws.once('open', () => resolve(false))
      ws.once('unexpected-response', () => resolve(true))
      ws.once('error', () => resolve(true))
    })
    expect(failed, '没带鉴权头应该被拒绝，不应该升级成功').toBe(true)
  })

  test('token 有效但路径里的 runner_id 跟 token 归属的 runner 不一致时被拒绝——不能用 A 的 token 给 B 建隧道', async () => {
    const runnerA = await registerRunner('runner-a')
    const runnerB = await registerRunner('runner-b')
    const ws = new WebSocket(`${baseWsUrl}/v1/runners/${runnerB.runnerId}/tunnel`, { headers: { Authorization: `Bearer ${runnerA.runnerToken}` } })
    const failed = await new Promise<boolean>((resolve) => {
      ws.once('open', () => resolve(false))
      ws.once('unexpected-response', () => resolve(true))
      ws.once('error', () => resolve(true))
    })
    expect(failed, 'runner A 的 token 不应该能给 runner B 建隧道').toBe(true)
  })

  test('runner 从未连过隧道时，proxyHttpRequest 抛 TunnelUnavailableError（manager 侧能明确区分"没连"）', async () => {
    const runner = await registerRunner()
    const gen = proxyHttpRequest(tunnelRegistry, runner.runnerId, Buffer.from('x'), 7979)
    await expect(gen.next()).rejects.toThrow(TunnelUnavailableError)
  })

  test('runner 连了隧道但本地目标拒绝连接时，proxyHttpRequest 抛 TunnelRequestFailedError（不是静默当成"没有隧道"）', async () => {
    const runner = await registerRunner()
    const ws = new WebSocket(`${baseWsUrl}/v1/runners/${runner.runnerId}/tunnel`, { headers: { Authorization: `Bearer ${runner.runnerToken}` } })
    await new Promise<void>((resolve, reject) => {
      ws.once('open', () => resolve())
      ws.once('error', reject)
    })
    // 绑一个端口立刻关掉——拿到一个真实存在过、但现在没有监听者的端口，拨号会被拒绝。
    const probe = await startEchoTarget()
    const deadPort = probe.port
    probe.close()
    driveFakeRunner(ws, deadPort)

    const gen = proxyHttpRequest(tunnelRegistry, runner.runnerId, Buffer.from('x'), 7979)
    await expect(gen.next()).rejects.toThrow(TunnelRequestFailedError)
    ws.close()
  })

  test('runner 重连（同 runner_id 第二条连接）会替换旧连接，新连接之后代理请求走的是新连接', async () => {
    const runner = await registerRunner()
    const echoOld = await startEchoTarget()
    const echoNew = await startEchoTarget()
    try {
      const wsOld = new WebSocket(`${baseWsUrl}/v1/runners/${runner.runnerId}/tunnel`, { headers: { Authorization: `Bearer ${runner.runnerToken}` } })
      await new Promise<void>((resolve, reject) => {
        wsOld.once('open', () => resolve())
        wsOld.once('error', reject)
      })
      driveFakeRunner(wsOld, echoOld.port)

      const wsNew = new WebSocket(`${baseWsUrl}/v1/runners/${runner.runnerId}/tunnel`, { headers: { Authorization: `Bearer ${runner.runnerToken}` } })
      await new Promise<void>((resolve, reject) => {
        wsNew.once('open', () => resolve())
        wsNew.once('error', reject)
      })
      driveFakeRunner(wsNew, echoNew.port)

      // 给旧连接的关闭一点时间落地（`register` 里对旧连接调用了 `shutdown()`，见
      // tunnel-registry.ts 文档注释）。
      await new Promise((r) => setTimeout(r, 50))

      const chunks: Buffer[] = []
      for await (const chunk of proxyHttpRequest(tunnelRegistry, runner.runnerId, Buffer.from('via-new-connection'), 7979)) {
        chunks.push(chunk)
      }
      expect(Buffer.concat(chunks).toString()).toBe('via-new-connection')

      wsOld.close()
      wsNew.close()
    } finally {
      echoOld.close()
      echoNew.close()
    }
  })
})
