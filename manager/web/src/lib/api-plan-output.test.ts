// 请求封装必须返回 zod 输出类型：beforeScript 缺省值由 parse 填充，不是仍可能 undefined。
import { readFileSync } from 'node:fs'
import { afterEach, expect, test, vi } from 'vitest'
import type { BuildSnapshot } from '@schema'
import { api } from './api.ts'

afterEach(() => vi.unstubAllGlobals())

test('计划默认值同时体现在运行时值和输出类型上', async () => {
  const raw = JSON.parse(readFileSync(new URL('../../../../fixtures/protocol/valid/manager-client/build-snapshot-running.json', import.meta.url), 'utf8'))
  raw.command = []
  raw.executionPlan = { script: [['true']] }
  vi.stubGlobal('fetch', vi.fn().mockResolvedValue(new Response(JSON.stringify(raw), { status: 200, headers: { 'Content-Type': 'application/json' } })))
  const snapshot: BuildSnapshot = await api.job('fixture')
  const before: string[][] = snapshot.executionPlan!.beforeScript
  expect(before).toEqual([])
  expect(snapshot.executionPlan!.script).toEqual([['true']])
})
