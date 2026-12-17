import { useCallback, useEffect, useState } from 'react'

import { ActiveCard } from './ActiveCard'
import { ActionBarM } from './ActionBarM'
import { ActionSheetM } from './ActionSheetM'
import { CancelSheet } from './CancelSheet'
import { ConfirmSheetM } from './ConfirmSheetM'
import { GuideCardM } from './GuideCardM'
import { HomeLists } from './HomeLists'
import { InstallSheetM } from './InstallSheetM'
import { JobHeadM } from './JobHeadM'
import { LogPaneM } from './LogPaneM'
import { SectionsM } from './SectionsM'
import { StatusCardsM } from './StatusCardsM'
import { TermSheet } from './TermSheet'
import { ToastM } from './ToastM'
import { TopBarM } from './TopBarM'
import { WsPageM } from './WsPage'
import { useMobileModel } from './useMobileModel'
import { useI18n } from '@/i18n-react'
import { DiagDrawer } from '@/components/DiagDrawer'

/**
 * 移动外壳（M0 骨架 + **集成**：把 M1–M10 的组件接到 M11 产出的模型上）。
 *
 * ## 这个文件只做一件事：把 `MobileModel` 摊到三个槽位上
 * 它**不含任何业务判断、不碰任何数据**——所有 props 都来自 `useMobileModel()`，
 * 每个组件只认自己那份。这样"某个字段接错了"能在这一层一眼看出来（而不是散在 11 个文件里）。
 *
 * ## 三个槽位的分工（与 `docs/client/移动端稳定id约定.md` 的「槽位 ≠ 组件」一致）
 * - `#m-top`：M1 顶栏（固定不滚）；
 * - `#m-body`：**唯一的滚动区**。首页放 M2（进行中卡，多条）+ M3（项目/目录/最近）；
 *   进度页放 M4 头部 → M5 状态卡 → M6 日志 → M9 折叠段；
 * - `#m-actions`：M7 底部操作栏（只在进度页出现）。
 * 浮层（M8 终端弹层 / M7 的取消 sheet / M10 toast）挂在槽位**之外**——它们要盖住整屏，
 * 而不是被 `#m-body` 的滚动容器裁掉。`#m-shell` 是 `relative`，`absolute` 的定位祖先就是它。
 *
 * ## 两条刻意的选择
 * ① **`useMobileModel()` 只调一次**，结论往下摊——绝不让各组件自己去拿数据（那会让
 *    "同一个数字在两张卡上不一致"重新变成可能，而这正是 M11 存在的理由）。
 * ② **进度页的四个块按设计稿的阅读顺序排**（头部 → 状态 → 日志 → 折叠段），
 *    不按模块编号排。顺序变了用户就得在屏幕上找，而"找得到"这件事没有断言能替。
 *
 * ⚠️ 桌面外壳那侧（`App.tsx` 的 `DesktopShell`）与这里共用**数据层与判据层**（`hooks/`、`lib/`），
 * 但组件与布局各写各的——两端的架构本来就不同（14 号 §一 那张对照表）。
 */
export function MobileApp() {
  const { t } = useI18n()
  const model = useMobileModel()
  const onJob = model.view === 'job' && model.job != null
  const onWs = model.view === 'ws' && model.ws != null

  /**
   * 「排障」整页（设计稿 §11.1）。
   *
   * 🔴 **它是外壳自己的一层状态，不进 `useMobileModel`**：那个 model 的 `view` 由 URL 驱动
   * （`ws`/`job`/`home` 三者都来自可分享的深链），而排障页是**临时的**——它不该有深链，
   * 也不该在刷新后还停在那里（刷新时恢复成来源页才是"返回回到来源页"的语义）。
   *
   * `jobId` 与来源页分开存：来源页可能在页面开着时被切走（比如终态事件把进度页换成了首页），
   * 而用户此刻并没有在操作排障页。
   */
  const [diagOpen, setDiagOpen] = useState(false)
  const [diagJobId, setDiagJobId] = useState<string | null>(null)
  const openDiag = useCallback(() => {
    setDiagJobId(onJob && model.job ? model.job.head.sel.id : null)
    setDiagOpen(true)
  }, [onJob, model.job])

  /**
   * 切进工作目录页时把滚动区归零 —— 设计稿 `:362` 的 `pick` 里那一句
   * `document.querySelector('[data-scroll="main"]').scrollTop = 0`。
   *
   * 放在这一层而不是写在点击处理里：`#m-body` 是这一层的东西，而且**深链进来也要归零**
   * （直接打开 `?ws=<folder>` 同样该从顶部看起）。挂在 `onWs` 上则两种入口都覆盖，
   * 以后再多一个入口也自动覆盖。
   */
  useEffect(() => {
    // ⚠️ 用**属性赋值**而不是 `scrollTo({ top: 0 })`：两件事——
    // ① 属性赋值是本仓库的既有形态（`LogPaneM.tsx:236` 就是 `box.scrollTop = box.scrollHeight`）；
    // ② jsdom **没有实现 `Element.scrollTo`**（它不是 `null`，是 `undefined`）⇒ `?.` 挡不住，
    //    会抛 TypeError，而这条 effect 一抛就整个视图崩。属性赋值在两边都成立。
    const box = document.getElementById('m-body')
    if (onWs && box) box.scrollTop = 0
  }, [onWs])

  return (
    <div
      id="m-shell"
      className="relative mx-auto flex h-dvh w-full max-w-[480px] flex-col overflow-hidden bg-background text-foreground"
    >
      {/* M1 · 顶栏（固定不滚） */}
      <div id="m-top" className="shrink-0">
        {/* 排障页开着时，顶栏换成本页的标题与返回（**同一个组件、换一组 props**）——
            另写一个顶栏会让"返回键该退哪一层"变成两处判断。 */}
        <TopBarM
          {...model.top}
          title={diagOpen ? t('排障') : model.top.title}
          showBack={diagOpen || model.top.showBack}
          onBack={diagOpen ? () => setDiagOpen(false) : model.top.onBack}
          live={diagOpen ? false : model.top.live}
          onOpenDiag={openDiag}
        />
      </div>

      {/* 唯一的滚动区 */}
      {/*
        🔴 内边距**按分支给**：设计稿的 `<main data-scroll="main">` 是 `padding:0`，14px 在每个分支
        **自己的根上**（首页 `:57`、ws 页 `:119` 都是 `padding:14px`）。首页/进度页的组件不带外
        内边距 ⇒ 由这里补；**ws 页自己带**（`WsPageM` 的根就是 `padding:14`）⇒ 这里必须留空。
        两边都加会变成 28px，而它看起来只是"这张卡有点窄"——代码里看不出来，视觉验收能测出来。
      */}
      <div id="m-body" className={`scroll-thin flex min-h-0 flex-1 flex-col gap-2 overflow-y-auto${onWs && !diagOpen ? '' : ' px-3.5 py-3'}`}>
        {diagOpen ? (
          /* 整页（不是抽屉）：同一份卡片体由 `DiagDrawer` 的 `variant="page"` 渲染，
             没有覆盖层、不锁滚动、不抢 Esc（返回由上面那个顶栏键负责）。 */
          <DiagDrawer
            open
            variant="page"
            jobId={diagJobId}
            hostname={model.hostname}
            version={model.version}
            cwd={model.cwdOfJob(diagJobId)}
            onClose={() => setDiagOpen(false)}
            toast={model.showToast}
          />
        ) : onJob ? (
          <>
            <JobHeadM {...model.job!.head} />
            <StatusCardsM {...model.job!.cards} />
            <LogPaneM {...model.job!.log} />
            <SectionsM sections={model.job!.sections} />
          </>
        ) : onWs ? (
          <WsPageM {...model.ws!} />
        ) : (
          <>
            {/* m4 · 「正在进行」分区标题（visual-qa 复验：首页另两个分区都有标题，只有这里没有）。
                形态照抄 `HomeLists.tsx` 的 `SectionLabel`——**设计稿三处标题是同一套**
                （`font-size:11px;font-weight:600;letter-spacing:.04em;color:var(--muted-foreground)`，
                横向 2px 内缩）。⚠️ 照抄的是**形态**：那个函数是 M3 的局部实现、没有导出，
                而"三处看起来一致"比"各自合理"更重要（§67）。
                ⚠️ **只在有进行中时渲染**：它与 B3 的引导卡是互斥两态（设计稿也是
                `sc-if hasActive` / `sc-if noActive`），不加这个条件就会出现一个空标题。 */}
            {model.home.active.length > 0 ? (
              <div
                id="m-active-title"
                className="flex items-center px-0.5 pt-1.5 text-[11px] font-semibold tracking-[.04em] text-muted-foreground"
              >
                {t('正在进行')}
              </div>
            ) : null}
            {/* M2 · 每条进行中的构建一张卡（**每条一条 SSE**，见 M11 的 `useActiveEnvelopes`） */}
            {model.home.active.map((card) => (
              <ActiveCard key={card.job.id} {...card} />
            ))}
            {/* B3 · 没有进行中的构建时的引导卡（设计稿里它与上面那组卡**同一格**） */}
            {model.home.guide ? <GuideCardM {...model.home.guide} /> : null}
            {/* M3 · 项目 / 工作目录 / 最近 */}
            <HomeLists {...model.home.lists} />
          </>
        )}
      </div>

      {/* M7 · 底部固定操作栏（只在进度页；安全区**归组件自己**，槽位不垫） */}
      <div id="m-actions" className="shrink-0">
        {onJob && !diagOpen ? <ActionBarM {...model.job!.action} /> : null}
      </div>

      {/* 浮层：都在槽位之外（要盖住整屏，不能被 `#m-body` 裁掉） */}
      <TermSheet {...model.term} />
      {onJob ? <CancelSheet {...model.job!.cancelSheet} /> : null}
      {/* APK 一键安装：同样挂在槽位之外——底部 sheet 要盖住整屏（与 CancelSheet 同一条理由）。 */}
      {onJob ? <InstallSheetM {...model.job!.installSheet} /> : null}
      {/* M12 · 「管理构建历史」的两层浮层（五处入口共用同一种底部 sheet，见 `useMobileModel`
          的 `buildHistorySheet`）。挂在这里的理由与 CancelSheet 相同：它们要盖住整屏。
          ⚠️ 两者同时最多只有一个非空——都由用户点出来，而点第二个之前必须先把第一个关掉；
          这里**不做互斥判断**，因为那会在两个都非空时静默只渲染一个（那种"看起来正常"的
          缺陷正是本仓库最不想要的）。 */}
      {model.history.sheet ? <ActionSheetM {...model.history.sheet} /> : null}
      {model.history.confirm ? <ConfirmSheetM {...model.history.confirm} /> : null}
      <ToastM {...model.toast} />
    </div>
  )
}
