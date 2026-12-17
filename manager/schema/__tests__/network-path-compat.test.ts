// manager/schema/__tests__/network-path-compat.test.ts
//
// docs/design/20 §6.4/§9.2：`networkPath` 是已上线 observation DTO 上的新增字段，兼容矩阵
// 必须逐端回答。这里用 zod 的 `.omit()` 派生「旧 schema」来模拟旧 client/旧 manager/旧 Web，
// 验证四件事：
//   ① 旧 client（缺字段）→ 新 POST schema：200（缺字段 ≠ required-nullable 的 400）；
//   ② 新 client（带 networkPath）→ 旧 POST schema：parse 成功但字段静默剥掉——证明
//      client-first 是有损但不崩（§6.4「新 client → 旧 manager」），发布门禁必须 manager-first；
//   ③ 旧 Web → 新 GET view schema：新 API 多字段不整段 parse 失败；
//   ④ 新 Web → 旧 GET view schema：缺字段 parse 成功、networkPath 为 undefined（显示路径未知）。
//
// 【为什么用 zod parse 而不是起 HTTP 服务】兼容性就是「schema 对异版本 payload 的 parse 行为」，
// zod 层足以钉住四种组合；HTTP 层的 200/400 由 zValidator 直接映射到同一个 safeParse 结果。

import { describe, expect, test } from 'vitest'
import { artifactPullSession, artifactPullSessionView, postArtifactPullObservations } from '../api.ts'
import type { PullNetworkPathSummary } from '../common.ts'

/** 合法的 networkPath 摘要（§4.5）：两条 finalPaths，一条 selected 的 ZeroTier DIRECT，
 *  无切换历史（⑨：selectedHistory 是纯切换日志，无初始条目）。 */
function networkPath(): PullNetworkPathSummary {
  return {
    transportKind: 'iroh',
    finalPaths: [
      { kind: 'ip', localIp: '192.168.183.243', remoteIp: '192.168.183.46', relayUrl: null, interfaceName: 'zt7nnjodol', selected: true, rttMs: 57 },
      { kind: 'ip', localIp: '100.96.64.57', remoteIp: '10.211.219.45', relayUrl: null, interfaceName: 'tailscale0', selected: false, rttMs: 180 },
    ],
    selectedHistory: [],
    selectedChangeCount: 0,
    missedEventCount: 0,
    truncated: false,
  }
}

/** 最小合法 POST body（session + 1 item），计数自洽（attempted = succeeded + failed、items.length = attempted）。 */
function postBody(): Record<string, unknown> {
  return {
    pullId: 'pll_compat',
    clientInvocationId: 'sess_1_100',
    trigger: 'manual',
    status: 'succeeded',
    expectedCount: 1,
    attemptedCount: 1,
    succeededCount: 1,
    failedCount: 0,
    unattemptedCount: 0,
    durationMs: 2000,
    transportSetupMs: 300,
    failureStage: null,
    failureCode: null,
    lostObservationCount: 0,
    clientStartedAt: 1000,
    clientEndpointId: 'ep_1',
    hostname: 'mbp-a',
    clientVersion: 'v0.9.1',
    items: [
      {
        id: 'apo_compat',
        artifactIndex: 0,
        ordinal: 0,
        mode: 'delta',
        outcome: 'succeeded',
        transferredBytes: 200,
        durationMs: 2000,
        fallbackReason: null,
        failureStage: null,
        failureCode: null,
        entriesChanged: 100,
        entriesTotal: 12000,
      },
    ],
  }
}

/** 最小合法 GET view payload（session + 1 item，含 manager 派生的 name/sha/size）。 */
function viewPayload(): Record<string, unknown> {
  const body = postBody()
  const { items, ...session } = body
  return {
    ...session,
    jobId: 'job_x',
    projectId: 'prj_a',
    receivedAt: 2000,
    items: [
      {
        ...(items as Record<string, unknown>[])[0]!,
        artifactName: 'app-debug.apk',
        artifactSha256: 'a'.repeat(64),
        originalBytes: 208400000,
      },
    ],
  }
}

describe('networkPath 兼容矩阵（docs/design/20 §6.4）', () => {
  test('① 旧 client（缺 networkPath）→ 新 POST schema：parse 成功，缺字段不是 required-nullable', () => {
    const body = postBody() // 不含 networkPath
    const result = postArtifactPullObservations.req.safeParse(body)
    expect(result.success).toBe(true)
    if (result.success) expect(result.data.networkPath).toBeUndefined()
  })

  test('② 新 client（带 networkPath）→ 旧 POST session schema：成功但字段被剥掉——证明 client-first 有损', () => {
    const body = { ...postBody(), networkPath: networkPath() }
    // `networkPath` 定义在 artifactPullSession 上，request 只是 extend 了 items + superRefine。
    // 旧 schema 用 session 级 `.omit({ networkPath: true })` 派生（§9.2「用派生的旧 request
    // schema」：剥掉字段后 zod 默认剥未知字段，正是旧 manager 的行为）。items 也随 session
    // schema 的默认剥字段行为被剥掉——这正是要证明的「有损但不崩」。
    const oldSession = artifactPullSession.omit({ networkPath: true })
    const result = oldSession.safeParse(body)
    // raw 有字段：先打印不经过判断逻辑的原始事实，再下结论。
    expect(body).toHaveProperty('networkPath')
    expect(result.success, JSON.stringify(result.success ? null : result.error.issues)).toBe(true)
    if (result.success) {
      expect((result.data as { networkPath?: unknown }).networkPath).toBeUndefined()
      expect(result.data.pullId).toBe('pll_compat')
    }
  })

  test('③ 新 client（带 networkPath）→ 新 POST schema：完整 parse，不剥字段', () => {
    const body = { ...postBody(), networkPath: networkPath() }
    const result = postArtifactPullObservations.req.safeParse(body)
    expect(result.success).toBe(true)
    if (result.success) expect(result.data.networkPath).toEqual(networkPath())
  })

  test('④ 旧 Web → 新 GET view schema：API 多字段不整段 parse 失败，其它字段完整', () => {
    const oldWeb = artifactPullSessionView.omit({ networkPath: true })
    const result = oldWeb.safeParse({ ...viewPayload(), networkPath: networkPath() })
    expect(result.success, JSON.stringify(result.success ? null : result.error.issues)).toBe(true)
    if (result.success) {
      expect((result.data as { networkPath?: unknown }).networkPath).toBeUndefined()
      expect(result.data.pullId).toBe('pll_compat')
      expect(result.data.items[0]!.artifactName).toBe('app-debug.apk')
    }
  })

  test('⑤ 新 Web → 旧 GET view schema（API 无 networkPath）：parse 成功，networkPath 为 undefined', () => {
    const body = viewPayload() // 不含 networkPath
    const result = artifactPullSessionView.safeParse(body)
    expect(result.success, JSON.stringify(result.success ? null : result.error.issues)).toBe(true)
    if (result.success) expect(result.data.networkPath).toBeUndefined()
  })

  test('⑥ 新 client（带 networkPath）→ 新 GET view schema：完整 parse 并保留路径事实', () => {
    const result = artifactPullSessionView.safeParse({ ...viewPayload(), networkPath: networkPath() })
    expect(result.success).toBe(true)
    if (result.success) expect(result.data.networkPath).toEqual(networkPath())
  })
})
