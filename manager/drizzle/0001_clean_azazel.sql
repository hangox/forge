ALTER TABLE `runners` ADD `control_protocol_digest` text;--> statement-breakpoint
ALTER TABLE `runners` ADD `control_protocol_revision` integer;--> statement-breakpoint
ALTER TABLE `runners` ADD `control_protocol_min_peer_revision` integer;--> statement-breakpoint
ALTER TABLE `runners` ADD `protocol_observed_at` integer;--> statement-breakpoint
ALTER TABLE `runners` ADD `tunnel_wire_version` integer;