// manager/scripts/check-semantics-coverage.ts
//
// 粗粒度漂移守门（review 建议第 5 条）：zod 侧带语义校验（`.superRefine`/`.refine`）的 schema，
// 和它们的复用点（`export const a = b`、`export const a = b.extend(...)`、`z.array(a)`、以及
// 字段位置复用如 `dockerArgs,`），跟 Rust 侧 `impl ValidateSemantics for X` 的清单做一次交叉
// 比对，缺口打印出来让人工核查——不追求完全准确，只做兜底：以后再新增一个 superRefine 或者
// 一个新的复用点，至少会在这里冒个泡。
//
// 用法：npx tsx scripts/check-semantics-coverage.ts（建议接进 CI，非零退出码 = 需要人工核查）

import { readFileSync, readdirSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { stripLineComments } from './lib/comment-strip.ts'

const __dirname = dirname(fileURLToPath(import.meta.url))
const SCHEMA_DIR = join(__dirname, '..', 'schema')
const SEMANTICS_RS = join(__dirname, '..', '..', 'crates', 'forge-proto', 'src', 'semantics.rs')

function pascalCase(camel: string): string {
  return camel.charAt(0).toUpperCase() + camel.slice(1)
}

// 已经人工排查过、结论记录在案的例外——不是漏了，是这个脚本的正则扫描方式结构性看不到。
// 新增例外前请先想想能不能改进脚本本身，而不是无脑往这里加名字。
const KNOWN_EXCEPTIONS: ReadonlySet<string> = new Set([
  // dockerArgs 是被 jobConfig/jobSpec 两个更大 schema 在字段位置引用（不是整体别名/extend），
  // typify 也不会为它生成独立的具名类型（z.record() 直接内联成 HashMap<String,String>）。
  // 校验逻辑在 crate::docker_args::validate_docker_args，由 CreateBuildRequest 和 JobSpec
  // 两个 impl 共同调用——语义确实被复用了，只是复用的落点不是"一个叫 DockerArgs 的类型"。
  'dockerArgs',
  // 补上字段位置复用检测后新发现（不是脚本 bug，是真实的复用关系，只是复用的落点不是
  // 独立类型）：jobConfig 只被 CreateBuildRequest.config 这一个字段位置引用（entities.ts
  // 里没有其它消费点，schema/index.ts 的 registry 也没有单独注册 JobConfig），typify 在
  // 'none' 内联策略下不会为它生成独立的具名类型。它需要的 dockerArgs 校验已经通过
  // CreateBuildRequest 的 impl（validate_docker_args(&self.config.docker_args)）覆盖。
  'jobConfig',
  // GET /v1/runners/jobs/next 的响应体（api.ts: `jobsNext = { res: jobSpec }`）**故意**没有
  // 按其它端点的惯例注册成 `JobsNextResponse: api.jobsNext.res`（不是遗漏，理由见 api.ts
  // jobsNext 定义处的注释）：它跟已注册的 JobSpec 是同一个 zod 对象，如果也注册一份
  // `JobsNextResponse`，会让 typify 对同一份内容生成第二个独立的 Rust 类型——跟
  // generate-schema.ts 决策记录里 SnapshotEvent/BuildSnapshot 那类问题同构，本来就不需要
  // 也不应该有一个叫 JobsNextResponse 的类型存在。"期望 impl ValidateSemantics for
  // JobsNextResponse" 是个不该被满足的假期望，跟 NUMERIC_KNOWN_EXCEPTIONS 里 'manifest'
  // 是同一类情况（校验点直接复用 JobSpec 已有的 impl 覆盖）。
  'JobsNextResponse',
  // PATCH /api/relays/:id 的请求体（2026-09-06，relay 别名分组）：`.refine()` 校验的是
  // "name/groupKey 至少出现一个字段"——纯粹是这个管理面端点自己的请求形状检查，不是
  // runner 控制协议的一部分（api-relays.ts 文件头已点名："管理面按规矩不进协议 baseline
  // digest"）。这类 admin-only schema 在 Rust 侧根本没有对应类型（manager 是 TS-only 的
  // 管理面，runner/client 都不消费 /api/relays），所以永远不会有一个
  // `impl ValidateSemantics for UpdateRelayRequest`——不是遗漏，是这个校验的落点本来就
  // 只在 TS 一侧。
  'UpdateRelayRequest',
])

// req/res 分组端点里，分组名本身若已经以 Request/Response 结尾（如 `manifestResponse`），
// 直接拼接会得到 "ManifestResponseResponse" 这种不存在的名字，跟注册表（schema/index.ts）
// 里的真实 key 对不上。这里做幂等处理：已经是目标后缀就不再重复拼接。
function reqLabel(name: string): string {
  const pascal = pascalCase(name)
  return pascal.endsWith('Request') ? pascal : `${pascal}Request`
}
function resLabel(name: string): string {
  const pascal = pascalCase(name)
  return pascal.endsWith('Response') ? pascal : `${pascal}Response`
}

// ── 数值范围约束（percentage/ratio/posixMode/httpStatus）的检测 ──
//
// 这类约束不靠 `.superRefine()`，而是 zod 原生 `.min()/.max()`，typify 完全不为数字类型生成
// 运行时校验（numeric.rs 顶部注释）。review 已经人工排查过一遍覆盖情况（semantics.rs 顶部
// 注释「2. 数值范围约束」），这里把那次人工排查变成可执行的漂移守门，逻辑跟上面的 refine
// 检测同构：扫「谁用了这个约束」+ 沿别名/extend/数组包含关系做传递闭包，再跟 Rust 侧对账。
const NUMERIC_CONSTRAINTS: Readonly<Record<string, RegExp>> = {
  percentage: /\bpercentage\b/,
  ratio: /\bratio\b/,
  posixMode: /\bposixMode\b/,
  // httpStatus 在 TS 侧没有独立具名类型（errors.ts 里内联在 errorFixture 字段上），
  // 只能按它唯一的字面量形状识别。
  httpStatus: /\.min\(400\)\.max\(599\)/,
}

const VALIDATOR_FN: Readonly<Record<string, string>> = {
  percentage: 'validate_percentage',
  ratio: 'validate_ratio',
  posixMode: 'validate_posix_mode',
  httpStatus: 'validate_http_status',
}

// 已经人工排查过、结论记录在案的例外，理由跟上面 KNOWN_EXCEPTIONS 是同一类问题
// （复用点不落在"一个同名类型"上），只是数值约束这条检测线自己的例外表。
const NUMERIC_KNOWN_EXCEPTIONS: ReadonlySet<string> = new Set([
  // changesetUpsert = manifestEntry.extend({ sha256 }) ——mode 的 posixMode 约束确实继承了，
  // 但 Rust 侧没有、也不需要一个叫 ChangesetUpsert 的 impl：ChangesetMeta::validate_semantics
  // 直接遍历 self.upserts 对每条调用 validate_posix_mode（semantics.rs:151-153 已经写明原因），
  // 校验点落在"消费方 ChangesetMeta"而不是"被复用的 ChangesetUpsert 自己"。
  'changesetUpsert',
  // manifest（entities.ts 的 { manifestVersion, entries: manifestEntry[] } 包装类型）没有进
  // schema/index.ts 注册表——真正对外的是 api.ts 的 manifestResponse.res（结构相同但独立定义），
  // 已经单独在这张表里覆盖。manifest 这个 zod 符号本身从未被 zodToJsonSchema 消费，typify 也就
  // 不会为它生成任何 Rust 类型，"期望 impl ValidateSemantics for Manifest" 是个永远无法满足、
  // 也不需要满足的假期望。
  'manifest',
  // apiRunnerItem = runner.extend(...)，确实经别名继承了 runner 的 percentage（diskFreePct）——
  // 但它注册表生成的 `ApiRunnerItem` 类型**从未被反序列化**：真实 wire 类型是 GET /api/runners
  // 响应里 z.array(apiRunnerItem) 在 $refStrategy:'none' 下内联出来的 `ListApiRunnersResponseItemsItem`
  // （独立 schema/*.json），后者已有 impl 且调了 validate_percentage（semantics.rs 的
  // "数组元素类型名陷阱"一节）。期望一个从不被反序列化的 `ApiRunnerItem` 去实现校验，是与
  // `manifest` 同构的假期望——校验点落在真实被消费的那个内联类型上。
  'apiRunnerItem',
])

// 用于「Rust 侧某个 impl body 是不是靠委托到另一个类型的 validate_semantics() 来覆盖」的判定
// （SnapshotEvent 委托给 BuildSnapshot 就是这个模式）——委托实现里不会出现具体的
// validate_xxx(...) 调用，但语义确实被复用了，不应该误报成漏了。
const DELEGATES_VIA_ANOTHER_IMPL = /\.validate_semantics\(\)/

function addNumericKinds(map: Map<string, Set<string>>, name: string, codeOnlyText: string): void {
  for (const [kind, re] of Object.entries(NUMERIC_CONSTRAINTS)) {
    if (re.test(codeOnlyText)) {
      if (!map.has(name)) map.set(name, new Set())
      map.get(name)!.add(kind)
    }
  }
}

function addArrayRefs(map: Map<string, string[]>, name: string, codeOnlyText: string): void {
  const refs = [...codeOnlyText.matchAll(/z\.array\(\s*(\w+)\s*\)/g)].map((m) => m[1]!)
  if (refs.length > 0) map.set(name, [...(map.get(name) ?? []), ...refs])
}

// 数值约束检测只看代码本体，不看注释——common.ts 里 percentage/ratio 两个定义紧挨着，
// 尾随注释会互相提到对方的名字（"不要混用：percentage 是...ratio 是..."），逐字匹配会把
// 定义块自己误判成"用到了另一个约束"。按行砍掉 `//` 之后的内容就不会有这个问题。
// 实现已抽到 ./lib/comment-strip.ts（含块注释剥离 + 已知局限说明），本文件 import 使用——
// 独立成模块是为了让 src/__tests__/comment-strip.test.ts 能对「剥块注释」这一行做定向反证。

// 字段位置复用检测专用：字符串字面量里的裸标识符不算复用——zod 的 `ctx.addIssue({ path:
// ['runner'] })` 这类写法非常常见（superRefine 回调里报错误路径），`'runner'` 这个字符串
// 内容恰好和 `runner` 这个真实 schema 符号同名，会被朴素的 `\bxxx\b` 正则误判成"这个 schema
// 复用了 runner"。砍掉引号/反引号包住的内容（不处理转义引号，这个仓库的 schema 文件里没有
// 出现过转义引号，足够用）。
function stripStringLiterals(text: string): string {
  return text.replace(/'[^']*'/g, "''").replace(/"[^"]*"/g, '""').replace(/`[^`]*`/g, '``')
}

// ── 1. 扫 TS 源码，找出「自身带 .superRefine()/.refine()」的 schema，以及「= 别的 schema」
//       「= 别的 schema.extend(...)」这两种复用形态 ──
const tsFiles = readdirSync(SCHEMA_DIR)
  .filter((f) => f.endsWith('.ts') && !f.startsWith('index'))
  .map((f) => join(SCHEMA_DIR, f))

const ownRefine = new Set<string>() // const 名（camelCase）
const aliasOf = new Map<string, string>() // X -> Y（X 是 Y 的直接别名或 .extend()）
const ownNumeric = new Map<string, Set<string>>() // const 名 -> 自身直接用到的数值约束种类
const arrayRefs = new Map<string, string[]>() // const 名 -> 它以 z.array(Y) 形式包含的 Y 列表
const fieldRefs = new Map<string, string[]>() // const 名 -> 它以"裸标识符作为字段值"形式包含的 Y 列表（dockerArgs 那类）
// 第二遍扫描（字段位置复用）要用到的原始代码，先在第一遍顺手存下来，不重新读一次文件。
// isGroupLabel=true 的是 req/res 分组端点拆出来的标签（reqLabel/resLabel）——它们按 registry
// 命名约定天然对应一个真实的顶层协议类型，不需要再判断"看起来像不像 zod schema"；
// isGroupLabel=false 的是普通 `export const` 块，需要靠形状过滤掉 sseEventSchemas 这类
// 纯 JS 派发/分组对象（不是 zod schema，不对应任何 Rust 类型）。
const codeScanTargets: { label: string; code: string; isGroupLabel: boolean }[] = []

// 按 "\nexport const " 切块，而不是用正则 lookahead 找边界——后者一旦某个 schema 定义体内
// 出现 `//` 行内注释（我们的 schema 文件里到处都是）就会被误判为块结束，导致后面真正的
// `.superRefine(` 调用被漏扫。按下一个 "export const" 出现的位置切块没有这个问题。
const NAME_AND_REST = /^export const (\w+)\s*=\s*([\s\S]*)$/
const SIMPLE_ALIAS = /^(\w+)\s*$/ // `= buildSnapshot`
const EXTEND_ALIAS = /^(\w+)\.extend\(/ // `= manifestEntry.extend({`

for (const file of tsFiles) {
  const src = readFileSync(file, 'utf8')
  const blocks = src.split(/\n(?=export const )/)
  for (const block of blocks) {
    const m = block.match(NAME_AND_REST)
    if (!m) continue
    const [, name, body] = m
    if (!name || body === undefined) continue
    const trimmed = body.trim()

    // api.ts 里大量 endpoint 是 `export const foo = { req: ..., res: ... }` 这种"分组对象"，
    // 分组名本身不是任何 Rust 类型（registry 里没有 "CreateBuild" 这个 key，只有
    // "CreateBuildRequest"/"CreateBuildResponse"）。整体子串匹配会把"res 里有 superRefine"
    // 误判成"分组名需要一个同名 impl"，产生假阳性。所以分组对象要拆开 req/res 分别看，
    // 按 `<PascalCase(分组名)>Request`/`Response` 这个贯穿全仓库的命名约定映射
    // （见 manager/schema/index.ts 的 registry：`CreateBuildRequest: api.createBuild.req` 这类）。
    if (/^\{/.test(trimmed) && (/\breq\s*:/.test(trimmed) || /\bres\s*:/.test(trimmed))) {
      const reqIdx = trimmed.search(/\breq\s*:/)
      const resIdx = trimmed.search(/\bres\s*:/)
      const reqPart = reqIdx >= 0 ? trimmed.slice(reqIdx, resIdx >= 0 ? resIdx : undefined) : ''
      const resPart = resIdx >= 0 ? trimmed.slice(resIdx) : ''
      // 【对齐数值约束检测线】先剥行注释再判断——refine 检测原来在这里直接扫 reqPart/resPart
      // 的原始文本，数值约束那条线（下面 addNumericKinds/addArrayRefs）一直是先 stripLineComments
      // 再扫。两条线对同一件事处理不一致本身就是 bug（reviewer 指出）：注释里只要提到
      // ".refine(" 这个具体子串（哪怕只是反引号里当代码提及、解释为什么某处不用它），就会被
      // 误判成"这个 schema 自带 refine"，报出一个不该存在的 impl 缺口。
      const reqCode = stripLineComments(reqPart)
      const resCode = stripLineComments(resPart)
      if (reqCode.includes('.superRefine(') || reqCode.includes('.refine(')) {
        ownRefine.add(reqLabel(name))
      }
      if (resCode.includes('.superRefine(') || resCode.includes('.refine(')) {
        ownRefine.add(resLabel(name))
      }
      addNumericKinds(ownNumeric, reqLabel(name), reqCode)
      addNumericKinds(ownNumeric, resLabel(name), resCode)
      addArrayRefs(arrayRefs, reqLabel(name), reqCode)
      addArrayRefs(arrayRefs, resLabel(name), resCode)
      if (reqPart) codeScanTargets.push({ label: reqLabel(name), code: reqCode, isGroupLabel: true })
      if (resPart) codeScanTargets.push({ label: resLabel(name), code: resCode, isGroupLabel: true })
      continue
    }

    // 同上：先剥注释再判断 refine，跟数值约束/字段位置复用两条检测线保持一致
    // （这一处就是 mount 假阳性的直接成因——见本文件顶部这次改动的记录）。
    const bodyCode = stripLineComments(body)
    if (bodyCode.includes('.superRefine(') || bodyCode.includes('.refine(')) {
      ownRefine.add(name)
    }
    addNumericKinds(ownNumeric, name, bodyCode)
    addArrayRefs(arrayRefs, name, bodyCode)
    codeScanTargets.push({ label: name, code: bodyCode, isGroupLabel: false })
    const simple = trimmed.match(SIMPLE_ALIAS)
    const extend = trimmed.match(EXTEND_ALIAS)
    if (simple && simple[1]) aliasOf.set(name, simple[1])
    else if (extend && extend[1]) aliasOf.set(name, extend[1])
  }
}

// ── 字段位置复用检测（dockerArgs 被 jobConfig/jobSpec 当字段值引用这一类）──
//
// 这是四类复用形态里唯一原来只能靠人工白名单的一类：①整体别名、③extend、④z.array() 都有
// 精确的语法锚点（`= Y`、`= Y.extend(`、`z.array(Y)`），②字段位置复用没有——`dockerArgs,`
// 这种简写属性、或 `key: dockerArgs` 这种显式属性，本质上就是"裸标识符出现在某处"，天然比
// 前三类更容易和"同名但无关的东西"撞在一起。控制误报靠两条：
//
// 1. 只把"确认是裸标识符复用了另一个已知 schema 符号"当命中——检索目标只在 `allSchemaNames`
//    （下面收集）范围内找，不是随便什么标识符都算；用 `\b...\b` 保证整词匹配，`(?!\s*:)` 排除
//    "作为对象字面量的 key"这种情况（`dockerArgs: xxx` 里 dockerArgs 是 key，不是复用点），
//    `(?<!typeof\s)` 排除 `z.infer<typeof dockerArgs>` 这种纯类型引用（不是运行时复用）。
// 2. 只在"看起来像真正的 zod schema 构造"的块里找复用点——分组端点的 req/res 已经在第一遍
//    单独处理；`sseEventSchemas` 这种纯 JS 派发/分组对象（`{ snapshot: snapshotEvent, ... }`，
//    本身不是 zod schema、不对应任何 Rust 类型）必须排除，否则会把"这个对象用到了 X"误判成
//    "这个 schema 复用了 X 的语义"。
//
// 实测跑过全部 schema/*.ts：加上这两条限制后只命中 jobConfig/jobSpec 复用 dockerArgs 这一处
// 真实模式，没有其它误报——控制在了可接受范围，值得补。
//
// 检索目标（"可能被复用的符号"）和消费者扫描列表（"谁的字段可能复用了别的符号"）是两个不同
// 的集合，不能混为一谈：
// - 检索目标只能是普通 `export const` 块里"看起来像真正的 zod schema 构造"的那些
//   （camelCase 符号名，字段位置复用只可能裸引用这类符号）——分组端点的 reqLabel/resLabel
//   是本脚本为了跟 Rust 类型名对齐而"造"出来的标签，源码里并不存在这个标识符，不可能被别处
//   拿来当字段值引用，所以不进检索目标。
// - 消费者扫描列表则要把分组端点的 req/res 也包含进来（`JobsNextResponse` 这种），否则会
//   漏掉"顶层协议类型直接由分组端点的 req/res 位置复用某个符号"这种情况（比如
//   `jobsNext = { res: jobSpec }`——jobSpec 直接作为 res 的值，需要被 JobsNextResponse
//   继承其语义要求）。
const fieldReuseTargets = new Set<string>([...ownRefine, ...aliasOf.keys()])
for (const { label, code, isGroupLabel } of codeScanTargets) {
  if (isGroupLabel) continue
  // "看起来像真正的 zod schema 构造"：要么是 `z...(...)`（含跨行链式调用，如
  // `z\n  .record(...)`，不能用 `/^z\.\w+\(/` 这种要求 "z." 紧邻的写法，会漏掉这种格式），
  // 要么已经因为带 refine/是别名而被上面两行收进来了。
  if (/^z\b/.test(code.trim())) fieldReuseTargets.add(label)
}

for (const { label, code, isGroupLabel } of codeScanTargets) {
  if (!isGroupLabel && !fieldReuseTargets.has(label)) continue // 不是"真正的 schema"（比如分组派发对象），跳过
  if (!isGroupLabel && aliasOf.has(label)) continue // 已经被①整体别名/③extend 覆盖，不用这条线再报一遍
  const codeForScan = stripStringLiterals(code) // 排除 ctx.addIssue({ path: ['runner'] }) 这类字符串字面量误判
  for (const target of fieldReuseTargets) {
    if (target === label) continue
    const re = new RegExp(`(?<!typeof\\s)(?<!\\.)\\b${target}\\b(?!\\s*:)`)
    if (re.test(codeForScan)) {
      if (!fieldRefs.has(label)) fieldRefs.set(label, [])
      fieldRefs.get(label)!.push(target)
    }
  }
}

// 传递闭包：X 需要语义校验 ⟺ X 自身带 refine，或者 X 是某个"需要语义校验"的 Y 的别名/extend，
// 或者 X 以 z.array(Y) 形式包含 Y 而 Y 需要语义校验（容器级联，见 semantics.rs 头部
// "规则：容器级联"一节——`z.array(schema)` 会自动校验元素，包括元素自己的 superRefine），
// 或者 X 的字段位置裸引用了需要语义校验的 Y（dockerArgs 那一类——见上面"字段位置复用检测"）。
// 传递闭包的边跟 numericKindsOf() 保持对称（同一份 arrayRefs/fieldRefs 数据，两条检测线都要走）。
function needsSemantics(name: string, seen = new Set<string>()): boolean {
  if (seen.has(name)) return false // 防环
  seen.add(name)
  if (ownRefine.has(name)) return true
  const base = aliasOf.get(name)
  if (base && needsSemantics(base, seen)) return true
  for (const ref of arrayRefs.get(name) ?? []) {
    if (needsSemantics(ref, seen)) return true
  }
  for (const ref of fieldRefs.get(name) ?? []) {
    if (needsSemantics(ref, seen)) return true
  }
  return false
}

const allNames = new Set([...ownRefine.keys(), ...aliasOf.keys(), ...arrayRefs.keys(), ...fieldRefs.keys()])
const tsNeedsSemantics = [...allNames].filter((n) => needsSemantics(n)).sort()

// ── 2. 扫 Rust 侧已经写了哪些 impl ──
//
// 【第四处同类不一致，reviewer 复审时指出的】最初这里读进来的 `rsSrc` 是未剥注释的原始文本，
// 两处直接用它：① `rsImpls` 的 `matchAll(/impl ValidateSemantics for (\w+)/g)`——如果注释里
// 恰好完整写了这个短语（semantics.rs 大量用"参考 XXX 的写法"这类表述，不是不可能），会把一个
// 根本不存在的 impl 计入"已有"，真缺失时不报（假阴性，跟第三处同一种风险）；② 315 行的
// `split(/\n(?=impl ValidateSemantics for )/)` 切块边界——如果被一行注释命中，会把上一个
// **真实** impl 块从中间腰斩，body 缺后半段，误报"漏了某个数值约束"（假阳性，跟 TS 侧
// mount 那次同一种风险）。同一份未剥注释的原始文本，一次性触发了假阴性和假阳性两种风险，
// 补一次 `stripLineComments` 在这里做一次性处理，两处都受益，不用分别改。
const rsSrc = stripLineComments(readFileSync(SEMANTICS_RS, 'utf8'))
const rsImpls = [...rsSrc.matchAll(/impl ValidateSemantics for (\w+)/g)].map((m) => m[1]!).sort()
const rsImplSet = new Set(rsImpls)

// 按 impl 切块（跟 TS 侧按 "export const" 切块同一个道理），用于数值约束检测——refine 那条线
// 只需要知道"impl 存不存在"，数值约束这条线还需要知道"body 里有没有调用对应的 validate_xxx"。
// `rsSrc` 在上面已经剥过注释，这里不用再剥一次。
const rsImplBody = new Map<string, string>()
for (const block of rsSrc.split(/\n(?=impl ValidateSemantics for )/)) {
  const m = block.match(/^impl ValidateSemantics for (\w+)/)
  if (m && m[1]) rsImplBody.set(m[1], block)
}

// ── 3. 交叉比对（superRefine/refine 语义）──
const missing = tsNeedsSemantics.filter(
  (camel) => !rsImplSet.has(pascalCase(camel)) && !KNOWN_EXCEPTIONS.has(camel),
)

// ── 4. 交叉比对（数值范围约束：percentage/ratio/posixMode/httpStatus）──
//
// 传递闭包比 refine 那条线多一种边：X 以 `z.array(Y)` 形式包含 Y（changesetMeta 包含
// changesetUpsert[] 就是这种），Y 需要的约束顺着"包含"关系也算 X 需要——否则 changesetMeta
// 这种"自己没有约束字段，但数组元素类型有"的容器会被判定成不需要校验，漏掉真正的复用点。
function numericKindsOf(name: string, seen: Set<string> = new Set()): Set<string> {
  if (seen.has(name)) return new Set()
  seen.add(name)
  const result = new Set(ownNumeric.get(name) ?? [])
  const base = aliasOf.get(name)
  if (base) for (const k of numericKindsOf(base, seen)) result.add(k)
  for (const ref of arrayRefs.get(name) ?? []) {
    for (const k of numericKindsOf(ref, seen)) result.add(k)
  }
  for (const ref of fieldRefs.get(name) ?? []) {
    for (const k of numericKindsOf(ref, seen)) result.add(k)
  }
  return result
}

const numericCandidates = new Set([...ownNumeric.keys(), ...arrayRefs.keys(), ...aliasOf.keys(), ...fieldRefs.keys()])
const tsNumericUsage = new Map<string, Set<string>>()
for (const name of numericCandidates) {
  const kinds = numericKindsOf(name)
  if (kinds.size > 0) tsNumericUsage.set(name, kinds)
}

const numericMissing: Array<{ tsName: string; rustName: string; kind: string }> = []
for (const [name, kinds] of tsNumericUsage) {
  if (NUMERIC_KNOWN_EXCEPTIONS.has(name)) continue
  const rustName = pascalCase(name) // 对已经是 PascalCase 的分组标签（如 HeartbeatRequest）是幂等的
  const body = rsImplBody.get(rustName)
  for (const kind of kinds) {
    if (!body) {
      numericMissing.push({ tsName: name, rustName, kind })
      continue
    }
    if (DELEGATES_VIA_ANOTHER_IMPL.test(body)) continue // 委托给另一个类型的 impl，视为已覆盖
    if (!body.includes(`${VALIDATOR_FN[kind]}(`)) {
      numericMissing.push({ tsName: name, rustName, kind })
    }
  }
}
numericMissing.sort((a, b) => (a.rustName + a.kind).localeCompare(b.rustName + b.kind))

console.log(`TS 侧带语义校验（自身或经复用继承）的 schema：${tsNeedsSemantics.length} 个`)
console.log(`Rust 侧 impl ValidateSemantics：${rsImpls.length} 个`)

if (missing.length > 0) {
  console.log('\n⚠️ 以下 TS schema 有语义校验，但 Rust 侧找不到对应 PascalCase 名字的 impl：')
  for (const name of missing) {
    const via = aliasOf.has(name) && !ownRefine.has(name) ? `（经 ${aliasOf.get(name)} 复用继承）` : ''
    console.log(`  - ${name} → 期望 impl ValidateSemantics for ${pascalCase(name)} ${via}`)
  }
  console.log(
    '\n这不代表一定是 bug——可能是该 schema 在 Rust 侧用了不同的类型名，或者语义已经通过' +
      '别的方式覆盖（比如委托实现）。但请人工核查一遍，参考 semantics.rs 顶部的说明。',
  )
  process.exitCode = 1
} else {
  console.log('✅ 每个带语义校验的 TS schema，Rust 侧都能找到同名 impl。')
}

console.log(
  '\n（注：字段位置复用——dockerArgs 被 jobConfig/jobSpec 当字段值引用这一类——现在也覆盖了，' +
    '见上面"字段位置复用检测"一节。这条检测线本身可能有遗漏（裸标识符匹配终究是启发式），' +
    '缺口不代表一定是 bug，人工核查参考 semantics.rs 顶部说明。）',
)

console.log(
  `\nTS 侧用到数值范围约束（percentage/ratio/posixMode/httpStatus，直接或经别名/extend/数组` +
    `包含继承）的 schema：${tsNumericUsage.size} 个`,
)
if (numericMissing.length > 0) {
  console.log('\n⚠️ 以下 TS schema 用到了数值范围约束，但 Rust 侧对应 impl 里找不到该校验调用：')
  for (const { tsName, rustName, kind } of numericMissing) {
    console.log(`  - ${tsName} → 期望 impl ValidateSemantics for ${rustName} 内调用 ${VALIDATOR_FN[kind]}(...)`)
  }
  console.log(
    '\n同样不代表一定是 bug——可能约束落在别的字段名/别的 impl 里，或者靠委托实现覆盖。' +
      '人工核查参考 numeric.rs 和 semantics.rs 顶部"2. 数值范围约束"一节。',
  )
  process.exitCode = 1
} else {
  console.log('✅ 每个用到数值范围约束的 TS schema，Rust 侧对应 impl 都能找到该校验调用。')
}
