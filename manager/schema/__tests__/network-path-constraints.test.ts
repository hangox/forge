// manager/schema/__tests__/network-path-constraints.test.ts
//
// docs/design/20 §4.5 表格（e644646）的**精确上限与交叉不变量**——这些是复核返修④/⑧ 的核心：
// 复核实际跑了 safeParse，发现「100k 字符 kind / localIp=not-an-ip / rttMs=-5 / 两条 selected /
// history.path.selected=false」全部 success=true，会自信落库、自信显示、单行吃掉 5MiB body 上限。
// 本文件每条都是「坏数据必须被拒」+ 对应「边界内的好数据必须被收」的双向断言，防止把校验
// 收紧成「什么都拒」（§㊸：一个总是拒绝的笨实现通不过好数据那条）。
//
// ⑨（复核第二轮）：selectedHistory 是**纯切换事件日志**，不含「初始选中」条目——subscribe() 与
// paths() 非原子，快照读到的 selected 不可证明为初始，掺进 history 会拼出 C→B→C 假历史。因此
// 完整时 selectedChangeCount == history.length（不是 length-1）。

import { describe, expect, test } from 'vitest'
import { pullNetworkPathSample, pullNetworkPathSummary } from '../common.ts'
import type { PullNetworkPathSample, PullNetworkPathSummary } from '../common.ts'

function sample(overrides: Partial<PullNetworkPathSample> = {}): PullNetworkPathSample {
  return {
    kind: 'ip',
    localIp: '192.168.183.243',
    remoteIp: '192.168.183.46',
    relayUrl: null,
    interfaceName: 'zt7nnjodol',
    selected: false,
    rttMs: 57,
    ...overrides,
  }
}

// history 的 path.selected 在协议里是 literal true，但拒绝用例要故意塞 false/boolean 的坏数据，
// 所以 overrides 的 selectedHistory 放宽成接受普通 PullNetworkPathSample（selected: boolean）。
type SummaryInput = Partial<Omit<PullNetworkPathSummary, 'selectedHistory'>> & {
  selectedHistory?: Array<{ observedAtMs: number; path: PullNetworkPathSample }>
}

/** 合法摘要基线：一条 selected 候选、无切换历史（⑨）。 */
function summary(overrides: SummaryInput = {}): PullNetworkPathSummary {
  const base = {
    transportKind: 'iroh',
    finalPaths: [sample({ selected: true })],
    selectedHistory: [],
    selectedChangeCount: 0,
    missedEventCount: 0,
    truncated: false,
  }
  return { ...base, ...overrides } as PullNetworkPathSummary
}

/** 构造恰好 n 字符长的合法 relay URL（host 固定，padding 打 path 上）。 */
function relayUrlOfLength(n: number): string {
  const prefix = 'https://r.example.com/'
  return prefix + 'a'.repeat(n - prefix.length)
}

describe('网络路径样本：精确上限', () => {
  test('kind 超过 32 字符被拒；32 字符内被收', () => {
    expect(pullNetworkPathSample.safeParse(sample({ kind: 'x'.repeat(33) })).success).toBe(false)
    expect(pullNetworkPathSample.safeParse(sample({ kind: 'x'.repeat(32) })).success).toBe(true)
  })

  test('localIp 非 IP 被拒；合法 IPv4/IPv6 被收', () => {
    expect(pullNetworkPathSample.safeParse(sample({ localIp: 'not-an-ip' })).success).toBe(false)
    expect(pullNetworkPathSample.safeParse(sample({ localIp: '192.168.1.5' })).success).toBe(true)
    expect(pullNetworkPathSample.safeParse(sample({ localIp: '2001:db8::1' })).success).toBe(true)
  })

  test('relayUrl 非 URL 被拒；合法 URL 被收', () => {
    expect(pullNetworkPathSample.safeParse(sample({ kind: 'relay', relayUrl: 'not-a-url', localIp: null, remoteIp: null, interfaceName: null })).success).toBe(false)
    expect(pullNetworkPathSample.safeParse(sample({ kind: 'relay', relayUrl: 'https://relay.example.com', localIp: null, remoteIp: null, interfaceName: null })).success).toBe(true)
  })

  test('relayUrl 2048 边界：2048 收、2049 拒（⑧ 双向边界）', () => {
    const ok = sample({ kind: 'relay', relayUrl: relayUrlOfLength(2048), localIp: null, remoteIp: null, interfaceName: null })
    expect(pullNetworkPathSample.safeParse(ok).success).toBe(true)
    const over = sample({ kind: 'relay', relayUrl: relayUrlOfLength(2049), localIp: null, remoteIp: null, interfaceName: null })
    expect(pullNetworkPathSample.safeParse(over).success).toBe(false)
  })

  test('interfaceName 边界：256 收、257 拒、空串拒（⑧ 双向边界）', () => {
    expect(pullNetworkPathSample.safeParse(sample({ interfaceName: 'i'.repeat(256) })).success).toBe(true)
    expect(pullNetworkPathSample.safeParse(sample({ interfaceName: 'i'.repeat(257) })).success).toBe(false)
    expect(pullNetworkPathSample.safeParse(sample({ interfaceName: '' })).success).toBe(false)
  })

  test('rttMs 边界：3_600_000 收；负数/非整数/超 1 小时拒（⑧ 双向边界）', () => {
    expect(pullNetworkPathSample.safeParse(sample({ rttMs: 3_600_000 })).success).toBe(true)
    expect(pullNetworkPathSample.safeParse(sample({ rttMs: -5 })).success).toBe(false)
    expect(pullNetworkPathSample.safeParse(sample({ rttMs: 3_600_001 })).success).toBe(false)
    expect(pullNetworkPathSample.safeParse(sample({ rttMs: 1.5 })).success).toBe(false)
  })
})

describe('网络路径样本：kind 专属字段交叉不变量', () => {
  test('kind=ip 缺 remoteIp 被拒；relayUrl 非 null 被拒', () => {
    expect(pullNetworkPathSample.safeParse(sample({ kind: 'ip', remoteIp: null })).success).toBe(false)
    expect(pullNetworkPathSample.safeParse(sample({ kind: 'ip', relayUrl: 'https://x.example' })).success).toBe(false)
  })

  test('kind=relay 缺 relayUrl 被拒；带 IP/接口被拒', () => {
    expect(pullNetworkPathSample.safeParse(sample({ kind: 'relay', relayUrl: null, localIp: null, remoteIp: null, interfaceName: null })).success).toBe(false)
    expect(pullNetworkPathSample.safeParse(sample({ kind: 'relay', relayUrl: 'https://x.example', localIp: '192.168.1.5', remoteIp: null, interfaceName: null })).success).toBe(false)
  })

  test('未知 kind 只做通用校验，不强套 ip/relay 专属字段', () => {
    // 未知 kind 的 localIp/remoteIp/relayUrl 都可以是 null，不做 ip/relay 的必填校验。
    expect(pullNetworkPathSample.safeParse(sample({ kind: 'future-transport', localIp: null, remoteIp: null })).success).toBe(true)
  })
})

describe('网络路径摘要：交叉不变量', () => {
  test('transportKind 超过 32 被拒；32 内被收', () => {
    expect(pullNetworkPathSummary.safeParse(summary({ transportKind: 'x'.repeat(33) })).success).toBe(false)
    expect(pullNetworkPathSummary.safeParse(summary({ transportKind: 'x'.repeat(32) })).success).toBe(true)
  })

  test('finalPaths 两条 selected 被拒；一条/零条被收', () => {
    const two = summary({ finalPaths: [sample({ selected: true }), sample({ selected: true, remoteIp: '10.0.0.1' })] })
    expect(pullNetworkPathSummary.safeParse(two).success).toBe(false)
    const zero = summary({ finalPaths: [sample({ selected: false })] })
    expect(pullNetworkPathSummary.safeParse(zero).success).toBe(true)
  })

  test('finalPaths 路径身份重复被拒', () => {
    const dup = summary({ finalPaths: [sample({ selected: false }), sample({ selected: false })] })
    expect(pullNetworkPathSummary.safeParse(dup).success).toBe(false)
  })

  test('finalPaths 16 收、17 拒（⑧ 数组双向边界）', () => {
    const paths = Array.from({ length: 16 }, (_, i) => sample({ remoteIp: `10.0.0.${i}`, selected: false }))
    expect(pullNetworkPathSummary.safeParse(summary({ finalPaths: paths })).success).toBe(true)
    const seventeen = [...paths, sample({ remoteIp: '10.0.0.99', selected: false })]
    expect(pullNetworkPathSummary.safeParse(summary({ finalPaths: seventeen })).success).toBe(false)
  })

  test('history.path.selected=false 被拒（必须是 literal true）', () => {
    const bad = summary({ selectedHistory: [{ observedAtMs: 0, path: sample({ selected: false }) }], selectedChangeCount: 1 })
    expect(pullNetworkPathSummary.safeParse(bad).success).toBe(false)
  })

  test('history observedAtMs 单调不降被拒；相邻身份重复被拒', () => {
    const zt = sample({ selected: true, remoteIp: '192.168.183.46' })
    const ts = sample({ selected: true, localIp: '100.96.64.57', remoteIp: '10.211.219.45', interfaceName: 'tailscale0' })
    const nonMono = summary({ selectedHistory: [{ observedAtMs: 10, path: ts }, { observedAtMs: 5, path: zt }], selectedChangeCount: 2 })
    expect(pullNetworkPathSummary.safeParse(nonMono).success).toBe(false)
    const dupAdj = summary({ selectedHistory: [{ observedAtMs: 0, path: ts }, { observedAtMs: 10, path: ts }], selectedChangeCount: 2 })
    expect(pullNetworkPathSummary.safeParse(dupAdj).success).toBe(false)
  })

  test('observedAtMs 上下界：0 与 86_400_000 收、86_400_001 拒（⑧）', () => {
    const ev = (t: number) => summary({ selectedHistory: [{ observedAtMs: t, path: sample({ selected: true }) }], selectedChangeCount: 1 })
    expect(pullNetworkPathSummary.safeParse(ev(0)).success).toBe(true)
    expect(pullNetworkPathSummary.safeParse(ev(86_400_000)).success).toBe(true)
    expect(pullNetworkPathSummary.safeParse(ev(86_400_001)).success).toBe(false)
  })

  test('selectedHistory 16 收、17 拒（⑧ 数组双向边界）', () => {
    const evs = (n: number) => Array.from({ length: n }, (_, i) => ({ observedAtMs: i * 100, path: sample({ selected: true, remoteIp: `10.1.0.${i}` }) }))
    expect(pullNetworkPathSummary.safeParse(summary({ selectedHistory: evs(16), selectedChangeCount: 16 })).success).toBe(true)
    expect(pullNetworkPathSummary.safeParse(summary({ selectedHistory: evs(17), selectedChangeCount: 17 })).success).toBe(false)
  })

  test('未截断且无丢帧时 selectedChangeCount 必须等于 history.length（⑨）', () => {
    const zt = sample({ selected: true, remoteIp: '192.168.183.46' })
    const ts = sample({ selected: true, localIp: '100.96.64.57', remoteIp: '10.211.219.45', interfaceName: 'tailscale0' })
    // 两次切换（初始未知 → ZT → TS）：history 是纯切换日志，count == length == 2。
    const two = summary({ selectedHistory: [{ observedAtMs: 1200, path: zt }, { observedAtMs: 3400, path: ts }], selectedChangeCount: 2 })
    expect(pullNetworkPathSummary.safeParse(two).success).toBe(true)
    // 少报一次切换：count(1) != history.length(2) → 拒。
    const off = summary({ selectedHistory: [{ observedAtMs: 1200, path: zt }, { observedAtMs: 3400, path: ts }], selectedChangeCount: 1 })
    expect(pullNetworkPathSummary.safeParse(off).success).toBe(false)
  })

  test('丢帧/截断时只断言下界：count >= history.length 收、< 拒（⑧ 坏方向）', () => {
    const ts = sample({ selected: true, localIp: '100.96.64.57', remoteIp: '10.211.219.45', interfaceName: 'tailscale0' })
    // missed>0：history 只有 1 条切换，但真实切过 5 次，count 可以大于 history.length。
    const ok = summary({ selectedHistory: [{ observedAtMs: 0, path: ts }], selectedChangeCount: 5, missedEventCount: 2 })
    expect(pullNetworkPathSummary.safeParse(ok).success).toBe(true)
    // 坏方向：missed>0 但 count < history.length → 拒（下界仍承重，漏报切换必须响）。
    const bad = summary({
      selectedHistory: [{ observedAtMs: 0, path: ts }, { observedAtMs: 1200, path: sample({ selected: true, remoteIp: '10.9.9.9' }) }],
      selectedChangeCount: 1,
      missedEventCount: 2,
    })
    expect(pullNetworkPathSummary.safeParse(bad).success).toBe(false)
  })

  test('selectedChangeCount / missedEventCount 上限 1_000_000（⑧）', () => {
    // count 上限：用 missed>0 走「只断言下界」分支，否则 count 必须 == history.length 会先拦。
    expect(pullNetworkPathSummary.safeParse(summary({ selectedHistory: [], selectedChangeCount: 1_000_000, missedEventCount: 1 })).success).toBe(true)
    expect(pullNetworkPathSummary.safeParse(summary({ selectedHistory: [], selectedChangeCount: 1_000_001, missedEventCount: 1 })).success).toBe(false)
    expect(pullNetworkPathSummary.safeParse(summary({ selectedHistory: [], missedEventCount: 1_000_000 })).success).toBe(true)
    expect(pullNetworkPathSummary.safeParse(summary({ selectedHistory: [], missedEventCount: 1_000_001 })).success).toBe(false)
  })

  test('transportKind=http 时 finalPaths/history 必须空、count 必须 0、truncated 必须 false', () => {
    const http = summary({ transportKind: 'http', finalPaths: [], selectedHistory: [], selectedChangeCount: 0, missedEventCount: 0, truncated: false })
    expect(pullNetworkPathSummary.safeParse(http).success).toBe(true)
    expect(pullNetworkPathSummary.safeParse(summary({ transportKind: 'http' })).success).toBe(false)
    expect(pullNetworkPathSummary.safeParse({ ...http, selectedChangeCount: 1 }).success).toBe(false)
    expect(pullNetworkPathSummary.safeParse({ ...http, truncated: true }).success).toBe(false)
  })
})
