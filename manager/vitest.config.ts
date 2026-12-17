import { defineConfig } from 'vitest/config'
import { fileURLToPath } from 'node:url'

export default defineConfig({
  // Web 的纯 API 边界测试沿用真实共享 schema，不模拟 parse 后的默认值。
  resolve: { alias: { '@schema': fileURLToPath(new URL('./schema/index.ts', import.meta.url)) } },
  test: {
    // web/ 只接**两类**"不需要 DOM 环境"的测试，不是"把整个 web/ 接进来"：
    //
    //   ① `web/src/lib/**` —— 纯函数（无 DOM、无外部依赖），直接跑。
    //   ② `web/src/components/**` —— **用 `react-dom/server` 做结构断言的组件测试**
    //      （断言渲染出来的字符串/树长什么样），同样不需要 DOM 环境。
    //
    // 🔴 **仍然不引入 jsdom + Testing Library**：那类要"模拟 DOM 再断言行为"的组件测试
    // （点击、受控输入、effect 时序）依旧不在本文件里顺手引入——它们需要一套新基建，
    // 想引入请单独立项，别搭某一次修复的车。
    // ⚠️ 判据：**这条测试需不需要 DOM 环境？** 需要 ⇒ 它不属于这里（②只收 SSR 字符串断言）。
    // ② 的由来：`ManagerVersionText`（2026-09-17 改名 `ComponentVersionsText`）那个
    // "flex 容器吞掉空白文本节点"的显示 bug（2026-09-16，
    // `web/src/components/component-versions.test.ts` 文件头有完整现场）——
    // jsdom 不跑布局、测不出那个**效果**，但"文本流里有没有空白"这个**成因**在 SSR 串上测得出来。
    // ⇒ 它是一条真会执行的守卫。若把它放进 ①，位置名不副实地塞在 lib 下；
    //   而不给 include 就永远不会被执行，等于一条**假守卫**（本仓库明令避免的那种）。
    include: [
      'schema/__tests__/**/*.test.ts',
      'src/**/__tests__/**/*.test.ts',
      'web/src/lib/**/*.test.ts',
      'web/src/components/**/*.test.ts',
    ],
  },
})
