import { describe, expect, it } from 'vitest'
import {
  domIndexUnderFilter,
  initialLogOffset,
  isTerminalStatus,
  jumpToBottomLabel,
  logCountLabel,
  logEmptyText,
  logTailOnlyInfo,
  matchLogLine,
  LOG_TAIL_BYTES,
} from './log-view'

/**
 * 日志查看器上的判据型小函数。
 *
 * ⚠️ 这里**不测** `lib/viewport.ts` 的 `logTruncationInfo`（两层截断），那个在
 * `viewport.test.ts` 里；本文件的 `logTailOnlyInfo` 是**第三件事**（页面只拉了尾部），
 * 两者同时成立时界面要**同时**显示两条，不能合并。
 */

describe('logEmptyText：四种空态不能混', () => {
  const base = { lineCount: 0, filter: '', matched: 0, status: 'queued', detailLoaded: true }

  it('详情还没到 ⇒ 加载中…', () => {
    expect(logEmptyText({ ...base, detailLoaded: false })).toBe('加载中…')
  })

  it('排队/同步/构建中（非终态）⇒ 那句"无需刷新"的说明', () => {
    expect(logEmptyText({ ...base, status: 'queued' })).toBe('还在排队，runner 开始跑之后日志会自动接上——无需刷新')
    expect(logEmptyText({ ...base, status: 'syncing' })).toBe('还在排队，runner 开始跑之后日志会自动接上——无需刷新')
    expect(logEmptyText({ ...base, status: 'running' })).toBe('还在排队，runner 开始跑之后日志会自动接上——无需刷新')
    expect(logEmptyText({ ...base, status: null })).toBe('还在排队，runner 开始跑之后日志会自动接上——无需刷新')
  })

  it('已终态且 0 行 ⇒ 「这次构建没有产生日志」', () => {
    for (const status of ['succeeded', 'failed', 'expired', 'canceled', 'uncertain']) {
      expect(logEmptyText({ ...base, status }), status).toBe('这次构建没有产生日志')
    }
  })

  it('过滤无命中 ⇒ 「没有匹配过滤条件的日志行」（即使有日志行）', () => {
    expect(logEmptyText({ lineCount: 500, filter: 'zzz', matched: 0, status: 'succeeded', detailLoaded: true })).toBe(
      '没有匹配过滤条件的日志行',
    )
  })

  it('有日志行且没过滤 ⇒ 不显示空态', () => {
    expect(logEmptyText({ ...base, lineCount: 42, matched: 42, status: 'running' })).toBeNull()
  })

  it('⚠️ 终态判定含 uncertain（runner 失联），但不许把「还在排队」说成终态', () => {
    expect(isTerminalStatus('uncertain')).toBe(true)
    expect(isTerminalStatus('running')).toBe(false)
    expect(isTerminalStatus(null)).toBe(false)
  })
})

describe('logTailOnlyInfo：与「文件被截断」是两件事', () => {
  it('日志没超过一个尾部窗口 ⇒ 不给提示（而不是给个 0 字节的提示）', () => {
    expect(logTailOnlyInfo(0)).toBeNull()
    expect(logTailOnlyInfo(1024)).toBeNull()
    expect(logTailOnlyInfo(LOG_TAIL_BYTES)).toBeNull()
    expect(logTailOnlyInfo(LOG_TAIL_BYTES + 1)).not.toBeNull()
  })

  it('超过一个窗口 ⇒ 明说"前面有多少没加载"，并指向本机完整日志', () => {
    const s = logTailOnlyInfo(LOG_TAIL_BYTES * 3)!
    expect(s).toContain('页面只加载了日志的尾部')
    // 形态由 fmtBytes 决定（64 走小数位、≥100 取整），这里逐字钉住，避免"数字对不上"被当成文案问题。
    expect(s).toContain('64.0KB') // 加载到的（尾部一个窗口）
    expect(s).toContain('128KB') // 没加载的（前面两个窗口）
    expect(s).toContain('build.log')
  })

  it('initialLogOffset 与提示用的是同一个常数（唯一的定义处）', () => {
    expect(initialLogOffset(LOG_TAIL_BYTES * 2)).toBe(LOG_TAIL_BYTES)
    expect(initialLogOffset(10)).toBe(0)
    expect(initialLogOffset(Number.NaN)).toBe(0)
  })
})

describe('行数标签与跳转文案', () => {
  it('过滤时显示 `显示 X/Y 行`，不过滤时显示 `N 行`（E2E 断言依赖这个形状）', () => {
    expect(logCountLabel(7, 120, 'error')).toBe('显示 7/120 行')
    expect(logCountLabel(120, 120, '')).toBe('120 行')
  })

  it('跳到底部胶囊的文案带累计新增行数', () => {
    expect(jumpToBottomLabel(1)).toBe('跳到底部 · 新增 1 行')
    expect(jumpToBottomLabel(37)).toBe('跳到底部 · 新增 37 行')
  })
})

describe('matchLogLine / domIndexUnderFilter（过滤时的下标换算）', () => {
  const lines = ['alpha', 'ERROR: one', 'beta', 'error: two', 'gamma']

  it('大小写不敏感子串；空过滤词命中一切', () => {
    expect(matchLogLine('ERROR: one', 'error')).toBe(true)
    expect(matchLogLine('error: two', 'ERROR')).toBe(true)
    expect(matchLogLine('gamma', 'error')).toBe(false)
    expect(matchLogLine('anything', '')).toBe(true)
  })

  it('没开过滤 ⇒ 就是原下标', () => {
    expect(domIndexUnderFilter(lines, 3, '')).toBe(3)
  })

  it('开了过滤 ⇒ 是"第几个命中的"，不是原下标', () => {
    // 命中的是下标 1 与 3；下标 3 在 DOM 里是第 2 个（0 起算 = 1）。
    expect(domIndexUnderFilter(lines, 1, 'error')).toBe(0)
    expect(domIndexUnderFilter(lines, 3, 'error')).toBe(1)
  })

  it('该行自己没命中过滤词 ⇒ null（调用方要提示"被过滤挡住"，不能送到错行）', () => {
    expect(domIndexUnderFilter(lines, 0, 'error')).toBeNull()
    expect(domIndexUnderFilter(lines, 2, 'error')).toBeNull()
  })

  it('下标越界 ⇒ null', () => {
    expect(domIndexUnderFilter(lines, 99, '')).toBeNull()
  })
})
