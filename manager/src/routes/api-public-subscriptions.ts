// manager/src/routes/api-public-subscriptions.ts —— /api/public/subscriptions/* 公开自助订阅路由
//
// 面向普通研发同事的免管理员登录自助订阅入口（docs/design/46 §7.4）：
//   1. 同事输入个人企业邮箱申请一次性 Magic Link（30 分钟有效），由已启用的 POPO 应用机器人私聊推送验证卡片；
//   2. 凭 `X-Subscription-Token` 读取/保存/测试/退订个人订阅配置，不暴露系统其他管理数据或任何密钥。

import { zValidator } from '@hono/zod-validator'
import { and, eq, isNull, lt } from 'drizzle-orm'
import { Hono, type Context } from 'hono'
import { z } from 'zod'
import {
  publicSubscriptionMe,
  publicSubscriptionMeta,
  removePublicSubscriptionMe,
  requestSubscriptionLink,
  testPublicSubscriptionMe,
  updatePublicSubscriptionMe,
} from '../../schema/api.ts'
import { alertSubscriptions, runners as runnersTable, subscriptionTokens } from '../db/schema.ts'
import type { AppDeps } from '../deps.ts'
import { ApiError, invalidBody } from '../lib/errors.ts'
import { newAlertSubscriptionId, newSubscriptionToken } from '../lib/id.ts'
import { now as systemNow } from '../lib/time.ts'
import { hashToken } from '../lib/token.ts'
import { normalizeSubscriptionEmail, SUBSCRIBABLE_ALERT_EVENT_TYPES } from '../lib/webhook-formatters.ts'

export const SUBSCRIPTION_TOKEN_TTL_MS = 30 * 60 * 1000
export const REQUEST_LINK_EMAIL_COOLDOWN_MS = 60 * 1000
export const REQUEST_LINK_GLOBAL_WINDOW_MS = 60 * 1000
export const REQUEST_LINK_GLOBAL_MAX = 30
export const SUBSCRIPTION_TEST_COOLDOWN_MS = 30 * 1000

export interface PublicSubscriptionsOptions {
  now?: () => number
  requestCooldownMs?: number
  globalWindowMax?: number
  testCooldownMs?: number
}

function serializeSubscription(row: typeof alertSubscriptions.$inferSelect) {
  return {
    id: row.id,
    email: row.email,
    enabled: row.enabled,
    events: row.events as z.infer<typeof publicSubscriptionMe.res>['subscription'] extends infer S
      ? S extends { events: infer E }
        ? E
        : never
      : never,
    runnerTagsFilter: row.runnerTagsFilter,
    cooldownSeconds: row.cooldownSeconds,
    createdAt: row.createdAt,
    updatedAt: row.updatedAt,
  }
}

export function apiPublicSubscriptionsRoute(deps: AppDeps, options: PublicSubscriptionsOptions = {}) {
  const { db, alertSettings, webhookDispatcher } = deps
  const nowFn = options.now ?? systemNow
  const requestCooldownMs = options.requestCooldownMs ?? REQUEST_LINK_EMAIL_COOLDOWN_MS
  const globalWindowMax = options.globalWindowMax ?? REQUEST_LINK_GLOBAL_MAX
  const testCooldownMs = options.testCooldownMs ?? SUBSCRIPTION_TEST_COOLDOWN_MS

  const emailCooldowns = new Map<string, number>()
  const testCooldowns = new Map<string, number>()
  const globalRequestTimes: number[] = []

  const app = new Hono()

  function resolveSubscriptionEmailByToken(c: Context, currentMs: number): string {
    const rawToken = (c.req.header('x-subscription-token') ?? c.req.query('token') ?? '').trim()
    if (!rawToken) {
      throw new ApiError('BAD_TOKEN', '缺少订阅验证令牌，请通过 POPO 卡片链接重新打开或申请验证')
    }
    const tokenHash = hashToken(rawToken)
    const row = db
      .select()
      .from(subscriptionTokens)
      .where(eq(subscriptionTokens.tokenHash, tokenHash))
      .get()
    if (!row || row.expiresAt <= currentMs) {
      throw new ApiError('BAD_TOKEN', '订阅验证链接无效或已过期，请重新发送验证卡片')
    }
    return row.email
  }

  app.get('/meta', (c) => {
    const activeBot = webhookDispatcher.findActivePopoAppBot()
    const runnerRows = db
      .select({ tags: runnersTable.tags })
      .from(runnersTable)
      .where(and(eq(runnersTable.state, 'active'), isNull(runnersTable.retiredAt)))
      .all()
    const tagSet = new Set<string>()
    for (const row of runnerRows) {
      for (const tag of row.tags) {
        if (tag.trim()) tagSet.add(tag)
      }
    }
    const managerPublicUrlConfigured = Boolean(alertSettings.managerPublicUrl)
    return c.json({
      available: Boolean(activeBot) && managerPublicUrlConfigured,
      robotName: activeBot?.name ?? null,
      availableTags: [...tagSet].sort((a, b) => a.localeCompare(b)),
      events: [...SUBSCRIBABLE_ALERT_EVENT_TYPES],
      managerPublicUrlConfigured,
    } satisfies z.infer<typeof publicSubscriptionMeta.res>)
  })

  app.post('/request-link', zValidator('json', requestSubscriptionLink.req, invalidBody), async (c) => {
    const body = c.req.valid('json')
    let email: string
    try {
      email = normalizeSubscriptionEmail(body.email)
    } catch (err) {
      throw new ApiError('INVALID_BODY', err instanceof Error ? err.message : String(err))
    }

    const activeBot = webhookDispatcher.findActivePopoAppBot()
    if (!activeBot) {
      throw new ApiError('INVALID_BODY', '管理员尚未启用 POPO 应用机器人，暂无法发送订阅验证卡片')
    }
    const baseSubscribeUrl = alertSettings.subscribeUrl()
    if (!baseSubscribeUrl) {
      throw new ApiError('INVALID_BODY', '管理员尚未在告警设置中配置「管理页公网地址」，暂无法生成验证链接')
    }

    const t = nowFn()
    const lastEmailAt = emailCooldowns.get(email)
    if (requestCooldownMs > 0 && lastEmailAt !== undefined && t - lastEmailAt < requestCooldownMs) {
      const waitSec = Math.max(1, Math.ceil((requestCooldownMs - (t - lastEmailAt)) / 1000))
      return c.json({ code: 'INVALID_BODY', error: `请求过于频繁，请 ${waitSec} 秒后再试` }, 429)
    }

    const windowCutoff = t - REQUEST_LINK_GLOBAL_WINDOW_MS
    while (globalRequestTimes.length > 0 && globalRequestTimes[0]! < windowCutoff) {
      globalRequestTimes.shift()
    }
    if (globalWindowMax > 0 && globalRequestTimes.length >= globalWindowMax) {
      return c.json({ code: 'INVALID_BODY', error: '当前验证请求人数较多，请稍后再试' }, 429)
    }

    const rawToken = newSubscriptionToken()
    const tokenHash = hashToken(rawToken)
    const expiresAt = t + SUBSCRIPTION_TOKEN_TTL_MS

    db.delete(subscriptionTokens).where(lt(subscriptionTokens.expiresAt, t)).run()
    db.insert(subscriptionTokens)
      .values({
        tokenHash,
        email,
        expiresAt,
        createdAt: t,
      })
      .run()

    const manageUrl = `${baseSubscribeUrl}?token=${encodeURIComponent(rawToken)}`
    const sendRes = await webhookDispatcher.sendPopoSubscriptionVerifyLink(
      email,
      manageUrl,
      Math.round(SUBSCRIPTION_TOKEN_TTL_MS / 60_000),
    )
    if (!sendRes.ok) {
      db.delete(subscriptionTokens).where(eq(subscriptionTokens.tokenHash, tokenHash)).run()
      throw new ApiError('INVALID_BODY', sendRes.errorMessage ?? 'POPO 验证卡片发送失败，请确认邮箱正确且在机器人可见范围内')
    }

    emailCooldowns.set(email, t)
    globalRequestTimes.push(t)
    return c.json({
      sent: true,
      expiresInSeconds: Math.round(SUBSCRIPTION_TOKEN_TTL_MS / 1000),
    } satisfies z.infer<typeof requestSubscriptionLink.res>)
  })

  app.get('/me', (c) => {
    const email = resolveSubscriptionEmailByToken(c, nowFn())
    const row = db.select().from(alertSubscriptions).where(eq(alertSubscriptions.email, email)).get()
    return c.json({
      email,
      subscribed: Boolean(row),
      subscription: row ? serializeSubscription(row) : null,
    } satisfies z.infer<typeof publicSubscriptionMe.res>)
  })

  app.put('/me', zValidator('json', updatePublicSubscriptionMe.req, invalidBody), (c) => {
    const t = nowFn()
    const email = resolveSubscriptionEmailByToken(c, t)
    const body = c.req.valid('json')
    const events = [...new Set(body.events)]
    const runnerTagsFilter = [...new Set((body.runnerTagsFilter ?? []).map((x) => x.trim()).filter(Boolean))]
    const cooldownSeconds = body.cooldownSeconds ?? 300
    const enabled = body.enabled ?? true

    const existing = db.select().from(alertSubscriptions).where(eq(alertSubscriptions.email, email)).get()
    let id: string
    if (existing) {
      id = existing.id
      db.update(alertSubscriptions)
        .set({
          enabled,
          events,
          runnerTagsFilter,
          cooldownSeconds,
          updatedAt: t,
        })
        .where(eq(alertSubscriptions.id, existing.id))
        .run()
    } else {
      id = newAlertSubscriptionId()
      db.insert(alertSubscriptions)
        .values({
          id,
          email,
          enabled,
          events,
          runnerTagsFilter,
          cooldownSeconds,
          createdAt: t,
          updatedAt: t,
        })
        .run()
    }

    const saved = db.select().from(alertSubscriptions).where(eq(alertSubscriptions.id, id)).get()!
    return c.json({
      email,
      subscribed: true,
      subscription: serializeSubscription(saved),
    } satisfies z.infer<typeof updatePublicSubscriptionMe.res>)
  })

  app.post('/me/test', async (c) => {
    const t = nowFn()
    const email = resolveSubscriptionEmailByToken(c, t)

    const lastTestAt = testCooldowns.get(email)
    if (testCooldownMs > 0 && lastTestAt !== undefined && t - lastTestAt < testCooldownMs) {
      const waitSec = Math.max(1, Math.ceil((testCooldownMs - (t - lastTestAt)) / 1000))
      return c.json({ code: 'INVALID_BODY', error: `测试发送过于频繁，请 ${waitSec} 秒后再试` }, 429)
    }

    const row = db.select().from(alertSubscriptions).where(eq(alertSubscriptions.email, email)).get()
    const subSpec = row
      ? {
          id: row.id,
          email: row.email,
          events: row.events,
          runnerTagsFilter: row.runnerTagsFilter,
        }
      : {
          id: `sub_preview:${email}`,
          email,
          events: [...SUBSCRIBABLE_ALERT_EVENT_TYPES],
          runnerTagsFilter: [],
        }

    const result = await webhookDispatcher.sendPopoSubscriptionTest(subSpec, alertSettings.subscribeUrl())
    if (result.ok) {
      testCooldowns.set(email, t)
    }
    return c.json(result satisfies z.infer<typeof testPublicSubscriptionMe.res>)
  })

  app.delete('/me', (c) => {
    const email = resolveSubscriptionEmailByToken(c, nowFn())
    const result = db.delete(alertSubscriptions).where(eq(alertSubscriptions.email, email)).run()
    return c.json({
      deleted: result.changes > 0,
    } satisfies z.infer<typeof removePublicSubscriptionMe.res>)
  })

  return app
}
