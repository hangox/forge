// manager/src/lib/native.ts
//
// Native v2 的纯规则：factsHash 的服务端重算、target 对事实的最低准入条件、以及 project/token
// action scope 判定。放在路由外，避免 submit、promotion、assign 三处各自解释一次同一安全边界。

import { createHash } from 'node:crypto'
import type { NativeTarget } from '../../schema/common.ts'
import type { RunnerFactSnapshot } from '../../schema/entities.ts'
import { ApiError } from './errors.ts'

/**
 * factsHash 只覆盖会改变可执行语义的事实；`observedAt` 是观测时间，不应让每次无变化 heartbeat 都
 * 制造漂移。runner 上报的 hash 一律由 manager 重算验证，不能相信 runner 声称的摘要。
 */
export function nativeWrapperDigest(facts: RunnerFactSnapshot, target: NativeTarget): string | null {
  return facts.wrapperDigests.find((entry) => entry.target === target)?.digest ?? null
}

export function nativeFactsHash(facts: RunnerFactSnapshot): string {
  const { factsHash: _reportedHash, observedAt: _observedAt, wrapperDigests, ...semanticFacts } = facts
  // wrapperDigests 在语义上是 target → digest 的集合，数组仅是 camelCase 合约下的编码形式；按
  // target 排序后再 hash，避免同一组 wrapper 的上报顺序不同就制造无意义的环境漂移。
  const canonical = {
    domain: 'forge-native-facts-v1',
    ...semanticFacts,
    wrapperDigests: [...wrapperDigests].sort((left, right) => left.target.localeCompare(right.target)),
  }
  return `sha256:${createHash('sha256').update(stableJson(canonical)).digest('hex')}`
}

function stableJson(value: unknown): string {
  if (value === null || typeof value !== 'object') return JSON.stringify(value)
  if (Array.isArray(value)) return `[${value.map(stableJson).join(',')}]`
  const record = value as Record<string, unknown>
  return `{${Object.keys(record)
    .sort()
    .map((key) => `${JSON.stringify(key)}:${stableJson(record[key])}`)
    .join(',')}}`
}

/** 只有真实设备/签名交付必须解锁 signer；模拟器与 preflight 永远不要求签名材料。 */
export function nativeTargetNeedsSigning(target: NativeTarget): boolean {
  // ios.archive 是 unsigned archive：普通 project token 可用，之后才由独立 signer/export 流程
  // 处理签名。只有 device-build 与 export-development 会直接解锁 signing action scope。
  return target === 'ios.device-build' || target === 'ios.export-development'
}

/**
 * manager 只根据 runner 最终 LaunchDaemon 环境采集的 snapshot 调度。free-form labels 不参与判断，
 * 因为它们无法区分“装了 Xcode 但没有 Simulator runtime / Metal toolchain / Pods”的真机失败形态。
 */
export function nativeFactsSupportTarget(facts: RunnerFactSnapshot, target: NativeTarget): boolean {
  if (facts.executorCapability !== 'native-v1') return false
  // preflight 的目的正是报告工具链为什么不具备构建条件；要求 healthy 才可派它会让坏机器
  // 永远无法通过正规控制链路执行诊断。
  if (target === 'ios.preflight') return true
  if (facts.preflightHealth !== 'healthy') return false

  const buildToolchainReady =
    facts.metalToolchainInstalled &&
    facts.ruby.ready &&
    facts.cocoaPods.ready

  if (target === 'ios.simulator-build') return buildToolchainReady && facts.simulatorRuntimeInstalled
  if (target === 'ios.unsigned-device-build' || target === 'ios.archive') return buildToolchainReady
  return buildToolchainReady && facts.signing.ready
}

export interface NativeProjectPolicy {
  allowedExecutorKinds: string[]
  allowedNativeTargets: string[]
  allowUnsignedNative: boolean
  allowSigning: boolean
}

/**
 * Native 授权复用 project token：不新建登录体系。签名 target 额外要求 token action scope，避免一个
 * 普通仓库构建 token 等价于签名权限；project policy 是项目级总闸，token scope 是更窄的调用闸。
 */
export function assertNativeProjectAuthorized(
  policy: NativeProjectPolicy,
  actionScopes: string[],
  target: NativeTarget,
): void {
  if (!policy.allowedExecutorKinds.includes('native') || !policy.allowedNativeTargets.includes(target)) {
    throw new ApiError('NATIVE_TARGET_FORBIDDEN')
  }

  if (nativeTargetNeedsSigning(target)) {
    if (!policy.allowSigning) throw new ApiError('NATIVE_TARGET_FORBIDDEN')
    // signing scope token 必须精确绑定所请求的 action；普通 project token 绝不能因为 role=admin
    // 自动等价于真机安装、archive 或 export 权限。
    if (!actionScopes.includes(target)) throw new ApiError('NATIVE_SIGNING_SCOPE_REQUIRED')
    return
  }

  if (!policy.allowUnsignedNative) throw new ApiError('NATIVE_TARGET_FORBIDDEN')
}
