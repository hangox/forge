// manager/web/src/pages/releases.tsx —— CLI 发布状态页（docs/design/24 §五.2/§六.4）
//
// 【先讲意图】这一页展示“CI 构建出来了”与“大家能装到了”之间的 release 状态。
// 标准 tag 的自动化 job 会先 stage、再 activate；只有设置 FORGE_RELEASE_MANUAL、自动路径失败，
// 或运维需要恢复时，才需要有人在这里手动操作。因此本页最重要的不是"能列出所有版本"，而是
// **让 staged/published/yanked 的差异与需要人工介入的情况都可见**——全站提醒条（components/
// pending-release-notice.tsx）与本页共用同一份数据，判据都在 lib/client-releases.ts。
//
// 【判据归服务端，本页不自己算】`latest` / `stagedCount` / `seedImported` 都直接取
// GET /api/client-releases 的返回（schema/api.ts 里明写"自己算会跟服务端算的不一致"）。
// 本页因此只做两件事：把它显示出来，以及在**它自己跟 items 对不上**时把矛盾原样说出来
// （describeStoreInconsistency）——把后端的自相矛盾圆成一句正常的话，是一种沉默的坏法。
//
// 【三类"没有内容"必须长得不一样】（§十 要求的可区分性）
//   ① 后端还没有这个功能 / 路由不存在（404）      → 说这是 A 批未部署
//   ② manager 没配 FORGE_CLIENT_RELEASES_DIR（503）→ 说这是配置问题，找运维
//   ③ 真的配好、也确实一条 release 都没有          → 才允许说"尚未发布过任何版本"
// 把 ①② 显示成 ③ 会让人去查一个根本不存在的问题，所以错误分支一律先把 `code` 原文打出来。

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useSearchParams } from 'react-router-dom'
import { useState, type KeyboardEvent } from 'react'
import { Rocket, TriangleAlert } from 'lucide-react'
import type { ClientReleaseRecord } from '@schema'
import { api, ApiError } from '@/lib/api'
import { Localized, useLocale } from '@/lib/i18n'
import { useSession } from '@/lib/use-session'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { Button } from '@/components/ui/button'
import { Badge } from '@/components/ui/badge'
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card'
import { formatBytes, formatRelativeTime } from '@/lib/format'
import { describeStoreInconsistency, hasCompleteAssets, missingPlatforms, releaseStateLabel, originLabel } from '@/lib/client-releases'
import { CopyButton } from '@/components/copy-button'
import { ReleaseTokensPanel } from '@/pages/release-tokens'

function StateBadge({ item }: { item: ClientReleaseRecord }) {
  const cls =
    item.state === 'published'
      ? 'border-emerald-200 bg-emerald-50 text-emerald-700'
      : item.state === 'staged'
        ? 'border-amber-200 bg-amber-50 text-amber-800'
        : item.state === 'yanked'
          ? 'border-red-200 bg-red-50 text-red-700'
          : 'border-zinc-200 bg-zinc-50 text-zinc-500'
  return <span className={`rounded border px-1.5 py-0.5 text-[10px] font-medium ${cls}`}>{releaseStateLabel(item.state)}</span>
}

/** 发布（staged→published）。待发布卡片与版本表共用同一个按钮，不写两份（§67）。 */
function ActivateReleaseButton({ item, latest, size = 'sm' }: { item: ClientReleaseRecord; latest: ClientReleaseRecord | null; size?: 'sm' | 'default' }) {
  const qc = useQueryClient()
  const act = useMutation({
    mutationFn: () => api.activateClientRelease(item.version, latest?.version ?? null),
    onSuccess: () => qc.invalidateQueries({ queryKey: ['client-releases'] }),
  })
  const complete = hasCompleteAssets(item)
  return (
    <ConfirmDialog
      destructive={false}
      trigger={
        <Button size={size} disabled={!complete || act.isPending}>
          {act.isPending ? '发布中…' : '发布（activate）'}
        </Button>
      }
      title={`发布 ${item.version}？`}
      description={
        <>
          <span className="block">
            点下去之后 <code>latest</code> 就切到 {item.version}，所有开发机下一次 <code>forge update</code>、
            以及所有新装机器都会拿到它。这一步的影响面是全公司的开发机，不是一台服务器。
          </span>
          <span className="mt-2 block text-zinc-500">
            确认前请先在测试机上安装这个版本并完成一次真实构建。
            本次请求会带上"我此刻看到的 latest = {latest ? latest.version : '（还没有过任何已发布版本）'}"做乐观锁；
            后端发现已经不是这条会返回 409，而不是覆盖对方的判定。
          </span>
          {!complete && <span className="mt-2 block text-red-700">这条产物不齐全（缺 {missingPlatforms(item).join('、')}），请先检查 CI，不要发布。</span>}
        </>
      }
      confirmLabel="发布"
      onConfirm={async () => {
        await act.mutateAsync()
      }}
    />
  )
}

function ReleaseRow({ item, latest, isAdmin }: { item: ClientReleaseRecord; latest: ClientReleaseRecord | null; isAdmin: boolean }) {
  const qc = useQueryClient()
  const complete = hasCompleteAssets(item)
  const isLatest = latest !== null && latest.version === item.version

  const act = useMutation({
    mutationFn: (action: 'yank' | 'restore') =>
      action === 'yank' ? api.yankClientRelease(item.version) : api.restoreClientRelease(item.version, latest?.version ?? null),
    onSuccess: () => qc.invalidateQueries({ queryKey: ['client-releases'] }),
  })

  return (
    <tr className={item.state === 'staged' && complete ? 'bg-amber-50/40' : ''}>
      <td className="px-5 py-3 font-mono text-sm">
        {item.version}
        {isLatest && <span className="ml-2 rounded border border-emerald-200 bg-emerald-50 px-1.5 py-0.5 text-[10px] font-medium text-emerald-700"><Localized zh="当前 latest" en="Current latest" /></span>}
        {!complete && (
          <span className="ml-2 rounded border border-red-200 bg-red-50 px-1.5 py-0.5 text-[10px] font-medium text-red-700" title={`缺平台：${missingPlatforms(item).join('、')}`}>
            平台不齐
          </span>
        )}
      </td>
      <td className="px-2 py-3">
        <StateBadge item={item} />
      </td>
      <td className="px-2 py-3 text-xs text-zinc-500">
        {/* origin 如实显示：embedded-seed 是"这台 manager 冷启动时自带的"，不是异常，
            但和"CI 正常发布的"是两件事，看的人要分得清（§5.3）。 */}
        {originLabel(item.origin)}
        {item.activatedBy && <span className="text-zinc-400"> · 由 {item.activatedBy}</span>}
      </td>
      <td className="px-2 py-3 text-xs">
        {item.assets.length === 0 ? (
          <span className="text-zinc-400"><Localized zh="（无 asset）" en="(no asset)" /></span>
        ) : (
          <div className="space-y-0.5">
            {item.assets.map((a) => (
              // 一个 (version, platform) 只该有一行 asset；真出现重复时 key 用 index，
              // 否则 React 会因重复 key 直接报错，把一个数据问题升级成白屏。
              <div key={`${a.platform}-${a.sha256.slice(0, 8)}`} className="font-mono text-[10px] text-zinc-500" title={`sha256 ${a.sha256}`}>
                {a.platform} · {formatBytes(a.sizeBytes)} · {a.sha256.slice(0, 8)}…
              </div>
            ))}
          </div>
        )}
      </td>
      <td className="px-2 py-3 text-xs text-zinc-500">
        {formatRelativeTime(item.createdAt)}
        {item.publishedAt !== null && <div className="text-zinc-400">发布 {formatRelativeTime(item.publishedAt)}</div>}
      </td>
      <td className="px-2 py-3 text-right">
        {!isAdmin ? (
          <span className="text-xs text-zinc-400">—</span>
        ) : (
          <div className="flex justify-end gap-1.5">
            {item.state === 'staged' && <ActivateReleaseButton item={item} latest={latest} />}
            {item.state === 'published' && (
              <ConfirmDialog
                trigger={
                  <Button size="sm" variant="outline" disabled={act.isPending}>
                    下线（yank）
                  </Button>
                }
                title={`下线 ${item.version}？`}
                description={
                  <>
                    <span className="block">
                      只改状态、不删文件。下线之后 <code>latest</code> 立刻回落到剩余 published 里语义最大的那一条；
                      <Localized zh={<>已装了 {item.version} 的人<strong>不会被自动降级</strong>，需要另外通知他们手动换回稳定版。</>} en={<>Users with {item.version} installed <strong>will not be downgraded automatically</strong>; notify them to switch back manually.</>} />
                    </span>
                    {isLatest && <span className="mt-2 block text-amber-700"><Localized zh="⚠ 这条正是当前 latest——下线会立刻改变所有人下次 update 拿到的版本。" en="⚠ This is the current latest; yanking it immediately changes the version everyone receives on their next update." /></span>}
                    <span className="mt-2 block text-zinc-400"><Localized zh="这条动作刻意不带乐观锁：下线坏版本要的就是“现在生效”。" en="This action intentionally has no optimistic lock: yanking a bad version must take effect immediately." /></span>
                  </>
                }
                confirmLabel="下线"
                onConfirm={async () => {
                  await act.mutateAsync('yank')
                }}
              />
            )}
            {item.state === 'yanked' && (
              <ConfirmDialog
                destructive={false}
                trigger={
                  <Button size="sm" variant="outline" disabled={act.isPending}>
                    恢复为已发布
                  </Button>
                }
                title={`把 ${item.version} 恢复成 published？`}
                description="这是恢复已下线版本的操作。如果它重新成为语义最大的那一条，就会再次变成 latest。"
                confirmLabel="恢复"
                onConfirm={async () => {
                  await act.mutateAsync('restore')
                }}
              />
            )}
            {item.state === 'uploading' && <span className="text-[10px] text-zinc-400"><Localized zh="（还在上传，未 finalize，不可发布）" en="(still uploading; not finalized and cannot be published)" /></span>}
          </div>
        )}
      </td>
    </tr>
  )
}

function ReleasesVersions() {
  const { locale, t } = useLocale()
  const { isAdmin } = useSession()
  const { data, isLoading, isError, error, refetch, isFetching } = useQuery({
    queryKey: ['client-releases'],
    queryFn: api.clientReleases,
    retry: false, // 失败多半是"后端没这个功能/没配存储"，自动重试会把失败伪装成"还在加载"
  })

  // 这两条单行命令既要渲染、又要交给 CopyButton 复制 ⇒ 抽成常量。两处各写一遍模板串的话，
  // 改一处忘一处不会有任何东西报错（§67 那一族：同一个动作有 N 个调用点时抽成一份）。
  const installSh = `curl -fsSL ${window.location.origin}/install.sh | bash`
  const installPs1 = `irm ${window.location.origin}/install.ps1 | iex`

  return (
    <div className="space-y-6">
      <header className="flex justify-end">
        <Button variant="outline" size="sm" onClick={() => void refetch()} disabled={isFetching}>
            {locale === 'en-US' ? 'Refresh' : '刷新'}
        </Button>
      </header>

      {isLoading && <p className="text-sm text-zinc-400">{t('loading')}</p>}

      {isError && (
        <Card className="border-red-200 bg-red-50/50">
          <CardContent className="pt-4">
            <p className="flex items-center gap-2 text-sm font-medium text-red-800">
              <TriangleAlert className="size-4" aria-hidden="true" />
              <Localized zh="读不到 release store" en="Cannot read the release store" />
            </p>
            {/* 原始事实先给：错误码与 message 原文。翻译成一猜，运维就去查那件不存在的事。 */}
            <p className="mt-1 font-mono text-xs text-red-700">
              {error instanceof ApiError ? `${error.code}（HTTP ${error.status}）` : 'UNKNOWN'} · {error instanceof Error ? error.message : String(error)}
            </p>
            <p className="mt-2 text-xs text-red-700">
              {error instanceof ApiError && error.status === 404
                ? <Localized zh="这台 manager 还没有 CLI 分发端点（A 批未部署，或它比这个功能旧）。" en="This manager has no CLI distribution endpoint (the feature is not deployed, or it is older)." />
                : error instanceof ApiError && error.status === 503
                  ? <Localized zh="manager 没配置 FORGE_CLIENT_RELEASES_DIR——release 存储未启用，需要运维配好目录再重启。" en="FORGE_CLIENT_RELEASES_DIR is not configured; release storage is disabled. Ask an operator to configure it and restart." />
                  : <Localized zh="按上面那个 code 判具体原因，不要把这条读成“还没有发布过版本”。" en="Use the code above to determine the cause; do not interpret this as no versions having been published." />}
            </p>
          </CardContent>
        </Card>
      )}

      {data && (
        <>
          {/* ── 待发布：本页的主诉求，计数取服务端 ── */}
          {data.stagedCount > 0 ? (
            <Card className="border-amber-300 bg-amber-50">
              <CardHeader>
                <CardTitle className="flex items-center gap-2 text-base">
                  <Rocket className="size-4" aria-hidden="true" />
                  <Localized zh={`${data.stagedCount} 个版本已 staged、等人发布`} en={`${data.stagedCount} version(s) staged and awaiting publication`} />
                </CardTitle>
                <CardDescription>
                  CI 已经把它们推上来了，但 <code>forge update</code> 与新装机器还拿不到。这一闸门是有意留的
                  ：先在测试机上安装并完成一次真实构建，再回来点发布。放着不会出错，但会一直停在
                  "CI 绿了、大家还在用旧版"。
                </CardDescription>
              </CardHeader>
              <CardContent className="space-y-2">
                {data.items
                  .filter((i) => i.state === 'staged')
                  .map((item) => (
                    <div key={item.version} className="flex flex-wrap items-center justify-between gap-3 rounded border border-amber-200 bg-white px-3 py-2">
                      <span className="font-mono text-sm font-medium">{item.version}</span>
                      <span className="text-xs text-zinc-500">
                        构建于 {formatRelativeTime(item.createdAt)} · {hasCompleteAssets(item) ? '必需平台齐' : `平台不齐（缺 ${missingPlatforms(item).join('、')}）`} · 当前 latest：
                        {data.latest ? data.latest.version : '（还没有过）'}
                      </span>
                      {isAdmin ? <ActivateReleaseButton item={item} latest={data.latest} /> : <Badge variant="secondary"><Localized zh="需 admin 才能发布" en="Admin permission required to publish" /></Badge>}
                    </div>
                  ))}
              </CardContent>
            </Card>
          ) : (
            <p className="rounded-md border border-zinc-200 bg-white px-4 py-3 text-xs text-zinc-500">
                <Localized zh="没有待发布的版本——" en="No versions are awaiting publication — " /><code>stage-client-release</code><Localized zh=" 跑完之后这里会出现一条，页面顶部也会出现提醒。" en=" will add one here and show a notice at the top." />
            </p>
          )}

          {/* ── 当前 latest ── */}
          <Card className="max-w-3xl">
            <CardHeader>
              <CardTitle className="text-base"><Localized zh="当前 latest" en="Current latest" /></CardTitle>
              <CardDescription>
                <Localized zh="不带版本号的下载端点与 " en="The unversioned download endpoint and " /><code>forge update</code><Localized zh=" 拿到的就是这一条。" en=" return this release." />
                {data.seedImported && <Localized zh="（这台 manager 做过一次启动期种子导入——那只说明自举发生过，不代表当前 latest 是种子。）" en="(This manager imported a startup seed; that only proves bootstrap occurred, not that latest is the seed.)" />}
              </CardDescription>
            </CardHeader>
            <CardContent>
              {data.latest === null ? (
                // 只有"读成功且服务端也说没有"才允许说这句话——与上面 404/503 分开，
                // 否则三种完全不同的状态共用一句"还没有版本"，人就分不清该找谁。
                <p className="text-sm text-zinc-500"><Localized zh="release store 里还没有任何 published 版本（从未发布过，或全部已被下线）。" en="The release store has no published versions (nothing has been published, or all versions were yanked)." /></p>
              ) : (
                <div className="flex flex-wrap items-baseline gap-x-3 gap-y-1 text-sm">
                  <span className="font-mono text-lg font-semibold">{data.latest.version}</span>
                  <StateBadge item={data.latest} />
                  <span className="text-xs text-zinc-500">
                    {data.latest.origin === 'embedded-seed' ? '来自镜像内置种子（冷启动自举，不代表 CI 发过版）' : `来自 ${originLabel(data.latest.origin)}`}
                    {data.latest.publishedAt !== null && ` · 发布于 ${formatRelativeTime(data.latest.publishedAt)}`}
                    {data.latest.activatedBy && ` · 由 ${data.latest.activatedBy} 点发布`}
                  </span>
                </div>
              )}
              <div className="mt-3 rounded-md border border-zinc-200 bg-zinc-50 px-3 py-2">
                <p className="text-xs font-medium text-zinc-500"><Localized zh="新机器安装（单行）" en="Install on a new machine (one line)" /></p>
                <div className="mt-1 flex items-start gap-2">
                  <pre className="flex-1 overflow-x-auto whitespace-pre-wrap font-mono text-[11px] leading-5 text-zinc-700">{installSh}</pre>
                  <CopyButton text={installSh} size="sm" />
                </div>

                <p className="mt-2 text-xs font-medium text-zinc-500">
                  <Localized zh="Windows（PowerShell 5.1+；不需要管理员权限，也不需要 WSL / Git Bash）" en="Windows (PowerShell 5.1+; no admin rights needed, no WSL / Git Bash needed)" />
                </p>
                <div className="mt-1 flex items-start gap-2">
                  <pre className="flex-1 overflow-x-auto whitespace-pre-wrap font-mono text-[11px] leading-5 text-zinc-700">{installPs1}</pre>
                  <CopyButton text={installPs1} size="sm" />
                </div>
                <p className="mt-1 text-[11px] text-zinc-500">
                  <Localized
                    zh={<>若本机执行策略拦下 <code>.ps1</code>（把执行策略设为 <code>Restricted</code> 的机器会），先在这个窗口里跑一次
                      <code>Set-ExecutionPolicy -Scope Process Bypass</code> 再执行上面那行——它只作用于当前窗口，关掉就恢复。</>}
                    en={<>If the local execution policy blocks <code>.ps1</code> (machines set to <code>Restricted</code> will),
                      run <code>Set-ExecutionPolicy -Scope Process Bypass</code> in this window first, then run the line
                      above — it only affects the current window and reverts once you close it.</>}
                  />
                </p>
              </div>
            </CardContent>
          </Card>

          {/* ── 服务端三个值自相矛盾时，把矛盾摆在最前面 ── */}
          {describeStoreInconsistency({ items: data.items, latest: data.latest, stagedCount: data.stagedCount }) !== null && (
            <Card className="border-red-300 bg-red-50">
              <CardContent className="pt-4 text-sm text-red-800">
              <p className="font-medium"><Localized zh="release store 自身的返回互相矛盾——下面的显示不可信，请查 manager 侧：" en="The release store returned contradictory data; the display below is unreliable. Check the manager:" /></p>
                <p className="mt-1 font-mono text-xs">{describeStoreInconsistency({ items: data.items, latest: data.latest, stagedCount: data.stagedCount })}</p>
              </CardContent>
            </Card>
          )}

          {/* ── 全量版本表 ── */}
          <section className="rounded-lg border border-zinc-200 bg-white" aria-labelledby="releases-table-title">
            <div className="border-b border-zinc-200 px-5 py-4">
              <h2 id="releases-table-title" className="font-medium">
                <Localized zh={`全部版本（${data.items.length}）`} en={`All versions (${data.items.length})`} />
              </h2>
              <p className="mt-1 text-xs text-zinc-500"><Localized zh="历史版本保留（yank 只改状态不删文件）；下线最新那条之后 latest 自动回落到剩余里语义最大的一个。" en="Historical versions are retained (yank changes state without deleting files); after yanking latest, it falls back to the highest remaining version." /></p>
            </div>
            <div className="overflow-x-auto">
              <table className="w-full text-left text-sm">
                <thead className="bg-zinc-50 text-xs font-medium text-zinc-500">
                  <tr>
                <th className="px-5 py-3">{locale === 'en-US' ? 'Version' : '版本'}</th>
                <th className="px-2 py-3">{t('status')}</th>
                <th className="px-2 py-3">{locale === 'en-US' ? 'Source' : '来源'}</th>
                <th className="px-2 py-3">{locale === 'en-US' ? 'Artifacts' : '产物'}</th>
                <th className="px-2 py-3">{t('time')}</th>
                <th className="px-2 py-3 text-right">{locale === 'en-US' ? 'Actions' : '操作'}</th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-zinc-100 text-zinc-700">
                  {data.items.length === 0 && (
                    <tr>
                      <td colSpan={6} className="px-5 py-8 text-center text-zinc-400">
                        <Localized zh="还没有任何 release——CI 跑过一次 " en="No releases yet — after CI runs " /><code>stage-client-release</code><Localized zh=" 之后这里会出现一条待发布" en=" this table will show one awaiting publication" />
                      </td>
                    </tr>
                  )}
                  {data.items.map((item) => (
                    <ReleaseRow key={item.version} item={item} latest={data.latest} isAdmin={isAdmin} />
                  ))}
                </tbody>
              </table>
            </div>
            <p className="border-t border-zinc-100 px-5 py-3 text-xs text-zinc-500">
              <Localized zh={<>只读用户可以查看状态，但不能执行发布操作。<code>FORGE_RELEASE_KEY</code> 不会出现在版本操作中。</>} en={<>Readonly users can view status but cannot publish. <code>FORGE_RELEASE_KEY</code> never appears in version operations.</>} />
            </p>
          </section>
        </>
      )}
    </div>
  )
}

export default function Releases() {
  const { locale, t } = useLocale()
  const [searchParams, setSearchParams] = useSearchParams()
  const tab = searchParams.get('tab') === 'tokens' ? 'tokens' : 'versions'
  const [visitedTokens, setVisitedTokens] = useState(tab === 'tokens')
  const selectTab = (next: 'versions' | 'tokens') => {
    if (next === 'tokens') setVisitedTokens(true)
    setSearchParams(next === 'versions' ? {} : { tab: 'tokens' })
  }
  const handleTabKeyDown = (event: KeyboardEvent<HTMLButtonElement>) => {
    const tabs = Array.from(event.currentTarget.parentElement?.querySelectorAll<HTMLButtonElement>('[role="tab"]') ?? [])
    const index = tabs.indexOf(event.currentTarget)
    const nextIndex = event.key === 'ArrowRight' ? (index + 1) % tabs.length : event.key === 'ArrowLeft' ? (index - 1 + tabs.length) % tabs.length : event.key === 'Home' ? 0 : event.key === 'End' ? tabs.length - 1 : -1
    if (nextIndex < 0) return
    event.preventDefault()
    tabs[nextIndex]?.focus()
    selectTab(nextIndex === 1 ? 'tokens' : 'versions')
  }
  const tabClass = 'border-b-2 px-1 pb-2 text-sm font-medium'

  return (
    <div className="space-y-6">
      <header>
        <p className="mb-1 text-sm text-zinc-500"><Localized zh="CI 凭据负责把版本推到 staged，版本标签负责审核发布与下线" en="CI credentials push versions to staged; the versions tab handles review, publish, and yank" /></p>
        <h1 className="text-2xl font-semibold tracking-tight">{t('releases')}</h1>
      </header>
      <div className="border-b border-zinc-200" role="tablist" aria-label={locale === 'en-US' ? 'Release management' : '发布管理'}>
        <button
          type="button"
          role="tab"
          id="releases-tab-versions"
          aria-controls="releases-panel-versions"
          aria-selected={tab === 'versions'}
          tabIndex={tab === 'versions' ? 0 : -1}
          className={`mr-5 ${tabClass} ${tab === 'versions' ? 'border-zinc-900 text-zinc-950' : 'border-transparent text-zinc-500 hover:text-zinc-800'}`}
          onClick={() => selectTab('versions')}
          onKeyDown={handleTabKeyDown}
        >
          <Localized zh="版本" en="Versions" />
        </button>
        <button
          type="button"
          role="tab"
          id="releases-tab-tokens"
          aria-controls="releases-panel-tokens"
          aria-selected={tab === 'tokens'}
          tabIndex={tab === 'tokens' ? 0 : -1}
          className={`${tabClass} ${tab === 'tokens' ? 'border-zinc-900 text-zinc-950' : 'border-transparent text-zinc-500 hover:text-zinc-800'}`}
          onClick={() => selectTab('tokens')}
          onKeyDown={handleTabKeyDown}
        >
          <Localized zh="CI 凭据" en="CI credentials" />
        </button>
      </div>
      <section id="releases-panel-versions" role="tabpanel" aria-labelledby="releases-tab-versions" hidden={tab !== 'versions'}>
        <ReleasesVersions />
      </section>
      <section id="releases-panel-tokens" role="tabpanel" aria-labelledby="releases-tab-tokens" hidden={tab !== 'tokens'}>
        {visitedTokens && <ReleaseTokensPanel />}
      </section>
    </div>
  )
}
