#!/usr/bin/env node
// `reserve` 的"同一个 workspace 连续复用"场景——2026-08-18。
//
// 起因：reviewer 查出 reserve 判断"是否已被预留"只看 `meta.reservation.
// is_some()`，不看过期，一个 workspace 被成功预留过一次就永远不能再被
// 预留。排期后来又变了一次：真正的设计主路径是**心跳对账清除**
// （runner 心跳时带上 manager 认定仍然存活的 reservationId 全量列表，不在
// 列表里的本地直接清掉，`52db246`），过期检查（`2a4700a`）只是叠加的兜底
// ——万一心跳对账因为某种原因没生效，还有这一道。两个机制现在都已落地，
// 这个脚本要分别验证它们，**不能混着测**（team-lead 原话，报告时也要
// 分别说清各自证明了什么）。
//
// 这个脚本存在的理由，跟 reserve-e2e.mjs 不是同一件事：reserve-e2e.mjs
// 每次都用全新 project 名，永远碰不到"复用"这条路径（"测试隔离得越好，
// 越测不到复用带来的问题"——team-lead 原话），而复用同一个 workspace 连续
// 跑多轮恰恰是这个系统的常态（增量同步的全部意义就是复用）。developer 的
// 单测里 4 条 reserve 测试各自从干净 workspace 起步，同样撞不到这条。
//
// ────────────────────────────────────────────────────────────────────
// 【变体 A：心跳对账（主路径）】
// ────────────────────────────────────────────────────────────────────
// round 1 的 job 走到真正 succeeded（调 /ready 让真实 runner 领活执行，
// 等终态）——这是刻意的：bug 的真实触发路径是"job 正常交付、但没有任何
// 东西释放 reservation"，不是进程崩溃，走完整流程测的是会真实发生的事，
// 不是人为凑出来的中间态。job 终态之后，manager 心跳响应的
// `activeReservations` 全量列表里不会再带上它（`activeReservationsFor`
// 按 `ACTIVE_JOB_STATUSES` 过滤，终态不在其中），runner 心跳循环
// （固定 10s，无手动触发接口）下一次对账时就会把 `meta.reservation` 清掉。
// **不改磁盘、不催化，纯粹轮询 workspace.json 直到 reservation 字段消失**
// （比死等固定秒数快也更精确，developer 给的参考窗口是"远小于 10 秒"，
// 这里给 20s 超时留安全边际），然后用一个全新 job 在同一个 workspace 上
// reserve——预期成功。这条测的是主路径本身，不牵涉过期判断（backdate 全程
// 不会用在这条上）。
//
// ────────────────────────────────────────────────────────────────────
// 【变体 B：过期检查（兜底），刻意隔离心跳的影响】
// ────────────────────────────────────────────────────────────────────
// 如果变体 B 复用变体 A 的 job（终态、心跳能清），根本测不出"过期检查
// 单独生效"——一旦心跳先一步把 reservation 清掉，reserve 成功到底是靠
// 心跳还是靠过期检查就说不清了。所以变体 B **用另一个全新 workspace**，
// 且**故意不让 job 到终态**（提交后只 reserve，不调 /ready）——`leased`
// 状态在 manager 的 `ACTIVE_JOB_STATUSES` 里，心跳会**永远**认为这个
// reservation 还活着、只会续期（`reconcile_reservations_refreshes_
// expires_at_for_id_still_in_active_list` 那条单测验证的就是这个行为），
// **不会**走到"不在列表里所以清除"那条分支。这样心跳客观上没有能力清掉
// 这个 reservation，如果这时候把磁盘上的 `expires_at_ms` 直接改到过去、
// 立刻（不等待，中间不留时间窗口给心跳趁虚而入）用**同一个 job 自己的
// jobId/jobSecret** 重新 reserve 还能成功，那只能是本地过期检查单独生效
// ——不是"跟心跳赛跑赢了"，是心跳在这个场景里根本帮不上忙。
// 用 job 自己的身份重试也是有意义的真实场景：模拟"client 已经预留过，但
// 在完成构建之前自己也失联/重启过一次，回来后重新申请同一份预留"。
//
// 断言（除了两个变体各自的核心结果）还包括：
//   - 每次成功之后，磁盘上的 reservation 段必须是**这次** reserve 请求
//     自己的 jobId/manifestVersion——防"reserve 返回 200 但状态是脏的"
//     这类比"完全不通"更隐蔽的 bug（team-lead 原话）。
//   - reservationId 前后不同——真的是一次新预留，不是复用/残留旧记录。
//
// 用法同 reserve-e2e.mjs，多需要 waitForTerminal 用到的 docker exec 权限
// （容器内跑的话记得挂 docker.sock + 装 docker-cli，见当次会话记录）。

import { readFileSync, writeFileSync, renameSync, existsSync } from 'node:fs'
import { req, buildChangesetRequest } from './fake-client-lib.mjs'
import { setupProjectAndWorkspace as registerDeviceAndWorkspaceShared } from './sync-scaffold-common.mjs'
import { verifyReservationOnDisk } from './fake-client-verify.mjs'
import { managerContainerNameFromTestRoot, queryJobRow } from './manager-db.mjs'

const RUNNER_DATA_URL = process.env.RUNNER_DATA_URL ?? 'http://runner-data:7979'
const MANAGER_BASE_URL = process.env.MANAGER_BASE_URL
const BOOTSTRAP_KEY = process.env.FORGE_BOOTSTRAP_KEY ?? 'forge-test-bootstrap-key'
const RUNNER_WORKSPACE_ROOT = process.env.RUNNER_WORKSPACE_ROOT
const FORGE_TEST_ROOT = process.env.FORGE_TEST_ROOT
const FIXTURE_IMAGE_TAG = process.env.FIXTURE_IMAGE_TAG
const MANAGER_CONTAINER_NAME = process.env.MANAGER_CONTAINER_NAME ?? (FORGE_TEST_ROOT && managerContainerNameFromTestRoot(FORGE_TEST_ROOT))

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

async function waitForTerminal(jobId, timeoutMs) {
  const startedAt = Date.now()
  while (Date.now() - startedAt < timeoutMs) {
    const row = queryJobRow(MANAGER_CONTAINER_NAME, jobId, ['status', 'error'])
    if (row && (row.status === 'succeeded' || row.status === 'failed' || row.status === 'canceled')) return row
    await new Promise((r) => setTimeout(r, 500))
  }
  throw new Error(`等待 job ${jobId} 到终态超时（${timeoutMs}ms）`)
}

/** 提交一个真实构建、拿真实 jobId/jobSecret——跟 reserve-e2e.mjs 同一套逻辑。 */
async function submitBuild(ctx, project) {
  const res = await req(MANAGER_BASE_URL, 'POST', '/v1/builds', {
    deviceToken: ctx.token,
    contentType: 'application/json',
    body: JSON.stringify({
      project,
      command: ['--ticks', '1', '--sleep-ms', '100'],
      // 【2026-08-18 踩过】空数组不是"不关心产物"，是"期望零产物"——
      // fixture-executor 真实会写 build/out.txt，跟期望的空集合不匹配，
      // manager 判定为 failed（"构建成功，但没有产物匹配 artifacts 模式"）。
      // 变体 A 需要 job 真的走到 succeeded（心跳对账要看到终态），照
      // e2e-fixture-build.mjs 的真实约定填。
      artifacts: ['build/out.txt'],
      imageTag: FIXTURE_IMAGE_TAG,
      onConflict: 'queue',
      config: {
        mounts: [], dockerArgs: {}, env: {},
        sync: { exclude: ['.git'] },
        image: { source: 'registry', image: FIXTURE_IMAGE_TAG, tag: FIXTURE_IMAGE_TAG },
      },
    }),
  })
  const body = await readJson(res)
  if (res.status !== 200) throw new Error(`提交构建失败: ${res.status} ${JSON.stringify(body)}`)
  if (body.status !== 'leased') throw new Error(`期望立即分配 leased，实际: ${body.status} ${JSON.stringify(body)}（如果这里卡住，多半是上一个 job 还没到终态、(device,project) 队列没清空）`)
  return body
}

/** 原始读一次 workspace.json 的 reservation 字段是否存在——变体 A 轮询用，
 *  不需要核验具体值，只关心"清没清"。 */
function readReservationRaw(runnerWorkspaceRoot, projectId, project) {
  // M7 刷新：shard 层（HTTP 数据面 tag 空 → shard=project），与 runner dir_for 一致
  const metaPath = `${runnerWorkspaceRoot}/ws/${projectId}/${project}/${project}/workspace.json`
  if (!existsSync(metaPath)) return undefined
  const meta = JSON.parse(readFileSync(metaPath, 'utf-8'))
  return meta.reservation
}

/** 轮询直到 reservation 字段消失（心跳对账清除生效）或超时——比死等固定
 *  秒数快也更精确，见文件头注释。 */
async function pollUntilReservationCleared(runnerWorkspaceRoot, projectId, project, timeoutMs) {
  const startedAt = Date.now()
  while (Date.now() - startedAt < timeoutMs) {
    if (!readReservationRaw(runnerWorkspaceRoot, projectId, project)) {
      return { cleared: true, elapsedMs: Date.now() - startedAt }
    }
    await new Promise((r) => setTimeout(r, 500))
  }
  return { cleared: false, elapsedMs: Date.now() - startedAt }
}

/** 【白盒】直接改写磁盘上的 workspace.json，把 reservation.expires_at_ms 拨到过去，
 *  模拟"TTL 已经真的过完了"——理由见文件头长注释，不是绕过协议，是绕过等待。 */
function backdateReservationExpiry(runnerWorkspaceRoot, projectId, project) {
  const metaPath = `${runnerWorkspaceRoot}/ws/${projectId}/${project}/${project}/workspace.json`
  if (!existsSync(metaPath)) throw new Error(`workspace.json 不存在，没法伪造过期: ${metaPath}`)
  const meta = JSON.parse(readFileSync(metaPath, 'utf-8'))
  if (!meta.reservation) throw new Error('workspace.json 里没有 reservation 字段，前置的 reserve 是不是没成功？')
  const before = meta.reservation.expires_at_ms
  meta.reservation.expires_at_ms = Date.now() - 1000
  // 跟 runner 自己的写法保持同一惯例：临时文件 + rename，不是为了并发安全
  // （这一刻没有并发写者），是不想在这份"我方专用"的落盘文件里留下一种
  // 跟真实实现不一样的写入方式。
  const tmpPath = `${metaPath}.qa-backdate.tmp`
  writeFileSync(tmpPath, JSON.stringify(meta))
  renameSync(tmpPath, metaPath)
  console.log(`  已把 workspace.json 的 reservation.expires_at_ms 从 ${before}（未来）改成 ${meta.reservation.expires_at_ms}（过去）`)
}

async function runVariantA() {
  let project = `reserve-reuse-heartbeat-${Date.now()}`
  console.log(`\n══════ 变体 A：心跳对账（主路径） project=${project} ══════`)
  console.log('[准备] 注册设备 + workspace-init')
  const ctx = await registerDeviceAndWorkspaceShared(MANAGER_BASE_URL, RUNNER_DATA_URL, BOOTSTRAP_KEY, project, 'reserve-reuse-a')
 project = ctx.project // M7：scaffold 建档名带唯一后缀，后续按名寻址一律用它

  console.log('[round 1] 上传内容')
  const upload1 = buildChangesetRequest(ctx.manifestVersion, [{ path: 'r1.txt', content: 'round1\n' }])
  const upload1Res = await req(RUNNER_DATA_URL, 'POST', `/v1/sync/${project}/changeset`, {
    deviceToken: ctx.token, rulesHash: ctx.rulesHash, contentType: upload1.contentType, body: upload1.body,
  })
  if (upload1Res.status !== 200) throw new Error(`round1 changeset 上传失败: ${upload1Res.status} ${JSON.stringify(await readJson(upload1Res))}`)
  const round1ManifestVersion = ctx.manifestVersion + 1

  console.log('[round 1] 提交构建')
  const build1 = await submitBuild(ctx, project)
  console.log(`  jobId=${build1.jobId}`)

  console.log('[round 1] reserve（这个 workspace 第一次被预留，应该无条件成功）')
  const reserve1Res = await req(RUNNER_DATA_URL, 'POST', `/v1/sync/${project}/reserve`, {
    deviceToken: ctx.token,
    contentType: 'application/json',
    body: JSON.stringify({ jobId: build1.jobId, jobSecret: build1.jobSecret, manifestVersion: round1ManifestVersion }),
  })
  const reserve1Body = await readJson(reserve1Res)
  record('[变体A] round1 reserve 成功（200）', { ok: reserve1Res.status === 200, reason: reserve1Res.status !== 200 ? `${reserve1Res.status} ${JSON.stringify(reserve1Body)}` : undefined })
  if (reserve1Res.status !== 200) return

  console.log('[round 1] /ready 唤醒真实 runner 领活，等到终态（succeeded）')
  const readyRes = await req(MANAGER_BASE_URL, 'POST', `/v1/builds/${build1.jobId}/ready`, {
    deviceToken: ctx.token,
    contentType: 'application/json',
    body: JSON.stringify({
      manifestVersion: round1ManifestVersion,
      reservationId: reserve1Body.reservationId,
      syncedCommit: 'reuseA0001',
      syncStats: { mode: 'incremental', bytes: 7, files: 1 },
    }),
  })
  const readyBody = await readJson(readyRes)
  if (readyRes.status !== 200 || readyBody.status !== 'queued') throw new Error(`round1 ready 失败: ${readyRes.status} ${JSON.stringify(readyBody)}`)
  const finalRow1 = await waitForTerminal(build1.jobId, 30_000)
  record('[变体A] round1 job 到达 succeeded', { ok: finalRow1.status === 'succeeded', reason: `实际: ${finalRow1.status}（error=${finalRow1.error}）` })
  if (finalRow1.status !== 'succeeded') return

  console.log('[等待心跳对账] 轮询 workspace.json，等 reservation 字段被心跳循环清除（不改磁盘，不催化，纯等待真实机制生效，超时 20s）')
  const pollResult = await pollUntilReservationCleared(RUNNER_WORKSPACE_ROOT, ctx.projectId, project, 20_000)
  record(`[变体A] 心跳对账在 ${pollResult.elapsedMs}ms 内清除了 round1 的 reservation（心跳周期 10s，这个数字应该在这个量级，不是秒级以内——秒级以内清除说明另有一条更快的释放路径，值得单独报告）`, {
    ok: pollResult.cleared,
    reason: pollResult.cleared ? undefined : `等了 ${pollResult.elapsedMs}ms 仍未清除——如果这里失败，就是 team-lead 描述的"心跳对账主路径"还没生效`,
  })
  if (!pollResult.cleared) return

  console.log('[round 2] 上传内容 + 提交全新构建')
  const upload2 = buildChangesetRequest(round1ManifestVersion, [{ path: 'r2.txt', content: 'round2\n' }])
  const upload2Res = await req(RUNNER_DATA_URL, 'POST', `/v1/sync/${project}/changeset`, {
    deviceToken: ctx.token, rulesHash: ctx.rulesHash, contentType: upload2.contentType, body: upload2.body,
  })
  if (upload2Res.status !== 200) throw new Error(`round2 changeset 上传失败: ${upload2Res.status} ${JSON.stringify(await readJson(upload2Res))}`)
  const round2ManifestVersion = round1ManifestVersion + 1
  const build2 = await submitBuild(ctx, project)
  console.log(`  jobId=${build2.jobId}（跟 round1 的 ${build1.jobId} 不同——模拟"后来者"，不是复用同一个 job）`)
  record('[变体A] round2 是全新 jobId（不是 round1 残留）', { ok: build2.jobId !== build1.jobId, reason: `两者相同: ${build2.jobId}` })

  console.log('\n[round 2·变体A核心] 心跳已经清除了 round1 的 reservation，同一个 workspace 上重新 reserve——预期成功')
  const reserve2Res = await req(RUNNER_DATA_URL, 'POST', `/v1/sync/${project}/reserve`, {
    deviceToken: ctx.token,
    contentType: 'application/json',
    body: JSON.stringify({ jobId: build2.jobId, jobSecret: build2.jobSecret, manifestVersion: round2ManifestVersion }),
  })
  const reserve2Body = await readJson(reserve2Res)
  record('[变体A] 心跳对账清除之后，round2 reserve 成功（主路径生效）', {
    ok: reserve2Res.status === 200,
    reason: reserve2Res.status !== 200 ? `status=${reserve2Res.status} body=${JSON.stringify(reserve2Body)}` : undefined,
  })
  if (reserve2Res.status !== 200) return

  const disk2Check = verifyReservationOnDisk(RUNNER_WORKSPACE_ROOT, ctx.projectId, project, build2.jobId, round2ManifestVersion)
  record('[变体A] 磁盘上的 reservation 是 round2 自己的 jobId/manifestVersion（不是脏状态）', disk2Check)
  record('[变体A] round2 的 reservationId 与 round1 不同（真的是新预留）', {
    ok: reserve2Body.reservationId !== reserve1Body.reservationId,
    reason: `两者相同: ${reserve2Body.reservationId}`,
  })
}

async function runVariantB() {
  let project = `reserve-reuse-ttl-${Date.now()}`
  console.log(`\n══════ 变体 B：过期检查（兜底，刻意隔离心跳影响） project=${project} ══════`)
  console.log('[准备] 注册设备 + workspace-init')
  const ctx = await registerDeviceAndWorkspaceShared(MANAGER_BASE_URL, RUNNER_DATA_URL, BOOTSTRAP_KEY, project, 'reserve-reuse-b')
 project = ctx.project // M7：scaffold 建档名带唯一后缀，后续按名寻址一律用它

  console.log('[准备] 上传内容 + 提交构建（这个 job 全程不会调 /ready，故意留在 leased——manager 的 ACTIVE_JOB_STATUSES 包含 leased，心跳会永远续期而不是清除这个 reservation，见文件头长注释）')
  const upload = buildChangesetRequest(ctx.manifestVersion, [{ path: 'stuck.txt', content: 'never finishes\n' }])
  const uploadRes = await req(RUNNER_DATA_URL, 'POST', `/v1/sync/${project}/changeset`, {
    deviceToken: ctx.token, rulesHash: ctx.rulesHash, contentType: upload.contentType, body: upload.body,
  })
  if (uploadRes.status !== 200) throw new Error(`changeset 上传失败: ${uploadRes.status} ${JSON.stringify(await readJson(uploadRes))}`)
  const manifestVersion = ctx.manifestVersion + 1
  const build = await submitBuild(ctx, project)
  console.log(`  jobId=${build.jobId}`)

  console.log('[首次 reserve] 这个 workspace 第一次被预留，应该无条件成功')
  const reserve1Res = await req(RUNNER_DATA_URL, 'POST', `/v1/sync/${project}/reserve`, {
    deviceToken: ctx.token,
    contentType: 'application/json',
    body: JSON.stringify({ jobId: build.jobId, jobSecret: build.jobSecret, manifestVersion }),
  })
  const reserve1Body = await readJson(reserve1Res)
  record('[变体B] 首次 reserve 成功（200）', { ok: reserve1Res.status === 200, reason: reserve1Res.status !== 200 ? `${reserve1Res.status} ${JSON.stringify(reserve1Body)}` : undefined })
  if (reserve1Res.status !== 200) return

  console.log('\n[白盒过期模拟] 立刻改写磁盘上的 expires_at_ms 到过去——中间不留时间窗口给心跳，且这个 job 永远不会终态，心跳本身也没有能力清除它（只会续期），所以下面重试成功与否只取决于本地过期检查')
  backdateReservationExpiry(RUNNER_WORKSPACE_ROOT, ctx.projectId, project)

  console.log('\n[核心] 立刻用同一个 job 自己的身份重新 reserve（模拟 client 失联重连后重新申领同一份预留）——预期成功')
  const reserve2Res = await req(RUNNER_DATA_URL, 'POST', `/v1/sync/${project}/reserve`, {
    deviceToken: ctx.token,
    contentType: 'application/json',
    body: JSON.stringify({ jobId: build.jobId, jobSecret: build.jobSecret, manifestVersion }),
  })
  const reserve2Body = await readJson(reserve2Res)
  record('[变体B] 过期检查单独生效：backdate 之后重新 reserve 成功（心跳在这个场景里帮不上忙，只能是本地过期检查起的作用）', {
    ok: reserve2Res.status === 200,
    reason: reserve2Res.status !== 200 ? `status=${reserve2Res.status} body=${JSON.stringify(reserve2Body)}——如果 code 是 ALREADY_RESERVED，说明过期检查这道兜底没有生效` : undefined,
  })
  if (reserve2Res.status !== 200) return

  const disk2Check = verifyReservationOnDisk(RUNNER_WORKSPACE_ROOT, ctx.projectId, project, build.jobId, manifestVersion)
  record('[变体B] 磁盘上的 reservation 是这次 reserve 自己的 jobId/manifestVersion（不是脏状态）', disk2Check)
  record('[变体B] 新 reservationId 与旧的不同（真的是新预留，不是复用旧记录）', {
    ok: reserve2Body.reservationId !== reserve1Body.reservationId,
    reason: `两者相同: ${reserve2Body.reservationId}`,
  })
}

async function main() {
  if (!MANAGER_BASE_URL || !RUNNER_WORKSPACE_ROOT || !FORGE_TEST_ROOT || !FIXTURE_IMAGE_TAG || !MANAGER_CONTAINER_NAME) {
    console.error('缺少 MANAGER_BASE_URL / RUNNER_WORKSPACE_ROOT / FORGE_TEST_ROOT / FIXTURE_IMAGE_TAG / (MANAGER_CONTAINER_NAME 或能推出它的 FORGE_TEST_ROOT) 环境变量')
    process.exit(64)
  }
  await runVariantA()
  await runVariantB()
  summarize()
}

function summarize() {
  console.log('\n========== 汇总 ==========')
  console.log(`硬失败: ${failures.length}`)
  if (failures.length > 0) process.exit(1)
}

main().catch((err) => {
  console.error('\n❌ reserve 复用场景验证失败:', err)
  process.exit(1)
})
