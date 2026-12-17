// A方案只增加nullable退役列，不重建历史表、不改变任何外键。
import { mkdtempSync, readFileSync, writeFileSync, mkdirSync, copyFileSync, rmSync } from 'node:fs'
import { join } from 'node:path'
import { tmpdir } from 'node:os'
import BetterSqlite3 from 'better-sqlite3'
import { drizzle } from 'drizzle-orm/better-sqlite3'
import { migrate } from 'drizzle-orm/better-sqlite3/migrator'
import { afterEach, expect, test } from 'vitest'
import { MIGRATIONS_FOLDER } from '../client.ts'
import * as schema from '../schema.ts'

type Entry = { idx: number; when: number; tag: string; version: string; breakpoints: boolean }
const journal = JSON.parse(readFileSync(join(MIGRATIONS_FOLDER, 'meta/_journal.json'), 'utf8')) as { entries: Entry[] }
const target = journal.entries.find(e => e.tag === '0028_runner_removal')!
const roots: string[] = []
const connections: BetterSqlite3.Database[] = []
afterEach(() => { for (const db of connections.splice(0)) if (db.open) db.close(); for (const root of roots.splice(0)) rmSync(root, { recursive: true, force: true }) })
function baseline() {
  const root = mkdtempSync(join(tmpdir(), 'forge-retirement-')); roots.push(root)
  mkdirSync(join(root, 'meta'))
  const entries = journal.entries.filter(e => e.when < target.when)
  writeFileSync(join(root, 'meta/_journal.json'), JSON.stringify({ ...journal, entries }))
  for (const entry of entries) copyFileSync(join(MIGRATIONS_FOLDER, entry.tag + '.sql'), join(root, entry.tag + '.sql'))
  const sqlite = new BetterSqlite3(':memory:'); connections.push(sqlite); sqlite.pragma('foreign_keys=ON')
  const db = drizzle(sqlite, { schema }); migrate(db, { migrationsFolder: root })
  db.insert(schema.projects).values({ id: 'prj_test', name: '测试', state: 'active', createdAt: 1 }).run()
  db.insert(schema.tokens).values({ id: 'tok_test', kind: 'project', role: 'admin', hash: 'hash', projectId: 'prj_test', createdAt: 1 }).run()
  sqlite.prepare("INSERT INTO runners(id,name,hostname,http_url,labels,workspace_root,created_at) VALUES('run_test','历史机器','host','http://localhost:7979','[]','/test',1)").run()
  // 【为什么下面的 jobs/runners/job_reports 用原生 SQL，不用 drizzle insert】这个库**停在
  // 0027**，而 drizzle 的 insert 会把表的**全部列**都写进语句——没传的可空列会被显式填 null
  // （实测 job_reports 的 client_endpoint_id/hostname 就是这样被带进去的）。⇒ 用当前 schema
  // 往旧时点库里插数据，等于要求"0027 那一刻这张表已经有今天的所有列"，于是**任何一次给该表
  // 加列都会让这条测试红**。0028 加 `runners.retired_at` 时撞过同一堵墙（所以上面那行 runners
  // 是原生 SQL），0031 给 job_reports 加 `network_diagnosis`（T5）时又撞了一次，0032 给 jobs
  // 加六列（客户端环境诊断）时第三次撞——现在 jobs 也走原生 SQL 了。
  // 判据：往"旧时点库"造数据一律用原生 SQL，只列那个时点存在的列。
  // ⚠️ 剩下三张（projects / tokens / native_jobs）目前仍是 drizzle insert——它们到 0032 为止
  // 没有被任何迁移加过列，所以还不受影响。哪天给它们加列，会以完全相同的方式红，照这里改就行。
  //
  // jobs 这行：只列 0027 时点**存在且 NOT NULL** 的列 + 这次真正要给的几个可空列
  // （runner_id / image_tag），其余可空列一个都不列（列了就等于要求那个时点已经有它）。
  sqlite.prepare(
    "INSERT INTO jobs(id,project_id,project,runner_id,command,artifacts,image_tag,config,sync_rules_hash,status,job_secret,created_at) VALUES('job_test','prj_test','测试','run_test',?,?,NULL,?,'sha256:test','succeeded','test',1)",
  ).run(
    JSON.stringify(['true']),
    JSON.stringify([]),
    JSON.stringify({ tags: [], mounts: [], dockerArgs: {}, env: {}, sync: { exclude: [] }, relay: { enabled: false, role: 'client' }, image: { source: 'none' } }),
  )
  db.insert(schema.nativeJobs).values({ id: 'job_native', projectId: 'prj_test', project: '测试', submitTokenId: 'tok_test', target: 'ios.preflight', runnerId: 'run_test', requestedRunnerId: 'run_test', status: 'succeeded', jobSecret: 'test', createdAt: 1 }).run()
  sqlite.prepare("INSERT INTO job_reports(id,project_id,job_id,size_bytes,storage_path,created_at,expires_at) VALUES('rpt_test','prj_test','job_test',1,'report',1,2)").run()
  return { sqlite, db }
}
test('0028严格晚于冻结0027，仅增加列，无目标删除/重建/FK开关', () => {
  expect(target.when).toBeGreaterThan(1788923189251)
  const sql = readFileSync(join(MIGRATIONS_FOLDER, target.tag + '.sql'), 'utf8')
  expect(sql).not.toContain('run_jVCRXTnTTHVl')
  expect(sql).not.toMatch(/DROP|DELETE|PRAGMA|CREATE TABLE/i)
  expect(sql).toContain('ADD `retired_at` integer')
})
test('真实旧库升级保留历史、入站引用及全部FK，重复启动不重复加列', () => {
  const { sqlite, db } = baseline()
  // 逐表比对用的投影：**显式列出"0027 时点存在的列"**，而不是 `SELECT *`。
  //
  // 🔴 为什么不能图省事用 `SELECT *`（2026-09-13 起）也不能把这两张表整个拿出来
  // （2026-09-14 复核修正，reviewer 用独立变异实验证过）：
  // - `SELECT *`：`runners`（0028 加 `retired_at`）、`job_reports`（0031 加 `network_diagnosis`）
  //   与 `jobs`（0032 加客户端环境诊断六列）的列数在迁移前后不同 ⇒ before/after 天然不等
  //   ⇒ 这条比对会退化成"加列即红"，而它要测的是"历史行还在、值一个没变"。
  // - **但把它们整表移出比对同样不行**：那样"行集合不变"（没有多插/少插行）这项检查就没了。
  //   reviewer 的独立变异实验：给迁移里多插一行 job_reports，**移出后完全抓不到**，移出前能抓到。
  // - 显式投影两头都要：加列不红 ✓、行数与每一列的值仍全等 ✓、真有列被删/改名会**当场 SQL 报错** ✓
  //   （这比原来的 `SELECT *` 还多一道响的防线）。
  // 新增的可空列对历史行的取值由下面三条专用断言钉（那三张表的投影刻意看不到新列）。
  //
  // 0027 时点 `jobs` 的全部 41 列。**现取的，不是照抄 schema.ts**——schema.ts 是"今天"的
  // 形态，正是它一直在往前走。取法：用 0000..0027 的迁移建一个空库，读 `PRAGMA table_info(jobs)`。
  // 0032 给 jobs 加了六列之后，它跟 runners/job_reports 一样不能再写 `*`（`*` 会让
  // before/after 因列数不同而天然不等，这条比对就退化成"加列即红"）。
  const JOBS_COLUMNS_AT_0027 = [
    'id', 'project_id', 'project', 'workspace_tag', 'client_endpoint_id', 'submitted_by_hostname',
    'transport', 'runner_id', 'command', 'artifacts', 'image_tag', 'config', 'sync_rules_hash',
    'status', 'job_secret', 'job_secret_expires_at', 'lease_expires_at', 'reservation_id',
    'reserved_version', 'runner_epoch', 'execution_id', 'uncertain_since', 'cancel_requested_at',
    'cancel_ack_at', 'cancel_fenced', 'created_at', 'promoted_at', 'ready_at', 'assigned_at',
    'started_at', 'finished_at', 'artifacts_result', 'error', 'error_code', 'allocation_stats',
    'sync_stats', 'execution_stats', 'phase', 'submitted_by_endpoint_id', 'canceled_by_kind', 'canceled_by',
  ].join(', ')
  const specs: [string, string][] = [
    ['jobs', JOBS_COLUMNS_AT_0027],
    ['native_jobs', '*'],
    ['tokens', '*'],
    ['projects', '*'],
    ['job_reports', 'id, project_id, job_id, client_endpoint_id, hostname, size_bytes, storage_path, created_at, expires_at'],
    ['runners', 'id, name, hostname, http_url, labels, workspace_root, created_at'],
  ]
  const rows = () => specs.map(([table, cols]) => sqlite.prepare(`SELECT ${cols} FROM ${table}`).all())
  const before = rows()
  const jobBefore = sqlite.prepare('SELECT * FROM jobs').get()
  const runnerBefore = sqlite.prepare('SELECT * FROM runners').get()
  const reportBefore = sqlite.prepare('SELECT * FROM job_reports').get()
  const fks = () => ['jobs', 'native_jobs', 'job_reports'].map(table => sqlite.pragma('foreign_key_list(' + table + ')'))
  const beforeFks = fks()
  migrate(db, { migrationsFolder: MIGRATIONS_FOLDER })
  expect(rows()).toEqual(before)
  // jobs 同形态：0032 加的六列（客户端环境诊断）+ 0034 加的一列（合成测试构建的隐藏开关）
  // 对历史行**全是 null**，其余 41 列一个不许变。
  // 它们可空/不回填是那两次迁移各自写在文件头里的契约，这条断言就是那个契约的守卫——
  // 哪天有人给它们加 DEFAULT，这里当场红。
  // 🔴 client_git_dirty 尤其要钉住 null：它一旦变成 0/false，详情页就会把"没测出来"显示成
  // "代码干净"（那是"说了但说错了"，不是少显示一条信息）。
  // 🔴 hidden_at 钉 null 是另一回事：旧行 NULL **就是正确答案**（它们确实从没被隐藏过；
  // 0034 文件头专门区分了这一点——它不是 0032 那种"信息没记下来"的未记录态）。哪天它变成
  // 0/epoch，`hidden_at IS NOT NULL`（"哪些被隐藏了"）就会把全部历史 job 都算进去。
  expect(sqlite.prepare('SELECT * FROM jobs').get()).toEqual({
    ...jobBefore!,
    client_version: null,
    client_platform: null,
    client_os_version: null,
    client_git_commit: null,
    client_git_dirty: null,
    client_invoked_via: null,
    hidden_at: null,
  })
  // 🔴 2026-09-18（docs/design/39 阶段 1，0035 迁移）：0035 是**删列**迁移——它 DROP 了
  // `runners` 的 reported_tags / tags_managed_by_manager / tags_managed_at。所以"拿迁移前的
  // `SELECT *` 直接对等于迁移后"这个写法必然失败，**必须显式把那三列从期望里去掉**。
  // ⚠️ 写成"显式 delete 三个具名 key"而不是"整个对象放宽/只挑几列比对"，是为了保住这条断言
  // 原来的判别力：它要答的问题是「**除了我有意改的，还有别的不一样吗**」（§㊷），
  // 放宽之后任何一次意外的列增删都会溜过去。
  // ⚠️ 反证前提先钉一次：这三列在迁移前**确实存在**（否则下面的 delete 是空操作、这条断言
  // 会静默退化成"什么都没检查"——那正是 §113「改动落地了没」要防的形状）。
  const runnerRowBefore = runnerBefore as Record<string, unknown>
  expect(runnerRowBefore).toHaveProperty('reported_tags')
  expect(runnerRowBefore).toHaveProperty('tags_managed_by_manager')
  expect(runnerRowBefore).toHaveProperty('tags_managed_at')
  // ⚠️ 显式标 Record：`{ ...Record<string,unknown>, retired_at }` 的推断会**丢掉索引签名**
  // （只剩 retired_at），下面三个 `delete` 会变成编译错误。
  // 2026-12-17（0041 迁移）：runners 新增维护窗口与优雅退出宽限 5 个可空列，历史行均为 null。
  const expectedRunnerRow: Record<string, unknown> = {
    ...runnerRowBefore,
    retired_at: null,
    maintenance_until: null,
    maintenance_reason: null,
    maintenance_start_epoch: null,
    graceful_shutdown_until: null,
    graceful_shutdown_epoch: null,
  }
  delete expectedRunnerRow.reported_tags
  delete expectedRunnerRow.tags_managed_by_manager
  delete expectedRunnerRow.tags_managed_at
  expect(sqlite.prepare('SELECT * FROM runners').get()).toEqual(expectedRunnerRow)
  // job_reports 同形态：0031 加的 network_diagnosis（T5）对历史行是 null，其余值一个不许变。
  expect(sqlite.prepare('SELECT * FROM job_reports').get()).toEqual({ ...reportBefore!, network_diagnosis: null })
  // 行集合也要在这里钉一次：上面那次 `rows()` 比对已经覆盖了"不多不少"，但这条断言把
  // "job_reports 恰好只有插入的那一行"写死，防止将来有人把投影写丢（`.get()` 只看第一行，
  // 单独它抓不到多插行——多插的那行只要在末尾就一直看不见）。
  expect(sqlite.prepare('SELECT COUNT(*) AS n FROM job_reports').get()).toEqual({ n: 1 })
  expect(fks()).toEqual(beforeFks)
  expect(sqlite.pragma('foreign_keys', { simple: true })).toBe(1)
  expect(sqlite.pragma('foreign_key_check')).toEqual([])
  expect(() => sqlite.prepare("UPDATE jobs SET runner_id='missing'").run()).toThrow()
  expect(() => sqlite.prepare("UPDATE native_jobs SET requested_runner_id='missing'").run()).toThrow()
  expect(() => sqlite.prepare("DELETE FROM runners WHERE id='run_test'").run()).toThrow()
  migrate(db, { migrationsFolder: MIGRATIONS_FOLDER })
  expect(rows()).toEqual(before)
})
