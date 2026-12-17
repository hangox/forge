// manager/src/lib/id.ts
//
// 全部 ID/凭据的生成点。reducer.ts 明确不生成任何 id（见其 handleSubmit 顶部注释：
// jobId 由调用方随事件传入），HTTP 层是唯一的调用方——本文件是这条规则唯一的落地处。
// 前缀与生成方式对齐 docs/manager/01-数据模型.md 各表注释 + 02-API设计.md 的示例值。

import { customAlphabet } from 'nanoid'

// common.ts 的 idWithPrefix 只接受 [A-Za-z0-9_-]，标准 nanoid 字母表已经是这个子集，
// 这里用 customAlphabet 显式声明，避免未来 nanoid 默认字母表变化导致协议校验对不上。
const ID_ALPHABET = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-'
const nanoid = customAlphabet(ID_ALPHABET, 21)

function idWithPrefix(prefix: string, len: number): string {
  return `${prefix}_${customAlphabet(ID_ALPHABET, len)()}`
}

export const newRunnerId = () => idWithPrefix('run', 12)
export const newJobId = () => idWithPrefix('job', 12)
export const newProjectId = () => idWithPrefix('prj', 12)
export const newTokenId = () => idWithPrefix('tok', 12)
export const newReservationId = () => idWithPrefix('rsv', 12)
export const newExecutionId = () => idWithPrefix('exe', 12)
// D 档 T07：Endpoint 绑定 challenge（13-01 §4.3 的 `nch_` 前缀）。
export const newNetworkChallengeId = () => idWithPrefix('nch', 12)
// D 档 T08：capability token 的 id（13-01 §4.1 的 `cap_` 前缀，12 字符）。
export const newCapabilityId = () => idWithPrefix('cap', 12)
// 客户端日志上传（POST /v1/reports）：一份上传包一个 id。
export const newReportId = () => idWithPrefix('rpt', 12)
// Relay 列表热更新（docs/manager/08 方案①a）：relays 表一行一个 relay。
export const newRelayId = () => idWithPrefix('rel', 12)
// Reports 同步清理（docs/design/19）：preview 冻结快照 / run 审计 / target 单条目标。
export const newCleanupPreviewId = () => idWithPrefix('rcp', 12)
export const newCleanupRunId = () => idWithPrefix('rcr', 12)
export const newCleanupTargetId = () => idWithPrefix('rct', 12)
// runner log-view / 诊断链路的请求关联 id（schema/network.ts::requestId）。
export const newRequestId = () => idWithPrefix('req', 12)
// Runner 告警与 Webhook 通知（docs/design/46）：目标与投递记录 id。
export const newWebhookTargetId = () => idWithPrefix('whk', 12)
export const newWebhookDeliveryId = () => idWithPrefix('whd', 12)
// 个人告警自助订阅与一次性验证令牌（docs/design/46 §7.4）。
export const newAlertSubscriptionId = () => idWithPrefix('sub', 12)
export const newSubscriptionToken = () => idWithPrefix('subt', 32)

// 凭据类：不受 idWithPrefix 的字符集约束（api.ts 里只校验 z.string().min(1)），
// 但沿用同一套字母表 + 前缀，保持风格一致、便于日志里肉眼分辨凭据类型。
export const newRunnerToken = () => idWithPrefix('fgr', 32)
export const newPageToken = () => idWithPrefix('fgv', 32)
export const newProjectToken = () => idWithPrefix('fgp', 32)
// CLI 发布凭据（docs/design/24 §6.5 改稿：走 tokens 表，不走 env）。`fgk` 是这个前缀空间里
// 唯一没被占用的三字母组合（fgr=runner / fgv=page / fgp=project），沿用同一套字母表，
// 让日志里一眼能分辨凭据类型。
export const newReleaseToken = () => idWithPrefix('fgk', 32)
export const newJobSecret = () => idWithPrefix('js', 32)

export { nanoid }
