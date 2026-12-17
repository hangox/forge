#!/usr/bin/env node
/**
 * smoke.mjs —— 把**仓库里**的 `hooks/register.tsx` 编成 JS 塞进一个**假引擎**里跑，
 * 用 `GET /api/progress` 的 mock 响应驱动它，把 band 真正会画的东西按文本断言。
 *
 * 只验证 mod 这一侧：定位 / 轮询 / 会话作用域 / 故障分类 / 渲染版式。
 * **不验证**引擎真的把这个元素树画成什么样（那要真机，见 `docs/design/41` 的诚实边界）。
 *
 * ## 为什么它在仓库里（而不是某个 /tmp 的自检）
 *
 * 这条是从 `docs/todo/done/2026-10-08-band-语义在仓库里零自动化测试-…` 收编进来的：band 的
 * 显示语义（`observing` 才进 band、终态 10 秒倒计时、`unknown`/`stopped` 不画）过去只有
 * 「人看屏」的验证，**改动可被机器检出，但检出的东西不在仓库里** ⇒ CI 不会响。
 *
 * ## 它怎么跑
 *
 *   1. `tsc -p test/tsconfig.build.json` 把 `../hooks/register.tsx` 编到 `test/build/`；
 *   2. 补一个 `claude-code` 模块桩（真宿主里那是引擎自己；假宿主里 mod 只用到 `read`）；
 *   3. 每个场景**重新 import 一次**编译产物（ticker / 窗口 都是模块级状态，热重载就是重开环境）；
 *   4. 假引擎给一个**虚拟时钟**：`advance(ms)` 推进它，`after/every` 都是手动烧的定时器
 *      —— 于是「30 秒宽限」「10 秒倒计时」这类判据不用真的等。
 *
 * 用法：
 *   node test/smoke.mjs              # 全绿才退 0
 *   node test/smoke.mjs --mutation   # 自检：故意删掉 `observing` 判断后，必须变红
 *   DEBUG_SMOKE=1 node test/smoke.mjs
 */
import fs from 'node:fs'
import os from 'node:os'
import { spawnSync } from 'node:child_process'
import { fileURLToPath } from 'node:url'

// 路径一律用 `new URL('<相对路径>', import.meta.url)` 表达（不用 path.join 拼基址）：
// 这是 ESM 里定位同目录文件的常规写法，同时它也是 `scripts/ci` 的 `repo-read-refs` 守卫
// **认得出基址**的那一种形态 —— 用 `path.join(变量, …)` 会让它判不出目标、把本文件塞进
// 「含读取形态但零候选」的盲区队列，然后要求人手工 triage 一次（那条队列车名单的棘轮是
// 故意做成一动就要人承认的，不该为本文件的常规路径写法付出这个代价）。
const ENTRY = fileURLToPath(new URL('build/hooks/register.js', import.meta.url))
const MUTANT = fileURLToPath(new URL('build/hooks/register.mutant.js', import.meta.url))
const STUB = fileURLToPath(new URL('build/claude-code.js', import.meta.url))
const TSCONFIG = fileURLToPath(new URL('tsconfig.build.json', import.meta.url))
const PLUGIN = fileURLToPath(new URL('../../forge-cc-plugin', import.meta.url))
// 引擎版本与 types-shim/claude-code/index.d.ts 快照、scripts/ci/src/registry.ts 的 validate 一起升级。
const ENGINE_VERSION = '2.1.293'

/** 真引擎加载期静态规则不能由假宿主或 tsc 证明；缺工具或校验失败都不准跳过。 */
function validatePlugin() {
  const env = { ...process.env }
  delete env.CLAUDECODE
  const res = spawnSync('npx', ['--yes', '--package', `@anthropic-ai/claude-code@${ENGINE_VERSION}`, 'claude', 'plugin', 'validate', PLUGIN], { encoding: 'utf8', env })
  const output = (res.stdout ?? '') + (res.stderr ?? '')
  console.log(output)
  if (res.error != null || res.status !== 0 || !output.includes('Validation passed') || /Found [1-9][0-9]* errors?/.test(output)) {
    console.error('✘ 真引擎插件校验失败，假引擎 smoke 不成立')
    process.exit(1)
  }
}
const TOML_MUTATION = process.argv.includes('--mutation-toml')
const SCOPE_MUTATION = process.argv.includes('--mutation-scope')
/** 反向变异：把**所有故障帧**恒置 null（即"一律静默"），用来证明正对照真的会红。 */
const SILENT_MUTATION = process.argv.includes('--mutation-silent')
const MUTATION = process.argv.includes('--mutation') || TOML_MUTATION || SCOPE_MUTATION || SILENT_MUTATION

// ─────────────────────────── 1. 编译 ───────────────────────────

/** 假宿主里的 `claude-code` 模块桩。真宿主里这是引擎自己的一整套；mod 只用到 `read`。 */
const STUB_SOURCE = `// 由 test/smoke.mjs 生成：假宿主里的 claude-code 模块桩（真宿主里是引擎自己）。
// mod 只从它 import 一个 \`read\`（读 \$.state 的语法糖）——这里就按那个语义实现。
export const read = async ($, ref) => {
  const held = await $.state.get(ref)
  return held?.value ?? null
}
`

/**
 * 固定版本地跑 `tsc`（与 CI 的 `test-forge-cc-plugin` 逐字同一条命令）。
 *
 * 🔴 **刻意不用仓库根 `node_modules/.bin/tsc`**：那会让本机与 CI 用**两个版本**的类型检查器，
 * 失败形态是"本机绿、CI 红"（或反过来）——而这条门禁的全部意义就是给一个可信的是/否。
 * 走 `npx` 有几百毫秒的额外开销（装过一次就进缓存），换的是版本一致。
 */
function tscInvocation() {
  return { cmd: 'npx', args: ['--yes', '-p', 'typescript@5.9.3', 'tsc'] }
}

function compile() {
  const { cmd, args } = tscInvocation()
  const res = spawnSync(cmd, [...args, '-p', TSCONFIG], { stdio: 'inherit' })
  if (res.error != null) {
    console.error(`✘ 起不了 tsc（${cmd}）：${res.error.message}`)
    process.exit(1)
  }
  if (res.status !== 0) {
    console.error('✘ tsc 编译 register.tsx 失败，冒烟不成立')
    process.exit(1)
  }
  fs.writeFileSync(STUB, STUB_SOURCE)

  // 编译产物里对 'claude-code' 的 import 是**运行期**的（`read` 是真的在用），假宿主里
  // 没有这个包 ⇒ 把它改指到上面那个桩。**只改这一处**，且改之前先数一遍：将来 mod 多
  // import 一样东西时，这里会当场红，而不是悄悄漏改。
  const source = fs.readFileSync(ENTRY, 'utf8')
  const hits = source.match(/from 'claude-code'/g) ?? []
  if (hits.length !== 1) {
    console.error(`✘ 编译产物里对 'claude-code' 的 import 有 ${hits.length} 处（期望 1 处）——smoke 的改写规则过期了`)
    process.exit(1)
  }
  fs.writeFileSync(ENTRY, source.replace("from 'claude-code'", "from '../claude-code.js'"))
  fs.copyFileSync(ENTRY, MUTANT)

  // ── mutation：把「只有 observing 才进 band」这一句的条件拆掉 ─────────────
  // 见 test/README.md：它的意义是**证明覆盖真的存在**——判据被删掉时 smoke 必须变红。
  // 只改条件、保留 if/else 结构（写成 `live.push(job);` 会让后面的 `else if` 悬空、直接语法错，
  // 那测的是「编译不过」而不是「断言抓到了」）。
  const mutant = fs.readFileSync(MUTANT, 'utf8')
  const needle = "if (job.lifecycle === 'observing')"
  if (!mutant.includes(needle)) {
    console.error(`✘ mutation 目标（\`${needle}\`）不在编译产物里——smoke 的覆盖判据过期了`)
    process.exit(1)
  }
  if (SCOPE_MUTATION) {
    const filter = 'jobs.filter((job) => isMine(mine.ids, job))'
    if (mutant.split(filter).length !== 2) throw new Error('作用域过滤变异锚点不唯一')
    fs.writeFileSync(MUTANT, mutant.replace(filter, 'jobs'))
  } else if (SILENT_MUTATION) {
    // 反向变异（reviewer 要求）：**所有故障卡**恒为 null ⇒ 「有活动必须报」的正对照必须整排变红。
    // 它是**唯一**能机械证明"这套断言不是靠一律静默通过"的东西。
    // 锚点取 `bad` 这个包装器本身（不是某一次调用）：2026-10-15 新加的两张**本会话诊断卡**
    // 走的是 `return bad(...)`，不经过 `fault(...)`；锚在包装器上才盖得住全部出点。
    const anchor = '=> problem(title, detail, hint, plainLayout)'
    if (mutant.split(anchor).length !== 2) throw new Error('故障卡变异锚点不唯一')
    fs.writeFileSync(MUTANT, mutant.replace(anchor, '=> null // MUTATION：故障卡一律静默'))
  } else if (TOML_MUTATION) {
    const decode = 'value += String.fromCodePoint(scalar);'
    if (mutant.split(decode).length !== 2) throw new Error('TOML 解码变异锚点不唯一')
    fs.writeFileSync(MUTANT, mutant.replace(decode, 'value += hex; // MUTATION：不解码 Unicode 转义'))
  } else {
    fs.writeFileSync(MUTANT, mutant.replace(needle, "if (job.lifecycle != null) // MUTATION：删掉 observing 判断"))
  }
}

// ─────────────────────────── 2. 假 JSX 与文本化 ───────────────────────────

// 引擎的 `h`：children 并进 props 再调 tag。`Fragment` 是全局（见 tsconfig 的 jsxFragmentFactory）。
const normalize = (children) => {
  const out = []
  for (const child of children) {
    if (child == null || typeof child === 'boolean') continue
    if (Array.isArray(child)) out.push(...normalize(child))
    else out.push(child)
  }
  return out
}
globalThis.h = (tag, props, ...children) => tag({ ...(props ?? {}), children: normalize(children) })
globalThis.Fragment = (props) => ({ type: 'Fragment', props: props ?? {} })
const mk = (type) => (props) => ({ type, props: props ?? {} })

/** 一行里的文字。`Link` **文本化**成 `[文本](href)`（终端上它是 OSC 8，这里要能断言）。 */
function inlineText(node) {
  if (node == null || typeof node === 'boolean') return ''
  if (Array.isArray(node)) return node.map(inlineText).join('')
  if (typeof node === 'string' || typeof node === 'number') return String(node)
  if (node.type === 'Link') {
    const href = String(node.props?.href ?? '')
    const label = inlineText(node.props?.children) || String(node.props?.label ?? '') || href
    return `[${label}](${href})`
  }
  return inlineText(node.props?.children)
}

/** 描边方框 → 框线字符（断言「画了框」/「没画框」都要看得见）。 */
function frame(lines, style, paddingX) {
  const pad = ' '.repeat(Math.max(0, paddingX))
  const inner = lines.map((line) => pad + line + pad)
  const width = Math.max(1, ...inner.map((line) => [...line].length))
  const [tl, tr, bl, br] = style === 'round' ? ['╭', '╮', '╰', '╯'] : ['┌', '┐', '└', '┘']
  return [
    tl + '─'.repeat(width) + tr,
    ...inner.map((line) => '│' + line + ' '.repeat(width - [...line].length) + '│'),
    bl + '─'.repeat(width) + br,
  ]
}

/** 元素树 → 行数组（Box column 竖着摞；Box row 横着接；Text 就是一行）。 */
function toLines(node) {
  if (node == null || typeof node === 'boolean') return []
  if (Array.isArray(node)) return node.flatMap(toLines)
  if (typeof node === 'string' || typeof node === 'number') return [String(node)]
  if (node.type === 'Fragment') return toLines(node.props?.children)
  if (node.type === 'Box') {
    const kids = node.props?.children
    let lines =
      node.props?.flexDirection === 'row'
        ? [inlineText(kids)]
        : Array.isArray(kids)
          ? kids.flatMap(toLines)
          : toLines(kids)
    const paddingX = Number(node.props?.paddingX ?? 0)
    if (node.props?.borderStyle) return frame(lines, node.props.borderStyle, paddingX)
    if (paddingX > 0) lines = lines.map((line) => ' '.repeat(paddingX) + line)
    return lines
  }
  return [inlineText(node)]
}

// ─────────────────────────── 3. 假引擎 ───────────────────────────

const BAND_EVENT = {
  surface: 'terminal',
  component: 'AbovePrompt',
  requestId: 'band',
  viewport: { columns: 120, rows: 40, isFullscreen: false },
  props: { hasSurvey: false, isWorking: false, maxRows: 40, bodyColumns: 110, scroll: {}, view: {} },
}

const UI_JSON = JSON.stringify({ port: 7998, pid: 42536, startedAt: 1790790723510 })
const TOKEN = 'f'.repeat(64)

/**
 * opts:
 *   files       额外文件（path → 文本）。ui.json / ui.token 也走它，默认都建好。
 *   http        `{status,text}` | `{throws}` | `{timeout}` | {deferred} | 上面的数组（第 N 次请求用第 N 项）
 *   mineWriteBroken 只让**作用域那次** `$.state.set`（key='mine'）抛 —— 模拟「探测那一步坏了、
 *                   其余一切正常」。**不能**让所有 `set` 都抛：那样连快照都写不进去，
 *                   band 根本画不出来，测的就不是降级而是整条链路死掉。
 *   observationsWriteBroken 只让**未决观察账本**那次 `$.state.set`（key='observations'）抛 ——
 *                   用来验「写失败时内存镜像保留 dirty、下一拍不许被旧的持久值盖回去」。
 *   observationsWriteBrokenFrom 从**第 N 次**账本写起才抛（1-based）——用来构造"先成功落盘一次、
 *                   之后的**撤销写**失败"：那一拍的持久账本里会留着**旧的合法值**。
 *   seedState   预置 `$.state` 里的值（模拟"上次写进去的是个不合契约的东西"这类污染）。
 *   clockThrowsOnce 第一次 `$.clock.now()` 抛 —— 模拟**开窗那一步**就坏了（用户的 Bash 命令
 *                   绝不能被吞：钩子必须照样调一次 `next(e)`）。
 *   projectName 在 `cwd/.forge/config.toml` 写一个根级 `name`（工程闸门的期望值）
 *   cwd/root    `$.session.cwd()` / `root()` 的返回值（默认 `${home}/proj`）
 *   noBorder    设 `FORGE_BAND_NO_BORDER=1`
 */
function makeEngine(opts = {}) {
  const home = opts.home ?? fs.mkdtempSync(`${os.tmpdir()}/forge-smoke-`)
  const forgeHome = opts.forgeHome ?? null
  const base = forgeHome ?? `${home}/.forge`
  const cwd = opts.cwd ?? `${home}/proj`
  const files = new Map()
  if (opts.noUiJson !== true) {
    files.set(`${base}/ui.json`, UI_JSON)
    files.set(`${base}/ui.token`, TOKEN)
  }
  if (opts.projectName != null) files.set(`${cwd}/.forge/config.toml`, projectConfig(opts.projectName))
  for (const [key, value] of Object.entries(opts.files ?? {})) files.set(key, value)

  const store = new Map(Object.entries(opts.seedState ?? {}))
  /** 账本（`observations`）被写的次数 —— `observationsWriteBrokenFrom` 用它判"第几次起打断"。 */
  let observationsWrites = 0
  const timers = []
  const timeouts = []
  const requests = []
  const deferred = []
  const virtual = { now: 1_790_000_000_000 }
  let version = 0
  let attempt = 0
  let clockCalls = 0
  /**
   * 最近一次**响应体**里有几条记录（`jobs` 数组长度）。
   *
   * 🔴 它是「band 应空」那类断言的**另一半**：真机上「空」有两个同形原因——
   * （a）这条本来就不该画（`stopped` / `unknown+missing` / 出了 10 秒窗口），
   * （b）它被**会话作用域**挡掉了。只断「渲染结果为空」的话，作用域逻辑一坏（或反过来
   * 把该画的全挡了）都会**假绿**。假引擎里两侧都受我们控制，所以两条一起断。
   */
  const served = { lastJobs: null }
  const noteServed = (text) => {
    try {
      const body = JSON.parse(text)
      served.lastJobs = Array.isArray(body?.jobs) ? body.jobs.length : null
    } catch {
      served.lastJobs = null
    }
  }

  const dollar = {
    env: {
      get: async (name) => {
        if (name === 'FORGE_HOME') return forgeHome
        if (name === 'HOME') return home
        if (name === 'FORGE_BAND_NO_BORDER') return opts.noBorder ? '1' : undefined
        return undefined
      },
    },
    fs: {
      read: async (file) => {
        const text = files.get(file)
        if (text == null) throw new Error(`ENOENT: ${file}`)
        return text
      },
    },
    http: {
      fetch: async (url, init) => {
        requests.push({ url, headers: init?.headers })
        const spec = opts.http ?? { status: 200, text: '{}' }
        const step = Array.isArray(spec) ? spec[Math.min(attempt++, spec.length - 1)] : spec
        if (step?.deferred) return new Promise((resolve) => deferred.push(resolve))
        if (step?.throws) throw new Error(step.throws)
        if (step?.timeout) return new Promise(() => {})
        const text = step?.text ?? '{}'
        noteServed(text)
        return { status: step?.status ?? 200, ok: (step?.status ?? 200) < 300, headers: {}, text }
      },
    },
    state: {
      get: async (ref) => ({ value: store.get(ref.key), version }),
      set: async (ref, value) => {
        // 只打断 `mine` 那一次写：它是**作用域探测**这一步，坏掉时应当降级（回退整机最新 +
        // 标注），而不是让整条链路死掉（快照那次 `set` 必须照常成功，否则 band 什么都画不出）。
        if (opts.mineWriteBroken && ref.key === 'mine') throw new Error('写 mine 被这个场景打断')
        // 只打断**未决观察账本**那一次写：用来验"写失败时内存镜像保留 dirty、下一拍不许被
        // 旧的持久值盖回去"（tar-investigator 的 ④）。
        if (opts.observationsWriteBroken && ref.key === 'observations') throw new Error('写 observations 被这个场景打断')
        // 只从**第 N 次**账本写开始打断（1-based）：用来构造"先成功落盘一次、之后的撤销写失败"
        // —— 那种场景才会在持久账本里留下**旧的合法值**（reviewer 的 B2/B3）。
        if (opts.observationsWriteBrokenFrom != null && ref.key === 'observations') {
          observationsWrites += 1
          if (observationsWrites >= opts.observationsWriteBrokenFrom) throw new Error('写 observations 被这个场景打断（第 N 次起）')
        } else if (ref.key === 'observations') {
          observationsWrites += 1
        }
        store.set(ref.key, value)
        version += 1
        return { isSet: true, version }
      },
    },
    clock: {
      now: async () => {
        clockCalls += 1
        if (opts.clockThrowsOnce === true && clockCalls === 1) throw new Error('开窗时钟故障（场景注入）')
        return virtual.now
      },
      every: (ms, fn) => {
        timers.push({ ms, fn })
        return { cancel() {} }
      },
      after: (ms, fn) => {
        const timer = {
          dueAt: virtual.now + ms,
          fn,
          cancelled: false,
          cancel() {
            timer.cancelled = true
          },
        }
        timeouts.push(timer)
        return timer
      },
    },
    session: {
      cwd: async () => {
        if (opts.cwdThrows) throw new Error('cwd 拿不到')
        return cwd
      },
      root: async () => {
        if (opts.rootThrows) throw new Error('root 拿不到')
        return opts.root ?? cwd
      },
    },
    // `noLink`：模拟「这个表面没有 `Link` 这个元素」（`Elements[surface]` 里没有它）。
    // 元素表是按表面给的，mod 不能假定一定有 ⇒ 必须有纯文本兜底。
    ui: {
      resolve: () => ({
        Box: mk('Box'),
        Text: mk('Text'),
        Button: mk('Button'),
        ...(opts.noLink ? {} : { Link: mk('Link') }),
      }),
    },
  }

  return {
    $: dollar,
    store,
    timers,
    requests,
    files,
    /** 场景选项本体：测试可以在中途改它（例如"恢复写账本"= 把 `observationsWriteBrokenFrom` 拨大）。 */
    opts,
    deferred,
    virtual,
    /** 最近一次响应体里的记录数（见 `served` 的注释）。 */
    get responseJobs() {
      return served.lastJobs
    },
    /** 场景自己改写 `$.http.fetch` 时，用它登记响应体（否则合取断言的另一半会悬空）。 */
    noteServed,
    /** 推进虚拟时钟，并烧掉到期的 `after` 定时器。 */
    advance(ms) {
      virtual.now += ms
      for (const timer of [...timeouts]) {
        if (!timer.cancelled && timer.dueAt <= virtual.now) {
          timer.cancelled = true
          timer.fn()
        }
      }
    },
  }
}

// ─────────────────────────── 4. 契约 fixture ───────────────────────────

const STAGES = ['submit', 'sync', 'queue', 'build', 'artifact']
/** 让 `current` 段是 current、它之前的 done、之后 pending；耗时按 durations 给。 */
const stepsOf = (current, durations) => {
  const at = STAGES.indexOf(current)
  return STAGES.map((key, i) => ({
    key,
    state: i < at ? 'done' : i === at ? 'current' : 'pending',
    // ⚠️ 括号不能省：`a ?? b ? c : d` 在 JS 里是 `(a ?? b) ? c : d`。
    durationMs: durations?.[key] ?? (i <= at ? (i + 1) * 1000 : null),
  }))
}
/** 读快照失败时服务端把五段全置 pending、耗时全 null、stage 置 null。 */
const blindSteps = () => STAGES.map((key) => ({ key, state: 'pending', durationMs: null }))

const BASE_JOB = {
  runId: 'sess_1791429073844_69381',
  jobId: 'job_KqkvQ2fBM2L6',
  pending: false,
  status: 'syncing',
  project: 'acme_android',
  command: ['./gradlew', ':main:assembleCommonDebug', '--no-daemon'],
  runner: 'runner-pool-2-forge-a',
  startedAtMs: 1791429079689,
  lastEventAtMs: 1791429136000,
  lifecycle: 'observing',
  stage: 'sync',
  steps: stepsOf('sync'),
  sync: null,
  syncFinal: null,
  queue: null,
  pull: null,
  lastLog: null,
  terminal: null,
  availability: 'ok',
  reason: null,
  stale: false,
  unknownStatus: false,
}
const job = (over) => ({ ...BASE_JOB, ...over })
const bodyOf = (jobs, asOfMs = 1791429136000) => JSON.stringify({ apiVersion: 1, asOfMs, jobs })
const OK = (jobs, asOfMs) => ({ status: 200, text: bodyOf(Array.isArray(jobs) ? jobs : [jobs], asOfMs) })

/** 同步采样（契约里 phase/bytesSent/bytesTotal/elapsedMs 非空）。 */
const syncSample = (phase, over = {}) => ({
  phase,
  bytesSent: 0,
  bytesTotal: 0,
  throughputBytesPerSecond: null,
  etaMs: null,
  elapsedMs: 21000,
  ...over,
})

/** 本工程的 `.forge/config.toml`（根级 `name` 是工程闸门的期望值）。 */
const projectConfig = (name) => `name = "${name}"\nmanager_url = "https://forge.example"\n`

// ─────────────────────────── 5. 跑一个场景 ───────────────────────────

let caseSeq = 0
const totals = { pass: 0, fail: 0 }
const failedCases = []

function check(ctx, ok, what) {
  if (ok) {
    totals.pass += 1
    console.log(`  ✔ ${what}`)
  } else {
    totals.fail += 1
    failedCases.push(`${ctx.name}：${what}`)
    console.log(`  ✘ ${what}`)
  }
}

async function loadRegister() {
  const mod = await import(`${MUTATION ? MUTANT : ENTRY}?case=${caseSeq++}`)
  const hooks = []
  mod.register((name, a, b) => {
    hooks.push({ name, matcher: b ? a : null, hook: b ?? a })
    return { catch() {} }
  })
  return hooks
}

/** 每帧都直接用当前 `$.state` 画一次（假引擎里没有订阅，重画由场景自己驱动）。 */
async function draw(hooks, engine, columns, maxRows) {
  const reg = hooks.find((one) => one.name === 'ui.render')
  if (reg == null) throw new Error('插件没有注册 ui.render')
  const ev = { ...BAND_EVENT, props: { ...BAND_EVENT.props, ...(columns != null ? { bodyColumns: columns } : {}), ...(maxRows != null ? { maxRows } : {}) } }
  const out = await reg.hook(engine.$, ev, () => null)
  return toLines(out)
}

/** 跑一帧轮询（`$.clock.every` 装的那个定时器）。 */
async function beat(engine, index = 0) {
  const timer = engine.timers[index]
  if (timer == null) throw new Error('插件没有装上轮询定时器')
  timer.fn()
  for (let i = 0; i < 8; i++) await Promise.resolve()
  await new Promise((resolve) => setTimeout(resolve, 5))
}

/**
 * 模拟本会话执行一条 Bash 命令（`tool.call` 的派发）。
 *
 * `next` 由调用方通过 `release()` 放行 —— 窗口的开关就挂在它的前后（见 register.tsx 的文件头）。
 */
function bash(engine, hooks, command = 'forge run') {
  const reg = hooks.find((one) => one.name === 'tool.call')
  if (reg == null) throw new Error('插件没有注册 tool.call')
  let release
  const gate = new Promise((resolve) => {
    release = resolve
  })
  // 🔴 `next` 的**调用次数**是一条判据：`tool.call` 的语义是"链下面没人应答时由本钩子作答"
  // ⇒ 不调 `next` 等于把用户这条 Bash 拦下。探针场景会断言它恰好是 1。
  const state = { nextCalls: 0, thrown: undefined }
  const promise = reg
    .hook(engine.$, { tool: 'Bash', tool_use_id: 'toolu_smoke', command }, async () => {
      state.nextCalls += 1
      await gate
      return { result: {} }
    })
    .catch((err) => {
      state.thrown = err
    })
  return { matcher: reg.matcher, release, promise, get nextCalls() { return state.nextCalls }, get thrown() { return state.thrown } }
}

/** 让挂起的微任务/定时器跑完（钩子是异步的，断言前得给它一拍）。 */
const settle = () => new Promise((resolve) => setTimeout(resolve, 10))

async function runCase(spec) {
  const ctx = { name: spec.name, engine: null, hooks: null }
  console.log(`\n══════ ${spec.name} ══════`)

  const engine = makeEngine(spec.engine ?? {})
  ctx.engine = engine
  const hooks = await loadRegister()
  ctx.hooks = hooks
  ctx.beat = () => beat(engine)
  // 热重载场景用：新模块实例的 ticker 是**追加**在 `engine.timers` 末尾的那一个。
  ctx.beatLatest = () => beat(engine, engine.timers.length - 1)
  // ⚠ 用 `ctx.hooks` 而不是闭包里的 `hooks`：热重载场景会换掉这一份。
  ctx.draw = (columns) => draw(ctx.hooks, engine, columns ?? spec.columns, spec.maxRows)
  ctx.reload = async () => {
    const next = await loadRegister()
    ctx.hooks = next
    return next
  }

  // 第一帧：装上 ticker（并暴露「空态也让位」这件事）。
  await ctx.draw()

  const launch = spec.launch === false ? null : bash(engine, hooks, spec.command)
  if (spec.assertMatcher !== false && launch != null) {
    check(ctx, JSON.stringify(launch.matcher) === JSON.stringify({ tool: 'Bash' }), 'tool.call 挂在 { tool: "Bash" } 上')
  }

  if (spec.body != null) {
    await spec.body(ctx, launch)
  } else {
    for (let i = 0; i < (spec.ticks ?? 1); i++) await beat(engine)
    if (launch != null) {
      launch.release()
      await launch.promise
      if (spec.afterRelease != null) await spec.afterRelease(ctx)
    }
    const lines = await ctx.draw()
    report(ctx, lines, spec)
  }

  if (process.env.DEBUG_SMOKE) {
    console.log(`  [debug] requests=${engine.requests.length} snap=${JSON.stringify(engine.store.get('snap'))?.slice(0, 240)}`)
  }
  return ctx
}

function report(ctx, lines, spec) {
  const text = lines.join('\n')
  if (lines.length === 0) console.log('  （band 空着 —— next(e) 让位）')
  else for (const line of lines) console.log(`  │ ${line}`)

  if (spec.empty === true) {
    // 🔴 **合取**：真机上「band 空」有两个同形原因——该不画，或被会话作用域挡了。
    // 只断渲染结果为空，会在作用域逻辑坏掉时假绿（"它根本没进响应"同样得空）。
    // `spec.response` 是**这条场景的响应体里应有几条记录**（`null` = 根本没拿到响应体）。
    if (spec.response != null) {
      check(
        ctx,
        ctx.engine.responseJobs === spec.response,
        `响应里确有 ${spec.response} 条记录（合取的另一半：空不是因为响应也空着）`,
      )
    }
    check(ctx, lines.length === 0, 'band 应当整条空掉')
  }
  for (const need of spec.must ?? []) check(ctx, text.includes(need), `应包含「${need}」`)
  for (const bad of spec.mustNot ?? []) check(ctx, !text.includes(bad), `不应包含「${bad}」`)
  if (spec.border === true && lines.length > 0) {
    check(ctx, lines[0].startsWith('╭') && lines[lines.length - 1].startsWith('╰'), '画了 round 边框（╭ … ╯）')
  }
  if (spec.border === false && lines.length > 0) {
    check(ctx, !text.includes('╭') && !text.includes('│'), '没有画框线（兜底版式）')
  }
}

// ─────────────────────────── 6. 场景表 ───────────────────────────

const CASES = []
const test = (spec) => CASES.push(spec)

// ── ① 既有 7 条（todo 里那 7 条语义）─────────────────────────────────────────

test({
  name: '空闲 · 终态倒计时继续请求，过窗后停止',
  engine: { http: null },
  body: async (ctx, launch) => {
    const finishedAtMs = 1_790_000_000_000
    const done = job({
      lifecycle: 'completed',
      status: 'succeeded',
      stage: 'terminal',
      startedAtMs: finishedAtMs,
      terminal: { outcome: 'success', exitCode: 0, finishedAtMs },
    })
    let asOf = finishedAtMs + 1_000
    ctx.engine.$.http.fetch = async (url, init) => {
      ctx.engine.requests.push({ url, headers: init?.headers })
      ctx.engine.noteServed(bodyOf([done], asOf))
      return { status: 200, ok: true, headers: {}, text: bodyOf([done], asOf) }
    }
    await ctx.beat()
    launch.release()
    await launch.promise
    ctx.engine.advance(60_000)
    asOf = finishedAtMs + 2_000
    await ctx.beat()
    check(ctx, (await ctx.draw()).join('\n').includes('收起'), '关窗后终态卡仍在')
    const during = ctx.engine.requests.length
    check(ctx, during >= 2, '倒计时期间仍请求')
    asOf = finishedAtMs + 20_000
    await ctx.beat()
    const after = ctx.engine.requests.length
    check(ctx, after === during + 1, '过窗那一拍还要请求一次来确认收起')
    await ctx.beat()
    await ctx.beat()
    check(ctx, ctx.engine.requests.length === after, '终态窗口结束后不再请求')
    report(ctx, await ctx.draw(), { name: ctx.name, empty: true })
  },
})

test({
  name: '空闲 · 无跟踪需求不请求，新开窗口后恢复',
  launch: false,
  engine: { http: OK([]) },
  body: async (ctx) => {
    await ctx.beat()
    await ctx.beat()
    check(ctx, ctx.engine.requests.length === 0, '没有窗口、账本、终态卡时不请求')
    const launch = bash(ctx.engine, ctx.hooks, 'forge run')
    await settle()
    await ctx.beat()
    check(ctx, ctx.engine.requests.length >= 1, '新开窗口后恢复 /api/progress')
    launch.release()
    await launch.promise
    report(ctx, await ctx.draw(), { name: ctx.name, empty: true })
  },
})

test({
  name: '空闲 · 未决账本非空、无窗口也要请求',
  launch: false,
  engine: {
    http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })),
    seedState: {
      mine: { jobIds: ['job_KqkvQ2fBM2L6'], observing: ['job_KqkvQ2fBM2L6'] },
      observations: { pending: ['job_KqkvQ2fBM2L6'] },
    },
  },
  body: async (ctx) => {
    await ctx.beat()
    check(ctx, ctx.engine.requests.length === 1, '未决账本要继续向 daemon 对账')
    report(ctx, await ctx.draw(), { name: ctx.name, must: ['job_KqkvQ2fBM2L6'] })
  },
})

test({ name: '无构建（200 空列表）⇒ band 空', engine: { http: OK([]) }, empty: true, response: 0 })

test({
  name: 'observing ⇒ 画进度卡（阶段条 + 信息行 + 日志行）',
  engine: { http: OK(job({ steps: stepsOf('build', { build: 139000 }), stage: 'build', status: 'running' })) },
  border: true,
  must: ['● 构建', '无百分比', '目标 runner-pool-2-forge-a', '构建输出在日志页，这里只有计时'],
})

test({
  name: '终态 ⇒ 含「N 秒后收起」，且 N 随服务端 asOfMs 递减',
  engine: { http: null },
  body: async (ctx) => {
    const finishedAtMs = 1791429136000
    const engine = ctx.engine
    const done = job({ lifecycle: 'completed', status: 'succeeded', stage: 'terminal', terminal: { outcome: 'success', exitCode: 0, finishedAtMs } })
    engine.$.http.fetch = async () => ({ status: 200, ok: true, headers: {}, text: bodyOf([done], finishedAtMs + 1000) })
    await ctx.beat()
    const first = (await ctx.draw()).join('\n')
    check(ctx, first.includes('9 秒后收起'), '首帧写「9 秒后收起」')
    engine.$.http.fetch = async () => ({ status: 200, ok: true, headers: {}, text: bodyOf([done], finishedAtMs + 4000) })
    await ctx.beat()
    const second = (await ctx.draw()).join('\n')
    check(ctx, second.includes('6 秒后收起'), '4 秒后写「6 秒后收起」（递减 ⇒ 倒计时方向对）')
    check(ctx, second.includes('构建成功'), '终态结论来自 status=succeeded')
  },
})

test({
  name: 'unknown + missing（本机残留）⇒ 不画',
  engine: { http: OK(job({ lifecycle: 'unknown', stage: null, steps: blindSteps(), availability: 'missing', reason: 'No such file or directory' })) },
  empty: true,
  response: 1,
})

test({
  name: 'unknown + unsupported ⇒ 要画（真故障，可操作）',
  engine: { http: OK(job({ lifecycle: 'unknown', stage: null, steps: blindSteps(), availability: 'unsupported', reason: '进度快照版本不支持' })) },
  must: ['版本本客户端不认识'],
  mustNot: ['进程比当前客户端旧'],
})

test({
  name: 'unknown + unreadable ⇒ 要画（真故障）',
  engine: { http: OK(job({ lifecycle: 'unknown', stage: null, steps: blindSteps(), availability: 'unreadable', reason: 'stream did not contain valid UTF-8' })) },
  must: ['快照损坏'],
})

test({
  name: 'stopped ⇒ 不画',
  engine: { http: OK(job({ lifecycle: 'stopped', status: 'running', reason: '本地观察已停止；不代表远端失败' })) },
  empty: true,
  response: 1,
})

test({
  name: '表外 lifecycle（契约漂移）⇒ 可见报错，不静默丢',
  engine: { http: OK(job({ lifecycle: 'reticulating' })) },
  must: ['不认识的 lifecycle', 'reticulating'],
})

test({
  name: '终态出了 10 秒窗口 ⇒ 不画',
  engine: { http: OK(job({ lifecycle: 'completed', status: 'succeeded', stage: 'terminal', terminal: { outcome: 'success', exitCode: 0, finishedAtMs: 1791429100000 } })) },
  empty: true,
  response: 1,
})

// ── ② 本轮新增：会话作用域 ─────────────────────────────────────────────────

const SESSION_SCOPE_RESPONSE = OK(job({ steps: stepsOf('sync', { sync: 298000 }) }))
test({
  name: '作用域 · observing 响应有 1 条但本会话无开窗且无钉住 ⇒ 不请求、band 空',
  launch: false,
  engine: { http: SESSION_SCOPE_RESPONSE },
  body: async (ctx) => {
    await ctx.beat()
    await ctx.beat()
    check(ctx, ctx.engine.requests.length === 0, '无窗口、无未决账本时不发 /api/progress')
    report(ctx, await ctx.draw(), { name: ctx.name, empty: true })
  },
})
test({
  name: '作用域 · 同响应、本会话无开窗但已钉住 ⇒ 画（串会话负例的正对照）',
  launch: false,
  engine: { http: SESSION_SCOPE_RESPONSE, seedState: { mine: { jobIds: ['job_KqkvQ2fBM2L6'], observing: ['job_KqkvQ2fBM2L6'] }, observations: { pending: ['job_KqkvQ2fBM2L6'] } } },
  must: ['job_KqkvQ2fBM2L6'],
  mustNot: ['未能确认发起方'],
})

test({
  name: '作用域 · 窗口期内钉住 ⇒ 窗口关掉 + 时间推进后仍画',
  engine: { http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })) },
  afterRelease: async (ctx) => {
    // 命令返回后还留 30 秒宽限；再推 60 秒，窗口一定关了。
    ctx.engine.advance(60_000)
    await ctx.beat()
    await ctx.beat()
  },
  must: ['job_KqkvQ2fBM2L6'],
})

test({
  name: '作用域 · 工程闸门：窗口内工程对不上的构建不钉、不画',
  engine: {
    http: OK(job({ project: 'acme_iOS', steps: stepsOf('sync', { sync: 298000 }) })),
    projectName: 'acme_android',
  },
  empty: true,
  response: 1,
})

test({
  name: '作用域 · 读不到 .forge/config.toml 时不做工程闸门（只按窗口钉）',
  engine: {
    http: OK(job({ project: 'acme_iOS', steps: stepsOf('sync', { sync: 298000 }) })),
  },
  must: ['job_KqkvQ2fBM2L6'],
})

// ── ②b 独立复核（reviewer-gpt，2026-10-09）探针复现的四条，逐条变成断言 ──────────

test({
  // 探针①：**合法写法漏匹配**。`--x 90`（空格分隔的值）原来不匹配，而 `--x=90` 匹配
  // ⇒ 那条真实构建永远进不了 mine、band 空着。两种写法都要钉。
  name: '作用域 · flag 与值空格分隔的写法也要认（--x 90 run）',
  command: 'forge --wait-timeout 90 run',
  engine: { http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })) },
  must: ['job_KqkvQ2fBM2L6'],
})

test({
  name: '作用域 · flag 与值等号分隔的写法也要认（--x=90 run）',
  command: 'forge --wait-timeout=90 run',
  engine: { http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })) },
  must: ['job_KqkvQ2fBM2L6'],
})

test({
  // 放宽正则时**不能**顺手放宽成「任何 forge 命令」：`forge build`（没有 run）不是发起构建。
  // 没有它，把正则写成 /forge\s+/ 也会全绿。
  name: '作用域 · 非 run 的 forge 命令不开窗（负对照：放宽 flag 形态不等于全收）',
  command: 'forge build :app:assembleDebug',
  engine: { http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })) },
  body: async (ctx, launch) => {
    await ctx.beat()
    launch.release()
    await launch.promise
    check(ctx, ctx.engine.requests.length === 0, '不是 forge run 就不发进度请求')
    report(ctx, await ctx.draw(), { name: ctx.name, empty: true })
  },
})

test({
  // 探针②：`mine` 被污染（jobIds 是数字）时旧实现**静默返回空集合** ⇒ snap=null、无任何标注
  // ⇒ 违反「兜底不静默空」。
  //
  // 🔴 2026-10-15 判据**收紧**（不是放松）：旧版要求「回退整机最新那条」⇒ 断言「**必须出现**
  // `job_KqkvQ2fBM2L6`」；那正是要修的错（把别人的构建冒充成本会话的）。新版改成：
  // 本会话维度的故障卡**必须出现**，而那条 job **不许出现**。
  name: '作用域 · mine 被污染 ⇒ 画本会话维度的故障卡（不冒充整机那条、也不静默空）',
  engine: {
    http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })),
    seedState: { mine: { jobIds: 42 } },
  },
  must: ['作用域状态读不懂'],
  mustNot: ['job_KqkvQ2fBM2L6', '未能确认发起方'],
})
test({
  // 🔴 反向半（reviewer/tar 口径）：读坏**不构成活动证据**。没有独立活动证据（窗口开着）时
  // 必须**静默** —— 干净会话的状态读坏不该弹卡，更不许扩权认领整机任何 job。
  // ⚠ 这条**没有** `response` 合取：这条路径在**发请求之前**就返回了（连 ui.json 都没读），
  //    `noteServed` 记不到东西 ⇒ 用 response 断会假红。
  name: '作用域 · mine 读坏 + 无窗口（无独立活动证据）⇒ 静默，不画诊断也不冒充整机',
  launch: false,
  engine: {
    http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })),
    seedState: { mine: { jobIds: 42 } },
  },
  empty: true,
})

test({
  // 探针③（最严重）：开窗那一步抛错时旧实现 **next 调用 0 次**、异常外抛 ⇒ **用户的 Bash
  // 命令被吞掉**（链下面没人应答时由本钩子作答）。
  //
  // 🔴 这条断言的两半**都没放松**：`next(e)` 恰好 1 次 + 异常不许外抛仍然是硬判据（开窗现在
  // 由 `nowMsOrNull` 吞掉时钟失败，这条不变量成了结构性的）；变的是**画面**——旧版要求
  // 「回退整机最新 + 未能确认发起方」，新版要求「本会话维度的故障卡，且不出现那条 job」。
  name: '作用域 · 开窗抛错时必须照样放行 Bash（next 恰好 1 次）+ 画本会话维度的故障卡',
  engine: {
    http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })),
    clockThrowsOnce: true,
  },
  body: async (ctx, launch) => {
    launch.release()
    await settle()
    check(ctx, launch.nextCalls === 1, `开窗抛错时 next(e) 恰好被调用 1 次（实际 ${launch.nextCalls}）——不调等于把用户的命令吞掉`)
    check(ctx, launch.thrown === undefined, `钩子不许把异常外抛给引擎（实际：${launch.thrown?.message ?? '无'}）`)
    await ctx.beat()
    report(ctx, await ctx.draw(), { name: ctx.name, must: ['作用域探测失败'], mustNot: ['job_KqkvQ2fBM2L6', '未能确认发起方'] })
  },
})

test({
  // 探针④：**误认边界**。窗口打开时，响应里躺着**同工程、早于我开窗时刻**的他人 job
  // （另一个终端手跑 / AS 插件发起）⇒ 旧实现把它钉进 mine 并一直显示。
  // 这条刻意让工程名与 `.forge/config.toml` 的 name **一致**：这样唯一能挡住它的就是时间闸门，
  // 工程闸门挡不住（否则这条测的是另一堵墙）。
  name: '作用域 · 时间闸门：早于开窗时刻的同工程他人构建不钉、不画',
  engine: {
    http: OK(job({ jobId: 'other_session_job', runId: 'other_run', startedAtMs: 1_789_999_880_000, steps: stepsOf('sync', { sync: 298000 }) })),
    projectName: 'acme_android',
  },
  empty: true,
  response: 1,
})

test({
  // 时间闸门的**正对照**：同工程、开窗之后开始的记录照常钉住并显示。
  // 没有它，把闸门写成「同工程一律不钉」也会让上一条绿。
  name: '作用域 · 时间闸门正对照：同工程且开窗之后开始的记录照常画',
  engine: {
    http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })),
    projectName: 'acme_android',
  },
  must: ['job_KqkvQ2fBM2L6'],
})

test({
  // 🔴 `mine` **跨热重载存活是引擎契约**（reload 时模块变量重置、`$.state` 保留）——
  // 所以它必须落在 `$.state` 里，不能是模块级变量。这条场景真的**重新 import 一次模块**
  // （模块级的窗口/指纹全丢），然后断言：那条 job 仍然被认。
  // 为什么值得单独钉：一条排队的构建可能钉住之后还要跑几十分钟，热重载丢一次就再也不认它
  // ⇒ 表现是「band 中途空掉」，而它与「构建结束了」在这一屏上同形。
  name: '作用域 · 热重载后仍认钉住的 job（mine 落 $.state，不是模块变量）',
  engine: { http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })) },
  body: async (ctx, launch) => {
    await ctx.beat()
    launch.release()
    await launch.promise
    const pinned = ctx.engine.store.get('mine')?.jobIds ?? []
    check(ctx, pinned.includes('job_KqkvQ2fBM2L6'), '钉住的 jobId 真的落进了 $.state.mine')

    await ctx.reload() // 热重载：模块级状态（窗口、指纹、ticker）全丢，$.state 留着
    await ctx.draw()
    ctx.engine.advance(60_000) // 就算窗口真的关过，新模块也根本没有窗口
    await ctx.beatLatest()
    report(ctx, await ctx.draw(), { name: ctx.name, must: ['job_KqkvQ2fBM2L6'] })
  },
})

test({
  // 无窗口、无未决账本：请求发不出去，写 mine 这条分支根本进不去。
  // 名字不能再叫「写 mine 失败」——那条负例在下面「窗口开着 ⇒ 画本会话故障卡」。
  // 这里只钉空闲早退：请求数变成非 0 就红。
  name: '作用域 · 无活动不发请求 ⇒ 静默，且不会去写 mine',
  launch: false,
  engine: {
    http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })),
    seedState: { mine: { jobIds: ['job_KqkvQ2fBM2L6'], observing: [] } },
  },
  body: async (ctx) => {
    await ctx.beat()
    check(ctx, ctx.engine.requests.length === 0, '无活动不发请求，也就不会去写 mine')
    check(ctx, JSON.stringify(ctx.engine.store.get('mine')) === JSON.stringify({ jobIds: ['job_KqkvQ2fBM2L6'], observing: [] }), 'mine 保持种子值，没有被这一拍写过')
    report(ctx, await ctx.draw(), { name: ctx.name, empty: true })
  },
})
test({
  name: '作用域 · 写 mine 失败 ⇒ 画本会话维度的故障卡，不冒充整机那条',
  // 探测只在**窗口开着**时才真的去写 `mine`（写失败就是这一条）⇒ 本场景走正常的「本会话起了
  // 一条 forge run」。写失败后画本会话维度的卡并**停在那里**，**不许**退回整机最新那条。
  engine: { http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })), mineWriteBroken: true },
  must: ['作用域探测失败'],
  mustNot: ['job_KqkvQ2fBM2L6', '未能确认发起方'],
})

// ── ②c 命令识别：执行 vs 文本引用（2026-10-15）───────────────────────────────
//
// 🔴 判据：**只有真的执行 `forge run`** 才开窗。旧实现是子串正则（直接 test 整条命令串），
// 下面这些文本引用/子串**全都会开窗**，把别人的 observing 构建钉进本会话并一直画
// （复现与证据见 /tmp/forge-band-investigation.Uw2M2i/results.json）。
//
// 这些写法不开窗。空闲早退连请求都不发；`mine` 里也不许出现 id。
// 请求数变成非 0，就说明被误认成了一次发起。

for (const command of [
  'echo "forge run"',
  'echo forge run',
  "grep 'forge run' README.md",
  "git log --grep='forge run'",
  "cat <<'EOF'\nforge run\nEOF",
  'forge runner',
  'ls # forge run',
  // 引号里的分隔符**不是**分隔符：整串是 echo 的一个参数，不构成可执行的 `forge run`。
  "echo '; forge run'",
  // **函数定义不执行函数体**：定义 `f` 不等于跑了 `forge run`。
  'f() { forge run; }',
  // arity 反例：未知 flag 后面的 `run` 是**它的值**，真实 CLI 会拒绝这条、构建压根没提交
  // ⇒ 判据保守假设未知 flag 吃掉一个值（方向朝"少认"）。
  'forge --output run',
  // `--help` / `--version` 是 clap 自己短路的 flag，打完就退出 ⇒ 不是一次构建发起。
  'forge --help run',
  'forge --version run',
  // 紧跟在 `run` 后面的 help 也是 clap 自己吃掉的（run 之后本来就该是远端命令）。
  'forge run --help',
]) {
  test({
    name: `命令识别 · 文本引用不算发起（${JSON.stringify(command)}）⇒ band 空且不钉`,
    command,
    engine: { http: SESSION_SCOPE_RESPONSE },
    body: async (ctx, launch) => {
      await ctx.beat()
      launch.release()
      await launch.promise
      check(ctx, ctx.engine.requests.length === 0, '文本引用不开窗，也不发进度请求')
      check(ctx, (ctx.engine.store.get('mine')?.jobIds?.length ?? 0) === 0, '没有把这条记录钉进 $.state.mine')
      report(ctx, await ctx.draw(), { name: ctx.name, empty: true })
    },
  })
}

// 正对照：真的执行 `forge run` 的几种写法都要认（否则「一律不认」也能让上面全绿）。
for (const command of [
  'cd /proj && forge run :app:assembleDebug',
  'FORGE_HOME=/tmp/x forge run',
  'time forge run',
  'echo hi; forge run',
  'echo $(forge run)',
  'forge run > /tmp/forge-out.log',
  // 多空格（`run` 与 `forge` 之间不只一个空格）。
  'forge  run',
  // 命令组：`{ …; }` **会**执行，与上面的函数定义正好是反例对。
  '{ forge run; }',
  // flag 的值是**独立 token**：`ndjson` 不是子命令，不能被当成 run 的位置。
  'forge --output ndjson run',
  // ⚠ 上面那条用的是**未知** flag ⇒ 判据保守假设它吃掉一个值。`--output ndjson run printf ok`
  //   里 `ndjson` 是被吃掉的值、`printf ok` 是远端命令 —— 真写法。
  'forge --output ndjson run printf ok',
  // SKILL.md 明文推荐的真写法：**无值 flag 写在 run 前面**。arity 来自 skill 的 flag 表。
  'forge --replace run ./gradlew :app:assembleDebug',
  'forge --no-pull run xcodebuild -workspace x.xcworkspace',
  // heredoc **开在 forge 那一行**上：命令行本身是真的 forge run，只有正文要丢。
  "forge run > /tmp/out <<EOF\necho hi\nEOF",
  // 反例的对照：`--help` 出现在**远端命令之后** ⇒ 它属于远端 argv（gradle/xcodebuild 的参数），
  // 这条**仍是**构建。
  'forge run ./gradlew :app:assembleDebug --help',
  // 🔴 `--` 分隔符的边界（2026-10-15 leader 要求界定）：`--` 只终止 **forge 自己**的 flag 解析，
  //   它之后的 token 全是**远端 argv**，一律不许当成 forge 的 flag 而不认这次构建。
  //   与负例 `forge run --help` 正相反 —— 那条的 `--help` 紧跟在 `run` 后、被 clap 自己吃掉。
  "forge run -- sh -lc 'echo hi'",
  'forge run -- ./gradlew :app:assembleDebug --help',
]) {
  test({
    name: `命令识别 · 正对照：${JSON.stringify(command)} 确在执行 ⇒ 画`,
    command,
    engine: { http: SESSION_SCOPE_RESPONSE },
    must: ['job_KqkvQ2fBM2L6'],
  })
}

// ── ③ 本轮新增：版式 / 深链 / 日志行 ─────────────────────────────────────────

test({
  name: '版式 · 兜底（FORGE_BAND_NO_BORDER=1）⇒ 不画框线，整块内缩',
  engine: { http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })), noBorder: true },
  border: false,
  must: ['forge · acme_android'],
})

test({
  name: '深链 · 宽终端把 job id 画成 Link（[id](href)）',
  columns: 110,
  engine: { http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })) },
  must: ['[job_KqkvQ2fBM2L6](http://127.0.0.1:7998/?t=' + TOKEN + '&job=job_KqkvQ2fBM2L6)'],
})

test({
  // `Link` 的**三种降级**要分开覆盖（`LinkProps` 的注释 + 元素表 reference.md:126）：
  //   ① 表面不支持 OSC 8 ⇒ 引擎画「文本 + dim 的 URL」（**引擎侧**，本 harness 观察不到，见 README）；
  //   ② 空间不足 ⇒ **整条 Link 不画**（不是截断）⇒ mod 必须自己先退成纯文本，否则 job id 一起没了；
  //   ③ href 为空 ⇒ 引擎把文本平画 —— mod 这一侧对应的是「还没有 jobId，没有 href 可给」。
  // 这条是 ②。
  name: '深链 · 窄终端（bodyColumns=46）退成纯文本，不许把 job id 带走（降级②：空间不足）',
  columns: 46,
  engine: { http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })) },
  must: ['job_KqkvQ2fBM2L6'],
  mustNot: ['[job_KqkvQ2fBM2L6]('],
})

test({
  // 降级①的对偶：元素表里**根本没有 `Link`**（按表面给表，mod 不能假定一定有）
  // ⇒ 画纯文本，job id 一个字都不许少。
  name: '深链 · 表面没有 Link 元素 ⇒ 退成纯文本（降级①的对偶：不能假定表里有它）',
  engine: { http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })), noLink: true },
  must: ['job_KqkvQ2fBM2L6', '目标 runner-pool-2-forge-a'],
  mustNot: ['[job_KqkvQ2fBM2L6]('],
})

test({
  // 降级③：提交阶段还没有 jobId ⇒ 没有 href 可给，画 runId 纯文本，**不编一个链接**。
  name: '深链 · 还没有 jobId（提交阶段）⇒ 画 runId 纯文本，不编链接（降级③：没有 href）',
  engine: { http: OK(job({ jobId: null, pending: true, status: null, stage: 'submit', runner: null, steps: stepsOf('submit', { submit: 2000 }) })) },
  must: ['sess_1791429073844_69381', '（未提交）'],
  mustNot: [']('],
})

test({
  name: '日志行 · 有 lastLog 就画它，没有就保留原话',
  engine: { http: OK(job({ stage: 'build', status: 'running', steps: stepsOf('build'), lastLog: { line: '> Task :app:compileDebugKotlin', atMs: 1791429136000, seq: 2401, source: 'runner', stream: 'stdout' } })) },
  must: ['> Task :app:compileDebugKotlin'],
  mustNot: ['构建输出在日志页'],
})

const LOG_TAIL = [1, 2, 3].map((n) => ({ line: 'band-log-' + n, atMs: 1791429136000 + n, source: 'runner', stream: 'stdout' }))
for (const plain of [false, true]) {
  test({
    name: '日志尾部 · maxRows=8 三行按时间顺序、最新在底（' + (plain ? '无框兜底' : '带框') + '）',
    maxRows: 8,
    engine: { noBorder: plain, http: OK(job({ stage: 'build', status: 'running', steps: stepsOf('build'), lastLogs: LOG_TAIL })) },
    must: ['band-log-1', 'band-log-2', 'band-log-3'],
    afterRelease: async (ctx) => {
      const lines = (await ctx.draw()).filter((line) => /band-log-[123]/.test(line))
      check(ctx, lines.length === 3, '实际渲染三条独立日志行')
      check(ctx, lines[0]?.includes('band-log-1') && lines[1]?.includes('band-log-2') && lines[2]?.includes('band-log-3'), 'tail 顺序正确，最新在底')
    },
  })
}
test({
  name: '日志尾部 · maxRows=6 只显示最新一行',
  maxRows: 6,
  engine: { http: OK(job({ stage: 'build', status: 'running', steps: stepsOf('build'), lastLogs: LOG_TAIL })) },
  must: ['band-log-3'],
  mustNot: ['band-log-1', 'band-log-2'],
  afterRelease: async (ctx) => check(ctx, (await ctx.draw()).filter((line) => /band-log-[123]/.test(line)).length === 1, '高度不足实际只有一条日志行'),
})
test({
  name: '日志尾部 · lastLogs 缺失时回退 lastLog 一行，不炸旧 daemon',
  maxRows: 8,
  engine: { http: OK(job({ stage: 'build', status: 'running', steps: stepsOf('build'), lastLog: { ...LOG_TAIL[2], seq: 9 } })) },
  must: ['band-log-3'],
  mustNot: ['band-log-1', 'band-log-2', '构建输出在日志页'],
  afterRelease: async (ctx) => check(ctx, (await ctx.draw()).filter((line) => /band-log-[123]/.test(line)).length === 1, '旧 daemon 回退实际只有一条日志行'),
})
test({
  name: '日志尾部 · lastLogs 空数组优先于旧 lastLog，保留无日志原话',
  maxRows: 8,
  engine: { http: OK(job({ stage: 'build', status: 'running', steps: stepsOf('build'), lastLogs: [], lastLog: { ...LOG_TAIL[2], seq: 9 } })) },
  must: ['构建输出在日志页，这里只有计时'],
  mustNot: ['band-log-3'],
})

// 诊断 footer 是实际占行的一部分，不能挤掉同槽位原本能完整显示的内容。
// ⚠ 两条诊断都取**卡片自己带出来的**（`stale` / `unknownStatus`）——旧的第二条用 `scopeUnknown`
//    兜底标注，那条路径 2026-10-15 已随「不冒充整机最新那条」一起删掉（见作用域那组）。
for (const diagnostic of ['stale', 'unknownStatus']) {
  for (const maxRows of [8, 9]) {
    const three = maxRows === 9
    const flag = diagnostic === 'stale' ? { stale: true } : { status: 'quantum_superposition', unknownStatus: true }
    test({
      name: '日志预算 · slot=' + maxRows + ' + ' + diagnostic + ' ⇒ ' + (three ? '三行' : '一行') + '且诊断同屏',
      maxRows,
      engine: { http: OK(job({ stage: 'build', status: 'running', ...flag, steps: stepsOf('build'), lastLogs: LOG_TAIL })) },
      must: ['band-log-3', diagnostic === 'stale' ? '服务端判的 stale' : 'unknownStatus'],
      mustNot: three ? [] : ['band-log-1', 'band-log-2'],
      afterRelease: async (ctx) => {
        const lines = await ctx.draw()
        check(ctx, lines.filter((line) => /band-log-[123]/.test(line)).length === (three ? 3 : 1), '诊断后日志行数符合真实剩余预算')
        check(ctx, lines.length <= maxRows, '日志与诊断总行数没有超过 maxRows')
        check(ctx, lines.filter((line) => /band-log-[123]/.test(line)).at(-1)?.includes('band-log-3'), '有诊断时最新日志仍在底部')
      },
    })
  }
}
test({
  name: '日志预算 · slot=9 + stale 与 unknownStatus 两条诊断 ⇒ 一行且都可见',
  maxRows: 9,
  engine: { http: OK(job({ stage: 'build', status: 'quantum_superposition', unknownStatus: true, stale: true, steps: stepsOf('build'), lastLogs: LOG_TAIL })) },
  must: ['band-log-3', '服务端判的 stale', 'unknownStatus'],
  mustNot: ['band-log-1', 'band-log-2'],
  afterRelease: async (ctx) => check(ctx, (await ctx.draw()).length <= 9, '多诊断逐条扣预算，整卡没有越过九行'),
})
test({
  name: '日志预算 · 无框实际固定三行，slot=6 可完整放三日志',
  maxRows: 6,
  engine: { noBorder: true, http: OK(job({ stage: 'build', status: 'running', steps: stepsOf('build'), lastLogs: LOG_TAIL })) },
  must: ['band-log-1', 'band-log-2', 'band-log-3'],
  afterRelease: async (ctx) => check(ctx, (await ctx.draw()).length <= 6, '无框实际总行数不超过六行'),
})

// 真实 emoji 样本按 code point 都合法；单行日志不许复用错误摘要的 UTF-16 截断。
for (const path of ['lastLogs', 'lastLog']) {
  for (const [sample, line] of [['101字符emoji', 'x' + '😀'.repeat(100)], ['160字符含server省略号', 'x' + '😀'.repeat(158) + '…']]) {
    const log = { line, atMs: 1791429136000, source: 'runner', stream: 'stdout' }
    test({
      name: '日志Unicode · ' + path + ' · ' + sample + ' ⇒ 保真且无孤立代理项',
      maxRows: 8,
      engine: { http: OK(job({ stage: 'build', status: 'running', steps: stepsOf('build'), ...(path === 'lastLogs' ? { lastLogs: [log] } : { lastLogs: null, lastLog: { ...log, seq: 1 } }) })) },
      must: [line],
      afterRelease: async (ctx) => {
        const decoded = ctx.engine.store.get('snap')?.job?.[path === 'lastLogs' ? 'lastLogs' : 'lastLog']
        const actual = path === 'lastLogs' ? decoded?.[0]?.line : decoded?.line
        check(ctx, actual === line, '日志decoder保留服务端完整字符与省略号')
        check(ctx, typeof actual === 'string' && !Array.from(actual).some((char) => { const code = char.codePointAt(0); return code >= 0xd800 && code <= 0xdfff }), '日志decoder没有切出孤立UTF-16代理项')
      },
    })
  }
}

// 根级工程名必须按 TOML 语义解码；无法解析不能冒充不同工程。
for (const [label, config, project] of [
  ['双引号真实配置', 'name = "acme_android"\n', 'acme_android'],
  ['基本串转义', 'name = "acme-app\\u005fandroid"\n', 'acme_android'],
  ['基本串引号与反斜线', 'name = "a\\\"b\\\\c"\n', 'a"b\\c'],
  ['字面串不解义', "name = 'acme-app\\android'\n", 'acme-app\\android'],
  ['缺失 name 不设工程闸门', 'manager_url = "https://forge.example"\n', 'acme_android'],
]) {
  test({
    name: '工程名 TOML · ' + label + ' ⇒ 钉住真 job',
    engine: { cwd: 'virtual-project', files: { 'virtual-project/.forge/config.toml': config }, http: OK(job({ project, steps: stepsOf('sync') })) },
    must: ['job_KqkvQ2fBM2L6'],
    mustNot: ['未能确认发起方'],
    afterRelease: async (ctx) => check(ctx, ctx.engine.store.get('mine')?.jobIds.includes('job_KqkvQ2fBM2L6'), '真实响应 job 已被钉住'),
  })
}
for (const [label, config] of [
  ['多行基本串', 'name = """acme_android"""\n'],
  ['多行字面串', "name = '''acme_android'''\n"],
  ['未知转义', 'name = "acme-app\\qandroid"\n'],
  ['值缺失', 'name = \n'],
]) {
  test({
    // 🔴 判据与上面那组同向：**读不懂的工程配置不等于「这个工程名对不上」**，但也**不许**
    // 退回「整机最新那条」把别人的构建画出来（2026-10-15 收紧）。落点是本会话维度的故障卡。
    name: '工程名 TOML · ' + label + ' ⇒ 画本会话维度的故障卡，不冒充整机那条',
    engine: { cwd: 'virtual-project', files: { 'virtual-project/.forge/config.toml': config }, http: OK(job({ steps: stepsOf('sync') })) },
    must: ['作用域探测失败'],
    mustNot: ['job_KqkvQ2fBM2L6', '未能确认发起方'],
  })
}

// band 自适应速度单位：575 B/s 不能被小数舍入伪装成零。
for (const [speed, label] of [[575, '575 B/s'], [800 * 1024, '800.0 KiB/s'], [2 * 1024 * 1024, '2.00 MiB/s']]) {
  test({
    name: '同步速度单位 · ' + speed + ' B/s ⇒ ' + label,
    engine: { http: OK(job({ sync: syncSample('transferring', { throughputBytesPerSecond: speed }), steps: stepsOf('sync') })) },
    must: [label],
  })
}

// ── ④ 本轮新增：同步速度 / 产物百分比 ───────────────────────────────────────

/**
 * 同步阶段条那一行。**结构定位、不看数字特征**：带「● 同步」（当前段）且带阶段条分隔符
 * `──`。若用数字特征去定位，阶段条重复渲染金额时反而找不到它——那就成了用被检对象
 * 自己证明自己。
 */
const syncStageLine = (lines) => lines.find((line) => line.includes('● 同步') && line.includes('──'))
/** 摘要行候选：带 `已同步` 的行。阶段条的旧格式**不带**这个标签，所以它不能单独当判据。 */
const syncSummaryLines = (lines) => lines.filter((line) => line.includes('已同步'))

/**
 * 「同步阶段数字只画一遍」的主判据（对应 QA 的 M3）。
 *
 * 阶段条在同步期间只允许出现阶段状态，**任何数字都不许有**：金额（KB/MB/GB）、百分比、
 * 速度（B/s、KiB/s、MiB/s）、ETA 全都算。旧格式把 `X / Y · % · 速度 · ETA` 接在阶段条
 * 上时，这一行必然含数字 ⇒ 直接变红；数 `已同步` 前缀则抓不到（旧格式没有那个前缀）。
 */
function checkSyncStageClean(ctx, lines) {
  const stage = syncStageLine(lines)
  check(ctx, stage != null, '同步阶段条行存在（● 同步 + ──）')
  check(ctx, stage != null && !/\d/.test(stage), '同步阶段条行不含任何数字（金额/百分比/速度/ETA）')
}

test({
  name: '同步 · transferring 的 已同步/总量 · 剩余 · % · 速度 · ETA（且只在摘要里出现一次）',
  engine: {
    http: OK(
      job({
        sync: syncSample('transferring', {
          bytesSent: 4345167872,
          bytesTotal: 5345999494,
          throughputBytesPerSecond: 17715036.88,
          etaMs: 56496,
          elapsedMs: 298000,
        }),
        steps: stepsOf('sync', { submit: 500, sync: 298000 }),
      }),
    ),
  },
  must: ['● 同步', '已同步 4.0GB / 5.0GB', '剩余 954MB', '81%', '16.89 MiB/s', 'ETA 56 秒'],
  afterRelease: async (ctx) => {
    const lines = await ctx.draw()
    checkSyncStageClean(ctx, lines)
    const summaries = syncSummaryLines(lines)
    check(ctx, summaries.length === 1, '唯一摘要行带 `已同步`（阶段条旧格式没有这个标签，另配上面那条结构判据）')
    check(ctx, summaries[0]?.includes('已同步 4.0GB / 5.0GB'), '唯一摘要行带已同步/总量')
    check(ctx, summaries[0]?.includes('剩余 954MB'), '唯一摘要行带剩余量')
  },
})

test({
  name: '同步 · transferring 总量为 0 ⇒ 只报已传 + 总量未知，不伪造百分比与剩余',
  engine: { http: OK(job({ sync: syncSample('transferring', { bytesSent: 12 * 1024 * 1024, bytesTotal: 0 }), steps: stepsOf('sync', { submit: 500, sync: 21000 }) })) },
  must: ['已同步 12.0MB', '总量未知'],
  mustNot: ['剩余', '%', '12.0MB /'],
  afterRelease: async (ctx) => {
    const lines = await ctx.draw()
    checkSyncStageClean(ctx, lines)
    const summaries = syncSummaryLines(lines)
    check(ctx, summaries.length === 1, '总量未知时摘要行仍唯一')
    check(ctx, summaries[0]?.includes('已同步 12.0MB') && !summaries[0]?.includes('剩余'), '唯一摘要行只有已传与总量未知')
  },
})

test({
  name: '同步 · 同步阶段即使有 lastLogs 也不显示构建日志，只显示同步摘要',
  maxRows: 8,
  engine: {
    http: OK(
      job({
        sync: syncSample('transferring', { bytesSent: 1024, bytesTotal: 2048, throughputBytesPerSecond: 575 }),
        steps: stepsOf('sync', { submit: 500, sync: 21000 }),
        lastLogs: LOG_TAIL,
      }),
    ),
  },
  must: ['已同步 1.0KB / 2.0KB', '剩余 1.0KB', '50%'],
  mustNot: ['band-log-1', 'band-log-2', 'band-log-3', '构建输出在日志页'],
})

test({
  name: '同步 · 同步阶段只有旧 lastLog 也不显示它',
  maxRows: 8,
  engine: {
    http: OK(
      job({
        sync: null,
        steps: stepsOf('sync', { submit: 500, sync: 21000 }),
        lastLog: { ...LOG_TAIL[2], seq: 9 },
      }),
    ),
  },
  must: ['没有同步采样'],
  mustNot: ['band-log-3', '构建输出在日志页'],
})

test({
  name: '同步 · 进入 build 后 latest 日志照常显示（同步摘要不越界）',
  maxRows: 8,
  engine: { http: OK(job({ stage: 'build', status: 'running', steps: stepsOf('build'), sync: null, syncFinal: { bytesSent: 2560, bytesTotal: 2560, throughputBytesPerSecond: 2_500_000, etaMs: null, elapsedMs: 2085 }, lastLogs: LOG_TAIL })) },
  must: ['✓ 同步', 'band-log-3'],
  mustNot: ['已同步'],
})

test({
  name: '同步 · sync=null 且段已 done ⇒ syncFinal 的最终速度留在同步段标签上',
  engine: {
    http: OK(
      job({
        stage: 'queue',
        status: 'queued',
        sync: null,
        syncFinal: { bytesSent: 2560, bytesTotal: 2560, throughputBytesPerSecond: 2_500_000, etaMs: null, elapsedMs: 2085 },
        queue: { position: 1, scope: 'workspace', etaSeconds: 30 },
        steps: [
          { key: 'submit', state: 'done', durationMs: 290 },
          { key: 'sync', state: 'done', durationMs: 2085 },
          { key: 'queue', state: 'current', durationMs: 1000 },
          { key: 'build', state: 'pending', durationMs: null },
          { key: 'artifact', state: 'pending', durationMs: null },
        ],
      }),
    ),
  },
  must: ['✓ 同步', '2.5KB / 2.5KB', '2.38 MiB/s'],
})

test({
  name: '同步 · done 但 syncFinal=null ⇒ 不拿旧实时采样冒充最终速度',
  engine: { http: OK(job({ stage: 'queue', status: 'queued', sync: syncSample('transferring', { throughputBytesPerSecond: 2_500_000 }), syncFinal: null, steps: stepsOf('queue') })) },
  must: ['✓ 同步'],
  mustNot: ['2.38 MiB/s'],
})

test({
  name: '同步 · done 且最终速度未知 ⇒ 不编造速度',
  engine: { http: OK(job({ stage: 'queue', status: 'queued', syncFinal: { bytesSent: 2560, bytesTotal: 2560, throughputBytesPerSecond: null, etaMs: null, elapsedMs: 2085 }, steps: stepsOf('queue') })) },
  must: ['✓ 同步'],
  mustNot: ['MiB/s', 'KiB/s'],
})

test({
  name: '产物 · full 模式画 已传/总 · % · 速度',
  engine: {
    http: OK(
      job({
        stage: 'artifact',
        status: 'succeeded',
        pull: { index: 0, mode: 'full', bytesReceived: 24_000_000, bytesTotal: 96_000_000, throughputBytesPerSecond: 8_400_000, etaMs: 9000, elapsedMs: 3000 },
        steps: [
          { key: 'submit', state: 'done', durationMs: 500 },
          { key: 'sync', state: 'done', durationMs: 358000 },
          { key: 'queue', state: 'done', durationMs: 0 },
          { key: 'build', state: 'done', durationMs: 139000 },
          { key: 'artifact', state: 'current', durationMs: 7000 },
        ],
      }),
    ),
  },
  must: ['25%', '22.9MB / 91.6MB', '8.01 MiB/s'],
  mustNot: ['无百分比'],
})

test({
  name: '产物 · delta 模式（bytesTotal=null）只画字节 + 差量，不伪造百分比',
  engine: {
    http: OK(
      job({
        stage: 'artifact',
        status: 'succeeded',
        pull: { index: 0, mode: 'delta', bytesReceived: 3_200_000, bytesTotal: null, throughputBytesPerSecond: null, etaMs: null, elapsedMs: 1800 },
        steps: [
          { key: 'submit', state: 'done', durationMs: 500 },
          { key: 'sync', state: 'done', durationMs: 358000 },
          { key: 'queue', state: 'done', durationMs: 0 },
          { key: 'build', state: 'done', durationMs: 139000 },
          { key: 'artifact', state: 'current', durationMs: 7000 },
        ],
      }),
    ),
  },
  must: ['3.1MB', '差量'],
  mustNot: ['%'],
})

test({
  name: '产物 · pull=null ⇒ 保留「无百分比」（不编数字）',
  engine: {
    http: OK(
      job({
        stage: 'artifact',
        status: 'succeeded',
        pull: null,
        steps: [
          { key: 'submit', state: 'done', durationMs: 500 },
          { key: 'sync', state: 'done', durationMs: 358000 },
          { key: 'queue', state: 'done', durationMs: 0 },
          { key: 'build', state: 'done', durationMs: 139000 },
          { key: 'artifact', state: 'current', durationMs: 7000 },
        ],
      }),
    ),
  },
  must: ['无百分比'],
})

// ── ⑤ 收编进来的其余语义（同步三态 / 排队 / 故障分类 / 多构建）─────────────

test({
  name: '同步 · preparing',
  engine: { http: OK(job({ sync: syncSample('preparing', { bytesSent: 0, bytesTotal: 0, elapsedMs: 21000 }), steps: stepsOf('sync', { submit: 500, sync: 21000 }) })) },
  must: ['正在准备同步', '扫描/打包'],
  mustNot: ['已同步', '剩余', '0B', '%'],
})

test({
  name: '同步 · preparing 即使有 lastLogs 也只看扫描/打包，不画构建日志',
  maxRows: 8,
  engine: { http: OK(job({ sync: syncSample('preparing', { elapsedMs: 21000 }), steps: stepsOf('sync', { submit: 500, sync: 21000 }), lastLogs: LOG_TAIL })) },
  must: ['正在准备同步', '扫描/打包'],
  mustNot: ['band-log-1', 'band-log-3', '构建输出在日志页'],
})

test({
  name: '同步 · 无框兜底版式下同步摘要仍是一行、不画框',
  maxRows: 6,
  engine: { noBorder: true, http: OK(job({ sync: syncSample('transferring', { bytesSent: 1024, bytesTotal: 4096, throughputBytesPerSecond: 575 }), steps: stepsOf('sync', { submit: 500, sync: 21000 }) })) },
  border: false,
  must: ['已同步 1.0KB / 4.0KB', '剩余 3.0KB', '25%'],
  mustNot: ['band-log-3'],
  afterRelease: async (ctx) => check(ctx, (await ctx.draw()).length <= 6, '无框同步卡总行数不超过六行'),
})

test({
  name: '同步 · applying 保留「等待 runner 落盘」并给出最终量与剩余 0B',
  engine: { http: OK(job({ sync: syncSample('applying', { bytesSent: 5345999494, bytesTotal: 5345999494, throughputBytesPerSecond: 0, elapsedMs: 355000 }), steps: stepsOf('sync', { submit: 500, sync: 355000 }) })) },
  must: ['等待 runner 落盘', '已同步 5.0GB / 5.0GB', '剩余 0B'],
  afterRelease: async (ctx) => {
    const lines = await ctx.draw()
    checkSyncStageClean(ctx, lines)
    const summaries = syncSummaryLines(lines)
    check(ctx, summaries.length === 1, 'applying 摘要行唯一')
    check(ctx, summaries[0]?.includes('已同步 5.0GB / 5.0GB') && summaries[0]?.includes('剩余 0B'), '唯一摘要行带最终量与剩余 0B')
    // applying 的旧阶段条格式不含金额（只有「等待 runner 落盘 · 传输已完成」），
    // 所以还要单独数这句文案，防止它被画两遍。
    check(ctx, lines.filter((line) => line.includes('等待 runner 落盘')).length === 1, '「等待 runner 落盘」只在摘要里出现一次')
  },
})

test({
  name: '同步 · applying 的 sent 滞后于 total 也不自相矛盾：剩余固定 0B、不画百分比',
  engine: { http: OK(job({ sync: syncSample('applying', { bytesSent: 4 * 1024 * 1024 * 1024, bytesTotal: 5 * 1024 * 1024 * 1024, throughputBytesPerSecond: 0, elapsedMs: 355000 }), steps: stepsOf('sync', { submit: 500, sync: 355000 }) })) },
  must: ['等待 runner 落盘', '已同步 4.0GB / 5.0GB', '剩余 0B'],
  mustNot: ['%', '剩余 1.0GB'],
})

test({
  name: '同步 · applying 总量未知 ⇒ 不编百分比与剩余',
  engine: { http: OK(job({ sync: syncSample('applying', { bytesSent: 5345999494, bytesTotal: 0, throughputBytesPerSecond: 0, elapsedMs: 355000 }), steps: stepsOf('sync', { submit: 500, sync: 355000 }) })) },
  must: ['等待 runner 落盘', '已同步 5.0GB', '总量未知'],
  mustNot: ['剩余', '%'],
})

test({
  name: '同步 · stage=sync 但采样已关闭（sync=null）⇒ 如实说没有采样，不假报 preparing',
  engine: { http: OK(job({ sync: null, steps: stepsOf('sync', { submit: 500, sync: 358000 }) })) },
  must: ['没有同步采样'],
  mustNot: ['正在准备同步', '扫描/打包'],
})

test({
  name: '同步 · 表外 phase ⇒ 原值标出来（不静默显示成传输中）',
  engine: { http: OK(job({ sync: syncSample('rechecking', { bytesSent: 100, bytesTotal: 200, elapsedMs: 5000 }), steps: stepsOf('sync', { submit: 500, sync: 5000 }) })) },
  must: ['rechecking'],
})

test({
  name: '排队 · scope 已知 ⇒ 中文化 + 位次 + ETA',
  engine: { http: OK(job({ status: 'queued', stage: 'queue', queue: { position: 2, scope: 'workspace', etaSeconds: 200 }, steps: stepsOf('queue', { submit: 500, sync: 358000, queue: 3000 }) })) },
  must: ['第 2 位（工作区队列）', 'ETA 3 分 20 秒'],
})

test({
  name: '排队 · 位次拿不到 ⇒ 说未知，不写「前面还有 0 个」',
  engine: { http: OK(job({ status: 'queued', stage: 'queue', queue: { position: null, scope: 'runner', etaSeconds: null }, steps: stepsOf('queue', { submit: 500, sync: 358000, queue: 2000 }) })) },
  must: ['runner 队列'],
  mustNot: ['第 0 位'],
})

test({
  name: 'availability=legacy ⇒ 正常画 + 说明耗时不可得',
  engine: {
    http: OK(
      job({
        availability: 'legacy',
        stage: 'build',
        status: 'running',
        steps: [
          { key: 'submit', state: 'done', durationMs: null },
          { key: 'sync', state: 'done', durationMs: null },
          { key: 'queue', state: 'done', durationMs: null },
          { key: 'build', state: 'current', durationMs: null },
          { key: 'artifact', state: 'pending', durationMs: null },
        ],
      }),
    ),
  },
  must: ['未记录的分段耗时显示为 —'],
})

test({
  name: 'stale=true（服务端判的）⇒ ⚠ 行',
  engine: { http: OK(job({ stale: true, steps: stepsOf('sync', { sync: 298000 }) })) },
  must: ['stale'],
})

test({
  name: 'unknownStatus=true（服务端判的）⇒ ⚠ 行',
  engine: { http: OK(job({ status: 'quantum_superposition', unknownStatus: true, steps: stepsOf('sync', { sync: 298000 }) })) },
  must: ['unknownStatus'],
})

test({
  name: '多构建 · completed 的那条要跳过，画还在 observing 的那条',
  engine: {
    http: OK([
      job({ jobId: 'job_done', lifecycle: 'completed', status: 'succeeded', stage: 'terminal', startedAtMs: 1791429500000 }),
      job({ jobId: 'job_live', startedAtMs: 1791429079689, steps: stepsOf('sync', { sync: 298000 }) }),
    ]),
  },
  must: ['job_live'],
  mustNot: ['job_done'],
})

test({
  name: '多构建 · 都 observing（都属本会话）⇒ 取最新 + 如实标数',
  engine: {
    http: OK([
      job({ jobId: 'job_old', startedAtMs: 1791428000000, project: 'acme_iOS', stage: 'build', status: 'running', steps: stepsOf('build') }),
      job({ jobId: 'job_new', startedAtMs: 1791429079689, steps: stepsOf('sync', { sync: 298000 }) }),
    ]),
  },
  must: ['job_new', '另有 1 条'],
})

// 响应级故障（404 / 401 / 契约版本 / 响应读不懂）也过活动闸：「活动闸决定**所有**故障显示」。
// 每类都成对：**窗口开着必须报**，**没有活动必须静默**（后半条就是旧实现做不到的那一半）。
for (const [label, http, needed] of [
  ['404', { status: 404, text: 'unknown API path' }, 'forge update'],
  ['401', { status: 401, text: 'unauthorized' }, '鉴权失败'],
  ['apiVersion 不是 1', { status: 200, text: JSON.stringify({ apiVersion: 2, asOfMs: 1, jobs: [] }) }, '契约版本'],
  ['响应缺 runId/lifecycle', { status: 200, text: bodyOf([{ jobId: 'job_x' }]) }, '读不懂'],
]) {
  test({
    name: `故障 · ${label} ⇒ 有活动时报（窗口开着）`,
    engine: { http },
    must: [needed],
  })
  test({
    name: `故障 · ${label} + 本会话无活动 ⇒ 静默（活动闸的另一侧）`,
    launch: false,
    engine: { http },
    empty: true,
  })
}

test({
  name: '故障 · 连接失败 + 本会话从没连上过 ⇒ 静默',
  launch: false,
  engine: { http: { throws: 'fetch failed: ECONNREFUSED 127.0.0.1:7998' } },
  empty: true,
})

// ── 活动闸：断连卡只由「**此刻**在不在跑」决定（2026-10-15 修）───────────────────
//
// 🔴 旧判据是「曾通信过 ∧（窗口对象非 null ∨ mine 非空）」—— 窗口过期只让 `windowOpen` 返回
// false、对象不置 null，mine 又只增不减，于是**构建结束、窗口过期之后断连卡照弹**
// （独立探针复现：`mine=['completed-historical-job']` 弹卡、「own job → 终态过期 → 空 → 断连」
// 仍弹卡）。新判据见 `register.tsx` 的「活动模型」：窗口此刻仍开着 ∨ `observing` 非空。
//
// 下面**每一条都把正负两半一起断**：不活动时必须静默（这是修掉的那一半），活动时必须报
// （这是不许改没的那一半，防「一律静默」也能全绿）。

/** 断连场景公共前半段：先拿一次成功响应（证明 daemon 活着），再让 fetch 抛 ECONNREFUSED。 */
async function disconnectAfterOneBeat(ctx) {
  let responses = 0
  ctx.engine.$.http.fetch = async () => {
    responses += 1
    return { status: 200, ok: true, headers: {}, text: bodyOf([]) }
  }
  await ctx.beat()
  check(ctx, responses === 1, '原始成功响应确已拿到一次（不是「从未通信」那一侧的静默）')
  let throws = 0
  ctx.engine.$.http.fetch = async () => {
    throws += 1
    throw new Error('fetch failed: ECONNREFUSED 127.0.0.1:7998')
  }
  await ctx.beat()
  ctx.disconnectThrows = throws
  return ctx.draw()
}

test({
  // 🔴 正对照的订阅必须来自**真发起**（reviewer 口径）：seedState 塞一份 mine 只能证明"读到了
  // 状态"，证明不了"发起→钉住→未结束"这条真实路径。
  name: '活动闸 · 未结束的订阅（真发起后仍在 observing）+ 断连 ⇒ 报错卡（正对照）',
  engine: { http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })) },
  body: async (ctx, launch) => {
    await ctx.beat() // 窗口期内钉住 + 记下 observing
    launch.release()
    await launch.promise
    ctx.engine.advance(60_000) // 关窗：剩下的活动**只能**来自未结束的订阅
    ctx.engine.$.http.fetch = async () => {
      throw new Error('fetch failed: ECONNREFUSED 127.0.0.1:7998')
    }
    await ctx.beat()
    report(ctx, await ctx.draw(), { name: ctx.name, must: ['连不上 forge daemon'], border: true })
  },
})
test({
  // 迁移会先用历史 observing 播一次种，所以第一拍仍会取空列表并对掉账本。
  // 账本清空后第二拍是空闲：不断连。`disconnectThrows === 0` 才证明没进 throws。
  name: '活动闸 · 钉住的 job 已不在响应里 ⇒ 对账一次后不再请求，断连不会发生',
  launch: false,
  engine: { seedState: { mine: { jobIds: ['job_KqkvQ2fBM2L6'], observing: ['job_KqkvQ2fBM2L6'] } } },
  body: async (ctx) => {
    report(ctx, await disconnectAfterOneBeat(ctx), { name: ctx.name, empty: true })
    check(ctx, ctx.disconnectThrows === 0, '订阅结束后的那一拍没有发出会抛错的请求')
  },
})
test({
  // 🔴 **这条就是用户报的那类噪声**：`mine` 里有 id（历史归属），但已经**没有未结束的订阅**。
  // 空闲早退连请求都不发，所以这里没有「断连」可测。真断连在窗口仍开 / 账本仍非空的正对照里。
  name: '活动闸 · 只有历史归属（observing 空）⇒ 不发请求，断连卡不会出现',
  launch: false,
  engine: { seedState: { mine: { jobIds: ['completed-historical-job'], observing: [] } } },
  body: async (ctx) => {
    await ctx.beat()
    await ctx.beat()
    check(ctx, ctx.engine.requests.length === 0, '只有历史归属不发请求')
    report(ctx, await ctx.draw(), { name: ctx.name, empty: true })
  },
})
test({
  name: '活动闸 · 从没写过状态 ⇒ 不发请求，断连卡不会出现',
  launch: false,
  engine: { seedState: {} },
  body: async (ctx) => {
    await ctx.beat()
    await ctx.beat()
    check(ctx, ctx.engine.requests.length === 0, '空会话不发请求')
    report(ctx, await ctx.draw(), { name: ctx.name, empty: true })
  },
})
test({
  name: '活动闸 · 窗口还开着（命令未返回）+ 断连 ⇒ 报错卡（正对照）',
  body: async (ctx, launch) => {
    // 刻意**不** release：`closesAtMs == null` = 那条命令还在跑，活动闸认它。
    report(ctx, await disconnectAfterOneBeat(ctx), { name: ctx.name, must: ['连不上 forge daemon'] })
    launch.release()
    await launch.promise
  },
})
test({
  // 「过期后不再弹卡」：命令返回 + 越过 30 秒宽限之后，这条会话不再有任何活动来源。
  // 旧实现在这里**要**报错卡（窗口对象还挂着）；新口径必须静默。
  name: '活动闸 · 窗口已过期且未钉住 ⇒ 不再请求，断连卡不会出现',
  body: async (ctx, launch) => {
    ctx.engine.$.http.fetch = async () => ({ status: 200, ok: true, headers: {}, text: bodyOf([]) })
    await ctx.beat()
    launch.release()
    await launch.promise
    // ⚠ advance 之后**刻意不再轮询**：让活动闸自己去发现「这个窗口过期了」。
    // 中间插一次 beat 会让轮询顺手把过期窗口清掉，这个用例就测不到判活那一步了（实测：
    // 加了那次 beat 时，「把判活改回 `launchWindow != null`」这条变异**检不出来**）。
    ctx.engine.advance(60_000)
    let throws = 0
    ctx.engine.$.http.fetch = async () => {
      throws += 1
      throw new Error('fetch failed')
    }
    await ctx.beat()
    check(ctx, throws === 0, '窗口过期后这一拍没有发出会抛错的请求')
    check(ctx, (ctx.engine.store.get('mine')?.jobIds?.length ?? 0) === 0, 'mine 未钉住 —— 这条场景唯一可能的活动来源就是那个已过期的窗口')
    report(ctx, await ctx.draw(), { name: ctx.name, empty: true })
  },
})
test({
  // 「结束后不再弹卡」：在跑时断连**必须报**（正对照），构建一结束就必须静默。
  // 这也是独立探针那条 `own job observed -> terminal expired -> empty -> disconnect` 的翻转版。
  name: '活动闸 · 构建结束时把 observing 清空，此后断连静默（结束前仍报，正对照）',
  engine: { http: null },
  body: async (ctx, launch) => {
    const engine = ctx.engine
    engine.$.http.fetch = async () => ({ status: 200, ok: true, headers: {}, text: bodyOf([job({ steps: stepsOf('sync', { sync: 298000 }) })]) })
    await ctx.beat()
    check(ctx, engine.store.get('mine')?.observing?.includes('job_KqkvQ2fBM2L6'), '在跑时 observing 非空（未结束的订阅）')
    launch.release()
    await launch.promise
    engine.advance(60_000) // 关掉窗口：剩下的活动**只能**来自未结束的订阅
    engine.$.http.fetch = async () => {
      throw new Error('fetch failed')
    }
    await ctx.beat()
    report(ctx, await ctx.draw(), { name: ctx.name + ' · 结束前：报错', must: ['连不上 forge daemon'] })

    engine.$.http.fetch = async () => ({
      status: 200,
      ok: true,
      headers: {},
      text: bodyOf([job({ lifecycle: 'completed', status: 'succeeded', stage: 'terminal', terminal: { outcome: 'success', exitCode: 0, finishedAtMs: engine.virtual.now } })]),
    })
    await ctx.beat()
    check(ctx, (engine.store.get('mine')?.observing?.length ?? 0) === 0, '构建结束后 observing 被清空')
    let throws = 0
    engine.$.http.fetch = async () => {
      throws += 1
      throw new Error('fetch failed')
    }
    await ctx.beat()
    check(ctx, throws === 0, '终态对账之后不再请求，这一拍没有真的断连')
    report(ctx, await ctx.draw(), { name: ctx.name + ' · 结束后：静默', empty: true })
  },
})
test({
  // 热重载把窗口（模块变量）丢了，`$.state.mine.observing` 还在 ⇒ 活动闸必须仍认它。
  // 没有这条，新口径会在热重载后把一条**还在跑**的构建的断连静默掉。
  name: '活动闸 · 热重载丢掉窗口后，未结束的订阅仍让断连报错（热重载要覆盖）',
  engine: { http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })) },
  body: async (ctx, launch) => {
    await ctx.beat()
    launch.release()
    await launch.promise
    check(ctx, ctx.engine.store.get('mine')?.observing?.includes('job_KqkvQ2fBM2L6'), '未结束的订阅真的落进了 $.state.mine.observing')
    await ctx.reload() // 热重载：窗口/时钟/指纹等模块状态全丢，$.state 留着
    await ctx.draw()
    ctx.engine.$.http.fetch = async () => {
      throw new Error('fetch failed: ECONNREFUSED')
    }
    await ctx.beatLatest()
    report(ctx, await ctx.draw(), { name: ctx.name, must: ['连不上 forge daemon'] })
  },
})
test({
  // 「首连失败」：窗口开着、**第一次**轮询就连不上 —— 旧实现因为「从未通信过」静默。
  // 新口径按「真正活动断连应报错」报（删掉了 `reachedApi` 那道历史闸）。
  name: '活动闸 · 首连失败（窗口开着、第一次轮询就 ECONNREFUSED）⇒ 报错卡',
  engine: { http: { throws: 'fetch failed: ECONNREFUSED 127.0.0.1:7998' } },
  must: ['连不上 forge daemon'],
})
test({
  // 并行工具：两条 `forge run` 同时在跑，**先开的那条先结束**。它的 finally 不许把后开那条
  // （`closesAtMs` 还是 null = 本该开着）的窗口一起关掉 —— 否则后开那条的构建从此漏认。
  name: '活动闸 · 并行工具：先结束的那条不许关掉后开那条的窗口（窗口带序号）',
  engine: { http: OK(job({ startedAtMs: 1_790_000_000_000 + 35_000, steps: stepsOf('sync', { sync: 298000 }) })) },
  body: async (ctx, launchA) => {
    const launchB = bash(ctx.engine, ctx.hooks, 'forge run') // 第二条在第一条还没结束时开
    await ctx.beat()
    launchA.release()
    await launchA.promise
    ctx.engine.advance(40_000) // 越过 A 的 30 秒宽限；B 还在跑 ⇒ 窗口必须还开着
    await ctx.beat()
    report(ctx, await ctx.draw(), { name: ctx.name, must: ['job_KqkvQ2fBM2L6'] })
    launchB.release()
    await launchB.promise
  },
})
test({
  name: '活动闸 · 并行工具：两条重叠窗口期间出现的 job 都要被钉住（窗口共享归属）',
  engine: {
    http: OK([
      job({ jobId: 'job_a', runId: 'run_a', startedAtMs: 1_790_000_000_001, steps: stepsOf('sync', { sync: 298000 }) }),
      job({ jobId: 'job_b', runId: 'run_b', startedAtMs: 1_790_000_000_002, stage: 'build', status: 'running', steps: stepsOf('build') }),
    ]),
  },
  body: async (ctx, launchA) => {
    const launchB = bash(ctx.engine, ctx.hooks, 'forge run')
    await ctx.beat()
    launchA.release()
    await launchA.promise
    ctx.engine.advance(40_000) // A 的宽限已过；B 还在跑
    await ctx.beat()
    const ids = ctx.engine.store.get('mine')?.jobIds ?? []
    check(ctx, ids.includes('job_a') && ids.includes('job_b'), `两条窗口期间的 job 都进了 mine（实际 ${JSON.stringify(ids)}）`)
    report(ctx, await ctx.draw(), { name: ctx.name, must: ['另有 1 条'] })
    launchB.release()
    await launchB.promise
  },
})
test({
  // 观测失败**不是**「可靠结束证据」：unreadable 的一帧不能把已确认的订阅清掉，
  // 否则紧接着的那一拍会因为 inactive 把「连不上 daemon」这条真故障吞掉（不许静默）。
  name: '活动闸 · 观测失败（快照 unreadable）不能确认结束 ⇒ 订阅保留、随后断连仍报',
  engine: { http: null },
  body: async (ctx, launch) => {
    const engine = ctx.engine
    engine.$.http.fetch = async () => ({ status: 200, ok: true, headers: {}, text: bodyOf([job({ steps: stepsOf('sync', { sync: 298000 }) })]) })
    await ctx.beat()
    check(ctx, engine.store.get('mine')?.observing?.includes('job_KqkvQ2fBM2L6'), '先在跑 ⇒ observing 非空')
    launch.release()
    await launch.promise
    engine.advance(60_000) // 关窗：唯一活动来源是订阅
    engine.$.http.fetch = async () => ({
      status: 200,
      ok: true,
      headers: {},
      text: bodyOf([job({ lifecycle: 'unknown', stage: null, steps: blindSteps(), availability: 'unreadable', reason: 'stream did not contain valid UTF-8' })]),
    })
    await ctx.beat()
    check(ctx, engine.store.get('mine')?.observing?.includes('job_KqkvQ2fBM2L6'), 'unreadable 不代表结束 ⇒ observing 必须保留')
    engine.$.http.fetch = async () => {
      throw new Error('fetch failed')
    }
    await ctx.beat()
    report(ctx, await ctx.draw(), { name: ctx.name, must: ['连不上 forge daemon'] })
  },
})
test({
  // pending 迟到（在窗口内、`startedAtMs == null`）：**无条件钉**，不受时间闸门约束。
  // 时间闸门要求 `startedAtMs` 不早于开窗时刻，而 pending 记录**根本没有** startedAtMs。
  name: '活动闸 · pending 记录（startedAtMs==null）在窗口内无条件钉并画',
  engine: { http: OK(job({ jobId: null, pending: true, startedAtMs: null, stage: 'submit', status: 'submitting', steps: stepsOf('submit') })) },
  must: ['sess_1791429073844_69381'],
})
test({
  name: '活动闸 · 真活动构建 + 热重载 ⇒ 仍画（已钉住的订阅跨热重载续命）',
  engine: { http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })) },
  body: async (ctx, launch) => {
    await ctx.beat()
    launch.release()
    await launch.promise
    await ctx.reload() // 窗口（模块变量）丢了，$.state 留着
    await ctx.draw()
    await ctx.beatLatest()
    report(ctx, await ctx.draw(), { name: ctx.name, must: ['job_KqkvQ2fBM2L6'] })
  },
})
test({
  // 票据补的是**更窄**的场景：`forge run` 已开窗、**还没钉到 job** 就热重载。
  // 那时 `mine.observing` 还是空的，单靠它保不住 ⇒ 靠 `$.state.launch` 那条**有界**票据恢复。
  name: '活动闸 · 热重载丢掉「已开窗未钉 job」后，票据给出有界活动（正对照）',
  engine: { http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })) },
  body: async (ctx) => {
    // 刻意**不** release：命令还在跑 ⇒ 窗口 `closesAtMs == null`，热重载会连 finally 一起丢
    await ctx.reload()
    await ctx.draw()
    await ctx.beatLatest()
    report(ctx, await ctx.draw(), { name: ctx.name, must: ['job_KqkvQ2fBM2L6'] })
  },
})
test({
  // 票据的**超时反例**：越过恢复窗之后不许再算活动（否则就是一个永久的活动资格）。
  // 恢复窗现在是**短**的：结束事件回不来时只给一个 `LAUNCH_GRACE_MS`（不是"再活两小时"——
  // 那只是把"永久误报"换成"很久误报"）。
  // ⚠ 响应刻意是**空集**：这条只测票据本身的有界性；若响应里有 job，第一拍就会把它钉住，
  //   之后的活动来自那条订阅（另一条用例覆盖），测不到票据的寿命。
  name: '活动闸 · 票据恢复窗过期后不再算活动 ⇒ 断连静默（超时反例）',
  engine: { http: OK([]) },
  body: async (ctx) => {
    await ctx.reload()
    await ctx.draw()
    await ctx.beatLatest() // 第一拍就把票据换成一个**短**恢复窗（`LAUNCH_GRACE_MS`）
    ctx.engine.advance(60_000) // 越过恢复窗
    ctx.engine.$.http.fetch = async () => {
      throw new Error('fetch failed')
    }
    await ctx.beatLatest()
    report(ctx, await ctx.draw(), { name: ctx.name, empty: true })
  },
})
test({
  // 票据是**一次性**的：恢复窗过去、服务端权威地报了空集之后，断连必须静默
  // ——「未 pin → 重载 → 有效空帧 → 断连」这条链不能挂着一个永久资格。
  name: '活动闸 · 未钉 job 就重载 → 权威空帧 → 越过恢复窗 → 断连静默',
  engine: { http: null },
  body: async (ctx) => {
    const engine = ctx.engine
    await ctx.reload()
    await ctx.draw()
    engine.$.http.fetch = async () => ({ status: 200, ok: true, headers: {}, text: bodyOf([]) })
    await ctx.beatLatest()
    engine.advance(60_000)
    engine.$.http.fetch = async () => {
      throw new Error('fetch failed')
    }
    await ctx.beatLatest()
    report(ctx, await ctx.draw(), { name: ctx.name, empty: true })
  },
})
test({
  // 🔴 单槽会漏认（reviewer 复核发现）：第二条 `forge run` 一开窗就把第一条的 `openedAtMs`
  //    覆盖掉 ⇒ **先开那条**的构建（`startedAtMs` 早于后者的开窗时刻）被时间闸门整个挡掉。
  //    这条刻意让**前一条的 job 晚到**、**后一条先结束**，把那个时序卡死。
  name: '活动闸 · 并发窗口（多槽）：先开那条的 job 迟到、后开那条先结束 ⇒ 两条都被钉住',
  engine: { http: null },
  body: async (ctx, launchA) => {
    const engine = ctx.engine
    const t0 = engine.virtual.now
    engine.advance(5000)
    const launchB = bash(engine, ctx.hooks, 'forge run') // 第二条在 t0+5s 开窗
    // A 的构建在两条窗口**之间**开始（只被 A 的窗口覆盖）；B 的构建在两条之后
    engine.$.http.fetch = async () => ({
      status: 200,
      ok: true,
      headers: {},
      text: bodyOf([
        job({ jobId: 'job_a', runId: 'run_a', startedAtMs: t0 + 1000, steps: stepsOf('sync', { sync: 298000 }) }),
        job({ jobId: 'job_b', runId: 'run_b', startedAtMs: t0 + 6000, stage: 'build', status: 'running', steps: stepsOf('build') }),
      ]),
    })
    await ctx.beat()
    launchB.release() // **后开的那条先结束**
    await launchB.promise
    engine.advance(60_000) // 越过 B 的宽限
    launchA.release()
    await launchA.promise
    const ids = engine.store.get('mine')?.jobIds ?? []
    check(ctx, ids.includes('job_a'), `先开那条的 job 也被认（实际 ${JSON.stringify(ids)}）—— 单槽会把它整个漏掉`)
    check(ctx, ids.includes('job_b'), `后开那条的 job 也被认（实际 ${JSON.stringify(ids)}）`)
    report(ctx, await ctx.draw(), { name: ctx.name, must: ['job_b'] })
  },
})
test({
  // 探测失败卡**有界**：窗口过去之后不再画，不留永久资格（leader 口径）。
  name: '作用域 · 探测失败卡有界：窗口期内画、窗口过后静默（不留永久资格）',
  engine: { http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })), clockThrowsOnce: true },
  body: async (ctx, launch) => {
    launch.release()
    await settle()
    await ctx.beat()
    report(ctx, await ctx.draw(), { name: ctx.name + ' · 窗口期内：画', must: ['作用域探测失败'] })
    ctx.engine.advance(60_000) // 越过宽限
    await ctx.beat()
    await ctx.beat()
    report(ctx, await ctx.draw(), { name: ctx.name + ' · 窗口过后：静默', empty: true })
  },
})
test({
  // 🔴 leader 口径：状态读坏**不能把一条正在跑的构建变成"没在跑"**（那会把紧随的断连静默掉）。
  //    2026-10-15 起活动证据来自**独立于 `mine` 的未决观察账本**（`forge.observations`）。
  //    ⚠ 这一拍**会**发请求（坏 `mine` 不再在网络前 return，否则 API 的可靠终态永远对不上账，
  //      见下面那条）⇒ 这里断的是网络，画出来的是**响应级**的连不上卡；"无法确认"那张留给
  //      「API 正常、只有归属读不懂」的场景（下一条用例）。
  name: '活动闸 · 先真实 observing 再把 state 弄坏 + 断连 ⇒ 仍报（读坏不许抹掉活动）',
  engine: { http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })) },
  body: async (ctx, launch) => {
    await ctx.beat() // 真发起：钉住并记下 observing
    launch.release()
    await launch.promise
    ctx.engine.advance(60_000) // 关窗：只剩账本这条活动
    ctx.engine.store.set('mine', { jobIds: 42 }) // 把状态弄坏（`$.state.get` 读的就是它）
    ctx.engine.$.http.fetch = async () => {
      throw new Error('fetch failed: ECONNREFUSED')
    }
    await ctx.beat()
    report(ctx, await ctx.draw(), { name: ctx.name, must: ['连不上 forge daemon'] })
  },
})

test({
  // 🔴 tar-investigator 的 ③（2026-10-15）：坏 `mine` **不能**让 poll 在网络之前 return ——
  //    否则 API 给的**可靠终态 / 权威缺席**永远轮不到处理，一条**已经结束**的构建会一直以
  //    "无法确认"挂在 band 上。判据直接落在**状态**上：坏 `mine` 期间照样读帧、照样把账本撤销并落盘。
  name: '活动闸 · 坏 mine 期间 API 给出可靠终态 ⇒ 账本照样被撤销（不被坏状态卡住）',
  engine: {
    http: [
      OK(job({ steps: stepsOf('sync', { sync: 298000 }) })),
      OK(job({ lifecycle: 'completed', status: 'succeeded', stage: 'terminal', terminal: { outcome: 'success', exitCode: 0, finishedAtMs: 1_791_429_100_000 } })),
    ],
  },
  body: async (ctx, launch) => {
    await ctx.beat() // 钉住 + 写账本
    launch.release()
    await launch.promise
    ctx.engine.advance(60_000) // 关窗：这一拍的活动证据只剩账本
    ctx.engine.store.set('mine', { jobIds: 42 }) // 归属状态坏掉
    await ctx.beat() // 这一帧给可靠终态 ⇒ 账本必须被撤销
    // 直接断**状态**（比断画面更直接）：坏 `mine` 若把它挡在网络之前，这里就还是旧的非空账本。
    check(ctx, JSON.stringify(ctx.engine.store.get('observations')) === JSON.stringify({ pending: [] }), '坏 mine 期间可靠终态照样把账本撤销并落盘')
    report(ctx, await ctx.draw(), { name: ctx.name, empty: true })
    // 撤销**落了盘**：坏 `mine` 仍在，重载后也不该复活。
    ctx.engine.store.set('launch', null)
    await ctx.reload()
    await ctx.draw()
    await ctx.beatLatest()
    report(ctx, await ctx.draw(), { name: ctx.name + ' · reload 后', empty: true })
  },
})

test({
  // 🔴 reviewer 的 PC1（2026-10-15）：**连续取数失败不是结束证据**。
  //    旧实现用「30 拍 TTL 的内存副本」兜底 ⇒ 第 31 拍起静默；现在活动证据是**独立账本**，
  //    没有失败计数、没有时长阈值，所以 40 拍后照样是那张"无法确认"的本会话诊断。
  name: '活动闸 · 真 observing 后 mine 持续损坏、无终态/权威缺席 ⇒ 40 拍后仍显示「无法确认构建状态」',
  engine: { http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })) },
  body: async (ctx, launch) => {
    await ctx.beat() // 真发起：钉住 + 写账本
    launch.release()
    await launch.promise
    ctx.engine.advance(60_000) // 关窗：只剩账本这条活动
    ctx.engine.store.set('mine', { jobIds: 42 }) // 持续损坏
    for (let i = 0; i < 40; i++) await ctx.beat()
    // ⚠ `mine` 读坏时 `poll` 在**网络之前**就返回 ⇒ 这种拍不发请求，别加 `response: N` 合取。
    report(ctx, await ctx.draw(), { name: ctx.name, must: ['无法确认'] })
  },
})

test({
  // 🔴 reviewer 的 PC2（2026-10-15）：账本**必须跨热重载存活**（它落在 `$.state`，不是模块变量）。
  //    旧实现的内存副本一 reload 就清零 ⇒ 证据当场丢失，PC1 那 40 拍在 reload 后立刻失效。
  name: '活动闸 · 未决账本跨热重载：reload 后仍显示「无法确认构建状态」（不是模块变量的副本）',
  engine: { http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })) },
  body: async (ctx, launch) => {
    await ctx.beat()
    launch.release()
    await launch.promise
    ctx.engine.advance(60_000)
    ctx.engine.store.set('mine', { jobIds: 42 })
    ctx.engine.advance(60_000) // 再推一段：确保窗口那条证据早就没了
    await ctx.beat()
    report(ctx, await ctx.draw(), { name: ctx.name + ' · reload 前', must: ['无法确认'] })
    // 🔴 把启动票据也清掉：reload 之后**唯一**还能撑起这张卡的证据就只剩**落盘的账本**了。
    //    不清的话，`activeWindows` 恢复出来的那个短窗口会让这条用例因为**错误的原因**变绿
    //    （实测：把 `readLedger` 改成不读 `$.state`，只有这一条能把它抓红）。
    ctx.engine.store.set('launch', null)
    await ctx.reload() // 模块变量（窗口、镜像）全丢，`$.state` 留着
    // ⚠ 必须**先画一帧**：ticker 是「band 第一次被画」时才装的（`register.tsx` 的 `ui.render`），
    //    不画就 `beatLatest` 会落回**上一个模块**的 ticker ⇒ 测的是旧模块、假绿。
    await ctx.draw()
    await ctx.beatLatest()
    report(ctx, await ctx.draw(), { name: ctx.name + ' · reload 后', must: ['无法确认'] })
  },
})

test({
  // 🔴 反向：**可靠结束**之后账本被清空并落盘 ⇒ 热重载也复活不了（区分"未初始化"与"已初始化为空"）。
  name: '活动闸 · 有效终态清空账本 ⇒ 热重载后断连静默（结束不会被 reload 复活）',
  // `http` 给**数组**：第 1 次请求给 observing（用于钉住 + 写账本），其后都给可靠终态。
  engine: {
    http: [
      OK(job({ steps: stepsOf('sync', { sync: 298000 }) })),
      OK(job({ lifecycle: 'completed', status: 'succeeded', stage: 'terminal', terminal: { outcome: 'success', exitCode: 0, finishedAtMs: 1_791_429_100_000 } })),
    ],
  },
  body: async (ctx, launch) => {
    await ctx.beat() // 钉住 + 写账本
    launch.release()
    await launch.promise
    await ctx.beat() // 可靠终态 ⇒ 账本被撤销并落盘
    ctx.engine.advance(60_000) // 窗口与终态保留期都过去
    await ctx.beat()
    await ctx.reload() // 模块变量全丢，`$.state` 留着
    // ⚠ 先画一帧让**新模块**装上自己的 ticker（见 PC2 那条的注释），否则 `beatLatest` 会落回旧模块。
    await ctx.draw()
    ctx.engine.advance(60_000)
    ctx.engine.$.http.fetch = async () => {
      throw new Error('fetch failed: ECONNREFUSED')
    }
    await ctx.beatLatest()
    report(ctx, await ctx.draw(), { name: ctx.name, empty: true })
  },
})

test({
  // 🔴 迁移纪律：**老版本只写过 `mine.jobIds`**（没有 `observing`）⇒ 播出来的账本是空的，
  //    历史归属**不授活动资格**（这正是不许无限复活历史的那条）。
  //    响应里**没有**任何记录 ⇒ 也不会有"本会话的 live 记录把账本填回来"这条路径。
  name: '活动闸 · 旧状态只有 jobIds（无 observing）⇒ 迁移成空账本，历史归属不授活动（断连静默）',
  engine: {
    http: OK([]),
    seedState: { mine: { jobIds: ['job_KqkvQ2fBM2L6'] } },
  },
  launch: false,
  body: async (ctx) => {
    await ctx.beat()
    // 迁移**确实**发生了：键存在且 `pending` 为空（"已初始化为空"，区别于"从没写过"）。
    check(ctx, JSON.stringify(ctx.engine.store.get('observations')) === JSON.stringify({ pending: [] }), '迁移后账本已初始化为空')
    ctx.engine.advance(60_000)
    ctx.engine.$.http.fetch = async () => {
      throw new Error('fetch failed: ECONNREFUSED')
    }
    await ctx.beat()
    report(ctx, await ctx.draw(), { name: ctx.name, empty: true })
  },
})

test({
  // 🔴 账本**本身**被污染（形状不合契约）：这一轮若已经真实观察到过（内存镜像是同一份账本的
  //    最后有效值），照样要出声 —— 它**不是**第二份永久 fallback，也不按失败计数撤销。
  name: '活动闸 · 账本形状被污染 + 本轮真 observing ⇒ 仍显示「无法确认构建状态」',
  engine: { http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })) },
  body: async (ctx, launch) => {
    await ctx.beat() // 真发起：钉住 + 写账本（内存镜像随之上线）
    launch.release()
    await launch.promise
    ctx.engine.advance(60_000) // 关窗：只剩账本这条活动
    ctx.engine.store.set('observations', 42) // 把账本弄成不合契约的形状
    await ctx.beat()
    report(ctx, await ctx.draw(), { name: ctx.name, must: ['无法确认'] })
  },
})

test({
  // 🔴 反向：账本坏了、而本会话**从来没有**观察到过任何东西（热重载后镜像为空）⇒ 无法判活动。
  //    这是"所有权威观察证据都损坏且无可恢复来源"那条**边界**：不编造、也不弹卡（模型第 6 条）。
  name: '活动闸 · 账本形状被污染 + 无本轮观察来源 ⇒ 静默（不编造活动）',
  engine: { http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })), seedState: { observations: 42 } },
  launch: false,
  body: async (ctx) => {
    await ctx.beat()
    ctx.engine.advance(60_000)
    await ctx.beat()
    report(ctx, await ctx.draw(), { name: ctx.name, empty: true })
  },
})

test({
  // 🔴 tar-investigator 的 ④（2026-10-15）：账本**写失败**时，内存镜像要保留本轮观察结果并标
  //    dirty；下一拍读回来的**旧持久值**（这里是从没写成功过 ⇒ 键不存在）**不许**把它盖回去。
  //    若不认 dirty，第二拍会读到"没写过"⇒ 判成没有活动 ⇒ 整条 band 空掉。
  name: '活动闸 · 账本写失败保留 dirty：下一拍不许被旧的持久值盖回去',
  engine: { http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })), observationsWriteBroken: true },
  body: async (ctx, launch) => {
    await ctx.beat() // 真发起：钉住 + 写账本（失败 ⇒ dirty，镜像 = 本轮结果）
    launch.release()
    await launch.promise
    // 账本确实**从没**落盘（写一直被这个场景打断）。
    check(ctx, ctx.engine.store.get('observations') === undefined, '账本这次确实没写进去')
    ctx.engine.advance(60_000) // 关窗：活动证据只剩账本那条（内存镜像）
    ctx.engine.store.set('mine', { jobIds: 42 }) // 归属坏掉：只剩账本说话
    await ctx.beat()
    report(ctx, await ctx.draw(), { name: ctx.name + ' · 第一拍', must: ['作用域探测失败'] })
    await ctx.beat() // 第二拍：旧持久值仍是"没写过"，dirty 必须保住镜像里的活动
    report(ctx, await ctx.draw(), { name: ctx.name + ' · 第二拍', must: ['作用域探测失败'] })
  },
})

test({
  // 🔴 reviewer 的 B2（2026-10-15）：**撤销**写失败时，下一拍的**旧合法持久值**不许把账本复活。
  //    构造：账本先成功落盘一次（写 #1），收到可靠终态时那次撤销写（写 #2）失败 ——
  //    此时持久账本里仍留着旧的非空值；若不认 dirty，下一拍读回它 ⇒ 一条**已经结束**的构建
  //    会以"仍有未决构建"复活，弹断连卡。
  name: '活动闸 · 撤销写失败 ⇒ 下一拍旧持久值不许复活已结束的观察（不 reload 也一样）',
  engine: {
    http: [
      OK(job({ steps: stepsOf('sync', { sync: 298000 }) })),
      OK(job({ lifecycle: 'completed', status: 'succeeded', stage: 'terminal', terminal: { outcome: 'success', exitCode: 0, finishedAtMs: 1_791_429_100_000 } })),
    ],
    // 第一拍会写两次账本（#1 迁移播种、#2 钉住后的非空值），撤销那次是 #3。
    observationsWriteBrokenFrom: 3,
  },
  body: async (ctx, launch) => {
    await ctx.beat() // 写 #1/#2：账本成功落盘（非空）
    launch.release()
    await launch.promise
    ctx.engine.advance(60_000)
    await ctx.beat() // 可靠终态 ⇒ 撤销 ⇒ 写 #3 失败（持久账本仍是旧的非空值）
    // 持久账本里那条**还留着** —— 这正是下面要防的"旧合法值"。
    check(ctx, (ctx.engine.store.get('observations')?.pending?.length ?? 0) === 2, '持久账本此刻仍是旧的非空值（构造成立）')
    ctx.engine.advance(60_000)
    ctx.engine.$.http.fetch = async () => {
      throw new Error('fetch failed: ECONNREFUSED')
    }
    await ctx.beat() // 下一拍：旧持久值不许盖回来 ⇒ 没有活动 ⇒ 静默
    report(ctx, await ctx.draw(), { name: ctx.name, empty: true })
  },
})

test({
  // 🔴 reviewer 的 B3（2026-10-15）：撤销写失败之后，下一拍**账本读也失败** + 断连 ⇒ 静默。
  //    这是**正确**的一侧（不是缺陷）：我们已经**亲眼看到它结束了**，镜像里的空值是权威的；
  //    把它当成"还有未决构建"去弹断连卡才是错的。这条用例把这个方向钉住。
  name: '活动闸 · 撤销写失败 + 下一拍账本读失败 + 断连 ⇒ 静默（已观察到结束，不按"还有未决"报）',
  engine: {
    http: [
      OK(job({ steps: stepsOf('sync', { sync: 298000 }) })),
      OK(job({ lifecycle: 'completed', status: 'succeeded', stage: 'terminal', terminal: { outcome: 'success', exitCode: 0, finishedAtMs: 1_791_429_100_000 } })),
    ],
    observationsWriteBrokenFrom: 2,
  },
  body: async (ctx, launch) => {
    await ctx.beat()
    launch.release()
    await launch.promise
    ctx.engine.advance(60_000)
    await ctx.beat() // 撤销写失败
    ctx.engine.store.set('observations', 42) // 账本读也坏掉
    ctx.engine.advance(60_000)
    ctx.engine.$.http.fetch = async () => {
      throw new Error('fetch failed: ECONNREFUSED')
    }
    await ctx.beat()
    report(ctx, await ctx.draw(), { name: ctx.name, empty: true })
  },
})

test({
  // 反向的正对照：**新增类**观察写失败时，下一拍**仍要出声**（本轮真实观察到的活动不许因为
  // 写不进去而丢）。这里用健康的 `mine` + 断连，断言的是响应级的连不上卡。
  name: '活动闸 · 新增观察写失败 + 下一拍断连 ⇒ 仍报（本轮有效观察不被旧持久值盖回）',
  engine: { http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })), observationsWriteBroken: true },
  body: async (ctx, launch) => {
    await ctx.beat()
    launch.release()
    await launch.promise
    ctx.engine.advance(60_000) // 关窗：只剩内存镜像这条活动
    ctx.engine.$.http.fetch = async () => {
      throw new Error('fetch failed: ECONNREFUSED')
    }
    await ctx.beat()
    report(ctx, await ctx.draw(), { name: ctx.name, must: ['连不上 forge daemon'] })
  },
})

// ── ②d 账本"语义值 vs 刷盘状态"分离：四条对称轨迹 + 迁移 + 恢复（2026-10-15）────────
//
// 🔴 判据（tar-investigator 的收口）：内存镜像是**最新已确认的语义值**，`dirty` 只表示"还没刷盘"。
//    所以 **dirty 期间旧持久值一律无权覆盖镜像**（新增类不许丢、撤销类不许复活）；
//    `get` 失败也照样用镜像。四条轨迹的"读旧值"两半都由场景构造：
//    读旧值成功 ⇒ 用 `seedState`/真实落盘；读旧值失败 ⇒ 把 `observations` 弄成坏形状。

test({
  // 轨迹一：新增 set 失败 → 后续 get 成功读到**旧空值** ⇒ 断连仍要报。
  name: '账本轨迹 · 新增写失败 + 后续 get 读到旧空值 ⇒ 断连仍报（空 dirty 镜像压过旧空持久值）',
  engine: { http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })), seedState: { observations: { pending: [] } }, observationsWriteBroken: true },
  body: async (ctx, launch) => {
    await ctx.beat() // 读到"已初始化为空"，随后真实观察到 live ⇒ commit 失败 ⇒ dirty
    launch.release()
    await launch.promise
    ctx.engine.advance(60_000)
    ctx.engine.$.http.fetch = async () => {
      throw new Error('fetch failed: ECONNREFUSED')
    }
    await ctx.beat()
    report(ctx, await ctx.draw(), { name: ctx.name, must: ['连不上 forge daemon'] })
  },
})

test({
  // 轨迹二：新增 set 失败 → 后续 get **也失败** ⇒ 仍要报。
  name: '账本轨迹 · 新增写失败 + 后续 get 也失败 ⇒ 断连仍报（get 坏也照样用镜像）',
  engine: { http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })), observationsWriteBroken: true },
  body: async (ctx, launch) => {
    await ctx.beat()
    launch.release()
    await launch.promise
    ctx.engine.advance(60_000)
    ctx.engine.store.set('observations', 42) // get 也坏
    ctx.engine.$.http.fetch = async () => {
      throw new Error('fetch failed: ECONNREFUSED')
    }
    await ctx.beat()
    report(ctx, await ctx.draw(), { name: ctx.name, must: ['连不上 forge daemon'] })
  },
})

test({
  // 轨迹五（迁移窄例）：**首次播种**写失败也要走同一个入口 ⇒ 镜像停在播出来的值上。
  // 少了这一步，下一拍旧 `mine` 坏掉时镜像还是 null，本会话"上一拍已经合法取得的观察证据"就没了。
  name: '账本轨迹 · 旧 mine 有 observing + 键缺失 ⇒ 首次播种写失败 + 随后 mine 坏 ⇒ 仍报（不丢已取得的证据）',
  engine: {
    // ⚠ 两拍都让网络失败：这样**更新段永远不会跑**，本会话能依靠的就只剩"迁移那一步留下的镜像"。
    //    网络正常时更新段会顺手再 commit 一次、把这里的缺口遮住（实测：那个版本的变异不红）。
    http: { throws: 'fetch failed: ECONNREFUSED' },
    seedState: { mine: { jobIds: ['job_KqkvQ2fBM2L6', 'sess_1791429073844_69381'], observing: ['job_KqkvQ2fBM2L6', 'sess_1791429073844_69381'] } },
    observationsWriteBroken: true,
  },
  launch: false,
  body: async (ctx) => {
    await ctx.beat() // 迁移：pending = 旧 mine.observing，commit 失败 ⇒ 镜像必须已被赋上
    ctx.engine.store.set('mine', { jobIds: 42 }) // 旧 mine 随后坏掉
    await ctx.beat()
    // 判据走**断连卡的活动闸**：它只在"本会话仍有未决观察"时才画。迁移写失败若没把镜像赋上，
    // 第二拍就没有任何活动证据 ⇒ 整条空掉（实测把迁移退回 `writeLedger` 就变红）。
    report(ctx, await ctx.draw(), { name: ctx.name + ' · 第一拍', must: ['连不上 forge daemon'] })
    // ⚠ 这一路**没有**失败计数/时长上限：40 拍之后照样出声（与 PC1 同一条纪律）。
    for (let i = 0; i < 40; i++) await ctx.beat()
    report(ctx, await ctx.draw(), { name: ctx.name + ' · 40 拍后', must: ['连不上 forge daemon'] })
    // **已明示的边界**（不是新要求）：`observationsMirror` / `dirty` 是模块变量，热重载会丢；
    // 而这个键**从来没写成功过** ⇒ 重载后没有任何来源可恢复 ⇒ 判不了活动 ⇒ 静默。
    // （能落盘的那一路由「撤销写失败 → 恢复写成功 → reload 一致」那条覆盖。）
    ctx.engine.store.set('launch', null)
    await ctx.reload()
    await ctx.draw()
    await ctx.beatLatest()
    report(ctx, await ctx.draw(), { name: ctx.name + ' · reload 后（已明示边界：内存与持久都没有来源）', empty: true })
  },
})

test({
  // 轨迹六（恢复后一致）：撤销写失败 ⇒ 恢复写 ⇒ **确认最新值已刷成功** ⇒ reload 后结果保持。
  name: '账本轨迹 · 撤销写失败 → 恢复写成功 → reload 后结果一致（撤销真的落了盘）',
  engine: {
    http: [
      OK(job({ steps: stepsOf('sync', { sync: 298000 }) })),
      OK(job({ lifecycle: 'completed', status: 'succeeded', stage: 'terminal', terminal: { outcome: 'success', exitCode: 0, finishedAtMs: 1_791_429_100_000 } })),
    ],
    observationsWriteBrokenFrom: 3,
  },
  body: async (ctx, launch) => {
    await ctx.beat() // 写 #1/#2 成功（非空账本落盘）
    launch.release()
    await launch.promise
    ctx.engine.advance(60_000)
    await ctx.beat() // 撤销 ⇒ 写 #3 失败 ⇒ dirty、镜像 = 空
    ctx.engine.opts.observationsWriteBrokenFrom = 99 // 恢复写
    await ctx.beat() // 重试成功 ⇒ 最新值刷进去了
    check(ctx, (ctx.engine.store.get('observations')?.pending?.length ?? -1) === 0, '恢复后已把最新（空）值刷成功')
    ctx.engine.store.set('launch', null)
    await ctx.reload()
    await ctx.draw()
    await ctx.beatLatest()
    report(ctx, await ctx.draw(), { name: ctx.name, empty: true })
  },
})

test({
  name: '没有 ui.json（UI 从没起来过 ⇒ 允许静默的分支）',
  engine: { http: OK(job({})), noUiJson: true },
  empty: true,
})

test({
  name: 'FORGE_HOME 覆盖生效（ui.json/ui.token 都在覆盖目录）',
  engine: {
    http: OK(job({ steps: stepsOf('sync', { sync: 298000 }) })),
    forgeHome: `${fs.mkdtempSync(`${os.tmpdir()}/forge-smoke-home-`)}/.forge`,
  },
  must: ['job_KqkvQ2fBM2L6'],
})

test({
  name: '阶段条 · 表外 stage（契约漂移）⇒ 明说',
  engine: { http: OK(job({ stage: 'teleporting', steps: [{ key: 'submit', state: 'done', durationMs: 500 }] })) },
  must: ['未知阶段', 'teleporting'],
  mustNot: ['● 构建'],
})

test({
  name: '阶段条 · availability ok 但没给 stage ⇒ 明说，不猜一段',
  engine: { http: OK(job({ stage: null, steps: stepsOf('sync', { sync: 298000 }) })) },
  must: ['服务端没给当前段'],
})

// ── ⑥ 不重叠 gate（单独一段，不进场景表）────────────────────────────────────

async function gateCase() {
  const ctx = { name: '不重叠 gate', engine: null }
  console.log(`\n══════ 不重叠 gate：三次 tick，一次未 settle 的请求 ══════`)
  const engine = makeEngine({ http: { deferred: true } })
  const hooks = await loadRegister()
  await draw(hooks, engine)
  const launch = bash(engine, hooks, 'forge run')
  await new Promise((resolve) => setTimeout(resolve, 15))
  const beatOnce = () => engine.timers[0].fn()
  beatOnce()
  beatOnce()
  beatOnce()
  await new Promise((resolve) => setTimeout(resolve, 30))
  check(ctx, engine.requests.length === 1, `三次 tick 只发一次请求（实际 ${engine.requests.length}）`)
  for (const settle of engine.deferred) settle({ status: 200, ok: true, headers: {}, text: bodyOf([]) })
  await new Promise((resolve) => setTimeout(resolve, 20))
  beatOnce()
  await new Promise((resolve) => setTimeout(resolve, 20))
  check(ctx, engine.requests.length === 2, `settle 后能继续轮询（实际 ${engine.requests.length}）`)
  launch.release()
}

// ─────────────────────────── 7. 主流程 ───────────────────────────

validatePlugin()
compile()
if (MUTATION) console.log('⚠ mutation 模式：期望**变红**（至少一条断言失败）')

for (const spec of CASES) await runCase(spec)
await gateCase()

/**
 * `--mutation-scope`（去掉 `isMine` 过滤）的**预期失效集合**。
 *
 * 🔴 reviewer 口径：判据**不绑单条测试名、也不看红的条数**，而是要求下面**每一类**都至少有一条
 * 断言变红——少一类就说明那一类的覆盖消失（不是"红够数量"就算过）。
 * 空闲不再发请求之后，无窗口 / 文本引用这两类碰不到 `isMine`，改由「请求数必须是 0」钉住。
 * 这里留下仍会发请求、再被作用域挡掉的两类：工程闸门、时间闸门。
 */
const SCOPE_EXPECTED = [
  // 无窗口不再发请求，isMine 变异碰不到那条路径。覆盖留在「发了请求但不是我的」。
  '作用域 · 工程闸门',
  '作用域 · 时间闸门：早于开窗时刻',
]

/**
 * `--mutation-silent`（故障帧恒静默）的**预期失效集合**：这些**正对照**必须变红。
 *
 * 🔴 它是 reviewer 明确要求的**反向**机械证据：前向变异只证明"该报的没被漏"，反向变异才证明
 * "该报的真的报了"——没有它，「把故障卡一律删掉」这种退步也能全绿。
 */
const SILENT_EXPECTED = [
  '活动闸 · 未结束的订阅（真发起后仍在 observing）+ 断连 ⇒ 报错卡',
  '活动闸 · 窗口还开着（命令未返回）+ 断连 ⇒ 报错卡',
  '活动闸 · 首连失败（窗口开着、第一次轮询就 ECONNREFUSED）⇒ 报错卡',
  '故障 · 404 ⇒ 有活动时报（窗口开着）',
  '故障 · 401 ⇒ 有活动时报（窗口开着）',
  '表外 lifecycle（契约漂移）⇒ 可见报错，不静默丢',
  // 2026-10-15 起锚点改成 `bad` 包装器 ⇒ 两张**本会话诊断卡**也被盖住，必须一起变红：
  '作用域 · mine 被污染 ⇒ 画本会话维度的故障卡',
  '作用域 · 写 mine 失败 ⇒ 画本会话维度的故障卡',
  '活动闸 · 先真实 observing 再把 state 弄坏 + 断连 ⇒ 仍报',
  '活动闸 · 账本形状被污染 + 本轮真 observing ⇒ 仍显示',
  '活动闸 · 真 observing 后 mine 持续损坏、无终态/权威缺席 ⇒ 40 拍后仍显示',
  '活动闸 · 未决账本跨热重载：reload 后仍显示',
]

if (MUTATION) {
  let caught
  const expected = SCOPE_MUTATION ? SCOPE_EXPECTED : SILENT_MUTATION ? SILENT_EXPECTED : null
  if (expected == null) {
    caught = failedCases.length > 0
  } else {
    const missing = expected.filter((label) => !failedCases.some((one) => one.startsWith(label)))
    caught = missing.length === 0
    if (!caught) console.error(`✘ 预期失效集合里有 ${missing.length} 类没变红（该类覆盖消失）：\n  · ${missing.join('\n  · ')}`)
  }
  console.log(
    caught
      ? `✔ mutation 被检出：${failedCases.length} 条断言变红（覆盖存在）`
      : '✘ mutation 没被指定断言检出 —— 覆盖自检失败',
  )
  process.exit(caught ? 0 : 1)
}
// `通过 N 项` **行首**独立一行：CI 的 check `test-forge-cc-plugin` 拿它当证据行
//（`scripts/ci/src/registry.ts` 的 evidence.pattern）。
// ⚠ **mutation 那一轮刻意不打这一行**（上面就 return 了）：CI 的 script 里 smoke 跑两遍，
//    两遍都打的话证据行会命中两次、取到的计数变成两轮之和，读数就没意义了。
console.log(`\n通过 ${totals.pass} 项`)
console.log(`失败 ${totals.fail} 项`)
if (totals.fail > 0) {
  console.log('失败明细：')
  for (const one of failedCases) console.log(`  · ${one}`)
}
process.exit(totals.fail > 0 ? 1 : 0)
