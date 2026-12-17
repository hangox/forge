// 同步组场景脚本（sync-edge-cases.mjs / sync-failure-cases.mjs）共用的
// "建基线"逻辑——重复代码不该留两份，改一处忘一处。
//
// 【2026-08-29 M7 刷新（docs/design/16）】原版第一步是 `POST /v1/devices/register`
// 领 device token——register 已整体删除、runner 数据面也只认 project token
// （api/auth.rs 只认 kind=project），这个函数从"注册设备"改成"建 project +
// workspace-init"：凭据从 loopback-project.mjs 的管理面建档流程来，
// 机器侧不再有任何注册步骤——与产品侧"clone 即用"的零状态形态对齐。
// 顺带修正磁盘断言用的身份维度：deviceId 维度已退场，workspace 键是
// (runnerId, projectId, workspaceTag)，HTTP 数据面 workspace_tag 为空时
// shard 退化为 project 名（lib/workspace-path.ts）——调用方核验磁盘用
// ctx.projectId（fake-client-lib.srcPathFor 已同步改）。

import { req, computeRulesHash } from './fake-client-lib.mjs'
import { createLoopbackProject } from './loopback-project.mjs'

async function readJson(res) {
  const text = await res.text()
  return text.length ? JSON.parse(text) : null
}

/**
 * @param {string} managerBaseUrl
 * @param {string} runnerDataUrl
 * @param {string} bootstrapKey
 * @param {string} project **不能带 "/"**——runner 把它嵌进 URL 路径的一个
 *   segment。作为 baseName 用（实际建档名会拼时间戳后缀并返回）。
 * @param {string} scenarioTag 场景标签，仅用于日志
 * @returns {Promise<{projectId: string, project: string, token: string, rulesHash: string, manifestVersion: number}>}
 */
export async function setupProjectAndWorkspace(managerBaseUrl, runnerDataUrl, bootstrapKey, project, scenarioTag) {
  console.log(`  [${scenarioTag}] 建 project（baseName=${project}）`)
  const created = await createLoopbackProject(managerBaseUrl, bootstrapKey, project)

  const syncRules = { exclude: ['.git/', '**/build/', '.gradle/'] }
  const rulesHash = computeRulesHash(syncRules.exclude)

  const initRes = await req(runnerDataUrl, 'PUT', `/v1/sync/${created.name}/workspace-init`, {
    deviceToken: created.token,
    contentType: 'application/json',
    body: JSON.stringify({ syncRules, syncRulesHash: rulesHash }),
  })
  const initBody = await readJson(initRes)
  console.log(`  workspace-init 响应: ${initRes.status} ${JSON.stringify(initBody)}`)
  if (initRes.status !== 200) {
    throw new Error(
      `workspace-init 失败(${initRes.status})：${JSON.stringify(initBody)}——鉴权失败先怀疑 token 流程` +
        `（本函数已改为 project token，runner 数据面只认 kind=project）；端点 404 才是"没上线"。`
    )
  }

  // 【实测踩过的坑，2026-08-18，改版后依然成立】workspace-init 建好之后 manifestVersion
  // 不是 0——第一次调用就会 rebuild 一次 manifest（哪怕还没有任何文件），服务端返回的是 1。
  // 调用方不要假设"全新 workspace 的第一次 changeset 用 baseVersion=0"。
  return {
    projectId: created.projectId,
    project: created.name,
    token: created.token,
    rulesHash,
    manifestVersion: initBody?.manifestVersion,
  }
}

// 【向后兼容别名】老名字强调"设备注册"——身份已无设备维度，仅保留导出避免一次性改
// 动所有调用点时产生行为分叉；调用点本次一并迁移到 setupProjectAndWorkspace 后，
// 这个别名可删（先留着，删不删由下一轮清理决定，不在本次 M7 范围内悄悄扩大）。
export const registerDeviceAndWorkspace = setupProjectAndWorkspace
