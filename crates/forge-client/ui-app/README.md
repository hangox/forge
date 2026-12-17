# forge-client/ui-app —— 本机构建观察台的前端工程

daemon 内嵌的「本机构建观察台」页面。**改页面改这里**，不要去找 dist/ 里的东西。

- 技术栈：React 19 + Vite 8 + TypeScript 6 + Tailwind v4（`@tailwindcss/vite`）
- 产物：`dist/`，由 `../src/ui/mod.rs` 里的 `rust-embed` 在**编译期**嵌进 `forge` 二进制
- 数据源：只有 `~/.forge/history/<jobId>/` 三件套（meta.json / events.ndjson / build.log），
  UI 是这些磁盘事实的**只读投影**；唯一的写操作是「重跑」，且命令只从 meta.json 读

---

## 1. 构建（🔴 两步，顺序不能反）

```bash
cd crates/forge-client/ui-app
npm install
npm run build          # = tsc -b && vite build  → 产出 dist/
cd ../../..
cargo build -p forge-client   # rust-embed 把 dist/ 嵌进二进制
```

**为什么是两步**：`dist/` 用 `rust-embed` **编译期**嵌入，所以它必须先存在于磁盘上。
**`dist/` 是入库的**（`.gitignore` 里那条解释了这个例外：`build-client-linux` /
`build-client-macos` 两个发布 job 只跑 cargo 不跑 npm，不入库它们会在**打 tag 时**编译期失败）。
⇒ **改完前端必须 `npm run build` 并把 `dist/` 一起提交**，漏了 CI 的新鲜度闸门
（`test-client-ui` job 里的 `git status --porcelain`）会红。

- 从这个 worktree **第一次**构建时 `npm install` 是必需的；`dist/` 已在库里，一般不用重建。
- 万一 `dist/` 不存在（比如被手工删了），`cargo build -p forge-client` 会**当场编译失败**
  （rust-embed 的 `#[folder = "ui-app/dist"]` 在目录不存在时是编译期硬错误）。
  这是有意的：失败必须发生在编译期、且必须响，而不是运行时给用户一个空页面。

## 2. 校验与测试

```bash
npm run typecheck   # = tsc -b，只查类型不产出（想单独查时用）
npm test            # = vitest run
```

- **类型检查不是可选项**：`npm run build` 的第一步就是 `tsc -b`，所以"照上面两步构建"
  必然经过类型检查；`typecheck` 只是让你能单独跑它而不产出 dist。
  （实测：故意写一个类型错误 / 同一模块内重复的函数声明，`npm run build` 当场非零退出。）
  ⚠️ 这也是**旧页面那条 `node --check` 语法闸的替代**：那条测试（`page_js_is_syntactically_wellformed_and_uniquely_defined`）
  守的是「整页 JS 解析失败但测试全绿」那次事故（a045d7e）；模块化之后，
  重复声明/语法错误由 `tsc` 在编译期直接拦下，覆盖面只强不弱。
- `npm test` 是 vitest：纯逻辑（格式化、路由、ANSI、日志缓冲、状态判定、可见窗口）
  与组件接线（`useJobLog` 的 React effect 顺序、`useDiag` 的惰性解析、防重按钮）都在里面。
- **两者都在 CI 里**：`.gitlab-ci.yml` 的 `test-client-ui` job（MR + main，与其它 test job 同款
  规则）跑的就是 `npm ci && npm run build && npm test`，外加一条 **`dist/` 新鲜度闸门**
  （rebuild 后 `dist/` 有任何改动就红——防"改了 src 忘记重建"和"有人手改 dist"两种漂移）。
  构建产物跨平台字节一致（已提交的 dist 是 macOS 上构建的；在**与 CI 同款同架构**的容器里
  —— `node:22` = Debian/glibc + `--platform linux/amd64` —— 重建后三个产物 sha256 逐字节相同），
  所以这条闸门不会因平台/架构差异假红。复跑：`scripts/verify-ci-job-locally.sh`

## 3. 开发模式（连真实 daemon）

```bash
# 终端 1：起 daemon（它的 UI server 只 bind 127.0.0.1，端口默认 7998、被占则顺延到 8017）
forge daemon run

# 终端 2：拿端口与 token，起 vite（vite.config.ts 会把这些路径代理到 daemon）
cat ~/.forge/ui.json          # {"port": ...}
FORGE_UI_PORT=<上面那个端口> npm run dev
```

vite 代理的路径清单在 `vite.config.ts` 的 `DAEMON_ROUTES`——**加 daemon 路由时要同步它**，
漏掉的那条在 dev 下会落到 vite 自己的 SPA fallback 上返回 HTML，现象是"数据莫名其妙是空的"。

## 4. 目录

```
src/
  main.tsx           入口（挂载 App；?selftest=perf 的探针在这里起）
  App.tsx            组装：路由 / 选中态 / 标签页 / 各 hook 接线
  index.css          🔴 样式沿用旧页面的语义类（.job / .st-* / .log-line …），视觉零回归；
                     Tailwind v4 已接线（@import + vite 插件），皮肤任务可直接用工具类
  lib/               纯逻辑（可单测）：format / ansi / route / status / network /
                     log-buffer / viewport / api / clipboard / types
  hooks/             useJobs(3s 轮询) / useJobEvents(SSE) / useJobLog(SSE+攒批) /
                     useDiag(raw+SSE+惰性解析) / useRoute / useNow
  components/        Header / Sidebar(+Resizer) / Subhead / Tabs / OverviewPane /
                     LogPane / DiagPane / Feedback(toast+确认框) / GroupBuildButton / useCopy
  selftest/perf.ts   ?selftest=perf 的主线程探测
public/              PWA 资产（manifest.json / icon.svg / icon-192.png / icon-512.png / sw.js），
                     vite 原样拷进 dist/，服务端按 `/manifest.json` 等固定路径提供
```

## 5. 服务端契约（改前端时会撞上的硬约束）

路由表、鉴权与 CSRF 全在 `../src/ui/mod.rs`（那是真相源，这里只是摘要）：

- 页面里的所有请求都是**同源**的：cookie 是 `SameSite=Strict`，写端点还要
  `Sec-Fetch-Site: same-origin` + 自定义头 `X-Forge-UI`（跨站请求带不了自定义头）。
  **别给任何请求加跨域/baseURL 配置**，那会把安全模型的前三条一次作废。
- Vite 产出的 `/assets/index-<hash>.{js,css}` 由 `spa_fallback` 从同一份嵌入表提供；
  `index.html` 里对它们的引用必须是**绝对路径**（`base: '/'` 就是为此）。
- `index.html` 的 `<title>` 是**服务端测试的判据**（断言深链返回的页面含「forge 构建观察台」），
  改标题要一起改断言。
- `public/sw.js` 必须保持"网络直通、零缓存"，且**不要在里面写出缓存 API 的名字**——
  服务端有负向子串断言，连注释里出现都会让它红（踩过一次）。

## 6. 迁移对照：原来的页内测试现在由什么守

单文件 `index.html` 时代，`crates/forge-client/src/ui/mod.rs` 里有 **9 条**「把 JS 从
index.html 里正则抠出来喂给 node」的测试（`page_*`）。它们随前端工程化整体删除，判据迁到
vitest。**这张表是给复查用的线索**：查「原来那条断言现在谁在守、期望值有没有被放宽」。

**第 10 条是同步 main 时新迁入的**（2026-09-11）：main 于 09-10 加了「同步进度面板」
（`96393a76`/`5e902f0c`），那条 Rust 契约测试诞生在本分支分叉之后，不在上面 9 条的迁移范围里，
所以单列在表格最后一行。它的被测对象是已删除的 `index.html`，判据改用**真渲染**接管。

结构与 reviewer 复核时用的那张表一致（原测试 → 新位置 → 判定），**判定按当前真实进度写**。
三条判读前提：

- **源码子串断言**（`html.contains("…")`）在新架构里**没有逐条对应物**——它的判据是
  "源码里出现过这个字符串"，模块化之后这层对应关系不存在了。这类一律换成**行为断言**。
- 凡是「多个 effect / 事件 / URL 共同决定的行为」，判据必须落在**页面级**
  （`src/App.test.tsx`，渲染整个 App + 派发真事件）。纯函数单测挡不住这类——`?job=` 兼容
  就是这么坏了一轮而测试全绿的。
- 🔴 **「覆盖」必须区分强度**，两种不一样，不要笼统写"覆盖了"：
  **CI** = `vitest`（`test-client-ui` job，MR/main 都跑）+ `tsc -b` + 新鲜度闸门 ⇒ **进发布闸门**；
  **手动 E2E** = `scripts/e2e-local-ui.cjs`，**不在 CI 里**，要人跑才有 ⇒ **它不能当闸门**。

| 原 Rust 测试（main） | 现在在哪 | 判定 |
|---|---|---|
| `page_js_is_syntactically_wellformed_and_uniquely_defined`<br>①顶层函数名唯一 ②括号配平 ③`node --check` | **删除** → `tsc -b`（`npm run build` 第一步，CI 真跑） | ✅ **判据更强**：同模块重复声明 TS2323、类型错误 TS2322 都非零退出（实测）。（②当年就放弃了，不是本轮丢的） |
| `page_time_format_boundaries`（25 条断言） | `lib/format.test.ts` + `lib/route.test.ts` | ✅ **逐条一致**：`59999`/`59949`/`48h`/`30h`/`NaN`/`Infinity`/`7*86400`/跨年带年份/`%2F` 单段/`-/sess_1`/`1048575`/`8388608`/`1073741823` 全在（另有增补：负数、null、undefined）。**CI** |
| `page_diag_lazy_parsing_memory_guard`<br>①78628 行 ②`domRows∈[10,80]` ③`diagParsed<200` ④注释钉「`diagSeen` 有意跨全量行保留」 | `hooks/useDiag.test.tsx`（惰性 + 跨分块）+ `lib/viewport.test.ts`（窗口上界）+ E2E ⑦c（规模） | ✅ ③**变强**（已解析项数 = 0，而非 <200）；①由合成数据集补回同量级（78635 条）；②参数化 + E2E DOM 行数；④的语义由「跨 4000 行分块 `seen` 不重置」承接（mutation 验过）。⚠️ 合成数据是均匀分布（生成器头部已声明）；E2E 部分**仅手动** |
| `page_job_query_compat_and_deselect_invariant`<br>A `?job=` 页面级选中<br>B `selectJob→applyRoute` 后 `selected===null` + `diagGen` 递增 + `diagState==='idle'` | `App.test.tsx`（4 条页面级）+ `hooks/useRoute.test.ts`（6 条纯函数）+ `hooks/useDiag.test.tsx`（世代守卫 + 回 idle） | ✅ A **更强**（真冲突 URL + URL 自愈断言）；`diagGen` 由「晚到 fetch 被丢弃」承接；`diagState==='idle'` 由「加载完成 → jobId 变 null → 回 idle」承接（mutation 验过）。**CI**（E2E 另有 `?job=` 两条，仅手动） |
| `page_group_build_picks_newest_...`<br>A 选源 3 条 B CSRF C 双击 D 取消可复用 | `lib/status.test.ts` + `lib/api.test.ts` + `components/GroupBuildButton.test.tsx` + `App.test.tsx`（选源→发哪个 id 的接线） | ✅ 四条一一对应；A 的**乱序判别**（"第一个有 command" vs "最新有 command"）保留；"端到端接线被拆成三段、无人连起来"那处已由 `App.test.tsx` 补上（mutation 验过）。**CI** |
| `page_log_maximize_is_page_local_and_esc_reversible`<br>①不调 Fullscreen ②CSS 覆盖层 ③Esc 在 modal 未开时收起 ④文案 + aria 同步 | `App.test.tsx`（4 条）+ E2E | ✅ 四条全有：`document.fullscreenElement===null` / class / **Esc 两级优先级**（比原来强）/ `⛶ 收起`·`⛶ 展开` + `aria-pressed` 都断言了（mutation 验过）。**CI**（E2E 另有一条旁证，仅手动） |
| `page_modal_backdrop_grace_...`<br>①250 常量 ②纯函数 4 点 ③**监听器必须真的调它** | `lib/viewport.test.ts`（纯函数）+ `App.test.tsx`（真 `MouseEvent` 打在遮罩上） | ✅ 三层都在（mutation：拆掉监听器里的宽限判定 ⇒ 红）。**CI** |
| `page_log_auto_scroll_and_server_truncation_states`<br>①**监听器必须绑 `#pane-log`** ②pane 几何 2 点 ③`meta.truncated` 文案 ④`updateLogTruncation` 的 DOM 效果 | `lib/viewport.test.ts`（①②③纯函数）+ `App.test.tsx`（滚动接线 + 截断提示条 DOM） | ✅ 四条全有：`onScroll` 摘掉 ⇒ 红；**④ 由真渲染补齐**（提示条在/不在 DOM、复制按钮可用性、两层截断文案同时成立，mutation 验过）。**CI** |
| `page_line_handler_only_enqueues_and_schedules`（6 条，含 3 条源码否决） | `lib/log-buffer.test.ts` + `App.test.tsx` + E2E ⑩ | ✅ ①入队+排程 ②不得 `ansiToHtml(` → "一帧只解析新增" ③不得 `.innerHTML` → "**节点身份不变**"（比源码子串强） ④`insertAdjacentHTML` → 同上 ⑤渲染缓存不重解析 → "原始行与渲染结果逐项对齐" ⑥`runRenderSelfTest` 保留 → E2E ⑩（**但 E2E 不在 CI**）。**CI**（⑤的前四者） |
| **`sync_progress_ui_contract_keeps_panel_and_single_timeline_row`**<br>10 条（**来自 main 09-10，不在上面 9 条的迁移范围内**）：①面板存在 ②在 tabs 外、日志页也可见 ③时间线摘要函数 ④首次出现位置占位并就地更新 ⑤elapsed 在两条事件之间继续走字 ⑥`applying` 文案 ⑦`preparing` 文案 ⑧终态 status 收起面板 ⑨终态清空进行中面板 ⑩切路由清理 ticker | **新增** `components/SyncPanel.test.tsx`（7 条真渲染）+ `lib/network.test.ts`（`activeSyncProgress` 4 条 / `syncProgressSummary` 4 条 / `timelineRows` 的同步行 5 条） | ✅ 十条全有对应。③⑩ 在新架构里**结构性消失**：摘要就是 `syncProgressSummary`；ticker 换成 `useNow(1000)`（没有 interval 可泄漏），切 job 时 `envelopes` 一换派生值自己归零——不再需要手动 `clearInterval`。<br>🔴 **一处刻意收紧（不是等价搬迁）**：旧 `onEnvelope` 对 `sync_progress` 是**无条件覆盖**，终态之后迟到的进度事件会把面板**重新打开**；而同一次提交（`5e902f0c`）里时间线那侧已有 `syncClosed` 守卫挡着——同一份数据两处语义不一致。现在统一为**终态即永久关闭**（`activeSyncProgress` 的 `closed` 标志），由 `lib/network.test.ts` 里那条逐类枚举终态的用例钉住。<br>**CI** |

**另外两条不是从旧测试搬的**——是工程化过程中 mutation 打出来的新缺陷的回归钉，单列：

| 新钉 | 在哪 | 守什么 |
|---|---|---|
| 子先父后 | `hooks/useJobLog.test.tsx` | React effect 子先父后：挂载帧往日志管线灌的行会被父 effect 的 reset 清掉（实测 `flushCount: 0`）。撤掉修复 ⇒ 红 |
| 世代守卫 + 跨分块重复 | `hooks/useDiag.test.tsx` | 换 job 后旧 job 晚到的 fetch 必须被丢弃；`seen` 表不按扫描分块重置（两条重复刻意跨 4000 行边界）。两处 mutation 各自验过 |

**结论（reviewer 的敌意命题核实）**：对着 `git show main:...mod.rs` 的原始断言逐条查完，
**没有任何期望值被放宽，只有增补**。

脚本（`scripts/`，都不在 CI 里，需要时手跑）：
- `e2e-local-ui.cjs` 浏览器端到端（**真构建版**，2026-09-12 重写）：经界面发起真实构建，覆盖
  对话框/presets 禁用态、乐观插入、日志实时接收、产物卡、失败卡 actionHint、取消、清理对话框。
  需要一台在跑的 daemon + 可用 runner；`B`/`T`/`CWD` 必填，`TASK_OK`/`TASK_HOOKS`/`TASK_PREPARE`
  可选（不设则该组**可见地跳过**，退出码 3 与"全过"的 0 区分开）；
- `make-synthetic-big-job.cjs` 生成 78k 量级合成数据集（**不能替代** `useDiag.test.tsx`
  的惰性解析单测，两者互补）；
- `mutation-selftest-render.sh` `?selftest=render` 判据的 mutation 复现；
- `mutation-selftest-modal.sh` `?selftest=modal` 判据的 mutation 复现——守的是**确认框横向
  不撑破卡片**（消息体里常有长 cwd / 长命令；判据与理由在 `src/selftest/modal-overflow.ts`）。
  **不需要 daemon**（只依赖打包好的 `dist/`），四档里 `tall` 是**假红哨兵**（两个状态都必须绿）。
  ⚠️ **这条防线只有一条宽**：mutation 的红集全部来自 `cardNoHScroll`（`confirmInsideCard` 只在
  `cwd`/`cmd` 两档红），而 `msgNoHOverflow`/`confirmReachable`/`messageIntact` 在两个状态下**都是绿的**
  ⇒ 那三条守的是**另外**的错误实现（`nowrap + ellipsis`、消息被删掉），不构成本轮红集（§㊸）；
- `ansi-osc-offbyone-evidence.mjs` ANSI OSC off-by-one 的字节级对照；
- `verify-ci-job-locally.sh` 用 CI 同款镜像把 `test-client-ui` job 完整跑一遍（可复跑，
  用来验证新加的 CI job 与 dist 新鲜度闸门）。

## 7. 已知问题（qa 黑盒验收提出，team-lead 2026-09-11 定性为**本轮不修**，不是"没发现"）

写在这里而不是只留在对话里：这两条的**实现**都在本子系统内，下一个改这块的人会路过这份文件
（§㊹：记录写在没人会路过的地方等于没记）。

1. **大日志只显示尾部 64KB，而 `truncated:false` 时界面没有任何提示。**
   现象：用户可能把日志页的「1041 行」误当成全部输出。
   定性：**继承自旧页面的既有行为**，不是本次迁移引入。两侧原文已核（reviewer 复核时取的）：
   ```
   旧（1175c57 的 index.html）
     :542  loadDetail() 里无条件调 startLogStream(id)   ← 选中 job 就起流，与"有没有打开日志 tab"无关
     :691  function startLogStream(id) {
     :692    if (!detail) return;                        ← 唯一的守卫
     :695    logOffset = Math.max(0, total - 65536);      ← 起点公式，无任何分支
   新（src/hooks/useJobLog.ts）
     :111  return Math.max(0, buildLogBytes - 65536)
           调用点 useJobLog(selected, detail ? initialLogOffset(...) : null) —— 守卫形状同旧版
   ```
   ⇒ 起点公式、守卫条件、调用时机（每次选中 job）三处一致。⚠️ 注意旧页面**即使从没打开过日志
   tab 也会起这条流**——所以"看起来只在你打开日志页时才这样"是错觉，别照这个方向排查。
   ⚠️ 真要修的话注意：`meta.truncated` 表达的是"采集层截断"，与"UI 只拉了尾部"是**两件事**，
   现在的 `logTruncationInfo` 只反映前者——别把它当成同一个信号扩写。

2. ✅ **已修（2026-09-11，docs/client/13 §四 阶段 0.3）。** 原文保留在下面，作为当时的现场。

   ~~**重跑一个 cwd 已被删除的历史 job，服务端返回裸 500。**~~
   ~~根因在 `mod.rs` 的 `rerun` handler：`Command::current_dir(不存在的目录)` ⇒ spawn ENOENT ⇒
   落到 `INTERNAL_SERVER_ERROR` + 一行英文 errno 文本；**不是重跑逻辑本身的缺陷**。~~
   ~~⚠️ 修的话方向是"spawn 前先确认 cwd 存在、给出可读的冲突语义"（409 还是 500 要看产品口径），
   不要在 UI 侧猜着兜。~~

   现在的行为（服务端 `ui/mod.rs` 的 `spawn_forge`，cwd 校验在起进程**之前**）：**409** +
   `{"ok":false,"error":"工作目录不存在或不是一个目录：<路径>（这条历史记录的工作目录已被删除或移动，无法重跑）"}`。
   ⇒ 前端按 `ok:false` 分支渲染 `error` 即可，**不要在 UI 侧猜着兜**（口径与上面那条警告一致）。
   ⚠️ 同一轮里重跑的**成功**响应形状也变了：`{ok:true, runId, spawnedPid}`（老的是
   `{ok:true, spawnedPid, command}`）——`runId` 是预分配的运行 id，用来关联乐观插入的那一行。

   🔴 **`rerun` 的 409 有【三种成因】——按状态码写死一句文案一定会漏**（2026-09-12 由
   dev-web-shell 报出、我在 `ui/mod.rs` 逐条核过）：

   | 触发 | 服务端文案 | 响应体 |
   |---|---|---|
   | cwd 被删/移走（`SpawnForgeError::CwdMissing`） | `工作目录不存在或不是一个目录：<路径>（…无法重跑）` | **JSON** `{"ok":false,"error":…}` |
   | meta 里没有 cwd（`JobAccessError::NoCwd`，曾走 `ui/mod.rs:1532`） | `meta 里没有可用的 cwd` | **JSON**（统一前是纯文本） |
   | meta 里没有可重跑的命令（`rerun_argv` = None，曾走 `ui/mod.rs:1467-1470`） | `meta 里没有可重跑的命令（既没有 forgeArgv 也没有 command）` | **JSON**（统一前是纯文本） |

   ✅ **响应体已统一（2026-09-12）**：基础形状只有**一个**构造点 `failure_body()`
   （`SpawnForgeError::body()` 也走它）⇒ 三档**都是** JSON `{"ok":false,"error":"…"}`，
   **消费方读 `error` 字段即可拿到人话**，**不需要"两种形态都试"、更不要写 content-type 分支**
   （那句话在统一之前是对的，现在会变成一段永远走不到的死代码）。
   ⚠️ 顺带说明为什么要有那个构造点：统一之前 `SpawnForgeError` 与 `failure()` **各写了一遍**
   `{"ok":false,"error":…}`——**靠约定一致**；于是有人据此推断"三档同属一个构造点、验一档即代表三档"，
   **那个推断当时是错的**（三档走两个构造点）。抽成一个之后它才成立。
   ⚠️ 只按状态码写死一句文案是**已知会给出错理由**的做法（§㉞：说了但说错了比不说糟）——
   用户拿到的"下一步"会是错的（撞上"cwd 被删"却被告知"没有可重跑的 command"）。
   ⚠️ **还没统一的（下列端点的失败体仍是纯文本，别把上面的结论外推）**：
   `POST /api/builds` 的 400/409（`command`+`task` 同给或都不给、cwd 校验、task 不存在）与
   `POST …/reveal` 的 404/501。要统一时说一声，同一套 `failure()` 接上去即可。

   📌 **CSRF 403 的文案现在自己带下一步**（同一天）：`缺少写端点要求的同源凭据（需要
   `Sec-Fetch-Site: same-origin` 与自定义头 `X-Forge-UI`）——从本页操作请刷新后重试；
   直接用脚本调这套接口请补上这两个头`。**5 个写端点共用这一句**（`csrf_forbidden()`）。
   ⚠️ 点名这两个头**不削弱安全模型**：防线是"跨站页面设不上自定义头 + 带不出 `Sec-Fetch-Site`"，
   不是"头的名字是秘密"——它们本来就写在模块头、本文件与 `ui-app/src/lib/api.ts` 里。
   （界面侧原来那句"勿用脚本直调"已删——那句指路属服务端口径，**不该由界面猜着兜**。）

   🔴 **但"只渲染 `error`"这条对另一类失败不成立**（2026-09-12 补，起因是前端同学问出来的）：
   `error` 是**一句人话**，**不含原因**；原因只在 `stderr` 字段里（原始输出）。典型：
   ```
   cancel 一个 succeeded 的构建 → 409 {"ok":false,"exitCode":2,
       "error":"forge 进程启动后立刻退出（退出码 2），这次操作没有完成",
       "stderr":"✕ 取消被拒绝: HTTP 409 ALREADY_TERMINAL: ALREADY_TERMINAL"}
   ```
   ⇒ **`stderr` 必须渲染出来**（可折叠），否则用户只看到"退出码 2 + 一句没有原因的话"，
   而 `ALREADY_TERMINAL` 这类只有一个出口的机器码正是排查与报障要用的东西。
   ⇒ 分工是刻意的：`error` = 做什么（人话）、`stderr` = 查什么（原始事实，**可能为空**——
   为空时服务端已尽量退到子进程 stdout 兜底，见下）。

   🔴 **状态码按「该不该重试」分档**（2026-09-12 定，服务端 `SpawnForgeError::status`）：
   界面**不要**把非 2xx 一律当"服务端故障"渲染（那会引导用户去重试一个注定再败的动作）。
   | 档 | 何时 | 界面该说什么 |
   |---|---|---|
   | **409** | 子进程退出码 **2（`Usage`）或 1（`RemoteFailure`）**：确定性否决、重试必定再败 | 说清"为什么不行"（用 `stderr`），**不要**给重试按钮 |
   | **503** | 退出码 **4（`NotReady`）**：请求合法、目标此刻不存在，**稍后重试会成功** | 可以说"稍后再试" |
   ⚠️ **503 这一档今天可能到不了**（未核实，如实标注）：能给出 4 的是协议里标 retryable 的码
   （`cli/mod.rs` 明列 LOGS_NOT_STARTED / WORKSPACE_RESERVED/LOCKED / ALREADY_RESERVED /
   NEED_OBJECTS 等），而 `cancel`/`attach` 这两条路径上是否真的会给出 4，**没有核实过**
   （一个曾以为可行的来源已被源码否掉：`attach` 的日志回放把失败吞成 warn，变不出 4）。
   消费方按表实现即可（多这一档不亏），但别据此断言"这条路上一定会遇到 503"。
   | **5xx** | 起进程这一步就失败（拿不到可执行文件 / 传输层错误 / 信号 / 未知码） | 这才是真的服务端故障 |
   ⇒ 与本节第 2 条开头那件事**不是同一条**（那条是"操作其实成功了却报失败"，判据用错；
   本条是"确实被拒绝，但用 5xx 表达状态冲突"）。**别把两条合并成一条。**
   ⚠️ **本表是给"按状态码分支"的消费方看的**（例如 AS 插件）——**它不描述本页前端**。
   🔴 **不要在本文件里替前端断言"它的内部判据是什么"**（2026-09-12 我这么错过一次，改正留着当先例）：
   我当时按一句转述写下"本页成功判据是 body 的 `ok === true`、没有任何状态码分支点"——
   而**本树里根本没有那个函数**（复核者逐条 grep 后指出，我自己用 python 重扫确认）。
   根因是**两边说的不是同一棵树**：`ui-app/src/` 正在另一条分支上重写，而这份 README 与它会
   **一起合并** ⇒ 从这边描述那边的内部实现，今天对、合并后也未必对。
   ⇒ **要断言前端行为，去看代码本身**（本树此刻的事实，仅供参考、不要当契约）：
   `lib/api.ts:13`/`:63` 是 `if (!r.ok) throw`；`App.tsx:122` 与 `GroupBuildButton.tsx:50`
   用 `Response.ok` 判成败；`GroupBuildButton.tsx:54`/`:57` 另有 `409`/`403` 两条分档分支；
   **本树没有任何 cancel/attach 的界面接线**。
   ⇒ 可操作的那一条：**要改"分档行为"，改的是 `ui-app/src/` 里的代码，不是这张表**——
   服务端改了状态码，本页**不会**自动跟着变（现在 `409` 与 `500` 在本页眼里都是"非 2xx"）。
   ⚠️ 但**别把这张表读成"状态码不重要"**：对不共享本页约定的消费方（插件、脚本、别的语言写的
   客户端），状态码是唯一的重试信号。

   ⚠️ **cancel / attach 的成功体只表示"已发起"**：这两个子命令可能还在跑（窗口内没等到终态信号
   就回 `ok:true`；**窗口按目标状态分档**，见下——目标仍在跑 2 秒、目标已终态 15 秒），
   界面的职责是**轮询 job 状态到终态**（设计稿的「取消中…」那套），
   不要把 `ok:true` 读成"操作已完成"。反过来，`ok:false` + `exitCode` 才是"命令跑了、它自己
   报了失败"。逐状态对照（源码核实，`cli/attach.rs::finish_terminal` 与
   `manager/src/lib/job-actions.ts`）：
   | 动作 | 目标状态 | 结果 |
   |---|---|---|
   | cancel | canceled | **成功**（manager 刻意幂等，不是 `ALREADY_TERMINAL`） |
   | cancel | 其它终态（succeeded/failed/expired） | 失败 `ALREADY_TERMINAL`，退出码 2 |
   | attach | succeeded | 成功，退出码 0 |
   | attach | canceled / expired | 失败，退出码 1（原因在 stdout，已由服务端兜进 `stderr`） |
   | attach | failed | 同上；**目标已终态 ⇒ 15 秒窗口**，所以正常会拿到 409——只有回放本身超过 15 秒才会回 200（见下） |

   ✅ **机制已确认**（2026-09-12，源码 + 两条真机实测互证——本条此前写着"待证据"，不再需要）：
   `cli/attach.rs::finish_terminal` 里 `Succeeded` / `Failed` 两档会先做一次
   `replay_history_logs()`（**走 manager 代理的网络回放**，`:480` / `:493`），而
   `Expired` / `Canceled` 两档**没有回放**，直接打文案并返回退出码 1（`:512` / `:522`）。
   ⇒ 这个"两档表现不一致"正好对上实测的两种形态：
   - `attach → canceled`：不回放 ⇒ 窗口内就以 1 退出 ⇒ 拿到 **409 + `exitCode:1` + 原因**；
   - `attach → failed`：先回放（实测 **2.10s**）。在**旧的 2 秒窗口**下它只差约 100ms 就来不及，
     于是同一个用户动作**时对时错**：有时回 200（"已发起"，而它本来就是终态 ⇒ 用户什么都没学到），
     有时回 409 + `exitCode:1` + 原因。
   ⇒ **两种情况下 200 都是设计行为，不是缺陷**；它的真含义是"窗口内没等到终态信号"，
   **不是"操作成功"**。界面照上面那条"轮询到终态"处理即可。
   ⚠️ **置信度如实标注**：源码那一半是直接读出来的；"回放就是那 2.10s 的成因"是由
   "只有这两档有回放"与"只有这两档实测超窗口"**对应起来**推定的，**没有单独给回放本身计时**。
   ✅ **已修（2026-09-12）：窗口按「目标是不是已终态」分档。**
   - 目标**已终态** ⇒ **15 秒**窗口：这次操作只是**收尾/回放**，用时秒级且有界（构建早结束了），
     等得起 ⇒ 把**真结果**拿到手（409 + `exitCode` + 原因），而不是掷一次骰子；
   - 目标**仍在跑** ⇒ **保持 2 秒**：不能等（可能几十分钟），此时 200 的含义"已发起"是准确的。
   ⇒ 于是 `attach → failed`（目标已终态）**正常会回 409**；只有回放本身超过 15 秒才会退回 200。
   ⇒ **15 秒是上界不是期望耗时**：正常路径在子进程退出那一刻就返回（实测 ~2.1s）。

2b. ✅ **已修（2026-09-12）。** 症状：`forge attach` 一个**已终态**的构建后，那条记录的
   `finishedAt` 被推成"attach 的时刻"，界面把「已用时长」算成"从开始到现在"（实测三条真实记录
   被推到几小时），总览 KPI 的「平均耗时」一并被拉高。根因在 `ide/file_sink.rs`：
   `cli/attach.rs::finish_terminal` 对已终态的目标会再发一条 `Completed`（回放形态），
   而 sink 把它当新信息、把 `finished_at` 写成"现在"。修法 = **终态时间戳定稿**：
   磁盘上已有 `finished_at` 就当作已定稿，不允许被后续终态事件覆盖（`SinkState::finished_at_final`）。
   ⚠️ 界面上**旧记录**里被推后的时间戳不会被自动修回（那要改写历史数据，见该字段注释的取舍）。
   ⚠️ 另有一条**同一原因、本次不修**的相邻现象：attach 会更新 `meta.json` 的文件 mtime，
   而 `is_recently_active` 判的正是 mtime ⇒ 一条很旧的历史记录被 attach 之后，会在
   自动回收的"最近活跃"判据里重新变成活跃（一小时内）。详见 `file_sink.rs` 的 `history_dir_mtime`。

3. **`GET /api/workspaces/presets` 的"为什么这个预设点了会失败"分工**（2026-09-12 补，
   起因是前端同学按字段名自己拼提示，会把用户引向错误的修法）：
   - `missingRequired`（机器用）：**与 manager 拒绝时的 `path` 对齐**，当前只可能是 `["tags"]`
     ——manager 的提交校验要求"没声明 `image` 的 job 必须带非空 `tags`"，所以它给出的补救字段是
     `tags`。**不要**按它自己拼提示。
   - `configBlockReason`（给人看）：manager 那句话的压缩版，**并且额外给出另一种修法**
     （"给这个 task 声明 `image`，让它走容器执行"）——因为两条路都成立，只指 tags 会把
     "本来想跑容器、只是忘了写 image"的人引去做错的补救。
   ⇒ 界面**直接用 `configBlockReason`**；它为空而 `missingRequired` 非空时（按契约不会出现）
   只陈述事实、不要开处方。
   ⚠️ 另有本阶段执行链路自己的限制（`hasHooks` / `prepare` / 多步），与这条**互补**：两类原因都要显示。
