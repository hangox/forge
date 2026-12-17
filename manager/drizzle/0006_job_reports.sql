-- 0006 客户端日志上传（2026-08-27）：job_reports 表。
--
-- 手写迁移，与 0005 同一个理由（drizzle-kit generate 需要 TTY 交互，见
-- docs/testing/09-fast-follow-待办.md §⑩）；结构一致性由
-- src/db/__tests__/schema-migration-parity.test.ts 逐列/逐索引比对钉住。
--
-- 纯新增表，不动任何已有表：没有回填、没有数据迁移（forge 未上线，改 schema 一律清库重
-- 部署，见 docs/design 的既定决策）。报告包体本身不进这张表，落在 FORGE_REPORTS_DIR 指向
-- 的目录里，这里只存相对路径指针。
CREATE TABLE `job_reports` (
	`id` text PRIMARY KEY NOT NULL,
	`project_id` text NOT NULL,
	`job_id` text,
	`client_endpoint_id` text,
	`hostname` text,
	`size_bytes` integer NOT NULL,
	`storage_path` text NOT NULL,
	`created_at` integer NOT NULL,
	`expires_at` integer NOT NULL,
	FOREIGN KEY (`project_id`) REFERENCES `projects`(`id`) ON UPDATE no action ON DELETE no action,
	FOREIGN KEY (`job_id`) REFERENCES `jobs`(`id`) ON UPDATE no action ON DELETE no action
);
--> statement-breakpoint
CREATE INDEX `job_reports_job_idx` ON `job_reports` (`job_id`,`created_at`);--> statement-breakpoint
CREATE INDEX `job_reports_project_idx` ON `job_reports` (`project_id`,`created_at`);--> statement-breakpoint
CREATE INDEX `job_reports_expires_idx` ON `job_reports` (`expires_at`);
