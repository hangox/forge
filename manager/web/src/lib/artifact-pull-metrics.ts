// manager/web/src/lib/artifact-pull-metrics.ts —— 产物拉取明细行的两个纯计算。
//
// 从 artifact-pull-section.tsx 抽出来（reviewer 复核 minor #1：这两个函数本身不含 JSX/DOM，
// 抽到 lib/ 能在不引入组件测试基建（jsdom/Testing Library）的前提下独立单测——沿用
// format.test.ts 那套"纯函数直接跑 vitest"的路子，见 vitest.config.ts 的
// `web/src/lib/**/*.test.ts` include）。
//
// docs/design/20 §5.3/§4.2/§248。

import type { ArtifactPullItemView } from './api'
import { formatBytes, formatRatioAsPercent } from './format'

/** transferredBytes vs originalBytes 的对比文案（§5.3 第二句）。full 模式下两者恒等
 * （client 侧 §5.2 定义：sha256 校验通过 ⟹ 收到字节数 = 权威大小），没有信息量，不显示；
 * 失败项的 transferredBytes 是"失败前已接收的部分字节"，跟"节省/额外传输"这套语义不兼容，
 * 同样不显示。`transferredBytes > originalBytes`（只有 fallback-full 会出现：探测字节 +
 * 全量）时不显示负"节省率"，改显示"额外传输 X MB"。 */
export function bytesComparisonLabel(item: ArtifactPullItemView): string | null {
  if (item.mode === 'full' || item.outcome !== 'succeeded' || item.originalBytes <= 0) return null
  const diff = item.originalBytes - item.transferredBytes
  if (diff >= 0) return `省了 ${formatRatioAsPercent(diff / item.originalBytes)}`
  return `额外传输 ${formatBytes(-diff)}`
}

/** 同一 artifact（sha256 相同）在**同一个 job** 里的其它成功 attempt——V1 唯一允许的对比
 * 维度（design/20 §4.2/§248：跨 job 拿"该 client 平时有多快"当基线的设计已被否决——reviewer
 * 用真实数据证实同一 client 直连 10.10 MiB/s、走 relay 只有 0.11 MiB/s，纯选路差异，跨 job
 * 均值会把"这次运气不好走了 relay"误判成"变慢了 98%"）。`allItemsBySha` 由调用方
 * （`ArtifactPullSection`）用当前已加载的 session 列表建好，这里只取出并排除自己。
 *
 * 【已知限制，继承自既有分页实现，非本函数引入】只看当前已加载的分页第一页——翻页之后的
 * 历史 attempt 看不到；这是现有 `listPullObservations` 分页设计的既有边界，不是本次改动
 * 新增的缺口。 */
export function sameArtifactHistory(item: ArtifactPullItemView, allItemsBySha: Map<string, ArtifactPullItemView[]>): ArtifactPullItemView[] {
  return (allItemsBySha.get(item.artifactSha256) ?? []).filter((other) => other.id !== item.id)
}
