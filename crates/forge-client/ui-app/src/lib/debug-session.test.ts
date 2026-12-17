import { describe, expect, it } from 'vitest'
import {
  commandResult,
  debugRows,
  formatCommandDuration,
  historyGap,
  humanRemain,
  mergeEvents,
  needsRefetch,
  parseCurrent,
  parseEvent,
  parseEventId,
  parseStatus,
  parseView,
  remainingMs,
  type DebugCommand,
  type DebugEvent,
  type DebugSessionSnapshot,
  type DebugSessionView,
} from './debug-session'

/**
 * 求助会话的前端模型（`docs/design/36` §9.3/§9.4）。
 *
 * 【这份测试要钉住什么】——都是"做错了但什么都不响"的那几类：
 * ① **字段名与 Rust 侧逐字一致**（`serde(rename_all = "camelCase")`）：写错一个键，
 *    那一格永远是 `undefined`，而界面只是"少显示一样东西"，没有任何东西报错。
 * ② **服务端比我们新时不吞事件**：认不出的 `kind` 要带出来（`unknown`），不是丢掉。
 * ③ **命令列表的唯一来源是快照**：被拒的命令**不发事件**，只按事件重建列表会让它整条消失。
 * ④ **`peerIp` 没有时是 `null`，不是 "未知"**。
 * ⑤ **认不出的 `id` 不能退回 `0:0`**（0 属于第一场会话，裁多了就是静默丢事件）。
 */

const SNAPSHOT: DebugSessionSnapshot = {
  sid: '7KQ2MZ',
  code: '7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB',
  phase: 'waiting',
  projectDir: '/w/proj',
  ttlSeconds: 3600,
  codeExpiresAtMs: 1_700_000_600_000,
  sessionExpiresAtMs: null,
  boundAtMs: null,
  peerIp: null,
  endReason: null,
  auditPath: '/h/.forge/debug-sessions/7KQ2MZ.jsonl',
  commands: [],
  seq: 3,
}

/** 服务端给的**原始 JSON**（键名逐字来自 `sessions.rs` 的 `#[serde(rename_all = "camelCase")]`）。 */
function rawView(over: Record<string, unknown> = {}, sessionOver: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    session: {
      sid: '7KQ2MZ',
      code: '7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB',
      phase: 'waiting',
      projectDir: '/w/proj',
      ttlSeconds: 3600,
      codeExpiresAtMs: 1_700_000_600_000,
      sessionExpiresAtMs: null,
      boundAtMs: null,
      peerIp: null,
      endReason: null,
      auditPath: '/h/.forge/debug-sessions/7KQ2MZ.jsonl',
      commands: [],
      seq: 3,
      ...sessionOver,
    },
    helpText: '【forge 远程求助】…\n',
    riskLines: ['知道这串码的人可以在本机以你的身份执行任意命令。', '只私聊发给你认识、并且正在帮你排查的同事。'],
    ttlText: '1 小时',
    endReasonText: null,
    ...over,
  }
}

const cmd = (over: Partial<DebugCommand> = {}): DebugCommand => ({
  seq: 5,
  connId: '00112233445566778899aabbccddeeff',
  command: 'df -h',
  startedAtMs: 1_700_000_000_000,
  exitCode: 0,
  durationMs: 200,
  timedOut: false,
  truncated: false,
  cancelled: false,
  rejected: null,
  ...over,
})

const view = (over: Partial<DebugSessionView> = {}): DebugSessionView => ({
  session: { ...SNAPSHOT },
  helpText: '【forge 远程求助】…\n',
  riskLines: ['a', 'b'],
  ttlText: '1 小时',
  endReasonText: null,
  ...over,
})

describe('求助会话：解析', () => {
  it('① 视图按服务端的 camelCase 字段名读出来', () => {
    const v = parseView(rawView({}, { peerIp: '10.1.2.3', phase: 'active', boundAtMs: 1_700_000_100_000, sessionExpiresAtMs: 1_700_003_700_000 }))
    expect(v).not.toBeNull()
    expect(v?.helpText).toContain('forge 远程求助')
    expect(v?.riskLines).toHaveLength(2)
    expect(v?.ttlText).toBe('1 小时')
    expect(v?.session.peerIp).toBe('10.1.2.3')
    expect(v?.session.boundAtMs).toBe(1_700_000_100_000)
    expect(v?.session.sessionExpiresAtMs).toBe(1_700_003_700_000)
    expect(v?.session.phase).toBe('active')

    // 🔴 **反向对照**：同一份内容换成 snake_case 必须读不出来（读成了说明键名口径错了）。
    // 这条是"字段名对不上时界面只是少一样东西"的唯一直线防线。
    const snake = parseView({
      session: { sid: '7KQ2MZ', code: 'x', seq: 1, peer_ip: '10.1.2.3' },
      help_text: 'y',
      risk_lines: ['a'],
      ttl_text: '1 小时',
    })
    expect(snake?.session.peerIp, 'snake_case 不该被认出来').toBeNull()
    expect(snake?.helpText, 'snake_case 不该被认出来').toBe('')
  })

  it('② 认不出的事件带出来（不是丢掉、也不是抛）', () => {
    const evt = parseEvent({ kind: 'somethingNewFromANewerManager', seq: 9, whatever: 1 })
    expect(evt).toEqual({ kind: 'unknown', seq: 9, raw: { kind: 'somethingNewFromANewerManager', seq: 9, whatever: 1 } })
    // 一条事件**也**必须能在列表里看见它（否则"有人在做我们看不懂的事"完全无声）
    const rows = debugRows(view(), [evt!])
    expect(rows).toHaveLength(1)
    expect(rows[0].kind).toBe('unknown')
    expect(rows[0].kind === 'unknown' && rows[0].kindName).toBe('somethingNewFromANewerManager')
    // 没有 seq 的事件读不出来（`seq` 是排序与去重的唯一键，缺了它就是一条无法定位的东西）
    expect(parseEvent({ kind: 'notice' })).toBeNull()
    expect(parseEvent('nope')).toBeNull()
  })

  it('④ 没有 peerIp 时是 null（界面据此不显示那一格），不是"未知"', () => {
    const v = parseView(rawView({}, { phase: 'active' }))
    expect(v?.session.peerIp).toBeNull()
  })

  it('⑤ `id` 认不出时返回 null，**不退回 `0:0`**', () => {
    expect(parseEventId('2:17')).toEqual({ generation: 2, seq: 17 })
    expect(parseEventId('0:0')).toEqual({ generation: 0, seq: 0 })
    for (const bad of [null, undefined, '', '17', ':', 'x:1', '1:y', '1:2:3', '-1:2', '1.5:2']) {
      expect(parseEventId(bad as string | null), `${String(bad)} 不该解析出任何序号`).toBeNull()
    }
  })

  it('`GET current` 的两种形态都认（没有会话时风险提示仍然在）', () => {
    const cur = parseCurrent({ ok: true, session: null, riskLines: ['第一句', '第二句'] })
    expect(cur).toEqual({ view: null, riskLines: ['第一句', '第二句'] })
    const withSession = parseCurrent(rawView())
    expect(withSession?.view?.session.sid).toBe('7KQ2MZ')
    expect(withSession?.riskLines).toHaveLength(2)
    // 会话存在、但快照缺关键字段 ⇒ 整条判废（调用方显示"读不出来"，不渲染半张卡）
    expect(parseView({ session: { code: 'x' }, helpText: 'y' })).toBeNull()
    expect(parseCurrent('nope')).toBeNull()
  })

  it('`status` 的增量与 `gap` 标志', () => {
    const st = parseStatus({ generation: 4, view: rawView(), events: [{ kind: 'notice', seq: 8, message: 'hi' }], gap: true })
    expect(st?.generation).toBe(4)
    expect(st?.gap).toBe(true)
    expect(st?.events).toHaveLength(1)
    expect(parseStatus({ view: null, events: [] })).toBeNull()
  })
})

describe('求助会话：派生', () => {
  it('剩余时间夹到 0（不是负数），且说成人话', () => {
    expect(remainingMs(1_000, 400)).toBe(600)
    expect(remainingMs(1_000, 2_000)).toBe(0)
    expect(remainingMs(null, 2_000)).toBeNull()
    expect(humanRemain(0)).toBe('0 秒')
    expect(humanRemain(12_000)).toBe('12 秒')
    expect(humanRemain(58 * 60_000)).toBe('58 分')
    expect(humanRemain(3600_000 + 120_000)).toBe('1 小时 2 分')
  })

  it('③ 命令列表来自快照：**没有对应事件的命令也在**（被拒的那条就属于这一类）', () => {
    const rejected = cmd({ seq: 5, command: 'sleep 1000', exitCode: null, durationMs: null, rejected: '对方机器同时最多跑 4 条命令，现在已满，请稍后重试' })
    const second = cmd({ seq: 7, command: 'ls' })
    const rows = debugRows(view({ session: { ...SNAPSHOT, commands: [rejected, second] } }), [])
    expect(rows.map((r) => r.seq), '新的在上').toEqual([7, 5])
    expect(rows.every((r) => r.kind === 'command')).toBe(true)
  })

  it('③ 陌生人与提示按 `seq` 插进命令列表之间（不是全堆在头或尾）', () => {
    const events: DebugEvent[] = [
      { kind: 'foreignJoinAttempt', seq: 6, atMs: 1_700_000_000_500 },
      { kind: 'notice', seq: 9, message: '收到重复的 peer_bound，已忽略（时长不重新计时）' },
      // 这几条**不进列表**：它们是状态机噪音，而"这条命令在跑/跑完了"列表自己已经表达了
      { kind: 'connOpened', seq: 4, connId: 'aa' },
      { kind: 'phaseChanged', seq: 3, phase: 'active', reason: null },
      { kind: 'commandStarted', seq: 5, connId: 'aa', command: 'df -h' },
      { kind: 'commandFinished', seq: 8, connId: 'aa', exitCode: 0, durationMs: 200, timedOut: false, truncated: false, cancelled: false },
    ]
    const rows = debugRows(view({ session: { ...SNAPSHOT, commands: [cmd({ seq: 5 }), cmd({ seq: 10, command: 'free' })] } }), events)
    expect(rows.map((r) => `${r.kind}:${r.seq}`)).toEqual(['command:10', 'warning:9', 'warning:6', 'command:5'])
  })

  it('④ 一行的结果把四档分开说（跑了但失败 / 超时 / 取消 / 没跑起来）', () => {
    expect(commandResult(cmd({ exitCode: 0, durationMs: 200 }))).toBe('退出 0 · 200ms')
    expect(commandResult(cmd({ exitCode: 1, durationMs: 1500 }))).toBe('退出 1 · 1.5s')
    expect(commandResult(cmd({ exitCode: 124, timedOut: true, durationMs: 60_000 }))).toContain('超时（退出码 124）')
    expect(commandResult(cmd({ cancelled: true, exitCode: null, durationMs: null }))).toBe('已取消')
    expect(commandResult(cmd({ exitCode: null, durationMs: null }))).toBe('进行中')
    const rejected = commandResult(cmd({ exitCode: null, durationMs: null, rejected: '并发已满' }))
    // 🔴 **"没跑起来"不能说成"退出了"**：那两种的下一步动作完全不同（一个去查命令，
    // 一个去等一会儿重试）。这一条是 `CommandRecord.rejected` 那个字段存在的全部理由。
    expect(rejected).toBe('没跑起来：并发已满')
    expect(rejected).not.toContain('退出')
    expect(commandResult(cmd({ exitCode: 0, durationMs: 200, truncated: true }))).toContain('输出被截断')
    expect(formatCommandDuration(200)).toBe('200ms')
    expect(formatCommandDuration(1500)).toBe('1.5s')
    expect(formatCommandDuration(45_000)).toBe('45s')
    expect(formatCommandDuration(123_000)).toBe('2m3s')
    expect(formatCommandDuration(120_000)).toBe('2m')
  })

  it('事件去重（服务端每次连接都会重放缓冲）', () => {
    const a: DebugEvent = { kind: 'notice', seq: 1, message: 'a' }
    const b: DebugEvent = { kind: 'notice', seq: 2, message: 'b' }
    const b2: DebugEvent = { kind: 'notice', seq: 2, message: 'b（重放，内容相同）' }
    const merged = mergeEvents([b, a], [b2, a])
    expect(merged.map((e) => e.seq)).toEqual([1, 2])
    expect(merged).toHaveLength(2)
  })

  it('哪些事件需要回读全量（命令的终态只有快照里有）', () => {
    expect(needsRefetch([{ kind: 'commandFinished', seq: 1, connId: 'a', exitCode: 0, durationMs: 1, timedOut: false, truncated: false, cancelled: false }])).toBe(true)
    expect(needsRefetch([{ kind: 'commandStarted', seq: 1, connId: 'a', command: 'ls' }])).toBe(true)
    expect(needsRefetch([{ kind: 'phaseChanged', seq: 1, phase: 'active', reason: null }])).toBe(true)
    // 这两样**不在快照里**，回读也拿不到——所以不必为它们多发一次请求
    expect(needsRefetch([{ kind: 'notice', seq: 1, message: 'x' }, { kind: 'connOpened', seq: 2, connId: 'a' }])).toBe(false)
    expect(needsRefetch([])).toBe(false)
  })

  it('事件流开头就缺了要说得出来（不是假装这就是全部）', () => {
    expect(historyGap([])).toBe(false)
    expect(historyGap([{ kind: 'notice', seq: 1, message: 'a' }])).toBe(false)
    expect(historyGap([{ kind: 'notice', seq: 4, message: 'a' }])).toBe(true)
  })
})
