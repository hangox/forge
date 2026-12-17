// manager/web/src/lib/telemetry-cell-render.ts
//
// 「一个 (runner, definition) 格子该显示什么」的纯逻辑——从 telemetry-cell.tsx 组件里摘出来，
// 理由跟这个仓库一贯的判据一样（Rust 侧 `overflow_delta_if_grew` 那类先例）：组件本身不可
// 直接单测（要挂 React 渲染器），但判断逻辑本身可以、也应该独立可测。T7 裁决⑤的反证
// （"造一个 failed/stale 样本，确认不会被显示成数字或 0"）就锚定在这层纯函数上。
//
// ⚠️ 下面的 switch 覆盖 `TelemetrySampleView['state']` 的全部七支，少写一支是编译期报错
// （TypeScript 对判别联合的穷尽检查），不是留一个 `default` 悄悄吞掉未来新增的状态。

import { formatTelemetryValue } from './telemetry-definitions'
import { telemetryErrorCodeInfo } from './telemetry-error-codes'
import type { TelemetrySampleView } from '@schema'

/** 组件要渲染的内容——判别联合，**没有任何一支是"裸数字/裸 null"**：这正是 T7 裁决②
 * 要防的东西在这一层的落点，`kind: 'value'` 只可能来自 `TelemetrySampleView` 的 `ok` 分支
 * （或本文件底部的"数据异常"兜底），failed/unsupported/stale 结构性地只能落进
 * `kind: 'diagnostic'`，组件拿到 `kind: 'value'` 时不需要（也没有信息）去怀疑它是不是
 * 一个被压扁的错误状态。 */
export type TelemetryCellRender =
  | { kind: 'text'; text: string; tone: 'not-planned' | 'awaiting' | 'missing' | 'error' }
  | { kind: 'value'; text: string; receivedAt: number }
  | {
      kind: 'diagnostic'
      stateLabel: string
      errorCode: string | undefined
      summary: string
      nextAction: string
      receivedAt: number
    }

function diagnosticStateLabel(state: 'failed' | 'unsupported' | 'stale'): string {
  switch (state) {
    case 'failed':
      return '失败'
    case 'unsupported':
      return '不支持'
    case 'stale':
      return '陈旧'
  }
}

export function renderTelemetryCell(sample: TelemetrySampleView | undefined, definitionId = ''): TelemetryCellRender {
  // `undefined` 不是七态之一——`noUncheckedIndexedAccess` 逼出来的类型，理论上不该发生
  // （服务端为每个 definitionId 都填充了对应的 samples 条目）。真的发生时不能静默跳过
  // 变成空白格（T7 裁决④），显眼报错，逼着排查服务端响应哪里漏填了。
  if (sample === undefined) {
    return { kind: 'text', text: '数据异常：服务端响应缺这一格', tone: 'error' }
  }

  switch (sample.state) {
    case 'not-planned':
      // 🔴 这一态**不是**"已启用但无数据"——它是"这个信号从没被下发过计划"，语义上
      // 跟这台 runner、跟这次采集完全无关，不该用任何警示色（裁决④，前提⑥的落点）。
      return { kind: 'text', text: '未参与', tone: 'not-planned' }

    case 'awaiting-first-report':
      // manager 刚重启，仓库还是空的——不是缺失，是"还没来得及"。用中性色，不是警示色，
      // 否则每次 manager 重启后的头几分钟，整页都会显得"全部缺失"，制造假警报。
      return { kind: 'text', text: '等待首次上报…', tone: 'awaiting' }

    case 'missing':
      return { kind: 'text', text: '缺失', tone: 'missing' }

    case 'ok':
      return { kind: 'value', text: formatTelemetryValue(sample.value, definitionId), receivedAt: sample.receivedAt }

    case 'failed':
    case 'unsupported':
    case 'stale': {
      // 三态共用同一种"非 ok"外观，但 errorCode 对应的下一步动作各自不同——不是靠渲染时
      // 记得判断，是 telemetryErrorCodeInfo 这张显式字典（裁决③）。
      const info = telemetryErrorCodeInfo(sample.errorCode)
      return {
        kind: 'diagnostic',
        stateLabel: diagnosticStateLabel(sample.state),
        errorCode: sample.errorCode,
        summary: info.summary,
        nextAction: info.nextAction,
        receivedAt: sample.receivedAt,
      }
    }
  }
}
