// manager/src/lib/__tests__/telemetry-sample-store.test.ts
//
// T5 清单 A⑤⑥：去重键必须容忍「不同 collectorEpoch + 相同 sampleSeq」（那是采集器实例重建
// 后 seq 从 1 开始的合法形态，把 (instanceId, sampleSeq) 当唯一键会把新实例的第一条样本
// 误判成旧实例同序号那条的重复），以及 ack 三态语义必须从第一天起说真话（accepted 真的
// 意味着存下了；duplicate 真的是内容相同的重发；rejected 真的是内容冲突，不后写覆盖）。

import { describe, expect, test } from 'vitest'
import { TelemetrySampleStore } from '../telemetry-sample-store.ts'
import { telemetrySample } from '../../../schema/telemetry.ts'
import type { TelemetrySample } from '../../../schema/telemetry.ts'

function sample(overrides: Partial<TelemetrySample> = {}): TelemetrySample {
  return {
    instanceId: 'host-cpu',
    definitionId: 'cpu.busy_ratio',
    definitionRevision: 1,
    collectorEpoch: 'epoch-a',
    sampleSeq: 1,
    ageMs: 100,
    windowMs: 10_000,
    aggregation: 'delta-ratio',
    scope: 'execution-host',
    status: 'ok',
    value: 0.5,
    ...overrides,
  }
}

const OBS_OK = { status: 'ok' as const, value: 0.5 }

describe('TelemetrySampleStore.ingest：三态 ack', () => {
  test('第一次见到的身份键 ⇒ accepted', () => {
    const store = new TelemetrySampleStore()
    const result = store.ingest('runner-1', sample(), OBS_OK, 1000)
    expect(result.outcome).toBe('accepted')
  })

  test('同一身份键、内容也相同的重发 ⇒ duplicate（可安全丢弃，不是数据丢失）', () => {
    const store = new TelemetrySampleStore()
    const s = sample()
    store.ingest('runner-1', s, OBS_OK, 1000)
    const second = store.ingest('runner-1', s, OBS_OK, 2000)
    expect(second.outcome).toBe('duplicate')
  })

  test('🔴 同一身份键、内容不同 ⇒ rejected（冲突，不后写覆盖——旧内容必须原样留着）', () => {
    const store = new TelemetrySampleStore()
    store.ingest('runner-1', sample({ status: 'ok', value: 0.5 }), OBS_OK, 1000)
    const conflict = store.ingest('runner-1', sample({ status: 'ok', value: 0.9 }), { status: 'ok', value: 0.9 }, 2000)
    expect(conflict.outcome).toBe('rejected')
    expect(conflict.reason).toBe('conflicting-content')
    // 反证：拒绝之后旧内容必须原样留着，不能被"最后到达者赢"覆盖。
    // 🔴 T5 复核③收窄之后，latestFor() 不再暴露原始 wire `sample`——读 `.observation`，
    // 不是 `.sample.value`（后者现在连类型都不存在，写错了会编译报错，不是运行时才发现）。
    expect(store.latestFor('runner-1', 'host-cpu')?.observation).toEqual(OBS_OK)
  })

  test('🔴 accepted 是真的存下了，不是空话——第二次相同请求必须查到 duplicate，不是又一次 accepted', () => {
    // 这条直接对应 ack 真话原则：accepted 语义是"存下了，不用重发"。如果 ingest 是一个
    // 只回状态不真的存的桩，这条用例会看到两次 accepted，而不是 accepted+duplicate。
    const store = new TelemetrySampleStore()
    const s = sample()
    const first = store.ingest('runner-1', s, OBS_OK, 1000)
    const second = store.ingest('runner-1', s, OBS_OK, 1000)
    expect([first.outcome, second.outcome]).toEqual(['accepted', 'duplicate'])
    expect(store.size()).toBe(1)
  })
})

describe('🔴 去重键必须容忍「不同 collectorEpoch + 相同 sampleSeq」（A⑤ 核心不变量）', () => {
  test('同一 instanceId、相同 sampleSeq、不同 collectorEpoch ⇒ 两条都是 accepted，不是 accepted+duplicate', () => {
    // 场景：采集器实例重建（进程内 task 重启 / 计划变更），新实例的 sampleSeq 从 1 重新开始
    // ——这是合法形态，不是重复。如果去重键只用 (instanceId, sampleSeq)（漏了
    // collectorEpoch），第二条会被误判成第一条的重复而丢弃，而它其实是一份全新的、独立的
    // 观测数据。
    const store = new TelemetrySampleStore()
    const first = store.ingest('runner-1', sample({ collectorEpoch: 'epoch-a', sampleSeq: 1 }), OBS_OK, 1000)
    const second = store.ingest('runner-1', sample({ collectorEpoch: 'epoch-b', sampleSeq: 1 }), OBS_OK, 2000)
    expect(first.outcome).toBe('accepted')
    expect(second.outcome, '不同 collectorEpoch 下相同 sampleSeq 是合法的新实例首条样本，不该被判成重复').toBe('accepted')
    expect(store.size()).toBe(2)
  })

  test('同一 runnerId 下不同 instanceId 之间不互相冲突', () => {
    const store = new TelemetrySampleStore()
    const cpu = store.ingest('runner-1', sample({ instanceId: 'host-cpu' }), OBS_OK, 1000)
    const mem = store.ingest(
      'runner-1',
      sample({ instanceId: 'host-mem', definitionId: 'memory.available_ratio' }),
      OBS_OK,
      1000,
    )
    expect(cpu.outcome).toBe('accepted')
    expect(mem.outcome).toBe('accepted')
    expect(store.size()).toBe(2)
  })

  test('不同 runnerId 之间不互相冲突（哪怕其它字段完全相同）', () => {
    const store = new TelemetrySampleStore()
    const a = store.ingest('runner-1', sample(), OBS_OK, 1000)
    const b = store.ingest('runner-2', sample(), OBS_OK, 1000)
    expect(a.outcome).toBe('accepted')
    expect(b.outcome, '不同 runner 上报相同身份键的样本是完全独立的两台机器，不该冲突').toBe('accepted')
  })
})

// ─────────────────────────────────────────────
// T5 复核④：`sameContent()`（telemetry-sample-store.ts）用 `JSON.stringify(a) === JSON.stringify(b)`
// 判断"内容是否相同"，隐含一个假设——两次 `telemetrySample.parse()`（哪怕喂进去的原始
// JSON 属性顺序不同）会产出**同样属性顺序**的解析结果，`JSON.stringify` 才能只比对内容、
// 不受"重发时字段顺序碰巧不一样"影响而误判。reviewer 认为这个假设合理但未验证过。
// 🔴 team-lead 明确要求：这里只**验证假设本身**，不改 `sameContent` 的实现——它今天的
// 失败方向是安全的（假设一旦不成立，最坏情况是把 duplicate 误判成 rejected，触发一次
// 明确的冲突信号，而不是静默丢数据或静默接受错误内容），改实现不在这次收口范围内。
// ─────────────────────────────────────────────
describe('T5 复核④：sameContent 依赖的假设——JSON.stringify(parse(x)) 的属性顺序稳定', () => {
  test('两次 telemetrySample.parse() 喂进去的原始属性顺序不同，输出的 JSON.stringify 仍然相等', () => {
    const base = sample()
    // 正着写一遍。
    const forward = {
      instanceId: base.instanceId,
      definitionId: base.definitionId,
      definitionRevision: base.definitionRevision,
      collectorEpoch: base.collectorEpoch,
      sampleSeq: base.sampleSeq,
      ageMs: base.ageMs,
      windowMs: base.windowMs,
      aggregation: base.aggregation,
      scope: base.scope,
      status: base.status,
      value: base.value,
    }
    // 反着写一遍——同样的键值对，插入顺序完全颠倒。这才是在测"parse 输出的顺序"，
    // 不是"我抄了两份一模一样的字面量"（那样测不出任何东西——两份字面量本来就同序）。
    const backward = {
      value: base.value,
      status: base.status,
      scope: base.scope,
      aggregation: base.aggregation,
      windowMs: base.windowMs,
      ageMs: base.ageMs,
      sampleSeq: base.sampleSeq,
      collectorEpoch: base.collectorEpoch,
      definitionRevision: base.definitionRevision,
      definitionId: base.definitionId,
      instanceId: base.instanceId,
    }
    const parsedForward = telemetrySample.parse(forward)
    const parsedBackward = telemetrySample.parse(backward)
    expect(
      JSON.stringify(parsedForward),
      'sameContent() 的假设不成立：同样内容、不同输入属性顺序，parse 之后 JSON.stringify 结果不同',
    ).toBe(JSON.stringify(parsedBackward))
  })

  test('反证：真的内容不同时，JSON.stringify 必须能分辨出来（否则上一条测试是自欺——两边永远相等）', () => {
    const a = telemetrySample.parse(sample({ value: 0.5 }))
    const b = telemetrySample.parse(sample({ value: 0.9 }))
    expect(JSON.stringify(a)).not.toBe(JSON.stringify(b))
  })
})

describe('latestFor：供未来消费方使用', () => {
  test('返回某个 runner 某个 instance 最近一次被接受的样本（receivedAt 随最新一条更新）', () => {
    const store = new TelemetrySampleStore()
    expect(store.latestFor('runner-1', 'host-cpu')).toBeUndefined()
    store.ingest('runner-1', sample({ sampleSeq: 1 }), OBS_OK, 1000)
    store.ingest('runner-1', sample({ sampleSeq: 2 }), OBS_OK, 2000)
    // 🔴 T5 复核③收窄之后，latestFor() 不暴露原始 wire `sample.sampleSeq`——用 receivedAt
    // 证明"最近一次"确实指向第二条 ingest，而不是第一条。
    expect(store.latestFor('runner-1', 'host-cpu')?.receivedAt).toBe(2000)
  })

  test('🔴 T5 复核③：对外形态结构性不含 sample——不是"文档说了不要读"，是这个键根本不存在', () => {
    // 这条不是类型层面的断言（TS 编译期已经会因为 `.sample` 不在 StoredTelemetrySample 上
    // 而报错），是运行时防线：万一将来有人把 toPublic() 改成 `{ ...internal }` 之类的实现，
    // 这里会当场报错，而不是安静地把 sample 递出去。
    const store = new TelemetrySampleStore()
    store.ingest('runner-1', sample(), OBS_OK, 1000)
    const stored = store.latestFor('runner-1', 'host-cpu') as unknown as Record<string, unknown>
    expect(Object.hasOwn(stored, 'sample'), 'latestFor() 的返回值不应该有 sample 这个键').toBe(false)
    expect(Object.keys(stored).sort()).toEqual(['observation', 'receivedAt', 'runnerId'])
  })
})

// ─────────────────────────────────────────────
// T5 复核 E（主修，team-lead 2026-09-10 裁决）：dedupKey/latestKey 从"分隔符拼接"换成
// "单射编码"（JSON.stringify 数组）。team-lead 已经做过一轮穷举验证（324 个 schema-合法
// tuple、52326 对比较，碰撞数 = 0）——这里不重复那轮穷举，只钉住**编码方式本身**的性质：
// 直接绕过 wire 校验（不经过 telemetrySample.parse()，直接构造 TelemetrySample 对象喂给
// ingest()），还原当初"分隔符方案"下真实会碰撞的那组构造输入，证明单射编码不依赖字段
// 字符集限制就能天然分辨它们——这样测出来的性质，不会因为将来字符集限制被放宽/挪走而失效。
// ─────────────────────────────────────────────
describe('T5 复核 E：dedupKey/latestKey 单射编码——不依赖字段字符集限制的碰撞抵抗力', () => {
  test('还原分隔符方案曾经会碰撞的构造输入：(instanceId="a", definitionId="\\0b") vs (instanceId="a\\0", definitionId="b")——单射编码下两者是不同的身份键', () => {
    // 🔴 关键点：这里直接调 ingest()，不经过 telemetrySample.parse()——即使
    // schema/telemetry.ts 的控制字符校验以后被放宽或移除，这条测试验证的性质依然成立，
    // 因为它测的是 dedupKey 这个编码函数本身的数学性质，不是 wire 校验有没有拦住畸形输入。
    const store = new TelemetrySampleStore()
    const NUL = String.fromCharCode(0x00)
    const a = sample({ instanceId: 'a', definitionId: `${NUL}b` })
    const b = sample({ instanceId: `a${NUL}`, definitionId: 'b' })
    const first = store.ingest('runner-1', a, OBS_OK, 1000)
    const second = store.ingest('runner-1', b, OBS_OK, 2000)
    // 分隔符方案下两者会拼出同一个 dedupKey ⇒ second 会被误判成 duplicate 或 rejected；
    // 单射编码下它们是两个不同的身份键 ⇒ 两条都是 accepted，size() = 2。
    expect(first.outcome).toBe('accepted')
    expect(second.outcome, '单射编码下这两条应该是两个独立的身份键，不应该被判成 duplicate/rejected').toBe('accepted')
    expect(store.size()).toBe(2)
  })

  test('反证：真的相同的两条（连 collectorEpoch/sampleSeq 都一样）仍然正确判定为 duplicate——单射编码没有过度区分', () => {
    const store = new TelemetrySampleStore()
    const s = sample()
    const first = store.ingest('runner-1', s, OBS_OK, 1000)
    const second = store.ingest('runner-1', s, OBS_OK, 2000)
    expect(first.outcome).toBe('accepted')
    expect(second.outcome).toBe('duplicate')
  })

  test('引号与反斜杠本身不会伪造出 JSON 数组的元素边界（JSON 编码自己的对应攻击）', () => {
    // team-lead 实测过的第二类构造：用引号/反斜杠尝试伪造 JSON 语法边界。
    const store = new TelemetrySampleStore()
    const a = sample({ instanceId: 'a"]["', definitionId: 'x' })
    const b = sample({ instanceId: 'a', definitionId: '"]["x' })
    const first = store.ingest('runner-1', a, OBS_OK, 1000)
    const second = store.ingest('runner-1', b, OBS_OK, 2000)
    expect(first.outcome).toBe('accepted')
    expect(second.outcome).toBe('accepted')
    expect(store.size()).toBe(2)
  })

  test('latestKey 同样是单射编码，不会把两个不同 (runnerId, instanceId) 组合混同', () => {
    const store = new TelemetrySampleStore()
    const NUL = String.fromCharCode(0x00)
    store.ingest('a', sample({ instanceId: `${NUL}b`, definitionId: 'd1' }), OBS_OK, 1000)
    store.ingest(`a${NUL}`, sample({ instanceId: 'b', definitionId: 'd2' }), OBS_OK, 2000)
    expect(store.latestFor('a', `${NUL}b`)?.receivedAt).toBe(1000)
    expect(store.latestFor(`a${NUL}`, 'b')?.receivedAt).toBe(2000)
  })
})
