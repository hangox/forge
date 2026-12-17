// 生成一个**大尺寸合成 job** 到临时验收 HOME 里，用来把「78k 行量级」这一格验收补回来。
//
// 背景：旧页面有一条端到端判据是拿一个真实的**溢出 job**（78,628 条事件 / 5.2MB）跑的，
// 它守的是"诊断页在真实体量下不会把主线程/内存打爆"。那台机器上那个 job 已经不在了
// （reviewer 复核时指出这条端到端**没有等价物**）。合成一个同量级的数据集是恢复这一格的
// 最省办法：**不提交大数据文件**（15MB 级别的 ndjson 不该进 git），只提交这个生成器。
//
// ⚠️ 诚实边界：合成数据与真实溢出 job 有两点不同——
//   ① 它是均匀生成的，缺少真实 job 那种"某类事件特别密集"的分布；
//   ② 它验的是**规模下的行为**（虚拟滚动窗口、不卡不崩），而"惰性解析"这个**性质**
//      由 `src/hooks/useDiag.test.tsx` 在单元层直接断言（全量拉回后已解析项数 = 0）。
//   两者互补，不要用这个脚本去替代那条单测。
//
// 用法：
//   node crates/forge-client/ui-app/scripts/make-synthetic-big-job.cjs [行数]
//   默认 78628 行（对齐原来那个真实 job 的量级），jobId = job_bigverify
//   生成到 ${FORGE_UI_VERIFY_HOME:-/tmp/forge-ui-verify}/.forge/history/job_bigverify/
const fs = require('fs')
const path = require('path')

const N = Number(process.argv[2] || 78628)
const HOME = process.env.FORGE_UI_VERIFY_HOME || '/tmp/forge-ui-verify'
const JOB_ID = 'job_bigverify'
const dir = path.join(HOME, '.forge/history', JOB_ID)

if (!fs.existsSync(path.join(HOME, '.forge'))) {
  console.error(`✕ 找不到 ${HOME}/.forge —— 先按 ui-app/README.md 起一个临时验收环境`)
  process.exit(2)
}

fs.mkdirSync(dir, { recursive: true })

const startedAt = Date.now() - 3600_000
fs.writeFileSync(
  path.join(dir, 'meta.json'),
  JSON.stringify(
    {
      jobId: JOB_ID,
      project: 'bigverify',
      cwd: '/tmp/bigverify',
      command: ['forge', 'run', './gradlew', ':app:assembleDebug'],
      status: 'succeeded',
      childState: 'succeeded',
      exitCode: 0,
      startedAt,
      truncated: false,
    },
    null,
    2,
  ),
)

// 事件流：绝大多数是 log 行（seq 各异 ⇒ 永不计为重复），夹少量业务事件，
// 其中**故意重复** 3 次 sync_completed（诊断页必须把重复标出来）。
const out = fs.createWriteStream(path.join(dir, 'events.ndjson'))
const w = (obj) => out.write(JSON.stringify(obj) + '\n')
let seq = 0
const business = (seqNo, ev) => ({
  localSeq: seqNo,
  recvAtMs: startedAt + seqNo,
  invocationId: 'sess_bigverify',
  event: { ...ev, jobId: JOB_ID },
})
w(business(seq++, { event: 'session_started', protocolVersion: 2, clientVersion: 'v-test' }))
w(business(seq++, { event: 'context', project: 'bigverify' }))
w(business(seq++, { event: 'job_submitted', status: 'leased', workspaceQueuePosition: 0 }))
for (let i = 0; i < 3; i++) {
  w(business(seq++, { event: 'sync_completed', mode: 'incremental', files: 2, bytes: 1536, durationMs: 6600, throughputBytesPerSecond: 0, seq: 7 }))
}
for (let i = 0; i < N; i++) {
  w({
    localSeq: seq++,
    recvAtMs: startedAt + seq,
    invocationId: 'sess_bigverify',
    event: { event: 'log', jobId: JOB_ID, seq: i, line: `[stdout] synthetic line ${i} ${'x'.repeat(40)}` },
  })
}
w(business(seq++, { event: 'completed', jobStatus: 'succeeded', exitCode: 0 }))
out.end()

// build.log：给日志页一个真实体量（约 2MB），首连只拉尾部 64KB 的路径也顺便压到。
const logLines = []
for (let i = 0; i < 20000; i++) {
  logLines.push(i % 7 === 0 ? `\x1b[32m[stdout] OK ${i}\x1b[0m done` : `[stdout] synthetic log line ${i} ${'y'.repeat(60)}`)
}
fs.writeFileSync(path.join(dir, 'build.log'), logLines.join('\n') + '\n')

// ⚠️ 只能在写流 finish **之后**才能 stat：`out.end()` 是异步的，早一步 stat 会 ENOENT，
// 而那个报错看起来像"文件根本没生成"（写成顺序依赖，不是"运气不好"）。
out.on('finish', () => {
  const size = (f) => (fs.statSync(path.join(dir, f)).size / 1024 / 1024).toFixed(1) + 'MB'
  console.log(`✅ 生成 ${dir}`)
  console.log(`   events.ndjson ${size('events.ndjson')}（${seq} 条，其中 log ${N} 条、重复 sync_completed 3 条）`)
  console.log(`   build.log     ${size('build.log')}`)
  console.log(`   访问：/<project>/<jobId> = /bigverify/${JOB_ID}`)
})
