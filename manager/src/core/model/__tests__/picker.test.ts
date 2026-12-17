// manager/src/core/model/__tests__/picker.test.ts
//
// reviewer 复审 T5 时指出：defaultPickRunner（manager/03「粘性两条规则」的直译，调度的核心
// 决策逻辑）从来没有被直接测试过——只在 model-bridge.test.ts 新增的两个场景里被"顺带"跑到。
// 这不是"替身没跑到真实实现"（那两个场景本来就在用真实的 defaultPickRunner），是真实实现
// 自己的决策分支从来没被单独验证过：以后改错了，现有测试集大概率不会报警。
//
// picker 是纯函数（Model + deviceId + project → PickedRunner | null），不需要 DB、不需要
// reducer，直接构造 Model 调用即可。

import fc from 'fast-check'
import { describe, expect, test } from 'vitest'
import {
  compatiblePickRunner,
  createLoadAwarePickRunner,
  defaultPickRunner,
  compareLoadAwareResources,
  type LoadAwareSchedulingSwitch,
} from '../picker.ts'
import { createModel, makeRunner, seedJobInStatus, withRunners } from './helpers.ts'

function profiledRunner(
  id: string,
  profile: {
    logicalCores: number | null
    totalMemoryBytes: number | null
    idleCpuCapacity: number | null
    idleMemoryBytes: number | null
    diskFreePct?: number | null
    maxConcurrent?: number
  },
) {
  return makeRunner(id, { online: true, maxConcurrent: 1, ...profile })
}

function loadAwarePicker(enabled: boolean, threshold = 30): LoadAwareSchedulingSwitch {
  return { enabled, threshold }
}

describe('负载感知资源比较', () => {
  test('同核数时退化为 busy ratio 差值', () => {
    for (const cores of [1, 8, 16, 1000]) {
      for (const busyA of [0, 0.25, 0.75, 1]) {
        for (const busyB of [0, 0.25, 0.75, 1]) {
          const comparison = compareLoadAwareResources(
            profiledRunner('a', { logicalCores: cores, totalMemoryBytes: 1, idleCpuCapacity: cores * (1 - busyA), idleMemoryBytes: 1 }),
            profiledRunner('b', { logicalCores: cores, totalMemoryBytes: 1, idleCpuCapacity: cores * (1 - busyB), idleMemoryBytes: 1 }),
          )
          expect(comparison.comparable).toBe(true)
          if (comparison.comparable) expect(Math.abs(comparison.cpuDiff - (busyA - busyB) * 100)).toBeLessThanOrEqual(1e-9)
        }
      }
    }
  })

  test('不同核数按较大核数归一化，保留有符号方向', () => {
    const comparison = compareLoadAwareResources(
      profiledRunner('a', { logicalCores: 16, totalMemoryBytes: 16, idleCpuCapacity: 4, idleMemoryBytes: 4 }),
      profiledRunner('b', { logicalCores: 8, totalMemoryBytes: 8, idleCpuCapacity: 8, idleMemoryBytes: 8 }),
    )
    expect(comparison).toMatchObject({ comparable: true, cpuDiff: 25, memoryDiff: 25, equivalentDiff: 50 })
  })

  test('同核数、由同一 busyRatio 构造的空闲算力满足恒等式属性', () => {
    fc.assert(
      fc.property(
        fc.integer({ min: 1, max: 1000 }),
        fc.integer({ min: 0, max: 1000 }),
        fc.integer({ min: 0, max: 1000 }),
        (cores, busyAUnits, busyBUnits) => {
          const busyA = busyAUnits / 1000
          const busyB = busyBUnits / 1000
          const comparison = compareLoadAwareResources(
            profiledRunner('a', { logicalCores: cores, totalMemoryBytes: 1, idleCpuCapacity: cores * (1 - busyA), idleMemoryBytes: 1 }),
            profiledRunner('b', { logicalCores: cores, totalMemoryBytes: 1, idleCpuCapacity: cores * (1 - busyB), idleMemoryBytes: 1 }),
          )
          expect(comparison.comparable).toBe(true)
          if (comparison.comparable) expect(Math.abs(comparison.cpuDiff - (busyA - busyB) * 100)).toBeLessThanOrEqual(1e-9)
        },
      ),
    )
  })

  test.each([
    ['null cores', { logicalCores: null }],
    ['null memory', { totalMemoryBytes: null }],
    ['null idle cpu', { idleCpuCapacity: null }],
    ['null idle memory', { idleMemoryBytes: null }],
    ['negative cores', { logicalCores: -1 }],
    ['idle cpu above total', { idleCpuCapacity: 9 }],
    ['idle memory below zero', { idleMemoryBytes: -1 }],
    ['infinite disk', { diskFreePct: Number.POSITIVE_INFINITY }],
    // T6：磁盘未观测/陈旧/哨兵在 Model 里都是 null，跟 telemetry 的缺失同一条纪律 ⇒ 不可比。
    //
    // ⚠️ **它守的是"合取"威胁，不是"改一行就会红"**——三组实测（reviewer 与本仓库各做过）：
    // 磁盘的 null 有**两道**独立拦截：第一个 `if` 里的两条显式 `diskFreePct === null`，
    // 与第二个 `if` 里的两条 `!Number.isFinite(...)`。**任意单独一处被改动，本用例都不会红**：
    //   · 只删两条显式 null 判断（减法改 `?? 0` 兜底）⇒ isFinite 先命中 ⇒ 59/59 全绿；
    //   · 只把 isFinite 换成值域检查（`x < 0 || x > 100`）⇒ 显式 null 判断先命中 ⇒ 59/59 全绿。
    // **只有把"显式 null 判断"与"isFinite 检查"同时移除/放宽，null 才会滑到减法里**（被强制转成
    // 0 参与等效差），这时才会精确红一条（实测 1 failed / 58 passed）。
    // ⇒ 它的定位是**最后一道**：前两道都被拆掉时由它兜住，并把"null 磁盘 ⇒ 不可比"这个契约钉死。
    // **别指望它保护上面任意单独一行**——那两行的价值是让 null 在类型层面最早被拦下。
    ['null disk', { diskFreePct: null }],
  ])('%s returns incomparable sentinel', (_label, override) => {
    const comparison = compareLoadAwareResources(
      profiledRunner('a', { logicalCores: 8, totalMemoryBytes: 8, idleCpuCapacity: 4, idleMemoryBytes: 4, ...override }),
      profiledRunner('b', { logicalCores: 8, totalMemoryBytes: 8, idleCpuCapacity: 4, idleMemoryBytes: 4 }),
    )
    expect(comparison).toEqual({ comparable: false })
  })
})

describe('defaultPickRunner：manager/03「粘性两条规则」', () => {
  test('sticky 优先：preferred runner 在线且不忙，直接选它，sticky=true/coldStart=false', () => {
    let model = withRunners(
      createModel(1000),
      makeRunner('run_1', { online: true }),
      makeRunner('run_2', { online: true }),
    )
    // "preferred" 的信号来自"该 (device,project) 下最近一次非 waiting job 用过的 runner"——
    // 用一条已终态的 succeeded job 建立这个信号，不占用 run_1 的并发槽位（终态不计入 isBusy）。
    model = seedJobInStatus(model, 'succeeded', {
      projectId: 'prj_1', project: 'p', runnerId: 'run_1', createdAt: 500,
    }).model

    const picked = defaultPickRunner(model, 'p', [])
    expect(picked).toMatchObject({ id: 'run_1', sticky: true, coldStart: false, candidateCount: 2 })
  })

  test('空闲负载均衡：无 preferred 时选负载最低的在线 runner，同负载按 diskFreePct 更高的优先', () => {
    let model = withRunners(
      createModel(1000),
      makeRunner('run_1', { online: true, maxConcurrent: 2, diskFreePct: 50 }),
      makeRunner('run_2', { online: true, maxConcurrent: 2, diskFreePct: 90 }),
    )
    // run_1 上有一条活跃 job（load=1），run_2 空闲（load=0）——负载更低的 run_2 该被选中，
    // 不受 diskFreePct 影响（负载优先于磁盘空间）。
    model = seedJobInStatus(model, 'running', { projectId: 'prj_x', project: 'other', runnerId: 'run_1' }).model

    const picked = defaultPickRunner(model, 'p', []) // 全新 (device,project)，无 preferred
    expect(picked).toMatchObject({ id: 'run_2', sticky: false, coldStart: true, candidateCount: 2 })
  })

  test('空闲负载均衡：负载相同时按 diskFreePct 更高的优先（tie-break）', () => {
    const model = withRunners(
      createModel(1000),
      makeRunner('run_1', { online: true, diskFreePct: 30 }),
      makeRunner('run_2', { online: true, diskFreePct: 70 }),
    )
    const picked = defaultPickRunner(model, 'p', [])
    expect(picked?.id).toBe('run_2') // 两台都空闲（load=0），diskFreePct 更高的 run_2 胜出
  })

  // T6（docs/design/32 §4.3）：磁盘未观测 = null。修复前 model-bridge 用 `?? 100` 把它投影成
  // "100% 空闲"，于是**没有任何磁盘数据的机器在这个降序排序里排到最前**（"没数据被优待"）。
  //
  // 【合并记录：这里删掉了 main 的一条**结论相反**的用例】main 09-09（`2f01414`）在本文件有
  // `磁盘未知时不参与排序，保持候选原顺序而不伪装成 0%`，断言未知者**胜出**（理由："未知值只是
  // 不提供 tie-breaker，不能被当作 0% 排到已知值之后"）。两种语义**互斥**，不能同时成立。
  // 按 A1 裁决取本实现：未知**严格排最后**（`DISK_UNKNOWN_RANK = -1`），因为它**不依赖数组
  // 插入顺序**——main 那版的"判平"要靠 sort 稳定性决胜，同一份输入换个顺序就换结果（脆弱点）。
  // ⚠️ 这是一次**有意收下的行为差异**，不是漏改；native 侧同样按本语义统一（见 native.ts 注释）。
  test('🔴 磁盘未知（null）不得当"最空"胜出：有已知读数的 runner 优先', () => {
    const model = withRunners(
      createModel(1000),
      makeRunner('run_unknown', { online: true, diskFreePct: null }),
      makeRunner('run_known', { online: true, diskFreePct: 10 }),
    )
    // 两台都空闲（load=0）、都非 suspect ⇒ 落到磁盘 tiebreak。
    expect(defaultPickRunner(model, 'p', [])?.id).toBe('run_known')
  })

  test('未知磁盘也不占"已知满盘"的便宜，且结果确定（不依赖 sort 稳定性）', () => {
    // 两个方向都构造一次：若实现用裸减法（`null` 被 JS 强制转成 0），null 与 0% 会**判等**，
    // 胜负退化成数组顺序——同一份输入换个插入顺序就换结果。显式排序键让"已知"稳定胜出。
    const unknownFirst = withRunners(
      createModel(1000),
      makeRunner('run_unknown', { online: true, diskFreePct: null }),
      makeRunner('run_full', { online: true, diskFreePct: 0 }),
    )
    const fullFirst = withRunners(
      createModel(1000),
      makeRunner('run_full', { online: true, diskFreePct: 0 }),
      makeRunner('run_unknown', { online: true, diskFreePct: null }),
    )
    expect(defaultPickRunner(unknownFirst, 'p', [])?.id).toBe('run_full')
    expect(defaultPickRunner(fullFirst, 'p', [])?.id).toBe('run_full')
  })

  test('coldStart 计算：sticky 分支恒为 false，非 sticky（无 preferred 或 preferred 不可用）分支恒为 true', () => {
    // 分支结构决定了这一点不是巧合：sticky 分支要求 preferred 在线且不忙，一旦满足就直接
    // 早退，不会落到 idlest 分支；idlest 分支能走到，前提就是 preferred 为空、或 preferred
    // 离线、或 preferred 忙（忙的 runner 已经被 isBusy 过滤出 idlest 候选集之外）——三种情况下
    // idlest 选出来的 runner 都不可能是"验证通过的 preferred"，coldStart 必然是 true。
    let model = withRunners(createModel(1000), makeRunner('run_1', { online: true }), makeRunner('run_2', { online: true }))
    model = seedJobInStatus(model, 'succeeded', { projectId: 'prj_1', project: 'p', runnerId: 'run_1', createdAt: 500 }).model
    expect(defaultPickRunner(model, 'p', [])?.coldStart).toBe(false) // sticky 分支

    const modelNoPreferred = withRunners(createModel(1000), makeRunner('run_1', { online: true }))
    expect(defaultPickRunner(modelNoPreferred, 'q', [])?.coldStart).toBe(true) // idlest 分支，无 preferred
  })

  test('全忙时仍派给首选：preferred 在线但忙、且没有其它空闲 runner，排队等 preferred', () => {
    let model = withRunners(
      createModel(1000),
      makeRunner('run_1', { online: true, maxConcurrent: 1 }),
      makeRunner('run_2', { online: true, maxConcurrent: 1 }),
    )
    // preferred=run_1，但 run_1 和 run_2 都已经忙（各占满 maxConcurrent=1）——
    // idlest 候选集为空（两台都被 load<maxConcurrent 的过滤条件挡在外面），必须落到
    // "全忙仍派给首选"这条兜底，而不是随便派一个同样忙的 run_2。
    model = seedJobInStatus(model, 'succeeded', { projectId: 'prj_1', project: 'p', runnerId: 'run_1', createdAt: 500 }).model
    model = seedJobInStatus(model, 'running', { projectId: 'prj_1', project: 'p2', runnerId: 'run_1' }).model
    model = seedJobInStatus(model, 'running', { projectId: 'prj_9', project: 'other', runnerId: 'run_2' }).model

    const picked = defaultPickRunner(model, 'p', [])
    expect(picked).toMatchObject({ id: 'run_1', sticky: true, coldStart: false, candidateCount: 2 })
  })

  test('兜底 online[0]：无 preferred 且全忙，派给在线列表里的第一个（排队）', () => {
    let model = withRunners(
      createModel(1000),
      makeRunner('run_1', { online: true, maxConcurrent: 1 }),
      makeRunner('run_2', { online: true, maxConcurrent: 1 }),
    )
    model = seedJobInStatus(model, 'running', { projectId: 'prj_9', project: 'o1', runnerId: 'run_1' }).model
    model = seedJobInStatus(model, 'running', { projectId: 'prj_9', project: 'o2', runnerId: 'run_2' }).model

    // 全新 (device,project)：无 preferred；两台在线 runner 都忙——落到 online[0] 兜底，
    // 不是 null（不能假装没有 runner，排队等最先注册的那台）。
    const picked = defaultPickRunner(model, 'p', [])
    expect(picked).toMatchObject({ id: 'run_1', sticky: false, coldStart: true, candidateCount: 2 })
  })

  test('没有任何在线 runner：返回 null（NO_RUNNER 的直接依据）', () => {
    const model = withRunners(createModel(1000), makeRunner('run_1', { online: false }))
    expect(defaultPickRunner(model, 'p', [])).toBeNull()
  })

  test('enforce：跳过在线但协议不兼容的 preferred runner，选择另一台 compatible runner', () => {
    let model = withRunners(
      createModel(1000),
      makeRunner('run_old', { online: true, protocolCompatible: false }),
      makeRunner('run_new', { online: true, protocolCompatible: true }),
    )
    model = seedJobInStatus(model, 'succeeded', {
      projectId: 'prj_1', project: 'p', runnerId: 'run_old', createdAt: 500,
    }).model

    const picked = compatiblePickRunner(model, 'p', [])
    expect(picked).toMatchObject({ id: 'run_new', sticky: false, coldStart: true, candidateCount: 1 })
  })

  test('enforce：所有在线 runner 都 unknown/incompatible 时返回 null，让 HTTP 层映射专用 503', () => {
    const model = withRunners(
      createModel(1000),
      makeRunner('run_unknown', { online: true, protocolCompatible: false }),
      makeRunner('run_incompatible', { online: true, protocolCompatible: false }),
    )
    expect(compatiblePickRunner(model, 'p', [])).toBeNull()
  })

  test('#74 capability：需要 relay 能力的 job 只派给已报 relay 能力的 runner，即使粘性指向无能力的 runner', () => {
    let model = withRunners(
      createModel(1000),
      makeRunner('run_no_relay', { online: true, capabilities: [] }),
      makeRunner('run_relay', { online: true, capabilities: ['job.relay.client.v1'] }),
    )
    // preferred 指向 run_no_relay（无 relay 能力）——能力过滤应在粘性判断前把它排除，选 run_relay。
    model = seedJobInStatus(model, 'succeeded', {
      projectId: 'prj_1', project: 'p', runnerId: 'run_no_relay', createdAt: 500,
    }).model

    const picked = defaultPickRunner(model, 'p', ['job.relay.client.v1'])
    expect(picked).toMatchObject({ id: 'run_relay', sticky: false, coldStart: true, candidateCount: 1 })
  })

  test('#74 capability：没有 runner 满足所需能力时返回 null（NO_RUNNER 依据），即使有在线 runner', () => {
    const model = withRunners(
      createModel(1000),
      makeRunner('run_1', { online: true, capabilities: [] }),
      makeRunner('run_2', { online: true, capabilities: [] }),
    )
    expect(defaultPickRunner(model, 'p', ['job.relay.client.v1'])).toBeNull()
  })
})

// ─────────────────────────────────────────────
// 2026-08-27 真机事故：「越重试越粘在坏机器上」
// ─────────────────────────────────────────────
// 一台 runner 进程用户不在 docker 组：注册成功、心跳正常、页面显示在线，**却永远跑不成
// 构建**。QA 连续两次重试，两次都被派到同一台——因为它是"最近一次用过的那台"。
//
// 🔴 **这组测试的核心是那个区分，不是"失败就换机器"**：
//   - 构建本身失败（编译错，errorCode=null）→ **仍然偏向**（热 workspace 和缓存不能丢）
//   - runner 侧失败（IMAGE_FAILED 等）→ **不偏向**，且负载均衡里也排到最后
describe('defaultPickRunner：runner 侧失败不再享受粘性（2026-08-27 事故）', () => {
  test('🔴 构建本身失败（errorCode=null，编译错这类）→ 仍然偏向原 runner', () => {
    // 这条是本组最重要的一条：如果实现简单地"上次失败就不偏向"，最常见的编译错会让每次
    // 重试都换机器，把热 workspace 和 gradle 缓存全丢掉。
    let model = withRunners(
      createModel(1000),
      makeRunner('run_1', { online: true, diskFreePct: 10 }),
      makeRunner('run_2', { online: true, diskFreePct: 90 }),
    )
    // `startedAt` 必须给值：编译错意味着容器**真的跑起来过**（runner 先上报 running、
    // manager 才写 startedAt）。这不是为了让测试通过而加的装饰——它就是"编译错"这个
    // 场景的事实，缺了它这条 job 描述的其实是"容器根本没起来"，是另一回事（见下面那条）。
    model = seedJobInStatus(model, 'failed', {
      projectId: 'prj_1', project: 'p', runnerId: 'run_1', createdAt: 500, startedAt: 550, finishedAt: 600, errorCode: null,
    }).model

    const picked = defaultPickRunner(model, 'p', [])
    expect(picked).toMatchObject({ id: 'run_1', sticky: true, coldStart: false, candidateCount: 2 })
  })

  test('🔴 runner 侧失败（IMAGE_FAILED，今天那次 docker 不可达走的就是这条）→ 不偏向，换一台', () => {
    let model = withRunners(
      createModel(1000),
      // 坏机器故意给更高的 diskFreePct：只"不偏向"而不管负载均衡排序的话，它会立刻又被选回来。
      makeRunner('run_1', { online: true, diskFreePct: 99 }),
      makeRunner('run_2', { online: true, diskFreePct: 10 }),
    )
    model = seedJobInStatus(model, 'failed', {
      projectId: 'prj_1', project: 'p', runnerId: 'run_1', createdAt: 500, finishedAt: 600, errorCode: 'IMAGE_FAILED',
    }).model

    const picked = defaultPickRunner(model, 'p', [])
    expect(picked?.id).toBe('run_2')
    expect(picked?.sticky).toBe(false)
    // 换了机器 ⇒ coldStart 必须如实为 true（比较对象是**原始**首选，不是被降级置空后的那个）
    expect(picked?.coldStart).toBe(true)
  })

  test('RUNNER_RESTARTED / EXECUTION_LOST（manager 自己判定的机器侧事实）同样不偏向', () => {
    for (const code of ['RUNNER_RESTARTED', 'EXECUTION_LOST'] as const) {
      let model = withRunners(
        createModel(1000),
        makeRunner('run_1', { online: true, diskFreePct: 99 }),
        makeRunner('run_2', { online: true, diskFreePct: 10 }),
      )
      model = seedJobInStatus(model, 'failed', {
        projectId: 'prj_1', project: 'p', runnerId: 'run_1', createdAt: 500, finishedAt: 600, errorCode: code,
      }).model
      expect(defaultPickRunner(model, 'p', [])?.id, `${code} 应该换机器`).toBe('run_2')
    }
  })

  // 2026-08-28 workspace 属主事故：gl 三台 runner 以 root 跑 ⇒ workspace 属主 root ⇒ 容器
  // （--user 1000:1000）写不进。这个失败是**那台机器的部署形态**问题，跟构建内容无关——
  // 不换机器，每次重试都原地失败（和 2026-08-27 docker 组那次"越重试越粘"同一个形态）。
  test('WORKSPACE_NOT_WRITABLE（workspace 属主与容器 uid 不匹配）→ 不偏向，换一台', () => {
    let model = withRunners(
      createModel(1000),
      makeRunner('run_1', { online: true, diskFreePct: 99 }),
      makeRunner('run_2', { online: true, diskFreePct: 10 }),
    )
    model = seedJobInStatus(model, 'failed', {
      projectId: 'prj_1', project: 'p', runnerId: 'run_1', createdAt: 500, finishedAt: 600, errorCode: 'WORKSPACE_NOT_WRITABLE',
    }).model

    const picked = defaultPickRunner(model, 'p', [])
    expect(picked?.id).toBe('run_2')
    expect(picked?.sticky).toBe(false)
    expect(picked?.coldStart).toBe(true)
  })

  test('🔴 复现真机事故形态：连续两次重试不会都落在同一台坏机器上', () => {
    // 真机当时三台 runner 大都空闲——这正是"只改粘性不改负载均衡排序"会失效的形态：
    // 坏机器 load=0、磁盘最空，排序键 (load, diskFreePct) 会让它立刻又排第一。
    let model = withRunners(
      createModel(1000),
      makeRunner('run_bad', { online: true, diskFreePct: 99 }),
      makeRunner('run_ok', { online: true, diskFreePct: 50 }),
    )
    // 第一次失败（runner 侧）
    model = seedJobInStatus(model, 'failed', {
      projectId: 'prj_1', project: 'p', runnerId: 'run_bad', createdAt: 500, finishedAt: 600, errorCode: 'IMAGE_FAILED',
    }).model
    const retry1 = defaultPickRunner(model, 'p', [])
    expect(retry1?.id).toBe('run_ok')

    // 第二次重试：坏机器上又失败了一次（模拟 QA 那两次），仍然不该回到它
    model = seedJobInStatus(model, 'failed', {
      projectId: 'prj_1', project: 'p', runnerId: 'run_bad', createdAt: 700, finishedAt: 800, errorCode: 'IMAGE_FAILED',
    }).model
    expect(defaultPickRunner(model, 'p', [])?.id).toBe('run_ok')
  })

  test('自愈：坏机器修好后跑成一次，嫌疑立刻清掉、粘性恢复（不是永久黑名单）', () => {
    let model = withRunners(
      createModel(1000),
      makeRunner('run_1', { online: true, diskFreePct: 99 }),
      makeRunner('run_2', { online: true, diskFreePct: 10 }),
    )
    model = seedJobInStatus(model, 'failed', {
      projectId: 'prj_1', project: 'p', runnerId: 'run_1', createdAt: 500, finishedAt: 600, errorCode: 'IMAGE_FAILED',
    }).model
    expect(defaultPickRunner(model, 'p', [])?.id).toBe('run_2')

    // 机器修好了（今天 runner-linux-3 就是当天修好的），在它上面成功跑了一次
    model = seedJobInStatus(model, 'succeeded', {
      projectId: 'prj_1', project: 'p', runnerId: 'run_1', createdAt: 900, finishedAt: 1000, errorCode: null,
    }).model
    expect(defaultPickRunner(model, 'p', [])).toMatchObject({ id: 'run_1', sticky: true, coldStart: false, candidateCount: 2 })
  })

  test('只有一台 runner 时仍然派给它（软降级不是硬排除——否则整个系统停摆）', () => {
    let model = withRunners(createModel(1000), makeRunner('run_1', { online: true }))
    model = seedJobInStatus(model, 'failed', {
      projectId: 'prj_1', project: 'p', runnerId: 'run_1', createdAt: 500, finishedAt: 600, errorCode: 'IMAGE_FAILED',
    }).model
    expect(defaultPickRunner(model, 'p', [])?.id).toBe('run_1')
  })

  test('隔离到 project：A 项目在某台机器上 runner 侧失败，不影响 B 项目对它的粘性', () => {
    // 判据取自"该 project 最近一次终态 job"——跨 project 传染会让一次故障波及所有人，
    // 而 workspace 是按 project 分的，另一个 project 的热度不该被牵连。
    let model = withRunners(
      createModel(1000),
      makeRunner('run_1', { online: true, diskFreePct: 99 }),
      makeRunner('run_2', { online: true, diskFreePct: 10 }),
    )
    model = seedJobInStatus(model, 'failed', {
      projectId: 'prj_a', project: 'a', runnerId: 'run_1', createdAt: 500, finishedAt: 600, errorCode: 'IMAGE_FAILED',
    }).model
    model = seedJobInStatus(model, 'succeeded', {
      projectId: 'prj_b', project: 'b', runnerId: 'run_1', createdAt: 550, finishedAt: 650, errorCode: null,
    }).model

    expect(defaultPickRunner(model, 'a', [])?.id, 'a 项目该换机器').toBe('run_2')
    expect(defaultPickRunner(model, 'b', [])?.id, 'b 项目不受影响').toBe('run_1')
  })

  test('活跃 job 不参与判定（只看终态）：正在跑的 job 还没有 errorCode', () => {
    let model = withRunners(createModel(1000), makeRunner('run_1', { online: true, maxConcurrent: 2, diskFreePct: 99 }), makeRunner('run_2', { online: true, diskFreePct: 10 }))
    model = seedJobInStatus(model, 'failed', {
      projectId: 'prj_1', project: 'p', runnerId: 'run_1', createdAt: 500, finishedAt: 600, errorCode: 'IMAGE_FAILED',
    }).model
    // 另一个 project 的活跃 job 占着 run_1 一个槽，不影响"最近一次终态是 runner 侧失败"的判定
    model = seedJobInStatus(model, 'running', { projectId: 'prj_z', project: 'z', runnerId: 'run_1' }).model
    expect(defaultPickRunner(model, 'p', [])?.id).toBe('run_2')
  })
})

// ─────────────────────────────────────────────
// 第二个判据：容器根本没起来过（结构信号，非文本匹配）
// ─────────────────────────────────────────────
// runner 的上报顺序是固定的：建 workspace 目录 → 检查镜像 → 上报 running → 才 docker run；
// manager 收到 running 才写 startedAt。所以 startedAt === null ⇒ 容器从没起来 ⇒ 这次失败
// 不可能是"构建自己跑挂了"（编译错必须先有容器在跑）。这条补上了 errorCode=null 里
// "workspace 准备阶段失败"那一类——它在今天之前和编译错完全同形。
describe('defaultPickRunner：容器从没起来过的失败也不偏向', () => {
  test('🔴 workspace 准备阶段失败（errorCode=null 且 startedAt=null）→ 不偏向，换一台', () => {
    let model = withRunners(
      createModel(1000),
      makeRunner('run_1', { online: true, diskFreePct: 99 }),
      makeRunner('run_2', { online: true, diskFreePct: 10 }),
    )
    model = seedJobInStatus(model, 'failed', {
      projectId: 'prj_1', project: 'p', runnerId: 'run_1',
      createdAt: 500, startedAt: null, finishedAt: 600, errorCode: null,
    }).model

    expect(defaultPickRunner(model, 'p', [])?.id).toBe('run_2')
  })

  test('🔴 结构信号不越过已知码：NETWORK_SESSION_REQUIRED 同样 startedAt=null，但仍然偏向', () => {
    // 它的常见成因是**客户端没连**，换机器帮不上忙，只会让这个人每次重试都冷启动一台新机器。
    // 已知码是 runner 明确表达的意思，比"没起来过"这个间接推理更权威。
    let model = withRunners(
      createModel(1000),
      makeRunner('run_1', { online: true, diskFreePct: 10 }),
      makeRunner('run_2', { online: true, diskFreePct: 90 }),
    )
    model = seedJobInStatus(model, 'failed', {
      projectId: 'prj_1', project: 'p', runnerId: 'run_1',
      createdAt: 500, startedAt: null, finishedAt: 600, errorCode: 'NETWORK_SESSION_REQUIRED',
    }).model

    expect(defaultPickRunner(model, 'p', [])).toMatchObject({ id: 'run_1', sticky: true, coldStart: false, candidateCount: 2 })
  })

  test('expired / canceled 不算在 runner 头上（租约到期多为客户端不再续租；取消是人为）', () => {
    for (const status of ['expired', 'canceled'] as const) {
      let model = withRunners(
        createModel(1000),
        makeRunner('run_1', { online: true, diskFreePct: 10 }),
        makeRunner('run_2', { online: true, diskFreePct: 90 }),
      )
      model = seedJobInStatus(model, status, {
        projectId: 'prj_1', project: 'p', runnerId: 'run_1',
        createdAt: 500, startedAt: null, finishedAt: 600,
        errorCode: status === 'expired' ? 'LEASE_EXPIRED' : null,
      }).model
      expect(defaultPickRunner(model, 'p', [])?.id, `${status} 不该被当成机器故障`).toBe('run_1')
    }
  })
})

// ─────────────────────────────────────────────
// 调度可观测性（2026-08-28）：preferredRunnerId / allocationReason
// 上面的既有用例断言"选了哪台"（toMatchObject），这一组断言"为什么是它"——六个枚举值
// 与 picker.ts 的六个 return 分支一一对应，一个值至少一条用例钉住。
// ─────────────────────────────────────────────
describe('defaultPickRunner：调度原因可观测（allocationReason/preferredRunnerId）', () => {
  test('sticky-hit：粘性命中时 preferredRunnerId = 派发的那台', () => {
    let model = withRunners(createModel(1000), makeRunner('run_1', { online: true }), makeRunner('run_2', { online: true }))
    model = seedJobInStatus(model, 'succeeded', { project: 'p', runnerId: 'run_1', createdAt: 500 }).model
    expect(defaultPickRunner(model, 'p', [])).toMatchObject({
      id: 'run_1',
      preferredRunnerId: 'run_1',
      allocationReason: 'sticky-hit',
    })
  })

  test('no-history：无历史记录时 preferredRunnerId 为 null、原因是直接负载均衡', () => {
    const model = withRunners(createModel(1000), makeRunner('run_1', { online: true }), makeRunner('run_2', { online: true }))
    expect(defaultPickRunner(model, 'fresh', [])).toMatchObject({
      preferredRunnerId: null,
      allocationReason: 'no-history',
    })
  })

  test('preferred-busy：首选正忙改派，preferredRunnerId 仍记录原始首选', () => {
    let model = withRunners(
      createModel(1000),
      makeRunner('run_1', { online: true, maxConcurrent: 1 }),
      makeRunner('run_2', { online: true, diskFreePct: 90 }),
    )
    // 一条**别的 project**的 running job 占住 run_1 的并发槽位（同 project 会被 busyWithProject
    // 直接踢出候选，那是 preferred-unavailable 不是"正忙"）；再一条 succeeded 建立 preferred=run_1
    model = seedJobInStatus(model, 'running', { project: 'other', runnerId: 'run_1', createdAt: 600 }).model
    model = seedJobInStatus(model, 'succeeded', { project: 'p', runnerId: 'run_1', createdAt: 500 }).model
    expect(defaultPickRunner(model, 'p', [])).toMatchObject({
      id: 'run_2',
      preferredRunnerId: 'run_1',
      allocationReason: 'preferred-busy',
    })
  })

  test('preferred-suspect：首选最近 runner 侧失败被降级，原因带出（不是静默换机器）', () => {
    let model = withRunners(createModel(1000), makeRunner('run_1', { online: true }), makeRunner('run_2', { online: true }))
    // 最近一次终态是 runner 侧失败（IMAGE_FAILED）→ preferred 被降级，负载均衡改派 run_2
    model = seedJobInStatus(model, 'failed', {
      project: 'p', runnerId: 'run_1', createdAt: 500, errorCode: 'IMAGE_FAILED',
    }).model
    expect(defaultPickRunner(model, 'p', [])).toMatchObject({
      id: 'run_2',
      preferredRunnerId: 'run_1',
      allocationReason: 'preferred-suspect',
    })
  })

  test('preferred-unavailable：首选离线不在候选里，原因与"正忙"区分开', () => {
    let model = withRunners(
      createModel(1000),
      makeRunner('run_1', { online: false }),
      makeRunner('run_2', { online: true }),
    )
    model = seedJobInStatus(model, 'succeeded', { project: 'p', runnerId: 'run_1', createdAt: 500 }).model
    expect(defaultPickRunner(model, 'p', [])).toMatchObject({
      id: 'run_2',
      preferredRunnerId: 'run_1',
      allocationReason: 'preferred-unavailable',
    })
  })

  test('preferred-queued：全忙仍派给首选排队，原因与"改派"区分开', () => {
    let model = withRunners(
      createModel(1000),
      makeRunner('run_1', { online: true, maxConcurrent: 1 }),
      makeRunner('run_2', { online: true, maxConcurrent: 1 }),
    )
    // 两台各占一个**别的 project**的活跃槽位 → 全忙但仍在 eligible（同 project 会被
    // busyWithProject 踢出候选，走到的是 null 而不是排队）；preferred（run_1）在 eligible 里 → 排队等它
    model = seedJobInStatus(model, 'running', { project: 'other', runnerId: 'run_1', createdAt: 600 }).model
    model = seedJobInStatus(model, 'running', { project: 'other', runnerId: 'run_2', createdAt: 601 }).model
    model = seedJobInStatus(model, 'succeeded', { project: 'p', runnerId: 'run_1', createdAt: 500 }).model
    expect(defaultPickRunner(model, 'p', [])).toMatchObject({
      id: 'run_1',
      preferredRunnerId: 'run_1',
      allocationReason: 'preferred-queued',
      sticky: true,
    })
  })
})

// docs/design/26 准则 3（阶段 1，2026-09-06）：job.tags ⊆ runner.tags 的子集匹配。
// 🔴 这组测试直接调 `defaultPickRunner`，不像 requiredCapabilities 那样只在
// model-bridge.test.ts 里"顺带"跑到——这正是本文件开头那条 reviewer 意见要防的形状：
// 真实决策分支从没被单独验证过，以后改错了现有测试集大概率不会报警。
describe('负载感知覆写（T9）', () => {
  test('job 数均为 0 时，CPU/内存明显更闲的候选可覆写 baseline', () => {
    const model = withRunners(
      createModel(1000),
      profiledRunner('run_busy', { diskFreePct: 90, logicalCores: 16, totalMemoryBytes: 16, idleCpuCapacity: 1.6, idleMemoryBytes: 1.6 }),
      profiledRunner('run_idle', { diskFreePct: 10, logicalCores: 8, totalMemoryBytes: 8, idleCpuCapacity: 8, idleMemoryBytes: 8 }),
    )
    const picker = createLoadAwarePickRunner(loadAwarePicker(true))
    expect(defaultPickRunner(model, 'p', [])?.id).toBe('run_busy')
    expect(picker(model, 'p', [])).toMatchObject({ id: 'run_idle', sticky: false, coldStart: true })
  })

  test('baseline A 更闲时保留 baseline，不因绝对差覆写到更忙的 B', () => {
    const model = withRunners(
      createModel(1000),
      profiledRunner('run_idle', { diskFreePct: 90, logicalCores: 8, totalMemoryBytes: 8, idleCpuCapacity: 8, idleMemoryBytes: 8 }),
      profiledRunner('run_busy', { diskFreePct: 10, logicalCores: 16, totalMemoryBytes: 16, idleCpuCapacity: 1.6, idleMemoryBytes: 1.6 }),
    )
    const picker = createLoadAwarePickRunner(loadAwarePicker(true))
    expect(picker(model, 'p', [])?.id).toBe('run_idle')
  })

  test('baseline 明显更闲时，负的等效差即使绝对值超过门槛也不能覆写', () => {
    const model = withRunners(
      createModel(1000),
      profiledRunner('run_idle', { diskFreePct: 90, logicalCores: 8, totalMemoryBytes: 8, idleCpuCapacity: 8, idleMemoryBytes: 8 }),
      profiledRunner('run_busy', { diskFreePct: 10, logicalCores: 16, totalMemoryBytes: 16, idleCpuCapacity: 0, idleMemoryBytes: 0 }),
    )
    const comparison = compareLoadAwareResources(model.runners.get('run_idle')!, model.runners.get('run_busy')!)
    expect(comparison).toMatchObject({ comparable: true })
    if (comparison.comparable) expect(comparison.equivalentDiff).toBeLessThan(-30)
    const picker = createLoadAwarePickRunner(loadAwarePicker(true))
    expect(picker(model, 'p', [])?.id).toBe('run_idle')
  })

  test('任一画像字段缺失时不可比，维持 baseline', () => {
    const model = withRunners(
      createModel(1000),
      profiledRunner('run_baseline', { diskFreePct: 90, logicalCores: null, totalMemoryBytes: 8, idleCpuCapacity: null, idleMemoryBytes: 8 }),
      profiledRunner('run_candidate', { diskFreePct: 10, logicalCores: 8, totalMemoryBytes: 8, idleCpuCapacity: 8, idleMemoryBytes: 8 }),
    )
    const picker = createLoadAwarePickRunner(loadAwarePicker(true))
    expect(picker(model, 'p', [])?.id).toBe('run_baseline')
  })

  test('开关关闭时即使画像极端也与 baseline 选择一致', () => {
    const model = withRunners(
      createModel(1000),
      profiledRunner('run_busy', { diskFreePct: 90, logicalCores: 16, totalMemoryBytes: 16, idleCpuCapacity: 1.6, idleMemoryBytes: 1.6 }),
      profiledRunner('run_idle', { diskFreePct: 10, logicalCores: 8, totalMemoryBytes: 8, idleCpuCapacity: 8, idleMemoryBytes: 8 }),
    )
    const picker = createLoadAwarePickRunner(loadAwarePicker(false))
    expect(picker(model, 'p', [])).toEqual(defaultPickRunner(model, 'p', []))
  })

  test('候选不按顺序遇到不达标项提前返回：后续达标候选仍可覆写', () => {
    const model = withRunners(
      createModel(1000),
      profiledRunner('run_busy', { diskFreePct: 90, logicalCores: 16, totalMemoryBytes: 16, idleCpuCapacity: 1.6, idleMemoryBytes: 1.6 }),
      profiledRunner('run_near', { diskFreePct: 80, logicalCores: 16, totalMemoryBytes: 16, idleCpuCapacity: 1.6, idleMemoryBytes: 1.6 }),
      profiledRunner('run_idle', { diskFreePct: 10, logicalCores: 8, totalMemoryBytes: 8, idleCpuCapacity: 8, idleMemoryBytes: 8 }),
    )
    const picker = createLoadAwarePickRunner(loadAwarePicker(true))
    expect(picker(model, 'p', [])?.id).toBe('run_idle')
  })

  test('多个达标候选仍沿用 baseline 的 suspect/load/disk tiebreak', () => {
    const model = withRunners(
      createModel(1000),
      profiledRunner('run_busy', { diskFreePct: 90, logicalCores: 16, totalMemoryBytes: 16, idleCpuCapacity: 1.6, idleMemoryBytes: 1.6 }),
      profiledRunner('run_threshold_worse', { diskFreePct: 20, logicalCores: 8, totalMemoryBytes: 8, idleCpuCapacity: 8, idleMemoryBytes: 8 }),
      profiledRunner('run_threshold_better', { diskFreePct: 80, logicalCores: 8, totalMemoryBytes: 8, idleCpuCapacity: 8, idleMemoryBytes: 8 }),
    )
    const picker = createLoadAwarePickRunner(loadAwarePicker(true))
    expect(picker(model, 'p', [])?.id).toBe('run_threshold_better')
  })

  test('sticky-hit 仍优先，不被负载覆写', () => {
    let model = withRunners(
      createModel(1000),
      profiledRunner('run_sticky', { diskFreePct: 10, logicalCores: 16, totalMemoryBytes: 16, idleCpuCapacity: 1.6, idleMemoryBytes: 1.6 }),
      profiledRunner('run_idle', { diskFreePct: 90, logicalCores: 8, totalMemoryBytes: 8, idleCpuCapacity: 8, idleMemoryBytes: 8 }),
    )
    model = seedJobInStatus(model, 'succeeded', { project: 'p', runnerId: 'run_sticky', createdAt: 500 }).model
    const picker = createLoadAwarePickRunner(loadAwarePicker(true))
    expect(picker(model, 'p', [])).toMatchObject({ id: 'run_sticky', sticky: true, allocationReason: 'sticky-hit' })
  })
})

describe('defaultPickRunner：tags 子集匹配（docs/design/26 准则 3）', () => {
  test('job 要求的 tag，只有具备它的 runner 才进候选——即使另一台更空闲', () => {
    const model = withRunners(
      createModel(1000),
      // run_docker 完全空闲、磁盘更充裕，若不看 tags 会被负载均衡选中；
      // 但它没有 job 要求的 'macos' 标记，必须被排除在候选之外。
      makeRunner('run_docker', { online: true, diskFreePct: 99, tags: [] }),
      makeRunner('run_mac', { online: true, diskFreePct: 10, tags: ['macos', 'acme-app-ios'] }),
    )
    const picked = defaultPickRunner(model, 'p', [], ['macos'])
    expect(picked).toMatchObject({ id: 'run_mac', candidateCount: 1 })
  })

  test('job 要求多个 tag，runner 必须全部具备——缺一个就不进候选', () => {
    const model = withRunners(
      createModel(1000),
      makeRunner('run_partial', { online: true, tags: ['macos'] }), // 缺 acme-app-ios
      makeRunner('run_full', { online: true, tags: ['macos', 'acme-app-ios'] }),
    )
    const picked = defaultPickRunner(model, 'p', [], ['macos', 'acme-app-ios'])
    expect(picked).toMatchObject({ id: 'run_full', candidateCount: 1 })
  })

  // 🔴 2026-09-08 语义收紧（用户拍板）：这条曾经断言"job 不声明 tags 时任何 runner 都能接，
  // 包括带 tags 的那台"，候选数是 2。那正是要堵住的洞本身（老 client 不发 tags 的 job，
  // 理论上能被派到归属完全不同、已经声明了 tags 的机器上）。新语义下，空 jobTags 只匹配
  // 同样没配 tags 的 runner——候选数应该是 1，不是 2。
  test('job 不声明 tags（历史 job 的默认状态，或老 client 未发送 tags 字段）——只匹配同样没配 tags 的 runner，不再匹配带 tags 的那台', () => {
    const model = withRunners(
      createModel(1000),
      makeRunner('run_untagged', { online: true, tags: [] }),
      makeRunner('run_tagged', { online: true, tags: ['macos'] }),
    )
    // 显式传空数组、省略第四参数、以及历史调用方完全不知道这个参数存在——三种写法必须
    // 得到完全一样的结果，因为它们在语义上是同一件事（这条不变量本身没变，变的是
    // "空 tags 到底匹配谁"）。
    expect(defaultPickRunner(model, 'p', [], [])).toMatchObject({ id: 'run_untagged', candidateCount: 1 })
    expect(defaultPickRunner(model, 'p', [])).toMatchObject({ id: 'run_untagged', candidateCount: 1 }) // 省略第四参数
  })

  test('job 不声明 tags，且在线 runner 都没配 tags ⇒ 仍然是原来的"任何 runner 都能接"（两边都未配置，向后兼容保留的那一半）', () => {
    const model = withRunners(
      createModel(1000),
      makeRunner('run_a', { online: true, tags: [] }),
      makeRunner('run_b', { online: true, tags: [] }),
    )
    expect(defaultPickRunner(model, 'p', [], [])).toMatchObject({ candidateCount: 2 })
  })

  test('runner 完全没有 tags、job 要求了 tags ⇒ 该 runner 不进候选（不是"未声明等于什么都满足"）', () => {
    const model = withRunners(createModel(1000), makeRunner('run_untagged', { online: true, tags: [] }))
    expect(defaultPickRunner(model, 'p', [], ['macos'])).toBeNull()
  })

  test('runner 的 tags 是 job 要求的超集也能接——tags 更多不构成拒绝理由（GitLab 同款语义）', () => {
    const model = withRunners(createModel(1000), makeRunner('run_1', { online: true, tags: ['macos', 'acme-app-ios', 'runner-mac-2'] }))
    expect(defaultPickRunner(model, 'p', [], ['macos'])).toMatchObject({ id: 'run_1' })
  })

  test('sticky 规则不能绕过 tags 过滤：preferred runner 缺 tag 时必须换到另一台满足的 runner', () => {
    let model = withRunners(
      createModel(1000),
      makeRunner('run_old_preferred', { online: true, tags: [] }), // 该 project 上次用的那台，但没有所需 tag
      makeRunner('run_capable', { online: true, tags: ['macos'] }),
    )
    // 建立 preferred 信号：该 project 最近一次非 waiting job 用的是 run_old_preferred。
    model = seedJobInStatus(model, 'succeeded', {
      projectId: 'prj_1', project: 'p', runnerId: 'run_old_preferred', createdAt: 500,
    }).model

    const picked = defaultPickRunner(model, 'p', [], ['macos'])
    // 🔴 不是 sticky-hit：run_old_preferred 从一开始就不在 eligible 集合里（tags 过滤发生在
    // busy/capabilities 同一步），所以粘性规则根本看不到它，直接进入空闲负载均衡分支。
    expect(picked).toMatchObject({ id: 'run_capable', sticky: false })
  })

  test('requiredCapabilities 与 tags 是两个独立的过滤条件：一个满足、另一个不满足，仍然被排除', () => {
    const model = withRunners(
      createModel(1000),
      // 有所需 tag，但没有所需能力。
      makeRunner('run_tag_only', { online: true, tags: ['macos'], capabilities: [] }),
      // 有所需能力，但没有所需 tag。
      makeRunner('run_cap_only', { online: true, tags: [], capabilities: ['job.relay.client.v1'] }),
      // 两者都满足——唯一应该被选中的。
      makeRunner('run_both', { online: true, tags: ['macos'], capabilities: ['job.relay.client.v1'] }),
    )
    const picked = defaultPickRunner(model, 'p', ['job.relay.client.v1'], ['macos'])
    expect(picked).toMatchObject({ id: 'run_both', candidateCount: 1 })
  })
})

describe('defaultPickRunner：同 workspace 零代码变动连续失败逃生阀', () => {
  test('同 (project, workspaceTag) 在首选 runner 连续 2 次 failed 且第 2 次 syncStats.mode=none → 软降级改派另一台', () => {
    let model = withRunners(
      createModel(1000),
      makeRunner('run_1', { online: true, diskFreePct: 90 }),
      makeRunner('run_2', { online: true, diskFreePct: 10 }),
    )
    model = seedJobInStatus(model, 'failed', {
      project: 'p',
      workspaceTag: 'wst_a',
      runnerId: 'run_1',
      createdAt: 400,
      startedAt: 410,
      finishedAt: 420,
      syncStats: { mode: 'incremental', bytes: 128, files: 1 },
    }).model
    model = seedJobInStatus(model, 'failed', {
      project: 'p',
      workspaceTag: 'wst_a',
      runnerId: 'run_1',
      createdAt: 500,
      startedAt: 510,
      finishedAt: 520,
      syncStats: { mode: 'none', bytes: 0, files: 0 },
    }).model

    expect(defaultPickRunner(model, 'p', [], [], 'wst_a')).toMatchObject({
      id: 'run_2',
      sticky: false,
      coldStart: true,
      preferredRunnerId: 'run_1',
      allocationReason: 'preferred-suspect',
    })
  })

  test('连续 2 次 failed 但第 2 次有代码变动（syncStats.mode=incremental）→ 仍粘住 run_1，不误伤编译错', () => {
    let model = withRunners(
      createModel(1000),
      makeRunner('run_1', { online: true, diskFreePct: 10 }),
      makeRunner('run_2', { online: true, diskFreePct: 90 }),
    )
    model = seedJobInStatus(model, 'failed', {
      project: 'p',
      workspaceTag: 'wst_a',
      runnerId: 'run_1',
      createdAt: 400,
      startedAt: 410,
      finishedAt: 420,
      syncStats: { mode: 'incremental', bytes: 128, files: 1 },
    }).model
    model = seedJobInStatus(model, 'failed', {
      project: 'p',
      workspaceTag: 'wst_a',
      runnerId: 'run_1',
      createdAt: 500,
      startedAt: 510,
      finishedAt: 520,
      syncStats: { mode: 'incremental', bytes: 256, files: 1 },
    }).model

    expect(defaultPickRunner(model, 'p', [], [], 'wst_a')).toMatchObject({
      id: 'run_1',
      sticky: true,
      allocationReason: 'sticky-hit',
    })
  })

  test('仅失败 1 次（即使 mode=none）→ 仍粘住 run_1', () => {
    let model = withRunners(
      createModel(1000),
      makeRunner('run_1', { online: true, diskFreePct: 10 }),
      makeRunner('run_2', { online: true, diskFreePct: 90 }),
    )
    model = seedJobInStatus(model, 'failed', {
      project: 'p',
      workspaceTag: 'wst_a',
      runnerId: 'run_1',
      createdAt: 500,
      startedAt: 510,
      finishedAt: 520,
      syncStats: { mode: 'none', bytes: 0, files: 0 },
    }).model

    expect(defaultPickRunner(model, 'p', [], [], 'wst_a')).toMatchObject({
      id: 'run_1',
      sticky: true,
      allocationReason: 'sticky-hit',
    })
  })

  test('按 workspaceTag 隔离：wst_a 触发换机不影响 wst_b 继续 sticky-hit run_1', () => {
    let model = withRunners(
      createModel(1000),
      makeRunner('run_1', { online: true, diskFreePct: 10 }),
      makeRunner('run_2', { online: true, diskFreePct: 90 }),
    )
    model = seedJobInStatus(model, 'failed', {
      project: 'p',
      workspaceTag: 'wst_a',
      runnerId: 'run_1',
      createdAt: 400,
      startedAt: 410,
      finishedAt: 420,
      syncStats: { mode: 'incremental', bytes: 10, files: 1 },
    }).model
    model = seedJobInStatus(model, 'failed', {
      project: 'p',
      workspaceTag: 'wst_a',
      runnerId: 'run_1',
      createdAt: 500,
      startedAt: 510,
      finishedAt: 520,
      syncStats: { mode: 'none', bytes: 0, files: 0 },
    }).model

    expect(defaultPickRunner(model, 'p', [], [], 'wst_a')?.id).toBe('run_2')
    expect(defaultPickRunner(model, 'p', [], [], 'wst_b')).toMatchObject({
      id: 'run_1',
      sticky: true,
      allocationReason: 'sticky-hit',
    })
  })

  test('触发过逃生后在 run_1 出现一次 succeeded → 立刻自愈恢复 sticky-hit', () => {
    let model = withRunners(
      createModel(1000),
      makeRunner('run_1', { online: true, diskFreePct: 10 }),
      makeRunner('run_2', { online: true, diskFreePct: 90 }),
    )
    model = seedJobInStatus(model, 'failed', {
      project: 'p',
      workspaceTag: 'wst_a',
      runnerId: 'run_1',
      createdAt: 400,
      startedAt: 410,
      finishedAt: 420,
      syncStats: { mode: 'incremental', bytes: 10, files: 1 },
    }).model
    model = seedJobInStatus(model, 'failed', {
      project: 'p',
      workspaceTag: 'wst_a',
      runnerId: 'run_1',
      createdAt: 500,
      startedAt: 510,
      finishedAt: 520,
      syncStats: { mode: 'none', bytes: 0, files: 0 },
    }).model
    expect(defaultPickRunner(model, 'p', [], [], 'wst_a')?.id).toBe('run_2')

    model = seedJobInStatus(model, 'succeeded', {
      project: 'p',
      workspaceTag: 'wst_a',
      runnerId: 'run_1',
      createdAt: 600,
      startedAt: 610,
      finishedAt: 620,
      syncStats: { mode: 'incremental', bytes: 10, files: 1 },
    }).model
    expect(defaultPickRunner(model, 'p', [], [], 'wst_a')).toMatchObject({
      id: 'run_1',
      sticky: true,
      allocationReason: 'sticky-hit',
    })
  })
})
