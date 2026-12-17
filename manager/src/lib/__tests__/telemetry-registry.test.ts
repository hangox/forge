// manager/src/lib/__tests__/telemetry-registry.test.ts
//
// T5 清单 A③ 的机器化验证：**每个 definition 的合法 scope 集合都必须包含 "unverified"**——
// 否则 runner 自己产出的 SCOPE_NOT_VERIFIED 样本会被这里再判一次 UNKNOWN_SCOPE，两个诊断码
// 自相矛盾（一台"没配"的机器会在 manager 侧显示成"配错了"）。这条不变量最容易在"新增一个
// definition 时忘了加 unverified"这种场景下悄悄破坏，所以要有一条通用测试遍历整张表，
// 不是只测已知的三条——这样新增第四个 definition 时，忘加会立刻红，不用等到下次讨论这个话题。

import { describe, expect, test } from 'vitest'
import { findDefinition, isLegalScope, TELEMETRY_DEFINITIONS, UNVERIFIED_SCOPE } from '../telemetry-registry.ts'

describe('TELEMETRY_DEFINITIONS 的不变量', () => {
  test('每一条的合法 scope 集合都必须包含 UNVERIFIED_SCOPE（A③，遍历整张表，不是只测已知三条）', () => {
    for (const def of TELEMETRY_DEFINITIONS) {
      expect(def.legalScopes, `${def.definitionId}@${def.definitionRevision} 的 legalScopes 缺少 UNVERIFIED_SCOPE`).toContain(
        UNVERIFIED_SCOPE,
      )
    }
  })

  test('表里没有重复的 (definitionId, definitionRevision) 对', () => {
    const keys = TELEMETRY_DEFINITIONS.map((d) => `${d.definitionId}@${d.definitionRevision}`)
    expect(new Set(keys).size, '存在重复的 definitionId+definitionRevision——findDefinition 只能返回其中一条').toBe(keys.length)
  })
})

describe('findDefinition：definitionId 与 definitionRevision 都要精确匹配', () => {
  test('已知的 (id, revision) 组合能查到', () => {
    expect(findDefinition('cpu.busy_ratio', 1)).toBeDefined()
    expect(findDefinition('memory.available_ratio', 1)).toBeDefined()
    expect(findDefinition('memory.pressure_level', 1)).toBeDefined()
    expect(findDefinition('system.logical_cores', 1)).toBeDefined()
    expect(findDefinition('system.total_memory_bytes', 1)).toBeDefined()
  })

  test('反证：definitionId 对但 definitionRevision 不对 ⇒ 查不到——不能只比对 definitionId', () => {
    // 理由同 runner 侧 T4 的 TelemetryDriver::apply_plan：只查 definitionId 会让 manager
    // 把一个它其实不认识的口径版本当成认识的那个去解释，这正是 revision 字段要防的"猜"。
    expect(findDefinition('cpu.busy_ratio', 2)).toBeUndefined()
    expect(findDefinition('cpu.busy_ratio', 999)).toBeUndefined()
  })

  test('未知 definitionId 查不到', () => {
    expect(findDefinition('disk.free_ratio', 1)).toBeUndefined()
  })
})

describe('isLegalScope', () => {
  test('已注册的 scope 值合法', () => {
    const cpu = findDefinition('cpu.busy_ratio', 1)!
    expect(isLegalScope(cpu, 'execution-host')).toBe(true)
    expect(isLegalScope(cpu, UNVERIFIED_SCOPE)).toBe(true)
  })

  test('反证：未注册的 scope 值不合法（典型场景：runner.toml 里配置写错了）', () => {
    const cpu = findDefinition('cpu.busy_ratio', 1)!
    expect(isLegalScope(cpu, 'execution-hots')).toBe(false) // 拼写错误
    expect(isLegalScope(cpu, 'execution-container-cgroup')).toBe(false) // CPU 没有这个自验证分支
  })

  test('静态事实的 scope 与对应动态信号一致', () => {
    const cpu = findDefinition('cpu.busy_ratio', 1)!
    const cores = findDefinition('system.logical_cores', 1)!
    const memory = findDefinition('memory.available_ratio', 1)!
    const totalMemory = findDefinition('system.total_memory_bytes', 1)!
    expect(cores.legalScopes).toEqual(cpu.legalScopes)
    expect(totalMemory.legalScopes).toEqual(memory.legalScopes)
  })

  test('内存的 execution-container-cgroup 只对内存合法，对 CPU 不合法', () => {
    // 这条专门防"把 legalScopes 复制粘贴到另一个 definition 却忘了删"这种手误。
    const memory = findDefinition('memory.available_ratio', 1)!
    const cpu = findDefinition('cpu.busy_ratio', 1)!
    expect(isLegalScope(memory, 'execution-container-cgroup')).toBe(true)
    expect(isLegalScope(cpu, 'execution-container-cgroup')).toBe(false)
  })
})
