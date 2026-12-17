-- 0036 Runner 告警与 Webhook 通知（docs/design/46）：
--   1. webhook_targets：Webhook 通知目标配置（支持 generic / popo / feishu / dingtalk / slack）。
--   2. runner_alert_states：Runner 告警状态化去重、防抖与冷却聚合表。
--   3. webhook_deliveries：投递历史与审计快照（target_id 故意不加 FK，删目标后保留历史）。
--   4. settings 种子行：alertOfflineThresholdSeconds / alertTunnelThresholdSeconds /
--      alertDiskRecoveryPct / managerPublicUrl（缺行启动报错，PATCH 后热投影同步更新）。

CREATE TABLE `runner_alert_states` (
	`runner_id` text NOT NULL,
	`alert_key` text NOT NULL,
	`status` text DEFAULT 'ok' NOT NULL,
	`pending_since` integer,
	`fired_at` integer,
	`resolved_at` integer,
	`cooldown_until` integer,
	`suppressed_count` integer DEFAULT 0 NOT NULL,
	`fingerprint` text,
	`last_payload_json` text,
	`updated_at` integer NOT NULL,
	PRIMARY KEY(`runner_id`, `alert_key`),
	FOREIGN KEY (`runner_id`) REFERENCES `runners`(`id`) ON UPDATE no action ON DELETE no action
);
--> statement-breakpoint
CREATE INDEX `runner_alert_states_status_idx` ON `runner_alert_states` (`status`);
--> statement-breakpoint
CREATE TABLE `webhook_deliveries` (
	`id` text PRIMARY KEY NOT NULL,
	`target_id` text NOT NULL,
	`target_name_snapshot` text NOT NULL,
	`target_format_snapshot` text NOT NULL,
	`event_type` text NOT NULL,
	`runner_id` text,
	`runner_name_snapshot` text,
	`status` text NOT NULL,
	`attempt_count` integer DEFAULT 0 NOT NULL,
	`http_status` integer,
	`duration_ms` integer,
	`error_message` text,
	`response_snippet` text,
	`payload_json` text NOT NULL,
	`created_at` integer NOT NULL,
	`completed_at` integer
);
--> statement-breakpoint
CREATE INDEX `webhook_deliveries_created_idx` ON `webhook_deliveries` (`created_at`);
--> statement-breakpoint
CREATE INDEX `webhook_deliveries_target_created_idx` ON `webhook_deliveries` (`target_id`,`created_at`);
--> statement-breakpoint
CREATE INDEX `webhook_deliveries_status_idx` ON `webhook_deliveries` (`status`,`created_at`);
--> statement-breakpoint
CREATE TABLE `webhook_targets` (
	`id` text PRIMARY KEY NOT NULL,
	`name` text NOT NULL,
	`format` text NOT NULL,
	`url` text NOT NULL,
	`secret` text,
	`enabled` integer DEFAULT true NOT NULL,
	`events` text DEFAULT '[]' NOT NULL,
	`runner_tags_filter` text DEFAULT '[]' NOT NULL,
	`cooldown_seconds` integer DEFAULT 300 NOT NULL,
	`created_at` integer NOT NULL,
	`updated_at` integer NOT NULL
);
--> statement-breakpoint
INSERT INTO `settings` (`key`, `value`, `updated_at`) VALUES ('alertOfflineThresholdSeconds', '60', 1796633640000);
--> statement-breakpoint
INSERT INTO `settings` (`key`, `value`, `updated_at`) VALUES ('alertTunnelThresholdSeconds', '60', 1796633640000);
--> statement-breakpoint
INSERT INTO `settings` (`key`, `value`, `updated_at`) VALUES ('alertDiskRecoveryPct', '15', 1796633640000);
--> statement-breakpoint
INSERT INTO `settings` (`key`, `value`, `updated_at`) VALUES ('managerPublicUrl', '', 1796633640000);
