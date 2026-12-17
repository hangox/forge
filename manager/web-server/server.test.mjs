// manager/web-server/server.test.mjs
//
// forge-web 是手写的反代 + 静态服务，正在扛生产流量，之前完全没有测试（#48 记的缺口）。
// 用 Node 内置的 test runner + assert，不引入任何依赖——跟 server.mjs 本身"零依赖"的
// 设计目标保持一致，`node --test` 就能跑，不需要先 npm install。
//
// 覆盖 #48 点名的四条：SPA 回落、路径穿越被拒、/api 与 /v1 路由正确、SSE 不被缓冲；
// 另外覆盖 team-lead 用真实服务器实测复现的两个远程可触发进程崩溃（畸形 URI 转义
// 序列、路径里的空字节），含一条真开子进程验证"进程真的没被打死"的集成测试。
// 后面这些走真实 HTTP 请求打真实 server（含一个假 backend），不是只测纯函数——
// serveStatic/proxy 的行为最终要看 http.Server 实际怎么响应，纯函数测试覆盖不到
// "响应头对不对""流是不是真的没被缓冲""进程是不是还活着"这类事。

import assert from 'node:assert/strict';
import { test } from 'node:test';
import http from 'node:http';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawn } from 'node:child_process';
import {
  createForgeWebServer,
  isProxyPath,
  resolveStaticPath,
  normalizePublicUrl,
  readWebBuildInfoLog,
  HOP_BY_HOP_HEADERS,
  stripRequestHopByHopHeaders,
  stripResponseHopByHopHeaders,
  checkAndAppendProxyBy,
  isLocalSelfLoopConfig,
} from './server.mjs';

/** 建一个临时静态根目录，放一份 index.html 和一个真实存在的资源文件，测试完自动清理。 */
function makeStaticRoot() {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'forge-web-test-'));
  fs.writeFileSync(path.join(root, 'index.html'), '<html>forge manager index</html>');
  fs.mkdirSync(path.join(root, 'assets'));
  fs.writeFileSync(path.join(root, 'assets', 'app.js'), 'console.log("real asset")');
  return root;
}

/** 起一个只回显请求信息的假 backend，端口随机分配；调用方负责在测试结束时 close()。 */
function startFakeBackend(handler) {
  const server = http.createServer(handler);
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => resolve(server));
  });
}

function get(port, urlPath, opts = {}) {
  return new Promise((resolve, reject) => {
    const req = http.request({ host: '127.0.0.1', port, path: urlPath, method: opts.method || 'GET' }, (res) => {
      const chunks = [];
      res.on('data', (c) => chunks.push(c));
      res.on('end', () => resolve({ status: res.statusCode, headers: res.headers, body: Buffer.concat(chunks).toString() }));
    });
    req.on('error', reject);
    req.end();
  });
}

/**
 * 发一个真实的 HTTP Upgrade 握手请求——用 Node `http.request()` 的内建 Upgrade 支持
 * （client 侧 `'upgrade'` 事件），不是自己拼 WS 帧字节：这条代理**完全不理解 WS 帧格式**
 * （见 `server.mjs::proxyUpgrade` 文档注释"不需要理解握手细节，纯字节转发"），测试只需要
 * 验证"HTTP Upgrade 握手 + 之后的双向字节转发"这一层，不需要真的实现一个 WS 客户端。
 * 服务端如果真的用 101 完成升级，走 `'upgrade'` 事件，拿到裸 socket；服务端如果没有真的
 * 升级（我们的代理在 backend 不可达/路径不匹配时就是这样，直接回一个非 101 的普通响应），
 * Node 按"这只是一个普通响应"处理，走 `'response'` 事件——两种情况都要能拿到，用同一个
 * Promise 统一收口。
 */
function upgradeRequest(port, urlPath) {
  return new Promise((resolve, reject) => {
    const req = http.request({
      host: '127.0.0.1',
      port,
      path: urlPath,
      headers: {
        Connection: 'Upgrade',
        Upgrade: 'websocket',
        'Sec-WebSocket-Key': 'dGhlIHNhbXBsZSBub25jZQ==',
        'Sec-WebSocket-Version': '13',
      },
    });
    req.on('upgrade', (res, socket, head) => resolve({ upgraded: true, res, socket, head }));
    req.on('response', (res) => resolve({ upgraded: false, res, socket: res.socket, head: null }));
    req.on('error', reject);
    req.end();
  });
}

/** 假 WS backend：真实完成 HTTP Upgrade 握手（回 101），握手之后把收到的任何字节原样
 * 回声——不需要真的实现 WS 帧解析，我们的代理本来就是纯字节转发，回声足够验证"字节确实
 * 双向流通"这件事。 */
function startFakeWsBackend() {
  return new Promise((resolve) => {
    const server = http.createServer((req, res) => {
      res.writeHead(400, { 'Content-Type': 'text/plain' });
      res.end('这个假 backend 只服务 upgrade 请求');
    });
    server.on('upgrade', (req, socket) => {
      socket.write('HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n');
      socket.pipe(socket); // 回声：collect 到什么就写回什么
    });
    server.listen(0, '127.0.0.1', () => resolve(server));
  });
}

// ── isProxyPath：纯函数单测 ──────────────────────────────────────────────
test('isProxyPath: /healthz、/api/*、/v1/*、/v2/* 判定为需要反代', () => {
  assert.equal(isProxyPath('/healthz'), true);
  assert.equal(isProxyPath('/api/session'), true);
  assert.equal(isProxyPath('/api/runners/run_x'), true);
  assert.equal(isProxyPath('/v1/builds'), true);
  assert.equal(isProxyPath('/v1/jobs/job_x/logs'), true);
  assert.equal(isProxyPath('/v2/runners/register'), true);
  assert.equal(isProxyPath('/v2/jobs/next'), true);
  assert.equal(isProxyPath('/v2/native-builds'), true);
});

test('isProxyPath: 其余路径（含前端路由）判定为静态', () => {
  assert.equal(isProxyPath('/'), false);
  assert.equal(isProxyPath('/runners'), false);
  assert.equal(isProxyPath('/assets/app.js'), false);
  // 前缀相似但不是这几个 API 段的路径不该被误判
  assert.equal(isProxyPath('/apiary'), false);
  assert.equal(isProxyPath('/v1x'), false);
  assert.equal(isProxyPath('/v2x'), false);
});

// ── resolveStaticPath：路径穿越防护，纯函数单测 ──────────────────────────
test('resolveStaticPath: 正常路径解析到 ROOT 下', () => {
  const r = resolveStaticPath('/app/dist', '/assets/app.js');
  assert.equal(r.ok, true);
  assert.equal(r.filePath, path.join('/app/dist', 'assets', 'app.js'));
});

test('resolveStaticPath: 根路径回落到 index.html', () => {
  const r = resolveStaticPath('/app/dist', '/');
  assert.equal(r.ok, true);
  assert.equal(r.filePath, path.join('/app/dist', 'index.html'));
});

test('resolveStaticPath: 路径穿越（../ 跳出 ROOT）必须被拒绝', () => {
  const attempts = ['/../../../etc/passwd', '/../../etc/passwd', '/assets/../../etc/passwd', '/..%2f..%2fetc%2fpasswd'];
  for (const p of attempts) {
    const r = resolveStaticPath('/app/dist', p);
    assert.equal(r.ok, false, `应该拒绝: ${p}`);
  }
});

test('resolveStaticPath: 编码后的穿越也要被拒绝（decodeURIComponent 之后再判断）', () => {
  // %2e%2e = ".." 的编码形式
  const r = resolveStaticPath('/app/dist', '/%2e%2e/%2e%2e/etc/passwd');
  assert.equal(r.ok, false);
});

// ── 崩溃复现：team-lead 起真实服务实测出来的两个远程可触发进程崩溃 ────────────
// `decodeURIComponent` 对畸形转义序列抛异常、`fs.stat` 对含空字节路径抛异常，
// 两者都是同步抛出，冒泡到 http.createServer 回调外面就是 uncaughtException，
// Node 默认行为是**整个进程退出**——不是"这次请求出错"，是"服务被一个请求打死"。
// 这四条纯函数单测必须先过，才谈得上下面"整机打了会不会真的死"那条集成测试。
test('resolveStaticPath: 畸形 URI 转义序列不能让 decodeURIComponent 抛出去，必须判非法', () => {
  // 真实撞过的输入：单独一个 %、无效的十六进制、截断的转义序列
  const malformed = ['/%', '/%ZZ', '/a%2', '/%gg', '/%'];
  for (const p of malformed) {
    assert.doesNotThrow(() => resolveStaticPath('/app/dist', p), `不该抛异常: ${p}`);
    const r = resolveStaticPath('/app/dist', p);
    assert.equal(r.ok, false, `应该判非法: ${p}`);
  }
});

test('resolveStaticPath: 空字节（%00）解码后必须被拒绝，不能流到 fs.stat 那一步', () => {
  const r = resolveStaticPath('/app/dist', '/%00');
  assert.equal(r.ok, false);
  // 混在正常路径中间的也要拦住，不是只查开头
  const r2 = resolveStaticPath('/app/dist', '/assets/app%00.js');
  assert.equal(r2.ok, false);
});

// ── 整机集成测试：真实 HTTP 请求打真实 server ────────────────────────────
test('SPA 回落: 不存在的前端路由返回 200 + index.html 内容，不是 404', async (t) => {
  const root = makeStaticRoot();
  const server = createForgeWebServer({ root, backendHost: '127.0.0.1', backendPort: 1 });
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  t.after(() => { server.close(); fs.rmSync(root, { recursive: true, force: true }); });

  const res = await get(server.address().port, '/runners/some/deep/link');
  assert.equal(res.status, 200);
  assert.match(res.body, /forge manager index/);
});

test('真实存在的静态资源正常返回，不会被 SPA 回落顶掉', async (t) => {
  const root = makeStaticRoot();
  const server = createForgeWebServer({ root, backendHost: '127.0.0.1', backendPort: 1 });
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  t.after(() => { server.close(); fs.rmSync(root, { recursive: true, force: true }); });

  const res = await get(server.address().port, '/assets/app.js');
  assert.equal(res.status, 200);
  assert.match(res.body, /real asset/);
  assert.equal(res.headers['content-type'], 'application/javascript; charset=utf-8');
});

test('.webmanifest 真实 HTTP Content-Type 必须是 application/manifest+json（非 octet-stream）', async (t) => {
  const root = makeStaticRoot();
  fs.writeFileSync(
    path.join(root, 'site.webmanifest'),
    JSON.stringify({ name: 'forge', start_url: '/', display: 'standalone' }),
  );
  const server = createForgeWebServer({ root, backendHost: '127.0.0.1', backendPort: 1 });
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  t.after(() => { server.close(); fs.rmSync(root, { recursive: true, force: true }); });

  const res = await get(server.address().port, '/site.webmanifest');
  assert.equal(res.status, 200);
  assert.equal(res.headers['content-type'], 'application/manifest+json');
  assert.deepEqual(JSON.parse(res.body), { name: 'forge', start_url: '/', display: 'standalone' });
});

test('路径穿越请求打到真实 server 上得到 400，不会读到 ROOT 外的文件', async (t) => {
  const root = makeStaticRoot();
  const server = createForgeWebServer({ root, backendHost: '127.0.0.1', backendPort: 1 });
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  t.after(() => { server.close(); fs.rmSync(root, { recursive: true, force: true }); });

  const res = await get(server.address().port, '/../../../etc/passwd');
  assert.equal(res.status, 400);
  assert.doesNotMatch(res.body, /root:/); // 确保真的没有把 /etc/passwd 内容读出来
});

// ── 真进程级复现：team-lead 是起独立 `node server.mjs` 进程、curl 打过去复现的，
// 单进程内的 createForgeWebServer 测试证明不了"进程真的没被打死"——只有真开一个
// 子进程、发完畸形请求之后再用**同一个进程**发一次正常请求，才能证明进程还活着，
// 不是"这次请求报了 400，但进程其实已经在退出路上了"这种假阳性。
test('真进程：畸形编码/空字节请求不会打死整个 forge-web 进程，后续请求照常服务', async (t) => {
  const root = makeStaticRoot();
  const child = spawn(process.execPath, [new URL('./server.mjs', import.meta.url).pathname], {
    env: { ...process.env, PORT: '0', STATIC_ROOT: root, BACKEND_HOST: '127.0.0.1', BACKEND_PORT: '1' },
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  t.after(() => { child.kill(); fs.rmSync(root, { recursive: true, force: true }); });

  // PORT=0 是随机端口，从 stdout 的启动日志里解析真实监听端口
  const port = await new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error('等待子进程打印监听端口超时')), 5000);
    child.stdout.on('data', (chunk) => {
      const m = chunk.toString().match(/listening on :(\d+)/);
      if (m) { clearTimeout(timer); resolve(Number(m[1])); }
    });
    child.on('exit', (code) => reject(new Error(`子进程启动阶段就退出了，code=${code}`)));
  });

  const before = await get(port, '/');
  assert.equal(before.status, 200);

  // 依次发送四个曾经真实打死过进程的畸形请求
  for (const p of ['/%', '/%ZZ', '/a%2', '/%00']) {
    const res = await get(port, p);
    assert.equal(res.status, 400, `畸形请求 ${p} 应该得到 400，不是把进程带崩溃`);
  }

  // 关键断言：进程还活着，且还能正常服务——这才是这条测试真正要证明的事
  assert.equal(child.exitCode, null, '子进程不应该已经退出');
  const after = await get(port, '/');
  assert.equal(after.status, 200);
  assert.match(after.body, /forge manager index/);
});

test('/api、/v1、/healthz 正确反代到后端，不落到静态文件逻辑', async (t) => {
  const root = makeStaticRoot();
  const seen = [];
  const backend = await startFakeBackend((req, res) => {
    seen.push(req.url);
    res.writeHead(200, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify({ path: req.url }));
  });
  const server = createForgeWebServer({ root, backendHost: '127.0.0.1', backendPort: backend.address().port });
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  t.after(() => { server.close(); backend.close(); fs.rmSync(root, { recursive: true, force: true }); });

  const port = server.address().port;
  const health = await get(port, '/healthz');
  const api = await get(port, '/api/session');
  const v1 = await get(port, '/v1/builds');

  assert.equal(health.status, 200);
  assert.equal(JSON.parse(health.body).path, '/healthz');
  assert.equal(JSON.parse(api.body).path, '/api/session');
  assert.equal(JSON.parse(v1.body).path, '/v1/builds');
  assert.deepEqual(seen, ['/healthz', '/api/session', '/v1/builds']);
});

test('后端不可达时反代返回 502，不是让连接悬着或者 500', async (t) => {
  const root = makeStaticRoot();
  // 故意用一个没有监听的端口
  const server = createForgeWebServer({ root, backendHost: '127.0.0.1', backendPort: 1 });
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  t.after(() => { server.close(); fs.rmSync(root, { recursive: true, force: true }); });

  const res = await get(server.address().port, '/api/session');
  assert.equal(res.status, 502);
});

test('SSE：反代不缓冲响应体——用因果关系代替时序阈值判断', async (t) => {
  const root = makeStaticRoot();

  // 不用"多少毫秒内到达"这种时序阈值（慢机器/CI 抖动下天然不确定），改成因果关系：
  // 后端写完第一片之后**卡住不动**，明确等到客户端确认"已经收到第一片"这个信号才
  // 写第二片。如果中间层把响应体缓冲住（要么攒够字节数、要么等 res.end() 才 flush），
  // 客户端永远收不到独立的第一片 data 事件、永远不会发出这个信号，后端的 await
  // 会一直挂着，最终整条测试超时失败——不依赖也不需要猜测任何具体的毫秒数，
  // 只有真的不缓冲才可能让这条测试通过。
  let resolveFirstChunkReceived;
  const firstChunkReceivedByClient = new Promise((resolve) => { resolveFirstChunkReceived = resolve; });

  const backend = await startFakeBackend(async (req, res) => {
    res.writeHead(200, { 'Content-Type': 'text/event-stream' });
    res.write('data: first\n\n');
    await firstChunkReceivedByClient;
    res.write('data: second\n\n');
    res.end();
  });
  const server = createForgeWebServer({ root, backendHost: '127.0.0.1', backendPort: backend.address().port });
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  t.after(() => { server.close(); backend.close(); fs.rmSync(root, { recursive: true, force: true }); });

  const chunks = [];
  const fullBody = await new Promise((resolve, reject) => {
    const req = http.request({ host: '127.0.0.1', port: server.address().port, path: '/api/logs' }, (res) => {
      res.once('data', () => resolveFirstChunkReceived()); // 第一片一到就发信号给后端
      res.on('data', (c) => chunks.push(c));
      res.on('end', () => resolve(Buffer.concat(chunks).toString()));
      res.on('error', reject);
    });
    req.on('error', reject);
    req.end();
  });

  // 两片都收全了（因果链走通了），且第一片确实是单独一次 data 事件收到的
  // （不是跟第二片粘在一起才一次性到——那种情况下上面的 await 也会卡住，走不到这里）。
  assert.match(fullBody, /data: first/);
  assert.match(fullBody, /data: second/);
  assert.ok(chunks.length >= 2, `不缓冲应该拆成至少 2 次 data 事件，实际 ${chunks.length} 次`);
});

// ── WS Upgrade 透传（runner↔manager 反向隧道，#54）─────────────────────────
// reviewer 提前预警过这块是这个文件里从未出现过的一类代码（手写原始 socket 级双向转发），
// 点名要求至少覆盖"握手成功后字节能双向流通"和"backend 不可达时不会挂死/不会泄漏 socket"
// 这两条，且"没报错"不能替代"真的断言了连接状态"——下面几条测试照这个标准写，不是只测
// "调用没抛异常"。

test('WS upgrade: 握手成功后，字节能通过代理双向流通（client 写的东西 backend 能收到，backend 回的东西 client 能收到）', async (t) => {
  const root = makeStaticRoot();
  const backend = await startFakeWsBackend();
  const server = createForgeWebServer({ root, backendHost: '127.0.0.1', backendPort: backend.address().port });
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  t.after(() => { server.close(); backend.close(); fs.rmSync(root, { recursive: true, force: true }); });

  const { upgraded, res, socket } = await upgradeRequest(server.address().port, '/v1/runners/run_x/tunnel');
  assert.equal(upgraded, true, '假 backend 真的回了 101，client 侧应该走 upgrade 事件而不是 response 事件');
  assert.equal(res.statusCode, 101);

  const echoed = await new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error('5 秒内没有收到回声——字节没有真的双向流通')), 5000);
    socket.once('data', (chunk) => { clearTimeout(timer); resolve(chunk.toString()); });
    socket.write('hello through the ws proxy');
  });
  assert.equal(echoed, 'hello through the ws proxy', '代理应该原样转发字节，不改写/不丢/不重复');

  socket.destroy();
});

test('WS upgrade: backend 不可达时，client 收到 502 而不是被晾着，且服务端连接确实被清理掉（不是只没报错）', async (t) => {
  const root = makeStaticRoot();
  // 故意用一个没有监听的端口——跟"后端不可达时反代返回 502"那条普通请求测试同一个手法。
  const server = createForgeWebServer({ root, backendHost: '127.0.0.1', backendPort: 1 });
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  t.after(() => { server.close(); fs.rmSync(root, { recursive: true, force: true }); });

  const { upgraded, res } = await upgradeRequest(server.address().port, '/v1/runners/run_x/tunnel');
  assert.equal(upgraded, false, 'backend 连不上，代理应该回一个普通的失败响应，不是假装升级成功');
  assert.equal(res.statusCode, 502);

  // 【reviewer 特别要求的那条】不能只看"请求返回了 502"就认为万事大吉——真正要证明的是
  // 服务端那条连接确实被清理掉了，不是留着一个半死不活的 socket。用 server.getConnections()
  // 轮询到 0，而不是假设"响应到了就等于连接关了"（HTTP keep-alive 场景下这两者不是一回事，
  // 这里虽然我们主动 end() 了，但"真的断言状态"这条要求不能因为看起来大概率没问题就跳过）。
  await new Promise((resolve, reject) => {
    const deadline = Date.now() + 3000;
    const check = () => {
      server.getConnections((err, count) => {
        if (err) return reject(err);
        if (count === 0) return resolve();
        if (Date.now() > deadline) return reject(new Error(`3 秒内服务端连接数没有降到 0（当前 ${count}）——backend 不可达时的 socket 没有被正确清理`));
        setTimeout(check, 50);
      });
    };
    check();
  });
});

test('WS upgrade: 请求路径不在代理范围内（不是 /v1/*、/api/*）时回 404 并关闭连接，不是什么都不做导致悬挂', async (t) => {
  const root = makeStaticRoot();
  const server = createForgeWebServer({ root, backendHost: '127.0.0.1', backendPort: 1 });
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  t.after(() => { server.close(); fs.rmSync(root, { recursive: true, force: true }); });

  const { upgraded, res } = await upgradeRequest(server.address().port, '/some/frontend/route');
  assert.equal(upgraded, false);
  assert.equal(res.statusCode, 404);
});

test('WS upgrade: 半关闭——client 端结束写入之后，backend 仍然能继续发数据，client 仍然收得到（不是一端 FIN 就把两边都强行摧毁）', async (t) => {
  const root = makeStaticRoot();

  // 这次假 backend 不是简单回声：等 client 那一侧真的写完（收到 'end'，即 client 发了
  // FIN）之后，backend 侧再补发一段数据、然后才关闭——如果代理在 client 半关闭那一刻就
  // 把 backend 那头也 destroy() 掉，这段"迟到"的数据永远发不出去/发出去也传不到 client，
  // 下面的 await 会一直卡住，最终测试超时失败。
  const backend = await new Promise((resolve) => {
    const s = http.createServer();
    s.on('upgrade', (req, socket) => {
      socket.write('HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n');
      socket.on('data', () => {}); // 消费掉 client 发来的字节，不需要回声
      socket.on('end', () => {
        socket.end('sent-after-client-half-closed');
      });
    });
    s.listen(0, '127.0.0.1', () => resolve(s));
  });

  const server = createForgeWebServer({ root, backendHost: '127.0.0.1', backendPort: backend.address().port });
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  t.after(() => { server.close(); backend.close(); fs.rmSync(root, { recursive: true, force: true }); });

  const { socket } = await upgradeRequest(server.address().port, '/v1/runners/run_x/tunnel');

  const afterHalfClose = await new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error('client 半关闭之后，backend 补发的数据 5 秒内没有送达——半关闭语义可能被代理破坏了')), 5000);
    const chunks = [];
    socket.on('data', (c) => chunks.push(c));
    socket.on('end', () => { clearTimeout(timer); resolve(Buffer.concat(chunks).toString()); });
    socket.end('client-done-writing'); // client 主动半关闭（只关写端，不是 destroy）
  });

  assert.equal(afterHalfClose, 'sent-after-client-half-closed');
});

// ─────────────────────────────────────────────────────────────────────────
// docs/design/24 §七：`/install.sh` 与 `/install.ps1` 是"不参与 SPA 回落的保留精确路径"。
//
// 【这组测试要防的具体事故】安装脚本一旦被误删/改名/构建时忘了生成，原来的 SPA 回落规则会
// 给它 **200 + 一份 index.html**。人拿到的是一条 `curl ... | bash`（PowerShell 侧是下载到
// 临时文件再执行）成功返回 200 的响应，然后 bash / PowerShell 去执行 HTML —— 症状是几行
// 语法错，不是"这个 URL 不存在"，没人会往静态资源没打进去上想。所以"必须真实 404"这一条
// 要对着真服务器验，不能只测纯函数。
//
// 🔴 四条一组，缺一条就等于没验（§㉸：只验它该做的那一半，一个更笨的实现也能通过）：
//   ① 缺失时 404              ← "把所有 /install.* 都无条件 404" 这个**错误实现**能通过
//   ② 存在时 200 + 真内容      ← 只有这条能排除上面那个笨实现
//   ③ 前端深链接仍然回落 200    ← 反向哨兵：证明改动没有把 SPA 回落整个改掉（那会破坏生产上
//                               所有直接访问 /runners、/jobs/xxx 的书签）
//   ④ 近似路径不被误伤         ← 证明判据是"精确路径"而不是"以 .sh / .ps1 结尾"这种按形态判断
//
// 【为什么用表驱动而不是给 ps1 复制一份】两个入口防的是同一件事，四组断言必须逐条对称。
// 复制粘贴的写法，将来只改其中一份（比如给 ps1 补了防护却忘了 sh）在 diff 里**看不出来**；
// 表驱动则一眼能看出它俩共用同一条规则（§67：同一个动作有 N 个调用点时，
// "它们之间有没有不一样的"比"每一处都对吗"机械得多，也不依赖审查者的水平）。
// 🔴 但表驱动必须**每个入口各生成一个独立的 test()**，不能在同一个 test() 里 for 循环——
// 那样第一个入口失败会把第二个挡在后面，于是"ps1 这一路到底有没有防护"这个问题**根本
// 不会被问到**，而输出（红）和真的测过了**同形**（§107：被上游断言截住 / mutation 红了
// 但红在别的断言上）。分叉成独立测试之后，"sh 红、ps1 绿"这种读数才拿得到。
// ─────────────────────────────────────────────────────────────────────────

/**
 * 参与"不回落"这条规则的保留入口。两个都是**要被当脚本执行**的路径——这正是它们不能
 * 拿一份 HTML 顶替的原因，也是这条规则存在的全部理由。
 *
 * 断言用的内容标记（`real install script`）两边一致，是为了让"这个响应体确实是脚本本体、
 * 不是 index.html"这条断言逐字相同。真实的 `install.ps1` 产物会带 UTF-8 BOM（否则 PS 5.1
 * 会把中文按 ANSI 读），但那属于构建产物的形态，不是这条**路由规则**要管的事，fixture 里
 * 不复制。
 */
const RESERVED_SCRIPT_ENTRIES = [
  {
    file: 'install.sh',
    url: '/install.sh',
    // 两类"近似但不在保留表里"的路径。**它们各自对应一种不同的错误实现，所以各自独立成一条测试**：
    //   · 前缀近似   —— 抓 "按前缀 / 按 includes 判断" 的实现（它会把 /install.shx 也算成保留）
    //   · 后缀同形   —— 抓 "按 .sh / .ps1 后缀判断" 的实现
    // 🔴 后缀那一条是 reviewer 2026-09-15 收尾复核实测出来的缺口：**不补它**，把保留判定换成
    //    `decoded.endsWith('.sh') || decoded.endsWith('.ps1')` 时**全部 28 条测试仍然全绿**
    //    （因为 /install.shx 与 /install.ps1x 都不以 .sh/.ps1 结尾，前缀近似那条抓不到后缀式实现）。
    //    ⇒ 这正是本仓库反复点名的形状：**测试自己注释里说要防的那件事，实际没被任何断言防住。**
    nearMisses: [
      { kind: '前缀近似', path: '/install.shx' },
      { kind: '后缀同形', path: '/legacy.sh' },
    ],
    body: '#!/usr/bin/env bash\necho "real install script"\n',
  },
  {
    file: 'install.ps1',
    url: '/install.ps1',
    nearMisses: [
      { kind: '前缀近似', path: '/install.ps1x' },
      { kind: '后缀同形', path: '/legacy.ps1' },
    ],
    body: '# real install script\r\nWrite-Output "real install script"\r\n',
  },
];

/** 同一个假 dist，可选放哪些安装脚本——"故意不含安装脚本的 dist fixture"（§十）。 */
function makeDistFixture({ withScripts = [] } = {}) {
  const root = makeStaticRoot();
  for (const entry of withScripts) {
    fs.writeFileSync(path.join(root, entry.file), entry.body);
  }
  return root;
}

async function withWebServer(root, t) {
  const server = createForgeWebServer({ root, backendHost: '127.0.0.1', backendPort: 1 });
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  t.after(() => {
    server.close();
    fs.rmSync(root, { recursive: true, force: true });
  });
  return server;
}

// ③ 深链接哨兵**是入口无关的**（同一条断言、同一个输入，两个入口都落在同一条 SPA 回落
// 代码上），所以只写一条，不跟着表重复两遍——重复覆盖不是加固（§㊸ 的判据：它探的不是
// 这个调用点的新维度）。真正入口相关的那一条是 ④「近似路径」。
test('保留路径只影响列出的那几个精确路径：前端深链接仍然回落 index.html + 200（反向哨兵）', async (t) => {
  const root = makeDistFixture();
  const server = await withWebServer(root, t);

  for (const p of ['/runners', '/jobs/job_abc', '/relays/']) {
    const res = await get(server.address().port, p);
    assert.equal(res.status, 200, `${p} 应该走 SPA 回落`);
    assert.match(res.body, /forge manager index/, `${p} 的回落内容应该是 index.html`);
  }
});

for (const entry of RESERVED_SCRIPT_ENTRIES) {
  test(`保留路径：dist 里没有 ${entry.file} 时，请求它必须真实 404（不能被 SPA 回落伪装成 200 + index.html）`, async (t) => {
    const root = makeDistFixture();
    // 原始事实：fixture 里确实没有这个文件——少了这一步，"忘了放文件"和"文件在但读不到"
    // 会让这条测试在错误的条件下得出正确的结论。
    assert.equal(fs.existsSync(path.join(root, entry.file)), false);
    const server = await withWebServer(root, t);

    const res = await get(server.address().port, entry.url);
    assert.equal(res.status, 404);
    assert.doesNotMatch(res.body, /forge manager index/, '404 的响应体绝不能是一份 index.html');
    assert.doesNotMatch(
      res.headers['content-type'] || '',
      /text\/html/,
      '内容类型不能是 HTML（否则 bash / PowerShell 会去执行一份 HTML）',
    );
  });

  test(`保留路径：${entry.file} 真实存在时照常 200 并给出脚本本体（排除"无条件 404"这个笨实现）`, async (t) => {
    const root = makeDistFixture({ withScripts: [entry] });
    assert.equal(fs.existsSync(path.join(root, entry.file)), true);
    const server = await withWebServer(root, t);

    const res = await get(server.address().port, entry.url);
    assert.equal(res.status, 200);
    assert.match(res.body, /real install script/);
    assert.doesNotMatch(res.body, /forge manager index/, '不能被 index.html 顶掉');
  });

  // 两类近似路径**各自一条独立测试**：合在一条里的话，前缀式错误实现先红会把后缀式那条挡在后面，
  // 于是"后缀式实现到底有没有被拦住"这个问题**根本不会被问到**，而输出（红）与真的测过了同形（§107）。
  for (const nm of entry.nearMisses) {
    test(`保留路径的判据是精确路径，不是按${nm.kind}判断：${nm.path} 仍走 SPA 回落（${nm.kind}式错误实现的反证）`, async (t) => {
      const root = makeDistFixture();
      const server = await withWebServer(root, t);

      const res = await get(server.address().port, nm.path);
      assert.equal(res.status, 200, `${nm.path} 不在保留表里，应该正常回落（回 404 就说明判据退化成按${nm.kind}判断了）`);
      assert.match(res.body, /forge manager index/);
    });
  }

  test(`resolveStaticPath：${entry.url} 给出 fallbackPath:null（显式"没有回落这回事"，不是字段缺失）`, () => {
    const root = '/tmp/whatever-root';
    const reserved = resolveStaticPath(root, entry.url);
    assert.equal(reserved.ok, true);
    assert.equal(reserved.fallbackPath, null);
    assert.equal(reserved.filePath, path.join(root, entry.file));

    // 带查询串的（人会加 ?v= 防缓存）同样按保留路径处理——查询串在解码前就被剥掉了。
    assert.equal(resolveStaticPath(root, `${entry.url}?v=2`).fallbackPath, null);

    // 普通前端路由仍然拿到回落路径。
    assert.equal(resolveStaticPath(root, '/runners').fallbackPath, path.join(root, 'index.html'));

    // 穿越写法不许借道保留路径读到 ROOT 外的文件。
    assert.equal(resolveStaticPath(root, `/../${entry.file}`).ok, false);
  });
}

// ── /install.sh 与 /install.ps1：响应时把**部署配置的**公开地址填进占位符 ─────────────
// 守的是本次改动的承重结构：默认地址不再写死成某一个生产域名，而是由**部署这台 manager 的人**
// 通过环境变量 `FORGE_PUBLIC_URL` 配置自己的公开地址（2026-09-17 从"读请求 Host"换成这个机制，
// 原因见 server.mjs 里 MANAGER_URL_PLACEHOLDER 那段注释）。
//
// 🔴 这一节里最重要的是两条**反向哨兵**（"换 Host 头 ⇒ 响应逐字节不变"）：上一版实现读
//    req.headers.host，那两条会直接失败。⇒ 它们守的是"不读请求"这件事本身，
//    而不是"读了一个被校验过的请求"——这是本机制与上一版的唯一实质差别，必须被测试钉住。
const PLACEHOLDER = '__FORGE_MANAGER_URL_DEFAULT__';
const PUBLIC_URL = 'https://forge.example.com';

/** 造一个只含两个安装脚本的 root（与真实产物同形：ps1 带 UTF-8 BOM、参数行带缩进）。 */
function makeInstallerRoot() {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'forge-web-inst-'));
  fs.writeFileSync(path.join(root, 'index.html'), `<html>forge manager index ${PLACEHOLDER}</html>`);
  fs.writeFileSync(
    path.join(root, 'install.sh'),
    `#!/usr/bin/env bash\nMANAGER_URL="\${FORGE_MANAGER_URL:-${PLACEHOLDER}}"\nMANAGER_URL="\${MANAGER_URL%/}"\necho 装好了\n`,
  );
  fs.writeFileSync(
    path.join(root, 'install.ps1'),
    Buffer.concat([
      Buffer.from([0xef, 0xbb, 0xbf]),
      Buffer.from(`#Requires -Version 5.1\n    [string]$ManagerUrl = '${PLACEHOLDER}',\nWrite-Host "装好了"\n`, 'utf8'),
    ]),
  );
  return root;
}

/** 与 `get()` 同形，但可以显式指定请求头（`get()` 不允许覆盖它们）。 */
function getWithHeaders(port, urlPath, headers) {
  return new Promise((resolve, reject) => {
    const req = http.request(
      { host: '127.0.0.1', port, path: urlPath, method: 'GET', headers },
      (res) => {
        const chunks = [];
        res.on('data', (c) => chunks.push(c));
        res.on('end', () => resolve({ status: res.statusCode, headers: res.headers, buf: Buffer.concat(chunks) }));
      },
    );
    req.on('error', reject);
    req.end();
  });
}

/** 起一个带安装脚本的 server；`publicUrl` 就是要传给 createForgeWebServer 的那个配置值。 */
async function withInstallerServer(t, publicUrl, fn) {
  const root = makeInstallerRoot();
  const server = createForgeWebServer({ root, backendHost: '127.0.0.1', backendPort: 1, publicUrl });
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  t.after(() => { server.close(); fs.rmSync(root, { recursive: true, force: true }); });
  return fn(server.address().port, root);
}

/** 把 console.error 收起来交给断言用（服务端"响了没有"本身也是被测行为的一部分）。 */
async function captureStderr(fn) {
  const orig = console.error;
  const lines = [];
  console.error = (...args) => { lines.push(args.map((a) => String(a)).join(' ')); };
  try {
    return await fn(lines);
  } finally {
    console.error = orig;
  }
}

test('normalizePublicUrl: 接受合法值，去掉尾部斜杠', () => {
  assert.equal(normalizePublicUrl('https://forge.example.com'), 'https://forge.example.com');
  assert.equal(normalizePublicUrl('https://forge.example.com/'), 'https://forge.example.com');
  assert.equal(normalizePublicUrl('https://forge.example.com///'), 'https://forge.example.com');
  assert.equal(normalizePublicUrl('http://127.0.0.1:8788'), 'http://127.0.0.1:8788');
  assert.equal(normalizePublicUrl('https://[::1]:8443'), 'https://[::1]:8443');
  assert.equal(normalizePublicUrl('  https://forge.example.com  '), 'https://forge.example.com');
  assert.equal(normalizePublicUrl('https://forge.example.com/forge'), 'https://forge.example.com/forge');
});

test('normalizePublicUrl: 空值/非法值一律 null（下游按"未配置"处理，不回退到任何默认域名）', () => {
  for (const bad of [
    undefined, null, '', '   ', 'not a url', 'ftp://forge.example.com',
    // 🔴 下面这些才是这条字符白名单存在的理由：它们落在 shell 的 `${VAR:-…}` 与
    //    PowerShell 的单引号字符串里，能逃出引号边界 ⇒ 后面被 bash / iex 执行的那一端
    //    就变成执行任意命令。**值的来源已经不可信性更低（部署配置），但挡掉它们是零成本的。**
    "https://evil'; rm -rf / #", 'https://a}b', 'https://x$y', 'https://x`y', 'https://a b',
    'https://a\\b', 'https://a\nb', 'https://a"b', 'https://a<b', 'https://a>b', 'https://a|b',
    'https://a;b', 'https://a&b', 'HTTPS://FORGE.EXAMPLE.COM',  // 大写 scheme ⇒ 客户端字面匹配不上，拒
    'https://' , 'https://' + 'x'.repeat(300),
  ]) {
    assert.equal(normalizePublicUrl(bad), null, `应当拒绝: ${JSON.stringify(bad)}`);
  }
});

test('readWebBuildInfoLog: 文件存在且合法 ⇒ 打出一行可 grep 的版本日志', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'forge-web-buildinfo-'));
  fs.writeFileSync(path.join(root, 'build-info.json'), JSON.stringify({ version: '0.14.1', commit: 'a1b2c3d' }));
  assert.equal(readWebBuildInfoLog(root), '[forge-web] build: version=0.14.1 commit=a1b2c3d');
});

test('readWebBuildInfoLog: 文件不存在 ⇒ 明确告警，不是抛异常或静默返回空串', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'forge-web-buildinfo-'));
  assert.match(readWebBuildInfoLog(root), /⚠️ 缺 build-info\.json/);
});

test('readWebBuildInfoLog: 文件内容不是合法 JSON ⇒ 明确告警，不是让 JSON.parse 的异常冒泡出去', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'forge-web-buildinfo-'));
  fs.writeFileSync(path.join(root, 'build-info.json'), 'not json');
  assert.match(readWebBuildInfoLog(root), /不是合法 JSON/);
});

test('readWebBuildInfoLog: 缺 version/commit 字段 ⇒ 明确告警，不是打印 "version=undefined"', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'forge-web-buildinfo-'));
  fs.writeFileSync(path.join(root, 'build-info.json'), JSON.stringify({ version: '0.14.1' }));
  const line = readWebBuildInfoLog(root);
  assert.match(line, /缺 version\/commit 字段/);
  assert.doesNotMatch(line, /undefined/);
});

test('/install.sh: 把配置的公开地址填进占位符，响应里不残留占位符', async (t) => {
  await withInstallerServer(t, PUBLIC_URL, async (port) => {
    const res = await getWithHeaders(port, '/install.sh', {});
    assert.equal(res.status, 200);
    const body = res.buf.toString('utf8');
    assert.match(body, /MANAGER_URL="\$\{FORGE_MANAGER_URL:-https:\/\/forge\.example\.com\}"/);
    assert.equal(body.includes(PLACEHOLDER), false, '响应里不该残留占位符');
    assert.equal(Number(res.headers['content-length']), res.buf.length, 'Content-Length 必须等于替换后的字节数');
  });
});

test('🔴 反向哨兵：换任何 Host 头，响应必须【逐字节相同】——证明它不读请求', async (t) => {
  await withInstallerServer(t, PUBLIC_URL, async (port) => {
    const a = await getWithHeaders(port, '/install.sh', { Host: 'attacker.example' });
    const b = await getWithHeaders(port, '/install.sh', { Host: 'forge.example.com' });
    const c = await getWithHeaders(port, '/install.sh', {});
    assert.equal(a.buf.equals(b.buf), true, '同一份配置下，响应不能随 Host 头变化');
    assert.equal(a.buf.equals(c.buf), true, 'Host 缺失与否也不能影响响应');
    assert.match(a.buf.toString('utf8'), /FORGE_MANAGER_URL:-https:\/\/forge\.example\.com\}/);
    assert.equal(a.buf.toString('utf8').includes('attacker.example'), false);
  });
});

test('🔴 反向哨兵（补盲区）：代理转发头同样一个都不读——X-Forwarded-Host / Proto / Forwarded / X-Real-IP', async (t) => {
  // 【为什么单列一条】上面那条只发 `Host`。它抓得住"又回去读 Host 了"这个回归，
  // **抓不住"改成读 X-Forwarded-Host 了"**——而那恰恰是这类实现最容易走的下一步
  // （生产上前面挂着 Caddy，`Host` 可能被改写，"那就信任反代给的头吧"听起来非常合理，
  // 而那等于把信任交给任何能发请求的人）。⇒ 这条把那几个头一次性全发过去，
  // 要求响应与"什么都不发"逐字节相同。（2026-09-17 自查时发现上面那条的盲区后补的。）
  await withInstallerServer(t, PUBLIC_URL, async (port) => {
    const base = await getWithHeaders(port, '/install.sh', {});
    for (const hdrs of [
      { 'X-Forwarded-Host': 'attacker.example' },
      { 'X-Forwarded-Host': 'attacker.example', 'X-Forwarded-Proto': 'http' },
      { Forwarded: 'host=attacker.example;proto=http' },
      { 'X-Real-IP': '10.0.0.1' },
      { 'X-Forwarded-Host': 'attacker.example', Host: 'forge.example.com' },
    ]) {
      const r = await getWithHeaders(port, '/install.sh', hdrs);
      assert.equal(r.buf.equals(base.buf), true,
        `转发头 ${JSON.stringify(hdrs)} 不得影响响应（一旦它影响了，就等于把"地址由谁决定"交给了请求方）`);
      assert.equal(r.buf.toString('utf8').includes('attacker.example'), false);
    }
    // 同族的第三条路：**query string**。上面两条测的是"头部"，而"让地址随请求变"还有一类写法是
    // 读 `req.url` 里的查询参数（`?manager=…`）。实现里没有这条，但哨兵要能拦住它出现。
    for (const p of ['/install.sh?manager=https://attacker.example', '/install.sh?manager=attacker.example&x=1']) {
      const r = await getWithHeaders(port, p, {});
      assert.equal(r.status, 200);
      assert.equal(r.buf.equals(base.buf), true, `查询串 ${p} 不得影响响应体`);
      assert.equal(r.buf.toString('utf8').includes('attacker.example'), false);
    }
  });
});

test('🔴 反向哨兵：畸形/恶意 Host 也逐字节不影响响应（不是"被校验挡住了"，是"根本没读"）', async (t) => {
  await withInstallerServer(t, PUBLIC_URL, async (port, root) => {
    const onDiskSh = fs.readFileSync(path.join(root, 'install.sh'));
    const expected = Buffer.from(onDiskSh.toString('latin1').split(PLACEHOLDER).join(PUBLIC_URL), 'latin1');
    for (const evil of ["evil'; rm -rf / #", 'a}b', 'x$y', 'x`y', 'a b', 'host:99999']) {
      const sh = await getWithHeaders(port, '/install.sh', { Host: evil });
      assert.equal(sh.status, 200, `仍应正常返回（不是 500）: ${evil}`);
      assert.equal(sh.buf.equals(expected), true,
        `Host=${JSON.stringify(evil)} 时响应必须与"只按配置替换"的结果逐字节相同`);
      // 两件事要分开：① 恶意 Host 没被填进去；② 配置的地址照常填进去了（否则"什么都不过滤"
      // 的笨实现也能过第一条断言）。
      assert.equal(sh.buf.toString('utf8').includes(evil), false);
      assert.equal(sh.buf.toString('utf8').includes(PUBLIC_URL), true);
    }
  });
});

test('/install.ps1: BOM 与其余字节逐字节不变，只有占位符那一处被替换', async (t) => {
  await withInstallerServer(t, PUBLIC_URL, async (port, root) => {
    const res = await getWithHeaders(port, '/install.ps1', { Host: 'anything.example' });
    assert.equal(res.status, 200);
    // ① BOM 必须还在偏移 0（ps1 侧没有 BOM 会让 Windows PowerShell 5.1 按 ANSI 码页解码）
    assert.equal(res.buf[0], 0xef);
    assert.equal(res.buf[1], 0xbb);
    assert.equal(res.buf[2], 0xbf);
    // ② 期望值 = 对磁盘上那份做同一处替换（**逐字节**比对，不是"看起来对"）
    const onDisk = fs.readFileSync(path.join(root, 'install.ps1'));
    const expected = Buffer.from(onDisk.toString('latin1').split(PLACEHOLDER).join(PUBLIC_URL), 'latin1');
    assert.equal(res.buf.equals(expected), true, '响应体必须与「磁盘内容做同一处替换」逐字节相同');
    assert.match(res.buf.toString('utf8'), /\[string\]\$ManagerUrl = 'https:\/\/forge\.example\.com',/);
    assert.equal(Number(res.headers['content-length']), res.buf.length);
  });
});

test('🔴 未配置 FORGE_PUBLIC_URL：不替换、原样发占位符，且服务端【真的响了】', async (t) => {
  await withInstallerServer(t, null, async (port, root) => {
    const onDiskSh = fs.readFileSync(path.join(root, 'install.sh'));
    const onDiskPs1 = fs.readFileSync(path.join(root, 'install.ps1'));
    await captureStderr(async (lines) => {
      const sh = await getWithHeaders(port, '/install.sh', { Host: 'forge.example.com' });
      assert.equal(sh.status, 200, '不是 500——文件本身没坏，坏的是配置');
      assert.equal(sh.buf.equals(onDiskSh), true, '必须原样返回（含占位符）');
      const ps1 = await getWithHeaders(port, '/install.ps1', { Host: 'forge.example.com' });
      assert.equal(ps1.buf.equals(onDiskPs1), true);
      assert.equal(ps1.buf.toString('latin1').includes(PLACEHOLDER), true, '占位符必须还在（客户端会据此响亮报错）');
      // 日志断言：这一条把"静默地少了个默认地址"变成"部署时能看见的一件事"。
      assert.equal(lines.some((l) => l.includes('未配置 FORGE_PUBLIC_URL')), true,
        `期望有一条明确的"未配置"日志，实际收到: ${JSON.stringify(lines)}`);
    });
  });
});

test('FORGE_PUBLIC_URL 配置非法（能逃出引号的字符）⇒ 按【未配置】处理，且不是静默的', async (t) => {
  await captureStderr(async (lines) => {
    await withInstallerServer(t, "https://evil'; rm -rf / #", async (port, root) => {
      const onDiskSh = fs.readFileSync(path.join(root, 'install.sh'));
      const res = await getWithHeaders(port, '/install.sh', {});
      assert.equal(res.buf.equals(onDiskSh), true, '非法配置必须完全不生效（不能把那串字符填进脚本）');
      assert.equal(lines.some((l) => l.includes('配置非法')), true,
        `期望有一条明确的"配置非法"日志，实际收到: ${JSON.stringify(lines)}`);
    });
  });
});

test('替换只作用于那两个保留路径：别的静态资源里出现占位符也**不**替换', async (t) => {
  await withInstallerServer(t, PUBLIC_URL, async (port) => {
    const res = await getWithHeaders(port, '/index.html', {});
    assert.equal(res.status, 200);
    assert.equal(res.buf.toString('utf8').includes(PLACEHOLDER), true, 'index.html 不属于保留路径，必须原样返回');
  });
});

test('产物里没有占位符时不崩、原样返回，并记一行日志（构建脚本改坏的那种情况）', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'forge-web-noph-'));
  fs.writeFileSync(path.join(root, 'install.sh'), '#!/usr/bin/env bash\necho 没有占位符\n');
  const server = createForgeWebServer({ root, backendHost: '127.0.0.1', backendPort: 1, publicUrl: PUBLIC_URL });
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  t.after(() => { server.close(); fs.rmSync(root, { recursive: true, force: true }); });
  await captureStderr(async (lines) => {
    const res = await getWithHeaders(server.address().port, '/install.sh', {});
    assert.equal(res.status, 200);
    assert.equal(res.buf.toString('utf8'), '#!/usr/bin/env bash\necho 没有占位符\n');
    assert.equal(lines.some((l) => l.includes('产物里没有')), true,
      `期望有一条明确的"产物里没有占位符"日志，实际收到: ${JSON.stringify(lines)}`);
  });
});

test('反代不使用陈旧 keep-alive 连接：上游极短 keepAliveTimeout 下连续 PUT 续租不返回 502', async (t) => {
  const root = makeStaticRoot();
  let reqCount = 0;
  const backend = await startFakeBackend((req, res) => {
    reqCount += 1;
    res.writeHead(200, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify({ ok: true, count: reqCount }));
  });
  backend.keepAliveTimeout = 20;
  const server = createForgeWebServer({ root, backendHost: '127.0.0.1', backendPort: backend.address().port });
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  t.after(() => { server.close(); backend.close(); fs.rmSync(root, { recursive: true, force: true }); });

  const port = server.address().port;
  const first = await get(port, '/v1/builds/job_ka/lease', { method: 'PUT' });
  assert.equal(first.status, 200);
  // 超过上游 20ms keepAliveTimeout，若反代复用陈旧 socket 会撞上 ECONNRESET -> 502。
  await new Promise((r) => setTimeout(r, 45));
  const second = await get(port, '/v1/builds/job_ka/lease', { method: 'PUT' });
  assert.equal(second.status, 200);
  assert.equal(reqCount, 2);
});

test('上游主动重置连接时返回 502 并记录错误日志', async (t) => {
  const root = makeStaticRoot();
  const backend = await startFakeBackend((req) => {
    req.socket.destroy();
  });
  const server = createForgeWebServer({ root, backendHost: '127.0.0.1', backendPort: backend.address().port });
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  t.after(() => { server.close(); backend.close(); fs.rmSync(root, { recursive: true, force: true }); });

  await captureStderr(async (lines) => {
    const res = await get(server.address().port, '/v1/builds/job_reset/lease', { method: 'PUT' });
    assert.equal(res.status, 502);
    assert.match(res.body, /^bad gateway:/);
    assert.equal(
      lines.some((l) => l.includes('[forge-web] upstream error') && l.includes('PUT') && l.includes('/v1/builds/job_reset/lease')),
      true,
      `期望记录包含方法与路径的 upstream error 日志，实际收到: ${JSON.stringify(lines)}`,
    );
  });
});

test('响应头已发出后上游中途断连：不触发 ERR_HTTP_HEADERS_SENT 崩溃且后续请求正常', async (t) => {
  const root = makeStaticRoot();
  let mode = 'drop-mid-stream';
  const backend = await startFakeBackend((req, res) => {
    if (mode === 'drop-mid-stream') {
      res.writeHead(200, { 'Content-Type': 'text/event-stream' });
      res.write('data: partial\n\n');
      setTimeout(() => req.socket.destroy(), 15);
      return;
    }
    res.writeHead(200, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify({ ok: true }));
  });
  const server = createForgeWebServer({ root, backendHost: '127.0.0.1', backendPort: backend.address().port });
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  t.after(() => { server.close(); backend.close(); fs.rmSync(root, { recursive: true, force: true }); });

  const port = server.address().port;
  await new Promise((resolve) => {
    const req = http.request({ host: '127.0.0.1', port, path: '/api/jobs/job_sse/logs', method: 'GET' }, (res) => {
      res.on('data', () => {});
      res.on('end', resolve);
      res.on('aborted', resolve);
      res.on('error', resolve);
    });
    req.on('error', resolve);
    req.end();
  });

  mode = 'ok';
  const ok = await get(port, '/healthz');
  assert.equal(ok.status, 200);
  assert.match(ok.body, /"ok":true/);
});

// ── TIME_WAIT 风暴根治：连接复用、非对称 hop-by-hop 清洗、reusedSocket 安全重试、防环熔断（T1–T5）──

test('stripRequestHopByHopHeaders / stripResponseHopByHopHeaders: 非对称清洗与诱导删头免疫', () => {
  assert.equal(HOP_BY_HOP_HEADERS.size, 9);

  // 请求侧：仅剥固定 9 个 hop-by-hop 头，绝不解析客户端 Connection 动态 token
  const reqOut = stripRequestHopByHopHeaders({
    connection: 'close, origin, authorization, x-forge-runner-revision, x-custom-client',
    'keep-alive': 'timeout=5',
    'proxy-connection': 'keep-alive',
    'proxy-authenticate': 'Basic',
    'proxy-authorization': 'Basic abc',
    te: 'trailers',
    trailer: 'Expires',
    'transfer-encoding': 'chunked',
    upgrade: 'websocket',
    origin: 'https://forge.example.com',
    authorization: 'Bearer tok',
    'x-forge-runner-revision': '5',
    'x-custom-client': 'keep-me',
  });
  for (const h of HOP_BY_HOP_HEADERS) {
    assert.equal(reqOut[h], undefined, `固定 hop-by-hop 头应被剥离: ${h}`);
  }
  assert.equal(reqOut.origin, 'https://forge.example.com');
  assert.equal(reqOut.authorization, 'Bearer tok');
  assert.equal(reqOut['x-forge-runner-revision'], '5');
  assert.equal(reqOut['x-custom-client'], 'keep-me');

  // 响应侧：剥固定集 + 上游 Connection 动态声明的自定义 hop-by-hop 头
  const resOut = stripResponseHopByHopHeaders({
    Connection: 'keep-alive, X-Upstream-Hop, x-another-hop',
    'Keep-Alive': 'timeout=65',
    'Transfer-Encoding': 'chunked',
    'X-Upstream-Hop': 'drop-me',
    'x-another-hop': 'drop-me-too',
    'content-type': 'application/json',
    'x-end-to-end': 'stay',
  });
  assert.equal(resOut.Connection, undefined);
  assert.equal(resOut['Keep-Alive'], undefined);
  assert.equal(resOut['Transfer-Encoding'], undefined);
  assert.equal(resOut['X-Upstream-Hop'], undefined);
  assert.equal(resOut['x-another-hop'], undefined);
  assert.equal(resOut['content-type'], 'application/json');
  assert.equal(resOut['x-end-to-end'], 'stay');
});

test('checkAndAppendProxyBy / isLocalSelfLoopConfig: 反环与跳数上限纯函数校验', () => {
  const first = checkAndAppendProxyBy(undefined, 'id-a');
  assert.deepEqual(first, { loop: false, headerValue: 'id-a' });

  const second = checkAndAppendProxyBy(first.headerValue, 'id-b');
  assert.deepEqual(second, { loop: false, headerValue: 'id-a, id-b' });

  const selfLoop = checkAndAppendProxyBy('id-a, id-b', 'id-a');
  assert.equal(selfLoop.loop, true);
  assert.equal(selfLoop.chain, 'id-a, id-b, id-a');

  const multiHeaderArray = checkAndAppendProxyBy(['id-1, id-2', 'id-3', 'id-4'], 'id-5', 4);
  assert.equal(multiHeaderArray.loop, true);
  assert.equal(multiHeaderArray.chain, 'id-1, id-2, id-3, id-4, id-5');

  assert.equal(isLocalSelfLoopConfig('127.0.0.1', 7880, 7880), true);
  assert.equal(isLocalSelfLoopConfig('localhost', '7880', 7880), true);
  assert.equal(isLocalSelfLoopConfig('[::1]', 7880, 7880), true);
  assert.equal(isLocalSelfLoopConfig('127.0.0.1', 7878, 7880), false);
  assert.equal(isLocalSelfLoopConfig('forge-manager', 7880, 7880), false);
});

test('T1 连接复用正对照：25 次混合 GET/PUT 请求仅建 1 条上游 TCP 连接且对齐 65s/66s 超时', async (t) => {
  const root = makeStaticRoot();
  let backendConnCount = 0;
  let reqCount = 0;
  const backend = await startFakeBackend((req, res) => {
    reqCount += 1;
    const chunks = [];
    req.on('data', (c) => chunks.push(c));
    req.on('end', () => {
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ ok: true, count: reqCount, method: req.method, body: Buffer.concat(chunks).toString() }));
    });
  });
  backend.keepAliveTimeout = 65_000;
  backend.on('connection', () => { backendConnCount += 1; });

  const server = createForgeWebServer({ root, backendHost: '127.0.0.1', backendPort: backend.address().port });
  assert.equal(server.keepAliveTimeout, 65_000);
  assert.equal(server.headersTimeout, 66_000);
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  t.after(() => { server.close(); backend.close(); fs.rmSync(root, { recursive: true, force: true }); });

  const port = server.address().port;
  for (let i = 0; i < 25; i += 1) {
    const isPut = i % 2 === 1;
    const res = await new Promise((resolve, reject) => {
      const payload = isPut ? JSON.stringify({ lease: i }) : null;
      const req = http.request({
        host: '127.0.0.1',
        port,
        path: isPut ? '/v1/builds/job_x/lease' : '/api/session',
        method: isPut ? 'PUT' : 'GET',
        headers: payload ? { 'Content-Type': 'application/json', 'Content-Length': Buffer.byteLength(payload) } : {},
      }, (r) => {
        const chunks = [];
        r.on('data', (c) => chunks.push(c));
        r.on('end', () => resolve({ status: r.statusCode, body: Buffer.concat(chunks).toString() }));
      });
      req.on('error', reject);
      if (payload) req.write(payload);
      req.end();
    });
    assert.equal(res.status, 200);
    if (isPut) {
      assert.equal(JSON.parse(res.body).body, JSON.stringify({ lease: i }));
    }
  }
  assert.equal(reqCount, 25);
  assert.equal(backendConnCount, 1, `25 次串行反代请求应复用同一条上游 TCP 连接，实际建连 ${backendConnCount} 次`);
});

test('T2 空闲超时主动回收 + 活跃 SSE 不断流成对测试', async (t) => {
  // 子场景 A：空闲超时（60ms）后再次请求，连接池应已主动回收旧连接并新建第 2 条连接
  {
    const root = makeStaticRoot();
    let backendConnCount = 0;
    const backend = await startFakeBackend((req, res) => {
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end('{"ok":true}');
    });
    backend.keepAliveTimeout = 65_000;
    backend.on('connection', () => { backendConnCount += 1; });

    const server = createForgeWebServer({
      root,
      backendHost: '127.0.0.1',
      backendPort: backend.address().port,
      agentOptions: { timeout: 60, agentKeepAliveTimeoutBuffer: 0 },
    });
    await new Promise((r) => server.listen(0, '127.0.0.1', r));
    t.after(() => { server.close(); backend.close(); fs.rmSync(root, { recursive: true, force: true }); });

    const port = server.address().port;
    assert.equal((await get(port, '/api/session')).status, 200);
    assert.equal(backendConnCount, 1);
    await new Promise((r) => setTimeout(r, 120));
    assert.equal((await get(port, '/api/session')).status, 200);
    assert.equal(backendConnCount, 2, '超过 agent 空闲超时（60ms）后应主动销毁空闲连接并在下次请求重建');
  }

  // 子场景 B：同一复用连接上跑持续 200ms（> 60ms）的分片 SSE，绝不被误杀断流
  {
    const root = makeStaticRoot();
    let backendConnCount = 0;
    const backend = await startFakeBackend((req, res) => {
      if (req.url === '/api/session') {
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end('{"warm":true}');
        return;
      }
      res.writeHead(200, { 'Content-Type': 'text/event-stream' });
      let step = 0;
      const timer = setInterval(() => {
        step += 1;
        res.write(`data: tick-${step}\n\n`);
        if (step === 4) {
          clearInterval(timer);
          res.end();
        }
      }, 50);
    });
    backend.keepAliveTimeout = 65_000;
    backend.on('connection', () => { backendConnCount += 1; });

    const server = createForgeWebServer({
      root,
      backendHost: '127.0.0.1',
      backendPort: backend.address().port,
      agentOptions: { timeout: 60, agentKeepAliveTimeoutBuffer: 0 },
    });
    await new Promise((r) => server.listen(0, '127.0.0.1', r));
    t.after(() => { server.close(); backend.close(); fs.rmSync(root, { recursive: true, force: true }); });

    const port = server.address().port;
    assert.equal((await get(port, '/api/session')).status, 200);
    assert.equal(backendConnCount, 1);
    const sse = await get(port, '/api/jobs/job_sse/events');
    assert.equal(sse.status, 200);
    assert.equal(backendConnCount, 1, 'SSE 应直接复用刚才入池的上游连接');
    for (let i = 1; i <= 4; i += 1) {
      assert.match(sse.body, new RegExp(`data: tick-${i}`), `持续 200ms 的活跃 SSE 不得被 60ms 空闲超时误杀（缺少 tick-${i}）`);
    }
  }
});

test('T3 reusedSocket 竞态：无 body GET 透明重试恢复 vs 带 body PUT 回 502 且 0 空体假请求 vs 新连接 reset 不重试 + T3-d 重试后 SSE 客户端断连 0 泄漏', async (t) => {
  // T3-a：无 body GET 撞 reusedSocket reset → 透明重试 1 次返回 200
  {
    const root = makeStaticRoot();
    let backendConnCount = 0;
    let firstSocket = null;
    let secondConnReqs = 0;
    const backend = await startFakeBackend((req, res) => {
      if (!firstSocket) {
        firstSocket = req.socket;
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end('{"seq":1}');
        return;
      }
      if (req.socket === firstSocket) {
        req.socket.destroy();
        return;
      }
      secondConnReqs += 1;
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end('{"seq":2,"recovered":true}');
    });
    backend.keepAliveTimeout = 65_000;
    backend.on('connection', () => { backendConnCount += 1; });

    const server = createForgeWebServer({ root, backendHost: '127.0.0.1', backendPort: backend.address().port });
    await new Promise((r) => server.listen(0, '127.0.0.1', r));
    t.after(() => { server.close(); backend.close(); fs.rmSync(root, { recursive: true, force: true }); });

    const port = server.address().port;
    assert.equal((await get(port, '/api/session')).status, 200);
    const recovered = await get(port, '/api/session');
    assert.equal(recovered.status, 200);
    assert.equal(JSON.parse(recovered.body).recovered, true);
    assert.equal(backendConnCount, 2);
    assert.equal(secondConnReqs, 1);
  }

  // T3-b：带 body PUT 撞同一 reusedSocket reset → 如实返回 502，且上游第 2 条连接 0 请求（绝不发空体假请求）
  {
    const root = makeStaticRoot();
    let backendConnCount = 0;
    let firstSocket = null;
    let secondConnReqs = 0;
    const backend = await startFakeBackend((req, res) => {
      if (!firstSocket) {
        firstSocket = req.socket;
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end('{"warm":true}');
        return;
      }
      if (req.socket === firstSocket) {
        req.socket.destroy();
        return;
      }
      secondConnReqs += 1;
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end('{"unexpectedRetry":true}');
    });
    backend.keepAliveTimeout = 65_000;
    backend.on('connection', () => { backendConnCount += 1; });

    const server = createForgeWebServer({ root, backendHost: '127.0.0.1', backendPort: backend.address().port });
    await new Promise((r) => server.listen(0, '127.0.0.1', r));
    t.after(() => { server.close(); backend.close(); fs.rmSync(root, { recursive: true, force: true }); });

    const port = server.address().port;
    assert.equal((await get(port, '/api/session')).status, 200);

    await captureStderr(async () => {
      const payload = JSON.stringify({ hello: 2 });
      const res = await new Promise((resolve, reject) => {
        const req = http.request({
          host: '127.0.0.1',
          port,
          path: '/v1/builds/job_put/lease',
          method: 'PUT',
          headers: { 'Content-Type': 'application/json', 'Content-Length': Buffer.byteLength(payload) },
        }, (r) => {
          const chunks = [];
          r.on('data', (c) => chunks.push(c));
          r.on('end', () => resolve({ status: r.statusCode, body: Buffer.concat(chunks).toString() }));
        });
        req.on('error', reject);
        req.write(payload);
        req.end();
      });
      assert.equal(res.status, 502, '带 body 的 PUT 撞上 reusedSocket reset 不得重试，应如实返回 502');
    });
    assert.equal(secondConnReqs, 0, '带 body 的 PUT 绝不允许重试发出空体假请求');
    assert.equal(backendConnCount, 1);
  }

  // T3-c：新连接（reusedSocket === false）首次即 destroy() → GET 亦不重试，直接 502
  {
    const root = makeStaticRoot();
    let backendConnCount = 0;
    const backend = await startFakeBackend((req) => {
      req.socket.destroy();
    });
    backend.on('connection', () => { backendConnCount += 1; });

    const server = createForgeWebServer({ root, backendHost: '127.0.0.1', backendPort: backend.address().port });
    await new Promise((r) => server.listen(0, '127.0.0.1', r));
    t.after(() => { server.close(); backend.close(); fs.rmSync(root, { recursive: true, force: true }); });

    await captureStderr(async () => {
      const res = await get(server.address().port, '/api/session');
      assert.equal(res.status, 502);
    });
    assert.equal(backendConnCount, 1, '新连接首次 reset 不应触发重试');
  }

  // T3-d：重试成功后的 SSE 流在客户端提前断连时，上游 attempt=1 立即收到 close（0 泄漏）
  {
    const root = makeStaticRoot();
    let firstSocket = null;
    let resolveAttempt1Closed;
    const attempt1Closed = new Promise((r) => { resolveAttempt1Closed = r; });
    const backend = await startFakeBackend((req, res) => {
      if (!firstSocket) {
        firstSocket = req.socket;
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end('{"warm":true}');
        return;
      }
      if (req.socket === firstSocket) {
        req.socket.destroy();
        return;
      }
      req.on('close', () => resolveAttempt1Closed());
      res.writeHead(200, { 'Content-Type': 'text/event-stream' });
      res.write('data: connected-on-retry\n\n');
      // 刻意挂起不结束，等待客户端主动断连来验证 attempt=1 句柄被 currentUpstream 清理
    });
    backend.keepAliveTimeout = 65_000;

    const server = createForgeWebServer({ root, backendHost: '127.0.0.1', backendPort: backend.address().port });
    await new Promise((r) => server.listen(0, '127.0.0.1', r));
    t.after(() => { server.close(); backend.close(); fs.rmSync(root, { recursive: true, force: true }); });

    const port = server.address().port;
    assert.equal((await get(port, '/api/session')).status, 200);

    await new Promise((resolve, reject) => {
      const sseReq = http.request({ host: '127.0.0.1', port, path: '/api/jobs/job_sse/events', method: 'GET' }, (res) => {
        res.once('data', (chunk) => {
          assert.match(chunk.toString(), /connected-on-retry/);
          sseReq.destroy();
          resolve();
        });
      });
      sseReq.on('error', () => {});
      sseReq.end();
    });

    const closedInTime = await Promise.race([
      attempt1Closed.then(() => true),
      new Promise((r) => setTimeout(() => r(false), 500)),
    ]);
    assert.equal(closedInTime, true, '重试成功建立的 SSE 流在客户端断连后 500ms 内必须关闭上游请求（0 泄漏）');
  }
});

test('T4 Hop-by-hop 双向隔离：客户端诱导删头免疫 + 响应动态 hop 清洗 + 上游池保持复用', async (t) => {
  const root = makeStaticRoot();
  let backendConnCount = 0;
  const seenHeaders = [];
  const backend = await startFakeBackend((req, res) => {
    seenHeaders.push({ ...req.headers });
    res.writeHead(200, {
      'Content-Type': 'application/json',
      Connection: 'keep-alive, x-upstream-hop',
      'Keep-Alive': 'timeout=65',
      'X-Upstream-Hop': 'drop-me',
      'X-End-To-End': 'preserve-me',
    });
    res.end('{"ok":true}');
  });
  backend.keepAliveTimeout = 65_000;
  backend.on('connection', () => { backendConnCount += 1; });

  const server = createForgeWebServer({ root, backendHost: '127.0.0.1', backendPort: backend.address().port });
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  t.after(() => { server.close(); backend.close(); fs.rmSync(root, { recursive: true, force: true }); });

  const port = server.address().port;
  const first = await new Promise((resolve, reject) => {
    const req = http.request({
      host: '127.0.0.1',
      port,
      path: '/api/session',
      method: 'GET',
      agent: false,
      headers: {
        Connection: 'close, origin, authorization, x-forge-runner-revision, x-custom-client-hdr',
        'Keep-Alive': 'timeout=1',
        Origin: 'https://forge.example.com',
        Authorization: 'Bearer secret-tok',
        'X-Forge-Runner-Revision': '5',
        'X-Custom-Client-Hdr': 'keep-me',
      },
    }, (res) => {
      const chunks = [];
      res.on('data', (c) => chunks.push(c));
      res.on('end', () => resolve({ status: res.statusCode, headers: res.headers, body: Buffer.concat(chunks).toString() }));
    });
    req.on('error', reject);
    req.end();
  });

  assert.equal(first.status, 200);
  // 请求侧：上游收到 keep-alive 且全部客户端端到端/自定义头原样保留（免疫诱导删头）
  assert.equal(seenHeaders[0].connection, 'keep-alive');
  assert.equal(seenHeaders[0]['keep-alive'], undefined);
  assert.equal(seenHeaders[0].origin, 'https://forge.example.com');
  assert.equal(seenHeaders[0].authorization, 'Bearer secret-tok');
  assert.equal(seenHeaders[0]['x-forge-runner-revision'], '5');
  assert.equal(seenHeaders[0]['x-custom-client-hdr'], 'keep-me');

  // 响应侧：下游遵循客户端 Connection: close，上游 Keep-Alive 与动态 hop 头均已剥离
  assert.equal(first.headers.connection, 'close');
  assert.equal(first.headers['keep-alive'], undefined);
  assert.equal(first.headers['x-upstream-hop'], undefined);
  assert.equal(first.headers['x-end-to-end'], 'preserve-me');

  // 紧接着再发一次请求：上游连接应仍在 upstreamAgent 空闲池中被复用
  const second = await get(port, '/api/session');
  assert.equal(second.status, 200);
  assert.equal(backendConnCount, 1, '下游 Connection: close 不应破坏上游 keep-alive 连接复用');
});

test('T5 反代自环熔断（HTTP + WS 单跳自环 508 + A↔B 互指 508 + 两跳 WS 正常串联单行 X-Forge-Proxy-By）', async (t) => {
  // T5-a：单跳自环（HTTP + WS）
  {
    const root = makeStaticRoot();
    let selfPort = 0;
    let inboundConns = 0;
    const server = createForgeWebServer({ root, backendHost: '127.0.0.1', backendPort: () => selfPort });
    server.on('connection', () => { inboundConns += 1; });
    await new Promise((r) => server.listen(0, '127.0.0.1', r));
    selfPort = server.address().port;
    t.after(() => { server.close(); fs.rmSync(root, { recursive: true, force: true }); });

    await captureStderr(async (lines) => {
      const t0 = Date.now();
      const httpRes = await get(selfPort, '/healthz');
      assert.equal(httpRes.status, 508, 'HTTP 单跳自环必须熔断返回 508');
      assert.ok(Date.now() - t0 < 200, 'HTTP 自环熔断应在 200ms 内完成');
      assert.ok(inboundConns <= 2, `单次 HTTP 自环入站连接数应 <= 2，实际 ${inboundConns}`);

      const beforeWs = inboundConns;
      const t1 = Date.now();
      const wsRes = await upgradeRequest(selfPort, '/v1/runners/r1/tunnel');
      assert.equal(wsRes.upgraded, false);
      assert.equal(wsRes.res.statusCode, 508, 'WS Upgrade 单跳自环必须熔断返回 508');
      assert.ok(Date.now() - t1 < 200, 'WS 自环熔断应在 200ms 内完成');
      assert.ok(inboundConns - beforeWs <= 2, `单次 WS 自环新增入站连接数应 <= 2，实际 ${inboundConns - beforeWs}`);

      assert.equal(lines.some((l) => l.includes('proxy loop detected')), true, `期望记录 proxy loop detected 日志: ${JSON.stringify(lines)}`);
    });
  }

  // T5-b：双实例 A↔B 互指（HTTP + WS）
  {
    const rootA = makeStaticRoot();
    const rootB = makeStaticRoot();
    let portA = 0;
    let portB = 0;
    const serverA = createForgeWebServer({ root: rootA, backendHost: '127.0.0.1', backendPort: () => portB });
    const serverB = createForgeWebServer({ root: rootB, backendHost: '127.0.0.1', backendPort: () => portA });
    await Promise.all([
      new Promise((r) => serverA.listen(0, '127.0.0.1', r)),
      new Promise((r) => serverB.listen(0, '127.0.0.1', r)),
    ]);
    portA = serverA.address().port;
    portB = serverB.address().port;
    t.after(() => {
      serverA.close();
      serverB.close();
      fs.rmSync(rootA, { recursive: true, force: true });
      fs.rmSync(rootB, { recursive: true, force: true });
    });

    await captureStderr(async (lines) => {
      const httpRes = await get(portA, '/healthz');
      assert.equal(httpRes.status, 508, 'A↔B 互指 HTTP 必须熔断返回 508');
      const wsRes = await upgradeRequest(portA, '/v1/runners/r1/tunnel');
      assert.equal(wsRes.upgraded, false);
      assert.equal(wsRes.res.statusCode, 508, 'A↔B 互指 WS Upgrade 必须熔断返回 508');
      assert.equal(lines.some((l) => l.includes('proxy loop detected')), true);
    });
  }

  // T5-c：两跳 A→B→WS Backend 正常串联正对照，且 X-Forge-Proxy-By 保持单行两个 token（不指数膨胀）
  {
    const rootA = makeStaticRoot();
    const rootB = makeStaticRoot();
    let seenProxyByLines = [];
    let seenProxyByHeader = '';
    const wsBackend = await new Promise((resolve) => {
      const s = http.createServer();
      s.on('upgrade', (req, socket) => {
        seenProxyByLines = [];
        for (let i = 0; i < req.rawHeaders.length; i += 2) {
          if (req.rawHeaders[i].toLowerCase() === 'x-forge-proxy-by') {
            seenProxyByLines.push(req.rawHeaders[i + 1]);
          }
        }
        seenProxyByHeader = String(req.headers['x-forge-proxy-by'] || '');
        socket.write('HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n');
        socket.pipe(socket);
      });
      s.listen(0, '127.0.0.1', () => resolve(s));
    });

    const serverB = createForgeWebServer({ root: rootB, backendHost: '127.0.0.1', backendPort: wsBackend.address().port });
    await new Promise((r) => serverB.listen(0, '127.0.0.1', r));
    const serverA = createForgeWebServer({ root: rootA, backendHost: '127.0.0.1', backendPort: serverB.address().port });
    await new Promise((r) => serverA.listen(0, '127.0.0.1', r));
    t.after(() => {
      serverA.close();
      serverB.close();
      wsBackend.close();
      fs.rmSync(rootA, { recursive: true, force: true });
      fs.rmSync(rootB, { recursive: true, force: true });
    });

    const { upgraded, res, socket } = await upgradeRequest(serverA.address().port, '/v1/runners/r1/tunnel');
    assert.equal(upgraded, true, '两跳 A→B→WS Backend 应正常升级成功（101），不应误触 508');
    assert.equal(res.statusCode, 101);
    assert.equal(seenProxyByLines.length, 1, `两跳 WS 后端应只收到单行 X-Forge-Proxy-By，实际 ${JSON.stringify(seenProxyByLines)}`);
    const tokens = seenProxyByHeader.split(',').map((s) => s.trim()).filter(Boolean);
    assert.equal(tokens.length, 2, `两跳链应恰好包含 2 个实例 token，实际 ${JSON.stringify(tokens)}`);
    assert.notEqual(tokens[0], tokens[1]);

    const echoed = await new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error('两跳 WS 回声超时')), 3000);
      socket.once('data', (c) => { clearTimeout(timer); resolve(c.toString()); });
      socket.write('two-hop-ok');
    });
    assert.equal(echoed, 'two-hop-ok');
    socket.destroy();
  }
});
