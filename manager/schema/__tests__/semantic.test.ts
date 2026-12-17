// manager/schema/__tests__/semantic.test.ts
//
// 语义断言：manifest.json 里 valid fixture 的 `assertions` 数组按简单表达式核对
// （docs/testing/01-协议契约测试.md §4）；并单独核对错误码族的 httpStatus/code/retryable 绑定关系
// （C3 历史接缝：507 DISK_FULL 与 413 TOO_LARGE 语义不同，必须连带可重试性断言，不能只比对 status）。

import { readFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { describe, expect, test } from 'vitest'
import { ERROR_HTTP_STATUS, ERROR_RETRYABLE } from '../errors.ts'
import { schemas } from '../index.ts'

const __dirname = dirname(fileURLToPath(import.meta.url))
const FIXTURES_ROOT = join(__dirname, '..', '..', '..', 'fixtures', 'protocol')

type FixtureEntry = {
  id: string
  file: string
  schema: keyof typeof schemas
  valid: boolean
  assertions: string[]
}

const manifest: { fixtures: FixtureEntry[] } = JSON.parse(
  readFileSync(join(FIXTURES_ROOT, 'manifest.json'), 'utf8'),
)

function getPath(obj: unknown, path: string): unknown {
  return path.split('.').reduce<unknown>((acc, key) => {
    if (acc == null) return undefined
    const m = key.match(/^(\w+)\[(\d+)\]$/)
    if (m) return (acc as any)[m[1]!]?.[Number(m[2])]
    return (acc as any)[key]
  }, obj)
}

/** 覆盖 manifest 里写的常见断言形状：path=value / path!=null / path=null / path.length=N。
 *  写不进这几种形状的（自由文本，如 "snake_case keys rejected"）视为纯文档标签，不做机器校验——
 *  它们描述的是"为什么这条 fixture 该被拒绝"，拒绝与否已由 fixtures.test.ts 的 valid=false 断言覆盖。 */
function runAssertion(data: unknown, assertion: string) {
  let m: RegExpMatchArray | null

  if ((m = assertion.match(/^([\w.[\]]+)\.length=(\d+)$/))) {
    const val = getPath(data, m[1]!)
    expect(Array.isArray(val), `${assertion}: not an array`).toBe(true)
    expect((val as unknown[]).length, assertion).toBe(Number(m[2]))
    return
  }
  if ((m = assertion.match(/^([\w.[\]]+)!=null$/))) {
    expect(getPath(data, m[1]!), assertion).not.toBeNull()
    return
  }
  if ((m = assertion.match(/^([\w.[\]]+)=null$/))) {
    expect(getPath(data, m[1]!), assertion).toBeNull()
    return
  }
  if ((m = assertion.match(/^([\w.[\]]+)=(.+)$/))) {
    const val = getPath(data, m[1]!)
    const raw = m[2]!
    if (/^-?\d+(\.\d+)?$/.test(raw)) {
      expect(val, assertion).toBe(Number(raw))
    } else if (raw === 'true' || raw === 'false') {
      expect(val, assertion).toBe(raw === 'true')
    } else {
      expect(val, assertion).toBe(raw)
    }
    return
  }
  // 自由文本标签，跳过机器校验
}

describe('semantic assertions', () => {
  for (const f of manifest.fixtures.filter((f) => f.valid)) {
    test(f.id, () => {
      const data = JSON.parse(readFileSync(join(FIXTURES_ROOT, f.file), 'utf8'))
      for (const assertion of f.assertions) {
        runAssertion(data, assertion)
      }
    })
  }
})

describe('错误码 httpStatus/code/retryable 绑定（C3 历史接缝）', () => {
  const errorFixtures = manifest.fixtures.filter((f) => f.schema === 'ErrorFixture' && f.valid)

  test('至少覆盖到有 fixture 的错误码', () => {
    expect(errorFixtures.length).toBeGreaterThan(0)
  })

  for (const f of errorFixtures) {
    test(f.id, () => {
      const data = JSON.parse(readFileSync(join(FIXTURES_ROOT, f.file), 'utf8'))
      const code = data.body.code as keyof typeof ERROR_HTTP_STATUS
      expect(data.httpStatus, `${f.id}: httpStatus 与 ERROR_HTTP_STATUS[${code}] 不一致`).toBe(
        ERROR_HTTP_STATUS[code],
      )
      // 2026-08-28 起 ERROR_RETRYABLE 是全集（satisfies Record<ErrorCode, boolean>，漏登记
      // 直接编译失败），每个 fixture 都必须带 retryable 且与协议一致——不再有"未登记 ⇒
      // 静默跳过"这条路径（它曾放过四个已知可重试的 runner 码整整一轮）。
      const expectedRetryable = ERROR_RETRYABLE[code]
      expect(data.retryable, `${f.id}: retryable 与 ERROR_RETRYABLE[${code}] 不一致`).toBe(
        expectedRetryable,
      )
    })
  }

  // C3 的核心断言：507 与 413 可重试性相反，绝不能只比对 HTTP status
  test('DISK_FULL 可重试，TOO_LARGE 不可重试', () => {
    expect(ERROR_RETRYABLE.DISK_FULL).toBe(true)
    expect(ERROR_RETRYABLE.TOO_LARGE).toBe(false)
    expect(ERROR_HTTP_STATUS.DISK_FULL).toBe(507)
    expect(ERROR_HTTP_STATUS.TOO_LARGE).toBe(413)
  })

  // C1：reserve / reservations.verify 统一用 manifestVersion，不接受旧的 version 拼法
  test('reserve 请求使用 manifestVersion 而非 version', () => {
    const reserve = schemas.ReserveRequest
    expect(reserve.safeParse({ jobId: 'job_x', jobSecret: 's', manifestVersion: 1 }).success).toBe(
      true,
    )
    expect(reserve.safeParse({ jobId: 'job_x', jobSecret: 's', version: 1 }).success).toBe(false)
  })

  // C2：healthz 全字段 camelCase，且字段集合完整
  test('healthz 包含 epoch/activeExecutions/managerReachable/diskFreePct', () => {
    const ok = schemas.RunnerHealthz.safeParse({
      status: 'ok',
      runnerId: 'run_x',
      epoch: 1,
      slots: { total: 1, busy: 0 },
      activeExecutions: [],
      diskFreePct: 10,
      diskTotalBytes: 100,
      managerReachable: true,
    })
    expect(ok.success).toBe(true)
    // 旧拼法 disk_free_pct 必须被拒绝（多出的 key 会被 zod 静默剥离，所以改为校验必填 diskFreePct 缺失时失败）
    const missingCamel = schemas.RunnerHealthz.safeParse({
      status: 'ok',
      runnerId: 'run_x',
      epoch: 1,
      slots: { total: 1, busy: 0 },
      activeExecutions: [],
      disk_free_pct: 10,
      diskTotalBytes: 100,
      managerReachable: true,
    })
    expect(missingCamel.success).toBe(false)
  })
})
