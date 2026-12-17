// manager/web/src/pages/runners.tsx —— 05 篇「4. Runners（/runners）」

import { useState } from 'react'
import { Link } from 'react-router-dom'
import { TriangleAlert } from 'lucide-react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { api, ApiError } from '@/lib/api'
import { Localized, useLocale } from '@/lib/i18n'
import { classifyListState } from '@/lib/query-state'
import { useSession } from '@/lib/use-session'
import { DiskBar } from '@/components/disk-bar'
import { JobStatusBadge } from '@/components/job-status-badge'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { CopyLinkButton } from '@/components/copy-button'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { formatRelativeTime } from '@/lib/format'
import type { ApiRunnerItem } from '@schema'

const OFFLINE_UNCERTAIN_THRESHOLD_MS = 10 * 60_000

// 2026-09-04：Iroh 自动上报地址组里，一小撮"已知本机虚拟网段"——不是判定它们没用，只是
// 弱化它们在人眼扫视时的优先级（约束②：措辞只陈述"这是什么"，不评价"该不该用它"）。
//
// 🔴 清单必须保守、小、可解释：宁可漏判（多显示几个不弱化，不影响正确性），也不能错判
// 把真实内网地址划进去——本仓库 docs/machines/01-机器事实快照.md 记录的生产内网就是 10.211.x.x 这类
// "看起来私有"的段，如果这里粗暴地把整个 10.0.0.0/8 都当噪音，会把真实可用地址一起弱化。
// 只收录"结构上就是虚拟网桥/回环，不可能是真实机器地址"的窄段。
const KNOWN_VIRTUAL_RANGES: Array<{ test: (ip: string) => boolean; reason: string }> = [
  { test: (ip) => ip === '127.0.0.1' || ip === '::1', reason: '本机回环地址，仅本机可达' },
  { test: (ip) => /^172\.(1[6-9]|2\d|3[01])\./.test(ip), reason: '本机虚拟网桥（Docker 默认桥接网段）' },
  { test: (ip) => ip.startsWith('192.168.122.'), reason: '本机虚拟网桥（libvirt 默认 NAT 网段）' },
]

function extractHost(addr: string): string {
  // directAddresses 是 "ip:port"（IPv6 形如 "[::1]:1234"），这里只取地址部分。
  if (addr.startsWith('[')) {
    const end = addr.indexOf(']')
    if (end !== -1) return addr.slice(1, end)
  }
  const idx = addr.lastIndexOf(':')
  return idx === -1 ? addr : addr.slice(0, idx)
}

function classifyAddress(addr: string): string | null {
  const ip = extractHost(addr)
  for (const { test, reason } of KNOWN_VIRTUAL_RANGES) {
    if (test(ip)) return reason
  }
  return null
}

function IrohAddressList({ runner }: { runner: ApiRunnerItem }) {
  const desc = runner.irohEndpointAddr
  if (!desc) {
    return <p className="mt-1 text-xs text-zinc-400"><Localized zh="尚未收到过 Iroh 地址上报" en="No Iroh endpoint report received yet" /></p>
  }
  // 🔴 离线时这组地址是"最后已知"，不是"当前"——不能让它看起来仍是当前状态（约束③）。
  // 上报本身是去抖的（地址没变就不重发），所以"在线但时间戳偏旧"是正常状态，不做警告色。
  const stale = !runner.online
  return (
    <div className="mt-1.5">
      <p className="text-xs text-zinc-500">
        {stale ? '最后已知地址' : '当前地址'}
        {runner.irohEndpointUpdatedAt !== null && (
          <span className="text-zinc-400"> · 上报于 {formatRelativeTime(runner.irohEndpointUpdatedAt)}</span>
        )}
      </p>
      {desc.directAddresses.length === 0 ? (
        <p className="mt-1 text-xs text-zinc-400"><Localized zh="（本次上报无候选地址）" en="(this report had no candidate addresses)" /></p>
      ) : (
        <ul className="mt-1 flex flex-wrap gap-1.5">
          {desc.directAddresses.map((addr) => {
            const reason = classifyAddress(addr)
            return (
              <li
                key={addr}
                title={reason ?? undefined}
                className={`rounded border px-1.5 py-0.5 font-mono text-[10px] ${
                  reason ? 'border-zinc-100 bg-zinc-50 text-zinc-400' : 'border-zinc-200 bg-white text-zinc-700'
                }`}
              >
                {addr}
              </li>
            )
          })}
        </ul>
      )}
    </div>
  )
}

// 2026-09-09（用户点名）：tags 是 manager 调度真正读取的字段（job.tags ⊆ runner.tags
// 的集合运算），labels 只是纯展示、从未被任何调度/匹配逻辑读取（见 schema/entities.ts
// 同名字段注释）——两者语义完全不同，之前 API 层连 tags 都不返回，页面上更是两个都没有，
// 一台 runner 排不出 job 时只能直连生产库或翻 runner.toml 才查得到原因。
//
// 🔴 视觉上必须能区分开：如果把它们渲成一模一样的两排小标签，「tags 影响调度、labels 不
// 影响调度」这句设计约束就在 UI 上被抹掉了——用不同的说明文字 + 不同的颜色（tags 用这个
// 页面上没有别的语义占用过的 indigo，labels 用其它"纯展示"信息（比如 Iroh 地址）已经在用
// 的中性 zinc），不是随手选的两种颜色。
//
// 空 tags 不能渲染成空白——空白和"这个字段根本不存在"看起来一样。2026-09-08 语义收紧后，
// 空 tags 不再是"不挑机器，谁都能接"，而是"只接同样没配置 tags 的 job"，这是一个有真实
// 行为后果的状态，必须显式说出来，不能让人以为"没写等于随便派"。
//
// 2026-09-09（方向 (a) manager 接管）：新增编辑能力。🔑 关键设计——PATCH 一次 tags 就是
// 把它设成这个值，不存在"临时改一下、心跳还能盖回去"的中间态。
//
// 🔴 2026-09-18（docs/design/39 阶段 1）：**上一条里的"中间态"现在从三个方向同时消失**，
// 这段注释据此重写（原来那一版整个前提是"有两个来源"，而现在是单一真相源）：
//   · heartbeat 不再写 tags（`manager/src/routes/runners.ts` 那一段已删）
//   · 注册也不再落 tags（收下但不写库，供旧 runner 二进制用）
//   · `reportedTags` / `tagsManagedByManager` / `tagsManagedAt` 三列已随 0035 迁移删除
// ⇒ 这个编辑框是 **tags 的唯一写入点**，`tags` 列也只由它改；不再有"浏览器/心跳谁赢"的
// 问题，也就没有"接管"这个概念了 ⇒ 角标、双值展示、"交还给 runner" 按钮全部删除。
// ⚠️ 保留下来的是**设空确认**（下面 `parsedDraftTags.length === 0` 那一支）——它跟"来源有
// 几个"无关：空 tags 仍会让这台机器接不到任何声明了 tags 的构建（`lib/tags.ts:100`），
// 一次点击就静默生效仍然是危险的，所以那套"点之前先看见后果"的 UX 必须留着。
function RunnerTagsAndLabels({ runner, isAdmin }: { runner: ApiRunnerItem; isAdmin: boolean }) {
  const { locale } = useLocale()
  const qc = useQueryClient()
  const [editing, setEditing] = useState(false)
  const [draft, setDraft] = useState('')
  const [pending, setPending] = useState(false)
  const [error, setError] = useState<string | null>(null)

  const startEdit = () => {
    setDraft(runner.tags.join(', '))
    setError(null)
    setEditing(true)
  }

  // 2026-09-09（team-lead 二次复核，§67 同构）：设空要在提交前就知道会不会命中确认
  // （parsedDraftTags 是管理员自己正在输入的值，不依赖任何服务端状态），所以直接放在
  // 渲染层面判断要不要走 ConfirmDialog（见下面 JSX），save() 本身只负责"确认过了就提交"。
  // ⚠️ 2026-09-18（docs/design/39）：原文写的是"跟交还到空共用同一套确认 UX"——交还那条
  // 路径已随阶段 1 删除，这个确认框现在是**唯一**使用者，不再是"共用"。
  const parsedDraftTags = draft
    .split(',')
    .map((t) => t.trim())
    .filter((t) => t.length > 0)

  const save = async (confirmEmpty = false) => {
    setPending(true)
    setError(null)
    try {
      await api.patchRunner(runner.id, { tags: parsedDraftTags, ...(confirmEmpty ? { confirmEmptyTags: true } : {}) })
      await qc.invalidateQueries({ queryKey: ['runners'] })
      setEditing(false)
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    } finally {
      setPending(false)
    }
  }

  return (
    <div className="mt-2 space-y-1.5">
      <div>
        <div className="flex flex-wrap items-center justify-between gap-x-2 gap-y-0.5">
          <p className="text-[11px] text-zinc-500">
            <Localized zh="调度依据 tags" en="Scheduling tags" />
            <span className="ml-1 text-zinc-400" title={locale === 'en-US' ? 'The manager uses job.tags ⊆ runner.tags to decide whether this machine can accept a job; changing this field changes scheduling.' : 'manager 用 job.tags ⊆ runner.tags 的集合运算决定这台机器能不能接一个 job——改这个字段会真的改变调度结果'}>
              <Localized zh="（影响调度）" en="(affects scheduling)" />
            </span>
          </p>
          {isAdmin && !editing && (
            <div className="flex gap-2">
              <button type="button" className="text-[10px] text-indigo-600 hover:underline" onClick={startEdit}>
                <Localized zh="编辑" en="Edit" />
              </button>
            </div>
          )}
        </div>

        {editing ? (
          <div className="mt-1 space-y-1.5">
            <Input
              value={draft}
              onChange={(e) => setDraft(e.target.value)}
              placeholder={locale === 'en-US' ? 'Comma-separated, e.g. linux, gpu; leave empty to accept jobs without tags' : '逗号分隔，例如：linux, gpu；留空 = 只接同样未配置 tags 的 job'}
              disabled={pending}
              className="h-7 text-xs"
            />
            <div className="flex gap-2">
              {parsedDraftTags.length === 0 ? (
                // 🔴 2026-09-09（team-lead 二次复核）：「点之前先看见后果」——这里不用等
                // 后端拒绝，管理员正在输入的值本身就已经告诉我们这次保存会命中确认，
                // 直接在提交前弹框，而不是一次点击就静默生效。
                // ⚠️ 2026-09-18（docs/design/39）：原来这段还列一行"这台机器本地实际上报的
                // 值"，用来对照 manager 打算设成的空——`reportedTags` 已随 0035 删除，没有
                // 对照物了，那半去掉。留下的这半（"保存后会变成什么、后果是什么"）仍然完整，
                // 也正是当初加这个弹框的理由（§㉞：下一步动作要如实，不能指向已不存在的路）。
                <ConfirmDialog
                  trigger={
                    <Button size="sm" disabled={pending}>
                      {pending ? '保存中…' : '保存'}
                    </Button>
                  }
                  title={`把「${runner.name}」的调度依据 tags 保存为空？`}
                  description={
                    <>
                      保存后这台机器的调度依据 tags 会立刻变成空——按当前调度规则，
                      <Localized zh={<>它将接不到任何声明了 tags 的构建，直到你再次修改。</>} en={<>It will not receive builds declaring tags until you edit it again.</>} />
                    </>
                  }
                  confirmLabel="保存为空"
                  onConfirm={() => save(true)}
                />
              ) : (
                <Button size="sm" disabled={pending} onClick={() => save(false)}>
                  {pending ? '保存中…' : '保存'}
                </Button>
              )}
              <Button size="sm" variant="outline" disabled={pending} onClick={() => setEditing(false)}>
                取消
              </Button>
            </div>
            {error && <p className="text-[10px] text-red-600">{error}</p>}
          </div>
        ) : (
          <>
            <div className="mt-1 flex flex-wrap gap-1.5">
              {runner.tags.length === 0 ? (
                <span className="rounded border border-amber-200 bg-amber-50 px-1.5 py-0.5 text-[10px] font-medium text-amber-700">
                  未配置（只接同样未配置 tags 的 job）
                </span>
              ) : (
                runner.tags.map((tag) => (
                  <span key={tag} className="rounded border border-indigo-200 bg-indigo-50 px-1.5 py-0.5 text-[10px] font-medium text-indigo-700">
                    {tag}
                  </span>
                ))
              )}
            </div>
            {error && <p className="mt-1 text-[10px] text-red-600">{error}</p>}
          </>
        )}

        {/* 🔴 2026-09-18（docs/design/39 阶段 1）：这里原来是「runner 自报 / effective tags
            双值分歧」展示，整块删除。

            它存在的前提是"有两个来源、可能不一致"——而阶段 1 之后只有 manager 一个来源
            （心跳与注册都不再写 tags，`reportedTags` 列已随 0035 迁移删除），双值在结构上
            不可能存在，没有可展示的分歧。**不是"为了简化 UI 而删"，是它描述的事实没有了。**

            ⚠️ 别把它读成"以后 runner 永远不会有自己的想法"——这台机器本地 `runner.toml` 里
            的 `tags =` 行仍然可能被改，但**改了不生效**：manager 端已不再读取心跳/注册带来的
            tags（上面删掉的那块正是它在 UI 上的消费者）。

            🔴 **但 runner 侧【还没】改 —— 阶段 2 未做**（2026-09-18 实测）：crates **仍在发**
            这个字段，`config.rs` 的 `tags` 字段也**尚未**标废弃、注释写的还是旧语义
            （"注册时上报，心跳可更新"）。两条发送链按**符号名**记（行号会漂移，别按行号找）：
            · 注册：`build_register_request()` 构造请求，在里面写 `tags`
              （`crates/forge-runner/src/main.rs`，基准 `be292a98` 时为 `:629` / `:654`）
            · 心跳：`HeartbeatEnv.tags`（`main()` 里装初值）→ `heartbeat_loop` 调
              `mgr.heartbeat(…, &tags)` → `HeartbeatRequest.tags`
              （`crates/forge-runner/src/main.rs` / `crates/forge-runner/src/mgr/client.rs:687`）
            ⚠️ 上面这些行号的基准是 **`be292a98`**（该 sha 下 crates 与当时工作区逐字一致）；
            crates 一改动行号就会漂移 ⇒ **要定位时用符号名，不要用行号**（CLAUDE.md §111）。
            ⇒ 别看到 `runner.toml` 里 `tags =` 还"像是有用的"就以为阶段 2 已经落地；
            **本条只保证 manager 侧已经忽略它**。
            那整批清理（停发两处 + 字段标废弃 + 改注释）在 `docs/design/39` §九「阶段 2」，
            文档写明**可以无限期推迟**。 */}
      </div>
      <div>
        <p className="text-[11px] text-zinc-400">
          <Localized zh="备注 labels" en="Notes labels" />
          <span className="ml-1 text-zinc-300"><Localized zh="（纯展示，不参与调度）" en="(display only; not used for scheduling)" /></span>
        </p>
        <div className="mt-1 flex flex-wrap gap-1.5">
          {runner.labels.length === 0 ? (
            <span className="text-[10px] text-zinc-300"><Localized zh="未配置" en="Not configured" /></span>
          ) : (
            runner.labels.map((label) => (
              <span key={label} className="rounded border border-zinc-200 bg-zinc-50 px-1.5 py-0.5 text-[10px] text-zinc-500">
                {label}
              </span>
            ))
          )}
        </div>
      </div>
    </div>
  )
}

function ProtocolBadge({ runner }: { runner: ApiRunnerItem }) {
  const { protocol } = runner
  if (protocol.status === 'compatible') {
    return <span className="rounded border border-emerald-200 bg-emerald-50 px-1.5 py-0.5 text-[10px] font-medium text-emerald-700"><Localized zh="协议兼容" en="Protocol compatible" /></span>
  }
  if (protocol.status === 'incompatible') {
    return <span className="rounded border border-red-200 bg-red-50 px-1.5 py-0.5 text-[10px] font-medium text-red-700"><Localized zh="协议不兼容" en="Protocol incompatible" /></span>
  }
  return <span className="rounded border border-amber-200 bg-amber-50 px-1.5 py-0.5 text-[10px] font-medium text-amber-700"><Localized zh="协议未知" en="Protocol unknown" /></span>
}

function RunnerCard({ runner, isAdmin }: { runner: ApiRunnerItem; isAdmin: boolean }) {
  const { locale } = useLocale()
  const qc = useQueryClient()
  const offline = !runner.online
  const offlineForLong =
    offline && runner.lastHeartbeatAt !== null && Date.now() - runner.lastHeartbeatAt > OFFLINE_UNCERTAIN_THRESHOLD_MS
  const protocolIncompatible = runner.protocol.status === 'incompatible'
  const isNative = runner.executorKind === 'native'
  // 【2026-09-04 补】禁用交互的原因输入——可选填，留空则不带 reason 字段（后端把它当
  // null 存，不是空字符串；一个没有填写入口的原因字段永远是 null，那是假审计，所以这次
  // 顺手把入口也加上，不是只在 DB 里加列）。
  const [disableReason, setDisableReason] = useState('')
  const [confirmFreshHeartbeat, setConfirmFreshHeartbeat] = useState(false)

  const handleToggle = async (nextState: 'active' | 'disabled', reason?: string) => {
    await api.patchRunner(runner.id, { state: nextState, reason: reason?.trim() || undefined })
    qc.invalidateQueries({ queryKey: ['runners'] })
  }

  return (
    /* 离线用红色,不是灰色 + 半透明。
       原来的做法是「变灰 + opacity-60」——那是**弱化**,而离线恰恰是需要**被看见**的状态:
       一台 runner 掉线意味着它上面的构建都派不出去、它的历史日志也翻不了(manager 不落盘、
       只转发)。2026-08-26 用户实测反馈:一片绿色卡片里那张灰卡"不好看出来"。
       灰色在界面语义里表示「次要/已停用」,而离线是**异常**,该用告警色。
       ⚠️ 注意跟「已禁用」区分:禁用是人主动做的,继续用灰色是对的——那才是真的次要。 */
    <article className={`rounded-lg border p-5 ${offline ? 'border-red-300 bg-red-50/40' : protocolIncompatible ? 'border-red-300 bg-white' : 'border-zinc-200 bg-white'}`}>
      <div className="flex items-center gap-2">
        <span className={`size-2 rounded-full ${offline ? 'bg-red-500' : 'bg-emerald-500'}`} />
        <Link to={`/runners/${runner.id}`} className={`font-medium hover:underline ${offline ? 'text-red-900' : ''}`}>
          <h2 className="inline">{runner.name}</h2>
        </Link>
        <ProtocolBadge runner={runner} />
        {/* 批次 2（docs/design/31）：复制这台 runner 详情页的链接。放在标题行最靠右，
            跟下面「禁用」按钮同一行为习惯——不抢视觉重心，但随时够得到。 */}
        <span className="ml-auto">
          <CopyLinkButton path={`/runners/${runner.id}`} />
        </span>
        {offline && (
          <span className="rounded border border-red-300 bg-red-100 px-1.5 py-0.5 text-[10px] font-medium text-red-700">
            <Localized zh="离线" en="Offline" /> {runner.lastHeartbeatAt ? formatRelativeTime(runner.lastHeartbeatAt) : (locale === 'en-US' ? 'Unknown' : '未知')}
          </span>
        )}
        {runner.state === 'disabled' && (
          <span className="rounded border border-zinc-300 bg-zinc-100 px-1.5 py-0.5 text-[10px] font-medium text-zinc-600">
            {runner.retiredAt !== null ? (locale === 'en-US' ? 'Retired' : '已退役') : (locale === 'en-US' ? 'Disabled' : '已禁用')}{(runner.retiredAt ?? runner.stateChangedAt) !== null ? ' · ' + formatRelativeTime((runner.retiredAt ?? runner.stateChangedAt)!) : ''}
          </span>
        )}
      </div>
      {/* 2026-09-04：httpUrl 是手工填的登记值，实测已近零流量（docs/verification 相关
          调查），保留展示但不再暗示"这是连接用的地址"——真实地址组见下方 IrohAddressList。 */}
      <p className="mt-1 text-xs text-zinc-400">
        <span className="text-zinc-300"><Localized zh="登记值，已不用于连接：" en="Registered value, no longer used for connection: " /></span>
        <span className="font-mono">{runner.httpUrl.replace(/^https?:\/\//, '')}</span>
      </p>
      <IrohAddressList runner={runner} />
      <RunnerTagsAndLabels runner={runner} isAdmin={isAdmin} />
      {/* 2026-09-09（用户点名）：v0.12.0 把 tags 匹配语义收紧成
          `runnerSatisfiesJobTags`（lib/tags.ts:100）——空 tags 只匹配同样空 tags 的 job，
          不再是"什么都能接"。现在的工程基本都声明了归属 tag，于是一台 tags=[] 的 runner
          **结构性接不到任何一个声明了 tags 的构建**，而卡片上其它信号（在线/心跳/协议）
          一切正常——这正是本仓库那条统领纪律说的"错了但什么都不响"，这里加一条会响的。
          用词故意不写"建议配置"这种软话，直接说后果，跟上面"未配置"那个小徽标（RunnerTagsAndLabels
          里）分工不同：那个是常驻的状态标记，这条是单独一行、说清楚代价的告警。
          🔴 只在 !offline 时显示，跟下面隧道告警同一个判据：state='disabled' 时
          online 恒为 false（api-runners.ts 的 GET 路由：online 要求 state==='active'），
          disabled/offline 的机器本来就不会被派新活，再叠加一条 tags 告警是重复信号、
          不提供新信息（同源判断见下面隧道告警那段注释"离线机器没有隧道是理所当然的，
          对它再报一次只会稀释这条信号"）。

          🔴 2026-09-09 ab-reviewer 复核指出：这条告警当时必须按 tagsManagedByManager 分两种
          文案，不能只有一种——管理员可以合法 PATCH {tags:[]} 显式接管成空，这时"这台机器
          没有配置 tags"是一句假话（真相是 reportedTags 可能非空，是 manager 主动设成了
          空）。（那段历史理由见 git 历史，本段按下面的阶段 1 改写。）

          🔴 2026-09-18（docs/design/39 阶段 1）：两种文案合并成一种，而且**下一步动作也换
          了**，不是简单地把两支拼一起：
          · 分两种的前提没了——唯一来源是 manager，"是不是 manager 设成空的"不再可区分，
            也不必区分（两种情况下一步动作本来就相同）。
          · ⚠️ **但绝不能直接保留原来 else 那一支的文案**：它写的是「去这台机器上配置
            `runner.toml` 的 tags 才能解决」——阶段 1 之后 **manager 端不再采信** runner 报上来的
            tags，照它做的人会白跑一趟 SSH、改完重启、然后**什么都没有发生**。
            ⚠️ **准确说是"manager 忽略"，不是"runner 不读"**：runner 自己仍然读 `runner.toml`、
            仍然会在心跳里把它带上来（**阶段 2 未做**，见本文件上面那条注释）——只是那份值到
            manager 这一侧被丢掉了。判据（后果）不变，变的只是原因的措辞。
            正是本仓库那条统领纪律的形状，而且这次是我们自己在文案里主动指的路。
          · 所以：内层那句调度后果（"空 tags 只匹配同样没有配置 tags 的 job / 声明了 tags
            的构建不会派给它"）仍然为真，**保留**；把下一步动作改成指向**本页的「编辑」**
            ——那是现在唯一的写入点。
            （CLAUDE.md §㉞：说了但说错了比静默更危险。） */}
      {!offline && runner.tags.length === 0 && (
        <p className="mt-2 rounded-md border border-amber-200 bg-amber-50 px-3 py-2 text-xs text-amber-800">
          <>
            ⚠ 这台机器的调度依据 tags 是空的——按当前调度规则，空 tags 只匹配同样没有配置 tags 的 job。
            <Localized zh={<><strong>只要提交的构建声明了任何 tags，就不会派给这台机器</strong>：不是“建议配置”，是当前配置下它接不到任何声明了 tags 的构建，用上面的「编辑」加上归属 tag 才能解决。</>} en={<><strong>Any build declaring tags will not be assigned to this machine</strong>. Use “Edit” above to add an ownership tag.</>} />
          </>
        </p>
      )}
      {runner.state === 'disabled' && runner.stateChangeReason && (
        <p className="mt-1 text-xs text-zinc-500">原因：{runner.stateChangeReason}</p>
      )}
      {runner.protocol.status === 'incompatible' && (
        <p className="mt-3 rounded-md border border-red-200 bg-red-50 px-3 py-2 text-xs text-red-700">
          ⚠ 心跳可达，但控制面协议不兼容：runner r{runner.protocol.reportedRevision ?? '?'} / manager r{runner.protocol.managerRevision}。
          本阶段只观测；下一阶段会停止向它分配新 job。
        </p>
      )}
      {runner.protocol.status === 'unknown' && (
        <p className="mt-3 text-xs text-amber-700">
          未观察到协议 headers（旧 runner、尚未发起控制请求，或中间代理剥离 headers）。
        </p>
      )}
      {runner.protocol.tunnelStatus === 'incompatible' && (
        <p className="mt-2 text-xs text-red-700">
          ⚠ 反向隧道 wire version 不匹配：runner v{runner.protocol.tunnelWireVersion} / manager v{runner.protocol.managerTunnelWireVersion}。
        </p>
      )}
      {isNative ? (
        <p className="mt-2 rounded-md border border-amber-200 bg-amber-50 px-3 py-2 text-xs text-amber-800">
          {locale === 'en-US' ? (
            <>The native runner does not implement reverse tunnels, so <strong>build logs cannot be viewed from the management page or <code>forge logs</code></strong>. This is not a network failure. Sign in to the machine to inspect its logs. The path depends on its LaunchDaemon; run <code>ls /Library/LaunchDaemons | grep forge</code> and inspect <code>StandardOutPath</code>. A reported forge workspace root is <code>{runner.workspaceRoot}</code>.</>
          ) : (
            <>native runner 当前未实现反向隧道，所以<strong>构建日志无法通过管理页或 <code>forge logs</code> 翻查</strong>。这不是网络故障，构建本身不受影响。日志在那台机器上，得登录去看——⚠ 但<strong>这个页面不能告诉你它在哪</strong>：落盘位置由那台机器自己的 LaunchDaemon 配置决定，各台部署目录都不同。上机器后先 <code>ls /Library/LaunchDaemons | grep forge</code> 找 plist，再读 <code>StandardOutPath</code>。定位线索（不保证）：本卡片这台机器自己上报的 forge 工作目录是 <code>{runner.workspaceRoot}</code>。</>
          )}
        </p>
      ) : (
        /* 「心跳正常但隧道断了」是 docker runner 一个真实且**只靠这张卡上其它信号完全看不出来**的状态：
           2026-08-26 两台 runner-pool 就处在 online + active + tunnelStatus=compatible 三个绿灯
           之下，日志功能却彻底不可用（半开死连接，详见 runner 侧 tunnel/mod.rs 的存活检测注释）。
           所以这条告警的触发条件是「在线 **且** 无隧道」——离线机器没有隧道是理所当然的，
           对它再报一次只会稀释这条信号。native 不启动 tunnel_loop，必须走上面的独立文案。 */
        !offline && !runner.protocol.tunnelConnected && (
          <p className="mt-2 rounded-md border border-amber-200 bg-amber-50 px-3 py-2 text-xs text-amber-800">
            <Localized zh={<>⚠ 心跳正常，但当前没有到这台 runner 的反向隧道——<strong>它的构建日志现在翻查不了</strong>（管理页与 <code>forge logs</code> 都会失败）。构建本身不受影响。runner 侧会自动重连，持续如此说明这台机器到 manager 的 WebSocket 通不了。</>} en={<>⚠ The heartbeat is healthy, but this runner has no reverse tunnel — <strong>its build logs cannot currently be viewed</strong> (the management page and <code>forge logs</code> will fail). The build itself is unaffected; persistent failures mean its WebSocket cannot reach the manager.</>} />
          </p>
        )
      )}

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

      <div className="mt-4 flex items-center justify-between text-xs text-zinc-500">
        <span>
          心跳 {runner.lastHeartbeatAt ? formatRelativeTime(runner.lastHeartbeatAt) : '从未'} · 并发 {runner.currentJob ? 1 : 0}/{runner.maxConcurrent}
        </span>
        {isAdmin && runner.retiredAt === null && (
          runner.state === 'active' ? (
            <ConfirmDialog
              trigger={<Button size="sm" variant="outline"><Localized zh="禁用" en="Disable" /></Button>}
              title={`禁用 ${runner.name}？`}
              description="禁用后不再分配新 job，已经在跑的构建不受影响，会正常跑完。"
              confirmLabel="禁用"
              reasonField={{
                label: '原因（可选，事后排查用）',
                placeholder: '例如：镜像被清理、磁盘不足、排查中…',
                value: disableReason,
                onChange: setDisableReason,
              }}
              onConfirm={async () => {
                await handleToggle('disabled', disableReason)
                setDisableReason('')
              }}
            />
          ) : (
            <div className="flex items-center gap-2">
              <Button size="sm" variant="outline" onClick={() => handleToggle('active')}><Localized zh="启用" en="Enable" /></Button>
              <ConfirmDialog
                trigger={<Button size="sm" variant="destructive"><Localized zh="移除" en="Remove" /></Button>}
                title={'移除 ' + runner.name + '？'}
                confirmLabel="移除 runner"
                onOpenChange={() => setConfirmFreshHeartbeat(false)}
                description={<>
                  <span>历史构建与runner身份记录会保留并标为已退役，runner token和网络端点会被撤销；机器不能再用旧runner token接入。此操作不会删除远端文件。重新登记需要独立的 bootstrap 授权，无法靠普通启用恢复。移除后这个名字（{runner.name}）仍被历史记录占用，这台机器将来若要重新接入，必须使用新名字。</span>
                  <label className="mt-3 flex items-start gap-2 text-sm">
                    <input type="checkbox" checked={confirmFreshHeartbeat} onChange={(event) => setConfirmFreshHeartbeat(event.target.checked)} />
                    <span><Localized zh="我已确认后果，即使该机器仍有新鲜心跳也要移除（活跃任务仍会阻止操作）" en="I understand the consequences and want to remove it even with a fresh heartbeat (active jobs still block this action)" /></span>
                  </label>
                </>}
                onConfirm={async () => {
                  await api.deleteRunner(runner.id, confirmFreshHeartbeat)
                  qc.invalidateQueries({ queryKey: ['runners'] })
                  qc.invalidateQueries({ queryKey: ['jobs'] })
                }}
              />
            </div>
          )
        )}
      </div>

      {offlineForLong && runner.currentJob && (
        <p className="mt-3 rounded-md border border-red-200 bg-red-50 px-3 py-2 text-xs text-red-700">
          ⚠ 有 job 状态未知
        </p>
      )}
    </article>
  )
}

export default function Runners() {
  const { t, locale } = useLocale()
  const { isAdmin } = useSession()
  const [includeRetired, setIncludeRetired] = useState(false)
  const { data, isLoading, error, refetch, isFetching } = useQuery({
    queryKey: ['runners', includeRetired],
    queryFn: includeRetired ? api.runnersIncludingRetired : api.runners,
    refetchInterval: 10_000,
  })
  const activeAlertsQuery = useQuery({
    queryKey: ['alerts', 'active'],
    queryFn: api.alerts.active,
    refetchInterval: 15_000,
  })
  // 四态判定（docs/design/31 §十四 批次 0.5 ②）：原实现只有 `isLoading` + `data?.items.map`
  // ⇒ 请求失败时 data=undefined ⇒ 渲染成一张卡都没有，**与"真的一台 runner 都没有"同形**
  // （§㉟）。判定在 `lib/query-state.ts`，error 优先于 empty。
  const listState = classifyListState({
    isLoading,
    error,
    itemCount: data?.items.length ?? 0,
  })

  return (
    <div className="space-y-6">
      <header>
        <p className="mb-1 text-sm text-zinc-500"><Localized zh="执行资源" en="Execution resources" /></p>
        <h1 className="text-2xl font-semibold tracking-tight">{locale === 'en-US' ? 'Runners' : 'Runner'}</h1>
        <label className="mt-2 flex items-center gap-2 text-sm"><input type="checkbox" checked={includeRetired} onChange={event => setIncludeRetired(event.target.checked)} /><Localized zh="显示已退役runner" en="Show retired runners" /></label>
      </header>

      {activeAlertsQuery.data && activeAlertsQuery.data.items.length > 0 && (
        <div className="rounded-lg border border-amber-300 bg-amber-50 px-4 py-3 text-sm text-amber-950">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="flex items-center gap-2 font-medium">
              <TriangleAlert className="size-4 text-amber-600" aria-hidden="true" />
              <Localized
                zh={`当前有 ${activeAlertsQuery.data.items.length} 条活跃 Runner 告警`}
                en={`${activeAlertsQuery.data.items.length} active runner alert(s)`}
              />
            </div>
            <Link to="/webhooks" className="text-xs font-medium text-amber-800 underline underline-offset-2 hover:text-amber-950">
              <Localized zh="管理告警通知 →" en="Manage webhooks →" />
            </Link>
          </div>
          <ul className="mt-2 space-y-1 text-xs">
            {activeAlertsQuery.data.items.slice(0, 5).map((alert) => (
              <li key={`${alert.runnerId}:${alert.alertKey}`} className="flex flex-wrap items-center gap-2">
                <Link
                  to={`/runners/${alert.runnerId}`}
                  className="font-medium underline underline-offset-2 hover:text-amber-700"
                >
                  {alert.runnerName}
                </Link>
                <span className="text-amber-900">{alert.summary}</span>
              </li>
            ))}
          </ul>
        </div>
      )}

      {listState === 'loading' && <p className="text-sm text-zinc-400">{t('loading')}</p>}

      {listState === 'error' && (
        <div className="rounded-lg border border-red-200 bg-red-50 px-4 py-3 text-sm">
          <p className="text-red-700">
            ✕ {t('errorLoading')}：{error instanceof ApiError ? error.localizedMessage(locale) : String(error)}
          </p>
          <Button
            variant="outline"
            size="sm"
            className="mt-2"
            onClick={() => void refetch()}
            disabled={isFetching}
          >
            {isFetching ? '重试中…' : '重试'}
          </Button>
        </div>
      )}

      {listState === 'empty' && <p className="text-sm text-zinc-400">{t('noRunners')}</p>}

      <div className="grid grid-cols-1 gap-4 md:grid-cols-2">
        {data?.items.map((runner) => (
          <RunnerCard key={runner.id} runner={runner} isAdmin={isAdmin} />
        ))}
      </div>
    </div>
  )
}
