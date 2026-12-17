// manager/web/src/pages/release-tokens.tsx —— 发布凭据管理（docs/design/24 §六.5）
//
// 【先讲意图】这条凭据的权限是"**向所有开发机推送可执行代码**"：拿到它就能 PUT 一个二进制进
// release store，再由人点发布之后全公司的 `forge update` 都会装上它。所以它的管理形状必须跟
// 其它身份/权限主体一致——库里只存 hash、明文只在创建那一次返回、撤销是软删（可审计、立即
// 生效、不可恢复）。这一页存在的理由就是把这件事放到一个有入口的地方，而不是让人去服务器上
// 手插一行 token 记录。
//
// 【形状照抄 projects.tsx 的项目 token 那一段，不发明新范式】三段都一样：一次性明文展示块 +
// 列表 + 撤销。UI 上多出来的只有一句"填去哪"——因为这个值的使用方不是人，是 GitLab CI。
//
// 【"最近使用"这一列在这页比在别处更有用】它是唯一的证据能回答"这条凭据 CI 还在不在用"：
// 撤销前先看它，能避免把 CI 正在用的那一条收掉（GitLab 的 CI 变量改了值之后，
// **排队中的 pipeline 仍用旧值**，所以正确顺序是"先创建新的 → 改 GitLab 变量 → 看新值被用过
// → 再撤销旧的"，不是反过来）。页面把这条写在撤销确认框里，因为那正是做决定的那一刻。

import { useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { KeyRound, TriangleAlert } from 'lucide-react'
import { api, ApiError } from '@/lib/api'
import { Localized, useLocale } from '@/lib/i18n'
import { useSession } from '@/lib/use-session'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card'
import { formatRelativeTime } from '@/lib/format'

export function ReleaseTokensPanel() {
  const { locale, t } = useLocale()
  const { isAdmin } = useSession()
  const qc = useQueryClient()
  const [name, setName] = useState('')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  // 明文只在这一次响应里出现（库里存的是 hash，之后任何接口都拿不回来）。存 state 而不是
  // 写进 localStorage：刷新即失，不给它多一个能被别处读到的落点。
  const [created, setCreated] = useState<{ tokenId: string; token: string } | null>(null)

  const { data, isLoading, isError, error: listError, refetch, isFetching } = useQuery({
    queryKey: ['release-tokens'],
    queryFn: api.releaseTokens,
    retry: false, // 503（未启用）这类失败自动重试只会把它伪装成"还在加载"
  })

  const revoke = useMutation({
    mutationFn: (id: string) => api.revokeReleaseToken(id),
    onSettled: () => qc.invalidateQueries({ queryKey: ['release-tokens'] }),
  })

  const create = async () => {
    if (name.trim() === '') return
    setBusy(true)
    setError(null)
    try {
      const res = await api.createReleaseToken(name.trim())
      setCreated(res)
      setName('')
      qc.invalidateQueries({ queryKey: ['release-tokens'] })
    } catch (e) {
      setError(e instanceof ApiError ? `${e.code}：${e.message}` : e instanceof Error ? e.message : String(e))
    } finally {
      setBusy(false)
    }
  }

  const items = data?.items ?? []
  const active = items.filter((t) => t.revokedAt === null)

  return (
    <div className="space-y-6">
      {/*
        页内 header 已删（560c2613）：这里现在是 Releases 页「CI 凭据」标签下的面板，
        标题与副标题由那一层的 tab 外壳提供——留着会出现两个 h1。
      */}
      {isAdmin && (
        <Card className="max-w-2xl">
          <CardHeader>
            <CardTitle className="flex items-center gap-2 text-base">
              <KeyRound className="size-4" aria-hidden="true" />
              <Localized zh="创建一条发布凭据" en="Create a release credential" />
            </CardTitle>
            <CardDescription>
              <Localized zh="明文只在这次响应里出现一次；如果没有保存好，需要重新创建一条。" en="The plaintext appears only in this response; if it is not saved, create a new credential." />
            </CardDescription>
          </CardHeader>
          <CardContent className="space-y-3">
            <div className="flex gap-2">
              <Input
                placeholder={locale === 'en-US' ? 'Name, e.g. gitlab-stage-client-release' : '名字，如 gitlab-stage-client-release'}
                value={name}
                onChange={(e) => setName(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === 'Enter') void create()
                }}
              />
              <Button onClick={() => void create()} disabled={busy || name.trim() === ''}>
                {busy ? (locale === 'en-US' ? 'Creating…' : '创建中…') : (locale === 'en-US' ? 'Create' : '创建')}
              </Button>
            </div>

            {error && <p className="text-sm text-red-600">✕ {error}</p>}

            {created && (
              <div className="space-y-2 rounded border bg-zinc-50 p-3">
                <p>
                  <Localized zh="✓ 已创建 " en="✓ Created " /><span className="font-mono text-xs">{created.tokenId}</span>
                </p>
                <p className="text-sm"><Localized zh="把这个值填进 GitLab 的 " en="Put this value in GitLab " /><strong>Settings → CI/CD → Variables</strong><Localized zh=" 的 " en=" as " /><code className="rounded bg-zinc-200 px-1">FORGE_RELEASE_KEY</code><Localized zh="（" en=" (" /><strong>Masked + Protected</strong><Localized zh="）：" en="):" /></p>
                <pre className="overflow-x-auto rounded bg-zinc-900 p-2 text-xs leading-relaxed text-zinc-100">{created.token}</pre>
                <p className="text-xs text-zinc-500">
                  <Localized zh={<>Masked 让它不进 job log 明文，Protected 让它只对 protected tag 上的 pipeline 可见——这个凭据可以把可执行版本推送给所有开发机，请按 CI 的敏感变量规范保存。触发它的 <code>v*</code> tag 也要一并设成 protected tag，只设变量不设 tag 等于没设。</>} en={<>Masked keeps it out of job logs, and Protected limits it to protected-tag pipelines. This credential can push executable versions to every development machine, so store it following CI sensitive-variable rules. Mark the <code>v*</code> tag it triggers as protected too; setting the variable alone is not enough.</>} />
                </p>
                <p className="text-xs text-amber-700">
                  <Localized zh="⚠ 明文到此为止：关掉这个提示就再也取不回来了。GitLab 侧的变量值也看不到（Masked），所以现在这一步没做完就得重建一条。" en="⚠ This is the last time the plaintext is shown. Closing this notice loses it permanently; if setup is not complete, create another credential." />
                </p>
              </div>
            )}
          </CardContent>
        </Card>
      )}

      <section className="rounded-lg border border-zinc-200 bg-white" aria-labelledby="release-tokens-list-title">
        <div className="flex items-center justify-between border-b border-zinc-200 px-5 py-4">
          <h2 id="release-tokens-list-title" className="font-medium"><Localized zh={`已签发的发布凭据（${active.length} 条在用 / 共 ${items.length} 条）`} en={`Issued release credentials (${active.length} active / ${items.length} total)`} /></h2>
          <Button variant="outline" size="sm" onClick={() => void refetch()} disabled={isFetching}>
            {isFetching ? (locale === 'en-US' ? 'Refreshing…' : '刷新中…') : (locale === 'en-US' ? 'Refresh' : '刷新')}
          </Button>
        </div>
        <div className="overflow-x-auto">
          <table className="w-full text-left text-sm">
            <thead className="bg-zinc-50 text-xs font-medium text-zinc-500">
              <tr>
                <th className="px-5 py-3">{locale === 'en-US' ? 'Name' : '名字'}</th>
                <th className="px-2 py-3">{locale === 'en-US' ? 'Created' : '创建时间'}</th>
                <th className="px-2 py-3">{locale === 'en-US' ? 'Last used' : '最近使用'}</th>
                <th className="px-2 py-3 text-right">{locale === 'en-US' ? 'Actions' : '操作'}</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-zinc-100 text-zinc-700">
              {isLoading && (
                <tr>
                  <td colSpan={4} className="px-5 py-8 text-center text-zinc-400">
                    {t('loading')}
                  </td>
                </tr>
              )}
              {isError && (
                <tr>
                  <td colSpan={4} className="px-5 py-8 text-center">
                    <p className="flex items-center justify-center gap-2 text-sm text-red-600">
                      <TriangleAlert className="size-4" aria-hidden="true" />
                      <Localized zh="加载失败：" en="Failed to load: " />{listError instanceof ApiError ? `${listError.code}（HTTP ${listError.status}）` : ''}{' '}
                      {listError instanceof Error ? listError.message : String(listError)}
                    </p>
                    <Button variant="outline" size="sm" className="mt-2" onClick={() => void refetch()} disabled={isFetching}>
                      {t('retry')}
                    </Button>
                  </td>
                </tr>
              )}
              {data && items.length === 0 && (
                <tr>
                  <td colSpan={4} className="px-5 py-8 text-center text-zinc-400"><Localized zh="还没有发布凭据——CI 的 stage-client-release 会因此跑不了" en="No release credentials yet — stage-client-release cannot run" /></td>
                </tr>
              )}
              {items.map((t) => (
                <tr key={t.id} className={t.revokedAt !== null ? 'opacity-50' : ''}>
                  <td className="px-5 py-3 font-medium">
                    {t.name ?? <span className="text-zinc-400"><Localized zh="（没起名）" en="(unnamed)" /></span>}
                    <span className="ml-2 font-mono text-[10px] text-zinc-400">{t.id}</span>
                  </td>
                  <td className="px-2 py-3 text-xs">{formatRelativeTime(t.createdAt)}</td>
                  <td className="px-2 py-3 text-xs">
                    {t.revokedAt !== null ? (
                      <span className="text-zinc-400">已撤销（{formatRelativeTime(t.revokedAt)}）</span>
                    ) : t.lastUsedAt !== null ? (
                      formatRelativeTime(t.lastUsedAt)
                    ) : (
                      <span className="text-zinc-400" title={locale === 'en-US' ? 'Never authenticated — it may not be configured in GitLab, or no pipeline has run yet' : '从未通过鉴权——可能还没填进 GitLab，或填了但还没有 pipeline 跑过'}>
                        从未使用
                      </span>
                    )}
                  </td>
                  <td className="px-2 py-3 text-right">
                    {!isAdmin ? (
                      <span className="text-xs text-zinc-400">—</span>
                    ) : t.revokedAt !== null ? (
                      <span className="text-xs text-zinc-400"><Localized zh="已撤销" en="Revoked" /></span>
                    ) : (
                      <ConfirmDialog
                        trigger={
                          <Button size="sm" variant="ghost" className="text-red-600 hover:text-red-700" disabled={revoke.isPending}>
                            撤销
                          </Button>
                        }
                        title={`撤销「${t.name ?? t.id}」？`}
                        description={
                          <>
                            <span className="block">
                              立即生效且不可恢复。GitLab 里那条 CI 变量若还指着这个值，
                              <code>stage-client-release</code> 会当场开始失败（不是慢慢失效）。
                            </span>
                            <span className="mt-2 block">
                              最近一次使用：{t.lastUsedAt !== null ? formatRelativeTime(t.lastUsedAt) : '从未使用'}——
                              这是"CI 还在不在用它"的唯一证据。
                            </span>
                            <span className="mt-2 block text-zinc-500">
                              正常轮换顺序：先建新的一条 → 改 GitLab 变量 → 等新那条"最近使用"动起来 → 再撤销旧的。
                              反过来做会留下一段 CI 推不上去的窗口。
                            </span>
                          </>
                        }
                        confirmLabel="撤销"
                        onConfirm={async () => {
                          await revoke.mutateAsync(t.id)
                        }}
                      />
                    )}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
        <p className="border-t border-zinc-100 px-5 py-3 text-xs text-zinc-500">
          <Localized zh={<>CI 凭据用于上传 staged 版本，并由 <code>activate-client-release</code> 自动发布；CI 不会下线版本，下线仍是管理页或运维操作。<code>FORGE_RELEASE_KEY</code> 不会进入浏览器，但会用于 CI 的版本操作。</>} en={<>CI credentials upload staged versions and let <code>activate-client-release</code> publish them automatically; CI does not yank releases, which remains a management-page or operational action. <code>FORGE_RELEASE_KEY</code> never enters the browser, but is used by CI version operations.</>} />
        </p>
      </section>
    </div>
  )
}
