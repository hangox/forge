// manager/scripts/real-build-e2e.ts
//
// 真实远程构建端到端驱动脚本（deploy-runner，task #25）。
//
// 【为什么需要这个脚本】forge 目前**没有**"提交构建"这条主 CLI 命令（`forge <gradle 命令>`
// 那条路径还没实现，见 docs/design/08-交付范围.md），但 manager/runner 两侧的主链路已经
// 全部就绪。这个脚本扮演"还没写出来的那个 CLI"，把 client 侧该发的那几个请求按正确顺序
// 发一遍，用来验证 提交→领活→真实 docker run→终态 这条链路在真实机器上到底通不通。
//
// 它**不是** smoke-main-path.ts 的替代品：那个脚本用假 runner 验证 manager 的状态机，
// 这个脚本对接的是 runner-host-01 上真实跑着的 forge-runner，会真的起容器、真的跑 gradle。
//
// 用法（manager/ 目录下）：
//   npx tsx scripts/real-build-e2e.ts --project acme_android --command './gradlew,--version'
// 环境变量：
//   MANAGER_URL   默认 http://127.0.0.1:7878
//   RUNNER_URL    默认 http://100.96.64.4:7979
//   DEVICE_TOKEN  必填（~/.forge/credentials.toml 里的 device_token）
//
// 【客户端侧的正确顺序】这不是随便排的，每一步都有硬前置：
//   ① GET  runner  /v1/sync/{project}/manifest/version   拿当前版本（reserve 要用它做乐观校验）
//   ② POST manager /v1/builds                            拿 jobId/jobSecret/wsPath/runner
//   ③ PUT  manager /v1/builds/{id}/lease                 leased -> syncing
//   ④ POST runner  /v1/sync/{project}/reserve            冻结版本；runner 内部会回调 manager
//                                                        /v1/reservations/verify 核验，不能跳过
//   ⑤ POST manager /v1/builds/{id}/ready                 -> queued，并唤醒 runner 的长轮询
//   ⑥ GET  manager /v1/builds/{id}                       轮询到终态
// ④ 必须在 ⑤ 之前：ready 的 reservationId 只有 runner 核验登记过才认。

import { createHash } from 'node:crypto'

const MANAGER_URL = process.env.MANAGER_URL ?? 'http://127.0.0.1:7878'
const RUNNER_URL = process.env.RUNNER_URL ?? 'http://100.96.64.4:7979'
const DEVICE_TOKEN = process.env.DEVICE_TOKEN

if (!DEVICE_TOKEN) {
  console.error('缺少 DEVICE_TOKEN 环境变量（取 ~/.forge/credentials.toml 里的 device_token）')
  process.exit(1)
}

function arg(name: string, fallback?: string): string {
  const i = process.argv.indexOf(`--${name}`)
  const value = i >= 0 ? process.argv[i + 1] : undefined
  if (value) return value
  if (fallback !== undefined) return fallback
  console.error(`缺少必需参数 --${name}`)
  process.exit(1)
}

const PROJECT = arg('project', 'acme_android')
// 必须跟工程 `.forge/config.toml` 的 `[sync] exclude` **完全一致**——同步组的每个端点都要
// 带 `X-Forge-Rules-Hash`，跟 workspace 上持久化的那份不一致会被 409 RULES_MISMATCH 挡掉
// （这是设计如此：规则变了就意味着 workspace 的内容口径变了，不能沿用旧 manifest）。
const EXCLUDE = arg('exclude', '.git,.git/**,**/build/**,.gradle/**,.kotlin/**,.idea/**,**/.DS_Store').split(',')
// 逗号分隔 → argv 数组。**不过 shell**，跟 runner 侧 `docker run ... <image> <argv>` 的
// 语义一致（container.rs 明确禁止改成 sh -c，无注入面），所以这里也不做 shell 解析。
const COMMAND = arg('command').split(',')
const IMAGE_TAG = arg('image-tag', 'acme-build-env:latest')
const ARTIFACTS = arg('artifacts', '').split(',').filter(Boolean)
const CACHE_VOLUME = arg('cache-volume', 'forge-gradle-cache')
const TIMEOUT_MS = Number(arg('timeout-ms', String(90 * 60 * 1000)))

// 跟 forge-client 的 `sync::compute_rules_hash`（crates/forge-client/src/sync/rules_hash.rs）
// **字节级同一个算法**：先排序、再 `{"exclude":[...]}` 规范化 JSON、再 sha256。这个算法必须
// 跨语言一致，所以这里照抄规格而不是"看起来差不多就行"——排序漏了或者 JSON 里多个空格，
// 算出来的 hash 就跟 workspace 上持久化的对不上，表现为 409 RULES_MISMATCH。
function computeRulesHash(exclude: string[]): string {
  const canonical = JSON.stringify({ exclude: [...exclude].sort() })
  const hex = createHash('sha256').update(canonical).digest('hex')
  return `sha256:${hex}`
}

const RULES_HASH = computeRulesHash(EXCLUDE)

let step = 0
function log(msg: string) {
  console.log(`[${new Date().toISOString().slice(11, 19)}] ${msg}`)
}
function stepLog(msg: string) {
  step += 1
  console.log(`\n[${step}] ${msg}`)
}

async function req(
  base: string,
  method: string,
  path: string,
  opts: { token?: string; body?: unknown; headers?: Record<string, string> } = {},
): Promise<{ status: number; json: any; text: string }> {
  const headers: Record<string, string> = { ...(opts.headers ?? {}) }
  if (opts.token) headers.Authorization = `Bearer ${opts.token}`
  if (opts.body !== undefined) headers['Content-Type'] = 'application/json'
  const res = await fetch(`${base}${path}`, {
    method,
    headers,
    body: opts.body !== undefined ? JSON.stringify(opts.body) : undefined,
  })
  const text = await res.text()
  let json: any = null
  try {
    json = text.length > 0 ? JSON.parse(text) : null
  } catch {
    /* 非 JSON 响应保留 text，交给调用方判断 */
  }
  return { status: res.status, json, text }
}

function die(msg: string, detail?: unknown): never {
  console.error(`\n✗ ${msg}`)
  if (detail !== undefined) console.error(typeof detail === 'string' ? detail : JSON.stringify(detail, null, 2))
  process.exit(1)
}

async function main() {
  console.log(`manager=${MANAGER_URL}  runner=${RUNNER_URL}`)
  console.log(`project=${PROJECT}  image=${IMAGE_TAG}`)
  console.log(`command=${JSON.stringify(COMMAND)}`)
  console.log(`rulesHash=${RULES_HASH}`)

  stepLog('GET runner /v1/sync/:project/manifest/version')
  const manifestVersion = await (async () => {
    const { status, json, text } = await req(RUNNER_URL, 'GET', `/v1/sync/${PROJECT}/manifest/version`, {
      token: DEVICE_TOKEN,
      headers: { 'X-Forge-Rules-Hash': RULES_HASH },
    })
    if (status !== 200) die(`拿 manifest 版本失败: ${status}`, text)
    log(`  manifestVersion=${json.manifestVersion}`)
    return json.manifestVersion as number
  })()

  stepLog('POST manager /v1/builds')
  const build = await (async () => {
    const { status, json, text } = await req(MANAGER_URL, 'POST', '/v1/builds', {
      token: DEVICE_TOKEN,
      body: {
        project: PROJECT,
        command: COMMAND,
        artifacts: ARTIFACTS,
        imageTag: IMAGE_TAG,
        onConflict: 'queue',
        config: {
          mounts: [{ volume: CACHE_VOLUME, path: '/gradle-cache' }],
          // 复刻旧系统实测跑通的那套（legacy-remote-build/src/main.rs:378-407 + CLAUDE.md
          // 「构建容器必须 --user 1000:1000」）：非 root 写 workspace，host 网络直连内网 Nexus。
          dockerArgs: { user: '1000:1000', network: 'host' },
          env: {
            // 两个都要：GRADLE_USER_HOME 给 gradle，HOME 给其它非 root 工具（CLAUDE.md 记的老坑）
            GRADLE_USER_HOME: '/gradle-cache',
            HOME: '/gradle-cache',
            // 可选覆盖：镜像默认 JAVA_HOME 指向 JDK11，工程用 AGP 8.5.2 + gradle 8.7，
            // 依赖里已出现只发布 Java 17 变体的组件，需要指到 JDK17。
            ...(process.env.JAVA_HOME_OVERRIDE ? { JAVA_HOME: process.env.JAVA_HOME_OVERRIDE } : {}),
          },
          sync: { exclude: EXCLUDE },
          image: { source: 'registry', image: IMAGE_TAG },
        },
      },
    })
    if (status !== 200) die(`提交构建失败: ${status}`, text)
    log(`  jobId=${json.jobId} status=${json.status} runner=${json.runner?.id ?? 'null'}`)
    log(`  wsPath=${json.wsPath}`)
    if (json.status !== 'leased') die(`期望立即 leased（只有一台在线 runner），实际: ${json.status}`, json)
    return json as { jobId: string; jobSecret: string; wsPath: string }
  })()

  stepLog('PUT manager /v1/builds/:id/lease（leased -> syncing）')
  {
    const { status, json, text } = await req(MANAGER_URL, 'PUT', `/v1/builds/${build.jobId}/lease`, {
      token: DEVICE_TOKEN,
    })
    if (status !== 200) die(`续租失败: ${status}`, text)
    log(`  leaseUntil=${json.leaseUntil}`)
  }

  stepLog('POST runner /v1/sync/:project/reserve（runner 会回调 manager 核验）')
  const reservationId = await (async () => {
    const { status, json, text } = await req(RUNNER_URL, 'POST', `/v1/sync/${PROJECT}/reserve`, {
      token: DEVICE_TOKEN,
      headers: { 'X-Forge-Rules-Hash': RULES_HASH },
      body: { jobId: build.jobId, jobSecret: build.jobSecret, manifestVersion },
    })
    if (status !== 200) die(`reserve 失败: ${status}`, text)
    log(`  reservationId=${json.reservationId} manifestVersion=${json.manifestVersion}`)
    return json.reservationId as string
  })()

  stepLog('POST manager /v1/builds/:id/ready（-> queued，唤醒 runner 长轮询）')
  {
    const { status, json, text } = await req(MANAGER_URL, 'POST', `/v1/builds/${build.jobId}/ready`, {
      token: DEVICE_TOKEN,
      body: {
        manifestVersion,
        reservationId,
        syncedCommit: null,
        syncStats: { mode: 'incremental', bytes: 0, files: 0 },
      },
    })
    if (status !== 200) die(`ready 失败: ${status}`, text)
    log(`  status=${json.status} runnerQueuePosition=${json.runnerQueuePosition}`)
  }

  stepLog('轮询 GET manager /v1/builds/:id 直到终态')
  const startedAt = Date.now()
  let lastStatus = ''
  let lastPhase = ''
  for (;;) {
    if (Date.now() - startedAt > TIMEOUT_MS) die(`等待终态超时（${TIMEOUT_MS}ms），最后状态: ${lastStatus}/${lastPhase}`)
    const { status, json, text } = await req(MANAGER_URL, 'GET', `/v1/builds/${build.jobId}`, { token: DEVICE_TOKEN })
    if (status !== 200) die(`查询构建状态失败: ${status}`, text)
    const s = json.status as string
    const phase = (json.phase as string) ?? ''
    if (s !== lastStatus || phase !== lastPhase) {
      log(`  status=${s}${phase ? ` phase=${phase}` : ''}  (+${Math.round((Date.now() - startedAt) / 1000)}s)`)
      lastStatus = s
      lastPhase = phase
    }
    if (['succeeded', 'failed', 'canceled', 'expired'].includes(s)) {
      console.log(`\n===== 终态 =====`)
      console.log(`status   : ${s}`)
      console.log(`耗时     : ${Math.round((Date.now() - startedAt) / 1000)}s`)
      if (json.error) console.log(`error    : ${json.error}`)
      if (Array.isArray(json.artifacts) && json.artifacts.length > 0) {
        console.log(`artifacts:`)
        for (const a of json.artifacts) console.log(`  [${a.index}] ${a.name}  ${a.size}B  sha256=${a.sha256?.slice(0, 16)}…`)
      } else {
        console.log(`artifacts: (无)`)
      }
      console.log(`jobId    : ${build.jobId}`)
      // 终态是 failed 也算链路跑通——退出码据此区分，方便脚本化判断，但不当成"脚本失败"。
      process.exit(0)
    }
    await new Promise((r) => setTimeout(r, 3000))
  }
}

main().catch((err) => die(`未捕获异常: ${err?.message ?? err}`, err?.stack))
