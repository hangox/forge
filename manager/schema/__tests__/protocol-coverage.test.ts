// manager/schema/__tests__/protocol-coverage.test.ts
//
// #58：`RUNNER_CONTROL_CONTRACTS` 是 schema digest 的 curated 输入，不能退化成“谁想起来谁加”。
// 这条测试反向从真实 routes 源码提取 runner/bootstrap 控制端点，要求与清单逐项一致；同时
// 校验每个 contract 宣称的 zod binding / schema registry 名都真实存在。新增控制端点、换了
// request schema 却忘了更新 protocol.ts，会在 CI 直接失败，而不是若干周后才表现为漏算 digest。

import { createHash } from 'node:crypto'
import { readFileSync, readdirSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { describe, expect, test } from 'vitest'
import { schemas } from '../index.ts'
import { telemetrySchemas } from '../telemetry.ts'
import {
  NATIVE_V2_CONTROL_SCHEMA_NAMES,
  NATIVE_V2_RUNNER_CONTROL_CONTRACTS,
  OPTIONAL_RUNNER_CONTROL_CONTRACTS,
  RUNNER_CONTROL_CONTRACTS,
  RUNNER_CONTROL_SCHEMA_NAMES,
  RUNNER_TELEMETRY_CAPABILITY,
} from '../protocol.ts'
import protocolManifest from '../../../schema/_protocol.json'

const __dirname = dirname(fileURLToPath(import.meta.url))
const ROUTES_DIR = join(__dirname, '..', '..', 'src', 'routes')
const SCHEMA_DIR = join(__dirname, '..', '..', '..', 'schema')

type Route = { routeFile: string; method: string; path: string; source: string }

// 13-01 §3.2：控制面 route 覆盖是「v1 baseline + optional + 独立 native v2」全体。三者的
// digest 归属不同（native v2 不进入 Docker baseline），但所有 runner control 路由都必须在这里
// 有 contract，否则 zValidator binding 与 schema registry 会静默漂移。
const allContracts = [
  ...RUNNER_CONTROL_CONTRACTS,
  ...Object.values(OPTIONAL_RUNNER_CONTROL_CONTRACTS).flat(),
  ...NATIVE_V2_RUNNER_CONTROL_CONTRACTS,
]

/**
 * 每个 Hono `app.get/post/put/patch/delete(...)` 块取到下一条顶层 `app.` 之间；其中含
 * runnerAuth/bootstrapAuth 才是 runner 控制面。
 *
 * ⚠️ **这是纯文本匹配，不区分代码和注释**——在一个非控制面路由块的注释里提到这两个中间件的
 * 名字，就会让它被误判成控制面路由、然后要求登记 contract。2026-08-26 真踩过一次
 * （`api-runners.ts` 的 `GET /` 里一句解释性注释提了中间件名，整条测试直接红）。
 * 保留这个粗糙实现是有意的：收紧成"只看代码不看注释"要引入词法分析，成本远大于收益，
 * 而误判的表现是**测试失败**（吵闹但安全），不是漏检（安静但危险）。踩到时改注释措辞即可。当前 routes 都保持这个扁平写法，若未来重构为抽象
 * helper，应同步把 helper 的真实路由注册点纳入本测试，而不是让清单覆盖检查静默失效。
 * （D 档 T07 起有 PUT 路由——runner 的 Endpoint 绑定是 PUT /me/network-endpoint，所以这里不能只扫 get/post。）
 */
function extractRunnerControlRoutes(routeFile: string, source: string): Route[] {
  const blocks = [...source.matchAll(/app\.(get|post|put|patch|delete)\(\s*'([^']+)'([\s\S]*?)(?=\n\s*app\.|\n\s*return app)/g)]
  return blocks
    .filter((match) => {
      const block = match[3] ?? ''
      // device 注册同样用 bootstrapAuth，但不属于 manager↔runner 控制面；只有 v1 runners.ts
      // 与版本化 native.ts 的 register 明确属于 runner 控制面，不能只按 middleware 名字扫全仓。
      return block.includes('runnerAuth') || (['runners.ts', 'native.ts'].includes(routeFile) && block.includes('bootstrapAuth'))
    })
    .map((match) => ({ routeFile, method: match[1]!.toUpperCase(), path: match[2]!, source: match[3] ?? '' }))
}

describe('runner control protocol coverage', () => {
  test('every real runner/bootstrap control route is listed exactly once in the curated contract', () => {
    const actual = readdirSync(ROUTES_DIR)
      .filter((name) => name.endsWith('.ts'))
      .flatMap((routeFile) => extractRunnerControlRoutes(routeFile, readFileSync(join(ROUTES_DIR, routeFile), 'utf8')))
      .map(({ routeFile, method, path }) => ({ routeFile, method, path }))
      .sort((a, b) => `${a.routeFile}:${a.method}:${a.path}`.localeCompare(`${b.routeFile}:${b.method}:${b.path}`))
    const declared = allContracts
      .map(({ routeFile, method, path }) => ({ routeFile, method, path }))
      .sort((a, b) => `${a.routeFile}:${a.method}:${a.path}`.localeCompare(`${b.routeFile}:${b.method}:${b.path}`))

    expect(declared).toEqual(actual)
  })

  test('every zValidator binding used by a runner control route is declared by that route contract', () => {
    const actual = readdirSync(ROUTES_DIR)
      .filter((name) => name.endsWith('.ts'))
      .flatMap((routeFile) => extractRunnerControlRoutes(routeFile, readFileSync(join(ROUTES_DIR, routeFile), 'utf8')))

    for (const route of actual) {
      const contract = allContracts.find(
        (candidate) =>
          candidate.routeFile === route.routeFile && candidate.method === route.method && candidate.path === route.path,
      )
      expect(contract, `runner control route ${route.routeFile}:${route.method}:${route.path} 缺少 contract`).toBeDefined()
      const validatorBindings = [...route.source.matchAll(/zValidator\(\s*'json'\s*,\s*([A-Za-z_$][\w$]*)\.req/g)].map(
        (match) => match[1]!,
      )
      for (const binding of validatorBindings) {
        expect(
          contract!.bindings,
          `${route.routeFile}:${route.method}:${route.path} 实际用 ${binding}.req 校验，但 contract 未声明该 binding，digest 清单可能漏掉 request schema`,
        ).toContain(binding)
      }
    }
  })

  test('every declared schema binding and generated schema name exists in its route source and registry', () => {
    for (const contract of allContracts) {
      const source = readFileSync(join(ROUTES_DIR, contract.routeFile), 'utf8')
      for (const binding of contract.bindings) {
        expect(source, `${contract.routeFile} must still reference declared binding ${binding}`).toContain(binding)
      }
      for (const schemaName of contract.schemas) {
        expect(schemas, `protocol contract references an unknown registry schema ${schemaName}`).toHaveProperty(schemaName)
      }
    }
  })
})

// ─────────────────────────────────────────────────────────────
// T3 复核 ④（reviewer + team-lead 2026-09-10）：**telemetry schema 的合同覆盖三态**。
//
// 为什么需要：`optionalCapabilities['runner-telemetry-v1'].digest` 只覆盖【合同声明里的】
// schema。实测——改 `TelemetryPlanResponse` 字段 ⇒ digest 变；改 `TelemetrySamplesRequest/
// Response` ⇒ **digest 不变**（它们的合同要等 T5）。而这两个封套正是承载 `status`/`value`/
// `collectorEpoch` 四态语义的地方 ⇒ 从现在到 T5 之间，样本封套**无任何机器拦阻**：
// 把 value 改必填、把 status 收成 enum、改字段名，**全是静默的**
// （`generated-clean.test.ts` 只防"zod 与提交的 JSON 漂移"，不防"有意改了并重新生成"）。
//
// 【三态】未覆盖且未登记 ⇒ 红；未覆盖但已登记（带 reason+task）⇒ 绿；**已覆盖却仍登记 ⇒ 红**。
// 第三条是关键：没有它，T5 填完合同后登记会一直躺着，**下次真漏了就再也看不见**
// （提醒式守卫退化成噪音的机制）。
//
// 【为什么不打印清单】闭环已由「coverage 逼填合同」+「第三态逼删登记」形成，打印是多余的；
// 而每次都打印的东西会被习惯性忽略——它不会让欠债更可见，只会让输出更长。
// 登记项**必须带 reason 与 task**：读到它的时机是确定的（做 T5 时、或查 digest 覆盖范围时）。
// ─────────────────────────────────────────────────────────────
type TelemetryContractDebt = { name: string; reason: string; task: string }

// 🔴 T5 落地：TelemetrySamplesRequest/Response 两项登记已删除——POST /me/telemetry/samples
// 路由与第二条合同同批交付（见 `schema/protocol.ts` 的注释），两个 schema 现在都被合同
// 覆盖，继续留着登记会让下面三态守卫的「已覆盖却仍登记⇒红」分支当场报错（这正是那条
// 分支存在的意义：逼这次改动的人删掉登记，不是留给下一个人发现）。
const TELEMETRY_CONTRACT_DEBT: readonly TelemetryContractDebt[] = []

/**
 * 纯函数：未覆盖且未登记的 schema。**合同列表由调用方限定范围**——
 * 🔴 reviewer 2026-09-10 的反例：若用"被【任意】合同覆盖"（`allContracts`），
 * 把 `TelemetrySamplesRequest` 误挂到 **iroh 的合同**下会得到：
 * ```
 *   三态守卫：它"被覆盖了" ⇒ 第一态不红；登记表里还有它 ⇒ 第三态红 ⇒ 逼你删登记 ⇒ 全绿
 *   ⇒ 两个守卫同时被绕过，且都给出绿
 * ```
 * 后果比"守卫失效"更具体：**digest 归属整个错了**——改 samples 封套会让 **iroh** digest 变
 * （runner 以为 iroh 协议变了，假阳），而 telemetry digest 不变（以为没变，假阴）。
 * ⇒ 判据必须限定在**这个 schema 自己那个 capability 的合同**里。
 */
export function uncoveredTelemetrySchemas(
  names: readonly string[],
  contracts: readonly { schemas: readonly string[] }[],
  debtNames: ReadonlySet<string>,
): string[] {
  const covered = new Set(contracts.flatMap((contract) => contract.schemas))
  return names.filter((name) => !covered.has(name) && !debtNames.has(name))
}

test('反证：telemetry schema 挂到【别的 capability】的合同下 ⇒ 仍必须算未覆盖', () => {
  const names = ['TelemetrySamplesRequest']
  // 用"任意合同"的口径（错误写法）⇒ 漏报
  expect(uncoveredTelemetrySchemas(names, [{ schemas: ['TelemetrySamplesRequest'] }], new Set())).toEqual([])
  // 用"本 capability 合同"的口径（正确写法）⇒ 仍报未覆盖
  expect(uncoveredTelemetrySchemas(names, [], new Set())).toEqual(['TelemetrySamplesRequest'])
})

test('telemetry schema 的合同覆盖三态（未覆盖未登记⇒红 / 已登记⇒绿 / 已覆盖却仍登记⇒红）', () => {
  // 🔴 只统计【本 capability 自己的】合同，不是 allContracts（见上面纯函数的注释）。
  const telemetryContracts = OPTIONAL_RUNNER_CONTROL_CONTRACTS[RUNNER_TELEMETRY_CAPABILITY]
  const covered = new Set(telemetryContracts.flatMap((contract) => contract.schemas))
  const names = Object.keys(telemetrySchemas).sort()
  const debt = new Map(TELEMETRY_CONTRACT_DEBT.map((item) => [item.name, item]))

  // 登记项必须真实存在（防拼错名字后"登记了但没管住任何东西"）。
  for (const item of TELEMETRY_CONTRACT_DEBT) {
    expect(telemetrySchemas, `登记表里的 ${item.name} 不在 telemetrySchemas`).toHaveProperty(item.name)
    expect(item.reason.length, `${item.name} 的 reason 不能为空`).toBeGreaterThan(0)
    expect(item.task.length, `${item.name} 的 task 不能为空`).toBeGreaterThan(0)
  }

  // ① 未覆盖且未登记 ⇒ 红
  const uncoveredUnregistered = uncoveredTelemetrySchemas(names, telemetryContracts, new Set(debt.keys()))
  expect(
    uncoveredUnregistered,
    `以下 telemetry schema 既没被合同覆盖、也不在登记表里 ⇒ 它们的内容变化不会被任何检查发现：\n${uncoveredUnregistered.join('\n')}`,
  ).toEqual([])

  // ② 已覆盖却仍在登记表里 ⇒ 红（逼 T5 删除登记，否则下次真漏了看不见）
  const staleDebt = names.filter((name) => covered.has(name) && debt.has(name))
  expect(
    staleDebt,
    `以下 schema 已被合同覆盖，却仍在待覆盖登记表里 ⇒ 删除登记项（${staleDebt
      .map((name) => debt.get(name)!.task)
      .join('；')}）`,
  ).toEqual([])
})

// 与 generate-schema.ts 完全一致的 baseline digest 派生逻辑（13-01 §3.2：baseline 只用
// RUNNER_CONTROL_SCHEMA_NAMES，optional 单独 hash）。测试里复算一遍，断言 _protocol.json 的
// digest 真是从 schema 内容派生，而不是硬编码的常量。
function computeDigest(schemaNames: string[]): string {
  const controlSchemas = schemaNames.map((name) => {
    const text = JSON.stringify(JSON.parse(readFileSync(join(SCHEMA_DIR, `${name}.json`), 'utf8')))
    return { name, sha256: createHash('sha256').update(text).digest('hex') }
  })
  return `sha256:${createHash('sha256').update(JSON.stringify(controlSchemas)).digest('hex')}`
}

// D 档 T01（13-07 T01 关键断言 + 全局规则「每个任务必须有反证测试」）：
// optional Iroh 能力的 digest 与 baseline 分开；baseline 本身允许「纯新增、未动旧 DTO」的合法演进。
describe('D 档 T01：optional Iroh 能力与 baseline digest 分开', () => {
  test('baseline digest 与当前 schema 一致（纯新增/未动旧 DTO 才允许演进）', () => {
    // 硬约束：baseline digest 必须等于「当前 RUNNER_CONTROL_SCHEMA_NAMES 派生出的值」。
    // 这个常量是当前 schema/_protocol.json 的 digest 原值。若后续 baseline schema 合法演进，
    // 需人工核对「仍是纯新增、未动旧 DTO」再同步此常量。
    // 2026-08-24：T23 真实环回发现 NETWORK_SESSION_REQUIRED（Iroh required 无 proxy.tcp session
    // 错误码）漏进 jobErrorCode 导致 runner 上报 panic，补进 schema——是「纯新增一个错误码、未
    // 动旧 DTO」的 baseline 合法演进，digest 从 a3d49348… 演进为 0903892a…（经人工核对）。
    // 2026-08-25：身份模型改造（定稿 15）把 baseline DTO JobSpec/ReportWorkspaceRequest 的
    // deviceId 换成 projectId（+ workspaceTag），属「有意变更旧 DTO」而非纯新增——digest 从
    // 0903892a… 演进为 d6ff1b89…。这是三层分离的必经一步，旧 runner 会因 digest 不匹配被
    // enforce 模式排除，属预期（身份模型是 breaking 演进）。
    // 2026-08-25（步骤 3）：JobSpec 再加 workspaceTag 字段（决策 C 工作目录分片），digest 从
    // d6ff1b89… 演进为 fa938e91…。
    // 2026-08-25（HTTP 兜底路径收口）：AuthVerifyResponse 加 kind='project' 分支 + 新增
    // 必填的 projectId 字段（不是纯新增字段——required 列表从 [kind,role,deviceId] 变成
    // [kind,role,deviceId,projectId]），属「有意变更旧 DTO」而非纯新增，同上一条同类判断。
    // 修的是身份模型改造（457fc96）留下的真缺口：client 发的 Bearer token 早改成了 project
    // token，但 manager `/v1/auth/verify` 一直只认 kind∈{device,page}，runner 的 HTTP 数据面
    // 兜底路径（sync.rs/git.rs）因此全部收到 BAD_TOKEN（advisor 核实，见
    // docs/testing/09-fast-follow-待办.md §⑫.2）。digest 从 6c4461f9… 演进为 99852dd3…。
    // 2026-08-27（reclaimTargets 生产缺陷修复）：HeartbeatResponse 的 reclaimTargets 从
    // `{deviceId, project}` 改成 `{projectId, project, workspaceTag}`——**有意变更旧 DTO**，
    // 不是纯新增，同上面身份模型改造那两条的判断。修的是身份模型改造（457fc96）漏改契约留下
    // 的真缺口：实现早已发 projectId，契约还写着 deviceId，runner 类型从契约生成 ⇒ 整个心跳
    // 响应解析失败（生产实测 353 次，cancelJobIds/activeReservations 一并丢失）；同时补上
    // workspaceTag——没有它 runner 只能退回"无 tag"路径，而那个目录在真机上不存在
    // （runner-linux-2 实测 2.0G 全在带 tag 的分片里）⇒ 回收会安静地删一个不存在的目录。
    // digest 从 99852dd3… 演进为 1c120fe2…。**旧 runner 会因 digest 不匹配在 enforce 模式被
    // 排除，属预期**——这批本来就必须两端同批升级（wire 变更）。
    // 2026-08-28（workspace 属主生产缺陷修复）：jobErrorCode 纯新增 WORKSPACE_NOT_WRITABLE
    // （runner 在 docker run 之前对 workspace 源码目录做真实可写性探针，失败即上报该码），
    // 未动任何旧 DTO——与 2026-08-24 T23 补 NETWORK_SESSION_REQUIRED 同性质的「纯新增」
    // baseline 合法演进。digest 从 1c120fe2… 演进为 752eb1b2…。
    // 2026-08-29（M0 devices 全家清理，docs/design/16 §M0 末尾）：AuthVerifyResponse 的
    // kind 枚举删 'device' + deviceId 字段 + 两条 superRefine——**动了旧 DTO**，不是纯新增。
    // 新前提下（未上线、两端同步发、整体重部署）已批准此变更（决策表 D-9）；混合版本
    // 窗口不存在，旧 runner 因 digest 不匹配被排除同样是预期行为。digest 从 752eb1b2…
    // 演进为 e377c62e…。
    // 2026-08-30（T7 runnerPhase 可观测性）：PostJobStatusRequest 的 phase 枚举从单值
    // `['image-build']` 扩成三值 `['image-build','running','collecting']`（值域与 common.ts
    // runnerPhase 一致）——**动了旧 DTO**（同定稿 15 那类有意变更，不是纯新增）：phase 的取值
    // 域变宽了。新前提下（未上线、两端同步发）已按 T7 任务批准；旧 runner 因 digest 不匹配在
    // enforce 模式被排除属预期。digest 从 e377c62e… 演进为 58d374f9…。
    // 2026-08-30（T7 滚动升级容错，与 forge主仓复核后追加）：上面这版 enum 收紧会让新 runner
    // 先于 manager 升级时，新 phase 值被 zod 直接拒绝、整条 heartbeat/postJobStatus 请求
    // 400——不该是常态混部窗口的代价。PostJobStatusRequest.phase 与
    // HeartbeatRequest.activeJobs[].phase 都放宽为裸字符串，值域校验挪到消费侧
    // manager/src/lib/runner-phase.ts::normalizeRunnerPhase（未知值记 info 日志后归一化为
    // null）——同样是**动了旧 DTO**（把刚收紧的类型放宽回去），未上线、两端同步发，已批准。
    // digest 从 58d374f9… 演进为 c8a04fb3…。
    // 2026-08-30（reviewer 复核 + qa 真机验证发现的收尾）：HeartbeatRequest.activeJobs[].phase
    // 仍是必填，从不上报 phase 的 runner（如 iOS native runner）心跳带 activeJobs 却缺 phase
    // 字段会被拒 400 INVALID_BODY，跟 postJobStatus.phase 早已 optional 的容忍口径不一致——
    // qa 用真实 HTTP 请求复现了这个缺口。改成 optional 与之对齐；同时把
    // activeExecutionEntry.phase（runner 自身 healthz 用，目前 manager 不轮询）也从 enum
    // 放宽为裸字符串，避免同一个坑将来在这条路径上重演。均是**动了旧 DTO**，未上线、两端
    // 同步发，已批准。digest 从 c8a04fb3… 演进为 55e3b667…。
    // 2026-09-06（docs/design/26 阶段 1，调度按 tag 匹配）：`RegisterRunnerRequest` 与
    // `HeartbeatRequest` 各新增一个 optional 的 `tags` 字段（人配置的调度归属标记，语义见
    // manager/src/lib/tags.ts 文件头）——**纯新增，未动任何旧字段**，与上面 2026-08-24
    // NETWORK_SESSION_REQUIRED、2026-08-28 WORKSPACE_NOT_WRITABLE 同一类合法演进：旧
    // runner 不发这个字段照常通过校验（optional），新 manager 对旧 runner 的行为完全不变。
    // digest 从 55e3b667… 演进为 1a3281d8…。
    // 2026-09-07（docs/design/26 backlog①，host executor 的 job 可能没有镜像）：
    // **变更内容**——imageSourceConfig/imageSpec 两个 discriminated union 各加一个
    // {source:"none"} 分支；CreateBuildRequest.imageTag 从 z.string().min(1) 放宽为
    // .nullable()。**动了旧 DTO**（枚举值扩展 + 必填字段放宽），与 2026-08-30 T7
    // PostJobStatusRequest.phase 单值扩三值同一类，不是"纯新增"。
    // **为什么这在滚动升级窗口里是安全的**：image.source==="none" 只会被新 client 的
    // host-only 项目构造出来，而这类 job 必须携带非空 tags（本文件同一个 createBuild.req
    // 新增的第二道 .refine() 守卫——不声明 tags 就 400，不许提交），所以只会被派给 tags
    // 匹配的 runner。**这条防线依赖 tags 而不是协议版本**——它在"job 的 tags 为空"这种
    // 情况下会失效（[] ⊆ 任何集合，历史 job 零改动继续跑的既有设计），新加的守卫正是为了
    // 堵住这个口子：不让"不声明镜像"和"不声明 tags"同时发生。
    // **实测的部署状态（2026-09-07，会过期，引用前先重新查）**：6 台 runner
    // （runner-pool-1/3、runner-linux-1/2/3、runner-mac-2/mac-runner-01）仍是旧协议
    // digest=55e3b667，只有新装的 runner-mac-1-ios-host 是这次改动前一版 v0.10.0
    // digest=1a3281d8；全部 rev=1/minPeer=1。这 6 台明天才会逐台升级（无构建窗口，
    // 之前有过 SIGTERM 直接 abort 在跑构建、两台下线 30 分钟的事故，不能一次性推）。
    // 在它们升级完之前，上面那条"必须带非空 tags"的守卫就是唯一的防线。
    // digest 从 1a3281d8… 演进为 af269fa5…。
    // tasks阶段2有意演进JobSpec（executionPlan与legacy command互斥），不是optional Iroh漂移。
    // _protocol差异仅JobSpec及能力注册表；旧单命令保留，计划型受per-job与读取版本门禁保护。
    expect(protocolManifest.digest).toBe(
      'sha256:3986372d0851d5f0be428166c56aeb09b0965d934a1da744ffded27f2634784a',
    )
  })

  // 🔴 2026-09-10：下面两条（native / optional）【缺少 baseline 那一组的漂移守卫】，
  // 这是「没跟上」不是「有意为之」——baseline 组的完整形态是三样：
  //   ① 钉死的常量（:209）② 每次合法演进的变更日志（说明这次为什么允许）③ 派生 + 反证（:232）
  // 而这里的 `toBe(computeDigest(NATIVE_V2_CONTROL_SCHEMA_NAMES))` 是【同源自证】：
  // 等式两边都从同一份清单派生 ⇒ 改了清单两边一起变，照样绿。
  // 它验的是「生成器算得对」，不是「集合没被悄悄改」——两个目的，而它长得像后者。
  // 实测（独立 worktree）：把两条 contract 的 schemas 互换 ⇒ 集合不变 ⇒ digest 一字未变 ⇒ 7/7 全绿。
  //
  // 现在不加常量的原因：iOS native 协议正在大改（docs/design/26 要删掉一批机制），
  // 钉了就是每次手改的噪音。
  // 🔴 恢复条件（可用一条命令判定）：`NATIVE_CONTROL_PROTOCOL_REVISION` 从 1 变成 2 时，
  // 照抄 baseline 那一组的三样。optional capability 同理，条件是它的合同数不再增长。
  test('nativeControl 是独立版本化 digest，且不等于 Docker baseline', () => {
    const native = (protocolManifest as typeof protocolManifest & { nativeControl: { revision: number; minPeerRevision: number; digest: string } }).nativeControl
    expect(native.revision).toBe(1)
    expect(native.minPeerRevision).toBe(1)
    expect(native.digest).toBe(computeDigest(NATIVE_V2_CONTROL_SCHEMA_NAMES))
    expect(native.digest).not.toBe(protocolManifest.digest)
  })

  test('optionalCapabilities["iroh-data-v1"].digest 存在且独立于 baseline', () => {
    // 13-07 T01 关键断言：optionalCapabilities.iroh-data-v1.digest 存在。
    const optional = protocolManifest.optionalCapabilities?.['iroh-data-v1']
    expect(optional).toBeDefined()
    expect(optional!.digest).toMatch(/^sha256:[0-9a-f]{64}$/)
    // optional digest 与 baseline digest 必须不同——否则「分开 digest」机制形同虚设，
    // runner 无法在 Iroh 路径上独立协商自己的 capability 版本。
    expect(optional!.digest).not.toBe(protocolManifest.digest)
  })

  // ─────────────────────────────────────────────────────────────
  // T5 落地（33 号 §五·T5 清单 B②）：telemetry optional digest 补上常量守卫——照抄 baseline
  // 的三样（常量 + 变更日志 + 负对照），恢复条件正是这里：合同数 == 2 那一刻。
  //
  // 此前（T3，合同数=1，只有 TelemetryPlanResponse）telemetry digest **没有常量守卫**，
  // 只有 `toMatch(/^sha256:.../)` 的格式检查（同 iroh-data-v1 现在的形态）——那次复核发现
  // 这是变异 (c)「schemas 写成另一个真实存在的 schema」能 7/7 全绿的根因之一：集合一变，
  // 常量守卫会红，但没有常量守卫的地方，变了也没人知道。
  // ─────────────────────────────────────────────────────────────
  test('optionalCapabilities["runner-telemetry-v1"].digest 有常量守卫（T5：合同数=2）', () => {
    const optional = protocolManifest.optionalCapabilities?.[RUNNER_TELEMETRY_CAPABILITY]
    expect(optional).toBeDefined()

    // 正向①：与 baseline 同形的独立性检查。
    expect(optional!.digest).toMatch(/^sha256:[0-9a-f]{64}$/)
    expect(optional!.digest).not.toBe(protocolManifest.digest)

    // 正向②：由 OPTIONAL_RUNNER_CONTROL_CONTRACTS 的 telemetry 合同派生的 schema 集合
    // 复算，必须与 _protocol.json 里的 digest 一致——证明这个 digest 不是手填的，是从
    // 合同数据派生的（跟 baseline 的"撤销派生改成硬编码会让本测试失败"同一条判据）。
    const telemetrySchemaNames = [
      ...new Set(OPTIONAL_RUNNER_CONTROL_CONTRACTS[RUNNER_TELEMETRY_CAPABILITY].flatMap((contract) => contract.schemas)),
    ].sort()
    expect(computeDigest(telemetrySchemaNames)).toBe(optional!.digest)

    // 🔴 常量守卫：T5 落地时（合同数=2，追加 TelemetrySamplesRequest/Response）digest 变为
    // 这个值——集合再变（有人往合同里多加/漏删一个 schema）这里就会红。改这个常量之前，
    // 先确认是不是真的有意往 telemetry 合同的 schema 集合里加了/删了东西。
    expect(optional!.digest).toBe('sha256:d4160e1fec60c789a3ecea50cf7451d4b5458e7593593ce829f8e7e6d54da201')

    // 负对照：schema 集合少一个（模拟"漏填合同/漏生成"），digest 必须变——证明上面那个
    // 常量不是写死凑数的，集合真的变化时这条守卫会感知到。
    expect(computeDigest(telemetrySchemaNames.slice(1))).not.toBe(optional!.digest)
  })

  test('baseline digest 由 schema 内容派生（撤销派生改成硬编码会让本测试失败）', () => {
    // 正向：按生成逻辑复算，与 _protocol.json 里的 digest 一致。
    expect(computeDigest(RUNNER_CONTROL_SCHEMA_NAMES)).toBe(protocolManifest.digest)
    // 反证：名单少一个 schema，digest 必须变——证明 _protocol.json.digest 不是写死的常量，
    // 任何「随手把 digest 替换成固定字符串」的回归都会被这条拦住。
    expect(computeDigest(RUNNER_CONTROL_SCHEMA_NAMES.slice(1))).not.toBe(protocolManifest.digest)
  })
})
