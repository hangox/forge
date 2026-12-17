// manager/web/e2e/fixtures/cleanup-runner.ts —— scripted cleanup runner（B/C/D 表专用）
//
// 【设计意图】19 §9.3：workspace 浏览器闭环使用 scripted cleanup runner——它走真实 runner auth、
// command pull、result API，在临时目录制造/删除真实 workspace。这样 Playwright 能证明「点击
// 回收 → runner 真的收到命令 → 目录真的消失 → 回执真的回到 manager → 台账行真的消失」，
// 而不是 mock 一个"回执已到"的假象（19 §9.1 第 5 条、§十：不 mock manager API）。
//
// ⚠️ 当前是**占位**：B/C/D 表是阶段 3 的用例，且 runner 侧的 cleanup-command 通道（19 §7.2
// 的 workspace-cleanup-command-v1 optional capability）还没落地。本文件先立住接口契约
// （构造参数、启动、等待命令、回报结果），等 B/C/D 用例动工时实现；在它被实现并接进用例
// 之前，Playwright 不会 import 它——没有死代码，只有一份先写下来的契约。
//
// 契约（跟 19 §7.2 对齐，实现时不得偏离）：
//   - 构造：runnerName / managerUrl / bootstrapKey（runner auth 用它注册）
//   - 启动后先跑真实 runner register + 一次 heartbeat（拿到命令 lease）
//   - 轮询 GET /v1/runners/cleanup-commands/next，领到 command 后在临时目录执行"删除 workspace"
//   - POST /v1/runners/cleanup-commands/:id/result 回执（带 leaseId）
//   - 细节（锁、reservation、symlink）由 Rust 单元/集成测试覆盖；Playwright 只证"命令通道闭环"

export interface CleanupRunnerOptions {
  managerUrl: string
  bootstrapKey: string
  /** 每台 scripted runner 一个名字，注册到 manager 后体现在 runner 列表里。 */
  name: string
}

export interface CleanupCommand {
  commandId: string
  leaseId: string
  target: {
    runnerId: string
    projectId: string
    project: string
    workspaceTag: string
  }
}

/**
 * 占位实现：未接进任何用例前，这个类不应当被实例化。若被实例化说明接线时机到了但实现还没
 * 补，直接抛错让它响（§㊽：失败要会响，不要静默返回一个假 runner）。
 */
export class CleanupRunner {
  constructor(_opts: CleanupRunnerOptions) {
    throw new Error('cleanup-runner 尚未实现——B/C/D 表（workspace 回收闭环）在阶段 3 才动工，见文件头注释')
  }
}
