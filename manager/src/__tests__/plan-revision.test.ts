// manager/src/__tests__/plan-revision.test.ts
//
// T3 复核（reviewer 2026-09-10）：`revision` 的两问必须**自己先写成测试**，
// 而不是靠"验收时记得跑"。
//
// 为什么值得单独测：`desiredCollectionRevision` 与请求里 `collectionRevision` 的**不等**
// 是 `plan-not-applied` 的**唯一判据**。内容派生最常见的写错方式是**把时间戳或随机数混进 hash**
// ⇒ 下面 ① 照样过、② 炸 ⇒ "计划一直在变" ⇒ **runner 侧的表现是「窗口永远攒不满」**
// —— 又一个"错了但什么都不响"。

import { describe, expect, test } from 'vitest'
import { planRevision } from '../routes/runner-telemetry.ts'

const instanceA = { instanceId: 'host-cpu', definitionId: 'cpu.busy_ratio', intervalMs: 2_000 }
const instanceB = { instanceId: 'host-mem', definitionId: 'memory.available_ratio', intervalMs: 2_000 }

describe('planRevision 是纯内容派生', () => {
  test('① 实例内容变 ⇒ revision 变', () => {
    expect(planRevision([instanceA])).not.toBe(planRevision([instanceA, instanceB]))
    expect(planRevision([instanceA, instanceB])).not.toBe(planRevision([instanceB, instanceA]))
    expect(planRevision([instanceA])).not.toBe(planRevision([{ ...instanceA, intervalMs: 5_000 }]))
  })

  test('② 同内容连算两次 ⇒ revision 相同（**必须跨时间**，否则混时间戳的实现会侥幸通过）', async () => {
    // 【阈值 5ms 的来源】Date.now() 的粒度是 1ms ⇒ 同一毫秒内连调两次时，**"混了时间戳"的
    // 实现照样给出相同值**，② 就是【假绿】的（2026-09-10 mutation 实测：混入 Date.now() 后
    // ② 仍通过，是 ③ 抓到的）。跨 5ms 足以让 1ms 粒度的差异显现。
    // 🔴 **本条防不住秒级时间戳**（如 `Math.floor(Date.now()/1000)`）：跨 5ms 时它仍然相同，
    //    要抓住需跨 1s，而测试变慢的代价 > 收益（秒级写法罕见得多）。
    // ⇒ 不要以为这条覆盖了"所有时间依赖"。
    // 【通用判据】mutation 变绿时，**先证明"注入的差异真的产生了"，再去找"谁顶住了"**——
    //    顺序反了会在一个不存在的邻居上找很久（本次就是"注入压根没生效"那一类）。
    const first = planRevision([instanceA, instanceB])
    await new Promise((resolve) => setTimeout(resolve, 5))
    expect(planRevision([instanceA, instanceB]), '跨 5ms 后必须仍相同').toBe(first)
    const empty = planRevision([])
    await new Promise((resolve) => setTimeout(resolve, 5))
    expect(planRevision([])).toBe(empty)
    // 隔着一次其它计算再算一次，仍必须相同（防"缓存/全局计数"这类实现）
    planRevision([instanceB])
    expect(planRevision([instanceA, instanceB])).toBe(first)
  })

  test('反证：空计划有它自己的确定值，且【不赋予任何特殊含义】', () => {
    // team-lead 2026-09-10 裁决 (i)：不给任何 revision 值赋予特殊含义
    // （"r0 = 尚无配置"那种约定需要人记住，而内容派生不需要）。
    const empty = planRevision([])
    expect(empty).toMatch(/^p[0-9a-f]{12}$/)
    expect(planRevision([])).toBe(empty)
    // 它必须与任何非空计划都不同——否则"清空"与"有配置"在 revision 上同形。
    expect(planRevision([instanceA])).not.toBe(empty)
  })
})
