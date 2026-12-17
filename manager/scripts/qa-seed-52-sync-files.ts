// manager/scripts/qa-seed-52-sync-files.ts
//
// 【一次性 QA 走查工具，不是长期维护的脚本】#52（Job 详情页"同步内容"区块）走查专用——
// team-lead 拍板"走查在提交之前，不部署到共享的 forge-ctrl-01"，所以这里造一套纯本地、不需要
// 真实 runner/client/git/gradle 的数据，让 qa 能在本地 dev 环境里直接点开每一种展示分支。
// 走查结束、这批代码提交之后，这个文件大概率没有继续存在的必要（不是核心产物的一部分），
// 但也不删——万一以后同类"新增展示分支的功能"要走查，可以照抄这个手法。
//
// 【manager 这块是纯代理，不落库——这是选这条路的原因】`GET /api/jobs/:id/sync-files`
// 每次都是实时通过 runner↔manager 反向隧道（#54）转发到 runner 的
// `GET /v1/jobs/:id/sync-files`，manager 自己的 DB 只存 job 元信息（status/runnerId/
// jobSecret……），完全不存同步摘要——所以不能靠"往 job 记录里塞一份 fixture JSON"这种更
// 轻的路子，必须真的有一个"隧道对端"来应答这些请求。这里不起真实的 forge-runner 二进制
// （不需要真实 gradle/docker/git），而是照抄 `src/__tests__/tunnel-route.test.ts` 里
// `driveFakeRunner` 的手法：自己实现隧道协议的"runner 侧"，把请求转发给脚本自己起的一个
// 极简本地 HTTP 服务器，那个服务器按 job_id 直接返回手写好的 fixture JSON。
//
// job 状态机（waiting/leased/syncing/ready/queued/assigned/running/succeeded/……）这一段
// 完全走真实 HTTP 端点（/v1/builds、/v1/reservations/verify、/v1/builds/:id/ready），
// 不手改 DB——这些端点本身就是这批要走查的功能的"前提状态"，用真实、已经被测试覆盖过的
// 路径产生这些状态，比手工拼一份可能字段缺漏的 DB 行更可靠。
//
// 【用法】
//   1. 另开终端起后端（专用 db 文件，不要复用真实数据）：
//        FORGE_BOOTSTRAP_KEY=qa-52-bootstrap FORGE_DB_PATH=/tmp/forge-qa-52/manager.db npm run dev
//   2. 再开一个终端起前端（vite dev server，会把 /api /v1 代理到上面那个后端）：
//        cd web && npm run dev
//   3. 跑这个脚本（读同一个 BOOTSTRAP_KEY）：
//        FORGE_BOOTSTRAP_KEY=qa-52-bootstrap npx tsx scripts/qa-seed-52-sync-files.ts
//      脚本会一直挂着（Ctrl+C 退出）——隧道 WS 连接需要保持打开，退出脚本 = 模拟"runner
//      掉线"，这也是故意留的一个能直接测到 RUNNER_UNREACHABLE 分支的手法（见最后的说明）。
//   4. 用浏览器打开前端地址（vite 默认 http://localhost:5173，脚本启动日志里 vite 自己会
//      打印实际端口），登录页输入同一个 BOOTSTRAP_KEY 登录，按脚本打印的表格挨个打开
//      job 详情页。

import { createServer } from 'node:http'
import type { AddressInfo } from 'node:net'
import { WebSocket } from 'ws'
import { decodeRelayMessage, encodeRelayMessage } from '../src/lib/relay-protocol.ts'

const BASE_URL = process.env.BASE_URL ?? 'http://127.0.0.1:7878'
const BOOTSTRAP_KEY = process.env.FORGE_BOOTSTRAP_KEY
if (!BOOTSTRAP_KEY) {
  console.error('缺少 FORGE_BOOTSTRAP_KEY 环境变量（必须跟后端启动时用的一致）')
  process.exit(1)
}

async function req(method: string, path: string, opts: { token?: string; body?: unknown } = {}): Promise<{ status: number; json: any }> {
  const headers: Record<string, string> = {}
  if (opts.token) headers.Authorization = `Bearer ${opts.token}`
  if (opts.body !== undefined) headers['Content-Type'] = 'application/json'
  const res = await fetch(`${BASE_URL}${path}`, { method, headers, body: opts.body !== undefined ? JSON.stringify(opts.body) : undefined })
  const text = await res.text()
  return { status: res.status, json: text.length > 0 ? JSON.parse(text) : null }
}

function assert(cond: unknown, message: string): asserts cond {
  if (!cond) throw new Error(`断言失败: ${message}`)
}

const SAMPLE_CONFIG = {
  mounts: [],
  dockerArgs: {},
  env: {},
  sync: { exclude: [] },
  image: { source: 'registry' as const, image: 'img:latest' },
}

let projectCounter = 0

/** 提交一个新 job 到 `leased`——每个场景用独立的 project 名，避免"同一 (device,project)
 * 已有活跃 job 就退化成 waiting"这条真实规则干扰到本该拿到 `leased` 的场景。 */
async function submitJob(deviceToken: string) {
  projectCounter += 1
  const project = `qa52-proj-${projectCounter}`
  const { json } = await req('POST', '/v1/builds', {
    token: deviceToken,
    body: { project, command: ['gradle', 'build'], artifacts: [], imageTag: 'img:tag', onConflict: 'queue', config: SAMPLE_CONFIG },
  })
  assert(json.status === 'leased', `期望新提交的 job 落在 leased，实际是 ${json.status}: ${JSON.stringify(json)}`)
  return { jobId: json.jobId as string, jobSecret: json.jobSecret as string, project }
}

/** leased → queued：真实走 lease → reservations/verify → ready 三步，在 ready 返回
 * queued 之后停手，不再往下推进到 assigned/running——这正是 #52 可见性条件要验证的边界：
 * `queued` 状态下"同步内容"区块应该已经能显示（reserve 已经发生过），不应该被隐藏。 */
async function advanceToQueued(deviceToken: string, runnerToken: string, runnerId: string, jobId: string, jobSecret: string) {
  const lease = await req('PUT', `/v1/builds/${jobId}/lease`, { token: deviceToken })
  assert(lease.status === 200, `lease 失败: ${JSON.stringify(lease.json)}`)

  const reservationId = `rsv_${jobId.slice(-8)}`
  const verify = await req('POST', '/v1/reservations/verify', {
    token: runnerToken,
    body: { jobId, jobSecret, runnerId, manifestVersion: 1, reservationId },
  })
  assert(verify.status === 200, `reservations/verify 失败: ${JSON.stringify(verify.json)}`)

  const ready = await req('POST', `/v1/builds/${jobId}/ready`, {
    token: deviceToken,
    body: { manifestVersion: 1, reservationId, syncStats: { mode: 'full', bytes: 1, files: 1 } },
  })
  assert(ready.status === 200 && ready.json.status === 'queued', `ready 应该落到 queued，实际: ${JSON.stringify(ready.json)}`)
}

/** queued → succeeded：runner 侧长轮询领活 + 上报 running/succeeded，全部走真实端点。 */
async function advanceToSucceeded(runnerToken: string, jobId: string) {
  const next = await req('GET', '/v1/runners/jobs/next?wait=1', { token: runnerToken })
  assert(next.status === 200 && next.json.jobId === jobId, `jobs/next 应该领到刚才那个 job: ${JSON.stringify(next.json)}`)
  const executionId = next.json.executionId as string

  const running = await req('POST', `/v1/jobs/${jobId}/status`, { token: runnerToken, body: { executionId, status: 'running' } })
  assert(running.status === 200, `status=running 上报失败: ${JSON.stringify(running.json)}`)

  const result = await req('POST', `/v1/jobs/${jobId}/result`, {
    token: runnerToken,
    body: { executionId, status: 'succeeded', artifacts: [], error: null, executionStats: { imageBuilt: true, durationMs: 1000 } },
  })
  assert(result.status === 200 && result.json.accepted === true, `result 上报失败: ${JSON.stringify(result.json)}`)
}

// ── fixture：job_id → 假 runner 该怎么应答 GET /v1/jobs/:id/sync-files ──
// 直接手写 `SyncFilesResponse`（`crates/forge-runner/src/api/jobs.rs`）的 wire 形状，
// 不经过真实的 changeset/full/git-base/reserve 落盘链路——这批走查要看的是"前端怎么渲染
// 这份数据"，数据本身的正确性已经有 149 条 Rust 测试覆盖，这里不重新验证那一层。
type SyncFilesFixture = { status: number; body: unknown }
const fixtures = new Map<string, SyncFilesFixture>()

function jsonFixture(status: number, body: unknown): SyncFilesFixture {
  return { status, body }
}

const manyModified = Array.from({ length: 12 }, (_, i) => `main/src/com/acme-app/feature${i}/Handler.kt`)

async function main() {
  console.log('=== #52 QA 走查数据准备 ===\n')

  const { json: device } = await req('POST', '/v1/devices/register', { token: BOOTSTRAP_KEY, body: { hostname: 'qa-dev-mac', os: 'macos' } })
  const { json: runner } = await req('POST', '/v1/runners/register', {
    token: BOOTSTRAP_KEY,
    body: { name: 'qa-fake-runner', hostname: 'qa-fake-runner-host', httpUrl: 'http://127.0.0.1:1', labels: [], maxConcurrent: 4, workspaceRoot: '/srv/forge' },
  })
  console.log(`设备: ${device.deviceId}    runner: ${runner.runnerId}\n`)

  // ── 场景 A：leased（还没到 queued）——验证"同步内容"区块应该被隐藏 ──
  // 【真实踩过的坑，记录一下】leased 有 60s 的真实 TTL（`reducer.ts` 的
  // `LEASE_MS = 60_000`），过期会被"惰性过期"机制真的判成 `expired`——第一版这里只
  // submit 一次就撒手不管，脚本跑起来一两分钟后 qa 再点开就已经变成 expired（不再是
  // waiting/leased/syncing 中的任何一个，"同步内容"区块反而会显示出来，跟这个场景想验证
  // 的"应该隐藏"正好相反）。这里用一个持续续租的定时器保持它真的停在 leased——这也是
  // 真实 client 的行为（docs/manager 的"续租"语义），不是编造一个不会发生的状态。
  const jobLeased = await submitJob(device.deviceToken)
  setInterval(() => {
    req('PUT', `/v1/builds/${jobLeased.jobId}/lease`, { token: device.deviceToken }).catch((err) => console.error('续租 job A 失败（不影响其它场景）:', err))
  }, 45_000)

  // 场景 B（queued，卡在这一步不再前进）的 `advanceToQueued` 故意挪到最后才调用——
  // `GET /v1/runners/jobs/next` 是这个 runner 名下所有 queued job 的 FIFO 队列，如果这里
  // 提前把 B 推进 queued，后面 C~H 每一个"推进到 succeeded"调用 jobs/next 时都会先领到
  // 卡住不走的 B，而不是它们自己刚 ready 的那个——job_id 提前 submit（占住一个 project），
  // 推进到 queued 的动作留到最后，这样它入队时前面已经没有更早的 queued job 了。
  const jobQueued = await submitJob(device.deviceToken)

  // ── 场景 C：succeeded，changeset 模式，列表较长，触发搜索框（阈值 8 条）──
  const jobChangesetLong = await submitJob(device.deviceToken)
  await advanceToQueued(device.deviceToken, runner.runnerToken, runner.runnerId, jobChangesetLong.jobId, jobChangesetLong.jobSecret)
  await advanceToSucceeded(runner.runnerToken, jobChangesetLong.jobId)
  fixtures.set(jobChangesetLong.jobId, jsonFixture(200, {
    unchangedSinceLastBuild: false,
    steps: [{ mode: 'changeset', manifestVersion: 9, totalFiles: manyModified.length + 1, added: ['main/src/com/acme-app/feature0/NewThing.kt'], modified: manyModified, truncated: false }],
    stepsTruncated: false, // #64：正常场景，步数远没到上限
  }))

  // ── 场景 D：succeeded，full 模式——只报总数，不列清单 ──
  const jobFull = await submitJob(device.deviceToken)
  await advanceToQueued(device.deviceToken, runner.runnerToken, runner.runnerId, jobFull.jobId, jobFull.jobSecret)
  await advanceToSucceeded(runner.runnerToken, jobFull.jobId)
  fixtures.set(jobFull.jobId, jsonFixture(200, { unchangedSinceLastBuild: false, steps: [{ mode: 'full', manifestVersion: 12, totalFiles: 15234, truncated: false }], stepsTruncated: false }))

  // ── 场景 E（核心修复验证）：succeeded，两步——git-base 对齐 + 紧接着 changeset ──
  const jobMultiStep = await submitJob(device.deviceToken)
  await advanceToQueued(device.deviceToken, runner.runnerToken, runner.runnerId, jobMultiStep.jobId, jobMultiStep.jobSecret)
  await advanceToSucceeded(runner.runnerToken, jobMultiStep.jobId)
  fixtures.set(jobMultiStep.jobId, jsonFixture(200, {
    unchangedSinceLastBuild: false,
    steps: [
      { mode: 'full', manifestVersion: 20, totalFiles: 8421, truncated: false },
      { mode: 'changeset', manifestVersion: 21, totalFiles: 1, added: [], modified: ['main/src/com/acme-app/Draft.kt'], truncated: false },
    ],
    stepsTruncated: false,
  }))

  // ── 场景 F：succeeded，未发生新同步 ──
  const jobUnchanged = await submitJob(device.deviceToken)
  await advanceToQueued(device.deviceToken, runner.runnerToken, runner.runnerId, jobUnchanged.jobId, jobUnchanged.jobSecret)
  await advanceToSucceeded(runner.runnerToken, jobUnchanged.jobId)
  fixtures.set(jobUnchanged.jobId, jsonFixture(200, { unchangedSinceLastBuild: true, steps: [], stepsTruncated: false }))

  // ── 场景 G：succeeded，单步内部文件列表截断提示（`truncated: true`，不需要真的攒够
  // 5000 条）——注意这跟下面场景 I 的 `stepsTruncated` 是两个独立维度，这里只测前者。
  const jobTruncated = await submitJob(device.deviceToken)
  await advanceToQueued(device.deviceToken, runner.runnerToken, runner.runnerId, jobTruncated.jobId, jobTruncated.jobSecret)
  await advanceToSucceeded(runner.runnerToken, jobTruncated.jobId)
  fixtures.set(jobTruncated.jobId, jsonFixture(200, {
    unchangedSinceLastBuild: false,
    steps: [{ mode: 'changeset', manifestVersion: 30, totalFiles: 12000, added: manyModified.slice(0, 5), modified: manyModified.slice(5), truncated: true }],
    stepsTruncated: false,
  }))

  // ── 场景 I（#64）：succeeded，步数本身超过 runner 侧上限被截断——`stepsTruncated: true`，
  // 不需要真的推 200+ 次 changeset，这里直接构造 fixture 模拟"丢了最老几步、留最新 3 步"。
  const jobStepsTruncated = await submitJob(device.deviceToken)
  await advanceToQueued(device.deviceToken, runner.runnerToken, runner.runnerId, jobStepsTruncated.jobId, jobStepsTruncated.jobSecret)
  await advanceToSucceeded(runner.runnerToken, jobStepsTruncated.jobId)
  fixtures.set(jobStepsTruncated.jobId, jsonFixture(200, {
    unchangedSinceLastBuild: false,
    steps: [
      { mode: 'changeset', manifestVersion: 198, totalFiles: 1, added: ['main/src/com/acme-app/feature1/A.kt'], truncated: false },
      { mode: 'changeset', manifestVersion: 199, totalFiles: 1, added: ['main/src/com/acme-app/feature1/B.kt'], truncated: false },
      { mode: 'changeset', manifestVersion: 200, totalFiles: 1, added: ['main/src/com/acme-app/feature1/C.kt'], truncated: false },
    ],
    stepsTruncated: true,
  }))

  // ── 场景 H：succeeded，但 runner 侧压根没有这个 job 的快照（还没 reserve 过/已回收）──
  const jobNoSnapshot = await submitJob(device.deviceToken)
  await advanceToQueued(device.deviceToken, runner.runnerToken, runner.runnerId, jobNoSnapshot.jobId, jobNoSnapshot.jobSecret)
  await advanceToSucceeded(runner.runnerToken, jobNoSnapshot.jobId)
  fixtures.set(jobNoSnapshot.jobId, jsonFixture(404, { error: '该 job 没有同步文件快照', code: 'SYNC_FILES_GONE' }))

  // 现在才把场景 B 推进到 queued——见上面 submitJob(jobQueued) 处的注释：此时它是这个
  // runner 名下唯一停留在 queued 的 job，不会被后面（其实也没有后面了）的 jobs/next 抢走。
  await advanceToQueued(device.deviceToken, runner.runnerToken, runner.runnerId, jobQueued.jobId, jobQueued.jobSecret)
  fixtures.set(jobQueued.jobId, jsonFixture(200, {
    unchangedSinceLastBuild: false,
    steps: [{ mode: 'changeset', manifestVersion: 4, totalFiles: 3, added: ['main/NewFeature.kt'], modified: ['main/AndroidManifest.xml', 'build.gradle'], truncated: false }],
    stepsTruncated: false,
  }))

  // ── 起本地 HTTP 服务器 + 隧道桥接（照抄 tunnel-route.test.ts 的 driveFakeRunner 手法）──
  const localServer = createServer((httpReq, httpRes) => {
    const url = new URL(httpReq.url ?? '/', 'http://qa-fake-runner')
    const match = /^\/v1\/jobs\/([^/]+)\/sync-files$/.exec(url.pathname)
    if (!match) {
      httpRes.writeHead(404, { 'Content-Type': 'application/json' }).end(JSON.stringify({ error: 'unknown path in qa fixture server', code: 'NOT_FOUND' }))
      return
    }
    const fixture = fixtures.get(match[1]!)
    if (!fixture) {
      httpRes.writeHead(404, { 'Content-Type': 'application/json' }).end(JSON.stringify({ error: '这个 job_id 没有配置 fixture', code: 'SYNC_FILES_GONE' }))
      return
    }
    httpRes.writeHead(fixture.status, { 'Content-Type': 'application/json' }).end(JSON.stringify(fixture.body))
  })
  await new Promise<void>((resolve) => localServer.listen(0, '127.0.0.1', resolve))
  const localPort = (localServer.address() as AddressInfo).port

  const wsUrl = BASE_URL.replace(/^http/, 'ws')
  const ws = new WebSocket(`${wsUrl}/v1/runners/${runner.runnerId}/tunnel`, { headers: { Authorization: `Bearer ${runner.runnerToken}` } })
  await new Promise<void>((resolve, reject) => {
    ws.once('open', () => resolve())
    ws.once('error', reject)
  })
  // 隧道协议的"runner 侧"最小实现——把 manager 转发过来的原始 HTTP 请求字节接到本地
  // fixture 服务器的端口上，应答再原样传回去。跟 forge-runner 真实的 `tunnel/stream.rs`
  // 做的事完全一致，只是这里不需要真的拨"自己的 axum 服务器"，拨的是上面这个 fixture
  // 服务器。
  const net = await import('node:net')
  const conns = new Map<number, InstanceType<typeof net.Socket>>()
  ws.on('message', (data: Buffer) => {
    const msg = decodeRelayMessage(data)
    if (msg.type === 'open') {
      const conn = net.connect(localPort, '127.0.0.1', () => ws.send(encodeRelayMessage({ type: 'openOk', streamId: msg.streamId })))
      conn.on('data', (chunk) => ws.send(encodeRelayMessage({ type: 'data', streamId: msg.streamId, bytes: chunk })))
      conn.on('close', () => ws.send(encodeRelayMessage({ type: 'close', streamId: msg.streamId })))
      conn.on('error', (err) => ws.send(encodeRelayMessage({ type: 'openFailed', streamId: msg.streamId, reason: err.message })))
      conns.set(msg.streamId, conn)
    } else if (msg.type === 'data') {
      conns.get(msg.streamId)?.write(msg.bytes)
    } else if (msg.type === 'close') {
      conns.get(msg.streamId)?.end()
    }
  })

  console.log('隧道已连接，fixture 服务器已就绪。用下面这个 bootstrap key 登录前端：')
  console.log(`  ${BOOTSTRAP_KEY}\n`)
  console.log('job_id 对照表（前端地址形如 http://localhost:5173/jobs/<job_id>）：\n')
  console.table([
    { 场景: 'A 隐藏（leased/syncing）', jobId: jobLeased.jobId, 期望: '"同步内容"区块不显示（续租会把它推到 syncing，属于同一组隐藏状态）' },
    { 场景: 'B 可见起点（queued）', jobId: jobQueued.jobId, 期望: '区块可见，单步 changeset' },
    { 场景: 'C changeset 长列表', jobId: jobChangesetLong.jobId, 期望: 'modified 12 条，出现搜索框' },
    { 场景: 'D full 模式', jobId: jobFull.jobId, 期望: '只显示总数，无清单' },
    { 场景: 'E 两步（核心修复）', jobId: jobMultiStep.jobId, 期望: '"共 2 步"标题 + 分段展示' },
    { 场景: 'F 未发生新同步', jobId: jobUnchanged.jobId, 期望: '"源码与上一次构建相同"' },
    { 场景: 'G 单步文件列表截断', jobId: jobTruncated.jobId, 期望: '"还有更多"提示（单类 5000 条上限那种）' },
    { 场景: 'H 无快照', jobId: jobNoSnapshot.jobId, 期望: '"这个 job 还没有同步文件信息"' },
    { 场景: 'I 步数被截断（#64）', jobId: jobStepsTruncated.jobId, 期望: '步骤列表最上面"最早的一部分步骤已经被丢弃"提示' },
  ])
  console.log('\n想测 RUNNER_UNREACHABLE：直接 Ctrl+C 结束这个脚本（隧道断开），再刷新上面\n任意一个 succeeded 场景的详情页——"同步内容"应该显示"连不上这个 job 的 runner"。\n')
  console.log('脚本会一直挂着保持隧道连接，Ctrl+C 退出。')
}

main().catch((err) => {
  console.error('\n脚本失败:', err)
  process.exit(1)
})
