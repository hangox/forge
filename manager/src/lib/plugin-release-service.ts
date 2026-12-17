// manager/src/lib/plugin-release-service.ts
//
// 远端插件中心的状态机与查询服务（docs/design/47 §3.2 / §3.3）：
//   - 与 client-release-service.ts 保持同构的状态流转（uploading -> staged -> published -> yanked，
//     及独立 restore: yanked -> published + expectedCurrentVersion CAS 乐观锁）；
//   - 版本规范化与排序唯一走 requireCanonicalVersion / compareVersions，严禁字符串字典序；
//   - SQLite 事务一律使用 `{ behavior: 'immediate' }`，文件 link/unlink 全程置于事务外；
//   - 插件支持全平台发布也支持按特定平台独立发布（如单平台本地验收），因此 finalize / activate / restore
//     要求至少已上传 1 个合法平台 asset（`assets.length >= 1`）。

import { and, eq } from 'drizzle-orm'
import type { Db } from '../db/client.ts'
import { pluginReleaseAssets, pluginReleases } from '../db/schema.ts'
import type { Config } from './config.ts'
import { ApiError } from './errors.ts'
import { now } from './time.ts'
import {
  commitIncoming,
  compareVersions,
  isClientReleasePlatform,
  KNOWN_CLIENT_RELEASE_PLATFORMS,
  pluginReleaseLimits,
  pluginReleasesRoot,
  removeQuiet,
  requireValidPluginName,
  stagePluginIncoming,
  type ClientReleasePlatform,
} from './plugin-release-store.ts'

export interface PluginReleaseRecord {
  name: string
  version: string
  state: 'uploading' | 'staged' | 'published' | 'yanked'
  origin: 'ci'
  commitSha: string | null
  pipelineId: string | null
  createdAt: number
  publishedAt: number | null
  activatedBy: string | null
  assets: { platform: ClientReleasePlatform; sha256: string; sizeBytes: number; storagePath: string }[]
}

function readPluginRelease(db: Db, name: string, version: string): PluginReleaseRecord | null {
  const row = db
    .select()
    .from(pluginReleases)
    .where(and(eq(pluginReleases.name, name), eq(pluginReleases.version, version)))
    .get()
  if (!row) return null
  const assets = db
    .select()
    .from(pluginReleaseAssets)
    .where(and(eq(pluginReleaseAssets.name, name), eq(pluginReleaseAssets.version, version)))
    .all()
  return {
    ...row,
    assets: assets.map((a) => ({
      platform: a.platform,
      sha256: a.sha256,
      sizeBytes: a.sizeBytes,
      storagePath: a.storagePath,
    })),
  }
}

/**
 * 公开查询某个插件的精确版本元数据（允许 staged / published / yanked；uploading 拒绝）。
 */
export function getPublicPluginRelease(db: Db, rawName: string, version: string): PluginReleaseRecord {
  const name = requireValidPluginName(rawName)
  const rec = readPluginRelease(db, name, version)
  if (!rec) {
    throw new ApiError('NOT_FOUND', `插件 ${name}@${version} 不存在`)
  }
  if (rec.state === 'uploading') {
    throw new ApiError(
      'RELEASE_WRONG_STATE',
      `插件 ${name}@${version} 当前 state=uploading（尚未 finalize），不可对外读取或下载`,
    )
  }
  return rec
}

/**
 * 查询插件当前 latest：published 状态中经 compareVersions 语义比较最大的一条。
 */
export function latestPublishedPlugin(db: Db, rawName: string): PluginReleaseRecord | null {
  const name = requireValidPluginName(rawName)
  const rows = db
    .select()
    .from(pluginReleases)
    .where(and(eq(pluginReleases.name, name), eq(pluginReleases.state, 'published')))
    .all()
  if (rows.length === 0) return null
  let top = rows[0]!
  for (const r of rows) {
    if (compareVersions(r.version, top.version) > 0) top = r
  }
  return readPluginRelease(db, name, top.version)
}

/** 管理页单插件全量版本列表（按 compareVersions 降序）。 */
export function listPluginReleasesForName(db: Db, rawName: string): PluginReleaseRecord[] {
  const name = requireValidPluginName(rawName)
  return db
    .select()
    .from(pluginReleases)
    .where(eq(pluginReleases.name, name))
    .all()
    .sort((a, b) => compareVersions(b.version, a.version) || b.createdAt - a.createdAt)
    .map((r) => readPluginRelease(db, name, r.version)!)
}

export interface PluginSummaryRecord {
  name: string
  latest: PluginReleaseRecord | null
  stagedCount: number
  totalCount: number
}

/** 管理页全部插件总览（按插件名字典序排列，各自内部 latest 仍走 compareVersions）。 */
export function listAllPluginSummaries(db: Db): PluginSummaryRecord[] {
  const rows = db.select().from(pluginReleases).all()
  const names = [...new Set(rows.map((r) => r.name))].sort()
  return names.map((name) => {
    const pluginRows = rows.filter((r) => r.name === name)
    return {
      name,
      latest: latestPublishedPlugin(db, name),
      stagedCount: pluginRows.filter((r) => r.state === 'staged').length,
      totalCount: pluginRows.length,
    }
  })
}

export interface PutPluginAssetInput {
  name: string
  version: string
  platform: string
  body: ReadableStream<Uint8Array> | null
  commitSha?: string
  pipelineId?: string
}

export type PutPluginAssetResult =
  | {
      kind: 'created'
      name: string
      platform: ClientReleasePlatform
      sha256: string
      sizeBytes: number
      state: PluginReleaseRecord['state']
    }
  | {
      kind: 'idempotent'
      name: string
      platform: ClientReleasePlatform
      sha256: string
      sizeBytes: number
      state: PluginReleaseRecord['state']
    }
  | { kind: 'conflict'; existingSha256: string; incomingSha256: string }

function withPluginReleaseState(
  db: Db,
  r: {
    kind: 'created' | 'idempotent'
    name: string
    platform: ClientReleasePlatform
    sha256: string
    sizeBytes: number
  },
  version: string,
): PutPluginAssetResult {
  const row = db
    .select()
    .from(pluginReleases)
    .where(and(eq(pluginReleases.name, r.name), eq(pluginReleases.version, version)))
    .get()
  return { ...r, state: row?.state ?? 'uploading' }
}

/**
 * 上传单个平台的插件 .gz 包：
 *   1. immediate 事务确保 (name, version) parent 行存在（origin 固定写死 'ci'）；
 *   2. 流式落入唯一 `.incoming`，校验 gzip magic、大小上限与 sha256；
 *   3. 事务外先核查既有 (name, version, platform)：同 sha256 幂等，异 sha256 409 且零覆盖；
 *   4. link+unlink 提交不可变路径后，immediate 事务插入 asset；并发撞车异 hash 时在事务外清理 orphan。
 */
export async function putPluginReleaseAsset(
  db: Db,
  config: Config,
  input: PutPluginAssetInput,
): Promise<PutPluginAssetResult> {
  const root = pluginReleasesRoot(config)
  if (!root) {
    throw new ApiError(
      'CLIENT_RELEASE_STORAGE_UNCONFIGURED',
      '未配置 FORGE_PLUGIN_RELEASES_DIR（且未配置 FORGE_CLIENT_RELEASES_DIR），插件分发存储已关闭',
    )
  }
  const name = requireValidPluginName(input.name)
  if (!isClientReleasePlatform(input.platform)) {
    throw new ApiError(
      'UNSUPPORTED_CLIENT_PLATFORM',
      `不支持的插件平台: ${input.platform}（可选: ${KNOWN_CLIENT_RELEASE_PLATFORMS.join(', ')}）`,
    )
  }
  const platform = input.platform

  db.transaction(
    (tx) => {
      const existed = tx
        .select()
        .from(pluginReleases)
        .where(and(eq(pluginReleases.name, name), eq(pluginReleases.version, input.version)))
        .get()
      if (existed) return existed.state
      tx.insert(pluginReleases)
        .values({
          name,
          version: input.version,
          state: 'uploading',
          origin: 'ci',
          commitSha: input.commitSha ?? null,
          pipelineId: input.pipelineId ?? null,
          createdAt: now(),
          publishedAt: null,
          activatedBy: null,
        })
        .run()
      return 'uploading' as const
    },
    { behavior: 'immediate' },
  )

  const staged = await stagePluginIncoming(
    root,
    name,
    input.version,
    platform,
    input.body,
    pluginReleaseLimits(config).maxBytes,
  )
  if (staged.kind === 'too_large') {
    throw new ApiError('TOO_LARGE', `插件 release 单份超过 ${staged.limitBytes} 字节上限`)
  }
  if (staged.kind === 'empty') throw new ApiError('INVALID_BODY', '请求体为空')
  if (staged.kind === 'not_gzip') throw new ApiError('INVALID_BODY', '请求体不是合法 gzip（缺 1f 8b magic）')

  const existing = db
    .select()
    .from(pluginReleaseAssets)
    .where(
      and(
        eq(pluginReleaseAssets.name, name),
        eq(pluginReleaseAssets.version, input.version),
        eq(pluginReleaseAssets.platform, platform),
      ),
    )
    .get()
  if (existing) {
    await removeQuiet(staged.incomingAbs)
    if (existing.sha256 === staged.sha256) {
      return withPluginReleaseState(
        db,
        { kind: 'idempotent', name, platform, sha256: existing.sha256, sizeBytes: existing.sizeBytes },
        input.version,
      )
    }
    return { kind: 'conflict', existingSha256: existing.sha256, incomingSha256: staged.sha256 }
  }

  await commitIncoming(staged.incomingAbs, staged.finalAbs)
  try {
    const clash = db.transaction(
      (tx) => {
        const current = tx
          .select()
          .from(pluginReleaseAssets)
          .where(
            and(
              eq(pluginReleaseAssets.name, name),
              eq(pluginReleaseAssets.version, input.version),
              eq(pluginReleaseAssets.platform, platform),
            ),
          )
          .get()
        if (current) return current
        tx.insert(pluginReleaseAssets)
          .values({
            name,
            version: input.version,
            platform,
            sha256: staged.sha256,
            sizeBytes: staged.sizeBytes,
            storagePath: staged.relPath,
          })
          .run()
        return null
      },
      { behavior: 'immediate' },
    )

    if (clash) {
      if (clash.sha256 === staged.sha256) {
        return withPluginReleaseState(
          db,
          { kind: 'idempotent', name, platform, sha256: clash.sha256, sizeBytes: clash.sizeBytes },
          input.version,
        )
      }
      await removeQuiet(staged.finalAbs)
      return { kind: 'conflict', existingSha256: clash.sha256, incomingSha256: staged.sha256 }
    }
  } catch (err) {
    await removeQuiet(staged.finalAbs)
    throw err
  }

  return withPluginReleaseState(
    db,
    { kind: 'created', name, platform, sha256: staged.sha256, sizeBytes: staged.sizeBytes },
    input.version,
  )
}

export function finalizePluginRelease(db: Db, rawName: string, version: string): PluginReleaseRecord {
  const name = requireValidPluginName(rawName)
  return db.transaction(
    (tx) => {
      const row = tx
        .select()
        .from(pluginReleases)
        .where(and(eq(pluginReleases.name, name), eq(pluginReleases.version, version)))
        .get()
      if (!row) throw new ApiError('NOT_FOUND', `插件 release ${name}@${version} 不存在`)
      if (row.state === 'yanked') {
        throw new ApiError(
          'RELEASE_WRONG_STATE',
          `插件 ${name}@${version} 已 yanked，请使用显式 restore 恢复发布`,
        )
      }
      const assets = tx
        .select()
        .from(pluginReleaseAssets)
        .where(and(eq(pluginReleaseAssets.name, name), eq(pluginReleaseAssets.version, version)))
        .all()
      if (assets.length === 0) {
        throw new ApiError('RELEASE_INCOMPLETE', `插件 ${name}@${version} 尚未上传任何平台 asset`)
      }
      if (row.state === 'uploading') {
        tx.update(pluginReleases)
          .set({ state: 'staged' })
          .where(and(eq(pluginReleases.name, name), eq(pluginReleases.version, version)))
          .run()
      }
      const after = tx
        .select()
        .from(pluginReleases)
        .where(and(eq(pluginReleases.name, name), eq(pluginReleases.version, version)))
        .get()!
      return {
        ...after,
        assets: assets.map((a) => ({
          platform: a.platform,
          sha256: a.sha256,
          sizeBytes: a.sizeBytes,
          storagePath: a.storagePath,
        })),
      }
    },
    { behavior: 'immediate' },
  )
}

function publishPluginTransition(
  tx: Parameters<Parameters<Db['transaction']>[0]>[0],
  opts: {
    name: string
    version: string
    fromStates: ('staged' | 'yanked')[]
    expectedCurrentVersion: string | null
    actor: string
  },
): PluginReleaseRecord {
  const { name, version, fromStates, expectedCurrentVersion, actor } = opts
  const row = tx
    .select()
    .from(pluginReleases)
    .where(and(eq(pluginReleases.name, name), eq(pluginReleases.version, version)))
    .get()
  if (!row) throw new ApiError('NOT_FOUND', `插件 release ${name}@${version} 不存在`)
  if (!(fromStates as string[]).includes(row.state)) {
    throw new ApiError(
      'RELEASE_WRONG_STATE',
      `插件 ${name}@${version} 当前是 ${row.state}，本端点只接受从 ${fromStates.join('/')} 进入 published` +
        (row.state === 'yanked' ? '（恢复已下线版本请使用 restore）' : '') +
        (row.state === 'uploading' ? '（请先调用 finalize）' : ''),
    )
  }
  const assets = tx
    .select()
    .from(pluginReleaseAssets)
    .where(and(eq(pluginReleaseAssets.name, name), eq(pluginReleaseAssets.version, version)))
    .all()
  if (assets.length === 0) {
    throw new ApiError('RELEASE_INCOMPLETE', `插件 ${name}@${version} 没有任何已上传平台 asset，不能发布`)
  }

  const published = tx
    .select()
    .from(pluginReleases)
    .where(and(eq(pluginReleases.name, name), eq(pluginReleases.state, 'published')))
    .all()
  let actualLatest: string | null = null
  for (const p of published) {
    if (actualLatest === null || compareVersions(p.version, actualLatest) > 0) {
      actualLatest = p.version
    }
  }
  if (actualLatest !== expectedCurrentVersion) {
    throw new ApiError(
      'RELEASE_CAS_CONFLICT',
      `插件 ${name} 当前 published 的 latest 是 ${actualLatest ?? '(无)'}，不是请求声明的 ${expectedCurrentVersion ?? '(无)'}`,
    )
  }

  const t = now()
  tx.update(pluginReleases)
    .set({ state: 'published', publishedAt: t, activatedBy: actor })
    .where(and(eq(pluginReleases.name, name), eq(pluginReleases.version, version)))
    .run()
  const after = tx
    .select()
    .from(pluginReleases)
    .where(and(eq(pluginReleases.name, name), eq(pluginReleases.version, version)))
    .get()!
  return {
    ...after,
    assets: assets.map((a) => ({
      platform: a.platform,
      sha256: a.sha256,
      sizeBytes: a.sizeBytes,
      storagePath: a.storagePath,
    })),
  }
}

export function activatePluginRelease(
  db: Db,
  rawName: string,
  version: string,
  expectedCurrentVersion: string | null,
  actor: string,
): PluginReleaseRecord {
  const name = requireValidPluginName(rawName)
  return db.transaction(
    (tx) => publishPluginTransition(tx, { name, version, fromStates: ['staged'], expectedCurrentVersion, actor }),
    { behavior: 'immediate' },
  )
}

export function restorePluginRelease(
  db: Db,
  rawName: string,
  version: string,
  expectedCurrentVersion: string | null,
  actor: string,
): PluginReleaseRecord {
  const name = requireValidPluginName(rawName)
  return db.transaction(
    (tx) => publishPluginTransition(tx, { name, version, fromStates: ['yanked'], expectedCurrentVersion, actor }),
    { behavior: 'immediate' },
  )
}

export function yankPluginRelease(db: Db, rawName: string, version: string, actor: string): PluginReleaseRecord {
  const name = requireValidPluginName(rawName)
  return db.transaction(
    (tx) => {
      const row = tx
        .select()
        .from(pluginReleases)
        .where(and(eq(pluginReleases.name, name), eq(pluginReleases.version, version)))
        .get()
      if (!row) throw new ApiError('NOT_FOUND', `插件 release ${name}@${version} 不存在`)
      if (row.state !== 'published') {
        throw new ApiError(
          'RELEASE_WRONG_STATE',
          `插件 ${name}@${version} 当前是 ${row.state}，只有 published 版本可以被 yank`,
        )
      }
      tx.update(pluginReleases)
        .set({ state: 'yanked', activatedBy: actor })
        .where(and(eq(pluginReleases.name, name), eq(pluginReleases.version, version)))
        .run()
      const after = tx
        .select()
        .from(pluginReleases)
        .where(and(eq(pluginReleases.name, name), eq(pluginReleases.version, version)))
        .get()!
      const assets = tx
        .select()
        .from(pluginReleaseAssets)
        .where(and(eq(pluginReleaseAssets.name, name), eq(pluginReleaseAssets.version, version)))
        .all()
      return {
        ...after,
        assets: assets.map((a) => ({
          platform: a.platform,
          sha256: a.sha256,
          sizeBytes: a.sizeBytes,
          storagePath: a.storagePath,
        })),
      }
    },
    { behavior: 'immediate' },
  )
}

export interface PluginDownloadTarget {
  name: string
  version: string
  platform: ClientReleasePlatform
  sha256: string
  sizeBytes: number
  storagePath: string
}

export function resolvePluginDownloadTarget(
  db: Db,
  rawName: string,
  version: string,
  platform: string,
  allowStates: string[],
): PluginDownloadTarget | null {
  const name = requireValidPluginName(rawName)
  if (!isClientReleasePlatform(platform)) {
    throw new ApiError(
      'UNSUPPORTED_CLIENT_PLATFORM',
      `不支持的插件平台: ${platform}（可选: ${KNOWN_CLIENT_RELEASE_PLATFORMS.join(', ')}）`,
    )
  }
  const rec = readPluginRelease(db, name, version)
  if (!rec) return null
  if (!allowStates.includes(rec.state)) {
    throw new ApiError(
      'RELEASE_WRONG_STATE',
      `插件 ${name}@${version} 当前 state=${rec.state}，本端点只允许 ${allowStates.join('/')}`,
    )
  }
  const asset = rec.assets.find((a) => a.platform === platform)
  if (!asset) {
    throw new ApiError('RELEASE_INCOMPLETE', `插件 ${name}@${version} 没有 ${platform} 平台的 asset`)
  }
  return {
    name,
    version,
    platform,
    sha256: asset.sha256,
    sizeBytes: asset.sizeBytes,
    storagePath: asset.storagePath,
  }
}
