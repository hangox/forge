// manager/src/lib/webhook-dispatcher.ts
//
// Webhook 异步投递引擎（docs/design/46 §3.1 / §5.1 / §6.3）：
//   - 有界内存队列（上限 200）+ 并发执行池（上限 4），绝不阻塞心跳/状态机主路径；
//   - 单次请求 10s 超时、`redirect: 'error'`、流式响应截断（读入上限 64 KB、存库前 500 字符）；
//   - 指数退避重试（2s → 10s → 30s，最多 3 次重试），仅对网络错误/5xx/408/429/IM 限流码重试；
//   - 统一脱敏错误信息中的所有 URL query 与路径 token；
//   - 每次定时器均调用 `.unref()` 并在回调内校验 `closed` 与 `db.$client.open`，避免测试泄漏。

import { createHash } from 'node:crypto'
import { and, asc, desc, eq, lt, notInArray } from 'drizzle-orm'
import type { Db } from '../db/client.ts'
import { alertSubscriptions, webhookDeliveries, webhookTargets } from '../db/schema.ts'
import { newWebhookDeliveryId } from './id.ts'
import { now as systemNow } from './time.ts'
import {
  formatPopoAppMessageBody,
  formatPopoSubscriptionVerifyBody,
  formatWebhookRequest,
  isPopoGroupReceiver,
  isPopoTokenExpiredResponse,
  parsePopoAppReceivers,
  redactUrlsInText,
  verifyWebhookResponse,
  type AlertEvent,
  type WebhookFormat,
} from './webhook-formatters.ts'

export const DEFAULT_WEBHOOK_QUEUE_CAPACITY = 200
export const DEFAULT_WEBHOOK_CONCURRENCY = 4
export const DEFAULT_WEBHOOK_TIMEOUT_MS = 10_000
export const DEFAULT_WEBHOOK_RETRY_DELAYS_MS = [2_000, 10_000, 30_000] as const
export const MAX_WEBHOOK_RESPONSE_BYTES = 64 * 1024
export const MAX_RESPONSE_SNIPPET_CHARS = 500
export const DELIVERY_RETENTION_MS = 30 * 24 * 60 * 60 * 1000
export const DELIVERY_MAX_ROWS = 5_000

export type EnqueueAlertInput = Omit<AlertEvent, 'deliveryId'> & {
  /** 仅 `runner.fault` 用于目标级冷却隔离（例如 `'RUNNER_RESTARTED'` / `'SOFT_DEMOTED'`）。 */
  faultKind?: string
}

export interface WebhookDispatcherOptions {
  fetchFn?: typeof fetch
  timeoutMs?: number
  retryDelaysMs?: readonly number[]
  maxQueueSize?: number
  concurrency?: number
  now?: () => number
}

export interface SendTestResult {
  deliveryId: string
  ok: boolean
  httpStatus: number | null
  durationMs: number
  errorMessage: string | null
  responseSnippet: string | null
}

interface QueuedTask {
  deliveryId: string
  targetId: string
  format: WebhookFormat
  url: string
  appKey: string | null
  receiver: string | null
  cardTemplateId: string | null
  secret: string | null
  event: AlertEvent
  attemptIndex: number
}

const POPO_TOKEN_RETRYABLE_ERRCODES = new Set([-1, 408, 416, 480])
const POPO_TOKEN_REFRESH_MARGIN_MS = 5 * 60 * 1000
const POPO_TOKEN_FALLBACK_TTL_MS = 23 * 60 * 60 * 1000

interface CachedPopoToken {
  accessToken: string
  expiresAt: number
}

interface HttpAttemptOutcome {
  ok: boolean
  retryable: boolean
  httpStatus: number | null
  durationMs: number
  errorMessage: string | null
  responseSnippet: string | null
}

function isDbOpen(db: Db): boolean {
  try {
    return db.$client.open
  } catch {
    return false
  }
}

async function readResponseTextBounded(res: Response, maxBytes: number): Promise<string> {
  if (!res.body) {
    const text = await res.text()
    return text.slice(0, maxBytes)
  }
  const reader = res.body.getReader()
  const chunks: Uint8Array[] = []
  let total = 0
  try {
    while (total < maxBytes) {
      const { done, value } = await reader.read()
      if (done) break
      if (!value || value.byteLength === 0) continue
      const remaining = maxBytes - total
      if (value.byteLength > remaining) {
        chunks.push(value.subarray(0, remaining))
        total += remaining
        await reader.cancel().catch(() => {})
        break
      }
      chunks.push(value)
      total += value.byteLength
    }
  } finally {
    reader.releaseLock()
  }
  const decoder = new TextDecoder('utf-8', { fatal: false })
  return decoder.decode(Buffer.concat(chunks))
}

export class WebhookDispatcher {
  private readonly db: Db
  private readonly fetchFn: typeof fetch
  private readonly timeoutMs: number
  private readonly retryDelaysMs: readonly number[]
  private readonly maxQueueSize: number
  private readonly concurrency: number
  private readonly now: () => number

  private readonly queue: QueuedTask[] = []
  private readonly retryTimers = new Set<NodeJS.Timeout>()
  private readonly lastFaultSentAtByTargetKey = new Map<string, number>()
  private readonly popoTokenCache = new Map<string, CachedPopoToken>()
  private readonly drainWaiters: Array<() => void> = []
  private activeWorkers = 0
  private closed = false

  constructor(db: Db, options: WebhookDispatcherOptions = {}) {
    this.db = db
    this.fetchFn = options.fetchFn ?? fetch
    this.timeoutMs = options.timeoutMs ?? DEFAULT_WEBHOOK_TIMEOUT_MS
    this.retryDelaysMs = options.retryDelaysMs ?? DEFAULT_WEBHOOK_RETRY_DELAYS_MS
    this.maxQueueSize = options.maxQueueSize ?? DEFAULT_WEBHOOK_QUEUE_CAPACITY
    this.concurrency = options.concurrency ?? DEFAULT_WEBHOOK_CONCURRENCY
    this.now = options.now ?? systemNow
  }

  /** 查找当前首个可用（已启用且含完整凭据）的 POPO 应用机器人作为个人订阅发信通道。 */
  findActivePopoAppBot(): typeof webhookTargets.$inferSelect | null {
    if (!isDbOpen(this.db)) return null
    const rows = this.db
      .select()
      .from(webhookTargets)
      .where(and(eq(webhookTargets.format, 'popo_app'), eq(webhookTargets.enabled, true)))
      .orderBy(asc(webhookTargets.createdAt), asc(webhookTargets.id))
      .all()
    return rows.find((r) => Boolean(r.appKey?.trim() && r.secret?.trim())) ?? null
  }

  private matchesFilterAndCooldown(
    subKey: string,
    events: readonly string[],
    runnerTagsFilter: readonly string[],
    cooldownSeconds: number,
    input: EnqueueAlertInput,
  ): boolean {
    if (!events.includes(input.event)) return false
    if (runnerTagsFilter.length > 0) {
      if (!input.runner) return false
      const matchedTag = runnerTagsFilter.some((tag) => input.runner!.tags.includes(tag))
      if (!matchedTag) return false
    }
    if (input.event === 'runner.fault' && input.runner && input.faultKind && cooldownSeconds > 0) {
      const cooldownKey = `${subKey}:${input.runner.id}:${input.faultKind}`
      const lastSentAt = this.lastFaultSentAtByTargetKey.get(cooldownKey)
      if (lastSentAt !== undefined && input.occurredAt - lastSentAt < cooldownSeconds * 1000) {
        return false
      }
      this.lastFaultSentAtByTargetKey.set(cooldownKey, input.occurredAt)
    }
    return true
  }

  private enqueueSingleDelivery(
    spec: {
      targetId: string
      targetNameSnapshot: string
      format: WebhookFormat
      url: string
      appKey: string | null
      receiver: string | null
      cardTemplateId: string | null
      secret: string | null
    },
    input: EnqueueAlertInput,
    createdAt: number,
  ): string {
    const deliveryId = newWebhookDeliveryId()
    const event: AlertEvent = {
      deliveryId,
      event: input.event,
      severity: input.severity,
      occurredAt: input.occurredAt,
      summary: input.summary,
      runner: input.runner,
      details: input.details,
      links: input.links,
    }

    const payloadJson =
      spec.format === 'popo_app'
        ? JSON.stringify(formatPopoAppMessageBody(event, spec.receiver ?? '', spec.cardTemplateId))
        : JSON.stringify(event)

    this.db
      .insert(webhookDeliveries)
      .values({
        id: deliveryId,
        targetId: spec.targetId,
        targetNameSnapshot: spec.targetNameSnapshot,
        targetFormatSnapshot: spec.format,
        eventType: input.event,
        runnerId: input.runner?.id ?? null,
        runnerNameSnapshot: input.runner?.name ?? null,
        status: 'pending',
        attemptCount: 0,
        payloadJson,
        createdAt,
      })
      .run()

    this.pushTask({
      deliveryId,
      targetId: spec.targetId,
      format: spec.format,
      url: spec.url,
      appKey: spec.appKey,
      receiver: spec.receiver,
      cardTemplateId: spec.cardTemplateId,
      secret: spec.secret,
      event,
      attemptIndex: 0,
    })
    return deliveryId
  }

  /** 将告警事件按启用目标（含 POPO 应用机器人多接收人）与个人订阅规则异步入队；绝不阻塞调用方。 */
  enqueue(input: EnqueueAlertInput): string[] {
    if (this.closed || !isDbOpen(this.db)) return []

    const targets = this.db
      .select()
      .from(webhookTargets)
      .where(eq(webhookTargets.enabled, true))
      .orderBy(asc(webhookTargets.createdAt), asc(webhookTargets.id))
      .all()

    const deliveryIds: string[] = []
    const t = this.now()
    let activeBot: typeof webhookTargets.$inferSelect | null = null

    for (const target of targets) {
      if (target.format === 'popo_app') {
        if (!activeBot && target.appKey?.trim() && target.secret?.trim()) {
          activeBot = target
        }
        const receivers = parsePopoAppReceivers(target.receiver)
        // receiver 留空表示该机器人仅用作个人自助订阅发信通道，跳过固定推送。
        if (receivers.length === 0) continue
        if (!this.matchesFilterAndCooldown(target.id, target.events, target.runnerTagsFilter, target.cooldownSeconds, input)) {
          continue
        }
        for (const receiver of receivers) {
          deliveryIds.push(
            this.enqueueSingleDelivery(
              {
                targetId: target.id,
                targetNameSnapshot: target.name,
                format: 'popo_app',
                url: target.url,
                appKey: target.appKey,
                receiver,
                cardTemplateId: target.cardTemplateId,
                secret: target.secret,
              },
              input,
              t,
            ),
          )
        }
        continue
      }

      if (!this.matchesFilterAndCooldown(target.id, target.events, target.runnerTagsFilter, target.cooldownSeconds, input)) {
        continue
      }
      deliveryIds.push(
        this.enqueueSingleDelivery(
          {
            targetId: target.id,
            targetNameSnapshot: target.name,
            format: target.format,
            url: target.url,
            appKey: target.appKey,
            receiver: target.receiver,
            cardTemplateId: target.cardTemplateId,
            secret: target.secret,
          },
          input,
          t,
        ),
      )
    }

    if (activeBot) {
      const subs = this.db.select().from(alertSubscriptions).where(eq(alertSubscriptions.enabled, true)).all()
      for (const sub of subs) {
        if (!this.matchesFilterAndCooldown(sub.id, sub.events, sub.runnerTagsFilter, sub.cooldownSeconds, input)) {
          continue
        }
        const isGroup = isPopoGroupReceiver(sub.email)
        deliveryIds.push(
          this.enqueueSingleDelivery(
            {
              targetId: sub.id,
              targetNameSnapshot: `${isGroup ? '群订阅' : '个人订阅'} · ${sub.email}`,
              format: 'popo_app',
              url: activeBot.url,
              appKey: activeBot.appKey,
              receiver: sub.email,
              cardTemplateId: activeBot.cardTemplateId,
              secret: activeBot.secret,
            },
            input,
            t,
          ),
        )
      }
    }

    return deliveryIds
  }

  /** 同步发送一条 `webhook.test` 测试通知（不走退避重试，支持 `popo_app` 多接收人逐一测试与审计）。 */
  async sendTest(targetId: string, manageUrl: string | null = null): Promise<SendTestResult | null> {
    if (this.closed || !isDbOpen(this.db)) return null

    const target = this.db.select().from(webhookTargets).where(eq(webhookTargets.id, targetId)).get()
    if (!target) return null

    if (target.format === 'popo_app') {
      const receivers = parsePopoAppReceivers(target.receiver)
      if (receivers.length === 0) {
        const deliveryId = newWebhookDeliveryId()
        const t = this.now()
        const msg = '该 POPO 应用机器人未配置固定接收目标（仅用于个人自助订阅发信）；请到个人订阅页测试推送'
        this.db
          .insert(webhookDeliveries)
          .values({
            id: deliveryId,
            targetId: target.id,
            targetNameSnapshot: target.name,
            targetFormatSnapshot: 'popo_app',
            eventType: 'webhook.test',
            runnerId: null,
            runnerNameSnapshot: null,
            status: 'failed',
            attemptCount: 1,
            httpStatus: null,
            durationMs: 0,
            errorMessage: msg,
            responseSnippet: null,
            payloadJson: JSON.stringify({ event: 'webhook.test', receiver: null, note: 'subscription-only bot' }),
            createdAt: t,
            completedAt: t,
          })
          .run()
        return {
          deliveryId,
          ok: false,
          httpStatus: null,
          durationMs: 0,
          errorMessage: msg,
          responseSnippet: null,
        }
      }

      const results: SendTestResult[] = []
      for (const receiver of receivers) {
        results.push(
          await this.sendSingleTest({
            targetId: target.id,
            targetNameSnapshot: target.name,
            format: 'popo_app',
            url: target.url,
            appKey: target.appKey,
            receiver,
            cardTemplateId: target.cardTemplateId,
            secret: target.secret,
            summary: `Webhook 连通性测试：${target.name}`,
            details: {
              targetId: target.id,
              targetName: target.name,
              format: target.format,
              receiver,
            },
            manageUrl,
          }),
        )
      }
      const failed = results.find((r) => !r.ok)
      if (!failed) return results[results.length - 1]!
      return {
        ...failed,
        errorMessage:
          results.length > 1
            ? `部分接收人发送失败（${results.filter((r) => !r.ok).length}/${results.length}）：${failed.errorMessage ?? '未知错误'}`
            : failed.errorMessage,
      }
    }

    return this.sendSingleTest({
      targetId: target.id,
      targetNameSnapshot: target.name,
      format: target.format,
      url: target.url,
      appKey: target.appKey,
      receiver: target.receiver,
      cardTemplateId: target.cardTemplateId,
      secret: target.secret,
      summary: `Webhook 连通性测试：${target.name}`,
      details: {
        targetId: target.id,
        targetName: target.name,
        format: target.format,
      },
      manageUrl,
    })
  }

  /** 向指定邮箱发送个人订阅确认 Magic Link 卡片（不在审计库写入明文 token）。 */
  async sendPopoSubscriptionVerifyLink(
    email: string,
    manageUrlWithToken: string,
    expiresMinutes: number,
  ): Promise<SendTestResult> {
    const bot = this.findActivePopoAppBot()
    const deliveryId = newWebhookDeliveryId()
    const t = this.now()
    if (!bot) {
      return {
        deliveryId,
        ok: false,
        httpStatus: null,
        durationMs: 0,
        errorMessage: '管理员尚未配置启用的 POPO 应用机器人，暂无法发送验证卡片',
        responseSnippet: null,
      }
    }

    const sendBody = JSON.stringify(
      formatPopoSubscriptionVerifyBody({
        receiver: email,
        templateUuid: bot.cardTemplateId,
        manageUrl: manageUrlWithToken,
        expiresMinutes,
        deliveryId,
      }),
    )
    const redactedManageUrl = redactUrlsInText(manageUrlWithToken)
    const auditPayloadJson = JSON.stringify(
      formatPopoSubscriptionVerifyBody({
        receiver: email,
        templateUuid: bot.cardTemplateId,
        manageUrl: redactedManageUrl,
        expiresMinutes,
        deliveryId,
      }),
    )

    if (isDbOpen(this.db)) {
      this.db
        .insert(webhookDeliveries)
        .values({
          id: deliveryId,
          targetId: `sub_verify:${email}`,
          targetNameSnapshot: `订阅验证 · ${email}`,
          targetFormatSnapshot: 'popo_app',
          eventType: 'webhook.test',
          runnerId: null,
          runnerNameSnapshot: null,
          status: 'pending',
          attemptCount: 0,
          payloadJson: auditPayloadJson,
          createdAt: t,
        })
        .run()
    }

    const outcome = await this.postPopoAppPayload(bot.url, bot.appKey, bot.secret, sendBody)
    const completedAt = this.now()
    if (isDbOpen(this.db)) {
      this.db
        .update(webhookDeliveries)
        .set({
          status: outcome.ok ? 'succeeded' : 'failed',
          attemptCount: 1,
          httpStatus: outcome.httpStatus,
          durationMs: outcome.durationMs,
          errorMessage: outcome.errorMessage,
          responseSnippet: outcome.responseSnippet,
          completedAt,
        })
        .where(eq(webhookDeliveries.id, deliveryId))
        .run()
    }

    return {
      deliveryId,
      ok: outcome.ok,
      httpStatus: outcome.httpStatus,
      durationMs: outcome.durationMs,
      errorMessage: outcome.errorMessage,
      responseSnippet: outcome.responseSnippet,
    }
  }

  /** 向已订阅同事发送一条个人订阅测试卡片（经激活中的 POPO 应用机器人直发）。 */
  async sendPopoSubscriptionTest(
    sub: { id: string; email: string; events: readonly string[]; runnerTagsFilter: readonly string[] },
    manageUrl: string | null = null,
  ): Promise<SendTestResult> {
    const bot = this.findActivePopoAppBot()
    if (!bot) {
      return {
        deliveryId: newWebhookDeliveryId(),
        ok: false,
        httpStatus: null,
        durationMs: 0,
        errorMessage: '管理员尚未配置启用的 POPO 应用机器人，暂无法发送测试卡片',
        responseSnippet: null,
      }
    }

    const tagsLabel = sub.runnerTagsFilter.length > 0 ? sub.runnerTagsFilter.join(', ') : '全部 Runner'
    const isGroup = isPopoGroupReceiver(sub.email)
    return this.sendSingleTest({
      targetId: sub.id,
      targetNameSnapshot: `${isGroup ? '群订阅' : '个人订阅'} · ${sub.email}`,
      format: 'popo_app',
      url: bot.url,
      appKey: bot.appKey,
      receiver: sub.email,
      cardTemplateId: bot.cardTemplateId,
      secret: bot.secret,
      summary: isGroup ? `群聊告警订阅测试通知（群 ${sub.email}）` : `个人告警订阅测试通知（${sub.email}）`,
      details: {
        [isGroup ? '订阅群号' : '订阅账号']: sub.email,
        订阅事件数: `${sub.events.length} 项`,
        标签范围: tagsLabel,
      },
      manageUrl,
    })
  }

  private async sendSingleTest(spec: {
    targetId: string
    targetNameSnapshot: string
    format: WebhookFormat
    url: string
    appKey: string | null
    receiver: string | null
    cardTemplateId: string | null
    secret: string | null
    summary: string
    details: Record<string, unknown>
    manageUrl: string | null
  }): Promise<SendTestResult> {
    const deliveryId = newWebhookDeliveryId()
    const t = this.now()
    const event: AlertEvent = {
      deliveryId,
      event: 'webhook.test',
      severity: 'info',
      occurredAt: t,
      summary: spec.summary,
      runner: null,
      details: spec.details,
      links: { runnerUrl: null, manageUrl: spec.manageUrl },
    }

    const payloadJson =
      spec.format === 'popo_app'
        ? JSON.stringify(formatPopoAppMessageBody(event, spec.receiver ?? '', spec.cardTemplateId))
        : JSON.stringify(event)

    this.db
      .insert(webhookDeliveries)
      .values({
        id: deliveryId,
        targetId: spec.targetId,
        targetNameSnapshot: spec.targetNameSnapshot,
        targetFormatSnapshot: spec.format,
        eventType: event.event,
        runnerId: null,
        runnerNameSnapshot: null,
        status: 'pending',
        attemptCount: 0,
        payloadJson,
        createdAt: t,
      })
      .run()

    const outcome = await this.performDeliveryRequest({
      format: spec.format,
      url: spec.url,
      appKey: spec.appKey,
      receiver: spec.receiver,
      cardTemplateId: spec.cardTemplateId,
      secret: spec.secret,
      event,
    })
    const completedAt = this.now()
    if (isDbOpen(this.db)) {
      this.db
        .update(webhookDeliveries)
        .set({
          status: outcome.ok ? 'succeeded' : 'failed',
          attemptCount: 1,
          httpStatus: outcome.httpStatus,
          durationMs: outcome.durationMs,
          errorMessage: outcome.errorMessage,
          responseSnippet: outcome.responseSnippet,
          completedAt,
        })
        .where(eq(webhookDeliveries.id, deliveryId))
        .run()
    }

    return {
      deliveryId,
      ok: outcome.ok,
      httpStatus: outcome.httpStatus,
      durationMs: outcome.durationMs,
      errorMessage: outcome.errorMessage,
      responseSnippet: outcome.responseSnippet,
    }
  }

  /** 清理超过 30 天或超出 5,000 条上限的历史投递记录。 */
  sweepOldDeliveries(t = this.now()): number {
    if (!isDbOpen(this.db)) return 0
    const cutoff = t - DELIVERY_RETENTION_MS
    let deleted = this.db.delete(webhookDeliveries).where(lt(webhookDeliveries.createdAt, cutoff)).run().changes

    const keepRows = this.db
      .select({ id: webhookDeliveries.id })
      .from(webhookDeliveries)
      .orderBy(desc(webhookDeliveries.createdAt), desc(webhookDeliveries.id))
      .limit(DELIVERY_MAX_ROWS)
      .all()

    if (keepRows.length >= DELIVERY_MAX_ROWS) {
      const keepIds = keepRows.map((r) => r.id)
      deleted += this.db
        .delete(webhookDeliveries)
        .where(notInArray(webhookDeliveries.id, keepIds))
        .run().changes
    }
    return deleted
  }

  /** 等待当前队列与在途请求全部排空（主要用于测试验证）。 */
  async flush(): Promise<void> {
    if (this.queue.length === 0 && this.activeWorkers === 0) return
    await new Promise<void>((resolve) => {
      this.drainWaiters.push(resolve)
    })
  }

  /** 测试清理或进程关闭时取消全部挂起的重试定时器并清空待发队列。 */
  close(): void {
    this.closed = true
    this.queue.length = 0
    for (const timer of this.retryTimers) {
      clearTimeout(timer)
    }
    this.retryTimers.clear()
    this.notifyIfDrained()
  }

  private pushTask(task: QueuedTask): void {
    if (this.queue.length >= this.maxQueueSize) {
      const dropped = this.queue.shift()
      if (dropped) {
        console.error(
          `[webhook] 投递队列已满（上限=${this.maxQueueSize}），丢弃最旧待发任务 deliveryId=${dropped.deliveryId} event=${dropped.event.event}`,
        )
        if (isDbOpen(this.db)) {
          this.db
            .update(webhookDeliveries)
            .set({
              status: 'failed',
              errorMessage: 'Webhook 投递队列已满，任务被丢弃',
              completedAt: this.now(),
            })
            .where(eq(webhookDeliveries.id, dropped.deliveryId))
            .run()
        }
      }
    }
    this.queue.push(task)
    this.pump()
  }

  private pump(): void {
    if (this.closed) return
    while (this.activeWorkers < this.concurrency && this.queue.length > 0) {
      const task = this.queue.shift()!
      this.activeWorkers += 1
      void this.runTask(task).finally(() => {
        this.activeWorkers -= 1
        this.pump()
        this.notifyIfDrained()
      })
    }
  }

  private notifyIfDrained(): void {
    if (this.queue.length === 0 && this.activeWorkers === 0) {
      while (this.drainWaiters.length > 0) {
        const resolve = this.drainWaiters.shift()
        resolve?.()
      }
    }
  }

  private async runTask(task: QueuedTask): Promise<void> {
    if (this.closed || !isDbOpen(this.db)) return

    const attemptCount = task.attemptIndex + 1
    const outcome = await this.performDeliveryRequest({
      format: task.format,
      url: task.url,
      appKey: task.appKey,
      receiver: task.receiver,
      cardTemplateId: task.cardTemplateId,
      secret: task.secret,
      event: task.event,
    })
    if (this.closed || !isDbOpen(this.db)) return

    if (outcome.ok) {
      this.db
        .update(webhookDeliveries)
        .set({
          status: 'succeeded',
          attemptCount,
          httpStatus: outcome.httpStatus,
          durationMs: outcome.durationMs,
          errorMessage: null,
          responseSnippet: outcome.responseSnippet,
          completedAt: this.now(),
        })
        .where(eq(webhookDeliveries.id, task.deliveryId))
        .run()
      return
    }

    const canRetry = outcome.retryable && task.attemptIndex < this.retryDelaysMs.length
    if (canRetry) {
      this.db
        .update(webhookDeliveries)
        .set({
          attemptCount,
          httpStatus: outcome.httpStatus,
          durationMs: outcome.durationMs,
          errorMessage: outcome.errorMessage,
          responseSnippet: outcome.responseSnippet,
        })
        .where(eq(webhookDeliveries.id, task.deliveryId))
        .run()

      const delayMs = this.retryDelaysMs[task.attemptIndex]!
      const timer = setTimeout(() => {
        this.retryTimers.delete(timer)
        if (this.closed || !isDbOpen(this.db)) return
        this.pushTask({ ...task, attemptIndex: task.attemptIndex + 1 })
      }, delayMs)
      timer.unref()
      this.retryTimers.add(timer)
      return
    }

    this.db
      .update(webhookDeliveries)
      .set({
        status: 'failed',
        attemptCount,
        httpStatus: outcome.httpStatus,
        durationMs: outcome.durationMs,
        errorMessage: outcome.errorMessage,
        responseSnippet: outcome.responseSnippet,
        completedAt: this.now(),
      })
      .where(eq(webhookDeliveries.id, task.deliveryId))
      .run()
  }

  private async performDeliveryRequest(target: {
    format: WebhookFormat
    url: string
    appKey: string | null
    receiver: string | null
    cardTemplateId: string | null
    secret: string | null
    event: AlertEvent
  }): Promise<HttpAttemptOutcome> {
    if (target.format === 'popo_app') {
      return this.performPopoAppSend(
        target.url,
        target.appKey,
        target.secret,
        target.receiver,
        target.cardTemplateId,
        target.event,
      )
    }
    return this.performHttpRequest(target.format, target.url, target.secret, target.event)
  }

  private popoCacheKey(baseUrl: string, appKey: string, appSecret: string): string {
    const secretHash = createHash('sha256').update(appSecret).digest('hex')
    return `${baseUrl}\0${appKey}\0${secretHash}`
  }

  private async fetchWithTimeout(
    requestUrl: string,
    headers: Record<string, string>,
    body: string,
  ): Promise<{ httpStatus: number; bodyText: string }> {
    const controller = new AbortController()
    const timer = setTimeout(() => {
      controller.abort(new Error(`请求超时（>${this.timeoutMs}ms）`))
    }, this.timeoutMs)
    timer.unref()

    try {
      const res = await this.fetchFn(requestUrl, {
        method: 'POST',
        headers,
        body,
        redirect: 'error',
        signal: controller.signal,
      })
      const bodyText = await readResponseTextBounded(res, MAX_WEBHOOK_RESPONSE_BYTES)
      return { httpStatus: res.status, bodyText }
    } finally {
      clearTimeout(timer)
    }
  }

  private async resolvePopoAppAccessToken(
    baseUrl: string,
    appKey: string,
    appSecret: string,
    forceRefresh: boolean,
  ): Promise<
    | { ok: true; accessToken: string }
    | { ok: false; retryable: boolean; httpStatus: number | null; errorMessage: string; responseSnippet: string | null }
  > {
    const key = this.popoCacheKey(baseUrl, appKey, appSecret)
    const cached = this.popoTokenCache.get(key)
    const currentMs = this.now()
    if (!forceRefresh && cached && currentMs < cached.expiresAt - POPO_TOKEN_REFRESH_MARGIN_MS) {
      return { ok: true, accessToken: cached.accessToken }
    }

    const tokenUrl = `${baseUrl}/open-apis/robots/v1/token`
    try {
      const { httpStatus, bodyText } = await this.fetchWithTimeout(
        tokenUrl,
        { 'Content-Type': 'application/json' },
        JSON.stringify({ appKey, appSecret }),
      )
      const snippet = bodyText.slice(0, MAX_RESPONSE_SNIPPET_CHARS) || null
      if (httpStatus < 200 || httpStatus >= 300) {
        return {
          ok: false,
          retryable: httpStatus >= 500 || httpStatus === 408 || httpStatus === 429,
          httpStatus,
          errorMessage: `获取 POPO accessToken 失败：HTTP ${httpStatus}`,
          responseSnippet: snippet,
        }
      }

      let parsed: Record<string, unknown> | null = null
      try {
        const raw = JSON.parse(bodyText) as unknown
        if (raw && typeof raw === 'object' && !Array.isArray(raw)) {
          parsed = raw as Record<string, unknown>
        }
      } catch {
        parsed = null
      }

      if (!parsed) {
        return {
          ok: false,
          retryable: false,
          httpStatus,
          errorMessage: '获取 POPO accessToken 响应不是合法 JSON',
          responseSnippet: snippet,
        }
      }

      const errcode = parsed.errcode
      const data = parsed.data as Record<string, unknown> | undefined
      const accessToken = typeof data?.accessToken === 'string' ? data.accessToken : ''
      if (errcode !== 0 || !accessToken) {
        const numericCode = typeof errcode === 'number' ? errcode : Number(errcode)
        const retryable = Number.isFinite(numericCode) && POPO_TOKEN_RETRYABLE_ERRCODES.has(numericCode)
        const errmsg = typeof parsed.errmsg === 'string' ? parsed.errmsg : ''
        return {
          ok: false,
          retryable,
          httpStatus,
          errorMessage: `获取 POPO accessToken 错误 errcode=${String(errcode ?? 'missing')}${errmsg ? ` (${errmsg})` : ''}`,
          responseSnippet: snippet,
        }
      }

      const rawExpiredAt = typeof data?.accessExpiredAt === 'number' && data.accessExpiredAt > currentMs ? data.accessExpiredAt : currentMs + POPO_TOKEN_FALLBACK_TTL_MS
      this.popoTokenCache.set(key, { accessToken, expiresAt: rawExpiredAt })
      return { ok: true, accessToken }
    } catch (err) {
      const rawMsg = err instanceof Error ? err.message : String(err)
      const isRedirectError = rawMsg.toLowerCase().includes('redirect')
      return {
        ok: false,
        retryable: !isRedirectError,
        httpStatus: null,
        errorMessage: `获取 POPO accessToken 失败：${redactUrlsInText(rawMsg) || '网络异常'}`,
        responseSnippet: null,
      }
    }
  }

  private async performPopoAppSend(
    rawBaseUrl: string,
    appKey: string | null,
    appSecret: string | null,
    receiver: string | null,
    cardTemplateId: string | null,
    event: AlertEvent,
  ): Promise<HttpAttemptOutcome> {
    const trimmedReceiver = receiver?.trim() ?? ''
    if (!trimmedReceiver) {
      return {
        ok: false,
        retryable: false,
        httpStatus: null,
        durationMs: 0,
        errorMessage: 'POPO 应用机器人缺少接收目标（receiver）',
        responseSnippet: null,
      }
    }
    const payloadBody = JSON.stringify(formatPopoAppMessageBody(event, trimmedReceiver, cardTemplateId))
    return this.postPopoAppPayload(rawBaseUrl, appKey, appSecret, payloadBody)
  }

  private async postPopoAppPayload(
    rawBaseUrl: string,
    appKey: string | null,
    appSecret: string | null,
    payloadBody: string,
  ): Promise<HttpAttemptOutcome> {
    const startMs = this.now()
    const trimmedKey = appKey?.trim() ?? ''
    const trimmedSecret = appSecret?.trim() ?? ''
    if (!trimmedKey || !trimmedSecret) {
      return {
        ok: false,
        retryable: false,
        httpStatus: null,
        durationMs: 0,
        errorMessage: 'POPO 应用机器人缺少必要配置（appKey / appSecret）',
        responseSnippet: null,
      }
    }

    const baseUrl = rawBaseUrl.trim().replace(/\/+$/, '') || 'https://open.chat.example.com'
    const sendUrl = `${baseUrl}/open-apis/robots/v1/im/send-msg`

    for (let attempt = 0; attempt < 2; attempt += 1) {
      const tokenRes = await this.resolvePopoAppAccessToken(baseUrl, trimmedKey, trimmedSecret, attempt > 0)
      if (!tokenRes.ok) {
        return {
          ok: false,
          retryable: tokenRes.retryable,
          httpStatus: tokenRes.httpStatus,
          durationMs: Math.max(0, this.now() - startMs),
          errorMessage: tokenRes.errorMessage,
          responseSnippet: tokenRes.responseSnippet,
        }
      }

      try {
        const { httpStatus, bodyText } = await this.fetchWithTimeout(
          sendUrl,
          {
            'Content-Type': 'application/json',
            'Open-Access-Token': tokenRes.accessToken,
          },
          payloadBody,
        )
        // accessToken 在服务端提前失效（42001）时，清缓存当场强制刷新 token 并重发一次。
        if (attempt === 0 && isPopoTokenExpiredResponse(bodyText)) {
          this.popoTokenCache.delete(this.popoCacheKey(baseUrl, trimmedKey, trimmedSecret))
          continue
        }
        const check = verifyWebhookResponse('popo_app', httpStatus, bodyText)
        const snippet = bodyText.slice(0, MAX_RESPONSE_SNIPPET_CHARS)
        return {
          ok: check.ok,
          retryable: check.retryable,
          httpStatus,
          durationMs: Math.max(0, this.now() - startMs),
          errorMessage: check.errorMessage ? redactUrlsInText(check.errorMessage) : null,
          responseSnippet: snippet || null,
        }
      } catch (err) {
        const rawMsg = err instanceof Error ? err.message : String(err)
        const isRedirectError = rawMsg.toLowerCase().includes('redirect')
        return {
          ok: false,
          retryable: !isRedirectError,
          httpStatus: null,
          durationMs: Math.max(0, this.now() - startMs),
          errorMessage: redactUrlsInText(rawMsg) || '请求发送失败',
          responseSnippet: null,
        }
      }
    }

    return {
      ok: false,
      retryable: true,
      httpStatus: null,
      durationMs: Math.max(0, this.now() - startMs),
      errorMessage: 'POPO accessToken 刷新后发送仍失败',
      responseSnippet: null,
    }
  }

  private async performHttpRequest(
    format: WebhookFormat,
    url: string,
    secret: string | null,
    event: AlertEvent,
  ): Promise<HttpAttemptOutcome> {
    const startMs = this.now()
    const formatted = formatWebhookRequest(format, url, secret, event, startMs)

    const controller = new AbortController()
    const timer = setTimeout(() => {
      controller.abort(new Error(`请求超时（>${this.timeoutMs}ms）`))
    }, this.timeoutMs)
    timer.unref()

    try {
      const res = await this.fetchFn(formatted.url, {
        method: 'POST',
        headers: formatted.headers,
        body: formatted.body,
        redirect: 'error',
        signal: controller.signal,
      })
      const bodyText = await readResponseTextBounded(res, MAX_WEBHOOK_RESPONSE_BYTES)
      const check = verifyWebhookResponse(format, res.status, bodyText)
      const snippet = bodyText.slice(0, MAX_RESPONSE_SNIPPET_CHARS)
      const durationMs = Math.max(0, this.now() - startMs)
      return {
        ok: check.ok,
        retryable: check.retryable,
        httpStatus: res.status,
        durationMs,
        errorMessage: check.errorMessage ? redactUrlsInText(check.errorMessage) : null,
        responseSnippet: snippet || null,
      }
    } catch (err) {
      const durationMs = Math.max(0, this.now() - startMs)
      const rawMsg = err instanceof Error ? err.message : String(err)
      const sanitized = redactUrlsInText(rawMsg)
      // HTTP 重定向被 redirect:'error' 拒绝时不可重试，避免反复打重定向目标。
      const isRedirectError = rawMsg.toLowerCase().includes('redirect')
      return {
        ok: false,
        retryable: !isRedirectError,
        httpStatus: null,
        durationMs,
        errorMessage: sanitized || '请求发送失败',
        responseSnippet: null,
      }
    } finally {
      clearTimeout(timer)
    }
  }
}
