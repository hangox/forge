import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { RawEventsOverlay, RAW_ROW_H } from './RawEventsOverlay'
import type { Diag } from '@/hooks/useDiag'
import type { Envelope, JobDetail as JobDetailData } from '@/lib/types'

/**
 * 原始事件流覆盖层的断言。
 *
 * 数据源用**手工造的 `Diag`**（不拉网络）：这一层要验的是"原样列出 + 类型 chip + 过滤 +
 * 标出重复 + 虚拟滚动"，与 `useDiag` 怎么拉数据无关——那是 `useDiag.test.tsx` 的事。
 *
 * ⚠️ **jsdom 没有布局**：`clientHeight` 恒为 0 ⇒ 虚拟窗口退化成"可视区 ± 10 行"里最小的那一档。
 * 所以下面那条"200 行只建了 ≤25 个 DOM 行"证明的是**不是全量渲染**，
 * **不能**当成"真实窗口下也只建这么多"的证据（那一格要靠浏览器 / qa）。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

function line(seq: number, kind: string, extra: Record<string, unknown> = {}): string {
  return JSON.stringify({
    localSeq: seq,
    recvAtMs: 1_700_000_000_000 + seq * 1000,
    invocationId: 'sess_abcdef123456',
    event: { event: kind, ...extra },
  })
}

function fakeDiag(lines: string[], over: Partial<Diag> = {}): Diag {
  const kinds = lines.map((l) => /"event":"([a-z_]+)"/.exec(l)?.[1])
  const counts = new Map<string, number>()
  for (const k of kinds) if (k) counts.set(k, (counts.get(k) ?? 0) + 1)
  const dup = lines.map((l, i) => (i > 0 && lines[i - 1] === l ? 1 : undefined))
  const parsed = new Array<Envelope | null | undefined>(lines.length)
  return {
    state: 'ready',
    error: null,
    raw: lines,
    parsed,
    kinds,
    dup,
    dupCount: dup.filter(Boolean).length,
    kindCounts: counts,
    scanning: false,
    version: 1,
    parseRow: (i: number) => {
      if (parsed[i] === undefined) {
        try {
          parsed[i] = JSON.parse(lines[i]) as Envelope
        } catch {
          parsed[i] = null
        }
      }
      return parsed[i] ?? null
    },
    touch: () => {},
    ...over,
  }
}

const DETAIL: JobDetailData = {
  meta: { id: 'job_a' },
  artifacts: [],
  eventsCount: 0,
  buildLogBytes: 0,
  buildLogPath: '/Users/someone/ws/build.log',
  lastEventAt: null,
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

function render(diag: Diag, onClose = () => {}) {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  act(() => {
    root?.render(<RawEventsOverlay jobId="job_a" detail={DETAIL} diag={diag} onClose={onClose} toast={() => {}} />)
  })
}

const text = (sel: string) => document.querySelector(sel)?.textContent ?? ''
function click(sel: string): void {
  const el = document.querySelector(sel)
  if (!el) throw new Error(`找不到 ${sel}`)
  act(() => {
    el.dispatchEvent(new MouseEvent('click', { bubbles: true }))
  })
}
function type(sel: string, value: string): void {
  const el = document.querySelector(sel) as HTMLInputElement
  act(() => {
    // React 受控 input：直接改 value 再派发 input 事件（jsdom 下 setter 需要走原生原型）
    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!
    setter.call(el, value)
    el.dispatchEvent(new Event('input', { bubbles: true }))
  })
}

describe('原始事件流覆盖层', () => {
  it('列头与行：localSeq / recvAt / invocation / type / payload 逐列渲染', () => {
    render(fakeDiag([line(1, 'job_submitted', { jobId: 'job_a' }), line(2, 'status', { jobStatus: 'running' })]))
    const head = text('#raw-overlay')
    for (const col of ['localSeq', 'recvAt', 'invocation', 'type', 'payload']) expect(head).toContain(col)
    const rows = document.querySelectorAll('[data-raw-row]')
    expect(rows.length).toBe(2)
    expect(rows[0].textContent).toContain('job_submitted')
    expect(rows[0].textContent).toContain('sess_abcdef123456')
    expect(rows[1].textContent).toContain('running')
  })

  it('🔴 只建可视区的 DOM（不是全量渲染）——200 行数据下 DOM 行数远小于 200', () => {
    const lines = Array.from({ length: 200 }, (_, i) => line(i + 1, 'log'))
    render(fakeDiag(lines))
    const rows = document.querySelectorAll('[data-raw-row]')
    expect(rows.length, '虚拟滚动没生效：200 行数据把 200 行 DOM 都建出来了').toBeLessThan(30)
    expect(rows.length).toBeGreaterThan(0)
    expect(text('#raw-count')).toContain('200 / 200 条')
  })

  it('子串过滤（大小写不敏感）：行数与计数同时收窄', () => {
    const lines = [line(1, 'job_submitted'), line(2, 'sync_completed'), line(3, 'status'), line(4, 'sync_progress')]
    render(fakeDiag(lines))
    type('#raw-filter', 'SYNC')
    expect(document.querySelectorAll('[data-raw-row]').length).toBe(2)
    expect(text('#raw-count')).toContain('2 / 4 条')
  })

  it('过滤无命中 ⇒ 明确的空态文案（不是空白）', () => {
    render(fakeDiag([line(1, 'job_submitted')]))
    type('#raw-filter', 'zzz')
    expect(text('#raw-overlay')).toContain('没有匹配过滤条件的事件')
  })

  it('类型 chip：显示各类型条数；点一下按类型过滤，再点一下取消', () => {
    const lines = [line(1, 'job_submitted'), line(2, 'sync_completed'), line(3, 'sync_completed')]
    render(fakeDiag(lines))
    const chip = document.querySelector('[data-raw-chip="sync_completed"]') as HTMLElement
    expect(chip.textContent).toContain('2')
    click('[data-raw-chip="sync_completed"]')
    expect(document.querySelectorAll('[data-raw-row]').length).toBe(2)
    expect(text('#raw-count')).toContain('2 / 3 条')
    click('[data-raw-chip="sync_completed"]')
    expect(document.querySelectorAll('[data-raw-row]').length).toBe(3)
  })

  it('🔴 M19：第一个 chip 是「全部 N」、默认选中；选过类型后点回它能恢复全量', () => {
    const lines = [line(1, 'job_submitted'), line(2, 'sync_completed'), line(3, 'sync_completed')]
    render(fakeDiag(lines))
    const all = document.querySelector('[data-raw-chip="all"]') as HTMLElement
    expect(all, '设计稿要求第一个 chip 是「全部」').toBeTruthy()
    expect(all.textContent).toContain('全部')
    expect(all.textContent, '总数是全部原始行数（不是"当前可见"）').toContain('3')
    // 默认选中：底色/字色用的是选中态那套 class
    expect(all.className).toContain('border-primary')
    expect(document.querySelectorAll('[data-raw-row]').length).toBe(3)

    click('[data-raw-chip="sync_completed"]')
    expect(document.querySelectorAll('[data-raw-row]').length).toBe(2)
    expect((document.querySelector('[data-raw-chip="all"]') as HTMLElement).className, '选了类型之后「全部」不该还亮着').not.toContain('border-primary')

    click('[data-raw-chip="all"]')
    expect(document.querySelectorAll('[data-raw-row]').length, '点回「全部」要恢复全量').toBe(3)
  })

  it('🔴 标出重复：默认标出；关掉开关后「重复」标签消失（但重复条数仍在计数里）', () => {
    const dupLine = line(1, 'sync_completed')
    render(fakeDiag([dupLine, dupLine, line(3, 'status')]))
    expect(text('#raw-count')).toContain('重复 1 条')
    expect(document.querySelectorAll('[data-raw-row]')[1].textContent).toContain('重复')
    click('#raw-dup-switch')
    const rows = document.querySelectorAll('[data-raw-row]')
    expect(rows[1].textContent, '关掉开关后不该再标重复').not.toContain('重复')
    expect(text('#raw-count'), '计数仍要如实显示').toContain('重复 1 条')
  })

  it('三种加载态各自有文案（loading / error / 无事件）', () => {
    render(fakeDiag([], { state: 'loading' }))
    expect(text('#raw-overlay')).toContain('正在加载全量原始事件流')
    act(() => root?.unmount())
    root = null
    container?.remove()
    render(fakeDiag([], { state: 'idle', error: 'HTTP 500' }))
    expect(text('#raw-overlay')).toContain('加载失败：HTTP 500')
    act(() => root?.unmount())
    root = null
    container?.remove()
    render(fakeDiag([]))
    expect(text('#raw-overlay')).toContain('这个构建还没有事件记录')
  })

  it('复制 events.ndjson 路径：从 build.log 路径同目录派生', () => {
    const writeText = vi.fn().mockResolvedValue(undefined)
    vi.stubGlobal('navigator', { clipboard: { writeText } })
    render(fakeDiag([line(1, 'job_submitted')]))
    const btn = document.querySelector('#raw-copy-path') as HTMLButtonElement
    expect(btn.disabled).toBe(false)
    expect(btn.getAttribute('title')).toContain('events.ndjson')
    click('#raw-copy-path')
    expect(writeText).toHaveBeenCalledWith('/Users/someone/ws/events.ndjson')
  })

  it('没有 buildLogPath 时复制按钮 disabled（不给一个点了没反应的入口）', () => {
    container = document.createElement('div')
    document.body.appendChild(container)
    root = createRoot(container)
    act(() => {
      root?.render(
        <RawEventsOverlay
          jobId="job_a"
          detail={{ ...DETAIL, buildLogPath: '' }}
          diag={fakeDiag([line(1, 'job_submitted')])}
          onClose={() => {}}
          toast={() => {}}
        />,
      )
    })
    expect((document.querySelector('#raw-copy-path') as HTMLButtonElement).disabled).toBe(true)
  })

  it('点「返回详情」调 onClose', () => {
    const onClose = vi.fn()
    render(fakeDiag([line(1, 'job_submitted')]), onClose)
    click('#raw-close')
    expect(onClose).toHaveBeenCalledTimes(1)
  })

  it('🔴 Esc 关闭覆盖层，并且拦住外壳那一层（否则一次 Esc 会两层一起动）', () => {
    const onClose = vi.fn()
    const outer = vi.fn()
    // 外壳的处理器是**冒泡阶段**的 window 监听器，而且**先于**本组件注册——
    // 覆盖层靠 capture 阶段 + stopImmediatePropagation 才拦得住它（不能依赖注册顺序）。
    window.addEventListener('keydown', outer)
    render(fakeDiag([line(1, 'job_submitted')]), onClose)
    act(() => {
      window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' }))
    })
    window.removeEventListener('keydown', outer)
    expect(onClose).toHaveBeenCalledTimes(1)
    expect(outer, '外壳的 Esc 处理器不该同时跑').not.toHaveBeenCalled()
  })

  it('🔴 对话框开着时覆盖层不吃 Esc（设计稿的 Esc 顺序：先关对话框、再退覆盖层）', () => {
    const onClose = vi.fn()
    const outer = vi.fn()
    window.addEventListener('keydown', outer)
    render(fakeDiag([line(1, 'job_submitted')]), onClose)
    // `#ui-modal` 是外壳与测试共用的既有钩子：它在 ⇒ 对话框开着。
    const modal = document.createElement('div')
    modal.id = 'ui-modal'
    document.body.appendChild(modal)
    act(() => {
      window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' }))
    })
    modal.remove()
    window.removeEventListener('keydown', outer)
    expect(onClose, '对话框优先，覆盖层这一层不该动').not.toHaveBeenCalled()
    expect(outer, '这一次要交给外壳按原优先级处理').toHaveBeenCalledTimes(1)
  })

  it('行高常量与设计稿一致（26px）——虚拟滚动的位移换算全靠它', () => {
    expect(RAW_ROW_H).toBe(26)
  })
})
