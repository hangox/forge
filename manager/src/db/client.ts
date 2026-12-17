// manager/src/db/client.ts —— SQLite 连接管理。
//
// docs/manager/01-数据模型.md「迁移与初始化」：
//   PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000; PRAGMA foreign_keys=ON;
//   drizzle-kit generate 产出 SQL 迁移文件进仓库；启动时 migrate() 自动执行——单实例无并发迁移问题。
// docs/manager/06-部署.md：WAL 模式下热拷贝主文件可能缺最近写入（还在 -wal 里），
// 备份走在线 backup() 或先 checkpoint，这两条都是运维操作，不是这个模块要做的事——
// 这个模块只负责"连上、开对模式、跑完迁移"。

import Database from 'better-sqlite3'
import { drizzle } from 'drizzle-orm/better-sqlite3'
import { migrate } from 'drizzle-orm/better-sqlite3/migrator'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import * as schema from './schema.ts'

const __dirname = dirname(fileURLToPath(import.meta.url))
// 导出（不再是模块私有常量）：0024 迁移回归测试（model-bridge.test.ts）需要先对着一份
// "只到 0023"的临时迁移目录跑一次，再对着这份真实目录跑第二次，验证"部署时序没有接缝"
// 这件事本身——从这里复用同一个路径常量，不在测试里重新拼一遍，避免两处路径算法漂移。
export const MIGRATIONS_FOLDER = join(__dirname, '..', '..', 'drizzle')

export type Db = ReturnType<typeof drizzle<typeof schema>>

export interface OpenDbOptions {
  /** 测试用：跳过 migrate()，调用方自己控制建表时机（比如要测"迁移前"的状态）。 */
  skipMigrate?: boolean
}

/**
 * 打开一个 SQLite 连接并跑完迁移。`path` 传 ':memory:' 用于测试——better-sqlite3 原生支持，
 * 每次调用都是全新的空库，天然隔离，不需要额外的 fixture 清理逻辑。
 */
export function openDb(path: string, options: OpenDbOptions = {}): { sqlite: Database.Database; db: Db } {
  const sqlite = new Database(path)

  // 三条基础 PRAGMA，manager/01 点名的顺序无所谓，但都必须在任何查询之前设置好。
  sqlite.pragma('journal_mode = WAL')
  sqlite.pragma('busy_timeout = 5000')
  sqlite.pragma('foreign_keys = ON')
  // WAL 模式下 synchronous=NORMAL 为 SQLite 官方推荐配置，避免每次事务提交全盘 fsync；
  // 配合 64MiB 页缓存、内存临时表与 256MiB mmap 显著降低单连接 IO 与写锁持有时间。
  sqlite.pragma('synchronous = NORMAL')
  sqlite.pragma('cache_size = -65536')
  sqlite.pragma('temp_store = MEMORY')
  sqlite.pragma('mmap_size = 268435456')

  const db = drizzle(sqlite, { schema })

  if (!options.skipMigrate) {
    migrate(db, { migrationsFolder: MIGRATIONS_FOLDER })
  }

  return { sqlite, db }
}

export function closeDb(sqlite: Database.Database): void {
  sqlite.close()
}
