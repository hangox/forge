#!/usr/bin/env node
// 统一源码对账 · 核心闭环（S02 + canary + 完整树 oracle）
//
// 证明什么：同 HEAD 下 A→dirtyB→恢复A→不改A 四轮，最终受管树必须是 B/A/A/A，
// 且恢复项真的送达（旧 v0.24.16 红基线就是第三/四轮仍停在 dirty B）。
// 判定器：sync-reconcile-lib 的完整树 oracle（夹具写死 expected，不读产品 manifest）。
// 证据终点：forgeRun 结束后读最终受管 src + canary；只读 fixture 下等价于「构建读取前」。
// 写源码场景（S12）须另补构建读取前/构建内证据。
// canary：fixture-executor 读 src/input.txt 写进 build/out.txt，证明构建消费了同一源码。
//
// 【前置】harness/env.sh up 已完成，环境变量见下方 requireEnv。
// 【会改写】client 容器 /root/.forge 与 /work（与 iroh-* / sync-shard 同一约定，勿并行）。
// 【跑法】见 docs/acceptance/evidence/2026-10-22-source-reconcile/ 下的 RUN 记录。
//
// 退出码：0 全过；1 有断言失败；2 环境未就绪；3 oracle 自红失败（判定器不合格）。

import { execFileSync } from 'node:child_process'
import { mkdirSync, writeFileSync, readFileSync, existsSync, readdirSync, statSync } from 'node:fs'
import path from 'node:path'
import { createLoopbackProject, resolveManagerBaseUrl } from './loopback-project.mjs'
import { queryJobRow } from './manager-db.mjs'
import { selfRedCheck, reconcileTree, verifyPreRead, selfRedPreRead } from './sync-reconcile-lib.mjs'

const PROJECT = requireEnv('COMPOSE_PROJECT_NAME')
const FORGE_TEST_ROOT = requireEnv('FORGE_TEST_ROOT')
const FIXTURE_IMAGE = requireEnv('FIXTURE_IMAGE_TAG')
const BOOTSTRAP_KEY = process.env.FORGE_BOOTSTRAP_KEY ?? 'forge-test-bootstrap-key'
const CLIENT = `${PROJECT}-client`
const MANAGER = `${PROJECT}-manager`
const MANAGER_URL_IN_NET = 'http://manager-control:7878'
const EVIDENCE = path.resolve(process.env.RECONCILE_EVIDENCE ?? 'docs/acceptance/evidence/2026-10-22-source-reconcile')
const NETWORK_MODE = process.env.RECONCILE_NET_MODE ?? 'prefer-iroh'

function requireEnv(name) {
  const v = process.env[name]
  if (!v) {
    console.error(`缺少环境变量 ${name}（用法见文件头）`)
    process.exit(2)
  }
  return v
}

function sh(cmd, args, opts = {}) {
  try {
    return { ok: true, status: 0, out: execFileSync(cmd, args, { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'], ...opts }) }
  } catch (e) {
    return { ok: false, status: e.status ?? -1, out: `${e.stdout ?? ''}${e.stderr ?? ''}` }
  }
}

const execClient = (script) => sh('docker', ['exec', CLIENT, 'sh', '-c', script])

const failures = []
const results = []
function record(name, ok, detail) {
  console.log(`${ok ? '✅' : '❌'} ${name}${ok ? '' : `: ${detail}`}`)
  results.push({ name, ok, detail })
  if (!ok) failures.push(name)
}

function saveEvidence(file, text) {
  mkdirSync(EVIDENCE, { recursive: true })
  const p = path.join(EVIDENCE, file)
  writeFileSync(p, text)
  console.log(`   [evidence] ${p}`)
  return p
}

// ── 0. oracle 自红 ────────────────────────────────────────────────────────────
console.log('══ 0. oracle 自红对照 ══')
mkdirSync(EVIDENCE, { recursive: true })
const selfRed = selfRedCheck(path.join(EVIDENCE, '.selfred-tmp'))
saveEvidence('oracle-self-red.json', JSON.stringify(selfRed, null, 2))
record('oracle 自红对照（clean 绿 + 7 类差异红）', selfRed.ok, JSON.stringify(selfRed.cases.filter((c) => !c.ok)))
const preRed = selfRedPreRead()
saveEvidence('pre-read-self-red.json', JSON.stringify(preRed, null, 2))
record('pre-read 字节比对自证（good 绿；缺行/错 sha/错 size 红）', preRed.ok,
  JSON.stringify(preRed.cases.filter((c) => !c.ok)))
if (!selfRed.ok || !preRed.ok) {
  console.error('判定器自身不合格，拒绝继续测产品')
  process.exit(3)
}

// ── 1. 环境与 git ────────────────────────────────────────────────────────────
console.log('\n══ 1. 环境与 client git ══')
const ver = execClient('forge --version 2>&1 || true')
record('client 容器 forge 可执行', ver.ok && /forge/i.test(ver.out), ver.out.trim())
const gitProbe = execClient('command -v git && git --version || echo NO_GIT')
console.log(`   git 探测：${gitProbe.out.trim()}`)
if (!/git version/.test(gitProbe.out)) {
  console.log('   client 无 git，安装（测试环境事实，不改产品镜像定义）…')
  const inst = execClient('apt-get update -qq && apt-get install -y -qq git >/dev/null && git --version')
  record('client 安装 git 成功', inst.ok && /git version/.test(inst.out), inst.out.trim())
} else {
  record('client 已有 git', true, gitProbe.out.trim())
}

// ── 2. 建 project + 配置 + git fixture A ─────────────────────────────────────
console.log('\n══ 2. project / config / git fixture A ══')
const created = await createLoopbackProject(resolveManagerBaseUrl(PROJECT), BOOTSTRAP_KEY, 'reconcile-core')
console.log(`   project=${created.name} id=${created.projectId}`)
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

// 夹具 A：tracked a.txt + tracked keep.txt + untracked untracked.txt + gitignored ignored.txt
// canary 源：src/input.txt
const FIX_A = {
  'a.txt': { type: 'file', content: 'A-original-HEAD\n', mode: 0o644 },
  'keep.txt': { type: 'file', content: 'keep-stable\n', mode: 0o644 },
  'untracked.txt': { type: 'file', content: 'untracked-A\n', mode: 0o644 },
  'ignored.txt': { type: 'file', content: 'ignored-A\n', mode: 0o644 },
  'src/input.txt': { type: 'file', content: 'canary-A-HEAD\n', mode: 0o644 },
  '.gitignore': { type: 'file', content: 'ignored.txt\n', mode: 0o644 },
}
const FIX_B = {
  ...FIX_A,
  'a.txt': { type: 'file', content: 'DIRTY_DEBUG_B_127.0.0.1\n', mode: 0o644 },
  'src/input.txt': { type: 'file', content: 'canary-B-DEBUG\n', mode: 0o644 },
}

function writeFixture(spec, { keepGit = true } = {}) {
  // 落夹具到 client /work。keepGit=true 时保留 .git（只动工作树）。
  const wipe = keepGit
    ? 'rm -rf /work/a.txt /work/keep.txt /work/untracked.txt /work/ignored.txt /work/src'
    : 'rm -rf /work/.git /work/a.txt /work/keep.txt /work/untracked.txt /work/ignored.txt /work/src'
  execClient(`${wipe} && mkdir -p /work/src`)
  for (const [rel, e] of Object.entries(spec)) {
    const abs = `/work/${rel}`
    execClient(`mkdir -p "$(dirname '${abs}')"`)
    const body = e.content.endsWith('\n') ? e.content.slice(0, -1) : e.content
    execClient(`printf '%s\\n' '${body.replace(/'/g, `'\\''`)}' > '${abs}'`)
    execClient(`chmod ${e.mode.toString(8)} '${abs}'`)
  }
  // .gitignore 只忽略 ignored.txt；它本身要被 git add 进 HEAD
  execClient(`printf 'ignored.txt\\n' > /work/.gitignore`)
  execClient(`chmod 644 /work/.gitignore`)
  {
    const gi = execClient(`stat -c '%a %s' /work/.gitignore 2>/dev/null || stat -f '%Lp %z' /work/.gitignore`)
    record('core .gitignore 写后 mode 必须 644', /^644\s/.test(gi.out.trim()), gi.out.trim())
  }
}

function gitCmd(script) {
  return execClient(`cd /work && ${script}`)
}

/** 同步前源端 lstat+bytes 存证（mode 归因用；不猜 umask） */
function lstatBeforeSync(label, rels) {
  const paths = rels.map((r) => `'${r}'`).join(' ')
  const st = execClient(`stat -c '%n %a %s' ${paths} 2>/dev/null || stat -f '%N %Lp %z' ${paths}`)
  const sha = execClient(`sha256sum ${paths} 2>/dev/null || shasum -a 256 ${paths}`)
  saveEvidence(`${label}-pre-sync-lstat.txt`, `## lstat\n${st.out}\n## sha\n${sha.out}\n`)
  return st.out
}

/** expected=644 的写入/恢复后：显式 chmod 并立即验证（不改 expected、不忽略 mode） */
function chmod644Verify(label, rel) {
  execClient(`chmod 644 '${rel}'`)
  const st = execClient(`stat -c '%a %s' '${rel}' 2>/dev/null || stat -f '%Lp %z' '${rel}'`)
  record(`${label} ${rel} chmod644 后源端 mode`, /^644\s/.test(st.out.trim()), st.out.trim())
  return st.out
}

writeFixture(FIX_A, { keepGit: false })
lstatBeforeSync('core-initial', ['/work/a.txt', '/work/keep.txt', '/work/untracked.txt', '/work/ignored.txt', '/work/src/input.txt', '/work/.gitignore'])
const init = gitCmd('git init -q && git config user.email qa@example.invalid && git config user.name qa && git add .gitignore a.txt keep.txt src/input.txt && git commit -q -m A && git rev-parse HEAD')
record('git fixture 提交成功', init.ok && /^[0-9a-f]{40}/.test(init.out.trim()), init.out.trim())
const HEAD_A = init.out.trim().split('\n').pop()
saveEvidence('git-head.txt', `HEAD_A=${HEAD_A}\n`)

// ── 3. 四轮 forge run ────────────────────────────────────────────────────────
function forgeRun(label) {
  console.log(`\n── forge run [${label}] ──`)
  const r = execClient('cd /work && forge run -- --ticks 1')
  const interesting = r.out.split('\n').filter((l) => /同步|▶|构建完成|input\.txt|start pwd|✕|失败|job_|个文件/.test(l))
  console.log(interesting.map((l) => `   ${l.trim()}`).join('\n') || r.out.trim().split('\n').slice(-8).map((l) => `   ${l.trim()}`).join('\n'))
  const jobId = (r.out.match(/job_[A-Za-z0-9_-]+/) || [])[0] ?? null
  const row = jobId ? queryJobRow(MANAGER, jobId, ['status', 'error', 'workspace_tag', 'sync_stats']) : null
  // 解析 "✓ 同步 ... （mode N 个文件，X · ..." 或 "[forge] 同步完成（mode）：N 个文件 · X"
  const syncLine = (r.out.match(/同步完成（([^）]+)）：(\d+) 个文件 · ([^ ·]+)/) || r.out.match(/✓ 同步 [^\n]*（([^ ]+) (\d+) 个文件，([^ ·]+)/))
  const syncStats = syncLine
    ? { mode: syncLine[1], files: Number(syncLine[2]), bytesHuman: syncLine[3] }
    : null
  console.log(`   [${label}] forge exit=${r.status} job=${jobId} manager=${JSON.stringify(row)} sync=${JSON.stringify(syncStats)}`)
  saveEvidence(`round-${label}.log`, r.out)
  saveEvidence(`round-${label}-job.json`, JSON.stringify({ jobId, row, syncStats, exit: r.status }, null, 2))
  return { ...r, jobId, row, syncStats }
}

/** 定位本次 job 的最终 src 并做完整树对账 + canary。 */
function assertTreeAndCanary(label, run, expectedSpec, canaryMarker) {
  const wsBase = `${FORGE_TEST_ROOT}/runner/ws/${created.projectId}/${created.name}`
  const shards = existsSync(wsBase) ? readdirSync(wsBase).filter((d) => statSync(path.join(wsBase, d)).isDirectory()).sort() : []
  const tag = run.row?.workspace_tag ?? null
  const shard = tag && shards.includes(tag) ? tag : (shards.length === 1 ? shards[0] : shards[shards.length - 1])
  const srcRoot = path.join(wsBase, shard, 'src')
  const outTxt = path.join(wsBase, shard, 'src', 'build', 'out.txt')
  console.log(`   [${label}] shards=${JSON.stringify(shards)} workspace_tag=${tag} srcRoot=${srcRoot}`)

  // exclude/缓存哨兵（显式列出，不为过检通配）：
  //   build/     — 构建产物目录
  //   .forge/    — 工程配置（若落在项目根会随树同步，oracle 不把它当用户源码；
  //                生产默认 exclude 是否覆盖 .forge/ 由 S11 单独验，这里不当成 ghost）
  const rec = reconcileTree(srcRoot, expectedSpec, {
    ignoreGhostPrefixes: ['build', '.forge'],
  })
  saveEvidence(`round-${label}-oracle.json`, JSON.stringify(rec, null, 2))
  record(`${label} 完整树 oracle 通过`, rec.ok, JSON.stringify(rec.mismatches))

  let builtInput = null
  if (existsSync(outTxt)) {
    const txt = readFileSync(outTxt, 'utf8')
    builtInput = (txt.match(/^input=(.*)$/m) || [])[1] ?? null
    saveEvidence(`round-${label}-canary.txt`, txt)
  }
  // pre-read：与 expected 做 hash/size/type 实值比较，缺行/错值即红
  const preReadPath = path.join(srcRoot, 'build', 'pre-read-manifest.txt')
  const preReadText = existsSync(preReadPath) ? readFileSync(preReadPath, 'utf8') : null
  saveEvidence(`round-${label}-pre-read.txt`, preReadText ?? '(missing: fixture 未写 pre-read-manifest)\n')
  const prePaths = Object.keys(expectedSpec).filter((p) => p.startsWith('src/') || p === 'a.txt' || p === 'payload.bin')
  const preRec = verifyPreRead(expectedSpec, preReadText ?? '', prePaths.length ? prePaths : ['src/input.txt'])
  record(`${label} pre-read 与 expected 字节比对（hash/size/type）`, preRec.ok,
    JSON.stringify(preRec.mismatches))
  record(`${label} canary：构建产物 input == 本地源码标记 ${JSON.stringify(canaryMarker)}`, builtInput === canaryMarker,
    `build/out.txt input=${JSON.stringify(builtInput)}`)
  return { rec, shards, builtInput, srcRoot }
}

function expectedFrom(spec) {
  // oracle 的 expected 不含 build/（产物）；其余照夹具
  const out = {}
  for (const [k, v] of Object.entries(spec)) out[k] = v
  return out
}

// ── 轮 1：clean A ────────────────────────────────────────────────────────────
console.log('\n══ 轮 1：clean HEAD A ══')
const r1 = forgeRun('1-cleanA')
record('轮1 forge 成功', r1.ok && r1.row?.status === 'succeeded', `exit=${r1.status} manager=${JSON.stringify(r1.row)}`)
assertTreeAndCanary('1-cleanA', r1, expectedFrom(FIX_A), 'canary-A-HEAD')

// ── 轮 2：dirty B ────────────────────────────────────────────────────────────
console.log('\n══ 轮 2：dirty B ══')
writeFixture(FIX_B)
// 保持 git 历史不动（a.txt dirty，src/input.txt dirty）
const r2 = forgeRun('2-dirtyB')
record('轮2 forge 成功', r2.ok && r2.row?.status === 'succeeded', `exit=${r2.status} manager=${JSON.stringify(r2.row)}`)
assertTreeAndCanary('2-dirtyB', r2, expectedFrom(FIX_B), 'canary-B-DEBUG')

// ── 轮 3：恢复 A + 删除 tracked/untracked ────────────────────────────────────
console.log('\n══ 轮 3：恢复 A（checkout）+ 删除 tracked keep.txt 与 untracked.txt ══')
writeFixture(FIX_A)
// writeFixture 会重建整个树为 A；再删两个文件模拟「恢复 HEAD 后另删 tracked/untracked」
execClient('rm -f /work/keep.txt /work/untracked.txt')
const FIX_A_DEL = { ...FIX_A }
delete FIX_A_DEL['keep.txt']
delete FIX_A_DEL['untracked.txt']
const headCheck = gitCmd('git diff HEAD -- a.txt src/input.txt | wc -c')
console.log(`   [轮3] git diff HEAD a.txt+input.txt 字节数=${headCheck.out.trim()}（0=已恢复 HEAD）`)
const r3 = forgeRun('3-restoreA-delete')
record('轮3 forge 成功', r3.ok && r3.row?.status === 'succeeded', `exit=${r3.status} manager=${JSON.stringify(r3.row)}`)
// 红基线关键：恢复项必须送达（a.txt/input.txt 回到 A），删除必须消失
assertTreeAndCanary('3-restoreA-delete', r3, expectedFrom(FIX_A_DEL), 'canary-A-HEAD')

// ── 轮 4：不改 A ────────────────────────────────────────────────────────────
console.log('\n══ 轮 4：不改 A ══')
const r4 = forgeRun('4-nochange')
record('轮4 forge 成功', r4.ok && r4.row?.status === 'succeeded', `exit=${r4.status} manager=${JSON.stringify(r4.row)}`)
assertTreeAndCanary('4-nochange', r4, expectedFrom(FIX_A_DEL), 'canary-A-HEAD')
// 口径：files=diff 条数、bytes=tar_len（含 tar 开销），都不是「文件正文」独立计量。
// mode=none 可作契约信号；正文免传须独立计量，此处只记原始 SyncStats，不判通过。
const s4 = r4.syncStats
record('轮4 mode=none 为免传契约信号（正文分项未独立测量，不以 files/tar_len 判通过）',
  !!s4 && (s4.mode === 'none' || s4.mode === 'None'),
  `syncStats=${JSON.stringify(s4)}（正文传输量尚未独立测量）`)

// ── 轮 5：S03 tracked 删除→从 HEAD 恢复 ──────────────────────────────────────
console.log('\n══ 轮 5（S03）：删除 tracked a.txt → 再 checkout 恢复 ══')
execClient('rm -f /work/a.txt')
const r5a = forgeRun('5a-delete-tracked')
record('轮5a forge 成功', r5a.ok && r5a.row?.status === 'succeeded', `exit=${r5a.status}`)
const FIX_A_NO_A = { ...FIX_A_DEL }
delete FIX_A_NO_A['a.txt']
assertTreeAndCanary('5a-delete-tracked', r5a, expectedFrom(FIX_A_NO_A), 'canary-A-HEAD')

gitCmd('git checkout -- a.txt')
// ① 观察 checkout 原 mode（不额外 chmod）——历史红不抹
{
  const raw = execClient(`stat -c '%n %a %s' /work/a.txt 2>/dev/null || stat -f '%N %Lp %z' /work/a.txt`)
  saveEvidence('5b-checkout-raw-lstat.txt', raw.out)
  // 独立观测：不计 pass、不伪产品 fail（core 无 info()）
  console.log(`   [observe] 5b checkout 后源端原 mode（未 chmod）: ${raw.out.trim()}`)
}
// ② 产品保 mode 断言输入：显式 644 并验证（与①分列）
chmod644Verify('5b-restore', '/work/a.txt')
lstatBeforeSync('5b-restore', ['/work/a.txt', '/work/keep.txt'])
const r5b = forgeRun('5b-restore-tracked')
record('轮5b forge 成功', r5b.ok && r5b.row?.status === 'succeeded', `exit=${r5b.status}`)
assertTreeAndCanary('5b-restore-tracked', r5b, expectedFrom(FIX_A_DEL), 'canary-A-HEAD')

// ── 汇总 ────────────────────────────────────────────────────────────────────
console.log('\n══ 汇总 ══')
saveEvidence('core-results.json', JSON.stringify({ results, failures, head: HEAD_A }, null, 2))
console.log(`通过 ${results.filter((r) => r.ok).length}/${results.length}，失败 ${failures.length}`)
if (failures.length) {
  console.log('失败项：\n  - ' + failures.join('\n  - '))
  process.exit(1)
}
process.exit(0)
