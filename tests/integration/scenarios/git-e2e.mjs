#!/usr/bin/env node
// `git/refs` + `git-bundle` + `git-base` 端到端验证——2026-08-19，三个端点在
// `9029089`（实现）+ `ec5b660`（订正 bundle refspec 文档）落地，reviewer 六点
// 复核干净。之前 `fake-client-verify.mjs` 里 `verifyGitRefOnDisk` 的 bare 仓库
// 路径标过"待确认"（那时端点还没实现），这次核对过 `GitRepoStore::dir_for`
// 之后确认原来按文档猜的 `{workspace_root}/repos/{project}.git` 是对的，已经
// 把那处注释改成"已确认"，不用再改代码本身。
//
// 核验方式延续本仓库一贯的判据：**基准必须是核验方自己已知、runner 不能
// 单方面决定的东西**。这里最硬的一条是"我自己在本地建的 git 仓库、自己
// commit 出来的 sha 和文件内容"——不是问 runner 的响应体拿回来的字段。
//
// 【两个协议细节，team-lead 交底过，写在这里避免下次又要现查】
//   - bundle 的 refspec 实测是 `HEAD:refs/bundle-tmp/tip`，不是文档最初写的
//     glob 式（`bundle.rs` 头部注释详细记录了这个偏离和验证过程）。构造 bundle
//     只需要 `git bundle create <file> HEAD`，client 侧文档同一个约定。
//   - checkout 后**没有** `git status --porcelain` 二次校验——#34（commit `6277b2e`）
//     已整个移除（worktree.rs 头部注释记录了完整推演：这道校验要么把用户合法未提交
//     编辑误判成冲突、要么等价于去掉，git checkout 成功返回本身已经是"没有静默覆盖"
//     的证明）。所以"以后"分支撞未跟踪文件时**不会** 409，普通 checkout 成功、未跟踪
//     文件原样保留（docs/runner/01「不 clean」）。
//
// 覆盖范围：
//   1. `git/refs` 首次访问（bare 仓库还不存在，应该被顺手 init 成空表）
//   2. `git-base` 在对象缺失时的 `409 NEED_OBJECTS`
//   3. `git-bundle` 推送成功 + 磁盘上 `refs/forge/{device_id}` 真的指向我自己
//      打包时的 HEAD（强核验，见 `verifyGitRefOnDisk`）
//   4. `git-base` 首次 align（staging + `git worktree move`）：`{ws}/src` 变成
//      真实可用的 git worktree、内容匹配目标 commit、`manifest.json` 被重建
//      （复用 `verifyKnownFilesOnDisk`，同一套强/弱核验）
//   5. `git-base` 增量 align（原地 `checkout --detach`）：内容/HEAD/manifest
//      都跟着新 commit 推进
//   6. `git-base` 撞未跟踪残留文件：**成功**（200，不 409）——未跟踪文件不是 git
//      管理的路径，checkout 不碰它、原样保留（#34 修订后的真实行为）
//
// 用法：跟其它 sync-*/reserve-* 脚本一样，跑在能访问 control 网络
// （manager，仅设备注册要用）+ data 网络（runner）且能读到
// RUNNER_WORKSPACE_ROOT 的环境里；另外这次需要容器里装了 `git` 命令
// （本地打包 bundle + 核验 worktree 状态都要用）。

import { execFileSync } from 'node:child_process'
import { readFileSync, writeFileSync, mkdtempSync, existsSync } from 'node:fs'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { req } from './fake-client-lib.mjs'
import { setupProjectAndWorkspace as registerDeviceAndWorkspaceShared } from './sync-scaffold-common.mjs'
import { verifyGitRefOnDisk, verifyKnownFilesOnDisk } from './fake-client-verify.mjs'

const RUNNER_DATA_URL = process.env.RUNNER_DATA_URL ?? 'http://runner-data:7979'
const MANAGER_BASE_URL = process.env.MANAGER_BASE_URL
const BOOTSTRAP_KEY = process.env.FORGE_BOOTSTRAP_KEY ?? 'forge-test-bootstrap-key'
const RUNNER_WORKSPACE_ROOT = process.env.RUNNER_WORKSPACE_ROOT

const failures = []
function record(name, result) {
  const label = result.ok ? '✅' : '❌'
  console.log(`${label} ${name}${result.ok ? '' : ': ' + (result.reason ?? JSON.stringify(result.mismatches ?? result))}`)
  if (!result.ok) failures.push({ name, result })
}

async function readJson(res) {
  const text = await res.text()
  return text.length ? JSON.parse(text) : null
}

function git(cwd, args) {
  return execFileSync('git', args, { cwd, encoding: 'utf-8' }).trim()
}

/** 本地建一个真实 git 仓库，两个提交——c1/c2 都是我自己知道的、独立于
 *  runner 的基准值，跟其它脚本"调用方自己持有的已知输入"是同一个原则。 */
function buildLocalRepoWithTwoCommits() {
  const dir = mkdtempSync(path.join(tmpdir(), 'grb-git-e2e-src-'))
  git(dir, ['init', '-q'])
  git(dir, ['config', 'user.email', 'qa@example.com'])
  git(dir, ['config', 'user.name', 'qa'])
  writeFileSync(path.join(dir, 'a.txt'), 'v1\n')
  git(dir, ['add', 'a.txt'])
  git(dir, ['commit', '-q', '-m', 'v1'])
  const c1 = git(dir, ['rev-parse', 'HEAD'])
  writeFileSync(path.join(dir, 'a.txt'), 'v2\n')
  writeFileSync(path.join(dir, 'b.txt'), 'new in v2\n')
  git(dir, ['add', '-A'])
  git(dir, ['commit', '-q', '-m', 'v2'])
  const c2 = git(dir, ['rev-parse', 'HEAD'])
  return { dir, c1, c2 }
}

async function main() {
  if (!MANAGER_BASE_URL || !RUNNER_WORKSPACE_ROOT) {
    console.error('缺少 MANAGER_BASE_URL 或 RUNNER_WORKSPACE_ROOT 环境变量')
    process.exit(64)
  }
  let project = `git-e2e-${Date.now()}`

  console.log(`[准备] 注册设备 + workspace-init（project=${project}）`)
  const ctx = await registerDeviceAndWorkspaceShared(MANAGER_BASE_URL, RUNNER_DATA_URL, BOOTSTRAP_KEY, project, 'git-e2e')
 project = ctx.project // M7：scaffold 建档名带唯一后缀，后续按名寻址一律用它

  console.log('\n[1] GET git/refs——bare 仓库应该还不存在，第一次访问被顺手 init 成空表')
  const refsRes1 = await req(RUNNER_DATA_URL, 'GET', `/v1/sync/${ctx.project}/git/refs`, { deviceToken: ctx.token })
  const refsBody1 = await readJson(refsRes1)
  record('git/refs 首次访问 200 且 refs 为空表', {
    ok: refsRes1.status === 200 && refsBody1 && Object.keys(refsBody1.refs).length === 0,
    reason: `status=${refsRes1.status} body=${JSON.stringify(refsBody1)}`,
  })

  console.log('\n[2] 本地建一个真实 git 仓库（两个提交，c1→c2）')
  const local = buildLocalRepoWithTwoCommits()
  console.log(`  c1=${local.c1}\n  c2=${local.c2}`)

  console.log('\n[3] git-base 打 c1——bare 仓库还没有任何对象，预期 409 NEED_OBJECTS')
  const needObjRes = await req(RUNNER_DATA_URL, 'POST', `/v1/sync/${ctx.project}/git-base`, {
    deviceToken: ctx.token, rulesHash: ctx.rulesHash, contentType: 'application/json',
    body: JSON.stringify({ baseCommit: local.c1 }),
  })
  const needObjBody = await readJson(needObjRes)
  record('git-base 在对象缺失时返回 409 NEED_OBJECTS', {
    ok: needObjRes.status === 409 && needObjBody?.code === 'NEED_OBJECTS',
    reason: `status=${needObjRes.status} body=${JSON.stringify(needObjBody)}`,
  })

  console.log('\n[4] 打包 bundle（HEAD 现在指向 c2，bundle 里同时含 c1/c2 的对象）并推送 git-bundle')
  const bundlePath = path.join(local.dir, 'out.bundle')
  git(local.dir, ['bundle', 'create', bundlePath, 'HEAD'])
  const bundleBytes = readFileSync(bundlePath)
  const bundleRes = await req(RUNNER_DATA_URL, 'POST', `/v1/sync/${ctx.project}/git-bundle`, {
    deviceToken: ctx.token, rulesHash: ctx.rulesHash, contentType: 'application/octet-stream', body: bundleBytes,
  })
  const bundleBody = await readJson(bundleRes)
  record('git-bundle 200 且 applied=true', {
    ok: bundleRes.status === 200 && bundleBody?.applied === true,
    reason: `status=${bundleRes.status} body=${JSON.stringify(bundleBody)}`,
  })
  if (bundleRes.status !== 200) { summarize(); return }
  // 【弱/自洽性】响应体自己说的 tip——只做记录，不作为下面强核验的基准。
  console.log(`  响应 tip=${bundleBody.tip}（弱核验：应该等于本地打包时的 HEAD c2，但下面第 [5] 步才是真正的核验）`)

  console.log('\n[5] 【核心】进程外核验：直接问 bare 仓库磁盘本身，refs/forge/{deviceId} 是否真的指向 c2——不信响应体')
  const refCheck = verifyGitRefOnDisk(RUNNER_WORKSPACE_ROOT, ctx.project, ctx.projectId, local.c2)
  record('verifyGitRefOnDisk：bare 仓库磁盘上的 ref 指向我自己打包时的 c2', refCheck)

  console.log('\n[6] GET git/refs 再问一次，应该能看到刚才这个 ref')
  const refsRes2 = await req(RUNNER_DATA_URL, 'GET', `/v1/sync/${ctx.project}/git/refs`, { deviceToken: ctx.token })
  const refsBody2 = await readJson(refsRes2)
  record(`git/refs 第二次访问能看到 refs/forge/${ctx.projectId} 指向 c2`, {
    ok: refsRes2.status === 200 && refsBody2?.refs?.[`refs/forge/${ctx.projectId}`] === local.c2,
    reason: `status=${refsRes2.status} body=${JSON.stringify(refsBody2)}`,
  })

  console.log('\n[7] git-base 打 c1（首次 align：staging + git worktree move 分支）')
  const base1Res = await req(RUNNER_DATA_URL, 'POST', `/v1/sync/${ctx.project}/git-base`, {
    deviceToken: ctx.token, rulesHash: ctx.rulesHash, contentType: 'application/json',
    body: JSON.stringify({ baseCommit: local.c1 }),
  })
  const base1Body = await readJson(base1Res)
  record('git-base 打 c1 成功（200）', { ok: base1Res.status === 200, reason: `status=${base1Res.status} body=${JSON.stringify(base1Body)}` })
  if (base1Res.status !== 200) { summarize(); return }
  const manifestVersionAfterBase1 = base1Body.manifestVersion

  const wsSrc = `${RUNNER_WORKSPACE_ROOT}/ws/${ctx.projectId}/${ctx.project}/${ctx.project}/src`
  console.log('\n[8] 核验 {ws}/src 是真实可用的 git worktree，且 HEAD 独立核对等于 c1')
  let head1 = ''
  let head1Err
  try { head1 = git(wsSrc, ['rev-parse', 'HEAD']) } catch (err) { head1Err = err.message }
  record('{ws}/src 的 git rev-parse HEAD 成功且等于 c1（强核验，不信响应体）', {
    ok: head1 === local.c1,
    reason: head1Err ?? `实际: ${head1}`,
  })

  console.log('[9] 内容层核验：磁盘上的 a.txt 应该是 c1 版本（复用 verifyKnownFilesOnDisk，同一套强/弱核验）')
  const known1 = verifyKnownFilesOnDisk(RUNNER_WORKSPACE_ROOT, ctx.projectId, ctx.project, [{ path: 'a.txt', content: 'v1\n' }])
  record('verifyKnownFilesOnDisk：checkout 后文件内容与 c1 已知内容一致，manifest.json 同步（重建后的 version=' + known1.manifestVersion + '）', known1)
  record('manifest.json 的 version 与 git-base 响应里的 manifestVersion 一致（跨字段自洽）', {
    ok: known1.manifestVersion === manifestVersionAfterBase1,
    reason: `manifest.json=${known1.manifestVersion} 响应=${manifestVersionAfterBase1}`,
  })

  console.log('\n[10] git-base 打 c2（增量 align：原地 checkout --detach 分支）')
  const base2Res = await req(RUNNER_DATA_URL, 'POST', `/v1/sync/${ctx.project}/git-base`, {
    deviceToken: ctx.token, rulesHash: ctx.rulesHash, contentType: 'application/json',
    body: JSON.stringify({ baseCommit: local.c2 }),
  })
  const base2Body = await readJson(base2Res)
  record('git-base 打 c2 成功（200）', { ok: base2Res.status === 200, reason: `status=${base2Res.status} body=${JSON.stringify(base2Body)}` })
  if (base2Res.status !== 200) { summarize(); return }
  record('manifestVersion 比 c1 那次继续往前推进（不是原地不动）', {
    ok: base2Body.manifestVersion > manifestVersionAfterBase1,
    reason: `c1 之后=${manifestVersionAfterBase1} c2 之后=${base2Body.manifestVersion}`,
  })

  let head2 = ''
  let head2Err
  try { head2 = git(wsSrc, ['rev-parse', 'HEAD']) } catch (err) { head2Err = err.message }
  record('{ws}/src 的 HEAD 独立核对更新为 c2', { ok: head2 === local.c2, reason: head2Err ?? `实际: ${head2}` })

  const known2 = verifyKnownFilesOnDisk(RUNNER_WORKSPACE_ROOT, ctx.projectId, ctx.project, [
    { path: 'a.txt', content: 'v2\n' },
    { path: 'b.txt', content: 'new in v2\n' },
  ])
  record('verifyKnownFilesOnDisk：c2 的更新内容（a.txt）和新增文件（b.txt）都落盘、manifest 同步', known2)

  console.log('\n[11] 未跟踪残留文件：手动在 {ws}/src 留一个未跟踪文件，再 git-base 回 c1（#34 之后，checkout 不碰未跟踪文件，应该成功而非 409）')
  const leftoverPath = `${wsSrc}/untracked-leftover.txt`
  writeFileSync(leftoverPath, 'this file is untracked and should survive the next git-base\n')
  const conflictRes = await req(RUNNER_DATA_URL, 'POST', `/v1/sync/${ctx.project}/git-base`, {
    deviceToken: ctx.token, rulesHash: ctx.rulesHash, contentType: 'application/json',
    body: JSON.stringify({ baseCommit: local.c1 }),
  })
  const conflictBody = await readJson(conflictRes)
  record('git-base 撞未跟踪残留文件时成功（200，不 409）——#34 移除 checkout-clean 二次校验后的真实行为', {
    ok: conflictRes.status === 200,
    reason: `status=${conflictRes.status} body=${JSON.stringify(conflictBody)}`,
  })
  // #34 之后，未跟踪文件不影响 checkout（git checkout 不碰未跟踪路径），align 成功、
  // manifest 正常重建、version 往前推进到 c1 对齐后的新版本。
  const conflictMeta = JSON.parse(readFileSync(`${RUNNER_WORKSPACE_ROOT}/ws/${ctx.projectId}/${ctx.project}/${ctx.project}/manifest.json`, 'utf-8'))
  record('git-base 撞未跟踪文件后 manifest.json 正常重建（version 推进，反映 c1 对齐后的磁盘真相）', {
    ok: conflictMeta.version === conflictBody.manifestVersion,
    reason: `manifest.json version=${conflictMeta.version} 但 git-base 响应 manifestVersion=${conflictBody.manifestVersion}，不一致`,
  })
  console.log(`  未跟踪文件仍在: ${existsSync(leftoverPath)}（docs/runner/01「不 clean」——未跟踪文件不受 checkout 影响，原样保留）`)

  summarize()
}

function summarize() {
  console.log('\n========== 汇总 ==========')
  console.log(`硬失败: ${failures.length}`)
  if (failures.length > 0) process.exit(1)
}

main().catch((err) => {
  console.error('\n❌ git 端到端验证失败:', err)
  process.exit(1)
})
