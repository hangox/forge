// manager/src/routes/client-releases.ts
//
// 公开的 CLI 下载端点（docs/design/24 §四 路由清单前三条）：
//   GET /v1/client/latest                                  当前 latest 的元数据
//   GET /v1/client/download/:platform                      当前 latest 的别名（no-store）
//   GET /v1/client/releases/:version/download/:platform    精确版本（immutable + 长缓存 + ETag）
//
// 【先讲意图】这三个端点是**完全公开、不鉴权**的（24 §二.2 已拍板），因此它们是本系统里唯一
// 一个"任何能访问到 manager 的人都可以让 manager 读几十 MiB 磁盘"的入口。本文件负责两件事：
//   ① 可见性：latest/别名 **只认 published**；精确版本放宽到 staged/published/yanked。
//      两条规则是分开的（§5.1）——前者决定"默认给你什么"，后者决定"知道版本号之后能不能
//      主动要"，所以"存在一个 staged 版本"绝不能让 latest 提前指向它（§10 专门一条测这个）。
//   ② 并发：许可的释放绑在**底层文件流**的 close/error 上（见 serveClientAsset）。
//
// 🔴 **为什么精确版本端点必须存在**（§10 那条"查询后、下载完成前又 activate 了新版本"）：
// 只有别名端点时，一次安装的时序是「查 latest → 下载别名」，两步之间 latest 可以变，客户端
// 就会拿到与刚才看到的版本号**不一致**的字节——而它会拿响应头里的新 sha 校验新的字节，
// **校验通过**，于是没有任何东西发现串了版本。有了精确端点，安装方必须"查到 version=X 之后
// 下载 /releases/X/download/…"，一致性由 URL 表达，而不是靠时序赌。

import { Hono } from 'hono'
import type { AppDeps } from '../deps.ts'
import { latestPublished, resolveDownloadTarget, type DownloadTarget } from '../lib/client-release-service.ts'
import { ApiError } from '../lib/errors.ts'
import { clientReleasesRoot, openReleaseStream, requireCanonicalVersion } from '../lib/client-release-store.ts'

/**
 * 429 的重试提示秒数（24 §5.4 要求 429 必须带 Retry-After）。下载是短时资源占用，
 * 几秒后重试基本就能排上；不做指数退避——这是公开端点，服务端没有可区分身份的信号，
 * 退避序列只能全局一致，那不如给一个固定值。
 */
const RETRY_AFTER_SECONDS = 2

function requireStoreConfigured(deps: AppDeps): string {
  const root = clientReleasesRoot(deps.config)
  if (!root) throw new ApiError('CLIENT_RELEASE_STORAGE_UNCONFIGURED', '未配置 FORGE_CLIENT_RELEASES_DIR，CLI 分发功能关闭')
  return root
}

/** 一次成功下载的响应构造：头 + 按实际发送计字节 + 绑在文件流上的释放。 */
async function serveClientAsset(deps: AppDeps, root: string, target: DownloadTarget, opts: { immutable: boolean }): Promise<Response> {
  // 🔴 先拿许可。反过来（先 open 再 acquire）就必须在"拿不到许可"那条分支上记得 destroy
  // 已经打开的 fd——那是个会漏的写法，而漏 fd 的表现是若干次之后整个 manager 打不开任何
  // 文件（包括 SQLite），跟"某个客户端提前断开连接"看起来毫无关系。
  const release = deps.clientDownloads.acquire()
  if (!release) {
    // 🔴 429 必须带 `Retry-After`（§5.4），而 `c.json(..., 429)` 与 app.onError 的统一形状
    // 都给不了这个头——抛 ApiError 会被 handleError 转成只有 {error, code} 两字段的响应，
    // Retry-After 静默丢失，客户端就会立刻重试、把 429 变成一场自造的重试风暴。
    // 所以这一支**手工构造 Response**，响应体仍保持同一个 {error, code} 形状，只多头。
    return new Response(
      JSON.stringify({ error: `并发下载数已达上限 ${deps.clientDownloads.stats().max}，请稍后重试`, code: 'RELEASE_DOWNLOAD_BUSY' }),
      { status: 429, headers: { 'Content-Type': 'application/json', 'Retry-After': String(RETRY_AFTER_SECONDS) } },
    )
  }

  try {
    const opened = await openReleaseStream(root, target.storagePath)
    if (!opened) {
      // DB 指针说在、盘上不在 = 存储损坏。🔴 **只报这一个错，不做任何"换个版本"的补救**：
      // 24 §5.3 表格里这是 ❌ 那一格。"自动拿内置种子顶替"会把损坏伪装成一次成功下载——
      // 而且拿到的是另一个版本的字节，安装方**用响应头里的 sha 校验响应体是会通过的**，
      // 于是这次装到了错误的版本且全链路没有一声响。
      throw new ApiError(
        'CLIENT_RELEASE_FILE_MISSING',
        `release ${target.version}/${target.platform} 在 DB 里有记录（sha256=${target.sha256.slice(0, 12)}…），` +
          `但存储目录里的文件不存在：${target.storagePath}。这是损坏，需要人工恢复文件或重跑一次上传；` +
          'manager 不会自动改用别的版本。',
      )
    }
    deps.clientDownloads.trackFile(opened.nodeStream, release)
    // 从这一行起释放权已经交给文件流的事件。handler 返回之后字节**才刚开始**发送——
    // 这正是 24 §三 第五条推翻的那个坑：try/finally 包 handler 会在响应对象刚构造完就把
    // 计数减掉，限流形同虚设，而且这个失效完全不响。
    return new Response(opened.stream, {
      headers: {
        'Content-Type': 'application/octet-stream',
        'Content-Length': String(opened.sizeBytes),
        'Content-Disposition': `attachment; filename="forge-${target.version}-${target.platform}.gz"`,
        // 24 §七 的安装脚本靠这两个头做本地校验，所以它们必须与 DB 行同源（都是 manager
        // 自己流式算出的 sha256），不能是上传方自报的值。
        'X-Forge-Client-Version': target.version,
        'X-Forge-Client-Sha256': target.sha256,
        ...(opts.immutable
          ? { 'Cache-Control': 'public, max-age=31536000, immutable', ETag: `"${target.sha256}"` }
          : { 'Cache-Control': 'no-store' }),
      },
    })
  } catch (err) {
    // trackFile 还没执行 ⇒ 没人会替我们释放。trackFile 之后不会再走到这里（它只挂监听），
    // 而 release 本身只生效一次，双保险。
    release()
    throw err
  }
}

export function clientReleaseRoute(deps: AppDeps) {
  const { db } = deps
  const app = new Hono()

  app.get('/latest', (c) => {
    const root = requireStoreConfigured(deps)
    void root // 这里只要"配了没有"这个判定，路径本身用不上
    const latest = latestPublished(db)
    if (!latest) {
      // 与"未配置"分开（§10 五类可区分）：这个的下一步是等有人发布，那个是找运维。
      throw new ApiError('RELEASE_STORE_EMPTY', 'release store 里还没有任何 published 版本（标准 tag 的 CI 会自动 stage 与 activate；若此状态持续，可能该 pipeline 设置了 FORGE_RELEASE_MANUAL，需要发布负责人手动 activate，见 docs/design/24 §6.4）')
    }
    return c.json(latest)
  })

  // 别名端点：语义是"下载当前 latest"，因此**必须 no-store**（§5.4）。它与 /latest 之间
  // 仍然存在"两步之间换版本"的窗口，所以推荐路径是查 /latest 拿版本号再打精确端点；
  // 这条只服务"就要最新的、不在意跨两步一致性"的用法（人手动装一次）。
  app.get('/download/:platform', (c) => {
    const root = requireStoreConfigured(deps)
    const latest = latestPublished(db)
    if (!latest) throw new ApiError('RELEASE_STORE_EMPTY', 'release store 里还没有任何 published 版本')
    const target = resolveDownloadTarget(db, latest.version, c.req.param('platform') ?? '', ['published'])
    // 理论上到不了 null：latestPublished 刚读过这一行。真到了只有一种解释——**两次查询之间
    // 这一行被 yank 了**（并发），此时按"这个平台现在没有可下载的 published 版本"回，
    // 而不是回一个内部一致性断言（§10 五类可区分：这属于"没有已发布版本"那一类）。
    if (!target) throw new ApiError('RELEASE_STORE_EMPTY', `release ${latest.version} 在该瞬间已不再是 published，请重查 /v1/client/latest`)
    return serveClientAsset(deps, root, target, { immutable: false })
  })

  app.get('/releases/:version/download/:platform', (c) => {
    const root = requireStoreConfigured(deps)
    const version = requireCanonicalVersion(c.req.param('version'))
    // 精确下载对 staged/yanked 开放，uploading 一律拒绝（§5.1 两条可见性规则的落点）。
    const target = resolveDownloadTarget(db, version, c.req.param('platform') ?? '', ['staged', 'published', 'yanked'])
    if (!target) throw new ApiError('NOT_FOUND', `client release ${version} 不存在（精确下载只认已 finalize 过的版本；uploading 与不存在的版本号都落在这里）`)
    return serveClientAsset(deps, root, target, { immutable: true })
  })

  return app
}
