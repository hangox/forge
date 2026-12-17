// manager/web/src/pages/relays.tsx —— Relay 列表与状态页（docs/manager/08 方案② + §3.4）。
//
// 【先讲意图】一页看清"配了哪些 relay、每台 runner 现在挂在哪、加/摘 relay 的入口"——
// 运维辅助页，信息密度优先，语义色分状态，**不做监控大盘**（metrics 9090 没映射出来，
// 主动 ping 探针按方案 §3.1 明确砍掉：runnerUsage 本身就是"转发路径真实活着"的信号）。
//
// 设计要点（都有理由，改前先读 08 对应小节）：
//   - 「使用」列的 runnerUsage 来自 runners 表既有 irohEndpointAddr（零新探针）；
//   - 删除的 409 反馈闭环在 UI 里才完整（§3.3 理由二）：ConfirmDialog 失败时把后端带
//     占用清单的 error 消息原样弹出来——§㉞ 的"原因 + 下一步动作"在 API/UI 两路一致；
//   - §3.4 部署模板面板：一键拿全三样（config 占位 token / compose / 真实 token 明文），
//     不做打码/二次确认（三轮定稿：单登录用户小团队）；「不下载含密钥的完整文件」的
//     卫生红线由"生成的文件都不含密钥"天然满足——真正带密钥的只有运维自建的 .env。
//   - 传播时延的诚实提示（§2.4）：client=下一条命令；runner=最长一个 refresh 周期
//     （①b 未落地前旧 runner 完全不动）——不写"立即生效"这种笼统话。

import { useState } from 'react'
import { Link } from 'react-router-dom'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { Radio } from 'lucide-react'
import { api } from '@/lib/api'
import { Localized, useLocale } from '@/lib/i18n'
import { useSession } from '@/lib/use-session'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Badge } from '@/components/ui/badge'
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card'
import { CopyButton, CopyLinkButton } from '@/components/copy-button'
import { formatRelativeTime } from '@/lib/format'

interface RelayRow {
  id: string
  url: string
  // 人工确认过的机器名（null=还没人设过）。跟 suggestedName（同机 runner 自动算出的建议，
  // 不落库）是两个不同来源，渲染时分开标注——见 RelayNameCell。
  name: string | null
  addedAt: number
  addedBy: string | null
  removedAt: number | null
}

/**
 * "名字"列的渲染 + 编辑入口。
 *
 * 显示优先级：`relay.name`（人工确认过的真值）> `suggested`（同机 runner 自动匹配出的建议，
 * 打「自动匹配」标签）> 空（打「未匹配」提示，admin 才能点开填）——**两种来源绝不合并成
 * 一个不带来源标注的字符串**：用户诉求本身就是"出问题了要知道该去哪台机器"，一个不知道
 * 是不是真的、却显示得跟真值一样自信的名字，比不显示更危险（team-lead 判据：假设有人完全
 * 不知道这条纪律，会不会被误导——不区分来源的话，答案是会）。
 *
 * URL 列（调用方渲染，不在这个组件里）任何时候都不被这个名字替换或隐藏——它是排查时的
 * 最后一道保险，名字对不上时人还是要靠 IP 去连机器。
 */
function RelayNameCell({
  relay,
  suggested,
  isAdmin,
  onSaved,
}: {
  relay: RelayRow
  suggested: string | undefined
  isAdmin: boolean
  onSaved: () => Promise<unknown>
}) {
  const { locale } = useLocale()
  const [editing, setEditing] = useState(false)
  const [value, setValue] = useState(relay.name ?? suggested ?? '')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)

  const save = async (nextName: string | null) => {
    setBusy(true)
    setError(null)
    try {
      await api.updateRelay(relay.id, nextName)
      await onSaved()
      setEditing(false)
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    } finally {
      setBusy(false)
    }
  }

  if (editing) {
    return (
      <div className="flex flex-col gap-1">
        <div className="flex items-center gap-1.5">
          <Input
            autoFocus
            className="h-7 w-36 text-xs"
            value={value}
            onChange={(e) => setValue(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === 'Enter' && value.trim() !== '') void save(value.trim())
              if (e.key === 'Escape') setEditing(false)
            }}
            placeholder={locale === 'en-US' ? 'e.g. runner-linux-1' : '比如 runner-linux-1'}
          />
          <Button size="sm" variant="outline" className="h-7 px-2 text-xs" disabled={busy || value.trim() === ''} onClick={() => void save(value.trim())}>
            <Localized zh="保存" en="Save" />
          </Button>
          {relay.name !== null && (
            <Button size="sm" variant="ghost" className="h-7 px-2 text-xs text-zinc-500" disabled={busy} onClick={() => void save(null)}>
              <Localized zh="清空" en="Clear" />
            </Button>
          )}
          <Button size="sm" variant="ghost" className="h-7 px-2 text-xs" disabled={busy} onClick={() => setEditing(false)}>
            <Localized zh="取消" en="Cancel" />
          </Button>
        </div>
        {error && <p className="text-xs text-red-600">✕ {error}</p>}
      </div>
    )
  }

  const displayName = relay.name ?? suggested
  return (
    <button
      type="button"
      className="group flex items-center gap-1.5 text-left disabled:cursor-default"
      disabled={!isAdmin}
      onClick={() => isAdmin && setEditing(true)}
      title={isAdmin ? '点击编辑机器名' : undefined}
    >
      {displayName ? (
        <>
          <span className="text-zinc-700">{displayName}</span>
          {relay.name === null && (
            <Badge variant="secondary" className="text-[10px]">
              自动匹配
            </Badge>
          )}
        </>
      ) : (
        <span className="text-xs text-zinc-400">{isAdmin ? '未匹配，点击填写' : '未命名'}</span>
      )}
      {isAdmin && <span className="text-xs text-zinc-300 opacity-0 group-hover:opacity-100"><Localized zh="编辑" en="Edit" /></span>}
    </button>
  )
}

function CopyBlock({ title, content, note }: { title: string; content: string; note?: string }) {
  return (
    <div className="space-y-1.5">
      <div className="flex items-center justify-between">
        <span className="text-sm font-medium">{title}</span>
        <CopyButton text={content} />
      </div>
      <pre className="max-h-56 overflow-auto rounded bg-zinc-900 p-3 font-mono text-xs leading-relaxed text-zinc-100">
        {content}
      </pre>
      {note && <p className="text-xs text-zinc-500">{note}</p>}
    </div>
  )
}

function DeployTemplatePanel() {
  const { locale } = useLocale()
  const [open, setOpen] = useState(false)
  const { data, isError, error, refetch, isFetching } = useQuery({
    queryKey: ['relay-deploy-template'],
    queryFn: api.relayDeployTemplate,
    enabled: open, // token 只在展开面板时拉取——最小化它在内存/网络里的停留面
    retry: false, // 500 多半是镜像/运行方式异常，不是瞬时抖动，重试没意义只会拖长"加载中"
  })

  return (
    <Card className="max-w-3xl">
      <CardHeader>
        <CardTitle className="flex items-center gap-2 text-base">
          <Radio className="size-4" />
          <Localized zh="部署新 relay 的配置模板" en="Configuration template for a new relay" />
        </CardTitle>
        <CardDescription>
          <Localized zh="一键拿到部署一台新 relay 的全部物料（标准模板 + 真实 token），取代「SSH 到现有机器手工复制」。manager 不依赖任何一台 relay 在线——最需要加 relay 的时刻往往正是故障时刻。" en="Get all materials for deploying a new relay (standard templates + real token) in one click. The manager does not depend on any relay being online." />
        </CardDescription>
      </CardHeader>
      <CardContent className="space-y-4">
        {!open ? (
          <Button variant="outline" size="sm" onClick={() => setOpen(true)}>
            <Localized zh="展开模板" en="Expand template" />
          </Button>
        ) : isError ? (
          <div className="space-y-2">
            <p className="text-sm text-red-600">
              ✕ <Localized zh="加载失败：" en="Failed to load: " />{error instanceof Error ? error.message : String(error)}
            </p>
            <Button variant="outline" size="sm" onClick={() => void refetch()} disabled={isFetching}>
              {isFetching ? <Localized zh="重试中…" en="Retrying…" /> : <Localized zh="重试" en="Retry" />}
            </Button>
          </div>
        ) : !data ? (
          <p className="text-sm text-zinc-400"><Localized zh="加载中…" en="Loading…" /></p>
        ) : (
          <>
            <CopyBlock title={locale === 'en-US' ? 'config.toml (placeholder token, matches the repository example)' : 'config.toml（占位 token，与仓库 example 一致）'} content={data.configToml} />
            <CopyBlock title="docker-compose.yml" content={data.dockerCompose} />
            <CopyBlock
              title={locale === 'en-US' ? '.env / environment variable (real token; compose uses :? to require it)' : '.env / 环境变量（真实 token，compose 的 :? 在等它）'}
              content={`IROH_RELAY_ACCESS_TOKEN=${data.token ?? ''}`}
              note={locale === 'en-US' ? 'The token is shown in plaintext only here; persist it only in the .env you create. Compose replaces the placeholder list in config.' : 'token 明文展示、只在这个出口出现；落盘的只有你自己创建的 .env（compose 的 IROH_RELAY_ACCESS_TOKEN 会整体替换 config 里的占位列表）。'}
            />
            <div className="space-y-1 rounded border bg-zinc-50 p-3 text-sm text-zinc-600">
              <p className="font-medium text-zinc-700"><Localized zh="步骤" en="Steps" /></p>
              <ol className="list-decimal space-y-0.5 pl-5 text-xs leading-5">
                <li><Localized zh="拿镜像：本机 build（deploy/iroh-relay/），或 docker save/load 跨机传输（跨 docker 版本按 CLAUDE.md §51 用 save 流 sha256 校验，不能只看 image ID）" en="Obtain the image: build locally (deploy/iroh-relay/), or transfer with docker save/load and verify the save stream sha256 across Docker versions." /></li>
                <li><Localized zh="新建目录放 config.toml（内容=上面第一块）与 docker-compose.yml（第二块）" en="Create a directory with config.toml (the first block above) and docker-compose.yml (the second block)." /></li>
                <li><Localized zh="设 IROH_RELAY_ACCESS_TOKEN（第三块）——建议放 .env 或 shell env，不写进任何提交文件" en="Set IROH_RELAY_ACCESS_TOKEN (the third block); use .env or the shell environment and keep it out of commits." /></li>
                <li>docker compose up -d</li>
                <li><Localized zh="curl http://&lt;新relay&gt;:3340/ping 自检" en="Run curl http://&lt;new-relay&gt;:3340/ping as a health check." /></li>
                <li><Localized zh="在本页上方把它加进 manager 的 relay 列表" en="Add it to the manager relay list above." /></li>
              </ol>
              <p className="pt-1 text-xs text-zinc-500">
                <Localized zh="⚠️ 模板解决 config/compose/步骤/token，不解决镜像分发；Windows 上跑 compose 未验证。" en="⚠️ The template covers config, compose, steps, and token, but not image distribution; compose on Windows is unverified." />
              </p>
            </div>
          </>
        )}
      </CardContent>
    </Card>
  )
}

export default function Relays() {
  const { locale } = useLocale()
  const { isAdmin } = useSession()
  const qc = useQueryClient()
  const [url, setUrl] = useState('')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [notice, setNotice] = useState<string | null>(null)
  const { data, isLoading, isError, error: listError, refetch, isFetching } = useQuery({
    queryKey: ['relays'],
    queryFn: api.relays,
    // 同 DeployTemplatePanel：列表 500 多半是部署/配置缺陷不是网络抖动，自动重试只会把
    // "失败"伪装成"还在加载"（§8.3 第三种形态），重试交给显式按钮。
    retry: false,
  })

  const usageByUrl = new Map((data?.runnerUsage ?? []).map((u) => [u.url, u.runners]))
  const suggestedByUrl = new Map((data?.suggestedNames ?? []).map((s) => [s.url, s.name]))

  const add = async () => {
    setBusy(true)
    setError(null)
    setNotice(null)
    try {
      const result = await api.createRelay(url.trim())
      setUrl('')
      setNotice(result.resurrected
        ? (locale === 'en-US' ? 'Added again (this URL had previously been deleted)' : '已重新加回（该 URL 此前被删除过）')
        : (locale === 'en-US' ? 'Added' : '已添加'))
      await qc.invalidateQueries({ queryKey: ['relays'] })
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    } finally {
      setBusy(false)
    }
  }

  const remove = async (relay: RelayRow, force: boolean) => {
    await api.deleteRelay(relay.id, force)
    await qc.invalidateQueries({ queryKey: ['relays'] })
  }

  return (
    <div className="space-y-6">
      <header className="flex items-start justify-between">
        <div>
          <p className="mb-1 text-sm text-zinc-500"><Localized zh="Relay 列表（热更新：增删即时生效，不重启 manager）" en="Relay list (hot reload: additions and removals take effect immediately)" /></p>
          <h1 className="text-2xl font-semibold tracking-tight">Relays</h1>
        </div>
        <Button variant="outline" size="sm" onClick={() => qc.invalidateQueries({ queryKey: ['relays'] })}>
          {locale === 'en-US' ? 'Refresh' : '刷新'}
        </Button>
      </header>

      {isAdmin && (
        <Card className="max-w-3xl">
          <CardContent className="pt-4">
            <div className="flex gap-2">
              <Input
                placeholder={locale === 'en-US' ? 'Relay URL, e.g. http://10.211.218.58:3340' : 'relay URL，如 http://10.211.218.58:3340'}
                value={url}
                onChange={(e) => setUrl(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === 'Enter' && url.trim() !== '') void add()
                }}
              />
              <Button onClick={() => void add()} disabled={busy || url.trim() === ''}>
                {busy ? (locale === 'en-US' ? 'Adding…' : '添加中…') : (locale === 'en-US' ? 'Add' : '添加')}
              </Button>
            </div>
            {error && <p className="mt-2 text-sm text-red-600">✕ {error}</p>}
            {notice && <p className="mt-2 text-sm text-emerald-600">✓ {notice}</p>}
            <p className="mt-2 text-xs text-zinc-500"><Localized zh="传播时延的诚实答案：client = 下一条命令即生效；runner = 需要升级到带 relay refresh 的版本后才会用新 relay（旧 runner 继续用原列表，无害）。删除被占用的 relay 会被 409 拦下。" en="Propagation timing: client = effective on the next command; runner = requires a version with relay refresh (older runners keep the old list). Deleting an in-use relay returns 409." /></p>
          </CardContent>
        </Card>
      )}

      {/* 见 jobs.tsx 同一处注释：overflow-hidden 会让宽表右侧列不可达。 */}
      <div className="overflow-x-auto rounded-lg border border-zinc-200 bg-white">
        <table className="w-full text-left text-sm">
          <thead className="bg-zinc-50 text-xs font-medium text-zinc-500">
            <tr>
              <th className="px-5 py-3">URL</th>
              <th className="px-2 py-3"><Localized zh="名字" en="Name" /></th>
              <th className="px-2 py-3"><Localized zh="使用" en="Usage" /></th>
              <th className="px-2 py-3"><Localized zh="加入时间" en="Added" /></th>
              <th className="px-2 py-3"><Localized zh="来源" en="Source" /></th>
              <th className="px-2 py-3 text-right"><Localized zh="操作" en="Actions" /></th>
            </tr>
          </thead>
          <tbody className="divide-y divide-zinc-100 text-zinc-700">
            {isLoading && (
              <tr>
                <td colSpan={6} className="px-5 py-8 text-center text-zinc-400">
                  <Localized zh="加载中…" en="Loading…" />
                </td>
              </tr>
            )}
            {isError && (
              <tr>
                <td colSpan={6} className="px-5 py-8 text-center">
                  <p className="text-sm text-red-600">
                    ✕ <Localized zh="加载失败：" en="Failed to load: " />{listError instanceof Error ? listError.message : String(listError)}
                  </p>
                  <Button variant="outline" size="sm" className="mt-2" onClick={() => void refetch()} disabled={isFetching}>
                    {isFetching ? <Localized zh="重试中…" en="Retrying…" /> : <Localized zh="重试" en="Retry" />}
                  </Button>
                </td>
              </tr>
            )}
            {data?.items.map((relay) => {
              const runners = usageByUrl.get(relay.url) ?? []
              return (
                <tr key={relay.id}>
                  {/* URL 列任何时候都保留、不折叠不隐藏——名字对不上时，这是排查的人能靠上的
                      最后一道保险，见 RelayNameCell 文件头注释。批次 2（docs/design/31）：
                      同时是去 /relays/:id 详情页的入口。 */}
                  <td className="px-5 py-3 font-mono text-xs">
                    <Link to={`/relays/${relay.id}`} className="hover:underline">
                      {relay.url}
                    </Link>
                  </td>
                  <td className="px-2 py-3">
                    <RelayNameCell
                      relay={relay}
                      suggested={suggestedByUrl.get(relay.url)}
                      isAdmin={isAdmin}
                      onSaved={() => qc.invalidateQueries({ queryKey: ['relays'] })}
                    />
                  </td>
                  <td className="px-2 py-3">
                    {runners.length === 0 ? (
                      // 0 台弱化提示色（08 §3.2）：可能是新加还没人用，也可能是没人愿意用
                      <span className="text-xs text-zinc-400"><Localized zh="0 台 runner" en="0 runners" /></span>
                    ) : (
                      <span className="inline-flex flex-wrap gap-1" title={runners.join('、')}>
                        <span className="text-xs text-zinc-500">{runners.length} <Localized zh="台：" en=":" /></span>
                        {runners.map((r) => (
                          <span key={r} className="rounded bg-zinc-100 px-1.5 py-0.5 text-xs text-zinc-700">
                            {r}
                          </span>
                        ))}
                      </span>
                    )}
                  </td>
                  <td className="px-2 py-3">{formatRelativeTime(relay.addedAt)}</td>
                  <td className="px-2 py-3 text-xs text-zinc-500">{relay.addedBy ?? '—'}</td>
                  <td className="px-2 py-3 text-right">
                    <div className="flex items-center justify-end gap-1.5">
                      <CopyLinkButton path={`/relays/${relay.id}`} />
                      {!isAdmin ? (
                        <span className="text-xs text-zinc-400">—</span>
                      ) : (
                        <ConfirmDialog
                          trigger={<Button size="sm" variant="outline"><Localized zh="删除" en="Delete" /></Button>}
                          title={locale === 'en-US' ? `Delete ${relay.url}?` : `删除 ${relay.url}？`}
                          description={
                            <>
                              <Localized zh="软删除，可用「重新添加同一 URL」撤销。" en="Soft delete; add the same URL again to restore it." />
                              {runners.length > 0 && (
                                <span className="mt-1 block text-amber-600">
                                  <Localized zh={<>⚠ 仍有 {runners.length} 台 runner 挂着它（{runners.join('、')}）——删除会让它们的地址上报开始被拒；未迁移完会被 409 拦下，确认要强行删除（这些 runner 将降级到 HTTP 路径）请再点一次确认。</>} en={<>⚠ {runners.length} runner(s) still use it ({runners.join(', ')}). Deleting it will reject their endpoint reports; confirm again to force deletion and fall back to HTTP.</>} />
                                </span>
                              )}
                            </>
                          }
                          confirmLabel={locale === 'en-US' ? 'Delete' : '删除'}
                          onConfirm={() => remove(relay, false)}
                        />
                      )}
                    </div>
                  </td>
                </tr>
              )
            })}
            {data && data.items.length === 0 && (
              <tr>
                <td colSpan={6} className="px-5 py-8 text-center text-zinc-400">
                  <Localized zh="还没有 relay——用上方输入框添加，或从「配置模板」部署一台新的" en="No relays yet — add one above or deploy a new one from the configuration template." />
                </td>
              </tr>
            )}
          </tbody>
        </table>
      </div>

      <DeployTemplatePanel />
    </div>
  )
}
