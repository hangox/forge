/**
 * 「上报诊断报告」卡片的**展示层模型**（排障抽屉，设计稿 §11.2）。
 *
 * ## 它对应后端什么
 * - `GET  /api/report/preview?jobId=` → {@link ReportPreview}（按下按钮**之前**要显示的东西）
 * - `POST /api/report`                → `{taskId}`
 * - `GET  /api/report/{taskId}`       → {@link ReportTaskState}（进度 / 终态）
 * - `POST /api/report/{taskId}/cancel`
 *
 * 后端那份定义在 `crates/forge-client/src/report/upload.rs`（失败的稳定码）与
 * `crates/forge-client/src/ui/mod.rs`（任务状态机的字段）。**这个文件是它在前端的镜像**
 * ——对不上时不会有任何东西报错（`lib/types.ts` 文件头记过同一件事），所以两边的字段集合
 * 各有一条测试钉着。
 *
 * ## 🔴 失败不是一句话
 * `network` / `413` / `507` / `503` / `no-token` 这五种**下一步动作完全不同**（换网络重试 /
 * 改成小包 / 等维护者清盘 / 等 manager 起来 / 让维护者发 token）。把它们显示成同一句"上传失败"
 * 是本仓库反复记过的那一类缺陷——**不是界面什么都不说（静默失效），而是说了但说错了**
 * ——用户会照着一条错的指引去试，失败之后还怀疑是自己做错了。
 *
 * ⚠️ 服务端还会给出一个兜底码 `rejected`（服务端拒了、但不属于上面四类）与 `local`
 * （打包这一步就失败了）。**它们不能被映射到最近的已知项**：那会让一个没见过的拒绝显示成
 * "服务端存储满了"，而用户照着清盘等了半天还是失败。
 *
 * ## 🔴 失败有两层，**两套码、两套文案，别合并**
 * 上面那张 `FAILURE_COPY` 讲的是**上传阶段**（包已经打好了，在发的路上出的问题）。
 * **预检阶段**（按按钮之前的 `GET /api/report/preview`）另有一张 {@link PRECHECK_FAILURE_COPY}
 * ——它有自己的两档成因（整机没日志 / 这条构建没日志），而上传那五档的文案在那个阶段**是错的**
 * （那里一个字节都还没发，"上传中途连接被重置"说的不是这件事）。
 * 两张表的码也**互不认领**：`no-logs` 在上传那张表里必须落 `unknown`，反之亦然——
 * 合并任何一张都会让另一边把"我不认识这个码"静默吃掉。两条断言都在 `report.test.ts` 里钉着。
 */

import type { I18nKey } from '@/i18n'

/* ════════════════════════════════════════════════════════════════════════════
 * 预检（按下按钮之前的那些事实）
 * ════════════════════════════════════════════════════════════════════════════ */

export type ReportScopeKind = 'job' | 'machine'

export interface ReportPreview {
  scope: {
    kind: ReportScopeKind
    /** 只有 `job` 档有。 */
    jobId: string | null
    /** 这次会读的那个日志文件的绝对路径（失败时「日志还在本机 X」用的就是它）。 */
    logPath: string
    logName: string | null
  }
  hasToken: boolean
  /** token 来自哪个文件（`~/.forge` 之外的工程配置）——**展示用**，不是凭据本身。 */
  tokenOrigin: string | null
  /** 非 `null` 时按钮禁用（当前只有 `no-token` 一种）。 */
  blockedReason: string | null
  /** 「这次会打包」那段清单（三段：client.log / meta.jsonl / host(+config)）。 */
  files: Array<{ name: string; note: string }>
  /** 预估字节数（**读盘前的下界，不是打包结果**）。 */
  bytes: number
  /** 单份报告的服务端上限（`bundle::SERVER_MAX_BYTES`，服务端给，前端不写死）。 */
  limitBytes: number
}

/** 把 `GET /api/report/preview` 的响应体解析出来；认不出来返回 `null`。 */
export function parseReportPreview(data: unknown): ReportPreview | null {
  if (!data || typeof data !== 'object' || Array.isArray(data)) return null
  const body = data as Record<string, unknown>
  const scope = body.scope
  if (!scope || typeof scope !== 'object') return null
  const s = scope as Record<string, unknown>
  if (s.kind !== 'job' && s.kind !== 'machine') return null
  if (typeof s.logPath !== 'string' || !s.logPath) return null
  if (typeof body.hasToken !== 'boolean') return null
  if (!Array.isArray(body.files)) return null
  const files = body.files.filter(
    (f): f is { name: string; note: string } =>
      !!f && typeof f === 'object' && typeof (f as Record<string, unknown>).name === 'string',
  )
  return {
    scope: {
      kind: s.kind,
      jobId: typeof s.jobId === 'string' ? s.jobId : null,
      logPath: s.logPath,
      logName: typeof s.logName === 'string' ? s.logName : null,
    },
    hasToken: body.hasToken,
    tokenOrigin: typeof body.tokenOrigin === 'string' ? body.tokenOrigin : null,
    blockedReason: typeof body.blockedReason === 'string' ? body.blockedReason : null,
    files,
    bytes: typeof body.bytes === 'number' ? body.bytes : 0,
    limitBytes: typeof body.limitBytes === 'number' ? body.limitBytes : 0,
  }
}

/* ════════════════════════════════════════════════════════════════════════════
 * 任务状态机
 * ════════════════════════════════════════════════════════════════════════════ */

/**
 * 五个阶段（**封闭集合**，与 Rust 侧 `ReportTaskInner::phase` 一一对应）。
 * `packing` / `uploading` 是过程，其余三个是终态。
 */
export type ReportPhase = 'packing' | 'uploading' | 'done' | 'failed' | 'canceled'

export interface ReportTaskState {
  phase: ReportPhase
  /** 只有 `uploading` 有：已交给传输层的字节数。 */
  sentBytes?: number
  /**
   * 只有 `uploading` 有：这次要发的总字节数。
   * 🔴 **`0` 的语义是"还不知道"**（包还没构造完）——界面据此**不画百分比**，
   * 而不是画一个 0% 的进度条（那看起来像"卡住了"）。
   */
  totalBytes?: number
  /* ── phase === 'done' ── */
  reportId?: string
  /** 服务端**真正落库**的 jobId；`orphan` 就是"这个字段是 null"。 */
  jobId?: string | null
  /** 没挂在任何 jobId 上（编号是找回它的唯一钥匙）。 */
  orphan?: boolean
  /** 发生过"manager 不认识这个 jobId、改成不挂 jobId 重传"。 */
  retriedWithoutJob?: boolean
  bytes?: number
  truncated?: boolean
  inProgress?: boolean
  /** 服务端拼好的查看命令（`forge logs <jid> --client` 或 `forge logs --report <id>`）。 */
  viewCommand?: string
  /* ── 终态都有的 ── */
  /** 「日志还在本机 X」那一句用的路径。 */
  localPath?: string
  /* ── phase === 'failed' ── */
  code?: string
  detail?: string
}

export function isTerminalPhase(phase: ReportPhase): boolean {
  return phase === 'done' || phase === 'failed' || phase === 'canceled'
}

/** 从响应体里认出一个任务状态；认不出来返回 `null`（调用方照原样显示，不猜）。 */
export function parseReportTaskState(data: unknown): ReportTaskState | null {
  if (!data || typeof data !== 'object' || Array.isArray(data)) return null
  const body = data as Record<string, unknown>
  const phase = body.phase
  if (phase !== 'packing' && phase !== 'uploading' && phase !== 'done' && phase !== 'failed' && phase !== 'canceled') {
    return null
  }
  const num = (v: unknown): number | undefined => (typeof v === 'number' ? v : undefined)
  const str = (v: unknown): string | undefined => (typeof v === 'string' && v ? v : undefined)
  return {
    phase,
    sentBytes: num(body.sentBytes),
    totalBytes: num(body.totalBytes),
    reportId: str(body.reportId),
    jobId: typeof body.jobId === 'string' ? body.jobId : body.jobId === null ? null : undefined,
    orphan: body.orphan === true,
    retriedWithoutJob: body.retriedWithoutJob === true,
    bytes: num(body.bytes),
    truncated: body.truncated === true,
    inProgress: body.inProgress === true,
    viewCommand: str(body.viewCommand),
    localPath: str(body.localPath),
    code: str(body.code),
    detail: str(body.detail),
  }
}

/* ════════════════════════════════════════════════════════════════════════════
 * 失败分型
 * ════════════════════════════════════════════════════════════════════════════ */

/**
 * 七种失败：设计稿点名的五种 + 两个兜底。
 *
 * `unknown` 是"服务端给了一个我不认识的码"（前后端版本对不上）——**它显示服务端原话，
 * 不映射到任何已知项**（设计稿 §11.4 的那条兜底规则，与 `network-check.ts` 的
 * `unrecognized` 同一条）。
 */
export type ReportFailureKind = 'network' | '413' | '507' | '503' | 'no-token' | 'rejected' | 'local' | 'unknown'

const KNOWN_FAILURE_CODES: ReadonlySet<string> = new Set(['network', '413', '507', '503', 'no-token', 'rejected', 'local'])

export function failureKindOf(code: string | undefined): ReportFailureKind {
  if (code && KNOWN_FAILURE_CODES.has(code)) return code as ReportFailureKind
  return 'unknown'
}

/**
 * 文案表：标题 / 码 / 说明 / 下一步。**文案在 i18n 里（key）；`code` 是原样显示的稳定码
 * ——它不翻译。**
 *
 * 🔴 `code` **不是** i18n key（别把它改成 `I18nKey`）：它是贴给别人看的机器标识
 * （`network` / `413` / `507` / `503` / `no-token`），与运维、日志、协议里写的必须是同一个串。
 * `unknown` 档的码是 `null` —— 那时界面上**不显示码 chip**，只显示服务端原话，
 * 而不是编一个"看起来像码"的东西。
 */
export const FAILURE_COPY: Record<ReportFailureKind, { title: I18nKey; code: string | null; desc: I18nKey; next: I18nKey }> = {
  network: { title: '上传失败：连接中断', code: 'network', desc: '上传失败：连接中断·说明', next: '上传失败：连接中断·下一步' },
  '413': { title: '被拒绝：报告太大', code: '413', desc: '被拒绝：报告太大·说明', next: '被拒绝：报告太大·下一步' },
  '507': { title: '被拒绝：服务端报告存储已满', code: '507', desc: '被拒绝：报告存储已满·说明', next: '被拒绝：报告存储已满·下一步' },
  '503': { title: '上传失败：manager 暂时不可用', code: '503', desc: '上传失败：manager 暂时不可用·说明', next: '上传失败：manager 暂时不可用·下一步' },
  'no-token': { title: '不能上传：这个工程没有配置 project token', code: 'no-token', desc: '不能上传：没有 token·说明', next: '不能上传：没有 token·下一步' },
  rejected: { title: '上传被服务端拒绝', code: 'rejected', desc: '被服务端拒绝·说明', next: '被服务端拒绝·下一步' },
  local: { title: '打包失败：这份报告没能生成', code: 'local', desc: '打包失败·说明', next: '打包失败·下一步' },
  unknown: { title: '上传失败', code: null, desc: '未知失败·说明', next: '未知失败·下一步' },
}

/* ════════════════════════════════════════════════════════════════════════════
 * 预检失败的展示模型（**与上面那张上传失败表是两套，别合并**）
 * ════════════════════════════════════════════════════════════════════════════ */

/**
 * 预检（`GET /api/report/preview`）失败的三档。**它与 {@link ReportFailureKind} 是两个
 * 不同的阶段，两套码、两套文案**——不共用一张表，理由有两条，各自都够：
 *
 * ① **上传那五档的文案在预检阶段是错的**：`network` 的原文是"包已经打好了，但上传中途连接
 *    被重置"、`413`/`507`/`503` 讲的是服务端收包时的拒绝。而预检失败时**一个字节都还没发**
 *    ——套用它们会让用户去查一个根本没发生的上传（§㉞：说了但说错了比不说糟）。
 * ② **预检有自己的两档专属成因**（`no-logs` / `job-log-missing`），它们在上传阶段不存在。
 *
 * ⚠️ 与 `ReportFailureKind` 同名不代表同物：`failureKindOf('no-logs')` 必须落 `unknown`
 * ——那是**另一个阶段**的码表。两条断言都在测试里钉着。
 */
export type PrecheckFailureKind = 'no-logs' | 'job-log-missing' | 'other'

/** 预检这一层认识的稳定码（**服务端** `ui/mod.rs` 的 `failure_with_code` 产出）。 */
const PRECHECK_FAILURE_CODES: ReadonlySet<string> = new Set(['no-logs', 'job-log-missing'])

/** 认不出的码一律落 `other`——**不映射到最近的已知项**（同 `failureKindOf`）。 */
export function precheckFailureKindOf(code: string | undefined): PrecheckFailureKind {
  if (code && PRECHECK_FAILURE_CODES.has(code)) return code as PrecheckFailureKind
  return 'other'
}

/**
 * 预检失败的三件文案（标题 / 码 / 说明 / 下一步）。规格同上传那张表：**码是稳定机器标识，
 * 不是 i18n key**；`other` 档的码是 `null`（界面上不显示 chip，只贴服务端原话——
 * 不编一个"看起来像码"的东西）。
 */
export const PRECHECK_FAILURE_COPY: Record<
  PrecheckFailureKind,
  { title: I18nKey; code: string | null; desc: I18nKey; next: I18nKey }
> = {
  'no-logs': {
    title: '还不能打包：这台机器上没有任何客户端日志',
    code: 'no-logs',
    desc: '整机范围会自动挑最近的一份日志，而这台机器眼下没有任何一份可以打包的——常驻 daemon 自己这次运行的 session 日志会被排除在外。',
    // ⚠️ 这里点名自检**不是**把自检变成上报的前置条件（设计稿 §11 开头那条"两块互不依赖"
    // 仍然成立）：它只是"这台机器上一份能交出去的东西都没有"时的**替代交付物**——用户真正的
    // 目的是给维护者一份现场，而自检结果（纯文本、可复制）是这种情况下唯一能给的那一份。
    next: '先在任意工程里跑一次构建（forge run）或 forge pull 产生日志；急着给维护者一份现场的话，可以跑上面的自检并把结果复制成纯文本发过去。',
  },
  'job-log-missing': {
    title: '还不能打包：这条构建在本机没有客户端日志',
    code: 'job-log-missing',
    desc: '服务端只认本机这一份日志，而两处都没找到：这条构建自己工程的 .forge/logs/，以及 ~/.forge/logs/。常见原因是日志已被清理，或这次运行没跑到拿到 jobId 那一步。',
    next: '改成「不挂构建（整机）」传整机范围，或在本机重跑一次这条构建再看。',
  },
  other: {
    title: '还不能打包：这次上报没能开始',
    code: null,
    desc: '上报在打包之前就停住了，原因不在本页认识的这几种里（原话见下）。此刻一个字节都没有发出去，所以这不是"上传失败"。',
    next: '把下面这段原话发给维护者；在原因消除之前，重试同样的输入不会变好。',
  },
}

/**
 * 一次预检失败的可展示形态。`detail` 是**服务端原话**（`diagnostic`），照原样贴出来——
 * 与上传失败卡同一条口径：那句原话是排查者唯一能拿到的一手现场，不翻译、不替换。
 */
export interface PrecheckFailure {
  kind: PrecheckFailureKind
  detail: string | null
}

/**
 * 从一次 HTTP 失败的响应里读出预检失败的分型。
 *
 * 入参就是 `lib/api.ts` 那个写端点失败体的形状（`WriteResult` 的失败分支）：
 * `errorCode` 是稳定码，`stderr` 位置上放的其实是服务端的 `diagnostic`（见 `readWriteResult`）。
 *
 * ⚠️ **认不出码的那一档把 HTTP 状态一起带进 `detail`**：那时用户手上只剩"服务端说了一句
 * 什么样的话 + 它回的是几号"，而状态码是唯一能跟服务端日志对上的坐标。
 */
export function precheckFailureFrom(r: {
  status: number
  errorCode?: string
  error: string
  stderr?: string
}): PrecheckFailure {
  const kind = precheckFailureKindOf(r.errorCode)
  const raw = (r.stderr ?? '').trim() || r.error.trim()
  if (kind !== 'other') return { kind, detail: raw || null }
  return { kind, detail: raw ? `HTTP ${r.status} · ${raw}` : `HTTP ${r.status}` }
}

/** 字节数 → `1.8 MB`（与 `lib/format.ts` 的展示口径分开：这里要的是固定的两位小数风格）。 */
export function formatReportBytes(bytes: number | undefined): string {
  if (bytes == null || !Number.isFinite(bytes) || bytes < 0) return '—'
  const units: Array<[number, string]> = [
    [1024 * 1024 * 1024, 'GB'],
    [1024 * 1024, 'MB'],
    [1024, 'KB'],
  ]
  for (const [scale, unit] of units) {
    if (bytes >= scale) {
      const value = bytes / scale
      return `${value >= 10 ? value.toFixed(0) : value.toFixed(1)} ${unit}`
    }
  }
  return `${bytes} B`
}
