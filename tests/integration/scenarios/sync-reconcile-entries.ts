#!/usr/bin/env node --experimental-strip-types
// 入口矩阵最小切片（设施，候选窗口才跑通）：
//   A. 无 .git 工程 → 一次真 forge run（inline）
//   B. 真实缺 git 可执行程序（PATH 剔除，finally 恢复）→ 同树结果应与 A 等价
//   C. 专用 HOME/socket 的真 daemon 进程 IPC（status + 真连接，不退回 inline 冒充）
// 不：假 git、daemon 失败装绿、框架化。

import { execFileSync } from 'node:child_process'
import { mkdirSync, writeFileSync, existsSync, readdirSync, statSync, readFileSync } from 'node:fs'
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
const NETWORK_MODE = process.env.RECONCILE_NET_MODE ?? 'prefer-iroh'
const DAEMON_HOME = '/tmp/forge-qa-daemon-home'

function requireEnv(n: string): string {
  const v = process.env[n]
  if (!v) { console.error(`缺少 ${n}`); process.exit(2) }
  return v
}
function sh(cmd: string, args: string[]) {
  try {
    return { ok: true, status: 0, out: execFileSync(cmd, args, { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }) }
  } catch (e: any) {
    return { ok: false, status: e.status ?? -1, out: `${e.stdout ?? ''}${e.stderr ?? ''}` }
  }
}
const execClient = (s: string) => sh('docker', ['exec', CLIENT, 'sh', '-c', s])

const results: any[] = []
const failures: string[] = []
function record(name: string, ok: boolean, detail: string) {
  console.log(`${ok ? '✅' : '❌'} ${name}${ok ? '' : `: ${detail}`}`)
  results.push({ name, ok, detail })
  if (!ok) failures.push(name)
}
function info(name: string, detail: string) {
  console.log(`ℹ️ ${name}${detail ? `: ${detail}` : ''}`)
  results.push({ name: `[info] ${name}`, ok: true, detail })
}
function save(f: string, t: string) {
  mkdirSync(EVIDENCE, { recursive: true })
  writeFileSync(path.join(EVIDENCE, f), t)
}

function parseSync(out: string) {
  const m = out.match(/同步完成（([^）]+)）：(\d+) 个文件 · ([^ ·]+)/)
    ?? out.match(/✓ 同步 [^\n]*（([^ ]+) (\d+) 个文件，([^ ·]+)/)
  return m ? { mode: m[1], files: Number(m[2]), bytesHuman: m[3] } : null
}

function queryRunnerHttp(runnerId: string) {
  const probe = `
    const Database = require('better-sqlite3')
    const db = new Database(process.env.FORGE_DB_PATH, { readonly: true })
    const row = db.prepare('SELECT id, http_url FROM runners WHERE id = ?').get(${JSON.stringify(runnerId)})
    process.stdout.write(JSON.stringify(row ?? null))
  `
  const out = sh('docker', ['exec', MANAGER, 'node', '-e', probe])
  try { return JSON.parse(out.out || 'null') } catch { return null }
}

function forgeRun(label: string) {
  const r = execClient('cd /work && forge run -- --ticks 1')
  const jobId = (r.out.match(/job_[A-Za-z0-9_-]+/) || [])[0] ?? null
  const row: any = jobId
    ? queryJobRow(MANAGER, jobId, ['status', 'error', 'workspace_tag', 'sync_stats', 'runner_id'])
    : null
  const sync = parseSync(r.out)
  console.log(`   [${label}] exit=${r.status} job=${jobId} sync=${JSON.stringify(sync)} row=${JSON.stringify(row)}`)
  save(`entries-${label}.log`, r.out)
  return { ...r, jobId, row, sync }
}

function srcRootFor(run: any, created: any) {
  const wsBase = `${FORGE_TEST_ROOT}/runner/ws/${created.projectId}/${created.name}`
  const shards = existsSync(wsBase) ? readdirSync(wsBase).filter((d) => statSync(path.join(wsBase, d)).isDirectory()).sort() : []
  const tag = run.row?.workspace_tag ?? null
  const shard = tag && shards.includes(tag) ? tag : shards[0]
  return path.join(wsBase, shard, 'src')
}

/** 双 shard 同采：IPC sync-now 无 workspace_tag → project 名 shard；job 用 wst_。 */
function bothShardFacts(created: any) {
  const wsBase = `${FORGE_TEST_ROOT}/runner/ws/${created.projectId}/${created.name}`
  const shards = existsSync(wsBase) ? readdirSync(wsBase).filter((d) => statSync(path.join(wsBase, d)).isDirectory()).sort() : []
  const facts: Record<string, unknown> = { wsBase, shards }
  for (const s of shards) {
    const p = path.join(wsBase, s, 'src', 'payload.bin')
    const c = path.join(wsBase, s, 'src', 'src', 'input.txt')
    facts[s] = {
      payload: existsSync(p) ? readFileSync(p, 'utf8') : null,
      canary: existsSync(c) ? readFileSync(c, 'utf8') : null,
    }
  }
  return facts
}

function writeProj(rel: string, content: string) {
  const abs = `/work/${rel}`
  execClient(`mkdir -p "$(dirname '${abs}')"`)
  execClient(`printf '%s' '${content.replace(/'/g, `'\\''`)}' > '${abs}'`)
  // expected=644：显式 chmod 并立即验证（不改 expected、不忽略 mode）
  execClient(`chmod 644 '${abs}'`)
  const chk = execClient(`stat -c '%a %s' '${abs}' 2>/dev/null || stat -f '%Lp %z' '${abs}'`)
  if (!/^644\s/.test(chk.out.trim())) {
    record(`writeProj ${rel} 写后 mode 必须 644`, false, `stat=${chk.out.trim()}`)
  }
}

/** 同步前源端 lstat+bytes 存证 */
function lstatBeforeSync(label: string, rels: string[]) {
  const paths = rels.map((r) => `'${r}'`).join(' ')
  const st = execClient(`stat -c '%n %a %s' ${paths} 2>/dev/null || stat -f '%N %Lp %z' ${paths}`)
  const sha = execClient(`sha256sum ${paths} 2>/dev/null || shasum -a 256 ${paths}`)
  save(`${label}-pre-sync-lstat.txt`, `## lstat\n${st.out}\n## sha\n${sha.out}\n`)
}

// ── 准备：一套 project + 无 .git 夹具 ─────────────────────────────────────────
console.log('══ 入口矩阵最小切片：无.git / 缺 git 程序 / daemon IPC ══')
mkdirSync(EVIDENCE, { recursive: true })
const sr = selfRedCheck(path.join(EVIDENCE, '.selfred-tmp-ent'))
record('oracle 自红', sr.ok, JSON.stringify(sr.cases.filter((c: any) => !c.ok)))
if (!sr.ok) process.exit(3)

const created = await createLoopbackProject(resolveManagerBaseUrl(PROJECT), BOOTSTRAP_KEY, 'entries')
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

const PAYLOAD = 'entry-payload-A\n'
const CANARY = 'entry-canary-A\n'
writeProj('src/input.txt', CANARY)
writeProj('payload.bin', PAYLOAD)
execClient(`printf 'ignored.txt\\n' > /work/.gitignore`)
execClient(`chmod 644 /work/.gitignore`)
{
  const gi = execClient(`stat -c '%a %s' /work/.gitignore 2>/dev/null || stat -f '%Lp %z' /work/.gitignore`)
  record('entries .gitignore 写后 mode 必须 644', /^644\s/.test(gi.out.trim()), gi.out.trim())
}
lstatBeforeSync('entries-initial', ['/work/src/input.txt', '/work/payload.bin', '/work/.gitignore'])
const expected = {
  'src/input.txt': { type: 'file' as const, content: CANARY, mode: 0o644 },
  'payload.bin': { type: 'file' as const, content: PAYLOAD, mode: 0o644 },
  '.gitignore': { type: 'file' as const, content: 'ignored.txt\n', mode: 0o644 },
}

// 确认无 .git
const noGit = execClient('test ! -e /work/.git && echo NO_GIT || echo HAS_GIT')
record('A0 工程无 .git', noGit.out.includes('NO_GIT'), noGit.out.trim())

// ── A：有 git 程序、无仓库 → inline run ──────────────────────────────────────
const gitProbe = execClient('command -v git && git --version || echo NO_GIT')
record('A1 客户端有 git 程序（仍无仓库）', /git version/.test(gitProbe.out), gitProbe.out.trim())
lstatBeforeSync('A2', ['/work/src/input.txt', '/work/payload.bin', '/work/.gitignore'])
const ra = forgeRun('A-inline')
const srcA = srcRootFor(ra, created)
const recA = reconcileTree(srcA, expected, { ignoreGhostPrefixes: ['build', '.forge'] })
record('A2 inline 最终树', recA.ok, JSON.stringify(recA.mismatches))

// ── B：真 .git 工程 + 隐藏 git 程序（finally 恢复）────────────────────────────
console.log('\n══ B 真 .git 且缺 git 可执行程序 ══')
const gitInit = execClient(`
  set -e
  cd /work
  test -d .git || git init -q
  git config user.email qa@invalid
  git config user.name qa
  git add .gitignore payload.bin src/input.txt
  git commit -q -m entry-b
  echo HEAD=$(git rev-parse HEAD)
  test -d .git && echo HAS_GIT_REPO
  git log -1 --oneline
`)
record('B0 真 .git 仓库已建（至少一次 commit）',
  /HAS_GIT_REPO/.test(gitInit.out) && /HEAD=[0-9a-f]{7,}/.test(gitInit.out),
  gitInit.out.trim())

const hide = execClient(`
  if command -v git >/dev/null 2>&1; then
    GIT_BIN=$(command -v git)
    mv "$GIT_BIN" "$GIT_BIN.qa-hidden" && echo HID_OK "$GIT_BIN"
  else
    echo ALREADY_NO_GIT
  fi
`)
const hiddenPath = (hide.out.match(/HID_OK\s+(\S+)/) || [])[1] ?? ''
record('B1 已隐藏 git 程序', /HID_OK|ALREADY_NO_GIT/.test(hide.out), hide.out.trim())
const gitAfterHide = execClient('test -d /work/.git && echo HAS_GIT; command -v git || echo NO_GIT_PROGRAM')
record('B2 有仓库且命令行无 git 程序（目标分支激活）',
  gitAfterHide.out.includes('HAS_GIT') && gitAfterHide.out.includes('NO_GIT_PROGRAM'),
  gitAfterHide.out.trim())

try {
  writeProj('payload.bin', 'entry-payload-B\n')
  const expectedB = { ...expected, 'payload.bin': { type: 'file' as const, content: 'entry-payload-B\n', mode: 0o644 } }
  lstatBeforeSync('B3', ['/work/src/input.txt', '/work/payload.bin', '/work/.gitignore'])
  const rb = forgeRun('B-git-repo-no-program')
  const srcB = srcRootFor(rb, created)
  const recB = reconcileTree(srcB, expectedB, { ignoreGhostPrefixes: ['build', '.forge'] })
  record('B3 真 .git + 缺 git 程序时最终树正确', recB.ok, JSON.stringify(recB.mismatches))
} finally {
  const restore = execClient(`
    if [ -n "${hiddenPath}" ] && [ -f "${hiddenPath}.qa-hidden" ]; then
      mv "${hiddenPath}.qa-hidden" "${hiddenPath}" && echo RESTORED "${hiddenPath}"
    else
      echo NO_HIDDEN_MARKER
    fi
    command -v git && git --version || echo STILL_NO_GIT
  `)
  record('B4 finally 恢复 git 且 --version 可用',
    /RESTORED/.test(restore.out) && /git version/.test(restore.out), restore.out.trim())
}

// ── C：专用 FORGE_HOME + 真 daemon IPC + 经 daemon 同步 ───────────────────────
console.log('\n══ C FORGE_HOME daemon 真同步 ══')
// B 轮把 payload 改成了 B；C 的 expected 基准是 A，先恢复，避免串档 false red
writeProj('payload.bin', PAYLOAD)
const FORGE_HOME_DIR = `${DAEMON_HOME}/forge-home`
execClient(`rm -rf ${DAEMON_HOME} && mkdir -p ${FORGE_HOME_DIR}`)
execClient(`cp /work/.forge/config.toml ${FORGE_HOME_DIR}/config.toml 2>/dev/null || true`)
const dStart = execClient(`cd /work && FORGE_HOME=${FORGE_HOME_DIR} forge daemon start 2>&1; FORGE_HOME=${FORGE_HOME_DIR} forge daemon status 2>&1`)
save('entries-C-daemon-start.log', dStart.out)
record('C1 daemon start/status 有真实输出', dStart.out.trim().length > 0, dStart.out.trim().split('\n').slice(-3).join(' | '))
const dStatus = execClient(`cd /work && FORGE_HOME=${FORGE_HOME_DIR} forge daemon status 2>&1`)
record('C2 daemon status 运行中', /运行|running|watch|sock|daemon/i.test(dStatus.out), dStatus.out.trim())
const sockList = execClient(`ls -la ${FORGE_HOME_DIR}/ 2>&1`)
save('entries-C-home-list.txt', sockList.out)
record('C3 专用 FORGE_HOME 存在 daemon.sock', /daemon\.sock/.test(sockList.out), sockList.out.trim().slice(0, 200))

// 经 socket 真调 ensure-watch + sync-now（不回落 inline、不用 --no-daemon 冒充）
const sockPath = `${FORGE_HOME_DIR}/daemon.sock`
const ipc = execClient(`
  command -v perl >/dev/null && echo HAS_PERL || echo NO_PERL
  command -v python3 >/dev/null && echo HAS_PY || echo NO_PY
`)
save('entries-C-ipc-tools.txt', ipc.out)
const hasPerl = /HAS_PERL/.test(ipc.out)

if (hasPerl) {
  // 将 perl 客户端写进容器，避免 shell 引号地狱
  execClient(`cat > /tmp/ipc-send.pl <<'PL'
#!/usr/bin/perl
use strict;
use IO::Socket::UNIX;
use Socket qw(SOCK_STREAM);
my ($sock, $file) = @ARGV;
die "usage: ipc-send.pl sock file\\n" unless $sock && $file;
my $s = IO::Socket::UNIX->new(Type => SOCK_STREAM, Peer => $sock) or die "connect $sock: $!";
$s->autoflush(1);
open my $fh, '<', $file or die "open $file: $!";
local $/;
my $j = <$fh>;
close $fh;
$j =~ s/\\s+\\z//;
print $s $j, "\\n";
my $buf = '';
for (1..40) {
  my $n = sysread($s, my $chunk, 4096);
  last unless $n;
  $buf .= $chunk;
  last if $buf =~ /\\n/;
  select(undef, undef, undef, 0.05);
}
print length($buf) ? $buf : "(no-response)";
PL
perl -c /tmp/ipc-send.pl`)
  const perlIpc = (jsonFile: string) =>
    `FORGE_HOME=${FORGE_HOME_DIR} timeout 8 perl /tmp/ipc-send.pl '${sockPath}' '${jsonFile}' 2>&1 || echo IPC_FAIL`
  const writeJson = (name: string, obj: unknown) => {
    execClient(`printf '%s\\n' '${JSON.stringify(obj).replace(/'/g, `'\\''`)}' > /tmp/${name}`)
  }
  writeJson('ipc-status.json', { v: 1, cmd: 'status' })
  writeJson('ipc-watch.json', { v: 1, cmd: 'ensure-watch', path: '/work' })
  const py = execClient(perlIpc('/tmp/ipc-status.json'))
  save('entries-C-ipc-status.log', py.out)
  const watch = execClient(perlIpc('/tmp/ipc-watch.json'))
  save('entries-C-ipc-ensure-watch.log', watch.out)
  record('C4 经 daemon.sock 真 IPC：status + ensure-watch 有响应（perl AF_UNIX）',
    /"ok"|watching|error/i.test(py.out + watch.out) && !/IPC_FAIL/.test(py.out + watch.out),
    (py.out + ' | ' + watch.out).trim().slice(-300))

  const lastJobId = ra.jobId ?? null
  const lastRow: any = lastJobId
    ? queryJobRow(MANAGER, lastJobId, ['status', 'runner_id', 'workspace_tag'])
    : null
  const runnerId = lastRow?.runner_id ?? null
  const runnerRow = runnerId ? queryRunnerHttp(runnerId) : null
  const runnerUrl = runnerRow?.http_url ?? null
  save('entries-C-runner.json', JSON.stringify({ lastJobId, lastRow, runnerRow }, null, 2))

  writeJson('ipc-sync.json', {
    v: 1, cmd: 'sync-now', path: '/work',
    runnerId: runnerId ?? '', httpUrl: runnerUrl ?? '',
  })
  const syncNow = execClient(perlIpc('/tmp/ipc-sync.json'))
  save('entries-C-sync-now.log', syncNow.out)
  const syncOk = /"ok"\s*:\s*true/.test(syncNow.out)
  record('C5 经 daemon sync-now 响应 ok:true（IPC 驱动，非 CLI 自动路由）', syncOk, syncNow.out.trim().slice(-300))

  // C5b：sync-now 后双 shard 同采（IPC 无 workspace_tag → project 名 shard；job 用 wst_）
  const shardsAfter = bothShardFacts(created)
  save('entries-C5b-both-shards.json', JSON.stringify(shardsAfter, null, 2))
  const projShard = created.name
  const projPayload = (shardsAfter[projShard] as any)?.payload ?? null
  const wstPayload = (shardsAfter['wst_0c9a453fad61'] as any)?.payload ?? null
  record('C5b IPC sync-now 落 project 名 scope（payload=A）', projPayload === PAYLOAD,
    JSON.stringify({ projShard, projPayload, wstPayload, shards: shardsAfter.shards }))
  info('C5b 说明：IPC sync-now 无 workspaceTag，与 job wst_ 不同 scope；勿以 wst_ 字节否定 IPC 落盘',
    `wstPayload=${JSON.stringify(wstPayload)}`)

  writeProj('src/input.txt', 'entry-canary-C\n')
  const expectC = { ...expected, 'src/input.txt': { type: 'file' as const, content: 'entry-canary-C\n', mode: 0o644 } }
  lstatBeforeSync('C6', ['/work/src/input.txt', '/work/payload.bin', '/work/.gitignore'])
  // canary 写入后必须再 sync-now，否则 C6 对 project shard 必 false red
  const sync2 = execClient(perlIpc('/tmp/ipc-sync.json'))
  save('entries-C-sync-now-2.log', sync2.out)
  record('C6-pre 第二次 sync-now ok:true', /"ok"\s*:\s*true/.test(sync2.out), sync2.out.trim().slice(-300))
  // C6：daemon sync-now 落 project 名 shard（无 workspace_tag），不是 wst_
  const wsBaseC = `${FORGE_TEST_ROOT}/runner/ws/${created.projectId}/${created.name}`
  const projSrc = path.join(wsBaseC, created.name, 'src')
  const recDaemon = reconcileTree(projSrc, expectC, { ignoreGhostPrefixes: ['build', '.forge'] })
  record('C6 daemon sync-now 后、forgeRun 前 project 名 shard 树正确', recDaemon.ok, JSON.stringify(recDaemon.mismatches))
  // C7：构建可读同一源——若 job 用 wst_，须 forgeRun 把 wst_ 也对齐后用 canary 证消费
  void forgeRun('C-after-daemon-sync')
  const wstSrc = srcRootFor(ra, created)
  const outC = existsSync(path.join(wstSrc, 'build', 'out.txt'))
    ? readFileSync(path.join(wstSrc, 'build', 'out.txt'), 'utf8') : ''
  record('C7 canary 证明构建消费了源码（job wst_ 侧）', outC.includes('entry-canary-C'), outC.trim().slice(0, 120))
} else {
  record('C4 真 IPC 无 perl/python——记设施缺口', false, ipc.out.trim())
}

execClient(`FORGE_HOME=${FORGE_HOME_DIR} forge daemon stop 2>&1 || true`)

save('entries-results.json', JSON.stringify({ results, failures, project: created.name }, null, 2))
console.log(`\n通过 ${results.filter((r) => r.ok).length}/${results.length}`)
if (failures.length) {
  console.log('失败：\n  - ' + failures.join('\n  - '))
  process.exit(1)
}
process.exit(0)
