-- 0010 Reports 同步清理（docs/design/19 §五/§六，阶段 1，2026-08-30）：三张快照/审计表。
--
-- 手写迁移，与 0005/0006/0007 同一个理由（drizzle-kit generate 需要 TTY 交互）；结构一致性
-- 由 src/db/__tests__/schema-migration-parity.test.ts 逐列/逐索引/逐外键比对钉住。
--
-- 【编号 0010 而不是 0008】idx 8/9 已被 iOS 远程构建团队在生产库占用（0008_native_v2 /
-- 0009_native_artifact_manifest）。三张表放进**同一条** migration：drizzle 只认 journal 里
-- `when` 时间戳（folderMillis），逐条查重没有、只有"最后一条的时间戳"这一个判据——拆成多条
-- 一旦顺序错一次，中间那条永远补不回来。本条的 `when` = 1788163200001，必须严格大于 idx 8/9
-- 两条的 `when`——特别是 idx 9 的 `when=1788163200000` 比 idx 8 更大，若本条 when 落在两者
-- 之间，合并后按 idx 序（8→9→10）遍历时，跑到本条时 `lastDbMigration` 已被 0009 顶到
-- 1788163200000，本条的更小值会被静默跳过（表不建、不报错）。所以取 1788163200000+1。
--
-- 纯新增表，不动任何已有表：没有回填、没有数据迁移（forge 未上线，改 schema 一律清库重
-- 部署）。这三张表刻意**零外键**——targets.report_id 是快照不是活引用（清理时 job_reports
-- 行会被删，审计行必须存活），见 schema.ts 对应注释。
CREATE TABLE `report_cleanup_previews` (
	`id` text PRIMARY KEY NOT NULL,
	`confirmation_phrase` text NOT NULL,
	`target_count` integer NOT NULL,
	`estimated_bytes` integer NOT NULL,
	`created_at` integer NOT NULL,
	`expires_at` integer NOT NULL,
	`consumed_at` integer
);
--> statement-breakpoint
CREATE INDEX `report_cleanup_previews_expires_idx` ON `report_cleanup_previews` (`expires_at`);--> statement-breakpoint
CREATE TABLE `report_cleanup_runs` (
	`id` text PRIMARY KEY NOT NULL,
	`preview_id` text NOT NULL,
	`requested_by` text NOT NULL,
	`confirmed_at` integer NOT NULL,
	`result` text NOT NULL,
	`target_count` integer NOT NULL,
	`succeeded_count` integer NOT NULL,
	`already_absent_count` integer NOT NULL,
	`failed_count` integer NOT NULL,
	`freed_bytes` integer NOT NULL,
	`error_summary` text
);
--> statement-breakpoint
CREATE INDEX `report_cleanup_runs_confirmed_idx` ON `report_cleanup_runs` (`confirmed_at`);--> statement-breakpoint
CREATE TABLE `report_cleanup_targets` (
	`id` text PRIMARY KEY NOT NULL,
	`preview_id` text NOT NULL,
	`run_id` text,
	`report_id` text NOT NULL,
	`storage_path_snapshot` text NOT NULL,
	`expected_bytes` integer NOT NULL,
	`result` text,
	`actual_freed_bytes` integer,
	`last_error` text
);
--> statement-breakpoint
CREATE INDEX `report_cleanup_targets_preview_idx` ON `report_cleanup_targets` (`preview_id`);--> statement-breakpoint
CREATE INDEX `report_cleanup_targets_run_idx` ON `report_cleanup_targets` (`run_id`);
