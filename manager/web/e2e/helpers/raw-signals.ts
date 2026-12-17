// manager/web/e2e/helpers/raw-signals.ts —— 四路原始事实（DB / 磁盘 / API / 页面原始文本）
//
// 【设计意图】19 §十：「每条关键清理测试至少同时断言 API/页面、持久状态、磁盘事实」。
// 本文件是"持久状态 + 磁盘事实 + 页面原始文本"的**原始信号**采集层，配合 fixtures/manager.ts
// 的 API 事实，供 assertions.ts 拼成闭环断言。这里只负责"读出原始事实、打印原始事实"
// （CLAUDE.md §㊺：探针一律打印原始事实 + 结论，不要只打结论——失败时的输出和成功同形是
// 最危险的一类缺陷），判断留在 assertions.ts / 用例里。
//
// DB 用 better-sqlite3 只读打开——manager 以 WAL 模式持有同一文件，读连接不会干扰写。
// better-sqlite3 装在 manager/node_modules（web 的依赖树上没有它），Node 解析会沿
// manager/web/e2e/helpers 一路向上找到 manager/node_modules，这是有意为之，不是没装。

import Database from 'better-sqlite3'
import { existsSync, readdirSync, readFileSync, statSync, writeFileSync, mkdirSync } from 'node:fs'
import { join } from 'node:path'

// ── DB 原始事实 ──

export interface ReportRow {
  id: string
  project_id: string
  job_id: string | null
  size_bytes: number
  storage_path: string
  created_at: number
  expires_at: number
}

/** 只读打开 manager 的 SQLite。调用方用完 close（或让 GC 回收；短探针直接查完返回）。 */
export function openDb(dbPath: string): Database.Database {
  return new Database(dbPath, { readonly: true })
}

export function reportRows(dbPath: string): ReportRow[] {
  const db = openDb(dbPath)
  try {
    return db.prepare('select id, project_id, job_id, size_bytes, storage_path, created_at, expires_at from job_reports order by created_at, id').all() as ReportRow[]
  } finally {
    db.close()
  }
}

export function reportRowById(dbPath: string, reportId: string): ReportRow | undefined {
  const db = openDb(dbPath)
  try {
    return db.prepare('select id, project_id, job_id, size_bytes, storage_path, created_at, expires_at from job_reports where id = ?').get(reportId) as ReportRow | undefined
  } finally {
    db.close()
  }
}

/** 通用查询：给用例留一个读任意表（含阶段1 落地的 report_cleanup_* 表）的口子。 */
export function queryAll(dbPath: string, sql: string, ...params: unknown[]): unknown[] {
  const db = openDb(dbPath)
  try {
    return db.prepare(sql).all(...params) as unknown[]
  } finally {
    db.close()
  }
}

/** 一张表的所有列名——阶段1 的三张 cleanup 表结构还没落进 schema，用例要动态读列。 */
export function tableColumns(dbPath: string, table: string): string[] {
  const db = openDb(dbPath)
  try {
    return db.prepare(`pragma table_info(${table})`).all().map((r) => (r as { name: string }).name)
  } finally {
    db.close()
  }
}

// ── 磁盘原始事实 ──

export interface DiskEntry {
  relPath: string
  absPath: string
  sizeBytes: number
  isFile: boolean
}

/** 递归列出目录下所有条目（相对 reportsDir 的路径 + 大小）。不解析内容，只报事实。 */
export function listDisk(reportsDir: string): DiskEntry[] {
  if (!existsSync(reportsDir)) return []
  const out: DiskEntry[] = []
  const walk = (dir: string, prefix: string) => {
    for (const name of readdirSync(dir)) {
      const abs = join(dir, name)
      const rel = prefix ? `${prefix}/${name}` : name
      const st = statSync(abs)
      out.push({ relPath: rel, absPath: abs, sizeBytes: st.isFile() ? st.size : 0, isFile: st.isFile() })
      if (st.isDirectory()) walk(abs, rel)
    }
  }
  walk(reportsDir, '')
  return out
}

export function readDiskBytes(absPath: string): Buffer {
  return readFileSync(absPath)
}

export function diskEntryByRel(reportsDir: string, relPath: string): DiskEntry | undefined {
  return listDisk(reportsDir).find((e) => e.relPath === relPath)
}

// ── 页面原始文本 ──

/** 页面当前 body 文本快照（§㊺ 的"原始事实"——UI 断言前先能打印出页面到底显示了什么）。 */
export async function pageText(page: import('@playwright/test').Page): Promise<string> {
  return (await page.locator('body').innerText()).trim()
}

// ── 快速构造（A 表"哨兵"类用例用）──

export function writeFileAt(reportsDir: string, relPath: string, content: Buffer): string {
  const abs = join(reportsDir, relPath)
  mkdirSync(join(abs, '..'), { recursive: true })
  writeFileSync(abs, content)
  return abs
}
