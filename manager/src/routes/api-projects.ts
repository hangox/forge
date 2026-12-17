// manager/src/routes/api-projects.ts —— POST /api/projects
//
// 新建 project + 签发 kind='project' token（docs/design/15 §五 决策 D）：建一条 projects 行
// + 一条 tokens 行。token 明文只在创建响应里返回一次，之后表里只有 hash——用户要在这个响应
// 里把它写进 <项目>/.forge/config.toml 并提交进仓库，提交动作即代表项目接入系统。

import { zValidator } from '@hono/zod-validator'
import { Hono } from 'hono'
import { and, eq, inArray, isNull, notInArray, sql } from 'drizzle-orm'
import { createProject, patchProject } from '../../schema/api.ts'
import { terminalJobStatuses } from '../../schema/common.ts'
import type { Db } from '../db/client.ts'
import { jobs as jobsTable, nativeJobs as nativeJobsTable, projects as projectsTable, tokens as tokensTable } from '../db/schema.ts'
import type { AppDeps } from '../deps.ts'
import { ApiError, invalidBody } from '../lib/errors.ts'
import { newProjectId, newProjectToken, newTokenId } from '../lib/id.ts'
import { now } from '../lib/time.ts'
import { hashToken } from '../lib/token.ts'
import { requireAdmin, sessionAuth, type SessionVariables } from '../middleware/session-auth.ts'

// native_jobs 的终态集合与 jobs 不是同一份词表（schema/common.ts:115 nativeJobStatus 只有
// 7 个值,没有 jobs 的 'expired'）——独立常量,不能跟 jobs 共用 terminalJobStatuses,否则会
// 把 'expired' 传给一个根本不认识这个值的 notInArray,或者反过来漏查 native_jobs 自己的
// 4 个非终态。这里直接列非终态（NATIVE_ACTIVE_STATUSES）而不是列终态再取反,跟 jobs 的
// 状态个数少、改动概率低,直接维护正集合更不容易在增删状态时漏改。
const NATIVE_ACTIVE_STATUSES = ['waiting', 'leased', 'assigned', 'running'] as const

interface ProjectBuildStats {
  buildCount: number
  lastBuildAt: number | null
}

// 「最近构建时间 / 构建次数」——用户差点归档 forge-ci-smoke 是因为看不出它还在被用；
// 说明文字答不了"这个项目现在还在不在用"这个问题（写着"CI 冒烟测试"的说明，可能还在跑
// 也可能三个月前就废了），这两个数字才答得了，而且是算出来的，不用人维护也不会跟现实脱节。
//
// 🔴 必须两张表都算：acme_iOS 的 19 次构建全在 native_jobs 里，只查 jobs 会把它显示成
// "从没构建过"——那正好会诱导人去归档一个在用的项目（配了测试 archive-stats-native-only
// 钉住这条）。
//
// 读取时算、不落库——照 api-relays.ts::runnerUsageByRelayUrl 的既有形态（读全部行、在
// JS 里 reduce 成一个 Map），不发明第二种聚合写法；数据量目前很小，成本可以忽略。
function buildStatsByProject(db: Db): Map<string, ProjectBuildStats> {
  const stats = new Map<string, ProjectBuildStats>()
  const merge = (projectId: string, count: number, maxCreatedAt: number | null) => {
    const cur = stats.get(projectId) ?? { buildCount: 0, lastBuildAt: null }
    cur.buildCount += count
    if (maxCreatedAt !== null && (cur.lastBuildAt === null || maxCreatedAt > cur.lastBuildAt)) {
      cur.lastBuildAt = maxCreatedAt
    }
    stats.set(projectId, cur)
  }

  // 下推 GROUP BY project_id 到 SQLite 索引聚合，免全表扫数千条历史返回 JS 累加。
  for (const row of db
    .select({
      projectId: jobsTable.projectId,
      buildCount: sql<number>`count(*)`,
      lastBuildAt: sql<number | null>`max(${jobsTable.createdAt})`,
    })
    .from(jobsTable)
    .where(isNull(jobsTable.hiddenAt))
    .groupBy(jobsTable.projectId)
    .all()) {
    merge(row.projectId, row.buildCount, row.lastBuildAt)
  }
  for (const row of db
    .select({
      projectId: nativeJobsTable.projectId,
      buildCount: sql<number>`count(*)`,
      lastBuildAt: sql<number | null>`max(${nativeJobsTable.createdAt})`,
    })
    .from(nativeJobsTable)
    .groupBy(nativeJobsTable.projectId)
    .all()) {
    merge(row.projectId, row.buildCount, row.lastBuildAt)
  }
  return stats
}

/** '' 和 null 都表示"没有说明"，只留一种归一化后的状态——不然会出现"有一个空字符串"
 * 和"没有值"两种看起来一样、实际不同的行数据。trim 之后长度为 0 一律存 null。 */
function normalizeDescription(input: string | null | undefined): string | null | undefined {
  if (input === undefined) return undefined
  if (input === null) return null
  const trimmed = input.trim()
  return trimmed.length === 0 ? null : trimmed
}

export function apiProjectsRoute(deps: AppDeps) {
  const { db, config } = deps
  const app = new Hono<{ Variables: SessionVariables }>()

  app.post('/', sessionAuth(db, config), requireAdmin(), zValidator('json', createProject.req, invalidBody), (c) => {
    const { name, description } = c.req.valid('json')

    // projects.name 有唯一索引（现在是条件唯一索引，只对 state='active' 生效——归档过的
    // 同名项目不会挡住这里的查重，见 schema.ts::projects 的 uniqueIndex 注释）；先查一次给
    // 出确定性的 NAME_TAKEN，避免把 SQLite 的 UNIQUE 约束原始错误直接抛给前端。
    const existing = db
      .select({ id: projectsTable.id })
      .from(projectsTable)
      .where(and(eq(projectsTable.name, name), eq(projectsTable.state, 'active')))
      .get()
    if (existing) throw new ApiError('NAME_TAKEN', '项目名已被占用')

    const projectId = newProjectId()
    const token = newProjectToken()

    db.insert(projectsTable)
      .values({ id: projectId, name, state: 'active', description: normalizeDescription(description) ?? null, createdAt: now() })
      .run()
    db.insert(tokensTable)
      .values({
        id: newTokenId(),
        kind: 'project',
        role: 'admin',
        hash: hashToken(token),
        projectId,
        runnerId: null,
        name,
        createdAt: now(),
      })
      .run()

    return c.json({ id: projectId, name, token })
  })

// ─────────────────────────────────────────────
// GET /api/projects + POST /api/projects/:id/tokens/:tokenId/revoke（2026-08-29）
//
// 【为什么现在才加】页面上此前只有创建表单——用户要"能看到创建过多少个、能删掉不要的"。
// 数据一直在库里（projects.name / tokens 的 name/createdAt/lastUsedAt/revokedAt），缺的
// 只是读出来的接口。
//
// 【安全边界，先讲清楚】列表**不返回 hash**（表里存的本来就是 sha256，不是明文；明文只在
// 创建响应里出现过一次，这是既定正确设计，本次不改）。列表给出的 token 元信息里
// `lastUsedAt` 是"这个 token 最近一次真的通过鉴权"的观测——撤销之后它永远不再更新。
//
// 【撤销是软删（revokedAt 置时间戳），不是物理删】token 是安全凭证，撤销要能回答"谁在
// 什么时候撤销了哪个 token"（审计），而且 tokens 行还有 lastUsedAt 的历史观测价值——
// 与 Machines 吊销同类，与 /reports 物理清空相反（那边是诊断日志，无身份含义）。
// 撤销即刻生效：projectAuth / sessionAuth 的查询本来就带 isNull(revokedAt)（middleware/
// auth.ts:95、session-auth.ts:53），置位即拒——不需要额外的失效逻辑，测试里端到端验证。
// ─────────────────────────────────────────────

app.get('/', sessionAuth(db, config), (c) => {
  const projects = db.select().from(projectsTable).orderBy(projectsTable.createdAt).all()
  const tokens = db
    .select({
      id: tokensTable.id,
      projectId: tokensTable.projectId,
      name: tokensTable.name,
      createdAt: tokensTable.createdAt,
      lastUsedAt: tokensTable.lastUsedAt,
      revokedAt: tokensTable.revokedAt,
    })
    .from(tokensTable)
    .where(eq(tokensTable.kind, 'project'))
    .all()

  const byProject = new Map<string, typeof tokens>()
  for (const t of tokens) {
    if (t.projectId === null) continue
    const list = byProject.get(t.projectId) ?? []
    list.push(t)
    byProject.set(t.projectId, list)
  }

  const buildStats = buildStatsByProject(db)

  return c.json({
    items: projects.map((p) => ({
      id: p.id,
      name: p.name,
      state: p.state,
      description: p.description,
      createdAt: p.createdAt,
      // 归档确认框要用这两个数字（docs/design/23 追加需求）：在人做不可逆判断的那一刻把
      // "它现在还在不在用"摆在眼前，比列表里多一列更重要——所以放进这个已有的列表接口，
      // 不新开一个专门给确认框用的端点。
      buildCount: buildStats.get(p.id)?.buildCount ?? 0,
      lastBuildAt: buildStats.get(p.id)?.lastBuildAt ?? null,
      tokens: (byProject.get(p.id) ?? []).sort((a, b) => a.createdAt - b.createdAt),
    })),
  })
})

// 撤销一个 project token：软删 + 结构化审计日志（谁、何时、撤销了哪个 project 的哪个
// token）。路径带 projectId 而不是只有 tokenId——URL 本身就是"操作发生在哪个 project 上"
// 的显式声明，也顺带把 token 与 project 不匹配的情况挡成 404（不泄露别的 project 的
// token 存在性）。
app.post('/:id/tokens/:tokenId/revoke', sessionAuth(db, config), requireAdmin(), (c) => {
  const projectId = c.req.param('id')
  const tokenId = c.req.param('tokenId')

  const project = db.select({ id: projectsTable.id, name: projectsTable.name }).from(projectsTable).where(eq(projectsTable.id, projectId)).get()
  if (!project) throw new ApiError('NOT_FOUND', `project 不存在: ${projectId}`)

  const row = db.select().from(tokensTable).where(eq(tokensTable.id, tokenId)).get()
  if (!row || row.projectId !== projectId || row.kind !== 'project') {
    throw new ApiError('NOT_FOUND', `token 不存在或不属于这个 project: ${tokenId}`)
  }
  if (row.revokedAt !== null) {
    // 幂等：已经撤销过的再撤销不是错误（管理页重放/双击的常见形态），返回原 revokedAt。
    return c.json({ revokedAt: row.revokedAt })
  }

  const revokedAt = now()
  db.update(tokensTable).set({ revokedAt }).where(eq(tokensTable.id, tokenId)).run()
  const operator = c.get('session').name ?? c.get('session').kind
  console.log(JSON.stringify({ event: 'project_token_revoked', projectId, projectName: project.name, tokenId, revokedAt, operator }))
  return c.json({ revokedAt })
})

// ─────────────────────────────────────────────
// PATCH /api/projects/:id —— 归档 / 恢复 / 改说明（docs/design/23 §五 A，2026-09-04）
//
// 【先讲意图】用户诉求是"测试项目一直在管理页上，删不掉"。评估结论（docs/design/23）：
// 数据库外键把硬删堵死了（PRAGMA foreign_keys=ON + 六张关联表全 ON DELETE NO ACTION，每个
// project 创建时必然自带 ≥1 条 token），且这个仓库对身份/权限主体一律走软删（token 撤销、
// runner 禁用）——project 同构处理：归档 = 撤销全部 token + state='archived'，行保留、
// 可逆、GET 默认不再显示。硬删档已评估、已否决（生产 5 个项目 0 个满足"从未有过任何历史"
// 的判定条件，见 docs/design/23 §五 B）。
//
// 【为什么不自动取消活跃 job】用户可能不知道自己还有构建在跑，静默取消是意外行为——
// 归档前必须先查两张表的非终态状态，非空就拒绝并把清单交给操作者自己决定（不是"帮它取消"）。
// 🔴 jobs 与 native_jobs 的终态词表不是同一份（jobs 11 个值/4 终态，native_jobs 7 个值/3
// 终态，没有 'expired'），必须分别查——CLAUDE.md 记录过 §53 那次真实事故正对应这类漏查
// （syncing 阶段在机器上零痕迹，只有这张表看得见）。
//
// 【state 与 description 独立处理】用户追加需求："项目要能写说明"——跟 state 走同一个
// PATCH（不新开端点），但两者互不依赖：改说明不需要过归档的活跃构建检查，改 state 也不要求
// 同时带说明。description 是三态（undefined=不碰 / null=清空 / string=设置），用
// `!== undefined` 判断"这次请求有没有带这个字段"，不能用 `if (description)`（那样传空
// 字符串或者本来就想清空成 null 会被误判成"没带"）。
app.patch(
  '/:id',
  sessionAuth(db, config),
  requireAdmin(),
  zValidator('json', patchProject.req, invalidBody),
  (c) => {
    const projectId = c.req.param('id')
    const { state, description } = c.req.valid('json')

    const project = db.select({ id: projectsTable.id, name: projectsTable.name, state: projectsTable.state }).from(projectsTable).where(eq(projectsTable.id, projectId)).get()
    if (!project) throw new ApiError('NOT_FOUND', `project 不存在: ${projectId}`)

    if (description !== undefined) {
      db.update(projectsTable).set({ description: normalizeDescription(description) ?? null }).where(eq(projectsTable.id, projectId)).run()
    }

    if (state === undefined || state === project.state) {
      // state 没传（这次只是改说明），或已经是目标状态的重复请求——两者都不是错误，
      // 幂等/no-op 返回（管理页重放/双击的常见形态，同 token 撤销）。
      return c.json({})
    }

    if (state === 'archived') {
      const activeJobs = db
        .select({ id: jobsTable.id, status: jobsTable.status })
        .from(jobsTable)
        .where(and(eq(jobsTable.projectId, projectId), notInArray(jobsTable.status, [...terminalJobStatuses])))
        .all()
      const activeNativeJobs = db
        .select({ id: nativeJobsTable.id, status: nativeJobsTable.status })
        .from(nativeJobsTable)
        .where(and(eq(nativeJobsTable.projectId, projectId), inArray(nativeJobsTable.status, NATIVE_ACTIVE_STATUSES)))
        .all()

      if (activeJobs.length > 0 || activeNativeJobs.length > 0) {
        const describe = (label: string, rows: { id: string; status: string }[]) =>
          rows.length === 0 ? null : `${rows.length} 个${label}未终态（${rows.slice(0, 10).map((r) => `${r.id}:${r.status}`).join('、')}${rows.length > 10 ? ' 等' : ''}）`
        const parts = [describe('构建', activeJobs), describe('native 构建', activeNativeJobs)].filter((p): p is string => p !== null)
        throw new ApiError('PROJECT_HAS_ACTIVE_JOBS', `项目仍有${parts.join('、')}——先取消这些构建再归档`)
      }

      const archivedAt = now()
      db.transaction((tx) => {
        tx.update(tokensTable)
          .set({ revokedAt: archivedAt })
          .where(and(eq(tokensTable.projectId, projectId), eq(tokensTable.kind, 'project'), isNull(tokensTable.revokedAt)))
          .run()
        tx.update(projectsTable).set({ state: 'archived' }).where(eq(projectsTable.id, projectId)).run()
      })
      const operator = c.get('session').name ?? c.get('session').kind
      console.log(JSON.stringify({ event: 'project_archived', projectId, projectName: project.name, archivedAt, operator }))
      return c.json({})
    }

    // state === 'active'：恢复可见。不自动重签 token——撤销的凭证不会因为恢复而复活
    // （token 撤销的既定设计是"立刻失效且不可恢复"，见下方文件尾 UI 提示同款措辞）。
    db.update(projectsTable).set({ state: 'active' }).where(eq(projectsTable.id, projectId)).run()
    const operator = c.get('session').name ?? c.get('session').kind
    console.log(JSON.stringify({ event: 'project_restored', projectId, projectName: project.name, restoredAt: now(), operator }))
    return c.json({})
  },
)

  return app
}
