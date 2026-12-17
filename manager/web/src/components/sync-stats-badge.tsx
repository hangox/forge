// manager/web/src/components/sync-stats-badge.tsx —— 源码同步 stats 的展示徽章。
//
// 【先讲意图】把 BuildSnapshot.syncStats（mode/bytes/files）从"API 里已有、页面从来不读"
// 变成 Job 详情页"本次耗时"区域里一眼可见的一行：这次源码同步是增量还是全量、传了多少
// 字节、多少个文件。背景是用户报过"只改了几行代码却要同步两分钟"——根因是每次都在全量
// 重传 665MB，而界面上完全看不出这一点。这一项就是补这个盲区：全量 665MB 和增量 3MB
// 在界面上必须一眼能区分严重程度，而不是两行长得一样的文字。
//
// 【视觉语法】对齐 docs/design/20 §8.2 的统一格式（`增量 2.1 MiB · 104 files · 2.2s`）：
// mode 用彩色 badge 表达，字节数、文件数并排列出。严重程度靠 badge 颜色区分：
//   - incremental（增量）：emerald，正常。
//   - full（全量）：amber + 一句"整个工作区被重新传输"——这是需要用户警觉的一档，
//     它解释"为什么这么慢"，而不是只甩一个 mode 单词让用户自己猜。
//   - git-base（git 基线）：sky，信息性。
//   - none（无变更）：zinc，中性。
// 字节数沿用全站统一的 formatBytes（KB/MB/GB），跟产物区的展示单位保持一致。
//
// 【关于 git-base】协议枚举里四个值齐全（common.ts::syncMode），但当前 client 侧
// （crates/forge-client/src/sync/orchestrate.rs）实际只会产出 None/Full/Incremental 三种
// 最终 mode（git 基线对齐成功之后紧接着还是走 changeset 或 none）。这里仍然把四个值都
// 映射全，避免未来 client 开始上报 git-base 时这里渲染出 undefined 文案。

import type { SyncStats } from '@schema'
import { formatBytes } from '@/lib/format'

interface ModeStyle {
  label: string
  /** badge 配色（tailwind 类）。full 用 amber 突出严重程度，incremental 用 emerald 表示正常。 */
  badgeClass: string
  /** 需要额外解释的 mode 才填——full 是唯一一个，因为它直接回答"为什么慢"。 */
  hint: string | null
}

const MODE_STYLE: Record<SyncStats['mode'], ModeStyle> = {
  incremental: {
    label: '增量',
    badgeClass: 'border-emerald-200 bg-emerald-50 text-emerald-700',
    hint: null,
  },
  full: {
    label: '全量',
    badgeClass: 'border-amber-200 bg-amber-50 text-amber-700',
    hint: '整个工作区被重新传输',
  },
  'git-base': {
    label: 'git 基线',
    badgeClass: 'border-sky-200 bg-sky-50 text-sky-700',
    hint: null,
  },
  none: {
    label: '无变更',
    badgeClass: 'border-zinc-200 bg-zinc-100 text-zinc-600',
    hint: null,
  },
}

export function SyncStatsBadge({ stats }: { stats: SyncStats }) {
  const style = MODE_STYLE[stats.mode]
  return (
    <span className="inline-flex flex-wrap items-center gap-x-2 gap-y-1 text-xs">
      <span className={`inline-flex items-center rounded-md border px-1.5 py-0.5 font-medium ${style.badgeClass}`}>
        {style.label}
      </span>
      <span className="font-mono text-zinc-700">{formatBytes(stats.bytes)}</span>
      <span className="text-zinc-500">· {stats.files} 个文件</span>
      {style.hint !== null && <span className="text-amber-700">{style.hint}</span>}
    </span>
  )
}
