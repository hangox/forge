import path from 'node:path'
import { fileURLToPath } from 'node:url'
// 🔴 从 `vitest/config` 导入而不是 `vite`：本文件同时承载 vite 与 vitest 的配置，
// `test` 字段只在前者导出的 `defineConfig` 类型上存在——用 `vite` 那份会 TS 报错。
// vitest 的 `defineConfig` 是 vite 那份的严格超集，`npm run build` 走同一份配置。
import { defineConfig } from 'vitest/config'
import react from '@vitejs/plugin-react'
import tailwindcss from '@tailwindcss/vite'

const __dirname = path.dirname(fileURLToPath(import.meta.url))

// daemon 的 UI server 只 bind 127.0.0.1，端口默认 7998、被占用则顺延 7998..8017（实际端口
// 写在 ~/.forge/ui.json 的 port 字段）。`npm run dev` 时用 FORGE_UI_PORT 指到那个端口即可，
// 不用手改本文件。
const daemonTarget = `http://127.0.0.1:${process.env.FORGE_UI_PORT ?? 7998}`

// 这些路径是 daemon 的**路由表**（crates/forge-client/src/ui/mod.rs），dev 代理必须逐个列全——
// 漏掉的那个在 dev 下会落到 vite 自己的 SPA fallback 上返回 HTML，而现象是「数据莫名其妙是空的」。
const DAEMON_ROUTES = [
  '/api',
  '/manifest.json',
  '/icon.svg',
  '/icon-192.png',
  '/icon-512.png',
  '/sw.js',
]

export default defineConfig({
  plugins: [react(), tailwindcss()],
  resolve: {
    alias: {
      '@': path.resolve(__dirname, './src'),
    },
  },
  // 构建产物被 rust-embed 以 `ui-app/dist/` 为根嵌入，页面里的引用必须是**绝对路径**
  // （服务端按 `/assets/...` 查表，见 mod.rs 的 spa_fallback）。
  base: '/',
  server: {
    proxy: Object.fromEntries(
      DAEMON_ROUTES.map((r) => [r, { target: daemonTarget, changeOrigin: false }]),
    ),
  },
  test: {
    environment: 'jsdom',
    include: ['src/**/*.test.{ts,tsx}'],
  },
})
