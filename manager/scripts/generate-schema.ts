// manager/scripts/generate-schema.ts
//
// zod → JSON Schema 生成脚本。生成物提交进仓库根 `schema/*.json`（diff 可见），
// forge-proto 的 build.rs 用 typify 读取这些文件生成 Rust 类型（docs/design/02「跨语言协议如何保证不漂」）。
//
// 用法：
//   npm run schema:generate   —— 重新生成并覆盖 schema/*.json
//   npm run schema:check      —— 生成后 git diff --exit-code，检测「改了 zod 忘了重新生成」
//
// ═══════════════════════════════════════════════════════════════════════════
// 决策记录（2026-08-18）：为什么是 $refStrategy:'none'，以及为什么不要再试着改它
// ═══════════════════════════════════════════════════════════════════════════
//
// 这是一个**有实证依据的决定，不是没细想过的默认选项**——$ref 迁移和 shared TypeSpace
// 两条路都真的跑过代码、验证过，结论是都不可行，已经回退。**下面这两条路不要重跑**，
// 除非先接受"放弃每个 schema/*.json 自包含"这个更大的前提（见文末）。
//
// 【问题背景】'none'（完全内联）导致 TS 侧的类型复用关系在 Rust 侧全部断开：`snapshotEvent
// = buildSnapshot` 这类整体别名、`dockerArgs` 被 jobConfig/jobSpec 引用这类字段位置复用、
// `changesetUpsert = manifestEntry.extend()` 这类 extend 复用、`ListApiRunnersResponse.items`
// 这类容器内元素——四类都在 Rust 侧变成"结构相同但完全不相干的两个 struct"，语义校验
// （semantics.rs 的 `impl ValidateSemantics`）必须给每一处复用点手工重新接一遍，漏了不报错，
// 只是两侧对同一份报文给出不同结论（静默不一致）。曾经期望：改用 `$ref` 后 `SnapshotEvent`
// 直接成为 `BuildSnapshot` 的**真别名**，语义校验自动继承，这一整类问题消失。
//
// 【试过之一：$refStrategy:'root' + definitions map】zod-to-json-schema 的 `definitions`
// 选项内部实现（先解析整个 map、再解析根 schema、最后用根结果覆盖同名项，全程共用一个
// `refs.seen`）导致两条路自相矛盾：根 schema 自己也在 map 里 → 坍缩成指向自己的 $ref →
// typify 生成 `struct Runner(Box<Runner>)`，永远构造不出来、deref 无限递归；把根 schema
// 从 map 排除（想绕开前一条）→ map 里别的条目先撞见这个共享对象、记成"见于 XXX 内部" →
// 根 schema 再解析时坍缩成指向**另一个定义内部属性路径**的深层 $ref——跟原问题一样，typify
// 解析不了。绕过方式是自己写 `override` 回调接管判断，绕开库内置机制没预料到的时序耦合——
// 这段代码会成为生成链路里最复杂的部分，且建立在一个库作者可能都没设计好的内部行为之上，
// 库升级时它最先出问题。另外，`.extend()` 会按引用复制基类的匿名字段级子 schema，两个类型
// 同时进 definitions 会共享那个匿名对象、触发同一种坍缩，需要把基类每个字段也自动注册成
// 具名条目才能绕开——细节越理越多，没有一处是"改一行配置"就能带过的。
//
// 【试过之二（决定性）：build.rs 改成 shared TypeSpace】把 71 个 schema 塞进同一个
// `TypeSpace`（而不是现在这样每个文件独立开）：机制上零崩溃、零命名冲突。但拿 'none' 策略下
// **内容逐字节相同**的 `BuildSnapshot.json`/`SnapshotEvent.json` 塞进同一个 shared TypeSpace，
// 生成结果里依然是两个独立的 struct。根因：**typify 判断"是不是同一个类型"的依据是同一份
// 文档内、同一个 JSON pointer 路径被多次引用，不是跨调用/跨文档的内容哈希去重**——
// `add_root_schema` 被调用两次，typify 不会去比较"这次加的跟之前加过的是不是长得一样"。
// 而且 shared TypeSpace 在这里解决的是一个不存在的问题：它能解决"跨文件 $ref 指针解析"，
// 但 $ref 迁移后的生成器是刻意把每个共享类型的完整内容复制进每一个引用它的文件自己的
// `definitions` 块（保持"每个文件自包含"），跨文件 $ref 根本不存在。
//
// 【核心结论：真别名与"每个文件自包含"不可兼得】`SnapshotEvent.json` 里的 $ref 指向的是
// 它自己文档里那份复制出来的 `BuildSnapshot` 定义，不是别的文件里那份——typify 老老实实
// 按这份本地 $ref 生成了一个包本地 `BuildSnapshot` 的 newtype。**这已经是"每个文件自包含"
// 这个约束下的物理上限，不是没做到位。** 要拿到真别名（`type SnapshotEvent = BuildSnapshot`），
// 必须先放弃"每个 `schema/*.json` 自包含"这个设计目标，改成一份合并的 mega-schema 文档
// （或用 typify 更底层的跨文档 $ref 解析，未验证、复杂度和风险更高）——这是比"加 $ref +
// shared TypeSpace"大得多、也冒险得多的架构改动。
//
// 【账目】已兑现、且不需要更大改动就能拿到的收益：合成名变同名类型（委托目标从人工排查变
// 机械查找）、漏符号从 `cargo build` panic 提前到生成期报错、消灭重复枚举
// （`BuildSnapshotStatus` → 共享 `JobStatus`，这次唯一分量较重的收益）。没兑现、且已确认
// 不可能靠"再加一步"兑现的：delegation impl 一个没删（只是改成别名 import）、
// `check-semantics-coverage.ts` 白名单一条没删（依次清空重跑，缺口原样重报，说明这几个
// 例外的根因跟 $ref 策略无关）、`SnapshotEvent` 依然不是 `BuildSnapshot` 的别名（这是当初
// 判断"值得做"的核心理由，确认走不到）。代价：+96924/-1821 行生成物，且生成逻辑显著复杂化、
// 建立在绕开库内部时序耦合之上——长期维护风险的大头在这里，不在行数。
//
// 【前两条真实收益不需要 $ref 迁移就能拿到】`check-semantics-coverage.ts` 补上它唯一没
// 覆盖的那类复用形态（字段位置复用，即 dockerArgs 那种），力气远小于整个迁移，且不引入任何
// 生成链路复杂度——这是回退后转化出来的小任务，见该脚本。
//
// `crates/forge-proto/src/semantics.rs` 头部关于 $ref 策略的说明指向这里。

import { createHash } from 'node:crypto'
import { mkdirSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { zodToJsonSchema } from 'zod-to-json-schema'
import {
  CONTROL_CAPABILITIES,
  CONTROL_PROTOCOL_MIN_PEER_REVISION,
  CONTROL_PROTOCOL_REVISION,
  DATA_PLANE_WIRE_VERSION,
  NATIVE_CONTROL_PROTOCOL_MIN_PEER_REVISION,
  NATIVE_CONTROL_PROTOCOL_REVISION,
  NATIVE_V2_CONTROL_SCHEMA_NAMES,
  OPTIONAL_RUNNER_CONTROL_CONTRACTS,
  RUNNER_CONTROL_SCHEMA_NAMES,
  TUNNEL_WIRE_VERSION,
} from '../schema/protocol.ts'
import { schemas } from '../schema/index.ts'
import { relaxAdditionalProperties } from './lib/relax-additional-properties.ts'

const __dirname = dirname(fileURLToPath(import.meta.url))
const OUT_DIR = join(__dirname, '..', '..', 'schema')

mkdirSync(OUT_DIR, { recursive: true })

// 清空重生，避免改名后旧文件残留造成“看起来还在”的假象
for (const f of readdirSync(OUT_DIR)) {
  if (f.endsWith('.json')) rmSync(join(OUT_DIR, f))
}

const index: string[] = []

for (const [name, schema] of Object.entries(schemas)) {
  // $refStrategy: 'none' —— 完全内联，不产生指向 "definitions/X/properties/..." 的深层内部 $ref。
  // typify 只认识指向 "#/definitions/*" 的引用，深层路径引用它解析不了；内联的代价是文件变大，换来
  // 每个 schema/*.json 都是独立自包含的文档，生成链路更简单可靠。这不是权宜之计，是试过更"聪明"
  // 的方案（$ref + definitions map、shared TypeSpace）之后有实证依据选回来的——见文件头决策记录。
  const jsonSchema = zodToJsonSchema(schema as any, {
    name,
    target: 'jsonSchema7',
    $refStrategy: 'none',
  })
  const filePath = join(OUT_DIR, `${name}.json`)
  writeFileSync(filePath, JSON.stringify(relaxAdditionalProperties(jsonSchema), null, 2) + '\n', 'utf8')
  index.push(name)
}

index.sort()
writeFileSync(
  join(OUT_DIR, '_index.json'),
  JSON.stringify({ schemas: index }, null, 2) + '\n',
  'utf8',
)

// #58：控制面协议指纹不是人工维护的版本号——它由 runner 真正会消费的 schema 文件派生。
// 每个文件先 sha256，再按 schema 名稳定排序后再 hash；单文件摘要保留在 manifest 里，运维
// 看到 aggregate 漂移时可以精确定位是哪个 DTO 改了。名单来源是 schema/protocol.ts，覆盖
// 测试会反向验证每个 runner 控制路由都被该名单覆盖，不能只验证“digest 算得对”。
const missingControlSchemas = RUNNER_CONTROL_SCHEMA_NAMES.filter((name) => !index.includes(name))
if (missingControlSchemas.length > 0) {
  throw new Error(`runner control contract 引用了未注册 schema: ${missingControlSchemas.join(', ')}`)
}
const controlSchemas = RUNNER_CONTROL_SCHEMA_NAMES.map((name) => {
  const text = JSON.stringify(JSON.parse(readFileSync(join(OUT_DIR, `${name}.json`), 'utf8')))
  return { name, sha256: createHash('sha256').update(text).digest('hex') }
})
const canonical = JSON.stringify(controlSchemas)
const digest = `sha256:${createHash('sha256').update(canonical).digest('hex')}`

// Native v2 有自己的一套版本化 runner 控制合同；它和 Docker baseline/optional capability 都不
// 共用 digest。独立计算使 native 新增 status/result/facts 字段不会让生产 Docker runner 被 enforce
// 排除，反向路由覆盖仍由 protocol-coverage.test.ts 保障。
const missingNativeControlSchemas = NATIVE_V2_CONTROL_SCHEMA_NAMES.filter((name) => !index.includes(name))
if (missingNativeControlSchemas.length > 0) {
  throw new Error(`native v2 control contract 引用了未注册 schema: ${missingNativeControlSchemas.join(', ')}`)
}
const nativeControlSchemas = NATIVE_V2_CONTROL_SCHEMA_NAMES.map((name) => {
  const text = JSON.stringify(JSON.parse(readFileSync(join(OUT_DIR, `${name}.json`), 'utf8')))
  return { name, sha256: createHash('sha256').update(text).digest('hex') }
})
const nativeControlDigest = `sha256:${createHash('sha256').update(JSON.stringify(nativeControlSchemas)).digest('hex')}`

// D 档 T01（13-01 §3.2）：optional capability 与 baseline **分开** digest。capability 的 schema
// 名单来源是 OPTIONAL_RUNNER_CONTROL_CONTRACTS（每个 optional 能力各自的合同数组），与
// RUNNER_CONTROL_SCHEMA_NAMES 严格隔离——network schema 绝不能进 baseline 清单，否则 baseline
// digest 一变，enforce 模式会把所有旧 runner 一次性排除。同一份 sha256 派生逻辑复用于 baseline，
// 保证两侧对「同一 schema 文件」给出同一指纹。T01 的 iroh-data-v1 合同为空数组，digest 是对空
// 列表的哈希；T02 填入真实合同后 digest 自动更新，baseline 依旧不变。
const optionalCapabilities: Record<
  string,
  { schemas: { name: string; sha256: string }[]; digest: string }
> = {}
for (const [capability, contracts] of Object.entries(OPTIONAL_RUNNER_CONTROL_CONTRACTS)) {
  const schemaNames = [...new Set(contracts.flatMap((contract) => contract.schemas))].sort()
  const missingOptionalSchemas = schemaNames.filter((name) => !index.includes(name))
  if (missingOptionalSchemas.length > 0) {
    throw new Error(
      `optional capability ${capability} 引用了未注册 schema: ${missingOptionalSchemas.join(', ')}`,
    )
  }
  const schemas = schemaNames.map((name) => {
    const text = JSON.stringify(JSON.parse(readFileSync(join(OUT_DIR, `${name}.json`), 'utf8')))
    return { name, sha256: createHash('sha256').update(text).digest('hex') }
  })
  optionalCapabilities[capability] = {
    schemas,
    digest: `sha256:${createHash('sha256').update(JSON.stringify(schemas)).digest('hex')}`,
  }
}

writeFileSync(
  join(OUT_DIR, '_protocol.json'),
  JSON.stringify(
    {
      revision: CONTROL_PROTOCOL_REVISION,
      minPeerRevision: CONTROL_PROTOCOL_MIN_PEER_REVISION,
      tunnelWireVersion: TUNNEL_WIRE_VERSION,
      dataPlaneWireVersion: DATA_PLANE_WIRE_VERSION,
      capabilities: CONTROL_CAPABILITIES,
      controlSchemas,
      digest,
      nativeControl: {
        revision: NATIVE_CONTROL_PROTOCOL_REVISION,
        minPeerRevision: NATIVE_CONTROL_PROTOCOL_MIN_PEER_REVISION,
        schemas: nativeControlSchemas,
        digest: nativeControlDigest,
      },
      optionalCapabilities,
    },
    null,
    2,
  ) + '\n',
  'utf8',
)

console.log(
  `生成 ${index.length} 个 schema + ${controlSchemas.length} 个控制面 schema 指纹 + ${Object.keys(optionalCapabilities).length} 个 optional capability digest → ${OUT_DIR}`,
)
