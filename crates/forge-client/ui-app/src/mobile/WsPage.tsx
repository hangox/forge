/**
 * W · 移动端工作目录详情页（`docs/client/14-...`；设计稿 `docs/client/design-src` 新版 `:117-140`）。
 *
 * **仅移动端新增**——PC 没有这个视图，不要往那边加。
 *
 * # 与上游的分工（team-lead C4 裁定）
 * 平铺列表"只显示当前筛选下有可见 job 的目录"**归 dev-web-shell 那侧**；本页只保证
 * **"拿到一个 folder 就能正确渲染"**，不关心上游怎么筛。
 *
 * # 组件只渲染，不算数
 * `rate` / `avg` / `dotClass` / 每行的 `cmdShort`/`stateLabel`/`time`/`dur` 全部由产出方
 * 拼好传进来——与 M6 的 `subtitle`/`truncation` 同一条口径（组件要能用假数据独立测完，14 号 §4.4）。
 *
 * # 尺寸/色值来源
 * 全部逐行取自设计稿模板（`border-radius:14px`、卡片 `box-shadow:0 0 0 1px var(--ringc)`、
 * 两按钮 `height:40px`、记录行 `min-height:56px` 等），**不是我自己定的**。
 */
import { MoreHorizontal } from 'lucide-react'
import type { WsPageMProps } from './contracts'

/**
 * 状态点。**只有布局、没有配色**——`dotClass` 已含基类 `status`（`index.css`：
 * `size-2 shrink-0 self-center rounded-full`，即设计稿的 8×8 圆）与配色/动画，
 * 所以这里既不手拼 `status` 前缀、也不手加 `animation`（`DetailHeader.tsx:86` 的同一句告诫）。
 */
function Dot({ dotClass, dotStatus }: { dotClass: string; dotStatus: string }) {
  return <span data-m-dot className={dotClass} data-status={dotStatus} />
}

export function WsPageM({ folder, cwd, rate, avg, dotClass, dotStatus, jobs, onRerun, onNewBuild, onPickJob, onOpenMenu }: WsPageMProps) {
  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 12, padding: 14 }}>
      {/* 顶部卡片 */}
      <div
        id="m-ws-card"
        style={{
          borderRadius: 14,
          background: 'var(--card)',
          boxShadow: '0 0 0 1px var(--ringc)',
          padding: 14,
          display: 'flex',
          flexDirection: 'column',
          gap: 10,
        }}
      >
        <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
          <Dot dotClass={dotClass} dotStatus={dotStatus} />
          <span
            id="m-ws-folder"
            title={folder}
            style={{
              minWidth: 0,
              fontFamily: "'Geist Mono', monospace",
              fontSize: 15,
              fontWeight: 600,
              overflow: 'hidden',
              textOverflow: 'ellipsis',
              whiteSpace: 'nowrap',
            }}
          >
            {folder}
          </span>
          <span
            id="m-ws-rate"
            style={{ marginLeft: 'auto', flexShrink: 0, fontSize: 11, color: 'var(--muted-foreground)', whiteSpace: 'nowrap' }}
          >
            {rate} · {avg}
          </span>
          {/* 页头「⋯」：隐藏此目录 / 复制路径（两个动作与 PC 侧目录卡的菜单**逐字相同**，
              见 `components/Sidebar.tsx` 的 `HistoryMenuTrigger` 那一段）。
              🔴 它不参与上面那行的宽度争夺：目录名那一格 `minWidth:0` + 省略号，
              计数那一格 `flexShrink:0`，这颗是固定 28px——三者不会互相挤变形。
              尺寸取 28（同 PC 侧的 list 级触发器），比 44px 的底部栏按键小一档：
              页头不是主操作区，`min-height:44px` 那条约束针对的是**底部栏**（§5.7）。 */}
          <button
            id="m-ws-menu"
            type="button"
            data-m-ws-menu=""
            title="管理此目录"
            aria-label="管理此目录"
            onClick={onOpenMenu}
            style={{
              flexShrink: 0,
              width: 28,
              height: 28,
              padding: 0,
              display: 'inline-flex',
              alignItems: 'center',
              justifyContent: 'center',
              borderRadius: 8,
              border: 0,
              background: 'none',
              color: 'var(--muted-foreground)',
              cursor: 'pointer',
            }}
          >
            <MoreHorizontal size={16} />
          </button>
        </div>

        {/*
          完整 cwd：🔴 `direction:rtl` + `text-align:left` + `<bdi>` 三者一起才能让**路径尾部**可见
          （`rtl` 把省略号挪到左端）。少任何一条，读到的就是"最后一段被截掉"的路径——而它看起来
          只是个普通的省略号，不会有人发现是错的。
        */}
        <div
          id="m-ws-cwd"
          style={{
            fontFamily: "'Geist Mono', monospace",
            fontSize: 11,
            color: 'var(--muted-foreground)',
            overflow: 'hidden',
            textOverflow: 'ellipsis',
            whiteSpace: 'nowrap',
            direction: 'rtl',
            textAlign: 'left',
          }}
        >
          <bdi>{cwd}</bdi>
        </div>

        <div style={{ display: 'flex', gap: 8 }}>
          <button
            id="m-ws-rerun"
            type="button"
            onClick={onRerun}
            style={{
              flex: 1,
              height: 40,
              borderRadius: 10,
              border: '1px solid var(--border)',
              background: 'var(--background)',
              color: 'var(--foreground)',
              fontSize: 13,
              fontWeight: 500,
              cursor: 'pointer',
              whiteSpace: 'nowrap',
            }}
          >
            ↻ 重跑上次
          </button>
          <button
            id="m-ws-newbuild"
            type="button"
            onClick={onNewBuild}
            style={{
              flex: 1,
              height: 40,
              borderRadius: 10,
              border: 0,
              background: 'var(--primary)',
              color: 'var(--primary-foreground)',
              fontSize: 13,
              fontWeight: 500,
              cursor: 'pointer',
              whiteSpace: 'nowrap',
            }}
          >
            ▶ 新构建
          </button>
        </div>
      </div>

      {/* 「构建记录」标题 */}
      <div
        style={{
          display: 'flex',
          alignItems: 'center',
          fontSize: 11,
          fontWeight: 600,
          letterSpacing: '.04em',
          color: 'var(--muted-foreground)',
          padding: '6px 2px 0',
        }}
      >
        构建记录
        <span id="m-ws-count" style={{ marginLeft: 'auto', fontFamily: "'Geist Mono', monospace", fontWeight: 400 }}>
          {jobs.length} 条
        </span>
      </div>

      {/* 记录卡片 */}
      <div
        style={{
          borderRadius: 14,
          background: 'var(--card)',
          boxShadow: '0 0 0 1px var(--ringc)',
          overflow: 'hidden',
        }}
      >
        <div id="m-ws-jobs">
          {jobs.map((j, i) => (
            <button
              key={j.id}
              type="button"
              data-m-ws-job
              onClick={() => onPickJob(j.id)}
              style={{
                display: 'flex',
                alignItems: 'center',
                gap: 10,
                width: '100%',
                minHeight: 56,
                textAlign: 'left',
                padding: '10px 14px',
                border: 0,
                // 最后一行不画分隔线（设计稿每条都有 border-bottom，但末条下方就是卡片圆角）。
                borderBottom: i === jobs.length - 1 ? '0' : '1px solid var(--border)',
                background: 'none',
                color: 'inherit',
                cursor: 'pointer',
                fontSize: 13,
              }}
            >
              <Dot dotClass={j.dotClass} dotStatus={j.dotStatus} />
              <span style={{ minWidth: 0, flex: 1 }}>
                <span
                  style={{
                    display: 'block',
                    overflow: 'hidden',
                    textOverflow: 'ellipsis',
                    whiteSpace: 'nowrap',
                    fontFamily: "'Geist Mono', monospace",
                    fontSize: 12,
                  }}
                >
                  {j.cmdShort}
                </span>
                <span style={{ display: 'block', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap', fontSize: 11, color: 'var(--muted-foreground)' }}>
                  {j.stateLabel} · {j.time}
                </span>
              </span>
              <span
                style={{
                  flexShrink: 0,
                  fontFamily: "'Geist Mono', monospace",
                  fontSize: 11,
                  color: 'var(--muted-foreground)',
                  fontVariantNumeric: 'tabular-nums',
                }}
              >
                {j.dur}
              </span>
              <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="var(--muted-foreground)" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" style={{ flexShrink: 0 }} aria-hidden="true">
                <path d="m9 18 6-6-6-6" />
              </svg>
            </button>
          ))}
        </div>
      </div>
    </div>
  )
}
