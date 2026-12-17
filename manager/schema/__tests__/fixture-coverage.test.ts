// manager/schema/__tests__/fixture-coverage.test.ts
//
// fixtures/protocol/manifest.json 的双向覆盖检测（reviewer 对照实验证实的结构性盲区，
// 2026-08-18）：generate-fixture-manifest.ts 只自动扫描 fixtures/protocol/valid/errors/
// 这一个目录，其余目录的 fixture 全靠人工写进该脚本的 HAND_WRITTEN 数组——脚本本身没有
// 任何机制能发现"磁盘上有个 fixture 文件、但清单里没提到它"。对照实验：往 valid/errors/
// 加一个文件，`fixture-manifest:check` 能抓到（自动扫描范围内）；往 valid/admin-debug/
// 加同样的文件，完全没有痕迹（HAND_WRITTEN 之外，没人管）。
//
// 上一轮修那 4 条漏检（invalid/security 两条 + invalid/conditional 一条 + 见
// generate-fixture-manifest.ts 注释）时只是把它们手工补回了 HAND_WRITTEN 数组，机制本身
// 没变——下一个忘记手写的人会掉进同一个坑，而且同样安静。这条测试是独立于
// generate-fixture-manifest.ts 的第二道闸门，双向核对磁盘和 manifest.json：
//   - 磁盘上存在、manifest 没提到 → 报错（漏写进 HAND_WRITTEN，就是上面那种漂移）
//   - manifest 提到了、磁盘上不存在 → 也报错（另一半失败模式：条目手写了但文件改名/
//     删除/打错路径，指向一个不存在的文件——generate-fixture-manifest.ts 自己不会检查这个）
//
// 刻意不改 generate-fixture-manifest.ts 本身的自动扫描范围——把自动扫描扩到全部目录会
// 改变生成物的顺序/内容，风险比这次该担的大；这条测试是纯增量的独立校验，加错了最多误报，
// 不会动生成物，也不会跟 fixture-manifest:check 的职责重叠（后者管"内容跟生成脚本一致"，
// 这条管"文件跟 manifest 双向对得上"，两者互补）。

import { readdirSync, readFileSync, statSync } from 'node:fs'
import { dirname, join, relative } from 'node:path'
import { fileURLToPath } from 'node:url'
import { expect, test } from 'vitest'

const __dirname = dirname(fileURLToPath(import.meta.url))
const FIXTURES_ROOT = join(__dirname, '..', '..', '..', 'fixtures', 'protocol')

function walkJsonFiles(dir: string): string[] {
  const out: string[] = []
  for (const name of readdirSync(dir)) {
    const full = join(dir, name)
    if (statSync(full).isDirectory()) {
      out.push(...walkJsonFiles(full))
    } else if (name.endsWith('.json')) {
      out.push(full)
    }
  }
  return out
}

test('fixtures/protocol 下的 .json 文件与 manifest.json 的 file 字段双向一致', () => {
  const onDisk = new Set(
    walkJsonFiles(FIXTURES_ROOT)
      .map((f) => relative(FIXTURES_ROOT, f))
      .filter((f) => f !== 'manifest.json'), // manifest.json 自己不是一条 fixture
  )

  const manifest: { fixtures: { id: string; file: string }[] } = JSON.parse(
    readFileSync(join(FIXTURES_ROOT, 'manifest.json'), 'utf8'),
  )
  const inManifest = new Set(manifest.fixtures.map((f) => f.file))

  const orphanOnDisk = [...onDisk].filter((f) => !inManifest.has(f)).sort()
  const missingOnDisk = [...inManifest].filter((f) => !onDisk.has(f)).sort()

  // 两个方向合并成一次断言、一条报告——两种失败模式可能同时发生（比如一次改动里既漏写了
  // 新文件又打错了另一条的路径），分开两条 expect() 的话，前一条一失败就会让后一条根本
  // 没机会跑，报告只会显示"半个真相"。这里不管哪个方向非空都直接失败，且把两份清单都摊开，
  // 一次报全，不需要改一个、重跑一次、再发现另一个。
  const report = [
    orphanOnDisk.length > 0 &&
      `磁盘上存在但 manifest.json 没有登记的 fixture 文件（漏写进 generate-fixture-manifest.ts 的 HAND_WRITTEN 数组）：\n${orphanOnDisk.map((f) => `  - ${f}`).join('\n')}`,
    missingOnDisk.length > 0 &&
      `manifest.json 登记了但磁盘上不存在的 fixture 文件（条目指向了一个已改名/删除/打错路径的文件）：\n${missingOnDisk.map((f) => `  - ${f}`).join('\n')}`,
  ]
    .filter(Boolean)
    .join('\n\n')

  expect(report, report).toBe('')
})
