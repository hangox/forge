// manager/src/routes/admin-client-releases.ts
//
// 发布面（docs/design/24 §四）：`PUT /v1/admin/client-releases/:version/:platform` +
// `POST .../:version/{finalize,activate,yank,restore}`。鉴权是 tokens 表里 kind='release'
// 的凭据（`fgk_` 前缀，管理页 /api/release-tokens 创建与撤销）——**不是环境变量比对**，
// 这是 §6.5 在 2026-09-04 的改稿，理由见 middleware/auth.ts 里 releaseAuth 的注释。
//
// 【先讲意图】这组端点拥有"向全公司开发机推送可执行代码"的权限（§6.5 把它的安全等级钉在
// 不低于 DOCKER_HUB_TOKEN），所以每一条都朝同一个方向设计：**调用方能塞进来的东西越少越好**。
// 三件事都是结构性的、不靠人记得：
//   ① `origin` 不接受自报（service 层写死 'ci'，见 client-release-service.ts ①）；
//   ② sha256 / size 不接受自报（store 层流式自己算）；
//   ③ 路径参数只校验"非空"，规范化与形状校验走 `requireCanonicalVersion` 这一处实现。
//
// ⚠️ 关于 CI 是否自动发布（§6.4）：本文件**不能**强制这件事——release key 对 activate 有效；
// 默认自动还是共同退回人工，完全由 pipeline 的 stage/activate 两个 job 与 FORGE_RELEASE_MANUAL 决定。
// 不要把这里的任何注释读成“服务端已经阻止或强制 CI 自动发布”，那都是假的。
//
// ⚠️ 本文件（含全部注释）**刻意不出现** `bootstrapAuth` / `runnerAuth` 两个词：
// `schema/__tests__/protocol-coverage.test.ts` 纯文本扫描 src/routes/ 源码（见该文件头自述），
// 在它眼里"注释里提到这两个词"就等于"这是一条 runner 控制面路由"，进而要求登记 contract。
// 要对照实现请去 middleware/auth.ts。

import { Hono } from 'hono'
import { zValidator } from '@hono/zod-validator'
import { casClientReleaseRequest, clientReleaseVersionParam, putClientRelease } from '../../schema/api.ts'
import type { AppDeps } from '../deps.ts'
import { ApiError, invalidBody } from '../lib/errors.ts'
import { releaseAuth, type AuthVariables } from '../middleware/auth.ts'
import {
  activateClientRelease as activateRelease,
  finalizeClientRelease as finalizeRelease,
  putClientReleaseAsset,
  restoreClientRelease as restoreRelease,
  yankClientRelease as yankRelease,
} from '../lib/client-release-service.ts'
import { clientReleasesRoot, requireCanonicalVersion } from '../lib/client-release-store.ts'

/** activatedBy 记的是"哪条入口干的"，不是"哪个人"——这把钥匙不区分人（§5.1）。 */
const ACTOR = 'release-key'

export function adminClientReleaseRoute(deps: AppDeps) {
  const { db, config } = deps
  const app = new Hono<{ Variables: AuthVariables }>()

  // 🔴 查 tokens 表的 kind='release' 行（docs/design/24 §6.5 改稿）。表里一条有效行都没有
  // ⇒ 每个请求 401 BAD_RELEASE_KEY，**不是放行**、也**不是回退去比 bootstrapKey**。
  app.use('*', releaseAuth(db))

  // 未配置存储目录时**先于一切业务判定**拒绝：这条路由的全部意义就是把字节落进那个目录，
  // 目录没配却去报"版本号非法"或"平台不支持"，会把人引向完全错误的方向（§㉞ 说了但说错了）。
  const requireStore = () => {
    if (!clientReleasesRoot(config)) {
      throw new ApiError('CLIENT_RELEASE_STORAGE_UNCONFIGURED', '未配置 FORGE_CLIENT_RELEASES_DIR，CLI 发布写入口关闭（docs/design/24 §5.5）')
    }
  }

  // 🔴 PUT 的 body 是 gzip 裸字节流，**不能**过 zValidator('json')——那会把几十 MiB 整个读进
  // 内存，正是 lib/constants.ts 里 MAX_REQUEST_BODY_BYTES 那段注释担心的 OOM 形态。
  // 因此这里只校验路径参数；字节全部交给 store 层的流式写入（含上限与 gzip magic 校验）。
  app.put('/:version/:platform', zValidator('param', putClientRelease.req, invalidBody), async (c) => {
    requireStore()
    const { version: rawVersion, platform } = c.req.valid('param')
    const version = requireCanonicalVersion(rawVersion)
    const commitSha = c.req.query('commitSha')
    const pipelineId = c.req.query('pipelineId')
    const result = await putClientReleaseAsset(db, config, {
      version,
      platform,
      body: c.req.raw.body as ReadableStream<Uint8Array> | null,
      // 审计字段（§6.5）：走 query，因为 body 已经被二进制占了。它们**不参与** origin 判定。
      commitSha,
      pipelineId,
    })

    if (result.kind === 'conflict') {
      // 走到这里时 store 层已经确认**没有碰过最终路径**（§5.2 的顺序），所以最后那句
      // "已发布的那份未被触碰"是事实，不是安慰话。
      throw new ApiError(
        'RELEASE_ASSET_CONFLICT',
        `release ${version}/${platform} 已存在且内容不同（DB 记录 sha256=${result.existingSha256.slice(0, 12)}…，` +
          `本次字节算出 sha256=${result.incomingSha256.slice(0, 12)}…）。一个版本 staged 之后不可变，` +
          '要发新内容请打一个新 tag。已发布的那份文件未被触碰。',
      )
    }
    // 审计（§6.5）：version/platform/digest/size/commit/pipeline + **是哪条 release token**
    // 干的；绝不写明文，也不写 hash（hash 在库里，日志里多一份就多一处可泄露面）。
    const identity = c.get('releaseToken')
    console.log(
      JSON.stringify({
        event: 'client_release_asset_put',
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

  app.post('/:version/finalize', zValidator('param', clientReleaseVersionParam, invalidBody), (c) => {
    requireStore()
    return c.json(finalizeRelease(db, requireCanonicalVersion(c.req.valid('param').version)))
  })

  // activate 与 restore 是**两个端点、两条不同的边**（staged→published / yanked→published），
  // 共用 service 里同一个内核。分开写是 §5.2 的明确要求：混用一个端点会让"把一个已 yank
  // 的版本放回发布流"顺手走 activate，而那条边绕过了"yanked 是被人显式撤下的"这个事实。
  app.post(
    '/:version/activate',
    zValidator('param', clientReleaseVersionParam, invalidBody),
    zValidator('json', casClientReleaseRequest, invalidBody),
    (c) => {
      requireStore()
      const version = requireCanonicalVersion(c.req.valid('param').version)
      return c.json(activateRelease(db, version, c.req.valid('json').expectedCurrentVersion, ACTOR))
    },
  )

  // yank 不带 CAS：下线坏版本是"现在就要生效"的动作，让它因为别人刚发布而失败是反效果。
  app.post('/:version/yank', zValidator('param', clientReleaseVersionParam, invalidBody), (c) => {
    requireStore()
    return c.json(yankRelease(db, requireCanonicalVersion(c.req.param('version')), ACTOR))
  })

  app.post(
    '/:version/restore',
    zValidator('param', clientReleaseVersionParam, invalidBody),
    zValidator('json', casClientReleaseRequest, invalidBody),
    (c) => {
      requireStore()
      const version = requireCanonicalVersion(c.req.valid('param').version)
      return c.json(restoreRelease(db, version, c.req.valid('json').expectedCurrentVersion, ACTOR))
    },
  )

  return app
}
