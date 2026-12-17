// manager/web/src/components/component-versions.test.ts
//
// 钉住 `ComponentVersionsText` 的两条结构性不变量：
//   ① 间距**必须来自 margin 工具类，绝不能来自空白文本节点**（2026-09-16 的真实显示 bug，
//      前身 `ManagerVersionText` 时代就有的教训，见组件文件头）；
//   ② manager/web 两行堆叠是**这次改动真正要守住的形状**——manager 缺席时不留怪异空白、
//      两行之间的间距同样只能来自 margin、根容器要是能折行的 flex 容器。
//
// 【为什么是"结构断言"而不是"渲染断言"】jsdom 不跑布局，`textContent` 查不出"视觉上粘住了"
// 这种效果，但**成因**是可测的结构事实——用 `react-dom/server` 的 SSR 字符串做断言，不需要
// jsdom / Testing Library，见 `manager/vitest.config.ts` 的边界说明。
//
// ⚠️ **这个文件放在 `components/` 下**：它测的是这个组件的渲染输出，放在组件旁边才有人维护。
// 它进得去 `manager npm test`（include 已覆盖 `web/src/components/**/*.test.ts`）。

import { Fragment, createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, test } from 'vitest'
import { ComponentVersionsText } from './component-versions'
import type { ComponentVersion } from '@/lib/build-info'

// 🔴 两个 fixture 的值故意不同（manager 用 `dev · local`、web 用 `0.14.1 · a1b2c3d`）——
// 同值的话"渲染两遍同一段"、"两段调换"这类 bug 会照样让下面所有断言通过。
const MANAGER: ComponentVersion = { version: 'dev', commit: 'local' }
const WEB: ComponentVersion = { version: '0.14.1', commit: 'a1b2c3d' }
const MANAGER_NO_COMMIT: ComponentVersion = { version: 'dev', commit: null }

test('fixture 自检：manager 与 web 两个版本值不同', () => {
  expect(MANAGER).not.toEqual(WEB)
})

function render(manager: ComponentVersion | null, web: ComponentVersion = WEB): string {
  return renderToStaticMarkup(createElement(ComponentVersionsText, { manager, web }))
}

/**
 * SSR 输出里**不在标签内**的字符拼起来 = 这个组件的文本流。
 *
 * ⚠️ 探针坏了（正则失效、React 改了输出格式）会返回空串——所以每条用到它的断言都要能在
 * 空串上变红：`toBe('managerdev·local...')` 这类"等于一个非空期望值"的写法自带这个性质，
 * 而 `not.toMatch(/\s/)` 单独用就没有（空串也能通过）。下面的自检 test 专门钉这件事。
 */
function textFlow(markup: string): string {
  return [...markup.matchAll(/<[^>]*>|[^<]+/g)]
    .filter((m) => !m[0].startsWith('<'))
    .map((m) => m[0])
    .join('')
}

describe('ComponentVersionsText 的间距来源（防"flex 容器吞掉空白"的回归）', () => {
  test('自检：探针必须能在**改坏前的那份实现**上报警', () => {
    // 🔴 正对照。没有它，下面那些"文本流里没有空白"的断言在探针坏掉时给出的是**同一个答案**。
    // 逐字复刻 bug 前的形状：`manager{' '}` 展开成两个文本节点 + 一个 span。
    const Before = () =>
      createElement(
        Fragment,
        null,
        'manager',
        ' ',
        createElement('span', { className: 'font-mono text-zinc-500' }, 'dev'),
      )
    const flow = textFlow(renderToStaticMarkup(createElement(Before)))
    expect(flow, '这个形状必须能被量到，否则本文件的断言不构成证据').toContain(' ')
    expect(flow).toBe('manager dev')
  })

  test('自检：正常实现能被量到内容（不是空串）', () => {
    expect(textFlow(render(MANAGER))).toBe('managerdev·localweb0.14.1·a1b2c3d')
  })

  test('🔴 文本流里没有任何空白（有 ⇒ flex 容器里会粘连）——三种形状都要过', () => {
    for (const [name, markup] of [
      ['manager 与 web 都带 commit', render(MANAGER)],
      ['manager 的 commit 为 null', render(MANAGER_NO_COMMIT)],
      ['manager 整体缺席', render(null)],
    ] as const) {
      expect(textFlow(markup), `文本流里的空白就是"靠空白撑间距"的痕迹（${name}）`).not.toMatch(/\s/)
      expect(markup, `元素之间也不能夹着空白文本节点（${name}）`).not.toMatch(/>\s+</)
    }
  })

  test('🔴 两个 label 都必须自带 margin——间距要有显式来源，不能只是"碰巧没有空白"', () => {
    // ⚠️ 只测上一条的话，把 `mr-1` 整个删掉仍然全绿（§㊸：先问"有没有一个更笨的实现也能通过
    // 我这条验收"）。这一条就是拦它的。
    const labels = [...render(MANAGER).matchAll(/<span class="([^"]*)">(manager|web)<\/span>/g)]
    expect(labels.length, '必须先切出两个 label span——切不出说明正则坏了，下面的断言就不成立').toBe(2)
    for (const label of labels) {
      expect(label[1], `"${label[2]}" 与版本号之间的间距必须由 margin 提供`).toMatch(/(^|\s)m[trblxy]?-\S+/)
    }
  })

  test('已接受的副作用：文本流里**没有**空格（想改回去之前先读组件里那段注释）', () => {
    // `mr-1` 是视觉间距、不是字符，这不是缺陷，是这次取舍的已知代价——钉在这里的原因是
    // 它会打破"按文本精确匹配这行字"的断言/脚本，谁想把它改回"有空格"的写法，必须先看到
    // 这条失败信息、进而读到组件里那段理由。
    expect(render(MANAGER)).toContain('>manager</span>')
    expect(textFlow(render(MANAGER))).toBe('managerdev·localweb0.14.1·a1b2c3d')
  })

  test('manager 的 commit 为 null：只砍掉 manager 那半的 `·`，web 半边不受影响', () => {
    // 🔴 不能再写 `not.toContain('·')`——web 半边永远带 `·`，那个写法在这次改动后会假红
    // （或者更糟，假绿地掩盖掉"manager 那半没有正确砍掉 `·`"这个真实缺陷）。改成按数量断言：
    // manager commit 为 null 时全文只应该有 web 那一个 `·`。
    const flow = textFlow(render(MANAGER_NO_COMMIT))
    expect(flow).toBe('managerdevweb0.14.1·a1b2c3d')
    expect((flow.match(/·/g) ?? []).length, '只有 web 那一个 `·`，manager 半边的被正确砍掉').toBe(1)
    // 正对照：manager 有 commit 时是两个 `·`——否则上一条对"根本画不出 `·` 的实现"同样通过。
    expect((textFlow(render(MANAGER)).match(/·/g) ?? []).length).toBe(2)
  })

  test('🔴 manager 整体缺席：只有一个 `·`（web 那个），且只渲染一行', () => {
    const markup = render(null)
    const flow = textFlow(markup)
    expect(flow).toBe('web0.14.1·a1b2c3d')
    expect((flow.match(/·/g) ?? []).length).toBe(1)
    // 只有一行 —— 只出现一次"行容器"的开头结构。
    expect([...markup.matchAll(/class="flex items-baseline whitespace-nowrap/g)].length).toBe(1)
  })

  test('🔴 段间间距也由 margin 提供：manager 存在时 web 行带 mt-0.5，manager 缺席时不带', () => {
    const withManager = render(MANAGER)
    const rowsWithManager = [...withManager.matchAll(/<span class="flex items-baseline whitespace-nowrap ?([^"]*)">/g)]
    expect(rowsWithManager.length, 'manager 存在时应有两行').toBe(2)
    // 第一行（manager）不带 mt-0.5，第二行（web）带——它是"上一行已经存在"这件事的唯一来源。
    expect(rowsWithManager[0]?.[1] ?? '').not.toContain('mt-0.5')
    expect(rowsWithManager[1]?.[1] ?? '').toContain('mt-0.5')

    const withoutManager = render(null)
    const rowsWithoutManager = [...withoutManager.matchAll(/<span class="flex items-baseline whitespace-nowrap ?([^"]*)">/g)]
    expect(rowsWithoutManager.length, 'manager 缺席时只有一行').toBe(1)
    expect(
      rowsWithoutManager[0]?.[1] ?? '',
      'manager 缺席时唯一的那一行不该带着一个指向"上一行"的顶部留白',
    ).not.toContain('mt-0.5')
  })

  test('🔴 manager 缺席时不留左留白：文本流直接以 "web" 开头，不存在占位/空行结构', () => {
    const markup = render(null)
    expect(textFlow(markup).startsWith('web'), '不应该有任何抢在 web 前面的空白或占位内容').toBe(true)
    // 与"manager 存在"的结构对比：只多一整行，不是多一段留白。
    const withManagerRowCount = [...render(MANAGER).matchAll(/class="flex items-baseline whitespace-nowrap/g)].length
    const withoutManagerRowCount = [...markup.matchAll(/class="flex items-baseline whitespace-nowrap/g)].length
    expect(withManagerRowCount - withoutManagerRowCount).toBe(1)
  })

  test('🔴 根元素是可折行的 flex 容器（12rem 侧边栏折不成两行就是横向溢出，这里只能测结构，测不出真实是否溢出）', () => {
    const markup = render(MANAGER)
    expect(markup).toMatch(/^<span class="inline-flex flex-col items-start">/)
  })
})
