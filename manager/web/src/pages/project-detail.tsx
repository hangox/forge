// manager/web/src/pages/project-detail.tsx —— /projects/:id（docs/design/31 批次 2）
//
// 方案 A：零后端改动，从 `GET /api/projects` 的列表里挑。跟 runner/relay 不同的一点——
// **project 没有"隐藏于扩展视图才看得到"的软删语义**：`GET /api/projects`
// （`manager/src/routes/api-projects.ts:126`）从不按 `state` 过滤，归档项目本来就一直
// 在默认列表里。所以这个页面**不会**走到 `classifyEntityDetailState` 的 `retired` 分支
// （那个态目前只有 runner 会产出），归档只是 `ready` 态下的一个徽标 + 少两个操作入口，
// 不是独立的顶层状态——归档是**可逆**操作（`PATCH state:'active'` 能恢复），跟 runner 的
// 退役（不可逆、`PATCH` 直接拒绝）性质不同，不能套用同一套"不提供任何操作"的文案。

import { Link, useParams } from 'react-router-dom'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { api, ApiError } from '@/lib/api'
import { Localized, useLocale } from '@/lib/i18n'
import { classifyEntityDetailState } from '@/lib/query-state'
import { useSession } from '@/lib/use-session'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { CopyLinkButton } from '@/components/copy-button'
import { Button } from '@/components/ui/button'
import { formatRelativeTime } from '@/lib/format'
import type { ProjectItem } from './projects'

function NotFoundPanel() {
  return (
    <div className="space-y-3">
      <p className="text-sm text-zinc-700"><Localized zh="这个地址不对——没有这个项目。" en="This address is invalid — the project does not exist." /></p>
      <p className="text-sm text-zinc-500"><Localized zh="可能是链接输错了，也可能这个 id 从没对应过一个真实的项目。" en="The link may be mistyped, or this id may never have referred to a real project." /></p>
      <Button variant="outline" size="sm" asChild>
        <Link to="/projects"><Localized zh="回 Projects 列表" en="Back to Projects" /></Link>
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

function buildStatsSummary(p: Pick<ProjectItem, 'buildCount' | 'lastBuildAt'>, locale: 'zh-CN' | 'en-US' = 'zh-CN', formatNumber: (value: number) => string = value => new Intl.NumberFormat(locale).format(value)): string {
  if (p.buildCount === 0) return locale === 'en-US' ? 'No builds yet' : '从未构建过'
  return locale === 'en-US'
    ? p.lastBuildAt === null ? `${formatNumber(p.buildCount)} builds` : `${formatNumber(p.buildCount)} builds, latest ${formatRelativeTime(p.lastBuildAt)}`
    : p.lastBuildAt === null ? `${formatNumber(p.buildCount)} 次` : `${formatNumber(p.buildCount)} 次，最近 ${formatRelativeTime(p.lastBuildAt)}`
}

/** 归档/恢复——admin-only，readonly 必须看到显式文案（批次 2 验收判据 ⑤，照
 * `pages/releases.tsx` "需 admin 才能发布" 的形态，不是渲染一个 "—" 符号）。 */
function ArchiveToggle({ project, isAdmin }: { project: ProjectItem; isAdmin: boolean }) {
  const { locale, formatNumber } = useLocale()
  const qc = useQueryClient()
  const archive = useMutation({
    mutationFn: () => api.patchProject(project.id, { state: 'archived' }),
    onSuccess: () => void qc.invalidateQueries({ queryKey: ['projects'] }),
  })
  const restore = useMutation({
    mutationFn: () => api.patchProject(project.id, { state: 'active' }),
    onSuccess: () => void qc.invalidateQueries({ queryKey: ['projects'] }),
  })

  if (!isAdmin) {
    return <span className="text-xs text-zinc-400"><Localized zh="需要 admin 权限才能归档/恢复这个项目" en="Admin permission is required to archive or restore this project" /></span>
  }

  return project.state === 'active' ? (
    <ConfirmDialog
      trigger={<Button size="sm" variant="outline"><Localized zh="归档" en="Archive" /></Button>}
      title={locale === 'en-US' ? `Archive “${project.name}”?` : `归档「${project.name}」？`}
      description={
        <span>
          <span className="block rounded border border-amber-200 bg-amber-50 px-2 py-1.5 font-medium text-amber-800">
            <Localized zh={<>构建记录：{buildStatsSummary(project, locale, formatNumber)}</>} en={<>Build history: {buildStatsSummary(project, 'en-US', formatNumber)}</>} />
          </span>
          <span className="mt-2 block">
            <Localized zh={<>会撤销这个项目名下<strong>全部</strong> token——已接入的人下一次提交构建会失败，需要重新接入。</>} en={<>All tokens for this project will be revoked; connected clients must reconnect before their next build.</>} />
          </span>
          <span className="mt-2 block text-zinc-500"><Localized zh="这是可恢复操作：随时可以点“恢复”让项目重新出现在默认列表里。" en="This action can be reversed: restore the project at any time to return it to the default list." /></span>
        </span>
      }
      confirmLabel={locale === 'en-US' ? 'Archive' : '归档'}
      onConfirm={async () => {
        await archive.mutateAsync()
      }}
    />
  ) : (
    <Button size="sm" variant="outline" disabled={restore.isPending} onClick={() => void restore.mutate()}>
      {restore.isPending ? (locale === 'en-US' ? 'Restoring…' : '恢复中…') : (locale === 'en-US' ? 'Restore' : '恢复')}
    </Button>
  )
}

function ProjectDetailCard({ project, isAdmin }: { project: ProjectItem; isAdmin: boolean }) {
  const { locale, formatNumber } = useLocale()
  return (
    <div className="rounded-lg border border-zinc-200 bg-white p-5">
      <div className="flex flex-wrap items-center gap-2">
        <h1 className={`text-lg font-semibold tracking-tight ${project.state === 'archived' ? 'text-zinc-400' : ''}`}>
          {project.name}
        </h1>
        {project.state === 'archived' && (
          <span className="rounded border border-zinc-200 bg-zinc-50 px-1.5 py-0.5 text-[10px] font-medium text-zinc-500"><Localized zh="已归档" en="Archived" /></span>
        )}
        <span className="ml-auto">
          <CopyLinkButton path={`/projects/${project.id}`} />
        </span>
      </div>

      <p className="mt-2 text-xs text-zinc-400 font-mono">{project.id}</p>

      <p className="mt-3 max-w-md whitespace-pre-wrap text-sm text-zinc-600">
        {project.description ?? <span className="italic text-zinc-300"><Localized zh="还没有说明" en="No description yet" /></span>}
      </p>

      <div className="mt-3 grid grid-cols-2 gap-x-4 gap-y-1 text-xs text-zinc-500 sm:grid-cols-3">
        <span><Localized zh="创建于 " en="Created " />{formatRelativeTime(project.createdAt)}</span>
        <span><Localized zh="构建：" en="Build: " />{buildStatsSummary(project, locale, formatNumber)}</span>
      </div>

      <div className="mt-4">
        <p className="mb-1 text-xs font-medium text-zinc-500">token（{project.tokens.length}）</p>
        {project.tokens.length === 0 ? (
          <p className="text-xs text-zinc-400"><Localized zh="（没有 token 记录）" en="(no token records)" /></p>
        ) : (
          <ul className="space-y-1">
            {project.tokens.map((t) => (
              <li key={t.id} className="flex items-center justify-between rounded border border-zinc-100 bg-zinc-50 px-2 py-1 text-xs">
                <span className="font-mono">{t.name ?? '（未命名）'}</span>
                <span className="text-zinc-500">
                  {t.revokedAt !== null ? `已撤销（${formatRelativeTime(t.revokedAt)}）` : t.lastUsedAt ? `最近使用 ${formatRelativeTime(t.lastUsedAt)}` : '从未使用'}
                </span>
              </li>
            ))}
          </ul>
        )}
        <p className="mt-2 text-xs text-zinc-400">
          <Localized zh="撤销单个 token 请在 " en="Revoke an individual token in the " /><Link to="/projects" className="underline">Projects</Link><Localized zh=" 列表操作——这个详情页只做只读摘要 + 分享链接。" en=" list — this detail page is read-only with a share link." />
        </p>
      </div>

      <div className="mt-4 flex items-center justify-end border-t border-zinc-100 pt-3">
        <ArchiveToggle project={project} isAdmin={isAdmin} />
      </div>
    </div>
  )
}

export default function ProjectDetail() {
  const { id } = useParams<{ id: string }>()
  const projectId = id!
  const { isAdmin } = useSession()
  const { data, isLoading, error, refetch, isFetching } = useQuery({ queryKey: ['projects'], queryFn: api.projects })
  const project = data?.items.find((p) => p.id === projectId)
  // project 没有 retiredAt 概念——永远传 null，classifyEntityDetailState 找到即 ready。
  const state = classifyEntityDetailState({ isLoading, error, entity: project && { retiredAt: null } })

  return (
    <div className="space-y-4">
      <p className="text-sm text-zinc-500">
        <Link to="/projects" className="hover:underline">← <Localized zh="回 Projects 列表" en="Back to Projects" /></Link>
      </p>

      {state === 'loading' && <p className="text-sm text-zinc-400"><Localized zh="加载中…" en="Loading…" /></p>}
      {state === 'error' && <ErrorPanel error={error} onRetry={() => void refetch()} retrying={isFetching} />}
      {state === 'not-found' && <NotFoundPanel />}
      {(state === 'ready' || state === 'retired') && project && <ProjectDetailCard project={project} isAdmin={isAdmin} />}
    </div>
  )
}
