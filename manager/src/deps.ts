// manager/src/deps.ts —— 各 routes 工厂共用的依赖包。
//
// `reduce` 是 createReducer({ pickRunner: defaultPickRunner }) 的产物，只在这里 new 一次
// （app.ts 装配时），所有路由共用同一个纯函数——它本身无状态，多份实例也无所谓，只是没必要。

import type { Config } from './lib/config.ts'
import type { Db } from './db/client.ts'
import type { Event, Model, TransitionResult } from './core/model/types.ts'
import type { TunnelRegistry } from './lib/tunnel-registry.ts'
import type { CapabilitySigner } from './lib/capability-signer.ts'
import type { DownloadSemaphore } from './lib/client-release-store.ts'
import type { TelemetrySampleStore } from './lib/telemetry-sample-store.ts'
import type { LoadAwareSchedulingSettings } from './lib/load-aware-scheduling-settings.ts'
import type { DebugSessionRegistry } from './lib/debug-session-registry.ts'
import type { AlertSettings } from './lib/alert-settings.ts'
import type { WebhookDispatcher } from './lib/webhook-dispatcher.ts'
import type { AlertWatcher } from './lib/alert-watcher.ts'
import type { JobEventBus } from './lib/job-event-bus.ts'

export interface AppDeps {
  db: Db
  config: Config
  reduce: (model: Model, event: Event) => TransitionResult
  // runner↔manager 反向隧道（#54）——进程内单例，`routes/tunnel.ts`（写会话）和
  // `routes/api-jobs.ts`（读会话代理请求）共用同一个实例，见 `lib/tunnel-registry.ts`
  // 文件头"为什么不落库"。
  tunnelRegistry: TunnelRegistry
  // D 档 T08：capability 签发器。null = 未配置 capability（测试 / 未启用 Iroh 的场景），
  // 生产配了 FORGE_CAPABILITY_PRIVATE_KEY_PATH 后由 app.ts 加载。
  capabilitySigner: CapabilitySigner | null
  // CLI 分发（docs/design/24 §5.4）：公开下载端点的进程内并发信号量。
  // 🔴 **必须是 createApp 里 new 的一个实例、经 deps 传下去**，不能是模块级全局单例：
  // 同 TunnelRegistry 的处理，而这里多一层具体理由——测试要能 `setMax(1)` 把 429 那条路径
  // 真跑到，模块级单例会让"一个测试改了上限"泄漏到同进程里所有其它测试文件（表现是别处
  // 偶发 429，且随测试文件执行顺序变化，比功能坏了更难查）。
  clientDownloads: DownloadSemaphore
  // runner-telemetry-v1（T5）：样本去重/暂存的进程内单例——同 tunnelRegistry 的理由，
  // 见 `lib/telemetry-sample-store.ts` 文件头「为什么内存不落库」。
  telemetrySampleStore: TelemetrySampleStore
  // T7：本次 manager 进程的启动时刻（`createApp` 调用时用 `now()` 设一次，进程存活期间
  // 不变）。`telemetrySampleStore` 是纯内存仓库，manager 一重启它就清空——`api-runner-
  // telemetry.ts` 用这个字段区分"仓库刚清空、样本还没来得及重新上报"和"真的缺失"，
  // 不这样区分就是又一个"两种情况长得一样"的格子（见该路由文件头）。
  managerStartedAt: number
  // T9：负载感知调度开关的进程内热投影。管理 API 写库后同步更新，调度读取它而不是每次查库。
  loadAwareSchedulingSettings: LoadAwareSchedulingSettings
  // 远程求助会话（docs/design/36 §7）：进程内单例，同 tunnelRegistry 的理由——
  // **内存是真相源，`debug_sessions` 表只是投影**（§7.6 只存元数据）。经 deps 传下去而不是
  // 模块级全局，还有一条具体理由：它挂着一条 `setInterval`，测试要在 afterEach 里 `close()`；
  // 全局单例会让一个测试的计时器泄漏到同进程的其它测试文件里（表现是随执行顺序变化的偶发失败）。
  debugSessionRegistry: DebugSessionRegistry
  // Runner 告警与 Webhook 通知（docs/design/46）：进程内热配置、异步投递池与 15s 后台巡检器。
  // 同样在 createApp 里实例化并经 deps 传下（各自内部定时器 .unref() 且自带 DB 关闭自停），
  // 避免模块级单例泄漏到同进程其它测试文件。
  alertSettings: AlertSettings
  webhookDispatcher: WebhookDispatcher
  alertWatcher: AlertWatcher
  // 进程内 job 状态变更广播总线：消除 SSE 1Hz 空转查库，按需毫秒级唤醒订阅者。
  jobEventBus: JobEventBus
}
