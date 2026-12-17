// manager/src/lib/log-proxy.ts —— 通过隧道（#54）代理一次到 runner 日志端点的原始 HTTP
// 请求，隧道不可用时 fallback 到直连。
//
// 【为什么从 routes/api-jobs.ts 抽出来】原来这些 helper（`runnerTargetPort`/
// `buildRawHttpGetRequest`/`iterableToWebStream`/`fetchLogsViaTunnel`）都私有在
// api-jobs.ts 里，只有一个消费方（`/api/jobs/:id/logs`，sessionAuth 的 Web UI 管理页）。
// 现在新增 `/v1/builds/:id/logs`（projectAuth，给 `forge logs` CLI 用）是第二个消费方，
// 而且它是纯 "raw 下载" 形态（非 SSE），跟 `/api/jobs/:id/logs?raw=1` 分支要的隧道/兜底/
// 响应转换完全同一套——按仓库"重复代码抽到统一的地方引用"的约定，把共享部分提到这里，
// 两个路由文件各自 import，不各自复制一份容易分叉的判断。
//
// `fetchLogsViaTunnel` 的命名带 "Logs" 是历史原因（它最早只服务日志代理）——函数体本身
// 跟日志无关，是"通过隧道代理一次到 runner HTTP 端点的 GET 请求"的通用实现（#54 设计明确
// 要求抽成独立函数，就是为了给第二个消费方复用，不重新理解一遍隧道协议）。它现在同时被
// 日志 SSE、日志 raw、sync-files 三个端点消费。

import { ApiError } from './errors.ts'
import { parseHttpResponse, type ParsedHttpResponse } from './http-response-parser.ts'
import { proxyHttpRequest, TunnelRequestFailedError, TunnelUnavailableError } from './tunnel-registry.ts'
import { jobStatus, terminalJobStatuses, type JobStatus } from '../../schema/common.ts'
import type { AppDeps } from '../deps.ts'

// ─────────────────────────────────────────────
// 「这个 job 为什么没有日志」的三支判定（单一真相源，SSE 与 raw 下载两条路径共用）
// ─────────────────────────────────────────────
//
// 【背景缺陷】以前 logsGone 的判定只看 runner 对 /v1/jobs/:id/logs 返不返 404，完全不看
// job 自己的状态——而 runner 侧（crates/forge-runner/src/api/logs.rs）的日志密钥文件在
// JobLog::open() 时才落盘，那发生在构建真正开始（进入 running）的时刻。所以
// waiting/leased/syncing/ready/queued/assigned 这些状态下 runner 上**从来没有过**这个
// job 的日志文件，404 是预期的正常状态，不是"曾经有、现在没了"。2026-08-28 生产实测：
// 一个 syncing 中的 job 详情页被渲染成红框「这次构建的日志已经不在了……重试没有用」——
// 说了，但说错了。
//
// 【判据】404 本身有歧义，必须叠加 manager 自己记的 startedAt（到底真的开始过没有）才能
// 翻译成正确的用户提示。三支的重试语义完全不同（等 / 重新提交 / 别再试了），对应 SSE 的
// 三个具名事件（notStartedYet/neverRan/logsGone）与 raw 下载的三个错误码
// （LOGS_NOT_STARTED/LOGS_NEVER_PRODUCED/LOGS_GONE），§㉞：同一事实在两条路径上
// 「能不能重试」必须一致。

export type LogsAbsenceKind = 'notStartedYet'

export interface LogsAbsence {
  kind: LogsAbsenceKind
  status: JobStatus
  message: string
}

/** 第三支（确实跑过、runner 上日志已不在）的提示语——SSE 的 logsGone 事件与 raw 下载的
 * LOGS_GONE 错误共用这一句，保证两条路径字面一致。走到这一支时 startedAt 必非 null，
 * 所以不再提"还没开始执行"那种（已由前两支单独处理的）可能。 */
export const LOGS_GONE_MESSAGE =
  '这个 job 确实执行过，但 runner 上的日志文件已经不在了（已被清理，或那台 runner 重启过）——manager 不保存日志副本、只做转发，无法再翻查'

/** 「开始执行前就终态」那一支（终态 + startedAt 为 null，且 runner 亲自确认没有日志）的
 * 提示语。SSE 的 neverRan 事件与 raw 下载的 LOGS_NEVER_PRODUCED 共用。⚠️ 这一支必须等
 * runner 回 404 才能下结论——见 classifyLogsAbsence 注释里 2026-08-28 的前提修正。 */
export const NEVER_RAN_MESSAGE =
  '这次构建在真正开始执行前就结束了，且 runner 上没有留下日志（被取消或租约过期）——不是日志丢失，重试也不会有；需要重新构建请重新提交'

const NOT_STARTED_MESSAGE = (status: JobStatus): string =>
  `这个 job 还没开始执行（当前状态：${status}），日志会在构建真正开始跑之后产生——不是日志丢失，无需刷新或重试`

/**
 * 按 job 行判定「日志拿不到」属于哪一支。**不发起任何网络请求**——唯一能从 manager
 * 自己记录定论的一支是"还没开始执行且非终态"（notStartedYet）：这时 job 还在同步/排队，
 * runner 侧日志要到容器真正开始跑才落盘（runner 在 exec 之前不写 job 日志）。
 *
 * 🔴 【2026-08-28 前提修正，真机缺陷】这个函数曾经还把「终态 + startedAt 为 null」
 * 短路成 neverRan，依据是"runner 只在构建开始后才写日志"。**这个前提自 2026-08-27 起
 * 不再成立**：runner 的可写性探针/镜像拉取等 pre-container 失败也会写 job 日志（QA
 * 实测：一个 WORKSPACE_NOT_WRITABLE 的 job，runner 上有 614 字节的探针错误日志，
 * `forge logs` 却说"从头到尾没有产生过日志"——说了，但说错了，正是三支判定要修的
 * 那类病，被它自己又造了一个）。所以终态 + startedAt 为 null 现在**返回 null，交给
 * "问 runner"**：runner 有日志就转发，回 404 才翻译成 neverRan。
 *
 * 【取舍如实记录】这让每个"终态且未开始"的 job 的日志翻查多一次 runner 请求（以前
 * 本地短路）。接受这个代价：这类查询（点开一个开始前就失败的 job 的详情页）低频，
 * 而"把存在的日志说成不存在"的正确性代价更高。相对地，notStartedYet 这支保留本地
 * 短路——非终态 job 的日志 SSE 会随 EventSource 重连反复发起，本地短路挡住请求风暴；
 * 这支的短暂失真（万一 runner 已写了 exec 阶段日志而 manager 状态还没推进）会随状态
 * 推进自愈：一旦终态，就走"问 runner"路径把日志找回来。
 *
 * 返回 null 表示"manager 记录不足以定论"，需要真的去问 runner。
 */
export function classifyLogsAbsence(job: { status: string; startedAt: number | null }): LogsAbsence | null {
  if (job.startedAt !== null) return null
  // running 而 startedAt 为 null 是状态机不该出现的组合；真出现时不在这里猜，
  // 交给"问 runner"那条路径。
  if (job.status === 'running') return null
  // 终态 + startedAt 为 null：**不能**本地定论"没有日志"（pre-container 失败也有日志），
  // 返回 null 走"问 runner"——404 才是 neverRan，有日志就转发。
  if ((terminalJobStatuses as readonly string[]).includes(job.status)) return null
  // 其余合法状态（waiting/leased/syncing/ready/queued/assigned）都还没开始执行，且未到
  // runner 写日志的阶段。刻意不枚举这六个值——从 jobStatus 全集里排除 running 与终态
  // 即可，将来加新状态时这条判定自动跟着走，不会漏。
  if ((jobStatus.options as string[]).includes(job.status)) {
    return { kind: 'notStartedYet', status: job.status as JobStatus, message: NOT_STARTED_MESSAGE(job.status as JobStatus) }
  }
  return null
}

/** raw 下载路径的入口闸：还没开始执行（非终态）的 job 直接抛 LOGS_NOT_STARTED，不去问
 * runner。其余情况（含终态 + startedAt 为 null——pre-container 失败可能有日志）都放行
 * 去问 runner，404 再按 startedAt 翻译成 LOGS_NEVER_PRODUCED / LOGS_GONE。 */
export function throwIfLogsAbsent(job: { status: string; startedAt: number | null }): void {
  const absence = classifyLogsAbsence(job)
  if (!absence) return
  throw new ApiError('LOGS_NOT_STARTED', absence.message)
}

/** 问过 runner、拿到 404 之后才调用的翻译：startedAt 为 null（开始执行前就终态，且
 * runner 确认没有日志）⇒ LOGS_NEVER_PRODUCED；非 null（确实跑过）⇒ LOGS_GONE。
 * raw 下载路径用（SSE 路径在 routes/api-jobs.ts 按同一判据选事件名）。 */
export function logsGoneApiErrorAfterRunner404(job: { startedAt: number | null }): ApiError {
  if (job.startedAt === null) return new ApiError('LOGS_NEVER_PRODUCED', NEVER_RAN_MESSAGE)
  return new ApiError('LOGS_GONE', LOGS_GONE_MESSAGE)
}

/** 从 `runners.httpUrl`（形如 `http://127.0.0.1:7979`）里取出端口号——隧道那头 runner
 * 会**忽略**这个值，永远只拨自己（见 `lib/relay-protocol.ts` 头注释"信任边界"），这里
 * 传的是协议字段要求的"建议值"，解析失败时给一个不会用到的占位值，不阻塞主流程（隧道
 * 拨号失败时的真实报错会是 `TunnelRequestFailedError`，不会是这里）。 */
function runnerTargetPort(httpUrl: string): number {
  try {
    const url = new URL(httpUrl)
    if (url.port) return Number(url.port)
    return url.protocol === 'https:' ? 443 : 80
  } catch {
    return 0
  }
}

/** 拼一条原始 HTTP/1.1 GET 请求的字节——隧道搬运的是原始字节，不是"一个请求对象"，见
 * `lib/http-response-parser.ts` 文件头注释。`Host` 头是给目标服务器看的（runner 自己的
 * axum 服务器不校验它，但这是标准 HTTP/1.1 请求本该带的字段，不是可选装饰）。 */
function buildRawHttpGetRequest(path: string, hostHeader: string, extraHeaders: Record<string, string>): Buffer {
  const headerLines = Object.entries({ Host: hostHeader, ...extraHeaders })
    .map(([k, v]) => `${k}: ${v}`)
    .join('\r\n')
  return Buffer.from(`GET ${path} HTTP/1.1\r\n${headerLines}\r\n\r\n`)
}

/**
 * 通过隧道代理一次到 runner 日志端点的请求，拿到解析好的 HTTP 响应。**不做 fallback**——
 * fallback 到直连是调用方的职责（SSE 分支和 `?raw=1` 分支需要用不同的方式呈现失败，不能
 * 在这一层就把两种消费方式的差异揉在一起），这里只管"隧道这条路走不走得通"。`runnerHttpUrl`
 * 由调用方传入（调用方已经查过 `runnersTable` 拿到完整的 runner 行），这个函数不重新
 * 查库——只是用它派生 `targetPort` 这一个协议字段的"建议值"（runner 侧会忽略它，见
 * `runnerTargetPort` 的文档注释）。
 */
export async function fetchLogsViaTunnel(
  deps: AppDeps,
  runnerId: string,
  runnerHttpUrl: string,
  path: string,
  extraHeaders: Record<string, string>,
  signal?: AbortSignal,
): Promise<ParsedHttpResponse> {
  const targetPort = runnerTargetPort(runnerHttpUrl)
  const requestBytes = buildRawHttpGetRequest(path, `127.0.0.1:${targetPort}`, extraHeaders)
  try {
    return await parseHttpResponse(proxyHttpRequest(deps.tunnelRegistry, runnerId, requestBytes, targetPort, 15_000, signal))
  } catch (err) {
    if (err instanceof TunnelUnavailableError || err instanceof TunnelRequestFailedError) throw err
    if (err instanceof Error && err.name === 'AbortError') throw err
    // `HttpResponseParseError`（响应格式不对）或者其它未预期错误——都不是"没有隧道"，
    // 隧道本身是通的，是这次具体请求出了问题，统一包装成 `TunnelRequestFailedError`，
    // 不让一个陌生的错误类型逃出这个函数、被调用方误判成别的分支。
    throw new TunnelRequestFailedError(runnerId, `解析 runner 响应失败: ${err instanceof Error ? err.message : String(err)}`)
  }
}

/** 读取 runner 的小型错误响应时也设上限；成功的日志流永远不经过这个 helper。 */
export async function readParsedBodyText(parsed: ParsedHttpResponse, maxBytes = 64 * 1024): Promise<string> {
  const chunks: Buffer[] = []
  let total = 0
  for await (const chunk of parsed.body) {
    const remaining = maxBytes - total
    if (remaining <= 0) break
    const piece = chunk.subarray(0, remaining)
    if (piece.length > 0) chunks.push(piece)
    total += piece.length
    if (piece.length < chunk.length) break
  }
  return Buffer.concat(chunks).toString('utf8')
}

/** `parsed.body`（`AsyncGenerator<Buffer>`）转成 `Response` 构造函数认的
 * `ReadableStream`——两者形状不同（`AsyncGenerator` 没有 `getReader()`），标准 Web Streams
 * API 没有直接的转换器，手写一个最小的桥接，不是能用现成 API 一步到位省掉的。 */
function iterableToWebStream(source: AsyncGenerator<Buffer>): ReadableStream<Uint8Array> {
  return new ReadableStream<Uint8Array>({
    async pull(controller) {
      const { value, done } = await source.next()
      if (done) {
        controller.close()
        return
      }
      controller.enqueue(value)
    },
    async cancel() {
      // 客户端提前断开下载——通知生成器不需要再继续拉了，避免它在没有消费方的情况下
      // 继续跑（`proxyHttpRequest` 的 `finally` 会摘掉 stream 表项，见该函数文档注释）。
      await source.return(undefined)
    },
  })
}

/** 一条非 SSE 的 raw 下载响应（runner 侧 `?raw=1` 的形态）：隧道优先、直连兜底，成功时
 * 返回 `text/plain` 的流式 `Response`，失败时抛对应的 `ApiError`。`path` 是 runner 侧完整
 * 路径（含查询串，形如 `/v1/jobs/{jobId}/logs?raw=1`），`jobId` 只用于拼
 * `Content-Disposition` 的下载文件名。
 *
 * `job`（status + startedAt）是三支判定的输入（见上方 classifyLogsAbsence）：还没开始
 * 执行（非终态）的 job 在这里直接短路成 LOGS_NOT_STARTED，不去问 runner；其余情况
 * （含终态 + startedAt 为 null——pre-container 失败的 job 可能有日志，2026-08-28 前提
 * 修正）都去问 runner，404 再按 startedAt 翻译成 LOGS_NEVER_PRODUCED / LOGS_GONE
 * （以前这里统一报 JOB_NOT_FOUND，把三种语义完全不同的情况混在一个码里）。 */
export async function proxyRunnerRawDownload(
  deps: AppDeps,
  runner: { id: string; httpUrl: string },
  jobId: string,
  path: string,
  extraHeaders: Record<string, string>,
  job: { status: string; startedAt: number | null },
): Promise<Response> {
  // 先分类再联网：notStartedYet 从 manager 自己的记录就能定论，且 runner 此刻可达与否
  // 跟"为什么没有日志"这个问题的答案无关。
  throwIfLogsAbsent(job)

  const respondFrom = (parsed: ParsedHttpResponse): Response => {
    if (parsed.statusCode < 200 || parsed.statusCode >= 300) {
      // 404 的含义要按 startedAt 翻译：null（开始执行前就终态，runner 亲自确认没有日志）
      // ⇒ LOGS_NEVER_PRODUCED；非 null（确实跑过）⇒ LOGS_GONE（日志曾存在、已不在）。
      // 不静默返回空，也不把 status 藏进一句语焉不详的"runner 拒绝了"里。
      if (parsed.statusCode === 404) {
        throw logsGoneApiErrorAfterRunner404(job)
      }
      throw new ApiError('RUNNER_REQUEST_FAILED', `runner 拒绝了日志下载请求（status=${parsed.statusCode}）`)
    }
    return new Response(iterableToWebStream(parsed.body), {
      status: 200,
      headers: {
        'Content-Type': parsed.headers.get('content-type') ?? 'text/plain; charset=utf-8',
        'Content-Disposition': parsed.headers.get('content-disposition') ?? `attachment; filename="${jobId}.log"`,
      },
    })
  }

  try {
    return respondFrom(await fetchLogsViaTunnel(deps, runner.id, runner.httpUrl, path, extraHeaders))
  } catch (err) {
    if (err instanceof TunnelRequestFailedError) {
      throw new ApiError('RUNNER_REQUEST_FAILED', err.message)
    }
    if (!(err instanceof TunnelUnavailableError)) throw err
    // fallback：没有隧道，退回直连（过渡期兼容路径，见 routes/api-jobs.ts 文件头注释——
    // 三台生产 runner 逐台升级到支持隧道的版本期间，还没升级的继续用直连）。
    console.warn(`[manager] runner ${runner.id} 没有活跃隧道，日志下载 fallback 到直连 ${runner.httpUrl}（三台生产 runner 都升级到支持隧道之后，这条日志应该再也不会出现——留意它确认可以安全删掉 fallback 分支）`)
    try {
      const upstream = await fetch(new URL(`${runner.httpUrl}${path}`), { headers: extraHeaders })
      if (!upstream.ok || !upstream.body) {
        // 跟隧道分支同一个"404 → 按 startedAt 翻译"，不因为走了直连就把"日志没了"
        // 和"这次请求失败"混成一个 502。
        if (upstream.status === 404) {
          throw logsGoneApiErrorAfterRunner404(job)
        }
        throw new ApiError('RUNNER_REQUEST_FAILED', `runner 拒绝了日志下载请求（status=${upstream.status}）`)
      }
      return new Response(upstream.body, {
        status: 200,
        headers: {
          'Content-Type': upstream.headers.get('content-type') ?? 'text/plain; charset=utf-8',
          'Content-Disposition': upstream.headers.get('content-disposition') ?? `attachment; filename="${jobId}.log"`,
        },
      })
    } catch (fallbackErr) {
      if (fallbackErr instanceof ApiError) throw fallbackErr
      throw new ApiError('RUNNER_UNREACHABLE', `runner ${runner.id} 没有活跃隧道，直连也失败: ${fallbackErr instanceof Error ? fallbackErr.message : String(fallbackErr)}`)
    }
  }
}
