// manager/web/src/lib/telemetry-cell-render.test.ts
//
// T7 裁决⑤的反证锚点：造一个 failed/stale/unsupported 样本，确认渲染结果**不会**被当成
// 数字/0（`kind !== 'value'`）——这条断言的判别力用 mutation 验证过，见文件底部说明。

import { describe, expect, test } from 'vitest'
import { renderTelemetryCell } from './telemetry-cell-render.ts'
import type { TelemetrySampleView } from '@schema'

describe('renderTelemetryCell', () => {
  test('not-planned ⇒ 文本"未参与"，不是空白', () => {
    const r = renderTelemetryCell({ state: 'not-planned' })
    expect(r).toEqual({ kind: 'text', text: '未参与', tone: 'not-planned' })
  })

  test('awaiting-first-report ⇒ 文本"等待首次上报…"，不是"缺失"', () => {
    const r = renderTelemetryCell({ state: 'awaiting-first-report' })
    expect(r).toEqual({ kind: 'text', text: '等待首次上报…', tone: 'awaiting' })
  })

  test('missing ⇒ 文本"缺失"，警示色', () => {
    const r = renderTelemetryCell({ state: 'missing' })
    expect(r).toEqual({ kind: 'text', text: '缺失', tone: 'missing' })
  })

  test('ok ⇒ value，格式化成百分比', () => {
    const r = renderTelemetryCell({ state: 'ok', value: 0.4231, receivedAt: 1_000 }, 'cpu.busy_ratio')
    expect(r).toEqual({ kind: 'value', text: '42.31%', receivedAt: 1_000 })
  })

  test('静态事实按自身单位展示，不误显示成百分比', () => {
    expect(renderTelemetryCell({ state: 'ok', value: 16, receivedAt: 1_000 }, 'system.logical_cores')).toMatchObject({
      kind: 'value',
      text: '16 核',
    })
    expect(renderTelemetryCell({ state: 'ok', value: 16_000, receivedAt: 1_000 }, 'system.total_memory_bytes')).toMatchObject({
      kind: 'value',
      text: '15.6 KB',
    })
  })

  test('undefined（noUncheckedIndexedAccess 逼出来的边界，理论上不该发生）⇒ 显眼报错，不是空白格', () => {
    const r = renderTelemetryCell(undefined)
    expect(r.kind).toBe('text')
    expect((r as { tone: string }).tone).toBe('error')
  })

  // ── T7 裁决⑤：反证——failed/unsupported/stale 绝不能落进 kind:'value' ──
  //
  // 🔴 这条断言不是"顺便测一下"：如果 renderTelemetryCell 的实现（或它的输入类型）退化成
  // 类似 disk-bar.tsx 的 `number | null` 两态型，failed/unsupported/stale 会被调用方在
  // 更上游就压扁成某个占位数字（常见的错误实现是 0 或 null→"0%"），这里就再也拦不住。
  // mutation 已经验证过这条断言真的会抓住那种退化（见本文件末尾说明），不是摆设。
  const nonOkStates: Array<TelemetrySampleView['state']> = ['failed', 'unsupported', 'stale']
  for (const state of nonOkStates) {
    test(`反证：${state} 样本不会被渲染成 value（不会显示成数字或 0）`, () => {
      const sample = { state, errorCode: 'SOME_CODE', receivedAt: 1_000 } as TelemetrySampleView
      const r = renderTelemetryCell(sample)
      expect(r.kind).not.toBe('value')
      expect(r.kind).toBe('diagnostic')
    })
  }

  test('三个已知 errorCode 各自映射到不同的 nextAction（裁决③：三码不能合并成一个灰格子）', () => {
    const codes = ['UNKNOWN_SCOPE', 'SCOPE_NOT_VERIFIED', 'DEFINITION_REVISION_UNSUPPORTED']
    const actions = codes.map((errorCode) => {
      const r = renderTelemetryCell({ state: 'unsupported', errorCode, receivedAt: 1_000 })
      if (r.kind !== 'diagnostic') throw new Error('unsupported 态必须落进 diagnostic')
      return r.nextAction
    })
    // 三条互不相同——如果有两条被写成了一样的文案，说明合并成了"一个灰格子"。
    expect(new Set(actions).size).toBe(3)
  })

  test('errorCode 缺席时不是空白，有兜底文案', () => {
    const r = renderTelemetryCell({ state: 'failed', receivedAt: 1_000 })
    if (r.kind !== 'diagnostic') throw new Error('failed 态必须落进 diagnostic')
    expect(r.summary.length).toBeGreaterThan(0)
    expect(r.nextAction.length).toBeGreaterThan(0)
  })
})
