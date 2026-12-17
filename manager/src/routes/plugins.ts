// manager/src/routes/plugins.ts
//
// 远端插件中心公开只读端点（docs/design/47 §3.3）：
//   GET /v1/plugins/:name/latest                                当前 published latest 的元数据
//   GET /v1/plugins/:name/releases/:version                     精确版本元数据（staged/published/yanked）
//   GET /v1/plugins/:name/download/:platform                    当前 latest 别名下载（no-store）
//   GET /v1/plugins/:name/releases/:version/download/:platform  精确版本下载（immutable + 长缓存 + ETag）
//
// 并发限流与防泄漏：与 client-releases.ts 共用 deps.clientDownloads（DownloadSemaphore），
// 先 acquire() 再打开文件流，满额立即回 429 + Retry-After: 2；许可释放通过 trackFile 绑定底层
// Node ReadStream 的 close/error 事件。
// ⚠️ 本文件源码与注释严禁出现那两个 runner 控制面鉴权中间件标识符（protocol-coverage 纯文本扫描）。

import { Hono } from 'hono'
import type { AppDeps } from '../deps.ts'
import { ApiError } from '../lib/errors.ts'
import {
  getPublicPluginRelease,
  latestPublishedPlugin,
  resolvePluginDownloadTarget,
  type PluginDownloadTarget,
} from '../lib/plugin-release-service.ts'
import {
  openReleaseStream,
  pluginReleasesRoot,
  requireCanonicalVersion,
  requireValidPluginName,
} from '../lib/plugin-release-store.ts'

const RETRY_AFTER_SECONDS = 2

function requirePluginStoreConfigured(deps: AppDeps): string {
  const root = pluginReleasesRoot(deps.config)
  if (!root) {
    throw new ApiError(
      'CLIENT_RELEASE_STORAGE_UNCONFIGURED',
      '未配置 FORGE_PLUGIN_RELEASES_DIR（且未配置 FORGE_CLIENT_RELEASES_DIR），插件分发功能关闭',
    )
  }
  return root
}

async function servePluginAsset(
  deps: AppDeps,
  root: string,
  target: PluginDownloadTarget,
  opts: { immutable: boolean },
): Promise<Response> {
  const release = deps.clientDownloads.acquire()
  if (!release) {
    return new Response(
      JSON.stringify({
        error: `并发下载数已达上限 ${deps.clientDownloads.stats().max}，请稍后重试`,
        code: 'RELEASE_DOWNLOAD_BUSY',
      }),
      {
        status: 429,
        headers: {
          'Content-Type': 'application/json',
          'Retry-After': String(RETRY_AFTER_SECONDS),
        },
      },
    )
  }

  try {
    const opened = await openReleaseStream(root, target.storagePath)
    if (!opened) {
      throw new ApiError(
        'CLIENT_RELEASE_FILE_MISSING',
        `插件 ${target.name}@${target.version}/${target.platform} 在 DB 中有记录（sha256=${target.sha256.slice(0, 12)}…），` +
          `但存储目录文件不存在：${target.storagePath}`,
      )
    }
    deps.clientDownloads.trackFile(opened.nodeStream, release)
    return new Response(opened.stream, {
      headers: {
        'Content-Type': 'application/octet-stream',
        'Content-Length': String(opened.sizeBytes),
        'Content-Disposition': `attachment; filename="forge-plugin-${target.name}-${target.version}-${target.platform}.gz"`,
        'X-Forge-Plugin-Name': target.name,
        'X-Forge-Plugin-Version': target.version,
        'X-Forge-Plugin-Sha256': target.sha256,
        ...(opts.immutable
          ? { 'Cache-Control': 'public, max-age=31536000, immutable', ETag: `"${target.sha256}"` }
          : { 'Cache-Control': 'no-store' }),
      },
    })
  } catch (err) {
    release()
    throw err
  }
}

export function pluginsRoute(deps: AppDeps) {
  const { db } = deps
  const app = new Hono()

  app.get('/:name/latest', (c) => {
    requirePluginStoreConfigured(deps)
    const name = requireValidPluginName(c.req.param('name'))
    const latest = latestPublishedPlugin(db, name)
    if (!latest) {
      throw new ApiError('RELEASE_STORE_EMPTY', `插件 ${name} 尚未发布任何 published 版本`)
    }
    return c.json(latest)
  })

  app.get('/:name/releases/:version', (c) => {
    requirePluginStoreConfigured(deps)
    const name = requireValidPluginName(c.req.param('name'))
    const version = requireCanonicalVersion(c.req.param('version'))
    return c.json(getPublicPluginRelease(db, name, version))
  })

  app.get('/:name/download/:platform', (c) => {
    const root = requirePluginStoreConfigured(deps)
    const name = requireValidPluginName(c.req.param('name'))
    const latest = latestPublishedPlugin(db, name)
    if (!latest) {
      throw new ApiError('RELEASE_STORE_EMPTY', `插件 ${name} 尚未发布任何 published 版本`)
    }
    const target = resolvePluginDownloadTarget(db, name, latest.version, c.req.param('platform') ?? '', ['published'])
    if (!target) {
      throw new ApiError(
        'RELEASE_STORE_EMPTY',
        `插件 ${name}@${latest.version} 在该瞬间已不再是 published，请重查 /v1/plugins/${name}/latest`,
      )
    }
    return servePluginAsset(deps, root, target, { immutable: false })
  })

  app.get('/:name/releases/:version/download/:platform', (c) => {
    const root = requirePluginStoreConfigured(deps)
    const name = requireValidPluginName(c.req.param('name'))
    const version = requireCanonicalVersion(c.req.param('version'))
    const target = resolvePluginDownloadTarget(db, name, version, c.req.param('platform') ?? '', [
      'staged',
      'published',
      'yanked',
    ])
    if (!target) {
      throw new ApiError('NOT_FOUND', `插件 ${name}@${version} 不存在`)
    }
    return servePluginAsset(deps, root, target, { immutable: true })
  })

  return app
}
