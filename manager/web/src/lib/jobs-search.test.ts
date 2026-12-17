// manager/web/src/lib/jobs-search.test.ts
//
// 批次 1 的七条验收判据里，④⑤⑥⑦ 全部落在这些纯函数上（①②③ 要浏览器，归 e2e/qa）。
// 每条都按 §㊸ 配了"更笨的实现也能过吗"的反证。

import { describe, expect, test } from 'vitest'
import { applyJobsFilter, parseJobsSearch, withJobsPage } from './jobs-search.ts'

const p = (s: string) => new URLSearchParams(s)

describe('parseJobsSearch（读：URL → 请求参数）', () => {
  test('⑦ 零参数：三个筛选都是 undefined、页码 1', () => {
    const r = parseJobsSearch(p(''))
    expect(r.status).toBeUndefined()
    expect(r.clientEndpointId).toBeUndefined()
    expect(r.project).toBeUndefined()
    expect(r.page).toBe(1)
    expect(r.invalidStatus).toBeNull()
    expect(r.invalidPage).toBeNull()
  })

  test('① 直开 ?status=failed&page=2：原样读出', () => {
    const r = parseJobsSearch(p('status=failed&page=2'))
    expect(r.status).toBe('failed')
    expect(r.page).toBe(2)
  })

  test('④ 非法 status：忽略该筛选，但把原始值报出来（URL 不动）', () => {
    const params = p('status=bogus&project=demo')
    const r = parseJobsSearch(params)
    expect(r.status).toBeUndefined()
    expect(r.invalidStatus).toBe('bogus')
    expect(r.project).toBe('demo')
    // 🔴 关键：解析**不修改** URLSearchParams（④ 要求非法值仍留在地址栏）
    expect(params.toString()).toBe('status=bogus&project=demo')
  })

  test('⑤ page 非正整数：回退 1，并把原始值报出来', () => {
    expect(parseJobsSearch(p('page=0'))).toMatchObject({ page: 1, invalidPage: '0' })
    expect(parseJobsSearch(p('page=-3'))).toMatchObject({ page: 1, invalidPage: '-3' })
    expect(parseJobsSearch(p('page=abc'))).toMatchObject({ page: 1, invalidPage: 'abc' })
  })

  test('⑤ 反证：?page=2.5 不能被悄悄当成第 2 页（Number() 会这么干）', () => {
    expect(parseJobsSearch(p('page=2.5'))).toMatchObject({ page: 1, invalidPage: '2.5' })
    // 反证：0x2 用 Number() 也是 2，必须按非法处理
    expect(parseJobsSearch(p('page=0x2'))).toMatchObject({ page: 1, invalidPage: '0x2' })
  })

  test('⑤ ?page=9999 是合法正整数 ⇒ 不做非法判定（越界由响应里的 totalPages 判）', () => {
    const r = parseJobsSearch(p('page=9999'))
    expect(r.page).toBe(9999)
    expect(r.invalidPage).toBeNull()
  })

  test('空字符串的筛选值等同于"没这个筛选"', () => {
    const r = parseJobsSearch(p('clientEndpointId=&project='))
    expect(r.clientEndpointId).toBeUndefined()
    expect(r.project).toBeUndefined()
  })
})

describe('applyJobsFilter（写：改筛选）', () => {
  test('🔴 ⑥ 在第 3 页改筛选 ⇒ 页码归 1（且不出现越界横幅）', () => {
    const next = applyJobsFilter(p('status=queued&page=3'), { status: 'failed' })
    expect(next.get('status')).toBe('failed')
    expect(next.get('page')).toBeNull() // 默认值不进 URL ⇒ 等价于第 1 页
  })

  test('反证：不删 page 的实现会 push 出 ?status=failed&page=3', () => {
    const next = applyJobsFilter(p('status=queued&page=3'), { status: 'failed' })
    expect(next.toString()).not.toContain('page=3')
  })

  test('只改一个筛选，其它原样保留', () => {
    const next = applyJobsFilter(p('status=queued&clientEndpointId=abc&page=2'), { project: 'demo' })
    expect(next.get('status')).toBe('queued')
    expect(next.get('clientEndpointId')).toBe('abc')
    expect(next.get('project')).toBe('demo')
    expect(next.get('page')).toBeNull()
  })

  test('patch 传 null ⇒ 删掉该筛选（"清除这个筛选"按钮用）', () => {
    const next = applyJobsFilter(p('status=bogus&project=demo'), { status: null })
    expect(next.get('status')).toBeNull()
    expect(next.get('project')).toBe('demo')
  })

  test('patch 没提到的 key 一律不动（undefined ≠ null）', () => {
    const next = applyJobsFilter(p('status=queued&project=demo'), {})
    expect(next.get('status')).toBe('queued')
    expect(next.get('project')).toBe('demo')
  })

  test('不修改传入的 URLSearchParams（纯函数）', () => {
    const original = p('status=queued&page=3')
    applyJobsFilter(original, { status: 'failed' })
    expect(original.toString()).toBe('status=queued&page=3')
  })
})

describe('withJobsPage（写：翻页）', () => {
  test('第 2 页写进 URL，保留其它筛选', () => {
    const next = withJobsPage(p('status=failed'), 2)
    expect(next.get('page')).toBe('2')
    expect(next.get('status')).toBe('failed')
  })

  test('🔴 回到第 1 页 ⇒ 删掉 page（§九：默认值不进 URL）', () => {
    expect(withJobsPage(p('status=failed&page=3'), 1).get('page')).toBeNull()
    expect(withJobsPage(p('page=3'), 0).get('page')).toBeNull()
  })

  test('反证：写成 ?page=1 的实现会让"直开 /jobs"与"回到第 1 页"产出不同 URL', () => {
    expect(withJobsPage(p(''), 1).toString()).toBe('')
  })
})
