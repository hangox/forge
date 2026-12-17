CREATE TABLE `devices` (
	`id` text PRIMARY KEY NOT NULL,
	`hostname` text NOT NULL,
	`os` text NOT NULL,
	`owner` text,
	`state` text DEFAULT 'active' NOT NULL,
	`created_at` integer NOT NULL,
	`last_seen_at` integer
);
--> statement-breakpoint
CREATE TABLE `jobs` (
	`id` text PRIMARY KEY NOT NULL,
	`device_id` text NOT NULL,
	`project` text NOT NULL,
	`runner_id` text,
	`command` text NOT NULL,
	`artifacts` text NOT NULL,
	`image_tag` text NOT NULL,
	`config` text NOT NULL,
	`sync_rules_hash` text NOT NULL,
	`status` text NOT NULL,
	`on_conflict` text DEFAULT 'queue' NOT NULL,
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
	FOREIGN KEY (`device_id`) REFERENCES `devices`(`id`) ON UPDATE no action ON DELETE no action,
	FOREIGN KEY (`runner_id`) REFERENCES `runners`(`id`) ON UPDATE no action ON DELETE no action
);
--> statement-breakpoint
CREATE INDEX `jobs_device_project_idx` ON `jobs` (`device_id`,`project`,`created_at`);--> statement-breakpoint
CREATE INDEX `jobs_runner_status_idx` ON `jobs` (`runner_id`,`status`);--> statement-breakpoint
CREATE INDEX `jobs_status_idx` ON `jobs` (`status`);--> statement-breakpoint
CREATE INDEX `jobs_created_idx` ON `jobs` (`created_at`);--> statement-breakpoint
CREATE TABLE `runners` (
	`id` text PRIMARY KEY NOT NULL,
	`name` text NOT NULL,
	`hostname` text NOT NULL,
	`http_url` text NOT NULL,
	`labels` text DEFAULT '[]' NOT NULL,
	`max_concurrent` integer DEFAULT 1 NOT NULL,
	`workspace_root` text NOT NULL,
	`disk_free_pct` real,
	`disk_total_bytes` integer,
	`state` text DEFAULT 'active' NOT NULL,
	`epoch` integer DEFAULT 0 NOT NULL,
	`last_heartbeat_at` integer,
	`created_at` integer NOT NULL
);
--> statement-breakpoint
CREATE UNIQUE INDEX `runners_name_uq` ON `runners` (`name`);--> statement-breakpoint
CREATE TABLE `tokens` (
	`id` text PRIMARY KEY NOT NULL,
	`kind` text NOT NULL,
	`role` text DEFAULT 'admin' NOT NULL,
	`hash` text NOT NULL,
	`device_id` text,
	`runner_id` text,
	`name` text,
	`created_at` integer NOT NULL,
	`last_used_at` integer,
	`revoked_at` integer,
	FOREIGN KEY (`device_id`) REFERENCES `devices`(`id`) ON UPDATE no action ON DELETE no action,
	FOREIGN KEY (`runner_id`) REFERENCES `runners`(`id`) ON UPDATE no action ON DELETE no action
);
--> statement-breakpoint
CREATE UNIQUE INDEX `tokens_hash_uq` ON `tokens` (`hash`);--> statement-breakpoint
CREATE INDEX `tokens_device_idx` ON `tokens` (`device_id`);--> statement-breakpoint
CREATE TABLE `workspaces` (
	`runner_id` text NOT NULL,
	`device_id` text NOT NULL,
	`project` text NOT NULL,
	`bytes` integer NOT NULL,
	`last_build_at` integer NOT NULL,
	`synced_commit` text,
	`sync_rules_hash` text,
	`manifest_version` integer,
	PRIMARY KEY(`runner_id`, `device_id`, `project`),
	FOREIGN KEY (`runner_id`) REFERENCES `runners`(`id`) ON UPDATE no action ON DELETE no action,
	FOREIGN KEY (`device_id`) REFERENCES `devices`(`id`) ON UPDATE no action ON DELETE no action
);
--> statement-breakpoint
CREATE INDEX `workspaces_device_project_idx` ON `workspaces` (`device_id`,`project`,`last_build_at`);--> statement-breakpoint
CREATE INDEX `workspaces_runner_lru_idx` ON `workspaces` (`runner_id`,`last_build_at`);