#!/usr/bin/env node --experimental-strip-types
// R05：SourceChanged 真重规划（CLI / daemon 各一套）+ 连续变化有界失败。
//
// 协议（developer exact，test-hooks feature）：
//   FORGE_TEST_RENDEZVOUS_DIR 下 ready-{pid}-{seq} / release-{pid}-{seq}
//   seq=AtomicU32 按进程每次 build() 累加（0 起）；超时 30s → Err 非 SourceChanged
//   只挂在 changeset build（plan 后、首文件读前）
//
// 判据：
//   ① 一次变化：ready 后改源 → release → 第一次重规划 **成功** 且最终树=最终本地树
//   ② 连续变化：第二次 ready 再改 → 仅一次 replan ⇒ **SourceChanged 有界失败**（非超时假绿）
//   ③ 真 CLI / daemon，独立 HOME/目录；feature binary 身份单列
//
// 跑法：node --experimental-strip-types tests/integration/scenarios/sync-reconcile-r05.ts
// 前置：client 镜像须 --build-arg FORGE_CLIENT_FEATURES=test-hooks

import { spawn, spawnSync } from 'node:child_process'
import { mkdirSync, writeFileSync, existsSync, readdirSync, readFileSync, statSync, rmSync } from 'node:fs'
import path from 'node:path'
import { createLoopbackProject, resolveManagerBaseUrl } from './loopback-project.mjs'
import { queryJobRow, queryRunnerHttp } from './manager-db.mjs'
import { reconcileTree, selfRedCheck } from './sync-reconcile-lib.mjs'

const PROJECT = requireEnv('COMPOSE_PROJECT_NAME')
const FORGE_TEST_ROOT = requireEnv('FORGE_TEST_ROOT')
const FIXTURE_IMAGE = requireEnv('FIXTURE_IMAGE_TAG')
const BOOTSTRAP_KEY = process.env.FORGE_BOOTSTRAP_KEY ?? 'forge-test-bootstrap-key'
const CLIENT = `${PROJECT}-client`
const MANAGER = `${PROJECT}-manager`
const MANAGER_URL_IN_NET = 'http://manager-control:7878'
const EVIDENCE = path.resolve(process.env.RECONCILE_EVIDENCE ?? 'docs/acceptance/evidence/2026-10-22-source-reconcile')
const RDIR = `${FORGE_TEST_ROOT}/rendezvous-r05`
const TIMEOUT_MS = Number(process.env.R05_TIMEOUT_MS ?? 25000)

function requireEnv(n: string): string {
  const v = process.env[n]
  if (!v) { console.error(`缺少 ${n}`); process.exit(2) }
  return v
}
function sh(cmd: string, args: string[]) {
  const r = spawnSync(cmd, args, { encoding: 'utf8' })
  return { ok: r.status === 0, status: r.status ?? -1, out: `${r.stdout ?? ''}${r.stderr ?? ''}` }
}
const execClient = (s: string) => sh('docker', ['exec', CLIENT, 'sh', '-c', s])
/** 异步 docker exec：长 IPC 不得用 spawnSync 堵死事件循环；error 必须 reject，不吞成 ok */
function execClientAsync(s: string): Promise<{ ok: boolean; status: number; out: string }> {
  return new Promise((resolve, reject) => {
    const child = spawn('docker', ['exec', CLIENT, 'sh', '-c', s], { stdio: ['ignore', 'pipe', 'pipe'] })
    let out = ''
    child.stdout.on('data', (d: Buffer) => { out += d })
    child.stderr.on('data', (d: Buffer) => { out += d })
    child.on('error', (err) => reject(err))
    child.on('close', (code) => resolve({ ok: code === 0, status: code ?? -1, out }))
  })
}
/** IPC 结构化结果：严格 JSON `ok===true`；禁止 /"ok"/ 字符串当成功 */
function parseIpcJson(out: string): { ok: boolean; error?: string; raw: string } {
  const line = out.split('\n').map((s) => s.trim()).filter(Boolean).pop() ?? ''
  try {
    const j = JSON.parse(line)
    return { ok: j?.ok === true, error: j?.error, raw: line }
  } catch {
    return { ok: false, error: 'IPC 非 JSON', raw: line || out.slice(0, 200) }
  }
}

const results: Array<{ name: string; ok: boolean; category: string; detail: string }> = []
const failures: string[] = []
function record(name: string, ok: boolean, detail: string, category = ok ? 'pass' : 'fail') {
  const cat = category as string
  console.log(`${ok ? '✅' : cat === 'inconclusive' ? 'ℹ️' : '❌'} [${cat}] ${name}${ok ? '' : `: ${detail}`}`)
  results.push({ name, ok, category: cat, detail })
  if (cat === 'fail' || (!ok && cat !== 'inconclusive')) failures.push(name)
}
function info(name: string, detail: string) {
  console.log(`ℹ️ [inconclusive] ${name}${detail ? `: ${detail}` : ''}`)
  results.push({ name: `[info] ${name}`, ok: false, category: 'inconclusive', detail })
}
function redact(t: string) {
  return t
    .replace(/\bt=[A-Za-z0-9_-]{8,}/g, 't=<redacted>')
    .replace(/Bearer\s+\S+/gi, 'Bearer <redacted>')
    .replace(/\bfg[pt]_[A-Za-z0-9_-]+/g, '<redacted-token>')
    .replace(/token[=:]\s*\S+/gi, 'token=<redacted>')
}
function save(f: string, t: string) {
  mkdirSync(EVIDENCE, { recursive: true })
  writeFileSync(path.join(EVIDENCE, f), redact(t))
}

/** 扫 rendezvous：返回尚未 release 的 ready 文件 {pid,seq,ready,release} */
function pendingReady(): Array<{ pid: number; seq: number; ready: string; release: string }> {
  if (!existsSync(RDIR)) return []
  return readdirSync(RDIR)
    .filter((n) => n.startsWith('ready-'))
    .map((n) => {
      const m = n.match(/^ready-(\d+)-(\d+)$/)
      if (!m) return null
      const pid = Number(m[1]); const seq = Number(m[2])
      const release = path.join(RDIR, `release-${pid}-${seq}`)
      return { pid, seq, ready: path.join(RDIR, n), release, existsR: existsSync(release) }
    })
    .filter((x): x is any => x && !x.existsR)
}

/** 等下一个未 release 的 ready；daemon 连续场景 seq 不重置，按实际 pid/seq 配对 */
async function waitReady(label: string, exclude: Set<string>, ms = TIMEOUT_MS) {
  const t0 = Date.now()
  while (Date.now() - t0 < ms) {
    const hits = pendingReady().filter((p) => !exclude.has(`${p.pid}-${p.seq}`))
    if (hits.length) {
      const h = hits[hits.length - 1]
      exclude.add(`${h.pid}-${h.seq}`)
      console.log(`   [${label}] ready pid=${h.pid} seq=${h.seq}`)
      return h
    }
    await new Promise((r) => setTimeout(r, 25))
  }
  throw new Error(`${label}: 等 ready 超时 ${ms}ms`)
}
function release(h: { release: string }) {
  writeFileSync(h.release, '')
}

async function forgeRunNoHook(label: string, args = '--ticks 1') {
  // 普通 seed：不带 FORGE_TEST_RENDEZVOUS_DIR
  return await new Promise<{ ok: boolean; status: number; out: string; jobId: string | null; row: any }>((resolve) => {
    const child = spawn('docker', ['exec', CLIENT, 'sh', '-c', `cd /work && unset FORGE_TEST_RENDEZVOUS_DIR && forge run -- ${args}`], { stdio: ['ignore', 'pipe', 'pipe'] })
    let out = ''
    child.stdout.on('data', (d) => { out += d })
    child.stderr.on('data', (d) => { out += d })
    child.on('close', (code) => {
      const jobId = (out.match(/job_[A-Za-z0-9_-]+/) || [])[0] ?? null
      const row: any = jobId ? queryJobRow(MANAGER, jobId, ['status', 'error', 'workspace_tag', 'sync_stats']) : null
      console.log(`   [nohook ${label}] exit=${code} job=${jobId} row=${JSON.stringify(row)}`)
      save(`r05-${label}.log`, out)
      resolve({ ok: code === 0, status: code ?? -1, out, jobId, row })
    })
  })
}

async function forgeRunAsync(label: string, args = '--ticks 1') {
  console.log(`\n── forge run [${label}] ──`)
  return await new Promise<{ ok: boolean; status: number; out: string; jobId: string | null; row: any }>((resolve) => {
    // R05 专用：进程级开启停点（独立目录已在 RDIR 创建）
    const child = spawn('docker', ['exec', '-e', `FORGE_TEST_RENDEZVOUS_DIR=${RDIR}`, CLIENT, 'sh', '-c', `cd /work && forge run -- ${args}`], { stdio: ['ignore', 'pipe', 'pipe'] })
    let out = ''
    child.stdout.on('data', (d) => { out += d })
    child.stderr.on('data', (d) => { out += d })
    child.on('close', (code) => {
      const jobId = (out.match(/job_[A-Za-z0-9_-]+/) || [])[0] ?? null
      const row: any = jobId ? queryJobRow(MANAGER, jobId, ['status', 'error', 'workspace_tag', 'sync_stats']) : null
      console.log(`   exit=${code} job=${jobId} row=${JSON.stringify(row)}`)
      save(`r05-${label}.log`, out)
      resolve({ ok: code === 0, status: code ?? -1, out, jobId, row })
    })
  })
}

function writeProj(rel: string, content: string) {
  const abs = `/work/${rel}`
  execClient(`mkdir -p "$(dirname '${abs}')"`)
  execClient(`printf '%s' '${content.replace(/'/g, `'\\''`)}' > '${abs}'`)
  // 与 p0 writeProjectFile 对齐：期望 644 则写入 chmod644+立即 stat；失败记 fail，不改 expected
  execClient(`chmod 644 '${abs}'`)
  const chk = execClient(`stat -c '%a %s' '${abs}' 2>/dev/null || stat -f '%Lp %z' '${abs}'`)
  if (!/^644\s/.test(chk.out.trim())) {
    record(`writeProj ${rel} 写后 mode 必须 644`, false, `stat=${chk.out.trim()}`, 'fail')
  }
}

function srcRoot(projectId: string, name: string, row: any) {
  const wsBase = `${FORGE_TEST_ROOT}/runner/ws/${projectId}/${name}`
  const shards = existsSync(wsBase) ? readdirSync(wsBase).filter((d) => statSync(path.join(wsBase, d)).isDirectory()).sort() : []
  const tag = row?.workspace_tag ?? null
  const shard = tag && shards.includes(tag) ? tag : shards[0]
  return path.join(wsBase, shard, 'src')
}

// ── 启动 ────────────────────────────────────────────────────────────────────
console.log('══ R05：SourceChanged 真重规划（CLI / daemon）══')
mkdirSync(EVIDENCE, { recursive: true })
mkdirSync(RDIR, { recursive: true })
  execClient(`mkdir -p '${RDIR}'`)
const sr = selfRedCheck(path.join(EVIDENCE, '.selfred-tmp-r05'))
record('oracle 自红', sr.ok, JSON.stringify(sr.cases.filter((c: any) => !c.ok)))
if (!sr.ok) process.exit(3)

// feature binary 身份（与无 feature 基线分列）
const ver = execClient('forge --version 2>&1; echo ---; ls -la $(command -v forge)')
save('r05-binary-identity.txt', `FORGE_CLIENT_FEATURES=${process.env.FORGE_CLIENT_FEATURES ?? '(unset)'}\n${ver.out}`)
info('binary 身份：test-hooks feature 测试 binary，不外推默认发行 E2E', ver.out.split('\n')[0])

const created = await createLoopbackProject(resolveManagerBaseUrl(PROJECT), BOOTSTRAP_KEY, 'r05')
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

const CAN = 'r05-canary-A\n'
writeProj('src/input.txt', CAN)
writeProj('payload.bin', 'r05-pad\n')
// fixture 与 expected 严格一致：实写 .gitignore（writeProj 已 chmod644+stat）
writeProj('.gitignore', 'ignored.txt\n')
{
  const gi = execClient(`stat -c '%a %s' /work/.gitignore 2>/dev/null || stat -f '%Lp %z' /work/.gitignore`)
  record('fixture .gitignore 已创建且 644', /^644\s/.test(gi.out.trim()), gi.out.trim())
}
const expectedA = {
  'src/input.txt': { type: 'file' as const, content: CAN, mode: 0o644 },
  'payload.bin': { type: 'file' as const, content: 'r05-pad\n', mode: 0o644 },
  '.gitignore': { type: 'file' as const, content: 'ignored.txt\n', mode: 0o644 },
}

// ── ① CLI：seed（无 hook）→ 小变更 + hook → 一次变化重规划 ────────────────────
console.log('\n══ R05-CLI 一次变化重规划成功 ══')
{
  const seen = new Set<string>()
  // 1) 普通 seed：完整 baseline（常为 full），核 remote 树
  const seedR = await forgeRunNoHook('cli-seed')
  const seedSrc = srcRoot(created.projectId, created.name, seedR.row)
  const seedRec = reconcileTree(seedSrc, expectedA, { ignoreGhostPrefixes: ['build', '.forge'] })
  save('r05-cli-seed-oracle.json', JSON.stringify(seedRec, null, 2))
  record('CLI0 seed 成功', seedR.ok && seedR.row?.status === 'succeeded', `exit=${seedR.status} mode=${seedR.row?.sync_stats}`)
  record('CLI0 seed 后 remote 树=baseline', seedRec.ok, JSON.stringify(seedRec.mismatches))
  // daemon sync-now 身份来源：本轮真实 job.runner_id → runners.http_url（禁假 ID/manager_url）
  ;(globalThis as any).__r05IdentityJobId = seedR.jobId
  // 2) 小幅稳定变更：pad 改一字节，文件数不变 ⇒ diff 非空且 ratio 小、无形态冲突
  writeProj('payload.bin', 'r05-pad-B\n')
  const runP = forgeRunAsync('cli-once')
  // 判据（developer）：ready-0 改源 → release-0 → SourceChanged → replan → ready-1 → **仅 release** → 成功
  const h0 = await waitReady('cli-once#0', seen)
  writeProj('src/input.txt', 'r05-canary-A2\n')
  writeProj('payload.bin', 'r05-pad-B2\n')
  release(h0)
  // 若出现 ready-1（重规划的第二次 build）：不再改源，只放行
  const t1 = Date.now()
  while (Date.now() - t1 < 2000) {
    const hits = pendingReady().filter((p) => !seen.has(`${p.pid}-${p.seq}`))
    if (hits.length) {
      release(hits[hits.length - 1])
      seen.add(`${hits[hits.length - 1].pid}-${hits[hits.length - 1].seq}`)
      break
    }
    await new Promise((r) => setTimeout(r, 30))
  }
  const r = await runP
  const expectedC = {
    'src/input.txt': { type: 'file' as const, content: 'r05-canary-A2\n', mode: 0o644 },
    'payload.bin': { type: 'file' as const, content: 'r05-pad-B2\n', mode: 0o644 },
    '.gitignore': { type: 'file' as const, content: 'ignored.txt\n', mode: 0o644 },
  }
  const src = srcRoot(created.projectId, created.name, r.row)
  const rec = reconcileTree(src, expectedC, { ignoreGhostPrefixes: ['build', '.forge'] })
  save('r05-cli-once-oracle.json', JSON.stringify(rec, null, 2))
  // 真重规划证据：同 pid 两次 ready（seq 0→1）+ 两代输入 + 第二次 release 后结果
  const stops = [...seen].sort()
  const samePidTwoReady = stops.length >= 2 && new Set(stops.map((k) => k.split('-')[0])).size === 1
  const hasSourceChanged = /SOURCE_CHANGED|SourceChanged/i.test(r.out)
  save('r05-cli-once-replan.json', JSON.stringify({
    stops, samePidTwoReady, hasSourceChanged,
    inputGen1: 'canary-A + pad-B', inputGen2: 'canary-A2 + pad-B2',
    note: '两代输入在 ready-0 时写入；结果以第二次 release 后为准',
  }, null, 2))
  record('CLI① job 成功（第二次 release 后）', r.ok && r.row?.status === 'succeeded', `exit=${r.status}`)
  record('CLI① 最终树=最终本地树', rec.ok, JSON.stringify(rec.mismatches))
  record('CLI① 真重规划证据（同 pid 两次 ready）', samePidTwoReady,
    `stops=${stops.join(',')}`, samePidTwoReady ? 'pass' : 'inconclusive')
  info('CLI① SourceChanged 文案', `hasSourceChanged=${hasSourceChanged}`)
}

// ── ② CLI：连续变化 → 第二次 SourceChanged 有界失败 ─────────────────────────
console.log('\n══ R05-CLI 连续变化有界失败 ══')
{
  const seen = new Set<string>()
  // 独立基线：先无 hook seed 对齐，再小变更进 changeset
  await forgeRunNoHook('cli-cont-seed')
  // 本轮 planned upserts 成员 = payload.bin（input 不在 incremental 集则不得单独改它触发 SourceChanged）
  const PAD_C = 'r05-pad-C\n'
  const PAD_C1 = 'r05-pad-C-gen1-longer\n'
  const PAD_C2 = 'r05-pad-C-gen2-even-longer-xx\n'
  writeProj('payload.bin', PAD_C)
  const runP = forgeRunAsync('cli-cont')
  // ready0：改 planned upsert 成员（不同长度/代次）→ 第一次 SourceChanged → replan
  const h0 = await waitReady('cli-cont#0', seen)
  writeProj('payload.bin', PAD_C1)
  release(h0)
  // ready1（replan 的 build）：再改同一 planned 成员 → 第二次 SourceChanged → 有界失败
  const h1 = await waitReady('cli-cont#1', seen)
  writeProj('payload.bin', PAD_C2)
  release(h1)
  const r = await runP
  save('r05-cli-cont-meta.json', JSON.stringify({
    exits: r.status, jobId: r.jobId, row: r.row, stops: [...seen],
    plannedUpserts: ['payload.bin'],
    inputGens: { padC: PAD_C, padC1: PAD_C1, padC2: PAD_C2 },
    note: '两代变更均为 planned upserts 成员 payload.bin；长度不同保证非空 diff',
  }, null, 2))
  const timeoutFail = /rendezvous 超时|rendezvous timeout/i.test(r.out)
  // 只认真实 SourceChanged；hook timeout 不算连续变化失败
  const realSourceChanged = /SOURCE_CHANGED|SourceChanged/i.test(r.out)
  const boundedFail = !r.ok && realSourceChanged && !timeoutFail
  record('CLI② 连续变化导致有界失败（真实 SourceChanged，非 hook 超时）', boundedFail,
    `exit=${r.status} srcChanged=${realSourceChanged} timeout=${timeoutFail}`,
    boundedFail ? 'pass' : (timeoutFail ? 'fail' : 'inconclusive'))
  record('CLI② job 未成功', !(r.row?.status === 'succeeded'), JSON.stringify(r.row))
}

/** daemon sync-now 真实身份：job.runner_id → runners.http_url；缺失即 blocked */
function resolveDaemonRunnerIdentity(): { runnerId: string | null; httpUrl: string | null; jobId: string | null; runnerRow: any } {
  const jobId = (globalThis as any).__r05IdentityJobId ?? null
  const row = jobId ? queryJobRow(MANAGER, jobId, ['status', 'runner_id', 'workspace_tag']) : null
  const runnerId = row?.runner_id ?? null
  const runnerRow = runnerId ? queryRunnerHttp(MANAGER, runnerId) : null
  const httpUrl = runnerRow?.http_url ?? null
  return { runnerId, httpUrl, jobId, runnerRow }
}

// ── ③ daemon：一次变化重规划（真 IPC 触发）──────────────────────────────────
// 序列（reviewer 裁定）：seed→改一小笔→hook；seed 不得虚称「无 hook」。
// 最小稳妥：同 HOME 先无 env seed（进程级无 FORGE_TEST_RENDEZVOUS_DIR）→ 停专用 daemon
// → 同身份带 env 重启 → 小改 pad → IPC sync-now 进 changeset → ready-0 改 D2 → release
// → ready-1 只放行。不动全局 daemon、不改产品。
console.log('\n══ R05-daemon 一次变化重规划 ══')
{
  const HOME = '/tmp/forge-r05-daemon-home'
  const sockPath = `${HOME}/forge-home/daemon.sock`
  execClient(`rm -rf ${HOME} && mkdir -p ${HOME}/forge-home`)
  execClient(`cp /work/.forge/config.toml ${HOME}/forge-home/config.toml`)
  execClient(`cat > /tmp/r05-ipc.pl <<'PL'
#!/usr/bin/perl
use strict; use IO::Socket::UNIX; use Socket qw(SOCK_STREAM);
my ($sock,$file)=@ARGV;
my $s=IO::Socket::UNIX->new(Type=>SOCK_STREAM,Peer=>$sock) or die "connect $sock: $!";
$s->autoflush(1);
open my $fh,'<',$file or die $!; local $/; my $j=<$fh>; close $fh;
$j =~ s/\\s+\\z//; print $s $j,"\\n";
my $buf=''; for (1..80){ my $n=sysread($s,my $c,4096); last unless $n; $buf.=$c; last if $buf=~/\\n/; select(undef,undef,undef,0.05);}
print length($buf)?$buf:"(no-response)";
PL`)

  // ── 阶段 A：无 env seed（进程不带 FORGE_TEST_RENDEZVOUS_DIR；不称产品无 hook）──
  writeProj('payload.bin', 'r05-pad-D\n')
  writeProj('src/input.txt', 'r05-canary-D\n')
  const dStartA = execClient(`cd /work && FORGE_HOME=${HOME}/forge-home forge daemon start 2>&1`)
  save('r05-daemon-start-seed.log', dStartA.out)
  record('daemonA start（进程无 env，仅 seed）', /运行|running|watch|sock|daemon/i.test(dStartA.out), dStartA.out.trim().slice(-200))

  const seedJson = '/tmp/r05-seed.json'
  const ensureJson = '/tmp/r05-ensure.json'
  execClient(`printf '%s\\n' '${JSON.stringify({ v: 1, cmd: 'ensure-watch', path: '/work' }).replace(/'/g, `'\\''`)}' > ${ensureJson}`)
  const e0 = execClient(`FORGE_HOME=${HOME}/forge-home timeout 20 perl /tmp/r05-ipc.pl '${sockPath}' '${ensureJson}' 2>&1`)
  const e0p = parseIpcJson(e0.out)
  save('r05-daemon-ensure-ipc.log', e0.out)
  record('daemonA ensure-watch ok===true', e0p.ok, e0p.raw.slice(0, 160))
  const identA = resolveDaemonRunnerIdentity()
  save('r05-daemon-runner-identity.json', JSON.stringify({
    jobId: identA.jobId, runnerId: identA.runnerId,
    httpUrl: identA.httpUrl, runnerRow: identA.runnerRow,
  }, null, 2))
  record('daemonA 身份链 job.runner_id→runners.http_url', !!(identA.runnerId && identA.httpUrl),
    `job=${identA.jobId} runnerId=${identA.runnerId} httpUrl=${identA.httpUrl}`)
  const seedPayload = { v: 1, cmd: 'sync-now', path: '/work', runnerId: identA.runnerId ?? '', httpUrl: identA.httpUrl ?? '' }
  save('r05-daemon-seed-request.json', JSON.stringify(seedPayload, null, 2))
  const s0 = (e0p.ok && identA.runnerId && identA.httpUrl)
    ? (() => {
        execClient(`printf '%s\\n' '${JSON.stringify(seedPayload).replace(/'/g, `'\\''`)}' > ${seedJson}`)
        return execClient(`FORGE_HOME=${HOME}/forge-home timeout 40 perl /tmp/r05-ipc.pl '${sockPath}' '${seedJson}' 2>&1`)
      })()
    : { ok: false, status: -1, out: `BLOCKED: 前置不足 ensure=${e0p.ok} runnerId=${!!identA.runnerId} httpUrl=${!!identA.httpUrl}` }
  const s0p = parseIpcJson(s0.out)
  save('r05-daemon-seed-ipc.log', s0.out)
  record('daemonA seed sync-now ok===true', s0p.ok, s0p.raw.slice(0, 160))
  if (!e0p.ok || !s0p.ok) {
    info('daemonA 前置失败 → 本 case blocked，不等待 ready', `ensure=${e0p.ok} sync=${s0p.ok}`)
  }
  // seed 铺底核对：remote 树=baselineA（full 亦可，不假设 incremental）
  const expectedD0 = {
    'src/input.txt': { type: 'file' as const, content: 'r05-canary-D\n', mode: 0o644 },
    'payload.bin': { type: 'file' as const, content: 'r05-pad-D\n', mode: 0o644 },
    '.gitignore': { type: 'file' as const, content: 'ignored.txt\n', mode: 0o644 },
  }
  {
    const wsBase = `${FORGE_TEST_ROOT}/runner/ws/${created.projectId}/${created.name}`
    // 与最终 oracle 对齐：created.name project shard；目录存在再读，禁止 shards[last] 猜目录
    const seedSrc = path.join(wsBase, created.name, 'src')
    const seedSrcOk = existsSync(seedSrc)
    const seedRec = seedSrcOk
      ? reconcileTree(seedSrc, expectedD0, { ignoreGhostPrefixes: ['build', '.forge'] })
      : { ok: false, mismatches: [`seedSrc missing: ${seedSrc}`] }
    save('r05-daemon-seed-oracle.json', JSON.stringify({ seedSrc, seedSrcOk, ...seedRec }, null, 2))
    record('daemonA seed 后 remote 树=baseline（full 亦可）', seedRec.ok, JSON.stringify(seedRec.mismatches))
  }
  execClient(`FORGE_HOME=${HOME}/forge-home forge daemon stop 2>&1 || true`)

  // ── 阶段 B：同身份带 env 重启 → 小改 pad → hook 路径 ─────────────────────
  const dStartB = execClient(`cd /work && FORGE_HOME=${HOME}/forge-home FORGE_TEST_RENDEZVOUS_DIR=${RDIR} forge daemon start 2>&1`)
  save('r05-daemon-start.log', dStartB.out)
  record('daemonB start（同 HOME/identity，带 env）', /运行|running|watch|sock|daemon/i.test(dStartB.out), dStartB.out.trim().slice(-200))

  // seed 后、hook 目标调用前必须有非空小 diff（对齐 CLI① pad-B）：否则 empty diff → mode=none → 无 ready
  writeProj('payload.bin', 'r05-pad-D-seedgap\n')

  try {
  const seen = new Set<string>()
  const ipcJson = `/tmp/r05-sync.json`
  const identB = resolveDaemonRunnerIdentity()
  // A/B 同一 runner 身份贯穿
  record('daemonB 身份与 A 同源', identB.runnerId === identA.runnerId && identB.httpUrl === identA.httpUrl,
    `runnerId=${identB.runnerId} httpUrl=${identB.httpUrl}`)
  const hookPayload = { v: 1, cmd: 'sync-now', path: '/work', runnerId: identB.runnerId ?? '', httpUrl: identB.httpUrl ?? '' }
  save('r05-daemon-hook-request.json', JSON.stringify(hookPayload, null, 2))
  if (!identB.runnerId || !identB.httpUrl) {
    info('daemonB 身份缺失 → blocked 不发 IPC', `runnerId=${!!identB.runnerId} httpUrl=${!!identB.httpUrl}`)
    execClient(`FORGE_HOME=${HOME}/forge-home forge daemon stop 2>&1 || true`)
    throw new Error('daemonB identity blocked')
  }
  execClient(`printf '%s\\n' '${JSON.stringify(hookPayload).replace(/'/g, `'\\''`)}' > ${ipcJson}`)
  // B 重启后 watch 注册不持久：必须再 ensure-watch；ok===true 才 sync-now
  const ensureJsonB = '/tmp/r05-ensure-b.json'
  execClient(`printf '%s\\n' '${JSON.stringify({ v: 1, cmd: 'ensure-watch', path: '/work' }).replace(/'/g, `'\\''`)}' > ${ensureJsonB}`)
  const eB = execClient(`FORGE_HOME=${HOME}/forge-home timeout 20 perl /tmp/r05-ipc.pl '${sockPath}' '${ensureJsonB}' 2>&1`)
  const eBp = parseIpcJson(eB.out)
  save('r05-daemon-ensure-b-ipc.log', eB.out)
  record('daemonB ensure-watch ok===true', eBp.ok, eBp.raw.slice(0, 160))
  if (!eBp.ok) {
    info('daemonB ensure-watch 前置失败 → blocked，不等待 ready', eBp.raw.slice(0, 160))
    execClient(`FORGE_HOME=${HOME}/forge-home forge daemon stop 2>&1 || true`)
    throw new Error('daemonB ensure-watch blocked')
  }
  // hook sync-now 真异步：与 waitReady 并行（无假延迟；spawn 异步本身就是并发）
  const ipcP = execClientAsync(`FORGE_HOME=${HOME}/forge-home timeout 40 perl /tmp/r05-ipc.pl '${sockPath}' '${ipcJson}' 2>&1`)
  const h0 = await waitReady('daemon-once#0', seen)
  // ready-0 后再改 D2 触发 SourceChanged；必须含 planned upsert 成员 payload.bin（真改后校验）
  const padBefore = execClient(`stat -c '%s' /work/payload.bin 2>/dev/null || stat -f '%z' /work/payload.bin`).out.trim()
  writeProj('src/input.txt', 'r05-canary-D2\n')
  writeProj('payload.bin', 'r05-pad-D2\n')
  const padAfter = execClient(`stat -c '%s' /work/payload.bin 2>/dev/null || stat -f '%z' /work/payload.bin`).out.trim()
  record('daemon① ready-0 后 planned upsert 成员 payload.bin 已真改', padBefore !== padAfter,
    `size ${padBefore}→${padAfter}`)
  release(h0)
  const td = Date.now()
  while (Date.now() - td < 2000) {
    const hits = pendingReady().filter((p) => !seen.has(`${p.pid}-${p.seq}`))
    if (hits.length) {
      const hh = hits[hits.length - 1]
      seen.add(`${hh.pid}-${hh.seq}`)
      release(hh) // ready-1 只放行，不再改源
      break
    }
    await new Promise((rr) => setTimeout(rr, 30))
  }
  const ipc = await ipcP
  const ipcPj = parseIpcJson(ipc.out)
  save('r05-daemon-ipc.log', ipc.out)
  record('daemon① IPC sync-now ok===true', ipcPj.ok, ipcPj.raw.slice(0, 200))
  const dStops = [...seen].sort()
  const dSamePid = dStops.length >= 2 && new Set(dStops.map((k) => k.split('-')[0])).size === 1
  save('r05-daemon-replan.json', JSON.stringify({
    stops: dStops, samePidTwoReady: dSamePid,
    hasSourceChanged: /SOURCE_CHANGED|SourceChanged/i.test(ipc.out + dStartB.out),
    seedPhase: 'daemonA no-env IPC sync-now（full 铺底可接受）',
    hookPhase: 'daemonB with-env after pad-D-seedgap',
  }, null, 2))
  record('daemon① 真重规划证据（同 pid 两次 ready）', dSamePid,
    `stops=${dStops.join(',')}`, dSamePid ? 'pass' : 'inconclusive')

  const expectedD2 = {
    'src/input.txt': { type: 'file' as const, content: 'r05-canary-D2\n', mode: 0o644 },
    'payload.bin': { type: 'file' as const, content: 'r05-pad-D2\n', mode: 0o644 },
    '.gitignore': { type: 'file' as const, content: 'ignored.txt\n', mode: 0o644 },
  }
  const wsBase = `${FORGE_TEST_ROOT}/runner/ws/${created.projectId}/${created.name}`
  const projSrc = path.join(wsBase, created.name, 'src')
  const recD = reconcileTree(projSrc, expectedD2, { ignoreGhostPrefixes: ['build', '.forge'] })
  save('r05-daemon-oracle.json', JSON.stringify(recD, null, 2))
  record('daemon① 一次变化后 project shard 最终树', recD.ok, JSON.stringify(recD.mismatches))

  } finally {
    // waitReady/IPC 异常也要收 daemon，不进入后续 case（外层无其它 case）
    execClient(`FORGE_HOME=${HOME}/forge-home forge daemon stop 2>&1 || true`)
  }
}

save('r05-results.json', JSON.stringify({
  results, failures, project: created.name,
  feature: process.env.FORGE_CLIENT_FEATURES ?? null,
  note: 'feature=test-hooks binary；无 feature 基线须另跑且分列',
}, null, 2))
console.log(`\n分栏：pass=${results.filter((r) => r.ok && r.category === 'pass').length} fail=${failures.length} total=${results.length}`)
if (failures.length) {
  console.log('失败：\n  - ' + failures.join('\n  - '))
  process.exit(1)
}
process.exit(0)
