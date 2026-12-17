#!/usr/bin/env node --experimental-strip-types
// R03a 部分落位后失败再重试收敛 + R07 同 wst 真实 CLI 版本冲突
// 新独立驱动：复用 lib/manager-db/loopback；不改冻结驱动；无产品 hook。
//
// R03a：upserts 路径字典序（BTreeMap）；a.txt 前序、z-blocked.txt 后序
//       失败后硬证据=前序 a 新字节 + 后序 z dest 仍是目录（不假设其它顺序）
//       修复注入后真实 CLI 重跑收敛（不强求同 diff）
// R07a：两真实 CLI（不同 HOME）同 wst；B 先完成推进版本，A 后 reserve 须见
//       VERSION_MOVED/VERSION_MISMATCH 或明确失败；锁挡则记互斥不伪成功
//
// R03b（可选，本文件不默认跑）：CHANGESET_BODY_INCOMING 接收中 0<size<declared_length
//   再杀专用 client；须终止后未完成接收/未 apply 证据闭合，否则未覆盖。
//
// 跑法：node --experimental-strip-types tests/integration/scenarios/sync-reconcile-r03a-r07.ts

import { spawn, spawnSync } from 'node:child_process'
import { mkdirSync, writeFileSync, existsSync, readdirSync, readFileSync, statSync, chmodSync, mkdtempSync } from 'node:fs'
import path from 'node:path'
import { createLoopbackProject, resolveManagerBaseUrl } from './loopback-project.mjs'
import { queryJobRow } from './manager-db.mjs'
import { reconcileTree, selfRedCheck } from './sync-reconcile-lib.mjs'

const PROJECT = requireEnv('COMPOSE_PROJECT_NAME')
const FORGE_TEST_ROOT = requireEnv('FORGE_TEST_ROOT')
const FIXTURE_IMAGE = requireEnv('FIXTURE_IMAGE_TAG')
const BOOTSTRAP_KEY = process.env.FORGE_BOOTSTRAP_KEY ?? 'forge-test-bootstrap-key'
const CLIENT = `${PROJECT}-client`
const MANAGER = `${PROJECT}-manager`
const MANAGER_URL_IN_NET = 'http://manager-control:7878'
const EVIDENCE = path.resolve(process.env.RECONCILE_EVIDENCE ?? 'docs/acceptance/evidence/2026-10-22-source-reconcile')

function requireEnv(n: string): string {
  const v = process.env[n]
  if (!v) { console.error(`缺少 ${n}`); process.exit(2) }
  return v
}
function sh(cmd: string, args: string[]) {
  const r = spawnSync(cmd, args, { encoding: 'utf8', maxBuffer: 16 * 1024 * 1024 })
  return { ok: r.status === 0, status: r.status ?? -1, out: `${r.stdout ?? ''}${r.stderr ?? ''}` }
}
const execClient = (s: string) => sh('docker', ['exec', CLIENT, 'sh', '-c', s])
// 仅故障注入写 runner 树；宿主 oracle 仍独立只读，不提升整个驱动的权限。
function mutateRunner(script: string, target: string) {
  const r = sh('docker', ['exec', `${PROJECT}-runner`, 'sh', '-eu', '-c', script, 'r03a-injection', target])
  if (!r.ok) throw new Error(`R03a runner 侧故障注入/撤销失败: exit=${r.status} ${r.out}`)
}

const results: Array<{ name: string; ok: boolean; detail: string }> = []
const failures: string[] = []
function record(name: string, ok: boolean, detail: string) {
  console.log(`${ok ? '✅' : '❌'} ${name}${ok ? '' : `: ${detail}`}`)
  results.push({ name, ok, detail })
  if (!ok) failures.push(name)
}
function info(name: string, detail: string) {
  console.log(`ℹ️ ${name}${detail ? `: ${detail}` : ''}`)
  // 单列观察，不算通过，也不写入 failures。
  results.push({ name: `[info] ${name}`, ok: false, detail })
}
function redact(t: string) {
  return t.replace(/\bt=[A-Za-z0-9_-]{8,}/g, 't=<redacted>').replace(/Bearer\s+\S+/gi, 'Bearer <redacted>')
    .replace(/\bfg[pt]_[A-Za-z0-9_-]+/g, '<redacted-token>').replace(/token[=:]\s*\S+/gi, 'token=<redacted>')
}
function save(f: string, t: string) {
  mkdirSync(EVIDENCE, { recursive: true })
  writeFileSync(path.join(EVIDENCE, f), redact(t))
}
function writeProj(rel: string, content: string) {
  const abs = `/work/${rel}`
  execClient(`mkdir -p "$(dirname '${abs}')"`)
  execClient(`printf '%s' '${content.replace(/'/g, `'\\''`)}' > '${abs}'`)
  execClient(`chmod 644 '${abs}'`)
  const chk = execClient(`stat -c '%a %s' '${abs}' 2>/dev/null || stat -f '%Lp %z' '${abs}'`)
  if (!/^644\s/.test(chk.out.trim())) {
    record(`writeProj ${rel} 写后 mode 必须 644`, false, `stat=${chk.out.trim()}`)
  }
}
function lstatBeforeSync(label: string, rels: string[]) {
  const paths = rels.map((r) => `'${r}'`).join(' ')
  const st = execClient(`stat -c '%n %a %s' ${paths} 2>/dev/null || stat -f '%N %Lp %z' ${paths}`)
  const sha = execClient(`sha256sum ${paths} 2>/dev/null || shasum -a 256 ${paths}`)
  save(`${label}-pre-sync-lstat.txt`, `## lstat\n${st.out}\n## sha\n${sha.out}\n`)
}
function forgeRun(label: string, extra = '--ticks 1', home = '/root') {
  const r = execClient(`cd /work && FORGE_HOME=${home}/.forge forge run -- ${extra}`)
  const jobId = (r.out.match(/job_[A-Za-z0-9_-]+/) || [])[0] ?? null
  const row: any = jobId ? queryJobRow(MANAGER, jobId, ['status', 'error', 'workspace_tag', 'sync_stats']) : null
  console.log(`   [${label}] exit=${r.status} job=${jobId} row=${JSON.stringify(row)}`)
  save(`r03a-r07-${label}.log`, r.out)
  return { ...r, jobId, row }
}
/** 同轮时间窗 + 唯一工程/shard 定位请求，再取其日志；digest 可能复用，不能单独作关联。 */
function runnerLogWindow(t0: number, t1: number, project: string, tag: string, ws: string) {
  const raw = sh('docker', ['logs', '--timestamps', '--since', new Date(t0).toISOString(),
    '--until', new Date(t1 + 1).toISOString(), `${PROJECT}-runner`])
  const lines = raw.out.replace(/\x1b\[[0-9;]*m/g, '').split('\n').filter((l) => {
    const t = Date.parse(l.split(' ')[0])
    return Number.isFinite(t) && t >= t0 && t <= t1
  })
  const anchors = lines.filter((l) => l.includes(ws)
    || (new RegExp(`project[= ]+"?${project}(?:"|\\s)`).test(l) && l.includes(tag)))
  const requestIds = [...new Set(anchors.flatMap((l) => [...l.matchAll(/request_id_digest[= ]+(sha256:[0-9a-f]+\/len=\d+)/g)].map((m) => m[1])))]
  const scoped = lines.filter((l) => anchors.includes(l) || requestIds.some((id) => l.includes(id))).join('\n')
  return { raw: raw.out, scoped, requestIds, collected: raw.ok && lines.length > 0,
    correlation: { t0, t1, project, tag, ws, anchors: anchors.length, requestIds } }
}
function launchClient(container: string, script: string, env: string[] = []) {
  const child = spawn('docker', ['exec', ...env, container, 'sh', '-c', script], { stdio: ['ignore', 'pipe', 'pipe'] })
  const state = { out: '', finished: false, status: -1 }
  child.stdout.on('data', (d: Buffer) => { state.out += d.toString() })
  child.stderr.on('data', (d: Buffer) => { state.out += d.toString() })
  const done = new Promise<number>((resolve) => {
    child.on('error', (e) => { state.out += `\nspawn 失败: ${e.message}`; state.finished = true; resolve(-1) })
    child.on('close', (code) => { state.status = code ?? -1; state.finished = true; resolve(state.status) })
  })
  return { child, state, done }
}
const delay = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms))
const jobIdFrom = (out: string) => out.match(/job_[A-Za-z0-9_-]+/)?.[0] ?? null
const jobRow = (id: string | null): any => id ? queryJobRow(MANAGER, id, ['status', 'error', 'project_id', 'workspace_tag', 'runner_id']) : null

// ── 启动 ────────────────────────────────────────────────────────────────────
console.log('══ R03a partial + R07 同 wst 版本冲突 ══')
mkdirSync(EVIDENCE, { recursive: true })
const sr = selfRedCheck(path.join(EVIDENCE, '.selfred-tmp-r03'))
record('oracle 自红', sr.ok, JSON.stringify(sr.cases.filter((c: any) => !c.ok)))
if (!sr.ok) process.exit(3)

const created = await createLoopbackProject(resolveManagerBaseUrl(PROJECT), BOOTSTRAP_KEY, 'r03a')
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

// ── R03a：partial 落位后失败，再修复重试收敛 ────────────────────────────────
console.log('\n══ R03a 部分落位（a 落新字节 + b 目录顶替）再重试 ══')
{
  // 基线：a/b 均为文件；pad 压低 fail 轮变更占比（should_use_full: ratio>0.4 才 full）
  writeProj('a.txt', 'A-v1\n')
  writeProj('z-blocked.txt', 'Z-v1\n')
  execClient(`printf 'ignored.txt\\n' > /work/.gitignore && chmod 644 /work/.gitignore`)
  writeProj('src/input.txt', 'R03A-SEED-BASELINE\n')
  for (let i = 1; i <= 8; i++) writeProj(`pad-${i}.txt`, `pad-${i}\n`)
  // 真 git 基线覆盖 git-base 入口；缺 git 只会跳过优化，并不强制 full（警告文案有误导）。
  // 是否 changeset 必须以本轮 runner apply 日志证明，不能只靠占比或文案。
  const gitInit = execClient(`cd /work && git init -q && git config user.email qa@example.invalid && git config user.name qa && git add .gitignore a.txt z-blocked.txt src/input.txt pad-1.txt pad-2.txt pad-3.txt pad-4.txt pad-5.txt pad-6.txt pad-7.txt pad-8.txt && git commit -q -m r03a-baseline && git rev-parse HEAD && git status --short`)
  record('R03a git 基线提交（fail 轮走 changeset 前提）', gitInit.ok && /^[0-9a-f]{40}/.test(gitInit.out), gitInit.out.trim().slice(0, 120))
  save('r03a-git-init.log', gitInit.out)
  const seed = forgeRun('r03a-seed')
  record('R03a seed 成功', seed.ok && seed.row?.status === 'succeeded', `exit=${seed.status}`)

  const srcRootFor = (row: any) => {
    const wsBase = `${FORGE_TEST_ROOT}/runner/ws/${created.projectId}/${created.name}`
    const shards = existsSync(wsBase) ? readdirSync(wsBase).filter((d) => statSync(path.join(wsBase, d)).isDirectory()).sort() : []
    const tag = row?.workspace_tag ?? null
    const shard = tag && shards.includes(tag) ? tag : shards[0]
    return path.join(wsBase, shard, 'src')
  }

  // 本地三文件变更（a/z upsert + input canary）；3/13 < 0.4 ⇒ 不强制 full
  writeProj('a.txt', 'R03A-UNIQUE-a-v2\n')
  writeProj('z-blocked.txt', 'Z-v2-NEW\n')
  // 失败轮 canary 写入 src/input.txt（fixture out.txt 带 input=…）
  writeProj('src/input.txt', 'R03A-UNIQUE-FAILROUND\n')
  const src0 = srcRootFor(seed.row)
  const bAbs = path.join(src0, 'z-blocked.txt')
  mutateRunner('rm -rf -- "$1"; mkdir -p -- "$1"; printf "block\\n" > "$1/child"', bAbs)
  // 失败轮前清 **runner 侧** seed 构建残留（对齐 p0 R04b）；client /work/build 与断言无关
  for (const f of ['build/pre-read-manifest.txt', 'build/out.txt', 'build/out.bin']) {
    const fp = path.join(src0, f)
    if (existsSync(fp)) mutateRunner('rm -f -- "$1"', fp)
  }
  writeProj('a.txt', 'R03A-UNIQUE-a-v2\n')
  lstatBeforeSync('r03a-fail', ['/work/a.txt', '/work/z-blocked.txt'])
  // 记 fail 轮 git 脏集，供复核变更占比
  save('r03a-fail-git-diff.txt', execClient('cd /work && git status --short && git diff --stat HEAD').out)

  const failT0 = Date.now()
  const fail = forgeRun('r03a-fail')
  const failT1 = Date.now()
  const failJobOk = fail.row?.status === 'succeeded'
  const failedState = ['failed', 'canceled'].includes(fail.row?.status)
  // 同轮、同工作区、时间窗+请求关联；errno/INTERNAL 单独出现均不算目标错误。
  const logs = runnerLogWindow(failT0, failT1, created.name, fail.row?.workspace_tag ?? '', path.dirname(src0))
  save('r03a-fail-runner-logs.txt', logs.raw)
  save('r03a-fail-runner-scoped.txt', logs.scoped)
  const renameLines = logs.scoped.split('\n').filter((l) => l.includes(bAbs) && /rename /.test(l)
    && /operation=SyncChangeset/.test(l) && /changeset 第\s*②\s*步逐文件落位/.test(l))
  const applyFailed = /sync changeset apply 完成[^\n]*ok=false/.test(logs.scoped)
  const targetApplyErr = logs.collected && logs.requestIds.length > 0 && renameLines.length > 0 && applyFailed
  save('r03a-target-err-class.json', JSON.stringify({
    ...logs.correlation, collected: logs.collected, renameLines, applyFailed, targetApplyErr,
    failJob: fail.jobId, failStatus: fail.row?.status,
  }, null, 2))
  // 未构建：无 pre-read，且 out.txt 缺失或不含 fail 轮 canary（防 seed 残留）
  const builtAfterFail = existsSync(path.join(src0, 'build', 'pre-read-manifest.txt'))
    || (existsSync(path.join(src0, 'build', 'out.txt'))
      && readFileSync(path.join(src0, 'build', 'out.txt'), 'utf8').includes('R03A-UNIQUE-FAILROUND'))
  record('R03a 注入后 job 未成功且目标 rename/apply 错且未构建', !fail.ok && failedState && targetApplyErr && !builtAfterFail,
    `exit=${fail.status} status=${fail.row?.status} targetApplyErr=${targetApplyErr} built=${builtAfterFail}`)

  // partial 实证：a 已落新字节 + b 仍为非空目录（不假设迭代顺序，两者都要有）
  const aAbs = path.join(src0, 'a.txt')
  const aBody = existsSync(aAbs) && statSync(aAbs).isFile() ? readFileSync(aAbs, 'utf8') : ''
  const bIsDir = existsSync(bAbs) && statSync(bAbs).isDirectory()
  const bChild = existsSync(path.join(bAbs, 'child'))
  save('r03a-partial-evidence.json', JSON.stringify({
    aBody, bIsDir, bChild, failExit: fail.status, failJobOk,
  }, null, 2))
  const partial = aBody.includes('R03A-UNIQUE-a-v2') && bIsDir && bChild
  record('R03a partial 硬证据（字典序前序 a 新字节 + 后序 z 目录）', partial,
    `a=${JSON.stringify(aBody.slice(0, 40))} bIsDir=${bIsDir} bChild=${bChild}`)
  info('R03a 不假设迭代顺序', '两条件并列，任一不成立则 partial 不闭合')

  // 修复注入后真实 CLI 重跑（不强求同 diff）
  if (existsSync(bAbs)) mutateRunner('rm -rf -- "$1"', bAbs)
  writeProj('z-blocked.txt', 'Z-v3-recover\n')
  lstatBeforeSync('r03a-recover', ['/work/a.txt', '/work/z-blocked.txt'])
  const rec = forgeRun('r03a-recover')
  const src1 = srcRootFor(rec.row)
  const exp = {
    'a.txt': { type: 'file' as const, content: 'R03A-UNIQUE-a-v2\n', mode: 0o644 },
    'z-blocked.txt': { type: 'file' as const, content: 'Z-v3-recover\n', mode: 0o644 },
    '.gitignore': { type: 'file' as const, content: 'ignored.txt\n', mode: 0o644 },
    'src/input.txt': { type: 'file' as const, content: 'R03A-UNIQUE-FAILROUND\n', mode: 0o644 },
    ...Object.fromEntries(Array.from({ length: 8 }, (_, i) => [`pad-${i + 1}.txt`,
      { type: 'file' as const, content: `pad-${i + 1}\n`, mode: 0o644 }])),
  }
  const recovered = reconcileTree(src1, exp, { ignoreGhostPrefixes: ['.forge', '.git', 'build'] })
  save('r03a-recover-oracle.json', JSON.stringify(recovered, null, 2))
  record('R03a 恢复树独立 oracle', recovered.ok, JSON.stringify(recovered.mismatches))
  // 保留原 a/b 字节断言，不从远端反生成 expected
  const recOk = rec.ok && rec.row?.status === 'succeeded'
  const a2 = existsSync(path.join(src1, 'a.txt')) && readFileSync(path.join(src1, 'a.txt'), 'utf8').includes('R03A-UNIQUE-a-v2')
  const b2 = existsSync(path.join(src1, 'z-blocked.txt')) && statSync(path.join(src1, 'z-blocked.txt')).isFile()
    && readFileSync(path.join(src1, 'z-blocked.txt'), 'utf8').includes('Z-v3-recover')
  record('R03a 修复后 CLI 重跑收敛（a/b 最终字节）', recOk && a2 && b2,
    `jobOk=${recOk} a2=${a2} b2=${b2}`)
}

// ── R07：两个独立 host 源树各 bind 到容器内 /work，真实 CLI 竞争同一远端树 ──
console.log('\n══ R07 双 client /work + 真实 manifest.version ══')
async function runR07() {
  const hookRoot = process.env.FORGE_TEST_RENDEZVOUS_DIR
  if (!hookRoot || !/test-hooks/.test(process.env.FORGE_CLIENT_FEATURES ?? '')) {
    record('R07 HOLD 前置必须就绪', false, '本批必须使用 test-hooks 和共享停点目录')
    return
  }
  const project = await createLoopbackProject(resolveManagerBaseUrl(PROJECT), BOOTSTRAP_KEY, 'r07')
  const root = mkdtempSync(path.join(FORGE_TEST_ROOT, 'r07-'))
  const sources = [path.join(root, 'a'), path.join(root, 'b')]
  const clients = [`${PROJECT}-r07-a`, `${PROJECT}-r07-b`]
  const rdir = path.join(hookRoot, project.name)
  mkdirSync(rdir, { recursive: true })
  const image = sh('docker', ['inspect', CLIENT, '--format', '{{.Image}}']).out.trim()
  const networks = Object.keys(JSON.parse(sh('docker', ['inspect', CLIENT, '--format', '{{json .NetworkSettings.Networks}}']).out))
  const cfg = `name = "${project.name}"\ntoken = "${project.token}"\nmanager_url = "${MANAGER_URL_IN_NET}"\n[images.build]\nsource = "registry"\nimage = "${FIXTURE_IMAGE}"\n[run]\nimage = "build"\nartifacts = ["build/out.txt"]\n`
  const baseline: Record<string, string> = { 'payload.bin': 'r07-base\n', 'src/input.txt': 'r07-input\n', '.gitignore': 'ignored.txt\n',
    ...Object.fromEntries(Array.from({ length: 8 }, (_, i) => [`pad-${i}.txt`, `pad-${i}\n`])) }
  const put = (src: string, rel: string, content: string) => {
    const abs = path.join(src, rel)
    mkdirSync(path.dirname(abs), { recursive: true })
    chmodSync(path.dirname(abs), 0o755)
    writeFileSync(abs, content)
    chmodSync(abs, 0o644)
  }
  const processes: ReturnType<typeof launchClient>[] = []
  try {
    for (const [i, name] of clients.entries()) {
      for (const [rel, content] of Object.entries({ ...baseline, '.forge/config.toml': cfg })) put(sources[i], rel, content)
      const started = sh('docker', ['run', '-d', '--name', name, '--label', 'forge.test=true',
        '--label', `forge.testRunId=${requireEnv('FORGE_TEST_RUN_ID')}`, '--network', networks[0],
        '-v', `${sources[i]}:/work`, '-v', `${rdir}:${rdir}`, '--entrypoint', 'sleep', image, 'infinity'])
      if (!started.ok) throw new Error(`R07 起 client ${name} 失败: ${started.out}`)
      for (const n of networks.slice(1)) {
        const connected = sh('docker', ['network', 'connect', n, name])
        if (!connected.ok) throw new Error(`R07 接网络失败: ${connected.out}`)
      }
    }
    save('r07-client-identities.json', JSON.stringify({ image, sources, clients, networks,
      mounts: clients.map((n) => sh('docker', ['inspect', n, '--format', '{{json .Mounts}}']).out) }, null, 2))
    const command = (i: number) => `cd /work && HOME=/tmp/r07-${i}-home FORGE_HOME=/tmp/r07-${i}-home/.forge forge run -- --ticks 1`
    const seeds = clients.map((n, i) => {
      const r = sh('docker', ['exec', n, 'sh', '-c', `unset FORGE_TEST_RENDEZVOUS_DIR; ${command(i)}`])
      save(`r07-seed-${i}.log`, r.out)
      return { ...r, job: jobIdFrom(r.out), row: jobRow(jobIdFrom(r.out)) }
    })
    const seed = seeds[0].row
    const same = (row: any) => !!(seed?.workspace_tag && seed?.runner_id && seed?.project_id === project.projectId
      && row?.project_id === project.projectId && row?.workspace_tag === seed.workspace_tag && row?.runner_id === seed.runner_id)
    const seedsOk = seeds.every((s) => s.ok && s.row?.status === 'succeeded' && same(s.row))
    record('R07 两侧 seed 同 project/runner/wst', seedsOk, JSON.stringify(seeds.map((s) => ({ job: s.job, row: s.row }))))
    if (!seedsOk) return
    // 只按实际 tag 读指定工作区，禁止 fallback 到别的 shard；sync_stats 不是版本。
    const ws = path.join(FORGE_TEST_ROOT, 'runner', 'ws', project.projectId, project.name, seed.workspace_tag)
    const manifestPath = path.join(ws, 'manifest.json')
    const readVersion = () => {
      const m = JSON.parse(readFileSync(manifestPath, 'utf8'))
      if (!Number.isSafeInteger(m.version)) throw new Error('manifest.version 非整数')
      return m.version as number
    }
    const before = readVersion()
    save('r07-manifest-before.json', readFileSync(manifestPath, 'utf8'))
    const target = { ...baseline, 'payload.bin': 'r07-A-planned\n' }
    for (const s of sources) put(s, 'payload.bin', target['payload.bin'])
    const expected = Object.fromEntries(Object.entries(target).map(([k, content]) => [k, { type: 'file' as const, content, mode: 0o644 }]))
    const oracle = (src: string) => reconcileTree(src, expected, { ignoreGhostPrefixes: ['.forge', 'build'] })
    const configsEqual = () => sources.every((s) => readFileSync(path.join(s, '.forge/config.toml'), 'utf8') === cfg)
    const plannedTrees = sources.map(oracle)
    const plannedEqual = configsEqual() && plannedTrees.every((r) => r.ok)
    save('r07-planned-oracles.json', JSON.stringify({ plannedTrees, configsEqual: configsEqual() }, null, 2))
    record('R07 两侧完整目标树与配置一致', plannedEqual, JSON.stringify(plannedTrees.map((r) => r.mismatches)))
    if (!plannedEqual) return
    const pending = () => readdirSync(rdir).filter((n) => /^ready-\d+-\d+$/.test(n))
      .map((n) => ({ key: n, release: path.join(rdir, n.replace('ready-', 'release-')) }))
      .filter((r) => !existsSync(r.release))
    const a = launchClient(clients[0], command(0), ['-e', `FORGE_TEST_RENDEZVOUS_DIR=${rdir}`])
    processes.push(a)
    const start = Date.now()
    while (!pending().length && !a.state.finished && Date.now() - start < 25000) await delay(40)
    const hold = pending()[0]
    if (!hold) {
      record('R07 A 必须进 HOLD', false, `finished=${a.state.finished} elapsed=${Date.now() - start}`)
      save('r07-a.log', a.state.out)
      return
    }
    const aJob = jobIdFrom(a.state.out)
    const aRow = jobRow(aJob)
    // HOLD 时验证活跃登记只在 A 的工程根；不是分 HOME 后共享 /work。
    const registry = sources.map((s) => path.join(s, '.forge', 'state', 'builds.json'))
    const reg = registry.map((p) => ({ ino: statSync(p).ino, dev: statSync(p).dev, text: readFileSync(p, 'utf8') }))
    const isolated = !!aJob && reg[0].text.includes(aJob) && !reg[1].text.includes(aJob)
      && !(reg[0].ino === reg[1].ino && reg[0].dev === reg[1].dev)
    const heldVersion = readVersion()
    save('r07-hold-state.json', JSON.stringify({ aJob, aRow, registry, reg, isolated, hold, before, heldVersion, ws }, null, 2))
    record('R07 HOLD 时本地登记隔离且 A 同 runner/wst', isolated && same(aRow) && heldVersion === before,
      `A=${aJob} isolated=${isolated} V=${before}/${heldVersion}`)
    if (!isolated || !same(aRow) || heldVersion !== before) return
    const b = launchClient(clients[1], `unset FORGE_TEST_RENDEZVOUS_DIR; ${command(1)}`)
    processes.push(b)
    const heldAt = Date.now()
    // 留余量给 30s 产品停点；超窗不释放后装作正常竞态。
    while (!b.state.finished && Date.now() - heldAt < 24000) await delay(40)
    const bJob = jobIdFrom(b.state.out)
    const bRow = jobRow(bJob)
    const after = readVersion()
    let meta = JSON.parse(readFileSync(path.join(ws, 'workspace.json'), 'utf8'))
    const releaseDeadline = Math.min(Date.now() + 2000, heldAt + 24000)
    while (meta.reservation && Date.now() < releaseDeadline) {
      await delay(40)
      meta = JSON.parse(readFileSync(path.join(ws, 'workspace.json'), 'utf8'))
    }
    const bOk = b.state.finished && b.state.status === 0 && bRow?.status === 'succeeded' && same(bRow)
      && !meta.reservation && after > before && !a.state.finished && pending().some((r) => r.key === hold.key)
    save('r07-b.log', b.state.out)
    save('r07-manifest-after-b.json', readFileSync(manifestPath, 'utf8'))
    save('r07-v-before-after.json', JSON.stringify({ projectId: project.projectId, ws, aJob, bJob, aRow, bRow,
      before, heldVersion, after, reservation: meta.reservation, bOk }, null, 2))
    record('R07 B 同 runner/wst 推进真实 V 且终态清 reservation', bOk, `V=${before}→${after} B=${bJob} status=${bRow?.status}`)
    if (!bOk) return
    const sourceUnchanged = configsEqual() && oracle(sources[0]).ok && oracle(sources[1]).ok
    const releaseAt = Date.now()
    writeFileSync(hold.release, '')
    const releases = [hold.key]
    const aReservations: Array<{ at: number; job_id: string; manifest_version: number }> = []
    // 若产品重规划再次进停点，只放行、不再改 A 源；正向采样其真实 reserve 基线。
    while (!a.state.finished && Date.now() - releaseAt < 60000) {
      for (const r of pending()) { writeFileSync(r.release, ''); releases.push(r.key) }
      const reservation = JSON.parse(readFileSync(path.join(ws, 'workspace.json'), 'utf8')).reservation
      if (reservation?.job_id === aJob && !aReservations.some((r) => r.manifest_version === reservation.manifest_version)) {
        aReservations.push({ at: Date.now(), job_id: reservation.job_id, manifest_version: reservation.manifest_version })
      }
      await delay(40)
    }
    if (!a.state.finished) { record('R07 A 有界结束', false, 'release 后 60s 未结束'); return }
    await a.done
    const aFinalRow = jobRow(aJob)
    const logs = runnerLogWindow(releaseAt, Date.now(), project.name, seed.workspace_tag, ws)
    save('r07-a.log', a.state.out)
    save('r07-runner-logs.txt', logs.raw)
    save('r07-runner-scoped.txt', logs.scoped)
    const versionPattern = /\b(?:VERSION_MOVED|VERSION_MISMATCH|VersionMoved|VersionMismatch)\b|预留期间版本已变化/
    const versionLines = logs.scoped.split('\n').filter((l) => versionPattern.test(l))
    const signal = versionPattern.test(a.state.out) || (logs.collected && logs.requestIds.length > 0 && versionLines.length > 0)
    const invalid = /SOURCE_CHANGED|SourceChanged|rendezvous.{0,20}(?:超时|timeout)|ALREADY_RESERVED|AlreadyReserved|WORKSPACE_RESERVED|WorkspaceReserved/i.test(a.state.out + logs.scoped)
    const retryTraffic = versionLines.length ? logs.scoped.slice(logs.scoped.indexOf(versionLines[0]) + versionLines[0].length) : ''
    const conflictAt = versionLines.length ? Date.parse(versionLines[0].split(' ')[0]) : NaN
    const rereconciled = /sync 请求已收到[^\n]*operation=SyncManifest/.test(retryTraffic)
    const newBaseline = aReservations.some((r) => r.at >= conflictAt && r.manifest_version >= after)
    const replanned = rereconciled && newBaseline
    const finalVersion = readVersion()
    const failed = a.state.status !== 0 && ['failed', 'canceled'].includes(aFinalRow?.status)
    // 成功本身不算覆盖：必须该轮冲突 + 冲突后重新对账 + 实际 reserve 新基线。
    const recovered = a.state.status === 0 && aFinalRow?.status === 'succeeded' && versionLines.length > 0 && replanned
    const finalTree = oracle(path.join(ws, 'src'))
    const stable = sourceUnchanged && configsEqual() && oracle(sources[0]).ok && oracle(sources[1]).ok
    const covered = signal && !invalid && same(aFinalRow) && (failed || recovered) && finalTree.ok && stable && finalVersion >= after
    save('r07-final-oracle.json', JSON.stringify(finalTree, null, 2))
    save('r07-a2-failside.json', JSON.stringify({ aJob, aFinalRow, aExit: a.state.status, versionLines,
      signal, invalid, releases, aReservations, rereconciled, newBaseline, replanned, failed, recovered, stable, covered,
      correlation: logs.correlation, finalVersion }, null, 2))
    record('R07 版本窗合同（明确版本码 + 失败或真实重规划恢复 + 最终树）', covered,
      `signal=${signal} invalid=${invalid} failed=${failed} recovered=${recovered} stable=${stable} tree=${finalTree.ok}`)
    if (!covered) info('R07 本轮未覆盖，禁止把异常当版本绿', `A=${a.state.status} row=${aFinalRow?.status}`)
  } finally {
    // 前置失败/超窗也留现场；全量日志只作证据，不用于绕过时间窗判绿。
    save('r07-runner-all.log', sh('docker', ['logs', '--timestamps', `${PROJECT}-runner`]).out)
    for (const name of clients) sh('docker', ['rm', '-f', name])
    await Promise.all(processes.map((p) => p.done))
    processes.forEach((p, i) => save(`r07-client-${i}-last.log`, p.state.out))
  }
}
await runR07()

save('r03a-r07-results.json', JSON.stringify({ results, failures }, null, 2))
console.log(`\n通过 ${results.filter((r) => r.ok).length}/${results.length}，失败 ${failures.length}`)
if (failures.length) {
  console.log('失败：\n  - ' + failures.join('\n  - '))
  process.exit(1)
}
process.exit(0)
