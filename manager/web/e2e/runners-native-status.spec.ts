// manager/web/e2e/runners-native-status.spec.ts
//
// native 与 docker 的协议/隧道语义不同：native 用 /v2 独立协议且当前不启动 tunnel_loop；
// docker 才会自动重连反向隧道。本用例用真实 manager 注册两种 runner，防止页面再次把
// 「未实现」说成「WebSocket 网络故障」，也防止修 native 时误删 docker 的真实断线告警。

import { readFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { expect, test, type Page } from './fixtures/stack'
import { loginButton } from './helpers/login'
import { expectApplicationShell } from './helpers/assertions'

const protocolManifest = JSON.parse(
  readFileSync(resolve(dirname(fileURLToPath(import.meta.url)), '../../../schema/_protocol.json'), 'utf8'),
) as {
  digest: string
  revision: number
  minPeerRevision: number
  tunnelWireVersion: number
  nativeControl: { digest: string; revision: number; minPeerRevision: number }
}
const MANAGER_CONTROL_PROTOCOL = protocolManifest
const NATIVE_CONTROL_PROTOCOL = protocolManifest.nativeControl
const TUNNEL_WIRE_VERSION = protocolManifest.tunnelWireVersion

async function login(page: Page, stack: { baseURL: string; bootstrapKey: string }): Promise<void> {
  await page.goto(stack.baseURL + '/login')
  await page.getByLabel('token').fill(stack.bootstrapKey)
  await loginButton(page).click()
  await expectApplicationShell(page)
}

test('native 显示独立协议与未实现提示；docker 保留真实 WebSocket 断线提示', async ({ page, stack }) => {
  const auth = { Authorization: `Bearer ${stack.bootstrapKey}`, 'Content-Type': 'application/json' }

  const nativeRegister = await fetch(stack.managerUrl + '/v2/runners/register', {
    method: 'POST',
    headers: {
      ...auth,
      'X-Forge-Runner-Native-Control-Protocol-Digest': NATIVE_CONTROL_PROTOCOL.digest,
      'X-Forge-Runner-Native-Control-Protocol-Revision': String(NATIVE_CONTROL_PROTOCOL.revision),
      'X-Forge-Runner-Native-Control-Min-Peer-Revision': String(NATIVE_CONTROL_PROTOCOL.minPeerRevision),
    },
    body: JSON.stringify({
      name: 'e2e-native-runner',
      hostname: 'e2e-native-host',
      httpUrl: 'http://127.0.0.1:17979',
      labels: ['native', 'ios'],
      maxConcurrent: 1,
      workspaceRoot: '/tmp/e2e-native',
    }),
  })
  expect(nativeRegister.status, await nativeRegister.text()).toBe(200)

  const dockerRegister = await fetch(stack.managerUrl + '/v1/runners/register', {
    method: 'POST',
    headers: {
      ...auth,
      'X-Forge-Runner-Control-Protocol-Digest': MANAGER_CONTROL_PROTOCOL.digest,
      'X-Forge-Runner-Control-Protocol-Revision': String(MANAGER_CONTROL_PROTOCOL.revision),
      'X-Forge-Runner-Control-Min-Peer-Revision': String(MANAGER_CONTROL_PROTOCOL.minPeerRevision),
      'X-Forge-Runner-Tunnel-Wire-Version': String(TUNNEL_WIRE_VERSION),
    },
    body: JSON.stringify({
      name: 'e2e-docker-runner',
      hostname: 'e2e-docker-host',
      httpUrl: 'http://127.0.0.1:27979',
      labels: ['docker'],
      maxConcurrent: 1,
      workspaceRoot: '/tmp/e2e-docker',
    }),
  })
  expect(dockerRegister.status, await dockerRegister.text()).toBe(200)

  await login(page, stack)
  await stack.goto(page, '/runners')

  const nativeCard = page.locator('article').filter({ hasText: 'e2e-native-runner' })
  await expect(nativeCard.getByText('协议兼容')).toBeVisible()
  await expect(nativeCard.getByText(/native runner 当前未实现反向隧道/)).toBeVisible()
  await expect(nativeCard.getByText(/构建日志无法通过管理页或 forge logs 翻查/)).toBeVisible()
  await expect(nativeCard.getByText(/这不是网络故障，构建本身不受影响/)).toBeVisible()
  // 🔴【2026-09-04 由 verify-cancel-actor 扩权修改，仅限这一处断言，待 reviewer 独立复核（§㊱）】
  // 原来这一条是 `toBeVisible(/~\/forge-native\/runner\.log/)`——它**锁死了一句错误文案**：
  // 那是另一台机器的日志路径，本机实测并不在那儿（见 docs/machines/01-机器事实快照.md §9.0 记的真实路径与
  // 「照文档抄路径写出来的 plist 装上去起不来」）。native 各台部署目录都不同，页面写死任何
  // 绝对路径都会对别的机器说谎。所以断言的目标从"页面显示那个路径"改成"页面给出不依赖路径
  // 的查法 + 这台机器自己上报的工作目录"，并加一条反向哨兵防旧路径复活——**断言变强不变弱**。
  await expect(nativeCard.getByText(/StandardOutPath/)).toBeVisible() // 不写死路径的准做法
  // 🔴 2026-09-09 由 fix(web) ec0dd63 再次修改：上面这条断言曾经锁死过一个具体的 plist
  // 文件名（`com.forge.native-runner.plist`），而那正是本文件 82-87 行那段注释批评过的
  // 同一类错误——自相矛盾地在"警告不要写死路径"的同一段文字里写死了文件名。现在改成教
  // 怎么现场发现，断言也跟着从"文案含这个具体文件名"改成"文案含发现方法"，并保留反向
  // 哨兵防止旧的具体文件名复活。
  await expect(nativeCard.getByText(/ls \/Library\/LaunchDaemons \| grep forge/)).toBeVisible()
  // 🔴 2026-09-14：生产侧**已经不再有** `plutil -p <上一步找到的路径>` 那句
  // （`pages/runners.tsx` 两套 locale 的提示都只写到「先 `ls /Library/LaunchDaemons | grep forge`
  // 找 plist，再读 `StandardOutPath`」）⇒ 继续断一个不存在的字符串，红的是测试不是产品。
  // 但**断言意图必须留住**：用户能自己发现日志落在哪。那份意图现在由同一条提示里的**两步**承载，
  // 所以改成断「这两步在**同一个段落**里」——比两个孤立片段更强：把第二步挪去别处、或换成
  // 两句互不相干的文案，都过不去，而 `getByText(/StandardOutPath/)` 单独断在别处也可能被满足。
  const nativeHint = nativeCard.locator('p', { hasText: /ls \/Library\/LaunchDaemons \| grep forge/ })
  await expect(nativeHint).toBeVisible()
  await expect(nativeHint).toContainText('StandardOutPath') // 同一条提示里的第二步：找到 plist 之后读哪个键
  await expect(nativeCard.getByText('/tmp/e2e-native')).toBeVisible() // 本卡片的 workspaceRoot（第 49 行注册的）
  await expect(nativeCard.getByText(/~\/forge-native\/runner\.log/)).toHaveCount(0) // 反向哨兵
  await expect(nativeCard.getByText(/com\.forge\.native-runner\.plist/)).toHaveCount(0) // 反向哨兵：不再写死具体文件名
  await expect(nativeCard.getByText(/WebSocket 通不了/)).toHaveCount(0)

  const dockerCard = page.locator('article').filter({ hasText: 'e2e-docker-runner' })
  await expect(dockerCard.getByText('协议兼容')).toBeVisible()
  await expect(dockerCard.getByText(/心跳正常，但当前没有到这台 runner 的反向隧道/)).toBeVisible()
  await expect(dockerCard.getByText(/持续如此说明这台机器到 manager 的 WebSocket 通不了/)).toBeVisible()
  await expect(dockerCard.getByText(/native runner 当前未实现反向隧道/)).toHaveCount(0)
})
