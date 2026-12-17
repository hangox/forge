// manager/scripts/lib/forge-build.ts
//
// forge 真实构建链路的共享实现——从 `real-build-e2e.ts` 提取出来，供它和
// `checkpoint-replay.ts` 共用（CLAUDE.md：「重复代码应抽到统一的地方引用」）。
//
// 这里只封装「client 侧该按什么顺序发哪几个请求」这一件事，不做任何策略判断：
// 打不打日志、失败了要不要继续、结果记到哪，全部交给调用方。两个调用方对这些的答案
// 完全不同（一个是人看的验证脚本，一个是批量回放工具），封装进来只会让两边都别扭。

import { createHash } from 'node:crypto'

export type ReqResult = { status: number; json: any; text: string }

export async function req(
  base: string,
  method: string,
  path: string,
  opts: { token?: string; body?: unknown; headers?: Record<string, string> } = {},
): Promise<ReqResult> {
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

/// 跟 forge-client 的 `sync::compute_rules_hash`（crates/forge-client/src/sync/rules_hash.rs）
/// **字节级同一个算法**：先排序、再 `{"exclude":[...]}` 规范化 JSON、再 sha256。
/// 算错不会报错，只会表现成 409 RULES_MISMATCH，所以这里照规格实现，不是"看着差不多"。
export function computeRulesHash(exclude: string[]): string {
  const canonical = JSON.stringify({ exclude: [...exclude].sort() })
  return `sha256:${createHash('sha256').update(canonical).digest('hex')}`
}

export type BuildOptions = {
  managerUrl: string
  runnerUrl: string
  deviceToken: string
  project: string
  exclude: string[]
  command: string[]
  artifacts: string[]
  imageTag: string
  cacheVolume: string
  javaHome?: string
  timeoutMs: number
  /** 每个阶段的进度回调；不传就完全静默（批量回放时不需要逐步打印）。 */
  onStep?: (name: string, detail?: string) => void
}

export type BuildOutcome = {
  jobId: string
  jobSecret: string
  manifestVersion: number
  reservationId: string
  status: 'succeeded' | 'failed' | 'canceled' | 'expired'
  error: string | null
  artifacts: Array<{ index: number; name: string; size: number; sha256: string }>
  /** 从 ready 成功到拿到终态之间的墙钟耗时（不含前面几步握手）。 */
  buildMs: number
}

export class BuildError extends Error {
  constructor(
    message: string,
    readonly detail?: unknown,
  ) {
    super(message)
  }
}

/**
 * 走完 client 侧完整的构建提交序列并等到终态。
 *
 * 【顺序不是随便排的，每一步都有硬前置】
 *   ① GET  runner  manifest/version   拿当前版本（reserve 的乐观校验要用）
 *   ② POST manager /v1/builds          拿 jobId/jobSecret/wsPath
 *   ③ PUT  manager lease               leased -> syncing
 *   ④ POST runner  reserve             冻结版本；runner 内部回调 manager 核验，跳不得
 *   ⑤ POST manager ready               -> queued，并唤醒 runner 的长轮询
 *   ⑥ GET  manager /v1/builds/:id      轮询到终态
 * ④ 必须在 ⑤ 之前：ready 认的 reservationId 只有 runner 核验登记过才算数。
 */
export async function submitAndWait(opts: BuildOptions): Promise<BuildOutcome> {
  const rulesHash = computeRulesHash(opts.exclude)
  const step = opts.onStep ?? (() => {})

  step('manifest-version')
  const manifestVersion = await (async () => {
    const { status, json, text } = await req(opts.runnerUrl, 'GET', `/v1/sync/${opts.project}/manifest/version`, {
      token: opts.deviceToken,
      headers: { 'X-Forge-Rules-Hash': rulesHash },
    })
    if (status !== 200) throw new BuildError(`拿 manifest 版本失败: ${status}`, text)
    return json.manifestVersion as number
  })()

  step('create-build')
  const build = await (async () => {
    const { status, json, text } = await req(opts.managerUrl, 'POST', '/v1/builds', {
      token: opts.deviceToken,
      body: {
        project: opts.project,
        command: opts.command,
        artifacts: opts.artifacts,
        imageTag: opts.imageTag,
        onConflict: 'queue',
        config: {
          mounts: [{ volume: opts.cacheVolume, path: '/gradle-cache' }],
          // 复刻旧系统实测跑通的那套（CLAUDE.md「构建容器必须 --user 1000:1000」）：
          // 非 root 写 workspace，host 网络。
          dockerArgs: { user: '1000:1000', network: 'host' },
          env: {
            GRADLE_USER_HOME: '/gradle-cache',
            HOME: '/gradle-cache',
            ...(opts.javaHome ? { JAVA_HOME: opts.javaHome } : {}),
          },
          sync: { exclude: opts.exclude },
          image: { source: 'registry', image: opts.imageTag },
        },
      },
    })
    if (status !== 200) throw new BuildError(`提交构建失败: ${status}`, text)
    if (json.status !== 'leased') throw new BuildError(`期望立即 leased，实际: ${json.status}`, json)
    return json as { jobId: string; jobSecret: string; wsPath: string }
  })()
  step('create-build', `jobId=${build.jobId}`)

  step('lease')
  {
    const { status, text } = await req(opts.managerUrl, 'PUT', `/v1/builds/${build.jobId}/lease`, {
      token: opts.deviceToken,
    })
    if (status !== 200) throw new BuildError(`续租失败: ${status}`, text)
  }

  step('reserve')
  const reservationId = await (async () => {
    const { status, json, text } = await req(opts.runnerUrl, 'POST', `/v1/sync/${opts.project}/reserve`, {
      token: opts.deviceToken,
      headers: { 'X-Forge-Rules-Hash': rulesHash },
      body: { jobId: build.jobId, jobSecret: build.jobSecret, manifestVersion },
    })
    if (status !== 200) throw new BuildError(`reserve 失败: ${status}`, text)
    return json.reservationId as string
  })()

  step('ready')
  {
    const { status, text } = await req(opts.managerUrl, 'POST', `/v1/builds/${build.jobId}/ready`, {
      token: opts.deviceToken,
      body: {
        manifestVersion,
        reservationId,
        syncedCommit: null,
        syncStats: { mode: 'incremental', bytes: 0, files: 0 },
      },
    })
    if (status !== 200) throw new BuildError(`ready 失败: ${status}`, text)
  }

  step('poll')
  const startedAt = Date.now()
  for (;;) {
    if (Date.now() - startedAt > opts.timeoutMs) {
      throw new BuildError(`等待终态超时（${opts.timeoutMs}ms），jobId=${build.jobId}`)
    }
    const { status, json, text } = await req(opts.managerUrl, 'GET', `/v1/builds/${build.jobId}`, {
      token: opts.deviceToken,
    })
    if (status !== 200) throw new BuildError(`查询构建状态失败: ${status}`, text)
    const s = json.status as string
    if (['succeeded', 'failed', 'canceled', 'expired'].includes(s)) {
      return {
        jobId: build.jobId,
        jobSecret: build.jobSecret,
        manifestVersion,
        reservationId,
        status: s as BuildOutcome['status'],
        error: json.error ?? null,
        artifacts: Array.isArray(json.artifacts) ? json.artifacts : [],
        buildMs: Date.now() - startedAt,
      }
    }
    step('poll', s)
    await new Promise((r) => setTimeout(r, 3000))
  }
}
