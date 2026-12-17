-- 0007 Relay 列表热更新（2026-08-28，docs/manager/08 方案①a）：relays 表。
--
-- 手写迁移，与 0005/0006 同一个理由（drizzle-kit generate 需要 TTY 交互）；结构一致性由
-- src/db/__tests__/schema-migration-parity.test.ts 逐列/逐索引比对钉住。
--
-- 纯新增表，不动任何已有表：没有回填、没有数据迁移。首次种子（表空时把
-- FORGE_IROH_RELAY_URLS 写入）在进程启动时由 lib/relay-list.ts::seedRelaysFromEnv 做，
-- 不进迁移——迁移保持 DDL-only。
--
-- 为什么软删（removed_at）而不是物理删：删错了的万能后悔药是"重新 POST 同一 URL 加回"
-- （复用原行），物理删没有这个性质（docs/manager/08 §2.3）。
CREATE TABLE `relays` (
	`id` text PRIMARY KEY NOT NULL,
	`url` text NOT NULL,
	`added_at` integer NOT NULL,
	`added_by` text,
	`removed_at` integer
);
--> statement-breakpoint
CREATE UNIQUE INDEX `relays_url_unique` ON `relays` (`url`);
--> statement-breakpoint
CREATE INDEX `relays_removed_idx` ON `relays` (`removed_at`);
