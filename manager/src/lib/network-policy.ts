// manager/src/lib/network-policy.ts
//
// D 档 T09：集中 operation policy（13-02 §4.3）。workspace/job capability 各自允许哪些
// data-plane operation，是单一真相源——workspace 签发和 job 签发都查这里，不各写一份。
//
// 规则（§4.3）：请求集合不是 allowed 子集 ⇒ 整次 403，**不静默删掉越界项**——客户端必须知道
// 自己申请失败，不接受「部分授权但调用方以为全有」。

import type { JobStatus } from '../../schema/common.ts'
import type { DataOperation } from '../../schema/network.ts'
import { ApiError } from './errors.ts'

/** workspace capability 允许的 operation：同步 + git 读路径 + reserve（不含 logs/artifact/proxy）。
 *  reserve 是 T21e 从 job 级迁过来的——它本就是「冻结 workspace 某 manifest 版本」的 workspace
 *  语义（runner 侧 dispatch 用 check_project 鉴权、不查 job secret），跟 sync 同一层。 */
export const WORKSPACE_OPERATIONS: ReadonlySet<DataOperation> = new Set([
  'sync.workspace-init',
  'sync.manifest-version',
  'sync.manifest',
  'sync.changeset',
  'sync.full',
  'git.refs',
  'git.bundle',
  'git.base',
  'workspace.reserve',
])

// job 的 leased/syncing 状态允许的同步子集，当前与 workspace cap 的 allowed 集合完全一致——
// 但语义上分属两个用途（workspace cap 的 allowed vs 状态机里「同步阶段」的 op 子集），将来
// 可能分叉（如 job 侧去掉 git.* 只留 sync.*）。先引用同一实例避免「内容相同但改一处漏一处」，
// 真要分叉时再拆成独立 Set。
const WORKSPACE_SYNC_OPS: ReadonlySet<DataOperation> = WORKSPACE_OPERATIONS

/** 每个 job 状态允许的 operation（§4.3）。waiting 为空——job 还没分配 runner，不发 capability。 */
export const JOB_STATE_OPERATIONS: Readonly<Record<JobStatus, ReadonlySet<DataOperation>>> = {
  waiting: new Set(),
  leased: new Set(WORKSPACE_SYNC_OPS),
  syncing: new Set(WORKSPACE_SYNC_OPS),
  ready: new Set(['job.logs']),
  queued: new Set(['job.logs']),
  assigned: new Set(['job.logs', 'proxy.tcp']),
  running: new Set(['job.logs', 'proxy.tcp']),
  succeeded: new Set(['job.logs', 'job.artifact', 'job.sync-files']),
  failed: new Set(['job.logs', 'job.sync-files']),
  expired: new Set(['job.logs']),
  canceled: new Set(['job.logs', 'job.sync-files']),
}

/**
 * 校验 requested 是 allowed 的子集。越界 → 抛 OPERATION_FORBIDDEN（403，整次拒绝），
 * 不静默删掉越界项。返回 requested 本身（调用方据此签发）。
 */
export function authorizeRequestedOperations(
  requested: DataOperation[],
  allowed: ReadonlySet<DataOperation>,
): DataOperation[] {
  const forbidden = requested.filter((op) => !allowed.has(op))
  if (forbidden.length > 0) {
    throw new ApiError('OPERATION_FORBIDDEN', `operation 越界: ${forbidden.join(', ')}`)
  }
  return requested
}

/** URL 规范化：iroh 的 `RelayUrl` Display 会补尾部斜杠（`http://relay:3340` → `http://relay:3340/`），
 *  而 manager 从 env 读的原始字符串没有——逐字符串比较会误报 INVALID_RELAY_URL（T20 实测）。
 *  用 WHATWG URL 规范化（`new URL(u).toString()`）把两边对齐；非法 URL 不规范化（原样返回，交给
 *  别处——relay URL 校验/relay_map 解析——去拒，这里不做 URL 合法性校验）。
 *  2026-08-28 起 export：relays 表入库（lib/relay-list.ts）与 409 占用判定也要同一套规范化——
 *  入库不规范化的话"删掉的 URL"和"上报的 URL"字面不等，占用判定会静默漏判。 */
export function normalizeRelayUrl(url: string): string {
  try {
    return new URL(url).toString()
  } catch {
    return url
  }
}

/** runner 上报的 relayUrls 必须属于 Manager 当前发布的 Relay 列表（13-02 §6.3），避免 runner
 *  把 client 引到非 Forge Relay。reported ⊆ allowed 即通过（相同集合也是子集）。比较前两边都做
 *  URL 规范化，对齐 iroh RelayUrl Display 的尾部斜杠。 */
export function sameRelaySetOrSubset(reported: string[], allowed: string[]): boolean {
  const normalizedAllowed = new Set(allowed.map(normalizeRelayUrl))
  return reported.every((url) => normalizedAllowed.has(normalizeRelayUrl(url)))
}
