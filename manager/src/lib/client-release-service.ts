// manager/src/lib/client-release-service.ts
//
// CLI release 的**状态机与查询**（docs/design/24 §5.1/§5.2/§5.3）。字节层在
// client-release-store.ts，这一层只碰 DB 行 + 调用字节层，**两组路由（release key 的
// /v1/admin/* 与 session admin 的 /api/*）共用这里的同一批函数**。
//
// 【先讲意图】这一层要保证的是"一个版本在什么条件下才算可以被装上生产机"。它把三件容易
// 各自漂移的事收在一处：
//   ① 状态转换的合法性（uploading→staged→published→yanked，以及 yanked→published 这条
//      **单独的** restore 边）——两组入口若各写一份，两份迟早在一处忘了判某个前置状态；
//   ② `origin` 只能由**代码路径**决定，永不由请求决定（§5.1）；
//   ③ 启动期种子导入的三分支判据（§5.3），其中"全部版本被 yank 后重启不能再种一次"
//      这条靠的是 `client_release_store_meta` 那一行，而不是 published 计数。
//
// 🔴 **事务边界**：只有 DB 那几行进 SQLite 事务，且一律 `behavior:'immediate'`（与
// model-bridge.ts 同一条理由——deferred 事务下"两个都先读到没有这一行、再都去写"的窗口
// 真实存在，而这里的 CAS 恰恰依赖"读→写"之间没有别人）。**文件操作全程不在事务里**
// （§5.2 第 3 步）：事务回滚不会把已经 link 出去的文件收回来，所以每条失败路径都显式
// 删自己那份 orphan，且只删自己路径下的（作用域限定保证那是安全的，见 store 文件头 ①）。

import { and, eq } from 'drizzle-orm'
import { readFileSync } from 'node:fs'
import { createHash } from 'node:crypto'
import { dirname, join } from 'node:path'
import type { Db } from '../db/client.ts'
import { clientReleaseAssets, clientReleases, clientReleaseStoreMeta } from '../db/schema.ts'
import type { Config } from './config.ts'
import { ApiError } from './errors.ts'
import { now } from './time.ts'
import {
  KNOWN_CLIENT_RELEASE_PLATFORMS,
  REQUIRED_CLIENT_RELEASE_PLATFORMS,
  assetRelPath,
  clientReleaseLimits,
  clientReleasesRoot,
  commitIncoming,
  compareVersions,
  seedFileAbs,
  isClientReleasePlatform,
  releaseAbsPath,
  removeQuiet,
  seedManifest,
  stageIncoming,
  type ClientReleasePlatform,
  type SeedManifest,
} from './client-release-store.ts'

/** release 行 + 它的 asset 行，一次读全（下载与状态判定都要成对看）。 */
export interface ReleaseRecord {
  version: string
  state: 'uploading' | 'staged' | 'published' | 'yanked'
  origin: 'embedded-seed' | 'ci'
  commitSha: string | null
  pipelineId: string | null
  createdAt: number
  publishedAt: number | null
  activatedBy: string | null
  assets: { platform: ClientReleasePlatform; sha256: string; sizeBytes: number; storagePath: string }[]
}

function readRelease(db: Db, version: string): ReleaseRecord | null {
  const row = db.select().from(clientReleases).where(eq(clientReleases.version, version)).get()
  if (!row) return null
  const assets = db.select().from(clientReleaseAssets).where(eq(clientReleaseAssets.version, version)).all()
  return { ...row, assets: assets.map((a) => ({ platform: a.platform, sha256: a.sha256, sizeBytes: a.sizeBytes, storagePath: a.storagePath })) }
}

/**
 * 当前 `latest`：**published 里 version 语义最大的一条**（24 §5.1——latest 不是字段，是查询）。
 * 用 compareVersions 而不是字符串排序：`0.10.0` 字符串序小于 `0.9.0`，一旦被当成 latest 判据，
 * 全公司在 0.9.x 上停住，且没有任何东西会响（这是 §68 那一族：错了但什么都不响）。
 */
export function latestPublished(db: Db): ReleaseRecord | null {
  const rows = db.select().from(clientReleases).where(eq(clientReleases.state, 'published')).all()
  if (rows.length === 0) return null
  // 🔴 用 compareVersions，不能用字符串序：`'0.10.0' < '0.9.0'` 按字典序成立 ⇒ latest 会安静地
  // 停在 0.9.0，而这是全公司 `forge update` 的默认落点，且没有任何东西会响（§68）。
  let top = rows[0]!
  for (const r of rows) if (compareVersions(r.version, top.version) > 0) top = r
  return readRelease(db, top.version)
}

/** 管理页列表（含 staged/uploading/yanked，latest 的可见性规则不适用于"给人看全貌"）。 */
export function listReleases(db: Db): ReleaseRecord[] {
  return db
    .select()
    .from(clientReleases)
    .all()
    // 管理页与公开端点保持同一语义版本口径；compareVersions 是唯一版本比较实现。
    .sort((a, b) => compareVersions(b.version, a.version) || b.createdAt - a.createdAt)
    .map((r) => readRelease(db, r.version)!)
}

// ─────────────────────────────────────────────
// PUT（§5.2 第一步：首次插 uploading 行 + 文件先比较再决定碰不碰最终路径）
// ─────────────────────────────────────────────

export interface PutAssetInput {
  version: string
  platform: string
  body: ReadableStream<Uint8Array> | null
  /** 审计用（24 §6.5），不进 origin 判定。 */
  commitSha?: string
  pipelineId?: string
}

export type PutAssetResult =
  | { kind: 'created'; platform: ClientReleasePlatform; sha256: string; sizeBytes: number; state: ReleaseRecord['state'] }
  | { kind: 'idempotent'; platform: ClientReleasePlatform; sha256: string; sizeBytes: number; state: ReleaseRecord['state'] }
  | { kind: 'conflict'; existingSha256: string; incomingSha256: string }

/** 给成功/幂等两支补上"这个版本现在整体是什么状态"，让调用方不用自己去查表。 */
function withReleaseState(db: Db, r: { kind: 'created' | 'idempotent'; platform: ClientReleasePlatform; sha256: string; sizeBytes: number }, version: string): PutAssetResult {
  const row = db.select().from(clientReleases).where(eq(clientReleases.version, version)).get()
  return { ...r, state: row?.state ?? 'uploading' }
}

/**
 * 一次平台级 PUT。**顺序即正确性**，见 client-release-store.ts 文件头：
 *
 *   1. 短事务保证 parent release 行存在（首次即 `state=uploading`，`origin` **固定写死 'ci'**）
 *      ——FK 要求 parent 先存在，这一步不能推迟到 finalize（§5.2）。
 *   2. body → 同目录唯一 `.incoming`，边写边算 sha256/size、校验 gzip magic、卡上限。**不碰最终路径**。
 *   3. 查 `(version, platform)` 是否已有 asset 行：相同 hash → 幂等成功且**不碰最终路径**
 *      （即使此时文件恰好缺失也不在这里补——补了就等于让 PUT 变成一条能悄悄修复损坏的路径，
 *      而 §5.3 要的是损坏必须由下载端的 503 响亮暴露出来）；不同 hash → 409 且不碰最终路径。
 *   4. 没有 → `link` 到内容寻址最终路径（已存在则 EEXIST=同字节，无覆盖）→ 事务内插 asset 行。
 *   5. 插冲突（真并发下另一路先到）→ 回读赢家：同 hash 算幂等成功；不同 hash 则 409，
 *      **并删掉自己那份 orphan**（路径由自己的 hash 决定、且限定在 (version,platform) 内，
 *      必然无人引用，所以直接删是安全的）。
 */
export async function putClientReleaseAsset(db: Db, config: Config, input: PutAssetInput): Promise<PutAssetResult> {
  const root = clientReleasesRoot(config)
  if (!root) throw new ApiError('CLIENT_RELEASE_STORAGE_UNCONFIGURED', '未配置 FORGE_CLIENT_RELEASES_DIR')
  if (!isClientReleasePlatform(input.platform)) {
    // 白名单是 KNOWN：PUT 是"往系统里放一个新平台的包"的入口，CI 要能推 linux-aarch64。
    throw new ApiError('UNSUPPORTED_CLIENT_PLATFORM', `不支持的 CLI 平台: ${input.platform}（可选: ${KNOWN_CLIENT_RELEASE_PLATFORMS.join(', ')}）`)
  }
  const platform = input.platform

  // ① parent 行。⚠️ 这里**只**在缺失时插 uploading；已存在时（第二平台 / 重试）什么都不改，
  // 尤其不能把 published/staged 打回 uploading——那会让已发布的版本瞬间从 latest 消失。
  const parent = db.transaction((tx) => {
      const existed = tx.select().from(clientReleases).where(eq(clientReleases.version, input.version)).get()
      if (existed) return existed.state
      tx.insert(clientReleases)
        .values({
          version: input.version,
          state: 'uploading',
          // 🔴 服务端写死。请求体/参数/query 里出现任何形式的 origin 都到不了这里——
          // 这一段代码根本没有读请求里的 origin 这个动作（§5.1）。
          origin: 'ci',
          commitSha: input.commitSha ?? null,
          pipelineId: input.pipelineId ?? null,
          createdAt: now(),
          publishedAt: null,
          activatedBy: null,
        })
        .run()
      return 'uploading' as const
    }, { behavior: 'immediate' })

  // ② 文件先进 .incoming，不碰最终路径。
  const staged = await stageIncoming(root, input.version, platform, input.body, clientReleaseLimits(config).maxBytes)
  if (staged.kind === 'too_large') {
    throw new ApiError('TOO_LARGE', `CLI release 单份超过 ${staged.limitBytes} 字节上限`)
  }
  if (staged.kind === 'empty') throw new ApiError('INVALID_BODY', '请求体为空')
  if (staged.kind === 'not_gzip') throw new ApiError('INVALID_BODY', '请求体不是合法 gzip（缺 1f 8b magic）')

  // ③ 先比较，再决定碰不碰最终路径——这一步反过来就是"先覆盖已发布文件、检测到冲突才报 409"。
  const existing = db
    .select()
    .from(clientReleaseAssets)
    .where(and(eq(clientReleaseAssets.version, input.version), eq(clientReleaseAssets.platform, platform)))
    .get()
  if (existing) {
    await removeQuiet(staged.incomingAbs)
    if (existing.sha256 === staged.sha256) {
      return withReleaseState(db, { kind: 'idempotent', platform, sha256: existing.sha256, sizeBytes: existing.sizeBytes }, input.version)
    }
    return { kind: 'conflict', existingSha256: existing.sha256, incomingSha256: staged.sha256 }
  }

  // ④ 真正的首次上传。
  await commitIncoming(staged.incomingAbs, staged.finalAbs)
  try {
    const inserted = db.transaction((tx) => {
        const clash = tx
          .select()
          .from(clientReleaseAssets)
          .where(and(eq(clientReleaseAssets.version, input.version), eq(clientReleaseAssets.platform, platform)))
          .get()
        if (clash) return clash
        tx.insert(clientReleaseAssets)
          .values({
            version: input.version,
            platform,
            sha256: staged.sha256,
            sizeBytes: staged.sizeBytes,
            storagePath: staged.relPath,
          })
          .run()
        return null
      }, { behavior: 'immediate' })

    if (inserted) {
      // ⑤ 并发输家。
      if (inserted.sha256 === staged.sha256) {
        // 同 hash ⇒ 同路径 ⇒ 我们 link 的就是赢家引用的那一份，不能删，也不算错误。
        return withReleaseState(db, { kind: 'idempotent', platform, sha256: inserted.sha256, sizeBytes: inserted.sizeBytes }, input.version)
      }
      await removeQuiet(staged.finalAbs) // 路径含我们自己的 hash，除我们之外无人引用（store 文件头 ①）
      return { kind: 'conflict', existingSha256: inserted.sha256, incomingSha256: staged.sha256 }
    }
  } catch (err) {
    // DB 插不进去（FK/IO）时把刚 link 的文件删掉，不留无人引用的 orphan。
    await removeQuiet(staged.finalAbs)
    throw err
  }
  void parent // parent 状态只用于"复用了已有行"这件事可见，不参与判定
  return withReleaseState(db, { kind: 'created', platform, sha256: staged.sha256, sizeBytes: staged.sizeBytes }, input.version)
}

// ─────────────────────────────────────────────
// 状态转换（§5.2 后半）
// ─────────────────────────────────────────────

/**
 * uploading → staged。**`REQUIRED` 那几个平台的 asset 必须都齐**——只有一个平台成功时
 * finalize 直接失败并停在 uploading（24 §5.2："不能被误当成半成品也算数"）。
 * 对已 staged/published 的重复调用是幂等成功（CI 会重跑同一个 tag 的 pipeline）。
 * 对 yanked 拒绝：撤销一个已下线的版本必须是显式的 restore，不是"再 finalize 一次"。
 *
 * 🔴 判据是 `REQUIRED_CLIENT_RELEASE_PLATFORMS` 而**不是** `KNOWN`：`linux-aarch64` 现在只在
 * KNOWN 里 ⇒ 一条只有两个平台的历史 release（v0.14.x 及以前全部是这一形态）在这里完全合法。
 * 换成 KNOWN 的后果不是"报错"，是**所有历史版本都发不出去**。
 */
export function finalizeClientRelease(db: Db, version: string): ReleaseRecord {
  return db.transaction((tx) => {
    const row = tx.select().from(clientReleases).where(eq(clientReleases.version, version)).get()
    if (!row) throw new ApiError('NOT_FOUND', `client release ${version} 不存在`)
    if (row.state === 'yanked') throw new ApiError('RELEASE_WRONG_STATE', `release ${version} 已 yanked，finalize 不会把它放回发布流（那需要显式 restore）`)
    const assets = tx.select().from(clientReleaseAssets).where(eq(clientReleaseAssets.version, version)).all()
    const have = new Set(assets.map((a) => a.platform))
    const missing = REQUIRED_CLIENT_RELEASE_PLATFORMS.filter((p) => !have.has(p))
    if (missing.length > 0) {
      throw new ApiError('RELEASE_INCOMPLETE', `release ${version} 还缺平台: ${missing.join(', ')}（停在 uploading）`)
    }
    if (row.state === 'uploading') {
      tx.update(clientReleases).set({ state: 'staged' }).where(eq(clientReleases.version, version)).run()
    }
    const after = tx.select().from(clientReleases).where(eq(clientReleases.version, version)).get()!
    const afterAssets = tx.select().from(clientReleaseAssets).where(eq(clientReleaseAssets.version, version)).all()
    return { ...after, assets: afterAssets.map((a) => ({ platform: a.platform, sha256: a.sha256, sizeBytes: a.sizeBytes, storagePath: a.storagePath })) }
  }, { behavior: 'immediate' })
}

/**
 * 把一次状态转换的**共享内核**：activate（staged→published）与 restore（yanked→published）
 * 都走它，只有"允许从哪个 state 进来"不同。
 *
 * 【为什么要抽这一个函数而不是两份写法】24 §6.4 的 release key、session admin 与默认自动的
 * CI activate job 最终都调同一个内部函数；这里连 activate/restore 也共用一个内核，因为 CAS 那段
 * （读当前 latest → 比对期望值 → 写）是本次改造里最容易被复制粘贴走样
 * 的一段：少一句 where、或者把"期望值"读成"转换前的状态"，都不会报错，只会让两个人同时
 * 点发布时后一个静默覆盖前一个。
 */
function publishTransition(
  tx: Parameters<Parameters<Db['transaction']>[0]>[0],
  opts: { version: string; fromStates: ('staged' | 'yanked')[]; expectedCurrentVersion: string | null; actor: string },
): ReleaseRecord {
  const { version, fromStates, expectedCurrentVersion, actor } = opts
  const row = tx.select().from(clientReleases).where(eq(clientReleases.version, version)).get()
  if (!row) throw new ApiError('NOT_FOUND', `client release ${version} 不存在`)
  if (!(fromStates as string[]).includes(row.state)) {
    // 明确指向该走哪条边，而不是只说"状态不对"：对 yanked 调 activate 的人，下一步动作
    // 是改调 restore（§10 专门有一条测这个，两个端点不能互换）。
    throw new ApiError(
      'RELEASE_WRONG_STATE',
      `release ${version} 当前是 ${row.state}，本端点只接受从 ${fromStates.join('/')} 进入 published` +
        (row.state === 'yanked' ? '（把一个已 yanked 的版本放回去请用 restore）' : '') +
        (row.state === 'uploading' ? '（先补齐必需平台再 finalize）' : ''),
    )
  }
  // asset 齐全性在 publish 这一关**再查一次**：staged 是由 finalize 设的，但
  // 一个绕过 finalize 直接改库的路径（或将来加的迁移）不该能让半成品变 latest。
  // 成本是一句 SELECT，收益是把"半成品永远进不了 latest"从流程约束升级为不变量。
  // 🔴 判据同样必须是 `REQUIRED`（与 finalize 一致）：这里若用 KNOWN，activate/restore
  // 会把上面那关已经放行的两平台历史版本**重新拦下来**，而 finalize 那边看起来一切正常。
  const assets = tx.select().from(clientReleaseAssets).where(eq(clientReleaseAssets.version, version)).all()
  const have = new Set(assets.map((a) => a.platform))
  const missing = REQUIRED_CLIENT_RELEASE_PLATFORMS.filter((p) => !have.has(p))
  if (missing.length > 0) throw new ApiError('RELEASE_INCOMPLETE', `release ${version} 缺平台 ${missing.join(', ')}，不能发布`)

  // CAS：expectedCurrentVersion 是"调用方以为当前 latest 是哪个"（没有 published 时为 null）。
  // 🔴 语义最大的那条要用 compareVersions，**不能用字符串排序**：`'0.10.0' < '0.9.0'` 按
  // 字典序成立，于是"当前 latest"会被算成 0.9.0，一次本该成功的 CAS 报 409、而本该报 409 的
  // 却通过——两个方向都是静默的。
  const published = tx.select().from(clientReleases).where(eq(clientReleases.state, 'published')).all()
  let actualLatest: string | null = null
  for (const p of published) {
    if (actualLatest === null || compareVersions(p.version, actualLatest) > 0) actualLatest = p.version
  }
  if (actualLatest !== expectedCurrentVersion) {
    throw new ApiError(
      'RELEASE_CAS_CONFLICT',
      `当前 published 的 latest 是 ${actualLatest ?? '(无)'}，不是请求里声明的 ${expectedCurrentVersion ?? '(无)'}；` +
        '有人在你读之后已经发布/下线了版本。重新查一次 latest 再决定是否还要发布。',
    )
  }

  const t = now()
  tx.update(clientReleases)
    .set({ state: 'published', publishedAt: t, activatedBy: actor })
    .where(eq(clientReleases.version, version))
    .run()
  const after = tx.select().from(clientReleases).where(eq(clientReleases.version, version)).get()!
  const afterAssets = tx.select().from(clientReleaseAssets).where(eq(clientReleaseAssets.version, version)).all()
  return { ...after, assets: afterAssets.map((a) => ({ platform: a.platform, sha256: a.sha256, sizeBytes: a.sizeBytes, storagePath: a.storagePath })) }
}

/** staged → published（默认由 CI activate job 自动触发；管理页/运维手动入口仍可用，24 §6.4）。 */
export function activateClientRelease(db: Db, version: string, expectedCurrentVersion: string | null, actor: string): ReleaseRecord {
  return db.transaction((tx) => publishTransition(tx, { version, fromStates: ['staged'], expectedCurrentVersion, actor }), {
    behavior: 'immediate',
  })
}

/** yanked → published。**与 activate 是两条不同的边，不共用端点**（§5.2）。 */
export function restoreClientRelease(db: Db, version: string, expectedCurrentVersion: string | null, actor: string): ReleaseRecord {
  return db.transaction((tx) => publishTransition(tx, { version, fromStates: ['yanked'], expectedCurrentVersion, actor }), {
    behavior: 'immediate',
  })
}

/**
 * published → yanked。只改状态、**不删文件**（24 §5.2 末：为将来人工取证/装回留退路）。
 * yank 之后 latest 自动回落到剩余 published 里语义最大的一条——不需要"重新发布旧版本"。
 * 不带 CAS：下线坏版本是"现在就要生效"的动作，让它在别人刚发布之后失败反而是反效果。
 */
export function yankClientRelease(db: Db, version: string, actor: string): ReleaseRecord {
  return db.transaction((tx) => {
    const row = tx.select().from(clientReleases).where(eq(clientReleases.version, version)).get()
    if (!row) throw new ApiError('NOT_FOUND', `client release ${version} 不存在`)
    if (row.state !== 'published') {
      throw new ApiError('RELEASE_WRONG_STATE', `release ${version} 当前是 ${row.state}，只有 published 可以被 yank（未发布的版本本来就不在 latest 里）`)
    }
    tx.update(clientReleases).set({ state: 'yanked', activatedBy: actor }).where(eq(clientReleases.version, version)).run()
    const after = tx.select().from(clientReleases).where(eq(clientReleases.version, version)).get()!
    const assets = tx.select().from(clientReleaseAssets).where(eq(clientReleaseAssets.version, version)).all()
    return { ...after, assets: assets.map((a) => ({ platform: a.platform, sha256: a.sha256, sizeBytes: a.sizeBytes, storagePath: a.storagePath })) }
  }, { behavior: 'immediate' })
}

// ─────────────────────────────────────────────
// 下载可见性（§5.1 那两条分开规则的实现处）
// ─────────────────────────────────────────────

export interface DownloadTarget {
  version: string
  platform: ClientReleasePlatform
  sha256: string
  sizeBytes: number
  storagePath: string
}

/**
 * 取一个可下载的 asset。`allowStates` 由调用方按端点给：
 *   - `latest` 别名 → 只 ['published']
 *   - 精确版本      → ['staged','published','yanked']（§5.1：前者严格、后者宽松，不冲突）
 * uploading **一律拒绝**——半成品，asset 可能还不全、hash 还没落定。
 */
export function resolveDownloadTarget(db: Db, version: string, platform: string, allowStates: string[]): DownloadTarget | null {
  if (!isClientReleasePlatform(platform)) {
    // 白名单是 KNOWN：下载端点的判据是"系统认不认识这个平台"，与"齐不齐"无关——
    // 用 REQUIRED 会让 linux-aarch64 的包明明在库里却下不动。
    throw new ApiError('UNSUPPORTED_CLIENT_PLATFORM', `不支持的 CLI 平台: ${platform}（可选: ${KNOWN_CLIENT_RELEASE_PLATFORMS.join(', ')}）`)
  }
  const rec = readRelease(db, version)
  if (!rec) return null
  if (!allowStates.includes(rec.state)) {
    throw new ApiError(
      'RELEASE_WRONG_STATE',
      `release ${version} 当前 state=${rec.state}，本端点只允许 ${allowStates.join('/')}（latest 别名只认 published，精确版本对 uploading 也拒绝）`,
    )
  }
  const asset = rec.assets.find((a) => a.platform === platform)
  if (!asset) throw new ApiError('RELEASE_INCOMPLETE', `release ${version} 没有 ${platform} 这个平台的 asset`)
  return { version, platform, sha256: asset.sha256, sizeBytes: asset.sizeBytes, storagePath: asset.storagePath }
}

// ─────────────────────────────────────────────
// 启动期种子导入（§5.3）
// ─────────────────────────────────────────────

export type SeedImportResult =
  | { kind: 'skipped_storage_unconfigured' }
  | { kind: 'skipped_already_initialized'; initializedAt: number; seedVersion: string | null }
  | { kind: 'imported'; version: string }
  | { kind: 'no_seed_needed' }

/**
 * 三分支判据。🔴 **判据是"meta 有没有行"，不是"有没有 published 行"**——后者被 §三
 * 记为已推翻（唯一版本被 yank 后 published 计数同样为 0，重启会把刚撤下的版本自动复活）。
 * §10 有专门一条测这个，不是测"全新环境"这一种空表场景。
 *
 * **失败即抛**：调用方（index.ts）据此**不调用 `serve()`**、非零码退出（§5.3）。这里不
 *  catch、不打 warning——一个"调度可用但下载端点是坏的"半启用实例比一次响亮的启动失败更危险。
 */
export async function importEmbeddedSeedOnStartup(db: Db, config: Config): Promise<SeedImportResult> {
  const root = clientReleasesRoot(config)
  if (!root) return { kind: 'skipped_storage_unconfigured' }

  const meta = db.select().from(clientReleaseStoreMeta).get()
  if (meta) return { kind: 'skipped_already_initialized', initializedAt: meta.initializedAt, seedVersion: meta.seedVersion }

  const releaseCount = db.select().from(clientReleases).all().length
  const assetCount = db.select().from(clientReleaseAssets).all().length
  if (releaseCount > 0 || assetCount > 0) {
    // 分支 3：meta 没行但表里有数据 = 人为造成的不一致（比如手动删过 meta 没删数据）。
    // 拒绝猜测、不自动"修复"——任何一种"看起来合理"的自动行为都是在替人决定。
    throw new Error(
      `启动期种子导入被拒绝：client_release_store_meta 没有行，但 client_releases(${releaseCount}) / ` +
        `client_release_assets(${assetCount}) 已有数据。这是人为造成的不一致状态，manager 不自动修复。` +
        `要么把 meta 补回真实的那一行，要么把两张表和存储文件一起清空当作全新环境。`,
    )
  }

  const seedDir = config.clientReleasesSeedDir ?? '/app/client-releases-seed'
  let manifest: SeedManifest
  try {
    manifest = seedManifest.parse(JSON.parse(readFileSync(join(seedDir, 'manifest.json'), 'utf8')))
  } catch (err) {
    throw new Error(
      `启动期种子导入失败：读不到/解析不了 ${join(seedDir, 'manifest.json')}` +
        `（FORGE_CLIENT_RELEASES_DIR=${root} 已配置，但镜像里的种子缺失或格式不合）。` +
        `按 docs/design/24 §5.3/§5.5，manager 拒绝带病启动——"忘了带种子"与"这个功能还没做完` +
        `在用户眼里长一样"正是种子要解决的问题，所以这里不降级。原因: ${err instanceof Error ? err.message : String(err)}\n` +
        `  两种合法的出路，选一种：\n` +
        `  ① 本地/自建镜像没有种子（Dockerfile 里 mkdir -p client-releases 出来的空目录就是这种）` +
        `⇒ 不要配 FORGE_CLIENT_RELEASES_DIR：CLI 分发整体关闭，端点回 503，其余功能不受影响。\n` +
        `  ② 真的要开这个功能 ⇒ 镜像里必须有 package-client-release 产出的 manifest.json + 两份 .gz。`,
      { cause: err },
    )
  }

  // 🔴 **必需平台齐全性：必须在【任何写入之前】，而且必须在这条路径上真的会触发。**
  //
  // 【为什么这里非查不可】下面那个事务里 `state` 写死 `'published'`——**这条路径是唯一一条
  // 不经过 finalize 就能把 release 变成 published 的路**。于是 finalize / publishTransition
  // 里那两道 `REQUIRED` 齐全性检查在种子上**一次都不跑**。少了这一句，"给种子换一个平台集合"
  // 就能造出一条缺必需平台的 published release，而它当场就是 latest ⇒ 全公司 `forge update`
  // 拿到的就是它。这正是本仓库最怕的形状：错了，但什么都不响。
  //
  // 【为什么按**结果**判，而不是去断言 `seedManifest` 那边的 `.optional()` 集合 == KNOWN∖REQUIRED】
  // 后者是形状判据：`KNOWN` 一改它就跟着变，将来加第四个平台时同样会漂。按"manifest 声明的
  // 平台里，必需的那几个缺没缺"判，则**不管 `.optional()` 写成什么样，坏结果都出不来**。
  //
  // 【为什么放在这一支而不是函数最开头】上面"meta 已有行"与"表里有数据"两支已经返回或抛错，
  // 走到这里才真的会导入。一个已经初始化过的实例，即使镜像里的 manifest 坏了也不该被这件事
  // 拦住——它根本不会导入，拦它只是把"镜像里的种子文件不对"升级成"这台 manager 起不来"。
  //
  // ⚠️ `Object.keys` 拿到的是 **manifest 里真的出现的键**（zod 对缺失的 `.optional()` 键不会
  // 补一个 `undefined` 出来），所以它跟人打开 manifest.json 看到的东西一致。
  const declaredPlatforms = new Set(Object.keys(manifest.platforms))
  const missingRequired = REQUIRED_CLIENT_RELEASE_PLATFORMS.filter((p) => !declaredPlatforms.has(p))
  if (missingRequired.length > 0) {
    throw new Error(
      `启动期种子导入失败：manifest 缺必需平台 ${missingRequired.join(', ')}` +
        `（它声明的平台有：${declaredPlatforms.size > 0 ? [...declaredPlatforms].join(', ') : '(一个都没有)'}）。` +
        `必需平台是 ${REQUIRED_CLIENT_RELEASE_PLATFORMS.join(', ')}` +
        `（manager/src/lib/client-release-store.ts 的 REQUIRED_CLIENT_RELEASE_PLATFORMS）。` +
        `一个版本必须它们全齐才算可用版本，而**种子导入不经过 finalize**，那两道检查在这条路上不跑，` +
        `所以必须在这里拦。按 docs/design/24 §5.3/§5.5，manager 拒绝带病启动（不 serve()、非零码退出）。\n` +
        `  常见原因两种：① CI 的 package-client-release 少打了一份 .gz / 漏了一个平台键；` +
        `② 刚把某个平台提进 REQUIRED，而那个 tag 的镜像里还没有它的包。`,
    )
  }

  // 分支 2a：先把两份 .gz 各自原子落盘并**重新流式计算 hash 与 manifest 比对**，
  // 全部门过了才开事务写 DB。文件与 DB 不可能同事务（§三 第四条推翻），所以顺序是
  // 文件→DB，且 DB 那一步是原子的。
  const written: { platform: ClientReleasePlatform; sha256: string; sizeBytes: number; relPath: string }[] = []
  // 遍历 `KNOWN` 而不是 `REQUIRED`：种子要能把**系统认识的每一个**平台都落盘入库
  // （aarch64 的包必须能被装，见上面两块集合的分工）。用 REQUIRED 的后果是
  // "aarch64 进了 manifest 却被静默丢掉"——没有任何东西会响。
  for (const platform of KNOWN_CLIENT_RELEASE_PLATFORMS) {
    const entry = manifest.platforms[platform]
    // 🔴 老 manifest（v0.14.x 及以前）里没有 `linux-aarch64` 这个键 ⇒ **跳过，不是错误**。
    // 上面那道检查之后，这里能 `continue` 的**只可能是非必需平台**（必需平台缺一个就已经抛了），
    // 所以"老镜像起不来"与"缺必需平台照样发布"这两件坏事各有各的守卫、互不掩盖。
    // 少了这一句，`entry.file` 会在启动路径上抛 TypeError，而它长得像"种子损坏"——
    // 于是"给一个新平台"会退化成"所有老镜像起不来"。
    if (!entry) continue
    const srcAbs = seedFileAbs(seedDir, entry.file)
    let buf: Buffer
    try {
      buf = readFileSync(srcAbs)
    } catch (err) {
      throw new Error(`启动期种子导入失败：manifest 声明的 ${srcAbs} 读不到（${err instanceof Error ? err.message : String(err)}）`, { cause: err })
    }
    const sha256 = createHash('sha256').update(buf).digest('hex')
    if (sha256 !== entry.sha256) {
      throw new Error(`启动期种子导入失败：${entry.file} 重算 sha256=${sha256} 与 manifest 声明的 ${entry.sha256} 不一致（种子在镜像里已损坏）`)
    }
    if (buf.byteLength !== entry.sizeBytes) {
      throw new Error(`启动期种子导入失败：${entry.file} 实际 ${buf.byteLength} 字节，manifest 声明 ${entry.sizeBytes}`)
    }
    if (buf.byteLength < 2 || buf[0] !== 0x1f || buf[1] !== 0x8b) {
      throw new Error(`启动期种子导入失败：${entry.file} 不是 gzip（缺 1f 8b magic）`)
    }
    const relPath = assetRelPath(manifest.version, platform, sha256)
    const finalAbs = releaseAbsPath(root, relPath)
    // 与 PUT 同一条规则、同一套路径：tmp → link。种子也走一次"绝不覆盖"，
    // 不另开一套（§5.2 末："5.3 启动期种子导入落盘时的最终路径也统一用这同一套规则"）。
    // 🔴 tmp 必须写在**最终目录里**（同目录才能 link/rename 原子生效），所以要先 mkdir：
    // 全新环境的 `objects/<v>/<p>/` 此刻还不存在，直接 writeFile 会 ENOENT
    // （第一版就是在这里炸的，而它炸在"冷启动第一次真部署"这条最不该炸的路径上）。
    const tmpAbs = `${finalAbs}.seed-${process.pid}.tmp`
    const { mkdir: mkdirP, writeFile } = await import('node:fs/promises')
    await mkdirP(dirname(finalAbs), { recursive: true })
    await writeFile(tmpAbs, buf)
    await commitIncoming(tmpAbs, finalAbs)
    written.push({ platform, sha256, sizeBytes: entry.sizeBytes, relPath })
  }

  const imported = db.transaction((tx) => {
      // 分支 2b：事务内**再检查一次**（§5.3 明写防未来多实例竞态；当前单实例撞不上，
      // 但这层检查便宜，值得留）。
      if (tx.select().from(clientReleaseStoreMeta).get()) {
        return false
      }
      if (tx.select().from(clientReleases).all().length > 0 || tx.select().from(clientReleaseAssets).all().length > 0) {
        return false
      }
      const t = now()
      tx.insert(clientReleases)
        .values({
          version: manifest.version,
          state: 'published',
          origin: 'embedded-seed', // 🔴 这条路径写死；外部 PUT 那条路径写死 'ci'（§5.1）
          commitSha: manifest.commitSha ?? null,
          pipelineId: manifest.pipelineId ?? null,
          createdAt: t,
          publishedAt: t,
          activatedBy: 'embedded-seed',
        })
        .run()
      for (const w of written) {
        tx.insert(clientReleaseAssets)
          .values({ version: manifest.version, platform: w.platform, sha256: w.sha256, sizeBytes: w.sizeBytes, storagePath: w.relPath })
          .run()
      }
      tx.insert(clientReleaseStoreMeta).values({ id: 1, initializedAt: t, seedVersion: manifest.version, seedSource: 'embedded-seed' }).run()
      return true
    }, { behavior: 'immediate' })

  if (!imported) return { kind: 'no_seed_needed' }
  console.log(
    `[manager] 启动期已导入镜像内置 CLI 种子：version=${manifest.version} origin=embedded-seed ` +
      `平台=${written.map((w) => `${w.platform}@${w.sizeBytes}B`).join(', ')}（此后 meta 有行，永不重复导入；` +
      `GET /v1/client/latest 会带 origin=embedded-seed，见 docs/design/24 §5.3）`,
  )
  return { kind: 'imported', version: manifest.version }
}

/** 管理页要用：这个 manager 有没有做过启动期种子导入（与"当前 latest 是不是种子"无关）。 */
export function clientReleaseStoreMetaExists(db: Db): boolean {
  return db.select().from(clientReleaseStoreMeta).get() !== undefined
}
