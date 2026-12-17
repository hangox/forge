// manager/web/src/lib/artifact-pull-metrics.test.ts —— bytesComparisonLabel / sameArtifactHistory
// 边界测试（reviewer 复核 minor #1：这两个纯函数之前零测试覆盖）。

import { describe, expect, test } from 'vitest'
import type { ArtifactPullItemView } from './api'
import { bytesComparisonLabel, sameArtifactHistory } from './artifact-pull-metrics'

function item(overrides: Partial<ArtifactPullItemView> = {}): ArtifactPullItemView {
  return {
    id: 'apo_1',
    artifactIndex: 0,
    artifactName: 'app-debug.apk',
    artifactSha256: 'a'.repeat(64),
    originalBytes: 1000,
    ordinal: 0,
    mode: 'delta',
    outcome: 'succeeded',
    transferredBytes: 500,
    durationMs: 1000,
    fallbackReason: null,
    failureStage: null,
    failureCode: null,
    entriesChanged: 10,
    entriesTotal: 100,
    ...overrides,
  }
}

describe('bytesComparisonLabel', () => {
  test('full 模式恒不显示——transferred 恒等于 original，没有信息量', () => {
    expect(bytesComparisonLabel(item({ mode: 'full', transferredBytes: 1000, originalBytes: 1000 }))).toBeNull()
  })

  test('失败项不显示——transferredBytes 是"失败前部分字节"，跟节省/额外传输语义不兼容', () => {
    expect(bytesComparisonLabel(item({ outcome: 'failed' }))).toBeNull()
  })

  test('originalBytes <= 0 不显示（防御：不拿 0 做分母）', () => {
    expect(bytesComparisonLabel(item({ originalBytes: 0 }))).toBeNull()
  })

  test('delta 传得比原始小 → "省了 X%"', () => {
    expect(bytesComparisonLabel(item({ mode: 'delta', originalBytes: 1000, transferredBytes: 250 }))).toBe('省了 75%')
  })

  test('delta 传得跟原始一样多（差量没有任何收益）→ "省了 0%"，不是不显示', () => {
    expect(bytesComparisonLabel(item({ mode: 'delta', originalBytes: 1000, transferredBytes: 1000 }))).toBe('省了 0%')
  })

  test('fallback-full 传得比原始多（探测字节 + 全量）→ "额外传输 X MB"，不是负的"节省率"', () => {
    const result = bytesComparisonLabel(item({ mode: 'fallback-full', originalBytes: 1000, transferredBytes: 1200 }))
    expect(result).toBe('额外传输 200 B')
  })
})

describe('sameArtifactHistory', () => {
  test('map 里没有这个 sha256 → 空数组，不是 undefined 或抛错', () => {
    expect(sameArtifactHistory(item(), new Map())).toEqual([])
  })

  test('map 里只有自己 → 排除自己后为空数组', () => {
    const self = item({ id: 'apo_self' })
    const map = new Map([[self.artifactSha256, [self]]])
    expect(sameArtifactHistory(self, map)).toEqual([])
  })

  test('map 里有同 sha256 的其它 attempt → 返回它们，排除自己，不受顺序影响', () => {
    const self = item({ id: 'apo_self', artifactSha256: 'a'.repeat(64) })
    const other1 = item({ id: 'apo_other1', artifactSha256: 'a'.repeat(64), mode: 'full', durationMs: 2000 })
    const other2 = item({ id: 'apo_other2', artifactSha256: 'a'.repeat(64), mode: 'delta', durationMs: 500 })
    const map = new Map([[self.artifactSha256, [other1, self, other2]]])
    const history = sameArtifactHistory(self, map)
    expect(history.map((h) => h.id)).toEqual(['apo_other1', 'apo_other2'])
  })

  test('不同 sha256 的条目不会混进来（调用方按 sha256 分桶，这里只信任传入的 key 查找）', () => {
    const self = item({ id: 'apo_self', artifactSha256: 'a'.repeat(64) })
    const unrelated = item({ id: 'apo_unrelated', artifactSha256: 'b'.repeat(64) })
    const map = new Map([
      [self.artifactSha256, [self]],
      [unrelated.artifactSha256, [unrelated]],
    ])
    expect(sameArtifactHistory(self, map)).toEqual([])
  })
})
