// manager/src/routes/admin-plugins.ts
//
// 远端插件中心发布管理面（docs/design/47 §3.3）：
//   PUT  /v1/admin/plugins/:name/releases/:version/:platform
//   POST /v1/admin/plugins/:name/releases/:version/{finalize,activate,yank,restore}
//
// 鉴权严格限定为 `releaseAuth(db)`（仅接受 tokens 表中 kind='release' 的有效凭据）。
// 普通 project token、构建机 token、匿名或浏览器登录会话访问一律返回 401 BAD_RELEASE_KEY。
// ⚠️ 本文件源码与注释严禁出现那两个构建机控制面鉴权中间件标识符（protocol-coverage 纯文本扫描）。

import { Hono } from 'hono'
import { zValidator } from '@hono/zod-validator'
import { casPluginReleaseRequest, pluginReleaseVersionParam, putPluginRelease } from '../../schema/api.ts'
import type { AppDeps } from '../deps.ts'
import { ApiError, invalidBody } from '../lib/errors.ts'
import { releaseAuth, type AuthVariables } from '../middleware/auth.ts'
import {
  activatePluginRelease,
  finalizePluginRelease,
  putPluginReleaseAsset,
  restorePluginRelease,
  yankPluginRelease,
} from '../lib/plugin-release-service.ts'
import { pluginReleasesRoot, requireCanonicalVersion, requireValidPluginName } from '../lib/plugin-release-store.ts'

const ACTOR = 'release-key'

export function adminPluginsRoute(deps: AppDeps) {
  const { db, config } = deps
  const app = new Hono<{ Variables: AuthVariables }>()

  app.use('*', releaseAuth(db))

  const requireStore = () => {
    if (!pluginReleasesRoot(config)) {
      throw new ApiError(
        'CLIENT_RELEASE_STORAGE_UNCONFIGURED',
        '未配置 FORGE_PLUGIN_RELEASES_DIR（且未配置 FORGE_CLIENT_RELEASES_DIR），插件发布写入口关闭',
      )
    }
  }

  app.put('/:name/releases/:version/:platform', zValidator('param', putPluginRelease.req, invalidBody), async (c) => {
    requireStore()
    const { name: rawName, version: rawVersion, platform } = c.req.valid('param')
    const name = requireValidPluginName(rawName)
    const version = requireCanonicalVersion(rawVersion)
    const commitSha = c.req.query('commitSha')
    const pipelineId = c.req.query('pipelineId')
    const result = await putPluginReleaseAsset(db, config, {
      name,
      version,
      platform,
      body: c.req.raw.body as ReadableStream<Uint8Array> | null,
      commitSha,
      pipelineId,
    })

    if (result.kind === 'conflict') {
      throw new ApiError(
        'RELEASE_ASSET_CONFLICT',
        `插件 ${name}@${version}/${platform} 已存在且内容不同（DB 记录 sha256=${result.existingSha256.slice(0, 12)}…，` +
          `本次字节算出 sha256=${result.incomingSha256.slice(0, 12)}…）。已有文件未被触碰。`,
      )
    }

    const identity = c.get('releaseToken')
    console.log(
      JSON.stringify({
        event: 'plugin_release_asset_put',
        name,
        version,
        platform: result.platform,
        outcome: result.kind,
        sha256: result.sha256,
        sizeBytes: result.sizeBytes,
        commitSha: commitSha ?? null,
        pipelineId: pipelineId ?? null,
        tokenId: identity?.tokenId ?? null,
        tokenName: identity?.name ?? null,
      }),
    )

    return c.json(
      {
        name,
        version,
        platform: result.platform,
        sha256: result.sha256,
        sizeBytes: result.sizeBytes,
        outcome: result.kind,
        state: result.state,
      },
      result.kind === 'created' ? 201 : 200,
    )
  })

  app.post(
    '/:name/releases/:version/finalize',
    zValidator('param', pluginReleaseVersionParam, invalidBody),
    (c) => {
      requireStore()
      const { name, version } = c.req.valid('param')
      return c.json(finalizePluginRelease(db, requireValidPluginName(name), requireCanonicalVersion(version)))
    },
  )

  app.post(
    '/:name/releases/:version/activate',
    zValidator('param', pluginReleaseVersionParam, invalidBody),
    zValidator('json', casPluginReleaseRequest, invalidBody),
    (c) => {
      requireStore()
      const { name, version } = c.req.valid('param')
      return c.json(
        activatePluginRelease(
          db,
          requireValidPluginName(name),
          requireCanonicalVersion(version),
          c.req.valid('json').expectedCurrentVersion,
          ACTOR,
        ),
      )
    },
  )

  app.post('/:name/releases/:version/yank', zValidator('param', pluginReleaseVersionParam, invalidBody), (c) => {
    requireStore()
    const { name, version } = c.req.valid('param')
    return c.json(yankPluginRelease(db, requireValidPluginName(name), requireCanonicalVersion(version), ACTOR))
  })

  app.post(
    '/:name/releases/:version/restore',
    zValidator('param', pluginReleaseVersionParam, invalidBody),
    zValidator('json', casPluginReleaseRequest, invalidBody),
    (c) => {
      requireStore()
      const { name, version } = c.req.valid('param')
      return c.json(
        restorePluginRelease(
          db,
          requireValidPluginName(name),
          requireCanonicalVersion(version),
          c.req.valid('json').expectedCurrentVersion,
          ACTOR,
        ),
      )
    },
  )

  return app
}
