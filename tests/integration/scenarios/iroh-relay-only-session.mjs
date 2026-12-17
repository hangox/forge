#!/usr/bin/env node
// T20 场景 2：iroh-relay-only-session（13-06 §5.2 relay-only sync 的「一次 forge run 全链路」变体）。
//
// 前置：本场景必须用 relay-only 环境跑——
//   FORGE_FORCE_RELAY=true FORGE_IROH_MODE=required harness/env.sh up
//   （runner 侧 force_relay + mode=required；relay auth token 由 manager 下发，client/runner
//   连 shared_token relay 带 token。client 侧由本脚本分两段控制：先 http-only 建 workspace，
//   再 iroh-only + force_relay 验证 manifest read 走 relay）。
//
// 场景结构（team-lead 拍板的方案 a——不动产品代码、不破坏「iroh-only 不回退」语义）：
//   第一次构建走 HTTP（mode=http-only）：纯粹建 workspace + 落最近 runner。因为
//   issue_workspace_capability 选「workspace 最近 runner」，一个全新 workspace 的第一次同步
//   本就没有 workspace 记录、走 Iroh 会 NO_RUNNER——这跟真实使用模式一致（全新 workspace 的
//   第一次同步不见得是纯 iroh-only 冷启动）。
//   第二次构建切 relay-only（mode=iroh-only + force_relay）：workspace 已存在，manifest read
//   走 workspace capability（最近 runner）→ Iroh relay；加上断 data 兜底，relay 是唯一路径。
//
// 验证「无普通 IP 直连时 session 经 relay 建立」的双保险：
//   1. force_relay（clear_ip_transports 禁用 direct）——根本解法，代码层保证 Endpoint 只用 relay；
//   2. docker network disconnect data（断 legacy data 网络）——真断网兜底。
//
// path 真值怎么确认（13-06 §七「不要只看连接成功」）：
//   - 本仓库尚未实现 §七 要求的 `connection.paths()` / `pathKind=relay` 结构化日志（`forge debug
//     network` / `runner GET /debug/network`）——那是 direct path 场景（§5.3「必须读路径事实」）的
//     前置，T19 没做，留后续。所以本场景**不能**读 pathKind 事实。
//   - 替代的 path 真值 = 逻辑推导 + 观察两重：
//       (a) force_relay 已 `clear_ip_transports()`，Endpoint 的 direct transport 被代码禁掉，
//           relay 是唯一路径——forge run 能成功，在逻辑上必然走了 relay（direct 没有可选）；
//       (b) relay 容器日志非空 = relay 确实参与（home relay 连接）。
//     注意 (b) 单独不足以证明「数据面走 relay」（direct 模式下 home relay 也常连），它只是 (a)
//     逻辑推导的旁证，不是独立证据。真值主要靠 (a)。
//   - 真断网（断 data）的局限要如实说明：Docker 拓扑下 client/runner 为连 manager 必须共享
//     `control` 网络、为连 relay 必须共享 `relay_a` 网络，这两条无法在不破坏控制面/relay 可达的
//     前提下断开；`docker network disconnect data` 只能断掉 data 这一条打洞路径，是「尽力而为」
//     的兜底，不是完整的物理隔离。因此本场景的 path 真值**根本靠 force_relay 的代码级禁用 direct**，
//     断 data + relay 日志是辅助佐证，不构成独立证据——这条要如实写进汇报，不包装成「已真断网」。
//
// 跑法（宿主机，环境已 up）：
//   COMPOSE_PROJECT_NAME=forge-<runId> FIXTURE_IMAGE_TAG=forge-test/fixture-executor:<runId> \
//     node tests/integration/scenarios/iroh-relay-only-session.mjs

import { execFileSync } from 'node:child_process'
import { createLoopbackProject, resolveManagerBaseUrl } from './loopback-project.mjs'

const PROJECT = process.env.COMPOSE_PROJECT_NAME ?? 'forge-test'
const CLIENT = `${PROJECT}-client`
const RUNNER = `${PROJECT}-runner`
const RELAY = `${PROJECT}-iroh-relay-a`
const MANAGER_URL = 'http://manager-control:7878'
const BOOTSTRAP_KEY = process.env.FORGE_BOOTSTRAP_KEY ?? 'forge-test-bootstrap-key'
const FIXTURE_IMAGE = process.env.FIXTURE_IMAGE_TAG

function docker(args) {
  return execFileSync('docker', args, { encoding: 'utf8' })
}
// iroh-relay 的日志走 stderr（tracing 默认），`docker logs` 只 stdout 会拿到空——合并 stderr。
function dockerLogs(container) {
  return execFileSync('sh', ['-c', `docker logs ${container} 2>&1`], { encoding: 'utf8' })
}
// disconnect 幂等：容器可能已断开（重复跑本脚本），已断开时 docker 报非零退出，忽略即可。
function dockerDisconnect(network, container) {
  try {
    docker(['network', 'disconnect', network, container])
  } catch {
    /* 已断开，忽略 */
  }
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

function writeClientConfig(mode, forceRelay, clean = false) {
  const forceRelayLine = mode === 'iroh-only' ? '\nforce_relay = true' : ''
  // M7 刷新（16 号 M2）：manager_url 已搬进项目配置并必填，全局只剩传输偏好 [network]；
  // credentials 随 register 删除而消失——clean 时清掉 ~/.forge 也只是清 endpoint-secret.key
  // （首次 Iroh 时会重新懒生成，登记簿已不存在，换了 endpoint 照样能构建）。
  const cleanCmd = clean ? 'rm -rf /root/.forge && ' : ''
  execClient(`${cleanCmd}mkdir -p /root/.forge && cat > /root/.forge/config.toml <<EOF
[network]
mode = "${mode}"${forceRelayLine}
EOF`)
}

function forgeRun(ticks = '3') {
  // `--` 分隔：fixture-executor 的 args 以 `--ticks` 开头，clap external_subcommand 只认
  // 不以 `-` 开头的子命令名，`--` 之后的参数原样进 command（command[0]="--ticks" 是
  // fixture-executor ENTRYPOINT build-fixture 的 args，不是「远端命令名」）。
  return docker(['exec', '-w', '/work', CLIENT, 'forge', 'run', '--', '--ticks', ticks, '--sleep-ms', '300'])
}

// 1. 准备 project（M7 刷新：register 已删——建 project 拿 token + manager_url 写进项目配置，
//    机器侧零接入信息；fixture-executor 构建）——workspace 与最近 runner 的载体，两次构建共用。
console.log('[1] 准备 project（fixture-executor 构建）')
const created = await createLoopbackProject(resolveManagerBaseUrl(PROJECT), BOOTSTRAP_KEY, 'relay-only-smoke')
execClient(`rm -rf /work && mkdir -p /work/src /work/.forge \
  && echo 'hello relay-only' > /work/src/input.txt \
  && cat > /work/.forge/config.toml <<EOF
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

// 2. 第一次构建：HTTP 模式，纯粹建 workspace + 落最近 runner（全新 workspace 第一次同步）。
console.log('[2] 第一次构建（http-only）：建 workspace + 落最近 runner')
writeClientConfig('http-only', false, true)
const firstOut = forgeRun()
if (!firstOut.includes('构建完成')) {
  fail(`第一次 HTTP 构建没有「构建完成」标记，实际输出:\n${firstOut}`)
}
console.log('✅ 第一次构建完成（workspace 已建立，最近 runner 已落）')

// 3. 切 relay-only（iroh-only + force_relay），断 data 兜底。
console.log('[3] 切 relay-only（iroh-only + force_relay）+ 真断网（断 data 兜底）')
writeClientConfig('iroh-only', true)
dockerDisconnect(`${PROJECT}_data`, CLIENT)
dockerDisconnect(`${PROJECT}_data`, RUNNER)

// 3.5. 改 src 触发 changeset：T21 client 接线后同步写（workspace-init/changeset/full）也走 Iroh
//       workspace capability。改 src 让第二次构建走「changeset 写」而非只有幂等 workspace-init，
//       真正验证 runner 侧 T21 写 operation dispatch 在真实环回（走 relay）被触发。
console.log('[3.5] 改 src/input.txt 触发 changeset（写 operation 走 Iroh）')
execClient(`echo 'changed for relay-only' > /work/src/input.txt`)

// 4. 第二次构建：manifest read + 同步写（workspace-init/changeset）都走 Iroh relay（workspace
//    capability → 最近 runner），job logs 走 job capability（Iroh）。client mode=iroh-only 不回退 HTTP。
console.log('[4] 第二次构建（relay-only）：manifest read + 同步写走 Iroh relay + 完整构建')
let runOut
try {
  runOut = forgeRun()
} catch (e) {
  fail(`第二次构建失败（force_relay + 断 data 下 manifest read/同步写走 Iroh relay 应该成功）:\n${e.stdout ?? ''}\n${e.stderr ?? ''}`)
}
// 成功标记 = run.rs 的 `println!("✓ 构建完成")`。
if (!runOut.includes('构建完成')) {
  fail(`第二次构建输出没有「构建完成」标记，实际输出:\n${runOut}`)
}
console.log('✅ 第二次构建成功（force_relay 禁用 direct + 断 data 下，relay 是唯一路径，manifest read / 同步写 / job logs 都走了 Iroh relay）')

// 5. path 真值旁证：relay 日志非空 = relay 参与（home relay 连接）。仅作 (a) 逻辑推导的旁证，
//    不单独证明数据面走 relay（见文件头注释）。
console.log('[5] 观察 relay 日志（旁证：relay 参与了连接）')
const relayLogs = dockerLogs(RELAY)
const relayHits = relayLogs.split('\n').filter((l) => l.length > 0).length
if (relayHits === 0) {
  fail('relay 日志为空——relay 没有参与，疑似没走 relay')
}
console.log(`✅ relay 日志有 ${relayHits} 行（旁证 relay 参与；path 真值根本靠 force_relay 的代码级禁用 direct）`)
