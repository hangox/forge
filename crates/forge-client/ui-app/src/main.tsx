import { createRoot } from 'react-dom/client'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { App } from './App'
import { I18nProvider } from './i18n-react'
import { startPerfProbe } from './selftest/perf'
import './index.css'

/**
 * 入口。
 *
 * 🔴 **有意不套 `<StrictMode>`**：它在 dev 下会双调用 effect，而本页每个 effect 都
 * 要么开一条 SSE 长连接、要么开一次全量 fetch——双调用会让 daemon 在开发时看到两条
 * 同名流，而「每个 job 只有一条流」正是续传语义（Last-Event-ID）依赖的前提。排查
 * 流相关问题时，最不想多出来的变量就是这个。
 *
 * PWA：Service Worker 只做网络直通、零缓存（实时 SSE 页面缓存旧内容比没有 SW 更糟）。
 * 注册失败不影响页面（本机工具）。
 */
const params = new URLSearchParams(window.location.search)
const selftest = params.get('selftest')

if (selftest === 'perf') startPerfProbe()

if ('serviceWorker' in navigator) {
  navigator.serviceWorker.register('/sw.js').catch(() => {
    /* 本机工具：注册失败不影响实时页面 */
  })
}

const queryClient = new QueryClient()

createRoot(document.getElementById('root') as HTMLElement).render(
  <QueryClientProvider client={queryClient}>
    <I18nProvider>
      <App selftest={selftest} />
    </I18nProvider>
  </QueryClientProvider>,
)
