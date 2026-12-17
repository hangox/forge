// manager/src/routes/api-workspaces.ts —— GET /api/workspaces、POST /api/workspaces/reclaim

import { and, eq } from 'drizzle-orm'
import { zValidator } from '@hono/zod-validator'
import { Hono } from 'hono'
import { reclaimWorkspace } from '../../schema/api.ts'
import { workspaces as workspacesTable } from '../db/schema.ts'
import type { AppDeps } from '../deps.ts'
import { ApiError, invalidBody } from '../lib/errors.ts'
import { requireAdmin, sessionAuth, type SessionVariables } from '../middleware/session-auth.ts'

export function apiWorkspacesRoute(deps: AppDeps) {
  const { db, config } = deps
  const app = new Hono<{ Variables: SessionVariables }>()

  app.get('/', sessionAuth(db, config), (c) => {
    const rows = db.select().from(workspacesTable).all()
    return c.json({
      items: rows.map((row) => ({
        runnerId: row.runnerId,
        projectId: row.projectId,
        workspaceTag: row.workspaceTag,
        project: row.project,
        bytes: row.bytes,
        lastBuildAt: row.lastBuildAt,
        syncedCommit: row.syncedCommit,
        syncRulesHash: row.syncRulesHash,
        manifestVersion: row.manifestVersion,
      })),
    })
  })

  app.post(
    '/reclaim',
    sessionAuth(db, config),
    requireAdmin(),
    zValidator('json', reclaimWorkspace.req, invalidBody),
    (c) => {
      const { runnerId, projectId, workspaceTag } = c.req.valid('json')

      const workspace = db
        .select({ runnerId: workspacesTable.runnerId })
        .from(workspacesTable)
        .where(and(eq(workspacesTable.runnerId, runnerId), eq(workspacesTable.projectId, projectId), eq(workspacesTable.workspaceTag, workspaceTag)))
        .get()
      if (!workspace) throw new ApiError('NOT_FOUND', 'workspace 不存在')

      // 【不在这里落一个"待回收"标记，reclaimTargets 已经是 heartbeat.ts 现算的】
      // docs/manager/02:527「指令随下次心跳下发」——权威落点是 heartbeat 响应的
      // reclaimTargets（lib/heartbeat.ts pickLruWorkspaces，纯查询、水位驱动，不读任何
      // "待回收"表）。这条 endpoint 目前只是确认目标存在，人手动点回收的这条指令还没有
      // 反向影响 pickLruWorkspaces 的选择——它只在磁盘水位触发 reclaimWanted 时才会把这个
      // workspace 选进 reclaimTargets（LRU 顺序 + 24h minAge 保护），不是"只要人点了就无条件
      // 强制回收"。这是当前实现相对文档字面意思（"指令随下次心跳下发"）的一处已知简化：
      // 人工点击目前不能绕开 LRU/minAge 的保护，只能算"确认过这条 workspace 存在"，真正强制
      // 立即回收（无视 minAge）需要改 heartbeat.ts 的选择逻辑——这超出 #39 的路由层范围，
      // 已经在完成报告里向 team-lead 说明，不在这里静默吞掉这个差异。
      return c.body(null, 202)
    },
  )

  return app
}
