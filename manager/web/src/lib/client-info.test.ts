// manager/web/src/lib/client-info.test.ts
//
// 钉住「客户端信息」区块的三件纯逻辑：`clientGitDirty` 三态、sha 截断、缺失降级。
// 这些是**这个区块里唯一会出错的东西**——组件本身只是查表渲染。
//
// ⚠️ 为什么组件没有测试：`manager/vitest.config.ts` 的 include 只收
// `web/src/lib/**/*.test.ts`，`.tsx` 需要 jsdom + Testing Library 这套本仓库 web/ 没有的基建
// （见该文件注释）。⇒ 所以展示逻辑**必须**留在本文件所测的这一层，写进 .tsx 就等于放弃测试。

import { describe, expect, it } from 'vitest'
import {
  describeClientEnv,
  isClientEnvEmpty,
  resolveGitWorktreeState,
  worktreeCopy,
  worktreeTone,
  type ClientEnvSource,
} from './client-info'

const FULL_SHA = 'c'.repeat(40)

/** 一条"七个字段都上报了"的完整输入。 */
function fullSource(overrides: Partial<ClientEnvSource> = {}): ClientEnvSource {
  return {
    clientVersion: 'v0.14.1-3-gabc1234',
    clientPlatform: 'macos-arm64',
    clientOsVersion: 'macOS 14.5 (23F79)',
    clientGitCommit: FULL_SHA,
    clientGitDirty: false,
    clientInvokedVia: 'cli',
    transport: 'iroh',
    ...overrides,
  }
}

describe('resolveGitWorktreeState：三态', () => {
  it('true ⇒ dirty，false ⇒ clean，null ⇒ unknown（不是 clean！）', () => {
    expect(resolveGitWorktreeState(true)).toBe('dirty')
    expect(resolveGitWorktreeState(false)).toBe('clean')
    expect(resolveGitWorktreeState(null)).toBe('unknown')
  })

  it('undefined（旧 manager 响应没这个键）也 ⇒ unknown', () => {
    expect(resolveGitWorktreeState(undefined)).toBe('unknown')
  })

  // 🔴 这条盯的是一个**具体的错误实现**：`v ?? false`（或 `v === true ? 'dirty' : 'clean'`）。
  //
  // 🔴🔴 **这里刻意【不写"红了几条"】——这个数字在本文件里已经过期过两次了。**
  // 注释先后写过"5 条红""7 条红"，都被实测证实过；后来补上 `showCommitPlaceholder` 那组用例时，
  // 其中有 3 条也会被这两个 mutation 带红 ⇒ 同一段实现、同一个 mutation，数字变成 **8 / 10**。
  // **没有一个东西会在它过期时提醒你**——裸计数是"写下来那一刻的快照"，而测试文件会生长。
  // （2026-09-16 reviewer 独立复测发现，与逻辑无关。⇒ 所以改成只记**谁是直接守卫**。）
  //
  // 只记这两个 mutation 的**形态**与**它们各自的直接守卫**（这部分不随用例增长漂移）：
  //   写法 A：`value === false || value === null` ⇒ clean（只归一 null，undefined 仍走 unknown）
  //           ⇒ 直接守卫是**本条**。
  //   写法 B：`value ?? false` 全归一（null 与 undefined 都变 clean）
  //           ⇒ 直接守卫是**本条 + 「undefined（旧 manager 响应没这个键）也 ⇒ unknown」**。
  //
  // ⚠️ **除直接守卫外还有一批会顺带变红，那不代表防线更宽**——它们的断言里恰好包含这个字段
  // （`describeClientEnv` 的精确 `toEqual`、`isClientEnvEmpty` 的几条、`describeClientEnv 会把
  // 语气/文案一起算好` 等）。⇒ **判断这道防线有多宽，看谁在断言这个性质，不要看红了几条。**
  //
  // ⚠️ **本注释第一版写的是"它能让上面两条全绿，只在这里炸"——那是错的**（两种写法下本条都红）。
  // 更正过程值得记：我实测的是写法 A、reviewer 独立复测报的是写法 B，**两个数都对，因为量的不是
  // 同一个 mutation**。⇒ 记 mutation 必须连着记它的**形态**，否则数字不可复核（§81 那一族）。
  //
  // 为什么值得单独钉：`null` = **没测出来**（不是 git 工程 / git 层不可用），`false` = 测过且干净。
  // 合并之后页面会把"这个目录根本不是 git 仓库"显示成"代码是干净的"——那不是少显示一条信息，
  // 是**给出一个错误的结论**（§㉞）。而且这一格正是排查"构建结果跟预期不一致"时最关键的线索，
  // 一个假的"干净"会把人往完全相反的方向带。
  it('（MUT 反证）null 绝不能被当成 clean —— "没测出来"与"测过且干净"是两条不同的话', () => {
    expect(resolveGitWorktreeState(null)).not.toBe('clean')
    expect(resolveGitWorktreeState(null)).not.toBe('dirty')
    // 与 false 明确区分开：两者必须给出**不同**的结果，否则这道防线是空的。
    expect(resolveGitWorktreeState(null)).not.toBe(resolveGitWorktreeState(false))
  })

  it('三种取值互不相同（否则上面几条断言可能是"碰巧成立"）', () => {
    const all = [
      resolveGitWorktreeState(true),
      resolveGitWorktreeState(false),
      resolveGitWorktreeState(null),
    ]
    expect(new Set(all).size).toBe(3)
  })
})

describe('worktreeTone / worktreeCopy：三态 → 展示（reviewer 复核提出的渲染层盲区）', () => {
  // 【这一组补的是哪个洞】原先"三态 → 页面怎么显示"只活在 `components/client-info-section.tsx`
  // 的三个 `if` 分支里，而渲染层结构性没有测试（`.tsx` 收不进 vitest 的 include，没有 jsdom 基建）。
  // 洞的具体形状：**把 `unknown` 分支删掉、合并进 `clean`，测试会全绿**——页面上"这个目录不是
  // git 仓库"就静默显示成"代码是干净的"。
  // ⇒ 把映射下沉到这一层（可测），组件只做 `Record<语气/文案, …>` 查表，漏一个键是编译错误。

  it('三种状态的语气：dirty ⇒ warning，clean ⇒ neutral，unknown ⇒ muted', () => {
    expect(worktreeTone('dirty')).toBe('warning')
    expect(worktreeTone('clean')).toBe('neutral')
    expect(worktreeTone('unknown')).toBe('muted')
  })

  // 🔴 **本组最重要的一条**：`unknown` 与 `clean` 在**语气**和**文案**上都必须不同。
  // 这两样正是组件实际消费的全部东西（样式表按语气查、文案表按槽位查）——
  // 只要它们不同，"不是 git 仓库"就不可能被渲染成"代码是干净的"。
  it('（MUT 反证）unknown 与 clean 在语气和文案上都必须不同 —— 这就是那个洞的判据', () => {
    expect(worktreeTone('unknown')).not.toBe(worktreeTone('clean'))
    expect(worktreeCopy('unknown', true)).not.toBe(worktreeCopy('clean', true))
    expect(worktreeCopy('unknown', false)).not.toBe(worktreeCopy('clean', false))
  })

  it('三种状态的语气互不相同（否则上面那条可能是"碰巧成立"）', () => {
    const tones = [worktreeTone('dirty'), worktreeTone('clean'), worktreeTone('unknown')]
    expect(new Set(tones).size).toBe(3)
  })

  it('unknown 的两种成因给不同文案槽位（"测了但测不出来" ≠ "根本没上报"）', () => {
    expect(worktreeCopy('unknown', true)).toBe('unknownNotGittish')
    expect(worktreeCopy('unknown', false)).toBe('unknownNotReported')
    expect(worktreeCopy('unknown', true)).not.toBe(worktreeCopy('unknown', false))
  })

  it('dirty / clean 的文案槽位不随有没有 commit 变（这两个状态本来就以有 commit 为前提）', () => {
    expect(worktreeCopy('dirty', true)).toBe('dirty')
    expect(worktreeCopy('dirty', false)).toBe('dirty')
    expect(worktreeCopy('clean', true)).toBe('clean')
    expect(worktreeCopy('clean', false)).toBe('clean')
  })

  it('四个文案槽位互不相同（否则两个状态会渲染出同一句话）', () => {
    const copies = [
      worktreeCopy('dirty', true),
      worktreeCopy('clean', true),
      worktreeCopy('unknown', true),
      worktreeCopy('unknown', false),
    ]
    expect(new Set(copies).size).toBe(4)
  })

  it('describeClientEnv 会把语气/文案一起算好，且与三态一致', () => {
    const dirty = describeClientEnv(fullSource({ clientGitDirty: true }))
    expect([dirty.gitWorktree, dirty.worktreeTone, dirty.worktreeCopy]).toEqual(['dirty', 'warning', 'dirty'])

    const clean = describeClientEnv(fullSource({ clientGitDirty: false }))
    expect([clean.gitWorktree, clean.worktreeTone, clean.worktreeCopy]).toEqual(['clean', 'neutral', 'clean'])

    // 有 commit 但没测出脏不脏 ⇒ "不是 git 工程"那一档，**不是** clean。
    const unknownWithCommit = describeClientEnv(fullSource({ clientGitDirty: null }))
    expect([unknownWithCommit.gitWorktree, unknownWithCommit.worktreeTone, unknownWithCommit.worktreeCopy]).toEqual([
      'unknown',
      'muted',
      'unknownNotGittish',
    ])

    // 连 commit 都没有 ⇒ "未上报"那一档。
    const unknownWithoutCommit = describeClientEnv(fullSource({ clientGitDirty: null, clientGitCommit: null }))
    expect(unknownWithoutCommit.worktreeCopy).toBe('unknownNotReported')
  })

  it('文案槽位的判定看的是**收敛后**的 commit（空串算没上报，不算"有 commit"）', () => {
    // `clientGitCommit: ''` 会被 `orNull` 收敛成 null ⇒ 应该落 `unknownNotReported`，
    // 而不是因为"原始值非 null"就落 `unknownNotGittish`。这一步错了会显示"该目录不是 git 工程"，
    // 而实际上这次压根没上报 commit —— 又是一次"说了但说错了"。
    const s = describeClientEnv(fullSource({ clientGitDirty: null, clientGitCommit: '' }))
    expect(s.clientGitCommit).toBeNull()
    expect(s.worktreeCopy).toBe('unknownNotReported')
  })
})

describe('showCommitPlaceholder：抑制重复的"未上报"，但不能丢信息', () => {
  // 【这条补的是什么】reviewer 复核提出的 pre-existing minor：`clientGitCommit` 缺失时，
  // "本地代码"那一行会渲染出 `<NotReported/>` 占位 **加上** `unknownNotReported` 的文案，
  // 两句一模一样的"未上报"紧挨着。
  //
  // ⚠️ 但修法**不能是"commit 缺失就一律不渲染占位"**——协议允许 `commit 缺失 + dirty 有值`
  // 这种组合，那时 worktree 那边只说"干净"/"有未提交改动"，**占位是唯一说明"commit 没上报"
  // 的地方**，砍掉就是静默丢一条信息。⇒ 只在两者真的会重复时抑制。

  // 🔴 **这条是"过度抑制"（`commit === null`）的直接守卫**，但它不是唯一一条——实测那个
  // mutation 下还有**另外一条**会红：`describeClientEnv：缺失降级` 里那条精确 `toEqual`
  // （它顺带钉住了 `showCommitPlaceholder: false` 这个形状）。
  // ⚠️ **那条守卫是顺带的**：谁把那个 `toEqual` 放宽成 `toMatchObject`、或从期望对象里删掉
  // 这一个键，本 mutation 就只剩本条一条防线了，**而且不会有任何东西提示他**。
  // 写在这里是因为"下一个改测试的人看不出来"（§㊸：红集宽度要写下来，不能靠人回想）。
  it('commit 缺失 + dirty 也没测出 ⇒ 抑制占位（worktree 那侧已经会说"未上报"）', () => {
    const s = describeClientEnv(fullSource({ clientGitCommit: null, clientGitDirty: null }))
    expect(s.worktreeCopy).toBe('unknownNotReported')
    expect(s.showCommitPlaceholder).toBe(false)
  })

  it('commit 缺失但 dirty 有值 ⇒ **保留**占位（它是唯一说明"commit 没上报"的地方）', () => {
    const dirty = describeClientEnv(fullSource({ clientGitCommit: null, clientGitDirty: true }))
    expect([dirty.worktreeCopy, dirty.showCommitPlaceholder]).toEqual(['dirty', true])

    const clean = describeClientEnv(fullSource({ clientGitCommit: null, clientGitDirty: false }))
    expect([clean.worktreeCopy, clean.showCommitPlaceholder]).toEqual(['clean', true])
  })

  it('commit 存在 ⇒ 永远是 false（那一行直接显示 sha，本来就不需要占位）', () => {
    for (const d of [true, false, null] as const) {
      expect(describeClientEnv(fullSource({ clientGitDirty: d })).showCommitPlaceholder).toBe(false)
    }
  })

  // 🔴 **这条抓的是"一律抑制"那种钝修法，不是"把判据简化成 commit === null"**——
  // 名字与注释按实测更正过一次（2026-09-16 两种错误写法各跑一遍）。
  //
  // **同样刻意不写"红了几条"**（理由见上面 `resolveGitWorktreeState` 那条：本文件里计数过期过
  // 两次了）。只记两种写法各自的**直接守卫**：
  //   写法 A  `showCommitPlaceholder: commit === null`（**过度抑制**）⇒ **不含本条**。
  //           直接守卫是「commit 缺失 + dirty 也没测出 ⇒ 抑制占位」（同一个 describe）。
  //   写法 B  `showCommitPlaceholder: false`（**一律抑制**，即"干脆不渲染占位"那种钝修法）
  //           ⇒ **含本条**，与「commit 缺失但 dirty 有值 ⇒ 保留占位」一起。
  //
  // ⚠️ 写法 A 那边还有一条**顺带的**守卫：「七个字段全 null ⇒ 全部收敛成 null / "unknown"」
  // （在**另一个** describe 里，靠那条精确 `toEqual` 钉住这个字段的形状）。**顺带的意思就是
  // 它随时可能没**——谁把那句放宽成 `toMatchObject`、或从期望对象里删掉这一个键，写法 A 就只剩
  // 一条防线，**而且不会有任何东西提示他**。写在这里是因为"下一个改测试的人看不出来"。
  //
  // ⚠️ 本条第一版名字写的是「不能简化成 "commit 缺失"」、注释写的是「只在这里炸」——**两句都不成立**，
  // 是跑 mutation 数红集时发现的：名字指向的那个 mutation 下这条**通过**。
  // ⇒ 所以名字改成了它真正承重的那一个。这条教训值得留意：**一条用例的名字如果指向错误的
  // mutation，它就是"以后整理测试时最容易被误删的那条"**（§㊸ 那条纪律的落点）。
  it('（MUT 反证）不能"一律抑制"——commit 缺失 + dirty 有值时，占位是唯一说明"没上报 commit"的地方', () => {
    // 写成"commit 缺失就一律不渲染占位"看起来更简单、也确实修掉了重复，代价是：这种组合下
    // 那一行会只剩"干净"/"有未提交改动"，**读者不知道 commit 其实没上报**——
    // 不是"说了错的"，是"沉默地少说了一条"，同样是 §㉞ 那一族想防的东西。
    expect(describeClientEnv(fullSource({ clientGitCommit: null, clientGitDirty: false })).showCommitPlaceholder).toBe(true)
    expect(describeClientEnv(fullSource({ clientGitCommit: null, clientGitDirty: true })).showCommitPlaceholder).toBe(true)
  })
})

describe('describeClientEnv：截断与透传', () => {
  it('完整 sha 截成「前 7 位 + …」，跟 workspaces.tsx 展示 syncedCommit 同一口径', () => {
    // 口径来源：`pages/workspaces.tsx:47` 的 `truncateHash(ws.syncedCommit, 7, 0)`。
    // 不另发明第二种短 sha 写法——同一份页面上两种短 sha 会让人以为是不同的东西。
    expect(describeClientEnv(fullSource()).clientGitCommit).toBe('ccccccc…')
  })

  it('比阈值还短的 sha 原样返回（truncateHash 的边界：不补省略号）', () => {
    expect(describeClientEnv(fullSource({ clientGitCommit: 'abc' })).clientGitCommit).toBe('abc')
  })

  it('非空字符串原样透传（含平台与系统版本号这种"不该被归一化"的原文串）', () => {
    const s = describeClientEnv(fullSource())
    expect(s.clientVersion).toBe('v0.14.1-3-gabc1234')
    expect(s.clientPlatform).toBe('macos-arm64')
    expect(s.clientOsVersion).toBe('macOS 14.5 (23F79)')
    expect(s.clientInvokedVia).toBe('cli')
    expect(s.transport).toBe('iroh')
  })

  it('transport=http 也照常透传（不是只有 iroh 才显示）', () => {
    expect(describeClientEnv(fullSource({ transport: 'http' })).transport).toBe('http')
  })
})

describe('describeClientEnv：缺失降级（旧 job 是主路径，不是异常分支）', () => {
  it('七个字段全 null ⇒ 全部收敛成 null / "unknown"，不编哨兵值', () => {
    const s = describeClientEnv({
      clientVersion: null,
      clientPlatform: null,
      clientOsVersion: null,
      clientGitCommit: null,
      clientGitDirty: null,
      clientInvokedVia: null,
      transport: null,
    })
    expect(s).toEqual({
      clientVersion: null,
      clientPlatform: null,
      clientOsVersion: null,
      clientGitCommit: null,
      gitWorktree: 'unknown',
      worktreeTone: 'muted',
      worktreeCopy: 'unknownNotReported',
      showCommitPlaceholder: false,
      clientInvokedVia: null,
      transport: null,
    })
  })

  it('键整个缺席（旧 manager 的响应）也不炸，等价于全 null', () => {
    expect(describeClientEnv({})).toEqual(describeClientEnv({ clientVersion: null }))
  })

  it('空字符串按"没上报"处理，不渲染成空白格子', () => {
    // `''` 与 null 在页面上必须是同一种呈现（"未上报"）。区别对待会渲染出一个空白，
    // 而空白跟"没上报"在视觉上无法区分（§㉟）。
    const s = describeClientEnv(
      fullSource({ clientVersion: '', clientPlatform: '   ', clientOsVersion: '', clientGitCommit: '' }),
    )
    expect(s.clientVersion).toBeNull()
    expect(s.clientPlatform).toBeNull()
    expect(s.clientOsVersion).toBeNull()
    expect(s.clientGitCommit).toBeNull()
  })

  it('前 7 位之外的内容不该被误当成"有值"——空 sha 不会截出 "…"', () => {
    // `truncateHash('')` 的边界：`''.length <= 7+0+1` 成立 ⇒ 原样返回 `''`。
    // 如果这里直接返回结果而不收敛成 null，页面会渲染出一个孤零零的省略号。
    expect(describeClientEnv(fullSource({ clientGitCommit: '' })).clientGitCommit).toBeNull()
  })
})

describe('isClientEnvEmpty：旧 job 与"只上报了一部分"要分开', () => {
  it('七个字段一个都没有 ⇒ true（组件据此只说一句话，不渲染七行"未上报"）', () => {
    expect(isClientEnvEmpty(describeClientEnv({}))).toBe(true)
  })

  it('只要有一个字段有值 ⇒ false（哪怕只有一个）', () => {
    // 逐个验证，避免"只有某几个字段能翻动这个开关"这种半残实现。
    const single: ClientEnvSource[] = [
      { clientVersion: 'v1' },
      { clientPlatform: 'macos-arm64' },
      { clientOsVersion: 'macOS 14.5 (23F79)' },
      { clientGitCommit: 'abc' },
      { clientGitDirty: true },
      { clientGitDirty: false },
      { clientInvokedVia: 'cli' },
      { transport: 'iroh' },
    ]
    for (const one of single) {
      expect(isClientEnvEmpty(describeClientEnv(one)), `${JSON.stringify(one)} 应该让区块非空`).toBe(false)
    }
  })

  it('clientGitDirty=false（测过且干净）也算"有信息"——它跟"没测出来"不是一回事', () => {
    // 这条跟上面那条的 `{ clientGitDirty: false }` 是同一条事实，单独列出来是因为它最容易被
    // 写错成 `clientGitDirty === true` 才计数（那样"测过且干净"会被当成"没上报"）。
    expect(isClientEnvEmpty(describeClientEnv({ clientGitDirty: false }))).toBe(false)
    expect(isClientEnvEmpty(describeClientEnv({ clientGitDirty: null }))).toBe(true)
  })
})
