// manager/schema/index.ts
//
// 汇总导出 + schema registry。registry 按稳定名字取 schema，供 fixture runner 动态执行
// （docs/testing/01-协议契约测试.md §8.1：schema registry 必须能按名字取到每个请求/响应 schema）。

export * from './common.ts'
export * from './errors.ts'
export * from './entities.ts'
export * from './api.ts'
export * from './events.ts'
export * from './network.ts'
export * from './telemetry.ts'
export * from './log-view.ts'
export * from './client-progress.ts'
import { clientProgressResponse } from './client-progress.ts'

import { errorFixture } from './errors.ts'
import {
  artifactInfo,
  jobSpec,
  nativeArtifactEntry,
  nativeArtifactManifest,
  nativeJobSpecV1,
  nativeJobSummary,
  runnerFactSnapshot,
  jobSummary,
  manifestEntry,
  runner,
  runnerHealthz,
  workspace,
} from './entities.ts'
import * as api from './api.ts'
import * as events from './events.ts'
import {
  bindNetworkEndpoint,
  capabilityLimits,
  capabilityVerificationKey,
  dataCapabilityPayload,
  endpointDescriptor,
  issueJobCapability,
  issueWorkspaceCapability,
  networkChallenge,
  networkParameters,
  updateNetworkAddress,
} from './network.ts'
import { telemetrySchemas } from './telemetry.ts'
import {
  logViewBatchEvent,
  logViewDoneEvent,
  logViewGapEvent,
  logViewMetaEvent,
  logViewQuery,
  logViewResetEvent,
  logViewRunnerError,
  logViewSnapshotEvent,
  logViewUnavailableEvent,
  logViewLine,
  logViewLiveLine,
} from './log-view.ts'

export const schemas = {
  // client 本机 API，不进任何 runner 控制摘要。
  ClientProgressResponse: clientProgressResponse,
  // ─── entities ───
  Runner: runner,
  Workspace: workspace,
  JobSummary: jobSummary,
  JobSpec: jobSpec,
  NativeJobSpecV1: nativeJobSpecV1,
  NativeJobSummary: nativeJobSummary,
  NativeArtifactEntry: nativeArtifactEntry,
  NativeArtifactManifest: nativeArtifactManifest,
  RunnerFactSnapshot: runnerFactSnapshot,
  ArtifactInfo: artifactInfo,
  RunnerHealthz: runnerHealthz,

  // ─── client → manager ───
  CreateBuildRequest: api.createBuild.req,
  CreateBuildResponse: api.createBuild.res,
  PutLeaseResponse: api.putLease.res,
  PostReadyRequest: api.postReady.req,
  PostReadyResponse: api.postReady.res,
  VerifyReservationRequest: api.verifyReservation.req,
  VerifyReservationResponse: api.verifyReservation.res,
  BuildSnapshot: api.buildSnapshot,
  CancelBuildResponse: api.cancelBuild.res,
  ForceReleaseResponse: api.forceRelease.res,
  ListBuildsResponse: api.listBuilds.res,
  PreferredRunnerResponse: api.preferredRunner.res,
  CreateNativeBuildRequest: api.createNativeBuild.req,
  CreateNativeBuildResponse: api.createNativeBuild.res,
  GetNativeBuildResponse: api.getNativeBuild.res,
  ListNativeBuildsResponse: api.listNativeBuilds.res,
  // 产物拉取观测（docs/design/20）：普通 client→manager schema，不进任何 runner control
  // contract，不牵动 baseline digest。
  PostArtifactPullObservationsRequest: api.postArtifactPullObservations.req,
  PostArtifactPullObservationsResponse: api.postArtifactPullObservations.res,

  // ─── runner → manager ───
  RegisterRunnerRequest: api.registerRunner.req,
  RegisterNativeRunnerRequest: api.registerNativeRunner.req,
  RegisterNativeRunnerResponse: api.registerNativeRunner.res,
  NativeHeartbeatRequest: api.nativeHeartbeat.req,
  NativeHeartbeatResponse: api.nativeHeartbeat.res,
  RegisterRunnerResponse: api.registerRunner.res,
  HeartbeatRequest: api.heartbeat.req,
  HeartbeatResponse: api.heartbeat.res,
  RunnerShuttingDownRequest: api.runnerShuttingDown.req,
  RunnerShuttingDownResponse: api.runnerShuttingDown.res,
  NativeJobsNextResponse: api.nativeJobsNext.res,
      PostNativeJobStatusRequest: api.postNativeJobStatus.req,
      PostNativeJobStatusResponse: api.postNativeJobStatus.res,
      PostNativeJobResultRequest: api.postNativeJobResult.req,
      PostNativeJobResultResponse: api.postNativeJobResult.res,
      PostJobStatusRequest: api.postJobStatus.req,
  PostJobStatusResponse: api.postJobStatus.res,
  PostJobResultRequest: api.postJobResult.req,
  PostJobResultResponse: api.postJobResult.res,
  AuthVerifyRequest: api.authVerify.req,
  AuthVerifyResponse: api.authVerify.res,
  ReportWorkspaceRequest: api.reportWorkspace.req,

  // ─── 远程求助会话（docs/design/36 §7）───
  CreateDebugSessionRequest: api.createDebugSession.req,
  CreateDebugSessionResponse: api.createDebugSession.res,
  DebugSessionEndReason: api.debugSessionEndReason,
  DebugSessionHostControlFrame: api.debugSessionHostControlFrame,
  DebugSessionJoinerControlFrame: api.debugSessionJoinerControlFrame,
  DebugSessionEndNotice: api.debugSessionEndNotice,

  // ─── 管理页面 /api/* ───
  CreateSessionRequest: api.createSession.req,
  CreateSessionResponse: api.createSession.res,
  DashboardResponse: api.dashboard.res,
  ListApiJobsResponse: api.listApiJobs.res,
  // docs/design/38 §5.2：hide / unhide 的 req 是同一个筛选器（三条件），res 是同一个三计数形状。
  // 两个方向各登记一份，是为了让"这个入口的契约是什么"在 registry 里能按名字查到，
  // 而不是共用一个名字、让读者去猜另一个入口用的是不是同一份。
  HideJobsRequest: api.hideJobs.req,
  HideJobsResponse: api.hideJobs.res,
  UnhideJobsRequest: api.unhideJobs.req,
  UnhideJobsResponse: api.unhideJobs.res,
  ApiRunnerItem: api.apiRunnerItem,
  ListApiRunnersResponse: api.listApiRunners.res,
  ListApiWorkspacesResponse: api.listApiWorkspaces.res,
  CreateTokenRequest: api.createToken.req,
  CreateTokenResponse: api.createToken.res,
  PatchRunnerRequest: api.patchRunner.req,
  ReclaimWorkspaceRequest: api.reclaimWorkspace.req,

  // ─── 调试与可观测 ───
  DebugJobResponse: api.debugJob.res,
  DebugQueuesResponse: api.debugQueues.res,
  DebugRunnerResponse: api.debugRunner.res,
  RunnerDebugStateResponse: api.runnerDebugState.res,
  RunnerDebugWorkspaceResponse: api.runnerDebugWorkspace.res,

  // ─── 开发机 ↔ runner：同步组 ───
  WorkspaceInitRequest: api.workspaceInit.req,
  WorkspaceInitResponse: api.workspaceInit.res,
  ManifestVersionResponse: api.manifestVersionResponse.res,
  ManifestResponse: api.manifestResponse.res,
  ManifestEntry: manifestEntry,
  ChangesetMeta: api.changeset.reqMeta,
  ChangesetResponse: api.changeset.res,
  ReserveRequest: api.reserve.req,
  ReserveResponse: api.reserve.res,
  GitRefsResponse: api.gitRefs.res,
  GitBundleApplyResponse: api.gitBundleApply.res,
  GitBaseRequest: api.gitBase.req,
  GitBaseResponse: api.gitBase.res,

  // ─── SSE events ───
  SnapshotEvent: events.snapshotEvent,
  AllocatedEvent: events.allocatedEvent,
  StatusEvent: events.statusEvent,
  QueueEvent: events.queueEvent,
  UncertainEvent: events.uncertainEvent,
  LogEvent: events.logEvent,
  DoneEvent: events.doneEvent,
  TunnelUnavailableEvent: events.tunnelUnavailableEvent,
  TunnelRequestFailedEvent: events.tunnelRequestFailedEvent,
  NotStartedYetEvent: events.notStartedYetEvent,
  NeverRanEvent: events.neverRanEvent,
  LogsGoneEvent: events.logsGoneEvent,

  // ─── Web log-view（独立可选能力，不进入旧 runner control digest）───
  LogViewLine: logViewLine,
  LogViewLiveLine: logViewLiveLine,
  LogViewQuery: logViewQuery,
  LogViewMetaEvent: logViewMetaEvent,
  LogViewSnapshotEvent: logViewSnapshotEvent,
  LogViewBatchEvent: logViewBatchEvent,
  LogViewGapEvent: logViewGapEvent,
  LogViewResetEvent: logViewResetEvent,
  LogViewRunnerError: logViewRunnerError,
  LogViewDoneEvent: logViewDoneEvent,
  LogViewUnavailableEvent: logViewUnavailableEvent,

  // ─── network（Iroh 数据面控制面合同，D 档 T02）───
  EndpointDescriptor: endpointDescriptor,
  CapabilityLimits: capabilityLimits,
  CapabilityVerificationKey: capabilityVerificationKey,
  DataCapabilityPayload: dataCapabilityPayload,
  NetworkChallengeResponse: networkChallenge.res,
  BindNetworkEndpointRequest: bindNetworkEndpoint.req,
  BindNetworkEndpointResponse: bindNetworkEndpoint.res,
  UpdateNetworkAddressRequest: updateNetworkAddress.req,
  UpdateNetworkAddressResponse: updateNetworkAddress.res,
  NetworkParametersResponse: networkParameters.res,
  IssueWorkspaceCapabilityRequest: issueWorkspaceCapability.req,
  IssueWorkspaceCapabilityResponse: issueWorkspaceCapability.res,
  IssueJobCapabilityRequest: issueJobCapability.req,
  IssueJobCapabilityResponse: issueJobCapability.res,

  // ─── telemetry（runner-telemetry-v1 optional capability，32 号 §四）───
  // 独立 optional 合同：绝不进 RUNNER_CONTROL_SCHEMA_NAMES（那是 baseline digest 的输入）。
  // 🔴 直接展开 `telemetrySchemas`（T3 复核 ④）：这样"注册"与"守卫遍历的集合"是同一个对象。
  ...telemetrySchemas,

  // ─── 错误响应 ───
  ErrorFixture: errorFixture,
} as const

export type SchemaName = keyof typeof schemas
