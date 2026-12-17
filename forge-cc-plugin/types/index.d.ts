/**
 * forge 的快照与状态合同（plugin.json 的 types 字段指到这里）。
 *
 * 为什么状态合同必须住在这个文件、不能写在 hooks 模块里：`claude plugin validate` 要求
 * 「manifest 的 types 合同里必须点名 forge.snap」，写在 hooks 模块里会被判错
 * （`forge.snap is not declared`）。
 *
 * 注意：这个文件必须**自包含**（不 import、不 reference 任何东西），而且**不许有不可见字符**
 * ——variation selector（U+FE0F）、零宽字符、双向控制符一律会让 validate 报
 * 「an invisible or reordering character」。所以这里的注释刻意用朴素标点。
 *
 * 形状照 **`manager/schema/client-progress.ts`（zod，P1 的实现口径）**，它与
 * `docs/design/41-client进度查询API设计.md` §2 的差异（后加的字段）都以 zod 为准：
 * `apiVersion` / `pending` / `lifecycle` / `reason` / `stale` / `unknownStatus`，
 * 且 `stage` 可以是 null。
 */

/** 五段里的一段在阶段条上的一格。`state` 由服务端给，mod 不再自己推导。 */
export type ProgressStep = {
  /** submit | sync | queue | build | artifact（服务端段名）。 */
  key: string
  /** pending | done | current | failed | stale | canceled（服务端判定）。 */
  state: string
  /** 该段耗时，**服务端用 asOfMs 现算**——mod 不拿本地时钟再算一遍。拿不到是 null。 */
  durationMs: number | null
}

/** 同步段的进度采样。`phase` 与 `elapsedMs` 在契约里是非空的。 */
export type ProgressSync = {
  phase: string
  bytesSent: number
  bytesTotal: number
  throughputBytesPerSecond: number | null
  etaMs: number | null
  elapsedMs: number
}

/** 同步完成后的最终统计；只在 observing 且 stage 不是 sync 时非空，与 sync 互斥。 */
export type ProgressSyncFinal = {
  bytesSent: number
  bytesTotal: number
  throughputBytesPerSecond: number | null
  etaMs: number | null
  elapsedMs: number
}

/** 排队段。`scope` 是**闭集合**（P1 已钉死两个值），所以可以中文化。 */
export type ProgressQueue = {
  position: number | null
  scope: string
  etaSeconds: number | null
}

/**
 * 拉产物的实时采样（2026-10-09 新增的契约字段）。**只在 observing 且停在产物段时非空**
 * （与 `sync` 同一条透出纪律）。
 *
 * 🔴 `mode` 是「这是全量还是差量」的**唯一权威**：差量只传与旧产物不同的那部分，
 * 传输字节与产物总大小没有可比关系 ⇒ **百分比在那个模式下是假的**。契约同时保证
 * 差量时 `bytesTotal` 为 null，但消费端**以 `mode` 为准**（两个判据取并集，任一说不画就不画）。
 */
export type ProgressPull = {
  /** 第几个产物（一条构建可能有多个）。 */
  index: number
  /** full | delta（闭集合；表外值消费端原样标出，不硬塞进这两档）。 */
  mode: string
  bytesReceived: number
  /** 差量模式下为 null（见上）。 */
  bytesTotal: number | null
  throughputBytesPerSecond: number | null
  etaMs: number | null
  elapsedMs: number
}

/**
 * 最新一条构建日志（2026-10-09 新增的契约字段）。服务端只留**最新一条**（O(1)），
 * 不是历史；`line` 已经在客户端去过 ANSI 并截断到 160 字符，消费端不自己再截
 * （两处截会互相打脸）。**只在 observing 时非空**——终态之后那一行的时刻不再代表"正在发生"。
 */
export type ProgressLastLog = {
  line: string
  atMs: number
  seq: number
  /** client | runner。 */
  source: string
  /** stdout | stderr。 */
  stream: string
}

/** 最新日志尾部，最多三条；不携带单行兼容字段的 seq。 */
export type ProgressLogLine = {
  line: string
  atMs: number
  source: 'client' | 'runner'
  stream: 'stdout' | 'stderr'
}

/**
 * 终结信息。**只在终态（completed / failed）上有**，观察中为 null。
 *
 * `outcome` 在契约定的是**自由字符串**（zod `z.string()`，不是闭集合）⇒ 画「成功/失败」
 * **不能**靠它，要靠 `lifecycle` + `status`（见 hooks 里的 `terminalVerdict`）。
 * `finishedAtMs` 是这个工作流真正结束的时刻，band 的 10 秒倒计时从它起算。
 */
export type ProgressTerminal = {
  outcome: string
  exitCode: number | null
  finishedAtMs: number
}

/**
 * 一条记录（活跃的、刚结束保留期的、或读快照失败的）。
 *
 * 🔴 `lifecycle` 是**消费端唯一该用来筛「还在跑吗」的字段**，不要看 `status`：
 * 远端 `succeeded` 之后本地还在拉产物（设计文档 §3.2），而 API 对终结记录还会保留
 * 30 秒（`completed`/`failed`）、对「观察已停止」保留 10 分钟。只看 status 会画错。
 */
export type ProgressJob = {
  runId: string
  /** pending / 提交前为 null；promote 之后变正式值（runId 不变）。 */
  jobId: string | null
  /** 还没拿到 jobId 的提交阶段。 */
  pending: boolean
  /** 远端 12 值原样透传；表外状态也有，看 `unknownStatus`。可以是 null。 */
  status: string | null
  project: string | null
  /** 服务端给数组，mod 归一成一行命令；空数组归一成 null。 */
  command: string | null
  runner: string | null
  startedAtMs: number | null
  lastEventAtMs: number | null
  /** observing | completed | failed | stopped | unknown。 */
  lifecycle: string
  /** submit | sync | queue | build | artifact | terminal；**读快照失败时是 null**。 */
  stage: string | null
  steps: ProgressStep[]
  sync: ProgressSync | null
  syncFinal: ProgressSyncFinal | null
  queue: ProgressQueue | null
  /** 拉产物的实时采样；**只在产物段上有**（其余段为 null）。 */
  pull: ProgressPull | null
  /** 最新一条构建日志；服务端没有可报的行时为 null。 */
  lastLog: ProgressLastLog | null
  /** 最新在尾部；旧 daemon 缺失时由消费端回退 lastLog。 */
  lastLogs: ProgressLogLine[] | null
  /** 终结信息；**只在终态上有**（观察中为 null）。 */
  terminal: ProgressTerminal | null
  /** ok | missing | unreadable | unsupported | legacy。 */
  availability: string
  /** 服务端给的成因说明（io 错误文本 / 「本地观察已停止；不代表远端失败」/ 错误码）。 */
  reason: string | null
  /** 服务端判的「长时间没有新事件」。 */
  stale: boolean
  /** 服务端判的「状态串不在已知 12 值内」。 */
  unknownStatus: boolean
  /** 同一次响应里**没有**被显示出来的其它条数（mod 只画最新一条）。 */
  others: number
}

/**
 * band 的一帧：要么画一条记录，要么画一行明确故障。`null` = 什么都不画（band 空掉）。
 *
 * 故障也是一个 `Snap` 分支而不是「没有快照」，因为「没有构建」与「看不见有没有构建」
 * 是两件事，后者必须显式说出来（设计文档 §2 / §4：禁止静默跳过）。
 */
export type Snap =
  | {
      kind: 'job'
      asOfMs: number | null
      job: ProgressJob
      /**
       * **被这张卡挡住的**真故障记录的 `availability` 成因列表（画出来的那条不算）。
       *
       * 为什么要有它：`poll` 的 ①② 档（正在观察 / 刚结束）会盖住 ③ 档（真故障），
       * 而 ① 可能持续几小时 —— 那期间一条「跑 forge update」的可操作故障要是彻底不出现，
       * 就又是「看不见有没有构建」那类静默。`missing` 的残留不会进来（它不是故障）。
       */
      hiddenFaults: string[]
      /**
       * 本机 web 详情页的深链（`http://127.0.0.1:<port>/?t=<token>&job=<id>`），
       * 给信息行的 `Link` 用。拿不到 port/token，或这条还没有 jobId（提交阶段）时为 null
       * —— 那时画纯文本，**不编一个链接**。
       */
      href: string | null
      /** 兜底版式开关（`FORGE_BAND_NO_BORDER=1`）：不画框线，改内缩块。 */
      plainLayout: boolean
    }
  | { kind: 'problem'; title: string; detail: string | null; hint: string | null; plainLayout: boolean }

declare module 'claude-code' {
  interface PluginState {
    'forge': {
      snap: Snap | null
      /**
       * **本会话**的 forge 构建作用域：已确认由自己发起的身份，以及其中**未结束的订阅**。
       *
       * 为什么落状态而不是模块变量：热重载会丢模块变量，而一条排队的构建可能在钉住之后
       * 还要跑几十分钟 —— 丢一次就再也不认它了，表现是 band 中途空掉。
       *
       * 两个字段分工不同，**别混用**：
       * - `jobIds` 是**历史**（只增不减），用来筛「这条记录是不是本会话的」；
       * - `observing` 是**归属那份记录在上一拍的状态镜像**（每拍重算）。它**不再**是
       *   「本会话此刻还有没有在跑」的判据 —— 那个判据见下面的 `observations`。
       *   **历史归属 ≠ 当前活动**。
       */
      mine: { jobIds: string[]; observing: string[] }
      /**
       * **未决观察账本**（2026-10-15 新增）：本会话认领过、收到过合法 `observing`、且**至今
       * 没有收到任何可靠结束证据**的那些身份。它是**所有故障卡**的活动闸里那条"本会话还有
       * 没拿到结束证据的构建"的证据来源。
       *
       * 为什么必须与 `mine` 分家：`mine` 一读坏，活动证据就跟着没了 —— 而"读坏了"根本不是
       * "这条构建结束了"。旧实现把两者挤在一起，再补一份 30 拍 TTL 的内存副本，结果是**一条
       * 真在跑的构建会因为连续取数失败被判成没在跑**，热重载还会当场丢掉那份副本。
       * **取数失败的次数不是结束证据。**
       *
       * 撤销只有两条来源，且只在"有效且完整的一帧"上：可靠终态（`completed`/`failed`/
       * `stopped`），或**权威缺席**（这条不再出现在这一帧里）。其余一切（连不上 / 404 / 401 /
       * 坏 JSON / 契约版本不符 / 读不懂的条目 / `unknown` / `unreadable` / `unsupported` /
       * `mine` 读坏）都**不撤销**。
       *
       * 「未决」不等于"此刻正在跑"——它只表示**还没拿到结束证据**，所以由它单独撑起来的卡
       * 只能说"当前状态无法确认"。
       *
       * 键**不存在** = 未初始化（老版本只写过 `mine`）⇒ 允许**一次性**从 `mine.observing`
       * 播种；`{ pending: [] }` = 已初始化为空 ⇒ 绝不再播种（否则结束之后旧源会把活动复活）。
       */
      observations: { pending: string[] }
      /**
       * **有界、一次性**的启动票据，只为**热重载**恢复服务（`tool.call` 的 `finally` 会随模块
       * 一起丢）。`closedAtMs == null` = 开窗时读到时钟、但那条命令还没返回。
       *
       * 恢复出来的窗口**永远有上界**，且票据**读过即销**（`null`）：命令已返回 ⇒ 原先的
       * `closedAtMs + 30 秒`；结束事件回不来 ⇒ **从现在起的一个 `LAUNCH_GRACE_MS` 短恢复窗**。
       * 绝不留一个永久的活动资格，也不把"有上界"当成"还能活动很久"的证明。
       *
       * 它补的是**窄场景**：`forge run` 已开窗、还没钉到 job 就热重载了（那时 `mine.observing`
       * 还是空的）。已钉住的观察关系由 `mine.observing` 续命，与本票据无关。
       */
      launch: { openedAtMs: number; closedAtMs: number | null } | null
    }
  }
}
