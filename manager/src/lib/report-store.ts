// manager/src/lib/report-store.ts —— 客户端日志包的存储层（2026-08-27「客户端日志上传」）
//
// 【先讲意图】这一层要保证的只有一件事：**磁盘上的字节和 job_reports 表里的行不会各说各话**。
// 报告包体在文件系统（单份可达 200MB），DB 只存指针——这种"两个存储各存一半"的结构最容易
// 出的问题是漂移：文件删了行还在（点下载 404）、行删了文件还在（磁盘越积越多、总量算不准）。
// 所以本文件把三件事收在一起、不许路由自己拼：写入（含超限即中止）、删除（先删文件再删行）、
// 容量核算（用量口径唯一）。
//
// 三个数字（单份 200MB / 总量 200GB / 保留 7 天）是用户拍板值，见 lib/constants.ts。
// 存储根目录来自 `FORGE_REPORTS_DIR`，**没有默认值**：不配 = 功能关闭并显式报错，理由见
// lib/config.ts 的 `reportsDir` 注释（"缺省 fallback 到容器内路径"是这个仓库踩过的静默
// 数据丢失，报告目录还多一层"写满系统盘"的风险）。
//
// ⚠️ **不做脱敏**（用户明确要求）：日志里可能含 project token / 代理密码，这是已知且被
// 接受的——这是内部系统，脱敏会妨碍定位问题。不要"顺手"在这里加过滤。

import { and, asc, eq, isNull, lt, sql } from 'drizzle-orm'
import { createReadStream } from 'node:fs'
import { lstat, mkdir, open, realpath, rm, stat, statfs, unlink } from 'node:fs/promises'
import { homedir } from 'node:os'
import { dirname, isAbsolute, resolve, sep } from 'node:path'
import { createGunzip } from 'node:zlib'
import type { Db } from '../db/client.ts'
import { jobReports } from '../db/schema.ts'
import type { Config } from './config.ts'
import { REPORT_MAX_BYTES, REPORT_RETENTION_MS, REPORT_TOTAL_CAP_BYTES } from './constants.ts'

export interface ReportLimits {
  /** 单份上限，超过 → 413 REPORT_TOO_LARGE。 */
  maxBytes: number
  /** 报告目录总容量上限，装不下 → 先清最老的，仍装不下才 507 REPORT_STORAGE_FULL。 */
  totalCapBytes: number
  /** 保留期，过期自动清理。 */
  retentionMs: number
}

/**
 * 生产值恒为 constants.ts 里的三个常量；`config.report*` 只是测试注入口（用 200MB/200GB
 * 的真值造数据不现实）。写成一个函数而不是让路由各取各的，是为了"用量口径只有一处"。
 */
export function reportLimits(config: Config): ReportLimits {
  return {
    maxBytes: config.reportMaxBytes ?? REPORT_MAX_BYTES,
    totalCapBytes: config.reportTotalCapBytes ?? REPORT_TOTAL_CAP_BYTES,
    retentionMs: config.reportRetentionMs ?? REPORT_RETENTION_MS,
  }
}

/** 存储根目录；未配置返回 null（调用方据此回 503 REPORT_STORAGE_UNCONFIGURED）。 */
export function reportsRoot(config: Config): string | null {
  return config.reportsDir ?? null
}

/**
 * 相对路径按天分目录：`objects/YYYY-MM-DD/<reportId>.gz`。
 *
 * 【2026-08-30 docs/design/19 阶段 1：从 `YYYY-MM-DD/<reportId>.gz` 换成 `objects/…` 前缀】
 * 旧布局按天直接铺在根目录下，跟"根目录里任何未知条目"没法区分——阶段 0 的旧孤儿盘点、
 * §6.2 的"只扫受管命名空间"都要求报告文件住在一个 manager 独享的命名空间里。`objects/` 就是
 * 这个命名空间：将来扫孤儿只看 `objects/` 且只认严格命名，根目录其它条目永不因"清空报告"
 * 被递归删除。
 *
 * 🔴 **这个函数是写入路径与落库 storagePath 的唯一共享来源**：`routes/reports.ts` 上传时用同
 * 一个 `relPath` 既喂 `writeReportStream`（物理落盘位置）又写进 `job_reports.storagePath`。
 * 两者**必须**永远是同一个值——若只改落盘位置、DB 还存旧 `YYYY-MM-DD/…`，下载和删除会一起
 * 落空（`rm(force:true)` 还会把 ENOENT 吞成"无错误"）。所以"切换布局"只改这一个函数，别在
 * 路由里另拼一份路径。旧行继续按自己 storagePath 里存的那个旧值读/删，不需要数据迁移。
 *
 * 【为什么分目录而不是全平铺】保留期 7 天、按 job 计数不大，平铺在正确性上没问题；分目录
 * 是给**人**用的——运维在机器上 `du -sh` / `ls` 一眼就能看出"哪天堆了多少"，出事时不用先
 * 查库才能知道该去哪儿看。日期用 UTC，跟库里 createdAt（epoch ms）同一个基准，避免机器
 * 时区一改，同一份报告"算在哪天"就变了。
 */
export function reportRelPath(reportId: string, createdAt: number): string {
  const day = new Date(createdAt).toISOString().slice(0, 10)
  return `objects/${day}/${reportId}.gz`
}

/** 相对路径 → 绝对路径，并挡住 `..` 逃逸（storagePath 来自库里，仍然不假设它可信）。 */
export function reportAbsPath(root: string, relPath: string): string {
  const abs = resolve(root, relPath)
  const rootAbs = resolve(root)
  if (abs !== rootAbs && !abs.startsWith(rootAbs + sep)) {
    throw new Error(`report 存储路径越界：${relPath}`)
  }
  return abs
}

export type WriteResult = { kind: 'ok'; sizeBytes: number } | { kind: 'too_large' } | { kind: 'empty' }

/**
 * 把上传流直接落盘，**边写边计数**，超过 maxBytes 立即中止并删掉半截文件。
 *
 * 【为什么必须流式，不能先 `arrayBuffer()` 再判断】200MB 的包，先整个读进内存再检查大小，
 * 等于把"限额检查"放在"已经付出了全部代价"之后——manager 是单实例，OOM 打崩的不是一次
 * 上传，是当时所有 runner/client 依赖的唯一服务（同 constants.ts 的 MAX_REQUEST_BODY_BYTES
 * 那段注释）。这也是为什么 app.ts 要把这条路由从全局 5MiB body-limit 里摘出来单独放行：
 * 全局那道闸是"任何请求都不该这么大"，这条路由是"这里就是要收大东西，但由这里自己管"。
 */
export async function writeReportStream(
  root: string,
  relPath: string,
  body: ReadableStream<Uint8Array> | null,
  maxBytes: number,
): Promise<WriteResult> {
  const abs = reportAbsPath(root, relPath)
  await mkdir(dirname(abs), { recursive: true })

  let size = 0
  const fh = await open(abs, 'w')
  try {
    if (body) {
      const reader = body.getReader()
      for (;;) {
        const { done, value } = await reader.read()
        if (done) break
        if (!value) continue
        size += value.byteLength
        if (size > maxBytes) {
          await reader.cancel().catch(() => {})
          await fh.close()
          await rm(abs, { force: true })
          return { kind: 'too_large' }
        }
        await fh.write(value)
      }
    }
    await fh.close()
  } catch (err) {
    await fh.close().catch(() => {})
    await rm(abs, { force: true })
    throw err
  }

  if (size === 0) {
    await rm(abs, { force: true })
    return { kind: 'empty' }
  }
  return { kind: 'ok', sizeBytes: size }
}

/** 当前占用总量——**唯一口径**：以 DB 行的 sizeBytes 之和为准（不 du 目录）。
 * 理由：删除永远是"先删文件再删行"，所以"行还在"意味着"文件应该还在"，用 DB 求和不会
 * 少算；反过来若以 du 为准，一个被手工删掉的文件会让核算和限额判断各说各话。 */
export function usedReportBytes(db: Db): number {
  const row = db.select({ n: sql<number>`coalesce(sum(${jobReports.sizeBytes}), 0)` }).from(jobReports).get()
  return row?.n ?? 0
}

export type ReportDeleteOutcome =
  | { kind: 'deleted'; freedBytes: number }
  | { kind: 'already_absent' }
  | { kind: 'failed'; error: string }

/**
 * 删一份报告（目标驱动，2026-08-30 docs/design/19 §6.1）。**先 lstat 记录实际文件大小，
 * 再 unlink**——`freedBytes` 来自真实文件，不复用 DB 账面 `sizeBytes`（C5）。
 *
 * 三种结果：
 * - `deleted`：unlink 成功，DB 行删除，freedBytes = lstat 到的实际大小；
 * - `already_absent`：lstat/unlink 报 ENOENT（文件本就不在），DB 行删除，释放 0；
 * - `failed`：非 ENOENT 失败（权限/IO 等），**DB 行保留**——可重试，不再"先删行丢索引"。
 */
export async function deleteReport(db: Db, root: string, target: { id: string; storagePath: string }): Promise<ReportDeleteOutcome> {
  const abs = reportAbsPath(root, target.storagePath)
  let actualBytes: number
  try {
    actualBytes = (await lstat(abs)).size
  } catch (err) {
    if ((err as NodeJS.ErrnoException).code === 'ENOENT') {
      db.delete(jobReports).where(eq(jobReports.id, target.id)).run()
      return { kind: 'already_absent' }
    }
    return { kind: 'failed', error: err instanceof Error ? err.message : String(err) }
  }
  try {
    await unlink(abs)
  } catch (err) {
    if ((err as NodeJS.ErrnoException).code === 'ENOENT') {
      db.delete(jobReports).where(eq(jobReports.id, target.id)).run()
      return { kind: 'already_absent' }
    }
    return { kind: 'failed', error: err instanceof Error ? err.message : String(err) }
  }
  db.delete(jobReports).where(eq(jobReports.id, target.id)).run()
  return { kind: 'deleted', freedBytes: actualBytes }
}

/** 清理过期报告（expiresAt < now）。返回删除条数、失败条数与释放字节（实际 unlink 的结果）。
 * 失败的保留行，留待下一次 sweep 重试（§6.1"非 ENOENT 失败保留行可重试"）。 */
export async function sweepExpiredReports(db: Db, root: string, t: number): Promise<{ deleted: number; failed: number; freedBytes: number }> {
  const rows = db.select().from(jobReports).where(lt(jobReports.expiresAt, t)).all()
  let deleted = 0
  let failed = 0
  let freed = 0
  for (const row of rows) {
    const outcome = await deleteReport(db, root, { id: row.id, storagePath: row.storagePath })
    if (outcome.kind === 'failed') {
      failed += 1
      console.warn(`[manager] 过期报告删除失败（保留行待下次重试）: ${row.id} ${outcome.error}`)
    } else {
      deleted += 1
      freed += outcome.kind === 'deleted' ? outcome.freedBytes : 0
    }
  }
  if (rows.length > 0) {
    console.log(
      JSON.stringify({ event: 'report_retention_sweep', deleted, failed, freedBytes: freed }),
    )
  }
  return { deleted, freedBytes: freed, failed }
}

/**
 * 总容量到顶时的行为——**用户点名要求"不要静默丢弃新上传"，两条路都可以，但必须说得出来**。
 * 这里选的是「先清最老的再收」，并且每清一条都打一行结构化日志（`event=report_evicted`）：
 *
 *   - 选它而不是"直接拒绝新上传"：报告的价值高度偏向新——出问题的人正在等着查**这一次**
 *     的失败，而被顶掉的是 7 天保留期内最老的那些。若反过来拒绝新上传，故障现场就永久
 *     丢失了，而这正是这个功能存在的理由。
 *   - "说得出来"落在两处：被清掉的每一条有日志（谁、多大、哪天的），并且 `evicted` 计数
 *     会回给调用方写进上传响应旁的日志；**清到只剩自己都还装不下**才 507
 *     REPORT_STORAGE_FULL（单份上限 200MB ≪ 总量 200GB，实践中到不了，但这条路必须存在，
 *     否则"装不下"就会变成"悄悄成功了但下一个人的包不见了"）。
 *
 * `keepId` 是刚写进来的这一份，永远不参与淘汰（否则可能把自己刚收的包清掉再返回 201）。
 */
export async function evictUntilFits(
  db: Db,
  root: string,
  opts: { needBytes: number; capBytes: number; keepId: string },
): Promise<{ fits: boolean; evicted: number; freedBytes: number }> {
  let used = usedReportBytes(db)
  if (used + opts.needBytes <= opts.capBytes) return { fits: true, evicted: 0, freedBytes: 0 }

  const candidates = db
    .select()
    .from(jobReports)
    .where(sql`${jobReports.id} <> ${opts.keepId}`)
    .orderBy(asc(jobReports.createdAt), asc(jobReports.id))
    .all()

  let evicted = 0
  let freed = 0
  for (const row of candidates) {
    if (used + opts.needBytes <= opts.capBytes) break
    const outcome = await deleteReport(db, root, { id: row.id, storagePath: row.storagePath })
    if (outcome.kind === 'failed') continue // 行还在，used 不变，试下一条
    used -= row.sizeBytes
    freed += outcome.kind === 'deleted' ? outcome.freedBytes : 0
    evicted += 1
    console.log(
      JSON.stringify({
        event: 'report_evicted',
        reason: 'storage_cap',
        reportId: row.id,
        jobId: row.jobId,
        projectId: row.projectId,
        sizeBytes: row.sizeBytes,
        createdAt: row.createdAt,
      }),
    )
  }
  return { fits: used + opts.needBytes <= opts.capBytes, evicted, freedBytes: freed }
}

// ─────────────────────────────────────────────────────────────────────────────
// 包内 `meta.json` 的读取（T5，2026-09-14）：把客户端写进包里的连通性自诊断结论
// （`network_diagnosis`）解出来，好让管理页不必下载整个包就能看到它。
//
// 包的结构由客户端决定：`crates/forge-client/src/report/bundle.rs` 打的是
// **tar + gzip**，条目顺序是 `client.log`、`meta.json`、（可选）`config.toml`、
// `range-probe-cache.json`、`baseline-files.json`。
//
// 【三条硬约束，每条都对应一种"做错了但什么都不响"】
//   ① **必须流式**：单份包上限 200MB（压缩后），解压后可以是几个 GB，而 manager 是单实例
//      ——`readFileSync` + `gunzipSync` 一次 OOM 打崩的不是一次上传，是所有 runner/client
//      依赖的唯一服务（同 `writeReportStream` 注释里那条）。
//   ② **必须能提前收工**：`meta.json` 排在 `client.log` 之后，所以扫描量最坏等于整个
//      日志；找到它立刻返回、不再往下走（`client.log` 之后还有别的条目）。
//   ③ **失败一律退化成 `null`，绝不 throw**：这一步是**尽力而为的附加信息**，报告本体
//      早已落盘成功（调用点在 `routes/reports.ts` 的上传流程里）。解析失败就不写这一列，
//      不能让"我没读懂这份包"变成"这次上传失败"（同一条原则也写在客户端侧：诊断跑不出来
//      不让 `forge report` 失败）。
// ─────────────────────────────────────────────────────────────────────────────

/** 解压后最多扫描多少字节就放弃。给到 512 MiB：正常包（日志 + 几 KB 元信息）远小于它，
 * 而一个被损坏/异常构造的 gzip 不会让单实例 manager 无限期地空转在解压+扫描上。 */
export const NETWORK_DIAGNOSIS_SCAN_BUDGET_BYTES = 512 * 1024 * 1024

/** `meta.json` 自身的长度上限。正常几 KB（invocations + caveat + 诊断文本）；声明比这大
 * 就不可能是我们的包（tar 头里的 size 字段是文件内容自报的，不能直接信）。 */
const META_JSON_MAX_BYTES = 4 * 1024 * 1024

const TAR_BLOCK_BYTES = 512

/** 从一个 tar 头块里读条目名；全零块（归档结束标记）或读不出名字时返回 `null`。 */
function tarEntryName(block: Buffer): string | null {
  if (block.every((b) => b === 0)) return null
  const nameField = block.subarray(0, 100)
  const nul = nameField.indexOf(0)
  const name = nameField.subarray(0, nul === -1 ? nameField.length : nul).toString('utf8')
  return name.length > 0 ? name : null
}

/** 从 tar 头块里读内容长度（八进制 ASCII，位置 124..136）；读不出数字返回 `null`。 */
function tarEntrySize(block: Buffer): number | null {
  const field = block.subarray(124, 136).toString('ascii').replace(/\0/g, ' ').trim()
  if (field.length === 0) return null
  const size = Number.parseInt(field, 8)
  return Number.isSafeInteger(size) && size >= 0 ? size : null
}

/** tar 里每个条目都按 512 字节对齐，尾部用 NUL 补齐。 */
function tarPaddedSize(size: number): number {
  return Math.ceil(size / TAR_BLOCK_BYTES) * TAR_BLOCK_BYTES
}

/**
 * 把解压后的字节流当 tar 走一遍，只取 `meta.json` 的内容。
 *
 * 只认普通条目与"跳过"两种处理：**不做 longname/PAX 支持**——我们的包由 Rust `tar` crate
 * 以 GNU 头写出，条目名都远短于 100 字节（`meta.json` 只有 9 个字符），永远用不到扩展头；
 * 真遇到扩展头（别人手工构造的包）时会按"读不出名字 ⇒ 放弃"处理，落回 `null`，不会误报。
 */
type MetaExtraction =
  | { kind: 'meta'; data: Buffer }
  /** 归档走完了都没有 `meta.json` 条目（不是我们的包，或包被改过）——与"字段不存在"不同。 */
  | { kind: 'no-meta-entry' }
  /** 解压扫描超过预算就放弃——**这是真实可达的失败**（见 `readNetworkDiagnosis` 的日志说明）。 */
  | { kind: 'budget-exceeded' }
  /** 头块读不出来（全零块出现在元信息之前、八进制 size 字段非法、meta.json 声明得过大）。 */
  | { kind: 'malformed' }

async function extractMetaJson(gunzip: AsyncIterable<Buffer>, scanBudgetBytes: number): Promise<MetaExtraction> {
  const iterator = gunzip[Symbol.asyncIterator]()
  let buffered: Buffer = Buffer.alloc(0)
  let scanned = 0
  // 这两种"取不到"的成因必须分开：调用方要按它决定"记不记一笔日志"（超预算是真实可达的失败，
  // 而流正常结束只是"包到此为止"）。
  let budgetExceeded = false

  /** 取 `n` 字节；流提前结束返回 `null`。`n` 只用于头块与 meta.json，都是小量。 */
  const take = async (n: number): Promise<Buffer | null> => {
    while (buffered.length < n) {
      const next = await iterator.next()
      if (next.done) return null
      scanned += next.value.length
      if (scanned > scanBudgetBytes) {
        budgetExceeded = true
        return null
      }
      buffered = buffered.length === 0 ? next.value : Buffer.concat([buffered, next.value])
    }
    const out = buffered.subarray(0, n)
    buffered = buffered.subarray(n)
    return out
  }

  /** 跳过 `n` 字节——**不把跳过的内容攒进内存**，边拉边丢，内存占用恒定一个 chunk。 */
  const skip = async (n: number): Promise<boolean> => {
    let remaining = n
    while (remaining > 0) {
      if (buffered.length > 0) {
        const drop = Math.min(remaining, buffered.length)
        buffered = buffered.subarray(drop)
        remaining -= drop
        continue
      }
      const next = await iterator.next()
      if (next.done) return false
      scanned += next.value.length
      if (scanned > scanBudgetBytes) {
        budgetExceeded = true
        return false
      }
      buffered = next.value
    }
    return true
  }

  const atEnd = (): MetaExtraction => (budgetExceeded ? { kind: 'budget-exceeded' } : { kind: 'no-meta-entry' })

  for (;;) {
    const header = await take(TAR_BLOCK_BYTES)
    if (!header) return atEnd()
    const name = tarEntryName(header)
    if (name === null) return atEnd() // 全零块 = 归档结束（或坏块）：没有 meta.json
    const size = tarEntrySize(header)
    if (size === null) return { kind: 'malformed' }
    if (name === 'meta.json' || name.endsWith('/meta.json')) {
      if (size > META_JSON_MAX_BYTES) return { kind: 'malformed' }
      const data = await take(size)
      return data ? { kind: 'meta', data } : atEnd()
    }
    if (!(await skip(tarPaddedSize(size)))) return atEnd()
  }
}

type ParsedDiagnosis =
  /** 字段在、且是非空字符串——可展示的结论。 */
  | { kind: 'value'; value: string }
  /** 字段根本不在（或不是字符串/是空白）——**这是正常情形**：更早版本的 CLI 打的包，静默即可。 */
  | { kind: 'absent' }
  /** `meta.json` 本身读不出来（不是合法 JSON / 顶层不是对象）——这一条要留痕。 */
  | { kind: 'unreadable' }

/** `meta.json` 的 JSON 文本 → `network_diagnosis`。**任何形态不对都不抛错**，但会区分成因
 * （调用方按成因决定记不记日志）。 */
function parseNetworkDiagnosis(metaJson: Buffer): ParsedDiagnosis {
  let parsed: unknown
  try {
    parsed = JSON.parse(metaJson.toString('utf8'))
  } catch {
    return { kind: 'unreadable' }
  }
  if (parsed === null || typeof parsed !== 'object') return { kind: 'unreadable' }
  const value = (parsed as Record<string, unknown>).network_diagnosis
  if (typeof value !== 'string') return { kind: 'absent' }
  // 空串按 NULL 处理：客户端写侧永远非空（见 crates/forge-client/src/report/bundle.rs），
  // 所以空串只可能来自被人手工改过的包——那种情况跟"包里没有这个字段"是同一件事：
  // 没有可展示的结论（同 schema.ts `networkDiagnosis` 列注释）。
  const trimmed = value.trim()
  return trimmed.length > 0 ? { kind: 'value', value: trimmed } : { kind: 'absent' }
}

/**
 * 读出一份**已落盘**的报告包里的 `meta.json.network_diagnosis`。
 *
 * 返回 `null` 的全部含义：包里没有这个字段（更早版本的 CLI）、包不是合法 gzip/tar、
 * 没有 `meta.json`、`meta.json` 不是合法 JSON、字段不是非空字符串、文件不存在、
 * 或者解压扫描超过了预算。**这几种情况在调用方是同一处理（写 NULL），因为它们对使用者
 * 的意义相同：这份报告里没有可展示的诊断结论**——UI 侧再把它跟"有结论"分开说。
 *
 * 🔴 **但它们的成因不同，运维需要能分开**（reviewer 2026-09-14 的 major）：`NULL` 最常见的
 * 成因确实是"更早版本的 CLI 没写这个字段"（**这种静默**，它是正常的历史数据），但**"这份包
 * 读不出来"也是可达的**——最典型的是日志很大、解压后超过 [`NETWORK_DIAGNOSIS_SCAN_BUDGET_BYTES`]
 * 的那一份（客户端只按**压缩后** 200MB 截断，解压后可以远超 512 MiB）。⇒ **除"字段不存在"
 * 之外的每一种失败都留一条 warn**，否则"我放弃读这份包了"这件事彻底静默，以后没人能区分
 * "是旧版本"还是"解析失败了"。
 *
 * 不会 throw：上面的每一种失败都被吞成 `null`（包括 `reportAbsPath` 的越界检查——它以前写在
 * `try` 外面，真触发会让上传接口 500，而那时文件其实已经落盘成功，与本节第 ③ 条承诺相反）。
 */
export async function readNetworkDiagnosis(
  root: string,
  relPath: string,
  scanBudgetBytes = NETWORK_DIAGNOSIS_SCAN_BUDGET_BYTES,
): Promise<string | null> {
  const unreadable = (reason: string): null => {
    console.warn(`[manager] 报告包里的连通性自诊断读不出来（该字段留空，不影响报告本体）: ${relPath} — ${reason}`)
    return null
  }
  let source: ReturnType<typeof createReadStream> | null = null
  let gunzip: ReturnType<typeof createGunzip> | null = null
  try {
    const abs = reportAbsPath(root, relPath)
    source = createReadStream(abs)
    gunzip = source.pipe(createGunzip())
    // 源流的错误不会自动传到 pipe 目标——不接这一手，文件读失败（比如行还在、文件被手工删了）
    // 会让下面的异步迭代**永远等不到数据**（挂住这次上传响应），而不是安静地退化成 null。
    source.on('error', (err) => gunzip?.destroy(err))

    const extraction = await extractMetaJson(gunzip, scanBudgetBytes)
    if (extraction.kind === 'budget-exceeded') {
      return unreadable(`解压扫描超过 ${scanBudgetBytes} 字节预算（日志很大的包会走到这里）`)
    }
    if (extraction.kind === 'no-meta-entry') return unreadable('包里没有 meta.json 条目')
    if (extraction.kind === 'malformed') return unreadable('tar 结构不合法')

    const parsed = parseNetworkDiagnosis(extraction.data)
    if (parsed.kind === 'unreadable') return unreadable('meta.json 不是合法 JSON 对象')
    // `absent` 静默：这是"更早版本的 CLI 打的包"，是正常的历史数据，不是异常。
    return parsed.kind === 'value' ? parsed.value : null
  } catch (err) {
    return unreadable(err instanceof Error ? err.message : String(err))
  } finally {
    source?.destroy()
    gunzip?.destroy()
  }
}

/** 下载：返回可直接塞进 Response 的 web 流 + 实际字节数；文件不在了返回 null（调用方回 404）。 */
export async function openReportStream(root: string, relPath: string): Promise<{ stream: ReadableStream<Uint8Array>; sizeBytes: number } | null> {
  const abs = reportAbsPath(root, relPath)
  let sizeBytes: number
  try {
    sizeBytes = (await stat(abs)).size
  } catch {
    return null
  }
  const nodeStream = createReadStream(abs)
  // Readable.toWeb 的类型在 @types/node 里是 ReadableStream<any>（node:stream/web 的那个），
  // 跟 DOM lib 的 ReadableStream 名义上不同源——运行时是同一个对象，这里做一次显式转换。
  const { Readable } = await import('node:stream')
  return { stream: Readable.toWeb(nodeStream) as unknown as ReadableStream<Uint8Array>, sizeBytes }
}

/**
 * 【为什么要有这个检查】总容量上限 200 GB 是**软上限**——它只在 manager 自己的账本上生效
 * （`usedReportBytes` 求和到顶就淘汰最老的）。如果报告目录所在的盘比这个上限还小，那么
 * **淘汰永远来不及触发，先撑爆的是盘**；而报告目录跟 SQLite 常常在同一个卷上，盘满意味着
 * 库也写不进去——一个附加的排障功能会因此拖垮整个调度中心。
 *
 * 这正是"磁盘写满时才被发现"的那类事故：它没有任何早期信号。所以在启动时就把两个数字摆出来
 * 比一次，把它变成一条**开机就能看见**的日志，而不是等某天写满。
 *
 * 判断做成纯函数是为了能测——真去造一个 300 GB 的盘不现实。
 */
export function describeReportsDiskCheck(input: { totalBytes: number | null; freeBytes: number | null; capBytes: number }): {
  level: 'ok' | 'warn' | 'unknown'
  message: string
} {
  const { totalBytes, freeBytes, capBytes } = input
  const gb = (n: number) => `${(n / 1024 / 1024 / 1024).toFixed(1)} GB`
  if (totalBytes === null || freeBytes === null) {
    return { level: 'unknown', message: '无法读取报告目录所在盘的容量（statfs 失败）——请人工确认它是大盘' }
  }
  if (totalBytes < capBytes) {
    return {
      level: 'warn',
      message:
        `报告目录所在盘总容量 ${gb(totalBytes)} < 报告总容量上限 ${gb(capBytes)}——` +
        '这意味着"清最老的"永远轮不到触发，先写满的是盘；报告目录与 SQLite 若同卷，盘满会连带写不进库。' +
        '请把 FORGE_REPORTS_DIR 指到更大的盘（docs/manager/06-部署.md「客户端日志上传的存储目录」）。',
    }
  }
  return { level: 'ok', message: `报告目录所在盘 ${gb(freeBytes)} 可用 / ${gb(totalBytes)} 总量，上限 ${gb(capBytes)}` }
}

/** 报告目录所在盘的总量/可用量；读不到返回 null（不同平台/容器上 statfs 不保证可用）。 */
export async function reportsDiskSpace(root: string): Promise<{ totalBytes: number; freeBytes: number } | null> {
  try {
    const s = await statfs(root)
    return { totalBytes: Number(s.blocks) * Number(s.bsize), freeBytes: Number(s.bavail) * Number(s.bsize) }
  } catch {
    return null
  }
}

/** 起停时的自检：目录必须可写。配了但建不出来 → 启动即报（不是等第一次上传才发现）。 */
export async function ensureReportsRoot(root: string): Promise<void> {
  if (!isAbsolute(root)) {
    console.warn(`[manager] FORGE_REPORTS_DIR 不是绝对路径（${root}）——相对路径会跟着进程工作目录漂移，建议改成绝对路径`)
  }
  await mkdir(root, { recursive: true })
}

/** 列表查询条件的共享拼装（/v1 与 /api 两条读路径口径一致，不各写各的）。 */
export function reportFilter(opts: { projectId?: string; jobId?: string | null }) {
  const conds = [
    opts.projectId ? eq(jobReports.projectId, opts.projectId) : undefined,
    opts.jobId === undefined ? undefined : opts.jobId === null ? isNull(jobReports.jobId) : eq(jobReports.jobId, opts.jobId),
  ].filter((c) => c !== undefined)
  if (conds.length === 0) return undefined
  return conds.length === 1 ? conds[0] : and(...conds)
}

/**
 * 一键清空（2026-08-29 的「清空全部」后端，2026-08-30 docs/design/19 阶段 1 改造为
 * **目标驱动**）：只删 `job_reports` 表里查得到的行（逐条走 `deleteReport`，路径带越界
 * 守卫、freedBytes 取实际 unlink 结果），**不再 `readdir(root)` + `rm(root/*)` 递归扫删**。
 *
 * 【为什么拆掉递归扫删】"清空"的语义被上一版扩大成了"清掉这个目录里的一切条目"，而目录
 * 里可能住着与 reports 毫无关系的东西（同目录的 SQLite DB、别的服务数据、未来的未知文件）
 * ——C6：删除范围由受管清单决定，不由目录宽度决定。孤儿文件不是"清空全部"的隐式附赠品，
 * 其回收走独立的盘点/清理机制（§6.2，阶段 1 步骤 5，不在本次改动范围）。
 *
 * 这个函数仍是旧 `DELETE /api/reports` 路由的后端（路由本身在阶段 1 步骤 8 移除，不是本次
 * 范围）；新交互走 preview/confirm（lib/report-cleanup.ts）。`assertClearableRoot` 保留为
 * 纵深防御（降级但不删，见其注释），不再承担"猜目录是否专用"的主防线。
 */
/** 清空操作对 root 的最小拒绝清单（clearAllReports 的兜底防线，见其注释）。export 给
 * 路由层做**前置**检查——路由先调它并翻译成 ApiError（消息能到达调用方），store 内部的
 * 调用保留作纵深防御（直接调 clearAllReports 的未来调用方也被同一道闸拦住）。
 *
 * 🔴 2026-08-29 reviewer 复核补（软链绕过）：本函数此前用 `path.resolve()` 做**字面**路径
 * 判断，而真正执行删除的 `readdir(root)` + `rm(resolve(root, entry))` 走的是**文件系统
 * 语义**——POSIX 目录软链会被透明穿透。检查用的路径概念和执行用的不是同一个，检查者
 * 永远看不到软链背后真正指向哪。实跑复现：FORGE_REPORTS_DIR 配成一个文本上正常两级、
 * 实际软链指向 /tmp/symlink-probe/real-sensitive-target 的路径，三条判据全过、readdir
 * 跟着软链读到目标目录的文件。修法：先用 `fs.promises.realpath()` 解引用软链拿真实路径，
 * 再跑三条判据——检查与执行从此用同一个路径。目录不存在时 realpath 抛 ENOENT，
 * fallback 回 resolve()（新建目录场景；clearAllReports 里已有对 ENOENT 的容忍逻辑）。
 *
 * 2026-08-30 阶段 1：递归扫删已拆掉，这条防线随之降级——它现在挡的只是"明显不像专用目录"
 * 的误配（主防线变成"只删受管路径"），保留作纵深防御，不要顺手删掉。
 */
export async function assertClearableRoot(root: string): Promise<void> {
  // realpath 解引用所有软链拿文件系统真实路径；ENOENT（目录还没建）时退回字面 resolve——
  // 不存在的目录不可能有软链问题，字面判断够了。
  let resolved: string
  try {
    resolved = await realpath(root)
  } catch (err) {
    if ((err as NodeJS.ErrnoException).code === 'ENOENT') {
      resolved = resolve(root)
    } else {
      throw err
    }
  }
  const home = homedir()
  const reasons: string[] = []
  if (resolved === '/') reasons.push('是文件系统根目录 /')
  if (resolved === resolve(home)) reasons.push(`是用户主目录（${home}）`)
  // 路径深度 ≤1："/xxx" 或裸 "xxx"——顶级目录几乎不可能是给报告专用开的目录
  // （正常形态至少是 /data/forge-reports 或 /srv/forge/reports 这种两级以上）。
  if (resolved.split(sep).filter(Boolean).length <= 1) {
    reasons.push(`是顶级目录（路径深度 ≤1）——专用报告目录至少应是 /大盘/子目录 的形态`)
  }
  if (reasons.length > 0) {
    throw new Error(
      `拒绝清空 FORGE_REPORTS_DIR=${root}：它${reasons.join('，且')}。` +
        '清空接口会删除该目录下的全部内容，这个配置明显不像专用的报告目录——请把它指向一个只为报告存储开设的目录。',
    )
  }
}

export async function clearAllReports(
  db: Db,
  root: string,
): Promise<{ deleted: number; freedBytes: number; failed: number }> {
  // 纵深防御（降级保留，见 assertClearableRoot 注释）。主防线是下面逐条 reportAbsPath
  // 越界校验 + 只删受管路径，不碰目录宽度。
  await assertClearableRoot(root)

  const rows = db.select().from(jobReports).all()
  let deleted = 0
  let failed = 0
  let freed = 0
  for (const row of rows) {
    const outcome = await deleteReport(db, root, { id: row.id, storagePath: row.storagePath })
    if (outcome.kind === 'failed') {
      failed += 1
      console.warn(`[manager] 清空报告：${row.id} 删除失败（保留行待重试）: ${outcome.error}`)
    } else {
      deleted += 1
      freed += outcome.kind === 'deleted' ? outcome.freedBytes : 0
    }
  }
  return { deleted, freedBytes: freed, failed }
}
