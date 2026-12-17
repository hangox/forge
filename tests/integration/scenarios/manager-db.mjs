// 从 manager 自己的容器内查它的 SQLite 库——不是 HTTP，manager 目前没有
// GET /v1/builds/:id 这类给 client 查询状态的 endpoint（SSE/查询接口不在
// T9 范围）。抽成独立模块是因为 `e2e-fixture-build.mjs` 和 fake-client 的
// 核验脚本都要用同一套查法，重复代码应该抽到统一的地方（而不是两边各写
// 一份、以后改一处忘一处）。
//
// 不能用宿主机 `sqlite3 <路径>` 直读——manager 的 DB 已经从 bind mount 换成
// named volume（见 `tests/integration/compose.yaml` manager 服务 volumes
// 那段注释、`docs/testing/04-集成测试.md` 十三节的完整事故记录），宿主机
// 按路径已经摸不到这个文件，这是故意封死的，不是疏漏。改成 `docker exec`
// 进 manager 自己的容器、开一条**只读**连接查一次就退出——这是安全的：
// 那次事故的根因是 bind mount 下 SQLite 靠 `-shm` 的 mmap 做跨连接计数，
// 容器外单开一条连接、退出关闭时会被误判成"最后一个连接"从而触发
// checkpoint+unlink；named volume 完全活在容器运行时所在的 Linux 文件系统
// 里，不跨那层文件共享（已经用同一个触发动作对照实验过），这条查询反复
// 轮询也不会重现那次事故。
//
// 用 `node -e` 而不是 `sqlite3` CLI——manager 镜像里没装 sqlite3 二进制，但
// better-sqlite3（manager 自己跑起来就依赖它）已经在 /app/node_modules 里，
// 不需要另外装东西。

import { execFileSync } from 'node:child_process'

/** container_name 在 compose.yaml 里是 `${COMPOSE_PROJECT_NAME}-manager`，即
 * `forge-<testRunId>-manager`；调用方一般直接传 `forgeTestRoot`（最后一段
 * 就是 testRunId）算出来，或者在目录约定不一样时自己传显式的容器名。 */
export function managerContainerNameFromTestRoot(forgeTestRoot) {
  return `forge-${forgeTestRoot.split('/').filter(Boolean).pop()}-manager`
}

/**
 * 查 jobs 表任意列，只读连接，查完即退出。
 * @param {string} managerContainerName
 * @param {string} jobId
 * @param {string[]} columns 要查的列名（数据库原始列名，比如 'artifacts_result' 不是 'artifacts'）
 * @returns {object|null} 查不到该行时返回 null
 */
export function queryJobRow(managerContainerName, jobId, columns) {
  const cols = columns.map((c) => `"${c}"`).join(', ')
  const probe = `
    const Database = require('better-sqlite3')
    const db = new Database(process.env.FORGE_DB_PATH, { readonly: true })
    const row = db.prepare('SELECT ${cols} FROM jobs WHERE id = ?').get(${JSON.stringify(jobId)})
    process.stdout.write(JSON.stringify(row ?? null))
  `
  const out = execFileSync('docker', ['exec', managerContainerName, 'node', '-e', probe], { encoding: 'utf-8' })
  return JSON.parse(out || 'null')
}

export function queryRunnerHttp(managerContainerName, runnerId) {
  const probe = `
    const Database = require('better-sqlite3')
    const db = new Database(process.env.FORGE_DB_PATH, { readonly: true })
    const row = db.prepare('SELECT id, http_url FROM runners WHERE id = ?').get(${JSON.stringify(runnerId)})
    process.stdout.write(JSON.stringify(row ?? null))
  `
  const out = execFileSync('docker', ['exec', managerContainerName, 'node', '-e', probe], { encoding: 'utf-8' })
  return JSON.parse(out || 'null')
}
