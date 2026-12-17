// manager/web/e2e/fixtures/stack.ts —— worker 作用域的真实测试栈（docs/design/19 §9.3）
//
// 【设计意图】每个 Playwright worker 起一份完全独立的「真实 manager（tsx 跑 src/index.ts）
// + 真实 Vite dev server」，端口、SQLite 文件、reports 目录、testRunId 全部独立。这是 19 §9.3
// 的硬要求：Playwright 测的是"浏览器 + 真实 HTTP + 真实鉴权 + 真实副作用闭环"，所以**不能
// 用 createApp() 进程内注入 app.request()**（那样没有真实端口、真实 cookie、真实代理），也
// 不能 mock /api。worker 作用域意味着：同一文件内的用例串行共享一套 stack，文件之间靠
// Playwright 多 worker 并行、互不干扰。
//
// 【为什么不直接用 config 里的 baseURL】端口是运行时分配的（先要个空闲端口再起服务），
// 静态 config 写死端口会互相踩。所以 baseURL 由 fixture 暴露，用例一律 `stack.goto(page, p)`。

import { spawn, type ChildProcess } from 'node:child_process'
import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join, resolve, dirname } from 'node:path'
import { fileURLToPath } from 'node:url'
import net from 'node:net'
import { test as base, expect, type Page } from '@playwright/test'

const here = dirname(fileURLToPath(import.meta.url))
// fixtures/ → e2e/ → web/ → manager/
const webRoot = resolve(here, '..', '..')
const managerRoot = resolve(here, '..', '..', '..')

/** bootstrap key 固定为 e2e 专用值——它不进任何真实凭据，也便于用例按名引用。 */
export const BOOTSTRAP_KEY = 'e2e-bootstrap-key'

export interface Stack {
  /** Vite dev server 根（浏览器从这里进，/api、/v1 经 vite 代理到 manager）。 */
  baseURL: string
  /** manager 直连地址（绕过浏览器，用于 API 侧取证）。 */
  managerUrl: string
  dbPath: string
  reportsDir: string
  testRunId: string
  bootstrapKey: string
  /** 关闭 manager + vite 并删临时目录。由 worker fixture 在结束时调用，用例一般不碰。 */
  close: () => Promise<void>
  goto: (page: Page, path: string) => Promise<void>
}

/** 要一个当前空闲的 TCP 端口（127.0.0.1）。存在分配后到绑定前的微小竞态，本地/CI 可接受。 */
function freePort(): Promise<number> {
  return new Promise((res, rej) => {
    const srv = net.createServer()
    srv.unref()
    srv.on('error', rej)
    srv.listen(0, '127.0.0.1', () => {
      const addr = srv.address() as net.AddressInfo
      srv.close(() => res(addr.port))
    })
  })
}

/** 轮询等一个 HTTP 端点就绪。predicate 看 200 后的 body（healthz 要看 status=ok，vite 只看 200）。 */
async function waitForHttp(
  url: string,
  predicate: (body: string) => boolean,
  timeoutMs = 30_000,
): Promise<void> {
  const deadline = Date.now() + timeoutMs
  let lastErr: unknown = new Error('尚未发起第一次请求')
  while (Date.now() < deadline) {
    try {
      const res = await fetch(url)
      if (res.status === 200) {
        const text = await res.text()
        if (predicate(text)) return
        lastErr = new Error(`HTTP 200 但判据不满足: ${text.slice(0, 160)}`)
      } else {
        lastErr = new Error(`HTTP ${res.status}`)
      }
    } catch (e) {
      lastErr = e
    }
    await new Promise((r) => setTimeout(r, 150))
  }
  throw new Error(`等待就绪超时 ${url}: ${String(lastErr)}`)
}

/** 起一个子进程，把 stdout/stderr 收进内存 ring buffer；进程非 0 退出时把日志吐到测试输出。 */
function spawnLogged(
  cmd: string,
  args: string[],
  opts: { cwd: string; env: NodeJS.ProcessEnv; label: string },
): ChildProcess {
  const { label } = opts
  const logs: string[] = []
  const proc = spawn(cmd, args, { ...opts, stdio: ['ignore', 'pipe', 'pipe'] })
  const pump = (stream: NodeJS.ReadableStream | null) => {
    stream?.on('data', (chunk: Buffer) => {
      logs.push(`${label} ${chunk.toString()}`)
      if (logs.length > 200) logs.shift()
    })
  }
  pump(proc.stdout)
  pump(proc.stderr)
  proc.on('exit', (code) => {
    // 正常关停（close() 里 SIGTERM 引发的 143 退出码）不算异常，不刷日志；只有真异常退出
    //（非 0 且不是我们主动停）才把收集到的日志吐到测试输出，方便定位启动失败。
    const stopping = (proc as ChildProcess & { killedByUs?: boolean }).killedByUs === true
    if (!stopping && code !== 0 && code !== null) {
      console.error(`\n[stack] ${label} 异常退出 code=${code}，最近日志：\n${logs.join('')}\n`)
    }
  })
  return proc
}

function killTree(proc: ChildProcess): Promise<void> {
  return new Promise((res) => {
    if (proc.exitCode !== null || proc.signalCode !== null) return res()
    ;(proc as ChildProcess & { killedByUs?: boolean }).killedByUs = true
    proc.once('exit', () => res())
    proc.kill('SIGTERM')
    // 3 秒没退就硬杀，避免 worker 卡死在 teardown。
    setTimeout(() => {
      if (proc.exitCode === null && proc.signalCode === null) proc.kill('SIGKILL')
    }, 3000).unref()
  })
}

export interface StartStackOptions {
  /** 追加/覆盖进 manager 进程的环境变量（vite 只继承 FORGE_MANAGER_PORT 相关，不感知这些）。 */
  extraEnv?: Record<string, string>
}

/** 起一套完整测试栈。返回带 close() 的对象；worker fixture 用它，未来 packaging 项目可复用。 */
export async function startStack(opts: StartStackOptions = {}): Promise<Stack> {
  const managerPort = await freePort()
  const vitePort = await freePort()
  const tmp = mkdtempSync(join(tmpdir(), 'forge-e2e-'))
  const dbPath = join(tmp, 'forge.db')
  const reportsDir = join(tmp, 'reports')
  const testRunId = `e2e-${Date.now().toString(36)}`

  // 默认不设 FORGE_REPORTS_ALLOW_CLEAR——A 表第一条要证的正是"没开 flag 也能 preview/confirm"。
  const env: NodeJS.ProcessEnv = {
    ...process.env,
    FORGE_PORT: String(managerPort),
    FORGE_DB_PATH: dbPath,
    FORGE_BOOTSTRAP_KEY: BOOTSTRAP_KEY,
    FORGE_REPORTS_DIR: reportsDir,
    ...opts.extraEnv,
  }

  const manager = spawnLogged(join(managerRoot, 'node_modules', '.bin', 'tsx'), ['src/index.ts'], {
    cwd: managerRoot,
    env,
    label: '[manager]',
  })
  const vite = spawnLogged(
    join(webRoot, 'node_modules', '.bin', 'vite'),
    ['--port', String(vitePort), '--strictPort', '--host', '127.0.0.1'],
    {
      cwd: webRoot,
      env: { ...env, FORGE_MANAGER_PORT: String(managerPort) },
      label: '[vite]',
    },
  )

  const managerUrl = `http://127.0.0.1:${managerPort}`
  const baseURL = `http://127.0.0.1:${vitePort}`

  let started = false
  const close = async () => {
    await killTree(manager)
    await killTree(vite)
    if (!started) return
    rmSync(tmp, { recursive: true, force: true })
  }

  try {
    // manager 就绪：healthz 里 SELECT 1 通过才算 ok（app.ts 的 healthz 语义）。
    await waitForHttp(`${managerUrl}/healthz`, (b) => b.includes('"status":"ok"'))
    // vite 就绪：能吐出 index.html 即可。
    await waitForHttp(`${baseURL}/`, () => true)
  } catch (e) {
    await close()
    throw new Error(`测试栈启动失败（manager=${managerUrl} vite=${baseURL}）: ${String(e)}`)
  }
  started = true

  return {
    baseURL,
    managerUrl,
    dbPath,
    reportsDir,
    testRunId,
    bootstrapKey: BOOTSTRAP_KEY,
    close,
    goto: async (page, path) => {
      await page.goto(baseURL + path)
    },
  }
}

/** worker 作用域的 stack fixture——本文件所有用例从 fixtures/stack 导入 test/expect。 */
export const test = base.extend<{ stack: Stack }>({
  stack: [
    async ({}, use) => {
      const stack = await startStack()
      try {
        await use(stack)
      } finally {
        await stack.close()
      }
    },
    { scope: 'worker' },
  ],
})

export { expect }
