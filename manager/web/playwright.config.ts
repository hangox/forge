// manager/web/playwright.config.ts —— 管理页 E2E 配置（docs/design/19 §九）
//
// 【设计意图】Playwright 只覆盖"必须经过浏览器 + 真实 manager 才会出现"的缺陷（19 §9.1）：
// 路由/cookie 会话/真实 API 接通、按钮显隐、API 500/404 后页面是否误报成空数据、确认框
// 快照与真实删除集合是否一致、202 后是否真的产生 runner 命令/回执/磁盘变化、生产打包形态。
// 它不重复 vitest 的纯函数断言，也不 mock manager API——mock 掉就抓不到路由未注册/鉴权/
// schema 漂移（19 §9.3）。
//
// 【为什么每个 worker 要一套独立 stack】见 e2e/fixtures/stack.ts 文件头。这里只负责声明
// worker 并行度与失败取证配置；真正的 per-worker 隔离（独立端口/SQLite/reports 目录/
// testRunId）由 worker 作用域的 `stack` fixture 完成。
//
// 🔴 CI 接入状态（2026-09-10 实测更正——原注释说"两个 job 尚未接入"，那一半已经不成立）：
//
//   test-web-e2e             ✅ 【已接入且是阻塞门禁】.gitlab-ci.yml:302
//                               <<: *on-code-change ⇒ 每次推 main 都跑；无 allow_failure
//                               走的正是当年三条候选里的"路线 B"：现有 node:22 镜像里
//                               npx playwright install --with-deps chromium
//                               main 最近 8 条跑完的记录：全 success，84–118 秒
//   test-web-packaging-e2e   ❌ 仍未接入（.gitlab-ci.yml 里 grep 'packaging' = 0 命中）
//                               而且下面那个 packaging project 目前 0 个 spec 匹配，
//                               `npm run e2e` 也只跑 --project=chromium ⇒ 它从未被调用过
//
// ⚠️ 原注释（"尚未接入 / 待 team-lead 定"）在 test-web-e2e 已经接入之后继续存活，
// 2026-09-10 直接误导过一次判断：team-lead 据此对外说了四次"e2e 不在 CI 里，
// 所以没有任何东西会发现这些问题"，并写进了 TODO.md。⇒ 这一段以后**只写实测状态**，
// 不写"待定"；要记决策过程去 docs/testing/14。


import { defineConfig, devices } from '@playwright/test'

export default defineConfig({
  testDir: './e2e',
  // 一个 worker = 一个真实 manager + 一个 Vite dev，端口/库/目录互相独立。fullyParallel
  // 要关：它会把同一文件的多个 test 拆到不同 worker 并行，而 stack 是 worker 作用域——
  // 同一文件内的用例应共享同一套 stack、串行跑（文件之间靠多 worker 并行提速）。
  fullyParallel: false,
  forbidOnly: !!process.env.CI,
  retries: process.env.CI ? 1 : 0,
  workers: process.env.CI ? 2 : undefined,
  reporter: process.env.CI ? [['list'], ['html', { open: 'never' }]] : [['list']],
  outputDir: './test-results',
  use: {
    // 真实 baseURL 由 stack fixture 在运行时分配（见 fixtures/stack.ts），用例统一走
    // stack.goto(page, path) / stack.baseURL，不在这里写死端口。
    trace: 'retain-on-failure',
    screenshot: 'only-on-failure',
    locale: 'zh-CN',
  },
  projects: [
    {
      name: 'chromium',
      use: { ...devices['Desktop Chrome'] },
      // packaging 走生产布局（F 表），在 packaging 项目里单独跑，不进日常 chromium。
      testIgnore: /packaging\.spec\.ts/,
    },
    {
      name: 'packaging',
      use: { ...devices['Desktop Chrome'] },
      testMatch: /packaging\.spec\.ts/,
    },
  ],
})
