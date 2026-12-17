// 环回场景的 project 建档助手（docs/design/16 §三 M7 刷新，2026-08-29）。
//
// 【为什么需要它】`forge register` 已整体删除（16 号 M2），场景拿合法凭据只剩一条路：
// 在环回 manager 上建 project、拿 project token——管理面 API 的正常流程：
//   ① POST /api/session {token: <bootstrapKey>} 换 admin 会话 cookie（bootstrap key
//      登录是 manager 既有能力，见 routes/api-session.ts 的 safeEqual 分支）；
//   ② POST /api/projects {name} 建档，响应里的 `token` 是明文**唯一一次**出现
//      （库里只存 hash，跟生产同一个规则——拿不回第二次）。
// 这就是"新接入流程"在测试里的形态：token 从建档方来，机器侧什么都不需要。
//
// 【名字要唯一】projects.name 有唯一索引；同一环回环境里重跑同一场景会 NAME_TAKEN，
// 所以 baseName 自动拼时间戳后缀。返回的 name 是**建档时的实际名**（可能与 baseName
// 不同），调用方后续所有按名寻址（workspace-init 路径、磁盘断言）都要用它。

import { execFileSync } from 'node:child_process'

/**
 * 从宿主机解析环回 manager 的 base URL（compose 对 7878 是动态端口映射，不写死）。
 * @param {string} composeProject COMPOSE_PROJECT_NAME（容器名前缀）
 */
export function resolveManagerBaseUrl(composeProject) {
  const out = execFileSync('docker', ['port', `${composeProject}-manager`, '7878'], { encoding: 'utf8' }).trim()
  // docker port 输出形如 "0.0.0.0:55123" 或 ":::55123"（IPv6）——取最后一段的端口。
  const port = out.split('\n')[0].split(':').pop()
  if (!/^\d+$/.test(port ?? '')) throw new Error(`docker port 输出无法解析: ${out}`)
  return `http://127.0.0.1:${port}`
}

/**
 * 在环回 manager 上建 project 并返回 project token。
 * @param {string} managerBaseUrl 宿主机可达的 manager 地址（resolveManagerBaseUrl 或调用方已有）
 * @param {string} bootstrapKey
 * @param {string} baseName 不能带 "/"（runner 把 project 名嵌进 URL path segment）
 * @returns {Promise<{projectId: string, name: string, token: string}>}
 */
export async function createLoopbackProject(managerBaseUrl, bootstrapKey, baseName) {
  if (baseName.includes('/')) throw new Error(`baseName 不能带 "/"（会被嵌进 runner 路径 segment）: ${baseName}`)
  const name = `${baseName}-${Date.now() % 1_000_000}`

  const login = () => fetch(`${managerBaseUrl}/api/session`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ token: bootstrapKey }),
  })
  let loginRes
  try {
    loginRes = await login()
  } catch (firstError) {
    // 只认明确的 socket 关闭码；原因尚未证明，不把连接复用假设写成结论。
    if (firstError?.cause?.code !== 'UND_ERR_SOCKET' && firstError?.code !== 'UND_ERR_SOCKET') throw firstError
    console.error('  [project] POST /api/session 首次 UND_ERR_SOCKET，保留原错并仅重试一次：', firstError)
    try {
      loginRes = await login()
      console.error(`  [project] POST /api/session 重试结果：HTTP ${loginRes.status}`)
    } catch (retryError) {
      console.error('  [project] POST /api/session 重试失败，原样抛出：', retryError)
      throw retryError
    }
  }
  if (loginRes.status !== 200) {
    throw new Error(`bootstrap key 登录失败: ${loginRes.status} ${await loginRes.text()}`)
  }
  const cookie = loginRes.headers.get('set-cookie')?.split(';')[0]
  if (!cookie) throw new Error('登录响应没有 set-cookie')

  const projRes = await fetch(`${managerBaseUrl}/api/projects`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', cookie },
    body: JSON.stringify({ name }),
  })
  const proj = await projRes.json()
  if (projRes.status !== 200) {
    throw new Error(`建 project 失败: ${projRes.status} ${JSON.stringify(proj)}`)
  }
  console.log(`  project 建档成功: ${proj.id} name=${proj.name}`)
  return { projectId: proj.id, name: proj.name, token: proj.token }
}
