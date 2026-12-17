import { describe, expect, it } from 'vitest'
import { translateRequired } from '@/i18n'
import { diagnosisViewFromEnvelope, type DiagnosisEnvelope } from './network-check'
import { parseSelftestReport, ROW_LABELS, rowLabelText, selftestCopyText, type SelftestReport, type SelftestRow } from './selftest'

/**
 * 「本机自检」的展示层模型（T6，2026-09-15）。
 *
 * 【这份测试要钉住什么】
 * ① **`tone` 不是"严重程度"**——`muted`（本来就没有这一项，例如 `proxy 未实现`）与
 *    `warn`（需要看一眼）必须能被分辨。这一块做错的方向是单一的：**把"没做"渲染成"坏了"**，
 *    用户会去查一个不存在的问题。这里钉的是"这两档在模型层就不相等"，UI 那侧的渲染
 *    （灰点 vs 黄点）由 `DiagDrawer.test.tsx` 钉。
 * ② **未知 `key` 回退服务端给的 `label`**，不映射到最近的已知项——映射会把"多出来的一行"
 *    显示成另一行的名字。
 * ③ **值不翻译**（英文界面也一样）：它们是机器事实。
 * ④ 每个 `ROW_LABELS` 的值都是登记过的 i18n key。
 */

function row(over: Partial<SelftestRow> = {}): SelftestRow {
  return { key: 'git', label: 'git', value: 'clean', tone: 'ok', ...over }
}

function report(rows: SelftestRow[], ranAt = 1_700_000_000_000): SelftestReport {
  return { ranAt, rows, network: { status: 'unsupported', message: '非 macOS', diagnosis: null } }
}

const t = (key: Parameters<typeof translateRequired>[0]) => translateRequired(key, 'zh-CN')
/** 一份"全部可达"的网络结论（`Diagnosis` 的 wire 形态逐字）。 */
const NET_OK: DiagnosisEnvelope = { status: 'ok', message: '两个目标都通', diagnosis: { kind: 'AllReachable' } }

describe('解析响应体', () => {
  it('行的六件事：key / label / value / tone / detail / ranAt', () => {
    const r = parseSelftestReport({
      ok: true,
      ranAt: 12345,
      rows: [{ key: 'git', label: 'git', value: 'clean', tone: 'ok', detail: '只看了未跟踪与已修改' }],
      network: NET_OK,
    })
    expect(r?.ranAt).toBe(12345)
    expect(r?.rows).toHaveLength(1)
    expect(r?.rows[0].detail).toBe('只看了未跟踪与已修改')
    expect(r?.rows[0].tone).toBe('ok')
    expect(r?.network).toEqual(NET_OK)
  })

  it('四种 tone 原样保留（封闭集合）', () => {
    for (const tone of ['ok', 'warn', 'bad', 'muted'] as const) {
      const r = parseSelftestReport({ ok: true, ranAt: 0, rows: [{ key: 'git', label: 'git', value: 'v', tone }], network: null })
      expect(r?.rows[0].tone).toBe(tone)
    }
  })

  it('🔴 没见过的 tone → `muted`（保守的一侧），不是 `warn`', () => {
    // 兜底方向是**有理由的**：多出来的一档多半是新版服务端加了个"本来就没有"的项。
    // 兜成 `warn` 会让英文界面之外的用户看到一个不存在的告警——正是这一块最该避免的错。
    for (const bogus of ['critical', 'info', '', 42, null]) {
      const r = parseSelftestReport({ ok: true, ranAt: 0, rows: [{ key: 'git', label: 'git', value: 'v', tone: bogus }], network: null })
      expect(r?.rows[0].tone, String(bogus)).toBe('muted')
    }
  })

  it('缺 key / 缺 value 的行**整行丢掉**（不留一个空行占位）', () => {
    const r = parseSelftestReport({
      ok: true,
      ranAt: 0,
      rows: [{ key: 'git', label: 'git', value: 'clean', tone: 'ok' }, { label: '没有 key', value: 'x' }, { key: 'x' }, null, 'string'],
      network: null,
    })
    expect(r?.rows.map((x) => x.key)).toEqual(['git'])
  })

  it('label 缺席时用 key 顶上（那一行仍然可读，只是没被翻译）', () => {
    const r = parseSelftestReport({ ok: true, ranAt: 0, rows: [{ key: 'brand-new', value: 'v', tone: 'ok' }], network: null })
    expect(r?.rows[0].label).toBe('brand-new')
  })

  it('认不出来 ⇒ null（不是"空自检"）', () => {
    expect(parseSelftestReport(null)).toBeNull()
    expect(parseSelftestReport([])).toBeNull()
    expect(parseSelftestReport({ ok: true, ranAt: 0 })).toBeNull() // 没有 rows
    expect(parseSelftestReport({ ok: true, ranAt: 0, rows: 'nope' })).toBeNull()
  })
})

describe('行的显示名', () => {
  it('认识的 key ⇒ 界面自己的翻译（不读服务端那把中文 label）', () => {
    // 服务端 label 也给中文，所以"显示成中文"这一条**没有判别力**——必须比出它用的是
    // 界面这一份：把 label 塞成一个不同的串，认识的 key 仍然只出界面那份。
    expect(rowLabelText(row({ key: 'git', label: '服务端给的另一句话' }), t)).toBe(translateRequired('git', 'zh-CN'))
    expect(rowLabelText(row({ key: 'git', label: '服务端给的另一句话' }), t)).not.toBe('服务端给的另一句话')
  })

  it('🔴 不认识的 key ⇒ 照原样显示服务端 label（**不映射到最近的已知项**）', () => {
    const unknown = row({ key: 'cpu-temperature', label: 'CPU 温度', value: '61°C' })
    expect(rowLabelText(unknown, t)).toBe('CPU 温度')
    // 反证：它不能变成任何一行已知项的显示名。
    const knownLabels = Object.values(ROW_LABELS).map((k) => translateRequired(k, 'zh-CN'))
    expect(knownLabels).not.toContain(rowLabelText(unknown, t))
  })

  it('每个登记过的 key 都能翻出来（en-US 下未登记会当场抛）', () => {
    for (const [key, i18nKey] of Object.entries(ROW_LABELS)) {
      expect(() => translateRequired(i18nKey, 'en-US'), `${key} → ${i18nKey}`).not.toThrow()
    }
  })
})

describe('复制全部结果', () => {
  const ctx = { jobId: 'job_a', cwd: '/w/proj', hostname: 'dev-mini', version: 'v0.9.3' }
  const view = diagnosisViewFromEnvelope(NET_OK)

  it('抬头 / 每一行 / 网络小节 / 关联信息都在', () => {
    const text = selftestCopyText(report([row({ key: 'git', value: 'clean' }), row({ key: 'manager', value: 'ok · 12ms' })], Date.UTC(2026, 8, 15, 6, 3, 21)), view, ctx, t, 'zh-CN')
    expect(text).toContain('[forge 本机自检]')
    expect(text).toContain(`${translateRequired('git', 'zh-CN')}：clean`)
    expect(text).toContain('ok · 12ms')
    expect(text).toContain(translateRequired('网络连通性', 'zh-CN'))
    expect(text).toContain('两个目标都通')
    expect(text).toContain('job_a')
    expect(text).toContain('/w/proj')
    expect(text).toContain('dev-mini')
    expect(text).toContain('v0.9.3')
  })

  it('`detail` 缩进挂在它那一行下面（口径说明不丢）', () => {
    const text = selftestCopyText(report([row({ key: 'forge-home', value: '1.2 GB', detail: '含 logs 与 history' })]), view, ctx, t, 'zh-CN')
    expect(text).toContain('  含 logs 与 history')
  })

  it('拿不到的事实写"未知"/"未关联"，**不整行消失**（少一行会让读的人以为抄漏了）', () => {
    const text = selftestCopyText(report([row()]), view, { jobId: null, cwd: null, hostname: null, version: null }, t, 'zh-CN')
    expect(text).toContain(translateRequired('（未关联构建）', 'zh-CN'))
    expect(text).toContain(translateRequired('未知', 'zh-CN'))
  })

  it('末行常驻那句边界说明（自检看不到对方那一侧）', () => {
    const text = selftestCopyText(report([row()]), view, ctx, t, 'zh-CN')
    expect(text).toContain('自检只读本机')
  })

  it('英文界面：结构跟着变（冒号/分隔），**值与结论原文一个字都不翻**', () => {
    const en = (key: Parameters<typeof translateRequired>[0]) => translateRequired(key, 'en-US')
    const text = selftestCopyText(report([row({ key: 'git', value: 'clean' })]), view, ctx, en, 'en-US')
    expect(text).toContain('[forge local self-check]')
    expect(text).toContain(`${translateRequired('git', 'en-US')}: clean`)
    // 结论原文来自 Rust（这里是 `NET_OK.message` 的中文）——**原样**，英文界面不翻它。
    expect(text).toContain('两个目标都通')
  })
})
