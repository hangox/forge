//! 全协议错误码 → 退出码的默认映射表（2026-08-28，team-lead 批准的 A+B）。
//!
//! 【为什么需要这张表】manager 的 HTTP 错误 envelope 只有 `{error, code}`，不带协议的
//! `retryable` 标志——CLI 运行时读不到"这个码可不可以重试"，此前全靠各命令手写
//! 「`Err(rejected)` 一律 Usage(2)」的一刀切。一刀切的后果：`LOGS_NOT_STARTED`（协议
//! retryable: true，稍后同样的输入重试会成功）被渲染成「✕ 拉取构建日志被拒绝」+ 硬失败
//! 退出码——§㉞ 第三条路径（CLI）上重演的"说了但说错了"。
//!
//! 【为什么是编译期穷举，不是运行时查表】枚举 `ErrorFixtureBodyCode` 由 forge-proto 的
//! build.rs 从 `schema/ErrorFixture.json`（协议单一真相源的生成物）用 typify 现场生成，
//! 含全部错误码。下面这个 match **刻意不写 `_` 通配臂**：协议新增错误码 → schema 重新
//! 生成（cargo build 自动）→ 枚举多一个变体 → 这里 non-exhaustive **编译失败**。
//! "新增码忘了做退出码决策"因此变成编译期错误（§㊽ 的判据：比测试变红更早、更硬，
//! 连跑测试都不用）——下一个加错误码的人不需要知道这条纪律也会被拦住。
//!
//! ⚠️ 【固定动作，2026-08-30 二次踩坑后补】这道防线是**编译期**的，所以"只跑 manager 侧
//! `npm test`"永远触发不了它——必须跑 `cargo check -p forge-client`（或 `--workspace`）。
//! schema 是跨语言单一真相源，动 `schema/errors.ts`（或任何 `schema/` 下的枚举）会同时改
//! TS 和 Rust 两侧，而 manager 测试只覆盖一半。RELAY_IN_USE（33544f2）和本文件 4 个
//! cleanup 码两次都栽在"只跑 npm test 没跑 cargo"上——**门禁判据：动 schema 枚举 ⇒
//! cargo check 必跑，缺一不可。**
//!
//! 【"默认"的含义】这是**全协议级的默认表**：某个命令对特定码想要不同行为，可以在自己
//! 的分支里覆写（`forge logs` 对 LOGS_NOT_STARTED 的中性提示就是这么做的）；默认表保证
//! 的是"没有显式决策的码不会静默落进某个语义"。

use crate::api::Rejected;
use forge_proto::generated::error_fixture::ErrorFixtureBodyCode;

use super::ExitCode;

/// 协议错误码 → 默认退出码。**穷举、无 `_` 通配臂**——见模块头注释。
pub fn default_exit_code_for(code: ErrorFixtureBodyCode) -> ExitCode {
    match code {
        // ── NotReady(4)：暂时性——稍后用同样的输入重试会成功 ──
        //
        // 与协议 ERROR_RETRYABLE（manager/schema/errors.ts，2026-08-28 起全集）逐码同向，
        // 两道防线钉着：fixtures 一致性测试（fixtures/protocol/valid/errors/*.json 每个码
        // 都带 retryable，断言 true ⇒ 本表 NotReady）+ 协议侧 satisfies 编译期穷举（漏登记
        // 直接编译失败）。
        //
        // ⚠️ **"进表"和"进得了表"是两回事（2026-08-28 复核实测）**：`api/mod.rs`
        // `classify_error_response` 的默认判据是 `is_client_error()`——只有 4xx 才成为
        // `Rejected` 进这张表，5xx 一律走 `Err` 冒泡落 Infra(3)。所以下面拆成两臂：
        // 第一臂是**真实路径上真的会给出 NotReady(4)** 的码；第二臂今天到不了这里
        // （映射是为将来按码放宽判据预留的，见各臂注释）。做"统一暂时性拒绝自动重试"
        // 的人**必须看懂这个差别**——把自动重试挂在退出码 4 上时，第二臂的码（包括最该
        // 自动重试的 NO_RUNNER）在当前判据下**永远不会给出 4**，先改判据（TODO 已记：
        // classify_error_response 按 retryable 走而不是按 4xx/5xx 分）再挂重试。

        // 第一臂：真实路径可达——4xx 走默认判据；DISK_FULL(507)/REPORT_STORAGE_*(507/503)
        // 靠 `api/manager.rs::upload_report` 特意放宽过的判据（`4xx || 507 || 503`）进表。
        ErrorFixtureBodyCode::LogsNotStarted
        | ErrorFixtureBodyCode::WorkspaceReserved
        | ErrorFixtureBodyCode::WorkspaceLocked
        | ErrorFixtureBodyCode::AlreadyReserved
        | ErrorFixtureBodyCode::NeedObjects
        | ErrorFixtureBodyCode::DiskFull
        | ErrorFixtureBodyCode::ReportStorageFull
        // 远程求助会话里**唯一**的暂时性码（docs/design/36 §7.4）：纯背压——并发会话到顶
        // 或频率到顶（429）。它与上面几个不同，靠的是**默认 4xx 判据**进来的（不是哪个
        // 调用点特意放宽过），所以滚动发布窗口里旧 client 也会如实拿到 NotReady(4)。
        // 与 `schema/errors.ts` 的 `ERROR_RETRYABLE.DEBUG_RATE_LIMITED = true` 逐条对应；
        // 同一组的另外五个码全部是 false ⇒ 归下面 Usage(2) 那一臂。
        | ErrorFixtureBodyCode::DebugRateLimited
        | ErrorFixtureBodyCode::ReportStorageUnconfigured => ExitCode::NotReady,

        // 第二臂：7 个 503（NO_RUNNER / RUNNER_TAG_UNSATISFIED 等调度拒绝码，自 48 号设计起
        // `api/manager.rs::submit_build` 已对携带明确结构化协议码的 503 放行为 Rejected →
        // NotReady(4)，裸 502/503 反代故障仍落 Infra(3)）+ 2 个 502（manager 代理的
        // RUNNER_UNREACHABLE/RUNNER_REQUEST_FAILED，仍走 5xx→Err→Infra(3)）。
        ErrorFixtureBodyCode::NoRunner
        | ErrorFixtureBodyCode::RunnerProtocolIncompatible
        | ErrorFixtureBodyCode::RunnerCapabilityUnsupported
        // docs/design/26 阶段 1（③，2026-09-06）：有在线 runner，但没有一台同时具备所需
        // tags。与上面 RunnerCapabilityUnsupported 同一重试语义、同一原因——协议
        // retryable: true（manager/schema/errors.ts），因为下一步是"有人在某台机器的
        // runner.toml 里补上 tag、下次心跳生效"，不是"改这次请求的输入"；同一条命令原样
        // 重试，机器配好之后就会成功。§67：找已经做对的那一处照抄，不发明第二种形态。
        | ErrorFixtureBodyCode::RunnerTagUnsatisfied
        // Native v2 的“没有兼容 runner”与 v1 NO_RUNNER 同一重试语义：当前没有同时满足
        // executor/policy/facts 的 native runner，稍后 runner heartbeat/facts 改变后用同一请求可成功。
        | ErrorFixtureBodyCode::NoCompatibleNativeRunner
        // `forge ios --runner <NAME>` 钉了一台**存在但当下用不了**的机器（disabled/心跳超时/
        // 协议不兼容/未上报 facts/环境不支持该 target/catalog 缺该 target 的 wrapper）。
        // 协议 retryable: true——机器恢复或补齐环境后，**同一条命令原样重试就会成功**，
        // 用户不需要改输入。与 NO_COMPATIBLE_NATIVE_RUNNER 同族，同样是 503 ⇒ 同样落在
        // 这条"预留臂"上：当前 `classify_error_response` 只把 4xx 变成 Rejected，503 会走
        // 5xx→Err→Infra(3)，够不着本表。⚠️ 别因为"今天到不了"就把它归 Usage——方向写反了，
        // 将来放宽判据时会把一个可重试的失败渲染成"重试必定再败"。
        | ErrorFixtureBodyCode::NativeRunnerPinUnavailable
        | ErrorFixtureBodyCode::RunnerEndpointStale
        | ErrorFixtureBodyCode::RunnerCapabilityUnavailable
        | ErrorFixtureBodyCode::RunnerCapabilityIncompatible
        | ErrorFixtureBodyCode::CapabilityKeyUnavailable
        | ErrorFixtureBodyCode::RunnerUnreachable
        | ErrorFixtureBodyCode::RunnerRequestFailed => ExitCode::NotReady,

        // ── Usage(2)：确定性否决——同样的输入重试必定再败 ──
        //
        // ⚠️ 这里刻意逐个列出而不是 `_ =>`：见模块头"编译期穷举"。
        // 【凭证已死类】CHALLENGE_* 三个（2026-08-28 从 NotReady 翻过来，team-lead 裁决
        // 按唯一标准："retryable: true ⟺ 稍后重发完全相同的请求会成功"）——challenge
        // 过期/被消费/不存在后，重发同一个绑定请求**永远不会再成功**，正确下一步是申请
        // 一个新的 challenge（不同的输入）。它们与 LEASE_EXPIRED 同构。⚠️ 语义缺口如实
        // 留痕：这类既不是"用法错误"也不是"稍后同样输入会成功"——当前 Usage/NotReady
        // 两档里没有精确对应，暂归 Usage 的唯一理由是**它们绝不能被自动重试**（自动重试
        // 一个死凭证 = 无限循环）。协议侧同步翻牌（schema/errors.ts"凭证已死"组）。
        ErrorFixtureBodyCode::ChallengeExpired
        | ErrorFixtureBodyCode::ChallengeConsumed
        | ErrorFixtureBodyCode::ChallengeNotFound
        | ErrorFixtureBodyCode::BadBootstrap
        | ErrorFixtureBodyCode::PolicyCommand
        | ErrorFixtureBodyCode::PolicyImage
        | ErrorFixtureBodyCode::PolicyDockerArgs
        | ErrorFixtureBodyCode::JobNotFound
        | ErrorFixtureBodyCode::LeaseExpired
        | ErrorFixtureBodyCode::WrongState
        | ErrorFixtureBodyCode::ReservationRequired
        | ErrorFixtureBodyCode::ReservationMismatch
        | ErrorFixtureBodyCode::BadJobSecret
        | ErrorFixtureBodyCode::WrongRunner
        | ErrorFixtureBodyCode::AlreadyTerminal
        | ErrorFixtureBodyCode::NameTaken
        | ErrorFixtureBodyCode::BadToken
        | ErrorFixtureBodyCode::RoleForbidden
        | ErrorFixtureBodyCode::NotFound
        | ErrorFixtureBodyCode::NotUncertain
        | ErrorFixtureBodyCode::InvalidBody
        | ErrorFixtureBodyCode::EndpointNotBound
        | ErrorFixtureBodyCode::EndpointAlreadyBound
        | ErrorFixtureBodyCode::EndpointMismatch
        | ErrorFixtureBodyCode::EndpointRotationRequiresConfirmation
        // runner tags 接管/交还命中空值需要显式确认（EMPTY_TAGS_REQUIRES_CONFIRMATION，
        // 2026-09-09）：跟上面 EndpointRotationRequiresConfirmation 同一性质——不是这次
        // 请求内容非法，是这个操作有歧义/有风险，需要调用方显式确认才能继续；协议侧
        // retryable: false（原样重发同一个请求不带确认字段永远还是这个结果），同归 Usage。
        | ErrorFixtureBodyCode::EmptyTagsRequiresConfirmation
        | ErrorFixtureBodyCode::EndpointProofInvalid
        | ErrorFixtureBodyCode::OperationForbidden
        | ErrorFixtureBodyCode::InvalidRelayUrl
        | ErrorFixtureBodyCode::ReportTooLarge
        | ErrorFixtureBodyCode::LogsNeverProduced
        | ErrorFixtureBodyCode::LogsGone
        | ErrorFixtureBodyCode::SyncRulesHashMismatch
        | ErrorFixtureBodyCode::RulesMismatch
        | ErrorFixtureBodyCode::NoWorkspace
        | ErrorFixtureBodyCode::VersionMismatch
        | ErrorFixtureBodyCode::HashMismatch
        | ErrorFixtureBodyCode::TooLarge
        | ErrorFixtureBodyCode::VersionMoved
        | ErrorFixtureBodyCode::CheckoutConflict
        | ErrorFixtureBodyCode::NonGitWorkspace
        | ErrorFixtureBodyCode::BundleInvalid
        | ErrorFixtureBodyCode::ArtifactGone
        // Native v2 policy/fencing 是本次请求的确定否决：授予正确 signing scope/修正 project
        // policy/runner epoch 后必须创建或重新提交不同的请求，不能对同一 HTTP 请求自动重试。
        | ErrorFixtureBodyCode::NativeTargetForbidden
        | ErrorFixtureBodyCode::NativeSigningScopeRequired
        | ErrorFixtureBodyCode::StaleRunnerEpoch
        | ErrorFixtureBodyCode::NativeProtocolIncompatible
        // `--runner <NAME>` 给的名字不存在，或那个名字属于 docker runner（native 池里没有它）。
        // 404 / retryable: false ⇒ 走默认判据进得了本表，落 Usage：**必须改输入**（换个名字，
        // 或干脆去掉 --runner 让调度器选）。重发同一条命令永远不会成功——这正是 Usage 的定义。
        | ErrorFixtureBodyCode::NativeRunnerPinNotFound
        // Relay 列表热更新（docs/manager/08 §2.3）：DELETE /api/relays 的 fail-closed 防线，
        // "仍有 runner 挂着"是确定性拒绝（不 force 永远 409）——协议 retryable: false。
        // 🔴 2026-08-28 教训实录：加这个码时（33544f2）只跑了 manager 测试没跑
        // forge-client，被本文件的编译期穷举当场抓住（E0004）——**协议加码必须三处同步**：
        // errors.ts + fixtures 重生成 + 本表。这正是这张表存在的意义，机制响了，
        // 只是响的时候我不在旁边。
        // Reports 同步清理（docs/design/19 阶段 1）新增四码，协议 retryable: false：
        //   - CLEANUP_PREVIEW_EXPIRED/CONSUMED/PHRASE_MISMATCH 的共同点：确认 preview 这个
        //     "输入前提"已经失效——过期/已消耗要重新 preview，短语输错要改短语，三者重发
        //     同一个请求（同样的 previewId+短语）永远不会成功，下一步是取新快照/改输入。
        //     归 Usage 与 CHALLENGE_* 三个"凭证已死"码同构（§㊽：绝不能自动重试）。
        //   - REPORT_DELETE_FAILED 单独看：manager 侧删报告文件失败，长得像瞬态（占用/权限
        //     可能稍后解除）。但按"retryable ⟺ 稍后重发完全相同请求会成功"的唯一标准：
        //     EACCES/EIO 不会因重发同一 DELETE 自愈——真正的恢复路径是运维 chmod/解除占用
        //     （不同的输入）。存疑默认 false（§㊽ 不对称原则：false 只会让人手动重试一次
        //     就露馅，true 会让人对着一个永不成功的东西反复重试、长得像"慢"）。与协议侧
        //     schema/errors.ts 同向登记 false。
        | ErrorFixtureBodyCode::CleanupPreviewExpired
        | ErrorFixtureBodyCode::CleanupPreviewConsumed
        | ErrorFixtureBodyCode::CleanupPhraseMismatch
        | ErrorFixtureBodyCode::ReportDeleteFailed
        | ErrorFixtureBodyCode::RelayInUse
        // relay 别名分组（docs/manager/08 方案①c，manager/src/lib/relay-list.ts 的
        // assertRelayGroupConfiguration）：POST/PATCH /api/relays 一次写会让某个 active
        // group 自身超过 MAX_ENDPOINT_RELAY_URLS，或让某台 runner 按其上报地址展开后的
        // union 超限——409 原子拒绝，整个事务已回滚。跟上面 RelayInUse 同一性质：
        // 不改这次的请求体，重发同一个 POST/PATCH 永远还是超限，协议 retryable: false。
        | ErrorFixtureBodyCode::RelayGroupTooLarge
        // 产物拉取观测（docs/design/20 §4.4）：同一 id 重放但内容不同——重发这份请求永远
        // 不会成功（已落库的那份不会因为重发就变），是"换个 id / 修正内容"的确定性拒绝，
        // 不是稍后同输入会成功的暂时性中间态。协议 retryable: false。
        | ErrorFixtureBodyCode::ObservationConflict
        // 项目归档时还有活跃 job（2026-09-04 随「管理页归档项目」一起进协议）。
        //
        // 【为什么归到 Usage，推导过程比结论有用】不是拍脑袋选的，是本表既有约定推出来的：
        //   manager/schema/errors.ts:331   PROJECT_HAS_ACTIVE_JOBS: false   ← ERROR_RETRYABLE
        //   本模块头约定                    retryable:false ⇒ 确定性拒绝 ⇒ Usage(2)
        //                                  （retryable:true ⇒ 暂时性 ⇒ NotReady(4)）
        // 语义上也对得上：等一会儿再发同样的请求不会成功——得先让那些 job 跑完或取消掉，
        // 那是调用方要改变的输入，不是服务端会自愈的中间态。
        //
        // 🔴 【这条分支是被编译器逼出来的，那是设计意图不是障碍】本 match **故意没有 `_`
        // 通配臂**（见模块头）⇒ 协议每新增一个错误码，这里就编译失败，强制有人明确决定它的
        // 退出码。2026-09-04 这次的特别之处是**触发被推迟了**：错误码先进了
        // `manager/schema/errors.ts`，而 `schema/*.json` 生成物滞后几个提交才跟上，
        // 于是编译失败发生在"跑生成"的那个人身上，看起来像是他弄坏的——实际原因在更早那次
        // 提交里，而那次的 diff 里一行都看不到（§㊻：从没执行过的路径第一次执行，
        // 也是那次改动的一部分）。⇒ 补分支必须和重新生成 `schema/` **在同一个 commit**：
        // 提前补，HEAD 的生成物里还没有这个变体 ⇒ 反过来把 HEAD 编译弄红。
        // ── CLI 发布物（design/24）随 2026-09-04 manager 侧新增的一批码 ──────────────
        // 🔴 这 11 个码**不是跟着它们自己的 commit 进来的**：错误码先进了
        // `manager/schema/errors.ts`，`schema/ErrorFixture.json` 的生成物晚几个提交才重生成，
        // 于是本表的编译失败发生在了"跑生成的人"身上——这正是本文件头与
        // `ProjectHasActiveJobs` 那条注释反复记的那个形态（§㊻：从没执行过的路径第一次
        // 执行，也是那次改动的一部分）。**补分支必须和重新生成 schema 同一个 commit**，
        // 这次仍然是分开的，已经反馈给 team-lead。
        //
        // 分类判据不自创：逐码看 `ERROR_RETRYABLE` 里服务端登记的值（false ⇒ 确定性否决
        // ⇒ Usage；true ⇒ 暂时性 ⇒ NotReady），与本表既有约定同向。下面的
        // `registered_retryable_flags_agree_with_the_table` 会对**全部**码断言这条方向，
        // 所以这里哪怕放反一个，测试期就会红，不是靠我读注释读对。
        | ErrorFixtureBodyCode::InvalidClientVersion
        // 版本号本身不合法 / CI 没出这个架构：重发同一个值永远同一个结果（errors.ts 原话）。
        | ErrorFixtureBodyCode::UnsupportedClientPlatform
        // 凭据不对要换凭据（不同输入），不是稍后重发会成功。
        | ErrorFixtureBodyCode::BadReleaseKey
        // 同 version/platform 字节冲突、CAS 失败、状态转换用错端点（要 restore 不是 activate）
        // ——三条都是"换个输入再来"，重试同一请求必定再败。
        | ErrorFixtureBodyCode::ReleaseAssetConflict
        | ErrorFixtureBodyCode::ReleaseCasConflict
        | ErrorFixtureBodyCode::ReleaseWrongState
        // DB 行在、磁盘文件被单独删：这是损坏状态，不是中间态。设计 24 十明确要求"不能拿
        // 另一个版本糊弄过去"，所以也绝不能被当成"等一会儿会好"从而触发自动重试。
        | ErrorFixtureBodyCode::ClientReleaseFileMissing
        // relay 别名分组（docs/manager/08 方案①c）：requireFreshRunnerEndpoint 读路径的
        // fail-closed 兜底——runner 上报地址按 group_key 展开后超过 MAX_ENDPOINT_RELAY_URLS。
        // 503 但归 Usage 而不是上面 NotReady 那条预留臂：触发它的不是"runner/manager 暂时
        // 不可用"，是 relay 分组配置本身超限，协议 retryable: false——不改配置（运维去
        // /api/relays 拆分组），同一个 capability 请求原样重发永远还是这个错。跟
        // ClientReleaseFileMissing 同理：都是 503 里 retryable:false 的先例，不能因为
        // HTTP status 看着像"服务暂不可用"就顺手归进 NotReady。
        | ErrorFixtureBodyCode::RunnerEndpointRelayLimitExceeded
        // 远程求助会话的**确定性否决**码（docs/design/36 §7.4）：配对码抄错了、
        // 配对码过期了、会话被别人绑定了、码错太多次被锁了、时长超出 5 分钟~24 小时。
        // 各码的下一步动作不同（重抄 / 重新发起 / 去问一句 / 确认是否外泄 / 改时长），
        // 但**没有一个是"原样重发会成功"**——这正是它们与上面 NotReady 那一臂的分界，
        // 也与 `schema/errors.ts` 里 `ERROR_RETRYABLE` 那几个 false 逐条对应。
        // （2026-09-16 订正后这一组是**六个**：上面五个 + `DebugSessionIdTaken`，
        //  它是"换一个 sid 重发"——也是换输入，见下面那段。）
        //
        // ⚠️ 别把 `DebugCodeInvalid` 顺手改成 NotReady："抄错了再抄一遍"听起来像重试，
        // 但那是**换一个输入**，不是重发同一个请求——按本表唯一那条标准
        // （retryable ⟺ 稍后重发完全相同的请求会成功），它只能是 Usage。
        //
        // 2026-09-16 补 `DebugSessionIdTaken`（求助方生成的 sid 与库里已有的撞了，§5.1 订正
        // 之后 sid 由 client 生成）。它**同样是"换一个输入"**：client 要做的是本地换一个 sid
        // 重新发（`debug_session::sessions::start` 里那段重试就是在做这件事），而**原样重发
        // 同一个 sid 永远不会成功** ⇒ 按本表标准只能是 Usage(2)。⚠️ 别因为"换一个就能成功"
        // 就把它挪去 NotReady：那会让 `forge` 自己那层退出码告诉脚本"等一会儿重发会成功"，
        // 而脚本重发的还是同一个 sid。它与 `DEBUG_SESSION_TAKEN`（"这次求助被别人接手了"）
        // 共用一个 409 状态码，但下一步完全相反（一个换输入重试、一个去问人）——协议侧
        // 因此给了两个码，见 `manager/schema/errors.ts` 里那条注释。
        | ErrorFixtureBodyCode::DebugCodeInvalid
        | ErrorFixtureBodyCode::DebugCodeExpired
        | ErrorFixtureBodyCode::DebugSessionTaken
        | ErrorFixtureBodyCode::DebugSessionIdTaken
        | ErrorFixtureBodyCode::DebugSessionLocked
        | ErrorFixtureBodyCode::DebugTtlOutOfRange => ExitCode::Usage,

        // 暂时性那一半：等一会儿用同样的输入重发真会成功（存储还没配好、还没发布过任何
        // 版本、另一平台还没传完、下载并发满）⇒ NotReady(4)，与本表"retryable ⇒ NotReady"
        // 的既有约定同向。
        | ErrorFixtureBodyCode::ClientReleaseStorageUnconfigured
        | ErrorFixtureBodyCode::ReleaseStoreEmpty
        | ErrorFixtureBodyCode::ReleaseIncomplete
        | ErrorFixtureBodyCode::ReleaseDownloadBusy => ExitCode::NotReady,

        | ErrorFixtureBodyCode::ProjectHasActiveJobs
        // native 叶子下载端点（GET /v1/jobs/:id/executions/:exe/artifact-leaf）新增的两个码：
        // 都是**调用方的形态错**——少带 `path` 参数、或把一个 dir/symlink 当文件问。同样的输入
        // 重发必然同样失败，要改的是请求本身 ⇒ 与 `JOB_UNKNOWN` 同一组 Usage。
        // ⚠️ 这条分支与 `manager/schema/errors.ts` 的登记、`schema/*.json` 与
        // `fixtures/protocol/valid/errors/*.json` 的重新生成**必须在同一个 commit**（本文件上方
        // 2026-09-04 那段注释写的就是这个坑：错开就会把 HEAD 编译弄红，而且红在"跑生成的人"身上）。
        | ErrorFixtureBodyCode::ArtifactLeafPathMissing
        | ErrorFixtureBodyCode::ArtifactNotAFile
        // 读取计划型任务需要升级客户端；原样重试不会恢复，不能提示等待或重跑构建。
        | ErrorFixtureBodyCode::JobSpecInvalid
        | ErrorFixtureBodyCode::ClientExecutionPlanUnsupported
        | ErrorFixtureBodyCode::JobUnknown => ExitCode::Usage,
    }
}

/// 从 `Rejected`（HTTP 错误 envelope 反序列化的产物）取默认退出码。code 缺失或无法识别
/// （比如新 manager 配旧 CLI，遇到了表里还没有的码）时退回 Usage(2)——跟这张表存在之前
/// 的一刀切行为一致，不破坏穷举性：穷举保证的是"协议里**有**的码必须有决策"。
pub fn exit_code_for_rejected(rejected: &Rejected) -> ExitCode {
    rejected
        .code
        .as_deref()
        .and_then(|code| code.parse::<ErrorFixtureBodyCode>().ok())
        .map_or(ExitCode::Usage, default_exit_code_for)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 协议侧（fixtures 逐码携带的 retryable）与本表必须同向：true ⇒ NotReady（可重试类），
    /// false ⇒ 非 NotReady（确定性类）。这直接把"协议说可重试、CLI 说确定性失败"变成
    /// **测试期错误**——正是这张表要防的那类矛盾（LOGS_NOT_STARTED 曾真实发生过）。
    ///
    /// 2026-08-28 起 ERROR_RETRYABLE 是全集（协议侧 `satisfies Record<ErrorCode, boolean>`
    /// 编译期穷举，漏登记直接编译失败），60 个 fixture 每个都带 retryable——本测试对
    /// **全部**错误码做断言，不再有"未登记 ⇒ 静默跳过"的盲区（那个盲区曾放过四个已知
    /// 可重试的 runner 码整整一轮）。fixture 缺 retryable 字段的会被 `checked` 计数器
    /// 抓住（见函数末尾），不是安静放过。
    #[test]
    fn registered_retryable_flags_agree_with_the_table() {
        let fixtures_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/protocol/valid/errors");
        let entries = std::fs::read_dir(&fixtures_dir)
            .unwrap_or_else(|e| panic!("读不了 {}: {e}（测试必须跑在 forge 仓库内）", fixtures_dir.display()));
        let mut checked = 0;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            // execution-lost.json 是这个目录里唯一手写的文件（job.errorCode 命名空间的例子，
            // 不属于 HTTP {status,code} 命名空间），生成器会跳过它，这里同样跳过。
            if path.file_name().is_some_and(|n| n == "execution-lost.json") {
                continue;
            }
            let raw: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            // 全集之后每个 fixture 都必须带 retryable——缺字段本身就是"协议与 fixtures
            // 不同步"，直接失败，不静默跳过。
            let Some(retryable) = raw.get("retryable").and_then(|v| v.as_bool()) else {
                panic!("{} 缺 retryable 字段——ERROR_RETRYABLE 已是全集，fixture 必须重新生成", path.display());
            };
            let code = raw["body"]["code"].as_str().unwrap();
            let parsed: ErrorFixtureBodyCode = code
                .parse()
                .unwrap_or_else(|_| panic!("{code} 不在生成的枚举里——schema 与 fixtures 不同步"));
            let mapped = default_exit_code_for(parsed);
            if retryable {
                assert_eq!(
                    mapped, ExitCode::NotReady,
                    "协议把 {code} 标成 retryable: true，CLI 却映射成 {mapped:?}（确定性失败）——两边对'能不能重试'的答案相反"
                );
            } else {
                assert_ne!(
                    mapped, ExitCode::NotReady,
                    "协议把 {code} 标成 retryable: false（确定性失败），CLI 却映射成 NotReady（稍后重试会成功）"
                );
            }
            checked += 1;
        }
        // 全集之后 = 全部 73 个错误码（main 66 + native v2 的 7 个：NO_COMPATIBLE_NATIVE_RUNNER /
        // NATIVE_TARGET_FORBIDDEN / NATIVE_SIGNING_SCOPE_REQUIRED / STALE_RUNNER_EPOCH /
        // NATIVE_PROTOCOL_INCOMPATIBLE / NATIVE_RUNNER_PIN_NOT_FOUND /
        // NATIVE_RUNNER_PIN_UNAVAILABLE，两批互斥无重叠）。断言精确数量是为了防止
        // "目录读空了/遍历全跳过，测试安静地变绿"（§㉟ 的变体：什么都没检查和全部通过
        // 长得一样）。协议侧加码后这个数要跟着改——改的时候 fixtures 也会重新生成，恰好在
        // 这里提醒；忘了改这里，计数断言当场红。
        // 2026-09-04：72 → 73（新增 PROJECT_HAS_ACTIVE_JOBS，随「管理页归档项目」进协议）。
        // 2026-09-04（同日第二次）：73 → 84（design/24 的 CLI 发布物一批 11 个码：
        // INVALID_CLIENT_VERSION / UNSUPPORTED_CLIENT_PLATFORM / BAD_RELEASE_KEY /
        // CLIENT_RELEASE_STORAGE_UNCONFIGURED / CLIENT_RELEASE_FILE_MISSING / RELEASE_STORE_EMPTY /
        // RELEASE_INCOMPLETE / RELEASE_ASSET_CONFLICT / RELEASE_CAS_CONFLICT / RELEASE_WRONG_STATE /
        // RELEASE_DOWNLOAD_BUSY）。⚠️ 这批码的**生成物滞后于 errors.ts**，所以红在这里的是
        // 跑生成的人——同一条"三处必须同一个 commit"的教训第二次发生（第一次见
        // ProjectHasActiveJobs 那段注释）。这里只按既有规则改数字，没有动任何断言。
        // 2026-09-04（同日第三次，合并 feature/ios-artifact-pull 时）：84 → 86（另加
        // ARTIFACT_LEAF_PATH_MISSING / ARTIFACT_NOT_A_FILE，native 目录产物叶子下载端点的
        // 两个调用方形态错）。这两批新码互不重叠（release 分发 vs native artifact 下载，
        // 两条完全独立的协议线），fixtures 目录合并后原样各自都在——数字是
        // `ls fixtures/protocol/valid/errors/*.json | wc -l` 实数 87 减掉唯一手写豁免的
        // `execution-lost.json`，不是两个分支数字相加"应该对"的猜测。
        // 2026-09-06/09-07：86 → 89，两条独立改动在 main 上合流：
        //   +1  RUNNER_TAG_UNSATISFIED（docs/design/26 阶段 1 ③：job 声明的 tags 没有一台
        //       在线 runner 同时具备——与 RUNNER_CAPABILITY_UNSUPPORTED 同族但触发条件不同，
        //       是独立的新码，不是既有码改名）
        //   +2  RELAY_GROUP_TOO_LARGE / RUNNER_ENDPOINT_RELAY_LIMIT_EXCEEDED
        //       （relay 别名分组，docs/manager/08 方案①c）
        // 🔴 合并时这个数字【不要靠算术推】：判据是实数
        // 当前实数：92份JSON，91份含retryable，唯一不含的是execution-lost.json。
        // 先前合并时两边各自改了同一行，算术恰好也是89（历史数），但那是交叉验证不是依据——下次两边同时新增
        // 又同时删掉某个码时，算术会给出一个错的答案而这条断言照样绿。
        // ⚠️ 这个计数断言和上面那个"无 `_` 通配臂"的 match 是**同一类守卫的两种形态**：
        // 前者防"遍历读空了、什么都没检查却安静变绿"，后者防"新码没人决定退出码"。
        // 两个都是**新增协议码时故意会红**的，红了就照着改数字/补分支，不要加通配臂或删断言。
        // tasks阶段2：新增 CLIENT_EXECUTION_PLAN_UNSUPPORTED。实数91份JSON，其中90份含retryable，
        // 唯一不含的是execution-lost.json；新码409/retryable=false已在上面的逐项循环核对。
        // 阶段3再新增JOB_SPEC_INVALID：存储快照损坏，需修复数据而不是原样重试。
        // 2026-09-09：91 → 92（新增 EMPTY_TAGS_REQUIRES_CONFIRMATION，runner tags 接管/交还
        // 命中空值需要显式确认——409/retryable=false，见上面 match 里紧挨
        // EndpointRotationRequiresConfirmation 那条分支）。
        // 2026-09-16：92 → 98（远程求助会话一批 6 个码，docs/design/36 §7.4：
        // DEBUG_CODE_INVALID / DEBUG_CODE_EXPIRED / DEBUG_SESSION_TAKEN /
        // DEBUG_SESSION_LOCKED / DEBUG_TTL_OUT_OF_RANGE / DEBUG_RATE_LIMITED）。
        // 其中只有 DEBUG_RATE_LIMITED 是 retryable=true，已在上面的 NotReady 第一臂里
        // 逐项核对；其余 5 个 retryable=false 归 Usage(2)。
        // 2026-09-16（同日第二次）：98 → 99（+DEBUG_SESSION_ID_TAKEN，§5.1 订正后 sid 由
        // client 生成、撞车要有一个自己的码；409/retryable=false ⇒ 同样归 Usage(2)）。
        // **判据仍是实数不是算术**：实测 100 份 JSON、99 份含 retryable，唯一不含的仍是
        // execution-lost.json（`ls fixtures/protocol/valid/errors/*.json | wc -l` = 100，
        //  `grep -L '"retryable"' …` 只列出 execution-lost.json）。
        // 2026-10-24：99 → 100（+NON_GIT_WORKSPACE，方案 C：非 git 管理树 GitBase 不适用）。
        assert_eq!(checked, 100, "fixtures 里带 retryable 的码数量跟预期不符——要么协议侧改了登记忘了重新生成 fixtures，要么这条测试的读取出了问题");
    }

    /// LEASE_EXPIRED 必须落 Usage(2)——**显式钉住，不靠默认**。
    ///
    /// 【理由，写给下一个想改它的人】租约过期跟 NotReady 的语义有一处很容易看混的差别：
    /// NotReady 的判据是"**稍后重发同一个请求**会成功"（job 开始执行了日志就有了、
    /// runner 上线了提交就通了）；而租约过期后**重发同一个请求永远不会再成功**——job 的
    /// 租约是单次构建会话的凭证，过期即作废，正确的下一步是**重新提交一次构建**（新的
    /// jobId、新的租约），不是重试这条请求。所以它是"对这次请求的确定性否决"（Usage），
    /// 尽管"重新提交会成功"这件事听起来有点像"可恢复"。
    ///
    /// 【为什么必须钉】协议侧已把它登记为 `retryable: false`（manager/schema/errors.ts，
    /// 注释里写了同一段理由），但那只是一行声明——有人翻牌成 true 时，唯一的报警点就是
    /// 这条测试（fixtures 一致性测试只检查"协议与 CLI 同向"，两处一起翻它照样绿）。
    /// 它就是在那里响的钉子。
    #[test]
    fn lease_expired_stays_usage_despite_looking_recoverable() {
        let parsed: ErrorFixtureBodyCode = "LEASE_EXPIRED".parse().unwrap();
        assert_eq!(
            default_exit_code_for(parsed),
            ExitCode::Usage,
            "租约过期不是'同一个请求稍后重试会成功'，是'要重新提交一次构建'——NotReady 的语义不适用"
        );
    }

    /// 四个 runner 暂时性码（占用竞态/退避重试语义）必须落 NotReady——2026-08-28 起
    /// 协议侧已登记 true、fixtures 测试已覆盖它们，这条是**双保险**：两处防线漏掉同一
    /// 类错误才真重复（§㊾）——fixtures 测试防"协议改了 CLI 没跟上"，这条防"有人单独
    /// 把 CLI 表里的它们挪回 Usage 而不动协议"（ fixtures 测试同样会抓，但这条给出
    /// 更直指的失败信息）。
    #[test]
    fn unregistered_but_known_transient_codes_map_to_not_ready() {
        for code in ["WORKSPACE_RESERVED", "WORKSPACE_LOCKED", "ALREADY_RESERVED", "NEED_OBJECTS"] {
            let parsed: ErrorFixtureBodyCode = code.parse().unwrap();
            assert_eq!(
                default_exit_code_for(parsed),
                ExitCode::NotReady,
                "{code} 是已知暂时性码（占用竞态/退避重试语义），必须落 NotReady"
            );
        }
    }

    /// `--runner` 钉选的两个码方向相反，必须**分别**钉死——这两个码最容易被合并成
    /// "钉选失败"一档处理，而它们给用户的下一步动作完全不同：
    ///   NOT_FOUND    ⇒ 名字错了/不是 native runner，**要改输入**（Usage，重试必败）
    ///   UNAVAILABLE  ⇒ 机器在、只是当下用不了，**原样重试会成功**（NotReady 语义）
    /// 合并成同一档 = §㉞ 那类"说了但说错了"：让人对着一个只要等一等就好的失败去改命令，
    /// 或者对着一个改都改不好的失败反复重试。
    #[test]
    fn the_two_runner_pinning_codes_point_in_opposite_directions() {
        let not_found: ErrorFixtureBodyCode = "NATIVE_RUNNER_PIN_NOT_FOUND".parse().unwrap();
        assert_eq!(
            default_exit_code_for(not_found),
            ExitCode::Usage,
            "钉了一个不存在的 runner 名字：重发同一条命令永远不会成功，必须改输入"
        );

        let unavailable: ErrorFixtureBodyCode = "NATIVE_RUNNER_PIN_UNAVAILABLE".parse().unwrap();
        assert_eq!(
            default_exit_code_for(unavailable),
            ExitCode::NotReady,
            "钉了一台存在但当下用不了的 runner：机器恢复后同一条命令原样重试会成功，不是确定性否决"
        );

        // 顺带钉死"两者不同"这件事本身——把它们合并成一档的实现过不了这一条。
        assert_ne!(
            default_exit_code_for(not_found),
            default_exit_code_for(unavailable),
            "两个钉选错误码给出的下一步动作不同（改输入 vs 等一等再试），不能映射到同一个退出码"
        );
    }

    /// 表存在之前的一刀切是「无 code / 未知 code ⇒ Usage(2)」，这里保持不变——
    /// 未知码（新 manager 配旧 CLI）没有协议依据做别的决策。
    #[test]
    fn unknown_or_missing_code_falls_back_to_usage() {
        let unknown = Rejected { http_status: Some(400), code: Some("SOME_FUTURE_CODE".to_string()), message: String::new(), retryable: None };
        assert_eq!(exit_code_for_rejected(&unknown), ExitCode::Usage);
        let no_code = Rejected { http_status: Some(400), code: None, message: String::new(), retryable: None };
        assert_eq!(exit_code_for_rejected(&no_code), ExitCode::Usage);
        // 已知确定性码保持 Usage（这条防"表整体接反"的笨实现）。
        let gone = Rejected { http_status: Some(404), code: Some("LOGS_GONE".to_string()), message: String::new(), retryable: None };
        assert_eq!(exit_code_for_rejected(&gone), ExitCode::Usage);
        let not_started = Rejected { http_status: Some(404), code: Some("LOGS_NOT_STARTED".to_string()), message: String::new(), retryable: None };
        assert_eq!(exit_code_for_rejected(&not_started), ExitCode::NotReady);
    }
}
