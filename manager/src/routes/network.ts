// manager/src/routes/network.ts
//
// D 档 T09：network parameters 响应构造（13-02 §6.1）。挂在两个具体入口
// （/v1/devices/me/network-parameters、/v1/runners/me/network-parameters），不写一个接受
// "任意 token 类型"的新中间件——device/runner 各自的 network 路由文件里挂，这里只提供
// 共享的响应构造（避免重复代码，CLAUDE.md「重复代码抽到统一的地方引用」）。

import { DATA_PLANE_WIRE_VERSION } from '../../schema/protocol.ts'
import type { AppDeps } from '../deps.ts'
import { ApiError } from '../lib/errors.ts'
import { activeRelayUrls } from '../lib/relay-list.ts'

/** 构造 network parameters 响应（13-02 §6.1）。relayUrls 自 2026-08-28 起来自 relays 表
 * （docs/manager/08 方案①a：DB 为真相源，env 只是首次种子）——本函数在每个请求期被调，
 * 查一次表即热生效：POST/DELETE /api/relays 之后，client 的下一条命令、runner 的下一次
 * 参数拉取就拿到新列表，manager 不需要任何通知机制。 */
export function networkParameters(deps: AppDeps) {
  if (!deps.capabilitySigner) {
    throw new ApiError('CAPABILITY_KEY_UNAVAILABLE', 'capability 未配置（未启用 Iroh）')
  }
  return {
    dataPlaneWireVersion: DATA_PLANE_WIRE_VERSION,
    alpn: 'forge/data/1',
    relayUrls: activeRelayUrls(deps.db),
    relayAuthToken: deps.config.relayAccessBearerToken ?? null,
    capabilityKeys: deps.capabilitySigner.verificationKeys,
    endpointAddressTtlSeconds: deps.config.endpointAddressTtlSeconds ?? 120,
  }
}
