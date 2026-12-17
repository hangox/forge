// manager/src/lib/debug-session-registry.ts —— 远程求助会话的 manager 侧状态（docs/design/36 §7）。
//
// 【这个文件在整个功能里的位置】求助方 daemon 与协助方 CLI 之间跑的是**端到端加密**的字节流
// （§5.2），manager 只有两个职责：①按住配对码与绑定关系做准入；②按 connId 把字节从一个方向
// 搬到另一个方向。**它一个字节的明文都看不到**，也不该看到——所以这里所有与"内容"有关的
// 变量都不存在，只有长度计数（`bytesHostToJoiner` / `bytesJoinerToHost`，§7.6 的诊断列）。
//
// 【为什么内存是真相源、库只是投影】会话是**秒级到小时级**的活物（连接、计时器、每连接
// 字节计数），落库做不到原子（一次转发要写两列）。§7.6 已经定了口径："只存元数据"、
// "不入库：verifier 及其哈希、joinerToken、任何帧内容"。⇒ 内存里的 `Map<sid, Session>`
// 是决策依据，`debug_sessions` 表是事后可查的记录（创建时插一行、结束时更新一行）。
// **代价写清楚**：manager 进程崩溃 ⇒ 内存里的活会话全丢（库里的行会被启动时的补记
// 标成 `manager_restart`，见 `markOrphanedSessions`），限流计数也清零。§7.5 明确接受。
//
// 【限流为什么在这里而不是路由里】三个维度的限流（每 token 并发会话 / 每 token 每小时创建
// 次数 / 每会话每分钟协助方连接数）都要看**会话状态**（并发数 = 活会话数、每会话连接数 =
// 该会话的连接记录），放在这一层才不需要让路由反查。IP 维度按 §15 的前置核查结论**已降级**：
// manager 这条链路拿不到真实客户端 IP，见 `joinSession` 里的注释。

import { createHash, randomBytes, timingSafeEqual } from 'node:crypto'
import type { Db } from '../db/client.ts'
import { debugSessions } from '../db/schema.ts'
import { eq, isNull } from 'drizzle-orm'
import { FixedWindowCounter, type RateLimiter } from './rate-limit.ts'
import { now as systemNow } from './time.ts'

// ─────────────────────────────────────────────
// 协议常量（§六 / §7.5）
// ─────────────────────────────────────────────

/** 配对码有效期：10 分钟内没人使用就过期（§六 `code_expired`）。 */
export const CODE_TTL_MS = 10 * 60 * 1000
/** 会话时长下界：5 分钟（§六"5 分钟到 24 小时"）。 */
export const MIN_TTL_SECONDS = 5 * 60
/** 会话时长上界：24 小时。 */
export const MAX_TTL_SECONDS = 24 * 60 * 60
/** 默认时长：1 小时。 */
export const DEFAULT_TTL_SECONDS = 60 * 60
/** 剩余多久时发第一次 `ttl_warning`（§六"剩 5 分钟、1 分钟各发一次"）。 */
export const TTL_WARN_FIRST_MS = 5 * 60 * 1000
/** 剩余多久时发第二次 `ttl_warning`。 */
export const TTL_WARN_SECOND_MS = 60 * 1000
/** 同一会话连续错几次 verifier 就锁定并结束（§六 `code_locked`）。 */
export const MAX_FAILED_VERIFIER_ATTEMPTS = 5
/**
 * 同一会话同时存活的协助方连接上限（§7.5"并发 4"）。
 *
 * **为什么它和"120/分钟"分开**：那个是**频率**（每条命令一个短连接，正常用得很快），
 * 这个是**同时存活数**。两者互不蕴含——120 条每秒的连接只要每条都很短，并发数仍然是 1；
 * 而 4 条卡住不动的连接可以在一分钟内只算 4 次。只实现其中一条，另一条就完全没被挡。
 */
export const MAX_JOINER_CONNS = 4

/** 会话结束原因（§六）。**与 `schema/api.ts` 的 `debugEndReason` 是同一个集合**两处。 */
export type DebugEndReason =
  | 'code_expired'
  | 'ttl_expired'
  | 'host_ended'
  | 'daemon_stopped'
  | 'code_locked'
  | 'protocol_error'
  | 'manager_restart'

// ─────────────────────────────────────────────
// 连接抽象
// ─────────────────────────────────────────────

/**
 * 一条 WS 连接。跟 `TunnelSocket`（lib/tunnel-registry.ts）同一个思路：registry 不认识
 * 具体的 WS 实现，只认识"能发字节 / 能发文本 / 能关"。
 *
 * **为什么需要 `sendText`**：本功能的协议有**两类帧**——数据帧是二进制（端到端加密的密文，
 * manager 不解析），控制帧是**文本 JSON**（`peer_bound`/`ttl_warning`/`closed` 等，manager
 * 产生也读得懂，§7.2）。WS 的文本/二进制之分正是这个协议用来区分它们的手段，所以 socket
 * 上必须同时有这两个方法，不能把控制帧也塞进二进制。
 */
export interface DebugSocket {
  send(bytes: Uint8Array): void
  sendText(text: string): void
  close(code?: number, reason?: string): void
}

/** 给测试用的字节观察回调（§14："构造时可注入字节观察回调（仅测试用）"）。 */
export interface ByteObservation {
  direction: 'host_to_joiner' | 'joiner_to_host'
  sid: string
  connId: string
  bytes: number
}

// ─────────────────────────────────────────────
// 会话
// ─────────────────────────────────────────────

interface Session {
  sid: string
  projectId: string
  createdByTokenId: string
  hostLabel: string
  clientVersion: string
  ttlSeconds: number
  createdAt: number
  /** 配对码过期时刻（创建 + 10 分钟）。绑定之后就不再受它约束。 */
  codeExpiresAt: number
  /** 首次成功配对时刻。**会话计时从这里开始**（§六"首次使用时开始计时"）。 */
  boundAt: number | null
  /** verifier 的 sha256（**不存 verifier 本身**，§5.2"manager 内存里只存它的哈希"）。 */
  verifierHash: Buffer
  /** 绑定后下发给协助方的不透明令牌。内存里存明文（要比较它），**不落库**（§7.6）。 */
  joinerToken: string | null
  /**
   * `bound` 控制帧是否已经真的发出去过。
   *
   * 🔴 **它记的不是"绑定了没"（那是 `boundAt`），是"令牌送达了没"——两者会分叉。**
   * `joinSession` 在 **WS 升级之前** 就跑完了（§7.1"升级前完成校验"），所以"绑定成功"
   * 可能发生在一条**从未建立起来**的连接上（握手期间对端断开、反代拒绝升级……）。
   * 用 `boundAt !== null` 判断"要不要发 `bound`"，那条路径上令牌就**永远不会被送达**：
   * 协助方手里没有令牌 ⇒ 下次带正确 verifier 重连会被判 `taken`（409）⇒ 它只能回去找
   * 求助方重新发起一次。**而这一切在两端都不响**——求助方那边的会话看着还在跑。
   * ⇒ 判据改为"**第一条真正 attach 上来的连接**负责送令牌"，分叉就消失了。
   */
  boundSent: boolean
  /** 求助方的常驻连接。断开视为求助方离开 ⇒ 结束会话。 */
  hostSocket: DebugSocket | null
  /** connId（hex）→ 该连接的协助方 socket。§7.3：manager 靠它把求助方的帧路由出去。 */
  joinerConns: Map<string, DebugSocket>
  execCount: number
  bytesHostToJoiner: number
  bytesJoinerToHost: number
  failedVerifierAttempts: number
  foreignJoinAttempts: number
  /** 已经发过哪些 `ttl_warning`（5 分钟档 / 1 分钟档），避免每秒重复发。 */
  warnedFirst: boolean
  warnedSecond: boolean
  ended: boolean
}

export interface CreateSessionInput {
  projectId: string
  createdByTokenId: string
  /**
   * 会话 id（配对码前 6 位）。**求助方生成**——verifier 就派生自它，而那两样在同一个
   * 请求里一起到（`schema/api.ts` 的 `createDebugSession.req` 记了为什么不能反过来）。
   */
  sid: string
  ttlSeconds: number
  /** 求助方派生出的 join verifier（base64url 的 32 字节）。 */
  joinVerifier: string
  hostLabel: string
  clientVersion: string
}

/** better-sqlite3 的主键冲突（`code` 是它的稳定字段；认不出就当普通失败）。 */
function isPrimaryKeyConflict(err: unknown): boolean {
  return typeof err === 'object' && err !== null && (err as { code?: string }).code === 'SQLITE_CONSTRAINT_PRIMARYKEY'
}

export interface CreatedSession {
  sessionId: string
  codeExpiresAt: number
  ttlSeconds: number
}

/**
 * 创建被拒的原因。路由层据此选错误码——**每一种都是不同的下一步动作**，不能合并。
 *
 * 🔴 `sid_taken` 与 `too_many_creations`（都是"稍后再试"）**必须分开**，理由不是分类癖：
 * 前者是**求助方自己换一个 sid 重试就能成功**（本地动作、立刻可做），后者是"过一会儿再来"。
 * 更要紧的是别把它并进 **409 `DEBUG_SESSION_TAKEN`** —— 那个码的含义是"这个会话已经被
 * 别人接手了"，用户动作是"去问求助方"；两者共用一个状态码，协助方(AI)会照着"已被接手"
 * 去处理一次 sid 撞车（§㉞：说了但说错了，比不说更贵）。
 */
export type CreateRejection = 'too_many_concurrent' | 'too_many_creations' | 'sid_taken'

export type JoinResult =
  | { ok: true; joinerToken: string; expiresAt: number; firstBind: boolean }
  | { ok: false; reason: 'not_found' | 'invalid_verifier' | 'taken' | 'locked' | 'expired' }

const B64URL_RE = /^[A-Za-z0-9_-]{43}$/

function hashVerifier(verifier: string): Buffer {
  return createHash('sha256').update(verifier, 'utf8').digest()
}

/** 常量时间比较两个哈希。**不要用 `===`**：长度相等的 Buffer 逐字节比较会在第一个不同
 * 字节处提前返回，把"前缀对了多少"编码进耗时——verifier 是 125 bit 的秘密，不该给出
 * 这个旁路。 */
function hashesEqual(a: Buffer, b: Buffer): boolean {
  return a.length === b.length && timingSafeEqual(a, b)
}

export interface DebugSessionRegistryOptions {
  /** 时间源，可注入（测试要精确跨过 10 分钟/1 小时这些窗口，不能真的等）。 */
  now?: () => number
  /** 仅测试用：每次转发字节时回调。**生产不传**。 */
  onBytes?: (obs: ByteObservation) => void
  /** 停掉内部计时器。唯一调用点是 `close()`；测试必须调，否则定时器会跨用例互相影响。 */
  tickIntervalMs?: number
}

export class DebugSessionRegistry {
  private readonly db: Db
  private readonly now: () => number
  private readonly onBytes: ((obs: ByteObservation) => void) | undefined
  private readonly sessions = new Map<string, Session>()
  /** 同一 project token 每小时创建次数（§7.5：20/小时）。 */
  private readonly createLimiter: RateLimiter
  /** 同一会话每分钟协助方连接数（§7.5：120/分钟）。key = sid。 */
  private readonly connLimiter: RateLimiter
  private readonly timer: NodeJS.Timeout

  constructor(db: Db, options: DebugSessionRegistryOptions = {}) {
    this.db = db
    this.now = options.now ?? systemNow
    this.onBytes = options.onBytes
    this.createLimiter = new FixedWindowCounter({ limit: 20, windowMs: 60 * 60 * 1000, now: this.now })
    this.connLimiter = new FixedWindowCounter({ limit: 120, windowMs: 60 * 1000, now: this.now })
    // 🔴 **`unref()` 不是可选的**：manager 的测试会在同一个进程里创建多个 registry
    // （每个 createApp 一个），没有 unref 的话，每个都留下一个跑着的定时器，
    // vitest 会因为"还有活句柄"而不退出/报 open handle。生产上 HTTP server 持有事件循环，
    // unref 不影响 TTL 到点该发的通知。
    this.timer = setInterval(() => this.tick(), options.tickIntervalMs ?? 1000)
    this.timer.unref()
  }

  /** 停掉计时器。测试必须在 afterEach 里调；生产上进程退出时自然结束。 */
  close(): void {
    clearInterval(this.timer)
  }

  // ─── 创建 ───

  /**
   * 创建会话（§7.1 `POST /v1/debug/sessions`）。
   *
   * 上限（§7.5）：**并发会话 3**、**创建 20 次/小时**。
   *
   * 🔴 **两条闸的维度【不同】，这是刻意的**（2026-09-16 按 reviewer 阶段 2 的 m1 把它写明）：
   *
   * | 闸 | 键 | 理由 |
   * |---|---|---|
   * | 并发会话 3 | **projectId** | 它护的是"这台机器上同时开着几个求助会话"这个**资源**事实——一个项目开 3 个会话就是 3 份 daemon 侧的执行额度与连接，跟用哪个 token 发起无关 |
   * | 创建 20/小时 | **tokenId** | 它护的是"**某个凭据**在刷接口"，那是凭据维度的事（§7.5 原文写的也是"同一 project token 创建次数"） |
   *
   * ⚠️ 并发那一档比 §7.5 原文（"同一 **project token** 并发会话 3"）**更严**：同一个项目下
   * 多个 token 共享这 3 个名额。文档已按实现改（我这次一并改了 §7.5 那格）。
   * **收严而非放宽**的方向是安全的，但"文档写 token、代码按 project"这种事必须对齐其一，
   * 否则下一个人照文档去写用例，会写出一条**分不出这两个维度**的测试（§118：另一种同样
   * 合理的实现也能通过）。承重的判别用例见
   * `同一个项目下不同 token 共享并发名额（维度是 project，不是 token）`。
   *
   * 并发数直接从内存里的活会话数算——它就是"并发会话"的定义，不需要另立一个计数器
   * （两个计数来源会漂移，而漂移的后果是"限流偶尔放过/偶尔误杀"，两件都很难查）。
   */
  create(input: CreateSessionInput): CreatedSession | CreateRejection {
    if (!B64URL_RE.test(input.joinVerifier)) {
      // verifier 的形态在 schema 层已经校验过（`debugJoinVerifier`）。走到这里说明有人从
      // 内部绕过了 schema——不是用户输入问题，是接线问题，直接抛而不是返回一个"拒绝码"。
      throw new Error(`joinVerifier 形态非法（应由 schema 层拦住）：${input.joinVerifier.length} 字符`)
    }
    if (!Number.isInteger(input.ttlSeconds) || input.ttlSeconds < MIN_TTL_SECONDS || input.ttlSeconds > MAX_TTL_SECONDS) {
      // 同上：范围校验在路由层（要返回 DEBUG_TTL_OUT_OF_RANGE），到这里仍越界说明接线错了。
      throw new Error(`ttlSeconds 越界（应由路由层拦住）：${input.ttlSeconds}`)
    }
    // 与上面 verifier 那条同一个形态（schema 层已校验，这里再断言一次）：sid 生成侧是**求助方**，
    // 而它会直接进主键与 URL 路径段，所以"从内部绕过 schema"这一档也必须当场抛。
    if (!/^[0-9A-HJKMNP-TV-Z]{6}$/.test(input.sid)) {
      throw new Error(`sid 形态非法（应由 schema 层拦住）：${input.sid.length} 字符`)
    }

    const concurrent = [...this.sessions.values()].filter(
      (s) => s.projectId === input.projectId && !s.ended,
    ).length
    if (concurrent >= 3) return 'too_many_concurrent'
    // 🔴 **唯一性检查必须在 `tryConsume` 之前**（活跃 + 历史，见 `sidAvailable`）：
    // `tryConsume` 是**扣配额**的动作，而撞车是"求助方换一个输入重发就能成功"的事
    // —— 给一次注定失败的尝试扣掉一小时 20 次里的一个名额，等于把本地就能解决的事
    // 变成"再等一小时"（§㉞：下一步动作给错了比不给更贵）。
    //
    // ⚠️ **这条顺序错了不会有任何东西报错**，只会在 client 那边表现为"重试几次之后
    // 忽然拿到 `DEBUG_RATE_LIMITED`（下一步是'等'）"，而真正该做的是"换一个 sid"。
    // 第一版的注释就写着"不该先扣配额"，而代码把它放在了后面（注释与代码相反，见
    // `create()` 的那次订正）。端点测试 `撞车不扣创建配额` 钉着这个顺序。
    if (!this.sidAvailable(input.sid)) return 'sid_taken'
    if (!this.createLimiter.tryConsume(input.createdByTokenId)) return 'too_many_creations'

    const t = this.now()
    const sid = input.sid
    const session: Session = {
      sid,
      projectId: input.projectId,
      createdByTokenId: input.createdByTokenId,
      hostLabel: input.hostLabel,
      clientVersion: input.clientVersion,
      ttlSeconds: input.ttlSeconds,
      createdAt: t,
      codeExpiresAt: t + CODE_TTL_MS,
      boundAt: null,
      verifierHash: hashVerifier(input.joinVerifier),
      joinerToken: null,
      boundSent: false,
      hostSocket: null,
      joinerConns: new Map(),
      execCount: 0,
      bytesHostToJoiner: 0,
      bytesJoinerToHost: 0,
      failedVerifierAttempts: 0,
      foreignJoinAttempts: 0,
      warnedFirst: false,
      warnedSecond: false,
      ended: false,
    }
    this.sessions.set(sid, session)

    // 库只是投影：插行失败不该让"内存里已经建好的会话"回滚（那会让调用方拿到错误、
    // 而会话其实活着）。记一条日志，继续。
    try {
      this.db
        .insert(debugSessions)
        .values({
          id: sid,
          projectId: input.projectId,
          createdByTokenId: input.createdByTokenId,
          hostLabel: input.hostLabel,
          clientVersion: input.clientVersion,
          ttlSeconds: input.ttlSeconds,
          createdAt: t,
          codeExpiresAt: session.codeExpiresAt,
        })
        .run()
    } catch (err) {
      // 🔴 **主键冲突要单独响**：`debug_sessions.id` 是主键，而这个 catch 是刻意宽的
      // （落库失败不该回滚内存里已经活着的会话）。如果冲突落进这条通用日志，现象会是
      // "创建返回成功、库里那一行却是**另一条**会话的"——因为 `endSession` 的 UPDATE 是
      // `where(id = sid)`，它会去改那条老行。上面已经查过历史行，所以走到这里只剩并发竞态；
      // 那种情况下把日志写成一句能直接照做的话，而不是一行看不出所以然的 `SQLITE_CONSTRAINT`。
      if (isPrimaryKeyConflict(err)) {
        console.error(
          `[debug-session] 会话 ${sid} 撞上了库里已有的主键（并发创建？）——内存里的会话照常可用，` +
            '但库里那一行属于另一条会话，事后按该 id 查会看到错的记录',
        )
      } else {
        console.error(`[debug-session] 会话 ${sid} 落库失败（内存里的会话不受影响）:`, err)
      }
    }

    return { sessionId: sid, codeExpiresAt: session.codeExpiresAt, ttlSeconds: input.ttlSeconds }
  }

  /**
   * 这个 sid 还能不能用（§5.1 的"唯一"）。
   *
   * 🔴 **判据是"所有历史行"，不只是活跃会话**——2026-09-16 reviewer 指出的这一格，
   * 它错得不会响：`debug_sessions.id` 是**主键**，而落库的 catch 是刻意宽的（见 create 的注释）。
   * 只查活跃会话时，一个与**已结束但行还在库里**的会话相同的 sid 会走完这条路：
   *   ① 内存照收（活跃表里没有它）；② insert 主键冲突被吞掉、调用方拿到成功；
   *   ③ 之后 `endSession` 的 UPDATE 按 id 命中**那条老行** ⇒ 新会话在库里从来没有过，
   *   而老行的 `end_reason` 被新会话覆盖。事后按 id 查会看到一条**看起来存在、实际属于别人**的记录。
   * ⇒ 判据取"历史 + 活跃"的并集：sid 一旦被用过就不再复用（6 位 = 30 bit，见下），
   *   撞了让求助方换一个重试（`sid_taken`），这条路径本地就能完成。
   *
   * **空间够不够**：32^6 = 2^30 ≈ 10.7 亿。已存在 N 行时单次撞车概率约 N/2^30
   * （N=10⁴ 时约十万分之一，N=10⁶ 时约千分之一），而重试是本地动作、成本近乎零
   * ⇒ 这个量级下没有任何理由去做更复杂的东西（比如把 sid 加长——那会改配对码格式，
   * 牵动两端与所有既有记录）。
   */
  private sidAvailable(sid: string): boolean {
    if (this.sessions.has(sid)) return false
    const hit = this.db.select({ id: debugSessions.id }).from(debugSessions).where(eq(debugSessions.id, sid)).get()
    return hit === undefined
  }

  // ─── 绑定与连接 ───

  private get(sid: string): Session | undefined {
    return this.sessions.get(sid)
  }

  /**
   * 该会话创建者的 project token id（没有这个会话 ⇒ null）。
   *
   * 给路由在 **WS 升级之前** 核对归属用：`attachHost` 要拿到 socket 才能调，而 socket 在
   * 升级成功之前不存在。两者是同一件事的两个时点，不是两份判据——`attachHost` 里那道检查
   * 仍然保留（它是权威的那道，这里只是为了让失败能变成一个**具体的 HTTP 状态码**，
   * 而不是一条被关掉的 WS）。
   */
  ownerTokenId(sid: string): string | null {
    return this.get(sid)?.createdByTokenId ?? null
  }

  /** 求助方连上常驻连接（§7.1 `GET …/host`）。返回该会话，调用方负责把它接进 WS 回调。 */
  attachHost(sid: string, tokenId: string, socket: DebugSocket): { ok: true } | { ok: false; reason: 'not_found' | 'forbidden' } {
    const session = this.get(sid)
    if (!session || session.ended) return { ok: false, reason: 'not_found' }
    // **必须是创建它的同一个 token**（§7.1）。另一个合法 project token 也不行：它不知道
    // 密钥，连上去只会拿到一屋子解不开的密文，但"别人能挂到我的会话上"本身就该在最外层挡掉。
    if (session.createdByTokenId !== tokenId) return { ok: false, reason: 'forbidden' }
    // 🔴 **重连时先关掉上一条**，否则会有两条活着的 socket 轮流收 `ttl_warning`/`closed`，
    // 而其中一条对端早就不知道去哪了（网络抖动后 daemon 重连是常态，不是异常）。
    // 关它会触发它的 `onClose` ⇒ `detachHost(sid, 旧 socket)` ⇒ 那里用**身份比较**挡住
    // "旧连接的 onClose 把新连接的会话结束掉"（见 detachHost 注释）。
    //
    // 🔴 **`session.hostSocket = socket` 必须排在 `previous.close()` 之前**（2026-09-16
    // 按 reviewer 阶段 2 的 m2 调整）。反过来的话，安全性就**不再来自那条身份比较、
    // 而是来自 `ws` 的 `close()` 恰好是异步回调**——`close()` 若同步触发 onClose，
    // `detachHost` 会看到 `hostSocket === previous`（还没被换掉）⇒ 身份比较**放行** ⇒
    // 把刚接管的新连接连会话一起结束。实测 `close()` 当前确实是异步的，所以今天的写法
    // 是安全的；但"安全来自身份比较"和"安全来自一个第三方库回调的时序"是两回事，
    // 后者下一个人读代码看不出来、改 `ws` 版本时也想不到（§109）。
    // 调换之后，无论 `close()` 同步还是异步，`detachHost` 看到的都已经是新 socket，
    // 身份比较必然拦住那次迟到的 onClose —— 安全性回到了**结构**里。
    // 先取出旧的、**立刻让新连接接管**，最后才关旧的。
    const previous = session.hostSocket
    session.hostSocket = socket
    if (previous && previous !== socket) {
      try {
        previous.close()
      } catch {
        /* 对端已经没了：这里失败不影响新连接接管 */
      }
    }
    return { ok: true }
  }
  /**
   * 协助方加入（§7.1 `GET …/join`）。
   *
   * 【未绑定时】首次 verifier 正确即绑定，生成 joinerToken 并通过 `bound` 控制帧下发。
   * 【已绑定时】verifier 仍然要正确（它是"知道这个码"的凭据），且 joinerToken 必须匹配
   * ——不匹配按 §7.1 回 409，同时给求助方发 `foreign_join_attempt`：那是"有人拿着码在试"
   * 的唯一可见信号，求助方看到它才可能意识到码外泄了。
   *
   * ⚠️ **IP 限流目前没实现，但理由要说准**（2026-09-16 按 reviewer 复核收窄）：已核实的是
   * 「manager 不读 `X-Forwarded-For`」以及「仓库内那一跳反代 `web-server/server.mjs`
   * 原样透传请求头、不加也不删 XFF」；**未核实**链路更上游（生产入口 Caddy，配置不在仓库里）
   * 是否加 XFF。⇒ 准确说法是"manager 当前不读 XFF ⇒ 暂时只按会话限流"，
   * **不是**"拿不到真实 IP ⇒ 只能这样"——前者接上就能做，后者是路线级否决（§116）。
   * ⇒ "同一 IP 30 次/分钟"这一档**没有实现**，当前生效的是
   * "同一会话 5 次错误 verifier 就锁定"（会话级，不依赖 IP）。这是文档 §15 明确给出的
   * 降级方案，不是遗漏。
   */
  joinSession(
    sid: string,
    verifier: string,
    joinerToken: string | null,
  ): JoinResult {
    const session = this.get(sid)
    if (!session || session.ended) return { ok: false, reason: 'not_found' }
    const t = this.now()
    if (session.boundAt === null && t >= session.codeExpiresAt) {
      this.endSession(sid, 'code_expired')
      return { ok: false, reason: 'expired' }
    }

    const provided = hashVerifier(verifier)
    if (!hashesEqual(provided, session.verifierHash)) {
      session.failedVerifierAttempts += 1
      if (session.failedVerifierAttempts >= MAX_FAILED_VERIFIER_ATTEMPTS) {
        // 锁定的动作是**结束会话**（§六 `code_locked`），不只是拒绝这一次——码已经被
        // 试了 5 次，继续留着它只会让下一分钟再多 5 次。
        this.persistFailedAttempts(session)
        this.endSession(sid, 'code_locked')
        return { ok: false, reason: 'locked' }
      }
      this.persistFailedAttempts(session)
      return { ok: false, reason: 'invalid_verifier' }
    }

    if (session.boundAt === null) {
      // 首次绑定：计时从这里开始（§六）。
      session.boundAt = t
      session.joinerToken = randomBytes(32).toString('base64url')
      this.persistBound(session)
      return {
        ok: true,
        joinerToken: session.joinerToken,
        expiresAt: t + session.ttlSeconds * 1000,
        firstBind: true,
      }
    }

    // 🔴 **`session.boundSent &&` 这个前置不是可省的，它关的是一个真实存在的窗口**
    // （2026-09-16 reviewer 阶段 2 复核实测，我据此补上）。
    //
    // 【它要关的窗口】绑定发生在 `joinSession` 里（`boundAt = t` + 生成令牌），而**令牌要等到
    // `attachJoiner` 才真正送达**（§7.1：joinSession 在 WS 升级【之前】就跑完了）。两者之间
    // 有一条升级可能**永远不完成**的缝：握手期断开、反代拒绝、客户端中止。
    // 一旦卡在那里，协助方手里没有令牌 ⇒ 它重试时**先撞这道闸**（路由每次 upgrade 之前必跑
    // `joinSession`，`routes/debug-sessions.ts`），拿到 409「已被别人接手」——
    // 而求助方那边 `peer_bound` 在绑定时就发了，界面显示"已连接"。**两端都错，且都不响。**
    //
    // 【为什么判据从 `boundAt` 改成 `boundSent`】`boundAt` 记的是"绑定了没"，
    // `boundSent` 记的是"**令牌送达了没**"——只有后者能回答"这次请求该不该按 taken 拒"：
    // 令牌还在路上时，同一个协助方（他知道码）重试必须放行，否则它就永远进不来了。
    //
    // 【为什么不是"干脆不判 taken"】正对照在测试里：**令牌送达之后**，第三方拿正确码来仍要被拒
    // （`foreign_join_attempt` 那条路径），否则"首个使用者绑定"（§16 验收用例）就不成立了。
    const token = session.joinerToken
    if (token === null) {
      // 🔴 走不到：`boundAt` 有值 ⇒ 上面那个分支必然已经生成过令牌（`joinSession` 是令牌
      // 唯一的产出点，而这个 `session` 是内存对象、不从库里重建）。
      // **写成显式报错而不是 `token!`**：`!` 会把"这条不变量被破坏了"降级成一个静默的
      // `undefined`，而那时 `joinerToken !== token` 恒真 ⇒ 所有协助方都被判 `taken`，
      // 症状是"码明明是对的却进不来"（§㊽：让不变量被破坏这件事当场响）。
      throw new Error(`debug session ${sid} 已绑定却没有 joinerToken —— 状态机被破坏了`)
    }
    if (session.boundSent && joinerToken !== token) {
      session.foreignJoinAttempts += 1
      this.persistForeignAttempts(session)
      // 求助方看到这条才知道"有人在拿我的码试"（§7.2）——它不含任何秘密，可以明文发。
      this.sendHostControl(session, { type: 'foreign_join_attempt', ip: null })
      return { ok: false, reason: 'taken' }
    }

    return {
      ok: true,
      joinerToken: token,
      expiresAt: session.boundAt + session.ttlSeconds * 1000,
      firstBind: false,
    }
  }

  /**
   * 协助方连接的**频率**准入（§7.5：同一会话 120/分钟）。
   *
   * 🔴 **它必须能在 WS 升级之前调**，所以从 `attachJoiner` 里拆了出来：§7.5 说超出时回
   * **429**，而连接一旦升了级就再也回不了 HTTP 状态码了（只能关掉 WS，而"被关掉的 WS"
   * 在协助方那边和"网络抖了一下"长得一模一样）。消费发生在准入这一刻，**配额是按尝试算的**：
   * 后面 attach 因为别的原因没成，这次配额也已经花掉——这个方向是安全的（只会更严）。
   */
  tryConsumeJoinerConn(sid: string): boolean {
    const session = this.get(sid)
    if (!session || session.ended) return false
    return this.connLimiter.tryConsume(sid)
  }

  /**
   * 协助方的一条连接上来了（通过校验与准入之后）。登记 connId → socket 用于路由，
   * 并向协助方发 `bound`（若令牌还没送达过）+ `ready`、向求助方发 `conn_opened`。
   *
   * **三条控制帧都在这里发**，不拆给路由：§67——同一个动作（发控制帧）有两个调用点，
   * 形态必须一致；路由只负责"决定这条连接许不许进来"，不认识控制帧长什么样。
   */
  attachJoiner(
    sid: string,
    connId: string,
    socket: DebugSocket,
  ): { ok: true } | { ok: false; reason: 'not_found' | 'too_many_connections' | 'duplicate_conn' } {
    const session = this.get(sid)
    if (!session || session.ended) return { ok: false, reason: 'not_found' }
    // 🔴 **同一枚 connId 已有连接在的时候必须拒绝，不能 `set` 覆盖**（2026-09-16 reviewer
    // 阶段 2 实测指出：`Map.set` 对已存在的 key 是**覆盖**）。
    //
    // 覆盖的后果是一条**静默半死的连接**：
    // ```
    // ① 同一条 connId 第一次 attach → ok      ② 第二次 attach → ok（表大小仍是 1，s1 被顶掉）
    // ③ s1 关掉（onClose 迟到）→ 求助方收到一条 conn_closed，表变空 —— 而 s2 还活着
    // ④ 求助方往这个 connId 发帧 → s2 收到 0 字节（静默丢弃），而 s2 自己仍能往求助方发
    // ```
    // ⇒ 一条**半死**的连接 + 一条**与实际不符**的 `conn_closed`，两端都不响。
    //
    // ⚠️ 这条不变量原先只写在 `detachJoiner` 的注释里（"同一 connId 不可能有两条并存的
    // 连接"），而**manager 侧没有任何东西在保证它**——§5.2 那句"求助方记录见过的 connId、
    // 重复的直接拒绝"说的是**求助方那一侧**，隔着两台机器。⇒ 现在这里有了机制（§109：
    // 一条靠约定的不变量，换成一个会当场拒绝的检查）。
    //
    // 触发前提是一个复用 connId 的客户端——官方 client 每条连接都新生成随机 16 字节，
    // 走不到；所以这条不是安全防线，是"让注释里那句不变量真的成立"。
    if (session.joinerConns.has(connId)) return { ok: false, reason: 'duplicate_conn' }
    // §7.5 的"并发 4"：它与 120/分钟互不蕴含（见 MAX_JOINER_CONNS 注释），是单独一道闸。
    if (session.joinerConns.size >= MAX_JOINER_CONNS) return { ok: false, reason: 'too_many_connections' }
    session.joinerConns.set(connId, socket)
    session.execCount += 1
    // 首次真正 attach 的连接负责送令牌。⚠️ 顺序是 `bound` 先于 `ready`：`ready` 的语义是
    // "可以开始发帧了"，而协助方在这之前必须先拿到令牌（否则它下一条连接就进不来了）。
    if (!session.boundSent && session.joinerToken !== null && session.boundAt !== null) {
      session.boundSent = true
      this.sendJoinerControl(socket, {
        type: 'bound',
        joinerToken: session.joinerToken,
        expiresAt: session.boundAt + session.ttlSeconds * 1000,
      })
    }
    this.sendJoinerControl(socket, { type: 'ready' })
    this.sendHostControl(session, { type: 'conn_opened', connId })
    return { ok: true }
  }

  /**
   * 协助方连接断开。
   *
   * ⚠️ **key 是 connId 而不是 socket**——与 `detachHost` 判据不同，这里是**故意的**：
   * 同一 connId 不可能有两条并存的连接（`attachJoiner` 现在**会拒绝重复的 connId**，
   * 不再靠 `Map.set` 覆盖），而 host 那条连接是"同一角色的第 N 次重连"，身份必须比。
   */
  detachJoiner(sid: string, connId: string): void {
    const session = this.get(sid)
    if (!session) return
    if (!session.joinerConns.delete(connId)) return
    this.sendHostControl(session, { type: 'conn_closed', connId })
    // 协助方单条连接断开**不结束会话**（§六：每条命令本来就是一个短连接）。
    this.persistCounters(session)
  }

  /**
   * 求助方的常驻连接断开（§7.1：断开视为求助方离开）。
   *
   * 🔴 **必须带 socket 做身份比较**：daemon 在网络抖动后会重连，`attachHost` 把
   * `hostSocket` 换成新的那条，而**旧那条的 `onClose` 还会在之后某一刻到达**。
   * 不带身份判断的话，那一次迟到的 onClose 会把已经被新连接接管的会话结束掉
   * ——现象是"求助方刚重连上，会话就变成 `host_ended` 结束了"，而两端的连接看起来都是好的。
   * （`routes/tunnel.ts` 对同一问题用的是同一个手法：`unregister(runnerId, session)`。）
   */
  detachHost(sid: string, socket: DebugSocket): void {
    const session = this.get(sid)
    if (!session || session.ended) return
    if (session.hostSocket !== socket) return
    this.endSession(sid, 'host_ended')
  }

  // ─── 字节转发 ───

  /**
   * 求助方发来一帧：`16B connId ‖ 8B 计数器 ‖ 密文`（§7.3）。
   *
   * **manager 只做两件事**：按前 16 字节找目标连接、把剩下的原样搬过去。它不解析计数器、
   * 不碰密文（那是端到端的事）。长度不足 24 字节的帧直接丢弃——不转发一段不完整的头，
   * 那会让对端在解密层看到"认证失败"，把一个链路问题诊断成安全问题。
   */
  routeFromHost(sid: string, bytes: Uint8Array): void {
    const session = this.get(sid)
    if (!session || session.ended) return
    if (bytes.length < 24) return
    const connId = Buffer.from(bytes.subarray(0, 16)).toString('hex')
    const target = session.joinerConns.get(connId)
    if (!target) return // 连接已经没了：静默丢弃，不做任何记录（记录会把 connId 之外的字节带进日志的风险）
    const payload = bytes.subarray(16)
    session.bytesHostToJoiner += payload.length
    this.onBytes?.({ direction: 'host_to_joiner', sid, connId, bytes: payload.length })
    target.send(payload)
  }

  /**
   * 协助方发来一帧：`8B 计数器 ‖ 密文`（§7.3）。manager 转发给求助方时**补上 16 字节 connId**。
   */
  routeFromJoiner(sid: string, connId: string, bytes: Uint8Array): void {
    const session = this.get(sid)
    if (!session || session.ended) return
    const host = session.hostSocket
    if (!host) return
    const connIdBytes = Buffer.from(connId, 'hex')
    if (connIdBytes.length !== 16) return
    const out = new Uint8Array(16 + bytes.length)
    out.set(connIdBytes, 0)
    out.set(bytes, 16)
    session.bytesJoinerToHost += bytes.length
    this.onBytes?.({ direction: 'joiner_to_host', sid, connId, bytes: bytes.length })
    host.send(out)
  }

  // ─── 结束 ───

  /** 求助方主动告知原因（§7.2 `ending`）。 */
  endByHost(sid: string, reason: DebugEndReason): void {
    this.endSession(sid, reason)
  }

  /**
   * 结束一个会话：通知两端、断开连接、更新库、从内存里清掉。
   *
   * **幂等**：会话可能同时被 TTL 和求助方的 `ending` 结束，第二次进来必须是空操作
   * （否则会重复发 `closed`，而对端收到两条 `closed` 时无法分辨"重复"和"又结束了一次"）。
   */
  endSession(sid: string, reason: DebugEndReason): void {
    const session = this.get(sid)
    if (!session || session.ended) return
    session.ended = true

    const endedAt = this.now()
    const closed = JSON.stringify({ type: 'closed', reason })
    try {
      session.hostSocket?.sendText(closed)
    } catch {
      // 对端已经断了：这里不能让它冒泡——结束流程还要继续把库更新掉。
    }
    for (const socket of session.joinerConns.values()) {
      try {
        socket.sendText(closed)
      } catch {
        /* 同上 */
      }
    }
    try {
      session.hostSocket?.close()
    } catch {
      /* 同上 */
    }
    for (const socket of session.joinerConns.values()) {
      try {
        socket.close()
      } catch {
        /* 同上 */
      }
    }
    session.joinerConns.clear()

    try {
      this.db
        .update(debugSessions)
        .set({
          endedAt,
          endReason: reason,
          execCount: session.execCount,
          bytesHostToJoiner: session.bytesHostToJoiner,
          bytesJoinerToHost: session.bytesJoinerToHost,
          failedVerifierAttempts: session.failedVerifierAttempts,
          foreignJoinAttempts: session.foreignJoinAttempts,
        })
        .where(eq(debugSessions.id, sid))
        .run()
    } catch (err) {
      console.error(`[debug-session] 会话 ${sid} 结束态落库失败:`, err)
    }

    this.sessions.delete(sid)
  }

  // ─── 计时 ───

  /**
   * 每秒跑一次：配对码过期、TTL 到点、两种 `ttl_warning`。
   *
   * `ttl_warning` 用**已发标记**而不是"剩余秒数正好等于 300"来判断：后者在
   * tick 抖动（事件循环被一次同步任务挡住几百毫秒）时会**整段跳过**，而"跳过一条提醒"
   * 和"还没到时间"在求助方那里长得一模一样（§㊟ 那一族）。
   */
  private tick(): void {
    const t = this.now()
    for (const session of [...this.sessions.values()]) {
      if (session.ended) continue
      if (session.boundAt === null) {
        if (t >= session.codeExpiresAt) this.endSession(session.sid, 'code_expired')
        continue
      }
      const expiresAt = session.boundAt + session.ttlSeconds * 1000
      const remaining = expiresAt - t
      if (remaining <= 0) {
        this.endSession(session.sid, 'ttl_expired')
        continue
      }
      if (!session.warnedSecond && remaining <= TTL_WARN_SECOND_MS) {
        session.warnedSecond = true
        this.sendHostControl(session, { type: 'ttl_warning', remainingSeconds: Math.ceil(remaining / 1000) })
      } else if (!session.warnedFirst && remaining <= TTL_WARN_FIRST_MS) {
        session.warnedFirst = true
        this.sendHostControl(session, { type: 'ttl_warning', remainingSeconds: Math.ceil(remaining / 1000) })
      }
    }
  }

  private sendHostControl(session: Session, frame: Record<string, unknown>): void {
    const socket = session.hostSocket
    if (!socket) return
    try {
      socket.sendText(JSON.stringify(frame))
    } catch {
      /* 对端断了：控制帧本来就是尽力而为，不因为它失败去结束会话 */
    }
  }

  /**
   * 给某一条**协助方连接**发控制帧。
   *
   * 与 `sendHostControl` 分开是因为目标来源不同：求助方是**每个会话一条**（从 session 取），
   * 协助方是**每条连接各一条**（socket 由调用方给）。合并成一个方法就要多一个
   * "给哪条"的参数，而两种取法在调用点上会长成同一副样子（§67 要避开的正是这个）。
   */
  private sendJoinerControl(socket: DebugSocket, frame: Record<string, unknown>): void {
    try {
      socket.sendText(JSON.stringify(frame))
    } catch {
      /* 同 sendHostControl：尽力而为 */
    }
  }

  // ─── 落库（只写元数据，永远不含 verifier / joinerToken / 帧内容） ───

  /** 绑定成功：`attachedHost` 与 `peer_bound` 都在这里落库（`bound_at` 是计时起点）。 */
  private persistBound(session: Session): void {
    this.sendHostControl(session, { type: 'peer_bound', joinerIp: null })
    try {
      this.db
        .update(debugSessions)
        .set({ boundAt: session.boundAt })
        .where(eq(debugSessions.id, session.sid))
        .run()
    } catch (err) {
      console.error(`[debug-session] 会话 ${session.sid} 绑定时刻落库失败:`, err)
    }
  }

  private persistFailedAttempts(session: Session): void {
    this.updateRow(session, { failedVerifierAttempts: session.failedVerifierAttempts })
  }

  private persistForeignAttempts(session: Session): void {
    this.updateRow(session, { foreignJoinAttempts: session.foreignJoinAttempts })
  }

  private persistCounters(session: Session): void {
    this.updateRow(session, {
      execCount: session.execCount,
      bytesHostToJoiner: session.bytesHostToJoiner,
      bytesJoinerToHost: session.bytesJoinerToHost,
    })
  }

  private updateRow(session: Session, values: Partial<typeof debugSessions.$inferInsert>): void {
    try {
      this.db.update(debugSessions).set(values).where(eq(debugSessions.id, session.sid)).run()
    } catch (err) {
      console.error(`[debug-session] 会话 ${session.sid} 计数落库失败:`, err)
    }
  }

  // ─── 给路由/测试用的只读视图 ───

  /** 活跃会话数（测试与诊断用）。 */
  get activeCount(): number {
    return this.sessions.size
  }

  /** 某个会话是否还活着（测试用）。 */
  isActive(sid: string): boolean {
    const s = this.get(sid)
    return s !== undefined && !s.ended
  }

  /** 某个会话当前登记的协助方连接数（测试用）。 */
  joinerConnCount(sid: string): number {
    return this.get(sid)?.joinerConns.size ?? 0
  }
}

/**
 * manager 启动时，把库里"没结束"的行补记为 `manager_restart`（§六 / §7.6）。
 *
 * 【为什么必须有这一步】那些行对应的会话随进程一起消失了（内存是真相源）。不补记的话，
 * 它们会永远停在"进行中"——**"manager 崩了导致会话中断"和"这个会话还在跑"在管理页上
 * 长得一模一样**，而前者需要人去告诉求助方"重新发起一次"。
 */
export function markOrphanedSessions(db: Db, at: number): number {
  const result = db
    .update(debugSessions)
    .set({ endedAt: at, endReason: 'manager_restart' })
    .where(isNull(debugSessions.endedAt))
    .run()
  return result.changes ?? 0
}
