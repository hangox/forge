#!/usr/bin/env node --experimental-strip-types
// P0 承重：S08（mtime 不可单独授权免传）、S09（同长不同 bytes 必须识别）、
// R04（删除/写入失败不得吞错放行）。
//
// 依赖同一套环回（env.sh up 后传 COMPOSE_PROJECT_NAME 等）。
// 跑法：node --experimental-strip-types tests/integration/scenarios/sync-reconcile-p0.ts
//
// 老基线预期：S08/S09 行为按实际 SyncStats+oracle 如实记红/绿；R04 无注入原语
// 时登记缺口，不用 sleep 或假失败冒充。

import { spawn, spawnSync } from 'node:child_process'
import { mkdirSync, writeFileSync, existsSync, readdirSync, statSync, lstatSync, readFileSync, rmSync } from 'node:fs'
import path from 'node:path'
import { createLoopbackProject, resolveManagerBaseUrl } from './loopback-project.mjs'
import { queryJobRow } from './manager-db.mjs'
import { reconcileTree, selfRedCheck, verifyPreRead, selfRedPreRead } from './sync-reconcile-lib.mjs'

const PROJECT = requireEnv('COMPOSE_PROJECT_NAME')
const FORGE_TEST_ROOT = requireEnv('FORGE_TEST_ROOT')
const FIXTURE_IMAGE = requireEnv('FIXTURE_IMAGE_TAG')
const BOOTSTRAP_KEY = process.env.FORGE_BOOTSTRAP_KEY ?? 'forge-test-bootstrap-key'
const CLIENT = `${PROJECT}-client`
const MANAGER = `${PROJECT}-manager`
const MANAGER_URL_IN_NET = 'http://manager-control:7878'
const EVIDENCE = path.resolve(process.env.RECONCILE_EVIDENCE ?? 'docs/acceptance/evidence/2026-10-22-source-reconcile')
const NETWORK_MODE = process.env.RECONCILE_NET_MODE ?? 'prefer-iroh'

function requireEnv(name: string): string {
  const v = process.env[name]
  if (!v) {
    console.error(`缺少环境变量 ${name}`)
    process.exit(2)
  }
  return v
}

function sh(cmd: string, args: string[]) {
  // 成功时也合并 stdout+stderr：git 降级提示走 eprintln，只收 stdout 会把
  // 「本次走全量同步」这类关键阶段信息丢掉（c1b R04 误判根因之一）。
  const r = spawnSync(cmd, args, { encoding: 'utf8' })
  const out = `${r.stdout ?? ''}${r.stderr ?? ''}`
  return { ok: r.status === 0, status: r.status ?? -1, out }
}
const execClient = (script: string) => sh('docker', ['exec', CLIENT, 'sh', '-c', script])

/** 结果分栏：pass=产品硬过；contract-signal=契约信号（如 mode=none）；inconclusive=信息/不确定；fail=预期相反。 */
type Category = 'pass' | 'contract-signal' | 'inconclusive' | 'not-run' | 'fail'
const results: Array<{ name: string; ok: boolean; category: Category; detail: string }> = []
const failures: string[] = []
function record(name: string, ok: boolean, detail: string, category: Category = ok ? 'pass' : 'fail') {
  // 失败退出 **只** 由 category==='fail' 驱动；inconclusive/contract-signal 不进 failures。
  // 真正应满足的契约若违背，调用方必须显式传 'fail'，不能借 inconclusive 免死。
  const cat: Category = ok && category === 'fail' ? 'pass' : (!ok && category === 'pass' ? 'fail' : category)
  const shownOk = cat === 'fail' ? false : ok && cat !== 'inconclusive' && cat !== 'not-run'
  console.log(`${shownOk ? '✅' : cat === 'inconclusive' || cat === 'not-run' ? 'ℹ️' : '❌'} [${cat}] ${name}${shownOk || cat === 'inconclusive' || cat === 'not-run' ? '' : `: ${detail}`}`)
  results.push({ name, ok: shownOk, category: cat, detail })
  if (cat === 'fail') failures.push(name)
}
function info(name: string, detail: string) {
  // 不得计入 pass 分母，也不进 failures
  console.log(`ℹ️ [inconclusive] ${name}${detail ? `: ${detail}` : ''}`)
  results.push({ name: `[info] ${name}`, ok: false, category: 'inconclusive', detail })
}
/** 落盘前脱敏：query token、Authorization、fgp_/fgt_ 等。 */
function redactLogs(text: string): string {
  return text
    .replace(/\bt=[A-Za-z0-9_-]{8,}/g, 't=<redacted>')
    .replace(/Bearer\s+\S+/gi, 'Bearer <redacted>')
    .replace(/\bfg[pt]_[A-Za-z0-9_-]+/g, '<redacted-token>')
    .replace(/token[=:]\s*\S+/gi, 'token=<redacted>')
}
function saveEvidence(file: string, text: string) {
  mkdirSync(EVIDENCE, { recursive: true })
  writeFileSync(path.join(EVIDENCE, file), redactLogs(text))
}
/** runner 日志关联：优先 request_id_digest；否则 docker logs --timestamps --since/--until 本 attempt 宿主时间窗 + 唯一 victim。空窗=采集失败≠无错误。 */
function runnerLogForJob(
  jobId: string | null,
  opts: { clientOut?: string; t0?: number; t1?: number; uniquePath?: string } = {},
): { text: string; scoped: boolean; reason: string; requestIds: string[]; windowLines: number } {
  const reqIds = [...(opts.clientOut ?? '').matchAll(/request_id_digest=([^\s/]+)/g)].map((m) => m[1])
  const name = opts.uniquePath?.split('/').pop() ?? opts.uniquePath
  // Docker 宿主时间窗（ms → RFC3339）；--timestamps 便于核窗口确有行
  const since = opts.t0 ? new Date(Math.max(0, opts.t0 - 3000)).toISOString() : undefined
  const until = opts.t1 ? new Date(opts.t1 + 3000).toISOString() : undefined
  const logArgs = ['logs', '--timestamps', ...(since ? ['--since', since] : []), ...(until ? ['--until', until] : []), `${PROJECT}-runner`]
  const raw = sh('docker', logArgs)
  const text = redactLogs(raw.out)
  const lines = text.split('\n').filter((l) => l.trim())
  const windowLines = lines.length

  // 1) request_id_digest
  for (const rid of reqIds) {
    const hit = lines.filter((l) => l.includes(rid))
    if (hit.length) {
      const idx = lines.indexOf(hit[0])
      return {
        text: lines.slice(Math.max(0, idx - 10), idx + 40).join('\n'),
        scoped: true,
        reason: `scoped request_id_digest=${rid.slice(0, 16)}…`,
        requestIds: reqIds,
        windowLines,
      }
    }
  }
  // 2) 本 attempt 时间窗内唯一 victim 路径（禁止全文搜）
  if (name) {
    const hits = lines.filter((l) => l.includes(name))
    if (hits.length) {
      const idx = lines.indexOf(hits[0])
      return {
        text: lines.slice(Math.max(0, idx - 10), idx + 40).join('\n'),
        scoped: true,
        reason: `scoped host-window+uniquePath=${name} (hits=${hits.length} windowLines=${windowLines})`,
        requestIds: reqIds,
        windowLines,
      }
    }
    return {
      text: lines.join('\n'),
      scoped: false,
      reason: windowLines === 0
        ? `采集失败：窗口内 0 行 runner 日志（≠证明无错误）`
        : `窗口 ${windowLines} 行无 ${name} 命中，关联证据不足（不全文搜）`,
      requestIds: reqIds,
      windowLines,
    }
  }
  return {
    text: lines.join('\n'),
    scoped: false,
    reason: '无 request_id/时间窗/唯一路径',
    requestIds: reqIds,
    windowLines,
  }
}

function parseSync(out: string) {
  const m = out.match(/同步完成（([^）]+)）：(\d+) 个文件 · ([^ ·]+)/)
    ?? out.match(/✓ 同步 [^\n]*（([^ ]+) (\d+) 个文件，([^ ·]+)/)
  return m ? { mode: m[1], files: Number(m[2]), bytesHuman: m[3] } : null
}

function forgeRun(label: string, extraArgs = '--ticks 1') {
  console.log(`\n── forge run [${label}] ──`)
  // 普通用例：显式不开启 test-hooks 停点（test-hooks 编入 ≠ 每条命令开启）
  const r = execClient(`cd /work && unset FORGE_TEST_RENDEZVOUS_DIR && forge run -- ${extraArgs}`)
  const jobId = (r.out.match(/job_[A-Za-z0-9_-]+/) || [])[0] ?? null
  const row: any = jobId ? queryJobRow(MANAGER, jobId, ['status', 'error', 'workspace_tag', 'sync_stats']) : null
  const sync = parseSync(r.out)
  console.log(`   exit=${r.status} job=${jobId} sync=${JSON.stringify(sync)} manager=${JSON.stringify(row)}`)
  saveEvidence(`p0-${label}.log`, r.out)
  saveEvidence(`p0-${label}-job.json`, JSON.stringify({ jobId, row, sync, exit: r.status }, null, 2))
  return { ...r, jobId, row, sync }
}

function srcRootFor(run: any) {
  const wsBase = `${FORGE_TEST_ROOT}/runner/ws/${created.projectId}/${created.name}`
  const shards = existsSync(wsBase) ? readdirSync(wsBase).filter((d) => statSync(path.join(wsBase, d)).isDirectory()).sort() : []
  const tag = run.row?.workspace_tag ?? null
  const shard = tag && shards.includes(tag) ? tag : shards[0]
  return path.join(wsBase, shard, 'src')
}

function oracle(label: string, run: any, expected: Record<string, any>, ignoreGhost = ['build', '.forge']) {
  const srcRoot = srcRootFor(run)
  const rec = reconcileTree(srcRoot, expected, { ignoreGhostPrefixes: ignoreGhost })
  saveEvidence(`p0-${label}-oracle.json`, JSON.stringify(rec, null, 2))
  const pre = path.join(srcRoot, 'build', 'pre-read-manifest.txt')
  const preText = existsSync(pre) ? readFileSync(pre, 'utf8') : null
  saveEvidence(`p0-${label}-pre-read.txt`, preText ?? '(missing)\n')
  const preRec = verifyPreRead(expected, preText ?? '', ['payload.bin', 'src/input.txt'])
  record(`${label} pre-read 字节比对 hash/size/type`, preRec.ok, JSON.stringify(preRec.mismatches))
  record(`${label} oracle`, rec.ok, JSON.stringify(rec.mismatches))
  return rec
}

function writeProjectFile(rel: string, content: string, mtime?: Date) {
  const abs = `/work/${rel}`
  execClient(`mkdir -p "$(dirname '${abs}')"`)
  execClient(`printf '%s' '${content.replace(/'/g, `'\\''`)}' > '${abs}'`)
  // 夹具期望 644：写入时显式 chmod 并立刻验证；禁止 expected 改 666 或忽略 mode 换绿
  execClient(`chmod 644 '${abs}'`)
  const chk = execClient(`stat -c '%a %s' '${abs}' 2>/dev/null || stat -f '%Lp %z' '${abs}'`)
  if (!/^644\s/.test(chk.out.trim())) {
    record(`writeProjectFile ${rel} 写后 mode 必须 644`, false, `stat=${chk.out.trim()}`, 'fail')
  }
  if (mtime) {
    const epoch = Math.floor(mtime.getTime() / 1000)
    execClient(`touch -d @${epoch} '${abs}'`)
    execClient(`chmod 644 '${abs}'`)
  }
}

// ── 启动 ────────────────────────────────────────────────────────────────────
console.log('══ P0：S08 / S09 / R04 ══')
mkdirSync(EVIDENCE, { recursive: true })
const sr = selfRedCheck(path.join(EVIDENCE, '.selfred-tmp-p0'))
record('oracle 自红', sr.ok, JSON.stringify(sr.cases.filter((c: any) => !c.ok)))
const pr = selfRedPreRead()
record('pre-read 字节自证（错 sha/size/缺行必须红）', pr.ok, JSON.stringify(pr.cases.filter((c: any) => !c.ok)))
if (!sr.ok || !pr.ok) process.exit(3)

const created = await createLoopbackProject(resolveManagerBaseUrl(PROJECT), BOOTSTRAP_KEY, 'p0-s08')
console.log(`   project=${created.name}`)
execClient('rm -rf /root/.forge /work && mkdir -p /root/.forge /work/.forge')
execClient(`cat > /work/.forge/config.toml <<'EOF'
name = "${created.name}"
token = "${created.token}"
manager_url = "${MANAGER_URL_IN_NET}"

[images.build]
source = "registry"
image = "${FIXTURE_IMAGE}"

[run]
image = "build"
artifacts = ["build/out.txt"]
EOF`)
execClient(`printf '[network]\\nmode = "%s"\\n' '${NETWORK_MODE}' >> /root/.forge/config.toml`)

// 基线树：src/input.txt canary + payload.bin（同内容/同长对照用）
const PAYLOAD = 'P0-payload-v1\n'
writeProjectFile('src/input.txt', 'p0-canary-base\n')
writeProjectFile('payload.bin', PAYLOAD)
const baseExpected = {
  'src/input.txt': { type: 'file' as const, content: 'p0-canary-base\n', mode: 0o644 },
  'payload.bin': { type: 'file' as const, content: PAYLOAD, mode: 0o644 },
  '.gitignore': { type: 'file' as const, content: 'ignored.txt\n', mode: 0o644 },
}
execClient(`printf 'ignored.txt\\n' > /work/.gitignore`)
execClient(`chmod 644 /work/.gitignore`)
// 同步前 client lstat+bytes 存证（mode 666 定性用，不猜 umask）
{
  const preSync = execClient(`stat -c '%n %a %s' /work/src/input.txt /work/payload.bin /work/.gitignore 2>/dev/null || stat -f '%N %Lp %z' /work/src/input.txt /work/payload.bin /work/.gitignore`)
  const preSha = execClient(`sha256sum /work/src/input.txt /work/payload.bin /work/.gitignore 2>/dev/null || shasum -a 256 /work/src/input.txt /work/payload.bin /work/.gitignore`)
  saveEvidence('p0-pre-sync-client-lstat.txt', `## before sync client lstat\n${preSync.out}\n## sha\n${preSha.out}`)
  info('同步前 client lstat 已存', preSync.out.trim().split('\n').join(' | ').slice(0, 160))
}

// ── S08-a：同内容 touch（只改 mtime）──
// 每次测量都是真实 `forge run`（含构建），不用两次只 sync 不构建证明收敛。
console.log('\n══ S08-a 同内容 touch（中间含真实构建）══')
const r1 = forgeRun('s08-prep')
record('S08 prep 成功', r1.ok && r1.row?.status === 'succeeded', `exit=${r1.status}`)
oracle('s08-prep', r1, baseExpected)
// mode 666 分诊：client /work lstat+原始 bytes vs runner pre-read（不猜 umask）
{
  const src08 = srcRootFor(r1)
  const clientLs = execClient(`stat -c '%n %a %s' /work/src/input.txt /work/payload.bin /work/.gitignore 2>/dev/null || stat -f '%N %Lp %z' /work/src/input.txt /work/payload.bin /work/.gitignore`)
  const clientSha = execClient(`sha256sum /work/src/input.txt /work/payload.bin 2>/dev/null || shasum -a 256 /work/src/input.txt /work/payload.bin`)
  const preT = existsSync(path.join(src08, 'build/pre-read-manifest.txt'))
    ? readFileSync(path.join(src08, 'build/pre-read-manifest.txt'), 'utf8') : ''
  saveEvidence('p0-mode666-client-vs-preread.txt',
    `## client lstat\n${clientLs.out}\n## client sha\n${clientSha.out}\n## runner pre-read\n${preT}`)
  info('mode666 对照已存', clientLs.out.trim().split('\n')[0] ?? '')
}

const future = new Date(Date.now() + 3600_000)
writeProjectFile('payload.bin', PAYLOAD, future) // 同内容、mtime 变
const r2 = forgeRun('s08-touch')
record('S08 touch 后仍成功', r2.ok && r2.row?.status === 'succeeded', `exit=${r2.status}`)
oracle('s08-touch', r2, baseExpected)
const s08a = r2.sync
// 口径：files/bytes 是 planner 条数与 tar_len，不能自证「正文未重传」。
// mode=none 为契约信号；正文免传须独立计量（真实发送字节/meter/正文 part=0）。
const s08aNone = !!s08a && (s08a.mode === 'none' || s08a.mode === 'None')
record('S08 同内容 touch：mode=none 契约信号（正文分项尚未独立测量）', s08aNone,
  `syncStats=${JSON.stringify(s08a)}（正文传输量未独立计量，不以 files/tar_len 判通过）`,
  s08aNone ? 'contract-signal' : 'fail')

// ── S09：同长不同 bytes、保持 mtime ──
console.log('\n══ S09 同长改 bytes 保持 mtime ══')
const SAME_LEN_OLD = Buffer.alloc(16, 0x41)
const SAME_LEN_NEW = Buffer.from(SAME_LEN_OLD)
SAME_LEN_NEW[8] = 0x42
writeProjectFile('payload.bin', SAME_LEN_NEW.toString('latin1'))
// 把 mtime 拨回较早时刻（模拟“元数据没变”）
execClient(`touch -d @1000000000 /work/payload.bin`)
const r3 = forgeRun('s09-same-size-diff')
record('S09 后成功', r3.ok && r3.row?.status === 'succeeded', `exit=${r3.status}`)
oracle('s09-same-size-diff', r3, {
  ...baseExpected,
  'payload.bin': { type: 'file', content: SAME_LEN_NEW, mode: 0o644 },
})
// 硬判据：oracle 通过即证明识别了内容差异（不是盲信 mtime）
const rec09 = JSON.parse(readFileSync(path.join(EVIDENCE, 'p0-s09-same-size-diff-oracle.json'), 'utf8'))
record('S09 同长不同 bytes 被识别并送达（oracle 无 bytes mismatch）', rec09.ok,
  JSON.stringify(rec09.mismatches))

// ── S08-b：同内容原样重写（非 touch）──
console.log('\n══ S08-b 同内容原样重写 ══')
writeProjectFile('payload.bin', SAME_LEN_NEW.toString('latin1')) // 同字节，新 mtime
const r4 = forgeRun('s08-rewrite-same')
record('S08-b 成功', r4.ok && r4.row?.status === 'succeeded', `exit=${r4.status}`)
oracle('s08-rewrite-same', r4, {
  ...baseExpected,
  'payload.bin': { type: 'file', content: SAME_LEN_NEW, mode: 0o644 },
})
const s08b = r4.sync
const s08bNone = !!s08b && (s08b.mode === 'none' || s08b.mode === 'None')
record('S08 同内容重写：mode=none 契约信号（正文分项尚未独立测量）', s08bNone,
  `syncStats=${JSON.stringify(s08b)}`,
  s08bNone ? 'contract-signal' : 'fail')

// ── R04：删除/写入失败不得吞错放行 ────────────────────────────────────────
// 【c1b/c2 勘误】file→dir + 本地删除 **进不了 deletes**：
//   manifest() 会 refresh_entries_from_disk，file→dir ⇒ removals（不保留 File、不加入 child）。
//   L 无、R 无 ⇒ 无 delete 计划，EISDIR-on-delete 对当前语义 **不适用**（不改产品硬凑）。
// 【本切片】写入失败：远端 file→dir，本地 **保留并改内容** ⇒ L 有 R 无 ⇒ upsert；
//   changeset 落位碰到目录应 IO 失败。删除失败（plan 时 File、apply 前变 dir）需产品 hook，not-run。
console.log('\n══ R04 写入失败传播（file→dir 顶替 + 本地 upsert）══')
{
  const noGit = execClient('test ! -e /work/.git && echo NO_GIT || echo HAS_GIT')
  record('R04 激活①：工程无 .git（有利于 changeset，不自动保证）', noGit.out.includes('NO_GIT'), noGit.out.trim())

  writeProjectFile('payload.bin', 'r04-payload-pad\n')
  writeProjectFile('src/input.txt', 'r04-canary-UNIQUE\n')
  writeProjectFile('src/extra.txt', 'r04-pad-2\n')
  writeProjectFile('victim.txt', 'victim-body-A\n')
  const r04a = forgeRun('r04-seed')
  record('R04 轮1 victim.txt 同步成功', r04a.ok && r04a.row?.status === 'succeeded', `exit=${r04a.status}`)
  const seedMode = r04a.sync?.mode ?? null
  // File 基线必须来自本轮 seed 后的 remote 实态，不预造恒真变量
  const srcRoot04 = srcRootFor(r04a)
  const victimAbs = path.join(srcRoot04, 'victim.txt')
  // lstat：不跟随 symlink 冒充普通文件
  const seedIsFile = existsSync(victimAbs) && lstatSync(victimAbs).isFile()
  // seed 可为 full（首轮常见）；目标失败轮才是 changeset 门闩。门闩=seed 成功 + victim File 基线。
  record('R04 激活①b：seed 成功且建立 File/remote 基线（full 亦可）',
    r04a.ok && r04a.row?.status === 'succeeded' && seedIsFile,
    `seedMode=${seedMode} seedIsFile=${seedIsFile}`,
    r04a.ok && r04a.row?.status === 'succeeded' && seedIsFile ? 'pass' : 'fail')

  record('R04 激活②：轮1 后 src 上 victim.txt 为文件', seedIsFile, victimAbs)

  // 远端：file → 非空目录（refresh 会从 R 移除 victim 条目）
  if (existsSync(victimAbs)) rmSync(victimAbs, { force: true, recursive: true })
  mkdirSync(victimAbs, { recursive: true })
  writeFileSync(path.join(victimAbs, 'child'), 'x\n')

  // 本地：保留 victim 并改内容 → 计划应为 upsert（不是 delete）
  writeProjectFile('victim.txt', 'victim-body-B-CHANGED\n')
  const r04wt0 = Date.now()
  const r04b = forgeRun('r04-write-fail')
  const r04wt1 = Date.now()
  const mode2 = r04b.sync?.mode ?? null
  const mode2Known = ['incremental', 'none', 'full', 'Incremental', 'None', 'Full'].includes(mode2 ?? '')
  record('R04 激活③：轮2 传输 mode 可判定（null=unknown）', mode2Known,
    `mode2=${mode2Known ? mode2 : 'unknown'}`, mode2Known ? 'pass' : 'inconclusive')

  const runnerLogs = runnerLogForJob(r04b.jobId, {
    clientOut: r04b.out, t0: r04wt0, t1: r04wt1, uniquePath: 'victim.txt',
  })
  saveEvidence('p0-r04-runner-logs.txt',
    `# ${runnerLogs.reason} scoped=${runnerLogs.scoped} reqIds=${JSON.stringify(runnerLogs.requestIds)} t0=${r04wt0} t1=${r04wt1} windowLines=${runnerLogs.windowLines}\n${runnerLogs.text}`)

  const jobOk = r04b.ok && r04b.row?.status === 'succeeded'
  const residueDir = existsSync(victimAbs) && statSync(victimAbs).isDirectory()
  // 无 jobId / 日志未命中本 job 时，不得用全文认定目标错误
  const combined = runnerLogs.scoped
    ? `${r04b.out}\n${JSON.stringify(r04b.row)}\n${runnerLogs.text}`
    : `${r04b.out}\n${JSON.stringify(r04b.row)}`
  // 目标错误收窄：具体操作 + victim 路径语义 + errno/OS 文案；禁用泛词 rename/落位/staging
  const targetIoErr = runnerLogs.scoped
    && /删除\s*victim\.txt\s*失败|remove_file|unlink|EISDIR|ENOTEMPTY|EPERM|os error 1\b|os error 21\b|Operation not permitted|Is a directory|directory not empty/i.test(combined)
  const builtCanary = existsSync(path.join(srcRoot04, 'build', 'pre-read-manifest.txt'))
    || (existsSync(path.join(srcRoot04, 'build', 'out.txt'))
      && readFileSync(path.join(srcRoot04, 'build', 'out.txt'), 'utf8').includes('r04-canary-UNIQUE'))

  // 删除形态（本地删 + 远端 file→dir）：refresh 后 wire 无 victim、计划无 delete ⇒ 不适用
  info('R04 删除形态 NA：refresh_entries_from_disk 会移除 file→dir 条目，进不了 deletes（不改产品、不重跑期待 EISDIR-on-delete）',
    'delete-path vs refresh = not-applicable')

  // GREEN 不以 mode 门闩（none≠apply；失败时 sync_stats 可空）。
  // 必须：本 job changeset/apply 阶段证据 + 操作/victim/errno + 未构建。
  const applyStage = runnerLogs.scoped && /changeset|SyncChangeset|apply/i.test(combined)
  const victimOp = /victim\.txt/i.test(combined) && /EISDIR|ENOTEMPTY|os error 21|Is a directory|remove_file|unlink/i.test(combined)

  let verdict: string
  if (targetIoErr && applyStage && victimOp && !jobOk && !builtCanary && residueDir) verdict = 'GREEN_target_write_io_error'
  else if (targetIoErr && jobOk) verdict = 'RED_error_swallowed_but_job_ok'
  else if (jobOk && !residueDir) verdict = 'NA_injection_not_triggered'
  else if (jobOk && residueDir) verdict = 'AMBIGUOUS_job_ok_residue_without_target_error'
  else verdict = 'INCONCLUSIVE_other'

  if (verdict === 'GREEN_target_write_io_error') {
    record('R04 目标 IO 错误已传播（apply 阶段+victim+errno）且 job 未成功', true, combined.slice(-300))
    record('R04 构建未执行', !builtCanary, `builtCanary=${builtCanary}`)
  } else if (verdict === 'RED_error_swallowed_but_job_ok') {
    record('R04 出现目标错误但 job 仍成功（吞错）', false, combined.slice(-300), 'fail')
  } else if (verdict === 'NA_injection_not_triggered') {
    info('R04 注入未触发/候选收敛——R04 写入失败仍未验证', 'residueDir=false')
  } else if (verdict === 'AMBIGUOUS_job_ok_residue_without_target_error') {
    info('R04 不判红：job 成功+残留但无目标错误原文', `residueDir=${residueDir}`)
  } else {
    info('R04 不确定：不判绿', `exit=${r04b.status} mode2=${mode2Known ? mode2 : 'unknown'} targetIoErr=${targetIoErr} logScoped=${runnerLogs.scoped}`)
  }

  saveEvidence('p0-r04-attempt.json', JSON.stringify({
    seedJob: r04a.jobId, seedMode, failJob: r04b.jobId, failRow: r04b.row,
    inject: 'write-upsert-after-file-to-dir',
    deletePath: 'NA_vs_refresh',
    activation: {
      noGit: noGit.out.trim(),
      mode2: mode2Known ? mode2 : 'unknown',
      seedMode,
      note: 'seed incremental ≠ 失败轮 changeset；失败轮 mode 以实测/unknown 为准',
    },
    logScope: runnerLogs,
    targetIoErr, jobOk, residueDir, builtCanary, verdict,
    cliTail: r04b.out.trim().split('\n').slice(-15),
  }, null, 2))
}

// ── R04b：删除失败（经 R05 build 挂点，plan 后顶替）────────────────────────────
// 纯删除 changeset 必经 build_changeset（rendezvous 在 plan 后、首读前）。
// 步骤：seed File → 本地删 victim → 等 ready（计划已含 delete、R 已取）→
//       只改 runner 盘 victim→非空 dir → release → unlink 应 IO 失败。
// 不预判必触发；只记「观测到删除失败上抛」；关联需 request_id↔job、时间窗、单并发、victim 唯一标记。
// 需 client 镜像带 test-hooks；本 case 唯一路径 victim.txt。
console.log('\n══ R04b 删除失败（ready 后顶替）══')
{
  const RDIR = `${FORGE_TEST_ROOT}/rendezvous-r04b`
  mkdirSync(RDIR, { recursive: true })
  execClient(`mkdir -p '${RDIR}'`)
  const pending = () => existsSync(RDIR)
    ? readdirSync(RDIR).filter((n) => n.startsWith('ready-')).map((n) => {
        const m = n.match(/^ready-(\d+)-(\d+)$/)
        if (!m) return null
        const releaseName = `release-${m[1]}-${m[2]}`
        return existsSync(path.join(RDIR, releaseName)) ? null : { ready: n, release: releaseName, key: `${m[1]}-${m[2]}` }
      }).filter(Boolean) as Array<{ ready: string; release: string; key: string }>
    : []

  writeProjectFile('payload.bin', 'r04b-pad\n')
  writeProjectFile('src/input.txt', 'r04b-canary-FAILROUND-ONLY\n')
  writeProjectFile('victim.txt', 'victim-FILE\n')
  const seed = forgeRun('r04b-seed')
  record('R04b seed 成功', seed.ok && seed.row?.status === 'succeeded', `exit=${seed.status}`)
  const src04b = srcRootFor(seed)
  const victim = path.join(src04b, 'victim.txt')
  record('R04b seed 后 victim 为文件', existsSync(victim) && statSync(victim).isFile(), victim)

  // 本地删 victim ⇒ diff 含 delete
  execClient('rm -f /work/victim.txt')
  // 失败轮前清 seed 的 build 产物（否则 built 恒 true，GREEN !built 不可能过）
  for (const f of ['build/pre-read-manifest.txt', 'build/out.txt', 'build/out.bin']) {
    const fp = path.join(src04b, f)
    if (existsSync(fp)) rmSync(fp, { force: true })
  }
  const seen = new Set<string>()
  // 异步 forge run
  const runP = new Promise<{ status: number; out: string; jobId: string | null; row: any }>((resolve) => {
    // 仅 R04b 专用进程开启停点；结束后由 finally 收目录
    const ch = spawn('docker', ['exec', '-e', `FORGE_TEST_RENDEZVOUS_DIR=${RDIR}`, CLIENT, 'sh', '-c', 'cd /work && forge run -- --ticks 1'])
    let out = ''
    ch.stdout.on('data', (d: Buffer) => { out += d.toString() })
    ch.stderr.on('data', (d: Buffer) => { out += d.toString() })
    ch.on('close', (code: number | null) => {
      const jobId = (out.match(/job_[A-Za-z0-9_-]+/) || [])[0] ?? null
      const row: any = jobId ? queryJobRow(MANAGER, jobId, ['status', 'error', 'workspace_tag', 'sync_stats']) : null
      saveEvidence('p0-r04b-delete.log', out)
      resolve({ status: code ?? -1, out, jobId, row })
    })
  })

  // 等 ready（30s 内）；无 test-hooks 时不会有 ready → 记设施缺口
  let hooked = false
  const t0 = Date.now()
  while (Date.now() - t0 < 25000) {
    const hits = pending().filter((p) => !seen.has(p.key))
    if (hits.length) {
      const h = hits[hits.length - 1]
      seen.add(h.key)
      // plan 已生成：只改 runner 盘
      if (existsSync(victim)) rmSync(victim, { force: true, recursive: true })
      mkdirSync(victim, { recursive: true })
      writeFileSync(path.join(victim, 'child'), 'x\n')
      writeFileSync(path.join(RDIR, h.release), '')
      hooked = true
      break
    }
    await new Promise((r) => setTimeout(r, 40))
  }
  const r4 = await runP
  const t1 = Date.now()
  if (!hooked) {
    info('R04b 无 ready 停点（镜像无 test-hooks 或未进 changeset build）——删除失败未验证',
      `exit=${r4.status} seen=${[...seen].join(',')}`)
  } else {
    const runnerLogs = runnerLogForJob(r4.jobId, {
      clientOut: r4.out, t0, t1, uniquePath: 'victim.txt',
    })
    saveEvidence('p0-r04b-runner-logs.txt',
      `# ${runnerLogs.reason} scoped=${runnerLogs.scoped} reqIds=${JSON.stringify(runnerLogs.requestIds)} t0=${t0} t1=${t1}\n${runnerLogs.text}`)
    const jobOk = r4.row?.status === 'succeeded'
    const residueDir = existsSync(victim) && statSync(victim).isDirectory()
    const combined = runnerLogs.scoped ? `${r4.out}\n${JSON.stringify(r4.row)}\n${runnerLogs.text}` : `${r4.out}\n${JSON.stringify(r4.row)}`
    // 真实 errno 接受 EPERM/EISDIR 等；仍要求操作+路径+apply
    const targetIoErr = runnerLogs.scoped
      && /删除\s*victim\.txt\s*失败|remove_file|unlink|EISDIR|ENOTEMPTY|EPERM|os error 1\b|os error 21\b|Operation not permitted|Is a directory|directory not empty/i.test(combined)
    const applyStage = runnerLogs.scoped && /changeset|SyncChangeset|apply/i.test(combined)
    const built = existsSync(path.join(src04b, 'build', 'pre-read-manifest.txt'))
      || (existsSync(path.join(src04b, 'build', 'out.txt'))
        && readFileSync(path.join(src04b, 'build', 'out.txt'), 'utf8').includes('r04b-canary-FAILROUND-ONLY'))
    let verdict = 'INCONCLUSIVE_other'
    const observedDeleteErr = targetIoErr && applyStage && /删除\s*victim\.txt\s*失败|victim\.txt/i.test(combined)
    const correlationClosed = runnerLogs.scoped
      && (runnerLogs.requestIds.length > 0 || /host-window\+uniquePath/.test(runnerLogs.reason))
    if (targetIoErr && applyStage && !jobOk && !built && residueDir) {
      verdict = correlationClosed ? 'GREEN_target_delete_io_error' : 'OBSERVED_delete_err_propagated_unpinned'
    } else if (targetIoErr && jobOk) verdict = 'RED_error_swallowed_but_job_ok'
    else if (jobOk && !residueDir) verdict = 'NA_injection_not_triggered'
    else if (jobOk && residueDir) verdict = 'AMBIGUOUS_job_ok_residue_without_target_error'
    if (verdict === 'GREEN_target_delete_io_error') {
      record('R04b 删除 victim 失败已传播且关联钉死、job 未成功', true, combined.slice(-300))
      record('R04b 构建未执行', !built, `built=${built}`)
    } else if (verdict === 'OBSERVED_delete_err_propagated_unpinned') {
      info('R04b 观测到删除 victim 失败上抛（未构建/残留/job 未成功）——关联未闭合，不判 GREEN',
        `scoped=${runnerLogs.scoped} reqIds=${runnerLogs.requestIds.length} reason=${runnerLogs.reason}`)
    } else if (verdict === 'RED_error_swallowed_but_job_ok') {
      record('R04b 出现目标删除错误但 job 仍成功（吞错）', false, combined.slice(-300), 'fail')
    } else {
      info('R04b 不判绿', `verdict=${verdict} exit=${r4.status} targetIoErr=${targetIoErr}`)
    }
    saveEvidence('p0-r04b-attempt.json', JSON.stringify({
      seedJob: seed.jobId, failJob: r4.jobId, failRow: r4.row,
      stops: [...seen], verdict, targetIoErr, applyStage, observedDeleteErr,
      correlationClosed, logReason: runnerLogs.reason, requestIds: runnerLogs.requestIds,
      residueDir, built, t0, t1,
      note: observedDeleteErr
        ? (correlationClosed
          ? '观测到删除失败上抛且关联已闭合（host-window+uniquePath）'
          : '观测到删除失败上抛但关联未闭合（unpinned）')
        : '未观测到可关联目标错误（仅 client INTERNAL 或采集不足）',
    }, null, 2))
  }
}

// ── S12 正常周期（构建真实改源）─────────────────────────────────────────────
// 本地始终 A；轮1 构建把受管 input 改 B；轮2 去掉 marker 后应恢复 A 或明确拒绝。
// 仅专用 fixture；崩溃/取消/partial 另列未测。
console.log('\n══ S12 正常周期：pre-read A → 构建改 B → 下一轮恢复/拒绝 ══')
{
  const A = 's12-canary-A\n'
  const B = 's12-DIRTY-B-FROM-BUILD\n'
  writeProjectFile('src/input.txt', A)
  writeProjectFile('payload.bin', 's12-payload\n')
  const expA = {
    'src/input.txt': { type: 'file' as const, content: A, mode: 0o644 },
    'payload.bin': { type: 'file' as const, content: 's12-payload\n', mode: 0o644 },
    '.gitignore': { type: 'file' as const, content: 'ignored.txt\n', mode: 0o644 },
  }

  // 轮1：构建改写受管 src/input.txt A→B
  const r1 = forgeRun('s12-r1-mutate', "--ticks 1 --mutate-src 'src/input.txt=s12-DIRTY-B-FROM-BUILD'")
  const s12r1ok = r1.ok && r1.row?.status === 'succeeded'
  record('S12 轮1 构建成功（本地仍 A）', s12r1ok, `exit=${r1.status}`)
  const src1 = srcRootFor(r1)
  const after1 = existsSync(path.join(src1, 'src/input.txt'))
    ? readFileSync(path.join(src1, 'src/input.txt'), 'utf8')
    : null
  const pre1 = existsSync(path.join(src1, 'build/pre-read-manifest.txt'))
    ? readFileSync(path.join(src1, 'build/pre-read-manifest.txt'), 'utf8')
    : ''
  const preRec1 = verifyPreRead(expA, pre1, ['src/input.txt'])
  const local1 = execClient('cat /work/src/input.txt')
  if (!s12r1ok) {
    info('S12 轮1 步骤失败 ⇒ 事后树/pre-read 标 blocked/not-run（不作产品回归）', `exit=${r1.status}`)
  } else {
    record('S12 事后 src 已被构建改为 B', after1 === B, `after1=${JSON.stringify(after1)}`)
    record('S12 轮1 pre-read 仍为 A（构建读取前）', preRec1.ok, JSON.stringify(preRec1.mismatches))
    record('S12 轮1 后本地仍 A', local1.out.trim() === A.trim(), `local=${JSON.stringify(local1.out)}`)
  }

  writeProjectFile('src/input.txt', A)
  const r2 = forgeRun('s12-r2-restore', '--ticks 1')
  const src2 = srcRootFor(r2)
  const after2 = existsSync(path.join(src2, 'src/input.txt'))
    ? readFileSync(path.join(src2, 'src/input.txt'), 'utf8')
    : null
  const pre2 = existsSync(path.join(src2, 'build/pre-read-manifest.txt'))
    ? readFileSync(path.join(src2, 'build/pre-read-manifest.txt'), 'utf8')
    : ''
  const preRec2 = verifyPreRead(expA, pre2, ['src/input.txt'])
  const combined2 = `${r2.out}\n${JSON.stringify(r2.row)}`
  const namedReject = /source.?conflict|CHECKOUT_CONFLICT|源码冲突|明确拒绝|rejected|拒绝同步/i.test(combined2)
  const notReady = !(r2.row?.status === 'succeeded')
  const restored = after2 === A && preRec2.ok && r2.ok
  const rejected = namedReject && notReady
  const s12r2ok = r2.ok && r2.row?.status === 'succeeded'

  if (!s12r1ok && !s12r2ok) {
    info('S12 两轮均步骤失败 ⇒ 恢复/拒绝判据 blocked/not-run', `r1=${r1.status} r2=${r2.status}`)
  } else if (restored) {
    record('S12 轮2 真恢复：pre-read=A 且事后 src=A', true, `after2=${JSON.stringify(after2)}`)
  } else if (rejected) {
    record('S12 轮2 明确拒绝且未 ready（可识别源码冲突）', true, combined2.slice(-300))
  } else {
    record('S12 轮2 既非真恢复也非可识别拒绝（INCONCLUSIVE，不判过）', false,
      JSON.stringify({ after2, pre2Mismatch: preRec2.mismatches, namedReject, notReady, row: r2.row, exit: r2.status }))
  }

  saveEvidence('p0-s12-normal.json', JSON.stringify({
    r1: { job: r1.jobId, after1: JSON.stringify(after1), pre1Ok: preRec1.ok, ok: s12r1ok },
    r2: { job: r2.jobId, after2: JSON.stringify(after2), pre2Ok: preRec2.ok, ok: s12r2ok,
      restored, rejected, namedReject, notReady, row: r2.row },
    note: '步骤失败记 blocked/not-run；过检仅 restored 或 namedReject&&notReady',
  }, null, 2))
}

// ── 汇总（分栏：pass / contract-signal / inconclusive / fail；info 不进 pass）──
const byCat = (c: Category) => results.filter((r) => r.category === c)
const summary = {
  pass: byCat('pass').length,
  contractSignal: byCat('contract-signal').length,
  inconclusive: byCat('inconclusive').length,
  fail: byCat('fail').length,
  notRun: byCat('not-run').length,
  total: results.length,
  failures,
}
// 分类自证：fail 退出、inconclusive 不计 pass、inconclusive 不是产品 fail
const selfCheck = {
  failOnlyInFailures: failures.every((n) => results.some((r) => r.name === n && r.category === 'fail')),
  inconclusiveNotInPass: byCat('inconclusive').every((r) => !r.ok),
  inconclusiveNotFail: byCat('inconclusive').every((r) => r.category !== 'fail'),
  contractSignalNotAutoFail: byCat('contract-signal').every((r) => r.category === 'contract-signal'),
}
record('分栏自证：仅 fail 进 failures/exit', selfCheck.failOnlyInFailures, JSON.stringify(selfCheck),
  selfCheck.failOnlyInFailures ? 'pass' : 'fail')
record('分栏自证：inconclusive 不计 pass 且非产品 fail',
  selfCheck.inconclusiveNotInPass && selfCheck.inconclusiveNotFail, JSON.stringify(selfCheck),
  selfCheck.inconclusiveNotInPass && selfCheck.inconclusiveNotFail ? 'pass' : 'fail')

saveEvidence('p0-results.json', JSON.stringify({
  ...summary, selfCheck, results, project: created.name,
  note: 'c2 分栏统计；旧 29/29 为脚本断言计数（含 info ok:true），非功能全绿',
}, null, 2))
console.log(`\n分栏：pass=${summary.pass} contract-signal=${summary.contractSignal} inconclusive=${summary.inconclusive} fail=${summary.fail} (total=${summary.total})`)
if (failures.length) {
  console.log('失败项（仅 category=fail）：\n  - ' + failures.join('\n  - '))
  process.exit(1)
}
process.exit(0)
