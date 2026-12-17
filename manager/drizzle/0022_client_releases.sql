-- 0022 CLI 分发表（docs/design/24 §5.1，2026-09-04）：manager 自己成为 forge CLI 的权威分发源。
--
-- 【这条迁移在整套设计里的位置】CI 打 tag → PUT 两个平台的 .gz → finalize（齐了才 staged）→
-- **人工** activate（staged→published）；manager 对公开端点提供 latest/精确版本下载。
-- 表结构的完整意图（为什么两张表 + 一个状态机、为什么不是一张表）写在
-- src/db/schema.ts 这三张表的注释里，这里只记 DDL 层面必须留痕的三件事。
--
-- ① **三张表都不回填**——不是"反正能清库重部署"（那个前提 2026-09-03 起已过期，forge 已上线），
--    而是这三张表在上线前**根本不存在**，没有任何历史事实可回填；`client_release_store_meta`
--    必须是空表，种子导入的判据正是"meta 无行 且 两表全空"（§5.3 分支 2）。给 meta 预插一行
--    等于永久关掉冷启动自举，且关掉的原因没人看得出来。
--
-- ② **CHECK (id = 1) 是手写进去的，不是 drizzle 生成的**：`sqliteTable` 表达不了表级 CHECK，
--    而"这张表只允许一行"是 §5.3 判据成立的地基——能写出第二行，"meta 有行就跳过种子"这条
--    规则就会随"哪一行被读到"变得不确定（没有 ORDER BY 的 SELECT 1 LIMIT 1 语义上读的是
--    哪一行都不保证）。db 层钉死比"代码里记得只插一次"强，符合本仓库统领纪律——
--    把"错了但什么都不响"变成会响的东西（第二次插入直接 SQL 报错）。
--    ⚠️ 同理 drizzle 的 `{enum:[...]}` 只约束 TS 类型、不生成 CHECK 约束（迁移 0017 文件头
--    已点破这件事），所以 state/origin/platform 的取值域由服务端代码保证，这里**刻意不加**
--    CHECK——加了会让"库里实际接受的值"和"schema.ts 声明的值"变成两处需要同步的真相，
--    而本仓库既有四张带枚举的表都没有 CHECK，不要在这里单独开一个例外形态。
--
-- ③ **`storage_path` 不是可空列，且命名空间固定在 `objects/` 前缀下**：跟报告存储
--    （lib/report-store.ts 的 `objects/YYYY-MM-DD/…`）同一个道理——将来要扫孤儿文件时，
--    只扫受管命名空间，根目录下的任何未知条目永不因"清理 release"被递归删除。
--
-- 【编号与 when】journal 里上一条是 0021_project_description（when=1788163200012），本条
-- when=1788163200013，严格大于它——drizzle 只认 journal 的 `when` 单调性，when 更小或相等
-- 会被**静默跳过**（表不建、也不报错）。编号 0022 与 when 尾号 013 对齐是本仓库 0009 之后
-- 手写迁移的既有惯例（0019→010、0021→012），不是巧合也不是约束。
-- ⚠️ 本仓库 0005 之后没有 meta 快照文件（0004 是最后一份），`drizzle-kit generate` 会拿
--    当前 schema 跟 0004 比、产出一份把 0005..0021 全部重放一遍的巨型迁移——**所以这条迁移
--    是手写的，不能跑 `npm run db:generate` 生成**，跑它的人会先看到一堆 "table already
--    exists" 而不是预期的三条 CREATE。
CREATE TABLE `client_releases` (
  `version` text PRIMARY KEY NOT NULL,
  `state` text NOT NULL,
  `origin` text NOT NULL,
  `commit_sha` text,
  `pipeline_id` text,
  `created_at` integer NOT NULL,
  `published_at` integer,
  `activated_by` text
);
--> statement-breakpoint
CREATE TABLE `client_release_assets` (
  `version` text NOT NULL,
  `platform` text NOT NULL,
  `sha256` text NOT NULL,
  `size_bytes` integer NOT NULL,
  `storage_path` text NOT NULL,
  PRIMARY KEY (`version`, `platform`),
  CONSTRAINT `client_release_assets_version_client_releases_version_fk` FOREIGN KEY (`version`) REFERENCES `client_releases`(`version`)
);
--> statement-breakpoint
-- 单例表：CHECK (id = 1) 见文件头 ②。
CREATE TABLE `client_release_store_meta` (
  `id` integer PRIMARY KEY NOT NULL,
  `initialized_at` integer NOT NULL,
  `seed_version` text,
  `seed_source` text NOT NULL,
  CHECK (`id` = 1)
);
