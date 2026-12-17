-- 0026 jobs.image_tag 改为可空（docs/design/26 backlog①，2026-09-07）：host executor 的
-- job 可能完全没有镜像（`config.image.source === 'none'`）——host executor 从不读
-- `spec.image`，强制要求一个不用容器的工程也声明一个永远用不到的镜像违反准则5。
-- 用 NULL 而不是空字符串：空字符串是哨兵值，跟"传参出错/数据写坏"在存储里完全同形，
-- NULL 才是这个仓库一贯的"明确没有"表达（跟 `jobs.runner_id` 同一个模式）。
--
-- 手写迁移，与 0005/0006/0007/0010/0012 同一个理由（drizzle-kit generate 需要 TTY 交互，
-- 且这个仓库的 drizzle/meta/*_snapshot.json 从 0004 之后就没再跟上——那是存量问题，
-- 不在这条迁移的范围内去修）。
--
-- 【when 取值】必须严格大于当前最大值 1788707547053（0025_job_tags_backfill，2026-09-07
-- 用 `git show origin/main:manager/drizzle/meta/_journal.json` 核对过 origin/main 与本地
-- 一致，都是 25 条、同一个最大值——按 forge-deploy skill「部署 manager 之前检查迁移 when」
-- 的判据）。本条 when=1788721727939。
--
-- 【🔴 这条迁移踩出的一个真实坑，值得记录】SQLite 的表重建（改列约束的唯一手段）标准做法
-- 要求在事务**之外**先 `PRAGMA foreign_keys=OFF`——但 drizzle 的 migrate() 会把本次全部
-- 待执行迁移文件包在**同一个事务**里（`sqlite-core/dialect.js::migrate()`：一次 BEGIN，
-- 跑完所有 migration.sql，一次 COMMIT）。`PRAGMA foreign_keys`（以及尝试用
-- `PRAGMA defer_foreign_keys` 绕过）在事务**内部**设置都是 no-op / 不能挽救已发生的
-- 违例计数——实测：`jobs` 有 `job_reports.job_id`/`artifact_pull_sessions.job_id` 两个
-- FK 指向它，在事务内 `DROP TABLE jobs` 会立即报 `FOREIGN KEY constraint failed`；换成
-- `defer_foreign_keys=ON` 能让中间每一步都先跑过去，但 `PRAGMA foreign_key_check` 显示
-- 0 违例的情况下，最终 COMMIT 仍然失败——SQLite 的 deferred FK 计数器在 DROP 那一刻已经
-- 计入一次"违例事件"，之后就算重建出同名同构的表也不会被撤销。
-- ⇒ 唯一有效的办法：本文件第一条语句就是 `COMMIT`，主动结束 drizzle 那个外层事务，
-- 在**事务外**把 `foreign_keys` 关掉、重新 `BEGIN` 一个只属于这条迁移自己的事务做表重建，
-- 重建完 `COMMIT` 再在事务外把 `foreign_keys` 打回 `ON`，最后 `BEGIN` 一个新事务交还给
-- drizzle（它接下来还要在这个事务里写 `__drizzle_migrations` 记账行、并在处理完全部
-- 迁移后再 COMMIT 一次）。**这两处 PRAGMA 切换必须都在事务外**——第一次实现时漏了把
-- 恢复 `ON` 那条也挪到 COMMIT 之后，导致迁移看似成功，实际上把这条长期存活的连接的外键
-- 强制检查永久性静默关掉了（直到进程重启）——已用 `PRAGMA foreign_keys` 回读 +
-- 故意插入一条违反 FK 的行验证过修复前后两种状态的区别。
--
-- 【🔴 第二个坑：drizzle 按"分隔标记"切分语句，每一块只能有一条语句——这条注释故意不把
-- 那个标记的字面量写出来，写出来会被下面 readMigrationFiles() 的朴素字符串切分当真，
-- 在这段说明文字这里就切出一刀，跟本文件末尾几处真正想要的切分点对不上】
-- `readMigrationFiles()` 只按这个字面量字符串切分（不是按分号），每一块都单独喂给
-- `better-sqlite3` 的 `db.prepare(chunk).run()`——**`.prepare()` 一次只接受一条语句**
-- （不同于 `.exec()`），把 `COMMIT; PRAGMA foreign_keys=OFF; BEGIN;` 写成不带分隔标记
-- 的一整块会直接报错（"contains more than one statement"）；反过来，**在正文任何一处
-- 字面提到这个标记本身，也会被当成一个真实的切分点**——第一版就是这么栽的：文档段落里
-- 写了一遍这个标记的完整字面量用来解释这条坑，`readMigrationFiles()` 从那里切了一刀，
-- 导致真正第一条 `COMMIT` 语句所在的块变成"只有注释、没有语句"，报错
-- `The supplied SQL string contains no statements`。下面每一条 COMMIT/PRAGMA/BEGIN
-- 都必须单独成块，且**全文本只在真正想要切分的位置**出现这个标记的字面量。
COMMIT;
--> statement-breakpoint
PRAGMA foreign_keys=OFF;
--> statement-breakpoint
BEGIN;
--> statement-breakpoint
CREATE TABLE `__new_jobs` (
	`id` text PRIMARY KEY NOT NULL,
	`project_id` text NOT NULL,
	`project` text NOT NULL,
	`workspace_tag` text,
	`client_endpoint_id` text,
	`submitted_by_hostname` text,
	`transport` text,
	`runner_id` text,
	`command` text NOT NULL,
	`artifacts` text NOT NULL,
	`image_tag` text,
	`config` text NOT NULL,
	`sync_rules_hash` text NOT NULL,
	`status` text NOT NULL,
	`job_secret` text NOT NULL,
	`job_secret_expires_at` integer,
	`lease_expires_at` integer,
	`reservation_id` text,
	`reserved_version` integer,
	`runner_epoch` integer,
	`execution_id` text,
	`uncertain_since` integer,
	`cancel_requested_at` integer,
	`cancel_ack_at` integer,
	`cancel_fenced` integer DEFAULT false NOT NULL,
	`created_at` integer NOT NULL,
	`promoted_at` integer,
	`ready_at` integer,
	`assigned_at` integer,
	`started_at` integer,
	`finished_at` integer,
	`artifacts_result` text,
	`error` text,
	`error_code` text,
	`allocation_stats` text,
	`sync_stats` text,
	`execution_stats` text, `phase` text, `submitted_by_endpoint_id` text, `canceled_by_kind` text, `canceled_by` text,
	FOREIGN KEY (`project_id`) REFERENCES `projects`(`id`) ON UPDATE no action ON DELETE no action,
	FOREIGN KEY (`runner_id`) REFERENCES `runners`(`id`) ON UPDATE no action ON DELETE no action
);
--> statement-breakpoint
INSERT INTO `__new_jobs` SELECT `id`, `project_id`, `project`, `workspace_tag`, `client_endpoint_id`, `submitted_by_hostname`, `transport`, `runner_id`, `command`, `artifacts`, `image_tag`, `config`, `sync_rules_hash`, `status`, `job_secret`, `job_secret_expires_at`, `lease_expires_at`, `reservation_id`, `reserved_version`, `runner_epoch`, `execution_id`, `uncertain_since`, `cancel_requested_at`, `cancel_ack_at`, `cancel_fenced`, `created_at`, `promoted_at`, `ready_at`, `assigned_at`, `started_at`, `finished_at`, `artifacts_result`, `error`, `error_code`, `allocation_stats`, `sync_stats`, `execution_stats`, `phase`, `submitted_by_endpoint_id`, `canceled_by_kind`, `canceled_by` FROM `jobs`;
--> statement-breakpoint
DROP TABLE `jobs`;
--> statement-breakpoint
ALTER TABLE `__new_jobs` RENAME TO `jobs`;
--> statement-breakpoint
CREATE INDEX `jobs_project_created_idx` ON `jobs` (`project_id`,`project`,`created_at`);
--> statement-breakpoint
CREATE INDEX `jobs_runner_status_idx` ON `jobs` (`runner_id`,`status`);
--> statement-breakpoint
CREATE INDEX `jobs_status_idx` ON `jobs` (`status`);
--> statement-breakpoint
CREATE INDEX `jobs_created_idx` ON `jobs` (`created_at`);
--> statement-breakpoint
COMMIT;
--> statement-breakpoint
PRAGMA foreign_keys=ON;
--> statement-breakpoint
BEGIN;
