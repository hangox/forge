-- 0028 负载感知调度覆写门槛（T9）：与开关共享 settings 表，默认值可由管理 API 热更新。
INSERT INTO `settings` (`key`, `value`, `updated_at`) VALUES ('loadAwareSchedulingThreshold', '30', 1789055860000);
