// manager/web/src/lib/reports-search.test.ts
//
// 批次 3 的 `/reports?q=` URL 状态纯函数测试。组件级测试结构上不在 vitest include 里，
// 所以这里钉住读/写判据；真实浏览器的输入框、地址栏与前进/后退留给 e2e。

import { describe, expect, test } from 'vitest'
import { applyReportsQuery, parseReportsQuery } from './reports-search.ts'

const p = (s: string) => new URLSearchParams(s)

describe('parseReportsQuery（读：URL → 搜索词）', () => {
  test('零参数 ⇒ 空字符串（不过滤）', () => {
    expect(parseReportsQuery(p(''))).toBe('')
  })

  test('q=job_abc ⇒ 原样读出', () => {
    expect(parseReportsQuery(p('q=job_abc'))).toBe('job_abc')
  })

  test('q 带首尾空白 ⇒ 保留原始值，裁剪只在写 URL 时做', () => {
    expect(parseReportsQuery(p('q=%20job_abc%20'))).toBe(' job_abc ')
  })

  test('q 缺失与 q= 空字符串等价', () => {
    expect(parseReportsQuery(p('q='))).toBe('')
  })
})

describe('applyReportsQuery（写：搜索词 → URL）', () => {
  test('非空查询 ⇒ 写入 q，保留其它参数', () => {
    const next = applyReportsQuery(p('archived=1'), 'job_abc')
    expect(next.get('q')).toBe('job_abc')
    expect(next.get('archived')).toBe('1')
  })

  test('首尾空白不参与搜索且不写进 URL', () => {
    expect(applyReportsQuery(p(''), '  job_abc  ').get('q')).toBe('job_abc')
  })

  test('空查询 ⇒ 删除 q，保留其它参数', () => {
    const next = applyReportsQuery(p('q=job_abc&archived=1'), '')
    expect(next.get('q')).toBeNull()
    expect(next.get('archived')).toBe('1')
  })

  test('只有空白 ⇒ 同样删除 q', () => {
    expect(applyReportsQuery(p('q=job_abc'), '   ').get('q')).toBeNull()
  })

  test('不修改传入的 URLSearchParams（纯函数）', () => {
    const original = p('q=job_abc')
    applyReportsQuery(original, '')
    expect(original.toString()).toBe('q=job_abc')
  })
})
