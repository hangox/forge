// manager/scripts/checkpoint-replay.ts
//
// 阶段③：单 checkpoint 回放循环 —— checkout → sync → build → poll → 记录。
//
// 【定位】给定一个 commit sha，在**真实被 daemon watch 的** acme_android worktree 里切过去，
// 触发一次真实的 forge 远程构建，等到终态，把结果按结构化格式追加进结果文件。为后续
// "把整个分支的提交历史真实回放一遍"做准备——所以它是可重复调用的工具，不是一次性脚本。
//
// 【用法】manager/ 目录下：
//   DEVICE_TOKEN=fgd_… npx tsx scripts/checkpoint-replay.ts --sha <commit> [选项]
//
//   --sha <commit>            必填，要回放的 checkpoint
//   --apply-diff <path>       可选，checkout 之后再 `git apply` 一个 diff
//                             （故意失败演练用：验证远程报错能不能精确定位）
//   --label <名字>            结果记录里的标签，默认取 sha 前 12 位
//   --results <path>          结果 JSON（追加式），默认 docs/testing/checkpoint-replay/results.json
//   --skip-ensure-watch       跳过 ensure-watch（默认会先调一次，幂等）
//   --keep-checkout           跑完不切回原来的 HEAD（默认会切回去，避免把 worktree 留在半路）
//
// 【为什么默认仍调一次 ensure-watch】实测这个工程在 macOS 上是 watchDisabled 降级模式
// （4312 个目录 > 3500 安全上限），此时 daemon 不靠文件事件、而是在 sync-now 时**现场重新
// 全量扫描**（#28 的修复）。所以理论上 checkout 之后不需要重新 ensure-watch。但 ensure-watch
// 本身是幂等且便宜的（实测 0.7s，全量扫描很快，之前 95~125s 几乎全耗在注册 watch 上，
// 降级模式下没有这一步），所以默认调一次买个确定性，不做"应该不用吧"的假设。
// 想验证"到底用不用"就加 --skip-ensure-watch 跑对照。

import { execFile } from 'node:child_process'
import { createConnection } from 'node:net'
import { mkdir, readFile, writeFile } from 'node:fs/promises'
import { existsSync } from 'node:fs'
import { createWriteStream } from 'node:fs'
import { homedir } from 'node:os'
import { dirname, join } from 'node:path'
import { promisify } from 'node:util'
import { Readable } from 'node:stream'
import { pipeline } from 'node:stream/promises'

import { submitAndWait, BuildError } from './lib/forge-build.ts'
import { summarizeApk } from './lib/apk-compare.ts'

const execFileAsync = promisify(execFile)

const REPO = '/Users/forge-builder/Desktop/MyProjects/forge'
const WORKTREE = process.env.FORGE_WORKTREE ?? `${REPO}/acme_android`
const MANAGER_URL = process.env.MANAGER_URL ?? 'http://127.0.0.1:7878'
const RUNNER_URL = process.env.RUNNER_URL ?? 'http://100.96.64.4:7979'
const RUNNER_ID = process.env.RUNNER_ID ?? 'run_ssakKSrbv8rm'
const DEVICE_TOKEN = process.env.DEVICE_TOKEN
const SOCK = join(homedir(), '.forge', 'daemon.sock')

// 跟工程 .forge/config.toml 的 [sync] exclude 必须完全一致，否则 409 RULES_MISMATCH。
const EXCLUDE = ['.git', '.git/**', '**/build/**', '.gradle/**', '.kotlin/**', '.idea/**', '**/.DS_Store']

function arg(name: string, fallback?: string): string {
  const i = process.argv.indexOf(`--${name}`)
  const v = i >= 0 ? process.argv[i + 1] : undefined
  if (v !== undefined) return v
  if (fallback !== undefined) return fallback
  console.error(`缺少必需参数 --${name}`)
  process.exit(1)
}
const flag = (name: string) => process.argv.includes(`--${name}`)

if (!DEVICE_TOKEN) {
  console.error('缺少 DEVICE_TOKEN 环境变量（取 ~/.forge/credentials.toml 的 device_token）')
  process.exit(1)
}

const SHA = arg('sha')
const APPLY_DIFF = process.argv.includes('--apply-diff') ? arg('apply-diff') : null
const LABEL = arg('label', SHA.slice(0, 12) + (APPLY_DIFF ? '+drill' : ''))
const RESULTS = arg('results', `${REPO}/docs/testing/checkpoint-replay/results.json`)
const IMAGE_TAG = arg('image-tag', 'acme-build-env:jdk17')
const CACHE_VOLUME = arg('cache-volume', 'forge-gradle-cache')
const COMMAND = arg('command', './gradlew,:main:assembleCommonDebug,--no-daemon').split(',')
const TIMEOUT_MS = Number(arg('timeout-ms', String(90 * 60 * 1000)))

const t0 = () => Date.now()
function log(msg: string) {
  console.log(`[${new Date().toISOString().slice(11, 19)}] ${msg}`)
}

async function git(...args: string[]): Promise<string> {
  const { stdout } = await execFileAsync('git', ['-C', WORKTREE, ...args], { maxBuffer: 32 * 1024 * 1024 })
  return stdout.trim()
}

/** 往 daemon 的 unix socket 发一行 JSON、读一行响应。跟 `nc -U` 手工发是同一条通路。 */
function daemonCall(payload: unknown, timeoutMs = 40 * 60 * 1000): Promise<any> {
  return new Promise((resolve, reject) => {
    const sock = createConnection(SOCK)
    let buf = ''
    const timer = setTimeout(() => {
      sock.destroy()
      reject(new Error(`daemon 请求超时（${timeoutMs}ms）`))
    }, timeoutMs)
    sock.on('connect', () => sock.write(JSON.stringify(payload) + '\n'))
    sock.on('data', (d) => {
      buf += d.toString()
      const nl = buf.indexOf('\n')
      if (nl >= 0) {
        clearTimeout(timer)
        sock.end()
        try {
          resolve(JSON.parse(buf.slice(0, nl)))
        } catch (e) {
          reject(new Error(`daemon 响应不是合法 JSON: ${buf.slice(0, 200)}`))
        }
      }
    })
    sock.on('error', (e) => {
      clearTimeout(timer)
      reject(e)
    })
  })
}

/**
 * 从 runner 侧的构建日志里把失败位置抠出来。
 * **这不是"尽力而为的字符串匹配"**——用户明确的诉求是"我改错代码的时候，远程编译能不能返回
 * 正确的信息协助我"，所以这里要回答的是"报错精确到 task + 文件 + 行号了吗"，而不是
 * "有没有 failed 字样"。抓三类：
 *   ① `> Task :xxx:yyy FAILED`      —— 哪个 task
 *   ② `e: file:///…/X.kt:12:34 …`   —— Kotlin 编译错误的文件:行:列
 *   ③ `* What went wrong:` 之后一段 —— gradle 的结论段
 */
function extractFailure(logText: string) {
  const failedTasks = [...logText.matchAll(/> Task (\S+) FAILED/g)].map((m) => m[1])
  const kotlinErrors = [...logText.matchAll(/^\[std\w+\]\s+e: (file:\/\/\S+?):(\d+):(\d+)\s+(.*)$/gm)].map((m) => ({
    file: (m[1] ?? '').replace(/^file:\/\//, ''),
    line: Number(m[2]),
    column: Number(m[3]),
    message: (m[4] ?? '').trim(),
  }))
  const wentWrongIdx = logText.indexOf('What went wrong')
  const whatWentWrong = wentWrongIdx >= 0 ? logText.slice(wentWrongIdx, wentWrongIdx + 600) : null
  return { failedTasks: [...new Set(failedTasks)], kotlinErrors, whatWentWrong }
}

async function fetchRunnerLog(jobId: string): Promise<string> {
  const { stdout } = await execFileAsync(
    'ssh',
    ['-p', '10086', '100.96.64.4', `cat /srv/forge/logs/${jobId}.log`],
    { maxBuffer: 128 * 1024 * 1024 },
  )
  return stdout
}

async function downloadArtifact(jobId: string, index: number, jobSecret: string, dest: string): Promise<void> {
  const res = await fetch(`${RUNNER_URL}/v1/jobs/${jobId}/artifacts/${index}`, {
    // 产物端点走 X-Forge-Job-Secret，**不是** device token —— 两条刻意分开的信任链
    // （runner api/jobs.rs 文件头写明理由）。用错会拿到 401 BAD_JOB_SECRET。
    headers: { 'X-Forge-Job-Secret': jobSecret },
  })
  if (!res.ok || !res.body) throw new Error(`下载产物失败: http=${res.status}`)
  await pipeline(Readable.fromWeb(res.body as any), createWriteStream(dest))
}

async function main() {
  const originalHead = await git('rev-parse', 'HEAD')
  const originalRef = await git('rev-parse', '--abbrev-ref', 'HEAD')
  log(`worktree=${WORKTREE}`)
  log(`原 HEAD=${originalHead.slice(0, 12)} (${originalRef})`)

  const record: any = {
    label: LABEL,
    sha: SHA,
    appliedDiff: APPLY_DIFF,
    command: COMMAND,
    imageTag: IMAGE_TAG,
    cacheVolume: CACHE_VOLUME,
    startedAt: new Date().toISOString(),
  }

  try {
    // ── ① checkout ──────────────────────────────────────────────
    let ts = t0()
    log(`① checkout ${SHA.slice(0, 12)}`)
    await git('checkout', '--detach', SHA)
    record.checkoutMs = Date.now() - ts
    record.headAfterCheckout = await git('rev-parse', 'HEAD')

    if (APPLY_DIFF) {
      log(`   apply diff: ${APPLY_DIFF}`)
      await execFileAsync('git', ['-C', WORKTREE, 'apply', APPLY_DIFF], { maxBuffer: 32 * 1024 * 1024 })
      record.diffApplied = true
    }

    // ── ② ensure-watch（幂等，见文件头说明）+ sync ────────────────
    if (!flag('skip-ensure-watch')) {
      ts = t0()
      const ew = await daemonCall({ v: 1, cmd: 'ensure-watch', path: WORKTREE })
      record.ensureWatchMs = Date.now() - ts
      record.watchDisabled = ew.watchDisabled ?? null
      if (!ew.ok) throw new Error(`ensure-watch 失败: ${JSON.stringify(ew)}`)
      log(`② ensure-watch ok（${record.ensureWatchMs}ms, watchDisabled=${record.watchDisabled}）`)
    }

    ts = t0()
    log('③ sync-now')
    const sync = await daemonCall({ v: 1, cmd: 'sync-now', path: WORKTREE, runnerId: RUNNER_ID, httpUrl: RUNNER_URL })
    record.syncMs = Date.now() - ts
    if (!sync.ok) {
      record.status = 'sync-failed'
      record.error = sync.error
      log(`   ✗ sync 失败: ${String(sync.error).slice(0, 200)}`)
      return
    }
    record.manifestVersion = sync.manifestVersion
    record.pushedFiles = sync.pushedFiles
    log(`   sync ok（${record.syncMs}ms, manifestVersion=${sync.manifestVersion}, pushedFiles=${sync.pushedFiles}）`)

    // ── ④ build + poll ──────────────────────────────────────────
    log('④ 提交构建并等待终态')
    const outcome = await submitAndWait({
      managerUrl: MANAGER_URL,
      runnerUrl: RUNNER_URL,
      deviceToken: DEVICE_TOKEN!,
      project: 'acme_android',
      exclude: EXCLUDE,
      command: COMMAND,
      artifacts: ['**/build/outputs/**/*.apk'],
      imageTag: IMAGE_TAG,
      cacheVolume: CACHE_VOLUME,
      javaHome: '/usr/lib/jvm/java-17-openjdk-amd64',
      timeoutMs: TIMEOUT_MS,
      onStep: (n, d) => log(`   [${n}]${d ? ' ' + d : ''}`),
    })
    record.jobId = outcome.jobId
    record.status = outcome.status
    record.buildMs = outcome.buildMs
    record.error = outcome.error
    log(`   终态=${outcome.status}（${Math.round(outcome.buildMs / 1000)}s）`)

    // ── ⑤ 记录 ──────────────────────────────────────────────────
    if (outcome.status === 'succeeded' && outcome.artifacts.length > 0) {
      const a = outcome.artifacts[0]!
      const dest = `/tmp/forge-replay-${LABEL}.apk`
      await downloadArtifact(outcome.jobId, a.index, outcome.jobSecret, dest)
      const sum = await summarizeApk(dest)
      // 产物指标**不只记文件体积**：体积噪声可达 MB 级（见 lib/apk-compare.ts 文件头的实测），
      // entryDataTotal 才是可比的内容量指标。
      record.artifact = {
        name: a.name,
        reportedSha256: a.sha256,
        localSha256: sum.sha256,
        sha256Match: a.sha256 === sum.sha256,
        fileSize: sum.fileSize,
        entryCount: sum.entryCount,
        entryDataTotal: sum.entryDataTotal,
        paddingOverhead: sum.paddingOverhead,
        localPath: dest,
      }
      log(`   产物 ${a.name} entryDataTotal=${sum.entryDataTotal} (体积 ${sum.fileSize}，填充 ${sum.paddingOverhead})`)
    } else if (outcome.status !== 'succeeded') {
      const logText = await fetchRunnerLog(outcome.jobId).catch(() => '')
      record.failure = extractFailure(logText)
      log(`   失败定位: tasks=${JSON.stringify(record.failure.failedTasks)} kotlinErrors=${record.failure.kotlinErrors.length}`)
      for (const e of record.failure.kotlinErrors.slice(0, 5)) {
        log(`     ${e.file}:${e.line}:${e.column}  ${e.message}`)
      }
    }
  } catch (err: any) {
    record.status = record.status ?? 'error'
    record.error = err instanceof BuildError ? `${err.message} ${JSON.stringify(err.detail).slice(0, 300)}` : String(err?.message ?? err)
    log(`✗ ${record.error}`)
  } finally {
    record.finishedAt = new Date().toISOString()
    if (!flag('keep-checkout')) {
      try {
        if (APPLY_DIFF) await git('checkout', '--', '.')
        await git('checkout', originalRef === 'HEAD' ? originalHead : originalRef)
        log(`已切回 ${originalRef}`)
      } catch (e: any) {
        log(`切回原分支失败（需要人工处理）: ${e?.message}`)
      }
    }
    await mkdir(dirname(RESULTS), { recursive: true })
    const prev = existsSync(RESULTS) ? JSON.parse(await readFile(RESULTS, 'utf8')) : []
    prev.push(record)
    await writeFile(RESULTS, JSON.stringify(prev, null, 2) + '\n')
    log(`结果已追加到 ${RESULTS}`)
    console.log(JSON.stringify(record, null, 2))
  }
}

main()
