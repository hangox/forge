// manager/schema/__tests__/naming.test.ts
//
// camelCase 防漂移（docs/testing/01-协议契约测试.md §4.1）：递归遍历所有 valid/ fixture 的
// object key，断言全部符合 camelCase；同时扫描生成的 JSON Schema property 名。
// invalid/camel-case/ 下的样本是反例（故意 snake_case），不在此扫描范围内。

import { readFileSync, readdirSync, statSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { expect, test } from 'vitest'
import { CAMEL_CASE_KEY } from '../common.ts'
import { schemas } from '../index.ts'
import { zodToJsonSchema } from 'zod-to-json-schema'

const __dirname = dirname(fileURLToPath(import.meta.url))
const VALID_DIR = join(__dirname, '..', '..', '..', 'fixtures', 'protocol', 'valid')

function walkJsonFiles(dir: string): string[] {
  const out: string[] = []
  for (const entry of readdirSync(dir)) {
    const p = join(dir, entry)
    if (statSync(p).isDirectory()) out.push(...walkJsonFiles(p))
    else if (entry.endsWith('.json')) out.push(p)
  }
  return out
}

// 这些字段的值是「不透明的自由格式映射」——key 来自外部约定（POSIX 环境变量名、
// docker CLI flag 名、git ref 路径），不是本协议定义的字段名，naming 检查不应扫描进它们内部。
// 类比 testing/01 §4.1「仅允许外部标准固定的 header 名或 MIME part 名例外」。
// D 档 T05：capabilityDigests/capabilityStatus 的 key 是 capability 名（如 iroh-data-v1，含横线），
// 是外部标识符不是协议字段名，同样不扫描。
const OPAQUE_MAP_FIELDS = new Set(['env', 'dockerArgs', 'refs', 'capabilityDigests', 'capabilityStatus'])

function collectKeys(value: unknown, keys: Set<string>) {
  if (Array.isArray(value)) {
    value.forEach((v) => collectKeys(v, keys))
  } else if (value !== null && typeof value === 'object') {
    for (const [k, v] of Object.entries(value)) {
      keys.add(k)
      if (!OPAQUE_MAP_FIELDS.has(k)) collectKeys(v, keys)
    }
  }
}

test('valid fixture 的全部 object key 均为 camelCase，不含下划线', () => {
  const files = walkJsonFiles(VALID_DIR)
  expect(files.length).toBeGreaterThan(0)

  const offenders: string[] = []
  for (const file of files) {
    const data = JSON.parse(readFileSync(file, 'utf8'))
    const keys = new Set<string>()
    collectKeys(data, keys)
    for (const k of keys) {
      if (!CAMEL_CASE_KEY.test(k) || k.includes('_')) {
        offenders.push(`${file}: "${k}"`)
      }
    }
  }
  expect(offenders, offenders.join('\n')).toEqual([])
})

// JSON Schema 里业务字段名只会出现在 "properties" 对象的 key 位置——直接按这个结构走，
// 不去猜测哪些 key 是元关键字、哪些是 typify/zod-to-json-schema 生成的类型名包装
// （比如 $refStrategy:'none' 时 "definitions" 下以 schema 名本身作为 key，那是类型名不是字段名）。
function collectJsonSchemaFieldNames(node: unknown, keys: Set<string>) {
  if (Array.isArray(node)) {
    node.forEach((v) => collectJsonSchemaFieldNames(v, keys))
    return
  }
  if (node === null || typeof node !== 'object') return
  const obj = node as Record<string, unknown>
  if (obj.properties && typeof obj.properties === 'object') {
    for (const [k, v] of Object.entries(obj.properties as Record<string, unknown>)) {
      keys.add(k)
      collectJsonSchemaFieldNames(v, keys)
    }
  }
  for (const v of Object.values(obj)) {
    if (v !== obj.properties) collectJsonSchemaFieldNames(v, keys)
  }
}

test('生成的 JSON Schema property 名同样全部 camelCase', () => {
  const offenders: string[] = []
  for (const [name, schema] of Object.entries(schemas)) {
    const json = zodToJsonSchema(schema as any, { name, target: 'jsonSchema7', $refStrategy: 'none' })
    const keys = new Set<string>()
    collectJsonSchemaFieldNames(json, keys)
    for (const k of keys) {
      if (!CAMEL_CASE_KEY.test(k)) {
        offenders.push(`${name}: "${k}"`)
      }
    }
  }
  expect(offenders, offenders.join('\n')).toEqual([])
})
