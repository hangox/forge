import { describe, expect, it } from 'vitest'
import {
  FLAT_GROUP_KEY,
  folderOf,
  groupByProject,
  isBorderlessRow,
  isSideSort,
  orderedWorkspaces,
  readSideSort,
  segmentClass,
  showsGroupHead,
  showsProjectLine,
  SIDE_SORT_DEFAULT,
  SIDE_SORT_KEY,
  SIDE_SORT_LABEL,
  SIDE_SORT_TITLE,
  writeSideSort,
} from './side-sort'
import type { Job } from './types'

/**
 * 两端共用的排序判据（PC + 移动端）。
 *
 * 判据挑的是**"两边会不会分叉"**那几处：折叠与否、行内项目名、首行边框、以及持久化的
 * 容错方向。它们各自都很小，但写两遍就会各偏一点，而现象是"电脑上按项目、手机上按最近"。
 */

const job = (id: string, cwd: string, project: string | null, startedAt: number): Job => ({
  id,
  cwd,
  project,
  status: 'succeeded',
  startedAt,
})

/** 一个最小可用、可控顺序的存储替身（也能模拟"抛异常"的隐私模式）。 */
function fakeStorage(init: Record<string, string> = {}, opts: { throwOnGet?: boolean; throwOnSet?: boolean } = {}) {
  const map = new Map(Object.entries(init))
  return {
    getItem: (k: string) => {
      if (opts.throwOnGet) throw new Error('storage disabled')
      return map.get(k) ?? null
    },
    setItem: (k: string, v: string) => {
      if (opts.throwOnSet) throw new Error('quota')
      map.set(k, v)
    },
    peek: (k: string) => map.get(k) ?? null,
  }
}

describe('side-sort · 持久化', () => {
  it('默认 recent（设计稿 `getItem(...) || "recent"`）', () => {
    expect(readSideSort(fakeStorage())).toBe('recent')
    expect(SIDE_SORT_DEFAULT).toBe('recent')
  })

  it('🔴 读得到就用读到的；**非法值回默认**（不猜、不报错）', () => {
    expect(readSideSort(fakeStorage({ [SIDE_SORT_KEY]: 'project' }))).toBe('project')
    // 手改 localStorage / 旧版本写进去的东西都可能是任意字符串
    expect(readSideSort(fakeStorage({ [SIDE_SORT_KEY]: 'byTime' }))).toBe('recent')
    expect(readSideSort(fakeStorage({ [SIDE_SORT_KEY]: '' }))).toBe('recent')
  })

  it('🔴 存储抛异常（隐私模式/配额满）⇒ 默认值，不抛出去', () => {
    expect(readSideSort(fakeStorage({}, { throwOnGet: true }))).toBe('recent')
    expect(() => writeSideSort('project', fakeStorage({}, { throwOnSet: true }))).not.toThrow()
  })

  it('写回用 `forge.ui.sideSort`（裁定 C6：与 theme/notify 同一命名空间）', () => {
    const s = fakeStorage()
    writeSideSort('project', s)
    expect(s.peek(SIDE_SORT_KEY)).toBe('project')
    expect(SIDE_SORT_KEY).toBe('forge.ui.sideSort')
    // 反向断言：设计稿原文那个键**不该**出现（改名的意义就在这里）
    expect(s.peek('forge.sideSort')).toBeNull()
  })

  it('isSideSort 只认两个字面量', () => {
    expect(isSideSort('recent')).toBe(true)
    expect(isSideSort('project')).toBe(true)
    expect(isSideSort('RECENT')).toBe(false)
    expect(isSideSort(null)).toBe(false)
  })
})

describe('side-sort · 由模式派生的三处显示判据', () => {
  it('组头只在 `project` 显示；行内项目名小字只在 `recent` 显示', () => {
    expect(showsGroupHead('project')).toBe(true)
    expect(showsGroupHead('recent')).toBe(false)
    expect(showsProjectLine('recent')).toBe(true)
    expect(showsProjectLine('project')).toBe(false)
  })

  it('🔴 首行边框只在**平铺**模式去掉（组模式下第一行上面是组头，该有线）', () => {
    expect(isBorderlessRow('recent', 0)).toBe(true)
    expect(isBorderlessRow('recent', 1)).toBe(false)
    expect(isBorderlessRow('project', 0), '组模式第一行要保留上边框').toBe(false)
  })

  it('分段控件两态 class 互斥（选中的那个看起来一样不靠两边各自记）', () => {
    expect(segmentClass(true)).not.toBe(segmentClass(false))
    expect(segmentClass(true)).toContain('bg-background')
    expect(segmentClass(false)).toContain('bg-transparent')
  })

  it('文案与 title 是设计稿逐字', () => {
    expect(SIDE_SORT_LABEL).toEqual({ recent: '最近活动', project: '按项目' })
    expect(SIDE_SORT_TITLE.recent).toBe('按最近一次构建时间平铺排序')
    expect(SIDE_SORT_TITLE.project).toBe('按 git 项目分组')
  })
})

describe('side-sort · orderedWorkspaces', () => {
  it('按目录分桶、保持传入顺序（传入列表已是新→旧 ⇒ 结果就是"最近活动"序）', () => {
    const jobs = [
      job('j1', '/ws/b', 'demo', 300),
      job('j2', '/ws/a', 'demo', 200),
      job('j3', '/ws/b', 'demo', 100),
    ]
    const ws = orderedWorkspaces(jobs, (j) => folderOf(j.cwd))
    expect(ws.map((w) => w.key), 'b 最近动过 ⇒ 排第一').toEqual(['b', 'a'])
    expect(ws[0].jobs.map((j) => j.id)).toEqual(['j1', 'j3'])
  })

  it('🔴 只产出**真的有 job** 的目录（裁定 C4 靠的就是这一点）', () => {
    // 传进来的应当是"当前筛选下可见的 job"；没有可见记录的目录不该凭空出现。
    const jobs = [job('j1', '/ws/a', 'demo', 100)]
    expect(orderedWorkspaces(jobs, (j) => folderOf(j.cwd)).map((w) => w.key)).toEqual(['a'])
    expect(orderedWorkspaces([], (j: Job) => folderOf(j.cwd))).toEqual([])
  })

  it('cwd 为空的记录不进任何桶（不造一个空目录行）', () => {
    const jobs = [{ ...job('j1', '', 'demo', 100) }, job('j2', '/ws/a', 'demo', 90)]
    expect(orderedWorkspaces(jobs, (j) => folderOf(j.cwd)).map((w) => w.key)).toEqual(['a'])
  })

  it('PC 的键是完整 cwd ⇒ 同名不同路径的目录**不合并**', () => {
    const jobs = [job('j1', '/x/A1_1', 'demo', 200), job('j2', '/y/A1_1', 'demo', 100)]
    expect(orderedWorkspaces(jobs, (j) => j.cwd || '').map((w) => w.key)).toEqual(['/x/A1_1', '/y/A1_1'])
  })
})

describe('side-sort · groupByProject', () => {
  const jobs = [
    job('j1', '/ws/g1/a', 'p1', 500),
    job('j2', '/ws/g2/b', 'p2', 400),
    job('j3', '/ws/g1/c', 'p1', 300),
  ]

  it('组模式：按项目分组、保持桶的顺序', () => {
    const ws = orderedWorkspaces(jobs, (j) => folderOf(j.cwd))
    const groups = groupByProject(ws, (j) => j.project || '', 'project', '（未知项目）')
    expect(groups.map((g) => g.project)).toEqual(['p1', 'p2'])
    expect(groups[0].buckets.map((b) => b.key)).toEqual(['a', 'c'])
  })

  it('🔴 平铺模式：**所有目录进同一个组**（组头不渲染，看 `showsGroupHead`）', () => {
    const ws = orderedWorkspaces(jobs, (j) => folderOf(j.cwd))
    const groups = groupByProject(ws, (j) => j.project || '', 'recent', '（未知项目）')
    expect(groups).toHaveLength(1)
    expect(groups[0].project).toBe(FLAT_GROUP_KEY)
    // 平铺组里的顺序 = `orderedWorkspaces` 的顺序（跨项目按最近活动混排）
    expect(groups[0].buckets.map((b) => b.key)).toEqual(['a', 'b', 'c'])
  })

  it('项目名为空 ⇒ 落到「（未知项目）」组，而不是丢弃', () => {
    const ws = orderedWorkspaces([job('j1', '/ws/a', null, 100)], (j) => folderOf(j.cwd))
    const groups = groupByProject(ws, (j) => j.project || '', 'project', '（未知项目）')
    expect(groups.map((g) => g.project)).toEqual(['（未知项目）'])
  })
})

describe('side-sort · folderOf（两端统一口径的规范实现）', () => {
  it('去尾斜杠取最后一段；空值给空串', () => {
    expect(folderOf('/ws/acme-app/A1_1/')).toBe('A1_1')
    expect(folderOf('/ws/A1_1')).toBe('A1_1')
    expect(folderOf('A1_1')).toBe('A1_1')
    expect(folderOf(null)).toBe('')
    expect(folderOf(undefined)).toBe('')
  })
})
