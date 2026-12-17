import { describe, expect, it } from 'vitest'
import { LogBuffer } from './log-buffer'
import { ansiStats } from './ansi'

/**
 * 日志攒批/裁剪的判据。
 *
 * 来源：`crates/forge-client/src/ui/mod.rs` 的 `page_line_handler_only_enqueues_and_schedules`
 * ——那条测试原本断言「行处理器只入队 + 排程，不直接调用 ansiToHtml / 不碰 DOM」。
 * 抽成 `LogBuffer` 之后，被断言的性质**变强了**：不再是"源码里没出现 ansiToHtml"，
 * 而是"一次 flush 只解析新增行"（F 判据），后者才是当初那条断言真正想守的东西
 * （旧实现在 N 行突发时解析了 N×N 次，把主线程卡死 >90s）。
 */
describe('LogBuffer', () => {
  it('入队不解析：解析只发生在 flush（行处理器只入队 + 排程）', () => {
    const b = new LogBuffer()
    const before = ansiStats.calls
    for (let i = 0; i < 1000; i++) b.enqueue(`LINE ${i}`)
    expect(ansiStats.calls - before).toBe(0)
    expect(b.hasPending()).toBe(true)
    expect(b.lines.length).toBe(0)
  })

  it('🔴 一帧只解析新增行：1000 行只增加 1000 次解析，不是 O(n²)', () => {
    const b = new LogBuffer()
    const before = ansiStats.calls
    for (let i = 0; i < 1000; i++) b.enqueue(`LINE ${i} \x1b[31mred\x1b[0m`)
    // 旧实现是「每收一行 join 全量 + 全量重解析」：1000 行 = 500,500 次解析。
    const flushed = b.flush()
    expect(flushed?.rendered.length).toBe(1000)
    expect(ansiStats.calls - before).toBe(1000)
    // 第二次 flush 没有新行 ⇒ 一次解析都不该发生（返回 null 而不是空数组：
    // "没有新行"和"有新行但内容为空"必须能区分，否则消费方会多做一次整体重绘）。
    const before2 = ansiStats.calls
    expect(b.flush()).toBeNull()
    expect(ansiStats.calls - before2).toBe(0)
  })

  it('enqueue 只在"本批第一行"时要求排程（避免每行都排一个 timer）', () => {
    const b = new LogBuffer()
    expect(b.enqueue('a')).toBe(true)
    expect(b.enqueue('b')).toBe(false)
    expect(b.enqueue('c')).toBe(false)
    b.flush()
    expect(b.enqueue('d')).toBe(true)
  })

  it('5000 行上限 + 裁剪时 trimSeq 递增（消费方靠它放弃已记住的下标）', () => {
    const b = new LogBuffer(5000)
    for (let i = 0; i < 5000; i++) b.enqueue(`L${i}`)
    expect(b.flush()?.trimmed).toBe(false)
    expect(b.trimSeq).toBe(0)
    expect(b.bufferTruncated).toBe(false)
    for (let i = 5000; i < 5003; i++) b.enqueue(`L${i}`)
    const r = b.flush()
    expect(r?.trimmed).toBe(true)
    expect(b.lines.length).toBe(5000)
    expect(b.rendered.length).toBe(5000)
    expect(b.trimSeq).toBe(1)
    expect(b.bufferTruncated).toBe(true)
    // 裁掉的是最旧的三行。
    expect(b.lines[0]).toBe('L3')
    expect(b.lines[b.lines.length - 1]).toBe('L5002')
  })

  it('🔴 原始行与渲染结果逐项对齐（过滤靠 lines 匹配、重绘靠 rendered）', () => {
    const b = new LogBuffer()
    b.enqueue('plain')
    b.enqueue('\x1b[32mgreen\x1b[0m')
    b.flush()
    expect(b.lines).toEqual(['plain', '\x1b[32mgreen\x1b[0m'])
    expect(b.rendered.length).toBe(b.lines.length)
    // 渲染结果是 HTML（颜色被转成 span），原始行保持原样（跨帧 SGR 状态靠原始行推进）。
    expect(b.rendered[1]).toContain('<span')
    expect(b.lines[1]).toContain('\x1b[32m')
  })

  it('reset 清空一切，含跨帧 SGR 状态（跨 job 的颜色延续是错的）', () => {
    const b = new LogBuffer()
    b.enqueue('\x1b[31mred')
    b.flush()
    b.reset()
    expect(b.lines).toEqual([])
    expect(b.rendered).toEqual([])
    expect(b.trimSeq).toBe(0)
    expect(b.bufferTruncated).toBe(false)
    expect(b.hasPending()).toBe(false)
    // reset 之后再喂一行不带颜色的：不该被上一行的红色污染。
    b.enqueue('plain')
    const r = b.flush()
    expect(r?.rendered[0]).toBe('plain')
  })
})
