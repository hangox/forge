// manager/web/src/pages/runner-telemetry.tsx —— T7「runner 资源视图」（docs/design/33 §五·T7）
//
// 🔴 独立页面/独立路由（team-lead T7 裁决①）——不塞进 /runners，也不复用那页的任何组件：
// 那页的 `RunnerCard` 链到 `/jobs/:id`，而 `GET /api/jobs/:id` 不是纯读（会推进 job 状态，
// 见 api-jobs.ts:109-112）。本页整条链路（`api.runnerTelemetry` → `GET /api/runner-telemetry`）
// 只读 `TelemetrySampleStore`/`runnersTable`，不触碰任何会改变被观察对象的路径。

import { useQuery } from '@tanstack/react-query'
import { api } from '@/lib/api'
import { Localized, useLocale } from '@/lib/i18n'
import { TelemetryCell } from '@/components/telemetry-cell'
import { telemetryDefinitionLabel } from '@/lib/telemetry-definitions'
import { formatRelativeTime } from '@/lib/format'

export default function RunnerTelemetry() {
  const { locale, t } = useLocale()
  const { data, isLoading } = useQuery({
    queryKey: ['runner-telemetry'],
    queryFn: api.runnerTelemetry,
    // ok 样本的正常节奏是 ≤10s 一条——10s 轮询跟这个节奏对齐，不会显得"页面卡在旧数据"。
    refetchInterval: 10_000,
  })

  return (
    <div className="space-y-6">
      <header>
        <p className="mb-1 text-sm text-zinc-500"><Localized zh="负载感知调度" en="Load-aware scheduling" /></p>
        <h1 className="text-2xl font-semibold tracking-tight"><Localized zh="Runner 资源" en="Runner resources" /></h1>
        {data && (
          <p className="mt-1 text-xs text-zinc-400"><Localized zh="manager 本次启动于 " en="Manager started " />{formatRelativeTime(data.managerStartedAt)}</p>
        )}
      </header>

      {isLoading && <p className="text-sm text-zinc-400">{t('loading')}</p>}

      {data && data.runners.length === 0 && <p className="text-sm text-zinc-400"><Localized zh="还没有任何已注册的 runner。" en="No registered runners yet." /></p>}

      <div className="space-y-4">
        {data?.runners.map((runner) => (
          <article key={runner.runnerId} className={`rounded-lg border p-5 ${runner.online ? 'border-zinc-200 bg-white' : 'border-red-300 bg-red-50/40'}`}>
            <div className="flex items-center gap-2">
              <span className={`size-2 rounded-full ${runner.online ? 'bg-emerald-500' : 'bg-red-500'}`} />
              <h2 className={`font-medium ${runner.online ? '' : 'text-red-900'}`}>{runner.runnerName}</h2>
              {!runner.online && (
                <span className="rounded border border-red-300 bg-red-100 px-1.5 py-0.5 text-[10px] font-medium text-red-700">{locale === 'en-US' ? 'Offline' : '离线'}</span>
              )}
            </div>

            {/* 🔴 没有空白格：data.definitions 是 registry 全集，每个 runner 的每个 definition
                都会有对应的 samples[definitionId]（服务端已经为每一格算出七态之一，
                见 api-runner-telemetry.ts），这里不需要（也不应该）自己再判断"有没有数据"。 */}
            <dl className="mt-4 grid grid-cols-1 gap-4 sm:grid-cols-2 lg:grid-cols-3">
              {data.definitions.map((definition) => (
                <div key={definition.definitionId} className="rounded-md border border-zinc-100 bg-zinc-50/50 p-3">
                  <dt className="text-xs font-medium text-zinc-500">{telemetryDefinitionLabel(definition.definitionId)}</dt>
                  <dd className="mt-1.5">
                    <TelemetryCell sample={runner.samples[definition.definitionId]} definitionId={definition.definitionId} />
                  </dd>
                </div>
              ))}
            </dl>
          </article>
        ))}
      </div>
    </div>
  )
}
