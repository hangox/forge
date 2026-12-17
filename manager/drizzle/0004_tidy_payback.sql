CREATE TABLE `network_challenges` (
	`id` text PRIMARY KEY NOT NULL,
	`entity_kind` text NOT NULL,
	`entity_id` text NOT NULL,
	`nonce` text NOT NULL,
	`expires_at` integer NOT NULL,
	`consumed_at` integer,
	`created_at` integer NOT NULL
);
--> statement-breakpoint
CREATE INDEX `network_challenges_entity_idx` ON `network_challenges` (`entity_kind`,`entity_id`,`expires_at`);--> statement-breakpoint
CREATE TABLE `network_endpoints` (
	`endpoint_id` text PRIMARY KEY NOT NULL,
	`entity_kind` text NOT NULL,
	`entity_id` text NOT NULL,
	`bound_at` integer NOT NULL,
	`revoked_at` integer
);
--> statement-breakpoint
CREATE UNIQUE INDEX `network_endpoints_entity_uq` ON `network_endpoints` (`entity_kind`,`entity_id`);--> statement-breakpoint
ALTER TABLE `devices` ADD `iroh_endpoint_id` text;--> statement-breakpoint
ALTER TABLE `devices` ADD `iroh_endpoint_bound_at` integer;--> statement-breakpoint
ALTER TABLE `devices` ADD `iroh_endpoint_revoked_at` integer;--> statement-breakpoint
ALTER TABLE `runners` ADD `iroh_endpoint_id` text;--> statement-breakpoint
ALTER TABLE `runners` ADD `iroh_endpoint_bound_at` integer;--> statement-breakpoint
ALTER TABLE `runners` ADD `iroh_endpoint_revoked_at` integer;--> statement-breakpoint
ALTER TABLE `runners` ADD `iroh_endpoint_addr` text;--> statement-breakpoint
ALTER TABLE `runners` ADD `iroh_endpoint_updated_at` integer;