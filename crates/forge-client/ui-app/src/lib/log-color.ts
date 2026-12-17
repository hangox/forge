/**
 * 日志**按行着色**——纯函数，规则表照抄 `docs/client/13-本机观察台v2实施计划.md`
 * 的「日志着色规则（2026-09-11 用户拍板）」。
 *
 * ## 为什么需要它（而不是指望工具自己输出颜色）
 * 实测（本机 `~/.forge/history` 全部 18 次真实构建、421006 行）：**含 ANSI 颜色转义的行 = 0**。
 * 原因是 runner 起容器时刻意不加 `-t`（`container.rs:611`），gradle/xcodebuild 判定非终端
 * 就只出纯文本。将来工程自己加了 `--console=colored`，带色的行按工具颜色显示、**不被本表覆盖**。
 *
 * ## 两条不可省的判据（配套单测各有反例）
 * ① **有 ANSI 颜色的行不动**——包括"这一行自己没有转义、但颜色是从上一行延续下来的"那种
 *    （SGR 状态跨行携带，`lib/ansi.ts` 的不变量①）。只看原始行判断不出来，所以本函数的
 *    第二个入参是**已经渲染过的 HTML**：里面出现 `color:` 就说明这行有工具给的颜色。
 * ② **警告行只把词染黄、整行不上色**——iOS 一次构建 806 行警告，整行染黄会把 6 行错误淹没。
 */

/** 色值照抄 13 号规则表（深底上的终端配色，浅深两个主题同值）。 */
export const LOG_COLORS = {
  /** `[forge]` 行 */
  forge: '#93c5fd',
  /** 错误行前景 */
  error: '#f87171',
  /** 错误行底（浅红） */
  errorBg: 'rgb(248 113 113 / 0.12)',
  /**
   * 警告词（`w:` / `warning:`）。
   * 🔴 **这是日志终端配色，不是页面 token，别换成 `var(--warn)`**：
   * 日志盒子在浅深两个主题下都是深底（`--log-bg`），而 `--warn` 的浅色档是 #d97706
   * ——深底上读不清。13 号规则表给的值本来就是 #fbbf24（恰好等于 `--warn` 的深色档）。
   * 与本文件其余几个色一样，它们属于"终端调色板"，不参与页面主题切换。
   */
  warn: '#fbbf24',
  /** 成功行 */
  success: '#22c55e',
} as const

export type LogLineKind = 'ansi' | 'forge' | 'error' | 'warning' | 'success' | 'plain'

export interface LogLineDecoration {
  kind: LogLineKind
  /** 整行的内联样式（空串 = 不加任何覆盖，用 `.log` 自己的 `--log-fg`）。 */
  style: string
  /**
   * 需要**单独**染黄的那一个词（只有 warning 有）。
   * ⚠️ 是**第一次出现**的那一处——它就是让这行成为警告的那处；同词再出现时不重复染。
   */
  paint: string | null
}

/**
 * 行首的**前缀令牌**，两类：
 *   - `[HH:MM:SS] ` —— **2026-09-15 起 runner 的新格式**（本地时间，`crates/forge-runner/src/
 *     exec/logs.rs::format_timestamp_prefix`）。同一份文本喂三条路：落盘文件、SSE 实时流、
 *     历史分页读取，所以 client 这边看到的就是它。
 *   - `[stdout] ` / `[stderr] ` —— 旧格式。**2026-09-15 起 runner 不再打它**，但
 *     `~/.forge/history` 里 09-15 之前的历史日志还在（旧文件不会被重写），规则必须继续认。
 *
 * 🔴 **判据函数一律先剥前缀再判正文**——这是 Q3 那次教训的推广：规则表判的是"这行是不是
 * 错误行/警告行"，而前缀是**宿主（runner）打的、会变的东西**。每换一种前缀就往表里补一条
 * 字面量规则，补漏了就是"真错误行一行都不上色"、且不报任何错（见下面 `isErrorLine` 里那段
 * Q3 的历史）。剥前缀之后，无论宿主打的是时间戳还是别的什么，判据都落在正文上。
 */
const LOG_PREFIX_TOKEN = /^(?:\[\d{2}:\d{2}:\d{2}\] |\[(?:stdout|stderr)\] )/

function stripLogPrefix(raw: string): string {
  return raw.replace(LOG_PREFIX_TOKEN, '')
}

/**
 * 错误行的判据（整行红 + 浅红底）。`BUILD FAILED` 也覆盖了 `** BUILD FAILED **`。
 *
 * ⚠️ `[stdout] error:` 这一条是 **2026-09-12 扩的**（team-lead 裁定 Q3）：13 号规则写的是
 * `: error:`，但**宿主 runner 把容器输出转发出来时会加 `[stdout]` 前缀**，于是
 * `[stdout] error: Unable to load…` 这类真错误行按原规则**一行都不上色**
 * （visual-qa 的实证：同一个 iOS 日志里 `…xcodeproj: error:` 染红了、`[stdout] error:` 没有）。
 * 规则与实现都要覆盖它——这是**规则缺口**，不是实现偏离。
 *
 * 🔴 **2026-09-16：所有判据一律判 `body`（剥掉宿主前缀后的正文），不再判 `raw`。**
 * runner 把 `[stdout] ` 换成了 `[HH:MM:SS] `（用户要求去掉 stdout/stderr 标签、改打时间戳），
 * 两个方向同时出问题：
 *   ① `includes('[stdout] error:')` 这类**字面量**规则对新日志一行都不命中（同上 Q3，换了个前缀）；
 *   ② `startsWith('e: ')` 这类**行首**规则更隐蔽——它判的是 `raw` 的行首，而新日志的行首是
 *      `[`（时间戳），`e: ` 是 **Kotlin 编译器的错误行格式**，经容器 stdout 出来必然带前缀
 *      ⇒ **每条 Kotlin 编译错误都会静默失去红色**，且不报任何错。
 * ⇒ 判据的输入统一换成 `body`：前缀是宿主打的、会变，规则表判的应该是正文。
 */
export function isErrorLine(raw: string): boolean {
  const body = stripLogPrefix(raw)
  return (
    body.startsWith('e: ') ||
    body.includes(': error:') ||
    // ⚠️ 这条对"前缀在行首"的历史日志已由 strip 覆盖（`[stdout] error: x` ⇒ body `error: x`）；
    // 保留它是为了不改变"前缀出现在行中间"那种畸形行的既有判定（真实日志里不会出现）。
    body.includes('[stdout] error:') ||
    body.startsWith('error:') ||
    body.includes('FAILURE:') ||
    body.includes('BUILD FAILED') ||
    body.includes('** ARCHIVE FAILED **')
  )
}

/** 成功行的判据（整行绿）。 */
export function isSuccessLine(raw: string): boolean {
  return raw.includes('BUILD SUCCESSFUL') || raw.includes('** BUILD SUCCEEDED **') || raw.includes('** ARCHIVE SUCCEEDED **')
}

/**
 * 警告行的判据（只染词）——返回该染的那个词，不是警告行则 null。
 * ⚠️ `[stdout] warning:` 同 Q3：宿主转发前缀，规则要一起覆盖（否则整批警告不上色）。
 * 🔴 2026-09-16 与 `isErrorLine` 同一条修法：判 `body` 不判 `raw`。`w: ` 是 **Kotlin 编译器的
 * 警告行格式**（跟 `e: ` 成对），同样会因时间戳前缀而整批失去黄色（只判 raw 的话）。
 */
export function warningWord(raw: string): string | null {
  const body = stripLogPrefix(raw)
  if (body.startsWith('w: ')) return 'w:'
  if (body.includes(': warning:') || body.includes('[stdout] warning:') || body.startsWith('warning:')) return 'warning:'
  return null
}

/**
 * 判定一行的着色。**优先级：ANSI > [forge] > 错误 > 警告 > 成功 > 普通**。
 *
 * 顺序是有意的：一行同时命中多条时（`: warning: ... : error: ...`）取更严重的那条；
 * 而"工具自己有颜色"永远压过我们这张表——我们不该去覆盖别人已经表达过的信息。
 *
 * @param raw          原始行（含可能的转义字节）
 * @param renderedHtml `ansiToHtml(raw, …)` 的结果；传空串表示调用方不需要这一路判据
 */
export function decorateLogLine(raw: string, renderedHtml = ''): LogLineDecoration {
  // ① 有 ANSI：原始行自带转义，或渲染结果里已有工具给的颜色（跨行延续的 SGR 状态）。
  // ⚠️ 判据是 `style="color:`（**带前面的 `style="`**），不是裸的 `color:`：
  // 日志正文里字面出现 "color:" 太正常了（`grep -i color:`、配置片段、报错原文），
  // 裸 `color:` 会把这种普通行误判成"已经有颜色"⇒ **整行不着色**，而且不报任何错。
  // 今天真实数据 0 命中（是潜在坑不是现患），但判据没有理由留这么宽。
  if (raw.includes('\x1b') || renderedHtml.includes('style="color:')) {
    return { kind: 'ansi', style: '', paint: null }
  }
  // ② `[forge]` 是 runner **自己写**的提示行（`exec/mod.rs`、`exec/docker_plan.rs` 等处的
  //    `log.append("[forge] …")`）。
  //    ⚠️ **2026-09-16 起这类行也带时间戳**（时间戳加在唯一的写入口 `JobLog::append` 上），
  //    所以这里判的是**剥掉前缀的正文**：判 `raw` 的话新日志里一条都命不中、runner 的提示行
  //    会静默失去它自己的颜色。这是当下必须这么写的原因，不是"防将来"。
  if (stripLogPrefix(raw).startsWith('[forge]')) {
    return { kind: 'forge', style: `color:${LOG_COLORS.forge}`, paint: null }
  }
  if (isErrorLine(raw)) {
    return { kind: 'error', style: `color:${LOG_COLORS.error};background:${LOG_COLORS.errorBg};border-radius:2px`, paint: null }
  }
  const word = warningWord(raw)
  if (word) {
    // 整行**不上色**，只把这个词交给调用方染黄。
    return { kind: 'warning', style: '', paint: word }
  }
  if (isSuccessLine(raw)) {
    return { kind: 'success', style: `color:${LOG_COLORS.success}`, paint: null }
  }
  return { kind: 'plain', style: '', paint: null }
}

/**
 * 已加载的行里第一条错误行的下标（「跳到错误行」用）。
 * 没有 ⇒ `null`（**由调用方给出提示与路径**，不要退化成"跳到第 0 行"）。
 */
export function firstErrorLineIndex(lines: string[]): number | null {
  for (let i = 0; i < lines.length; i++) {
    if (isErrorLine(lines[i] || '')) return i
  }
  return null
}
