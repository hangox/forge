import { ansiToHtml, newSgrState, type SgrState } from './ansi'

/**
 * 日志环形缓冲 + 攒批解析——**从 useJobLog 里抽出来的纯逻辑**，为的是能被单测钉住。
 *
 * 旧页面这套逻辑混在 DOM 代码里，只能靠 playwright 探针间接观察；抽出来之后
 * 「一帧只解析新增行」「裁剪后 trimSeq 递增」这类判据可以直接断言。
 *
 * 两个不变量：
 * ① **一帧只解析新增行**：`flush()` 的返回数组长度 = 本次新增行数，不是全量行数。
 *    旧实现是「每收一行 join 全量 + 全量 ANSI 解析」，O(n²)，1800 行把页面卡死 >90s。
 * ② **裁剪必须让 trimSeq 递增**：消费方靠它判断"之前记住的数组下标全废了"。
 *    少了这一位，裁剪之后增量 append 会从错误位移继续——内容看起来"对了但少一段"，
 *    且不报任何错。
 */
export class LogBuffer {
  /** 原始日志行（与 `rendered` 逐项对齐）。 */
  readonly lines: string[] = []
  /** ANSI 解析后的 HTML。 */
  readonly rendered: string[] = []
  /** 每次裁剪递增。 */
  trimSeq = 0
  /** 是否发生过裁剪（超过 maxLines）。 */
  bufferTruncated = false
  /**
   * 发生过多少次**非空** flush（= 渲了多少帧），以及最后一帧解析了多少行。
   *
   * 🔴 这两个数是 `?selftest=render` 那条判据（"解析次数必须 O(帧数)"）的**原始事实**：
   * 只有 `ansiToHtmlCalls` 一个数字时，"1000 行只解析了 255 次"这种半路截断的形态
   * 和"分批正确"在输出上分不开（§㊺：输出里必须有一段不经过判断逻辑的原始事实）。
   */
  flushCount = 0
  lastBatchSize = 0

  private pending: string[] = []
  private sgr: SgrState = newSgrState()
  private readonly maxLines: number

  constructor(maxLines = 5000) {
    this.maxLines = maxLines
  }

  /** 入队一行。返回 true 表示调用方需要安排一次 flush（本批的第一行）。 */
  enqueue(line: string): boolean {
    this.pending.push(line)
    return this.pending.length === 1
  }

  hasPending(): boolean {
    return this.pending.length > 0
  }

  /**
   * 把 pending 的行解析进缓冲。返回本次**新增**的渲染结果（没新行时返回 null）。
   */
  flush(): { rendered: string[]; trimmed: boolean } | null {
    if (!this.pending.length) return null
    const batch = this.pending
    this.pending = []
    const rendered: string[] = []
    // 🔴 ANSI 状态在**新增原始行**上顺序推进；跨帧携带（帧边界即状态边界是回归）。
    for (const line of batch) rendered.push(ansiToHtml(line, this.sgr))
    this.lines.push(...batch)
    this.rendered.push(...rendered)
    this.flushCount++
    this.lastBatchSize = batch.length
    let trimmed = false
    if (this.lines.length > this.maxLines) {
      const excess = this.lines.length - this.maxLines
      this.lines.splice(0, excess)
      this.rendered.splice(0, excess)
      this.bufferTruncated = true
      this.trimSeq++
      trimmed = true
    }
    return { rendered, trimmed }
  }

  /** 换 job 时重置（SGR 状态一并重置——跨 job 的颜色延续是错的）。 */
  reset(): void {
    this.lines.length = 0
    this.rendered.length = 0
    this.pending = []
    this.trimSeq = 0
    this.bufferTruncated = false
    this.flushCount = 0
    this.lastBatchSize = 0
    this.sgr = newSgrState()
  }
}
