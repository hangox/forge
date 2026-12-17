// manager/schema/__tests__/client-release-platform-parity.test.ts
//
// 钉住一条**在此之前只靠人记**的约定：`schema/api.ts` 里的平台枚举，与
// `src/lib/client-release-store.ts` 的 `KNOWN_CLIENT_RELEASE_PLATFORMS` 必须逐字一致。
//
// 【为什么需要它】schema/api.ts:1220 的注释**自己写着**「与 src/lib/client-release-store.ts
// 的常量是**两份拷贝**，两处必须同时改」—— 而在加这条测试之前，**没有任何东西会在只改一处时响**。
//
// 【为什么不能用 import 消掉这份拷贝】同一段注释给了理由：那条链会把 `node:crypto` /
// `node:fs` 拖进 `schema/`，而 `schema/` 经 `@schema` 别名进浏览器包。⇒ **拷贝是有意的**，
// 所以守卫只能是测试。这个文件正是那个"只能由测试来守"的位置。
//
// 【它防的形态】2026-09-12 那次 aarch64 发布卡住的根因是「代码对但没部署」，**不是这条**。
// 但那次排查绕了一大圈，因为现象是 413 —— **看起来像凭据问题**。
// 只改一处的话两侧都会响（只改 store ⇒ z.enum 挡住 ⇒ 400；只改 api.ts ⇒ 5MB 白名单不含
// ⇒ 413），也就是说**不会静默失效**；真正贵的是"响了但把人指错方向"。
// 这条的价值就是把那种"响了但指错方向"变成"响了且指对方向"。

import { describe, expect, test } from 'vitest'
import { clientReleaseAssetMeta } from '../api.ts'
import {
  KNOWN_CLIENT_RELEASE_PLATFORMS,
  REQUIRED_CLIENT_RELEASE_PLATFORMS,
} from '../../src/lib/client-release-store.ts'

describe('平台枚举的两份拷贝必须一致', () => {
  test('🔴 schema/api.ts 的 z.enum 与 KNOWN_CLIENT_RELEASE_PLATFORMS 逐个相同（含顺序）', () => {
    const fromSchema = [...clientReleaseAssetMeta.shape.platform.options]
    console.log('原始事实: schema 侧 =', JSON.stringify(fromSchema))
    console.log('原始事实: store  侧 =', JSON.stringify([...KNOWN_CLIENT_RELEASE_PLATFORMS]))
    // 比数组而不比集合：顺序也是"两份拷贝一致"的一部分（种子导入与遍历顺序会跟着它走）
    expect(fromSchema).toEqual([...KNOWN_CLIENT_RELEASE_PLATFORMS])
  })

  test('🔴 五个平台名在两侧都逐个出现（不是只比长度或只比首元素）', () => {
    const fromSchema = [...clientReleaseAssetMeta.shape.platform.options]
    const fromStore = [...KNOWN_CLIENT_RELEASE_PLATFORMS]
    for (const p of ['macos-arm64', 'linux-x86_64', 'linux-aarch64', 'windows-x86_64', 'macos-x86_64']) {
      expect(fromSchema, `schema 侧缺 ${p}`).toContain(p)
      expect(fromStore, `store 侧缺 ${p}`).toContain(p)
    }
  })

  test('🔴 KNOWN 恰好 = REQUIRED + linux-aarch64 + windows-x86_64 + macos-x86_64（新平台只能显式加进 KNOWN，不能顺手改 REQUIRED）', () => {
    // 钉住"新增平台时动的是哪一半"：REQUIRED 一变，"历史两平台版本"就会永远判成不齐
    // ——那一侧有 client-releases.test.ts:187 的回归用例守着，这里从另一头再钉一次。
    //
    // 2026-09-14：`windows-x86_64`（docs/design/34 §4.4）与 `linux-aarch64` 走的是**同一条**规矩
    // ——只进 KNOWN。2026-12-01 加的 `macos-x86_64` 同理：老 release 里本来就没有它们的包，
    // 把它们提进 REQUIRED 会让那些版本在 finalize/activate/restore 与启动期种子导入里全被判成
    // `RELEASE_INCOMPLETE`，而种子导入失败按 24 §5.3/§5.5 不降级 ⇒ **manager 起不来**。
    expect([...KNOWN_CLIENT_RELEASE_PLATFORMS]).toEqual([
      ...REQUIRED_CLIENT_RELEASE_PLATFORMS,
      'linux-aarch64',
      'windows-x86_64',
      'macos-x86_64',
    ])
  })
})
