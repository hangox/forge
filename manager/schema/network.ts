// manager/schema/network.ts
//
// D 档（Iroh 内置网络）的数据面协议 zod 类型，冻结在 docs/design/13-01-Iroh协议与Capability实现.md
// 第四节。client↔runner 的 Iroh 数据面不经过 HTTP JSON body（走 framing，见 13-01 第七节），这里
// 的 schema 是**控制面侧**的网络合同：manager 签发的 capability payload、Endpoint 绑定/challenge、
// network parameters 等 manager↔client/runner 的 HTTP 往返类型。
//
// 命名一律 camelCase（全局冻结约定）；ID 带单位/类型前缀，字符串标识符只锁 regex 不锁长度。
// 与 common.ts 的 projectId/jobId/runnerId/timestampMs 直接复用，不重复定义。

import { z } from 'zod'
import { jobId, projectId, runnerId, timestampMs } from './common.ts'

// ─────────────────────────────────────────────
// 基础标识符（13-01 §4.1）
// ─────────────────────────────────────────────

// EndpointId 用 Iroh PublicKey::Display 的 64 位小写十六进制，不在 wire 上混用 z-base-32。
export const endpointId = z.string().regex(/^[a-f0-9]{64}$/)
export const capabilityId = z.string().regex(/^cap_[A-Za-z0-9_-]{12}$/)
export const sessionId = z.string().regex(/^ses_[A-Za-z0-9_-]{12}$/)
export const requestId = z.string().regex(/^req_[A-Za-z0-9_-]{12}$/)
export const keyId = z.string().regex(/^cap-key-[a-f0-9]{16}$/)
// base64url：不含 padding 的 URL 安全字符集。decode 后仍要在消费方检查字节长度（nonce 32、
// signature 64），这里只锁字符集。
export const base64Url = z.string().regex(/^[A-Za-z0-9_-]+$/)

// ─────────────────────────────────────────────
// Endpoint descriptor（13-01 §4.2）
// ─────────────────────────────────────────────

// relayUrls 的上限——原是字面量 8，2026-09-06 relay 别名分组（docs/manager/08 方案①c）
// 抽成具名常量：manager 响应 capability 请求时会把 runner 上报的 relayUrls 按 group_key
// 展开成组内全部 active URL（lib/relay-list.ts::expandRelayAliases），展开结果同样受这个
// 上限约束（超限 fail-closed 拒绝，不隐式截断），两处共用同一个数字才不会漂移。数值本身
// 不变（仍是 8）——生成的 JSON Schema/wire digest 不受影响。
export const MAX_ENDPOINT_RELAY_URLS = 8

export const endpointDescriptor = z.object({
  endpointId,
  relayUrls: z.array(z.string().url()).max(MAX_ENDPOINT_RELAY_URLS),
  directAddresses: z.array(z.string().min(1)).max(32),
  dataPlaneVersions: z.array(z.number().int().positive()).min(1),
  updatedAt: timestampMs,
})
export type EndpointDescriptor = z.infer<typeof endpointDescriptor>

// ─────────────────────────────────────────────
// Endpoint challenge / binding（13-01 §4.3）
// ─────────────────────────────────────────────
export const networkChallenge = {
  // 决策 A：机器登记时 entityId = endpointId（client 先建 key 再申请 challenge），随请求报。
  req: z.object({ endpointId }),
  res: z.object({
    challengeId: z.string().regex(/^nch_[A-Za-z0-9_-]{12}$/),
    nonce: base64Url,
    expiresAt: timestampMs,
  }),
}

export const bindNetworkEndpoint = {
  req: z.object({
    endpointId,
    challengeId: z.string().regex(/^nch_[A-Za-z0-9_-]{12}$/),
    signature: base64Url,
    label: z.string().min(1).nullable().optional(), // 机器登记时的 hostname（仅展示）
    replace: z.boolean().default(false),
  }),
  res: z.object({ endpointId, boundAt: timestampMs }),
}

// 地址上报（13-02 §6.3，D 档 T09）：请求体就是 endpointDescriptor（runner 上报自己当前的
// relayUrls/directAddresses/dataPlaneVersions），响应是空 ack（runner 侧 update_network_address
// 返回 Result<()>，无 body）。13-01 §3.1 的 contract 引用了这两个 schema 名。
export const updateNetworkAddress = {
  req: endpointDescriptor,
  res: z.object({}),
}

// ─────────────────────────────────────────────
// Manager capability 公钥 / network parameters（13-01 §4.4）
// ─────────────────────────────────────────────
export const capabilityVerificationKey = z.object({
  kid: keyId,
  publicKey: endpointId, // 同为 32-byte Ed25519 公钥的 hex 表示
  notBefore: timestampMs,
  notAfter: timestampMs.nullable(),
})
export type CapabilityVerificationKey = z.infer<typeof capabilityVerificationKey>

export const networkParameters = {
  res: z.object({
    // 13-01 §4.4 文档写 `z.literal(DATA_PLANE_WIRE_VERSION)`，但 protocol.ts 里
    // `DATA_PLANE_WIRE_VERSION = 1` 没加 `as const`（类型是 number 不是字面量 1），
    // `z.literal(number)` 编译不过，只能硬编码 1。运行时完全等价；等将来给 protocol.ts
    // 的常量补 `as const` 后，这里可改回 `z.literal(DATA_PLANE_WIRE_VERSION)` 恢复单一真相源。
    dataPlaneWireVersion: z.literal(1),
    alpn: z.literal('forge/data/1'),
    relayUrls: z.array(z.string().url()).min(1),
    // relay shared_token（自建 relay 用 access.shared_token 鉴权时，client/runner 连 relay
    // 要带的 auth token；13-05 §4.2）。relay 可选/不鉴权时为 null——nullable 而非 optional，
    // 让 wire 上字段恒存在（T12 留白，T20 relay-only 场景补齐）。
    relayAuthToken: z.string().min(1).nullable(),
    capabilityKeys: z.array(capabilityVerificationKey).min(1),
    endpointAddressTtlSeconds: z.number().int().positive(),
  }),
}

// ─────────────────────────────────────────────
// Operation 枚举（13-01 §4.5）
// ─────────────────────────────────────────────
export const DATA_OPERATIONS = [
  'sync.workspace-init',
  'sync.manifest-version',
  'sync.manifest',
  'sync.changeset',
  'sync.full',
  'git.refs',
  'git.bundle',
  'git.base',
  'workspace.reserve',
  'job.logs',
  'job.artifact',
  'job.sync-files',
  'proxy.tcp',
] as const

export const dataOperation = z.enum(DATA_OPERATIONS)
export type DataOperation = z.infer<typeof dataOperation>

// ─────────────────────────────────────────────
// Capability payload（13-01 §4.6）
// ─────────────────────────────────────────────
export const capabilityLimits = z.object({
  maxConcurrentStreams: z.number().int().positive().max(256),
  maxBulkStreams: z.number().int().positive().max(16),
  maxRequestBytes: z.number().int().nonnegative(),
})

// workspace capability 不得携带的 operation（13-01 §4.6 superRefine）：job 级资源、proxy.tcp
// 都是 job 级能力，workspace 级签发越界。reserve 不在其中——它是 T21e 从 job 级迁过来的
// workspace 语义（冻结 workspace 某 manifest 版本），跟 sync 同一层。
const WORKSPACE_FORBIDDEN_OPERATIONS: readonly DataOperation[] = [
  'job.logs',
  'job.artifact',
  'job.sync-files',
  'proxy.tcp',
]

export const dataCapabilityPayload = z
  .object({
    version: z.literal(1),
    capabilityId,
    kid: keyId,
    issuer: z.literal('forge-manager'),
    audience: z.literal('forge-data'),
    scope: z.enum(['workspace', 'job']),
    projectId,
    project: z.string().min(1),
    workspaceTag: z.string().min(1).nullable(), // 决策 C：workspace scope 填工作目录分片 id；job scope 为 null
    clientEndpointId: endpointId,
    runnerId,
    runnerEndpointId: endpointId,
    jobId: jobId.nullable(),
    operations: z.array(dataOperation).min(1),
    limits: capabilityLimits,
    notBefore: timestampMs,
    expiresAt: timestampMs,
  })
  .superRefine((value, ctx) => {
    if (value.scope === 'workspace' && value.jobId !== null) {
      ctx.addIssue({ code: 'custom', path: ['jobId'], message: 'workspace capability 的 jobId 必须为 null' })
    }
    if (value.scope === 'job' && value.jobId === null) {
      ctx.addIssue({ code: 'custom', path: ['jobId'], message: 'job capability 的 jobId 必须非空' })
    }
    if (value.scope === 'workspace') {
      if (value.operations.some((op) => WORKSPACE_FORBIDDEN_OPERATIONS.includes(op))) {
        ctx.addIssue({ code: 'custom', path: ['operations'], message: 'workspace capability 含越界 operation' })
      }
    }
    if (value.expiresAt <= value.notBefore) {
      ctx.addIssue({ code: 'custom', path: ['expiresAt'], message: 'expiresAt 必须晚于 notBefore' })
    }
  })
export type DataCapabilityPayload = z.infer<typeof dataCapabilityPayload>

// ─────────────────────────────────────────────
// Capability 申请 API（13-01 §4.7）
// ─────────────────────────────────────────────
export const issueWorkspaceCapability = {
  req: z.object({
    project: z.string().min(1),
    // 决策 A：client 自己报 Endpoint（不再由 manager 反查 device 绑定）。
    clientEndpointId: endpointId,
    // 持久机器公钥仅作自报观测；授权始终绑定上面的实际 QUIC 端点。
    machineEndpointId: endpointId.optional(),
    // 决策 C：工作目录分片 id（workspace scope 需要）。
    workspaceTag: z.string().min(1).nullable().optional(),
    // 可选 jobId：带了就用 jobs.runnerId 定位「调度器在 submit 时选定的那台 runner」，不再按
    // 启发式重选（否则两次选择分叉 → sync/reserve 落 A、job 记 B → WRONG_RUNNER）。字段保持
    // optional 给 daemon 将来上 Iroh 留空间，但生产 client（run.rs）总是带。
    jobId: jobId.optional(),
    operations: z.array(dataOperation).min(1),
    dataPlaneVersion: z.literal(1),
  }),
  res: z.object({
    capability: z.string().startsWith('fgc1.'),
    runnerId,
    runnerEndpoint: endpointDescriptor,
    expiresAt: timestampMs,
  }),
}

export const issueJobCapability = {
  req: z.object({
    // 决策 A：client 自己报 Endpoint。
    clientEndpointId: endpointId,
    // 持久机器公钥仅作自报观测；省略时兼容旧客户端的单身份请求。
    machineEndpointId: endpointId.optional(),
    operations: z.array(dataOperation).min(1),
    dataPlaneVersion: z.literal(1),
  }),
  res: z.object({
    capability: z.string().startsWith('fgc1.'),
    runnerId,
    runnerEndpoint: endpointDescriptor,
    expiresAt: timestampMs,
  }),
}
