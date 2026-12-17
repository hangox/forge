-- 0038 个人告警自助订阅表与一次性验证令牌表（docs/design/46）
CREATE TABLE `alert_subscriptions` (
	`id` text PRIMARY KEY NOT NULL,
	`email` text NOT NULL,
	`enabled` integer DEFAULT true NOT NULL,
	`events` text DEFAULT '[]' NOT NULL,
	`runner_tags_filter` text DEFAULT '[]' NOT NULL,
	`cooldown_seconds` integer DEFAULT 300 NOT NULL,
	`created_at` integer NOT NULL,
	`updated_at` integer NOT NULL
);
--> statement-breakpoint
CREATE UNIQUE INDEX `alert_subscriptions_email_uq` ON `alert_subscriptions` (`email`);
--> statement-breakpoint
CREATE TABLE `subscription_tokens` (
	`token_hash` text PRIMARY KEY NOT NULL,
	`email` text NOT NULL,
	`expires_at` integer NOT NULL,
	`created_at` integer NOT NULL
);
--> statement-breakpoint
CREATE INDEX `subscription_tokens_email_idx` ON `subscription_tokens` (`email`);
--> statement-breakpoint
CREATE INDEX `subscription_tokens_expires_idx` ON `subscription_tokens` (`expires_at`);
