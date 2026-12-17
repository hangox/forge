import { describe, expect, it } from 'vitest'
import { activeSyncProgress, lastOfKind, networkPathSummary, syncProgressSummary, timelineRows } from './network'
import type { Envelope } from './types'

/**
 * 概览时间线的投影逻辑。
 *
 * 从 `OverviewPane` 里抽成纯函数之后才可测——旧实现混在 DOM 拼接里，
 * 一条断言都挂不上（这也是当初 `renderOverview` 只能靠 playwright 探针间接看的原因）。
 */
function env(event: Record<string, unknown>, over: Partial<Envelope> = {}): Envelope {
  return { localSeq: 0, recvAtMs: 1700000000000, invocationId: 's', event: event as Envelope['event'], ...over }
}

describe('timelineRows', () => {
  it('每类事件一条，文案含关键字段', () => {
    const rows = timelineRows([
      env({ event: 'job_submitted', workspaceQueuePosition: 3 }),
      env({ event: 'queue', runnerQueuePosition: 1 }),
      env({ event: 'runner_allocated', runnerName: 'runner-linux-1' }),
      env({ event: 'status', jobStatus: 'running' }),
      env({ event: 'status', jobStatus: 'failed', errorCode: 'BUILD_FAILED' }),
      env({ event: 'execution_stats', imageBuilt: true, durationMs: 12300 }),
      env({ event: 'warning', code: 'W1', message: 'slow' }),
      env({ event: 'error', stage: 'exec', code: 'E9', message: 'boom' }),
      env({ event: 'completed', jobStatus: 'failed', exitCode: 1 }),
    ])
    const phases = rows.map((r) => r.phase)
    expect(phases).toEqual([
      '提交',
      '排队',
      '分配 runner',
      '状态 → running',
      '状态 → failed',
      '执行统计',
      '⚠ 警告',
      '✕ 错误',
      '完成',
    ])
    expect(rows[0].extra).toBe('队列位次 3')
    expect(rows[1].extra).toBe('runner 位次 1')
    expect(rows[4].extra).toContain('BUILD_FAILED')
    expect(rows[5].extra).toBe('镜像构建 是 · 12.3s')
    expect(rows[7].extra).toBe('exec/E9: boom')
    expect(rows[8].extra).toBe('failed · exit 1')
  })

  it('🔴 重复的同类事件**都进时间线**（最后一条胜出是"状态 pill"的规则，不是时间线的）', () => {
    const rows = timelineRows([
      env({ event: 'status', jobStatus: 'queued' }, { localSeq: 0 }),
      env({ event: 'status', jobStatus: 'running' }, { localSeq: 1 }),
      env({ event: 'status', jobStatus: 'succeeded' }, { localSeq: 2 }),
    ])
    expect(rows.length).toBe(3)
  })

  it('不认识的事件类型不进时间线（不发明状态）', () => {
    expect(timelineRows([env({ event: 'log' }), env({ event: 'whatever' })])).toEqual([])
  })

  it('缺字段得体降级，不抛', () => {
    const rows = timelineRows([env({ event: 'job_submitted' }), env({ event: 'sync_completed' })])
    expect(rows[0].extra).toBe('队列位次 -')
    expect(rows[1].extra).toContain('-')
  })
})

describe('lastOfKind（状态 pill 的口径）', () => {
  it('取**最后一条**同类事件', () => {
    const envs = [
      env({ event: 'status', jobStatus: 'queued' }),
      env({ event: 'status', jobStatus: 'succeeded' }),
      env({ event: 'completed', jobStatus: 'succeeded' }),
    ]
    expect(lastOfKind(envs, 'status')?.jobStatus).toBe('succeeded')
  })
  it('没有该类事件 → null', () => {
    expect(lastOfKind([], 'status')).toBeNull()
    expect(lastOfKind([env({ event: 'log' })], 'status')).toBeNull()
  })
})

describe('networkPathSummary', () => {
  it('selectedHistory 末条最能说明"实际用的"路径', () => {
    const s = networkPathSummary({
      transportKind: 'iroh',
      selectedHistory: [{ path: { relayUrl: null } }, { path: { relayUrl: 'https://relay.example' } }],
      selectedChangeCount: 2,
    })
    expect(s).toContain('relay https://relay.example')
    expect(s).toContain('期间切换过 2 次路径')
  })

  it('没有 history 时退回 finalPaths 里 selected 的那条', () => {
    const s = networkPathSummary({
      transportKind: 'iroh',
      finalPaths: [{ selected: false, relayUrl: 'https://a' }, { selected: true, relayUrl: 'https://b' }],
    })
    expect(s).toContain('relay https://b')
  })

  it('http / 直连降级文案', () => {
    expect(networkPathSummary({ transportKind: 'http' })).toContain('HTTP')
    expect(networkPathSummary({ transportKind: 'iroh' })).toContain('直连/自动选路')
  })

  it('漏事件与截断标记', () => {
    const s = networkPathSummary({ transportKind: 'iroh', missedEventCount: 3, truncated: true })
    expect(s).toContain('漏 3 个路径事件')
    expect(s).toContain('路径历史已截断')
  })
})

describe('activeSyncProgress（同步面板的数据源）', () => {
  it('最后一个 sync_progress 胜出', () => {
    const p = activeSyncProgress([
      env({ event: 'sync_progress', phase: 'preparing' }),
      env({ event: 'sync_progress', phase: 'transferring', bytesSent: 10, bytesTotal: 100 }),
    ])
    expect(p?.phase).toBe('transferring')
    expect(p?.bytesSent).toBe(10)
  })

  it('非终态 status（running 等）不会收起面板', () => {
    const p = activeSyncProgress([
      env({ event: 'sync_progress', phase: 'transferring' }),
      env({ event: 'status', jobStatus: 'running' }),
    ])
    expect(p?.phase).toBe('transferring')
  })

  it('🔴 终态事件**逐类**都收起面板（含 `uncertain` 的两种形态），且收起后迟到的 sync_progress 不会把它重新打开', () => {
    const terminals = [
      { event: 'status', jobStatus: 'succeeded' },
      { event: 'status', jobStatus: 'failed' },
      { event: 'status', jobStatus: 'expired' },
      { event: 'status', jobStatus: 'canceled' },
      // 🔴 `uncertain` 必须**两种形态都在表里**——少一条这张枚举表就退回了旧的 4 值集合
      //   （`TERMINAL` 不含 `uncertain`；收起条件用的是 5 值的 `CONCLUDED_STATUSES`）：
      //   ① `status` 事件带 `jobStatus: "uncertain"`；
      //   ② 独立的 `uncertain` 事件（runner 失联，观察就地结束）。
      // 两者都表示「观察已有结论」，与 completed / error 一样必须收起面板：
      // 不收的后果是面板一直挂着一帧已经结束的传输，还会逐秒涨 elapsed（2026-10-08 复核实测）。
      // ⚠️ 别把这两条当冗余删掉——删了不会红，只是这条洞重新静默（见 Rust 侧 `membership()`：
      //    `JobStatus::Uncertain` 映射成 "terminal" 同样收起，两侧靠这条保持一致）。
      { event: 'status', jobStatus: 'uncertain' },
      { event: 'uncertain' },
      { event: 'sync_completed' },
      { event: 'completed' },
      { event: 'error' },
    ]
    for (const term of terminals) {
      const p = activeSyncProgress([
        env({ event: 'sync_progress', phase: 'transferring' }),
        env(term),
        env({ event: 'sync_progress', phase: 'transferring' }),
      ])
      expect(p, `${JSON.stringify(term)} 之后面板仍显示着`).toBeNull()
    }
  })

  it('🔴 seenAt 取**调用方传入的当前时刻**，不是信封的 recvAtMs（回放时两者差出一整段构建时长）', () => {
    const p = activeSyncProgress([env({ event: 'sync_progress' }, { recvAtMs: 1700000000123 })], 1799999999999)
    expect(p?.seenAt).toBe(1799999999999)
    // 信封自身的 recvAtMs **不进**派生结果：elapsed 的基准只允许有一个（seenAt）。
    expect(p?.recvAtMs).toBeUndefined()
  })
})

describe('syncProgressSummary（时间线里那条摘要）', () => {
  it('transferring：给百分比与已发/总量', () => {
    expect(syncProgressSummary({ phase: 'transferring', bytesSent: 512, bytesTotal: 1024 })).toBe('传输 · 50% · 512B / 1.0KB')
  })

  it('preparing：总量还不知道，不给百分比', () => {
    const s = syncProgressSummary({ phase: 'preparing' })
    expect(s).toContain('扫描/打包')
    expect(s).toContain('准备中')
    expect(s).not.toContain('%')
  })

  it('applying：文案是「等待 runner 落盘」', () => {
    expect(syncProgressSummary({ phase: 'applying', bytesSent: 100, bytesTotal: 100 })).toContain('等待 runner 落盘')
  })

  it('ETA 有才显示；缺字段得体降级不抛', () => {
    expect(syncProgressSummary({ phase: 'transferring', bytesSent: 1, bytesTotal: 10 })).not.toContain('ETA')
    expect(syncProgressSummary({ phase: 'transferring', bytesSent: 1, bytesTotal: 10, etaMs: 65000 })).toContain('ETA 1 分 5 秒')
    // 全空：不抛，且给的是「0B / 0B + 准备中」而不是 `NaN`/`undefined`（`Number(x || 0)`）。
    expect(syncProgressSummary({})).toBe('传输 · 准备中 · 0B / 0B')
  })
})

describe('timelineRows 的同步进度行（就地更新 + 终态删行）', () => {
  it('🔴 多条 sync_progress 只占**一行**，内容是最后一条（逐条入表会把时间线冲掉）', () => {
    const rows = timelineRows([
      env({ event: 'sync_progress', phase: 'preparing' }, { localSeq: 0 }),
      env({ event: 'sync_progress', phase: 'transferring', bytesSent: 1, bytesTotal: 2 }, { localSeq: 1 }),
      env({ event: 'sync_progress', phase: 'transferring', bytesSent: 2, bytesTotal: 2 }, { localSeq: 2 }),
    ])
    expect(rows.length).toBe(1)
    expect(rows[0].phase).toBe('同步进度')
    expect(rows[0].extra).toContain('100%')
  })

  it('占的是**首次出现的位置**（不是排到末尾）', () => {
    const rows = timelineRows([
      env({ event: 'job_submitted', workspaceQueuePosition: 1 }),
      env({ event: 'sync_progress', phase: 'preparing' }),
      env({ event: 'status', jobStatus: 'running' }),
    ])
    expect(rows.map((r) => r.phase)).toEqual(['提交', '同步进度', '状态 → running'])
  })

  it('🔴 sync_completed：删掉进行中那行，换成「同步完成」', () => {
    const rows = timelineRows([
      env({ event: 'sync_progress', phase: 'transferring' }),
      env({ event: 'sync_completed', mode: 'delta', files: 12, bytes: 2048, durationMs: 1000, throughputBytesPerSecond: 2048 }),
    ])
    expect(rows.map((r) => r.phase)).toEqual(['同步完成'])
  })

  it('🔴 终态 status 同样删掉同步行（提交失败/被取消的 job 永远等不到 sync_completed）', () => {
    const rows = timelineRows([
      env({ event: 'sync_progress', phase: 'transferring' }),
      env({ event: 'status', jobStatus: 'failed', errorCode: 'X' }),
    ])
    expect(rows.map((r) => r.phase)).toEqual(['状态 → failed'])
  })

  it('终态之后迟到的 sync_progress 不再入表', () => {
    const rows = timelineRows([
      env({ event: 'status', jobStatus: 'succeeded' }, { localSeq: 0 }),
      env({ event: 'sync_progress', phase: 'transferring' }, { localSeq: 1 }),
    ])
    expect(rows.map((r) => r.phase)).toEqual(['状态 → succeeded'])
  })
})
