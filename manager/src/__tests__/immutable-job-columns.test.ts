// manager/src/__tests__/immutable-job-columns.test.ts
//
// **"写入后永不改写"的 jobs 列的守卫。** 扫源码，不是跑行为。
//
// 【为什么需要它，以及为什么它不能被行为测试代替】
// `jobs.submitted_by_endpoint_id` 的全部价值在于"提交那一刻是谁，之后任何路径都不改它"。
// 而破坏它只需要将来某个新路由顺手写一句 `db.update(jobs).set({ submittedByEndpointId })`
// ——**那一句本身在它自己的测试里完全无害、看起来也很合理**（"顺便把最新的机器标识更新一下"），
// 只有站在"这一列的语义是不可变"这个角度才看得出是错的。
//
// 现成的反面教材就在同一张表上：`clientEndpointId` 本来也是提交时写入的，但
// `routes/build-network.ts:52` 和 `routes/network-capabilities.ts:69` 各有一句
// `.set({ clientEndpointId })` ⇒ **任何一次 pull/attach 都会改写它** ⇒ 它的语义从
// "谁提交的"悄悄变成了"最近谁申请过凭据"。2026-09-03 排查提交归属时就是被它误导的。
// **新列存在的全部理由就是不要重复这件事**（team-lead 原话："如果它也会被改写，那就白加了"）。
//
// 【为什么是两道守卫，而不是一道】（§㊾：两条看起来重复的防线，先问各自漏掉的是什么）
//
//     行为测试（走一次真实状态迁移，断言该列没变）  漏掉：**新写的** .set() 路径
//                                                    ——它不在任何现有测试覆盖的流程里
//     本文件（扫源码找 .set()）                      漏掉：绕过 .set() 的写法
//                                                    （裸 SQL、db.run(sql`...`)）
//
// ⇒ 方向相反，砍掉任何一条都留完整盲区。两道都要。
//
// 【这个探针自己会不会坏】会——而且坏了之后它会**永远绿**（扫不到任何 `.set(` ⇒ 没有违规
// ⇒ 通过）。这正是本仓库反复踩的那个形状：**判定语句跟它声称判定的事实断了因果连接，
// 而失败时的输出跟成功完全同形。** 所以下面第一条测试**测的是探针本身**：
// 拿一个确定会被 `.set()` 写的列（`clientEndpointId`）去扫，必须扫得到。
// 扫不到 ⇒ 探针坏了（`.set(` 的写法变了、目录结构变了、glob 漏了文件），当场报错。

import { readFileSync, readdirSync, statSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { describe, expect, it } from 'vitest'

/** 写入后永不改写的 jobs 列（drizzle 属性名）。⑥ 落地后把新列名加到这里。 */
const IMMUTABLE_JOB_COLUMNS: string[] = [
  // 迁移 0016（2026-09-04）。写入点只有一个：model-bridge.ts 的 INSERT-only 内容块。
  'submittedByEndpointId',
  // 迁移 0032（2026-09-16），客户端环境诊断六列。跟上面那条**同一个理由、同一个形态**：
  // 它们描述的是"提交那一刻那台机器的环境"，被任何一次 UPDATE 改写都会让记录的语义
  // 从"当时的现场"变成"最近一次是什么"，而这个字段的全部价值就在于它是前者。
  // ⚠️ 它们**不是**"顺便加进这个清单"——`clientGitDirty` 被判成 dirty 之后再被清成 false，
  // 就是一次典型的"看起来很正常"的 `.set()`（"状态更新时把最新结果同步一下"）。
  'clientVersion',
  'clientPlatform',
  'clientOsVersion',
  'clientGitCommit',
  'clientGitDirty',
  'clientInvokedVia',
]

const SRC_DIR = join(dirname(fileURLToPath(import.meta.url)), '..')

function allSourceFiles(dir: string): string[] {
  const out: string[] = []
  for (const entry of readdirSync(dir)) {
    const full = join(dir, entry)
    if (statSync(full).isDirectory()) {
      // 测试自己会大量提到这些列名（包括本文件），扫它们只会得到假阳性。
      if (entry === '__tests__') continue
      out.push(...allSourceFiles(full))
      continue
    }
    if (entry.endsWith('.ts')) out.push(full)
  }
  return out
}

/**
 * 找出所有 `.set(...)` 调用里提到了 `column` 的位置。
 *
 * 用括号配对取出 `.set(` 的**完整实参文本**，而不是只看同一行——`.set({\n  a,\n  b,\n})`
 * 这种跨行写法在本仓库里很常见（`jobToStateColumns` 就是），只看一行会漏掉绝大多数。
 */
function findSetCallsMentioning(column: string): string[] {
  const hits: string[] = []
  for (const file of allSourceFiles(SRC_DIR)) {
    const text = readFileSync(file, 'utf8')
    let idx = text.indexOf('.set(')
    while (idx !== -1) {
      let depth = 0
      let end = idx + '.set('.length - 1
      for (; end < text.length; end++) {
        if (text[end] === '(') depth++
        else if (text[end] === ')') {
          depth--
          if (depth === 0) break
        }
      }
      const args = text.slice(idx, end + 1)
      if (new RegExp(`\\b${column}\\b`).test(args)) {
        const line = text.slice(0, idx).split('\n').length
        hits.push(`${file.slice(SRC_DIR.length + 1)}:${line}`)
      }
      idx = text.indexOf('.set(', end)
    }
  }
  return hits
}

describe('jobs 表里"写入后永不改写"的列', () => {
  // 🔴 **这条测的是上面那个扫描器本身，不是被保护的列。**
  // `clientEndpointId` 确定会被 `.set()` 写（build-network.ts / network-capabilities.ts 各一处）
  // ⇒ 扫不到它就说明扫描器坏了，而坏掉的扫描器对真正要保护的列会**永远绿**。
  it('扫描器确实能发现 .set() 写某一列——拿已知会被改写的 clientEndpointId 自证', () => {
    const hits = findSetCallsMentioning('clientEndpointId')
    // 打原始事实再断言（探针坏了才看得出来）。
    console.log('clientEndpointId 的 .set() 写入点:', hits)
    expect(
      hits.length,
      '扫描器应该能在 build-network.ts / network-capabilities.ts 里找到 .set({ clientEndpointId })。' +
        '一个都找不到 ⇒ 扫描器坏了（.set( 的写法变了？目录变了？），' +
        '而坏掉的扫描器会让下面那条守卫永远通过。',
    ).toBeGreaterThanOrEqual(2)
  })

  it.each(IMMUTABLE_JOB_COLUMNS.length > 0 ? IMMUTABLE_JOB_COLUMNS : ['(当前没有登记的不可变列)'])(
    '%s 不允许出现在任何 .set() 里',
    (column) => {
      if (IMMUTABLE_JOB_COLUMNS.length === 0) {
        // 列还没落地时不假装在守卫什么——但也不静默跳过（跳过的测试和通过的测试同形）。
        expect(IMMUTABLE_JOB_COLUMNS).toEqual([])
        return
      }
      const hits = findSetCallsMentioning(column)
      expect(hits, `${column} 是提交时写入、之后永不改写的列，不允许被 UPDATE .set() 触碰。` + `发现的写入点: ${hits.join(', ')}`).toEqual([])
    },
  )
})
