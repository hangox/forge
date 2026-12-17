import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { JobDetail } from './JobDetail'
import { CMD_EXPAND_THRESHOLD } from './DetailHeader'
import { LogBuffer } from '@/lib/log-buffer'
import { statusVisual } from '@/lib/status'
import type { Envelope, Job, JobDetail as JobDetailData } from '@/lib/types'

/**
 * 详情页的组件级断言（**直接渲染 JobDetail**，不走外壳）。
 *
 * 为什么不等页面级：JobDetail 现在还没有被 App 挂载（外壳正在改版式），
 * 而这一层的东西——"命令超过 90 字符才有展开""没有的数据不许渲染成占位""跳到错误行
 * 的那条跨组件信号真的接通了"——每一条都可以在这里钉住，不必等。
 *
 * 🔴 重点覆盖的是**"没有"那一半**：拿不到的数据必须是**整卡/整行不出现**，
 * 而不是出现一个写着"—"的占位（13 号 D4 的口径）。后者看起来像"系统知道但没显示"。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let seq = 0
function env(recvAtMs: number, event: Envelope['event']): Envelope {
  seq += 1
  return { localSeq: seq, recvAtMs, invocationId: 'sess_t', event }
}

function makeLog(lines: string[] = []) {
  const buffer = new LogBuffer()
  // ⚠️ 行必须在**返回前**灌进去：`version` 是个常量（测试替身，不是那个 hook），
  // 挂载之后再 enqueue 不会触发重渲 —— 那样得到的"没反应"是替身的性质，不是被测代码的。
  for (const l of lines) {
    buffer.enqueue(l)
    buffer.flush()
  }
  return {
    buffer,
    version: lines.length ? 1 : 0,
    offset: 0,
    enqueue: (line: string) => {
      buffer.enqueue(line)
      buffer.flush()
    },
  }
}

function detailOf(meta: Partial<Job>, artifacts: JobDetailData['artifacts'] = []): JobDetailData {
  return { meta: { id: 'job_a', ...meta }, artifacts, eventsCount: 0, buildLogBytes: 0, buildLogPath: '/ws/build.log', lastEventAt: null }
}

let container: HTMLDivElement | null = null
let root: Root | null = null

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
  vi.unstubAllGlobals()
})

function render(overrides: Partial<Parameters<typeof JobDetail>[0]> = {}) {
  // `useSyncFiles` 会在挂载后自己发一次请求。给它一个**确定的**结论（404 = "这次构建没有
  // 同步清单"），否则每条用例都会因为"请求挂着/在错误状态下 setState"而报 act 警告。
  // ⚠️ 不覆盖调用方已经 stub 好的 fetch（D5 那两条原始事件流的用例要自己控制响应）。
  if (!vi.isMockFunction(globalThis.fetch)) {
    vi.stubGlobal('fetch', vi.fn(async () => new Response('', { status: 404 })))
  }
  const props = {
    selected: 'job_a',
    detail: detailOf({ status: 'running' }),
    envelopes: [] as Envelope[],
    log: makeLog(),
    now: 1_000_000,
    logMaximized: false,
    onToggleLogMaximized: () => {},
    rawOpen: false,
    onToggleRaw: () => {},
    onRerun: () => {},
    onCustomRerun: () => {},
    cancelPending: false,
    cancelUnconfirmed: false,
    onCancel: () => {},
    onAttach: () => {},
    actionError: null as Parameters<typeof JobDetail>[0]['actionError'],
    onDismissActionError: () => {},
    toast: () => {},
    selftest: null,
    onDeleteJob: () => {},
    onOpenDiag: () => {},
    ...overrides,
  }
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(<JobDetail {...props} />)
  })
  return props
}

const q = (sel: string) => document.querySelector(sel)

/**
 * 头部徽标里那个状态点**完整**的 class。
 *
 * ⚠️ 它 = `statusVisual().dotClass` **加** `size-1.5!`（6px）——设计稿给头部徽标里那个点是
 * 6px，而列表行是 8px（`dotClass` 的基类 `status` 自带 `size-2`）。所以"渲染结果"不再是
 * 单纯的 `dotClass`，但**两个来源都还是唯一的**：配色/动画来自 `statusVisual`，
 * 尺寸后缀在这里逐字钉住。手拼配色、或把 `!` 去掉（会被 `size-2` 静默压回 8px）都会让这几条红。
 */
const headerDot = (status: string, flags?: { stale?: boolean; pending?: boolean }) =>
    `${statusVisual(status, flags).dotClass} size-1.5!`
const text = (sel: string) => document.querySelector(sel)?.textContent ?? ''

/**
 * 子串出现次数。
 *
 * 🔴 m15 就是靠它抓到的：「下一步：下一步：核对…」这种**重复**，`toContain('下一步：')`
 * 完全无感（重复的那一份也是它）。**要验"没有多一份"时，`toContain` 一律不够。**
 */
const occurrences = (haystack: string, needle: string) => haystack.split(needle).length - 1

describe('版式契约（reviewer F4：这三条是外壳挂载它的前提）', () => {
  it('日志面板 `#pane-log` 真的在 DOM 里（不是被条件渲染藏掉了）', () => {
    render()
    expect(q('#pane-log'), '详情页的主体就是日志，它必须在').toBeTruthy()
    expect(q('#log-box')).toBeTruthy()
  })

  it('🔴 同步面板宿主不在任何 `.pane` 内（旧契约第②条：切页/折叠时它不该跟着消失）', () => {
    render()
    const host = q('#sync-panel-host')
    expect(host, '#sync-panel-host 是 E2E 与断言共用的稳定钩子，必须始终渲染').toBeTruthy()
    // 判据是"位置"而不是"可见"：它落进任何一个 `.pane` 里，就会跟着那块的显隐一起没了。
    expect(host?.closest('.pane'), '同步面板落进了某个 pane').toBeNull()
    // 正对照：日志面板**带** `.pane` 类 ⇒ 上一条不是因为"整个页面都没有 .pane"而假绿。
    expect(q('#pane-log')?.classList.contains('pane'), '日志面板应当带 .pane（正对照）').toBe(true)
  })

  it('右侧信息栏在日志区之外（窄屏折到下方时也不该被算进 `.pane` 的可视判据里）', () => {
    render()
    const inspector = q('#detail-inspector')
    expect(inspector).toBeTruthy()
    expect(inspector?.closest('.pane')).toBeNull()
  })
})

describe('详情头部', () => {
  it('命令按"远端命令 + forge run"显示；短命令**不出现**展开按钮，但永远有复制', () => {
    render({ detail: detailOf({ status: 'succeeded', command: ['./gradlew', ':app:assembleDebug'] }) })
    expect(text('#detail-cmd')).toContain('forge run ./gradlew :app:assembleDebug')
    expect(q('#detail-cmd-toggle'), '短命令不该出现展开按钮').toBeNull()
    expect(q('#detail-copy-cmd'), '命令旁永远有复制').toBeTruthy()
  })

  it(`超过 ${CMD_EXPAND_THRESHOLD} 字符才出现「展开 / 收起」，且点一下真的切换`, () => {
    const long = ['./gradlew', ':app:assembleRelease'].concat(Array.from({ length: 12 }, (_, i) => `-Pk${i}=v${i}`))
    render({ detail: detailOf({ status: 'succeeded', command: long }) })
    const btn = q('#detail-cmd-toggle')
    expect(btn, '长命令必须能给展开').toBeTruthy()
    expect(btn?.textContent).toBe('展开')
    act(() => {
      ;(btn as HTMLElement).dispatchEvent(new MouseEvent('click', { bubbles: true }))
    })
    expect(q('#detail-cmd-toggle')?.textContent).toBe('收起')
    expect(q('#detail-cmd')?.className, '展开后不能再有 line-clamp').not.toContain('line-clamp-2')
  })

  it('已经以 forge 开头的命令不重复拼 `forge run`（阶段 0 的 forgeArgv 落地后就是这个形状）', () => {
    render({ detail: detailOf({ status: 'running', command: ['forge', 'run', './gradlew', 'help'] }) })
    expect(text('#detail-cmd')).toContain('forge run ./gradlew help')
    expect(text('#detail-cmd')).not.toContain('forge run forge')
  })

  it('exit 只在有值时显示；cwd 用 rtl 保留尾部并带 title', () => {
    render({ detail: detailOf({ status: 'running', cwd: '/ws/feature-a', command: ['./gw', 'help'] }) })
    expect(q('#detail-exit'), '没有 exitCode 时不该显示 exit 行').toBeNull()
    const cwd = q('#detail-cwd') as HTMLElement
    expect(cwd.style.direction).toBe('rtl')
    expect(cwd.style.textAlign).toBe('left')
    expect(cwd.getAttribute('title')).toBe('/ws/feature-a')

    act(() => root?.unmount())
    root = null
    container?.remove()
    render({ detail: detailOf({ status: 'succeeded', exitCode: 0, cwd: '/ws/a', command: ['./gw', 'help'] }) })
    expect(text('#detail-exit')).toBe('exit 0')
  })

  it('徽标按状态给中文文案；表外状态**原样显示服务端值**而不是猜一个中文', () => {
    render({ detail: detailOf({ status: 'queued' }) })
    expect(text('#detail-state')).toContain('排队中')
    act(() => root?.unmount())
    root = null
    container?.remove()
    // ⚠️ 2026-09-11：期望值从「未知状态」改成**服务端原值** `wat`。
    // 原因：文案统一由 `lib/status.ts` 的 `statusVisual()` 出（那份同时管配色与 stale），
    // 它对枚举外的状态走 `unlisted` 分支、文案就是原始状态串。
    // **判据没有放宽**——原来防的是"猜一个像已知状态的中文"，现在仍然是：
    // `wat` 不会被显示成「排队中/失败」这类已知文案。而且这与侧栏、总览表一致
    //（那两处也在用 `statusVisual().label`，此前只有详情头部显示「未知状态」）。
    render({ detail: detailOf({ status: 'wat' }) })
    expect(text('#detail-state')).toContain('wat')
    expect(text('#detail-state')).not.toContain('未知')
  })

  /**
   * 🔴 状态点必须带**配色**（不只是基类的尺寸/形状）。
   *
   * 起因是一次真实事故：阶段 2F 删掉 v1 的 `.st-*` 语义类时，这个 span 还在手拼
   * `status st-${rawStatus}` ⇒ 类名没变、但那个类已经没有规则了 ⇒ 8px 的点变成**透明**的。
   * 界面上只是"少了个点"，全量测试（439 条）与 mutation 都**全绿**——没有任何一层在守它。
   *
   * 判据选"渲染结果 === `statusVisual().dotClass` **加**头部徽标那一档尺寸"而不是
   * "className 里含某个颜色词"：
   * 前者同时钉住"**不要手拼类名**"这件事（手拼一定与它不等），且换配色时不会假红。
   */
  it('🔴 状态点用的是 `statusVisual` 的 dotClass（手拼类名会让这条红）', () => {
    render({ detail: detailOf({ status: 'running' }) })
    const dot = q('#detail-state .status') as HTMLElement | null
    expect(dot, '状态点必须在').toBeTruthy()
    expect(dot?.className).toBe(headerDot('running'))
    // 反例：只挂基类（= 没有配色）时红。这一条是给"删了配色只剩 status"那种改动准备的。
    expect(dot?.className).not.toBe('status')

    // 再换一个状态：证明它跟着状态走，不是一个写死的类名
    act(() => root?.unmount())
    root = null
    container?.remove()
    render({ detail: detailOf({ status: 'succeeded' }) })
    expect((q('#detail-state .status') as HTMLElement)?.className).toBe(headerDot('succeeded'))
  })

  it('stale 由 `JobDetail` 传入 `DetailHeader`：超时未终态 ⇒ 点与文案都变「疑似中断」', () => {
    // `now` 与 meta.lastEventAt 的差决定 stale（lib/status.ts 的 isStale，10 分钟）。
    // ⚠️ lastEventAt 必须是**真值**：`isStale` 对 `0`/缺失一律返回 false
    //（"没有 lastEventAt" ≠ "很久没更新"，那条语义在 status.test.ts 里钉着）。
    render({ detail: detailOf({ status: 'running', lastEventAt: 1 }), now: 20 * 60_000 })
    const vis = statusVisual('running', { stale: true })
    expect(text('#detail-state')).toContain(vis.label)
    expect((q('#detail-state .status') as HTMLElement)?.className).toBe(headerDot('running', { stale: true }))
  })

  it('🔴 M2：徽标配色走 statusVisual（成功 = ok 底 ok 字；进行中 = ok 实底）', () => {
    render({ detail: detailOf({ status: 'succeeded' }) })
    const ok = q('#detail-state') as HTMLElement
    expect(ok.className, '成功徽标该是 ok 底 + ok 字').toContain('bg-ok/14')
    expect(ok.className).toContain('text-ok')
    // 圆点：设计稿的**头部徽标**里是 6px（`size-1.5`），侧栏列表行才是 8px。
    // ⚠️ 必须带 `!`：`dotClass` 自带 `size-2`，两个同属性工具类谁赢看 Tailwind 输出顺序。
    const dot = ok.querySelector('span') as HTMLElement
    expect(dot.className).toContain('size-1.5!')
    expect(dot.className, '配色仍来自 dotClass（唯一出口）').toContain('bg-ok')

    act(() => root?.unmount())
    root = null
    container?.remove()
    render({ detail: detailOf({ status: 'running' }) })
    const active = q('#detail-state') as HTMLElement
    expect(active.className, '进行中该是 ok 实底 + ok-foreground 字').toContain('bg-ok-active')
    expect(active.className).toContain('text-ok-active-foreground')
  })

  it('🔴 M20：头部的「取消构建」用 destructive 系（不是卡片内那个 warn 描边小白底）', () => {
    render({ detail: detailOf({ status: 'running' }) })
    const cancel = q('#detail-cancel') as HTMLElement
    expect(cancel, '进行中的构建在头部要有取消入口').toBeTruthy()
    expect(cancel.className, 'h28 + 圆角 8').toContain('h-7')
    expect(cancel.className).toContain('bg-destructive/10')
    expect(cancel.className).toContain('text-destructive')
    expect(cancel.textContent).toContain('取消构建')
    // 而卡片内那个仍是 warn 描边的小按钮（同一次改动不许把两处拉平）
    expect((q('#card-queued #card-cancel') as HTMLElement | null)?.className ?? '', '这条用例里没有排队卡').not.toContain('bg-destructive/10')
  })

  it('🔴 M9：头部有「改命令重跑」，点了回调外壳（打开发起构建对话框）', () => {
    const onCustomRerun = vi.fn()
    render({ detail: detailOf({ status: 'succeeded' }), onCustomRerun })
    const btn = q('#detail-custom-rerun') as HTMLElement
    expect(btn, '设计稿头部的第三个按钮').toBeTruthy()
    expect(btn.textContent).toContain('改命令重跑')
    act(() => {
      btn.dispatchEvent(new MouseEvent('click', { bubbles: true }))
    })
    expect(onCustomRerun).toHaveBeenCalledTimes(1)
  })

  it('🔴 没有 runnerName 时那一行**不存在**（不是显示"runner —"）', () => {
    render({ detail: detailOf({ status: 'running' }) })
    expect(q('#detail-runner')).toBeNull()
    act(() => root?.unmount())
    root = null
    container?.remove()
    render({ detail: detailOf({ status: 'running', runnerName: 'runner-mac-2' }) })
    expect(text('#detail-runner')).toBe('runner runner-mac-2')
  })
})

describe('上次操作失败的常驻框（toast 会消失，原始 stderr 得留在能停留的地方）', () => {
  it('没有失败 ⇒ 整块不渲染', () => {
    render({ detail: detailOf({ status: 'running' }) })
    expect(q('#action-error')).toBeNull()
  })

  it('🔴 带 stderr ⇒ 常驻 + 可发现地展开；人话里**不含**机器码（两处分工）', () => {
    render({
      detail: detailOf({ status: 'running' }),
      actionError: { action: '取消', error: '取消没成功：这个构建已经是终态了（forge 退出码 1 —— 命令跑到了…）', exitCode: 1, stderr: 'ALREADY_TERMINAL' },
    })
    expect(q('#action-error'), '常驻框必须在').toBeTruthy()
    expect(text('#action-error-text'), '人话在那').toContain('已经是终态')
    expect(text('#action-error-text'), '人话里不许混进原始机器码').not.toContain('ALREADY_TERMINAL')
    // §㊹：入口文案要写死，别让人猜那里有东西。
    expect(text('#action-error-detail'), '要有一个"查看原始输出"的入口').toContain('查看原始输出')
    expect(text('#action-error-stderr'), '机器码在 stderr 里、必须能取到').toContain('ALREADY_TERMINAL')
  })

  it('🔴 没有 stderr ⇒ 那块折叠**不渲染**（点开是空的比不渲染更糟）', () => {
    render({
      detail: detailOf({ status: 'running' }),
      actionError: { action: '接上', error: '接上失败：请求没送到 daemon' },
    })
    expect(q('#action-error')).toBeTruthy()
    expect(q('#action-error-detail'), '没有 stderr 就别给一个空折叠块').toBeNull()
  })

  it('点「知道了」交给外壳清掉（这一层不自己存状态）', () => {
    const onDismissActionError = vi.fn()
    render({
      detail: detailOf({ status: 'running' }),
      actionError: { action: '取消', error: 'x', stderr: 'Y' },
      onDismissActionError,
    })
    act(() => {
      ;(q('#action-error-dismiss') as HTMLElement).dispatchEvent(new MouseEvent('click', { bubbles: true }))
    })
    expect(onDismissActionError).toHaveBeenCalledTimes(1)
  })
})

describe('五段阶段条', () => {
  it('五段按顺序渲染，且段状态来自 lib/stages（这里只验接线）', () => {
    const envs = [
      env(1000, { event: 'job_submitted', jobId: 'job_a' }),
      env(1100, { event: 'status', jobStatus: 'syncing' }),
      env(3000, { event: 'sync_completed', mode: 'incremental' }),
      env(4000, { event: 'status', jobStatus: 'running' }),
    ]
    render({ detail: detailOf({ status: 'running' }), envelopes: envs })
    const stages = Array.from(document.querySelectorAll('#detail-stage-bar [data-stage]'))
    expect(stages.map((s) => s.getAttribute('data-stage'))).toEqual(['submit', 'sync', 'queue', 'build', 'artifact'])
    expect(stages.map((s) => s.getAttribute('data-state'))).toEqual(['done', 'done', 'done', 'current', 'pending'])
  })

  it('未知状态 ⇒ 五段全部 pending（由 stages 给出，界面不自行兜底）', () => {
    render({ detail: detailOf({ status: 'zombie' }) })
    const states = Array.from(document.querySelectorAll('#detail-stage-bar [data-stage]')).map((s) => s.getAttribute('data-state'))
    expect(states).toEqual(['pending', 'pending', 'pending', 'pending', 'pending'])
  })
})

describe('状态卡（同一时刻最多一张；没有就整卡不渲染）', () => {
  it('正常进行中 ⇒ 四张卡一张都不出现', () => {
    render({ detail: detailOf({ status: 'running' }), envelopes: [env(1000, { event: 'status', jobStatus: 'running' })] })
    for (const id of ['#card-failed', '#card-stale', '#card-queued', '#card-canceled']) expect(q(id), id).toBeNull()
  })

  it('排队中 ⇒ 位次 + 预计等待（两者都来自事件）', () => {
    render({
      detail: detailOf({ status: 'queued' }),
      envelopes: [env(1000, { event: 'queue', jobId: 'job_a', runnerQueuePosition: 2, etaSeconds: 90 })],
    })
    expect(text('#card-queued')).toContain('第 2 位')
    expect(text('#card-queued')).toContain('预计 1 分 30 秒 后开始')
    // 🔴 配色必须走 warn token 三件套（设计稿 §5.1 指定这组就是给排队卡/中断卡的）：
    // 用 `bg-amber-*` 会让同一屏上「阶段条的中断段」和这张卡成为两个不同的黄。
    expect(q('#card-queued')?.className).toContain('bg-warn-bg')
    expect(q('#card-queued')?.className).toContain('border-warn-bd')
    expect(q('#card-queued')?.className).toContain('text-warn')
    expect(q('#card-queued')?.className, '不许再用内置 amber').not.toContain('amber-')
  })

  it('排队卡拿不到位次/ETA 时不写占位行（只剩卡片本体）', () => {
    render({ detail: detailOf({ status: 'queued' }), envelopes: [] })
    expect(q('#card-queued')).toBeTruthy()
    expect(text('#card-queued')).not.toContain('预计')
    expect(text('#card-queued')).not.toContain('第 ')
  })

  it('🔴 失败诊断卡：stage/code/retryable 来自 error 事件；没有 actionHint 就**不渲染那一行**', () => {
    const err = env(5000, { event: 'error', stage: 'build', code: 'GRADLE_TASK_FAILED', message: 'compileDebugKotlin failed', retryable: false })
    render({
      detail: detailOf({ status: 'failed', exitCode: 1 }),
      envelopes: [env(1000, { event: 'status', jobStatus: 'running' }), err, env(5100, { event: 'completed', jobStatus: 'failed', exitCode: 1 })],
    })
    expect(text('#card-failed')).toContain('失败在「build」')
    expect(text('#card-failed')).toContain('GRADLE_TASK_FAILED')
    expect(text('#card-failed')).toContain('重跑不会变好')
    expect(text('#card-failed-msg')).toContain('compileDebugKotlin failed')
    expect(text('#card-failed')).not.toContain('下一步')
    // 三颗按钮：跳到错误行 / 复制摘要 / 重跑
    expect(q('#card-jump-error')).toBeTruthy()
    expect(q('#card-copy-error')).toBeTruthy()
    expect(q('#card-rerun')).toBeTruthy()
  })

  it('有 actionHint 时那一行才出现（阶段 2B 之后 meta 会写它）', () => {
    render({
      detail: detailOf({ status: 'failed', actionHint: '先修 HomeViewModel.kt:88 再重跑' }),
      envelopes: [env(1000, { event: 'error', stage: 'build', code: 'X', message: 'm', retryable: true })],
    })
    expect(text('#card-failed')).toContain('先修 HomeViewModel.kt:88 再重跑')
    expect(text('#card-failed')).toContain('可重试')
  })

  /**
   * m15：`meta.actionHint` **自带**「下一步：」前缀（`ide/hints.rs:74` 有断言钉住），
   * 界面又加了一层 ⇒ 渲染成「下一步：下一步：核对…」。
   *
   * ⚠️ 这两条必须成对：只测"带前缀的那种"的话，把界面那层前缀整个删掉也能通过——
   * 而删掉之后，不带前缀的来源（`events.rs` 里那条 `用完整 clone（去掉 --depth）`
   * 就不带）会显示成没有标签的一句话。**两种来源都要显示成设计稿那一行。**
   */
  it('🔴 m15：actionHint 自带「下一步：」时不重复前缀（服务端契约，hints.rs:74 有断言）', () => {
    render({
      detail: detailOf({ status: 'failed', actionHint: '下一步：核对工程 `.forge/config.toml` 里的 `token`' }),
      envelopes: [env(1000, { event: 'error', stage: 'submit', code: 'BAD_TOKEN', message: 'm', retryable: false })],
    })
    const body = text('#card-failed')
    expect(occurrences(body, '下一步：'), '多出来的那一份就是「下一步：下一步：…」').toBe(1)
    expect(body).toContain('核对工程 `.forge/config.toml` 里的 `token`')
    // 结构判据（与上面的文本计数互为对照）：标签元素**恰好一个**。
    expect(document.querySelectorAll('#card-failed .next-step-label')).toHaveLength(1)
  })

  it('对照：actionHint 不带前缀时界面补上（两种来源都要有那五个字）', () => {
    render({
      detail: detailOf({ status: 'failed', actionHint: '先修 HomeViewModel.kt:88 再重跑' }),
      envelopes: [env(1000, { event: 'error', stage: 'build', code: 'X', message: 'm', retryable: true })],
    })
    const body = text('#card-failed')
    expect(occurrences(body, '下一步：')).toBe(1)
    expect(body).toContain('下一步：先修 HomeViewModel.kt:88 再重跑')
  })

  it('失败卡优先于排队卡（同一时刻只出现一张，且是最该被看见的那张）', () => {
    render({
      detail: detailOf({ status: 'queued' }),
      envelopes: [env(1000, { event: 'error', stage: 'submit', code: 'BAD_TOKEN', message: 'x', retryable: false })],
    })
    expect(q('#card-failed')).toBeTruthy()
    expect(q('#card-queued')).toBeNull()
  })

  it('疑似中断（10 分钟无事件且未终态）单独一张卡，且配色与阶段条的中断段同源', () => {
    const lastEventAt = 1_000_000 - 11 * 60 * 1000
    render({ detail: detailOf({ status: 'running', lastEventAt }), envelopes: [], now: 1_000_000 })
    expect(text('#card-stale')).toContain('疑似中断')
    expect(q('#card-stale')?.className).toContain('bg-warn-bg')
    expect(q('#card-stale')?.className).not.toContain('amber-')
  })

  it('🔴 中断卡的文案走 `statusVisual`：正文不许把原始协议值拼进中文句子', () => {
    const lastEventAt = 1_000_000 - 11 * 60 * 1000
    render({ detail: detailOf({ status: 'running', lastEventAt }), envelopes: [], now: 1_000_000 })
    const body = text('#card-stale')
    expect(body, '正文要用中文 label').toContain('构建中')
    expect(body, '原始协议值（running）不许出现在中文句子里').not.toContain('running')
    // 标题与正文是两件事：标题是"我们怎么称呼这个局面"，正文是"它真实的状态"。
    expect(body, '标题仍然是「疑似中断」').toContain('疑似中断')
  })

  /**
   * 🔴 口径分歧的裁定（reviewer-web 2026-09-12）：同一条 `uncertain` 构建、同一屏，
   * 徽标写「结果未知」而这张卡标题写「疑似中断」——互相矛盾。
   * 裁定：**标题也改叫「结果未知」，但 attach / 取消两个动作保留不变**
   *（`uncertain` 恰恰是这两个动作该出场的时候，所以 `staleOf` 不动）。
   *
   * ⚠️ 这条断言特意同时钉住"标题变了"和"按钮还在"：只钉前者的话，把这张卡整个对
   * `uncertain` 关掉也能通过——而那是把裁定做成了另一个意思。
   */
  it('🔴 `uncertain`：标题叫「结果未知」不叫「疑似中断」，但两个动作都留着', () => {
    const lastEventAt = 1_000_000 - 11 * 60 * 1000
    render({
      detail: detailOf({ status: 'uncertain', lastEventAt }),
      envelopes: [env(1000, { event: 'status', jobStatus: 'uncertain' })],
      now: 1_000_000,
    })
    const card = q('#card-stale')
    expect(card, 'uncertain 仍要给这张卡（两个动作正是这时候该给的）').toBeTruthy()
    expect(text('#card-stale'), '与徽标同一口径').toContain('结果未知')
    expect(text('#card-stale'), '不许再叫「疑似中断」').not.toContain('疑似中断')
    expect(q('#card-attach'), '裁定：动作不变').toBeTruthy()
    expect(q('#card-cancel'), '裁定：动作不变').toBeTruthy()
  })

  it('已取消 ⇒ 取消卡（不是失败卡）', () => {
    render({ detail: detailOf({ status: 'canceled' }), envelopes: [env(1000, { event: 'status', jobStatus: 'canceled' })] })
    expect(q('#card-canceled')).toBeTruthy()
    expect(q('#card-failed')).toBeNull()
  })
})

describe('右侧信息栏：有就显示、没有就整卡不渲染', () => {
  it('没有产物 ⇒ 不出现产物卡；有产物 ⇒ 出现，且带下载与复制路径', () => {
    render({ detail: detailOf({ status: 'running' }) })
    expect(q('#card-artifacts')).toBeNull()

    act(() => root?.unmount())
    root = null
    container?.remove()
    render({
      detail: detailOf({ status: 'succeeded' }, [
        { event: 'artifact_completed', index: 0, name: 'app-debug.apk', bytesTransferred: 1024, mode: 'delta', sha256: 'a'.repeat(64), localPath: '/ws/app.apk' },
      ]),
    })
    expect(q('#card-artifacts')).toBeTruthy()
    expect(text('#card-artifacts')).toContain('app-debug.apk')
    expect(q('#card-artifacts .artifact-download')).toBeTruthy()
    expect(q('#card-artifacts .artifact-copy')).toBeTruthy()
  })

  it('没有 sync_completed ⇒ 不出现同步文件卡', () => {
    render({ detail: detailOf({ status: 'running' }) })
    expect(q('#card-sync-files')).toBeNull()
    act(() => root?.unmount())
    root = null
    container?.remove()
    render({
      detail: detailOf({ status: 'succeeded' }),
      envelopes: [env(3000, { event: 'sync_completed', mode: 'incremental', files: 37, bytes: 3_000_000, durationMs: 28_000, throughputBytesPerSecond: 110_000 })],
    })
    // ⚠️ M8：模式名走 `syncModeLabel`，界面显示的是「增量」而不是服务端的 `incremental`。
    expect(text('#card-sync-files')).toContain('增量')
    expect(text('#card-sync-files')).toContain('37 文件')
  })

  /**
   * m17：摘要一长（「增量 · 60 文件 / 1.1 MB · 3 秒 · 端到端有效速度 …」），
   * 标题就被挤成两行「同步 / 文件」。
   *
   * ⚠️ 下面是**布局代理判据**（jsdom 量不到宽度，与 M21 同款）：每条各对应折行的一个成因，
   * 而不是"看起来对"。最容易漏的是 `min-w-0`——**只有 `truncate` 是空的**：
   * flex 子项默认 `min-width:auto`，压不到内容宽度以下，于是它撑住、标题被挤；
   * 而"class 写了 truncate"在代码里看起来就是做过了。
   */
  it('🔴 m17：标题不被长摘要挤换行（标题 nowrap+shrink-0；摘要 min-w-0 让 truncate 真的生效）', () => {
    render({
      detail: detailOf({ status: 'succeeded' }),
      envelopes: [
        env(3000, {
          event: 'sync_completed',
          mode: 'incremental',
          files: 60,
          bytes: 1_100_000,
          durationMs: 3000,
          throughputBytesPerSecond: 366_000,
        }),
      ],
    })
    const card = q('#card-sync-files')
    expect(card).toBeTruthy()
    const title = card!.querySelector('.card-title')
    const right = card!.querySelector('.card-right')
    expect(title, '标题元素（钩子 .card-title）').toBeTruthy()
    expect(right, '摘要元素（钩子 .card-right）').toBeTruthy()
    expect(title!.className, '标题不许断行').toContain('whitespace-nowrap')
    expect(title!.className, '标题不许被摘要挤压——缺了它就会折成两行').toContain('shrink-0')
    expect(right!.className, 'truncate 没有 min-w-0 等于没写').toContain('min-w-0')
    expect(right!.className).toContain('truncate')
    // 判据的前提要真的成立：这份摘要确实长到会挤压（而不是"碰巧没触发"）
    expect(text('#card-sync-files')).toContain('端到端有效速度')
  })

  it('耗时卡只在有段时出现，且按五段图例列出', () => {
    render({ detail: detailOf({ status: 'running' }) })
    expect(q('#card-elapsed'), '一条事件都没有 ⇒ 没有段 ⇒ 不出现耗时卡').toBeNull()
    act(() => root?.unmount())
    root = null
    container?.remove()
    render({
      detail: detailOf({ status: 'running' }),
      envelopes: [
        env(1000, { event: 'job_submitted', jobId: 'job_a' }),
        env(3000, { event: 'sync_completed', mode: 'incremental' }),
        env(4000, { event: 'status', jobStatus: 'running' }),
      ],
      now: 10_000,
    })
    expect(q('#card-elapsed')).toBeTruthy()
    expect(text('#card-elapsed')).toContain('提交')
    expect(text('#card-elapsed')).toContain('构建')
  })

  /**
   * C3「本次耗时 vs 该目录平均」（设计稿 v2 `:332` 的落点）。
   *
   * 🔴 这一组同时钉**两个方向**：该说的说了、以及**不该说的一个字都不说**。
   * 后者更重要——`durCompareText` 的三条"拿不到就不说"里，最容易出错的是
   * 「样本只有 1 条」那一档（那时"平均"就是它自己，说出来必然是一句
   * 正确但零信息量的「比该目录平均快 0 秒」，还会让人以为系统真在做对比）。
   */
  describe('C3：与该目录平均比', () => {
    /** 有段的信封（复用上面那条耗时卡用例的同一份判据：有段才出现耗时卡）。 */
    const withSegs = [
      env(1000, { event: 'job_submitted', jobId: 'job_a' }),
      env(3000, { event: 'sync_completed', mode: 'incremental' }),
    ]
    // 1 分 40 秒 vs 目录平均 2 分 40 秒 ⇒ 快 1 分 0 秒
    const nums = { durationMs: 100_000, folderAvgMs: 160_000, folderAvgSamples: 3 }

    it('成功且差 ≥1 秒 ⇒ 「比该目录平均快 …」', () => {
      render({ detail: detailOf({ status: 'succeeded' }), envelopes: withSegs, now: 10_000, durCompare: nums })
      expect(text('#dur-compare')).toBe('比该目录平均快 1 分 0 秒')
      // 它必须在**耗时卡里面**（设计稿 `:332` 是那张卡的最后一行，不是独立一张卡）
      expect(text('#card-elapsed')).toContain('比该目录平均快')
    })

    it('比平均慢 ⇒ 方向不能写反', () => {
      render({
        detail: detailOf({ status: 'succeeded' }),
        envelopes: withSegs,
        now: 10_000,
        durCompare: { ...nums, durationMs: 220_000 },
      })
      expect(text('#dur-compare')).toBe('比该目录平均慢 1 分 0 秒')
    })

    it('进行中 ⇒ 只报目录平均（还没有结果可比）', () => {
      render({
        detail: detailOf({ status: 'running' }),
        envelopes: withSegs,
        now: 10_000,
        durCompare: { ...nums, durationMs: null },
      })
      expect(text('#dur-compare')).toBe('该目录平均 2 分 40 秒')
      expect(text('#dur-compare')).not.toContain('比该目录')
    })

    it('🔴 样本 < 2 ⇒ 整行不渲染（同一份 props 把样本数改成 2 就出现 —— 正对照）', () => {
      render({
        detail: detailOf({ status: 'succeeded' }),
        envelopes: withSegs,
        now: 10_000,
        durCompare: { ...nums, folderAvgSamples: 1 },
      })
      expect(q('#dur-compare'), '只有一个样本时"平均"就是它自己').toBeNull()
      act(() => root?.unmount())
      root = null
      container?.remove()
      render({
        detail: detailOf({ status: 'succeeded' }),
        envelopes: withSegs,
        now: 10_000,
        durCompare: { ...nums, folderAvgSamples: 2 },
      })
      expect(q('#dur-compare'), '正对照：别的都一样，只有样本数够了').toBeTruthy()
    })

    it('失败终态 / 取不到目录平均 / 外壳没给数 ⇒ 都不渲染', () => {
      render({
        detail: detailOf({ status: 'failed' }),
        envelopes: withSegs,
        now: 10_000,
        durCompare: nums,
      })
      expect(q('#dur-compare'), '失败构建没有"耗时"这个可比的对象').toBeNull()
      act(() => root?.unmount())
      root = null
      container?.remove()
      render({
        detail: detailOf({ status: 'succeeded' }),
        envelopes: withSegs,
        now: 10_000,
        durCompare: { durationMs: 100_000, folderAvgMs: null, folderAvgSamples: 0 },
      })
      expect(q('#dur-compare')).toBeNull()
      act(() => root?.unmount())
      root = null
      container?.remove()
      render({ detail: detailOf({ status: 'succeeded' }), envelopes: withSegs, now: 10_000 })
      expect(q('#dur-compare'), '`durCompare` 省略 = 外壳没拿到这条 job').toBeNull()
    })

    it('⚠️ 这条依赖耗时卡本身：没有任何段 ⇒ 卡片不出现 ⇒ 这一行也没有', () => {
      // 记录这个耦合（设计稿就是这么放的）。如果哪天要让它独立于段存在，
      // 受益的是"job 有平均但没有阶段事件"那一种记录——目前它不存在。
      render({ detail: detailOf({ status: 'succeeded' }), envelopes: [], now: 10_000, durCompare: nums })
      expect(q('#card-elapsed')).toBeNull()
      expect(q('#dur-compare')).toBeNull()
    })
  })

  it('环境卡：没有 runner / 网络 / 同步时只剩「记录」一行', () => {
    render({ detail: detailOf({ status: 'running' }) })
    expect(text('#card-env')).toContain('记录')
    expect(text('#card-env')).toContain('~/.forge/history/job_a')
    expect(text('#card-env')).not.toContain('runner')
  })

  it('事件卡列出时间线，并给出「查看原始事件流」入口（点了会回调外壳）', () => {
    const onToggleRaw = vi.fn()
    render({
      detail: detailOf({ status: 'succeeded' }),
      envelopes: [env(1000, { event: 'job_submitted', jobId: 'job_a', workspaceQueuePosition: 1 }), env(2000, { event: 'status', jobStatus: 'succeeded' })],
      onToggleRaw,
    })
    expect(text('#card-events')).toContain('提交')
    act(() => {
      ;(q('#open-raw') as HTMLElement).dispatchEvent(new MouseEvent('click', { bubbles: true }))
    })
    expect(onToggleRaw).toHaveBeenCalledWith(true)
  })
})

describe('原始事件流覆盖层：惰性加载 + 接线', () => {
  /** 假的 EventSource：jsdom 没有它，而 `useDiag` 在拉到全量之后会开一条尾随流。 */
  class FakeEventSource {
    url: string
    constructor(url: string) {
      this.url = url
    }
    addEventListener(): void {}
    close(): void {}
    onerror: (() => void) | null = null
  }

  const RAW = [
    JSON.stringify({ localSeq: 1, recvAtMs: 1, invocationId: 's', event: { event: 'job_submitted', jobId: 'job_a' } }),
    JSON.stringify({ localSeq: 2, recvAtMs: 2, invocationId: 's', event: { event: 'status', jobId: 'job_a', jobStatus: 'succeeded' } }),
  ].join('\n')

  async function flush(): Promise<void> {
    await act(async () => {
      await new Promise((r) => setTimeout(r, 30))
    })
  }

  it('🔴 没打开时不拉全量（78k 行的代价只在打开时才付）', async () => {
    const fetchMock = vi.fn(async (_input: RequestInfo | URL) => new Response(RAW, { status: 200 }))
    vi.stubGlobal('fetch', fetchMock)
    render({ rawOpen: false })
    await flush()
    expect(fetchMock.mock.calls.map(([u]) => String(u)).filter((u) => u.includes('/events/raw'))).toHaveLength(0)
    expect(q('#raw-overlay')).toBeNull()
  })

  it('打开 ⇒ 拉一次全量、覆盖层出现；点「返回详情」回调外壳置回 false', async () => {
    vi.stubGlobal('EventSource', FakeEventSource)
    const fetchMock = vi.fn(async (_input: RequestInfo | URL) => new Response(RAW, { status: 200 }))
    vi.stubGlobal('fetch', fetchMock)
    const onToggleRaw = vi.fn()
    render({ rawOpen: true, onToggleRaw })
    await flush()
    expect(fetchMock.mock.calls.map(([u]) => String(u)).filter((u) => u.includes('/events/raw'))).toHaveLength(1)
    expect(q('#raw-overlay'), '覆盖层必须真的挂出来').toBeTruthy()
    expect(document.querySelectorAll('[data-raw-row]').length).toBe(2)
    act(() => {
      ;(q('#raw-close') as HTMLElement).dispatchEvent(new MouseEvent('click', { bubbles: true }))
    })
    expect(onToggleRaw).toHaveBeenCalledWith(false)
  })
})

/**
 * 🔴 两处「状态/产物冻结在拉取那一刻」的缺陷（2026-09-12，**真实构建实测复现**后修的）。
 *
 * 根因是同一个：`useJobDetail` 是一次性拉取、**没有轮询** ⇒ `detail.meta.status` 与
 * `detail.artifacts` 都只是"选中那一刻"的**快照**。而它们该跟着**事件流**走。
 *
 * 复现方式（两轮都挂在构建进行中，等它跑完）：
 *   t=0~398s  状态徽标=构建中 · 实时接收中=有 · 产物卡=空
 *   t=400s    服务端报成功、真拉到 200.1 MiB 产物
 *   ⇒ 修之前：徽标变了（那处已修），**「实时接收中…」仍挂着、产物卡仍是空的**，
 *     而同一屏的耗时条已经写着「拉产物」——自相矛盾。修之后两者都跟上。
 */
describe('🔴 状态与产物必须跟着事件流走，不能冻结在拉取那一刻', () => {
  it('① 终态之后「实时接收中…」必须消失（meta 快照仍停在 running）', () => {
    // ⚠️ 日志必须**挂载前**就有内容：`#log-live` 的条件是 `live && buffer.lines.length > 0`，
    // 而这里的 `makeLog` 是测试替身（`version` 是常量 0），挂载后再 enqueue **不会**触发重渲
    // ——那样写出来的"没指示器"是替身的性质，不是被测代码的性质。
    // 第一屏：还在跑 ⇒ 指示器在（正对照——否则下面那条可能是"指示器压根没实现"而假绿）
    render({
      detail: detailOf({ status: 'running' }),
      envelopes: [env(1000, { event: 'status', jobStatus: 'running' })],
      log: makeLog(['line 1']),
    })
    expect(q('#log-live'), '正对照：构建中且有日志行，指示器必须在').toBeTruthy()

    act(() => root?.unmount())
    root = null
    container?.remove()
    // 第二屏：**meta 一个字都没变**（它就是选中那一刻的快照），事件流已经到终态。
    render({
      detail: detailOf({ status: 'running' }),
      envelopes: [
        env(1000, { event: 'status', jobStatus: 'running' }),
        env(2000, { event: 'completed', jobStatus: 'succeeded', exitCode: 0 }),
      ],
      log: makeLog(['line 1']),
    })
    expect(q('#log-live'), '构建已经成功，指示器必须消失——读 meta 快照的话它会永远挂着').toBeNull()
  })

  it('② 产物只从事件流来：meta.artifacts 为空也要出现产物卡，且与耗时条自洽', () => {
    render({
      detail: detailOf({ status: 'succeeded' }), // ⚠️ 快照里**没有**产物（选中时还没拉完）
      envelopes: [
        env(1000, { event: 'artifact_started' }),
        env(3000, {
          event: 'artifact_completed',
          index: 7,
          name: 'app-debug.apk',
          bytesTransferred: 2048,
          mode: 'delta',
          localPath: '/ws/app-debug.apk',
        }),
      ],
    })
    expect(q('#card-artifacts'), '产物只在事件流里 ⇒ 产物卡必须渲染出来').toBeTruthy()
    expect(text('#card-artifacts')).toContain('app-debug.apk')
    // 🔴 这一条是「矛盾」本身：耗时条上的「拉产物」是从事件流算的，产物卡也必须是。
    expect(text('#card-elapsed'), '对照：耗时条上确实有「拉产物」段').toContain('拉产物')
  })

  /**
   * ③ 阶段条也吃 `JobDetail` 那个 `status`（reviewer-web 指出这一格**当时没有任何守卫**：
   * 退回快照 0 红 —— 一条已经成功的构建会显示"阶段条没走完 + 徽标还在脉冲"，531 条全绿看不见）。
   */
  it('③ 阶段条按事件流落到终态：meta 说 running，五段仍必须全 done', () => {
    render({
      detail: detailOf({ status: 'running' }),
      envelopes: [
        env(1000, { event: 'job_submitted', jobId: 'job_a' }),
        env(1100, { event: 'status', jobStatus: 'syncing' }),
        env(2000, { event: 'sync_completed', mode: 'incremental' }),
        env(3000, { event: 'status', jobStatus: 'running' }),
        env(4000, { event: 'artifact_started' }),
        env(6000, { event: 'artifact_completed', index: 0, name: 'x.apk' }),
        env(7000, { event: 'completed', jobStatus: 'succeeded', exitCode: 0 }),
      ],
    })
    const states = Array.from(document.querySelectorAll('#detail-stage-bar [data-stage]')).map((s) => s.getAttribute('data-state'))
    // 读 meta 快照（running）的话会停在构建段：['done','done','done','current','pending']。
    expect(states, '五段必须全部 done').toEqual(['done', 'done', 'done', 'done', 'done'])
  })

  /**
   * ④ 状态卡同理（reviewer-web 要求的"状态卡也随之更新"）。
   *
   * ⚠️ 用它给的原场景（meta=running + 事件=succeeded）**看不出差别**——那两种情况下
   * 四张卡都不出现，断言会是一条恒真式。所以换成**能观察到差别**的那一个方向：
   * 快照停在 `queued`、事件流已经到 `running` ⇒ 排队卡必须撤掉，
   * 否则界面会一直说"第 2 位 · 预计 1 分 30 秒后开始"，而它早就在构建了。
   *（反方向同理可测：快照 running + 事件 canceled ⇒ 取消卡必须出现。）
   */
  it('④ 状态卡按事件流更新：已经在跑了，排队卡必须撤掉', () => {
    render({
      detail: detailOf({ status: 'queued' }),
      envelopes: [
        env(1000, { event: 'queue', jobId: 'job_a', runnerQueuePosition: 2, etaSeconds: 90 }),
        env(2000, { event: 'status', jobStatus: 'running' }),
      ],
    })
    expect(q('#card-queued'), '快照说排队、事件流说在跑 ⇒ 不许再显示排队卡').toBeNull()
  })

  /**
   * ⑤ 「疑似中断」这条**也必须**用事件流的状态判（reviewer-web 问的 (b) 在这一格上真的存在）。
   *
   * `isStale` 的第一句是"终态不判中断"，而它读的是**你传进去的那份状态**：
   * 传 `meta` 快照的话，一条**已经成功**的构建在页面开着 10 分钟后会满足
   * "非终态 + 最后事件很久以前" ⇒ 长出这张卡，文案还写着「状态仍是「succeeded」」。
   * 2026-09-12 先写成探针跑了一遍：**修之前它确实是红的**（`#card-stale` 真的渲染出来了）。
   */
  it('⑤ 构建已经成功、页面开着过了 10 分钟 ⇒ 不许长出「疑似中断」卡', () => {
    render({
      detail: detailOf({ status: 'running', lastEventAt: 1 }),
      envelopes: [
        env(1000, { event: 'status', jobStatus: 'running' }),
        env(2000, { event: 'completed', jobStatus: 'succeeded', exitCode: 0 }),
      ],
      now: 20 * 60_000,
    })
    expect(q('#card-stale'), '已成功的构建不该出现「疑似中断」卡').toBeNull()
  })

  it('② 并集：快照里有、事件流里没有的那条**不许丢**（events.ndjson 会截头）', () => {
    render({
      detail: detailOf({ status: 'succeeded' }, [
        { event: 'artifact_completed', index: 1, name: 'old.apk', bytesTransferred: 10, mode: 'full' },
      ]),
      envelopes: [
        env(3000, { event: 'artifact_completed', index: 2, name: 'new.apk', bytesTransferred: 20, mode: 'full' }),
      ],
    })
    const names = Array.from(document.querySelectorAll('#card-artifacts .font-mono')).map((n) => n.textContent)
    expect(names.join(' ')).toContain('old.apk')
    expect(names.join(' ')).toContain('new.apk')
  })
})

describe('M16「发起中…」与 B3/B4「写按钮禁用」', () => {
  it('🔴 rerunPending ⇒ 头部与失败卡的「重跑」都禁用并显示「发起中…」', () => {
    render({ detail: detailOf({ status: 'running' }), rerunPending: true })
    const head = q('#rerun-btn') as HTMLButtonElement
    expect(head.textContent, '文案换成「发起中…」').toContain('发起中')
    expect(head.disabled).toBe(true)

    act(() => root?.unmount())
    root = null
    container?.remove()
    render({
      detail: detailOf({ status: 'failed' }),
      envelopes: [env(1000, { event: 'error', stage: 'build', code: 'X', message: 'm', retryable: false })],
      rerunPending: true,
    })
    const card = q('#card-rerun') as HTMLButtonElement
    expect(card.textContent).toContain('发起中')
    expect(card.disabled).toBe(true)
  })

  it('🔴 writesDisabled ⇒ 取消 / 重跑 / 改命令重跑 三个写按钮全禁用，且 title 用 writeBlockReason', () => {
    render({ detail: detailOf({ status: 'running' }), writesDisabled: true, writeBlockReason: '与本机 forge 失去连接' })
    for (const sel of ['#rerun-btn', '#detail-custom-rerun', '#detail-cancel']) {
      const b = q(sel) as HTMLButtonElement
      expect(b, `${sel} 应存在`).toBeTruthy()
      expect(b.disabled, `${sel} 该被禁用`).toBe(true)
      expect(b.getAttribute('title'), `${sel} 的 title 该说明原因`).toContain('与本机 forge 失去连接')
    }
  })

  it('🔴「上报诊断报告」不随写闸禁用（只读操作，daemon 断了正是最需要它的时候）', () => {
    // 设计稿 §11.1：失败卡上的入口。它读本机日志、走 manager 的 `/v1/reports`，
    // 与"本机 daemon 通不通"无关——跟着写闸一起关掉，会让"daemon 断了正需要求救"
    // 那一刻反而没有求救入口。这一条与上一条**方向相反**，两条一起才判得出来。
    const onOpenDiag = vi.fn()
    render({
      detail: detailOf({ status: 'failed' }),
      envelopes: [env(1000, { event: 'error', stage: 'build', code: 'X', message: 'm', retryable: false })],
      writesDisabled: true,
      writeBlockReason: '与本机 forge 失去连接',
      onOpenDiag,
    })
    const btn = q('#card-report') as HTMLButtonElement
    expect(btn, '失败卡上要有「上报诊断报告」').toBeTruthy()
    expect(btn.disabled, '只读操作不该被写闸关掉').toBe(false)
    act(() => btn.dispatchEvent(new MouseEvent('click', { bubbles: true })))
    expect(onOpenDiag).toHaveBeenCalledTimes(1)
  })

  it('🔴 疑似中断卡的 attach 与取消也被禁用（B3 是"所有写操作"，不是只禁头部那几个）', () => {
    render({
      detail: detailOf({ status: 'running', lastEventAtMs: 1 }),
      now: 20 * 60_000,
      writesDisabled: true,
      writeBlockReason: '与本机 forge 失去连接',
    })
    expect(q('#card-stale'), '前置：这张卡该出现').toBeTruthy()
    expect((q('#card-attach') as HTMLButtonElement).disabled, 'attach 也是写操作').toBe(true)
    expect((q('#card-cancel') as HTMLButtonElement).disabled).toBe(true)
  })

  it('🔴 正对照：只读按钮**不许**被一起禁掉（防"整页一刀切禁用"那种更笨的实现）', () => {
    render({ detail: detailOf({ status: 'running', command: ['./gw', 'help'] }), writesDisabled: true, writeBlockReason: '断开' })
    expect((q('#detail-copy-link') as HTMLButtonElement).disabled, '复制链接是只读').toBe(false)
    expect((q('#detail-copy-cmd') as HTMLButtonElement).disabled, '复制命令是只读').toBe(false)
    expect(q('#open-raw'), '查看原始事件流是只读').toBeTruthy()
    expect((q('#open-raw') as HTMLButtonElement).disabled).toBe(false)
  })
})

describe('🔴 跨组件的「跳到错误行」信号真的接通了', () => {
  it('失败卡上的按钮 → LogPane 的跳转（这里用"已加载日志里没有错误行"这条提示来观察它真的执行了）', () => {
    render({
      detail: detailOf({ status: 'failed' }),
      envelopes: [env(1000, { event: 'error', stage: 'build', code: 'X', message: 'm', retryable: false })],
    })
    expect(q('#log-jump-hint'), '还没点之前不该有提示').toBeNull()
    act(() => {
      ;(q('#card-jump-error') as HTMLElement).dispatchEvent(new MouseEvent('click', { bubbles: true }))
    })
    expect(text('#log-jump-hint'), '点完必须真的走了一次跳转逻辑（缓冲为空 ⇒ 走"没有错误行"分支）').toContain('已加载的日志里没有错误行')
    expect(text('#log-jump-hint')).toContain('/ws/build.log')
  })
})

/**
 * 🔴 详情头部的取消入口（阶段 3 收尾补的产品缺口）。
 *
 * 设计稿把取消只放在「排队卡」和「疑似中断卡」上，于是**正常在跑的构建没有取消入口**
 * ——而那恰恰是最常见的那句"我想取消"。头部是**位置稳定**的那一处（卡片会随状态换形态），
 * 所以这一条覆盖的是"**卡片一个都不出现的时候，取消入口还在不在**"。
 *
 * ⚠️ 与卡片那个按钮共用同一个组件（`CancelButton`），`id` 不同：
 * 排队时两者**同屏共存**，同 id 会让 `querySelector` 拿到不确定的那一个。
 */
describe('头部的取消入口', () => {
  it('🔴 正常进行中：四张卡一张都不出现，但头部**有**取消入口（这就是那个缺口）', () => {
    render({ detail: detailOf({ status: 'running' }) })
    for (const id of ['#card-failed', '#card-stale', '#card-queued', '#card-canceled']) expect(q(id), id).toBeNull()
    const btn = q('#detail-cancel') as HTMLButtonElement | null
    expect(btn, '正常在跑的构建必须有取消入口——它是当前唯一的那个').toBeTruthy()
    expect(btn?.textContent).toBe('取消构建')
    expect(btn?.disabled).toBe(false)
  })

  it('点它真的把请求交出去（负载性：不是个摆设）', () => {
    const onCancel = vi.fn()
    render({ detail: detailOf({ status: 'running' }), onCancel })
    act(() => {
      ;(q('#detail-cancel') as HTMLElement).dispatchEvent(new MouseEvent('click', { bubbles: true }))
    })
    expect(onCancel, '点了必须真的走一次取消流程').toHaveBeenCalledTimes(1)
  })

  it('🔴 已经有结论的构建不给取消入口（`succeeded` / `failed` / `canceled`）', () => {
    for (const s of ['succeeded', 'failed', 'canceled']) {
      act(() => root?.unmount())
      root = null
      container?.remove()
      render({ detail: detailOf({ status: s }) })
      expect(q('#detail-cancel'), `status=${s} 不该有取消入口`).toBeNull()
    }
  })

  it('🔴 `uncertain`（结果未知）也没有取消入口——它比 `TERMINAL` 多出来的那一个', () => {
    // manager 已经说过"结果未知"，再让他取消没有意义。这条正是 F3 那一类 bug 的边界：
    // 拿 `TERMINAL`（4 个值）当守卫会在这里给出一个多余的按钮。
    //
    // ⚠️ **这一条是唯一承重的**（2026-09-12 mutation 实测）：把守卫退回 `TERMINAL` 时，
    // 这一整批 7 条只有它变红（4×succeeded/failed/canceled 与 running 那几条都照样通过）。
    // 换个说法：**删掉/放宽这一条，`CONCLUDED_STATUSES` 那个多出来的 `uncertain` 就没有
    // 任何东西在守了**——而它正是 F3 修掉的那个真 bug。所以名字里写明判据，
    // 不要只把理由写在旁边（改测试的人会看到名字，不一定读到注释）。
    render({ detail: detailOf({ status: 'uncertain' }), envelopes: [env(1000, { event: 'status', jobStatus: 'uncertain' })] })
    expect(q('#detail-cancel')).toBeNull()
  })

  it('状态来自事件流：meta 快照说 running，事件流说到终态了 ⇒ 取消入口要消失', () => {
    // `useJobDetail` 是一次性拉取（没有轮询），只看 meta 的话终态到了按钮也不会撤。
    render({
      detail: detailOf({ status: 'running' }),
      envelopes: [env(1000, { event: 'status', jobStatus: 'running' }), env(2000, { event: 'completed', jobStatus: 'succeeded', exitCode: 0 })],
    })
    expect(q('#detail-cancel'), '事件流已经终态，取消入口必须撤掉').toBeNull()
  })

  it('「取消中…」禁用；超过 30 秒未确认 ⇒ 恢复可点（"还在处理"与"石沉大海"要能区分）', () => {
    render({ detail: detailOf({ status: 'running' }), cancelPending: true })
    const btn = q('#detail-cancel') as HTMLButtonElement
    expect(btn.textContent).toBe('取消中…')
    expect(btn.disabled).toBe(true)

    act(() => root?.unmount())
    root = null
    container?.remove()
    render({ detail: detailOf({ status: 'running' }), cancelUnconfirmed: true })
    const again = q('#detail-cancel') as HTMLButtonElement
    expect(again.textContent, '超时不是失败：文案回到可点的那个').toBe('取消构建')
    expect(again.disabled, '必须能重试，不能永远禁用').toBe(false)
  })

  it('同屏共存时两个取消按钮的 id 不同（排队中：卡片一个 + 头部一个）', () => {
    render({ detail: detailOf({ status: 'queued' }), envelopes: [env(1000, { event: 'queue', jobId: 'job_a', runnerQueuePosition: 2, etaSeconds: 90 })] })
    expect(document.querySelectorAll('#card-cancel').length, '卡片那个').toBe(1)
    expect(document.querySelectorAll('#detail-cancel').length, '头部那个').toBe(1)
  })
})

/**
 * 详情头「⋯」菜单（「管理构建历史」MVP v1）：复制 jobId / 删除这条记录…
 *
 * ⚠️ 打开方式同 `Sidebar.test.tsx` 那条纪律——radix `DropdownMenuTrigger` 绑在
 * `onPointerDown`/`onKeyDown`，不是 `onClick`，键盘 Enter 是 jsdom 下最稳的打开方式。
 */
describe('详情头「⋯」菜单', () => {
  const $$ = (sel: string): HTMLElement[] => Array.from(document.querySelectorAll(sel))

  function openMenu(): void {
    const trigger = q('button[title="更多操作"]') as HTMLElement
    act(() => trigger.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true })))
  }

  it('运行中的记录：删除项被禁用，title 说明原因', () => {
    render({ detail: detailOf({ status: 'running' }) })
    openMenu()
    const item = $$('[data-slot="dropdown-menu-item"]').find((e) => e.textContent?.includes('删除这条记录'))
    expect(item, '菜单项必须真的渲染出来').toBeTruthy()
    expect(item?.getAttribute('data-disabled')).not.toBeNull()
    expect(item?.getAttribute('title')).toBe('还在进行中，先取消再删')
  })

  it('已终态的记录：删除项可点，选中后调用 onDeleteJob', () => {
    const onDeleteJob = vi.fn()
    render({ detail: detailOf({ status: 'succeeded' }), onDeleteJob })
    openMenu()
    const item = $$('[data-slot="dropdown-menu-item"]').find((e) => e.textContent?.includes('删除这条记录'))
    expect(item?.getAttribute('data-disabled')).toBeNull()
    act(() => item?.dispatchEvent(new MouseEvent('click', { bubbles: true })))
    expect(onDeleteJob).toHaveBeenCalledTimes(1)
  })

  it('「复制 jobId」菜单项存在', () => {
    render({ detail: detailOf({ status: 'succeeded' }) })
    openMenu()
    expect($$('[data-slot="dropdown-menu-item"]').some((e) => e.textContent?.includes('复制 jobId'))).toBe(true)
  })
})
