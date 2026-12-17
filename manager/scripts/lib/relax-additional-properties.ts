// manager/scripts/lib/relax-additional-properties.ts
//
// #84（deny_unknown_fields 放宽）的 schema 后处理，被 generate-schema.ts 和
// schema/__tests__/generated-clean.test.ts 共用——生成和漂移检测必须走同一个变换，否则检测会
// 把「放宽后的产物」误判成「与 zod 不一致」。
//
// zod 对象默认严格，zodToJsonSchema 给每个 object 节点生成 `additionalProperties: false`，
// typify 据此在 Rust 侧生成 `#[serde(deny_unknown_fields)]`——这正是 #58 原始事故的根因
// （manager 加一个可选字段，旧 runner 因严格 DTO 拒绝整个 JobSpec）。放宽后 typify 不再生成
// deny，旧端自然忽略新增字段，让「不 bump revision 的兼容性 schema 改动」真正向前兼容。
//
// ⚠️ 必须「删除」`additionalProperties: false` 键，而不是改成 `true`：改 `true` 会让 typify
// 的 internally-tagged enum 检测（`maybe_internally_tagged_enum`）走进 `unreachable!()`，
// 把 `image.source` 这类判别联合从 `#[serde(tag = "source")]` 退化成 `#[serde(untagged)]`，
// 改变线上 JSON 的 wire 格式。删键后 typify 走到 `None => 宽松` 分支，enum 的 tag 结构保留。
// `additionalProperties: {...}`（z.record 的 map 类型）不是 false，本函数原样保留。
// 🔴 **这个变换是"给响应 DTO 加 optional 字段永远安全"的唯一保证**（2026-09-03 补，起因是
// 三个人先后把这件事的原因找错了地方）。删掉它、绕过它、或者把它从 `generate-schema.ts` 里
// 摘掉，会让**所有** Rust 侧 DTO 重新变成 `#[serde(deny_unknown_fields)]`，于是"manager 多发
// 一个字段"从安全变成破坏性变更（旧 client/runner 拒绝整个 DTO）——**而这个变化在 TS 侧不会
// 报任何错**，要到旧端反序列化时才炸。
//
// ⚠️ **两道守卫各自漏掉什么，别记成"有测试守着所以没事"**：
//   `schema/__tests__/generated-clean.test.ts` 现场重新生成再逐字节比对 ⇒ 抓得住"只从
//     `generate-schema.ts` 里摘掉、忘了同步测试"；**抓不住**"两边一起摘掉"（那时两侧一致，
//     测试照样绿，只体现为 `schema/*.json` 一片莫名的 diff）。
//   `schema/__tests__/protocol-coverage.test.ts` 的 digest 断言是对**文件内容**取的 sha256
//     ⇒ 两边一起摘掉时，14 个 runner control schema 的内容会变、baseline digest 会变、那条
//     硬编码 digest 断言会红。**但它只覆盖 control 那 14 个**——`BuildSnapshot` /
//     `ListBuildsResponse` 这类面向 client 的响应 DTO 不在 digest 里，不会被它拦住。
//
// ⇒ 判断"现在到底有没有 deny"时：**看 `schema/*.json` 里有没有 `additionalProperties: false`
//   （应为 0 处），别去 grep `target/debug/build/forge-proto-*/out` 的产物**——那里同时躺着
//   多个年代的输出（2026-09-03 实测 29 个目录：新批 0 处、旧批 132 处），挑到哪个算哪个，
//   **两种相反的答案都长得像实测**。
export function relaxAdditionalProperties(node: unknown): unknown {
  if (Array.isArray(node)) return node.map(relaxAdditionalProperties)
  if (node && typeof node === 'object') {
    const result: Record<string, unknown> = {}
    for (const [key, value] of Object.entries(node as Record<string, unknown>)) {
      if (key === 'additionalProperties' && value === false) continue // 删掉 strict 标记
      result[key] = relaxAdditionalProperties(value)
    }
    return result
  }
  return node
}
