// manager/scripts/generate-error-fixtures.ts
//
// 机械生成 fixtures/protocol/valid/errors/<code>.json —— 每个错误码一个 fixture，
// 断言 HTTP status 与 code 的绑定关系（docs/testing/01-协议契约测试.md §3：
// "错误码本身也属于协议：同一个 code 不得在不同端表示不同错误"）。
//
// 这是唯一按脚本机械生成的 fixture 族；其余 fixture 手工编写（语义标签手工判断更可靠）。
//
// 用法：
//   npm run error-fixtures:generate —— 重新生成并覆盖 fixtures/protocol/valid/errors/*.json
//   npm run error-fixtures:check    —— 生成后 git diff --exit-code，检测"改了错误码/HTTP
//                                       status 映射忘了重新生成"（跟 schema:check、
//                                       fixture-manifest:check 同一个套路——这三个是仓库里
//                                       全部"生成物提交进仓库"的场景，2026-08-18 自查补齐，
//                                       之前只有 schema:check 一个闸门）
// 手动跑：npx tsx scripts/generate-error-fixtures.ts（在改 schema/errors.ts 之后）

import { mkdirSync, readdirSync, rmSync, writeFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { ERROR_HTTP_STATUS, ERROR_RETRYABLE, managerErrorCode, runnerErrorCode } from '../schema/errors.ts'

const __dirname = dirname(fileURLToPath(import.meta.url))
const OUT_DIR = join(__dirname, '..', '..', 'fixtures', 'protocol', 'valid', 'errors')
mkdirSync(OUT_DIR, { recursive: true })

// 清空重生（同 generate-schema.ts 的理由）：错误码改名/删除时，旧文件不清空会一直躺在磁盘上，
// 而且 fixture-manifest.ts 的自动扫描是按目录 readdirSync 追加的，旧文件会被当成"还存在的
// 错误码"继续收进 manifest——这条不清空曾经是这类脚本里唯一缺这一步的，一并补上。
//
// ⚠️ execution-lost.json 必须排除在外——它是这个目录里**唯一手写**的文件（EXECUTION_LOST 是
// job.errorCode 命名空间的例子，不是这个脚本生成的 HTTP {status,code} 命名空间；见
// generate-fixture-manifest.ts 的同名排除注释，两处必须保持一致）。第一次加这段清空逻辑时
// 漏了这个排除，把它删掉过一次——现场验证过 `git status` 能看见这个误删，`git checkout` 恢复，
// 教训是"照抄 generate-schema.ts 的清空模式"不能不看这个目录跟 schema/ 目录的关键差异：
// schema/ 目录整个都是生成物，这个目录不是。
for (const f of readdirSync(OUT_DIR)) {
  if (f.endsWith('.json') && f !== 'execution-lost.json') rmSync(join(OUT_DIR, f))
}

const kebab = (s: string) => s.toLowerCase().replace(/_/g, '-')

const allCodes = [...managerErrorCode.options, ...runnerErrorCode.options]

for (const code of allCodes) {
  const httpStatus = ERROR_HTTP_STATUS[code]
  const retryable = ERROR_RETRYABLE[code]
  const fixture = {
    httpStatus,
    body: {
      error: `machine-readable code: ${code}`,
      code,
    },
    ...(retryable !== undefined ? { retryable } : {}),
  }
  writeFileSync(join(OUT_DIR, `${kebab(code)}.json`), JSON.stringify(fixture, null, 2) + '\n', 'utf8')
}

console.log(`生成 ${allCodes.length} 个错误码 fixture → ${OUT_DIR}`)
