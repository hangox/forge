// manager/src/__tests__/telemetry-cross-language-constants.test.ts
//
// **`AWAITING_FIRST_REPORT_WINDOW_MS`（TS，api-runner-telemetry.ts）必须 ≥
// `UNSUPPORTED_REEMIT_INTERVAL`（Rust，collector.rs）——这条约束今天只靠一条注释拴着。**
//
// 【为什么这是个真实风险，不是吹毛求疵】（reviewer 2026-09-10 复核 T7 时指出）：
// 这跟 `SAMPLE_BUFFER_CAPACITY >= TELEMETRY_MAX_SAMPLES_PER_BATCH` 是同一个形状——两个
// 手写常量、跨语言、靠 `≥` 约束、只有一条注释拴着——而那一对已经被 `build.rs` 现场生成解决
// 掉了。这一对没有走同样的路，理由见文件头的落点判断（下面「(a) vs (b)」那一段）。
//
// 【判据（§㊽）】假设改 Rust 那个间隔的人完全不知道这条纪律，他还会不会犯这个错？
// **会**——他在改一个 Rust 文件，不会去读一个 TS 路由文件的注释。⇒ 注释是"下次注意"，
// 不是机制。
//
// 【失效方向很难看（§㉞）】Rust 间隔改大到超过 TS 窗口 ⇒ 页面在 runner 本来就还没到重发
// 时间的窗口里显示 `missing` ⇒ 告诉运维"信号缺失，去查"，而什么都没坏——不是界面什么都
// 不说，是说了但说错。
//
// 【(a) 放进 schema、Rust 用 build.rs 现场生成 vs (b) 一条读两侧源码抠数字的测试——选了 (b)】
// (a) 这条约束目前完全不是任何 wire 字段的一部分——`UNSUPPORTED_REEMIT_INTERVAL` 是 runner
// 内部"多久重新公告一次诊断"的私有决定，`AWAITING_FIRST_REPORT_WINDOW_MS` 是 manager 内部
// "多久判一次没等到"的私有决定，两者都不出现在任何一条 wire 消息里，不像 `MAX_TELEMETRY_
// AGE_MS` 本来就是 `ageMs` 字段的 wire 校验上限。把它塞进 `schema/_protocol.json` 会把一个
// 纯粹的内部实现细节提升成协议的一部分，且会动 `control_protocol_digest`——T5 复核 J-2 时
// 已经因为同一类"改常量顺带动了 digest"被要求走认领流程（team-lead 原话："别自己改常量"）。
// (b) 不改协议、不动 digest，代价是"文本解析可能会坏"——所以这条测试**必须自证判别力**：
//   ① 抠不到 Rust 那个数字必须**报错**，不能当成"没问题"悄悄放行（下面 `probe` 那条测试）；
//   ② mutation 已实测验证过（把 Rust 端的值改大到超过 TS 窗口，测试变红；改坏抠取用的正则，
//      probe 测试变红）——过程记在提交信息里，不在这里重复贴 diff。

import { readFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { describe, expect, test } from 'vitest'
import { AWAITING_FIRST_REPORT_WINDOW_MS } from '../routes/api-runner-telemetry.ts'

const RUST_COLLECTOR_PATH = join(
  dirname(fileURLToPath(import.meta.url)),
  '../../../crates/forge-runner/src/telemetry/collector.rs',
)

/**
 * 从 Rust 源码里抠出 `UNSUPPORTED_REEMIT_INTERVAL` 的秒数——只认这一种精确写法
 * （`const UNSUPPORTED_REEMIT_INTERVAL: Duration = Duration::from_secs(<数字>);`）。
 * 抠不到**必须抛错**，不能返回一个"看起来安全"的默认值——那正是本文件想防的"抠法本身
 * 悄悄坏掉、测试从此永远通过"。抛错信息里写清楚去改哪个正则，不让下一个人干瞪眼。
 */
function extractRustReemitIntervalSeconds(): number {
  const text = readFileSync(RUST_COLLECTOR_PATH, 'utf8')
  const match = text.match(/const UNSUPPORTED_REEMIT_INTERVAL: Duration = Duration::from_secs\((\d+)\);/)
  if (!match) {
    throw new Error(
      `在 ${RUST_COLLECTOR_PATH} 里没找到 "const UNSUPPORTED_REEMIT_INTERVAL: Duration = Duration::from_secs(<N>);" ` +
        `这行——要么这个常量被改名/改写法了（需要同步更新本文件的正则），要么文件路径本身失效了。` +
        `不能假装抠到了一个值就放行。`,
    )
  }
  return Number(match[1])
}

describe('AWAITING_FIRST_REPORT_WINDOW_MS >= UNSUPPORTED_REEMIT_INTERVAL（跨语言常量同步）', () => {
  test('探针自证：抠取函数今天确实能读到 Rust 那个常量的真实值（不是抛错后被 catch 掉冒充成功）', () => {
    // 断言的是一个具体数值，不是"抠取没抛错"——防止有人把 catch 兜底成默认值糊弄过去。
    expect(extractRustReemitIntervalSeconds()).toBe(300)
  })

  test('TS 窗口必须 ≥ Rust 重发间隔——否则页面会在诊断本该到达之前就误判 missing', () => {
    const rustIntervalMs = extractRustReemitIntervalSeconds() * 1_000
    expect(AWAITING_FIRST_REPORT_WINDOW_MS).toBeGreaterThanOrEqual(rustIntervalMs)
  })
})
