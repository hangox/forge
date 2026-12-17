import { clsx, type ClassValue } from "clsx"
import { twMerge } from "tailwind-merge"
import type { PresetTask } from './types'

/**
 * 外壳的通用纯函数桶。
 *
 * ⚠️ `cn` 是 shadcn 约定（`components.json` 的 `aliases.utils` 指向它），**不要动它的导出名**；
 * 下面的两个是阶段 3 的写操作界面要用的纯逻辑。放在这里而不是新开一个 lib 文件：
 * 它们都只服务外壳、体量很小，而新建文件要走归属确认。
 */

export function cn(...inputs: ClassValue[]) {
  return twMerge(clsx(inputs))
}

/* ════════════════════════════════════════════════════════════════════════════
 * 命令输入框 → argv
 * ════════════════════════════════════════════════════════════════════════════ */

export interface ArgvParse {
  /** 切出来的参数；解析失败时是**已经切出来的那部分**（供界面展示，不用于提交）。 */
  argv: string[]
  /** 解析失败的原因（未闭合的引号 / 结尾的转义符）；成功时 `null`。 */
  error: string | null
}

/**
 * 把命令输入框里的一行文本切成 argv 数组。
 *
 * ## 为什么必须在前端切
 * `POST /api/builds` 收的是 `command: string[]`（**argv 数组、不经 shell**），
 * 而输入框给的是一行文本。浏览器里没有 shell 替我们切。
 *
 * ## 支持什么、不支持什么（都明说，别让用户猜）
 * - ✅ 单引号 / 双引号包裹（`-Pfoo="a b"` 是一个参数）、`\` 转义、连续空白当一个分隔。
 * - ❌ **不做任何展开**：`$VAR`、`~`、`*`、`$(…)` 一律按字面量——它们不经过 shell，
 *   展开是 shell 的职责。用户看到的就是要跑的东西。
 *
 * ## 为什么失败要报错而不是尽力猜
 * 未闭合的引号（`-Pfoo="a b`）有两种"合理"的猜法（把剩下的都算进这个参数 / 当成没引号），
 * 而它们产生的**命令行完全不同**。切错了不会有任何东西报错，只会跑出一个别的构建。
 */
export function splitArgv(input: string): ArgvParse {
  const argv: string[] = []
  let cur = ''
  let started = false
  let quote: '"' | "'" | null = null

  for (let i = 0; i < input.length; i++) {
    const ch = input[i]
    if (quote) {
      if (ch === quote) {
        quote = null
        continue
      }
      // 双引号里 `\"` 与 `\\` 是转义；单引号里**一切原样**（与 shell 一致）。
      if (ch === '\\' && quote === '"' && i + 1 < input.length && (input[i + 1] === '"' || input[i + 1] === '\\')) {
        cur += input[i + 1]
        i++
        continue
      }
      cur += ch
      continue
    }
    if (ch === '"' || ch === "'") {
      quote = ch
      started = true
      continue
    }
    if (ch === '\\') {
      if (i + 1 >= input.length) {
        return { argv, error: '命令结尾是一个反斜杠 `\\`——它后面没有可转义的字符' }
      }
      cur += input[i + 1]
      started = true
      i++
      continue
    }
    if (ch === ' ' || ch === '\t' || ch === '\n') {
      if (started) {
        argv.push(cur)
        cur = ''
        started = false
      }
      continue
    }
    cur += ch
    started = true
  }

  if (quote) {
    return { argv, error: `有没配对的${quote === '"' ? '双' : '单'}引号——补上它，或删掉` }
  }
  if (started) argv.push(cur)
  return { argv, error: null }
}

/* ════════════════════════════════════════════════════════════════════════════
 * 预设（task）能不能现在提交
 * ════════════════════════════════════════════════════════════════════════════ */

/**
 * 这个预设**能不能点**：返回**所有**不适用的原因（空数组 = 能提交）。
 *
 * 🔴 为什么是数组而不是"一个原因"：两类原因**判的是两件不同的事、且可以同时命中**——
 *   ① 本阶段（2B 的 task 第 1 段）执行链路的限制（钩子 / 准备步骤 / 多步）
 *      ⇒ 判据来自 `cli/task.rs`：本阶段只接通"单步、无 before、无 runner 钩子"的 task；
 *   ② 提交必然被 manager 拒（缺 `image` 且没有 `tags`）⇒ 链路没问题，但 manager 回 `INVALID_BODY`。
 * 只实现其中一个，就会各漏掉一类"看着能点、点了必失败"的预设
 *（dev-client 2026-09-12 的两类缺陷实测）。返回数组还让"两类都要显示"成为**结构性事实**：
 * 调用方没法只挑一个。
 *
 * ⚠️ 为什么界面这一侧也要判一次（①那条）：服务端的拒绝发生在**子进程启动之后**
 *（`forge run --task` 自己退出）⇒ 前端只会收到一个笼统的「启动后立刻退出」，
 * 用户看不出是"这个预设本阶段跑不了"。所以在**选择那一刻**就说清楚。
 */
export function presetBlocks(t: PresetTask): string[] {
  const out: string[] = []
  const stage = stageLimits(t)
  if (stage) out.push(stage)
  const cfg = configLimits(t)
  if (cfg) out.push(cfg)
  return out
}

/** ① 本阶段（2B 的 task 第 1 段）执行链路的限制。 */
function stageLimits(t: PresetTask): string | null {
  if (t.hasHooks) return '这个预设带钩子（before/after 等），本阶段还不支持'
  const prepare = t.prepare?.length ?? 0
  if (prepare > 0) return `这个预设带 ${prepare} 条准备步骤，本阶段还不支持`
  const steps = t.steps?.length ?? 0
  if (steps === 0) return '这个预设没有主步骤'
  if (steps > 1) return `这个预设带 ${steps} 条主步骤（多步），本阶段还不支持`
  return null
}

/**
 * ② **提交必然被 manager 拒**的限制。
 *
 * 判据来源（别改成别的口径）：`manager/schema/api.ts:101` 的 refine ——
 * **`image.source === 'none'` 的 job 必须带非空 `tags`**，否则提交被拒 `INVALID_BODY`。
 * 而 `[tasks.X]` **不继承** `[run]`，所以"没写 image"是很自然的写法、后果却是必然失败。
 *
 * 🔴 **不要**把它写成 `image == null ⇒ 不能提交`：没 image 但**有 tags** 是**合法**的
 *（host executor），那种 task 服务端给的 `missingRequired` 是 `[]`。
 * ⇒ 判据**只用服务端的 `missingRequired`**，不自己从 `image` 反推。
 */
function configLimits(t: PresetTask): string | null {
  const missing = t.missingRequired ?? []
  if (!missing.length) return null
  // 服务端**给了原话就照用**（用户万一仍撞上拒绝，看到的是同一句话）。
  // ⚠️ 兜底**只陈述事实、不给处方**：`missingRequired` 里的字段名**不是唯一的修法**——
  // 现在这一档的字段名是 `tags`，但"给 task 声明 `image` 走容器"同样是合法修法
  //（dev-client 2026-09-12 提醒：按字段名拼"请声明 tags"会把本来想跑容器的人引去做错的补救）。
  // ⇒ 兜底句里不出现"请声明 X"这类祈使；真正的修法由服务端的 `configBlockReason` 给。
  // ⚠️ **不许返回空串**——那会渲染成一个空的警示标签（"有原因"和"没原因"长得一样）。
  return t.configBlockReason || `这个 task 的配置会被 manager 拒绝（缺少：${missing.join('、')}）`
}
