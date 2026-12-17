// forge-manager 镜像的 DB 持久化验证脚本 —— 不属于 manager/，是
// tests/integration/ 自己的工具，不打进镜像，通过 bind mount 在容器里
// 用 tsx 跑。挂载点必须是 /app 的直接子目录（比如 /app/verify-scripts/），
// 这样下面对 manager/src 的相对导入才能命中容器内 Dockerfile 已经 COPY
// 好的 /app/src：
//
//   docker run --rm \
//     -v "$(pwd)/verify-db-persistence.ts:/app/verify-scripts/verify-db-persistence.ts" \
//     -v "<host-db-dir>:<host-db-dir>" \
//     -w /app forge-test/forge-manager:<tag> \
//     npx tsx verify-scripts/verify-db-persistence.ts <dbPath> <phase>
//
// 注意是 `npx tsx`，不是裸 `tsx`——node:22-slim 的官方 ENTRYPOINT
// （docker-entrypoint.sh）会把不认识的第一个参数当成 node 的脚本路径
// 传下去（`node tsx ...` → 试图打开 /app/tsx 这个不存在的文件），// 报 "Cannot find module '/app/tsx'"，跟这个脚本本身无关，已实测踩过一次。
// 用两个 phase 模拟"manager 进程重启"：
//   phase=write  —— openDb() 建库/跑迁移，插入一条 devices 记录，close，退出
//   phase=read   —— 用同一个 dbPath 重新 openDb()（新的 Database 实例，
//                    等价于进程重启后重新连接），确认刚才插入的记录还在
//
// 这就是 T6 第 2 步要回答的问题："manager 重启后从 DB 重建状态"这类测试
// 能不能做——如果这个脚本的 read phase 在一次全新的容器/进程里还能读到
// write phase 写的数据，说明"持久化文件 + volume 挂载"这个方案是成立的，
// 不是猜的。
import { openDb, closeDb } from '../src/db/client.ts'
import { devices } from '../src/db/schema.ts'
import { eq } from 'drizzle-orm'

const dbPath = process.argv[2]
const phase = process.argv[3]

if (!dbPath || !phase) {
  console.error('usage: tsx verify-db-persistence.ts <dbPath> <write|read>')
  process.exit(64)
}

const DEVICE_ID = 'dev_forge-manager-verify-marker'

if (phase === 'write') {
  const { sqlite, db } = openDb(dbPath)
  db.insert(devices)
    .values({
      id: DEVICE_ID,
      hostname: 'forge-manager-t6-verify-host',
      os: 'linux',
      state: 'active',
      createdAt: Date.now(),
    })
    .run()
  closeDb(sqlite)
  console.log(`[verify-db] write phase 完成：${dbPath} 已建库/跑迁移，插入 1 条 devices 记录后关闭连接`)
} else if (phase === 'read') {
  // skipMigrate: true —— 库已经在 write phase 迁移过，这里模拟的是
  // "manager 进程重启后重新连接一个已存在的库"，不是"从零初始化"。
  const { sqlite, db } = openDb(dbPath, { skipMigrate: true })
  const rows = db.select().from(devices).where(eq(devices.id, DEVICE_ID)).all()
  closeDb(sqlite)
  if (rows.length === 1 && rows[0].hostname === 'forge-manager-t6-verify-host') {
    console.log(`[verify-db] read phase 完成：重新打开 ${dbPath}（模拟进程重启后重连），write phase 写的记录还在：${JSON.stringify(rows[0])}`)
    process.exit(0)
  } else {
    console.error(`[verify-db] FAIL：期望读到 1 条 write phase 写的记录，实际读到 ${rows.length} 条：${JSON.stringify(rows)}`)
    process.exit(1)
  }
} else {
  console.error(`未知 phase: ${phase}（应为 write 或 read）`)
  process.exit(64)
}
