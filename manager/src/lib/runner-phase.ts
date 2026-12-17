// manager/src/lib/runner-phase.ts
//
// runner 上报的 phase 字符串在落库前的归一化：值域已在 schema 层放宽为 z.string()
// （见 schema/common.ts::runnerPhaseInput 的注释），这里是唯一做值域判断的地方。
// 认识的值原样返回；不认识的值记一条 info 日志（带原始值 + 来源）后归一化为 null，
// 不让"合法的新值"（滚动升级混部期）和"真正的错误值"（如 typo）在日志里长得一样——
// 前者是预期内现象，用 info 不用 warn，避免制造"平时就有告警"的噪音掩盖真正的异常。

import { runnerPhase, type RunnerPhase } from '../../schema/common.ts'

export function normalizeRunnerPhase(raw: string | undefined, context: string): RunnerPhase | null {
  if (raw === undefined) return null
  const parsed = runnerPhase.safeParse(raw)
  if (parsed.success) return parsed.data
  console.info(`[runner-phase] 未知 phase 值 "${raw}"（来源: ${context}）——已按 null 落库，不影响主流程`)
  return null
}
