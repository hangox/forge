// manager/web/src/lib/build-info.test.ts
//
// 只测纯函数 `readBuildInfo`。**不测 `WEB_BUILD_INFO` 常量**——它的值是
// `readBuildInfo(import.meta.env)` 的求值结果，取决于跑这次测试的那台机器/那次 `vitest run`
// 有没有恰好设了 `VITE_FORGE_WEB_VERSION`，不是这个文件能控制的输入，断言它等于什么都只是
// 在断言当前 shell 环境，不构成测试。

import { describe, expect, it } from 'vitest'
import { WEB_BUILD_INFO_FALLBACK, readBuildInfo } from './build-info'

describe('readBuildInfo：version/commit 各自独立判定，缺失就套兜底值', () => {
  it('两个都在 ⇒ 原样返回', () => {
    expect(readBuildInfo({ VITE_FORGE_WEB_VERSION: '0.14.1', VITE_FORGE_WEB_COMMIT: 'a1b2c3d' })).toEqual({
      version: '0.14.1',
      commit: 'a1b2c3d',
    })
  })

  it('两个都缺（对象里根本没有这两个键）⇒ 两个都用兜底值', () => {
    expect(readBuildInfo({})).toEqual(WEB_BUILD_INFO_FALLBACK)
  })

  it('两个都是空串 ⇒ 两个都按"没注入"处理，套兜底值', () => {
    expect(readBuildInfo({ VITE_FORGE_WEB_VERSION: '', VITE_FORGE_WEB_COMMIT: '' })).toEqual(
      WEB_BUILD_INFO_FALLBACK,
    )
  })

  it('两个都是纯空白（`${CI_COMMIT_TAG#v}` 在某些 shell 下可能留下的形态）⇒ 套兜底值', () => {
    expect(readBuildInfo({ VITE_FORGE_WEB_VERSION: '   ', VITE_FORGE_WEB_COMMIT: '\t\n' })).toEqual(
      WEB_BUILD_INFO_FALLBACK,
    )
  })

  it('两个都不是字符串（`import.meta.env` 理论上不会出现，但函数不能假设调用方守规矩）⇒ 套兜底值', () => {
    expect(
      readBuildInfo({ VITE_FORGE_WEB_VERSION: 123, VITE_FORGE_WEB_COMMIT: null }),
    ).toEqual(WEB_BUILD_INFO_FALLBACK)
  })

  it('只有 version ⇒ version 用真实值，commit 单独套兜底值（不会因为"半个没注入"打回全兜底）', () => {
    expect(readBuildInfo({ VITE_FORGE_WEB_VERSION: '0.14.1' })).toEqual({
      version: '0.14.1',
      commit: WEB_BUILD_INFO_FALLBACK.commit,
    })
  })

  it('只有 commit ⇒ commit 用真实值，version 单独套兜底值（镜像对称）', () => {
    expect(readBuildInfo({ VITE_FORGE_WEB_COMMIT: 'a1b2c3d' })).toEqual({
      version: WEB_BUILD_INFO_FALLBACK.version,
      commit: 'a1b2c3d',
    })
  })

  it('前后有多余空白的合法值 ⇒ trim 之后使用，不原样保留空白', () => {
    expect(readBuildInfo({ VITE_FORGE_WEB_VERSION: '  0.14.1  ', VITE_FORGE_WEB_COMMIT: ' a1b2c3d ' })).toEqual({
      version: '0.14.1',
      commit: 'a1b2c3d',
    })
  })
})
