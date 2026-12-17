// manager/web/src/main.tsx —— 路由表 + QueryClientProvider（04 篇「工程结构」）

import { StrictMode } from 'react'
import { createRoot } from 'react-dom/client'
import { BrowserRouter, Route, Routes } from 'react-router-dom'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { TooltipProvider } from '@/components/ui/tooltip'
import { Layout } from '@/components/layout'
import { RequireAuth } from '@/components/require-auth'
import Dashboard from '@/pages/dashboard'
import Jobs from '@/pages/jobs'
import JobDetail from '@/pages/job-detail'
import Runners from '@/pages/runners'
import RunnerDetail from '@/pages/runner-detail'
import RunnerTelemetry from '@/pages/runner-telemetry'
import Relays from '@/pages/relays'
import RelayDetail from '@/pages/relay-detail'
import Projects from '@/pages/projects'
import ProjectDetail from '@/pages/project-detail'
import Workspaces from '@/pages/workspaces'
import Reports from '@/pages/reports'
import Releases from '@/pages/releases'
import Webhooks from '@/pages/webhooks'
import Settings from '@/pages/settings'
import Login from '@/pages/login'
import Subscribe from '@/pages/subscribe'
import NotFound from '@/pages/not-found'
import { LocaleProvider } from '@/lib/i18n'
import './index.css'

const queryClient = new QueryClient({
  defaultOptions: {
    queries: {
      retry: 1,
      refetchOnWindowFocus: false,
    },
  },
})

createRoot(document.getElementById('root')!).render(
  <StrictMode>
    <LocaleProvider>
      <QueryClientProvider client={queryClient}>
        <TooltipProvider>
          <BrowserRouter>
            <Routes>
            <Route path="/login" element={<Login />} />
            <Route path="/subscribe" element={<Subscribe />} />
            <Route
              element={
                <RequireAuth>
                  <Layout />
                </RequireAuth>
              }
            >
              <Route path="/" element={<Dashboard />} />
              <Route path="/jobs" element={<Jobs />} />
              <Route path="/jobs/:id" element={<JobDetail />} />
              <Route path="/runners" element={<Runners />} />
              {/* 实体深链接（docs/design/31 批次 2，方案 A：零后端改动，从列表里挑）。
                  三条路由同构，各自的"找不找得到/已退役"语义见对应页面文件头。 */}
              <Route path="/runners/:id" element={<RunnerDetail />} />
              {/* T7：runner 资源视图，独立路由（不挂在 /runners 下面，见页面文件头）。 */}
              <Route path="/runner-telemetry" element={<RunnerTelemetry />} />
              <Route path="/relays" element={<Relays />} />
              <Route path="/relays/:id" element={<RelayDetail />} />
              <Route path="/projects" element={<Projects />} />
              <Route path="/projects/:id" element={<ProjectDetail />} />
              <Route path="/workspaces" element={<Workspaces />} />
              {/* 客户端日志报告：**不挂在 /jobs/:id 下面**——没有 jobId 的报告（提交/注册
                  阶段就失败）不属于任何 job，需要一个独立入口才看得到。 */}
              <Route path="/reports" element={<Reports />} />
              {/* CLI 发布状态页（docs/design/24 §六.4）：默认 CI 自动 stage/activate；手动模式与运维处置仍在此操作。 */}
              <Route path="/releases" element={<Releases />} />
              <Route path="/webhooks" element={<Webhooks />} />
              {/* T9：负载感知调度与 Runner 告警阈值设置页。 */}
              <Route path="/settings" element={<Settings />} />
              {/* 🔴 未匹配路径兜底（docs/design/31 §十四 批次 0.5 ③）：必须放在
                  RequireAuth + Layout **之内**——放外面会让未登录用户看到"地址不存在"而不是
                  登录页，把"没登录"说成"地址错了"。没有它时未匹配路径渲染空内容
                  ⇒ HTTP 200 + 白屏（生产 server.mjs 的 SPA 回落恒 200）。
                  ⚠️ 位置必须**最后**：它是 catch-all，排在 /settings 之前会把它吃掉。 */}
              <Route path="*" element={<NotFound />} />
            </Route>
            </Routes>
          </BrowserRouter>
        </TooltipProvider>
      </QueryClientProvider>
    </LocaleProvider>
  </StrictMode>,
)
