// manager/web/src/components/telemetry-cell.tsx
//
// T7：一个 (runner, definition) 格子的渲染——prop 直接是后端的判别联合
// `TelemetrySampleView`（不是 number/number|null），让"failed 显示成 100%"这类错误在
// 类型上写不出来（team-lead T7 裁决②，反例见 disk-bar.tsx 的 `number | null` 两态型，
// 那个类型承载不了四态，failed/unsupported/stale 会被压成同一个 null）。
//
// 判断"该显示什么"的逻辑摘在 `lib/telemetry-cell-render.ts`（纯函数，可单测/可 mutation
// 测试——T7 裁决⑤的反证就锚在那一层）；本文件只负责把那个判别联合渲染成 JSX，是薄适配层。

import { formatRelativeTime } from '@/lib/format'
import { renderTelemetryCell } from '@/lib/telemetry-cell-render'
import { cn } from '@/lib/utils'
import type { TelemetrySampleView } from '@schema'

const BADGE_BASE = 'inline-flex items-center rounded px-1.5 py-0.5 text-[10px] font-medium'

const TONE_CLASS: Record<'not-planned' | 'awaiting' | 'missing' | 'error', string> = {
  'not-planned': 'text-xs text-zinc-300',
  awaiting: 'text-xs text-zinc-400',
  missing: cn(BADGE_BASE, 'border border-red-200 bg-red-50 text-red-700'),
  error: 'text-xs font-medium text-red-600',
}

export function TelemetryCell({ sample, definitionId }: { sample: TelemetrySampleView | undefined; definitionId: string }) {
  const render = renderTelemetryCell(sample, definitionId)

  switch (render.kind) {
    case 'text':
      return <span className={TONE_CLASS[render.tone]}>{render.text}</span>

    case 'value':
      return (
        <div>
          <span className="font-mono text-sm font-medium text-zinc-900">{render.text}</span>
          <p className="mt-0.5 text-[10px] text-zinc-400">{formatRelativeTime(render.receivedAt)}</p>
        </div>
      )

    case 'diagnostic':
      return (
        <div>
          <div className="flex items-center gap-1.5">
            <span className={cn(BADGE_BASE, 'border border-amber-200 bg-amber-50 text-amber-700')}>{render.stateLabel}</span>
            {render.errorCode && <span className="font-mono text-[10px] text-zinc-500">{render.errorCode}</span>}
          </div>
          <p className="mt-1 text-xs text-zinc-600">{render.summary}</p>
          <p className="mt-0.5 text-xs font-medium text-zinc-700">→ {render.nextAction}</p>
          <p className="mt-0.5 text-[10px] text-zinc-400">{formatRelativeTime(render.receivedAt)}</p>
        </div>
      )
  }
}
