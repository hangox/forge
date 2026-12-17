// manager/src/lib/__tests__/telemetry-normalize.test.ts
//
// T5 清单 A②：wire 的 open-string status → 内部封闭四态判别联合。核心不变量是**scope 不合法
// 时无条件覆盖成 unsupported+UNKNOWN_SCOPE，不管 wire 上原来报的是什么 status**——包括
// status=ok 带着一个看起来完全正常的数值。这条最容易被做成"只在 status 已经不是 ok 时才检查
// scope"的弱实现（反正非 ok 时 value 本来就没有），所以反证必须专门覆盖 status=ok 的情况。

import { describe, expect, test } from 'vitest'
import { findDefinition } from '../telemetry-registry.ts'
import { isKnownStatus, normalizeObservation } from '../telemetry-normalize.ts'
import type { TelemetrySample } from '../../../schema/telemetry.ts'

const CPU_DEFINITION = findDefinition('cpu.busy_ratio', 1)!

function sample(overrides: Partial<TelemetrySample>): TelemetrySample {
  return {
    instanceId: 'host-cpu',
    definitionId: 'cpu.busy_ratio',
    definitionRevision: 1,
    collectorEpoch: 'abc123',
    sampleSeq: 1,
    ageMs: 500,
    windowMs: 10_000,
    aggregation: 'delta-ratio',
    scope: 'execution-host',
    status: 'ok',
    value: 0.5,
    ...overrides,
  }
}

describe('normalizeObservation：四态透传', () => {
  test('status=ok 且 scope 合法 ⇒ 透传 value', () => {
    const obs = normalizeObservation(sample({ status: 'ok', value: 0.42 }), CPU_DEFINITION)
    expect(obs).toEqual({ status: 'ok', value: 0.42 })
  })

  test('status=failed ⇒ 透传 errorCode', () => {
    const obs = normalizeObservation(sample({ status: 'failed', value: undefined, errorCode: 'READ_TIMEOUT' }), CPU_DEFINITION)
    expect(obs).toEqual({ status: 'failed', errorCode: 'READ_TIMEOUT' })
  })

  test('status=unsupported ⇒ 透传 errorCode', () => {
    const obs = normalizeObservation(
      sample({ status: 'unsupported', value: undefined, errorCode: 'SCOPE_NOT_VERIFIED', scope: 'unverified' }),
      CPU_DEFINITION,
    )
    expect(obs).toEqual({ status: 'unsupported', errorCode: 'SCOPE_NOT_VERIFIED' })
  })
})

describe('🔴 核心不变量：scope 不合法 ⇒ 无条件覆盖成 unsupported+UNKNOWN_SCOPE', () => {
  test('即使 status=ok 带着一个看起来完全正常的数值，scope 不合法也必须覆盖——这是最容易被漏掉的分支', () => {
    // 这条是本文件最重要的一条反证：一个"只在 status 已经非 ok 时才检查 scope"的弱实现，
    // 会让这条用例直接把错误的 value 透传出去（manager 没有曲线/口径能解释一个不认识的
    // scope 报回来的数），静默污染下游存储。
    const obs = normalizeObservation(sample({ status: 'ok', value: 0.99, scope: 'execution-hots' /* 拼写错误 */ }), CPU_DEFINITION)
    expect(obs).toEqual({ status: 'unsupported', errorCode: 'UNKNOWN_SCOPE' })
  })

  test('status=failed 时 scope 不合法同样覆盖（覆盖不分 status 原值）', () => {
    const obs = normalizeObservation(
      sample({ status: 'failed', value: undefined, errorCode: 'READ_TIMEOUT', scope: 'nonsense' }),
      CPU_DEFINITION,
    )
    expect(obs).toEqual({ status: 'unsupported', errorCode: 'UNKNOWN_SCOPE' })
  })

  test('"unverified" 哨兵值本身必须合法（不然 runner 自己产出的样本会被自己判成 UNKNOWN_SCOPE）', () => {
    const obs = normalizeObservation(
      sample({ status: 'unsupported', value: undefined, errorCode: 'SCOPE_NOT_VERIFIED', scope: 'unverified' }),
      CPU_DEFINITION,
    )
    expect(obs.status).toBe('unsupported')
    expect(obs).not.toEqual({ status: 'unsupported', errorCode: 'UNKNOWN_SCOPE' })
  })
})

describe('未知 status（wire 是开放字符串，这个分支真实可达）', () => {
  test('manager 还不认识的 status 值 ⇒ 按 unsupported 存，errorCode 带上原始值方便排查', () => {
    const obs = normalizeObservation(sample({ status: 'warming-up' as TelemetrySample['status'], value: undefined }), CPU_DEFINITION)
    expect(obs.status).toBe('unsupported')
    expect((obs as { errorCode?: string }).errorCode).toBe('UNKNOWN_STATUS:warming-up')
  })

  test('isKnownStatus 只认四态', () => {
    expect(isKnownStatus('ok')).toBe(true)
    expect(isKnownStatus('failed')).toBe(true)
    expect(isKnownStatus('unsupported')).toBe(true)
    expect(isKnownStatus('stale')).toBe(true)
    expect(isKnownStatus('warming-up')).toBe(false)
  })
})
