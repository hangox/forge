#!/usr/bin/env node
// forge log-view 黑盒环回场景。
//
// 入口依赖 tests/integration/harness/env.sh up 已经启动真实 manager/runner，并且调用者
// 通过环境变量提供本次 runId 的路径与 manager 端口。这个脚本不访问生产，不改数据库，
// 只创建测试 project/job，并且只改 FORGE_TEST_ROOT/runner/logs 下已终态 fixture job 的
// 原日志文件。
//
// 覆盖：
//   - 1/50/512MiB 同尾稀疏日志：正文/行数/响应 frame 预算、cursor 分页、尾部等价；
//   - UTF-8、CRLF、无末尾换行和独立无换行长行；
//   - follow 首窗、batch、Last-Event-ID resume 与跨批次 key 去重；
//   - 旧 `/api/jobs/:id/logs` SSE/raw 回归；
//   - runner docker logs 中的结构化 reader ReadStats 与文件 stat/响应字节并排记录。
//
// 真实 runner 尚未提供 log-view 或 ReadStats 时，场景会明确失败；不能把 unavailable、HTTP
// 200、响应字节或页面显示行数当成通过。

import {
  existsSync,
  openSync,
  closeSync,
  readFileSync,
  readSync,
  renameSync,
  statSync,
} from 'node:fs'
import { execFileSync } from 'node:child_process'
import { join } from 'node:path'
import { createLoopbackProject } from './loopback-project.mjs'
import { managerContainerNameFromTestRoot, queryJobRow } from './manager-db.mjs'
import { parseByteSize, replaceUtf8Lines, seedSparseLog, seedSparseLogInPlace, writeUtf8Lines } from './log-fixture-lib.mjs'
import { selectLogViewReadStats } from './log-view-stats.mjs'

const FORGE_TEST_ROOT = requiredEnv('FORGE_TEST_ROOT')
const MANAGER_BASE_URL = requiredEnv('MANAGER_BASE_URL')
const FIXTURE_IMAGE_TAG = requiredEnv('FIXTURE_IMAGE_TAG')
const BOOTSTRAP_KEY = process.env.FORGE_BOOTSTRAP_KEY ?? 'forge-test-bootstrap-key'
const MANAGER_CONTAINER_NAME = process.env.MANAGER_CONTAINER_NAME ?? managerContainerNameFromTestRoot(FORGE_TEST_ROOT)
const RUNNER_STATE_PATH = process.env.RUNNER_STATE_PATH ?? `${FORGE_TEST_ROOT}/runner/runner-state.json`
const RUN_ID = FORGE_TEST_ROOT.split('/').filter(Boolean).at(-1)
const RUNNER_CONTAINER_NAME = process.env.RUNNER_CONTAINER_NAME ?? `forge-${RUN_ID}-runner`
const TAIL_TEXT = process.env.LOG_TAIL_TEXT ?? '固定尾部-中文🙂-same-tail'
const PAGE_MAX_LINES = 1_000
const PAGE_MAX_BYTES = 512 * 1024
const BATCH_MAX_LINES = 256
const BATCH_MAX_BYTES = 64 * 1024
const SNAPSHOT_FRAME_MAX_BYTES = 4 * 1024 * 1024
const BATCH_FRAME_MAX_BYTES = 512 * 1024
const ENCODER = new TextEncoder()
// 正式 E2E 不允许以环境开关放宽观测：旧 marker、默认 request_id 或缺 output_body_bytes 均失败。

function requiredEnv(name) {
  const value = process.env[name]
  if (!value) throw new Error(`缺少环境变量 ${name}`)
  return value
}

function assert(condition, message) {
  if (!condition) throw new Error(`断言失败: ${message}`)
}

function logPath(jobId) {
  return join(FORGE_TEST_ROOT, 'runner', 'logs', `${jobId}.log`)
}

function row(jobId) {
  return queryJobRow(MANAGER_CONTAINER_NAME, jobId, ['status', 'error', 'started_at', 'runner_id', 'artifacts_result'])
}

async function request(method, path, options = {}) {
  const headers = { ...(options.headers ?? {}) }
  if (options.cookie) headers.cookie = options.cookie
  if (options.token) headers.authorization = `Bearer ${options.token}`
  if (options.body !== undefined) headers['content-type'] = 'application/json'
  const response = await fetch(`${MANAGER_BASE_URL}${path}`, {
    method,
    headers,
    body: options.body === undefined ? undefined : JSON.stringify(options.body),
    signal: options.signal,
  })
  const bytes = Buffer.from(await response.arrayBuffer())
  const text = bytes.toString('utf8')
  let json = null
  try {
    json = text.length === 0 ? null : JSON.parse(text)
  } catch {
    // SSE/raw/plain 响应不是 JSON；调用方按 content-type 处理。
  }
  return { response, status: response.status, headers: response.headers, bytes, text, json }
}

async function loginAdmin() {
  const result = await request('POST', '/api/session', { body: { token: BOOTSTRAP_KEY } })
  assert(result.status === 200, `admin session 失败: ${result.status} ${result.text}`)
  const setCookie = result.headers.get('set-cookie')
  assert(setCookie, 'admin session 缺少 set-cookie')
  return setCookie.split(';', 1)[0]
}

function runnerState() {
  assert(existsSync(RUNNER_STATE_PATH), `runner state 不存在: ${RUNNER_STATE_PATH}`)
  const state = JSON.parse(readFileSync(RUNNER_STATE_PATH, 'utf8'))
  assert(state.runner_id && state.runner_token, `runner state 不完整: ${JSON.stringify(state)}`)
  return state
}

async function waitFor(jobId, predicate, timeoutMs, label) {
  const started = Date.now()
  let last = null
  while (Date.now() - started < timeoutMs) {
    last = row(jobId)
    if (predicate(last)) return last
    await new Promise((resolve) => setTimeout(resolve, 200))
  }
  throw new Error(`等待 ${label} 超时: job=${jobId} last=${JSON.stringify(last)}`)
}

async function createFixtureJob(projectAuth, runner, command) {
  const submitted = await request('POST', '/v1/builds', {
    token: projectAuth.token,
    body: {
      project: projectAuth.name,
      command,
      artifacts: ['build/out.txt'],
      imageTag: FIXTURE_IMAGE_TAG,
      config: {
        mounts: [],
        dockerArgs: {},
        env: {},
        sync: { exclude: ['.git'] },
        image: { source: 'registry', image: FIXTURE_IMAGE_TAG, tag: FIXTURE_IMAGE_TAG },
      },
    },
  })
  assert(submitted.status === 200, `提交 fixture job 失败: ${submitted.status} ${submitted.text}`)
  assert(submitted.json?.jobId && submitted.json?.jobSecret, `提交响应缺少 jobId/jobSecret: ${submitted.text}`)
  const build = submitted.json
  assert(build.runner?.id === runner.runner_id, `job 未派给本次 runner: ${JSON.stringify(build.runner)}`)

  const lease = await request('PUT', `/v1/builds/${build.jobId}/lease`, { token: projectAuth.token })
  assert(lease.status === 200, `续租失败: ${lease.status} ${lease.text}`)

  const reservationId = `rsv_log_view_${Date.now()}_${Math.random().toString(16).slice(2)}`
  const reservation = await request('POST', '/v1/reservations/verify', {
    token: runner.runner_token,
    body: {
      jobId: build.jobId,
      jobSecret: build.jobSecret,
      runnerId: runner.runner_id,
      manifestVersion: 1,
      reservationId,
    },
  })
  assert(reservation.status === 200 && reservation.json?.ok === true, `reservation 失败: ${reservation.status} ${reservation.text}`)

  const ready = await request('POST', `/v1/builds/${build.jobId}/ready`, {
    token: projectAuth.token,
    body: { manifestVersion: 1, reservationId, syncedCommit: 'log-view-e2e', syncStats: { mode: 'full', bytes: 0, files: 0 } },
  })
  assert(ready.status === 200, `ready 失败: ${ready.status} ${ready.text}`)
  return build
}

function parseSseBlock(block, separatorBytes = 0) {
  let event = 'message'
  let id
  const data = []
  for (const line of block.split(/\r?\n/)) {
    if (line.startsWith(':')) continue
    if (line.startsWith('event:')) event = line.slice('event:'.length).trim()
    else if (line.startsWith('id:')) id = line.slice('id:'.length).trim()
    else if (line.startsWith('data:')) data.push(line.slice('data:'.length).replace(/^ /, ''))
  }
  const rawBytes = ENCODER.encode(block).byteLength + separatorBytes
  let json = null
  const dataText = data.join('\n')
  if (dataText) {
    try {
      json = JSON.parse(dataText)
    } catch {
      throw new Error(`SSE ${event} data 不是 JSON: ${dataText.slice(0, 512)}`)
    }
  }
  return { event, id, data: json, dataText, rawBytes }
}

/**
 * 读取有界 SSE。stopWhen 返回 true 时主动取消上游，用于验证取消与 resume；取消不算完整流通过。
 */
async function readSse(path, cookie, options = {}) {
  const headers = { cookie, accept: 'text/event-stream' }
  if (options.lastEventId !== undefined) headers['last-event-id'] = String(options.lastEventId)
  const response = await fetch(`${MANAGER_BASE_URL}${path}`, { headers, signal: options.signal })
  assert(response.status === 200, `SSE ${path} HTTP ${response.status}`)
  assert((response.headers.get('content-type') ?? '').includes('text/event-stream'), `SSE content-type 异常: ${response.headers.get('content-type')}`)
  assert(response.body, 'SSE 缺少 response.body')

  const reader = response.body.getReader()
  const decoder = new TextDecoder()
  const events = []
  let pending = ''
  let wireBytes = 0
  let stopped = false
  const maxWireBytes = options.maxWireBytes ?? 8 * 1024 * 1024

  const consumeBlock = async (block, separatorBytes = 0) => {
    const parsed = parseSseBlock(block, separatorBytes)
    events.push(parsed)
    if (typeof options.stopWhen === 'function' && options.stopWhen(parsed)) {
      stopped = true
      await reader.cancel()
      return true
    }
    return parsed.event === 'done' || parsed.event === 'unavailable'
  }

  while (!stopped) {
    const next = await reader.read()
    if (next.done) break
    wireBytes += next.value.byteLength
    assert(wireBytes <= maxWireBytes, `SSE 响应超出测试保护上限: ${wireBytes}`)
    pending += decoder.decode(next.value, { stream: true })
    while (true) {
      const separator = pending.match(/\r?\n\r?\n/)
      if (!separator || separator.index === undefined) break
      const block = pending.slice(0, separator.index)
      pending = pending.slice(separator.index + separator[0].length)
      if (block.trim().length === 0) continue
      if (await consumeBlock(block, separator[0].length)) {
        stopped = true
        break
      }
    }
  }
  if (!stopped) {
    pending += decoder.decode()
    if (pending.trim()) await consumeBlock(pending)
  }
  return { events, wireBytes, stopped, requestId: response.headers.get('x-forge-request-id') }
}

/** 等待 runner 的终态 log-view 流真正发出 done，再允许 host 改写日志文件。 */
async function waitForLogStreamDone(cookie, jobId, label) {
  const settled = await readSse(`/api/jobs/${jobId}/log-view?follow=1`, cookie, { maxWireBytes: 8 * 1024 * 1024 })
  const done = settled.events.at(-1)
  assert(done?.event === 'done', `${label} 终态 log-view 未收到 done: ${JSON.stringify(settled.events)}`)
  assert(done.data?.reason === 'eof' || done.data?.reason === 'terminal', `${label} 终态 log-view done.reason 异常: ${JSON.stringify(done.data)}`)
  console.log(JSON.stringify({ case: 'terminal-log-settle', label, jobId, requestId: settled.requestId, events: settled.events.map((event) => event.event) }))
  return settled
}

function jsonEvents(result, eventName) {
  return result.events.filter((event) => event.event === eventName).map((event) => event.data)
}

function validateBudget(result, label) {
  for (const event of result.events) {
    if (event.event === 'meta') {
      assert(event.rawBytes <= BATCH_FRAME_MAX_BYTES, `${label} meta SSE frame 超限: ${event.rawBytes}`)
    }
    if (event.event === 'snapshot') {
      assert(Array.isArray(event.data?.lines), `${label} snapshot 缺 lines`)
      assert(event.data.lines.length <= PAGE_MAX_LINES, `${label} snapshot 行数超限: ${event.data.lines.length}`)
      const bodyBytes = event.data.lines.reduce((sum, line) => sum + ENCODER.encode(line.text ?? '').byteLength, 0)
      assert(bodyBytes <= PAGE_MAX_BYTES, `${label} snapshot 正文超限: ${bodyBytes}`)
      assert(event.rawBytes <= SNAPSHOT_FRAME_MAX_BYTES, `${label} snapshot SSE frame 超限: ${event.rawBytes}`)
    }
    if (event.event === 'batch') {
      assert(Array.isArray(event.data?.lines), `${label} batch 缺 lines`)
      assert(event.data.lines.length <= BATCH_MAX_LINES, `${label} batch 行数超限: ${event.data.lines.length}`)
      const bodyBytes = event.data.lines.reduce((sum, line) => sum + ENCODER.encode(line.text ?? '').byteLength, 0)
      assert(bodyBytes <= BATCH_MAX_BYTES, `${label} batch 正文超限: ${bodyBytes}`)
      assert(event.rawBytes <= BATCH_FRAME_MAX_BYTES, `${label} batch SSE frame 超限: ${event.rawBytes}`)
    }
  }
  const unavailable = result.events.find((event) => event.event === 'unavailable')
  if (unavailable) throw new Error(`${label} 收到 unavailable: ${JSON.stringify(unavailable.data)}`)
}

function validateNoDuplicateKeys(result, label) {
  const seen = new Set()
  for (const event of result.events) {
    for (const line of event.data?.lines ?? []) {
      assert(line.key, `${label} 行缺稳定 key`)
      assert(!seen.has(line.key), `${label} 发现重复 key: ${line.key}`)
      seen.add(line.key)
    }
  }
  return seen
}

function validateHistorySequence(result, label) {
  const names = result.events.map((event) => event.event)
  assert(names[0] === 'meta' && names[1] === 'snapshot' && names.at(-1) === 'done', `${label} 必须是 meta→snapshot→done，实际=${names.join(',')}`)
  assert(result.events.at(-1)?.data?.reason === 'eof', `${label} done.reason 必须是 eof，实际=${JSON.stringify(result.events.at(-1)?.data)}`)
  assert(!names.includes('unavailable'), `${label} 不应收到 unavailable: ${JSON.stringify(result.events)}`)
}

function readFileTail(filePath, byteCount) {
  const stat = statSync(filePath)
  const size = Math.min(stat.size, byteCount)
  const fd = openSync(filePath, 'r')
  const buffer = Buffer.alloc(size)
  try {
    readSync(fd, buffer, 0, size, stat.size - size)
  } finally {
    closeSync(fd)
  }
  return buffer.toString('utf8')
}

function hostFileToken(filePath) {
  const value = statSync(filePath, { bigint: true })
  return { inode: value.ino.toString(), size: value.size.toString(), mtimeNs: value.mtimeNs.toString() }
}

function runnerFileToken(filePath) {
  const raw = execFileSync('docker', [
    'exec', RUNNER_CONTAINER_NAME, 'sh', '-lc',
    `stat -c '%i|%s|%Y|%y' "${filePath}"`,
  ], { encoding: 'utf8' }).trim()
  const [inode, size, seconds, humanMtime] = raw.split('|')
  const fraction = humanMtime?.match(/\.(\d{9})/)?.[1] ?? '0'
  return { raw, inode, size, mtimeNs: (BigInt(seconds) * 1_000_000_000n + BigInt(fraction)).toString() }
}

async function waitForRunnerFileToken(filePath, label, beforeRunnerToken, timeoutMs = 10_000) {
  const expectedHost = hostFileToken(filePath)
  const started = Date.now()
  const polls = []
  while (Date.now() - started < timeoutMs) {
    try {
      const observed = runnerFileToken(filePath)
      polls.push(observed)
      const inodeChanged = observed.inode !== beforeRunnerToken.inode
      const sizeMatches = observed.size === expectedHost.size
      const mtimeDelta = Math.abs(Number(BigInt(observed.mtimeNs) - BigInt(expectedHost.mtimeNs)))
      if ((inodeChanged || observed.mtimeNs !== beforeRunnerToken.mtimeNs) && sizeMatches && mtimeDelta <= 1_000_000) {
        const result = { case: 'runner-file-token-settle', label, filePath, expectedHost, beforeRunnerToken, observed, pollCount: polls.length, elapsedMs: Date.now() - started, polls: polls.slice(-5) }
        console.log(JSON.stringify(result))
        return result
      }
    } catch (error) {
      polls.push({ error: String(error) })
    }
    await new Promise((resolve) => setTimeout(resolve, 50))
  }
  throw new Error(`${label} runner 文件 token 未在 ${timeoutMs}ms 内收敛: ${JSON.stringify({ filePath, expectedHost, beforeRunnerToken, polls: polls.slice(-10) })}`)
}

function readerStatsForJob(jobId, requestId, mode, expectedCount = 1) {
  const text = execFileSync('docker', ['logs', '--tail', '20000', RUNNER_CONTAINER_NAME], { encoding: 'utf8', maxBuffer: 16 * 1024 * 1024 })
  const lines = text.split(/\r?\n/)
  return selectLogViewReadStats(lines, { jobId, requestId, mode, expectedCount })
}

async function runTailCase(cookie, runner, totalSize) {
  const project = await createLoopbackProject(MANAGER_BASE_URL, BOOTSTRAP_KEY, `log-view-${String(totalSize).replace(/[^a-zA-Z0-9]/g, '')}`)
  const build = await createFixtureJob(project, runner, ['--ticks', '1', '--line-bytes', '64', '--line-prefix', 'fixture-前缀', '--line-ending', 'crlf'])
  await waitFor(build.jobId, (value) => value?.status === 'succeeded' || value?.status === 'failed' || value?.status === 'canceled', 60_000, 'fixture 终态')
  assert(row(build.jobId)?.status === 'succeeded', `tail case fixture 失败: ${JSON.stringify(row(build.jobId))}`)
  await waitForLogStreamDone(cookie, build.jobId, `tail-${totalSize}`)

  const file = logPath(build.jobId)
  assert(existsSync(file), `终态 job 日志不存在: ${file}`)
  const beforeRunnerToken = runnerFileToken(file)
  const seeded = seedSparseLog(file, totalSize, TAIL_TEXT, { finalNewline: false })
  await waitForRunnerFileToken(file, `tail-${totalSize}`, beforeRunnerToken)
  const fileStat = statSync(file)
  const view = await readSse(`/api/jobs/${build.jobId}/log-view?follow=0`, cookie, { maxWireBytes: SNAPSHOT_FRAME_MAX_BYTES + 128 * 1024 })
  validateBudget(view, `tail-${totalSize}`)
  validateHistorySequence(view, `tail-${totalSize}`)
  const snapshots = jsonEvents(view, 'snapshot')
  assert(snapshots.length === 1, `tail-${totalSize} 应有一个 snapshot: ${JSON.stringify(view.events)}`)
  const snapshot = snapshots[0]
  assert(snapshot.lines.some((line) => line.text.includes(TAIL_TEXT)), `tail-${totalSize} snapshot 未包含固定尾串`)
  assert(jsonEvents(view, 'done').length === 1, `tail-${totalSize} 缺 done`)

  // 稀疏文件的空洞是 NUL，不把它伪装成合法历史正文；分页用独立的全 ASCII fixture。
  assert(snapshot.beforeCursor === null || snapshot.hasMoreBefore === true, `tail-${totalSize} cursor/hasMore 不一致`)

  const directTail = readFileTail(file, Math.min(PAGE_MAX_BYTES, TAIL_TEXT.length * 4 + 32))
  assert(directTail.includes(TAIL_TEXT), `tail-${totalSize} 文件尾部未包含固定尾串`)
  const stats = readerStatsForJob(build.jobId, view.requestId, 'snapshot')
  const report = {
    case: String(totalSize),
    jobId: build.jobId,
    file: { size: fileStat.size, blocks: fileStat.blocks, tailBytes: seeded.tailBytes, finalNewline: seeded.finalNewline },
    response: { wireBytes: view.wireBytes, events: view.events.map((event) => event.event) },
    reader: stats,
  }
  console.log(JSON.stringify(report))
  return report
}

async function runPaginationCase(cookie, runner) {
  const project = await createLoopbackProject(MANAGER_BASE_URL, BOOTSTRAP_KEY, 'log-view-pagination')
  const build = await createFixtureJob(project, runner, ['--ticks', '1', '--line-bytes', '32', '--line-prefix', 'pagination'])
  await waitFor(build.jobId, (value) => ['succeeded', 'failed', 'canceled'].includes(value?.status), 60_000, 'pagination fixture 终态')
  assert(row(build.jobId)?.status === 'succeeded', `pagination fixture 失败: ${JSON.stringify(row(build.jobId))}`)
  await waitForLogStreamDone(cookie, build.jobId, 'pagination')
  const file = logPath(build.jobId)
  const beforeRunnerToken = runnerFileToken(file)
  replaceUtf8Lines(file, Array.from({ length: 1_500 }, (_, index) => `历史-${String(index).padStart(4, '0')}-中文🙂`))
  await waitForRunnerFileToken(file, 'pagination', beforeRunnerToken)

  const first = await readSse(`/api/jobs/${build.jobId}/log-view?follow=0`, cookie, { maxWireBytes: SNAPSHOT_FRAME_MAX_BYTES + 128 * 1024 })
  validateBudget(first, 'pagination-first')
  validateHistorySequence(first, 'pagination-first')
  const firstSnapshot = jsonEvents(first, 'snapshot')[0]
  assert(firstSnapshot?.beforeCursor, '1,500 行 fixture 首页必须返回 beforeCursor')
  assert(firstSnapshot.hasMoreBefore === true, '1,500 行 fixture 首页必须声明 hasMoreBefore')
  const firstKeys = validateNoDuplicateKeys(first, 'pagination-first')

  const older = await readSse(`/api/jobs/${build.jobId}/log-view?follow=0&before=${encodeURIComponent(firstSnapshot.beforeCursor)}`, cookie, { maxWireBytes: SNAPSHOT_FRAME_MAX_BYTES + 128 * 1024 })
  validateBudget(older, 'pagination-before')
  const olderKeys = validateNoDuplicateKeys(older, 'pagination-before')
  for (const key of olderKeys) assert(!firstKeys.has(key), `分页重复 key: ${key}`)
  assert(olderKeys.size > 0, 'before 分页不应返回空页')
  const firstStats = readerStatsForJob(build.jobId, first.requestId, 'snapshot')
  const olderStats = readerStatsForJob(build.jobId, older.requestId, 'snapshot')
  console.log(JSON.stringify({ case: 'pagination', jobId: build.jobId, fileBytes: statSync(file).size, firstWireBytes: first.wireBytes, olderWireBytes: older.wireBytes, reader: { first: firstStats, older: olderStats } }))
}

async function runGenerationResetCase(cookie, runner) {
  const project = await createLoopbackProject(MANAGER_BASE_URL, BOOTSTRAP_KEY, 'log-view-generation')
  const build = await createFixtureJob(project, runner, ['--ticks', '1', '--line-bytes', '32', '--line-prefix', 'generation'])
  await waitFor(build.jobId, (value) => ['succeeded', 'failed', 'canceled'].includes(value?.status), 60_000, 'generation fixture 终态')
  assert(row(build.jobId)?.status === 'succeeded', `generation fixture 失败: ${JSON.stringify(row(build.jobId))}`)
  await waitForLogStreamDone(cookie, build.jobId, 'generation')
  const file = logPath(build.jobId)
  const beforeRunnerToken = runnerFileToken(file)
  replaceUtf8Lines(file, Array.from({ length: 1_200 }, (_, index) => `old-${index}-中文🙂`))
  await waitForRunnerFileToken(file, 'generation-initial', beforeRunnerToken)
  const first = await readSse(`/api/jobs/${build.jobId}/log-view?follow=0`, cookie, { maxWireBytes: SNAPSHOT_FRAME_MAX_BYTES + 128 * 1024 })
  validateBudget(first, 'generation-first')
  validateHistorySequence(first, 'generation-first')
  const firstMeta = jsonEvents(first, 'meta')[0]
  const firstSnapshot = jsonEvents(first, 'snapshot')[0]
  assert(firstMeta?.generation && firstSnapshot?.beforeCursor, 'generation 首页缺 generation/beforeCursor')

  const replaced = `${file}.replaced`
  const beforeReplacementRunnerToken = runnerFileToken(file)
  renameSync(file, replaced)
  replaceUtf8Lines(file, Array.from({ length: 1_200 }, (_, index) => `new-${index}-替换🙂`))
  await waitForRunnerFileToken(file, 'generation-replacement', beforeReplacementRunnerToken)
  const second = await readSse(`/api/jobs/${build.jobId}/log-view?follow=0`, cookie, { maxWireBytes: SNAPSHOT_FRAME_MAX_BYTES + 128 * 1024 })
  validateBudget(second, 'generation-second')
  const secondMeta = jsonEvents(second, 'meta')[0]
  const reset = second.events.find((event) => event.event === 'reset')
  assert(reset || secondMeta?.generation !== firstMeta.generation, `替换日志文件后既无 reset 也未更换 generation: ${JSON.stringify(second.events)}`)
  const stale = await readSse(`/api/jobs/${build.jobId}/log-view?follow=0&before=${encodeURIComponent(firstSnapshot.beforeCursor)}`, cookie, { maxWireBytes: SNAPSHOT_FRAME_MAX_BYTES + 128 * 1024 })
  assert(stale.events.some((event) => event.event === 'reset') || stale.events.some((event) => event.event === 'unavailable'), `旧 cursor 未显式 reset/unavailable: ${JSON.stringify(stale.events)}`)
  const firstStats = readerStatsForJob(build.jobId, first.requestId, 'snapshot')
  const secondStats = readerStatsForJob(build.jobId, second.requestId, 'snapshot')
  console.log(JSON.stringify({ case: 'generation-reset', jobId: build.jobId, firstGeneration: firstMeta.generation, secondGeneration: secondMeta?.generation ?? null, firstWireBytes: first.wireBytes, secondWireBytes: second.wireBytes, reader: { first: firstStats, second: secondStats } }))
}

async function runLongNoNewlineCase(cookie, runner) {
  const project = await createLoopbackProject(MANAGER_BASE_URL, BOOTSTRAP_KEY, 'log-view-long-line')
  const build = await createFixtureJob(project, runner, ['--ticks', '1', '--line-bytes', '64', '--line-prefix', 'seed'])
  await waitFor(build.jobId, (value) => value?.status === 'succeeded' || value?.status === 'failed' || value?.status === 'canceled', 60_000, 'long-line fixture 终态')
  assert(row(build.jobId)?.status === 'succeeded', `long-line fixture 失败: ${JSON.stringify(row(build.jobId))}`)
  await waitForLogStreamDone(cookie, build.jobId, 'long-line')
  const file = logPath(build.jobId)
  const total = parseByteSize(process.env.LOG_LONG_LINE_BYTES ?? '2MiB')
  const beforeRunnerToken = runnerFileToken(file)
  replaceUtf8Lines(file, ['x'.repeat(total)], { finalNewline: false })
  await waitForRunnerFileToken(file, 'long-line', beforeRunnerToken)
  const view = await readSse(`/api/jobs/${build.jobId}/log-view?follow=0`, cookie, { maxWireBytes: SNAPSHOT_FRAME_MAX_BYTES + 128 * 1024 })
  validateBudget(view, 'long-line')
  validateHistorySequence(view, 'long-line')
  const snapshot = jsonEvents(view, 'snapshot')[0]
  assert(snapshot?.lines?.some((line) => line.omitted === true), '无末尾换行巨型单行应标 omitted')
  const stats = readerStatsForJob(build.jobId, view.requestId, 'snapshot')
  console.log(JSON.stringify({ case: 'long-line-no-final-newline', jobId: build.jobId, fileBytes: statSync(file).size, wireBytes: view.wireBytes, reader: stats }))
}

async function runLiveResumeCase(cookie, runner) {
  const project = await createLoopbackProject(MANAGER_BASE_URL, BOOTSTRAP_KEY, 'log-view-live')
  const build = await createFixtureJob(project, runner, ['--ticks', '200', '--sleep-ms', '100', '--line-bytes', '64', '--line-prefix', 'live-前缀'])
  await waitFor(build.jobId, (value) => value?.started_at !== null || value?.status === 'running', 15_000, 'live job started')

  const first = await readSse(`/api/jobs/${build.jobId}/log-view?follow=1`, cookie, {
    maxWireBytes: BATCH_FRAME_MAX_BYTES + SNAPSHOT_FRAME_MAX_BYTES,
    stopWhen: (event) => event.event === 'batch',
  })
  validateBudget(first, 'live-first')
  assert(first.stopped, 'live 首次流应在首个 batch 后主动取消')
  const firstBatch = first.events.find((event) => event.event === 'batch')
  assert(firstBatch?.id, `live batch 缺 SSE id，无法 resume: ${JSON.stringify(firstBatch)}`)
  assert(firstBatch.data?.cursor === firstBatch.id, `batch cursor 必须与 SSE id 相同: ${JSON.stringify(firstBatch)}`)
  validateNoDuplicateKeys(first, 'live-first')
  const firstBatchKeys = new Set((firstBatch.data.lines ?? []).map((line) => line.key))
  const resumed = await readSse(`/api/jobs/${build.jobId}/log-view?follow=1`, cookie, { lastEventId: firstBatch.id, maxWireBytes: 8 * 1024 * 1024 })
  validateBudget(resumed, 'live-resume')
  const resumedBatches = resumed.events.filter((event) => event.event === 'batch')
  for (const batch of resumedBatches) {
    assert(Number(batch.data.fromSeq) > Number(firstBatch.data.toSeq), `resume batch 起点未越过上次 toSeq: first=${firstBatch.data.toSeq} next=${batch.data.fromSeq}`)
  }
  validateNoDuplicateKeys(resumed, 'live-resume')
  for (const batch of resumedBatches) {
    for (const line of batch.data.lines ?? []) assert(!firstBatchKeys.has(line.key), `resume batch 重放重复 key: ${line.key}`)
  }
  await waitFor(build.jobId, (value) => ['succeeded', 'failed', 'canceled'].includes(value?.status), 60_000, 'live job terminal')
  const firstStats = readerStatsForJob(build.jobId, first.requestId, 'follow', 1)
  const resumedStats = readerStatsForJob(build.jobId, resumed.requestId, 'follow', 1)
  assert(firstStats[0].outcome === 'canceled', `首个 live 流取消后必须记录 outcome=canceled: ${JSON.stringify(firstStats)}`)
  assert(resumedStats[0].outcome === 'completed', `resume live 终态必须记录 outcome=completed: ${JSON.stringify(resumedStats)}`)
  console.log(JSON.stringify({ case: 'live-resume', jobId: build.jobId, firstWireBytes: first.wireBytes, resumedWireBytes: resumed.wireBytes, reader: { first: firstStats, resumed: resumedStats } }))
}

async function runRetentionCase(cookie, runner) {
  const maxBytes = parseByteSize(process.env.LOG_RETENTION_MAX_BYTES ?? '64KiB')
  const project = await createLoopbackProject(MANAGER_BASE_URL, BOOTSTRAP_KEY, `log-view-retention-${String(maxBytes)}`)
  const build = await createFixtureJob(project, runner, [
    '--ticks', '120', '--sleep-ms', '50', '--line-bytes', '1024', '--line-prefix', 'retention-中文🙂',
  ])
  await waitFor(build.jobId, (value) => value?.started_at !== null || value?.status === 'running', 15_000, 'retention job started')

  const livePromise = readSse(`/api/jobs/${build.jobId}/log-view?follow=1`, cookie, { maxWireBytes: 8 * 1024 * 1024 })
  const terminalPromise = waitFor(build.jobId, (value) => ['succeeded', 'failed', 'canceled'].includes(value?.status), 90_000, 'retention job terminal')
  const [live, terminal] = await Promise.all([livePromise, terminalPromise])
  assert(terminal?.status === 'succeeded', `retention fixture 失败: ${JSON.stringify(terminal)}`)
  validateBudget(live, 'retention-live')
  const liveLines = live.events.flatMap((event) => event.data?.lines ?? [])
  const liveText = liveLines.map((line) => line.text).join('\n')
  assert(liveLines.length > 0 && liveText.includes('retention-中文🙂'), 'retention live 流没有收到实时 retention 输出')

  const terminalView = await readSse(`/api/jobs/${build.jobId}/log-view?follow=1`, cookie, { maxWireBytes: 8 * 1024 * 1024 })
  validateBudget(terminalView, 'retention-terminal')
  const terminalMeta = jsonEvents(terminalView, 'meta')[0]
  assert(liveLines.length > 0 && liveText.includes('retention-中文🙂'), `live 未收到 retention 实时输出: lines=${liveLines.length}`)
  assert(terminalMeta?.retention?.truncated === true, `终态 meta 未标 retention.truncated=true: ${JSON.stringify(terminalMeta)}`)

  const raw = await request('GET', `/api/jobs/${build.jobId}/logs?raw=1`, { cookie })
  assert(raw.status === 200, `retention raw 下载失败: ${raw.status} ${raw.text.slice(0, 500)}`)
  assert(raw.bytes.length > 0 && raw.bytes.length <= maxBytes + 8 * 1024, `retention raw 长度异常: ${raw.bytes.length} max=${maxBytes}`)
  assert(raw.text.includes('上限'), 'retention raw 缺少截断提示')
  const file = logPath(build.jobId)
  const fileStat = statSync(file)
  const liveStats = readerStatsForJob(build.jobId, live.requestId, 'follow', 1)
  const terminalStats = readerStatsForJob(build.jobId, terminalView.requestId, 'follow', 1)
  console.log(JSON.stringify({ case: 'retention', jobId: build.jobId, maxBytes, fileBytes: fileStat.size, rawBytes: raw.bytes.length, liveWireBytes: live.wireBytes, terminalWireBytes: terminalView.wireBytes, reader: { live: liveStats, terminal: terminalStats } }))
}

async function runQueryNegativeCase(cookie, runner) {
  const project = await createLoopbackProject(MANAGER_BASE_URL, BOOTSTRAP_KEY, 'log-view-query-negative')
  const build = await createFixtureJob(project, runner, ['--ticks', '1', '--line-bytes', '16', '--line-prefix', 'negative'])
  await waitFor(build.jobId, (value) => ['succeeded', 'failed', 'canceled'].includes(value?.status), 60_000, 'query negative fixture 终态')
  assert(row(build.jobId)?.status === 'succeeded', `query negative fixture 失败: ${JSON.stringify(row(build.jobId))}`)
  const badResume = await request('GET', `/api/jobs/${build.jobId}/log-view?follow=0`, {
    cookie,
    headers: { accept: 'text/event-stream', 'last-event-id': 'lnot-a-valid-cursor' },
  })
  assert(badResume.status === 400, `follow=0 携带 Last-Event-ID 应 400，实际 ${badResume.status}: ${badResume.text}`)
  assert(badResume.text.includes('INVALID_BODY') || badResume.text.includes('Last-Event-ID'), `400 响应缺明确 Last-Event-ID 语义: ${badResume.text}`)
  console.log(JSON.stringify({ case: 'follow0-last-event-id-rejected', jobId: build.jobId, status: badResume.status, body: badResume.text }))
}

async function runLegacyRegression(cookie, runner) {
  const project = await createLoopbackProject(MANAGER_BASE_URL, BOOTSTRAP_KEY, 'log-view-legacy')
  const build = await createFixtureJob(project, runner, ['--ticks', '3', '--sleep-ms', '20', '--line-bytes', '32', '--line-prefix', 'legacy-前缀'])
  await waitFor(build.jobId, (value) => ['succeeded', 'failed', 'canceled'].includes(value?.status), 60_000, 'legacy job terminal')
  assert(row(build.jobId)?.status === 'succeeded', `legacy fixture 失败: ${JSON.stringify(row(build.jobId))}`)

  const oldSse = await request('GET', `/api/jobs/${build.jobId}/logs`, { cookie, headers: { accept: 'text/event-stream' } })
  assert(oldSse.status === 200 && oldSse.text.includes('event: done'), `旧 SSE 回归失败: ${oldSse.status} ${oldSse.text.slice(0, 500)}`)
  const raw = await request('GET', `/api/jobs/${build.jobId}/logs?raw=1`, { cookie })
  assert(raw.status === 200 && raw.bytes.length > 0, `旧 raw 回归失败: ${raw.status} bytes=${raw.bytes.length}`)
  console.log(JSON.stringify({ case: 'legacy-sse-raw', jobId: build.jobId, sseBytes: oldSse.bytes.length, rawBytes: raw.bytes.length }))
}

async function main() {
  const cookie = await loginAdmin()
  const runner = runnerState()
  const reports = []
  const stages = new Set((process.env.LOG_VIEW_STAGES ?? 'all').split(',').map((item) => item.trim()).filter(Boolean))
  const enabled = (name) => stages.has('all') || stages.has(name)
  if (enabled('tail')) {
    for (const size of (process.env.LOG_VIEW_CASES ?? '1MiB,50MiB,512MiB').split(',').map((item) => item.trim()).filter(Boolean)) {
      reports.push(await runTailCase(cookie, runner, size))
    }
  }
  if (enabled('pagination')) await runPaginationCase(cookie, runner)
  if (enabled('generation')) await runGenerationResetCase(cookie, runner)
  if (enabled('long-line')) await runLongNoNewlineCase(cookie, runner)
  if (enabled('live')) await runLiveResumeCase(cookie, runner)
  if (enabled('retention') && process.env.LOG_RETENTION_MAX_BYTES) await runRetentionCase(cookie, runner)
  if (enabled('negative')) await runQueryNegativeCase(cookie, runner)
  if (enabled('legacy')) await runLegacyRegression(cookie, runner)
  console.log(JSON.stringify({ ok: true, reports, stages: [...stages] }))
}

main().catch((error) => {
  console.error(`\n❌ log-view 黑盒失败: ${error.stack ?? error}`)
  process.exitCode = 1
})
