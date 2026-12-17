import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createServer } from 'node:http';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { resolve } from 'node:path';
import test from 'node:test';

const SERVER_BUNDLE = new URL('../plugin/dist/mcp-server.mjs', import.meta.url);
const APP_HTML_BUNDLE = new URL('../plugin/dist/progress.html', import.meta.url);
const AGY_MANIFEST = new URL('../plugin/.antigravity-plugin/plugin.json', import.meta.url);
const AGY_LOGO = new URL('../plugin/assets/logo.svg', import.meta.url);
const AGY_MCP_CONFIG = new URL('../plugin/mcp_config.json', import.meta.url);
const CODEX_MANIFEST = new URL('../../forge-cc-plugin/.codex-plugin/plugin.json', import.meta.url);
const SHARED_SKILL_MD = new URL('../../forge-cc-plugin/skills/forge/SKILL.md', import.meta.url);

function startMcpClient(envOverrides) {
  const child = spawn(process.execPath, [decodeURIComponent(SERVER_BUNDLE.pathname)], {
    stdio: ['pipe', 'pipe', 'pipe'],
    env: {
      PATH: process.env.PATH ?? '',
      HOME: process.env.HOME ?? '',
      TMPDIR: process.env.TMPDIR ?? '',
      ...envOverrides,
    },
  });

  let buffer = '';
  let nextId = 1;
  const pending = new Map();
  let stderrText = '';

  child.stderr.on('data', (chunk) => {
    stderrText += chunk.toString('utf8');
  });

  child.stdout.on('data', (chunk) => {
    buffer += chunk.toString('utf8');
    while (true) {
      const idx = buffer.indexOf('\n');
      if (idx < 0) break;
      const line = buffer.slice(0, idx).trim();
      buffer = buffer.slice(idx + 1);
      if (!line) continue;
      const msg = JSON.parse(line);
      if (msg.id != null && pending.has(msg.id)) {
        const resolver = pending.get(msg.id);
        pending.delete(msg.id);
        resolver(msg);
      }
    }
  });

  function request(method, params) {
    const id = nextId++;
    return new Promise((resolvePromise, rejectPromise) => {
      const timer = setTimeout(() => {
        pending.delete(id);
        rejectPromise(new Error(`MCP 请求超时: ${method}; stderr=${stderrText}`));
      }, 5000);
      pending.set(id, (msg) => {
        clearTimeout(timer);
        if (msg.error) {
          rejectPromise(new Error(`MCP 错误 ${method}: ${JSON.stringify(msg.error)}`));
        } else {
          resolvePromise(msg.result);
        }
      });
      child.stdin.write(`${JSON.stringify({ jsonrpc: '2.0', id, method, params })}\n`);
    });
  }

  function notify(method, params) {
    child.stdin.write(`${JSON.stringify({ jsonrpc: '2.0', method, params })}\n`);
  }

  function close() {
    child.kill();
  }

  return { request, notify, close };
}

test('MCP Server stdio 集成：tools/resources、entrypoints、token 隔离与多工程分组', async () => {
  const secretToken = 'mcp_test_secret_token_987';
  const forgeHome = mkdtempSync(resolve(tmpdir(), 'forge-agy-mcp-home-'));
  const workDir = mkdtempSync(resolve(tmpdir(), 'forge-agy-mcp-proj-'));

  let server;
  let client;

  try {
    mkdirSync(resolve(workDir, '.forge'), { recursive: true });
    writeFileSync(resolve(workDir, '.forge', 'config.toml'), 'name = "demo-proj"\ntoken = "fgp_x"\n');

    server = createServer((req, res) => {
      if (req.url === '/api/progress') {
        assert.equal(req.headers.cookie, `forge_ui_token=${secretToken}`);
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end(
          JSON.stringify({
            apiVersion: 1,
            asOfMs: 200_000,
            jobs: [
              {
                runId: 'run-demo',
                jobId: 'job-demo-1',
                pending: false,
                status: 'building',
                project: 'demo-proj',
                command: ['./gradlew', ':app:assembleDebug'],
                runner: 'runner-linux-1',
                startedAtMs: 180_000,
                lastEventAtMs: 199_000,
                lifecycle: 'observing',
                stage: 'build',
                steps: [
                  { key: 'submit', state: 'done', durationMs: 200 },
                  { key: 'sync', state: 'done', durationMs: 1800 },
                  { key: 'queue', state: 'done', durationMs: 100 },
                  { key: 'build', state: 'current', durationMs: 16900 },
                  { key: 'artifact', state: 'pending', durationMs: null },
                ],
                sync: null,
                syncFinal: {
                  bytesSent: 1024 * 1024,
                  bytesTotal: 1024 * 1024,
                  throughputBytesPerSecond: 512 * 1024,
                  etaMs: null,
                  elapsedMs: 1800,
                },
                queue: null,
                pull: null,
                lastLogs: [
                  { line: '> Task :app:compileDebugKotlin', atMs: 198_500, source: 'runner', stream: 'stdout' },
                ],
                terminal: null,
                availability: 'ok',
                reason: null,
                stale: false,
                unknownStatus: false,
              },
              {
                runId: 'run-other',
                jobId: 'job-other-2',
                pending: false,
                status: 'syncing',
                project: 'other-proj',
                command: ['xcodebuild'],
                runner: 'runner-mac-2',
                startedAtMs: 190_000,
                lastEventAtMs: 199_500,
                lifecycle: 'observing',
                stage: 'sync',
                steps: [],
                sync: {
                  phase: 'transferring',
                  bytesSent: 500,
                  bytesTotal: 1000,
                  throughputBytesPerSecond: 250,
                  etaMs: 2000,
                  elapsedMs: 2000,
                },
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
              {
                runId: 'run-missing',
                jobId: null,
                pending: false,
                status: null,
                project: 'demo-proj',
                command: [],
                runner: null,
                startedAtMs: 10_000,
                lastEventAtMs: 10_000,
                lifecycle: 'unknown',
                stage: null,
                steps: [],
                sync: null,
                syncFinal: null,
                queue: null,
                pull: null,
                lastLogs: [],
                terminal: null,
                availability: 'missing',
                reason: null,
                stale: false,
                unknownStatus: false,
              },
            ],
          }),
        );
        return;
      }
      if (req.url === '/api/jobs') {
        assert.equal(req.headers.cookie, `forge_ui_token=${secretToken}`);
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end(
          JSON.stringify({
            jobs: [
              {
                id: 'job-demo-1',
                jobId: 'job-demo-1',
                project: 'demo-proj',
                command: ['./gradlew', ':app:assembleDebug'],
                status: 'succeeded',
                exitCode: 0,
                startedAt: 180_000,
                finishedAt: 199_000,
                pending: false,
              },
            ],
          }),
        );
        return;
      }
      if (req.url === '/api/jobs/job-demo-1') {
        assert.equal(req.headers.cookie, `forge_ui_token=${secretToken}`);
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end(
          JSON.stringify({
            meta: { jobId: 'job-demo-1', project: 'demo-proj', status: 'succeeded' },
            artifacts: [{ name: 'demo.apk', sizeBytes: 1024, localPath: '/tmp/demo.apk' }],
            buildLogBytes: 32,
          }),
        );
        return;
      }
      res.writeHead(404);
      res.end();
    });

    const histLogDir = resolve(forgeHome, 'history', 'job-demo-1');
    mkdirSync(histLogDir, { recursive: true });
    writeFileSync(resolve(histLogDir, 'build.log'), 'step 1\nBUILD SUCCESSFUL\n');

    await new Promise((resolveListen) => server.listen(0, '127.0.0.1', resolveListen));
    const addr = server.address();
    writeFileSync(resolve(forgeHome, 'ui.json'), JSON.stringify({ port: addr.port }));
    writeFileSync(resolve(forgeHome, 'ui.token'), `${secretToken}\n`);

    client = startMcpClient({ FORGE_HOME: forgeHome });
    const init = await client.request('initialize', {
      protocolVersion: '2024-11-05',
      capabilities: {},
      clientInfo: { name: 'test-client', version: '1.0.0' },
    });
    assert.equal(init.serverInfo.name, 'forge-monitor');
    client.notify('notifications/initialized', {});

    const toolsRes = await client.request('tools/list', {});
    const showTool = toolsRes.tools.find((t) => t.name === 'show_progress');
    const pollTool = toolsRes.tools.find((t) => t.name === 'poll_progress');
    const detailTool = toolsRes.tools.find((t) => t.name === 'get_job_detail');
    assert.ok(showTool);
    assert.ok(pollTool);
    assert.ok(detailTool);
    assert.equal(showTool._meta.ui.resourceUri, 'ui://forge/progress.html');
    assert.deepEqual(
      showTool._meta['com.google.antigravity/ui'].entrypoints,
      [
        { type: 'aux_pane', title: 'Forge Build' },
        { type: 'global', title: 'Forge Build' },
      ],
    );
    assert.deepEqual(pollTool._meta.ui.visibility, ['app']);
    assert.deepEqual(detailTool._meta.ui.visibility, ['app']);

    const resourcesRes = await client.request('resources/list', {});
    const uiResMeta = resourcesRes.resources.find((r) => r.uri === 'ui://forge/progress.html');
    assert.ok(uiResMeta);
    assert.equal(uiResMeta.mimeType, 'text/html;profile=mcp-app');

    const readRes = await client.request('resources/read', { uri: 'ui://forge/progress.html' });
    assert.equal(readRes.contents.length, 1);
    const html = readRes.contents[0].text;
    assert.equal(readRes.contents[0].mimeType, 'text/html;profile=mcp-app');
    assert.ok(Buffer.byteLength(html, 'utf8') < 10 * 1024 * 1024);
    assert.ok(html.includes('Forge 远程构建进度'));
    assert.equal(/<(script|link)[^>]+(src|href)=["']https?:\/\//i.test(html), false);

    // 调用 show_progress({ cwd })：严禁返回任何 token 与 URL
    const showRes = await client.request('tools/call', {
      name: 'show_progress',
      arguments: { cwd: workDir },
    });
    assert.equal(JSON.stringify(showRes).includes(secretToken), false);
    assert.equal(showRes.structuredContent.detectedProject, 'demo-proj');
    assert.equal(showRes.structuredContent.primaryJobs.length, 1);
    assert.equal(showRes.structuredContent.otherJobs.length, 1);
    assert.equal(showRes.structuredContent.primaryJobs[0].jobUrl, undefined);

    // 紧接着以空参数 {} 调用（模拟 aux_pane/global entrypoint 启动），应能沿用上次工程目录
    const showEmpty = await client.request('tools/call', {
      name: 'show_progress',
      arguments: {},
    });
    assert.equal(showEmpty.structuredContent.detectedProject, 'demo-proj');

    // app-only poll_progress 才返回带 token 的 uiUrl / jobUrl
    const pollRes = await client.request('tools/call', {
      name: 'poll_progress',
      arguments: { cwd: workDir },
    });
    assert.equal(pollRes.structuredContent.uiUrl, `http://127.0.0.1:${addr.port}/?t=${secretToken}`);
    assert.equal(
      pollRes.structuredContent.primaryJobs[0].jobUrl,
      `http://127.0.0.1:${addr.port}/?t=${secretToken}&job=job-demo-1`,
    );
    assert.equal(pollRes.structuredContent.historyJobs.length, 1);
    assert.equal(
      pollRes.structuredContent.historyJobs[0].jobUrl,
      `http://127.0.0.1:${addr.port}/demo-proj/job-demo-1?t=${secretToken}`,
    );

    const detailRes = await client.request('tools/call', {
      name: 'get_job_detail',
      arguments: { jobId: 'job-demo-1' },
    });
    assert.equal(detailRes.structuredContent.ok, true);
    assert.equal(detailRes.structuredContent.artifacts[0].name, 'demo.apk');
    assert.deepEqual(detailRes.structuredContent.logLines, ['step 1', 'BUILD SUCCESSFUL']);
  } finally {
    client?.close();
    if (server) await new Promise((r) => server.close(r));
    rmSync(forgeHome, { recursive: true, force: true });
    rmSync(workDir, { recursive: true, force: true });
  }
});

test('三端清单字段白名单、SKILL.md 24KB 正文上限与产物内聚校验', () => {
  const agyManifest = JSON.parse(readFileSync(AGY_MANIFEST, 'utf8'));
  const allowedAgyKeys = new Set([
    'name',
    'displayName',
    'version',
    'description',
    'author',
    'homepage',
    'repository',
    'logo',
    'suggestedPrompts',
    'disabled',
  ]);
  for (const key of Object.keys(agyManifest)) {
    assert.equal(allowedAgyKeys.has(key), true, `Agy plugin.json 不允许顶层字段: ${key}`);
  }
  assert.equal(agyManifest.name, 'forge');
  assert.equal(existsSync(AGY_LOGO), true);
  assert.ok(Array.isArray(agyManifest.suggestedPrompts) && agyManifest.suggestedPrompts.length === 3);

  const mcpCfg = JSON.parse(readFileSync(AGY_MCP_CONFIG, 'utf8'));
  assert.equal(mcpCfg.mcpServers.monitor.command, 'node');
  assert.deepEqual(mcpCfg.mcpServers.monitor.args, ['${PLUGIN_ROOT}/dist/mcp-server.mjs']);

  const codexManifest = JSON.parse(readFileSync(CODEX_MANIFEST, 'utf8'));
  assert.equal(codexManifest.name, 'forge');
  assert.equal(codexManifest.skills, './skills/');
  assert.equal(codexManifest.hooks, undefined, 'Codex manifest 不得引用 Claude register.tsx hooks');
  assert.ok(Array.isArray(codexManifest.interface.defaultPrompt));
  assert.ok(codexManifest.interface.defaultPrompt.length >= 1 && codexManifest.interface.defaultPrompt.length <= 3);
  for (const p of codexManifest.interface.defaultPrompt) {
    assert.ok(p.length <= 128);
  }

  const skillRaw = readFileSync(SHARED_SKILL_MD, 'utf8');
  const m = skillRaw.match(/^---\r?\n[\s\S]*?\r?\n---\r?\n([\s\S]*)$/);
  assert.ok(m, 'SKILL.md 必须具备合法闭合的 frontmatter');
  const bodyBytes = Buffer.byteLength(m[1], 'utf8');
  assert.ok(bodyBytes <= 24000, `SKILL.md 正文超限: ${bodyBytes} > 24000`);

  const html = readFileSync(APP_HTML_BUNDLE, 'utf8');
  assert.ok(html.includes('Forge 远程构建进度'));
  const serverJs = readFileSync(SERVER_BUNDLE, 'utf8');
  assert.ok(serverJs.includes('show_progress'));
});
