---
name: web-design
description: >-
  本仓库的 web 前端设计系统规范。做任何 web UI 设计/重构/新页面/新组件时使用——包括 manager/web（管理页）和 crates/forge-client/ui-app（client 本机构建观察台）。当用户说"设计一下这个页面""加个组件""这个 UI 怎么做""换个视觉风格"之类涉及 web 前端外观的请求时触发。默认技术选型是 shadcn + React，不要重新发明或引入其它组件库/设计体系。
---

# web 前端设计系统：shadcn + React

## 决定与依据

**本仓库的 web 前端统一用 shadcn（Radix 组件库）+ React 作为设计系统，`radix-nova` 风格、`neutral` 基色。** 这不是随手选的，是 2026-09-11 拿 client 的本机构建观察台（`crates/forge-client/ui-app/`）做过真实 A/B 对比后拍板的：同一份数据/交互逻辑分别套了 shadcn 中性灰皮肤和 Material Design 3 皮肤，用户选了 shadcn，MD3 那条线（`experiment/client-ui-md3`）已废弃，不要再拿它当参照或重新对比。

**已经在用这套设计系统的两个前端**：
- `manager/web/`（管理页，原生就是这套配置）
- `crates/forge-client/ui-app/`（client 本机构建观察台，2026-09-11 从单文件 vanilla HTML 迁移过来后套的皮肤）

以后新起的 web 前端、或者给这两个现有前端加页面/组件，**直接沿用同一套配置**，不要每次重新选型。

## 权威配置（照抄，不要自己发明）

`components.json`（两个前端逐字一致）：
```json
{
  "$schema": "https://ui.shadcn.com/schema.json",
  "style": "radix-nova",
  "rsc": false,
  "tsx": true,
  "tailwind": {
    "config": "",
    "css": "src/index.css",
    "baseColor": "neutral",
    "cssVariables": true,
    "prefix": ""
  },
  "iconLibrary": "lucide",
  "rtl": false,
  "aliases": {
    "components": "@/components",
    "utils": "@/lib/utils",
    "ui": "@/components/ui",
    "lib": "@/lib",
    "hooks": "@/hooks"
  },
  "menuColor": "default",
  "menuAccent": "subtle",
  "registries": {}
}
```

依赖版本（`manager/web` 的 `package.json`——两个前端的依赖并不逐字一致，见下）：
```json
{
  "react": "^19.2.8",
  "react-dom": "^19.2.8",
  "react-router-dom": "^7.18.2",
  "@tanstack/react-query": "^5.101.4",
  "radix-ui": "^1.6.7",
  "shadcn": "^4.18.0",
  "lucide-react": "^1.33.0",
  "class-variance-authority": "^0.7.1",
  "clsx": "^2.1.1",
  "tailwind-merge": "^3.6.0",
  "tw-animate-css": "^1.4.0"
}
```
Tailwind v4（`@tailwindcss/vite` 插件 + `@import "tailwindcss"`），配色用 oklch CSS 变量（`--background`/`--primary`/`--card`/`--border`/`--radius` 等，见 `manager/web/src/index.css`），不要手写十六进制色值或另起一套 token 命名。

⚠️ **`react-router-dom` 是有意的例外**：`crates/forge-client/ui-app` **不引入**它，路由是自建的（`src/hooks/useRoute.ts` + `src/lib/route.ts`）——该页路由带三条历史怪癖（query 覆盖 path / 项目名未知时不动 URL / 拿到 jobs 后 replaceState 自愈），塞进 react-router 的匹配模型反而更绕，代码注释里原话是"确定性行为，别当 bug 修"。**不要把两个 `package.json` 对齐**——拿它们做 diff 发现"少了一个依赖"就顺手补上，是这条路由表最容易被撞坏的入口。

## 加组件/新页面时怎么做

1. `npx shadcn add <component>` 用上面的 `components.json` 拉组件到 `src/components/ui/`，导入路径走 `@/components/ui/<name>`。
2. 合并 className 一律用 `@/lib/utils` 的 `cn()`（`clsx` + `tailwind-merge`），不要手拼字符串。
3. **`shadcn add` 经常带出用不上的组件，加完之后检查一下有没有真被引用**——2026-09-11 client 那次实测 `scroll-area`/`separator`/`skeleton`/`tooltip` 加了但没人用，留着等于给下一个人埋雷（其中 `scroll-area` 还正好是下一条要说的那个坑）。

## 一个真实踩过的坑：radix `ScrollArea` 会把内容撑宽

`ScrollArea` 的内层包裹是 `display:table; min-width:100%`，会按 max-content 撑宽——2026-09-11 实测一个 339px 的侧栏被撑到 3388px，文字看起来像"从左边被裁掉了"（其实是溢出后被裁，不是裁剪 bug）。**需要固定宽度、内容可能超宽的容器，用原生 `overflow-y-auto` 而不是 `ScrollArea`。**

## 已知历史参照（不要照抄实施细节，只作背景）

`experiment/client-ui-md3` worktree 保留了当时的 MD3 实现（Material Color Utilities 生成色板、MD3 形状/字阶/state layer 那一套），已废弃、不再维护，不要从它扩散新代码或拿它做对比基线。
