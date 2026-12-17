// manager/web/src/lib/virtual-log-list.test.ts
//
// 布局测试只验证可变行高、二分范围和稳定锚点；不把 DOM 节点数误当成实际 render 次数。

import { describe, expect, test } from 'vitest'
import { buildOffsets, didTailChange, firstVisibleAnchor, getVirtualRange, rowOffset, scrollTopForAnchor } from './virtual-log-list.ts'

const ids = ['a', 'b', 'c', 'd']
const heights = new Map([
  ['a', 20],
  ['b', 40],
  ['c', 60],
  ['d', 80],
])

describe('buildOffsets / getVirtualRange', () => {
  test('按实测行高生成前缀高度，未测行使用正的估算值', () => {
    expect(buildOffsets(['a', 'unknown', 'c'], heights, 24)).toEqual([0, 20, 44, 104])
  })

  test('可变行高下按视口计算范围并保留 overscan', () => {
    const result = getVirtualRange({
      ids,
      heights,
      scrollTop: 25,
      viewportHeight: 61,
      overscan: 0,
    })

    expect(result.totalHeight).toBe(200)
    expect(result.start).toBe(1)
    expect(result.end).toBe(3)
    expect(result.top).toBe(20)
    expect(result.bottom).toBe(120)
  })

  test('overscan 不会越过数组边界，空列表返回空范围', () => {
    expect(getVirtualRange({ ids, heights, scrollTop: 0, viewportHeight: 100, overscan: 99 })).toMatchObject({ start: 0, end: 4 })
    expect(getVirtualRange({ ids: [], scrollTop: 0, viewportHeight: 100 })).toEqual({ start: 0, end: 0, totalHeight: 0, top: 0, bottom: 0 })
  })
})

describe('firstVisibleAnchor / scrollTopForAnchor', () => {
  test('上方行首次测量变高时，按首个可见 stable id + 像素偏移恢复', () => {
    const ids = ['a', 'b', 'c']
    const before = buildOffsets(ids, new Map(), 24)
    const anchor = firstVisibleAnchor(ids, before, 30)
    expect(anchor).toEqual({ id: 'b', top: -6 })

    const after = buildOffsets(ids, new Map([['a', 96]]), 24)
    const restored = scrollTopForAnchor({ ids, anchorId: anchor!.id, anchorOffset: anchor!.top, heights: new Map([['a', 96]]) })
    expect(restored).toBe(102)
    expect(after[1] - anchor!.top).toBe(102)
  })

  test('prepend 与普通 ResizeObserver 测量使用同一锚点公式', () => {
    const ids = ['older', 'a', 'b']
    const heights = new Map([['older', 72], ['a', 24], ['b', 24]])
    expect(firstVisibleAnchor(ids, buildOffsets(ids, heights), 80)).toEqual({ id: 'a', top: -8 })
    expect(scrollTopForAnchor({ ids, anchorId: 'a', anchorOffset: -8, heights })).toBe(80)
  })

  test('锚点被窗口裁掉时不猜总高度', () => {
    expect(scrollTopForAnchor({ ids: ['x'], anchorId: 'missing', anchorOffset: 0 })).toBeNull()
  })
})

describe('scrollTopForAnchor（历史 prepend）', () => {
  test('历史 prepend 后按稳定行 id 恢复原来的像素偏移', () => {
    const nextIds = ['older-1', 'older-2', 'a', 'b', 'c', 'd']
    const nextHeights = new Map([...heights, ['older-1', 30], ['older-2', 50]])
    // a 在新列表的 offset=80；原来 viewport 中 a 的顶端是 12px。
    expect(rowOffset(nextIds, 'a', nextHeights)).toBe(80)
    expect(scrollTopForAnchor({ ids: nextIds, anchorId: 'a', anchorOffset: 12, heights: nextHeights })).toBe(68)
  })
})

test('尾行身份变化是贴底信号，长度变化不是必要条件', () => {
  expect(didTailChange('g:3', 'g:4')).toBe(true)
  expect(didTailChange('g:3', 'g:3')).toBe(false)
})
