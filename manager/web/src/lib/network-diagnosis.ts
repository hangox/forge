// manager/web/src/lib/network-diagnosis.ts —— 报告里那条连通性自诊断结论的展示分类（T5）
//
// 【为什么需要单独一层】manager 把客户端塞进包里的 `network_diagnosis` 原样存了一列
// （`manager/src/db/schema.ts` 的 `networkDiagnosis`），页面要做的事只有一件：**把四种状态
// 分开说**。这跟本组件文件头记的"三种空必须分开说"是同一条纪律的延伸（§㉞：同一件事在各条
// 路径上，下一步动作必须一致）——把"这份报告是旧版本打的、压根没这项记录"和"有记录但这次
// 没跑成"显示成同一句话，读者会对着一个错误的下一步动作去排查。
//
// 【分类依据是客户端那三个固定前缀】这些文本由
// `crates/forge-client/src/network/diagnostics.rs::render_diagnosis` 产出（唯一的产出点），
// 三个前缀各对应一种状态：结论 / 本平台不支持 / 未能完成。**耦合点就在这里，改那边要改这里**。
//
// 🔴 **不认识的文本一律照原样展示，不猜、不隐藏**（`unrecognized`）。理由是这类"字面量耦合"
// 失效时唯一安全的默认值：将来客户端改了措辞，我宁可页面上多显示一行**我们没看懂的原文**，
// 也不能让一条真实结论被分类器悄悄吞掉（本仓库 §110：扫字面量的守卫约束的是写法不是语义，
// 所以它一定会有失效的一天，失效时必须是"显示得难看"而不是"什么都不显示"）。
//
// ⚠️ 这一档的**视觉基调与 `conclusion` 相同**（都是 `info` / `text-zinc-600`）——刻意如此
// （reviewer 复核时也认同）：它确实可能就是一条真结论，只是措辞我们没认出来，不该因此把它
// 降调成"可疑"。两者靠**标签**区分（"措辞未识别" vs "连通性自诊断结论"，由单测钉着"五态
// 标签互不相同"），不靠颜色。⚠️ 早先的注释写的是"多一行**没被着色**的原文"，与实现不符，已改。
//
// 【更彻底的解法（尚未做，需客户端配合）】让 CLI 在 meta.json 里同时写一个机器可读的状态
// （`network_diagnosis_status: "ok"|"unsupported"|"failed"`）——那样这层就不用猜字符串了。
// 客户端侧 `render_diagnosis` 本来就已经算出这个状态，只是当前没有写进包里；改它要动
// crates/forge-client/src/report/bundle.rs（T4 的内容，需要单独安排）。

/** 报告里那条诊断记录的状态。`absent` 是**独立一态**，不能与其余合并——它的含义是
 * "这份包是更早版本的 CLI 打的，压根没有这个字段"，跟"有字段但没跑成"完全不同。 */
export type NetworkDiagnosisKind =
  | 'absent'
  | 'conclusion'
  | 'unsupported'
  | 'failed'
  | 'unrecognized'

/** 视觉基调：`muted` 弱化（没有可展示的结论）、`info` 正常信息、`warn` 需要人多看一眼。 */
export type NetworkDiagnosisTone = 'muted' | 'info' | 'warn'

/**
 * 客户端产出的三个固定前缀（见文件头「耦合点」）——**分类的全部依据就在这里**。
 *
 * 🔴 导出成对象不是为了让别的代码用，而是为了让 `network-diagnosis.test.ts` 里那条**机械守卫**
 * 拿**真实值**去 Rust 源码里比对（而不是在测试里把手写前缀再抄一遍——那样两边一起改错就都绿）。
 * 守卫的失效形态是这个功能唯一的"静默坏掉"路径：前缀对不上 ⇒ 分类落到 `unrecognized` ⇒
 * 页面照原样显示（我们想要的安全默认值，但它不会告诉你"客户端改措辞了"）。
 */
export const NETWORK_DIAGNOSIS_PREFIXES = {
  /** `Diagnosis::AllReachable` / `SuspectedLnp` / `PartialFailure` / `RealNetworkIssue` 都走它。 */
  conclusion: 'LNP 自诊断：',
  /** 非 macOS 客户端（`Ok(None)` 分支）。 */
  unsupported: '本平台不支持这项诊断：',
  /** 诊断跑不成（`Err` 分支）。 */
  failed: '连通性自诊断未能完成：',
} as const

export interface NetworkDiagnosisView {
  kind: NetworkDiagnosisKind
  /** 要展示的文本：`absent` 时为 `null`（那一种由页面自己写一句本地化的话）；其余情况原样展示。 */
  text: string | null
  tone: NetworkDiagnosisTone
}

/** 一次判完：状态 + 要展示的文本 + 视觉基调。纯函数（不发请求、不看平台），因此四态在
 * 任何环境下都能直接喂输入来断言——包括"旧版本报告"这一档（它是这个功能最容易做错的地方）。 */
export function networkDiagnosisView(raw: string | null | undefined): NetworkDiagnosisView {
  // `null`（旧包/旧后端）与空串（人工改过的包）都归 `absent`：两者对使用者的含义相同——
  // 这里没有可展示的结论（写入侧也已把空串规范化成 NULL，见 manager 的 parseNetworkDiagnosis）。
  const text = typeof raw === 'string' ? raw.trim() : ''
  if (text.length === 0) return { kind: 'absent', text: null, tone: 'muted' }
  if (text.startsWith(NETWORK_DIAGNOSIS_PREFIXES.conclusion)) return { kind: 'conclusion', text, tone: 'info' }
  if (text.startsWith(NETWORK_DIAGNOSIS_PREFIXES.failed)) return { kind: 'failed', text, tone: 'warn' }
  if (text.startsWith(NETWORK_DIAGNOSIS_PREFIXES.unsupported)) return { kind: 'unsupported', text, tone: 'muted' }
  return { kind: 'unrecognized', text, tone: 'info' }
}

/** 各态在页面上的一句话标签（`NetworkDiagnosisLine` 用它做小标题 / 折叠行的前缀）。
 * 与 `messages` 那套 i18n 不同的理由：这里的文案只服务这一个组件，且需要按 `kind` 索引
 * （`t()` 的键是扁平的字符串常量，按 kind 索引要写 5 个分支）。放成数据是为了能被单测钉住
 * "五态各有两种语言、且互不相同"。 */
export const NETWORK_DIAGNOSIS_LABELS: Record<NetworkDiagnosisKind, { zh: string; en: string }> = {
  absent: { zh: '连通性自诊断：无记录', en: 'Connectivity diagnosis: not recorded' },
  conclusion: { zh: '连通性自诊断结论', en: 'Connectivity diagnosis' },
  failed: { zh: '连通性自诊断：本次未能完成', en: 'Connectivity diagnosis: incomplete' },
  unsupported: { zh: '连通性自诊断：本平台不支持', en: 'Connectivity diagnosis: not applicable' },
  // ⚠️ 与 `conclusion` 的标签**必须不同**（这条由单测钉着）：两者基调都是 info，标签再一样，
  // 读者就分不出"已识别的结论"与"我们没看懂这段措辞、只好照原样显示"。后者值得说清楚。
  unrecognized: { zh: '连通性自诊断：措辞未识别', en: 'Connectivity diagnosis: unrecognised wording' },
}

/**
 * 从结论文本里抽出"涉及哪些目标"。
 *
 * 依据是客户端 `format_diagnosis_message` 里那段 `（{failed_relays:?}）`——Rust 的 `{:?}` 打
 * `Vec<String>` 出来**正好是合法 JSON 数组**（`["http://a", "http://b"]`），所以能直接
 * `JSON.parse`。抽不出来就返回空数组：**抽取失败绝不隐藏原文**（原文在展开区块里始终完整可见），
 * 所以这条软耦合失效时的后果只是"少了一个目标清单"，不是"少了一条结论"。
 *
 * ⚠️ 这是在**猜一个字符串的内部结构**，跟本文件头那条前缀耦合是同一类东西。彻底的做法是让 CLI
 * 把结构化结果一并写进包（`Diagnosis` 本来就能序列化），那要动 T4 的 bundle.rs，见模块头待办。
 */
export function extractTargets(text: string | null | undefined): string[] {
  if (typeof text !== 'string') return []
  // ⚠️ **不能用一个 `\[[^\]]*\]` 正则取第一段方括号**：relay URL 可以是 **IPv6 字面量**
  // （`http://[::1]:3340/`），那种情况下"第一对"方括号是 `[::1]`，`JSON.parse` 必然失败 ⇒
  // 抽不到（后果只是少一份清单、不丢结论，但那是白丢的）。所以这里**枚举每一对可能的方括号
  // 区间**（左括号位置 × 右侧每个右括号），取第一个能解析成"字符串数组"的。
  // 复杂度 O(n²) 但 n 是几百字符的诊断文本，不值得为它上解析器。
  for (let start = text.indexOf('['); start !== -1; start = text.indexOf('[', start + 1)) {
    for (let end = text.indexOf(']', start + 1); end !== -1; end = text.indexOf(']', end + 1)) {
      try {
        const parsed: unknown = JSON.parse(text.slice(start, end + 1))
        if (Array.isArray(parsed)) {
          return parsed.filter((item): item is string => typeof item === 'string')
        }
      } catch {
        // 这一对区间不是合法 JSON ⇒ 换个右边界继续试（不抛给调用方）
      }
    }
  }
  return []
}

/** 折叠行上显示的那一小段：原文太长时截断（完整原文在 `title` 与展开区块里，不会丢）。 */
export function networkDiagnosisExcerpt(text: string | null, maxChars = 140): string {
  if (!text) return ''
  return text.length <= maxChars ? text : `${text.slice(0, maxChars)}…`
}

/**
 * 「复制」按钮要写进剪贴板的纯文本——**目标是"贴进聊天工具就能求助"**：拿到的人要能一眼看到
 * 是哪台机器、哪个 job、结论是什么、下一步指向哪里。所以带 job/主机/报告 id 这几个关键定位信息，
 * 而不是只把结论原文抄一遍。
 *
 * 纯函数（locale 作为参数传入，不读全局）：这样两种语言的输出都能被单测钉住。
 */
export function networkDiagnosisCopyText(input: {
  reportId: string
  jobId: string | null
  hostname: string | null
  kind: NetworkDiagnosisKind
  text: string | null
  locale: 'zh-CN' | 'en-US'
}): string {
  const { reportId, jobId, hostname, kind, text, locale } = input
  const targets = extractTargets(text)
  const zh = locale === 'zh-CN'
  // 状态那一行直接复用页面上的标签表（同一个 kind 在页面与剪贴板里说法一致，不各写一份）。
  const state = zh ? NETWORK_DIAGNOSIS_LABELS[kind].zh : NETWORK_DIAGNOSIS_LABELS[kind].en
  const lines = zh
    ? [
        '【forge 客户端连通性自诊断】',
        // 状态在前、原文在后：拿到这段的人第一眼要知道"这是有结论还是没跑成"，
        // 那决定了他要不要按结论去排查（§㉞：能不能重试、下一步动作必须一致）。
        `状态：${state}`,
        `job：${jobId ?? '（未关联 job）'}`,
        `报告：${reportId}`,
        `主机：${hostname ?? '未知'}`,
        // 复制出去的那段是给"帮忙的人"看的：可以带上成因的**可能范围**（页面上那句不断言），
        // 但不把某一种说成事实——后端 NULL 有 7 种成因，其中"日志太大、结论没能被读出来"是
        // 真实可达的一种（见 report-store.ts::readNetworkDiagnosis 的预算说明）。
        `结论：${text ?? '无记录（常见原因是这份包由更早版本的 CLI 打进，当时没有这个字段；也可能是包里那段内容没能被读出来）'}`,
        `涉及目标：${targets.length > 0 ? targets.join('、') : '（无）'}`,
      ]
    : [
        '[forge client connectivity diagnosis]',
        `state: ${state}`,
        `job: ${jobId ?? '(no job)'}`,
        `report: ${reportId}`,
        `host: ${hostname ?? 'unknown'}`,
        `diagnosis: ${text ?? 'not recorded (usually because the report was uploaded by an older CLI that had no such field; it can also mean the field could not be read out of the bundle)'}`,
        `targets: ${targets.length > 0 ? targets.join(', ') : '(none)'}`,
      ]
  return lines.join('\n')
}
