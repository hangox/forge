// manager/src/lib/telemetry-registry.ts
//
// runner-telemetry-v1 的 definition + scope 值域注册表（T5，docs/design/33 §五·T5 清单 A①③④）。
//
// 【为什么是代码里的数据，不是 DB 表】这不是"当前连接状态"（那是 telemetry-sample-store.ts
// 的事），是"这套系统认识哪些信号、每个信号的合法 scope 值域"——静态配置，随代码发布变化，
// 不需要运行时可变、不需要跨进程共享、不需要持久化。落成 DB 表只会多一层"表里的数据会不会
// 跟代码不同步"的问题；`schema/telemetry.ts` 文件头那句承诺原文就是「新增信号 = 改 registry
// 数据 + 计划里的 instances，不是改协议」——这里就是那句话里说的"registry 数据"。
//
// 【核心判据，T3 期间已拍板】"unverified" 必须出现在每个 definition 的合法 scope 集合里
// ——否则 runner 自己产出的 `SCOPE_NOT_VERIFIED` 样本会被这里再判一次 `UNKNOWN_SCOPE`，
// 两个诊断码互相矛盾，一台"没配"的机器会在 manager 侧显示成"配错了"
// （见 runner 侧 `collector.rs::UNVERIFIED_SCOPE` 的同一条裁决）。

/** wire 上 scope 未经验证时的哨兵值——必须与 runner 侧 `collector.rs::UNVERIFIED_SCOPE` 逐字相同。 */
export const UNVERIFIED_SCOPE = 'unverified'

export interface TelemetryDefinition {
  readonly definitionId: string
  readonly definitionRevision: number
  /** 合法的 scope 值域——`UNVERIFIED_SCOPE` 必须包含在每一条里，见文件头。 */
  readonly legalScopes: readonly string[]
}

/**
 * 已知信号清单。**只包含 runner 侧已实现的信号**（T2：`crates/forge-runner/src/telemetry/
 * {cpu,memory}.rs`）——registry 里有一条不代表这个信号已经在被采集（那是计划 instances
 * 的事），只代表"如果 runner 报了这个 (definitionId, definitionRevision)，manager 认识它"。
 *
 * scope 值域来自 runner 侧 `ReadSource::scope()`（memory.rs）与 `verified_scope()` 配置值
 * （两者共同决定 wire 上会出现哪些字符串）：
 *   cpu.busy_ratio         —— 100% 依赖本地 `cpu_scope` 配置，当前唯一验证过的值是 execution-host
 *   memory.available_ratio —— Linux：execution-host（Host 分支）/ execution-container-cgroup
 *                              （ContainerCgroup 分支，自验证）
 *   memory.pressure_level  —— macOS：只有 execution-host（没有 cgroup 概念）
 *   system.logical_cores    —— 静态核数，legalScopes 与 cpu.busy_ratio 对齐
 *   system.total_memory_bytes —— 静态总量，legalScopes 与 memory.available_ratio 对齐
 */
export const TELEMETRY_DEFINITIONS: readonly TelemetryDefinition[] = [
  {
    definitionId: 'cpu.busy_ratio',
    definitionRevision: 1,
    legalScopes: ['execution-host', UNVERIFIED_SCOPE],
  },
  {
    definitionId: 'memory.available_ratio',
    definitionRevision: 1,
    legalScopes: ['execution-host', 'execution-container-cgroup', UNVERIFIED_SCOPE],
  },
  {
    definitionId: 'memory.pressure_level',
    definitionRevision: 1,
    legalScopes: ['execution-host', UNVERIFIED_SCOPE],
  },
  {
    // 静态核数必须与 cpu.busy_ratio 使用同一 scope，才能参与 cores × (1 - busy_ratio)。
    definitionId: 'system.logical_cores',
    definitionRevision: 1,
    legalScopes: ['execution-host', UNVERIFIED_SCOPE],
  },
  {
    // 静态总内存必须与 memory.available_ratio 使用同一 scope；有限 cgroup 下这里的总量是
    // cgroup limit，不是宿主 MemTotal，避免静态分母与动态比例混源。
    definitionId: 'system.total_memory_bytes',
    definitionRevision: 1,
    legalScopes: ['execution-host', 'execution-container-cgroup', UNVERIFIED_SCOPE],
  },
] as const

function definitionKey(definitionId: string, definitionRevision: number): string {
  return `${definitionId}@${definitionRevision}`
}

const BY_ID_AND_REVISION = new Map<string, TelemetryDefinition>(
  TELEMETRY_DEFINITIONS.map((d) => [definitionKey(d.definitionId, d.definitionRevision), d]),
)

/**
 * 按 (definitionId, definitionRevision) **精确匹配**——不是只查 definitionId。
 * 理由同 runner 侧 T4 的 `TelemetryDriver::apply_plan`：只查 definitionId 会让 manager
 * 把一个它其实不认识的口径版本当成认识的那个去解释，这正是 revision 字段要防的"猜"。
 */
export function findDefinition(definitionId: string, definitionRevision: number): TelemetryDefinition | undefined {
  return BY_ID_AND_REVISION.get(definitionKey(definitionId, definitionRevision))
}

export function isLegalScope(definition: TelemetryDefinition, scope: string): boolean {
  return definition.legalScopes.includes(scope)
}
