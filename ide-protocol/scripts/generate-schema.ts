// zod → JSON Schema。生成物只落在 ide-protocol/schema，独立于仓库根 schema/。

import { mkdirSync, readdirSync, rmSync, writeFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { zodToJsonSchema } from 'zod-to-json-schema'
import { capabilityHandshake } from '../src/common.ts'
import { eventSchemas, ideEvent, ideEventSequence } from '../src/events.ts'

const __dirname = dirname(fileURLToPath(import.meta.url))
const OUT_DIR = join(__dirname, '..', 'schema')

const schemas = {
  capabilityHandshake,
  ideEvent,
  ideEventSequence,
  ...eventSchemas,
} as const

mkdirSync(OUT_DIR, { recursive: true })

// 全量重生，避免 schema 改名或删除后旧文件仍被误当作当前合同。
for (const file of readdirSync(OUT_DIR)) {
  if (file.endsWith('.json')) {
    rmSync(join(OUT_DIR, file))
  }
}

const names = Object.keys(schemas).sort()
for (const name of names) {
  const schema = schemas[name as keyof typeof schemas]
  const jsonSchema = zodToJsonSchema(schema as any, {
    name,
    target: 'jsonSchema7',
    $refStrategy: 'none',
  })
  writeFileSync(join(OUT_DIR, `${name}.json`), JSON.stringify(jsonSchema, null, 2) + '\n', 'utf8')
}

writeFileSync(join(OUT_DIR, '_index.json'), JSON.stringify({ schemas: names }, null, 2) + '\n', 'utf8')
console.log(`生成 ${names.length} 个 IDE 协议 schema → ${OUT_DIR}`)
