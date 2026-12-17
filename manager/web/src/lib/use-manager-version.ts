// manager/web/src/lib/use-manager-version.ts
//
// `manager <version> · <commit>` 这一半的数据源（2026-09-15）。两处消费——侧边栏底部一行
// 小字、job 详情页头部一个徽章——共用同一个 queryKey，react-query 会把它们合并成一次请求；
// 两处显示的是同一份事实，不会因为各查一次而在同一屏上打架。
//
// 【为什么没有数据时不给占位值】返回 `null` 由调用方决定"不显示 manager 这半"，而不是在这里
// fallback 成 `'dev'`/`'unknown'` 之类：那会在真实版本回来之前先显示一个**看起来像真版本**
// 的假值，而 "manager dev · unknown" 与"真的跑在 dev 构建上"在页面上完全一样（本仓库 §91
// 那一族）。判据同 `allocation-section.tsx` 的"旧数据未记录"：缺就说缺，不猜。
//
// 🔴 **契约变了（2026-09-17）**：以前是全站唯一的版本读数，`null` 会让调用方整行/整个徽章
// 都不渲染。现在旁边多了一个 web 半边（`lib/web-build-info.ts` 的 `WEB_BUILD_INFO`，构建期
// 常量、永不缺失），调用方
// （`layout.tsx`/`job-detail.tsx`）改成**永远渲染** `ComponentVersionsText`，manager 半边
// 由那个组件自己按这里返回的 `null` 处理（只是不画 manager 那一行，不是整个不画）。这个 hook
// 本身的"缺就返回 null、不猜"这条逻辑**没有变**，变的只是消费方怎么用这个 `null`。

import { useQuery } from '@tanstack/react-query'
import { api } from './api'

export interface ManagerVersion {
  version: string
  /** `null` = 这个 manager 没给 commit（旧 manager + 新 web 的部署顺序窗口）⇒ 只显示版本号那半。 */
  commit: string | null
}

export function useManagerVersion(): ManagerVersion | null {
  const { data } = useQuery({
    queryKey: ['manager-health'],
    queryFn: api.health,
    // 版本在一次部署内不会变；管理页大多数页面不关心这一行，别每次切页都打一次探针。
    staleTime: 5 * 60 * 1000,
    // ⚠️ 这里刻意关掉默认的 `retry: 1`（`main.tsx` 的 QueryClient 默认值）。job-detail 那处
    // 保留默认重试，是因为那条查询是**页面主体**、失败要能让用户点"重试"；这一条只是装饰性的
    // 一行小字，失败没有可做的动作，重试只会在 manager 不可达时多留一条控制台噪音。
    retry: false,
  })
  // `version` 是渲染的必要条件；`commit` 缺失只砍掉 `· <sha>` 那半，不影响版本号本身。
  if (!data?.version) return null
  return { version: data.version, commit: data.commit ?? null }
}
