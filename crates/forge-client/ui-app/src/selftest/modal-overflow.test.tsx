import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { useModalOverflowSelftest } from './modal-overflow'

/**
 * `?selftest=modal` 里**不需要布局**的那半：**探针故障必须响亮失败**。
 *
 * ⚠️ 这个文件**不**、也**不可能**验证"溢出"这个结论本身——jsdom 不做布局
 * （`scrollWidth`/`clientWidth` 恒为 0）。那半只能由真浏览器守，判据在
 * `src/selftest/modal-overflow.ts` 的文件头，证伪脚本是 `scripts/mutation-selftest-modal.sh`。
 *
 * 这里守的是另外两件事，它们在 jsdom 里完全可测，而**失效时都不会响**：
 *   ① `case=` 拼错 ⇒ 必须发出 `passes:false`（不能什么都不发，让探针一直等）
 *   ② 对话框节点等不到 ⇒ 到截止时刻必须发 `passes:false` + `probeError`
 *      （**"探针坏了"和"判据通过了"在只看 `passes` 时同形**，§㊺）
 *
 * ## 证伪记录（2026-09-18 实测，两条各做一次，都**只红目标那一条**）
 * ```
 * 变异 A  把"未知 case"分支的 emit 换成 `return`（静默）            ⇒ × case 拼错时发出 passes:false
 * 变异 B  把超时兜底换成 `if (result) emit(result)`（等不到就不说）  ⇒ × 对话框节点等不到时，到截止时刻…
 * 还原后两条都绿。
 * ```
 * ⇒ 这两条防线是**会响的**（§㊽ 实践补充）；两次都红在目标用例上、没被邻居截住（§107）。
 * ⚠️ 改这两个分支之前先按上面重做一遍——"我把守卫改弱了"和"我把用例改对了"长得一样（§㊱）。
 */

;(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true

let container: HTMLDivElement | null = null
let root: Root | null = null

/** 永不 resolve 的 ask：模拟"对话框状态被设了，但这个测试里没有真去渲染它"。 */
const neverAsk = vi.fn(() => new Promise<boolean>(() => {}))

function Harness({ selftest, ask }: { selftest: string | null; ask: typeof neverAsk }) {
  useModalOverflowSelftest(selftest, ask as never)
  return null
}

function readResult(): Record<string, unknown> | null {
  const el = document.getElementById('selftest-result')
  return el ? (JSON.parse(el.textContent ?? '') as Record<string, unknown>) : null
}

beforeEach(() => {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
})

afterEach(() => {
  act(() => root?.unmount())
  container?.remove()
  root = null
  document.getElementById('selftest-result')?.remove()
  window.history.replaceState({}, '', '/')
  vi.useRealTimers()
  neverAsk.mockClear()
})

describe('?selftest=modal 的失败路径', () => {
  it('case 拼错时发出 passes:false（不是静默什么都不发）', () => {
    window.history.replaceState({}, '', '/?selftest=modal&case=nope')
    act(() => {
      root?.render(<Harness selftest="modal" ask={neverAsk} />)
    })

    const result = readResult()
    expect(result).not.toBeNull()
    expect(result?.passes).toBe(false)
    expect(String(result?.probeError)).toContain('case=nope')
    // 拼错的 case 不该真的去开一个对话框——否则屏幕上会多出一个"看起来正常"的确认框，
    // 而它的内容跟这条判据毫无关系。
    expect(neverAsk).not.toHaveBeenCalled()
  })

  it('对话框节点等不到时，到截止时刻发出 passes:false + probeError', () => {
    // `performance` 也要一起 fake：hook 用的是 `performance.now()` 判截止，
    // 只 fake setTimeout 的话时钟不走，那个轮询会一直自我重排（测试会挂住）。
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout', 'performance'] })
    window.history.replaceState({}, '', '/?selftest=modal&case=cwd')
    act(() => {
      root?.render(<Harness selftest="modal" ask={neverAsk} />)
    })

    // 前提自证：ask 真的被调用了（否则下面"等不到节点"是被别的原因造成的，测不到目标）
    expect(neverAsk).toHaveBeenCalledTimes(1)
    // 还没到截止时刻 ⇒ 不能已经有结论（否则"超时"这半根本没被验）
    expect(readResult()).toBeNull()

    act(() => {
      vi.advanceTimersByTime(6000)
    })

    const result = readResult()
    expect(result).not.toBeNull()
    expect(result?.case).toBe('cwd')
    expect(result?.passes).toBe(false)
    expect(String(result?.probeError)).toContain('探针故障')
  })

  it('未带 selftest 参数时什么都不发（不能被日常页面加载误触发）', () => {
    act(() => {
      root?.render(<Harness selftest={null} ask={neverAsk} />)
    })
    expect(readResult()).toBeNull()
    expect(neverAsk).not.toHaveBeenCalled()
  })
})
