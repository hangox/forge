/**
 * W · ws 详情页的**数据构建**（纯函数，不碰 React、不碰 DOM）。
 *
 * # 为什么单独一个模块
 * 这份推导里有真判断（取哪个目录、最近一条是谁、无记录时退化成什么、三个按钮各自交什么出去），
 * 放进纯函数就能用假数据直接断言，不必起组件或 daemon（14 号 §4.4）；
 * `useMobileModel.ts` 那边只剩"把 `displayJobs` 交进来"一句。
 *
 * # 口径全部来自设计稿原型的 `ws` 推导（`docs/client/design-src/Client-Web-移动端.dc.html:362-363`）
 * ```
 * wsMeta   → 本页的 folder（生产里就是 `?ws=<folder>` 选中的那个目录名）
 * wsJobs   → jobs.filter(x => x.folder === wsMeta.folder)   ← 顺序保持全局的"新的在前"
 * wsLast   → wsJobs[0]
 * wsLv     → this.visual(wsLast)；无记录时 { dot:'var(--border)', dotAnim:'none' }
 * rate/avg → wsMeta.ok/wsMeta.total、wsMeta.avg ⇒ 生产里是 workspaceStats(wsJobs)
 * cwd      → CWD[folder] || ''
 * rerun    → wsLast ? launch(folder, wsLast.cmd) : toast('没有可重跑的记录')
 * ```
 *
 * # ⚠️ 三处**有意**与原型不同（原型做不到，不是我改的）
 * ① 状态点是 **class 形态**（理由完整写在 `contracts.ts` 的 `WsJobRow.dotClass` 那段）；
 * ② `newBuild` 交出去的是**整条 job**（`last`）而不是原型的 `termCwd: folder`——原型只有目录名，
 *    而生产的终端弹层要完整 cwd（`fetchPresets(term.cwd)`、命令历史按 `j.cwd === term.cwd` 匹配）
 *    **以及上次的命令**（设计稿 `termCmd: wsLast ? wsLast.cmd : …`）⇒ 一个字符串装不下，见 `WsCallbacks`；
 * ③ `time` 用 `fmtDayTime`，取值形如「14:02 / 昨天 / 9/9」——
 *    **这与原型的 `j.time` 是同一个形态**（原型 fixture 里就是 `time:'14:02'`、`time:'昨天'`）。
 */
import { fmtDayTime } from '@/lib/format'
import { folderKey } from '@/lib/side-sort'
import { jobVisual, statusVisual, workspaceStats } from '@/lib/status'
import type { Job } from '@/lib/types'

import { cmdShort, durOf, statLine } from './HomeLists'
import type { WsJobRow, WsPageMProps } from './contracts'

/**
 * 「这个 job 的时间戳」——与移动端列表行**同一取法**（`useMobileModel.ts:628`），
 * 两个字段的**先后顺序不能反**（`lib/status.ts:31` 是反的，那是另一处口径）。
 */
function atOf(j: Job): number | null {
  return j.lastEventAt ?? j.lastEventAtMs ?? null
}

/**
 * 该目录的**最近一条** job（`null` = 一条记录都没有）。
 *
 * 抽出来是因为它有两个消费者，而两者**必须同一个答案**：ws 页的顶部（点 / `cwd` /
 * 「重跑上次」交出去的那条）与外层的**顶栏标题**（`${project} · ${folder}`，设计稿 `:389`）。
 * 各写一份会出现"标题说项目 A、页里的记录却属于项目 B"，而且两边各自看都正常。
 *
 * ⚠️ `all` 必须已按 `startedAt` 倒序（`displayJobs` 的约定）——`find` 取到的才是最近一条。
 */
export function latestJobOf(all: readonly Job[], folder: string): Job | null {
  return all.find((j) => folderKey(j) === folder) ?? null
}

/** 外壳要接的三个动作。**判断留在这里、副作用留在外壳**（弹层 / toast / 导航都在外壳）。 */
export interface WsCallbacks {
  /**
   * 「↻ 重跑上次」：`last` = 该目录最近一条；`null` = 一条记录都没有。
   * 设计稿的空守卫是 `toast('没有可重跑的记录')`，**归外壳**（契约 `contracts.ts` 写死了这条分工）。
   */
  onRerun: (last: Job | null) => void
  /**
   * 「▶ 新构建」：交出该目录**最近那条 job**（`null` = 一条记录都没有），外壳据此开终端弹层。
   *
   * 🔴 为什么交整条 job 而不是一个 cwd 字符串：契约要的是"预填 cwd **+ 上次命令**"
   * （设计稿 `:363` 的 `termCmd: wsLast ? wsLast.cmd : s.termCmd`），而 cwd 装不下命令。
   * 交整条 job 还让外壳能直接复用既有的 `openTermFor(j)`——job 页「在终端重跑」用的就是它
   * （`useMobileModel.ts:825`，它自己处理 `null`：回退到 `cwds[0]`）⇒ §67 同一条形态。
   */
  onNewBuild: (last: Job | null) => void
  /** 点某条记录 → 进 job 详情页。 */
  onPickJob: (id: string) => void
  /**
   * 页头的「⋯」：打开底部菜单（「隐藏此目录」/「复制路径」）。
   * **外壳自己知道 `cwd`**（它与本页 `cwd` 同一个来源），所以这里不需要交任何东西出去。
   */
  onOpenMenu: () => void
}

/**
 * 把「全部 job + 选中的目录」压成 `WsPageMProps`。
 *
 * `all` 传 `displayJobs`（已按 `startedAt` 倒序）。**这里不再重排**——
 * 列表行与详情页看到的必须是同一批、同一序（§67）。
 *
 * 🔴 目录名一律走 `folderKey`，**不要**用 `HomeLists.tsx` 里那个同名局部函数：
 * 列表行的桶键来自 `orderedWorkspaces(displayJobs, folderKey)`（`useMobileModel.ts:612`），
 * 两者在 **cwd 为空** 时结论不同（`lib/side-sort.ts:86` 给 `''`、`HomeLists.tsx:57` 给 `'—'`）
 * ⇒ 用错那个会出现**"列表里明明有这个目录、点进去却是空的"**，而两边各自看都完全正常。
 */
export function buildWsPageProps(
  all: readonly Job[],
  folder: string,
  nowMs: number,
  cb: WsCallbacks,
): WsPageMProps {
  const jobs = all.filter((j) => folderKey(j) === folder)
  const last = jobs[0] ?? null // 与 latestJobOf(all, folder) 同一结论（jobs 保持传入序）
  const top = last ? jobVisual(last, nowMs) : null
  const { rate, avg } = statLine(workspaceStats(jobs))

  return {
    folder,
    // 同一目录可能有多个 worktree（cwd 不同）；取最近一条的，与列表行同源。
    cwd: last?.cwd ?? '',
    rate,
    avg,
    // 无记录：对齐到 statusVisual('unknown')（非 pending）档，不再手写 class。
    dotClass: top ? top.dotClass : statusVisual('unknown').dotClass,
    dotStatus: top ? top.status : 'unknown',
    jobs: jobs.map((j): WsJobRow => {
      const v = jobVisual(j, nowMs)
      return {
        id: j.id,
        cmdShort: cmdShort(j),
        stateLabel: v.label,
        time: fmtDayTime(atOf(j), nowMs),
        dur: durOf(j, nowMs),
        dotClass: v.dotClass,
        dotStatus: v.status,
      }
    }),
    onRerun: () => cb.onRerun(last),
    onNewBuild: () => cb.onNewBuild(last),
    onPickJob: cb.onPickJob,
    onOpenMenu: cb.onOpenMenu,
  }
}
