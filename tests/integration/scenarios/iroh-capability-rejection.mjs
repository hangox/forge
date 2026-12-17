#!/usr/bin/env node
// T20 场景：iroh-capability-rejection（13-06 §5.5 negative capability matrix）——标注占位，不做端到端断言。
//
// 分档结论（team-lead 批准）：本场景**复用 T13 单元测试**，端到端留后续，不重造。
//
// 为什么端到端留后续：
//   - negative matrix（wrong signature / wrong client·runner EndpointId / wrong job / wrong project /
//     missing op / workspace cap asks artifact / expired / notBefore future / unknown kid）已在
//     T13 runner capability verifier 用 8 个反证单测覆盖（`crates/forge-runner` verifier 测试），
//     拒绝逻辑的 code 与副作用在单测层已验。
//   - 端到端跑这套 matrix 需要「伪造 capability 的 client 测试入口」——正常 `forge` CLI 只会从
//     manager 领到合法 capability，不会发出错 signature / 错 EndpointId / 错 op 的 SessionOpen；
//     要端到端覆盖得给 client 加一个测试专用的「注入错误 capability」开关（等价于 13-06 §5.5
//     表驱动 + 13-06 §六 的 `iroh-block-direct` 那类故障注入脚本之于 direct）。这个入口 T19 没做，
//     属于下一批，不是本场景硬凑一个假客户端能替代的（假客户端只测「manager 拒签」，测不到
//     「runner verifier 按 matrix 拒」这条真正的数据面拒绝路径）。
//   - 因此：T13 单测 = 已覆盖（verifier 拒绝逻辑）；端到端 = 留后续（需伪造 capability 入口）。
//
// 落地后（后续批次）补完整步骤，表驱动跑 13-06 §5.5 的每个 case，每项断言：
//   - Relay 层还是 session 层拒绝；
//   - 对应 DataErrorCode（CapabilityWrongClient / CapabilityWrongJob / OperationForbidden /
//     CapabilityNotYetValid / CapabilityExpired / CapabilityUnknownKey …）；
//   - 无 workspace/log/artifact 副作用；
//   - Manager 审计日志无 token 全文。

console.log('⏳ iroh-capability-rejection：negative matrix 已由 T13 单测覆盖；端到端需「伪造 capability 的 client 测试入口」（T19 未做），留后续')
process.exit(0)
