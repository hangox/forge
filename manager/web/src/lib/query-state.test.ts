// manager/web/src/lib/query-state.test.ts
//
// 批次 0.5 ①②的判别力所在：**每条断言都同时钉住"该出现哪个状态"和"不该出现哪个"**。
// 只断言"出现了加载失败"的话，"永远显示加载失败"这个更笨的实现也能过（§㊸）。

import { describe, expect, test } from 'vitest'
import { classifyEntityDetailState, classifyJobDetailState, classifyListState } from './query-state.ts'

describe('classifyListState', () => {
  test('🔴 请求失败 + 0 条 ⇒ error，不是 empty（缺陷 ② 的根因）', () => {
    // 反证：把 error 判定挪到 empty 之后（或删掉），这条会变成 'empty'——
    // 而那正是"500 被渲染成『没有匹配的构建』"。
    expect(classifyListState({ isLoading: false, error: new Error('boom'), itemCount: 0 })).toBe('error')
  })

  test('请求失败 + 有旧数据 ⇒ 仍是 error（不拿陈旧列表冒充成功）', () => {
    expect(classifyListState({ isLoading: false, error: new Error('boom'), itemCount: 7 })).toBe('error')
  })

  test('加载中优先于 error（react-query 重试期间两者可能同时为真）', () => {
    expect(classifyListState({ isLoading: true, error: new Error('boom'), itemCount: 0 })).toBe('loading')
  })

  test('无错 + 0 条 ⇒ empty（真的没有匹配的构建）', () => {
    expect(classifyListState({ isLoading: false, error: null, itemCount: 0 })).toBe('empty')
  })

  test('无错 + 有数据 ⇒ ready', () => {
    expect(classifyListState({ isLoading: false, error: null, itemCount: 3 })).toBe('ready')
  })

  test('error 为 undefined 与 null 等价（useQuery 两者都可能给）', () => {
    expect(classifyListState({ isLoading: false, error: undefined, itemCount: 0 })).toBe('empty')
  })
})

describe('classifyJobDetailState', () => {
  test('🔴 404 ⇒ not-found，不是 loading（缺陷 ① 的根因）', () => {
    // 反证：把 error 分支删掉（回到 `isLoading || !snapshot`），这条会变成 'loading'
    // ——那就是"永久停在加载中"。
    expect(
      classifyJobDetailState({ isLoading: false, error: new Error('404'), errorStatus: 404, hasSnapshot: false }),
    ).toBe('not-found')
  })

  test('🔴 500 ⇒ error，不是 not-found（"请求失败"不能说成"这个构建不存在"）', () => {
    expect(
      classifyJobDetailState({ isLoading: false, error: new Error('500'), errorStatus: 500, hasSnapshot: false }),
    ).toBe('error')
  })

  test('无 status 的失败（断网/非 ApiError）⇒ error，不是 not-found', () => {
    expect(
      classifyJobDetailState({ isLoading: false, error: new Error('network'), errorStatus: null, hasSnapshot: false }),
    ).toBe('error')
  })

  test('加载中优先于 error', () => {
    expect(
      classifyJobDetailState({ isLoading: true, error: new Error('404'), errorStatus: 404, hasSnapshot: false }),
    ).toBe('loading')
  })

  test('🔴 有快照但请求失败 ⇒ 仍然 error / not-found（不拿陈旧快照冒充成功）', () => {
    // 与 `classifyListState` 的「请求失败 + 有旧数据 ⇒ 仍是 error」**同源**：react-query 在
    // 后台刷新失败时 `error` 与 `data` 会**同时存在**，这时把页面渲染成 ready 就是
    // **拿陈旧数据冒充成功**——那正是本仓库反复栽的"说了但说错了"（§㉞）。
    //
    // ⚠️ 本条曾经写反过（2026-09-10 reviewer 抓到）：标题与注释声称"刻意让 error 与 snapshot
    // 同时存在"，实际传的却是 `error: null` ⇒ 对它自己声称测的那件事**零判别力**
    // （把 hasSnapshot 判定提到 error 之前，整套用例仍全绿）。现在两条断言都真的带上 error。
    expect(
      classifyJobDetailState({ isLoading: false, error: new Error('500'), errorStatus: 500, hasSnapshot: true }),
    ).toBe('error')
    expect(
      classifyJobDetailState({ isLoading: false, error: new Error('404'), errorStatus: 404, hasSnapshot: true }),
    ).toBe('not-found')
  })

  test('无错 + 有快照 ⇒ ready', () => {
    expect(
      classifyJobDetailState({ isLoading: false, error: null, errorStatus: null, hasSnapshot: true }),
    ).toBe('ready')
  })

  test('既不加载、也没错、也没数据 ⇒ error（不伪装成"加载中"）', () => {
    expect(
      classifyJobDetailState({ isLoading: false, error: null, errorStatus: null, hasSnapshot: false }),
    ).toBe('error')
  })
})

// ── classifyEntityDetailState：批次 2 实体深链接（docs/design/31）─────────────────
// /runners/:id、/projects/:id、/relays/:id 是「方案 A」——没有单实体 GET，"找不找得到"
// 靠调用方自己从列表里 find。这里钉住五态判定，尤其是 retired 只在 entity.retiredAt
// 非 null 时才成立、且 error 必须优先于"找到了/没找到"（同源 classifyJobDetailState 那条
// "曾经写反过"的教训——两条断言都要真的让 error 非空、entity 也真的给了值，不能只传
// error: null 冒充"测过这个组合"）。
describe('classifyEntityDetailState', () => {
  test('加载中优先于一切（哪怕同时带着 error 和 entity）', () => {
    expect(
      classifyEntityDetailState({ isLoading: true, error: new Error('boom'), entity: { retiredAt: null } }),
    ).toBe('loading')
  })

  test('🔴 请求失败 + 没找到 ⇒ error，不是 not-found', () => {
    expect(classifyEntityDetailState({ isLoading: false, error: new Error('500'), entity: undefined })).toBe('error')
  })

  test('🔴 请求失败 + 列表里其实找到了这条（后台刷新失败，entity 是陈旧数据）⇒ 仍然 error，不是 ready/retired', () => {
    // 与 classifyJobDetailState「有快照但请求失败」同源：react-query 后台刷新失败时
    // error 与上一次成功拿到的 entity 会同时存在，这时渲染成 ready 就是拿陈旧数据冒充成功。
    // 两条断言都真的传了非空 error + 有值的 entity，不是挂个名字就完事。
    expect(
      classifyEntityDetailState({ isLoading: false, error: new Error('500'), entity: { retiredAt: null } }),
    ).toBe('error')
    expect(
      classifyEntityDetailState({ isLoading: false, error: new Error('500'), entity: { retiredAt: 123 } }),
    ).toBe('error')
  })

  test('error 为 undefined 与 null 等价（useQuery 两者都可能给）', () => {
    expect(classifyEntityDetailState({ isLoading: false, error: undefined, entity: undefined })).toBe('not-found')
  })

  test('无错 + 没找到 ⇒ not-found', () => {
    expect(classifyEntityDetailState({ isLoading: false, error: null, entity: undefined })).toBe('not-found')
  })

  test('无错 + 找到了，retiredAt=null（project/relay 的调用方永远传这个值，没有退役概念时就是 null）⇒ ready', () => {
    expect(classifyEntityDetailState({ isLoading: false, error: null, entity: { retiredAt: null } })).toBe('ready')
  })

  test('🔴 无错 + 找到了，retiredAt 非 null ⇒ retired（软退役，不是 ready）', () => {
    expect(classifyEntityDetailState({ isLoading: false, error: null, entity: { retiredAt: 1_725_000_000_000 } })).toBe('retired')
  })

  test('retiredAt=0 也算"非 null"（理论上时间戳不会是 0，但判据不应该依赖这个假设——用 !== null/undefined 而不是真值判断）', () => {
    expect(classifyEntityDetailState({ isLoading: false, error: null, entity: { retiredAt: 0 } })).toBe('retired')
  })
})
