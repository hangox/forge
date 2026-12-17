import type { ToastMProps } from './contracts'

/**
 * M10 `mobile/ToastM.tsx`。验收基线 14 号 §五 5.10。
 *
 * ## 它是**纯展示**的（契约 `{text, visible}`）
 * 计时与队列都不在这里：`visible` 由产出方（M11）驱动——**移动端是 2 秒**（§5.10 逐字），
 * 而 PC 侧 `useToast` 的定时是 1800ms。
 * ⚠️ 这正是本模块**没有**直接复用 `useToast()` 的原因，写在这里免得下一个来"顺手统一"：
 *   ① 它只暴露 `show()` 与一个**已经定好位**（`fixed right-4 bottom-4`）的 PC 节点，
 *      拿不到 `text`/`visible`，而契约要的正是这两样；
 *   ② 它把 1800ms 写死在内部 ⇒ 复用它要么改 PC 的时长、要么渲染出**第二个**右下角 toast。
 *   ⇒ 移动侧的时长与皮肤都不同，"各写各的展示、共用同一套语义"才是对的；
 *     真要统一，方向是把时长做成参数，而不是在移动侧套用 PC 的节点。
 *
 * ## 两条刻意的实现选择（改动前先读）
 * ① **不可见时也留在 DOM 里**（`data-state="hidden"` + 透明/位移），**不是卸载**：
 *    淡出（`opacity` + `translateY(6px)`，§5.10）需要元素在过渡期间存在；
 *    卸载就没有过渡、只会"啪"地消失。
 *    ⚠️ 这与 M6 那条约定**方向相反**（日志过滤框在非全屏时必须**不渲染**）——两条不是风格
 *    不一致，而是：那条要的是"这个元素此刻存不存在"能被断言，这条要的是一个**动画**。
 *    所以两者的判据也不同：这里断言 `data-state`，那里断言"元素查不到"。
 * ② **状态进 `data-state`**（约定 ③），不靠 `opacity` 断言：断言透明度会在改配色/改过渡时
 *    静默失去判别力，而"当前可见还是隐藏"是个语义事实。
 *
 * ⚠️ `position: absolute` 的定位祖先是 `#m-shell`（`MobileApp.tsx` 里是 `relative`）。
 * ⚠️ **安全区归本组件**（`calc(72px + env(safe-area-inset-bottom))`，§5.10）——外壳的
 *   `#m-actions` 槽位**不再**垫一份，否则刘海屏上会叠加两次（普通模拟器看不出来）。
 */
export function ToastM({ text, visible }: ToastMProps) {
  return (
    <div
      id="m-toast"
      role="status"
      aria-live="polite"
      data-state={visible ? 'visible' : 'hidden'}
      // 🔴 **逐条对齐设计稿 `design-src/Client-Web-移动端.dc.html:262`**（那一段列了全部规格）。
      // 表格放这里是为了让下一个人能一眼核对，而不是靠记忆：
      //   left:14px; right:14px        ⇒ inset-x-[14px]（**整条**，不是贴合内容的小胶囊）
      //   border-radius:10px           ⇒ rounded-[10px]（`rounded-lg` 是 8px）
      //   padding:10px 14px            ⇒ py-2.5 px-3.5
      //   font-size:13px               ⇒ text-[13px]（`text-xs` 是 12px）
      //   text-align:center            ⇒ text-center
      //   z-index:60                   ⇒ z-[60]（☝ 要**高于**全屏日志的 40 与两个弹层，
      //                                    否则 toast 会被它们压住——那是"提示看不见"而不是样式差异）
      //   box-shadow:0 10px 30px .2    ⇒ shadow-[…]
      //   transition:all .15s          ⇒ transition-all duration-150
      //   background:var(--foreground) / color:var(--background) ⇒ bg-foreground text-background
      className={[
        'pointer-events-none absolute inset-x-[14px] z-[60]',
        'rounded-[10px] bg-foreground px-3.5 py-2.5 text-center text-[13px] text-background',
        'shadow-[0_10px_30px_rgb(0_0_0_/_0.2)] transition-all duration-150',
        visible ? 'translate-y-0 opacity-100' : 'translate-y-1.5 opacity-0',
      ].join(' ')}
      style={{ bottom: 'calc(72px + env(safe-area-inset-bottom))' }}
    >
      {text}
    </div>
  )
}
