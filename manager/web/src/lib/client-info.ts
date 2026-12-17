// manager/web/src/lib/client-info.ts
//
// 【先讲意图】job 详情页「客户端信息」区块的**纯函数层**：把 BuildSnapshot 里那组
// "提交方那台机器是什么环境"的字段，翻译成一组**与语言无关的展示单元**；组件只负责把单元
// 映射成中英文文案（`Localized`）与颜色，逻辑全在这里 ⇒ 可以单测。
//
// 【为什么必须抽出来，而不是写在 .tsx 里】`manager/vitest.config.ts` 的 include 是
// `web/src/lib/**/*.test.ts`，它的注释明写：`.tsx` 组件测试需要 jsdom + Testing Library
// 这类**本仓库 web/ 完全没有**的新基建，不在这条 include 里顺手引入。
// ⇒ 这次要钉住的三件逻辑（`clientGitDirty` 三态、sha 截断、缺失降级）如果写进 .tsx，
//    就**结构性测不到**——不是"没写测试"，是"写在这层就永远写不了测试"。
//
// 【这一组字段的可信度】全部是**客户端自报、可伪造**，比 `submittedByHostname` 还低一档
// （那个至少是"机器说自己叫什么"，这六个是"客户端程序说自己是啥"）。⇒ 它们是**诊断线索，
// 不是审计证据**，展示层必须把这一点说出来（组件里做了），不能让人读成机器事实。

import { truncateHash } from './format'

/** git 工作区状态。**三态**，不是布尔——见 `resolveGitWorktreeState`。 */
export type GitWorktreeState = 'dirty' | 'clean' | 'unknown'

/**
 * 三态在页面上的**语气**。组件拿它查样式表。
 *
 * 🔴 **为什么要有这一层，而不是让组件直接 `switch (state)`**（2026-09-16 reviewer 复核提出）：
 * 判定层有三态测试，但**渲染层曾经完全没被覆盖**——`manager/vitest.config.ts` 结构性收不到
 * `.tsx`（没有 jsdom 基建）。那个洞的具体形状是：有人把 `unknown` 分支删掉、合并进 `clean`，
 * **测试会全绿**，而页面上"这个目录不是 git 仓库"就被显示成了"代码是干净的"。
 * ⇒ 把"该显示成什么"下沉到这一层（可测），组件只做 `Record<语气, 样式>` 查表——
 * **`Record<WorktreeTone, …>` 要求三个键齐全，漏一个当场编译失败**，不需要靠谁记得。
 */
export type WorktreeTone = 'warning' | 'neutral' | 'muted'

/**
 * 三态在页面上的**文案槽位**。四个取值而不是三个：`unknown` 有两种成因，文案不同——
 *   `unknownNotGittish`   上报了 commit，但没测出脏不脏（该目录不是 git 工程 / git 层不可用）
 *   `unknownNotReported`  连 commit 都没有（旧 client 没带这组字段）
 * 合成一句会丢掉"测了但测不出来"这层信息。
 *
 * 同样靠 `Record<WorktreeCopy, …>` 的键完整性把"漏写一个分支"变成编译错误。
 */
export type WorktreeCopy = 'dirty' | 'clean' | 'unknownNotGittish' | 'unknownNotReported'

/** 三态 → 语气。`switch` 枚举了全部三种且没有 `default` ⇒ **少写一种，返回类型当场编译失败**。 */
export function worktreeTone(state: GitWorktreeState): WorktreeTone {
  switch (state) {
    case 'dirty':
      // 排查"构建结果跟预期不一致"时，"本机有未提交改动"往往就是答案，它值得比其它两行更显眼。
      return 'warning'
    case 'clean':
      return 'neutral'
    case 'unknown':
      // **不能是 'neutral'**——那是 `clean` 的语气，两者会被看成一回事。
      return 'muted'
  }
}

/** 三态（+ 有没有 commit）→ 文案槽位。 */
export function worktreeCopy(state: GitWorktreeState, hasCommit: boolean): WorktreeCopy {
  switch (state) {
    case 'dirty':
      return 'dirty'
    case 'clean':
      return 'clean'
    case 'unknown':
      return hasCommit ? 'unknownNotGittish' : 'unknownNotReported'
  }
}

/** 这次提交**声明的**传输模式。 */
export type DeclaredTransport = 'iroh' | 'http'

/**
 * `clientGitDirty` → 三态。
 *
 * 🔴 **绝不能写成 `v ?? false`、也不能写成 `v === true ? 'dirty' : 'clean'`**：
 *
 *   | 输入        | 输出        | 含义                                    |
 *   |---|---|---|
 *   | `true`      | `'dirty'`   | 客户端自报**用户自己的代码**有未提交改动    |
 *   | `false`     | `'clean'`   | **测过**，用户自己的代码没有未提交改动      |
 *   | `null`      | `'unknown'` | **没测出来**（不是 git 工程 / git 层不可用）|
 *   | `undefined` | `'unknown'` | 旧 manager 的响应里没这个键（滚动发布窗口）|
 *
 * 🔴 **`false` / `true` 的判据不是"`git status` 字面为空"**（2026-09-16 team-lead 裁决的方案 B，
 * 口径在 client 侧）。forge 首次运行时自己往工程里写下 `.forge/.gitignore` 与
 * `.forge/config.toml` 两个接入文件，而它们在 git 里**确实是未提交的**——用户一个字节都没碰。
 * ⇒ 判脏时把这两个路径排除在外（`crates/forge-client/src/gitlocal/status.rs::has_uncommitted_changes`
 * 调 `crate::config::project::is_forge_access_path`），**所以 `clean` 的准确含义是
 * "用户自己的代码没有未提交改动"**。
 *
 * ⚠️ 两个容易想当然的边界（`config/project.rs` 的
 * `is_forge_access_path_matches_exactly_two_paths_not_a_shape` 钉着）：
 *   - 排除的是**那两个具体路径**，不是"以 `.forge/` 开头"、更不是"以点开头的都算"——
 *     用户的 `.env` / `.editorconfig` / `.github/workflows/ci.yml` 都会正常判脏；
 *   - 所以展示文案必须写成"除 forge 自身的接入文件外，无未提交改动"，
 *     写成"无未提交改动"**字面上不成立**（那个文件确实未提交）。
 *     文案在 `components/client-info-section.tsx` 的 `WORKTREE_TEXT.clean`，与这里配套。
 *
 * 把 null 与 false 合并，会在页面上把"这个目录根本不是 git 仓库"显示成"代码是干净的"——
 * 那不是少显示一条信息，是**给出一个错误的结论**（§㉞：最危险的一类缺陷不是什么都不说，
 * 是说了但说错了）。权威定义见 `manager/schema/entities.ts` 的 `clientGitDirty` 注释与
 * `manager/drizzle/0032_client_env_diagnostics.sql` 文件头。
 *
 * ⚠️ **manager 侧已经有一道同构守卫**（`manager/src/lib/__tests__/build-snapshot-completeness.test.ts`
 * 里那条"MUT: ?? false 反证"），盯的是**组装层**不许归一。这里盯的是**展示层**不许再归一
 * 一次——两处各有各的 `??` 可写，两道防线覆盖的是同一个错误在两个不同位置的复发。
 *
 * 🔴 **还有第三处，而且它的守卫在别人手里——这是一个跨文件的单向依赖，写在这里防止它被静默切断：**
 * 写入侧是 `manager/src/routes/builds.ts:250` 的 `body.clientGitDirty ?? null`
 * （**必须是 `??` 不能是 `||`**：`||` 会把 `false` 吞成 `null`，"干净"与"没测出来"在库里就再也
 * 分不开了）。它的守卫是 `manager/src/__tests__/http-main-path.test.ts` 里那条
 * "客户端环境诊断六列"。
 *
 * ⇒ **本函数的前提是"库里存下来的是原始三态"**。一旦那一行被改成 `||`：
 *   - **下游不会因为类型错误或渲染错误而响**——本函数照样忠实地把 `null` 映射成 `'unknown'`，
 *     页面照样渲染，只是每一格里"干净"变成了"未测出来"（或反过来）。**是显示错，不是崩溃。**
 *   - **这条链上唯一的响声来自写入侧那条测试**，展示层自己没有防线。
 *
 * 🔴 **那条守卫【只有一条测试宽】**——实测 mutation（`??` → `||`）：`1 failed | 55 passed`，
 *   红集**只有它一条**，没有第二条补位。⇒ 删掉它、或把它放宽，这条依赖就**静默断掉**。
 *   ⚠️ 而**改那条测试的人不会路过本文件**：本段只能保护"编辑 `routes/builds.ts` 的人"这一个
 *   方向，反方向没有任何覆盖——这正是"一条测试宽"这类风险的典型形状（防线成立，但没有冗余），
 *   也是它只能靠"写在读者会经过的地方"来缓解的原因。
 *   ⇒ **谁要删或放宽 `http-main-path.test.ts` 里「客户端环境诊断六列」那条，先回来读这段。**
 */
export function resolveGitWorktreeState(value: boolean | null | undefined): GitWorktreeState {
  if (value === true) return 'dirty'
  if (value === false) return 'clean'
  return 'unknown'
}

/**
 * 空字符串按"没上报"处理，不按"上报了一个空值"。
 *
 * 协议里这六列都是 `z.string().min(1)` ⇒ 正常路径上不会出现 `''`。但这个界面的数据有
 * 两个来源：真实 manager 响应，以及历史行 / 手工改过的库行。写成 `show(v ?? '')` 会让页面
 * 渲染出一个**空白格子**，而"空白"跟"没上报"在视觉上无法区分（§㉟ 那一族：在错误的地方
 * 找不到，和真的不存在，现象一模一样）⇒ 统一收敛成 null，由展示层明说"未上报"。
 */
function orNull(value: string | null | undefined): string | null {
  if (value === null || value === undefined) return null
  const trimmed = value.trim()
  return trimmed === '' ? null : trimmed
}

/**
 * 展示层需要的全部字段。
 *
 * `clientGitCommit` 在这里**已经截短**（完整 40 位 sha 留在组件里当 `title`）——
 * 截断口径跟 `pages/workspaces.tsx:47` 展示 `syncedCommit` 完全一致（`truncateHash(c, 7, 0)`
 * ⇒ `abc1234…`），不另发明第二种短 sha 写法。**截短只发生在展示层**：manager 侧原样透传
 * 完整 sha（排障时可能要拿完整值去对 commit），这条由后端那条完整性测试钉着。
 */
export interface ClientEnvSummary {
  clientVersion: string | null
  clientPlatform: string | null
  clientOsVersion: string | null
  /** 短 sha（前 7 位 + `…`）。`null` = 没上报。 */
  clientGitCommit: string | null
  gitWorktree: GitWorktreeState
  /** 三态的**语气**（组件查 `Record<WorktreeTone, 样式>`）。 */
  worktreeTone: WorktreeTone
  /** 三态的**文案槽位**（组件查 `Record<WorktreeCopy, {zh,en}>`）。 */
  worktreeCopy: WorktreeCopy
  /**
   * "本地代码"那一行要不要**单独**再渲染一个 commit 占位。
   *
   * 🔴 为什么需要这个开关（reviewer 复核提出的 pre-existing minor）：`clientGitCommit` 缺失时，
   * 那一行会同时渲染出 `<NotReported/>`（占位）和 `worktreeCopy === 'unknownNotReported'` 的文案
   * ——**两句一模一样的"未上报"紧挨着**。
   *
   * ⚠️ 但**不能一律不渲染**：`commit` 缺失而 `clientGitDirty` 有值时（协议允许这种组合），
   * worktree 那边会说"干净"/"有未提交改动"，**那个占位是唯一说明"commit 没上报"的地方**，
   * 砍掉就是静默丢一条信息。⇒ 只在**两者真的会重复**时才抑制。
   */
  showCommitPlaceholder: boolean
  clientInvokedVia: string | null
  transport: DeclaredTransport | null
}

/** 只需要这七个键——用窄结构类型而不是整个 `BuildSnapshot`，
 * 测试里可以只造这几个字段，不必拼一个完整的快照。 */
export interface ClientEnvSource {
  clientVersion?: string | null
  clientPlatform?: string | null
  clientOsVersion?: string | null
  clientGitCommit?: string | null
  clientGitDirty?: boolean | null
  clientInvokedVia?: string | null
  transport?: DeclaredTransport | null
}

/** 把快照里的七个字段收敛成展示单元。缺什么就是 `null`/`'unknown'`，**不编默认值**。 */
export function describeClientEnv(snapshot: ClientEnvSource): ClientEnvSummary {
  const commit = orNull(snapshot.clientGitCommit)
  const worktree = resolveGitWorktreeState(snapshot.clientGitDirty)
  const hasCommit = commit !== null
  const copy = worktreeCopy(worktree, hasCommit)
  return {
    clientVersion: orNull(snapshot.clientVersion),
    clientPlatform: orNull(snapshot.clientPlatform),
    clientOsVersion: orNull(snapshot.clientOsVersion),
    clientGitCommit: commit === null ? null : truncateHash(commit, 7, 0),
    gitWorktree: worktree,
    worktreeTone: worktreeTone(worktree),
    worktreeCopy: copy,
    // 只在**两者都会说"未上报"**时抑制占位——`unknownNotReported` 正是那个文案槽。
    showCommitPlaceholder: commit === null && copy !== 'unknownNotReported',
    clientInvokedVia: orNull(snapshot.clientInvokedVia),
    transport: snapshot.transport ?? null,
  }
}

/**
 * 七个字段一个都没上报 ⇒ 这条 job 早于该功能（迁移 0032，2026-09-16），或调用方不是 CLI。
 *
 * 组件据此只显示**一句**说明，而不是渲染七行"未上报"——七行空话比一句有信息量的话更糟，
 * 而且会让页面看起来像坏了。跟 `allocation-section.tsx` 处理"旧数据未记录"是同一种哲学：
 * 缺失是**正常状态**，明说即可，不猜测、不用别的值冒充。
 */
export function isClientEnvEmpty(s: ClientEnvSummary): boolean {
  return (
    s.clientVersion === null &&
    s.clientPlatform === null &&
    s.clientOsVersion === null &&
    s.clientGitCommit === null &&
    s.gitWorktree === 'unknown' &&
    s.clientInvokedVia === null &&
    s.transport === null
  )
}
