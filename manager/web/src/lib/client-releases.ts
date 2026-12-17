// manager/web/src/lib/client-releases.ts —— CLI 发布页的纯展示计算（无 DOM，可单测）
//
// 【判据归服务端，这里只做"怎么摆"】docs/design/24 §六.4 要的"显眼展示 staged 未 activate"，
// 以及"当前对外生效的是哪个版本"，**服务端已经在 GET /api/client-releases 里算好**
// （`stagedCount` / `latest`，见 manager/schema/api.ts 里 listClientReleases 的注释：
// 自己算会跟服务端算的不一致，也不该把判据散到浏览器里）。所以本文件刻意**不**再去
// 自己筛 published 里语义最大的一条、也不自己数 staged 有几个——那两份真相会漂。
// 这里只留三件确实属于展示层的事：
//   ① 核一条 staged 的两个平台是否齐全（不齐 = 后端违约，要标出来而不是从列表里消失）；
//   ② 状态 / 来源的中文标签（未知值如实回显，不翻译成一个猜测）；
//   ③ 服务端给的计数/指针与 items 对不上时，把矛盾原样说出来（§㊺：探针只打结论时，
//      坏掉了也没人知道——这里同理，页面自己"圆"过去就是一种坏）。
//
// 🔴 本文件**不做任何版本号比较**（先前有的 compareReleaseVersions / newestStagedVersion 已删，
// 2026-09-04 按 verify-data-layer 给的判据）。`latest` 的定义是"published 里 version 语义最大的
// 一条"，而这个比较不能用字典序（`'0.10.0' < '0.9.0'` 按字符串序成立），服务端已有唯一实现
// `manager/src/lib/client-release-store.ts::compareVersions`（PUT 校验、latest、CAS 三处共用）。
// 前端再实现一份的后果不是"算错"，是**两个源给出不同的 latest**：版本号跨过 0.9 → 0.10 那天，
// 管理页显示的"当前生效版本"会安静地停在 0.9.x，而公开的 /v1/client/latest 是对的——排障的人
// 恰恰会拿管理页那个当真相。同一个判断只该有一处。横幅上因此只写条数、不写"是哪一条"。

import type { ClientReleaseRecord } from '@schema'

/**
 * 判"**能不能发布**"的平台集合 = 服务端的 `REQUIRED_CLIENT_RELEASE_PLATFORMS`（docs/design/24
 * §五.1）。**不是**"有哪些平台"——那是 `KNOWN`（见下）。
 *
 * 🔴 **为什么这里必须是 REQUIRED 而不是"全部已知平台"**：`linux-aarch64`、`windows-x86_64` 与 `macos-x86_64`
 * 现在都只进 KNOWN，一条只有两个平台的历史 release（v0.14.x 及以前全部是这一形态）在这里必须
 * 判成"齐"。用 KNOWN 的后果不是报错，是**所有历史版本在页面上被标成"后端违约"、发布按钮被禁用**。
 * ⚠️ 服务端同名常量在 `manager/src/lib/client-release-store.ts`，两处要同时改；浏览器包
 * 不能 import 那个文件（它会拖进 `node:crypto`/`node:fs`）。
 */
export const FORGE_REQUIRED_CLIENT_PLATFORMS = ['macos-arm64', 'linux-x86_64'] as const

// KNOWN 那一半在这里**故意没有常量**：服务端有 `KNOWN_CLIENT_RELEASE_PLATFORMS`（系统**认识**
// 哪些平台 = 上面这份 REQUIRED 的超集 + `linux-aarch64` + `windows-x86_64` + `macos-x86_64`），而 web 侧不需要它
// ——页面渲染"这条 release 有哪些平台的下载链接"是直接遍历 `item.assets`（pages/releases.tsx），
// 因此**天生覆盖 KNOWN 里的每个平台**，再多一份名单只会多出"新平台加了但页面不显示"的漂移空间。
// ⇒ 在 web 侧，KNOWN 与 REQUIRED 的区别只落在**这一处**：给不给 `item.assets` 里多出来的
// 那个平台判"不齐"。答案是**不给**（extra ≠ incomplete）。

/** REQUIRED 里的平台都有 asset。按 §5.2，`finalize` 只在齐全时才把状态推到 staged，所以**一条
 *  staged 却不齐 = 后端违约**：调用方（页面）据此禁用发布按钮，同时把"平台不齐"标出来——
 *  不能悄悄把它从待发布列表里滤掉，那等于把一次后端故障显示成"一切正常"（§㉟/§㊷）。
 *  ⚠️ 多出来的平台（aarch64）**不影响**这个判定：extra ≠ incomplete。 */
export function hasCompleteAssets(item: ClientReleaseRecord): boolean {
  const got = new Set(item.assets.map((a) => a.platform))
  return FORGE_REQUIRED_CLIENT_PLATFORMS.every((p) => got.has(p))
}

/** "缺哪些必需平台"——只说 REQUIRED 里缺的（aarch64 不在里面，所以它缺了也不影响发布）。 */
export function missingPlatforms(item: ClientReleaseRecord): string[] {
  return FORGE_REQUIRED_CLIENT_PLATFORMS.filter((p) => !item.assets.some((a) => a.platform === p))
}

/** 状态到中文标签（未知值如实回显，不翻译成一个猜测）。 */
export function releaseStateLabel(state: string): string {
  switch (state) {
    case 'uploading':
      return '上传中'
    case 'staged':
      return '待发布（staged）'
    case 'published':
      return '已发布'
    case 'yanked':
      return '已下线'
    default:
      return `未知状态：${state}`
  }
}

export function originLabel(origin: string): string {
  switch (origin) {
    case 'embedded-seed':
      return '镜像内置种子'
    case 'ci':
      return 'CI'
    default:
      return origin
  }
}

/**
 * 服务端给的 `stagedCount` / `latest` 与 `items` 对不上时返回一句话，一致则 null。
 *
 * 【为什么要专门做这个核对】这三个值是服务端**分开算**的（一个计数、一个语义查询、一张列表）。
 * 分开算就有分开错的空间，而页面如果只挑一个来显示，就会把后端的自相矛盾圆成一句看起来
 * 正常的话。看到"有 2 个待发布"却一条都列不出来，人不大会怀疑服务端，只会以为是自己眼瞎——
 * 这正是本仓库反复记的那类"错了但什么都不响"。
 */
export function describeStoreInconsistency(args: {
  items: ClientReleaseRecord[]
  latest: ClientReleaseRecord | null
  stagedCount: number
}): string | null {
  const stagedRows = args.items.filter((i) => i.state === 'staged')
  const publishedRows = args.items.filter((i) => i.state === 'published')
  const notes: string[] = []

  if (args.stagedCount !== stagedRows.length) {
    notes.push(`服务端 stagedCount=${args.stagedCount}，但 items 里的 staged 行有 ${stagedRows.length} 条`)
  }
  if (args.latest === null && publishedRows.length > 0) {
    notes.push(`服务端 latest=null，但 items 里有 ${publishedRows.length} 条 published（${publishedRows.map((r) => r.version).join('、')}）`)
  }
  if (args.latest !== null) {
    if (args.latest.state !== 'published') {
      notes.push(`服务端 latest=${args.latest.version} 的状态是 ${args.latest.state}，不是 published`)
    }
    if (!args.items.some((i) => i.version === args.latest?.version)) {
      notes.push(`服务端 latest=${args.latest.version} 不在 items 列表里`)
    }
  }
  return notes.length === 0 ? null : notes.join('；')
}
