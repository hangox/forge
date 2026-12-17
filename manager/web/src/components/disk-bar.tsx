// manager/web/src/components/disk-bar.tsx
//
// 磁盘水位条（05 篇「Runners」）：free% >25 绿、10~25 黄+⚠、<10 红+"已停止分配"。
// 这是"磁盘水位是第一约束"（design/06）的可视化，Runners 卡片与 Workspaces 分组头复用
// （组件复用总表）。

import { cn } from '@/lib/utils'
import { diskBarState, type DiskLevel } from '@/lib/disk'
import { Localized } from '@/lib/i18n'

const BAR_COLOR: Record<DiskLevel, string> = {
  ok: 'bg-emerald-500',
  warn: 'bg-amber-500',
  critical: 'bg-red-500',
}

export function DiskBar({
  freePct,
  diskTotalBytes,
  size = 'default',
  className,
}: {
  freePct: number | null
  diskTotalBytes: number | null
  size?: 'default' | 'sm'
  className?: string
}) {
  const state = diskBarState(freePct, diskTotalBytes)
  if (state.kind === 'unknown') {
    return <span className={cn('text-xs text-zinc-400', className)}><Localized zh="磁盘信息未知（runner 未上报磁盘状态，可能是旧版 runner 或读取失败）" en="Disk information unavailable (the runner did not report disk state, or is an older version)" /></span>
  }

  const { freePct: knownFreePct, level } = state
  return (
    <div className={cn('w-full', className)}>
      <div className="mb-1.5 flex items-center justify-between text-xs">
        <span className="text-zinc-500"><Localized zh="磁盘" en="Disk" /></span>
        <span className={cn('font-mono', level === 'critical' && 'font-medium text-red-600', level === 'warn' && 'font-medium text-amber-600', level === 'ok' && 'text-zinc-500')}>
          {knownFreePct.toFixed(0)}% <Localized zh="空闲" en="free" />
          {level === 'warn' && ' ⚠'}
          {level === 'critical' && <Localized zh=" ⚠ 已停止分配" en=" ⚠ Allocation stopped" />}
        </span>
      </div>
      <div className={cn('overflow-hidden rounded-full bg-zinc-100', size === 'sm' ? 'h-1.5' : 'h-2')}>
        <div className={cn('h-full rounded-full', BAR_COLOR[level])} style={{ width: `${Math.min(100, Math.max(0, knownFreePct))}%` }} />
      </div>
    </div>
  )
}
