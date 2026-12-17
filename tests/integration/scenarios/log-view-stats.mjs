// log-view ReadStats 严格解析器：只接受正式 event=log_view_read_stats。
// 过滤维度必须同时包含 job_id + request_id + mode；同 job 的旧窗口行不得冒充本次请求。

const ANSI_RE = /\[[0-9;]*m/g

export function parseLogViewReadStatsLine(line) {
  const clean = line.replace(ANSI_RE, '')
  if (!clean.includes('log_view_read_stats')) return null

  const field = (name) => clean.match(new RegExp(`${name}\\s*=\\s*"?([^" ]+)"?`))?.[1] ?? null
  const requestId = field('request_id')
  const correlation = field('correlation')
  const jobId = field('job_id')
  const mode = field('mode')
  const readBytes = field('read_bytes')
  const readCalls = field('read_calls')
  const outputBodyBytes = field('output_body_bytes')
  const returnedLines = field('returned_lines')
  const outcome = field('outcome')

  return {
    line: clean,
    requestId,
    correlation,
    jobId,
    mode,
    readBytes: readBytes === null ? null : Number(readBytes),
    readCalls: readCalls === null ? null : Number(readCalls),
    outputBodyBytes: outputBodyBytes === null ? null : Number(outputBodyBytes),
    returnedLines: returnedLines === null ? null : Number(returnedLines),
    outcome,
  }
}

export function selectLogViewReadStats(lines, options) {
  const { jobId, requestId, mode, expectedCount = 1 } = options
  if (!requestId || requestId === 'runner-log-view') throw new Error(`缺少唯一 request_id: ${requestId}`)

  const parsed = lines.map(parseLogViewReadStatsLine).filter(Boolean)
  const missingFields = parsed.find((entry) =>
    entry.jobId === jobId && entry.requestId === requestId &&
    (entry.correlation !== requestId || entry.outputBodyBytes === null || entry.outcome === null),
  )
  if (missingFields) throw new Error(`ReadStats 正式字段缺失或 correlation 不一致: ${missingFields.line}`)

  const selected = parsed.filter((entry) =>
    entry.jobId === jobId && entry.requestId === requestId && (mode === undefined || entry.mode === mode),
  )
  if (selected.length !== expectedCount) {
    throw new Error(`ReadStats 窗口数量不符: job=${jobId} request=${requestId} mode=${mode ?? '*'} expected=${expectedCount} actual=${selected.length}\n${selected.map((entry) => entry.line).join('\n')}`)
  }
  return selected
}
