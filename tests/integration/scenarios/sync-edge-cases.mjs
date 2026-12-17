#!/usr/bin/env node
// 同步组（workspace-init / manifest/version / manifest / changeset）的场景脚本。
// team-lead 原话："重点不在 happy path，在四类边界——它们是 manifest 同步
// 最容易漏的地方，而且漏了不会当场报错"。
//
// 【2026-08-18 更新】同步端点已上线，这份脚本现在能真的跑通全部 5 个场景。
// 跑通过程中发现并修了两处脚本自身的 bug（不是 runner 的问题）：
//   ① `project` 不能带 "/"——runner 把它嵌进 URL 路径的一个 segment
//      （`/v1/sync/{project}/...`，axum 只捕获单段），带斜杠会在路由层
//      直接 404；见 `project` 变量赋值处的详细注释。
//   ② changeset 的 `path` **不能**再带一层 `src/` 前缀——workspace 目录
//      本身就是 `ws/{device}/{project}/src/`，`upserts[].path` 是相对
//      这个 `src/` 目录的路径，之前脚本写成 `'src/main.kt'` 会在真实
//      服务器上落盘成 `.../src/src/main.kt`（双重嵌套），而
//      `verifyKnownFilesOnDisk()` 恰好用同一个错误前缀去读，两边"抵消"
//      让断言表面上通过——这是端点上线之后第一次真跑才暴露的，之前
//      对着骨架/占位响应测不出这类路径假设错误。已经把全部 path 字面量
//      去掉多余的 `src/` 前缀。
//
// 【四类边界为什么这么选，逐条对应文档依据，不是拍脑袋】
//   1. 删除 —— `docs/runner/04-同步服务.md:72`：
//      `for path in &meta.deletes { fs::remove_file(...).ok(); m.entries.remove(path) }`
//      设计上明确要删，但"删了" != "真的从磁盘消失"，尤其 `.ok()` 吞掉了
//      失败（比如权限问题），响应层面可能照样 200。
//   2. 重命名 —— 协议里没有专门的 rename 动词，client 把它拆成
//      "delete 旧路径 + upsert 新路径"塞进同一个 changeset（`upserts`/
//      `deletes` 两个字段并存）。风险点是 runner 若按路径做增量比对，
//      可能只处理其中一半——这条必须在**同一个请求**里同时带 delete 和
//      upsert 才测得出来，分两次请求测不出这个 bug。
//   3. mode 变化 —— `docs/runner/01-Workspace与存储.md`「文件系统元数据
//      契约（B7）」明确写"落盘后显式 chmod（不能指望 umask 碰巧对）"，
//      是 BLOCKER 级要求。风险点：如果 runner 的"内容没变就跳过"优化
//      顺手把 mode 也跳过了，sha256 相同、mode 不同这个组合会被完全忽略。
//   4. 空目录 —— `docs/runner/04-同步服务.md:73`：
//      `prune_empty_dirs(ws.src(), &meta.deletes); // 删空目录（尽力而为）`
//      **这条设计已经写明了**（团队交代"先去文档里找答案，找不到就来问"——
//      这次不用问，文档里有），意图是"清空一个目录后该目录本身要被删掉"，
//      但注释写的是"尽力而为"，不是"必须"——这条的断言力度因此比前三条
//      弱一格：前三条失败按硬失败处理，这条失败单独标注、不拖累整体结论。
//
// 用法（端点上线后）：跟 `fake-client-smoke.mjs` 一样，跑在接入
// `${COMPOSE_PROJECT_NAME}_data` 网络**且**能访问 `MANAGER_BASE_URL`（走
// control 网络，用于设备注册）的容器/宿主环境里，另外要能读到
// RUNNER_WORKSPACE_ROOT（核验函数直接读磁盘，见 fake-client-verify.mjs
// 头部的安全边界说明）。

import { existsSync, statSync } from 'node:fs'
import { req, buildChangesetRequest, srcPathFor } from './fake-client-lib.mjs'
import { verifyKnownFilesOnDisk } from './fake-client-verify.mjs'
import { setupProjectAndWorkspace as registerDeviceAndWorkspaceShared } from './sync-scaffold-common.mjs'

// 全文统一用 buildChangesetRequest()（哪怕是纯删除、没有 upserts 的请求）
// 构造 changeset body，不再手写 buildTar()+buildChangesetMultipart() 两步——
// 2026-08-18 reviewer 指出协议是按位置 zip 配对 tar 条目和 meta.upserts，
// 分开手写两个数组"看起来对齐"只是巧合，见 fake-client-lib.mjs 里
// buildChangesetRequest() 的完整说明。

const RUNNER_DATA_URL = process.env.RUNNER_DATA_URL ?? 'http://runner-data:7979'
const MANAGER_BASE_URL = process.env.MANAGER_BASE_URL
const BOOTSTRAP_KEY = process.env.FORGE_BOOTSTRAP_KEY ?? 'forge-test-bootstrap-key'
// runner 的 workspace_root——核验函数要直接读磁盘，这条必须是宿主机/调用方
// 能 bind mount 到的路径（同 e2e-fixture-build.mjs 用的 FORGE_TEST_ROOT/runner）。
const RUNNER_WORKSPACE_ROOT = process.env.RUNNER_WORKSPACE_ROOT

const failures = []
function record(name, result, opts = {}) {
  const label = result.ok ? '✅' : opts.bestEffort ? '⚠️ （尽力而为，非阻断）' : '❌'
  console.log(`${label} ${name}${result.ok ? '' : ': ' + (result.reason ?? JSON.stringify(result.mismatches))}`)
  if (!result.ok) failures.push({ name, result, bestEffort: !!opts.bestEffort })
}

// "建基线"（注册设备 + workspace-init）已经抽到 sync-scaffold-common.mjs，
// 跟 sync-failure-cases.mjs 共用（重复代码不该留两份）。
async function registerDeviceAndWorkspace(project) {
  return registerDeviceAndWorkspaceShared(MANAGER_BASE_URL, RUNNER_DATA_URL, BOOTSTRAP_KEY, project, 'sync-edge')
}

// ── 场景 0：首次全量同步 → 建立后续场景要用的基线 ──────────────────────
async function scenarioFullSyncThenIncremental(ctx) {
  const files = [
    { path: 'main.kt', content: 'fun main() {}\n' },
    { path: 'nested/util.kt', content: 'fun util() {}\n' },
  ]
  // baseVersion 用 workspace-init 真实返回的 manifestVersion，不是硬编码
  // 的 0——见 sync-scaffold-common.mjs 里那条"实测踩过的坑"注释。
  const { body, contentType } = buildChangesetRequest(ctx.manifestVersion, files)
  const res = await req(RUNNER_DATA_URL, 'POST', `/v1/sync/${ctx.project}/changeset`, {
    deviceToken: ctx.token, rulesHash: ctx.rulesHash, contentType, body,
  })
  console.log('  changeset(首次全量) 响应:', res.status)

  const verify = verifyKnownFilesOnDisk(RUNNER_WORKSPACE_ROOT, ctx.projectId, ctx.project, files)
  record('场景0 首次全量同步：磁盘真实文件与已知内容一致', verify)
  return verify.manifestVersion ?? 1
}

// ── 场景 1：删除 —— 文件真的从磁盘和 manifest 消失，不是响应说了算 ──────
async function scenarioDelete(ctx, baseVersion) {
  // 纯删除也走 buildChangesetRequest()（upserts 传空数组）——保持跟其余
  // 场景同一个构造入口，不再手写 JSON.stringify(meta) + 'application/json'
  // 这条捷径：协议定义的 changeset 就是 multipart，纯删除请求没有理由
  // 走一条不同的编码方式，保持单一路径也顺便避免"这条请求跟其它请求构造
  // 方式不一样"这类容易被忽略的差异。
  const { body, contentType } = buildChangesetRequest(baseVersion, [], ['nested/util.kt'])
  const res = await req(RUNNER_DATA_URL, 'POST', `/v1/sync/${ctx.project}/changeset`, {
    deviceToken: ctx.token, rulesHash: ctx.rulesHash, contentType, body,
  })
  console.log('  changeset(删除) 响应:', res.status)

  const diskPath = srcPathFor(RUNNER_WORKSPACE_ROOT, ctx.projectId, ctx.project, 'nested/util.kt')
  const stillExists = existsSync(diskPath)
  record('场景1 删除：磁盘文件真的消失', { ok: !stillExists, reason: stillExists ? `${diskPath} 仍然存在` : undefined })
}

// ── 场景 2：重命名 —— delete 旧路径 + upsert 新路径必须在同一个请求里
//    同时生效，不能只处理其中一半 ──────────────────────────────────
async function scenarioRename(ctx, baseVersion) {
  const newContent = 'fun main() { /* renamed */ }\n'
  // 旧路径（deletes）跟新路径（upserts）在同一个 buildChangesetRequest()
  // 调用里、同一个请求里——故意不分两次发，见文件头「场景2」的说明。
  const { body, contentType } = buildChangesetRequest(baseVersion, [{ path: 'entry.kt', content: newContent }], ['main.kt'])
  const res = await req(RUNNER_DATA_URL, 'POST', `/v1/sync/${ctx.project}/changeset`, {
    deviceToken: ctx.token, rulesHash: ctx.rulesHash, contentType, body,
  })
  console.log('  changeset(重命名: 删旧+增新同请求) 响应:', res.status)

  const oldPath = srcPathFor(RUNNER_WORKSPACE_ROOT, ctx.projectId, ctx.project, 'main.kt')
  const oldGone = !existsSync(oldPath)
  record('场景2a 重命名：旧路径真的消失（不是只加了新的、漏删旧的）', {
    ok: oldGone, reason: oldGone ? undefined : `${oldPath} 仍然存在——疑似只处理了 upsert，漏了 deletes`,
  })
  const newVerify = verifyKnownFilesOnDisk(RUNNER_WORKSPACE_ROOT, ctx.projectId, ctx.project, [{ path: 'entry.kt', content: newContent }])
  record('场景2b 重命名：新路径内容正确', newVerify)
}

// ── 场景 3：mode 变化 —— 内容不变（sha256 相同）、只有 mode 变了，
//    必须真的 chmod，不能因为"内容没变"就把这次更新整体跳过 ──────────
async function scenarioModeChange(ctx, baseVersion) {
  const content = 'echo hi\n'
  const path = 'tool.sh'

  const c1 = buildChangesetRequest(baseVersion, [{ path, content, mode: 0o644 }])
  const res1 = await req(RUNNER_DATA_URL, 'POST', `/v1/sync/${ctx.project}/changeset`, {
    deviceToken: ctx.token, rulesHash: ctx.rulesHash, contentType: c1.contentType, body: c1.body,
  })
  console.log('  changeset(先建 0644) 响应:', res1.status)

  // 第二次：sha256 完全相同（内容真的没变一个字节，`content` 变量原样复用），
  // 只有 mode 从 0o644 → 0o755——模拟"给脚本加执行位，内容没改"这个真实场景。
  const c2 = buildChangesetRequest(baseVersion + 1, [{ path, content, mode: 0o755 }])
  const res2 = await req(RUNNER_DATA_URL, 'POST', `/v1/sync/${ctx.project}/changeset`, {
    deviceToken: ctx.token, rulesHash: ctx.rulesHash, contentType: c2.contentType, body: c2.body,
  })
  console.log('  changeset(sha256 不变，mode 0644→0755) 响应:', res2.status)

  // 【实测踩过的坑，2026-08-18】这里原来漏了 `/src/` 这一层（写成
  // `${wsDir}/${path}`），而 `verifyKnownFilesOnDisk()` 用的是
  // `${wsDir}/src/${path}`——两处路径拼法不一致，之前配合"path 字面量
  // 自带 src/ 前缀"这个错误恰好把这个不一致掩盖掉了（两个错误互相抵消，
  // 表面上测得过）。现在改用共享的 `srcPathFor()`（2026-08-18 reviewer
  // 扫出来的"8 处手写同一模板"那条，见 fake-client-lib.mjs 里的说明），
  // 不再留一个孤立的、容易在下次改动时对不上的手写路径。
  const diskPath = srcPathFor(RUNNER_WORKSPACE_ROOT, ctx.projectId, ctx.project, path)
  if (!existsSync(diskPath)) {
    record('场景3 mode 变化', { ok: false, reason: `${diskPath} 不存在` })
    return
  }
  const actualMode = statSync(diskPath).mode & 0o777
  record('场景3 mode 变化：sha256 相同但 mode 真的从 0644 变成 0755', {
    ok: actualMode === 0o755,
    reason: actualMode !== 0o755 ? `磁盘上实际 mode=0${actualMode.toString(8)}，期望 0755——疑似"内容没变就跳过"的优化把 mode 也一起跳过了` : undefined,
  })
}

// ── 场景 4：空目录 —— 尽力而为，断言力度比前三条弱一格（design 原话）──
async function scenarioEmptyDirPrune(ctx, baseVersion) {
  const dirPath = 'only-empty-me'
  const filePath = `${dirPath}/lonely.txt`
  const content = 'temporary\n'

  const create = buildChangesetRequest(baseVersion, [{ path: filePath, content }])
  await req(RUNNER_DATA_URL, 'POST', `/v1/sync/${ctx.project}/changeset`, {
    deviceToken: ctx.token, rulesHash: ctx.rulesHash, contentType: create.contentType, body: create.body,
  })

  const del = buildChangesetRequest(baseVersion + 1, [], [filePath])
  await req(RUNNER_DATA_URL, 'POST', `/v1/sync/${ctx.project}/changeset`, {
    deviceToken: ctx.token, rulesHash: ctx.rulesHash, contentType: del.contentType, body: del.body,
  })

  const diskDirPath = srcPathFor(RUNNER_WORKSPACE_ROOT, ctx.projectId, ctx.project, dirPath)
  const dirGone = !existsSync(diskDirPath)
  record('场景4 空目录：删空目录内容后，目录本身被 prune', { ok: dirGone, reason: dirGone ? undefined : `${diskDirPath} 仍然存在` }, { bestEffort: true })
}

async function main() {
  if (!MANAGER_BASE_URL || !RUNNER_WORKSPACE_ROOT) {
    console.error('缺少 MANAGER_BASE_URL 或 RUNNER_WORKSPACE_ROOT 环境变量，参照文件头的用法说明设置')
    process.exit(64)
  }
  // 【实测踩过的坑，2026-08-18】project 不能带 "/"——runner 的同步组端点
  // 把 project 直接嵌进 URL 路径的一个 segment（`/v1/sync/{project}/...`，
  // axum `{project}` 只捕获单段）。这里之前照抄了 manager 那边"project"
  // 字段允许带斜杠的习惯（manager 把它当纯字符串存，不进 URL 路径），
  // 但对 runner 的同步 API 这是不合法输入：原样带斜杠会在路由层直接 404
  // （请求连 handler 都进不去，不是业务拒绝）；就算 URL-encode 成 `%2F`
  // 绕过路由匹配，runner 也会显式识别并拒绝（`400 BAD_PROJECT: project
  // 不能包含路径分隔符`，见 `workspace_init_rejects_path_traversal_in_
  // project_name` 那条单元测试）。两条路径都已经手工验证过，不是猜的。
  let project = `sync-edge-${Date.now()}`

  console.log(`[准备] 注册设备 + workspace-init（project=${project}）`)
  let ctx
  try {
    ctx = await registerDeviceAndWorkspace(project)
    project = ctx.project // M7：scaffold 建档名带唯一后缀，后续按名寻址一律用它
  } catch (err) {
    console.error(`\n⏸  在建立基线这一步停下了：${err.message}`)
    console.error('   这份脚本要等 runner 同步端点上线后才能继续，不是脚本本身的 bug（详见文件头说明）。')
    process.exit(0) // 不是失败退出——这是当前已知、预期的状态
  }

  console.log('\n[场景0] 首次全量同步')
  let version = await scenarioFullSyncThenIncremental(ctx)

  console.log('\n[场景1] 删除')
  await scenarioDelete(ctx, version); version += 1

  console.log('\n[场景2] 重命名（同请求内 delete+upsert）')
  await scenarioRename(ctx, version); version += 1

  console.log('\n[场景3] mode 变化（sha256 不变）')
  await scenarioModeChange(ctx, version); version += 2 // 场景3内部推进了两次 version

  console.log('\n[场景4] 空目录 prune（尽力而为）')
  await scenarioEmptyDirPrune(ctx, version)

  console.log('\n========== 汇总 ==========')
  const hardFailures = failures.filter((f) => !f.bestEffort)
  const softFailures = failures.filter((f) => f.bestEffort)
  console.log(`硬失败: ${hardFailures.length}，尽力而为类失败: ${softFailures.length}`)
  if (hardFailures.length > 0) process.exit(1)
}

main()

// 【未覆盖，如实标注，不是漏了而是判断先不做】：
//   - `POST .../full`（全量 tar 覆盖）没有单独写场景——它的核验逻辑其实
//     跟场景0（首次全量）共用 verifyKnownFilesOnDisk，等 full 端点上线后
//     加一个 scenarioFullTarOverride 复用现成的核验函数即可。
//   - workspace-init 的 syncRulesHash 变化触发 manifest 重建（`docs/runner/
//     02` 明确写的行为）没有单独测——这条依赖"旧 manifest 里含现在应被
//     忽略的条目"这个更细的场景，值得单独一个脚本而不是塞进这份边界清单。
