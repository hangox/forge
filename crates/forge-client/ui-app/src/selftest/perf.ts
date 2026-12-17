/**
 * `?selftest=perf`：**主线程有没有卡**的性能探针。
 *
 * 从旧页面逐字搬过来，三条设计都有现场依据：
 *
 * ① **双度量**：`longtask` + 100ms `setInterval` 的实际漂移。主线程被占住时 timer
 *    必然迟到——任何浏览器都有这个信号，不依赖 longtask 支持。
 *    ⚠️ qa 实测：`longtask` 在部分 Chrome for Testing 构建里**不产出条目**——不报错、
 *    `observe` 正常返回，输出恒 `{0, 0, pass:true}`，与「页面完全不卡」完全同形（§㊺）。
 * ② **探针自证**：启动时故意制造 400ms 忙循环，**两组度量必须至少一组捕获它**，
 *    否则判 FAIL——探针失效时绝不允许输出 `pass:true`。
 * ③ **输出带原始样本**，不只带结论：没有一段不经过判断逻辑的原始事实，探针坏了永远看不出来。
 */

const longTasks: number[] = []
const driftSamples: number[] = []

try {
  new PerformanceObserver((list) => {
    for (const e of list.getEntries()) longTasks.push(Math.round(e.duration))
  }).observe({ entryTypes: ['longtask'] })
} catch {
  /* 不支持 longtask：靠漂移度量（见下） */
}

let lastTick = performance.now()
window.setInterval(() => {
  const now = performance.now()
  const gap = now - lastTick
  lastTick = now
  // 只记显著漂移（>200ms）——原始事实，不做任何判断。
  if (gap > 200) driftSamples.push(Math.round(gap))
}, 100)

function busyBlock(ms: number): void {
  const t = performance.now()
  while (performance.now() - t < ms) {
    /* 故意占住主线程 */
  }
}

export function startPerfProbe(): void {
  const probe = { checked: false, ok: false, longtaskSaw: false, driftSaw: false, reason: '自证中…' }
  // ② 自证：400ms 忙循环必须在至少一组度量里现形。
  busyBlock(400)
  window.setTimeout(() => {
    probe.checked = true
    probe.longtaskSaw = longTasks.some((d) => d >= 300)
    probe.driftSaw = driftSamples.some((g) => g >= 300)
    probe.ok = probe.longtaskSaw || probe.driftSaw
    probe.reason = probe.ok
      ? '探针自证通过（400ms 忙循环被度量捕获）'
      : '探针失效：400ms 忙循环两组度量都没捕获——本环境性能数字不可信，pass 恒 false'
    renderPerfResult(probe)
  }, 600)
  window.setInterval(() => renderPerfResult(probe), 500)
}

function renderPerfResult(probe: { checked: boolean; ok: boolean }): void {
  let el = document.getElementById('perf-result')
  if (!el) {
    el = document.createElement('pre')
    el.id = 'perf-result'
    document.body.appendChild(el)
  }
  const maxLong = longTasks.length ? longTasks.reduce((a, b) => Math.max(a, b), 0) : 0
  const maxDrift = driftSamples.length ? driftSamples.reduce((a, b) => Math.max(a, b), 0) : 0
  const pass = probe.checked && probe.ok && maxLong <= 200 && maxDrift <= 200
  el.textContent = JSON.stringify(
    {
      pass,
      probe,
      maxLongTaskMs: maxLong,
      maxTimerDriftMs: maxDrift,
      // 原始事实（§㊺：输出里必须有不经过判断逻辑的样本，探针坏了才看得见）
      longTaskSamples: longTasks.slice(-10),
      driftSamples: driftSamples.slice(-10),
      note: '判据：探针自证通过 + 全流程（加载+选中最大 job+切遍 4 标签页）maxLongTaskMs 与 maxTimerDriftMs 均 <= 200。依据：50ms 是 longtask 阈值；「无响应」弹窗 10s 量级；200ms 留 50 倍余量。',
    },
    null,
    2,
  )
}
