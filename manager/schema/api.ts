// manager/schema/api.ts
//
// 每个 endpoint 的 Request/Response schema。字段与 docs/manager/02-API设计.md、
// docs/runner/02-API设计.md 的 JSON 示例一一对应；条件语义（testing/01 §4.2）用 superRefine 编码，
// 不能只靠 optional——这是本文件相对 entities.ts 的核心增量。

import { z } from 'zod'
import {
  executionId,
  executionStats,
  jobErrorCode,
  jobId,
  jobStatus,
  projectId,
  percentage,
  ratio,
  runnerId,
  runnerPhaseInput,
  secondsCount,
  allocationStats,
  syncStats,
  timestampMs,
  tokenRole,
  nativeSimulatorHostArch,
  nativeTarget,
  bytesCount,
  pullFailureCode,
  pullFailureStage,
  pullFallbackReason,
  pullMode,
  pullOutcome,
  pullSessionStatus,
  pullTrigger,
  pullNetworkPathSummary,
} from './common.ts'
import {
  activeJobEntry,
  activeReservationEntry,
  artifactResultItem,
  buildSnapshotBase,
  changesetMeta,
  jobConfig,
  nativeJobSpecV1,
  nativeJobSummary,
  runnerFactSnapshot,
  jobSpec,
  jobSummary,
  manifestEntry,
  nativeArtifactManifest,
  runner,
  runnerRef,
  workspace,
} from './entities.ts'
// endpointDescriptor（不重新定义一份 directAddresses/relayUrls 的形状，避免跟 D 档 T12
// 的 Iroh 网络协议 schema 出现两套定义漂移——apiRunnerItem 直接复用同一个 zod 对象）。
import { endpointDescriptor } from './network.ts'

// ═════════════════════════════════════════════
// 第一组：client → manager
// ═════════════════════════════════════════════

// POST /v1/builds
export const createBuild = {
  req: z
    .object({
      project: z.string().min(1),
      command: z.array(z.string()),
      artifacts: z.array(z.string()),
      // 🔴 2026-09-07 起可空：`config.image.source === 'none'`（host executor 的 job
      // 不需要镜像）时必须传 `null`，不能传空字符串——空字符串是哨兵值，跟"传参出错"
      // 在协议里完全同形（docs/design/26 backlog①，与 `manager/src/db/schema.ts` 的
      // `imageTag` 列同一个理由）。下面的 `.refine()` 把这条一致性钉成结构性校验，
      // 不依赖 client 自觉遵守。
      imageTag: z.string().min(1).nullable(),
      // 决策 4：展示用元数据，永不参与鉴权/调度/workspace 定位。
      clientEndpointId: z.string().min(1).nullable().optional(),
      submittedByHostname: z.string().min(1).nullable().optional(),
      transport: z.enum(['iroh', 'http']).nullable().optional(),
      // 决策 C：工作目录分片 id，随请求带入（client 从 ~/.forge/state/ 读）。
      workspaceTag: z.string().min(1).nullable().optional(),
      // ── 客户端环境诊断（2026-09-16）：job 详情页要能回答"这次构建是哪个 client 发的、
      //    什么版本、什么平台、机器上什么系统、本地代码干不干净"——出问题时先排除客户端
      //    环境，而不是对着一个失败的构建从头猜。
      //
      // 与 submittedByHostname 同一类：**纯展示字段**，manager 只负责"接住原样入库"，
      // 不做校验/归一化/打分，永不用它们做鉴权、调度或归属判断。
      //
      // 🔴 **六个值的可信度一律是"客户端自报，可伪造"**（跟 hostname 一样）⇒ 它们是
      // **诊断线索，不是审计证据**。想要"谁提交的"用 workspaceTag / submittedByEndpointId，
      // 不要用这里的任何一个。
      //
      // 全部 nullable + optional：旧 client（以及不跑 CLI 的调用方）压根不发这些字段，
      // 落库为 null；optional 则保证滚动发布窗口里"新 manager + 旧 client"的请求仍然
      // 通过校验——**一个都不是必填**，缺了只是详情页少一行可读信息，不该让一次构建提交
      // 失败（这个仓库对所有展示性诊断字段一贯是 best-effort）。
      //
      // 字段名统一前缀 `client`：它们描述的是**发起这次构建的那台机器上的 CLI**，不是
      // runner、不是 manager。以后要加 runner 侧的环境信息，用另一组前缀，不要混进来。
      clientVersion: z.string().min(1).nullable().optional(),
      // 如 "macos-arm64" / "linux-x86_64"。与 client 自更新判定产物用的是同一个串
      // （`cli/update.rs::release_platform`），所以详情页上的平台串跟"它能自动更新到哪个
      // 产物"是同一个事实的两种呈现，不会各说各的。
      clientPlatform: z.string().min(1).nullable().optional(),
      // 人类可读的系统版本，如 "macOS 14.5 (23F79)" / "Ubuntu 22.04.3 LTS" /
      // "Windows 11 Pro (Build 22631)"。**格式刻意不约束**——三个平台的原文串本来就长得
      // 不一样，强行归一化只会把真信息（build 号、发行版名）丢掉。它给人看，不参与解析。
      clientOsVersion: z.string().min(1).nullable().optional(),
      // 提交那一刻 HEAD 的**完整 sha**（40 位十六进制，`git rev-parse HEAD` 的原样输出）。
      // ⚠️ 不是短 sha——截断是展示端的事（页面上截前几位），协议里留全量，否则"这行代码
      // 到底在哪"要靠猜。非 git 工程 / git 层不可用 ⇒ null。
      clientGitCommit: z.string().min(1).nullable().optional(),
      // 🔴 **null ≠ false。** null = 没测出来（不是 git 工程、或 git 层不可用），
      // false = 测过，**用户自己的**代码没有未提交改动。把两者合并会在详情页上把"这个目录
      // 根本不是 git 仓库"显示成"代码是干净的"——那不是少显示一条信息，是**给出一个错误的结论**
      // （CLAUDE.md §㉞：最危险的一类缺陷不是什么都不说，是说了但说错了）。
      //
      // ⚠️ **false 的口径是"用户自己的改动"，不是"`git status` 的字面输出为空"**
      //    （2026-09-16 team-lead 拍板；判据在 `crates/forge-client/src/gitlocal/status.rs::
      //    has_uncommitted_changes`）：forge 首次运行会自己写下 `.forge/.gitignore`，它在 git 里
      //    **确实**是未提交的，但用户一个字节都没碰 ⇒ 按"用户的问题"回答就是干净。所以它、
      //    以及 `.forge/config.toml` 这两个**具体路径**（白名单 `FORGE_GITIGNORE_CONTENT` 放行的
      //    那两条）被排除在外。展示端措辞要跟着这条口径，别写成"git 工作区没有未提交改动"。
      clientGitDirty: z.boolean().nullable().optional(),
      // 谁发起的这次提交。当前只有 "cli"（全部调用都是 CLI 直发）；用 min(1) 的字符串而
      // 不是 enum，是因为 AS 插件 / Xcode 插件这类外部调用方要与别的仓库协调后才能自报，
      // 届时新增一个取值不该要求 manager 先改协议、更不该让旧 manager 拒收新调用方。
      clientInvokedVia: z.string().min(1).nullable().optional(),
      // 替换语义：client 显式传上一次的 jobId，服务端只精确取消指定 job（不做搜索/猜测）。
      replaceJobId: jobId.nullable().optional(),
      config: jobConfig,
    })
    .refine((body) => body.config.executionPlan === undefined ? body.command.length > 0 : body.command.length === 0, {
      message: 'command 与 config.executionPlan 必须互斥：计划型 command 必须为空，旧型 command 必须非空',
      path: ['command'],
    })
    .refine((body) => (body.config.image.source === 'none') === (body.imageTag === null), {
      message: 'imageTag 必须在且仅在 config.image.source === "none" 时为 null——两者是同一件事的两处表达，不能一个说"没有镜像"、另一个还带着一个 tag（或反过来）',
      path: ['imageTag'],
    })
    // 🔴 2026-09-07 team-lead 拍板加的第二道守卫（docs/design/26 backlog①，与上面那条
    // 同一族——"错了但什么都不响"变成会响的东西）：`image.source === 'none'` 的 job
    // 必须带非空 tags，否则拒绝提交。**这不是为了防旧版本 runner**（那是 picker 按
    // tags 集合运算天然做到的事，跟这条守卫无关）——理由是空 tags 会匹配【任何在线
    // runner】（`[] ⊆ 任何集合`，历史 job 零改动继续跑的既有设计），一个"不声明镜像 +
    // 不声明 tags"的 job 必然会在某次调度里被派给一台按 docker 执行的 runner，那台机器
    // 拿不到镜像，构建当场挂——这条守卫只是把这个必然会发生的失败提前到提交时刻响亮报出，
    // 而不是等派下去、同步完、真的开始执行才失败。
    .refine((body) => body.config.image.source !== 'none' || body.config.tags.length > 0, {
      message: '这个工程没有声明镜像，说明它要在 host executor 上跑；请在 .forge/config.toml 里声明 tags，把它定向到配了对应 tag 的机器（不声明 tags 的 job 会匹配任何在线 runner，包括没有能力执行它的 docker runner）',
      path: ['config', 'tags'],
    }),
  res: z
    .object({
      jobId,
      status: z.enum(['leased', 'waiting']),
      runner: runnerRef.nullable(),
      wsPath: z.string().nullable(),
      jobSecret: z.string().min(1),
      leaseUntil: timestampMs.nullable(),
      workspaceQueuePosition: z.number().int().nonnegative(),
      runnerQueuePosition: z.number().int().nonnegative().nullable(),
      etaSeconds: secondsCount.nullable(),
      // 调度可观测性（2026-08-28）：leased 响应带上调度决策，client 提交完立刻能打印
      // "→ 派给 X（原因）"。可选 = 旧 client 忽略未知字段、旧 manager 不发也不校验失败。
      // waiting 分支不填（还没分配，轮询 get_build 的 BuildSnapshot 里会有）。
      allocationStats: allocationStats.nullable().optional(),
      // 🔴 2026-09-06：这里曾经加过 `acceptedTags`（manager 回显实际用于调度的 tags，
      // 供 client 比对版本错配）——用户拍板砍掉：生产 438 条 job 里 97.5% 来自同一人的
      // 机器（7 台 runner 全在一人控制下），可以一次性升级 manager/runner/client 三端，
      // 不需要靠协议层回显兜底"新 client + 旧 manager"这类混部场景。tags 不生效的失败
      // 现在靠 RUNNER_TAG_UNSATISFIED（`manager/src/lib/tags.ts`）或运行时报错（比如
      // 派到错误机器后 `xcodebuild: command not found`）响亮暴露，不是静默的——加一层
      // 协议校验属于"省一次性力气、留长期负担"（docs/design/26 准则 7），方向反了。
    })
    .superRefine((v, ctx) => {
      if (v.status === 'waiting') {
        if (v.runner !== null || v.wsPath !== null || v.leaseUntil !== null) {
          ctx.addIssue({
            code: 'custom',
            message: 'waiting 时 runner/wsPath/leaseUntil 必须为 null（尚未分配 runner）',
            path: ['runner'],
          })
        }
      } else {
        // leased
        if (v.runner === null || v.wsPath === null || v.leaseUntil === null) {
          ctx.addIssue({
            code: 'custom',
            message: 'leased 时 runner/wsPath/leaseUntil 必须非空',
            path: ['runner'],
          })
        }
      }
    }),
}

// PUT /v1/builds/{id}/lease
export const putLease = {
  res: z.object({ leaseUntil: timestampMs }),
}

// POST /v1/builds/{id}/ready —— 必须携带 reservation proof（不变量 2）
export const postReady = {
  req: z.object({
    manifestVersion: z.number().int().nonnegative(),
    reservationId: z.string().min(1),
    syncedCommit: z.string().nullable().optional(),
    syncStats,
  }),
  res: z.object({
    status: z.literal('queued'),
    runnerQueuePosition: z.number().int().nonnegative().nullable(),
    etaSeconds: secondsCount.nullable(),
  }),
}

// POST /v1/reservations/verify（runner 发起，闭环校验 client 自报身份）
export const verifyReservation = {
  req: z.object({
    jobId,
    jobSecret: z.string().min(1),
    runnerId,
    manifestVersion: z.number().int().nonnegative(),
    reservationId: z.string().min(1),
  }),
  res: z.object({
    ok: z.literal(true),
    projectId,
    project: z.string().min(1),
  }),
}

// GET /v1/builds/{id} —— BuildSnapshot，条件字段的完整语义（testing/01 §4.2）
export const buildSnapshot = buildSnapshotBase.superRefine((v, ctx) => {
  if (v.status === 'waiting') {
    if (v.runner !== null) {
      ctx.addIssue({ code: 'custom', message: 'waiting 时 runner 必须为 null', path: ['runner'] })
    }
    if (v.workspaceQueuePosition === null) {
      ctx.addIssue({
        code: 'custom',
        message: 'waiting 时 workspaceQueuePosition 必须非空',
        path: ['workspaceQueuePosition'],
      })
    }
  } else {
    if (v.runner === null) {
      ctx.addIssue({ code: 'custom', message: `${v.status} 时 runner 必须非空`, path: ['runner'] })
    }
  }
  if (v.status === 'queued') {
    if (v.runnerQueuePosition === null) {
      ctx.addIssue({
        code: 'custom',
        message: 'queued 时 runnerQueuePosition 必须非空',
        path: ['runnerQueuePosition'],
      })
    }
  }
  // 两种位次不能同时非 null：waiting 用 workspaceQueuePosition，queued 用 runnerQueuePosition，互斥
  if (v.workspaceQueuePosition !== null && v.runnerQueuePosition !== null) {
    ctx.addIssue({
      code: 'custom',
      message: 'workspaceQueuePosition 与 runnerQueuePosition 不能同时非空',
      path: ['runnerQueuePosition'],
    })
  }
})

// DELETE /v1/builds/{id}
export const cancelBuild = {
  res: z.object({
    status: z.enum(['canceled', 'cancel_requested']),
    jobId,
  }),
}

// POST /v1/builds/{id}/force-release
export const forceRelease = {
  res: z.object({
    status: z.literal('canceled'),
    fenced: z.literal(true),
  }),
}

// GET /v1/builds?limit=
export const listBuilds = {
  res: z.object({
    items: z.array(jobSummary),
    // 2026-09-03：`?workspaceTag=` 过滤生效时，CLI 要能说清"被过滤掉了多少"——不然用户
    // 在另一个 worktree 里看到列表变短，会以为数据丢了（这是"默认收窄"这个改动最主要的
    // 失败模式）。所以带上**不受 workspaceTag 过滤、也不受 limit 截断**影响的本 project
    // 总条数，让提示能写成「仅显示本工作目录的 2 条；--all 查看全部 23 条」。
    //
    // optional：滚动发布窗口里新 CLI 可能对上旧 manager（没有这个字段），那时提示里
    // 省掉总数即可，不该整个响应 parse 失败。
    projectTotal: z.number().int().nonnegative().optional(),
  }),
}

// 历史设计、当前无 handler：GET /v1/devices/me/preferred-runner
export const preferredRunner = {
  res: z.object({
    runnerId: runnerId.nullable(),
    httpUrl: z.string().url().nullable(),
    validForSeconds: secondsCount,
  }),
}

// ═════════════════════════════════════════════
    // Native v2：client → manager / native runner → manager
    //
    // 一律独立于 /v1 的 Docker DTO。特别是 simulatorHostArch 属于“安装产物的 client 宿主”，
    // 不是编译机事实；Apple Silicon 客户端不能安装 x86_64 simulator app。
    // ═════════════════════════════════════════════
    export const createNativeBuild = {
      req: z
        .object({
          project: z.string().min(1),
          workspaceTag: z.string().min(1).nullable().optional(),
          target: nativeTarget,
          simulatorHostArch: nativeSimulatorHostArch.nullable().optional(),
          // client 同步源码后算出的 source digest；与 factsHash/executionId 一起构成产物 manifest
          // 的同源绑定。暂时可选：source sync 尚未接入时 client 可不声明，manifest.sourceDigest 也须为 null。
          sourceDigest: z.string().regex(/^sha256:[a-f0-9]{64}$/).nullable().optional(),
          // 【仅测试/排障】把这一次构建钉死到指定 name 的 native runner（client 的 `--runner`）。
          //
          // 它是【叠加】在正常准入之后的最后一道筛选，不是替代：在线 → 协议兼容 → 不 busy →
          // facts 支持 target 全部照跑，然后才筛出这一台。指定一台不满足条件的机器会在提交时
          // 就被拒绝（NATIVE_RUNNER_PIN_NOT_FOUND / NATIVE_RUNNER_PIN_UNAVAILABLE），而不是派
          // 过去再失败——否则这个字段就成了调用方绕过环境校验的口子。
          //
          // 传 name 而不是 runnerId：调用方手上只有机器名（runner.toml 的 [runner].name、管理页
          // 列表），runnerId 是注册时才生成的内部标识，人不掌握它。manager 在提交事务里把 name
          // 解析成 id 落库（requested_runner_id），之后的 waiting→lease 一律按 id 匹配。
          runner: z.string().min(1).nullable().optional(),
        })
        .superRefine((value, ctx) => {
          const isSimulator = value.target === 'ios.simulator-build'
          if (isSimulator && value.simulatorHostArch == null) {
            ctx.addIssue({ code: 'custom', message: 'ios.simulator-build 必须携带安装宿主 simulatorHostArch', path: ['simulatorHostArch'] })
          }
          if (!isSimulator && value.simulatorHostArch != null) {
            ctx.addIssue({ code: 'custom', message: '只有 ios.simulator-build 可以携带 simulatorHostArch', path: ['simulatorHostArch'] })
          }
        }),
      res: z.object({
        jobId,
        status: z.enum(['leased', 'waiting']),
        runner: runnerRef.nullable(),
        jobSecret: z.string().min(1),
        selectedRunnerEpoch: z.number().int().nonnegative().nullable(),
        selectedFactsHash: z.string().regex(/^sha256:[a-f0-9]{64}$/).nullable(),
      }),
    }

    export const getNativeBuild = { res: nativeJobSummary }
    export const listNativeBuilds = { res: z.object({ items: z.array(nativeJobSummary) }) }

    export const registerNativeRunner = {
      req: z.object({
        name: z.string().min(1),
        hostname: z.string().min(1),
        httpUrl: z.string().url(),
        labels: z.array(z.string()),
        maxConcurrent: z.literal(1),
        workspaceRoot: z.string().min(1),
      }),
      res: z.object({ runnerId, runnerToken: z.string().min(1) }),
    }

    export const nativeHeartbeat = {
      req: z.object({
        epoch: z.number().int().nonnegative(),
        facts: runnerFactSnapshot,
        // runner 仅在本机 payload 已确认退出、资源已清理后确认 fence；manager 在此之前每次
        // heartbeat 重发 fence，避免一次 HTTP 响应丢失把旧 build 悄悄留在宿主上。
        fencedExecutionIds: z.array(executionId).default([]),
      }),
      // facts/epoch 漂移时，manager 不仅改 DB 状态，还明确把旧 execution 的 fence 指令回给控制进程。
      // runner 必须在确认本机 payload 已停止/清理后才继续 heartbeat/poll；不能把“DB 终态”误当作
      // “宿主进程已经停止”。
      res: z.object({
        acceptedEpoch: z.number().int().nonnegative(),
        factsHash: z.string().regex(/^sha256:[a-f0-9]{64}$/),
        fenceExecutions: z.array(z.object({ jobId, executionId })),
      }),
    }

    export const nativeJobsNext = { res: nativeJobSpecV1 }

    // Native 执行期每次状态/结果都回带 assignment 时绑定的 epoch + factsHash。manager 发现漂移时
    // 只接受 stale 回应，绝不让已经变更的 wrapper/catalog/toolchain 继续代表旧 execution 执行。
    export const postNativeJobStatus = {
      req: z.object({
        executionId: z.string().min(1),
        epoch: z.number().int().nonnegative(),
        factsHash: z.string().regex(/^sha256:[a-f0-9]{64}$/),
        status: z.literal('running'),
      }),
      res: z.object({ accepted: z.boolean(), stale: z.boolean().optional(), finalStatus: z.enum(['waiting', 'leased', 'assigned', 'running', 'succeeded', 'failed', 'canceled']).optional() }),
    }

    export const postNativeJobResult = {
      req: z
        .object({
          executionId: z.string().min(1),
          epoch: z.number().int().nonnegative(),
          factsHash: z.string().regex(/^sha256:[a-f0-9]{64}$/),
          status: z.enum(['succeeded', 'failed', 'canceled']),
          error: z.string().nullable(),
          // 成功时必须携带产物 manifest（绑定同源身份 + execution-scoped staging）；失败/取消时为 null。
          // 见 entities.ts nativeArtifactManifest 的语义说明。
          manifest: nativeArtifactManifest.nullable(),
        })
        .superRefine((value, ctx) => {
          if (value.status === 'failed' && value.error === null) {
            ctx.addIssue({ code: 'custom', message: 'native status=failed 时 error 必填', path: ['error'] })
          }
          if (value.status === 'succeeded' && value.manifest === null) {
            ctx.addIssue({ code: 'custom', message: 'native status=succeeded 时 manifest 必填', path: ['manifest'] })
          }
          if (value.status !== 'succeeded' && value.manifest !== null) {
            ctx.addIssue({ code: 'custom', message: 'native 非 succeeded 终态不得携带 manifest', path: ['manifest'] })
          }
        }),
      res: z.object({ accepted: z.boolean(), stale: z.boolean().optional(), finalStatus: z.enum(['waiting', 'leased', 'assigned', 'running', 'succeeded', 'failed', 'canceled']).optional() }),
    }

    // ═════════════════════════════════════════════
    // 第二组：runner → manager
    // ═════════════════════════════════════════════

// POST /v1/runners/register
export const registerRunner = {
  req: z.object({
    name: z.string().min(1),
    hostname: z.string().min(1),
    httpUrl: z.string().url(),
    labels: z.array(z.string()),
    maxConcurrent: z.number().int().positive(),
    workspaceRoot: z.string().min(1),
    // docs/design/26 准则 3：这台机器归谁用（调度用的子集匹配键），跟上面 labels（纯展示，
    // 从未被任何匹配逻辑读取——见 db/schema.ts runners.tags 的注释）是两个维度，不要合并。
    // 🔴 2026-09-18（docs/design/39 阶段 1）：本字段【已被忽略】——manager 收下它，但
    // **不写库**（方案 (a)：runner 完全不发 tags）。保留它的理由与心跳侧同：旧 runner
    // 二进制注册时还会带这个字段，拒绝 = 400 = 新机器装不上。
    // 新机器的 tags 由人在管理页配（漏了这一步会以"注册成功、心跳正常、就是不接活"的
    // 形态静默失效，部署 runbook 必须把它列为显式步骤）。
    tags: z.array(z.string()).optional(),
  }),
  res: z.object({
    runnerId,
    runnerToken: z.string().min(1),
  }),
}

// POST /v1/runners/heartbeat —— B5 对账的核心载荷
export const heartbeat = {
  req: z.object({
    epoch: z.number().int().nonnegative(),
    activeJobs: z.array(activeJobEntry),
    diskFreePct: percentage,
    diskTotalBytes: z.number().int().nonnegative(),
    // 🔴 2026-09-18（docs/design/39 阶段 1）：本字段【已被忽略】——manager 收下它，但
    // **不写库**。保留它只是为了让旧 runner 二进制的心跳不被 zod 拒绝（拒绝 = 400 = 那台
    // 机器直接掉线），新 runner 不再发送。tags 的唯一真相源是 `PATCH /api/runners/:id`。
    // ⚠️ 不要因为"路由不读它"就顺手删掉或改成必填——删掉会让所有未升级的 runner 掉线，
    // 改成必填会让旧二进制注册不上（见 routes/runners.ts 心跳侧那条注释）。
    tags: z.array(z.string()).optional(),
  }),
  res: z.object({
    cancelJobIds: z.array(jobId),
    reclaimWanted: z.boolean(),
    // 【2026-08-27 生产缺陷修复：`deviceId` → `projectId`，并补上 `workspaceTag`】
    //
    // 缺陷一（字段名）：身份模型改造（`457fc96`）把资源归属维度从 device 换成 project，
    // `lib/heartbeat.ts` 的实现跟着改了、**这份契约漏改**。runner 的类型是从本契约生成的
    // ⇒ 整个心跳响应解析失败（生产实测 353 次），**`cancelJobIds`/`activeReservations` 跟着
    // 一起丢**——回收指令、取消、预约对账三样同时静默失效。
    //
    // 缺陷二（缺字段，比一更隐蔽）：workspace 是**按 `workspaceTag` 分片**的
    // （`ws/{projectId}/{project}/{tag}/src`，见 lib/workspace-path.ts）。旧载荷没有 tag，
    // runner 只能退回"无 tag"路径 `…/{project}/{project}/src`——**那个目录根本不存在**
    // （runner-linux-2 真机确认：2.0G 全在两个带 tag 的分片里，无 tag 路径不存在）。
    // ⇒ **只修字段名的话，回收指令能收到了，但删的是一个不存在的目录：不报错、不释放空间。**
    //
    // ⚠️ 这两层叠加时**每一层单独看都不产生可见症状**：第一层只制造日志噪音（还算有信号），
    // 第二层连噪音都没有。所以两层必须一起修，只修一层等于宣布修好但磁盘照样填。
    reclaimTargets: z.array(
      z.object({ projectId, project: z.string().min(1), workspaceTag: z.string().min(1) }),
    ),
    // activeReservations 是全量列表，不是增量：runner 侧"在列表里的续期，不在列表里的直接清除"，
    // 不需要一个专门的 releasedReservations 字段（原先有，评审后删除，见 docs/runner/02-API设计.md
    // 「续期：随心跳对账，不设独立 endpoint」全量同步模型的说明）。
    activeReservations: z.array(activeReservationEntry),
  }),
}

// POST /v1/runners/shutting-down —— runner-lifecycle-v1（优雅退出自报宽限，防部署误报离线）
export const runnerShuttingDown = {
  req: z.object({
    epoch: z.number().int().nonnegative(),
    reason: z.enum(['sigterm', 'sigint', 'upgrade', 'other']).optional(),
    graceSeconds: z.number().int().min(30).max(300).optional(),
  }),
  res: z.object({
    graceUntil: timestampMs,
  }),
}

// GET /v1/runners/jobs/next?wait=30 —— 200 时是 JobSpec，204 时无正文（此处只建模 200）
//
// ⚠️ 响应体直接复用已经注册的 JobSpec（entities.ts 导出，registry 里是 `JobSpec: jobSpec`），
// 故意不按其它端点的惯例在 schema/index.ts 里再注册一个 `JobsNextResponse: api.jobsNext.res`——
// 这不是遗漏，是刻意的：注册会让 zodToJsonSchema 对同一个 zod 对象再跑一次生成，产出一个
// 跟 ManifestEntry.json 内容完全相同、但 Rust 侧是独立类型的 `JobsNextResponse.json`（typify
// 对每个 schema/*.json 独立生成，两个内容相同的文件永远是两个不相干的 struct）——这正是
// generate-schema.ts 顶部决策记录里 SnapshotEvent/BuildSnapshot 那类问题的又一个实例，
// 不需要再造一次。GET /v1/runners/jobs/next 的响应直接按 `JobSpec` 校验/生成即可。
//
// 如果你想"补全"这个端点、让它也有个 `JobsNextResponse` 类型——先看 generate-schema.ts
// 顶部的决策记录，这条路已经论证过不可行。
export const jobsNext = {
  res: jobSpec,
}

// POST /v1/jobs/{id}/status
export const postJobStatus = {
  req: z
    .object({
      executionId: z.string().min(1),
      status: z.enum(['running', 'assigned']),
      // T7：phase 值域是 image-build/running/collecting（见 common.ts::runnerPhase），但这里
      // 故意不用该 enum 校验入参——2026-08-30 与 forge主仓复核确认：滚动升级期间新 runner
      // 可能先于 manager 升级、上报一个当前 manager 还不认识的新值，用 enum 会让 zod 直接拒绝
      // 整条请求（400），不该是混部期的代价。校验放宽到 z.string()，未知值在落库前由
      // normalizeRunnerPhase() 记 info 日志后归一化为 null（见 manager/src/lib/runner-phase.ts）。
      phase: runnerPhaseInput.optional(),
    })
    .superRefine((v, ctx) => {
      if (v.status === 'assigned' && v.phase === undefined) {
        ctx.addIssue({
          code: 'custom',
          message: 'status=assigned 时必须带 phase',
          path: ['phase'],
        })
      }
    }),
  res: z.object({ stale: z.boolean().optional() }),
}

// POST /v1/jobs/{id}/result
export const postJobResult = {
  req: z
    .object({
      executionId: z.string().min(1),
      status: z.enum(['succeeded', 'failed', 'canceled']),
      artifacts: z.array(artifactResultItem),
      error: z.string().nullable(),
      errorCode: jobErrorCode.nullable().optional(),
      executionStats,
    })
    .superRefine((v, ctx) => {
      if (v.status === 'failed' && (v.error === null || v.error === undefined)) {
        ctx.addIssue({ code: 'custom', message: 'failed 时 error 必填', path: ['error'] })
      }
    }),
  res: z
    .object({
      accepted: z.boolean(),
      stale: z.boolean().optional(),
      finalStatus: jobStatus.optional(),
    })
    .superRefine((v, ctx) => {
      if (v.accepted && v.stale) {
        ctx.addIssue({ code: 'custom', message: 'accepted 与 stale 不能同时为真', path: ['stale'] })
      }
    }),
}

// POST /v1/auth/verify —— runner 侧 HTTP 数据面校验 client 发来的 project token
// 【2026-08-25 加 kind='project'，HTTP 数据面兜底路径收口】runner 的 HTTP 同步/git 端点
// （sync.rs/git.rs）鉴权靠这个端点校验 client 发来的 Bearer token。响应只允许 `page`/`project`，
// project 类 token 命中时返回 projectId（不是已经删除的 deviceId）——两种 kind 各自只非空一个
// id 字段，用同一个 superRefine 逐一钉死，不能只靠 optional 表达。
export const authVerify = {
  req: z.object({ token: z.string().min(1) }),
  res: z
    .object({
      kind: z.enum(['page', 'project']),
      role: tokenRole,
      projectId: projectId.nullable(),
    })
    .superRefine((v, ctx) => {
      if (v.kind === 'project' && v.projectId === null) {
        ctx.addIssue({ code: 'custom', message: 'kind=project 时 projectId 必须非空', path: ['projectId'] })
      }
      if (v.kind !== 'project' && v.projectId !== null) {
        ctx.addIssue({ code: 'custom', message: 'kind≠project 时 projectId 必须为 null', path: ['projectId'] })
      }
    }),
}

// POST /v1/workspaces/report
// 注意：`bytes = 0` 是"回收后上报删除"信号，此时 runner 对其它字段传占位值（syncRulesHash
// 传 "-" 之类非空串）。所以 `syncRulesHash` 这里保持 `min(1)`、**不要收紧成 `sha256:` 之类
// 语义 pattern**，否则删除场景的占位串会过不了校验（reviewer #92 审查指出）。
export const reportWorkspace = {
  req: z.object({
    projectId,
    project: z.string().min(1),
    workspaceTag: z.string().min(1), // 决策 C：工作目录分片 id
    bytes: z.number().int().nonnegative(),
    lastBuildAt: timestampMs,
    syncedCommit: z.string().nullable().optional(),
    manifestVersion: z.number().int().nonnegative(),
    syncRulesHash: z.string().min(1),
  }),
  res: z.object({}),
}

// ─────────────────────────────────────────────
// 远程求助会话（docs/design/36 §7.1）
// ─────────────────────────────────────────────

/**
 * 会话 id（sid）——6 位 Crockford Base32，字母表**不含 I L O U**。
 *
 * 🔴 这是同一个字母表的**第二处表述**（第一处在 Rust 侧
 * `crates/forge-client/src/debug_session/code.rs` 的 `ALPHABET`，那边还负责生成密钥）。
 * 两处必须一致：manager 生成一个协助方解析不出的 sid 时，症状是**对方那边**"配对码不对"，
 * 而根因在 manager 这一侧，跨机器排查。所以这里把字母表写进正则，
 * 而不是宽松的 `z.string().length(6)`。
 */
export const debugSessionId = z
  .string()
  .regex(/^[0-9A-HJKMNP-TV-Z]{6}$/, 'sid 必须是 6 位 Crockford Base32（字母表不含 I L O U）')

/**
 * base64url（无 padding）编码的 32 字节不透明值 = 43 个字符。
 *
 * join verifier（§5.2 的派生值）与绑定后下发的 joinerToken（§7.1）都是这个形态。
 * **长度也写进 schema**，不只查字符集：长度不对的 verifier 永远配不上对，
 * 在入口就拒掉比让它走完一遍配对再报"码不对"好定位得多。
 */
const debugOpaque32 = z
  .string()
  .regex(/^[A-Za-z0-9_-]{43}$/, '必须是 base64url 编码的 32 字节（43 个字符，无 padding）')

/** join verifier：`derive_key("forge debug-session v1 join-verifier", 密钥 ‖ sid)`。 */
export const debugJoinVerifier = debugOpaque32

/** 绑定成功后下发给协助方的不透明令牌（放 `X-Forge-Debug-Joiner` 请求头，§7.1）。 */
export const debugJoinerToken = debugOpaque32

/**
 * `POST /v1/debug/sessions`——求助方 daemon 创建会话（§7.1）。
 *
 * ⚠️ **请求体里没有密钥**：密钥由 daemon 用系统随机数生成、永不外传（§5.1），它只把派生出的
 * verifier 交给 manager。响应里也**没有配对码**——daemon 拿到 sid 之后自己拼出完整的码
 * （`sid + 密钥`），manager 从来不知道完整的码长什么样。
 */
export const createDebugSession = {
  req: z.object({
    /**
     * 会话 id（配对码的前 6 位）。**由求助方生成、manager 只校验**。
     *
     * 🔴 **2026-09-16 订正：这里原本是"manager 生成 sid"（§5.1 的原文）。**
     * 那条与 §5.2 不能同时成立——verifier 是 `derive_key(ctx, 密钥 ‖ sid)`，而它就在
     * **这个请求体**里 ⇒ **sid 必须先于 verifier 已知**，所以只能是求助方生成。
     * 两个实现各自选了自洽的一边，L3（真 manager）第一条断言当场红：
     * `manager 回的 sid 与本机生成的对不上`（`left "S81HD8" / right "S829G7"`）。
     * 详细推导与三条候选方案的取舍见设计文档 §三"决策演进"。
     *
     * ⚠️ 形态用现成的 `debugSessionId`（6 位 Crockford Base32）——**别放宽成 `z.string().length(6)`**：
     * 字母表不含 I L O U，放宽之后一个含 `I` 的 sid 会让协助方那边的码永远配不上，
     * 而根因在 manager 这一侧（该正则的注释里记了同一件事）。
     */
    sid: debugSessionId,
    // 范围校验（5 分钟 ~ 24 小时，§六）在【路由层】做，不在这里：越界要返回
    // `DEBUG_TTL_OUT_OF_RANGE` 这个**具体**错误码，而 schema 层的失败只会变成一个泛化的 400
    // （对用户来说没有下一步动作可言）。这里只声明"是个非负整数秒"。
    ttlSeconds: secondsCount,
    joinVerifier: debugJoinVerifier,
    hostLabel: z.string().min(1).max(64),
    clientVersion: z.string().min(1).max(64),
  }),
  res: z.object({
    sessionId: debugSessionId,
    codeExpiresAt: timestampMs,
    ttlSeconds: secondsCount,
  }),
}

// ─── 控制帧（§7.2）───
//
// 🔴 **为什么定义在 api.ts 而不是文档 §14 说的 protocol.ts——偏离的是落点，不是意图。**
// protocol.ts 的导出**不进 `schema/index.ts` 的 schemas registry**（它只提供
// `RUNNER_CONTROL_CONTRACTS` 那份"哪条 runner 控制路由对应哪些 schema"的登记表，
// 见 `scripts/generate-schema.ts:87-88` 的两条不同 import）。定义在那里 ⇒ 控制帧不进
// `schema/*.json` ⇒ Rust 侧拿不到生成类型 ⇒ **同一个协议要在 TS 与 Rust 两处各手写一份**，
// 而那正是本仓库反复记过的漂移源（改了 TS 忘了 Rust，两边都不会报错）。
// 放 api.ts（已经通过 index.ts 导出）则两端都从同一份生成物来。

/**
 * §六的七种结束原因。**每一种对应求助方看到的一句不同的话**（注释即那句话的要点）——
 * 合成一个 `ended` 会让七条路径的用户收到同一句提示，其中至少六句是错的（§㉞）。
 */
export const debugSessionEndReason = z.enum([
  'code_expired', // 配对码已过期，没有人使用。可以重新发起求助。
  'ttl_expired', // 求助已到时长（1 小时）并自动结束。
  'host_ended', // 你结束了这次求助。
  'daemon_stopped', // 本机 forge 后台服务已停止，求助随之结束。
  'code_locked', // 配对码被多次输错，求助已锁定。请确认码是否外泄，再重新发起。
  'protocol_error', // 会话数据校验失败，已断开。
  'manager_restart', // 服务端重启，求助中断。
])

/**
 * connId 的文本形态：16 字节的小写 hex。
 *
 * 数据帧里它是**裸 16 字节**（§7.3，走在加密层外面，manager 靠它路由）；控制帧是 JSON，
 * 需要一个文本编码。选 hex 而不是 base64url，是为了**日志里能肉眼比对**——同一串连接在
 * 数据帧抓包和 manager 日志里长得一样。
 */
export const debugConnId = z.string().regex(/^[0-9a-f]{32}$/)

/**
 * manager → 求助方（常驻连接）。
 *
 * ⚠️ `joinerIp` / `ip` **目前恒为 null**，但理由要说准（2026-09-16 reviewer 复核后收窄）：
 * **已经核实的**是「`manager/src` 里没有读 `X-Forwarded-For` 的代码」（grep 可复现），
 * 以及「仓库内那一跳反代 `manager/web-server/server.mjs` 原样透传请求头、不加也不删 XFF」
 * （`grep -n 'Forwarded\|real-ip' server.mjs` 0 命中；HTTP 走 `headers: req.headers`、
 * 升级走 `req.rawHeaders`，两侧都是原样转发）。
 * **未核实**的是链路更上游那一跳（生产入口是 Caddy，配置不在仓库里）**是否**加 XFF。
 * ⇒ 所以准确的说法是「manager 当前不读 XFF ⇒ 暂时只按会话限流」，**不是**「拿不到真实
 * 客户端 IP、所以只能这样」。两者的区别是下一步动作：前者是"接上就能按 IP 限流"，
 * 后者是"这条路不通"（§116：把一个窄限制说成路线级否决，不会有人来纠正）。
 * 真要接上时注意取**最后一个** XFF 条目（前面的可被客户端伪造）。
 * 字段保留是为了将来接上真实 IP 时不用改协议（而不是"它现在有意义"）。
 */
export const debugSessionHostControlFrame = z.discriminatedUnion('type', [
  z.object({ type: z.literal('peer_bound'), joinerIp: z.string().nullable() }),
  z.object({ type: z.literal('conn_opened'), connId: debugConnId }),
  z.object({ type: z.literal('conn_closed'), connId: debugConnId }),
  z.object({ type: z.literal('foreign_join_attempt'), ip: z.string().nullable() }),
  z.object({ type: z.literal('ttl_warning'), remainingSeconds: secondsCount }),
  z.object({ type: z.literal('closed'), reason: debugSessionEndReason }),
])

/** manager → 协助方。`bound` 只在首次绑定成功时发一次，带着后续要放进请求头的令牌。 */
export const debugSessionJoinerControlFrame = z.discriminatedUnion('type', [
  z.object({
    type: z.literal('bound'),
    joinerToken: debugJoinerToken,
    expiresAt: timestampMs,
  }),
  z.object({ type: z.literal('ready') }),
  z.object({ type: z.literal('closed'), reason: debugSessionEndReason }),
])

/** 求助方 → manager：daemon 退出前主动告知原因（§7.2）。 */
export const debugSessionEndNotice = z.object({
  type: z.literal('ending'),
  reason: debugSessionEndReason,
})

// ═════════════════════════════════════════════
// 第三组：管理页面 /api/*
// ═════════════════════════════════════════════

export const createSession = {
  req: z.object({ token: z.string().min(1) }),
  res: z.object({
    kind: z.enum(['page']),
    name: z.string().nullable(),
    role: tokenRole,
  }),
}

export const dashboard = {
  res: z.object({
    metrics: z.object({
      builds7d: z.number().int().nonnegative(),
      queuedBuilds7d: z.number().int().nonnegative(),
      queueWaitAvgMs7d: z.number().nonnegative(),
      queueWaitMaxMs7d: z.number().int().nonnegative(),
      queueWaitRatio7d: ratio,
      runnerSwitches7d: z.number().int().nonnegative(),
      runnerSwitchRatio7d: ratio,
      successRate7d: ratio,
    }),
    runningJobs: z.array(jobSummary),
    recentJobs: z.array(jobSummary),
  }),
}

export const listApiJobs = {
  res: z.object({ items: z.array(jobSummary), total: z.number().int().nonnegative() }),
}

// ─────────────────────────────────────────────────────────────────────────────
// POST /api/jobs/hide · POST /api/jobs/unhide（docs/design/38 §5.2）
//
// 把测试脚本留下的合成构建从**展示层**拿掉。不是删除：行、产物、详情、`forge pull` 全都
// 照常可用，只是从列表与 dashboard 统计里消失（那两处的过滤见 routes/api-jobs.ts /
// api-dashboard.ts 各自的注释，实现细节见 lib/job-hide.ts）。
// ─────────────────────────────────────────────────────────────────────────────

/** 🔴 **空条件必须被拒绝**：空条件 = 对整张表（的终态部分）生效，而它跟"条件写错了、
 *  没匹配到任何东西"在响应上**完全同形**（都是"什么都没发生"）。所以这里用 `.refine`
 *  拒掉，而不是给个默认值或"没有条件就全选"。`lib/job-hide.ts` 里有第二道同样的拒绝
 *  ——那个函数会被脚本/未来的调用方直接调用，不能指望都经过这一层。 */
const jobHideCriteria = z
  .object({
    // 展示用的机器名（`jobs.submitted_by_hostname`）。**刻意不是 clientEndpointId**：
    // 那台测试机有 31 个 endpoint，按 hostname 标一次就够（38 号 §四 #6）。
    hostname: z.string().min(1).optional(),
    clientEndpointId: z.string().min(1).optional(),
    project: z.string().min(1).optional(),
  })
  .refine((v) => v.hostname !== undefined || v.clientEndpointId !== undefined || v.project !== undefined, {
    message: '至少要给一个筛选条件（hostname / clientEndpointId / project）——空条件等于对整张表生效',
  })

/** 两个入口（hide / unhide）**共用同一个响应形状**，三计数见下面各字段的注释。
 *  恒等式：`matched = hidden + skippedNonTerminal + 本来已隐藏的条数`（最后一项是差值，
 *  没有单独字段——两个方向的幂等 no-op 都落在它上面）。 */
export const jobHideResult = z.object({
  // 条件命中的行数（含非终态、含本来就已隐藏的）。🔴 **0 是"条件写错了"**，
  // 不是"已经干净了"——这两件事在只有一个计数时无法区分。
  matched: z.number().int().nonnegative(),
  // 🔴 语义是「**本次真的改了多少条**」：hide ⇒ 本次新隐藏的条数；unhide ⇒ 本次恢复可见的条数。
  // **不要读成"当前有多少条被隐藏"**——要那个数请查 `hidden_at IS NOT NULL`。
  // 名字沿用 38 号 §5.2 的约定（两个入口同名同形），不是"hide 专属字段"。
  hidden: z.number().int().nonnegative(),
  // 条件命中里处于**非终态**的行数：>0 说明那台机器还有构建在跑，本次一条都没动它们
  // （终态护栏，理由见 lib/job-hide.ts）。
  skippedNonTerminal: z.number().int().nonnegative(),
})

export const hideJobs = { req: jobHideCriteria, res: jobHideResult }
export const unhideJobs = { req: jobHideCriteria, res: jobHideResult }

// GET /api/runners：doc（02篇:512）"每项附推导字段 online/epoch/当前 job 摘要"——online/epoch
// 已经是 `runner` 实体本身的字段（entities.ts），唯一缺的是"当前 job 摘要"，这里在 /api 专用
// 响应里额外拼一层，不改 `runner` 实体本身（那会牵动 schema/index.ts 的 Runner 注册项，
// 进而影响 typify 生成给 Rust 侧的 Runner 结构体——runner 实体是跨端共享类型，/api/* 的展示
// 需求不该反过来改变它）。
// #58：协议状态是 /api 管理页的观测字段，不加入跨端 Runner 实体（否则会无意义地改变
// Rust 生成类型）。online 只回答“心跳是否可达”；protocol 单独回答“当前 manager 能否安全
// 与这台 runner 走控制面协议”，两者不能再混成一个绿点。
export const apiRunnerProtocol = z.object({
  status: z.enum(['unknown', 'compatible', 'incompatible']),
  reportedDigest: z.string().nullable(),
  reportedRevision: z.number().int().nonnegative().nullable(),
  reportedMinPeerRevision: z.number().int().nonnegative().nullable(),
  observedAt: timestampMs.nullable(),
  managerDigest: z.string(),
  managerRevision: z.number().int().nonnegative(),
  managerMinPeerRevision: z.number().int().nonnegative(),
  tunnelWireVersion: z.number().int().nonnegative().nullable(),
  managerTunnelWireVersion: z.number().int().nonnegative(),
  tunnelStatus: z.enum(['unknown', 'compatible', 'incompatible']),
  // 此刻 manager 手上有没有一条活着的反向隧道（查 TunnelRegistry 内存 Map）。
  // ⚠️ 跟上面的 tunnelStatus 是两件事：那个是「声称会说哪个帧格式版本」，这个是「现在通不通」。
  // 补这个字段的由来见 routes/api-runners.ts 同名字段处的注释（2026-08-26 半开连接事故）。
  tunnelConnected: z.boolean(),
})

export const apiRunnerItem = runner.extend({
  // 管理页需要按执行器类型解释协议与隧道：native 使用独立控制协议，且当前不实现反向隧道。
  executorKind: z.enum(['docker', 'native']),
  currentJob: jobSummary.nullable(),
  protocol: apiRunnerProtocol,
  // #74：runner 自报的实现能力（管理页观测字段，同 protocol 一样不进跨端 runner 实体）。
  capabilities: z.array(z.string()),
  // D 档 T05：optional capability 的 digest（`{ capabilityName: digest }`，观测字段）。
  capabilityDigests: z.record(z.string()),
  // 每个 optional capability 名 → 状态（unknown=没声明 / compatible=digest 匹配 / incompatible=digest 不符）。
  capabilityStatus: z.record(z.enum(['unknown', 'compatible', 'incompatible'])),
  // 2026-09-04：Iroh 自动上报的真实地址组（db/schema.ts 的 runners.irohEndpointAddr，
  // 早已存在、早已在更新——这次只是把它接到管理页，不是新协议）。null = 这台 runner 还
  // 没有过一次成功上报（比如刚注册、Iroh Endpoint 还没建立）。
  //
  // 【只用来展示，不承载任何判定】跟 httpUrl 一样纯展示——**不要拿它做任何匹配/唯一性/
  // 调度判断**，那是 forge 自己在 Iroh 层面做的事，不是这个字段存在的理由。
  //
  // 【irohEndpointAddr.updatedAt vs 下面的 irohEndpointUpdatedAt，两者不是一回事】前者是
  // runner 自己算出这份 descriptor 的时刻（写在 descriptor 内部，随 PUT 请求体一起来）；
  // 后者是 manager 收到这次上报的时刻（服务端 now()，同一套口径跟 lastHeartbeatAt 一致）。
  // 管理页展示用后者——不要引入第二套"新鲜度"算法。
  irohEndpointAddr: endpointDescriptor.nullable(),
  // 🔴 这是"最近一次上报"的时间，不是"当前活跃"——上报是去抖的（地址没变就不重复上报），
  // 长时间没有新时间戳不代表地址过期或离线，必须结合 online/lastHeartbeatAt 一起判断
  // （runner 离线时，这批地址就是它最后已知的状态，不是当前状态）。前端渲染时要把这条
  // 语义体现出来，不能把"时间戳旧"直接染成警告色——那会在正常的去抖场景下制造假警报。
  irohEndpointUpdatedAt: timestampMs.nullable(),
  // 【2026-09-04 补，state 变更审计】放在 apiRunnerItem 而不是 `runner` 实体本身——不改
  // 跨端共享的 Runner 结构体。语义见 db/schema.ts 同名列注释：只在 state 真正发生变化时
  // 更新，不记"谁"（当前只有一个管理账号，记了也是假审计）；reason 只有管理页禁用交互
  // 提供了输入才可能非 null。
  retiredAt: timestampMs.nullable(),
  stateChangedAt: timestampMs.nullable(),
  stateChangeReason: z.string().nullable(),
  maintenanceUntil: timestampMs.nullable(),
  maintenanceReason: z.string().nullable(),
  gracefulShutdownUntil: timestampMs.nullable(),
})
export type ApiRunnerItem = z.infer<typeof apiRunnerItem>

export const listApiRunners = {
  query: z.object({ includeRetired: z.enum(['true', 'false']).optional() }),
  res: z.object({ items: z.array(apiRunnerItem) }),
}

export const listApiWorkspaces = {
  res: z.object({ items: z.array(workspace) }),
}

export const createToken = {
  req: z.object({ role: tokenRole, name: z.string().min(1) }),
  res: z.object({ tokenId: z.string().min(1), token: z.string().min(1) }),
}

// 身份模型改造（docs/design/15 §五/§六 D1）：机器注册表项 = network_endpoints 里
// kind='machine' 行的展示投影（endpointId + hostname 标签 + 注册时间 + 是否吊销）。
// kind/runnerId 不出现在这里：machine 行 runnerId 恒 NULL，kind 恒 'machine'，没有区分价值。
export const machineEndpointSummary = z.object({
  endpointId: z.string().min(1),
  label: z.string().nullable(),
  boundAt: z.number().int().nonnegative(),
  revokedAt: z.number().int().nonnegative().nullable(),
})
export type MachineEndpointSummary = z.infer<typeof machineEndpointSummary>

export const listApiEndpoints = {
  res: z.object({ items: z.array(machineEndpointSummary) }),
}

// 项目说明：纯展示字段（用户追加需求，2026-09-04——"我希望项目那里可以增加一下说明，
// 不然的话我都不知道那个项目是干什么的"）。长度上限挡贴大段文本撑爆列表布局，但不加正则
// 限制内容——中文、空格、换行都要能写。trim 后允许空字符串，路由层把空字符串归一化成
// null（跟"没填"同一种状态，不产生"有一个空字符串"和"没有值"两种看起来一样的状态）。
const projectDescription = z.string().max(2000)

// 「新建 project + 签发 kind='project' token」：建 projects 行 + tokens 行，明文 token 只此一次返回。
// description 可选——建项目时就给个入口，比"建完再回来补"更容易被填（team-lead 原话）。
export const createProject = {
  req: z.object({ name: z.string().min(1), description: projectDescription.nullable().optional() }),
  res: z.object({ id: z.string().min(1), name: z.string().min(1), token: z.string().min(1) }),
}

// 归档 / 恢复一个 project（docs/design/23 §五 A）：archived = 撤销全部 token + 停用（可逆，
// 行保留，名字通过 projects_name_uq 的条件唯一索引释放）；active = 恢复可见（不自动重签
// token——撤销的凭证不会因为恢复而复活，重新接入需要另外的重签流程，本批次未做）。
// 有非终态 job/native_job 时归档会被拒绝（409 PROJECT_HAS_ACTIVE_JOBS）。
//
// state 与 description 都是 optional——两者可以同一个请求一起改（比如归档时顺便补一句
// 说明），也可以只改其中一个（比如单独编辑说明，不涉及归档判定）。description 传
// null 显式清空，不传（undefined）表示这次请求不碰这个字段——三态语义，不能用
// `.optional()` 一个维度盖住"清空"和"不管"的区别。
export const patchProject = {
  req: z.object({
    state: z.enum(['archived', 'active']).optional(),
    description: projectDescription.nullable().optional(),
  }),
  res: z.object({}),
}

// 显式吊销 Endpoint（置 revokedAt，Relay 准入立刻拒绝）。
export const revokeEndpoint = {
  res: z.object({ revokedAt: z.number().int().nonnegative() }),
}

export const patchRunner = {
  req: z.object({
    state: z.enum(['disabled', 'active']).optional(),
    name: z.string().min(1).optional(),
    // 【2026-09-04 补】只在 state:'disabled' 时有意义，可选——管理页禁用交互的原因输入框
    // 留空就不传。route 侧忽略跟 state 无关的 reason（比如单独改 name 时带了 reason）。
    reason: z.string().trim().min(1).max(500).optional(),
    // 🔴 2026-09-18（docs/design/39 阶段 1）：这是 tags 的【唯一写入点】——传这个字段
    // 就是"把它设成这个值"。空数组是合法值（"这台机器只接同样空 tags 的 job"），跟
    // "没传这个字段"（不碰）不是一回事，所以用 `.optional()` 而不是给默认值。
    // ⚠️ 空数组需要下面 `confirmEmptyTags` 配合，见该字段注释——一次保存就把调度依据
    // 清空是危险操作，不能"默默生效"。
    // 曾经的 `releaseTagsToRunner`（交还给 runner）已删除：runner 侧不再持有 tags，
    // "交还"这个动作没有对象了。`tagsManagedByManager` / `tagsManagedAt` 一并删除。
    tags: z.array(z.string()).optional(),
    // 🔴 2026-09-18（docs/design/39 阶段 1 起只剩一条路径）：传 `tags: []` 时默认拒绝，
    // 这个字段是显式覆盖——调用方确认"我知道这就是我想要的结果"时传 true。
    //
    // 为什么设空需要确认：按 `lib/tags.ts::runnerSatisfiesJobTags`，`jobTags=[]` 要求
    // `runnerTags=[]` 才匹配 ⇒ 把一台机器设成空 tags，它从此接不到任何**声明了 tags**
    // 的构建，直到再次修改。这不是"更宽松"，是改变调度行为。
    //
    // 管理页对这条路径有对应 UI（编辑框保存空值时弹 ConfirmDialog）。
    // ⚠️ 这个守卫与"写入来源有几个"无关——**不要**因为它曾经跟 `releaseTagsToRunner`
    // 共用过就把它连坐删掉。回归测试：`src/__tests__/api-main-path.test.ts` 的
    // "PATCH tags:[] 不带 confirmEmptyTags 被拒绝" 那条，删掉守卫会让它变红。
    confirmEmptyTags: z.boolean().optional(),
  }),
  res: z.object({}),
}

export const setRunnerMaintenance = {
  req: z.object({
    durationSeconds: z.number().int().min(30).max(3600).optional(),
    reason: z.string().trim().min(1).max(500).optional(),
  }),
  res: z.object({
    maintenanceUntil: timestampMs,
    maintenanceReason: z.string().nullable(),
    maintenanceStartEpoch: z.number().int().nonnegative(),
  }),
}

// 移除必须先禁用；额外确认只作用于心跳新鲜，不绕过活跃任务检查。
export const deleteRunner = {
  query: z.object({ confirmFreshHeartbeat: z.enum(['true', 'false']).optional() }),
  res: z.object({}),
}

export const reclaimWorkspace = {
  req: z.object({ runnerId, projectId, workspaceTag: z.string().min(1) }),
  res: z.object({}),
}

// ═════════════════════════════════════════════
// 调试与可观测（role=admin / admin token）
// ═════════════════════════════════════════════

export const debugJob = {
  res: z.object({
    jobId,
    status: jobStatus,
    runnerId: runnerId.nullable(),
    fence: z.object({
      runnerEpoch: z.number().int().nonnegative().nullable(),
      executionId: z.string().nullable(),
      cancelFenced: z.boolean(),
    }),
    cancel: z.object({
      requestedAt: timestampMs.nullable(),
      ackAt: timestampMs.nullable(),
    }),
    reservation: z
      .object({
        reservationId: z.string(),
        manifestVersion: z.number().int().nonnegative(),
      })
      .nullable(),
    lease: z.object({ expiresAt: timestampMs.nullable() }),
    uncertainSince: timestampMs.nullable(),
    queue: z.object({
      workspaceQueuePosition: z.number().int().nonnegative().nullable(),
      runnerQueuePosition: z.number().int().nonnegative().nullable(),
    }),
    timeline: z.object({
      createdAt: timestampMs,
      promotedAt: timestampMs.nullable(),
      readyAt: timestampMs.nullable(),
      assignedAt: timestampMs.nullable(),
      startedAt: timestampMs.nullable(),
      finishedAt: timestampMs.nullable(),
    }),
  }),
}

export const debugQueues = {
  res: z.object({
    workspaceQueues: z.array(
      z.object({
              project: z.string().min(1),
        active: jobId.nullable(),
        waiting: z.array(jobId),
      }),
    ),
    runnerQueues: z.array(
      z.object({
        runnerId,
        queued: z.array(jobId),
        assignedOrRunning: z.array(jobId),
      }),
    ),
  }),
}

export const debugRunner = {
  res: z.object({
    runnerId,
    epoch: z.number().int().nonnegative(),
    online: z.boolean(),
    lastHeartbeatAt: timestampMs.nullable(),
    diskFreePct: percentage.nullable(),
    jobsByStatus: z.record(z.string(), z.number().int().nonnegative()),
    pendingCancels: z.array(jobId),
    activeReservations: z.array(activeReservationEntry),
  }),
}

// runner 自身的 GET /debug/state（对 manager 视角的 debugRunner 是互补关系，非同一份数据）
export const runnerDebugState = {
  res: z.object({
    runnerId,
    epoch: z.number().int().nonnegative(),
    startedAt: timestampMs,
    slots: z.array(
      z.object({
        slot: z.number().int().nonnegative(),
        state: z.enum(['idle', 'running']),
        jobId: jobId.nullable(),
        executionId: z.string().nullable(),
        phase: z.enum(['image-build', 'running', 'collecting']).nullable(),
        containerName: z.string().nullable(),
        cpuset: z.string().nullable(),
      }),
    ),
    pendingResults: z.array(
      z.object({ jobId, executionId: z.string(), retries: z.number().int().nonnegative() }),
    ),
    pendingCancels: z.array(jobId),
    managerReachable: z.boolean(),
    lastHeartbeatAt: timestampMs.nullable(),
  }),
}

// runner 自身的规划接口 GET /debug/workspaces/:projectId/:project/:workspaceTag
export const runnerDebugWorkspace = {
  res: z.object({
      project: z.string().min(1),
    path: z.string().min(1),
    manifestVersion: z.number().int().nonnegative(),
    entryCount: z.number().int().nonnegative(),
    syncRulesHash: z.string().min(1),
    reservation: z
      .object({
        reservationId: z.string(),
        jobId,
        manifestVersion: z.number().int().nonnegative(),
        expiresAt: timestampMs,
      })
      .nullable(),
    buildLocked: z.boolean(),
    syncLockHeld: z.boolean(),
    gitBase: z.object({
      hasBare: z.boolean(),
      headCommit: z.string().nullable(),
      isWorktree: z.boolean(),
    }),
    diskBytes: z.number().int().nonnegative(),
  }),
}

// ═════════════════════════════════════════════
// 开发机 ↔ runner：同步组（docs/runner/02-API设计.md）
// ═════════════════════════════════════════════

export const workspaceInit = {
  req: z.object({
    syncRules: z.object({ exclude: z.array(z.string()) }),
    syncRulesHash: z.string().min(1),
  }),
  res: z.object({
    syncRulesHash: z.string().min(1),
    manifestVersion: z.number().int().nonnegative(),
    rebuilt: z.boolean(),
  }),
}

export const manifestVersionResponse = {
  res: z.object({ manifestVersion: z.number().int().nonnegative() }),
}

export const manifestResponse = {
  res: z.object({
    manifestVersion: z.number().int().nonnegative(),
    entries: z.array(manifestEntry),
  }),
}

export const changeset = {
  reqMeta: changesetMeta,
  res: z.object({ manifestVersion: z.number().int().nonnegative() }),
}

export const reserve = {
  req: z.object({
    jobId,
    jobSecret: z.string().min(1),
    manifestVersion: z.number().int().nonnegative(),
  }),
  res: z.object({
    reservationId: z.string().min(1),
    manifestVersion: z.number().int().nonnegative(),
    expiresAt: timestampMs,
  }),
}

export const gitRefs = {
  res: z.object({ refs: z.record(z.string(), z.string()) }),
}

export const gitBundleApply = {
  res: z.object({ applied: z.boolean(), tip: z.string() }),
}

export const gitBase = {
  req: z.object({ baseCommit: z.string().min(1) }),
  res: z.object({ manifestVersion: z.number().int().nonnegative() }),
}

// ─────────────────────────────────────────────
// Relay 列表热更新管理面（docs/manager/08 方案①a+②+§3.4，2026-08-28；2026-09-06 补①c
// 别名分组）。与 listApiEndpoints 等管理面同待遇：只供前后端共享类型，不进协议 baseline digest。
// ─────────────────────────────────────────────

// relays.group_key 的取值形状——db/schema.ts 该列本身 nullable 无长度约束，这里给管理面
// 输入定一个合理上限（128，对齐大多数展示型字符串字段），防止管理页手滑粘进一整段文本。
export const relayGroupKey = z.string().trim().min(1).max(128)

export const relaySummary = z.object({
  id: z.string().min(1),
  url: z.string().min(1),
  // 2026-09-04：人工确认过的机器名（"这个 relay 跑在哪台机器上"），纯展示，不参与任何判定。
  // 与下面 listApiRelays.res 的 suggestedNames **不是一回事**——那是自动建议，这个是人工
  // 定的真值，两者故意分开返回，前端要分开标注来源，不要合并读成同一个字段。
  name: z.string().nullable(),
  // 2026-09-06：别名分组 key（docs/manager/08 方案①c）。同 key 的多条 active relay URL
  // 会在 capability 响应里被互相展开（lib/relay-list.ts::expandRelayAliases）——必有但
  // nullable：不分组是默认状态，NULL 不构成"同一个大组"。
  groupKey: z.string().nullable(),
  addedAt: timestampMs,
  addedBy: z.string().nullable(),
  removedAt: timestampMs.nullable(),
})
export type RelaySummary = z.infer<typeof relaySummary>

export const listApiRelays = {
  res: z.object({
    items: z.array(relaySummary),
    // §1.4：聚合自 runners 表既有 irohEndpointAddr.relayUrls——"每台 runner 现在挂在哪个
    // relay"，零新探针。key 已规范化（与 relays.url 同一套 normalizeRelayUrl）。
    runnerUsage: z.array(z.object({ url: z.string().min(1), runners: z.array(z.string()) })),
    // 2026-09-04：按 relay URL 的 host 精确匹配 runners.httpUrl 的 host 算出的建议名字，
    // 请求期现算、不落库（同 runnerUsage 的现算原则：runner 的 httpUrl 改了，建议立刻跟着
    // 变，不会漂移）。**只是建议**：relay 跑在多网卡机器未注册成 httpUrl 的那张网卡上、
    // 或该机器根本没注册成 runner，都不会出现在这里——前端把它当默认填充值，不当权威真值。
    suggestedNames: z.array(z.object({ url: z.string().min(1), name: z.string().min(1) })),
  }),
}

// POST 幂等/复活语义见 routes/api-relays.ts：resurrected=true 表示软删行被重新加回。
// groupKey 可选：缺省（未出现该字段）新建/复活时保持旧值不动（幂等重跑不清组）；
// 显式字符串入组；显式 null 清空——三态区分靠 routes 层的 `Object.hasOwn`，不是这里的类型。
export const createRelay = {
  // url 用 .trim() 对齐 routes/api-relays.ts 改用 zValidator 之前的手写行为（`body.url.trim()`
  // 判空）——纯空白字符串在这里就以 INVALID_BODY 400 拒绝，不会走到 normalizeRelayUrl/
  // assertRelayUrlAllowed 那条路径变成 INVALID_RELAY_URL（两个码都是 400，但语义分工不同：
  // 前者是"请求体结构不对"，后者是"URL 内容本身不合法"，见 INVALID_RELAY_URL 的既有注释）。
  req: z.object({ url: z.string().trim().min(1), groupKey: relayGroupKey.nullable().optional() }),
  res: relaySummary.extend({ resurrected: z.boolean() }),
}

export const deleteRelay = {
  res: z.object({ removedAt: timestampMs }),
}

// PATCH /api/relays/:id —— 人工设置/清空机器名和/或别名分组（admin-only，见 routes/api-relays.ts）。
// 两个字段都是"缺省=不改，null=清空"（routes 层用 `Object.hasOwn` 区分缺省与显式 null——
// zod 校验完就丢了这个区别，不能靠 undefined 判断），但至少要出现一个字段，否则是一次
// 什么都不做的空 PATCH（下面的 refine）。name 为空字符串一律拒绝，不允许"名字是空白"这种
// 介于有和没有之间的状态；groupKey 同理靠 relayGroupKey 的 .min(1) 拒绝空字符串。
export const updateRelay = {
  req: z
    .object({ name: z.string().trim().min(1).nullable().optional(), groupKey: relayGroupKey.nullable().optional() })
    .refine((v) => Object.hasOwn(v, 'name') || Object.hasOwn(v, 'groupKey'), {
      message: 'name 和 groupKey 至少要出现一个字段',
    }),
  res: relaySummary,
}

// §3.4 部署模板：config.toml（占位 token，与仓库 example 一致）/ docker-compose.yml /
// 真实 token（明文——四轮定稿：WebUI 能拿到不是问题；红线是"只在这个出口出现"）。
export const relayDeployTemplate = {
  res: z.object({
    configToml: z.string(),
    dockerCompose: z.string(),
    token: z.string().nullable(),
  }),
}

// ─────────────────────────────────────────────
// 产物拉取观测（docs/design/20）：client → manager 的终态后诊断上报。
//
// 这是普通 client-manager schema（§6.3），**不进** RUNNER_CONTROL_SCHEMA_NAMES / optional /
// native v2 任何一份 runner control contract——runner 完全不解析/不生成/不消费 observation，
// 改这里只会在 `npm run schema:generate` 后新增普通 JSON Schema 文件与 Rust 类型，不影响
// 任何 digest。鉴权用 project token（§6.2）；artifact 的 name/sha/size 由 manager 从已落库
// canonical artifactsResult 派生，不信客户端重复自报（§4.1/§9.1）。
// ─────────────────────────────────────────────

// POST /v1/builds/:jobId/artifact-pull-observations body 里的单个 artifact item——只含客户端
// 能自报的字段；name/sha/size 不在里面（manager 派生，见 artifactPullItemView）。
export const artifactPullItem = z.object({
  // apo_... 由 client 生成，本地 outbox 重试保持不变（幂等主键）。
  id: z.string().min(1),
  // client 自报；manager 必须在 job 的 canonical artifactsResult 里查到（§4.1/§9.1）。
  artifactIndex: z.number().int().nonnegative(),
  // 该 pull 内的处理顺序。
  ordinal: z.number().int().nonnegative(),
  mode: pullMode,
  outcome: pullOutcome,
  // 实际 payload 字节：含差量探测/Range/回退全量/失败前部分传输（§5.2）。
  transferredBytes: bytesCount,
  durationMs: z.number().int().nonnegative(),
  fallbackReason: pullFallbackReason.nullable(),
  failureStage: pullFailureStage.nullable(),
  failureCode: pullFailureCode.nullable(),
  entriesChanged: z.number().int().nonnegative().nullable(),
  entriesTotal: z.number().int().nonnegative().nullable(),
})
export type ArtifactPullItem = z.infer<typeof artifactPullItem>

// 一次 pull 的 session 外壳（§4.1）：承载 preflight 失败与部分成功，jobId 由 URL 路径与
// projectAuth 归属校验注入，不在 body 里（跟 runner control DTO 无任何关系）。
export const artifactPullSession = z.object({
  // 主键；**在 pull 入口独立生成**（`pll_...`），不复用 invocation_id——一次 CLI 进程拉多个
  // job 时 invocation_id 会坍组（§4.1「为什么不复用」）。
  pullId: z.string().min(1),
  // 展示/关联字段：写入非空 ReportMeta.invocation_id，**不作主键**，允许多 session 共享。
  clientInvocationId: z.string().min(1).nullable(),
  trigger: pullTrigger,
  status: pullSessionStatus,
  // snapshot 中 canonical artifact 数量；尚未拿到 snapshot 时可空。
  expectedCount: z.number().int().nonnegative().nullable(),
  attemptedCount: z.number().int().nonnegative(),
  succeededCount: z.number().int().nonnegative(),
  failedCount: z.number().int().nonnegative(),
  unattemptedCount: z.number().int().nonnegative(),
  // 整次 pull 调用持续时间，仅作组标题诊断，不并入 job lifecycle（§4.1）。
  durationMs: z.number().int().nonnegative(),
  // 传输建立耗时：从 pull 入口到 select_transport 返回（Ok 或 Err 都记）；null = 旧 client
  // 或没走到这一步（§4.1「为什么 transportSetupMs 必须是独立分量」）。
  transportSetupMs: z.number().int().nonnegative().nullable(),
  // 网络路径观测（§4.5）：session 级有界摘要。**optional + nullable**（§6.4 兼容矩阵）——
  // 旧 client 不发该字段、连接建立前失败都会是 null；缺字段与显式 null 不是一回事，不能写
  // 成 required 但可 null。manager 只校验形状/长度，不据此做授权/调度/安全判断。
  networkPath: pullNetworkPathSummary.nullable().optional(),
  failureStage: pullFailureStage.nullable(),
  failureCode: pullFailureCode.nullable(),
  // 本次上报之前、本客户端上积压未送达的观测条数（客户端级信号，不是本 job 的），
  // manager 确认后清零（§4.1）。
  lostObservationCount: z.number().int().nonnegative(),
  clientStartedAt: timestampMs,
  clientEndpointId: z.string().min(1).nullable(),
  hostname: z.string().min(1).nullable(),
  clientVersion: z.string().min(1),
})
export type ArtifactPullSession = z.infer<typeof artifactPullSession>

// POST /v1/builds/:jobId/artifact-pull-observations
export const postArtifactPullObservations = {
  req: artifactPullSession
    .extend({
      items: z.array(artifactPullItem).max(50),
    })
    .superRefine((v, ctx) => {
      // session 计数自洽（§4.1）：attempted = succeeded + failed，且每个已尝试 artifact 一条 item
      // （未尝试不伪造 item，由 unattemptedCount 表达）。
      if (v.attemptedCount !== v.succeededCount + v.failedCount) {
        ctx.addIssue({
          code: 'custom',
          message: 'attemptedCount 必须等于 succeededCount + failedCount',
          path: ['attemptedCount'],
        })
      }
      if (v.items.length !== v.attemptedCount) {
        ctx.addIssue({
          code: 'custom',
          message: 'items.length 必须等于 attemptedCount（未尝试 artifact 不伪造 item）',
          path: ['items'],
        })
      }
    }),
  res: z.object({
    pullId: z.string().min(1),
    accepted: z.literal(true),
    receivedCount: z.number().int().nonnegative(),
  }),
}

// GET /api/jobs/:jobId/artifact-pulls 响应里的 item——比 POST body 多出 manager 从 canonical
// artifactsResult 派生的 name/sha/size（§4.1：由 manager 派生，不信客户端重复自报）。
export const artifactPullItemView = artifactPullItem.extend({
  artifactName: z.string().min(1),
  artifactSha256: z.string().regex(/^[a-f0-9]{64}$/),
  originalBytes: bytesCount,
})
export type ArtifactPullItemView = z.infer<typeof artifactPullItemView>

// 一个 session 的完整视图（§4.1/§8）：字段与落库行一致，items 按 ordinal 展开。
export const artifactPullSessionView = z.object({
  pullId: z.string().min(1),
  jobId,
  projectId,
  clientInvocationId: z.string().min(1).nullable(),
  trigger: pullTrigger,
  status: pullSessionStatus,
  expectedCount: z.number().int().nonnegative().nullable(),
  attemptedCount: z.number().int().nonnegative(),
  succeededCount: z.number().int().nonnegative(),
  failedCount: z.number().int().nonnegative(),
  unattemptedCount: z.number().int().nonnegative(),
  durationMs: z.number().int().nonnegative(),
  transportSetupMs: z.number().int().nonnegative().nullable(),
  // 网络路径观测（§4.5）：optional + nullable，同 POST body——旧 Web 的 zod 对象默认剥掉未知
  // 字段、新 Web 对旧 API（无该字段）也必须照常 parse（§6.4 兼容矩阵）。
  networkPath: pullNetworkPathSummary.nullable().optional(),
  failureStage: pullFailureStage.nullable(),
  failureCode: pullFailureCode.nullable(),
  lostObservationCount: z.number().int().nonnegative(),
  clientStartedAt: timestampMs,
  receivedAt: timestampMs,
  clientEndpointId: z.string().min(1).nullable(),
  hostname: z.string().min(1).nullable(),
  clientVersion: z.string().min(1),
  items: z.array(artifactPullItemView),
})
export type ArtifactPullSessionView = z.infer<typeof artifactPullSessionView>

// GET /api/jobs/:jobId/artifact-pulls?cursor=&pageSize=——按 session receivedAt 倒序分页，
// 返回分组结构，不让 Web 从扁平行猜部分成功（§6.1）。
export const listArtifactPulls = {
  res: z.object({
    items: z.array(artifactPullSessionView),
    // 下一页游标（不透明）；null = 没有更多。
    nextCursor: z.string().min(1).nullable(),
  }),
}

// ─────────────────────────────────────────────
// CLI 分发（docs/design/24 §5）
// ─────────────────────────────────────────────
//
// ⚠️ **这一族的 schema 故意不注册进 schema/index.ts 的 `schemas` registry**。
// 注册它 = generate-schema.ts 会为其生成 JSON Schema 并经 typify 生成 Rust 类型，
// 而 forge-client 侧真正需要的是 `GET /v1/client/latest` 那一个响应体（`forge update` 用）——
// 那一条等客户端落地时再单独注册对应的那一个，不要现在把管理面/发布面的 6 个形状全部推给
// Rust 侧生成一堆没人 impl 的类型（本仓库有过一次同类多余注册，见 generate-schema.ts
// 决策记录里 SnapshotEvent/BuildSpec 那段注释）。
// 放在本文件而不是各路由里，仍然是"协议单一真相源"：响应字段的增删要在这里改，改完
// `npm run schema:check` 不受影响（未注册），但 zValidator 会立刻在运行时按这份定义校验。

/** 一个平台的包元数据（下载端点的 X-Forge-Client-* 头就是这三个值）。
 *  ⚠️ 值域是 `KNOWN_CLIENT_RELEASE_PLATFORMS`（认不认识），不是 REQUIRED（齐不齐）——
 *  这条 schema 要能承载 `linux-aarch64` / `windows-x86_64` / `macos-x86_64` 的 asset，否则 PUT 的 **响应校验**
 *  会在它们上传成功之后失败（包已经在库里了，调用方拿到 5xx）。
 *  🔴 这里只能写字面量、不能 `import { KNOWN_CLIENT_RELEASE_PLATFORMS } from '../src/lib/client-release-store.ts'`：
 *  那条链会把 `node:crypto` / `node:fs` 拖进 `schema/`，而 `schema/` 经 `@schema` 别名进浏览器包。
 *  ⇒ 与 `src/lib/client-release-store.ts` 的常量是**两份拷贝**，两处必须同时改
 *  （`schema/__tests__/client-release-platform-parity.test.ts` 就是为这两份拷贝准备的守卫）。 */
export const clientReleaseAssetMeta = z.object({
  platform: z.enum(['macos-arm64', 'linux-x86_64', 'linux-aarch64', 'windows-x86_64', 'macos-x86_64']),
  // manager 自己流式算的（不是上传方自报），见 lib/client-release-store.ts 的 stageIncoming。
  sha256: z.string().regex(/^[0-9a-f]{64}$/),
  sizeBytes: z.number().int().nonnegative(),
})
export type ClientReleaseAssetMeta = z.infer<typeof clientReleaseAssetMeta>

/** 一条 release 的完整对外形状（管理面与发布面共用）。 */
export const clientReleaseRecord = z.object({
  // 规范化后的 X.Y.Z，不带前导 v（24 §6.2）。
  version: z.string().regex(/^\d+\.\d+\.\d+$/),
  state: z.enum(['uploading', 'staged', 'published', 'yanked']),
  // 🔴 服务端根据"走的哪条代码路径"写死，永不受请求影响（24 §5.1）。
  origin: z.enum(['embedded-seed', 'ci']),
  commitSha: z.string().nullable(),
  pipelineId: z.string().nullable(),
  createdAt: z.number().int(),
  publishedAt: z.number().int().nullable(),
  activatedBy: z.string().nullable(),
  assets: z.array(clientReleaseAssetMeta),
})
export type ClientReleaseRecord = z.infer<typeof clientReleaseRecord>

/**
 * GET /v1/client/latest —— 公开、无鉴权（24 §二.2）。
 * `origin` 让"装到的是当天 manager 自带的种子版本"这件事一眼可见，不包装成异常（§5.3）。
 */
export const clientLatest = {
  res: clientReleaseRecord,
}

/**
 * PUT /v1/admin/client-releases/:version/:platform —— 请求体是 gzip 裸字节流，不是 JSON，
 * 所以这里能校验的只有路径与 query。**没有 sha256/size/origin 字段可填**不是疏忽：
 * 这三个值要么服务端自己算（hash/size），要么服务端根据入口写死（origin），
 * 出现在这里就等于开了"调用方自报"的门（24 §5.2 第 3 步、§5.1）。
 * 未知 query 参数按 zod 默认被剥掉、不参与任何判定——§10 那条"故意带 origin=embedded-seed
 * 落库仍是 ci"要的正是这个行为（而且是**成功**落库，不是 400 拒绝；400 拒绝会让那条测试
 * 用一个错误的理由通过）。
 */
export const putClientRelease = {
  req: z.object({
    version: z.string().min(1),
    platform: z.string().min(1),
  }),
  query: z.object({
    commitSha: z.string().min(1).optional(),
    pipelineId: z.string().min(1).optional(),
    // 审计字段（24 §6.5）：记录谁推的，但**不参与** origin 判定。
  }),
  res: z.object({
    version: z.string().regex(/^\d+\.\d+\.\d+$/),
    platform: clientReleaseAssetMeta.shape.platform,
    sha256: clientReleaseAssetMeta.shape.sha256,
    sizeBytes: z.number().int().nonnegative(),
    // created=首次入库；idempotent=同 hash 重跑（CI 重跑同一个 tag 是常态）；
    // conflict 不走这里——它是 409 RELEASE_ASSET_CONFLICT。
    outcome: z.enum(['created', 'idempotent']),
    // 这个版本现在的整体状态（单平台 PUT 完必然是 uploading）。
    state: clientReleaseRecord.shape.state,
  }),
}

/**
 * 只有 `:version` 一个路径参数的端点（finalize / activate / yank / restore 共用）。
 * 🔴 这里**只**做"非空"校验，不做 X.Y.Z 形状校验：形状校验的唯一实现是
 * `lib/client-release-store.ts` 的 `requireCanonicalVersion`（它还要负责去前导 v 并回一个
 * 规范化后的值）。zod 里再写一遍正则就会出现两份规则，而两份不一致时的后果见那段注释。
 */
export const clientReleaseVersionParam = z.object({ version: z.string().min(1) })

/** POST .../finalize —— 无 body，只有路径参数。 */
export const finalizeClientRelease = {
  req: clientReleaseVersionParam,
  res: clientReleaseRecord,
}

/**
 * activate / restore 的共享 JSON body：`expectedCurrentVersion` 是**乐观锁**（CAS），
 * 语义是"调用方认为当前 published 的 latest 是哪一条"（一条 published 都没有时传 null）。
 * 必填：缺了这个字段就无法表达"我以为还没有任何已发布版本"这一支，第一次发布就没有守卫。
 */
export const casClientReleaseRequest = z.object({
  expectedCurrentVersion: z.string().regex(/^\d+\.\d+\.\d+$/).nullable(),
})

/** POST /:version/activate（body 另走 casClientReleaseRequest）。 */
export const activateClientRelease = {
  req: clientReleaseVersionParam,
  res: clientReleaseRecord,
}

/** POST /:version/yank —— 不带 CAS：下线坏版本是"现在就要生效"的动作（24 §5.2 末与 §6.4 的取舍）。 */
export const yankClientRelease = {
  req: clientReleaseVersionParam,
  res: clientReleaseRecord,
}

/** POST /:version/restore —— yanked → published，**与 activate 是两条不同的边**（§5.2），同样带 CAS。 */
export const restoreClientRelease = {
  req: clientReleaseVersionParam,
  res: clientReleaseRecord,
}

/** GET /api/client-releases —— 管理页要看全貌，含未发布与已下线的。 */
export const listClientReleases = {
  res: z.object({
    items: z.array(clientReleaseRecord),
    // latest 单独给一份：管理页要显示"当前对外生效的是哪个"，自己算会跟服务端算的不一致。
    latest: clientReleaseRecord.nullable(),
    // 🔴 §6.4 要求管理页**显眼展示**"有 staged 但未 activate"——闸门没人记得点就等于没有闸门。
    // 这个计数由服务端算好，避免前端从 items 里自己 filter（那会把判据散到浏览器里）。
    stagedCount: z.number().int().nonnegative(),
    // 启动期种子导入是否发生过（跟"当前 latest 是不是种子"无关，见 24 §5.3）。
    seedImported: z.boolean(),
  }),
}

// ─────────────────────────────────────────────
// CLI 发布凭据管理（docs/design/24 §6.5 改稿：凭据落 tokens 表 kind='release'，管理页创建）
// ─────────────────────────────────────────────
//
// 形状逐条对齐既有先例，不发明新的：
//   POST   /api/release-tokens            ← api-tokens.ts 的 page token（明文只在创建这一次返回）
//   GET    /api/release-tokens            ← api-projects.ts 的项目 token 列表（不含明文/hash）
//   POST   /api/release-tokens/:id/revoke ← api-projects.ts:172 的 revoke（含幂等语义）

/** 创建一条发布凭据。没有 role 字段：这不是给人用的会话凭据，admin/readonly 对它无意义。 */
export const createReleaseToken = {
  req: z.object({ name: z.string().min(1) }),
  res: z.object({ tokenId: z.string().min(1), token: z.string().min(1) }),
}

/** 列表项：**永不含明文，也不含 hash**（hash 在库里已足够比对，出现在响应里只是多一份泄露面）。 */
export const releaseTokenSummary = z.object({
  id: z.string().min(1),
  name: z.string().nullable(),
  createdAt: z.number().int(),
  lastUsedAt: z.number().int().nullable(),
  revokedAt: z.number().int().nullable(),
})
export type ReleaseTokenSummary = z.infer<typeof releaseTokenSummary>

export const listReleaseTokens = {
  res: z.object({ items: z.array(releaseTokenSummary) }),
}

export const revokeReleaseToken = {
  res: z.object({ revokedAt: z.number().int() }),
}

// ─────────────────────────────────────────────
// T7：runner 资源视图（负载感知调度，docs/design/33 §五·T7）——独立的只读 API 出口，
// **不并进 apiRunnerItem/GET /api/runners**：那条结构带着 currentJob/协议兼容性等一整套
// 跟"这台机器现在多忙"无关的语义，T7 是 `TelemetrySampleStore.latestFor()` 的第一个生产
// 消费方，值得有自己干净的形状（team-lead T7 裁决①：独立路由/独立页面）。
// ─────────────────────────────────────────────

/**
 * 一个 (runner, definition) 组合的遥测视图——**判别联合，不收 number**：让"failed 显示成
 * 100%"这类错误在类型上写不出来，不是靠渲染时记得判断（team-lead T7 裁决②）。
 *
 * 七态，每一态对应一种"页面该怎么办"：
 *   not-planned           definitionId 从没被下发过计划（manager 侧 `wasDefinitionEverPlanned`
 *                          为 false，如 memory.pressure_level——macOS 专属，未参与当前计划）
 *                          ⇒ 显示"未参与"，不是"已启用但无数据"（裁决④，前提⑥第一次被兑现）
 *   awaiting-first-report  计划里有，manager 还没等到过样本，但 manager 进程刚重启不久
 *                          （见 GET 响应里的 managerStartedAt），可能只是还没到下一次
 *                          上报/低频重发周期——不是"缺失"，是"仓库刚清空、正在等第一条"
 *   missing                计划里有，manager 早该等到过样本（ok 的 10s 节奏或 unsupported
 *                          的 5 分钟重发节奏，等待窗口都已经过了）——值得显眼，这才是真正
 *                          意义上的"缺失"
 *   ok                     最新一次是 ok，带具体数值
 *   failed / unsupported / stale  非 ok 三态，带 errorCode（wire 上 optional，理论上可能
 *                          缺席，页面要有兜底文案）——三个 errorCode 各自对应不同的下一步
 *                          动作，页面层再细分（UNKNOWN_SCOPE/SCOPE_NOT_VERIFIED/
 *                          DEFINITION_REVISION_UNSUPPORTED，裁决③），这里只保证 errorCode
 *                          本身原样透传，不在 API 层丢信息。
 *
 * ⚠️ **没有空白格**：上面七态穷尽了"这个格子该显示什么"的全部情形，UI 组件的 prop 就是
 * 这个判别联合本身（不是先拍平成 `number | null` 再猜），没有任何输入会落在七态之外。
 */
export const telemetrySampleView = z.discriminatedUnion('state', [
  z.object({ state: z.literal('not-planned') }),
  z.object({ state: z.literal('awaiting-first-report') }),
  z.object({ state: z.literal('missing') }),
  z.object({ state: z.literal('ok'), value: z.unknown(), receivedAt: timestampMs }),
  z.object({ state: z.literal('failed'), errorCode: z.string().optional(), receivedAt: timestampMs }),
  z.object({ state: z.literal('unsupported'), errorCode: z.string().optional(), receivedAt: timestampMs }),
  z.object({ state: z.literal('stale'), errorCode: z.string().optional(), receivedAt: timestampMs }),
])
export type TelemetrySampleView = z.infer<typeof telemetrySampleView>

export const apiRunnerTelemetryItem = z.object({
  runnerId: z.string().min(1),
  runnerName: z.string().min(1),
  online: z.boolean(),
  /** key = definitionId（"cpu.busy_ratio" 等）。 */
  samples: z.record(telemetrySampleView),
})
export type ApiRunnerTelemetryItem = z.infer<typeof apiRunnerTelemetryItem>

export const listApiRunnerTelemetry = {
  res: z.object({
    // manager 本次进程启动时刻——`awaiting-first-report` vs `missing` 的判定已经在服务端
    // 做完，web 端不需要用它算什么；留在响应里是给排障用的原始事实
    // （§91：探针要打印原始事实，不能只给结论，方便核对"这批是不是真的还在等待窗口内"）。
    managerStartedAt: timestampMs,
    // registry 里**全部**已知的信号（不是只有当前计划里的那几个）——矩阵要能展示
    // "这个信号存在，但没有参与当前计划"这一格，源头必须是 registry 全集，不能是
    // CURRENT_PLAN_INSTANCES 自己（那样永远不会有 not-planned，因为遍历源本身就是
    // "已经在计划里的东西"）。
    definitions: z.array(z.object({ definitionId: z.string().min(1) })),
    runners: z.array(apiRunnerTelemetryItem),
  }),
}

// ─────────────────────────────────────────────
// 运行时设置（T9）
// ─────────────────────────────────────────────

export const loadAwareSchedulingSetting = {
  res: z.object({ enabled: z.boolean(), threshold: z.number().positive() }),
  patchReq: z
    .object({ enabled: z.boolean().optional(), threshold: z.number().finite().positive().optional() })
    .refine((value) => value.enabled !== undefined || value.threshold !== undefined, '至少需要一个设置字段'),
}

// ─────────────────────────────────────────────
// Runner 告警与 Webhook 通知管理面（docs/design/46 §七）
// ─────────────────────────────────────────────

export const webhookFormat = z.enum(['generic', 'popo', 'popo_app', 'feishu', 'dingtalk', 'slack'])
export type WebhookFormat = z.infer<typeof webhookFormat>

export const subscribableAlertEventType = z.enum([
  'runner.offline',
  'runner.recovered',
  'runner.disk_critical',
  'runner.disk_recovered',
  'runner.fault',
  'runner.tunnel_disconnected',
  'runner.tunnel_recovered',
  'runner.protocol_incompatible',
  'runner.protocol_recovered',
])
export type SubscribableAlertEventType = z.infer<typeof subscribableAlertEventType>

export const alertEventType = z.enum([...subscribableAlertEventType.options, 'webhook.test'])
export type AlertEventType = z.infer<typeof alertEventType>

export const webhookDeliveryStatus = z.enum(['pending', 'succeeded', 'failed'])
export type WebhookDeliveryStatus = z.infer<typeof webhookDeliveryStatus>

export const webhookLastDeliverySummary = z.object({
  id: z.string().min(1),
  eventType: alertEventType,
  status: webhookDeliveryStatus,
  httpStatus: z.number().int().nullable(),
  errorMessage: z.string().nullable(),
  createdAt: timestampMs,
  completedAt: timestampMs.nullable(),
})

export const webhookTargetSummary = z.object({
  id: z.string().min(1),
  name: z.string().min(1),
  format: webhookFormat,
  url: z.string().min(1),
  appKey: z.string().nullable(),
  receiver: z.string().nullable(),
  cardTemplateId: z.string().nullable(),
  hasSecret: z.boolean(),
  enabled: z.boolean(),
  events: z.array(subscribableAlertEventType),
  runnerTagsFilter: z.array(z.string().min(1)),
  cooldownSeconds: z.number().int().min(0).max(86400),
  createdAt: timestampMs,
  updatedAt: timestampMs,
  lastDelivery: webhookLastDeliverySummary.nullable(),
})
export type WebhookTargetSummary = z.infer<typeof webhookTargetSummary>

export const listApiWebhooks = {
  res: z.object({
    items: z.array(webhookTargetSummary),
  }),
}

export const createWebhook = {
  req: z.object({
    name: z.string().trim().min(1).max(120),
    format: webhookFormat,
    url: z.string().trim().optional(),
    appKey: z.string().trim().max(200).nullable().optional(),
    receiver: z.string().trim().max(2000).nullable().optional(),
    cardTemplateId: z.string().trim().max(120).nullable().optional(),
    secret: z.string().trim().min(1).nullable().optional(),
    enabled: z.boolean().optional(),
    events: z.array(subscribableAlertEventType).min(1),
    runnerTagsFilter: z.array(z.string().trim().min(1)).optional(),
    cooldownSeconds: z.number().int().min(0).max(86400).optional(),
  }),
  res: webhookTargetSummary,
}

export const updateWebhook = {
  req: z.object({
    name: z.string().trim().min(1).max(120).optional(),
    format: webhookFormat.optional(),
    url: z.string().trim().optional(),
    appKey: z.string().trim().max(200).nullable().optional(),
    receiver: z.string().trim().max(2000).nullable().optional(),
    cardTemplateId: z.string().trim().max(120).nullable().optional(),
    secret: z.string().trim().nullable().optional(),
    clearSecret: z.boolean().optional(),
    enabled: z.boolean().optional(),
    events: z.array(subscribableAlertEventType).min(1).optional(),
    runnerTagsFilter: z.array(z.string().trim().min(1)).optional(),
    cooldownSeconds: z.number().int().min(0).max(86400).optional(),
  }),
  res: webhookTargetSummary,
}

export const testWebhook = {
  res: z.object({
    deliveryId: z.string().min(1),
    ok: z.boolean(),
    httpStatus: z.number().int().nullable(),
    durationMs: z.number().int().nonnegative(),
    errorMessage: z.string().nullable(),
    responseSnippet: z.string().nullable(),
  }),
}

export const webhookDeliveryItem = z.object({
  id: z.string().min(1),
  targetId: z.string().min(1),
  targetNameSnapshot: z.string().min(1),
  targetFormatSnapshot: webhookFormat,
  eventType: alertEventType,
  runnerId: z.string().nullable(),
  runnerNameSnapshot: z.string().nullable(),
  status: webhookDeliveryStatus,
  attemptCount: z.number().int().nonnegative(),
  httpStatus: z.number().int().nullable(),
  durationMs: z.number().int().nonnegative().nullable(),
  errorMessage: z.string().nullable(),
  responseSnippet: z.string().nullable(),
  payloadJson: z.string(),
  createdAt: timestampMs,
  completedAt: timestampMs.nullable(),
})
export type WebhookDeliveryItem = z.infer<typeof webhookDeliveryItem>

export const listWebhookDeliveries = {
  query: z.object({
    targetId: z.string().min(1).optional(),
    status: webhookDeliveryStatus.optional(),
    eventType: alertEventType.optional(),
    runnerId: z.string().min(1).optional(),
    limit: z.coerce.number().int().min(1).max(100).default(50),
    offset: z.coerce.number().int().min(0).default(0),
  }),
  res: z.object({
    items: z.array(webhookDeliveryItem),
    total: z.number().int().nonnegative(),
  }),
}

export const activeAlertItem = z.object({
  runnerId: z.string().min(1),
  runnerName: z.string().min(1),
  runnerHostname: z.string().min(1),
  executorKind: z.enum(['docker', 'native']),
  runnerTags: z.array(z.string()),
  alertKey: z.string().min(1),
  firedAt: timestampMs,
  summary: z.string(),
  severity: z.enum(['info', 'warning', 'critical']),
  eventType: z.string().min(1),
  details: z.record(z.unknown()),
})
export type ActiveAlertItem = z.infer<typeof activeAlertItem>

export const listActiveAlerts = {
  res: z.object({
    items: z.array(activeAlertItem),
  }),
}

export const alertSettingsSchema = {
  res: z.object({
    offlineThresholdSeconds: z.number().int().min(30).max(3600),
    tunnelThresholdSeconds: z.number().int().min(15).max(3600),
    diskRecoveryPct: z.number().gt(10).max(90),
    managerPublicUrl: z.string(),
  }),
  patchReq: z
    .object({
      offlineThresholdSeconds: z.number().int().min(30).max(3600).optional(),
      tunnelThresholdSeconds: z.number().int().min(15).max(3600).optional(),
      diskRecoveryPct: z.number().finite().gt(10).max(90).optional(),
      managerPublicUrl: z.string().optional(),
    })
    .refine(
      (value) =>
        value.offlineThresholdSeconds !== undefined ||
        value.tunnelThresholdSeconds !== undefined ||
        value.diskRecoveryPct !== undefined ||
        value.managerPublicUrl !== undefined,
      '至少需要一个告警设置字段',
    ),
}

// ─────────────────────────────────────────────
// 个人告警自助订阅与管理面（docs/design/46）
// ─────────────────────────────────────────────

export const alertSubscriptionSummary = z.object({
  id: z.string().min(1),
  email: z.string().min(1),
  enabled: z.boolean(),
  events: z.array(subscribableAlertEventType),
  runnerTagsFilter: z.array(z.string().min(1)),
  cooldownSeconds: z.number().int().min(0).max(86400),
  createdAt: timestampMs,
  updatedAt: timestampMs,
})
export type AlertSubscriptionSummary = z.infer<typeof alertSubscriptionSummary>

export const createAlertSubscription = {
  req: z.object({
    target: z.string().trim().min(1).max(200),
    enabled: z.boolean().optional(),
    events: z.array(subscribableAlertEventType).min(1),
    runnerTagsFilter: z.array(z.string().trim().min(1)).optional(),
    cooldownSeconds: z.number().int().min(0).max(86400).optional(),
  }),
  res: alertSubscriptionSummary,
}

export const listAlertSubscriptions = {
  res: z.object({
    items: z.array(alertSubscriptionSummary),
    activeBotName: z.string().nullable(),
    subscribeUrl: z.string().nullable(),
  }),
}

export const updateAlertSubscription = {
  req: z
    .object({
      enabled: z.boolean().optional(),
      events: z.array(subscribableAlertEventType).min(1).optional(),
      runnerTagsFilter: z.array(z.string().trim().min(1)).optional(),
      cooldownSeconds: z.number().int().min(0).max(86400).optional(),
    })
    .refine(
      (value) =>
        value.enabled !== undefined ||
        value.events !== undefined ||
        value.runnerTagsFilter !== undefined ||
        value.cooldownSeconds !== undefined,
      '至少需要一个订阅更新字段',
    ),
  res: alertSubscriptionSummary,
}

export const publicSubscriptionMeta = {
  res: z.object({
    available: z.boolean(),
    robotName: z.string().nullable(),
    availableTags: z.array(z.string()),
    events: z.array(subscribableAlertEventType),
    managerPublicUrlConfigured: z.boolean(),
  }),
}

export const requestSubscriptionLink = {
  req: z.object({
    email: z.string().trim().min(3).max(200),
  }),
  res: z.object({
    sent: z.literal(true),
    expiresInSeconds: z.number().int().positive(),
  }),
}

export const publicSubscriptionMe = {
  res: z.object({
    email: z.string().email(),
    subscribed: z.boolean(),
    subscription: alertSubscriptionSummary.nullable(),
  }),
}

export const updatePublicSubscriptionMe = {
  req: z.object({
    enabled: z.boolean().optional(),
    events: z.array(subscribableAlertEventType).min(1),
    runnerTagsFilter: z.array(z.string().trim().min(1)).optional(),
    cooldownSeconds: z.number().int().min(0).max(86400).optional(),
  }),
  res: z.object({
    email: z.string().email(),
    subscribed: z.literal(true),
    subscription: alertSubscriptionSummary,
  }),
}

export const testPublicSubscriptionMe = {
  res: testWebhook.res,
}

export const removePublicSubscriptionMe = {
  res: z.object({
    deleted: z.boolean(),
  }),
}

// ─────────────────────────────────────────────
// 远端插件中心分发（docs/design/47 §三）
// ─────────────────────────────────────────────
// 与 clientRelease* 一样，故意不注册进 schema/index.ts 的 `schemas` registry，
// 确保零 CONTROL_PROTOCOL_DIGEST 变更且不污染控制面生成类型。

export const pluginNameRegex = /^[a-z0-9][a-z0-9_-]{0,31}$/

export const pluginReleaseRecord = z.object({
  name: z.string().regex(pluginNameRegex),
  version: z.string().regex(/^\d+\.\d+\.\d+$/),
  state: z.enum(['uploading', 'staged', 'published', 'yanked']),
  origin: z.enum(['ci']),
  commitSha: z.string().nullable(),
  pipelineId: z.string().nullable(),
  createdAt: z.number().int(),
  publishedAt: z.number().int().nullable(),
  activatedBy: z.string().nullable(),
  assets: z.array(clientReleaseAssetMeta),
})
export type PluginReleaseRecordDto = z.infer<typeof pluginReleaseRecord>

export const pluginLatest = {
  res: pluginReleaseRecord,
}

export const putPluginRelease = {
  req: z.object({
    name: z.string().min(1),
    version: z.string().min(1),
    platform: z.string().min(1),
  }),
  query: z.object({
    commitSha: z.string().min(1).optional(),
    pipelineId: z.string().min(1).optional(),
  }),
  res: z.object({
    name: z.string().regex(pluginNameRegex),
    version: z.string().regex(/^\d+\.\d+\.\d+$/),
    platform: clientReleaseAssetMeta.shape.platform,
    sha256: clientReleaseAssetMeta.shape.sha256,
    sizeBytes: z.number().int().nonnegative(),
    outcome: z.enum(['created', 'idempotent']),
    state: pluginReleaseRecord.shape.state,
  }),
}

export const pluginNameParam = z.object({
  name: z.string().min(1),
})

export const pluginReleaseVersionParam = z.object({
  name: z.string().min(1),
  version: z.string().min(1),
})

export const casPluginReleaseRequest = casClientReleaseRequest

export const listPluginReleases = {
  res: z.object({
    name: z.string().regex(pluginNameRegex),
    items: z.array(pluginReleaseRecord),
    latest: pluginReleaseRecord.nullable(),
    stagedCount: z.number().int().nonnegative(),
  }),
}

export const pluginSummaryItem = z.object({
  name: z.string().regex(pluginNameRegex),
  latest: pluginReleaseRecord.nullable(),
  stagedCount: z.number().int().nonnegative(),
  totalCount: z.number().int().nonnegative(),
})

export const listPluginsSummary = {
  res: z.object({
    items: z.array(pluginSummaryItem),
  }),
}
