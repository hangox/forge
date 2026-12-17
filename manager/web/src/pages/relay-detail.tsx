// manager/web/src/pages/relay-detail.tsx —— /relays/:id（docs/design/31 批次 2）
//
// 方案 A：零后端改动，从 `GET /api/relays` 的列表里挑。
//
// 🔴 **relay 跟 runner 不同构的地方，动手前必须知道**：`GET /api/relays`
// （`manager/src/routes/api-relays.ts:192-205`）**无条件** `filter((r) => r.removedAt ===
// null)`——**没有** `includeRemoved=true` 这类参数（runner 有 `includeRetired`，relay 没有
// 对应物）。这意味着"已被删除的 relay"在这个页面眼里**结构上看不到**，跟"这个 id 从没
// 存在过"完全同形——`classifyEntityDetailState` 对 relay 只会给出 `not-found`，永远不会
// 给出 `retired`（那个态目前只有 runner 用得到）。**这不是本批次要修的缺陷**（修需要新增
// 后端参数，违反"方案 A 零后端改动"的决定），但下面 `NotFoundPanel` 的文案必须诚实地
// 承认这个歧义，不能像 runner 那样自信地说"这个地址不对"——它也可能曾经真实存在过。

import { Link, useParams } from 'react-router-dom'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { api, ApiError } from '@/lib/api'
import { Localized, useLocale } from '@/lib/i18n'
import { classifyEntityDetailState } from '@/lib/query-state'
import { useSession } from '@/lib/use-session'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { CopyLinkButton } from '@/components/copy-button'
import { Button } from '@/components/ui/button'
import { formatRelativeTime } from '@/lib/format'

function NotFoundPanel() {
  return (
    <div className="space-y-3">
      {/* 措辞刻意不写死"不存在"——见文件头：relay 的移除在这份列表里结构性不可见，
          这个 id 可能从没存在过，也可能存在过、已经被删除。 */}
      <p className="text-sm text-zinc-700"><Localized zh="这个地址不对，或者对应的 relay 已被移除。" en="This address is invalid, or the relay has been removed." /></p>
      <p className="text-sm text-zinc-500">
        relay 的移除记录不出现在这份列表里，这个页面没法区分"链接输错了"和"曾经存在、后来被删除了"这两种情况。
      </p>
      <Button variant="outline" size="sm" asChild>
        <Link to="/relays"><Localized zh="回 Relays 列表" en="Back to Relays" /></Link>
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

interface RelayDetailData {
  id: string
  url: string
  name: string | null
  groupKey: string | null
  addedAt: number
  addedBy: string | null
  runners: string[]
  suggestedName: string | undefined
}

/** 删除——admin-only，readonly 必须看到显式文案（批次 2 验收判据 ⑤）。 */
function DeleteAction({ relay }: { relay: RelayDetailData }) {
  const qc = useQueryClient()
  const remove = async (force: boolean) => {
    await api.deleteRelay(relay.id, force)
    await qc.invalidateQueries({ queryKey: ['relays'] })
  }
  return (
    <ConfirmDialog
      trigger={<Button size="sm" variant="outline"><Localized zh="删除" en="Delete" /></Button>}
      title={`删除 ${relay.url}？`}
      description={
        <>
          软删除，可用「重新添加同一 URL」撤销。
          {relay.runners.length > 0 && (
            <span className="mt-1 block text-amber-600">
              ⚠ 仍有 {relay.runners.length} 台 runner 挂着它（{relay.runners.join('、')}）——
              删除会让它们的地址上报开始被拒；未迁移完会被 409 拦下，确认要强行删除（这些 runner 将降级到 HTTP 路径）请再点一次确认。
            </span>
          )}
        </>
      }
      confirmLabel="删除"
      onConfirm={() => remove(false)}
    />
  )
}

function RelayDetailCard({ relay, isAdmin }: { relay: RelayDetailData; isAdmin: boolean }) {
  const displayName = relay.name ?? relay.suggestedName
  return (
    <div className="rounded-lg border border-zinc-200 bg-white p-5">
      <div className="flex flex-wrap items-center gap-2">
        <h1 className="text-lg font-semibold tracking-tight font-mono">{relay.url}</h1>
        <span className="ml-auto">
          <CopyLinkButton path={`/relays/${relay.id}`} />
        </span>
      </div>

      <p className="mt-2 text-sm text-zinc-600">
        {displayName ? (
          <>
            机器名：{displayName}
            {relay.name === null && <span className="ml-1 text-xs text-zinc-400"><Localized zh="（自动匹配，未人工确认）" en="(automatically matched, not confirmed)" /></span>}
          </>
        ) : (
          <span className="text-zinc-400"><Localized zh="未命名（未人工确认，也没有自动匹配到）" en="Unnamed (not confirmed and no automatic match)" /></span>
        )}
      </p>

      <div className="mt-3 grid grid-cols-2 gap-x-4 gap-y-1 text-xs text-zinc-500 sm:grid-cols-3">
        <span>加入于 {formatRelativeTime(relay.addedAt)}</span>
        <span>来源：{relay.addedBy ?? '—'}</span>
        <span>分组：{relay.groupKey ?? '（未分组）'}</span>
      </div>

      <div className="mt-4">
        <p className="mb-1 text-xs font-medium text-zinc-500">使用中的 runner（{relay.runners.length}）</p>
        {relay.runners.length === 0 ? (
          <p className="text-xs text-zinc-400"><Localized zh="0 台——可能是新加还没人用，也可能是没人愿意用" en="0 — it may be newly added, or no one may be using it" /></p>
        ) : (
          <div className="flex flex-wrap gap-1">
            {relay.runners.map((r) => (
              <span key={r} className="rounded bg-zinc-100 px-1.5 py-0.5 text-xs text-zinc-700">{r}</span>
            ))}
          </div>
        )}
      </div>

      <div className="mt-4 flex items-center justify-end border-t border-zinc-100 pt-3">
        {!isAdmin ? (
          <span className="text-xs text-zinc-400"><Localized zh="需要 admin 权限才能删除这条 relay" en="Admin permission is required to delete this relay" /></span>
        ) : (
          <DeleteAction relay={relay} />
        )}
      </div>
    </div>
  )
}

export default function RelayDetail() {
  const { id } = useParams<{ id: string }>()
  const relayId = id!
  const { isAdmin } = useSession()
  const { data, isLoading, error, refetch, isFetching } = useQuery({ queryKey: ['relays'], queryFn: api.relays })

  const row = data?.items.find((r) => r.id === relayId)
  const detail: RelayDetailData | undefined = row
    ? {
        id: row.id,
        url: row.url,
        name: row.name,
        groupKey: row.groupKey,
        addedAt: row.addedAt,
        addedBy: row.addedBy,
        runners: data?.runnerUsage.find((u) => u.url === row.url)?.runners ?? [],
        suggestedName: data?.suggestedNames.find((s) => s.url === row.url)?.name,
      }
    : undefined
  // relay 没有 retiredAt 概念（见文件头：已移除的行结构上看不到），永远传 null。
  const state = classifyEntityDetailState({ isLoading, error, entity: detail && { retiredAt: null } })

  return (
    <div className="space-y-4">
      <p className="text-sm text-zinc-500">
        <Link to="/relays" className="hover:underline">← <Localized zh="回 Relays 列表" en="Back to Relays" /></Link>
      </p>

      {state === 'loading' && <p className="text-sm text-zinc-400"><Localized zh="加载中…" en="Loading…" /></p>}
      {state === 'error' && <ErrorPanel error={error} onRetry={() => void refetch()} retrying={isFetching} />}
      {state === 'not-found' && <NotFoundPanel />}
      {(state === 'ready' || state === 'retired') && detail && <RelayDetailCard relay={detail} isAdmin={isAdmin} />}
    </div>
  )
}
