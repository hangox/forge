// Forge CLI ↔ IDE 独立协议的公共定义。
// 本包刻意不导入 manager/schema 的 registry，也不参与 runner 控制面生成链。

import { z } from 'zod'

// 🔴 2026-09-08：1 → 2（docs/design/28 统一钩子，新增 hook_step_started/hook_step_finished
// 两类事件）。用户明确决定"目前的激进开发阶段，不考虑向前兼容性"——这不是向后兼容的追加，
// 是硬性版本跳变：所有仍按 v1 握手的既有 Android Studio 插件安装，下一次连接会在
// capabilityHandshake 校验 `ideProtocolVersion` 这一步直接失败，不会得到任何新事件、
// 也不会以"忽略未知事件"的方式降级运行（`ForgeCliEventParser.kt` 的白名单是 fail-closed
// 设计，见 05-CLI与IDE协议.md）。这是已知且接受的后果，插件侧的协议升级由另一条线协调，
// 不在本批（forge CLI 契约层）范围内。
export const IDE_PROTOCOL_VERSION = 2 as const
export const SUPPORTED_IDE_PROTOCOL_VERSIONS = [IDE_PROTOCOL_VERSION] as const

// 钩子执行位置/时点（docs/design/28 §二）。两个枚举被 hookStepStarted/hookStepFinished
// 两类事件共用，放在 common.ts 而不是内联在 events.ts，跟 `logStream` 等被 ≥2 个事件复用的
// 枚举同一处理方式。字面量与 Rust 侧 `HookOn`/`HookPhase`（`#[serde(rename_all = "lowercase")]`）
// 逐字对齐。
export const hookOn = z.enum(['client', 'runner'])
export const hookPhase = z.enum(['before', 'after'])

export const ideFeature = z.enum([
  'build.ndjson',
  'inspect.json',
  'attach.ndjson',
  'jobs.json',
  'cancel.json',
  'cancel.force.json',
  'logs.ndjson',
  'pull.ndjson',
  'artifacts.local-path',
])
export type IdeFeature = z.infer<typeof ideFeature>

export const REQUIRED_RUN_FEATURES = [
  'build.ndjson',
  'inspect.json',
  'attach.ndjson',
  'cancel.json',
  'pull.ndjson',
  'artifacts.local-path',
] as const satisfies readonly IdeFeature[]

export const OPTIONAL_ACTION_FEATURES = [
  'cancel.force.json',
  'jobs.json',
  'logs.ndjson',
] as const satisfies readonly IdeFeature[]

const uniqueFeatures = (features: readonly IdeFeature[]) => new Set(features).size === features.length

/** `forge capabilities --output json` 的唯一握手结构。 */
export const capabilityHandshake = z
  .object({
    // 仅展示和诊断；插件兼容性只能以 protocol version + features 判定。
    clientVersion: z.string().min(1),
    ideProtocolVersion: z.literal(IDE_PROTOCOL_VERSION),
    features: z.array(ideFeature).refine(uniqueFeatures, 'features 不能包含重复项'),
  })
  .strict()
export type CapabilityHandshake = z.infer<typeof capabilityHandshake>

export const jobId = z.string().regex(/^job_[A-Za-z0-9_-]+$/, 'jobId 必须以 job_ 开头')
export const runnerId = z.string().regex(/^run_[A-Za-z0-9_-]+$/, 'runnerId 必须以 run_ 开头')
export const timestampMs = z.number().int().nonnegative()
export const bytes = z.number().int().nonnegative()
export const durationMs = z.number().int().nonnegative()
export const exitCode = z.number().int()

export const jobStatus = z.enum([
  'waiting',
  'leased',
  'syncing',
  'ready',
  'queued',
  'assigned',
  'running',
  'succeeded',
  'failed',
  'expired',
  'canceled',
  // IDE 协议必须保留 runner 失联这一事实，不能改写成 failed。
  'uncertain',
])
export type JobStatus = z.infer<typeof jobStatus>

export const terminalJobStatus = z.enum(['succeeded', 'failed', 'expired', 'canceled'])
export const runnerPhase = z.enum(['image-build', 'running', 'collecting'])
export const syncMode = z.enum(['incremental', 'full', 'git-base', 'none'])
export const logSource = z.enum(['client', 'runner'])
export const logStream = z.enum(['stdout', 'stderr'])
