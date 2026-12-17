// manager/src/routes/api-runners.ts —— GET /api/runners、PATCH /api/runners/:id

import { and, desc, eq, inArray, isNull } from 'drizzle-orm'
import { zValidator } from '@hono/zod-validator'
import { Hono } from 'hono'
import { deleteRunner, listApiRunners, patchRunner, setRunnerMaintenance } from '../../schema/api.ts'
import { removeRunner } from '../lib/runner-removal.ts'
import { isRunnerInDeployGrace, isRunnerInGracefulShutdown, isRunnerInMaintenance } from '../lib/runner-grace.ts'
import { jobs as jobsTable, runners as runnersTable } from '../db/schema.ts'
import { HEARTBEAT_OFFLINE_MS } from '../core/model/reducer.ts'
import type { AppDeps } from '../deps.ts'
import { ApiError, invalidBody } from '../lib/errors.ts'
import { NATIVE_CONTROL_PROTOCOL, isNativeProtocolCompatible } from '../lib/native-protocol.ts'
import { normalizeStoredDisk } from '../lib/disk-observation.ts'
import { MANAGER_CONTROL_PROTOCOL, TUNNEL_WIRE_VERSION, runnerCapabilityStatus, runnerProtocolStatus } from '../lib/protocol.ts'
import { SLOT_OCCUPYING_STATUSES } from '../core/model/types.ts'
import { jobRowToSummary } from '../lib/job-summary.ts'
import { now } from '../lib/time.ts'
import { requireAdmin, sessionAuth, type SessionVariables } from '../middleware/session-auth.ts'

export function apiRunnersRoute(deps: AppDeps) {
  const { db, config } = deps
  const app = new Hono<{ Variables: SessionVariables }>()

  app.get('/', sessionAuth(db, config), zValidator('query', listApiRunners.query, invalidBody), (c) => {
    const t = now()
    const rows = db.select().from(runnersTable).where(c.req.valid('query').includeRetired === 'true' ? undefined : isNull(runnersTable.retiredAt)).orderBy(runnersTable.name).all()

    // 单次批量查询所有占槽 job（按 startedAt 降序），消除每台 runner 查一次 jobs 表的 N+1 查询。
    const activeRows = db
      .select()
      .from(jobsTable)
      .where(inArray(jobsTable.status, [...SLOT_OCCUPYING_STATUSES]))
      .orderBy(desc(jobsTable.startedAt))
      .all()
    const activeJobByRunner = new Map<string, typeof jobsTable.$inferSelect>()
    for (const activeRow of activeRows) {
      if (activeRow.runnerId && !activeJobByRunner.has(activeRow.runnerId)) {
        activeJobByRunner.set(activeRow.runnerId, activeRow)
      }
    }

    const items = rows.map((row) => {
      const activeJob = activeJobByRunner.get(row.id) ?? null

      // Docker v1 与 native v2 是两套独立控制协议，必须按 executorKind 选同一作用域的
      // reported/manager/observedAt。2026-09-01 真机曾把 native 的 control_protocol_*（恒 null）
      // 画成「协议未知」，而 native_protocol_* 实际每次心跳都在刷新。
      const isNative = row.executorKind === 'native'
      const reportedProtocol = isNative
        ? {
            digest: row.nativeProtocolDigest,
            revision: row.nativeProtocolRevision,
            minPeerRevision: row.nativeProtocolMinPeerRevision,
          }
        : {
            digest: row.controlProtocolDigest,
            revision: row.controlProtocolRevision,
            minPeerRevision: row.controlProtocolMinPeerRevision,
          }
      const managerProtocol = isNative ? NATIVE_CONTROL_PROTOCOL : MANAGER_CONTROL_PROTOCOL
      const protocolStatus = isNative
        ? reportedProtocol.revision === null || reportedProtocol.minPeerRevision === null
          ? 'unknown'
          : isNativeProtocolCompatible(reportedProtocol)
            ? 'compatible'
            : 'incompatible'
        : runnerProtocolStatus(reportedProtocol)
      const protocolObservedAt = isNative ? row.nativeProtocolObservedAt : row.protocolObservedAt
      // 【T6 / docs/design/32 §4.3】**展示层与决策层分开处理**——四态在这里不是压成"是/否"：
      //   · `observed` → 当前值
      //   · `stale`    → **保留最后已知值**（`32-runner负载感知调度设计.md` §4.3 原话：「历史值单独显示，不拿来冒充当前
      //                  数值」）。这里只做前者：显示它，但不声称它是当前读数
      //   · `unknown`（旧 `(0,0)` 哨兵 / 从未观测）→ 缺席，**不把假 0 显示成"0% 空闲"**
      //
      // 🔴 **刻意不复用 `observedFreePct`**：那个 helper 的语义是"非 observed 一律缺席"，它服务的是
      // **决策侧**（回收门、Model）——陈旧值绝不可参与判断，那里必须一起抹成 null。展示侧要的是
      // 另一条规则，复用会把 stale 的历史值一并抹掉。
      // ⚠️ 这条边界是 2026-09-11 合并时被我搭便车踩坏的：当时"顺手接入统一归一化"让 stale 也
      // 变成 null，推翻了 T6 里明确保留、且经复核的展示决定——**合并时顺手统一语义，就是在没裁决的
      // 情况下改设计**。team-lead 指出后按三分支改回。
      //
      // 【合并记录·另一件】main 09-09（`5b5d455`）在本函数里额外对外暴露过 `diskRaw`（就是把上面
      // 读的这两个原始列原样透出，供排查）。A1 裁决统一到四态后该字段已删除。
      // ⚠️ "原始值还能查到吗"**分两种情况**：**存量行**仍可从 DB 直查（旧代码把哨兵 `(0,0)` 原样
      // 落库了）；**新发生**的"测不出磁盘"按 §4.3 落 NULL，DB 与 API 都不再保留原始值。
      const disk = normalizeStoredDisk(
        { diskFreePct: row.diskFreePct, diskTotalBytes: row.diskTotal, lastHeartbeatAt: row.lastHeartbeatAt },
        t,
      )
      const diskFreePct = disk.status === 'observed' ? disk.freePct : disk.status === 'stale' ? disk.lastFreePct : null

      return {
        id: row.id,
        name: row.name,
        hostname: row.hostname,
        httpUrl: row.httpUrl,
        // 2026-09-04：Iroh 自动上报的真实地址组——已经在 DB 里（这个 SQL 早就 select() 了
        // 整行，只是拼响应对象这里之前没写进去）。见 schema/api.ts 的 apiRunnerItem 注释：
        // 纯展示，不承载任何判定。
        irohEndpointAddr: row.irohEndpointAddr,
        irohEndpointUpdatedAt: row.irohEndpointUpdatedAt,
        labels: row.labels,
        // 🔴 docs/design/39 阶段 1：tags 的唯一写入点是下面这个 PATCH，响应里也只剩这一个
        // tags 字段（reportedTags / tagsManagedByManager / tagsManagedAt 已删除）。
        tags: row.tags,
        executorKind: row.executorKind,
        maxConcurrent: row.maxConcurrent,
        workspaceRoot: row.workspaceRoot,
        // 展示层：observed/stale 有值、unknown 缺席（见上面三分支）。两列同进同出，
        // 不会出现"有一个没另一个"的行——那是 `storedDiskColumns`（写路径）保证的不变量。
        diskFreePct,
        diskTotalBytes: diskFreePct === null ? null : row.diskTotal,
        state: row.state,
        retiredAt: row.retiredAt,
        stateChangedAt: row.stateChangedAt,
        stateChangeReason: row.stateChangeReason,
        maintenanceUntil: isRunnerInMaintenance(row, t) ? row.maintenanceUntil : null,
        maintenanceReason: isRunnerInMaintenance(row, t) ? row.maintenanceReason : null,
        gracefulShutdownUntil: isRunnerInGracefulShutdown(row, t) ? row.gracefulShutdownUntil : null,
        epoch: row.epoch,
        online:
          row.state === 'active' &&
          !isRunnerInDeployGrace(row, t) &&
          row.lastHeartbeatAt !== null &&
          t - row.lastHeartbeatAt <= HEARTBEAT_OFFLINE_MS,
        lastHeartbeatAt: row.lastHeartbeatAt,
        createdAt: row.createdAt,
        currentJob: activeJob ? jobRowToSummary(activeJob) : null,
        protocol: {
          status: protocolStatus,
          reportedDigest: reportedProtocol.digest,
          reportedRevision: reportedProtocol.revision,
          reportedMinPeerRevision: reportedProtocol.minPeerRevision,
          observedAt: protocolObservedAt,
          managerDigest: managerProtocol.digest,
          managerRevision: managerProtocol.revision,
          managerMinPeerRevision: managerProtocol.minPeerRevision,
          tunnelWireVersion: row.tunnelWireVersion,
          managerTunnelWireVersion: TUNNEL_WIRE_VERSION,
          tunnelStatus:
            row.tunnelWireVersion === null
              ? 'unknown'
              : row.tunnelWireVersion === TUNNEL_WIRE_VERSION
                ? 'compatible'
                : 'incompatible',
          // ⚠️ `tunnelConnected` 跟上面的 `tunnelStatus` **是两件完全不同的事**，别把它们
          // 读成一个：
          //   - `tunnelStatus` 说的是「这台 runner 声称自己会说哪个版本的隧道帧格式」。它由
          //     `tunnelWireVersion` 这一列算出来，而那一列是 runner 控制面的鉴权中间件在
          //     **每次控制请求（含心跳）**里刷新的——**跟隧道通不通毫无关系**。
          //     （这里刻意不写那个中间件的标识符原文：`schema/__tests__/protocol-coverage.test.ts`
          //      靠在路由块源码里**文本搜索**它来判定"这是不是一条 runner 控制面路由"，
          //      写进注释会让这条只读的管理页路由被误判成控制面路由、要求登记 contract。
          //      实测踩过。）
          //   - `tunnelConnected` 才是「此刻 manager 手上有没有一条活着的隧道」，直接查
          //     `TunnelRegistry` 这个内存 Map。
          //
          // 【为什么补这个字段】2026-08-26 真机事故：两台 runner-pool 的隧道在 manager 重启后
          // 变成半开死连接（详见 `crates/forge-runner/src/tunnel/mod.rs` 的存活检测注释），
          // 日志功能对它们彻底不可用。而管理页当时**显示它们 online、active、tunnelStatus
          // compatible**——三个绿灯，没有一个说得出真相。排查花了一小时，其中大半在排除
          // "是不是版本不对"这类被 `tunnelStatus` 误导出来的假设。
          // **manager 一直知道这个事实（Map 里查一下就有），只是从来没往外说过。**
          tunnelConnected: deps.tunnelRegistry.get(row.id) !== undefined,
        },
        // #74：runner 自报的 per-job 能力（header `X-Forge-Runner-Capabilities`）。与 protocol 是
        // 独立维度——缺能力只影响「需要该能力的 job 不派给它」，不标协议不兼容。
        capabilities: row.runnerCapabilities ?? [],
        // D 档 T05：optional capability 的 digest + 每个 optional capability 的状态（观测字段，
        // 页面据此区分 unknown/compatible/incompatible，不参与 baseline 兼容判定）。
        capabilityDigests: row.capabilityDigests ?? {},
        capabilityStatus: Object.fromEntries(
          Object.keys(MANAGER_CONTROL_PROTOCOL.optionalCapabilities ?? {}).map((name) => [
            name,
            runnerCapabilityStatus(
              { names: row.runnerCapabilities ?? [], digests: row.capabilityDigests ?? {} },
              name,
            ),
          ]),
        ),
      }
    })

    return c.json({ items })
  })

  app.patch(
    '/:id',
    sessionAuth(db, config),
    requireAdmin(),
    zValidator('json', patchRunner.req, invalidBody),
    (c) => {
      const runnerId = c.req.param('id')
      const body = c.req.valid('json')

      // 【2026-09-04 补，state 变更审计】要判断"这次 state 是不是真的变了"就必须先读旧值，
      // 不能只查 id 存不存在——no-op PATCH（重复设成当前值）不该刷新 stateChangedAt，
      // 否则"最近一次真正变更"会被一次无意义的重发冲掉。
      // 合并 runner 退役分支时并入 retiredAt：两边各自只选了自己需要的列，取并集，
      // 少任何一列都会让对应功能静默读到 undefined。
      const existing = db
        .select({ id: runnersTable.id, state: runnersTable.state, retiredAt: runnersTable.retiredAt })
        .from(runnersTable)
        .where(eq(runnersTable.id, runnerId))
        .get()
      if (!existing) throw new ApiError('NOT_FOUND', 'runner 不存在')
      if (existing.retiredAt !== null) throw new ApiError('WRONG_STATE', 'runner已退役，不能修改或重新启用；重新登记需要独立bootstrap授权')

      // 禁用 = 不再分配新 job，在跑的不动（docs/manager/02:524）——纯粹改 runners.state 这一
      // 台账列，不是状态机事件：db/model-bridge.ts 的 rowToRunner 把 state='active' 直接编进
      // Model.Runner.online 的推导（state!=='active' 时 online 恒 false），picker.ts 的
      // `onlineRunners()` 只从 online=true 的候选里选——state='disabled' 因此在下一次调度
      // 决策时就已经生效，不需要额外的"排除逻辑"。
      const patch: {
        state?: 'active' | 'disabled'
        name?: string
        stateChangedAt?: number
        stateChangeReason?: string | null
        tags?: string[]
        maintenanceUntil?: null
        maintenanceReason?: null
        maintenanceStartEpoch?: null
        gracefulShutdownUntil?: null
        gracefulShutdownEpoch?: null
      } = {}
      if (body.state !== undefined) patch.state = body.state
      if (body.name !== undefined) patch.name = body.name
      if (body.state === 'disabled') {
        patch.maintenanceUntil = null
        patch.maintenanceReason = null
        patch.maintenanceStartEpoch = null
        patch.gracefulShutdownUntil = null
        patch.gracefulShutdownEpoch = null
      }
      // 只记"什么时候"，不记"谁"——当前系统只有一个管理账号，加一列操作者永远是同一个
      // 值，那不是审计，是假装有审计（用户明确要求，不要自己发明"谁"这一列）。
      if (body.state !== undefined && body.state !== existing.state) {
        patch.stateChangedAt = now()
        // 原因只对"变成 disabled"这个方向有意义；变回 active 时清空——旧的禁用原因对一台
        // 已经重新启用的 runner 是过期信息，留着会被误读成"现在还是这个原因"。
        patch.stateChangeReason = body.state === 'disabled' ? (body.reason ?? null) : null
      }
      // 🔴 2026-09-18（docs/design/39 阶段 1）：tags 的【唯一写入点】。曾经的"接管/交还"
      // 二分状态已随 `reportedTags` / `tagsManagedByManager` / `tagsManagedAt` 一起删除——
      // runner 侧不再持有 tags，"交还"没有对象了，所以这里只剩"设成这个值"一种语义，
      // 也不再需要"no-op 不刷新 xxxAt"那套审计判断（那个时间戳没有了）。
      //
      // 🔴 设空确认守卫【必须保留】：按 `lib/tags.ts::runnerSatisfiesJobTags`，
      // `jobTags=[]` 要求 `runnerTags=[]` 才匹配 ⇒ 把一台机器设成空 tags，它从此接不到
      // 任何**声明了 tags** 的构建。这不是"更宽松"，是改变调度行为，且一次保存就生效。
      // ⚠️ 这条守卫与"写入来源有几个"无关，**不要**因为它曾经跟 `releaseTagsToRunner`
      // 共用过确认字段就把它连坐删掉（那正是 §㊱ 说的"改测试语义的人不能是唯一看过改动
      // 的人"要防的连坐）。
      if (body.tags !== undefined) {
        if (body.tags.length === 0 && body.confirmEmptyTags !== true) {
          throw new ApiError(
            'EMPTY_TAGS_REQUIRES_CONFIRMATION',
            '把这台 runner 的调度依据 tags 保存为空会立刻生效——按当前调度规则，它将接不到任何' +
              '声明了 tags 的构建，直到再次修改。确认这就是你想要的结果，请带上' +
              ' confirmEmptyTags:true 重试。',
          )
        }
        patch.tags = body.tags
      }
      if (Object.keys(patch).length > 0) {
        db.update(runnersTable).set(patch).where(eq(runnersTable.id, runnerId)).run()
      }
      if (body.state === 'disabled') {
        deps.alertWatcher.onRunnerDisabledOrRetired(runnerId, now())
      }

      return c.json({})
    },
  )

  app.post(
    '/:id/maintenance',
    sessionAuth(db, config),
    requireAdmin(),
    zValidator('json', setRunnerMaintenance.req, invalidBody),
    (c) => {
      const runnerId = c.req.param('id')
      const body = c.req.valid('json')
      const existing = db
        .select({
          id: runnersTable.id,
          state: runnersTable.state,
          retiredAt: runnersTable.retiredAt,
          epoch: runnersTable.epoch,
        })
        .from(runnersTable)
        .where(eq(runnersTable.id, runnerId))
        .get()
      if (!existing) throw new ApiError('NOT_FOUND', 'runner 不存在')
      if (existing.retiredAt !== null) throw new ApiError('WRONG_STATE', 'runner已退役，不能开启部署维护窗口')

      const t = now()
      const durationSeconds = body.durationSeconds ?? 300
      const maintenanceUntil = t + durationSeconds * 1000
      const maintenanceReason = body.reason ?? null
      const maintenanceStartEpoch = existing.epoch

      db.update(runnersTable)
        .set({
          maintenanceUntil,
          maintenanceReason,
          maintenanceStartEpoch,
        })
        .where(eq(runnersTable.id, runnerId))
        .run()

      deps.alertWatcher.onRunnerDeployGraceStarted(runnerId, t)

      return c.json({
        maintenanceUntil,
        maintenanceReason,
        maintenanceStartEpoch,
      })
    },
  )

  app.delete('/:id/maintenance', sessionAuth(db, config), requireAdmin(), (c) => {
    const runnerId = c.req.param('id')
    const existing = db.select({ id: runnersTable.id }).from(runnersTable).where(eq(runnersTable.id, runnerId)).get()
    if (!existing) throw new ApiError('NOT_FOUND', 'runner 不存在')

    db.update(runnersTable)
      .set({
        maintenanceUntil: null,
        maintenanceReason: null,
        maintenanceStartEpoch: null,
      })
      .where(eq(runnersTable.id, runnerId))
      .run()

    return c.json({})
  })

  app.delete(
    '/:id',
    sessionAuth(db, config),
    requireAdmin(),
    zValidator('query', deleteRunner.query, invalidBody),
    (c) => {
      const runnerId = c.req.param('id')
      removeRunner(db, runnerId, now(), c.req.valid('query').confirmFreshHeartbeat === 'true')
      db.update(runnersTable)
        .set({
          maintenanceUntil: null,
          maintenanceReason: null,
          maintenanceStartEpoch: null,
          gracefulShutdownUntil: null,
          gracefulShutdownEpoch: null,
        })
        .where(eq(runnersTable.id, runnerId))
        .run()
      deps.alertWatcher.onRunnerDisabledOrRetired(runnerId, now())
      const session = deps.tunnelRegistry.get(runnerId)
      if (session) {
        deps.tunnelRegistry.unregister(runnerId, session)
        session.shutdown()
      }
      return c.body(null, 204)
    },
  )

  return app
}
