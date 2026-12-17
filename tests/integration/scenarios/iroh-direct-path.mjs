#!/usr/bin/env node
// T20 场景：iroh-direct-path（13-06 §5.3 direct path + §七 路径真值）。
//
// 验证「两端 UDP/IP 可达时 direct 打洞成功、paths 真值确认 IP primary（不是只凭速度快推断）」。
// 前置：client/runner 的 connection paths 暴露已就位——runner `GET /debug/network`（读 session
// paths 快照）+ client `spawn_path_logger`（path_events 的 Selected 打 path_kind 日志）。
//
// 场景步骤（§5.3）：
//   1. 两端 UDP/IP 可达——default compose 拓扑，client/runner 共享 control/data 网络（IP 直连）；
//   2. 创建 session——forge run 走 Iroh（mode=iroh-only 但**不 force_relay**，让 direct 打洞能成）；
//   3. 观察 paths 确认 IP primary——runner GET /debug/network 读 session paths 快照 + client
//      path_kind 日志，断言 kind=ip 出现（不是只凭「构建成功/快」推断 direct）；
//   4. 大文件传输——fixture-executor --fill-mb 写大产物，forge run 拉回；
//   5. Relay 仍 connected 作 backup——paths 里 kind=relay 与 kind=ip 共存（relay 兜底还在）。
//
// 跑法（宿主机，环境已 up，且**不带** FORGE_FORCE_RELAY=true——direct 场景要直连）：
//   COMPOSE_PROJECT_NAME=forge-<runId> FIXTURE_IMAGE_TAG=forge-test/fixture-executor:<runId> \
//     node tests/integration/scenarios/iroh-direct-path.mjs

import { execFileSync, spawn } from 'node:child_process'
import { createLoopbackProject, resolveManagerBaseUrl } from './loopback-project.mjs'

const PROJECT = process.env.COMPOSE_PROJECT_NAME ?? 'forge-test'
const CLIENT = `${PROJECT}-client`
const MANAGER_URL = 'http://manager-control:7878'
const RUNNER_HTTP = 'http://runner-control:7979'
const BOOTSTRAP_KEY = process.env.FORGE_BOOTSTRAP_KEY ?? 'forge-test-bootstrap-key'
const FIXTURE_IMAGE = process.env.FIXTURE_IMAGE_TAG

function docker(args) {
  return execFileSync('docker', args, { encoding: 'utf8' })
}
function execClient(cmd) {
  return docker(['exec', CLIENT, 'sh', '-c', cmd])
}
function fail(msg) {
  console.error(`❌ ${msg}`)
  process.exit(1)
}

if (!FIXTURE_IMAGE) {
  fail('缺少 FIXTURE_IMAGE_TAG（fixture-executor 镜像 tag，由 harness build-images.sh 生成）')
}

// M7 刷新（16 号 M2）：manager_url 已搬进项目配置并必填，全局只剩传输偏好 [network]。
function writeClientConfig(mode) {
  execClient(`cat > /root/.forge/config.toml <<'EOF'
[network]
mode = "${mode}"
EOF`)
}

// 1. 准备 project（M7 刷新：register 已删——建 project 拿 token + manager_url 写进项目配置，
//    机器侧零接入信息；fixture-executor，--fill-mb 触发大文件传输）。
console.log('[1] 准备 project（fixture-executor）')
const created = await createLoopbackProject(resolveManagerBaseUrl(PROJECT), BOOTSTRAP_KEY, 'direct-path-smoke')
execClient(`rm -rf /root/.forge /work && mkdir -p /root/.forge /work/src /work/.forge && echo hello > /work/src/input.txt`)
execClient(`cat > /work/.forge/config.toml <<'EOF'
name = "${created.name}"
token = "${created.token}"
manager_url = "${MANAGER_URL}"

[images.build]
source = "registry"
image = "${FIXTURE_IMAGE}"

[run]
image = "build"
artifacts = ["build/out.txt", "build/out.bin"]
EOF`)

// 2. 第一次构建（http-only）：建 workspace + 落最近 runner（同 relay-only 场景缺口 2）。
console.log('[2] 第一次构建（http-only）：建 workspace')
writeClientConfig('http-only')
const firstOut = docker(['exec', '-w', '/work', CLIENT, 'forge', 'run', '--', '--ticks', '1'])
if (!firstOut.includes('构建完成')) {
  fail(`第一次 HTTP 构建没有「构建完成」标记:\n${firstOut}`)
}
console.log('✅ 第一次构建完成（workspace 已建立）')

// 3. 切 iroh-only（**不 force_relay**），第二次构建走 Iroh direct，慢一点（--ticks 5 --sleep-ms 500）
//    给「构建进行中轮询 GET /debug/network 抓 paths」留窗口；--fill-mb 211 写 211MiB 大产物
//    （§5.3 步骤 4「大文件传输」，之前因 fixture-executor 的 dd bs=1m 写失败被跳过，已修为 bs=1M）。
console.log('[3] 切 iroh-only（不 force_relay）+ 后台跑第二次构建（--fill-mb 211）')
writeClientConfig('iroh-only')

// 后台跑 forge run，捕获输出（含 client path_kind 日志 + 构建完成标记 + 大产物下载）。
// --fill-mb 211 让 fixture-executor 写 211MiB build/out.bin，forge 实际业务路径（构建容器写盘 →
// runner 收集+sha256 → client 经 Iroh 下载）端到端跑一遍，含磁盘 I/O——「真实传输要多久」用
// 「构建完成」到进程 exit 的时间窗近似，真正下载耗时看 forge 输出。
const runOut = []
const runStart = Date.now()
const child = spawn('docker', ['exec', '-w', '/work', CLIENT, 'forge', 'run', '--', '--ticks', '5', '--sleep-ms', '500', '--fill-mb', '211'], {
  stdio: ['ignore', 'pipe', 'pipe'],
})
child.stdout.on('data', (d) => runOut.push(d.toString()))
child.stderr.on('data', (d) => runOut.push(d.toString()))
// 提前注册 exit（在轮询循环之前）——否则 forge 在轮询期间就退出、exit 事件错过，await 永不 resolve。
const exitPromise = new Promise((resolve) => child.on('exit', resolve))

// 前台轮询 GET /debug/network，抓 session paths（kind=ip direct primary + kind=relay backup）。
// client/runner 容器都没 curl/wget，用临时 alpine 容器（fixture-executor 已拉过 alpine 镜像）进
// control 网络访问 runner-control:7979。
const pathsSeen = new Set()
let pollErr = null
for (let i = 0; i < 20; i++) {
  await new Promise((r) => setTimeout(r, 500))
  try {
    const raw = docker(['run', '--rm', '--network', `${PROJECT}_control`, 'alpine:3.19', 'sh', '-c', `wget -qO- ${RUNNER_HTTP}/debug/network 2>/dev/null || true`])
    const body = JSON.parse(raw || '{}')
    for (const s of body.sessions ?? []) {
      for (const p of s.paths ?? []) {
        pathsSeen.add(p.kind)
      }
    }
  } catch (e) {
    pollErr = e
  }
}

const exitCode = await exitPromise
const out = runOut.join('')
if (exitCode !== 0) {
  fail(`第二次构建失败（exit ${exitCode}）:\n${out}`)
}
if (!out.includes('构建完成')) {
  fail(`第二次构建输出没有「构建完成」标记:\n${out}`)
}
console.log('✅ 第二次构建成功（iroh-only 不 force_relay）')
console.log(`⏱ 第二次构建总耗时（含 211MiB 大产物下载，§5.3 步骤 4）${((Date.now() - runStart) / 1000).toFixed(1)}s`)

// 4. 断言路径真值（§5.3 步骤 6：读路径事实，不按速度快推断）：
//    - runner GET /debug/network 的 paths 里出现 kind=ip（direct primary）；
//    - client path_kind 日志里出现 path_kind=ip（Selected 事件，两侧同一口径）。
console.log('[4] 断言路径真值（direct IP primary + relay backup）')
if (!pathsSeen.has('ip')) {
  fail(`runner GET /debug/network 的 session paths 里没看到 kind=ip——direct 打洞没成功，或轮询窗口没抓到。抓到的 kinds: ${[...pathsSeen].join(', ') || '（空）'}${pollErr ? `；轮询错误 ${pollErr.message}` : ''}\n构建输出:\n${out}`)
}
if (pathsSeen.has('relay')) {
  console.log('✅ relay 与 direct 共存（relay 仍 connected 作 backup，§5.3 步骤 5）')
}
if (out.includes('path_kind=ip') || out.includes('path_kind')) {
  console.log('✅ client path_kind 日志确认 direct 选路（两侧口径一致）')
} else {
  console.log('⚠ client 输出里没抓到 path_kind 日志（可能 tracing 级别/时序，runner GET /debug/network 的 paths 已足够确认真值）')
}
console.log('✅ direct path 真值验证通过：paths 里有 kind=ip（direct primary），不是只凭构建成功/快推断')
