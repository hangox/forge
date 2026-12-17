// manager/web/src/components/layout.tsx
//
// 侧导航骨架（05 篇「0. 布局骨架」）：左侧窄导航 w-48，五项，当前项高亮左边条；
// 底部固定显示当前会话身份（device 名 + 在线小绿点），点击弹出"退出登录"。
// 主区 max-w-5xl mx-auto 居中，宽屏不摊开。

import { NavLink, Outlet, useNavigate } from 'react-router-dom'
import {
  LayoutDashboard,
  ListChecks,
  ServerCog,
  Gauge,
  Radio,
  Boxes,
  FolderGit2,
  FileText,
  Rocket,
  Bell,
  Settings,
  ChevronDown,
  LogOut,
} from 'lucide-react'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { PendingReleaseNotice } from '@/components/pending-release-notice'
import { ComponentVersionsText } from '@/components/component-versions'
import { useSession } from '@/lib/use-session'
import { useManagerVersion } from '@/lib/use-manager-version'
import { WEB_BUILD_INFO } from '@/lib/web-build-info'
import { useQueryClient } from '@tanstack/react-query'
import { api } from '@/lib/api'
import { cn } from '@/lib/utils'
import { LanguageSwitcher, useLocale, type MessageKey } from '@/lib/i18n'

const NAV_ITEMS: Array<{ to: string; key: MessageKey; icon: typeof LayoutDashboard; end: boolean }> = [
  { to: '/', key: 'dashboard', icon: LayoutDashboard, end: true },
  { to: '/jobs', key: 'jobs', icon: ListChecks, end: false },
  { to: '/runners', key: 'runners', icon: ServerCog, end: false },
  // T7：负载感知调度的 runner 资源视图——独立入口，不并进 Runners（那条 nav 项对应的
  // 页面用了 GET /api/jobs/:id 那种非纯读组件，这页不能挂在它下面，见页面文件头）。
  { to: '/runner-telemetry', key: 'resources', icon: Gauge, end: false },
  { to: '/relays', key: 'relays', icon: Radio, end: false },
  { to: '/projects', key: 'projects', icon: Boxes, end: false },
  { to: '/workspaces', key: 'workspaces', icon: FolderGit2, end: false },
  { to: '/reports', key: 'reports', icon: FileText, end: false },
  // 发布闸门。**不按"有没有 release"隐藏入口**——入口一消失，"接口坏了所以看不见"和
  // "确实没有版本"就同形了（见 pending-release-notice.tsx 文件头那条 ⚠️ 代价说明）。
  { to: '/releases', key: 'releases', icon: Rocket, end: false },
  // 发布凭据不再单列导航项：`/release-tokens` 已并入 Releases 页的「CI 凭据」标签
  // （560c2613）。两半在同一页里 ⇒ 入口不会因为"看不见"和"确实没有"同形而需要常驻。
  // 告警通知（通知通道 / 个人告警订阅 / 投递历史）独立成页，位于「设置」之上。
  { to: '/webhooks', key: 'webhooks', icon: Bell, end: false },
  { to: '/settings', key: 'settings', icon: Settings, end: false },
]

export function Layout() {
  const { session } = useSession()
  const { t } = useLocale()
  const managerVersion = useManagerVersion()
  const qc = useQueryClient()
  const navigate = useNavigate()

  const handleLogout = async () => {
    await api.session.logout()
    qc.setQueryData(['session'], null)
    navigate('/login', { replace: true })
  }

  return (
    <div className="min-h-screen bg-zinc-50 text-zinc-900 lg:grid lg:grid-cols-[12rem_minmax(0,1fr)]">
      {/* ⚠️ `min-h-screen` 必须是 `lg:` 限定的。外层只在 `lg` 以上才 grid，`lg` 以下是普通
          块流：一个无条件 `min-h-screen` 的 aside 排在 main 前面，等于**整个首屏被导航占满**，
          内容要滚一屏才看得见。2026-08-26 实测：390px 视口下 Jobs 正文从 y=844 才开始，
          768px 下从 y=1024 开始。窄屏改成横向排布的顶栏，导航项多于一行时横向滚动。 */}
      <aside
        // 🔴 侧边栏固定不随主区滚动（2026-09-10 用户反馈）：`lg:` 断点下 aside 与 main 同属一个
        // grid row，默认 `align-items: stretch` 会让 aside 的**格子**拉伸到跟 main 一样高，
        // 但格子里的内容仍然只在顶部渲染一次——页面往下滚时导航跟着一起滚走。
        // `lg:sticky lg:top-0` 把 aside 钉在视口顶部；配合 `lg:h-screen lg:self-start`
        // 给它一个不依赖 main 高度的、恒等于视口的自身高度（`self-start` 关掉 stretch，
        // 否则显式 `h-screen` 会被 stretch 覆盖成 main 的高度）；`lg:overflow-y-auto`
        // 是防御性的——万一以后导航项多到塞不进一屏，让导航自己滚而不是把登出菜单挤出视口外。
        // 窄屏（`lg` 以下）维持原来的横向顶栏，不受影响。
        className="flex flex-col border-b border-zinc-200 bg-white px-3 py-4 lg:h-screen lg:min-h-screen lg:self-start lg:sticky lg:top-0 lg:overflow-y-auto lg:border-b-0 lg:border-r"
        aria-label={t('mainNavigation')}
      >
        <div className="mb-4 flex items-center gap-2 px-2 font-semibold tracking-tight lg:mb-8">
          {/* 2026-09-10：接上 0d7aa33 那次加的正式品牌图标（蓝白 F 标，深色圆角底板），
              替掉这里原来手写的黑方块占位符——favicon.svg 已经在用（见 index.html 的
              <link rel="icon">），这里只是之前没人把它接进侧边栏。 */}
          <img src="/favicon.svg" alt="Forge" className="size-7 shrink-0" />
          <span>forge</span>
        </div>

        <nav className="flex flex-row gap-1 overflow-x-auto text-sm lg:flex-col lg:gap-0 lg:space-y-1 lg:overflow-x-visible" aria-label={t('pageNavigation')}>
          {NAV_ITEMS.map(({ to, key, icon: Icon, end }) => (
            <NavLink
              key={to}
              to={to}
              end={end}
              className={({ isActive }) =>
                cn(
                  // shrink-0 + whitespace-nowrap：窄屏横排时不许被挤压换行，宁可横向滚动。
                  'flex shrink-0 items-center gap-2 whitespace-nowrap rounded-md px-3 py-2 transition-colors lg:border-l-2',
                  isActive
                    ? 'bg-zinc-100 font-medium text-zinc-950 lg:border-zinc-900'
                    : 'text-zinc-600 hover:bg-zinc-100 hover:text-zinc-950 lg:border-transparent',
                )
              }
            >
              <Icon className="size-4" aria-hidden="true" />
              {t(key)}
            </NavLink>
          ))}
        </nav>

        <div className="mt-auto space-y-3 border-t border-zinc-200 pt-4">
          <LanguageSwitcher />
          {session && (
            <DropdownMenu>
              <DropdownMenuTrigger asChild>
                <button className="flex w-full items-center gap-2 rounded-md px-2 py-2 text-left text-sm hover:bg-zinc-100 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-zinc-400">
                  <span className="relative flex size-7 items-center justify-center rounded-full bg-zinc-100 font-medium text-zinc-700">
                    {(session.name ?? session.role).slice(0, 1).toUpperCase()}
                    <span className="absolute -bottom-0.5 -right-0.5 size-2.5 rounded-full border-2 border-white bg-emerald-500" />
                  </span>
                  <span className="min-w-0">
                    <span className="block truncate font-medium text-zinc-800">
                      {session.name
                        ? session.name // page token：显示创建时给的 name（比如"只读同事"）
                        : session.role === 'admin'
                          ? t('adminSession')
                          : t('readonlySession')}
                    </span>
                    <span className="block text-xs text-zinc-500">{t('onlineSession')}</span>
                  </span>
                  <ChevronDown className="ml-auto size-4 text-zinc-400" aria-hidden="true" />
                </button>
              </DropdownMenuTrigger>
              <DropdownMenuContent align="start" className="w-48">
                <DropdownMenuItem onSelect={handleLogout} variant="destructive">
                  <LogOut className="size-4" aria-hidden="true" />
                  {t('logout')}
                </DropdownMenuItem>
              </DropdownMenuContent>
            </DropdownMenu>
          )}
        </div>

        {/* 版本行（2026-09-15 引入，2026-09-17 从"只显示 manager"扩成"manager + web 两行堆叠"）：
            `manager dev · local` / `web 0.14.1 · a1b2c3d`。manager 半边数据来自 `GET /healthz`
            （见 lib/api.ts 的 `api.health`），web 半边是构建期常量（判定逻辑见
            lib/build-info.ts，运行期求值点见 lib/web-build-info.ts）。
            放在会话菜单**下面**：设计稿里它是侧边栏最后一行；反过来的话，登出下拉展开时会把
            这行顶走，而"版本"恰恰是排障时想一边看一边操作的。

            🔴 **契约变了：这里现在永远渲染**（以前是 `managerVersion && (...)` 整体不画）。
            web 那半是构建期常量，不存在"拿不到"这个状态，没有理由陪着 manager 那半一起消失。
            web 版本最可能在"判断这次升级有没有生效"时被需要——这时用户往往是已登录的旧 tab
            （`RequireAuth` 只在挂载时查一次 `GET /api/session`，没有 `refetchInterval`，也没有
            任何地方对它主动 `refetch()`，session 校验不会因为 manager 重启而重新触发），而这次
            `manager-health` 查询（`GET /healthz`）可能因为 manager 重启的窄窗口、或探针请求
            本身超时/被中断而**单独**失败；manager 真的整体不可达时，`/api/session` 与
            `/healthz` 走同一条反代路径、同一个 backendHost（`web-server/server.mjs` 的
            `isProxyPath`），会**同时**失败——用户会被 `RequireAuth` 挡在 `/login`，根本到不了
            这一行。manager 半边缺失时由 `ComponentVersionsText` 自己按 `null` 处理（只是不画
            那一行），不是这里判断"要不要显示"。 */}
        <p className="px-2 text-[11px] leading-4 text-zinc-400" title={t('buildVersionsTitle')}>
          <ComponentVersionsText manager={managerVersion} web={WEB_BUILD_INFO} />
        </p>
      </aside>

      <main className="px-6 py-10 lg:px-12">
        <div className="mx-auto max-w-5xl">
          {/* 全站提醒：有 staged 未发布时在每一页顶部出现（docs/design/24 §六.4 要求"显眼主动
              提醒"，判据与理由见组件文件头）。 */}
          <PendingReleaseNotice />
          <Outlet />
        </div>
      </main>
    </div>
  )
}
