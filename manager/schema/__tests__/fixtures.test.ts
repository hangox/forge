// manager/schema/__tests__/fixtures.test.ts
//
// 核心契约测试：fixtures/protocol/manifest.json 里每条 fixture 按声明的 schema parse，
// 断言 valid/invalid 与声明一致（docs/testing/01-协议契约测试.md §4）。

import { readFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { describe, expect, test } from 'vitest'
import { schemas } from '../index.ts'

const __dirname = dirname(fileURLToPath(import.meta.url))
const FIXTURES_ROOT = join(__dirname, '..', '..', '..', 'fixtures', 'protocol')

type FixtureEntry = {
  id: string
  file: string
  schema: keyof typeof schemas
  valid: boolean
  assertions: string[]
  consumers?: string[]
}

const manifest: { fixtures: FixtureEntry[] } = JSON.parse(
  readFileSync(join(FIXTURES_ROOT, 'manifest.json'), 'utf8'),
)

test('manifest 非空，且每条 fixture 都能定位到 schema registry 里的一个 schema', () => {
  expect(manifest.fixtures.length).toBeGreaterThan(0)
  for (const f of manifest.fixtures) {
    expect(schemas[f.schema], `schema "${f.schema}"（fixture ${f.id}）不在 registry 里`).toBeDefined()
  }
})

describe('fixtures.protocol', () => {
  for (const f of manifest.fixtures) {
    test(f.id, () => {
      const data = JSON.parse(readFileSync(join(FIXTURES_ROOT, f.file), 'utf8'))
      const schema = schemas[f.schema]
      const result = schema.safeParse(data)
      expect(result.success, result.success ? '' : JSON.stringify(result.error.issues, null, 2)).toBe(
        f.valid,
      )
    })
  }
})
