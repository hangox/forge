import { closeSync, fstatSync, openSync, readFileSync, readSync } from 'node:fs';
import { basename, resolve } from 'node:path';
import { detectProjectFromCwd, resolveForgeHome } from './project-detect.ts';

export const API_VERSION = 1;
export const FETCH_TIMEOUT_MS = 3_000;
export const TERMINAL_HOLD_MS = 10_000;
export const HISTORY_LIMIT = 20;
export const LOG_TAIL_MAX_BYTES = 64 * 1024;
export const LOG_TAIL_MAX_LINES = 80;
const SAFE_JOB_ID_RE = /^[a-zA-Z0-9._-]{1,128}$/;

export const LIFECYCLE_KNOWN = new Set<string>([
  'observing',
  'completed',
  'failed',
  'stopped',
  'unknown',
]);

export interface ProgressStep {
  key: string;
  state: string;
  durationMs: number | null;
}

export interface ProgressSync {
  phase: string;
  bytesSent: number;
  bytesTotal: number;
  throughputBytesPerSecond: number | null;
  etaMs: number | null;
  elapsedMs: number;
}

export interface ProgressSyncFinal {
  bytesSent: number;
  bytesTotal: number;
  throughputBytesPerSecond: number | null;
  etaMs: number | null;
  elapsedMs: number;
}

export interface ProgressQueue {
  position: number | null;
  scope: string;
  etaSeconds: number | null;
}

export interface ProgressPull {
  index: number;
  mode: string;
  bytesReceived: number;
  bytesTotal: number | null;
  throughputBytesPerSecond: number | null;
  etaMs: number | null;
  elapsedMs: number;
}

export interface ProgressLogLine {
  line: string;
  atMs: number;
  source: 'client' | 'runner';
  stream: 'stdout' | 'stderr';
}

export interface ProgressTerminal {
  outcome: string;
  exitCode: number | null;
  finishedAtMs: number;
}

export interface ProgressJob {
  runId: string;
  jobId: string | null;
  pending: boolean;
  status: string | null;
  project: string | null;
  command: string | null;
  runner: string | null;
  startedAtMs: number | null;
  lastEventAtMs: number | null;
  lifecycle: string;
  stage: string | null;
  steps: ProgressStep[];
  sync: ProgressSync | null;
  syncFinal: ProgressSyncFinal | null;
  queue: ProgressQueue | null;
  pull: ProgressPull | null;
  lastLogs: ProgressLogLine[];
  terminal: ProgressTerminal | null;
  availability: string;
  reason: string | null;
  stale: boolean;
  unknownStatus: boolean;
  /** 仅返回给 app 内部使用（含 token），模型侧必须省略 */
  jobUrl?: string | null;
}

export interface ProgressProblem {
  title: string;
  detail: string | null;
  hint: string | null;
}

export interface HistoryJob {
  id: string;
  jobId: string | null;
  project: string | null;
  command: string | null;
  status: string | null;
  exitCode: number | null;
  startedAt: number | null;
  finishedAt: number | null;
  lastEventAt: number | null;
  pending: boolean;
  cwd: string | null;
  gitHead: string | null;
  dirty: boolean | null;
  /** 仅内部 App 通道携带完整 token URL；模型/trajectory 通道必须省略 */
  jobUrl?: string | null;
}

export interface JobDetailArtifact {
  name: string;
  path: string | null;
  sizeBytes: number | null;
  localPath: string | null;
}

export interface JobDetailSnapshot {
  ok: boolean;
  jobId: string;
  meta: Record<string, unknown> | null;
  artifacts: JobDetailArtifact[];
  logLines: string[];
  logBytes: number;
  truncated: boolean;
  error: string | null;
  /** 仅内部 App 通道携带完整 token URL；模型/trajectory 通道必须省略 */
  jobUrl?: string | null;
}

export interface ProgressSnapshot {
  kind: 'ready' | 'no_daemon' | 'problem';
  asOfMs: number | null;
  detectedProject: string | null;
  configPath: string | null;
  configError: string | null;
  primaryJobs: ProgressJob[];
  otherJobs: ProgressJob[];
  recentEnded: ProgressJob[];
  historyJobs: HistoryJob[];
  historyTotal: number;
  problem: ProgressProblem | null;
  /** 仅内部 App 通道携带完整 token URL；模型/trajectory 通道必须保持 null/省略 */
  uiUrl?: string | null;
}

function numOrNull(value: unknown): number | null {
  return typeof value === 'number' && Number.isFinite(value) ? value : null;
}

function strOrNull(value: unknown): string | null {
  return typeof value === 'string' && value !== '' ? value : null;
}

function oneLine(value: unknown): string | null {
  const text = value instanceof Error ? value.message : typeof value === 'string' ? value : null;
  if (text == null) return null;
  const flat = text.replace(/\s+/g, ' ').trim();
  return flat === '' ? null : flat.slice(0, 180);
}

function stepOf(raw: unknown): ProgressStep | null {
  if (raw == null || typeof raw !== 'object') return null;
  const row = raw as Record<string, unknown>;
  const key = strOrNull(row.key);
  const state = strOrNull(row.state);
  if (key == null || state == null) return null;
  return { key, state, durationMs: numOrNull(row.durationMs) };
}

function syncOf(raw: unknown): ProgressSync | null {
  if (raw == null || typeof raw !== 'object') return null;
  const row = raw as Record<string, unknown>;
  const phase = strOrNull(row.phase);
  const bytesSent = numOrNull(row.bytesSent);
  const bytesTotal = numOrNull(row.bytesTotal);
  const elapsedMs = numOrNull(row.elapsedMs);
  if (phase == null || bytesSent == null || bytesTotal == null || elapsedMs == null) return null;
  return {
    phase,
    bytesSent,
    bytesTotal,
    throughputBytesPerSecond: numOrNull(row.throughputBytesPerSecond),
    etaMs: numOrNull(row.etaMs),
    elapsedMs,
  };
}

function syncFinalOf(raw: unknown): ProgressSyncFinal | null {
  if (raw == null || typeof raw !== 'object') return null;
  const row = raw as Record<string, unknown>;
  const bytesSent = numOrNull(row.bytesSent);
  const bytesTotal = numOrNull(row.bytesTotal);
  const elapsedMs = numOrNull(row.elapsedMs);
  if (bytesSent == null || bytesTotal == null || elapsedMs == null) return null;
  return {
    bytesSent,
    bytesTotal,
    throughputBytesPerSecond: numOrNull(row.throughputBytesPerSecond),
    etaMs: numOrNull(row.etaMs),
    elapsedMs,
  };
}

function queueOf(raw: unknown): ProgressQueue | null {
  if (raw == null || typeof raw !== 'object') return null;
  const row = raw as Record<string, unknown>;
  const scope = strOrNull(row.scope);
  if (scope == null) return null;
  return {
    position: numOrNull(row.position),
    scope,
    etaSeconds: numOrNull(row.etaSeconds),
  };
}

function pullOf(raw: unknown): ProgressPull | null {
  if (raw == null || typeof raw !== 'object') return null;
  const row = raw as Record<string, unknown>;
  const index = numOrNull(row.index);
  const mode = strOrNull(row.mode);
  const bytesReceived = numOrNull(row.bytesReceived);
  const elapsedMs = numOrNull(row.elapsedMs);
  if (index == null || mode == null || bytesReceived == null || elapsedMs == null) return null;
  return {
    index,
    mode,
    bytesReceived,
    bytesTotal: numOrNull(row.bytesTotal),
    throughputBytesPerSecond: numOrNull(row.throughputBytesPerSecond),
    etaMs: numOrNull(row.etaMs),
    elapsedMs,
  };
}

function logLine(value: string): string {
  return value.replace(/\s+/g, ' ').trim();
}

function extractLogs(rawLastLogs: unknown, rawLastLog: unknown): ProgressLogLine[] {
  if (Array.isArray(rawLastLogs)) {
    const out: ProgressLogLine[] = [];
    for (const item of rawLastLogs.slice(-3)) {
      if (item == null || typeof item !== 'object') continue;
      const row = item as Record<string, unknown>;
      const atMs = numOrNull(row.atMs);
      if (
        typeof row.line === 'string' &&
        atMs != null &&
        (row.source === 'client' || row.source === 'runner') &&
        (row.stream === 'stdout' || row.stream === 'stderr')
      ) {
        out.push({ line: logLine(row.line), atMs, source: row.source, stream: row.stream });
      }
    }
    return out;
  }

  if (rawLastLog != null && typeof rawLastLog === 'object') {
    const row = rawLastLog as Record<string, unknown>;
    const line = strOrNull(row.line);
    const atMs = numOrNull(row.atMs);
    if (
      line != null &&
      atMs != null &&
      (row.source === 'client' || row.source === 'runner') &&
      (row.stream === 'stdout' || row.stream === 'stderr')
    ) {
      return [{ line: logLine(line), atMs, source: row.source, stream: row.stream }];
    }
  }
  return [];
}

function terminalOf(raw: unknown): ProgressTerminal | null {
  if (raw == null || typeof raw !== 'object') return null;
  const row = raw as Record<string, unknown>;
  const outcome = strOrNull(row.outcome);
  const finishedAtMs = numOrNull(row.finishedAtMs);
  if (outcome == null || finishedAtMs == null) return null;
  return { outcome, exitCode: numOrNull(row.exitCode), finishedAtMs };
}

function jobOf(raw: unknown): ProgressJob | null {
  if (raw == null || typeof raw !== 'object') return null;
  const row = raw as Record<string, unknown>;
  const runId = strOrNull(row.runId);
  const lifecycle = strOrNull(row.lifecycle);
  const availability = strOrNull(row.availability);
  if (runId == null || lifecycle == null || availability == null) return null;

  const steps: ProgressStep[] = [];
  if (Array.isArray(row.steps)) {
    for (const item of row.steps) {
      const s = stepOf(item);
      if (s != null) steps.push(s);
    }
  }

  const command = Array.isArray(row.command)
    ? row.command.filter((part): part is string => typeof part === 'string').join(' ')
    : strOrNull(row.command);

  return {
    runId,
    jobId: strOrNull(row.jobId),
    pending: row.pending === true,
    status: strOrNull(row.status),
    project: strOrNull(row.project),
    command: command === '' ? null : command,
    runner: strOrNull(row.runner),
    startedAtMs: numOrNull(row.startedAtMs),
    lastEventAtMs: numOrNull(row.lastEventAtMs),
    lifecycle,
    stage: strOrNull(row.stage),
    steps,
    sync: syncOf(row.sync),
    syncFinal: syncFinalOf(row.syncFinal),
    queue: queueOf(row.queue),
    pull: pullOf(row.pull),
    lastLogs: extractLogs(row.lastLogs, row.lastLog),
    terminal: terminalOf(row.terminal),
    availability,
    reason: strOrNull(row.reason),
    stale: row.stale === true,
    unknownStatus: row.unknownStatus === true,
  };
}

function readJsonFileOrNull(filePath: string): Record<string, unknown> | null {
  try {
    const parsed: unknown = JSON.parse(readFileSync(filePath, 'utf8'));
    return parsed != null && typeof parsed === 'object' && !Array.isArray(parsed)
      ? (parsed as Record<string, unknown>)
      : null;
  } catch {
    return null;
  }
}

export function terminalEndMs(job: ProgressJob): number | null {
  return job.terminal?.finishedAtMs ?? job.lastEventAtMs;
}

export function isWithinTerminalWindow(job: ProgressJob, asOfMs: number | null): boolean {
  if (job.lifecycle !== 'completed' && job.lifecycle !== 'failed') return false;
  if (asOfMs == null) return false;
  const end = terminalEndMs(job);
  if (end == null) return false;
  return TERMINAL_HOLD_MS - (asOfMs - end) > 0;
}

function sortActiveGroup(jobs: ProgressJob[]): ProgressJob[] {
  const rank = (j: ProgressJob): number => {
    if (j.lifecycle === 'observing') return 0;
    if (j.lifecycle === 'completed' || j.lifecycle === 'failed') return 1;
    return 2;
  };
  return [...jobs].sort((a, b) => {
    const r = rank(a) - rank(b);
    if (r !== 0) return r;
    const ta = (a.lifecycle === 'completed' || a.lifecycle === 'failed' ? terminalEndMs(a) : a.startedAtMs) ?? 0;
    const tb = (b.lifecycle === 'completed' || b.lifecycle === 'failed' ? terminalEndMs(b) : b.startedAtMs) ?? 0;
    return tb - ta;
  });
}

/**
 * U1a 工程优先分组：
 * - `unknown + missing` 残留与 `stopped` 不作为活跃卡展示；
 * - 当前工程的活跃 / 10 秒终态 / 真故障进入 `primaryJobs`；其余进入 `otherJobs`；
 * - 超过 10 秒但仍在 API 30 秒保留窗里的当前工程终态记入 `recentEnded`（供用户刚切回窗口时回看结果）。
 */
export function groupJobsByProject(
  jobs: ProgressJob[],
  detectedProject: string | null,
  asOfMs: number | null,
): { primaryJobs: ProgressJob[]; otherJobs: ProgressJob[]; recentEnded: ProgressJob[] } {
  const primaryActive: ProgressJob[] = [];
  const otherActive: ProgressJob[] = [];
  const recentEnded: ProgressJob[] = [];

  for (const job of jobs) {
    if (job.lifecycle === 'stopped') continue;
    if (job.lifecycle === 'unknown' && job.availability === 'missing') continue;

    const isEnded = job.lifecycle === 'completed' || job.lifecycle === 'failed';
    const isMatchedProject = detectedProject != null && job.project === detectedProject;

    if (isEnded && !isWithinTerminalWindow(job, asOfMs)) {
      if (detectedProject == null || isMatchedProject) {
        recentEnded.push(job);
      }
      continue;
    }

    if (detectedProject == null || isMatchedProject) {
      primaryActive.push(job);
    } else {
      otherActive.push(job);
    }
  }

  recentEnded.sort((a, b) => (terminalEndMs(b) ?? 0) - (terminalEndMs(a) ?? 0));

  return {
    primaryJobs: sortActiveGroup(primaryActive),
    otherJobs: sortActiveGroup(otherActive),
    recentEnded: recentEnded.slice(0, 3),
  };
}

export interface FetchProgressOptions {
  cwd?: string;
  includeUrls?: boolean;
  env?: Record<string, string | undefined>;
  fetchImpl?: typeof fetch;
  timeoutMs?: number;
}

function buildJobWebUrl(port: number, token: string, uiUrl: string, project: string | null, jobId: string): string {
  if (project != null && project !== '') {
    return `http://127.0.0.1:${port}/${encodeURIComponent(project)}/${encodeURIComponent(jobId)}?t=${token}`;
  }
  return `${uiUrl}&job=${encodeURIComponent(jobId)}`;
}

function historyJobOf(raw: unknown): HistoryJob | null {
  if (raw == null || typeof raw !== 'object') return null;
  const row = raw as Record<string, unknown>;
  const id = strOrNull(row.id) ?? strOrNull(row.jobId);
  if (id == null) return null;
  const command = Array.isArray(row.command)
    ? row.command.filter((part): part is string => typeof part === 'string').join(' ')
    : strOrNull(row.command);
  const startedAt = numOrNull(row.startedAt) ?? numOrNull(row.startedAtMs);
  const finishedAt = numOrNull(row.finishedAt) ?? numOrNull(row.finishedAtMs);
  const lastEventAt = numOrNull(row.lastEventAt) ?? numOrNull(row.lastEventAtMs);
  return {
    id,
    jobId: strOrNull(row.jobId),
    project: strOrNull(row.project),
    command: command === '' ? null : command,
    status: strOrNull(row.status),
    exitCode: numOrNull(row.exitCode),
    startedAt,
    finishedAt,
    lastEventAt,
    pending: row.pending === true,
    cwd: strOrNull(row.cwd),
    gitHead: strOrNull(row.gitHead),
    dirty: typeof row.dirty === 'boolean' ? row.dirty : null,
  };
}

function sortAndLimitHistory(
  jobs: HistoryJob[],
  detectedProject: string | null,
  limit = HISTORY_LIMIT,
): { historyJobs: HistoryJob[]; historyTotal: number } {
  const sorted = [...jobs].sort((a, b) => {
    const aMatch = detectedProject != null && a.project === detectedProject ? 0 : 1;
    const bMatch = detectedProject != null && b.project === detectedProject ? 0 : 1;
    if (aMatch !== bMatch) return aMatch - bMatch;
    const ta = a.startedAt ?? a.lastEventAt ?? 0;
    const tb = b.startedAt ?? b.lastEventAt ?? 0;
    return tb - ta;
  });
  return {
    historyJobs: sorted.slice(0, limit),
    historyTotal: sorted.length,
  };
}

function readDaemonAccess(
  env: Record<string, string | undefined>,
): { kind: 'ok'; home: string; port: number; token: string; uiUrl: string } | { kind: 'no_daemon' } | { kind: 'problem'; problem: ProgressProblem } {
  const home = resolveForgeHome(env);
  if (home == null) {
    return {
      kind: 'no_daemon',
    };
  }
  const uiJson = readJsonFileOrNull(resolve(home, 'ui.json'));
  const port = uiJson != null ? numOrNull(uiJson.port) : null;
  if (port == null || port <= 0) {
    return { kind: 'no_daemon' };
  }
  let token = '';
  try {
    token = readFileSync(resolve(home, 'ui.token'), 'utf8').trim();
  } catch {
    token = '';
  }
  if (token === '') {
    return {
      kind: 'problem',
      problem: {
        title: '读不到 forge UI 的 token',
        detail: `${home}/ui.token 不存在或无法读取`,
        hint: '运行一次 forge ui --no-open 或 forge daemon start 会自动生成它',
      },
    };
  }
  return {
    kind: 'ok',
    home,
    port,
    token,
    uiUrl: `http://127.0.0.1:${port}/?t=${token}`,
  };
}

export async function fetchProgressSnapshot(options: FetchProgressOptions = {}): Promise<ProgressSnapshot> {
  const detected = detectProjectFromCwd(options.cwd);
  const env = options.env ?? process.env;
  const home = resolveForgeHome(env);
  const includeUrls = options.includeUrls === true;

  const baseResult = (
    kind: ProgressSnapshot['kind'],
    problem: ProgressProblem | null,
    extra: Partial<ProgressSnapshot> = {},
  ): ProgressSnapshot => ({
    kind,
    asOfMs: null,
    detectedProject: detected.project,
    configPath: detected.configPath,
    configError: detected.error,
    primaryJobs: [],
    otherJobs: [],
    recentEnded: [],
    historyJobs: [],
    historyTotal: 0,
    problem,
    ...extra,
  });

  if (home == null) {
    return baseResult('no_daemon', {
      title: '无法定位本机 FORGE_HOME',
      detail: '未设置 FORGE_HOME 且无法读取 HOME / USERPROFILE',
      hint: '检查环境变量设置后重试',
    });
  }

  const access = readDaemonAccess(env);
  if (access.kind === 'no_daemon') {
    return baseResult('no_daemon', null);
  }
  if (access.kind === 'problem') {
    return baseResult('problem', access.problem);
  }
  const { port, token, uiUrl } = access;
  const url = `http://127.0.0.1:${port}/api/progress`;
  const fetchFn = options.fetchImpl ?? fetch;
  const timeoutMs = options.timeoutMs ?? FETCH_TIMEOUT_MS;

  let status = 0;
  let text = '';
  try {
    const res = await fetchFn(url, {
      headers: { Cookie: `forge_ui_token=${token}` },
      signal: AbortSignal.timeout(timeoutMs),
    });
    status = res.status;
    text = await res.text();
  } catch (err) {
    return baseResult('problem', {
      title: '连不上 forge daemon',
      detail: oneLine(err),
      hint: '运行 forge ui --no-open（或 forge daemon start）后会自动重试',
    });
  }

  if (status === 404) {
    return baseResult('problem', {
      title: '本机 forge 不认识 /api/progress',
      detail: `HTTP 404${oneLine(text) ? ` · ${oneLine(text)}` : ''}`,
      hint: '运行 forge update 升级客户端',
    });
  }
  if (status === 401 || status === 403) {
    return baseResult('problem', {
      title: `forge UI 鉴权失败（HTTP ${status}）`,
      detail: 'Cookie forge_ui_token 未通过验证',
      hint: '检查 ~/.forge/ui.token 与当前运行中的 forge daemon 是否匹配，可重启 daemon 重试',
    });
  }
  if (status < 200 || status >= 300) {
    return baseResult('problem', {
      title: `forge UI 返回 HTTP ${status}`,
      detail: oneLine(text),
      hint: 'daemon 响应异常，稍后会自动重试',
    });
  }

  let parsed: unknown;
  try {
    parsed = JSON.parse(text);
  } catch {
    return baseResult('problem', {
      title: 'forge UI 的响应读不懂',
      detail: `返回的不是合法 JSON：${oneLine(text) ?? '(空)'}`,
      hint: '多半是插件与客户端版本不匹配，运行 forge update 升级',
    });
  }

  if (parsed == null || typeof parsed !== 'object' || Array.isArray(parsed)) {
    return baseResult('problem', {
      title: 'forge UI 的响应形状不对',
      detail: '顶层不是 JSON 对象',
      hint: '运行 forge update 升级客户端',
    });
  }

  const body = parsed as Record<string, unknown>;
  if (body.apiVersion !== API_VERSION) {
    return baseResult('problem', {
      title: `forge UI 的契约版本是 ${String(body.apiVersion ?? '(缺失)')}，当前插件仅支持 ${API_VERSION}`,
      detail: null,
      hint: '运行 forge update 升级客户端 / 插件',
    });
  }
  if (!Array.isArray(body.jobs)) {
    return baseResult('problem', {
      title: 'forge UI 的响应缺少 jobs 数组',
      detail: null,
      hint: '运行 forge update 升级客户端',
    });
  }

  const asOfMs = numOrNull(body.asOfMs);
  const allJobs: ProgressJob[] = [];

  for (const raw of body.jobs) {
    const job = jobOf(raw);
    if (job == null) {
      return baseResult('problem', {
        title: 'forge UI 的响应读不懂',
        detail: '有一条 jobs 记录缺少 runId/lifecycle/availability',
        hint: '运行 forge update 升级客户端',
      });
    }
    if (!LIFECYCLE_KNOWN.has(job.lifecycle)) {
      return baseResult('problem', {
        title: 'forge UI 报了未识别的 lifecycle',
        detail: `lifecycle=「${job.lifecycle}」`,
        hint: '多半是客户端与插件版本不一致，运行 forge update 对齐版本',
      });
    }
    if (includeUrls) {
      job.jobUrl = job.jobId != null ? `${uiUrl}&job=${job.jobId}` : null;
    }
    allJobs.push(job);
  }

  const grouped = groupJobsByProject(allJobs, detected.project, asOfMs);

  let historyJobs: HistoryJob[] = [];
  let historyTotal = 0;
  try {
    const jobsRes = await fetchFn(`http://127.0.0.1:${port}/api/jobs`, {
      headers: { Cookie: `forge_ui_token=${token}` },
      signal: AbortSignal.timeout(timeoutMs),
    });
    if (jobsRes.ok) {
      const jobsRaw: unknown = JSON.parse(await jobsRes.text());
      if (jobsRaw != null && typeof jobsRaw === 'object' && Array.isArray((jobsRaw as Record<string, unknown>).jobs)) {
        const parsedHistory: HistoryJob[] = [];
        for (const item of (jobsRaw as Record<string, unknown>).jobs as unknown[]) {
          const hj = historyJobOf(item);
          if (hj == null) continue;
          if (includeUrls) {
            hj.jobUrl = buildJobWebUrl(port, token, uiUrl, hj.project, hj.id);
          }
          parsedHistory.push(hj);
        }
        const limited = sortAndLimitHistory(parsedHistory, detected.project);
        historyJobs = limited.historyJobs;
        historyTotal = limited.historyTotal;
      }
    }
  } catch {
    // /api/jobs 降级为空历史，不影响主进度轮询
  }

  return {
    kind: 'ready',
    asOfMs,
    detectedProject: detected.project,
    configPath: detected.configPath,
    configError: detected.error,
    ...grouped,
    historyJobs,
    historyTotal,
    problem: null,
    ...(includeUrls ? { uiUrl } : {}),
  };
}

function readLogTail(
  filePath: string,
  maxBytes = LOG_TAIL_MAX_BYTES,
  maxLines = LOG_TAIL_MAX_LINES,
): { lines: string[]; totalBytes: number; truncated: boolean } | null {
  let fd: number | null = null;
  try {
    fd = openSync(filePath, 'r');
    const stat = fstatSync(fd);
    const totalBytes = stat.size;
    if (totalBytes <= 0) {
      return { lines: [], totalBytes: 0, truncated: false };
    }
    const readBytes = Math.min(totalBytes, maxBytes);
    const startOffset = Math.max(0, totalBytes - readBytes);
    const buf = Buffer.allocUnsafe(readBytes);
    const bytesRead = readSync(fd, buf, 0, readBytes, startOffset);
    let text = buf.subarray(0, bytesRead).toString('utf8');
    if (startOffset > 0) {
      const nlIdx = text.indexOf('\n');
      text = nlIdx >= 0 ? text.slice(nlIdx + 1) : '';
    }
    const allLines = text.split(/\r?\n/);
    while (allLines.length > 0 && allLines[allLines.length - 1] === '') {
      allLines.pop();
    }
    const truncated = startOffset > 0 || allLines.length > maxLines;
    const lines = allLines.length > maxLines ? allLines.slice(-maxLines) : allLines;
    return { lines, totalBytes, truncated };
  } catch {
    return null;
  } finally {
    if (fd != null) {
      try {
        closeSync(fd);
      } catch {
        // 忽略关闭错误
      }
    }
  }
}

function artifactOf(raw: unknown): JobDetailArtifact | null {
  if (raw == null || typeof raw !== 'object') return null;
  const row = raw as Record<string, unknown>;
  const localPath = strOrNull(row.localPath) ?? strOrNull(row.local_path);
  const path = strOrNull(row.path) ?? strOrNull(row.remotePath) ?? strOrNull(row.remote_path);
  const explicitName = strOrNull(row.name) ?? strOrNull(row.fileName) ?? strOrNull(row.file_name);
  const derivedName = explicitName ?? (localPath ? basename(localPath) : path ? basename(path) : null);
  if (derivedName == null) return null;
  return {
    name: derivedName,
    path,
    sizeBytes: numOrNull(row.sizeBytes) ?? numOrNull(row.size_bytes) ?? numOrNull(row.bytes) ?? numOrNull(row.size),
    localPath,
  };
}

export async function fetchJobDetailAndLogs(
  jobId: string,
  options: FetchProgressOptions = {},
): Promise<JobDetailSnapshot> {
  const emptyError = (error: string): JobDetailSnapshot => ({
    ok: false,
    jobId,
    meta: null,
    artifacts: [],
    logLines: [],
    logBytes: 0,
    truncated: false,
    error,
  });

  if (!SAFE_JOB_ID_RE.test(jobId) || jobId === '.' || jobId === '..') {
    return emptyError('非法 jobId');
  }

  const env = options.env ?? process.env;
  const access = readDaemonAccess(env);
  if (access.kind === 'no_daemon') {
    return emptyError('本机 forge daemon 未运行');
  }
  if (access.kind === 'problem') {
    return emptyError(access.problem.title);
  }

  const { home, port, token, uiUrl } = access;
  const fetchFn = options.fetchImpl ?? fetch;
  const timeoutMs = options.timeoutMs ?? FETCH_TIMEOUT_MS;
  const includeUrls = options.includeUrls === true;

  let detailBody: Record<string, unknown> | null = null;
  try {
    const res = await fetchFn(`http://127.0.0.1:${port}/api/jobs/${encodeURIComponent(jobId)}`, {
      headers: { Cookie: `forge_ui_token=${token}` },
      signal: AbortSignal.timeout(timeoutMs),
    });
    if (!res.ok) {
      return emptyError(`读取构建详情失败（HTTP ${res.status}）`);
    }
    const parsed: unknown = JSON.parse(await res.text());
    if (parsed != null && typeof parsed === 'object' && !Array.isArray(parsed)) {
      detailBody = parsed as Record<string, unknown>;
    }
  } catch (err) {
    return emptyError(oneLine(err) ?? '连接 forge daemon 失败');
  }

  if (detailBody == null) {
    return emptyError('构建详情响应格式不正确');
  }

  const meta =
    detailBody.meta != null && typeof detailBody.meta === 'object' && !Array.isArray(detailBody.meta)
      ? (detailBody.meta as Record<string, unknown>)
      : null;

  const artifacts: JobDetailArtifact[] = [];
  if (Array.isArray(detailBody.artifacts)) {
    for (const item of detailBody.artifacts) {
      const a = artifactOf(item);
      if (a != null) artifacts.push(a);
    }
  }

  const logCandidates = [
    resolve(home, 'history', jobId, 'build.log'),
    resolve(home, 'history', 'pending', jobId, 'build.log'),
  ];
  let tailResult: { lines: string[]; totalBytes: number; truncated: boolean } | null = null;
  for (const p of logCandidates) {
    tailResult = readLogTail(p);
    if (tailResult != null) break;
  }

  const remoteBytes = numOrNull(detailBody.buildLogBytes) ?? 0;
  const logLines = tailResult?.lines ?? [];
  const logBytes = tailResult != null ? tailResult.totalBytes : remoteBytes;
  const truncated = tailResult?.truncated ?? false;
  const project = meta != null ? strOrNull(meta.project) : null;

  return {
    ok: true,
    jobId,
    meta,
    artifacts,
    logLines,
    logBytes,
    truncated,
    error: null,
    ...(includeUrls ? { jobUrl: buildJobWebUrl(port, token, uiUrl, project, jobId) } : {}),
  };
}

/**
 * 构造供模型可读（严禁包含任何 token/url 敏感信息）的简明状态文本。
 */
export function formatModelSummary(snap: ProgressSnapshot): string {
  const projLabel = snap.detectedProject != null ? `（当前工程：${snap.detectedProject}）` : '（未识别 .forge/config.toml，展示本机全部构建）';

  if (snap.kind === 'no_daemon') {
    if (snap.problem != null) {
      return `Forge 进度面板已打开${projLabel}，但当前提示：${snap.problem.title}。`;
    }
    return `Forge 进度面板已打开${projLabel}。本机暂未检测到运行中的 forge daemon（缺少 ui.json），发起 forge run 或运行 forge ui --no-open 后会自动刷新。`;
  }

  if (snap.kind === 'problem' && snap.problem != null) {
    return `Forge 进度面板已打开${projLabel}，当前读取状态异常：${snap.problem.title}${snap.problem.hint ? `（建议：${snap.problem.hint}）` : ''}。`;
  }

  const totalPrimary = snap.primaryJobs.length;
  const totalOther = snap.otherJobs.length;
  const totalRecent = snap.recentEnded.length;
  if (totalPrimary === 0 && totalOther === 0 && totalRecent === 0) {
    return `Forge 进度面板已就绪${projLabel}，当前暂无活跃构建；后续发起 forge run 时右侧面板会每 1 秒自动刷新。`;
  }

  const parts: string[] = [];
  if (totalPrimary > 0) parts.push(`当前工程记录 ${totalPrimary} 条`);
  if (totalOther > 0) parts.push(`本机其它工程 ${totalOther} 条`);
  if (totalRecent > 0) parts.push(`刚结束保留 ${totalRecent} 条`);
  return `Forge 进度面板已打开${projLabel}：${parts.join('，')}。`;
}
