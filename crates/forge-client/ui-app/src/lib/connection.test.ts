import { describe, expect, it } from 'vitest'
import { connBadge } from './connection'

/**
 * 页头连接状态徽标的**四种文案**（设计稿原文）。
 *
 * 🔴 为什么值得单测：这四种状态在界面上都是"一行小字"，写反了完全看不出来——
 * 比如断连时仍说「SSE 已连接」、或把"空库"说成"最后一条事件 —"。
 * 而它们各自的**判据**（连不连得上 / 有没有记录 / 有没有在跑）来自三个不同的地方，
 * 优先级排错就会出现"断连了但显示在线"这种最误导的组合。
 */
const now = new Date(2026, 8, 12, 14, 31, 23).getTime()

describe('connBadge：四种状态', () => {
  it('🔴 断连优先：显示「离线 · 数据截至 <时刻>」、warn 点、**不脉冲**', () => {
    // 这一格最要紧：`active > 0` 与 `empty` 都可能同时成立，而"连不上"是更该说的那件事。
    const v = connBadge({ offline: true, empty: true, active: 3, lastEventAtMs: now - 60_000, nowMs: now })
    expect(v.label.startsWith('离线 · 数据截至 ')).toBe(true)
    expect(v.label).toContain('14:30')
    expect(v.dotClass).toContain('bg-warn')
    expect(v.dotClass, '断连时那个点不该脉冲（脉冲会被读成"还在动"）').not.toContain('animate-pulse')
  })

  it('空库：说「SSE 已连接 · 等待第一条记录」', () => {
    const v = connBadge({ offline: false, empty: true, active: 0, lastEventAtMs: 0, nowMs: now })
    expect(v.label).toBe('SSE 已连接 · 等待第一条记录')
  })

  it('有进行中的构建：说「SSE 已连接 · 最后事件 刚刚」、ok 点、脉冲', () => {
    const v = connBadge({ offline: false, empty: false, active: 2, lastEventAtMs: now - 3000, nowMs: now })
    expect(v.label).toBe('SSE 已连接 · 最后事件 刚刚')
    expect(v.dotClass).toContain('bg-ok')
    expect(v.dotClass).toContain('animate-pulse')
  })

  it('空闲：说「最后一条事件 N 分钟前」', () => {
    const v = connBadge({ offline: false, empty: false, active: 0, lastEventAtMs: now - 180_000, nowMs: now })
    expect(v.label).toBe('最后一条事件 3 分钟前')
    expect(v.dotClass).toBe('bg-muted-foreground')
  })

  it('🔴 有记录但那条老 meta 里没有时刻 ⇒ 说「—」，**不许编一个时间**', () => {
    // 没有这一支的话 `nowMs - 0` 会算出「55 年 8 个月前」，看起来像个真读数。
    const v = connBadge({ offline: false, empty: false, active: 0, lastEventAtMs: 0, nowMs: now })
    expect(v.label).toBe('最后一条事件 —')
  })
})
