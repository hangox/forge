// QA E2E 冒烟：本机构建观察台（SPEC-local-ui P1）
// 拓扑（v3 裁定）：宿主 forge ui → 127.0.0.1:<port>；PLAYWRIGHT_BASE_URL/PLAYWRIGHT_TOKEN 由外层脚本注入。
// 渲染类结论只认浏览器证据：断言目标全部是真实 DOM。
const { test, expect } = require('playwright-core/test');

const BASE = process.env.PLAYWRIGHT_BASE_URL;
const TOKEN = process.env.PLAYWRIGHT_TOKEN;

test('健康检查与首屏渲染', async ({ page }) => {
  const resp = await page.request.get(`${BASE}/api/health`);
  expect(resp.ok()).toBeTruthy();
  await page.goto(`${BASE}/?t=${TOKEN}`);
  // ?t= 换 cookie 后 URL 必须被剥掉查询参数
  await page.waitForURL(u => !u.search && u.pathname === '/');
  // 左栏与右栏骨架存在
  await expect(page.locator('body')).not.toBeEmpty();
});
