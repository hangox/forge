ALTER TABLE `runners` ADD `maintenance_until` integer;
--> statement-breakpoint
ALTER TABLE `runners` ADD `maintenance_reason` text;
--> statement-breakpoint
ALTER TABLE `runners` ADD `maintenance_start_epoch` integer;
--> statement-breakpoint
ALTER TABLE `runners` ADD `graceful_shutdown_until` integer;
--> statement-breakpoint
ALTER TABLE `runners` ADD `graceful_shutdown_epoch` integer;
