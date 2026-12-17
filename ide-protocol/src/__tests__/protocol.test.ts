import { execFileSync } from 'node:child_process'
import { readFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { describe, expect, test } from 'vitest'
import { capabilityHandshake } from '../common.ts'
import { eventSchemas, ideEvent, ideEventSequence } from '../events.ts'

const __dirname = dirname(fileURLToPath(import.meta.url))
const PACKAGE_ROOT = join(__dirname, '..', '..')
const REPOSITORY_ROOT = resolve(PACKAGE_ROOT, '..')
const FIXTURES_ROOT = join(PACKAGE_ROOT, 'fixtures')

type Fixture = {
  id: string
  file: string
  schema: keyof typeof schemas
  valid: boolean
  expectedEvents?: Record<string, unknown>[]
  expectedIssuePath?: (string | number)[]
  expectedIssueMessage?: string
}

const manifest: { fixtures: Fixture[] } = JSON.parse(
  readFileSync(join(FIXTURES_ROOT, 'manifest.json'), 'utf8'),
)

const schemas = {
  capabilityHandshake,
  ideEvent,
  ideEventSequence,
  ...eventSchemas,
} as const

describe('IDE protocol fixtures', () => {
  test('fixture manifest 非空，且只引用本协议包公开 schema', () => {
    expect(manifest.fixtures.length).toBeGreaterThan(0)
    for (const fixture of manifest.fixtures) {
      expect(schemas[fixture.schema], `未知 schema: ${fixture.schema}`).toBeDefined()
    }
  })

  for (const fixture of manifest.fixtures) {
    test(fixture.id, () => {
      const value = JSON.parse(readFileSync(join(FIXTURES_ROOT, fixture.file), 'utf8'))
      const result = schemas[fixture.schema].safeParse(value)
      expect(result.success, result.success ? '' : JSON.stringify(result.error.issues, null, 2)).toBe(
        fixture.valid,
      )

      if (fixture.expectedEvents !== undefined) {
        expect(result.success).toBe(true)
        expect(Array.isArray(value)).toBe(true)
        if (Array.isArray(value)) {
          expect(value).toHaveLength(fixture.expectedEvents.length)
          fixture.expectedEvents.forEach((expected, index) => {
            expect(value[index]).toMatchObject(expected)
          })
        }
      }

      if (fixture.expectedIssuePath !== undefined) {
        expect(result.success).toBe(false)
        if (!result.success) {
          expect(result.error.issues.map((issue) => issue.path)).toContainEqual(fixture.expectedIssuePath)
        }
      }

      if (fixture.expectedIssueMessage !== undefined) {
        expect(result.success).toBe(false)
        if (!result.success) {
          expect(result.error.issues.map((issue) => issue.message)).toContain(fixture.expectedIssueMessage)
        }
      }
    })
  }
})

test('unknown event 类型被拒绝', () => {
  expect(
    ideEvent.safeParse({ event: 'unexpected_event', jobId: 'job_example', exitCode: 0 }).success,
  ).toBe(false)
})

test('重新生成 schema 后工作树 git diff 为零', () => {
  execFileSync('npm', ['run', 'schema:generate'], {
    cwd: PACKAGE_ROOT,
    stdio: 'pipe',
  })
  const diff = execFileSync('git', ['diff', '--exit-code', '--', 'ide-protocol/schema'], {
    cwd: REPOSITORY_ROOT,
    encoding: 'utf8',
  })
  expect(diff).toBe('')
})
