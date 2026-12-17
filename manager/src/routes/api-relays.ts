// manager/src/routes/api-relays.ts —— GET/POST/DELETE /api/relays + GET /api/relays/deploy-template
//
// Relay 列表热更新的管理面（docs/manager/08 方案①a + ② + §3.4）。设计要点（都有理由，
// 改之前先读 docs/manager/08 对应小节）：
//   - 增删**单个**而不是 PUT 整表替换：天然支持"先加后删"（§2.6 的上线顺序不再是文档
//     纪律，是接口约束），且删错了的万能后悔药是重新 POST 加回（软删行复用，§2.3）；
//   - DELETE 是 **fail-closed 的 409 防线**：仍有 runner 的 irohEndpointAddr.relayUrls 含
//     该 URL → 409 RELAY_IN_USE + 占用清单，?force=true 才真删。这颗雷的完整推演见
//     docs/manager/08 §1.3（删早了 = 打挂 runner 地址上报 = 静默降级 HTTP）。占用判定
//     对 stale/离线的 runner **算占用**（§六-5：宁可拦住不可放行，离线机器重启后还挂着
//     旧 relay）——一台僵尸 runner 让删除永远 409 正是 force 的存在理由；
//   - GET 的 runnerUsage 聚合自 runners 表既有 irohEndpointAddr（§1.4：零新探针，且
//     "有 runner 挂着 = 转发路径真实活着"，比 ping 端口含金量高）。
//
// ⚠️ 管理面按规矩不进协议 baseline digest（digest 只覆盖 RUNNER_CONTROL_SCHEMA_NAMES），
// 与 /api/endpoints 等既有管理面同待遇——schema 进 manager/schema/api.ts 供前后端共享
// 类型，但不牵动 runner 兼容性。

import { readFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { zValidator } from '@hono/zod-validator'
import { and, eq, isNull } from 'drizzle-orm'
import { Hono } from 'hono'
import type { Db } from '../db/client.ts'
import { relays as relaysTable, runners as runnersTable } from '../db/schema.ts'
import type { AppDeps } from '../deps.ts'
import { ApiError, invalidBody } from '../lib/errors.ts'
import { newRelayId } from '../lib/id.ts'
import {
  assertRelayGroupConfiguration,
  assertRelayUrlAllowed,
  RelayGroupTooLargeError,
  RelayUrlRejectedError,
} from '../lib/relay-list.ts'
import { normalizeRelayUrl } from '../lib/network-policy.ts'
import { now } from '../lib/time.ts'
import { requireAdmin, sessionAuth, type SessionVariables } from '../middleware/session-auth.ts'
import { createRelay, relayDeployTemplate, updateRelay } from '../../schema/api.ts'

// 事务回调的 tx 参数类型——跟 lib/relay-list.ts 的本地 Tx 定义结构相同但不是同一个具名
// 类型，TS 按结构兼容，不需要额外导出共享。
type Tx = Parameters<Parameters<Db['transaction']>[0]>[0]

/** assertRelayGroupConfiguration 抛出就翻译成 409 RELAY_GROUP_TOO_LARGE；调用方在
 * `BEGIN IMMEDIATE` 事务内调用，翻译后的 ApiError 继续向上抛，事务自动回滚。 */
function assertGroupOrThrow(reader: Db | Tx): void {
  try {
    assertRelayGroupConfiguration(reader)
  } catch (err) {
    if (err instanceof RelayGroupTooLargeError) throw new ApiError('RELAY_GROUP_TOO_LARGE', err.message)
    throw err
  }
}

/** 某个 group_key 当前的 active 成员数（用于 relay_group_changed 审计日志——变更后新组
 * 的大小；null 组没有"大小"这个概念，记 0）。 */
function activeGroupSizeOf(reader: Db | Tx, groupKey: string | null): number {
  if (!groupKey) return 0
  return reader
    .select({ url: relaysTable.url })
    .from(relaysTable)
    .where(and(eq(relaysTable.groupKey, groupKey), isNull(relaysTable.removedAt)))
    .all().length
}

/** runners 表 irohEndpointAddr.relayUrls → {url → runner 名清单}（§1.4 现成数据聚合，
 * 零新探针）。key 与 relays 表同用 normalizeRelayUrl 规范化——不规范化的话"删掉的 URL"
 * 与"上报的 URL"字面不等，409 占用判定会静默漏判。 */
function runnerUsageByRelayUrl(db: Db): Map<string, string[]> {
  const usage = new Map<string, string[]>()
  const rows = db
    .select({ name: runnersTable.name, addr: runnersTable.irohEndpointAddr })
    .from(runnersTable)
    .all()
  for (const row of rows) {
    for (const url of row.addr?.relayUrls ?? []) {
      const key = normalizeRelayUrl(url)
      const list = usage.get(key) ?? []
      if (!list.includes(row.name)) list.push(row.name)
      usage.set(key, list)
    }
  }
  return usage
}

/** relay URL 的 host（IP 或域名，不含 scheme/port）——`new URL()` 解析失败按"取不到"处理，
 * 不抛错，调用方（suggestedNameByRelayUrl）自然跳过它，不是这个函数的判断范围。 */
function hostOf(url: string): string | null {
  try {
    return new URL(url).hostname
  } catch {
    return null
  }
}

/** directAddresses 的条目是裸 "ip:port"（IPv6 形如 "[::1]:1234"），不是 URL，不能喂给
 * `hostOf`（`new URL('10.0.0.1:41641')` 会把 "10.0.0.1" 解析成 scheme，整个解析失败）。
 * 这里单独剥一次——与前端 runners.tsx 的同名逻辑重复，但两处消费的目的不同（这里是匹配
 * 建议名字，前端是渲染弱化），故意不抽共享模块：manager/web 与 manager/src 当前没有互相
 * 引用的先例，为一个十行的纯函数新开共享包不值当。 */
function extractHost(addr: string): string {
  if (addr.startsWith('[')) {
    const end = addr.indexOf(']')
    if (end !== -1) return addr.slice(1, end)
  }
  const idx = addr.lastIndexOf(':')
  return idx === -1 ? addr : addr.slice(0, idx)
}

/**
 * relay URL → 建议名字（按 host 精确匹配某台已注册 runner 的 `httpUrl` host，或该 runner
 * 当前 Iroh 上报的 `irohEndpointAddr.directAddresses` 里任一地址的 host，取那台 runner 的
 * 名字）。**只是建议，不落库**（`relays.name` 是人工确认后的真值，见 schema.ts 该列注释）。
 *
 * 【2026-09-04：加入 directAddresses，理由见 docs/verification/15 附带的漂移证据】
 * `httpUrl` 是手工填的登记值，实测已近零流量、且会漂移过期（同一份调查抓到 runner-pool-3
 * 一周前登记的 IP 与当时 Iroh 实际上报的 IP 已经对不上）——只靠它匹配，"relay 跑在一台
 * 多网卡机器上、这次用的网卡没被登记进 httpUrl"（典型如双网 relay 的 WiFi 地址）这类情况
 * 永远匹配不上。`directAddresses` 是机器自己上报的当前地址集合，天然覆盖每一张网卡，
 * 能补上这个缺口——但它不取代 httpUrl 匹配，两者取并集（一台 runner 只要有任一地址命中
 * 就贡献它的名字），这样即使某台 runner 还没有过一次 Iroh 上报（`irohEndpointAddr` 为
 * null），仍然吃得到 httpUrl 那条老路径。
 *
 * 这条匹配依然覆盖不到"relay 所在机器根本没有注册成 runner"（纯 relay 专用机）——那种
 * 情况不会出现在返回的 Map 里，前端不应该把"没有建议"读成"这台机器不存在"，只是自动
 * 匹配够不到，需要人工在 UI 里手动填。 */
function suggestedNameByRelayUrl(db: Db, relayUrls: string[]): Map<string, string> {
  // host → 名字清单（不是单个名字）：真实数据里已经实测到 runner-pool-1-forge-a /
  // runner-pool-3-forge-a 两台的 httpUrl 都是 http://127.0.0.1:7979（隧道/回环地址，多台
  // runner 共用同一个 host 不是理论情况）；directAddresses 加入候选后这种碰撞只会更常见
  // ——几乎每台机器都会报出同一个 Docker 默认网桥地址（如 172.17.0.1）。一个 host 对应
  // 多个 runner 名字时，**拒绝给出建议**——含糊的自动匹配比没有匹配更危险：它会带着
  // "系统算出来的"这层权威被人相信，而实际上是随便挑了其中一个名字。宁可让前端显示
  // "未匹配、需要人工填"，不要显示一个可能是错的、却看起来很确定的名字。
  const runnerNamesByHost = new Map<string, Set<string>>()
  const addCandidate = (host: string | null, name: string) => {
    if (!host) return
    const names = runnerNamesByHost.get(host) ?? new Set<string>()
    names.add(name)
    runnerNamesByHost.set(host, names)
  }
  const runners = db
    .select({ name: runnersTable.name, httpUrl: runnersTable.httpUrl, addr: runnersTable.irohEndpointAddr })
    .from(runnersTable)
    .all()
  for (const runner of runners) {
    addCandidate(hostOf(runner.httpUrl), runner.name)
    for (const directAddr of runner.addr?.directAddresses ?? []) {
      addCandidate(extractHost(directAddr), runner.name)
    }
  }
  const suggestions = new Map<string, string>()
  for (const url of relayUrls) {
    const host = hostOf(url)
    const names = host ? runnerNamesByHost.get(host) : undefined
    if (names && names.size === 1) suggestions.set(url, [...names][0]!)
  }
  return suggestions
}

/**
 * §3.4 部署模板的两份文件内容。**同源自 deploy/iroh-relay/，不手抄第二份**（docs/manager/08
 * §3.4.2：真机配置漂移不是要复制的样板）——生产镜像构建时由 Dockerfile `COPY
 * deploy/iroh-relay/{config.example.toml,docker-compose.yml} relay-template/` 带进 /app；
 * 本地开发（仓库根直接 `npm run dev`）则解析到仓库内的原文件。两处都找不到 = 镜像/运行
 * 方式异常，抛普通 Error 走 500（这是打包缺陷不是业务拒绝，不该占用业务错误码空间）。
 */
function relayDeployTemplateFiles(): { configToml: string | null; dockerCompose: string | null } {
  const here = dirname(fileURLToPath(import.meta.url)) // …/manager/src/routes
  // 候选一：镜像内（Dockerfile WORKDIR 是 /app/manager，COPY 目标是绝对路径
  // /app/relay-template/，不受 WORKDIR 影响——从 …/manager/src/routes 要上三级到 /app）；
  // 候选二：本地开发（仓库根的 deploy/iroh-relay/ 原文件，同样从 …/manager/src/routes 上三级到仓库根）。
  const candidates = [resolve(here, '../../../relay-template'), resolve(here, '../../../deploy/iroh-relay')]
  const read = (name: string): string | null => {
    for (const dir of candidates) {
      try {
        return readFileSync(join(dir, name), 'utf-8')
      } catch {
        // 这个候选目录里没有，试下一个
      }
    }
    return null
  }
  return { configToml: read('config.example.toml'), dockerCompose: read('docker-compose.yml') }
}

export function apiRelaysRoute(deps: AppDeps) {
  const { db, config } = deps
  const app = new Hono<{ Variables: SessionVariables }>()

  app.get('/', sessionAuth(db, config), (c) => {
    const rows = db
      .select({
        id: relaysTable.id,
        url: relaysTable.url,
        name: relaysTable.name,
        groupKey: relaysTable.groupKey,
        addedAt: relaysTable.addedAt,
        addedBy: relaysTable.addedBy,
        removedAt: relaysTable.removedAt,
      })
      .from(relaysTable)
      .all()
    const items = rows.filter((r) => r.removedAt === null).sort((a, b) => a.url.localeCompare(b.url))
    const usage = runnerUsageByRelayUrl(db)
    const suggested = suggestedNameByRelayUrl(
      db,
      items.map((r) => r.url),
    )
    return c.json({
      items,
      runnerUsage: [...usage.entries()].map(([url, runners]) => ({ url, runners })),
      suggestedNames: [...suggested.entries()].map(([url, name]) => ({ url, name })),
    })
  })

  // 人工设置/清空机器名和/或别名分组（admin-only）——见 schema/api.ts 的 updateRelay 注释：
  // 两个字段各自"缺省=不改，null=清空"，用 Object.hasOwn 区分缺省与显式 null（zod 解析
  // 完仍保留这个区别，见 schema/api.ts 该 schema 头部注释的实测记录）；至少要出现一个
  // 字段（zod .refine 已挡）。name 改的是纯展示字段，不影响任何判定；groupKey 一旦真的
  // 改变分组关系，必须在 BEGIN IMMEDIATE 事务里写完就跑 assertRelayGroupConfiguration，
  // 失败整个回滚——不会把违反约束的分组配置提交下去。
  app.patch('/:id', sessionAuth(db, config), requireAdmin(), zValidator('json', updateRelay.req, invalidBody), (c) => {
    const id = c.req.param('id')
    const body = c.req.valid('json')
    const hasName = Object.hasOwn(body, 'name')
    const hasGroupKey = Object.hasOwn(body, 'groupKey')
    const operator = c.get('session').name ?? c.get('session').kind

    const before = db.select().from(relaysTable).where(eq(relaysTable.id, id)).get()
    if (!before || before.removedAt !== null) throw new ApiError('NOT_FOUND', 'Relay 不存在')

    const patch: { name?: string | null; groupKey?: string | null } = {}
    if (hasName) patch.name = body.name ?? null
    if (hasGroupKey) patch.groupKey = body.groupKey ?? null
    const groupWillChange = hasGroupKey && patch.groupKey !== before.groupKey

    // 只有真的会挪动 active 分组成员时才需要事务 + 组约束校验（新建/复活/POST 同理，
    // 见下方 POST）；name-only 的 PATCH 沿用原来的单条 UPDATE，不必要地加锁没有意义。
    if (groupWillChange) {
      db.transaction((tx) => {
        tx.update(relaysTable).set(patch).where(eq(relaysTable.id, id)).run()
        assertGroupOrThrow(tx)
      }, { behavior: 'immediate' })
    } else {
      db.update(relaysTable).set(patch).where(eq(relaysTable.id, id)).run()
    }

    const updated = db.select().from(relaysTable).where(eq(relaysTable.id, id)).get()!
    if (groupWillChange) {
      console.log(
        JSON.stringify({
          event: 'relay_group_changed',
          url: updated.url,
          oldGroupKey: before.groupKey,
          newGroupKey: updated.groupKey,
          operator,
          activeGroupSize: activeGroupSizeOf(db, updated.groupKey),
        }),
      )
    }
    if (hasName && patch.name !== before.name) {
      console.log(JSON.stringify({ event: 'relay_renamed', url: updated.url, name: updated.name, operator }))
    }
    return c.json(updated)
  })

  // 幂等：URL 已存在且未删 → 200 返回现有行（运维脚本重跑友好）；软删过的行 → 复原
  // （removedAt 置 null，addedBy/addedAt 更新为本次操作者）——"删错了重新 POST 加回"
  // 的后悔药语义（docs/manager/08 §2.3）。groupKey 缺省时新建/复活/幂等重跑都保持旧值
  // 不动（不清组）；显式给出（含 null）才修改。新建/复活/显式改组三种都会挪动 active
  // 分组成员，统一放进同一个 BEGIN IMMEDIATE 事务，写完立即跑 assertRelayGroupConfiguration，
  // 失败整个回滚——不会出现"行已经插入/复活了，但分组配置其实超限"这种半成功状态。
  app.post('/', sessionAuth(db, config), requireAdmin(), zValidator('json', createRelay.req, invalidBody), (c) => {
    const body = c.req.valid('json')
    const url = normalizeRelayUrl(body.url)
    try {
      assertRelayUrlAllowed(url, config.allowHttpRelay ?? false)
    } catch (err) {
      if (err instanceof RelayUrlRejectedError) throw new ApiError('INVALID_RELAY_URL', err.message)
      throw err
    }

    const hasGroupKey = Object.hasOwn(body, 'groupKey')
    const requestedGroupKey = body.groupKey ?? null
    const operator = c.get('session').name ?? c.get('session').kind

    const result = db.transaction((tx) => {
      const existing = tx.select().from(relaysTable).where(eq(relaysTable.url, url)).get()
      if (existing) {
        if (existing.removedAt === null) {
          // 幂等：active 行已存在。groupKey 缺省保持旧值不动；显式给出（含 null）才改。
          if (hasGroupKey && requestedGroupKey !== existing.groupKey) {
            tx.update(relaysTable).set({ groupKey: requestedGroupKey }).where(eq(relaysTable.id, existing.id)).run()
            assertGroupOrThrow(tx)
            console.log(
              JSON.stringify({
                event: 'relay_group_changed',
                url,
                oldGroupKey: existing.groupKey,
                newGroupKey: requestedGroupKey,
                operator,
                activeGroupSize: activeGroupSizeOf(tx, requestedGroupKey),
              }),
            )
          }
          const row = tx.select().from(relaysTable).where(eq(relaysTable.id, existing.id)).get()!
          return { row, resurrected: false }
        }
        // 软删过 → 复活。groupKey 缺省保留旧值；显式给出则修改。
        const nextGroupKey = hasGroupKey ? requestedGroupKey : existing.groupKey
        tx.update(relaysTable)
          .set({ removedAt: null, addedAt: now(), addedBy: operator, groupKey: nextGroupKey })
          .where(eq(relaysTable.id, existing.id))
          .run()
        assertGroupOrThrow(tx)
        const row = tx.select().from(relaysTable).where(eq(relaysTable.id, existing.id)).get()!
        console.log(JSON.stringify({ event: 'relay_resurrected', url, operator }))
        return { row, resurrected: true }
      }

      const row = {
        id: newRelayId(),
        url,
        addedAt: now(),
        addedBy: operator,
        removedAt: null,
        name: null,
        groupKey: hasGroupKey ? requestedGroupKey : null,
      }
      tx.insert(relaysTable).values(row).run()
      assertGroupOrThrow(tx)
      console.log(JSON.stringify({ event: 'relay_added', url, operator }))
      return { row, resurrected: false }
    }, { behavior: 'immediate' })

    return c.json({ ...result.row, resurrected: result.resurrected })
  })

  // fail-closed 删除：占用清单非空且未 force → 409 RELAY_IN_USE（docs/manager/08 §2.3，
  // 一举三得：走通"先加后删"顺序 / 挡住 §1.3 的地雷 / 把"删不动的原因 + 下一步"交给
  // 调用方——§㉞ 的 raw/API/UI 三路一致，前端把这份清单弹出来）。
  app.delete('/:id', sessionAuth(db, config), requireAdmin(), (c) => {
    const id = c.req.param('id')
    const row = db.select().from(relaysTable).where(eq(relaysTable.id, id)).get()
    if (!row || row.removedAt !== null) throw new ApiError('NOT_FOUND', 'Relay 不存在')

    const usage = runnerUsageByRelayUrl(db).get(row.url) ?? []
    const force = c.req.query('force') === 'true'
    if (usage.length > 0 && !force) {
      throw new ApiError(
        'RELAY_IN_USE',
        `仍有 ${usage.length} 台 runner 挂着这个 relay（${usage.join('、')}）——先观察迁移或先升级 runner（docs/manager/08 §2.6）；确认要强行删除（这些 runner 将降级到 HTTP 路径）请加 ?force=true`,
      )
    }

    const removedAt = now()
    db.update(relaysTable).set({ removedAt }).where(eq(relaysTable.id, id)).run()
    const operator = c.get('session').name ?? c.get('session').kind
    console.log(JSON.stringify({ event: 'relay_removed', url: row.url, operator, forced: usage.length > 0 }))
    return c.json({ removedAt })
  })

  // ── §3.4 部署模板：一键拿到部署一台新 relay 的全部物料 ──
  //
  // manager 自维护标准模板（deploy/iroh-relay/ 三件套，构建时 COPY 进镜像，见 Dockerfile），
  // **不从某台 relay 现场读**——manager 没有到 relay 机器的通道，且"最需要加 relay 的时刻
  // 往往是故障时刻"（docs/manager/08 §3.4.2 四条理由）。token 来自 manager 内存
  // （config.relayAccessBearerToken），明文返回——2026-08-28 四轮定稿：WebUI 能拿到不是
  // 问题；config.toml 模板保持占位 token（与仓库 example 一致），**不造第三种部署形态**
  // （占位 / env 注入 / 明文内嵌三态并存是漂移源头）。
  //
  // 🔴 红线（§3.4.4）：token 只在这个出口出现——本路由的响应体绝不进任何 request/response
  // 日志（当前 manager 没有通用 body 日志中间件；将来若加，这条路由必须显式排除），
  // 其它接口也不得新增 token 字段。
  app.get('/deploy-template', sessionAuth(db, config), (c) => {
    const { configToml, dockerCompose } = relayDeployTemplateFiles()
    if (configToml === null || dockerCompose === null) {
      throw new Error('relay 部署模板文件缺失——镜像构建时未把 relay-template/ 打进镜像，或本地开发不在仓库内运行（见 manager/Dockerfile 的 COPY deploy/iroh-relay 行）')
    }
    return c.json(
      relayDeployTemplate.res.parse({
        configToml,
        dockerCompose,
        token: config.relayAccessBearerToken ?? null,
      }),
    )
  })

  return app
}
