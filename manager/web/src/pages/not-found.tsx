// manager/web/src/pages/not-found.tsx —— docs/design/31 §十四 批次 0.5 ③
//
// 未匹配路径的兜底页。**必须挂在 `RequireAuth + Layout` 之内**（见 `main.tsx`）——否则
// 未登录用户手敲一个错地址会看到"这个地址不存在"，把"没登录"说成"地址错了"（§㉞）。
//
// 现状（本批之前）：路由表没有 `*` 分支 ⇒ React Router 渲染空内容 ⇒ **HTTP 200 + 白屏**。
// 生产 `server.mjs` 的 SPA 回落把任何路径都交给 index.html，状态码永远是 200，所以"地址
// 错了"和"页面正常但没渲染出来"在浏览器里完全同形（§㉟）。
//
// ⚠️ **这条在 chromium e2e 里验不出来**：那个项目起的是 Vite dev server（自带 SPA 回落），
// 无论 `server.mjs` 怎么写都会过（`docs/design/31` §17.7）。本批用真实构建 + 生产 server
// 手工验并留证；补 packaging e2e 是后面基建批的事。

import { Link, useLocation } from 'react-router-dom'
import { Button } from '@/components/ui/button'
import { Localized } from '@/lib/i18n'

export default function NotFound() {
  const location = useLocation()
  return (
    <div className="space-y-3">
      <p className="text-sm text-zinc-700"><Localized zh="这个地址不存在。" en="This address does not exist." /></p>
      <p className="text-sm text-zinc-500">
        <Localized zh="路径：" en="Path: " /><code className="rounded bg-zinc-100 px-1 py-0.5">{location.pathname}</code>
      </p>
      <Button variant="outline" size="sm" asChild>
        <Link to="/"><Localized zh="回首页" en="Return home" /></Link>
      </Button>
    </div>
  )
}
