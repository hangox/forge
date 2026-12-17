// manager/scripts/seed-native-policy.ts
//
// 【幂等初始化脚本，部署后安全重复执行】把 `acme_iOS` 项目的 macOS native 授权策略从
// 默认空值填充为正确值。背景：这三列（allowed_executor_kinds / allowed_native_targets /
// allow_unsigned_native）**没有任何 API 或迁移会写它们**——api-projects.ts 建项目时只写
// name/state/createdAt，native.ts 只读不写。所以它们目前只能靠一次性手工 UPDATE 落地，
// 而这种"只活在某人终端历史里的 UPDATE"正是 wrapper 脚本入库前那类静默回退风险的同类：
// 清库重部署（哪怕只是把 manager 迁到新容器）后，acme_iOS 的策略回到默认空值，native
// 构建会突然全部被拒（NATIVE_TARGET_FORBIDDEN / 无兼容 native runner），且不报错、不好排查。
//
// 幂等语义：**只填充仍是默认值的字段，绝不覆盖已存在的非默认配置**。将来若有人经审批把
// acme_iOS 的策略改成别的（比如收紧到只剩一个 target），重跑本脚本不会把他的改动抹掉。
//
// 用法（在 manager/ 下，指向与生产服务同一个 DB 文件）：
//   FORGE_DB_PATH=/home/docker/volumes/forge-manager-data/_data/forge.db npx tsx scripts/seed-native-policy.ts
//
// 前置条件：acme_iOS 项目行必须已存在（通过管理页/API 创建，见 api-projects.ts）。脚本
// 只负责策略字段，不负责建项目/发 token——建项目涉及生成 token 明文、必须由操作者即时捕获，
// 那是 API 的职责，不是静默种子脚本该代劳的事。项目不存在时脚本明确报错退出，绝不静默跳过。

import { eq } from 'drizzle-orm'
import { closeDb, openDb } from '../src/db/client.ts'
import { projects } from '../src/db/schema.ts'

const PROJECT_NAME = process.env.FORGE_SEED_PROJECT_NAME ?? 'acme_iOS'

// 期望策略值。改这里的值 = 改变"默认值应被填充成什么"，与生产库现状保持一致。
const DESIRED_EXECUTOR_KINDS = ['native'] as const
const DESIRED_NATIVE_TARGETS = ['ios.preflight', 'ios.simulator-build'] as const
const DESIRED_ALLOW_UNSIGNED = true

function main(): void {
  const dbPath = process.env.FORGE_DB_PATH
  if (!dbPath || dbPath.length === 0) {
    console.error('缺少 FORGE_DB_PATH 环境变量——必须指向与生产服务同一个 SQLite 文件（docs/manager/06-部署.md）')
    process.exit(1)
  }

  const { sqlite, db } = openDb(dbPath, { skipMigrate: true })

  try {
    const row = db.select().from(projects).where(eq(projects.name, PROJECT_NAME)).get()
    if (!row) {
      console.error(
        `项目 "${PROJECT_NAME}" 不存在于 ${dbPath}——请先通过管理页/API 创建（api-projects.ts）。本脚本不建项目、不跳过。`,
      )
      process.exit(1)
    }

    console.log(`==> 项目 ${PROJECT_NAME}（id=${row.id}）当前策略（原始值）：`)
    console.log(`    allowed_executor_kinds = ${JSON.stringify(row.allowedExecutorKinds)}`)
    console.log(`    allowed_native_targets = ${JSON.stringify(row.allowedNativeTargets)}`)
    console.log(`    allow_unsigned_native   = ${row.allowUnsignedNative}`)

    // 只补默认值，不覆盖非默认配置（幂等且不抹改动）。
    const patch: { allowedExecutorKinds?: string[]; allowedNativeTargets?: string[]; allowUnsignedNative?: boolean } = {}
    if (row.allowedExecutorKinds.length === 0) {
      patch.allowedExecutorKinds = [...DESIRED_EXECUTOR_KINDS]
    }
    if (row.allowedNativeTargets.length === 0) {
      patch.allowedNativeTargets = [...DESIRED_NATIVE_TARGETS]
    }
    if (!row.allowUnsignedNative) {
      patch.allowUnsignedNative = DESIRED_ALLOW_UNSIGNED
    }

    if (Object.keys(patch).length === 0) {
      // 终态三：字段都已有值——不覆盖，把当前值打出来供肉眼核对。
      console.log('==> 策略字段均已有值，未改动（fill-if-empty 语义，不覆盖）。请肉眼核对上面三行是否与期望一致：')
      console.log(`    期望 allowed_executor_kinds = ${JSON.stringify(DESIRED_EXECUTOR_KINDS)}`)
      console.log(`    期望 allowed_native_targets = ${JSON.stringify(DESIRED_NATIVE_TARGETS)}`)
      console.log(`    期望 allow_unsigned_native   = ${DESIRED_ALLOW_UNSIGNED}`)
    } else {
      // 终态二：字段仍是默认值 → 补值。rowsAffected 必须为 1，0 行命中 = 项目不存在或名字写错，
      // 不能静默退出。
      const res = db.update(projects).set(patch).where(eq(projects.name, PROJECT_NAME)).run()
      if (res.changes !== 1) {
        console.error(
          `UPDATE 命中 ${res.changes} 行（期望 1）——项目 "${PROJECT_NAME}" 不存在或名字写错，未生效。`,
        )
        process.exit(1)
      }
      console.log(`==> 已补 ${Object.keys(patch).length} 个默认字段：${Object.keys(patch).join(', ')}`)

      const after = db.select().from(projects).where(eq(projects.name, PROJECT_NAME)).get()!
      console.log('==> 补齐后策略（原始值）：')
      console.log(`    allowed_executor_kinds = ${JSON.stringify(after.allowedExecutorKinds)}`)
      console.log(`    allowed_native_targets = ${JSON.stringify(after.allowedNativeTargets)}`)
      console.log(`    allow_unsigned_native   = ${after.allowUnsignedNative}`)
    }
  } finally {
    closeDb(sqlite)
  }
}

main()
