-- 0033 远程求助会话（2026-09-16）：新增 `debug_sessions` 表——docs/design/36 §7.6。
--
-- 【它是什么】求助方在自己的机器上跑 `forge debug connect`，manager 把这条会话登记一行。
-- 协助方（同事的 AI）拿着求助文本里的配对码，通过 manager 中继在求助方的机器上逐条执行
-- 诊断命令。这一行记录的是**会话的元数据**：谁发起的、什么标签、多长、什么时候绑定的、
-- 怎么结束的、来回多少条命令多少字节。
--
-- 【🔴 这张表里永远不该出现什么——比它存了什么更重要】
--   verifier 及其哈希、joinerToken、任何一帧的明文或密文，**一律不入库**。
--   理由不是"省空间"，是这个功能的全部承诺就是 **manager 看不到内容**：密钥派生在两端
--   完成（§5.2），manager 只转发字节并按 connId 路由（§7.3）。一旦有人把"收到的帧"
--   或者"verifier"插进这张表——哪怕只是"调试期临时加的"——那个承诺就没了，而且是
--   **没有任何东西会报错**的那种失去。列清单本身就是这道防线的说明：只有计数、时刻、
--   标识符，没有一列是内容。verifier 的哈希只活在进程内存里（§5.2 明写）。
--
-- 【内存是真相源，这张表只是投影】`lib/debug-session-registry.ts` 的 Map 才是会话的
-- 权威状态，落库是"尽力而为"（写失败只打一行日志，不回滚内存里已经建好的会话）。
-- 后果是这一列 `ended_at` 可能停在 NULL 而会话其实已经没了——进程重启就是这样，所以有
-- `markOrphanedSessions()` 在 manager 启动时把它们补记成 `manager_restart`（§7.6）。
-- ⇒ **查这张表时要记住它的语义是"manager 以为发生过什么"，不是审计日志。**
--
-- 【列宽不做 CHECK、end_reason 用 text】§六的结束原因将来可能再加一种；SQLite 改 CHECK
-- 要重建表，而这一列不值得为它重建一次。判据与 jobs 的同类列一致。
--
-- 【joiner_ip 恒为 NULL】**已核实的只有一件事**：`manager/src` 里没有读取 `X-Forwarded-For`
-- / `X-Real-IP` 的代码（grep 可复现，2026-09-16），以及仓库内那一跳反代
-- `manager/web-server/server.mjs` 原样透传请求头、不加也不删 XFF。
-- ⚠️ **未核实**的是链路更上游那一跳（生产入口是 Caddy，配置不在仓库里）**是否**加 XFF。
-- ⇒ 因此准确的说法是「**manager 当前不读 XFF** ⇒ 暂时只按会话限流」，
-- **不是**「拿不到真实客户端 IP ⇒ 只能这样」——后者是 §116 那种把窄限制夸大成路线级
-- 否决的说法：前者接上就能做，只是这次没做。IP 维度的限流因此按文档 §15 降级成
-- "只按会话"（见 registry 的 `joinSession` 注释）。保留列不删，是为了将来接上真实 IP 时
-- 不用改表——**但不代表它现在有值**，管理页展示它时必须能显示成"未知"。
-- ⚠️ 真接上时注意取**最后一个** XFF 条目（前面的可被客户端伪造）。
--
-- 【手写迁移的原因】跟 0005/0006/0007/0010/0012/0016/0020/0025/0026/0027/0031/0032 同一个
-- 理由：`drizzle-kit generate` 在本环境需要 TTY 交互，且 `meta/*_snapshot.json` 从 0004
-- 之后就没再跟上（存量问题，见 09-fast-follow §⑩），给了 TTY 也会拿 0004 的快照去 diff、
-- 产出错误的新迁移。结构正确性由 `src/db/__tests__/schema-migration-parity.test.ts` 兜底
-- （拿真实迁移链建库，与 `pushSQLiteSchema` 从 schema.ts 建的库做结构化比对）。
--
-- 【编号与 when】写这条前现查本树 `drizzle/meta/_journal.json`：33 条（idx 0..32），
-- 最大 when=1789489391104（0032_client_env_diagnostics）。本条 when 严格大于它——drizzle
-- 只认 journal 的 when 单调性（已执行的最大 when 严格小于才执行），相等或更小会被**静默
-- 跳过**（表不建、不报错，见 0020 文件头记的那次真实事故）。
--
-- 【纯新增表】SQLite 原生 `CREATE TABLE` 即可，不触碰任何既有表。
CREATE TABLE `debug_sessions` (
	`id` text PRIMARY KEY NOT NULL,
	`project_id` text NOT NULL,
	`created_by_token_id` text NOT NULL,
	`host_label` text NOT NULL,
	`client_version` text NOT NULL,
	`ttl_seconds` integer NOT NULL,
	`created_at` integer NOT NULL,
	`code_expires_at` integer NOT NULL,
	`bound_at` integer,
	`ended_at` integer,
	`end_reason` text,
	`joiner_ip` text,
	`exec_count` integer DEFAULT 0 NOT NULL,
	`bytes_host_to_joiner` integer DEFAULT 0 NOT NULL,
	`bytes_joiner_to_host` integer DEFAULT 0 NOT NULL,
	`failed_verifier_attempts` integer DEFAULT 0 NOT NULL,
	`foreign_join_attempts` integer DEFAULT 0 NOT NULL,
	FOREIGN KEY (`project_id`) REFERENCES `projects`(`id`) ON UPDATE no action ON DELETE no action,
	FOREIGN KEY (`created_by_token_id`) REFERENCES `tokens`(`id`) ON UPDATE no action ON DELETE no action
);
--> statement-breakpoint
CREATE INDEX `debug_sessions_project_idx` ON `debug_sessions` (`project_id`,`created_at`);
--> statement-breakpoint
CREATE INDEX `debug_sessions_ended_idx` ON `debug_sessions` (`ended_at`);
