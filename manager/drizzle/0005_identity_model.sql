-- 0005 身份模型改造（定稿 15）：三层分离。手写迁移——drizzle-kit generate 因「rename vs drop」
-- 的交互提示需要 TTY 而无法非交互生成；语义判断：device_id（设备身份）→ project_id（项目身份）
-- 是「drop + add」不是 rename（两个不同字段、FK 目标不同）。
--
-- 【决策 A：不做旧数据 backfill】用户已明确「目前系统没有人用、可以清库重部署、数据丢都没关系」，
-- 真机部署会清库重来，本迁移永远跑在空库上。因此三处「旧数据转换」（projects 回填 / jobs 的
-- device_id→project_id / network_endpoints 的 device 行转 machine）都是死代码——保留而不测会留下
-- 「看起来做了事、实际从没跑过、将来也不会跑」的假迁移（这个仓库已因此吃过几次亏），故一律删掉，
-- 只保留建表结构。旧数据不迁移、直接丢弃，与「清库重部署」的既定决策一致。

-- ① projects 表（空库，不回填旧 project）。
CREATE TABLE `projects` (
	`id` text PRIMARY KEY NOT NULL,
	`name` text NOT NULL,
	`state` text DEFAULT 'active' NOT NULL,
	`created_at` integer NOT NULL
);
--> statement-breakpoint
CREATE UNIQUE INDEX `projects_name_uq` ON `projects` (`name`);

--> statement-breakpoint
-- ② devices 删三个 iroh 投影列（Endpoint 属于 machine/runner，不再挂 device）。
ALTER TABLE `devices` DROP COLUMN `iroh_endpoint_id`;--> statement-breakpoint
ALTER TABLE `devices` DROP COLUMN `iroh_endpoint_bound_at`;--> statement-breakpoint
ALTER TABLE `devices` DROP COLUMN `iroh_endpoint_revoked_at`;

--> statement-breakpoint
-- ③ tokens 加 projectId（kind='project' 的归属）。
ALTER TABLE `tokens` ADD `project_id` text REFERENCES `projects`(`id`);--> statement-breakpoint
CREATE INDEX `tokens_project_idx` ON `tokens` (`project_id`);

--> statement-breakpoint
-- ④ jobs 重建：drop device_id/on_conflict，add project_id/client_endpoint_id/submitted_by_hostname/transport。
CREATE TABLE `jobs_new` (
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
	`image_tag` text NOT NULL,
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
	`execution_stats` text,
	FOREIGN KEY (`project_id`) REFERENCES `projects`(`id`) ON UPDATE no action ON DELETE no action,
	FOREIGN KEY (`runner_id`) REFERENCES `runners`(`id`) ON UPDATE no action ON DELETE no action
);
--> statement-breakpoint
DROP TABLE `jobs`;--> statement-breakpoint
ALTER TABLE `jobs_new` RENAME TO `jobs`;--> statement-breakpoint
CREATE INDEX `jobs_project_created_idx` ON `jobs` (`project_id`,`project`,`created_at`);--> statement-breakpoint
CREATE INDEX `jobs_runner_status_idx` ON `jobs` (`runner_id`,`status`);--> statement-breakpoint
CREATE INDEX `jobs_status_idx` ON `jobs` (`status`);--> statement-breakpoint
CREATE INDEX `jobs_created_idx` ON `jobs` (`created_at`);

--> statement-breakpoint
-- ⑤ workspaces 重建为三元键 (runnerId, projectId, workspaceTag)。定稿 §九：不做原地合并，旧行
--（无 workspace_tag）丢弃，旧目录交给 LRU 自然淘汰。
CREATE TABLE `workspaces_new` (
	`runner_id` text NOT NULL,
	`project_id` text NOT NULL,
	`project` text NOT NULL,
	`workspace_tag` text NOT NULL,
	`bytes` integer NOT NULL,
	`last_build_at` integer NOT NULL,
	`synced_commit` text,
	`sync_rules_hash` text,
	`manifest_version` integer,
	PRIMARY KEY(`runner_id`, `project_id`, `workspace_tag`),
	FOREIGN KEY (`runner_id`) REFERENCES `runners`(`id`) ON UPDATE no action ON DELETE no action,
	FOREIGN KEY (`project_id`) REFERENCES `projects`(`id`) ON UPDATE no action ON DELETE no action
);
--> statement-breakpoint
DROP TABLE `workspaces`;--> statement-breakpoint
ALTER TABLE `workspaces_new` RENAME TO `workspaces`;--> statement-breakpoint
CREATE INDEX `workspaces_project_idx` ON `workspaces` (`project_id`,`project`,`last_build_at`);--> statement-breakpoint
CREATE INDEX `workspaces_runner_lru_idx` ON `workspaces` (`runner_id`,`last_build_at`);

--> statement-breakpoint
-- ⑥ network_endpoints 重建为 machine/runner 新形态：entityKind/entityId → kind/runnerId/label。
-- device 行 → kind='machine'、label=原 hostname；runner 行 → kind='runner'、runnerId=原 entityId。
CREATE TABLE `network_endpoints_new` (
	`endpoint_id` text PRIMARY KEY NOT NULL,
	`kind` text NOT NULL,
	`runner_id` text,
	`label` text,
	`bound_at` integer NOT NULL,
	`revoked_at` integer,
	FOREIGN KEY (`runner_id`) REFERENCES `runners`(`id`) ON UPDATE no action ON DELETE no action
);
--> statement-breakpoint
DROP TABLE `network_endpoints`;--> statement-breakpoint
ALTER TABLE `network_endpoints_new` RENAME TO `network_endpoints`;--> statement-breakpoint
CREATE UNIQUE INDEX `network_endpoints_runner_uq` ON `network_endpoints` (`runner_id`) WHERE "network_endpoints"."kind" = 'runner';
