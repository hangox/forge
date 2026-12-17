// manager/src/index.ts —— 入口：读配置、开库、装配 app、监听端口。
//
// docs/manager/06-部署.md：端口 7878（已定），FORGE_DB_PATH/FORGE_BOOTSTRAP_KEY 环境变量注入。

import http from 'node:http'
import { serve } from '@hono/node-server'
import { WebSocketServer } from 'ws'
import { createApp } from './app.ts'
import { markOrphanedSessions } from './lib/debug-session-registry.ts'
import { closeDb, openDb } from './db/client.ts'
import { importEmbeddedSeedOnStartup } from './lib/client-release-service.ts'
import { loadConfig } from './lib/config.ts'
import { seedRelaysFromEnv } from './lib/relay-list.ts'
import { REPORT_SWEEP_INTERVAL_MS } from './lib/constants.ts'
import { describeReportsDiskCheck, ensureReportsRoot, reportLimits, reportsDiskSpace, reportsRoot, sweepExpiredReports } from './lib/report-store.ts'
import { now } from './lib/time.ts'

const config = loadConfig()
const { sqlite, db } = openDb(config.dbPath)
// Relay 列表首次种子（docs/manager/08 §2.1）：表空 → env 写入；表非空 → 表为准（env 被忽略
// 时打一行日志，绝不覆盖表——否则热删掉的 relay 重启后复活）。必须在 openDb 之后、
// createApp 之前：路由消费的是 relays 表，种子先落表。
seedRelaysFromEnv(db, config)
// CLI 分发的启动期内置种子导入（docs/design/24 §5.3）。位置沿用上面 seedRelaysFromEnv 的
// 先例：openDb 之后、createApp/serve 之前——路由消费的是这三张表，种子必须先落表。
//
// 🔴 **任一步失败就不调用 serve()，进程以非零码退出**，不是打个 warning 带病启动。
// 三种会走到这里的失败：meta 没行但两表已有数据（人为不一致，拒绝猜测）、镜像里的种子
// 缺失/损坏（manifest 读不到、重算 sha256 与 manifest 不符）、落盘 IO 失败。
// 为什么必须响亮：这段代码跑在"换新版本的部署窗口"里，一个"调度面正常、但 /v1/client/*
// 全是坏"的半启用 manager 看起来是活的——运维会以为发布成功了，而全公司装 CLI 的人
// 第一次下载才发现。非零退出会让容器起不来，`docker ps` 当场就能看见。
try {
  const seed = await importEmbeddedSeedOnStartup(db, config)
  if (seed.kind === 'skipped_storage_unconfigured') {
    console.warn(
      '[manager] 未配置 FORGE_CLIENT_RELEASES_DIR —— CLI 分发功能关闭：GET /v1/client/* 会以 503 ' +
        'CLIENT_RELEASE_STORAGE_UNCONFIGURED 明确拒绝，/v1/admin/client-releases/* 同样拒绝；' +
        '启动期种子导入也因此不执行。要启用请把它指向持久卷上的大盘（docs/design/24 §5.5）。',
    )
  } else if (seed.kind === 'skipped_already_initialized') {
    console.log(
      `[manager] CLI release store 已在 ${new Date(seed.initializedAt).toISOString()} 初始化过` +
        `（当时种子版本=${seed.seedVersion ?? '(无)'}），本次启动不再导入` +
        '——判据是 meta 有没有行，不是 published 计数：全部版本被 yank 之后重启也**不能**复活。',
    )
  } else if (seed.kind === 'no_seed_needed') {
    console.log('[manager] CLI release store 在事务内复查时已非空，跳过种子导入')
  }
} catch (err) {
  console.error('[manager] ✕ 启动期 CLI 种子导入失败，拒绝启动（不进入 serve）：')
  console.error(err instanceof Error ? err.stack ?? err.message : String(err))
  // 先关库再退出：SQLite 是 WAL，带着未 checkpoint 的连接 exit 会把 -wal 留在盘上，
  // 下次启动虽然能恢复，但"每次失败启动都留一个 wal 文件"会让运维误以为有人在写。
  closeDb(sqlite)
  process.exit(1)
}
const { app, deps } = createApp(db, config)

// Webhook 投递历史保留期清理（docs/design/46 §5.1）：启动期先扫一次，之后每小时清理一次（30 天 / 5000 条上限）。
deps.webhookDispatcher.sweepOldDeliveries(now())
const webhookSweepTimer = setInterval(() => {
  try {
    deps.webhookDispatcher.sweepOldDeliveries(now())
  } catch (err) {
    console.error('[manager] Webhook 投递历史清理失败', err)
  }
}, 60 * 60 * 1000)
webhookSweepTimer.unref()

// 远程求助会话的启动期补记（docs/design/36 §7.6）：内存是真相源，进程一重启，库里所有
// `ended_at` 为空的行对应的会话就都不存在了。不补记的话它们会永远停在"进行中"，
// 于是**"manager 崩了导致会话中断"和"这个会话还在跑"在管理页上长得一模一样**。
// 位置沿用上面两条种子的先例：openDb 之后、serve 之前。**只在有行被补记时才打日志**
// ——每次启动都打一行"0 条"会让真正的那一次淹在噪音里。
{
  const orphaned = markOrphanedSessions(db, now())
  if (orphaned > 0) {
    console.log(`[manager] 把 ${orphaned} 条未结束的求助会话补记为 manager_restart（进程重启前它们是活的）`)
  }
}

// runner↔manager 反向隧道（#54）——`@hono/node-server` 的 `upgradeWebSocket` 助手只有在
// `serve()` 收到一个 `{noServer: true}` 的 `WebSocketServer` 实例时才会真的把 WS Upgrade
// 请求接进来（不传就完全不处理 `'upgrade'` 事件，见该包 `src/server.ts` 的实现）；
// `noServer: true` 是必须的——意味着"不要自己监听端口，交给外面的 http.Server 决定什么
// 时候升级"，跟 `serve()` 自己起的那个 http.Server 是同一个，不是另开一个端口。
// 客户端日志上传（2026-08-27）：报告目录的保留期清理。上传路径上也会顺手清一次，这个
// 定时器管的是"长期没人上传时，过期文件别一直占着盘"。目录没配 = 功能关闭，明确说出来
// （**不静默**：不配却什么都不说，会让人以为客户端没传，而不是这台 manager 根本没开）。
const reportsDir = reportsRoot(config)
if (reportsDir) {
  await ensureReportsRoot(reportsDir)
  console.log(`[manager] 客户端日志存储目录 = ${reportsDir}（保留 7 天，单份 200MB，总量 200GB；必须指向大盘，见 docs/manager/06-部署.md）`)
  // 盘比上限还小 → 淘汰永远来不及触发，先撑爆的是盘（且常与 SQLite 同卷）。开机就说出来，
  // 不要等写满那天才发现——理由见 report-store.ts 的 describeReportsDiskCheck。
  const space = await reportsDiskSpace(reportsDir)
  const diskCheck = describeReportsDiskCheck({
    totalBytes: space?.totalBytes ?? null,
    freeBytes: space?.freeBytes ?? null,
    capBytes: reportLimits(config).totalCapBytes,
  })
  if (diskCheck.level === 'ok') console.log(`[manager] ${diskCheck.message}`)
  else console.warn(`[manager] ⚠️ ${diskCheck.message}`)
  const timer = setInterval(() => {
    void sweepExpiredReports(db, reportsDir, now()).catch((err) => console.error('[manager] 报告保留期清理失败', err))
  }, REPORT_SWEEP_INTERVAL_MS)
  timer.unref()
} else {
  console.warn(
    '[manager] 未配置 FORGE_REPORTS_DIR —— 客户端日志上传功能关闭，POST /v1/reports 会以 503 REPORT_STORAGE_UNCONFIGURED 明确拒绝。' +
      '要启用请把它指向服务器上的大盘（docs/manager/06-部署.md「客户端日志上传的存储目录」）。',
  )
}

const wss = new WebSocketServer({ noServer: true })

const server = serve({ fetch: app.fetch, port: config.port, websocket: { server: wss } }, (info) => {
  console.log(`[manager] listening on :${info.port}（db=${config.dbPath}）`)
})
if (server instanceof http.Server) {
  // Node 默认 keepAliveTimeout 仅 5 秒，易与反代或前端连接池复用竞态触发 502 ECONNRESET；
  // 调大到 65 秒，并保证 headersTimeout 严格大于 keepAliveTimeout。
  server.keepAliveTimeout = 65_000
  server.headersTimeout = 66_000
}
