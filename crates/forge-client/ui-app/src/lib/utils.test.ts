import { describe, expect, it } from 'vitest'
import { presetBlocks, splitArgv } from './utils'
import type { PresetTask } from './types'

/**
 * 命令输入框 → argv。
 *
 * 🔴 这一层的失败形态是**静默跑出另一个命令**：切错了不会有任何东西报错，
 * 只有构建结果不对时才看得出来。所以逐条钉：引号、转义、空白、以及"宁可报错不猜"。
 */
describe('splitArgv', () => {
  const ok = (s: string): string[] => {
    const r = splitArgv(s)
    expect(r.error, `${s} 不该解析失败`).toBeNull()
    return r.argv
  }

  it('普通按空白切，连续空白当一个分隔，两端空白忽略', () => {
    expect(ok('./gradlew :app:assembleDebug')).toEqual(['./gradlew', ':app:assembleDebug'])
    expect(ok('  a   b\tc \n d ')).toEqual(['a', 'b', 'c', 'd'])
  })

  it('🔴 双引号里的空格不切（`-Pfoo="a b"` 是一个参数）', () => {
    expect(ok('-Pfoo="a b" x')).toEqual(['-Pfoo=a b', 'x'])
    expect(ok('"a b c"')).toEqual(['a b c'])
  })

  it('单引号同理，且里面的反斜杠**原样**（与 shell 一致）', () => {
    expect(ok("'a b' 'c\\d'")).toEqual(['a b', 'c\\d'])
  })

  it('双引号里 `\\"` 与 `\\\\` 是转义，其余反斜杠原样保留', () => {
    expect(ok('"a\\"b"')).toEqual(['a"b'])
    expect(ok('"a\\\\b"')).toEqual(['a\\b'])
    // `\n` 在双引号里不是换行——我们不做 C 风格转义
    expect(ok('"a\\nb"')).toEqual(['a\\nb'])
  })

  it('空引号是一个**空参数**（不是"没有参数"）', () => {
    expect(ok('a "" b')).toEqual(['a', '', 'b'])
    expect(ok('""')).toEqual([''])
  })

  it('不做任何展开：`$VAR` / `~` / `*` 按字面量', () => {
    expect(ok('echo $HOME ~/*.txt')).toEqual(['echo', '$HOME', '~/*.txt'])
  })

  it('🔴 未闭合的引号 ⇒ 报错，**不猜**（两种猜法跑出的是两个不同的命令）', () => {
    const r = splitArgv('-Pfoo="a b')
    expect(r.error).toContain('引号')
    expect(splitArgv("it's").error, '单引号同理').toContain('单引号')
  })

  it('🔴 结尾的反斜杠 ⇒ 报错（它后面没有可转义的字符）', () => {
    expect(splitArgv('a b\\').error).toContain('反斜杠')
  })

  it('解析失败时仍给出**已经切出来的那部分**（供界面展示，不用于提交）', () => {
    const r = splitArgv('a b "unterminated')
    expect(r.error).toBeTruthy()
    expect(r.argv).toEqual(['a', 'b'])
  })

  it('空串 ⇒ 空 argv，不算错误（调用方靠长度判"没填"）', () => {
    expect(splitArgv('')).toEqual({ argv: [], error: null })
    expect(splitArgv('   ')).toEqual({ argv: [], error: null })
  })
})

/**
 * 预设可用性：**两类原因互补，都要出现**。
 *
 * ① 本阶段（2B 的 task 第 1 段）执行链路的限制（钩子 / 准备步骤 / 多步 / 没主步骤）；
 * ② **提交必然被 manager 拒**（缺 `image` 且没有 `tags`）——判据是服务端给的
 *    `missingRequired`，**不是** `image === null`（见下面那条"合法"的用例）。
 *
 * ⚠️ 判据一律断言在**返回的数组**上（`presetBlocks`），不图省事只测"第一个原因"。
 */
describe('presetBlocks', () => {
  const base: PresetTask = { name: 'build', steps: [['./gradlew', 'assemble']] }
  const has = (t: PresetTask, needle: string): boolean => presetBlocks(t).some((x) => x.includes(needle))

  it('单步、无 prepare、无钩子、声明了 image ⇒ 可提交', () => {
    expect(presetBlocks(base)).toEqual([])
    expect(presetBlocks({ ...base, prepare: [], artifacts: ['out.apk'] })).toEqual([])
    expect(presetBlocks({ ...base, image: 'build', missingRequired: [], configBlockReason: null })).toEqual([])
  })

  it('带钩子 ⇒ 拒绝并说明', () => {
    expect(has({ ...base, hasHooks: true }, '钩子')).toBe(true)
  })

  it('带准备步骤 ⇒ 拒绝并说明条数', () => {
    expect(has({ ...base, prepare: [['git', 'fetch'], ['npm', 'ci']] }, '2 条准备步骤')).toBe(true)
  })

  it('多步 ⇒ 拒绝并说明条数（本阶段只支持单步）', () => {
    expect(has({ ...base, steps: [['a'], ['b']] }, '多步')).toBe(true)
  })

  it('没有主步骤 ⇒ 拒绝（这是配置写坏了，不是能力边界）', () => {
    expect(has({ ...base, steps: [] }, '没有主步骤')).toBe(true)
    expect(has({ name: 'x' }, '没有主步骤')).toBe(true)
  })

  it('缺 image 且没有 tags ⇒ 拒绝，且**照用服务端原话**', () => {
    const reason = '这个 task 没声明 `image` 也没声明 `tags`：无镜像的构建必须用 tags 定向…'
    expect(
      presetBlocks({
        ...base,
        image: null,
        tags: [],
        missingRequired: ['tags'],
        configBlockReason: reason,
      }),
    ).toEqual([reason])
  })

  it('🔴 没 image 但**有 tags** ⇒ **可提交**（host executor 是合法的）', () => {
    // 这条防的是最顺手的那个笨实现：`image == null ⇒ 不能提交`。
    // 服务端对这种 task 给的 `missingRequired` 是 `[]`，界面必须听它的。
    expect(presetBlocks({ ...base, image: null, tags: ['macos'], missingRequired: [], configBlockReason: null })).toEqual([])
    // 反例对照：同样 `image: null`，但服务端说缺字段 ⇒ 才拒绝。
    expect(presetBlocks({ ...base, image: null, tags: [], missingRequired: ['tags'], configBlockReason: 'r' })).toHaveLength(1)
  })

  it('🔴 服务端原话**逐字照用**（含"另一种修法"那句，别截断）——用真 daemon 抓到的那句', () => {
    const out = presetBlocks({ ...base, missingRequired: ['tags'], configBlockReason: '这个 task 没声明 `image`，也没声明 `tags`：无镜像的构建必须用 tags 定向到装了 host executor 的机器（manager 的拒绝也会指向 tags），否则提交会被拒（INVALID_BODY）。另一种修法是给这个 task 声明 `image`，让它走容器执行。' })
    expect(out).toEqual(['这个 task 没声明 `image`，也没声明 `tags`：无镜像的构建必须用 tags 定向到装了 host executor 的机器（manager 的拒绝也会指向 tags），否则提交会被拒（INVALID_BODY）。另一种修法是给这个 task 声明 `image`，让它走容器执行。'])
    // 那句里同时给了两条修法，界面照用才不会把人引偏。
    expect(out[0]).toContain('另一种修法')
  })

  it('服务端说缺字段但没给原话 ⇒ 自己拼一句，且**不许是空串**', () => {
    const out = presetBlocks({ ...base, missingRequired: ['tags'], configBlockReason: null })
    expect(out).toHaveLength(1)
    expect(out[0]).toContain('tags')
    // 🔴 兜底**不许按字段名开处方**：字段名不是唯一修法（声明 image 也合法）⇒ 不能出现"请声明 tags"。
    expect(out[0], '兜底里不许出现祈使式补救指引').not.toContain('请声明')
    expect(out[0]?.trim().length ?? 0).toBeGreaterThan(0)
  })

  it('两类同时命中 ⇒ **两条都要在**（只显示一条会漏掉另一类）', () => {
    const out = presetBlocks({ ...base, hasHooks: true, missingRequired: ['tags'], configBlockReason: '缺 tags' })
    expect(out, '钩子那条 + 缺字段那条').toHaveLength(2)
    expect(out.some((x) => x.includes('钩子'))).toBe(true)
    expect(out).toContain('缺 tags')
  })
})
