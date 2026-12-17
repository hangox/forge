#!/usr/bin/env node
// ReadStats parser 负对照：同一个 marker、同一个 job，但旧 request_id 不能被当前窗口选中。
import { selectLogViewReadStats } from './log-view-stats.mjs'

const lines = [
  'DEBUG log_view_read_stats correlation="req_old" request_id="req_old" job_id="job_same" mode="snapshot" read_bytes=12 read_calls=1 output_body_bytes=5 returned_lines=1 outcome="completed"',
  'DEBUG log_view_read_stats correlation="req_current" request_id="req_current" job_id="job_same" mode="snapshot" read_bytes=34 read_calls=2 output_body_bytes=8 returned_lines=2 outcome="completed"',
]
const selected = selectLogViewReadStats(lines, { jobId: 'job_same', requestId: 'req_current', mode: 'snapshot' })
if (selected[0].readBytes !== 34) throw new Error(`选错旧 request_id: ${JSON.stringify(selected)}`)
let rejected = false
try {
  selectLogViewReadStats(lines, { jobId: 'job_same', requestId: 'req_missing', mode: 'snapshot' })
} catch {
  rejected = true
}
if (!rejected) throw new Error('缺失 request_id 没有被拒绝')
console.log(JSON.stringify({ ok: true, selectedReadBytes: selected[0].readBytes, oldSameJobRejected: rejected }))
