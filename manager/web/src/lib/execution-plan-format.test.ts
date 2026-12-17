import { expect, test } from 'vitest'
import { formatJobCommand } from './format.ts'

test('普通命令展示逐字不变', () => {
  expect(formatJobCommand({ command: ['gradle', 'build'] })).toBe('gradle build')
})

test('历史展示包含全部准备和主步骤，不偷取第一条', () => {
  const output = formatJobCommand({ command: [], executionPlan: { beforeScript: [['prepare', 'a b']], script: [['first'], ['second', '$literal']] } })
  expect(output).toBe('[准备 1] ["prepare","a b"]\n[主步骤 1] ["first"]\n[主步骤 2] ["second","$literal"]')
})
