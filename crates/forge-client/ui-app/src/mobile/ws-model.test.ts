/**
 * `buildWsPageProps` 的单测。**纯函数，全部假数据**——不碰 daemon、不碰 React（14 号 §4.4）。
 *
 * 断言口径与 `HomeLists.test.tsx` / `LogPaneM.test.tsx` 一致：**凡是有纯函数出处的一律对拍，
 * 不硬编码字面量**（硬编码会把"和共享判据同源吗"变成"和我抄的一样吗"）。
 * 无记录时对齐到 `statusVisual('unknown')`，其余设计稿规定的退化值（如 `—`）也没有别的出处。
 */
import { describe, expect, it } from 'vitest'

import { fmtDayTime } from '@/lib/format'
import { folderKey } from '@/lib/side-sort'
import { jobVisual, statusVisual, workspaceStats } from '@/lib/status'
import type { Job } from '@/lib/types'

import { cmdShort, durOf, statLine } from './HomeLists'
import { buildWsPageProps, latestJobOf, type WsCallbacks } from './ws-model'

const NOW = new Date('2026-09-14T10:00:00').getTime()
const D = '/Users/dev/acme-appProjects'

/** 与 `HomeLists.test.tsx:24` 同款：`Job` 的字段几乎全是可选的，只把要断言的写出来。 */
const job = (over: Partial<Job> & { id: string }): Job => ({ lastEventAt: NOW - 1000, ...over })

/** `app_a` 两条（新的在前，与 `displayJobs` 的倒序一致）+ `app_b` 一条 + 一个 **cwd 为空**的。 */
const A_NEW = job({
  id: 'j_a_new', cwd: `${D}/app_a`, project: 'acme-app', command: ['./gradlew', ':app:assembleDebug'],
  status: 'succeeded', startedAt: NOW - 60_000, finishedAt: NOW - 30_000,
})
const A_OLD = job({
  id: 'j_a_old', cwd: `${D}/app_a`, project: 'acme-app', command: ['./gradlew', ':app:assembleRelease'],
  status: 'failed', startedAt: NOW - 600_000, finishedAt: NOW - 400_000,
})
const B_NEW = job({
  id: 'j_b_new', cwd: `${D}/app_b`, project: 'acme-app', command: ['./gradlew', ':sdk:assembleRelease'],
  status: 'succeeded', startedAt: NOW - 30_000, finishedAt: NOW - 20_000,
})
/** 🔴 专门用来钉 `folderKey` 那个坑：cwd 为空时它落在**空串**桶里，而 `HomeLists` 里
 *  那个同名局部函数给 `'—'`。用错哪个，这个 job 就会"列表里有、点进去空的"。 */
const NO_CWD = job({ id: 'j_nocwd', cwd: '', command: ['./gradlew', 'tasks'] })

const ALL: Job[] = [A_NEW, A_OLD, B_NEW, NO_CWD]

/** 记录三个回调各收到了什么。 */
function spy() {
  const calls: string[] = []
  let rerun: Job | null | undefined
  let newBuild: Job | null | undefined
  const cb: WsCallbacks = {
    onRerun: (last) => { rerun = last; calls.push('rerun') },
    onNewBuild: (last) => { newBuild = last; calls.push('new') },
    onPickJob: (id) => { calls.push(`pick:${id}`) },
    onOpenMenu: () => { calls.push('menu') },
  }
  return { calls, cb, rerun: () => rerun, newBuild: () => newBuild }
}

describe('buildWsPageProps · 选目录', () => {
  it('只收该目录的 job，且**保持传入顺序**（不在这里重排）', () => {
    const p = buildWsPageProps(ALL, 'app_a', NOW, spy().cb)
    expect(p.jobs.map((j) => j.id)).toEqual(['j_a_new', 'j_a_old'])
    // 正对照：另一个目录的行一条都不许混进来（否则上面那条只证明了"拿了前两条"）。
    expect(p.jobs.map((j) => j.id)).not.toContain('j_b_new')
  })

  it('🔴 目录名走 `folderKey`：cwd 为空的 job 落在**空串**桶里，不在 `—` 桶里', () => {
    const p = buildWsPageProps(ALL, folderKey(NO_CWD), NOW, spy().cb)
    expect(p.jobs.map((j) => j.id)).toEqual(['j_nocwd'])
    // 正对照：两个同名函数在这个输入上**必须**给不同答案，否则这条测不出任何东西
    //（`HomeLists.tsx:57` 的局部 `folderOf` 给 `'—'`，`lib/side-sort.ts:86` 给 `''`）。
    expect(folderKey(NO_CWD)).toBe('')
    expect(folderKey(NO_CWD)).not.toBe('—')
  })
})

describe('buildWsPageProps · 顶部卡片', () => {
  it('点与 cwd 取**最近一条**（不是最老那条，也不是别的目录的）', () => {
    const p = buildWsPageProps(ALL, 'app_a', NOW, spy().cb)
    const v = jobVisual(A_NEW, NOW)
    expect(p.dotClass).toBe(v.dotClass)
    expect(p.dotStatus).toBe(v.status)
    expect(p.cwd).toBe(`${D}/app_a`)
    // 正对照：两条记录的视觉结论必须不同，否则上面对拍在任何实现下都成立。
    expect(jobVisual(A_NEW, NOW).dotClass).not.toBe(jobVisual(A_OLD, NOW).dotClass)
  })

  it('rate / avg 来自 `statLine(workspaceStats(该目录的行))`（对拍，不硬编码）', () => {
    const p = buildWsPageProps(ALL, 'app_a', NOW, spy().cb)
    const want = statLine(workspaceStats([A_NEW, A_OLD]))
    expect(p.rate).toBe(want.rate)
    expect(p.avg).toBe(want.avg)
    // 正对照：这组样本必须**算得出**成功率与平均耗时（都是 `—` 的话对拍是空转的）。
    expect(want.rate).not.toBe('—')
    expect(want.avg).not.toBe('—')
  })

  it('无记录（含 deep link 到一个不存在的目录）：退化成设计稿那两个值，行空、cwd 空串', () => {
    const p = buildWsPageProps(ALL, 'no_such_folder', NOW, spy().cb)
    expect(p.jobs).toEqual([])
    expect(p.cwd).toBe('')
    // 无记录时退化为 statusVisual('unknown')。
    expect(p.dotClass).toBe(statusVisual('unknown').dotClass)
    expect(p.dotStatus).toBe('unknown')
    expect(p.rate).toBe('—')
    expect(p.avg).toBe('—')
  })
})

describe('buildWsPageProps · 记录行', () => {
  it('每行的四个文案字段全部来自共享函数（对拍，不硬编码）', () => {
    const p = buildWsPageProps(ALL, 'app_a', NOW, spy().cb)
    const src = [A_NEW, A_OLD]
    p.jobs.forEach((row, i) => {
      const j = src[i]!
      expect(row.cmdShort).toBe(cmdShort(j))
      expect(row.dur).toBe(durOf(j, NOW))
      expect(row.stateLabel).toBe(jobVisual(j, NOW).label)
      expect(row.dotClass).toBe(jobVisual(j, NOW).dotClass)
      expect(row.dotStatus).toBe(jobVisual(j, NOW).status)
    })
  })

  it('id 逐行对上（正对照：写成"每行都给第一条的 id"会被这条打死）', () => {
    const p = buildWsPageProps(ALL, 'app_a', NOW, spy().cb)
    expect(p.jobs.map((j) => j.id)).toEqual(['j_a_new', 'j_a_old'])
  })

  it('🔴 `atOf` 的两个字段顺序不能反：同时存在时取 `lastEventAt`', () => {
    // 这两个字段语义不同（前者是事件时刻、后者是 meta 接收时刻），而 `lib/status.ts:31`
    // 用的是【反过来】的顺序——所以"写反了"是另一种看起来同样合理的写法。
    // 没有这条测试的话，把它改成 `lastEventAtMs ?? lastEventAt` **不会有任何东西红**（§118），
    // 只会静默显示另一个时间。
    const a = new Date('2026-09-14T05:10:00').getTime()
    const b = new Date('2026-09-14T05:40:00').getTime()
    const j = job({
      id: 'j_order', cwd: `${D}/app_a`, command: ['./gradlew', 'tasks'], status: 'succeeded',
      startedAt: a - 1000, finishedAt: a, lastEventAt: a, lastEventAtMs: b,
    })
    const p = buildWsPageProps([j], 'app_a', NOW, spy().cb)
    expect(p.jobs[0]!.time).toBe(fmtDayTime(a, NOW))
    // 正对照：两个候选值渲染出来必须不同，否则上一条断言区分不了顺序。
    expect(fmtDayTime(a, NOW)).not.toBe(fmtDayTime(b, NOW))
  })

  it('`time` 用 `fmtDayTime`（今天只给时刻，54 分钟前的还是 `HH:MM`）', () => {
    const p = buildWsPageProps(ALL, 'app_a', NOW, spy().cb)
    // 两条的 lastEventAt 都在今天 ⇒ 形态是「HH:MM」。不断言具体字符串（那会随 `nowMs` 漂），
    // 只断言形态与"不是占位符"。
    for (const row of p.jobs) {
      expect(row.time).toMatch(/^\d{2}:\d{2}$/)
    }
  })
})

describe('latestJobOf（顶栏标题与页内顶部共用同一个答案）', () => {
  it('取该目录最近一条；该目录没有记录时给 null', () => {
    expect(latestJobOf(ALL, 'app_a')?.id).toBe('j_a_new')
    expect(latestJobOf(ALL, 'app_b')?.id).toBe('j_b_new')
    expect(latestJobOf(ALL, 'no_such_folder')).toBeNull()
    // 正对照：`ALL[0]` 是 `app_a` 那条 ⇒ "永远返回全局第一条"的实现会在第二行红。
    expect(ALL[0]!.id).not.toBe('j_b_new')
  })
})

describe('buildWsPageProps · 三个动作', () => {
  it('各自交出去的是：最近一条 / **完整 cwd** / 被点那一行的 id', () => {
    const s = spy()
    const p = buildWsPageProps(ALL, 'app_a', NOW, s.cb)
    p.onRerun()
    p.onNewBuild()
    p.onPickJob('j_a_old')
    expect(s.calls).toEqual(['rerun', 'new', 'pick:j_a_old'])
    expect(s.rerun()?.id).toBe('j_a_new')     // 「重跑上次」= 最近一条
    // 🔴 `onNewBuild` 交出去的是**整条 job**，不是 cwd 字符串——因为契约要求预填
    // 「cwd **+ 上次命令**」，而 cwd 装不下命令（`openTermFor` 要的正是这条 job）。
    expect(s.newBuild()?.id).toBe('j_a_new')
    expect(s.newBuild()?.cwd).toBe(`${D}/app_a`)   // 完整路径，不是目录名（原型给的才是目录名）
    expect(s.newBuild()?.command).toEqual(['./gradlew', ':app:assembleDebug'])
  })

  it('无记录时：`onRerun` 收到 `null`（外壳据此 toast）、`onNewBuild` 收到空串', () => {
    const s = spy()
    const p = buildWsPageProps(ALL, 'no_such_folder', NOW, s.cb)
    p.onRerun()
    p.onNewBuild()
    expect(s.rerun()).toBeNull()
    expect(s.newBuild()).toBeNull()
  })
})
