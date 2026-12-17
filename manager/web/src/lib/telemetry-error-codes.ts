// manager/web/src/lib/telemetry-error-codes.ts
//
// unsupported 诊断的三个 errorCode → 下一步该做什么（T7 裁决③：三码各自对应的下一步
// 动作完全不同，合并成一个灰格子会让 T5 全部坚持"三码不合并"的努力白做）。加上第四个
// ——`NO_RECENT_REPORT`，manager 自己根据 `staleAfterMs` 判定的"陈旧"，不是 wire 上报的
// （见 `api-runner-telemetry.ts` 的 `NO_RECENT_REPORT_ERROR_CODE`），走同一张字典、同一条
// 渲染路径，不为它发明第二种"非 ok"展示形态。
//
// 🔴 §㉞：最危险的不是界面什么都不说，是说了但说错——照着错指引去做，失败后还怀疑是自己
// 的问题。四条文案因此各自写清楚"要去哪台机器/改哪个文件"，不是含糊的"检查配置"。
//
// 权威定义：前三个在 Rust 侧（crates/forge-runner/src/telemetry/mod.rs 的
// SCOPE_NOT_VERIFIED / UNKNOWN_SCOPE / DEFINITION_REVISION_UNSUPPORTED 三个常量）——这里
// 只是字符串字面量的展示层映射，不是第二个协议定义；改 Rust 那边的常量值必须同步这里的
// key。第四个（`NO_RECENT_REPORT`）权威定义在 manager 侧
// `api-runner-telemetry.ts` 的 `NO_RECENT_REPORT_ERROR_CODE` 常量。

export interface TelemetryErrorCodeInfo {
  /** 一句话人话解释：这个诊断码意味着什么。 */
  readonly summary: string
  /** 下一步该做什么——要具体到"去哪、改什么"，不是"检查一下配置"这类空话。 */
  readonly nextAction: string
}

export const TELEMETRY_ERROR_CODE_INFO: Record<string, TelemetryErrorCodeInfo> = {
  SCOPE_NOT_VERIFIED: {
    summary: '这台机器还没配置这个信号的采集视角（scope）',
    nextAction: '上这台机器跑 T0.1 探针，把结果填进 runner.toml 的 [telemetry] 段（cpu_scope / memory_scope）',
  },
  UNKNOWN_SCOPE: {
    summary: '这台机器报的 scope 值，manager 的 registry 不认识',
    nextAction: '检查 registry（telemetry-registry.ts）里这个 definition 的 legalScopes 是否需要补充，或核对 runner 配置里的拼写',
  },
  DEFINITION_REVISION_UNSUPPORTED: {
    summary: '这台 runner 的版本理解不了 manager 下发的这个信号口径（definitionRevision 对不上）',
    nextAction: '升级这台机器上的 forge-runner 二进制到理解当前 definitionRevision 的版本',
  },
  NO_RECENT_REPORT: {
    summary: '这个信号已经超过有效期（staleAfterMs）没有刷新，画面上的数值不代表当前状态',
    nextAction: '检查这台 runner 是否还在正常上报——进程是否还活着、网络是否正常、心跳是否新鲜',
  },
}

/** 兜底：未知/未来才会出现的诊断码（如 wire 层放行的 `UNKNOWN_STATUS:xxx`）——
 * 不装作认识它，但也不能留一个空白格（T7 裁决④「页面上不要出现空白格」同样适用于这里）。 */
export const UNKNOWN_TELEMETRY_ERROR_CODE_INFO: TelemetryErrorCodeInfo = {
  summary: '未知诊断码——可能是一个更新的 runner 版本报了 manager 还不认识的状态',
  nextAction: '检查 manager/runner 版本是否匹配；如果持续出现，需要给这个诊断码补一条展示规则',
}

export function telemetryErrorCodeInfo(errorCode: string | undefined): TelemetryErrorCodeInfo {
  if (errorCode === undefined) {
    return { summary: '没有附带诊断码', nextAction: '这本身就是异常——非 ok 状态理论上应该总是带 errorCode，值得单独排查' }
  }
  return TELEMETRY_ERROR_CODE_INFO[errorCode] ?? UNKNOWN_TELEMETRY_ERROR_CODE_INFO
}
