#!/usr/bin/env node
// 同步 shard 一致性（docs/testing/21 §六 C7 / §九 #1）：**client 同步落到的 workspace 目录，必须就是 job 实际运行的目录。**
//
// 【历史，一段话讲完】2026-09-01 读代码发现、当天实测成立（21 号附录 A）：runner 的 HTTP 数据面八处
// `RequestIdentity{workspace_tag: None}` ⇒ 同步落在 `ws/<pid>/<name>/<name>/src`（project 名当 shard）；
// manager 的 JobSpec.workspace 用 `wst_xxx` shard ⇒ 构建跑在另一个目录。纯 http-only 时构建在空目录上跑；
// http→iroh→http 时第三次构建读到的是第二次 Iroh 同步的**陈旧内容**，client 打「✓ 同步」、exit 0、manager succeeded。
// 用户拍板**方案 A：不修 shard 管道，直接禁用 HTTP 数据面的 workspace 同步**（`network/select.rs`）。
//
// 【所以这条脚本现在验的是"禁用生效 + 禁用范围正确"，三段缺一不可（§㊸）】
//   阶段 1（http-only 必须被拒）  ：`forge` 非零退出、stderr 含自解释文案（关键词钉死）、
//                                   runner 上**根本没有**这个 project 的 workspace 目录（拒绝发生在任何同步之前）。
//   阶段 2（prefer-iroh 不能被误伤）：Iroh 可用时 prefer-iroh 必须照常成功——禁的是"回退到 HTTP"，不是 PreferIroh 本身。
//   阶段 3（iroh-only 正向对照）    ：成功、恰好 1 个 shard、等于 manager 的 workspace_tag、构建读到的 input == 本地刚写的标记。
//                                   没有阶段 2/3，"workspace 同步一律报错"这个最笨的实现也能过阶段 1。
//
// 【变异验证（team-lead 要求，2026-09-01 已做）】把 select.rs 里那道拒绝去掉（= 修复前的二进制）⇒ 阶段 1 三条全红
// （forge exit 0、无文案、出现两个 shard），回到修复前那 5 条硬失败的形态。修复后的二进制 ⇒ 全绿。
// 两次原始输出都贴在 21 号附录 A。
//
// 【断言的基准】阶段 3 的基准是"我自己写进本地 src/input.txt 的唯一标记"和"宿主经 bind mount 直读的 runner 目录树"；
// manager DB 的 `jobs.workspace_tag` 只用来定位 job 跑在哪个 shard。阶段 1 的基准是 `forge` 的退出码/输出 +
// "目录不存在"这个磁盘事实。先打原始事实、再打结论（§㊺）。
//
// 【前置】环境已 `harness/env.sh up`（默认拓扑：Iroh 能直连/走 relay，跟 iroh-direct-path.mjs 同一前提）。
// client 容器里的 /root/.forge 与 /work 会被本脚本 `rm -rf` 重写（跟 iroh-* 三条场景同一约定，不要与它们并行跑）。
//
// 跑法（宿主机）：
//   RUN_ID=$(cat tests/integration/.last-run-id)
//   COMPOSE_PROJECT_NAME=forge-$RUN_ID FORGE_TEST_ROOT=/tmp/forge-test/$RUN_ID \
//   FIXTURE_IMAGE_TAG=forge-test/fixture-executor:$RUN_ID \
//     node tests/integration/scenarios/sync-shard-consistency.mjs
//
// 退出码：0 三阶段全过；1 有断言失败；2 环境没跑起来（比如 Iroh 不可用导致阶段 2/3 无法执行——**这不算通过**，
// 一条不能执行自己对照组的场景，不该以 0 退出装成绿的）。

import { execFileSync } from 'node:child_process'
import { existsSync, readFileSync, readdirSync, statSync } from 'node:fs'
import path from 'node:path'
import { createLoopbackProject, resolveManagerBaseUrl } from './loopback-project.mjs'
import { queryJobRow } from './manager-db.mjs'

const PROJECT = requireEnv('COMPOSE_PROJECT_NAME')
const FORGE_TEST_ROOT = requireEnv('FORGE_TEST_ROOT')
const FIXTURE_IMAGE = requireEnv('FIXTURE_IMAGE_TAG')
const BOOTSTRAP_KEY = process.env.FORGE_BOOTSTRAP_KEY ?? 'forge-test-bootstrap-key'
const CLIENT = `${PROJECT}-client`
const MANAGER = `${PROJECT}-manager`
// client 容器内访问 manager 用 control 网络别名（与 iroh-direct-path.mjs 一致）；建 project 用宿主映射端口。
const MANAGER_URL_IN_NET = 'http://manager-control:7878'

// 阶段 1 要在 forge 输出里 grep 到的关键词——与 `network/select.rs::http_workspace_sync_disabled_error` 和它的
// 单测 `select_workspace_transport_rejects_http_and_does_not_fall_back` 用同一组词；改文案两处一起改。
const REJECTION_KEYWORDS = ['已废弃', '禁用', 'http-only', 'iroh-only', 'docs/testing/21']

function requireEnv(name) {
  const v = process.env[name]
  if (!v) {
    console.error(`缺少环境变量 ${name}（用法见文件头）`)
    process.exit(64)
  }
  return v
}

function sh(cmd, args) {
  try {
    return { ok: true, status: 0, out: execFileSync(cmd, args, { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }) }
  } catch (e) {
    return { ok: false, status: e.status ?? -1, out: `${e.stdout ?? ''}${e.stderr ?? ''}` }
  }
}
const execClient = (script) => sh('docker', ['exec', CLIENT, 'sh', '-c', script])

const failures = []
function record(name, ok, detail) {
  console.log(`${ok ? '✅' : '❌'} ${name}${ok ? '' : `: ${detail}`}`)
  if (!ok) failures.push(name)
}

// ── 环境 & project ─────────────────────────────────────────────────────────────
console.log(`== 环境 == compose=${PROJECT} testRoot=${FORGE_TEST_ROOT} fixture=${FIXTURE_IMAGE}`)
const created = await createLoopbackProject(resolveManagerBaseUrl(PROJECT), BOOTSTRAP_KEY, 'shard-consistency')
const wsBase = `${FORGE_TEST_ROOT}/runner/ws/${created.projectId}/${created.name}`

execClient('rm -rf /root/.forge /work && mkdir -p /root/.forge /work/src /work/.forge')
execClient(`cat > /work/.forge/config.toml <<'EOF'
name = "${created.name}"
token = "${created.token}"
manager_url = "${MANAGER_URL_IN_NET}"

[images.build]
source = "registry"
image = "${FIXTURE_IMAGE}"

[run]
image = "build"
artifacts = ["build/out.txt"]
EOF`)
console.log(`   client 版本：${execClient('forge --version 2>&1 || true').out.trim()}`)
console.log(`   client 里 git：${execClient('command -v git || echo "(no git —— 走非 git 路径 / full tar，本条不依赖 git)"').out.trim()}`)

function setMode(mode) {
  execClient(`printf '[network]\\nmode = "%s"\\n' '${mode}' > /root/.forge/config.toml`)
}
function setLocalInput(marker) {
  execClient(`printf '%s' '${marker}' > /work/src/input.txt`)
}

/** 宿主直读：`ws/<pid>/<name>/` 下每个 shard 的关键事实。*/
function snapshotShards(label) {
  const exists = existsSync(wsBase)
  const shards = exists ? readdirSync(wsBase).filter((d) => statSync(path.join(wsBase, d)).isDirectory()).sort() : []
  console.log(`   [${label}] 宿主直读 ${wsBase}/ ⇒ 目录存在=${exists} shard 目录数=${shards.length} ${JSON.stringify(shards)}`)
  const facts = {}
  for (const s of shards) {
    const inputPath = path.join(wsBase, s, 'src/src/input.txt') // workspace src/ = 工程根 ⇒ 工程里的 src/input.txt 落在 src/src/
    const outPath = path.join(wsBase, s, 'src/build/out.txt')
    const syncedInput = existsSync(inputPath) ? readFileSync(inputPath, 'utf8') : null
    const builtInput = existsSync(outPath) ? ((readFileSync(outPath, 'utf8').match(/^input=(.*)$/m) || [])[1] ?? null) : null
    facts[s] = { syncedInput, builtInput }
    console.log(`     ${s}: 同步到的 src/src/input.txt=${syncedInput === null ? '(无)' : JSON.stringify(syncedInput)}  构建产物 build/out.txt 里 input=${builtInput === null ? '(无 out.txt)' : JSON.stringify(builtInput)}`)
  }
  return { exists, shards, facts }
}

/** 跑一次真实 `forge run -- --ticks 1`，返回 forge 输出 + jobId + manager 行。*/
function forgeRun(label) {
  const r = sh('docker', ['exec', '-w', '/work', CLIENT, 'forge', 'run', '--', '--ticks', '1'])
  const interesting = r.out.split('\n').filter((l) => /同步|▶|构建完成|input\.txt|start pwd|✕|失败|降级|fallback|NO_RUNNER|废弃|禁用/.test(l))
  console.log(interesting.map((l) => `   ${l.trim()}`).join('\n'))
  const jobId = (r.out.match(/job_[A-Za-z0-9_-]+/) || [])[0] ?? null
  const row = jobId ? queryJobRow(MANAGER, jobId, ['status', 'error', 'workspace_tag', 'sync_stats']) : null
  console.log(`   [${label}] forge exit=${r.status} job=${jobId} manager=${JSON.stringify(row)}`)
  return { ...r, jobId, row }
}

/** 一次成功构建后的"shard 一致性"三连断言（阶段 2/3 共用）。*/
function assertConsistent(label, run, marker) {
  const snap = snapshotShards(label)
  const tag = run.row?.workspace_tag ?? null
  record(`${label} forge 成功（exit 0）且 manager status=succeeded`, run.ok && run.row?.status === 'succeeded',
    `forge exit=${run.status} manager=${JSON.stringify(run.row)}`)
  record(`${label} 恰好一个 shard 目录且等于 manager 的 workspace_tag`, snap.shards.length === 1 && snap.shards[0] === tag,
    `shards=${JSON.stringify(snap.shards)} workspace_tag=${tag}`)
  record(`${label} 构建读到的 input 等于本地刚写的标记（构建跑在有同步内容的目录上）`, tag !== null && snap.facts[tag]?.builtInput === marker,
    `build/out.txt 里 input=${JSON.stringify(snap.facts[tag]?.builtInput ?? null)}，期望 ${JSON.stringify(marker)}`)
  return snap
}

// ── 阶段 1：http-only 必须被明确拒绝 ────────────────────────────────────────────
console.log('\n══ 阶段 1：http-only 必须被明确拒绝（方案 A）══')
const m1 = `shard-probe-http-${Date.now()}`
setMode('http-only')
setLocalInput(m1)
const run1 = forgeRun('阶段1')
const snap1 = snapshotShards('阶段1')

record('阶段1 http-only 的 forge 以非零退出（HTTP workspace 同步被拒绝）', !run1.ok,
  `forge exit=${run1.status}——修复前它是 0：同步落到 project shard、构建在空的 wst_ shard 上跑并报成功`)
const missingKeywords = REJECTION_KEYWORDS.filter((k) => !run1.out.includes(k))
record('阶段1 拒绝文案自解释（含全部关键词）', missingKeywords.length === 0,
  `缺少关键词 ${JSON.stringify(missingKeywords)}；forge 输出尾部：${JSON.stringify(run1.out.trim().split('\n').slice(-4).join(' | '))}`)
record('阶段1 runner 上没有为这个 project 建任何 workspace 目录（拒绝发生在任何同步之前）', !snap1.exists || snap1.shards.length === 0,
  `目录存在=${snap1.exists} shards=${JSON.stringify(snap1.shards)}——修复前这里是 2 个 shard（同步一处、构建另一处）`)
record('阶段1 manager 侧 job 没有走到 succeeded', run1.row?.status !== 'succeeded',
  `manager=${JSON.stringify(run1.row)}（拒绝发生在 submit 之后、sync 之前：job 会停在 leased 等租约过期，这是预期形态）`)

// ── 阶段 2：prefer-iroh 在 Iroh 可用时必须照常成功（禁的是回退，不是 PreferIroh）──────────
console.log('\n══ 阶段 2：prefer-iroh（Iroh 可用）必须照常成功 ══')
const m2 = `shard-probe-prefer-${Date.now()}`
setMode('prefer-iroh')
setLocalInput(m2)
const run2 = forgeRun('阶段2')
if (!run2.jobId) {
  console.error('阶段 2 连 job 都没建出来——环境问题（manager/runner 没就位），不是本条要测的断言。')
  summarize()
  process.exit(2)
}
assertConsistent('阶段2', run2, m2)

// ── 阶段 3：iroh-only 正向对照 ─────────────────────────────────────────────────
console.log('\n══ 阶段 3：iroh-only 正向对照 ══')
const m3 = `shard-probe-iroh-${Date.now()}`
setMode('iroh-only')
setLocalInput(m3)
const run3 = forgeRun('阶段3')
if (!run3.ok && /NO_RUNNER|relay|Iroh 连接失败|network parameters/.test(run3.out) && run2.ok === false) {
  console.error('阶段 2/3 的 Iroh 构建都没跑成功——Iroh 在这个环境不可用，正向对照没执行，不能算通过。')
  summarize()
  process.exit(2)
}
assertConsistent('阶段3', run3, m3)

summarize()

function summarize() {
  console.log('\n========== 汇总 ==========')
  console.log(`硬失败: ${failures.length}${failures.length ? '\n  - ' + failures.join('\n  - ') : ''}`)
  console.log(`project=${created.projectId} ${created.name}  目录=${wsBase}（留着，可直接 ls 复核）`)
  if (failures.length > 0) process.exit(1)
}
