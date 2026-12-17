// manager/src/lib/relay-list.ts —— Relay 列表的运行时真相源（docs/manager/08 方案①a）。
//
// 【先讲意图】relay 列表从"进程启动参数"（config.ts 启动时读一次 FORGE_IROH_RELAY_URLS）
// 变成"DB 运行时数据"：env 退化为首次种子，此后增删走 /api/relays，不打断任何进行中的
// job。全仓仅有的两个消费点（routes/network.ts 的 parameters 发布、routes/runner-network.ts
// 的子集校验）都是**请求期读取**——只要都改调本模块，热更立即生效，不需要通知机制。
//
// 【为什么不做缓存】SQLite 点查、控制面 QPS 低——缓存失效是自找的复杂度（删了 relay
// 还有 5s 旧值在发，又是一个"错了不响"）。将来真有需要再加 5s 内存缓存（docs/manager/08
// §2.2 明确留了这条边界）。better-sqlite3 是同步 API，所以这里的读取函数全是同步的，
// 调用方（Hono handler）不需要 await。

import { isNull } from 'drizzle-orm'
import { MAX_ENDPOINT_RELAY_URLS } from '../../schema/network.ts'
import type { Db } from '../db/client.ts'
import { relays as relaysTable, runners as runnersTable } from '../db/schema.ts'
import type { Config } from './config.ts'
import { ApiError } from './errors.ts'
import { newRelayId } from './id.ts'
import { normalizeRelayUrl } from './network-policy.ts'

// 事务内也要能跑这些查询（管理面的写路径需要在同一个 BEGIN IMMEDIATE 事务里写完就校验，
// 见 routes/api-relays.ts）——两种类型结构上都只用到 `.select()`，TS 按结构兼容即可，
// 不需要 relay-list.ts 与 network-endpoints.ts 共享同一个具名类型。
type Tx = Parameters<Parameters<Db['transaction']>[0]>[0]
type RelayReader = Db | Tx

/** 活跃 relay URL 列表（removed_at IS NULL，按 url 排序——排序稳定，13-05 §9.1：
 * 两端拿到的列表顺序一致，diff 语义才确定）。 */
export function activeRelayUrls(db: Db): string[] {
  return db
    .select({ url: relaysTable.url })
    .from(relaysTable)
    .where(isNull(relaysTable.removedAt))
    .orderBy(relaysTable.url)
    .all()
    .map((r) => r.url)
}

// ─────────────────────────────────────────────
// 别名分组展开（docs/manager/08 方案①c，2026-09-06）
// ─────────────────────────────────────────────
//
// 【先讲意图】最初提议"runner 上报全部候选 relay"被复核否掉了——实测证明候选列表里除了
// 当选（home）relay 之外，其它 relay 对这个 runner 压根没有路由，client 拿非当选的 URL
// 去拨号会直接超时；全量上报还会发布假地址、破坏 manager 现有的 relay 使用统计和 DELETE
// 的 RELAY_IN_USE 占用防线。所以这里**不改 runner 上报什么、不改 DB 里的原始事实**，只在
// manager **响应** client 的 capability 请求这一刻，把 runner 上报的 URL 按 `group_key`
// 展开成同组全部 active URL 一并下发——`group_key` 相同的多个 URL 必须是"同一个 relay
// 进程/同一份 endpoint route 表的多个可达地址"（比如同一台双网机器的有线面+WiFi 面），
// 不能是两个不同的 relay 进程（那样展开出的地址对这个 runner 同样没有路由，等于重新
// 制造了被否掉的那个方案的问题）。

/** active relay 行的双向索引：normalized URL → groupKey，以及 groupKey → 该组全部 active
 * URL（原始写法，未规范化——展开结果里保留 relay 表里存的原始大小写/写法）。软删的行不在
 * 这里出现，所以已下线的 relay 不会通过别名关系被"复活"进展开结果。 */
function activeRelayGroupIndex(db: RelayReader): { byUrl: Map<string, string | null>; byGroup: Map<string, string[]> } {
  const rows = db
    .select({ url: relaysTable.url, groupKey: relaysTable.groupKey })
    .from(relaysTable)
    .where(isNull(relaysTable.removedAt))
    .all()
  const byUrl = new Map<string, string | null>()
  const byGroup = new Map<string, string[]>()
  for (const row of rows) {
    byUrl.set(normalizeRelayUrl(row.url), row.groupKey)
    if (row.groupKey !== null) {
      const list = byGroup.get(row.groupKey) ?? []
      list.push(row.url)
      byGroup.set(row.groupKey, list)
    }
  }
  return { byUrl, byGroup }
}

/**
 * 把 runner 上报的 relayUrls 按别名分组展开（capability 响应侧专用，见
 * lib/network-endpoints.ts::requireFreshRunnerEndpoint 的调用点）。冻结语义：
 * - 原始 URL 始终保留在结果里，即使它不在 active 表里/没有分组——这是 runner 自己上报
 *   的 home relay，展开只做"新增"，不做"删除"；
 * - 一个 URL 命中一个 active 且 `group_key` 非空的行，就把同组全部 active URL（按
 *   normalizeRelayUrl 去重）一并纳入结果；
 * - 已被软删的 relay 不在 `activeRelayGroupIndex` 里，查不到它的 group_key，也就不会
 *   拿它去展开——防止下线的 relay 通过别名关系"复活"进 client 看到的地址列表；
 * - **不隐式截断**：展开结果超过 `MAX_ENDPOINT_RELAY_URLS` 条时 fail-closed 拒绝并抛
 *   `RUNNER_ENDPOINT_RELAY_LIMIT_EXCEEDED`——这是读路径的兜底防线，管理面写路径的
 *   `assertRelayGroupConfiguration` 理论上已经防住了配置变成这样，这里是"万一没防住"
 *   的第二道闸门，绝不能用 `slice(0, 8)` 悄悄截断（截断 = 给 client 发一份看起来正常、
 *   实际残缺的地址列表，且没有任何信号）。
 * 调用方必须把返回值当新对象用——不修改传入的 descriptor（见调用点的展开写法）。
 */
export function expandRelayAliases(db: RelayReader, reportedUrls: string[], runnerId: string): string[] {
  const { byUrl, byGroup } = activeRelayGroupIndex(db)
  const out = new Map<string, string>() // normalized URL → 原始写法（保留第一次出现的那份）

  for (const raw of reportedUrls) {
    const normalized = normalizeRelayUrl(raw)
    if (!out.has(normalized)) out.set(normalized, raw)
    const groupKey = byUrl.get(normalized)
    if (!groupKey) continue // 不在 active 表里，或在但没有分组——不展开
    for (const alias of byGroup.get(groupKey) ?? []) {
      const aliasNormalized = normalizeRelayUrl(alias)
      if (!out.has(aliasNormalized)) out.set(aliasNormalized, alias)
    }
  }

  const urls = [...out.values()].sort()
  if (urls.length > MAX_ENDPOINT_RELAY_URLS) {
    // 打印原始事实（不止结论）：runnerId + 原始上报 + 展开后的数量，排查时不用再猜是
    // 哪台 runner、展开前后差了多少（CLAUDE.md §㊺ 的固定动作）。
    console.error(
      JSON.stringify({
        event: 'runner_endpoint_relay_limit_exceeded',
        runnerId,
        reportedUrls,
        expandedCount: urls.length,
        max: MAX_ENDPOINT_RELAY_URLS,
      }),
    )
    throw new ApiError(
      'RUNNER_ENDPOINT_RELAY_LIMIT_EXCEEDED',
      `runner ${runnerId} 上报地址按别名分组展开后有 ${urls.length} 条，超过上限 ${MAX_ENDPOINT_RELAY_URLS}——需要去 /api/relays 拆分分组配置，不是等它自愈`,
    )
  }
  return urls
}

/** assertRelayGroupConfiguration 抛出的错误——routes/api-relays.ts 翻译成 RELAY_GROUP_TOO_LARGE（409）。 */
export class RelayGroupTooLargeError extends Error {}

/**
 * 管理面写约束（routes/api-relays.ts 的 POST/PATCH/复活分支写完之后、事务提交之前调用）：
 * 1. 每个 active group 自身成员数 ≤ `MAX_ENDPOINT_RELAY_URLS`；
 * 2. 用"写后"的别名索引模拟全部非空 runner descriptor 的展开结果，任何一台 union 超限
 *    都拒绝——只查①防不住"runner 原始上报命中两个分组，单组各自没超但合并后超限"这种
 *    情况（这也是为什么不能只统计 group 自身大小）。
 * 两条任一违反都抛 `RelayGroupTooLargeError`，调用方在同一个 `BEGIN IMMEDIATE` 事务里
 * 捕获后翻译成 API 错误——事务失败自动回滚，绝不会把违反约束的状态提交下去，更不会靠
 * `slice(0, 8)` 悄悄截断成"看起来合法"的数据。
 */
export function assertRelayGroupConfiguration(db: RelayReader): void {
  const { byUrl, byGroup } = activeRelayGroupIndex(db)

  for (const [groupKey, urls] of byGroup) {
    if (urls.length > MAX_ENDPOINT_RELAY_URLS) {
      throw new RelayGroupTooLargeError(
        `relay 分组「${groupKey}」有 ${urls.length} 条 active URL，超过上限 ${MAX_ENDPOINT_RELAY_URLS}`,
      )
    }
  }

  const runnerRows = db
    .select({ id: runnersTable.id, addr: runnersTable.irohEndpointAddr })
    .from(runnersTable)
    .all()
  for (const runner of runnerRows) {
    const reportedUrls = runner.addr?.relayUrls
    if (!reportedUrls || reportedUrls.length === 0) continue
    const expanded = new Set<string>()
    for (const raw of reportedUrls) {
      const normalized = normalizeRelayUrl(raw)
      expanded.add(normalized)
      const groupKey = byUrl.get(normalized)
      if (!groupKey) continue
      for (const alias of byGroup.get(groupKey) ?? []) expanded.add(normalizeRelayUrl(alias))
    }
    if (expanded.size > MAX_ENDPOINT_RELAY_URLS) {
      throw new RelayGroupTooLargeError(
        `runner ${runner.id} 当前上报地址按别名分组展开后会有 ${expanded.size} 条，超过上限 ${MAX_ENDPOINT_RELAY_URLS}`,
      )
    }
  }
}

/**
 * 校验一个 relay URL 是否被允许入库。**沿用启动校验的同一开关**（FORGE_ALLOW_HTTP_RELAY），
 * 不要顺手收紧成只许 https——生产当前就是 dev 模式 HTTP + 豁免在用（docs/manager/08
 * §2.2/§六-6 点名的事），收紧后第一条被拒的就是 http://…gl3:3340。
 * 规则本体从 config.ts 启动校验抽来，不是抄第二份。
 *
 * 2026-08-28 复核补：先校验**可解析性**——`normalizeRelayUrl` 的契约是"非法输入不规范化、
 * 原样返回交给别处去拒"，这里就是那个"别处"。漏 scheme 的 `10.211.218.58:3340` 之类若
 * 放进库，会被原样发布给 client/runner，报错要等到远端 bind 时才炸——WebUI 把误输入的
 * 门槛降低了（以前只有改 env 重启这一条路），入库前必须拦。
 */
export function assertRelayUrlAllowed(url: string, allowHttp: boolean): void {
  try {
    new URL(url)
  } catch {
    throw new RelayUrlRejectedError(`relay URL 无法解析（漏了 scheme？需要形如 http://host:port），实际: ${url}`)
  }
  if (!url.startsWith('https://') && !allowHttp) {
    throw new RelayUrlRejectedError(`relay URL 必须是 https（当前环境未开 FORGE_ALLOW_HTTP_RELAY），实际: ${url}`)
  }
}

/** assertRelayUrlAllowed 抛出的错误——路由层翻译成 INVALID_RELAY_URL（400）。 */
export class RelayUrlRejectedError extends Error {}

/**
 * 启动种子（进程启动时调一次，见 index.ts）：表空 → 把 env（config.relayUrls）写入，
 * addedBy='env-seed'；表非空 → 表为准，env 被忽略时**打一行日志**（不是悄悄忽略——
 * 运维改了 env 却发现没生效，至少日志里有答案），**绝不覆盖表**——否则"热删掉的 relay
 * 重启后复活"（docs/manager/08 §2.1 否掉 env+内存方案的同一条判据）。
 */
export function seedRelaysFromEnv(db: Db, config: Config): void {
  const envUrls = (config.relayUrls ?? []).map(normalizeRelayUrl).filter((u) => u.length > 0)
  const existing = db.select({ id: relaysTable.id }).from(relaysTable).all()
  if (existing.length === 0) {
    if (envUrls.length === 0) return
    const t = Date.now()
    for (const url of envUrls) {
      db.insert(relaysTable).values({ id: newRelayId(), url, addedAt: t, addedBy: 'env-seed' }).run()
    }
    console.log(`[manager] relay 列表首次从 FORGE_IROH_RELAY_URLS 种子 ${envUrls.length} 条（此后以 relays 表为准，env 变更不再生效）`)
    return
  }
  const active = activeRelayUrls(db)
  const envSet = new Set(envUrls)
  const same = active.length === envUrls.length && active.every((u) => envSet.has(u))
  if (!same) {
    console.log(
      `[manager] FORGE_IROH_RELAY_URLS 与 relays 表的活跃集合不一致，忽略 env（表为准；热更/回滚语义见 docs/manager/08 §2.5）——env: [${envUrls.join(', ')}] 表: [${active.join(', ')}]`,
    )
  }
}
