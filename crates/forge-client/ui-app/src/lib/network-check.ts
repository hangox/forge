/**
 * 「网络连通性」那一行（本机观察台，2026-09-15）——**展示层的唯一真相源**。
 *
 * ## 它在界面上的位置
 * 它是**排障抽屉里「本机自检」卡片的一行**（`components/DiagDrawer.tsx`），单独排版：
 * 结论 chip + 解释段落 + 原始目标串，行底色随结论色淡染。
 *
 * 🔴 **这里没有、也不该有第二个入口**。2026-09-15 之前它曾经是一个独立的「检查网络连通性」
 * 按钮/面板（`components/detail/NetworkCheck.tsx` + `POST /api/jobs/{id}/network-diagnosis`），
 * 那套已被设计稿 §11 取代、**端点和组件都删掉了**。两套入口会给出两处"点一下出结论"的地方，
 * 而用户无从判断该点哪个——**不要把旧的那套加回来**。
 *
 * ## 它解决的是什么问题
 * 用户的构建同步失败 / 连不上 runner 时，最可能的原因是 **macOS 本地网络隐私策略（LNP）**
 * 挡住了本进程的局域网出站——而那种故障的特点是**所有表面指标都正常**（daemon 活着、
 * manager 可达、runner 心跳新鲜）。这里把 `crates/forge-proto/src/network_diag.rs` 的判据
 * 搬到界面上，让用户点一下就能拿到结论、并贴给同事求助。
 *
 * ## 与 `manager/web` 那侧（T5）的关键差别——**不要照抄那边**
 * 那边拿到的是**历史报告里的一段文本**，只能靠前缀正则猜它是哪一态、靠正则从散文里抠目标
 * 清单。这里拿到的是**结构化结果**（`diagnosis` 是带 `tag = "kind"` 的对象），所以：
 * 分类看 `status` + `diagnosis.kind` 两个字段、目标清单直接读 `failed_relays` 数组——
 * **一处正则都没有**。共用的只有一条设计哲学：**几种"看起来都像没结果"的情况必须分开说**。
 *
 * ## 🔴 这一档一档分开，是本模块唯一容易做错的地方
 * `unsupported`（本平台没有这项诊断）、`failed`（本该能跑却没跑成）、`request-failed`
 * （请求根本没送达）、`unrecognized`（送达了但形状不认识）——**四者都不是"结论"**，但它们
 * 的下一步动作完全不同：第一个该换台机器、第二个该看原因、第三个该查 daemon / 权限、
 * 第四个该怀疑版本不匹配。把它们混成一句"诊断失败"，就是本仓库反复记过的
 * 「不是界面什么都不说（静默失效），而是说了但说错了」。
 *
 * ## 文案为什么不在这里
 * 本模块只产出 **i18n key**（`I18nKey` 是 `keyof typeof translations`，编译期可查）+ 基调，
 * 由组件走 `t()` 取文案。**英文界面漏出中文**在这个应用里是被显式挡住的（未登记的 key
 * 会当场抛，见 `i18n.test.tsx`），所以文案不能在这里硬编码。
 *
 * ⚠️ **服务端给的那句 `message` 是例外：它永远照原样显示、不翻译**（英文界面也一样）——
 * 它由 Rust 侧的 `format_diagnosis_message` 产出，是本仓库里**唯一一份**结论文案；在界面上
 * 再组织一遍就长出第二种说法（§67/§㉞）。真要双语化，正确做法是让 CLI 同时给出机器可读的
 * 结构化状态（`diagnosis.kind` 已经是了），而不是在这里翻译那句散文。
 */

import type { I18nKey } from '@/i18n'

/* ════════════════════════════════════════════════════════════════════════════
 * 协议镜像（真相源：crates/forge-client/src/network/diagnostics.rs 的 `to_json`
 * 与 crates/forge-proto/src/network_diag.rs 的 `Diagnosis`）
 *
 * 🔴 **同一个信封两处消费**：`forge debug network --json` 与本文件对应的那个端点，构造点
 * 只有 Rust 侧的 `DiagnosisReport::to_json`（§67）。Rust 侧有一条测试钉住"键恰好是
 * {status, message, diagnosis}"，`ui::tests` 里那条钉端点的测试又把它钉了一遍——
 * 因为这个镜像**对不上时不会有任何东西报错**（`types.ts` 文件头记过同一件事）。
 * ════════════════════════════════════════════════════════════════════════════ */

/** 三个状态 —— **必须分得开**：`unsupported` 不是失败，`failed` 不是"没问题"。 */
export type DiagnosisStatus = 'ok' | 'unsupported' | 'failed'

/** 四个结论。**封闭集合**（Rust 侧是 `#[serde(tag = "kind")]` 的枚举，字段名保持 snake_case）。 */
export type Diagnosis =
  | { kind: 'AllReachable' }
  | { kind: 'PartialFailure'; failed_relays: string[]; total_relays: number }
  | { kind: 'RealNetworkIssue'; failed_relays: string[]; public_target_label: string }
  | { kind: 'SuspectedLnp'; failed_relays: string[] }

export interface DiagnosisEnvelope {
  status: DiagnosisStatus
  /** Rust 侧 `format_diagnosis_message` 的原文（**不翻译、不再组织**）。 */
  message: string
  /** 只有 `status === 'ok'` 时才是对象。 */
  diagnosis: Diagnosis | null
}

/**
 * 把服务端响应体解析成信封；**认不出来就返回 `null`**（调用方照原样显示，不猜、不吞）。
 *
 * ⚠️ 这个函数的失败模式是"返回 null"，而它与"服务端真的给了空"在调用方看来同形——
 * 所以调用方必须把 null 渲染成**照原样显示原文**，而不是渲染成"没有结论"。
 */
export function parseDiagnosisEnvelope(data: unknown): DiagnosisEnvelope | null {
  if (!data || typeof data !== 'object' || Array.isArray(data)) return null
  const body = data as Record<string, unknown>
  const status = body.status
  if (status !== 'ok' && status !== 'unsupported' && status !== 'failed') return null
  if (typeof body.message !== 'string' || !body.message.trim()) return null

  const diagnosis = body.diagnosis
  if (status === 'ok') {
    // `ok` ⟺ 有结构化结论（Rust 侧 `render_diagnosis` 的不变量）。少了它就是形状对不上。
    if (!diagnosis || typeof diagnosis !== 'object') return null
    const kind = (diagnosis as Record<string, unknown>).kind
    if (!isKnownKind(kind)) return null
    return { status, message: body.message, diagnosis: diagnosis as Diagnosis }
  }
  // 不适用 / 没跑成时 `diagnosis` 必须是 null——**有值反而是形状对不上**（那会让界面把一次
  // 失败的探测当成一条结论显示出来）。
  if (diagnosis !== null && diagnosis !== undefined) return null
  return { status, message: body.message, diagnosis: null }
}

function isKnownKind(kind: unknown): kind is Diagnosis['kind'] {
  return kind === 'AllReachable' || kind === 'PartialFailure' || kind === 'RealNetworkIssue' || kind === 'SuspectedLnp'
}

/**
 * 认不出来的响应体怎么显示：**优先那句人话**（服务端给了 `message` 就照它显示），
 * 实在没有才退到原始 JSON。**绝不返回空串**——那会让"形状对不上"在界面上变成一片空白，
 * 而空白与"什么都没发生"同形（§㉟）。
 */
export function rawEnvelopeText(data: unknown): string {
  if (data && typeof data === 'object' && !Array.isArray(data)) {
    const message = (data as Record<string, unknown>).message
    if (typeof message === 'string' && message.trim()) return message
  }
  try {
    return JSON.stringify(data) ?? String(data)
  } catch {
    return String(data)
  }
}

/* ════════════════════════════════════════════════════════════════════════════
 * 展示分类
 * ════════════════════════════════════════════════════════════════════════════ */

/**
 * 八档展示态（`idle` / `running` 是**阶段**，由组件持有，不在这里）。
 * 前四档是 `Diagnosis` 的四条结论（真结论），后四档**都不是结论**。
 */
export type DiagnosisViewKind =
  | 'all-reachable'
  | 'partial-failure'
  | 'real-network-issue'
  | 'suspected-lnp'
  | 'unsupported'
  | 'failed'
  | 'request-failed'
  | 'unrecognized'

/** 基调 —— 只区分"该不该让人紧张"，不承载语义（语义在 `kind` 上）。 */
export type Tone = 'ok' | 'warn' | 'bad' | 'muted'

export interface DiagnosisView {
  kind: DiagnosisViewKind
  /** 状态标签的 i18n key（**不在 lib 里存文案**，见文件头）。 */
  label: I18nKey
  tone: Tone
  /** 完整原文，永远非空（服务端的 `message` / 浏览器的错误原因 / 认不出来时的原始体）。 */
  text: string
  /** 涉及的目标 —— **直接读结构化字段**，不正则抽文本。只对"有失败"的结论非空。 */
  targets: string[]
}

const LABELS: Record<DiagnosisViewKind, { label: I18nKey; tone: Tone }> = {
  'all-reachable': { label: '全部可达', tone: 'ok' },
  // 有意不用"失败"这个词：这一档的语义就是"有目标探不通，但**证据不足以判定原因**"，
  // 说成"失败"会把人推去查一个并不存在的结论（Rust 侧那句文案写的是"不下结论"）。
  'partial-failure': { label: '部分目标不可达（不下结论）', tone: 'warn' },
  'real-network-issue': { label: '真实网络故障', tone: 'bad' },
  'suspected-lnp': { label: '疑似本地网络权限未开启', tone: 'bad' },
  unsupported: { label: '本平台不支持这项诊断', tone: 'muted' },
  failed: { label: '这项诊断没能完成', tone: 'warn' },
  'request-failed': { label: '请求失败', tone: 'bad' },
  // 与 `manager/web` 同一条兜底：**不认识的文本照原样显示，绝不隐藏**。它出现意味着
  // 前后端版本对不上（正常发布里不会），宁可多显示一行也不能把结论吞掉。
  unrecognized: { label: '响应格式无法识别', tone: 'warn' },
}

export function diagnosisViewFromEnvelope(envelope: DiagnosisEnvelope): DiagnosisView {
  const base = (kind: DiagnosisViewKind, text: string, targets: string[] = []): DiagnosisView => ({
    kind,
    label: LABELS[kind].label,
    tone: LABELS[kind].tone,
    text,
    targets,
  })

  switch (envelope.status) {
    case 'unsupported':
      return base('unsupported', envelope.message)
    case 'failed':
      return base('failed', envelope.message)
    case 'ok': {
      // `parseDiagnosisEnvelope` 已保证 `ok` 时 diagnosis 非空；这里再兜一次是因为**这个函数
      // 是公开的**，将来别的调用方可能手工拼一个信封进来——那时宁可显示 `unrecognized`
      // 也不能显示一行空白。
      const diagnosis = envelope.diagnosis
      if (!diagnosis) return base('unrecognized', envelope.message)
      switch (diagnosis.kind) {
        case 'AllReachable':
          return base('all-reachable', envelope.message)
        case 'PartialFailure':
          return base('partial-failure', envelope.message, diagnosis.failed_relays)
        case 'RealNetworkIssue':
          return base('real-network-issue', envelope.message, diagnosis.failed_relays)
        case 'SuspectedLnp':
          return base('suspected-lnp', envelope.message, diagnosis.failed_relays)
      }
    }
    // `envelope.status` 已被类型收窄成三值，走到这里只能是因为将来加了第四个状态而消费方
    // 还没跟上 —— 照原样显示，别让 `switch` 的默认分支悄悄吞掉它。
    default:
      return base('unrecognized', envelope.message)
  }
}

/** 请求本身失败（没送达 daemon / daemon 在入口拒了它）。 */
export function requestFailedView(reason: string): DiagnosisView {
  return { kind: 'request-failed', label: LABELS['request-failed'].label, tone: LABELS['request-failed'].tone, text: reason, targets: [] }
}

/** 送达了但形状认不出来（版本对不上）——原文照显示。 */
export function unrecognizedView(data: unknown): DiagnosisView {
  return {
    kind: 'unrecognized',
    label: LABELS.unrecognized.label,
    tone: LABELS.unrecognized.tone,
    text: rawEnvelopeText(data),
    targets: [],
  }
}

/* ════════════════════════════════════════════════════════════════════════════
 * 「复制给同事」的纯文本
 * ════════════════════════════════════════════════════════════════════════════ */

/**
 * 复制文本要带上的报告信息（都来自界面本来就有的东西，**不复用别的数据通道**）。
 *
 * ⚠️ **只有消费它的那两份文本用得上的字段才在这里**——`status` / `startedAt` 曾经因为
 * 旧的「检查网络连通性」面板要显示它们而在这张表里，那个面板删掉之后它们成了**没有任何
 * 读取方的字段**：调用方照样得去列表里查一遍、传进来（类型齐全，看着很正常），
 * 而它们在输出里一个字都不出现。`lib/selftest.ts` 的 `selftestCopyText` 现在只用
 * `jobId` / `cwd` / `hostname` / `version` 四个。
 */
export interface CopyContext {
  jobId: string | null
  /** 这条记录的工作目录（`meta.cwd`）——同事据此判断是哪个工程。 */
  cwd: string | null
  /** `/api/health` 的主机名 —— **best-effort**：拿不到就是 null（那时这一行整行不写）。 */
  hostname: string | null
  /** forge 版本（同为 best-effort）。 */
  version: string | null
}

/** `t` 的形状（组件传 `useI18n().t`；测试传 `translateRequired` —— 顺带验证每个 key 都登记过）。 */
export type Translate = (key: I18nKey) => string

/**
 * 网络那一行的**复制段落**（不带自己的标题行）。
 *
 * ⚠️ 它是自检「复制全部结果」里的一个**小节**，所以不带 `[forge …]` 抬头——那个抬头由
 * 调用方（`lib/selftest.ts`）在整份文本的最前面写一次。这里自己再写一个抬头的话，整份
 * 复制出来会是"一段一份抬头"的碎片拼盘。
 *
 * **为什么是这些字段**：同事要能据此自己往下走——状态（是什么）+ 结论原文 + 目标清单
 * （哪些地址）。少任何一项，帮忙的人都得先回来问一轮。
 *
 * ⚠️ **结论原文不翻译**（英文界面也一样）：它是 Rust 侧产出的字符串（见文件头）。
 * 信封里那几个"字段名"跟着界面语言走，正文永远原样。
 */
export function networkCopyLines(view: DiagnosisView, t: Translate, locale: 'zh-CN' | 'en-US'): string[] {
  const en = locale === 'en-US'
  const field = (label: I18nKey, value: string) => `  ${t(label)}${en ? ' ' : '：'}${value}`
  const lines: string[] = [field('状态', t(view.label)), field('结论', view.text)]
  // 目标清单：**有结论时永远打印**（哪怕是空）。空着不写会让读者分不清"没有失败目标"和
  // "这段抄漏了"——两份都是真实可能出现的情况，所以用一个显式的"（无）"把它们分开。
  const targets = view.targets.length ? view.targets.map((target) => `    ${target}`).join('\n') : t('（无）')
  lines.push(field('涉及目标', `\n${targets}`))
  return lines
}

/**
 * 时间戳 → `2026-09-15 14:03:21`。
 *
 * 导出给 `lib/selftest.ts`（整份自检结果的抬头要打同一个格式的时间）——**只有这一份实现**，
 * 自检那边不另写一个。
 * ⚠️ **手工格式化，不走 `Intl`**：同一份文本要贴到别人的聊天工具里，`Intl` 会跟着**看的人的
 * 时区/区域设置**变（甚至给出 `15/9/2026, 2:03:21 PM` 这种别人读不懂的形态），而这段文本的
 * 读者不是产生它的人。这里固定用 ISO 风格的分隔（本地时区 —— 粘贴的人与它是同一台机器）。
 */
export function formatStamp(ms: number, locale: 'zh-CN' | 'en-US'): string {
  const d = new Date(ms)
  if (Number.isNaN(d.getTime())) return locale === 'en-US' ? 'unknown' : '未知'
  const p = (n: number) => String(n).padStart(2, '0')
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}`
}
