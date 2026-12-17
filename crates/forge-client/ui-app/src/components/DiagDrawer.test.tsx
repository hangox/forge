import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { translateRequired } from '@/i18n'
import { DiagDrawer } from './DiagDrawer'

/**
 * 「排障」抽屉 / 整页（T6，2026-09-15）。
 *
 * 【这份测试要钉住什么】——都是"做错了但什么都不响"的那几类：
 * ① **成功体的判据是 `r.ok && data.ok === true`**（`lib/api.ts` 的 `readWriteResult`）。
 *    这条是本任务开工前的那个 blocker：响应体没有 `ok` ⇒ 界面上一条结论都到不了、
 *    而**每一次请求看起来都成功**。这里用"不带 ok 的响应体"把它钉住。
 * ② **五种失败分型的文案在各档之间必须能分辨**，且**没见过的码不映射到最近的已知项**
 *    ——那会让用户照着一个错的下一步去做（清盘、等维护者…）。
 * ③ **`tone: muted` 不是告警**：`proxy 未实现` 必须渲染成灰点，不是黄点。
 * ④ **未知 `key` 回退服务端 `label`**（不是最近的已知项，也不是空白）。
 * ⑤ 移动端 `variant="page"` **没有覆盖层**、也不抢 Esc（返回归外壳的顶栏键）。
 * ⑥ Esc：drawer 形态关闭自己并拦住外壳那一层；**对话框开着时不吃 Esc**。
 *
 * ⚠️ 断言一律**打在稳定 id / data 属性**上（`docs/client/移动端稳定id约定.md` 同一条约定），
 * 不去数 class 串——那种断言改一次样式就红，而它证明不了任何行为。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let container: HTMLDivElement | null = null
let root: Root | null = null

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
  vi.unstubAllGlobals()
  document.querySelectorAll('#ui-modal').forEach((el) => el.remove())
  document.body.style.overflow = ''
})

/* ── 响应体构造 ──────────────────────────────────────────────────────────── */

/** `GET /api/report/preview` 的成功体（字段名与 Rust 侧 `report_preview` 逐字一致）。 */
function previewBody(over: Record<string, unknown> = {}) {
  return {
    ok: true,
    scope: { kind: 'job', jobId: 'job_a', logPath: '/h/.forge/logs/job_a.log', logName: 'job_a.log' },
    hasToken: true,
    tokenOrigin: '/w/proj/.forge/config.toml',
    blockedReason: null,
    files: [{ name: 'client.log', note: '本机 client 日志' }],
    bytes: 2048,
    limitBytes: 200 * 1024 * 1024,
    ...over,
  }
}

/** `POST /api/selftest` 的成功体（**带 `ok: true`**——不带的话界面上什么都出不来）。 */
function selftestBody(rows: unknown[], network: unknown = { status: 'ok', message: '两个目标都通', diagnosis: { kind: 'AllReachable' } }) {
  return { ok: true, ranAt: 1_700_000_000_000, rows, network }
}

const row = (over: Record<string, unknown> = {}) => ({ key: 'git', label: 'git', value: 'clean', tone: 'ok', ...over })

/** 按 URL 分派的 fetch stub（只认路径，不认方法 —— 每个端点的路径都是唯一的）。 */
function stubFetch(routes: Array<[string, () => unknown | { status: number; body?: string }]>): void {
  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: RequestInfo | URL) => {
      const url = typeof input === 'string' ? input : input instanceof URL ? input.pathname : input.url
      for (const [prefix, make] of routes) {
        if (url.startsWith(prefix)) {
          const r = make()
          if (r && typeof r === 'object' && 'status' in (r as object) && (r as { status: number }).status >= 400) {
            const fail = r as { status: number; body?: string }
            return new Response(fail.body ?? '失败', { status: fail.status })
          }
          return new Response(JSON.stringify(r), { status: 200, headers: { 'Content-Type': 'application/json' } })
        }
      }
      return new Response('no route', { status: 404 })
    }),
  )
}

/** 只放预览一条路由（其余端点 404）——绝大多数用例只关心预检那一屏。 */
const previewOnly = (body: unknown = previewBody()) => stubFetch([['/api/report/preview', () => body]])

function render(over: Partial<Parameters<typeof DiagDrawer>[0]> = {}) {
  // 🔴 挂之前先把上一次那一棵卸掉：`afterEach` 只清最后一棵，而同一个用例里也可能挂多次
  // （「五种分型」那条要逐档渲染一遍）。不卸的话，`document.querySelector` 找到的是
  // **第一棵**里那个同名元素，于是五档读出来全是第一档的文案——
  // 而"五档一样"恰好也是这条断言要抓的缺陷，红得对不了地方（2026-09-15 实测）。
  act(() => root?.unmount())
  container?.remove()
  const props = {
    open: true,
    jobId: 'job_a' as string | null,
    hostname: 'dev-mini',
    version: 'v0.9.3',
    cwd: '/w/proj',
    onClose: () => {},
    toast: () => {},
    ...over,
  }
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(<DiagDrawer {...props} />)
  })
  return props
}

/** 让被 stub 的 fetch 的微任务链跑完（组件里的 `.then` 都要落一次状态）。 */
async function settle(): Promise<void> {
  await act(async () => {
    await Promise.resolve()
    await Promise.resolve()
  })
}

const q = (sel: string) => document.querySelector(sel) as HTMLElement | null
const text = (sel: string) => q(sel)?.textContent ?? ''
function click(sel: string): void {
  const el = q(sel)
  if (!el) throw new Error(`找不到 ${sel}`)
  act(() => {
    el.dispatchEvent(new MouseEvent('click', { bubbles: true }))
  })
}
const esc = () =>
  act(() => {
    window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' }))
  })

describe('外壳：两种形态', () => {
  it('drawer（桌面）：覆盖层 + 抽屉都在，且锁住页面滚动', async () => {
    previewOnly()
    render()
    await settle()
    expect(q('#diag-overlay'), '桌面形态要有覆盖层').not.toBeNull()
    expect(q('#diag-drawer')).not.toBeNull()
    expect(q('#diag-page'), '桌面形态不是整页').toBeNull()
    expect(document.body.style.overflow, '打开时锁滚动').toBe('hidden')
  })

  it('🔴 page（移动端）：**没有覆盖层**、不锁滚动，也不抢 Esc', async () => {
    previewOnly()
    const onClose = vi.fn()
    const outer = vi.fn()
    window.addEventListener('keydown', outer)
    render({ variant: 'page', onClose })
    await settle()
    expect(q('#diag-page')).not.toBeNull()
    expect(q('#diag-overlay'), '整页不该有覆盖层——它下面没有东西要被盖住').toBeNull()
    expect(q('#diag-drawer')).toBeNull()
    expect(document.body.style.overflow, '整页不锁滚动（滚的是外壳那个 #m-body）').not.toBe('hidden')
    esc()
    window.removeEventListener('keydown', outer)
    // 返回由移动顶栏的返回键负责：页内再抢一次 Esc 会变成"一次手势退两级"。
    expect(onClose).not.toHaveBeenCalled()
    expect(outer, '整页不吃 Esc，那就该原样交给外壳').toHaveBeenCalledTimes(1)
  })

  it('drawer：Esc 关闭并拦住外壳那一层（外壳的处理器是冒泡阶段、且先注册）', async () => {
    previewOnly()
    const onClose = vi.fn()
    const outer = vi.fn()
    window.addEventListener('keydown', outer)
    render({ onClose })
    await settle()
    esc()
    window.removeEventListener('keydown', outer)
    expect(onClose).toHaveBeenCalledTimes(1)
    expect(outer, '外壳的 Esc 处理器不该同时跑（否则一次退两级）').not.toHaveBeenCalled()
  })

  it('🔴 对话框开着时抽屉不吃 Esc（先关对话框、再退抽屉）', async () => {
    previewOnly()
    const onClose = vi.fn()
    const outer = vi.fn()
    window.addEventListener('keydown', outer)
    render({ onClose })
    await settle()
    const modal = document.createElement('div')
    modal.id = 'ui-modal'
    document.body.appendChild(modal)
    esc()
    window.removeEventListener('keydown', outer)
    expect(onClose, '对话框优先，抽屉这一层不该动').not.toHaveBeenCalled()
    expect(outer, '这一次交给外壳按原优先级处理').toHaveBeenCalledTimes(1)
  })

  it('`open=false` 时整块不渲染（不是隐藏）', async () => {
    previewOnly()
    render({ open: false })
    await settle()
    expect(q('#diag-overlay')).toBeNull()
    expect(q('#diag-drawer')).toBeNull()
  })
})

describe('上报卡：预检与门禁', () => {
  it('预检把"会打包什么 / 预估多大 / 上限 / 不脱敏"都摊在按钮上方（§11.2）', async () => {
    previewOnly()
    render()
    await settle()
    expect(text('#diag-preview-files'), '打包清单要明写').toContain('client.log')
    expect(text('#diag-card-report')).toContain('2.0 KB')
    expect(text('#diag-card-report'), '上限要说得出（413 那一档的判据）').toContain('200 MB')
    expect(text('#diag-card-report'), '"内容不脱敏"必须明说，UI 不做打码').toContain('内容不脱敏')
  })

  it('🔴 `blockedReason: "no-token"` ⇒ 按钮禁用 + 黄框（不是可点、点了才失败）', async () => {
    previewOnly(previewBody({ hasToken: false, blockedReason: 'no-token' }))
    render()
    await settle()
    expect((q('#diag-upload') as HTMLButtonElement).disabled).toBe(true)
    expect(q('#diag-no-token')).not.toBeNull()
  })

  /* ── 预检失败：**分档**，且一个字节的原始 JSON 都不许上屏 ────────────────────
   *
   * 这一组钉的是 2026-09-15 真机验收抓到的那个缺陷：`GET /api/report/preview` 失败时，
   * 界面上摊着整段 `{"ok":false,"errorCode":"REQUEST_FAILED",…}`——因为取的值就是
   * `getJsonOrThrow` 抛出的 `new Error(响应体原文)`。
   *
   * ⚠️ 为什么"吐原始 JSON"是个真缺陷而不是难看而已：用户**照着一段机器格式做不了任何事**。
   * 而同族的 `no-logs` / `job-log-missing` 两档的下一步动作完全不同（先去跑一次构建 /
   * 换成整机范围），压成一句话等于让一半人去做错的事（§㉞）。
   */

  /** 预检失败体（字段与 Rust 侧 `failure_with_code` 逐字一致）。 */
  const precheckFailureBody = (code: string, detail: string) =>
    JSON.stringify({ ok: false, error: detail, errorCode: code, errorParams: {}, diagnostic: detail })

  it('🔴 预检失败 `no-logs` ⇒ 结构化卡片（标题/码/说明/下一步/原话），**不是一段原始 JSON**', async () => {
    previewOnly({ status: 409, body: precheckFailureBody('no-logs', '/h/.forge/logs 下没有任何客户端日志可上传') })
    render()
    await settle()
    const card = q('#diag-preview-error')
    expect(card, '预检失败要出那张卡').not.toBeNull()
    const shown = card!.textContent ?? ''
    expect(shown, '要有人话标题').toContain(translateRequired('还不能打包：这台机器上没有任何客户端日志', 'zh-CN'))
    expect(shown, '要给出下一步动作').toContain('跑一次构建')
    // 🔴 本次修复的核心判据：**失败响应体一个字都不许当人话上屏**。
    // 前两条精确打在响应体的字段名上；第三条是"是 JSON 就拦"的兜底哨兵——它可能因为
    // **文案里合法地出现 `{`** 而误报，那时刻意保留这个红灯（有人去看一眼就能改窄），
    // 因为漏报的那一半（JSON 悄悄上屏）正是这次要防的东西。
    expect(shown, '失败响应体不能当人话显示').not.toContain('"errorCode"')
    expect(shown, '失败响应体不能当人话显示').not.toContain('"ok":false')
    expect(shown, '兜底哨兵：这一屏不该出现 JSON（这条红了先看是不是文案里写了 `{`）').not.toContain('{')
    // 码 chip 显示的是**稳定码本身**（贴给维护者的那个串），不是标题里的话。
    expect(card!.querySelector('span.font-mono')?.textContent).toBe('no-logs')
    // 服务端原话仍然照原样贴出来（排查者唯一的一手现场），但只在 detail 那一行里。
    expect(text('#diag-preview-detail')).toBe('/h/.forge/logs 下没有任何客户端日志可上传')
    // 预检没过 ⇒ 主按钮禁用（不能让人点了再失败一次）。
    expect((q('#diag-upload') as HTMLButtonElement).disabled).toBe(true)
    // **它不是上传失败**：走到这里一个字节都没发出去，不能出上传失败那张卡。
    expect(q('#diag-upload-failed'), '预检失败不是上传失败').toBeNull()
  })

  it('🔴 预检失败的两档**下一步动作不同**（`job-log-missing` 不能套 `no-logs` 的话）', async () => {
    previewOnly({ status: 409, body: precheckFailureBody('no-logs', '整机没有日志') })
    render()
    await settle()
    const noLogs = text('#diag-preview-error')
    expect(noLogs).toContain('跑一次构建')

    previewOnly({ status: 409, body: precheckFailureBody('job-log-missing', '没找到 job job_a 的客户端日志') })
    render()
    await settle()
    const jobMissing = text('#diag-preview-error')
    expect(jobMissing, '换一条构建的日志 ⇒ 该说的是换范围/重跑').toContain('整机')
    expect(jobMissing, '两档不能是同一句话').not.toBe(noLogs)
    expect(jobMissing).not.toContain('这台机器上没有任何客户端日志')
  })

  it('🔴 没见过的预检失败码 ⇒ `other`：**仍然是人话**、无码 chip、原话带 HTTP 状态', async () => {
    previewOnly({ status: 500, body: precheckFailureBody('REQUEST_FAILED', '服务端内部出错了') })
    render()
    await settle()
    const card = q('#diag-preview-error')
    expect(card, '认不出的码也要出卡，不是退回红字').not.toBeNull()
    const shown = card!.textContent ?? ''
    expect(shown, '标题仍然要说人话').toContain(translateRequired('还不能打包：这次上报没能开始', 'zh-CN'))
    expect(shown, '失败响应体不能当人话显示').not.toContain('"errorCode"')
    // `other` 档没有稳定码 ⇒ **不显示码 chip**（不编一个"看起来像码"的东西）。
    expect(card!.querySelector('span.font-mono')).toBeNull()
    // 原话照贴，并带上 HTTP 状态（认不出成因时那是唯一能跟服务端日志对上的坐标）。
    expect(text('#diag-preview-detail')).toBe('HTTP 500 · 服务端内部出错了')
  })

  it('🔴 没见过的阻断原因：按钮同样禁用，且**照原样显示服务端那个码**', async () => {
    previewOnly(previewBody({ hasToken: true, blockedReason: 'no-log-file' }))
    render()
    await settle()
    // 这一条是 `canUpload` 认 `blockedReason` 而不是自己推 `hasToken` 的意义：
    // 这里 `hasToken` 是 true，只有服务端说的原因能拦住按钮。
    expect((q('#diag-upload') as HTMLButtonElement).disabled).toBe(true)
    expect(text('#diag-no-token')).toContain('no-log-file')
    // 不套 no-token 那段文案（那会让人去要一个自己已经有的 token）。
    expect(text('#diag-no-token')).not.toContain('让维护者下发 token')
  })

  it('顶栏入口没有选中构建（jobId=null）⇒ 预选"整机"，不发 job 档的请求', async () => {
    const seen: string[] = []
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: RequestInfo | URL) => {
        const url = typeof input === 'string' ? input : input instanceof URL ? input.pathname : input.url
        seen.push(url)
        return new Response(JSON.stringify(previewBody({ scope: { kind: 'machine', jobId: null, logPath: '/h/.forge/logs/x.log', logName: 'x.log' } })), { status: 200 })
      }),
    )
    render({ jobId: null })
    await settle()
    // ⚠️ **2026-09-16 收窄了这一条**（原来断言的是"这次一共只发了 `/api/report/preview` 一条请求"）：
    // 抽屉里新增了「远程求助」那张卡，它自己取数（`/api/jobs`、`/api/debug-sessions/current`），
    // 于是"总数相等"这个形状把**与本条无关的那两条**也算进去了。
    // 收窄后**判据仍然是本条名字里那件事**：预览请求只有一条、且**不带 jobId**。
    // 丢掉的只是"这一屏没有别的请求"这个附带性质——它从来不是这条用例要守的东西
    //（要守的话，任何一个新卡片都会让它红，而红得对不了地方）。
    expect(seen.filter((u) => u.startsWith('/api/report/preview')), '整机档不能带 jobId 去请求').toEqual([
      '/api/report/preview',
    ])
    // 🔴 **这一条 2026-09-16 一度被我删掉，同一天又加回来** —— 记下经过，因为"删掉它的理由"
    // 本身是个值得看的错误：
    // 我删它的依据是"整机档只要有一条预览请求带 jobId=，上面那句就会红 ⇒ 它是纯冗余"。**前半句
    // 是真的**（实测：把 `fetchReportPreview` 改成整机档也无条件带 `?jobId=null` ⇒ 红的正是上面
    // 那句）。**但它推不出"纯冗余"**：上面那句只看 `startsWith('/api/report/preview')` 的 URL，
    // 而这一条的净增量恰恰在**非 preview 的请求**上——实测把 `fetchJobs` 改成
    // `/api/jobs?jobId=${String(jobId)}`（整机档下 jobId 是 null，于是拼出 `jobId=null`，正是
    // §117 那个"第三类值被塞进某一类"的错误形状）⇒ 上面那句**照样绿**，只有这一条会红。
    // ⇒ 删掉它，那条缺陷就没有任何测试会红。
    //
    // ⚠️ **消息写的是它真正的作用域**（"任何请求"，不是"预览请求"）：之前那版的文案写窄了，
    // 才会让人（包括我）误判它在管预览请求、进而以为它冗余。哪天某个卡片有正当理由要带
    // jobId，那时应该**显式豁免那一个前缀**，不是删掉这条。
    expect(seen.some((u) => u.includes('jobId=')), '整机档下任何请求都不该夹带 jobId').toBe(false)
  })

  it('🔴 成功体的判据是 `data.ok === true`：**不带 ok 的 2xx 响应体不算成功**', async () => {
    // 这正是本任务开工前那个 blocker 的形状：HTTP 200、JSON 合法、**只差一个 `ok` 键**
    // （`lib/api.ts` 的 `readWriteResult` 要求 `r.ok && data.ok === true`）。
    // 它必须走"这次没成"这条路，而不是被当成一次成功的自检——不然界面上一条结论都到不了，
    // 而**每一次请求看起来都成功**（`report`/`cancel` 两条 POST 同理，共用同一个 helper）。
    stubFetch([
      ['/api/report/preview', () => previewBody()],
      // 少了 `ok: true` 的响应体（其余字段完全合法）。
      ['/api/selftest', () => ({ ranAt: 1, rows: [row()], network: null })],
    ])
    render()
    await settle()
    click('#diag-run-selftest')
    await settle()
    expect(q('#diag-selftest-done'), '没有 ok 就不能算跑完').toBeNull()
    expect(q('#diag-selftest-error'), '要落进"这项诊断没能完成"，而不是静默什么都不显示').not.toBeNull()
  })
})

describe('上报卡：任务状态', () => {
  /** 起一次上报并落到指定终态：`/api/report` 给 taskId，`/api/report/<id>` 给状态。 */
  async function toState(state: Record<string, unknown>): Promise<void> {
    stubFetch([
      ['/api/report/preview', () => previewBody()],
      ['/api/report/rt_1/cancel', () => ({ ok: true, phase: 'canceled' })],
      ['/api/report/rt_1', () => state],
      ['/api/report', () => ({ ok: true, taskId: 'rt_1' })],
    ])
    render()
    await settle()
    click('#diag-upload')
    await settle()
    // 轮询是 250ms 的 interval：等一拍再落状态。
    await act(async () => {
      await new Promise((r) => setTimeout(r, 300))
    })
  }

  it('done：编号 / 体量 / 查看命令 / orphan 警示都在', async () => {
    await toState({
      ok: true,
      phase: 'done',
      reportId: 'rep_abc123',
      jobId: null,
      orphan: true,
      bytes: 1_800_000,
      truncated: false,
      inProgress: true,
      viewCommand: 'forge logs --report rep_abc123',
      localPath: '/h/.forge/logs/job_a.log',
    })
    expect(q('#diag-upload-done')).not.toBeNull()
    expect(text('#diag-report-id')).toBe('rep_abc123')
    expect(text('#diag-upload-done')).toContain('1.7 MB')
    expect(text('#diag-upload-done'), '进行中的构建要说明这是快照').toContain(translateRequired('这是一次仍在进行中的构建的快照', 'zh-CN'))
    expect(text('#diag-upload-done'), 'orphan 必须警示"编号是唯一钥匙"').toContain('编号是唯一能找回它的钥匙')
    expect(text('#diag-copy-view-command')).toBeTruthy()
  })

  it('🔴 五种分型各自显示自己的标题（**不是同一句"上传失败"**）', async () => {
    // 逐档渲染一遍，收集标题，最后断言两两不同——只断言"有文案"是没有判别力的。
    const titles: string[] = []
    for (const code of ['network', '413', '507', '503', 'no-token']) {
      await toState({ ok: true, phase: 'failed', code, detail: `服务端原话 ${code}` })
      const box = q('#diag-upload-failed')
      expect(box, `${code} 档要显示失败框`).not.toBeNull()
      titles.push(box!.textContent ?? '')
    }
    expect(new Set(titles).size, `五档标题有重复：\n${titles.join('\n---\n')}`).toBe(5)
    // 抽查两档最容易混的：413（改成小包）与 507（等维护者清盘）下一步完全不同。
    expect(titles[1]).toContain('报告太大')
    expect(titles[2]).toContain('存储已满')
  })

  it('🔴 没见过的码 ⇒ `unknown`：显示服务端原话、**不显示码 chip**、不映射到已知档', async () => {
    await toState({ ok: true, phase: 'failed', code: '502', detail: '服务端说：网关挂了' })
    const box = q('#diag-upload-failed')
    expect(box).not.toBeNull()
    const t = box!.textContent ?? ''
    expect(t, '服务端原话要照原样贴出来（排查者唯一的一手现场）').toContain('服务端说：网关挂了')
    // 码 chip 只在有稳定码时显示；`unknown` 档是 `code: null` ⇒ 界面上不该出现"502"这个 chip，
    // 也不该把 502 说成任何一档已知的下一步。
    expect(t).not.toContain('存储已满')
    expect(t).not.toContain('报告太大')
    expect(box!.querySelector('span.font-mono')?.textContent ?? '', 'unknown 档不显示码 chip').not.toBe('502')
  })

  it('failed 档说不出本地日志路径时**不渲染那一行**（不显示一个空 code）', async () => {
    await toState({ ok: true, phase: 'failed', code: 'network' })
    expect(q('#diag-upload-failed')).not.toBeNull()
    expect(q('#diag-copy-log-path'), '没有 localPath 就没有"复制本地日志路径"').toBeNull()
  })

  it('canceled：明说"本地日志没有改动"（这是取消的语义，不是"失败了"）', async () => {
    await toState({ ok: true, phase: 'canceled', localPath: '/h/.forge/logs/job_a.log' })
    expect(q('#diag-upload-canceled')).not.toBeNull()
    expect(text('#diag-upload-canceled')).toContain('本地日志没有改动')
  })

  it('🔴 `totalBytes: 0`（还不知道总量）**不画百分比**，也不写 "0 / 0"', async () => {
    await toState({ ok: true, phase: 'uploading', sentBytes: 0, totalBytes: 0 })
    expect(q('#diag-uploading')).not.toBeNull()
    expect(text('#diag-uploading')).not.toContain('0 B / 0 B')
    expect((q('#diag-progress') as HTMLElement | null)?.getAttribute('style') ?? '').not.toContain('width: 0%')
  })
})

describe('自检卡', () => {
  async function runSelftest(rows: unknown[], network?: unknown): Promise<void> {
    stubFetch([
      ['/api/report/preview', () => previewBody()],
      ['/api/selftest', () => selftestBody(rows, network)],
    ])
    render()
    await settle()
    click('#diag-run-selftest')
    await settle()
  }

  it('跑完：八行 + 网络那一行（单独排版的 `#diag-network-row`）', async () => {
    await runSelftest([row({ key: 'forge-version', label: 'forge 版本', value: 'v0.9.3' }), row({ key: 'proxy', label: 'proxy', value: '未实现', tone: 'muted' })])
    expect(q('#diag-selftest-done')).not.toBeNull()
    expect(document.querySelectorAll('[data-selftest-row]')).toHaveLength(2)
    expect(q('#diag-network-row'), '网络连通性是单独一行，不是普通行').not.toBeNull()
    expect(text('#diag-network-row'), '网络那一行的结论原文来自 Rust，原样显示').toContain('两个目标都通')
  })

  it('🔴 `tone: muted` 不是告警：灰点，**不是黄点**', async () => {
    await runSelftest([row({ key: 'proxy', label: 'proxy', value: '未实现（不是故障）', tone: 'muted' })])
    const proxy = document.querySelector('[data-selftest-row="proxy"]') as HTMLElement
    expect(proxy.dataset.tone).toBe('muted')
    const dot = proxy.querySelector('span.size-1\\.5') as HTMLElement
    expect(dot.className, 'muted 用灰点').toContain('bg-muted-foreground')
    expect(dot.className, '"没做"不能被渲染成"坏了"').not.toContain('bg-warn')
    expect(dot.className).not.toContain('bg-destructive')
  })

  it('`warn` 档确实变色（正对照：证明 tone 真的驱动了渲染）', async () => {
    await runSelftest([row({ key: 'manager', label: 'manager', value: '连不上', tone: 'warn' })])
    const el = document.querySelector('[data-selftest-row="manager"]') as HTMLElement
    expect(el.dataset.tone).toBe('warn')
    expect((el.querySelector('span.size-1\\.5') as HTMLElement).className).toContain('bg-warn')
  })

  it('🔴 不认识的 key ⇒ 照原样显示服务端 label（不映射到最近的已知项）', async () => {
    await runSelftest([row({ key: 'cpu-temperature', label: 'CPU 温度', value: '61°C' })])
    const el = document.querySelector('[data-selftest-row="cpu-temperature"]') as HTMLElement
    expect(el.textContent).toContain('CPU 温度')
    // 已知项的显示名一个都不该出现在这一行上。
    expect(el.textContent).not.toContain(translateRequired('git', 'zh-CN'))
    expect(el.textContent).not.toContain(translateRequired('daemon', 'zh-CN'))
  })

  it('认识的 key ⇒ 用界面自己的翻译，服务端那把中文 label 只是兜底', async () => {
    await runSelftest([row({ key: 'git', label: '服务端label', value: 'clean' })])
    const el = document.querySelector('[data-selftest-row="git"]') as HTMLElement
    expect(el.textContent).toContain(translateRequired('git', 'zh-CN'))
    expect(el.textContent).not.toContain('服务端label')
  })

  it('`detail` 渲染在值下面（口径说明不丢）', async () => {
    await runSelftest([row({ key: 'daemon', value: '运行中', detail: '与 HTTP 不是同一条通道' })])
    expect(text('#diag-selftest-done')).toContain('与 HTTP 不是同一条通道')
  })

  it('🔴 自检失败时明说"没能完成"，并把原始原因贴出来（不是一片空白）', async () => {
    stubFetch([
      ['/api/report/preview', () => previewBody()],
      ['/api/selftest', () => ({ status: 500, body: '自检炸了' })],
    ])
    render()
    await settle()
    click('#diag-run-selftest')
    await settle()
    expect(q('#diag-selftest-error')).not.toBeNull()
    expect(text('#diag-selftest-error')).toContain('自检炸了')
    expect(q('#diag-selftest-retry'), '失败要有重试入口').not.toBeNull()
  })

  it('网络那一行认不出形状时**照原样显示**（不是"没有结论"）', async () => {
    await runSelftest([row()], { status: 'partial', message: '一个新状态' })
    expect(text('#diag-network-row')).toContain('一个新状态')
  })
})
