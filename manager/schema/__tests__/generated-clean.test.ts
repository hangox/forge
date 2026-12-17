// manager/schema/__tests__/generated-clean.test.ts
//
// 生成物漂移检测（docs/testing/01-协议契约测试.md §6）：内存里重新跑一遍 zod → JSON Schema，
// 与仓库里 schema/*.json 逐字节比对。这是 `npm run schema:check`（生成 + git diff）的测试版：
// CI 里两者都跑——这个测试更快（不依赖 git 工作区状态），`schema:check` 更严格（连同 git 历史一起看）。

import { readFileSync, readdirSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { expect, test } from 'vitest'
import { zodToJsonSchema } from 'zod-to-json-schema'
import { schemas } from '../index.ts'
import { relaxAdditionalProperties } from '../../scripts/lib/relax-additional-properties.ts'

const __dirname = dirname(fileURLToPath(import.meta.url))
const SCHEMA_DIR = join(__dirname, '..', '..', '..', 'schema')

test('schema/*.json 与 zod 定义现场生成的结果逐字节一致（未提交重新生成）', () => {
  for (const [name, schema] of Object.entries(schemas)) {
    // #84：与 generate-schema.ts 用同一个放宽变换，否则这里会把「放宽后的产物」误判成不一致。
    const fresh = relaxAdditionalProperties(
      zodToJsonSchema(schema as any, { name, target: 'jsonSchema7', $refStrategy: 'none' }),
    )
    const committedRaw = readFileSync(join(SCHEMA_DIR, `${name}.json`), 'utf8')
    const committed = JSON.parse(committedRaw)
    expect(committed, `schema/${name}.json 与 zod 定义不一致，请跑 npm run schema:generate`).toEqual(
      fresh,
    )
  }
})

test('schema/*.json 目录里没有 registry 之外的多余文件（改名后旧文件残留）', () => {
  const files = readdirSync(SCHEMA_DIR)
    .filter((f) => f.endsWith('.json') && f !== '_index.json' && f !== '_protocol.json')
    .map((f) => f.replace(/\.json$/, ''))
  const expected = Object.keys(schemas).sort()
  expect(files.sort()).toEqual(expected)
})
