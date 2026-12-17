// manager/web/src/components/pending-release-notice.tsx —— "有版本已 staged、没人发布"的全站提醒条
//
// 【为什么它挂在 Layout 上、而不是只存在于 /releases 里】docs/design/24 §六.4 的原话是：
// 管理页必须**显眼地**展示"有 staged 但未 activate 的版本"，否则这道人工闸门会退化成一个
// 永远没人记得去点的步骤。一个需要人主动去翻的页面，在"没人翻"和"没有待发布版本"这两件事上
// 给出的现象是**完全相同的**（本仓库 §㉟/§㊷ 那一族）。⇒ 提醒必须出现在人本来就会看到的地方。
//
// 【只在 admin 会话下发起请求】只读用户没有发布权限，让每次页面加载都为一条看不见的横幅打一次
// API 没有意义；而且 admin 判断本身是会话里已有的事实，不需要额外请求。
//
// 【出错时故意什么都不显示，是判断过的，不是漏掉的】404（这台 manager 还没有 CLI 分发端点）和
// 503（没配 release 存储）都**不该**在每一页顶部挂一条红色横幅——那种页面上到处挂警告的形态会把
// 真信号淹没。这两类的详细解释在 /releases 页里（那里是它们该被看到的地方），这里只保持安静。
// ⚠️ 安静是有代价的：如果 release 接口长期坏着，这条提醒就永久沉默。所以 /releases 页必须始终
//    出现在导航里（不按权限或数据隐藏入口），运维进得去就能看见失败原文。

import { Link } from 'react-router-dom'
import { Rocket } from 'lucide-react'
import { useQuery } from '@tanstack/react-query'
import { api } from '@/lib/api'
import { useSession } from '@/lib/use-session'


export function PendingReleaseNotice() {
  const { isAdmin } = useSession()
  const { data } = useQuery({
    queryKey: ['client-releases'],
    queryFn: api.clientReleases,
    enabled: isAdmin,
    retry: false,
    refetchInterval: 60_000, // 与 runners 页同一量级的轮询；发布是低频动作，不需要更凶
  })

  if (!isAdmin || !data) return null
  // 计数取服务端（§六.4 的判据不该散到浏览器里）。计数与列表条数不一致时本页只显示条数，
  // 矛盾由 /releases 页专门报（describeStoreInconsistency）——这里不自己 filter+length 换一个数。
  if (data.stagedCount === 0) return null

  return (
    <div className="mb-6 rounded-lg border border-amber-300 bg-amber-50 px-4 py-3" role="status">
      <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-sm text-amber-900">
        <Rocket className="size-4 shrink-0" aria-hidden="true" />
        <span className="font-medium">{data.stagedCount} 个 CLI 版本已 staged、还没人发布</span>
        {/* 不在这里报"是哪一条"：那要在前端比版本号，而版本序比较只能有服务端一处实现
            （理由见 lib/client-releases.ts 文件头）。具体哪几条在 /releases 的待发布区逐行列出。 */}
        <span className="text-xs text-amber-800">
          当前 latest 仍是 {data.latest ? data.latest.version : '（从未发布过任何版本）'}——现在跑 forge update 的机器拿不到新版本
        </span>
        <Link to="/releases" className="ml-auto whitespace-nowrap text-xs font-medium underline decoration-dotted hover:text-amber-700">
          去发布页确认并放量 →
        </Link>
      </div>
    </div>
  )
}
