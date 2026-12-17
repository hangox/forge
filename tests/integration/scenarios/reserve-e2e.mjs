#!/usr/bin/env node
// `reserve` 端点第一次真实端到端验证——2026-08-18，端点刚在 `df2f7cb` 落地。
//
// 跟其它 sync-*-cases.mjs 的关键区别：那些脚本核验的是"runner 落盘的东西
// 是不是我上传的东西"，这个脚本核验的是"runner 的 reserve 是不是真的把
// 一份来自调用方自己已知输入（jobId/manifestVersion）的记录，从进程外能
// 读到的磁盘位置，原样落下来了"——对应 fake-client-verify.mjs 里
// verifyReservationOnDisk() 头部注释说的"这是它第一次真正验到东西"
// （之前 reserve 端点不存在，函数永远在 `if (!meta.reservation) return`
// 提前返回）。
//
// 核验基准的选择，按 team-lead 的要求：用**我自己请求里传的**
// jobId/manifestVersion，不是 reserve 响应体里返回的那份——响应体是
// runner 自己说的话，不能拿来验证runner 自己（这条是本会话反复强调的
// 判据："核验用的基准，必须是被核验方不能单方面决定的东西"）。
//   - jobId：我自己从 manager `POST /v1/builds` 的响应里读到的——manager
//     是独立进程，这条对 runner 来说是外部输入。
//   - manifestVersion：我自己在 upload changeset 之后推算出的版本号
//     （baseVersion+1），不是问 runner "你现在是第几版"问回来的。
//
// 用法（跟 sync-edge-cases.mjs 一样，在起了 env.sh up 的环回环境、且能同时
// 访问 control 网络（manager）和 data 网络（runner）的容器/脚本环境里跑）。
//
// 【额外依赖，跟纯 sync 场景不同】reserve 要跨组件核对 manager 账本
//（verifyReservationOnManager 用 `docker exec` 进 manager 容器读 DB），所以：
//   - 容器里要装 `docker` CLI + `git` 命令（node:22-slim 默认都没有）；
//   - 挂载 /var/run/docker.sock（docker exec 要）和 FORGE_TEST_ROOT（读 runner
//     落盘 + manager DB 文件）；
//   - 同时接 control + data 两个网络（manager 在 control、runner 在 data）。
//
// 标准跑法（宿主机上，node:22-slim 现装 docker-cli + git）：
//   docker run --rm \
//     --network "${COMPOSE_PROJECT_NAME}_data" \
//     --network "${COMPOSE_PROJECT_NAME}_control" \
//     -v "$PWD/scenarios:/scenarios" -w /scenarios \
//     -v "${FORGE_TEST_ROOT}:${FORGE_TEST_ROOT}" \
//     -v /var/run/docker.sock:/var/run/docker.sock \
//     -e MANAGER_BASE_URL=http://manager-control:7878 \
//     -e RUNNER_DATA_URL=http://runner-data:7979 \
//     -e RUNNER_WORKSPACE_ROOT="${FORGE_TEST_ROOT}/runner" \
//     -e FORGE_TEST_ROOT="${FORGE_TEST_ROOT}" \
//     -e FIXTURE_IMAGE_TAG=forge-test/fixture-executor:<runId> \
//     -e COMPOSE_PROJECT_NAME="${COMPOSE_PROJECT_NAME}" \
//     node:22-slim sh -c "apt-get update -qq && apt-get install -y -qq docker.io git >/dev/null 2>&1 && node reserve-e2e.mjs"

import { req, buildChangesetRequest } from './fake-client-lib.mjs'
import { setupProjectAndWorkspace as registerDeviceAndWorkspaceShared } from './sync-scaffold-common.mjs'
import { verifyReservationOnDisk, verifyReservationOnManager } from './fake-client-verify.mjs'
import { managerContainerNameFromTestRoot } from './manager-db.mjs'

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

async function main() {
  if (!MANAGER_BASE_URL || !RUNNER_WORKSPACE_ROOT || !FORGE_TEST_ROOT || !FIXTURE_IMAGE_TAG) {
    console.error('缺少 MANAGER_BASE_URL / RUNNER_WORKSPACE_ROOT / FORGE_TEST_ROOT / FIXTURE_IMAGE_TAG 环境变量')
    process.exit(64)
  }
  // project 不能带 "/"——同 sync-edge-cases.mjs 那条实测记录，reserve 端点
  // 的 URL 也是 `/v1/sync/{project}/reserve`，一样只捕获单段。
  let project = `reserve-e2e-${Date.now()}`

  console.log(`[准备] 注册设备 + workspace-init（project=${project}）`)
  const ctx = await registerDeviceAndWorkspaceShared(MANAGER_BASE_URL, RUNNER_DATA_URL, BOOTSTRAP_KEY, project, 'reserve-e2e')
 project = ctx.project // M7：scaffold 建档名带唯一后缀，后续按名寻址一律用它

  console.log('\n[1] 上传一点内容（reserve 不要求先有内容，但贴近真实流程：先同步再预留）')
  const upload = buildChangesetRequest(ctx.manifestVersion, [{ path: 'hello.txt', content: 'reserve e2e\n' }])
  const uploadRes = await req(RUNNER_DATA_URL, 'POST', `/v1/sync/${ctx.project}/changeset`, {
    deviceToken: ctx.token, rulesHash: ctx.rulesHash, contentType: upload.contentType, body: upload.body,
  })
  if (uploadRes.status !== 200) throw new Error(`changeset 上传失败: ${uploadRes.status} ${JSON.stringify(await readJson(uploadRes))}`)
  // 【强】这是我自己推算出来的版本号，不是问 runner 要回来的——upload 之前
  // manifestVersion 是 ctx.manifestVersion，成功一次 changeset 必然 +1。
  const knownManifestVersion = ctx.manifestVersion + 1
  console.log(`  上传成功，推算当前 manifestVersion=${knownManifestVersion}`)

  console.log('\n[2] 通过 manager 提交一个真实构建任务，拿到真实签发的 jobId/jobSecret')
  const buildRes = await req(MANAGER_BASE_URL, 'POST', '/v1/builds', {
    deviceToken: ctx.token,
    contentType: 'application/json',
    body: JSON.stringify({
      project,
      command: ['--ticks', '1', '--sleep-ms', '100'],
      artifacts: [],
      imageTag: FIXTURE_IMAGE_TAG,
      onConflict: 'queue',
      config: {
        mounts: [], dockerArgs: {}, env: {},
        sync: { exclude: ['.git'] },
        image: { source: 'registry', image: FIXTURE_IMAGE_TAG, tag: FIXTURE_IMAGE_TAG },
      },
    }),
  })
  const build = await readJson(buildRes)
  if (buildRes.status !== 200) throw new Error(`提交构建失败: ${buildRes.status} ${JSON.stringify(build)}`)
  if (build.status !== 'leased') throw new Error(`期望立即分配 leased（loopback 环境应该只有一台空闲真实 runner），实际: ${build.status} ${JSON.stringify(build)}`)
  // 【强】jobId 是 manager（独立进程）签发的，我自己从这个响应体里读到、
  // 之后原样传给 reserve 请求——不是从 runner 那边听回来的。
  const knownJobId = build.jobId
  console.log(`  jobId=${knownJobId}（不调用 /ready，真实 runner 不会去抢这个 job，留出时间做 reserve 验证）`)

  console.log('\n[3] 打 runner 的 reserve 端点（内部会去问 manager /v1/reservations/verify）')
  const reserveRes = await req(RUNNER_DATA_URL, 'POST', `/v1/sync/${ctx.project}/reserve`, {
    deviceToken: ctx.token,
    contentType: 'application/json',
    body: JSON.stringify({ jobId: knownJobId, jobSecret: build.jobSecret, manifestVersion: knownManifestVersion }),
  })
  const reserveBody = await readJson(reserveRes)
  record('reserve 请求本身成功（200）', { ok: reserveRes.status === 200, reason: reserveRes.status !== 200 ? `${reserveRes.status} ${JSON.stringify(reserveBody)}` : undefined })
  if (reserveRes.status !== 200) { summarize(); return }
  console.log(`  reserve 响应: ${JSON.stringify(reserveBody)}（reservationId 只做形状检查，不断言具体格式——协议只要求 minLength:1，是 runner 自己铸造的，见 sync.rs new_reservation_id() 注释）`)
  record('reserve 响应里的 reservationId 至少是非空字符串', {
    ok: typeof reserveBody.reservationId === 'string' && reserveBody.reservationId.length > 0,
    reason: `实际: ${JSON.stringify(reserveBody.reservationId)}`,
  })

  console.log('\n[4] 【核心】从进程外读 workspace.json，用我自己的已知输入核验（不是响应体自证）')
  const diskCheck = verifyReservationOnDisk(RUNNER_WORKSPACE_ROOT, ctx.projectId, ctx.project, knownJobId, knownManifestVersion)
  record('verifyReservationOnDisk：workspace.json 里的 reservation 段与已知输入一致', diskCheck)

  console.log('\n[5] 跨组件核对：manager 自己账本里的 reservation_id / reserved_version')
  if (MANAGER_CONTAINER_NAME) {
    const mgrCheck = verifyReservationOnManager(MANAGER_CONTAINER_NAME, knownJobId, knownManifestVersion, reserveBody.reservationId)
    record('verifyReservationOnManager：manager DB 里的记录与已知输入 + runner 声称的 reservationId 一致', mgrCheck)
  } else {
    console.log('  跳过（没有 MANAGER_CONTAINER_NAME/FORGE_TEST_ROOT，无法推出 manager 容器名）')
  }

  console.log('\n[6]（附带）同一 workspace 再 reserve 一次，应该被拒绝——ALREADY_RESERVED，不是 WORKSPACE_RESERVED')
  console.log('    两者主语不同：ALREADY_RESERVED 是 reserve 自己撞见已有预留；WORKSPACE_RESERVED 是 changeset/full 被现有预留挡住（sync.rs already_reserved() 注释）。')
  const reserveAgainRes = await req(RUNNER_DATA_URL, 'POST', `/v1/sync/${ctx.project}/reserve`, {
    deviceToken: ctx.token,
    contentType: 'application/json',
    body: JSON.stringify({ jobId: knownJobId, jobSecret: build.jobSecret, manifestVersion: knownManifestVersion }),
  })
  const reserveAgainBody = await readJson(reserveAgainRes)
  record('二次 reserve 被拒绝，code=ALREADY_RESERVED', {
    ok: reserveAgainRes.status !== 200 && reserveAgainBody?.code === 'ALREADY_RESERVED',
    reason: `status=${reserveAgainRes.status} body=${JSON.stringify(reserveAgainBody)}`,
  })

  summarize()
}

function summarize() {
  console.log('\n========== 汇总 ==========')
  console.log(`硬失败: ${failures.length}`)
  if (failures.length > 0) process.exit(1)
}

main().catch((err) => {
  console.error('\n❌ reserve 端到端验证失败:', err)
  process.exit(1)
})
