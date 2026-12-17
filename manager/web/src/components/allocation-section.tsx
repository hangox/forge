// manager/web/src/components/allocation-section.tsx —— 调度决策折叠区（2026-08-28 调度可观测性）。
//
// 【先讲意图】把"这次 job 为什么派给这台 runner"从黑盒里拿出来——用户问"是不是没给我
// 优先机器"时不用猜。数据来自 BuildSnapshot.allocationStats（picker.ts 决策时就落库，
// 不是事后推断）：picked runner（页面头部本来就显示）之外，这里展示**首选是谁（如果
// 不同）/ 为什么改派 / 是否命中粘性 / 候选数**。
//
// 【为什么是折叠区而不是平铺】跟 SyncFilesSection 同一个理由：这份信息大多数时候用户
// 不需要每次都看，避免详情页信息过载。
// 🔴 **但默认状态是展开的**（2026-09-15 改为 `defaultOpen`，用户要求）——原来这里是收起的，
// 与 SyncFilesSection 一致；改的理由是"用户不展开看，这一区就等于不存在"：它存在的全部意义
// 是回答"这次为什么派给这台 runner"，而这个疑问恰恰是在页面上随手一瞥时产生的，不是在
// "特地去查"时产生的。**这与"避免过载"并不矛盾**：折叠区仍在，不想看的人一眼扫过即可，
// 代价只是详情页多占几行。折叠状态不落 URL/不落 storage，刷新即回到展开。
// ⚠️ SyncFilesSection（同步文件）**没有跟着改**，两者现在的默认状态不一致——那是有意的：
// 本次只收到"调度这一区默认展开"这一条要求，不要顺手把另一个也改了（见汇报里的待确认项）。
//
// 【与 SyncFilesSection 的不同】**不需要懒加载**——数据就在 snapshot 里（页面加载时已经
// 拿到），折叠只是视觉收敛，没有额外请求（preferredRunnerId → runner 名的映射会顺手
// 拉一次 runners 列表，react-query 有缓存，成本可忽略）。
//
// 【旧数据显示】allocationStats 的两个新字段（preferredRunnerId/allocationReason）是
// 2026-08-28 加的**可选**字段——改动之前落库的 job 没有它们。这是正常状态不是错误：
// 显示"（旧数据未记录）"，不猜测、不把缺失渲染成任何一种原因。

import { useQuery } from '@tanstack/react-query'
import { ChevronDown } from 'lucide-react'
import { api } from '@/lib/api'
import { Localized, useLocale } from '@/lib/i18n'
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from '@/components/ui/collapsible'
import type { BuildSnapshot } from '@schema'

/** allocationReason → 给人看的一句话。语义的权威定义在 schema/common.ts allocationReason
 * 注释（与 picker.ts 分支一一对应），这里只做翻译，不新增语义。 */
const REASON_LABEL: Record<string, { zh: string; en: string }> = {
  'sticky-hit': { zh: '粘性命中——首选可用且空闲，直接派给它', en: 'Sticky hit — the preferred runner was available and idle' },
  'preferred-queued': { zh: '全体候选都忙，仍派给首选排队等它', en: 'All candidates were busy; queued behind the preferred runner' },
  'preferred-busy': { zh: '首选正忙，负载均衡改派了别的机器', en: 'Preferred runner was busy; load balancing selected another' },
  'preferred-suspect': { zh: '首选最近一次 runner 侧失败（镜像/属主/执行体问题），粘性被降级改派', en: 'Preferred runner recently failed; sticky scheduling fell back' },
  'preferred-unavailable': { zh: '首选不在候选里（离线/协议不兼容/能力不足/正跑同 project），改派', en: 'Preferred runner was not a candidate (offline, incompatible, lacking capability, or busy)' },
  'no-history': { zh: '该 project 没有历史分配记录，直接负载均衡', en: 'This project has no allocation history; load balancing selected the runner' },
}

export function AllocationSection({ snapshot }: { snapshot: BuildSnapshot }) {
  const { locale } = useLocale()
  const stats = snapshot.allocationStats
  // preferredRunnerId → runner 名：runners 列表有 name；查不到（已注销）就显示原始 id。
  const { data: runners } = useQuery({ queryKey: ['runners'], queryFn: api.runners })
  const nameOf = (id: string) => runners?.items.find((r) => r.id === id)?.name ?? id

  const preferredName = stats?.preferredRunnerId ? nameOf(stats.preferredRunnerId) : null
  const pickedName = snapshot.runner?.name ?? '尚未分配'
  const reason = stats?.allocationReason ?? null

  return (
    // 🔴 `defaultOpen`（2026-09-15，按用户要求改成默认展开）：折叠状态是 Radix 的非受控内部
    // 状态，不落 URL、不落 storage ⇒ 刷新/重进页面回到默认展开。理由与影响见文件头那段。
    <Collapsible defaultOpen className="rounded-lg border border-zinc-200 bg-white">
      <CollapsibleTrigger className="group flex w-full items-center justify-between gap-6 px-5 py-4 text-left">
        <div className="flex items-center gap-2">
          <ChevronDown className="size-4 text-zinc-400 transition-transform group-data-[state=closed]:-rotate-90" aria-hidden="true" />
          <h2 className="font-medium"><Localized zh="调度" en="Scheduling" /></h2>
        </div>
        <p className="text-xs text-zinc-500"><Localized zh="这次为什么派给这台 runner" en="Why this runner was selected" /></p>
      </CollapsibleTrigger>
      <CollapsibleContent>
        <div className="border-t border-zinc-200 px-5 py-4">
          {!stats ? (
            <p className="text-sm text-zinc-500"><Localized zh="这个 job 还没有调度记录（未到分配阶段，或旧版本数据未记录）。" en="This job has no scheduling record (allocation has not started, or it predates this field)." /></p>
          ) : (
            <dl className="grid grid-cols-[max-content_1fr] items-baseline gap-x-6 gap-y-2 text-sm">
              <dt className="text-zinc-500"><Localized zh="派发结果" en="Dispatch result" /></dt>
              <dd className="text-zinc-800">
                {pickedName}
                {stats.sticky ? (
                  <span className="ml-2 rounded bg-emerald-50 px-1.5 py-0.5 text-xs text-emerald-700"><Localized zh="粘性命中" en="Sticky hit" /></span>
                ) : stats.coldStart ? (
                  <span className="ml-2 rounded bg-amber-50 px-1.5 py-0.5 text-xs text-amber-700"><Localized zh="冷启动" en="Cold start" /></span>
                ) : null}
              </dd>

              <dt className="text-zinc-500"><Localized zh="当时的首选" en="Previous preference" /></dt>
              <dd className="text-zinc-800">
                {preferredName === null ? (
                  <span className="text-zinc-400"><Localized zh="无历史记录（首次构建）" en="No history (first build)" /></span>
                ) : preferredName === snapshot.runner?.name ? (
                  `${preferredName}（即派发结果）`
                ) : (
                  <>
                    {preferredName}
                    <span className="text-zinc-500"><Localized zh="（未选中——见下面的原因）" en="(not selected — see the reason below)" /></span>
                  </>
                )}
              </dd>

              <dt className="text-zinc-500"><Localized zh="原因" en="Reason" /></dt>
              <dd className="text-zinc-800">
                {reason ? (
                  REASON_LABEL[reason] ? (locale === 'en-US' ? REASON_LABEL[reason].en : REASON_LABEL[reason].zh) : reason
                ) : (
                  <span className="text-zinc-400"><Localized zh="（旧数据未记录——2026-08-28 之前的 job 没有这个字段）" en="(not recorded by older data — jobs before 2026-08-28 do not have this field)" /></span>
                )}
              </dd>

              <dt className="text-zinc-500"><Localized zh="候选数" en="Candidates" /></dt>
              <dd className="text-zinc-800">{stats.candidateCount} {locale === 'en-US' ? 'candidate(s)' : '台'}</dd>
            </dl>
          )}
        </div>
      </CollapsibleContent>
    </Collapsible>
  )
}
