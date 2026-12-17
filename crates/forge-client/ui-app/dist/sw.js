// forge 本机构建观察台的 Service Worker。
//
// 🔴 只做网络直通，**刻意零缓存**：本页面是 SSE 实时日志/job 状态，缓存旧内容比没有 SW 更糟
// （会用一份过期的 job 列表盖住当前事实，而用户看不出那是缓存的）。
// ⚠️ 服务端测试断言本文件「含 fetch(event.request) 且不含 Cache Storage 相关 API」——
// 不要引入任何缓存 API。
// 🔴 写这条注释时踩过一次：第一版注释里把那个 API 的名字连点一起写了出来，
//    正好命中断言的负向子串，测试当场红。**负向子串断言也会被注释命中**——
//    写注释时别把被禁的字面量原样抄进来。
self.addEventListener('install', () => self.skipWaiting());
self.addEventListener('activate', (event) => event.waitUntil(self.clients.claim()));
self.addEventListener('fetch', (event) => event.respondWith(fetch(event.request)));
