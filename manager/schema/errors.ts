// manager/schema/errors.ts
//
// 全部 HTTP 错误响应的机器码。错误码本身是协议的一部分（docs/testing/01-协议契约测试.md §3）：
// 同一个 code 不得在不同端表示不同错误；status 与 code 的绑定关系必须被测试断言，不能只比对 HTTP status。
//
// 🔴 【固定动作，2026-09-09 第三次栽在同一个坑上之后补】在下面数组里新增一个错误码之后，
// 除了 `npm run schema:generate`/`error-fixtures:generate`，**必须**在仓库根跑一次
// `cargo check --workspace`（或 `cargo test --workspace`）：这个枚举会被 typify 生成成
// Rust 侧 `ErrorFixtureBodyCode`，`crates/forge-client/src/cli/exit_codes.rs` 那张退出码
// 映射表是**刻意不写 `_` 通配臂的穷尽 match**——新码不在那张表里决定退出码，编译直接失败。
// **只跑 `npm test`（manager 侧）永远发现不了这个失败**，因为它根本不会碰 Rust 编译器。
// 已经在这个坑上栽过三次（RELAY_IN_USE `33544f2`、2026-09-04 那批 CLI 分发码、
// 2026-09-09 `EMPTY_TAGS_REQUIRES_CONFIRMATION`），每次都是"错误码进了这个文件、
// `schema/ErrorFixture.json` 也重新生成了，但 `exit_codes.rs` 没跟着补分支"，
// main 打红——这条提示第一次写在 `exit_codes.rs` 文件头，但**加错误码的人改的是这个
// 文件，根本不会路过那一个**（§㊹：记录存在，但存在于当事人不会去看的地方），所以这次
// 把同一条提示原样搬到这里。见 `exit_codes.rs` 文件头那份完整版说明（判据、分类方法都在
// 那边，这里只放"该做什么"）。

import { z } from 'zod'

// ─────────────────────────────────────────────
// 第一组：client ↔ manager（docs/manager/02-API设计.md）
// ─────────────────────────────────────────────
export const managerErrorCode = z.enum([
  'BAD_BOOTSTRAP',
  'POLICY_COMMAND',
  'POLICY_IMAGE',
  'POLICY_DOCKER_ARGS',
  'NO_RUNNER',
  // #76 enforce：至少一台 runner 网络在线，但没有任何一台控制面协议 compatible。它跟
  // NO_RUNNER（当前无在线 runner）都是 503、都可能随 runner 升级而恢复，但运维动作不同。
  'RUNNER_PROTOCOL_INCOMPATIBLE',
  // #111：至少一台 runner 在线且协议 compatible，但没有一台具备这个 job 所需的能力
  // （如 job 声明 relay.enabled，但所有 runner 都没报 job.relay.client.v1）。跟 NO_RUNNER /
  // RUNNER_PROTOCOL_INCOMPATIBLE 同是 503、都可能随 runner 升级/注册恢复，但运维动作不同
  // （要升级/启用带该能力的 runner，不是等上线/等协议兼容）。
  'RUNNER_CAPABILITY_UNSUPPORTED',
  // 旧客户端可能忽略未知计划字段，必须明确要求升级，不能把计划显示成空命令。
  'CLIENT_EXECUTION_PLAN_UNSUPPORTED',
  'JOB_SPEC_INVALID',
  // docs/design/26 准则 3：至少一台 runner 在线且协议 compatible，但没有一台的 tags
  // 是这个 job 所需 tags 的超集（job.tags ⊆ runner.tags 不成立）。跟 NO_RUNNER /
  // RUNNER_CAPABILITY_UNSUPPORTED 同是 503、都可能随 runner 重新配置而恢复，但运维动作
  // 不同——要给某台机器补 tag，不是等上线/等协议兼容/等能力升级。没有这个码时，"没有
  // 机器带这个 tag"（永远不会自愈）跟"runner 暂时都在忙/离线"（会自愈）在用户看来是
  // 同一个现象（提交后一直卡在 waiting），会让用户去等一个不会发生的自愈。
  'RUNNER_TAG_UNSATISFIED',
  // Native v2 admission：不是 Docker NO_RUNNER 的同义词。这里的候选必须同时满足 executor=native、
  // 目标 policy、epoch 绑定 facts（Xcode/SDK/runtime/Metal/Pods/Ruby/signing）与在线状态。
  'NO_COMPATIBLE_NATIVE_RUNNER',
  'NATIVE_TARGET_FORBIDDEN',
  'NATIVE_SIGNING_SCOPE_REQUIRED',
  // createNativeBuild 的 `runner`（客户端 --runner，仅测试/排障）指定了一台不存在的 native
  // runner：名字打错、机器还没注册、或那个名字属于 Docker runner。跟下面的 PIN_UNAVAILABLE
  // 故意分成两个码——**下一步动作完全不同**：这个要改输入（换名字/去掉 --runner），重发
  // 同一个请求永远不会成功（retryable:false, 404）；那个是等机器恢复（retryable:true, 503）。
  'NATIVE_RUNNER_PIN_NOT_FOUND',
  // 指定的 native runner 确实存在，但当前不满足准入：disabled / 心跳超时 / native 控制协议
  // 不兼容 / facts 缺失或摘要不匹配 / 环境不支持该 target / catalog 里没有该 target 的 wrapper。
  // 它跟 NO_COMPATIBLE_NATIVE_RUNNER 不能共用一个码：后者说的是"没有任何兼容 runner"，而这里
  // 往往【有】别的机器可用，只是你点名的那台不行——同一个码会让报错说谎（§㉞）。
  // 具体是哪一种，写在响应体的 error 文案里（code 只区分"该改输入"还是"该等机器"）。
  'NATIVE_RUNNER_PIN_UNAVAILABLE',
  'STALE_RUNNER_EPOCH',
  'NATIVE_PROTOCOL_INCOMPATIBLE',
  'JOB_NOT_FOUND',
  'LEASE_EXPIRED',
  'WRONG_STATE',
  'RESERVATION_REQUIRED',
  'RESERVATION_MISMATCH',
  'BAD_JOB_SECRET',
  'WRONG_RUNNER',
  'ALREADY_TERMINAL',
  'NAME_TAKEN',
  'BAD_TOKEN',
  'ROLE_FORBIDDEN',
  'NOT_FOUND',
  'NOT_UNCERTAIN',
  'INVALID_BODY',
  // runner↔manager 反向隧道（#54）：manager 既没有活跃隧道会话、直连 fallback 也失败时用
  // 这个码——跟 `NOT_FOUND` 故意区分开（之前 `/api/jobs/:id/logs` 把"连不上 runner"和
  // "job/runner 记录真的不存在"混用同一个 `NOT_FOUND`，是一处真实存在的小味道，见
  // routes/api-jobs.ts 这次改动的文件头注释）：`NOT_FOUND` 该留给"这个资源确定不存在"，
  // "暂时连不上，可能马上就恢复"是完全不同的语义、不同的重试策略，不该共用一个码。
  'RUNNER_UNREACHABLE',
  // 跟 `RUNNER_UNREACHABLE` 故意分开：隧道**是**通的（或者直连 fallback 是通的），但这
  // 一次具体的代理请求本身失败了（runner 侧拨号自己失败、等应答超时、响应内容解析不出
  // 来）——对用户意味着完全不同的下一步动作："没连上"该等它恢复，"连上了但这次失败"该
  // 报障/重试，见 `lib/tunnel-registry.ts` 的 `TunnelRequestFailedError`。
  'RUNNER_REQUEST_FAILED',
  // ─── D 档（Iroh 内置网络）───
  // Endpoint 绑定/challenge（13-02 第八节）：
  'ENDPOINT_NOT_BOUND',
  'ENDPOINT_ALREADY_BOUND',
  'ENDPOINT_MISMATCH',
  'ENDPOINT_ROTATION_REQUIRES_CONFIRMATION',
  'CHALLENGE_NOT_FOUND',
  'CHALLENGE_EXPIRED',
  'CHALLENGE_CONSUMED',
  'ENDPOINT_PROOF_INVALID',
  'RUNNER_ENDPOINT_STALE',
  // capability 签发/校验（13-02 第八节）：
  'RUNNER_CAPABILITY_UNAVAILABLE',
  'RUNNER_CAPABILITY_INCOMPATIBLE',
  'OPERATION_FORBIDDEN',
  'INVALID_RELAY_URL',
  'CAPABILITY_KEY_UNAVAILABLE',
  // Relay 别名分组（docs/manager/08 方案①c，2026-09-06）：runner 上报的 relayUrls 按
  // group_key 展开后超过 MAX_ENDPOINT_RELAY_URLS——这是 requireFreshRunnerEndpoint 读路径
  // 的 fail-closed 兜底（管理面写路径的 assertRelayGroupConfiguration 理论上已经防住配置
  // 变成这样，这里是"万一没防住"的第二道闸门）。跟 RELAY_GROUP_TOO_LARGE 故意分成两个码
  // ——那是"这次改配置的请求本身把组配置改坏了"（该改输入），这是"读到的运行时状态已经
  // 超限"（该去改配置，但触发它的不是这次请求本身，是别的历史配置）；retryable=false，
  // 因为不改配置，同一个请求原样重发永远还是超限。
  'RUNNER_ENDPOINT_RELAY_LIMIT_EXCEEDED',
  // relays 管理面（POST /api/relays、PATCH /api/relays/:id）：一次分组变更（新建/复活/
  // 显式改组）会让某个 active group 自身超过 MAX_ENDPOINT_RELAY_URLS，或让某台 runner
  // 按其上报地址展开后的 union 超过上限——409 原子拒绝，整个事务回滚（assertRelayGroupConfiguration）。
  'RELAY_GROUP_TOO_LARGE',
  // ─── 客户端日志上传（POST /v1/reports）───
  // 【为什么不复用 TOO_LARGE / DISK_FULL】这两个码是同步组（runner 侧 max_sync_bytes /
  // 磁盘水位）的，语义是"你要同步的源码超限 / runner 磁盘满了"，运维动作是改同步规则、
  // 清 workspace。日志上传超限是完全不同的一件事：上限是 manager 的单份 report 上限，
  // 动作是"这份日志太大，客户端应该自己截断后重传"；容量到顶则是 manager 报告存储目录
  // 的总容量到顶，动作是"扩盘 / 缩短保留期"。同一个 code 在不同端表示不同错误是
  // testing/01 §3 明令禁止的，所以这里新开两个码，不复用近义码。
  'REPORT_TOO_LARGE',
  'REPORT_STORAGE_FULL',
  // manager 没配 FORGE_REPORTS_DIR（报告存储根目录）时的显式拒绝。**不静默接受再丢弃**，
  // 也不给一个"落到容器可写层"的默认值（那正是 FORGE_DB_PATH 踩过的静默数据丢失，见
  // lib/config.ts 那段注释）——上传方必须知道"这台 manager 根本没开这个功能"。
  'REPORT_STORAGE_UNCONFIGURED',
  // ─── Reports 同步清理（docs/design/19 阶段 1）───
  // preview/confirm 流程的四类明确失败。各码语义独立（§㉞：错误提示必须指向正确的下一步）：
  //   - NOT_FOUND 复用：previewId 不存在；
  //   - EXPIRED：预览过了 5 分钟窗口，下一步是重新取快照；
  //   - CONSUMED：这份预览已确认过，不能重复执行，下一步同样是重新取快照（但"为什么"不同）；
  //   - PHRASE_MISMATCH：确认短语没输对，下一步是核对短语重输。
  //   - DELETE_FAILED：单份 report 文件 unlink 非 ENOENT 失败（行已保留可重试）。
  'CLEANUP_PREVIEW_EXPIRED',
  'CLEANUP_PREVIEW_CONSUMED',
  'CLEANUP_PHRASE_MISMATCH',
  'REPORT_DELETE_FAILED',
  // ─── 日志翻查（GET /api/jobs/:id/logs?raw=1 与 GET /v1/builds/:id/logs 的 raw 下载）───
  // 【为什么是三个码而不是继续共用 JOB_NOT_FOUND】runner 对 /v1/jobs/:id/logs 回 404 本身
  // 有歧义：「还没开始执行（日志压根没产生过）」「开始执行前就终态了（永远不会有日志）」
  // 「跑过但日志已被清理」三件事的**重试语义完全不同**（等 / 重新提交 / 别试了），而 JOB_NOT_FOUND
  // 在别处的语义是"job 记录不存在或还没分配 runner"。同一个 code 表示不同错误是 testing/01
  // §3 明令禁止的；这三个码跟 SSE 侧的三个具名事件（logsGone/notStartedYet/neverRan，
  // schema/events.ts）一一对应，保证 §㉞「raw / SSE 两条路径结论一致」在协议层面就是显式的。
  // 判定依据见 lib/log-proxy.ts 的 classifyLogsAbsence——**只看 runner 返不返 404 是翻译不出
  // 这三者的，必须叠加 manager 自己记的 startedAt（到底真的开始过没有）**。
  'LOGS_NOT_STARTED',
  'LOGS_NEVER_PRODUCED',
  'LOGS_GONE',
  // Relay 列表热更新（docs/manager/08 §2.3）：DELETE /api/relays/:id 的 fail-closed 防线——
  // 仍有 runner 挂着该 relay（地址上报的子集校验会因此打挂，见 08 §1.3 的地雷推演），
  // 拒绝删除并给出占用清单。确定性拒绝（不 force 永远 409），错误消息里带下一步动作。
  'RELAY_IN_USE',
  // 产物拉取观测（docs/design/20 §4.4）：同一 session/item id 重放但内容不同——幂等重试
  // 的判据是「相同 id + 相同内容」，内容对不上意味着 client 把同一个 id 重用于不同观测，
  // 是客户端 bug 或伪造，409 拒绝且不改旧行。跟 NOT_FOUND/INVALID_BODY 都不同：前者是
  // 「这个资源不存在」，后者是「请求体结构非法」——这里请求体结构合法、id 也存在，只是
  // 内容与已落库的那份不一致。
  'OBSERVATION_CONFLICT',
  // 管理页归档项目（docs/design/23 §五 A）：project 仍有非终态 job/native_job 时拒绝归档，
  // 不自动帮用户取消——用户可能不知道自己还有构建在跑，静默取消是意外行为（docs/verification
  // §53 那次真实事故正是这个形状：syncing 阶段在机器上零痕迹，只有 manager 表看得见）。
  // 错误消息里带非终态 job 清单，下一步动作是"先取消这些构建再重试"——跟 RELAY_IN_USE
  // 同一形态（占用清单放进 error 文案，不新开一个结构化响应字段）。
  'PROJECT_HAS_ACTIVE_JOBS',
  // ─── CLI 分发（docs/design/24 §5，manager 自服务发布 forge CLI 二进制）───
  // 🔴 **这一族十个码的存在理由，全部来自 §10 那条硬要求**：「空表 / 空 asset / 未配置存储 /
  // 平台不支持 / asset 与 DB 记录不一致（文件被单独删除）这五类失败，返回的错误必须能互相
  // 区分，客户端只对被明确允许处理的那一类采取行动」。前三类原本可以顺手塞进 NOT_FOUND、
  // INVALID_BODY、TOO_LARGE——那正好是 §10 禁止的事：一个"文件被单独删掉"（=存储损坏，
  // 必须人来修）如果和"还没有发布过版本"（=正常状态，等一等就好）共用一个码，客户端就会
  // 拿前者当后者，自动去装一个根本不存在的版本，把损坏伪装成"暂无更新"。⇒ 一类一个码。
  //
  // 路径参数非法（不是 body 非法）另开 INVALID_CLIENT_VERSION，理由跟既有的
  // INVALID_RELAY_URL 同例：那是"输入值本身不合法"，与"请求体结构不合 zod"是两个东西。
  'INVALID_CLIENT_VERSION',
  'UNSUPPORTED_CLIENT_PLATFORM',
  // 与 BAD_BOOTSTRAP 分开：那把钥匙是"注册设备/runner 用的"，这把是"往全公司开发机推可执行
  // 代码用的"（24 §6.5 安全等级不低于 DOCKER_HUB_TOKEN）。混用会让人以为轮换 bootstrap key
  // 就顺带轮换了发布凭据。
  'BAD_RELEASE_KEY',
  // FORGE_CLIENT_RELEASES_DIR 未配置（照抄 REPORT_STORAGE_UNCONFIGURED 的先例：功能关闭是
  // 一次说得出来的拒绝，不是静默 404）。
  'CLIENT_RELEASE_STORAGE_UNCONFIGURED',
  // 存储配置好了、表也在，但一条 published 都没有（全新环境还没 activate 过，或全部被 yank）。
  // 与"未配置"必须分开：一个要等 CI/人工发布，一个要找运维。
  'RELEASE_STORE_EMPTY',
  // 版本存在但不完整：state=uploading，或 requested platform 那一行还没有。
  'RELEASE_INCOMPLETE',
  // 同 (version, platform) 已有一行且字节不同 ⇒ 这个版本一旦 staged 就不可变，拒绝并保留原行。
  'RELEASE_ASSET_CONFLICT',
  // activate/restore 的 expectedCurrentVersion 与实际当前 published 版本对不上：两个人同时
  // 点发布，只有一个该赢。⚠️ 不能复用 runnerErrorCode 里的 VERSION_MOVED——那是"开发机↔runner
  // 同步时 manifest 版本前移了"，与"发布 CAS 失败"是完全不同的错误（同码不同义是 testing/01 §3
  // 明令禁止的），而且两者下一步动作相反：前者要重新拉取，后者要重新读一次 latest 再决定。
  'RELEASE_CAS_CONFLICT',
  // 状态转换本身不合法：对 yanked 调 activate（该调 restore）、对 staged 调 restore、
  // 对 uploading 调 activate……与 RELEASE_ASSET_CONFLICT 分开（那个是"字节不对"，这个是
  // "状态机不允许这条边"，修法完全不同：重传正确的包 vs 换一条转换）。
  'RELEASE_WRONG_STATE',
  // DB 指针说这个 asset 在、磁盘上那个文件不在（被人单独删了/卷没挂全）。🔴 **这个码存在的
  // 唯一目的就是不让这种情况退化成上面任何一个"看起来正常"的码**——24 §5.3 的表格明写
  // "不自动拿内置种子顶替、不悄悄换一个版本糊弄过去"，而一个静默换版本的实现同样能通过
  // "返回了错误"这条断言，只有独立 code 能把它钉住（§68：把"错了但什么都不响"变成会响的东西）。
  'CLIENT_RELEASE_FILE_MISSING',
  // 并发下载数超过进程内信号量上限（24 §5.4）。带 Retry-After。
  'RELEASE_DOWNLOAD_BUSY',
  // ─── runner tags 设空确认（2026-09-09 引入；2026-09-18 收敛为唯一一条路径）───
  // 🔴 2026-09-18（docs/design/39 阶段 1）：`releaseTagsToRunner`（交还给 runner）已删除
  // ——runner 侧不再持有 tags，"交还"没有对象了，`reportedTags` 那一列也不存在了。
  // 所以这条错误码现在只剩**一条**路径会触发：`PATCH /api/runners/:id` 传 `tags: []`。
  //
  // 为什么设空仍然要确认：按 `lib/tags.ts::runnerSatisfiesJobTags`，`jobTags=[]` 要求
  // `runnerTags=[]` 才匹配 ⇒ 把一台机器设成空 tags，它从此接不到任何**声明了 tags** 的
  // 构建，直到再次修改。这不是"更宽松"，是改变调度行为；而且"一次保存就静默生效"，
  // 没有第二次确认的机会。
  //
  // ⚠️ 这条守卫与"写入来源有几个"无关——不要因为它的兄弟路径被删了就把它连坐删掉
  // （那正是 §㊱ 要防的连坐）。命中时拒绝执行，跟 ENDPOINT_ROTATION_REQUIRES_CONFIRMATION
  // 同一形态——不是"操作失败"，是"需要你确认这确实是你想要的"，`patchRunner.req` 上配套
  // 一个 `confirmEmptyTags` 显式覆盖字段，用于确实要清空、或明知这台机器就该是空 tags 的场景。
  'EMPTY_TAGS_REQUIRES_CONFIRMATION',

  // ─── 远程求助会话（docs/design/36 §7.4）───
  //
  // 归在第一组（client ↔ manager）：这三个端点的鉴权就是 `forge report` 在用的 projectAuth
  // （§7.1），不是 runnerAuth/bootstrapAuth。
  //
  // 【为什么是六个而不是一个"DEBUG_FAILED"】跟本文件其余错误码同一条判据：**每一个码
  // 对应一个不同的下一步动作**，而这一步是用户唯一需要知道的东西——
  //   · CODE_INVALID    重念一遍/重抄一遍（码本身抄错了，这是最常见的一种）
  //   · CODE_EXPIRED    重新发起一次求助（10 分钟没人用，或会话已经结束了）
  //   · SESSION_TAKEN   去问求助方"是不是已经有人在帮你看了"（码可能外泄给别人了）
  //   · SESSION_LOCKED  确认码是不是外泄了，再重新发起（错 5 次之后的锁定，不是"再试一次"）
  //   · TTL_OUT_OF_RANGE  改请求里的时长（5 分钟 ~ 24 小时，§六；**不静默截断**）
  //   · RATE_LIMITED    稍后重试（唯一一个"同样输入重试会成功"的）
  // 合成一个码的后果是四条路的用户都收到同一句话，而其中至少三句是错的（§㉞ 第三条路径：
  // 不是"什么都不说"，是"说了但说错了"）。
  'DEBUG_CODE_INVALID',
  'DEBUG_CODE_EXPIRED',
  'DEBUG_SESSION_TAKEN',
  // 🔴 2026-09-16 新增：**求救方自己生成的 sid 与库里已有的撞了**（§5.1 订正后 sid 由 client 生成）。
  // 它与 SESSION_TAKEN **必须是两个码**，尽管都是 409：那个说的是"这次求助被别人接手了，
  // 去向求助方问清楚"，这个说的是"换一个 sid 重发就行"——**动作完全相反**（一个是叫别人，
  // 一个是本地重试）。共用一个码会让协助方(AI)在 sid 撞车时去问人、在真被人接手时傻等重试。
  'DEBUG_SESSION_ID_TAKEN',
  'DEBUG_SESSION_LOCKED',
  'DEBUG_TTL_OUT_OF_RANGE',
  'DEBUG_RATE_LIMITED',
])

// ─────────────────────────────────────────────
// 第二组：开发机 ↔ runner（docs/runner/02-API设计.md）
// ─────────────────────────────────────────────
export const runnerErrorCode = z.enum([
  'WORKSPACE_RESERVED',
  'WORKSPACE_LOCKED',
  'SYNC_RULES_HASH_MISMATCH',
  'RULES_MISMATCH',
  'NO_WORKSPACE',
  'VERSION_MISMATCH',
  'HASH_MISMATCH',
  // 【复用说明】TOO_LARGE 原本只在 runner 的同步组用（超过 max_sync_bytes）；manager 侧的
  // 全局 body-limit 中间件（reviewer 的失败路径审计发现 manager 完全没有请求体大小上限，
  // 一次配置错误——比如某次构建的 artifacts glob 意外匹配到几十万个文件——就能把整个请求体
  // 读进内存，OOM 掉这个单实例服务）复用了这同一个码，不是新开一个。这不违反"同一个 code
  // 不得在不同端表示不同错误"——两处语义完全一致："这个请求体超过了协议配置的上限，不可
  // 重试，重传同样超限"，只是分属两个不同的 endpoint 组，复用比新开一个近义码更对。
  'TOO_LARGE',
  'DISK_FULL',
  'VERSION_MOVED',
  'ALREADY_RESERVED',
  'NEED_OBJECTS',
  'CHECKOUT_CONFLICT',
  'NON_GIT_WORKSPACE',
  'BUNDLE_INVALID',
  'ARTIFACT_GONE',
  'JOB_UNKNOWN',
  // native 目录产物的**叶子下载**端点（`GET /v1/jobs/:id/executions/:exe/artifact-leaf`，
  // docs/runner/02）新增的两个码。登记进本表是因为它们与 `ARTIFACT_GONE` 说的是三件不同的事，
  // 混用会让下一步动作被引错方向（§㉞）：
  //   - `ARTIFACT_LEAF_PATH_MISSING`（没带 `path` 查询参数）：调用方漏拼参数，下一步是改请求；
  //   - `ARTIFACT_NOT_A_FILE`（该 relativePath 对应的是 dir/symlink）：调用方手里有 manifest、
  //     本该按 type 分流，下一步是改分流逻辑——把它报成 `ARTIFACT_GONE`（"产物没了"）会让人
  //     去查一条其实存在的路径。
  // ⚠️ 同族的 `SYNC_FILES_GONE`/`BAD_TOKEN`/`UNKNOWN_ROUTE`/`UNSAFE_MODE` 仍未登记（历史遗留，
  //    见 TODO）；本表目前是"部分 runner 码受治理"的状态，别再往表外新增。
  'ARTIFACT_LEAF_PATH_MISSING',
  'ARTIFACT_NOT_A_FILE',
])

export const errorCode = z.union([managerErrorCode, runnerErrorCode])
export type ErrorCode = z.infer<typeof errorCode>

// code → HTTP status 的权威映射。语义测试据此断言响应体与 fixture 的 httpStatus 一致，
// 防止「同一个 code 在两处报不同 status」这种漂移（testing/01 §3）。
export const ERROR_HTTP_STATUS: Record<ErrorCode, number> = {
  BAD_BOOTSTRAP: 401,
  POLICY_COMMAND: 403,
  POLICY_IMAGE: 403,
  POLICY_DOCKER_ARGS: 403,
  NO_RUNNER: 503,
  RUNNER_PROTOCOL_INCOMPATIBLE: 503,
  RUNNER_CAPABILITY_UNSUPPORTED: 503,
  CLIENT_EXECUTION_PLAN_UNSUPPORTED: 409,
  JOB_SPEC_INVALID: 500,
  RUNNER_TAG_UNSATISFIED: 503,
  NO_COMPATIBLE_NATIVE_RUNNER: 503,
  NATIVE_TARGET_FORBIDDEN: 403,
  NATIVE_SIGNING_SCOPE_REQUIRED: 403,
  // 404：这台机器不存在（跟 JOB_NOT_FOUND 同类——"你指名的资源确定不在"）。
  NATIVE_RUNNER_PIN_NOT_FOUND: 404,
  // 503：机器在，只是现在不能接——跟 NO_COMPATIBLE_NATIVE_RUNNER 同 status 同性质。
  NATIVE_RUNNER_PIN_UNAVAILABLE: 503,
  STALE_RUNNER_EPOCH: 409,
  NATIVE_PROTOCOL_INCOMPATIBLE: 409,
  JOB_NOT_FOUND: 404,
  LEASE_EXPIRED: 410,
  WRONG_STATE: 409,
  RESERVATION_REQUIRED: 400,
  RESERVATION_MISMATCH: 409,
  BAD_JOB_SECRET: 401,
  WRONG_RUNNER: 409,
  ALREADY_TERMINAL: 409,
  NAME_TAKEN: 409,
  BAD_TOKEN: 401,
  ROLE_FORBIDDEN: 403,
  NOT_FOUND: 404,
  NOT_UNCERTAIN: 409,
  INVALID_BODY: 400,
  RUNNER_UNREACHABLE: 502,
  RUNNER_REQUEST_FAILED: 502,
  ENDPOINT_NOT_BOUND: 409,
  ENDPOINT_ALREADY_BOUND: 409,
  ENDPOINT_MISMATCH: 409,
  ENDPOINT_ROTATION_REQUIRES_CONFIRMATION: 409,
  CHALLENGE_NOT_FOUND: 404,
  CHALLENGE_EXPIRED: 410,
  CHALLENGE_CONSUMED: 409,
  ENDPOINT_PROOF_INVALID: 401,
  RUNNER_ENDPOINT_STALE: 503,
  RUNNER_CAPABILITY_UNAVAILABLE: 503,
  RUNNER_CAPABILITY_INCOMPATIBLE: 503,
  OPERATION_FORBIDDEN: 403,
  INVALID_RELAY_URL: 400,
  CAPABILITY_KEY_UNAVAILABLE: 503,
  // 503：跟 RUNNER_ENDPOINT_STALE/RUNNER_CAPABILITY_UNAVAILABLE 同一性质——不是这次请求
  // 内容错了，是运行时状态（relay 分组配置）暂时不满足，需要运维去修，不是调用方改请求。
  RUNNER_ENDPOINT_RELAY_LIMIT_EXCEEDED: 503,
  // 409：跟 RELAY_IN_USE 同一性质——这次写请求本身会把配置改成不合法状态，确定性拒绝。
  RELAY_GROUP_TOO_LARGE: 409,
  REPORT_TOO_LARGE: 413,
  REPORT_STORAGE_FULL: 507,
  REPORT_STORAGE_UNCONFIGURED: 503,
  CLEANUP_PREVIEW_EXPIRED: 410,
  CLEANUP_PREVIEW_CONSUMED: 409,
  CLEANUP_PHRASE_MISMATCH: 400,
  REPORT_DELETE_FAILED: 500,
  // 日志翻查三码都是 404（"这份日志现在拿不到"），区分靠 code 而不是 status——
  // 三者的差异在"下一步该干什么"，不在"HTTP 语义"。
  LOGS_NOT_STARTED: 404,
  LOGS_NEVER_PRODUCED: 404,
  LOGS_GONE: 404,
  RELAY_IN_USE: 409,
  OBSERVATION_CONFLICT: 409,
  PROJECT_HAS_ACTIVE_JOBS: 409,
  WORKSPACE_RESERVED: 409,
  WORKSPACE_LOCKED: 409,
  SYNC_RULES_HASH_MISMATCH: 400,
  RULES_MISMATCH: 409,
  NO_WORKSPACE: 404,
  VERSION_MISMATCH: 409,
  HASH_MISMATCH: 422,
  TOO_LARGE: 413,
  DISK_FULL: 507,
  VERSION_MOVED: 409,
  ALREADY_RESERVED: 409,
  NEED_OBJECTS: 409,
  CHECKOUT_CONFLICT: 409,
  NON_GIT_WORKSPACE: 409,
  BUNDLE_INVALID: 422,
  ARTIFACT_GONE: 404,
  JOB_UNKNOWN: 404,
  // ─── CLI 分发（docs/design/24 §5）：语义与逐个 status 的选择理由见上面枚举处的注释 ───
  INVALID_CLIENT_VERSION: 400,
  UNSUPPORTED_CLIENT_PLATFORM: 400,
  BAD_RELEASE_KEY: 401,
  CLIENT_RELEASE_STORAGE_UNCONFIGURED: 503,
  RELEASE_STORE_EMPTY: 404,
  RELEASE_INCOMPLETE: 409,
  RELEASE_ASSET_CONFLICT: 409,
  RELEASE_CAS_CONFLICT: 409,
  RELEASE_WRONG_STATE: 409,
  // 503 而不是 500：24 §5.3/§10 允许"500/503"两者，选 503 是为了跟"这台 manager 现在
  // 提供不了这个文件"这件事一致——500 会被读成"代码有 bug"，而这里的成因是运维层面的
  // 文件缺失（卷没挂全 / 被单独删过），下一步动作是去修盘，不是去查源码。
  CLIENT_RELEASE_FILE_MISSING: 503,
  RELEASE_DOWNLOAD_BUSY: 429,
  // ─── native 目录产物叶子下载（feature/ios-artifact-pull）───
  ARTIFACT_LEAF_PATH_MISSING: 400,
  ARTIFACT_NOT_A_FILE: 400,
  // 409：跟 ENDPOINT_ROTATION_REQUIRES_CONFIRMATION 同一性质——不是这次请求内容非法，
  // 是这个操作（把 tags 设成空数组）在当前状态下需要调用方显式确认才能继续。
  EMPTY_TAGS_REQUIRES_CONFIRMATION: 409,
  // ─── 远程求助会话（docs/design/36 §7.4）───
  // 401：码抄错了。跟 BAD_BOOTSTRAP 同性质——凭据不对，且**重试同样输入永远不会成功**。
  DEBUG_CODE_INVALID: 401,
  // 410 而不是 404：会话资源曾经存在、现在没了（10 分钟没人用，或已经结束）。用 404 会让
  // "这个码从来就没对过"和"这个码本来是对的、只是过期了"变成同一个响应，而这两件事对
  // 用户是两种动作（重抄 vs 重新发起）。
  DEBUG_CODE_EXPIRED: 410,
  // 409：码是对的，但会话已经被别人绑定了——不是"这次请求非法"，是"当前状态下不能继续"。
  DEBUG_SESSION_TAKEN: 409,
  // 409：sid 撞了库里已有的行（活跃的或**已结束但行还在的**）。与上面那个同码不同码（字面）：
  // 调用方按 `code` 分派时不会混，而"都是 409"在 HTTP 语义上也一致（当前状态下不能继续）。
  //
  // 🔴 **"两个 409 靠 `code` 区分"成立有一个前提：这条路径上读得到响应体。**
  // （2026-09-16 qa 复核时提的，值得写下来：）sid 冲突只出现在 `POST /v1/debug/sessions`
  // 上——那是**普通 HTTP 请求，body 在**。而 `GET …/join` 那条路径上，**WS 升级被拒时
  // 只剩状态码、body 被 `@hono/node-server` 丢掉**（`routes/debug-sessions.ts` 文件头写了
  // 这件事，那里靠"状态码与错误码一一对应"扛着）。
  // ⇒ **哪天有人把 sid 冲突挪到 WS 升级路径上，这个区分会静默失效**：求助方会看到一个
  // 409，而它分不清是"换一个 sid 重发"还是"去问接手的人"——两个动作正好相反。
  // 要挪的话，得先给那条路径一个**不与 SESSION_TAKEN 重叠**的状态码。
  DEBUG_SESSION_ID_TAKEN: 409,
  // 423 Locked：与 SESSION_TAKEN 分开，因为**下一步完全不同**（那个去问"谁在用"，这个要
  // 先确认码是不是外泄了）。错 5 次 verifier 之后锁定并结束会话（§7.5）。
  DEBUG_SESSION_LOCKED: 423,
  // 400：请求体里的 ttlSeconds 越界（5 分钟 ~ 24 小时）。**刻意不静默截断**——§六明写
  // "超出范围返回错误"，因为静默截断会让调用方以为自己要的那件事发生了。
  DEBUG_TTL_OUT_OF_RANGE: 400,
  // 429：限流（并发会话 3、创建 20/小时、join 30/分钟、单会话命令 120/分钟…见 §7.5）。
  DEBUG_RATE_LIMITED: 429,
}

// 可重试性：507 DISK_FULL 与 413 TOO_LARGE 是历史接缝 C3（testing/01 §3.1），
// 语义完全不同——前者可重试（换 runner / 等回收），后者不可重试（重传同样超限）。
//
// 🔴 **唯一标准（2026-08-28 team-lead 裁决，动表前先读这段）**：
//   `retryable: true` ⟺ **稍后重发完全相同的请求会成功**。
//   "换个新凭证 / 先做另一步再来"**不算**——那是不同的输入，归 `false`。
//   这条与 `ExitCode::NotReady(4)` 的定义（crates/forge-client/src/cli/mod.rs +
//   docs/client/04 退出码表）是**同一句话**——改任何一边都必须同时改另一边。
//
//   【为什么必须写死】仓库里曾同时存在两套矛盾的定义：本文件 D 档注释用宽标准
//   （"可恢复"就算 true——重新申请 challenge 也算），而 CLI 的 LEASE_EXPIRED 判定用严标准
//   （"重发同一请求才会成功"才算）——两件事结构完全相同（凭证死了去换一个新的），却被
//   判反了。生产方（这张表）必须跟消费方（退出码 4 的定义）对齐，否则又是一次 §㉞。
//
// 【2026-08-28 起全集】这张表曾是 `Partial`（只登记 17/59 个码），未登记的码 fixture 里
// 没有 retryable 字段、"忘了登记"不会有任何东西会响——WORKSPACE_RESERVED/LOCKED、
// ALREADY_RESERVED、NEED_OBJECTS 这四个已知可重试的 runner 码就是这么漏掉的：登记表
// 写在 manager 码旁边，加 runner 码的人根本不路过它（§㊹ 在同一个文件里的复现）。
// 现在用 `satisfies Record<ErrorCode, boolean>` 补成全集：新增错误码而不在这里登记，
// **编译失败**（§㊽ 的既有惯用法，CLAUDE.md 已把 satisfies 列为"会响"的正面例子）——
// 它不要求人路过，编译器会把人拽过去。
//
// 【存疑码默认 false 的理由】判错两个方向的危害不对称：该 false 却标 true ⇒ 调用方对
// 一个永远不会成功的东西反复重试，重试循环长得像"慢"不像"坏"，可能很久都发现不了；
// 该 true 却标 false ⇒ 有人手动重试一次成功就露馅。所以拿不准的一律先 false + TODO，
// 翻牌要写理由（第二步裁定，team-lead 记 TODO 另行排期）。
export const ERROR_RETRYABLE: Partial<Record<ErrorCode, boolean>> = {
  // 四个 503 都不是请求内容错误：NO_RUNNER 等 runner 上线，RUNNER_PROTOCOL_INCOMPATIBLE
  // 等 runner 升级/修复协议，RUNNER_CAPABILITY_UNSUPPORTED 等带该能力的 runner 上线/启用，
  // RUNNER_TAG_UNSATISFIED（docs/design/26 准则 3）等有人给某台机器配上所需 tag。
  NO_RUNNER: true,
  RUNNER_PROTOCOL_INCOMPATIBLE: true,
  RUNNER_CAPABILITY_UNSUPPORTED: true,
  CLIENT_EXECUTION_PLAN_UNSUPPORTED: false,
  JOB_SPEC_INVALID: false,
  RUNNER_TAG_UNSATISFIED: true,
  NO_COMPATIBLE_NATIVE_RUNNER: true,
  // 按本表唯一标准（`true` ⟺ 稍后重发**完全相同**的请求会成功）：
  // 指定的机器不存在 → 必须改输入（换 --runner 或去掉它），是**不同的请求** → false；
  // 指定的机器在但离线/环境不达标 → 机器恢复或补装工具链后，同一个请求原样重发就会成功
  // → true（与 NO_COMPATIBLE_NATIVE_RUNNER 同理）。
  NATIVE_RUNNER_PIN_NOT_FOUND: false,
  NATIVE_RUNNER_PIN_UNAVAILABLE: true,
  DISK_FULL: true,
  TOO_LARGE: false,
  // D 档，2026-08-28 按上方唯一标准拆开（原来一句话把两类不同的东西并列在一起——
  // "重新申请 challenge"和"等地址重报"——标准滑动就发生在那个并列里）：
  // 下面三个是"**等一会儿，什么都不用做，重发同一个请求就成功**"（runner 重新上报
  // 地址 / 重新发布 capability / 重新发布 key 之后，同样的绑定/验证请求会通过）→ true；
  // CHALLENGE_* 三个不在这里——见下方"凭证已死"组 → false。
  RUNNER_ENDPOINT_STALE: true,
  RUNNER_CAPABILITY_UNAVAILABLE: true,
  RUNNER_CAPABILITY_INCOMPATIBLE: true,
  CAPABILITY_KEY_UNAVAILABLE: true,
  // 报告上传：超限不可重试（同一份包重传照样超限，客户端要先截断）；容量到顶可重试
  // （manager 侧清理/扩盘后就能收，跟 DISK_FULL 同性质）；未配置也算可重试——运维配好
  // FORGE_REPORTS_DIR 重启 manager 之后同一份包就能传上来，不需要客户端改任何东西。
  REPORT_TOO_LARGE: false,
  REPORT_STORAGE_FULL: true,
  REPORT_STORAGE_UNCONFIGURED: true,
  // Reports 同步清理：过期/已消耗都要求"重新取快照"（不同的输入），短语输错要求改输入，
  // 单份删除失败的原因（EACCES/IO）不会因重发同一请求自愈——四条都不可重试。
  CLEANUP_PREVIEW_EXPIRED: false,
  CLEANUP_PREVIEW_CONSUMED: false,
  CLEANUP_PHRASE_MISMATCH: false,
  REPORT_DELETE_FAILED: false,
  // 日志翻查：还没开始执行 → 等构建真正跑起来再试就有了（可重试）；开始执行前就终态 /
  // 跑过但日志已被清理 → 日志永远不会再出现（不可重试）。§㉞「能不能重试在 raw / SSE /
  // UI 各条路径上必须一致」——这张表是 raw 路径的机器可读答案，SSE 侧靠事件名区分
  // （notStartedYet 不闭流可自愈，neverRan/logsGone 是终态），UI 侧靠文案，三者同源。
  LOGS_NOT_STARTED: true,
  LOGS_NEVER_PRODUCED: false,
  LOGS_GONE: false,
  // 有 runner 挂着 = 删了会打挂它的地址上报（08 §1.3）；先迁走/升级再删，重发同一 DELETE
  // 不会自己变好——除非 runner 全下线。确定性拒绝。
  RELAY_IN_USE: false,
  // 别名分组（08 方案①c）：两个码都按上表唯一标准判——不改配置，重发同一个请求永远
  // 还是超限，都不可重试。RUNNER_ENDPOINT_RELAY_LIMIT_EXCEEDED 虽然 HTTP status 是 503
  // （跟一批可重试的 503 同 status），但触发它的原因不是"runner/manager 暂时不可用"，
  // 是配置本身超限——运维去 /api/relays 拆分分组之前，同一个请求会一直失败。
  RUNNER_ENDPOINT_RELAY_LIMIT_EXCEEDED: false,
  RELAY_GROUP_TOO_LARGE: false,
  // 同一 id 重放但内容不同：重发同一请求（同样的 id + 内容）正是幂等场景，会成功；但
  // 当前这份请求与已落库内容冲突，重发它永远不会成功——要么是 client 用错 id，要么是
  // 伪造，修复动作是换 id/改内容（不同的输入）。确定性拒绝。
  OBSERVATION_CONFLICT: false,
  // 归档被非终态 job/native_job 挡住：重发同一个 PATCH 请求不会自己变好——要么等它们自然
  // 跑到终态，要么操作者先手动取消，两者都是"不同的输入/不同的时机"，不是"稍后原样重发就
  // 成功"，跟 ALREADY_TERMINAL/WRONG_STATE 同一唯一标准，确定性拒绝。
  PROJECT_HAS_ACTIVE_JOBS: false,

  // ─── 2026-08-28 补全集：runner 侧四个已知暂时性码 ───
  // cli/mod.rs「⚠️ 范围限定」早已裁定（占用竞态 ≤10s 自然解除 / 文档要求退避重试 /
  // 有"第二次重试会成功"的测试锁定），这里只是把已写的决策登记进协议——不是新判断。
  WORKSPACE_RESERVED: true,
  WORKSPACE_LOCKED: true,
  ALREADY_RESERVED: true,
  NEED_OBJECTS: true,
  // ─── 2026-08-28 补全集：#54 早已写明的两种代理失败 ───
  // manager 代理日志/产物时对这两种失败的语义就是"等 runner 上线 / 这次请求失败可以
  // 重试"（Web UI 的提示文案与 routes/api-jobs.ts 的具名事件都这么写），登记进协议。
  RUNNER_UNREACHABLE: true,
  RUNNER_REQUEST_FAILED: true,

  // ─── 凭证已死类（2026-08-28 从 true 翻成 false，team-lead 裁决按唯一标准）───
  // CHALLENGE 三兄弟与 LEASE_EXPIRED 同构：本次会话的凭证死了，**去申请一个新的再来**
  // ——那是不同的输入。它们既不是"用法错误"，也不是"稍后同样输入会成功"——当前
  // Usage(2)/NotReady(4) 两档里**没有精确对应**，暂归 false 的唯一理由是：**它们绝不能
  // 被自动重试**（自动重试一个死凭证 = 无限循环，且重试循环长得像"慢"不像"坏"）。
  // ⚠️ 翻牌回 true 前先回答：自动重试挂上退出码 4 之后，一个过期的 challenge 会不会
  // 让它原地转死？CLI 侧（cli/exit_codes.rs）这三个码已同步移入 Usage 臂。
  CHALLENGE_EXPIRED: false,
  CHALLENGE_CONSUMED: false,
  CHALLENGE_NOT_FOUND: false,

  // ─── 2026-08-28 补全集：显然不可重试（重发同一个请求永远不会再成功）───
  BAD_BOOTSTRAP: false,
  POLICY_COMMAND: false,
  POLICY_IMAGE: false,
  POLICY_DOCKER_ARGS: false,
  NATIVE_TARGET_FORBIDDEN: false,
  NATIVE_SIGNING_SCOPE_REQUIRED: false,
  STALE_RUNNER_EPOCH: false,
  NATIVE_PROTOCOL_INCOMPATIBLE: false,
  JOB_NOT_FOUND: false,
  // 租约过期后重发同一请求永远不会再成功——正确下一步是**重新提交一次构建**（新
  // jobId、新租约），跟可重试的"同一个请求稍后再发"不是一类。CLI 侧有显式测试钉住
  // （forge-client cli/exit_codes.rs lease_expired_stays_usage_despite_looking_recoverable）。
  LEASE_EXPIRED: false,
  RESERVATION_REQUIRED: false,
  RESERVATION_MISMATCH: false,
  BAD_JOB_SECRET: false,
  WRONG_RUNNER: false,
  ALREADY_TERMINAL: false,
  BAD_TOKEN: false,
  ROLE_FORBIDDEN: false,
  NOT_FOUND: false,
  NOT_UNCERTAIN: false,
  INVALID_BODY: false,
  ENDPOINT_ALREADY_BOUND: false,
  ENDPOINT_MISMATCH: false,
  ENDPOINT_ROTATION_REQUIRES_CONFIRMATION: false,
  OPERATION_FORBIDDEN: false,
  INVALID_RELAY_URL: false,
  SYNC_RULES_HASH_MISMATCH: false,
  RULES_MISMATCH: false,
  VERSION_MISMATCH: false,
  VERSION_MOVED: false,
  // 恢复动作是"降级全量 tar"（docs/runner/02）= 不同的请求；且 worktree.rs 报错前已经
  // 用 --force 重试过一轮——同一请求的第二次机会已经用掉了（2026-08-28 复核供的判据）
  CHECKOUT_CONFLICT: false,
  // 远端 workspace 已有非 git 管理树（含构建产物），GitBase 不适用。重试同一请求
  // 必然同样不适用（内容树状态不会因重试改变），恢复动作是走正常 manifest reconciliation。
  NON_GIT_WORKSPACE: false,
  // 以下四个原列"存疑"，复核撤回（"把'我不确定'当成了'这需要判断'"）——显然 false：
  // 密码学证明校验不过，同样的字节重发必然同样不过
  ENDPOINT_PROOF_INVALID: false,
  // 解除占用需要人去删/改名，不是等时间
  NAME_TAKEN: false,
  // 同样的字节重传必然同样不符
  HASH_MISMATCH: false,
  // bundle 字节本身不合法，重传同样的字节不会变合法
  BUNDLE_INVALID: false,
  ARTIFACT_GONE: false,
  // 两者都是"重发完全相同的请求必然同样失败"（判据见本表上方 team-lead 2026-08-28 裁定的唯一标准）：
  // 少带参数要补参数，问的是目录要改问它的叶子。
  ARTIFACT_LEAF_PATH_MISSING: false,
  ARTIFACT_NOT_A_FILE: false,

  // ─── 2026-08-28 补全集：存疑码，先按不对称原则默认 false，翻牌需写理由 ───
  // （原列的 5 个"存疑"经复核撤回——那是把"我不确定"当成了"这需要判断"：ENDPOINT_
  // PROOF_INVALID / NAME_TAKEN / HASH_MISMATCH / BUNDLE_INVALID 都是显然 false，判据
  // 已写进上方"显然不可重试"组；CHALLENGE_NOT_FOUND 归入"凭证已死"组。剩下的才是
  // 真需要裁定的。）
  // TODO 待裁定：状态竞态时可能"稍后状态推进了再发就成功"，但大多数用法是确定性的前置不符
  WRONG_STATE: false,
  // TODO 待裁定：并发绑定窗口内可能自愈，但正常语义是要先完成绑定流程，不是重发同一个请求
  ENDPOINT_NOT_BOUND: false,
  // TODO 待裁定：并发初始化窗口内可能自愈，同上——"等 init 完成"与"重发同一请求"的边界待裁定
  NO_WORKSPACE: false,
  // ⚠️ 这个码**本身有歧义**：它的含义恰好是"还没开始 / 已清理 / 落盘密钥失败"三件事的
  // 混合（2026-08-28 刚在 manager 侧拆成三支）。**不要把这个 false 当权威**——消费方
  // 必须叠加 startedAt（到底真的开始过没有）才能翻译，见 manager/src/lib/log-proxy.ts
  // 的 classifyLogsAbsence 三支判定；manager 自己的 raw 下载路径也不再透传这个码
  // （翻译成 LOGS_NOT_STARTED / LOGS_NEVER_PRODUCED / LOGS_GONE）。
  JOB_UNKNOWN: false,
  // ─── CLI 分发（docs/design/24 §5）───
  // 一律按表头那句唯一标准判：**稍后重发完全相同的请求会成功吗**。会=true，需要改输入/
  // 需要人来修=false。这一族的 false 特别容易顺手写成 true（"再等等不就好了"），
  // 逐条给理由。
  INVALID_CLIENT_VERSION: false, // 版本号本身不合法，重发同一个不合法值永远不合法
  UNSUPPORTED_CLIENT_PLATFORM: false, // 同上：CI 没出这个架构，不是等一会儿就有
  BAD_RELEASE_KEY: false, // 凭据不对，要换凭据（不同的输入）
  // 运维配好 FORGE_CLIENT_RELEASES_DIR 重启之后，同一个请求原样重发就会成功，
  // 客户端不需要改任何东西 → 与 REPORT_STORAGE_UNCONFIGURED 同一个判法（那条也是 true）。
  CLIENT_RELEASE_STORAGE_UNCONFIGURED: true,
  // 还没有 published 版本；等有人 activate 之后同一个 GET 就会返回内容 → true。
  RELEASE_STORE_EMPTY: true,
  // uploading 的版本被 finalize 之后，同一个精确下载请求就会成功 → true。
  RELEASE_INCOMPLETE: true,
  // 字节不匹配：重传同一份错误字节永远失败，要传对的那一份（不同的输入）→ false。
  RELEASE_ASSET_CONFLICT: false,
  // CAS 失败：expectedCurrentVersion 是这次请求的一部分，重发它还是那个旧值 → false，
  // 正确动作是重新读一次 latest 再带新的期望值（不同的输入）。
  RELEASE_CAS_CONFLICT: false,
  RELEASE_WRONG_STATE: false, // 要换一条转换（restore 而不是 activate），不是重发
  // 磁盘上那个文件不在，重发一百次它也不会在——要么重新跑一次 CI 上传、要么人工恢复文件，
  // 两者都不是"稍后原样重发"。🔴 这条**绝不能写成 true**：写成 true 等于给客户端发了一张
  // "遇到存储损坏就自动重试到成功为止"的许可证，而它永远不会成功（§5.3 要的就是别糊弄）。
  CLIENT_RELEASE_FILE_MISSING: false,
  // 并发到顶是纯暂时性背压，等 Retry-After 之后原样重发会成功 → true。
  RELEASE_DOWNLOAD_BUSY: true,
  // 原样重发同一个请求（不带 confirmEmptyTags）永远还是这个结果——需要的是一个不同的
  // 请求（加确认字段，或改成非空值），跟 ENDPOINT_ROTATION_REQUIRES_CONFIRMATION
  // 同一判法 → false。
  EMPTY_TAGS_REQUIRES_CONFIRMATION: false,
  // ─── 远程求助会话（docs/design/36 §7.4）───
  // 前五个全是 false：码抄错了、码过期了、会话被占了、会话锁了、时长越界——原样重发
  // 同一个请求都不会改变结果，需要的是**不同的输入或不同的动作**（重抄、重新发起、
  // 去问一句、改时长），不是"等一会儿再试"。
  //
  // ⚠️ 这一格是本组里唯一需要逐条给理由的地方：DEBUG_CODE_INVALID 尤其容易被人顺手写成
  // true（"抄错了再抄一遍不就好了"）——但那不是"重试"，是"换一个输入"。按本文件的判据
  // （retryable 说的是"同样输入重发会不会成功"），它是 false。
  DEBUG_CODE_INVALID: false,
  DEBUG_CODE_EXPIRED: false,
  DEBUG_SESSION_TAKEN: false,
  // 同上：**换一个 sid 重发**不是"重试"（那是一个不同的输入），而原样重发同一个 sid
  // 永远不会成功（§5.1 订正后 sid 由 client 生成、撞了就是撞了）。
  // ⚠️ 所以它**不是** true：true 的含义是"客户端可以自动重发同一个请求"，而那会把一个
  // 本地就能换输入解决的事，变成一段徒劳的退避重试（最后还是失败）。
  DEBUG_SESSION_ID_TAKEN: false,
  DEBUG_SESSION_LOCKED: false,
  DEBUG_TTL_OUT_OF_RANGE: false,
  // 唯一一个 true：纯暂时性背压（并发会话到顶 / 频率到顶），等一会儿原样重发会成功。
  // 它单独决定 client 侧归 NotReady(4) 而不是 Usage(2)（见 exit_codes.rs）。
  DEBUG_RATE_LIMITED: true,
} satisfies Record<ErrorCode, boolean>

// 统一错误响应形态（docs/manager/02-API设计.md 总则）
export const errorResponse = z.object({
  error: z.string(),
  code: errorCode,
})
export type ErrorResponse = z.infer<typeof errorResponse>

// fixture 专用外壳：把 HTTP status 和响应体绑在一起断言，
// 这样契约测试能同时验证「code 存在」与「status 与 code 绑定正确」。
export const errorFixture = z.object({
  httpStatus: z.number().int().min(400).max(599),
  body: errorResponse,
  retryable: z.boolean().optional(),
})
