-- 0039: 为热路径聚合与调度/告警查询补齐复合索引（不修改任何表结构或数据，幂等 IF NOT EXISTS）
CREATE INDEX IF NOT EXISTS `jobs_finished_status_idx` ON `jobs` (`status`, `finished_at`);--> statement-breakpoint
CREATE INDEX IF NOT EXISTS `jobs_runner_proj_tag_idx` ON `jobs` (`runner_id`, `project`, `workspace_tag`, `finished_at`);--> statement-breakpoint
CREATE INDEX IF NOT EXISTS `jobs_status_created_idx` ON `jobs` (`status`, `created_at`);
