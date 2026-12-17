/**
 * 「本机自检」卡片的**展示层模型**（排障抽屉，设计稿 §11.3）。
 *
 * ## 统一的行结构
 * 后端给的是 `{key, label, value, tone, detail?}` 的**同一种形状**（`crates/forge-client/src/
 * selftest.rs` 的模块头解释了为什么）。这个文件负责三件事：
 *
 * 1. **`key` → 文案**：界面**按 key 选自己的翻译**，不读服务端那个中文 `label`
 *    ——否则英文界面会漏出中文（本仓库对这条有硬约束，见 `i18n.ts`）。
 * 2. **未知 key 的兜底**：照原样显示服务端的 `label`（新服务端 + 旧页面）。**不映射到最近的
 *    已知项**——那会把"多出来的一行"显示成另一行的名字（设计稿 §11.4 明写的一条）。
 * 3. **「复制全部结果」的纯文本**：同事拿到的就是它，所以每个字段都要能自己站住。
 *
 * ## 🔴 `tone` 不是"严重程度"
 * 四种取值里 `muted` 与 `warn` 的区别是这一整块最容易做错的地方：`muted` 是**本来就没有这一项**
 * （`proxy 未实现`、没有 deviceId），`warn` 是**需要看一眼**（未配置、连不上）。
 * 把"没做"渲染成黄色告警，用户会去查一个不存在的问题。
 */

import type { I18nKey } from '@/i18n'
import { type CopyContext, type DiagnosisView, formatStamp, networkCopyLines, type Translate } from '@/lib/network-check'

/** 行的基调（**封闭集合**，与 Rust 侧 `selftest::Tone` 一一对应）。 */
export type SelftestTone = 'ok' | 'warn' | 'bad' | 'muted'

export interface SelftestRow {
  /** 稳定机器标识（改名等于改契约）。 */
  key: string
  /** 服务端给的中文短标签——**只在 key 认不出来时用**。 */
  label: string
  /** 机器事实，原样显示、不翻译。 */
  value: string
  tone: SelftestTone
  /** 可选的一行补充（为什么这么判、口径是什么）。 */
  detail?: string
}

export interface SelftestReport {
  /** 跑完的时刻（毫秒）。 */
  ranAt: number
  rows: SelftestRow[]
  /** 网络那一行：`render_diagnosis` 的**原样信封**，由 `lib/network-check.ts` 解析。 */
  network: unknown
}

const TONES: ReadonlySet<string> = new Set(['ok', 'warn', 'bad', 'muted'])

/**
 * `key` → 界面文案的映射。**新加一行时必须同时改这里与 `i18n.ts`**（缺了它英文界面会回退到
 * 服务端的中文 `label`——可见，但不漂亮，且不会有任何东西报错）。
 */
export const ROW_LABELS: Record<string, I18nKey> = {
  'forge-version': 'forge 版本',
  daemon: 'daemon',
  proxy: 'proxy',
  'device-id': 'deviceId',
  project: '当前工程',
  manager: 'manager',
  git: 'git',
  'forge-home': '~/.forge 占用',
}

/**
 * 一行的显示名：**认得出 key 就用界面自己的翻译，认不出就照原样显示服务端给的 label**。
 *
 * 这个兜底不是"以防万一"：新服务端加一行而页面还没跟上时，那一行必须是**原样可见**的
 * ——显示成空白或最近的已知项，都比显示它的本名更糟（设计稿 §11.4 的兜底规则）。
 */
export function rowLabelText(row: SelftestRow, t: (key: I18nKey) => string): string {
  const key = ROW_LABELS[row.key]
  return key ? t(key) : row.label
}

/** 把 `POST /api/selftest` 的响应体解析出来；认不出来返回 `null`。 */
export function parseSelftestReport(data: unknown): SelftestReport | null {
  if (!data || typeof data !== 'object' || Array.isArray(data)) return null
  const body = data as Record<string, unknown>
  if (!Array.isArray(body.rows)) return null
  const rows: SelftestRow[] = []
  for (const raw of body.rows) {
    if (!raw || typeof raw !== 'object') continue
    const r = raw as Record<string, unknown>
    if (typeof r.key !== 'string' || !r.key) continue
    if (typeof r.value !== 'string') continue
    const tone = typeof r.tone === 'string' && TONES.has(r.tone) ? (r.tone as SelftestTone) : 'muted'
    rows.push({
      key: r.key,
      label: typeof r.label === 'string' ? r.label : r.key,
      value: r.value,
      tone,
      detail: typeof r.detail === 'string' && r.detail.trim() ? r.detail : undefined,
    })
  }
  return {
    ranAt: typeof body.ranAt === 'number' ? body.ranAt : 0,
    rows,
    network: body.network,
  }
}

/**
 * 「复制全部结果」的纯文本——**这是自检的产出物**（设计稿：文案明写"纯文本，直接贴给别人"）。
 *
 * 结构：抬头一行（含跑完时刻）→ 每一行 `标签：值`（`detail` 缩进一级）→ 网络那一行的小节。
 *
 * ⚠️ **值不翻译**（英文界面也一样）：它们是机器事实（版本号、路径、URL、字节数），由 Rust 侧
 * 产出。这条与 `network-check.ts` 文件头那条同源——在界面上再组织一遍就长出第二种说法。
 */
export function selftestCopyText(
  report: SelftestReport,
  networkView: DiagnosisView,
  ctx: CopyContext,
  t: Translate,
  locale: 'zh-CN' | 'en-US',
): string {
  const en = locale === 'en-US'
  const field = (label: string, value: string) => `${label}${en ? ': ' : '：'}${value}`
  const lines: string[] = [`${en ? '[forge local self-check]' : '[forge 本机自检]'} ${formatStamp(report.ranAt, locale)}`]
  for (const row of report.rows) {
    lines.push(field(rowLabelText(row, t), row.value))
    if (row.detail) lines.push(`  ${row.detail}`)
  }
  lines.push(field(t('网络连通性'), ''))
  lines.push(...networkCopyLines(networkView, t, locale))
  lines.push('')
  lines.push(field(t('构建'), ctx.jobId ?? t('（未关联构建）')))
  lines.push(field(t('工程目录'), ctx.cwd ?? t('未知')))
  if (ctx.hostname || ctx.version) {
    lines.push(
      field(t('本机'), [ctx.hostname ?? t('未知'), ctx.version ? `forge ${ctx.version}` : null].filter(Boolean).join(en ? ' / ' : ' · ')),
    )
  }
  // 边界说明（设计稿要求抽屉末尾常驻这一句）：自检看不到对方那一侧。
  lines.push(en ? '— self-check only reads this machine; what happened on the runner/manager is only visible in an uploaded report.' : '——自检只读本机，runner / manager 侧发生了什么看不到；那部分要靠上报报告后按编号取。')
  return lines.join('\n')
}
