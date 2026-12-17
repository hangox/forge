// manager/src/lib/__tests__/workspace-path.test.ts
//
// workspacePath() 原来零测试覆盖——`grep workspacePath manager/src/**/__tests__` 曾经是空的，
// 这正是它能在没有任何测试失败的情况下漏掉末尾 `/src`、跟自己文件头的示例注释直接矛盾了
// 一整批的原因。developer 用真实 forge-client 阶段 1 端到端切片实测揪出这个 bug——
// 构建容器的 `-w`（cwd）用的就是这个函数的返回值，少了 `/src` 意味着每一次真实构建的
// 容器工作目录都比 runner 实际同步源码落地的目录高一级，`./gradlew`/工程文件在容器里
// 全部 "No such file or directory"，是阻断性 bug，不是边界情况。这里补上这个函数本该
// 一开始就有的最基本断言，钉住 `/src` 后缀不会再无声丢失。
import { describe, expect, test } from 'vitest'
import { hashSyncRules, workspacePath } from '../workspace-path.ts'

describe('workspacePath', () => {
  test('拼出的路径必须以 /src 结尾——这是 runner 侧 Workspace::src_dir() 的权威约定', () => {
    const path = workspacePath('/srv/forge', 'prj_abc', 'acme-app', 'wst_worktree1')
    expect(path).toBe('/srv/forge/ws/prj_abc/acme-app/wst_worktree1/src')
  })

  test('workspaceTag 显式传入时按 projectId/project/workspaceTag/src 三层拼（决策 C 分片）', () => {
    expect(workspacePath('/srv/forge', 'prj_abc', 'acme-app', 'wst_worktree2')).toBe(
      '/srv/forge/ws/prj_abc/acme-app/wst_worktree2/src',
    )
  })

  test('workspaceTag 为空时退化为 project 分片（单分片，与旧 ws/{projectId}/{project} 语义一致）', () => {
    expect(workspacePath('/srv/forge', 'prj_abc', 'acme-app')).toBe(
      '/srv/forge/ws/prj_abc/acme-app/acme-app/src',
    )
  })

  test('project 名里带斜杠（子路径式 project）时原样拼接，不做额外转义', () => {
    const path = workspacePath('/srv/forge', 'prj_x', 'acme-app/smoke', 'wst_y')
    expect(path).toBe('/srv/forge/ws/prj_x/acme-app/smoke/wst_y/src')
  })
})

describe('hashSyncRules：跨端算法（docs/client/03 精确规格，必须与 runner compute_rules_hash 字节级一致）', () => {
  test('空 exclude 数组 → 正常参与 hash，不是跳过或返回固定值', () => {
    expect(hashSyncRules({ exclude: [] })).toBe(
      'sha256:cf4773a812c28cad122bf9bee095f701ae22bc4913a36c4ea3368cd149e00bfc',
    )
  })

  test('结果以 sha256: 前缀 + 64 位小写 hex 结束（#93 之前漏了前缀，跟 client/runner 侧永远对不上）', () => {
    expect(hashSyncRules({ exclude: ['.git/'] })).toMatch(/^sha256:[0-9a-f]{64}$/)
  })

  test('排序后与输入顺序无关（两个内容相同的 exclude 数组，无论输入顺序，产出同一个 hash）', () => {
    expect(hashSyncRules({ exclude: ['build/', '.git/'] })).toBe(
      hashSyncRules({ exclude: ['.git/', 'build/'] }),
    )
  })

  test('排序是 UTF-8 字节序，不是 JS 默认 UTF-16 码元序（补充平面字符会排出相反顺序）', () => {
    // ""=U+E000（UTF-8 0xEE…），"😀"=U+1F600（UTF-8 0xF0…）——UTF-8 字节序 E000 在前；
    // JS 默认 .sort() 按 UTF-16 码元会把它俩排反（😀 的代理对 0xD83D < 0xE000）。期望值按
    // UTF-8 字节序（E000 在前）计算，锁住这条不能用语言默认排序实现。
    expect(hashSyncRules({ exclude: ['😀', ''] })).toBe(
      'sha256:6eb38a029f2d057d9f99ff2bb4fec3100a4f248dfa1c31315ba03dbbe023c958',
    )
  })
})
