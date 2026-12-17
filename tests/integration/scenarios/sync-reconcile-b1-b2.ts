#!/usr/bin/env node --experimental-strip-types
// B1：同 daemon 热缓存；B2：新增 ghost；B3：原叶子 glob 合同的双侧同域与排除保护。
import { spawn, spawnSync } from 'node:child_process'
import { readFileSync, existsSync, statSync, mkdirSync, readdirSync } from 'node:fs'
import path from 'node:path'
import { writeFileSync } from 'node:fs'
import { createLoopbackProject, resolveManagerBaseUrl } from './loopback-project.mjs'
import { queryJobRow, queryRunnerHttp } from './manager-db.mjs'
import { reconcileTree, verifyPreRead, parsePreReadManifest, selfRedCheck } from './sync-reconcile-lib.mjs'
const env = (k: string) => { if (!process.env[k]) throw Error(`缺少 ${k}`); return process.env[k]! }
const P = env('COMPOSE_PROJECT_NAME'), ROOT = env('FORGE_TEST_ROOT'), EV = env('RECONCILE_EVIDENCE'), VARIANT = env('RECONCILE_VARIANT')
const CLIENT = `${P}-client`, RUNNER = `${P}-runner`, MANAGER = `${P}-manager`, IMAGE = env('FIXTURE_IMAGE_TAG')
const q = (s: string) => `'${s.replace(/'/g, `'\\''`)}'`, bad: string[] = [], A = 'A-cache-v1\n', B = 'B-cache-v1\n', Z = 'Z-base\n'
const RDIR = path.join(ROOT, 'b1b2-rendezvous')
mkdirSync(EV, { recursive: true }); mkdirSync(RDIR, { recursive: true })
function save(n: string, v: any) { writeFileSync(path.join(EV, `${n}.json`), JSON.stringify(v, null, 2).replace(/\bfg[pt]_[A-Za-z0-9_-]+/g, '<redacted>').replace(/\bt=[A-Za-z0-9_-]{8,}/g, 't=<redacted>').replace(/Bearer\s+[^"\\\s]+/gi, 'Bearer <redacted>')) }
async function controlled(label: string, args: string[], input?: string, inject?: () => void) {
  let out = '', finished = false, injected = false, hookError: unknown; const holds: string[] = []
  const child = spawn('docker', args, { stdio: ['pipe', 'pipe', 'pipe'] })
  child.stdout.on('data', b => { out += b }); child.stderr.on('data', b => { out += b }); child.stdin.on('error', e => { out += String(e) }); child.stdin.end(input ?? '')
  const done = new Promise<any>(resolve => { child.once('error', e => { finished = true; resolve({ ok: false, code: -1, out: out + String(e) }) }); child.once('close', code => { finished = true; resolve({ ok: code === 0, code, out }) }) })
  const until = Date.now() + 60000
  while (!finished && Date.now() < until) {
    for (const n of readdirSync(RDIR).filter(n => /^ready-\d+-\d+$/.test(n) && !existsSync(path.join(RDIR, n.replace('ready-', 'release-'))))) {
      if (inject && !injected) { try { inject() } catch (e) { hookError = e } injected = true }
      holds.push(n); writeFileSync(path.join(RDIR, n.replace('ready-', 'release-')), '')
    }
    await new Promise(r => setTimeout(r, 30))
  }
  if (!finished) child.kill('SIGTERM')
  const result = await done; save(`${label}-process`, { ...result, holds, injected })
  if (hookError) throw hookError
  if (inject && !injected) throw Error(`${label} 没有触达真实changeset停点`)
  return result
}
function run(args: string[], input?: string) { const r = spawnSync('docker', args, { input, encoding: 'utf8', maxBuffer: 24 * 1024 * 1024 }); return { ok: r.status === 0, code: r.status, out: `${r.stdout ?? ''}${r.stderr ?? ''}` } }
function shell(c: string, s: string) { const r = run(['exec', c, 'sh', '-eu', '-c', s]); if (!r.ok) throw Error(`${c}: ${r.out}`); return r.out }
const client = (s: string) => shell(CLIENT, s), mutate = (s: string) => shell(RUNNER, s)
function need(n: string, ok: boolean, detail: any) { save(n, { ok, detail }); if (!ok) throw Error(`前提未覆盖 ${n}`) }
function verdict(n: string, ok: boolean, detail: any) { save(n, { ok, detail }); console.log(`${ok ? '✅' : '❌'} ${n}`); if (!ok) bad.push(n) }
const text = (f: string) => existsSync(f) ? readFileSync(f, 'utf8') : '', manifest = (s: string) => JSON.parse(readFileSync(path.join(s, '../manifest.json'), 'utf8'))
const put = (f: string, v: string) => client(`mkdir -p ${q(path.posix.dirname(`/work/${f}`))}; printf %s ${q(v)} > ${q(`/work/${f}`)}; chmod 644 ${q(`/work/${f}`)}`)
const state = JSON.parse(readFileSync(path.join(ROOT, 'runner/runner-state.json'), 'utf8')), physical = queryRunnerHttp(MANAGER, state.runner_id)
need('runner-identity', !!physical?.id && !!physical?.http_url, physical)
async function setup(label: string, existingA: boolean, exclude = ['.git', 'build/**', 'excluded/**', 'cache/**']) {
  const p = await createLoopbackProject(resolveManagerBaseUrl(P), process.env.FORGE_BOOTSTRAP_KEY ?? 'forge-test-bootstrap-key', label)
  client('rm -rf /work /root/.forge; mkdir -p /work/.forge')
  const cfg = `name = "${p.name}"\ntoken = "${p.token}"\nmanager_url = "http://manager-control:7878"\n[images.build]\nsource = "registry"\nimage = "${IMAGE}"\n[run]\nimage = "build"\nartifacts = ["build/out.txt"]\n[sync]\nexclude = ${JSON.stringify(exclude)}\n`
  put('.forge/config.toml', cfg)
  const bytes: Record<string, string> = { 'src/input.txt': 'B1B2-canary\n', 'z-blocked.txt': Z, ...Object.fromEntries(Array.from({ length: 10 }, (_, i) => [`pad-${i}.txt`, `pad-${i}\n`])) }
  if (existingA) bytes['a-existing.txt'] = A
  for (const [f, v] of Object.entries(bytes)) put(f, v)
  need(`${label}-no-git`, client('test ! -e /work/.git; printf NO_GIT').trim() === 'NO_GIT', { projectId: p.projectId, project: p.name, bytes, exclude })
  return { p, expected: Object.fromEntries(Object.entries(bytes).map(([f, content]) => [f, { type: 'file' as const, mode: 0o644, content }])) }
}
function guards(src: string, create = false) {
  const files = ['excluded/keep.txt', 'cache/keep.txt', 'build/guard/deep/a.o']
  if (create) for (const f of files) mutate(`mkdir -p ${q(path.dirname(path.join(src, f)))}; printf 'KEEP\n' > ${q(path.join(src, f))}`)
  const ignoredInManifest = Object.keys(manifest(src).entries).filter(f => ['build', 'excluded', 'cache'].some(d => f === d || f.startsWith(`${d}/`)))
  return files.every(f => text(path.join(src, f)) === 'KEEP\n') && ignoredInManifest.length === 0
}
const oracle = (src: string, expected: any) => reconcileTree(src, expected, { ignoreGhostPrefixes: ['.forge', 'build', 'excluded', 'cache'] })
function fault(src: string) { const z = path.join(src, 'z-blocked.txt'); mutate(`rm -rf -- ${q(z)}; mkdir -p -- ${q(z)}; printf block > ${q(`${z}/child`)}; rm -f -- ${q(`${src}/build/pre-read-manifest.txt`)} ${q(`${src}/build/out.txt`)} ${q(`${src}/build/out.bin`)}`) }
function repair(src: string) { const z = path.join(src, 'z-blocked.txt'); mutate(`rm -rf -- ${q(z)}; printf %s ${q(Z)} > ${q(z)}; chmod 644 ${q(z)}`) }
function failEvidence(label: string, transport: 'http' | 'iroh', src: string, started: number, response: any) {
  const ended = Date.now(), r = run(['logs', '--timestamps', '--since', new Date(started).toISOString(), '--until', new Date(ended + 1).toISOString(), RUNNER])
  const lines = r.out.replace(/\x1b\[[0-9;]*m/g, '').split('\n').filter(l => { const t = Date.parse(l.split(' ')[0]); return Number.isFinite(t) && t >= started && t <= ended })
  const renameLines = lines.filter(l => l.includes(path.join(src, 'z-blocked.txt')) && (transport === 'http' || l.includes('operation=SyncChangeset')) && /rename /.test(l) && /失败/.test(l) && /changeset 第\s*②\s*步逐文件落位/.test(l))
  const applyFailed = lines.some(l => /sync changeset apply 完成[^\n]*ok=false/.test(l))
  // HTTP 无 Iroh span/apply 完成日志：用本轮 IPC 失败配真实目标 rename 行；调用处另验 partial 磁盘及清单未提交。
  const transportFailed = transport === 'http' ? response.ok === false : applyFailed
  save(`${label}-failed-window`, { transport, started, ended, response, runnerLogs: r.out, renameLines, applyFailed, transportFailed, manifest: manifest(src) })
  return r.ok && renameLines.length > 0 && transportFailed
}
async function cli(label: string, extra = '--ticks 1', inject?: () => void) {
  const r = await controlled(label, ['exec', '-e', `FORGE_TEST_RENDEZVOUS_DIR=${RDIR}`, CLIENT, 'sh', '-c', `cd /work && forge run -- ${extra}`], undefined, inject), id = r.out.match(/job_[A-Za-z0-9_-]+/)?.[0]
  const row: any = id ? queryJobRow(MANAGER, id, ['status', 'error', 'workspace_tag', 'sync_stats', 'runner_id']) : null
  save(label, { ...r, id, row }); return { ...r, id, row }
}
const ipcPerl = 'use IO::Socket::UNIX; use Socket qw(SOCK_STREAM); my $s=IO::Socket::UNIX->new(Type=>SOCK_STREAM,Peer=>$ARGV[0]) or die $!; $s->autoflush(1); print $s scalar <STDIN>; print scalar <$s>;'
function startDaemon(label: string) {
  const home = `/tmp/forge-${label}-home`, sock = `${home}/daemon.sock`; let ipcSeq = 0
  const ipc = async (cmd: string, inject?: () => void) => { const r = await controlled(`${label}-ipc-${cmd}-${ipcSeq++}`, ['exec', '-i', CLIENT, 'timeout', '35', 'perl', '-e', ipcPerl, sock], JSON.stringify({ v: 1, cmd, path: '/work', runnerId: physical.id, httpUrl: physical.http_url }) + '\n', inject); if (!r.ok) throw Error(r.out); return JSON.parse(r.out.trim()) }
  const identity = () => client(`perl -e 'for(glob "/proc/[0-9]*/cmdline"){open my $f,"<",$_ or next; local $/;my $c=<$f>;next unless index($c,$ARGV[0])>=0 && $c=~/\\0daemon\\0run\\0/;s/cmdline$/stat/;open my $s,"<",$_ or next;my @v=split /\\s+/,<$s>;print "$v[0]:$v[21]\\n"}' ${q(sock)}`).trim()
  client(`cd /work; FORGE_HOME=${home} FORGE_TEST_RENDEZVOUS_DIR=${RDIR} forge daemon start`)
  return { ipc, identity, stop: () => client(`FORGE_HOME=${home} forge daemon stop`) }
}
async function b1() {
  const { p, expected } = await setup('b1-cache', true), daemon = startDaemon('b1'), { ipc, identity } = daemon
  try {
    need('b1-watch', (await ipc('ensure-watch')).ok === true, { root: '/work', physical })
    const seed = await ipc('sync-now'), warm1 = await ipc('sync-now'), warm2 = await ipc('sync-now'), pid = identity()
    const src = path.join(ROOT, 'runner/ws', p.projectId, p.name, p.name, 'src'), before = manifest(src), v = before.version
    const cacheKey = { root: '/work', project: p.name, rulesHash: JSON.parse(text(path.join(src, '../workspace.json'))).sync_rules_hash, v, physical, configSha: client('sha256sum /work/.forge/config.toml').trim() }
    need('b1-warm', seed.ok && warm1.ok && warm2.ok && warm1.pushedFiles === 0 && warm2.pushedFiles === 0 && !!pid && typeof cacheKey.rulesHash === 'string' && oracle(src, expected).ok, { seed, warm1, warm2, pid, src, before, cacheKey, variant: VARIANT })
    need('b1-guards-seed', guards(src, true), src)
    put('a-existing.txt', B); put('z-blocked.txt', 'Z-next\n')
    const started = Date.now(), failed = await ipc('sync-now', () => fault(src)), partial = manifest(src)
    need('b1-partial', failed.ok === false && failEvidence('b1', 'http', src, started, failed) && partial.version === v && JSON.stringify(partial.entries['a-existing.txt']) === JSON.stringify(before.entries['a-existing.txt']) && text(`${src}/a-existing.txt`) === B && statSync(`${src}/z-blocked.txt`).isDirectory(), { failed, v, partial, local: client('cat /work/a-existing.txt'), pid: identity() })
    put('a-existing.txt', A); put('z-blocked.txt', Z); repair(src)
    const recovered = await ipc('sync-now'), tree = oracle(src, expected), after = manifest(src), samePid = identity() === pid
    verdict('B1-hot-cache-recovery', recovered.ok === true && recovered.pushedFiles > 0 && tree.ok && samePid && guards(src) && after.version > v && cacheKey.configSha === client('sha256sum /work/.forge/config.toml').trim(), { recovered, tree, before, after, pid, samePid, cacheKey, guards: guards(src) })
    const unchanged = await ipc('sync-now')
    verdict('B1-nochange', unchanged.ok === true && unchanged.pushedFiles === 0 && oracle(src, expected).ok && identity() === pid, unchanged)
  } finally { daemon.stop() }
}
async function b2(buildAdded: boolean) {
  const label = buildAdded ? 'b2-build-added' : 'b2-partial-added', { p, expected } = await setup(label, false), seed = await cli(`${label}-seed`)
  need(`${label}-seed-ok`, seed.ok && seed.row?.status === 'succeeded' && !!seed.row?.workspace_tag && seed.row.runner_id === physical.id, seed.row)
  const src = path.join(ROOT, 'runner/ws', p.projectId, p.name, seed.row.workspace_tag, 'src'), before = manifest(src), v = before.version
  need(`${label}-new-path-absent`, !before.entries['a-added.txt'] && !existsSync(`${src}/a-added.txt`) && guards(src, true), { src, before })
  if (buildAdded) {
    const changed = await cli(`${label}-mutation`, "--ticks 1 --mutate-src 'a-added.txt=NEW-GHOST'")
    need(`${label}-real-build-added`, changed.ok && changed.row?.status === 'succeeded' && text(`${src}/a-added.txt`) === 'NEW-GHOST\n' && manifest(src).version === v, changed.row)
  } else {
    put('a-added.txt', 'NEW-GHOST\n'); put('z-blocked.txt', 'Z-next\n')
    const started = Date.now(), failed = await cli(`${label}-fail`, '--ticks 1', () => fault(src)), partial = manifest(src)
    need(`${label}-partial`, !failed.ok && ['failed', 'canceled'].includes(failed.row?.status) && failEvidence(label, 'iroh', src, started, failed) && partial.version === v && !partial.entries['a-added.txt'] && text(`${src}/a-added.txt`) === 'NEW-GHOST\n' && statSync(`${src}/z-blocked.txt`).isDirectory() && !existsSync(`${src}/build/pre-read-manifest.txt`), { failed: failed.row, partial, v })
    client('rm -f /work/a-added.txt'); put('z-blocked.txt', Z); repair(src)
  }
  need(`${label}-local-revoked`, client('test ! -e /work/a-added.txt; printf ABSENT').trim() === 'ABSENT', { source: '/work', expected })
  const recovery = await cli(`${label}-recover`), tree = oracle(src, expected), preText = text(`${src}/build/pre-read-manifest.txt`), pre = verifyPreRead(expected, preText, Object.keys(expected))
  save(`${label}-pre-read`, { text: preText, parsed: [...parsePreReadManifest(preText)], pre })
  verdict(`${label}-ghost-clean-before-build`, recovery.ok && recovery.row?.status === 'succeeded' && tree.ok && pre.ok && !parsePreReadManifest(preText).has('a-added.txt') && guards(src), { recovery: recovery.row, tree, pre, guards: guards(src), manifest: manifest(src) })
  const unchanged = await cli(`${label}-nochange`), stats = JSON.parse(unchanged.row?.sync_stats ?? 'null')
  verdict(`${label}-same-version-none`, unchanged.ok && stats?.mode === 'none' && oracle(src, expected).ok && guards(src), { row: unchanged.row, stats })
}
async function b3(kind: 'cli' | 'daemon', rule: 'slash' | 'name' | 'recursive') {
  const label = `B3-${kind}-${rule}`, recursive = rule === 'recursive', outputs = ['build/out.txt', 'build/out.bin', 'build/pre-read-manifest.txt'], exclude = ['.git', rule === 'slash' ? 'build/' : rule === 'name' ? 'build' : 'build/**', 'excluded/**', 'cache/**', ...outputs]
  const { p, expected } = await setup(label, false, exclude), local = { 'build/local.bin': 'LOCAL\n', 'build/guard/deep/a.o': 'LOCAL-DEEP\n', 'build/local-only.bin': 'LOCAL-ONLY\n', 'excluded/keep.txt': 'LOCAL-E\n', 'cache/keep.txt': 'LOCAL-C\n' }
  for (const [f, content] of Object.entries(local)) { put(f, content); if (!recursive && f.startsWith('build/')) expected[f] = { type: 'file', mode: 0o644, content } }
  const daemon = kind === 'daemon' ? startDaemon(label) : null
  try {
    if (daemon) need(`${label}-watch`, (await daemon.ipc('ensure-watch')).ok === true, { physical })
    const sync = (phase: string) => daemon ? daemon.ipc('sync-now') : cli(`${label}-${phase}`), seed = await sync('seed'), pid = daemon?.identity(), tag = daemon ? p.name : seed.row?.workspace_tag
    need(`${label}-seed`, seed.ok && !!tag && (daemon ? !!pid : seed.row?.status === 'succeeded' && seed.row.runner_id === physical.id), { seed, pid, tag, exclude })
    const src = path.join(ROOT, 'runner/ws', p.projectId, p.name, tag, 'src'), sentinels = ['build/local.bin', 'build/guard/deep/a.o', 'excluded/keep.txt', 'cache/keep.txt', 'excluded/remote-only.txt']
    need(`${label}-seed-domain`, text(`${src}/src/input.txt`) === expected['src/input.txt'].content && (recursive || Object.entries(local).filter(([f]) => f.startsWith('build/')).every(([f, v]) => text(path.join(src, f)) === v)), { src, pid, exclude })
    for (const f of sentinels) mutate(`mkdir -p ${q(path.dirname(path.join(src, f)))}; printf 'REMOTE\n' > ${q(path.join(src, f))}`)
    put('src/input.txt', 'B3-normal-B\n'); expected['src/input.txt'].content = 'B3-normal-B\n'
    for (const phase of ['change', 'repeat1', 'repeat2']) {
      const before = new Set(readdirSync(RDIR)), r = await sync(phase), holds = readdirSync(RDIR).filter(n => /^ready-/.test(n) && !before.has(n)), stats = daemon ? null : JSON.parse(r.row?.sync_stats ?? 'null'), files = daemon ? r.pushedFiles : stats?.files
      const guardBytes = Object.fromEntries(sentinels.map(f => [f, text(path.join(src, f))])), protectedFiles = sentinels.filter(f => recursive || !f.startsWith('build/')), safe = protectedFiles.every(f => guardBytes[f] === 'REMOTE\n') && (!recursive || !existsSync(`${src}/build/local-only.bin`))
      const ignored = ['.forge', 'excluded', 'cache', ...(recursive ? ['build'] : outputs)], tree = reconcileTree(src, expected, { ignoreGhostPrefixes: ignored }), pre = daemon ? null : verifyPreRead(expected, text(`${src}/build/pre-read-manifest.txt`), Object.keys(expected)), leaked = Object.keys(manifest(src).entries).filter(f => ['excluded/', 'cache/', ...(recursive ? ['build/'] : [])].some(prefix => f.startsWith(prefix)))
      const changed = phase === 'change', samePid = !daemon || daemon.identity() === pid, ok = r.ok && (daemon || r.row?.status === 'succeeded' && r.row.runner_id === physical.id && r.row.workspace_tag === tag), modeOk = changed ? holds.length > 0 && (!stats || stats.mode === 'incremental') : holds.length === 0 && (!stats || stats.mode === 'none')
      verdict(`${label}-${phase}`, !!ok && files === (changed ? recursive ? 1 : 3 : 0) && modeOk && samePid && tree.ok && (!pre || pre.ok) && safe && leaked.length === 0, { kind, rule, exclude, src, pid, samePid, response: r, stats, holds, files, tree, pre, guardBytes, safe, leaked })
    }
  } finally { daemon?.stop() }
}
const scope = process.argv[2] ?? 'all'
if (!['all', 'b3-only'].includes(scope)) throw Error(`未知scope ${scope}`)
need('oracle-self-red', selfRedCheck(path.join(EV, '.oracle-self-red')).ok, { variant: VARIANT, scope })
const b3Tasks = (['cli', 'daemon'] as const).flatMap(kind => (['slash', 'name', 'recursive'] as const).map(rule => [`B3-${kind}-${rule}`, () => b3(kind, rule)] as const))
for (const [label, task] of [...b3Tasks, ...(scope === 'all' ? ([['B1', b1], ['B2-partial', () => b2(false)], ['B2-build-added', () => b2(true)]] as const) : [])]) {
  try { await task() } catch (error) { verdict(`${label}-precondition-or-error`, false, { error: String(error) }) }
}
save('b1-b2-results', { variant: VARIANT, scope, failures: bad }); process.exit(bad.length ? 1 : 0)
