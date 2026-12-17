// manager/scripts/generate-fixture-manifest.ts
//
// 生成 fixtures/protocol/manifest.json —— 每个 fixture 的稳定 ID、对应 schema、valid/invalid、
// 语义标签（docs/testing/01-协议契约测试.md §2.1）。TS 与 Rust 两侧测试都遍历这份清单，
// 不允许手工分别枚举文件。
//
// 手写 fixture（语义标签需要人读语义才能写对）在下方 HAND_WRITTEN 数组里维护；
// 错误码族（fixtures/protocol/valid/errors/*.json，除 execution-lost.json 外）是机械生成物，
// 这里自动扫描目录追加，避免 35 条重复手打出错。
//
// 用法：
//   npm run fixture-manifest:generate —— 重新生成并覆盖 manifest.json
//   npm run fixture-manifest:check    —— 生成后 git diff --exit-code，检测"改了 fixture/
//                                         HAND_WRITTEN 数组忘了重新生成"（跟 schema:check
//                                         同一个套路，见 generate-schema.ts）
// 手动跑：npx tsx scripts/generate-fixture-manifest.ts（在 generate-schema / generate-error-fixtures 之后）
//
// 【这个闸门是 2026-08-18 补的，不是一直都有】补之前 HAND_WRITTEN 数组和 committed 的
// manifest.json 曾经不同步过（4 条 fixture 在磁盘和 committed manifest 里都存在，却漏在这份
// 源数组之外——当时是手改 manifest.json 忘了同步回来）：schema/*.json 有 schema:check 拦，
// manifest.json 当时没有对应的闸门拦，只能靠人肉/运气发现。这条命令存在的意义就是让这类漂移
// 下次直接在这里报错，不必等到有人顺手重新生成时才撞见。

import { readdirSync, writeFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

const __dirname = dirname(fileURLToPath(import.meta.url))
const FIXTURES_ROOT = join(__dirname, '..', '..', 'fixtures', 'protocol')

type Fixture = {
  id: string
  file: string
  schema: string
  valid: boolean
  assertions: string[]
  consumers?: string[]
}

const DEFAULT_CONSUMERS = ['manager', 'runner', 'client']

const HAND_WRITTEN: Fixture[] = [
  {"id":"manager-runner.execution-plan.conflicting-command","file":"invalid/manager-runner/job-spec-conflicting-command.json","schema":"JobSpec","valid":false,"assertions":["command 与 executionPlan 不能同时出现"]},
  // 多步骤协议的读写与拒绝语义。
{"id":"manager-runner.execution-plan.v1","file":"valid/manager-runner/job-spec-execution-plan.json","schema":"JobSpec","valid":true,"assertions":["command.length=0","executionPlan.script.length=2","executionPlan.beforeScript.length=1"]},
{"id":"manager-client.execution-plan.v1","file":"valid/manager-client/create-build-execution-plan.json","schema":"CreateBuildRequest","valid":true,"assertions":["command.length=0","config.executionPlan.script.length=2"]},
{"id":"manager-client.execution-plan.conflicting-command","file":"invalid/manager-client/execution-plan-conflicting-command.json","schema":"CreateBuildRequest","valid":false,"assertions":["command 与 executionPlan 互斥"]},
{"id":"manager-runner.empty-command","file":"invalid/manager-runner/job-spec-empty-command.json","schema":"JobSpec","valid":false,"assertions":["不能缺少两种命令来源"]},
{"id":"manager-runner.execution-plan.nul","file":"invalid/manager-runner/job-spec-plan-nul.json","schema":"JobSpec","valid":false,"assertions":["argv 不得含 NUL"]},
  // ─── manager-client ───
  {
    id: 'manager-client.create-build.leased.v1',
    file: 'valid/manager-client/create-build-leased.json',
    schema: 'CreateBuildResponse',
    valid: true,
    assertions: ['status=leased', 'runner!=null', 'wsPath!=null', 'leaseUntil!=null'],
  },
  {
    id: 'manager-client.create-build.waiting.v1',
    file: 'valid/manager-client/create-build-waiting.json',
    schema: 'CreateBuildResponse',
    valid: true,
    assertions: ['status=waiting', 'runner=null', 'wsPath=null', 'leaseUntil=null'],
  },
  {
    id: 'manager-client.build-snapshot.running.v1',
    file: 'valid/manager-client/build-snapshot-running.json',
    schema: 'BuildSnapshot',
    valid: true,
    assertions: ['status=running', 'runner!=null'],
  },
  {
    id: 'manager-client.build-snapshot.uncertain.v1',
    file: 'valid/manager-client/build-snapshot-uncertain.json',
    schema: 'BuildSnapshot',
    valid: true,
    assertions: ['uncertainSince!=null', 'status!=failed'],
  },
  {
    id: 'manager-client.build-snapshot.waiting.v1',
    file: 'valid/manager-client/build-snapshot-waiting.json',
    schema: 'BuildSnapshot',
    valid: true,
    assertions: ['status=waiting', 'runner=null', 'workspaceQueuePosition!=null'],
  },
  {
    id: 'manager-client.build-snapshot.queued.v1',
    file: 'valid/manager-client/build-snapshot-queued.json',
    schema: 'BuildSnapshot',
    valid: true,
    assertions: ['status=queued', 'runnerQueuePosition!=null'],
  },
  {
    id: 'manager-client.ready-with-reservation.v1',
    file: 'valid/manager-client/ready-with-reservation.json',
    schema: 'PostReadyRequest',
    valid: true,
    assertions: ['manifestVersion=44', 'reservationId=rsv_7h3k9m2p'],
  },
  {
    id: 'manager-client.put-lease-response.v1',
    file: 'valid/client-runner/put-lease-response.json',
    schema: 'PutLeaseResponse',
    valid: true,
    assertions: ['leaseUntil!=null'],
  },
  {
    id: 'manager-client.build-snapshot.running.as-snapshot-event.v1',
    file: 'valid/manager-client/build-snapshot-running.json',
    schema: 'SnapshotEvent',
    valid: true,
    // events.ts: snapshotEvent = buildSnapshot（同一个 zod 对象）——用同一份 fixture 文件走
    // SnapshotEvent 这个 schema 名，专门验证 review 发现的 BLOCKER 已修（Rust 侧
    // SnapshotEvent::validate_semantics 委托给 BuildSnapshot 的实现，而不是没有校验）。
    assertions: ['status=running', 'runner!=null'],
  },

  // ─── native v2 ───
  {
    id: 'native.create-simulator-build.v2',
    file: 'valid/native/create-simulator-build.json',
    schema: 'CreateNativeBuildRequest',
    valid: true,
    assertions: ['target=ios.simulator-build', 'simulatorHostArch=arm64'],
  },
  {
    id: 'native.runner-facts.snapshot.v2',
    file: 'valid/native/runner-fact-snapshot.json',
    schema: 'RunnerFactSnapshot',
    valid: true,
    assertions: ['xcodeBuildVersion=17C519', 'simulatorRuntimeInstalled=true', 'metalToolchainInstalled=true', 'cocoaPods.ready=true', 'signing.ready=true'],
  },
  {
    id: 'native.job-spec.simulator.v2',
    file: 'valid/native/native-job-spec-simulator.json',
    schema: 'NativeJobSpecV1',
    valid: true,
    assertions: ['target=ios.simulator-build', 'simulatorHostArch=arm64', 'selectedRunnerEpoch=7', 'selectedFactsHash!=null'],
  },
  {
    id: 'native.create-simulator-without-host-arch.invalid.v2',
    file: 'invalid/native/create-simulator-without-host-arch.json',
    schema: 'CreateNativeBuildRequest',
    valid: false,
    assertions: ['simulator target requires client install-host arch'],
  },
  {
    id: 'native.create-device-with-host-arch.invalid.v2',
    file: 'invalid/native/create-device-with-host-arch.json',
    schema: 'CreateNativeBuildRequest',
    valid: false,
    assertions: ['only simulator target accepts simulatorHostArch'],
  },

  // ─── manager-runner ───
  {
    id: 'manager-runner.register-runner.v1',
    file: 'valid/manager-runner/register-runner.json',
    schema: 'RegisterRunnerResponse',
    valid: true,
    assertions: [],
  },
  {
    id: 'manager-runner.heartbeat.active.v1',
    file: 'valid/manager-runner/heartbeat-active.json',
    schema: 'HeartbeatRequest',
    valid: true,
    assertions: ['epoch=7', 'activeJobs.length=1'],
  },
  {
    id: 'manager-runner.heartbeat.reconcile-response.v1',
    file: 'valid/manager-runner/heartbeat-reconcile-response.json',
    schema: 'HeartbeatResponse',
    valid: true,
    // releasedReservations 字段已删除（评审后的设计变更，全量同步模型，见
    // docs/runner/02-API设计.md「续期：随心跳对账，不设独立 endpoint」）。
    assertions: ['activeReservations.length=1'],
  },
  {
    id: 'manager-runner.job-spec.dockerfile.v1',
    file: 'valid/manager-runner/job-spec-dockerfile.json',
    schema: 'JobSpec',
    valid: true,
    assertions: ['deviceId!=null', 'project!=null', 'executionId!=null', 'reservationId!=null'],
  },
  {
    id: 'manager-runner.result.succeeded.v1',
    file: 'valid/manager-runner/result-succeeded.json',
    schema: 'PostJobResultRequest',
    valid: true,
    assertions: ['status=succeeded', 'executionId!=null'],
  },
  {
    id: 'manager-runner.result.stale.v1',
    file: 'valid/manager-runner/result-stale.json',
    schema: 'PostJobResultResponse',
    valid: true,
    assertions: ['stale=true', 'finalStatus=canceled'],
  },
  {
    id: 'manager-runner.verify-reservation.request.v1',
    file: 'valid/manager-runner/verify-reservation-request.json',
    schema: 'VerifyReservationRequest',
    valid: true,
    assertions: ['manifestVersion=44', 'reservationId=rsv_7h3k9m2p'],
  },
  {
    id: 'manager-runner.verify-reservation.response.v1',
    file: 'valid/manager-runner/verify-reservation-response.json',
    schema: 'VerifyReservationResponse',
    valid: true,
    assertions: ['ok=true', 'projectId=prj_k3jf9s02mfk1'],
  },
  {
    id: 'manager-runner.post-job-status.assigned.v1',
    file: 'valid/manager-runner/post-job-status-request-assigned.json',
    schema: 'PostJobStatusRequest',
    valid: true,
    assertions: ['status=assigned', 'phase=image-build'],
  },
  {
    id: 'manager-runner.post-job-status.running.v1',
    file: 'valid/manager-runner/post-job-status-request-running.json',
    schema: 'PostJobStatusRequest',
    valid: true,
    assertions: ['status=running'],
  },

  // ─── client-runner ───
  {
    id: 'client-runner.workspace-init.request.v1',
    file: 'valid/client-runner/workspace-init.json',
    schema: 'WorkspaceInitRequest',
    valid: true,
    assertions: ['syncRulesHash!=null'],
  },
  {
    id: 'client-runner.workspace-init.response.v1',
    file: 'valid/client-runner/workspace-init-response.json',
    schema: 'WorkspaceInitResponse',
    valid: true,
    assertions: ['rebuilt=true'],
  },
  {
    id: 'client-runner.manifest-with-mode.v1',
    file: 'valid/client-runner/manifest-with-mode.json',
    schema: 'ManifestResponse',
    valid: true,
    assertions: ['entries[1].mode=493'],
  },
  {
    id: 'client-runner.changeset-meta.v1',
    file: 'valid/client-runner/changeset-meta.json',
    schema: 'ChangesetMeta',
    valid: true,
    assertions: ['baseVersion=42', 'upserts.length=1', 'deletes.length=1'],
  },
  {
    id: 'client-runner.reserve.v1',
    file: 'valid/client-runner/reserve.json',
    schema: 'ReserveResponse',
    valid: true,
    assertions: ['manifestVersion=44'],
  },
  {
    id: 'client-runner.reserve.request.v1',
    file: 'valid/client-runner/reserve-request.json',
    schema: 'ReserveRequest',
    valid: true,
    assertions: ['manifestVersion=44'],
  },
  {
    id: 'client-runner.git-refs.v1',
    file: 'valid/client-runner/git-refs.json',
    schema: 'GitRefsResponse',
    valid: true,
    assertions: [],
  },
  {
    id: 'client-runner.git-bundle-apply.v1',
    file: 'valid/client-runner/git-bundle-apply.json',
    schema: 'GitBundleApplyResponse',
    valid: true,
    assertions: ['applied=true'],
  },
  {
    id: 'client-runner.git-base.request.v1',
    file: 'valid/client-runner/git-base-request.json',
    schema: 'GitBaseRequest',
    valid: true,
    assertions: [],
  },
  {
    id: 'client-runner.git-base.response.v1',
    file: 'valid/client-runner/git-base.json',
    schema: 'GitBaseResponse',
    valid: true,
    assertions: ['manifestVersion=44'],
  },

  // ─── network（Iroh 数据面控制面合同，D 档 T02）───
  {
    id: 'network.endpoint-descriptor.v1',
    file: 'valid/network/endpoint-descriptor.json',
    schema: 'EndpointDescriptor',
    valid: true,
    assertions: ['relayUrls.length=1', 'dataPlaneVersions.length=1'],
  },
  {
    id: 'network.challenge-response.v1',
    file: 'valid/network/network-challenge-response.json',
    schema: 'NetworkChallengeResponse',
    valid: true,
    assertions: ['challengeId!=null', 'expiresAt!=null'],
  },
  {
    id: 'network.bind-endpoint-request.v1',
    file: 'valid/network/bind-network-endpoint-request.json',
    schema: 'BindNetworkEndpointRequest',
    valid: true,
    assertions: ['endpointId!=null', 'challengeId!=null'],
  },
  {
    id: 'network.bind-endpoint-response.v1',
    file: 'valid/network/bind-network-endpoint-response.json',
    schema: 'BindNetworkEndpointResponse',
    valid: true,
    assertions: ['endpointId!=null', 'boundAt!=null'],
  },
  {
    id: 'network.parameters-response.v1',
    file: 'valid/network/network-parameters-response.json',
    schema: 'NetworkParametersResponse',
    valid: true,
    assertions: ['dataPlaneWireVersion=1', 'capabilityKeys.length=1'],
  },
  {
    id: 'network.capability-workspace.v1',
    file: 'valid/network/capability-workspace.json',
    schema: 'DataCapabilityPayload',
    valid: true,
    assertions: ['scope=workspace', 'jobId=null', 'operations.length=3'],
  },
  {
    id: 'network.capability-job.v1',
    file: 'valid/network/capability-job.json',
    schema: 'DataCapabilityPayload',
    valid: true,
    assertions: ['scope=job', 'jobId!=null'],
  },
  {
    id: 'network.issue-workspace-capability-request.v1',
    file: 'valid/network/issue-workspace-capability-request.json',
    schema: 'IssueWorkspaceCapabilityRequest',
    valid: true,
    assertions: ['project!=null', 'operations.length=3', 'dataPlaneVersion=1'],
  },
  {
    id: 'network.issue-workspace-capability-response.v1',
    file: 'valid/network/issue-workspace-capability-response.json',
    schema: 'IssueWorkspaceCapabilityResponse',
    valid: true,
    assertions: ['runnerId!=null', 'expiresAt!=null'],
  },
  {
    id: 'network.issue-job-capability-request.v1',
    file: 'valid/network/issue-job-capability-request.json',
    schema: 'IssueJobCapabilityRequest',
    valid: true,
    assertions: ['operations.length=2', 'dataPlaneVersion=1'],
  },
  {
    id: 'network.issue-job-capability-response.v1',
    file: 'valid/network/issue-job-capability-response.json',
    schema: 'IssueJobCapabilityResponse',
    valid: true,
    assertions: ['runnerId!=null', 'expiresAt!=null'],
  },

  // ─── health ───
  {
    id: 'health.runner-healthz.ok.v1',
    file: 'valid/health/runner-healthz-ok.json',
    schema: 'RunnerHealthz',
    valid: true,
    assertions: ['status=ok', 'camelCase'],
  },
  {
    id: 'health.runner-healthz.degraded.v1',
    file: 'valid/health/runner-healthz-degraded.json',
    schema: 'RunnerHealthz',
    valid: true,
    assertions: ['status=degraded', 'managerReachable=false'],
  },

  // ─── admin-debug ───
  {
    id: 'admin-debug.runner-debug-state.v1',
    file: 'valid/admin-debug/runner-debug-state.json',
    schema: 'RunnerDebugStateResponse',
    valid: true,
    assertions: [],
  },
  {
    id: 'admin-debug.runner-debug-workspace.v1',
    file: 'valid/admin-debug/runner-debug-workspace.json',
    schema: 'RunnerDebugWorkspaceResponse',
    valid: true,
    assertions: ['buildLocked=true'],
  },
  {
    id: 'admin-debug.manager-debug-job.v1',
    file: 'valid/admin-debug/manager-debug-job.json',
    schema: 'DebugJobResponse',
    valid: true,
    assertions: ['fence.cancelFenced=false'],
  },
  {
    id: 'admin-debug.manager-debug-queues.v1',
    file: 'valid/admin-debug/manager-debug-queues.json',
    schema: 'DebugQueuesResponse',
    valid: true,
    assertions: ['workspaceQueues[0].waiting.length=2'],
  },
  {
    id: 'admin-debug.manager-debug-runner.v1',
    file: 'valid/admin-debug/manager-debug-runner.json',
    schema: 'DebugRunnerResponse',
    valid: true,
    assertions: ['online=true'],
  },
  {
    id: 'admin-debug.list-api-runners.v1',
    file: 'valid/admin-debug/list-api-runners.json',
    schema: 'ListApiRunnersResponse',
    valid: true,
    assertions: ['items.length=1', 'items[0].diskFreePct=62.5'],
  },

  // ─── events ───
  {
    id: 'events.allocated.v1',
    file: 'valid/events/allocated.json',
    schema: 'AllocatedEvent',
    valid: true,
    assertions: [],
  },
  {
    id: 'events.queue.waiting.v1',
    file: 'valid/events/queue-waiting.json',
    schema: 'QueueEvent',
    valid: true,
    assertions: ['workspaceQueuePosition!=null', 'runnerQueuePosition=null'],
  },
  {
    id: 'events.queue.runner.v1',
    file: 'valid/events/queue-runner.json',
    schema: 'QueueEvent',
    valid: true,
    assertions: ['workspaceQueuePosition=null', 'runnerQueuePosition!=null'],
  },
  {
    id: 'events.uncertain.v1',
    file: 'valid/events/uncertain.json',
    schema: 'UncertainEvent',
    valid: true,
    assertions: [],
  },
  {
    id: 'events.done.v1',
    file: 'valid/events/done.json',
    schema: 'DoneEvent',
    valid: true,
    assertions: ['status=succeeded'],
  },
  {
    id: 'events.status.v1',
    file: 'valid/events/status.json',
    schema: 'StatusEvent',
    valid: true,
    assertions: ['status=running'],
  },
  {
    id: 'events.log.v1',
    file: 'valid/events/log.json',
    schema: 'LogEvent',
    valid: true,
    assertions: ['seq=187'],
  },

  // ─── errors：execution-lost 是唯一手写的（EXECUTION_LOST 是 job.errorCode 命名空间，
  //     不是 HTTP 错误响应 code，见 common.ts jobErrorCode 与 errors.ts errorCode 的区分）───
  {
    id: 'errors.execution-lost.v1',
    file: 'valid/errors/execution-lost.json',
    schema: 'DoneEvent',
    valid: true,
    assertions: ['errorCode=EXECUTION_LOST', 'status=failed'],
  },

  // ─── invalid/network（D 档 T02：capability superRefine 反证 + 结构反证）───
  {
    id: 'invalid.network.capability-workspace-with-job.v1',
    file: 'invalid/network/capability-workspace-with-job.json',
    schema: 'DataCapabilityPayload',
    valid: false,
    assertions: ['workspace scope must have jobId=null'],
  },
  {
    id: 'invalid.network.capability-job-without-job.v1',
    file: 'invalid/network/capability-job-without-job.json',
    schema: 'DataCapabilityPayload',
    valid: false,
    assertions: ['job scope must have jobId!=null'],
  },
  {
    id: 'invalid.network.capability-workspace-forbidden-op.v1',
    file: 'invalid/network/capability-workspace-forbidden-op.json',
    schema: 'DataCapabilityPayload',
    valid: false,
    assertions: ['workspace scope must not contain proxy.tcp'],
  },
  {
    id: 'invalid.network.capability-expiry-not-after.v1',
    file: 'invalid/network/capability-expiry-not-after.json',
    schema: 'DataCapabilityPayload',
    valid: false,
    assertions: ['expiresAt must be after notBefore'],
  },
  {
    id: 'invalid.network.capability-unknown-operation.v1',
    file: 'invalid/network/capability-unknown-operation.json',
    schema: 'DataCapabilityPayload',
    valid: false,
    assertions: ['unknown operation rejected'],
  },
  {
    id: 'invalid.network.endpoint-descriptor-bad-endpoint-id.v1',
    file: 'invalid/network/endpoint-descriptor-bad-endpoint-id.json',
    schema: 'EndpointDescriptor',
    valid: false,
    assertions: ['endpointId must be 64 lowercase hex'],
  },

  // ─── invalid/camel-case ───
  {
    id: 'invalid.camel-case.job-spec-snake-case.v1',
    file: 'invalid/camel-case/job_spec_snake_case.json',
    schema: 'JobSpec',
    valid: false,
    assertions: ['snake_case keys rejected'],
  },
  {
    id: 'invalid.camel-case.heartbeat-snake-case.v1',
    file: 'invalid/camel-case/heartbeat_snake_case.json',
    schema: 'HeartbeatRequest',
    valid: false,
    assertions: ['snake_case keys rejected'],
  },

  // ─── invalid/conditional ───
  {
    id: 'invalid.conditional.waiting-with-runner.v1',
    file: 'invalid/conditional/waiting_with_runner.json',
    schema: 'CreateBuildResponse',
    valid: false,
    assertions: ['status=waiting must have runner=null'],
  },
  {
    id: 'invalid.conditional.leased-without-runner.v1',
    file: 'invalid/conditional/leased_without_runner.json',
    schema: 'CreateBuildResponse',
    valid: false,
    assertions: ['status=leased must have runner!=null'],
  },
  {
    id: 'invalid.conditional.ready-without-reservation.v1',
    file: 'invalid/conditional/ready_without_reservation.json',
    schema: 'PostReadyRequest',
    valid: false,
    assertions: ['reservationId missing'],
  },
  {
    id: 'invalid.conditional.result-without-execution-id.v1',
    file: 'invalid/conditional/result_without_execution_id.json',
    schema: 'PostJobResultRequest',
    valid: false,
    assertions: ['executionId missing'],
  },
  // fixture-manifest:check 闸门补的漂移修复（2026-08-18），理由同下面 invalid/security 那两条。
  {
    id: 'invalid.conditional.list-api-runners-out-of-range-disk-free-pct.v1',
    file: 'invalid/conditional/list-api-runners-out-of-range-disk-free-pct.json',
    schema: 'ListApiRunnersResponse',
    valid: false,
    assertions: [
      'items[0].diskFreePct=150 超出 0..=100（容器级联校验：数组元素类型是 typify 独立生成的 ListApiRunnersResponseItemsItem，不是 Runner）',
    ],
  },

  // ─── invalid/enum ───
  {
    id: 'invalid.enum.unknown-job-status.v1',
    file: 'invalid/enum/unknown-job-status.json',
    schema: 'BuildSnapshot',
    valid: false,
    assertions: ['status="pending" not in 11-value enum'],
  },
  {
    id: 'invalid.enum.unknown-sync-mode.v1',
    file: 'invalid/enum/unknown-sync-mode.json',
    schema: 'PostReadyRequest',
    valid: false,
    assertions: ['syncStats.mode="rsync" not in enum'],
  },

  // ─── invalid/security ───
  {
    id: 'invalid.security.unsafe-mode-setuid.v1',
    file: 'invalid/security/unsafe-mode-setuid.json',
    schema: 'ManifestEntry',
    valid: false,
    assertions: ['mode=2541 (0o4755, setuid bit) exceeds 0o777'],
  },
  {
    id: 'invalid.security.docker-args-privileged.v1',
    file: 'invalid/security/docker-args-privileged.json',
    schema: 'CreateBuildRequest',
    valid: false,
    assertions: ['dockerArgs.privileged is not an allowed key'],
  },
  // 下面这两条是 fixture-manifest:check 闸门补的漂移修复（2026-08-18）：文件早就在磁盘上、
  // 也早就在 committed 的 manifest.json 里，唯独没进这份生成脚本的源数组——上次手改 manifest.json
  // 忘了同步回来，闸门补上后这类漂移会在 CI 直接报错，不会再靠"运气好、顺手重新生成了一次"才发现。
  {
    id: 'invalid.security.changeset-meta-unsafe-mode-setuid.v1',
    file: 'invalid/security/changeset-meta-unsafe-mode-setuid.json',
    schema: 'ChangesetMeta',
    valid: false,
    assertions: ['upserts[0].mode=2541 (0o4755, setuid bit) exceeds 0o777'],
  },
  {
    id: 'invalid.security.manifest-response-unsafe-mode-setuid.v1',
    file: 'invalid/security/manifest-response-unsafe-mode-setuid.json',
    schema: 'ManifestResponse',
    valid: false,
    assertions: ['entries[0].mode=2541 (0o4755, setuid bit) exceeds 0o777'],
  },

  // ─── invalid/conditional：BuildSnapshot 的 4 条 superRefine 分支（review 发现零覆盖）───
  {
    id: 'invalid.conditional.build-snapshot-waiting-with-runner.v1',
    file: 'invalid/conditional/build-snapshot-waiting-with-runner.json',
    schema: 'BuildSnapshot',
    valid: false,
    assertions: ['status=waiting must have runner=null'],
  },
  {
    // 同一份反例样本，走 SnapshotEvent 这个 schema 名——闭环验证 BLOCKER 修复：
    // Rust 侧 SnapshotEvent::validate_semantics 委托给 BuildSnapshot 后，真的会拒绝
    // 同样的非法内容（不只是"能接受合法样本"，拒绝路径也要对得上）。
    id: 'invalid.conditional.build-snapshot-waiting-with-runner.as-snapshot-event.v1',
    file: 'invalid/conditional/build-snapshot-waiting-with-runner.json',
    schema: 'SnapshotEvent',
    valid: false,
    assertions: ['status=waiting must have runner=null'],
  },
  {
    id: 'invalid.conditional.build-snapshot-waiting-without-queue-position.v1',
    file: 'invalid/conditional/build-snapshot-waiting-without-queue-position.json',
    schema: 'BuildSnapshot',
    valid: false,
    assertions: ['status=waiting must have workspaceQueuePosition!=null'],
  },
  {
    id: 'invalid.conditional.build-snapshot-running-without-runner.v1',
    file: 'invalid/conditional/build-snapshot-running-without-runner.json',
    schema: 'BuildSnapshot',
    valid: false,
    assertions: ['status!=waiting must have runner!=null'],
  },
  {
    id: 'invalid.conditional.build-snapshot-queued-without-runner-queue-position.v1',
    file: 'invalid/conditional/build-snapshot-queued-without-runner-queue-position.json',
    schema: 'BuildSnapshot',
    valid: false,
    assertions: ['status=queued must have runnerQueuePosition!=null'],
  },
  {
    id: 'invalid.conditional.build-snapshot-both-queue-positions-set.v1',
    file: 'invalid/conditional/build-snapshot-both-queue-positions-set.json',
    schema: 'BuildSnapshot',
    valid: false,
    assertions: ['workspaceQueuePosition and runnerQueuePosition cannot both be non-null'],
  },

  // ─── invalid/conditional：C1 冻结修订（version → manifestVersion）的直接反例 ───
  {
    id: 'invalid.conditional.reserve-request-old-version-field.v1',
    file: 'invalid/conditional/reserve-request-old-version-field.json',
    schema: 'ReserveRequest',
    valid: false,
    assertions: ['old field name "version" rejected, must be manifestVersion'],
  },
  {
    id: 'invalid.conditional.verify-reservation-request-old-version-field.v1',
    file: 'invalid/conditional/verify-reservation-request-old-version-field.json',
    schema: 'VerifyReservationRequest',
    valid: false,
    assertions: ['old field name "version" rejected, must be manifestVersion'],
  },

  // ─── invalid/conditional：PostJobStatusRequest 唯一的条件语义（review 发现零覆盖）───
  {
    id: 'invalid.conditional.post-job-status-assigned-without-phase.v1',
    file: 'invalid/conditional/post-job-status-request-assigned-without-phase.json',
    schema: 'PostJobStatusRequest',
    valid: false,
    assertions: ['status=assigned must have phase'],
  },
]

// 错误码族：自动扫描 valid/errors/*.json（execution-lost.json 已在 HAND_WRITTEN 里手写，跳过）
const errorsDir = join(FIXTURES_ROOT, 'valid', 'errors')
const errorFixtures: Fixture[] = readdirSync(errorsDir)
  .filter((f) => f.endsWith('.json') && f !== 'execution-lost.json')
  .sort()
  .map((f) => {
    const slug = f.replace(/\.json$/, '')
    return {
      id: `errors.${slug}.v1`,
      file: `valid/errors/${f}`,
      schema: 'ErrorFixture',
      valid: true,
      assertions: ['httpStatus matches code (ERROR_HTTP_STATUS)'],
    }
  })

const fixtures = [...HAND_WRITTEN, ...errorFixtures].map((f) => ({
  ...f,
  consumers: f.consumers ?? DEFAULT_CONSUMERS,
}))

writeFileSync(
  join(FIXTURES_ROOT, 'manifest.json'),
  JSON.stringify({ fixtures }, null, 2) + '\n',
  'utf8',
)

console.log(`manifest.json: ${fixtures.length} 条（valid ${fixtures.filter((f) => f.valid).length} / invalid ${fixtures.filter((f) => !f.valid).length}）`)
