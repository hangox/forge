// manager/web/e2e/helpers/login.ts —— 登录页提交按钮的**唯一**定位点
//
// 【为什么要抽这一份】登录按钮的文案现在由 i18n 提供（`lib/i18n.tsx` 的 `login` 键：
// zh-CN「登录」/ en-US「Log in」），而 e2e 里把它写死成「进入」的地方散在 15 个 spec 里。
// 生产文案切到双语后，那 19 处硬编码**全部**失效——2026-09-14 的 manager Web E2E 85/94
// 失败就是这个形状：不是功能坏了，是测试断在了一个已经不存在的字符串上。
//
// 【为什么不把生产文案改回「进入」】测试要断的是"点了登录按钮之后会话建立"，不是
// "按钮恰好叫某个词"。把生产文案改回去等于为了迁就测试而撕掉 main 的双语机制一角，
// 方向反了：**改测试**。
//
// 【为什么用正则而不是写死「登录」】让定位跟着**语义**走，不跟着某一种语言的字符串走。
// `playwright.config.ts` 目前固定 `locale: 'zh-CN'`，但 `i18n.spec.ts` 会主动把
// locale 切到 en-US 再走一遍同样流程；正则让两组用例共用同一个定位点，将来再多一种
// 语言时也不必再复制一份硬编码。
//
// ⚠️ 这里**只**做定位，不封装 `fill`：token 的来源在各 spec 里不同（`stack.bootstrapKey`、
// 逐条 token 的 `token.token` 等），把它塞进 helper 会让调用点看起来更短、却把"这个用例
// 用哪个 token"这个关键信息藏起来。

import type { Page } from '@playwright/test'

/** 提交按钮的可访问名：两种 locale 各一份（见 `lib/i18n.tsx` 的 `login` 键）。 */
const LOGIN_BUTTON_NAME = /^(登录|Log in)$/

/** 登录页的提交按钮。 */
export function loginButton(page: Page) {
  return page.getByRole('button', { name: LOGIN_BUTTON_NAME })
}
