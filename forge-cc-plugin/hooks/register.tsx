/**
 * forge —— 在 Claude Code 的 `AbovePrompt` band 里显示 forge 远程构建的实时进度。
 *
 * ## 数据源：client 的 HTTP API（不直读 events.ndjson）
 * `forge run` 进程在事件落盘时增量维护一个 ~1KB 的 `progress.json` 快照，daemon 用
 * `GET /api/progress` 聚合转发。mod **只做渲染**，不碰客户端内部文件。
 * 实现口径以 **`manager/schema/client-progress.ts`（zod）** 为准（它比设计文档 41 §2 多了
 * `apiVersion` / `pending` / `lifecycle` / `reason` / `stale` / `unknownStatus`，且 `stage` 可空）。
 *
 * ## 结构：定时器写状态，band 只读状态
 *
 *   `$.clock.every(1000, tick)`  ──轮询 + 解析──▶  `$.state.set(SNAP, snap)`
 *                                                      │ （画时读过 ⇒ 自动订阅）
 *   `ui.render { AbovePrompt }`  ──read($, SNAP)──▶  画出来
 *
 * 按 `$.state` 的约定「画的时候 get 一次就订阅了这个实例，之后每次 set 都会重画它」——
 * 所以**没有任何地方需要调 `$.ui.invalidate`**。轮询放在定时器里而不是渲染钩子里，
 * 免得每次重画都要等一次网络往返。
 *
 * ## 🔴 会话作用域：band 只报**本会话发起的**那条构建
 *
 * 服务端按**机器**聚合（`/api/progress` 返回本机全部活跃构建），而 band 长在每个会话上。
 * 不设作用域时，别的会话（或别的终端里手跑的 `forge run`）发起的构建会出现在**每个**会话的
 * band 上——用户报的就是这个（`/api/progress` 的语义见设计 41 §4）。
 *
 * 判据在客户端这一侧只能**从发起动作反推**：插件拿不到「谁起的构建」这个字段，但能看到
 * **本会话执行的 Bash 命令**。
 *
 * - `on('tool.call', { tool: 'Bash' })`：命令**真的执行**了 `forge run` 时（判据见
 *   `isForgeRunCommand`：走一遍命令结构，**不是**子串匹配），在 `await next(e)` **之前**
 *   开一个「发起窗口」；命令返回后再留 `LAUNCH_GRACE_MS`（30 秒）宽限才关窗 ——
 *   宽限要覆盖 background bash（`forge run` 的排队延迟、以及提交后 job 才出现在响应里
 *   这两种情况）。
 * - 窗口期内出现的记录，若工程名对得上（见下），把它的 **jobId 与 runId 钉进
 *   `$.state` 的 `forge.mine.jobIds`**；此后**一直认它**——这比只认窗口稳：热重载会丢模块变量，
 *   排队久的时候 job 可能在窗口关掉之后才出现。
 * - 画一条的判据：`observing ∧ (jobId/runId ∈ mine.jobIds)`；终态 10 秒窗口同样只认 `mine`，
 *   真故障（`unreadable`/`unsupported`）也按 `mine` 筛——否则「别的会话的故障」又会占住
 *   本会话的 band。
 *
 * ### 🔴 活动模型：**所有故障卡**由「此刻有没有在跑/有没有未决的认领」决定（2026-10-15 修）
 *
 * 活动证据与**归属**分家，各自住自己的格子 —— 这是本轮的要点：旧实现把两者挤在 `mine` 里，
 * 于是 `mine` 一读坏，活动证据跟着没了；而"读坏了"根本不是"这条构建结束了"。
 * - `forge.mine.jobIds` 是**归属遗产**（只增不减的历史）：筛「这条记录是不是本会话的」；
 * - `forge.observations.pending` 是**未决观察账本**：本会话认领过、收到过合法 `observing`、
 *   且**至今没有收到任何可靠结束证据**的那些身份。**它才是活动证据。**
 *
 * **判活只有一条**：`sessionHasActiveBuild` = 发起窗口（含票据恢复，见下）**此刻仍开着**
 * ∨ 未决账本非空。它管两件事：① 画哪条 job（仍按 `jobIds` 筛）；② **所有故障卡显不显示**。
 * 不活动 ⇒ 静默。
 *
 * 🔴 **账本的撤销判据只有"可靠结束"**：明确终态（`completed`/`failed`/`stopped`）或
 * **权威缺席**（这条不再出现在响应里）。`unknown`（快照读不出 / `unreadable` / `unsupported` /
 * 服务端将来新增的值）**不能确认结束** ⇒ 保留；契约有效但**读不懂/请求失败**的那些帧
 * （连不上 / 404 / 401 / 坏 JSON / apiVersion 不符 / 缺 jobs / 读不懂的条目 / 表外 lifecycle）
 * **一个字都不动**账本。
 * 🔴 **取数失败的次数与时长都不是结束证据**：旧实现用"30 拍 TTL 的内存副本"兜底，于是**一条
 * 真在跑的构建会因为连续 31 次取数失败被判成没在跑**（reviewer 实测），热重载还会当场丢掉那份
 * 副本。账本落在 `$.state`（跨热重载存活），且**没有任何失败计数/时长阈值**去撤销它。
 *
 * 🔴 **「未决」不等于"此刻正在跑"**：它只表示**还没拿到结束证据**。所以由账本单独撑起来的卡
 * 只能说「本会话已认领构建的当前状态无法确认」，**不许**声称任务仍在运行。
 * 账本键**不存在**（老版本只写过 `mine`）⇒ 允许**一次性**从 `mine.observing` 播种；
 * `{ pending: [] }`（已初始化为空）⇒ **绝不再播种**，否则结束之后旧源会把活动复活。
 *
 * 🔴 **并发窗口用多槽**（`launchWindows`，不是单值）：两条 `forge run` 同时在跑时，单槽会让
 * 后来那条的开窗时刻覆盖掉先开那条的，先开那条的构建于是被时间闸门整个挡掉。多槽下只压进
 * 自己那一格，钉记录时"任一条窗口能覆盖它就够"。
 *
 * 🔴 **发起窗口的模块变量丢了（热重载）靠 `$.state.launch` 那条票据恢复**，而且它**一次性**：
 * 读过就销账，最多换回**一个短恢复窗口**（命令已返回 ⇒ 原先的 `closedAtMs + 30 秒`；
 * 结束事件回不来 ⇒ **从现在起的一个 `LAUNCH_GRACE_MS`**）。绝不留 `closesAtMs == null` 那种
 * 永久活动资格，也不把"有上界"当成"还能活动很久"的证明——那只是把"永久误报"换成"很久误报"。
 * 票据补的是**窄场景**：`forge run` 已开窗、还没钉到 job 就热重载（那时 `observing` 是空的）。
 * 同理，时钟一直读不到的窗口由**轮询拍数**封顶（`UNTIMED_WINDOW_POLLS`）。
 *
 * 修掉的三条旧毛病（后两条有独立探针复现）：
 * 1. **窗口过期不清理**：旧实现只有「还开着吗」返回 false，`launchWindow` 对象一直挂着，
 *    而判活读的是「对象是不是 null」⇒ 过期之后仍算「发起过」。现在 `currentWindow` 过期即置 null。
 * 2. **历史当活动**：旧判据看 `mine` 非空 —— 一条**早就结束**的构建也让它永久为真 ⇒
 *    构建结束、窗口过期，断连卡照弹。现在历史归 `jobIds`、活动归 `observing`。
 * 3. **状态异常扩大成整机**：旧实现在「读 `mine` 失败 / 工程闸门抛错 / 写 `mine` 失败」时
 *    退回**整机最新一条**，把别人的构建画到本会话 band 上。现在一律画一张**本会话维度**的
 *    故障卡（`本会话的 forge 作用域状态读不懂` / `本会话的 forge 作用域探测失败`），
 *    **不冒充任何一条 job**，也不静默。
 *
 * **工程闸门**（窗口期内筛「这条是不是我刚起的那条」）：读 `$.session.cwd()`（退一步
 * `$.session.root()`）下的 `.forge/config.toml`，取根级的 `name` 与 `job.project` 精确比。
 * 读不到配置文件时**不做闸门**（只按窗口钉）——「读不到」不等于「不是我的」，宁可在窗口
 * 期内多认一条，也不要把真构建藏起来。
 *
 * **时间闸门**（同一件事的第二半）：只钉 **`startedAtMs` 不早于开窗时刻**（容差
 * `LAUNCH_CLOCK_SKEW_MS`）的记录；`startedAtMs == null` 的 pending 记录无条件钉。
 * 少了它，窗口期内响应里的**同工程他人构建**会被钉住并一直显示（独立探针 2026-10-09 复现）。
 *
 * ⚠ **探测失败的兜底绝不静默空，但也绝不冒充别人的 job**：读 `mine` 失败 / 工程闸门抛错 /
 * 写 `mine` 失败时，画一张**本会话维度**的故障卡并停在那里（**不**退回「整机最新一条」——
 * 那会把别人的构建画成本会话的，正是 2026-10-15 要修的那类错）。band 空着与「构建不在这台
 * 机器上」是同形的，作用域是个**可能出错的**过滤——它出错时必须自己承认，用**自己的**话。
 * 🔴 但它**同样过活动闸**：**状态读坏本身不是活动证据**（读坏了就把 `mine` 派生为空集），
 * 唯一能独立证明"此刻在构建"的是那个仍开着的窗口。没有它 ⇒ 静默（干净会话读坏不该弹卡）。
 * 同一份纪律也落在**读状态的形状校验**上：`mine` 被写成不合契约的东西时**抛出去走兜底**，
 * 而不是默默当空集合（那会静默空 band，正是最不该有的那一种）。
 *
 * ⚠ **`tool.call` 钩子在任何路径上都必须恰好调用一次 `next(e)`**：不调等于把用户这条
 * Bash 拦下（链下面没人应答时由本钩子作答）。开窗那几行因此整个包在 try/catch 里，
 * 出错只置兜底模式、照样放行。
 *
 * ⚠ **已知边界**：窗口靠「本会话执行过的 Bash 命令」识别，所以**不是本会话发起**的构建
 * （别的终端手跑、AS 插件发起、后台任务）即使在同一工程也**不会**出现在 band 上——这正是
 * 用户要的口径。反过来的误认有一扇**很窄的窗**：别人的构建若**恰好在我开窗之后**开始、
 * 且工程名相同、且那时我才第一次轮询，它会被当成我的（时间闸门只能挡住早于开窗的那些；
 * 而"晚于开窗"与"就是我起的"在客户端这一侧本来就不可分）。代价写在设计 41 §8 的修订记录里。
 *
 * ## 🔴 band 是「当前构建的进度显示器」，不是「本机记录列表」
 *
 * 用户实测定的口径：**发起构建 → 出现；构建中 → 更新；构建一结束 → 倒数 10 秒 → 收起；
 * 没有构建 → band 空着。** 但「不画」只适用于**残留与已不跟踪**，不适用于**真故障**：
 *
 * | lifecycle | availability | 画什么 |
 * |---|---|---|
 * | `observing` | 任意 | 正常进度卡 |
 * | `completed` / `failed` | 任意 | 终态卡，**从终态时刻起 10 秒**后收起（`TERMINAL_HOLD_MS`） |
 * | `unknown` | `missing` | **不画**（快照不在的本机残留；服务端另有 1 小时长年龄上界） |
 * | `unknown` | `missing` **以外的任何值** | **画显式降级卡**：`unreadable`（快照损坏）、`unsupported`（快照版本不认识，可操作），**以及将来服务端新增的值**（不认识就原样报出来） |
 * | `stopped` | 任意 | **不画**（本机不再观察 ⇒ 它不是「当前构建」） |
 * | 表外 lifecycle | 任意 | 整帧显式报错（**不静默丢**，也不归进任何一格） |
 *
 * 🔴 **为什么 `unknown` 要按 `availability` 分开**（复核订正，2026-10-08）：`unknown` 是一类，
 * 但它的三种成因性质完全不同——`missing` 是**残留**（既没在跑也不会结束，正是用户报的那条），
 * 而 `unreadable`（快照损坏）与 `unsupported`（**快照版本本客户端不认识**，旧卡原文就叫用户
 * 跑 upgrade）是**真故障**，后者还可操作。整类不画会把这两个连同残留一起静默，
 * 而服务端的 1 小时上界**救不了它**：版本偏斜时它合法留在响应里最多 1 小时，
 * 这 1 小时 band 一个字不说 ⇒ 用户发起构建、band 全空、同屏没有任何「要升级」的线索。
 * 这是本文件头一条纪律（「没有构建」与「看不见有没有构建」是两件事）的直接违反。
 *
 * ⚠ 判据是「**不是 `missing`**」，**不是**「在某个允许报的集合里」（见 `SILENT_AVAILABILITY`）：
 * 后者对服务端将来新增的 availability 值默认静默，会开出一个比原来更窄的洞。
 *
 * ⚠ **被画出来的卡挡住的真故障也要留痕**：① 正在观察的那条可能持续几小时，
 * 期间一条可操作的故障要是彻底不出现，同样是静默。所以 `Snap.hiddenFaults` 带着
 * 「没画出来的故障成因」到渲染层，在卡下方附一行 dim（`hiddenFaultNodes`）。
 *
 * ⚠ 筛「还在跑吗」只能看 `lifecycle`，不能看 `status`：API 对**终结**记录还保留 30 秒、
 * 对**观察已停止**保留 10 分钟；而远端 `succeeded` 之后本地还在拉产物（设计文档 §3.2），
 * 那时 `status` 已经是 succeeded 但构建确实还在跑。
 *
 * ⚠ **`missing` / `stopped` 不进 band 是本次刻意的口径变更**（旧版会给它们各画一张降级/警告卡，
 * 理由见设计 41 §3.7）。代价要认下来：本机观察被中断时 band 会消失，而「我们看不见了」与
 * 「构建结束了」在**这一屏上**分不出来。之所以能接受：**服务端仍然如实返回这两类记录**
 * （`unknown` 有 1 小时长年龄上界、`stopped` 保留 10 分钟不变），别的消费者（statusline、
 * web UI）和直读 API 的视角没有丢这个信息；这里丢的只是 band 上那一行。
 *
 * ## 版式（2026-10-09 第二轮）
 *
 * 一个描边的方框（`borderStyle: 'round'` + `borderDimColor`，`paddingX: 1`），里面 4 行：
 *
 * ① 标题行：`forge · <project> · <command>`
 * ② 阶段行：五段阶段条（`stageBarNodes`），**当前段把它的数字接在同一行上**
 *    （产物 `已传/总 · % · 速度` 或差量的字节、构建「无百分比」）。
 *    **同步段例外**：同步进行中阶段条只保留阶段状态，数字全部移到第 ④ 区那一条同步摘要；
 *    同步结束、阶段越过它之后，最终速度仍留在同步段标签上（`syncDoneSuffix`）。
 * ③ 信息行：`目标 <runner> · <job id（可点）> · 已用 <时长>` + `另有 N 条`
 * ④ 同步摘要 / 日志区：`job.stage === 'sync'` 时只有一行同步摘要
 *    （`已同步 X / Y · 剩余 Z · % · 速度 · ETA`、`等待 runner 落盘 · 已同步 X / Y · 剩余 0B`
 *    等），**即使有 `lastLogs` 也不画构建日志**；其余阶段按 band 槽位显示最新一或三条构建日志
 *    （`job.lastLogs`，旧 daemon 回退 `lastLog`），没有时保留原话「构建输出在日志页，这里只有计时」
 *
 * - **job id 可点**：用 `Link`（terminal 元素表有它）指到
 *   `http://127.0.0.1:<port>/?t=<token>&job=<jobId>`（与 CLI 的 `build_link` 同拼法）。
 *   ⚠ **窄终端（bodyColumns < 60）退成纯文本**：`Link` 在空间不够时是**整个不画**（不是截断），
 *   留着它会把 job id 一起带走——宁可不可点，也不能让 id 消失。
 * - **兜底版式**：`Box.borderStyle` 在 band 这个渲染位置上是否被引擎的树校验接受，类型声明
 *   只能证明 API 存在、证明不了能画（见设计 41 的诚实边界）。所以留一个开关
 *   **`FORGE_BAND_NO_BORDER=1`**：不画框线，改 `paddingX: 2` + `backgroundColor` 的内缩块。
 *   真机上被拒时用它，smoke 两种版式都覆盖。
 *
 * ## 故障不许静默（设计文档 §2 / §4）
 * 「没有构建」与「看不见有没有构建」是两件事。四类传输/契约故障各有明确文字，**不混称**：
 *
 * | 故障 | 含义 | 提示 |
 * |---|---|---|
 * | apiVersion 不是 1 / 404 | 端点不支持或契约不匹配 | `forge update` |
 * | 连接失败 | daemon 不可用 | `forge ui` / `forge daemon start`，会自动重试 |
 * | 401 / 403 | token 问题 | 检查 `~/.forge/ui.token` |
 * | 响应损坏 | 读不懂，多半版本不匹配 | `forge update` |
 *
 * `availability` 的四种非 ok 值另有各自的降级卡（见 `degradeNodes`），**不说成「没有构建」**。
 *
 * ⚠ **允许静默的只有两处，没有第三处例外**，都是刻意的
 * （**记录层**的静默是另一件事：`unknown + missing` 的残留与 `stopped` 不画，判据与代价见上面的表；
 *   两者别混读——这里说的是「连不上 daemon」时说不说话，那里说的是「拿到响应后画哪一条」）：
 * 1. 连 `<forge_home>/ui.json` 都读不到——这台机器上 forge 的 UI 从来没起来过，连端口都
 *    不知道，此时说任何话都是编的；
 * 2. **本会话此刻没有在跑构建**时，**所有**故障卡静默（含连接失败、404/401、响应读不懂、
 *    表外 lifecycle 这些**响应级**故障）。判据是 `sessionHasActiveBuild`，**不是**「曾经通信过」
 *    或「曾经发起过」——那两条是历史，历史归属 ≠ 当前活动（2026-10-15 修，见上面的活动模型）。
 *    代价要认下来：别的终端手跑、AS 插件发起、只看 web 页的会话，band 上一句话都不说——
 *    这正是用户要的口径（「不构建的时候不该出现」）。
 *
 * 🔴 **本会话自己状态坏掉时的那几张诊断卡**（`forge.mine` 形状不合契约 / 未决账本读写失败 /
 * 作用域探测失败）**同样过活动闸，没有豁免**（2026-10-15 leader 裁定，改掉先前写在这里的
 * "例外半处"）：
 * - 读坏**本身不产生归属、也不构成活动证据**（读坏就把 `mine` 派生为空集，账本也不播种）
 *   ⇒ 干净会话读坏必须**静默**；有独立活动证据（窗口开着，或账本里确有一条未决的认领）时才画。
 * - 有**未决账本**证据时文案是「本会话已认领构建的当前状态**无法确认**」——它有真实凭据，但
 *   **不声称任务仍在跑**；只有窗口那一条证据时才是「作用域状态读不懂」。
 * - 先前那句"`mine` 只可能由本会话自己写入 ⇒ 不是噪声"没能成立：写入者是上一个模块实例，
 *   本会话此刻未必在构建。
 * - **不用失败次数/时长去撤销账本**（见上面的活动模型）：连续读坏 40 拍之后那条未决认领照样
 *   撑起这张卡，而且它**跨热重载存活**（账本在 `$.state`，不是模块变量）。
 * - 🔴 **归属读坏不阻断读帧**（2026-10-15，tar-investigator 的 ③）：这些卡**不在 `poll` 的入口
 *   处 return**，而在**帧解析 + 账本对账之后**判。否则坏 `mine` 时 API 给的**可靠终态 / 权威缺席**
 *   永远轮不到处理，一条已经结束的构建会一直以"无法确认"挂着。这一路**不新增认领**
 *   （不钉、不加 `live ∩ mine.ids`），只用这一帧对已有账本做撤销；资格也用**更新之后**的账本判。
 *
 * ## 已知边界
 * - **只画一条**，优先级从上到下：
 *   ① `observing` 里取 `startedAtMs` 最大的（且是本会话发起的那一档）；
 *   ② 一条 `observing` 都没有时，取**终态时刻最新**、且仍在 10 秒窗口内的终态记录；
 *   ③ 前两者都没有时，才轮到**真故障**（`unreadable` / `unsupported`）里 `startedAtMs` 最大的。
 *   **终态排在故障卡之前**是有意的：终态卡有时限（10 秒），故障卡没有（活到被服务端裁掉）——
 *   先画时限紧的，10 秒后自然轮到下面那张，两张都不会被挡掉。反过来则会让故障卡把刚结束的
 *   构建整个盖住。
 * - **`另有 N 条` 只数同一档里的其它条**（① 数其它 `observing`，② 数同窗口的其它终态，
 *   ③ 数其它真故障）。不把不画的状态算进去——否则会出现「另有 23 条」而屏幕上一条也看不见
 *   （这正是用户报的现象）。
 * - **`missing` 的残留与 `stopped` 不画**：前者既没在跑也不会结束（用户实测：195 分钟前的记录
 *   永久占位），后者本机已不再观察。服务端对 `unknown` 有 1 小时长年龄上界，band 这侧直接不画。
 *   但 **`unreadable`（快照损坏）与 `unsupported`（快照版本不认识）要画**：那是**真故障**、
 *   后者还可操作（提示跑 `forge update`）。整类不画会把这三种成因一起静默，而版本偏斜时
 *   故障记录会合法留在响应里最多 1 小时 —— 那 1 小时 band 全空、同屏没有任何升级线索。
 * - **计时与段位全部来自服务端**：`steps[].state` / `steps[].durationMs` 原样用，
 *   `durationMs` 是服务端用同一次请求的 `asOfMs` 现算的，**mod 不拿本地时钟再算一遍**。
 *   终态的 10 秒倒计时同样用**服务端给的 `asOfMs`** 减服务端给的终态时刻，不用本机时钟。
 *   唯一的例外是**发起窗口**：它记的是「本会话这条 Bash 命令什么时候跑的」，本来就是本机事实，
 *   两端都用 `$.clock.now()`（同一个时钟，不会互相打架）。
 * - `FORGE_HOME` 与 CLI 逐字同序（只判空串、不 trim）。
 */

import { read } from 'claude-code'
import type { EngineInterface, Register, RenderNode, Timer } from 'claude-code'

// `Snap` 与 `PluginState` 的合同住在 `types/index.d.ts`（manifest 的 `types` 指向它）——
// 状态合同写在 hooks 模块里会被 `claude plugin validate` 判成「snap is not declared」。
import type { ProgressLogLine, ProgressJob, ProgressQueue, ProgressStep, ProgressSync, ProgressSyncFinal, ProgressTerminal, Snap } from '../types'

const SNAP = { plugin: 'forge', key: 'snap' } as const
/** 本会话钉住的 jobId/runId。`plugin`/`key` 必须是字面量（`validate` 会把它们列出来）。 */
const MINE = { plugin: 'forge', key: 'mine' } as const

// ─────────────────────────── 常量 ───────────────────────────

const PROGRESS_PATH = '/api/progress'
/** 契约版本。对不上就是「读不懂」，直接提示升级（不猜字段）。 */
const API_VERSION = 1
/** 单次轮询的等待上界。超时就当作「连不上」，下一次 tick 重试。 */
const FETCH_TIMEOUT_MS = 3_000
const POLL_MS = 1_000

/**
 * 终态卡在 band 上再停留多久。**从终态时刻起算**（服务端给的 `terminal.finishedAtMs`，
 * 拿不到时退到 `lastEventAtMs`），不是从「本 mod 第一次看见它」起算——否则一条早就结束、
 * 只是刚被轮询到的记录会在屏幕上复活 10 秒。
 *
 * ⚠ 服务端对终结记录的保留期是 **30 秒**（`progress.rs::collect`），比这里长：
 * 那条是给 API 的全部消费者用的，这里是 band 自己的口径。**不要**为了对齐去改服务端保留期。
 */
const TERMINAL_HOLD_MS = 10_000

/**
 * 发起窗口在「那条 Bash 命令返回」之后还留多久。
 *
 * 为什么不是命令一返回就关：`forge run` 可能把构建**丢进后台**（`run_in_background`），
 * 命令立刻返回而 job 还没出现在响应里；排队久时 `--wait-timeout` 也会拖。30 秒是覆盖
 * 「命令返回 → 提交完成 → 下一条记录出现」这段延迟的宽限，不是精度要求。
 *
 * ⚠ 已知边界：**超过 30 秒才出现在响应里的后台构建会漏认**（band 空着）。这条写进设计 41
 * §8；不冲突于「不静默」——构建本身在 web 页与 CLI 输出里都看得见，band 不是唯一入口。
 */
const LAUNCH_GRACE_MS = 30_000

/**
 * `$.state` 里那条**有界**的启动票据（只为热重载恢复服务，见 `activeWindows`）。
 *
 * 为什么不记进 `mine`：`mine` 是「谁是我的」这个**归属**问题，票据是「此刻有没有在跑」这个
 * **活动**问题，两者判据不同（历史归属 ≠ 当前活动），混在一格里迟早又会长回旧 bug。
 */
const LAUNCH = { plugin: 'forge', key: 'launch' } as const

/**
 * 钉住记录时的**时钟偏斜容差**（毫秒）。见「只钉窗口打开之后才开始的那条」那段注释。
 *
 * 2 秒的依据：`startedAtMs`（服务端按本机时钟算）与 `openedAtMs`（`$.clock.now()`）是**同一个
 * 墙钟**的读数，正常情况下前者**必然**不小于后者（记录要等命令跑起来才产生）；两者之间可能
 * 差的只有取整与 NTP 微调这类**亚秒级**偏差。2 秒比它宽一个数量级，又远小于「另一个会话的
 * 构建早于我这条命令」这种真实误认（那至少是秒级到分钟级）。
 */
const LAUNCH_CLOCK_SKEW_MS = 2_000

/** 窄于这个列数就不画 `Link`（见文件头「版式」一节）。 */
const LINK_MIN_COLUMNS = 60
/** 带框固定五行（上下框二行 + 标题/阶段/信息三行），再容纳三行日志需要 maxRows 至少八。 */
const LOG_3ROW_MIN_MAXROWS = 8

/** 五段的顺序与名字（**顺序是合同**，与 `stages.ts` / 契约一致）。 */
const STAGE_ORDER = ['submit', 'sync', 'queue', 'build', 'artifact'] as const
const STAGE_LABEL: Record<string, string> = {
  submit: '提交',
  sync: '同步',
  queue: '排队',
  build: '构建',
  artifact: '产物',
}

/**
 * `lifecycle` 的 5 个已知值。**只用来判断「我认不认识」**——认不出就整帧报错（见 `poll`）：
 * 契约自洽时不可达，它防的是 **Rust 枚举与 zod 枚举漂移**（`progress.rs` 加了新值却忘了涨
 * `apiVersion`）。少了这道闸，漂移的表现会是「那条记录静默消失」，而消失与「没有构建」同形。
 */
const LIFECYCLE_KNOWN = new Set<string>(['observing', 'completed', 'failed', 'stopped', 'unknown'])

/**
 * **明确结束**的 lifecycle：只有这三档算「拿到可靠结束证据」，可以撤销一条观察关系。
 *
 * 🔴 刻意**不含 `unknown`**：`unknown` 是「读快照失败」，`unreadable` / `unsupported` 都在
 * 这一档里——它们**不能确认构建结束了**。把 `unknown` 当结束，会让「观测失败」被下一拍的
 * inactive 吞掉，一条正在报错的构建的故障卡会自己消失。
 */
const TERMINAL_LIFECYCLES = new Set<string>(['completed', 'failed', 'stopped'])

/**
 * **唯一允许静默**的 `availability` 值：快照文件不在的**本机残留**（用户报的就是这一类）。
 *
 * 🔴 判据刻意写成「**不是 missing**」而不是「**在某个允许报的集合里**」：
 * 前者对服务端**将来新增的值**默认「说出来」，后者默认「静默丢掉」。
 * 这一条与 `degradeNodes` 的兜底（`服务端报了一个本 mod 不认识的 availability 值`）同向——
 * 不认识就原样说出来。闭集会开出一个比原来更窄的洞：新值落在 `unknown` 记录上时整条消失，
 * 而「消失」与「没有构建」完全同形。
 */
const SILENT_AVAILABILITY = 'missing'

/**
 * `sync.phase` 在契约里是 `z.string()`（不是闭集合），但实测/参考实现只有这三个。
 * 只用来判断「要不要把原值标出来」；判据本身仍照 `SyncPanel.tsx` 的三态写法。
 */
const KNOWN_SYNC_PHASES = new Set<string>(['preparing', 'transferring', 'applying'])

/**
 * `queue.scope` 是闭集合（`manager/schema/client-progress.ts` 里钉死两个值），所以可以
 * 中文化；表外值原样显示，不硬塞进这两档。
 */
const QUEUE_SCOPE_LABEL: Record<string, string> = { workspace: '工作区队列', runner: 'runner 队列' }

// ─────────────────────────── 定位 forge_home ───────────────────────────

/**
 * `FORGE_HOME` 覆盖点：**必须与 CLI 逐字同序**，否则设了它的用户 band 永远空白——
 * 而且那副样子和「没有构建」完全同形，是最难发现的一类失败。
 *
 * 判据照抄 `crates/forge-client/src/config/global.rs::forge_home_from()`：
 * 1. `FORGE_HOME` **存在且非空** ⇒ 直接用它，不再看 `HOME`；
 * 2. **空串按「没设」处理**（`FORGE_HOME=` 是 shell 里常见的「清空一个变量」写法）；
 * 3. 否则退回 `$HOME/.forge`。
 *
 * ⚠ 这里**刻意不 trim**：CLI 那侧判的是 `OsString::is_empty()`，`FORGE_HOME=" "`
 * （全是空白）在它眼里是**设了**。我们 trim 就会与 CLI 分叉，而分叉现象同样是
 * 「覆盖没生效」，与「本来就没设」分不出来。不要顺手加 trim。
 */
async function forgeHome($: EngineInterface): Promise<string | null> {
  const override = await $.env.get('FORGE_HOME')
  if (override != null && override !== '') return override.replace(/\/+$/, '')
  const home = await $.env.get('HOME')
  if (home == null || home === '') return null
  return `${home.replace(/\/+$/, '')}/.forge`
}

// ─────────────────────────── 轮询 ───────────────────────────

/** 读 JSON 文件；任何失败（不存在 / 不是 JSON）都返回 null。 */
async function readJson($: EngineInterface, path: string): Promise<Record<string, unknown> | null> {
  try {
    const parsed: unknown = JSON.parse(await $.fs.read(path))
    return parsed != null && typeof parsed === 'object' ? (parsed as Record<string, unknown>) : null
  } catch {
    return null
  }
}

/**
 * `$.http.fetch` 没有超时参数（types 的 `HttpInit`），所以超时得自己搭：
 * `Promise.race` 一个 `$.clock.after`。**不重叠**由 `tick` 的 `inFlight` gate 保证，
 * 这里只负责「单次别挂太久」。
 */
async function fetchText(
  $: EngineInterface,
  url: string,
  headers: Record<string, string>,
): Promise<{ status: number; text: string }> {
  // ⚠ 用 holder 而不是 `let timer`：赋值发生在 Promise 的执行函数里，TS 的控制流分析看不到
  // 它，会认定 `timer` 仍是 `null`，于是 `timer?.cancel()` 被推成 `never` 而编译失败。
  const holder: { timer: Timer | null } = { timer: null }
  const timeout = new Promise<never>((_resolve, reject) => {
    holder.timer = $.clock.after(FETCH_TIMEOUT_MS, () => reject(new Error(`${FETCH_TIMEOUT_MS}ms 内没有响应`)))
  })
  try {
    const res = await Promise.race([$.http.fetch(url, { headers }), timeout])
    return { status: res.status, text: res.text }
  } finally {
    // 请求先回来时把定时器掐掉；超时先触发时它已经烧过了，cancel 是空操作。
    holder.timer?.cancel()
  }
}

// ─────────────────────── 命令识别：执行 ≠ 文本引用 ───────────────────────

/**
 * 「本会话**真的执行**了 `forge run`」的判据。
 *
 * 🔴 **不能是一条子串正则**（2026-10-15 修）：旧实现把 `/forge\s+(--\S+(?:\s+\S+)?\s+)*run/`
 * 直接 `test` 整条命令串，于是**任何在文本里提到 `forge run` 的命令都会开窗** ——
 * `echo "forge run"`、`grep 'forge run' README.md`、`git log -S 'forge run'`、写进
 * heredoc 正文的 `forge run`，连 `forge runner` 也命中（`run` 只是 `runner` 的前缀，正则没
 * 要求词边界）。这些会话此后会在断连时弹出一张「连不上 forge daemon」的卡。
 *
 * 判据因此要**走一遍命令结构**，而不是在字符串里找子串：
 *   1. 去掉 heredoc 正文（`<<<定界词>` 到该定界词单独成行之间的内容是**数据**，不是命令）；
 *   2. 按 shell 的控制运算符切段（`;` `&&` `||` `|` `&` 换行 `(` `)` 反引号），切的时候尊重
 *      单/双引号、反斜杠转义与 `#` 注释；
 *   3. 段内分词（同样尊重引号/转义），丢掉前导的 `NAME=值` 赋值与环境前缀之外的保留字；
 *   4. 要求 **`argv[0]` 的 basename 精确是 `forge`**，且**第一个非 flag token 精确是 `run`**。
 *
 * ⚠ 这是一个**够用就好**的 shell 解析器，不是 POSIX 语法树。已知的两处偏差都朝**少认**的方向
 * （宁可漏认本会话的构建、band 空着，也不要把别人的构建或一句 `echo` 认成本会话发起的）：
 *   - 双引号里的命令替换（形如 `" $(…) "`）与反引号里的引号嵌套会被当成普通文本 ⇒ 少认；
 *   - `command` / `env` / `sudo` 前缀的 `forge run` 不认（判据要求 `argv[0]` 就是 forge）。
 */

/** 切分「简单命令」的控制运算符。 */
const SEPARATOR_OPS = new Set<string>([';', ';;', '&&', '||', '|', '|&', '&', '\n', '(', ')', '`'])

/** shell 里出现在命令名**之前**的保留字与分组符号（找 `argv[0]` 时跳过它们）。 */
const LEADING_RESERVED = new Set<string>([
  '{', '}', '!', 'time',
  'if', 'then', 'else', 'elif', 'fi',
  'while', 'until', 'do', 'done',
  'for', 'case', 'esac', 'select', 'coproc', 'function',
])

/**
 * **无值**的 forge flag —— arity 的权威来源是 `skills/forge/SKILL.md` 的 flag 表（那张表是
 * 白名单，每个 flag 的作用都在表里写明了，带值的那些写的是 `<秒>` / `<glob>`）。
 *
 * 为什么必须显式列出无值的那几个：`--<名> run` 是有歧义的——`run` 可能是这个 flag 的**值**，
 * 也可能是子命令。判据取「已知无值 ⇒ 后面那个就是子命令；否则**保守假设它吃掉一个值**」：
 * 于是 `--<名带值> run`（真实会被 CLI 拒绝，`run` 是它的值）**不再被当成发起构建**，
 * 而 `forge --replace run …`（SKILL.md 明文推荐的真写法）照常认。
 */
const BOOLEAN_FLAGS = new Set<string>(['--replace', '--no-pull', '--relay', '--no-relay'])

/**
 * 出现就**不是**构建发起的 flag：clap 打完 help / 版本就退出，`run` 根本不会被执行。
 * 不认它们，是为了别把「看一眼怎么用」当成一次构建（`forge --version` 也正是 skill 指定的
 * 唯一安全探测方式，见 SKILL.md）。
 */
const EXIT_FLAGS = new Set<string>(['--help', '--version'])

/** 命令名之前的赋值前缀：`NAME=值`（值可以为空）。 */
const ASSIGNMENT_RE = /^[A-Za-z_][A-Za-z0-9_]*=/

type ShellToken = { kind: 'word'; text: string } | { kind: 'op'; text: string }

/** token 判据（`undefined` 安全，省得每处都写 `?.kind === … && ?.text === …`）。 */
function opIs(tok: ShellToken | undefined, text: string): boolean {
  return tok != null && tok.kind === 'op' && tok.text === text
}
function wordIs(tok: ShellToken | undefined, text: string): boolean {
  return tok != null && tok.kind === 'word' && tok.text === text
}

/**
 * 去掉 heredoc 正文。定界词单独成行才算终止；`<<-` 的终止行允许前导 Tab（shell 语义）。
 * 一段里同时开多个 heredoc 时，终止符**按开启顺序**逐行出现，所以只看队首。
 */
function stripHeredocBodies(command: string): string {
  const out: string[] = []
  const pending: { delim: string; stripTabs: boolean }[] = []
  for (const line of command.split('\n')) {
    if (pending.length > 0) {
      const top = pending[0]
      if (top != null && (top.stripTabs ? line.replace(/^\t+/, '') : line) === top.delim) pending.shift()
      continue // 正文行与终止行都不是命令，一律不进 out
    }
    out.push(line)
    for (const opener of heredocOpeners(line)) pending.push(opener)
  }
  return out.join('\n')
}

/** 一行里开的 heredoc（引号感知）。`<<<`（herestring）不是 heredoc，不在这里。 */
function heredocOpeners(line: string): { delim: string; stripTabs: boolean }[] {
  const out: { delim: string; stripTabs: boolean }[] = []
  let atWordStart = true
  let i = 0
  while (i < line.length) {
    const ch = line[i] ?? ''
    if (ch === '\\') {
      i += 2
      atWordStart = false
      continue
    }
    if (ch === "'" || ch === '"') {
      const end = line.indexOf(ch, i + 1)
      i = end === -1 ? line.length : end + 1
      atWordStart = false
      continue
    }
    if (ch === '#' && atWordStart) break
    if (ch === '<' && line[i + 1] === '<' && line[i + 2] !== '<') {
      let j = i + 2
      let stripTabs = false
      if (line[j] === '-') {
        stripTabs = true
        j += 1
      }
      while (line[j] === ' ' || line[j] === '\t') j += 1
      let delim = ''
      let quote: string | null = null
      while (j < line.length) {
        const c = line[j] ?? ''
        if (quote != null) {
          if (c === quote) {
            quote = null
            j += 1
            continue
          }
          if (c === '\\' && quote === '"') {
            j += 1
            delim += line[j] ?? ''
            j += 1
            continue
          }
          delim += c
          j += 1
          continue
        }
        if (c === "'" || c === '"') {
          quote = c
          j += 1
          continue
        }
        if (c === '\\') {
          j += 1
          delim += line[j] ?? ''
          j += 1
          continue
        }
        if (/[A-Za-z0-9_.-]/.test(c)) {
          delim += c
          j += 1
          continue
        }
        break
      }
      if (delim !== '') out.push({ delim, stripTabs })
      i = j
      atWordStart = false
      continue
    }
    if (ch === ' ' || ch === '\t') {
      atWordStart = true
      i += 1
      continue
    }
    if (';|&()<>'.includes(ch)) {
      atWordStart = true
      i += 1
      continue
    }
    atWordStart = false
    i += 1
  }
  return out
}

/** 折引号、去转义、认 `#` 注释，把一段文本切成词与运算符。 */
function tokenizeShell(text: string): ShellToken[] {
  const toks: ShellToken[] = []
  let word = ''
  let hasWord = false
  let atWordStart = true
  let i = 0
  const flush = (): void => {
    if (hasWord) toks.push({ kind: 'word', text: word })
    word = ''
    hasWord = false
  }
  while (i < text.length) {
    const ch = text[i] ?? ''
    if (ch === '\\') {
      const next = text[i + 1]
      if (next === '\n') {
        i += 2 // 行继续：不产生分隔
        continue
      }
      if (next != null) {
        word += next
        hasWord = true
        atWordStart = false
        i += 2
        continue
      }
      i += 1
      continue
    }
    if (ch === "'") {
      const end = text.indexOf("'", i + 1)
      word += end === -1 ? text.slice(i + 1) : text.slice(i + 1, end)
      hasWord = true
      atWordStart = false
      i = end === -1 ? text.length : end + 1
      continue
    }
    if (ch === '"') {
      i += 1
      while (i < text.length && text[i] !== '"') {
        const c = text[i] ?? ''
        if (c === '\\' && i + 1 < text.length) {
          const escaped = text[i + 1] ?? ''
          if (escaped !== '\n') word += escaped
          i += 2
          continue
        }
        word += c
        i += 1
      }
      hasWord = true
      atWordStart = false
      i += 1
      continue
    }
    if (ch === '#' && atWordStart) {
      const nl = text.indexOf('\n', i)
      i = nl === -1 ? text.length : nl
      continue
    }
    if (ch === ' ' || ch === '\t') {
      flush()
      atWordStart = true
      i += 1
      continue
    }
    if ('\n;&|()`'.includes(ch)) {
      flush()
      let op = ch
      const next = text[i + 1] ?? ''
      if ((ch === ';' || ch === '&' || ch === '|') && next === ch) op += next
      else if (ch === '|' && next === '&') op += next
      toks.push({ kind: 'op', text: op })
      i += op.length
      atWordStart = true
      continue
    }
    if (ch === '>' || ch === '<') {
      flush()
      let op = ch
      i += 1
      const next = text[i] ?? ''
      if (next === ch) {
        op += next
        i += 1
      }
      const after = text[i] ?? ''
      if (after === '&' || after === '-') {
        op += after
        i += 1
      }
      toks.push({ kind: 'op', text: op })
      atWordStart = true
      continue
    }
    word += ch
    hasWord = true
    atWordStart = false
    i += 1
  }
  flush()
  return toks
}

/** 取路径的最后一段（`/usr/local/bin/forge` → `forge`）。 */
function baseName(path: string): string {
  const cut = path.lastIndexOf('/')
  return cut === -1 ? path : path.slice(cut + 1)
}

/** 把一条命令切成「简单命令」的 argv。重定向运算符本身与它的目标都不是参数，丢掉。 */
function commandSegments(command: string): string[][] {
  const toks = tokenizeShell(stripHeredocBodies(command))
  const segments: string[][] = []
  let cur: string[] = []
  let skipTarget = false
  for (let i = 0; i < toks.length; i++) {
    const tok = toks[i]!
    if (tok.kind === 'op' && tok.text === '(' && opIs(toks[i + 1], ')') && wordIs(toks[i + 2], '{')) {
      // **函数定义** `名字() { … }`：定义一个函数**不执行**它里面的命令。整段（含配对的 `}`）
      // 跳过，否则 `f() { forge run; }` 会被当成"执行了 forge run"。
      // ⚠ `{ forge run; }`（命令组，**会**执行）不走这条分支：它前面没有 `()`。
      cur = [] // 函数名本身不是一条被执行的命令
      let depth = 0
      i += 2 // 停在 `{`
      for (; i < toks.length; i++) {
        if (wordIs(toks[i], '{')) depth += 1
        else if (wordIs(toks[i], '}')) {
          depth -= 1
          if (depth <= 0) break
        }
      }
      skipTarget = false
      continue
    }
    if (tok.kind === 'op') {
      if (SEPARATOR_OPS.has(tok.text)) {
        if (cur.length > 0) segments.push(cur)
        cur = []
        skipTarget = false
        continue
      }
      // 重定向：紧邻的纯数字词是 fd（形如 `2>日志`），下一个词是目标 —— 两者都不是参数。
      if (/^[0-9]+$/.test(cur[cur.length - 1] ?? '')) cur.pop()
      skipTarget = true
      continue
    }
    if (skipTarget) {
      skipTarget = false
      continue
    }
    cur.push(tok.text)
  }
  if (cur.length > 0) segments.push(cur)
  return segments
}

/**
 * `forge` 之后的形状：零个或多个 flag token，然后**精确**一个 `run`。
 *
 * 每个 flag 按**确定的 arity** 走（见 `BOOLEAN_FLAGS` / `EXIT_FLAGS`）：
 * - `--<名>=<值>` 自带值 ⇒ 吃一个 token；
 * - 已知无值的 flag ⇒ 不吃值（`forge --replace run …` 里 `run` 是子命令）；
 * - 其余（含未知 flag）⇒ **保守假设它带一个值**，吃掉下一个 token（`forge --<名带值> run`
 *   因此**不**被当成构建发起：真实 CLI 会把 `run` 当那个 flag 的值，构建压根没提交）。
 *
 * ⚠ 代价要认下来：**无值但不在白名单表里的 flag + `run`** 会漏认（方向朝"少认"）。
 * 不追求通用 shell / CLI 解析器，只按这张表处理。
 */
function flagsThenRun(argv: string[], k: number, seen: Set<number>): boolean {
  if (seen.has(k)) return false // 剪枝：只前进的分支会重复到达同一个 k
  seen.add(k)
  const tok = argv[k]
  if (tok === 'run') {
    // `forge run --help` / `forge run --version`：clap 把这个 flag **自己**吃掉、打完 help 就退出
    // ⇒ 不是一次构建。判据是它**紧跟在 `run` 后面**——`run` 之后本来就该是远端命令，
    // 不是 forge 的 flag（SKILL.md：写在 run 后面的会被吞进远端 argv）。
    // ⇒ `forge run ./gradlew :app:assembleDebug --help` 里的 `--help` 属于远端 argv，**仍是构建**。
    return !EXIT_FLAGS.has(argv[k + 1] ?? '')
  }
  if (tok == null) return false
  if (!tok.startsWith('--')) return false
  if (EXIT_FLAGS.has(tok)) return false
  if (tok.includes('=')) return flagsThenRun(argv, k + 1, seen)
  if (BOOLEAN_FLAGS.has(tok)) return flagsThenRun(argv, k + 1, seen)
  return flagsThenRun(argv, k + 2, seen)
}

/** 一段 argv 是不是真的在跑 `forge run`。 */
function segmentIsForgeRun(argv: string[]): boolean {
  let k = 0
  while (k < argv.length && ASSIGNMENT_RE.test(argv[k] ?? '')) k += 1
  while (k < argv.length && LEADING_RESERVED.has(argv[k] ?? '')) k += 1
  if (baseName(argv[k] ?? '') !== 'forge') return false
  return flagsThenRun(argv, k + 1, new Set())
}

/**
 * 本会话这条 Bash 命令**真的执行**了 `forge run` 吗。
 *
 * 与用户实际敲法对齐：`forge run`、`forge <flag> <值> run`、`forge <flag>=<值> run`
 * （flag 都写在子命令前面）、`FORGE_HOME=… forge run …`、`cd x && forge run …`；
 * 而 `echo "forge run"` / `grep 'forge run'` / heredoc 正文 / `forge runner` 一律不认。
 *
 * ⚠ 这里**刻意不把具体 flag 名字写出来**：`scripts/check-skill-flags.sh` 会把
 * `forge-cc-plugin/` 下所有双横线 flag 字样拿去比对白名单（被挡的运维 flag 连"不要用它"
 * 这种写法都不许出现——那句话本身就是用法教学），而本文件在它的扫描范围内。
 */
function isForgeRunCommand(command: string): boolean {
  return commandSegments(command).some(segmentIsForgeRun)
}

// ─────────────────────────── 会话作用域 ───────────────────────────

/**
 * 发起窗口。**模块级**（不落 `$.state`）：它描述的是「本会话此刻有一条 forge 命令在跑」，
 * 热重载把它丢掉是对的——窗口的作用是**把 job 钉进 `$.state.mine`**，钉完就不需要它了。
 *
 * `openedAtMs == null` = 开窗那一刻**读不到本机时钟**（时间闸门因此不可用，见 `poll`）。
 *
 * `seq` 是这一次开窗的序号：**并行工具调用**下会有多条 `forge run` 同时在跑，各自在结束时
 * 只想关掉**自己**那一个。
 */
type LaunchWindow = { seq: number; openedAtMs: number | null; closesAtMs: number | null }

/**
 * 同时在跑的窗口用**多槽**存 —— **不是单值**。
 *
 * 🔴 单槽会漏认（2026-10-15 复核）：第二条 `forge run` 一开窗就把第一条的 `openedAtMs` 覆盖掉，
 * 于是**先开那条**的构建若 `startedAtMs` 早于后者的开窗时刻，会被时间闸门整个挡掉 ⇒ 两条真实
 * 并发的构建只认后一条。数组**有界**（`MAX_LAUNCH_WINDOWS`），超出丢最老的。
 */
let launchWindows: LaunchWindow[] = []
const MAX_LAUNCH_WINDOWS = 8
/** 开窗序号自增器（见 `LaunchWindow.seq`）。 */
let launchSeq = 0

/**
 * 读不到时钟时，「命令还在跑」那个窗口**没有任何时间依据** ⇒ 用**轮询拍数**给一个有界寿命。
 *
 * 🔴 为什么必须有它：窗口的天然上界是 `tool.call` 的 `finally`，而 `finally` 可能永远回不来
 * （热重载丢了它）或永远算不出（时钟一直读不到）。没有这条兜底，`closesAtMs == null` 就是一个
 * **永久的活动资格** —— 正是本次要修的 bug 的形态。30 拍 ≈ 30 秒（`POLL_MS` = 1000），
 * 与 `LAUNCH_GRACE_MS` 同量级。
 */
const UNTIMED_WINDOW_POLLS = 30
let untimedPolls = 0

/**
 * 本会话**未决观察账本**在 `$.state` 里的键（2026-10-15，leader 批准的最小模型）。
 *
 * 它回答的问题与 `mine` 不同，所以必须**分家**：
 *  · `forge.mine.jobIds` 是**归属遗产**（只增不减的历史，用来筛"这条是不是本会话的"）；
 *  · `forge.observations.pending` 是**未决的观察关系**——已确证由本会话认领、且收到过合法
 *    `observing`、**至今没有收到任何可靠结束证据**的那些身份。
 *
 * 🔴 为什么不能继续拿 `mine.observing` 当活动证据：它与归属挤在同一格里，`mine` 一读坏就
 * 连同活动证据一起没了 —— 而"读坏了"根本不是"这条构建结束了"。旧实现靠一份内存副本 + 30 拍
 * TTL 兜底，于是**一条真在跑的构建会因为连续 31 次取数失败被判成没在跑**（reviewer 实测），
 * 热重载还会把那份内存副本清零、证据当场丢失。**取数失败的次数不是结束证据。**
 *
 * 撤销只有两条来源（且只在"有效且完整的一帧"上）：可靠终态（`completed`/`failed`/`stopped`），
 * 或**权威缺席**（这条不再出现在这一帧里）。其余一切（连不上 / 404 / 401 / 坏 JSON /
 * 契约版本不符 / 读不懂的条目 / `unknown` / `unreadable` / `unsupported` / `mine` 读坏）
 * 都**不撤销**，只保留。
 *
 * 「未决」不等于"此刻正在跑"——它只表示**还没拿到结束证据**。所以拿它当活动证据时，文案必须
 * 说"无法确认"，不许说"仍在跑"。
 *
 * 键**不存在** = 未初始化（老版本没写过）；`{ pending: [] }` = 已初始化为空。这两态必须分开，
 * 否则"从历史 `mine.observing` 迁移一次"会退化成"每次账本为空就复活历史"（见 `poll` 的迁移段）。
 */
const OBSERVATIONS = { plugin: 'forge', key: 'observations' } as const

/**
 * 本会话这份账本的**内存镜像**（`null` = 本会话还从没成功读/写过它）。
 *
 * 只补一种场景：**写账本失败**时，这一拍已经真实观察到的关系不该因为写不进去而丢失。
 * 所以它是"同一个账本的最后有效值"，**不是第二份永久 fallback**：一成功读/写就立刻覆盖它，
 * 而且**没有 TTL** —— 拿失败次数或时长给它判死刑，与"用失败计数当结束证据"是同一个错误。
 */
let observationsMirror: Set<string> | null = null

/**
 * 上一次账本**没写进去**（dirty）吗。
 *
 * 🔴 为什么必须有它（tar-investigator 的 ④）：写失败之后，**内存镜像比持久的那份更新**。
 * 而下一拍 `readLedger` 读回来的是**旧的持久值** —— 拿它盖回镜像，等于"写失败一次就丢掉本轮
 * 观察结果"。dirty 期间一律**以镜像为准**，直到某一次写成功才清掉。
 * 有效的**空值也有权威性**：观察到"结束了、账本该空了"却没写进去时，同样标 dirty，
 * 免得下一拍从旧持久值里把已经结束的构建复活。
 *
 * ⚠ 它是模块变量 ⇒ 热重载会丢（那时只能读回持久值）。这是"写不进去"的诚实代价，不是"假称已撤销"。
 */
let observationsDirty = false

/** 这个窗口还开着吗。`closesAtMs == null` = 那条命令还在跑（开窗未关）。 */
function windowOpen(window: LaunchWindow, nowMs: number): boolean {
  return window.closesAtMs == null || nowMs < window.closesAtMs
}

/**
 * 取此刻仍开着的窗口，**顺手清理与收敛**（every 调用者都走这里，过期窗口不会留着）。
 *
 * 🔴 **过期即清**是 2026-10-15 修的一条 bug：旧实现只让「窗口还开着吗」返回 false，
 * 窗口对象一直挂着，而别处判的是「对象在不在」⇒ 窗口过期以后本会话**仍被当成发起过构建**，
 * 于是构建早就结束、窗口早就过期，断连卡还是每秒弹一次，收不掉。
 *
 * 三种收敛：
 * - 有时间依据的：过期即从数组里删掉；
 * - `openedAtMs == null`（开窗时读不到时钟）而时钟**现在能读** ⇒ 补一个上界
 *   （`nowMs + LAUNCH_GRACE_MS`），把它变成**有限**的活动资格（仍不参与时间闸门）；
 * - 时钟**始终读不到** ⇒ 只能按轮询拍数封顶（`UNTIMED_WINDOW_POLLS`）。
 */
function liveWindows(nowMs: number | null): LaunchWindow[] {
  if (nowMs == null) {
    if (launchWindows.some((window) => window.closesAtMs == null)) {
      untimedPolls += 1
      if (untimedPolls > UNTIMED_WINDOW_POLLS) launchWindows = []
    }
    return launchWindows
  }
  untimedPolls = 0
  launchWindows = launchWindows
    .filter((window) => windowOpen(window, nowMs))
    .map((window) => (window.openedAtMs == null && window.closesAtMs == null ? { ...window, closesAtMs: nowMs + LAUNCH_GRACE_MS } : window))
  return launchWindows
}

/**
 * 一条记录的身份键。**两个都取**：提交阶段 `jobId` 是 null（`pending`），只钉 jobId 会
 * 在 promote 之后认不出同一条（而只钉 runId 又会让「服务端换了 jobId」这种事无从体现）。
 * 匹配时任意一个命中即算本会话的。
 */
function jobKeys(job: ProgressJob): string[] {
  const keys: string[] = [job.runId]
  if (job.jobId != null) keys.push(job.jobId)
  return keys
}

function isMine(ids: Set<string>, job: ProgressJob): boolean {
  return jobKeys(job).some((key) => ids.has(key))
}

/**
 * 这条记录是不是"开始得不早于**某一条**仍开着的窗口"（时间闸门，见 `poll` 的钉住段）。
 *
 * `startedAtMs == null` 的 pending 记录**无条件算覆盖**（它根本还没有开始时刻可比）。
 * **多槽**：只要任一条窗口能覆盖它就算 —— 只留一条窗口会让先开那条的构建被后来那条的
 * 开窗时刻整个挡掉。
 */
function withinAnyWindow(startedAtMs: number | null, openedAts: number[]): boolean {
  if (startedAtMs == null) return true
  return openedAts.some((openedAt) => startedAtMs >= openedAt - LAUNCH_CLOCK_SKEW_MS)
}

/** `$.state.mine` 读回来的样子。 */
type MineState = {
  /** 本会话已确认由自己发起的 jobId/runId。**历史，只增不减。** */
  ids: Set<string>
  /**
   * `ids` 里**上次成功轮询时仍在 `observing`** 的那些 —— 也就是「**未结束的订阅**」。
   *
   * 🔴 它是「本会话还在跑一条构建」唯一能**跨热重载存活**的证据（窗口是模块变量，热重载必丢）。
   * 构建结束（终态）/ 观察停止（`stopped`）/ 本机不再有这条记录时，它会被清空 ⇒ 会话回到
   * 不活动态、故障卡不再弹（用户要的「结束/过期后不再弹卡」）。
   */
  observing: Set<string>
}

/** 把一份 id 列表校验成集合。`undefined`（老版本写下的形状）当空集合，别的非数组值一律抛。 */
function idSet(list: unknown, field: string): Set<string> {
  if (list === undefined) return new Set() // 老版本只写了 jobIds ⇒ observing 缺失是合法的升级态
  if (!Array.isArray(list)) {
    throw new Error(`forge.mine.${field} 不是字符串数组（${typeof list}）`)
  }
  const out = new Set<string>()
  for (const one of list) {
    if (typeof one !== 'string' || one === '') {
      throw new Error(`forge.mine.${field} 里有一个不是非空字符串的元素（${typeof one}）`)
    }
    out.add(one)
  }
  return out
}

/**
 * 读回本会话的 `mine` 状态。
 *
 * 🔴 **形状不对要抛，不能默默当空**：`mine` 一旦读成空集合，`poll` 就会认为「本会话没有发过
 * 构建」⇒ band 空着，而它与「本来就没有构建」在这一屏上同形。抛出去由 `poll` 画一张
 * **本会话维度**的故障卡 —— **不是**把整机最新那条冒充成本会话的（2026-10-15 修：旧实现在
 * 这里退回「整机最新一条」，把别人的构建画到本会话 band 上）。
 * （独立探针 2026-10-09 复现：`mine.jobIds = 42` 时旧实现静默返回空集合、无任何标注。）
 *
 * 「从没写过」是**合法**的一态（`$.state.get` 对没写过的 key 给 `undefined`）⇒ 空集合；
 * 「写过一个不合契约的东西」才是异常。
 */
async function readMine($: EngineInterface): Promise<MineState> {
  const held = await $.state.get(MINE)
  const raw: unknown = held?.value
  if (raw == null) return { ids: new Set(), observing: new Set() }
  if (typeof raw !== 'object' || Array.isArray(raw)) {
    throw new Error(`forge.mine 的形状不是 { jobIds, observing }（${typeof raw}）`)
  }
  const bag = raw as { jobIds?: unknown; observing?: unknown }
  return { ids: idSet(bag.jobIds, 'jobIds'), observing: idSet(bag.observing, 'observing') }
}

/** 写回。`ids` 由调用方合并好，`observing` 必须是 `ids` 的子集。 */
async function writeMine($: EngineInterface, ids: Set<string>, observing: Set<string>): Promise<void> {
  await $.state.set(MINE, { jobIds: [...ids].sort(), observing: [...observing].sort() })
}

/** 两份集合内容相等吗（用来避免空闲时每秒白写一次 `$.state`）。 */
function sameIds(a: Set<string>, b: Set<string>): boolean {
  if (a.size !== b.size) return false
  for (const one of a) if (!b.has(one)) return false
  return true
}

/**
 * 读本会话的**未决观察账本**（见 `OBSERVATIONS`）。
 *
 * 返回 `null` = 这个键**从没被写过**（未初始化）。这与"写过但是空的"是两态，必须分得开：
 * `poll` 只对**未初始化**做一次从历史 `mine.observing` 的迁移，之后哪怕账本为空也不再迁移，
 * 否则"可靠结束后旧源又把活动复活"会从迁移这条路回来。
 *
 * 形状不对**抛**（不许默默当空 —— 那与"本会话没有未结束的构建"在这一屏上同形）。
 */
async function readLedger($: EngineInterface): Promise<Set<string> | null> {
  const held = await $.state.get(OBSERVATIONS)
  const raw: unknown = held?.value
  if (raw == null) return null
  if (typeof raw !== 'object' || Array.isArray(raw)) {
    throw new Error(`forge.observations 的形状不是 { pending }（${typeof raw}）`)
  }
  const bag = raw as { pending?: unknown }
  const list = bag.pending
  if (list === undefined) throw new Error('forge.observations 缺少 pending')
  if (!Array.isArray(list)) throw new Error(`forge.observations.pending 不是字符串数组（${typeof list}）`)
  const out = new Set<string>()
  for (const one of list) {
    if (typeof one !== 'string' || one === '') {
      throw new Error(`forge.observations.pending 里有一个不是非空字符串的元素（${typeof one}）`)
    }
    out.add(one)
  }
  return out
}

/** 写未决观察账本。**写不进去要抛**：调用方要靠它区分"已可靠撤销"与"只是本地这么认为"。 */
async function writeLedger($: EngineInterface, pending: Set<string>): Promise<void> {
  await $.state.set(OBSERVATIONS, { pending: [...pending].sort() })
}

/**
 * 语义状态的**唯一提交入口**（tar-investigator 的收口要求）—— 迁移、新增、撤销、有效空
 * 四条路径**都走这里**，不许各写一份 try/catch（那正是上一版漏掉"迁移写失败没更新镜像"的原因）。
 *
 * 顺序是**先语义、后持久化**：
 *  1. 先把内存镜像更新成 `next`（它是最新**已确认的语义值**）并标 `dirty` —— 所以哪怕下面
 *     `set` 抛了，"可靠终态已经撤销"这个语义结果也不会被回滚（旧持久值无权覆盖它）；
 *  2. 再尝试持久化；**成功才清 dirty**。
 * `next` 是**空集合也是有效值**，不是"未初始化"：撤销写失败时镜像里的空值同样权威。
 *
 * 抛出的异常交给调用方去报会话诊断 —— 它是"没写进去"这件事，不是活动证据。
 */
async function commitLedger($: EngineInterface, next: Set<string>): Promise<void> {
  observationsMirror = new Set(next)
  observationsDirty = true
  await writeLedger($, next)
  observationsDirty = false
}

/** `$.state` 里那条启动票据的形状（见 `LAUNCH`）。`closedAtMs == null` = 命令还在跑。 */
type LaunchTicket = { openedAtMs: number; closedAtMs: number | null }

/** 读票据。读不懂的票据**当没有**（它只影响热重载那次恢复，不是正确性前提 ⇒ 不值得报错）。 */
async function readLaunchTicket($: EngineInterface): Promise<LaunchTicket | null> {
  const held = await $.state.get(LAUNCH)
  const raw: unknown = held?.value
  if (raw == null || typeof raw !== 'object' || Array.isArray(raw)) return null
  const bag = raw as { openedAtMs?: unknown; closedAtMs?: unknown }
  if (typeof bag.openedAtMs !== 'number' || !Number.isFinite(bag.openedAtMs)) return null
  const closedAtMs = typeof bag.closedAtMs === 'number' && Number.isFinite(bag.closedAtMs) ? bag.closedAtMs : null
  return { openedAtMs: bag.openedAtMs, closedAtMs }
}

/** 写票据。写不进去**不抛**：它只是加速器，写失败最坏就是热重载后少认一次。 */
async function writeLaunchTicket($: EngineInterface, ticket: LaunchTicket | null): Promise<void> {
  try {
    await $.state.set(LAUNCH, ticket)
  } catch {
    // 见上。
  }
}

/** `$.clock.now()`；读不到就 null（**不抛**，调用方都要继续往下走）。 */
async function nowMsOrNull($: EngineInterface): Promise<number | null> {
  try {
    const value = await $.clock.now()
    return Number.isFinite(value) ? value : null
  } catch {
    return null
  }
}

/**
 * 取当前发起窗口：先看模块变量，**热重载把模块变量丢了就靠 `$.state` 里那条票据恢复**。
 *
 * 🔴 恢复出来的窗口**从不留 `closesAtMs == null`**（见 `LAUNCH_TICKET_MAX_MS`）：
 *   - 命令已经返回过（票据有 `closedAtMs`）⇒ 复活到 `closedAtMs + LAUNCH_GRACE_MS` 为止；
 *   - 命令还在跑（`closedAtMs == null`，`finally` 随热重载一起丢了）⇒ 复活到
 *     `openedAtMs + LAUNCH_TICKET_MAX_MS` 这个**明确上界**为止。
 * 过了界就把票据删掉，下一拍不再恢复 ⇒ 活动资格**有界**，不会永久挂着。
 *
 * 「已钉住的观察关系」不靠这条票据续命（那是 `mine.observing` 的活）；票据补的是**更窄**的
 * 一种场景：`forge run` 已经开窗、**还没钉到 job** 就热重载了 —— 那时 observing 还是空的，
 * 单靠它保不住。
 */
async function activeWindows($: EngineInterface, nowMs: number | null): Promise<LaunchWindow[]> {
  const open = liveWindows(nowMs)
  if (open.length > 0 || nowMs == null) return open
  const ticket = await readLaunchTicket($)
  if (ticket == null) return open
  // 🔴 票据**一次性**：读过就销账，所以热重载最多换回**一个短恢复窗口**，
  //    绝不会因为"票据还在"而长期授予活动资格。
  await writeLaunchTicket($, null)
  // 上界只有两条来源，都不靠"猜"：
  //  · 命令已经返回过（票据有 `closedAtMs`）⇒ 原本就有的 `closedAtMs + LAUNCH_GRACE_MS`；
  //  · 命令的结束事件回不来（`closedAtMs == null`）⇒ **从现在起的一个 `LAUNCH_GRACE_MS`**
  //    短恢复窗（不是"再活 2 小时"——那只是把"永久误报"换成"两小时误报"）。
  const deadline = ticket.closedAtMs != null ? ticket.closedAtMs + LAUNCH_GRACE_MS : nowMs + LAUNCH_GRACE_MS
  if (nowMs >= deadline) return open
  launchWindows = [{ seq: ++launchSeq, openedAtMs: ticket.openedAtMs, closesAtMs: deadline }]
  return launchWindows
}

/**
 * 本会话此刻有没有**在跑、或尚未收到结束证据**的 forge 构建 —— **所有故障卡**显不显示的唯一闸门。
 *
 * 两条判据取或（窗口由调用方先算好，避免同一个 `poll` 里重复消费一次性票据）：
 *   ① 发起窗口**此刻仍开着**（`forge run` 还在跑，或在命令返回后的 30 秒宽限里）；
 *   ② **未决观察账本非空**：本会话认领过、收到过合法 `observing`、且**至今没有任何可靠结束证据**。
 *
 * 🔴 ② 判的是"**还没拿到结束证据**"，**不是**"此刻正在跑" —— 由它单独撑起来的卡不许声称任务
 * 仍在运行，只能说"当前状态无法确认"（见 `poll` 的 `stateBroken` 分支）。
 *
 * 🔴 为什么必须换掉旧判据（2026-10-15）：旧实现是「本会话**发起过**」—— `launchWindow`
 * 非 null（过期也不清）或者 `mine` 非空（**只增不减的历史**）。于是只要这个会话曾经起过
 * 一次构建，哪怕它早就结束、窗口早就过期，断连卡都会一直弹。**历史归属 ≠ 当前活动。**
 * 独立探针复现的两条就在这一条上：`mine=['completed-historical-job']`（历史终态）仍弹卡、
 * 「own job → 终态过期 → 空 → 断连」仍弹卡。
 * （活动证据为什么还必须与 `mine` 分家、见 `OBSERVATIONS`：`mine` 一读坏就没了，而读坏不是结束。）
 */
function sessionHasActiveBuild(windows: LaunchWindow[], pending: Set<string>): boolean {
  if (windows.length > 0) return true
  return pending.size > 0
}

/**
 * 工程闸门的期望值：把 cwd（退一步，会话根）下的 `.forge/config.toml` 的根级 `name` 读出来。
 *
 * 返回 `null` = **不做闸门**（读不到文件、没有 name）；不支持的值抛错走明确兜底。这与「配置里写了个别的名字」
 * 是两件事：前者照单全收，后者真的挡。理由见文件头「工程闸门」那一节。
 *
 * ⚠ 只认**根级** `name`：`forge` 的 `ProjectConfig.name` 是根字段，而文件里还有别的段
 * （`[sync]` / `[cache]` 等）各自可能带 `name` ⇒ 第一个 `[` 之后的同名键**不算数**。
 */
async function projectGate($: EngineInterface): Promise<string | null> {
  const dirs: string[] = []
  try {
    dirs.push(await $.session.cwd())
  } catch {
    // cwd 读不到不是失败：退到 root 再试（下面那一步同样可能失败，一起兜住）。
  }
  try {
    const root = await $.session.root()
    if (root !== '' && !dirs.includes(root)) dirs.push(root)
  } catch {
    // 同上。
  }
  for (const dir of dirs) {
    const text = await readTextOrNull($, `${dir.replace(/\/+$/, '')}/.forge/config.toml`)
    if (text == null) continue
    const name = rootTomlString(text, 'name')
    if (name != null) return name
  }
  return null
}

/** 读文本；读不到返回 null（`$.fs.read` 在文件不存在时是 reject）。 */
async function readTextOrNull($: EngineInterface, path: string): Promise<string | null> {
  try {
    return await $.fs.read(path)
  } catch {
    return null
  }
}

/**
 * 从 TOML 里取一个**根级**的字符串值。刻意只做这一件事（不引 TOML 解析器：插件里没有依赖，
 * 而且我们只要一个 `name = "..."`）。第一个段头 `[` 之后的键一律不看。
 *
 * 注释行以 `#` 开头；值支持双引号与单引号两种写法（TOML 两种都合法）。
 */
function rootTomlString(text: string, key: string): string | null {
  const head = text.split(/^\s*\[/m, 1)[0] ?? ''
  const hit = new RegExp(`^[ \\t]*${key}[ \\t]*=[ \\t]*(.*)$`, 'm').exec(head)
  if (hit == null) return null
  const raw = (hit[1] ?? '').trim()
  const quote = raw[0]
  if ((quote !== '"' && quote !== "'") || raw.startsWith(quote.repeat(3))) {
    throw new Error(`工程配置 ${key} 不是受支持的单行 TOML 字符串`)
  }
  const escapes: Record<string, string> = { b: '\b', t: '\t', n: '\n', f: '\f', r: '\r', '"': '"', '\\': '\\' }
  let value = ''
  for (let i = 1; i < raw.length; i++) {
    const char = raw[i]!
    if (char === quote) {
      const tail = raw.slice(i + 1).trim()
      if (tail !== '' && !tail.startsWith('#')) throw new Error(`工程配置 ${key} 字符串后有非法内容`)
      if (value === '') throw new Error(`工程配置 ${key} 不能为空`)
      return value
    }
    if (char.charCodeAt(0) < 32 && char !== '\t') throw new Error(`工程配置 ${key} 含非法控制字符`)
    if (quote === '"' && char === '\\') {
      const escaped = raw[++i]
      if (escaped === 'u' || escaped === 'U') {
        const width = escaped === 'u' ? 4 : 8
        const hex = raw.slice(i + 1, i + 1 + width)
        if (hex.length !== width || !/^[0-9a-fA-F]+$/.test(hex)) throw new Error(`工程配置 ${key} 的 Unicode 转义无效`)
        const scalar = parseInt(hex, 16)
        if (scalar > 0x10ffff || (scalar >= 0xd800 && scalar <= 0xdfff)) throw new Error(`工程配置 ${key} 的 Unicode 码点无效`)
        value += String.fromCodePoint(scalar)
        i += width
      } else {
        if (escaped == null || !Object.prototype.hasOwnProperty.call(escapes, escaped)) throw new Error(`工程配置 ${key} 含未知转义`)
        value += escapes[escaped]
      }
    } else {
      value += char
    }
  }
  throw new Error(`工程配置 ${key} 的字符串没有闭合`)
}

// ─────────────────────────── 响应 → Snap ───────────────────────────

function numOrNull(value: unknown): number | null {
  return typeof value === 'number' && Number.isFinite(value) ? value : null
}

function strOrNull(value: unknown): string | null {
  return typeof value === 'string' && value !== '' ? value : null
}

/** 一行的故障卡（`Snap` 的 problem 分支）。 */
function problem(title: string, detail: string | null, hint: string | null, plainLayout: boolean): Snap {
  return { kind: 'problem', title, detail, hint, plainLayout }
}

/** 原始错误文本压成一行——**不吞诊断**，但要能塞进 band 的一行。 */
function oneLine(value: unknown): string | null {
  const text = value instanceof Error ? value.message : typeof value === 'string' ? value : null
  if (text == null) return null
  const flat = text.replace(/\s+/g, ' ').trim()
  return flat === '' ? null : flat.slice(0, 160)
}

function stepOf(raw: unknown): ProgressStep | null {
  if (raw == null || typeof raw !== 'object') return null
  const row = raw as Record<string, unknown>
  const key = strOrNull(row.key)
  const state = strOrNull(row.state)
  if (key == null || state == null) return null
  return { key, state, durationMs: numOrNull(row.durationMs) }
}

/**
 * 同步采样。契约里 `phase` / `bytesSent` / `bytesTotal` / `elapsedMs` 都是非空的，
 * **任何一个缺失就让整条采样作废**（返回 null ⇒ 卡片退回 preparing），
 * 而不是拿 0 顶上去——`?? 0` 会让界面上出现一个看起来很像真的 0%。
 */
function syncOf(raw: unknown): ProgressSync | null {
  if (raw == null || typeof raw !== 'object') return null
  const row = raw as Record<string, unknown>
  const phase = strOrNull(row.phase)
  const bytesSent = numOrNull(row.bytesSent)
  const bytesTotal = numOrNull(row.bytesTotal)
  const elapsedMs = numOrNull(row.elapsedMs)
  if (phase == null || bytesSent == null || bytesTotal == null || elapsedMs == null) return null
  return {
    phase,
    bytesSent,
    bytesTotal,
    throughputBytesPerSecond: numOrNull(row.throughputBytesPerSecond),
    etaMs: numOrNull(row.etaMs),
    elapsedMs,
  }
}

/** 最终统计独立于实时采样；必填计数缺失时不编造完成数据。 */
function syncFinalOf(raw: unknown): ProgressSyncFinal | null {
  if (raw == null || typeof raw !== 'object') return null
  const row = raw as Record<string, unknown>
  const bytesSent = numOrNull(row.bytesSent)
  const bytesTotal = numOrNull(row.bytesTotal)
  const elapsedMs = numOrNull(row.elapsedMs)
  if (bytesSent == null || bytesTotal == null || elapsedMs == null) return null
  return {
    bytesSent,
    bytesTotal,
    throughputBytesPerSecond: numOrNull(row.throughputBytesPerSecond),
    etaMs: numOrNull(row.etaMs),
    elapsedMs,
  }
}

function queueOf(raw: unknown): ProgressQueue | null {
  if (raw == null || typeof raw !== 'object') return null
  const row = raw as Record<string, unknown>
  const scope = strOrNull(row.scope)
  if (scope == null) return null
  return { position: numOrNull(row.position), scope, etaSeconds: numOrNull(row.etaSeconds) }
}

/**
 * 拉产物的实时采样（本轮新增的契约字段）。契约里 `index` / `mode` / `bytesReceived` /
 * `elapsedMs` 都非空，**缺一个就让整条采样作废**（同 `syncOf` 的纪律：不做 `?? 0` 顶替）。
 *
 * 🔴 `mode` 是「全量还是差量」的**唯一权威**：差量传的字节与产物总大小没有可比关系
 * ⇒ 那时**不画百分比**（见 `artifactSuffix`）。
 */
function pullOf(raw: unknown): PullSample | null {
  if (raw == null || typeof raw !== 'object') return null
  const row = raw as Record<string, unknown>
  const index = numOrNull(row.index)
  const mode = strOrNull(row.mode)
  const bytesReceived = numOrNull(row.bytesReceived)
  const elapsedMs = numOrNull(row.elapsedMs)
  if (index == null || mode == null || bytesReceived == null || elapsedMs == null) return null
  return {
    index,
    mode,
    bytesReceived,
    bytesTotal: numOrNull(row.bytesTotal),
    throughputBytesPerSecond: numOrNull(row.throughputBytesPerSecond),
    etaMs: numOrNull(row.etaMs),
    elapsedMs,
  }
}

/**
 * 最新一条构建日志（本轮新增的契约字段）。`line` 是**服务端去过 ANSI 并截断过**的单行文本，
 * mod 不自己再截（截断口径只有服务端那一份，两处截会互相打脸）；只做一次「压成一行」，
 * 免得它把 band 撑成两行。
 */
/** 日志长度由 server 的字符限与 renderer 的单行截断负责；不能按 UTF-16 摘要单元再次截断。 */
function logLine(value: string): string {
  return value.replace(/\s+/g, ' ').trim()
}

function lastLogOf(raw: unknown): LastLog | null {
  if (raw == null || typeof raw !== 'object') return null
  const row = raw as Record<string, unknown>
  const line = strOrNull(row.line)
  const atMs = numOrNull(row.atMs)
  const seq = numOrNull(row.seq)
  const source = strOrNull(row.source)
  const stream = strOrNull(row.stream)
  if (line == null || atMs == null || seq == null || source == null || stream == null) return null
  return { line: logLine(line), atMs, seq, source, stream }
}

/** 日志尾部契约；缺失/null 回退旧字段，空数组保持为空，不把它当作缺失。 */
function lastLogsOf(raw: unknown): ProgressLogLine[] | null {
  if (!Array.isArray(raw)) return null
  const lines: ProgressLogLine[] = []
  for (const item of raw.slice(-3)) {
    if (item == null || typeof item !== 'object') return null
    const row = item as Record<string, unknown>
    const atMs = numOrNull(row.atMs)
    if (typeof row.line !== 'string' || atMs == null || (row.source !== 'client' && row.source !== 'runner') || (row.stream !== 'stdout' && row.stream !== 'stderr')) return null
    lines.push({ line: logLine(row.line), atMs, source: row.source, stream: row.stream })
  }
  return lines
}

/**
 * 终结信息。`finishedAtMs` 缺失就整条作废（返回 null）——**倒计时的起算点不能猜**：
 * 猜错的表现是「早就结束的记录在屏幕上复活」，正是本次要消灭的那个现象。
 */
function terminalOf(raw: unknown): ProgressTerminal | null {
  if (raw == null || typeof raw !== 'object') return null
  const row = raw as Record<string, unknown>
  const outcome = strOrNull(row.outcome)
  const finishedAtMs = numOrNull(row.finishedAtMs)
  if (outcome == null || finishedAtMs == null) return null
  return { outcome, exitCode: numOrNull(row.exitCode), finishedAtMs }
}

/**
 * 把服务端的一条条目收敛成 `ProgressJob`。
 * **返回 null 表示这条读不懂**——读不懂的条目**不能静默丢掉**（那会让「读不懂」伪装成
 * 「没有构建」），调用方按「响应损坏」处理。
 */
function jobOf(raw: unknown, others: number): ProgressJob | null {
  if (raw == null || typeof raw !== 'object') return null
  const row = raw as Record<string, unknown>
  const runId = strOrNull(row.runId)
  const lifecycle = strOrNull(row.lifecycle)
  const availability = strOrNull(row.availability)
  if (runId == null || lifecycle == null || availability == null) return null

  const steps: ProgressStep[] = []
  if (Array.isArray(row.steps)) {
    for (const one of row.steps) {
      const step = stepOf(one)
      if (step != null) steps.push(step)
    }
  }
  // 契约里 command 是字符串数组，空数组归一成 null（不画那一段）。
  const command = Array.isArray(row.command)
    ? row.command.filter((part) => typeof part === 'string').join(' ')
    : (strOrNull(row.command) ?? null)

  return {
    runId,
    jobId: strOrNull(row.jobId),
    pending: row.pending === true,
    status: strOrNull(row.status),
    project: strOrNull(row.project),
    command: command === '' ? null : command,
    runner: strOrNull(row.runner),
    startedAtMs: numOrNull(row.startedAtMs),
    lastEventAtMs: numOrNull(row.lastEventAtMs),
    lifecycle,
    stage: strOrNull(row.stage),
    steps,
    sync: syncOf(row.sync),
    syncFinal: syncFinalOf(row.syncFinal),
    queue: queueOf(row.queue),
    pull: pullOf(row.pull),
    lastLog: lastLogOf(row.lastLog),
    lastLogs: lastLogsOf(row.lastLogs),
    terminal: terminalOf(row.terminal),
    availability,
    reason: strOrNull(row.reason),
    stale: row.stale === true,
    unknownStatus: row.unknownStatus === true,
    others,
  }
}

/** 本轮新增契约字段的本地形状（与 `types/index.d.ts` 的 `ProgressPull` / `ProgressLastLog` 一致）。 */
type PullSample = {
  index: number
  mode: string
  bytesReceived: number
  bytesTotal: number | null
  throughputBytesPerSecond: number | null
  etaMs: number | null
  elapsedMs: number
}
type LastLog = { line: string; atMs: number; seq: number; source: string; stream: string }

/**
 * 读一次 `/api/progress` → 一帧 `Snap`。
 * `null` = 无事可说（这台机器上 forge 的 UI 从没起来过，或本会话此刻没有正在进行的构建、
 * 远端也没有本会话的记录可画）。
 */
/** 上一帧终态卡是否还在 10 秒展示窗里。空闲停请求不能把倒计时卡冻在屏幕上。 */
async function terminalHoldPending($: EngineInterface): Promise<boolean> {
  try {
    const snap = await read($, SNAP)
    if (snap == null || snap.kind !== 'job') return false
    return terminalRemainsMs(snap.job, snap.asOfMs) != null
  } catch {
    return false
  }
}

async function poll($: EngineInterface): Promise<Snap | null> {
  const home = await forgeHome($)
  if (home == null) return null

  // 兜底版式开关**先读**：连它的读法都在下面每一次 `problem(...)` 里用得上。
  const plainLayout = await readNoBorderFlag($)
  /** 本函数内的故障帧快捷方式（外壳版式跟着 `plainLayout` 走）。 */
  const bad = (title: string, detail: string | null, hint: string | null): Snap => problem(title, detail, hint, plainLayout)

  // ① 本会话自己的**归属**状态先读：它不需要网络。读坏时**不能**退回「整机最新一条」
  //    （那等于把别人的构建冒充成本会话的），但读坏**也不等于没有活动**（证据在 ③ 那份独立账本里）。
  let mine: MineState
  let stateBroken: string | null = null
  try {
    mine = await readMine($)
  } catch (err) {
    mine = { ids: new Set(), observing: new Set() }
    stateBroken = oneLine(err)
  }

  // ② 发起窗口先算一次（一次性票据只该消费一次）。
  const windows = await activeWindows($, await nowMsOrNull($))

  // ③ **未决观察账本**（`OBSERVATIONS`）：与 `mine` 独立的、回答"本会话还有没有没拿到结束证据的
  //    构建"的那一格。**它才是活动证据**；`mine` 读坏不会碰它（这正是它存在的理由）。
  //
  //    迁移（一次性）：老版本只写过 `mine`，没有这个键 ⇒ 用历史 `mine.observing` 播一次种。
  //    ⚠ 三条纪律：① 只在键**不存在**时播（`{pending: []}` 是"已初始化且为空"，绝不再播种，
  //    否则可靠结束后旧源会把活动复活）；② `mine` 读坏时不播种（损坏不产生资格），留到下一拍；
  //    ③ 播种失败不致命，但这个游标值先进内存镜像。
  let pending: Set<string>
  let ledgerBroken: string | null = null
  try {
    const held = await readLedger($)
    // 🔴 dirty 期间**以内存镜像为准**：它比上一次持久化的那份更新（上一次没写进去）。
    //    拿旧的持久值盖回来，等于"写失败一次就丢掉本轮观察结果"（tar-investigator 的 ④）。
    //    ⚠ **空的 dirty 镜像也必须压过旧的非空持久值**（撤销没刷盘时不能复活）。
    const dirty = observationsDirty && observationsMirror != null
    if (dirty) {
      pending = new Set(observationsMirror as Set<string>)
    } else if (held != null) {
      pending = held
    } else if (stateBroken == null) {
      // 迁移（一次性）：老版本只写过 `mine`，这个键还不存在 ⇒ 用历史 `mine.observing` 播种。
      pending = new Set(mine.observing)
      // 与新增/撤销**同一个入口**：写失败也把镜像停在这次语义值上并标 dirty。
      try {
        await commitLedger($, pending)
      } catch (err) {
        ledgerBroken = oneLine(err)
      }
    } else {
      pending = new Set()
    }
    // 非 dirty 时镜像跟着**刚读到的持久值**走（dirty 时它已经是更新的那份，不许被覆盖）。
    if (!observationsDirty) observationsMirror = new Set(pending)
  } catch (err) {
    // 账本本身读不出来：这是"所有权威观察证据都损坏"的那条边界。这一轮若**本会话自己**
    // 读/写过它（内存镜像还在），镜像就是同一份账本的最后有效值，照旧算活动；镜像也没有
    // 来源时**不编造** —— 只剩窗口那一条证据（模型第 6 条）。
    ledgerBroken = oneLine(err)
    pending = observationsMirror != null ? new Set(observationsMirror) : new Set()
  }

  // ④ 活动闸：**所有故障卡**都只在本会话此刻有活动时才说（见 `sessionHasActiveBuild`）。
  //    ⚠ 它只闸**故障卡**，不闸「画哪条 job」——终态卡有 10 秒倒计时，仍需继续轮询才能算出。
  const active = sessionHasActiveBuild(windows, pending)
  // 空闲不发请求：没有窗口、没有未决账本、账本不脏，并且没有还在倒计时的终态卡。
  // 终态 10 秒、dirty 重试、坏 mine 但 pending 非空，都继续走下面的原路径。
  if (!active && !observationsDirty && !(await terminalHoldPending($))) return null
  /** 故障帧：本会话此刻没有活动就静默（不是「不报」，是**没理由报**）。 */
  const fault = (title: string, detail: string | null, hint: string | null): Snap | null => (active ? bad(title, detail, hint) : null)

  // 🔴 `stateBroken` / `ledgerBroken` 的**诊断卡不在这里返回**（2026-10-15 修，tar-investigator 的 ③）：
  //    归属状态读不懂时**照样要把这一帧读完**，否则 API 那边的**可靠终态 / 权威缺席**永远对不上账
  //    —— 一条已经结束的构建会一直以"无法确认"挂在 band 上，直到 `mine` 被修好为止。
  //    它们改到**帧解析 + 账本对账之后**再判断（见下面 `stateBroken != null` 那一段），
  //    并且资格用它**更新之后**的账本判（不是进来时那一份）。
  //    响应级故障（连不上 / 404 / 401 / 坏 JSON / 契约版本 / 表外 lifecycle）仍由 `fault()` 在
  //    各自的位置返回 —— 那些是**关于 daemon** 的话，与能不能归属无关，`active` 里已经含账本。
  // 定位文件**每次 tick 都重读**：daemon 重启可能换端口（7998..8017 顺延），token 也可能换。
  // 两个文件都是几十字节，每秒重读的成本可以忽略，换来的是「失败后自动重读」这条要求
  // 天然成立，不需要额外的缓存失效逻辑。
  const uiJson = await readJson($, `${home}/ui.json`)
  const port = uiJson == null ? null : numOrNull(uiJson.port)
  if (port == null) {
    // ⚠ 允许静默的第 1 条：UI 从没起来过 ⇒ 连端口都不知道，说任何话都是编的。
    return null
  }

  let token = ''
  try {
    // 与 daemon 自己读 token 的方式一致（`ui/mod.rs::ensure_token` 也是先 trim）。
    token = (await $.fs.read(`${home}/ui.token`)).trim()
  } catch {
    token = ''
  }
  if (token === '') {
    return fault('读不到 forge UI 的 token', `${home}/ui.token 不存在或读不出来`, '起一次 forge daemon（forge ui）会生成它')
  }

  const url = `http://127.0.0.1:${port}${PROGRESS_PATH}`
  let status: number
  let text: string
  try {
    const res = await fetchText($, url, { Cookie: `forge_ui_token=${token}` })
    status = res.status
    text = res.text
  } catch (err) {
    // 连不上 ≠ client 过旧。**不能混称**（设计文档 §4）：这里是 daemon 不可用。
    // 只在本会话**此刻确有构建**（`active`）时才说 —— 「曾经发起过」是历史，不等于现在有活。
    return fault('连不上 forge daemon', oneLine(err), '起一次 forge ui（或 forge daemon start）后会自动重试')
  }

  if (status === 404) {
    return fault('本机 forge 不认识 /api/progress', `HTTP 404 · ${oneLine(text) ?? ''}`.trim(), '运行 forge update 升级客户端')
  }
  if (status === 401 || status === 403) {
    return fault(`forge UI 鉴权失败（HTTP ${status}）`, 'Cookie forge_ui_token 没通过', '检查 ~/.forge/ui.token 与 daemon 是不是同一份')
  }
  if (status < 200 || status >= 300) {
    return fault(`forge UI 返回 HTTP ${status}`, oneLine(text), 'daemon 起来了但这次请求没成，可重试')
  }

  let parsed: unknown
  try {
    parsed = JSON.parse(text)
  } catch {
    return fault('forge UI 的响应读不懂', `返回的不是 JSON：${oneLine(text) ?? '(空)'}`, '多半是 mod 与 client 版本不匹配，跑 forge update')
  }
  if (parsed == null || typeof parsed !== 'object') {
    return fault('forge UI 的响应形状不对', '顶层不是对象', '跑 forge update')
  }
  const body = parsed as Record<string, unknown>
  // 契约版本先对：对不上就**不猜字段**（猜错的表现是画出一屏看着合理的错数字）。
  if (body.apiVersion !== API_VERSION) {
    return fault(
      `forge UI 的契约版本是 ${String(body.apiVersion ?? '(缺失)')}，本 mod 只认 ${API_VERSION}`,
      null,
      '运行 forge update 升级客户端 / mod',
    )
  }
  if (!Array.isArray(body.jobs)) {
    return fault('forge UI 的响应缺少 jobs', null, '跑 forge update')
  }

  const asOfMs = numOrNull(body.asOfMs)
  const live: ProgressJob[] = []
  const ended: ProgressJob[] = []
  const broken: ProgressJob[] = []
  /** 这一帧里**全部**记录（含 `stopped`）——撤销观察关系时要看"权威缺席"，不能只看这几桶。 */
  const all: ProgressJob[] = []
  for (const raw of body.jobs) {
    const job = jobOf(raw, 0)
    if (job == null) {
      // 读不懂的条目**不静默丢**：丢一条就等于把「读不懂」伪装成「没有构建」。
      return fault('forge UI 的响应读不懂', '有一条 jobs 缺少 runId/lifecycle/availability，形状与契约不符', '跑 forge update')
    }
    // 契约漂移闸：认不出的 lifecycle 整帧报出来，**不能静默丢**——
    // 静默丢的表现与「没有构建」完全同形（见 `LIFECYCLE_KNOWN` 的注释）。
    if (!LIFECYCLE_KNOWN.has(job.lifecycle)) {
      return fault(
        'forge UI 报了本 mod 不认识的 lifecycle',
        `lifecycle=「${job.lifecycle}」`,
        '多半是客户端与 mod 版本不一致，跑 forge update 对一下',
      )
    }
    all.push(job)
    if (job.lifecycle === 'observing') live.push(job)
    else if (job.lifecycle === 'completed' || job.lifecycle === 'failed') ended.push(job)
    // 读快照失败的记录：**只有 `missing` 那种残留不画**（既没在跑也不会结束，用户报的就是它）。
    // 其余一律要发声——`unreadable`（损坏）/`unsupported`（版本不认识，可操作），
    // 以及**将来服务端新增的值**（判据是「不是 missing」，见 `SILENT_AVAILABILITY` 的注释）。
    else if (job.lifecycle === 'unknown' && job.availability !== SILENT_AVAILABILITY) broken.push(job)
    // 剩下的：`stopped`（本机已不再观察 ⇒ 不是「当前构建」）。口径与代价见文件头。
  }

  // ── 会话作用域：只认本会话发起的那条 ──────────────────────────────────────
  //
  // ① 窗口还开着 ⇒ 按工程闸门 + 时间闸门把新出现的记录钉进 `mine.ids`（**归属**，历史，只增不减）；
  // ② **每一拍**都重算「未决观察账本」（`OBSERVATIONS.pending`）——窗口关掉之后，判「本会话还有
  //    没有没拿到结束证据的构建」靠的就是它，故障卡的活动闸（`sessionHasActiveBuild`）也靠它。
  // 任何一步抛异常 ⇒ 画一张**本会话维度**的故障卡，**不冒充整机最新那条**（旧实现在这里退回
  // 「整机最新」，把别人的构建画成本会话的），也绝不静默空。
  const beforeIds = new Set(mine.ids)
  const beforeObserving = new Set(pending)
  let scopeProbeBroken: string | null = null
  // 有时间闸门的窗口（`openedAtMs != null`）才配用来**钉**记录；开窗时读不到时钟的那些只能
  // 证明"此刻有活动"，证明不了"哪条是我的"（见下）。
  const gated = windows.filter((window) => window.openedAtMs != null)
  if (gated.length < windows.length) {
    // 开窗那一刻读不到本机时钟 ⇒ **时间闸门不可用**。这时**不钉**：没有时间闸门就会把同工程里
    // **早于这条命令**的他人构建钉进来并一直显示——正是这次要修的那个 bug 换个入口。
    // 但"此刻有活动"仍然成立 ⇒ 明说，不静默。
    scopeProbeBroken = '开窗时读不到本机时钟，这条构建的开始时刻没被记下来'
  }
  try {
    // 🔴 `mine` 读不懂时**不钉新记录**（`stateBroken != null`）：归属要靠写 `mine.ids` 落地，
    //    而那一格此刻是坏的 —— 硬钉只会把新认领写进一个派生出来的空集合里、当场丢掉。
    //    诚实的口径是「本轮**不新增认领**」，但**照样**用这一帧对已有账本做对账（下面那段）。
    if (stateBroken == null && gated.length > 0) {
      const openedAts = gated.map((window) => window.openedAtMs as number)
      const gate = await projectGate($)
      // ⚠ **三档都要钉**，不能只钉 `live`：一条几秒就失败的构建，本 mod 第一次轮询时它
      //    可能已经在 `ended` 里了（服务端对终结记录还留 30 秒）。只钉 observing 的话，
      //    那条构建永远进不了 `mine` ⇒ 终态卡不出现 ⇒ 「一结束就倒数 10 秒收起」这条
      //    用户口径在最需要它的场景（构建很快失败）下失效。
      for (const job of [...live, ...ended, ...broken]) {
        if (gate != null && job.project !== gate) continue
        // 🔴 **只钉窗口打开之后才开始的记录**（`startedAtMs == null` 的 pending 记录无条件钉）。
        //
        // 为什么必须有这条边界：`mine` 一写进去就**永久认它**，而窗口期内响应里可能躺着
        // **同工程、别人的**活跃构建（另一个终端手跑、AS 插件、后台任务）⇒ 没有边界就会把
        // 它钉住并一直显示——正是这次要修的那个 bug 换了个入口。
        // （独立探针 2026-10-09 复现：窗口打开时，早于开窗时刻的 `other_session_job` 被钉进
        //   `mine` 并正常显示。）
        //
        // 时钟口径见 `LAUNCH_CLOCK_SKEW_MS`：两者同一个墙钟，正常只差亚秒级的取整/校时。
        if (!withinAnyWindow(job.startedAtMs, openedAts)) continue
        for (const key of jobKeys(job)) mine.ids.add(key)
      }
    }
    // 「未决观察账本」的新值 = 旧账本里**还没有拿到可靠结束证据**的那些 + 这一帧里本会话的 `live`。
    //
    // 🔴 **只有可靠结束才撤销**（2026-10-15 定稿）：明确终态（`completed`/`failed`/`stopped`）
    //    或**权威缺席**（这条记录不再出现在这一帧里）。`unknown`（快照读不出 / `unreadable` /
    //    `unsupported` / 服务端将来新增的值）**不能确认结束** ⇒ 保留。
    //    少了这条区分，「观测失败」会被下一拍的 inactive 吞掉——一条**正在报错**的构建，
    //    它的故障卡会在下一拍消失，那正是「不许静默」要防的。
    // ⚠ 本段**只在契约有效且完整的一帧上跑**：上面所有 early return（连不上 / 404 / 401 /
    //    坏 JSON / apiVersion 不符 / 缺 jobs / 读不懂的条目 / 表外 lifecycle）都在到达这里之前
    //    返回了 ⇒ 那些帧**一个字都不动**账本（沿用上一次成功判定）。**取数失败不是结束证据。**
    const observingNow = new Set<string>()
    for (const key of pending) {
      const job = all.find((one) => jobKeys(one).includes(key))
      if (job == null) continue // 权威缺席 ⇒ 撤销（服务端不再报它了）
      if (TERMINAL_LIFECYCLES.has(job.lifecycle)) continue // 明确结束 ⇒ 撤销
      observingNow.add(key) // observing，或读不出快照的 unknown ⇒ 保留
    }
    // 🔴 第二半（「本会话这一帧里还在 `live` 的那些」）**只在归属可读时才做**：它靠 `mine.ids`
    //    认亲，而 `mine` 读坏时那一格是派生出来的空集 ⇒ 在此处"因为读到空集所以没有本会话的
    //    live"会把**新的认领**当成不存在。宁可不加，也不拿坏状态当"没有"用。
    if (stateBroken == null) {
      for (const job of live) {
        if (isMine(mine.ids, job)) for (const key of jobKeys(job)) observingNow.add(key)
      }
    }
    const idsChanged = !sameIds(mine.ids, beforeIds)
    const pendingChanged = !sameIds(observingNow, beforeObserving)
    // `mine.observing` 保留为**同一份结果的镜像**（只为兼容老读者，不再是活动权威）。
    mine.observing = observingNow
    pending = observingNow
    // 先写**权威的那一份**（账本），再写镜像字段：万一下面 `writeMine` 抛了，活动证据已经落地。
    //
    // 🔴 账本写入走**唯一入口** `commitLedger`：它先更新镜像+标 dirty，再尝试持久化。
    //    所以写失败时语义结果（本轮观察 / 本轮撤销）已经成立，下一拍读到旧持久值也不会被回滚
    //    （见 `OBSERVATIONS` 与文件头的活动模型）。
    //    `pendingChanged || observationsDirty`：上一次没写进去时，哪怕这一拍观察结果没变，
    //    也要**重试**持久化（保留 dirty 直到真的写成功）。
    if (pendingChanged || observationsDirty) {
      try {
        await commitLedger($, observingNow)
      } catch (err) {
        throw err // 交给外层 catch：写失败本身不是活动证据，但"没写进去"要说出来
      }
    }
    // `mine` 读坏时**不写它**（写了也是抛）：认领靠账本落地，`mine` 只是归属遗产。
    if (stateBroken == null && (idsChanged || pendingChanged)) await writeMine($, mine.ids, observingNow)
  } catch (err) {
    scopeProbeBroken = oneLine(err)
  }
  if (scopeProbeBroken != null) {
    // 🔴 **这张卡同样过活动闸**（reviewer 实证的 major，2026-10-15 修）：把 `mine` 写失败这类
    // 异常抛错在**没有窗口、没有 observing** 的会话里，旧实现在这里**无条件**画出这张卡。
    // 现在与 `stateBroken` 那张卡**判据一致**：有独立活动证据时可诊断（真实 `forge run` 的开窗
    // 时钟失败 ⇒ 窗口开着 ⇒ 报本会话诊断），非发起态的异常抛错则**返回 null（静默）**。
    // 两张卡不许一个过闸一个不过。
    return active
      ? bad(
          '本会话的 forge 作用域探测失败',
          scopeProbeBroken,
          'band 认不出这条构建，但它本身在 CLI 与 web 页上照常显示；重开一次会话即可恢复',
        )
      : null
  }

  // 🔴 本会话自己状态坏掉的诊断卡 —— **在这里**判（帧已经读完、账本已经对过账），理由见上面
  //    「诊断卡不在这里返回」那段：坏 `mine` 时若在网络之前 return，API 给的**可靠终态 /
  //    权威缺席**就永远对不上账，一条已经结束的构建会一直以"无法确认"挂在 band 上。
  //
  //    资格用**更新之后**的 `pending`（不是进来时那一份）——本轮账本若刚被清空，这一拍就该静默。
  //    两根弦分开说，**都不许**声称"仍在跑"：
  //     · 账本里确有一条未决的认领（独立证据，与 `mine` 是否读得懂无关）⇒ 说"状态无法确认"；
  //     · 只有窗口那一条证据 ⇒ 说"作用域状态读不懂"。
  //    两者都没有 ⇒ 静默（干净会话读坏不该弹卡；**读坏本身不产生归属/资格**）。
  const activeNow = sessionHasActiveBuild(windows, pending)
  if (stateBroken != null || ledgerBroken != null) {
    if (!activeNow) return null
    if (pending.size > 0) {
      return bad(
        '本会话已认领构建的当前状态无法确认',
        stateBroken != null
          ? `会话状态读不懂（${stateBroken}）。这条构建由本会话认领过、且没有收到过任何结束证据，但它此刻是否还在跑**确认不了** —— 它本身在 CLI 与 web 页上照常显示`
          : `未决观察账本读写失败（${ledgerBroken}）。本会话认领过的构建此刻是否还在跑**确认不了**`,
        '重开一次 Claude Code 会话会重置本地状态；反复出现就跑 forge update 对一下版本',
      )
    }
    if (stateBroken != null) {
      return bad(
        '本会话的 forge 作用域状态读不懂',
        stateBroken,
        '重开一次 Claude Code 会话会重置它；反复出现就跑 forge update 对一下版本',
      )
    }
    return null
  }

  const ours = (jobs: ProgressJob[]): ProgressJob[] => jobs.filter((job) => isMine(mine.ids, job))

  const liveOurs = ours(live)
  const endedOurs = ours(ended)
  const brokenOurs = ours(broken)

  // 三档各自先排好序：`broken` 也要排——它可能在 ①②里**被藏起来**，藏起来时仍要按档给出成因。
  liveOurs.sort((a, b) => (b.startedAtMs ?? 0) - (a.startedAtMs ?? 0))
  brokenOurs.sort((a, b) => (b.startedAtMs ?? 0) - (a.startedAtMs ?? 0))
  endedOurs.sort((a, b) => (terminalEndMs(b) ?? 0) - (terminalEndMs(a) ?? 0))
  const inWindow = endedOurs.filter((job) => terminalRemainsMs(job, asOfMs) != null)

  // 深链：与 CLI 的 `cli/ui.rs::build_link` 同拼法（token 不 percent-encode，跟它保持一致）。
  const hrefOf = (job: ProgressJob): string | null =>
    job.jobId == null ? null : `http://127.0.0.1:${port}/?t=${token}&job=${job.jobId}`

  // ① 有正在观察的 ⇒ 画它。`另有 N 条` 只数其它 observing（不画的状态不算数，否则屏幕上
  //    一条看不见却写着「另有 23 条」）。
  const newestLive = liveOurs[0]
  if (newestLive != null) {
    newestLive.others = liveOurs.length - 1
    // ⚠ 被挡住时**故障也要留痕**（见 `hiddenFaultNodes`）：一个跑几小时的构建期间，
    //    一条「跑 forge update」的**可操作**故障若是彻底不出现，那就是另一种静默。
    return { kind: 'job', asOfMs, job: newestLive, hiddenFaults: causesOf(brokenOurs), href: hrefOf(newestLive), plainLayout }
  }

  // ② 没有正在观察的 ⇒ 看有没有「刚结束、还在收起窗口内」的。按**终态时刻**取最新的一条
  //    （不是 startedAtMs：刚结束的那条才是用户要看的），窗口判据见 `terminalRemainsMs`。
  //    排在这里（而不是降级卡之前）是因为终态卡**有时限**、降级卡**没有**：
  //    先画时限紧的那张，10 秒后自然轮到下面那张，两张都不会被挡掉。
  const newestEnded = inWindow[0]
  if (newestEnded != null) {
    // ⚠ `others` 也要设：终态分支漏了它的话，同一窗口里还有别的构建刚结束时
    //    band 会一个字不提，等于新功能自己没贯彻到底（复核发现的内部不一致）。
    newestEnded.others = inWindow.length - 1
    return { kind: 'job', asOfMs, job: newestEnded, hiddenFaults: causesOf(brokenOurs), href: hrefOf(newestEnded), plainLayout }
  }

  // ③ 真故障（快照损坏 / 版本不认识 / 将来新增的值）：**就算没有构建可画，也要给一行**。
  //    这类记录是响应 200 里单独一条降级，不在「响应级故障」的豁免里（见文件头）。
  const worst = brokenOurs[0]
  if (worst != null) {
    worst.others = brokenOurs.length - 1
    // 画在卡上的那一条，成因由卡片正文自己说（`degradeNodes`）；这里只报**其余的**。
    return { kind: 'job', asOfMs, job: worst, hiddenFaults: causesOf(brokenOurs.slice(1)), href: hrefOf(worst), plainLayout }
  }

  // ④ 都没有 ⇒ band 空着（用户要的「不构建的时候不该出现」）。
  return null
}

/** 兜底版式开关。**读不到就当没设**（默认画框）。 */
async function readNoBorderFlag($: EngineInterface): Promise<boolean> {
  try {
    const value = await $.env.get('FORGE_BAND_NO_BORDER')
    return value != null && value !== '' && value !== '0'
  } catch {
    return false
  }
}

/** 真故障记录的 `availability` 列表（成因），给 `hiddenFaultNodes` 组文案用。 */
function causesOf(jobs: ProgressJob[]): string[] {
  return jobs.map((job) => job.availability)
}

/** 终态卡上倒计时的起算时刻（毫秒）。拿不到就 null —— **不拿本机时钟兜底**。 */
function terminalEndMs(job: ProgressJob): number | null {
  return job.terminal?.finishedAtMs ?? job.lastEventAtMs
}

/**
 * 终态卡还剩多少毫秒就该收起；不在窗口内（或算不出）返回 null ⇒ 不画。
 *
 * ⚠ 两处都必须用**服务端口径**：被减数是服务端同一次响应的 `asOfMs`、减数是服务端给的
 * 终态时刻。mod 自己的时钟一秒都不碰（本机时区/时钟漂移会让倒计时对不上服务端的判定）。
 * 算不出（`asOfMs` 缺失 / 没有终态时刻）时**选择不画**——「宁可空着」是这次的既定方向，
 * 而反过来猜一个起算点，得到的就是「早就结束的记录复活 10 秒」。
 */
function terminalRemainsMs(job: ProgressJob, asOfMs: number | null): number | null {
  if (job.lifecycle !== 'completed' && job.lifecycle !== 'failed') return null
  if (asOfMs == null) return null
  const end = terminalEndMs(job)
  if (end == null) return null
  const remain = TERMINAL_HOLD_MS - (asOfMs - end)
  return remain > 0 ? remain : null
}

// ─────────────────────────── ticker ───────────────────────────

let ticker: Timer | null = null
/** 上一帧的指纹——没变就不写 state，免得空闲时每秒白重画一次 band。 */
let lastFingerprint = ''
/** **不重叠 gate**：上一次轮询还没回来就跳过这一拍，免得慢响应把 tick 堆起来。 */
let inFlight = false

async function tick($: EngineInterface): Promise<void> {
  if (inFlight) return
  inFlight = true
  try {
    const snap = await poll($)
    const fingerprint = JSON.stringify(snap)
    if (fingerprint === lastFingerprint) return
    lastFingerprint = fingerprint
    await $.state.set(SNAP, snap)
  } catch {
    // poll 里每一类失败都已经变成了明确的 problem 帧，走到这里说明出了意料之外的事。
    // 这一拍什么都不写、下一秒重试——**不把错误文本写进 state**，那会一直挂在 band 上。
  } finally {
    inFlight = false
  }
}

// ─────────────────────────── 格式化 ───────────────────────────

/** `null` 一律显示「—」——**不用 0 冒充**「没发生」。 */
function fmtDuration(ms: number | null | undefined): string {
  if (ms == null || !Number.isFinite(ms) || ms < 0) return '—'
  const s = Math.max(0, Math.round(ms / 1000))
  if (s < 60) return `${s} 秒`
  const m = Math.floor(s / 60)
  const r = s % 60
  if (m < 60) return r ? `${m} 分 ${r} 秒` : `${m} 分`
  const h = Math.floor(m / 60)
  return `${h} 小时 ${m - h * 60} 分`
}

/** 二进制单位（与 web UI 的 `fmtBytes` 同口径）。 */
function fmtBytes(n: number | null | undefined): string {
  if (n == null || !Number.isFinite(n)) return '—'
  const units = ['B', 'KB', 'MB', 'GB', 'TB']
  let v = Math.max(0, n)
  let u = 0
  while (v >= 1024 && u < units.length - 1) {
    v /= 1024
    u++
  }
  if (u < units.length - 1 && Math.round(v) >= 1024) {
    v /= 1024
    u++
  }
  return `${v.toFixed(v >= 100 || u === 0 ? 0 : 1)}${units[u]}`
}

/** 端到端有效速度（口径与 web UI 一致：**不冒充纯网络带宽**）。 */
function fmtSpeed(bytesPerSecond: number | null | undefined): string {
  if (bytesPerSecond == null || !Number.isFinite(bytesPerSecond) || bytesPerSecond <= 0) return '—'
  // band 选择自适应单位：低速不折算成看似没有传输的 0.00 MiB/s。
  if (bytesPerSecond >= 1024 * 1024) return `${(bytesPerSecond / (1024 * 1024)).toFixed(2)} MiB/s`
  if (bytesPerSecond >= 1024) return `${(bytesPerSecond / 1024).toFixed(1)} KiB/s`
  return `${Math.round(bytesPerSecond)} B/s`
}

/**
 * `已传 / 总` 与 `%` 两段。`total` 为 null（差量传输）时**不产出百分比**——
 * 见 `artifactSuffix`；这里只做「总量已知」这一种。
 */
function bytesParts(received: number, total: number | null): string[] {
  if (total == null) return [fmtBytes(received)]
  const head = `${fmtBytes(received)} / ${fmtBytes(total)}`
  if (total <= 0) return [head]
  return [head, `${Math.min(100, Math.floor((received * 100) / total))}%`]
}

// ─────────────────────────── 画 ───────────────────────────

/**
 * 元素构造器在 helpers 里的宽松类型。真正的类型是 `ElementConstructor<P>`：**只吃一个参数**，
 * children 在 props 里（`h` 把 JSX 的 children 并进 props 再调它）。
 */
type El = (props: Record<string, unknown>) => RenderNode

function asEl(value: unknown): El {
  return value as El
}

/** 该段的耗时（服务端算好的）。拿不到 = null，界面上会显示「—」。 */
function durationOf(job: ProgressJob, key: string): number | null {
  for (const step of job.steps) if (step.key === key) return step.durationMs
  return null
}

/** 阶段的顺序号；表外 stage 或 null 返回 -1。 */
function stageIndex(job: ProgressJob): number {
  const at = job.stage == null ? -1 : (STAGE_ORDER as readonly string[]).indexOf(job.stage)
  return at
}

function stepGlyph(state: string): string {
  if (state === 'done') return '✓'
  if (state === 'failed') return '✗'
  if (state === 'canceled') return '⊘'
  if (state === 'current' || state === 'stale') return '●'
  return '○'
}

function stepColor(state: string): string {
  if (state === 'failed') return 'error'
  if (state === 'canceled') return 'warning'
  if (state === 'current' || state === 'stale') return 'suggestion'
  if (state === 'done') return 'success'
  return 'inactive'
}

/**
 * 同步段接在阶段条上的那一段文字。**三态的判据照 `SyncPanel`**（只有 transferring 的
 * 百分比可信），另加一条实测出来的第四态：
 *
 * 🔴 **没有采样 ≠ 在准备同步**。服务端对已关闭的同步段会把采样置 null
 * （`progress.rs::close_sync`；对应 `ui-app/lib/sync-progress.ts` 的「关闭后迟到帧不得重开」），
 * 而 `stage` 仍是 `sync` 的窗口是真实存在的：实测同步段 `sync_completed`（localSeq 234）到
 * 下一条 `status`（localSeq 235）之间隔 77ms，status 还停在 syncing 时 stage 就还是 sync。
 * 那时若退回 `preparing`，界面上会一边说「正在扫描/打包」一边其实早就传完了——正是这套
 * 设计反复要消灭的「假报状态」。web UI 在这种情况下是**整张卡不画**；band 里没有
 * 「不画一行」这个选项，所以这里如实说「没有采样」。
 */
function syncSuffix(job: ProgressJob): string | null {
  const sync = job.sync
  if (sync == null) return '这次响应里没有同步采样（同步段还没开始落盘，或已经结束）'
  if (sync.phase === 'preparing') return '正在准备同步 · 扫描/打包'
  if (sync.phase === 'applying') return '等待 runner 落盘 · 传输已完成'
  if (!KNOWN_SYNC_PHASES.has(sync.phase)) {
    // `phase` 在契约里是 `z.string()`（不是闭集合）⇒ **必须把原值标出来**，
    // 否则将来多一个阶段时，它会静默显示成传输中。
    return `同步阶段「${sync.phase}」（本 mod 不认识，按传输中的样子画）`
  }
  const parts = bytesParts(sync.bytesSent, sync.bytesTotal)
  // ⚠ 速度必须 > 0 才写：`0` 会格式化成一个孤零零的「—」，那一行看着像「这里没有数据」，
  // 但它其实是「确实没有在传」——两件事，别混。
  if (sync.throughputBytesPerSecond != null && sync.throughputBytesPerSecond > 0) {
    parts.push(fmtSpeed(sync.throughputBytesPerSecond))
  }
  if (sync.etaMs != null) parts.push(`ETA ${fmtDuration(sync.etaMs)}`)
  return parts.join(' · ')
}

/**
 * 同步进行中（`job.stage === 'sync'`）第 ④ 区显示的**唯一**一行摘要。
 *
 * 数字只在这里出现一次：阶段条在同步期间只保留阶段状态（见 `segmentSuffix`），
 * 否则同一组 `已同步 / 剩余 / % / 速度 / ETA` 会在一屏里画两遍。
 * 落到构建/排队/产物段之后，这一区恢复成构建日志（见 `logRowNodes`），
 * 最终速度仍由阶段条上的 `syncDoneSuffix` 负责。
 *
 * 回退口径与 `syncSuffix` 一致（无采样 / 已结束 / 表外 phase 都不造数字），
 * **只有 `applying` 一档不同**：那句「传输已完成」换成最终量，否则用户只看到一句
 * 「已经传完了」却不知道到底传了多少：
 * - `transferring` ⇒ `已同步 X / Y · 剩余 Z · % · 速度 · ETA`（速度/ETA 有才写）；
 * - `bytesTotal` 未知或非正 ⇒ 只报已传 + 「总量未知」，**不伪造百分比与剩余**；
 * - `applying` ⇒ 保留「等待 runner 落盘」，并给出最终 `已同步 X / Y · 剩余 0B`；
 * - `preparing` ⇒ 扫描/打包；`sync == null` ⇒ 如实说没有采样。
 */
function syncSummary(job: ProgressJob): string {
  const sync = job.sync
  if (sync == null) return '这次响应里没有同步采样（同步段还没开始落盘，或已经结束）'
  if (sync.phase === 'preparing') return '正在准备同步 · 扫描/打包'
  if (sync.phase === 'applying') return ['等待 runner 落盘', ...syncApplyingParts(sync)].join(' · ')
  if (!KNOWN_SYNC_PHASES.has(sync.phase)) {
    return `同步阶段「${sync.phase}」（本 mod 不认识，按传输中的样子画）`
  }
  const parts = syncAmountParts(sync)
  if (sync.throughputBytesPerSecond != null && sync.throughputBytesPerSecond > 0) {
    parts.push(fmtSpeed(sync.throughputBytesPerSecond))
  }
  if (sync.etaMs != null) parts.push(`ETA ${fmtDuration(sync.etaMs)}`)
  return parts.join(' · ')
}

/**
 * 传输中的同步量：`已同步 X / Y · 剩余 Z · %`。
 *
 * `bytesTotal` 非正（契约允许 0：空同步、老 daemon）时**只给已传与「总量未知」**——
 * 0 做分母会画出看起来很像真的百分比，剩下的量也无从谈起。
 * 剩余量按 `total - sent` 算并夹在 0 以上。
 *
 * ⚠ 与产物段的 `bytesParts` 刻意不合并：那边 `bytesTotal == 0` 是一个**真实的样本值**
 * （空产物，画 `X / 0B` 不算撒谎）；同步段的 0 则只表示「没有可用的总量」，两种含义不同。
 */
function syncAmountParts(sync: ProgressSync): string[] {
  if (!(sync.bytesTotal > 0)) return [`已同步 ${fmtBytes(sync.bytesSent)}`, '总量未知']
  return [
    `已同步 ${fmtBytes(sync.bytesSent)} / ${fmtBytes(sync.bytesTotal)}`,
    `剩余 ${fmtBytes(Math.max(0, sync.bytesTotal - sync.bytesSent))}`,
    `${Math.min(100, Math.floor((sync.bytesSent * 100) / sync.bytesTotal))}%`,
  ]
}

/**
 * `applying` 的同步量：传输阶段已经结束，**剩余固定 `0B`**。
 *
 * 不按 `total - sent` 算，也不画百分比：真机上两者本应相等，但若服务端给的字节数滞后
 * （`sent < total`），算出来的「剩余 X」会和「等待 runner 落盘」自相矛盾、百分比也会与
 * 「传输已完成」打架。这一档的信源是 phase 本身。
 */
function syncApplyingParts(sync: ProgressSync): string[] {
  if (!(sync.bytesTotal > 0)) return [`已同步 ${fmtBytes(sync.bytesSent)}`, '总量未知']
  return [`已同步 ${fmtBytes(sync.bytesSent)} / ${fmtBytes(sync.bytesTotal)}`, '剩余 0B']
}

/**
 * 同步段**结束之后**留在它那一格上的最终速度。
 *
 * 要解决的问题：小同步（<1MiB）根本不会发 `sync_progress` 采样（`sync/progress.rs` 的
 * `MIN_PROGRESS_BYTES`），实测真机样本 2560B/2.085s ⇒ 0 条采样 ⇒ 用户全程看不到速度，
 * 而 `sync_completed` **恒带** throughput。这一格就是为它留的。
 *
 * 最终统计来自专用字段 syncFinal，与实时采样 sync 互斥：同步段期间它为 null。
 * 只有同步段 state=done 且当前 stage 已越过它时才显示，不拿瞬时速度冒充最终速度。
 */
function syncDoneSuffix(job: ProgressJob): string | null {
  const sync = job.syncFinal
  if (sync == null) return null
  if (sync.throughputBytesPerSecond == null || sync.throughputBytesPerSecond <= 0) return null
  return [...bytesParts(sync.bytesSent, sync.bytesTotal), fmtSpeed(sync.throughputBytesPerSecond)].join(' · ')
}

/**
 * 产物段接在阶段条上的那一段文字。判据按 `job.pull`：
 *
 * - `pull == null` ⇒ **保留「无百分比」**（服务端这次没给采样，不编数字）。
 * - `mode` 不是 `full`（差量，或将来新增的表外值）⇒ 只报已传字节 + 模式，**不画百分比**——
 *   差量传的字节与产物总大小无关，画出来的百分比是假的。`bytesTotal == null` 是同一件事的
 *   第二个佐证（契约保证差量时它为空），**两个判据取并集**：任一说不画就不画。
 * - 其余 ⇒ `已传 / 总 · % · 速度 · ETA`。
 */
function artifactSuffix(job: ProgressJob): string {
  const pull = job.pull
  if (pull == null) return '无百分比'
  if (pull.mode !== 'full' || pull.bytesTotal == null) {
    // 表外 mode 原样报出来（与 `syncSuffix` 的表外 phase 同一口径：不认识就明说，不硬塞）。
    const label = pull.mode === 'delta' ? '差量' : `模式「${pull.mode}」`
    return `${fmtBytes(pull.bytesReceived)} · ${label}（与产物总大小无可比关系，不画百分比）`
  }
  const parts = bytesParts(pull.bytesReceived, pull.bytesTotal)
  if (pull.throughputBytesPerSecond != null && pull.throughputBytesPerSecond > 0) {
    parts.push(fmtSpeed(pull.throughputBytesPerSecond))
  }
  if (pull.etaMs != null) parts.push(`ETA ${fmtDuration(pull.etaMs)}`)
  return parts.join(' · ')
}

/** 排队段接在阶段条上的那一段文字。位次拿不到就说「未知」，**不写「前面还有 0 个」**。 */
function queueSuffix(job: ProgressJob): string | null {
  const queue = job.queue
  if (queue == null) return '队列位次未知'
  const scope = QUEUE_SCOPE_LABEL[queue.scope] ?? queue.scope
  const parts: string[] = [queue.position != null ? `第 ${queue.position} 位（${scope}）` : scope]
  if (queue.etaSeconds != null) parts.push(`ETA ${fmtDuration(queue.etaSeconds * 1000)}`)
  return parts.join(' · ')
}

/**
 * 某一格阶段接在它后面的数字（没有就是 null）。
 *
 * 只有**当前段**挂自己那一段的数字；同步段额外多一格：**它已经结束时**把最终速度留在原地
 * （见 `syncDoneSuffix`）——用户要的「同步显示速度」在小同步上就靠这一格。
 */
function segmentSuffix(job: ProgressJob, key: string, state: string): string | null {
  const live = state === 'current' || state === 'stale'
  const at = (STAGE_ORDER as readonly string[]).indexOf(key)
  const current = stageIndex(job)

  if (key === 'sync') {
    if (!live) return state === 'done' && current > at ? syncDoneSuffix(job) : null
    // 同步进行中：阶段条**只保留阶段状态**，所有数字交给底部那一条同步摘要
    // （`syncSummary`）。两处都画等于同一组数字在一屏里出现两遍。
    if (job.stage === 'sync') return null
    // 数据自相矛盾（同步段 live 但 stage 不在 sync）：宁可在阶段条上照实说，也不把数字藏掉。
    return syncSuffix(job)
  }
  if (!live) return null
  if (key === 'build') {
    // 🔴 构建段**没有可信的百分比**（真实数据里服务端根本不给），所以这一格只说
    // 「无百分比」。画一条会动的滚动条只会让人以为它代表进度。
    return '无百分比'
  }
  if (key === 'artifact') return artifactSuffix(job)
  if (key === 'queue') return queueSuffix(job)
  if (key === 'submit') return job.pending ? '正在提交' : '已提交，等待调度'
  return null
}

/**
 * 阶段条。**一格的样式完全由服务端的 `state` 决定**——mod 不推导 reached。
 * 服务端没给的段按 `pending` 画（那是「服务端认为它还没开始」，不是 mod 猜的）。
 */
function stageBarNodes(T: El, job: ProgressJob): RenderNode[] {
  const byKey = new Map<string, ProgressStep>()
  for (const step of job.steps) byKey.set(step.key, step)
  const nodes: RenderNode[] = []
  STAGE_ORDER.forEach((key, index) => {
    if (index > 0) nodes.push(T({ dimColor: true, children: ' ── ' }))
    const state = byKey.get(key)?.state ?? 'pending'
    const live = state === 'current' || state === 'stale'
    nodes.push(
      T({
        color: stepColor(state),
        bold: live,
        dimColor: !live && state === 'pending',
        children: `${stepGlyph(state)} ${STAGE_LABEL[key] ?? key}`,
      }),
    )
    const suffix = segmentSuffix(job, key, state)
    if (suffix != null) nodes.push(T({ dimColor: true, children: ` ${suffix}` }))
  })
  return nodes
}

/**
 * `availability` 不是 ok / legacy：记录在，但快照没有、坏了、或版本不认识。
 * **明说，不当成没有构建**。`reason` 是服务端给的原始成因（io 错误文本），照实附上——不吞诊断。
 */
function degradeNodes(T: El, job: ProgressJob): RenderNode[] {
  const copy: Record<string, [string, string]> = {
    missing: ['进度快照缺失', '这条记录在，但进度快照文件不在（记录被清过，或进程没来得及写）'],
    // ⚠ `unsupported` 是**快照的版本**本客户端不认识（`progress.rs`：value["version"] 对不上），
    // 不是「发起的进程过旧」。别把方向写反。
    unreadable: ['进度快照损坏', '快照文件在，但读不出来'],
    unsupported: ['进度快照的版本本客户端不认识', '这条记录由另一个版本的 forge 写的 —— 跑 forge update 升级客户端'],
  }
  const hit = copy[job.availability]
  const title = hit?.[0] ?? `进度不可用（availability=${job.availability}）`
  const detail = hit?.[1] ?? '服务端报了一个本 mod 不认识的 availability 值'
  return [
    T({ color: 'warning', bold: true, children: title }),
    T({ dimColor: true, children: detail }),
    ...(job.reason != null ? [T({ dimColor: true, children: `原始成因：${job.reason}` })] : []),
    T({ dimColor: true, children: `状态 ${job.status ?? '未知'}` }),
  ]
}

/**
 * 终态卡的判定文字。**先看 `lifecycle`，再看 `status`** —— 远端失败会被包在
 * `lifecycle=completed` 里（`progress.rs::view` 的 `failed` 判据含
 * `!observing && status ∈ {failed, expired}`），只按 lifecycle 写「成功」会把失败的构建说成成功。
 * 也不读 `terminal.outcome`：那在契约里是**自由字符串**（zod `z.string()`），不是闭集合。
 */
function terminalVerdict(job: ProgressJob): { text: string; color: string } {
  if (job.lifecycle === 'failed') return { text: '构建失败', color: 'error' }
  switch (job.status) {
    case 'succeeded':
      return { text: '构建成功', color: 'success' }
    case 'failed':
      return { text: '构建失败', color: 'error' }
    case 'canceled':
    case 'cancelled':
      return { text: '构建已取消', color: 'warning' }
    case 'expired':
      return { text: '构建已过期', color: 'warning' }
    default:
      // 表外状态**不硬塞进某一档**（与 `unknownStatus` 的诚实口径一致），原样说出来。
      return { text: `构建已结束（${job.status ?? '状态未知'}）`, color: 'warning' }
  }
}

/**
 * 终态卡：结论 + 倒计时。`remainMs` 由调用方用**服务端 `asOfMs`** 算好传进来。
 * 秒数用 `ceil` 并夹到 ≥1：还剩 0.2 秒时写「1 秒后收起」比写「0 秒」诚实——0 看着像已经没了。
 */
function terminalNodes(T: El, job: ProgressJob, remainMs: number): RenderNode[] {
  const verdict = terminalVerdict(job)
  const seconds = Math.max(1, Math.ceil(remainMs / 1000))
  const exitCode = job.terminal?.exitCode
  return [
    T({ color: verdict.color, bold: true, children: verdict.text }),
    T({ dimColor: true, children: `构建用时 ${fmtDuration(durationOf(job, 'build'))} · ${seconds} 秒后收起` }),
    ...(exitCode != null ? [T({ dimColor: true, children: `远端退出码 ${exitCode}` })] : []),
  ]
}

/**
 * 非「正常观察中」的正文行（终态 / 降级 / 已停止 / 表外 lifecycle / 表外 stage / 没给 stage）。
 *
 * **正常观察中的那一条不走这里**——它由「阶段行 + 信息行 + 日志行」三行承担（见文件头「版式」），
 * 这里只负责那些「阶段条画不出来」的情形。顺序与判据照 2026-10-08 的口径（设计 41 §4 / §8）。
 */
function stateNodes(T: El, job: ProgressJob, remainMs: number | null): RenderNode[] {
  // ⓪ 终态（已结束、还在 10 秒收起窗口内）：给结论，不给进度。
  //    `remainMs` 为 null 说明窗口刚过（`poll` 已按窗口筛过，正常到不了这里）——
  //    那就说一句实话，**不编一个倒计时**。
  if (job.lifecycle === 'completed' || job.lifecycle === 'failed') {
    return remainMs != null
      ? terminalNodes(T, job, remainMs)
      : [T({ color: 'warning', bold: true, children: '这条构建已结束' })]
  }
  // ① 读快照失败：lifecycle 被服务端置成 unknown 并给出 availability/reason。
  //
  //    `poll` 只把 `unreadable` / `unsupported` 两种放进来（`missing` 的残留不画，见文件头）；
  //    这一支另外还兜住 **`availability` 枚举漂移**——服务端加了新值却没涨 `apiVersion` 时，
  //    它会以「本 mod 不认识的 availability」如实报出来，而不是被当正常卡画出来。
  if (job.lifecycle === 'unknown' || (job.availability !== 'ok' && job.availability !== 'legacy')) {
    return degradeNodes(T, job)
  }
  // ② 观察已停止：**第三种生命周期状态，≠ 失败**。同 ①，`poll` 现在不放进 band（口径见文件头），
  //    这一支留作漂移防线：真收到就明说，不静默消失。
  if (job.lifecycle === 'stopped') {
    return [
      T({ color: 'warning', bold: true, children: '已停止观察这条构建' }),
      ...(job.reason != null ? [T({ dimColor: true, children: job.reason })] : []),
      T({ dimColor: true, children: `状态 ${job.status ?? '未知'} · 远端可能还在跑，本机不再跟踪它` }),
    ]
  }
  // ③ 本 mod 不认识的 lifecycle：明说，**不静默丢也不归进某一格**。
  //
  // 🔴 这一支在契约自洽时**不可达**：`lifecycle` 是闭集合，而 `apiVersion` 已经把「契约变了」
  // 挡在前面。它真正防的是 **Rust 枚举与 zod 枚举漂移**——`progress.rs` 加了新 lifecycle 值
  // 却忘了把 `apiVersion` 涨上去，那时契约校验在测试里会红，但线上仍会把这个值发出来。
  // 少了这一支，那种漂移的表现就是「band 里画了一条看不出问题的正常进度」。
  if (!LIFECYCLE_KNOWN.has(job.lifecycle)) {
    return [
      T({ color: 'warning', bold: true, children: '未知生命周期' }),
      T({ dimColor: true, children: `服务端报的 lifecycle 是「${job.lifecycle}」，本 mod 只认 5 个已知值` }),
      T({ dimColor: true, children: '多半是客户端与 mod 版本不一致，跑 forge update 对一下' }),
    ]
  }
  // ④ `stage === 'terminal'`：契约里有这个取值，但正常路径下服务端不会把它算作「在观察」；
  //    真收到就明说。
  if (job.stage === 'terminal') {
    return [
      T({ color: 'warning', bold: true, children: '本地工作流已结束' }),
      T({ dimColor: true, children: `状态 ${job.status ?? '未知'}` }),
    ]
  }
  // ⑤ 表外 stage：同 ③，契约自洽时不可达，防的是 **Rust 的 `STAGES` 与 zod 枚举漂移**。
  if (job.stage != null) {
    return [
      T({ color: 'warning', bold: true, children: '未知阶段' }),
      T({ dimColor: true, children: `服务端报的 stage 是「${job.stage}」，本 mod 只认 5 个已知段` }),
      T({ dimColor: true, children: `已用 ${fmtDuration(durationOf(job, job.stage))} · 多半是客户端与 mod 版本不一致，跑 forge update 对一下` }),
    ]
  }
  // ⑥ 正常（`observing`）却**没有当前段**：availability 是 ok/legacy 却没给 stage ——
  //    契约不允许，明说而不是猜一段。
  return [
    T({ color: 'warning', bold: true, children: '服务端没给当前段' }),
    T({ dimColor: true, children: `状态 ${job.status ?? '未知'}` }),
  ]
}

/** 成因短标签；**表外值原样给出来**（与 `degradeNodes` 的兜底同一口径：不认识就明说）。 */
function faultCauseLabel(availability: string): string {
  if (availability === 'unreadable') return '快照损坏'
  if (availability === 'unsupported') return '快照版本不认识'
  return `availability=${availability}`
}

/**
 * **被当前这张卡挡住的真故障**提示（增量复核要求，一行 dim）。
 *
 * 为什么必须有：`poll` 的三个分支里，①②画卡时真故障一条也不上屏，而 ①（正在观察）
 * 可能持续**几小时**——那期间一条「跑 forge update」的**可操作**故障要是彻底不出现，
 * 就是另一种静默（「看不见有没有构建」那一类）。
 * `missing` 的残留**不进这一支**（它压根不进 `broken`）⇒ 用户报的噪声不会回来。
 * 作用域过滤之后，这里数的也只剩**本会话自己的**故障。
 */
function hiddenFaultNodes(T: El, causes: string[]): RenderNode[] {
  if (causes.length === 0) return []
  const labels: string[] = []
  for (const cause of causes) {
    const label = faultCauseLabel(cause)
    if (!labels.includes(label)) labels.push(label)
  }
  // `unsupported` 才是可操作的那一种（跑 forge update）；只有损坏/表外值时不硬塞升级建议。
  const hint = causes.includes('unsupported') ? ' ⇒ 跑 forge update 升级客户端' : ''
  return [T({ dimColor: true, children: `⚠ 另有 ${causes.length} 条记录读不出进度（${labels.join('、')}）${hint}` })]
}

function problemNodes(T: El, snap: Extract<Snap, { kind: 'problem' }>): RenderNode[] {
  return [
    T({ color: 'warning', bold: true, children: snap.title }),
    ...(snap.detail != null ? [T({ dimColor: true, children: snap.detail })] : []),
    ...(snap.hint != null ? [T({ dimColor: true, children: snap.hint })] : []),
  ]
}

/**
 * 信息行（第 ③ 行）：`目标 <runner> · <job id> · 已用 <时长>` + `另有 N 条`。
 *
 * job id 用 `Link` 指到本机 web 详情页（深链 `?job=` 现成，见 `ui-app/src/hooks/useRoute.ts`）。
 * **窄终端退成纯文本**：`Link` 在空间不够时是**整个不画**（不是截断），留着它会把 job id
 * 一起带走——宁可不可点，也不能让 id 消失。
 */
function infoRowNodes(T: El, Link: El | null, job: ProgressJob, href: string | null, columns: number): RenderNode[] {
  const idText = job.jobId ?? job.runId
  const elapsed = job.stage != null ? durationOf(job, job.stage) : null
  const nodes: RenderNode[] = [T({ dimColor: true, children: `目标 ${job.runner ?? '未分配'} · ` })]
  if (Link != null && href != null && columns >= LINK_MIN_COLUMNS) {
    nodes.push(Link({ href, children: [T({ color: 'suggestion', children: idText })] }))
  } else {
    nodes.push(T({ color: 'suggestion', children: idText }))
  }
  if (job.pending) nodes.push(T({ dimColor: true, children: '（未提交）' }))
  if (elapsed != null) nodes.push(T({ dimColor: true, children: ` · 已用 ${fmtDuration(elapsed)}` }))
  if (job.others > 0) nodes.push(T({ dimColor: true, children: ` · 另有 ${job.others} 条` }))
  return nodes
}

/**
 * 日志区（第 ④ 段）：槽位够八行时显示最新三条，否则只显示最新一条；每条独立单行截断。
 *
 * 没有日志行时**保留原话**「构建输出在日志页，这里只有计时」——这一格原来是构建段的正文，
 * 现在挪到了底部；「没有日志」与「没有输出」是两件事，别把它变成空白。
 */
function logRowNodes(T: El, job: ProgressJob, availableRows: number): RenderNode[] {
  const logs = job.lastLogs ?? (job.lastLog ? [job.lastLog] : [])
  const count = availableRows >= 3 ? 3 : 1
  if (logs.length === 0) return [T({ dimColor: true, wrap: 'truncate-end', children: '构建输出在日志页，这里只有计时' })]
  // tail 顺序不倒转：最旧在上，最新一行始终位于底部；无框兜底使用同一行数判据。
  return logs.slice(-count).map((log) => T({ dimColor: true, wrap: 'truncate-end', children: log.line }))
}

/**
 * 第 ④ 区：**同步阶段显示同步摘要，其余阶段显示构建日志**。
 *
 * 同步阶段即使 `job.lastLogs` / `lastLog` 有值也**不画**——那几行是构建输出，出现在同步段
 * 只会把「同步了多少 / 还剩多少」挤掉，而且与当前阶段无关。进入 `build` 之后一切照旧
 * （最新一/三条 + 无日志原话），既有回退不受影响。
 */
function bottomRowNodes(T: El, job: ProgressJob, availableRows: number): RenderNode[] {
  if (job.stage === 'sync') return [T({ wrap: 'truncate-end', children: syncSummary(job) })]
  return logRowNodes(T, job, availableRows)
}

/** 卡片外壳：默认描边方框；`FORGE_BAND_NO_BORDER=1` 时退成内缩块（见文件头「版式」）。 */
function frameProps(plain: boolean): Record<string, unknown> {
  if (plain) return { flexDirection: 'column', paddingX: 2, backgroundColor: 'inactive' }
  return { flexDirection: 'column', borderStyle: 'round', borderDimColor: true, paddingX: 1 }
}

// ─────────────────────────── register ───────────────────────────

export const register: Register = (on) => {
  /**
   * 发起窗口（见文件头「会话作用域」）。
   *
   * 🔴 开窗必须在 `await next(e)` **之前**：`next(e)` 就是「让这条 Bash 真的跑起来」，
   * 它 resolve 时构建早就在跑了。开在后面的窗口一定晚一拍，第一条记录就漏认。
   *
   * 🔴 **这个钩子在任何路径上都必须把 `next(e)` 调用恰好一次**。`tool.call` 的语义是
   * 「链下面没有人应答时由本钩子作答」⇒ **不调 next 等于把用户这条 Bash 拦下**（工具返回
   * 我们自己的东西）。开窗那两行现在**不可能抛**（`nowMsOrNull` 把时钟失败吞成 null），
   * 所以这条不变量是结构性的、不是靠 try/catch 兜出来的。
   * （独立探针 2026-10-09 复现：`clock.now` 抛错时旧实现 `next` 调用 **0** 次、异常外抛
   *   ——用户的构建命令被吞掉。）
   */
  on('tool.call', { tool: 'Bash' }, async ($, e, next) => {
    const command = typeof e.command === 'string' ? e.command : ''
    if (!isForgeRunCommand(command)) return next(e)

    // 开窗那一刻读不到本机时钟也**照样开窗**（`openedAtMs = null`）：这条命令无论如何都要跑，
    // 而且「本会话此刻在构建」这件事仍然成立（活动闸认它，断连照报）。只是**时间闸门不可用**
    // ⇒ 本会话这一轮不会去钉任何记录，并在 band 上明说（见 `poll`），而不是乱认或静默。
    const seq = ++launchSeq
    const openedAtMs = await nowMsOrNull($)
    // **多槽**（见 `launchWindows`）：只压进自己那一格，绝不覆盖别人的窗口。
    launchWindows = [...launchWindows.slice(-(MAX_LAUNCH_WINDOWS - 1)), { seq, openedAtMs, closesAtMs: null }]
    // 票据只为**热重载**恢复服务（`finally` 会随模块一起丢）。读不到时钟就写不了有界的票据
    // ⇒ 那种情况下不写，也不靠它宣称活动。
    if (openedAtMs != null) await writeLaunchTicket($, { openedAtMs, closedAtMs: null })

    try {
      return await next(e)
    } finally {
      // 关窗时刻读不到时**不能让它抛出去**：`finally` 里抛异常会**替换掉** `next(e)` 的结果，
      // 用户那条 Bash 的成功会变成失败。读不到就保持窗口"开着"（`closesAtMs = null`）——
      // 那只会多认、不会漏认，方向是安全的（且它还有轮询拍数封顶，见 `liveWindows`）。
      //
      // ⚠ 只关**自己那一格**（`seq` 比对）：并行工具调用时先结束的那条如果照关，会把
      //   **后开、还在跑**那条的窗口一起关掉（见 `LaunchWindow.seq`）。
      const closedAt = await nowMsOrNull($)
      if (closedAt != null && launchWindows.some((window) => window.seq === seq)) {
        launchWindows = launchWindows.map((window) => (window.seq === seq ? { ...window, closesAtMs: closedAt + LAUNCH_GRACE_MS } : window))
        if (openedAtMs != null) await writeLaunchTicket($, { openedAtMs, closedAtMs: closedAt })
      }
    }
  })

  /**
   * band 的 `ui.render`。**这里绝不做网络请求**（见文件头）。
   *
   * ⚠ `read($, SNAP)` 必须在**任何 early return 之前**调用：按 `$.state` 的约定，
   * 「画的时候读过一次」才是订阅这个实例的依据。放在 `if (空态) return next(e)` 后面的话，
   * 空态下就不订阅，之后第一帧写进来时 band **不会重画**，得等下一次 props 变化才出现。
   */
  on('ui.render', { component: 'AbovePrompt' }, async ($, e, next) => {
    if (ticker == null) {
      // 定时器从「band 第一次被画」开始跑：没人看的时候不必每秒轮询。
      // 热重载会丢掉旧环境连同它的定时器，而 `ticker` 是模块变量、会一起重置——两者同步。
      ticker = $.clock.every(POLL_MS, () => {
        void tick($)
      })
    }

    const snap = await read($, SNAP)

    // 空态：没有**本会话发起**的构建（或有人在弹问卷）⇒ 让位，band 空掉、不占空间。
    if (snap == null || e.props.hasSurvey) return next(e)

    const { Box, Text, Link } = $.ui.resolve(e)
    const T = asEl(Text)

    // 可用列数：**只用于「Link 画不画」这一个判断**（见 `infoRowNodes`）。
    // 阶段条不再吃宽度——它现在是一行文本，不再画进度条（版式见文件头）。
    const columns = Number.isFinite(e.props.bodyColumns) && e.props.bodyColumns > 0 ? e.props.bodyColumns : 80

    if (snap.kind === 'problem') {
      return (
        <Box {...frameProps(snap.plainLayout)}>
          <Text bold color="claude">forge</Text>
          {problemNodes(T, snap)}
        </Box>
      )
    }

    const { job } = snap
    // `legacy` 只影响耗时是否可得 ⇒ 附一句说明；`unknownStatus` / `stale` 都是服务端判的。
    const legacyNote = job.availability === 'legacy'
    // 终态卡的倒计时：**用本条快照里的 `asOfMs`**（服务端时钟）算，不用本机时钟。
    const remainMs = terminalRemainsMs(job, snap.asOfMs)
    // 「正常观察中」才画阶段条 + 信息行 + 日志行；其余情形（终态 / 降级 / 已停止 /
    // 表外 lifecycle / 表外 stage / 没给当前段）走 `stateNodes`。
    const knownStage = job.stage != null && (STAGE_ORDER as readonly string[]).includes(job.stage)
    const ongoing = job.lifecycle === 'observing' && job.availability !== 'unreadable' && job.availability !== 'unsupported' && knownStage
    const linkEl = Link == null ? null : asEl(Link)
    // 同一份 footer 既参与预算也实际渲染，不能数一套条件却画另一套。
    const footerNodes: RenderNode[] = []
    if (job.lifecycle === 'observing' && job.stale) footerNodes.push(T({ color: 'warning', children: '⚠ 服务端判的 stale：这条构建 10 分钟没有新事件' }))
    if (job.unknownStatus) footerNodes.push(T({ color: 'warning', children: `⚠ 状态「${job.status ?? '?'}」不在已知 12 值内（服务端标注 unknownStatus），段位按服务端给的画` }))
    if (legacyNote) footerNodes.push(T({ dimColor: true, children: '（旧记录/新机器首次 attach：未记录的分段耗时显示为 —）' }))
    footerNodes.push(...hiddenFaultNodes(T, snap.hiddenFaults))
    // 基准八行减三日志即五固定行；无框去掉两框行，再加实际诊断行数。
    const fixedRows = LOG_3ROW_MIN_MAXROWS - 3 - (snap.plainLayout ? 2 : 0) + footerNodes.length
    const logBudget = e.props.maxRows - fixedRows

    return (
      <Box {...frameProps(snap.plainLayout)}>
        {/* ① 标题行 */}
        <Text wrap="truncate-end">
          <Text bold color="claude">forge</Text>
          <Text dimColor> · </Text>
          <Text color="suggestion">{job.project ?? '—'}</Text>
          {job.command != null ? <Text dimColor>{`  ${job.command}`}</Text> : null}
        </Text>
        {ongoing ? (
          <>
            {/* ② 阶段行（当前段的数字接在它自己那一格后面） */}
            <Text>{stageBarNodes(T, job)}</Text>
            {/* ③ 信息行 */}
            <Text>{infoRowNodes(T, linkEl, job, snap.href, columns)}</Text>
            {/* ④ 同步摘要 / 日志行 */}
            <Box flexDirection="column">{bottomRowNodes(T, job, logBudget)}</Box>
          </>
        ) : (
          stateNodes(T, job, remainMs)
        )}
        {footerNodes}
      </Box>
    )
  })
}
