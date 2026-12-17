import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { fmtDuration } from '@/lib/format'
import type { CwdOption, MobileCmdOption, TermSheetProps } from './contracts'
import { CmdRow, TERM_SHEET_FOOTNOTE, TermSheet, cmdOptionMeta, cmdOptionText, termPreviewLine } from './TermSheet'

/**
 * M8 · 终端发起弹层。
 *
 * ## 这组断言守什么（`§5.8` 逐条 + 稳定 id 约定）
 * ① **结构**：抓手 36×4、圆角 16 16 0 0、`role=dialog`；
 * ② **锚点**：`#m-sheet-term` / `[data-m-term-cwd]` / `[data-m-term-cmd]` /
 *    `#m-term-preview` / `#m-term-copy` / `#m-term-submit`（验收脚本按这些取元素，
 *    所以它们**不能改名**——改名会让脚本"查不到"，而"查不到"与"没渲染"同形）；
 * ③ **语义**：选中态进 `data-state`；预览行**逐字**；提交体是 **argv 数组**（不经 shell）
 *    或 `{task}`——两者由服务端按不同字段处理，混了就是另一种构建；
 * ④ **说得出原因**：写操作不可用 / 切分失败 / 服务端拒绝，三者都要在弹层里看得见
 *    （合同注释：只变灰不给理由时，用户会以为是自己没填对）。
 * ⑤ **N1**（视觉-qa 用 59 个目录发现的溢出）：chips 区限高 + 可滚、面板有 85vh 兜底，
 *    而 **chip 一个都不许被裁**。判别力矩阵（实测，改坏 `TermSheet.tsx` 看红哪几条）：
 *    | 改坏 | 红 |
 *    |---|---|
 *    | chips 去掉限高 | 2 条（59 目录那条 + 回归那条） |
 *    | chips 只限高、不给滚动出口 | **1 条**（唯一承重） |
 *    | `cwds.slice(0, 12)` 裁 chip 来压高度 | **1 条**（唯一承重——就是那条"数个数"的断言） |
 *    | 面板去掉 85vh 兜底 | **1 条**（唯一承重） |
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let container: HTMLDivElement | null = null
let root: Root | null = null

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
})

const CWD_A = '/Users/me/work/acme-app'
const CWD_B = '/Users/me/work/other'

/** 假数据：三条目录、两条历史命令 + 一条预设（覆盖两类行）。 */
function baseProps(over: Partial<TermSheetProps> = {}): TermSheetProps {
  const cmds: MobileCmdOption[] = [
    { kind: 'history', id: 'job_1', command: ['./gradlew', ':app:assembleDebug'], at: Date.now() - 60_000, durationMs: 90_000 },
    { kind: 'history', id: 'job_2', command: ['./gradlew', ':app:testDebugUnitTest'], at: null, durationMs: null },
    // 这一条故意带一个**含空格的参数**：拼成一行再切回来会把它切散，而两个方向都不会报错。
    { kind: 'history', id: 'job_3', command: ['./gradlew', '-Pfoo=a b'], at: null, durationMs: null },
    { kind: 'preset', id: 'export-ipa', task: { name: 'export-ipa', steps: [['true']], artifacts: ['*.ipa'] } },
  ]
  return {
    open: true,
    cwds: [
      { cwd: CWD_A, project: 'acme-app' },
      { cwd: CWD_B, project: 'other' },
    ],
    cmds,
    cwd: CWD_A,
    cmd: './gradlew :app:assembleDebug',
    disabledReason: null,
    submitting: false,
    error: null,
    onClose: vi.fn(),
    onPickCwd: vi.fn(),
    onPickCmd: vi.fn(),
    onCopy: vi.fn(),
    onSubmit: vi.fn(),
    ...over,
  }
}

function render(props: TermSheetProps): void {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(<TermSheet {...props} />)
  })
}

/** 供"重渲染（受控 props 变化）"用：同一个 root 再渲染一次。 */
function rerender(props: TermSheetProps): void {
  act(() => {
    root?.render(<TermSheet {...props} />)
  })
}

const $ = (sel: string): HTMLElement | null => document.querySelector(sel)
const $$ = (sel: string): HTMLElement[] => Array.from(document.querySelectorAll(sel))
const text = (sel: string): string => $(sel)?.textContent ?? ''
const sheet = (): HTMLElement | null => $('#m-sheet-term')

function click(el: HTMLElement | null): void {
  act(() => {
    el?.dispatchEvent(new MouseEvent('click', { bubbles: true }))
  })
}

describe('开合与结构', () => {
  it('open=false ⇒ 整个弹层不存在（不是"渲染了但藏起来"）', () => {
    render(baseProps({ open: false }))
    expect(sheet(), '关着的时候不该有 #m-sheet-term').toBeNull()
  })

  it('结构：抓手 36×4、圆角 16 16 0 0、dialog 语义', () => {
    render(baseProps())
    const el = sheet()!
    expect(el.className, '圆角 16 16 0 0').toContain('rounded-t-[16px]')
    expect(el.getAttribute('role')).toBe('dialog')
    expect(el.getAttribute('aria-modal')).toBe('true')
    const grab = el.firstElementChild as HTMLElement
    expect(grab.className, '抓手 36×4').toContain('w-9')
    expect(grab.className).toContain('h-1')
  })

  it('标题与说明：`--open` 在行内 code 里', () => {
    render(baseProps())
    expect(text('#m-sheet-term')).toContain('在终端发起构建')
    // 说明里那句"会自动打开进度链接"必须与 `--open` 同屏（否则用户不知道说的是哪个开关）
    const code = $$('#m-sheet-term code').map((e) => e.textContent)
    expect(code, '`--open` 要用行内 code 呈现').toContain('--open')
  })

  it('脚注**逐字**（验收按文本比）', () => {
    render(baseProps())
    expect(text('#m-sheet-term')).toContain(TERM_SHEET_FOOTNOTE)
  })

  it('点遮罩 ⇒ onClose；点面板内部 ⇒ 不关（设计稿的 `stop`）', () => {
    const onClose = vi.fn()
    render(baseProps({ onClose }))
    click(sheet())
    expect(onClose, '点面板本体不该关').not.toHaveBeenCalled()
    click(sheet()!.parentElement)
    expect(onClose).toHaveBeenCalledTimes(1)
  })
})

describe('目录 chips', () => {
  it('每个目录一个 chip，文本是目录名；选中态进 data-state + primary 实底', () => {
    render(baseProps())
    const chips = $$('[data-m-term-cwd]')
    expect(chips.map((c) => c.textContent)).toEqual(['acme-app', 'other'])
    const on = chips.find((c) => c.getAttribute('data-m-term-cwd') === CWD_A)!
    const off = chips.find((c) => c.getAttribute('data-m-term-cwd') === CWD_B)!
    expect(on.getAttribute('data-state')).toBe('selected')
    expect(on.className, '选中 = primary 实底').toContain('bg-primary')
    expect(off.getAttribute('data-state')).toBe('idle')
    expect(off.className, '未选中不该是实底').not.toContain('bg-primary')
    expect(on.getAttribute('aria-pressed')).toBe('true')
  })

  it('点 chip ⇒ onPickCwd 收到那个 cwd（**受控**：选中态由 props 决定）', () => {
    const onPickCwd = vi.fn()
    const props = baseProps({ onPickCwd })
    render(props)
    click($$('[data-m-term-cwd]').find((c) => c.getAttribute('data-m-term-cwd') === CWD_B)!)
    expect(onPickCwd).toHaveBeenCalledWith(CWD_B)
    // 外壳还没把 cwd 换过来 ⇒ 选中态**不动**（受控组件不该自己改）
    expect($$('[data-m-term-cwd]').find((c) => c.getAttribute('data-m-term-cwd') === CWD_A)!.getAttribute('data-state')).toBe('selected')
    // 外壳换过来之后才动
    rerender({ ...props, cwd: CWD_B })
    expect($$('[data-m-term-cwd]').find((c) => c.getAttribute('data-m-term-cwd') === CWD_B)!.getAttribute('data-state')).toBe('selected')
  })

  it('没有目录时不渲染空块（不写占位文案）', () => {
    render(baseProps({ cwds: [] }))
    expect($$('[data-m-term-cwd]')).toHaveLength(0)
  })
})

describe('命令候选行', () => {
  it('历史行：mono 命令 + 右「时间 · 时长」；行高 ≥44px；左 6px 点', () => {
    render(baseProps())
    const rows = $$('[data-m-term-cmd]')
    expect(rows).toHaveLength(4)
    const hist = rows.find((r) => r.getAttribute('data-m-term-cmd') === 'job_1')!
    expect(hist.textContent).toContain('./gradlew :app:assembleDebug')
    expect(hist.textContent, '右列是「时间 · 时长」').toMatch(/ · 1 分 30 秒$/)
    expect(hist.className, '行高 ≥44px').toContain('min-h-11')
    const dot = hist.querySelector('[data-m-term-dot]')!
    expect(dot.className, '左 6px 点').toContain('size-1.5')
  })

  it('历史行字段缺失时右列只显示有的那半（不写「— · —」）', () => {
    render(baseProps())
    const row = $$('[data-m-term-cmd]').find((r) => r.getAttribute('data-m-term-cmd') === 'job_2')!
    // 这条 at/durationMs 都是 null ⇒ 右列是空串（整格不显示"未知"）
    expect(row.textContent).not.toContain('—')
  })

  it('预设行：主文本是 **task 名**、右列「预设」（不是它内部某一步的 argv）', () => {
    render(baseProps())
    const row = $$('[data-m-term-cmd]').find((r) => r.getAttribute('data-m-term-cmd') === 'export-ipa')!
    expect(row.textContent).toContain('export-ipa')
    expect(row.textContent).toContain('预设')
    expect(row.getAttribute('data-kind')).toBe('preset')
    expect(row.textContent, '不许把 task 内部的步骤当成命令渲染').not.toContain('true')
  })

  it('点候选行 ⇒ onPickCmd 收到那一条；选中态 = data-state + accent 底', () => {
    const onPickCmd = vi.fn()
    render(baseProps({ onPickCmd }))
    const row = $$('[data-m-term-cmd]').find((r) => r.getAttribute('data-m-term-cmd') === 'job_2')!
    click(row)
    expect(onPickCmd).toHaveBeenCalledTimes(1)
    expect((onPickCmd.mock.calls[0][0] as MobileCmdOption).id).toBe('job_2')
    const after = $$('[data-m-term-cmd]').find((r) => r.getAttribute('data-m-term-cmd') === 'job_2')!
    expect(after.getAttribute('data-state')).toBe('selected')
    expect(after.className, '选中 = accent 底 + ring 描边').toContain('bg-accent')
  })

  it('🔴 预填（「在终端重跑」那条路径）：cmd 与一条历史命令一致 ⇒ 那一行**初始就是选中**', () => {
    render(baseProps({ cmd: './gradlew :app:testDebugUnitTest' }))
    const row = $$('[data-m-term-cmd]').find((r) => r.getAttribute('data-m-term-cmd') === 'job_2')!
    expect(row.getAttribute('data-state')).toBe('selected')
  })
})

describe('预览行', () => {
  it('逐字 `$ cd <cwd> && forge run <cmd> --open`', () => {
    render(baseProps())
    expect(text('#m-term-preview')).toBe(termPreviewLine(CWD_A, './gradlew :app:assembleDebug'))
    expect(text('#m-term-preview'), '提示符与命令之间不能丢空格').toContain('$ cd /Users/me/work/acme-app && forge run ./gradlew :app:assembleDebug --open')
  })

  it('选中的预设行 ⇒ 预览用 task 名（终端里复制出去的就是这条）', () => {
    const props = baseProps()
    render(props)
    click($$('[data-m-term-cmd]').find((r) => r.getAttribute('data-m-term-cmd') === 'export-ipa')!)
    expect(text('#m-term-preview')).toBe(termPreviewLine(CWD_A, 'export-ipa'))
  })
})

describe('两颗按钮', () => {
  it('复制命令 ⇒ onCopy 被调用（复制什么由外壳决定，组件不猜）', () => {
    const onCopy = vi.fn()
    render(baseProps({ onCopy }))
    click($('#m-term-copy'))
    expect(onCopy).toHaveBeenCalledTimes(1)
    expect(text('#m-term-copy')).toContain('复制命令')
  })

  it('🔴 直接发起（命令那支）⇒ 提交体是 **argv 数组**，不是那行原文', () => {
    const onSubmit = vi.fn()
    render(baseProps({ onSubmit, cmd: './gradlew -Pfoo="a b" :app:assembleDebug' }))
    click($('#m-term-submit'))
    expect(onSubmit).toHaveBeenCalledWith({ cwd: CWD_A, command: ['./gradlew', '-Pfoo=a b', ':app:assembleDebug'] })
  })

  it('🔴 直接发起（选中历史行那支）⇒ argv **原样**送出去（含空格的参数不许被拼/切）', () => {
    const onSubmit = vi.fn()
    render(baseProps({ onSubmit }))
    click($$('[data-m-term-cmd]').find((r) => r.getAttribute('data-m-term-cmd') === 'job_3')!)
    click($('#m-term-submit'))
    expect(onSubmit).toHaveBeenCalledWith({ cwd: CWD_A, command: ['./gradlew', '-Pfoo=a b'] })
  })

  it('🔴 直接发起（预设那支）⇒ 提交体是 `{cwd, task}`，不是把 task 名当命令', () => {
    const onSubmit = vi.fn()
    render(baseProps({ onSubmit }))
    click($$('[data-m-term-cmd]').find((r) => r.getAttribute('data-m-term-cmd') === 'export-ipa')!)
    click($('#m-term-submit'))
    expect(onSubmit).toHaveBeenCalledWith({ cwd: CWD_A, task: 'export-ipa' })
  })
})

describe('说得出原因（三种不可提交都要看得见）', () => {
  it('引号未闭合 ⇒ 不提交 + 在弹层里说原因 + 按钮禁用', () => {
    const onSubmit = vi.fn()
    render(baseProps({ onSubmit, cmd: './gradlew -Pfoo="a b' }))
    expect(text('#m-term-blocked'), '切分失败的原因要显示出来').toContain('引号')
    expect(($('#m-term-submit') as HTMLButtonElement).disabled).toBe(true)
    click($('#m-term-submit'))
    expect(onSubmit, '切分失败时不许提交').not.toHaveBeenCalled()
  })

  it('写操作不可用（断开 / 没有记录）⇒ 原样显示外壳给的原因 + 禁用', () => {
    render(baseProps({ disabledReason: '与本机 forge 断开，写操作不可用' }))
    expect(text('#m-term-blocked')).toContain('与本机 forge 断开')
    expect(($('#m-term-submit') as HTMLButtonElement).disabled).toBe(true)
  })

  it('submitting ⇒ 文案变「发起中…」+ 禁用（防重复点）', () => {
    render(baseProps({ submitting: true }))
    expect(text('#m-term-submit')).toContain('发起中…')
    expect(($('#m-term-submit') as HTMLButtonElement).disabled).toBe(true)
  })

  it('服务端拒绝 ⇒ 原话显示在弹层里（不是只弹个 toast 就没了）', () => {
    render(baseProps({ error: 'commands are limited to the allowlist' }))
    expect(text('#m-term-error')).toContain('commands are limited to the allowlist')
  })

  it('三种原因都为空且命令可用 ⇒ 按钮可点（防"永远禁用"的退化实现）', () => {
    render(baseProps())
    expect(($('#m-term-submit') as HTMLButtonElement).disabled).toBe(false)
    expect($('#m-term-blocked')).toBeNull()
    expect($('#m-term-error')).toBeNull()
  })
})

describe('两个纯函数（给 M11 也用同一份口径）', () => {
  it('cmdOptionMeta：历史 =「时刻 · 时长」、预设 =「预设」；缺项只留有的那半', () => {
    const now = new Date('2026-09-13T20:00:00').getTime()
    const at = new Date('2026-09-13T14:29:00').getTime()
    expect(cmdOptionMeta({ kind: 'history', id: 'j', command: ['x'], at, durationMs: 90_000 }, now)).toBe(
      `14:29 · ${fmtDuration(90_000)}`,
    )
    expect(cmdOptionMeta({ kind: 'history', id: 'j', command: ['x'], at: null, durationMs: 90_000 }, now)).toBe(
      fmtDuration(90_000),
    )
    expect(cmdOptionMeta({ kind: 'history', id: 'j', command: ['x'], at, durationMs: null }, now)).toBe('14:29')
    expect(cmdOptionMeta({ kind: 'history', id: 'j', command: ['x'], at: null, durationMs: null }, now)).toBe('')
    expect(cmdOptionMeta({ kind: 'preset', id: 'p', task: { name: 'export-ipa' } }, now)).toBe('预设')
  })

  it('cmdOptionText：历史 = argv 用空格拼；预设 = task 名', () => {
    expect(cmdOptionText({ kind: 'history', id: 'j', command: ['./gradlew', 'a', 'b'], at: null, durationMs: null })).toBe('./gradlew a b')
    expect(cmdOptionText({ kind: 'preset', id: 'p', task: { name: 'export-ipa' } })).toBe('export-ipa')
  })
})

describe('CmdRow 单独渲染（M11 之外的消费方也能用）', () => {
  it('选中与未选中只差 data-state 与两个 class', () => {
    render(baseProps())
    const off = $$('[data-m-term-cmd]').find((r) => r.getAttribute('data-m-term-cmd') === 'job_2')!
    expect(off.getAttribute('data-state')).toBe('idle')
    expect(off.className).toContain('border-border')
    expect(off.className).not.toContain('bg-accent')
  })

  it('CmdRow 是导出的：给它一条预设也能渲染（不依赖 TermSheet 的上下文）', () => {
    const c = document.createElement('div')
    document.body.appendChild(c)
    const r = createRoot(c)
    act(() => {
      r.render(
        <CmdRow option={{ kind: 'preset', id: 'p', task: { name: 'export-ipa' } }} selected onPick={() => {}} />,
      )
    })
    expect(c.textContent).toContain('export-ipa')
    expect(c.querySelector('[data-state="selected"]')).toBeTruthy()
    act(() => r.unmount())
    c.remove()
  })
})

/**
 * 🔴 N1：**真实数据下的高度**（visual-qa 用 59 个目录 / 63 个 chip 发现的）。
 *
 * 缺陷形状：弹层高 1467px、`top = −623px`（视口 844）⇒ 标题 / 说明 / chips 上半被推出屏幕，
 * 而 `overflow-y` 是 `visible`、`scrollHeight == clientHeight` ⇒ **完全没有滚动出口**。
 * 设计稿也没解决（`design-src:219` 就是 `max-height:none`），因为原型只有 3 个目录。
 *
 * ## 🔴 jsdom 的天花板（先说清免得被读成"验过了"）
 * 这里**量不出** 1467px / −623px / 滚动条是否存在——jsdom 不加载样式表、也没有布局引擎。
 * 能钉的只有两样：**限高与滚动的那几个 class 还在不在**，以及**最要紧的一条——
 * chip 有没有被裁**。真像素仍属 visual-qa 的页面级验收（它那条 59 目录用例才是终审）。
 */
describe('🔴 N1 · 真实数据下的高度（59 个目录）', () => {
  const manyCwds = (n: number): CwdOption[] =>
    Array.from({ length: n }, (_, i) => ({ cwd: `/Users/me/work/acme-app/A1_${i}`, project: 'acme-app' }))

  it('🔴 59 个目录：chips 容器**限高 + 可滚**，而 chip **一个都不许少**', () => {
    render(baseProps({ cwds: manyCwds(59) }))
    const box = $('[data-m-term-cwds]')
    expect(box, 'chips 容器要有稳定钩子（`[data-m-term-cwd]` 是每个 chip，取不到容器）').toBeTruthy()
    expect(box!.className, '真实数据下唯一会无限增长的就是这一块').toContain('max-h-[104px]')
    expect(box!.className, '限高必须配滚动出口，否则等于把后面的 chip 藏了').toContain('overflow-y-auto')
    // ⚠️ **这条才是本用例真正的判据**：`cwds.slice(0, 12)` 这种"少渲染几个"同样能把高度压下去，
    //    而界面上看起来与"修好了"一模一样（数据丢了，且没有任何东西会报错）。
    expect($$('[data-m-term-cwd]'), '不许为了压高度而裁掉 chip').toHaveLength(59)
  })

  it('🔴 面板整体有 `max-h-[85vh]` + 滚动兜底（限住 chips 之后仍有别的无界子项）', () => {
    render(baseProps({ cwds: manyCwds(59) }))
    const cls = sheet()!.className
    expect(cls, '命令候选行数 / 超长 cwd 的预览行同样能把这一层重新撑爆').toContain('max-h-[85vh]')
    expect(cls, '只给 max-height 不给 overflow，等于把底部内容直接切掉').toContain('overflow-y-auto')
  })

  it('回归：目录少时一切照旧（限高是惰性的，不裁不缩；按钮仍在原位）', () => {
    render(baseProps())
    expect($$('[data-m-term-cwd]')).toHaveLength(2)
    expect($('[data-m-term-cwds]')!.className).toContain('max-h-[104px]')
    // 「还能用的部分」没被改坏：提交按钮本来就是看得见的，方案①"整层一起滚"会把它滚走
    expect($('#m-term-submit')).toBeTruthy()
    expect($('#m-term-copy')).toBeTruthy()
    expect($('#m-term-preview')?.textContent).toContain('cd /Users/me/work/acme-app')
  })
})
