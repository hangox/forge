// manager/src/lib/constants.ts —— 没有专门归属文件、又被多处引用的协议常量。
// 每个常量的出处都在注释里标明；标"未有权威来源"的是 T9 实现时的显式简化，已在完成报告里说明。

/** JobSpec.limits.maxArtifactBytes 默认值（docs/manager/02-API设计.md 示例 + runner/03「回改说明」）。 */
export const MAX_ARTIFACT_BYTES = 1_073_741_824 // 1 GiB

/**
 * 心跳响应 activeReservations[].expiresAt 的续期窗口——**权威值，不是估算**：
 * docs/runner/02-API设计.md:175,199 两处明确写"默认 30 分钟"。
 *
 * 【教训记录，reviewer 指出的】T9 完成报告最初把这个数值标成"没有权威来源的简化"，
 * 原因是只查了 manager/03（那篇确实没给数字）。但 reservation 的持有方是 runner，
 * TTL 这个数字自然写在 runner 侧的文档里，不是 manager 侧——同一个机制的两侧常常分写
 * 在不同篇（design/manager/runner/client 按端分目录）。以后查"文档没写这个数值"之前，
 * 先问一句"这个东西是谁持有的"，答案多半在持有方那一篇，不能只查自己正在写的这一端。
 */
export const RESERVATION_TTL_MS = 30 * 60 * 1000

/**
 * 磁盘水位两档阈值（docs/manager/03「水位回收的决策侧」，MAJOR 6 修正后的语义）。
 *
 * 【`DISK_EMERGENCY_PCT` 跟 `crates/forge-runner/src/api/healthz.rs` 的同名常量取值相同，
 * 但这不是需要保持同步的协议约束——两边各自改动，不用通知对方】追过两端各自唯一的消费点：
 * 这里的 `DISK_EMERGENCY_PCT` 只喂给 `heartbeat.ts` 的 `diskDecision()`，最终唯一用途是
 * `routes/runners.ts` 里那一条 `DISK_CRITICAL_NO_TARGET` 诊断日志（`markRunnerUnschedulable`
 * ——用它把 runner 排除出调度候选——没有实现；`picker.ts` 的 `pickRunner` 用的是
 * `diskFreePct` 连续值排序当 tiebreaker，不查这个阈值）。runner 侧的同名常量只用于它自己
 * `/healthz` 响应的 `Degraded` 状态字段，manager 现在根本不轮询 runner 的 `/healthz`。
 * 两条链路吃的是同一个原始输入（`diskFreePct`），但中间没有任何协议字段把"我这边判定为
 * emergency"这个结果传给对方——没有数据流耦合，只是两处巧合取了同一个数字（大概率是因为
 * 同一个人/同一次讨论顺手抄了一遍），维持相同值只是为了运维盯着两边监控时观感一致，不是
 * 正确性要求。
 */
export const DISK_EMERGENCY_PCT = 10
export const DISK_RECLAIM_WANTED_PCT = 25

/** LRU 回收候选的最小闲置时长保护（同上）。 */
export const WORKSPACE_MIN_AGE_MS = 24 * 60 * 60 * 1000

/** jobSecretExpiresAt = finishedAt + 保留期（docs/manager/01「job_secret 的有效期」默认 7 天）。 */
export const ARTIFACT_RETENTION_MS = 7 * 24 * 60 * 60 * 1000

/**
 * 全局请求体大小上限（`hono/body-limit`，见 app.ts）。
 *
 * 【reviewer 的失败路径审计发现，非文档权威值】manager 原来对请求体大小完全没有限制——
 * `c.req.json()`/`zValidator` 会先把整个 body 读进内存再解析再校验，所有校验都发生在
 * "体已经被整个读进内存"之后。不需要恶意攻击，一次配置错误就够（比如某次构建的
 * `artifacts` glob 意外匹配到几十万个文件，塞进 `POST /v1/jobs/:id/result` 的 body 里）；
 * 而 OOM 不是能被 `app.onError` 接住的 JS 异常，是进程级硬失败——manager 是单实例、全局
 * 状态的唯一持有者，打崩的不是"一个 job"，是当时所有 runner/project 依赖的唯一服务。
 *
 * docs/manager 没有给出这个数字，5 MiB 是按 team-lead"几 MB 量级"给的量级选的，不是协议
 * 冻结值——T9 的 9 个主链路 endpoint 里最大的合法 body（`POST /v1/builds` 的 JobConfig、
 * `POST /v1/jobs/:id/result` 的 artifacts 数组）正常情况下远小于这个数量级，留了充足余量。
 */
export const MAX_REQUEST_BODY_BYTES = 5 * 1024 * 1024

/**
 * `GET /v1/builds?limit=` 的默认/上限值——`manager/schema/api.ts` 的 `listBuilds` 没有
 * `req` schema（`limit` 完全没有协议层约束），这两个数字是 T9 这批实现时定的，不是回填
 * 文档冻结值（reviewer 报给 team-lead 确认过，见对话记录，不是自己拍的）。
 *
 * 默认 20：跟 `docs/client/04-CLI与构建流程.md` 命令面表里 `forge jobs [-n 20]` 的默认值
 * 对齐——两处独立选了同一个数字大概率不是巧合，是本来就该一致。
 * 上限 100：防止 `?limit=` 传一个夸张的大数把整张表倒出来；超过上限直接截断，不报错
 * （这是个宽松读端点，见 handler 里对非法 `limit` 的处理注释）。
 */
export const LIST_BUILDS_DEFAULT_LIMIT = 20
export const LIST_BUILDS_MAX_LIMIT = 100

// ─────────────────────────────────────────────
// #39（/api/* 管理页）新增常量
// ─────────────────────────────────────────────

// runner online 判定阈值：不在这里重新定义——`core/model/reducer.ts` 的 `HEARTBEAT_OFFLINE_MS`
// 已经是这个数字的权威源（状态机 `Model.Runner.online` 就是拿它推导的，见 db/model-bridge.ts
// `rowToRunner`），/api/runners 的 online 字段直接 `import { HEARTBEAT_OFFLINE_MS } from
// '../core/model/reducer.ts'` 复用，不再开第二个同值常量——两个常量同值但分别维护是本仓库
// 明确踩过的坑（constants.ts 里 DISK_EMERGENCY_PCT 那条注释记录的教训同一类）。

/**
 * `GET /api/jobs?page=&pageSize=` 的默认/上限——docs/manager/02:506 只给了参数名没给数字，
 * 跟 `LIST_BUILDS_DEFAULT_LIMIT` 同一个"实现时定、非文档冻结值"的性质（05 篇线框写"分页 20/页"，
 * 这里直接对齐那个数字）。
 */
export const LIST_JOBS_DEFAULT_PAGE_SIZE = 20
export const LIST_JOBS_MAX_PAGE_SIZE = 100

/**
 * 管理页 session cookie 的有效期——文档没有给出具体数值（02 篇只定了 HttpOnly+SameSite=Lax，
 * 没提 Max-Age/过期策略）。选 30 天：这是一个内部管理面，使用者是开发者本人/被邀请的同事，
 * 不是面向公网的账号系统，不需要短会话——但仍需要一个上限，防止一个签发出去的 cookie
 * 永久有效。会话是无状态签名 cookie（见 lib/session.ts），revoke token 之后签名仍然有效但
 * middleware 每次请求都会回查 tokens 表，吊销立即生效，这个 TTL 只是"cookie 本身多久算旧"，
 * 不是安全的最后一道防线。
 */
export const SESSION_TTL_MS = 30 * 24 * 60 * 60 * 1000

/**
 * `GET /api/jobs/:id/events` 的轮询间隔——文档没有规定 manager 内部怎么发现"job 变了"，
 * 只规定了对外的 SSE 事件表（02 篇「SSE 事件总表」）。没有采用 in-process 事件总线／改造
 * `persistTransition` 挂 hook（那会牵动所有 /v1 写路径共用的核心落库函数，风险与收益不成
 * 比例）——改成"SSE handler 自己按固定间隔重新查一次 job 行，跟上次发送的快照 diff"，
 * 纯读操作、零耦合，代价是最多 POLL_MS 的推送延迟，在这个"不为吞吐优化"的系统里可接受。
 */
export const JOB_EVENTS_POLL_MS = 1000

/** SSE keepalive 注释帧间隔——docs/manager/02「心跳：15s 一条 SSE comment」权威值。 */
export const SSE_KEEPALIVE_MS = 15_000

// ─────────────────────────────────────────────
// 客户端日志上传（POST /v1/reports）新增常量
// ─────────────────────────────────────────────

/**
 * 单份 report 上限 200 MB / 报告目录总容量上限 200 GB / 保留期 7 天——**这三个数字是用户
 * 直接拍板的**（2026-08-27 客户端日志上传需求），不是实现时估的，不要顺手改。
 *
 * 【为什么不从环境变量读】跟 capability TTL 那批可调参数不同：这三个值是"这套系统愿意为
 * 排障付出多少磁盘"的产品决策，不是每台部署机器各自不同的环境事实（真正因机器而异的是
 * **存哪个盘**，那个才是环境变量 `FORGE_REPORTS_DIR`）。留一个环境变量覆盖口，等于给
 * "某台机器上悄悄把保留期改成 1 天、然后没人知道为什么日志查不到"留了门。`Config` 上仍有
 * 同名可选字段，但只给测试注入用（生产的 loadConfig 不读环境变量填它们），见 lib/config.ts。
 */
export const REPORT_MAX_BYTES = 200 * 1024 * 1024
export const REPORT_TOTAL_CAP_BYTES = 200 * 1024 * 1024 * 1024
export const REPORT_RETENTION_MS = 7 * 24 * 60 * 60 * 1000

/** 后台清理过期 report 的轮询间隔（index.ts 的 setInterval）——保留期是 7 天，一小时一次
 * 的精度绰绰有余；上传路径上也会顺手清一次，所以这个定时器只是"长期没人上传时也别让过期
 * 文件一直占着盘"的兜底。 */
export const REPORT_SWEEP_INTERVAL_MS = 60 * 60 * 1000

// ─────────────────────────────────────────────
// CLI 分发（docs/design/24 §5.5）新增常量
// ─────────────────────────────────────────────

/**
 * 单个 CLI release asset（一份 `.gz`）的字节上限。
 *
 * 【这个数的口径】"最大的那个平台二进制"留合理余量，**跟全局 5 MiB body-limit 无关**——
 * 24 §5.5 明写"豁免不等于无限"：PUT 这条路绕过了全局闸，所以这一层必须是它自己的、
 * 边写边计数的上限（同 lib/report-store.ts 的 writeReportStream 手法），而不是"绕过了就没限制"。
 *
 * 【为什么是 64 MiB】当前 `forge` 二进制 gzip 后实测在个位数 MiB 量级，64 MiB 已经留出一个
 * 数量级以上的余量；它是一个**防御性上限**（挡住误传/超大 body 打爆磁盘），不是产品规格。
 * ⚠️ 生产值不读环境变量，理由与 REPORT_MAX_BYTES 完全相同（是产品决策不是环境事实，
 * 见上面那段注释）；`Config.clientReleaseMaxBytes` 只给测试注入口。
 */
export const CLIENT_RELEASE_MAX_BYTES = 64 * 1024 * 1024

/** gzip 的两字节 magic（1f 8b）。PUT 与种子导入都校验它，两侧同一份判据，不各写一遍字面量。 */
export const GZIP_MAGIC = [0x1f, 0x8b] as const

/**
 * 进程内并发下载数上限（24 §5.4）。公开、不鉴权、十几到几十 MiB、可能长时间占连接——
 * 这是这次新引入的攻击面，超出即 429 + Retry-After。
 *
 * 【为什么是个位数而不是"越大越安全"】manager 是单实例、全局状态唯一持有者（同
 * MAX_REQUEST_BODY_BYTES 那段注释的顾虑）：这里的保护对象不是下载吞吐，是"下载把
 * 进程的资源吃光导致调度面一起挂"。8 路 × 几十 MiB 已经足够一个内部团队的并发量，
 * 再大只是把风险挪到别处。
 */
export const CLIENT_DOWNLOAD_MAX_CONCURRENT = 8
