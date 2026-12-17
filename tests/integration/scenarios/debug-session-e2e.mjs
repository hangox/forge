#!/usr/bin/env node
// L3 端到端（docs/design/36 §16）：**真 manager + 真 client 代码**。
//
// 这个场景本身很薄，它做的三件事都是"只有站在环回环境外面才做得到"的：
//   ① 拉起/复用环回 manager，建一个 project 拿 project token；
//   ② 把 `FORGE_E2E_MANAGER_URL` / `FORGE_E2E_PROJECT_TOKEN` 交给
//      `crates/forge-client/tests/debug_session_e2e.rs` 里那条被门控的用例
//      （真 manager 上的"创建 → 绑定 → info → 真的执行一条命令"）；
//   ③ 核两件 Rust 那边看不到的事：**manager 的日志与表里搜不到命令原文**，
//      以及 `debug_sessions` 的**列集合**就是那 17 列（多出任何一列都说明有人开始
//      往这张表里存内容了 —— 那正是这个功能唯一不允许发生的事，而且它不会自己响）。
//
// 【为什么默认不自己 up/down】
// `harness/env.sh up` 每执行一次都会新建一整套常驻容器，而本仓库的硬规则是
// 「没有独立并行目的时禁止重复 up」（CLAUDE.md 的集成测试资源生命周期一节，那是
// 2026-09-14 留了 20 组容器之后定的）。所以默认**要求环境已经起来**（复用）。
// 需要它顺手拉起来时显式给 `--up`：那时它自己 up、自己 down（含 verify-clean），
// 并且 RUN_ID 全程显式传递。
//
// 用法（先 `source harness/lib.sh` 或直接给 --run-id）：
//   node scenarios/debug-session-e2e.mjs                 # 复用 .last-run-id 指的那个环境
//   node scenarios/debug-session-e2e.mjs --run-id t_xxx
//   node scenarios/debug-session-e2e.mjs --up            # 自己起一套、跑完自己拆

import { execFileSync, spawnSync } from 'node:child_process'
import { existsSync, readFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { createLoopbackProject, resolveManagerBaseUrl } from './loopback-project.mjs'
import { managerContainerNameFromTestRoot } from './manager-db.mjs'

const HERE = dirname(fileURLToPath(import.meta.url))
const INTEGRATION_DIR = resolve(HERE, '..')
const REPO_ROOT = resolve(INTEGRATION_DIR, '..', '..')
const STATE_FILE = resolve(INTEGRATION_DIR, '.last-run-id')
const BOOTSTRAP_KEY = process.env.FORGE_BOOTSTRAP_KEY ?? 'forge-test-bootstrap-key'

/** Rust 用例里那两条命令留下的两个字符串 —— manager 侧一个都不该看得到（都在密文里）。 */
const MARKERS = ['l3-ok', 'exit 7']

/** `debug_sessions` 的列集合（`drizzle/0033_debug_sessions.sql` 逐字）。多一列就要在这里红。 */
const EXPECTED_COLUMNS = [
  'id',
  'project_id',
  'created_by_token_id',
  'host_label',
  'client_version',
  'ttl_seconds',
  'created_at',
  'code_expires_at',
  'bound_at',
  'ended_at',
  'end_reason',
  'joiner_ip',
  'exec_count',
  'bytes_host_to_joiner',
  'bytes_joiner_to_host',
  'failed_verifier_attempts',
  'foreign_join_attempts',
].sort()

const argv = process.argv.slice(2)
const withUp = argv.includes('--up')
const runIdArg = (() => {
  const i = argv.indexOf('--run-id')
  return i >= 0 ? argv[i + 1] : null
})()

function fail(message) {
  console.error(`\n✕ ${message}`)
  process.exit(1)
}

function record(step, ok, detail = '') {
  console.log(`  ${ok ? '✓' : '✕'} ${step}${detail ? ` — ${detail}` : ''}`)
}

// ── RUN_ID ───────────────────────────────────────────────────────────────────
let deployRunId = null
let runId = runIdArg
if (!runId && existsSync(STATE_FILE)) runId = readFileSync(STATE_FILE, 'utf8').trim()
if (!runId) {
  fail(
    '没有 RUN_ID：既没给 --run-id，也没有 ' +
      `${STATE_FILE}。先起一套环境（RUN_ID="$(source harness/lib.sh && gen_run_id)"; ` +
      `bash harness/env.sh up --run-id "$RUN_ID"），或者用 --up 让本场景自己起（它跑完会自己拆）。`,
  )
}
const composeProject = `forge-${runId}`
const testRoot = `/tmp/forge-test/${runId}`

if (withUp) {
  console.log(`▶ env.sh up（run-id=${runId}）—— 本场景自己拉起来的，跑完会自己拆`)
  const up = spawnSync('bash', [resolve(INTEGRATION_DIR, 'harness/env.sh'), 'up', '--run-id', runId], {
    stdio: 'inherit',
  })
  if (up.status !== 0) fail(`env.sh up 失败（exit ${up.status}）—— 没有环境可跑，本次不产生任何结论`)
  deployRunId = runId
}

function teardown() {
  if (!deployRunId) return
  console.log(`\n▶ env.sh down（run-id=${deployRunId}）—— 本场景拉起来的，必须拆干净`)
  const down = spawnSync('bash', [resolve(INTEGRATION_DIR, 'harness/env.sh'), 'down', '--run-id', deployRunId], {
    stdio: 'inherit',
  })
  if (down.status !== 0) {
    console.error(`🔴 env.sh down 失败（exit ${down.status}）—— 容器可能还在，请手动核对`)
    process.exitCode = 1
  }
}
process.on('exit', teardown)

// ── 环境就绪 ─────────────────────────────────────────────────────────────────
console.log(`▶ 复用环回环境 run-id=${runId}（COMPOSE_PROJECT_NAME=${composeProject}）`)
let baseUrl
try {
  baseUrl = resolveManagerBaseUrl(composeProject)
} catch (err) {
  fail(
    `找不到 ${composeProject}-manager 的端口（${err.message}）。` +
      '环境没起来时就是这个样子 —— 先 up（或给本场景加 --up），不要把它当成被测对象的缺陷。',
  )
}

const health = await fetch(`${baseUrl}/healthz`)
if (health.status !== 200) fail(`manager healthz 不是 200：${health.status}`)
record('manager 健康', true, baseUrl)

// ── project token ────────────────────────────────────────────────────────────
const project = await createLoopbackProject(baseUrl, BOOTSTRAP_KEY, 'debug-session-e2e')
record('建 project 并拿到 project token', Boolean(project.token), project.name)

// ── 跑 Rust 那条门控用例 ─────────────────────────────────────────────────────
console.log('\n▶ cargo test --test debug_session_e2e 真_manager（FORGE_E2E_MANAGER_URL 已设）')
const cargo = spawnSync(
  'cargo',
  ['test', '-p', 'forge-client', '--test', 'debug_session_e2e', '真_manager', '--', '--nocapture', '--test-threads=1'],
  {
    cwd: REPO_ROOT,
    stdio: ['ignore', 'pipe', 'pipe'],
    env: { ...process.env, FORGE_E2E_MANAGER_URL: baseUrl, FORGE_E2E_PROJECT_TOKEN: project.token },
  },
)
const cargoOut = `${cargo.stdout ?? ''}${cargo.stderr ?? ''}`
process.stdout.write(cargoOut)

// 🔴 **`exit=0` 不等于"跑过了"**：用例被 `#[ignore]` 掉、或者被过滤器漏掉时，cargo 一样报
// `exit=0`（"0 passed; 0 failed; 1 ignored"），而那是**一次什么都没跑的绿灯**（§79/§114 那一族）。
// 所以判据是"输出里出现了这一条用例的 ok"，不是"退出码是 0"。
const TEST_NAME = '真_manager_端到端_创建_绑定_与执行'
const passed = new RegExp(`test ${TEST_NAME} \\.\\.\\. ok`).test(cargoOut)
const ignored = new RegExp(`test ${TEST_NAME} \\.\\.\\. ignored`).test(cargoOut)
if (ignored) {
  fail(
    `Rust 那条 L3 用例被 #[ignore] 掉了（exit=${cargo.status}，看起来是绿的）—— 本次**没有跑过**，` +
      '不产生任何结论。它被忽略的原因写在用例的文档注释里。',
  )
}
if (!passed) {
  fail(`Rust 那条 L3 用例没有跑出 ok（exit=${cargo.status}）—— 上面是它的原始输出`)
}
record('真 manager 上的创建/绑定/执行用例', true)

// ── ① manager 的日志里搜不到命令原文 ─────────────────────────────────────────
const managerContainer = managerContainerNameFromTestRoot(testRoot)
let logs = ''
try {
  logs = execFileSync('docker', ['logs', managerContainer], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] })
} catch (err) {
  // `docker logs` 把 stderr（容器的 stderr 流）也接出来了，两者都在；exit 非 0 才是真失败。
  logs = `${err.stdout ?? ''}${err.stderr ?? ''}`
}
if (!logs) fail(`拿不到 ${managerContainer} 的日志 —— 这一步不产生任何结论（不是"没有内容"，是"没读到"）`)

// 🔴 **正对照先行**（§㊺）：先证明这一份 logs 里**确实有** manager 自己写的东西，
// 否则"没搜到标记"只说明我 grep 的对象是空的 —— 那与"manager 看不到内容"完全同形。
const selfMarker = logs.includes('debug-session') || logs.includes('listening') || logs.includes('Forge')
record('正对照：manager 的日志里确实有它自己的输出', selfMarker, selfMarker ? '' : '日志看起来是空的，下面那条断言不成立')
if (!selfMarker) fail('正对照失败：这份日志里没有 manager 自己的任何输出，本次不产生结论')

for (const marker of MARKERS) {
  const hit = logs.includes(marker)
  record(`manager 日志里搜不到 ${JSON.stringify(marker)}`, !hit)
  if (hit) fail(`manager 的日志里出现了 ${JSON.stringify(marker)} —— 那是请求体里的内容，说明它在被记下来`)
}

// ── ② debug_sessions 的列集合与内容 ─────────────────────────────────────────
const probe = `
  const Database = require('better-sqlite3')
  const db = new Database(process.env.FORGE_DB_PATH, { readonly: true })
  const row = db.prepare('SELECT * FROM debug_sessions ORDER BY created_at DESC LIMIT 1').get()
  process.stdout.write(JSON.stringify(row ?? null))
`
const rowJson = execFileSync('docker', ['exec', managerContainer, 'node', '-e', probe], { encoding: 'utf8' })
const row = JSON.parse(rowJson || 'null')
if (!row) fail('debug_sessions 里一行都没有 —— 上面那条 Rust 用例明明创建过会话')
record('debug_sessions 里查到了刚才那行', true, `id=${row.id} exec_count=${row.exec_count}`)

const columns = Object.keys(row).sort()
const extra = columns.filter((c) => !EXPECTED_COLUMNS.includes(c))
const missing = EXPECTED_COLUMNS.filter((c) => !columns.includes(c))
record(
  '列集合就是那 17 列（多出任何一列 = 有人开始往这里存内容了）',
  extra.length === 0 && missing.length === 0,
  extra.length || missing.length ? `多=${extra.join(',')} 少=${missing.join(',')}` : '',
)
if (extra.length) fail(`debug_sessions 多了列 ${extra.join(',')} —— 这张表不该有内容列（§7.6）`)

for (const marker of MARKERS) {
  const hit = rowJson.includes(marker)
  record(`debug_sessions 行里搜不到 ${JSON.stringify(marker)}`, !hit)
  if (hit) fail(`debug_sessions 里出现了 ${JSON.stringify(marker)}`)
}
// 字节计数要真的动过（否则"没搜到内容"也可能只是因为这一行什么都没记）
record('这一行确实记到了命令与流量', row.exec_count >= 2 && row.bytes_joiner_to_host > 0, `bytes=${row.bytes_joiner_to_host}`)

console.log('\n✅ debug-session L3（真 manager）通过')
