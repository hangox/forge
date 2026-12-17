/**
 * `?selftest=modal&case=<key>`：确认框**横向不撑破卡片**的判据（真浏览器量几何）。
 *
 * ## 为什么只能在真浏览器里判
 * 这是 **intrinsic sizing** 的缺陷，不是"类名写错了"：`overflow-wrap: break-word` 与
 * `anywhere` 的**唯一区别**就是后者参与 min-content 宽度计算。而 jsdom **不做布局**
 * （`npm test` 那套结构性看不见它——`getComputedStyle` 也不会把 Tailwind 的
 * `[overflow-wrap:...]` 解出来）。所以判据只能量 `scrollWidth` / `getBoundingClientRect`。
 *
 * ## 为什么是三类输入，而不是"多试几个值"（§㊸）
 * 三类代表**三种不同的断行机会**，任何一类不成立都是一次真实用户会撞到的失效：
 *   `cwd`   一行长路径——`/` 之后能否断行取决于浏览器对 UAX#14 的处理
 *   `cmd`   一行命令——空格处可断行，但 `--cwd=<长路径>` 这种连写处**没有**断行机会
 *   `token` 单个无断点长 token——最坏情况（worktree 名 / 长文件名都是这个形状）
 * ⇒ **只覆盖其中一类的话，换一个真实输入就漏**。三类的形状都取自真实调用点
 * （`GroupBuildButton.tsx:66` / `hooks/useDeleteJob.ts:77` / `hooks/useCancel.ts:127`）。
 *
 * ## 判据与证伪
 *     ① 探针（复用已有的通用件，它只认 `#selftest-result`）：
 *        node crates/forge-client/ui-app/scripts/probe-selftest-render.cjs "<base>/?t=<token>&selftest=modal&case=<key>"
 *     ② 证伪（把那条类名换回 `break-words` 再跑回来，判据必须变红）：
 *        bash crates/forge-client/ui-app/scripts/mutation-selftest-modal.sh
 *
 * ## 🔴 探针故障与判据故障必须分得开（§㊺）
 * 节点没渲染出来、`case` 拼错——这些**不是**"溢出"这个结论，它们走 `probeError` 字段，
 * 且**照样 `passes:false`**（静默当通过会让探针坏了也永远绿）。原始几何**一律原样输出**，
 * 不只输出 `passes`——只打结论的探针，坏掉的时候你永远不会知道。
 */

import { useEffect } from 'react'
import type { Confirm } from '@/components/Feedback'

/** 逐个候选的形状都取自真实调用点，见文件头。 */
export const MODAL_OVERFLOW_CASES = [
  {
    key: 'cwd',
    // GroupBuildButton.tsx:66 / useDeleteJob.ts:77 的形状：一行长 cwd + 中文说明。
    message:
      '在 /Users/forge-builder/projects/forge/.worktrees/ui-modal-overflow 重跑上次命令？\n\n这会真实发起一次远程构建（占用 runner）。',
  },
  {
    key: 'cmd',
    // useCancel.ts:127 的形状：一行命令 + 中文说明。
    message:
      'forge run --cwd /Users/forge-builder/projects/forge/.worktrees/ui-modal-overflow --target ios.simulator-build --open\n\n正在运行的构建会被要求停止；已经产生的产物会被丢弃。取消请求发给 manager，不可撤销。',
  },
  {
    key: 'token',
    // 最坏情况：**单个无断点长 token**（无空格、无 `/`、无 `-` 与 `.` 以外的分隔符）。
    // 长度取 56 —— 真实的 worktree 名 / 长文件名够得着这个量级。
    message:
      'acme-appRemoteBuildSystemUIModalOverflowVerificationWorktree\n\n只影响本机；这一行在任何位置都没有断行机会。',
  },
  {
    key: 'tall',
    // 🔴 **假红哨兵**——它**不参与区分好坏实现**，两个状态下都应当是绿的（证伪脚本会断言这一点）。
    // 两个作用：
    //   ① 行数多到卡片触发 `max-h-[85vh]` + 纵向滚动条；而 `cardNoHScroll` 判的是
    //      `scrollWidth - clientWidth` 这个**差**，滚动条会让 `clientWidth` 变窄 ⇒ 差有可能被
    //      带偏。真被带偏的话它会**常年假红**，然后被人当噪音静音（§117：一条常年响的守卫最后
    //      会被关掉，连那唯一一条真的也一起看不见）。
    //   ② 它同时证明那条 mutation **不是"把所有档都弄红"**——只有它保持绿，红集才有意义。
    // ⚠️ 每行**必须有空格**（断行机会）——写成一条条长路径的话，它自己也会在 mutation 下变红，
    //    那就不是哨兵了。列式形状取自真实的构建记录列表。
    message:
      '以下 24 条构建记录会被清理：\n\n' +
      Array.from(
        { length: 24 },
        (_, i) =>
          `  2026-09-18 ${String(10 + (i % 12)).padStart(2, '0')}:${String(i * 2 % 60).padStart(2, '0')}  proj-${String(i + 1).padStart(2, '0')}  succeeded  1m${String(i).padStart(2, '0')}s`,
      ).join('\n'),
  },
] as const

/** 判据用的窗口（px）。几何读数有亚像素与滚动条取整，不能用 `===`。 */
const SLACK = 1

const px = (n: number) => Number(n.toFixed(1))

function emit(result: Record<string, unknown>) {
  document.getElementById('selftest-result')?.remove()
  const el = document.createElement('pre')
  el.id = 'selftest-result'
  el.textContent = JSON.stringify(result, null, 2)
  document.body.appendChild(el)
}

/**
 * 量一次；四个节点缺任何一个都返回 `null`（调用方据此判**探针故障**，不是判溢出）。
 * 每一条判定都配一个同值的原始事实字段（见文件头最后一段）。
 */
function measureOnce(key: string, message: string) {
  const card = document.querySelector<HTMLElement>('[data-slot="dialog-content"]')
  const msg = document.getElementById('ui-modal-message')
  const confirmBtn = document.getElementById('ui-modal-confirm')
  const cancelBtn = document.getElementById('ui-modal-cancel')
  if (!card || !msg || !confirmBtn || !cancelBtn) return null

  const cardRect = card.getBoundingClientRect()
  const msgRect = msg.getBoundingClientRect()
  const btnRect = confirmBtn.getBoundingClientRect()
  const cancelRect = cancelBtn.getBoundingClientRect()

  // 消息两端的**哨兵用这条消息自己的首尾**（不写死某一句文案）：真实调用点的文案会改，
  // 写死的话判据会因为"文案改了"假红，而那个现象和"消息没渲染"完全同形。
  // 它挡的是最笨的实现——**把消息删掉**同样能通过几何判据（§㊸）。
  const text = msg.textContent ?? ''

  const checks = {
    // 卡片自身没有横向溢出（`overflow-y-auto` 会把另一轴也算成 auto ⇒ 有溢出就出横向滚动条）
    cardNoHScroll: card.scrollWidth <= card.clientWidth + SLACK,
    // 消息体自己不溢出它的盒子（挡 `text-overflow:ellipsis` + `nowrap` 这类"看起来没溢出"的写法）
    msgNoHOverflow: msg.scrollWidth <= msg.clientWidth + SLACK,
    // 🔴 核心：确认按钮落在卡片右边界之内——这正是"最坏情况下仍然够得到按钮"那条保证
    confirmInsideCard: btnRect.right <= cardRect.right + SLACK,
    // 按钮在视口内且真有尺寸（挡"被推到屏幕外"和"被压成 0 宽"两种）
    confirmReachable:
      btnRect.width > 0 && btnRect.height > 0 && btnRect.right <= window.innerWidth + SLACK,
    // 消息完整渲染：首尾都还在（不是被截断、不是压根没渲染）
    messageIntact:
      msgRect.height > 0 && text.startsWith(message.slice(0, 12)) && text.includes(message.slice(-12)),
  }

  return {
    case: key,
    ...checks,
    passes: Object.values(checks).every(Boolean),
    // ── 以下全部是**原始事实**，不参与判定 ──
    facts: {
      cardClientWidth: card.clientWidth,
      cardScrollWidth: card.scrollWidth,
      // 纵向两个数一起打：`tall` 档若**没有**触发纵向滚动（两数相等），它就压根没在测
      // 它声称要测的那件事——而那和"测了、没被带偏"在输出上完全同形（§91）。
      cardClientHeight: card.clientHeight,
      cardScrollHeight: card.scrollHeight,
      cardLeft: px(cardRect.left),
      cardRight: px(cardRect.right),
      msgClientWidth: msg.clientWidth,
      msgScrollWidth: msg.scrollWidth,
      msgRight: px(msgRect.right),
      confirmLeft: px(btnRect.left),
      confirmRight: px(btnRect.right),
      confirmBottom: px(btnRect.bottom),
      cancelRight: px(cancelRect.right),
      viewportWidth: window.innerWidth,
      messageLength: message.length,
    },
  }
}

/**
 * 在 `DesktopShell` 里挂上：`?selftest=modal` 时用**真实的**确认框跑一次判据。
 * 每一页只开一个对话框（`case` 由 URL 选），所以不需要"开→量→关→再开"那套时序。
 */
export function useModalOverflowSelftest(selftest: string | null, ask: Confirm['ask']) {
  useEffect(() => {
    if (selftest !== 'modal') return
    const key = new URLSearchParams(window.location.search).get('case') ?? MODAL_OVERFLOW_CASES[0].key
    const found = MODAL_OVERFLOW_CASES.find((c) => c.key === key)
    if (!found) {
      emit({
        case: key,
        passes: false,
        probeError: `未知 case=${key}；可选：${MODAL_OVERFLOW_CASES.map((c) => c.key).join(' / ')}`,
      })
      return
    }

    let cancelled = false
    void ask({
      title: '模态框横向溢出自检',
      message: found.message,
      confirmLabel: '确定',
      cancelLabel: '取消',
    })

    // 轮询而不是定长 sleep：Radix 的 Portal 挂载时机不是我们能假设的，
    // 而"等不到"必须走 probeError（探针故障），不能混进"溢出"这个结论。
    const deadline = performance.now() + 5000
    const tick = () => {
      if (cancelled) return
      const result = measureOnce(found.key, found.message)
      if (!result && performance.now() < deadline) {
        window.setTimeout(tick, 50)
        return
      }
      emit(
        result ?? {
          case: found.key,
          passes: false,
          probeError:
            '等不到 #ui-modal-message / #ui-modal-confirm / [data-slot="dialog-content"]——对话框没渲染出来，或选择器与组件脱节了。这是探针故障，不是溢出。',
        },
      )
    }
    const first = window.setTimeout(tick, 100)

    return () => {
      cancelled = true
      window.clearTimeout(first)
    }
  }, [selftest, ask])
}
