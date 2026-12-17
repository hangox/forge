-- 0037 POPO 应用机器人（popo_app）通知通道支持：新增 app_key、receiver 与 card_template_id 列
ALTER TABLE `webhook_targets` ADD `app_key` text;
--> statement-breakpoint
ALTER TABLE `webhook_targets` ADD `receiver` text;
--> statement-breakpoint
ALTER TABLE `webhook_targets` ADD `card_template_id` text;
