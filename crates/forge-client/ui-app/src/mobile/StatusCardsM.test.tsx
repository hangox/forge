import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { StatusCardsM } from './StatusCardsM'
import type { FailureCardM, QueueCardM, StatusCardsMProps, SyncCardM } from './contracts'
import type { Artifact } from '@/lib/types'

/**
 * M5 四种状态卡的组件测试（验收基线：14 号 §5.5）。
 *
 * ## 假数据按「M11 会产出的形态」造
 * `artifacts` 用真 `Artifact` 形态（`event: 'artifact_completed'` + 服务端 `index`），
 * 不是为了测试方便编的 `{name, size}` —— 那样会漏掉「下载端点认的是 `index` 不是下标」
 * 这条契约（`lib/types.ts` 的 `Artifact.index` 注释专门写了它）。
 *
 * ## 🔴 jsdom 的天花板
 * 卡片圆角、18px、按钮 36px 高这些**量不出来**（不加载样式表）。这里钉的是
 * 「那几个 class 还在、没被顶掉」+ **纯行为**：优先级互斥、缺字段的片段不出现、
 * 「下一步：」出现几次、回调收到的是哪个对象。真像素属 visual-qa 的页面级验收。
 *
 * ## 判别力矩阵（2026-09-13 **实测**：把 `StatusCardsM.tsx` 改坏，看红几条、红的**是哪几条**）
 *
 * | 把实现改坏 | 红 |
 * |---|---|
 * | 优先级错（同步中也先画同步卡） | **1 条**（唯一承重） |
 * | `pct == null` 时用 `0` 冒充 | **1 条**（唯一承重） |
 * | 不做「下一步：」前缀归一化 | **1 条**（唯一承重） |
 * | adb 按钮恒出现（不看 `.apk`） | **1 条**（唯一承重） |
 * | 回调传数组下标而不是产物对象 | **1 条**（唯一承重） |
 *
 * ⇒ 五条**各自只有一条测试在防**，删掉/放宽那一条不会有第二条补位（§㊸ 第二层）。
 * ⚠️ 回调收 `MouseEvent` 是 React 的调用约定（`onClick={fn}` 会带上事件），
 * 所以那条断言只能断"收到的是哪个**产物对象**"，不能断"零参数"。
 */

let container: HTMLDivElement | null = null
let root: Root | null = null

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

function unmount(): void {
  act(() => root?.unmount())
  container?.remove()
  root = null
  container = null
}
afterEach(unmount)

/** 每次都换一棵新树（本文件大量用"给了 A ⇒ 断言 ⇒ 换成 B ⇒ 断言"的对照）。 */
function render(over: Partial<StatusCardsMProps> = {}): void {
  unmount()
  const props: StatusCardsMProps = {
    artifacts: [],
    onJumpErr: () => {},
    onCopyErr: () => {},
    onCopyPath: () => {},
    onCopyAdb: () => {},
    onDownload: () => {},
    ...over,
  }
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(<StatusCardsM {...props} />)
  })
}

const q = (sel: string) => (container?.querySelector(sel) ?? null) as HTMLElement | null
const textOf = (sel: string) => q(sel)?.textContent ?? ''
const all = (sel: string) => Array.from(container?.querySelectorAll(sel) ?? []) as HTMLElement[]
/** 子串出现次数（「下一步：」重复这类**重复**缺陷，`toContain` 完全无感）。 */
const occurrences = (haystack: string, needle: string) => haystack.split(needle).length - 1

const SYNC: SyncCardM = {
  state: 'ready',
  manifest: null,
  pct: 42,
  sentBytes: 440_000,
  totalBytes: 1_048_576,
  speed: '101 KB/s',
  etaMs: 3_000,
}

const QUEUE: QueueCardM = { position: 2, etaMs: 180_000, note: '前面还有一条在同步' }

const ERR: FailureCardM = {
  stage: 'build',
  code: 'GRADLE_TASK_FAILED',
  message: 'compileDebugKotlin: Unresolved reference: BadgeRepository (HomeViewModel.kt:88)',
  retryable: false,
  hint: '源码编译错误，重跑不会变好。先修 HomeViewModel.kt:88 再发起。',
}

const APK: Artifact = {
  event: 'artifact_completed',
  index: 3,
  name: 'app-debug.apk',
  size: 6_800_000,
  mode: 'delta',
  sha256: '9f3c1a7be04d8e2f6a1b0c2d',
}
const AAR: Artifact = { event: 'artifact_completed', index: 7, name: 'pay-sdk-2.4.1.aar', size: 7_100_000, mode: 'full', sha256: '5c0e9a1d7b3f2e4c6a8b1f3a' }

describe('M5 · 同一时刻最多一张卡（优先级 失败 → 同步中 → 排队 → 产物）', () => {  it('🔴 四份数据全给 ⇒ 只出现**失败**那张（更笨的实现会把四张都渲染出来）', () => {
    render({ err: ERR, sync: SYNC, queue: QUEUE, artifacts: [APK] })
    expect(q('#m-card-failed')).toBeTruthy()
    expect(q('#m-card-sync')).toBeNull()
    expect(q('#m-card-queued')).toBeNull()
    expect(q('#m-card-artifacts')).toBeNull()
  })

  it('没有失败 ⇒ 同步中压过排队与产物', () => {
    render({ sync: SYNC, queue: QUEUE, artifacts: [APK] })
    expect(q('#m-card-sync')).toBeTruthy()
    expect(q('#m-card-queued')).toBeNull()
    expect(q('#m-card-artifacts')).toBeNull()
  })

  it('只有排队与产物 ⇒ 排队优先；只有产物 ⇒ 产物', () => {
    render({ queue: QUEUE, artifacts: [APK] })
    expect(q('#m-card-queued')).toBeTruthy()
    expect(q('#m-card-artifacts')).toBeNull()

    render({ artifacts: [APK] })
    expect(q('#m-card-artifacts')).toBeTruthy()
  })

  it('四份都没有（含空产物数组）⇒ **什么都不渲染**，不留一个空框', () => {
    render()
    expect(container!.textContent).toBe('')
    expect(q('#m-card-sync')).toBeNull()
    expect(q('#m-card-artifacts')).toBeNull()
  })
})

describe('M5 · 同步中卡', () => {
  it('百分比 + 进度条宽度 + mono 明细（已发/总量 · 速度 · ETA）', () => {
    render({ sync: SYNC })
    expect(textOf('#m-card-sync')).toContain('同步传输中')
    expect(textOf('#m-card-sync')).toContain('42%')
    const bar = q('#m-card-sync .h-full') as HTMLElement | null
    expect(bar?.style.width, '进度条宽度就是百分比').toBe('42%')
    expect(textOf('#m-card-sync')).toContain('101 KB/s')
    expect(textOf('#m-card-sync')).toContain('ETA 3.0s')
  })

  it('🔴 `pct` 是 null ⇒ **不出现百分比、也不出现进度条**（不写 0% —— 那会被读成"一点都没同步"）', () => {
    render({ sync: { ...SYNC, pct: null } })
    expect(q('#m-card-sync')).toBeTruthy()
    expect(textOf('#m-card-sync')).not.toContain('%')
    expect(q('#m-card-sync .h-full'), '没有进度可言时画一条 0 宽的条 = 在说"进度是 0"').toBeNull()
    // 明细仍然照常（它是另一份数据）
    expect(textOf('#m-card-sync')).toContain('101 KB/s')
  })

  it('缺的片段整段不出现（不留 ` · ` 空分隔符）', () => {
    render({ sync: { ...SYNC, speed: null, etaMs: null } })
    const t = textOf('#m-card-sync')
    expect(t).toContain('/')
    expect(t).not.toContain('·')
    expect(t).not.toContain('ETA')
  })

  it('超范围的 pct 被钳到 100（否则进度条会溢出卡片，看起来像布局坏了）', () => {
    render({ sync: { ...SYNC, pct: 130 } })
    expect((q('#m-card-sync .h-full') as HTMLElement).style.width).toBe('100%')
  })
})

describe('M5 · 排队卡', () => {
  it('warn 系卡 + 「第 N 位」18px 加粗 + 「预计 X 后开始 · note」', () => {
    render({ queue: QUEUE })
    const card = q('#m-card-queued')!
    expect(card.className).toContain('bg-warn-bg')
    expect(card.className).toContain('border-warn-bd')
    expect(card.className).toContain('text-warn')
    expect(textOf('#m-card-queued')).toContain('第 2 位')
    expect(card.querySelector('b')!.className).toContain('text-[18px]')
    expect(textOf('#m-card-queued')).toContain('预计 3 分 0 秒 后开始')
    expect(textOf('#m-card-queued')).toContain('前面还有一条在同步')
  })

  it('`position` 缺失 ⇒ 那一格不出现（不写「第 — 位」）；`note` 缺失 ⇒ 不带那个 ` · `', () => {
    render({ queue: { position: null, etaMs: 180_000, note: null } })
    expect(q('#m-card-queued')).toBeTruthy()
    expect(textOf('#m-card-queued')).not.toContain('第')
    expect(textOf('#m-card-queued')).not.toContain('·')
  })

  it('三个片段全缺 ⇒ **整卡不渲染**（一张只有底色的空 warn 卡什么也没说）', () => {
    render({ queue: { position: null, etaMs: null, note: null } })
    expect(q('#m-card-queued')).toBeNull()
  })
})

describe('M5 · 失败卡', () => {
  it('err 系卡 + 段名本地化 + 错误码 chip + 「重跑不会变好」', () => {
    render({ err: ERR })
    const card = q('#m-card-failed')!
    expect(card.className).toContain('bg-err-bg')
    expect(card.className).toContain('border-err-bd')
    expect(textOf('#m-card-failed')).toContain('失败在「构建」')
    expect(textOf('#m-err-code')).toBe('GRADLE_TASK_FAILED')
    expect(textOf('#m-card-failed')).toContain('重跑不会变好')
  })

  it('`retryable` ⇒ 「可重试」；认不出的段名**原样显示服务端的值**（不编、也不写成"未知阶段"）', () => {
    render({ err: { ...ERR, retryable: true, stage: 'some_new_stage' } })
    expect(textOf('#m-card-failed')).toContain('可重试')
    expect(textOf('#m-card-failed')).toContain('失败在「some_new_stage」')
  })

  it('🔴 「下一步：」**恰好出现一次**——正文自带前缀时不许再加一层（PC 侧 m15 的坑）', () => {
    // ① 契约说 M11 给的是**已归一化**的正文
    render({ err: ERR })
    const t1 = textOf('#m-card-failed')
    expect(occurrences(t1, '下一步：'), '多出来的那一份就是「下一步：下一步：…」').toBe(1)
    expect(t1).toContain('源码编译错误，重跑不会变好。先修 HomeViewModel.kt:88 再发起。')

    // ② 真有个来源自带前缀（服务端 `ide/hints.rs` 写出的就是这种）⇒ 仍然只能有一次
    render({ err: { ...ERR, hint: '下一步：核对工程 `.forge/config.toml` 里的 `token`' } })
    const t2 = textOf('#m-card-failed')
    expect(occurrences(t2, '下一步：')).toBe(1)
    expect(t2).toContain('核对工程 `.forge/config.toml` 里的 `token`')
  })

  it('没有 hint ⇒ 整块不渲染，但「跳到错误行 / 复制摘要」两颗按钮照常在', () => {
    render({ err: { ...ERR, hint: null } })
    expect(q('#m-err-hint')).toBeNull()
    expect(occurrences(textOf('#m-card-failed'), '下一步')).toBe(0)
    expect(q('#m-jump-err')).toBeTruthy()
    expect(q('#m-copy-err')).toBeTruthy()
  })

  it('两颗按钮各自触发自己的回调（各一次）', () => {
    const onJumpErr = vi.fn()
    const onCopyErr = vi.fn()
    render({ err: ERR, onJumpErr, onCopyErr })
    act(() => q('#m-jump-err')!.click())
    act(() => q('#m-copy-err')!.click())
    expect(onJumpErr).toHaveBeenCalledTimes(1)
    expect(onCopyErr).toHaveBeenCalledTimes(1)
    // ⚠️ 不断言"没有参数"：`onClick={onJumpErr}` 会把 MouseEvent 当第一个实参传进来
    //（React 的调用约定）。契约声明的是 `() => void`，多收一个参数无害，但按"零参数"断言会红
    // ——那是断言写错了，不是实现错了。
  })
})

describe('M5 · 产物卡', () => {
  it('每个产物一块：name + 「大小 · mode · sha 前 8」', () => {
    render({ artifacts: [APK, AAR] })
    expect(all('[data-m-artifact]')).toHaveLength(2)
    expect(textOf('#m-card-artifacts')).toContain('app-debug.apk')
    expect(textOf('#m-card-artifacts')).toContain('pay-sdk-2.4.1.aar')
    // ⚠️ 大小那一格的**具体数字**交给 fmtBytes，这里只钉结构与顺序（不写死字面量=
    // 不把 fmtBytes 的实现抄进测试，抄了它改了这边不会红）
    expect(all('[data-m-artifact]')[0].textContent).toMatch(/[\d.]+(B|KB|MB|GB) · delta · sha 9f3c1a7b…/)
  })

  it('🔴 安装按钮**只对 apk** 出现（非 apk 那份没有它，但另外两颗照常）', () => {
    // 🔴 2026-09-20 待办：这颗按钮从"复制 adb install 命令"改成了真的打开安装 sheet——
    // `onCopyAdb` 回调不变（14 号 §5.5 验收基线的 id/prop 名字保持可追溯），文案改成「安装」。
    render({ artifacts: [APK, AAR] })
    const [apk, aar] = all('[data-m-artifact]')
    expect(apk.querySelectorAll('[data-m-artifact-btn]')).toHaveLength(3)
    expect(aar.querySelectorAll('[data-m-artifact-btn]')).toHaveLength(2)
    expect(apk.textContent).toContain('安装')
    expect(aar.textContent).not.toContain('安装')
  })

  it('三颗按钮都是 36px 高（`h-9`），文案与设计稿逐字', () => {
    render({ artifacts: [APK] })
    const btns = all('[data-m-artifact] [data-m-artifact-btn]')
    expect(btns.map((b) => b.textContent)).toEqual(['安装', '复制路径', '下载'])
    for (const b of btns) expect(b.className).toContain('h-9')
  })

  it('🔴 回调收到的是**那个产物对象**（不是数组下标——下载端点认的是 `Artifact.index`）', () => {
    const onCopyPath = vi.fn()
    const onCopyAdb = vi.fn()
    const onDownload = vi.fn()
    render({ artifacts: [APK, AAR], onCopyPath, onCopyAdb, onDownload })
    const aarBlock = all('[data-m-artifact]')[1]
    act(() => (aarBlock.querySelector('[data-m-artifact-btn="m-artifact-copy"]') as HTMLElement).click())
    act(() => (aarBlock.querySelector('[data-m-artifact-btn="m-artifact-download"]') as HTMLElement).click())
    act(() => (all('[data-m-artifact]')[0].querySelector('[data-m-artifact-btn="m-artifact-adb"]') as HTMLElement).click())
    // 传下标的话这里会拿到 1 / 0，而 `expect.objectContaining` 会当场把它拦下来
    expect(onCopyPath.mock.calls[0][0]).toMatchObject({ name: 'pay-sdk-2.4.1.aar', index: 7 })
    expect(onDownload.mock.calls[0][0]).toMatchObject({ name: 'pay-sdk-2.4.1.aar', index: 7 })
    expect(onCopyAdb.mock.calls[0][0]).toMatchObject({ name: 'app-debug.apk', index: 3 })
  })

  it('`size`/`mode`/`sha256` 全缺 ⇒ 那一行整个不出现（不留一行空的）', () => {
    render({ artifacts: [{ event: 'artifact_completed', index: 1, name: 'x.apk' }] })
    const block = all('[data-m-artifact]')[0]
    expect(block.textContent).toBe('x.apk安装复制路径下载')
  })
})

/**
 * m3：**四张卡一律 `rounded-[12px]`**。
 *
 * 设计稿四张卡逐张写的是 `border-radius:12px`（`design-src` 的 `:137` 同步 / `:144` 排队 /
 * `:147` 失败 / `:155` 产物），**不走 token 系统**；而本项目的
 * `--radius-xl = calc(var(--radius) * 1.4) = 0.625rem × 1.4 = 14px`
 * ⇒ 用 `rounded-xl` 会**每张都胖 2px**。visual-qa 只量到失败卡那一张，另外三张是同一个错。
 *
 * ⚠️ jsdom 量不出像素（不加载样式表）⇒ 这里钉的是"用的是哪个圆角类"。
 * 真像素仍归 visual-qa；这条的价值在于**下一次有人把它换回 `rounded-xl` 时会当场红**。
 */
describe('m3 · 四张卡的圆角（12px，不是 token 的 14px）', () => {
  it('🔴 四张卡都是 `rounded-[12px]`（只改一张漏三张就是下一个"看起来对"的偏差）', () => {
    render({ sync: SYNC })
    expect(q('#m-card-sync')!.className).toContain('rounded-[12px]')
    render({ queue: QUEUE })
    expect(q('#m-card-queued')!.className).toContain('rounded-[12px]')
    render({ err: ERR })
    expect(q('#m-card-failed')!.className).toContain('rounded-[12px]')
    render({ artifacts: [APK] })
    expect(q('#m-card-artifacts')!.className).toContain('rounded-[12px]')
    // 顺手钉住"别一起改"：卡片**内部**那些小块是设计稿的另一档值（10px）
    expect(all('[data-m-artifact]')[0].className).toContain('rounded-[10px]')
  })

  it('四张卡都不再用 `rounded-xl`（14px）', () => {
    for (const over of [{ sync: SYNC }, { queue: QUEUE }, { err: ERR }, { artifacts: [APK] }]) {
      render(over as Partial<StatusCardsMProps>)
      expect(container!.innerHTML).not.toContain('rounded-xl')
    }
  })
})
