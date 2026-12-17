/**
 * 服务端契约的类型镜像。
 *
 * ⚠️ 这是**手写的镜像**，不是生成物——真相源在 `crates/forge-client/src/ui/mod.rs`
 * 的各 handler（`list_jobs` / `job_detail` / `download_artifact`）与
 * `crates/forge-client/src/ide/file_sink.rs`（meta.json 的写入方）。
 * 字段名对不上时**没有任何东西会报错**，只会静默显示空白——改那边时记得回来看一眼。
 *
 * 这里只声明 UI 真正读的字段；`meta.json` 其余字段原样透传，用索引签名兜住。
 */

/** `/api/jobs` 与 `/api/jobs/{id}` 的 meta。 */
export interface Job {
  /** jobId，或提交阶段就失败的记录的 runId（见 mod.rs 的 list_jobs）。 */
  id: string
  /** true = 记录落在 `history/pending/<runId>/`，永远不会 promote 成正式 job。 */
  pending?: boolean
  /**
   * **前端乐观插入的本地记录**（还没有服务端 jobId）——服务端**从不**返回这个字段。
   * 它的 `id` 是本地临时 id（`local_<n>`），拿到 `runId` 后会被替换。
   *
   * ⚠️ 凡是"要拿 `id` 去请求服务端"的地方都必须跳过它（重跑选源、attach 等），
   * 否则会对着一个不存在的 id 发请求，而 404 与"那条记录有问题"长得一样。
   */
  optimistic?: boolean
  project?: string | null
  cwd?: string | null
  /** 重跑用的原始命令（`forge run` 的 argv）。**没有它就不能重跑**（rerun 返回 409）。 */
  command?: string[] | null
  status?: string
  childState?: string
  /** UTC 毫秒。 */
  startedAt?: number | null
  /**
   * 终态时刻（UTC 毫秒）。`file_sink.rs` 的 `JobMeta.finished_at` 序列化成 `finishedAt`，
   * `/api/jobs` 把整份 meta 原样透传 ⇒ 这个字段是有值的。
   * ⚠️ 只有终态才有；**进行中的构建是 null**，派生耗时时要判空，别拿 0 当"已结束"。
   */
  finishedAt?: number | null
  /**
   * 最后一条事件的时刻。服务端优先取 meta.lastEventAtMs（真实接收时刻，含 log），
   * mtime 只作旧 meta 的回退——mtime 会被 rsync/touch/备份弄假新鲜。
   */
  lastEventAt?: number | null
  lastEventAtMs?: number
  /**
   * **预分配的那个 runId**（`sess_<毫秒>_<pid>`）：`forge run` 启动时写进 meta
   *（`cli/run.rs` 的 `Invocation{ invocation_id }`，界面发起时它就是 `POST /api/builds` 返回的那个）。
   * 🔴 它是**预分配 runId ↔ 真实 jobId 之间唯一的桥梁**——pending 目录名就是它，
   * 构建 promote 之后目录改名成 `job_…`，只剩这个字段还记得当初那次提交（B5 靠它认领）。
   * 旧记录没有这个字段。
   */
  invocationId?: string
  exitCode?: number | null
  truncated?: boolean
  runnerName?: string
  errorCode?: string
  [k: string]: unknown
}

/** `artifact_completed` 事件（产物只出现在事件里，meta 不存）。 */
export interface Artifact {
  event: 'artifact_completed'
  /** 事件自身的 index，**下载端点按它匹配**，不是数组下标。 */
  index?: number
  name?: string
  localPath?: string
  bytesTransferred?: number
  size?: number
  mode?: string
  sha256?: string
  [k: string]: unknown
}

/** `/api/jobs/{id}` 的响应。 */
export interface JobDetail {
  meta: Job
  artifacts: Artifact[]
  eventsCount: number
  buildLogBytes: number
  /** 本机完整 build.log 路径（只展示/复制，不作为任何服务端读路径输入）。 */
  buildLogPath: string
  lastEventAt: number | null
}

/** SSE `/api/jobs/{id}/events` 每条 data 的完整信封。 */
export interface Envelope {
  localSeq: number
  recvAtMs: number
  invocationId: string
  event: { event: string; [k: string]: unknown }
}

export function asRecord(v: unknown): Record<string, unknown> {
  return (v && typeof v === 'object' ? v : {}) as Record<string, unknown>
}

/* ════════════════════════════════════════════════════════════════════════════
 * 阶段 2B 新接口的类型镜像（写操作界面用）
 *
 * ⚠️ 同样**手写镜像**，字段名对不上不会有任何东西报错（只会静默显示空白）。
 * 真相源：`crates/forge-client/src/ui/mod.rs` 的各 handler 与
 * `crates/forge-client/src/ide/file_sink.rs` 的 `HistoryUsage`。
 * ════════════════════════════════════════════════════════════════════════════ */

/**
 * `GET /api/workspaces/presets?cwd=` 里的一个 task 预设（工程 `.forge/config.toml`
 * 的 `[tasks.*]`）。
 *
 * ⚠️ `prepare` / `steps` 是**步骤数组**（每条步骤自己是一个 argv 数组）——服务端原样给，
 * 界面按"准备步骤 / 主步骤 / 产物"三类只读展示。**没有任何字段叫 `description`**：
 * `TaskConfig` 里没有这个字段（13 号 §五 未决项 7），界面不要为它留空位。
 */
export interface PresetTask {
  name: string
  /** 准备步骤（`before_script`），每条是 argv。 */
  prepare?: string[][]
  /** 主步骤（`script`），每条是 argv。 */
  steps?: string[][]
  artifacts?: string[]
  tags?: string[]
  /**
   * 这个预设还带四时点钩子。本阶段（2B 的 task 第 1 段）的执行链路**不支持**它
   * ⇒ 界面据此把该项标成不可提交**并说明原因**，而不是让用户点了没反应。
   */
  hasHooks?: boolean
  /**
   * task 自己声明的 `image` key。**没声明就是 `null`**。
   * ⚠️ 单看它**判断不了**能不能提交：`[tasks.X]` **不继承** `[run]`，所以"没写 image"很常见，
   * 而**没 image 但有 `tags`** 是合法的（host executor）。判据用 `missingRequired`。
   */
  image?: string | null
  /**
   * 缺了会被 manager 拒（`INVALID_BODY`）的字段名。**当前只可能是 `['tags']` 或 `[]`**
   *（2026-09-12 从 `['image']` 改来：manager 那条 refine 的 `path` 是 `['config','tags']`、
   * 文案也说"请声明 tags"，报 `image` 会把人引去做错的补救）。
   * ⚠️ **值会变，所以界面不要按它的内容拼提示**（见 `utils.configLimits`）。
   *
   * 🔴 **这才是"能不能提交"的判据**（服务端算好的），**不要**自己从 `image == null` 推：
   * 那个推法会把"没 image 但有 tags"这种**合法**的 task 误报成不能跑。
   */
  missingRequired?: string[]
  /** 缺失时的可读原因（manager 原话，界面**照用**）；不缺时为 `null`。 */
  configBlockReason?: string | null
}

/** `GET /api/workspaces/presets?cwd=` 的响应。 */
export interface Presets {
  /**
   * 配置实际来自哪个目录。`ProjectConfig::discover` 会**往上找**，所以它可能不等于请求里的
   * `cwd`（例如 cwd 是子目录）。界面按这个值说明"读的是哪份配置"。
   */
  cwd: string
  tasks: PresetTask[]
}

/**
 * `GET /api/history/usage`（服务端 `HistoryUsage` 是 `rename_all = "camelCase"`）。
 *
 * 🔴 三条 `limit*` **从服务端的 `Limits` 现取**，界面不要另写常量——
 * 两份迟早分叉，而分叉的表现是「页面说还能放，实际已经被回收了」。
 */
export interface HistoryUsage {
  totalBytes: number
  /** `build.log` 正文占的部分（「清理」能回收的就是它，其余是 meta 与事件）。 */
  logBytes: number
  jobCount: number
  /** `history/pending/` 下的记录数（与左栏口径一致）。 */
  pendingCount: number
  limitBytes: number
  limitJobs: number
  limitDays: number
}

/**
 * 会起 forge 子进程的四个端点（`/api/builds`、`/jobs/{id}/cancel`、`/attach`、`/rerun`）
 * 成功时的响应体。
 *
 * 🔴 `runId` 是**关联键**（预先分配、经 `FORGE_INVOCATION_ID` 传给子进程）——
 * 前端拿它在列表里把"我提交的那一行"与服务端记录对上；`spawnedPid` 只作展示/排查。
 */
export interface SpawnResult {
  ok: true
  runId: string
  spawnedPid: number
}

/** `POST /api/history/cleanup` 的响应。 */
export interface CleanupReport {
  ok: true
  /** 被清空正文的 `build.log` 条数。 */
  removedLogs: number
  freedBytes: number
  /** 看起来还在跑、被跳过的条数（**不是失败**，是刻意的保护）。 */
  skippedActive: number
}

/** 同步清单里的一条：`op` = A 新增 / M 修改 / D 删除（服务端字段名就是 `op`）。 */
export interface SyncFileEntry {
  path: string
  op: string
  /** 字节数。删除的条目没有这个值。 */
  bytes?: number | null
}

/**
 * `GET /api/jobs/{id}/sync-files` 的响应 = `history/<jobId>/sync-files.json` 原文。
 *
 * 形状的真相源在 Rust 侧：写方 `ide/file_sink.rs` 的 `write_sync_files()`，
 * 读方 `ui/mod.rs` 的 `job_sync_files()`（只做 JSON 解析校验、原样回给前端）。
 * 读不到 ⇒ **404**（"这次构建没有清单"与"清单是空的"是两件事）。
 */
export interface SyncFilesManifest {
  entries: SyncFileEntry[]
  /** 清单本身被截断（超过上限只留前 N 条）。 */
  truncated?: boolean
  added?: number
  modified?: number
  deleted?: number
}
