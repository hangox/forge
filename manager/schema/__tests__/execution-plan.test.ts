// 计划协议读/写两向都验；不能让“只保留第一条命令”或“旧 manager 剥字段后继续跑”通过。
import { describe, expect, test } from 'vitest'
import { z } from 'zod'
import { readFileSync } from 'node:fs'
import { createBuild } from '../api.ts'
import { executionPlan, jobSpec } from '../entities.ts'
import { requiredCapabilities } from '../../src/lib/capabilities.ts'

const config = { mounts: [], dockerArgs: {}, env: { MODE: 'test' }, sync: { exclude: ['out/**'] }, image: { source: 'registry', image: 'test:1' }, relay: { enabled: false }, tags: ['test'] }
const plan = { beforeScript: [['bash', 'prepare.sh']], script: [['tool', 'a b'], ['verify', '$literal']] }
const legacy = { project: 'test', command: ['true'], artifacts: ['out/**'], imageTag: 'test:1', config }

describe('executionPlan 协议', () => {
  test('旧命令省略计划字段；新计划保留完整步骤并要求协议能力', () => {
    const old = createBuild.req.parse(legacy)
    expect(JSON.parse(JSON.stringify(old)).config).not.toHaveProperty('executionPlan')
    expect(requiredCapabilities(old.config)).toEqual([])
    const body = createBuild.req.parse({ ...legacy, command: [], config: { ...config, executionPlan: plan } })
    expect(body.config.executionPlan).toEqual(plan)
    expect(body.command).toEqual([])
    expect(requiredCapabilities(body.config)).toEqual(['job.execution-plan.v1'])
    expect(createBuild.req.parse(JSON.parse(JSON.stringify(body))).config.executionPlan).toEqual(plan)
  })

  test('两种命令来源互斥，旧manager的真实min(1)守卫会拒绝计划型请求', () => {
    const legacyCommandGuard = z.object({ command: z.array(z.string()).min(1) }).passthrough()
    expect(legacyCommandGuard.safeParse(legacy).success).toBe(true)
    const body = { ...legacy, command: [], config: { ...config, executionPlan: plan } }
    expect(legacyCommandGuard.safeParse(body).success).toBe(false)
    expect(createBuild.req.safeParse({ ...body, command: ['first-only'] }).success).toBe(false)
    expect(createBuild.req.safeParse({ ...legacy, command: [] }).success).toBe(false)
    expect(createBuild.req.safeParse({ ...body, config: { ...config, execution_plan: plan } }).success).toBe(false)
  })

  test('JobSpec旧字段省略与新计划往返', () => {
    const raw = JSON.parse(readFileSync(new URL('../../../fixtures/protocol/valid/manager-runner/job-spec-dockerfile.json', import.meta.url), 'utf8'))
    expect(JSON.parse(JSON.stringify(jobSpec.parse(raw)))).not.toHaveProperty('executionPlan')
    expect(jobSpec.parse({ ...raw, command: [], executionPlan: plan }).executionPlan).toEqual(plan)
    expect(jobSpec.safeParse({ ...raw, command: [] }).success).toBe(false)
    expect(jobSpec.safeParse({ ...raw, executionPlan: plan }).success).toBe(false)
  })

  test('执行计划拒绝空程序/NUL和跨两组的数量/UTF8字节超限', () => {
    for (const argv of [[], [''], [' \t'], ['x', String.fromCharCode(0)]]) {
      expect(executionPlan.safeParse({ beforeScript: [argv], script: [['true']] }).success).toBe(false)
    }
    expect(executionPlan.safeParse({ beforeScript: [['x', '']], script: [['true']] }).success).toBe(true)
    // Unicode White_Space 与 Rust trim 对齐；JS trim 对 NEL/BOM 的集合不同。
    expect(executionPlan.safeParse({ beforeScript: [], script: [[String.fromCharCode(0x85)]] }).success).toBe(false)
    expect(executionPlan.safeParse({ beforeScript: [], script: [[String.fromCharCode(0xfeff)]] }).success).toBe(true)
    expect(executionPlan.safeParse({ beforeScript: Array.from({ length: 31 }, () => ['x']), script: [['x']] }).success).toBe(true)
    expect(executionPlan.safeParse({ beforeScript: Array.from({ length: 32 }, () => ['x']), script: [['x']] }).success).toBe(false)
    expect(executionPlan.safeParse({ beforeScript: [['x', 'a'.repeat(65531)]], script: [['x']] }).success).toBe(true)
    expect(executionPlan.safeParse({ beforeScript: [['x', 'a'.repeat(65532)]], script: [['x']] }).success).toBe(false)
    expect(executionPlan.safeParse({ beforeScript: [['x', '界'.repeat(21845)]], script: [['x']] }).success).toBe(false)
  })
})
