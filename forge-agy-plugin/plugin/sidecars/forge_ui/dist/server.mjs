import{existsSync as G,readFileSync as I}from"node:fs";import{createServer as W,request as A}from"node:http";import{homedir as z}from"node:os";import{join as L,resolve as P}from"node:path";import{pathToFileURL as J}from"node:url";function H(e=process.env){let n=e.FORGE_HOME;if(n!=null&&n!=="")return n.replace(/[/\\]+$/,"");let r=e.HOME;if(r!=null&&r!=="")return`${r.replace(/[/\\]+$/,"")}/.forge`;let t=e.USERPROFILE;return t!=null&&t!==""?`${t.replace(/[/\\]+$/,"")}/.forge`:null}var m="127.0.0.1",R="forge_sidecar_token",Q=1500,q=3e4,V=new Set(["/favicon.ico","/preload.js","/manifest.json","/icon.svg","/icon-192.png","/icon-512.png","/sw.js"]);function Y(e){return V.has(e)||e.startsWith("/assets/")}function X(e){if(!e)return!1;let n=e.trim();if(n.startsWith("[")){let o=n.indexOf("]");return o<0?!1:n.slice(1,o).toLowerCase()==="::1"}let r=n.lastIndexOf(":"),t=(r>=0?n.slice(0,r):n).toLowerCase();return t==="127.0.0.1"||t==="localhost"}function K(e,n,r){if(!e||!r)return!1;for(let t of e.split(";")){let o=t.indexOf("=");if(o<=0)continue;let c=t.slice(0,o).trim(),s=t.slice(o+1).trim();if(c===n&&s===r)return!0}return!1}function Z(e,n){let r=e.headers["x-sidecar-token"];if(typeof r=="string"&&r.trim()!=="")return{token:r.trim(),fromQuery:!1};let t=n.searchParams.get("token")??n.searchParams.get("__agy_token");if(t!=null&&t.trim()!=="")return{token:t.trim(),fromQuery:!0};let o=typeof e.headers.cookie=="string"?e.headers.cookie:"";for(let c of o.split(";")){let s=c.indexOf("=");if(!(s<=0)&&c.slice(0,s).trim()===R){let T=c.slice(s+1).trim();if(T!=="")return{token:T,fromQuery:!1}}}return{token:"",fromQuery:!1}}function ee(e){let n=e.ANTIGRAVITY_APP_DATA_DIR?.trim(),r=[n?L(n,"lib","node_modules","sidecar_sdk","preload.js"):"",L(z(),".gemini","antigravity","lib","node_modules","sidecar_sdk","preload.js")].filter(Boolean);for(let t of r)try{if(G(t))return I(t,"utf8")}catch{}return""}function F(e){let n=H(e);if(!n)return{ok:!1,reason:"\u672A\u627E\u5230 FORGE_HOME \u76EE\u5F55",detail:"\u672A\u8BBE\u7F6E FORGE_HOME \u4E14\u65E0\u6CD5\u8BFB\u53D6 HOME / USERPROFILE"};let r=P(n,"ui.json"),t=null;try{let s=JSON.parse(I(r,"utf8"));typeof s.port=="number"&&Number.isFinite(s.port)&&s.port>0&&(t=s.port)}catch{t=null}if(t==null)return{ok:!1,reason:"\u672C\u673A forge daemon \u5C1A\u672A\u542F\u52A8",detail:`\u672A\u68C0\u6D4B\u5230\u6709\u6548\u7684 ${r}`};let o="",c=P(n,"ui.token");try{o=I(c,"utf8").trim()}catch{o=""}return o?{ok:!0,port:t,token:o}:{ok:!1,reason:"\u7F3A\u5C11 forge UI \u9274\u6743\u4EE4\u724C",detail:`${c} \u4E0D\u5B58\u5728\u6216\u4E3A\u7A7A`}}async function te(e){return new Promise(n=>{let r=A({hostname:m,port:e,path:"/api/health",method:"GET",headers:{Host:`${m}:${e}`},timeout:Q},t=>{t.resume();let o=t.statusCode??0;o>=200&&o<300?n({ready:!0,detail:null}):n({ready:!1,detail:`HTTP ${o}`})});r.on("timeout",()=>{r.destroy(new Error("health timeout"))}),r.on("error",t=>{n({ready:!1,detail:t.message})}),r.end()})}function D(e,n){let t=`
(function() {
  var params = new URLSearchParams(window.location.search);
  var activeToken = ${JSON.stringify(e)} || params.get('token') || params.get('__agy_token') || '';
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
})();`.trim(),o=n?`${n.replace(/<\/script/gi,"<\\/script")}
(function(){function keepOwnTheme(){if(document.body){document.body.style.background='';document.body.style.color='';document.body.style.fontFamily='';}}if(document.readyState==='loading'){document.addEventListener('DOMContentLoaded',keepOwnTheme);}else{keepOwnTheme();}})();`:"";return`<script data-forge-sidecar-bridge="1">
${t.replace(/<\/script/gi,"<\\/script")}
${o}
</script>`}function ne(e,n){let r=e.match(/<head(?:\s[^>]*)?>/i);if(r&&r.index!=null){let o=r.index+r[0].length;return`${e.slice(0,o)}
${n}${e.slice(o)}`}let t=e.match(/<html(?:\s[^>]*)?>/i);if(t&&t.index!=null){let o=t.index+t[0].length;return`${e.slice(0,o)}
${n}${e.slice(o)}`}return`${n}
${e}`}function j(e){return e.replace(/&/g,"&amp;").replace(/</g,"&lt;").replace(/>/g,"&gt;").replace(/"/g,"&quot;")}function M(e,n,r,t){return`<!doctype html>
<html lang="zh-CN">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>Forge UI - \u7B49\u5F85\u672C\u673A Daemon</title>
  ${D(r,t)}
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
    <h2>Forge UI \u7B49\u5F85\u8FDE\u63A5</h2>
    <p>${j(e)}\uFF08${j(n)}\uFF09</p>
    <p>\u5728\u7EC8\u7AEF\u8FD0\u884C\u4EFB\u4E00\u547D\u4EE4\u542F\u52A8\u672C\u673A daemon \u540E\uFF0C\u5F53\u524D\u9762\u677F\u4F1A\u81EA\u52A8\u8FDB\u5165\u5B8C\u6574 Forge UI\uFF1A</p>
    <code>forge ui --no-open</code>
    <code>forge daemon start</code>
    <div class="row">
      <button id="retry-btn" type="button">\u7ACB\u5373\u91CD\u8BD5</button>
      <span id="poll-status" class="status">\u6BCF 2 \u79D2\u81EA\u52A8\u68C0\u6D4B\u4E00\u6B21\u2026</span>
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
              if (statusEl) statusEl.textContent = 'daemon \u5DF2\u5C31\u7EEA\uFF0C\u6B63\u5728\u8FDB\u5165 Forge UI\u2026';
              window.location.reload();
              return;
            }
          }
        } catch (_) {}
      }
      if (retryBtn) {
        retryBtn.addEventListener('click', function() {
          if (statusEl) statusEl.textContent = '\u6B63\u5728\u68C0\u6D4B\u2026';
          void probe();
        });
      }
      window.setInterval(probe, 2000);
    })();
  </script>
</body>
</html>`}function x(e,n,r){let t=JSON.stringify(r);e.writeHead(n,{"Content-Type":"application/json; charset=utf-8","Cache-Control":"no-store"}),e.end(t)}function re(e){let n=new URL(e.toString());return n.searchParams.delete("token"),n.searchParams.delete("__agy_token"),n.searchParams.delete("conversationId"),`${n.pathname}${n.search}`}function $(e,n){if(e.startsWith("/api/")||e==="/api"||e.startsWith("/_forge_sidecar/"))return!0;let r=String(n.headers.accept??"").toLowerCase();return r.includes("application/json")||r.includes("text/event-stream")}function oe(e,n,r){let t={};for(let[o,c]of Object.entries(e)){if(c===void 0)continue;let s=o.toLowerCase();s==="host"||s==="cookie"||s==="connection"||s==="x-sidecar-token"||s==="accept-encoding"||(t[o]=c)}return t.host=`${m}:${n}`,t.cookie=`forge_ui_token=${r}`,t["accept-encoding"]="identity",t}function ie(e,n){let r=`http://127.0.0.1:${n}`,t=`http://localhost:${n}`;return e.startsWith(r)?e.slice(r.length)||"/":e.startsWith(t)?e.slice(t.length)||"/":e}async function se(e={}){let n=e.env??process.env,r=e.port??Number(n.ANTIGRAVITY_SIDECAR_WEB_PORT||0),t=e.token??(n.ANTIGRAVITY_SIDECAR_UI_TOKEN||""),o=e.preloadJs??ee(n),c=r,s=W(async(d,i)=>{if(!X(d.headers.host)){i.writeHead(403,{"Content-Type":"text/plain; charset=utf-8"}),i.end("Forbidden Host");return}let g=new URL(d.url||"/",`http://${m}:${c||80}`),h=g.pathname,S=(d.method||"GET").toUpperCase();if(S==="GET"&&h==="/favicon.ico"){i.writeHead(204,{"Content-Type":"image/x-icon"}),i.end();return}if(S==="GET"&&h==="/preload.js"){i.writeHead(200,{"Content-Type":"application/javascript; charset=utf-8","Cache-Control":"no-store"}),i.end(o);return}let{token:E,fromQuery:B}=Z(d,g);if(t!==""&&!Y(h)){let a=K(typeof d.headers.cookie=="string"?d.headers.cookie:void 0,R,t);if(E!==t&&!a){x(i,401,{error:"Unauthorized sidecar request"});return}}let f=t!==""&&B&&!$(h,d)?`${R}=${t}; Path=/; HttpOnly; SameSite=Lax`:null;if(S==="GET"&&h==="/_forge_sidecar/status"){let a=F(n);if(!a.ok){x(i,200,{ok:!0,daemonReady:!1,port:null,reason:a.reason,detail:a.detail});return}let l=await te(a.port);x(i,200,{ok:!0,daemonReady:l.ready,port:a.port,reason:l.ready?null:"forge daemon \u672A\u54CD\u5E94\u5065\u5EB7\u68C0\u67E5",detail:l.detail});return}let u=F(n);if(!u.ok){if($(h,d)){x(i,503,{error:u.reason,detail:u.detail});return}let a=M(u.reason,u.detail,t||E,o),l={"Content-Type":"text/html; charset=utf-8","Cache-Control":"no-store"};f&&(l["Set-Cookie"]=f),i.writeHead(200,l),i.end(a);return}let N=re(g),v=A({hostname:m,port:u.port,path:N,method:S,headers:oe(d.headers,u.port,u.token),timeout:q},a=>{let l=a.statusCode??502;if(String(a.headers["content-type"]??"").toLowerCase().includes("text/html")&&l>=200&&l<300){let y=[];a.on("data",p=>y.push(p)),a.on("end",()=>{let p=Buffer.concat(y).toString("utf8"),w=ne(p,D(t||E,o)),b={};for(let[U,C]of Object.entries(a.headers)){if(C===void 0)continue;let k=U.toLowerCase();k==="content-length"||k==="content-encoding"||k==="transfer-encoding"||k==="x-frame-options"||k==="content-security-policy"||k==="set-cookie"||(b[U]=C)}b["content-type"]="text/html; charset=utf-8",b["cache-control"]="no-store",f&&(b["set-cookie"]=f),i.writeHead(l,b),i.end(w)}),a.on("error",()=>{i.headersSent||i.writeHead(502,{"Content-Type":"text/plain; charset=utf-8"}),i.end("Upstream HTML stream error")});return}let _={};for(let[y,p]of Object.entries(a.headers)){if(p===void 0)continue;let w=y.toLowerCase();if(!(w==="x-frame-options"||w==="content-security-policy"||w==="set-cookie")){if(w==="location"&&typeof p=="string"){_[y]=ie(p,u.port);continue}_[y]=p}}f&&(_["set-cookie"]=f),i.writeHead(l,_),a.pipe(i)});v.on("timeout",()=>{v.destroy(new Error("Upstream request timeout"))}),v.on("error",a=>{if(i.headersSent){i.destroy();return}if($(h,d)){x(i,503,{error:"\u65E0\u6CD5\u8FDE\u63A5\u672C\u673A forge daemon",detail:a.message});return}let l=M("\u65E0\u6CD5\u8FDE\u63A5\u672C\u673A forge daemon",a.message,t||E,o),O={"Content-Type":"text/html; charset=utf-8","Cache-Control":"no-store"};f&&(O["Set-Cookie"]=f),i.writeHead(200,O),i.end(l)}),d.on("aborted",()=>{v.destroy()}),d.pipe(v)});return await new Promise((d,i)=>{s.once("error",i),s.listen(r,m,()=>{s.off("error",i);let g=s.address();c=typeof g=="object"&&g?g.port:r,d()})}),{server:s,port:c,token:t,close:()=>new Promise(d=>{s.close(()=>d()),s.closeAllConnections?.()})}}var ae=typeof process.argv[1]=="string"&&process.argv[1]!==""&&J(P(process.argv[1])).href===import.meta.url;ae&&se().then(e=>{process.stdout.write(`[forge-ui-sidecar] listening on http://${m}:${e.port}
`)},e=>{process.stderr.write(`[forge-ui-sidecar] \u542F\u52A8\u5931\u8D25: ${e instanceof Error?e.stack??e.message:String(e)}
`),process.exit(1)});export{se as startForgeUiSidecarServer};
