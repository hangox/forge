// manager/src/__tests__/debug-session-registry.test.ts
//
// `DebugSessionRegistry` 的单测（docs/design/36 §7）。**不是**路由测试——那个在
// `debug-sessions-route.test.ts`（真起 server + 真 WS 客户端）。这里直接对着注册表驱动，
// 好处是时间可控：`vi.useFakeTimers()` 同时替换 `Date.now` 和那条每秒的 `setInterval`，
// 于是"10 分钟配对码过期""1 小时到点"这些格子不用真的等，也不用把常量改小
// （改小常量去测超时，测的就不再是生产那套值了）。
//
// 【这份测试里最值钱的两条，别在重构时删掉】
//   ① `host 重连后旧连接迟到的 onClose 不得结束会话`——这一格没有任何别的东西会替你抓到。
//   ② `bound 只发给第一条真正 attach 的连接`——它护的是一个**静默**的失效：令牌没送达时，
//      协助方下一次带正确 verifier 重连会被判 409 `taken`，而两端看起来都正常。

import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'
import { closeDb, openDb, type Db } from '../db/client.ts'
import { debugSessions, projects, tokens } from '../db/schema.ts'
import {
  CODE_TTL_MS,
  DebugSessionRegistry,
  MAX_JOINER_CONNS,
  markOrphanedSessions,
  type DebugSocket,
} from '../lib/debug-session-registry.ts'
import { hashToken } from '../lib/token.ts'
import { now } from '../lib/time.ts'

const VERIFIER = 'A'.repeat(43)
const VERIFIER_2 = 'B'.repeat(43)

let sqlite: ReturnType<typeof openDb>['sqlite']
let db: Db
let registry: DebugSessionRegistry

beforeEach(() => {
  vi.useFakeTimers()
  vi.setSystemTime(new Date('2026-09-16T00:00:00Z'))
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
  registerProject('proj')
  registry = new DebugSessionRegistry(db)
})

afterEach(() => {
  registry.close()
  closeDb(sqlite)
  vi.useRealTimers()
})

/**
 * 一个**本次测试内唯一**的 sessionId。
 *
 * §5.1 订正之后 sid 由 client 生成、manager 只校验（`debugSessionId` 的 6 位 Crockford
 * Base32），而 `create()` 现在会拒掉已经用过的 sid（活跃的**或已结束的行还在的**）。
 * 测试里写死一个常量会让第二条用例起就撞车 —— 而"撞车"在这里恰恰是被测行为，
 * 用同一个常量会让失败看起来像限流用例的错。⇒ 递增计数器编成 6 位。
 */
let sidCounter = 0
function nextSid(): string {
  const ALPHABET = '0123456789ABCDEFGHJKMNPQRSTVWXYZ'
  let n = (sidCounter += 1)
  let out = ''
  for (let i = 0; i < 6; i += 1) {
    out = ALPHABET[n % 32]! + out
    n = Math.floor(n / 32)
  }
  return out
}

function registerProject(name = 'proj') {
  const projectId = `prj_${name}`
  db.insert(projects).values({ id: projectId, name, state: 'active', createdAt: now() }).run()
  const token = `fgp_${name}`
  db.insert(tokens)
    .values({ id: `tok_${name}`, kind: 'project', role: 'admin', hash: hashToken(token), projectId, createdAt: now() })
    .run()
  return { projectId, token }
}

/** 记录下所有发出的控制帧与关闭事件的假 socket。 */
class FakeSocket implements DebugSocket {
  readonly texts: Record<string, unknown>[] = []
  readonly sent: Uint8Array[] = []
  closed = false
  send(bytes: Uint8Array): void {
    this.sent.push(bytes)
  }
  sendText(text: string): void {
    this.texts.push(JSON.parse(text) as Record<string, unknown>)
  }
  close(): void {
    this.closed = true
  }
  /** 只取某一种控制帧（按 `type`）。 */
  frames(type: string): Record<string, unknown>[] {
    return this.texts.filter((t) => t.type === type)
  }
}

function createSession(ttlSeconds = 3600) {
  const created = registry.create({
    projectId: 'prj_proj',
    createdByTokenId: 'tok_proj',
    sid: nextSid(),
    ttlSeconds,
    joinVerifier: VERIFIER,
    hostLabel: 'macbook',
    clientVersion: '0.15.0',
  })
  expect(typeof created).not.toBe('string')
  return created as { sessionId: string; codeExpiresAt: number; ttlSeconds: number }
}

/**
 * 把"求助方连上 + 协助方绑好"这套前置做完，返回各个句柄。
 *
 * ⚠️ **它止步于 `joinSession`，不做 attach** ⇒ 得到的会话是「**已绑定、但令牌还没送达**」
 * 那一态（`boundAt` 有值、`boundSent` 还是 `false`）。这两态在 major② 之后**行为不同**
 * （`joinSession` 里那段注释写了为什么），所以要用"令牌**已送达**"那一态的用例请走
 * [`boundSessionDelivered`]。
 *
 * 🔴 **不要把这里改成"顺手 attach 一下"**：那会把**每一条**用它的用例都挪到另一个状态上，
 * 而它们多数只是想验别的事（断开、并发数、字节路由……），改完之后那些用例测的就不再是
 * 它们本来要测的东西了（§㊻：一个改动的连带作用面在 diff 里看不见）。
 */
function boundSession(ttlSeconds = 3600) {
  const created = createSession(ttlSeconds)
  const host = new FakeSocket()
  expect(registry.attachHost(created.sessionId, 'tok_proj', host)).toEqual({ ok: true })
  const joined = registry.joinSession(created.sessionId, VERIFIER, null)
  expect(joined.ok).toBe(true)
  return { created, host, joined }
}

/**
 * 在 [`boundSession`] 之上再走完一次 attach ⇒ 令牌**确实送达了**（`boundSent === true`）。
 *
 * 这个状态才是"**首个使用者已经绑定完成**"，也就是 §16 验收用例「首个使用者绑定」里
 * 第二个人的对照基准：他要被拒，前提是第一个人**已经拿到了令牌**。
 */
function boundSessionDelivered(ttlSeconds = 3600) {
  const ctx = boundSession(ttlSeconds)
  const joiner = new FakeSocket()
  expect(registry.attachJoiner(ctx.created.sessionId, '9'.repeat(32), joiner)).toEqual({ ok: true })
  return { ...ctx, joiner }
}

// ─────────────────────────────────────────────
// 配对码时效与 TTL
// ─────────────────────────────────────────────

describe('配对码时效与 TTL（§六）', () => {
  test('10 分钟内没人绑定 ⇒ code_expired，且求助方收到 closed', () => {
    const created = createSession()
    const host = new FakeSocket()
    registry.attachHost(created.sessionId, 'tok_proj', host)

    vi.advanceTimersByTime(CODE_TTL_MS - 1)
    expect(host.frames('closed')).toHaveLength(0)

    vi.advanceTimersByTime(2)
    expect(host.frames('closed')).toEqual([{ type: 'closed', reason: 'code_expired' }])
    expect(registry.isActive(created.sessionId)).toBe(false)
  })

  test('绑定之后配对码过期不再影响会话（计时从绑定时刻起）', () => {
    const { host, created } = boundSession(3600)
    // 跨过配对码的 10 分钟有效期，但会话还有 50 分钟
    vi.advanceTimersByTime(CODE_TTL_MS + 1000)
    expect(host.frames('closed')).toHaveLength(0)
    expect(registry.isActive(created.sessionId)).toBe(true)
  })

  test('到时长 ⇒ ttl_expired，原因与 code_expired 不同（两种结束在界面上是两句话）', () => {
    const { host, created } = boundSession(600) // 10 分钟（下界）
    vi.advanceTimersByTime(600_000 + 1000)
    expect(host.frames('closed')).toEqual([{ type: 'closed', reason: 'ttl_expired' }])
    expect(registry.isActive(created.sessionId)).toBe(false)
  })

  test('ttl_warning 在剩 5 分钟与剩 1 分钟各发一次，不是每秒发一次', () => {
    const { host } = boundSession(600)
    vi.advanceTimersByTime(600_000 - 300_000 + 100) // 跨过 5 分钟档
    expect(host.frames('ttl_warning')).toHaveLength(1)
    expect(host.frames('ttl_warning')[0]).toMatchObject({ type: 'ttl_warning' })

    vi.advanceTimersByTime(60_000) // 再走一分钟，仍在 5 分钟档内
    expect(host.frames('ttl_warning')).toHaveLength(1)

    vi.advanceTimersByTime(180_000) // 进入 1 分钟档
    expect(host.frames('ttl_warning')).toHaveLength(2)
    const second = host.frames('ttl_warning')[1] as { remainingSeconds: number }
    expect(second.remainingSeconds).toBeLessThanOrEqual(60)
  })
})

// ─────────────────────────────────────────────
// 绑定与令牌
// ─────────────────────────────────────────────

describe('绑定与 joinerToken（§7.1）', () => {
  test('首个用对码的连接即绑定；令牌送达之后，第二个只带码的请求被拒', () => {
    // ⚠️ **"被拒"这条的前提是令牌【已经送达】**（2026-09-16 因 major② 调整前置）。
    // 在令牌送达之前，manager **区分不出**"第一个协助方在重试"和"第二个拿着同样的码的人"
    // ——两者在请求上一模一样（同样的 verifier、都没有令牌）。那一格必须放行，
    // 否则真正的协助方一旦升级失败就永远进不来了（见下面那条 major② 的用例）。
    // ⇒ 本用例验的是**送达之后**那一格，也就是 §16 验收用例「首个使用者绑定」真正要的那条。
    const { created } = boundSessionDelivered()

    // 第二个请求连码都是对的，仍然被拒——判据是"令牌"，不是"码对不对"
    const second = registry.joinSession(created.sessionId, VERIFIER, null)
    expect(second).toMatchObject({ ok: false, reason: 'taken' })

    // 会话没有因为这次拒绝而结束（拒绝 ≠ 锁定）
    expect(registry.isActive(created.sessionId)).toBe(true)
  })

  test('带着正确令牌的重连成功，且不重复发 bound', () => {
    const created = createSession()
    const first = registry.joinSession(created.sessionId, VERIFIER, null)
    if (!first.ok) throw new Error('首次绑定应当成功')

    const s1 = new FakeSocket()
    expect(registry.attachJoiner(created.sessionId, '0'.repeat(32), s1)).toEqual({ ok: true })
    expect(s1.frames('bound')).toHaveLength(1)
    expect(s1.frames('ready')).toHaveLength(1)

    const rejoin = registry.joinSession(created.sessionId, VERIFIER, first.joinerToken)
    expect(rejoin).toMatchObject({ ok: true, firstBind: false })

    const s2 = new FakeSocket()
    expect(registry.attachJoiner(created.sessionId, '1'.repeat(32), s2)).toEqual({ ok: true })
    expect(s2.frames('bound')).toHaveLength(0) // 令牌只送一次
    expect(s2.frames('ready')).toHaveLength(1)
  })

  test('🔴 令牌发给第一条【真正 attach 上来】的连接，而不是第一条 joinSession 成功的', () => {
    // 场景：joinSession 在 WS 升级之前就跑完了（§7.1），连接却没建起来（握手期断开、
    // 反代拒绝升级……）。这种情况下 `boundAt` 已经有值，但**令牌从没送达过协助方**。
    // 若判据用 `boundAt !== null`，协助方手里永远没有令牌 ⇒ 下次带对码重连会被判
    // `taken`（409），而求助方那边的会话看起来还在正常跑——**两端都不响**。
    const created = createSession()
    const joined = registry.joinSession(created.sessionId, VERIFIER, null)
    expect(joined.ok).toBe(true) // ← 绑定发生了，但下面这条连接没 attach（模拟升级失败）

    // 🔴 **第二步：协助方重试（这条是 major② 的判据所在）**。真实路径上路由每次 upgrade
    // 之前必跑一次 `joinSession`（`routes/debug-sessions.ts`），所以协助方**先撞的是这道闸**，
    // 走不到下面那个 `attachJoiner`。⇒ 少了这一步，本测试只证明"attach 的时候还会不会发
    // bound"，证明不了"协助方**能不能走到** attach"。
    expect(registry.joinSession(created.sessionId, VERIFIER, null)).toMatchObject({
      ok: true,
      firstBind: false,
    })

    // 现在才真的连上来：它必须拿到令牌，否则这条会话就废了。
    const socket = new FakeSocket()
    expect(registry.attachJoiner(created.sessionId, '2'.repeat(32), socket)).toEqual({ ok: true })
    const bound = socket.frames('bound')[0]
    expect(bound).toBeDefined()
    expect(bound!.joinerToken).toBe(joined.ok ? joined.joinerToken : undefined)
  })

  test('verifier 错误累计到上限 ⇒ 会话按 code_locked 结束，此后用【正确的码】也进不来', () => {
    const created = createSession()
    for (let i = 0; i < 4; i += 1) {
      expect(registry.joinSession(created.sessionId, VERIFIER_2, null)).toMatchObject({
        ok: false,
        reason: 'invalid_verifier',
      })
    }
    expect(registry.joinSession(created.sessionId, VERIFIER_2, null)).toMatchObject({ ok: false, reason: 'locked' })

    expect(registry.isActive(created.sessionId)).toBe(false)
    // 锁定之后，正确的码也只会得到 not_found（会话已经结束）——验收用例「锁定」的判据
    expect(registry.joinSession(created.sessionId, VERIFIER, null)).toMatchObject({ ok: false, reason: 'not_found' })

    const row = db.select().from(debugSessions).all()[0]
    expect(row?.endReason).toBe('code_locked')
    expect(row?.failedVerifierAttempts).toBe(5)
  })

  test('已绑定时用正确的码但没有令牌 ⇒ taken + 向求助方发 foreign_join_attempt', () => {
    // ⚠️ **这条用的是"令牌已送达"那一态（`boundSessionDelivered`），不是 `boundSession`。**
    // 2026-09-16 因 major② 调整：本用例要验的是"**首个使用者已经拿到令牌之后**，别人拿正确的码
    // 也进不来"，而它的旧前置只 join、不 attach ⇒ 那是"已绑定但令牌还在路上"另一态，
    // 修法下那种情况的 join 应当**放行**（否则真正的协助方重试永远进不来）。
    // ⇒ 前置补一次 attach 之后，本用例验的那件事一字未改，只是前提终于与它的语义相符了。
    const { created, host } = boundSessionDelivered()
    expect(registry.joinSession(created.sessionId, VERIFIER, 'Z'.repeat(43))).toMatchObject({
      ok: false,
      reason: 'taken',
    })
    expect(host.frames('foreign_join_attempt')).toHaveLength(1)
    expect(db.select().from(debugSessions).all()[0]?.foreignJoinAttempts).toBe(1)
  })

  test('🔴 令牌还没送达时，同一个协助方重试必须放行（major② 的落点）', () => {
    // 【这条护的是什么】`joinSession` 在 WS 升级【之前】就跑完（§7.1），而令牌要到
    // `attachJoiner` 才送达。两者之间那条缝里（握手期断开、反代拒绝升级、客户端中止），
    // 会话已经是"已绑定"而协助方手里**没有令牌**。
    //
    // 判据若只看 `boundAt`，这次重试会被判 `taken`（409）——协助方回去找同事重新发起，
    // 而求助方界面上显示"已连接"，会话看起来一切正常。**两端都错，且都不响。**
    //
    // mutation 自检：把 `joinSession` 里那个 `session.boundSent &&` 前置删掉 ⇒ 这条红
    //（恰好这一条，正对照那条仍然绿——两条守的是 opposite 的两半）。
    const created = createSession()
    expect(registry.joinSession(created.sessionId, VERIFIER, null).ok).toBe(true)
    // ↑ 绑定发生了，但这次连接没有 attach（升级没完成）

    const retry = registry.joinSession(created.sessionId, VERIFIER, null)
    expect(retry).toMatchObject({ ok: true, firstBind: false })
    if (!retry.ok) throw new Error('不可达')
    expect(typeof retry.joinerToken).toBe('string')
    // 重试**不该**被记成陌生人尝试（那会把一次正常的重试报成"码可能外泄了"，
    // 而求助方界面上会多出一条吓人的警告）
    expect(db.select().from(debugSessions).all()[0]?.foreignJoinAttempts ?? 0).toBe(0)
  })
})

// ─────────────────────────────────────────────
// 连接生命周期
// ─────────────────────────────────────────────

describe('连接生命周期', () => {
  test('求助方的常驻连接断开 ⇒ 会话以 host_ended 结束', () => {
    const { created, host } = boundSession()
    registry.detachHost(created.sessionId, host)
    expect(host.frames('closed')).toEqual([{ type: 'closed', reason: 'host_ended' }])
    expect(registry.isActive(created.sessionId)).toBe(false)
  })

  test('🔴 重连之后，旧连接迟到的 onClose 不得结束会话', () => {
    // 这条守的是"求助方刚重连上，会话就变成 host_ended 结束了"，而两端连接看起来都是好的。
    const { created } = boundSession()
    const stale = new FakeSocket()
    const fresh = new FakeSocket()
    expect(registry.attachHost(created.sessionId, 'tok_proj', stale)).toEqual({ ok: true })
    expect(registry.attachHost(created.sessionId, 'tok_proj', fresh)).toEqual({ ok: true })
    // attachHost 会顺手关掉被顶替的那条（否则两条活 socket 都在收控制帧）
    expect(stale.closed).toBe(true)

    registry.detachHost(created.sessionId, stale) // 迟到的 onClose
    expect(registry.isActive(created.sessionId)).toBe(true)

    registry.detachHost(created.sessionId, fresh)
    expect(registry.isActive(created.sessionId)).toBe(false)
  })

  test('协助方单条连接断开不结束会话', () => {
    const { created } = boundSession()
    const socket = new FakeSocket()
    registry.attachJoiner(created.sessionId, '3'.repeat(32), socket)
    registry.detachJoiner(created.sessionId, '3'.repeat(32))
    expect(registry.isActive(created.sessionId)).toBe(true)
    expect(registry.joinerConnCount(created.sessionId)).toBe(0)
  })

  test('🔴 同一枚 connId 第二次 attach 被拒，而不是覆盖第一条连接', () => {
    // 【为什么要有这条】`Map.set` 对已存在的 key 是**覆盖**，而覆盖的后果是一条**静默半死**
    // 的连接：s1 被顶掉但它的 onClose 还会来（求助方收到一条 `conn_closed`，而 s2 还活着），
    // 之后求助方往这个 connId 发的帧**静默丢弃**（路由按 connId 找不到目标就不再转发）。
    // 两端都不响。
    //
    // `detachJoiner` 的注释原先写着"同一 connId 不可能有两条并存的连接"——**那是一条没有
    // 任何东西在保证的约定**（§109），这条用例就是给它配的机制。
    //
    // mutation 自检：删掉 `attachJoiner` 里那句 `if (session.joinerConns.has(connId))`，
    // 这条红（第二次返回 `{ok:true}` 而不是 `{ok:false, reason:'duplicate_conn'}`）。
    const { created } = boundSession()
    const first = new FakeSocket()
    const connId = '77'.repeat(16)
    expect(registry.attachJoiner(created.sessionId, connId, first)).toEqual({ ok: true })

    const second = new FakeSocket()
    expect(registry.attachJoiner(created.sessionId, connId, second)).toEqual({
      ok: false,
      reason: 'duplicate_conn',
    })

    // 🔴 **承重的后半句：第一条没有被顶掉。** 只断言"第二次被拒"的话，一个"先拒再覆盖"
    // 的实现也能通过——而"覆盖"正是这条要防的事。判据是路由仍然打到**第一条**身上。
    const frame = new Uint8Array(24 + 4)
    frame.set(Buffer.from(connId, 'hex'), 0)
    frame.set(new Uint8Array([1, 2, 3, 4]), 24)
    registry.routeFromHost(created.sessionId, frame)
    expect(first.sent, '被顶掉的是第一条连接 —— 这正是覆盖实现会做错的那件事').toHaveLength(1)
    expect(second.sent).toHaveLength(0)
  })

  test(`同一会话并发连接超过 ${MAX_JOINER_CONNS} 条被拒（§7.5）`, () => {
    const { created } = boundSession()
    for (let i = 0; i < MAX_JOINER_CONNS; i += 1) {
      expect(registry.attachJoiner(created.sessionId, i.toString(16).padStart(32, '0'), new FakeSocket())).toEqual({
        ok: true,
      })
    }
    expect(registry.attachJoiner(created.sessionId, 'f'.repeat(32), new FakeSocket())).toEqual({
      ok: false,
      reason: 'too_many_connections',
    })
    // 断开一条之后又能进了（这是并发数，不是配额）
    registry.detachJoiner(created.sessionId, '0'.repeat(32))
    expect(registry.attachJoiner(created.sessionId, 'f'.repeat(32), new FakeSocket())).toEqual({ ok: true })
  })

  test('每个 attach 都向求助方报 conn_opened，断开报 conn_closed', () => {    const { created, host } = boundSession()
    registry.attachJoiner(created.sessionId, 'a'.repeat(32), new FakeSocket())
    registry.detachJoiner(created.sessionId, 'a'.repeat(32))
    expect(host.frames('conn_opened')).toEqual([{ type: 'conn_opened', connId: 'a'.repeat(32) }])
    expect(host.frames('conn_closed')).toEqual([{ type: 'conn_closed', connId: 'a'.repeat(32) }])
  })
})

// ─────────────────────────────────────────────
// 字节路由（§7.3）
// ─────────────────────────────────────────────

describe('字节路由（§7.3）', () => {
  test('求助方帧剥掉 16 字节 connId 后转发给对应连接；未知 connId 静默丢弃', () => {
    const { created } = boundSession()
    const socket = new FakeSocket()
    const connId = 'ab'.repeat(16)
    registry.attachJoiner(created.sessionId, connId, socket)

    // 求助方帧 = 16B connId ‖ 8B 计数器 ‖ 密文。剥掉的**只有** connId 那 16 字节，
    // 计数器留在帧里原样传下去（协助方要用它做重放检查，manager 不解析也不改写它）
    const counter = new Uint8Array([0, 0, 0, 0, 0, 0, 0, 5])
    const payload = new Uint8Array([1, 2, 3, 4])
    const frame = new Uint8Array(24 + payload.length)
    frame.set(Buffer.from(connId, 'hex'), 0)
    frame.set(counter, 16)
    frame.set(payload, 24)
    registry.routeFromHost(created.sessionId, frame)
    expect(socket.sent).toHaveLength(1)
    expect(Array.from(socket.sent[0]!)).toEqual([...counter, ...payload])

    // 不认识的 connId：丢弃，不抛、不发
    const other = new Uint8Array(24 + payload.length)
    other.set(Buffer.from('cd'.repeat(16), 'hex'), 0)
    other.set(payload, 24)
    registry.routeFromHost(created.sessionId, other)
    expect(socket.sent).toHaveLength(1)
  })

  test('🔴 一条连接上线的帧只到它自己那条 —— 同时在线两条时，另一条一个字节都收不到', () => {
    // 【这条护的是什么】§7.3 的字节路由是**按 connId 分派**的，而"按 connId 分派"最要紧的
    // 那一半不是"目标收到了"，是**"非目标没收到"**。前半句由上面那条用例守着（只有一条
    // 连接时，它收到就说明路由对了）；只有一条连接时，"发给所有人"这个更笨的实现
    // **同样能通过**（§㊸）——所以判别这一格的用例必须**两条连接同时在线**。
    //
    // 真发生时后果是具体的：两个同事同时看着同一台机器时，A 那一屏会冒出 B 命名的
    // 命令与输出（而 A 的助手会照着它去猜"对方在干什么"），且**两端都不报错**。
    const { created } = boundSession()
    const socketA = new FakeSocket()
    const socketB = new FakeSocket()
    const connA = 'ab'.repeat(16)
    const connB = 'cd'.repeat(16)
    registry.attachJoiner(created.sessionId, connA, socketA)
    registry.attachJoiner(created.sessionId, connB, socketB)

    const payload = new Uint8Array([7, 7, 7])
    const frameFor = (connId: string): Uint8Array => {
      const f = new Uint8Array(24 + payload.length)
      f.set(Buffer.from(connId, 'hex'), 0)
      f.set(payload, 24)
      return f
    }

    registry.routeFromHost(created.sessionId, frameFor(connA))
    expect(socketA.sent, '目标连接必须收到').toHaveLength(1)
    // ★ 承重的那一句：**B 一个字节都不能有**（只有"B 什么都没收到"才排除掉"广播"）
    expect(socketB.sent, '另一条连接收到了不属于它的帧 —— 这就是广播，不是按 connId 分派').toHaveLength(0)

    // 正对照：把帧发给 B，它就收到了 —— 否则上面那句"B 收不到"可能是"B 这条连接根本没接上"
    registry.routeFromHost(created.sessionId, frameFor(connB))
    expect(socketB.sent, '正对照失败：B 这条连接压根收不到东西，上面那句断言不成立').toHaveLength(1)
    expect(socketA.sent, 'A 也不该收到发给 B 的那一条').toHaveLength(1)
  })

  test('协助方帧在转发时被补上 16 字节 connId', () => {
    const { created, host } = boundSession()
    const connId = 'ab'.repeat(16)
    registry.attachJoiner(created.sessionId, connId, new FakeSocket())

    registry.routeFromJoiner(created.sessionId, connId, new Uint8Array([9, 9]))
    expect(host.sent).toHaveLength(1)
    expect(Array.from(host.sent[0]!)).toEqual([...Buffer.from(connId, 'hex'), 9, 9])
  })

  test('不足 24 字节的求助方帧被丢弃（不是转发一段残缺的头）', () => {
    const { created } = boundSession()
    const socket = new FakeSocket()
    registry.attachJoiner(created.sessionId, 'ab'.repeat(16), socket)
    registry.routeFromHost(created.sessionId, new Uint8Array(23))
    expect(socket.sent).toHaveLength(0)
  })

  test('🔴 manager 侧的字节观察只拿到长度，拿不到内容（§七"manager 看不到内容"）', () => {
    // 这条是 L1 版本的判据：把观察回调的入参**整个**串起来搜标记，一个字都不能出现。
    const marker = 'MARKER-3f9a41'
    const seen: string[] = []
    const spy = new DebugSessionRegistry(db, {
      onBytes: (obs) => {
        seen.push(JSON.stringify(obs))
      },
    })
    try {
      const created = spy.create({
        projectId: 'prj_proj',
        createdByTokenId: 'tok_proj',
        sid: nextSid(),
        ttlSeconds: 3600,
        joinVerifier: VERIFIER,
        hostLabel: 'macbook',
        clientVersion: '0.15.0',
      }) as { sessionId: string }
      const host = new FakeSocket()
      spy.attachHost(created.sessionId, 'tok_proj', host)
      spy.joinSession(created.sessionId, VERIFIER, null)
      const connId = 'ab'.repeat(16)
      const socket = new FakeSocket()
      spy.attachJoiner(created.sessionId, connId, socket)

      const bytes = new TextEncoder().encode(marker)
      const frame = new Uint8Array(24 + bytes.length)
      frame.set(Buffer.from(connId, 'hex'), 0)
      frame.set(bytes, 24)
      spy.routeFromHost(created.sessionId, frame)

      expect(seen).toHaveLength(1)
      // 正对照：回调确实接在链路上。**注意值是 `8 + 13`，不是 13**——转发给协助方的
      // 是"8 字节计数器 ‖ 密文"，connId 被剥掉、计数器保留（见上一条测试）。
      // 这一行必须留着：没有它，下面两句"搜不到标记"也可能是因为回调根本没被调用。
      expect(seen[0]).toContain(`"bytes":${8 + bytes.length}`)
      expect(seen.join('\n')).not.toContain(marker)
      // 落库的行里同样搜不到（这是 §7.6 "不入库"的机械判据）
      expect(JSON.stringify(db.select().from(debugSessions).all())).not.toContain(marker)
      // 数据本身必须真的转发过去了（8 字节计数器 ‖ 密文），否则上面两条"搜不到"是
      // "根本没走这条路"换来的——正对照要一路做到最下游。
      expect(Array.from(socket.sent[0]!)).toEqual([...new Uint8Array(8), ...bytes])
    } finally {
      spy.close()
    }
  })
})

// ─────────────────────────────────────────────
// 限流（§7.5）
// ─────────────────────────────────────────────

describe('限流与上限（§7.5）', () => {
  function createN(n: number, tokenId = 'tok_proj') {
    const out: string[] = []
    for (let i = 0; i < n; i += 1) {
      const r = registry.create({
        projectId: 'prj_proj',
        createdByTokenId: tokenId,
        sid: nextSid(),
        ttlSeconds: 3600,
        joinVerifier: VERIFIER,
        hostLabel: 'h',
        clientVersion: 'v',
      })
      out.push(typeof r === 'string' ? r : r.sessionId)
    }
    return out
  }

  test('同一 project token 并发会话上限 3', () => {
    const ids = createN(4)
    expect(ids.slice(0, 3).every((x) => !x.includes('too_many'))).toBe(true)
    expect(ids[3]).toBe('too_many_concurrent')

    // 结束一个之后又能建了（它是"并发"，不是"配额"）
    registry.endSession(ids[0]!, 'host_ended')
    expect(createN(1)[0]).not.toBe('too_many_concurrent')
  })

  test('🔴 同一个项目下不同 token 共享并发名额（维度是 project，不是 token）', () => {
    // 【这条护的是一个【选择】，不是一条规则】§7.5 原文写的是"同一 **project token** 并发
    // 会话 3"，而实现按 **projectId** 数（更严：一个项目下所有 token 共享 3 个名额）。
    //
    // 上面那条用例（只用一个 token）与"限流是按 project token 分的，不是全局"（在**不同
    // project** 之间比）**都区分不出这两个维度**——两种实现都能通过它们（§118：另一种同样
    // 合理的实现也能通过我这条验收）。⇒ 判别这一格的用例必须**同项目、不同 token**。
    //
    // mutation 自检：把 `create()` 里那个 filter 的 `s.projectId === input.projectId` 换成
    // `s.createdByTokenId === input.createdByTokenId` ⇒ 这条红，而上面那条仍然绿。
    registerProject('proj2')
    const a = createN(3, 'tok_proj')
    expect(a.every((x) => !x.includes('too_many'))).toBe(true)

    // 同一个 **project**（prj_proj）的**另一个 token**：名额已经用完了
    const other = registry.create({
      projectId: 'prj_proj',
      createdByTokenId: 'tok_proj2',
      sid: nextSid(),
      ttlSeconds: 3600,
      joinVerifier: VERIFIER,
      hostLabel: 'h',
      clientVersion: 'v',
    })
    expect(other).toBe('too_many_concurrent')

    // 正对照：**另一个 project** 的 token 不受影响（否则上面那条"用完了"也可能是因为
    // 我把上限写成了全局——那是另一个实现，且更笨，必须先排除掉）
    const elsewhere = registry.create({
      projectId: 'prj_proj2',
      createdByTokenId: 'tok_proj2',
      sid: nextSid(),
      ttlSeconds: 3600,
      joinVerifier: VERIFIER,
      hostLabel: 'h',
      clientVersion: 'v',
    })
    expect(typeof elsewhere).not.toBe('string')
  })

  test('同一 project token 每小时创建上限 20，跨过窗口后恢复', () => {
    // 逐个建了立刻结束，绕开并发上限，只压创建频率
    for (let i = 0; i < 20; i += 1) {
      const r = registry.create({
        projectId: 'prj_proj',
        createdByTokenId: 'tok_proj',
        sid: nextSid(),
        ttlSeconds: 3600,
        joinVerifier: VERIFIER,
        hostLabel: 'h',
        clientVersion: 'v',
      })
      expect(typeof r).not.toBe('string')
      registry.endSession((r as { sessionId: string }).sessionId, 'host_ended')
    }
    const blocked = registry.create({
      projectId: 'prj_proj',
      createdByTokenId: 'tok_proj',
      sid: nextSid(),
      ttlSeconds: 3600,
      joinVerifier: VERIFIER,
      hostLabel: 'h',
      clientVersion: 'v',
    })
    expect(blocked).toBe('too_many_creations')

    vi.advanceTimersByTime(60 * 60 * 1000 + 1000)
    const after = registry.create({
      projectId: 'prj_proj',
      createdByTokenId: 'tok_proj',
      sid: nextSid(),
      ttlSeconds: 3600,
      joinVerifier: VERIFIER,
      hostLabel: 'h',
      clientVersion: 'v',
    })
    expect(typeof after).not.toBe('string')
  })

  test('同一会话协助方连接 120/分钟', () => {
    const { created } = boundSession()
    for (let i = 0; i < 120; i += 1) {
      expect(registry.tryConsumeJoinerConn(created.sessionId)).toBe(true)
    }
    expect(registry.tryConsumeJoinerConn(created.sessionId)).toBe(false)
    vi.advanceTimersByTime(60_000 + 1000)
    expect(registry.tryConsumeJoinerConn(created.sessionId)).toBe(true)
  })

  test('限流是按 project token 分的，不是全局', () => {
    // `registerProject('other')` 已经把项目与它的 token 都建好了（id = tok_other）
    registerProject('other')
    for (let i = 0; i < 3; i += 1) {
      expect(
        typeof registry.create({
          projectId: 'prj_proj',
          createdByTokenId: 'tok_proj',
          sid: nextSid(),
          ttlSeconds: 3600,
          joinVerifier: VERIFIER,
          hostLabel: 'h',
          clientVersion: 'v',
        }),
      ).not.toBe('string')
    }
    // 另一个 project 不受影响
    expect(
      typeof registry.create({
        projectId: 'prj_other',
        createdByTokenId: 'tok_other',
        sid: nextSid(),
        ttlSeconds: 3600,
        joinVerifier: VERIFIER,
        hostLabel: 'h',
        clientVersion: 'v',
      }),
    ).not.toBe('string')
  })
})

// ─────────────────────────────────────────────
// 落库与重启补记
// ─────────────────────────────────────────────

describe('落库与 manager 重启补记（§7.6）', () => {
  test('绑定时刻落库，且库里读不到 verifier 与令牌', () => {
    const { created, joined } = boundSession()
    const row = db.select().from(debugSessions).all()[0]
    expect(row?.boundAt).toBe(Date.now())
    const dump = JSON.stringify(db.select().from(debugSessions).all())
    expect(dump).not.toContain(VERIFIER)
    if (joined.ok) expect(dump).not.toContain(joined.joinerToken)
    expect(dump).not.toContain(created.sessionId + VERIFIER)
  })

  test('markOrphanedSessions 只补记 ended_at 为空的行，重复调用是幂等的', () => {
    const a = createSession()
    const b = createSession()
    registry.endSession(b.sessionId, 'host_ended')

    expect(markOrphanedSessions(db, Date.now())).toBe(1)
    const rows = db.select().from(debugSessions).all()
    const byId = new Map(rows.map((r) => [r.id, r]))
    expect(byId.get(a.sessionId)?.endReason).toBe('manager_restart')
    expect(byId.get(b.sessionId)?.endReason).toBe('host_ended')

    // 第二次不该再改任何东西（否则会把已经正常结束的原因覆盖成 manager_restart）
    expect(markOrphanedSessions(db, Date.now())).toBe(0)
  })
})
