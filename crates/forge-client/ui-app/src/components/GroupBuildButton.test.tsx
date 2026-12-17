import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { GroupBuildButton } from '@/components/GroupBuildButton'
import type { ConfirmOptions } from '@/components/Feedback'
import type { Job } from '@/lib/types'

/**
 * 「按工作目录发起构建」按钮的两条**异步时序**判据。
 *
 * 来源：Rust 侧 `page_group_build_picks_newest_with_command_and_sends_csrf` 里那四条
 * 断言中的后两条（当时靠一段注入 `window.__forgeConfirm` 的 JS harness 跑）：
 *   `DOUBLE-CLICK-OK`      防重标志位必须在 `await` **之前**置位（自定义 modal 是异步的，
 *                          确认框展示期间的第二次点击会重新进事件循环）
 *   `CANCEL-REUSABLE-OK`   取消后按钮必须还能用（复位放 `finally`，不能只在成功路径复位）
 * 「选源」由 `lib/status.test.ts` 的 `pickRerunSource` 覆盖，「CSRF 头」由
 * `lib/api.test.ts` 的 `postRerun` 覆盖——四条一一对应，没有留下没被测的那一条。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

const JOB: Job = { id: 'job_a', command: ['forge', 'run', './gradlew', ':app:build'], startedAt: 1 }

let container: HTMLDivElement | null = null
let root: Root | null = null
/** 当前测试里还挂着的确认框——`afterEach` 必须把它答掉，见下。 */
let pendingAnswer: ((ok: boolean) => void) | null = null

afterEach(() => {
  // 🔴 必须把未决的确认框答掉再收尾：`groupBuildInflight` 是**模块级**标志位
  // （防重就靠它，见 GroupBuildButton.tsx 的注释），而它只在 `finally` 里复位。
  // 一个测试若在"确认框还开着"的状态下结束，标志位会**跨测试泄漏**，
  // 下一个测试的第一次点击就被当成重复点击直接吞掉——现象是"按钮点了没反应"，
  // 而根因在上一个测试里（这一条是实测踩出来的，不是设想）。
  pendingAnswer?.(false)
  pendingAnswer = null
  act(() => root?.unmount())
  act(() => {})
  container?.remove()
  root = null
  container = null
  vi.unstubAllGlobals()
})

/** 可手动 resolve 的确认框桩（替代旧页面注入的 `window.__forgeConfirm`）。 */
function deferredConfirm() {
  const calls: ConfirmOptions[] = []
  let resolve: ((ok: boolean) => void) | null = null
  const ask = (opts: ConfirmOptions) => {
    calls.push(opts)
    return new Promise<boolean>((r) => {
      resolve = r
      pendingAnswer = r
    })
  }
  return {
    ask,
    calls,
    answer(ok: boolean) {
      resolve?.(ok)
      resolve = null
      pendingAnswer = null
    },
  }
}

function mount(ask: ReturnType<typeof deferredConfirm>['ask']) {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() =>
    root?.render(<GroupBuildButton src={JOB} cwd="/ws/app" ask={ask} toast={() => {}} refreshJobs={() => {}} />),
  )
}

/** 两个按钮（模拟侧栏里两个工作目录各一个按钮，它们共享同一个模块级防重标志位）。 */
function mountTwo(ask: ReturnType<typeof deferredConfirm>['ask']) {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() =>
    root?.render(
      <>
        <GroupBuildButton src={JOB} cwd="/ws/app" ask={ask} toast={() => {}} refreshJobs={() => {}} />
        <GroupBuildButton src={JOB} cwd="/ws/other" ask={ask} toast={() => {}} refreshJobs={() => {}} />
      </>,
    ),
  )
}

/** 每次点击前重新取：按钮在挂载后才存在（挂载返回的是容器，不是元素）。 */
function button(): HTMLButtonElement {
  const el = container?.querySelector('button')
  if (!el) throw new Error('没有渲染出按钮')
  return el as HTMLButtonElement
}

/** 原生点击（React 的事件在容器上委托，dispatchEvent 能触发）。 */
function clickAll() {
  // 🔴 两次点击必须在**同一个 act** 里：`act()` 结束才提交 React 的状态更新，所以中途
  //    `disabled` 属性还没落到 DOM 上。这正是真实双击的形状——也正因为如此，
  //    如果两次点击之间让 React 提交一次（`await settle()`），`disabled` 就会**替**
  //    防重标志位把第二次点击挡住，测试于是对"标志位设在 await 之后"这个错误实现**永远绿**
  //    （§107 同款：被 mutate 的检查点有一个功能重叠的邻居把它顶了）。
  const btn = button()
  act(() => {
    btn.dispatchEvent(new MouseEvent('click', { bubbles: true }))
    btn.dispatchEvent(new MouseEvent('click', { bubbles: true }))
  })
}

/** 单个点击（并让 React 提交）。 */
function click() {
  const btn = button()
  act(() => {
    btn.dispatchEvent(new MouseEvent('click', { bubbles: true }))
  })
}

/** 让 async 处理链路（await → finally → setState）走完。 */
async function settle() {
  await act(async () => {
    await new Promise((r) => setTimeout(r, 0))
  })
}

describe('GroupBuildButton', () => {
  it('🔴 防重（同一时刻的双击，DOM 的 disabled 还没生效）：只问一次、只发一次', async () => {
    const c = deferredConfirm()
    const fetchMock = vi.fn(async () => new Response('{"ok":true}', { status: 200 }))
    vi.stubGlobal('fetch', fetchMock)
    mount(c.ask)
    await settle()

    clickAll() // 两次点击在同一个 act 里 —— disabled 属性此刻还来不及生效
    await settle()
    expect(c.calls.length).toBe(1)
    expect(fetchMock).not.toHaveBeenCalled()
  })

  it('🔴 防重（两个不同的按钮共享同一个模块级标志位）：第二个按钮点不动', async () => {
    // 真实场景：侧栏里多个工作目录各有一个「↻ 上次命令」按钮，共享同一个防重标志位。
    // 第二条路径**不经过 disabled**（另一个按钮没被禁用它自己），所以它测的确实是标志位。
    const c = deferredConfirm()
    const fetchMock = vi.fn(async () => new Response('{"ok":true}', { status: 200 }))
    vi.stubGlobal('fetch', fetchMock)
    mountTwo(c.ask)
    await settle()

    const btns = container?.querySelectorAll('button') as NodeListOf<HTMLButtonElement>
    expect(btns.length).toBe(2)
    act(() => {
      btns[0].dispatchEvent(new MouseEvent('click', { bubbles: true }))
    })
    await settle()
    expect(c.calls.length).toBe(1)

    act(() => {
      btns[1].dispatchEvent(new MouseEvent('click', { bubbles: true }))
    })
    await settle()
    expect(c.calls.length).toBe(1) // 第二个按钮被模块标志位挡住
    expect(fetchMock).not.toHaveBeenCalled()
  })

  it('🔴 取消后可复用：取消不发起请求，且按钮下一次点击仍然能走通', async () => {
    const c = deferredConfirm()
    const fetchMock = vi.fn(async () => new Response('{"ok":true}', { status: 200 }))
    vi.stubGlobal('fetch', fetchMock)
    mount(c.ask)
    await settle()

    click()
    await settle()
    expect(c.calls.length).toBe(1)
    c.answer(false)
    await settle()
    expect(fetchMock).not.toHaveBeenCalled()

    // 取消之后必须还能再来一次（复位只在成功路径复位 = 用户取消一次按钮永久废掉）。
    click()
    await settle()
    expect(c.calls.length).toBe(2)
    c.answer(true)
    await settle()
    expect(fetchMock).toHaveBeenCalledTimes(1)
    const [url, init] = fetchMock.mock.calls[0] as unknown as [string, RequestInit]
    expect(url).toBe('/api/jobs/job_a/rerun')
    expect(init.method).toBe('POST')
    expect((init.headers as Record<string, string>)['X-Forge-UI']).toBe('1')
  })

  it('确认文案里带原命令与目录（用户要能看清这次会跑什么）', async () => {
    const c = deferredConfirm()
    mount(c.ask)
    await settle()
    click()
    await settle()
    expect(c.calls.length).toBe(1)
    expect(c.calls[0].message).toContain('/ws/app')
    expect(c.calls[0].message).toContain('./gradlew :app:build')
    expect(c.calls[0].confirmLabel).toBe('确认发起')
  })
})

/**
 * 失败理由**不在组件里写死**（2026-09-12 修的真缺陷）。
 *
 * 起因为是同一个 409 在服务端有**三句不同**的可读话（cwd 被删/移走、`meta` 没有可用的 cwd、
 * `meta` 没有可重跑的命令），而组件原来按状态码写死只覆盖了最后一种 ⇒ 撞上前两种的用户
 * 会拿到**一个错的理由**（§㉞：说了但说错了比不说糟——他会照着错的指引去查）。
 *
 * ⚠️ 三条断言里第一条是**防回归**的：它同时钉住"服务端那句要透出来"和
 * "不许再写死那句 command 文案"，只钉一半的话，把两者同时改回硬编码仍然能通过。
 */
describe('失败理由：原样来自服务端（不许按状态码写死）', () => {
  function mountCapturing(ask: ReturnType<typeof deferredConfirm>['ask'], toasts: string[]): void {
    container = document.createElement('div')
    document.body.appendChild(container)
    root = createRoot(container)
    act(() =>
      root?.render(
        <GroupBuildButton
          src={JOB}
          cwd="/ws/app"
          ask={ask}
          toast={(t: string) => toasts.push(t)}
          refreshJobs={() => {}}
        />,
      ),
    )
  }

  async function runRerun(body: string, status: number, toasts: string[]): Promise<void> {
    vi.stubGlobal('fetch', vi.fn(async () => new Response(body, { status })))
    const c = deferredConfirm()
    mountCapturing(c.ask, toasts)
    click()
    await act(async () => {
      c.answer(true)
    })
    await settle()
  }

  it('🔴 409（cwd 被删/移走那格）：服务端那句必须透出来，且不许再冒"没有可重跑的 command"', async () => {
    const toasts: string[] = []
    await runRerun(
      '工作目录不存在或不是一个目录：/ws/gone（这条历史记录的工作目录已被删除或移动，无法重跑）',
      409,
      toasts,
    )
    const shown = toasts.join('｜')
    expect(shown, '服务端那句要原样出来').toContain('无法重跑')
    expect(shown, '不许把它说成"没有可重跑的 command"——那是另一种 409 的理由').not.toContain('没有可重跑的 command')
  })

  it('对照：另一种 409（真的没有可重跑的命令）⇒ 显示的仍是服务端那句', async () => {
    const toasts: string[] = []
    await runRerun('meta 里没有可重跑的命令（这条记录既没有 forgeArgv 也没有 command）', 409, toasts)
    expect(toasts.join('｜')).toContain('没有可重跑的命令')
  })

  /**
   * 🔴 **JSON 体的那一档**——这条是 dev-client 指出后补的，也是我第一版漏掉的那层：
   * `spawn` 层（`CwdMissing` 就在这一档、正是"cwd 被删"最该给对理由的那个）失败体是 **JSON**，
   * 而另两档是**纯文本**。只按 `text()` 取 ⇒ 会把 `{"ok":false,…}` 原样贴给用户
   * （我第一版就是这样：**修好了"错的理由"，同时引入"原始 JSON 当人话"**）。
   * ⚠️ 我原来那三条用例**全用纯文本体**，所以结构上抓不到它——这条补的正是那个形状。
   */
  it('🔴 JSON 体的那档（CwdMissing）⇒ 显示**里面那句话**，不是原始 JSON', async () => {
    const toasts: string[] = []
    await runRerun(
      JSON.stringify({
        ok: false,
        error: '工作目录不存在或不是一个目录：/ws/gone（这条历史记录的工作目录已被删除或移动，无法重跑）',
        exitCode: 1,
        stderr: '',
      }),
      409,
      toasts,
    )
    const shown = toasts.join('｜')
    expect(shown, '要取出 error 那句').toContain('无法重跑')
    expect(shown, '不许把原始 JSON 当人话贴出来').not.toContain('{"ok"')
    expect(shown, '也不该把 exitCode 这类机器字段甩给用户').not.toContain('exitCode')
  })

  it('空体失败 ⇒ 退化成 `HTTP <状态码>`，**不是空 toast**', async () => {
    const toasts: string[] = []
    await runRerun('', 500, toasts)
    expect(toasts.join('｜'), '不能空着（空 toast 与"没反应"同形）').toContain('HTTP 500')
  })
})
