import { describe, expect, it } from 'vitest'
import { durCompareText, folderCohort } from './dur-compare'

/**
 * C3 `durCompare`（设计稿 v2 `:332`/`:621`）。
 *
 * 判据挑的是**"什么时候不显示"**——这条文案最容易错的方式是**不该显示时硬显示**
 * （拿不到数就编一个、或样本只有一条时煞有介事地说"比平均快 0 秒"）。
 */

const base = { status: 'succeeded', durationMs: 100_000, folderAvgMs: 160_000, folderAvgSamples: 5, live: false }

describe('durCompareText', () => {
  it('成功且比目录平均快 ⇒ 「比该目录平均快 X」', () => {
    expect(durCompareText(base)).toBe('比该目录平均快 1 分 0 秒')
  })

  it('成功但比平均慢 ⇒ 「比该目录平均慢 X」（方向不能写反）', () => {
    expect(durCompareText({ ...base, durationMs: 220_000 })).toBe('比该目录平均慢 1 分 0 秒')
  })

  it('进行中 ⇒ 只报目录平均（还没有结果可比）', () => {
    expect(durCompareText({ ...base, status: 'running', live: true, durationMs: null })).toBe('该目录平均 2 分 40 秒')
  })

  it('🔴 样本 < 2 ⇒ 不显示（那时"平均"就是它自己，"快 0 秒"是句废话）', () => {
    expect(durCompareText({ ...base, folderAvgSamples: 1 })).toBeNull()
    expect(durCompareText({ ...base, folderAvgSamples: 0 })).toBeNull()
    // 进行中那档同样要挡住
    expect(durCompareText({ ...base, live: true, folderAvgSamples: 1 })).toBeNull()
  })

  it('🔴 拿不到平均 / 拿不到耗时 ⇒ 不显示（不编）', () => {
    expect(durCompareText({ ...base, folderAvgMs: null })).toBeNull()
    expect(durCompareText({ ...base, durationMs: null })).toBeNull()
    expect(durCompareText({ ...base, live: true, folderAvgMs: null })).toBeNull()
  })

  it('非成功终态（失败/取消/过期）⇒ 不显示（设计稿给的是空串）', () => {
    for (const st of ['failed', 'canceled', 'expired', 'uncertain']) {
      expect(durCompareText({ ...base, status: st })).toBeNull()
    }
  })

  it('🔴 差不足 1 秒 ⇒ 不显示（设计稿只有"快/慢"两档，"几乎一样"没有文案）', () => {
    // 差 400ms：按毫秒判方向会渲染成「比该目录平均快 0 秒」
    expect(durCompareText({ ...base, durationMs: 159_600 })).toBeNull()
    // 差 1 秒 ⇒ 显示
    expect(durCompareText({ ...base, durationMs: 159_000 })).toBe('比该目录平均快 1.0s')
  })
})

describe('folderCohort · 平均数的样本口径', () => {
  const jobs = [
    { id: 'j1', cwd: '/ws/acme-app/A1_1' },
    { id: 'j2', cwd: '/ws/godot/A1_1' },   // 同名不同路径
    { id: 'j3', cwd: '/ws/acme-app/A1_1' },
    { id: 'j4', cwd: '/ws/acme-app/A1_2' },
  ]

  it('PC 的键是完整 cwd ⇒ 同名不同路径**不合并**（与侧栏那张卡的桶键同源）', () => {
    const cohort = folderCohort(jobs, jobs[0], (j) => j.cwd)
    expect(cohort.map((j) => j.id)).toEqual(['j1', 'j3'])
  })

  it('🔴 目标自己不在列表里 ⇒ 空数组（不是"它自己一个"）', () => {
    // 提交阶段就失败的记录、以及 `jobs` 还没刷新到的窗口，都会走到这里。
    expect(folderCohort(jobs, { id: 'x', cwd: '/ws/acme-app/A1_9' }, (j) => j.cwd)).toEqual([])
  })

  it('cwd 为空 ⇒ 空数组（不把"没有目录的"当成一个共用目录）', () => {
    const miss = [{ id: 'a', cwd: '' }, { id: 'b', cwd: '/' }]
    expect(folderCohort(miss, { id: 'c', cwd: '' }, (j) => j.cwd)).toEqual([])
  })
})
