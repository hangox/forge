// manager/schema/__tests__/telemetry.test.ts
//
// T1（runner-telemetry-v1 协议契约）的反证测试。每个用例都对着一条**具体的错误实现**，
// 而不是"跑一遍看它不炸"：
//   - 把非 ok 的值兜底成 0 / null 的实现（四态设计的头号敌人）→ 必须被拒
//   - 给 CPU/内存各开一个具名字段的实现 → 结构性断言（样本里不存在这类字段）
//   - 把 status 收成封闭 enum 的实现 → 未知状态用例必须通过
//   - 用"缺 instances 字段"表达清空采集的实现 → 必须被拒（空数组才是清空）
//   - `value: z.number()` 的实现 → ③ 那条必须红（值域被钉死，boolean 信号就塞不进来）
//
// 【为什么有"可扩展性"那一组】docs/design/33 §六·补 把"加信号不改协议"这个承诺变成了三条
// 机器化判据。判据①的落点是**结构性事实**：wire 封套的生成不读定义注册表——所以这里断言
// 「telemetry.ts 除 zod 外没有任何 import」，而不是靠人记得别去 import。

import { readFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { describe, expect, test } from 'vitest'
import { zodToJsonSchema } from 'zod-to-json-schema'
import {
  telemetryPlan,
  telemetrySample,
  telemetrySamples,
  TELEMETRY_SAMPLE_STATES,
  MAX_TELEMETRY_SAMPLES_PER_BATCH,
  MAX_TELEMETRY_PLAN_INSTANCES,
} from '../telemetry.ts'

const __dirname = dirname(fileURLToPath(import.meta.url))
const TELEMETRY_SRC = join(__dirname, '..', 'telemetry.ts')

const baseSample = {
  instanceId: 'host-cpu',
  definitionId: 'cpu.busy_ratio',
  definitionRevision: 1,
  collectorEpoch: 'ce-1',
  sampleSeq: 42,
  ageMs: 150,
  windowMs: 10_000,
  aggregation: 'delta-ratio',
  scope: 'execution-host',
}

const planInstance = {
  instanceId: 'host-cpu',
  definitionId: 'cpu.busy_ratio',
  definitionRevision: 1,
  collector: 'cpu-times',
  consumers: ['scheduling', 'display'],
  scope: 'execution-host',
  aggregation: 'delta-ratio',
  intervalMs: 2_000,
  windowMs: 10_000,
  retainedWindows: 4,
  evidenceWindows: 3,
  staleAfterMs: 30_000,
}

const plan = { version: 1, revision: 'c12', pollIntervalMs: 30_000, instances: [planInstance] }

const batch = {
  version: 1,
  epoch: 7,
  collectionRevision: 'c12',
  collectors: { 'cpu-times': 1, 'memory-available': 1 },
  samples: [
    { ...baseSample, status: 'ok', value: 0.82 },
    {
      ...baseSample,
      instanceId: 'host-memory',
      definitionId: 'memory.available_ratio',
      status: 'failed',
      errorCode: 'READ_TIMEOUT',
    },
  ],
}

/** 三条已注册的 telemetry schema 的生成结果——用于"信号 token 不得出现"的扫描。 */
function telemetrySchemaDocs(): unknown[] {
  const names = ['TelemetryPlanResponse', 'TelemetrySamplesRequest', 'TelemetrySamplesResponse']
  return [telemetryPlan.res, telemetrySamples.req, telemetrySamples.res].map((schema, index) =>
    zodToJsonSchema(schema as never, {
      name: names[index]!,
      target: 'jsonSchema7',
      $refStrategy: 'none',
    }),
  )
}

function telemetrySchemaText(): string {
  return telemetrySchemaDocs()
    .map((doc) => JSON.stringify(doc))
    .join('\n')
}

/** samples 数组元素的属性名——走真实生成链，断言的是 wire 上真正出现的字段。 */
function sampleItemProperties(): string[] {
  const json = zodToJsonSchema(telemetrySamples.req, {
    name: 'TelemetrySamplesRequest',
    target: 'jsonSchema7',
    $refStrategy: 'none',
  }) as { definitions: Record<string, { properties: { samples: { items: { properties: Record<string, unknown> } } } }> }
  return Object.keys(json.definitions.TelemetrySamplesRequest!.properties.samples.items.properties)
}

describe('telemetrySample：四态是独立判别字段，非 ok 不得带 value', () => {
  test('ok 必须带 value，且 0 / false 是合法真实值（不能被当成"没测到"）', () => {
    for (const value of [0.82, 0, false, true, 'idle', { a: 1 }, [1, 2]]) {
      const parsed = telemetrySample.safeParse({ ...baseSample, status: 'ok', value })
      expect(parsed.success, `ok + value=${JSON.stringify(value)} 应通过`).toBe(true)
    }
  })

  test('反证：ok 缺 value 必须被拒（否则"ok 但没值"会一路进评分）', () => {
    const parsed = telemetrySample.safeParse({ ...baseSample, status: 'ok' })
    expect(parsed.success).toBe(false)
    // 去掉这条守卫（比如把 value 改成 optional 且不检查）时，本用例是唯一会变红的地方。
    expect(JSON.stringify(parsed.error?.issues)).toContain('value 必须存在')
  })

  test('反证：已知非 ok 带 value 必须被拒——0 / -1 / null 都不是"没测到"的合法表达', () => {
    for (const status of ['failed', 'unsupported', 'stale']) {
      for (const value of [0, -1, null, 0.0]) {
        const parsed = telemetrySample.safeParse({ ...baseSample, status, value })
        expect(parsed.success, `${status} + value=${JSON.stringify(value)} 应被拒`).toBe(false)
      }
    }
  })

  test('反证：ok + value=null 必须被拒（F1）——Rust 的 Option<T> 不加 skip_serializing_if 就会发出 null', () => {
    // null 从 ok 这一侧漏过来的后果和「用 0 表示没测到」完全一样：会被当成「测到了，值是空」。
    // 触发路径很具体，不是理论边界：`Option<f64>` 序列化默认就是 `"value": null`。
    const parsed = telemetrySample.safeParse({ ...baseSample, status: 'ok', value: null })
    expect(parsed.success).toBe(false)
    expect(JSON.stringify(parsed.error?.issues)).toContain('不得为 null')
  })

  test('collectorEpoch 是必填的样本身份字段——缺了就构造不出样本（T3·补）', () => {
    // 它与 batch 级 epoch 是两个东西：采集器实例重建（进程内 task 重启/计划变更）时必须换新值，
    // 否则「新 seq 被当成旧 seq 的重复」或「旧重发被当成新的」——两条路都静默（32 号 §177）。
    const { collectorEpoch: _omit, ...withoutEpoch } = baseSample
    expect(telemetrySample.safeParse({ ...withoutEpoch, status: 'ok', value: 0.5 }).success).toBe(false)
    expect(telemetrySample.safeParse({ ...baseSample, collectorEpoch: '', status: 'ok', value: 0.5 }).success).toBe(false)
    // 不同 epoch + 同 seq 是合法样本（正是"实例重建后 seq 从 1 开始"的形态）
    expect(
      telemetrySample.safeParse({ ...baseSample, collectorEpoch: 'ce-2', sampleSeq: 1, status: 'ok', value: 0.5 }).success,
    ).toBe(true)
  })

  test('反证：每个「已知非 ok」状态都必须拒绝 value——执法范围是从冻结表派生的（F2）', () => {
    // 这条测试直接遍历 TELEMETRY_SAMPLE_STATES：将来新增第 5 个已知状态时，它会**自动**要求
    // 那个状态也拒绝 value。手工维护的第二张「非 ok 状态」表漏改时，这条会红。
    for (const state of TELEMETRY_SAMPLE_STATES.filter((s) => s !== 'ok')) {
      for (const value of [0, 1, false, 'x', null, {}]) {
        expect(
          telemetrySample.safeParse({ ...baseSample, status: state, value }).success,
          `${state} + value=${JSON.stringify(value)} 应被拒`,
        ).toBe(false)
      }
    }
  })

  test('非 ok 不带 value 是合法的，可带诊断码', () => {
    for (const status of ['failed', 'unsupported', 'stale']) {
      expect(telemetrySample.safeParse({ ...baseSample, status }).success).toBe(true)
      expect(
        telemetrySample.safeParse({ ...baseSample, status, errorCode: 'READ_TIMEOUT' }).success,
      ).toBe(true)
    }
  })

  test('反证：未知 status 必须放行——收成封闭 enum 的实现会让整批样本 400', () => {
    // 32 号 §3.2：未知状态是前向兼容输入，只隔离该项，不使整个通道硬失败。
    const parsed = telemetrySample.safeParse({ ...baseSample, status: 'warming-up' })
    expect(parsed.success).toBe(true)
    // 同一个 schema 也接受未知 status 携带 value（该项由消费侧隔离，不由通道拒绝）。
    expect(telemetrySample.safeParse({ ...baseSample, status: 'warming-up', value: 3 }).success).toBe(true)
  })
})

describe('通用封套：加一种新信号不改 schema', () => {
  test('样本属性名恰好是这套通用字段——多一个按信号命名的字段就会红', () => {
    // 快照式断言（不是封闭禁名清单）：任何新增字段都得先改这里，而「加信号不改 schema」这条
    // 判据的全部意义就是**不该有新增字段**。
    expect(sampleItemProperties().sort()).toEqual([
      'ageMs',
      'aggregation',
      'collectorEpoch',
      'definitionId',
      'definitionRevision',
      'errorCode',
      'instanceId',
      'sampleSeq',
      'scope',
      'status',
      'value',
      'windowMs',
    ])
  })

  test('反证：registry 治理字段不得被 enum/const 钉死（F6）——把 definitionId 写成 z.enum([...]) 会在这里红', () => {
    // 上一版用封闭禁名清单的测试抓不到这种退化：**字段名一个没变，只是值域被钉死**，测试仍绿。
    const GOVERNED = ['instanceId', 'definitionId', 'collector', 'aggregation', 'scope', 'consumers']
    const offenders: string[] = []
    const scan = (node: unknown, path: string) => {
      if (Array.isArray(node)) return node.forEach((v, i) => scan(v, `${path}[${i}]`))
      if (node === null || typeof node !== 'object') return
      const obj = node as Record<string, unknown>
      const props = obj.properties as Record<string, unknown> | undefined
      if (props) {
        for (const [key, value] of Object.entries(props)) {
          if (GOVERNED.includes(key)) {
            const text = JSON.stringify(value)
            if (/"enum"/.test(text) || /"const"/.test(text)) offenders.push(`${path}.${key}: ${text}`)
          }
          scan(value, `${path}.${key}`)
        }
      }
      for (const [key, value] of Object.entries(obj)) {
        if (key !== 'properties') scan(value, `${path}.${key}`)
      }
    }
    scan(telemetrySchemaDocs(), '#')
    expect(offenders, offenders.join('\n')).toEqual([])
  })

  test('两条语义完全不同的信号走同一个 schema：只有取值不同，没有结构差异', () => {
    const cpu = { ...baseSample, status: 'ok', value: 0.82 }
    const configFingerprint = {
      instanceId: 'host-config',
      definitionId: 'config.effective_fingerprint',
      definitionRevision: 3,
      collectorEpoch: 'ce-1',
      sampleSeq: 7,
      ageMs: 5,
      windowMs: 10_000,
      aggregation: 'single-fresh',
      scope: 'execution-host',
      status: 'ok',
      value: { usesDefaults: true, keys: ['jdk', 'ndk'] },
    }
    expect(telemetrySample.safeParse(cpu).success).toBe(true)
    expect(telemetrySample.safeParse(configFingerprint).success).toBe(true)
  })
})

// ─────────────────────────────────────────────
// docs/design/33 §六·补：reviewer 把"可扩展"这个承诺变成了三条机器化判据。
// 下面这一组就是它们在本设计里的落点。
// ─────────────────────────────────────────────
describe('可扩展性判据（怎么被验，就怎么设计）', () => {
  test('① 封套的 schema 不读定义注册表：telemetry.ts 除 zod 外没有任何 import', () => {
    const src = readFileSync(TELEMETRY_SRC, 'utf8')
    const imports = [...src.matchAll(/^import\s[^\n]*from\s+'([^']+)'/gm)].map((m) => m[1])
    expect(imports, '封套 schema 一旦 import 了定义/注册表模块，加信号就得改协议').toEqual(['zod'])
  })

  test('① 一条换了 valueKind 的新信号（boolean）只作为数据流过，不产生任何 schema 改动', () => {
    // 变异体必须是 boolean 而不是第二个 number——只加第二个 number 时 `z.number()` 的实现
    // 照样通过，测不出"值域被钉死"。
    const booleanInstance = {
      instanceId: 'host-process',
      definitionId: 'process.exists',
      definitionRevision: 1,
      collector: 'proc-scan',
      consumers: ['display'],
      scope: 'execution-host',
      aggregation: 'single-fresh',
      intervalMs: 10_000,
      windowMs: 10_000,
      retainedWindows: 1,
      evidenceWindows: 1,
      staleAfterMs: 30_000,
    }
    expect(telemetryPlan.res.safeParse({ ...plan, instances: [...plan.instances, booleanInstance] }).success).toBe(true)

    const booleanSample = {
      ...baseSample,
      instanceId: 'host-process',
      definitionId: 'process.exists',
      aggregation: 'single-fresh',
      status: 'ok',
      value: true,
    }
    expect(telemetrySamples.req.safeParse({ ...batch, samples: [booleanSample] }).success).toBe(true)

    // 且这些名字**不出现在任何生成的 schema 文本里**——把信号写进 schema 的实现会在这里露馅。
    const text = telemetrySchemaText()
    for (const token of ['process.exists', 'proc-scan', 'host-process']) {
      expect(text, `信号 token ${token} 不该出现在 wire schema 里`).not.toContain(token)
    }
  })

  test('② 生成物里没有任何信号 token 落在属性名或 enum/const 取值上', () => {
    const SIGNAL_WORDS = new Set(['cpu', 'memory', 'mem', 'disk', 'process', 'gpu', 'swap', 'load', 'temp', 'network'])
    // camelCase 拆词后比对，避免 "collection" 里的 "io"、"instance" 里的 "stance" 这类子串误报。
    const words = (name: string) => name.split(/(?=[A-Z])/).map((w) => w.toLowerCase())

    const offenders: string[] = []
    const walk = (node: unknown, path: string) => {
      if (Array.isArray(node)) return node.forEach((v, i) => walk(v, `${path}[${i}]`))
      if (node === null || typeof node !== 'object') return
      const obj = node as Record<string, unknown>
      if (obj.properties && typeof obj.properties === 'object') {
        for (const [key, value] of Object.entries(obj.properties as Record<string, unknown>)) {
          if (words(key).some((w) => SIGNAL_WORDS.has(w))) offenders.push(`${path}.${key}（属性名）`)
          walk(value, `${path}.${key}`)
        }
      }
      for (const [key, value] of Object.entries(obj)) {
        if (key === 'properties') continue
        if ((key === 'const' || key === 'enum') && typeof value === 'string' && words(value).some((w) => SIGNAL_WORDS.has(w))) {
          offenders.push(`${path}.${key}=${value}（取值钉死了信号）`)
        }
        if (key === 'enum' && Array.isArray(value)) {
          for (const v of value) {
            if (typeof v === 'string' && words(v).some((w) => SIGNAL_WORDS.has(w))) {
              offenders.push(`${path}.enum 含 ${v}（取值钉死了信号）`)
            }
          }
        }
        walk(value, `${path}.${key}`)
      }
    }
    walk(telemetrySchemaDocs(), '#')
    expect(offenders, offenders.join('\n')).toEqual([])
  })

  test('③ value 必须容纳 number / boolean / string / 结构化值（z.number() 的实现会在这里红）', () => {
    const values: unknown[] = [0.82, 0, true, false, 'idle', { usesDefaults: true }, [1, 2]]
    for (const value of values) {
      const parsed = telemetrySample.safeParse({ ...baseSample, status: 'ok', value })
      expect(parsed.success, `value=${JSON.stringify(value)} 必须被接受`).toBe(true)
    }
    // 另一半：非 ok 带 value 必须被拒（缺了它，四态就退化成一个数字加一个布尔）。
    expect(telemetrySample.safeParse({ ...baseSample, status: 'failed', value: true }).success).toBe(false)
  })
})

// ─────────────────────────────────────────────
// T5 复核②（reviewer 实测：telemetryName 不拒控制字符时，能构造出两组不同字段值拼出
// 同一个 dedupKey 的碰撞——manager/src/lib/telemetry-sample-store.ts 的 dedupKey/latestKey
// 用 NUL 当分隔符）。收紧字符集本身不是本文件该做的事（它是 registry 层的命名约束，本文件
// 只锁"有界"），但既然要收紧，就必须钉住两件事：① 真的拒绝控制字符（否则收紧是摆设）；
// ② 不能改变导出的 JSON Schema（否则会顺带改变 optionalCapabilities['runner-telemetry-v1']
// 的聚合 digest——这条本身不该在这次收紧里发生，protocol-coverage.test.ts 的digest常量守卫
// 是这一半的真正判据；这里只补"数字段/token 各走一次真实校验路径"这一半）。
// ─────────────────────────────────────────────
describe('telemetryName 收紧字符集：拒绝控制字符（T5 复核②）', () => {
  test('正常名字（含常见分隔符 . 与 -）继续通过，不能收紧过头', () => {
    for (const name of ['host-cpu', 'cpu.busy_ratio', 'a', 'A'.repeat(64), 'name with space']) {
      expect(
        telemetrySample.safeParse({ ...baseSample, instanceId: name, status: 'ok', value: 1 }).success,
        `${JSON.stringify(name)} 应该通过——本次只拒控制字符，不拒空格等可打印字符`,
      ).toBe(true)
    }
  })

  test('反证：instanceId/definitionId 携带控制字符必须被拒——这正是能构造出 dedupKey 碰撞的输入', () => {
    // 覆盖三类：C0（NUL 是 dedupKey 的分隔符本体）、DEL、C1。去掉 .refine() 时这条会全红。
    const NUL = String.fromCharCode(0x00)
    const DEL = String.fromCharCode(0x7f)
    const C1 = String.fromCharCode(0x85) // NEL，C1 范围里常见的一个
    const poisoned = [`host${NUL}cpu`, `host${DEL}cpu`, `host${C1}cpu`, NUL, DEL]
    for (const name of poisoned) {
      const byInstanceId = telemetrySample.safeParse({ ...baseSample, instanceId: name, status: 'ok', value: 1 })
      expect(byInstanceId.success, `instanceId=${JSON.stringify(name)} 应被拒`).toBe(false)
      const byDefinitionId = telemetrySample.safeParse({ ...baseSample, definitionId: name, status: 'ok', value: 1 })
      expect(byDefinitionId.success, `definitionId=${JSON.stringify(name)} 应被拒`).toBe(false)
    }
  })

  test('反证的直接动机：NUL 曾经能让两组不同字段拼出同一个 dedupKey——收紧之后这组构造输入至少有一侧被拒', () => {
    // 还原 reviewer 的构造：分隔符是 NUL 时，
    //   (instanceId="a", definitionId="\0b") 与 (instanceId="a\0", definitionId="b") 之类
    // 拼接后可能产生同一个 join 结果。这里不重新实现 dedupKey，只证明"构造这条攻击输入所需要
    // 的至少一个字段"在 wire 层已经过不了校验——攻击面在入口就被切断，不需要等到 dedupKey 那层。
    const NUL2 = String.fromCharCode(0x00)
    const a = { ...baseSample, instanceId: 'a', definitionId: `${NUL2}b`, status: 'ok' as const, value: 1 }
    const b = { ...baseSample, instanceId: `a${NUL2}`, definitionId: 'b', status: 'ok' as const, value: 1 }
    expect(telemetrySample.safeParse(a).success).toBe(false)
    expect(telemetrySample.safeParse(b).success).toBe(false)
  })

  test('这次收紧不改变导出的 JSON Schema——.refine() 不参与 zodToJsonSchema 的输出（否则会顺带改 digest）', () => {
    const instanceIdSchema = (
      zodToJsonSchema(telemetrySamples.req, {
        name: 'TelemetrySamplesRequest',
        target: 'jsonSchema7',
        $refStrategy: 'none',
      }) as {
        definitions: Record<string, { properties: { samples: { items: { properties: Record<string, unknown> } } } }>
      }
    ).definitions.TelemetrySamplesRequest!.properties.samples.items.properties.instanceId
    // 换成 .regex() 会在这里多出一个 "pattern" 键——那条改动会改变 schema/*.json 的内容，
    // 进而改变 optionalCapabilities['runner-telemetry-v1'] 的聚合 digest。
    expect(instanceIdSchema).toEqual({ type: 'string', minLength: 1, maxLength: 64 })
  })
})

// ─────────────────────────────────────────────
// T5 复核 E（次修）：telemetryName 之外的三个平行有界字符串——telemetryToken/
// telemetryRevision/telemetryCollectorEpoch——本该跟 telemetryName 一样拒绝控制字符
// （§67：四个并排定义，规则只落在一个上，是同一个动作的 N 个调用点没对齐）。这里补
// telemetryRevision（collectionRevision）与 telemetryCollectorEpoch（collectorEpoch）
// ——两者都只作为普通属性使用，实测确认收紧不动 digest。telemetryToken **维持现状不收紧**
// （team-lead 2026-09-10 裁决）：它是唯一被用作 `z.record()` key 类型的成员
// （`telemetrySamples.req.collectors`），套 `.refine()` 会让 zodToJsonSchema 丢掉 record 的
// `propertyNames` 推导——真正的代价是删掉一条所有 JSON Schema 消费方都执行的约束，digest
// 变化只是这个删除动作的可观察副作用，不是危害本身（见 `telemetry.ts` 里 telemetryToken
// 定义处的完整说明）。
// ─────────────────────────────────────────────
describe('telemetryRevision/telemetryCollectorEpoch 收紧字符集：拒绝控制字符（T5 复核 E，次修）', () => {
  test('正常值继续通过，不能收紧过头', () => {
    for (const value of ['c12', 'epoch-a', 'p000000000000000000000000']) {
      expect(telemetrySample.safeParse({ ...baseSample, collectorEpoch: value, status: 'ok', value: 1 }).success).toBe(true)
      expect(telemetrySamples.req.safeParse({ ...batch, collectionRevision: value }).success).toBe(true)
    }
  })

  test('反证：collectorEpoch 携带控制字符必须被拒', () => {
    const NUL = String.fromCharCode(0x00)
    const DEL = String.fromCharCode(0x7f)
    for (const value of [`epoch${NUL}a`, `epoch${DEL}a`, NUL]) {
      expect(
        telemetrySample.safeParse({ ...baseSample, collectorEpoch: value, status: 'ok', value: 1 }).success,
        `collectorEpoch=${JSON.stringify(value)} 应被拒`,
      ).toBe(false)
    }
  })

  test('反证：collectionRevision 携带控制字符必须被拒', () => {
    const NUL = String.fromCharCode(0x00)
    const DEL = String.fromCharCode(0x7f)
    for (const value of [`c1${NUL}2`, `c1${DEL}2`, NUL]) {
      expect(
        telemetrySamples.req.safeParse({ ...batch, collectionRevision: value }).success,
        `collectionRevision=${JSON.stringify(value)} 应被拒`,
      ).toBe(false)
    }
  })

  test('这两处收紧不改变导出的 JSON Schema（跟 telemetryName 的情形一致——普通属性位置安全）', () => {
    const req = zodToJsonSchema(telemetrySamples.req, {
      name: 'TelemetrySamplesRequest',
      target: 'jsonSchema7',
      $refStrategy: 'none',
    }) as {
      definitions: Record<
        string,
        { properties: { collectionRevision: unknown; samples: { items: { properties: Record<string, unknown> } } } }
      >
    }
    expect(req.definitions.TelemetrySamplesRequest!.properties.collectionRevision).toEqual({
      type: 'string',
      minLength: 1,
      maxLength: 64,
    })
    expect(req.definitions.TelemetrySamplesRequest!.properties.samples.items.properties.collectorEpoch).toEqual({
      type: 'string',
      minLength: 1,
      maxLength: 64,
    })
  })
})

describe('telemetryToken 维持现状不收紧字符集：record key 用法会删掉一条 wire 约束（T5 复核 E，team-lead 裁决）', () => {
  test('collectors record 的 propertyNames 仍然存在——这是"维持现状"这个决定唯一的存在理由，一旦它消失说明约束被误删了', () => {
    // 这条测试本身就是那个"结构性trip-wire"：如果将来有人把 telemetryToken 包进
    // rejectControlChars（哪怕只是照抄 telemetryRevision 的样子"顺手"改了），
    // propertyNames 会消失，这里会先于 protocol-coverage.test.ts 的 digest 常量守卫
    // 报错，且报错信息直接指向真正的危害，不需要重新排查一遍。
    const req = zodToJsonSchema(telemetrySamples.req, {
      name: 'TelemetrySamplesRequest',
      target: 'jsonSchema7',
      $refStrategy: 'none',
    }) as {
      definitions: Record<string, { properties: { collectors: { propertyNames?: unknown } } }>
    }
    expect(
      req.definitions.TelemetrySamplesRequest!.properties.collectors.propertyNames,
      // 🔴 team-lead 更正：危害不是"digest 变了"，digest 变化只是这个删除动作的一个可
      // 观察副作用——真正的危害是下面这句话本身。
      'collectors 的 propertyNames 消失了——如果这是因为给 telemetryToken 加了 .refine()：' +
        '这会把 collectors 这个 record 的 key 长度约束（minLength:1/maxLength:32）从 wire ' +
        'schema 上整个删掉，变成只在 TS 运行时生效的检查——所有 JSON Schema 消费方（含跨语言 ' +
        'codegen 生成的 Rust 类型）都会失去这条约束。这是删约束，不是改哈希；不要因为"只是 ' +
        'digest 变了、认领一下就行"而放行这个改动——team-lead 已经裁决维持现状，先看 ' +
        'telemetry.ts 里 telemetryToken 定义处的完整说明。',
    ).toEqual({ minLength: 1, maxLength: 32 })
  })

  test('telemetryToken 本身仍然接受控制字符（如实反映"维持现状"这个已裁决的状态，不是遗忘）', () => {
    const NUL = String.fromCharCode(0x00)
    // aggregation 是普通属性位置的 telemetryToken 用法。
    expect(telemetrySample.safeParse({ ...baseSample, aggregation: `delta${NUL}ratio`, status: 'ok', value: 1 }).success).toBe(true)
  })
})

describe('telemetryPlan：空数组才是清空', () => {
  test('正常计划通过，且 instances 可以为空数组（清空采集）', () => {
    expect(telemetryPlan.res.safeParse(plan).success).toBe(true)
    expect(telemetryPlan.res.safeParse({ ...plan, instances: [] }).success).toBe(true)
  })

  test('反证：缺 instances 字段必须被拒——"缺字段"和"空数组"如果都能清空，一次序列化 bug 就会静默停采', () => {
    const { instances: _instances, ...withoutInstances } = plan
    expect(telemetryPlan.res.safeParse(withoutInstances).success).toBe(false)
  })

  test('实例数与样本条数是两个独立预算（F4）——把 samples 的上限拿来限 instances 会在这里红', () => {
    const tooManyInstances = {
      ...plan,
      instances: Array.from({ length: MAX_TELEMETRY_PLAN_INSTANCES + 1 }, () => planInstance),
    }
    expect(telemetryPlan.res.safeParse(tooManyInstances).success).toBe(false)
    expect(MAX_TELEMETRY_PLAN_INSTANCES).toBeLessThan(MAX_TELEMETRY_SAMPLES_PER_BATCH)
  })
})

describe('telemetrySamples：上报批次与逐项 ack', () => {
  test('正常批次通过（ok 与非 ok 混批，各自独立）', () => {
    expect(telemetrySamples.req.safeParse(batch).success).toBe(true)
  })

  test('反证：批次里只要有一条非 ok 带 value，整批就被拒——不允许"部分兜底"', () => {
    const poisoned = {
      ...batch,
      samples: [...batch.samples, { ...baseSample, instanceId: 'host-disk', status: 'failed', value: 0 }],
    }
    expect(telemetrySamples.req.safeParse(poisoned).success).toBe(false)
  })

  test('批次条数有上界（暂定值，不是实测预算）', () => {
    const tooMany = {
      ...batch,
      samples: Array.from({ length: MAX_TELEMETRY_SAMPLES_PER_BATCH + 1 }, () => ({ ...baseSample, status: 'ok', value: 1 })),
    }
    expect(telemetrySamples.req.safeParse(tooMany).success).toBe(false)
  })

  test('ack 的 outcome 是封闭三值：受理 / 幂等重复 / 明确拒绝', () => {
    const ack = {
      desiredCollectionRevision: 'c13',
      results: [
        { instanceId: 'host-cpu', definitionId: 'cpu.busy_ratio', definitionRevision: 1, collectorEpoch: 'ce-1', sampleSeq: 42, outcome: 'accepted' },
        { instanceId: 'host-cpu', definitionId: 'cpu.busy_ratio', definitionRevision: 1, collectorEpoch: 'ce-1', sampleSeq: 41, outcome: 'duplicate' },
        {
          instanceId: 'host-cpu',
          definitionId: 'cpu.busy_ratio',
          definitionRevision: 1,
          collectorEpoch: 'ce-1',
          sampleSeq: 40,
          outcome: 'rejected',
          reason: 'conflicting-content',
        },
      ],
    }
    expect(telemetrySamples.res.safeParse(ack).success).toBe(true)
    expect(
      telemetrySamples.res.safeParse({ ...ack, results: [{ ...ack.results[0], outcome: 'whatever' }] }).success,
    ).toBe(false)
  })
})
