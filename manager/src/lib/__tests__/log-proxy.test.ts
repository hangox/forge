// manager/src/lib/__tests__/log-proxy.test.ts
//
// classifyLogsAbsence（三支判定）的纯逻辑契约测试。三个正支（notStartedYet / neverRan /
// logsGone 的入口判定）已经由路由级集成测试覆盖（api-main-path.test.ts「404 的三支翻译」
// + http-main-path.test.ts），这里只钉一个集成测试**结构性够不到**的分支。

import { describe, expect, test } from 'vitest'
import { classifyLogsAbsence } from '../log-proxy.ts'

describe('classifyLogsAbsence（三支判定的纯逻辑契约）', () => {
  // 🔴 2026-08-28 独立复核补的缺口（§㊸）：`running ∧ startedAt=null` 是状态机造不出来
  // 的组合（running 的唯一入口 core/model/reducer.ts 原子地同时写 startedAt），所以
  // log-proxy.ts 里 `if (job.status === 'running') return null` 是纯防御性守卫——
  // 变异验证过：删掉这条守卫，**全部集成测试仍然全绿**，失效表现是"一个正在跑的 job
  // 的日志页显示『还没开始执行』"且没有任何东西报警。用纯逻辑单测把它钉住，将来谁
  // 重构顺手删掉，这条测试当场红，不用等生产撞上。
  test('running 且 startedAt 为 null（状态机不该出现的组合）→ 返回 null，走"问 runner"的路径，不得归类成 notStartedYet', () => {
    expect(classifyLogsAbsence({ status: 'running', startedAt: null })).toBeNull()
  })

  // 🔴 2026-08-28 前提修正（真机缺陷回归，QA 实测）：终态 + startedAt=null 曾经本地短路
  // 成 neverRan，依据是"runner 只在开始执行后写日志"——这个前提自 08-27 起不成立
  // （可写性探针/镜像拉取等 pre-container 失败也写 job 日志；实测 614 字节探针日志
  // 被说成"从头到尾没有产生过日志"）。现在必须返回 null 交给"问 runner"：有日志就
  // 转发，404 才是 neverRan。删掉这条 return null 恢复本地短路，这组测试当场红。
  test.each(['succeeded', 'failed', 'expired', 'canceled'])(
    '终态 %s + startedAt 为 null → 返回 null（不能本地定论"没有日志"，pre-container 失败的 job 在 runner 上有日志）',
    (status) => {
      expect(classifyLogsAbsence({ status, startedAt: null })).toBeNull()
    },
  )

  // 非终态 + null 仍是唯一可本地定论的一支（job 还在同步/排队，runner 侧要到容器真正
  // 开始跑才写日志）——这条短路还挡着 EventSource 重连的请求风暴，不能一并放开。
  test.each(['waiting', 'leased', 'syncing', 'ready', 'queued', 'assigned'])(
    '非终态 %s + startedAt 为 null → notStartedYet（唯一保留本地短路的一支）',
    (status) => {
      const absence = classifyLogsAbsence({ status, startedAt: null })
      expect(absence?.kind).toBe('notStartedYet')
      expect(absence?.status).toBe(status)
    },
  )
})
