// manager/web/src/pages/runner-detail.tsx —— /runners/:id（docs/design/31 批次 2）
//
// 【为什么是"从列表里挑"（方案 A）】零后端改动，不新增 `GET /api/runners/:id`——那要走
// `manager/schema/` 的契约治理流程（zod schema + fixture + `schema:check`），改动面大一个
// 量级；`apiRunnerItem` 已经带足渲染这张卡片需要的全部字段。
//
// 【为什么固定用 includeRetired=true 那份列表】`GET /api/runners?includeRetired=true`
// 去掉的是 `WHERE retired_at IS NULL` 这个过滤条件（`manager/src/routes/api-runners.ts:26`），
// 不是另一套数据——它是**未退役 + 已退役的并集**，唯一能同时看到两种记录的查询变体。
// 这也正是 `pages/runners.tsx`"显示已退役 runner"打勾时用的同一个 query key
// （`['runners', true]`），两个页面共享缓存，不另开一份（docs/design/31 §十一末）。
//
// 【五态】见 `lib/query-state.ts` 的 `classifyEntityDetailState`：loading / error /
// not-found / retired / ready。`retired` 对齐 `docs/design/30` §36-37（软退役：行保留、
// `state='disabled'`、UI 不提供启用/改名/移除操作）——跟"不存在"必须是两句不同的话，
// 这是这个页面唯一容易踩空的地方（把两者合并成一句"不存在或已退役"就是更笨的实现，
// 过不了 docs/design/31 批次 2 验收判据 ②b）。

import { useState } from 'react'
import { Link, useParams } from 'react-router-dom'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { api, ApiError } from '@/lib/api'
import { Localized, useLocale } from '@/lib/i18n'
import { classifyEntityDetailState } from '@/lib/query-state'
import { useSession } from '@/lib/use-session'
import { DiskBar } from '@/components/disk-bar'
import { JobStatusBadge } from '@/components/job-status-badge'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { CopyLinkButton } from '@/components/copy-button'
import { Button } from '@/components/ui/button'
import { formatRelativeTime } from '@/lib/format'
import type { ApiRunnerItem } from '@schema'

/** 判据②b 的核心：区分"这个地址不对"与"这台机器已退役"——文案、下一步动作都不同
 * （§㉞：原因说错，下一步动作也跟着错）。 */
function NotFoundPanel() {
  return (
    <div className="space-y-3">
      <p className="text-sm text-zinc-700"><Localized zh="这个地址不对——没有这台 runner。" en="This address is invalid — the runner does not exist." /></p>
      <p className="text-sm text-zinc-500"><Localized zh="可能是链接输错了，也可能是链接本身从没对应过一台真实的 runner。" en="The link may be mistyped, or it may never have referred to a real runner." /></p>
      <Button variant="outline" size="sm" asChild>
        <Link to="/runners"><Localized zh="回 Runners 列表" en="Back to Runners" /></Link>
      </Button>
    </div>
  )
}

function ErrorPanel({ error, onRetry, retrying }: { error: unknown; onRetry: () => void; retrying: boolean }) {
  const { t, locale } = useLocale()
  return (
    <div className="rounded-lg border border-red-200 bg-red-50 px-4 py-3 text-sm">
      <p className="text-red-700">✕ {t('errorLoading')}：{error instanceof ApiError ? error.localizedMessage(locale) : String(error)}</p>
      <Button variant="outline" size="sm" className="mt-2" onClick={onRetry} disabled={retrying}>
        {retrying ? '重试中…' : '重试'}
      </Button>
    </div>
  )
}

/** 退役横幅——只说明状态，不提供任何操作入口（docs/design/30 §36-37：`PATCH` 拒绝修改
 * 已退役记录，UI 不该展示一个点了必定 400/409 的按钮）。管理员与只读用户看到的完全一样，
 * 这条不需要 isAdmin 分支——"不提供操作"这件事本身对所有角色都成立。 */
function RetiredBanner({ runner }: { runner: ApiRunnerItem }) {
  const at = runner.retiredAt
  return (
    <div className="rounded-lg border border-zinc-300 bg-zinc-50 px-4 py-3 text-sm">
      <p className="font-medium text-zinc-700">
        已于 {at !== null ? formatRelativeTime(at) : '未知时间'} 退役
        {runner.stateChangeReason && <>（原因：{runner.stateChangeReason}）</>}
      </p>
      <p className="mt-1 text-xs text-zinc-500">
        行记录仍保留、历史构建仍可查；退役是不可逆操作，这个页面不提供重新启用/改名/移除的入口。
      </p>
    </div>
  )
}

/** 未退役 runner 的管理操作——启用/禁用。跟 `pages/runners.tsx` 的 `RunnerCard` 用同一个
 * `api.patchRunner`，只是这里不重复它的完整交互面（tags 编辑等仍然只在列表页，避免把这个
 * 详情页变成第二份需要维护的、有大量历史注释的复杂状态机）。
 *
 * 🔴 readonly 必须看到一句显式文案，不能是空白——这正是批次 2 验收判据 ⑤ 要堵的洞
 * （`docs/design/31` §17.8：`releases.tsx` 的 `需 admin 才能发布` 是要照抄的形态，
 * 不是 `relays.tsx`/`projects.tsx` 那种只渲染一个 "—" 符号）。 */
function AdminToggle({ runner, isAdmin }: { runner: ApiRunnerItem; isAdmin: boolean }) {
  const qc = useQueryClient()
  const [reason, setReason] = useState('')

  if (!isAdmin) {
    return <span className="text-xs text-zinc-400"><Localized zh="需要 admin 权限才能启用/禁用这台 runner" en="Admin permission is required to enable or disable this runner" /></span>
  }

  const handleToggle = async (nextState: 'active' | 'disabled', r?: string) => {
    await api.patchRunner(runner.id, { state: nextState, reason: r?.trim() || undefined })
    qc.invalidateQueries({ queryKey: ['runners'] })
  }

  return runner.state === 'active' ? (
    <ConfirmDialog
      trigger={<Button size="sm" variant="outline"><Localized zh="禁用" en="Disable" /></Button>}
      title={`禁用 ${runner.name}？`}
      description="禁用后不再分配新 job，已经在跑的构建不受影响，会正常跑完。"
      confirmLabel="禁用"
      reasonField={{
        label: '原因（可选，事后排查用）',
        placeholder: '例如：镜像被清理、磁盘不足、排查中…',
        value: reason,
        onChange: setReason,
      }}
      onConfirm={async () => {
        await handleToggle('disabled', reason)
        setReason('')
      }}
    />
  ) : (
    <Button size="sm" variant="outline" onClick={() => void handleToggle('active')}>
      启用
    </Button>
  )
}

function RunnerDetailCard({ runner, isAdmin, retired }: { runner: ApiRunnerItem; isAdmin: boolean; retired: boolean }) {
  const offline = !runner.online
  const isNative = runner.executorKind === 'native'
  return (
    <div className={`rounded-lg border p-5 ${offline ? 'border-red-300 bg-red-50/40' : 'border-zinc-200 bg-white'}`}>
      <div className="flex flex-wrap items-center gap-2">
        <span className={`size-2 rounded-full ${offline ? 'bg-red-500' : 'bg-emerald-500'}`} />
        <h1 className={`text-lg font-semibold tracking-tight ${offline ? 'text-red-900' : ''}`}>{runner.name}</h1>
        {offline && (
          <span className="rounded border border-red-300 bg-red-100 px-1.5 py-0.5 text-[10px] font-medium text-red-700">
            离线 {runner.lastHeartbeatAt ? formatRelativeTime(runner.lastHeartbeatAt) : '未知'}
          </span>
        )}
        {runner.state === 'disabled' && (
          <span className="rounded border border-zinc-300 bg-zinc-100 px-1.5 py-0.5 text-[10px] font-medium text-zinc-600"><Localized zh="已禁用" en="Disabled" /></span>
        )}
        <span className="ml-auto">
          <CopyLinkButton path={`/runners/${runner.id}`} />
        </span>
      </div>

      <p className="mt-2 text-xs text-zinc-400">
        <span className="text-zinc-300"><Localized zh="登记值，已不用于连接：" en="Registered value, no longer used for connection: " /></span>
        <span className="font-mono">{runner.httpUrl.replace(/^https?:\/\//, '')}</span>
      </p>

      <div className="mt-3 grid grid-cols-2 gap-x-4 gap-y-1 text-xs text-zinc-500 sm:grid-cols-3">
        <span>执行器：{isNative ? 'native' : 'docker'}</span>
        <span>并发：{runner.currentJob ? 1 : 0}/{runner.maxConcurrent}</span>
        <span>心跳：{runner.lastHeartbeatAt ? formatRelativeTime(runner.lastHeartbeatAt) : '从未'}</span>
        <span>协议：{runner.protocol.status}</span>
        <span>隧道：{isNative ? '不适用（native 未实现反向隧道）' : runner.protocol.tunnelConnected ? '已连接' : '未连接'}</span>
      </div>

      <div className="mt-3">
        <p className="mb-1 text-xs font-medium text-zinc-500"><Localized zh="tags（影响调度）" en="tags (affects scheduling)" /></p>
        {runner.tags.length === 0 ? (
          <p className="text-xs text-zinc-400"><Localized zh="（未配置——按当前调度规则，只匹配同样没有配置 tags 的 job）" en="(not configured — current scheduling rules match only jobs without tags)" /></p>
        ) : (
          <div className="flex flex-wrap gap-1">
            {runner.tags.map((t) => (
              <span key={t} className="rounded bg-indigo-50 px-1.5 py-0.5 text-xs text-indigo-700">{t}</span>
            ))}
          </div>
        )}
        <p className="mt-2 text-xs text-zinc-400">
          完整的 tags 编辑、labels、Iroh 地址等信息请在{' '}
        <Link to="/runners" className="underline">Runners</Link> <Localized zh="列表查看那张卡片——这个详情页只做只读摘要 + 分享链接。" en="to view the card — this detail page is read-only with a share link." />
        </p>
      </div>

      <div className="mt-4">
        {runner.currentJob ? (
          <Link to={`/jobs/${runner.currentJob.jobId}`} className="block rounded-md border border-zinc-100 bg-zinc-50 px-3 py-2 hover:bg-zinc-100">
            <div className="flex items-center gap-2">
              <JobStatusBadge status={runner.currentJob.status} />
              <span className="truncate text-sm font-medium">{runner.currentJob.project}</span>
            </div>
          </Link>
        ) : (
        <p className="text-sm text-zinc-400"><Localized zh="（空闲）" en="(idle)" /></p>
        )}
      </div>

      <div className="mt-4">
        <DiskBar freePct={runner.diskFreePct} diskTotalBytes={runner.diskTotalBytes} />
      </div>

      {/* 🔴 退役 runner 不渲染这个区块——docs/design/30 §36-37：`PATCH` 拒绝修改已退役
          记录，UI 不该给出一个点了必定 400/409 的入口。RetiredBanner 已经说明了这件事，
          这里不重复、也不留一个"禁用态但其实点不动"的按钮误导人。 */}
      {!retired && (
        <div className="mt-4 flex items-center justify-end border-t border-zinc-100 pt-3">
          <AdminToggle runner={runner} isAdmin={isAdmin} />
        </div>
      )}
    </div>
  )
}

export default function RunnerDetail() {
  const { id } = useParams<{ id: string }>()
  const runnerId = id!
  const { isAdmin } = useSession()
  const { data, isLoading, error, refetch, isFetching } = useQuery({
    queryKey: ['runners', true],
    queryFn: api.runnersIncludingRetired,
  })
  const runner = data?.items.find((r) => r.id === runnerId)
  const state = classifyEntityDetailState({ isLoading, error, entity: runner })

  return (
    <div className="space-y-4">
      <p className="text-sm text-zinc-500">
        <Link to="/runners" className="hover:underline">← <Localized zh="回 Runners 列表" en="Back to Runners" /></Link>
      </p>

      {state === 'loading' && <p className="text-sm text-zinc-400"><Localized zh="加载中…" en="Loading…" /></p>}
      {state === 'error' && <ErrorPanel error={error} onRetry={() => void refetch()} retrying={isFetching} />}
      {state === 'not-found' && <NotFoundPanel />}
      {state === 'retired' && runner && (
        <>
          <RetiredBanner runner={runner} />
          <RunnerDetailCard runner={runner} isAdmin={isAdmin} retired />
        </>
      )}
      {state === 'ready' && runner && <RunnerDetailCard runner={runner} isAdmin={isAdmin} retired={false} />}
    </div>
  )
}
