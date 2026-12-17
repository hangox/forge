import { describe, expect, it } from 'vitest'
import { translateRequired } from '@/i18n'
import {
  diagnosisViewFromEnvelope,
  networkCopyLines,
  parseDiagnosisEnvelope,
  requestFailedView,
  unrecognizedView,
  type DiagnosisEnvelope,
  type DiagnosisView,
} from './network-check'

/**
 * 「检查网络连通性」的展示分类（T6，2026-09-15）。
 *
 * 【这份测试要钉住什么】
 * ① **八档互不相同**——尤其是"本平台不支持"与"没能完成"这两档，它们的下一步动作完全相反
 *    （换台机器 / 看原因），混成一档就等于把一个可修的问题说成"这里没有这个功能"。
 * ② **结构化而非正则**——目标清单来自 `diagnosis.failed_relays`，**不从结论文本里抠**。
 *    这条与 `manager/web` 那侧（T5）恰好相反：那边只有一段历史文本可用。这里钉一条正对照：
 *    结论文本里**一个方括号都没有**时，目标清单照样出得来。
 * ③ **认不出来时照原样显示，绝不返回空**——"形状对不上"在界面上变成空白，而空白与
 *    "什么都没发生"同形（§㉟）。
 * ④ 复制文本里那一串定位信息（job / 工程目录 / 目标）：少一项，帮忙的同事就得回来问一轮。
 */

const CONCLUSION_TEXT = 'LNP 自诊断：全部 2 个 relay 目标启动时 TCP 连接均被内核以 EHOSTUNREACH 拒绝，强烈疑似 macOS 本地网络隐私策略未授权。'
/** 非 macOS 那一档的原文（`render_diagnosis` 的 Unsupported 分支）。 */
const UNSUPPORTED_TEXT = '本平台不支持这项诊断：macOS 本地网络隐私策略（LNP）是 macOS 专有机制——这是「没有可观测的数据」，不是「探测过了、结论是没问题」。'
/** 取参/探测没跑成那一档的原文（`render_diagnosis` 的 Failed 分支）。 */
const FAILED_TEXT = '连通性自诊断未能完成：读取 /tmp/x/.forge/config.toml 失败（这不构成任何连通性结论）'

/** 一份真实形态的信封（字段名与 Rust 侧 `DiagnosisReport::to_json` 逐字一致）。 */
function envelope(over: Partial<DiagnosisEnvelope> = {}): DiagnosisEnvelope {
  return {
    status: 'ok',
    message: CONCLUSION_TEXT,
    diagnosis: { kind: 'SuspectedLnp', failed_relays: ['http://10.217.44.137:3340/'] },
    ...over,
  }
}

/** 英语界面下的 `t`（顺带验证每个 key 都登记过——未登记会当场抛，见 `i18n.test.tsx`）。 */
const tEn = (key: Parameters<typeof translateRequired>[0]) => translateRequired(key, 'en-US')
const tZh = (key: Parameters<typeof translateRequired>[0]) => translateRequired(key, 'zh-CN')

describe('parseDiagnosisEnvelope —— 认不出来就返回 null（不猜、不吞）', () => {
  it('三个状态分别解析出来，且 `ok` 必须带结构化结论', () => {
    expect(parseDiagnosisEnvelope(envelope())?.status).toBe('ok')
    expect(parseDiagnosisEnvelope({ status: 'unsupported', message: 'x', diagnosis: null })?.status).toBe('unsupported')
    expect(parseDiagnosisEnvelope({ status: 'failed', message: 'x', diagnosis: null })?.status).toBe('failed')
  })

  it('🔴 形状对不上的一律 null —— 逐条列出（每一条都对应一种"会被误读成结论"的形态）', () => {
    const cases: Array<[string, unknown]> = [
      ['空体', null],
      ['不是对象', 'LNP 自诊断：全部可达'],
      ['数组', []],
      ['status 不认识（将来加了第四态）', { status: 'partial', message: 'x', diagnosis: null }],
      ['message 缺失', { status: 'failed', diagnosis: null }],
      ['message 是空串', { status: 'failed', message: '   ', diagnosis: null }],
      ['message 不是字符串', { status: 'failed', message: { text: 'x' }, diagnosis: null }],
      // ok 却没有结论：界面会显示成"有结论"，而它没有任何内容。
      ['ok 但 diagnosis 为 null', { status: 'ok', message: 'x', diagnosis: null }],
      ['ok 但 kind 不认识', { status: 'ok', message: 'x', diagnosis: { kind: 'NewKind' } }],
      // 反向：没跑成却带了一个结论 —— 那会把一次失败的探测显示成一条结论。
      ['unsupported 却带了 diagnosis', { status: 'unsupported', message: 'x', diagnosis: { kind: 'AllReachable' } }],
      ['failed 却带了 diagnosis', { status: 'failed', message: 'x', diagnosis: { kind: 'AllReachable' } }],
    ]
    for (const [why, input] of cases) {
      expect(parseDiagnosisEnvelope(input), why).toBeNull()
    }
  })

  it('`diagnosis` 缺失（而不是显式 null）时按 null 处理 —— 少写一个键不该让整条响应作废', () => {
    const parsed = parseDiagnosisEnvelope({ status: 'unsupported', message: 'x' })
    expect(parsed?.diagnosis).toBeNull()
  })
})

describe('diagnosisViewFromEnvelope —— 四态 + 四档"都不是结论"', () => {
  const views: Array<[string, DiagnosisView]> = [
    ['全部可达', diagnosisViewFromEnvelope(envelope({ diagnosis: { kind: 'AllReachable' } }))],
    [
      '部分失败',
      diagnosisViewFromEnvelope(envelope({ diagnosis: { kind: 'PartialFailure', failed_relays: ['a'], total_relays: 3 } })),
    ],
    [
      '真实网络故障',
      diagnosisViewFromEnvelope(envelope({ diagnosis: { kind: 'RealNetworkIssue', failed_relays: ['a'], public_target_label: 'mgr' } })),
    ],
    ['疑似 LNP', diagnosisViewFromEnvelope(envelope())],
    ['不适用', diagnosisViewFromEnvelope({ status: 'unsupported', message: UNSUPPORTED_TEXT, diagnosis: null })],
    ['没跑成', diagnosisViewFromEnvelope({ status: 'failed', message: FAILED_TEXT, diagnosis: null })],
    ['请求失败', requestFailedView('请求被拒绝（HTTP 403）')],
    ['认不出来', unrecognizedView({ what: 'ever' })],
  ]

  it('🔴 八档的 kind 与标签都互不相同（集合大小断言，比手写 28 对不容易漏）', () => {
    expect(new Set(views.map(([, v]) => v.kind)).size).toBe(8)
    expect(new Set(views.map(([, v]) => v.label)).size).toBe(8)
  })

  it('🔴 「本平台不支持」与「没能完成」必须分得开——它们下一步动作相反', () => {
    const unsupported = diagnosisViewFromEnvelope({ status: 'unsupported', message: UNSUPPORTED_TEXT, diagnosis: null })
    const failed = diagnosisViewFromEnvelope({ status: 'failed', message: FAILED_TEXT, diagnosis: null })
    expect(unsupported.kind).not.toBe(failed.kind)
    expect(unsupported.label).not.toBe(failed.label)
    // 「不适用」不是坏消息（不该用告警色）；「没能完成」是"这次没测成"，用户要去看原因。
    expect(unsupported.tone).toBe('muted')
    expect(failed.tone).not.toBe('ok')
  })

  it('「全部可达」是唯一的 ok 基调——其余七档都不该读成"没问题"', () => {
    const ok = views.filter(([, v]) => v.tone === 'ok')
    expect(ok).toHaveLength(1)
    expect(ok[0][0]).toBe('全部可达')
  })

  it('原文永远是服务端/浏览器给的那句，一字不改地送出去（不做二次组织）', () => {
    // 前六档的原文都是喂进去的那句；后两档的原文是错误原因 / 原始体（各自另有单测）。
    const expected: Record<string, string> = {
      全部可达: CONCLUSION_TEXT,
      部分失败: CONCLUSION_TEXT,
      真实网络故障: CONCLUSION_TEXT,
      '疑似 LNP': CONCLUSION_TEXT,
      不适用: UNSUPPORTED_TEXT,
      没跑成: FAILED_TEXT,
    }
    for (const [why, view] of views) {
      const want = expected[why]
      if (want === undefined) continue
      expect(view.text, why).toBe(want)
    }
  })

  it('🔴 目标清单读的是结构化字段，不是从文本里正则抠的（与 manager/web 那侧的差别）', () => {
    // 正对照：结论文本里**一个方括号都没有**——纯文本抽取在这里必然拿出空数组。
    const text = 'LNP 自诊断：两个 relay 都连不上，疑似本地网络权限未开启。'
    const view = diagnosisViewFromEnvelope(
      envelope({ message: text, diagnosis: { kind: 'SuspectedLnp', failed_relays: ['http://a:1/', 'http://b:2/'] } }),
    )
    expect(view.text).toBe(text)
    expect(view.targets).toEqual(['http://a:1/', 'http://b:2/'])
  })

  it('没有失败目标时 targets 是空数组（"全部可达"与"没跑成"都不该编一个目标出来）', () => {
    expect(diagnosisViewFromEnvelope(envelope({ diagnosis: { kind: 'AllReachable' } })).targets).toEqual([])
    expect(diagnosisViewFromEnvelope({ status: 'failed', message: 'x', diagnosis: null }).targets).toEqual([])
  })
})

describe('rawEnvelopeText —— 认不出来时照原样显示，绝不返回空', () => {
  it('有 message 就显示那句人话（比原始 JSON 可读），没有才退到 JSON', () => {
    expect(unrecognizedView({ status: 'partial', message: '一个新状态', diagnosis: null }).text).toBe('一个新状态')
    expect(unrecognizedView({ status: 'partial' }).text).toBe('{"status":"partial"}')
  })

  it('🔴 空/怪值也不返回空串 —— 空白与"什么都没发生"同形', () => {
    for (const input of [null, undefined, '', 0, [], { message: '  ' }]) {
      expect(unrecognizedView(input).text.length, JSON.stringify(input)).toBeGreaterThan(0)
    }
  })
})

describe('networkCopyLines —— 自检里「网络连通性」那一行的复制段落', () => {
  it('🔴 三个字段：状态标签 / 结论原文 / 目标清单（少一项，帮忙的同事就得回来问一轮）', () => {
    const text = networkCopyLines(diagnosisViewFromEnvelope(envelope()), tZh, 'zh-CN').join('\n')
    for (const must of [CONCLUSION_TEXT, 'http://10.217.44.137:3340/', '状态', '结论', '涉及目标']) {
      expect(text).toContain(must)
    }
    expect(text).toContain('疑似本地网络权限未开启') // 状态标签，第一眼能看出是哪一档
  })

  it('🔴 不带自己的抬头（它是自检整份文本里的一个【小节】，抬头由 selftest.ts 写一次）', () => {
    const text = networkCopyLines(diagnosisViewFromEnvelope(envelope()), tZh, 'zh-CN').join('\n')
    expect(text).not.toContain('[forge 本机网络自诊断]')
    expect(text).not.toContain('[forge')
  })

  it('没有目标时显式写「（无）」，不留空洞（空着与"抄漏了"分不开）', () => {
    const text = networkCopyLines(diagnosisViewFromEnvelope(envelope({ diagnosis: { kind: 'AllReachable' } })), tZh, 'zh-CN').join('\n')
    expect(text).toContain('（无）')
  })

  it('请求失败那一档也要把原因原文带出去（那正是要贴给同事的东西）', () => {
    const text = networkCopyLines(requestFailedView('请求被拒绝（HTTP 403）'), tZh, 'zh-CN').join('\n')
    expect(text).toContain('请求被拒绝（HTTP 403）')
  })

  it('英文界面给英文字段名，但结论原文不翻译（它是 Rust 侧产出的唯一一份措辞）', () => {
    const text = networkCopyLines(diagnosisViewFromEnvelope(envelope()), tEn, 'en-US').join('\n')
    expect(text).toContain('Conclusion')
    expect(text).toContain('Targets')
    expect(text).toContain(CONCLUSION_TEXT) // 原文照旧
    // 状态标签走的是 i18n（英文界面下不该漏出中文标签）
    expect(text).toContain('Local Network permission looks blocked')
    expect(text).not.toContain('疑似本地网络权限未开启')
  })
})

describe('与 i18n 的耦合点（机械守卫，别靠人转述）', () => {
  it('🔴 八个状态标签在两种语言下都登记过（未登记的 key 在英文界面会当场抛）', () => {
    const labels = [
      diagnosisViewFromEnvelope(envelope({ diagnosis: { kind: 'AllReachable' } })).label,
      diagnosisViewFromEnvelope(envelope({ diagnosis: { kind: 'PartialFailure', failed_relays: [], total_relays: 1 } })).label,
      diagnosisViewFromEnvelope(envelope({ diagnosis: { kind: 'RealNetworkIssue', failed_relays: [], public_target_label: 'm' } })).label,
      diagnosisViewFromEnvelope(envelope()).label,
      diagnosisViewFromEnvelope({ status: 'unsupported', message: 'x', diagnosis: null }).label,
      diagnosisViewFromEnvelope({ status: 'failed', message: 'x', diagnosis: null }).label,
      requestFailedView('x').label,
      unrecognizedView({}).label,
    ]
    expect(labels).toHaveLength(8)
    for (const label of labels) {
      expect(tZh(label).length, label).toBeGreaterThan(0)
      expect(tEn(label).length, label).toBeGreaterThan(0)
      // 英文界面下标签不能还是中文（那说明 translations 里漏了这一条，而 `translateRequired`
      // 只在"完全没登记"时才抛 —— 空字符串这种形态它抓不到）。
      expect(tEn(label), label).not.toBe(label)
    }
  })

  it('复制段落里用到的字段名在两种语言下也都登记过', () => {
    const text = networkCopyLines(diagnosisViewFromEnvelope(envelope()), tEn, 'en-US').join('\n')
    for (const must of ['Status', 'Conclusion', 'Targets']) {
      expect(text).toContain(must)
    }
  })
})
