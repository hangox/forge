-- 0027 负载感知调度开关（T9）：DB 持久化真相源 + 默认开启的种子行。
--
-- 开关先独立落地，后续调度代码只读取 manager 进程内投影；管理页 PATCH 写库后同步投影，
-- 因此关闭/恢复都不需要重启 manager。默认 true 是用户拍板的初始行为。
CREATE TABLE `settings` (
	`key` text PRIMARY KEY NOT NULL,
	`value` text NOT NULL,
	`updated_at` integer NOT NULL
);
--> statement-breakpoint
INSERT INTO `settings` (`key`, `value`, `updated_at`) VALUES ('loadAwareSchedulingEnabled', 'true', 1789036548043);
