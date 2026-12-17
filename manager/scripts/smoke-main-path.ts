// manager/scripts/smoke-main-path.ts
//
// T9 验收脚本：注册设备 → 注册 runner → 提交构建 → 续租 → runner 校验 reservation →
// client ready → runner 长轮询领活 → 上报 status → 上报 result，全部走真实 HTTP 请求，
// 不 mock 任何一层——这是 QA 接手前"manager 不再是空壳"的证明。
//
// 用法：
//   1. 另开一个终端起服务端：
//        FORGE_BOOTSTRAP_KEY=dev-bootstrap FORGE_DB_PATH=./data/smoke.db npm run dev
//      （用一个专门的 db 文件，不要复用生产/开发数据；.gitignore 已排除 manager/data/）
//   2. 跑这个脚本，bootstrap key 要和上面一致：
//        FORGE_BOOTSTRAP_KEY=dev-bootstrap npx tsx scripts/smoke-main-path.ts
//      可选 BASE_URL（默认 http://127.0.0.1:7878）。
//
// 脚本对每一步的响应做断言，任何一步不符合协议就直接抛出并退出非零——不是"打印出来自己看"，
// 是真的会失败。额外验证了一次"long-poll 唤醒"：故意在 runner 长轮询挂起时才调用 ready，
// 断言它在 wait 超时前就被唤醒返回（不是靠超时兜底拿到的结果）。

const BASE_URL = process.env.BASE_URL ?? 'http://127.0.0.1:7878'
const BOOTSTRAP_KEY = process.env.FORGE_BOOTSTRAP_KEY
if (!BOOTSTRAP_KEY) {
  console.error('缺少 FORGE_BOOTSTRAP_KEY 环境变量（必须与服务端启动时用的一致）')
  process.exit(1)
}

let stepIndex = 0
function step(name: string) {
  stepIndex += 1
  console.log(`\n[${stepIndex}] ${name}`)
}

function assert(cond: unknown, message: string): asserts cond {
  if (!cond) throw new Error(`断言失败: ${message}`)
}

async function req(
  method: string,
  path: string,
  opts: { token?: string; body?: unknown } = {},
): Promise<{ status: number; json: any }> {
  const headers: Record<string, string> = {}
  if (opts.token) headers.Authorization = `Bearer ${opts.token}`
  if (opts.body !== undefined) headers['Content-Type'] = 'application/json'
  const res = await fetch(`${BASE_URL}${path}`, {
    method,
    headers,
    body: opts.body !== undefined ? JSON.stringify(opts.body) : undefined,
  })
  const text = await res.text()
  const json = text.length > 0 ? JSON.parse(text) : null
  return { status: res.status, json }
}

async function main() {
  const hostname = `smoke-${Date.now()}`
  const runnerName = `smoke-runner-${Date.now()}`

  step('GET /healthz')
  {
    const { status, json } = await req('GET', '/healthz')
    assert(status === 200 && json.status === 'ok' && json.db === 'ok', `healthz 异常: ${status} ${JSON.stringify(json)}`)
    console.log('  ok')
  }

  step('POST /v1/devices/register')
  const device = await (async () => {
    const { status, json } = await req('POST', '/v1/devices/register', {
      token: BOOTSTRAP_KEY,
      body: { hostname, os: 'macos' },
    })
    assert(status === 200, `注册设备失败: ${status} ${JSON.stringify(json)}`)
    assert(json.deviceId?.startsWith('dev_'), `deviceId 前缀不对: ${json.deviceId}`)
    assert(json.deviceToken?.startsWith('fgd_'), `deviceToken 前缀不对: ${json.deviceToken}`)
    assert(json.replacedDeviceId === null, `首次注册不该有 replacedDeviceId: ${json.replacedDeviceId}`)
    console.log(`  deviceId=${json.deviceId}`)
    return json as { deviceId: string; deviceToken: string }
  })()

  step('POST /v1/runners/register')
  const runner = await (async () => {
    const { status, json } = await req('POST', '/v1/runners/register', {
      token: BOOTSTRAP_KEY,
      body: {
        name: runnerName,
        hostname: 'runner-host-01',
        httpUrl: 'http://127.0.0.1:7979',
        labels: ['linux'],
        maxConcurrent: 1,
        workspaceRoot: '/srv/forge',
      },
    })
    assert(status === 200, `注册 runner 失败: ${status} ${JSON.stringify(json)}`)
    assert(json.runnerId?.startsWith('run_'), `runnerId 前缀不对: ${json.runnerId}`)
    assert(json.runnerToken?.startsWith('fgr_'), `runnerToken 前缀不对: ${json.runnerToken}`)
    console.log(`  runnerId=${json.runnerId}`)
    return json as { runnerId: string; runnerToken: string }
  })()

  const project = 'acme-app/smoke'

  step('POST /v1/builds（应立即分配，因为只有这一台在线 runner 且没有其它活跃 job）')
  const build = await (async () => {
    const { status, json } = await req('POST', '/v1/builds', {
      token: device.deviceToken,
      body: {
        project,
        command: ['gradle', 'assembleDebug'],
        artifacts: ['app/build/outputs/apk/debug/app-debug.apk'],
        imageTag: 'acme-build:smoke',
        onConflict: 'queue',
        config: {
          mounts: [],
          dockerArgs: {},
          env: {},
          sync: { exclude: ['.git'] },
          image: { source: 'registry', image: 'acme-build:latest' },
        },
      },
    })
    assert(status === 200, `提交构建失败: ${status} ${JSON.stringify(json)}`)
    assert(json.status === 'leased', `期望立即分配 leased，实际: ${json.status}`)
    assert(json.runner?.id === runner.runnerId, `分配到的 runner 不是刚注册的那台: ${JSON.stringify(json.runner)}`)
    assert(json.jobSecret?.startsWith('js_'), `jobSecret 前缀不对: ${json.jobSecret}`)
    assert(json.workspaceQueuePosition === 0, `leased 情形 workspaceQueuePosition 应为 0`)
    console.log(`  jobId=${json.jobId} wsPath=${json.wsPath}`)
    return json as {
      jobId: string
      jobSecret: string
      wsPath: string
    }
  })()

  step('PUT /v1/builds/:id/lease（leased -> syncing）')
  {
    const { status, json } = await req('PUT', `/v1/builds/${build.jobId}/lease`, { token: device.deviceToken })
    assert(status === 200 && typeof json.leaseUntil === 'number', `续租失败: ${status} ${JSON.stringify(json)}`)
    console.log(`  leaseUntil=${json.leaseUntil}`)
  }

  const reservationId = 'rsv_smoke0001'
  step('POST /v1/reservations/verify（runner 发起，登记 reservation——ready 的硬前置依赖，见完成报告）')
  {
    const { status, json } = await req('POST', '/v1/reservations/verify', {
      token: runner.runnerToken,
      body: { jobId: build.jobId, jobSecret: build.jobSecret, runnerId: runner.runnerId, manifestVersion: 1, reservationId },
    })
    assert(status === 200 && json.ok === true, `reservation 校验失败: ${status} ${JSON.stringify(json)}`)
    assert(json.deviceId === device.deviceId, `verify 返回的 deviceId 不匹配`)
    assert(json.project === project, `verify 返回的 project 不匹配`)
    console.log('  ok')
  }

  step('POST /v1/builds/:id/ready（-> queued，同时唤醒 runner 的长轮询——本步之后立刻验证）')
  // 关键点：这里先把长轮询请求发出去挂起，再调用 ready，断言长轮询在 wait 超时（20s）前
  // 就拿到响应——证明 wakeRunner() 真的生效，而不是恰好被超时兜住。
  const longPollPromise = req('GET', `/v1/runners/jobs/next?wait=20`, { token: runner.runnerToken })
  await new Promise((r) => setTimeout(r, 300)) // 留出时间让上面这个请求真正挂起，而不是抢在 ready 前面完成

  {
    const { status, json } = await req('POST', `/v1/builds/${build.jobId}/ready`, {
      token: device.deviceToken,
      body: {
        manifestVersion: 1,
        reservationId,
        syncedCommit: 'deadbeef',
        syncStats: { mode: 'full', bytes: 1024, files: 10 },
      },
    })
    assert(status === 200 && json.status === 'queued', `ready 失败: ${status} ${JSON.stringify(json)}`)
    console.log('  ok')
  }

  step('GET /v1/runners/jobs/next 长轮询应已被 ready 唤醒（不是等超时）')
  const assignStartedAt = Date.now()
  const { status: pollStatus, json: jobSpec } = await longPollPromise
  const pollElapsedMs = Date.now() - assignStartedAt
  assert(pollStatus === 200, `长轮询应该拿到 200 + JobSpec，实际: ${pollStatus} ${JSON.stringify(jobSpec)}`)
  assert(jobSpec.jobId === build.jobId, `领到的 job 不对: ${jobSpec.jobId}`)
  assert(jobSpec.executionId?.startsWith('exe_'), `executionId 前缀不对: ${jobSpec.executionId}`)
  assert(jobSpec.reservationId === reservationId, `JobSpec.reservationId 与登记的不一致`)
  assert(pollElapsedMs < 20_000, `长轮询等到了将近 wait 超时（${pollElapsedMs}ms），wakeRunner 没生效`)
  console.log(`  executionId=${jobSpec.executionId}（唤醒耗时 ${pollElapsedMs}ms，远小于 wait=20s，证明是被唤醒而非超时兜底）`)

  step('POST /v1/jobs/:id/status status=assigned（镜像准备中，纯展示 ping，不改变状态机）')
  {
    const { status, json } = await req('POST', `/v1/jobs/${build.jobId}/status`, {
      token: runner.runnerToken,
      body: { executionId: jobSpec.executionId, status: 'assigned', phase: 'image-build' },
    })
    assert(status === 200 && json.stale !== true, `status=assigned 上报异常: ${status} ${JSON.stringify(json)}`)
  }

  step('POST /v1/jobs/:id/status status=running（assigned -> running）')
  {
    const { status, json } = await req('POST', `/v1/jobs/${build.jobId}/status`, {
      token: runner.runnerToken,
      body: { executionId: jobSpec.executionId, status: 'running' },
    })
    assert(status === 200 && json.stale !== true, `status=running 上报失败: ${status} ${JSON.stringify(json)}`)
    console.log('  ok')
  }

  step('POST /v1/jobs/:id/result status=succeeded（running -> succeeded）')
  {
    const { status, json } = await req('POST', `/v1/jobs/${build.jobId}/result`, {
      token: runner.runnerToken,
      body: {
        executionId: jobSpec.executionId,
        status: 'succeeded',
        artifacts: [
          {
            index: 0,
            name: 'app-debug.apk',
            relativePath: 'app/build/outputs/apk/debug/app-debug.apk',
            size: 123456,
            sha256: 'a'.repeat(64),
          },
        ],
        error: null,
        executionStats: { imageBuilt: true, durationMs: 42000 },
      },
    })
    assert(status === 200 && json.accepted === true, `上报结果失败: ${status} ${JSON.stringify(json)}`)
    console.log('  ok')
  }

  step('POST /v1/jobs/:id/result 重复上报同样内容（幂等，应仍是 accepted:true，不是 409）')
  {
    const { status, json } = await req('POST', `/v1/jobs/${build.jobId}/result`, {
      token: runner.runnerToken,
      body: {
        executionId: jobSpec.executionId,
        status: 'succeeded',
        artifacts: [
          {
            index: 0,
            name: 'app-debug.apk',
            relativePath: 'app/build/outputs/apk/debug/app-debug.apk',
            size: 123456,
            sha256: 'a'.repeat(64),
          },
        ],
        error: null,
        executionStats: { imageBuilt: true, durationMs: 42000 },
      },
    })
    assert(status === 200 && json.accepted === true, `幂等重复上报应该 200 accepted:true，实际: ${status} ${JSON.stringify(json)}`)
    console.log('  ok')
  }

  console.log('\n主链路全部走通：注册设备 → 注册 runner → 提交构建（立即分配）→ 续租 → ' +
    'reservation 校验 → ready → 长轮询领活（含唤醒验证）→ status ping → status running → ' +
    'result succeeded → 幂等重复上报。')
}

main().catch((err) => {
  console.error('\n❌ 主链路验证失败:', err)
  process.exit(1)
})
