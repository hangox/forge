/**
 * 与 daemon 的 UI server 对话（crates/forge-client/src/ui/mod.rs 的路由表）。
 *
 * ⚠️ 所有请求都是**同源**的：页面由 daemon 自己 serve，cookie（SameSite=Strict）自动带。
 * 不要给这里加任何 baseURL / 跨域配置——安全模型建立在「只 bind 127.0.0.1 + Host 校验 +
 * cookie + 写端点两道 CSRF 闸」之上，跨源会把前三条一次性作废。
 */

import type { HistoryUsage, Job, JobDetail, Presets, SyncFilesManifest } from './types'
import { parseCurrent, type DebugCurrent } from './debug-session'
import { getLocale } from '@/i18n'

async function getJson<T>(path: string): Promise<T> {
  const r = await fetch(path)
  if (!r.ok) throw new Error(`${path} → HTTP ${r.status}`)
  return (await r.json()) as T
}

/** `/api/jobs`：meta.json 的投影，按 startedAt 倒序（最近的在前）。 */
export async function fetchJobs(): Promise<Job[]> {
  const body = await getJson<{ jobs?: Job[] }>('/api/jobs')
  return body.jobs ?? []
}

/** `/api/jobs/{id}`：meta + 产物聚合 + 日志字节数/路径。 */
export async function fetchJobDetail(id: string): Promise<JobDetail> {
  return getJson<JobDetail>(`/api/jobs/${encodeURIComponent(id)}`)
}

/**
 * `/api/health`：不吃 cookie 的探活口，也给出 CLI 版本与**所在机器的主机名**。
 *
 * ⚠️ `hostname` 是 dev-client 后加的字段：**老 daemon 不返回它**，缺失时是 `undefined`。
 * 消费方（顶栏「本机 <主机名>」）必须**不显示**而不是兜底成某个常量——
 * 兜底会在一台别人的机器上显示成这里写死的名字，而那种错没有任何东西会报出来。
 */
export interface Health {
  ok?: boolean
  version?: string
  hostname?: string
}

/** `/api/health`：daemon 的存活与身份。 */
export async function fetchHealth(): Promise<Health> {
  return getJson<Health>('/api/health')
}

/**
 * 写端点：`POST /api/jobs/{id}/rerun`。
 *
 * 两道 CSRF 闸（服务端 `rerun` handler 强制）：
 * ① `Sec-Fetch-Site: same-origin` —— 浏览器自动带，跨站请求拿不到这个值；
 * ② `X-Forge-UI: 1` —— 自定义头，跨站简单请求（表单/img）带不上。
 * **不要移除这个头**：移除后本机页面自己也会 403；而它存在正是「本机 HTTP 服务
 * 不能被任意网页触发一次真实构建」的那道闸。
 */
export async function postRerun(id: string): Promise<Response> {
  return fetch(`/api/jobs/${encodeURIComponent(id)}/rerun`, {
    method: 'POST',
    headers: { 'X-Forge-UI': '1' },
  })
}

/** SSE：概览事件流。`exclude=log` 是刻意的——长构建的事件流 99% 是 log 行。 */
export function eventsUrl(id: string, after?: number | null): string {
  const base = `/api/jobs/${encodeURIComponent(id)}/events`
  return after == null ? `${base}?exclude=log` : `${base}?after=${after}`
}

/** SSE：日志流。`offset` = 起始字节偏移（首连从尾部 64KB 起）。 */
export function logUrl(id: string, offset: number): string {
  return `/api/jobs/${encodeURIComponent(id)}/log?offset=${offset}`
}

/** 一次性拉全量原始事件流（诊断页用，不走 78k 条 EventSource 消息）。 */
export async function fetchRawEvents(id: string): Promise<string> {
  const r = await fetch(`/api/jobs/${encodeURIComponent(id)}/events/raw`)
  if (!r.ok) throw new Error(`events/raw → HTTP ${r.status}`)
  return r.text()
}

/* ════════════════════════════════════════════════════════════════════════════
 * 阶段 2B 的写端点（阶段 3 的写操作界面用）
 *
 * 🔴 **失败响应有两种形状，必须都吃**。服务端有两个层次的拒绝：
 * ① **spawn 层**（`SpawnForgeError`）⇒ `{ok:false, error, exitCode?}` + 409/500；
 * ② **校验层**（cwd 不存在 / 没有 `.forge/config.toml` / 不在 history 里 /
 *    command 形状不对 / task 不存在）⇒ **纯文本体** + 400/403/409。
 * 只按 JSON 解析的话，②的那句话会被吞成"未知错误"——而那正是用户唯一能照做的指引
 * （「先在终端里对这个工程跑一次 `forge run`，之后再从这里发起」）。
 * ════════════════════════════════════════════════════════════════════════════ */

/**
 * 写端点的统一结果。
 *
 * ⚠️ **不用 `Response` 往外传**：`Response` 的 body 只能读一次，调用方拿到它之后
 * 想拿错误原因就得再读一次（读第二次会抛 "body already read"）——那是个只在
 * 错误分支才出现的陷阱。这里把"读一次、判一次、给出人能看的原因"收在一处。
 */
export type WriteResult =
  | { ok: true; status: number; /** 原始 JSON 体（含 runId / spawnedPid / path 等）。 */ data: Record<string, unknown> }
  | {
      ok: false
      status: number
      /** 面向用户的原因（服务端的 `error` 字段或纯文本体）。 */
      error: string
      /**
       * 子进程跑起来了、但在做出成功信号之前就退出了（例如 attach 一个已取消/已失败的构建
       * ⇒ `RemoteFailure`；cancel 一个已终态构建 ⇒ `ALREADY_TERMINAL`）。
       * **有值就属于这一档**——它与"请求没送到 daemon / 服务端在入口就拒了它"是两回事。
       * ⚠️ **但它可能是 `0`**（干净退出、什么都没做成），所以"是不是被这个操作本身拒的"
       * 要判 `!== 0`，别判"字段在不在"（契约原文见 `api.writeFailureText`）。
       */
      exitCode?: number
      /** 那条命令自己的 stderr（有就给，用于展示）。 */
      stderr?: string
      /** 服务端稳定错误码；英文界面不直接渲染服务端 prose。 */
      errorCode?: string
      errorParams?: Record<string, unknown>
    }

/**
 * 从失败响应的**文本体**里取「给人看的理由」。
 *
 * 🔴 **服务端的失败体不是同一种形态**（dev-client 2026-09-12 指出，我第一版漏了这条）：
 *   · `spawn` 层（`SpawnForgeError`）⇒ **JSON**：`{"ok":false,"error":"…","exitCode":…,"stderr":…}`
 *   · 校验层 / `rerun` 的另两档（`JobAccessError`、`rerun_argv`）⇒ **纯文本**：「…一句话」
 * ⇒ 只按 `text()` 取会**把原始 JSON 贴到界面上**（`{"ok":false,…}` 当人话显示）。
 *
 * ⚠️ 这个函数是**唯一的实现**：`readWriteResult`（走共享 helper 的调用点）与
 * **裸 `Response` 的调用点**（目前只有 rerun 的 `GroupBuildButton`）都调它——
 * 两处各写一遍迟早漂移，而那正是这条链路此前的病（见该组件的注释）。
 */
export function failureReasonFrom(status: number, text: string): string {
  try {
    const parsed: unknown = JSON.parse(text)
    if (parsed && typeof parsed === 'object' && typeof (parsed as { error?: unknown }).error === 'string') {
      const body = parsed as { error: string; errorCode?: unknown; errorParams?: Record<string, unknown>; diagnostic?: unknown }
      const localized = localizedError(body.errorCode, body.errorParams, status)
      if (localized) return localized
      const diagnostic = typeof body.diagnostic === 'string' ? body.diagnostic.trim() : body.error.trim()
      if (diagnostic) return `${getLocale() === 'en-US' ? 'Raw diagnostic' : '原始诊断'}: ${diagnostic}`
    }
  } catch {
    /* 纯文本体：正常情况（校验层就是这么回的），下面按文本取 */
  }
  const diagnostic = text.trim()
  return diagnostic ? `${getLocale() === 'en-US' ? 'Raw diagnostic' : '原始诊断'}: ${diagnostic}` : `HTTP ${status}`
}

/** 稳定错误码到界面文案；`error` 只作为旧 daemon 的兼容回退。 */
export function localizedError(code: unknown, params: Record<string, unknown> | undefined, status: number): string | null {
  if (typeof code !== 'string') return null
  const cwd = typeof params?.cwd === 'string' ? params.cwd : ''
  const exitCode = params?.exitCode == null ? '' : String(params.exitCode)
  const en = getLocale() === 'en-US'
  switch (code) {
    case 'CWD_MISSING':
      return en ? `Workspace is missing or is not a directory: ${cwd} (this build cannot be rerun)` : `工作目录不存在或不是一个目录：${cwd}（这条历史记录的工作目录已被删除或移动，无法重跑）`
    case 'PROCESS_EARLY_EXIT':
      return en ? `forge exited immediately (exit code ${exitCode || 'unknown'}); the operation did not complete` : `forge 进程启动后立刻退出（退出码 ${exitCode || '未知'}），这次操作没有完成`
    case 'SPAWN_FAILED':
      return en ? `Could not start forge (HTTP ${status})` : `无法拉起 forge（HTTP ${status}）`
    case 'REQUEST_FAILED':
      return en ? `The request was rejected (HTTP ${status})` : `请求被拒绝（HTTP ${status}）`
    default:
      return null
  }
}

/** 把一次响应读成 `WriteResult`。`Response` 的 body 在这里**只读一次**。 */
async function readWriteResult(r: Response): Promise<WriteResult> {
  const text = await r.text()
  let data: Record<string, unknown> | null = null
  try {
    const parsed: unknown = JSON.parse(text)
    if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) data = parsed as Record<string, unknown>
  } catch {
    /* 纯文本体：正常情况（校验层就是这么回的），下面按文本取原因 */
  }
  if (r.ok && data && data.ok === true) return { ok: true, status: r.status, data }
  // 理由的取法只此一处（纯函数，两处消费）——见 `failureReasonFrom` 的注释。
  const reason = failureReasonFrom(r.status, text)
  const exitCode = typeof data?.exitCode === 'number' ? data.exitCode : undefined
  const stderr = typeof data?.stderr === 'string' && data.stderr
    ? data.stderr
    : typeof data?.diagnostic === 'string' && data.diagnostic ? data.diagnostic : undefined
  const errorCode = typeof data?.errorCode === 'string' ? data.errorCode : undefined
  const errorParams = data?.errorParams && typeof data.errorParams === 'object' ? data.errorParams as Record<string, unknown> : undefined
  return { ok: false, status: r.status, error: reason, exitCode, stderr, errorCode, errorParams }
}

/**
 * 一次写操作失败的**可持久展示形态**。
 *
 * 🔴 为什么不能只靠 toast：toast **1.8 秒后自动消失**（`Feedback.useToast`）⇒
 * 折叠出来的"原始输出"放进去等于没人能点开。所以分工是：
 * **toast 说"失败了"（即时）**，这个东西交给详情页那块常驻的框（可停留、可点开、可关）。
 *
 * `error` 存的是**已经拼好的人话**（`writeFailureText` 的产物）——box 与 toast 因此
 * 必然是同一句话，不会出现"两处说法不一致"。
 */
export interface ActionFailure {
  /** 动作名（「取消」/「接上」），用于文案。 */
  action: string
  /** 人话（含动作名与结论）。 */
  error: string
  exitCode?: number
  /**
   * **原始输出**（服务端字段名仍是 `stderr`）：stderr 优先，**stderr 为空时是 stdout 兜底**
   *（2026-09-12 dev-client 把 cancel/attach 的 stdout 也接成管道之后如此——`attach` 一个已取消的
   * 构建时，那句话只打在 stdout 上，此前界面上只剩"退出码 1"、没有任何细节）。
   * ⚠️ 所以界面上的标签写「查看原始输出」，**不要**写"的 stderr"。
   */
  stderr?: string
  errorCode?: string
  errorParams?: Record<string, unknown>
}

/** 从写端点的失败分支构造 `ActionFailure`（成功时调用方传 `null`）。 */
export function toActionFailure(
  r: { error: string; exitCode?: number; stderr?: string; errorCode?: string; errorParams?: Record<string, unknown> },
  action: string,
): ActionFailure {
  return { action, error: writeFailureText(r, action), exitCode: r.exitCode, stderr: r.stderr, errorCode: r.errorCode, errorParams: r.errorParams }
}

/**
 * 写端点失败时的**用户可见文案**——唯一出口，别在各调用点自己拼。
 *
 * 🔴 要区分的是两件事（`exitCode` 有没有值就是那条分界线）：
 *  - **有 `exitCode`**：命令真的跑起来了、是它自己拒绝了这个操作 ⇒ 用户该知道
 *    "不是网络/凭据问题，是这个操作在当前状态下不被接受"（例如对已终态的构建取消）；
 *  - **没有**：请求没送到 daemon，或服务端在入口就把它拒了。
 * 两种都带上服务端原话，用户拿去对日志/找人对得上。
 */
/**
 * `cli::ExitCode::NotReady`（`crates/forge-client/src/cli/mod.rs`）——**引源码里的定义，不写字面量**：
 * 请求合法但目标此刻不在，**重试会成功**（与 `Usage(2)` 的"重试必定再败"相对）。
 * ⚠️ 改这个数值就是改一份**跨语言契约**（Rust 侧是权威），别在别处再写一遍 4。
 */
const NOT_READY_EXIT_CODE = 4

export function writeFailureText(r: { error: string; exitCode?: number }, action: string): string {
  if (typeof r.exitCode === 'number') {
    // 🔴 判"它自己拒绝了这次操作"要看 **`exitCode !== 0`**，不是"字段在不在"。
    // 服务端契约（dev-client 2026-09-12，`SpawnForgeError::body` 的注释）：这一档只在
    // "子进程跑起来了、在做出成功信号之前就退出了"时出现，而 **`exitCode` 可能是 0**
    //（干净退出、但什么都没做成）。把那种情况说成"它自己拒绝了"不精确——**它没拒绝，
    // 它什么都没做**，用户的下一步动作也不一样（该去查为什么没落盘，而不是去查状态机）。
    if (r.exitCode === 0) {
      return `${action}没成功：${r.error}（forge 干净退出（退出码 0）却没做成事 —— 不是这个操作被拒，也不是网络/凭据问题）`
    }
    if (r.exitCode === NOT_READY_EXIT_CODE) {
      // 🔴 这一档与"确定性否决"分开：`cli::ExitCode::NotReady(4)` 的原文是
      // 「请求本身合法，但目标资源此刻还不存在——**稍后用同样的输入重试会成功**」，
      // 界线是"重试会不会变好"（`cli/mod.rs` 里 Usage(2) 写的是"重试必定再败"）。
      // 说成"它拒绝了这个操作"会把一个中间态说成终局，用户的下一步动作也就跟着错。
      //
      // ⚠️ **可达性未核实**（dev-client 2026-09-12，我原样记下来，别再往下传成结论）：
      // `cli/mod.rs` 列的"真实路径会给 4"的是 4xx 暂时性码（LOGS_NOT_STARTED、
      // WORKSPACE_RESERVED…），而 **cancel / attach 这两条路上到底给不给 4，没有核实**；
      // 他们还核过 attach 的终态回放**吃掉了** LOGS_NOT_STARTED（`attach.rs::replay_history_logs`
      // 把两个错误分支都吞成 `tracing::warn!`）⇒ 这一档可能是**防御性**的、今天走不到。
      // 所以：**可以说"稍后再试"，但不要写"这条路上会遇到 503"**。
      return `${action}没成功：${r.error}（forge 退出码 4 —— 目标此刻还不在，是**中间态**：稍后用同样的输入重试会成功）`
    }
    return `${action}没成功：${r.error}（forge 退出码 ${r.exitCode} —— 命令跑到了，是它自己拒绝了这个操作）`
  }
  return `${action}失败：${r.error}（请求没送到 daemon，或 daemon 在入口就拒了它）`
}

/** 写端点的公共调用：POST + 两道 CSRF 闸里的那一半（`X-Forge-UI`）。 */
async function postWrite(path: string, body?: unknown): Promise<WriteResult> {
  const r = await fetch(path, {
    method: 'POST',
    headers: {
      'X-Forge-UI': '1',
      // 只有真带 body 时才声明 content-type：空体的 POST 带它没有意义。
      ...(body === undefined ? {} : { 'Content-Type': 'application/json' }),
    },
    body: body === undefined ? undefined : JSON.stringify(body),
  })
  return readWriteResult(r)
}

/**
 * `GET` 版的 [`postWrite`]：**成功时同样要求 `ok: true`**（`readWriteResult` 的判据），
 * 失败时把 `errorCode` / 服务端原话一起交出来。
 *
 * 🔴 **它是给"失败也要有结构"的只读端点用的**（目前只有 `GET /api/report/preview`）。
 * 默认的 `getJsonOrThrow` 在失败时只抛 `new Error(响应体原文)`——对一次错误响应来说那是
 * **一坨 JSON**，调用方拿不到码、只能把这坨字符串直接摆到界面上（2026-09-15 真机验收
 * 抓到的缺陷：预检失败时红框里就是原始 JSON）。判据是**这个端点的失败要不要分档**：
 * 要 ⇒ 走这里拿 `WriteResult`；不要（失败只意味着"重试下一拍"）⇒ 继续用 `getJsonOrThrow`。
 */
async function getWriteResult(path: string): Promise<WriteResult> {
  const r = await fetch(path)
  return readWriteResult(r)
}

/**
 * `POST /api/builds` —— 在某个工作目录发起一次构建。
 *
 * `command`（远端命令，如 `["./gradlew", ":app:assembleDebug"]`）与 `task`（工程里定义的
 * 预设名）**只能给一个**；服务端会拒掉"两个都给"或"都没给"。
 * 服务端校验：cwd 必须存在、该目录自己有 `.forge/config.toml`、且出现在本机 history 里。
 */
export async function postBuild(body: { cwd: string; command?: string[]; task?: string }): Promise<WriteResult> {
  return postWrite('/api/builds', body)
}

/** `POST /api/jobs/{id}/cancel`：在 `meta.cwd` 里起 `forge cancel <id>`。 */
export async function postCancel(id: string): Promise<WriteResult> {
  return postWrite(`/api/jobs/${encodeURIComponent(id)}/cancel`)
}

/** `POST /api/jobs/{id}/attach`：起 `forge attach <id>`，续写同一个 history 目录。 */
export async function postAttach(id: string): Promise<WriteResult> {
  return postWrite(`/api/jobs/${encodeURIComponent(id)}/attach`)
}

/** `POST /api/jobs/{id}/artifacts/{index}/reveal`：在文件管理器里定位产物。 */
export async function postReveal(id: string, index: number): Promise<WriteResult> {
  return postWrite(`/api/jobs/${encodeURIComponent(id)}/artifacts/${index}/reveal`)
}

/** `POST /api/history/cleanup`：只删 `build.log` 正文、跳过看起来还在跑的构建。 */
export async function postCleanup(): Promise<WriteResult> {
  return postWrite('/api/history/cleanup')
}

/* ════════════════════════════════════════════════════════════════════════════
 * APK 一键安装（docs/todo/2026-09-20-Forge-Client-UI-APK-一键安装与参数记忆.md）
 * ════════════════════════════════════════════════════════════════════════════ */

/** 一台 `adb devices -l` 报出来的设备（服务端 `adb_install::AdbDevice`）。 */
export interface AdbDevice {
  serial: string
  /** `device` 才可选；其它值（`offline`/`unauthorized`/…）一律不可选，只用于展示原因。 */
  state: string
  model?: string | null
}

/**
 * `GET /api/adb/devices`：**GET 但要过同源双闸**——这个请求会真的起一次本机 `adb` 子进程，
 * 与 `postSelftest` 同一条理由（服务端 `adb_install::adb_devices` 的注释），
 * 所以走 `getWriteResult` 的同款封装，只是额外带上 `X-Forge-UI`。
 * `r.ok` 时设备列表在 `r.data.devices`。
 */
export async function fetchAdbDevices(): Promise<WriteResult> {
  const r = await fetch('/api/adb/devices', { headers: { 'X-Forge-UI': '1' } })
  return readWriteResult(r)
}

/** `POST /api/jobs/{id}/artifacts/{index}/install` 的请求体。 */
export interface InstallOptions {
  serial: string
  /** `-r`：覆盖安装，保留数据。 */
  reinstall: boolean
  /** `-d`：允许版本降级。 */
  allowDowngrade: boolean
  /** `-g`：安装时即授予全部运行时权限。 */
  grantPermissions: boolean
  /** 安装成功后是否额外发起 Debug 启动（`adb shell am start -D`）。 */
  launchDebug: boolean
}

/**
 * Debug 启动的结果（安装成功之后，仅当 `launchDebug` 为真时才有这一段）。
 *
 * 🔴 **`attempted`/`ok` 分开**：`attempted: false` ⇒ 用户没勾选，压根没试；
 * `attempted: true, ok: false` ⇒ 试过但没成功，`reason` 给出**具体**原因（SDK/aapt 缺失、
 * 解析失败、`am start` 本身失败）——绝不把"没启动"说成"启动了"。
 */
export interface InstallLaunchResult {
  attempted: boolean
  ok: boolean
  reason?: string
  package?: string
  activity?: string
}

/** `POST /api/jobs/{id}/artifacts/{index}/install` 的成功体（`r.data` 按这个形状读）。 */
export interface InstallOutcome {
  installed: boolean
  launch: InstallLaunchResult | null
}

/** `POST /api/jobs/{id}/artifacts/{index}/install`：把一个 APK 产物装到选中的设备。 */
export async function postInstall(id: string, index: number, opts: InstallOptions): Promise<WriteResult> {
  return postWrite(`/api/jobs/${encodeURIComponent(id)}/artifacts/${index}/install`, opts)
}

/** 安装参数记忆（服务端 `install_prefs::InstallPrefs`）。 */
export interface InstallPrefs {
  version: number
  reinstall: boolean
  allowDowngrade: boolean
  grantPermissions: boolean
  launchDebug: boolean
  /** 展示用：上次选择过的设备标签——**不是**可复用的设备身份，见服务端模块头。 */
  lastDeviceLabel: string | null
}

/** `GET /api/install-prefs`：文件不存在时服务端已经兜成默认值，不会 404。 */
export async function fetchInstallPrefs(): Promise<InstallPrefs> {
  return getJsonOrThrow<InstallPrefs>('/api/install-prefs')
}

/** `PUT /api/install-prefs`：整体替换。`version` 由服务端决定，调用方不用管。 */
export async function putInstallPrefs(prefs: Omit<InstallPrefs, 'version'>): Promise<WriteResult> {
  return writeRequest('PUT', '/api/install-prefs', prefs)
}

/* ════════════════════════════════════════════════════════════════════════════
 * 远程求助会话（docs/design/36 §9.3）
 * ════════════════════════════════════════════════════════════════════════════ */

/**
 * `POST /api/debug-sessions` —— 在本机发起一次远程求助。
 *
 * **同源双闸**（`X-Forge-UI` + `Sec-Fetch-Site`，由 [`postWrite`] 那一半带上）。
 * 这条闸在这里比别处更要紧：发起求助等于**把"以我的身份执行任意命令"这个能力**交出去，
 * 而它一旦被任意网页触发，用户什么都没看到就已经把机器打开了。
 *
 * 失败分档（服务端给稳定码，界面按码说话，不要压成一句"发起失败"）：
 * * 409 `DEBUG_SESSION_ALREADY_RUNNING` —— 本机已经有一场在跑；
 * * 409 纯文本 —— cwd 不在本机构建历史里 / 目录下没有 `.forge/config.toml` / 时长越界。
 */
export async function startDebugSession(body: {
  cwd: string
  ttlSeconds?: number
  /** 一句话说明"哪里不对"（§9.6）。**可选**：不传或空串时求助文本里不出现这一段。 */
  symptom?: string
}): Promise<WriteResult> {
  return postWrite('/api/debug-sessions', body)
}

/**
 * `GET /api/debug-sessions/current` —— 当前（或最近一次）会话。
 *
 * **没有会话是正常返回**（`{session: null}`，不是 404）⇒ 返回的 `view` 是 `null`，
 * 两种形态都由 `lib/debug-session.ts` 的 `parseCurrent` 处理。
 */
export async function fetchDebugSession(): Promise<DebugCurrent> {
  const r = await fetch('/api/debug-sessions/current')
  const text = await r.text()
  if (!r.ok) throw new Error(text.trim() || `debug-sessions/current → HTTP ${r.status}`)
  const parsed = parseCurrent(JSON.parse(text) as unknown)
  if (!parsed) throw new Error('求助会话的状态读不出来（服务端返回的形状不认识）')
  return parsed
}

/** `POST /api/debug-sessions/current/end` —— 结束当前求助（原因由服务端写死 `host_ended`）。 */
export async function endDebugSession(): Promise<WriteResult> {
  return postWrite('/api/debug-sessions/current/end')
}

/**
 * SSE：求助会话的事件流（状态变化 + 命令记录 + 陌生人尝试）。
 *
 * **断线重连交给浏览器**（`EventSource` 自带，会带上 `Last-Event-ID`），不要自己写重连
 * ——服务端那一侧就是按这个头做续传的（`ui/mod.rs` 的 `debug_session_events_sse`）。
 * 服务端每次连接都会把缓冲里的历史重放一遍，所以**消费方必须按 `seq` 去重**
 * （`lib/debug-session.ts` 的 `mergeEvents`）。
 */
export function debugSessionEventsUrl(): string {
  return '/api/debug-sessions/current/events'
}

/* ════════════════════════════════════════════════════════════════════════════
 * 排障（设计稿 §11，2026-09-15）：本机自检 + 上报诊断报告
 *
 * 🔴 **失败的判据**：这四个端点全部走 `postWrite`/`getJsonOrThrow`，而成功体的判据是
 * `r.ok && data.ok === true`（`readWriteResult`）。服务端这几条**从一开始就带 `ok: true`**
 * ——历史上有过一条只差这个键、导致界面上一条结论都到不了的真实缺陷（自检/上报端点在
 * Rust 侧的 `selftest::run` 与 `report_task` 的注释里都逐字写了这一条）。
 *
 * ⚠️ 解析交给 `lib/selftest.ts` / `lib/report.ts` 的纯函数：这里只负责"把响应体拿出来"，
 * 不负责"它是不是我们认识的形状"（与 `network-check.ts` 的分工同一条）。
 * ════════════════════════════════════════════════════════════════════════════ */

/**
 * `POST /api/selftest`：在本机读一遍（**只读、不上传任何内容**），拿回统一结构的行 +
 * 网络连通性那一行。
 *
 * 🔴 **它不是"写操作"，但走 POST + 两道 CSRF 闸**：这个请求会真的让本机发出站 TCP 探测
 * （manager `/healthz` + relay 目标），而本页的 daemon 只 bind 127.0.0.1 —— 不带闸的入口
 * 等于让任意网页能借用户的浏览器扫他的内网（判据是"这个请求有没有副作用"，不是"它改不改库"）。
 *
 * `jobId` 为 `null` 时服务端会退到"历史里最近一条记录"（并把这件事写进结果），
 * 所以顶栏那个入口在没有选中构建时也能用。
 */
export async function postSelftest(jobId: string | null): Promise<WriteResult> {
  return postWrite('/api/selftest', jobId ? { jobId } : {})
}

/**
 * `GET /api/report/preview?jobId=`：上报按钮**按下之前**要显示的东西（范围 / 清单 / token）。
 *
 * 🔴 **它返回 `WriteResult` 而不是直接抛/解析响应体**（2026-09-15 改的，真机验收抓到的
 * 缺陷）：预检失败是**有分档的**——"这台机器一份日志都没有"与"这条构建的日志不在这台机器上"
 * 的下一步动作完全不同（先去跑一次构建 / 换成整机范围）。而 `getJsonOrThrow` 在失败时只会
 * 抛 `new Error(响应体原文)` ⇒ 调用方拿不到码，只能把那坨 JSON 原样摆进红框——实测当时
 * 界面上就是一段 `{"ok":false,"errorCode":…}`。
 */
export async function fetchReportPreview(jobId: string | null): Promise<WriteResult> {
  const qs = jobId ? `?jobId=${encodeURIComponent(jobId)}` : ''
  return getWriteResult(`/api/report/preview${qs}`)
}

/**
 * `POST /api/report`：起一次上报（打包 + 上传），拿回 `taskId`。
 *
 * **不在这里等它跑完**：一次几百 MB 的上传要几十秒，fetch 挂在那儿既拿不到进度也没法取消。
 * 之后用 `fetchReportTask` 轮询。
 */
export async function postReport(jobId: string | null): Promise<WriteResult> {
  return postWrite('/api/report', jobId ? { jobId } : {})
}

/** `GET /api/report/{taskId}`：轮询进度 / 终态。 */
export async function fetchReportTask(taskId: string): Promise<unknown> {
  return getJsonOrThrow<unknown>(`/api/report/${encodeURIComponent(taskId)}`)
}

/** `POST /api/report/{taskId}/cancel`：中止上传（**不动本地日志**）。 */
export async function postCancelReport(taskId: string): Promise<WriteResult> {
  return postWrite(`/api/report/${encodeURIComponent(taskId)}/cancel`)
}

/**
 * 写端点的公共调用（`postWrite` 的通用版本）：`DELETE`/`PUT`/`POST` 都走同一套
 * CSRF 头 + 失败体解析（`readWriteResult`）。「管理构建历史」MVP v1 用它接隐藏/删除/还原。
 */
async function writeRequest(method: 'DELETE' | 'PUT' | 'POST', path: string, body?: unknown): Promise<WriteResult> {
  const r = await fetch(path, {
    method,
    headers: {
      'X-Forge-UI': '1',
      ...(body === undefined ? {} : { 'Content-Type': 'application/json' }),
    },
    body: body === undefined ? undefined : JSON.stringify(body),
  })
  return readWriteResult(r)
}

/**
 * `DELETE /api/jobs/{id}`：移入回收站（`history/.trash/<id>/`），**不真删字节**——
 * 10 秒 toast 可撤销，之后仍能从回收站手动还原（本轮未做自动过期）。
 * 进行中的记录会被服务端拒绝（409）；调用前界面应已经把按钮禁用了。
 */
export async function deleteJob(id: string): Promise<WriteResult> {
  return writeRequest('DELETE', `/api/jobs/${encodeURIComponent(id)}`)
}

/** `POST /api/jobs/{id}/restore`：把回收站里的一条记录还原回原位置（`delete` 的对称操作）。 */
export async function restoreJob(id: string): Promise<WriteResult> {
  return writeRequest('POST', `/api/jobs/${encodeURIComponent(id)}/restore`)
}

/** 隐藏偏好——只影响这台机器上界面怎么过滤列表，manager 侧的 job 记录不受影响。 */
export interface Prefs {
  hiddenProjects: string[]
  hiddenCwds: string[]
}

/** `GET /api/prefs`：文件不存在时服务端已经兜成空数组，不会 404。 */
export async function fetchPrefs(): Promise<Prefs> {
  return getJsonOrThrow<Prefs>('/api/prefs')
}

/** `PUT /api/prefs`：整体替换（不是 merge）——界面每次都发完整的隐藏名单。 */
export async function putPrefs(prefs: Prefs): Promise<WriteResult> {
  return writeRequest('PUT', '/api/prefs', prefs)
}

/** 回收站里的一条记录。 */
export interface TrashItem {
  id: string
  deletedAt: string | null
  bytes: number
  command?: string[] | null
  cwd?: string | null
  project?: string | null
}

/** `GET /api/trash`：回收站列表 + 总占用（与「历史占用」是两个独立的数字，见 §9.5）。 */
export async function fetchTrash(): Promise<{ items: TrashItem[]; bytes: number }> {
  return getJsonOrThrow<{ items: TrashItem[]; bytes: number }>('/api/trash')
}

/** GET 端点：非 2xx 时把**纯文本体**当错误原因抛出去（同上，别吞掉那句话）。 */
async function getJsonOrThrow<T>(path: string): Promise<T> {
  const r = await fetch(path)
  const text = await r.text()
  if (!r.ok) throw new Error(text.trim() || `${path} → HTTP ${r.status}`)
  return JSON.parse(text) as T
}

/**
 * `GET /api/workspaces/presets?cwd=` —— 某个工作目录的 task 预设。
 *
 * ⚠️ 这个端点**不要求 cwd 在 history 里**（第一次接入 forge 的工程也该能列出自己的 task），
 * 但**要求 `cwd/.forge/config.toml` 存在**（否则 409）。
 */
export async function fetchPresets(cwd: string): Promise<Presets> {
  return getJsonOrThrow<Presets>(`/api/workspaces/presets?cwd=${encodeURIComponent(cwd)}`)
}

/** `GET /api/history/usage`：历史占用（真实值 + 自动回收的三条上限）。 */
export async function fetchHistoryUsage(): Promise<HistoryUsage> {
  return getJsonOrThrow<HistoryUsage>('/api/history/usage')
}

/**
 * `GET /api/jobs/{id}/sync-files`：这次构建同步了哪些文件。
 *
 * 🔴 **404 不是错误**：服务端语义是"这次构建没有清单"（提交阶段失败的、或老记录）
 * ——与"清单是空的（真的一个文件都没同步）"是两件事，见 `ui/mod.rs` 的 `job_sync_files`。
 * 所以 404 返回 `null`，由调用方决定"整卡不渲染"。其它非 2xx 才抛。
 */
export async function fetchSyncFiles(id: string): Promise<SyncFilesManifest | null> {
  const r = await fetch(`/api/jobs/${encodeURIComponent(id)}/sync-files`)
  if (r.status === 404) return null
  if (!r.ok) throw new Error(`sync-files → HTTP ${r.status}`)
  return (await r.json()) as SyncFilesManifest
}
