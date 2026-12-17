// manager/src/lib/__tests__/tags.test.ts
//
// docs/design/26 准则 3：tag 表示"归谁用"，不表示"能干什么"。这两个纯函数是这条准则在
// 代码里的全部实现——测试要钉住的核心性质是**子集包含**，尤其是"空集合"这条边界。
//
// 🔴 2026-09-08 语义收紧（用户拍板，止血旧 client 空 tags 落到"归属完全不同"的机器，
// 如 runner-mac-1 只该接 iOS 活）：空 jobTags 不再对"任何 runnerTags"恒为 true，只对
// "同样是空 runnerTags"恒为 true。旧版本这里的注释写着"历史兼容的全部依据"，那份历史
// 兼容现在收窄成"两边都没配 tags 时才兼容"——job 没配、runner 配了，不再算匹配。

import { describe, expect, test } from 'vitest'
import { jobTagsFromConfig, runnerSatisfiesJobTags } from '../tags.ts'
import type { JobConfig } from '../../../schema/entities.ts'

function config(overrides: Partial<JobConfig> = {}): JobConfig {
  return {
    mounts: [],
    dockerArgs: {},
    env: {},
    sync: { exclude: [] },
    image: { source: 'registry', image: 'img:latest' },
    relay: { enabled: false, role: 'client' },
    tags: [],
    ...overrides,
  }
}

describe('jobTagsFromConfig', () => {
  test('config.tags 原样取出', () => {
    expect(jobTagsFromConfig(config({ tags: ['acme-app-ios', 'macos'] }))).toEqual(['acme-app-ios', 'macos'])
  })

  test('config.tags 为空数组时原样返回空数组', () => {
    expect(jobTagsFromConfig(config({ tags: [] }))).toEqual([])
  })

  // 🔴 2026-09-06（准则 7，用户拍板）：这里曾经有一条"未声明 tags 的历史行返回空数组，
  // 不抛异常"的防御性测试（`config.tags ?? []`）。现在故意删掉这条防御，改成一次性数据
  // 迁移保证不变量（见 `tags.ts::jobTagsFromConfig` 的文档注释）——如果这个不变量被打破
  // （比如未来有代码绕开 zod 校验直接写 `jobs.config`），期望的行为是**在这里抛
  // TypeError、当场暴露违反不变量的写入点**，不是被这个函数悄悄兜成 `[]` 掩盖过去。
  // 因此不再需要（也不应该再有）一条"验证它不会抛异常"的测试。
})

describe('runnerSatisfiesJobTags：子集包含', () => {
  test('空 jobTags 只匹配同样空 runnerTags 的 runner——两边都"未配置"才算历史兼容', () => {
    expect(runnerSatisfiesJobTags([], [])).toBe(true)
  })

  test('🔴 空 jobTags 遇到已配置 tags 的 runner ⇒ false——这是 2026-09-08 收紧的那条界线本身', () => {
    // 这条曾经断言 true（"历史兼容的全部依据"）。旧语义下，老 client（不发 tags）提交的
    // job 会被判定为满足任何 runner，包括归属完全不同的机器（比如只该接 iOS 活的
    // runner-mac-1）——这正是要堵住的洞。新语义下，job 没声明归属就不该匹配已经声明了
    // 明确归属的 runner。
    expect(runnerSatisfiesJobTags([], ['macos', 'acme-app-ios'])).toBe(false)
  })

  test('runner 的 tags 是 job 要求的超集 ⇒ true', () => {
    expect(runnerSatisfiesJobTags(['acme-app-ios'], ['acme-app-ios', 'macos'])).toBe(true)
    expect(runnerSatisfiesJobTags(['acme-app-ios', 'macos'], ['acme-app-ios', 'macos'])).toBe(true)
  })

  test('runner 缺任意一个 job 要求的 tag ⇒ false（不是"部分匹配就算"）', () => {
    expect(runnerSatisfiesJobTags(['acme-app-ios', 'macos'], ['acme-app-ios'])).toBe(false)
  })

  test('runner 完全没有 tags、job 有要求 ⇒ false', () => {
    expect(runnerSatisfiesJobTags(['acme-app-ios'], [])).toBe(false)
  })
})
