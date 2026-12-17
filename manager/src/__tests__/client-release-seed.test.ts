// manager/src/__tests__/client-release-seed.test.ts
//
// docs/design/24 §5.3 启动期种子导入的三分支判据。直接调 service 函数（这就是 §5.3 的
// 真实形态：发生在 createApp/serve 之前，还没有 HTTP 层），但用真实临时目录 + 真实 .gz 文件，
// 不用 mock——这一段的全部风险都在"文件与 DB 行会不会各说各话"，mock 掉文件就等于没测。
//
// 🔴 最重要的两条是"全部版本被 yank 之后重启不能复活"和"meta 没行但表里有数据要拒绝启动"。
// 前者是本轮评审抓出的核心漏洞（判据从 published 计数改成 meta 单例标记就是为它），
// 后者是"拒绝猜测、不自动修复"的具体形态。用假绿的方式写这两条（比如只测"全新环境"）
// 等于没测。

import { createHash } from 'node:crypto'
import { gzipSync } from 'node:zlib'
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import type Database from 'better-sqlite3'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { eq } from 'drizzle-orm'
import { closeDb, openDb, type Db } from '../db/client.ts'
import { clientReleaseAssets, clientReleases, clientReleaseStoreMeta } from '../db/schema.ts'
import { importEmbeddedSeedOnStartup } from '../lib/client-release-service.ts'
import { latestPublished, listReleases } from '../lib/client-release-service.ts'
import type { Config } from '../lib/config.ts'
import { now } from '../lib/time.ts'

let sqlite: Database.Database
let db: Db
let storeDir: string
let seedDir: string

beforeEach(() => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
  storeDir = mkdtempSync(join(tmpdir(), 'forge-seed-store-'))
  seedDir = mkdtempSync(join(tmpdir(), 'forge-seed-dir-'))
})

afterEach(() => {
  closeDb(sqlite)
  rmSync(storeDir, { recursive: true, force: true })
  rmSync(seedDir, { recursive: true, force: true })
})

function cfg(over: Partial<Config> = {}): Config {
  return {
    port: 0,
    dbPath: ':memory:',
    bootstrapKey: 'k',
    protocolCompatibility: 'observe',
    clientReleasesDir: storeDir,
    clientReleasesSeedDir: seedDir,
    ...over,
  }
}

/**
 * 造一份合法的种子目录：N 个 .gz + manifest（hash/size 都对 .gz 本身成立）。
 *
 * **默认仍然是两个平台**——这是历史镜像里那份 manifest 的真实形态，是所有既有用例的前提，
 * 也是"老 manifest 不带 aarch64 时 manager 必须能起来"这条不变量在测试里的载体。
 * 第三个平台要显式 `withAarch64: true` 才加进去。
 */
function writeSeed(
  opts: {
    version?: string
    macContent?: string
    linuxContent?: string
    aarchContent?: string
    macX64Content?: string
    /** 再加上 `linux-aarch64`（2026-09-12 新平台）。默认不加 = 老 manifest 形态。 */
    withAarch64?: boolean
    /** 再加上 `macos-x86_64`（2026-12-01 Intel Mac 平台）。默认不加 = 老 manifest 形态。 */
    withMacX64?: boolean
    /** 再加一个**manager 根本不认识**的平台键，用于锁住"未知键被剥掉而不是抛错"。 */
    unknownPlatform?: boolean
    /** 造一份"缺某个必需平台"的 manifest：那个平台的 .gz 与 manifest 键**都不写**。 */
    dropPlatform?: 'macos-arm64' | 'linux-x86_64'
    tamper?: 'none' | 'hash' | 'size' | 'schemaVersion' | 'vPrefix' | 'escape'
  } = {},
) {
  const version = opts.version ?? '0.9.6'
  const contentOf: Record<string, string> = {
    'macos-arm64': opts.macContent ?? 'seed-mac',
    'linux-x86_64': opts.linuxContent ?? 'seed-linux',
    'linux-aarch64': opts.aarchContent ?? 'seed-aarch64',
    'macos-x86_64': opts.macX64Content ?? 'seed-mac-x64',
  }
  const wanted = [
    'macos-arm64',
    'linux-x86_64',
    ...(opts.withAarch64 ? ['linux-aarch64'] : []),
    ...(opts.withMacX64 ? ['macos-x86_64'] : []),
  ].filter(
    (pf) => pf !== opts.dropPlatform,
  )
  const platforms: Record<string, { file: string; sha256: string; sizeBytes: number }> = {}
  for (const pf of wanted) {
    const bytes = gzipSync(Buffer.from(contentOf[pf]!, 'utf8'))
    const name = `forge-${pf}.gz`
    writeFileSync(join(seedDir, name), bytes)
    platforms[pf] = { file: name, sha256: createHash('sha256').update(bytes).digest('hex'), sizeBytes: bytes.byteLength }
  }
  if (opts.unknownPlatform) {
    // 一个"将来才有的平台"：字节合法、条目合法，只是 manager 不认识这个键。
    const bytes = gzipSync(Buffer.from('seed-future-platform', 'utf8'))
    writeFileSync(join(seedDir, 'forge-windows-arm64.gz'), bytes)
    platforms['windows-arm64'] = { file: 'forge-windows-arm64.gz', sha256: createHash('sha256').update(bytes).digest('hex'), sizeBytes: bytes.byteLength }
  }
  if (opts.tamper === 'hash') platforms['macos-arm64']!.sha256 = 'f'.repeat(64)
  if (opts.tamper === 'size') platforms['macos-arm64']!.sizeBytes = 1
  const manifest: Record<string, unknown> = {
    schemaVersion: opts.tamper === 'schemaVersion' ? 99 : 1,
    version: opts.tamper === 'vPrefix' ? `v${version}` : version,
    versionTag: `v${version}`,
    commitSha: 'abc123',
    shortSha: 'abc1234',
    pipelineId: '4242',
    platforms,
  }
  if (opts.tamper === 'escape') platforms['macos-arm64']!.file = '../../../../etc/passwd'
  writeFileSync(join(seedDir, 'manifest.json'), JSON.stringify(manifest, null, 2))
  return { version, platforms }
}

function counts() {
  return {
    releases: db.select().from(clientReleases).all().length,
    assets: db.select().from(clientReleaseAssets).all().length,
    meta: db.select().from(clientReleaseStoreMeta).all().length,
  }
}

describe('§5.3 三分支判据', () => {
  test('分支 2：meta 无行 + 两表全空 → 导入一条 published（origin=embedded-seed），文件按 §5.2 规则落盘', async () => {
    const seed = writeSeed()
    const res = await importEmbeddedSeedOnStartup(db, cfg())
    expect(res).toEqual({ kind: 'imported', version: '0.9.6' })

    const c = counts()
    console.log('原始事实: 导入后行数 =', JSON.stringify(c))
    expect(c).toEqual({ releases: 1, assets: 2, meta: 1 })

    const row = db.select().from(clientReleases).get()!
    expect(row.state).toBe('published')
    expect(row.origin).toBe('embedded-seed')
    expect(row.activatedBy).toBe('embedded-seed')

    // latest 看得见它，且 origin 如实说是种子（24 §5.3 末：这是正常状态之一，不包装成异常）
    const latest = latestPublished(db)
    expect(latest?.version).toBe('0.9.6')
    expect(latest?.origin).toBe('embedded-seed')

    // 落盘路径与 PUT 走同一套规则（objects/<version>/<platform>/<sha256>.gz），不是另开一套
    for (const a of db.select().from(clientReleaseAssets).all()) {
      expect(a.storagePath).toBe(`objects/0.9.6/${a.platform}/${a.sha256}.gz`)
      const onDisk = readFileSync(join(storeDir, a.storagePath))
      expect(createHash('sha256').update(onDisk).digest('hex'), '落盘字节与 DB sha 不符').toBe(a.sha256)
    }
    // 种子里不该留下 .tmp
    expect(readFileSync(join(seedDir, 'manifest.json'), 'utf8')).toContain(seed.version)
  })

  test('分支 1：meta 已有行 → 什么都不做（哪怕当前一条 published 都没有）', async () => {
    writeSeed()
    await importEmbeddedSeedOnStartup(db, cfg())
    // 把它 yank 掉，制造"published=0 但 meta 有行"
    db.update(clientReleases).set({ state: 'yanked' }).where(eq(clientReleases.version, '0.9.6')).run()
    expect(db.select().from(clientReleases).all()[0]!.state).toBe('yanked')

    const before = counts()
    const res = await importEmbeddedSeedOnStartup(db, cfg())
    expect(res.kind).toBe('skipped_already_initialized')
    expect(counts()).toEqual(before)
    // 🔴 这就是评审抓出的那个漏洞：**全部版本被 yank 之后重启不能触发种子导入**。
    // 旧判据（published 行数为 0）在这里会把刚撤下的 0.9.6 自动复活。
    expect(latestPublished(db)).toBeNull()
    expect(db.select().from(clientReleases).all()[0]!.state).toBe('yanked')
  })

  test('分支 3：meta 无行但两表已有数据 → 抛错拒绝启动，不自动"修复"', async () => {
    // 人为制造不一致：只有 release/asset，没有 meta（等价于"手动删过 meta 没删数据"）
    db.insert(clientReleases).values({ version: '1.2.3', state: 'published', origin: 'ci', createdAt: now(), publishedAt: now(), activatedBy: 'x' }).run()
    writeSeed() // 种子是好的——好种子也不能让 manager 猜着导入
    // 用数组装：TS 对"闭包里赋值的局部变量"会收窄成 never，读 .message 就报错。
    const errs: unknown[] = []
    await importEmbeddedSeedOnStartup(db, cfg()).catch((e) => errs.push(e))
    const err = errs[0] as Error | undefined
    console.log('原始事实: 拒绝启动的报错 =', err?.message)
    expect(err, 'meta 缺失但表有数据时必须抛错（不抛 = manager 会带病启动）').toBeDefined()
    expect(err).toBeInstanceOf(Error)
    expect(String(err!.message)).toContain('拒绝')
    expect(counts()).toEqual({ releases: 1, assets: 0, meta: 0 }) // 没有偷偷改任何数据
    expect(latestPublished(db)?.version).toBe('1.2.3')
  })

  test('🔴 文件名一律从 manifest 读，不假设命名规则（CI 侧改名的唯一防线）', async () => {
    // 种子目录里现在叫 forge-<platform>.gz，是 CI 那边 package job 的产物命名。
    // manager 若把这个名字写死，CI 哪天改名（比如加进 artifact 名里的 shortSha）就会
    // 变成"启动期硬失败"，而失败原因看起来像"种子损坏"。这里故意用完全不同的文件名，
    // 证明读的确实是 manifest.platforms.<pf>.file 这个值。
    const version = '0.9.6'
    const named = {
      'macos-arm64': 'renamed-apple-silicon.gz',
      'linux-x86_64': 'renamed-linux-x64.gz',
    } as const
    const platforms: Record<string, { file: string; sha256: string; sizeBytes: number }> = {}
    for (const [pf, name] of Object.entries(named)) {
      const bytes = gzipSync(Buffer.from(`content-of-${pf}`, 'utf8'))
      writeFileSync(join(seedDir, name), bytes)
      platforms[pf] = { file: name, sha256: createHash('sha256').update(bytes).digest('hex'), sizeBytes: bytes.byteLength }
    }
    writeFileSync(join(seedDir, 'manifest.json'), JSON.stringify({ schemaVersion: 1, version, platforms }, null, 2))

    const res = await importEmbeddedSeedOnStartup(db, cfg())
    expect(res, '换了文件名就该照样能导入（名字来自 manifest）').toEqual({ kind: 'imported', version })
    // 导入的是各自文件的字节，不是"按平台名猜错了对象"
    for (const a of db.select().from(clientReleaseAssets).all()) {
      const declared = platforms[a.platform]!
      const onDisk = readFileSync(join(storeDir, a.storagePath))
      console.log(`原始事实: ${a.platform} manifest.file=${declared.file} 落盘字节 sha=${createHash('sha256').update(onDisk).digest('hex').slice(0, 12)}`)
      expect(a.sha256).toBe(declared.sha256)
      expect(createHash('sha256').update(onDisk).digest('hex')).toBe(declared.sha256)
      expect(onDisk.length).toBe(declared.sizeBytes)
    }
    // 两个平台的内容必须不同，否则上面三条断言在"两行都指向同一个文件"时也会通过
    const [x, y] = db.select().from(clientReleaseAssets).all()
    expect(x!.sha256).not.toBe(y!.sha256)
  })

  test('存储目录未配置 → 跳过导入（功能整体关闭，由端点回 503）', async () => {
    writeSeed()
    const res = await importEmbeddedSeedOnStartup(db, cfg({ clientReleasesDir: undefined }))
    expect(res.kind).toBe('skipped_storage_unconfigured')
    expect(counts()).toEqual({ releases: 0, assets: 0, meta: 0 })
  })
})

// ─────────────────────────────────────────────
// 🔴 不变量 2：加第三个平台，两个方向都不能把对方弄坏
// ─────────────────────────────────────────────
describe('🔴 加 linux-aarch64 之后：老 manifest 照常启动、新 manifest 照常导入、未知键不炸', () => {
  test('不变量 2a：老 manifest（只有两个平台，v0.14.x 及以前都是这形态）仍然导入成功，不会被 aarch64 卡住', async () => {
    // 这条对应两个具体的坏实现，两种都**不会**在别处响：
    //   ① 把 `linux-aarch64` 写成 zod 必填 ⇒ parse 不过 ⇒ 按 §5.3 不降级、manager 起不来；
    //   ② 遍历时无条件 `manifest.platforms[platform].file` ⇒ TypeError，报错长得像"种子损坏"。
    // 现象都是"给一个新平台，结果老镜像全起不来"。
    writeSeed() // 默认两个平台
    const manifest = JSON.parse(readFileSync(join(seedDir, 'manifest.json'), 'utf8')) as { platforms: Record<string, unknown> }
    console.log('原始事实: 老 manifest 的 platforms 键 =', JSON.stringify(Object.keys(manifest.platforms)))
    expect(Object.keys(manifest.platforms), '前提：这份 manifest 必须真的没有 aarch64').not.toContain('linux-aarch64')

    const res = await importEmbeddedSeedOnStartup(db, cfg())
    console.log('原始事实: 老 manifest 导入结果 =', JSON.stringify(res), '行数 =', JSON.stringify(counts()))
    expect(res, '老 manifest 必须照常导入（不是抛错、也不是空转）').toEqual({ kind: 'imported', version: '0.9.6' })
    expect(counts()).toEqual({ releases: 1, assets: 2, meta: 1 })
    // 反向：不能"顺手补一条 aarch64"——没有字节的 asset 会变成一条永远 503 的下载
    expect(db.select().from(clientReleaseAssets).all().map((a) => a.platform).sort()).toEqual(['linux-x86_64', 'macos-arm64'])
  })

  test('不变量 2b：带 linux-aarch64 的 manifest 能导入，三个平台各自落自己那份字节', async () => {
    const seed = writeSeed({ withAarch64: true })
    const res = await importEmbeddedSeedOnStartup(db, cfg())
    console.log('原始事实: 三平台 manifest 导入结果 =', JSON.stringify(res), '行数 =', JSON.stringify(counts()))
    expect(res).toEqual({ kind: 'imported', version: '0.9.6' })
    expect(counts()).toEqual({ releases: 1, assets: 3, meta: 1 })

    const rows = db.select().from(clientReleaseAssets).all()
    expect(rows.map((a) => a.platform).sort()).toEqual(['linux-aarch64', 'linux-x86_64', 'macos-arm64'])
    for (const a of rows) {
      const declared = seed.platforms[a.platform]!
      const onDisk = readFileSync(join(storeDir, a.storagePath))
      const actual = createHash('sha256').update(onDisk).digest('hex')
      console.log(`原始事实: ${a.platform} 落盘 sha=${actual.slice(0, 12)} manifest 声明=${declared.sha256.slice(0, 12)} path=${a.storagePath}`)
      expect(a.storagePath).toBe(`objects/0.9.6/${a.platform}/${a.sha256}.gz`)
      expect(actual, `${a.platform} 落盘的字节不是 manifest 指的那份`).toBe(declared.sha256)
      expect(onDisk.length).toBe(declared.sizeBytes)
    }
    // 三份字节两两不同，否则"落盘对不对"在"三行都指向同一个文件"时也会通过
    expect(new Set(rows.map((a) => a.sha256)).size).toBe(3)
    // 种子的 release 直接是 published（绕过 finalize），而 aarch64 不在 REQUIRED 里 ⇒
    // 它在 "latest" 这一侧不影响任何判据，但**必须已经被装载**（下载端点认它）
    expect(latestPublished(db)?.version).toBe('0.9.6')
  })

  test('不变量 2c：manifest 里出现 manager 不认识的平台键 → 不抛错（锁住 z.object 剥未知键这一行为）', async () => {
    // 【这条到底证明了什么，说清楚】：它证明的是**当前这份代码**不会因为多出来的平台键而拒绝启动
    // ——也就是 `platforms` 那个 `z.object` 没有（将来也不要）被加上 `.strict()`。
    // ⚠️ 它**不能**证明"老 manager 读得懂新 manifest"：那是老代码的性质，从这里验不了。
    // 老 manager 那一侧靠的是同一件事（z.object 默认剥未知键），所以这条锁的是那条推理的根据。
    writeSeed({ withAarch64: true, unknownPlatform: true })
    const manifest = JSON.parse(readFileSync(join(seedDir, 'manifest.json'), 'utf8')) as { platforms: Record<string, unknown> }
    console.log('原始事实: manifest 里的 platforms 键 =', JSON.stringify(Object.keys(manifest.platforms)))

    const res = await importEmbeddedSeedOnStartup(db, cfg())
    expect(res, '未知平台键必须被剥掉、不是让导入失败').toEqual({ kind: 'imported', version: '0.9.6' })
    const got = db.select().from(clientReleaseAssets).all().map((a) => a.platform).sort()
    console.log('原始事实: 实际入库的平台 =', JSON.stringify(got))
    expect(got, '认识的三个照常导入，不认识的 windows-arm64 不留痕').toEqual(['linux-aarch64', 'linux-x86_64', 'macos-arm64'])
    expect(counts()).toEqual({ releases: 1, assets: 3, meta: 1 })
  })

  test('不变量 2d：带 macos-x86_64 的 manifest 能导入且按各自 sha 落盘', async () => {
    const seed = writeSeed({ withAarch64: true, withMacX64: true })
    const res = await importEmbeddedSeedOnStartup(db, cfg())
    expect(res).toEqual({ kind: 'imported', version: '0.9.6' })
    const rows = db.select().from(clientReleaseAssets).all()
    expect(rows.map((a) => a.platform).sort()).toEqual(['linux-aarch64', 'linux-x86_64', 'macos-arm64', 'macos-x86_64'])
    const macX64Row = rows.find((a) => a.platform === 'macos-x86_64')!
    const onDisk = readFileSync(join(storeDir, macX64Row.storagePath))
    expect(createHash('sha256').update(onDisk).digest('hex')).toBe(seed.platforms['macos-x86_64']!.sha256)
  })
})

// 管理页列表的排序口径（560c2613）：与公开端点的 latest 判定共用 compareVersions，
// 不是字符串序、也不是创建时间序。合并进 main 时与上面「不变量 2」落在同一插入点，
// 两条都保留（见 git log 的 merge commit）。
test('管理页列表按语义版本倒序，而不是按字符串或创建时间排序', () => {
  // 🔴 createdAt 刻意与语义版本序【不一致】：0.10.0 的 createdAt 比 1.0.0 还小。
  // 若 createdAt 恰好与语义序同调，「按 createdAt 排序」这个错误实现会产出**逐字相同**的输出，
  // 测试照样绿（§107 的第三种情形：在那个 fixture 下它不是坏实现，是等价重写）。
  // 2026-09-15 实测：把下面这个 50 改回 200，「按创建时间排序」的 mutation 就抓不住了。
  db.insert(clientReleases).values([
    { version: '0.9.0', state: 'published', origin: 'ci', createdAt: 300, publishedAt: 300, commitSha: null, pipelineId: null, activatedBy: null },
    { version: '1.0.0', state: 'staged', origin: 'ci', createdAt: 100, publishedAt: null, commitSha: null, pipelineId: null, activatedBy: null },
    { version: '0.10.0', state: 'yanked', origin: 'ci', createdAt: 50, publishedAt: null, commitSha: null, pipelineId: null, activatedBy: null },
  ]).run()

  expect(listReleases(db).map((release) => release.version)).toEqual(['1.0.0', '0.10.0', '0.9.0'])
})

describe('§5.3 种子损坏必须响亮失败（manager 不进 serve）', () => {
  /**
   * `mustMention` **是必填参数，刻意不给默认值**（2026-09-12 按 team-lead 裁决从可选改成必填）。
   *
   * 【为什么"必填"而不是"可选 + 更好的匹配方式"】这个参数要解决的问题是"**是哪一道守卫抛的**"。
   * 只断言"抛了错"时，同一条路径上别的守卫也能让用例绿（§㊸ / §107：mutation 变绿时先问
   * "有没有别的东西替它做了这件事"）——这在我给"必需平台齐全性"写用例时**真的发生了**：
   * zod 里当时还写着 required，缺平台在 parse 阶段就抛，那道新检查根本轮不到出场，
   * 把它注掉用例照样通过。
   *
   * ⇒ 根因是"**这个参数可以不写**"，不是"字符串匹配不够稳"：换成 Error 子类 + `instanceof`
   *   只是把字符串匹配换成类型匹配，照样依赖作者自觉。改成必填之后，**每个调用点被 TypeScript
   *   强制说出自己期望的是哪道守卫**。判据（§㊽）："假设写这条用例的人完全不知道这条纪律，
   *   他还会不会漏写？" —— 必填下不会（编译就报错），可选下会。
   *
   * ⚠️ 期望值写"哪道守卫"的特征片段即可，不要追求逐字相等：`schemaVersion` 与 `vPrefix`
   *   故意用同一段（它们本就是**同一道** parse 守卫，只是输入不同），这不是偷懒。
   *
   * 🔴 **保护范围就到这里：任何绕过本 helper、内联自己写抛错断言的用例都不在保护范围内。**
   *   本条纪律覆盖的是**整个文件**，不止下面那个 describe。当前有两处是这种（都自带一副
   *   `const errs: unknown[] = []` 的内联写法）：
   *     ① 本 describe 里的「种子目录整个不存在」——它需要"先把整个 seedDir 删掉"这个前置动作，
   *        硬塞进本 helper 就得让它长出一个前置钩子，而那个代价由上面 8 条调用点一起承担；
   *     ② 另一个 describe（§5.3 三分支判据）里的「分支 3：meta 无行但两表已有数据 → 抛错拒绝启动」。
   *   写在这里是因为：看到 8 个调用点都被强制，很自然会以为"这个文件里所有抛错用例都受保护"
   *   ——**一个真实的局部保证，被当成一个不成立的整体保证**，正是本仓库最怕的形状。
   *   ⚠️ 这个条数我第一版写错过（写成"一条"，漏了 ② 那条在别的 describe 里）——改条数之前
   *   请重新数一遍，别照抄这句。
   */
  const expectThrow = async (label: string, seedOpts: Parameters<typeof writeSeed>[0], mustMention: string) => {
    writeSeed(seedOpts)
    // 用数组装：TS 对"闭包里赋值的局部变量"会收窄成 never，读 .message 就报错。
    const errs: unknown[] = []
    await importEmbeddedSeedOnStartup(db, cfg()).catch((e) => errs.push(e))
    const err = errs[0] as Error | undefined
    console.log(`原始事实: ${label} →`, err?.message?.slice(0, 200))
    // 🔴 用 toBeDefined 而不是 not.toBeNull：err 是 `Error | undefined`，没抛错时它是
    // **undefined**，而 `expect(undefined).not.toBeNull()` 会通过——那条"应当抛错"的用例
    // 会在静默成功时照样绿。（本轮第一版就是这么写的，靠复盘发现的。）
    expect(err, `${label} 应当抛错，却静默成功了`).toBeDefined()
    expect(String(err?.message), `${label}: 抛错的不是预期的那道守卫「${mustMention}」（该检查可能已被架空）`).toContain(mustMention)
    expect(counts(), '失败时不该留下半个世界的状态').toEqual({ releases: 0, assets: 0, meta: 0 })
    // 🔴 同时钉"**任何写入之前**就抛了"：存储目录里必须一个条目都没有。
    // 只查 DB 三个计数是不够的——"文件已落盘、DB 事务还没开就抛"这种情况下三个计数照样是 0。
    expect(readdirSync(storeDir), '抛错前不该往存储里写任何东西').toEqual([])
  }

  // 每条的第三个参数 = "我期望是这道守卫抛的"，见上面 expectThrow 的注释。
  test('manifest 声明的 sha256 与文件实际字节不符 → 抛错（hash 算的是 .gz 本身）', () => expectThrow('hash 不符', { tamper: 'hash' }, '重算 sha256='))
  test('manifest 声明的 sizeBytes 与实际不符 → 抛错', () => expectThrow('size 不符', { tamper: 'size' }, '字节，manifest 声明'))
  test('schemaVersion 不认识 → 抛错，不尽力解析', () => expectThrow('schemaVersion', { tamper: 'schemaVersion' }, '读不到/解析不了'))
  test('manifest 的 version 带前导 v → 抛错（CI 必须在打包阶段就去掉 v，§6.2）', () => expectThrow('v 前缀', { tamper: 'vPrefix' }, '读不到/解析不了'))
  test('manifest 的 file 用 .. 越出种子目录 → 抛错（不读那个文件）', () => expectThrow('路径越界', { tamper: 'escape' }, '越出种子目录'))

  // ─────────────────────────────────────────────
  // 🔴 必需平台齐全性：种子的**唯一**一道必需性守卫
  // ─────────────────────────────────────────────
  //
  // 【为什么这三条必须存在，而不是靠上面那些"种子损坏"用例顺带覆盖】
  // `importEmbeddedSeedOnStartup` 的事务里 `state` 写死 `'published'`——**它是唯一一条不经过
  // finalize 就能把 release 变成 published 的路**。这意味着 finalize / publishTransition 里
  // 那两道 `REQUIRED` 齐全性检查在种子上**一次都不跑**。少了这三条用例，守卫被注掉也没人知道。
  //
  // ⚠️ 第三参数 `'缺必需平台'` 不再可选，理由见 expectThrow 的注释——它钉的正是
  // "是哪道守卫抛的"：zod 的 required 那条路径也能让"抛了错"成立，而它**不**含这个片段。
  test('🔴 缺必需平台 linux-x86_64（manifest 只给 macos-arm64）→ 抛错、不导入、不写任何文件', async () => {
    await expectThrow('缺必需平台 linux-x86_64', { dropPlatform: 'linux-x86_64' }, '缺必需平台')
  })

  test('🔴 缺另一个必需平台 macos-arm64（只给 linux-x86_64）→ 同样抛错（两个方向都判，不是只查了一个）', async () => {
    await expectThrow('缺必需平台 macos-arm64', { dropPlatform: 'macos-arm64' }, '缺必需平台')
  })

  test('🔴 有非必需平台也救不了：manifest = macos-arm64 + linux-aarch64（缺 linux-x86_64）→ 照样抛错', async () => {
    await expectThrow('缺 linux-x86_64 但有 aarch64', { withAarch64: true, dropPlatform: 'linux-x86_64' }, '缺必需平台')
  })

  test('种子目录整个不存在 → 抛错（不是"没有种子就空着启动"）', async () => {
    rmSync(seedDir, { recursive: true, force: true })
    // 用数组装：TS 对"闭包里赋值的局部变量"会收窄成 never，读 .message 就报错。
    const errs: unknown[] = []
    await importEmbeddedSeedOnStartup(db, cfg()).catch((e) => errs.push(e))
    const err = errs[0] as Error | undefined
    console.log('原始事实: 无种子目录 →', err?.message?.slice(0, 160))
    // 🔴 这里**必须**是 `toBeDefined`，不能是 `not.toBeNull()`：`err` 的类型是
    // `Error | undefined`，而 `expect(undefined).not.toBeNull()` **会通过**（undefined !== null）。
    // 用后者的话，"种子目录不存在时静默返回、什么都不抛"这个回归**恰好会让这条用例变绿**
    // —— 也就是这条用例声称要防的那件事，它自己看不见。（同一形状的教训在**上面 expectThrow
    // 的注释里**写着、那处已经是 `toBeDefined`，这里却留着旧形态：同一个动作两处不一致。）
    // ⚠️ 2026-09-12 实测确认过它真的瞎：把 `importEmbeddedSeedOnStartup` 的 parse 失败分支
    // 改成静默 `return`（= 这条用例要防的回归），**只有 `not.toBeNull()` 的版本变绿**。
    expect(err, '种子目录不存在时必须抛错，不能静默当空跑').toBeDefined()
    // 判据与其他"读不到 manifest"的用例统一：由 parse 那道守卫抛，而不是别的什么错
    expect(String(err?.message), '应当是"读不到/解析不了 manifest"那道守卫抛的').toContain('读不到/解析不了')
    expect(counts(), '失败时不该留下半个世界的状态').toEqual({ releases: 0, assets: 0, meta: 0 })
  })
})
