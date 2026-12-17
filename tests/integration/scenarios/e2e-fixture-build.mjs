#!/usr/bin/env node
// forge 端到端场景：真实 manager + 真实 runner + fixture-executor 镜像。
//
// client 还没写（只有骨架），所以这个脚本代替 client 发真实 HTTP 请求
// （注册设备、提交构建、续租、ready），这部分改造自 developer 的
// manager/scripts/smoke-main-path.ts。跟那份脚本的关键区别：
//   - 不模拟 runner。runner 是真实的 crates/forge-runner 二进制，已经在
//     compose 里自己注册、自己心跳、自己长轮询——这个脚本只做"client 那
//     一半"，runner 那一半（领活/docker run/status/result 上报）完全由
//     真实进程完成，不是脚本里 fetch 出来的。
//   - **reservation verify 是个例外**：T10 range 明确排除了同步/reservation
//     （见 crates/forge-runner/src/main.rs 头部注释），真实 runner 完全没有
//     调用 POST /v1/reservations/verify。这一步在真实链路里本该由 runner
//     发起，但 runner 没实现，所以这里跟 smoke-main-path.ts 一样由脚本代替
//     ——区别是这里用的是**真实 runner 已经注册好的 runnerToken**（从
//     runner-state.json 读出来的，不是脚本自己伪造的身份）。
//
// 用法（在起了 env.sh up 的 loopback 环境后，任意目录）：
//   FORGE_TEST_ROOT=/tmp/forge-test/<runId> \
//   MANAGER_BASE_URL=http://127.0.0.1:<docker compose port manager 7878 查到的端口> \
//   FIXTURE_IMAGE_TAG=forge-test/fixture-executor:<runId> \
//   node tests/integration/scenarios/e2e-fixture-build.mjs
//
// 不依赖任何 npm 包（标准 fetch + fs + child_process），可以直接在宿主机
// 用系统 node 跑，不需要进任何容器、不需要 manager 的 node_modules。
//
// 2026-08-18 事故后改动：manager 的 SQLite 库已经从 bind mount 换成
// named volume（见 tests/integration/compose.yaml manager 服务 volumes
// 那段注释、docs/testing/04-集成测试.md 十三节的完整事故记录）——宿主机
// 按路径直读这条路已经从结构上封死了，这不是疏漏，是故意的：那正是当时
// 制造那次"幽灵 job"假象的动作本身。所以下面 queryJobRow() 不再用宿主机
// sqlite3 直读文件，改成 `docker exec` 进 manager 自己的容器、用一条
// 只读连接查——这是 04 十三节 13.4 写的两种安全做法之一（另一种是先停掉
// manager，不适用于这里要在构建进行中持续轮询状态的场景）。

import { readFileSync, existsSync } from 'node:fs'
import { managerContainerNameFromTestRoot, queryJobRow as queryJobRowRaw } from './manager-db.mjs'
import { createLoopbackProject } from './loopback-project.mjs'

const FORGE_TEST_ROOT = requireEnv('FORGE_TEST_ROOT')
const BASE_URL = requireEnv('MANAGER_BASE_URL')
const FIXTURE_IMAGE_TAG = requireEnv('FIXTURE_IMAGE_TAG')
const BOOTSTRAP_KEY = process.env.FORGE_BOOTSTRAP_KEY ?? 'forge-test-bootstrap-key'
// 调用方目录约定不一样时，允许用 MANAGER_CONTAINER_NAME 显式覆盖
// `manager-db.mjs` 从 FORGE_TEST_ROOT 推出来的默认值。
const MANAGER_CONTAINER_NAME = process.env.MANAGER_CONTAINER_NAME ?? managerContainerNameFromTestRoot(FORGE_TEST_ROOT)
const RUNNER_STATE_PATH = process.env.RUNNER_STATE_PATH ?? `${FORGE_TEST_ROOT}/runner/runner-state.json`

function requireEnv(name) {
  const v = process.env[name]
  if (!v) {
    console.error(`缺少环境变量 ${name}`)
    process.exit(64)
  }
  return v
}

let stepIndex = 0
function step(name) {
  stepIndex += 1
  console.log(`\n[${stepIndex}] ${name}`)
}

function assert(cond, message) {
  if (!cond) throw new Error(`断言失败: ${message}`)
}

async function req(method, path, opts = {}) {
  const headers = {}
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

// 具体的"怎么安全地查 manager 的 SQLite 库"那套道理（named volume、只读连接、
// 为什么不能再用宿主机 sqlite3 直读）已经抽到 `manager-db.mjs`，跟 fake-client
// 的核验脚本共用，这里只做字段名对齐。
function queryJobRow(jobId) {
  const row = queryJobRowRaw(MANAGER_CONTAINER_NAME, jobId, ['status', 'error', 'artifacts_result'])
  if (!row) return null
  // 字段名对齐调用方原来的期望（status/error/artifacts）——DB 列叫
  // artifacts_result（区别于 jobs.artifacts 那一列，那是提交时的 glob 模式，
  // 不是执行结果，两者同名字段容易搞混，见 db/schema.ts）。
  return { status: row.status, error: row.error, artifacts: row.artifacts_result }
}

async function waitForTerminal(jobId, timeoutMs) {
  const startedAt = Date.now()
  while (Date.now() - startedAt < timeoutMs) {
    const row = queryJobRow(jobId)
    if (row && (row.status === 'succeeded' || row.status === 'failed' || row.status === 'canceled')) {
      return row
    }
    await new Promise((r) => setTimeout(r, 500))
  }
  throw new Error(`等待 job ${jobId} 到终态超时（${timeoutMs}ms），最后一次查到: ${JSON.stringify(queryJobRow(jobId))}`)
}

async function main() {
  step('GET /healthz')
  {
    const { status, json } = await req('GET', '/healthz')
    assert(status === 200 && json.status === 'ok' && json.db === 'ok', `healthz 异常: ${status} ${JSON.stringify(json)}`)
    console.log('  ok')
  }

  // M7 刷新（docs/design/16 §三 M7）：POST /v1/devices/register 已随 M0 删除，设备注册整条
  // 链路退场——本步骤改为「建 project 拿 project token」（管理面建档：bootstrap key 登录 →
  // POST /api/projects，token 明文只在建档响应里出现一次）。后续所有 Bearer 都是它。
  step('POST /api/projects（建 project 拿 project token，代替已删除的设备注册）')
  const projectAuth = await createLoopbackProject(BASE_URL, BOOTSTRAP_KEY, 'fixture-smoke')

  step('读取真实 runner 已经注册好的身份（runner-state.json，不是脚本伪造的）')
  const runner = await (async () => {
    assert(existsSync(RUNNER_STATE_PATH), `找不到 ${RUNNER_STATE_PATH}——真实 runner 是否已经启动并完成注册？先看 docker compose logs runner`)
    const state = JSON.parse(readFileSync(RUNNER_STATE_PATH, 'utf-8'))
    assert(state.runner_id && state.runner_token, `runner-state.json 内容不完整: ${JSON.stringify(state)}`)
    console.log(`  runnerId=${state.runner_id} epoch=${state.epoch}`)
    return { runnerId: state.runner_id, runnerToken: state.runner_token }
  })()

  const project = projectAuth.name // 建档名带唯一后缀；不带 "/"（runner 把 project 名嵌进路径 segment）

  step(`POST /v1/builds（imageTag=${FIXTURE_IMAGE_TAG}，应立即分配给刚才那台真实 runner）`)
  const build = await (async () => {
    const { status, json } = await req('POST', '/v1/builds', {
      token: projectAuth.token,
      body: {
        project,
        command: ['--ticks', '3', '--sleep-ms', '300'],
        artifacts: ['build/out.txt'],
        imageTag: FIXTURE_IMAGE_TAG,
        config: {
          mounts: [],
          dockerArgs: {},
          env: {},
          sync: { exclude: ['.git'] },
          image: { source: 'registry', image: FIXTURE_IMAGE_TAG, tag: FIXTURE_IMAGE_TAG },
        },
      },
    })
    assert(status === 200, `提交构建失败: ${status} ${JSON.stringify(json)}`)
    assert(json.status === 'leased', `期望立即分配 leased，实际: ${json.status} ${JSON.stringify(json)}`)
    assert(json.runner?.id === runner.runnerId, `分配到的 runner 不是真实 runner: ${JSON.stringify(json.runner)}`)
    console.log(`  jobId=${json.jobId} wsPath=${json.wsPath}`)
    return json
  })()

  step('PUT /v1/builds/:id/lease')
  {
    const { status, json } = await req('PUT', `/v1/builds/${build.jobId}/lease`, { token: projectAuth.token })
    assert(status === 200, `续租失败: ${status} ${JSON.stringify(json)}`)
    console.log(`  leaseUntil=${json.leaseUntil}`)
  }

  const reservationId = `rsv_e2e_${Date.now()}`
  step('POST /v1/reservations/verify（代替 runner——T10 范围没实现这一步，见脚本头部注释）')
  {
    const { status, json } = await req('POST', '/v1/reservations/verify', {
      token: runner.runnerToken,
      body: { jobId: build.jobId, jobSecret: build.jobSecret, runnerId: runner.runnerId, manifestVersion: 1, reservationId },
    })
    assert(status === 200 && json.ok === true, `reservation 校验失败: ${status} ${JSON.stringify(json)}`)
    console.log('  ok')
  }

  step('POST /v1/builds/:id/ready（真实 runner 的长轮询应该会被这一步唤醒并真正领活）')
  {
    const { status, json } = await req('POST', `/v1/builds/${build.jobId}/ready`, {
      token: projectAuth.token,
      body: {
        manifestVersion: 1,
        reservationId,
        syncedCommit: 'e2e0000',
        syncStats: { mode: 'full', bytes: 0, files: 0 },
      },
    })
    assert(status === 200 && json.status === 'queued', `ready 失败: ${status} ${JSON.stringify(json)}`)
    console.log('  ok')
  }

  step('等待真实 runner：长轮询领活 → docker run fixture-executor → status → result')
  const finalRow = await waitForTerminal(build.jobId, 30_000)
  console.log(`  最终状态: ${JSON.stringify(finalRow)}`)
  assert(finalRow.status === 'succeeded', `期望 succeeded，实际: ${finalRow.status}（error=${finalRow.error}）`)

  step('交叉验证：workspace 里真的有 fixture-executor 写出的产物文件（不只信数据库）')
  {
    const wsPath = build.wsPath
    const outPath = `${wsPath}/build/out.txt`
    assert(existsSync(outPath), `期望 ${outPath} 存在（fixture-executor 应该写过），实际不存在`)
    const content = readFileSync(outPath, 'utf-8')
    console.log(`  ${outPath}:\n${content.split('\n').map((l) => '    ' + l).join('\n')}`)
  }

  console.log('\n端到端全部走通：注册设备 → 提交构建（真实 runner 立即分配）→ 续租 → ' +
    'reservation 校验 → ready → 真实 runner 长轮询领活 → 真实 docker run fixture-executor → ' +
    'succeeded，且 workspace 产物文件真实存在。')
}

main().catch((err) => {
  console.error('\n❌ 端到端验证失败:', err)
  process.exit(1)
})
