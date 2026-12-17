// manager/web/src/lib/i18n.test.ts
//
// 钉住 zh-CN / en-US 两个 message 表的**键集完全一致**（2026-09-17，本次改动的加固一）。
//
// 【为什么值得单独测】`i18n.tsx` 的类型系统只保证"消费点用到的键在 zh-CN 里存在"
// （`MessageKey = keyof typeof messages['zh-CN']`，只锚定 zh-CN 一侧）。它不保证 en-US
// 也有同一把键——先加 zh-CN 会在消费点报类型错（强制补齐），但**反过来先加 en-US、忘了加
// zh-CN 是完全静默的**：TS 不会报错，`t()` 在 zh-CN 下会返回 `undefined`（`messages['zh-CN']`
// 里没有那个键），页面上那处文案直接消失，而这在开着中文 locale 跑的本地/CI 环境里根本
// 触发不到。这条测试把"键集不一致"从"要等到有人切成英文才会发现"变成"每次 `npm test` 都会红"。
//
// 【为什么不测每个键的翻译内容是否"翻得好"】那是翻译质量问题，不是本仓库工程纪律要防的
// 那类"错了但什么都不响"——键集不一致才是。

import { describe, expect, test } from 'vitest'
import { messages } from './i18n'

describe('i18n message 表：zh-CN 与 en-US 键集必须逐字相等', () => {
  test('两个表的键集相同（既不缺也不多）', () => {
    const zhKeys = Object.keys(messages['zh-CN']).sort()
    const enKeys = Object.keys(messages['en-US']).sort()
    expect(enKeys, 'en-US 相对 zh-CN 缺键或多键——分别看下面两条差集').toEqual(zhKeys)
  })

  test('自检：探针必须能在真的漏了一个键时报警（正对照）', () => {
    const zhKeys = new Set(Object.keys(messages['zh-CN']))
    const enKeysMissingOne = new Set(Object.keys(messages['en-US']))
    // 任取一个真实存在的键模拟"忘了在 en-US 里加"。
    const anyKey = [...zhKeys][0]
    if (anyKey !== undefined) enKeysMissingOne.delete(anyKey)
    expect(
      [...zhKeys].sort(),
      '这个探针必须能在键集不一致时给出不同的两个数组，否则上一条断言不构成证据',
    ).not.toEqual([...enKeysMissingOne].sort())
  })

  test('两个表的键数量相同（非空，防止两边都被清空还能通过上一条 toEqual([], [])）', () => {
    const zhKeys = Object.keys(messages['zh-CN'])
    const enKeys = Object.keys(messages['en-US'])
    expect(zhKeys.length).toBeGreaterThan(0)
    expect(enKeys.length).toBe(zhKeys.length)
  })
})
