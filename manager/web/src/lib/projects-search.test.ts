// manager/web/src/lib/projects-search.test.ts
//
// 批次 3 的 `/projects?archived=1` URL 状态纯函数测试。组件级测试结构上不在 vitest include
// 里，所以这里钉住读/写判据；真实浏览器的勾选框、地址栏与前进/后退留给 e2e。

import { describe, expect, test } from 'vitest'
import { applyProjectsArchive, parseProjectsSearch } from './projects-search.ts'

const p = (s: string) => new URLSearchParams(s)

describe('parseProjectsSearch（读：URL → 归档筛选）', () => {
  test('零参数 ⇒ 默认不显示归档', () => {
    expect(parseProjectsSearch(p('')).showArchived).toBe(false)
  })

  test('archived=1 ⇒ 显示归档', () => {
    expect(parseProjectsSearch(p('archived=1')).showArchived).toBe(true)
  })

  test('其它 archived 值 ⇒ 按默认值不显示归档', () => {
    expect(parseProjectsSearch(p('archived=true')).showArchived).toBe(false)
    expect(parseProjectsSearch(p('archived=0')).showArchived).toBe(false)
  })
})

describe('applyProjectsArchive（写：归档筛选 → URL）', () => {
  test('勾选 ⇒ 写入 archived=1，保留其它参数', () => {
    const next = applyProjectsArchive(p('q=demo'), true)
    expect(next.get('archived')).toBe('1')
    expect(next.get('q')).toBe('demo')
  })

  test('取消勾选 ⇒ 删除 archived，保留其它参数', () => {
    const next = applyProjectsArchive(p('archived=1&q=demo'), false)
    expect(next.get('archived')).toBeNull()
    expect(next.get('q')).toBe('demo')
  })

  test('不修改传入的 URLSearchParams（纯函数）', () => {
    const original = p('archived=1')
    applyProjectsArchive(original, false)
    expect(original.toString()).toBe('archived=1')
  })
})
