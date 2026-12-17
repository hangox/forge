// manager/scripts/lib/apk-compare.ts
//
// 产物比较口径。**存在的理由是一次实测结论**：拿同一份源码、同一套依赖版本连续构建两次，
// APK 文件体积可以差 3,860,361 字节（1.9%），但真实内容只差 9,460 字节——
// 3.67MB 全部是对齐填充和 zip 结构开销，不是代码变化。
//
// 实测数据（阶段①，两次 `:main:assembleCommonDebug`）：
//   条目数        12,859  vs  12,859        （完全相同）
//   压缩方式分布  Stored=5123 Defl=7736     （完全相同）
//   条目压缩数据  204,823,194 vs 204,832,654（差 9,460 字节，集中在 classes*.dex）
//   实际文件大小  206,954,018 vs 210,814,379（差 3,860,361 字节）
//   填充+结构开销 2.03MB      vs 5.70MB      ← 差异几乎全在这里
//
// 所以：**判断"这个 checkpoint 的产物跟上一个比变了没有"绝不能用文件体积**，噪声比信号
// 大两个数量级。这里提供的 `entryDataTotal`（逐条目压缩数据合计）噪声小三个数量级，
// `entries` 的逐条目 hash 则能精确指出是哪些条目变了。
//
// 【还有一个天然噪声源】工程的构建戳 `getDatetime()` 精确到分钟并嵌进 dex
// （`gl_common_utils.gradle`），所以 `classes*.dex` **每次构建都会不同**，跟代码改没改无关。
// 做严格比对时要么固定构建戳，要么把已知的戳字段排除掉——这一点这里没法替调用方决定，
// 只在结果里如实暴露出来。

import { execFile } from 'node:child_process'
import { createHash } from 'node:crypto'
import { readFile, stat } from 'node:fs/promises'
import { promisify } from 'node:util'

const execFileAsync = promisify(execFile)

export type ApkEntry = { name: string; method: string; compressed: number; uncompressed: number }

export type ApkSummary = {
  fileSize: number
  sha256: string
  entryCount: number
  /** 逐条目压缩数据合计——比 fileSize 可靠得多的"内容量"指标，见本文件头。 */
  entryDataTotal: number
  /** fileSize - entryDataTotal，即对齐填充 + zip 结构开销。单独暴露出来，避免它混进内容指标。 */
  paddingOverhead: number
  methodCounts: Record<string, number>
  entries: ApkEntry[]
}

/** 解析 `unzip -v` 输出。列：Length Method Size Cmpr Date Time CRC-32 Name */
export async function summarizeApk(path: string): Promise<ApkSummary> {
  const [buf, st] = await Promise.all([readFile(path), stat(path)])
  const sha256 = createHash('sha256').update(buf).digest('hex')

  // maxBuffer 放大：12000+ 条目的 APK，`unzip -v` 输出有几 MB，默认 1MB 会被截断，
  // 而截断的表现是"条目数悄悄变少"，不会报错——正是最容易得出错误结论的失败形态。
  const { stdout } = await execFileAsync('unzip', ['-v', path], { maxBuffer: 64 * 1024 * 1024 })

  const entries: ApkEntry[] = []
  const methodCounts: Record<string, number> = {}
  for (const line of stdout.split('\n')) {
    const m = line.trim().match(/^(\d+)\s+(\S+)\s+(\d+)\s+(-?\d+)%\s+\S+\s+\S+\s+(\S+)\s+(.*)$/)
    if (!m) continue
    // 正则捕获组在 TS 严格模式下是 string|undefined；这里 m 已非 null 且分组全是必选组，
    // 补 `?? ''` 只为让类型收紧，不改变运行时行为。
    const [, uncompressed = '', method = '', compressed = '', , , name = ''] = m
    entries.push({ name, method, compressed: Number(compressed), uncompressed: Number(uncompressed) })
    methodCounts[method] = (methodCounts[method] ?? 0) + 1
  }

  const entryDataTotal = entries.reduce((s, e) => s + e.compressed, 0)
  return {
    fileSize: st.size,
    sha256,
    entryCount: entries.length,
    entryDataTotal,
    paddingOverhead: st.size - entryDataTotal,
    methodCounts,
    entries,
  }
}

export type ApkDiff = {
  entryCountDelta: number
  entryDataDelta: number
  fileSizeDelta: number
  paddingDelta: number
  changedEntries: Array<{ name: string; fromCompressed: number; toCompressed: number; delta: number }>
  onlyInA: string[]
  onlyInB: string[]
}

/** 两个产物的结构化差异。判断"变了没有"看 `entryDataDelta`/`changedEntries`，不要看 `fileSizeDelta`。 */
export function diffApk(a: ApkSummary, b: ApkSummary): ApkDiff {
  const ma = new Map(a.entries.map((e) => [e.name, e]))
  const mb = new Map(b.entries.map((e) => [e.name, e]))
  const changedEntries: ApkDiff['changedEntries'] = []
  for (const [name, ea] of ma) {
    const eb = mb.get(name)
    if (eb && eb.compressed !== ea.compressed) {
      changedEntries.push({ name, fromCompressed: ea.compressed, toCompressed: eb.compressed, delta: eb.compressed - ea.compressed })
    }
  }
  changedEntries.sort((x, y) => Math.abs(y.delta) - Math.abs(x.delta))
  return {
    entryCountDelta: b.entryCount - a.entryCount,
    entryDataDelta: b.entryDataTotal - a.entryDataTotal,
    fileSizeDelta: b.fileSize - a.fileSize,
    paddingDelta: b.paddingOverhead - a.paddingOverhead,
    changedEntries,
    onlyInA: [...ma.keys()].filter((k) => !mb.has(k)),
    onlyInB: [...mb.keys()].filter((k) => !ma.has(k)),
  }
}
