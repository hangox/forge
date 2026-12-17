-- 0040 远端插件中心分发表（docs/design/47 §3.1）：manager 托管官方与扩展插件（如 forge-plugin-git）的多版本分发。
--
-- 复用 0022_client_releases 的两张表状态机设计：
--   ① 主键由 version 扩展为 (name, version) / (name, version, platform)，支持按插件短名独立版本演进；
--   ② 不加枚举 CHECK 约束（与 0022 文件头 ② 一致：drizzle sqliteTable 的 enum 仅约束 TS 类型）；
--   ③ storage_path 非空且严格限定在 objects/<name>/<version>/<platform>/<sha256>.gz 作用域内。
-- journal 上一条为 0039_perf_indexes（when=1796720500000），本条 when=1796720600000 严格单调递增。
CREATE TABLE `plugin_releases` (
  `name` text NOT NULL,
  `version` text NOT NULL,
  `state` text NOT NULL,
  `origin` text NOT NULL,
  `commit_sha` text,
  `pipeline_id` text,
  `created_at` integer NOT NULL,
  `published_at` integer,
  `activated_by` text,
  PRIMARY KEY(`name`, `version`)
);
--> statement-breakpoint
CREATE INDEX `plugin_releases_name_state_idx` ON `plugin_releases` (`name`,`state`);
--> statement-breakpoint
CREATE TABLE `plugin_release_assets` (
  `name` text NOT NULL,
  `version` text NOT NULL,
  `platform` text NOT NULL,
  `sha256` text NOT NULL,
  `size_bytes` integer NOT NULL,
  `storage_path` text NOT NULL,
  PRIMARY KEY(`name`, `version`, `platform`),
  FOREIGN KEY (`name`, `version`) REFERENCES `plugin_releases`(`name`, `version`) ON UPDATE no action ON DELETE no action
);
