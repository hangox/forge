// manager/src/lib/client-release-store.ts
//
// forge CLI release 的**字节层**（docs/design/24 §5.2 / §5.4 / §5.5）。DB 状态机在
// client-release-service.ts，这个文件只管四件事：往哪写、怎么写才不会被并发踩到、怎么读、
// 以及下载并发数怎么限。
//
// 【先讲意图】这一层要保证的唯一事实是：**DB 里那行记的 sha256/storagePath，和磁盘上被
// 下载出去的那份字节，永远是一对**。这件事只在"两个不同的东西抢同一个位置"时才会破，
// 所以本文件的全部设计都围绕一条规则：
//
//     **任何一次写入都不允许覆盖任何已存在的文件。**
//
// 【为什么这条规则要写成机制而不是写成检查】§5.2 举的后果是这套设计里最重的一条：如果实现是
// "rename 到固定路径 → 发现已存在 → 回滚并返回 409"，那么**409 是一句谎言**——线上那份
// 已发布的二进制已经被覆盖成这次请求的字节了，而 release store 是 `curl | bash` 的源头。
// 两层各自挡一半：
//
//   ① 最终路径由 sha256 决定（`objects/<version>/<platform>/<sha256>.gz`）⇒ 字节不同必然
//      路径不同，物理上不存在"覆盖"这件事；两个不同内容的并发 PUT 落在两个文件上。
//      ⚠️ **作用域限定在 (version, platform) 内部，不是全局 objects/<sha256>.gz**：全局去重
//      会让"冲突输家删掉自己那份文件"连带删掉另一个 release 正在引用的同一份文件（不同
//      version 恰好字节相同时）。限定作用域后输家的路径必然无人引用，才敢直接删（§5.2）。
//   ② 发布动作是 `link` + `unlink`，不是 `rename` ⇒ 目标已存在时 `link` 报 EEXIST 并
//      **原文件一个字节都没动**。rename 在 POSIX 下会静默替换目标（即使内容相同也会
//      truncate-再-写，其间正在读的那个 fd 可能读到半份文件）；link 不会。
//      这一层是"就算 ① 的判断写错了也不会毁掉已有文件"的兜底，两条不是重复防线
//      （§69：漏掉的东西不同——① 漏"同 hash 抢同路径"，② 漏"① 被改坏"）。

import { createHash, randomBytes } from 'node:crypto'
import { createReadStream } from 'node:fs'
import { link, mkdir, stat, unlink } from 'node:fs/promises'
import { dirname, join, resolve, sep } from 'node:path'
import { z } from 'zod'
import type { Config } from './config.ts'
import { ApiError } from './errors.ts'
import { CLIENT_DOWNLOAD_MAX_CONCURRENT, CLIENT_RELEASE_MAX_BYTES, GZIP_MAGIC } from './constants.ts'

/**
 * 🔴 **平台有两套集合，语义不同，服务不同的问题。选错哪一个都是静默的错。**
 *
 *   `REQUIRED` —— 判「**一个版本能不能发布**」。finalize 的齐全性、publishTransition
 *                （activate/restore）的齐全性、web 的"能不能发布 / 缺哪些导致不能发布"。
 *   `KNOWN`    —— 判「**系统认识哪些平台**」。下载白名单、PUT 白名单、种子导入遍历与
 *                zod schema、DB 列枚举、TS 类型枚举、web 的"这条 release 有哪些平台"。
 *
 * 【为什么必须拆】2026-09-12 加 `linux-aarch64`（Open Minis 手机沙盒）时，语义还混在一起：
 *   - 只加进一个集合 ⇒ 种子导入 `for (const p of PLATFORMS) manifest.platforms[p].file`
 *     直接抛错，而按 24 §5.3/§5.5 种子导入失败**不降级**（不 serve()、非零码退出）
 *     ⇒ **manager 起不来**；
 *   - 即使种子过了，**所有历史版本**（v0.14.x 及以前只有两个平台）在管理页会被判成
 *     "平台不齐 = 后端违约"、发布按钮被禁用，对它们调 restore 也会 `RELEASE_INCOMPLETE`。
 * ⇒ 新平台要能"一上线就被下载、能被装"（KNOWN），但**不阻塞发布**（不进 REQUIRED）。
 *   等真机验通，把它挪进 REQUIRED 只是把下面一行里的字符串搬到上面那行。
 *
 * ⚠️ **别用"哪个方便用哪个"**：拿 REQUIRED 去做下载白名单 ⇒ 新平台装上了却下不动；
 * 拿 KNOWN 去做 finalize ⇒ "只传了两个平台"的历史版本再也发不出去。
 */
export const REQUIRED_CLIENT_RELEASE_PLATFORMS = ['macos-arm64', 'linux-x86_64'] as const
/**
 * 系统认识（可上传/可下载/可入库/可被种子导入）的平台全集。见上面两块集合的分工说明。
 *
 * 🔴 **`windows-x86_64` 与 `linux-aarch64` 一样，只进 KNOWN、不进 REQUIRED**（2026-09-14，
 * docs/design/34 §4.4）。理由不是"Windows 还没做好"，而是**历史兼容**：
 *   - `REQUIRED` 一变，**所有历史 release**（v0.14.x 及以前，只有两个平台）都会在 finalize /
 *     activate / restore 与启动期种子导入里被判成 `RELEASE_INCOMPLETE`，
 *     而种子导入失败按 24 §5.3/§5.5 **不降级**（不 serve()、非零码退出）⇒ **manager 起不来**。
 *   - 所以"这次 tag 必须带上 Windows 包"这件事**不交给这里的集合**，交给 CI：
 *     package/上传链路对本 tag 无条件断言 `windows-x86_64` 的三个 asset 都在（形态照
 *     `linux-aarch64` 那套单平台 `one_platform` 断言）。"本次 release 没有 Windows 包"
 *     于是在 CI 里响亮失败，而两/三平台历史 release 仍可下载、restore、seed。
 *
 * ⚠️ 加平台时**四处注释明写的拷贝点要一起改**（这四处漏任何一处都会响，但响的方式不同）：
 *   `schema/api.ts` 的 z.enum（漏 ⇒ PUT 被 400 挡）、`db/schema.ts` 的列枚举（漏 ⇒ 编译错）、
 *   本文件（漏 ⇒ 下载白名单不含）、`schema/__tests__/client-release-platform-parity.test.ts`
 *   里那两条逐名断言（漏 ⇒ 测试红）。**唯一真相源是这一行**，其余都是它有意留下的拷贝
 *   （不能 import 消掉：理由见 `schema/api.ts` 那段注释与 parity 测试的文件头）。
 */
export const KNOWN_CLIENT_RELEASE_PLATFORMS = [
  ...REQUIRED_CLIENT_RELEASE_PLATFORMS,
  'linux-aarch64',
  'windows-x86_64',
  'macos-x86_64',
] as const
export type ClientReleasePlatform = (typeof KNOWN_CLIENT_RELEASE_PLATFORMS)[number]

/** ⚠️ 值域是 `KNOWN`（认不认识），不是 `REQUIRED`（齐不齐）。 */
export function isClientReleasePlatform(v: string): v is ClientReleasePlatform {
  return (KNOWN_CLIENT_RELEASE_PLATFORMS as readonly string[]).includes(v)
}

/**
 * 规范化版本号 → `X.Y.Z`，不合法返回 null（24 §6.2 的第 1、2 步）。
 *
 * 🔴 **比较之前必须规范化，而这一步只能有一处实现**。client 侧 `FORGE_VERSION` 实测有三种
 * 形态（`v0.9.3` / `v0.9.3-2-g<sha>` / `0.1.0-unknown`）。库里存的必须是去 v 的严格三段，
 * 否则"published 里语义最大的一条"这个查询会在 `v0.9.3` 与 `0.9.3` 之间排出错序
 * ——`'v'`(0x76) 的 ASCII 大于 `'0'`(0x30)，**字符串比较下带 v 的那条永远排到最后**，
 * 于是 latest 会安静地指向一个旧版本，而 latest 是全公司 `forge update` 的默认落点。
 * 开发构建（带 `-g<sha>`/`-dirty`/`-unknown`）一律 null：它不该成为一个 release 行。
 */
export function canonicalVersion(raw: string): string | null {
  const stripped = raw.startsWith('v') ? raw.slice(1) : raw
  return /^\d+\.\d+\.\d+$/.test(stripped) ? stripped : null
}

/**
 * 规范化 + 不合法即抛 `INVALID_CLIENT_VERSION`。**放在这一层而不是各路由里写一份**：
 * 公开下载端点、发布面 PUT、种子导入三条路径都要过同一道版本号关卡，而"少容忍一种形态"或
 * "多容忍一种形态"在三个地方的表现不一样——路由各写一份正则时，其中一份漏掉 `v` 前缀，
 * 那条路径就会把 `v0.9.6` 存成一个独立的 release 行，与 `0.9.6` 并存，然后 latest
 * 在这两行之间按 compareVersions 取最大值恰好还是对的（§67：形态一致比各自合理更重要）。
 */
export function requireCanonicalVersion(raw: string | undefined): string {
  const v = canonicalVersion(raw ?? '')
  if (!v) {
    throw new ApiError('INVALID_CLIENT_VERSION', `版本号必须是 X.Y.Z（可带前导 v）这样的正式版本，实际: ${raw ?? '(空)'}`)
  }
  return v
}

/**
 * 语义比较：`a` 相对 `b`。三段数字逐段比，不接受任何不严格的输入（调用方必须先过
 * canonicalVersion）。返回 >0 表示 a 更新。
 */
export function compareVersions(a: string, b: string): number {
  const pa = a.split('.').map(Number)
  const pb = b.split('.').map(Number)
  for (let i = 0; i < 3; i++) {
    const d = (pa[i] ?? 0) - (pb[i] ?? 0)
    if (d !== 0) return d
  }
  return 0
}

/** 未配置 = 功能关闭（同 reportsRoot 的先例：让调用方能回一个说得出来的 503）。 */
export function clientReleasesRoot(config: Config): string | null {
  return config.clientReleasesDir ?? null
}

/** 单份上限。生产恒为 constants.ts 的值，config 字段只是测试注入口（同 reportLimits 的口径）。 */
export function clientReleaseLimits(config: Config): { maxBytes: number } {
  return { maxBytes: config.clientReleaseMaxBytes ?? CLIENT_RELEASE_MAX_BYTES }
}

/**
 * 相对存储路径。🔴 **由 sha256 决定，且限定在 (version, platform) 作用域内**——见文件头 ①。
 * 与报告存储同一个 `objects/` 命名空间约定：将来扫孤儿文件只扫 `objects/` 下受管命名。
 */
export function assetRelPath(version: string, platform: ClientReleasePlatform, sha256: string): string {
  return `objects/${version}/${platform}/${sha256}.gz`
}

/** 相对 → 绝对，挡住 `..` 逃逸。storagePath 来自库里，但**不假设它可信**（同 reportAbsPath）。 */
export function releaseAbsPath(root: string, relPath: string): string {
  const abs = resolve(root, relPath)
  const rootAbs = resolve(root)
  if (abs !== rootAbs && !abs.startsWith(rootAbs + sep)) {
    throw new Error(`client release 存储路径越界：${relPath}`)
  }
  return abs
}

/**
 * 种子目录里的文件名 → 绝对路径，并挡住越界。
 *
 * manifest 是自家 CI 产的，不是敌方输入，但它仍然**是一个会被人手编辑的文件**：
 * `file: "../../etc/passwd"` 或绝对路径不会报错，只会让 manager 启动期去读一个意料之外的
 * 文件并把它的 hash 当成 release 内容 published 出去。判据用"解析后仍在种子根目录内"，
 * 不是黑名单某几个字符——`..` 只是能走出去的其中一种写法。
 */
export function seedFileAbs(seedDir: string, file: string): string {
  const abs = resolve(seedDir, file)
  const base = resolve(seedDir)
  if (!(abs === base || abs.startsWith(base + sep))) {
    throw new Error(`启动期种子导入失败：manifest 的 file 越出种子目录（${file}）`)
  }
  return abs
}

export async function ensureClientReleasesRoot(root: string): Promise<void> {
  await mkdir(root, { recursive: true })
}

export type StageOutcome =
  /** 已经流式算出 hash/size，落在一个**唯一**的 `.incoming` 里，最终路径尚未被触碰。 */
  | { kind: 'ok'; sha256: string; sizeBytes: number; incomingAbs: string; finalAbs: string; relPath: string }
  | { kind: 'too_large'; limitBytes: number }
  | { kind: 'empty' }
  | { kind: 'not_gzip' }

/**
 * 把上传流写进同目录唯一的 `.incoming`，**边写边算 sha256、边计数、边校验 gzip magic**；
 * 超限/空/不是 gzip 一律删掉 `.incoming` 后返回，不抛异常。
 *
 * 【为什么不 `arrayBuffer()` 先读进内存】同 writeReportStream 的理由：把"限额检查"放在
 * "已经付出全部代价"之后，OOM 打崩的不是这一次上传而是整个单实例 manager。
 *
 * 【为什么 hash 必须在这里算、不能信调用方自报】24 §5.2 第 3 步。自报值与真实字节不一致时，
 * 内容寻址路径会指向一个不含这些字节的文件——那正是"DB 说在、盘上不在"的制造机。
 */
export async function stageIncoming(
  root: string,
  version: string,
  platform: ClientReleasePlatform,
  body: ReadableStream<Uint8Array> | null,
  maxBytes: number,
): Promise<StageOutcome> {
  return stageIncomingAt(
    root,
    `objects/${version}/${platform}`,
    (sha256) => assetRelPath(version, platform, sha256),
    body,
    maxBytes,
  )
}

/**
 * 通用流式暂存内核（CLI release 与远端插件 release 共用）：
 * 将上传流写入 `dirRelPath` 下唯一的 `.incoming` 临时文件，边写边校验 gzip magic、体积上限与 sha256；
 * 异常或校验不通过时先等 close 事件再 unlink，绝不触碰最终路径。
 */
export async function stageIncomingAt(
  root: string,
  dirRelPath: string,
  buildRelPath: (sha256: string) => string,
  body: ReadableStream<Uint8Array> | null,
  maxBytes: number,
): Promise<StageOutcome> {
  const dirAbs = releaseAbsPath(root, dirRelPath)
  await mkdir(dirAbs, { recursive: true })
  // 唯一后缀：两个真并发的 PUT 必须各自拥有独立的临时文件，否则它们会在"写同一个 .incoming"
  // 上互相踩，而那正是本节要防的那类错的临时文件版本。
  const incomingAbs = join(dirAbs, `.${Date.now().toString(36)}-${randomBytes(6).toString('hex')}.incoming`)

  const hash = createHash('sha256')
  let size = 0
  let magicChecked = false
  let magicOk = true

  const { createWriteStream } = await import('node:fs')
  const sink = createWriteStream(incomingAbs, { flags: 'wx' })
  try {
    if (body) {
      const reader = body.getReader()
      for (;;) {
        // 🔴 **只有 `read()` 的 reject 就地包成 ApiError('INVALID_BODY')**，不要图省事包整段循环。
        // 判据不是"归因更好看"，是 `lib/errors.ts` 的兜底分支会做两件事：
        // `console.error('[manager] unhandled error:', err)` + 回 500 `INTERNAL`，而
        // **`INTERNAL` 不在 ErrorCode 枚举里**（那个分支自己的注释写着"这里是防线不是契约"）。
        // ⇒ 一次普通的客户端断连会被记成一条"我没预料到的异常"。一个为正常事件而亮的
        // ERROR 红灯会教会所有人无视它，之后真正的 unhandled bug 就藏进这片噪音里（§73 那族）。
        // 只包 read() 而不是包整段：`sink.write` / 等 finish 那些是真·未预期的 IO 故障，
        // 它们**应该**继续走 500 + unhandled 日志，被一起降级就等于把真故障也藏了。
        // 码选 INVALID_BODY 不新开一个：与 routes/reports.ts:103 对 0 字节上传的用法同形
        // （"调用方给的 body 不可用"），且 CI 的下一步动作（重跑）在 400 下与 500 下一致，
        // 不值得为它扩协议面。
        // 用 reader.read() 自身的返回类型，不引全局类型名：本仓库 tsconfig 不挂 DOM lib，
        // `ReadableStreamReadResult` 那个名字在这儿不可用（运行时是同一个对象）。
        let chunk: Awaited<ReturnType<typeof reader.read>>
        try {
          chunk = await reader.read()
        } catch (readErr) {
          // 只 cancel 流，**不在这里清 .incoming**：清理点唯一，交给下面那个外层
          // `catch (err)`（它会 closeAndRemove 后原样 rethrow，ApiError 因此仍按原样冒出去）。
          // 两层各清一次今天是安全的（closeAndRemove 幂等），但"谁都会顺手再加一次清理"
          // 这种结构将来只要给 closeAndRemove 加个计数指标、或去掉那个 `.catch`，
          // 就会变成隐性双计/抛错——清理点留一个比留两个"反正幂等"更清楚（reviewer 的 nit）。
          await reader.cancel().catch(() => {})
          throw new ApiError(
            'INVALID_BODY',
            '上传被中断：body 流未读完即失败（客户端断连或传输截断），可原样重传。原因: ' +
              (readErr instanceof Error ? readErr.message : String(readErr)),
          )
        }
        const { done, value } = chunk
        if (done) break
        if (!value || value.byteLength === 0) continue
        if (!magicChecked) {
          magicChecked = true
          // gzip 头至少两字节；少于两字节的 body 直接由后面的 size 判成 empty/坏包。
          magicOk = value.byteLength >= 2 && value[0] === GZIP_MAGIC[0] && value[1] === GZIP_MAGIC[1]
          if (!magicOk) {
            await reader.cancel().catch(() => {})
            break
          }
        }
        size += value.byteLength
        if (size > maxBytes) {
          await reader.cancel().catch(() => {})
          await closeAndRemove(sink, incomingAbs)
          return { kind: 'too_large', limitBytes: maxBytes }
        }
        hash.update(value)
        if (!sink.write(value)) {
          await new Promise<void>((r) => sink.once('drain', r))
        }
      }
    }
    sink.end()
    await new Promise<void>((r, rej) => {
      sink.once('finish', r)
      sink.once('error', rej)
    }).catch(() => {})
  } catch (err) {
    // 唯一的清理点：内层 read-catch 只 cancel 不删，靠这里把 .incoming 收掉。
    await closeAndRemove(sink, incomingAbs)
    throw err
  }

  if (!magicOk) {
    await closeAndRemove(sink, incomingAbs)
    return { kind: 'not_gzip' }
  }
  if (size === 0) {
    await closeAndRemove(sink, incomingAbs)
    return { kind: 'empty' }
  }

  const sha256 = hash.digest('hex')
  const relPath = buildRelPath(sha256)
  return { kind: 'ok', sha256, sizeBytes: size, incomingAbs, finalAbs: releaseAbsPath(root, relPath), relPath }
}

/**
 * 放弃并删除一个临时写入流。🔴 **必须先等 `close` 事件再 unlink**，不能 destroy() 完就删。
 *
 * 现场：测"超过 release 专用上限要 413 且不留 .incoming 残留"时真留下了一份残留。
 * 原因是 `createWriteStream` 的 fd 是**异步打开**的——在 open 还在飞的时候 destroy()，
 * Node 仍会把那次 open 完成（文件被创建出来）再关闭，于是先执行的 unlink 删掉的是
 * "还不存在的路径"（被 catch 吞掉），文件在 unlink 之后才出现在磁盘上。
 * `close` 事件保证 fd 已经关掉、不可能再有写入，之后的 unlink 才是终结性的。
 * 这条与 §5.5 那句"超过上限立即中止、删掉 `.incoming`、回 413"直接对应——
 * 不修就是每次超限都在磁盘上留一个无人引用的文件，且没有任何东西会报。
 */
async function closeAndRemove(sink: import('node:fs').WriteStream, path: string): Promise<void> {
  if (!sink.destroyed) sink.destroy()
  // 已 close 的（正常写完那一路）不用等；没 close 的必须等，理由见函数头。
  if (!sink.closed) await new Promise<void>((r) => sink.once('close', r))
  await unlink(path).catch(() => {})
}

export type CommitOutcome =
  /** 这次真的把文件放到位了。 */
  | { kind: 'committed' }
  /**
   * 目标已在——因为路径由 hash 决定，**已在就意味着字节相同**（除 sha256 碰撞，工程上接受），
   * 所以这是幂等成功，且**没有发生任何覆盖**。incoming 已删。
   */
  | { kind: 'already_present' }

/**
 * 把 `.incoming` 发布到最终路径：**`link` 成功或 EEXIST，绝不覆盖已有文件**。见文件头 ②。
 *
 * 用 `link`+`unlink` 而不是 `rename`：rename 会静默替换目标；同目录 hard link 在目标已存在时
 * 报 EEXIST 且对目标文件零影响。link 成功后再 unlink 掉临时名，最终只留一个名字。
 * 同目录是前提（跨设备 link 会 EXDEV）——incoming 与最终路径都在 `objects/<v>/<p>/` 下，
 * 由 stageIncoming 保证同一个目录。
 */
export async function commitIncoming(incomingAbs: string, finalAbs: string): Promise<CommitOutcome> {
  await mkdir(dirname(finalAbs), { recursive: true })
  try {
    await link(incomingAbs, finalAbs)
  } catch (err) {
    if ((err as NodeJS.ErrnoException).code === 'EEXIST') {
      await unlink(incomingAbs).catch(() => {})
      return { kind: 'already_present' }
    }
    throw err
  }
  await unlink(incomingAbs).catch(() => {})
  return { kind: 'committed' }
}

export async function removeQuiet(abs: string): Promise<void> {
  await unlink(abs).catch(() => {})
}

/**
 * 打开一个 asset 读流。**返回 null 表示"文件不存在"**——调用方必须把它翻成
 * `CLIENT_RELEASE_FILE_MISSING`（503），**绝不能退化成一个"换个版本"的分支**：
 * DB 指针说这个版本在、盘上不在，是损坏，不是"暂时没有"（24 §5.3 表格里 ❌ 那两行）。
 *
 * 同时返回**底层 node ReadStream**：§5.4 要求释放与计数绑在这个对象的 `close`/`error` 上，
 * 绑在包装后的 web stream 上就拿不到那些事件了（web stream 的 cancel 与 node 的 destroy
 * 之间的对应关系不是公开保证）。
 */
export async function openReleaseStream(
  root: string,
  relPath: string,
): Promise<{ stream: ReadableStream<Uint8Array>; nodeStream: import('node:fs').ReadStream; sizeBytes: number } | null> {
  const abs = releaseAbsPath(root, relPath)
  let sizeBytes: number
  try {
    sizeBytes = (await stat(abs)).size
  } catch (err) {
    const code = (err as NodeJS.ErrnoException).code
    if (code === 'ENOENT') return null
    throw err
  }
  const nodeStream = createReadStream(abs)
  // 同 report-store.ts：@types/node 的 ReadableStream 与 DOM lib 的名义不同源，运行时同一个对象。
  const { Readable } = await import('node:stream')
  return { stream: Readable.toWeb(nodeStream) as unknown as ReadableStream<Uint8Array>, nodeStream, sizeBytes }
}

// ─────────────────────────────────────────────
// 下载并发保护（24 §5.4）
// ─────────────────────────────────────────────

/**
 * 进程内并发下载信号量。
 *
 * 🔴 **释放点必须绑在底层 node ReadStream 的 `close`/`error` 上，不能是 handler 的
 * `finally`**——24 §三 记的第三次推翻：Hono handler `return Response` 之后字节才**开始**发送，
 * 用 try/finally 包 handler 等于"响应对象刚构造完就把计数减掉"，限流形同虚设，
 * 而这个失效**完全不响**：并发真的打满时表现只是磁盘带宽和 fd 数涨上去。
 *
 * 计数分 started/completed/aborted 三类，字节按**实际发送**计——一开始就把 Content-Length
 * 记进流量会把一个中途断掉的下载算成一次完整传输（24 §5.4 点名的那件事）。
 */
export class DownloadSemaphore {
  #max: number
  #active = 0
  #started = 0
  #completed = 0
  #aborted = 0
  #sentBytes = 0

  constructor(max: number = CLIENT_DOWNLOAD_MAX_CONCURRENT) {
    this.#max = max
  }

  /** 拿到许可返回一个**只生效一次**的 release；拿不到返回 null（调用方回 429 + Retry-After）。 */
  acquire(): (() => void) | null {
    if (this.#active >= this.#max) return null
    this.#active += 1
    this.#started += 1
    let released = false
    return () => {
      // 只释放一次：close 和 error 在同一次异常里可能都会来（node 的 ReadStream 在 destroy
      // 路径上先 error 后 close），少减一次就是永久泄漏一个槽位——几次之后下载功能整体 429，
      // 而现象是"没人能下载 CLI"，看不出跟某一次客户端提前断开有任何关系。
      if (released) return
      released = true
      this.#active -= 1
    }
  }

  /**
   * 给一次真实下载接上计数与释放。**绑的是底层文件流的 close/error**——24 §5.4 点名的
   * 那个坑（绑 handler 生命周期会测出"看起来在限流、其实没限"）。
   *
   * completed / aborted 的区分也来自这里：正常读到底 → close 且未 error = completed；
   * error 先到（客户端断开、IO 故障）= aborted。字节只按实际 `data` 累计。
   */
  trackFile(nodeStream: import('node:fs').ReadStream, release: () => void): void {
    let terminalSeen = false
    nodeStream.on('data', (chunk: Uint8Array | string) => {
      // ReadStream 未设 encoding，chunk 恒为 Buffer；写成联合类型只为让签名读起来不撒谎。
      this.#sentBytes += typeof chunk === 'string' ? Buffer.byteLength(chunk) : chunk.byteLength
    })
    nodeStream.on('error', () => {
      if (terminalSeen) return
      terminalSeen = true
      this.#aborted += 1
      release()
    })
    nodeStream.on('close', () => {
      if (terminalSeen) return
      terminalSeen = true
      this.#completed += 1
      release()
    })
  }

  /** 测试/运维观测：当前占位与累计分类计数。24 §5.4 要求这三类分开计，不能只有一个"总数"。 */
  stats(): { active: number; started: number; completed: number; aborted: number; sentBytes: number; max: number } {
    return { active: this.#active, started: this.#started, completed: this.#completed, aborted: this.#aborted, sentBytes: this.#sentBytes, max: this.#max }
  }

  /** 测试注入口：把并发上限改成 1 之类，好真的把 429 那条路径跑到。 */
  setMax(max: number): void {
    this.#max = max
  }
}

// ─────────────────────────────────────────────
// 镜像内置种子（24 §5.3）的输入形态
// ─────────────────────────────────────────────

/**
 * `package-client-release` 产出、被 COPY 进镜像 `/app/client-releases-seed/` 的 manifest。
 *
 * ⚠️ **这是构建产物契约，不是 wire 协议**：它只在"同一个 tag 的 CI 产物 → 同一个 tag 的镜像"
 * 之间流转，从不经由 HTTP，client/runner 侧也没有对应类型。所以它**故意不进** manager/schema/
 * （那里的东西会被 generate-schema.ts 喂给 typify 生成 Rust 类型），留在 store 层本地定义。
 * 格式改动必须同步 24 §6.3 那个 CI job——两处不同步的后果是"启动期种子导入静默失败"。
 */
/** sha256 十六进制小写 64 位。zod v3 没有 `z.hex()`，这里用正则显式写死（大小写也算格式）。 */
const sha256Hex = z.string().regex(/^[0-9a-f]{64}$/, 'sha256 必须是 64 位小写十六进制')

/** manifest 里一个平台的条目。⚠️ 见下面 SeedAssetEntry 注释：三个字段全是**对 .gz 本身**成立。 */
const seedAssetEntry = z.object({
  // 相对于**种子根目录**的文件名（如 `forge-macos-arm64.gz`），不带子目录。
  file: z.string().min(1),
  sha256: sha256Hex,
  sizeBytes: z.number().int().nonnegative(),
})

export const seedManifest = z.object({
  // 契约版本。CI 侧（`package-client-release`，verify-real-build 实现）从 1 起。
  // 认不出来的一律拒绝导入而不是"尽力解析"——种子导入失败是响亮退出，猜错形状成功导入
  // 才是灾难（会把一份结构上不对的东西 published 出去）。
  schemaVersion: z.literal(1),
  // 🔴 必须是**已去 v** 的严格 X.Y.Z（24 §6.2："CI 在 package-client-release 阶段就把 v
  // 去掉写进 manifest，后续所有环节都不用再猜"）。这里再加一道 canonical 校验，不靠 CI 自觉。
  // 同一份 manifest 里另有 `versionTag`（带 v 的原样 tag）——manager **不读它**，
  // 存在意义是给人核对，不要拿它当 version 用。
  version: z.string().regex(/^\d+\.\d+\.\d+$/, 'seed manifest 的 version 必须是去掉前导 v 的 X.Y.Z'),
  commitSha: z.string().min(1).optional(),
  shortSha: z.string().min(1).optional(),
  pipelineId: z.string().min(1).optional(),
  // ⚠️ key 是 **platforms**，不是 assets——2026-09-04 与 CI 侧（verify-real-build）对齐后的
  // 定稿字段名。这个形状由 CI 的 jq 组装产出，改这里之前先看 CI，两边不一致的后果不是
  // 报错而是**每次启动都失败**（zod parse 不过 → 按 §5.3 直接不 serve()）。
  platforms: z.object({
    // 🔴 **三个平台一律 `.optional()`——"哪些平台是必需的"这件事，这里【一个字都不说】。**
    //
    // 唯一判据是 `REQUIRED_CLIENT_RELEASE_PLATFORMS`，由 `importEmbeddedSeedOnStartup`
    // 在**任何写入之前**按结果查一遍（那道检查必须存在，且必须有判别力）。
    //
    // 【为什么不在 zod 里写 required——这是 2026-09-12 改的，原来 macos/linux 是必填】
    // 那样等于把"必需平台集合"抄了第二份：它和 `REQUIRED` 常量会各走各的，而**两份不一致时
    // 没有任何东西会响**。具体两个后果，都在"把 linux-aarch64 提进 REQUIRED"那一天发生：
    //   ① 忘了同步删 `.optional()` ⇒ 种子安静导入一条缺 aarch64 的 release 并直接标 published
    //      （这条路径绕过 finalize）；
    //   ② 反过来，也**没有办法**只改常量就完成提升。
    // 更要命的是：只要 zod 自己还写着 required，导入函数里那道按结果判的检查就**永远触发不到**
    // （缺必需的平台在 parse 阶段就抛了），于是"给它写个测试看它会不会红"这件事根本不成立
    // ——守卫和它的测试会一起变成摆设。⇒ 必需性只能有一处真相源，就是那个常量。
    //
    // ⚠️ 两个方向的可回滚性靠的是**两件不同的事**，别把其中一件当成两件都管：
    //   新 manifest → 老 manager：靠 `z.object` 默认**剥掉**未知键，所以这里**不要加 .strict()**
    //                              （`.strict()` 会让老 manager 对带 aarch64 的 manifest 直接抛错）。
    //   老 manifest → 新 manager：靠的正是这些 `.optional()`（老 manifest 没有 aarch64 这个键）。
    // ⚠️ `seedAssetEntry` 仍然逐个校验**出现了的**条目（file/sha256/sizeBytes 的形状），
    //   `.optional()` 只是不要求它出现，不是不校验它。
    'macos-arm64': seedAssetEntry.optional(),
    'linux-x86_64': seedAssetEntry.optional(),
    'linux-aarch64': seedAssetEntry.optional(),
    // 2026-09-14 加 `windows-x86_64`：**同样 `.optional()`**，理由与上面 aarch64 逐字相同
    // ——历史 manifest 里没有这个键，要求它出现就等于让"所有老 tag 的镜像起不来"。
    'windows-x86_64': seedAssetEntry.optional(),
    // 2026-12-01 加 `macos-x86_64`（Intel Mac）：同样只进 KNOWN、不进 REQUIRED。
    'macos-x86_64': seedAssetEntry.optional(),
  }),
})
/**
 * 启动期种子的输入契约（`package-client-release` 产出、COPY 进镜像）。
 *
 * 🔴 **`file`/`sha256`/`sizeBytes` 三个字段全部是对 `.gz`（压缩后）这个文件本身成立的**，
 * 不是解压后的二进制。manager 落盘前重算 hash 时必须同样**直接对 .gz 字节算**——
 * 先解压再算会稳定判成"与 manifest 不一致"，于是每次启动都失败（不是偶发，是 100%）。
 * 这条与 §5.2 PUT 侧同构：PUT 收的就是 gzip 裸字节流，算的也是它的 hash。
 */
export type SeedManifest = z.infer<typeof seedManifest>
