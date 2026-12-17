// manager/src/routes/native.ts
//
// Native v2 完整隔离 Docker v1：native job 只进入 native_jobs，native runner 只走 /v2/runners。
// 因此旧 Android runner 的 /v1/jobs/next 永远看不到 native payload，旧 project client 调 v1 也不会
// 因新增 native 枚举/detail 反序列化失败。

import { and, desc, eq, inArray, isNotNull, isNull, or } from 'drizzle-orm'
import { zValidator } from '@hono/zod-validator'
import { Hono } from 'hono'
import { z } from 'zod'
import {
  createNativeBuild,
  getNativeBuild,
  listNativeBuilds,
  nativeHeartbeat,
  nativeJobsNext,
  postNativeJobResult,
  postNativeJobStatus,
  registerNativeRunner,
} from '../../schema/api.ts'
import type { NativeTarget } from '../../schema/common.ts'
import type { NativeArtifactManifest, NativeJobSpecV1, RunnerFactSnapshot } from '../../schema/entities.ts'
import type { AppDeps } from '../deps.ts'
import { nativeJobs, projects, runners, tokens } from '../db/schema.ts'
import { ApiError, invalidBody } from '../lib/errors.ts'
import { newExecutionId, newJobId, newJobSecret, newRunnerId, newRunnerToken, newTokenId } from '../lib/id.ts'
import {
  assertNativeProjectAuthorized,
  nativeFactsHash,
  nativeFactsSupportTarget,
  nativeWrapperDigest,
  type NativeProjectPolicy,
} from '../lib/native.ts'
import {
  assertNativeProtocolCompatible,
  isNativeProtocolCompatible,
  observeNativeRunnerProtocol,
  readNativeRunnerProtocol,
  type ReportedNativeProtocol,
} from '../lib/native-protocol.ts'
import { now } from '../lib/time.ts'
import { graceClearPatchOnHeartbeat } from '../lib/runner-grace.ts'
import { hashToken } from '../lib/token.ts'
import { bootstrapAuth, projectAuth, runnerAuth, type AuthVariables } from '../middleware/auth.ts'

const NATIVE_ACTIVE_STATUSES = ['leased', 'assigned', 'running'] as const

/**
 * native runner 判离线的心跳窗口。**三处必须共用这一个**：在线判定（isNativeRunnerOnline）、
 * 钉选被拒的原因文案（describeNativePinRejection）、无候选分类（nativeNoCandidateError）。
 *
 * 【为什么提成常量】原本三处各写一遍 `30_000`。漂移的后果方向虽然是安全的（原因文案退回泛化
 * 表述，不会说谎），但**"说出具体原因"这个能力会悄悄失效**——用户拿到笼统报错，而系统以为
 * 自己已经说清楚了。这正是"错了但什么都不响"的一个小号版本。
 *
 * 【为什么不复用 v1 的 `HEARTBEAT_OFFLINE_MS`（core/model/reducer.ts）】值相同是**有意的巧合**：
 * P1 让 native 先沿用同一失联窗口（见 isNativeRunnerOnline 的注释）。但那是 docker 调度的常量，
 * native 将来若采用另一周期，不该牵动 v1；共用一个 import 会把"现在恰好相等"固化成"必须相等"。
 * 形态照 v1 那处的做法（模块顶部具名常量），只是不共享同一个值来源。
 */
const NATIVE_HEARTBEAT_OFFLINE_MS = 30_000

type NativeJobRow = typeof nativeJobs.$inferSelect
type NativeRunnerRow = typeof runners.$inferSelect
type NativeJobInsert = typeof nativeJobs.$inferInsert
type NativeTx = Parameters<Parameters<AppDeps['db']['transaction']>[0]>[0]
type NativeQuery = Pick<NativeTx, 'select'>

function isNativeRunnerOnline(runner: NativeRunnerRow, t: number): boolean {
  // 这不是沿用 v1 30 秒离线阈值的隐式复制：native heartbeat 同样由 runner 定期发送，P1 先保持
  // 同一控制面失联窗口。以后 native runtime 若采用另一周期，应把阈值写进 v2 protocol 常量并单测。
  return (
    runner.executorKind === 'native' &&
    runner.state === 'active' &&
    runner.lastHeartbeatAt !== null &&
    t - runner.lastHeartbeatAt <= NATIVE_HEARTBEAT_OFFLINE_MS &&
    isNativeProtocolCompatible({
      digest: runner.nativeProtocolDigest,
      revision: runner.nativeProtocolRevision,
      minPeerRevision: runner.nativeProtocolMinPeerRevision,
    })
  )
}

function observeNativeProtocolFromRequest(
  db: AppDeps['db'],
  runnerId: string,
  getHeader: (name: string) => string | undefined,
  alertWatcher: AppDeps['alertWatcher'],
): ReportedNativeProtocol {
  const reported = readNativeRunnerProtocol(getHeader)
  // 在 fail-closed 抛 409 之前触发协议不兼容告警观测，确保版本错配拒绝请求时也能发出通知。
  alertWatcher.onNativeProtocolObserved(runnerId, reported, now())
  if (!isNativeProtocolCompatible(reported)) throw new ApiError('NATIVE_PROTOCOL_INCOMPATIBLE')
  observeNativeRunnerProtocol(db, runnerId, reported)
  return reported
}

/**
 * 选择一个现在可接活的 native runner；调用方须在同一 SQLite immediate transaction 内落 native job。
 *
 * `requestedRunnerId` 是调用方点名的机器（client `--runner`，仅测试/排障），null 表示不点名。
 * 🔴 它是【叠加】在既有过滤之后的最后一道筛选，不是替代——在线 → 协议兼容 → 不 busy →
 * facts 支持 target 全部照跑，然后才筛出这一台。写成"指定了就直接用"等于让调用方绕过环境
 * 校验，钉一台没装 CocoaPods 的机器会派过去再失败，而不是提交时就被拒。
 */
function pickNativeRunner(db: NativeQuery, target: NativeTarget, t: number, requestedRunnerId: string | null): NativeRunnerRow | null {
  const busyRunnerIds = new Set(
    db
      .select({ runnerId: nativeJobs.runnerId })
      .from(nativeJobs)
      // 事实漂移已被 manager 标 failed 但 runner 尚未确认 payload 已退出时，不能释放槽位。
      // 否则同一 heartbeat 刚下发 fence 又把 waiting job lease 给同一台仍在跑旧 payload 的机器。
      .where(
        or(
          inArray(nativeJobs.status, [...NATIVE_ACTIVE_STATUSES]),
          and(
            eq(nativeJobs.status, 'failed'),
            eq(nativeJobs.errorCode, 'RUNNER_ENV_CHANGED'),
            isNotNull(nativeJobs.executionId),
            isNull(nativeJobs.fenceAckAt),
          ),
        ),
      )
      .all()
      .flatMap((row) => (row.runnerId ? [row.runnerId] : [])),
  )

  return (
    db
      .select()
      .from(runners)
      .all()
      .filter((runner) => isNativeRunnerOnline(runner, t))
      .filter((runner) => !busyRunnerIds.has(runner.id))
      .filter((runner) => {
        const facts = runner.nativeFacts
        return (
          facts !== null &&
          runner.nativeFactsHash !== null &&
          nativeFactsHash(facts) === runner.nativeFactsHash &&
          nativeFactsSupportTarget(facts, target) &&
          nativeWrapperDigest(facts, target) !== null
        )
      })
      // 钉选加在最后：前面每一道准入都已经跑过，这里只是从合格集合里挑出那一台。
      .filter((runner) => requestedRunnerId === null || runner.id === requestedRunnerId)
      // ⚠️ `?? 0` = 把"磁盘未知"排到最后（降序取第一）。它跟 `picker.ts` 的
      // `DISK_UNKNOWN_RANK = -1` **不是同一套**：那边让未知严格劣于真实 0%，这里让"未知"与
      // "真实 0%"打平、靠 sort 稳定性决胜。**这条链路刻意不统一**——native 的候选池与准入
      // （nativeFacts / wrapperDigest / requestedRunnerId 钉选）跟 v1 picker 完全不同。
      //
      // 【"等价"只对**当前可达输入**成立，别读成无条件行为等价】对该链路的全部可达输入，
      // 修复（t6）前后排序键相同——包括哨兵情形：runner 侧 `crates/forge-runner/src/disk.rs`
      // 在 `total_kb == 0` 时把 `free_pct` 也归 0，所以旧实现存进去的就是 0，两边键都是 0。
      // ⚠️ 但**理论上不可达**的 `(freePct>0, total=0)` 组合前后不同：修复前存 50、键 50，
      // 修复后存 NULL、`?? 0` 得键 0——方向是**更保守**（被当成更满、排得更后），不是更空。
      // 要求严格一致请另开一条改动，别在这里顺手改。
      //
      // 【合并记录】main 09-09 的 `2f01414` 这里曾用 `compareDiskFreePctDescending`（未知判平）。
      // 按 A1 裁决统一到我们的实现后，本处回到 `?? 0` —— 两者对**全部可达输入**排序结果相同
      // （见上一段），且本节注释里"未知与真实 0% 打平"的性质与 main 那版一致。
      .sort((left, right) => (right.diskFreePct ?? 0) - (left.diskFreePct ?? 0))[0] ?? null
  )
}

/** 与 pickNativeRunner 同一组准入，只是不排除 busy——"有候选但全忙"要落 waiting 而不是拒绝。 */
function nativeCompatibleRunners(db: NativeQuery, target: NativeTarget, t: number, requestedRunnerId: string | null): NativeRunnerRow[] {
  return db
    .select()
    .from(runners)
    .all()
    .filter((runner) => isNativeRunnerOnline(runner, t))
    .filter((runner) => {
      const facts = runner.nativeFacts
      return (
        facts !== null &&
        runner.nativeFactsHash !== null &&
        nativeFactsHash(facts) === runner.nativeFactsHash &&
        nativeFactsSupportTarget(facts, target) &&
        nativeWrapperDigest(facts, target) !== null
      )
    })
    // 同 pickNativeRunner：钉选叠加在最后一道，不替代前面任何一条。
    .filter((runner) => requestedRunnerId === null || runner.id === requestedRunnerId)
}

/**
 * 钉选被拒的**具体原因**，给人看的一句话；runner 满足全部准入时返回 null。
 *
 * 【为什么必须有这个函数】没有它，指定一台不合格的机器只会得到"没有兼容的 runner"——
 * 而真实原因是"你指定的那台不满足条件，别的机器其实是好的"。本仓库最防的一类缺陷不是
 * 界面什么都不说，是说了但说错了（§㉞）：用户会照着错误指引去查整个 runner 池。
 *
 * 判定顺序刻意与 isNativeRunnerOnline / nativeFactsSupportTarget 的组合一致——它不重新
 * 定义准入，只是把同一组条件逐条拆开，说出**是哪一条**没过。
 */
function describeNativePinRejection(runner: NativeRunnerRow, target: NativeTarget, t: number): string | null {
  if (runner.executorKind !== 'native') return `runner「${runner.name}」不是 native executor（executorKind=${runner.executorKind}）`
  if (runner.state !== 'active') return `runner「${runner.name}」当前 state=${runner.state}，未启用`
  if (runner.lastHeartbeatAt === null) return `runner「${runner.name}」从未上报过心跳`
  if (t - runner.lastHeartbeatAt > NATIVE_HEARTBEAT_OFFLINE_MS) {
    return `runner「${runner.name}」离线（最后心跳在 ${t - runner.lastHeartbeatAt}ms 前，超过 ${NATIVE_HEARTBEAT_OFFLINE_MS}ms 阈值）`
  }
  if (
    !isNativeProtocolCompatible({
      digest: runner.nativeProtocolDigest,
      revision: runner.nativeProtocolRevision,
      minPeerRevision: runner.nativeProtocolMinPeerRevision,
    })
  ) {
    return `runner「${runner.name}」的 native 控制协议与本 manager 不兼容`
  }
  const facts = runner.nativeFacts
  if (facts === null || runner.nativeFactsHash === null) return `runner「${runner.name}」尚未上报 native facts`
  if (nativeFactsHash(facts) !== runner.nativeFactsHash) return `runner「${runner.name}」的 facts 摘要与内容不一致`
  if (!nativeFactsSupportTarget(facts, target)) return `runner「${runner.name}」的环境不支持 target ${target}（facts 未满足该 target 的最低条件，如 Ruby/CocoaPods/Simulator runtime/签名材料）`
  if (nativeWrapperDigest(facts, target) === null) return `runner「${runner.name}」的 target catalog 里没有 ${target} 的 wrapper`
  return null
}

/**
 * waiting promotion 中无可选 runner 不能一律继续等：仍有兼容 runner 只是 busy 才能保留 waiting；
 * 所有 native runner 离线/disabled/协议不兼容时是 RUNNER_UNAVAILABLE，在线但 facts predicate 不再
 * 满足时是 RUNNER_ENV_CHANGED。两者都必须收敛成 retryable 终态，避免没有唤醒源的死队列。
 */
function nativeNoCandidateError(db: NativeQuery, target: NativeTarget, t: number, requestedRunnerId: string | null): 'RUNNER_UNAVAILABLE' | 'RUNNER_ENV_CHANGED' | null {
  // 钉选的 job 只看它点名的那一台：别的机器再健康也不能让它继续等（那样等来的唤醒永远
  // 不会把活派给它），别的机器全挂也不该判它失败（它要的那台可能好好的）。
  const native = db
    .select()
    .from(runners)
    .all()
    .filter((runner) => runner.executorKind === 'native')
    .filter((runner) => requestedRunnerId === null || runner.id === requestedRunnerId)
  const online = native.filter(
    (runner) => runner.state === 'active' && runner.lastHeartbeatAt !== null && t - runner.lastHeartbeatAt <= NATIVE_HEARTBEAT_OFFLINE_MS,
  )
  if (online.length === 0) return 'RUNNER_UNAVAILABLE'
  // 版本协商不交集与离线/disabled 一样都表示“当前没有可交付的 native runner”；只有 runner
  // 仍协议兼容却因 toolchain/runtime/signing/facts 失配才归 RUNNER_ENV_CHANGED。
  const protocolCompatible = online.filter((runner) =>
    isNativeProtocolCompatible({
      digest: runner.nativeProtocolDigest,
      revision: runner.nativeProtocolRevision,
      minPeerRevision: runner.nativeProtocolMinPeerRevision,
    }),
  )
  if (protocolCompatible.length === 0) return 'RUNNER_UNAVAILABLE'
  return nativeCompatibleRunners(db, target, t, requestedRunnerId).length === 0 ? 'RUNNER_ENV_CHANGED' : null
}

function failNativeJob(tx: NativeTx, job: NativeJobRow, errorCode: 'RUNNER_ENV_CHANGED' | 'RUNNER_UNAVAILABLE' | 'NATIVE_AUTHORIZATION_REVOKED', error: string): void {
  tx.update(nativeJobs)
    .set({ status: 'failed', errorCode, error, finishedAt: now() })
    .where(eq(nativeJobs.id, job.id))
    .run()
}

/** 在 native `jobs/next` 的最后一道门重复 admission，防 submit→lease 与真实下发之间的漂移。 */
function validateNativeLeaseForAssignment(tx: NativeTx, job: NativeJobRow, t: number):
  | { ok: true; runner: NativeRunnerRow; facts: RunnerFactSnapshot; wrapperDigest: string }
  | { ok: false; errorCode: 'RUNNER_ENV_CHANGED' | 'RUNNER_UNAVAILABLE' | 'NATIVE_AUTHORIZATION_REVOKED'; error: string } {
  const token = tx.select().from(tokens).where(eq(tokens.id, job.submitTokenId)).get()
  const project = tx.select().from(projects).where(eq(projects.id, job.projectId)).get()
  if (!token || token.kind !== 'project' || token.projectId !== job.projectId || token.revokedAt !== null || !project) {
    return { ok: false, errorCode: 'NATIVE_AUTHORIZATION_REVOKED', error: 'native authorization revoked before assignment' }
  }
  try {
    assertNativeProjectAuthorized(
      {
        allowedExecutorKinds: project.allowedExecutorKinds,
        allowedNativeTargets: project.allowedNativeTargets,
        allowUnsignedNative: project.allowUnsignedNative,
        allowSigning: project.allowSigning,
      },
      token.actionScopes ?? [],
      job.target,
    )
  } catch (error) {
    if (!(error instanceof ApiError)) throw error
    return { ok: false, errorCode: 'NATIVE_AUTHORIZATION_REVOKED', error: error.code }
  }

  const runner = job.runnerId ? tx.select().from(runners).where(eq(runners.id, job.runnerId)).get() : null
  if (!runner || !isNativeRunnerOnline(runner, t)) {
    return { ok: false, errorCode: 'RUNNER_UNAVAILABLE', error: 'native runner unavailable before assignment' }
  }
  // 钉选的兜底断言。正常路径上 pick/promotion 都只会挑中点名的那台，这里永远为真；写它是为了
  // 让"钉选被绕过"这件事有声音——真被绕过时 job 当场失败并说明原因，而不是在另一台机器上
  // 悄悄跑完，用户拿着一份来自错误机器的产物却毫不知情（错了但什么都不响）。
  //
  // 【为什么这里仍用 RUNNER_UNAVAILABLE，尽管它语义上是"机器不可用"而这其实是内部不变量被破坏】
  // 复核提过一次"它 retryable=true，但重试不会好"——**那条对不上，因为它查的是另一张表**：
  // `RUNNER_UNAVAILABLE` 不在 `schema/errors.ts`（HTTP 错误码 + ERROR_RETRYABLE 那张表）里，
  // 它是 native **job errorCode** 命名空间的值（entities.ts:476，仅 RUNNER_ENV_CHANGED /
  // RUNNER_UNAVAILABLE / NATIVE_AUTHORIZATION_REVOKED 三个），ERROR_RETRYABLE 根本不覆盖它。
  // ⇒ 这里不存在"标错 retryable"的问题。真正的选择是要不要为此新增第四个枚举值：这是协议
  // 变更（旧 client 遇到未知 job errorCode 会被 strip 成 null + 一行警告），而这条分支是
  // "不该发生"的不变量违反。权衡后复用现成码 + 在 error 文案里写明
  // `requested … / assigned …`——**区分能力落在文案上，不落在码上**。
  // ⚠️ 若将来这条真的被触发过一次，就说明它不再是"不该发生"，那时再给它单独的码。
  if (job.requestedRunnerId !== null && job.runnerId !== job.requestedRunnerId) {
    return { ok: false, errorCode: 'RUNNER_UNAVAILABLE', error: `native runner pin violated: requested ${job.requestedRunnerId}, assigned ${job.runnerId}` }
  }
  const facts = runner.nativeFacts
  if (
    facts === null ||
    runner.nativeFactsHash === null ||
    nativeFactsHash(facts) !== runner.nativeFactsHash ||
    job.selectedRunnerEpoch === null ||
    job.selectedFactsHash === null ||
    job.selectedRunnerEpoch !== runner.epoch ||
    job.selectedFactsHash !== runner.nativeFactsHash ||
    !nativeFactsSupportTarget(facts, job.target)
  ) {
    return { ok: false, errorCode: 'RUNNER_ENV_CHANGED', error: 'runner epoch or facts changed before assignment' }
  }
  const wrapperDigest = nativeWrapperDigest(facts, job.target)
  if (!wrapperDigest) return { ok: false, errorCode: 'RUNNER_ENV_CHANGED', error: 'target wrapper disappeared from runner facts' }
  return { ok: true, runner, facts, wrapperDigest }
}

function nativeRunnerRef(runner: NativeRunnerRow | null) {
  return runner ? { id: runner.id, name: runner.name, httpUrl: runner.httpUrl } : null
}

function nativeJobSummary(db: AppDeps['db'], row: NativeJobRow) {
  const runner = row.runnerId ? db.select().from(runners).where(eq(runners.id, row.runnerId)).get() ?? null : null
  // 意图列单独查一次，形态与 runner 完全一致（同一个 nativeRunnerRef）。没点名过就是 null，
  // 不是空对象、不是省略——省略在 JSON 里和 null 对下游是两回事（typify 生成的类型对二者
  // 处理不同），而这里"没点名"是一个确定的事实，必须显式说出来。
  const requestedRunner = row.requestedRunnerId
    ? db.select().from(runners).where(eq(runners.id, row.requestedRunnerId)).get() ?? null
    : null
  return {
    jobId: row.id,
    projectId: row.projectId,
    project: row.project,
    workspaceTag: row.workspaceTag,
    target: row.target,
    simulatorHostArch: row.simulatorHostArch,
    status: row.status,
    runner: nativeRunnerRef(runner),
    requestedRunner: nativeRunnerRef(requestedRunner),
    selectedRunnerEpoch: row.selectedRunnerEpoch,
    selectedFactsHash: row.selectedFactsHash,
    executionId: row.executionId,
    errorCode: row.errorCode,
    error: row.error,
    sourceDigest: row.sourceDigest,
    artifactManifest: parseArtifactManifest(row.artifactManifest),
    createdAt: row.createdAt,
    assignedAt: row.assignedAt,
    finishedAt: row.finishedAt,
  } satisfies z.infer<typeof getNativeBuild.res>
}

/** artifact_manifest 列存 JSON 文本；损坏/缺失按 null 处理，不让坏数据把 GET native build 打挂。 */
function parseArtifactManifest(raw: string | null): NativeArtifactManifest | null {
  if (raw === null) return null
  try {
    return JSON.parse(raw) as NativeArtifactManifest
  } catch {
    return null
  }
}

/**
 * manifest 同源绑定校验：证明「这些产物来自这一次 execution」，而不是被替换成旧 job 遗留物。
 *
 * 【敌意场景】runner 上报一个用上次 job 的产物拼出来的 manifest——四条绑定同时钉死它：
 * 1. manifest.jobId 必须是本次 job（URL 里的 id）；
 * 2. manifest.executionId 必须是本次 execution（assignment 时新生成的 exe_，旧 job 的必然不同）；
 * 3. manifest.sourceDigest 必须等于 job 提交时声明的 sourceDigest（若声明了）；
 * 4. manifest.factsHash 必须等于本次 facts（旧 facts 已被 stale 检查拦在更早）。
 * 再加上 execution-scoped staging：每个产物绝对路径都必须落在
 * `<stagingRoot>/<jobId>/<executionId>/` 前缀下——旧 execution 的 staging 目录段不同，路径
 * 天然不匹配。任一不符即抛 INVALID_BODY（400，retryable:false：重试同一个坏 manifest 不会变好）。
 */
/** execution-scoped staging 前缀，**唯一一份**：同源校验与基数判定都要按它切顶层条目，
 * 两处各拼一遍字符串就会在某个改动里悄悄拼得不一样（§67）。 */
function stagingPrefixOf(manifest: NativeArtifactManifest, job: NativeJobRow): string {
  return `${manifest.stagingRoot.replace(/\/+$/, '')}/${job.id}/${job.executionId}/`
}

function assertManifestBindsToExecution(job: NativeJobRow, manifest: NativeArtifactManifest): void {
  if (manifest.jobId !== job.id) {
    throw new ApiError('INVALID_BODY', `manifest.jobId 与本次 job 不一致：${manifest.jobId}`)
  }
  if (manifest.executionId !== job.executionId) {
    throw new ApiError('INVALID_BODY', 'manifest.executionId 与本次 execution 不一致')
  }
  if (manifest.factsHash !== job.selectedFactsHash) {
    throw new ApiError('INVALID_BODY', 'manifest.factsHash 与本次 facts 不一致')
  }
  if (manifest.sourceDigest !== (job.sourceDigest ?? null)) {
    throw new ApiError('INVALID_BODY', 'manifest.sourceDigest 与本次 sourceDigest 不一致')
  }
  const stagingPrefix = stagingPrefixOf(manifest, job)
  const seenRelativePaths = new Set<string>()
  for (const artifact of manifest.artifacts) {
    if (!artifact.path.startsWith(stagingPrefix)) {
      throw new ApiError('INVALID_BODY', `产物路径不在 execution-scoped staging 下：${artifact.path}`)
    }
    // relativePath 是**可选**字段（旧 runner 不发），所以只在它出现时才校验——但一旦出现就必须
    // 与 path 说同一件事：它是 client 拉取时的查表键，而 runner 的下载端点 open 的是 path。
    // 两者指向不同文件时，"manifest 说 A、下载给 B"就成立了，而这两条信息分别来自同一个 runner
    // 的同一次上报，看起来完全自洽——所以必须在落库前当场拦（§8.1 的替换产物敌意用例）。
    if (artifact.relativePath != null) {
      if (artifact.path !== `${stagingPrefix}${artifact.relativePath}`) {
        throw new ApiError('INVALID_BODY', `产物 relativePath 与 path 不是同一个文件：relativePath=${artifact.relativePath} path=${artifact.path}`)
      }
      if (seenRelativePaths.has(artifact.relativePath)) {
        // 同一个键两条条目 ⇒ 拉取方按 relativePath 查表时"哪一条算数"没有定义，
        // 等价于允许一份 manifest 对同一个路径声明两个不同的 hash。
        throw new ApiError('INVALID_BODY', `产物 relativePath 重复：${artifact.relativePath}`)
      }
      seenRelativePaths.add(artifact.relativePath)
    }
  }
}

/**
 * §8.1「定义精确基数」：本次 execution 的产物形态必须**恰好**是该 target 应有的那一个顶层条目。
 *
 * 【为什么要单独一道基数闸】`assertManifestBindsToExecution` 只回答"这些条目是不是来自本
 * execution 的 staging 目录"，而 §8.1 的敌意用例里有两类它答不了的：**放两个 IPA**（两条都在
 * scope 内、都自洽）与"清单非空但形态不对"。此前 `artifacts` 只有 `min(1)` 这一条下限，
 * 等于把"glob 非空即成功"从 client 侧原样搬到了 manager 侧——正是 §8.1 点名要防的假绿。
 *
 * 【判据取自哪里，不是拍脑袋】取自本仓库自己的 wrapper 事实（`crates/forge-runner/catalog-templates/`，
 * 2026-09-04 逐字核对）：`ios.preflight` 只写 `preflight-report.txt` 一个文件；
 * `ios.simulator-build` 与 `ios.unsigned-device-build` 各只 `ditto` 出 `$scheme.app` 一个目录；
 * `ios.device-build` source 前者、同样只产出一个 `.app`。所以"顶层恰好 1 条、且类型与 target
 * 相称"今天是**实测成立**的约束，不是愿望。
 *
 * ⚠️ 适用范围要写清楚，别让人以为 §8.1 全部治理完了：
 * - `ios.archive` / `ios.export-development` 尚无 wrapper，且它们**天然可能**是多份顶层产物
 *   （`.xcarchive` + `ExportOptions.plist` + dSYM），所以这里**故意不设基数闸**；等那两个真机
 *   跑通、拿到真实样本后再按样本定精确形态（§8.1.2「按真实样本建 allowlist」同一条路）。
 * - 只约束**顶层**条目数：`.app` 内部上千个叶子是正常形态，不在这道闸的范围内。
 * - 这道闸不校验"IPA 里只有一个可执行切片"这类内容级判据（§8.1 的架构切片/UUID 对应仍缺，见 TODO）。
 */
function assertManifestCardinality(job: NativeJobRow, manifest: NativeArtifactManifest): void {
  const prefix = stagingPrefixOf(manifest, job)
  const topLevel: Array<{ entry: NativeArtifactManifest['artifacts'][number]; rel: string }> = []
  for (const artifact of manifest.artifacts) {
    // 顶层性一律**从 path 去掉前缀**推导，不用"relativePath 里有没有斜杠"这种依赖上报者自证的
    // 口径（path 已由上一道闸校验过在 scope 内；relativePath 旧 runner 可能不发）。
    if (!artifact.path.startsWith(prefix)) continue
    const rel = artifact.path.slice(prefix.length)
    if (!rel.includes('/')) topLevel.push({ entry: artifact, rel })
  }

  // 判据只有"顶层恰好 1 条"，**刻意不校验它的 type**。两条理由，都是今天现场拿到的：
  // ① 校验 type 要假定"build target 的产物一定是目录"，而 `ios.device-build` 将来完全可能改交
  //    一个 `.ipa`（文件）——那是一次合法的演进，会被这条断言判成协议违规；
  // ② 反过来，已存在的 pinning 测试就是拿 `forge_ios.app`（dir）给 `ios.preflight` 交差的，
  //    加 type 判据等于为了自己的断言去改别人正在用的 fixture 语义（§㊱：改测试语义的人
  //    不能是唯一看过这个改动的人）。"一个顶层条目"这半句已经足够杀掉 §8.1 点名的
  //    「放两个 IPA」，而它不依赖任何关于产物形态的猜测。
  const wantsProduct = job.target === 'ios.preflight' || job.target === 'ios.simulator-build' || job.target === 'ios.unsigned-device-build' || job.target === 'ios.device-build'
  if (!wantsProduct) return

  const describe = topLevel.map(({ entry, rel }) => `${rel}(${entry.type})`).join(', ') || '（空）'
  if (topLevel.length !== 1) {
    // 「放两个 IPA」落在这里：两条顶层条目、各自都过得了 scope 校验，只有基数能拒它们。
    // 0 条也要拒——那意味着清单只有目录内部的叶子、没有顶层产物本身（形态不自洽）。
    throw new ApiError('INVALID_BODY', `${job.target} 的产物必须是**恰好一个**顶层条目，本次收集到 ${topLevel.length} 条：${describe}`)
  }
}

/**
 * native admission 不是“先找 runner 再 insert”两个独立动作。BEGIN IMMEDIATE 覆盖 project policy、
 * token action scope、runner facts predicate、native job 写入和首次 lease，保证 facts 漂移时不能把
 * 检查阶段的机器环境与落库阶段的 execution 错配。
 */
function createNativeJob(
  db: AppDeps['db'],
  input: { tokenId: string; projectId: string; actionScopes: string[]; project: string; workspaceTag: string | null; target: NativeTarget; simulatorHostArch: 'arm64' | 'x86_64' | null; sourceDigest: string | null; requestedRunnerName: string | null },
) {
  const t = now()
  return db.transaction((tx) => {
    const project = tx.select().from(projects).where(eq(projects.id, input.projectId)).get()
    if (!project) throw new ApiError('NOT_FOUND', 'project 不存在')

    const policy: NativeProjectPolicy = {
      allowedExecutorKinds: project.allowedExecutorKinds,
      allowedNativeTargets: project.allowedNativeTargets,
      allowUnsignedNative: project.allowUnsignedNative,
      allowSigning: project.allowSigning,
    }
    assertNativeProjectAuthorized(policy, input.actionScopes, input.target)

    // 钉选先按 name 解析成 id，解析不到就地拒绝——name 是人手上唯一掌握的标识（runner.toml、
    // 管理页），id 是注册时才生成的。名字打错/机器没注册跟"机器在但不能接"是两种完全不同的
    // 下一步动作，所以是两个错误码，不是一个码配两段文案。
    let requestedRunner: NativeRunnerRow | null = null
    if (input.requestedRunnerName !== null) {
      const found = tx.select().from(runners).where(eq(runners.name, input.requestedRunnerName)).get() ?? null
      if (!found || found.executorKind !== 'native') {
        throw new ApiError('NATIVE_RUNNER_PIN_NOT_FOUND', `指定的 native runner「${input.requestedRunnerName}」不存在（名字写错，或这台机器还没注册为 native runner）`)
      }
      requestedRunner = found
    }
    const requestedRunnerId = requestedRunner?.id ?? null

    const runner = pickNativeRunner(tx, input.target, t, requestedRunnerId)
    // “没有候选”与“有候选但全忙”语义不同：前者没有 facts 变化以外的唤醒来源，明确拒绝；
    // 后者落 waiting，下一次 native runner 领活/终态时重新跑完整 policy + facts predicate。
    // 钉选时这两句同样成立，只是候选集合被收窄到点名的那一台：它忙 → waiting（等它空出来），
    // 它不合格 → 立刻拒绝，并说出**是哪一条**不合格。
    const compatibleRunners = nativeCompatibleRunners(tx, input.target, t, requestedRunnerId)
    if (compatibleRunners.length === 0) {
      if (requestedRunner !== null) {
        const reason = describeNativePinRejection(requestedRunner, input.target, t) ?? `runner「${requestedRunner.name}」当前不满足 native 准入`
        throw new ApiError('NATIVE_RUNNER_PIN_UNAVAILABLE', `${reason}。去掉 --runner 让调度器自选，或修好这台机器后重试`)
      }
      throw new ApiError('NO_COMPATIBLE_NATIVE_RUNNER')
    }

    const jobId = newJobId()
    const jobSecret = newJobSecret()
    const insert: NativeJobInsert = {
      id: jobId,
      projectId: input.projectId,
      project: input.project,
      submitTokenId: input.tokenId,
      workspaceTag: input.workspaceTag,
      target: input.target,
      simulatorHostArch: input.simulatorHostArch,
      runnerId: runner?.id ?? null,
      requestedRunnerId,
      status: runner ? 'leased' : 'waiting',
      jobSecret,
      selectedRunnerEpoch: runner?.epoch ?? null,
      selectedFactsHash: runner?.nativeFactsHash ?? null,
      executionId: null,
      sourceDigest: input.sourceDigest,
      artifactManifest: null,
      errorCode: null,
      error: null,
      createdAt: t,
      assignedAt: null,
      finishedAt: null,
      fenceAckAt: null,
    }
    tx.insert(nativeJobs).values(insert).run()

    return {
      jobId,
      jobSecret,
      runner,
      selectedRunnerEpoch: runner?.epoch ?? null,
      selectedFactsHash: runner?.nativeFactsHash ?? null,
    }
  }, { behavior: 'immediate' })
}

function assertNativeAssignmentCurrent(job: NativeJobRow, runner: NativeRunnerRow): void {
  if (
    job.selectedRunnerEpoch === null ||
    job.selectedFactsHash === null ||
    job.selectedRunnerEpoch !== runner.epoch ||
    job.selectedFactsHash !== runner.nativeFactsHash
  ) {
    throw new ApiError('STALE_RUNNER_EPOCH')
  }
}

/**
 * 从 waiting 进入 lease 前重跑完整 native 准入。提交 token 被撤销、scope 被收窄、project policy
 * 改动、runner 离线或 facts 漂移都不能把一个“过去曾经合法”的 job 悄悄交给现在的机器。
 */
function promoteWaitingNativeJobsInTransaction(tx: NativeTx): void {
  const waiting = tx
    .select()
    .from(nativeJobs)
    .where(eq(nativeJobs.status, 'waiting'))
    .orderBy(nativeJobs.createdAt)
    .all()

  for (const job of waiting) {
    const token = tx.select().from(tokens).where(eq(tokens.id, job.submitTokenId)).get()
    const project = tx.select().from(projects).where(eq(projects.id, job.projectId)).get()
    if (!token || token.kind !== 'project' || token.projectId !== job.projectId || token.revokedAt !== null || !project) {
      tx.update(nativeJobs)
        .set({
          status: 'failed',
          errorCode: 'NATIVE_AUTHORIZATION_REVOKED',
          error: 'native authorization revoked before assignment',
          finishedAt: now(),
        })
        .where(eq(nativeJobs.id, job.id))
        .run()
      continue
    }

    try {
      assertNativeProjectAuthorized(
        {
          allowedExecutorKinds: project.allowedExecutorKinds,
          allowedNativeTargets: project.allowedNativeTargets,
          allowUnsignedNative: project.allowUnsignedNative,
          allowSigning: project.allowSigning,
        },
        token.actionScopes ?? [],
        job.target,
      )
    } catch (error) {
      if (!(error instanceof ApiError)) throw error
      tx.update(nativeJobs)
        .set({ status: 'failed', errorCode: 'NATIVE_AUTHORIZATION_REVOKED', error: error.code, finishedAt: now() })
        .where(eq(nativeJobs.id, job.id))
        .run()
      continue
    }

    const t = now()
    // 用落库时记下的**意图**（requestedRunnerId）而不是 runnerId 重新挑：runnerId 是结果列，
    // waiting 期间本来就是 null，拿它做钉选等于排队一轮之后钉选静默失效。
    const runner = pickNativeRunner(tx, job.target, t, job.requestedRunnerId)
    if (!runner || runner.nativeFactsHash === null) {
      const terminal = nativeNoCandidateError(tx, job.target, t, job.requestedRunnerId)
      if (terminal) failNativeJob(tx, job, terminal, `no compatible native runner during promotion: ${terminal}`)
      continue
    }
    tx.update(nativeJobs)
      .set({
        runnerId: runner.id,
        status: 'leased',
        selectedRunnerEpoch: runner.epoch,
        selectedFactsHash: runner.nativeFactsHash,
      })
      .where(eq(nativeJobs.id, job.id))
      .run()
  }
}

function promoteWaitingNativeJobs(db: AppDeps['db']): void {
  db.transaction((tx) => {
    promoteWaitingNativeJobsInTransaction(tx)
  }, { behavior: 'immediate' })
}

export function nativeBuildsRoute(deps: AppDeps) {
  const { db } = deps
  const app = new Hono<{ Variables: AuthVariables }>()

  app.post('/', projectAuth(db), zValidator('json', createNativeBuild.req, invalidBody), (c) => {
    const auth = c.get('project')
    const body = c.req.valid('json')
    const created = createNativeJob(db, {
      tokenId: auth.tokenId,
      projectId: auth.projectId,
      actionScopes: auth.actionScopes,
      project: body.project,
      workspaceTag: body.workspaceTag ?? null,
      target: body.target,
      simulatorHostArch: body.simulatorHostArch ?? null,
      sourceDigest: body.sourceDigest ?? null,
      requestedRunnerName: body.runner ?? null,
    })

    return c.json({
      jobId: created.jobId,
      status: created.runner ? ('leased' as const) : ('waiting' as const),
      runner: nativeRunnerRef(created.runner),
      jobSecret: created.jobSecret,
      selectedRunnerEpoch: created.selectedRunnerEpoch,
      selectedFactsHash: created.selectedFactsHash,
    } satisfies z.infer<typeof createNativeBuild.res>)
  })

  app.get('/:id', projectAuth(db), (c) => {
    // native 没有全局定时器；客户端 status/get 是可靠的惰性收敛点。唯一 runner 自然断线后，
    // 这一步会把无唤醒 waiting 转成 RUNNER_UNAVAILABLE/ENV_CHANGED，不允许永久悬挂。
    promoteWaitingNativeJobs(db)
    const projectId = c.get('project').projectId
    const row = db.select().from(nativeJobs).where(eq(nativeJobs.id, c.req.param('id'))).get()
    if (!row || row.projectId !== projectId) throw new ApiError('JOB_NOT_FOUND')
    return c.json(nativeJobSummary(db, row))
  })

  app.get('/', projectAuth(db), (c) => {
    promoteWaitingNativeJobs(db)
    const projectId = c.get('project').projectId
    const rows = db.select().from(nativeJobs).where(eq(nativeJobs.projectId, projectId)).orderBy(desc(nativeJobs.createdAt)).all()
    return c.json({ items: rows.map((row) => nativeJobSummary(db, row)) } satisfies z.infer<typeof listNativeBuilds.res>)
  })

  return app
}

export function nativeRunnersRoute(deps: AppDeps) {
  const { db, config } = deps
  const app = new Hono<{ Variables: AuthVariables }>()

  app.post('/register', bootstrapAuth(config), zValidator('json', registerNativeRunner.req, invalidBody), (c) => {
    const body = c.req.valid('json')
    const protocol = assertNativeProtocolCompatible((name) => c.req.header(name))
    const existing = db.select({ id: runners.id }).from(runners).where(eq(runners.name, body.name)).get()
    if (existing) throw new ApiError('NAME_TAKEN')

    const runnerId = newRunnerId()
    const runnerToken = newRunnerToken()
    db.transaction((tx) => {
      tx.insert(runners)
        .values({
          id: runnerId,
          name: body.name,
          hostname: body.hostname,
          httpUrl: body.httpUrl,
          labels: body.labels,
          maxConcurrent: 1,
          workspaceRoot: body.workspaceRoot,
          executorKind: 'native',
          nativeProtocolDigest: protocol.digest,
          nativeProtocolRevision: protocol.revision,
          nativeProtocolMinPeerRevision: protocol.minPeerRevision,
          nativeProtocolObservedAt: now(),
          createdAt: now(),
        })
        .run()
      tx.insert(tokens)
        .values({ id: newTokenId(), kind: 'runner', role: 'admin', hash: hashToken(runnerToken), runnerId, createdAt: now() })
        .run()
    }, { behavior: 'immediate' })
    return c.json({ runnerId, runnerToken } satisfies z.infer<typeof registerNativeRunner.res>)
  })

  app.post('/heartbeat', runnerAuth(db, { observeDockerProtocol: false }), zValidator('json', nativeHeartbeat.req, invalidBody), (c) => {
    const runnerId = c.get('runner').runnerId
    const body = c.req.valid('json')
    const runner = db.select().from(runners).where(eq(runners.id, runnerId)).get()
    if (!runner || runner.executorKind !== 'native') throw new ApiError('NOT_FOUND')
    observeNativeProtocolFromRequest(db, runnerId, (name) => c.req.header(name), deps.alertWatcher)
    if (body.epoch < runner.epoch) throw new ApiError('STALE_RUNNER_EPOCH')

    const calculatedHash = nativeFactsHash(body.facts)
    if (calculatedHash !== body.facts.factsHash) {
      throw new ApiError('INVALID_BODY', 'factsHash 不匹配 facts 内容')
    }

    const heartbeatAt = now()
    const graceClear = graceClearPatchOnHeartbeat(runner, body.epoch, heartbeatAt)
    const factsChanged = body.epoch !== runner.epoch || calculatedHash !== runner.nativeFactsHash
    const fenceExecutions = db.transaction((tx) => {
      const acknowledgedFence = body.fencedExecutionIds.length > 0
      if (acknowledgedFence) {
        tx.update(nativeJobs)
          .set({ fenceAckAt: heartbeatAt })
          .where(
            and(
              eq(nativeJobs.runnerId, runnerId),
              eq(nativeJobs.status, 'failed'),
              eq(nativeJobs.errorCode, 'RUNNER_ENV_CHANGED'),
              isNull(nativeJobs.fenceAckAt),
              inArray(nativeJobs.executionId, body.fencedExecutionIds),
            ),
          )
          .run()
      }

      tx.update(runners)
        .set({
          epoch: body.epoch,
          lastHeartbeatAt: heartbeatAt,
          nativeFacts: body.facts,
          nativeFactsHash: calculatedHash,
          nativeFactsObservedAt: body.facts.observedAt,
          ...graceClear,
        })
        .where(eq(runners.id, runnerId))
        .run()

      if (factsChanged) {
        const activeJobs = tx
          .select({ id: nativeJobs.id, executionId: nativeJobs.executionId })
          .from(nativeJobs)
          .where(and(eq(nativeJobs.runnerId, runnerId), inArray(nativeJobs.status, [...NATIVE_ACTIVE_STATUSES])))
          .all()
        for (const activeJob of activeJobs) {
          tx.update(nativeJobs)
            .set({
              status: 'failed',
              errorCode: 'RUNNER_ENV_CHANGED',
              error: 'runner epoch or facts changed during native execution',
              finishedAt: now(),
              // leased 且 executionId=null 时尚未给宿主下发任何 payload，不存在可等待的 fence ack；
              // 直接标记 fencing 已完成。只有真实 assigned/running execution 才保持 null 并占槽。
              fenceAckAt: activeJob.executionId === null ? now() : null,
            })
            .where(eq(nativeJobs.id, activeJob.id))
            .run()
        }
        promoteWaitingNativeJobsInTransaction(tx)
      } else if (acknowledgedFence) {
        // ack 才是释放被 fence execution 槽位的线性化点；随后同一事务才允许 waiting promotion。
        promoteWaitingNativeJobsInTransaction(tx)
      }

      return tx
        .select({ jobId: nativeJobs.id, executionId: nativeJobs.executionId })
        .from(nativeJobs)
        .where(
          and(
            eq(nativeJobs.runnerId, runnerId),
            eq(nativeJobs.status, 'failed'),
            eq(nativeJobs.errorCode, 'RUNNER_ENV_CHANGED'),
            isNotNull(nativeJobs.executionId),
            isNull(nativeJobs.fenceAckAt),
          ),
        )
        .all()
        .filter((job) => job.executionId !== null)
        .map((job) => ({ jobId: job.jobId, executionId: job.executionId! }))
    }, { behavior: 'immediate' })

    deps.alertWatcher.onNativeHeartbeat(runnerId, heartbeatAt)

    return c.json({ acceptedEpoch: body.epoch, factsHash: calculatedHash, fenceExecutions } satisfies z.infer<typeof nativeHeartbeat.res>)
  })

  return app
}

export function nativeJobsRoute(deps: AppDeps) {
  const { db } = deps
  const app = new Hono<{ Variables: AuthVariables }>()

  app.get('/next', runnerAuth(db, { observeDockerProtocol: false }), (c) => {
    const runnerId = c.get('runner').runnerId
    const runner = db.select().from(runners).where(eq(runners.id, runnerId)).get()
    if (!runner || runner.executorKind !== 'native') throw new ApiError('NOT_FOUND')
    observeNativeProtocolFromRequest(db, runnerId, (name) => c.req.header(name), deps.alertWatcher)

    const job = db.transaction((tx) => {
      const candidate = tx
        .select()
        .from(nativeJobs)
        .where(and(eq(nativeJobs.runnerId, runnerId), eq(nativeJobs.status, 'leased')))
        .orderBy(nativeJobs.createdAt)
        .get()
      if (!candidate) return null

      const admission = validateNativeLeaseForAssignment(tx, candidate, now())
      if (!admission.ok) {
        failNativeJob(tx, candidate, admission.errorCode, admission.error)
        promoteWaitingNativeJobsInTransaction(tx)
        return null
      }

      const executionId = newExecutionId()
      tx.update(nativeJobs)
        .set({ status: 'assigned', executionId, assignedAt: now() })
        .where(eq(nativeJobs.id, candidate.id))
        .run()

      return {
        jobId: candidate.id,
        executionId,
        jobSecret: candidate.jobSecret,
        projectId: candidate.projectId,
        project: candidate.project,
        workspaceTag: candidate.workspaceTag,
        target: candidate.target,
        simulatorHostArch: candidate.simulatorHostArch,
        selectedRunnerEpoch: candidate.selectedRunnerEpoch!,
        selectedFactsHash: candidate.selectedFactsHash!,
        nativeTargetCatalogRevision: admission.facts.nativeTargetCatalogRevision,
        wrapperDigest: admission.wrapperDigest,
        sourceDigest: candidate.sourceDigest,
      } satisfies NativeJobSpecV1
    }, { behavior: 'immediate' })

    // 领活也是 waiting 的唤醒点：先补 promotion，再用同一请求领取刚获 lease 的 job。
    if (!job) {
      promoteWaitingNativeJobs(db)
      return c.body(null, 204)
    }
    return c.json(job satisfies z.infer<typeof nativeJobsNext.res>)
  })

  app.post('/:id/status', runnerAuth(db, { observeDockerProtocol: false }), zValidator('json', postNativeJobStatus.req, invalidBody), (c) => {
    const runnerId = c.get('runner').runnerId
    const jobId = c.req.param('id')
    const body = c.req.valid('json')
    const job = db.select().from(nativeJobs).where(eq(nativeJobs.id, jobId)).get()
    const runner = db.select().from(runners).where(eq(runners.id, runnerId)).get()
    if (runner?.executorKind === 'native') observeNativeProtocolFromRequest(db, runnerId, (name) => c.req.header(name), deps.alertWatcher)
    const stale =
      !job ||
      !runner ||
      runner.executorKind !== 'native' ||
      job.runnerId !== runnerId ||
      job.executionId !== body.executionId ||
      job.status !== 'assigned' ||
      job.selectedRunnerEpoch !== body.epoch ||
      job.selectedFactsHash !== body.factsHash ||
      runner.epoch !== body.epoch ||
      runner.nativeFactsHash !== body.factsHash
    if (stale) return c.json({ accepted: false, stale: true, finalStatus: job?.status } satisfies z.infer<typeof postNativeJobStatus.res>)

    db.update(nativeJobs).set({ status: 'running' }).where(eq(nativeJobs.id, jobId)).run()
    return c.json({ accepted: true } satisfies z.infer<typeof postNativeJobStatus.res>)
  })

  app.post('/:id/result', runnerAuth(db, { observeDockerProtocol: false }), zValidator('json', postNativeJobResult.req, invalidBody), (c) => {
    const runnerId = c.get('runner').runnerId
    const jobId = c.req.param('id')
    const body = c.req.valid('json')
    const job = db.select().from(nativeJobs).where(eq(nativeJobs.id, jobId)).get()
    const runner = db.select().from(runners).where(eq(runners.id, runnerId)).get()
    if (runner?.executorKind === 'native') observeNativeProtocolFromRequest(db, runnerId, (name) => c.req.header(name), deps.alertWatcher)
    const stale =
      !job ||
      !runner ||
      runner.executorKind !== 'native' ||
      job.runnerId !== runnerId ||
      job.executionId !== body.executionId ||
      (job.status !== 'assigned' && job.status !== 'running') ||
      job.selectedRunnerEpoch !== body.epoch ||
      job.selectedFactsHash !== body.factsHash ||
      runner.epoch !== body.epoch ||
      runner.nativeFactsHash !== body.factsHash
    if (stale) return c.json({ accepted: false, stale: true, finalStatus: job?.status } satisfies z.infer<typeof postNativeJobResult.res>)

    // manifest 同源绑定校验在 stale 检查之后：先确认 executionId/factsHash/epoch 都对上了（本次
    // execution），再校验 manifest 本身携带的绑定字段与 execution-scoped staging 路径。顺序不能反
    // ——stale 先拦下 epoch/facts 漂移的旧 payload，manifest 校验只针对「同一个 execution 内部」
    // 的产物替换。
    if (body.manifest !== null) {
      assertManifestBindsToExecution(job, body.manifest)
      // §8.1「artifact 只从该 staging 目录收集，并定义精确基数」的后半句。放在这里而不是
      // runner 侧，是因为这条判据的威胁模型包含"runner 自己报错清单"——只有 manager 这一侧
      // 不可绕过；而它必须与 `assertManifestBindsToExecution` 分开，那条管"是不是这次的产物"，
      // 这条管"这次的产物长什么样才对"。
      assertManifestCardinality(job, body.manifest)
    }

    db.transaction((tx) => {
      tx.update(nativeJobs)
        .set({ status: body.status, error: body.error, errorCode: null, finishedAt: now(), artifactManifest: body.manifest === null ? null : JSON.stringify(body.manifest) })
        .where(eq(nativeJobs.id, jobId))
        .run()
      // 终态释放 slot 与 waiting promotion 是同一状态变更：不能先提交成功结果、再靠下一次
      // runner poll 才派下一条，否则这两个事实会在崩溃窗口里分裂。
      promoteWaitingNativeJobsInTransaction(tx)
    }, { behavior: 'immediate' })
    return c.json({ accepted: true } satisfies z.infer<typeof postNativeJobResult.res>)
  })

  return app
}
