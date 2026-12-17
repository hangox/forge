import assert from 'node:assert/strict';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { resolve } from 'node:path';
import test from 'node:test';
import { loadTsModule } from './load-ts.mjs';

const sidecarMod = await loadTsModule(new URL('../src/sidecar/sidecar-server.ts', import.meta.url));
const { startForgeUiSidecarServer } = sidecarMod;

const SIDECAR_MANIFEST = new URL('../plugin/sidecars/forge_ui/sidecar.json', import.meta.url);
const SIDECAR_BUNDLE = new URL('../plugin/sidecars/forge_ui/dist/server.mjs', import.meta.url);

test('Sidecar manifest 与打包产物检查', () => {
  assert.equal(existsSync(SIDECAR_MANIFEST), true);
  assert.equal(existsSync(SIDECAR_BUNDLE), true);
  const manifest = JSON.parse(readFileSync(SIDECAR_MANIFEST, 'utf8'));
  assert.equal(manifest.command, 'node');
  assert.deepEqual(manifest.args, ['dist/server.mjs']);
  assert.equal(manifest.has_web_ui, true);
  assert.equal(manifest.ui_config.views[0].entrypoint, 'SIDECAR_UI_ENTRYPOINT_AUX_PANE');
  assert.equal(manifest.ui_config.views[0].title, 'Forge UI');
});

test('Forge UI Sidecar 鉴权、HTML 注入、API 代理、SSE 透传与离线引导页', async () => {
  const forgeHome = mkdtempSync(resolve(tmpdir(), 'forge-agy-sidecar-home-'));
  const sidecarToken = 'sidecar_secret_token_123';
  const forgeToken = 'forge_ui_secret_token_456';

  let sidecarHandle;
  let upstreamServer;
  try {
    sidecarHandle = await startForgeUiSidecarServer({
      port: 0,
      token: sidecarToken,
      env: { FORGE_HOME: forgeHome },
      preloadJs: 'window.__TEST_PRELOAD__ = true;',
    });

    const baseUrl = `http://127.0.0.1:${sidecarHandle.port}`;

    // 1. 未带 token 访问受保护路径返回 401
    const unauthRes = await fetch(`${baseUrl}/api/jobs`);
    assert.equal(unauthRes.status, 401);

    // 2. 非法 Host 头返回 403（用 Node http 绕过 fetch 对 Host 的限制）
    const forbiddenCode = await new Promise((resolveCode, rejectCode) => {
      import('node:http').then(({ request }) => {
        const req = request(
          {
            hostname: '127.0.0.1',
            port: sidecarHandle.port,
            path: '/',
            headers: { Host: 'evil.example.com' },
          },
          (res) => {
            res.resume();
            resolveCode(res.statusCode);
          },
        );
        req.on('error', rejectCode);
        req.end();
      });
    });
    assert.equal(forbiddenCode, 403);

    // 3. daemon 未启动时：/_forge_sidecar/status 返回 daemonReady=false，页面返回自动检测引导页
    const offStatus = await fetch(`${baseUrl}/_forge_sidecar/status`, {
      headers: { 'X-Sidecar-Token': sidecarToken },
    });
    assert.equal(offStatus.status, 200);
    const offStatusJson = await offStatus.json();
    assert.equal(offStatusJson.daemonReady, false);

    const offPage = await fetch(`${baseUrl}/?token=${sidecarToken}`);
    assert.equal(offPage.status, 200);
    const offHtml = await offPage.text();
    assert.ok(offHtml.includes('Forge UI 等待连接'));
    assert.ok(offHtml.includes('data-forge-sidecar-bridge="1"'));

    // 4. 启动模拟本机 Forge UI 上游服务
    upstreamServer = createServer((req, res) => {
      if (req.url === '/api/health') {
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({ ok: true }));
        return;
      }
      if (req.url === '/assets/app.js') {
        res.writeHead(200, { 'Content-Type': 'application/javascript' });
        res.end('console.log("ok");');
        return;
      }
      if (req.url === '/') {
        assert.equal(req.headers.cookie, `forge_ui_token=${forgeToken}`);
        res.writeHead(200, {
          'Content-Type': 'text/html; charset=utf-8',
          'X-Frame-Options': 'DENY',
        });
        res.end('<!doctype html><html><head><title>Forge</title></head><body><div id="root"></div></body></html>');
        return;
      }
      if (req.url === '/api/jobs/j-1/log') {
        assert.equal(req.headers.cookie, `forge_ui_token=${forgeToken}`);
        res.writeHead(200, {
          'Content-Type': 'text/event-stream',
          'Cache-Control': 'no-cache',
        });
        res.write('data: line-1\n\n');
        setTimeout(() => {
          res.write('data: line-2\n\n');
          res.end();
        }, 20);
        return;
      }
      if (req.url === '/api/jobs' || req.url?.startsWith('/api/jobs?')) {
        assert.equal(req.headers.cookie, `forge_ui_token=${forgeToken}`);
        assert.equal(req.url, '/api/jobs?limit=5');
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({ jobs: [{ id: 'j-1' }] }));
        return;
      }
      res.writeHead(404);
      res.end('not found');
    });

    await new Promise((r) => upstreamServer.listen(0, '127.0.0.1', r));
    const upstreamPort = upstreamServer.address().port;
    writeFileSync(resolve(forgeHome, 'ui.json'), JSON.stringify({ port: upstreamPort }));
    writeFileSync(resolve(forgeHome, 'ui.token'), `${forgeToken}\n`);

    // 5. 状态就绪
    const onStatus = await fetch(`${baseUrl}/_forge_sidecar/status`, {
      headers: { 'X-Sidecar-Token': sidecarToken },
    });
    const onStatusJson = await onStatus.json();
    assert.equal(onStatusJson.daemonReady, true);
    assert.equal(onStatusJson.port, upstreamPort);

    // 6. 公开静态资源无需 token 放行
    const assetRes = await fetch(`${baseUrl}/assets/app.js`);
    assert.equal(assetRes.status, 200);
    assert.equal(await assetRes.text(), 'console.log("ok");');

    // 7. HTML 响应剥离 X-Frame-Options，并注入 bridge 与 preload
    const pageRes = await fetch(`${baseUrl}/?token=${sidecarToken}&conversationId=conv-1`);
    assert.equal(pageRes.status, 200);
    assert.equal(pageRes.headers.get('x-frame-options'), null);
    const pageHtml = await pageRes.text();
    assert.ok(pageHtml.includes('data-forge-sidecar-bridge="1"'));
    assert.ok(pageHtml.includes('window.__TEST_PRELOAD__ = true;'));

    // 8. API 代理剥离 token/conversationId 并自动注入上游 forge_ui_token cookie
    const apiRes = await fetch(`${baseUrl}/api/jobs?limit=5&token=${sidecarToken}&conversationId=conv-1`, {
      headers: { 'X-Sidecar-Token': sidecarToken },
    });
    assert.equal(apiRes.status, 200);
    const apiJson = await apiRes.json();
    assert.deepEqual(apiJson, { jobs: [{ id: 'j-1' }] });

    // 9. SSE 流式透传（通过 __agy_token query 鉴权）
    const sseRes = await fetch(`${baseUrl}/api/jobs/j-1/log?__agy_token=${sidecarToken}`);
    assert.equal(sseRes.status, 200);
    assert.match(sseRes.headers.get('content-type'), /text\/event-stream/);
    const sseBody = await sseRes.text();
    assert.ok(sseBody.includes('data: line-1'));
    assert.ok(sseBody.includes('data: line-2'));
  } finally {
    await sidecarHandle?.close();
    if (upstreamServer) await new Promise((r) => upstreamServer.close(r));
    rmSync(forgeHome, { recursive: true, force: true });
  }
});
