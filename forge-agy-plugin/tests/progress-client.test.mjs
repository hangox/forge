import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { resolve } from 'node:path';
import test from 'node:test';
import { loadTsModule } from './load-ts.mjs';

const projectDetectMod = await loadTsModule(new URL('../src/project-detect.ts', import.meta.url));
const progressClientMod = await loadTsModule(new URL('../src/progress-client.ts', import.meta.url));

const { resolveForgeHome, rootTomlString, detectProjectFromCwd } = projectDetectMod;
const { fetchJobDetailAndLogs, fetchProgressSnapshot, groupJobsByProject, formatModelSummary } = progressClientMod;

test('resolveForgeHome 与 CLI 对齐（空串视作未设，非空不 trim）', () => {
  assert.equal(resolveForgeHome({ FORGE_HOME: '/tmp/custom///', HOME: '/home/u' }), '/tmp/custom');
  assert.equal(resolveForgeHome({ FORGE_HOME: '', HOME: '/home/u///' }), '/home/u/.forge');
  assert.equal(resolveForgeHome({ FORGE_HOME: ' ', HOME: '/home/u' }), ' ');
  assert.equal(resolveForgeHome({}), null);
});

test('rootTomlString 严格只读根级 name，忽略 [sync] 等后续段', () => {
  const sample = `
# comment
manager_url = "https://forge.example.com"
name = "acme-app" # inline comment

[sync]
name = "wrong-section"
`;
  assert.equal(rootTomlString(sample, 'name'), 'acme-app');
  assert.equal(rootTomlString(`[sync]\nname = "wrong"\n`, 'name'), null);
  assert.throws(() => rootTomlString(`name = ""\n`, 'name'));
  assert.throws(() => rootTomlString(`name = """multi"""\n`, 'name'));
});

test('detectProjectFromCwd 向上查找 .forge/config.toml 并解析根级 name', () => {
  const root = mkdtempSync(resolve(tmpdir(), 'forge-agy-proj-'));
  try {
    const nested = resolve(root, 'a', 'b', 'c');
    mkdirSync(nested, { recursive: true });
    mkdirSync(resolve(root, '.forge'), { recursive: true });
    writeFileSync(resolve(root, '.forge', 'config.toml'), 'name = "alpha-app"\nmanager_url = "https://m.example"\n');

    const hit = detectProjectFromCwd(nested);
    assert.equal(hit.project, 'alpha-app');
    assert.equal(hit.error, null);

    const brokenRoot = mkdtempSync(resolve(tmpdir(), 'forge-agy-badproj-'));
    try {
      mkdirSync(resolve(brokenRoot, '.forge'), { recursive: true });
      writeFileSync(resolve(brokenRoot, '.forge', 'config.toml'), 'name = 123\n');
      const bad = detectProjectFromCwd(brokenRoot);
      assert.equal(bad.project, null);
      assert.ok(bad.error && bad.error.includes('name'));
    } finally {
      rmSync(brokenRoot, { recursive: true, force: true });
    }
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test('groupJobsByProject 实现 U1a 当前工程优先、过滤 stopped 与 unknown+missing', () => {
  const asOfMs = 100_000;
  const baseJob = {
    pending: false,
    status: 'building',
    command: ['./gradlew', 'assembleDebug'],
    runner: 'runner-linux-1',
    startedAtMs: 80_000,
    lastEventAtMs: 99_000,
    stage: 'build',
    steps: [],
    sync: null,
    syncFinal: null,
    queue: null,
    pull: null,
    lastLogs: [],
    terminal: null,
    availability: 'ok',
    reason: null,
    stale: false,
    unknownStatus: false,
  };

  const jobs = [
    { ...baseJob, runId: 'r-other-live', jobId: 'j1', project: 'beta', lifecycle: 'observing', startedAtMs: 95_000 },
    { ...baseJob, runId: 'r-my-live', jobId: 'j2', project: 'alpha', lifecycle: 'observing', startedAtMs: 90_000 },
    { ...baseJob, runId: 'r-my-ended-in', jobId: 'j3', project: 'alpha', lifecycle: 'completed', status: 'succeeded', terminal: { outcome: 'succeeded', exitCode: 0, finishedAtMs: 96_000 } },
    { ...baseJob, runId: 'r-my-ended-old', jobId: 'j4', project: 'alpha', lifecycle: 'failed', status: 'failed', terminal: { outcome: 'failed', exitCode: 1, finishedAtMs: 80_000 } },
    { ...baseJob, runId: 'r-missing', jobId: 'j5', project: 'alpha', lifecycle: 'unknown', availability: 'missing' },
    { ...baseJob, runId: 'r-unsupported', jobId: 'j6', project: 'alpha', lifecycle: 'unknown', availability: 'unsupported' },
    { ...baseJob, runId: 'r-stopped', jobId: 'j7', project: 'alpha', lifecycle: 'stopped' },
  ];

  const grouped = groupJobsByProject(jobs, 'alpha', asOfMs);
  assert.deepEqual(grouped.primaryJobs.map((j) => j.runId), ['r-my-live', 'r-my-ended-in', 'r-unsupported']);
  assert.deepEqual(grouped.otherJobs.map((j) => j.runId), ['r-other-live']);
  assert.deepEqual(grouped.recentEnded.map((j) => j.runId), ['r-my-ended-old']);
});

test('fetchProgressSnapshot 校验无 daemon、响应故障不静默、token 与 URL 隔离', async () => {
  const home = mkdtempSync(resolve(tmpdir(), 'forge-agy-home-'));
  try {
    // 1. 缺少 ui.json -> no_daemon
    const noDaemon = await fetchProgressSnapshot({ env: { FORGE_HOME: home } });
    assert.equal(noDaemon.kind, 'no_daemon');
    assert.equal(noDaemon.problem, null);
    assert.match(formatModelSummary(noDaemon), /未检测到运行中的 forge daemon/);

    // 2. 有 ui.json 但缺 ui.token -> 明确报错
    writeFileSync(resolve(home, 'ui.json'), JSON.stringify({ port: 7998 }));
    const noToken = await fetchProgressSnapshot({ env: { FORGE_HOME: home } });
    assert.equal(noToken.kind, 'problem');
    assert.match(noToken.problem.title, /token/);

    // 3. 四类响应级故障均不静默
    writeFileSync(resolve(home, 'ui.token'), 'secret_tok_abc\n');
    const scenarios = [
      {
        name: '404',
        fetchImpl: async () => new Response('missing', { status: 404 }),
        expectTitle: /404|不认识/,
      },
      {
        name: '401',
        fetchImpl: async () => new Response('denied', { status: 401 }),
        expectTitle: /鉴权失败/,
      },
      {
        name: 'bad-json',
        fetchImpl: async () => new Response('<html>502</html>', { status: 200 }),
        expectTitle: /读不懂/,
      },
      {
        name: 'bad-version',
        fetchImpl: async () => new Response(JSON.stringify({ apiVersion: 99, asOfMs: 1, jobs: [] }), { status: 200 }),
        expectTitle: /契约版本/,
      },
      {
        name: 'unknown-lifecycle',
        fetchImpl: async () =>
          new Response(
            JSON.stringify({
              apiVersion: 1,
              asOfMs: 1,
              jobs: [{ runId: 'r1', lifecycle: 'alien', availability: 'ok' }],
            }),
            { status: 200 },
          ),
        expectTitle: /lifecycle/,
      },
    ];

    for (const sc of scenarios) {
      const res = await fetchProgressSnapshot({ env: { FORGE_HOME: home }, fetchImpl: sc.fetchImpl });
      assert.equal(res.kind, 'problem', `${sc.name} 必须报 problem`);
      assert.match(res.problem.title, sc.expectTitle, `${sc.name} 标题匹配`);
    }

    // 4. 正常响应下 includeUrls=false 严禁携带 token/URL；includeUrls=true 才携带
    const payload = {
      apiVersion: 1,
      asOfMs: 50_000,
      jobs: [
        {
          runId: 'run-1',
          jobId: 'job-123',
          pending: false,
          status: 'building',
          project: null,
          command: ['./gradlew', 'assembleDebug'],
          runner: 'runner-linux-2',
          startedAtMs: 40_000,
          lastEventAtMs: 49_000,
          lifecycle: 'observing',
          stage: 'build',
          steps: [],
          sync: null,
          syncFinal: null,
          queue: null,
          pull: null,
          lastLogs: [],
          terminal: null,
          availability: 'ok',
          reason: null,
          stale: false,
          unknownStatus: false,
        },
      ],
    };

    const forModel = await fetchProgressSnapshot({
      env: { FORGE_HOME: home },
      includeUrls: false,
      fetchImpl: async () => new Response(JSON.stringify(payload), { status: 200 }),
    });
    assert.equal(JSON.stringify(forModel).includes('secret_tok_abc'), false);
    assert.equal(forModel.uiUrl, undefined);
    assert.equal(forModel.primaryJobs[0].jobUrl, undefined);

    const forApp = await fetchProgressSnapshot({
      env: { FORGE_HOME: home },
      includeUrls: true,
      fetchImpl: async (_url, init) => {
        assert.equal(init.headers.Cookie, 'forge_ui_token=secret_tok_abc');
        return new Response(JSON.stringify(payload), { status: 200 });
      },
    });
    assert.equal(forApp.uiUrl, 'http://127.0.0.1:7998/?t=secret_tok_abc');
    assert.equal(forApp.primaryJobs[0].jobUrl, 'http://127.0.0.1:7998/?t=secret_tok_abc&job=job-123');
  } finally {
    rmSync(home, { recursive: true, force: true });
  }
});

test('fetchProgressSnapshot 历史列表排序、脱敏与 fetchJobDetailAndLogs 尾部截断', async () => {
  const home = mkdtempSync(resolve(tmpdir(), 'forge-agy-hist-home-'));
  const workDir = mkdtempSync(resolve(tmpdir(), 'forge-agy-hist-proj-'));
  try {
    mkdirSync(resolve(workDir, '.forge'), { recursive: true });
    writeFileSync(resolve(workDir, '.forge', 'config.toml'), 'name = "alpha"\n');
    writeFileSync(resolve(home, 'ui.json'), JSON.stringify({ port: 7999 }));
    writeFileSync(resolve(home, 'ui.token'), 'hist_tok_999\n');

    const jobsListPayload = {
      jobs: [
        { id: 'job-b1', jobId: 'job-b1', project: 'beta', command: ['gradle', 'b1'], status: 'succeeded', startedAt: 5000, finishedAt: 6000 },
        { id: 'job-a1', jobId: 'job-a1', project: 'alpha', command: ['gradle', 'a1'], status: 'failed', exitCode: 1, startedAt: 2000, finishedAt: 3000 },
        { id: 'job-a2', jobId: 'job-a2', project: 'alpha', command: ['gradle', 'a2'], status: 'succeeded', exitCode: 0, startedAt: 4000, finishedAt: 4500 },
      ],
    };

    const mockFetch = async (url) => {
      if (String(url).endsWith('/api/progress')) {
        return new Response(JSON.stringify({ apiVersion: 1, asOfMs: 10_000, jobs: [] }), { status: 200 });
      }
      if (String(url).endsWith('/api/jobs')) {
        return new Response(JSON.stringify(jobsListPayload), { status: 200 });
      }
      if (String(url).endsWith('/api/jobs/job-a2')) {
        return new Response(
          JSON.stringify({
            meta: { jobId: 'job-a2', project: 'alpha', status: 'succeeded' },
            artifacts: [{ name: 'app-debug.apk', sizeBytes: 2048, localPath: '/tmp/app-debug.apk' }],
            buildLogBytes: 99999,
          }),
          { status: 200 },
        );
      }
      return new Response('not found', { status: 404 });
    };

    const modelSnap = await fetchProgressSnapshot({
      cwd: workDir,
      includeUrls: false,
      env: { FORGE_HOME: home },
      fetchImpl: mockFetch,
    });
    assert.equal(modelSnap.historyTotal, 3);
    assert.deepEqual(modelSnap.historyJobs.map((j) => j.id), ['job-a2', 'job-a1', 'job-b1']);
    assert.equal(JSON.stringify(modelSnap).includes('hist_tok_999'), false);
    assert.equal(modelSnap.historyJobs[0].jobUrl, undefined);

    const appSnap = await fetchProgressSnapshot({
      cwd: workDir,
      includeUrls: true,
      env: { FORGE_HOME: home },
      fetchImpl: mockFetch,
    });
    assert.equal(appSnap.historyJobs[0].jobUrl, 'http://127.0.0.1:7999/alpha/job-a2?t=hist_tok_999');

    // 写入超过 80 行且较大的日志文件验证尾部截断
    const logDir = resolve(home, 'history', 'job-a2');
    mkdirSync(logDir, { recursive: true });
    const lines = Array.from({ length: 120 }, (_, i) => `line-${i + 1}: ${'x'.repeat(700)}`);
    writeFileSync(resolve(logDir, 'build.log'), `${lines.join('\n')}\n`);

    const detail = await fetchJobDetailAndLogs('job-a2', {
      env: { FORGE_HOME: home },
      includeUrls: true,
      fetchImpl: mockFetch,
    });
    assert.equal(detail.ok, true);
    assert.equal(detail.truncated, true);
    assert.equal(detail.artifacts.length, 1);
    assert.equal(detail.artifacts[0].name, 'app-debug.apk');
    assert.ok(detail.logLines.length <= 80 && detail.logLines.length > 0);
    assert.ok(detail.logLines[detail.logLines.length - 1].startsWith('line-120:'));
    assert.equal(detail.jobUrl, 'http://127.0.0.1:7999/alpha/job-a2?t=hist_tok_999');

    const bad = await fetchJobDetailAndLogs('../etc/passwd', { env: { FORGE_HOME: home } });
    assert.equal(bad.ok, false);
    assert.match(bad.error, /非法/);
  } finally {
    rmSync(home, { recursive: true, force: true });
    rmSync(workDir, { recursive: true, force: true });
  }
});
