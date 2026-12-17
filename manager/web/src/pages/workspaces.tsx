// manager/web/src/pages/workspaces.tsx —— 05 篇「6. Workspaces（/workspaces）」
//
// 按 runner 分组，组内按 lastBuildAt 倒序。"该开发机有活跃 job 时回收按钮禁用"
// 【推断，见下】：/api/workspaces 本身不带任何"是否在构建中"的信号，唯一能用的信号是
// /api/runners 里每个 runner 附带的单个 currentJob（"这台 runner 上正在跑的 job"）——
// 用它按 deviceId+project 匹配同一个 workspace 行，命中就禁用回收。这只覆盖"正在 running"
// 这一种情况，覆盖不到"已 assigned 但还没真正 running"之类的中间态（契约里没有更细的信号），
// 是本实现在给定接口下的合理近似，不是完整语义。

import { useState } from 'react'
import { ChevronDown } from 'lucide-react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { api } from '@/lib/api'
import { Localized, useLocale } from '@/lib/i18n'
import { useSession } from '@/lib/use-session'
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from '@/components/ui/collapsible'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { Button } from '@/components/ui/button'
import { DiskBar } from '@/components/disk-bar'
import { formatBytes, formatRelativeTime, truncateHash } from '@/lib/format'
import type { ApiRunnerItem, Workspace } from '@schema'

function WorkspaceRow({
  ws,
  runner,
  isAdmin,
  pending,
  onReclaim,
}: {
  ws: Workspace
  runner: ApiRunnerItem | undefined
  isAdmin: boolean
  pending: boolean
  onReclaim: () => Promise<void>
}) {
  const { locale } = useLocale()
  const active = runner?.currentJob?.projectId === ws.projectId && runner?.currentJob?.project === ws.project

  return (
    <tr className={pending ? 'opacity-40' : ''}>
      <td className="px-4 py-2.5 font-mono text-xs">{ws.projectId}</td>
      <td className="px-4 py-2.5">{ws.project}</td>
      <td className="px-4 py-2.5 font-mono text-xs" title={ws.workspaceTag}>{truncateHash(ws.workspaceTag, 8, 4)}</td>
      <td className="px-4 py-2.5 font-mono text-xs">{formatBytes(ws.bytes)}</td>
      <td className="px-4 py-2.5 text-xs text-zinc-500">{formatRelativeTime(ws.lastBuildAt)}</td>
      <td className="px-4 py-2.5 font-mono text-xs" title={ws.syncedCommit ?? undefined}>
        {ws.syncedCommit ? truncateHash(ws.syncedCommit, 7, 0) : '—'}
      </td>
      <td className="px-4 py-2.5 text-right">
        {isAdmin && (
          pending ? (
            <span className="text-xs text-zinc-400"><Localized zh="待回收…" en="Pending reclaim…" /></span>
          ) : (
            <ConfirmDialog
              trigger={
                <Button size="sm" variant="outline" disabled={active} title={active ? (locale === 'en-US' ? 'This development machine has an active build on this runner' : '该开发机在这台 runner 上有活跃构建') : undefined}>
                  <Localized zh="回收" en="Reclaim" />
                </Button>
              }
              title={locale === 'en-US' ? 'Reclaim this workspace?' : '回收这个 workspace？'}
              description={locale === 'en-US' ? 'The next build from this development machine on this runner will have a cold start after deletion (the git baseline remains).' : '删除后该开发机在这台 runner 上的下次构建将经历一次冷启动（git 基线仍在，约数秒~数十秒）。'}
              confirmLabel={locale === 'en-US' ? 'Reclaim' : '回收'}
              onConfirm={onReclaim}
            />
          )
        )}
      </td>
    </tr>
  )
}

export default function Workspaces() {
  const { locale, t } = useLocale()
  const { isAdmin } = useSession()
  const qc = useQueryClient()
  const [pendingKeys, setPendingKeys] = useState<Set<string>>(new Set())

  const workspacesQuery = useQuery({
    queryKey: ['workspaces'],
    queryFn: api.workspaces,
    // 同 relays/reports 列表：500 是部署/配置缺陷不是瞬时抖动，自动重试只会把失败伪装成加载中
    // （§8.3），重试交给显式按钮。
    retry: false,
  })
  const runnersQuery = useQuery({ queryKey: ['runners'], queryFn: api.runners })

  const runners = runnersQuery.data?.items ?? []
  const workspaces = workspacesQuery.data?.items ?? []
  const workspacesError = workspacesQuery.isError
    ? workspacesQuery.error instanceof Error
      ? workspacesQuery.error.message
      : String(workspacesQuery.error)
    : null

  const grouped = new Map<string, Workspace[]>()
  for (const ws of workspaces) {
    const list = grouped.get(ws.runnerId) ?? []
    list.push(ws)
    grouped.set(ws.runnerId, list)
  }
  for (const list of grouped.values()) {
    list.sort((a, b) => b.lastBuildAt - a.lastBuildAt)
  }

  const keyOf = (ws: Workspace) => `${ws.runnerId}/${ws.projectId}/${ws.workspaceTag}`

  const handleReclaim = async (ws: Workspace) => {
    const key = keyOf(ws)
    setPendingKeys((s) => new Set(s).add(key))
    await api.reclaimWorkspace({ runnerId: ws.runnerId, projectId: ws.projectId, workspaceTag: ws.workspaceTag })
    qc.invalidateQueries({ queryKey: ['workspaces'] })
  }

  return (
    <div className="space-y-6">
      <header className="flex items-start justify-between">
        <div>
          <p className="mb-1 text-sm text-zinc-500"><Localized zh="runner 上的工作区" en="Runner workspaces" /></p>
          <h1 className="text-2xl font-semibold tracking-tight">{t('workspaces')}</h1>
        </div>
        <Button variant="outline" size="sm" onClick={() => qc.invalidateQueries({ queryKey: ['workspaces'] })}>
          {locale === 'en-US' ? 'Refresh' : '刷新'}
        </Button>
      </header>

      {[...grouped.entries()].map(([runnerId, list]) => {
        const runner = runners.find((r) => r.id === runnerId)
        return (
          <Collapsible key={runnerId} defaultOpen className="rounded-lg border border-zinc-200 bg-white">
            <CollapsibleTrigger className="group flex w-full items-center justify-between gap-6 px-5 py-4 text-left">
              <div className="flex items-center gap-2">
                <ChevronDown className="size-4 text-zinc-400 transition-transform group-data-[state=closed]:-rotate-90" aria-hidden="true" />
                <span className="font-medium">{runner?.name ?? runnerId}</span>
                {runner && !runner.online && <span className="text-xs text-zinc-400"><Localized zh="（离线）" en="(offline)" /></span>}
              </div>
              {runner?.diskFreePct !== undefined && runner?.diskFreePct !== null && (
                <div className="w-48"><DiskBar freePct={runner.diskFreePct} diskTotalBytes={runner.diskTotalBytes} size="sm" /></div>
              )}
            </CollapsibleTrigger>
            <CollapsibleContent>
              {/* 见 jobs.tsx 同一处注释。这一页是实测被裁的那个：1024px 下表自然宽 891px、
                  容器 734px，「回收」按钮完全不可达。 */}
              <div className="overflow-x-auto border-t border-zinc-200">
                <table className="w-full text-left text-sm">
                  <thead className="bg-zinc-50 text-xs font-medium text-zinc-500">
                    <tr>
                      <th className="px-4 py-2.5">{locale === 'en-US' ? 'Project ID' : '项目ID'}</th>
                      <th className="px-4 py-2.5">{locale === 'en-US' ? 'Project' : '项目'}</th>
                      <th className="px-4 py-2.5">{locale === 'en-US' ? 'Workspace path' : '工作目录'}</th>
                      <th className="px-4 py-2.5">{locale === 'en-US' ? 'Size' : '大小'}</th>
                      <th className="px-4 py-2.5">{locale === 'en-US' ? 'Latest build' : '最近构建'}</th>
                      <th className="px-4 py-2.5">commit</th>
                      <th className="px-4 py-2.5 text-right"></th>
                    </tr>
                  </thead>
                  <tbody className="divide-y divide-zinc-100 text-zinc-700">
                    {list.map((ws) => (
                      <WorkspaceRow
                        key={keyOf(ws)}
                        ws={ws}
                        runner={runner}
                        isAdmin={isAdmin}
                        pending={pendingKeys.has(keyOf(ws))}
                        onReclaim={() => handleReclaim(ws)}
                      />
                    ))}
                  </tbody>
                </table>
              </div>
            </CollapsibleContent>
          </Collapsible>
        )
      })}

      {workspacesError && (
        <div className="rounded-lg border border-zinc-200 bg-white px-5 py-8 text-center">
          <p className="text-red-600">✕ <Localized zh="加载失败：" en="Failed to load: " />{workspacesError}</p>
          <Button
            variant="outline"
            size="sm"
            className="mt-2"
            onClick={() => void workspacesQuery.refetch()}
            disabled={workspacesQuery.isFetching}
          >
            {workspacesQuery.isFetching ? <Localized zh="重试中…" en="Retrying…" /> : <Localized zh="重试" en="Retry" />}
          </Button>
        </div>
      )}

      {grouped.size === 0 && !workspacesQuery.isLoading && !workspacesError && (
        <p className="text-sm text-zinc-400">{t('noWorkspaces')}</p>
      )}
    </div>
  )
}
