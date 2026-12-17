import { MoreHorizontal } from 'lucide-react'
import { Button } from '@/components/ui/button'
import type { ActionBarMProps } from './contracts'
import { useI18n } from '@/i18n-react'

/**
 * M7 · 底部固定操作栏（移动端唯一的写入口）。
 *
 * 验收基线：`docs/client/14-本机观察台移动端实施计划.md` §五 5.7。
 *
 * 三条容易做错的：
 *
 * 1. 🔴 **`position: absolute` 贴底，不是 `fixed`**：外壳 `#m-shell` 是 `relative` 且
 *    `max-w-[480px] mx-auto`，`fixed` 会脱离那层壳、在宽屏上跑到整页最底下（跑到 `mx-auto`
 *    的外面）。这里 `inset-x-0 bottom-0` 跟着壳走。
 * 2. 🔴 **安全区写在这一层**：`calc(10px + env(safe-area-inset-bottom))`——刘海屏底部那条横条
 *    会盖住按钮下沿的点击面积。⚠️ M0 的 `#m-actions` 插槽上**也**有一份
 *    `padding-bottom: env(safe-area-inset-bottom)`，两处叠加会把底部顶高一个安全区
 *    （见下方注释的"集成注意"）。我这里按 §5.7 的原样实现，不去动别人的文件。
 * 3. 🔴 **`canCancel` 决定"这一格在不在"，不是"按钮灰不灰"**：进行中才出现取消
 *    （§5.7 + `contracts.ts` 那段注释）；「已经取消掉了」只由服务端终态事件说，这里不伪造。
 *
 * 禁用口径与 PC 侧 B3/B4 完全一致（`contracts.ts` 里 `writesDisabled` 那段）：
 * 断连 / 本机没有任何记录 ⇒ 写操作整体不可用，**且必须说明原因**（`title`）。
 * 移动端底部栏是唯一写入口，少了这条就会出现"顶栏说未连接、底部栏照样能点重跑"的自相矛盾。
 */
export function ActionBarM({
  canCancel,
  cancelBusy,
  rerunBusy,
  writesDisabled,
  writeBlockReason,
  onCancel,
  onRerun,
  onTermHere,
  onOpenMenu,
}: ActionBarMProps) {
  const { t } = useI18n()
  // 原因只在"确实禁用"时才进 title——否则会把一句没人看的解释挂在一个能点的按钮上。
  const blockedTitle = writesDisabled ? (writeBlockReason ?? undefined) : undefined
  return (
    <div
      id="m-actionbar"
      data-state={writesDisabled ? 'disabled' : 'ready'}
      // 集成注意：M0 的 #m-actions 插槽已含一份 env(safe-area-inset-bottom)；
      // 若两处都生效则底部会多顶一个安全区。判据：模拟器上量按钮下沿到屏幕底的距离，
      // 应等于「10px + 一个安全区」而不是「10px + 两个」。
      className="absolute inset-x-0 bottom-0 flex items-stretch gap-2 border-t border-border bg-background px-2.5 pt-2.5"
      style={{ paddingBottom: 'calc(10px + env(safe-area-inset-bottom))' }}
    >
      {canCancel ? (
        <Button
          id="m-action-cancel"
          type="button"
          variant="destructive"
          // busy 期间禁用：不做的话第二次点击会再发一次取消请求（PC 侧同一处的防重口径）。
          disabled={writesDisabled || cancelBusy}
          title={blockedTitle}
          aria-busy={cancelBusy}
          data-state={cancelBusy ? 'busy' : 'idle'}
          onClick={onCancel}
          // 44px 高（§5.7）+ 等分；busy 时 opacity .5（不吃 disabled 的样式，
          // 免得"禁用"与"在飞"两种语义共用一个视觉）。
          className={`h-11 flex-1${cancelBusy ? ' opacity-50' : ''}`}
        >
          {cancelBusy ? t('取消中…') : t('取消')}
        </Button>
      ) : null}

      <Button
        id="m-action-rerun"
        type="button"
        variant="outline"
        disabled={writesDisabled || rerunBusy}
        title={blockedTitle}
        aria-busy={rerunBusy}
        data-state={rerunBusy ? 'busy' : 'idle'}
        onClick={onRerun}
        className={`h-11 flex-1${rerunBusy ? ' opacity-50' : ''}`}
      >
        {rerunBusy ? t('发起中…') : t('重跑')}
      </Button>

      {/* 「在终端重跑」= 打开终端弹层并预填当前 cwd / 命令（§5.7）。primary 实底，
          它是这一屏里唯一"换个地方继续干活"的动作，给最强的视觉权重。 */}
      <Button
        id="m-action-term"
        type="button"
        variant="default"
        disabled={writesDisabled}
        title={blockedTitle}
        data-state={writesDisabled ? 'blocked' : 'ready'}
        onClick={onTermHere}
        className="h-11 flex-1"
      >
        {t('在终端重跑')}
      </Button>

      {/* 第 4 颗「⋯」（2026-09-15「管理构建历史」移动端一轮）：「复制 jobId」/「复制进度链接」
          /「删除这条记录…」。它打开的是底部菜单（`ActionSheetM`），不是第二组动作。
          🔴 三条尺寸/可用性约束，都写在这里，改了要一起想：
          ① **不参与 `flex-1` 等分**（固定 44×44）——它是个图标键，跟三个文字键不是一类。
             ⚠️ **"加了它之后那三个文字键会不会被挤坏"这一段是推的、没有量过**：
             三个 `flex-1` 的 `min-width:auto` 意味着各自有内容硬下限，一旦
             「三个 min-content 之和 + 44 + gap + 2×padding」超过屏宽，**溢出的是整行**
             而不是把某个按钮折行。按 375px 估算够用，320px 已经贴得很近——但那是估算
             （依赖字号与实际字体渲染，代码层面排除不了）。
             🔴 **既有测试证明不了这件事**：`ActionBarM.test.tsx` 钉的是 `flex-1` / `w-11` /
             `h-11` 这些**策略**，不是实际宽度（jsdom 不做布局，量不出真实宽度）。
             ⇒ 窄屏（尤其 320px）的实测归 qa：三个按钮有没有换行/溢出、「在终端重跑」是否
             完整、「取消」是否仍点得到。（2026-09-15 复核指出这一段原先是当结论写的。）
          ② **它自己禁用与否只看"能不能点"**，不看 `writesDisabled`：复制两个动作在断连时
             照样该能用（与 PC 侧 `DetailHeader` 那颗菜单一致）。该禁用的是菜单**里面**
             的"删除这条记录…"那一行。
          ③ `aria-label` 与 `title` 都给：它没有可见文字，两者缺一个都会让"这颗按钮是什么"
             在无障碍树里空着（PC 侧 `HistoryMenuTrigger` 同样两个都给了）。 */}
      <Button
        id="m-action-more"
        type="button"
        variant="outline"
        title="更多操作"
        aria-label="更多操作"
        onClick={onOpenMenu}
        className="h-11 w-11 shrink-0 px-0"
      >
        <MoreHorizontal className="size-4" />
      </Button>
    </div>
  )
}
