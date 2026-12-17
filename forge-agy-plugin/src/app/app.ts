import {
  App,
  applyDocumentTheme,
  applyHostFonts,
  applyHostStyleVariables,
  type McpUiHostContext,
} from '@modelcontextprotocol/ext-apps';
import type {
  HistoryJob,
  JobDetailSnapshot,
  ProgressJob,
  ProgressPull,
  ProgressSnapshot,
  ProgressStep,
  ProgressSync,
} from '../progress-client.ts';

interface ToolSnapshot extends ProgressSnapshot {
  activeCwd?: string | null;
}

const STAGE_ORDER = ['submit', 'sync', 'queue', 'build', 'artifact'] as const;
const STAGE_LABEL: Record<string, string> = {
  submit: '提交',
  sync: '同步',
  queue: '排队',
  build: '构建',
  artifact: '产物',
};
const KNOWN_SYNC_PHASES = new Set(['preparing', 'transferring', 'applying']);
const QUEUE_SCOPE_LABEL: Record<string, string> = {
  workspace: '工作区队列',
  runner: 'runner 队列',
};
const TERMINAL_HOLD_MS = 10_000;

const app = new App({ name: 'Forge Build', version: '0.1.0' }, {});

let currentSnapshot: ToolSnapshot | null = null;
let lastFingerprint = '';
let activeCwd: string | undefined;
let loadingMessage: string | null = '正在连接 Forge 构建面板…';
let pollTimer: number | null = null;
let inFlight = false;
let userToggledOther: boolean | null = null;
let userToggledRecent: boolean | null = null;
let expandedJobId: string | null = null;
const detailCache = new Map<string, JobDetailSnapshot>();
const detailLoadingIds = new Set<string>();

function el<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  className?: string,
  text?: string,
): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text != null) node.textContent = text;
  return node;
}

function fmtDuration(ms: number | null | undefined): string {
  if (ms == null || !Number.isFinite(ms) || ms < 0) return '—';
  const s = Math.max(0, Math.round(ms / 1000));
  if (s < 60) return `${s} 秒`;
  const m = Math.floor(s / 60);
  const r = s % 60;
  if (m < 60) return r ? `${m} 分 ${r} 秒` : `${m} 分`;
  const h = Math.floor(m / 60);
  return `${h} 小时 ${m - h * 60} 分`;
}

function fmtBytes(n: number | null | undefined): string {
  if (n == null || !Number.isFinite(n)) return '—';
  const units = ['B', 'KB', 'MB', 'GB', 'TB'];
  let v = Math.max(0, n);
  let u = 0;
  while (v >= 1024 && u < units.length - 1) {
    v /= 1024;
    u++;
  }
  if (u < units.length - 1 && Math.round(v) >= 1024) {
    v /= 1024;
    u++;
  }
  return `${v.toFixed(v >= 100 || u === 0 ? 0 : 1)}${units[u]}`;
}

function fmtSpeed(bytesPerSecond: number | null | undefined): string {
  if (bytesPerSecond == null || !Number.isFinite(bytesPerSecond) || bytesPerSecond <= 0) return '—';
  if (bytesPerSecond >= 1024 * 1024) return `${(bytesPerSecond / (1024 * 1024)).toFixed(2)} MiB/s`;
  if (bytesPerSecond >= 1024) return `${(bytesPerSecond / 1024).toFixed(1)} KiB/s`;
  return `${Math.round(bytesPerSecond)} B/s`;
}

function fmtRelativeTime(ms: number | null | undefined, asOfMs: number | null | undefined): string {
  if (ms == null || !Number.isFinite(ms)) return '—';
  const base = asOfMs != null && Number.isFinite(asOfMs) ? asOfMs : Date.now();
  const diffSec = Math.max(0, Math.round((base - ms) / 1000));
  if (diffSec < 10) return '刚刚';
  if (diffSec < 60) return `${diffSec} 秒前`;
  const m = Math.floor(diffSec / 60);
  if (m < 60) return `${m} 分前`;
  const h = Math.floor(m / 60);
  if (h < 24) return `${h} 小时前`;
  const d = Math.floor(h / 24);
  return `${d} 天前`;
}

function historyStatusBadge(job: HistoryJob): { text: string; tone: 'info' | 'ok' | 'warn' | 'err' | 'muted' } {
  if (job.pending) return { text: '进行中', tone: 'info' };
  switch (job.status) {
    case 'succeeded':
      return { text: '成功', tone: 'ok' };
    case 'failed':
      return { text: '失败', tone: 'err' };
    case 'canceled':
    case 'cancelled':
      return { text: '已取消', tone: 'warn' };
    case 'expired':
      return { text: '已过期', tone: 'warn' };
    case 'running':
    case 'building':
    case 'syncing':
    case 'queued':
      return { text: '进行中', tone: 'info' };
    default:
      return { text: job.status ?? '未知', tone: 'muted' };
  }
}

function durationOf(job: ProgressJob, key: string): number | null {
  for (const s of job.steps) {
    if (s.key === key) return s.durationMs;
  }
  return null;
}

function stepGlyph(state: string): string {
  if (state === 'done') return '✓';
  if (state === 'failed') return '✗';
  if (state === 'canceled') return '⊘';
  if (state === 'current' || state === 'stale') return '●';
  return '○';
}

function terminalVerdict(job: ProgressJob): { text: string; tone: 'ok' | 'err' | 'warn' } {
  if (job.lifecycle === 'failed') return { text: '构建失败', tone: 'err' };
  switch (job.status) {
    case 'succeeded':
      return { text: '构建成功', tone: 'ok' };
    case 'failed':
      return { text: '构建失败', tone: 'err' };
    case 'canceled':
    case 'cancelled':
      return { text: '构建已取消', tone: 'warn' };
    case 'expired':
      return { text: '构建已过期', tone: 'warn' };
    default:
      return { text: `已结束（${job.status ?? '未知'}）`, tone: 'warn' };
  }
}

function statusBadge(job: ProgressJob): { text: string; tone: 'info' | 'ok' | 'warn' | 'err' | 'muted' } {
  if (job.lifecycle === 'completed' || job.lifecycle === 'failed') {
    const v = terminalVerdict(job);
    return { text: v.text, tone: v.tone };
  }
  if (job.lifecycle === 'unknown' || (job.availability !== 'ok' && job.availability !== 'legacy')) {
    return { text: `快照异常 (${job.availability})`, tone: 'warn' };
  }
  if (job.stale) return { text: '等待响应', tone: 'warn' };
  if (job.pending) return { text: '提交中', tone: 'info' };
  if (job.unknownStatus && job.status) return { text: job.status, tone: 'warn' };
  const label = job.stage ? (STAGE_LABEL[job.stage] ?? job.stage) : '进行中';
  return { text: `${label}中`, tone: 'info' };
}

function syncText(sync: ProgressSync | null): { text: string; pct: number | null } {
  if (sync == null) {
    return { text: '暂无同步采样（尚未落盘或同步已结束）', pct: null };
  }
  if (sync.phase === 'preparing') {
    return { text: '正在准备同步 · 扫描与打包变更文件', pct: null };
  }
  if (sync.phase === 'applying') {
    const amount = sync.bytesTotal > 0 ? `已同步 ${fmtBytes(sync.bytesSent)} / ${fmtBytes(sync.bytesTotal)} · 剩余 0B` : `已同步 ${fmtBytes(sync.bytesSent)}`;
    return { text: `等待 runner 落盘 · ${amount}`, pct: sync.bytesTotal > 0 ? 100 : null };
  }
  const unknownNote = KNOWN_SYNC_PHASES.has(sync.phase) ? '' : `[阶段 ${sync.phase}] `;
  if (sync.bytesTotal > 0) {
    const pct = Math.min(100, Math.floor((sync.bytesSent * 100) / sync.bytesTotal));
    const parts = [
      `${unknownNote}已同步 ${fmtBytes(sync.bytesSent)} / ${fmtBytes(sync.bytesTotal)}`,
      `剩余 ${fmtBytes(Math.max(0, sync.bytesTotal - sync.bytesSent))}`,
      `${pct}%`,
    ];
    if (sync.throughputBytesPerSecond != null && sync.throughputBytesPerSecond > 0) {
      parts.push(fmtSpeed(sync.throughputBytesPerSecond));
    }
    if (sync.etaMs != null) parts.push(`ETA ${fmtDuration(sync.etaMs)}`);
    return { text: parts.join(' · '), pct };
  }
  const parts = [`${unknownNote}已同步 ${fmtBytes(sync.bytesSent)}`, '总量未知'];
  if (sync.throughputBytesPerSecond != null && sync.throughputBytesPerSecond > 0) {
    parts.push(fmtSpeed(sync.throughputBytesPerSecond));
  }
  return { text: parts.join(' · '), pct: null };
}

function pullText(pull: ProgressPull | null): { text: string; pct: number | null } {
  if (pull == null) return { text: '产物阶段无百分比采样', pct: null };
  if (pull.mode !== 'full' || pull.bytesTotal == null) {
    const modeLabel = pull.mode === 'delta' ? '差量传输' : `模式 ${pull.mode}`;
    return {
      text: `已接收 ${fmtBytes(pull.bytesReceived)} · ${modeLabel}（与产物总大小无可比关系，无百分比）`,
      pct: null,
    };
  }
  const pct = pull.bytesTotal > 0 ? Math.min(100, Math.floor((pull.bytesReceived * 100) / pull.bytesTotal)) : null;
  const parts = [`已拉取 ${fmtBytes(pull.bytesReceived)} / ${fmtBytes(pull.bytesTotal)}`];
  if (pct != null) parts.push(`${pct}%`);
  if (pull.throughputBytesPerSecond != null && pull.throughputBytesPerSecond > 0) {
    parts.push(fmtSpeed(pull.throughputBytesPerSecond));
  }
  if (pull.etaMs != null) parts.push(`ETA ${fmtDuration(pull.etaMs)}`);
  return { text: parts.join(' · '), pct };
}

function canOpenLinks(): boolean {
  const caps = app.getHostCapabilities() as Record<string, unknown> | undefined;
  return Boolean(caps && caps.openLinks);
}

async function openExternalUrl(url: string): Promise<void> {
  try {
    await app.openLink({ url });
  } catch {
    // 部分宿主页禁用外链时静默忽略
  }
}

function buildStepsRow(job: ProgressJob): HTMLElement {
  const row = el('div', 'fg-steps');
  const byKey = new Map<string, ProgressStep>();
  for (const s of job.steps) byKey.set(s.key, s);

  for (const key of STAGE_ORDER) {
    const step = byKey.get(key);
    const state = step?.state ?? 'pending';
    const card = el('div', `fg-step ${state}`);
    const head = el('div', 'fg-step-head', `${stepGlyph(state)} ${STAGE_LABEL[key] ?? key}`);
    card.appendChild(head);

    let subText = fmtDuration(step?.durationMs);
    if (key === 'sync' && state === 'done' && job.syncFinal?.throughputBytesPerSecond && job.syncFinal.throughputBytesPerSecond > 0) {
      subText = fmtSpeed(job.syncFinal.throughputBytesPerSecond);
    }
    card.appendChild(el('div', 'fg-step-time', subText));
    row.appendChild(card);
  }
  return row;
}

function buildDetailStrip(job: ProgressJob): HTMLElement | null {
  if (job.lifecycle !== 'observing') return null;

  const strip = el('div', 'fg-detail-strip');
  if (job.stage === 'sync') {
    const info = syncText(job.sync);
    strip.appendChild(el('div', '', info.text));
    if (info.pct != null) {
      const track = el('div', 'fg-progress-track');
      const fill = el('div', 'fg-progress-fill');
      fill.style.width = `${info.pct}%`;
      track.appendChild(fill);
      strip.appendChild(track);
    }
    return strip;
  }

  if (job.stage === 'queue') {
    const q = job.queue;
    if (q == null) {
      strip.appendChild(el('div', '', '排队中 · 队列位次未知'));
    } else {
      const scope = QUEUE_SCOPE_LABEL[q.scope] ?? q.scope;
      const parts = [q.position != null ? `排队第 ${q.position} 位（${scope}）` : `排队中（${scope}）`];
      if (q.etaSeconds != null) parts.push(`ETA ${fmtDuration(q.etaSeconds * 1000)}`);
      strip.appendChild(el('div', '', parts.join(' · ')));
    }
    return strip;
  }

  if (job.stage === 'artifact') {
    const info = pullText(job.pull);
    strip.appendChild(el('div', '', info.text));
    if (info.pct != null) {
      const track = el('div', 'fg-progress-track');
      const fill = el('div', 'fg-progress-fill');
      fill.style.width = `${info.pct}%`;
      track.appendChild(fill);
      strip.appendChild(track);
    }
    return strip;
  }

  if (job.stage === 'build') {
    const elapsed = durationOf(job, 'build');
    strip.appendChild(
      el('div', '', `远端编译中（无百分比进度）${elapsed != null ? ` · 已用 ${fmtDuration(elapsed)}` : ''}`),
    );
    return strip;
  }

  if (job.stage === 'submit') {
    strip.appendChild(el('div', '', job.pending ? '正在提交构建请求…' : '已提交，等待调度器分配 runner'));
    return strip;
  }

  strip.appendChild(el('div', '', `阶段：${job.stage ?? '未提供'}`));
  return strip;
}

function buildBottomBox(job: ProgressJob, asOfMs: number | null): HTMLElement {
  if (job.lifecycle === 'completed' || job.lifecycle === 'failed') {
    const verdict = terminalVerdict(job);
    const endMs = job.terminal?.finishedAtMs ?? job.lastEventAtMs;
    const remainMs = asOfMs != null && endMs != null ? TERMINAL_HOLD_MS - (asOfMs - endMs) : null;
    const parts = [verdict.text, `构建用时 ${fmtDuration(durationOf(job, 'build'))}`];
    if (job.terminal?.exitCode != null) parts.push(`退出码 ${job.terminal.exitCode}`);
    if (remainMs != null && remainMs > 0) {
      parts.push(`${Math.max(1, Math.ceil(remainMs / 1000))} 秒后归入最近结束`);
    }
    return el('div', 'fg-detail-strip', parts.join(' · '));
  }

  if (job.lifecycle === 'unknown' || (job.availability !== 'ok' && job.availability !== 'legacy')) {
    const msgMap: Record<string, string> = {
      unreadable: '进度快照文件损坏或无法解析',
      unsupported: '快照版本不受当前插件/客户端支持，建议运行 forge update 升级',
      missing: '进度快照文件缺失',
    };
    const box = el('div', 'fg-detail-strip');
    box.appendChild(el('div', '', msgMap[job.availability] ?? `进度不可用（availability=${job.availability}）`));
    if (job.reason) box.appendChild(el('div', 'fg-hint', `原因：${job.reason}`));
    return box;
  }

  const logsBox = el('div', 'fg-logs');
  if (job.lastLogs.length === 0) {
    logsBox.appendChild(el('div', 'fg-log-empty', '构建输出在日志页，这里只有计时'));
  } else {
    for (const line of job.lastLogs) {
      const prefix = line.source === 'runner' ? '[runner] ' : '[client] ';
      const row = el('div', 'fg-log-line', `${prefix}${line.line}`);
      row.title = line.line;
      logsBox.appendChild(row);
    }
  }
  return logsBox;
}

function buildJobCard(job: ProgressJob, asOfMs: number | null): HTMLElement {
  const card = el('article', 'fg-card');

  const top = el('div', 'fg-card-top');
  const titleGroup = el('div', 'fg-card-title-group');
  const projRow = el('div', 'fg-project-row');
  projRow.appendChild(el('span', 'fg-project-name', job.project ?? '未命名工程'));
  if (job.stale) {
    projRow.appendChild(el('span', 'fg-badge warn', '事件滞后'));
  }
  titleGroup.appendChild(projRow);

  const cmdEl = el('div', 'fg-cmd', job.command ?? '（未上报命令）');
  if (job.command) cmdEl.title = job.command;
  titleGroup.appendChild(cmdEl);

  const badgeInfo = statusBadge(job);
  const badge = el('span', `fg-badge ${badgeInfo.tone}`, badgeInfo.text);
  top.appendChild(titleGroup);
  top.appendChild(badge);
  card.appendChild(top);

  card.appendChild(buildStepsRow(job));

  const detailStrip = buildDetailStrip(job);
  if (detailStrip) card.appendChild(detailStrip);

  const meta = el('div', 'fg-meta');
  meta.appendChild(el('span', '', `runner: ${job.runner ?? '未分配'}`));

  const idLabel = job.jobId ?? job.runId;
  if (job.jobUrl && canOpenLinks()) {
    const linkBtn = el('button', 'fg-link', idLabel);
    linkBtn.type = 'button';
    linkBtn.title = '在浏览器中打开该构建详情';
    linkBtn.addEventListener('click', () => {
      void openExternalUrl(job.jobUrl!);
    });
    meta.appendChild(linkBtn);
  } else {
    meta.appendChild(el('span', '', idLabel));
  }

  const activeElapsed = job.stage != null ? durationOf(job, job.stage) : null;
  if (activeElapsed != null) {
    meta.appendChild(el('span', '', `当前段耗时 ${fmtDuration(activeElapsed)}`));
  }
  card.appendChild(meta);

  card.appendChild(buildBottomBox(job, asOfMs));
  return card;
}

async function loadJobDetail(jobId: string, forceRefresh = false): Promise<void> {
  if (!forceRefresh && (detailCache.has(jobId) || detailLoadingIds.has(jobId))) {
    return;
  }
  detailLoadingIds.add(jobId);
  render();
  try {
    const res = await app.callServerTool({
      name: 'get_job_detail',
      arguments: { jobId },
    });
    const sc = (res as { structuredContent?: JobDetailSnapshot } | null)?.structuredContent;
    if (sc && typeof sc === 'object' && typeof sc.jobId === 'string') {
      detailCache.set(jobId, sc);
    }
  } catch (err) {
    detailCache.set(jobId, {
      ok: false,
      jobId,
      meta: null,
      artifacts: [],
      logLines: [],
      logBytes: 0,
      truncated: false,
      error: err instanceof Error ? err.message : '加载构建详情失败',
    });
  } finally {
    detailLoadingIds.delete(jobId);
    render();
  }
}

function buildHistoryDetailBox(job: HistoryJob): HTMLElement {
  const box = el('div', 'fg-hist-detail');
  const detail = detailCache.get(job.id);
  const isLoading = detailLoadingIds.has(job.id);

  const toolbar = el('div', 'fg-hist-toolbar');
  const metaList = el('div', 'fg-hist-meta-list');
  metaList.appendChild(el('span', '', job.id));
  if (job.gitHead) {
    metaList.appendChild(el('span', '', `${job.gitHead.slice(0, 8)}${job.dirty ? ' (dirty)' : ''}`));
  }
  if (job.cwd) {
    const cwdSpan = el('span', '', job.cwd);
    cwdSpan.title = job.cwd;
    metaList.appendChild(cwdSpan);
  }
  toolbar.appendChild(metaList);

  const actions = el('div', 'fg-hist-actions');
  const reloadBtn = el('button', 'fg-btn', isLoading ? '读取中…' : '刷新日志');
  reloadBtn.type = 'button';
  reloadBtn.disabled = isLoading;
  reloadBtn.addEventListener('click', (e) => {
    e.stopPropagation();
    void loadJobDetail(job.id, true);
  });
  actions.appendChild(reloadBtn);

  const targetUrl = detail?.jobUrl ?? job.jobUrl;
  if (targetUrl && canOpenLinks()) {
    const openBtn = el('button', 'fg-btn fg-btn-link', '在浏览器打开 ↗');
    openBtn.type = 'button';
    openBtn.addEventListener('click', (e) => {
      e.stopPropagation();
      void openExternalUrl(targetUrl);
    });
    actions.appendChild(openBtn);
  }
  toolbar.appendChild(actions);
  box.appendChild(toolbar);

  if (isLoading && !detail) {
    box.appendChild(el('div', 'fg-hint', '正在读取构建详情与尾部日志…'));
    return box;
  }

  if (!detail) {
    box.appendChild(el('div', 'fg-hint', '等待加载构建详情…'));
    return box;
  }

  if (!detail.ok) {
    box.appendChild(el('div', 'fg-hint', detail.error ?? '读取构建详情失败'));
    return box;
  }

  if (detail.artifacts.length > 0) {
    const artWrap = el('div', 'fg-artifacts');
    artWrap.appendChild(el('div', '', `构建产物 (${detail.artifacts.length})`));
    for (const art of detail.artifacts) {
      const row = el('div', 'fg-artifact-row');
      row.appendChild(el('span', '', art.name));
      if (art.sizeBytes != null) {
        row.appendChild(el('span', 'fg-hint', `· ${fmtBytes(art.sizeBytes)}`));
      }
      if (art.localPath) {
        const pSpan = el('span', 'fg-hint', `· ${art.localPath}`);
        pSpan.title = art.localPath;
        row.appendChild(pSpan);
      }
      artWrap.appendChild(row);
    }
    box.appendChild(artWrap);
  }

  const logHead = el('div', 'fg-hist-log-head');
  logHead.appendChild(
    el(
      'span',
      '',
      `尾部日志（最后 ${detail.logLines.length} 行 · 共 ${fmtBytes(detail.logBytes)}${detail.truncated ? ' · 仅显示末尾' : ''}）`,
    ),
  );
  box.appendChild(logHead);

  if (detail.logLines.length === 0) {
    box.appendChild(el('div', 'fg-log-empty', '暂无构建日志内容'));
  } else {
    const pre = el('pre', 'fg-hist-log', detail.logLines.join('\n'));
    box.appendChild(pre);
  }

  return box;
}

function buildHistorySection(snap: ToolSnapshot): HTMLElement {
  const section = el('section', 'fg-history-section');
  const headRow = el('div', 'fg-section-title-row');
  headRow.appendChild(
    el('span', '', `最近构建历史 (展示 ${snap.historyJobs.length} / 共 ${snap.historyTotal} 条)`),
  );
  section.appendChild(headRow);

  const list = el('div', 'fg-history-list');
  for (const job of snap.historyJobs) {
    const isExpanded = expandedJobId === job.id;
    const item = el('article', isExpanded ? 'fg-hist-item expanded' : 'fg-hist-item');

    const headBtn = el('button', 'fg-hist-head');
    headBtn.type = 'button';
    headBtn.addEventListener('click', () => {
      if (expandedJobId === job.id) {
        expandedJobId = null;
        render();
      } else {
        expandedJobId = job.id;
        render();
        void loadJobDetail(job.id, false);
      }
    });

    const row1 = el('div', 'fg-hist-row1');
    const left = el('div', 'fg-hist-left');
    const badgeInfo = historyStatusBadge(job);
    left.appendChild(el('span', `fg-badge ${badgeInfo.tone}`, badgeInfo.text));
    left.appendChild(el('span', 'fg-project-name', job.project ?? '未命名工程'));
    row1.appendChild(left);

    const right = el('div', 'fg-hist-right');
    const totalMs =
      job.startedAt != null && job.finishedAt != null && job.finishedAt >= job.startedAt
        ? job.finishedAt - job.startedAt
        : null;
    if (totalMs != null) {
      right.appendChild(el('span', '', fmtDuration(totalMs)));
    }
    right.appendChild(el('span', '', fmtRelativeTime(job.finishedAt ?? job.startedAt ?? job.lastEventAt, snap.asOfMs)));
    if (job.exitCode != null && job.exitCode !== 0) {
      right.appendChild(el('span', '', `exit ${job.exitCode}`));
    }
    right.appendChild(el('span', '', isExpanded ? '▾' : '▸'));
    row1.appendChild(right);
    headBtn.appendChild(row1);

    const row2 = el('div', 'fg-hist-row2');
    const cmd = el('div', 'fg-cmd', job.command ?? '（未上报命令）');
    if (job.command) cmd.title = job.command;
    row2.appendChild(cmd);
    headBtn.appendChild(row2);

    item.appendChild(headBtn);
    if (isExpanded) {
      item.appendChild(buildHistoryDetailBox(job));
    }
    list.appendChild(item);
  }
  section.appendChild(list);
  return section;
}

function render(): void {
  const root = document.getElementById('app');
  if (!root) return;

  const snap = currentSnapshot;
  const fingerprint = JSON.stringify({
    snap,
    loadingMessage,
    hasOpenLinks: canOpenLinks(),
    expandedJobId,
    loadingDetailIds: Array.from(detailLoadingIds),
    expandedDetail: expandedJobId ? (detailCache.get(expandedJobId) ?? null) : null,
  });
  if (fingerprint === lastFingerprint) return;
  lastFingerprint = fingerprint;

  root.replaceChildren();

  // ── 顶栏 ──
  const header = el('header', 'fg-header');
  const titleWrap = el('div', 'fg-title-wrap');
  titleWrap.appendChild(el('span', 'fg-logo-badge', 'F'));
  titleWrap.appendChild(el('h1', 'fg-title', 'Forge 远程构建'));
  if (snap?.detectedProject) {
    const pPill = el('span', 'fg-pill', `工程: ${snap.detectedProject}`);
    pPill.title = snap.configPath ?? snap.detectedProject;
    titleWrap.appendChild(pPill);
  }
  header.appendChild(titleWrap);

  const actions = el('div', 'fg-actions');
  const dot = el('span', 'fg-status-dot');
  if (snap?.kind === 'problem') {
    dot.classList.add('err');
    dot.title = '状态读取异常';
  } else if (snap && (snap.primaryJobs.some((j) => j.lifecycle === 'observing') || snap.otherJobs.some((j) => j.lifecycle === 'observing'))) {
    dot.classList.add('live');
    dot.title = '每秒实时轮询中';
  } else if (snap?.kind === 'no_daemon') {
    dot.classList.add('warn');
    dot.title = 'daemon 未启动';
  } else {
    dot.title = '已连接，每秒轮询一次';
  }
  actions.appendChild(dot);

  const refreshBtn = el('button', 'fg-btn', '刷新');
  refreshBtn.type = 'button';
  refreshBtn.addEventListener('click', () => {
    void pollOnce();
  });
  actions.appendChild(refreshBtn);

  if (snap?.uiUrl && canOpenLinks()) {
    const webBtn = el('button', 'fg-btn fg-btn-link', 'Forge UI ↗');
    webBtn.type = 'button';
    webBtn.addEventListener('click', () => {
      void openExternalUrl(snap.uiUrl!);
    });
    actions.appendChild(webBtn);
  }
  header.appendChild(actions);
  root.appendChild(header);

  if (!snap) {
    root.appendChild(el('div', 'fg-card empty', loadingMessage ?? '正在加载构建状态…'));
    return;
  }

  if (snap.configError) {
    const cfgCard = el('div', 'fg-card problem');
    cfgCard.appendChild(el('strong', '', '当前工程 `.forge/config.toml` 解析失败'));
    cfgCard.appendChild(el('div', 'fg-hint', snap.configError));
    root.appendChild(cfgCard);
  }

  if (snap.problem) {
    const pCard = el('div', 'fg-card problem');
    pCard.appendChild(el('strong', '', snap.problem.title));
    if (snap.problem.detail) pCard.appendChild(el('div', 'fg-hint', snap.problem.detail));
    if (snap.problem.hint) pCard.appendChild(el('div', 'fg-hint', `建议：${snap.problem.hint}`));
    root.appendChild(pCard);
    return;
  }

  if (snap.kind === 'no_daemon') {
    const noDaemon = el('div', 'fg-card empty');
    noDaemon.appendChild(el('strong', '', '本机 forge daemon 尚未启动'));
    noDaemon.appendChild(
      el(
        'div',
        'fg-hint',
        '发起一次 `forge run …` 或执行 `forge ui --no-open` 后，这里会自动出现实时构建进度。',
      ),
    );
    root.appendChild(noDaemon);
    return;
  }

  // ── 主区（当前工程或未识别工程时的全部） ──
  const historyList = Array.isArray(snap.historyJobs) ? snap.historyJobs : [];
  if (snap.primaryJobs.length > 0) {
    const grid = el('div', 'fg-cards');
    for (const job of snap.primaryJobs) {
      grid.appendChild(buildJobCard(job, snap.asOfMs));
    }
    root.appendChild(grid);
  } else {
    const emptyTitle =
      snap.detectedProject != null
        ? `当前工程「${snap.detectedProject}」暂无进行中的构建`
        : '本机暂无进行中的 forge 构建';
    if (historyList.length > 0) {
      const bar = el('div', 'fg-empty-bar');
      bar.appendChild(el('span', '', emptyTitle));
      bar.appendChild(el('span', 'fg-hint', '每 1 秒自动轮询 · 发起构建后将在此实时展示'));
      root.appendChild(bar);
    } else {
      const emptyCard = el('div', 'fg-card empty');
      emptyCard.appendChild(el('div', '', emptyTitle));
      emptyCard.appendChild(el('div', 'fg-hint', '面板每 1 秒自动轮询本机 daemon；发起构建后会在此显示。'));
      root.appendChild(emptyCard);
    }
  }

  // ── 折叠区：本机其它工程构建 ──
  if (snap.otherJobs.length > 0) {
    const details = el('details', 'fg-section-details');
    details.open = userToggledOther ?? snap.primaryJobs.length === 0;
    details.addEventListener('toggle', () => {
      userToggledOther = details.open;
    });
    details.appendChild(
      el('summary', 'fg-section-summary', `本机其它工程构建 (${snap.otherJobs.length})`),
    );
    const body = el('div', 'fg-cards fg-section-body');
    for (const job of snap.otherJobs) {
      body.appendChild(buildJobCard(job, snap.asOfMs));
    }
    details.appendChild(body);
    root.appendChild(details);
  }

  // ── 折叠区：最近刚结束（保留 30 秒内） ──
  if (snap.recentEnded.length > 0) {
    const details = el('details', 'fg-section-details');
    details.open = userToggledRecent ?? (snap.primaryJobs.length === 0 && snap.otherJobs.length === 0);
    details.addEventListener('toggle', () => {
      userToggledRecent = details.open;
    });
    details.appendChild(
      el('summary', 'fg-section-summary', `最近刚结束 (${snap.recentEnded.length})`),
    );
    const body = el('div', 'fg-cards fg-section-body');
    for (const job of snap.recentEnded) {
      body.appendChild(buildJobCard(job, snap.asOfMs));
    }
    details.appendChild(body);
    root.appendChild(details);
  }

  // ── 历史构建列表 ──
  if (historyList.length > 0) {
    root.appendChild(buildHistorySection(snap));
  }
}

async function pollOnce(): Promise<void> {
  if (inFlight) return;
  inFlight = true;
  try {
    const res = await app.callServerTool({
      name: 'poll_progress',
      arguments: activeCwd ? { cwd: activeCwd } : {},
    });
    const sc = (res as { structuredContent?: ToolSnapshot } | null)?.structuredContent;
    if (sc && typeof sc === 'object' && typeof sc.kind === 'string') {
      currentSnapshot = sc;
      if (typeof sc.activeCwd === 'string' && sc.activeCwd !== '') {
        activeCwd = sc.activeCwd;
      }
      loadingMessage = null;
      render();
    }
  } catch {
    // 若视图销毁前竞态或短暂失联，保留当前快照并在下一拍重试
  } finally {
    inFlight = false;
  }
}

function startPolling(): void {
  if (pollTimer != null) return;
  pollTimer = window.setInterval(() => {
    void pollOnce();
  }, 1000);
}

function applyHostTheme(ctx?: McpUiHostContext): void {
  if (!ctx) return;
  if (ctx.theme) applyDocumentTheme(ctx.theme);
  if (ctx.styles?.variables) applyHostStyleVariables(ctx.styles.variables);
  if (ctx.styles?.css?.fonts) applyHostFonts(ctx.styles.css.fonts);
}

async function boot(): Promise<void> {
  app.ontoolinput = ({ arguments: args }) => {
    const argCwd = (args as { cwd?: unknown } | undefined)?.cwd;
    if (typeof argCwd === 'string' && argCwd.trim() !== '') {
      activeCwd = argCwd.trim();
    }
    loadingMessage = '正在获取 Forge 构建状态…';
    render();
  };

  app.ontoolresult = (result) => {
    const sc = (result as { structuredContent?: ToolSnapshot } | null)?.structuredContent;
    if (sc && typeof sc === 'object' && typeof sc.kind === 'string') {
      currentSnapshot = sc;
      if (typeof sc.activeCwd === 'string' && sc.activeCwd !== '') {
        activeCwd = sc.activeCwd;
      }
      loadingMessage = null;
      render();
    }
    // 首帧之后立即向 server 取一次带完整链接与最新状态的数据，并启动 1Hz 轮询
    void pollOnce();
    startPolling();
  };

  app.ontoolcancelled = () => {
    loadingMessage = '工具调用已取消';
    render();
  };

  app.onhostcontextchanged = (ctx) => {
    applyHostTheme(ctx);
  };

  render();
  await app.connect();
  applyHostTheme(app.getHostContext());
  void pollOnce();
  startPolling();
}

window.addEventListener('beforeunload', () => {
  if (pollTimer != null) {
    window.clearInterval(pollTimer);
    pollTimer = null;
  }
});

void boot();
