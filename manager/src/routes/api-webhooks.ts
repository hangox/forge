// manager/src/routes/api-webhooks.ts —— /api/webhooks/* 管理面路由（docs/design/46 §七）
//
// 鉴权全部走 sessionAuth（管理页会话）；增删改与测试发送仅 admin 可用，readonly 会话
// 读取目标列表时自动对 Webhook URL 做脱敏遮蔽，防止只读账号直接抄走推送地址。

import { zValidator } from '@hono/zod-validator'
import { and, asc, desc, eq, sql } from 'drizzle-orm'
import { Hono } from 'hono'
import { z } from 'zod'
import {
  alertSubscriptionSummary,
  createAlertSubscription,
  createWebhook,
  listAlertSubscriptions,
  listApiWebhooks,
  listWebhookDeliveries,
  testWebhook,
  updateAlertSubscription,
  updateWebhook,
  type WebhookTargetSummary,
} from '../../schema/api.ts'
import { alertSubscriptions, webhookDeliveries, webhookTargets } from '../db/schema.ts'
import type { AppDeps } from '../deps.ts'
import { ApiError, invalidBody } from '../lib/errors.ts'
import { newAlertSubscriptionId, newWebhookTargetId } from '../lib/id.ts'
import { now } from '../lib/time.ts'
import {
  normalizePopoOpenApiBase,
  normalizeSubscriptionTarget,
  parsePopoAppReceivers,
  redactAppKey,
  redactWebhookUrl,
  validateWebhookUrl,
} from '../lib/webhook-formatters.ts'
import { requireAdmin, sessionAuth, type SessionVariables } from '../middleware/session-auth.ts'

type TargetRow = typeof webhookTargets.$inferSelect

function projectTargetSummary(
  row: TargetRow,
  isReadonly: boolean,
  lastDelivery: WebhookTargetSummary['lastDelivery'],
): WebhookTargetSummary {
  return {
    id: row.id,
    name: row.name,
    format: row.format,
    url: isReadonly ? redactWebhookUrl(row.url) : row.url,
    appKey: isReadonly ? redactAppKey(row.appKey) : row.appKey,
    receiver: row.receiver,
    cardTemplateId: row.cardTemplateId,
    hasSecret: row.secret !== null && row.secret.length > 0,
    enabled: row.enabled,
    events: row.events as WebhookTargetSummary['events'],
    runnerTagsFilter: row.runnerTagsFilter,
    cooldownSeconds: row.cooldownSeconds,
    createdAt: row.createdAt,
    updatedAt: row.updatedAt,
    lastDelivery,
  }
}

function projectSubscriptionSummary(row: typeof alertSubscriptions.$inferSelect): z.infer<typeof alertSubscriptionSummary> {
  return {
    id: row.id,
    email: row.email,
    enabled: row.enabled,
    events: row.events as z.infer<typeof alertSubscriptionSummary>['events'],
    runnerTagsFilter: row.runnerTagsFilter,
    cooldownSeconds: row.cooldownSeconds,
    createdAt: row.createdAt,
    updatedAt: row.updatedAt,
  }
}

export function apiWebhooksRoute(deps: AppDeps) {
  const { db, config, webhookDispatcher, alertSettings } = deps
  const app = new Hono<{ Variables: SessionVariables }>()

  app.get('/', sessionAuth(db, config), (c) => {
    const isReadonly = c.get('session').role === 'readonly'
    const targets = db.select().from(webhookTargets).orderBy(desc(webhookTargets.createdAt)).all()

    const items = targets.map((target) => {
      const latest = db
        .select({
          id: webhookDeliveries.id,
          eventType: webhookDeliveries.eventType,
          status: webhookDeliveries.status,
          httpStatus: webhookDeliveries.httpStatus,
          errorMessage: webhookDeliveries.errorMessage,
          createdAt: webhookDeliveries.createdAt,
          completedAt: webhookDeliveries.completedAt,
        })
        .from(webhookDeliveries)
        .where(eq(webhookDeliveries.targetId, target.id))
        .orderBy(desc(webhookDeliveries.createdAt))
        .limit(1)
        .get()

      return projectTargetSummary(
        target,
        isReadonly,
        latest
          ? {
              id: latest.id,
              eventType: latest.eventType as NonNullable<WebhookTargetSummary['lastDelivery']>['eventType'],
              status: latest.status,
              httpStatus: latest.httpStatus,
              errorMessage: latest.errorMessage,
              createdAt: latest.createdAt,
              completedAt: latest.completedAt,
            }
          : null,
      )
    })

    return c.json({ items } satisfies z.infer<typeof listApiWebhooks.res>)
  })

  app.post('/', sessionAuth(db, config), requireAdmin(), zValidator('json', createWebhook.req, invalidBody), (c) => {
    const body = c.req.valid('json')
    let validatedUrl: string
    try {
      validatedUrl = body.format === 'popo_app' ? normalizePopoOpenApiBase(body.url) : validateWebhookUrl(body.url ?? '')
    } catch (err) {
      throw new ApiError('INVALID_BODY', err instanceof Error ? err.message : String(err))
    }

    const appKey = body.appKey && body.appKey.trim().length > 0 ? body.appKey.trim() : null
    const parsedReceivers = parsePopoAppReceivers(body.receiver)
    const receiver = parsedReceivers.length > 0 ? parsedReceivers.join(', ') : null
    const cardTemplateId = body.cardTemplateId && body.cardTemplateId.trim().length > 0 ? body.cardTemplateId.trim() : null
    const secret = body.secret && body.secret.trim().length > 0 ? body.secret.trim() : null

    if (body.format === 'popo_app' && (!appKey || !secret)) {
      throw new ApiError('INVALID_BODY', 'POPO 应用机器人必须填写 AppKey 与 AppSecret')
    }

    const t = now()
    const id = newWebhookTargetId()
    const row: typeof webhookTargets.$inferInsert = {
      id,
      name: body.name,
      format: body.format,
      url: validatedUrl,
      appKey: body.format === 'popo_app' ? appKey : null,
      receiver: body.format === 'popo_app' ? receiver : null,
      cardTemplateId: body.format === 'popo_app' ? cardTemplateId : null,
      secret,
      enabled: body.enabled ?? true,
      events: [...new Set(body.events)],
      runnerTagsFilter: [...new Set(body.runnerTagsFilter ?? [])],
      cooldownSeconds: body.cooldownSeconds ?? 300,
      createdAt: t,
      updatedAt: t,
    }
    db.insert(webhookTargets).values(row).run()

    const inserted = db.select().from(webhookTargets).where(eq(webhookTargets.id, id)).get()!
    return c.json(projectTargetSummary(inserted, false, null) satisfies z.infer<typeof createWebhook.res>, 201)
  })

  // 静态路由 `/deliveries` 必须注册在 `/:id` 之前，避免被参数段吞掉。
  app.get('/deliveries', sessionAuth(db, config), zValidator('query', listWebhookDeliveries.query, invalidBody), (c) => {
    const query = c.req.valid('query')
    const conditions = []
    if (query.targetId) conditions.push(eq(webhookDeliveries.targetId, query.targetId))
    if (query.status) conditions.push(eq(webhookDeliveries.status, query.status))
    if (query.eventType) conditions.push(eq(webhookDeliveries.eventType, query.eventType))
    if (query.runnerId) conditions.push(eq(webhookDeliveries.runnerId, query.runnerId))

    const whereClause = conditions.length > 0 ? and(...conditions) : undefined

    const totalRow = db
      .select({ count: sql<number>`count(*)` })
      .from(webhookDeliveries)
      .where(whereClause)
      .get()
    const rows = db
      .select()
      .from(webhookDeliveries)
      .where(whereClause)
      .orderBy(desc(webhookDeliveries.createdAt), desc(webhookDeliveries.id))
      .limit(query.limit)
      .offset(query.offset)
      .all()

    return c.json({
      items: rows.map((row) => ({
        id: row.id,
        targetId: row.targetId,
        targetNameSnapshot: row.targetNameSnapshot,
        targetFormatSnapshot: row.targetFormatSnapshot as z.infer<typeof listWebhookDeliveries.res>['items'][number]['targetFormatSnapshot'],
        eventType: row.eventType as z.infer<typeof listWebhookDeliveries.res>['items'][number]['eventType'],
        runnerId: row.runnerId,
        runnerNameSnapshot: row.runnerNameSnapshot,
        status: row.status,
        attemptCount: row.attemptCount,
        httpStatus: row.httpStatus,
        durationMs: row.durationMs,
        errorMessage: row.errorMessage,
        responseSnippet: row.responseSnippet,
        payloadJson: row.payloadJson,
        createdAt: row.createdAt,
        completedAt: row.completedAt,
      })),
      total: totalRow?.count ?? 0,
    } satisfies z.infer<typeof listWebhookDeliveries.res>)
  })

  // 静态路由 `/subscriptions*` 必须注册在 `/:id` 之前，避免被参数段吞掉。
  app.get('/subscriptions', sessionAuth(db, config), (c) => {
    const rows = db.select().from(alertSubscriptions).orderBy(asc(alertSubscriptions.createdAt), asc(alertSubscriptions.id)).all()
    const activeBot = webhookDispatcher.findActivePopoAppBot()
    return c.json({
      items: rows.map(projectSubscriptionSummary),
      activeBotName: activeBot?.name ?? null,
      subscribeUrl: alertSettings.subscribeUrl(),
    } satisfies z.infer<typeof listAlertSubscriptions.res>)
  })

  app.post('/subscriptions', sessionAuth(db, config), requireAdmin(), zValidator('json', createAlertSubscription.req, invalidBody), (c) => {
    const body = c.req.valid('json')
    let normalizedTarget: string
    try {
      normalizedTarget = normalizeSubscriptionTarget(body.target).target
    } catch (err) {
      throw new ApiError('INVALID_BODY', err instanceof Error ? err.message : String(err))
    }

    const existing = db.select().from(alertSubscriptions).where(eq(alertSubscriptions.email, normalizedTarget)).get()
    if (existing) {
      throw new ApiError('NAME_TAKEN', '该群 ID 或邮箱已存在订阅，请直接编辑现有记录')
    }

    const t = now()
    const id = newAlertSubscriptionId()
    db.insert(alertSubscriptions)
      .values({
        id,
        email: normalizedTarget,
        enabled: body.enabled ?? true,
        events: [...new Set(body.events)],
        runnerTagsFilter: [...new Set(body.runnerTagsFilter ?? [])],
        cooldownSeconds: body.cooldownSeconds ?? 300,
        createdAt: t,
        updatedAt: t,
      })
      .run()

    const created = db.select().from(alertSubscriptions).where(eq(alertSubscriptions.id, id)).get()!
    return c.json(projectSubscriptionSummary(created) satisfies z.infer<typeof createAlertSubscription.res>, 201)
  })

  app.post('/subscriptions/:id/test', sessionAuth(db, config), requireAdmin(), async (c) => {
    const id = c.req.param('id')
    const existing = db.select().from(alertSubscriptions).where(eq(alertSubscriptions.id, id)).get()
    if (!existing) throw new ApiError('NOT_FOUND', '订阅记录不存在')

    const result = await webhookDispatcher.sendPopoSubscriptionTest(existing, alertSettings.subscribeUrl())
    return c.json(result satisfies z.infer<typeof testWebhook.res>)
  })

  app.patch('/subscriptions/:id', sessionAuth(db, config), requireAdmin(), zValidator('json', updateAlertSubscription.req, invalidBody), (c) => {
    const id = c.req.param('id')
    const body = c.req.valid('json')
    const existing = db.select().from(alertSubscriptions).where(eq(alertSubscriptions.id, id)).get()
    if (!existing) throw new ApiError('NOT_FOUND', '订阅记录不存在')

    const patch: Partial<typeof alertSubscriptions.$inferInsert> = {
      updatedAt: now(),
    }
    if (body.enabled !== undefined) patch.enabled = body.enabled
    if (body.events !== undefined) patch.events = [...new Set(body.events)]
    if (body.runnerTagsFilter !== undefined) patch.runnerTagsFilter = [...new Set(body.runnerTagsFilter)]
    if (body.cooldownSeconds !== undefined) patch.cooldownSeconds = body.cooldownSeconds

    db.update(alertSubscriptions).set(patch).where(eq(alertSubscriptions.id, id)).run()
    const updated = db.select().from(alertSubscriptions).where(eq(alertSubscriptions.id, id)).get()!
    return c.json(projectSubscriptionSummary(updated) satisfies z.infer<typeof updateAlertSubscription.res>)
  })

  app.delete('/subscriptions/:id', sessionAuth(db, config), requireAdmin(), (c) => {
    const id = c.req.param('id')
    const deleted = db.delete(alertSubscriptions).where(eq(alertSubscriptions.id, id)).run()
    if (deleted.changes === 0) throw new ApiError('NOT_FOUND', '订阅记录不存在')
    return c.body(null, 204)
  })

  app.patch('/:id', sessionAuth(db, config), requireAdmin(), zValidator('json', updateWebhook.req, invalidBody), (c) => {
    const id = c.req.param('id')
    const body = c.req.valid('json')
    const existing = db.select().from(webhookTargets).where(eq(webhookTargets.id, id)).get()
    if (!existing) throw new ApiError('NOT_FOUND', 'Webhook 目标不存在')

    const nextFormat = body.format ?? existing.format
    const patch: Partial<typeof webhookTargets.$inferInsert> = {
      updatedAt: now(),
    }
    if (body.name !== undefined) patch.name = body.name
    if (body.format !== undefined) patch.format = body.format
    if (body.url !== undefined) {
      try {
        patch.url = nextFormat === 'popo_app' ? normalizePopoOpenApiBase(body.url) : validateWebhookUrl(body.url)
      } catch (err) {
        throw new ApiError('INVALID_BODY', err instanceof Error ? err.message : String(err))
      }
    } else if (nextFormat === 'popo_app' && existing.format !== 'popo_app') {
      patch.url = normalizePopoOpenApiBase(existing.url)
    }
    if (body.appKey !== undefined) {
      patch.appKey = body.appKey && body.appKey.trim().length > 0 ? body.appKey.trim() : null
    }
    if (body.receiver !== undefined) {
      const parsedReceivers = parsePopoAppReceivers(body.receiver)
      patch.receiver = parsedReceivers.length > 0 ? parsedReceivers.join(', ') : null
    }
    if (body.cardTemplateId !== undefined) {
      patch.cardTemplateId = body.cardTemplateId && body.cardTemplateId.trim().length > 0 ? body.cardTemplateId.trim() : null
    }
    if (body.clearSecret === true) {
      patch.secret = null
    } else if (body.secret !== undefined && body.secret !== null && body.secret.trim().length > 0) {
      patch.secret = body.secret.trim()
    }
    if (body.enabled !== undefined) patch.enabled = body.enabled
    if (body.events !== undefined) patch.events = [...new Set(body.events)]
    if (body.runnerTagsFilter !== undefined) patch.runnerTagsFilter = [...new Set(body.runnerTagsFilter)]
    if (body.cooldownSeconds !== undefined) patch.cooldownSeconds = body.cooldownSeconds

    const finalAppKey = patch.appKey !== undefined ? patch.appKey : existing.appKey
    const finalSecret = patch.secret !== undefined ? patch.secret : existing.secret
    if (nextFormat === 'popo_app' && (!finalAppKey || !finalSecret)) {
      throw new ApiError('INVALID_BODY', 'POPO 应用机器人必须具备有效的 AppKey 与 AppSecret')
    }

    db.update(webhookTargets).set(patch).where(eq(webhookTargets.id, id)).run()
    const updated = db.select().from(webhookTargets).where(eq(webhookTargets.id, id)).get()!
    const latest = db
      .select({
        id: webhookDeliveries.id,
        eventType: webhookDeliveries.eventType,
        status: webhookDeliveries.status,
        httpStatus: webhookDeliveries.httpStatus,
        errorMessage: webhookDeliveries.errorMessage,
        createdAt: webhookDeliveries.createdAt,
        completedAt: webhookDeliveries.completedAt,
      })
      .from(webhookDeliveries)
      .where(eq(webhookDeliveries.targetId, id))
      .orderBy(desc(webhookDeliveries.createdAt))
      .limit(1)
      .get()

    return c.json(
      projectTargetSummary(
        updated,
        false,
        latest
          ? {
              id: latest.id,
              eventType: latest.eventType as NonNullable<WebhookTargetSummary['lastDelivery']>['eventType'],
              status: latest.status,
              httpStatus: latest.httpStatus,
              errorMessage: latest.errorMessage,
              createdAt: latest.createdAt,
              completedAt: latest.completedAt,
            }
          : null,
      ) satisfies z.infer<typeof updateWebhook.res>,
    )
  })

  app.delete('/:id', sessionAuth(db, config), requireAdmin(), (c) => {
    const id = c.req.param('id')
    const deleted = db.delete(webhookTargets).where(eq(webhookTargets.id, id)).run()
    if (deleted.changes === 0) throw new ApiError('NOT_FOUND', 'Webhook 目标不存在')
    return c.body(null, 204)
  })

  app.post('/:id/test', sessionAuth(db, config), requireAdmin(), async (c) => {
    const id = c.req.param('id')
    const result = await webhookDispatcher.sendTest(id, alertSettings.subscribeUrl())
    if (!result) throw new ApiError('NOT_FOUND', 'Webhook 目标不存在')
    return c.json(result satisfies z.infer<typeof testWebhook.res>)
  })

  return app
}
