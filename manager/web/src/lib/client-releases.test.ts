// manager/web/src/lib/client-releases.test.ts —— 发布页展示层纯函数单测
//（由 manager 的 vitest 通过 `web/src/lib/**/*.test.ts` 这条 include 跑，见 manager/vitest.config.ts）
//
// 每条都问了一句"有没有一个更笨的实现也能通过"（§㊸）：按平台**数量**判齐全（两个都是 mac
// 也算齐）、以及一个永远返回 null 的一致性核对，都会在这里被抓出来。
//
// ⚠️ 这里**没有**版本号比较的用例了，因为前端不该有版本比较（见 lib/client-releases.ts 文件头：
// 那个判断的唯一实现在 manager 侧 compareVersions，两处各算会给出两个不同的 latest）。

import { describe, expect, test } from 'vitest'
import type { ClientReleaseRecord } from '@schema'
import { describeStoreInconsistency, hasCompleteAssets, missingPlatforms } from './client-releases'

function rel(version: string, state: ClientReleaseRecord['state'], platforms: Array<'macos-arm64' | 'linux-x86_64' | 'linux-aarch64' | 'macos-x86_64'> = ['macos-arm64', 'linux-x86_64']): ClientReleaseRecord {
  return {
    version,
    state,
    origin: 'ci',
    commitSha: null,
    pipelineId: null,
    createdAt: 0,
    publishedAt: null,
    activatedBy: null,
    assets: platforms.map((p) => ({ platform: p, sha256: 'a'.repeat(64), sizeBytes: 1 })),
  }
}

describe('平台齐全判定', () => {
  test('缺一个平台 → 不齐，并说得出缺哪个', () => {
    const item = rel('0.9.10', 'staged', ['macos-arm64'])
    expect(hasCompleteAssets(item)).toBe(false)
    expect(missingPlatforms(item)).toEqual(['linux-x86_64'])
  })

  test('两个 asset 都是同一个平台 → 仍然不齐（"数数量"那种实现会判成齐）', () => {
    const item = rel('0.9.12', 'staged', ['macos-arm64', 'macos-arm64'])
    expect(hasCompleteAssets(item)).toBe(false)
    expect(missingPlatforms(item)).toEqual(['linux-x86_64'])
  })

  test('两个平台都在 → 齐', () => {
    expect(hasCompleteAssets(rel('0.9.10', 'staged'))).toBe(true)
  })

  // 🔴 不变量 1 在展示层的形态：页面判"能不能发布"用的是 REQUIRED，不是"全部已知平台"。
  // 用 KNOWN 的后果不是报错，是**所有历史版本被标成"平台不齐 = 后端违约"、按钮全灰**。
  test('🔴 两个平台的历史 release（没有 linux-aarch64）→ 齐、不缺任何平台', () => {
    const item = rel('0.9.9', 'staged', ['macos-arm64', 'linux-x86_64'])
    console.log('原始事实: 两平台历史 release → hasCompleteAssets =', hasCompleteAssets(item), 'missing =', JSON.stringify(missingPlatforms(item)))
    expect(hasCompleteAssets(item), '两平台的历史 release 必须判成"齐"').toBe(true)
    expect(missingPlatforms(item), 'aarch64 不该出现在"缺哪些"里').toEqual([])
  })

  test('🔴 带 linux-aarch64 的三平台 release → 仍然"齐"，且 aarch64 不被算成多出来的问题', () => {
    const item = rel('0.15.0', 'staged', ['macos-arm64', 'linux-x86_64', 'linux-aarch64'])
    expect(hasCompleteAssets(item), 'extra ≠ incomplete').toBe(true)
    expect(missingPlatforms(item)).toEqual([])
  })

  test('🔴 三平台 release 但缺 linux-x86_64 → 不齐，且只报必需的那个（不能把 aarch64 顶上来凑数）', () => {
    const item = rel('0.15.0', 'staged', ['macos-arm64', 'linux-aarch64'])
    console.log('原始事实: 缺 linux-x86_64 的三平台 release → missing =', JSON.stringify(missingPlatforms(item)))
    expect(hasCompleteAssets(item)).toBe(false)
    expect(missingPlatforms(item)).toEqual(['linux-x86_64'])
  })

  test('带 macos-x86_64 的 release → 齐全，但缺 linux-x86_64 时 macos-x86_64 不能顶上来凑数', () => {
    expect(hasCompleteAssets(rel('0.26.0', 'staged', ['macos-arm64', 'linux-x86_64', 'macos-x86_64']))).toBe(true)
    const missingLinux = rel('0.26.0', 'staged', ['macos-arm64', 'macos-x86_64'])
    expect(hasCompleteAssets(missingLinux)).toBe(false)
    expect(missingPlatforms(missingLinux)).toEqual(['linux-x86_64'])
  })
})

describe('服务端三个值（items/latest/stagedCount）自相矛盾的核对', () => {
  test('一致时返回 null——这条保证核对函数不是"永远报警"或"永远不报"', () => {
    const latest = rel('0.9.9', 'published')
    expect(describeStoreInconsistency({ items: [latest, rel('0.9.10', 'staged')], latest, stagedCount: 1 })).toBeNull()
  })

  test('stagedCount 与列表条数不符 → 说得出具体差在哪', () => {
    const out = describeStoreInconsistency({ items: [rel('0.9.10', 'staged')], latest: null, stagedCount: 3 })
    // ✅ **保持 `.not.toBeNull()`**：`describeStoreInconsistency` 的返回类型是 `string | null`
    // （见 lib/client-releases.ts 的签名），**不含 `undefined`** ⇒ 这里本来就对，不是漏改。
    // （判据：`not.toBeNull()` 只在静态类型含 `undefined` 时才失效，而 `undefined !== null`。）
    expect(out).not.toBeNull()
    expect(out).toContain('stagedCount=3')
  })

  test('latest=null 但列表里有 published → 报出来（不能只信其中一个）', () => {
    const out = describeStoreInconsistency({ items: [rel('0.9.9', 'published')], latest: null, stagedCount: 0 })
    expect(out).toContain('latest=null')
  })

  test('latest 指向一条不是 published 的行 → 报出来', () => {
    const weird = rel('0.9.9', 'staged')
    const out = describeStoreInconsistency({ items: [weird], latest: weird, stagedCount: 1 })
    expect(out).toContain('不是 published')
  })

  test('latest 指向列表里不存在的一条 → 报出来', () => {
    const out = describeStoreInconsistency({ items: [], latest: rel('0.9.9', 'published'), stagedCount: 0 })
    expect(out).toContain('不在 items 列表里')
  })
})
