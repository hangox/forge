// manager/scripts/checkpoint-replay-batch.ts
//
// 批量回放驱动：读 checkpoint 列表 → 逐个调用 `checkpoint-replay.ts` → 汇总。
//
// 【为什么单独一个驱动，而不是写个 for 循环】117 个 checkpoint × 4~6 分钟 ≈ 8~11 小时，
// 这个量级下"中途断了要能接着跑""某一个失败不能拖垮整批""随时能看到进度"都不是锦上添花，
// 是必须的。这三件事就是这个脚本存在的全部理由。
//
// 【只回放本地编译通过的 checkpoint】用户的原话是"每个点先确定本地编译是没问题的，才送过去
// 编译"。所以默认 `--only-passed`：跳过本地扫描标记 `passed:false` 的提交——那些提交本地
// 就编不过，送到远端只会得到一个可以预见的失败，既浪费 5 分钟，也证明不了远端的任何事。
// 想连失败的也一起跑（比如专门验证远端报错质量）就加 `--include-failed`。
//
// 【断点续跑】以 `results.json` 里已有的 label 为准跳过——不是靠序号或者外部状态文件，
// 因为结果文件本来就是唯一真相源，用它当进度记录不会出现"进度说跑完了但结果里没有"这种
// 两处状态不一致的情况。
//
// 【但"已有记录"不等于"已经跑完"】只有真正拿到构建终态（succeeded/failed/canceled/expired）
// 才算这个 checkpoint 有结论；`sync-failed`/`error` 是**还没跑到构建**就断了，属于要重试的，
// 不能当成"已完成"跳过——否则一次瞬时故障会让这个 checkpoint 永远缺一个结论，而且从统计上
// 看还像是"跑过了"。这个区分是实跑中撞出来的：cp-013 撞上 409 WORKSPACE_RESERVED
// （上一个 job 的 workspace 预留还没释放，3 秒后就发起了下一次同步），是纯瞬时竞争。
//
// 用法（manager/ 目录下）：
//   DEVICE_TOKEN=fgd_… npx tsx scripts/checkpoint-replay-batch.ts \
//     --checkpoints ../docs/testing/checkpoint-scan-286985/checkpoints-0-15.json
//
//   --checkpoints <path>   必填，checkpoint 列表 JSON（scan.ts 的产物）
//   --limit N              只跑前 N 个（先小规模验证驱动本身）
//   --include-failed       连本地编译失败的 checkpoint 也回放（默认跳过）
//   --results <path>       结果文件，默认与 checkpoint-replay.ts 一致
//   --build-command <cmd>  透传给 checkpoint-replay.ts

import { spawn } from 'node:child_process'
import { existsSync } from 'node:fs'
import { readFile } from 'node:fs/promises'

const REPO = '/Users/forge-builder/Desktop/MyProjects/forge'

function arg(name: string, fallback?: string): string {
  const i = process.argv.indexOf(`--${name}`)
  const v = i >= 0 ? process.argv[i + 1] : undefined
  if (v !== undefined) return v
  if (fallback !== undefined) return fallback
  console.error(`缺少必需参数 --${name}`)
  process.exit(1)
}
const flag = (n: string) => process.argv.includes(`--${n}`)

const CHECKPOINTS = arg('checkpoints')
const RESULTS = arg('results', `${REPO}/docs/testing/checkpoint-replay/results.json`)
const LIMIT = Number(arg('limit', '0'))
const BUILD_COMMAND = arg('build-command', './gradlew,:main:assembleCommonDebug,--no-daemon')

/** 拿到这些状态才算这个 checkpoint 有结论；其余（sync-failed/error）都要重试。 */
const BUILD_TERMINAL = new Set(['succeeded', 'failed', 'canceled', 'expired'])
/** 上一个 job 的 workspace 预留释放有滞后，紧接着发起同步会撞 409；退避后重试。 */
const RETRY_DELAY_MS = 20000
const MAX_ATTEMPTS = 3

function log(msg: string) {
  console.log(`[${new Date().toISOString().slice(11, 19)}] ${msg}`)
}

function runOne(sha: string, label: string): Promise<number> {
  return new Promise((resolve) => {
    const child = spawn(
      'npx',
      ['tsx', 'scripts/checkpoint-replay.ts', '--sha', sha, '--label', label, '--results', RESULTS, '--command', BUILD_COMMAND, '--timeout-ms', String(90 * 60 * 1000)],
      { cwd: `${REPO}/manager`, stdio: ['ignore', 'pipe', 'pipe'], env: process.env },
    )
    // 子进程输出转发但加缩进，批量跑的时候能一眼分清哪些是子步骤
    child.stdout.on('data', (d) => process.stdout.write(String(d).replace(/^/gm, '    ')))
    child.stderr.on('data', (d) => process.stderr.write(String(d).replace(/^/gm, '    ')))
    child.on('close', (code) => resolve(code ?? -1))
  })
}

async function main() {
  const raw = JSON.parse(await readFile(CHECKPOINTS, 'utf8'))
  let items: any[] = Array.isArray(raw) ? raw : (raw.checkpoints ?? [])
  const total0 = items.length

  if (!flag('include-failed')) {
    const before = items.length
    items = items.filter((x) => x.passed !== false)
    if (before !== items.length) log(`跳过 ${before - items.length} 个本地编译未通过的 checkpoint（--include-failed 可包含）`)
  }
  if (LIMIT > 0) items = items.slice(0, LIMIT)

  // 断点续跑：只有拿到构建终态的才算跑完（见上面注释）。同一个 label 可能因为重试有多条
  // 记录，以**最后一条**为准。
  const done = new Set<string>()
  if (existsSync(RESULTS)) {
    const last = new Map<string, any>()
    for (const r of JSON.parse(await readFile(RESULTS, 'utf8'))) last.set(r.label, r)
    for (const [label, r] of last) if (BUILD_TERMINAL.has(r.status)) done.add(label)
  }

  const todo = items.filter((x) => !done.has(labelFor(x)))
  log(`checkpoint 列表 ${total0} 个 → 本次待跑 ${todo.length} 个（已完成 ${items.length - todo.length} 个，跳过）`)

  const started = Date.now()
  const tally: Record<string, number> = {}
  for (const [i, item] of todo.entries()) {
    const label = labelFor(item)
    log(`━━ [${i + 1}/${todo.length}] ${label}  ${String(item.subject ?? '').slice(0, 50)}`)
    const t = Date.now()
    let status = ''
    for (let attempt = 1; attempt <= MAX_ATTEMPTS; attempt++) {
      const code = await runOne(item.sha, label)
      // 结果的真相在 results.json 里（子进程写的），这里只读回来看这一条的终态。
      // 重试会追加多条同 label 记录，取最后一条。
      const all = JSON.parse(await readFile(RESULTS, 'utf8'))
      const recs = all.filter((r: any) => r.label === label)
      const rec = recs[recs.length - 1]
      status = rec?.status ?? `exit-${code}`
      if (BUILD_TERMINAL.has(status)) break
      if (attempt < MAX_ATTEMPTS) {
        log(`   ⟳ ${status}（第 ${attempt} 次未跑到构建终态），${RETRY_DELAY_MS / 1000}s 后重试：${String(rec?.error ?? '').slice(0, 120)}`)
        await new Promise((r) => setTimeout(r, RETRY_DELAY_MS))
      }
    }
    tally[status] = (tally[status] ?? 0) + 1
    const elapsed = Math.round((Date.now() - t) / 1000)
    const eta = Math.round(((Date.now() - started) / (i + 1)) * (todo.length - i - 1) / 60000)
    log(`   → ${status}（${elapsed}s）｜累计 ${JSON.stringify(tally)}｜剩余约 ${eta} 分钟`)
  }
  log(`全部完成：${JSON.stringify(tally)}`)
}

function labelFor(item: any): string {
  const idx = item.index ?? 0
  return `cp-${String(idx).padStart(3, '0')}-${item.sha.slice(0, 12)}`
}

main()
