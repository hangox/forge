-- 0009 Native artifact manifest（2026-08-30）：native result 上报的同源产物清单。
--
-- source_digest：client 在 createNativeBuild 声明的源码 digest（source sync 接入前可为 NULL）。
-- artifact_manifest：终态 result 上报的产物 manifest 的 JSON 文本（manager 校验同源绑定后落库）。
-- 纯 DDL，无数据回填：本分支尚未发布，历史行不存在需要迁移的产物记录。
ALTER TABLE `native_jobs` ADD `source_digest` text;
--> statement-breakpoint
ALTER TABLE `native_jobs` ADD `artifact_manifest` text;
