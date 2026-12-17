// manager/src/lib/rate-limit.ts —— 固定窗口计数器（远程求助会话的限流，docs/design/36 §7.5）。
//
// 【为什么要有这个文件】manager/src 里此前没有任何通用限流组件：既有的"闸门"都是**并发
// 上限**（`DownloadSemaphore`、`tunnelRegistry` 管着的连接数），而求助会话要挡的东西里
// 有一半是**频率**（"同一 project token 每小时最多创建 20 次"、"同一会话每分钟最多 120 条
// 命令"），并发闸门表达不了它。
//
// 【为什么是固定窗口，不是滑动窗口/令牌桶】判据是**这个限流在防什么**：它防的是"有人
// （或某个写错的循环）把 manager 当免费资源刷"，不是"精确控制每秒流量"。对前者，固定窗口
// 够用，而且是这里唯一能把内存压成 O(1)/key 的做法（滑动窗口要存每个请求的时间戳）。
//
// ⚠️ **固定窗口的已知缺陷，写在这里以免下一个人以为它是精确的**：边界突发——同一个 key
// 在窗口末尾打满 limit 次、紧接着下个窗口开头再打满 limit 次，这 2×limit 次可以落在远小于
// 一个窗口的时间里。本场景可接受（429 是"稍后重试"，多放过一次不构成安全问题）。
// **如果哪天要拿它挡的东西变成"不能超发一次"（例如计费、资源配额），这个实现就是错的**，
// 那时候要换滑动窗口或令牌桶，不是把这里的数调小。
//
// 【内存】每个 key 一条记录，`sweep()` 按窗口惰性清理。**key 的数量由调用方的 key 空间
// 决定**（例如"按 project token"就是项目数），不是由请求量决定——所以不会被刷爆。
// ⚠️ 但如果哪天有人拿它按"每个 connId / 每个 IP"限流，key 空间就变成"外部可控 + 无上限"，
// 那时必须先给 `windows` 加上限或换成计数型结构。当前三个调用点的 key 都是有限集合。
//
// 【单实例假设】计数在进程内存里，manager 重启后清零。docs/design/36 §7.5 明确接受
// （"活跃会话和限流计数都放内存（manager 单实例），重启后清零，可以接受"）。**如果哪天
// manager 要水平扩容，这个文件是第一个失效的地方**——重启/多实例都会让实际速率变成 limit×N。

/** 计数器接口。抽出来是为了让注册表在测试里注入一个可控的实现（见 `debug-session-registry` 的构造参数）。 */
export interface RateLimiter {
  /** 消耗一次配额。返回 `true` = 放行，`false` = 超限（调用方负责回 429）。 */
  tryConsume(key: string): boolean
  /** 只读：这个 key 当前的窗口状态（不消耗配额）。给测试与诊断用。 */
  peek(key: string): { count: number; resetAt: number }
  /** 清空全部窗口。测试用——生产路径上没有调用点。 */
  reset(): void
}

export interface FixedWindowOptions {
  /** 窗口内允许的次数。 */
  limit: number
  /** 窗口长度（毫秒）。 */
  windowMs: number
  /**
   * 时间源。默认 `Date.now`。
   *
   * **必须可注入**：这些限流的窗口是分钟/小时级，测试不可能真的等一小时——不可注入的
   * 实现只能靠"把窗口调成 1 毫秒然后 sleep"这类脆弱写法，而那种测试在慢 CI 上会偶发失败
   * （本仓库已经有过"CI 上偶发、本机必过"的教训）。注入时钟让"跨窗口"这件事变成一行
   * `now += windowMs`。
   */
  now?: () => number
}

interface Window {
  count: number
  resetAt: number
}

export class FixedWindowCounter implements RateLimiter {
  private readonly limit: number
  private readonly windowMs: number
  private readonly now: () => number
  private readonly windows = new Map<string, Window>()
  /** 上次清扫时刻。**惰性清扫而不是定时器**：定时器要管生命周期（`unref`/`close`），
   * 而这个结构在测试里会被大量创建，留一个跑着的定时器会让测试进程挂住不退出。 */
  private lastSweepAt: number

  constructor(options: FixedWindowOptions) {
    if (!Number.isInteger(options.limit) || options.limit <= 0) {
      // 构造即校验：`limit: 0` 会让**每一次**调用都被拒（看着像"限流生效了"，实际是把
      // 功能整个关掉），这类错误只有在这里当场抛出来才是最响的。
      throw new Error(`FixedWindowCounter 的 limit 必须是正整数，收到 ${options.limit}`)
    }
    if (!Number.isInteger(options.windowMs) || options.windowMs <= 0) {
      throw new Error(`FixedWindowCounter 的 windowMs 必须是正整数，收到 ${options.windowMs}`)
    }
    this.limit = options.limit
    this.windowMs = options.windowMs
    this.now = options.now ?? Date.now
    this.lastSweepAt = this.now()
  }

  tryConsume(key: string): boolean {
    const t = this.now()
    this.sweep(t)
    const window = this.windows.get(key)
    if (!window || window.resetAt <= t) {
      // 新窗口（含"上一个窗口已过期"）：从 1 开始。
      this.windows.set(key, { count: 1, resetAt: t + this.windowMs })
      return true
    }
    if (window.count >= this.limit) return false
    window.count += 1
    return true
  }

  peek(key: string): { count: number; resetAt: number } {
    const t = this.now()
    const window = this.windows.get(key)
    if (!window || window.resetAt <= t) return { count: 0, resetAt: t + this.windowMs }
    return { count: window.count, resetAt: window.resetAt }
  }

  reset(): void {
    this.windows.clear()
    this.lastSweepAt = this.now()
  }

  /**
   * 清掉已过期的窗口。
   *
   * **每个窗口周期最多扫一次**（不是每次调用都扫）：每次调用都遍历整个 Map 会让一个
   * O(1) 的操作变成 O(keys)，而限流是**热路径**（每条命令、每次 join 都要过）。
   */
  private sweep(t: number): void {
    if (t - this.lastSweepAt < this.windowMs) return
    this.lastSweepAt = t
    for (const [key, window] of this.windows) {
      if (window.resetAt <= t) this.windows.delete(key)
    }
  }

  /** 当前在册的 key 数。给测试验证"过期窗口真的被清掉了"，不暴露内部 Map。 */
  get liveKeyCount(): number {
    return this.windows.size
  }
}
