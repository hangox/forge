// manager/web-server/server.mjs
//
// forge-manager 的静态前端 + 反代——生产在用的实际实现（#39 部署时手写，#48 取回仓库）。
//
// 【为什么不用 nginx】manager 后端不托管任何静态文件（只挂 /healthz、/v1/*、/api/*），
// 前端又调相对路径 /api/*，必须跟后端同源，所以需要一层"前端 + 按路径反代"。第一次
// 部署时（runner-host-01 构建、传给 forge-ctrl-01）试过 nginx:alpine，但 docker.io、内网镜像站、
// daocloud 三个源全部拉不到；`node:22-*` 系列是当时唯一确认能拉且已经在用的基础镜像，
// 于是直接用 Node 内置的 http 模块写这一层，不引入新的镜像依赖。用零依赖不是图省事，
// 是当时唯一可靠的路。
//
// 职责：
//   /healthz, /api/*, /v1/*  → 反代给 backend（同 docker 网络，按容器名解析）
//   其余                      → 静态文件（SPA：找不到文件时回落到 index.html）
//   /install.sh, /install.ps1 → 静态文件，但**响应时**要把默认 manager 地址占位符替换成
//                               **部署配置的** `FORGE_PUBLIC_URL`（见下面那段长注释）
//
// 安全：serveStatic 对最终解析路径做前缀校验，拒绝任何跳出 ROOT 的请求（路径穿越）。
// SSE：反代不缓冲响应体，upstream 的 res 直接 pipe 给客户端——manager 的构建日志走
// SSE，这里如果攒buffer会让日志卡住不出，是最容易在"看起来能跑"的重构里悄悄回归的点。

import http from 'node:http';
import net from 'node:net';
import fs from 'node:fs';
import path from 'node:path';
import crypto from 'node:crypto';

export const MIME = {
  '.html': 'text/html; charset=utf-8',
  '.js': 'application/javascript; charset=utf-8',
  '.css': 'text/css; charset=utf-8',
  '.svg': 'image/svg+xml',
  '.json': 'application/json; charset=utf-8',
  '.webmanifest': 'application/manifest+json',
  '.png': 'image/png',
  '.ico': 'image/x-icon',
  '.woff2': 'font/woff2',
};

/** /healthz、/api/*、/v1/*、/v2/* 都要反代给后端；其余一律走静态文件（含 SPA 回落）。 */
export function isProxyPath(url) {
  const p = url.split('?')[0];
  return p === '/healthz' || p === '/api' || p === '/v1' || p === '/v2' || p.startsWith('/api/') || p.startsWith('/v1/') || p.startsWith('/v2/');
}

/**
 * **不参与 SPA 回落的保留精确路径**（docs/design/24 §七）。
 *
 * 【为什么需要这张表】下面的 resolveStaticPath 对"路径合法但文件不存在"一律回落 index.html
 * 且回 200——那是 SPA 深链接（/runners、/jobs/xxx）能直接刷新/直连的前提，不能动。
 * 但对 `install.sh` / `install.ps1` 这类**要被当成脚本执行**的路径，同一条规则会把一件很糟的
 * 事伪装成很正常：哪天它被误删、改名、或构建时忘了生成，`curl ... | bash`（PowerShell 侧是
 * `Invoke-WebRequest` 下载后执行）的人会拿到一份 HTML 文本当脚本执行，而 HTTP 状态码是
 * **200**。第一层症状还不是"安装失败"，而是"bash / PowerShell 报几行语法错"——没人会往
 * "静态资源没打进去"上想。这正是本仓库反复撞的那类"错了但什么都不响"。
 *
 * 【判据的方向】表里列的是"这个路径必须要么给真文件、要么响亮 404"。前端路由**不该**列进来
 * ——那会直接破坏深链接。所以是"精确路径白名单"而不是"带后缀的一律不回落"这种按形态判断：
 * 后者会把将来某个真需要回落的路径也一起改掉，而且"以 .sh / .ps1 结尾"这件事本身不是判据。
 */
export const NO_SPA_FALLBACK_PATHS = new Set(['/install.sh', '/install.ps1']);

/**
 * `install.sh` / `install.ps1` 里"默认 manager 地址"的占位符（由 `scripts/build-web-install-sh.sh`
 * 与 `scripts/build-web-install-ps1.sh` 在构建期写进产物）。
 *
 * 【为什么要有它】这两个脚本的默认地址过去是**构建期写死的常量**（只有生产那一个域名），
 * 于是任何自建 manager 要么改不到、要么把用户装到别人那台机器上。现在改成：由**部署这台
 * manager 的人**配置自己的公开地址（环境变量 `FORGE_PUBLIC_URL`），响应这两个路径时替换进去。
 *
 * 🔴 **值来自部署配置，绝不来自请求**（2026-09-17 reviewer 复核后换的机制，不是打补丁）。
 *    上一版实现读 `req.headers.host`——"你从哪个域名下载的脚本，它就去哪台 manager"。
 *    那个形态即使配再严格的白名单也解决不了根本问题：白名单只能挡住"注入字符"，
 *    挡不住"**这个值本身来自请求**"这件事。本仓库既有的判据（`install-forge.ps1` 里
 *    2026-09-14 那段定案）写得很明确——manager 地址的来源只能是**人的一次显式动作**
 *    （环境变量）或**仓库/部署里的配置**；凡是随请求一起送达的东西（反代配置错误、
 *    缓存投毒、Host 头攻击）都存在被中间层操纵的空间，白名单再严也只收窄风险面、不能归零。
 *    ⇒ 现在**不读 `req.headers.host`，一个字都不读**（下面没有 `req` 参数了就是这条的体现）。
 *
 * 【用户最初的目标仍然达到】git 里提交的脚本源码不再硬编码任何一个特定域名，任何自建
 * manager 部署都能用同一行命令装对——只是"谁来决定这个值"从"这次请求"换成了"部署这台
 * manager 的人"，后者正是判据里明确允许的那一类来源。
 */
export const MANAGER_URL_PLACEHOLDER = '__FORGE_MANAGER_URL_DEFAULT__';

/**
 * 校验部署方给的 `FORGE_PUBLIC_URL`；不合格返回 null。**空值与非法值都返回 null**，
 * 下游一律按"未配置"处理（不替换、响亮记日志），不猜测、不回退到任何默认域名。
 *
 * ⚠️ **这不是安全边界，是防手误。** 它读的是部署时由人设置的环境变量，不是网络输入。
 *    它顺带起了个纵深作用：这个值会被拼进一份随后被 `bash` / `iex` 执行的脚本里
 *    （位置是 shell 的 `${VAR:-…}` 与 PowerShell 的单引号字符串），所以把能逃出引号的
 *    字符顺手挡掉是零成本的——但**真正决定"这个地址可不可信"的是它的来源**，见上面那段。
 *
 * ⚠️ **这里刻意不重复 `forge_validate_manager_url` 的 scheme 政策**（明文 http 只放行本机）：
 *    那条政策只有一份实现，在 `install-core.sh` / `install-core.ps1` 里。这里再抄一份，
 *    两边演化出不一致时不会有任何东西报错（本仓库记过这类事故）。明文 http 会由客户端
 *    响亮拒绝，服务端只记一行警告（见 createForgeWebServer 里的启动日志）。
 *
 * 【本函数到底检查了什么，写清楚免得下一个读它的人高估它】只有三件事：
 *   ① 形如 `http://` 或 `https://`（**小写**，因为客户端是按字面 `https://*` 匹配的，
 *      `HTTPS://` 送过去会被拒，那种失败很难看出是格式问题）；
 *   ② 只含 `字母数字 . _ ~ : / [ ] -`，其余字符（空白、引号、`$`、反引号、反斜杠、
 *      `{}` `<>` `|` `;` `&` 等）一律拒；
 *   ③ 去掉尾部斜杠后非空、且不超过 255 字节。
 *   **不校验主机名语法**（`a..b` 这种会被放行）——那属于"人配错了"，不是这里能兜住的事，
 *   写清楚是为了不让注释宣称一个实现没有的性质。
 */
export function normalizePublicUrl(raw) {
  if (typeof raw !== 'string') return null;
  const v = raw.trim().replace(/\/+$/, '');
  if (v.length === 0 || v.length > 255) return null;
  if (!/^https?:\/\/[A-Za-z0-9._~:\/\[\]-]+$/.test(v)) return null;
  return v;
}

/**
 * 读 `<root>/build-info.json`，返回一行**可 grep**的启动日志（2026-09-17，管理页并列显示
 * manager 与 web 版本这次改动的"加固二"）。`docker logs --tail 5 forge-web` 直接就能回答
 * "这台 web 是什么版本"，发布验证不必再靠比对前端资源指纹（`forge-deploy` skill 记过这条
 * 判据的来历）。
 *
 * 【这份文件从哪来】`manager/web/vite.config.ts` 的 `generateBundle` 钩子在打包时产出，跟
 * 浏览器实际加载的那份 bundle 出自**同一次** `vite build`——日志值与页面上 `ComponentVersionsText`
 * 显示的 web 那半，不存在"来自不同产物、可能漂移"这层风险，只有一份真相源。
 *
 * 【读不到时为什么不拦启动，只打一行明确的告警】这份文件只是元信息，缺了它不影响这个容器
 * 提供服务的能力——跟 `resolveStaticPath`/`normalizePublicUrl` 那批"输入非法就报错"不是
 * 一回事，那批挡的是会打死进程或误导下载者的输入；这里挡的只是一行日志打不出来。手工拼一份
 * `dist/`（没走 `vite build` 的 `generateBundle`）时这份文件本来就不存在，这是已知的、
 * 不需要为它把生产容器拦在启动线外的情况——但"缺了"必须**响亮**地说出来，不能悄悄跳过：
 * 静默跳过的话，下次要靠这行日志判断线上版本时才会发现它一直没打印过，而那正是最需要它
 * 的排障时刻。
 *
 * 纯函数（只做 `fs.readFileSync` 这一次 I/O，不碰 `console`），方便不启动整个 server 也能测。
 */
export function readWebBuildInfoLog(root) {
  const filePath = path.join(root, 'build-info.json');
  let raw;
  try {
    raw = fs.readFileSync(filePath, 'utf8');
  } catch (err) {
    return `[forge-web] ⚠️ 缺 build-info.json（${filePath}）：${err.code || err.message}——这份 ` +
      'web 产物没有版本自报（手工拼的 dist/、没走 `vite build` 的 generateBundle 时本来就没有 ' +
      '这个文件；生产镜像的构建流程应该有，缺了值得去查 build-web-dist 那个 CI job）。';
  }
  let parsed;
  try {
    parsed = JSON.parse(raw);
  } catch (err) {
    return `[forge-web] ⚠️ build-info.json（${filePath}）内容不是合法 JSON：${err.message}`;
  }
  const version = typeof parsed?.version === 'string' && parsed.version.length > 0 ? parsed.version : null;
  const commit = typeof parsed?.commit === 'string' && parsed.commit.length > 0 ? parsed.commit : null;
  if (version === null || commit === null) {
    return `[forge-web] ⚠️ build-info.json（${filePath}）缺 version/commit 字段：${raw.trim()}`;
  }
  return `[forge-web] build: version=${version} commit=${commit}`;
}

/**
 * 保留路径专用：读整个文件 → 把占位符替换成**部署配置的**公开地址 → 带 Content-Length 发出去。
 *
 * 【为什么不直接 pipe（其余路径仍然是 pipe）】只有这两个文件需要在响应时改内容；其它静态资源
 * 维持原来的 `createReadStream(...).pipe(res)`，不引入额外的内存与延迟。这两个文件各几十 KB，
 * 读进内存没有性能问题。
 *
 * ⚠️ **用 `latin1` 做这趟字符串往返，不用 `utf8`**：`latin1` 是逐字节映射（一个字节 ↔ 一个
 *    码元），对**任意字节序列**都无损往返；而 `utf8` 解码遇到非法序列会替换成 U+FFFD，
 *    那会**静默改写**一份马上就要被执行的脚本。占位符与替换值都是纯 ASCII，用 latin1 没有问题。
 *
 * ⚠️ 替换是**全局**的（split/join）。这要求产物里那个字面占位符只出现在承重的那一行——
 *    两个构建脚本各有一条自证检查钉住"全文字面占位符恰好 1 处"（注释里都不许写它，
 *    否则注释会被换成真实地址，变成一段描述不存在形态的文字）。
 */
function serveReservedWithManagerUrl(filePath, publicUrl, res) {
  fs.readFile(filePath, (err, buf) => {
    if (err) {
      res.writeHead(500, { 'Content-Type': 'text/plain' });
      res.end('read failed: ' + err.message);
      return;
    }
    let body = buf;
    if (publicUrl === null) {
      // 未配置/配置非法 ⇒ 不替换。占位符会留在响应里，客户端安装器的地址校验会明确报错
      // （它不是合法 URL）。这里打一行 stderr 是为了让"守卫真的响了"在服务端也留痕。
      console.error(`[forge-web] ${req_url_safe(res)}：未配置 FORGE_PUBLIC_URL，保留占位符不替换（部署时请设 -e FORGE_PUBLIC_URL=https://<公开域名>）`);
    } else if (buf.includes(MANAGER_URL_PLACEHOLDER)) {
      body = Buffer.from(buf.toString('latin1').split(MANAGER_URL_PLACEHOLDER).join(publicUrl), 'latin1');
    } else {
      // 构建脚本忘了留占位符（或产物被换成了别的东西）⇒ 替换是 no-op。
      // 与上面同理：结果是"没有默认地址"，客户端会响亮报错，不是静默装错。
      console.error(`[forge-web] ${req_url_safe(res)}：产物里没有 ${MANAGER_URL_PLACEHOLDER}，未做任何替换（构建脚本是不是改坏了？）`);
    }
    res.writeHead(200, {
      'Content-Type': MIME[path.extname(filePath)] || 'application/octet-stream',
      'Content-Length': body.length,
    });
    res.end(body);
  });
}

/** 日志里用的请求路径。只为可读性，不参与任何判断。 */
function req_url_safe(res) {
  return (res && res.req && typeof res.req.url === 'string') ? res.req.url : '(未知路径)';
}


/**
 * 把请求路径解析成 ROOT 下的真实文件路径，同时做三件事：
 *   ① 畸形编码防护——`decodeURIComponent` 对 `/%`、`/%ZZ`、`/a%2` 这类非法转义序列会
 *      **抛异常**，这里必须 try/catch 兜住判非法，不能让它冒泡出去。冒泡出去的后果是
 *      真实撞过的：`http.createServer` 回调里同步抛出 → Node 当成 uncaughtException →
 *      默认行为是**整个进程退出**——一个畸形请求打死整台 forge-web，生产上真实复现过。
 *   ② 空字节防护——`%00` 解码后是 `\0`，`path.join` 不会拒绝它，但 `fs.stat`/
 *      `fs.createReadStream` 对含空字节的路径会同步抛 `TypeError`，同样会冒泡成
 *      uncaughtException 打死进程。必须在这里、解码之后立刻判掉，不能指望 fs 那层
 *      "帮忙"挡（它是抛异常，不是返回错误，性质完全不同）。
 *   ③ 路径穿越防护——`path.join` 之后可能因为 `..` 跳出 ROOT，解析结果必须仍以 ROOT
 *      开头，不满足判非法。
 *   ④ SPA 回落——合法但文件不存在时，落到 index.html（不是 404），前端路由靠这个才能
 *      支持"直接访问 /runners 这种深链接"。**例外**：NO_SPA_FALLBACK_PATHS 里的保留精确路径
 *      不回落，文件不存在就如实 404（`install.sh` / `install.ps1` 会被当脚本执行，回一份
 *      HTML + 200 是伪装成成功的失败）。
 *
 * 纯函数，不碰文件系统的"存在性判断"这部分交给调用方（用 fs.stat 决定 exists），
 * 这里只管路径计算，方便不落盘也能单测。
 */
export function resolveStaticPath(root, urlPath) {
  let decoded;
  try {
    decoded = decodeURIComponent(urlPath.split('?')[0]);
  } catch {
    return { ok: false }; // 畸形转义序列（/%、/%ZZ、/a%2 之类），不是合法路径，判非法
  }
  if (decoded.includes('\0')) {
    return { ok: false }; // 空字节——fs 系 API 对这个是同步抛异常，不能留到那一步才处理
  }
  const rel = decoded === '/' ? 'index.html' : decoded.replace(/^\/+/, '');
  const resolved = path.join(root, rel);
  const rootWithSep = root.endsWith(path.sep) ? root : root + path.sep;
  if (resolved !== root && !resolved.startsWith(rootWithSep)) {
    return { ok: false };
  }
  // 保留精确路径：`fallbackPath: null` 是"这里**没有**回落这回事"的显式表达，不是"暂时算不出
  // 回落去哪"。用 null 而不是省略字段，是为了让下游任何"字段存在就回落"的写法都必须先判 null，
  // 省掉字段的话它会静默地把 undefined 当路径去 stat，把一个本该 404 的请求变成 500。
  if (NO_SPA_FALLBACK_PATHS.has(decoded)) {
    return { ok: true, filePath: resolved, fallbackPath: null, reserved: true };
  }
  return { ok: true, filePath: resolved, fallbackPath: path.join(root, 'index.html') };
}

function serveStatic(root, req, res, publicUrl) {
  const resolved = resolveStaticPath(root, req.url);
  if (!resolved.ok) {
    res.writeHead(400, { 'Content-Type': 'text/plain' });
    res.end('bad path');
    return;
  }
  fs.stat(resolved.filePath, (err, stat) => {
    const isFile = !err && stat.isFile();
    if (!isFile && resolved.fallbackPath === null) {
      // 保留路径 + 文件不存在 = 真的没有。如实回 404，绝不回一份 index.html（见
      // NO_SPA_FALLBACK_PATHS 的注释：那会被当成脚本执行，而状态码还是 200）。
      res.writeHead(404, { 'Content-Type': 'text/plain' });
      res.end('not found: ' + req.url.split('?')[0]);
      return;
    }
    const finalPath = isFile ? resolved.filePath : resolved.fallbackPath;
    // 保留路径（/install.sh、/install.ps1）要在响应时把默认 manager 地址填进去，不能直接 pipe。
    // 走到这里 `isFile` 必为 true：保留路径的 fallbackPath 是 null，文件不存在时上面已经 404 了。
    if (resolved.reserved) {
      serveReservedWithManagerUrl(resolved.filePath, publicUrl, res);
      return;
    }
    const ext = path.extname(finalPath);
    res.writeHead(200, { 'Content-Type': MIME[ext] || 'application/octet-stream' });
    fs.createReadStream(finalPath).pipe(res);
  });
}

/** 固定 RFC 9110 hop-by-hop 请求/响应头集合（共 9 个）。 */
export const HOP_BY_HOP_HEADERS = new Set([
  'connection',
  'keep-alive',
  'proxy-connection',
  'proxy-authenticate',
  'proxy-authorization',
  'te',
  'trailer',
  'transfer-encoding',
  'upgrade',
]);

/**
 * 入站不可信请求的 hop-by-hop 清洗：仅剥离固定 9 个 `HOP_BY_HOP_HEADERS`，
 * **绝不解析**客户端 `Connection` 头中的动态 token，从结构上杜绝客户端通过
 * `Connection: authorization, origin, x-forge-*` 诱导反代剥离端到端鉴权/协议头。
 */
export function stripRequestHopByHopHeaders(reqHeaders) {
  const out = {};
  if (!reqHeaders || typeof reqHeaders !== 'object') return out;
  for (const [key, value] of Object.entries(reqHeaders)) {
    if (value === undefined) continue;
    if (HOP_BY_HOP_HEADERS.has(key.toLowerCase())) continue;
    out[key] = value;
  }
  return out;
}

/**
 * 上游可信响应的 hop-by-hop 清洗：剥离固定 9 个 `HOP_BY_HOP_HEADERS` 以及上游
 * `Connection` 响应头逗号列表中声明的动态 hop-by-hop 头，防止上游 `Connection: keep-alive`
 * / `Keep-Alive: timeout=65` 污染下游客户端契约或破坏 `Connection: close`。
 */
export function stripResponseHopByHopHeaders(upResHeaders) {
  const out = {};
  if (!upResHeaders || typeof upResHeaders !== 'object') return out;
  const dynamicHop = new Set();
  for (const [key, value] of Object.entries(upResHeaders)) {
    if (key.toLowerCase() !== 'connection' || value === undefined) continue;
    const rawValues = Array.isArray(value) ? value : [value];
    for (const item of rawValues) {
      if (typeof item !== 'string') continue;
      for (const token of item.split(',')) {
        const lower = token.trim().toLowerCase();
        if (lower.length > 0) dynamicHop.add(lower);
      }
    }
  }
  for (const [key, value] of Object.entries(upResHeaders)) {
    if (value === undefined) continue;
    const lower = key.toLowerCase();
    if (HOP_BY_HOP_HEADERS.has(lower) || dynamicHop.has(lower)) continue;
    out[key] = value;
  }
  return out;
}

/**
 * 反代防环检测：解析入站 `X-Forge-Proxy-By`（兼容 `string | string[] | undefined`），
 * 若已包含本实例 `instanceId` 或已转发跳数达到 `maxHops`（默认 4），判定成环并返回
 * `{ loop: true, chain }`；否则追加本实例 ID 并返回单行合并值 `{ loop: false, headerValue }`。
 */
export function checkAndAppendProxyBy(rawHeader, instanceId, maxHops = 4) {
  const rawValues = Array.isArray(rawHeader)
    ? rawHeader
    : (rawHeader == null ? [] : [rawHeader]);
  const hops = [];
  for (const item of rawValues) {
    if (typeof item !== 'string') continue;
    for (const token of item.split(',')) {
      const trimmed = token.trim();
      if (trimmed.length > 0) hops.push(trimmed);
    }
  }
  const chain = [...hops, instanceId].join(', ');
  if (hops.includes(instanceId) || hops.length >= maxHops) {
    return { loop: true, chain };
  }
  return { loop: false, headerValue: chain };
}

const LOCAL_LOOPBACK_HOSTS = new Set(['127.0.0.1', 'localhost', '::1', '[::1]', '0.0.0.0', '::']);

/** 判断启动配置是否将 `BACKEND_HOST:BACKEND_PORT` 指向本机自身监听端口（静态自环告警辅助函数）。 */
export function isLocalSelfLoopConfig(backendHost, backendPort, listenPort) {
  if (typeof backendHost !== 'string') return false;
  return Number(backendPort) === Number(listenPort) && LOCAL_LOOPBACK_HOSTS.has(backendHost.trim().toLowerCase());
}

/**
 * 反代给后端：
 * - 复用实例级受控 keep-alive `upstreamAgent`（消除短连接 TIME_WAIT 风暴）；
 * - 不缓冲响应体（SSE 需要实时 flush），且不在 `upstream` 上挂 `timeout -> destroy`；
 * - 对无请求体幂等请求（GET/HEAD）在撞上 `reusedSocket` `ECONNRESET`/`EPIPE` 时透明重试 1 次；
 * - 顶层单次注册 `res.on('close')` 绑定可变 `currentUpstream` + 代际守卫，确保重试后长连接 0 泄漏。
 */
function proxy(backendHost, backendPort, req, res, { upstreamAgent, instanceId }) {
  const hopCheck = checkAndAppendProxyBy(req.headers['x-forge-proxy-by'], instanceId);
  if (hopCheck.loop) {
    console.error(`[forge-web] proxy loop detected ${req.method} ${req.url}: x-forge-proxy-by=${hopCheck.chain}`);
    res.writeHead(508, { 'Content-Type': 'text/plain', Connection: 'close' });
    res.end('loop detected');
    return;
  }

  const baseHeaders = stripRequestHopByHopHeaders(req.headers);
  baseHeaders['x-forge-proxy-by'] = hopCheck.headerValue;

  const contentLength = req.headers['content-length'];
  const isBodylessIdempotent =
    (req.method === 'GET' || req.method === 'HEAD') &&
    (contentLength === undefined || String(contentLength).trim() === '0') &&
    req.headers['transfer-encoding'] === undefined;

  let clientAborted = false;
  let currentUpstream = null;

  res.on('close', () => {
    // 区分客户端提前断开与正常响应结束：客户端主动取消/关页时收掉当前活跃上游连接
    // （含 attempt=1 重试建立的新上游 SSE/长轮询），避免泄漏与误报日志。
    if (!res.writableEnded) {
      clientAborted = true;
      currentUpstream?.destroy();
    }
  });

  if (isBodylessIdempotent) {
    // 抽空 EOF 推进下游 HTTP/1.1 keep-alive 解析器，不挂 req.pipe 监听器，避免重试时流监听器耦合。
    req.resume();
  }

  const startAttempt = (attempt) => {
    const upstream = http.request(
      {
        host: backendHost,
        port: backendPort,
        method: req.method,
        path: req.url,
        headers: { ...baseHeaders },
        agent: upstreamAgent,
      },
      (upRes) => {
        if (upstream !== currentUpstream) return;
        res.writeHead(upRes.statusCode, stripResponseHopByHopHeaders(upRes.headers));
        upRes.on('error', (err) => {
          if (upstream !== currentUpstream) return;
          if (!clientAborted) {
            console.error(`[forge-web] upstream response error ${req.method} ${req.url}: ${err.code ? err.code + ' ' : ''}${err.message}`);
          }
          if (!res.destroyed) res.destroy();
        });
        upRes.on('close', () => {
          if (upstream !== currentUpstream) return;
          // 响应头已发出但上游流未完整结束就断开（如 SSE 中断）⇒ 立刻销毁下游连接，避免客户端死等 EOF。
          if (!upRes.complete && !res.destroyed) res.destroy();
        });
        upRes.pipe(res);
      },
    );
    currentUpstream = upstream;

    upstream.on('error', (err) => {
      if (upstream !== currentUpstream) return;
      if (clientAborted) return;
      const canRetry =
        attempt === 0 &&
        isBodylessIdempotent &&
        upstream.reusedSocket &&
        !res.headersSent &&
        !res.destroyed &&
        (err.code === 'ECONNRESET' || err.code === 'EPIPE');
      if (canRetry) {
        startAttempt(1);
        return;
      }
      console.error(`[forge-web] upstream error ${req.method} ${req.url}: ${err.code ? err.code + ' ' : ''}${err.message}`);
      if (!res.headersSent && !res.destroyed) {
        res.writeHead(502, { 'Content-Type': 'text/plain' });
        res.end('bad gateway: ' + err.message);
      } else if (!res.writableEnded && !res.destroyed) {
        res.destroy();
      }
    });

    if (isBodylessIdempotent) {
      upstream.end();
    } else {
      req.pipe(upstream);
    }
  };

  startAttempt(0);
}

/**
 * WebSocket Upgrade 透传（runner↔manager 反向隧道，#54）——`GET /v1/runners/:id/tunnel`
 * 要走 WS，这个文件之前只处理过普通请求/响应（`proxy()` 用 `req.pipe(upstream)`/
 * `upRes.pipe(res)`，两端都是 Node 已经帮忙解析好的高层流）。**Upgrade 是完全不同的一类
 * 代码**：Node 的 `http.Server` 收到 `Connection: Upgrade` 请求时不会走普通的 `'request'`
 * 回调，而是发 `'upgrade'` 事件，把这条连接的原始 TCP socket（`clientSocket`）直接甩给
 * 我们——**没有 `res` 对象**，`res.writeHead()` 那一整套在这里根本不存在，握手失败时只能
 * 自己拼 HTTP 响应的原始字节写回这个 socket。之后就是纯粹的双向裸字节转发，没有任何
 * HTTP 语义（WS 帧格式、握手细节完全不需要我们理解，我们只是个哑的 TCP 转发，这一点
 * 跟 `crates/forge-runner/src/relay/proxy.rs` 的"只偷看一眼、之后整条连接透明转发"是
 * 同一个设计哲学）。
 *
 * 几个容易漏掉的点（这是这个文件里第一次出现这类代码，没有先例可抄）：
 *   - **半关闭（half-close）**：一端 FIN 了，另一端应该还能继续发数据，不能两边一起
 *     `destroy()`。`net.Socket.pipe()` 默认 `{end:true}`——源端结束时对目标端调 `end()`
 *     （发 FIN，不是強行 `destroy()`），两个方向各自独立 `pipe()`，天然支持半关闭，不需要
 *     手写状态机。
 *   - **backend 连不上时，client 那头的 socket 怎么收场**：没有 `res.writeHead(502)`
 *     可用（原因见上），改成直接往裸 socket 写一段合法的 HTTP 响应原始字节。
 *   - **错误处理两个方向对称**：`clientSocket`/`backendSocket` 各自的 `'error'` 都要接住
 *     （否则一个没人监听的 `'error'` 事件会让 Node 直接抛出、可能打死整个进程，跟文件头
 *     `resolveStaticPath` 那段"畸形请求不能变成 uncaughtException"是同一类风险），且任意
 *     一端出错/彻底关闭都要把另一端也收掉，不能留下只有一半在跑的连接（socket 泄漏）。
 */
function proxyUpgrade(backendHost, backendPort, req, clientSocket, head, { instanceId }) {
  const hopCheck = checkAndAppendProxyBy(req.headers['x-forge-proxy-by'], instanceId);
  if (hopCheck.loop) {
    console.error(`[forge-web] proxy loop detected UPGRADE ${req.url}: x-forge-proxy-by=${hopCheck.chain}`);
    if (!clientSocket.destroyed) {
      clientSocket.end('HTTP/1.1 508 Loop Detected\r\nConnection: close\r\n\r\n');
    }
    return;
  }

  // 尽早接住 clientSocket 自己的 'error'——在还没建立 backend 连接之前这段时间，
  // 如果不接，一个客户端直接断连（ECONNRESET）就会变成未处理的 'error' 事件。
  clientSocket.on('error', () => {
    backendSocket.destroy();
  });

  const backendSocket = net.connect(backendPort, backendHost);

  backendSocket.on('error', () => {
    // backend 连不上/连接中途断开——尽力给 client 一个干净的失败响应，不是让它一直
    // 挂着等一个永远不会来的握手响应。`destroyed` 检查：如果 clientSocket 自己也已经
    // 断了（两边同时出错的场景），不要对一个已经死掉的 socket 再写数据。
    if (!clientSocket.destroyed) {
      clientSocket.end('HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n');
    }
    backendSocket.destroy();
  });

  // 'close' 只在一个 socket **彻底**关闭（不是半关闭）之后才触发，所以这里"收掉另一端"
  // 不会跟上面 pipe() 的半关闭语义打架——只有真正双向都结束了才会走到这一步。
  backendSocket.on('close', () => {
    if (!clientSocket.destroyed) clientSocket.destroy();
  });
  clientSocket.on('close', () => {
    if (!backendSocket.destroyed) backendSocket.destroy();
  });

  backendSocket.once('connect', () => {
    // 重建原始请求行 + 头部转发给 backend——`req.rawHeaders` 是"扁平化的
    // [key,value,key,value...]"数组（Node 保留原始大小写和重复头部的顺序，比
    // `req.headers` 那个已经被合并/小写化的对象更适合原样转发）。`head` 是 HTTP
    // 解析器在识别出这是一次 Upgrade 请求之前**已经预读、但属于升级后负载**的字节
    // （通常是空的，但协议上不保证——不能假设它总是空、把这一步省掉，那样极小概率
    // 会丢失 WS 握手后紧跟着就发送的第一帧数据）。
    // 跳过既有 `x-forge-proxy-by` 行并在末尾写入合并后的单行，防止多跳代理时跳数 1→3→7 指数膨胀。
    const requestLine = `${req.method} ${req.url} HTTP/${req.httpVersion}\r\n`;
    let headerLines = '';
    for (let i = 0; i < req.rawHeaders.length; i += 2) {
      if (req.rawHeaders[i].toLowerCase() === 'x-forge-proxy-by') continue;
      headerLines += `${req.rawHeaders[i]}: ${req.rawHeaders[i + 1]}\r\n`;
    }
    headerLines += `X-Forge-Proxy-By: ${hopCheck.headerValue}\r\n`;
    backendSocket.write(requestLine + headerLines + '\r\n');
    if (head && head.length > 0) backendSocket.write(head);

    // 双向裸字节泵——不理解 WS 帧格式，只管原样转发，见函数文档注释"半关闭"一节。
    clientSocket.pipe(backendSocket);
    backendSocket.pipe(clientSocket);
  });
}

/** 组装一个可直接 `.listen()` 的 http.Server；参数化方便测试注入临时 root/backend/agentOptions。 */
export function createForgeWebServer({ root, backendHost, backendPort, publicUrl = null, agentOptions = {} }) {
  // 归一化只做一次（不是每个请求算一遍）：它是进程级配置，请求之间不会变。
  const normalizedPublicUrl = normalizePublicUrl(publicUrl);
  if (publicUrl != null && normalizedPublicUrl === null) {
    console.error(`[forge-web] FORGE_PUBLIC_URL 配置非法（${JSON.stringify(publicUrl)}），按【未配置】处理：` +
      '/install.sh 与 /install.ps1 会原样发出占位符，下载者会拿到一个非法 URL。要求形如 '
      + 'https://你的公开域名（只允许 字母数字 . _ ~ : / [ ] -，且 scheme 必须小写）。');
  }

  const instanceId = crypto.randomUUID();
  const resolveBackendPort = () => (typeof backendPort === 'function' ? backendPort() : backendPort);
  const upstreamAgent = new http.Agent({
    keepAlive: true,
    keepAliveMsecs: agentOptions.keepAliveMsecs ?? 1_000,
    // 严格小于后端 manager 的 keepAliveTimeout (65_000ms)，留 5_000ms 安全裕量主动回收空闲连接；
    // Node http.Agent 内部 onTimeout 仅销毁 freeSockets 中的空闲连接，不销毁活跃 SSE / 30s 长轮询。
    timeout: agentOptions.timeout ?? 60_000,
    agentKeepAliveTimeoutBuffer: agentOptions.agentKeepAliveTimeoutBuffer ?? 5_000,
    maxSockets: agentOptions.maxSockets ?? Infinity,
    maxFreeSockets: agentOptions.maxFreeSockets ?? 64,
    scheduling: agentOptions.scheduling ?? 'lifo',
  });

  const server = http.createServer((req, res) => {
    if (isProxyPath(req.url)) {
      proxy(backendHost, resolveBackendPort(), req, res, { upstreamAgent, instanceId });
    } else {
      serveStatic(root, req, res, normalizedPublicUrl);
    }
  });
  // 对齐 manager/src/index.ts（65s / 66s），避免 5s 默认空闲超时导致 10s 心跳 runner 与 30s 续租 client 每轮断连。
  server.keepAliveTimeout = 65_000;
  server.headersTimeout = 66_000;
  server.on('close', () => {
    upstreamAgent.destroy();
  });

  server.on('upgrade', (req, socket, head) => {
    socket.on('error', () => {}); // 见 proxyUpgrade 内部注释，这里是双重保险防止极早期的 error 没人接
    if (!isProxyPath(req.url)) {
      // 不是我们代理的路径——明确回一个响应再关掉，不能什么都不做（那样客户端会一直
      // 挂着等一个永远不会来的握手响应，是我们在这整个改动里到处要堵的同一类"看起来
      // 像卡住"的坑）。
      socket.end('HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n');
      return;
    }
    proxyUpgrade(backendHost, resolveBackendPort(), req, socket, head, { instanceId });
  });

  return server;
}

// 直接 `node server.mjs` 启动时才真正监听端口；被测试 import 时不会有副作用。
if (import.meta.url === `file://${process.argv[1]}`) {
  // 安全网，不是主防线——`resolveStaticPath` 已经把已知的两个会抛异常的输入
  // （畸形编码、空字节）挡在源头，这里是防"还有没想到的第三种输入"。注册了这个
  // handler 之后 Node 就不会再对未捕获异常默认退出进程，只会打这一次请求（连接
  // 挂在那不会有响应，客户端看到的是超时/reset），其余请求照常处理，不是"进程带病
  // 硬撑"，是"单个请求失败不该拖垮整个服务"这条更基本的原则。
  process.on('uncaughtException', (err) => {
    console.error('[forge-web] uncaughtException（已拦截，进程继续运行）:', err);
  });

  const PORT = process.env.PORT || 80;
  const staticRoot = process.env.STATIC_ROOT || '/app/dist';
  const server = createForgeWebServer({
    root: staticRoot,
    backendHost: process.env.BACKEND_HOST || 'forge-manager',
    backendPort: Number(process.env.BACKEND_PORT || 7878),
    // 🔴 只从部署配置读，**不看任何请求头**（见 MANAGER_URL_PLACEHOLDER 那段注释）。
    publicUrl: process.env.FORGE_PUBLIC_URL,
  });
  server.listen(PORT, () => {
    // 打印 server.address().port（操作系统实际分配的端口），不是打印传入的 PORT 变量——
    // PORT=0 时请求的是"操作系统随便挑一个空闲端口"，此时两者不是同一个数，打印传入值
    // 会永远显示 0，日志失去意义（测试用子进程 spawn 起服务、从这行日志解析真实端口时
    // 就撞过这个坑）。
    const actualPort = server.address().port;
    const effectiveBackendHost = process.env.BACKEND_HOST || 'forge-manager';
    const effectiveBackendPort = Number(process.env.BACKEND_PORT || 7878);
    console.log(`[forge-web] listening on :${actualPort}, backend=${effectiveBackendHost}:${effectiveBackendPort}`);
    if (isLocalSelfLoopConfig(effectiveBackendHost, effectiveBackendPort, actualPort)) {
      console.error(
        `[forge-web] 🔴 配置自环告警：BACKEND_HOST:BACKEND_PORT (${effectiveBackendHost}:${effectiveBackendPort}) ` +
        `指向自身监听端口 :${actualPort}，所有反代请求将触发 508 Loop Detected，请检查 PORT / BACKEND_HOST / BACKEND_PORT 配置。`,
      );
    }
    // 这台 web 容器是什么版本——见 readWebBuildInfoLog 文档注释。缺文件时它自己会打一行
    // 明确的告警，不是这里判断"要不要打印"。
    console.log(readWebBuildInfoLog(staticRoot));
    // 启动时把"安装脚本的默认地址配没配"打出来：这是**部署期**就该看见的一件事，
    // 否则它只在有人去下载安装脚本时才以"客户端报错"的形式暴露，而那时没人会想到是
    // 这台容器的环境变量没设。注意这里用 normalizePublicUrl 的返回值而不是原始 env，
    // 打出来的是**实际生效**的那个值。
    const effPublicUrl = normalizePublicUrl(process.env.FORGE_PUBLIC_URL);
    if (effPublicUrl === null) {
      console.error('[forge-web] ⚠️ 未配置 FORGE_PUBLIC_URL（或配置非法）⇒ /install.sh 与 /install.ps1 会原样发出占位符，'
        + '下载者拿到的是一个非法 URL、安装器会在地址校验那一步报错。部署时请设 -e FORGE_PUBLIC_URL=https://<公开域名>');
    } else {
      console.log(`[forge-web] 安装脚本的默认 manager 地址 = ${effPublicUrl}`
        + (effPublicUrl.startsWith('http://') ? '（⚠️ 明文 http：客户端只放行 127.0.0.1/localhost，非本机会被 install-core 拒绝）' : ''));
    }
  });
}
