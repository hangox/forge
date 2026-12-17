import { useEffect, useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { fetchHealth, fetchJobs, fetchJobDetail } from '@/lib/api'
import type { Job, JobDetail } from '@/lib/types'

/**
 * 任务列表：3 秒轮询一次。
 *
 * 🔴 轮询是**功能**不是偷懒：顶部「最后一条事件 N 秒前」徽标取「信封 recvAtMs」与
 * 「列表里这条 job 的 lastEventAt」的较大者。⚠️ 不能用 detail.lastEventAt——那是
 * selectJob 时的一次性快照，「疯狂刷日志但无状态事件」时两个值都是旧的 ⇒ 误报卡住。
 * 列表端点每条记录都带最新 lastEventAt，所以这个轮询是那个徽标唯一的正确来源。
 */
export function useJobs(): { jobs: Job[]; loaded: boolean; error: boolean } {
  const q = useQuery({
    queryKey: ['jobs'],
    queryFn: fetchJobs,
    refetchInterval: 3000,
    // 🔴 **后台也要轮询**（visual-qa B6）：默认 `false` 时，页面一被切到后台
    // react-query 就**停止轮询**（它把"窗口不可见"当成"用户不在看，省点电"）。
    // 而本页恰好有一条只在后台才发生的事情：**完成通知**（`useNotify` 只在
    // `document.hidden` 时发通知，而它靠这个轮询发现"某条构建到终态了"）。
    // 少了这一行，通知功能在它唯一起作用的场景下是死的——实测 9 秒内 0 次请求。
    // 本机页面（自用、单个标签页）不值得为省这点电牺牲那个场景。
    refetchIntervalInBackground: true,
    // daemon 短暂不可达时保留上一次的数据，不要把列表清空（清空看起来像"记录没了"）。
    retry: false,
  })
  // 🔴 `loaded` 是**粘性**的："**曾经**成功拉到过一次"，不是"这一次成功"。
  // 理由：一次探测失败时 react-query 仍留着上一次的数据（上面那条注释就是为此），
  // 这时把 `loaded` 打回 false 会让界面从"有列表"退回"读不到"——而屏幕上的列表明明是好的。
  const [everLoaded, setEverLoaded] = useState(false)
  useEffect(() => {
    if (q.isSuccess) setEverLoaded(true)
  }, [q.isSuccess])
  return { jobs: q.data ?? [], loaded: everLoaded, error: q.isError }
}

/**
 * 列表的**相位**：`'loading'`（还没拉到）/ `'unreachable'`（拉过、失败了）/ `'ready'`（可以信这个列表）。
 *
 * 🔴 存在的理由（qa 2026-09-12 界面级验收发现的缺陷，同族）：**"还没加载完"和"确实是空的"
 * 在界面上长得一模一样**——`jobs` 在首次查询返回前就是 `[]`。拿 `jobs.length === 0` 当判据，
 * 会在真实有几百条记录的机器上让侧栏/总览说出「还没有工作目录 / 还没有构建记录」，
 * 而且 **daemon 拉不到时这句话会一直挂着、还附一条错的指路**（"去跑一次 forge"）。
 * ⇒ 判据必须是"我们成功拉到过列表吗"，不是"列表里有没有东西"。
 */
export type JobsPhase = 'loading' | 'unreachable' | 'ready'

export function jobsPhase(s: { loaded: boolean; error: boolean }): JobsPhase {
  if (s.loaded) return 'ready'
  return s.error ? 'unreachable' : 'loading'
}

/** 未就绪时**侧栏与总览共用**的两句话（各写一份迟早漂移，测试也钉这两句）。 */
export const LIST_LOADING_TEXT = '正在读取构建记录…'
export const LIST_UNREACHABLE_TEXT = '读不到构建记录'

/** 单条详情：选中时拉一次。 */
export function useJobDetail(id: string | null): JobDetail | null {
  const q = useQuery({
    queryKey: ['job', id],
    queryFn: () => fetchJobDetail(id as string),
    enabled: id != null,
    retry: false,
    refetchOnWindowFocus: false,
  })
  return q.data ?? null
}

/** daemon 的身份信息（`/api/health`）。 */
export interface Health {
  /** CLI 版本，`v` 开头；拿不到时 null。 */
  version: string | null
  /**
   * daemon 所在机器的主机名；**拿不到时 null**。
   * 🔴 不要给这里兜底任何常量：顶栏显示「本机 <主机名>」，兜底会把"未知"说成
   * 一个具体的名字，而那个错不会报任何东西（CLAUDE.md §117 同族）。
   */
  hostname: string | null
}

/**
 * 顶部黑条/页头要的 daemon 身份（版本 + 主机名）。daemon 未就绪时保留 null 占位，
 * 不影响页面主体。
 *
 * 只拉一次、不轮询：版本与主机名在一次 daemon 生命周期内不变（换 daemon = 换端口/换页面）。
 */
export function useHealth(): Health {
  const [health, setHealth] = useState<Health>({ version: null, hostname: null })
  useEffect(() => {
    let alive = true
    fetchHealth()
      .then((h) => {
        if (alive) setHealth({ version: h.version ?? null, hostname: h.hostname ?? null })
      })
      .catch(() => {})
    return () => {
      alive = false
    }
  }, [])
  return health
}

/** 供「按目录发起构建 / 重跑」后立刻刷新列表用。 */
export function useRefreshJobs(): () => void {
  const qc = useQueryClient()
  return () => {
    void qc.invalidateQueries({ queryKey: ['jobs'] })
  }
}
