#!/usr/bin/env node
// T23 proxy.tcp 场景（13-06 §5.8 proxy build）——构建容器经 Iroh proxy.tcp 访问 runner
// 隔离网络外的 target。
//
// 拓扑（compose.yaml 已搭）：echo-target 只在 target_net，client 挂 target_net（能访问）、
// runner 不挂（隔离）。构建容器（fixture-executor）在 runner 网络里，直连 echo-target 不通，
// 只能走 HTTP_PROXY → runner 本地正向代理 → Iroh proxy.tcp → client → echo-target。
//
// 前置：client 侧「申请含 ProxyTcp 的 job capability」接线（T23 client 侧遗留，dev-proto 补，
// 与 T21 同步写走 Iroh 同批）落地后，本场景才能跑通。
//
// 跑法（宿主机，环境已 up）：
//   COMPOSE_PROJECT_NAME=forge-<runId> FIXTURE_IMAGE_TAG=forge-test/fixture-executor:<runId> \
//     node tests/integration/scenarios/iroh-proxy-build.mjs

import { execFileSync } from 'node:child_process'
import { createLoopbackProject, resolveManagerBaseUrl } from './loopback-project.mjs'

const PROJECT = process.env.COMPOSE_PROJECT_NAME ?? 'forge-test'
const CLIENT = `${PROJECT}-client`
const RUNNER = `${PROJECT}-runner`
const MANAGER_URL = 'http://manager-control:7878'
const BOOTSTRAP_KEY = process.env.FORGE_BOOTSTRAP_KEY ?? 'forge-test-bootstrap-key'
const FIXTURE_IMAGE = process.env.FIXTURE_IMAGE_TAG

function docker(args) {
  return execFileSync('docker', args, { encoding: 'utf8' })
}
function execContainer(container, cmd) {
  return docker(['exec', container, 'sh', '-c', cmd])
}
function fail(msg) {
  console.error(`❌ ${msg}`)
  process.exit(1)
}
// 覆盖 client 全局 config 的 [network]（传输偏好属机器侧，16 号 §4.2 盘点在案）。
// M7 刷新：manager_url 不再写全局——它已搬进项目配置并必填（16 号 M2）；credentials 也随
// register 删除而消失，~/.forge 里只会剩下 endpoint-secret.key（首次 Iroh 时懒生成）。
function writeClientConfig(mode) {
  const forceRelayLine = mode === 'iroh-only' ? '\nforce_relay = true' : ''
  execContainer(CLIENT, `cat > /root/.forge/config.toml <<'EOF'
[network]
mode = "${mode}"${forceRelayLine}
EOF`)
}

if (!FIXTURE_IMAGE) {
  fail('缺少 FIXTURE_IMAGE_TAG（fixture-executor 镜像 tag，由 harness build-images.sh 生成）')
}

// 1. 前置断言（13-06 §5.8 第 1 步「runner 网络明确不能访问 target、client 能访问」）：
//    用 docker network inspect 直接验证 target_net 拓扑——client 在、runner 不在。
//    （client/runner 基础镜像都没 curl，不能靠容器内 curl 探测，直接查拓扑更硬、不依赖运行时工具。）
console.log('[1] 前置断言：target_net 拓扑（client 在 / runner 隔离）')
const inspect = JSON.parse(docker(['network', 'inspect', `${PROJECT}_target_net`]))
const containers = inspect[0]?.Containers ?? {}
const names = Object.values(containers).map((c) => c.Name)
if (!names.includes(CLIENT)) {
  fail(`client 不在 target_net，proxy.tcp 场景无法走通: ${names.join(', ')}`)
}
if (names.includes(RUNNER)) {
  fail(`runner 竟然在 target_net——隔离没生效，会假绿: ${names.join(', ')}`)
}
console.log(`✅ target_net 拓扑正确（client 在、runner 隔离）: ${names.join(', ')}`)

// 2. 准备 project（M7 刷新：register 已删——建 project 拿 token 写进项目配置，manager_url
//    同在项目配置【必填】，机器侧零接入信息）。分步 exec 写文件，避免 heredoc 嵌套 `&&`。
//    project config 先不带 [relay]（第一次 http-only 构建只建 workspace，不触发 relay——
//    否则 http-only 无 Iroh session、runner required 模式会 NETWORK_SESSION_REQUIRED）。
console.log('[2] 准备 project（先不带 relay，建 workspace）')
const created = await createLoopbackProject(resolveManagerBaseUrl(PROJECT), BOOTSTRAP_KEY, 'proxy-build-smoke')
execContainer(CLIENT, 'rm -rf /root/.forge /work && mkdir -p /root/.forge /work/src /work/.forge && echo "hello proxy" > /work/src/input.txt')
writeClientConfig('http-only')
execContainer(CLIENT, `cat > /work/.forge/config.toml <<'EOF'
name = "${created.name}"
token = "${created.token}"
manager_url = "${MANAGER_URL}"

[images.build]
source = "registry"
image = "${FIXTURE_IMAGE}"

[run]
image = "build"
artifacts = ["build/out.txt"]
EOF`)

// 3. 第一次构建（http-only）：建 workspace + 落最近 runner（workspace capability 的「最近 runner」
//    需要 workspace 记录，全新 workspace 第一次同步走 iroh-only 会 NO_RUNNER——同 relay-only 场景
//    缺口 2，先 HTTP 建一次）。
console.log('[3] 第一次构建（http-only）：建 workspace + 落最近 runner')
const firstOut = docker(['exec', '-w', '/work', CLIENT, 'forge', 'run', '--', '--ticks', '1'])
if (!firstOut.includes('构建完成')) {
  fail(`第一次 HTTP 构建没有「构建完成」标记:\n${firstOut}`)
}
console.log('✅ 第一次构建完成（workspace 已建立，最近 runner 已落）')

// 4. 切 iroh-only，第二次构建（--curl echo-target 走 proxy.tcp）。
// 4. 第二次构建：改 project config 加 [relay] enabled + 切 iroh-only，构建容器 --curl echo-target
//    走 proxy.tcp（Iroh required 模式 + 有 proxy.tcp session）。
console.log('[4] 加 [relay] enabled + 切 iroh-only，第二次构建（--curl echo-target 走 proxy.tcp）')
// M7 刷新：整个文件重写——token/manager_url 是必填字段，任何一次重写都不能丢。
execContainer(CLIENT, `cat > /work/.forge/config.toml <<'EOF'
name = "${created.name}"
token = "${created.token}"
manager_url = "${MANAGER_URL}"

[images.build]
source = "registry"
image = "${FIXTURE_IMAGE}"

[run]
image = "build"
artifacts = ["build/out.txt"]
# 构建容器进 runner 的 data 网络，才能解析 runner 的 proxy_advertise_addr=「runner-data」
#（compose.yaml 里 runner.toml 显式覆盖，默认 host.docker.internal 在容器化 runner 下连不到）。
network = "${PROJECT}_data"

[relay]
enabled = true
EOF`)
writeClientConfig('iroh-only')
let runOut
try {
  runOut = docker(['exec', '-w', '/work', CLIENT, 'forge', 'run', '--', '--ticks', '1', '--curl', 'http://echo-target:8080'])
} catch (e) {
  fail(`forge run 失败:\n${e.stdout ?? ''}\n${e.stderr ?? ''}`)
}

// 5. 断言：构建成功 + 构建日志里有 echo-target 的响应（proxy.tcp 双向隧道走通）。
if (!runOut.includes('构建完成')) {
  fail(`forge run 没有「构建完成」标记:\n${runOut}`)
}
if (!runOut.includes('hello from proxy target')) {
  fail(`构建日志没有 echo-target 响应——proxy.tcp 没走通（runner 隔离网络外 + 只走 proxy.tcp 应该能拿到）:\n${runOut}`)
}
console.log('✅ proxy.tcp 双向隧道走通：构建容器经 proxy.tcp 访问 runner 隔离网络外的 echo-target，拿到响应')
