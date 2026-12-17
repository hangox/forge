// manager/src/lib/native-protocol.ts
//
// Native v2 的独立控制面协商。它故意不复用 lib/protocol.ts 的 Docker v1 headers/columns：native
// runner 缺失 v1 header 是正常的，绝不能因此把 v1 enforce 的候选池或错误分类污染成 unknown。

import { eq } from 'drizzle-orm'
import protocolManifest from '../../../schema/_protocol.json'
import type { Db } from '../db/client.ts'
import { runners } from '../db/schema.ts'
import { ApiError } from './errors.ts'
import { now } from './time.ts'

export const RUNNER_NATIVE_PROTOCOL_DIGEST_HEADER = 'X-Forge-Runner-Native-Control-Protocol-Digest'
export const RUNNER_NATIVE_PROTOCOL_REVISION_HEADER = 'X-Forge-Runner-Native-Control-Protocol-Revision'
export const RUNNER_NATIVE_PROTOCOL_MIN_PEER_REVISION_HEADER = 'X-Forge-Runner-Native-Control-Min-Peer-Revision'
export const MANAGER_NATIVE_PROTOCOL_DIGEST_HEADER = 'X-Forge-Manager-Native-Control-Protocol-Digest'
export const MANAGER_NATIVE_PROTOCOL_REVISION_HEADER = 'X-Forge-Manager-Native-Control-Protocol-Revision'
export const MANAGER_NATIVE_PROTOCOL_MIN_PEER_REVISION_HEADER = 'X-Forge-Manager-Native-Control-Min-Peer-Revision'

const nativeControl = (protocolManifest as typeof protocolManifest & {
  nativeControl: { revision: number; minPeerRevision: number; digest: string }
}).nativeControl

export const NATIVE_CONTROL_PROTOCOL = nativeControl

export interface ReportedNativeProtocol {
  digest: string | null
  revision: number | null
  minPeerRevision: number | null
}

function parseNonNegativeInt(raw: string | undefined): number | null {
  if (raw === undefined) return null
  const value = Number(raw)
  return Number.isInteger(value) && value >= 0 ? value : null
}

export function readNativeRunnerProtocol(getHeader: (name: string) => string | undefined): ReportedNativeProtocol {
  return {
    digest: getHeader(RUNNER_NATIVE_PROTOCOL_DIGEST_HEADER) ?? null,
    revision: parseNonNegativeInt(getHeader(RUNNER_NATIVE_PROTOCOL_REVISION_HEADER)),
    minPeerRevision: parseNonNegativeInt(getHeader(RUNNER_NATIVE_PROTOCOL_MIN_PEER_REVISION_HEADER)),
  }
}

export function isNativeProtocolCompatible(reported: ReportedNativeProtocol): boolean {
  return (
    reported.revision !== null &&
    reported.minPeerRevision !== null &&
    reported.revision >= nativeControl.minPeerRevision &&
    nativeControl.revision >= reported.minPeerRevision
  )
}

/** 缺版本或 revision 区间不交集均 fail-closed，不能让未知 native runner 执行受控 wrapper。 */
export function assertNativeProtocolCompatible(getHeader: (name: string) => string | undefined): ReportedNativeProtocol {
  const reported = readNativeRunnerProtocol(getHeader)
  if (!isNativeProtocolCompatible(reported)) throw new ApiError('NATIVE_PROTOCOL_INCOMPATIBLE')
  return reported
}

export function observeNativeRunnerProtocol(db: Db, runnerId: string, reported: ReportedNativeProtocol): void {
  db.update(runners)
    .set({
      nativeProtocolDigest: reported.digest,
      nativeProtocolRevision: reported.revision,
      nativeProtocolMinPeerRevision: reported.minPeerRevision,
      nativeProtocolObservedAt: now(),
    })
    .where(eq(runners.id, runnerId))
    .run()
}

/** /v2 响应回写独立 manager 协商事实；不进入 /v1 响应，也不改变 Docker baseline digest。 */
export function managerNativeProtocolHeaders(): Record<string, string> {
  return {
    [MANAGER_NATIVE_PROTOCOL_DIGEST_HEADER]: nativeControl.digest,
    [MANAGER_NATIVE_PROTOCOL_REVISION_HEADER]: String(nativeControl.revision),
    [MANAGER_NATIVE_PROTOCOL_MIN_PEER_REVISION_HEADER]: String(nativeControl.minPeerRevision),
  }
}
