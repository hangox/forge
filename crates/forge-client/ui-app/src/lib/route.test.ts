import { describe, expect, it } from 'vitest'
import { jobUrl, parseRoute, parseSegments, projectSeg, UNKNOWN_PROJECT_LABEL } from './route'

/**
 * 路由的纯函数断言。
 *
 * 来源：`crates/forge-client/src/ui/mod.rs` 里 `page_time_format_boundaries` 的
 * parseSegments 两条 + `page_job_query_compat_and_deselect_invariant` 的场景。
 * 期望值一字未改。
 */
describe('parseSegments', () => {
  it('%2F 保持单段（先 split 后 decode——含斜杠项目名的保证）', () => {
    expect(parseSegments('/acme-app%2F%E5%AD%90%E7%9B%AE%E5%BD%95/job_x')).toEqual(['acme-app/子目录', 'job_x'])
  })

  it('未知项目占位段', () => {
    expect(parseSegments('/-/sess_1')).toEqual(['-', 'sess_1'])
  })

  it('根路径 → 空数组', () => {
    expect(parseSegments('/')).toEqual([])
  })
})

describe('parseRoute', () => {
  it('全部项目 / 项目列表 / 单条', () => {
    expect(parseRoute('/')).toEqual({ project: null, job: null })
    expect(parseRoute('/demo')).toEqual({ project: 'demo', job: null })
    expect(parseRoute('/demo/job_x')).toEqual({ project: 'demo', job: 'job_x' })
  })

  it('占位段映射回「未知项目」文案', () => {
    expect(parseRoute('/-/sess_1')).toEqual({ project: UNKNOWN_PROJECT_LABEL, job: 'sess_1' })
  })

  it('未匹配深链是"选不中"而不是崩溃（fallback 会把它送进来，前端必须能接住）', () => {
    expect(parseRoute('/a/b/c/d')).toEqual({ project: 'a', job: 'b' })
  })
})

describe('projectSeg', () => {
  it('未知项目用占位段（空段会被 URL 规范化掉）', () => {
    expect(projectSeg(UNKNOWN_PROJECT_LABEL)).toBe('-')
    expect(projectSeg('acme-app/子目录')).toBe('acme-app%2F%E5%AD%90%E7%9B%AE%E5%BD%95')
  })
})

describe('jobUrl', () => {
  const jobs = [
    { id: 'job_a', project: 'demo' },
    { id: 'job_no_project', project: null },
    { id: 'sess_1', project: null, pending: true },
  ]

  it('正常项目 → /<project>/<jobId>（两段都编码）', () => {
    expect(jobUrl(jobs, 'job_a')).toBe('/demo/job_a')
  })

  it('查到但没有项目名 → -/ 占位', () => {
    expect(jobUrl(jobs, 'job_no_project')).toBe('/-/job_no_project')
  })

  it('🔴 查不到（jobs 还没加载）→ null，**不是**占位 URL', () => {
    // 这条是行为差异的分界线：返回占位 URL 会让 `-/` 被写进地址栏并被复制走，
    // 之后永久像一条无项目的失败记录；返回 null 则"不改 URL，等 refreshJobs 自愈"。
    expect(jobUrl(jobs, 'job_unknown')).toBeNull()
  })

  it('含斜杠项目名编码成单段', () => {
    expect(jobUrl([{ id: 'j', project: 'a/b' }], 'j')).toBe('/a%2Fb/j')
  })
})
