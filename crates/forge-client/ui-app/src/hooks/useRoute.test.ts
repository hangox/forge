import { describe, expect, it } from 'vitest'
import { initialSelectedJob } from './useRoute'

/**
 * 🔴 启动顺序即正确性（旧页面 2026-09-02 的一条确定性失效，坏了一轮）。
 *
 * 旧实现的顺序是 `selectJob(?job=)` **先**跑、`applyRoute()` **后**跑，于是
 * 「pathname 是 `/`（旧格式链接）+ 带 `?job=`」这种输入会被 applyRoute 的 deselect
 * 分支把刚选好的清掉——**确定性失效**，不是竞态。
 *
 * 迁到 React 之后这条顺序由 `useState(initialSelectedJob)` 的初值实现：
 *   query 优先于 path（query 覆盖 path 是既有行为），且"没有 job 段"才 deselect。
 * 下面把三种输入都钉住，其中第三种正是当年坏掉的那一种。
 */
function setUrl(url: string) {
  window.history.replaceState(null, '', url)
}

describe('initialSelectedJob', () => {
  it('旧格式 ?job= 在根路径：必须选中（当年就在这里被清掉）', () => {
    setUrl('/?job=job_a')
    expect(initialSelectedJob()).toBe('job_a')
  })

  it('深链 /<project>/<jobId>：按 path 选中', () => {
    setUrl('/acme-app/job_b')
    expect(initialSelectedJob()).toBe('job_b')
  })

  it('path 与 query 同时出现 → **query 覆盖 path**（既有行为，别当 bug 修）', () => {
    setUrl('/probe/job_a?job=job_b')
    expect(initialSelectedJob()).toBe('job_b')
  })

  it('项目列表（无 job 段）→ 不选中', () => {
    setUrl('/acme-app')
    expect(initialSelectedJob()).toBeNull()
    setUrl('/')
    expect(initialSelectedJob()).toBeNull()
  })

  it('`?t=` 不影响选中（token 由服务端换 cookie 并 302 掉，前端不读它）', () => {
    setUrl('/acme-app/job_c?t=deadbeef')
    expect(initialSelectedJob()).toBe('job_c')
  })

  it('占位段项目 + runId（提交阶段就失败的记录）仍能选中', () => {
    setUrl('/-/sess_manualtest_1')
    expect(initialSelectedJob()).toBe('sess_manualtest_1')
  })
})
