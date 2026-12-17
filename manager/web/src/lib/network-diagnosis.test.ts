// manager/web/src/lib/network-diagnosis.test.ts —— 报告里那条诊断的展示分类（T5）
//
// 【这份测试要钉住什么】四态各自被分对，且**"旧版本报告"（absent）永远不与"有记录"混为一谈**
// ——那是这个功能最容易做错、也最难在真实环境里被发现的一档（生产上大多数历史报告都是旧包）。
// 另外钉住"不认识的文本不隐藏"这条兜底：字面量耦合失效时，宁可多显示一行，也不能吞掉结论。

import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { describe, expect, test } from 'vitest'
import {
  NETWORK_DIAGNOSIS_LABELS,
  NETWORK_DIAGNOSIS_PREFIXES,
  extractTargets,
  networkDiagnosisCopyText,
  networkDiagnosisExcerpt,
  networkDiagnosisView,
} from './network-diagnosis'

describe('networkDiagnosisView —— 四态分类', () => {
  test('🔴 没有字段（更早版本的 CLI）：absent，且 text 为 null（由页面自己写本地化的话）', () => {
    for (const raw of [null, undefined, '', '   ']) {
      const view = networkDiagnosisView(raw as string | null | undefined)
      expect(view.kind).toBe('absent')
      expect(view.text).toBeNull()
      expect(view.tone).toBe('muted')
    }
  })

  test('真实结论（客户端 render_diagnosis 的结论前缀）：conclusion', () => {
    for (const diagnosis of [
      'LNP 自诊断：全部 2 个 relay 目标启动时 TCP 连接均被内核以 EHOSTUNREACH 拒绝（[…］），且均确认是直连网段邻居…',
      'LNP 自诊断：relay 列表与公网对照目标启动时 TCP 探测全部可达。', // 全部可达也走这一个前缀
      'LNP 自诊断：1/3 个 relay 启动探测失败（[…]），原因不足以判定…不下结论。',
      'LNP 自诊断：relay 连不上（[…]），但公网对照目标（…）同样连不上——这是真实网络故障…',
    ]) {
      const view = networkDiagnosisView(diagnosis)
      expect(view.kind).toBe('conclusion')
      expect(view.text).toBe(diagnosis)
      expect(view.tone).toBe('info')
    }
  })

  test('"本次未能完成"：failed，且基调不同于 conclusion（页面要能看出这不是结论）', () => {
    const view = networkDiagnosisView('连通性自诊断未能完成：获取 network parameters 失败: …（这不构成任何连通性结论）')
    expect(view.kind).toBe('failed')
    expect(view.tone).toBe('warn')

    const conclusion = networkDiagnosisView('LNP 自诊断：relay 列表与公网对照目标启动时 TCP 探测全部可达。')
    expect(view.tone).not.toBe(conclusion.tone)
  })

  test('"本平台不支持"（非 macOS 客户端）：unsupported —— 不是失败，也不是结论', () => {
    const view = networkDiagnosisView('本平台不支持这项诊断：macOS 本地网络隐私策略（LNP）是 macOS 专有机制…')
    expect(view.kind).toBe('unsupported')
    expect(view.tone).toBe('muted')
  })

  test('🔴 不认识的文本：照原样显示，绝不隐藏（字面量耦合失效时的安全默认值）', () => {
    const unknown = '将来某个新版本的客户端换了措辞，说了一件我们已经不认识的结论'
    const view = networkDiagnosisView(unknown)
    expect(view.kind).toBe('unrecognized')
    expect(view.text).toBe(unknown)
    // 关键：文本必须活着送出去。分类失败 ≠ 内容丢弃。
    expect(view.text!.length).toBeGreaterThan(0)
  })

  test('四态互不相同（用集合大小断言，比手写六对 assert 不容易漏）', () => {
    const kinds = [
      networkDiagnosisView(null).kind,
      networkDiagnosisView('LNP 自诊断：x').kind,
      networkDiagnosisView('连通性自诊断未能完成：x').kind,
      networkDiagnosisView('本平台不支持这项诊断：x').kind,
      networkDiagnosisView('别的什么').kind,
    ]
    expect(new Set(kinds).size).toBe(5)
  })

  test('前后空白被裁掉后仍按前缀分类（服务端存的是原样文本，页面不假设它没有空白）', () => {
    const view = networkDiagnosisView('  LNP 自诊断：x\n')
    expect(view.kind).toBe('conclusion')
    expect(view.text).toBe('LNP 自诊断：x')
  })
})

// ── T5 交互补充（2026-09-14 用户拍板）：目标抽取 / 摘要 / 复制文本 / 五态标签 ──────────
//
// 【为什么这些要单测】它们全都**在猜一个字符串的内部结构**（客户端产出的文本），而猜错的后果
// 各不相同：抽目标错 ⇒ 少一个清单（可接受，原文仍在）；复制文本错 ⇒ 发出去的求助信息缺关键
// 定位信息（同事拿到也帮不上）；标签错 ⇒ 五态互相串（最坏，见文件头）。所以逐条钉。

describe('extractTargets —— 从结论文本里抽出目标清单', () => {
  test('抽得出：`{:?}` 打的 Vec<String> 正好是合法 JSON 数组', () => {
    const text =
      'LNP 自诊断：全部 2 个 relay 目标启动时 TCP 连接均被内核以 EHOSTUNREACH 拒绝（["http://10.217.44.137:3340/", "http://10.217.44.138:3340/"]），且均确认是直连网段邻居'
    expect(extractTargets(text)).toEqual(['http://10.217.44.137:3340/', 'http://10.217.44.138:3340/'])
  })

  test('抽不出就返回空数组，而不是抛错或塞占位值', () => {
    for (const text of [null, undefined, '', '没有任何方括号的文本', '[]']) {
      expect(extractTargets(text as string | null | undefined)).toEqual([])
    }
    // 方括号里不是合法 JSON（比如散文里写了 [注]）⇒ 空数组，不猜
    expect(extractTargets('参见 [注] 那一节')).toEqual([])
  })

  test('🔴 relay 是 IPv6 字面量时也抽得出（`http://[::1]:3340/` —— 方括号是嵌套的）', () => {
    // 用一对 `\[[^\]]*\]` 的正则取"第一段方括号"会取到 `[::1]`、JSON.parse 必然失败 ⇒ 白丢清单。
    const text =
      'LNP 自诊断：全部 1 个 relay 目标启动时 TCP 连接均被内核以 EHOSTUNREACH 拒绝（["http://[::1]:3340/", "http://10.0.0.1:3340/"]），且均确认是直连网段邻居'
    expect(extractTargets(text)).toEqual(['http://[::1]:3340/', 'http://10.0.0.1:3340/'])
    // 正对照：同一条文本里那对 IPv6 方括号本身不该被当成数组
    expect(extractTargets('目标 http://[::1]:3340/ 不可达')).toEqual([])
  })

  test('数组里混进非字符串元素时只保留字符串（类型不信任输入）', () => {
    expect(extractTargets('x（["a", 1, null, "b"]）y')).toEqual(['a', 'b'])
  })
})

describe('networkDiagnosisExcerpt —— 折叠行上的摘要', () => {
  test('短文本原样返回（不做无意义的截断），长文本截断并加省略号', () => {
    expect(networkDiagnosisExcerpt('短结论')).toBe('短结论')
    const long = 'x'.repeat(200)
    const excerpt = networkDiagnosisExcerpt(long, 140)
    expect(excerpt).toHaveLength(141) // 140 + 省略号
    expect(excerpt.endsWith('…')).toBe(true)
    expect(long.startsWith(excerpt.slice(0, 140))).toBe(true)
    expect(networkDiagnosisExcerpt(null)).toBe('')
  })
})

describe('networkDiagnosisCopyText —— 「复制」按钮写进剪贴板的内容', () => {
  const base = { reportId: 'rpt_abc', jobId: 'job_x1', hostname: 'qa-lnp-host', kind: 'conclusion' as const }

  test('🔴 贴进聊天工具就能求助：带 job / 主机 / 报告 id / 状态 / 结论 / 目标', () => {
    const text =
      'LNP 自诊断：全部 1 个 relay 目标启动时 TCP 连接均被内核以 EHOSTUNREACH 拒绝（["http://10.0.0.1:3340/"]），且均确认是直连网段邻居'
    const payload = networkDiagnosisCopyText({ ...base, text, locale: 'zh-CN' })
    for (const must of ['job_x1', 'qa-lnp-host', 'rpt_abc', '连通性自诊断结论', text, 'http://10.0.0.1:3340/']) {
      expect(payload).toContain(must)
    }
    expect(payload).toContain('状态：') // 第一眼能看出这是"有结论"还是"没跑成"
  })

  test('absent 那档也复制得出去，且明说"没有这个字段"（不能只说"结论：空"）', () => {
    const payload = networkDiagnosisCopyText({ ...base, kind: 'absent', text: null, locale: 'zh-CN' })
    expect(payload).toContain('无记录')
    // 复制出去的那段可以带上"常见原因"（页面那句刻意不断言成因，这里给求助对象更多线索）
    expect(payload).toContain('更早版本的 CLI')
    expect(payload).toContain('没能被读出来')
    expect(payload).toContain('（无）') // 目标清单空着也要说清楚是"没有"，不是漏打
  })

  test('没有 jobId / hostname 时给出"未关联/未知"，不编值也不留空洞', () => {
    const payload = networkDiagnosisCopyText({ ...base, jobId: null, hostname: null, text: 'LNP 自诊断：x', locale: 'zh-CN' })
    expect(payload).toContain('（未关联 job）')
    expect(payload).toContain('未知')
  })

  test('英文界面给英文信封（同一份数据，两种语言都能被钉住）', () => {
    const payload = networkDiagnosisCopyText({ ...base, text: 'LNP 自诊断：x', locale: 'en-US' })
    expect(payload).toContain('[forge client connectivity diagnosis]')
    expect(payload).toContain('state: ')
    expect(payload).toContain('job: job_x1')
    // 结论原文不翻译（它是客户端产出的字符串）
    expect(payload).toContain('LNP 自诊断：x')
  })
})

describe('NETWORK_DIAGNOSIS_LABELS —— 五态标签', () => {
  test('每一态两种语言都非空，且同语言下互不相同（串了就等于把两态说成一件事）', () => {
    const kinds = Object.keys(NETWORK_DIAGNOSIS_LABELS) as Array<keyof typeof NETWORK_DIAGNOSIS_LABELS>
    expect(kinds).toHaveLength(5)
    for (const kind of kinds) {
      expect(NETWORK_DIAGNOSIS_LABELS[kind].zh.length).toBeGreaterThan(0)
      expect(NETWORK_DIAGNOSIS_LABELS[kind].en.length).toBeGreaterThan(0)
    }
    expect(new Set(kinds.map((k) => NETWORK_DIAGNOSIS_LABELS[k].zh)).size).toBe(5)
    expect(new Set(kinds.map((k) => NETWORK_DIAGNOSIS_LABELS[k].en)).size).toBe(5)
  })
})

// ─────────────────────────────────────────────────────────────────────────────
// 🔴 机械守卫：分类用的三个前缀必须**逐字**仍在 Rust 源码里（reviewer 建议，2026-09-14 加）
//
// 【为什么需要它】分类是**字面量耦合**：客户端改了措辞，我们这边静静落到 `unrecognized`
// （显示得难看但不是错的——那是刻意的安全默认值），**而不会有任何东西主动告诉你"它们对不上了"**。
// 这类"谁说文案对齐"过去靠人转述/记忆，今天已经因此产生过一次错误转述（我照着几分钟前的
// 阅读记忆写下一句已经过期的话，还让别人据此给 qa 发了条错指令）。⇒ 把它变成一条跑在 CI 里的断言。
//
// 【为什么比"人核对"强】它读的是**真实值**（`NETWORK_DIAGNOSIS_PREFIXES`）与**真实源码文件**，
// 不是测试里重抄一遍的字面量——两边一起改错这种情形它也能发现（重抄的版本发现不了）。
//
// ⚠️ **边界**：三个前缀各自都是**一个固定字符串**，所以这里能用"子串存在"判定；而完整的
// 文案（如 `TEXT_CONCLUSION`）带插值/随环境变化的部分，只能对整句字面量做同样的检查
// （那条由 qa 那份 e2e 的常量承担，它此刻与 `network_diag.rs` 的 `AllReachable` 文案逐字一致）。
// ─────────────────────────────────────────────────────────────────────────────
describe('与 Rust 侧的耦合点（机械守卫，别靠人转述）', () => {
  // web/src/lib/ → 上四级 = 仓库根
  const repoRoot = fileURLToPath(new URL('../../../..', import.meta.url))
  const protoPath = `${repoRoot}/crates/forge-proto/src/network_diag.rs`
  const clientPath = `${repoRoot}/crates/forge-client/src/network/diagnostics.rs`

  test('🔴 三个分类前缀逐字仍在产出它们的 Rust 源码里', () => {
    const proto = readFileSync(protoPath, 'utf8')
    const client = readFileSync(clientPath, 'utf8')

    // **正对照**（先证明文件真的读到了）：没有这两条，"找不到前缀"与"读错了文件/文件为空"
    // 在输出上完全同形——那正是本仓库 §㊺ 那类探针失效。
    expect(proto.length).toBeGreaterThan(1000)
    expect(client.length).toBeGreaterThan(1000)
    expect(proto).toContain('fn format_diagnosis_message')
    expect(client).toContain('fn render_diagnosis')

    // 结论前缀由 `diagnose` 的四条分支共用（`network_diag.rs` 的 `format_diagnosis_message`），
    // 另外两条各自在自己的分支里（`diagnostics.rs::render_diagnosis`）。
    expect(proto).toContain(NETWORK_DIAGNOSIS_PREFIXES.conclusion)
    expect(client).toContain(NETWORK_DIAGNOSIS_PREFIXES.unsupported)
    expect(client).toContain(NETWORK_DIAGNOSIS_PREFIXES.failed)
  })

  test('前缀之间互不为前缀（否则分类顺序会把两档吃成一档）', () => {
    const values = Object.values(NETWORK_DIAGNOSIS_PREFIXES)
    for (const a of values) {
      for (const b of values) {
        if (a !== b) expect(a.startsWith(b)).toBe(false)
      }
    }
  })
})
