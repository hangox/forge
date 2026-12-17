import { describe, expect, it } from 'vitest'
import { hiddenCount, isHiddenJob } from './hidden'
import type { Prefs } from '@/lib/api'
import { UNKNOWN_CWD_LABEL, UNKNOWN_PROJECT_LABEL } from '@/lib/route'
import type { Job } from '@/lib/types'

/**
 * 「管理构建历史」的两条口径（隐藏判据 + 计数）。
 *
 * 🔴 这个文件存在的理由就是**同一份判据两个消费者**（PC 的 `Sidebar` 与移动端
 * `useMobileModel`）：判错一条，现象是"电脑上隐藏了、手机上照样显示"，而两边各自看都正常。
 */

const prefs = (over: Partial<Prefs> = {}): Prefs => ({ hiddenProjects: [], hiddenCwds: [], ...over })

const job = (over: Partial<Job> = {}): Job =>
  ({ id: 'job_1', project: 'alpha', cwd: '/ws/A1_1', command: [], status: 'succeeded', startedAt: 1, ...over }) as Job

describe('isHiddenJob', () => {
  it('项目命中 ⇒ 该项目下所有目录都算隐藏（设计稿 §9.1）', () => {
    expect(isHiddenJob(job(), prefs({ hiddenProjects: ['alpha'] }))).toBe(true)
    // 同一个项目、另一个目录——**也要**为真，否则只验了"目录命中"那一半。
    expect(isHiddenJob(job({ cwd: '/ws/OTHER' }), prefs({ hiddenProjects: ['alpha'] }))).toBe(true)
  })

  it('所在目录命中 ⇒ 隐藏（与项目无关）', () => {
    expect(isHiddenJob(job(), prefs({ hiddenCwds: ['/ws/A1_1'] }))).toBe(true)
  })

  it('两条都不命中 ⇒ 不隐藏', () => {
    expect(isHiddenJob(job(), prefs({ hiddenProjects: ['beta'], hiddenCwds: ['/ws/B'] }))).toBe(false)
    // 正对照：名字"像"但不能算命中——`startsWith`/`includes` 那类模糊匹配的实现过不了这条。
    expect(isHiddenJob(job({ project: 'alpha2' }), prefs({ hiddenProjects: ['alpha'] }))).toBe(false)
    expect(isHiddenJob(job({ cwd: '/ws/A1_1/sub' }), prefs({ hiddenCwds: ['/ws/A1_1'] }))).toBe(false)
  })

  it('🔴 键的归一化与分组同一份（缺 project/cwd 时按 `UNKNOWN_*_LABEL` 比对）', () => {
    // 空 project 的记录在列表里被归进「（未知项目）」组，隐藏那个组必须让它也消失
    // ——否则会出现"『未知项目』这一组被隐藏了，但里面那条还在"。
    expect(isHiddenJob(job({ project: '' }), prefs({ hiddenProjects: [UNKNOWN_PROJECT_LABEL] }))).toBe(true)
    expect(isHiddenJob(job({ cwd: '' }), prefs({ hiddenCwds: [UNKNOWN_CWD_LABEL] }))).toBe(true)
  })
})

describe('hiddenCount', () => {
  it('项目 + 目录**相加**（与 PC 底栏「已隐藏 N」同一个数）', () => {
    expect(hiddenCount(prefs({ hiddenProjects: ['a', 'b'], hiddenCwds: ['/x'] }))).toBe(3)
  })

  it('空名单 ⇒ 0（不是 undefined / NaN）', () => {
    expect(hiddenCount(prefs())).toBe(0)
  })
})
