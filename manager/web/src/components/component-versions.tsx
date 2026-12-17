// manager/web/src/components/component-versions.tsx
//
// `manager <version> · <commit>` / `web <version> · <commit>` 两行版本信息的**唯一渲染点**
// （2026-09-17，前身是只显示 manager 一行的 `ManagerVersionText`，见文件末尾迁移记录）。
//
// 【为什么要显示两行，而不是继续只显示 manager 那一行】manager 与 web 是两个可独立升级的
// 容器，"只升一个"是部署流程明确鼓励的路径（换 web 容器出过公网 502 事故，零收益的动作不做，
// 见 `forge-deploy` skill）。之前只有 manager 那一行版本读数，manager 新、web 旧时那行字
// 显示的是真值，但它是全站唯一的版本读数，读者会外推成"整个管理页是新版本"——不是显示错了，
// 是信息不足导致的错误外推。用户 2026-09-17 拍板：**两行堆叠，不做一致性判定、不做告警高亮**
// ——"本来是用来判断的，直接显示出来就好了"。
//
// 【两个显式命名 prop，不用数组】产品名 `manager`/`web` 必须留在这个组件里；如果改成
// `versions: ComponentVersion[]` 让调用点自己拼 `[{ label: 'manager', ... }, { label: 'web',
// ... }]`，两处调用点各拼一遍，将来加第三个组件/改文案的话必然漏一处——这正是当初把单个
// `ManagerVersionText` 抽出来的理由（见下方迁移记录），数组化会把同一个问题换个形态生出来。
//
// 【`manager: ComponentVersion | null` / `web: ComponentVersion`（非空）】manager 半边是
// 网络事实——`GET /healthz` 可能还没回来、可能超时、可能是旧后端不认识这两个字段，"不存在"
// 是一个要处理的真实状态。web 半边是构建期常量，`readBuildInfo` 的兜底值保证它**永远有值**
// （最差也是 `dev · local`），"不存在"这个状态在类型上被消掉了，调用点不需要为它判空。
//
// 【拿不到 manager 数据时不要整体不渲染】旧版本 `ManagerVersionText` 由调用方
// `if (!managerVersion) return null`；现在改成**永远渲染**——manager 半边由这个组件自己按
// `null` 处理（只是不画那一行），因为 web 版本恰恰最可能在"判断升级有没有生效"时被需要，而
// 那时 manager 可能正不稳（见 `layout.tsx`/`job-detail.tsx` 调用点的注释）。

import type { ComponentVersion } from '@/lib/build-info'

/**
 * 单行 `<label> <version>[ · <commit>]`。
 *
 * 🔴 **间距一律用 margin，绝不用文本节点里的空格**（2026-09-16 修的一个真实显示 bug，原文
 * 见迁移记录）。两处调用点一个是块级容器（`<p>`），一个是 `inline-flex` 容器——flex 容器会把
 * "全是空白"的匿名文本节点当 `display:none` 处理，靠空格撑开的间距在那里会直接消失，而
 * `textContent` 依然正确，任何 DOM 文本断言都查不出来。⇒ 这个组件的文本流里**不能出现任何
 * 空白文本节点**：JSX 相邻元素写在同一行时行内空格会被保留，跨行缩进会被 JSX 编译器移除——
 * 所以本文件里任何需要间距的地方都用 `mr-*`/`mx-*`，元素之间的换行只用于排版可读性，绝不
 * 在同一行内留一个空格当分隔符。
 *
 * 🔴 **改完的副作用，读的人必须知道**：`mr-1` 是视觉间距、不是字符，所以这一行的 `textContent`
 * 是 `managerdev·local`（label 与版本号之间没有空格字符）。**任何按文本精确匹配这行字的
 * 断言/脚本都要跟着改**（别写 `'manager dev'`，用 `/manager\s*dev/` 或分别断言两个 span）；
 * 复制这行字或屏幕阅读器读到的也是这个粘连形式。
 *
 * `min-w-[42px]` 让 "manager"（7 字符）与 "web"（3 字符）两个 label 占同一列宽——用固定
 * 宽度而不是让两行共享一个 CSS grid，是因为根容器是 `flex-col`（见 `ComponentVersionsText`），
 * 两行本来就不在同一个 grid 容器里，intrinsic 的列对齐做不到；固定宽度不耦合具体字号，
 * 字体/字号变化时最多是对齐留白多一点/少一点，不会整体错位。
 */
function VersionRow({
  label,
  info,
  className = '',
}: {
  label: string
  info: ComponentVersion
  className?: string
}) {
  return (
    <span className={`flex items-baseline whitespace-nowrap ${className}`}>
      <span className="mr-1 min-w-[42px]">{label}</span>
      <span className="font-mono text-zinc-500">{info.version}</span>
      {/* commit 为 null 时只砍掉这半，`·` 也一起不画——留一个孤零零的分隔符会让人以为
          后面还有内容没加载出来。 */}
      {info.commit !== null && (
        <>
          <span className="mx-1 text-zinc-300">·</span>
          <span className="font-mono text-zinc-500">{info.commit}</span>
        </>
      )}
    </span>
  )
}

export function ComponentVersionsText({
  manager,
  web,
}: {
  manager: ComponentVersion | null
  web: ComponentVersion
}) {
  return (
    <span className="inline-flex flex-col items-start">
      {manager !== null && <VersionRow label="manager" info={manager} />}
      {/* 两行之间的间距同样只能来自 margin（不用 `gap-y-*`）——与本文件其它间距同一个来源，
          不混用两种撑开间距的机制。只在 manager 那一行真的存在时才加 `mt-0.5`：manager 缺席
          （只显示 web 一行）时这一行就是唯一内容，不该带着一个指向"上一行"的顶部留白。 */}
      <VersionRow label="web" info={web} className={manager !== null ? 'mt-0.5' : ''} />
    </span>
  )
}

// ── 迁移记录（2026-09-17）──────────────────────────────────────────────────
// 这个组件的前身是 `ManagerVersionText({ version, commit })`：只画 manager 一行，两处消费点
// （侧边栏底部一行灰色小字、job 详情页头部一个浅灰圆角徽章）各自套自己的容器样式。改名
// `component-versions.tsx` / `ComponentVersionsText` 是因为它现在画两个组件的版本，不再只是
// "manager 的版本文字"。2026-09-16 那次"flex 容器吞掉空白文本节点"的显示 bug 与其修复细节
// （margin-only 间距、`textContent` 副作用）原样保留在上面 `VersionRow` 的文档注释里，
// 历史现场不重复贴第二遍。
