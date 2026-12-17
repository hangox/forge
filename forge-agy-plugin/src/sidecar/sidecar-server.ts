import { existsSync, readFileSync } from 'node:fs';
import {
  createServer,
  request as httpRequest,
  type IncomingMessage,
  type Server,
  type ServerResponse,
} from 'node:http';
import { homedir } from 'node:os';
import { join, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { resolveForgeHome } from '../project-detect.ts';

const BIND_HOST = '127.0.0.1';
const SIDECAR_COOKIE = 'forge_sidecar_token';
const HEALTH_TIMEOUT_MS = 1500;
const PROXY_TIMEOUT_MS = 30_000;

export interface ForgeUiSidecarOptions {
  port?: number;
  token?: string;
  env?: Record<string, string | undefined>;
  preloadJs?: string;
}

export interface ForgeUiSidecarHandle {
  server: Server;
  port: number;
  token: string;
  close: () => Promise<void>;
}

interface DaemonEndpoint {
  ok: true;
  port: number;
  token: string;
}

interface DaemonUnavailable {
  ok: false;
  reason: string;
  detail: string;
}

const PUBLIC_PATHS = new Set([
  '/favicon.ico',
  '/preload.js',
  '/manifest.json',
  '/icon.svg',
  '/icon-192.png',
  '/icon-512.png',
  '/sw.js',
]);

function isPublicPath(pathname: string): boolean {
  return PUBLIC_PATHS.has(pathname) || pathname.startsWith('/assets/');
}

function isAllowedHostHeader(hostHeader: string | undefined): boolean {
  if (!hostHeader) return false;
  const trimmed = hostHeader.trim();
  if (trimmed.startsWith('[')) {
    const endIdx = trimmed.indexOf(']');
    if (endIdx < 0) return false;
    const ip6 = trimmed.slice(1, endIdx).toLowerCase();
    return ip6 === '::1';
  }
  const colonIdx = trimmed.lastIndexOf(':');
  const hostOnly = (colonIdx >= 0 ? trimmed.slice(0, colonIdx) : trimmed).toLowerCase();
  return hostOnly === '127.0.0.1' || hostOnly === 'localhost';
}

function cookieMatches(cookieHeader: string | undefined, name: string, expected: string): boolean {
  if (!cookieHeader || !expected) return false;
  for (const part of cookieHeader.split(';')) {
    const eqIdx = part.indexOf('=');
    if (eqIdx <= 0) continue;
    const key = part.slice(0, eqIdx).trim();
    const val = part.slice(eqIdx + 1).trim();
    if (key === name && val === expected) {
      return true;
    }
  }
  return false;
}

function extractRequestToken(req: IncomingMessage, reqUrl: URL): { token: string; fromQuery: boolean } {
  const headerVal = req.headers['x-sidecar-token'];
  if (typeof headerVal === 'string' && headerVal.trim() !== '') {
    return { token: headerVal.trim(), fromQuery: false };
  }
  const qToken = reqUrl.searchParams.get('token') ?? reqUrl.searchParams.get('__agy_token');
  if (qToken != null && qToken.trim() !== '') {
    return { token: qToken.trim(), fromQuery: true };
  }
  const cookieHeader = typeof req.headers.cookie === 'string' ? req.headers.cookie : '';
  for (const part of cookieHeader.split(';')) {
    const eqIdx = part.indexOf('=');
    if (eqIdx <= 0) continue;
    if (part.slice(0, eqIdx).trim() === SIDECAR_COOKIE) {
      const val = part.slice(eqIdx + 1).trim();
      if (val !== '') return { token: val, fromQuery: false };
    }
  }
  return { token: '', fromQuery: false };
}

function loadHostPreloadScript(env: Record<string, string | undefined>): string {
  const appDataDir = env.ANTIGRAVITY_APP_DATA_DIR?.trim();
  const candidates = [
    appDataDir ? join(appDataDir, 'lib', 'node_modules', 'sidecar_sdk', 'preload.js') : '',
    join(homedir(), '.gemini', 'antigravity', 'lib', 'node_modules', 'sidecar_sdk', 'preload.js'),
  ].filter(Boolean);

  for (const candidate of candidates) {
    try {
      if (existsSync(candidate)) {
        return readFileSync(candidate, 'utf8');
      }
    } catch {
      // 继续尝试下一个候选路径
    }
  }
  return '';
}

function readDaemonEndpoint(env: Record<string, string | undefined>): DaemonEndpoint | DaemonUnavailable {
  const home = resolveForgeHome(env);
  if (!home) {
    return {
      ok: false,
      reason: '未找到 FORGE_HOME 目录',
      detail: '未设置 FORGE_HOME 且无法读取 HOME / USERPROFILE',
    };
  }
  const uiJsonPath = resolve(home, 'ui.json');
  let port: number | null = null;
  try {
    const raw = JSON.parse(readFileSync(uiJsonPath, 'utf8')) as Record<string, unknown>;
    if (typeof raw.port === 'number' && Number.isFinite(raw.port) && raw.port > 0) {
      port = raw.port;
    }
  } catch {
    port = null;
  }
  if (port == null) {
    return {
      ok: false,
      reason: '本机 forge daemon 尚未启动',
      detail: `未检测到有效的 ${uiJsonPath}`,
    };
  }

  let token = '';
  const tokenPath = resolve(home, 'ui.token');
  try {
    token = readFileSync(tokenPath, 'utf8').trim();
  } catch {
    token = '';
  }
  if (!token) {
    return {
      ok: false,
      reason: '缺少 forge UI 鉴权令牌',
      detail: `${tokenPath} 不存在或为空`,
    };
  }

  return { ok: true, port, token };
}

async function checkDaemonHealth(port: number): Promise<{ ready: boolean; detail: string | null }> {
  return new Promise((resolveHealth) => {
    const req = httpRequest(
      {
        hostname: BIND_HOST,
        port,
        path: '/api/health',
        method: 'GET',
        headers: { Host: `${BIND_HOST}:${port}` },
        timeout: HEALTH_TIMEOUT_MS,
      },
      (res) => {
        res.resume();
        const code = res.statusCode ?? 0;
        if (code >= 200 && code < 300) {
          resolveHealth({ ready: true, detail: null });
        } else {
          resolveHealth({ ready: false, detail: `HTTP ${code}` });
        }
      },
    );
    req.on('timeout', () => {
      req.destroy(new Error('health timeout'));
    });
    req.on('error', (err) => {
      resolveHealth({ ready: false, detail: err.message });
    });
    req.end();
  });
}

function buildBridgeScript(token: string, preloadJs: string): string {
  const safeTokenLiteral = JSON.stringify(token);
  const bridge = `
(function() {
  var params = new URLSearchParams(window.location.search);
  var activeToken = ${safeTokenLiteral} || params.get('token') || params.get('__agy_token') || '';
  function isSameOriginUrl(raw) {
    try {
      var u = new URL(String(raw), window.location.href);
      return u.origin === window.location.origin;
    } catch (_) {
      return false;
    }
  }
  if (activeToken) {
    var origFetch = window.fetch.bind(window);
    window.fetch = function(input, init) {
      try {
        var reqUrl = typeof input === 'string' || input instanceof URL ? String(input) : input.url;
        if (isSameOriginUrl(reqUrl)) {
          var nextInit = init ? Object.assign({}, init) : {};
          var headers = new Headers(
            nextInit.headers || (typeof Request !== 'undefined' && input instanceof Request ? input.headers : undefined)
          );
          if (!headers.has('X-Sidecar-Token')) {
            headers.set('X-Sidecar-Token', activeToken);
          }
          nextInit.headers = headers;
          return origFetch(input, nextInit);
        }
      } catch (_) {}
      return origFetch(input, init);
    };
    if (typeof window.EventSource === 'function') {
      var OrigEventSource = window.EventSource;
      window.EventSource = function(url, eventSourceInitDict) {
        try {
          if (isSameOriginUrl(url)) {
            var u = new URL(String(url), window.location.href);
            if (!u.searchParams.has('__agy_token') && !u.searchParams.has('token')) {
              u.searchParams.set('__agy_token', activeToken);
            }
            return new OrigEventSource(u.toString(), eventSourceInitDict);
          }
        } catch (_) {}
        return new OrigEventSource(url, eventSourceInitDict);
      };
      window.EventSource.prototype = OrigEventSource.prototype;
    }
    document.addEventListener('click', function(ev) {
      var target = ev.target && ev.target.closest ? ev.target.closest('a[href]') : null;
      if (!target) return;
      var href = target.getAttribute('href') || '';
      if (!href || href.startsWith('#')) return;
      try {
        var u = new URL(href, window.location.href);
        if (u.origin === window.location.origin && u.pathname.indexOf('/api/') === 0 && !u.searchParams.has('__agy_token')) {
          u.searchParams.set('__agy_token', activeToken);
          target.setAttribute('href', u.pathname + u.search + u.hash);
        }
      } catch (_) {}
    }, true);
  }
})();`.trim();

  const safePreload = preloadJs
    ? `${preloadJs.replace(/<\/script/gi, '<\\/script')}\n(function(){function keepOwnTheme(){if(document.body){document.body.style.background='';document.body.style.color='';document.body.style.fontFamily='';}}if(document.readyState==='loading'){document.addEventListener('DOMContentLoaded',keepOwnTheme);}else{keepOwnTheme();}})();`
    : '';

  return `<script data-forge-sidecar-bridge="1">\n${bridge.replace(/<\/script/gi, '<\\/script')}\n${safePreload}\n</script>`;
}

function injectIntoHtml(html: string, injection: string): string {
  const headMatch = html.match(/<head(?:\s[^>]*)?>/i);
  if (headMatch && headMatch.index != null) {
    const pos = headMatch.index + headMatch[0].length;
    return `${html.slice(0, pos)}\n${injection}${html.slice(pos)}`;
  }
  const htmlMatch = html.match(/<html(?:\s[^>]*)?>/i);
  if (htmlMatch && htmlMatch.index != null) {
    const pos = htmlMatch.index + htmlMatch[0].length;
    return `${html.slice(0, pos)}\n${injection}${html.slice(pos)}`;
  }
  return `${injection}\n${html}`;
}

function escapeHtml(text: string): string {
  return text
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;');
}

function renderOfflinePage(reason: string, detail: string, token: string, preloadJs: string): string {
  const injection = buildBridgeScript(token, preloadJs);
  return `<!doctype html>
<html lang="zh-CN">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>Forge UI - 等待本机 Daemon</title>
  ${injection}
  <style>
    :root { color-scheme: light dark; }
    body {
      margin: 0;
      padding: 24px 16px;
      font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
      background: var(--background, #f6f8fa);
      color: var(--foreground, #1f2328);
      display: flex;
      justify-content: center;
    }
    @media (prefers-color-scheme: dark) {
      body {
        background: var(--background, #181a1f);
        color: var(--foreground, #e6edf3);
      }
    }
    .box {
      width: 100%;
      max-width: 520px;
      padding: 18px 20px;
      border-radius: 10px;
      border: 1px solid rgba(127, 127, 127, 0.28);
      background: rgba(127, 127, 127, 0.06);
      display: flex;
      flex-direction: column;
      gap: 10px;
    }
    h2 { margin: 0; font-size: 16px; }
    p { margin: 0; font-size: 13px; opacity: 0.85; line-height: 1.5; }
    code {
      display: block;
      padding: 8px 10px;
      border-radius: 6px;
      background: rgba(127, 127, 127, 0.14);
      font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
      font-size: 12px;
      user-select: all;
    }
    .row { display: flex; align-items: center; gap: 10px; margin-top: 4px; }
    button {
      border: 1px solid rgba(127, 127, 127, 0.35);
      border-radius: 6px;
      padding: 6px 12px;
      font-size: 12px;
      font-weight: 600;
      cursor: pointer;
      background: #0969da;
      color: #fff;
      border-color: transparent;
    }
    .status { font-size: 12px; opacity: 0.72; }
  </style>
</head>
<body>
  <main class="box">
    <h2>Forge UI 等待连接</h2>
    <p>${escapeHtml(reason)}（${escapeHtml(detail)}）</p>
    <p>在终端运行任一命令启动本机 daemon 后，当前面板会自动进入完整 Forge UI：</p>
    <code>forge ui --no-open</code>
    <code>forge daemon start</code>
    <div class="row">
      <button id="retry-btn" type="button">立即重试</button>
      <span id="poll-status" class="status">每 2 秒自动检测一次…</span>
    </div>
  </main>
  <script>
    (function() {
      var statusEl = document.getElementById('poll-status');
      var retryBtn = document.getElementById('retry-btn');
      async function probe() {
        try {
          var res = await fetch('/_forge_sidecar/status', { cache: 'no-store' });
          if (res.ok) {
            var data = await res.json();
            if (data && data.daemonReady) {
              if (statusEl) statusEl.textContent = 'daemon 已就绪，正在进入 Forge UI…';
              window.location.reload();
              return;
            }
          }
        } catch (_) {}
      }
      if (retryBtn) {
        retryBtn.addEventListener('click', function() {
          if (statusEl) statusEl.textContent = '正在检测…';
          void probe();
        });
      }
      window.setInterval(probe, 2000);
    })();
  </script>
</body>
</html>`;
}

function sendJson(res: ServerResponse, statusCode: number, data: unknown): void {
  const body = JSON.stringify(data);
  res.writeHead(statusCode, {
    'Content-Type': 'application/json; charset=utf-8',
    'Cache-Control': 'no-store',
  });
  res.end(body);
}

function buildCleanUpstreamPath(reqUrl: URL): string {
  const clean = new URL(reqUrl.toString());
  clean.searchParams.delete('token');
  clean.searchParams.delete('__agy_token');
  clean.searchParams.delete('conversationId');
  return `${clean.pathname}${clean.search}`;
}

function isApiOrAssetRequest(pathname: string, req: IncomingMessage): boolean {
  if (pathname.startsWith('/api/') || pathname === '/api' || pathname.startsWith('/_forge_sidecar/')) {
    return true;
  }
  const accept = String(req.headers.accept ?? '').toLowerCase();
  return accept.includes('application/json') || accept.includes('text/event-stream');
}

function sanitizeUpstreamHeaders(
  headers: IncomingMessage['headers'],
  upstreamPort: number,
  forgeToken: string,
): Record<string, string | string[]> {
  const out: Record<string, string | string[]> = {};
  for (const [key, val] of Object.entries(headers)) {
    if (val === undefined) continue;
    const lower = key.toLowerCase();
    if (
      lower === 'host' ||
      lower === 'cookie' ||
      lower === 'connection' ||
      lower === 'x-sidecar-token' ||
      lower === 'accept-encoding'
    ) {
      continue;
    }
    out[key] = val;
  }
  out['host'] = `${BIND_HOST}:${upstreamPort}`;
  out['cookie'] = `forge_ui_token=${forgeToken}`;
  out['accept-encoding'] = 'identity';
  return out;
}

function rewriteLocationHeader(location: string, upstreamPort: number): string {
  const prefix1 = `http://127.0.0.1:${upstreamPort}`;
  const prefix2 = `http://localhost:${upstreamPort}`;
  if (location.startsWith(prefix1)) return location.slice(prefix1.length) || '/';
  if (location.startsWith(prefix2)) return location.slice(prefix2.length) || '/';
  return location;
}

export async function startForgeUiSidecarServer(
  options: ForgeUiSidecarOptions = {},
): Promise<ForgeUiSidecarHandle> {
  const env = options.env ?? process.env;
  const port = options.port ?? Number(env.ANTIGRAVITY_SIDECAR_WEB_PORT || 0);
  const expectedToken = options.token ?? (env.ANTIGRAVITY_SIDECAR_UI_TOKEN || '');
  const preloadJs = options.preloadJs ?? loadHostPreloadScript(env);

  let listeningPort = port;

  const server = createServer(async (req: IncomingMessage, res: ServerResponse) => {
    if (!isAllowedHostHeader(req.headers.host)) {
      res.writeHead(403, { 'Content-Type': 'text/plain; charset=utf-8' });
      res.end('Forbidden Host');
      return;
    }

    const reqUrl = new URL(req.url || '/', `http://${BIND_HOST}:${listeningPort || 80}`);
    const pathname = reqUrl.pathname;
    const method = (req.method || 'GET').toUpperCase();

    if (method === 'GET' && pathname === '/favicon.ico') {
      res.writeHead(204, { 'Content-Type': 'image/x-icon' });
      res.end();
      return;
    }

    if (method === 'GET' && pathname === '/preload.js') {
      res.writeHead(200, {
        'Content-Type': 'application/javascript; charset=utf-8',
        'Cache-Control': 'no-store',
      });
      res.end(preloadJs);
      return;
    }

    const { token: reqToken, fromQuery } = extractRequestToken(req, reqUrl);
    if (expectedToken !== '' && !isPublicPath(pathname)) {
      const cookieOk = cookieMatches(
        typeof req.headers.cookie === 'string' ? req.headers.cookie : undefined,
        SIDECAR_COOKIE,
        expectedToken,
      );
      if (reqToken !== expectedToken && !cookieOk) {
        sendJson(res, 401, { error: 'Unauthorized sidecar request' });
        return;
      }
    }

    const setCookieHeader =
      expectedToken !== '' && fromQuery && !isApiOrAssetRequest(pathname, req)
        ? `${SIDECAR_COOKIE}=${expectedToken}; Path=/; HttpOnly; SameSite=Lax`
        : null;

    if (method === 'GET' && pathname === '/_forge_sidecar/status') {
      const endpoint = readDaemonEndpoint(env);
      if (!endpoint.ok) {
        sendJson(res, 200, {
          ok: true,
          daemonReady: false,
          port: null,
          reason: endpoint.reason,
          detail: endpoint.detail,
        });
        return;
      }
      const health = await checkDaemonHealth(endpoint.port);
      sendJson(res, 200, {
        ok: true,
        daemonReady: health.ready,
        port: endpoint.port,
        reason: health.ready ? null : 'forge daemon 未响应健康检查',
        detail: health.detail,
      });
      return;
    }

    const endpoint = readDaemonEndpoint(env);
    if (!endpoint.ok) {
      if (isApiOrAssetRequest(pathname, req)) {
        sendJson(res, 503, { error: endpoint.reason, detail: endpoint.detail });
        return;
      }
      const html = renderOfflinePage(endpoint.reason, endpoint.detail, expectedToken || reqToken, preloadJs);
      const headers: Record<string, string | string[]> = {
        'Content-Type': 'text/html; charset=utf-8',
        'Cache-Control': 'no-store',
      };
      if (setCookieHeader) headers['Set-Cookie'] = setCookieHeader;
      res.writeHead(200, headers);
      res.end(html);
      return;
    }

    const upstreamPath = buildCleanUpstreamPath(reqUrl);
    const upstreamReq = httpRequest(
      {
        hostname: BIND_HOST,
        port: endpoint.port,
        path: upstreamPath,
        method,
        headers: sanitizeUpstreamHeaders(req.headers, endpoint.port, endpoint.token),
        timeout: PROXY_TIMEOUT_MS,
      },
      (upstreamRes) => {
        const statusCode = upstreamRes.statusCode ?? 502;
        const contentType = String(upstreamRes.headers['content-type'] ?? '').toLowerCase();
        const isHtml = contentType.includes('text/html');

        if (isHtml && statusCode >= 200 && statusCode < 300) {
          const chunks: Buffer[] = [];
          upstreamRes.on('data', (chunk: Buffer) => chunks.push(chunk));
          upstreamRes.on('end', () => {
            const rawHtml = Buffer.concat(chunks).toString('utf8');
            const injectedHtml = injectIntoHtml(
              rawHtml,
              buildBridgeScript(expectedToken || reqToken, preloadJs),
            );
            const respHeaders: Record<string, string | string[]> = {};
            for (const [k, v] of Object.entries(upstreamRes.headers)) {
              if (v === undefined) continue;
              const lower = k.toLowerCase();
              if (
                lower === 'content-length' ||
                lower === 'content-encoding' ||
                lower === 'transfer-encoding' ||
                lower === 'x-frame-options' ||
                lower === 'content-security-policy' ||
                lower === 'set-cookie'
              ) {
                continue;
              }
              respHeaders[k] = v;
            }
            respHeaders['content-type'] = 'text/html; charset=utf-8';
            respHeaders['cache-control'] = 'no-store';
            if (setCookieHeader) respHeaders['set-cookie'] = setCookieHeader;
            res.writeHead(statusCode, respHeaders);
            res.end(injectedHtml);
          });
          upstreamRes.on('error', () => {
            if (!res.headersSent) {
              res.writeHead(502, { 'Content-Type': 'text/plain; charset=utf-8' });
            }
            res.end('Upstream HTML stream error');
          });
          return;
        }

        const respHeaders: Record<string, string | string[]> = {};
        for (const [k, v] of Object.entries(upstreamRes.headers)) {
          if (v === undefined) continue;
          const lower = k.toLowerCase();
          if (lower === 'x-frame-options' || lower === 'content-security-policy' || lower === 'set-cookie') {
            continue;
          }
          if (lower === 'location' && typeof v === 'string') {
            respHeaders[k] = rewriteLocationHeader(v, endpoint.port);
            continue;
          }
          respHeaders[k] = v;
        }
        if (setCookieHeader) respHeaders['set-cookie'] = setCookieHeader;

        res.writeHead(statusCode, respHeaders);
        upstreamRes.pipe(res);
      },
    );

    upstreamReq.on('timeout', () => {
      upstreamReq.destroy(new Error('Upstream request timeout'));
    });

    upstreamReq.on('error', (err) => {
      if (res.headersSent) {
        res.destroy();
        return;
      }
      if (isApiOrAssetRequest(pathname, req)) {
        sendJson(res, 503, { error: '无法连接本机 forge daemon', detail: err.message });
        return;
      }
      const html = renderOfflinePage(
        '无法连接本机 forge daemon',
        err.message,
        expectedToken || reqToken,
        preloadJs,
      );
      const headers: Record<string, string | string[]> = {
        'Content-Type': 'text/html; charset=utf-8',
        'Cache-Control': 'no-store',
      };
      if (setCookieHeader) headers['Set-Cookie'] = setCookieHeader;
      res.writeHead(200, headers);
      res.end(html);
    });

    req.on('aborted', () => {
      upstreamReq.destroy();
    });

    req.pipe(upstreamReq);
  });

  await new Promise<void>((resolveListen, rejectListen) => {
    server.once('error', rejectListen);
    server.listen(port, BIND_HOST, () => {
      server.off('error', rejectListen);
      const addr = server.address();
      listeningPort = typeof addr === 'object' && addr ? addr.port : port;
      resolveListen();
    });
  });

  const close = (): Promise<void> =>
    new Promise((resolveClose) => {
      server.close(() => resolveClose());
      server.closeAllConnections?.();
    });

  return {
    server,
    port: listeningPort,
    token: expectedToken,
    close,
  };
}

const isEntrypoint =
  typeof process.argv[1] === 'string' &&
  process.argv[1] !== '' &&
  pathToFileURL(resolve(process.argv[1])).href === import.meta.url;

if (isEntrypoint) {
  startForgeUiSidecarServer().then(
    (handle) => {
      process.stdout.write(`[forge-ui-sidecar] listening on http://${BIND_HOST}:${handle.port}\n`);
    },
    (err) => {
      process.stderr.write(
        `[forge-ui-sidecar] 启动失败: ${err instanceof Error ? err.stack ?? err.message : String(err)}\n`,
      );
      process.exit(1);
    },
  );
}
