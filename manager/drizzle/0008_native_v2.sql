-- 0008 Native v2（2026-08-30）：macOS/Xcode native 协议、project/action 授权和 epoch 绑定 facts。
--
-- 纯 DDL：native_jobs 独立于 jobs，避免给生产 Docker v1 JobSpec/状态机塞 optional native 字段。
-- 旧 project 默认没有 native 权限（空 target 集合 + false），旧 runner 默认 docker，确保升级后不会
-- 因新表/字段让旧路径改变调度语义。没有数据回填：本分支尚未发布，接入 native project/runner 由部署
-- 流程显式登记；把“没有 policy 的旧 project”默认为可签名是权限扩大，不可接受。
ALTER TABLE `projects` ADD `allowed_executor_kinds` text DEFAULT '[]' NOT NULL;
--> statement-breakpoint
ALTER TABLE `projects` ADD `allowed_native_targets` text DEFAULT '[]' NOT NULL;
--> statement-breakpoint
ALTER TABLE `projects` ADD `allow_unsigned_native` integer DEFAULT false NOT NULL;
--> statement-breakpoint
ALTER TABLE `projects` ADD `allow_signing` integer DEFAULT false NOT NULL;
--> statement-breakpoint
ALTER TABLE `runners` ADD `executor_kind` text DEFAULT 'docker' NOT NULL;
--> statement-breakpoint
ALTER TABLE `runners` ADD `native_facts` text;
--> statement-breakpoint
ALTER TABLE `runners` ADD `native_facts_hash` text;
--> statement-breakpoint
ALTER TABLE `runners` ADD `native_facts_observed_at` integer;
--> statement-breakpoint
ALTER TABLE `runners` ADD `native_protocol_digest` text;
--> statement-breakpoint
ALTER TABLE `runners` ADD `native_protocol_revision` integer;
--> statement-breakpoint
ALTER TABLE `runners` ADD `native_protocol_min_peer_revision` integer;
--> statement-breakpoint
ALTER TABLE `runners` ADD `native_protocol_observed_at` integer;
--> statement-breakpoint
ALTER TABLE `tokens` ADD `action_scopes` text;
--> statement-breakpoint
CREATE TABLE `native_jobs` (
  `id` text PRIMARY KEY NOT NULL,
  `project_id` text NOT NULL REFERENCES `projects`(`id`),
  `project` text NOT NULL,
  `submit_token_id` text NOT NULL REFERENCES `tokens`(`id`),
  `workspace_tag` text,
  `target` text NOT NULL,
  `simulator_host_arch` text,
  `runner_id` text REFERENCES `runners`(`id`),
  `status` text NOT NULL,
  `job_secret` text NOT NULL,
  `selected_runner_epoch` integer,
  `selected_facts_hash` text,
  `execution_id` text,
  `error_code` text,
  `error` text,
  `created_at` integer NOT NULL,
  `assigned_at` integer,
  `finished_at` integer,
  `fence_ack_at` integer
);
--> statement-breakpoint
CREATE INDEX `native_jobs_project_created_idx` ON `native_jobs` (`project_id`,`created_at`);
--> statement-breakpoint
CREATE INDEX `native_jobs_runner_status_idx` ON `native_jobs` (`runner_id`,`status`);
--> statement-breakpoint
CREATE INDEX `native_jobs_status_idx` ON `native_jobs` (`status`);
