// manager/web/src/lib/log-line.ts —— 日志行的 `[HH:MM:SS] ` 前缀拆分（2026-09-15）
//
// 【为什么需要一层】runner 从 2026-09-15 起在每行落盘/转发的文本前面打时间戳
// （`crates/forge-runner/src/exec/logs.rs::format_timestamp_prefix`，同一份文本喂三条路：
// 落盘文件、SSE 实时流、历史分页读取）。显示层要做的事只有一件：把时间戳单独渲染成灰色小字，
// **正文继续走原来的 ANSI 解析与过滤高亮**——时间戳不该参与搜索高亮，也不该进 ANSI 缓存键。
//
// 【为什么必须能优雅退化，而不是"没有前缀就报错/补一个假时间"】
//   ① 2026-09-15 **之前**落盘的日志文件没有这个前缀（旧文件不会被重写）；
//   ② 那批旧文件里 runner 自己写的提示行（`exec/mod.rs` 里那些 `[forge] …`）同样没有。
//      ⚠️ **不要写成"`[forge]` 行今天也没有时间戳"**——2026-09-16 起时间戳加在唯一写入口
//      `JobLog::append` 上，`[forge]` 行和容器输出一样带前缀了（这正是"每行都有时间戳"
//      那条不变量能成立的原因）。今天仍需退化处理的是 ① 那批**旧**文件，不是新日志。
// 两种情况下整行都当正文处理：不报错、不猜测、不补一个假的 `[--:--:--]`（本仓库 §91 那一族：
// 编一个看起来像数据的占位值，比缺一块更难发现）。
//
// 【为什么是纯函数】塞进 `AnsiLine` 里也能跑，但那样只有渲染整页才测得到，且会让虚拟滚动
// 依赖的行高/行身份多一层不可见的改动面。抽出来能被单测直接钉住。

/**
 * 行首的时间戳：`[HH:MM:SS] `——**必须与 runner 侧 `format_timestamp_prefix` 同形**
 * （两位补零 + 冒号 + 一个空格）。这是跨端字面量耦合，改 runner 那边的格式要一起改这里
 * （以及 `crates/forge-runner/src/exec/logs.rs` 里那条单测、forge client UI 的
 * `log-color.ts`）。
 *
 * ⚠️ 只校验形状、不校验取值范围（不判 `[99:99:99]` 是否合法）：这一行的判据是"它长不长得
 * 像 runner 打的头"，多一层范围校验只会让"某天 runner 换了格式"时多一个**静默不匹配**的分支，
 * 而对真实日志没有增益。
 */
const TIMESTAMP_PREFIX = /^\[(\d{2}:\d{2}:\d{2})\] /

export interface LogLineParts {
  /** `HH:MM:SS`（不含方括号与尾空格）；没有前缀时为 `null`。 */
  timestamp: string | null
  /**
   * 去掉时间戳之后的正文。
   * 🔴 **喂给 `AnsiLine` 的必须是它**，不是整行：`parseAnsi`/`ansiCache` 按 `id` + 整行内容
   * 做缓存（见 log-viewer.tsx），把时间戳一起传进去等于每来一行就让缓存失效一次。
   */
  body: string
}

export function splitLogTimestamp(line: string): LogLineParts {
  const match = TIMESTAMP_PREFIX.exec(line)
  if (!match) return { timestamp: null, body: line }
  return { timestamp: match[1]!, body: line.slice(match[0].length) }
}

/**
 * 日志页"过滤"框的判据：**只看正文，不看行首时间戳**。
 *
 * 🔴 它必须与高亮是**同一个口径**，否则会出现一种"说了但说错了"的状态：过滤把行选出来了、
 * 计数器写着"N/M 行匹配"，而页面上**一个黄标都没有**——因为高亮（`AnsiLine`）拿到的正是
 * `splitLogTimestamp(line).body`，而过滤如果判整行，输入 `14:32` 就会命中满屏时间戳、
 * 却一个高亮都点不着（本仓库 §㉞ 那一族：界面说了话、说的是错的）。
 *
 * ⚠️ 代价是**不能按时间戳过滤**了。这是有意的取舍：按时间搜索没有需求，而"计数说有、
 * 眼睛看不到"会让人怀疑高亮坏了。判据在这里集中一处，两个调用点不会各写一遍再漂开。
 */
export function logLineMatchesFilter(line: string, filter: string): boolean {
  return splitLogTimestamp(line).body.toLowerCase().includes(filter.toLowerCase())
}
