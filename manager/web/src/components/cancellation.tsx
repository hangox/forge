// manager/web/src/components/cancellation.tsx —— 「这次构建是谁取消的」
//
// 【这块要回答的问题只有一个】job 变成 canceled 之后，用户要知道**是谁、从哪个入口**取消的：
// 自己用命令行取消的？同事在管理页点的？还是被一次新构建顶掉的？在 2026-09-04 之前页面只有
// 一个 `canceled`，四种情况长得一模一样——而"被同事顶掉"和"自己取消错了"要做的下一步完全不同。
//
// 【为什么单独抽一个组件而不是在两个页面各写一段】`canceledByKind` 是协议里的闭合枚举，
// 但**措辞**是产品决定。详情页（整句 + 身份 + 跳转链接）和列表页（一格放不下的短标签）是
// 同一个事实的两种密度，如果两边各抄一份 kind→文案 的映射，加一个 kind 就会漏改一处——
// 而漏改那处不会报错，只会把新 kind 显示成空白（§㉟：和"这个 kind 没有来源"同形）。
// ⇒ 文案映射只在这里出现一次，两个页面都从这里取。
//
// 🔴 **绝不把 `canceledByKind` 原样打给用户**。它是入口枚举，不是人话。
// 🔴 **`admin-session` 一侧不显示 `canceledBy` 的值**：该值当前恒为常量 `'page'`
//   （`manager/src/middleware/session-auth.ts` 的 `SessionIdentity.kind` 类型写死 `'page'`，
//   而 bootstrap key 登录时 `name = null` ⇒ `name ?? kind` 必为 `'page'`）。它**不是身份**，
//   显示出来等于用一个小写单词冒充"谁"——"说了但说错了"比"没说"更害人（§㉞）。
//   这一维有区分度的只有 kind 本身，所以这里只呈现 kind。
// 🔴 **两个字段都为 null 的 canceled 必须显式说"未记录"**，不能什么都不显示：
//   "界面上没有取消来源"会被读成"没人取消过它"，而真实情况是"这条记录早于该字段上线"。
//   生产库 2026-09-04 实测有 16 行属于这一类。

import { Link } from 'react-router-dom'
import { useLocale } from '@/lib/i18n'
import { useQuery } from '@tanstack/react-query'
import { z } from 'zod'
import { jobSummary } from '@schema'
import { api } from '@/lib/api'

/**
 * 从契约推导，不在前端再抄一份枚举。
 * ⚠️ 用 `jobSummary` 而不是 `buildSnapshot`：两个 schema 里这两列的形状相同，而 JobSummary 是
 * 列表页唯一拿得到的那个。哪天两边形状分叉，这里会编译报错——正是我们要的响声。
 */
export type CanceledByKind = NonNullable<z.infer<typeof jobSummary>['canceledByKind']>

/** 取消事实：两个可空字段总是成对出现，所以打包成一个入参，不给调用方漏传一个的机会。 */
export interface CancellationFacts {
  canceledByKind: CanceledByKind | null | undefined
  canceledBy: string | null | undefined
}

/** 入口 → 人话。**这张表是全站唯一的一份**，详情页与列表页都从这里取词。 */
const PHRASE: Record<CanceledByKind, string> = {
  'project-token': '命令行取消',
  'admin-session': '管理页取消',
  replace: '被新构建替换',
}

/** 详情页用的整句。 */
const SENTENCE: Record<CanceledByKind, string> = {
  'project-token': '由命令行取消',
  'admin-session': '由管理页取消',
  replace: '被新的构建替换',
}
const SENTENCE_EN: Record<CanceledByKind, string> = { 'project-token': 'Canceled from the CLI', 'admin-session': 'Canceled from the management page', replace: 'Replaced by a newer build' }

/** 每个 kind 各自"该带什么"——`replace` 带的是新 job id，`project-token` 带的是 token id。 */
const IDENTITY_MEANING: Record<CanceledByKind, string> = {
  'project-token': 'project token',
  'admin-session': '管理页会话',
  replace: '替换它的那个新构建',
}

/** kind 为 null/undefined ⇒ 该字段上线前取消的，无从追溯。 */
const UNRECORDED = '取消发起方未记录'

/** `tok_yS-OapxK_8-i` → `tok_yS-OapxK…`；已经很短的 job id 原样返回（要能点开跳转）。 */
function shortenId(id: string): string {
  return id.length <= 16 ? id : `${id.slice(0, 14)}…`
}

export interface CancellationProps extends CancellationFacts {
  /**
   * job 的当前状态。`canceledByKind` 在"已请求取消、runner 还没停"时就已落库，
   * 所以 kind 非空而状态还不是 canceled 是真实存在的中间态——必须说成"已请求取消"，
   * 说成"由命令行取消"会让用户以为自己的构建已经没了（它还在跑）。
   */
  jobStatus: string
  /** 该 job 所属项目名，用来把 token id 反查成 token 名（详情页可选，列表页不传）。 */
  projectName?: string | null
}

/**
 * 详情页：一行完整说明。`replace` 那条带指向新构建的链接——这一条对用户最有用，
 * 他能直接跳过去看"是谁把我的构建顶掉了、那个新的怎么样了"。
 */
export function CancellationNote(props: CancellationProps) {
  const { locale } = useLocale()
  const { canceledByKind: kind, canceledBy: by, jobStatus, projectName } = props
  const pending = jobStatus !== 'canceled'

  // 只有 project-token 这一种需要把 id 反查成名字（replace 的 id 是 job、admin-session 没有可用
  // 身份）。`enabled` 把这次请求挡住，不给不相关的 job 白打一次 /api/projects。
  const projectsQuery = useQuery({
    queryKey: ['projects'],
    queryFn: api.projects,
    enabled: kind === 'project-token' && Boolean(by),
    staleTime: 60_000,
  })
  const token =
    kind === 'project-token' && by && projectName
      ? projectsQuery.data?.items.find((p) => p.name === projectName)?.tokens.find((t) => t.id === by)
      : undefined

  if (kind == null) {
    // 🔴 自守一道：两个字段都为空、而 job 又**不是** canceled ——那就是"这次构建根本没被取消过"
    // （succeeded/failed/expired 全都是这个形状）。此时渲染"取消发起方未记录"会凭空造出一件
    // 没发生的事：用户会以为"有人取消了它，只是没记下来"，而真实情况是它跑完了。
    // ⇒ 只有"状态已是 canceled 却查不到来源"才配说"未记录"。这一条不交给调用方判断，
    //   因为调用方漏判时的现象是"页面多了一行可疑的话"，不会有人回来查组件。
    if (jobStatus !== 'canceled') return null
    return (
      <p className="mt-1 text-xs text-zinc-400" title={locale === 'en-US' ? 'The cancellation source field was added in 2026-09; earlier builds cannot identify who initiated cancellation.' : '「取消发起方」这个记录是 2026-09 才加的；在那之前取消的构建查不到是谁发起的。这里显示「未记录」不代表没人取消过它。'}>
        {UNRECORDED}（该字段上线前的历史构建，无法追溯是谁取消——不代表没人取消过）
      </p>
    )
  }

  return (
    <p className="mt-1 text-xs text-zinc-500">
      {pending ? (locale === 'en-US' ? 'Cancellation requested; waiting for runner to stop · ' : '已请求取消，等待 runner 停止 · ') : ''}
      {locale === 'en-US' ? SENTENCE_EN[kind] : SENTENCE[kind]}
      {/* project-token：反查到名字就显示名字（多数 project token 的 name 就是项目名，
          但一个项目可以签多个 token，名字是唯一能区分它们的东西）；查不到就老实显示 id 前缀。 */}
      {kind === 'project-token' && by && (
        <>
          {' '}
          <span
            className="font-mono"
            title={`发起取消的 project token id：${by}${token?.revokedAt ? '（该 token 已吊销）' : ''}`}
          >
            {token?.name ? `「${token.name}」${shortenId(by)}` : shortenId(by)}
          </span>
          {token?.revokedAt && <span className="ml-1 text-red-600">{locale === 'en-US' ? 'Revoked' : '已吊销'}</span>}
        </>
      )}
      {/* replace：canceledBy 存的是新 job id（协议注释明写这是有意的不对称），做成链接。 */}
      {kind === 'replace' && by && (
        <>
          {' '}→{' '}
          <Link
            to={`/jobs/${by}`}
            className="font-mono text-zinc-700 underline decoration-zinc-300 underline-offset-2 hover:text-zinc-950"
            title={`查看替换它的那个新构建 ${by}`}
            onClick={(e) => e.stopPropagation()}
          >
            {by}
          </Link>
        </>
      )}
      {/* admin-session：刻意**不**把 canceledBy 当身份渲染。它的值恒为 'page'，见文件头。
          只在这一种 kind 下出现，所以整块条件渲染，而不是留一个空 span（空 span 对读 DOM 的
          人和对 screen reader 都是噪声）。 */}
      {kind === 'admin-session' && (
        <span
          className="text-zinc-400"
          title={`管理页会话身份当前只有「${by ?? '未知'}」这一个值（bootstrap key 登录不带名字），无法区分到具体的人。有区分度的只有入口这一维。`}
        >
          {' · 无法区分到具体的人'}
        </span>
      )}
    </p>
  )
}

/**
 * 列表页：状态那一格里的一行小字。不占整列——表已经很挤（见 jobs.tsx 的 min-w 注释），
 * 而这条信息只对 canceled 行有意义，单开一列会让其余行都是空白，那看起来像列坏了。
 *
 * 🔴 判定**只看 status，不看"两个字段是否都为空"**：状态是 canceled 而来源为空，必须在这里
 * 就说"未记录"。第一版写的是 `if (kind == null && by == null) return null`（理由很正当：
 * "没数据就别占地方"），结果是**历史 canceled 行在列表上什么都不显示，而同一件事在详情页
 * 显示"取消发起方未记录"**——正是 §㉞ 要防的：同一个事实在两条路径上给不同答案，而列表是
 * 用户第一眼看到 `canceled` 的地方，他会读成"没人取消过它"。
 * 这条不是读代码读出来的，是本地真实渲染验证把那一行渲染成空抓出来的。
 */
export function CancellationInline({ canceledByKind: kind, canceledBy: by, jobStatus }: CancellationFacts & { jobStatus: string }) {
  const { locale } = useLocale()
  if (kind == null) {
    if (jobStatus !== 'canceled') return null
    return (
    <span className="mt-0.5 block text-[10px] text-zinc-400" title={locale === 'en-US' ? 'Builds canceled before this field was introduced have no recorded source; this does not mean no one canceled them.' : '该字段上线前取消的构建，查不到是谁；不代表没人取消过。'}>
        {UNRECORDED}
      </span>
    )
  }
  const pending = jobStatus !== 'canceled'
  return (
    <span className="mt-0.5 block text-[10px] text-zinc-400" title={`${IDENTITY_MEANING[kind]}${kind === 'admin-session' ? '（当前无法区分到具体的人）' : by ? `：${by}` : ''}${pending ? ' · 已请求，等待 runner 停止' : ''}`}>
      {pending ? '已请求' : ''}
      {PHRASE[kind]}
      {kind === 'replace' && by && ' '}
      {kind === 'replace' && by && (
        <Link
          to={`/jobs/${by}`}
          className="ml-1 font-mono text-zinc-500 underline decoration-zinc-300 underline-offset-2 hover:text-zinc-950"
          title={`查看替换它的那个新构建 ${by}`}
          onClick={(e) => e.stopPropagation()}
        >
          {shortenId(by)}
        </Link>
      )}
    </span>
  )
}
