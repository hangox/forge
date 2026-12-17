import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { NewBuildDialog } from './NewBuildDialog'

/**
 * 发起构建对话框（只测表单本身；提交后的乐观插入在 `App.test.tsx`）。
 *
 * 判据一律用**与文案/配色无关的钩子**（`data-cwd` / `data-task` / `data-blocked` / 各 id），
 * 不整句 `textContent` 比对——不然"改了句话"和"功能坏了"在失败信息里长得一样。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

const CWDS = [
  { cwd: '/ws/a', project: 'demo' },
  { cwd: '/ws/b', project: 'other' },
]
// 真实形状：`meta.command` 是远端命令（不含 `forge run`）
const HISTORY = [
  { id: 'j2', command: ['./gradlew', 'assembleA'], status: 'succeeded', startedAt: Date.now() - 60_000 },
  { id: 'j1', command: ['./gradlew', 'test'], status: 'failed', startedAt: Date.now() - 120_000 },
]

let container: HTMLDivElement | null = null
let root: Root | null = null
/** 最近一次 `render()` 用的 props（`rerender()` 以它为底）。 */
let props: Parameters<typeof NewBuildDialog>[0]

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
  vi.unstubAllGlobals()
})

function render(over: Partial<Parameters<typeof NewBuildDialog>[0]> = {}): {
  onSubmit: ReturnType<typeof vi.fn>
  onClose: ReturnType<typeof vi.fn>
} {
  const onSubmit = vi.fn()
  const onClose = vi.fn()
  props = { open: true, onClose, cwds: CWDS, defaultCwd: '/ws/a', historyOf: () => HISTORY, submitting: false, submitError: null, onSubmit }
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(<NewBuildDialog {...props} {...over} />)
  })
  return { onSubmit, onClose }
}

/**
 * 同 root 重渲染（**不是**重新挂载）。
 *
 * 🔴 存在的理由：有几条行为只在"组件还活着、props 变了"时才有判别力——
 * 例如 M14 的"用户手改过就不再被预填覆盖"，重新挂载会把 `touchedCmdRef` 清掉，
 * 于是**一个没有守卫的实现也能通过**（这类测试要的是"轮询来了之后"）。
 */
function rerender(over: Partial<Parameters<typeof NewBuildDialog>[0]> = {}): void {
  act(() => {
    root?.render(<NewBuildDialog {...props} {...over} />)
  })
}

const $ = (sel: string): HTMLElement | null => document.querySelector(sel)
const $$ = (sel: string): HTMLElement[] => Array.from(document.querySelectorAll(sel))
const click = (sel: string): void => {
  const el = $(sel)
  if (!el) throw new Error(`找不到 ${sel}`)
  act(() => {
    el.dispatchEvent(new MouseEvent('click', { bubbles: true }))
  })
}
function type(sel: string, value: string): void {
  const el = $(sel) as HTMLInputElement
  if (!el) throw new Error(`找不到 ${sel}`)
  act(() => {
    const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value')?.set
    setter?.call(el, value)
    el.dispatchEvent(new Event('input', { bubbles: true }))
  })
}
const submitBtn = (): HTMLButtonElement => $('#new-build-submit') as HTMLButtonElement

describe('工作目录与方式', () => {
  it('默认选中传进来的目录，且目录 chips 用 aria-pressed 表达选中（不嗅背景色）', () => {
    render()
    expect($('[data-cwd="/ws/a"]')?.getAttribute('aria-pressed')).toBe('true')
    expect($('[data-cwd="/ws/b"]')?.getAttribute('aria-pressed')).toBe('false')
  })

  it('没有已知目录 ⇒ 空态说明（不是空白列表）', () => {
    render({ cwds: [], defaultCwd: null })
    expect($('#nb-no-cwd')).toBeTruthy()
    expect(submitBtn().disabled, '没有目录就不该能提交').toBe(true)
  })

  it('切换目录会清掉已选的 task（那是上一个目录的配置）', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify({ cwd: '/ws/a', tasks: [{ name: 'build', steps: [['./gradlew', 'a']] }] }), { status: 200 })))
    render()
    click('#nb-mode-task')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20))
    })
    click('[data-task="build"] button')
    expect(submitBtn().disabled).toBe(false)
    click('[data-cwd="/ws/b"]')
    expect($('[data-task="build"]'), '换目录后不该还列着上一个目录的 task').toBeNull()
    expect(submitBtn().disabled).toBe(true)
  })
})

describe('命令方式', () => {
  /**
   * 🔴 **M14（2026-09-12）之后这条要传空历史**（`historyOf: () => []`）：
   * 命令框现在会被"该目录最近一条历史命令"预填（见下面那条 M14 用例），
   * 有历史时"空命令"这个前提根本不出现。**断言本身没变**——空命令仍然不可提交。
   */
  it('空命令不可提交；填了命令 ⇒ 可提交，且提交的 argv 是**切分后**的数组（不经 shell）', () => {
    const { onSubmit } = render({ historyOf: () => [] })
    expect(submitBtn().disabled, '空命令不该能提交').toBe(true)
    type('#nb-cmd', './gradlew :app:assembleDebug')
    expect(submitBtn().disabled).toBe(false)
    click('#new-build-submit')
    expect(onSubmit).toHaveBeenCalledWith({ cwd: '/ws/a', command: ['./gradlew', ':app:assembleDebug'] })
  })

  it('🔴 M14：打开时用该目录最近一条命令**预填** ⇒ 提交按钮默认就是可用的', () => {
    render()
    // 预填值来自 `history[0]`（并去掉开头的 `forge run`），与"点历史命令"填进去的是同一个形状。
    expect(($('#nb-cmd') as HTMLInputElement).value).toBe('./gradlew assembleA')
    // 这条才是 M14 的实质：不预填时用户进来先看到一颗**点不动的**提交按钮。
    expect(submitBtn().disabled, '预填之后不该还要用户手打一遍才能提交').toBe(false)
  })

  it('🔴 M14：用户手改之后，后来的历史变化**不再覆盖**他敲的内容', () => {
    render()
    type('#nb-cmd', './gradlew myOwnTask')
    // 同 root 重渲染 = 外壳 3 秒轮询到新 jobs 后的样子（history 变了）。
    rerender({ historyOf: () => [{ id: 'j9', command: ['./gradlew', 'otherTask'], status: 'succeeded' }] })
    expect(($('#nb-cmd') as HTMLInputElement).value, '手改过的内容被轮询覆盖 = "字自己变了"').toBe(
      './gradlew myOwnTask',
    )
  })

  it('🔴 引号里的空格不切（`-Pfoo="a b"` 是一个参数），并且把切分结果给用户看', () => {
    const { onSubmit } = render()
    type('#nb-cmd', './gradlew -Pfoo="a b"')
    expect($('#nb-argv-preview')?.textContent).toContain('2 个参数')
    click('#new-build-submit')
    expect(onSubmit.mock.calls[0][0].command).toEqual(['./gradlew', '-Pfoo=a b'])
  })

  it('🔴 未闭合的引号 ⇒ 就地报错且**禁止提交**（不猜成某个命令）', () => {
    const { onSubmit } = render()
    type('#nb-cmd', './gradlew -Pfoo="a b')
    expect($('#nb-argv-preview')?.textContent).toContain('引号')
    expect(submitBtn().disabled, '解析不了就不该让它提交').toBe(true)
    click('#new-build-submit')
    expect(onSubmit, '点了也不该发出去').not.toHaveBeenCalled()
  })

  it('点历史命令 ⇒ 填进输入框（并去掉开头的 forge run）', () => {
    render()
    click('#nb-history button')
    expect(($('#nb-cmd') as HTMLInputElement).value).toBe('./gradlew assembleA')
  })

  it('没有历史命令 ⇒ 一行说明，不是空白', () => {
    render({ historyOf: () => [] })
    expect($('#nb-history')?.textContent).toContain('还没有跑过的命令')
  })
})

describe('task 方式', () => {
  const stubPresets = (body: unknown, status = 200) =>
    vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify(body), { status })))

  it('按所选目录读预设，列出 name / 步数 / 产物', async () => {
    stubPresets({ cwd: '/ws/a', tasks: [{ name: 'build', steps: [['./gradlew', 'a']], artifacts: ['out.apk'] }] })
    render()
    click('#nb-mode-task')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20))
    })
    const row = $('[data-task="build"]')
    expect(row).toBeTruthy()
    expect(row?.textContent).toContain('build')
    expect(row?.textContent).toContain('1 步')
    expect(row?.textContent).toContain('1 产物')
  })

  it('选中可用的预设 ⇒ 提交的是 {cwd, task}（不是 command）', async () => {
    stubPresets({ cwd: '/ws/a', tasks: [{ name: 'build', steps: [['./gradlew', 'a']] }] })
    const { onSubmit } = render()
    click('#nb-mode-task')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20))
    })
    click('[data-task="build"] button')
    click('#new-build-submit')
    expect(onSubmit).toHaveBeenCalledWith({ cwd: '/ws/a', task: 'build' })
  })

  it('🔴 本阶段跑不了的预设标成 blocked 且不能提交（而不是让用户点了收到"启动后立刻退出"）', async () => {
    stubPresets({
      cwd: '/ws/a',
      tasks: [
        { name: 'multi', steps: [['a'], ['b']] },
        { name: 'hooked', steps: [['a']], hasHooks: true },
        { name: 'prep', prepare: [['git', 'fetch']], steps: [['a']] },
      ],
    })
    render()
    click('#nb-mode-task')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20))
    })
    for (const name of ['multi', 'hooked', 'prep']) {
      expect($(`[data-task="${name}"]`)?.getAttribute('data-blocked'), name).toBe('true')
    }
    click('[data-task="multi"] button')
    expect(submitBtn().disabled).toBe(true)
  })

  /**
   * 🔴 三个新字段（`image` / `missingRequired` / `configBlockReason`）——**判据只用服务端给的
   * `missingRequired`**。这三种形态就是 dev-client 给的真实形状。
   *
   * ⚠️ 第二条（`no-image-with-tags`）是这条用例的重点：没 image 但**有 tags** 是**合法**的
   * （host executor），最顺手的笨实现 `image == null ⇒ 不能提交` 会把它误报成不能跑。
   */
  it('🔴 缺必需字段的预设标 blocked 并显示 manager 原话；没 image 但有 tags 的**不许**误报', async () => {
    const reason = '这个 task 没声明 `image`，也没声明 `tags`：无镜像的构建必须用 tags 定向到装了 host executor 的机器（manager 的拒绝也会指向 tags）'
    stubPresets({
      cwd: '/ws/a',
      tasks: [
        { name: 'ok-image', steps: [['a']], image: 'build', missingRequired: [], configBlockReason: null },
        { name: 'no-image-no-tags', steps: [['a']], image: null, tags: [], missingRequired: ['tags'], configBlockReason: reason },
        { name: 'no-image-with-tags', steps: [['a']], image: null, tags: ['macos'], missingRequired: [], configBlockReason: null },
      ],
    })
    render()
    click('#nb-mode-task')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20))
    })
    expect($('[data-task="ok-image"]')?.getAttribute('data-blocked'), '声明了 image').toBe('false')
    expect(
      $('[data-task="no-image-with-tags"]')?.getAttribute('data-blocked'),
      '没 image 但有 tags 是合法的 —— 误报成 blocked 就是把能跑的预设禁掉了',
    ).toBe('false')
    const bad = $('[data-task="no-image-no-tags"]')
    expect(bad?.getAttribute('data-blocked'), '缺 image 且没有 tags ⇒ 必然被 manager 拒').toBe('true')
    // 展示的是**服务端原话**（用户之后万一仍撞上拒绝，看到的是同一句话）。
    expect(bad?.textContent).toContain('没声明')
    click('[data-task="no-image-no-tags"] button')
    expect(submitBtn().disabled, '被拒的预设不能提交').toBe(true)

    // 反例对照：换成合法的那个 ⇒ 能提交（证明上一条的 disabled 不是因为"这一列全是禁的"）。
    click('[data-task="no-image-with-tags"] button')
    expect(submitBtn().disabled).toBe(false)
  })

  it('🔴 两类原因同时命中 ⇒ **两条都要显示**（链路限制 + 必然被拒）', async () => {
    stubPresets({
      cwd: '/ws/a',
      tasks: [
        {
          name: 'both',
          steps: [['a']],
          hasHooks: true,
          missingRequired: ['tags'],
          configBlockReason: '缺 image 且没有 tags',
        },
      ],
    })
    render()
    click('#nb-mode-task')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20))
    })
    const row = $('[data-task="both"]')
    expect(row?.getAttribute('data-blocked')).toBe('true')
    expect(row?.textContent, '本阶段链路的限制').toContain('钩子')
    expect(row?.textContent, '必然被 manager 拒的原因').toContain('缺 image 且没有 tags')
  })

  it('🔴 读配置失败 ⇒ **原样显示服务端那句话**（它就是用户该去哪儿的指引）', async () => {
    stubPresets({}, 409)
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => new Response('/ws/a 里没有 .forge/config.toml——这里不是一个接入过 forge 的工程目录', { status: 409 })),
    )
    render()
    click('#nb-mode-task')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20))
    })
    expect($('#nb-presets-error')?.textContent).toContain('没有 .forge/config.toml')
  })

  it('工程没定义 task ⇒ 空态说明，且命令方式仍然可用', async () => {
    stubPresets({ cwd: '/ws/a', tasks: [] })
    render()
    click('#nb-mode-task')
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20))
    })
    expect($('#nb-tasks')?.textContent).toContain('没有定义 task')
    click('#nb-mode-cmd')
    type('#nb-cmd', './gradlew help')
    expect(submitBtn().disabled).toBe(false)
  })
})

describe('提交态与失败原因', () => {
  it('submitting ⇒ 按钮文案「发起中…」且禁用（防重）', () => {
    render({ submitting: true })
    expect(submitBtn().disabled).toBe(true)
    expect(submitBtn().textContent).toContain('发起中')
  })

  it('🔴 服务端的拒绝原因显示在**框内**（不是 toast），对话框保持打开能让用户改', () => {
    render({ submitError: '/ws/a 不在本机构建历史里——先在终端里对这个工程跑一次 `forge run`，之后再从这里发起' })
    expect($('#nb-submit-error')?.textContent).toContain('先在终端里')
    expect($('#new-build-submit'), '框还开着才谈得上就地改').toBeTruthy()
  })

  it('🔴 M15：有原始输出时给一个**可展开**的入口（人话之外还要能拿到机器细节）', () => {
    render({ submitError: 'forge 进程启动后立刻退出（退出码 0）', submitRaw: 'Error: config.toml 第 3 行缺 image\n' })
    const box = $('#nb-submit-raw') as HTMLDetailsElement
    // 「人话 + 原始输出」是**两条不同的信息**：前者说"发生了什么"，后者说"为什么"。
    // 只留前者时，用户拿不到任何可查的东西（visual-qa M15 报的就是这一半）。
    expect(box, '原始输出必须有入口').toBeTruthy()
    expect(box.querySelector('summary')?.textContent).toContain('查看原始输出')
    // ⚠️ 标签是「原始输出」而不是"stderr"：为空时这里放的是 stdout（见 `api.ActionFailure`）。
    expect(box.querySelector('pre')?.textContent).toContain('config.toml 第 3 行缺 image')
  })

  it('🔴 M15：**没有**原始输出时不留空块（空块会被读成"这次没有细节"）', () => {
    render({ submitError: '/ws/a 不在本机构建历史里' })
    expect($('#nb-submit-raw')).toBeNull()
  })
})
