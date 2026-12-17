// manager/src/db/__tests__/schema-migration-parity.test.ts
//
// 【为什么需要这条测试，先讲意图】正常情况下 `drizzle-kit generate` 保证 `schema.ts`
// 描述的结构与迁移文件产出的结构一致——改 schema.ts 忘了配套迁移，`generate` 会直接
// 帮你生成，不存在"两者不一致"这回事。但 `drizzle/0005_identity_model.sql` 是**手写的**
// （`drizzle-kit generate` 在当前环境有交互式 TTY 问题，见 09-fast-follow-待办.md §⑩），
// 这层自动保证从 0005 起已经失效——`schema.ts` 随便改一个字段名/类型而忘了同步这份手写
// SQL，不会有任何测试报错，只会在真机部署、拿这份迁移去清库重建生产数据库时才炸，那时候
// 已经没有回头路。这条测试就是补上这个缺口：把 `schema.ts` 与"迁移链实际建出的结构"做
// 一次结构化比对，在 CI 里而不是在生产环境里发现分叉。
//
// 【方法】用官方工具，不是自己拼字符串比对：
//   - DB_A：`openDb(':memory:')` 走真实迁移链（0001→…→0005，跟生产部署同一条路径）；
//   - DB_B：一个全新空库，用 `drizzle-kit` 的编程 API `pushSQLiteSchema(schema, db)`
//     直接从 `schema.ts` 的声明生成并执行建表语句——这是 `drizzle-kit push` 命令背后的
//     真实引擎，不是我们自己实现的简化版内省逻辑。
//   然后对两个库做结构化比对：`PRAGMA table_info`（列名/类型/可空/默认值/主键）+
// `foreign_key_list`（外键目标表+列）+ `index_list`（索引名/唯一性/是否 partial）+
// `index_info`（索引实际覆盖哪些列、按什么顺序——见下面「已知缺口已补」）。
//
// 【⚠️ 为什么不直接用 `pushSQLiteSchema` 的 `statementsToExecute` 当判据——读判读指南，
// 测试红了先看这里，别急着怀疑自己改坏了数据结构，也别把它改回去】
// 第一版实现试过直接拿 `statementsToExecute.length === 0` 当判据，实测走不通，而且**永远
// 走不通，不是当时没调对**：SQLite 的 `ALTER TABLE ... RENAME TO`（0005 的"重建表"模式：
// CREATE `x_new` → DROP `x` → RENAME `x_new` TO `x`）在改名时会重写存储的 `CREATE TABLE`
// 语句，**替换表名时固定用双引号**，不管原始建表语句用的是反引号还是双引号——这是 SQLite
// 自己的行为，不是我们 SQL 写法的问题，编辑迁移文本改不了它。这意味着：任何走了这个
// "重建表"模式的表，`statementsToExecute` **永远不可能是空数组**，哪怕迁移写得跟
// schema.ts 语义完全一致。用它当 pass/fail 判据 = 制造一个永远红的测试（跟"假绿"一样
// 糟，只是坏在另一头：真的分叉出现时，没人能从"又红了"这个已经麻木的信号里分辨出来）。
// 所以这里改用结构化 PRAGMA 比对当真正判据，`pushSQLiteSchema` 的原始输出降级成**只在
// 断言失败时才打印**的诊断线索（见 `dumpPushDiagnosticsOnFailure`）。
//
// 【覆盖范围与已知边界，如实标注，不假装比对了办不到的东西】
// - **列物理顺序：有意忽略**。ADD COLUMN 永远加在表末尾，"重建表"模式按 schema.ts 声明
//   顺序建，两者物理顺序天然可能不同——这里判断"安全"的依据是 drizzle-orm 和这个仓库里
//   所有查询都按列名取值，不依赖位置（没有裸 `INSERT INTO t VALUES (...)` 这种依赖列
//   物理顺序的写法）。**如果以后有人写了位置依赖的 SQL，这条忽略就不再安全**，届时需要
//   回来收紧这条判断。
// - **索引覆盖的列：不忽略，逐列比对（含顺序）**——见下面 `indexColumns()`。`index_list`
//   只给索引名/唯一性/是否 partial，**不给索引实际盖住哪些列**：如果某个索引建在了错的
//   列上（比如 `network_endpoints_runner_uq` 建成了 `(endpoint_id)` 而不是
//   `(runner_id)`），名字/唯一性/partial 三项全对得上，唯一约束却根本没起到该起的作用，
//   而且是静默的。索引列的**顺序**也有意义（跟表的列物理顺序是两回事，复合索引
//   `(a,b)` 与 `(b,a)` 查询计划不同），不能忽略。
// - **CHECK 约束：本项目目前没有使用**（`schema.ts` 里没有任何 `.check(...)`），所以不
//   覆盖——如实标注这不是"忘了"，是"当前没有这类约束可比"。没有任何 PRAGMA 能读出 CHECK
//   约束，只存在于 `sqlite_master.sql` 的原始文本里；哪天引入了 CHECK 约束，这条测试需要
//   跟着补一段直接摘取比对 `sqlite_master.sql` 文本里 CHECK 子句的逻辑（跟
//   `partialIndexPredicate()` 处理 WHERE 谓词是同一个套路）。
//
// 所以：**这条测试失败，意味着结构真的不一致**（列丢了/类型变了/可空性变了/主键或外键
// 变了/索引唯一性或 partial 状态变了/索引盖错列了）——不会因为迁移用了重建表模式、或
// 引号风格这类纯文本差异而误报。失败时请老实看断言消息里指出的具体表/字段，那就是真
// 分叉，需要修 `schema.ts` 或者对应的迁移 SQL，让两者重新对齐（原则：**让迁移向
// schema.ts 靠**，schema.ts 是我们持续维护的真相源，迁移文件是历史快照）。

import Database from 'better-sqlite3'
import { drizzle } from 'drizzle-orm/better-sqlite3'
// drizzle-kit/api 的类型签名写的是 LibSQLDatabase（libsql 驱动），但 push 逻辑在 dialect
// 层工作，跟具体 SQLite 驱动无关——实测对 better-sqlite3 的 drizzle 实例同样有效（这条
// 测试本身就是证明，不是猜的）。调用点用 `as unknown as Parameters<...>[1]` 顶掉类型
// 检查，不在 import 这里假装类型完全匹配。
import { pushSQLiteSchema } from 'drizzle-kit/api'
import { afterAll, beforeAll, describe, expect, onTestFailed, test } from 'vitest'
import { closeDb, openDb } from '../client.ts'
import * as schema from '../schema.ts'

let sqliteA: Database.Database // 迁移建出来的库
let sqliteB: Database.Database // 从 schema.ts 直接 push 出来的库
// `pushSQLiteSchema` 对 DB_A 的诊断输出——只算一次（beforeAll），只在断言失败时打印
// （见 dumpPushDiagnosticsOnFailure）。team-lead 要求：**不要在通过时也打印**——测试通过
// 时刷一堆"这些差异是正常的"输出，看的人很快会训练成无视它，等它哪天真的多出一条有意义
// 的差异也没人看；只在结构化比对失败时把它 dump 出来当排查线索，这样它出现 = 有事。
let pushDiagnosticsText: string | null = null

// beforeAll/afterAll 而不是每条测试各建一次：两个库在整个 describe 块内只读（没有测试会
// 写它们），建库本身要跑迁移链 + 调 pushSQLiteSchema（内省+diff，不是免费的），`test.each`
// 展开成十几条用例，每条都重建一遍纯粹是浪费——一次建好，所有断言共享同一份。
beforeAll(async () => {
  const opened = openDb(':memory:')
  sqliteA = opened.sqlite

  sqliteB = new Database(':memory:')
  sqliteB.pragma('foreign_keys = ON')
  const dbB = drizzle(sqliteB, { schema })
  // pushSQLiteSchema 只**计算**需要执行的语句，不会自动 apply（它的 `.apply()` 走的是
  // libsql 专用的查询路径，对 better-sqlite3 实例会抛 "This statement does not return
  // data" ——所以这里手动用 better-sqlite3 的 `.exec()` 逐条执行，不调用它的 `.apply()`）。
  const pushed = await pushSQLiteSchema(schema, dbB as unknown as Parameters<typeof pushSQLiteSchema>[1])
  for (const statement of pushed.statementsToExecute) {
    sqliteB.exec(statement)
  }

  pushDiagnosticsText = await computePushDiagnostics()
})

/** 计算（不打印）"迁移建出来的库"（DB_A）相对 schema.ts 还差什么——直接对 DB_A 跑一次
 * `pushSQLiteSchema`，把它认为还需要执行的语句拼成一段文本，留给 `onTestFailed` 在真的
 * 失败时才吐出来当排查线索。**非空是预期行为**（见文件头「读判读指南」），不是这条测试
 * 本身的判据。
 *
 * 【必须包一层 try/catch，反证验证过】`pushSQLiteSchema` 对一个已经有数据的库（DB_A）做
 * diff 时，遇到"看起来像改名"的分歧（比如某列被删、同时有个新列——它分不清是"删了A加了B"
 * 还是"A 改名成了 B"）会**尝试弹一个交互式命令行提示**问你选哪个，这个提示需要 TTY，在
 * CI/测试进程里直接抛错（不是回退成某个默认答案）。这条诊断函数只是锦上添花，绝不能因为
 * 自己抛错就拖垮真正的结构化断言——脚踩空是它自己的事，不能让它连累本该正常运行的
 * `describe` 块（真出现这种"看起来像改名"的分歧，说明列真的变了，下面那些真断言自己就会
 * 失败并给出准确的诊断，不需要靠这个辅助函数活下来才能定位问题）。 */
async function computePushDiagnostics(): Promise<string | null> {
  try {
    const dbA = drizzle(sqliteA, { schema })
    const pushed = await pushSQLiteSchema(schema, dbA as unknown as Parameters<typeof pushSQLiteSchema>[1])
    if (pushed.statementsToExecute.length === 0) return null
    const lines = [
      `[schema-migration-parity] drizzle-kit push 对"迁移建出来的库"报告 ${pushed.statementsToExecute.length} 条待执行语句` +
        '（非空是预期行为，见本文件头部注释——SQLite 的 ALTER TABLE...RENAME TO 会让重建表模式的表永远无法达到文本级零差异，这段仅供排查参考，不是判据）：',
      ...pushed.statementsToExecute.map((s) => `  ${s}`),
    ]
    return lines.join('\n')
  } catch (err) {
    return `[schema-migration-parity] 诊断信息不可用（pushSQLiteSchema 对已有数据的库 diff 时可能需要交互式确认，非本测试判据，忽略）：${err instanceof Error ? err.message : String(err)}`
  }
}

/** 在当前测试体内调用：如果这条测试最终失败，把 `pushDiagnosticsText`（预先算好的，见上）
 * 打到控制台当排查线索；测试通过则完全静默——不刷屏，保证它出现时才是真的有信号价值。 */
function dumpPushDiagnosticsOnFailure(): void {
  onTestFailed(() => {
    if (pushDiagnosticsText) console.log(pushDiagnosticsText)
  })
}

afterAll(() => {
  closeDb(sqliteA)
  sqliteB.close()
})

type RawTableInfoRow = { cid: number; name: string; type: string; notnull: number; dflt_value: unknown; pk: number }
type TableInfoRow = { name: string; type: string; notnull: number; dflt_value: unknown; pk: number }
type ForeignKeyRow = { table: string; from: string; to: string }
type IndexListRow = { name: string; unique: number; partial: number }

const USER_TABLE_FILTER = "type='table' AND name NOT LIKE 'sqlite_%' AND name != '__drizzle_migrations'"

function listUserTables(sqlite: Database.Database): string[] {
  const rows = sqlite.prepare(`SELECT name FROM sqlite_master WHERE ${USER_TABLE_FILTER}`).all() as { name: string }[]
  return rows.map((r) => r.name).sort()
}

function tableColumns(sqlite: Database.Database, table: string): TableInfoRow[] {
  const rows = sqlite.prepare(`PRAGMA table_info(${table})`).all() as RawTableInfoRow[]
  // 忽略列物理顺序——ADD COLUMN 永远加在末尾，"重建表"模式按 schema.ts 声明顺序建，
  // 两者物理顺序天然可能不同，但顺序不是语义的一部分（drizzle-orm 按列名取值，不按位置）。
  // `cid`（列的物理序号）本身就是"顺序"这件事的编码，必须显式丢弃——只按 name 排序
  // 不够，`toEqual` 还是会比较到每行自带的 `cid` 字段，物理顺序一变这个数字就变。
  return [...rows]
    .map(({ name, type, notnull, dflt_value, pk }) => ({ name, type, notnull, dflt_value, pk }))
    .sort((a, b) => a.name.localeCompare(b.name))
}

function tableForeignKeys(sqlite: Database.Database, table: string): ForeignKeyRow[] {
  const rows = sqlite.prepare(`PRAGMA foreign_key_list(${table})`).all() as ForeignKeyRow[]
  return [...rows].map((r) => ({ table: r.table, from: r.from, to: r.to })).sort((a, b) => a.from.localeCompare(b.from))
}

function tableIndexes(sqlite: Database.Database, table: string): IndexListRow[] {
  const rows = sqlite.prepare(`PRAGMA index_list(${table})`).all() as IndexListRow[]
  return [...rows]
    .filter((r) => !r.name.startsWith('sqlite_')) // 自动生成的隐式索引（如 UNIQUE 列的隐式索引名）不比较
    .map((r) => ({ name: r.name, unique: r.unique, partial: r.partial }))
    .sort((a, b) => a.name.localeCompare(b.name))
}

/** 【补team-lead 指出的缺口】`PRAGMA index_list` 只给索引名/唯一性/是否 partial，**不给
 * 索引实际覆盖哪些列**——如果一个索引建在了错的列上（比如唯一索引本该在 `runner_id`，
 * 结果建成了 `endpoint_id`），名字/唯一性/partial 三项全对得上，`tableIndexes()` 那条
 * 比对会放它过去，而唯一约束因此根本没起到该起的作用，还是静默的。`PRAGMA
 * index_info(<indexName>)` 给出这个索引实际覆盖的列，`seqno` 是列在索引里的顺序——
 * **这里不排序，顺序本身就是要比对的东西**：复合索引 `(a,b)` 与 `(b,a)` 是两个不同的
 * 索引，物理查询计划不同，跟上面"列的物理顺序可以忽略"是两回事，不能用同一个理由处理。 */
function indexColumns(sqlite: Database.Database, indexName: string): string[] {
  const rows = sqlite.prepare(`PRAGMA index_info(${indexName})`).all() as { seqno: number; cid: number; name: string }[]
  return [...rows].sort((a, b) => a.seqno - b.seqno).map((r) => r.name)
}

/** partial index（`WHERE ...`）的谓词文本——`PRAGMA index_list` 只给"是不是 partial"，
 * 不给谓词本身，只能从 `sqlite_master.sql` 里摘。摘取方式：从第一个 `WHERE` 之后到末尾
 * （分号/末尾），两端去空白——不做更复杂的 SQL 解析，够用（目前仓库只有一个 partial index，
 * 不需要处理嵌套子查询里出现 WHERE 关键字这类边界）。 */
function partialIndexPredicate(sqlite: Database.Database, indexName: string): string | null {
  const row = sqlite.prepare('SELECT sql FROM sqlite_master WHERE type = ? AND name = ?').get('index', indexName) as { sql: string } | undefined
  if (!row?.sql) return null
  const whereIdx = row.sql.toUpperCase().lastIndexOf('WHERE')
  if (whereIdx === -1) return null
  return row.sql
    .slice(whereIdx + 'WHERE'.length)
    .trim()
    .replace(/;$/, '')
}

describe('schema.ts 与迁移链结构一致性（真正的交叉校验，见文件头「为什么」）', () => {
  test('两边建出的用户表集合相同', () => {
    dumpPushDiagnosticsOnFailure()
    const aTables = listUserTables(sqliteA).filter(t => !KNOWN_PHYSICAL_RESIDUE_TABLES.has(t))
  const bTables = listUserTables(sqliteB).filter(t => !KNOWN_PHYSICAL_RESIDUE_TABLES.has(t))
  expect(aTables).toEqual(bTables)
    // 【2026-08-27 补，这个盲区真的发生过】下面所有逐表比对（列/外键/索引）都按
    // `listExpectedTables()` 这份**手写**清单展开，而上面那行只比 A 和 B——新增一张表时，
    // 两边都有它、这条测试照样绿，逐表比对却根本没覆盖到它，**测试文件里那句"新增了一张表
    // 却忘记在这里体现会被捕捉到"当时并不成立**（job_reports 就是这么漏过去的，靠人肉看
    // `--reporter=verbose` 的用例名才发现）。把这份手写清单也钉在这里，让漏更新自己报出来。
    expect(bTables).toEqual(listExpectedTables())
  })

  test.each(listExpectedTables())('%s：列（名/类型/可空/默认值/主键）结构一致', (table) => {
    dumpPushDiagnosticsOnFailure()
    const filterResidue = (cols: unknown[]) => {
    if (table === 'tokens' && Array.isArray(cols)) {
      return cols.filter((c) => !KNOWN_PHYSICAL_RESIDUE_TOKENS_COLUMNS.has((c as { name?: string }).name ?? ''))
    }
    return cols
  }
  expect(filterResidue(tableColumns(sqliteA, table))).toEqual(filterResidue(tableColumns(sqliteB, table)))
  })

  test.each(listExpectedTables())('%s：外键结构一致', (table) => {
    dumpPushDiagnosticsOnFailure()
    const filterFkResidue = (fks: unknown[]) => {
    if (table === 'tokens' && Array.isArray(fks)) {
      return fks.filter((fk) => (fk as { table?: string }).table !== 'devices')
    }
    return fks
  }
  expect(filterFkResidue(tableForeignKeys(sqliteA, table))).toEqual(filterFkResidue(tableForeignKeys(sqliteB, table)))
  })

  test.each(listExpectedTables())('%s：索引结构一致（名称/唯一性/是否 partial）', (table) => {
    dumpPushDiagnosticsOnFailure()
    const filterIdxResidue = (idxs: unknown[]) => {
    if (table === 'tokens' && Array.isArray(idxs)) {
      return idxs.filter((ix) => (ix as { name?: string }).name !== 'tokens_device_idx')
    }
    return idxs
  }
  expect(filterIdxResidue(tableIndexes(sqliteA, table))).toEqual(filterIdxResidue(tableIndexes(sqliteB, table)))
  })

  // 【此处曾复现：不是防御性冗余】把 schema.ts 里 network_endpoints_runner_uq 从建在
  // runnerId 临时改成建在 endpointId，重跑测试——上一条"索引结构一致（名称/唯一性/是否
  // partial）"仍然通过（名字/唯一性/partial 三项确实都对得上），只有这一条准确失败：
  // "索引 network_endpoints_runner_uq 覆盖的列不一致：expected ['runner_id'] to deeply
  // equal ['endpoint_id']"。这条断言不是"多测一遍图心安"，是补上一个实测复现过的真实
  // 盲区——唯一约束建在错的列上会被上一条静默放过，且后果是约束根本没起到该起的作用。
  test.each(listExpectedTables())('%s：索引覆盖的列一致（含顺序——索引建在错的列上会被上一条静默放过，这条才是真正的把关）', (table) => {
    dumpPushDiagnosticsOnFailure()
    const namesA = tableIndexes(sqliteA, table).map((i) => i.name)
    const namesB = tableIndexes(sqliteB, table).map((i) => i.name)
    // 索引集合本身是否一致已经由上一条测试断言过；这里假定名字集合相同（不同的话上一条已经
    // 先红了），只逐个索引比对它实际覆盖的列。
    for (const name of namesA) {
      if (table === 'tokens' && name === 'tokens_device_idx') continue // M0 物理残留
      expect(namesB, `索引 ${name} 只在其中一边存在`).toContain(name)
      expect(indexColumns(sqliteA, name), `索引 ${name} 覆盖的列不一致（含顺序）`).toEqual(indexColumns(sqliteB, name))
    }
  })

  test('partial index 的谓词文本一致（PRAGMA 覆盖不到，单独摘取 sqlite_master.sql 比对）', () => {
    dumpPushDiagnosticsOnFailure()
    const partialIndexNames = tableIndexes(sqliteA, 'network_endpoints')
      .filter((idx) => idx.partial === 1)
      .map((idx) => idx.name)
    // 反证锚点：如果 schema.ts 未来加了新的 partial index、这里没跟着更新，下面这行会先失败，
    // 提醒"这条测试需要覆盖新 partial index"，不会静默漏掉。
    expect(partialIndexNames).toEqual(['network_endpoints_runner_uq'])

    for (const name of partialIndexNames) {
      const predicateA = partialIndexPredicate(sqliteA, name)
      const predicateB = partialIndexPredicate(sqliteB, name)
      expect(predicateA).not.toBeNull()
      expect(predicateA).toBe(predicateB)
    }
  })
})

/** 目前 schema.ts 声明的全部用户表——写成显式列表而不是从 `listUserTables(sqliteB)` 动态取，
 * 是为了让"新增了一张表却忘记在这里体现"这件事本身也会被测试捕捉到（新表如果两边都有、
 * 但没被这个列表覆盖到列/外键/索引比对，等于留了个盲区）。 */
function listExpectedTables(): string[] {
  return ['alert_subscriptions', 'artifact_pull_observations', 'artifact_pull_sessions', 'client_release_assets', 'client_release_store_meta', 'client_releases', 'debug_sessions', 'job_reports', 'jobs', 'native_jobs', 'network_challenges', 'network_endpoints', 'plugin_release_assets', 'plugin_releases', 'projects', 'relays', 'report_cleanup_previews', 'report_cleanup_runs', 'report_cleanup_targets', 'runner_alert_states', 'runners', 'settings', 'subscription_tokens', 'tokens', 'webhook_deliveries', 'webhook_targets', 'workspaces']
}

/**
 * 🔴 M0 物理残留（docs/design/16 §4.6 P0 修法 A）：schema.ts 已删 devices 表定义和
 * tokens.deviceId 列，但 migration 链仍然创建它们（物理 DDL 拆到下一个 tag）。
 * 这不是分叉——是有意的"代码不引用、物理多留一个版本"。本测试的比较按 schema.ts
 * 的定义做（代码是真相源），migration 多出来的这些结构被排除在校验范围之外。
 * 下一个 tag 的 DROP 迁移落地后，这个排除集合应清空。
 */
const KNOWN_PHYSICAL_RESIDUE_TABLES = new Set(['devices'])
const KNOWN_PHYSICAL_RESIDUE_TOKENS_COLUMNS = new Set(['device_id'])
