// manager/web/src/lib/query-state.ts
//
// 【为什么单独抽出来】`docs/design/31` 批次 0.5 的两条既有缺陷（①②）本质是**同一件事**：
// 页面只判断了「有没有数据」，没判断「请求是不是失败了」——
// - `/jobs/:id`：`isLoading || !snapshot` ⇒ 404 之后 `isLoading=false, snapshot=undefined`
//   ⇒ **永久停在「加载中…」**（"id 打错"和"正在加载"完全同形，§㉟）；
// - `/jobs`、`/runners`：`!isLoading && items.length === 0` ⇒ 500 之后渲染成
//   **「没有匹配的构建」**（把请求失败说成"你的筛选没命中"，§㉞ 的"说了但说错了"）。
//
// 两个判定都是**纯函数**，所以放在 `lib/` 里用 vitest 直接钉住——`web/` 目前没有 jsdom /
// Testing Library（`manager/vitest.config.ts` 的 include 只收 `web/src/lib/**`），组件级断言
// 留给 e2e。**判据的关键不是"出现了某个文案"，而是"该出现哪个"**：只断言"出现了加载失败"
// 的话，一个"永远显示加载失败"的实现也能过（§㊸）。

/** 列表页的四态。`error` 必须**优先于** `empty`——这正是缺陷 ② 的根因。 */
export type ListState = 'loading' | 'error' | 'empty' | 'ready'

/**
 * 列表页状态判定。
 *
 * 顺序是有意的，且被单测钉死：`loading` → `error` → `empty` → `ready`。
 * 🔴 **`error` 排在 `empty` 前面**是这一版的全部意义：请求失败时 `itemCount` 也是 0，
 * 先判空就会把 500 说成"没有匹配的构建"。
 */
export function classifyListState(args: {
  isLoading: boolean
  /** `useQuery` 的 `error`（任意类型，非 null/undefined 即视为失败）。 */
  error: unknown
  /** 已经拿到的那一页的条数；没有数据时传 0。 */
  itemCount: number
}): ListState {
  if (args.isLoading) return 'loading'
  if (args.error !== null && args.error !== undefined) return 'error'
  if (args.itemCount === 0) return 'empty'
  return 'ready'
}

/** 单实体页（`/jobs/:id`）的四态。`not-found` 与 `error` **必须分开**。 */
export type JobDetailState = 'loading' | 'not-found' | 'error' | 'ready'

/**
 * 单实体状态判定。
 *
 * - `errorStatus === 404` ⇒ `not-found`：这个 id 不存在（旧链接 / 输错）。
 * - 其它 error ⇒ `error`：服务端/网络问题，**可以重试**。
 * - ⚠️ **`error` 优先于 `hasSnapshot`**：后台刷新失败时 `error` 与 `data` 会同时存在，
 *   这时**不能**拿陈旧快照渲染成 ready（与 [`classifyListState`] 的"不拿陈旧列表冒充成功"
 *   同源；两条断言钉在单测里）。
 * - 既不加载、也没错、也没数据 ⇒ `error` 而不是 `loading`：这种组合理论上不该出现
 *   （`enabled: false` 是唯一来源），而**把它显示成"加载中…"正是原缺陷**——宁可响亮地报错，
 *   也不要把"什么都没有"伪装成"马上就有"。
 *
 * `errorStatus` 由调用方从 `ApiError` 里取（本文件不 import `@/lib/api`，保持纯函数、可单测）。
 */
export function classifyJobDetailState(args: {
  isLoading: boolean
  error: unknown
  errorStatus: number | null
  hasSnapshot: boolean
}): JobDetailState {
  if (args.isLoading) return 'loading'
  if (args.error !== null && args.error !== undefined) {
    return args.errorStatus === 404 ? 'not-found' : 'error'
  }
  if (args.hasSnapshot) return 'ready'
  return 'error'
}

/**
 * 「方案 A」实体详情页（`/runners/:id`、`/projects/:id`、`/relays/:id`，`docs/design/31`
 * 批次 2）的五态：`loading` / `error` / `not-found` / `retired` / `ready`。
 *
 * 跟 [`classifyJobDetailState`] 的关键区别：这三个实体**没有单实体 GET**（批次 2 明确选了
 * 方案 A，零后端改动），"找不找得到"不是服务端给的 404，是调用方自己从已经拿到的**列表**
 * 里 `find` 出这一条——所以这个函数不吃 `errorStatus`，直接吃"find 的结果"（`entity`）。
 *
 * `retired` 目前**只对 runner 成立**：`GET /api/runners?includeRetired=true`
 * （`lib/api.ts` 的 `runnersIncludingRetired`）显式返回已退役行，`apiRunnerItem.retiredAt`
 * 非 null 即软退役（`docs/design/30` §36-37：行保留、`state='disabled'`、不提供启用/改名/
 * 移除操作）——调用方传 `entity.retiredAt`。`retiredAt` 是**必填字段**（不是 `?:`）：这不是
 * 随手加的约束——project/relay 传的 `entity` 结构上跟 `{ retiredAt?: ... }` 没有任何共同
 * 字段时，TypeScript 的弱类型检测（"no properties in common"）会直接拒绝编译，倒逼调用方
 * 显式想清楚"这个实体有没有退役概念"，而不是含糊地漏传。project/relay 的调用方**永远传
 * `retiredAt: null`**，理由分别是：
 * - **project 的"归档"是可逆状态，且默认就在列表里**（`GET /api/projects` 从不过滤
 *   `state`）——它不属于"藏在扩展视图里才看得到"的 `retired`，永远落 `ready`，页面自己按
 *   `state === 'archived'` 渲染徽标即可，不需要一个专门的顶层状态。
 * - **relay 的"移除"结构上看不到**：`GET /api/relays`（`manager/src/routes/api-relays.ts`
 *   的 `app.get('/')`）无条件 `filter((r) => r.removedAt === null)`，**没有**
 *   `includeRemoved` 这类参数——已移除的 relay 在这个函数眼里等价于"不存在"，只会落进
 *   `not-found`，调用方的文案必须承认这个歧义（不能像 runner 那样自信地区分"不存在"和
 *   "曾经存在、已被移除"，只能说"这个地址不对，或者对应的 relay 已被移除"）。
 *
 * 顺序跟 [`classifyListState`]/[`classifyJobDetailState`] 同一套纪律：`error` 必须优先于
 * `not-found`/`retired`——后台刷新失败时 `error` 与"上一次成功拿到的列表"可能同时存在，
 * 这时不能拿陈旧列表冒充成功去判定"找到了/没找到"。
 */
export type EntityDetailState = 'loading' | 'error' | 'not-found' | 'retired' | 'ready'

export function classifyEntityDetailState(args: {
  isLoading: boolean
  error: unknown
  /**
   * 从当前列表查询结果里按 id `find` 出来的那一条；没找到传 `undefined`。
   * `retiredAt` 必填——没有退役概念的实体（project/relay）传 `retiredAt: null`，
   * 不要省略这个字段（见本函数上方注释：省略会撞上 TS 的弱类型检测，这是故意的）。
   */
  entity: { retiredAt: number | null } | undefined
}): EntityDetailState {
  if (args.isLoading) return 'loading'
  if (args.error !== null && args.error !== undefined) return 'error'
  if (args.entity === undefined) return 'not-found'
  // 类型上 retiredAt 是必填的 `number | null`，但这里仍然按运行时值判断（不是真值判断，
  // 见下方 `!== undefined` 那半）——`unknown` 的 `error`/真实 API 响应都可能在类型系统够
  // 不到的地方漂移，双保险成本几乎为零。
  if (args.entity.retiredAt !== null && args.entity.retiredAt !== undefined) return 'retired'
  return 'ready'
}
