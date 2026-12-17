// manager/web/src/pages/projects.tsx —— 步骤 5（docs/design/15 §五 决策 D）：
// 「新建 project + 签发 kind='project' token」接入入口。token 由用户写进
// <项目>/.forge/config.toml 并提交进仓库，提交动作即代表项目接入系统。
//
// 当前是骨架：UI + 交互已落，`api.createProject` 走的是占位本地类型 + 占位端点
// （`/api/projects`），等 dev-proto 的 projects 表 schema 落地后换真实类型与端点。

import { useState } from 'react'
import { Link, useSearchParams } from 'react-router-dom'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { api } from '@/lib/api'
import { Localized, useLocale } from '@/lib/i18n'
import { useSession } from '@/lib/use-session'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { CopyLinkButton } from '@/components/copy-button'
import { parseProjectsSearch, applyProjectsArchive } from '@/lib/projects-search'
import { formatRelativeTime } from '@/lib/format'

// 批次 2（docs/design/31）：导出给 pages/project-detail.tsx 复用，不在那边重新写一份
// 结构相同的类型（两边一旦漂移，tsc 不会告诉你——这不是"顺手 export"，是防止真实分叉）。
export type ProjectItem = {
  id: string
  name: string
  state: 'active' | 'archived'
  description: string | null
  createdAt: number
  lastBuildAt: number | null
  buildCount: number
  tokens: { id: string; name: string | null; createdAt: number; lastUsedAt: number | null; revokedAt: number | null }[]
}

/** "61 次，最近 3 天前" / "从未构建过"——归档确认框和列表行共用同一句话，不要写两遍
 * （§67：同一个信息多处展示，先看有没有已经写好的，不要发明第二种措辞）。 */
function buildStatsSummary(p: Pick<ProjectItem, 'buildCount' | 'lastBuildAt'>, locale: 'zh-CN' | 'en-US' = 'zh-CN', formatNumber: (value: number) => string = value => new Intl.NumberFormat(locale).format(value)): string {
  if (p.buildCount === 0) return locale === 'en-US' ? 'No builds yet' : '从未构建过'
  if (locale === 'en-US') return p.lastBuildAt === null ? `${formatNumber(p.buildCount)} builds` : `${formatNumber(p.buildCount)} builds, latest ${formatRelativeTime(p.lastBuildAt)}`
  return p.lastBuildAt === null ? `${formatNumber(p.buildCount)} 次` : `${formatNumber(p.buildCount)} 次，最近 ${formatRelativeTime(p.lastBuildAt)}`
}

// 项目名 + 说明 + 归档/恢复（docs/design/23 §五 A + 追加需求）——单独拆成子组件，因为它自己
// 持有 mutation hook（React hooks 规则要求不能在 map 循环内条件调用 useMutation），跟
// runners.tsx 的 RunnerCard 同一个理由。
function ProjectNameCell({ p, isAdmin }: { p: ProjectItem; isAdmin: boolean }) {
  const { locale, formatNumber } = useLocale()
  const qc = useQueryClient()
  const [editingDescription, setEditingDescription] = useState(false)
  const [descriptionDraft, setDescriptionDraft] = useState(p.description ?? '')

  const archive = useMutation({
    mutationFn: () => api.patchProject(p.id, { state: 'archived' }),
    onSuccess: () => void qc.invalidateQueries({ queryKey: ['projects'] }),
  })
  const restore = useMutation({
    mutationFn: () => api.patchProject(p.id, { state: 'active' }),
    onSuccess: () => void qc.invalidateQueries({ queryKey: ['projects'] }),
  })
  const saveDescription = useMutation({
    mutationFn: (description: string) => api.patchProject(p.id, { description: description.trim() === '' ? null : description.trim() }),
    onSuccess: () => {
      void qc.invalidateQueries({ queryKey: ['projects'] })
      setEditingDescription(false)
    },
  })

  // 提到组件体里算，不要在 JSX 里直接调 Date.now()（oxlint react/purity：渲染期间调用不纯
  // 函数会在并发渲染下产生不稳定结果）。7 天窗口只是"提醒看一眼"，不追求秒级精确。
  const recentlyActive = p.buildCount > 0 && p.lastBuildAt !== null && Date.now() - p.lastBuildAt < 7 * 24 * 60 * 60 * 1000

  return (
    <div className="space-y-1">
      <div className="flex flex-wrap items-center gap-2">
        <Link to={`/projects/${p.id}`} className={`hover:underline ${p.state === 'archived' ? 'text-zinc-400' : ''}`}>
          {p.name}
        </Link>
        {p.state === 'archived' && (
          <span className="rounded border border-zinc-200 bg-zinc-50 px-1.5 py-0.5 text-[10px] font-medium text-zinc-500"><Localized zh="已归档" en="Archived" /></span>
        )}
        {/* 批次 2（docs/design/31）：复制这个项目详情页的链接。 */}
        <CopyLinkButton path={`/projects/${p.id}`} />
        {isAdmin &&
          (p.state === 'active' ? (
            <ConfirmDialog
              trigger={
                <Button size="sm" variant="ghost" className="h-6 px-1.5 text-xs text-zinc-500 hover:text-red-600">
                  <Localized zh="归档" en="Archive" />
                </Button>
              }
              title={locale === 'en-US' ? `Archive “${p.name}”?` : `归档「${p.name}」？`}
              description={
                // 构建统计放最前面（team-lead 明确要求，比列表多一列重要得多）：在人做出
                // 不可逆判断的那一刻，把"它现在还在不在用"这个判断依据摆在眼前，不用去
                // 别的页面查。下面两条是必须写明的后果（docs/design/23 §五 A.4）：
                // ① 全部 token 一起撤销、② 不会立刻腾出构建机磁盘。第三段说明可恢复。
                <span>
                  <span className="block rounded border border-amber-200 bg-amber-50 px-2 py-1.5 font-medium text-amber-800">
                    <Localized zh={<>构建记录：{buildStatsSummary(p, locale, formatNumber)}{recentlyActive && '（最近 7 天内有活动，确认它真的不再需要）'}</>} en={<>Build history: {buildStatsSummary(p, 'en-US', formatNumber)}{recentlyActive && ' (active within the last 7 days; confirm it is no longer needed)'}</>} />
                  </span>
                  <span className="mt-2 block">
                    <Localized zh={<>会撤销这个项目名下<strong>全部</strong> token（不是某一个）——所有已经 clone 了这个仓库、配置里写着这个项目 token 的人，下一次提交构建会失败（收到“project token 无效或已吊销”），需要重新接入。</>} en={<>All tokens for this project will be revoked. Clients configured with this project token will fail on their next build and must reconnect.</>} />
                  </span>
                  <span className="mt-2 block">
                    <Localized zh={<>归档<strong>不会</strong>立刻腾出构建机磁盘——runner 上已同步的工作目录由那台机器自己的磁盘水位决定何时回收，跟这个项目记录还在不在无关。</>} en={<>Archiving <strong>does not</strong> immediately free runner disk space; workspace reclamation follows that machine’s disk policy.</>} />
                  </span>
                  <span className="mt-2 block text-zinc-500">
                    <Localized zh={<>这是可恢复操作：随时可以点“恢复”让项目重新出现在列表里（但已撤销的 token 不会因此复活，需要重新签发新 token）。</>} en={<>This action can be reversed: restore the project to return it to the list. Revoked tokens stay revoked; issue a new token to reconnect.</>} />
                  </span>
                </span>
              }
              confirmLabel={locale === 'en-US' ? 'Archive' : '归档'}
              onConfirm={async () => {
                await archive.mutateAsync()
              }}
            />
          ) : (
            <Button size="sm" variant="ghost" className="h-6 px-1.5 text-xs" onClick={() => void restore.mutate()} disabled={restore.isPending}>
              {restore.isPending ? (locale === 'en-US' ? 'Restoring…' : '恢复中…') : (locale === 'en-US' ? 'Restore' : '恢复')}
            </Button>
          ))}
      </div>

      <p className="text-xs text-zinc-400"><Localized zh={<>最近构建：{buildStatsSummary(p, locale, formatNumber)}</>} en={<>Latest build: {buildStatsSummary(p, 'en-US', formatNumber)}</>} /></p>

      {editingDescription ? (
        <div className="flex flex-col gap-1.5 pt-1">
          <textarea
            className="w-full min-w-[220px] rounded-lg border border-input bg-transparent px-2.5 py-1.5 text-xs outline-none focus-visible:border-ring focus-visible:ring-3 focus-visible:ring-ring/50"
            rows={2}
            maxLength={2000}
            placeholder={locale === 'en-US' ? 'What is this project for…' : '这个项目是干什么的……'}
            value={descriptionDraft}
            onChange={(e) => setDescriptionDraft(e.target.value)}
            autoFocus
          />
          <div className="flex gap-2">
            <Button size="sm" disabled={saveDescription.isPending} onClick={() => saveDescription.mutate(descriptionDraft)}>
              {saveDescription.isPending ? (locale === 'en-US' ? 'Saving…' : '保存中…') : (locale === 'en-US' ? 'Save' : '保存')}
            </Button>
            <Button
              size="sm"
              variant="outline"
              disabled={saveDescription.isPending}
              onClick={() => {
                setDescriptionDraft(p.description ?? '')
                setEditingDescription(false)
              }}
            >
              {locale === 'en-US' ? 'Cancel' : '取消'}
            </Button>
          </div>
          {saveDescription.isError && (
            <p className="text-xs text-red-600">✕ {saveDescription.error instanceof Error ? saveDescription.error.message : String(saveDescription.error)}</p>
          )}
        </div>
      ) : (
        <p className="max-w-md whitespace-pre-wrap text-xs text-zinc-500">
          {p.description ?? <span className="italic text-zinc-300"><Localized zh="还没有说明" en="No description yet" /></span>}
          {isAdmin && (
            <button
              type="button"
              className="ml-2 text-zinc-400 underline decoration-dotted hover:text-zinc-600"
              onClick={() => {
                setDescriptionDraft(p.description ?? '')
                setEditingDescription(true)
              }}
            >
              <Localized zh="编辑" en="Edit" />
            </button>
          )}
        </p>
      )}
    </div>
  )
}

export default function Projects() {
  const { locale, t } = useLocale()
  const qc = useQueryClient()
  const { isAdmin } = useSession()
  const [params, setParams] = useSearchParams()
  // 🔴 URL 是唯一真相源（docs/design/31 批次 3）：每次渲染现算，不设 useState 副本。
  // 这样浏览器前进/后退后，地址栏里的 archived=1 与勾选框/列表一定同步。
  const { showArchived } = parseProjectsSearch(params)
  const [name, setName] = useState('')
  const [description, setDescription] = useState('')
  const [result, setResult] = useState<{ id: string; name: string; token: string } | null>(null)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)

  // 列表 + 撤销（2026-08-29）：用户要"能看到创建过多少个、能删掉不要的"。token 明文不在这
  // 里——它只在创建那一刻返回过一次（表里只有 hash），这是既定的正确安全设计。
  const { data, isLoading } = useQuery({ queryKey: ['projects'], queryFn: api.projects })
  const visibleItems = (data?.items ?? []).filter((p) => showArchived || p.state === 'active')

  const revoke = useMutation({
    mutationFn: (vars: { projectId: string; tokenId: string }) => api.revokeProjectToken(vars.projectId, vars.tokenId),
    onSettled: () => void qc.invalidateQueries({ queryKey: ['projects'] }),
  })

  const create = async () => {
    if (name.trim() === '') return
    setBusy(true)
    setError(null)
    try {
      const res = await api.createProject({ name: name.trim(), description: description.trim() === '' ? null : description.trim() })
      setResult(res)
      setName('')
      setDescription('')
      void qc.invalidateQueries({ queryKey: ['projects'] })
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e))
    } finally {
      setBusy(false)
    }
  }

  return (
    <div className="space-y-6">
      <header>
        <p className="mb-1 text-sm text-zinc-500"><Localized zh="项目接入入口（决策 D：token 提交进仓库）" en="Project onboarding (decision D: commit the token to the repository)" /></p>
        <h1 className="text-2xl font-semibold tracking-tight">{t('projects')}</h1>
      </header>

      <Card className="max-w-xl">
        <CardHeader>
          <CardTitle><Localized zh="新建项目" en="New project" /></CardTitle>
          <CardDescription>
            <Localized zh={<>建一个 project、签发 token。把 token 写进项目的 </>} en={<>Create a project and issue a token. Put the token in </>} />
            <code className="rounded bg-zinc-100 px-1">.forge/config.toml</code><Localized zh=" 并提交进仓库，即完成接入——别人 clone 下来直接能用，无需各自领 key。" en=" and commit it to the repository. Anyone who clones it can use it without requesting another key." />
          </CardDescription>
        </CardHeader>
        <CardContent className="space-y-3">
          <div className="flex gap-2">
            <Input
              placeholder={locale === 'en-US' ? 'Project name, e.g. acme_android' : '项目名，如 acme_android'}
              value={name}
              onChange={(e) => setName(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Enter') void create()
              }}
            />
            <Button onClick={() => void create()} disabled={busy || name.trim() === ''}>
              {busy ? (locale === 'en-US' ? 'Creating…' : '创建中…') : (locale === 'en-US' ? 'Create and issue token' : '创建并签发 token')}
            </Button>
          </div>
          {/* 可选说明——建项目时就给个入口，比"建完再回来补"更容易被填（用户追加需求，
              2026-09-04）。存量项目不回填，只有新建/事后编辑两条路能让这个字段有值。 */}
          <textarea
            className="w-full rounded-lg border border-input bg-transparent px-2.5 py-1.5 text-sm outline-none placeholder:text-muted-foreground focus-visible:border-ring focus-visible:ring-3 focus-visible:ring-ring/50"
            rows={2}
            maxLength={2000}
            placeholder={locale === 'en-US' ? 'Description (optional): what is this project for…' : '说明（可选）：这个项目是干什么的……'}
            value={description}
            onChange={(e) => setDescription(e.target.value)}
          />

          {error && <p className="text-sm text-red-600">✕ {error}</p>}

          {result && (
            <div className="space-y-2 rounded border bg-zinc-50 p-3 text-sm">
              <p>
                <Localized zh="✓ 已创建 " en="✓ Created " /><span className="font-mono">{result.id}</span><Localized zh="（" en=" (" />{result.name}<Localized zh="）" en=")" />
              </p>
              <p>
                <Localized zh="把下面这段写进项目的 " en="Put the following in " /><code>.forge/config.toml</code><Localized zh=" 并提交：" en=" and commit it:" />
              </p>
              <pre className="overflow-x-auto rounded bg-zinc-900 p-2 text-xs leading-relaxed text-zinc-100">
{`name       = "${result.name}"
project_id = "${result.id}"
token      = "${result.token}"`}
              </pre>
              <p className="text-xs text-zinc-500">
                <Localized zh="token 是「有仓库读权限 = 有构建权限」的接入凭证。重置 token 是整项目换锁，所有人需 git pull 一次。" en="The token grants build access to anyone with repository read access. Resetting it replaces the project lock, so everyone must run git pull once." />
              </p>
            </div>
          )}
        </CardContent>
      </Card>

      {/* 已接入项目列表（2026-08-29）：每个 project 一行 + 它名下的 token 元信息。
          撤销是软删（revokedAt 置位，行保留审计），撤销后 token 立刻不能再用——管理页
          对"还能不能用"的呈现必须与鉴权中间件的实际行为一致。 */}
      <section className="rounded-lg border border-zinc-200 bg-white" aria-labelledby="projects-list-title">
        <div className="flex items-center justify-between border-b border-zinc-200 px-5 py-4">
          <h2 id="projects-list-title" className="font-medium"><Localized zh="已接入的项目" en="Connected projects" /></h2>
          <div className="flex items-center gap-3">
            <label className="flex items-center gap-1.5 text-xs text-zinc-500">
              <input
                type="checkbox"
                checked={showArchived}
                onChange={(e) => setParams(applyProjectsArchive(params, e.target.checked))}
              />
              <Localized zh="显示已归档" en="Show archived" />
            </label>
            <Button variant="outline" size="sm" onClick={() => void qc.invalidateQueries({ queryKey: ['projects'] })}>
              {locale === 'en-US' ? 'Refresh' : '刷新'}
            </Button>
          </div>
        </div>
        <div className="overflow-x-auto">
          <table className="w-full text-left text-sm">
            <thead className="bg-zinc-50 text-xs font-medium text-zinc-500">
              <tr>
                <th className="px-5 py-3">{locale === 'en-US' ? 'Project' : '项目'}</th>
                <th className="px-2 py-3">token</th>
                <th className="px-2 py-3">{locale === 'en-US' ? 'Created' : '创建时间'}</th>
                <th className="px-2 py-3">{locale === 'en-US' ? 'Last used' : '最近使用'}</th>
                <th className="px-2 py-3 text-right">{locale === 'en-US' ? 'Actions' : '操作'}</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-zinc-100 text-zinc-700">
              {isLoading && (
                <tr><td colSpan={5} className="px-5 py-8 text-center text-zinc-400">{t('loading')}</td></tr>
              )}
              {!isLoading && visibleItems.length === 0 && (
                <tr>
                  <td colSpan={5} className="px-5 py-8 text-center text-zinc-400">
                    {data && data.items.length > 0 ? <Localized zh="没有符合条件的项目（勾选“显示已归档”查看归档项目）" en="No projects match the filter (enable “Show archived” to view archived projects)" /> : <Localized zh="还没有创建过任何项目" en="No projects have been created yet" />}
                  </td>
                </tr>
              )}
              {visibleItems.map((p) =>
                p.tokens.length === 0 ? (
                  <tr key={p.id} className="text-zinc-400">
                    <td className="px-5 py-3 font-medium"><ProjectNameCell p={p} isAdmin={isAdmin} /></td>
                    <td colSpan={4} className="px-2 py-3 text-xs"><Localized zh="（没有 token 记录——只可能是手工清过库，正常创建不会出现）" en="(no token records — only possible after manual database cleanup)" /></td>
                  </tr>
                ) : (
                  p.tokens.map((t, i) => (
                    <tr key={t.id} className={t.revokedAt !== null || p.state === 'archived' ? 'opacity-50' : ''}>
                      {i === 0 ? (
                        <td className="px-5 py-3 font-medium" rowSpan={p.tokens.length}>
                          <ProjectNameCell p={p} isAdmin={isAdmin} />
                        </td>
                      ) : null}
                      <td className="px-2 py-3 font-mono text-xs">{t.name ?? '—'}</td>
                      <td className="px-2 py-3">{t.createdAt ? formatRelativeTime(t.createdAt) : '—'}</td>
                      <td className="px-2 py-3">
                        {t.revokedAt !== null ? (
                          <span className="text-xs text-zinc-400"><Localized zh="已撤销（" en="Revoked (" />{formatRelativeTime(t.revokedAt)}<Localized zh="）" en=")" /></span>
                        ) : t.lastUsedAt ? (
                          formatRelativeTime(t.lastUsedAt)
                        ) : (
                          <span className="text-xs text-zinc-400" title={locale === 'en-US' ? 'Never authenticated — the token may not be in a .forge/config.toml' : '从未通过鉴权——token 可能还没写进任何 .forge/config.toml'}>
                            <Localized zh="从未使用" en="Never used" />
                          </span>
                        )}
                      </td>
                      <td className="px-2 py-3 text-right">
                        {!isAdmin ? (
                          <span className="text-xs text-zinc-400">—</span>
                        ) : t.revokedAt !== null ? (
                          <span className="text-xs text-zinc-400"><Localized zh="已撤销" en="Revoked" /></span>
                        ) : (
                          <Button
                            variant="ghost"
                            size="sm"
                            className="text-red-600 hover:text-red-700"
                            onClick={() => revoke.mutate({ projectId: p.id, tokenId: t.id })}
                          >
                            <Localized zh="撤销" en="Revoke" />
                          </Button>
                        )}
                      </td>
                    </tr>
                  ))
                ),
              )}
            </tbody>
          </table>
        </div>
        <p className="border-t border-zinc-100 px-5 py-3 text-xs text-zinc-500">
          <Localized zh="撤销 token 立刻失效（鉴权在查 revokedAt）且不可恢复；项目要重新接入需再签发新 token（目前还没有单独的“重签”入口，需要先找运维处理）。归档一个项目会连带撤销它名下全部 token，同时释放项目名——归档后可以直接用同一个名字重新创建一个新项目。" en="Revoked tokens stop working immediately and cannot be restored. Reconnect the project by issuing a new token. Archiving revokes all project tokens and frees the project name for reuse." />
        </p>
      </section>
    </div>
  )
}
