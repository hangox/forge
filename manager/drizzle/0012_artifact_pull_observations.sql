-- 0012 产物拉取观测（docs/design/20 §4.1，2026-08-31）：两张 append-only 表。
--
-- 手写迁移，与 0005/0006/0007/0010 同一个理由（drizzle-kit generate 需要 TTY 交互）；结构
-- 一致性由 src/db/__tests__/schema-migration-parity.test.ts 逐列/逐索引/逐外键比对钉住。
--
-- 【编号 0012 与 when 排序】idx 8/9 已被 iOS 远程构建团队在生产库占用（0008_native_v2 /
-- 0009_native_artifact_manifest），10/11 是 forge 主仓（0010_reports_cleanup /
-- 0011_runner_phase，when=1788163200001 / 1788163200002）。本条 when=1788163200003，
-- 必须严格大于 0011——drizzle 只认 journal 的 when（folderMillis）单调性，when 更小会被
-- 静默跳过（表不建、不报错）。
--
-- 【为什么两张表、不把数组塞回 jobs】job 已终态，重复 pull 会不断改写核心行；多机器并发
-- pull 会形成读改写竞争；数组无法自然分页。独立 append-only 表让 job 生命周期保持冻结
-- （design/20 §4.3）。
--
-- 【外键策略】session.jobId → jobs.id、session.projectId → projects.id 是真引用（job 删除
-- 时观测随之一并清理，V1 不单独淘汰，见 §4.4）；item.pullId → sessions.pullId 同理。SQLite
-- 外键由 PRAGMA foreign_keys=ON 生效（见 db/client.ts），跟 jobs 现有 FK 同一套约束强度。
--
-- 【manager 派生字段】item 的 artifact_name / artifact_sha256 / original_bytes 由 manager 从
-- job 的 canonical artifactsResult 派生，客户端不重复自报（§4.1/§9.1「伪造元数据」反证）。
CREATE TABLE `artifact_pull_sessions` (
	`pull_id` text PRIMARY KEY NOT NULL,
	`client_invocation_id` text,
	`job_id` text NOT NULL,
	`project_id` text NOT NULL,
	`trigger` text NOT NULL,
	`status` text NOT NULL,
	`expected_count` integer,
	`attempted_count` integer NOT NULL,
	`succeeded_count` integer NOT NULL,
	`failed_count` integer NOT NULL,
	`unattempted_count` integer NOT NULL,
	`duration_ms` integer NOT NULL,
	`transport_setup_ms` integer,
	`failure_stage` text,
	`failure_code` text,
	`lost_observation_count` integer NOT NULL,
	`client_started_at` integer NOT NULL,
	`received_at` integer NOT NULL,
	`client_endpoint_id` text,
	`hostname` text,
	`client_version` text NOT NULL,
	FOREIGN KEY (`job_id`) REFERENCES `jobs`(`id`) ON UPDATE no action ON DELETE no action,
	FOREIGN KEY (`project_id`) REFERENCES `projects`(`id`) ON UPDATE no action ON DELETE no action
);
--> statement-breakpoint
CREATE INDEX `artifact_pull_sessions_job_received_idx` ON `artifact_pull_sessions` (`job_id`,`received_at`);--> statement-breakpoint
CREATE TABLE `artifact_pull_observations` (
	`id` text PRIMARY KEY NOT NULL,
	`pull_id` text NOT NULL,
	`artifact_index` integer NOT NULL,
	`artifact_name` text NOT NULL,
	`artifact_sha256` text NOT NULL,
	`original_bytes` integer NOT NULL,
	`ordinal` integer NOT NULL,
	`mode` text NOT NULL,
	`outcome` text NOT NULL,
	`transferred_bytes` integer NOT NULL,
	`duration_ms` integer NOT NULL,
	`fallback_reason` text,
	`failure_stage` text,
	`failure_code` text,
	`entries_changed` integer,
	`entries_total` integer,
	FOREIGN KEY (`pull_id`) REFERENCES `artifact_pull_sessions`(`pull_id`) ON UPDATE no action ON DELETE no action
);
--> statement-breakpoint
CREATE INDEX `artifact_pull_observations_pull_ordinal_idx` ON `artifact_pull_observations` (`pull_id`,`ordinal`);
