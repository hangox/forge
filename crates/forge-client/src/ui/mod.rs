//! 本机构建观察台——daemon 内嵌的 UI server（SPEC-local-ui.md P1）。
//!
//! **意图**：让「现在到哪一步 / 还要多久 / 是不是卡住了 / 失败了下一步做什么 / 产物在哪」
//! 这五个问题在本机浏览器里可回答。数据源只有一个：`~/.forge/history/<jobId>/` 三件套
//! （meta.json / events.ndjson / build.log，见 `ide/file_sink.rs`）——UI 不发明任何状态，
//! 它是磁盘事实的只读投影。
//!
//! ## 安全模型（SPEC P1「安全」节，逐条落实）
//!
//! - **只 bind 127.0.0.1，不提供监听 0.0.0.0 的开关**——想让同事看是 manager 管理页的职责。
//! - **Host 头校验**（必须 127.0.0.1 / localhost）——挡 DNS rebinding：恶意页面即使拿到
//!   token 也无法把请求伪装成同源。
//! - **token 来自 `~/.forge/ui.token`（0600，daemon 启动时生成）**；URL 带 `?t=` 首次进入
//!   → 换成 `SameSite=Strict` cookie 并 302 掉查询参数（token 不留在地址栏/历史里）。
//! - **写端点**（rerun / 发起构建 / 发起与结束求助）额外要求 `Sec-Fetch-Site: same-origin`
//!   + 自定义头 `X-Forge-UI`——跨站表单/简单请求带不了自定义头，这两条合起来挡 CSRF。
//!
//!   ⚠️ **2026-09-16 更正**：这里原本写着「重跑…**不接受自由输入**（SPEC 红线：token 泄漏 =
//!   重跑你自己的构建，这个约束靠『没有自由输入』保证）」——**这半已过期**：
//!   ① SPEC 第六节 2026-09-11 已把那条红线的措辞改掉（用户拍板 D6），`POST /api/builds`
//!   接受自由输入，逐条设界在 `start_build`（同源双闸、cwd 必须在 history 里、参数以数组
//!   传递不经 shell、参数个数/长度/NUL 上界）；② 真正的缓解是**同源双闸 + 只 bind 回环 +
//!   Host 校验**这三条，不是"没有自由输入"（那条理由本身被判定为错，见 SPEC 第六节那段）。
//!   ⇒ 这条注释此前是**两处互相矛盾的说法里唯一还活着的那份**，按 §㊹ 改这里而不是补一条更正。
//!
//!   🔴 而**求助会话**把这件事推得更远一步：那四个端点开的不是"某条构建"，是
//!   **"以这台机器的用户身份执行任意命令"**。所以它除了同源双闸，还有一条自己的信任模型
//!   （配对码 + 按连接派生密钥，manager 看不到内容）——见 `debug_session` 模块头。
//!
//! ## SSE 续传
//!
//! `/api/jobs/:id/events` 每条消息的 SSE id = 信封的 `localSeq`（文件内单调行号，见
//! file_sink 模块头）；浏览器 EventSource 断线重连自动带 `Last-Event-ID`，服务端跳过
//! `localSeq <= last` 的行——从行号（不是字节偏移）续，天然跨 promote 改名。
//! `/api/jobs/:id/log` 的 SSE id = 字节偏移（日志是流不是行号，按偏移续）。
//!
//! ## 前端资源（2026-09-11 工程化改造）
//!
//! 页面本体从「一个 1235 行的单文件 `index.html`（`include_str!` 进二进制）」改成
//! **`crates/forge-client/ui-app/`** 下的正规前端工程（React 19 + Vite + TypeScript +
//! Tailwind v4）。构建产物 `ui-app/dist/` 由 `rust-embed` 在**编译期**嵌入——交付形态不变：
//! 单文件二进制、运行时零外部文件。
//!
//! 🔴 **构建顺序是两步，不是一个**（本轮刻意不自动化进 build.rs / CI 的构建步骤，
//! 只加了校验它的 CI job `test-client-ui`，见 .gitlab-ci.yml）：
//! ```text
//! cd crates/forge-client/ui-app && npm install && npm run build   # 产出 dist/
//! cargo build -p forge-client                                     # 嵌入 dist/
//! ```
//! `ui-app/dist/` **入库**（理由与新鲜度闸门见 .gitignore 那条）；缺失时 rust-embed 会
//! **编译失败**（而不是运行时给一个空页面）——这是有意的：失败必须发生在编译期，且必须响。
//! 完整说明见 `crates/forge-client/ui-app/README.md`。
//!
//! Vite 会额外产出 `/assets/index-<hash>.{js,css}`，由本模块的 `spa_fallback` 从同一份
//! 嵌入表里查表提供（**没有新增路由**——那两文件不是路由表的一部分，见该函数的注释）。
//!
//! 开发期仍可用 `FORGE_UI_DIR` 指向 dist 目录，从磁盘读、免去每改一行等重编译。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use anyhow::{Context as _, Result};
use axum::extract::{Path as AxumPath, Query as AxumQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::body::Bytes;
use axum::{Json, Router};
use futures_util::stream::Stream;
use serde_json::Value;

use crate::api::ManagerClient;
use crate::clientlog::INVOCATION_ID_ENV;
use crate::config::ProjectConfig;
use crate::config::forge_home;
use crate::ide::events::JobStatus;
// 排障（设计稿 §11）用的共享层：诊断本体（CLI `forge debug network` 与这里共用一份）、
// 自检的行渲染、以及上报的打包/发送编排（与 CLI `forge report` 共用一份）。
use crate::network::diagnostics::{diagnose_current_project, render_diagnosis};

// 「管理构建历史」MVP v1：隐藏（prefs.json）+ 单条删除/回收站/撤销——见该模块头的完整设计意图。
// `pub(crate)`：`ide::file_sink` 要引用 `TRASH_DIR_NAME` 才能在扫描历史目录时跳过回收站
// （否则「历史占用」「清理日志正文」会把回收站也当成正常记录处理）。
pub(crate) mod history_manage;

/// APK 一键安装：设备列表 + `adb install` + 可选 Debug 启动（`adb shell am start -D`）。
/// 见该模块头的完整设计意图。
mod adb_install;
/// 安装参数记忆（`ui/install-prefs.json`）——与 `history_manage::Prefs` 刻意分开的独立文件，
/// 见该模块头。
mod install_prefs;

const DEFAULT_PORT: u16 = 7998;
/// 端口被占用则顺延的尝试次数（7998..8017）。
const PORT_SCAN_TRIES: u16 = 20;
const COOKIE_NAME: &str = "forge_ui_token";
const TOKEN_FILE: &str = "ui.token";
const UI_JSON_FILE: &str = "ui.json";
const EVENTS_FILE: &str = "events.ndjson";
const BUILD_LOG_FILE: &str = "build.log";
const META_FILE: &str = "meta.json";
/// 同步清单文件名：**从 `file_sink` 引**（写方在那儿，两处各写一遍字符串迟早分叉）。
const SYNC_FILES_FILE: &str = crate::ide::file_sink::SYNC_FILES_FILE;
const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(400);
/// 单次轮询最多读入的字节数（用户实测：/events 全量首包 12~25s——一次性 read_to_end
/// 整个 events.ndjson 会把 worker 线程钉住）。分块读 + 块间 yield，首包 = 第一个 CHUNK。
const READ_CHUNK_BYTES: u64 = 256 * 1024;
/// 等子进程落出 `history/pending/<runId>/meta.json` 的上界（[`spawn_forge`]）。
/// 实测正常路径是**几十毫秒**（子进程要先把 clap 解析、clientlog 起来才走到落盘），这个数字
/// 是"慢机器/冷启动"的余量，不是期望耗时——把等待做短、把超时的语义说清楚比调大它重要。
const SPAWN_PENDING_WAIT: std::time::Duration = std::time::Duration::from_millis(2000);
/// `cancel` / `attach` 打到**已终态**目标时用的窗口（比上面那个长得多）。
///
/// **为什么分档**（dev-web-shell 真机实测 2.10s vs 2s 窗口 + reviewer-rust 复核源码，
/// 2026-09-12）：`cli/attach.rs::finish_terminal` 的 `Succeeded`/`Failed` 两档会先做一次
/// **manager 代理的历史日志回放**（`replay_history_logs`），子进程因此要 **2.10s** 才以退出码 1
/// 退出——**只比 2s 窗口多 100ms**。⇒ 同一个用户动作会**稳定地随机**表现成两种：
/// 拿到 200（"已发起"，而这条构建本来就是终态、之后不会变 ⇒ 用户什么都没学到）
/// 或拿到 409 + `exitCode:1` + 原因。两者都是设计行为，但表现不一致 ⇒ 用户困惑。
///
/// **分档的依据是"这次操作还有没有后续"**：
/// - 目标**已终态** ⇒ 这次只是**收尾/回放**，用时**秒级且有界**（构建早结束了）⇒ 等得起，
///   给长窗口是为了把**真结果**拿到手，而不是掷一次骰子；
/// - 目标**仍在跑** ⇒ **不能等**（可能几十分钟）⇒ 保持短窗口，此时 200 的含义"已发起"是准确的
///   （界面本来就轮询到终态）。
///
/// ⚠️ 长窗口**不是无界等待**：15s 是上界，防"子进程卡在网络上把 daemon 的请求挂死"。
/// 正常路径下这两档都在 `try_wait` 拿到退出码时就跳出循环，不会真的等满。
const SPAWN_PENDING_WAIT_FINISHED_TARGET: std::time::Duration = std::time::Duration::from_secs(15);

/// `meta.status` 是不是终态（决定上一条用哪个窗口）。
///
/// ⚠️ 本文件里引用纪律条目一律写成 `CLAUDE.md §NNN`：**`docs/testing/09` 里 §107 以上的号
/// 全是"对 CLAUDE.md 的引用"，而 §106/§109/§110 在两份文件里指【不同的条目】**
/// （§106：CLAUDE.md 是"真实但不适用的证据"、09 是"我给出的判据本身可能是坏的"）。
/// 裸写 §NNN 时，读者按自己手上那份去找，会**解析成功但读到另一条**——两边都自洽、没人察觉
/// （2026-09-12 实测过一次真事故）。⇒ 跨文件引用带文件名，是这个仓库当天定下的口径。
///
/// 走 [`JobStatus`] 的 **serde 反序列化 + 穷尽 `match`**，不是自己维护一张字符串表：
/// 协议将来加一个终态变体时，`match` 会**当场编译失败**，逼人把它分类
/// （CLAUDE.md §110：能用类型拦住就别扫字面量）。自己写 `["succeeded","failed",…]` 那种表，
/// 加了新变体只会**静默**把它当成"还在跑"——而那个错的代价是"回一个语义不对的 200"，不响亮。
///
/// ⚠️ 解析不出来（老记录里的字面量 / 将来新增、还没同步到这里的值）⇒ 按**"还在跑"**处理：
/// 那一边最坏是"多等 2 秒就回已发起"（保守无害），另一边是把一个几十分钟的构建堵在请求里
/// 15 秒再回一个 `200`。
fn is_terminal_status(status: Option<&str>) -> bool {
    let Some(raw) = status else {
        return false;
    };
    match serde_json::from_value::<JobStatus>(Value::String(raw.to_string())) {
        Ok(status) => match status {
            JobStatus::Succeeded | JobStatus::Failed | JobStatus::Expired | JobStatus::Canceled => true,
            JobStatus::Waiting
            | JobStatus::Leased
            | JobStatus::Syncing
            | JobStatus::Ready
            | JobStatus::Queued
            | JobStatus::Assigned
            | JobStatus::Running
            | JobStatus::Uncertain => false,
        },
        Err(_) => false,
    }
}
/// 子进程提前退出时回给前端的 stderr 摘要上限——它是给人看的一句话，不是日志渠道。
const SPAWN_STDERR_SUMMARY_LIMIT: usize = 2048;

// ── 前端构建产物（ui-app/dist/）─────────────────────────────────────────────
//
// 🔴 **这些文件是构建产物，不是源码**：改页面 / 改样式**不要**动 dist/ 下的任何东西，
// 去改 `crates/forge-client/ui-app/src/` 然后 `npm run build`，**并把 dist/ 一起提交**。
// dist/ 是**入库**的（理由见 `.gitignore` 里那条），CI 的 `test-client-ui` job 有新鲜度闸门：
// rebuild 之后把 `git status --porcelain --untracked-files=all -- <dist>` 的输出当作判据，
// 非空就红（用 porcelain 而不是 `git diff`：后者对"只新增未跟踪文件"的漂移是盲的）。
// 🔴 dist/ 同时是**编译期硬依赖**：目录不存在时 rust-embed 直接编译失败（这是有意的，
// 比"运行时才发现页面是空的"早得多）。完整流程见 `ui-app/README.md`。
mod assets {
    use rust_embed::Embed;

    /// 前端构建产物（`crates/forge-client/ui-app/dist/`，由 `npm run build` 生成）。
    ///
    /// ⚠️ 写成**相对路径**而不是 `$CARGO_MANIFEST_DIR/ui-app/dist`：后者要开 rust-embed 的
    /// `interpolate-folder-path` feature，默认下它会被当成字面路径，报错是
    /// 「folder '.../$CARGO_MANIFEST_DIR/ui-app/dist' does not exist」——看着像 dist 没构建，
    /// 实际是路径没展开。相对路径 rust-embed 自己会拼 CARGO_MANIFEST_DIR。
    #[derive(Embed)]
    #[folder = "ui-app/dist"]
    pub(super) struct UiAssets;
}

/// 读一份前端资源：`FORGE_UI_DIR` 指向磁盘目录时优先读盘（开发期免重编译），
/// 否则从二进制内嵌的表里取。路径是**相对 dist 的键**（如 `index.html`、`assets/x.js`）。
fn asset_bytes(path: &str) -> Option<Vec<u8>> {
    if let Ok(dir) = std::env::var("FORGE_UI_DIR")
        && let Ok(bytes) = std::fs::read(Path::new(&dir).join(path))
    {
        return Some(bytes);
    }
    assets::UiAssets::get(path).map(|f| f.data.into_owned())
}

/// 按扩展名给 Content-Type。刻意不引 mime_guess：这个列表就是 dist/ 里可能出现的东西，
/// 短、可读、且多一个依赖不值得。
fn content_type_for(path: &str) -> &'static str {
    match path.rsplit_once('.').map(|(_, ext)| ext.to_ascii_lowercase()).as_deref() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") | Some("mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") | Some("map") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml; charset=utf-8",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("webmanifest") => "application/manifest+json; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// 内嵌资源 → HTTP 响应。
///
/// 🔴 资源缺失时返回 **500 + 一段说明**，不是 404、不是空 200：这种缺失只可能是
/// 「dist/ 没构建」或「dist/ 被人删了文件」，属于部署/构建错误而不是用户请求错误；
/// 而 404 与「这个路径本来就不该存在」长得一模一样（§㉟ 那一族）。
fn serve_asset(path: &str, content_type: &'static str) -> Response {
    match asset_bytes(path) {
        Some(bytes) => {
            let mut response = bytes.into_response();
            response.headers_mut().insert(axum::http::header::CONTENT_TYPE, HeaderValue::from_static(content_type));
            response
        }
        None => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("UI 资源缺失：{path}（先跑 cd crates/forge-client/ui-app && npm run build）"),
        )
            .into_response(),
    }
}

/// `/assets/` 之后的相对键能不能拿来查表（防路径穿越）。
///
/// 内嵌表的键是编译期固定的，`..` 本来就匹配不上；但 `FORGE_UI_DIR` 那条开发路径会真的
/// 落到磁盘上，`Path::join` 遇到 `..` 是会往上一级走的。抽成纯函数是为了能直接测——
/// 浏览器/URL 库会把字面量 `..` 规范化掉，**用 HTTP 测这条闸是测不到的**（探针到不了
/// 那一行），只有裸 HTTP（`curl --path-as-is`）能构造出来。
fn safe_asset_key(rest: &str) -> bool {
    !rest.is_empty() && !rest.contains("..") && !rest.starts_with('/')
}

struct UiState {
    token: String,
    home: PathBuf,
    /// 起 `forge` 子进程时用哪个可执行文件（[`spawn_forge`]）。
    /// 生产 = 自己（`current_exe()`，**server 启动时解析一次**）；测试 = 一个假 forge 脚本。
    ///
    /// 【为什么是状态字段，而不是 `#[cfg(test)]` 的线程本地 override】spawn 发生在 axum 的
    /// **请求任务**里，它跑在哪个线程是运行时的事（`#[tokio::test]` 今天默认 current_thread，
    /// 但本仓库别的模块已经在用 `flavor = "multi_thread"`）。线程本地在这里一旦落空，子进程
    /// 会变成**测试二进制自己**（拿它当 forge 起 = 再跑一份 libtest），现象是"子进程迟迟不退出、
    /// 什么都不写"——既不像测试失败、也不像生产缺陷。状态字段没有这个假设：谁处理请求都读得到。
    /// `None` = 启动时拿不到自己的路径（几乎不可能），请求期按 500 报，文案与老实现一致。
    forge_program: Option<PathBuf>,
    /// 起 `adb` 子进程时用哪个可执行文件（[`adb_install`]）。生产 = `"adb"`（走 `PATH` 解析）；
    /// 测试 = 一个假 adb 脚本的路径。
    ///
    /// 【为什么是状态字段，不是环境变量/线程本地】与 `forge_program` 同一条理由：daemon 常驻、
    /// 多个请求任务并发跑，用环境变量做测试覆盖在这里会有真实竞态（谁的测试先 `set_var` 谁的
    /// 请求就读到谁的），状态字段没有这个假设。
    adb_program: PathBuf,
    /// `ANDROID_HOME`/`ANDROID_SDK_ROOT` 的覆盖值（[`adb_install::attempt_debug_launch`] 用它
    /// 找 `aapt`）。生产 `None`（走真实环境变量）；测试给一个临时目录，避免测试并发读写
    /// 真实进程环境变量的竞态（与 `adb_program` 同一条理由）。
    android_sdk_root_override: Option<PathBuf>,
    /// 「上报诊断报告」的在飞任务表（键 = `taskId`）。
    ///
    /// 🔴 **`std::sync::Mutex` 而不是 tokio 的**：临界区里没有 `.await`（只读写几个字段），
    /// 用异步锁反而把"持锁跨 await"这个坑请进来。外面再套 `Arc` 是因为 handler 拿到的是
    /// `Arc<UiState>`，任务本体也要同一份引用。
    report_tasks: std::sync::Mutex<std::collections::HashMap<String, Arc<ReportTask>>>,
    /// 求助会话（design/36 §9.2）——**与 daemon 的 IPC 用的是同一个实例**
    /// （`daemon::server::run_with_paths` 建好之后两边各持一份 `Arc`）。
    /// ⇒ "网页里看到的会话"与"`forge debug connect` 看到的会话"是同一个会话，
    /// 不是两份各自维护的状态（§9.2 那句"网页和命令行必须看到同一份状态"的落地形态）。
    debug_sessions: Arc<crate::debug_session::sessions::DebugSessions>,
    /// `/api/progress` 的采样窗和跳过表。锁在 `spawn_blocking` **里面**握完整个 collect：
    /// 请求 future 被 drop（超时、断连）不会提前放锁，也不会放进第二趟 scan。
    progress_gate: std::sync::Arc<std::sync::Mutex<ProgressGate>>,
}

/// 采样窗宽度。比 mod 的 1Hz 轮询短一个量级：合并同一瞬间的多连接尖峰（实测 13–14 路），
/// 又不让单个消费者的 `asOfMs` 老到计时失真。新鲜度看 **completed_at**，不是 as_of：
/// 慢扫描结束后，排队者复用这一帧，不会因为扫描开始时刻已超过窗口而各扫一次。
const PROGRESS_SAMPLE_MS: u64 = 250;

struct ProgressSample {
    /// `view(now)` 用的时刻，也是响应里的 `asOfMs`。
    as_of_ms: u64,
    /// 扫描结束时刻。复用判据只看它。
    completed_at_ms: u64,
    jobs: Vec<crate::ide::progress::ProgressJob>,
}

#[derive(Default)]
struct ProgressGate {
    sample: Option<ProgressSample>,
    cache: crate::ide::progress::CollectCache,
    scans: u64,
    /// 测试把正在进行的扫描钉住。生产永远是 `None`。
    /// 等待发生在已持有本锁的 blocking 线程里，请求 future 被 drop 也放不掉这把锁。
    #[cfg(test)]
    pause: Option<std::sync::Arc<ScanPause>>,
}

#[cfg(test)]
struct ScanPause {
    state: std::sync::Mutex<ScanPauseState>,
    cv: std::sync::Condvar,
}

#[cfg(test)]
struct ScanPauseState {
    entered: bool,
    release: bool,
}

#[cfg(test)]
impl ScanPause {
    fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            state: std::sync::Mutex::new(ScanPauseState {
                entered: false,
                release: false,
            }),
            cv: std::sync::Condvar::new(),
        })
    }

    /// 扫描已占住 gate 锁时调用：通知测试，然后继续占着锁等到放行。
    fn entered_and_wait(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|poison| poison.into_inner());
        guard.entered = true;
        self.cv.notify_all();
        while !guard.release {
            guard = self
                .cv
                .wait(guard)
                .unwrap_or_else(|poison| poison.into_inner());
        }
    }

    fn wait_entered(&self) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|poison| poison.into_inner());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !guard.entered {
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let (next, timeout) = self
                .cv
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(|poison| poison.into_inner());
            guard = next;
            if timeout.timed_out() && !guard.entered {
                return false;
            }
        }
        true
    }

    fn release(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|poison| poison.into_inner());
        guard.release = true;
        self.cv.notify_all();
    }
}

fn sample_is_fresh(sample: &ProgressSample) -> bool {
    now_ms().saturating_sub(sample.completed_at_ms) < PROGRESS_SAMPLE_MS
}

/// 调用方必须在 `spawn_blocking` 里执行：`Mutex` 盖住整个 collect，请求 drop 放不掉它。
fn sample_progress(
    gate: &std::sync::Mutex<ProgressGate>,
    home: &std::path::Path,
) -> std::io::Result<(u64, Vec<crate::ide::progress::ProgressJob>)> {
    let mut guard = gate.lock().unwrap_or_else(|poison| poison.into_inner());
    if let Some(sample) = guard.sample.as_ref()
        && sample_is_fresh(sample)
    {
        return Ok((sample.as_of_ms, sample.jobs.clone()));
    }
    let as_of_ms = now_ms();
    guard.scans = guard.scans.saturating_add(1);
    #[cfg(test)]
    if let Some(pause) = guard.pause.clone() {
        // 占着 gate 锁等待：第二个 sample_progress 只能堵在锁上，不能开始第二趟 collect。
        pause.entered_and_wait();
    }
    match crate::ide::progress::collect_with_cache(home, as_of_ms, &mut guard.cache) {
        Ok(jobs) => {
            guard.sample = Some(ProgressSample {
                as_of_ms,
                completed_at_ms: now_ms(),
                jobs: jobs.clone(),
            });
            Ok((as_of_ms, jobs))
        }
        Err(err) => Err(err),
    }
}

/// 启动 UI server（daemon 启动时调用）：确保 token 文件、挑端口、写 `ui.json`、
/// spawn 服务任务。失败只返回 Err 让 daemon 记警告——UI 起不来不该连累 daemon 的
/// IPC 职责。
pub async fn spawn_server(
    debug_sessions: Arc<crate::debug_session::sessions::DebugSessions>,
) -> Result<u16> {
    let home = forge_home()?;
    std::fs::create_dir_all(&home).with_context(|| format!("创建 {} 失败", home.display()))?;
    let token = ensure_token(&home)?;
    let state = Arc::new(UiState {
        token,
        home: home.clone(),
        forge_program: std::env::current_exe().ok(),
        adb_program: PathBuf::from("adb"),
        android_sdk_root_override: None,
        report_tasks: Default::default(),
        debug_sessions,
        progress_gate: std::sync::Arc::new(std::sync::Mutex::new(ProgressGate::default())),
    });

    let mut bound: Option<(tokio::net::TcpListener, u16)> = None;
    for i in 0..PORT_SCAN_TRIES {
        let port = DEFAULT_PORT + i;
        match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
            Ok(listener) => {
                bound = Some((listener, port));
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => continue,
            Err(err) => return Err(err).with_context(|| format!("绑定 127.0.0.1:{port} 失败")),
        }
    }
    let (listener, port) = bound.context("7998~8017 端口全部被占用，UI server 未启动")?;

    // ui.json：CLI 打印链接时读它（端口可能顺延过，不能靠猜）。
    let ui_json = serde_json::json!({
        "port": port,
        "pid": std::process::id(),
        "startedAt": now_ms(),
    });
    std::fs::write(
        home.join(UI_JSON_FILE),
        serde_json::to_string_pretty(&ui_json).unwrap_or_default(),
    )
    .with_context(|| format!("写 {} 失败", home.join(UI_JSON_FILE).display()))?;

    let app = router(state);
    tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            // 只记录——UI server 半路死掉不影响 daemon 其余职责。
            eprintln!("⚠ forge UI server 异常退出: {err:#}");
        }
    });
    Ok(port)
}

fn router(state: Arc<UiState>) -> Router {
    Router::new()
        .route("/", get(page))
        .route("/manifest.json", get(pwa_manifest))
        .route("/icon.svg", get(pwa_icon))
        .route("/icon-192.png", get(pwa_icon_192))
        .route("/icon-512.png", get(pwa_icon_512))
        .route("/sw.js", get(pwa_service_worker))
        .route("/api/health", get(health))
        .route("/api/jobs", get(list_jobs))
        // `DELETE` 挂在同一个 `.route()` 上——同一路径的多个方法必须链在一次 `.route()`
        // 调用里，分开写两条 axum 会在起服务时直接 panic（"overlapping method route"）。
        .route("/api/jobs/{id}", get(job_detail).delete(history_manage::delete_job))
        .route("/api/jobs/{id}/artifacts/{index}", get(download_artifact))
        .route("/api/jobs/{id}/events", get(job_events_sse))
        .route("/api/jobs/{id}/events/raw", get(job_events_raw))
        .route("/api/jobs/{id}/log", get(job_log_sse))
        .route("/api/jobs/{id}/rerun", post(rerun))
        // 排障（2026-09-15，设计稿 §11）：自检 + 上报诊断报告。
        // ⚠️ **旧的 `POST /api/jobs/{id}/network-diagnosis` 已被它取代、端点数归零**——网络诊断
        // 现在是自检里的一行（`selftest::run` 的 `network` 字段）。**不要把它加回来**：两套入口
        // 会给出两处"点一下出结论"的地方，而用户无从判断该点哪个。
        .route("/api/selftest", post(selftest))
        .route("/api/report/preview", get(report_preview))
        .route("/api/report", post(start_report))
        .route("/api/report/{taskId}", get(report_task))
        .route("/api/report/{taskId}/cancel", post(cancel_report))
        // 阶段 2B：发起构建 / 取消 / 重新接上 / 产物定位 / 同步清单 / 预设 / 历史。
        .route("/api/progress", get(progress))
        .route("/api/builds", post(start_build))
        .route("/api/jobs/{id}/cancel", post(cancel_job))
        .route("/api/jobs/{id}/attach", post(attach_job))
        .route("/api/jobs/{id}/artifacts/{index}/reveal", post(reveal_artifact))
        .route("/api/jobs/{id}/artifacts/{index}/install", post(adb_install::install_artifact))
        .route("/api/jobs/{id}/sync-files", get(job_sync_files))
        .route("/api/workspaces/presets", get(workspace_presets))
        .route("/api/history/usage", get(history_usage))
        .route("/api/history/cleanup", post(history_cleanup))
        // APK 一键安装：设备列表（会真的起一个本机子进程 ⇒ 与 selftest 同一条理由要闸，
        // 见 `adb_install::adb_devices`）+ 参数记忆。
        .route("/api/adb/devices", get(adb_install::adb_devices))
        .route("/api/install-prefs", get(install_prefs::get_install_prefs).put(install_prefs::put_install_prefs))
        // 求助会话（design/36 §9.3）：发起 / 接回 / 事件流 / 结束。
        // ⚠️ **同一条路径的多个方法必须链在一次 `.route()` 里**（分开写 axum 起服务时直接
        // panic，见上面 `/api/jobs/{id}` 那条注释）。
        .route("/api/debug-sessions", post(start_debug_session))
        .route("/api/debug-sessions/current", get(debug_session_current))
        .route("/api/debug-sessions/current/events", get(debug_session_events_sse))
        .route("/api/debug-sessions/current/end", post(end_debug_session))
        // 「管理构建历史」MVP v1（隐藏 + 单条删除/回收站/撤销，见 `history_manage` 模块头）。
        .route(
            "/api/prefs",
            get(history_manage::get_prefs).put(history_manage::put_prefs),
        )
        .route("/api/jobs/{id}/restore", post(history_manage::restore_job))
        .route("/api/trash", get(history_manage::list_trash))
        // 🔴 SPA fallback（用户要求 /<project>/<jobId> 路由）：任意未匹配路径返回
        // 页面本体，前端 History API 按段解析——否则直接访问/刷新深链会 404。
        // ⚠️ /api/* 的未匹配路径必须 404 而不是回 HTML（客户端会把 HTML 当 JSON 吞）。
        .fallback(spa_fallback)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .with_state(state)
}

async fn spa_fallback(
    State(state): State<Arc<UiState>>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    // 🔴 收窄（reviewer 实测：/favicon.ico、/app.js、/.well-known/*、/api 全回
    // 200 HTML——「除 /api 外全回页面」的最笨实现能通过原双向测试）：
    // API 与良构静态资源路径 404 纯文本，其余才是 SPA 深链。
    let path = uri.path();
    if path.starts_with("/api/") || path == "/api" || path.starts_with("/.well-known") {
        return (StatusCode::NOT_FOUND, "unknown API path").into_response();
    }
    // 🔴 前端构建产物（Vite 输出的 `/assets/index-<hash>.{js,css}`）从**同一份内嵌资源表**
    // 里查，而不是新增路由：路由表是本文件对外的契约（13 条 + fallback），Vite 的哈希
    // 文件名每次构建都变、不该进契约。
    //
    // ⚠️ 这一支必须排在下面的「静态扩展名白名单 404」**之前**——`.js`/`.css` 正在那个
    // 白名单里，顺序反了会让页面自己的 JS/CSS 404，页面直接白屏。
    if let Some(rest) = path.strip_prefix("/assets/") {
        if !safe_asset_key(rest) {
            return (StatusCode::NOT_FOUND, "not found").into_response();
        }
        return match asset_bytes(&format!("assets/{rest}")) {
            Some(bytes) => {
                let mut response = bytes.into_response();
                response.headers_mut().insert(
                    axum::http::header::CONTENT_TYPE,
                    HeaderValue::from_static(content_type_for(rest)),
                );
                response
            }
            None => (StatusCode::NOT_FOUND, "not found").into_response(),
        };
    }
    // ⚠️ 静态资源判定用「扩展名白名单」而不是「末段含点」——reviewer 打穿过一次：
    // 项目名可以含点（ProjectConfig.name 无字符集校验、兜底取目录名，`foo.bar`
    // 是合法输入），项目列表路由 `/<project>` 的末段就是项目名本身，「含点即 404」
    // 会把含点项目的列表页打成 404。
    const STATIC_EXTS: &[&str] = &[
        "ico", "js", "css", "png", "jpg", "jpeg", "gif", "svg", "map", "woff", "woff2",
        "ttf", "txt", "json", "html", "htm", "webp", "avif", "mp4", "webmanifest",
    ];
    let last_seg = path.rsplit('/').next().unwrap_or("");
    let is_static = match last_seg.rsplit_once('.') {
        Some((_, ext)) => STATIC_EXTS.iter().any(|e| ext.eq_ignore_ascii_case(e)),
        None => false,
    };
    if is_static {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    // 带查询参数的 fallback（如 /acme-app/job_x?t=xxx）走 page 的 ?t=→cookie 逻辑：
    // page 不读 query，重定向由 auth 中间件统一处理（剥掉 t 保留其余），这里直接
    // 返回页面本体即可——中间件在它之前跑。
    let _ = headers;
    page(State(state)).await
}

// ── token / ui.json ──────────────────────────────────────────────────────────

/// `~/.forge/ui.token`（0600）：daemon 启动时生成（32 字节随机 hex）。已存在则复用
/// （daemon 重启不换 token——浏览器里的 cookie 不失效）。
fn ensure_token(home: &Path) -> Result<String> {
    let path = home.join(TOKEN_FILE);
    if let Ok(existing) = std::fs::read_to_string(&path) {
        let token = existing.trim().to_string();
        if !token.is_empty() {
            // C2：复用旧 token 也要补一次 0600——历史上可能被放宽过权限的文件
            // 不能永远 world-readable（chmod 失败按错误处理：UI 不启动好过
            // 带着松弛权限的 token 继续服务）。
            set_permissions_0600(&path)?;
            return Ok(token);
        }
    }
    let token = random_hex(32)?;
    std::fs::write(&path, &token).with_context(|| format!("写 {} 失败", path.display()))?;
    set_permissions_0600(&path).with_context(|| format!("收紧 {} 权限失败", path.display()))?;
    Ok(token)
}

#[cfg(unix)]
fn set_permissions_0600(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("chmod 600 {} 失败", path.display()))
}

/// 非 unix：**没有"模式位"这一层**，所以这里什么都不做是正确行为，不是降级。
///
/// ⚠️ 但要说清留下的是什么：Windows 上 `~/.forge/ui.token` 的保护**完全来自它所在目录的
/// ACL**（`%USERPROFILE%` 默认只有本用户、Administrators 与 SYSTEM 可访问），文件自身没有
/// 任何额外的收紧。unix 侧那道 `chmod 0600` 防的恰恰是"目录被放宽过"这种历史遗留状态
/// （见上面 `ensure_token` 的注释：复用旧 token 也要补一次 0600）。
/// ⇒ **等价的能力（NTFS ACL 收紧）本轮没有实现**，属于 docs/design/34 §5.2 的 Windows 原生
/// 验收范围；这里如实留白，不假装已经等价。
#[cfg(not(unix))]
fn set_permissions_0600(_path: &Path) -> Result<()> {
    Ok(())
}

/// 读 `~/.forge/ui.token`——`forge run`/`forge ui` 拼链接用（token 进 URL 是首次进入的
/// 便利通道，服务端会立刻换 cookie 并 302 掉）。读不到返回 None——调用方就不带 `?t=`
/// 打印链接（用户可手动从 ui.token 取）。
pub fn read_token() -> Option<String> {
    std::fs::read_to_string(forge_home().ok()?.join(TOKEN_FILE))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// 读 `~/.forge/ui.json` 里的端口——CLI 打印链接用。daemon 刚被拉起时文件可能还没写出，
/// 调用方负责重试。
pub fn read_port() -> Option<u16> {
    let raw = std::fs::read_to_string(forge_home().ok()?.join(UI_JSON_FILE)).ok()?;
    serde_json::from_str::<Value>(&raw).ok()?["port"].as_u64().map(|p| p as u16)
}

/// 🔴 fail-closed（reviewer C1，team-lead 裁定）：拿不到强随机就返回 Err、UI 不启动。
/// 原来的「时间+pid 派生」降级路径产生**可预测的 token 且用户永远不会发现**——
/// 一个可预测的 token 比没有 token 更糟（它让用户以为有保护）。UI 不启动用户
/// 当场就会发现（链接打不开），这才有「会响」。
fn random_hex(bytes: usize) -> Result<String> {
    // 🔴 **不能用 `/dev/urandom`**（2026-09-16 修）：那是 unix 专有路径，Windows 上
    //    `File::open("/dev/urandom")` 会解析成当前盘的 `C:\dev\urandom`（不存在）⇒ Err
    //    ⇒ fail-closed 让 **UI 在 Windows 上根本起不来**，而这条失败被两处设计做成了不响
    //    （`server.rs` 的 warn 降级 + `cli/ui.rs` 链接的 best-effort）⇒ 使用者看不到任何原因。
    //    改用 `iroh::SecretKey::generate()`——`iroh` 已是本 crate 的直接依赖，且
    //    `network/identity.rs:70` 的生产代码**已经在用它当熵源**（§67：照已经做对的那处改，
    //    不新增依赖、不发明第二种取随机的方式）。它内部走 OS CSPRNG，两个平台都成立。
    // ⚠️ **fail-closed 的纪律不变**（见上面那段注释）：这里仍然只从强随机源取字节，
    //    **不要**因为"Windows 上没有 /dev/urandom"就退回时间/pid 派生——那正是这段注释
    //    当初禁止的降级。
    let mut buf = Vec::with_capacity(bytes);
    while buf.len() < bytes {
        buf.extend_from_slice(&iroh::SecretKey::generate().to_bytes());
    }
    buf.truncate(bytes);
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ── 鉴权中间件 ────────────────────────────────────────────────────────────────

async fn auth_middleware(
    State(state): State<Arc<UiState>>,
    headers: HeaderMap,
    uri: Uri,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    // ① Host 校验（挡 DNS rebinding）：恶意域名解析到 127.0.0.1 时，浏览器会带上
    // 恶意域名的 Host 头——校验不过直接 403。
    let host_ok = headers
        .get(axum::http::header::HOST)
        .and_then(|h| h.to_str().ok())
        .map(|h| {
            let host = h.rsplit_once(':').map(|(h, _)| h).unwrap_or(h);
            host == "127.0.0.1" || host == "localhost"
        })
        .unwrap_or(false);
    if !host_ok {
        return (StatusCode::FORBIDDEN, "Host 不允许（只对本机开放）").into_response();
    }

    // health 是探活口（daemon 自检用），Host 校验后放行，不吃 token。
    // PWA 静态安装资产同样公开：Chrome 自身请求 manifest/icon/SW 时实测不带页面
    // 的 cookie（curl 带 cookie 200、浏览器 manifest 两次 401 ⇒ manifestData 空）。
    // 它们不含构建/凭据数据；真正的 /api/* 仍全量鉴权。
    if matches!(uri.path(), "/api/health" | "/manifest.json" | "/icon.svg" | "/icon-192.png" | "/icon-512.png" | "/sw.js") {
        return next.run(request).await;
    }

    // ② token：cookie 优先；`?t=` 换 cookie 并 302 掉查询参数（token 不留在地址栏）。
    //
    // 🔴 **必须逐条解析后精确等值比较，不能用子串匹配**（qa 黑盒验收实测）：
    // 原实现是 `cookie_string.contains("forge_ui_token=<token>")`，于是
    //   `forge_ui_token=<token>extra`  ← 值多了后缀
    //   `xforge_ui_token=<token>`      ← 名字多了前缀
    // 都会被判为通过。qa 的定性是**不是安全漏洞**（能构造出这种 cookie 的前提是已经持有
    // 真 token，而拿到 token 本就等于拿到访问权限），但"名字/值都对不上却算通过"是实打实
    // 的精确性缺陷：它让"这个 cookie 是我们发的吗"这个问题得不到可靠回答。
    // ⚠️ 不要为了"少一次分配"退回 `contains`——这条判据的意义就在于逐条比对。
    let cookie_ok = headers
        .get(axum::http::header::COOKIE)
        .and_then(|c| c.to_str().ok())
        .map(|c| cookie_matches(c, COOKIE_NAME, &state.token))
        .unwrap_or(false);
    if cookie_ok {
        return next.run(request).await;
    }

    let query_t = uri.query().and_then(|q| {
        q.split('&').find_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            (k == "t").then(|| urldecode(v))
        })
    });
    if let Some(t) = query_t {
        if t == state.token {
            let target = strip_query_param(&uri, "t");
            // Set-Cookie 手工拼——不为此引入 tower-cookies 依赖。
            let mut resp = Redirect::to(&target).into_response();
            if let Ok(v) = format!(
                "{}={}; Path=/; SameSite=Strict; HttpOnly; Max-Age=31536000",
                COOKIE_NAME, state.token
            )
            .parse()
            {
                resp.headers_mut().append(axum::http::header::SET_COOKIE, v);
            }
            return resp;
        }
        return (StatusCode::UNAUTHORIZED, "token 无效").into_response();
    }

    (StatusCode::UNAUTHORIZED, "缺少 token（从 forge run/forge ui 打印的链接进入）").into_response()
}

/// Cookie 头里是否存在**名字与值都精确匹配**的 `name=value`。
///
/// 逐条解析 `;` 分隔的 pair、各自 `split_once('=')`，两边都要求精确相等——**不用子串匹配**
/// （原因见调用点注释：`forge_ui_token=<token>extra` 与 `xforge_ui_token=<token>` 都会被
/// 子串匹配误判为通过）。名字与值都不做 URL 解码：token 是 hex、名字是我们自己写的常量。
fn cookie_matches(header: &str, name: &str, value: &str) -> bool {
    header.split(';').any(|pair| {
        matches!(pair.trim().split_once('='), Some((k, v)) if k == name && v == value)
    })
}

/// 从 URI 里剥掉一个查询参数（保留其余，如 `job=`），供 `?t=` 302 用。
fn strip_query_param(uri: &Uri, name: &str) -> String {
    let Some(query) = uri.query() else {
        return uri.path().to_string();
    };
    let kept: Vec<String> = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter(|pair| pair.split('=').next() != Some(name))
        .map(str::to_string)
        .collect();
    if kept.is_empty() {
        uri.path().to_string()
    } else {
        format!("{}?{}", uri.path(), kept.join("&"))
    }
}

// ── 处理器 ───────────────────────────────────────────────────────────────────

/// 廉价提取信封 localSeq——信封第一个字段就是它，两三次字节查找就够，不需要完整的
/// serde_json 解析。78k 行 × Value 树解析正是首包 12~25s 的主成本（每行都要 parse
/// 只为拿 seq/kind 来决定跳不跳过）。
fn fast_local_seq(line: &str) -> Option<u64> {
    let rest = line.strip_prefix("{\"localSeq\":")?;
    let end = rest.find(',')?;
    rest[..end].parse().ok()
}

/// 廉价提取信封的事件类型（内层 tag：`"event":{"event":"log"`）。
fn fast_event_kind(line: &str) -> Option<&str> {
    const MARK: &str = "\"event\":{\"event\":\"";
    let i = line.find(MARK)? + MARK.len();
    let rest = &line[i..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

/// 目录 id（jobId / runId，来自 URL 路径段）的合法性判据：**必须是单个路径分量**。
///
/// 🔴 这是安全边界，不是美化。`id` 直接参与 `history.join(id)`，而 URL 里的 `%2e%2e%2f`
/// 会被 axum 解码成 `../`——不校验时 `POST /api/jobs/../../x/rerun` 能落到 history **之外**
/// 的任意目录（reviewer 2026-09-11 端到端实测：带齐 cookie 与两道 CSRF 头，返回 200 并按
/// history 之外的一份 meta 起了进程）。rerun 只是第一个受害者：cancel/attach/reveal
/// 都会调同一个 [`resolve_job_dir`]，所以闸装在这里，不装在各 handler 里。
///
/// 【判据是结构性的】分隔符（`/`、`\`）与 NUL 不在允许集合里，`.` / `..` 被显式拒掉
/// ⇒ **拼出来的路径不可能越出 history**（不是"过滤掉危险串"，是那类串构造不出来）。
/// 与同文件 `safe_asset_key` 同一形态，只是那条允许子目录、这条不允许——资源有嵌套目录，
/// job 记录没有。
///
/// ⚠️ 刻意**不**写成 `[A-Za-z0-9_-]` 白名单：那会把判据绑死在"我们见过的 id 形状"上，
/// 而每个新的 id 生成方都可能踩红——且红的表现（"id 里有没见过的字符"）与"这条记录不存在"
/// 在页面上同形。这里只排掉与路径语义相关的东西（拒绝的原因必须能一句话说清）。
fn safe_job_id(id: &str) -> bool {
    if id.is_empty() || id == "." || id == ".." {
        return false;
    }
    !id.chars().any(|c| c == '/' || c == '\\' || c == '\0' || c.is_control())
}

/// jobId 目录解析：`history/<id>` 优先，落到 `history/pending/<id>`（runId 标识的
/// 「提交失败」记录——team-lead 裁定：落了盘却列不出来等于没落。pending 下还在跑的
/// 活目录很快会 promote 成 `history/<jobId>/`，resolve 顺带兼容 promote 前后无缝）。
///
/// `id` 先过 [`safe_job_id`]：不合法一律当作"没有这个构建"（调用方清一色回 404）。
/// 用 404 而不是 400，是为了让"路径非法"与"这条记录不存在"对外**同形**——不是隐瞒，
/// 是这个接口本来就不该告诉任何人 history 目录里有什么。
fn resolve_job_dir(home: &Path, id: &str) -> Option<PathBuf> {
    if !safe_job_id(id) {
        return None;
    }
    let history = home.join("history");
    let direct = history.join(id);
    if direct.is_dir() {
        return Some(direct);
    }
    let pending = history.join("pending").join(id);
    pending.is_dir().then_some(pending)
}

/// 页面本体：`ui-app/dist/index.html`（编译期嵌进二进制，见模块头「前端资源」）。
/// 开发期 `FORGE_UI_DIR` 指向 dist 目录时读盘，免去每改一行 CSS 等重编译。
async fn page(State(_state): State<Arc<UiState>>) -> Response {
    serve_asset("index.html", "text/html; charset=utf-8")
}

/// PWA manifest。**Content-Type 必须是 `application/manifest+json`**——这是 Chrome 认不认
/// 这份 manifest 的判据之一（`application/json` 会被拒），不是可选的美化。
async fn pwa_manifest() -> Response {
    serve_asset("manifest.json", "application/manifest+json; charset=utf-8")
}

async fn pwa_icon() -> Response {
    serve_asset("icon.svg", "image/svg+xml; charset=utf-8")
}

async fn pwa_icon_192() -> Response {
    serve_asset("icon-192.png", "image/png")
}

async fn pwa_icon_512() -> Response {
    serve_asset("icon-512.png", "image/png")
}

async fn pwa_service_worker() -> Response {
    // no-store：SW 本身也不应被旧版本黏住，daemon 重启/升级后立即取新脚本。
    let mut response = serve_asset("sw.js", "application/javascript; charset=utf-8");
    response.headers_mut().insert(axum::http::header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// 本机主机名（缓存）。`crate::hostinfo::hostname()` 在 macOS 上要起一个 `scutil` 子进程，
/// 而 `/api/health` 是探活口、会被页面反复轮询——每次探活都 fork 一次没必要。
/// 缓存的是**进程级**结果：主机名在同一次 daemon 生命周期里不会变（改名字要重启 daemon
/// 才反映到这里，这个代价换掉的是"每次探活一个子进程"，值得）。
fn cached_hostname() -> Option<&'static str> {
    static HOSTNAME: OnceLock<Option<String>> = OnceLock::new();
    HOSTNAME.get_or_init(|| crate::hostinfo::hostname().ok()).as_deref()
}

/// 小快照磁盘扫描放在 blocking 池，不钉住 axum 工作线程。
///
/// 采样窗内共享一次 collect。锁在 blocking 任务内部握完：请求超时或断连把 future drop 掉，
/// 也不会把还在跑的 scan 的锁放开。错误不写入采样缓存。没有后台 ticker。
async fn progress(State(state): State<Arc<UiState>>) -> Response {
    let gate = Arc::clone(&state.progress_gate);
    if let Ok(guard) = gate.try_lock()
        && let Some(sample) = guard.sample.as_ref()
        && sample_is_fresh(sample)
    {
        return progress_json(sample.as_of_ms, &sample.jobs);
    }
    let home = state.home.clone();
    match tokio::task::spawn_blocking(move || sample_progress(&gate, &home)).await {
        Ok(Ok((as_of_ms, jobs))) => progress_json(as_of_ms, &jobs),
        Ok(Err(err)) => failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("进度查询失败: {err}"),
        ),
        Err(err) => failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("进度查询任务失败: {err}"),
        ),
    }
}

fn progress_json(as_of_ms: u64, jobs: &[crate::ide::progress::ProgressJob]) -> Response {
    let mut response = Json(serde_json::json!({
        "apiVersion": crate::ide::progress::API_VERSION, "asOfMs": as_of_ms, "jobs": jobs,
    }))
    .into_response();
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    response
}

async fn health() -> impl IntoResponse {
    // 版本来自 build.rs 注入的真实发布版本（main.rs 的 CLI --version 同源），不是
    // CARGO_PKG_VERSION（workspace 常量 0.1.0，曾导致「信心十足地报错版本」）。
    //
    // `hostname`（2026-09-11 新增，纯增量）：顶部黑条「本机 <主机名>」的数据源
    // （docs/client/13 §一 D2）。它是**展示字段**——取不到就给 `null`，不让探活口
    // 因为读不到一个名字而变成不健康（`hostinfo` 的模块注释里对消费方有同样一条约束）。
    Json(serde_json::json!({
        "ok": true,
        "version": env!("FORGE_VERSION"),
        "hostname": cached_hostname(),
    }))
}

/// 扫 `~/.forge/history/*/meta.json` **和 `history/pending/<runId>/meta.json`**
/// （team-lead 裁定：提交阶段就失败的构建没有 jobId，左栏必须用 runId 把它列出来，
/// 状态「提交失败」——落了盘却列不出来等于没落）。UI 不发明状态，磁盘上有多少列多少。
/// 按 startedAt（缺了按 meta.json mtime）倒序，左栏第一行是最近的。
///
/// 每条记录统一带 `id`（jobId 或 runId，API 寻址用）与 `pending` 标记；`lastEventAt`
/// 取 events.ndjson 的 mtime——页面靠它推断「异常中断」（进程被 kill 时连 error 事件
/// 都没有，meta 停在中间态，只有时间能说明它死了）。
async fn list_jobs(State(state): State<Arc<UiState>>) -> Response {
    let mut jobs: Vec<Value> = Vec::new();
    let history = state.home.join("history");
    let Ok(entries) = std::fs::read_dir(&history) else {
        return Json(serde_json::json!({"jobs": []})).into_response();
    };
    let push_job = |path: &Path, pending: bool, jobs: &mut Vec<Value>| {
        let dir_name = path.file_name().map(|n| n.to_string_lossy().to_string());
        let Ok(raw) = std::fs::read_to_string(path.join(META_FILE)) else {
            return;
        };
        let Ok(mut meta) = serde_json::from_str::<Value>(&raw) else {
            return;
        };
        let started_at = meta["startedAt"].as_u64().or_else(|| {
            std::fs::metadata(path.join(META_FILE))
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
        });
        // 🔴 lastEventAt 优先 meta.lastEventAtMs（真实接收时刻，含 log）——
        // mtime 只作旧 meta（无此字段）的回退：mtime 是实现细节，rsync/touch/
        // 备份都会让它假新鲜（§㉞：说了但说错了比不说糟）。
        let last_event_at = meta["lastEventAtMs"]
            .as_u64()
            .or_else(|| {
                std::fs::metadata(path.join(EVENTS_FILE))
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as u64)
            });
        meta["id"] = Value::String(dir_name.unwrap_or_default());
        meta["pending"] = Value::Bool(pending);
        meta["lastEventAt"] = last_event_at.map(Value::from).unwrap_or(Value::Null);
        meta["startedAt"] = started_at.map(Value::from).unwrap_or(Value::Null);
        jobs.push(meta);
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if path.file_name().map(|n| n == history_manage::TRASH_DIR_NAME).unwrap_or(false) {
            // 回收站——删除但可撤销的记录（见 `history_manage` 模块）。不列出：
            // 它们已经明确被用户移走，重新出现在左栏等于「删除」从未真的生效过。
            continue;
        }
        if path.file_name().map(|n| n == "pending").unwrap_or(false) {
            // pending/<runId>/：两类目录在磁盘上长得一样——还在跑马上会 promote 的活
            // 目录，和永远不会 promote 的失败记录。区分靠 meta 终态字段（file_sink 的
            // Error 分支会给失败记录写 status=failed）；没有终态的照常列出，页面靠
            // lastEventAt 推断「疑似中断」。
            if let Ok(pendings) = std::fs::read_dir(&path) {
                for p in pendings.filter_map(|e| e.ok()) {
                    let pp = p.path();
                    if pp.is_dir() {
                        push_job(&pp, true, &mut jobs);
                    }
                }
            }
            continue;
        }
        push_job(&path, false, &mut jobs);
    }
    jobs.sort_by_key(|j| std::cmp::Reverse(j["startedAt"].as_u64().unwrap_or(0)));
    Json(serde_json::json!({"jobs": jobs})).into_response()
}

/// 单条详情：meta + 从事件流里抽出的产物列表（meta 不存产物——SPEC S4 字段清单里没有，
/// 产物只出现在 artifact_completed 事件里，这里是聚合不是第二真相源）。
async fn job_detail(
    State(state): State<Arc<UiState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let Some(dir) = resolve_job_dir(&state.home, &id) else {
        return (StatusCode::NOT_FOUND, "没有这个构建").into_response();
    };
    let meta = std::fs::read_to_string(dir.join(META_FILE))
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .unwrap_or(Value::Null);
    let mut artifacts: Vec<Value> = Vec::new();
    let mut events_count = 0u64;
    if let Ok(raw) = std::fs::read_to_string(dir.join(EVENTS_FILE)) {
        for line in raw.lines() {
            let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
            events_count += 1;
            if v["event"]["event"] == "artifact_completed" {
                artifacts.push(v["event"].clone());
            }
        }
    }
    let build_log_path = dir.join(BUILD_LOG_FILE);
    let build_log_bytes = std::fs::metadata(&build_log_path)
        .map(|m| m.len())
        .unwrap_or(0);
    // lastEventAt：优先 meta.lastEventAtMs（真实接收时刻，含 log），mtime 只作
    // 旧 meta 的回退（旧文件没有这个字段——§㊻ 的首次执行路径，必须容忍缺失）。
    let meta_last = meta["lastEventAtMs"].as_u64();
    let last_event_at = meta_last.or_else(|| {
        std::fs::metadata(dir.join(EVENTS_FILE))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
    });
    Json(serde_json::json!({
        "meta": meta,
        "artifacts": artifacts,
        "eventsCount": events_count,
        "buildLogBytes": build_log_bytes,
        // 本机完整日志路径（B 日志 UX 的截断提示复制用；只展示，不作为任何服务端读路径输入）。
        "buildLogPath": build_log_path.display().to_string(),
        "lastEventAt": last_event_at,
    }))
    .into_response()
}

/// 产物下载端点（B6）：路径**只**从该 job 自己的 events.ndjson 里真实记录的
/// artifact_completed.localPath 取，调用方只能传 job id + event index——绝不接受 path
/// 参数（和 rerun「命令只从 meta 读」同一安全模型，避免本地通用文件读取端点）。
async fn download_artifact(
    State(state): State<Arc<UiState>>,
    AxumPath((id, index)): AxumPath<(String, u64)>,
) -> Response {
    let Some(dir) = resolve_job_dir(&state.home, &id) else {
        return (StatusCode::NOT_FOUND, "没有这个构建").into_response();
    };
    let Ok(raw) = std::fs::read_to_string(dir.join(EVENTS_FILE)) else {
        return (StatusCode::NOT_FOUND, "没有这个构建的事件文件").into_response();
    };
    // index 是 artifact_completed 事件自身的 index 字段（不是数组下标——事件列表可能缺项/重放）。
    let Some(path) = artifact_local_path(&dir, index) else {
        return (StatusCode::NOT_FOUND, "没有这个产物索引").into_response();
    };
    let Ok(bytes) = tokio::fs::read(&path).await else {
        // 用户手动删了产物 / 历史路径已失效：是 404，不是假装空下载或 500。
        return (StatusCode::NOT_FOUND, "产物文件已不存在").into_response();
    };
    // filename 同样只来自事件；过滤 header 特殊字符，防 Content-Disposition 注入。
    let filename = raw
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|v| {
            let ev = &v["event"];
            (ev["event"] == "artifact_completed" && ev["index"].as_u64() == Some(index))
                .then(|| ev["name"].as_str().unwrap_or("artifact").to_string())
        })
        .unwrap_or_else(|| "artifact".to_string());
    let filename: String = filename
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ' ') { c } else { '_' })
        .collect();
    let disposition = format!("attachment; filename=\"{}\"", if filename.is_empty() { "artifact" } else { &filename });
    let mut response = bytes.into_response();
    response.headers_mut().insert(axum::http::header::CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
    if let Ok(v) = HeaderValue::from_str(&disposition) {
        response.headers_mut().insert(axum::http::header::CONTENT_DISPOSITION, v);
    }
    response
}

/// 事件 SSE：从 `Last-Event-ID`（= localSeq）续传。每条 data 是完整信封
/// （含 invocationId / recvAtMs——诊断页要靠它们展示「同一事件重复出现」）。
async fn job_events_sse(
    State(state): State<Arc<UiState>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    AxumQuery(params): AxumQuery<HashMap<String, String>>,
) -> Response {
    // 🔴 首连（无 Last-Event-ID）= 从头发全部：localSeq 从 0 起，绝不能默认 0——
    // 那会把第一条事件静默跳掉（默认值不是"没有"的正确表达，Option 才是）。
    // ?after= 给「先 raw 全量、再 SSE 尾随」的诊断页用（EventSource 首连带不上
    // Last-Event-ID 头，只能走 URL 参数）。
    let last_seq: Option<u64> = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .or_else(|| params.get("after").and_then(|v| v.parse().ok()));
    let Some(dir) = resolve_job_dir(&state.home, &id) else {
        return (StatusCode::NOT_FOUND, "没有这个构建的事件文件").into_response();
    };
    let path = dir.join(EVENTS_FILE);
    // 构建刚创建时事件文件可能尚未落盘，放行进入 tail_lines 轮询等待；
    // 只有路径已存在却不是普通文件时才返回 404，避免提前返回 404 永久关闭 EventSource。
    if path.exists() && !path.is_file() {
        return (StatusCode::NOT_FOUND, "没有这个构建的事件文件").into_response();
    }
    // 🔴 尾拉上界的另一半（qa 终验：大事件流 job 选中即卡死）：`?exclude=` 按事件
    // 类型过滤——概览只要「阶段时间线」相关事件，而长构建的事件流 99% 是 log 行
    // （实测溢出 job：78,628 条、5.2MB，6 秒全量重放直接挂死页面）。排除 log 后
    // 概览拿到的仍是完整时间线（session_started/context 到 completed 一条不少）。
    // ⚠️ 诊断页不受影响：它开**不带 exclude 的全量连接**（SPEC 明文要求原始事件流
    // 含重复原样可见——不能因为性能把重复吃掉），见 index.html 的 ensureDiagStream。
    let exclude: Option<std::collections::HashSet<String>> = params.get("exclude").map(|v| {
        v.split(',').map(str::trim).filter(|t| !t.is_empty()).map(str::to_string).collect()
    });
    let stream = tail_lines(path, TailMode::Events { last: last_seq, exclude });
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// 日志 SSE：id = 字节偏移；`?offset=` 支持「概览页只拉尾部 64KB」。
async fn job_log_sse(
    State(state): State<Arc<UiState>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    AxumQuery(params): AxumQuery<HashMap<String, String>>,
) -> Response {
    // EventSource 断线重连仍会请求原始 URL（通常带 ?offset=0）并附带 Last-Event-ID 头，
    // 因此 Last-Event-ID 必须优先于 query 参数，避免重连后从头重放已收过的日志。
    let last_offset: u64 = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .or_else(|| params.get("offset").and_then(|v| v.parse().ok()))
        .unwrap_or(0);
    let Some(dir) = resolve_job_dir(&state.home, &id) else {
        return (StatusCode::NOT_FOUND, "没有这个构建的日志文件").into_response();
    };
    let path = dir.join(BUILD_LOG_FILE);
    // build.log 在首条日志/同步进度写入时才会懒创建；提交/同步前期若返回 404，
    // 浏览器 EventSource 会永久关闭且不再自动重连。这里放行进入 tail_lines 等待落盘。
    if path.exists() && !path.is_file() {
        return (StatusCode::NOT_FOUND, "没有这个构建的日志文件").into_response();
    }
    let stream = tail_lines(path, TailMode::Log(last_offset));
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// 诊断页的全量原始事件流：一次 HTTP 响应拿下整个 events.ndjson——不走 SSE 逐条
/// 消息（78k 条 EventSource 消息本身就是浏览器主线程的灾难）。活跃构建的后续
/// 行由诊断页自己开 `?after=<lastSeq>` 的 SSE 尾随。
async fn job_events_raw(State(state): State<Arc<UiState>>, AxumPath(id): AxumPath<String>) -> Response {
    let Some(dir) = resolve_job_dir(&state.home, &id) else {
        return (StatusCode::NOT_FOUND, "没有这个构建的事件文件").into_response();
    };
    let path = dir.join(EVENTS_FILE);
    if !path.is_file() {
        return (StatusCode::NOT_FOUND, "没有这个构建的事件文件").into_response();
    }
    match tokio::fs::read(&path).await {
        Ok(bytes) => (
            [(axum::http::header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            bytes,
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("读取事件文件失败: {err}"),
        )
            .into_response(),
    }
}

#[derive(Clone)]
enum TailMode {
    /// id = 信封 localSeq，跳过 <= last 的行；`None` = 首连（全量发送）。
    /// `exclude`：按事件类型（信封 event.event 字段）过滤——概览用它排除 log 行。
    Events {
        last: Option<u64>,
        exclude: Option<std::collections::HashSet<String>>,
    },
    /// id = 字节偏移，从 offset 起按行发。载荷 = 首连偏移（`?offset=`/Last-Event-ID），
    /// tail_lines 用它作 unfold 的初始 offset——进入流后由状态自己记账。
    Log(u64),
}

/// 通用的「tail 文件新增行」流：每 POLL_INTERVAL 轮询一次文件长度，读出新增的完整行
/// （不完整的尾行留到下一轮），按 mode 产出 SSE 事件。文件被截短（不该发生）时从头重来。
fn tail_lines(path: PathBuf, mode: TailMode) -> impl Stream<Item = Result<SseEvent, std::convert::Infallible>> {
    // 🔴 起点语义（A2 修复）：Log 模式从 `?offset=`/Last-Event-ID 起增量读——「概览只拉
    // 尾部 64KB」和 EventSource 断线续传都靠它；Events 模式从 0 起读全量再按 localSeq
    // 过滤（它的续传语义是行号不是字节，读全量是过滤的前提）。
    let start_offset = match mode {
        TailMode::Log(offset) => offset,
        TailMode::Events { .. } => 0,
    };
    // batch_start/consumed 合起来描述「pending 里下一条未弹出行的字节起点」：
    // Log 模式每行的 SSE id = 该行在文件里的真实字节偏移。
    // 🔴 pending 存**原始字节**（reviewer：分块 + from_utf8_lossy 会把劈在块边界的
    // 多字节字符打成 U+FFFD——字节已消费、offset 已推进 ⇒ 永久损坏、不报错，
    // 中文 gradle 输出下 5MB/20 块必然发生）。只对「到最后一个 \n 为止」的完整行
    // 解码：UTF-8 保证多字节序列不含 0x0A，\n 永远是字符边界 ⇒ 完整行的 lossy
    // 解码对合法输入是无损的；不完整的尾巴留字节等下一块。
    futures_util::stream::unfold(
        (path, mode, start_offset, Vec::<u8>::new(), start_offset, 0u64),
        |(path, mode, mut offset, mut pending, mut batch_start, mut consumed)| async move {
            // 把「弹出一行」拆成闭包：先消费上轮遗留的缓冲，再看文件有没有新字节。
            // 🔴 缓冲的弹出必须在 size>offset 判断**之外**——上次读到的最后半行要等
            // 新字节拼完整，而那时 offset 已经等于 size，判断不进就会整段卡死。
            loop {
                while let Some(nl) = pending.iter().position(|&b| b == b'\n') {
                    // 该行（含换行）在缓冲里占的字节数——id 记账用它，不受 \r 影响。
                    let raw_len = nl + 1;
                    let line = String::from_utf8_lossy(&pending[..nl])
                        .trim_end_matches('\r')
                        .to_string();
                    pending.drain(..=nl);
                    if line.is_empty() {
                        consumed += raw_len as u64;
                        continue;
                    }
                    let ev = match &mode {
                        TailMode::Events { last, exclude } => {
                            // 廉价提取（fast_local_seq/fast_event_kind）替代完整 serde 解析：
                            // 跳过一行只需要 seq 和 kind，78k 行的 Value 树解析正是
                            // 首包 12~25s 的主成本。原始行原样转发（信封不重编）。
                            let seq = fast_local_seq(&line).unwrap_or(0);
                            if last.is_some_and(|l| seq <= l) {
                                continue;
                            }
                            if let Some(excl) = exclude
                                && let Some(kind) = fast_event_kind(&line)
                                && excl.contains(kind)
                            {
                                continue;
                            }
                            SseEvent::default()
                                .id(seq.to_string())
                                .event("envelope")
                                .data(line)
                        }
                        TailMode::Log(_) => {
                            // 🔴 A2 的另一半（reviewer）：id 必须是**本行**的字节偏移
                            // （批起点 + 已消费字节），不能写成批尾——批尾 id 会让
                            // 「一批 64KB、断线在批中间」的客户端带着批尾 id 重连，
                            // 没收到的中间行**永久丢失**。
                            let at = batch_start + consumed;
                            consumed += raw_len as u64;
                            SseEvent::default()
                                .id(at.to_string())
                                .event("line")
                                .data(&line)
                        }
                    };
                    return Some((Ok(ev), (path, mode, offset, pending, batch_start, consumed)));
                }
                let Ok(meta) = tokio::fs::metadata(&path).await else {
                    tokio::time::sleep(POLL_INTERVAL).await;
                    continue;
                };
                if !meta.is_file() {
                    tokio::time::sleep(POLL_INTERVAL).await;
                    continue;
                }
                let size = meta.len();
                if size < offset {
                    // 文件变短：异常（清理不该动活跃目录）——从头重读，宁多勿错；
                    // 行号续传语义下重读也不重发（靠 localSeq 过滤）。
                    offset = 0;
                    batch_start = 0;
                    consumed = 0;
                    pending.clear();
                }
                if size > offset {
                    // 🔴 A3 修复：seek 到 offset 只读新增字节。
                    // 🔴 用户实测首包 12~25s 的修复：**只读一个 CHUNK**——原来
                    // read_to_end 一次性吞下整个文件（5.2MB），把 worker 线程钉到全部
                    // 解析完；分块 + 块间 yield，首包 = 第一个 CHUNK 读完就出。
                    let read_result = (|| -> std::io::Result<Vec<u8>> {
                        use std::io::{Read, Seek, SeekFrom};
                        let mut f = std::fs::File::open(&path)?;
                        f.seek(SeekFrom::Start(offset))?;
                        let mut buf = Vec::with_capacity(READ_CHUNK_BYTES as usize);
                        f.take(READ_CHUNK_BYTES).read_to_end(&mut buf)?;
                        Ok(buf)
                    })();
                    match read_result {
                        Ok(fresh) => {
                            // id 记账：pending 空说明下一条未弹出行从新读到的字节开始；
                            // 有遗留半行时沿用原 batch_start/consumed（半行尚未弹过、
                            // 没记账，拼完整后弹出的 id 自然落在它的真实偏移上）。
                            if pending.is_empty() {
                                batch_start = offset;
                                consumed = 0;
                            }
                            // 🔴 竞态修复（reviewer，pre-existing 一行）：offset 记
                            // 「实际读到的字节数」而不是 metadata 时的 size——metadata
                            // 与 read_to_end 之间文件若增长，多出的字节已进缓冲，
                            // 从旧 offset 重读会重复几行。
                            offset += fresh.len() as u64;
                            pending.extend_from_slice(&fresh);
                            // 分块之间让出：回放多个 CHUNK 时不能把 worker 线程连续钉死。
                            tokio::task::yield_now().await;
                            // 刚读到数据：立刻继续（弹行 / 读下一块）——不落到 400ms 的
                            // 轮询 sleep，否则 20 个块的初始回放会变成 8 秒。
                            continue;
                        }
                        Err(_) => {
                            // 读失败（文件被轮换/权限）：下轮重试，不静默丢单。
                            tokio::time::sleep(POLL_INTERVAL).await;
                            continue;
                        }
                    }
                }
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        },
    )
}

// ── 起 forge 子进程（重跑 / 后续的发起·取消·attach 共用）────────────────────

/// 一次运行 id 的进程内序号：daemon 是常驻进程，pid 不变，只用毫秒戳的话同一毫秒内的
/// 两次重跑会生成同一个 run id ⇒ 同一个 `history/pending/<runId>/` 目录。
static RUN_ID_SEQ: AtomicU64 = AtomicU64::new(0);

/// 预分配一个 run id（= 子进程 `history/pending/<它>/` 的目录名）。
/// 格式与 `clientlog::session_id()` 自生成的一致（`sess_<millis>_<pid>`）并多一段进程内序号
/// ——见 `RUN_ID_SEQ` 的注释。字符集必须落在 `clientlog::valid_preallocated_id` 允许的
/// 范围内（字母数字/`_`/`-`），否则子进程会**静默忽略**它、自己生成一个，于是接口返回的
/// runId 与真实目录名对不上。
fn fresh_run_id() -> String {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = RUN_ID_SEQ.fetch_add(1, Ordering::SeqCst);
    format!("sess_{millis}_{}_{seq}", std::process::id())
}

/// 请求 → 真实的 `Command`：**唯一**的构造点（`spawn_forge` 用它，测试也断言它）。
fn build_spawn_command(
    program: &Path,
    args: &[String],
    cwd: &Path,
    run_id: &str,
    expect: SpawnExpect,
) -> std::process::Command {
    let mut command = std::process::Command::new(program);
    // 🔴 `cancel`/`attach` 的**人话在 stdout**（`emitter.human_stdout`，例如"✕ 构建已取消"、
    // "✕ 取消被拒绝"），而 `run` 的 stdout 是整段构建进度。dev-web-shell 的真 daemon 冒烟实测：
    // attach 一个已取消的构建回 `stderr: ""` ⇒ 界面上只剩"退出码 1，它自己拒绝了"，
    // **没有任何细节**。所以这两条子命令把 stdout 也接成管道（有界读取），
    // stderr 为空时用它当原始输出；`run` 仍按老规矩丢弃 stdout（量级完全不同）。
    let capture_stdout = expect == SpawnExpect::ExitCode;
    command
        .args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        // stdout 丢弃：子进程的**构建进度**由 `~/.forge/history/` 与页面负责呈现，
        // daemon 的 stdout 不是它的出口（老实现同样丢了）。
        .stdout(if capture_stdout { std::process::Stdio::piped() } else { std::process::Stdio::null() })
        // 🔴 stderr 必须留着管道：它是"子进程起不来/立刻退出"时唯一能拿到的原因。
        // 老实现直接 `null`，于是重跑失败时**没有任何东西**能说明为什么（不只是看不见
        // ——接口还照样回 ok:true，见 `spawn_forge` 的第 4 步）。
        .stderr(std::process::Stdio::piped())
        // 预分配的 run id（见 `clientlog::INVOCATION_ID_ENV` 的注释：只走一跳）。
        .env(INVOCATION_ID_ENV, run_id);
    command
}

/// 起 forge 子进程的**唯一入口**（重跑现在走它；发起/取消/attach 的 UI 接口以后也走它）。
///
/// 顺序是刻意这样排的：
/// 1. 先校验 cwd —— 不存在 ⇒ [`SpawnForgeError::CwdMissing`]（409）。老实现直接
///    `current_dir(不存在的目录)`，得到 spawn ENOENT ⇒ 500 + 一行英文 errno
///    （`ui-app/README.md §7` 已知问题 2）。
/// 2. 预分配 run id、经 `FORGE_INVOCATION_ID` 交给子进程 —— 于是**调用方在子进程启动前就
///    拿到了 runId**，前端可以立刻乐观插入一行并用它关联（重跑接口不返回 jobId）。
/// 3. 起进程，等 `history/pending/<runId>/meta.json` 出现（见下面的判据注释）——
///    **窗口由调用方给**（`wait`），因为 `cancel`/`attach` 要按目标状态分档，
///    见 [`SPAWN_PENDING_WAIT_FINISHED_TARGET`]。
/// 4. 子进程在那一刻之前就退出 ⇒ 失败（附 stderr 摘要）；仍然活着 ⇒ 成功。
/// 5. 成功之后**必须**留一个后台线程把 stderr 抽干并 `wait()` 收尸 —— daemon 常驻，
///    丢掉 `Child` 会留僵尸，而没人读的管道写满 64KB 会把子进程卡死在 `write` 上
///    （两种都不报错，只是"构建慢慢不动了"，§㊽ 那一族）。
async fn spawn_forge(
    home: &Path,
    program: Option<&Path>,
    cwd: &Path,
    args: &[String],
    expect: SpawnExpect,
    wait: std::time::Duration,
) -> std::result::Result<SpawnedForge, SpawnForgeError> {
    if !cwd.is_dir() {
        return Err(SpawnForgeError::CwdMissing(cwd.display().to_string()));
    }
    let program = program.ok_or_else(|| {
        SpawnForgeError::Spawn("拿不到 forge 可执行文件路径".to_string())
    })?;

    // 🔴 目录已存在 ⇒ 换一个 id。不换的话"等它出现"这条判据会**立刻成立**（那是上一次
    // 运行的旧目录），于是接口在子进程什么都还没做时就回 `ok:true`——一次完美的假通过
    // （§91：坏探针专出讨喜答案）。撞名实际几乎不可能（毫秒戳+pid+序号），但这条检查的成本是零。
    let pending_dir = |run_id: &str| home.join("history").join("pending").join(run_id);
    let mut run_id = fresh_run_id();
    for _ in 0..16 {
        if !pending_dir(&run_id).exists() {
            break;
        }
        run_id = fresh_run_id();
    }

    let mut child = build_spawn_command(program, args, cwd, &run_id, expect)
        .spawn()
        .map_err(|err| SpawnForgeError::Spawn(format!("拉起 forge 子进程失败: {err}")))?;
    let pid = child.id();
    let mut stderr = child.stderr.take();
    let mut stdout = child.stdout.take();

    // `run` 的判据是 **meta.json** 而不只是目录：`list_jobs` 会跳过没有 meta.json 的目录
    // （「落了盘却列不出来等于没落」），只等目录会出现"接口说 ok、列表里没有它"的窗口。
    // 两者之间只隔一次原子写（`init_with_base` 里 create_dir_all 之后立刻 persist_meta）。
    // `cancel`/`attach` 的判据见 `SpawnExpect::ExitCode`（它们不建这个目录）。
    let deadline = std::time::Instant::now() + wait;
    loop {
        if expect == SpawnExpect::PendingRecord && pending_dir(&run_id).join(META_FILE).is_file() {
            break;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                let code = status.code();
                // `cancel`/`attach`：**退出码 0 就是成功**（做完就退是它们的正常形态）。
                // 少了这一支，qa 实测的那次误判就会原样复现（界面弹失败、实际已生效）。
                if expect == SpawnExpect::ExitCode && code == Some(0) {
                    break;
                }
                // 判"秒退"之前再确认一次落盘：子进程完全可能**写完 meta.json 紧接着
                // 就退出**（正常路径里它不会，但"写完了就死"与"没写就死"在 try_wait 这一
                // 步上长得一模一样）。少这一次确认，就会把一次**已经成功落盘**的运行
                // 报成失败——而失败信息里还带着一句说得通的理由（§82 那一族）。
                if expect == SpawnExpect::PendingRecord && pending_dir(&run_id).join(META_FILE).is_file() {
                    break;
                }
                let summary = read_output_summary(stderr.take(), stdout.take());
                return Err(SpawnForgeError::EarlyExit { code, stderr: summary });
            }
            // 还在跑：继续等。
            Ok(None) => {}
            // 问不到状态（极少见）：不据此下"它死了"的结论，接着等，超时那条分支会兜住。
            Err(_) => {}
        }
        if std::time::Instant::now() >= deadline {
            // 🔴 **超时且进程还活着 ⇒ 算成功**，不是失败。两个已定义的失败信号（起不来、
            // 起来了又立刻退出）都意味着"现在没有任何东西在跑"；而这里子进程**正在跑**
            // ——报失败会让用户以为这次操作没发生，而它其实已经开始（§㉞：说了但说错了
            // 比不说糟）。`run` 走到这一支只可能是落盘失败（HOME 不可写之类，`forge run`
            // 对那种情况本来就只警告不阻断）；`attach` 走到这一支是常态（构建还在跑）。
            eprintln!(
                "⚠ {args:?}：{wait:?} 内没等到终态信号（子进程 pid={pid} 仍在运行，按已发起处理）"
            );
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    // 后台收尾线程：抽干 stderr（子进程此后写的每一行都要有人读走）+ 收尸。
    // 用普通线程而不是 tokio 任务：`wait()` 是阻塞的，且这里就是要一个"与请求生命周期无关、
    // 一直陪子进程到退出"的执行体（daemon 的请求任务不能挂在这里）。
    let log_prefix = run_id.clone();
    std::thread::spawn(move || {
        use std::io::BufRead as _;
        // stdout 只可能是 cancel/attach 的（`run` 那条没接管道）——读掉即丢弃：它已经被
        // 记进响应的失败摘要（成功路径下也没别的用途），但**必须读**，否则写满管道会卡住子进程。
        if let Some(stdout) = stdout {
            for line in std::io::BufReader::new(stdout).lines() {
                if line.is_err() {
                    break;
                }
            }
        }
        if let Some(stderr) = stderr {
            for line in std::io::BufReader::new(stderr).lines() {
                match line {
                    Ok(line) => eprintln!("[forge {log_prefix}] {line}"),
                    Err(_) => break,
                }
            }
        }
        let _ = child.wait();
    });
    Ok(SpawnedForge { run_id, pid })
}

/// 子进程提前退出时读它已经写下的输出（有上界），供接口回给前端。
/// 走到这里时子进程已经退出 ⇒ 管道到 EOF，`read_to_end` 不会阻塞，也不会有人再往里写。
///
/// 🔴 **stderr 为空时退到 stdout**：`cancel`/`attach` 的人话走 `human_stdout`（见
/// `build_spawn_command` 里那段注释），只读 stderr 会让"attach 一个已取消的构建"这档
/// 变成"退出码 1、没有任何细节"（dev-web-shell 真 daemon 冒烟实测的那一格）。
/// 两者都读到就只用 stderr（`run` 的路径没有 stdout 管道，行为不变）。
///
/// ⚠️ **将来可能出现"两条都不是空"的形态，那时这个二选一会丢信息、要改成拼接**
/// （team-lead 2026-09-12 记账）：今天的实测是两者互斥——`cancel`/`attach` 的
/// `human_stdout` 文案与 `cli/failure.rs` 的 stderr 诊断不会同时出现。但只要有人往
/// stderr 加一句噪声（进度、警告），结论就只剩噪声、`stdout` 里那句真正的原因被整个丢掉，
/// **而失败形态是"字段非空、内容不对"**，比空串更难发现（§91 那一族）。
/// ⇒ 判据不是"现在会不会同时有"，是"**加了那句噪声之后，这个函数会不会响**"——不会响。
fn read_output_summary(
    stderr: Option<std::process::ChildStderr>,
    stdout: Option<std::process::ChildStdout>,
) -> String {
    use std::io::Read as _;
    let read = |mut pipe: Option<Box<dyn std::io::Read>>| -> String {
        let Some(pipe) = pipe.as_mut() else {
            return String::new();
        };
        let mut buf = Vec::new();
        let _ = pipe.take(SPAWN_STDERR_SUMMARY_LIMIT as u64).read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).trim().to_string()
    };
    let from_stderr = read(stderr.map(|s| Box::new(s) as Box<dyn std::io::Read>));
    if !from_stderr.is_empty() {
        return from_stderr;
    }
    read(stdout.map(|s| Box::new(s) as Box<dyn std::io::Read>))
}

/// 起子进程后「算不算成功」的判据——**按子命令分**（§67：同一个动作有 N 个调用点，
/// 其中一处对，不代表另两处对）。
///
/// 🔴 为什么不能一律"等 pending 目录出现"：那**只是 `run` 的产物**。`cancel` 不落历史、
/// `attach` 直接写 `history/<jobId>/`（见 `file_sink::init_for_job`）——两者**永远不建
/// pending 目录**。于是子进程正常做完、以退出码 0 退出时，旧判据把它读成"还没开始"，
/// 接口回 500 而**操作其实已经生效**：界面弹失败提示，实际取消成功 / 实际已经接上
/// （qa 2026-09-11 端到端实测，§㉞ 那一族：说了但说错了比不说糟）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpawnExpect {
    /// `run`：等 `history/pending/<runId>/meta.json` 出现（runId 在子进程启动前就定好了）。
    PendingRecord,
    /// `cancel` / `attach`：**看退出码**——退出码 0 ⇒ 成功；非 0 ⇒ 失败（附 stderr 摘要）；
    /// 到窗口结束还活着 ⇒ 也算成功（"已经跑起来了"）。
    ///
    /// 为什么两者能用同一条：`forge cancel` 是短命令（实测秒级），而 `forge attach` 对**已结束**
    /// 的构建会立刻成功退出（qa 实测 EXIT=0 + "✓构建完成"）、对还在跑的构建则一直存活到构建结束。
    /// 两种形态都被这条判据覆盖：退出 0 是成功、还活着也是成功。
    ///
    /// ⚠️ 窗口**按目标状态分档**（完整推导在 [`SPAWN_PENDING_WAIT_FINISHED_TARGET`] 的注释里）：
    /// 目标**仍在跑** ⇒ 用 [`SPAWN_PENDING_WAIT`]（2s），**不等 attach 跑完**——那可能是几十分钟，
    /// 请求会一直挂着；2s 之后回 `ok` 的含义是"已经发起"，界面按设计显示「取消中…」并轮询到终态
    /// （30 秒无终态再恢复按钮）。目标**已终态** ⇒ 用长窗口（那次只是收尾/回放、秒级有界），
    /// 于是调用方能拿到**真结果**而不是一个"已发起"。
    ExitCode,
}

/// [`spawn_forge`] 成功时的返回值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SpawnedForge {
    /// 预分配的运行 id（= 子进程 `history/pending/<它>/` 的目录名）。
    pub(crate) run_id: String,
    /// 子进程 pid（仅供展示与排查，**不是**关联键——关联键是 runId）。
    pub(crate) pid: u32,
}

/// [`spawn_forge`] 的失败。status/message 在这里成对定义，避免"哪里返回 500、哪里返回 409"
/// 的判断散在调用点（后续发起/取消/attach 复用同一个函数时不会再各判一遍）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SpawnForgeError {
    /// cwd 不存在或不是目录 ⇒ 409（是"当前状态不允许"，不是服务端故障）。
    CwdMissing(String),
    /// 起进程这一步本身失败（拿不到自己的 exe、fork/exec 失败）⇒ 500。
    Spawn(String),
    /// 子进程在落出 pending 目录前就退出了 ⇒ **按它自己的退出码分档**（见 [`Self::status`]：
    /// 2/1 ⇒ 409、4 ⇒ 503、其余 ⇒ 500），+ stderr 摘要。
    EarlyExit { code: Option<i32>, stderr: String },
}

impl SpawnForgeError {
    /// 失败 → HTTP 状态码。**判据是子进程自己的退出码分类**（`cli::ExitCode` 那套，
    /// 定义在 `cli/mod.rs`，那里写明每个码"是不是确定性否决、重试会不会成功"）：
    ///
    /// | 退出码 | 含义（取自 `cli::ExitCode` 的文档注释） | HTTP |
    /// |---|---|---|
    /// | 2 `Usage` | **确定性否决，重试必定再败**——未注册、job 不属于本设备、**job 已是终态**、产物已回收… | **409 Conflict** |
    /// | 1 `RemoteFailure` | 远端构建本身失败（对 cancel/attach：目标构建的结局就是失败/已取消） | **409 Conflict** |
    /// | 4 `NotReady` | 请求合法、目标此刻不存在，**稍后重试会成功** | **503 Service Unavailable** |
    /// | 3 `Infra` / 信号 / 未知 | 传输层错误、连不上、协议假设被打破 | 500 |
    ///
    /// 🔴 **为什么必须这么分**（qa + dev-web-shell 2026-09-12 一起指出）：原来一律 500，
    /// 而"cancel 一个已成功的构建"其实**一切正常、只是调用方的前提不成立**（构建已经终态）。
    /// 任何按状态码分支的客户端会把这种**业务拒绝**当成**服务端故障**去重试——重试当然还是
    /// 一样的拒绝。⚠️ 而这与另一件事无关：`6b77f5f4` 修的是"操作明明成功了却报失败"
    /// （判据用错），**这里是"确实被拒绝，但用 5xx 表达状态冲突"**，两条不要合并（qa 特意强调）。
    ///
    /// ⚠️ 2 这个码在枚举里同时覆盖"配置/用法错误"和"状态冲突"两类（见 `cli::ExitCode::Usage`
    /// 的注释），所以 409 是"确定性否决"这个**共同点**的表达，不是"状态冲突"的精确表达；
    /// 真正的用户可见语义在响应体里（`error` + `exitCode` + 原始输出），状态码只给
    /// "该不该重试"这一个判断用。
    fn status(&self) -> StatusCode {
        match self {
            // cwd 这个前提不成立（这条本来就该是 409）。
            Self::CwdMissing(_) => StatusCode::CONFLICT,
            // 起进程这一步本身失败 ⇒ 真的是服务端故障。
            Self::Spawn(_) => StatusCode::INTERNAL_SERVER_ERROR,
            Self::EarlyExit { code, .. } => match *code {
                Some(2) | Some(1) => StatusCode::CONFLICT,
                Some(4) => StatusCode::SERVICE_UNAVAILABLE,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            },
        }
    }

    fn message(&self) -> String {
        match self {
            Self::CwdMissing(cwd) => {
                format!("工作目录不存在或不是一个目录：{cwd}（这条历史记录的工作目录已被删除或移动，无法重跑）")
            }
            Self::Spawn(err) => err.clone(),
            Self::EarlyExit { code, .. } => {
                // ⚠️ **不把 stderr 拼进这句人话**（2026-09-12 改）：原来拼了（"…。stderr：\n{stderr}"），
                // 于是同一个信息在响应里出现两遍——拼进来的那份还带换行，进 toast 会被渲染成
                // 一段突兀的裸日志；而不拼又会让人以为"没有细节可看"。正确分工是：
                //   `error` = **一句人话**（做什么用）；`stderr` = **原始事实**（排查用）。
                // 与 `cli::failure` 的分工同一条纪律（§㊵：打印原始事实 + 打印结论，别只打结论）。
                // ⚠️ 消费方**必须**把 `stderr` 渲染出来（折叠/详情位），否则用户会丢掉
                // `ALREADY_TERMINAL` 这类只有 stderr 里才有的机器码——已在给前端的契约说明里写明。
                let code = code.map(|c| c.to_string()).unwrap_or_else(|| "被信号杀死".to_string());
                format!("forge 进程启动后立刻退出（退出码 {code}），这次操作没有完成")
            }
        }
    }

    /// 失败响应的 JSON 体：`{ok:false, error, …}`——与成功体的 `{ok:true,…}` 同一个形状，
    /// 前端不必为错误分支写另一套解析。
    ///
    /// 🔴 `exitCode` / `stderr` 只在 [`Self::EarlyExit`] 上出现，语义是**「子进程跑起来了、
    /// 在做出成功信号之前就退出了」**——与"请求没送到 / 起不来"（`Spawn`）是两类事，靠
    /// `exitCode` 在不在来区分。⚠️ 因此 `exitCode` **可能是 0**（"干净退出但没做成事"，
    /// 例如 `forge run` 因 HOME 不可写而没能落盘、只在 stderr 警告后继续）：**消费方判"它自己
    /// 拒绝了这次操作"要看 `exitCode != 0`，不要只看字段在不在**（前端 `dev-web-shell`
    /// 2026-09-12 问到的正是这一格）。
    fn body(&self) -> Value {
        let (error_code, params) = match self {
            Self::CwdMissing(cwd) => ("CWD_MISSING", serde_json::json!({"cwd": cwd})),
            Self::Spawn(_) => ("SPAWN_FAILED", serde_json::json!({})),
            Self::EarlyExit { code, .. } => ("PROCESS_EARLY_EXIT", serde_json::json!({"exitCode": code})),
        };
        let mut body = failure_body_with_code(self.message(), error_code, params);
        if let Self::EarlyExit { code, stderr } = self {
            body["exitCode"] = code.map(Value::from).unwrap_or(Value::Null);
            body["stderr"] = Value::String(stderr.clone());
        }
        body
    }

    fn into_response(self) -> Response {
        (self.status(), Json(self.body())).into_response()
    }
}

/// **写端点失败响应的唯一构造点**：`{ok:false, error}` —— 与 [`SpawnForgeError::body`] 同一形状。
///
/// 🔴 **为什么要有这个函数**（2026-09-12）：在这之前，**同一个端点的失败体有两种形态**——
/// 走 `spawn_forge` 的那档是 JSON，早退的检查（`JobAccessError` / `rerun_argv` / CSRF 闸）
/// 是**纯文本**。消费方只好"两种都试"，而**按状态码写死一句文案**的用法会给出错理由
/// （§㉞：说了但说错了比不说糟——`rerun` 的 409 有三种成因，dev-web-shell 实测到用户被告知
/// "那条构建没有可重跑的 command"，而真相是**工作目录被删了**，下一步动作完全不同）。
/// 并入这一个构造点之后，**写端点的失败体只有一种形态**（§67：同一个动作的 N 个调用点形态一致）。
fn failure(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(failure_body(message))).into_response()
}

/// [`failure`] 的**带码版本**：这一档的成因有明确名字时用它，而不是套通用码。
///
/// 🔴 **为什么要有它**（2026-09-15 真机验收抓到的缺陷）：`REQUEST_FAILED` 是**通用**码，
/// 前端 `localizedError` 给它的文案是"请求被拒绝（HTTP 409）"——既说不出成因、也给不出
/// 下一步。而预检这一层有两档成因的**下一步动作完全不同**：
///
/// | 成因 | 用户该做什么 |
/// |---|---|
/// | 整机范围、一份日志都没有 | 先去跑一次构建（`forge run` / `forge pull`）产生日志 |
/// | 这条构建在本机没有日志 | 改成整机范围，或在本机重跑这条构建 |
///
/// 压成同一个通用码之后，界面只剩两条路认它们：**猜 HTTP 状态码**（哪天有别的 409 就会
/// 静默说错，§㉞「说了但说错了」）或**匹配服务端那句中文散文**（把文案当协议用）。
/// 两条都不该走 ⇒ 给它们各自的稳定码，让分档由**构造**保证（§㊽、§67：同一个动作的 N 个
/// 调用点形态一致）。
fn failure_with_code(status: StatusCode, message: impl Into<String>, code: &str, params: Value) -> Response {
    (status, Json(failure_body_with_code(message.into(), code, params))).into_response()
}

/// 失败体的**基础形状** `{ok:false, error}`——**唯一构造点**。`SpawnForgeError::body()`、
/// [`failure`] 与 [`failure_with_code`] 都从这里起步（`SpawnForgeError` 再往上面追加
/// `exitCode` / `stderr` 两个字段）。
///
/// 🔴 **为什么值得单独抽出来**（2026-09-12）：在这之前是**两处各写一遍**
/// `json!({"ok": false, "error": …})`——它们靠"约定一致"而不是"由构造保证"。
/// 而这恰好被当场撞上：dev-web-shell 复核时据"三档同属一个 `SpawnForgeError::into_response`"
/// 推断"验一档即代表三档"——**那个推断是错的**（三档其实走**两个**构造点：`CwdMissing` 走
/// `SpawnForgeError`，另两档走 `failure()`），只是两边形状恰好相同。
/// 抽成一个之后，那句话才**真的**成立（§㊽：把"靠约定一致"变成"由构造保证"——
/// 假设改动的人完全不知道这条纪律，他改一处也不会让另一处漂移）。
fn failure_body(message: impl Into<String>) -> Value {
    let message = message.into();
    failure_body_with_code(message.clone(), "REQUEST_FAILED", serde_json::json!({"message": message}))
}

/// 浏览器消费的稳定错误契约。`error` 保留兼容旧客户端的人话，`errorCode` 与
/// `errorParams` 是本地化真相源，`diagnostic` 保留服务端原始诊断供用户展开查看。
fn failure_body_with_code(message: String, code: &str, params: Value) -> Value {
    serde_json::json!({
        "ok": false,
        "error": message,
        "errorCode": code,
        "errorParams": params,
        "diagnostic": message,
    })
}

// ⚠️ **判据是"是不是同一份契约"，不是"像不像"**（2026-09-12）。全仓还有同形的两处，
// 但它们**分属两套契约**，所以处置相反：
//   - `daemon/protocol.rs` 的 `err_response()` ↔ `cli/debug.rs`（daemon 未运行时那一支）
//     ⇒ **同一份契约**（daemon ↔ CLI 的 IPC：debug.rs 成功支把响应 `println!("{resp}")` 原样透传，
//     失败支是 CLI **代替 daemon** 发同一个信封）⇒ **应当共用那一个构造点**，已改过去。
//   - 上面这一对 ↔ 本函数 `failure_body()`
//     ⇒ **不是同一份契约**（消费者是**浏览器/插件**，不是 CLI 自己；两套可以各自演化）
//     ⇒ **不要合并**：合并 = 让"改 UI 的失败体"悄悄改掉 IPC 的失败体，且不会有任何东西报错
//     （CLAUDE.md §109 那一族：依赖了一个**不为这件事存在**的东西）。
// ⇒ 一句话：**两处同形，一处该合、一处不该合——区别只看契约，不看长相。**

/// 写端点被 CSRF 闸拦下时的响应——**5 个调用点共用这一句**（`rerun` / `builds` / `cancel`+`attach`
/// / `reveal` / 历史清理），所以它单独一个函数：策略在 `same_origin_write`，文案只在这里。
///
/// ⚠️ **点名这两个头不削弱安全模型**：CSRF 的防线是「跨站页面**设不上**自定义头 + 带不出
/// `Sec-Fetch-Site: same-origin`」，不是"头的名字是秘密"。它们本来就写在模块头、README 与
/// `ui-app/src/lib/api.ts` 里。
/// ⚠️ 补这句「从本页操作请刷新后重试 / 脚本直调请补上这两个头」是因为**原本文案只说缺什么、
/// 没说下一步**；而 dev-web-shell 2026-09-12 删掉了界面上原来那句指路（"勿用脚本直调"）——
/// 那句指路属于服务端口径，不该由界面猜着兜，所以补到这里来。
fn csrf_forbidden() -> Response {
    failure(
        StatusCode::FORBIDDEN,
        "缺少写端点要求的同源凭据（需要 `Sec-Fetch-Site: same-origin` 与自定义头 `X-Forge-UI`）\
——从本页操作请刷新后重试；直接用脚本调这套接口请补上这两个头",
    )
}

/// 写端点的两道 CSRF 闸（模块头）：`Sec-Fetch-Site: same-origin` + 自定义头 `X-Forge-UI`。
/// 跨站表单/简单请求带不了这两样，缺一不可（§㊾：两条防线漏掉的是不同的错）。
fn same_origin_write(headers: &HeaderMap) -> bool {
    let same_origin = headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .map(|v| v == "same-origin")
        .unwrap_or(false);
    same_origin && headers.contains_key("x-forge-ui")
}

/// 重跑要重放的参数（`forge` 之后的那串）。
///
/// 优先 `meta.forgeArgv`（当初那条命令行的原样记录）；旧记录没有它 ⇒ 兜底 `["run", …command]`。
/// 🔴 兜底里的 `run` **不是可有可无的润色**：`34a3dfad`（2026-09-04）起「提交构建」只能由显式
/// 子命令触发，丢掉它会让重跑起一个必然失败的进程（`unrecognized subcommand`）——那正是本阶段
/// 要修的那个缺陷，兜底路径必须同样遵守，否则旧记录重跑仍然坏（§㊻：这条兜底路径的第一次
/// 真正执行就是它被写下的这一次）。
fn rerun_argv(meta: &Value) -> Option<Vec<String>> {
    if let Some(argv) = meta["forgeArgv"].as_array() {
        let argv: Vec<String> = argv
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        if !argv.is_empty() {
            return Some(argv);
        }
    }
    let command: Vec<String> = meta["command"]
        .as_array()?
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    if command.is_empty() {
        return None;
    }
    let mut argv = Vec::with_capacity(command.len() + 1);
    argv.push("run".to_string());
    argv.extend(command);
    Some(argv)
}

/// 重跑（写端点，鉴权中间件之外还有两道 CSRF 闸，见模块头）：
/// 重放 meta.json 里记录的那条 `forge` 命令行（`forgeArgv`；旧记录兜底 `run` + `command`），
/// 工作目录用 meta 里的 cwd——**不接受任何自由输入**（SPEC 红线：token 泄漏 = 重跑你自己的
/// 构建，这条约束靠「没有自由输入」成立，不是靠 token 保密）。
///
/// 与老实现的三处差别（docs/client/13 §四 阶段 0.4）：
/// 1. 命令来源从 `command` 换成 `forgeArgv`（前者只是**远端命令**，直接从它起重跑是坏的；
///    `--task` 发起的构建更是 `command` 为空 ⇒ 老实现一律 409）。
/// 2. 走 [`spawn_forge`]：先校验 cwd（409）、等子进程真的落盘再回 ok，stderr 不再丢进
///    黑洞——老实现起完进程立刻回 `ok:true`，进程就算当场死掉也照样说成功。
/// 3. 返回 `{ok, runId, spawnedPid}`：前端拿 runId 关联乐观插入的那一行。
async fn rerun(
    State(state): State<Arc<UiState>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !same_origin_write(&headers) {
        return csrf_forbidden();
    }
    let (_dir, meta) = match open_job(&state.home, &id) {
        Ok(found) => found,
        Err(err) => return err.into_response(),
    };
    let Some(argv) = rerun_argv(&meta) else {
        // 这是 `rerun` 的 409 的**第三种**成因（另两种见 `JobAccessError::NoCwd` 与
        // `SpawnForgeError::CwdMissing`）；三种都走同一种响应形态之后，消费方才不用"按状态码猜原因"
        // ——**它必须读 `error` 字段**（2026-09-12，dev-web-shell 的界面已按这个前提改）。
        return failure(
            StatusCode::CONFLICT,
            "meta 里没有可重跑的命令（这条记录既没有 forgeArgv 也没有 command）",
        );
    };
    let cwd = match job_cwd(&meta) {
        Ok(cwd) => cwd,
        Err(err) => return err.into_response(),
    };
    spawn_and_report(&state, &cwd, &argv, SpawnExpect::PendingRecord, SPAWN_PENDING_WAIT).await
}

// ── 排障：上报诊断报告 / 本机自检（2026-09-15，设计稿 §11）────────────────────
//
// 两块**互不依赖**的能力，界面上是抽屉里两张卡片（但共用同一批端点族）：
//  · **上报**（`/api/report*`）：把本机日志打包上传，成功后给一个 reportId 供复制；
//  · **自检**（`/api/selftest`）：只在本机读一遍，什么都不上传。
//
// ## 为什么上报走「本服务端内部直接调用」而不是 spawn `forge report` 子进程
// 设计稿 §7 那条红线写的是「写端点只 spawn `forge` 子进程」，但**它自己 §9.5 给同一类操作
// 定了相反的做法**（`forge history rm` 与 `DELETE /api/jobs/{id}` 是同一实现、UI server
// 直接调库函数）。判据是这次要的那条承诺：**「取消上传不动本地日志」**。
// spawn 子进程的话，"取消"要么 SIGTERM 一个正在写网络流的子进程（它已经读过的本地日志
// 一个字节都不会动，但**证据在子进程的 stderr 里**，而那个东西没有地方给它），要么只能
// 假装取消（界面上停了、后台还在传）。内部调用则是 `abort()` 掉一个 future——**语义与界面
// 上的话严格一致**，而且打包/上传的编排与 CLI 是同一份（`report::upload`），不会漂移。
//
// ## 五个端点各自的作用（**别把它们合成一个**）
// - `GET  /api/report/preview`  —— 按钮**按下之前**要显示的东西：范围、打包清单、预估大小、
//   有没有 token。少了它，"打包清单在按钮上方明写"就只能是写死的假清单。
// - `POST /api/report`          —— 起一个后台任务，回 `taskId`。**不在这里阻塞**：一次
//   200MB 的上传要几十秒，浏览器的 fetch 挂在那儿既拿不到进度也没法取消。
// - `GET  /api/report/{taskId}` —— 轮询进度 / 终态。**轮询而不是 SSE**：进度只有两三个字段、
//   生命周期只有几十秒，为它开第三条 SSE 通道（以及前端那条 EventSource 的世代守卫）不划算。
// - `POST /api/report/{taskId}/cancel` —— 中止。
// - `POST /api/selftest`        —— 自检（**两种范围都不要它**：它只读本机）。

/// `POST /api/selftest` 与 `POST /api/report` 共用的请求体：**只有一个可选字段**。
///
/// `deny_unknown_fields`：字段名打错时**报错**而不是静默忽略——静默忽略在这里的表现是
/// 「它拿去给整机报告打包了」，而用户以为自己选的是这条构建（`BuildRequest` 同一条理由）。
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DiagScopeRequest {
    /// 挂在哪条构建上 / 用哪个工作目录做自检。不传 = 不带 job 的那一档。
    #[serde(default)]
    job_id: Option<String>,
}

/// 解析一个**可选**的 JSON 体：空体 = 全部字段取默认值。
///
/// ⚠️ **不用 `Option<Json<T>>`**：它在"体是空的"和"体是坏 JSON"两种情况下都给出 `None`
/// ⇒ `deny_unknown_fields` 的报错在第二种情况下被吞掉，用户看到的是"它按默认值办了"。
/// 这两种情况必须分开（一个是合法调用，一个是调用方的错）。
fn parse_diag_scope(body: &[u8]) -> std::result::Result<DiagScopeRequest, DiagScopeParseError> {
    if body.is_empty() {
        return Ok(DiagScopeRequest { job_id: None });
    }
    serde_json::from_slice(body).map_err(DiagScopeParseError)
}

/// [`parse_diag_scope`] 的失败形态：**只有一种**（体不是合法 JSON）。
///
/// 🔴 **为什么不直接把 `Response` 当 `Err` 变体**（2026-09-15 CI 的 `clippy-rust` 抓到）：
/// `axum::http::Response<Body>` ≥ 128 字节，`clippy::result_large_err` 在 `-D warnings`
/// 下**直接让编译失败**——而这一层在此之前从没跑过 clippy，所以本地一直是绿的。
/// ⚠️ **光把 `Response` 装箱（`Box<Response>`）只是把这个尺寸挪到堆上**，没解决"错误类型在
/// 描述 HTTP 形态"这件事本身。这里照本 crate 既有的写法走（[`JobAccessError`] 与
/// `SpawnForgeError` 都是这样）：**错误类型只描述"错成什么样"**，`Res`→HTTP 的转换留在
/// [`DiagScopeParseError::into_response`] 这一个地方。
struct DiagScopeParseError(serde_json::Error);

impl DiagScopeParseError {
    fn into_response(self) -> Response {
        failure(
            StatusCode::BAD_REQUEST,
            format!("请求体不是预期的形状（只接受 {{\"jobId\": \"…\"}}）：{}", self.0),
        )
    }
}

/// 一次诊断调用的**产物**：信封（给界面）+ 那句人话（给上报的包与终端）。
///
/// 两者都来自同一个 `render_diagnosis(&outcome)`——**不是两次渲染**，所以它们不可能不一致。
struct ProjectDiagnosis {
    /// `{status, message, diagnosis}`，即 [`render_diagnosis`] 的 `to_json()`。
    envelope: Value,
    message: String,
}

/// 在某个工作目录里跑一次连通性自诊断并渲染。
///
/// 取参三步（`ProjectConfig::discover` → `token_and_manager_url` → `diagnose_current_project`）
/// 的失败**一律压进那个 `Err`**，于是调用方看到的是"诊断没能完成 + 原因"，**绝不抛 HTTP 500**
/// ——"这台机器没配 manager 地址"显示成"服务端崩了"会让用户去查一个不存在的问题。
///
/// ⚠️ **与 `forge debug network` 的差别只在"取参失败怎么报"**：CLI 把"不在工程内"与"工程在但
/// 没配 token"分成 `Usage` / `Infra` 两种退出码、各打各的文案（脚本要按退出码分流），而界面
/// 上两者都是"这次没测成"（前端那八档里的 `failed`，会把原因原样显示给用户）。
/// **诊断本体、三态映射、结论文案仍然是同一份**（`diagnose_current_project` /
/// `render_diagnosis`），没有第二份实现。
async fn diagnose_in_project(cwd: &Path) -> ProjectDiagnosis {
    let outcome = async {
        let (_project_root, project) = ProjectConfig::discover(cwd)
            .with_context(|| format!("读取 {}/.forge/config.toml 失败", cwd.display()))?;
        let (token, manager_url) = project.token_and_manager_url()?;
        let manager = ManagerClient::new(manager_url);
        diagnose_current_project(&manager, &token).await
    }
    .await;
    let report = render_diagnosis(&outcome);
    ProjectDiagnosis { envelope: report.to_json(), message: report.message }
}

/// `POST /api/selftest` —— 本机自检（设计稿 §11.3）。
///
/// **按写端点的规格做**（POST + 两道 CSRF 闸）：它不改任何服务端状态，但会**真的发出站网络
/// 请求**（manager `/healthz` + 对 relay 目标做 TCP 探测）。本机 UI server 只 bind 127.0.0.1，
/// 任何网页都能对它发简单请求；一个不带闸的"能触发本机出站探测"的入口等于把用户的机器变成
/// 一个（弱）扫描器。判据是"这个请求有没有副作用"，不是"它改不改数据库"。
///
/// **工作目录的来源**（决定了 manager / 当前工程 / git 三行）：
/// - 给了 `jobId` ⇒ 走 [`open_job`] 的路径安全闸（与 rerun/cancel/attach 同一条信任基础），
///   用 `meta.cwd`；
/// - 没给 ⇒ 退到 [`crate::selftest::latest_record`]（历史里 `startedAt` 最新的那条），
///   **并把"这是退来的"写进结果**（`ProjectSource::LatestRecord`）。
///   ⚠️ 退这一步是**故意的**：顶栏那个入口经常在没有选中任何构建时被点开，而"manager 能不能
///   连上"恰恰是自检里最有用的一行——没有它，那一栏就只剩版本号和磁盘占用。**但它必须自曝
///   身份**，否则用户会以为自己看的是当前选中那条的工程（§㉞：说了但说错了比不说糟）。
///
/// **永远返回 200 + `ok: true`**（除非 CSRF 不过或 `jobId` 是错的）：三态（跑出结论 / 本平台
/// 不支持 / 没跑成）都在 `network` 那个信封里，由 [`render_diagnosis`] 决定。把"没跑成"变成
/// 一个 HTTP 500 会让界面上那八档全部塌成一句"服务端错误"。
async fn selftest(State(state): State<Arc<UiState>>, headers: HeaderMap, body: Bytes) -> Response {
    if !same_origin_write(&headers) {
        return csrf_forbidden();
    }
    let req = match parse_diag_scope(&body) {
        Ok(req) => req,
        Err(err) => return err.into_response(),
    };

    // 显式指定的那条记录 —— 路径安全闸在 `open_job` 里（`safe_job_id`）。
    let selected = match req.job_id.as_deref() {
        Some(id) => match open_job(&state.home, id) {
            Ok((_dir, meta)) => match job_cwd(&meta) {
                Ok(cwd) => Some((id.to_string(), cwd, crate::selftest::ProjectSource::Selected)),
                Err(err) => return err.into_response(),
            },
            Err(err) => return err.into_response(),
        },
        None => None,
    };
    let fallback = if selected.is_none() {
        crate::selftest::latest_record(&state.home).map(|(id, cwd)| (id, cwd, crate::selftest::ProjectSource::LatestRecord))
    } else {
        None
    };
    let resolved = selected.or(fallback);

    let project = resolved.as_ref().map(|(job_id, cwd, source)| crate::selftest::ProjectContext {
        source: *source,
        job_id,
        cwd,
    });

    // 网络那一行：跑在同一个工作目录上（relay 列表与 manager 地址都随工程走）。
    // 没有工作目录时**如实报一条 failed**，而不是跳过这一行——跳过与"这项本来就没有"同形
    // （§108），而且用户会以为自检"全都正常"。
    let diagnosis = match project.as_ref() {
        Some(ctx) => diagnose_in_project(ctx.cwd).await,
        None => diagnose_in_project_unavailable(),
    };

    Json(crate::selftest::run(&state.home, project, diagnosis.envelope, now_ms()).await).into_response()
}

/// 没有工作目录时的诊断结论：一条走 `render_diagnosis` 的 `failed`——**不跳行、不编结论**。
fn diagnose_in_project_unavailable() -> ProjectDiagnosis {
    let outcome: std::result::Result<Option<forge_proto::network_diag::Diagnosis>, anyhow::Error> =
        Err(anyhow::anyhow!(
            "这台机器上还没有可用的构建记录，取不到工作目录——manager 地址与 relay 探测目标都随工程走"
        ));
    let report = render_diagnosis(&outcome);
    ProjectDiagnosis { envelope: report.to_json(), message: report.message }
}

/// `GET /api/report/preview?jobId=` —— 上报按钮**按下之前**要显示的东西。
///
/// 设计稿要求「打包清单在按钮上方明写」，而清单必须是真的（哪份日志、多少字节、上限是多少），
/// 不能是写死的假清单——所以它是一个端点，不是前端常量。
///
/// **用 GET 不用 POST**：它只读本机文件、没有任何副作用（连出站探测都没有），而且不写任何
/// 状态。写端点的两道 CSRF 闸挡的是"别人能不能借你的浏览器**做**一件事"，这里没有可做的
/// 事；cookie（SameSite=Strict）+ Host 校验仍然是入口条件（`auth_middleware`）。
async fn report_preview(
    State(state): State<Arc<UiState>>,
    AxumQuery(params): AxumQuery<ReportScopeQuery>,
) -> Response {
    let scope = match resolve_report_scope(&state.home, params.job_id.as_deref()) {
        Ok(scope) => scope,
        Err(err) => return err.into_response(),
    };
    let (has_token, token_origin, token_reason) = probe_token(&scope);
    Json(serde_json::json!({
        "ok": true,
        "scope": scope.to_json(),
        "hasToken": has_token,
        "tokenOrigin": token_origin,
        "blockedReason": token_reason,
        "files": scope.files(),
        "bytes": scope.estimate_bytes(),
        // 413 的阈值必须能在界面上说出来（设计稿 §11.4 点名的一条）：这里是**唯一**的数值
        // 来源（`bundle::SERVER_MAX_BYTES`），前端不写死一个 200MB。
        "limitBytes": crate::report::bundle::SERVER_MAX_BYTES,
    }))
    .into_response()
}

/// `GET /api/report/preview` 的查询参数。
///
/// ⚠️ 这里**没有** `deny_unknown_fields`（`serde` 的 `Query` 反序列化对它不适用，加了解析会
/// 直接失败）：多一个查询参数不是错误，而且 `jobId` 是唯一的字段，没有"写错字段名"的空间。
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReportScopeQuery {
    #[serde(default)]
    job_id: Option<String>,
}

/// 一次上报的**范围**（本次请求要打包哪些东西）。
///
/// 两种范围对应 `forge report` 的两种调用形态，**内容不同，不是同一个东西加个开关**：
/// - `Job`：挂在这条构建上。日志 = 该 jobId 的客户端日志，另带该工程的 `config.toml`；
/// - `Machine`：不挂构建。日志 = 本机最近一次运行的日志，**包里没有工程配置**
///   （`forge report` 不带参数时用的是"当前目录的工程"，而常驻 daemon 的 cwd 与用户那次
///   运行无关 ⇒ 这里宁可不带，也不去猜一个工程）。这一条差别**在界面上明写**。
struct ReportScope {
    kind: &'static str,
    /// 只有 `Job` 档有。
    job_id: Option<String>,
    log_path: PathBuf,
    /// 工程根（`Job` 档才有；`Machine` 档是 `None`）。
    project_root: Option<PathBuf>,
}

impl ReportScope {
    fn to_json(&self) -> Value {
        serde_json::json!({
            "kind": self.kind,
            "jobId": self.job_id,
            "logPath": self.log_path.display().to_string(),
            "logName": self.log_path.file_name().map(|n| n.to_string_lossy().to_string()),
        })
    }

    /// 界面上「这次会打包」那一段的清单。**名字与说明都在这里**，前端只负责排版——
    /// 前端再拼一遍的话，"清单里写了什么"与"实际打了什么"迟早分家。
    fn files(&self) -> Value {
        let mut files = vec![serde_json::json!({
            "name": "client.log",
            "note": "本次运行的完整客户端日志（不受 RUST_LOG 门控；不含终端 println!/eprintln! 的内容）",
        })];
        let meta_name = self
            .log_path
            .file_stem()
            .map(|s| format!("{}.meta.jsonl", s.to_string_lossy()))
            .unwrap_or_else(|| "*.meta.jsonl".to_string());
        files.push(match self.kind {
            "job" => serde_json::json!({
                "name": meta_name,
                "note": "这条记录下所有独立进程留下的结构化上下文（命令行 / 版本 / 身份 / 传输选路 / 同步结果 / 各阶段耗时）",
            }),
            _ => serde_json::json!({
                "name": meta_name,
                "note": "本机最近一次运行的命令行 / 版本 / 身份 / 传输选路 / 同步结果 / 各阶段耗时",
            }),
        });
        files.push(match (self.kind, self.project_root.is_some()) {
            ("job", true) => serde_json::json!({
                "name": "host + .forge/config.toml",
                "note": "主机名 / endpointId / manager_url / network_mode / git HEAD 与 dirty / 工程配置原文",
            }),
            _ => serde_json::json!({
                "name": "host",
                "note": "主机名 / endpointId。**这一档包里没有工程配置**（没挂构建时不猜是哪个工程）",
            }),
        });
        Value::Array(files)
    }

    /// 预估大小。**是"读盘前的下界"，不是打包结果**——真正的长度只有 `pack` 之后才知道，
    /// 界面上说的是「预估」，不承诺。
    fn estimate_bytes(&self) -> u64 {
        let log = std::fs::metadata(&self.log_path).map(|m| m.len()).unwrap_or(0);
        let meta = std::fs::metadata(crate::report::meta::meta_path_for_log(&self.log_path))
            .map(|m| m.len())
            .unwrap_or(0);
        let config = self
            .project_root
            .as_ref()
            .and_then(|root| std::fs::metadata(root.join(".forge").join("config.toml")).ok())
            .map(|m| m.len())
            .unwrap_or(0);
        log + meta + config
    }
}

/// 解析上报范围。**客户端只给 `jobId`**，日志路径、工程根全部由服务端解析——
/// 与其它写端点同一条口径（不接受任何自由输入）。
fn resolve_report_scope(
    home: &Path,
    job_id: Option<&str>,
) -> std::result::Result<ReportScope, ReportScopeError> {
    match job_id {
        Some(id) => {
            let (_dir, meta) = open_job(home, id).map_err(ReportScopeError::Job)?;
            let cwd = job_cwd(&meta).map_err(ReportScopeError::Job)?;
            let root = ProjectConfig::discover(&cwd).ok().map(|(root, _cfg)| root);
            let log_path = resolve_job_log_path(root.as_deref(), home, id)
                .ok_or_else(|| ReportScopeError::JobLogMissing { job_id: id.to_string(), home: home.to_path_buf() })?;
            Ok(ReportScope { kind: "job", job_id: Some(id.to_string()), log_path, project_root: root })
        }
        None => {
            // 整机档：跨两处日志目录取 mtime 最新的那一份（排除常驻 daemon 自己的 session 日志
            // ——它一直在写，不排除的话这一档永远只会传 daemon 自己的启动日志）。
            let logs_dir = home.join("logs");
            let dirs = candidate_log_dirs(home, None);
            let log_path = crate::report::upload::resolve_log_path_in_any(&dirs, None, crate::clientlog::current_path().as_deref())
                .ok_or_else(|| ReportScopeError::NoLogs { logs_dir: logs_dir.clone() })?;
            Ok(ReportScope { kind: "machine", job_id: None, log_path, project_root: None })
        }
    }
}

/// [`resolve_report_scope`] 的失败形态。**小错误类型 + `into_response()`**，与
/// [`DiagScopeParseError`] 同一个理由（`clippy::result_large_err`，那边注释里有展开）。
///
/// ## 🔴 这两档必须**两个码**，不能共用一个通用码
/// 它们下一步动作不同，而"一个动作对不上的指引比不说更糟"（§㉞）：
///
/// | 变体 | 用户该做什么 |
/// |---|---|
/// | [`Self::NoLogs`]（整机范围、一份日志都没有） | 先去跑一次构建（`forge run` / `forge pull`）产生日志 |
/// | [`Self::JobLogMissing`]（这条构建在本机没有日志） | 改成整机范围，或在本机重跑这条构建 |
///
/// 之前两档都返回通用码 `REQUEST_FAILED`，界面只好靠"猜 HTTP 409"或"匹配这句中文"来分档
/// ——前者哪天有别的 409 就会静默说错，后者是把文案当协议用。码在这里给死，
/// **分档由构造保证**（§㊽、§67）。
enum ReportScopeError {
    /// 打开记录 / 取它的 cwd 失败——与 `rerun`/`cancel` 同源，直接沿用它们那份响应。
    Job(JobAccessError),
    /// 显式给了 jobId，但它在本机两处日志目录里都没有客户端日志。
    JobLogMissing { job_id: String, home: PathBuf },
    /// 整机范围：一份客户端日志都没有。
    NoLogs { logs_dir: PathBuf },
}

impl ReportScopeError {
    fn into_response(self) -> Response {
        match self {
            Self::Job(err) => err.into_response(),
            Self::JobLogMissing { job_id, home } => failure_with_code(
                StatusCode::CONFLICT,
                format!(
                    "没找到 job {job_id} 的客户端日志——这次运行可能没有跑到拿到 jobId 那一步，或者日志已经被清理（连带查了它自己工程的 .forge/logs/ 与 {}/logs/）",
                    home.display()
                ),
                "job-log-missing",
                serde_json::json!({ "jobId": job_id }),
            ),
            Self::NoLogs { logs_dir } => failure_with_code(
                StatusCode::CONFLICT,
                format!("{} 下没有任何客户端日志可上传", logs_dir.display()),
                "no-logs",
                serde_json::json!({ "logsDir": logs_dir.display().to_string() }),
            ),
        }
    }
}

/// 这条记录的客户端日志可能在哪几个目录（**顺序即优先级**）。
///
/// 🔴 它落在哪一处，取决于**当初那次 `forge` 进程的 cwd**：在工程内跑 ⇒
/// `<工程>/.forge/logs/`；在工程外跑（`register` 失败、`forge logs` 之类）⇒ `~/.forge/logs/`。
/// 事后从常驻 daemon 回看时那个 cwd 早就不在了 ⇒ **两处都查**，别只查一处：只查
/// `~/.forge/logs/` 的话，"在上一次构建的工程里跑过"这个最常见的形态会被判成"没有日志"
/// ——而这个判据的失败形态是"没找到"，它与"真的没有"完全同形（§㉟）。
fn candidate_log_dirs(home: &Path, project_root: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(root) = project_root {
        dirs.push(root.join(".forge").join("logs"));
    }
    dirs.push(home.join("logs"));
    dirs
}

/// 找 job 的日志：**该工程自己的目录优先**（在工程内跑的那次就落在那儿），其次 `~/.forge/logs/`。
fn resolve_job_log_path(project_root: Option<&Path>, home: &Path, job_id: &str) -> Option<PathBuf> {
    let dirs = candidate_log_dirs(home, project_root);
    crate::report::upload::resolve_log_path_in_any(&dirs, Some(job_id), None)
}

/// 这个范围能不能上传（有没有可用的 project token）。
///
/// 返回 `(has_token, token 来自哪里, 不能上传时的稳定码)`。**`no-token` 是设计稿点名的第五种
/// 失败**，它在按下按钮之前就能判出来（`preview` 拿它禁用按钮 + 出黄框），上传任务里再判一次
/// （token 可能在两次请求之间被改掉）——**两处用的是同一个判据**（都走 `ProjectConfig`）。
fn probe_token(scope: &ReportScope) -> (bool, Option<String>, Option<&'static str>) {
    let Some(root) = scope.project_root.as_deref() else {
        // 整机档没有工程根 ⇒ 没有 token 来源。**这不是"工程没配 token"**，是"这一档压根不知道
        // 是哪个工程"——但用户要做的下一步是同一个（挂到具体那条构建上再上报），所以给同一个
        // 稳定码，而界面上那一整段说明由 `scope.kind` 决定（前端不靠这个码去区分这两种）。
        return (false, None, Some("no-token"));
    };
    match ProjectConfig::discover(root) {
        Ok((_root, cfg)) => {
            let ok = cfg.token.as_deref().is_some_and(|t| !t.trim().is_empty());
            let origin = Some(root.join(".forge").join("config.toml").display().to_string());
            (ok, origin, if ok { None } else { Some("no-token") })
        }
        Err(_) => (false, None, Some("no-token")),
    }
}

/// 上报任务的运行态。**内存里**，不落盘——它只活到用户看完结果那一刻（进程重启后界面上那份
/// 结果本来就该消失，留着一个陈旧的 reportId 比没有更糟）。
struct ReportTask {
    inner: std::sync::Mutex<ReportTaskInner>,
    /// 字节计数器（`api::manager::UploadProgress`）。**与 `inner` 分开持有**：它在发送过程中
    /// 被高频更新（每 256 KiB 一次），轮询读它不该去抢 `inner` 那把锁——
    /// 抢的话，一个慢的 `pack`（持锁时间与日志大小成正比？不是，见下）会连带让进度读不到。
    /// 实际 `pack` 期间不持锁，但"高频写的量"与"低频读的状态"本来就没有理由共用一把锁。
    progress: Arc<crate::api::manager::UploadProgress>,
}

struct ReportTaskInner {
    /// `"packing" | "uploading" | "done" | "failed" | "canceled"`——**封闭集合**，与
    /// `ui-app/src/lib/report.ts` 的 `ReportPhase` 一一对应（多一个取值前端会走到兜底分支）。
    phase: &'static str,
    /// 终态时的完整结果体（成功/失败各一套字段）。
    outcome: Option<Value>,
    /// 中止句柄。**这就是"取消不动本地日志"的实现**：`abort()` 丢掉那个 future，它只读本地
    /// 文件、从不写——没有任何东西需要回滚。
    abort: Option<tokio::task::AbortHandle>,
    created_at_ms: u64,
}

impl ReportTask {
    fn new(created_at_ms: u64) -> Self {
        Self {
            inner: std::sync::Mutex::new(ReportTaskInner {
                phase: "packing",
                outcome: None,
                abort: None,
                created_at_ms,
            }),
            progress: Arc::new(crate::api::manager::UploadProgress::default()),
        }
    }

    /// 当前状态的对外 JSON（轮询端点与取消端点共用同一份构造）。
    fn to_json(&self) -> Value {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match inner.phase {
            "packing" => serde_json::json!({"ok": true, "phase": "packing"}),
            "uploading" => serde_json::json!({
                "ok": true,
                "phase": "uploading",
                "sentBytes": self.progress.sent(),
                // `totalBytes == 0` 的语义是"还不知道要发多少"（见 `UploadProgress`），
                // 界面据此只显示已送字节、不画一个假百分比。
                "totalBytes": self.progress.total(),
            }),
            _ => {
                let mut body = inner.outcome.clone().unwrap_or_else(|| serde_json::json!({}));
                body["ok"] = Value::Bool(true);
                body["phase"] = Value::String(inner.phase.to_string());
                body
            }
        }
    }
}

/// 起一个上报任务（`POST /api/report`）。
///
/// **不做的事**：不 spawn 子进程、不阻塞请求。打包 + 上传整段跑在一个 `tokio::spawn` 出来的
/// 任务里，`pack` 那一步（读盘 + tar.gz，CPU 密集）走 `spawn_blocking`——它会占满一个 worker
/// 线程，而 UI server 的 SSE 轮询、事件流全在同一个 runtime 上，同步跑一个几百 MB 的 gzip
/// 会把整页卡住（这跟设计稿 §验收里"主线程阻塞段 ≤ 200ms"是同一类要求，只是发生在服务端）。
async fn start_report(State(state): State<Arc<UiState>>, headers: HeaderMap, body: Bytes) -> Response {
    if !same_origin_write(&headers) {
        return csrf_forbidden();
    }
    let req = match parse_diag_scope(&body) {
        Ok(req) => req,
        Err(err) => return err.into_response(),
    };
    let scope = match resolve_report_scope(&state.home, req.job_id.as_deref()) {
        Ok(scope) => scope,
        Err(err) => return err.into_response(),
    };

    let task_id = new_task_id();
    let task = Arc::new(ReportTask::new(now_ms()));
    let handle = {
        let task = task.clone();
        let home = state.home.clone();
        tokio::spawn(async move { run_report_task(home, task, scope).await })
    };
    {
        let mut inner = task.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.abort = Some(handle.abort_handle());
    }
    // 登记 + 顺手清掉过期任务（**只清终态的**：清掉一个在飞的任务会让它变成"永远查不到的
    // taskId"，而界面上的表现与"服务端重启了"同形）。
    {
        let mut tasks = state.report_tasks.lock().unwrap_or_else(|e| e.into_inner());
        let now = now_ms();
        tasks.retain(|_, t| {
            let inner = t.inner.lock().unwrap_or_else(|e| e.into_inner());
            !(inner.outcome.is_some() && now.saturating_sub(inner.created_at_ms) > REPORT_TASK_TTL_MS)
        });
        tasks.insert(task_id.clone(), task);
    }

    Json(serde_json::json!({"ok": true, "taskId": task_id})).into_response()
}

/// 终态任务在内存里保留多久。够了——用户看完 reportId 就走了；留着只会让一次长会话把
/// 几十个任务的包字节悬在内存里。
const REPORT_TASK_TTL_MS: u64 = 10 * 60 * 1000;

fn new_task_id() -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    format!("rt_{:x}_{seq:x}", now_ms())
}

/// 任务主体：**打包 → 上传**，任何一步失败都落成一个**带稳定码的终态**（不是 panic、
/// 不是静默消失）。界面上那五种失败分型就是按这个码选的。
///
/// 顺序上有一点是刻意的：**token 的判据在打包之前**（没有 token 就直接落 `no-token`，
/// 不去读几百 MB 的日志白打一遍包）。用户看到的仍然是"按下按钮 → 很快红框"。
async fn run_report_task(home: PathBuf, task: Arc<ReportTask>, scope: ReportScope) {
    let log_path = scope.log_path.clone();
    let fail = |task: &ReportTask, code: &str, detail: String| {
        let mut inner = task.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.phase = "failed";
        inner.outcome = Some(serde_json::json!({
            "code": code,
            "detail": detail,
            "localPath": log_path.display().to_string(),
        }));
    };

    let (has_token, token, manager_url) = match scope.project_root.as_deref() {
        Some(root) => match ProjectConfig::discover(root) {
            Ok((_root, cfg)) => match cfg.token_and_manager_url() {
                Ok((token, url)) => (true, token, url),
                Err(err) => {
                    fail(&task, "no-token", format!("{err:#}"));
                    return;
                }
            },
            Err(err) => {
                fail(&task, "no-token", format!("读取工程配置失败：{err:#}"));
                return;
            }
        },
        // 整机档没有工程根 ⇒ 没有 token。**如实说成"这一档没有 token 来源"**，
        // 不去 `~/.forge` 里翻一个 token 出来（那会打到一个用户没在看的工程上）。
        None => {
            fail(
                &task,
                "no-token",
                "整机范围不挂构建，也就取不到工程配置里的 project token——请从具体那条构建的「⋯ → 上报诊断报告」进，那个范围挂在这条构建上".to_string(),
            );
            return;
        }
    };
    let _ = has_token;
    let _ = home;

    let hostname = crate::hostinfo::hostname().ok();
    let endpoint_id = crate::network::identity::local_endpoint_id();
    let mgr = ManagerClient::new(manager_url);
    // 随包带上的连通性自诊断：**best-effort**（CLI 那边同样是"它失败绝不能让上报失败"）。
    // 跑在打包之前是因为它的结论要进包。
    let network_diagnosis = match scope.project_root.as_deref() {
        Some(root) => diagnose_in_project(root).await.message,
        None => crate::network::diagnostics::render_diagnosis(&no_workspace_outcome()).message,
    };

    // ── 阶段一：打包（阻塞线程，不占 runtime）────────────────────────────────
    let pack_input = ReportPackInput {
        job_id: scope.job_id.clone(),
        log_path: log_path.clone(),
        project_root: scope.project_root.clone(),
        network_diagnosis,
    };
    let prepared = match tokio::task::spawn_blocking(move || pack_input.run()).await {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(err)) => {
            fail(&task, "local", format!("打包失败：{err:#}"));
            return;
        }
        // `spawn_blocking` 自己的 JoinError（任务被 panic 掉）——**不能悄悄吞**，
        // 否则界面上那张卡会永远停在"正在打包"。
        Err(err) => {
            fail(&task, "local", format!("打包任务异常终止：{err}"));
            return;
        }
    };

    // ── 阶段二：上传 ────────────────────────────────────────────────────────
    {
        let mut inner = task.inner.lock().unwrap_or_else(|e| e.into_inner());
        // 这一小段持锁是必须的：**取消可能就发生在这一瞬间**。不持锁的话，用户点了取消、
        // 我们把 phase 写成 canceled 并 abort，而这里紧接着把 phase 改回 uploading 并开始发
        // ——界面永远是"上传中"，而 abort 已经打在一个还没开始的 future 上了。
        if inner.phase == "canceled" {
            return;
        }
        inner.phase = "uploading";
    }

    let prepared_bytes = prepared.size_bytes();
    let req = crate::report::upload::UploadRequest {
        job_id: scope.job_id.as_deref(),
        log_path: &log_path,
        project_root: scope.project_root.as_deref(),
        token: &token,
        hostname: hostname.as_deref(),
        endpoint_id: endpoint_id.as_deref(),
        network_diagnosis: "",
    };
    let result = crate::report::upload::send(&req, prepared, &mgr, Some(task.progress.clone())).await;

    let mut inner = task.inner.lock().unwrap_or_else(|e| e.into_inner());
    if inner.phase == "canceled" {
        // 取消赢了这个竞态（用户点了取消、而上传刚好在这一刻完成）：**不要把它改回 done**
        // ——用户已经看到"已取消"了，此刻再翻成"成功"会让人以为取消没生效。
        return;
    }
    match result {
        Ok(Ok(success)) => {
            inner.phase = "done";
            inner.outcome = Some(serde_json::json!({
                "reportId": success.report_id,
                "jobId": success.job_id,
                // ⚠️ 用**服务端真正落库的 jobId** 判断这一档要不要提示"没挂 jobId"：
                // manager 不认识原 jobId 时 `send` 已经退化成不挂 jobId 重传，那时两者不同。
                "orphan": success.job_id.is_none(),
                "retriedWithoutJob": success.retried_without_job,
                "bytes": prepared_bytes,
                "truncated": success.truncated,
                "inProgress": success.in_progress,
                "localPath": log_path.display().to_string(),
                // 「编号是产出物」——把查看命令在这里拼好，免得前端两处各拼一遍。
                "viewCommand": match success.job_id.as_deref() {
                    Some(jid) => format!("forge logs {jid} --client"),
                    None => format!("forge logs --report {}", success.report_id),
                },
            }));
        }
        Ok(Err(failure)) => {
            let code = failure.code();
            let detail = failure.detail();
            drop(inner);
            fail(&task, code, detail);
        }
        Err(err) => {
            drop(inner);
            fail(&task, "local", format!("上传编排本身失败：{err:#}"));
        }
    }
}

fn no_workspace_outcome() -> std::result::Result<Option<forge_proto::network_diag::Diagnosis>, anyhow::Error> {
    Err(anyhow::anyhow!("整机范围不挂构建，取不到工作目录"))
}

/// `spawn_blocking` 里跑的那一步：把打包输入搬进闭包（`'static`）。
///
/// **为什么不把 `UploadRequest` 直接搬进去**：它借用了 `token`/`hostname`/`endpoint_id` 三个
/// 局部字符串，而 `spawn_blocking` 要求 `'static`。这里只搬真正要打包的四样东西。
struct ReportPackInput {
    job_id: Option<String>,
    log_path: PathBuf,
    project_root: Option<PathBuf>,
    network_diagnosis: String,
}

impl ReportPackInput {
    fn run(&self) -> anyhow::Result<crate::report::upload::PreparedReport> {
        let req = crate::report::upload::UploadRequest {
            job_id: self.job_id.as_deref(),
            log_path: &self.log_path,
            project_root: self.project_root.as_deref(),
            token: "",
            hostname: None,
            endpoint_id: None,
            network_diagnosis: &self.network_diagnosis,
        };
        crate::report::upload::pack(&req)
    }
}

/// `GET /api/report/{taskId}` —— 轮询一个上报任务的进度 / 终态。
///
/// **读端点，不带 CSRF 闸**（它只读、无副作用；入口条件仍是 cookie + Host 校验）。
/// taskId **只被当作 `HashMap` 的键用、从不拼进任何路径**（它由服务端自己生成，形状固定是
/// `rt_<十六进制>_<十六进制>`）⇒ 这里**没有**路径穿越面，也就不需要 `safe_job_id` 那道字符集
/// 检查——加一个用不上的检查只会让人以为它保护着什么。查不到就是 404（见下）。
async fn report_task(State(state): State<Arc<UiState>>, AxumPath(task_id): AxumPath<String>) -> Response {
    let task = {
        let tasks = state.report_tasks.lock().unwrap_or_else(|e| e.into_inner());
        tasks.get(&task_id).cloned()
    };
    match task {
        Some(task) => Json(task.to_json()).into_response(),
        // 404 而不是 200 + 空体：**"没有这个任务"和"任务还没开始"必须分得开**，否则界面会一直
        // 转圈等一个永远不存在的任务（daemon 重启过、或 TTL 已过）。
        None => failure(StatusCode::NOT_FOUND, "没有这个上报任务（daemon 可能重启过，或它已经过期）"),
    }
}

/// `POST /api/report/{taskId}/cancel` —— 取消上传。
///
/// **对本地日志零副作用**（这正是把它做成内部调用而不是子进程的理由）：这一整条链路上没有任何
/// 写本地文件的动作，`abort()` 丢掉的只是一个"读日志 + 发网络"的 future。
///
/// 已经终态的任务 ⇒ **原样回它的终态**，不谎报成"已取消"：用户点了取消但上传其实已经成功了，
/// 那一刻他要看到的是那个 reportId（否则编号就没地方拿了）。
async fn cancel_report(
    State(state): State<Arc<UiState>>,
    AxumPath(task_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !same_origin_write(&headers) {
        return csrf_forbidden();
    }
    let task = {
        let tasks = state.report_tasks.lock().unwrap_or_else(|e| e.into_inner());
        tasks.get(&task_id).cloned()
    };
    let Some(task) = task else {
        return failure(StatusCode::NOT_FOUND, "没有这个上报任务（daemon 可能重启过，或它已经过期）");
    };
    let abort = {
        let mut inner = task.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.outcome.is_some() {
            // 已经是终态——不回 canceled，回它真实的结果。
            None
        } else {
            inner.phase = "canceled";
            inner.outcome = Some(serde_json::json!({"reason": "canceled"}));
            inner.abort.take()
        }
    };
    if let Some(abort) = abort {
        abort.abort();
    }
    Json(task.to_json()).into_response()
}

// ── 写/读端点：发起构建、取消、重新接上、产物定位、同步清单、预设、历史（阶段 2B）──
//
// 安全模型与重跑是同一条（模块头 + `spawn_forge`）：同源双闸、路径只由服务端解析
// （`resolve_job_dir` 内含 `safe_job_id`）、命令面固定为「子命令 + 参数数组」不经 shell。
// 新增的两条边界是给「发起构建」的：
//  · **cwd 必须出现在 history 里**，且该目录自己有 `.forge/config.toml` —— 否则这个端点会
//    变成"在这台机器上任意目录里执行 `forge run`"的入口（重跑/取消/attach 的信任基础是
//    "这条记录本来就存在"，这里用"这个目录本来就在用"对齐它）；
//  · **远端命令的首词不许以 `-` 开头** —— 否则 `["--task","x"]` 会被 clap 当成 forge 自己的
//    参数，"命令"那一栏就成了 flag 注入面（要指定 task 有专门的输入框）。

/// 发起构建的请求体。
/// `deny_unknown_fields`：字段名打错时**报错**而不是静默忽略——静默忽略的表现是
/// 「构建没按我说的跑」，而用户看不出那是拼写问题。
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BuildRequest {
    cwd: String,
    #[serde(default)]
    command: Option<Vec<String>>,
    #[serde(default)]
    task: Option<String>,
}

/// 远端命令的参数个数/单项长度上界。**不是防注入**（argv 数组根本不经 shell），是防
/// 「一次请求把命令行撑到内核对 argv 的上限」——那种失败发生在 `execve` 里，报错不可读。
const MAX_BUILD_ARGS: usize = 64;
const MAX_ARG_BYTES: usize = 4096;
const MAX_TASK_NAME_BYTES: usize = 128;

/// 打开 job / 取它记录的 cwd 可能失败的三种原因。
///
/// 【为什么是这个小枚举，而不是让前置函数直接返回 `Response`】`Response` 有 128 字节以上，
/// 把它当 `Err` 变体让每个 `Result` 都背上这个大小（clippy `result_large_err` 正是这条）。
/// 更重要的是语义：前置函数该回答的是"这次查找的结果是什么"，**HTTP 状态码才是调用点的事**
/// ——否则同一个原因在不同 handler 上想给不同措辞时，得回去改前置函数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobAccessError {
    /// 没有这条记录（含 id 不合法——`resolve_job_dir` 里 `safe_job_id` 已挡下路径穿越）。
    NotFound,
    /// record 在，但 meta.json 解析不了。
    CorruptMeta,
    /// record 在，但 meta 里没有可用的 cwd。
    NoCwd,
}

impl JobAccessError {
    /// ⚠️ 走 [`failure`] 而不是裸元组：`rerun` / `cancel` / `attach` 都会经这里早退，
    /// 而它们的另外几种失败是 JSON（`SpawnForgeError`）——**同一个端点的失败体不许有两种形态**。
    fn into_response(self) -> Response {
        match self {
            Self::NotFound => failure(StatusCode::NOT_FOUND, "没有这个构建"),
            Self::CorruptMeta => failure(StatusCode::INTERNAL_SERVER_ERROR, "meta.json 损坏"),
            Self::NoCwd => failure(StatusCode::CONFLICT, "meta 里没有可用的 cwd"),
        }
    }
}

/// 打开一个 job 目录 + 它的 meta（读/写端点的公共前置）。`resolve_job_dir` 内含
/// [`safe_job_id`]，所以这里拿到的 `dir` 一定在 history 之内。
///
/// 取 `home: &Path` 而不是 `&UiState`（2026-09-15）：`forge history rm/restore`（`cli/history.rs`）
/// 要在**没有 daemon 进程**的情况下打开同一条记录，必须走**同一个** [`resolve_job_dir`]
/// 安全闸——两处各写一遍"拼路径 + 校验 id"迟早分叉，而分叉的那一份就是真路径穿越。
/// `UiState` 在这里唯一的用处本来也只是 `.home`，所以这个收窄不改变任何行为。
fn open_job(home: &Path, id: &str) -> std::result::Result<(PathBuf, Value), JobAccessError> {
    let Some(dir) = resolve_job_dir(home, id) else {
        return Err(JobAccessError::NotFound);
    };
    let Ok(raw) = std::fs::read_to_string(dir.join(META_FILE)) else {
        return Err(JobAccessError::NotFound);
    };
    match serde_json::from_str::<Value>(&raw) {
        Ok(meta) => Ok((dir, meta)),
        Err(_) => Err(JobAccessError::CorruptMeta),
    }
}

/// meta 里记录的 cwd —— 「在哪个目录里跑这个动作」的唯一来源（不接受调用方给的目录）。
fn job_cwd(meta: &Value) -> std::result::Result<PathBuf, JobAccessError> {
    match meta["cwd"].as_str().filter(|cwd| !cwd.is_empty()) {
        Some(cwd) => Ok(PathBuf::from(cwd)),
        None => Err(JobAccessError::NoCwd),
    }
}

/// 起一次进程，并把 `spawn_forge` 的结果翻成 HTTP——**重跑/取消/重新接上/发起构建共用
/// 同一份响应形状**（`{ok, runId, spawnedPid}` / `{ok:false, error}`）。四个端点的契约一致，
/// 前端才不需要为它们各写一套解析。
async fn spawn_and_report(
    state: &UiState,
    cwd: &Path,
    argv: &[String],
    expect: SpawnExpect,
    wait: std::time::Duration,
) -> Response {
    match spawn_forge(&state.home, state.forge_program.as_deref(), cwd, argv, expect, wait).await {
        Ok(spawned) => Json(serde_json::json!({
            "ok": true,
            "runId": spawned.run_id,
            "spawnedPid": spawned.pid,
        }))
        .into_response(),
        Err(err) => err.into_response(),
    }
}

/// `command`（远端命令）的校验。返回 `Err` 时是要回给用户的一句话。
fn validate_remote_command(command: &[String]) -> std::result::Result<(), String> {
    if command.is_empty() {
        return Err("远端命令不能为空".to_string());
    }
    if command.len() > MAX_BUILD_ARGS {
        return Err(format!("远端命令最多 {MAX_BUILD_ARGS} 个参数（收到 {}）", command.len()));
    }
    for (i, arg) in command.iter().enumerate() {
        if arg.is_empty() {
            return Err(format!("第 {} 个参数是空串", i + 1));
        }
        if arg.len() > MAX_ARG_BYTES {
            return Err(format!("第 {} 个参数超过 {MAX_ARG_BYTES} 字节", i + 1));
        }
        if arg.contains('\0') {
            // JSON 里 `\0` 是合法字符串，但它在 argv 里会被内核截断——那是"参数静默变了"
            // 那一类事故，宁可在这里拒掉。
            return Err(format!("第 {} 个参数里有 NUL 字符", i + 1));
        }
    }
    if command[0].starts_with('-') {
        return Err(format!(
            "远端命令的第一个词不能以 `-` 开头（`{}` 会被 forge 自己当成参数解析）——要跑 task 请用 task 输入框",
            command[0]
        ));
    }
    Ok(())
}

/// task 名的形状校验（存在性另查：它依赖那个目录的配置）。
fn validate_task_name(task: &str) -> std::result::Result<(), String> {
    if task.is_empty() {
        return Err("task 名不能为空".to_string());
    }
    if task.len() > MAX_TASK_NAME_BYTES {
        return Err(format!("task 名超过 {MAX_TASK_NAME_BYTES} 字节"));
    }
    if task.contains('\0') {
        return Err("task 名里有 NUL 字符".to_string());
    }
    Ok(())
}

/// cwd 的校验：存在、**该目录自己**有 `.forge/config.toml`、且出现在本机 history 里。
fn validate_build_cwd(home: &Path, cwd: &str) -> std::result::Result<PathBuf, (StatusCode, String)> {
    let path = PathBuf::from(cwd);
    if !path.is_dir() {
        return Err((StatusCode::CONFLICT, format!("工作目录不存在或不是一个目录：{cwd}")));
    }
    if !path.join(".forge").join("config.toml").is_file() {
        return Err((
            StatusCode::CONFLICT,
            format!("{cwd} 里没有 .forge/config.toml——这里不是一个接入过 forge 的工程目录"),
        ));
    }
    if !cwd_seen_in_history(home, &path) {
        return Err((
            StatusCode::CONFLICT,
            format!("{cwd} 不在本机构建历史里——先在终端里对这个工程跑一次 `forge run`，之后再从这里发起"),
        ));
    }
    Ok(path)
}

/// 这个 cwd 有没有出现在本机 history 里（扫 `history/*/meta.json` 与 `history/pending/*/`，
/// 与 `list_jobs` 同一批目录）。比较前 canonicalize：同一个目录可能以不同形式出现过
/// （macOS 的 `/tmp` → `/private/tmp`、符号链接、`..`）。
fn cwd_seen_in_history(home: &Path, cwd: &Path) -> bool {
    let want = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let history = home.join("history");
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&history) {
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if path.file_name().map(|n| n == history_manage::TRASH_DIR_NAME).unwrap_or(false) {
                continue;
            }
            if path.file_name().map(|n| n == "pending").unwrap_or(false) {
                if let Ok(runs) = std::fs::read_dir(&path) {
                    candidates.extend(runs.filter_map(|e| e.ok()).map(|e| e.path()));
                }
            } else {
                candidates.push(path);
            }
        }
    }
    candidates.iter().any(|dir| {
        let Ok(raw) = std::fs::read_to_string(dir.join(META_FILE)) else {
            return false;
        };
        let Ok(meta) = serde_json::from_str::<Value>(&raw) else {
            return false;
        };
        let Some(seen) = meta["cwd"].as_str() else {
            return false;
        };
        let seen = Path::new(seen);
        seen.canonicalize().unwrap_or_else(|_| seen.to_path_buf()) == want
    })
}

/// 求助会话的请求体（§9.3：`POST /api/debug-sessions` 的 `{cwd, ttlSeconds, symptom?}`）。
#[derive(serde::Deserialize)]
struct DebugSessionStartBody {
    cwd: String,
    #[serde(rename = "ttlSeconds")]
    ttl_seconds: Option<u64>,
    /// 求助方填的一句话"哪里不对"（§9.6）。**可选**，页面上是个可选文本框。
    /// 空串/纯空白按"没填"处理（与 CLI 那条 `--symptom` 同一口径）。
    symptom: Option<String>,
}

/// 发起求助（写端点，§9.3）。
///
/// `cwd` 沿用 `start_build` 那两条规则（**必须出现在本机构建历史里**、且目录下有
/// `.forge/config.toml`）——一次求助会在那台机器上以用户身份跑任意命令，而"工程目录"
/// 这个入口的意义就是"只能从你真的构建过的工程里发起"。
///
/// 已有会话时 **409**（§9.3 表里那一格）：网页端与 CLI 在这里的处置不同——CLI 是"接上",
/// 网页是"告诉我已经有一场了"。所以这里不能把 `AlreadyRunning` 当成成功返回：
/// 用户点了"发起求助"却什么都没发生（其实接上了另一场），比一句明确的 409 更糟。
async fn start_debug_session(
    State(state): State<Arc<UiState>>,
    headers: HeaderMap,
    Json(req): Json<DebugSessionStartBody>,
) -> Response {
    if !same_origin_write(&headers) {
        return csrf_forbidden();
    }
    let cwd = match validate_build_cwd(&state.home, &req.cwd) {
        Ok(cwd) => cwd,
        Err((code, why)) => return failure(code, why),
    };
    let ttl = req
        .ttl_seconds
        .unwrap_or(crate::debug_session::sessions::DEFAULT_TTL_SECONDS);
    let symptom = req
        .symptom
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match state.debug_sessions.start(&cwd, ttl, symptom).await {
        Ok(crate::debug_session::sessions::StartOutcome::Started(view)) => ok_json(view),
        Ok(crate::debug_session::sessions::StartOutcome::AlreadyRunning(view)) => failure_with_code(
            StatusCode::CONFLICT,
            format!(
                "本机已经有一次进行中的求助（{}）——先点「结束求助」，再发起新的",
                view.session.sid
            ),
            "DEBUG_SESSION_ALREADY_RUNNING",
            serde_json::json!({"sid": view.session.sid}),
        ),
        Err(err) => failure(StatusCode::CONFLICT, format!("{err:#}")),
    }
}

/// 当前会话（读端点，§9.3）：页面刷新/重新打开时靠它接回。
///
/// **没有会话时回 `{"session": null}` 而不是 404**：这是"这台机器现在没有求助"这个
/// 正常事实的一个答案，而不是"你要的东西不存在"。用 404 的话，前端得把一次正常的空
/// 状态与一次真正的路由错误分开——那正是"说了但说错了"的入口（§㉞）。
///
/// 🔴 **没有会话时也要把 `riskLines` 给出去**：发起前那一屏（§9.4"发起前：…两句风险提示"）
/// 还没有会话，而那两句话的**唯一真相源是 Rust 侧的 `text::risk_lines()`**
/// （`text.rs` 文件头：两处各写一份的后果不是"文字略有出入"，是其中一份漏掉某句关键约束，
/// 而漏掉的那份没有任何东西会报错）。有会话时它们已经在视图里了，不需要额外给。
///
/// 🔴 **这是一个【读端点】，所以没有同源双闸——它的安全性完全建立在"本服务不发任何 CORS 头"
/// 之上**（2026-09-16 reviewer 预登记的安全项，逐条核过）：它只 bind `127.0.0.1`、有 Host 头
/// 校验挡 DNS rebinding、`ui/` 下**零** `Access-Control-*` ⇒ 跨站页面即便发出请求也**读不到
/// 响应体**（含 SSE/EventSource），而这里给的视图里**带着配对码**。
/// ⚠️ **所以：往这个 router 上加任何 CORS 头（或 `Access-Control-Allow-Origin: *`）等于把
/// 配对码交给任意网页**。真需要跨源访问时，先回头读这一段，再决定是不是给它也加同源双闸——
/// 不要顺手加 CORS。"读端点"这个身份本身不是它免闸的理由，这条才是。
async fn debug_session_current(State(state): State<Arc<UiState>>) -> Response {
    match state.debug_sessions.view().await {
        Some(view) => ok_json(view),
        None => (
            StatusCode::OK,
            Json(serde_json::json!({
                "ok": true,
                "session": null,
                "riskLines": crate::debug_session::text::risk_lines(),
            })),
        )
            .into_response(),
    }
}

/// 结束求助（写端点，§9.3）。
async fn end_debug_session(State(state): State<Arc<UiState>>, headers: HeaderMap) -> Response {
    if !same_origin_write(&headers) {
        return csrf_forbidden();
    }
    // 原因写死 `host_ended`：这是"求助方自己点的结束"（§六那一格）。
    // daemon 退出那条路走的是 `daemon_stopped`（`DebugSessions::end_all`），两条不能混。
    if state
        .debug_sessions
        .end(crate::debug_session::host::EndReason::HostEnded)
        .await
    {
        ok_json(serde_json::json!({"ending": true}))
    } else {
        failure_with_code(
            StatusCode::CONFLICT,
            "当前没有进行中的求助会话",
            "DEBUG_SESSION_NOT_RUNNING",
            serde_json::json!({}),
        )
    }
}

/// 事件流（SSE，§9.3）：`id` = `<会话代号>:<seq>`，断线按 `Last-Event-ID` 续传。
///
/// 🔴 **`id` 里必须带会话代号**：`seq` 是**会话内**的序号，第二场会话又从 1 开始——
/// 只按 `seq` 续传的话，一个跨了会话边界的连接会把新会话的前 N 条事件**静默跳掉**
/// （`sinceSeq=57` 遇上新会话的 1..57 ⇒ 一条都不发，界面从此不动）。
/// 代号不同就整场重放，这是可判定的（`DebugSessionStatusView.generation` 的注释同一条）。
async fn debug_session_events_sse(
    State(state): State<Arc<UiState>>,
    headers: HeaderMap,
) -> Response {
    // 缺失 ⇒ 从"当前会话的第 0 条"开始。**不能用 `unwrap_or_default()` 顺手当 0 序号**：
    // 0 序号属于第一场会话，而当前可能是第三场（上面的注释）。
    let last_event_id = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let sessions = Arc::clone(&state.debug_sessions);
    // ⚠️ **顺序**：先订阅（订阅只给之后的事件）→ 再取历史增量 → 两者拼起来才没有缝。
    // 反过来的话，两步之间到达的事件会被**永久丢掉**（它既不在历史里、也没进订阅）。
    let rx = sessions.subscribe();
    let notify = sessions.changed();
    let generation = sessions.generation().await;
    let (cursor_gen, cursor_seq) = parse_last_event_id(last_event_id.as_deref(), generation);
    let mut queue: std::collections::VecDeque<SseEvent> = std::collections::VecDeque::new();
    let cursor = (cursor_gen, cursor_seq);
    push_events(&mut queue, &sessions.status(cursor_seq).await.events, cursor_gen);
    let stream = futures_util::stream::unfold(
        (rx, notify, sessions, queue, cursor, false),
        |(mut rx, notify, sessions, mut queue, mut cursor, mut done)| async move {
            loop {
                if let Some(evt) = queue.pop_front() {
                    return Some((Ok::<_, std::convert::Infallible>(evt), (rx, notify, sessions, queue, cursor, done)));
                }
                if done {
                    return None;
                }
                tokio::select! {
                    received = rx.recv() => match received {
                        Ok(evt) => {
                            let current_gen = sessions.generation().await;
                            if current_gen != cursor.0 {
                                // 会话换了：把游标拨回新会话的 0，下面的 catch-up 会整场重放。
                                cursor = (current_gen, 0);
                                let status = sessions.status(0).await;
                                push_events(&mut queue, &status.events, current_gen);
                                continue;
                            }
                            cursor = (current_gen, evt.seq());
                            queue.push_back(event_to_sse(&evt, current_gen));
                        }
                        // 落后（消费不过来）⇒ 丢掉中间那段，**改用 `status` 重新对齐**：
                        // 事件记录本来就是"可以从历史重建"的东西（缓冲 + `commands`）。
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let status = sessions.status(cursor.1).await;
                            push_events(&mut queue, &status.events, cursor.0);
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => done = true,
                    },
                    _ = notify.notified() => {
                        // 会话开始/结束都会唤醒这里（事件到达也会）。取一次增量，
                        // 顺手处理"换了会话"这一格——它是这条流唯一会漏东西的地方。
                        let current_gen = sessions.generation().await;
                        if current_gen != cursor.0 {
                            cursor = (current_gen, 0);
                        }
                        let status = sessions.status(cursor.1).await;
                        push_events(&mut queue, &status.events, current_gen);
                    }
                }
            }
        },
    );
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// 解析 `Last-Event-ID`（`<代号>:<seq>`）⇒ `(代号, seq)`。
///
/// 形态不对（旧格式、被中间设备改过）时**退回"当前会话的第 0 条"**：宁可重放一遍，
/// 也不要按一个来路不明的数字去裁剪——裁多了是静默丢事件。
fn parse_last_event_id(raw: Option<&str>, current_generation: u64) -> (u64, u64) {
    let Some(raw) = raw else {
        return (current_generation, 0);
    };
    let Some((generation, seq)) = raw.split_once(':') else {
        return (current_generation, 0);
    };
    match (generation.parse::<u64>(), seq.parse::<u64>()) {
        (Ok(generation), Ok(seq)) => (generation, seq),
        _ => (current_generation, 0),
    }
}

fn event_to_sse(evt: &crate::debug_session::host::SessionEvent, generation: u64) -> SseEvent {
    // `serde_json::to_string` 失败只可能是内部类型的问题（全都是 derive 出来的简单结构），
    // 真发生也只在测试里。**不 panic**：一条事件发不出去不该把整个事件流打断。
    let data = serde_json::to_string(evt).unwrap_or_else(|err| {
        format!(r#"{{"kind":"serializeError","message":{}}}"#, serde_json::Value::String(format!("{err:#}")))
    });
    SseEvent::default()
        .id(format!("{generation}:{}", evt.seq()))
        .data(data)
}

fn push_events(
    queue: &mut std::collections::VecDeque<SseEvent>,
    events: &[crate::debug_session::host::SessionEvent],
    generation: u64,
) {
    for evt in events {
        queue.push_back(event_to_sse(evt, generation));
    }
}

/// 成功响应的**统一形状**（`{ok:true, …}`）——与 `failure`/`failure_body` 对称。
fn ok_json<T: serde::Serialize>(data: T) -> Response {
    let mut body = match serde_json::to_value(data) {
        Ok(serde_json::Value::Object(map)) => map,
        Ok(other) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(other)).into_response(),
        Err(err) => {
            return failure(StatusCode::INTERNAL_SERVER_ERROR, format!("响应序列化失败：{err:#}"));
        }
    };
    body.insert("ok".to_owned(), serde_json::Value::Bool(true));
    (StatusCode::OK, Json(serde_json::Value::Object(body))).into_response()
}

/// 发起构建（写端点）：`{cwd, command[] 或 task}` → `spawn_forge(["run", …])`。
async fn start_build(
    State(state): State<Arc<UiState>>,
    headers: HeaderMap,
    Json(req): Json<BuildRequest>,
) -> Response {
    if !same_origin_write(&headers) {
        return csrf_forbidden();
    }
    let cwd = match validate_build_cwd(&state.home, &req.cwd) {
        Ok(cwd) => cwd,
        Err((code, why)) => return failure(code, why),
    };
    let mut argv = vec!["run".to_string()];
    match (req.command.as_deref(), req.task.as_deref()) {
        (Some(_), Some(_)) => {
            return failure(StatusCode::BAD_REQUEST, "command 与 task 只能给一个");
        }
        (None, None) => {
            return failure(
                StatusCode::BAD_REQUEST,
                "要么给 command（远端命令），要么给 task（工程里定义的预设名）",
            );
        }
        (Some(command), None) => {
            if let Err(why) = validate_remote_command(command) {
                return failure(StatusCode::BAD_REQUEST, why);
            }
            argv.extend(command.iter().cloned());
        }
        (None, Some(task)) => {
            if let Err(why) = validate_task_name(task) {
                return failure(StatusCode::BAD_REQUEST, why);
            }
            if let Err(why) = ensure_task_exists(&cwd, task) {
                return failure(StatusCode::CONFLICT, why);
            }
            argv.push("--task".to_string());
            argv.push(task.to_string());
        }
    }
    spawn_and_report(&state, &cwd, &argv, SpawnExpect::PendingRecord, SPAWN_PENDING_WAIT).await
}

/// task 名必须在该 cwd 的工程配置里真的存在。**读的是那个目录自己的配置**
/// （`<cwd>/.forge/config.toml`，`validate_build_cwd` 已确认它存在；`discover` 因此一定会
/// 命中它，不会往上找父目录的配置——否则界面列出的 task 与实际能跑的会不一致）。
fn ensure_task_exists(cwd: &Path, task: &str) -> std::result::Result<(), String> {
    let (_root, cfg) = ProjectConfig::discover(cwd)
        .map_err(|err| format!("读取 {}/.forge/config.toml 失败：{err:#}", cwd.display()))?;
    if cfg.tasks.contains_key(task) {
        return Ok(());
    }
    let mut names: Vec<&str> = cfg.tasks.keys().map(String::as_str).collect();
    names.sort_unstable();
    if names.is_empty() {
        Err("这个工程的 .forge/config.toml 里没有 [tasks.*]（没有可用的 task 预设）".to_string())
    } else {
        Err(format!("没有名为 `{task}` 的 task；这个工程里可用的是：{}", names.join("、")))
    }
}

/// 取消 / 重新接上：在 **meta 记录的 cwd** 里跑 `forge cancel <id>` / `forge attach <id>`。
/// 两个动作的契约完全一致，差别只在子命令名。
async fn job_action(state: Arc<UiState>, headers: HeaderMap, id: String, subcommand: &str) -> Response {
    if !same_origin_write(&headers) {
        return csrf_forbidden();
    }
    let (_dir, meta) = match open_job(&state.home, &id) {
        Ok(found) => found,
        Err(err) => return err.into_response(),
    };
    let cwd = match job_cwd(&meta) {
        Ok(cwd) => cwd,
        Err(err) => return err.into_response(),
    };
    // cancel / attach 不建 pending 目录 ⇒ 判据是退出码（见 `SpawnExpect::ExitCode`）。
    // 🔴 **窗口按目标状态分档**（推导见 `SPAWN_PENDING_WAIT_FINISHED_TARGET` 的注释）：
    // 已终态 ⇒ 这次只是收尾/回放，等得起，把真结果拿到手；仍在跑 ⇒ 保持短窗口，
    // 此时回 200 的含义"已发起"是准确的。
    // ⚠️ `meta` 在这里是 **JSON `Value`**（`open_job` 的产物，`job_cwd` 也是吃它），
    // 不是 `JobMeta` ⇒ 取字段用下标，拿不到就是 `None`（`is_terminal_status` 按"还在跑"处理）。
    let wait = if is_terminal_status(meta["status"].as_str()) {
        SPAWN_PENDING_WAIT_FINISHED_TARGET
    } else {
        SPAWN_PENDING_WAIT
    };
    spawn_and_report(&state, &cwd, &[subcommand.to_string(), id], SpawnExpect::ExitCode, wait).await
}

async fn cancel_job(
    State(state): State<Arc<UiState>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    job_action(state, headers, id, "cancel").await
}

async fn attach_job(
    State(state): State<Arc<UiState>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    job_action(state, headers, id, "attach").await
}

/// 从事件流里取某个产物索引的本地路径（`download_artifact` 与 `reveal` 共用一份——
/// 两处各写一遍迟早分叉，而分叉的表现是"能下载的定位不到"）。
fn artifact_local_path(dir: &Path, index: u64) -> Option<PathBuf> {
    let raw = std::fs::read_to_string(dir.join(EVENTS_FILE)).ok()?;
    let artifact = raw
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|v| {
            let ev = &v["event"];
            (ev["event"] == "artifact_completed" && ev["index"].as_u64() == Some(index)).then_some(ev.clone())
        })?;
    artifact["localPath"].as_str().map(PathBuf::from)
}

/// 「在文件管理器里定位」的平台命令：`(程序, 参数)`。
///
/// **纯函数**（便于单测——单测不该真的弹出 Finder 窗口）。macOS 用 `open -R`（选中该文件），
/// Linux 用 `xdg-open <父目录>`（没有"选中"语义，退而求其次打开所在目录）。
fn reveal_command(path: &Path) -> Option<(&'static str, Vec<std::ffi::OsString>)> {
    #[cfg(target_os = "macos")]
    {
        Some((
            "open",
            vec![std::ffi::OsString::from("-R"), path.as_os_str().to_os_string()],
        ))
    }
    #[cfg(target_os = "linux")]
    {
        let parent = path.parent()?;
        Some(("xdg-open", vec![parent.as_os_str().to_os_string()]))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = path;
        None
    }
}

/// 在文件管理器里定位一个产物。路径**只**从该 job 自己的事件里读（与 `download_artifact`
/// 同一模型：绝不接受调用方给的路径），且必须真的存在。
async fn reveal_artifact(
    State(state): State<Arc<UiState>>,
    AxumPath((id, index)): AxumPath<(String, u64)>,
    headers: HeaderMap,
) -> Response {
    if !same_origin_write(&headers) {
        return csrf_forbidden();
    }
    let (dir, _meta) = match open_job(&state.home, &id) {
        Ok(found) => found,
        Err(err) => return err.into_response(),
    };
    let Some(path) = artifact_local_path(&dir, index) else {
        return (StatusCode::NOT_FOUND, "没有这个产物索引").into_response();
    };
    if !path.exists() {
        return (StatusCode::NOT_FOUND, "产物文件已不存在").into_response();
    }
    let Some((program, args)) = reveal_command(&path) else {
        return (StatusCode::NOT_IMPLEMENTED, "这个平台不支持在文件管理器里定位").into_response();
    };
    // 不等待：`open`/`xdg-open` 会立刻返回，等待只会把 daemon 的请求线程挂住。
    match std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(_) => Json(serde_json::json!({"ok": true, "path": path.display().to_string()})).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("调用 {program} 失败: {err}"),
        )
            .into_response(),
    }
}

/// 这次构建的同步清单（`sync-files.json`，由同步流程在 diff 之后写入）。
/// 读不到 ⇒ 404（"这次构建没有清单"与"清单是空的"是两件事，不能都回 `{}`）。
async fn job_sync_files(State(state): State<Arc<UiState>>, AxumPath(id): AxumPath<String>) -> Response {
    let Some(dir) = resolve_job_dir(&state.home, &id) else {
        return (StatusCode::NOT_FOUND, "没有这个构建").into_response();
    };
    let path = dir.join(SYNC_FILES_FILE);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return (StatusCode::NOT_FOUND, "这次构建没有同步清单").into_response();
    };
    // 解析一遍再回：文件是我们自己写的，但"读方拿到一段坏 JSON"会表现成前端静默少一个面板
    // ——这类损坏必须在这里就响（`spa_fallback` 对资源缺失用 500 是同一条理由）。
    match serde_json::from_str::<Value>(&raw) {
        Ok(value) => Json(value).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("同步清单损坏（{}）：{err}", path.display()),
        )
            .into_response(),
    }
}

#[derive(serde::Deserialize)]
struct PresetsQuery {
    cwd: String,
}

/// 某个工作目录的 task 预设（`[tasks.*]`）——界面上「预设」按钮的数据源。
/// 只读、不落盘，所以**不要求 cwd 在 history 里**（第一次接入 forge 的工程也该能列出
/// 自己的 task；写操作那条线才需要 history，见 `validate_build_cwd`）。
async fn workspace_presets(AxumQuery(params): AxumQuery<PresetsQuery>) -> Response {
    let cwd = PathBuf::from(&params.cwd);
    if !cwd.is_dir() {
        return (StatusCode::CONFLICT, format!("工作目录不存在或不是一个目录：{}", params.cwd)).into_response();
    }
    if !cwd.join(".forge").join("config.toml").is_file() {
        return (
            StatusCode::CONFLICT,
            format!("{} 里没有 .forge/config.toml——这里不是一个接入过 forge 的工程目录", params.cwd),
        )
            .into_response();
    }
    let (root, cfg) = match ProjectConfig::discover(&cwd) {
        Ok(found) => found,
        Err(err) => {
            return (StatusCode::CONFLICT, format!("读取工程配置失败：{err:#}")).into_response();
        }
    };
    let mut tasks: Vec<Value> = cfg
        .tasks
        .iter()
        .map(|(name, task)| {
            // 🔴 「这个预设提交下去会不会必然被拒」必须能从**配置本身**判定，否则界面只能
            // 让用户点一下、然后吃一个他无从理解的 manager 报错（qa 2026-09-11 实测：
            // 声明了 image 的 task 与没声明的 task 在界面上逐字段相同）。
            //
            // 判据来自 manager 的提交校验（`manager/schema/api.ts:101` 那条 refine）：
            // **`image.source === 'none'`（= task 没声明 `image`）的 job 必须带非空 `tags`**，
            // 否则提交必被拒（`INVALID_BODY`）。task **不继承** `[run]`（`cli/task.rs` 里那
            // 句话），所以"没写 image"是很自然的写法，而后果是必然失败。
            // ⚠️ 字段名与 manager 的补救方向对齐（reviewer note 1）：manager 那条 refine 的
            // `path` 是 **`['config','tags']`**、文案也是"请声明 tags"——所以"缺的"记成 `tags`，
            // 而不是 `image`。判据仍是同一个（没 image 才需要 tags），差的是**用户被指去做哪件事**：
            // 报 `image` 会把人引去声明镜像，而 manager 收到的、会判过的那个字段是 tags。
            let missing_tags = task.image.is_none() && task.tags.is_empty();
            // 📌 已知缺口（team-lead 已记入 TODO.md，本阶段不做）：`task.image` 解析到
            // dockerfile/archive 时客户端自己会 `bail!`（`resolve_task_image` 的调用点），
            // 那是**第二类"必然失败"**，这个字段现在看不出来（会误报成能跑）。补的时候
            // 注意别把它塞进 `missingRequired` 了事——它不是"缺字段"，是"取值不支持"。
            serde_json::json!({
                "name": name,
                // 准备步骤与主步骤都是 argv 数组（`Vec<Vec<String>>`）——**原样给**，
                // 界面按同一行样式渲染（docs/client/13 §5.2 的表格）。
                "prepare": task.before_script,
                "steps": task.script,
                "artifacts": task.artifacts,
                "tags": task.tags,
                // 界面要能标出"这个预设还有 before/钩子"——本阶段执行链路只支持单步、无
                // before、无 runner 钩子的 task（见 `cli/task.rs`），标注这些是让用户明白
                // 为什么某些预设点不动，而不是让他以为按钮坏了。
                "hasHooks": !task.hooks.is_empty(),
                // 这一层的判据（配置级）：缺了会被 manager 拒的字段。
                "image": task.image,
                "missingRequired": if missing_tags { serde_json::json!(["tags"]) } else { serde_json::json!([]) },
                // 拒绝理由**照 manager 的原话**给（只压缩长度）：用户先在这里看到它，之后
                // 万一还是撞上拒绝，看到的是同一句话——两处说法不一致会让人以为是两个问题。
                // ⚠️ 但这里必须比 manager 多一句：manager 只在他那条 refine 上指 tags，而
                // **两条修法都成立**（声明 tags 走 host executor，或给 task 声明 image 走容器）。
                // 只说 tags 会把"本来想跑容器、只是忘了写 image"的人引去做一个错误的补救。
                "configBlockReason": missing_tags.then_some(
                    "这个 task 没声明 `image`，也没声明 `tags`：无镜像的构建必须用 tags 定向到装了 host executor 的机器（manager 的拒绝也会指向 tags），否则提交会被拒（INVALID_BODY）。另一种修法是给这个 task 声明 `image`，让它走容器执行。"
                ),
            })
        })
        .collect();
    tasks.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Json(serde_json::json!({
        "cwd": root.display().to_string(),
        "tasks": tasks,
    }))
    .into_response()
}

/// 历史占用（真实值 + 自动回收的三条上限）。
async fn history_usage(State(state): State<Arc<UiState>>) -> Response {
    Json(crate::ide::file_sink::history_usage(&state.home.join("history"))).into_response()
}

/// 「清理」：只删 `build.log` 正文（记录一行不少），跳过看起来还在跑的构建。
/// ⚠️ 请求体可以为空——**确认动作在界面那一侧**（设计稿的对话框），服务端这里只负责
/// 同源双闸与"别碰在跑的"。
async fn history_cleanup(
    State(state): State<Arc<UiState>>,
    headers: HeaderMap,
) -> Response {
    if !same_origin_write(&headers) {
        return csrf_forbidden();
    }
    let report = crate::ide::file_sink::cleanup_log_bodies(&state.home.join("history"));
    Json(serde_json::json!({
        "ok": true,
        "removedLogs": report.removed_logs,
        "freedBytes": report.freed_bytes,
        "skippedActive": report.skipped_active,
    }))
    .into_response()
}

/// 最小 percent-decode（`?t=` 的 token 是 hex 不含特殊字符，这条只为健壮性）。
fn urldecode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len()
            && let Ok(b) = u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("zz"), 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn ui_failure_contract_exposes_stable_code_params_and_raw_diagnostic() {
        let cwd = "/tmp/removed-workspace".to_string();
        let body = SpawnForgeError::CwdMissing(cwd.clone()).body();
        assert_eq!(body["ok"], false);
        assert_eq!(body["errorCode"], "CWD_MISSING");
        assert_eq!(body["errorParams"]["cwd"], cwd);
        assert!(body["diagnostic"].as_str().unwrap_or_default().contains("工作目录不存在"));

        let body = failure_body("meta 里没有可用的 cwd");
        assert_eq!(body["errorCode"], "REQUEST_FAILED");
        assert_eq!(body["errorParams"]["message"], "meta 里没有可用的 cwd");
        assert_eq!(body["diagnostic"], body["error"]);
    }

    /// 等子进程写出的文件出现的最长时间（[`wait_for_file`]）。给得比 `SPAWN_PENDING_WAIT`
    /// 宽得多：那个 2 秒窗口只决定"接口现在回不回 ok"，跟"子进程最终会写出来"是两件事。
    const ARTIFACT_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

    struct TestServer {
        base: String,
        token: String,
        home: PathBuf,
        job_id: String,
        /// 起子进程用的"假 forge"路径（`spawn_test_server_with` 写的那个脚本）。
        /// 起这个服务时注入的"假 forge"路径。**只读**：服务端读的是构造 `UiState` 时的那份值，
        /// 改这个字段不会影响已经起好的服务。用例也用它断言"注入真的到了 `UiState`"——
        /// `infrastructure_failure_still_is_a_5xx` 那条给的就是一个不存在的路径。
        forge_program: Option<PathBuf>,
    }

    // ── 假 forge（重跑测试用）─────────────────────────────────────────────────
    //
    // 重跑要起一个 `forge` 子进程，而单测里能起的只有测试二进制本身（起它 = 再跑一份
    // libtest）。所以每个测试服务器带一个**假 forge**：一个可执行脚本，把它收到的
    // argv / run id / cwd 记下来（这正是回归钉要断言的东西），再按剧本行事。
    // argv/cwd/stdio/环境变量本身仍由生产代码 `build_spawn_command` 构造。

    const FAKE_FORGE: &str = r#"#!/bin/sh
printf '%s\n' "$@" > "@@ROOT@@/spawn-argv.txt"
printf '%s' "$FORGE_INVOCATION_ID" > "@@ROOT@@/spawn-run-id.txt"
pwd > "@@ROOT@@/spawn-cwd.txt"
@@BEHAVIOR@@
"#;

    /// 剧本：正常启动——落出 `spawn_forge` 等的那个 meta.json，然后退出。
    const BEHAVIOR_READY: &str = r#"d="@@ROOT@@/history/pending/$FORGE_INVOCATION_ID"; mkdir -p "$d"; printf '%s' '{}' > "$d/meta.json""#;
    /// 剧本：起来就往 stderr 写一句话再退 3（stderr 摘要那条路径；**不**落 pending 目录）。
    const BEHAVIOR_QUICK_EXIT: &str =
        r#"printf '%s\n' 'fake forge 拒绝启动：缺少 --task 参数' >&2; exit 3"#;
    /// 剧本：**干净退出、什么都不写**——`cancel`/`attach` 的正常形态（它们不建 pending 目录）。
    const BEHAVIOR_EXIT_CLEAN: &str = r#"exit 0"#;
    /// 剧本：**退出码 4（`NotReady`）**——"请求合法、目标此刻不存在，稍后重试会成功"。
    /// 与 `BEHAVIOR_ALREADY_TERMINAL` 一起把"该不该重试"的两侧都钉住（409 vs 503）。
    const BEHAVIOR_NOT_READY: &str = r#"printf '%s\n' '✕ 目标构建此刻还没有被 runner 领走' >&2; exit 4"#;
    /// 剧本：`ALREADY_TERMINAL` 的真实形态——**退出码 2（`Usage`）+ 拒绝文案在 stderr**
    /// （真机：`✕ 取消被拒绝: HTTP 409 ALREADY_TERMINAL: ALREADY_TERMINAL`）。
    const BEHAVIOR_ALREADY_TERMINAL: &str =
        r#"printf '%s\n' '✕ 取消被拒绝: HTTP 409 ALREADY_TERMINAL: ALREADY_TERMINAL' >&2; exit 2"#;
    /// 剧本：**只往 stdout 写一句话、再以非零退出**——`forge attach <已取消>` 的真实形态
    /// （`finish_terminal` 用 `human_stdout("✕ 构建已取消")` + `RemoteFailure`）。
    const BEHAVIOR_EXIT_NONZERO_STDOUT_ONLY: &str =
        r#"printf '%s\n' '✕ 构建已取消'; exit 1"#;
    /// 剧本：一直不落盘、但也不退出（`run` 的超时分支 / `attach` 对还在跑的构建的常态）。
    const BEHAVIOR_ALIVE_WITHOUT_PENDING: &str = r#"sleep 3"#;
    /// 剧本：**比旧窗口慢、比新窗口快**——2.5s 后带着退出码 1 退出。这是 `attach → failed` 的
    /// 真实形态：`finish_terminal` 先做历史日志回放（实测 2.10s），回放完才报结果。
    /// 用它可以把"窗口太短"（2s 就回已发起）和"窗口太长"（运行中的目标也等 15s）两侧一起钉住。
    const BEHAVIOR_SLOW_FAILURE: &str = r#"sleep 2.5; printf '%s\n' '✕ 构建以失败结束'; exit 1"#;

    /// 假 forge 脚本内容（`@@ROOT@@` / `@@BEHAVIOR@@` 两处替换）。
    fn fake_forge_script(root: &Path, behavior: &str) -> String {
        FAKE_FORGE
            .replace("@@BEHAVIOR@@", behavior)
            .replace("@@ROOT@@", &root.display().to_string())
    }

    /// 写一个假 forge 脚本，返回它的路径（= `UiState::forge_program` 的值）。
    fn write_fake_forge(root: &Path, behavior: &str) -> PathBuf {
        let program = root.join("fake-forge.sh");
        std::fs::write(&program, fake_forge_script(root, behavior)).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        program
    }

    // ── 假 adb / 假 aapt（APK 一键安装测试用）───────────────────────────────────
    //
    // 与假 forge 同一条理由：单测里不能真的起 adb/aapt（机器上未必装、也不该依赖真实设备）。
    // 写一个可执行脚本，把收到的 argv 记下来（回归钉要断言的东西），再按传入的固定输出/
    // 退出码行事。与假 forge 的 `BEHAVIOR_*` 模板不同——这里的剧本更少、复用价值不高，
    // 每个用例直接给完整脚本体更直白。

    /// 写一个可执行脚本，返回它的路径。`body` 是脚本体（不含 shebang，调用方给纯 shell）。
    fn write_fake_exe(dir: &Path, name: &str, body: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let program = dir.join(name);
        std::fs::write(&program, format!("#!/bin/sh\n{body}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        program
    }

    /// 起一个真实 UI server，`forge` 用默认剧本（这组用例不关心重跑），`adb_program` 指向
    /// 调用方给的假脚本。
    async fn spawn_test_server_with_adb(adb_program: PathBuf) -> TestServer {
        spawn_test_server_full(None, Some(BEHAVIOR_READY), Some(adb_program), None).await
    }

    /// 等一个文件出现（最多 [`ARTIFACT_WAIT`]）。
    ///
    /// 🔴 **不假设"接口返回时子进程写的文件已经在磁盘上"**：`spawn_forge` 那个 2 秒窗口只是
    /// 「现在要不要回 `ok`」的判据，超时那一支按"已启动"处理——子进程随后照样会写。
    /// 把这两件事在测试里分开，才不会把"子进程慢"读成"功能坏了"（CLAUDE.md §105：一次性事件与
    /// 最终状态的证据强度不同；这里要的是终态，就不该用"请求返回那一刻"当判据）。
    async fn wait_for_file(path: &Path) -> bool {
        let deadline = std::time::Instant::now() + ARTIFACT_WAIT;
        while std::time::Instant::now() < deadline {
            if path.exists() {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        false
    }

    fn read_lines(path: &Path) -> Vec<String> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// 往同一个 home 里再加一条历史记录（服务端每次请求都从磁盘读，启动之后加也生效）。
    fn add_history_job(home: &Path, job_id: &str, mut meta: Value) -> String {
        let dir = home.join("history").join(job_id);
        std::fs::create_dir_all(&dir).unwrap();
        meta["jobId"] = Value::String(job_id.to_string());
        std::fs::write(dir.join(META_FILE), meta.to_string()).unwrap();
        std::fs::write(dir.join(EVENTS_FILE), "").unwrap();
        job_id.to_string()
    }

    /// 反复发同一个写请求，直到它**不再走"子进程还活着"那条分支**（响应码不是 200）；
    /// 有界（`attempts` 次）。返回最后一次的响应，供调用方断言。
    ///
    /// 【为什么需要】`spawn_forge` 的窗口（`SPAWN_PENDING_WAIT` / 已终态目标的
    /// `SPAWN_PENDING_WAIT_FINISHED_TARGET`；本文件的用例走的是前者——测试 job 的 meta.status
    /// 是 `running`），而"子进程在窗口内退出"
    /// 是**负载敏感**的前提：`--test-threads=32` 并发全量跑实测 **3 次里红 1 次**，现场就是
    /// `spawn_forge` 自己那句 `⚠ …2s 内没等到终态信号（子进程仍在运行，按已发起处理）`；
    /// 单独跑必绿。⚠️ 超时那一支回 200 **是正确行为**（子进程确实还在跑），所以这不是产品缺陷，
    /// 是**测试的前提在忙时不成立** ⇒ 重试到前提成立为止，只在那一档上断言。
    /// （与 `daemon_auto_spawn` 那条同族：那条的重试写在用例内部，因为它走库函数、拿不到响应码。）
    async fn post_until_settled(srv: &TestServer, path: &str, attempts: usize) -> reqwest::Response {
        let mut resp = post_json(srv, path, None).await;
        for _ in 1..attempts {
            if resp.status() != StatusCode::OK {
                break;
            }
            resp = post_json(srv, path, None).await;
        }
        resp
    }

    /// 带两道 CSRF 凭据的重跑请求（写端点的正常形态）。
    async fn rerun_request(srv: &TestServer, job_id: &str) -> reqwest::Response {
        reqwest::Client::new()
            .post(format!("{}/api/jobs/{}/rerun", srv.base, job_id))
            .header("Host", "127.0.0.1")
            .header("Cookie", format!("{}={}", COOKIE_NAME, srv.token))
            .header("Sec-Fetch-Site", "same-origin")
            .header("X-Forge-UI", "1")
            .send()
            .await
            .unwrap()
    }

    /// 起一个真实 UI server（随机端口）+ 一个伪造的历史 job 目录（三件套齐全）。
    /// 全部落临时目录，不碰真实 `~/.forge/`。
    async fn spawn_test_server() -> TestServer {
        spawn_test_server_with(BEHAVIOR_READY).await
    }

    /// 同上，但指定假 forge 的剧本（见本模块顶部那些 `BEHAVIOR_*`）。
    async fn spawn_test_server_with(behavior: &str) -> TestServer {
        spawn_test_server_with_program(None, Some(behavior)).await
    }

    /// 同 [`spawn_test_server_with_program`]，只是 `adb_program`/`android_sdk_root_override`
    /// 走默认值（生产同款：`"adb"` + 不覆盖 SDK 根）——绝大多数用例不碰 adb，不需要关心这两个。
    async fn spawn_test_server_with_program(
        program_path: Option<PathBuf>,
        behavior: Option<&str>,
    ) -> TestServer {
        spawn_test_server_full(program_path, behavior, None, None).await
    }

    /// 底层构造：`program = None` 表示"用 `behavior` 现写一个假 forge 脚本"；
    /// `Some(路径)` 表示"直接用这个程序"（`None` 的 program 走不通——见下）。
    /// ⚠️ `program_path = Some(...)` 是给"spawn 这一步就失败"那条用例用的（给一个不存在的路径）。
    ///
    /// `adb_program`/`android_sdk_root_override` 用于 `adb_install`/`install_prefs` 相关用例：
    /// `None` 时分别落到生产同款默认值（`"adb"` / 不覆盖）。
    async fn spawn_test_server_full(
        program_path: Option<PathBuf>,
        behavior: Option<&str>,
        adb_program: Option<PathBuf>,
        android_sdk_root_override: Option<PathBuf>,
    ) -> TestServer {
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let home = std::env::temp_dir().join(format!("forge-client-test-ui-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let job_id = "job_uitest";
        let job_dir = home.join("history").join(job_id);
        std::fs::create_dir_all(&job_dir).unwrap();
        // ⚠️ 这份 meta **刻意沿用它原来的形状**（只有 `command`、没有 `forgeArgv`）：
        // 它就是"旧记录"，重跑走的是兜底分支——那份兜底正是本阶段要修的东西。
        std::fs::write(
            job_dir.join(META_FILE),
            serde_json::json!({
                "jobId": job_id, "project": "demo", "cwd": home.display().to_string(),
                "command": ["echo", "rerun-smoke"],
                "status": "running", "startedAt": 1788000000000u64, "truncated": false,
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            job_dir.join(EVENTS_FILE),
            "{\"localSeq\":0,\"recvAtMs\":1,\"invocationId\":\"sess_a\",\"event\":{\"event\":\"session_started\"}}\n{\"localSeq\":1,\"recvAtMs\":2,\"invocationId\":\"sess_a\",\"event\":{\"event\":\"status\",\"jobStatus\":\"running\"}}\n",
        )
        .unwrap();
        std::fs::write(job_dir.join(BUILD_LOG_FILE), "PLAIN LINE 1\n\x1b[31mRED LINE\x1b[0m\n").unwrap();

        let token = "testtoken123".to_string();
        let forge_program = match (program_path, behavior) {
            (Some(path), _) => Some(path),
            (None, Some(behavior)) => Some(write_fake_forge(&home, behavior)),
            (None, None) => unreachable!("要么给 program，要么给 behavior"),
        };
        let state = Arc::new(UiState {
            token: token.clone(),
            home: home.clone(),
            forge_program: forge_program.clone(),
            adb_program: adb_program.unwrap_or_else(|| PathBuf::from("adb")),
            android_sdk_root_override,
            report_tasks: Default::default(),
            // 求助会话管理器：**不碰文件系统**（`new` 只建两个通道），所以测试用临时 home
            // 时不必为它做任何隔离。`daemon_pid`/`started_at` 在这里只是给 `Info` 帧用的值。
            debug_sessions: crate::debug_session::sessions::DebugSessions::new(std::process::id(), 0),
            progress_gate: std::sync::Arc::new(std::sync::Mutex::new(ProgressGate::default())),
        });
        // 端口 0 = 内核分配（比 7998 起扫描更适合并行测试）。
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { let _ = axum::serve(listener, router(state)).await; });
        TestServer {
            base: format!("http://{addr}"),
            token,
            home: home.clone(),
            job_id: job_id.to_string(),
            forge_program,
        }
    }

    /// 断言这是**写端点统一的失败形态**：JSON、`ok:false`、`error` 非空；返回 `error` 供调用方
    /// 再断言文案。
    async fn assert_json_error_body(resp: reqwest::Response) -> String {
        let ct = resp.headers()["content-type"].to_str().unwrap().to_string();
        assert!(
            ct.starts_with("application/json"),
            "写端点的失败体必须是 JSON（纯文本对消费方是另一种形态）: {ct}"
        );
        let body: Value = resp.json().await.expect("失败体必须是合法 JSON");
        assert_eq!(body["ok"], false, "{body}");
        let error = body["error"].as_str().unwrap_or_default().to_string();
        assert!(!error.is_empty(), "error 不能为空（消费方靠它拿原因）: {body}");
        error
    }

    /// 把测试 job 的 meta 改成"已终态"——即 `attach` 一个**已结束**构建时磁盘上的样子。
    /// 直接改文件而不是重跑一遍服务：`job_action` 每次请求都重新读 meta.json。
    fn mark_job_terminal(srv: &TestServer, status: &str) {
        let path = srv.home.join("history").join(&srv.job_id).join(META_FILE);
        let raw = std::fs::read_to_string(&path).expect("meta.json 必须存在");
        let mut meta: Value = serde_json::from_str(&raw).expect("meta.json 必须是合法 JSON");
        meta["status"] = Value::String(status.to_string());
        std::fs::write(&path, meta.to_string()).expect("写回 meta.json 失败");
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }

    #[tokio::test]
    async fn auth_rejects_missing_token_and_wrong_host() {
        let srv = spawn_test_server().await;
        // 无 token → 401。
        let r = reqwest::Client::new()
            .get(format!("{}/api/jobs", srv.base))
            .header("Host", "127.0.0.1")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "无 token 必须 401");
        // raw 端点也在同一鉴权之下：无 token → 401（reviewer 点名的顺手补）。
        let r = reqwest::Client::new()
            .get(format!("{}/api/jobs/{}/events/raw", srv.base, srv.job_id))
            .header("Host", "127.0.0.1")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "raw 无 token 必须 401");
        // DNS rebinding 形态：Host 是恶意域名 → 403（即使带了正确 token）。
        let r = reqwest::Client::new()
            .get(format!("{}/api/jobs", srv.base))
            .header("Host", "evil.example.com")
            .header("Cookie", format!("{}={}", COOKIE_NAME, srv.token))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "非本机 Host 必须 403（DNS rebinding 闸）");
    }

    /// 🔴 cookie 必须**逐条精确匹配**（qa 黑盒验收实测出的缺陷）：原实现用子串匹配
    /// `cookie.contains("forge_ui_token=<token>")`，于是"值多了后缀""名字多了前缀"都会被放过去。
    ///
    /// ⚠️ **只测"正确 cookie 能过"是没用的**——那个用例对子串实现同样成立。所以这里两侧都测：
    /// 该拒的必须 401（尤其那两条实测打穿的形状），该放的必须 200（含"多个 cookie 里正好有一个
    /// 对得上"与"pair 前后有空格"这两种真实浏览器会发的形状）。
    #[tokio::test]
    async fn auth_requires_exact_cookie_name_and_value() {
        let srv = spawn_test_server().await;
        let client = reqwest::Client::new();
        let good = format!("{}={}", COOKIE_NAME, srv.token);

        let must_reject: Vec<(String, &str)> = vec![
            (format!("{good}extra"), "值多了后缀（qa 实测打穿的形状之一）"),
            (format!("x{good}"), "名字多了前缀（qa 实测打穿的形状之二）"),
            (format!("other=1; {good}extra"), "多个 cookie、其中那一个是脏的"),
            (format!("someother={}", srv.token), "值对但名字不对"),
            (format!("{}=", COOKIE_NAME), "名字对但值为空"),
            (COOKIE_NAME.to_string(), "只有名字、没有 ="),
            ("".to_string(), "空 cookie 头"),
        ];
        for (cookie, why) in must_reject {
            let r = client
                .get(format!("{}/api/jobs", srv.base))
                .header("Host", "127.0.0.1")
                .header("Cookie", &cookie)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{why} 必须 401（cookie={cookie:?}）");
        }

        let must_accept: Vec<(String, &str)> = vec![
            (good.clone(), "标准的单个 cookie"),
            (format!("a=1; {good}"), "多个 cookie，前面还有一个"),
            (format!("a=1; {good}; b=2"), "多个 cookie，前后都有"),
            (format!("a=1;{good}"), "分号后没有空格（不太规范但客户端可能这么发）"),
        ];
        for (cookie, why) in must_accept {
            let r = client
                .get(format!("{}/api/jobs", srv.base))
                .header("Host", "127.0.0.1")
                .header("Cookie", &cookie)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK, "{why} 必须 200（cookie={cookie:?}）");
        }
    }

    #[tokio::test]
    async fn auth_converts_t_query_to_cookie_and_strips_it() {
        let srv = spawn_test_server().await;
        // ?t= 正确 → 302 到剥掉 t 的路径 + Set-Cookie（SameSite=Strict）。
        // 关闭自动重定向：否则 reqwest 会立刻跟进 302、撞上无 cookie 的 401，
        // 我们就看不到 302 本身的 Set-Cookie 了。
        let no_redirect = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let r = no_redirect.get(format!("{}/api/jobs?t={}&job={}", srv.base, srv.token, srv.job_id))
            .header("Host", "127.0.0.1")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER, "?t= 正确应 302");
        assert_eq!(
            r.headers().get(axum::http::header::LOCATION).and_then(|v| v.to_str().ok()),
            Some(format!("/api/jobs?job={}", srv.job_id)).as_deref(),
            "302 应剥掉 t 保留其余参数"
        );
        let cookie = r.headers().get(axum::http::header::SET_COOKIE).and_then(|v| v.to_str().ok()).unwrap_or("");
        assert!(cookie.contains(&format!("{}={}", COOKIE_NAME, srv.token)), "应下发 token cookie: {cookie}");
        assert!(cookie.contains("SameSite=Strict"), "cookie 必须 SameSite=Strict: {cookie}");
        // 拿到 cookie 之后 → 200。
        let r = reqwest::Client::new()
            .get(format!("{}/api/jobs", srv.base))
            .header("Host", "127.0.0.1")
            .header("Cookie", cookie.split(';').next().unwrap())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn jobs_list_and_detail_come_from_history_dir() {
        let srv = spawn_test_server().await;
        let client = reqwest::Client::new();
        let cookie = format!("{}={}", COOKIE_NAME, srv.token);
        // health 不吃 token（探活口），但吃 Host 校验。
        let r = client.get(format!("{}/api/health", srv.base)).header("Host", "127.0.0.1").send().await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let jobs: serde_json::Value = client
            .get(format!("{}/api/jobs", srv.base))
            .header("Host", "127.0.0.1")
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(jobs["jobs"][0]["jobId"], srv.job_id);
        assert_eq!(jobs["jobs"][0]["project"], "demo");
        let detail: serde_json::Value = client
            .get(format!("{}/api/jobs/{}", srv.base, srv.job_id))
            .header("Host", "127.0.0.1")
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(detail["meta"]["cwd"], srv.home.display().to_string(), "meta 原样透传");
        assert_eq!(detail["eventsCount"], 2);
        assert!(detail["buildLogBytes"].as_u64().unwrap() > 0);
    }

    /// PWA 静态资产：manifest/icon/SW 由 daemon 编译进二进制提供，且**不吃 cookie**（Host 校验
    /// 之后按精确路径豁免——Chrome 自己请求这几样时不带页面 cookie，要鉴权就永远装不上）。
    /// 下面最后两条断言把这个边界钉住：**无 cookie 拿 manifest 必须 200，无 cookie 打
    /// `/api/jobs` 必须 401**——放开的是四个不含数据的静态文件，不是任何构建数据。
    /// SW 是网络直通、no-store，绝不缓存实时 SSE/job 内容。
    #[tokio::test]
    async fn pwa_assets_are_served_with_expected_types_and_no_cache_sw() {
        let srv = spawn_test_server().await;
        let client = reqwest::Client::new();
        let cookie = format!("{}={}", COOKIE_NAME, srv.token);
        let manifest = client.get(format!("{}/manifest.json", srv.base))
            .header("Host", "127.0.0.1").header("Cookie", &cookie).send().await.unwrap();
        assert_eq!(manifest.status(), StatusCode::OK);
        assert!(manifest.headers()[axum::http::header::CONTENT_TYPE].to_str().unwrap().starts_with("application/manifest+json"));
        let value: serde_json::Value = manifest.json().await.unwrap();
        assert_eq!(value["name"], "forge 构建观察台");
        assert_eq!(value["start_url"], "/");
        assert_eq!(value["display"], "standalone");
        // 图标 URL 带 `?v=N`：Chrome 只在 manifest 变化时才重新拉已安装 PWA 的图标，
        // 换图标时必须同步递增 N，否则已安装用户的程序坞图标永远停在旧图。
        assert_eq!(value["icons"][0]["src"], "/icon-192.png?v=2");
        assert_eq!(value["icons"][0]["sizes"], "192x192");
        assert_eq!(value["icons"][0]["type"], "image/png");

        let icon = client.get(format!("{}/icon.svg", srv.base))
            .header("Host", "127.0.0.1").header("Cookie", &cookie).send().await.unwrap();
        assert_eq!(icon.status(), StatusCode::OK);
        assert!(icon.headers()[axum::http::header::CONTENT_TYPE].to_str().unwrap().starts_with("image/svg+xml"));
        assert!(icon.text().await.unwrap().contains("<svg"));
        let icon_png = client.get(format!("{}/icon-192.png", srv.base))
            .header("Host", "127.0.0.1").header("Cookie", &cookie).send().await.unwrap();
        assert_eq!(icon_png.status(), StatusCode::OK);
        assert_eq!(icon_png.headers()[axum::http::header::CONTENT_TYPE], "image/png");
        let png = icon_png.bytes().await.unwrap();
        assert!(png.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]), "192px 图标必须是有效 PNG 签名");
        assert_eq!(value["icons"][1]["src"], "/icon-512.png?v=2");
        assert_eq!(value["icons"][1]["sizes"], "512x512");
        let icon_512 = client.get(format!("{}/icon-512.png?v=2", srv.base))
            .header("Host", "127.0.0.1").header("Cookie", &cookie).send().await.unwrap();
        assert_eq!(icon_512.status(), StatusCode::OK);
        assert_eq!(icon_512.headers()[axum::http::header::CONTENT_TYPE], "image/png");
        let png = icon_512.bytes().await.unwrap();
        assert!(png.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]), "512px 图标必须是有效 PNG 签名");

        let sw = client.get(format!("{}/sw.js", srv.base))
            .header("Host", "127.0.0.1").header("Cookie", &cookie).send().await.unwrap();
        assert_eq!(sw.status(), StatusCode::OK);
        assert_eq!(sw.headers()[axum::http::header::CACHE_CONTROL], "no-store");
        let sw_body = sw.text().await.unwrap();
        assert!(sw_body.contains("fetch(event.request)") && !sw_body.contains("caches."), "SW 必须网络直通、零缓存");

        // Chrome 自身 manifest/icon/SW 请求不带页面 cookie，静态安装资产必须公开；
        // 但真实 API 仍必须鉴权（不因 PWA 放开任何构建数据）。
        let unauth_manifest = client.get(format!("{}/manifest.json", srv.base)).header("Host", "127.0.0.1").send().await.unwrap();
        assert_eq!(unauth_manifest.status(), StatusCode::OK);
        let unauth_api = client.get(format!("{}/api/jobs", srv.base)).header("Host", "127.0.0.1").send().await.unwrap();
        assert_eq!(unauth_api.status(), StatusCode::UNAUTHORIZED);
    }

    // ── 前端资源嵌入（2026-09-11 工程化改造）─────────────────────────────────
    //
    // 这一组守的是**这次改造新引入的那条边界**。旧页面时代只有「5 条公开路径不吃 cookie」
    // 这一条存在；另外两条（页面自身的 JS/CSS 能不能被取到、取不到时响不响）是 Vite
    // 引入 /assets/* 之后才有的——而它们的失效形态都是"页面白屏"，跟"内容为空"同形。

    /// 简洁的 GET：返回 (状态码, Content-Type, 正文)。`cookie` 为 None 就**不带** cookie。
    async fn http_get(base: &str, path: &str, cookie: Option<&str>) -> (StatusCode, Option<String>, Vec<u8>) {
        let mut req = reqwest::Client::new().get(format!("{base}{path}")).header("Host", "127.0.0.1");
        if let Some(c) = cookie {
            req = req.header("Cookie", c);
        }
        let r = req.send().await.unwrap();
        let status = r.status();
        let ct = r.headers().get(axum::http::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).map(str::to_string);
        let body = r.bytes().await.unwrap().to_vec();
        (status, ct, body)
    }

    /// 枚举内嵌资源里 `assets/` 前缀下的文件。
    ///
    /// 🔴 **从嵌入表里读，不写死哈希文件名**：Vite 每次构建都会换 `index-<hash>.js` 的名字，
    /// 写死的测试会随时间过期——而过期的红会训练人去改测试而不是看代码（§㊸ 同族）。
    fn embedded_asset_paths() -> Vec<String> {
        let mut v: Vec<String> = assets::UiAssets::iter().map(|n| n.to_string()).filter(|n| n.starts_with("assets/")).collect();
        v.sort();
        v
    }

    /// 🔴 **cookie 边界的双向测试**。这条边界是本模块安全模型里唯一"故意放开"的地方，
    /// 而**多放一条不会报任何错**——它只是静默地把一份数据暴露给任何本机网页。所以两向都断言，
    /// 且"要求 cookie"那一向必须同时验证「带 cookie 能拿到」——否则全都 401 也能让上半场通过。
    #[tokio::test]
    async fn cookie_boundary_is_exactly_the_declared_public_allowlist() {
        let srv = spawn_test_server().await;
        // 公开白名单：与 auth_middleware 里那个 `matches!` 逐条对应。
        for p in ["/api/health", "/manifest.json", "/icon.svg", "/icon-192.png", "/icon-512.png", "/sw.js"] {
            let (status, _, _) = http_get(&srv.base, p, None).await;
            assert_eq!(status, StatusCode::OK, "{p} 是公开静态/探活路径，无 cookie 必须 200");
        }

        let assets = embedded_asset_paths();
        assert!(
            !assets.is_empty(),
            "dist/ 里必须有 Vite 产出的 assets/*——没有的话页面引用的 JS/CSS 取不到，页面白屏"
        );

        // 必须要求 cookie 的：页面本体、SPA 深链、全部 /api/*、以及构建资源。
        let mut guarded: Vec<String> = vec![
            "/".to_string(),
            "/acme-app/job_x".to_string(),
            "/api/jobs".to_string(),
            "/api/jobs/job_x".to_string(),
            "/api/jobs/job_x/events/raw".to_string(),
            "/assets/".to_string(),
        ];
        guarded.extend(assets.iter().map(|a| format!("/{a}")));

        for p in &guarded {
            let (status, _, _) = http_get(&srv.base, p, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{p} 无 cookie 必须 401（不得进公开白名单）");
        }
        // 反向：带上正确 cookie 后，构建资源必须真的能取到（完整往返）。
        let cookie = format!("{}={}", COOKIE_NAME, srv.token);
        for a in &assets {
            let path = format!("/{a}");
            let (status, ct, body) = http_get(&srv.base, &path, Some(&cookie)).await;
            assert_eq!(status, StatusCode::OK, "{path} 带 cookie 必须 200");
            assert!(!body.is_empty(), "{path} 不应为空");
            assert_ne!(
                ct.unwrap_or_default(),
                "application/octet-stream",
                "{path} 的 Content-Type 落到了兜底值——content_type_for 没覆盖这个扩展名"
            );
        }
    }

    /// 页面本体必须是**构建出的 SPA 外壳**，且外壳引用的资源真的取得到。
    ///
    /// 这条防的是"看起来页面在、其实什么都没加载"：旧断言只要 body 里含「forge 构建观察台」
    /// 就过，而那个字符串在 title 里、白屏页面照样有它。所以这里断言挂载点 + 引用 + 资源可取
    /// 三件事连起来。
    #[tokio::test]
    async fn spa_shell_is_the_built_page_and_its_referenced_assets_are_served() {
        let srv = spawn_test_server().await;
        let cookie = format!("{}={}", COOKIE_NAME, srv.token);
        let (status, ct, body) = http_get(&srv.base, "/", Some(&cookie)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(ct.unwrap_or_default().starts_with("text/html"), "页面必须是 text/html");
        let html = String::from_utf8_lossy(&body).to_string();
        assert!(html.contains("id=\"root\""), "页面必须是构建出的 React 外壳（含 #root 挂载点）: {html}");
        assert!(html.contains("/assets/"), "外壳必须引用 /assets/ 下的构建资源（否则一定白屏）: {html}");
        // 从 HTML 里把引用抠出来逐个取——**不写死文件名**，但也不需要枚举嵌入表：
        // 这条断言问的正是"外壳引用的东西取不取得到"，两者必须来自同一次构建。
        let mut refs = 0;
        for part in html.split("\"/assets/").skip(1) {
            let name = part.split('"').next().unwrap_or("");
            if name.is_empty() {
                continue;
            }
            refs += 1;
            let (st, _, b) = http_get(&srv.base, &format!("/assets/{name}"), Some(&cookie)).await;
            assert_eq!(st, StatusCode::OK, "外壳引用了 /assets/{name}，但它取不到——页面会白屏");
            assert!(!b.is_empty(), "/assets/{name} 不应为空");
        }
        assert!(refs > 0, "外壳里必须至少引用一个 /assets/ 资源: {html}");
    }

    /// 构建资源的取用：命中嵌入表 → 200 + 扩展名对应的 Content-Type；未命中 → 404 **纯文本**。
    /// ⚠️ 未命中必须是 404 而不是回页面 HTML——浏览器会把 HTML 当 JS 执行，报一串语法错误，
    /// 看起来像"我们的代码写错了"，而真相是资源没取到。
    #[tokio::test]
    async fn spa_assets_are_served_from_embed_and_unknown_ones_404() {
        let srv = spawn_test_server().await;
        let cookie = format!("{}={}", COOKIE_NAME, srv.token);
        for a in embedded_asset_paths() {
            let path = format!("/{a}");
            let (status, ct, body) = http_get(&srv.base, &path, Some(&cookie)).await;
            assert_eq!(status, StatusCode::OK, "{path} 必须 200");
            let ct = ct.unwrap_or_default();
            let want = if a.ends_with(".css") {
                "text/css"
            } else if a.ends_with(".js") {
                "text/javascript"
            } else {
                ""
            };
            if !want.is_empty() {
                assert!(ct.starts_with(want), "{path} 的 Content-Type 应为 {want}，实际 {ct}");
            }
            assert!(!body.is_empty());
        }
        for bad in ["/assets/does-not-exist.js", "/assets/", "/assets/nested/deep.js"] {
            let (status, _, body) = http_get(&srv.base, bad, Some(&cookie)).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{bad} 必须 404");
            assert!(
                String::from_utf8_lossy(&body).len() < 200 && !String::from_utf8_lossy(&body).contains("<html"),
                "{bad} 不得回页面 HTML"
            );
        }
        // 静态扩展名白名单的老行为不能被 /assets/ 这一支带跑偏：`/app.js` 仍必须 404。
        let (status, _, _) = http_get(&srv.base, "/app.js", Some(&cookie)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "/app.js 仍必须 404（它不在 dist/ 里）");
    }

    /// 路径穿越闸（`safe_asset_key`）——**纯函数测试**，理由见该函数注释：
    /// 字面量 `..` 会被 reqwest/浏览器在发请求前就规范化掉，**用 HTTP 根本到不了那一行**。
    #[test]
    fn asset_path_traversal_guard_rejects_escapes() {
        // 合法键：Vite 产出的资源长这样。
        assert!(safe_asset_key("index-DHEs9bBZ.css"));
        assert!(safe_asset_key("index-CKZ3OrVQ.js"));
        assert!(safe_asset_key("nested/deep.js"), "子目录是合法的（Vite 也支持）");
        // 越界：空、向上跳、绝对路径。
        assert!(!safe_asset_key(""), "空键必须拒（/assets/ 不该被当成资源）");
        assert!(!safe_asset_key("../index.html"));
        assert!(!safe_asset_key("a/../../index.html"));
        assert!(!safe_asset_key("/etc/passwd"));
        assert!(!safe_asset_key("..\\index.html"), "反斜杠形式也要挡（Windows 路径语义）");
    }

    /// 缺资源时必须**响**：`serve_asset` 拿不到东西时给 500 + 说明，不是 404、不是空 200。
    /// 这是"错了但什么都不响"的正面对照——空 200 会让页面白屏而没有任何线索。
    #[test]
    fn missing_asset_is_a_loud_500_not_a_silent_empty_200() {
        let response = serve_asset("definitely-not-a-real-asset.js", "text/javascript; charset=utf-8");
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR, "缺资源必须 500（会响），不能静默");
    }

    /// B6 下载端点：只按该 job events 中 artifact_completed 的 index/localPath 找文件，
    /// 调用方没有路径参数可注入；下载 Content-Disposition 使用事件 name；文件缺失 404。
    #[tokio::test]
    async fn artifact_download_uses_job_event_path_and_handles_missing_file() {
        let srv = spawn_test_server().await;
        let artifact = srv.home.join("app debug.apk");
        std::fs::write(&artifact, b"APK-BYTES").unwrap();
        let event = serde_json::json!({
            "localSeq": 2,
            "recvAtMs": 3,
            "invocationId": "sess_a",
            "event": {
                "event": "artifact_completed",
                "index": 7,
                "name": "app debug.apk",
                "localPath": artifact.display().to_string(),
                "bytesTransferred": 9
            }
        });
        let events = srv.home.join("history").join(&srv.job_id).join(EVENTS_FILE);
        let mut raw = std::fs::read_to_string(&events).unwrap();
        raw.push_str(&event.to_string()); raw.push('\n');
        std::fs::write(&events, raw).unwrap();
        let client = reqwest::Client::new();
        let cookie = format!("{}={}", COOKIE_NAME, srv.token);
        let r = client
            .get(format!("{}/api/jobs/{}/artifacts/7", srv.base, srv.job_id))
            .header("Host", "127.0.0.1")
            .header("Cookie", &cookie)
            .send().await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(r.headers()[axum::http::header::CONTENT_TYPE], "application/octet-stream");
        assert!(r.headers()[axum::http::header::CONTENT_DISPOSITION].to_str().unwrap().contains("app debug.apk"));
        assert_eq!(r.bytes().await.unwrap().as_ref(), b"APK-BYTES");
        // 任意 index 不是任意 path：不存在事件索引 404。
        let r = client
            .get(format!("{}/api/jobs/{}/artifacts/999", srv.base, srv.job_id))
            .header("Host", "127.0.0.1")
            .header("Cookie", &cookie)
            .send().await.unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        // 事件有记录但用户手动删了文件：404（不返回空下载/500）。
        std::fs::remove_file(&artifact).unwrap();
        let r = client
            .get(format!("{}/api/jobs/{}/artifacts/7", srv.base, srv.job_id))
            .header("Host", "127.0.0.1")
            .header("Cookie", &cookie)
            .send().await.unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }

    /// 事件 SSE：全量首连 + Last-Event-ID 按 localSeq 续传（发过的不重发）。
    #[tokio::test]
    async fn events_sse_streams_all_then_resumes_by_local_seq() {
        let srv = spawn_test_server().await;
        let client = reqwest::Client::new();
        let cookie = format!("{}={}", COOKIE_NAME, srv.token);
        let url = format!("{}/api/jobs/{}/events", srv.base, srv.job_id);

        // 首连：收到全部 2 条（含信封的 invocationId）。
        let mut stream = client
            .get(&url)
            .header("Host", "127.0.0.1")
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap()
            .bytes_stream();
        let mut acc = String::new();
        for _ in 0..20 {
            // timeout 包住后是 Result<Option<Result<Bytes, _>>, Elapsed>。
            if let Ok(Some(Ok(chunk))) = tokio::time::timeout(std::time::Duration::from_secs(2), StreamExt::next(&mut stream)).await {
                acc.push_str(&String::from_utf8_lossy(&chunk));
                if acc.contains("\"localSeq\":1") {
                    break;
                }
            }
        }
        assert!(acc.contains("\"localSeq\":0") && acc.contains("\"localSeq\":1"), "首连应收全量: {acc}");
        assert!(acc.contains("sess_a"), "信封的 invocationId 应随事件一起下发（诊断页要用）");

        // 续传：Last-Event-ID: 1 → 只收新增（先给文件追加第 3 条）。
        std::fs::write(
            srv.home.join("history").join(&srv.job_id).join(EVENTS_FILE),
            "{\"localSeq\":0,\"recvAtMs\":1,\"invocationId\":\"sess_a\",\"event\":{\"event\":\"session_started\"}}\n{\"localSeq\":1,\"recvAtMs\":2,\"invocationId\":\"sess_a\",\"event\":{\"event\":\"status\",\"jobStatus\":\"running\"}}\n{\"localSeq\":2,\"recvAtMs\":3,\"invocationId\":\"sess_a\",\"event\":{\"event\":\"completed\"}}\n",
        )
        .unwrap();
        let mut stream = client
            .get(&url)
            .header("Host", "127.0.0.1")
            .header("Cookie", &cookie)
            .header("Last-Event-ID", "1")
            .send()
            .await
            .unwrap()
            .bytes_stream();
        let mut acc2 = String::new();
        for _ in 0..20 {
            // timeout 包住后是 Result<Option<Result<Bytes, _>>, Elapsed>。
            if let Ok(Some(Ok(chunk))) = tokio::time::timeout(std::time::Duration::from_secs(2), StreamExt::next(&mut stream)).await {
                acc2.push_str(&String::from_utf8_lossy(&chunk));
                if acc2.contains("\"localSeq\":2") {
                    break;
                }
            }
        }
        assert!(acc2.contains("\"localSeq\":2"), "续传应收新增: {acc2}");
        assert!(!acc2.contains("\"localSeq\":0") && !acc2.contains("\"localSeq\":1"), "续传不得重发已收的行: {acc2}");
    }

    /// 🔴 pending 记录可见性（team-lead 裁定）：提交阶段就失败的构建没有 jobId，
    /// /api/jobs 必须用 runId 把 `history/pending/<runId>/` 列出来（pending=true），
    /// 详情/事件按 runId 寻址——「落了盘却列不出来等于没落」。
    #[tokio::test]
    async fn pending_failed_records_are_listed_and_addressable_by_run_id() {
        let srv = spawn_test_server().await;
        // 造一条失败 pending：无 jobId、meta 带终态（file_sink Error 分支的产物形态）。
        let run_id = "sess_manualtest_1";
        let p = srv.home.join("history").join("pending").join(run_id);
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(
            p.join(META_FILE),
            serde_json::json!({
                "project": "demo", "cwd": "/ws/app",
                "command": ["forge", "./gradlew", ":app:build"],
                "status": "failed", "childState": "failed", "exitCode": 2,
                "errorCode": "BAD_TOKEN", "finishedAt": 1788000000000u64,
                "startedAt": 1787999999000u64, "truncated": false,
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            p.join(EVENTS_FILE),
            "{\"localSeq\":0,\"recvAtMs\":1,\"invocationId\":\"sess_manualtest_1\",\"event\":{\"event\":\"error\",\"stage\":\"submit\",\"code\":\"BAD_TOKEN\"}}\n",
        )
        .unwrap();

        let client = reqwest::Client::new();
        let cookie = format!("{}={}", COOKIE_NAME, srv.token);
        // 列表：pending 记录在列，pending=true、id=runId。
        let jobs: serde_json::Value = client
            .get(format!("{}/api/jobs", srv.base))
            .header("Host", "127.0.0.1")
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let pending_entry = jobs["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|j| j["id"] == run_id)
            .unwrap_or_else(|| panic!("pending 记录必须在列表里: {jobs}"))
            .clone();
        assert_eq!(pending_entry["pending"], true);
        assert_eq!(pending_entry["status"], "failed");
        // 详情按 runId 寻址。
        let detail: serde_json::Value = client
            .get(format!("{}/api/jobs/{run_id}", srv.base))
            .header("Host", "127.0.0.1")
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(detail["eventsCount"], 1);
        assert_eq!(detail["meta"]["errorCode"], "BAD_TOKEN");
        let _ = std::fs::remove_dir_all(&srv.home);
    }

    /// 🔴 A2 回归（两段）：① `?offset=` 字节偏移续传真生效——不含 offset 之前的内容；
    /// ② **同一批读出的多行必须各有自己的 id（= 本行的字节偏移）**。
    ///
    /// ⚠️ 区间选择的教训（§㊸ 自查）：第一版测试只断言 `id >= offset` 且单行区间——
    /// 「内容对、id 全写批尾」这个更笨的实现恰好能通过它（批尾 id 当然 ≥ offset，
    /// 而单行区间在结构上分不出逐行 id 和批尾 id）。实际后果：一批 64KB 所有行同 id
    /// ⇒ 断线在批中间 ⇒ 客户端带批尾 id 重连 ⇒ 中间行**永久丢失**。所以这段测试
    /// 用「一批两行、断在中间」的区间：断言第一行的 id 恰等于它自己的字节偏移
    /// （批尾实现会给出 26 而不是 13，当场红），并验证带着第一行 id 重连不丢第二行。
    #[tokio::test]
    async fn log_sse_resumes_from_byte_offset_with_per_line_ids() {
        let srv = spawn_test_server().await;
        let client = reqwest::Client::new();
        let cookie = format!("{}={}", COOKIE_NAME, srv.token);
        // build.log："PLAIN LINE 1\n"（13 字节）+ "\x1b[31mRED LINE\x1b[0m\n"（18 字节）。
        // 第二行起始于 13。**测试区间特意用一批两行**（从 0 连接）：单行区间在结构上
        // 分不出「逐行 id」和「批尾 id」——那正是第一版测试没抓住缺陷的原因。
        let log_url = format!("{}/api/jobs/{}/log", srv.base, srv.job_id);

        // ① 一批两行：两条 id 必须各自等于本行的字节偏移（0 和 13），不是共享批尾。
        let mut stream = client
            .get(&log_url)
            .header("Host", "127.0.0.1")
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap()
            .bytes_stream();
        let mut acc = String::new();
        for _ in 0..20 {
            if let Ok(Some(Ok(chunk))) = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                futures_util::StreamExt::next(&mut stream),
            )
            .await
            {
                acc.push_str(&String::from_utf8_lossy(&chunk));
                if acc.contains("RED LINE") {
                    break;
                }
            }
        }
        assert!(acc.contains("PLAIN LINE 1") && acc.contains("RED LINE"), "从 0 应收全量两行: {acc}");
        let ids: Vec<u64> = acc
            .lines()
            .filter(|l| l.starts_with("id: "))
            .filter_map(|l| l["id: ".len()..].parse().ok())
            .collect();
        assert_eq!(ids, vec![0, 13], "每行的 id 必须是本行字节偏移（批尾 id = 断线丢中间行）: {acc}");

        // ② 断线窗口（数据丢失场景本身）：客户端只收到第一行（id=0）后掉线，带
        // Last-Event-ID: 0 重连 ⇒ 两行都得再来（第二行不许丢）。批尾 id 实现下第一行
        // 会带 id=13，重连从 13 起，第二行永久丢——这个断言对它当场红。
        let mut stream = client
            .get(&log_url)
            .header("Host", "127.0.0.1")
            .header("Cookie", &cookie)
            .header("Last-Event-ID", "0")
            .send()
            .await
            .unwrap()
            .bytes_stream();
        let mut acc2 = String::new();
        for _ in 0..20 {
            if let Ok(Some(Ok(chunk))) = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                futures_util::StreamExt::next(&mut stream),
            )
            .await
            {
                acc2.push_str(&String::from_utf8_lossy(&chunk));
                if acc2.contains("RED LINE") {
                    break;
                }
            }
        }
        assert!(acc2.contains("PLAIN LINE 1") && acc2.contains("RED LINE"),
            "带 id=0 重连必须两行都补发（批尾 id 实现会只从 13 起、丢第二行）: {acc2}");
        let ids2: Vec<u64> = acc2
            .lines()
            .filter(|l| l.starts_with("id: "))
            .filter_map(|l| l["id: ".len()..].parse().ok())
            .collect();
        assert_eq!(ids2, vec![0, 13], "重连后的 id 记账必须从行首重算: {acc2}");
        let _ = std::fs::remove_dir_all(&srv.home);
    }

    /// build.log 懒创建前打开日志 SSE 必须返回 200 并等待文件出现后推送；不存在的 job 仍返回 404。
    #[tokio::test]
    async fn log_sse_waits_for_lazy_build_log_creation_and_streams_lines() {
        let srv = spawn_test_server().await;
        let client = reqwest::Client::new();
        let cookie = format!("{}={}", COOKIE_NAME, srv.token);
        let log_path = srv.home.join("history").join(&srv.job_id).join(BUILD_LOG_FILE);
        std::fs::remove_file(&log_path).unwrap();

        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client
                .get(format!("{}/api/jobs/{}/log?offset=0", srv.base, srv.job_id))
                .header("Host", "127.0.0.1")
                .header("Cookie", &cookie)
                .send(),
        )
        .await
        .expect("建立 SSE 连接不应超时")
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let content_type = resp
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            content_type.contains("text/event-stream"),
            "应返回 SSE 响应头: {content_type}"
        );

        let mut stream = resp.bytes_stream();
        let line1 = "[forge] 同步完成\n";
        let line2 = "BUILD LINE 1\n";
        std::fs::write(&log_path, format!("{line1}{line2}")).unwrap();

        let mut acc = String::new();
        for _ in 0..20 {
            if let Ok(Some(Ok(chunk))) = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                futures_util::StreamExt::next(&mut stream),
            )
            .await
            {
                acc.push_str(&String::from_utf8_lossy(&chunk));
                if acc.contains("BUILD LINE 1") {
                    break;
                }
            }
        }
        assert!(
            acc.contains("[forge] 同步完成") && acc.contains("BUILD LINE 1"),
            "同一条 SSE 流应收到懒创建后写入的两行日志: {acc}"
        );
        let ids: Vec<u64> = acc
            .lines()
            .filter(|l| l.starts_with("id: "))
            .filter_map(|l| l["id: ".len()..].parse().ok())
            .collect();
        assert_eq!(
            ids,
            vec![0, line1.len() as u64],
            "懒创建后推送的每行 id 必须等于其真实字节偏移: {acc}"
        );

        let missing = client
            .get(format!("{}/api/jobs/job_nonexistent/log?offset=0", srv.base))
            .header("Host", "127.0.0.1")
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        let _ = std::fs::remove_dir_all(&srv.home);
    }

    /// 断线重连时 URL 仍带 ?offset=0，但浏览器附带的 Last-Event-ID 必须优先于 query 参数。
    #[tokio::test]
    async fn log_sse_prefers_last_event_id_over_offset_on_reconnect() {
        let srv = spawn_test_server().await;
        let client = reqwest::Client::new();
        let cookie = format!("{}={}", COOKIE_NAME, srv.token);
        let mut stream = client
            .get(format!("{}/api/jobs/{}/log?offset=0", srv.base, srv.job_id))
            .header("Host", "127.0.0.1")
            .header("Cookie", &cookie)
            .header("Last-Event-ID", "13")
            .send()
            .await
            .unwrap()
            .bytes_stream();

        let mut acc = String::new();
        for _ in 0..20 {
            if let Ok(Some(Ok(chunk))) = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                futures_util::StreamExt::next(&mut stream),
            )
            .await
            {
                acc.push_str(&String::from_utf8_lossy(&chunk));
                if acc.contains("RED LINE") {
                    break;
                }
            }
        }
        assert!(acc.contains("RED LINE"), "应从 Last-Event-ID=13 处续传第二行: {acc}");
        assert!(
            !acc.contains("PLAIN LINE 1"),
            "Last-Event-ID 必须优先于 ?offset=0，不应重放第一行: {acc}"
        );
        let ids: Vec<u64> = acc
            .lines()
            .filter(|l| l.starts_with("id: "))
            .filter_map(|l| l["id: ".len()..].parse().ok())
            .collect();
        assert_eq!(ids, vec![13], "续传行 id 应为 13: {acc}");
        let _ = std::fs::remove_dir_all(&srv.home);
    }

    /// events.ndjson 尚未创建时打开事件 SSE 必须返回 200 并等待文件出现后推送；不存在的 job 仍返回 404。
    #[tokio::test]
    async fn events_sse_waits_for_lazy_events_file_creation() {
        let srv = spawn_test_server().await;
        let client = reqwest::Client::new();
        let cookie = format!("{}={}", COOKIE_NAME, srv.token);
        let events_path = srv.home.join("history").join(&srv.job_id).join(EVENTS_FILE);
        std::fs::remove_file(&events_path).unwrap();

        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client
                .get(format!("{}/api/jobs/{}/events", srv.base, srv.job_id))
                .header("Host", "127.0.0.1")
                .header("Cookie", &cookie)
                .send(),
        )
        .await
        .expect("建立事件 SSE 连接不应超时")
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let content_type = resp
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            content_type.contains("text/event-stream"),
            "应返回 SSE 响应头: {content_type}"
        );

        let mut stream = resp.bytes_stream();
        std::fs::write(
            &events_path,
            "{\"localSeq\":0,\"recvAtMs\":10,\"invocationId\":\"sess_lazy\",\"event\":{\"event\":\"session_started\",\"cwd\":\"/tmp\"}}\n",
        )
        .unwrap();

        let mut acc = String::new();
        for _ in 0..20 {
            if let Ok(Some(Ok(chunk))) = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                futures_util::StreamExt::next(&mut stream),
            )
            .await
            {
                acc.push_str(&String::from_utf8_lossy(&chunk));
                if acc.contains("sess_lazy") {
                    break;
                }
            }
        }
        assert!(
            acc.contains("sess_lazy") && acc.contains("id: 0"),
            "同一条事件 SSE 流应收到懒创建后写入的事件: {acc}"
        );

        let missing = client
            .get(format!("{}/api/jobs/job_nonexistent/events", srv.base))
            .header("Host", "127.0.0.1")
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        let _ = std::fs::remove_dir_all(&srv.home);
    }


    /// 廉价提取函数（首包 12~25s 修复的核心）：不解析 JSON 就能拿到 seq/kind。
    #[test]
    fn fast_extraction_handles_envelope_shape() {
        let line = "{\"localSeq\":17,\"recvAtMs\":1,\"invocationId\":\"sess\",\"event\":{\"event\":\"log\",\"jobId\":\"job_x\"}}";
        assert_eq!(fast_local_seq(line), Some(17));
        assert_eq!(fast_event_kind(line), Some("log"));
        // 非信封形状：None 而不是 panic。
        assert_eq!(fast_local_seq("garbage"), None);
        assert_eq!(fast_event_kind("{}"), None);
        // payload 里碰巧含 tag 子串的行：kind 提取取第一个 tag 标记后的值（信封形态
        // 决定第一个就是真 tag）；seq 提取锚定行首前缀，payload 注入不影响。
        let tricky = "{\"localSeq\":3,\"invocationId\":\"s\",\"event\":{\"event\":\"log\",\"line\":\"{\"localSeq\":999\"}}";
        assert_eq!(fast_local_seq(tricky), Some(3));
        assert_eq!(fast_event_kind(tricky), Some("log"));
    }

    /// 🔴 raw 端点 + ?after= 尾随（诊断页的新数据通道）：
    /// raw 一次拿全量文本；?after=N 的 SSE 只发 N 之后的新增。
    #[tokio::test]
    async fn events_raw_and_after_resume() {
        let srv = spawn_test_server().await;
        std::fs::write(
            srv.home.join("history").join(&srv.job_id).join(EVENTS_FILE),
            "{\"localSeq\":0,\"recvAtMs\":1,\"invocationId\":\"s\",\"event\":{\"event\":\"session_started\"}}\n\
             {\"localSeq\":1,\"recvAtMs\":2,\"invocationId\":\"s\",\"event\":{\"event\":\"status\"}}\n",
        )
        .unwrap();
        let client = reqwest::Client::new();
        let cookie = format!("{}={}", COOKIE_NAME, srv.token);
        // raw：全量文本、text/plain。
        let r = client
            .get(format!("{}/api/jobs/{}/events/raw", srv.base, srv.job_id))
            .header("Host", "127.0.0.1")
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert!(r.headers()["content-type"].to_str().unwrap().starts_with("text/plain"));
        let body = r.text().await.unwrap();
        assert!(body.contains("session_started") && body.contains("\"status\""));
        // ?after=1：只发新增（尾随语义，服务端廉价跳过已收的行）。
        let mut stream = client
            .get(format!("{}/api/jobs/{}/events?after=1", srv.base, srv.job_id))
            .header("Host", "127.0.0.1")
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap()
            .bytes_stream();
        std::fs::write(
            srv.home.join("history").join(&srv.job_id).join(EVENTS_FILE),
            "{\"localSeq\":0,\"recvAtMs\":1,\"invocationId\":\"s\",\"event\":{\"event\":\"session_started\"}}\n\
             {\"localSeq\":1,\"recvAtMs\":2,\"invocationId\":\"s\",\"event\":{\"event\":\"status\"}}\n\
             {\"localSeq\":2,\"recvAtMs\":3,\"invocationId\":\"s\",\"event\":{\"event\":\"completed\"}}\n",
        )
        .unwrap();
        let mut acc = String::new();
        for _ in 0..20 {
            if let Ok(Some(Ok(chunk))) = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                futures_util::StreamExt::next(&mut stream),
            )
            .await
            {
                acc.push_str(&String::from_utf8_lossy(&chunk));
                if acc.contains("completed") {
                    break;
                }
            }
        }
        assert!(acc.contains("completed"), "?after=1 应只尾随新增: {acc}");
        assert!(!acc.contains("session_started") && !acc.contains("\"event\":{\"event\":\"status\""), "after 之前的行不得重放: {acc}");
        let _ = std::fs::remove_dir_all(&srv.home);
    }

    /// 🔴 路由判据（team-lead 定的 4 条里服务端能测的 3 条）：
    /// ① 深链 /<project>/<jobId> 返回页面本体（SPA fallback，刷新/直达不 404）；
    /// ② 未匹配的 /api/* 返回 404 而不是 HTML（客户端会把 HTML 当 JSON 吞）；
    /// ③ 深链带 ?t= → 302 剥掉 t、Location 保持深路径。
    #[tokio::test]
    async fn spa_fallback_serves_deep_links_but_not_api_paths() {
        let srv = spawn_test_server().await;
        let client = reqwest::Client::new();
        let cookie = format!("{}={}", COOKIE_NAME, srv.token);
        let no_redirect = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        // ① 深链（含 URL 编码的项目名）→ 200 + 页面 HTML。
        let r = client
            .get(format!("{}/{}%2F子目录/{}", srv.base, "acme-app", srv.job_id))
            .header("Host", "127.0.0.1")
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "深链必须 200（SPA fallback）");
        assert!(r.text().await.unwrap().contains("forge 构建观察台"), "应返回页面本体");
        // ② 未匹配 /api/* → 404 纯文本，不是 HTML。
        let r = client
            .get(format!("{}/api/nonexistent", srv.base))
            .header("Host", "127.0.0.1")
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "未知 API 路径必须 404");
        // 🔴 含点项目名的项目列表路由必须 200（reviewer 打穿的场景：项目名可含点，
        // 「末段含点即 404」会把含点项目的列表页打成 404）。
        for p in ["/foo.bar", "/foo.bar/", "/app.v2"] {
            let r = client
                .get(format!("{}{}", srv.base, p))
                .header("Host", "127.0.0.1")
                .header("Cookie", &cookie)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK, "含点项目列表 {p} 必须 200（SPA 深链）");
        }
        // 静态资源形态仍 404（扩展名白名单命中）。⚠️ 不能只测 .ico——「只拦 .ico」
        // 的退化实现能通过单代表断言（reviewer），故补非 ico 代表 + 大小写变体。
        for p in ["/favicon.ico", "/app.js", "/x.PNG"] {
            let r = client
                .get(format!("{}{}", srv.base, p))
                .header("Host", "127.0.0.1")
                .header("Cookie", &cookie)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::NOT_FOUND, "静态资源 {p} 必须 404");
        }
        // ③ 深链带 ?t= → 302 剥 t、保留深路径。
        let r = no_redirect
            .get(format!("{}/acme-app/{}?t={}", srv.base, srv.job_id, srv.token))
            .header("Host", "127.0.0.1")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            r.headers().get(axum::http::header::LOCATION).and_then(|v| v.to_str().ok()),
            Some(format!("/acme-app/{}", srv.job_id)).as_deref(),
            "302 应剥掉 t、保留深路径"
        );
        let _ = std::fs::remove_dir_all(&srv.home);
    }


    /// 🔴 qa 终验回归：/events 的 `?exclude=` 类型过滤——概览用它排除 log 行
    /// （大 job 的事件流 99% 是 log，全量重放即卡死页面）；不带参数的全量连接
    /// （诊断页用）必须一条不少。
    #[tokio::test]
    async fn events_sse_exclude_filter_keeps_full_stream_for_diagnostics() {
        let srv = spawn_test_server().await;
        // 追加一条 log 事件 + 一条 completed（log 是大头，其余是时间线）。
        std::fs::write(
            srv.home.join("history").join(&srv.job_id).join(EVENTS_FILE),
            "{\"localSeq\":0,\"recvAtMs\":1,\"invocationId\":\"s\",\"event\":{\"event\":\"session_started\"}}\n\
             {\"localSeq\":1,\"recvAtMs\":2,\"invocationId\":\"s\",\"event\":{\"event\":\"log\"}}\n\
             {\"localSeq\":2,\"recvAtMs\":3,\"invocationId\":\"s\",\"event\":{\"event\":\"completed\"}}\n",
        )
        .unwrap();
        let client = reqwest::Client::new();
        let cookie = format!("{}={}", COOKIE_NAME, srv.token);
        let collect = |url: String| {
            let client = client.clone();
            let cookie = cookie.clone();
            async move {
                let mut stream = client
                    .get(&url)
                    .header("Host", "127.0.0.1")
                    .header("Cookie", &cookie)
                    .send()
                    .await
                    .unwrap()
                    .bytes_stream();
                let mut acc = String::new();
                for _ in 0..20 {
                    if let Ok(Some(Ok(chunk))) = tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        futures_util::StreamExt::next(&mut stream),
                    )
                    .await
                    {
                        acc.push_str(&String::from_utf8_lossy(&chunk));
                        if acc.contains("completed") {
                            break;
                        }
                    }
                }
                acc
            }
        };
        // 概览流：exclude=log ⇒ log 行不出现，session_started/completed 都在。
        let overview = collect(format!("{}/api/jobs/{}/events?exclude=log", srv.base, srv.job_id)).await;
        assert!(overview.contains("session_started") && overview.contains("completed"), "时间线事件必须完整: {overview}");
        assert!(!overview.contains("\"event\":\"log\""), "log 行必须被排除: {overview}");
        // 诊断流：不带 exclude ⇒ 全量含 log（不能因为性能把原始流吃掉）。
        let full = collect(format!("{}/api/jobs/{}/events", srv.base, srv.job_id)).await;
        assert!(full.contains("session_started") && full.contains("completed") && full.contains("\"event\":\"log\""), "诊断全量流一条不少: {full}");
        let _ = std::fs::remove_dir_all(&srv.home);
    }

    /// 重跑 CSRF 闸：缺 Sec-Fetch-Site: same-origin 或 X-Forge-UI 一律 403——
    /// 跨站表单/简单请求带不了这两样，两道闸缺一不可（§㊾：两条防线漏掉的是不同的错）。
    #[tokio::test]
    async fn rerun_requires_csrf_headers_and_never_accepts_input() {
        let srv = spawn_test_server().await;
        let client = reqwest::Client::new();
        let cookie = format!("{}={}", COOKIE_NAME, srv.token);
        let url = format!("{}/api/jobs/{}/rerun", srv.base, srv.job_id);
        let base_headers = |req: reqwest::RequestBuilder| req.header("Host", "127.0.0.1").header("Cookie", &cookie);

        let r = base_headers(client.post(&url)).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "两个 CSRF 凭据都没有必须 403");
        let r = base_headers(client.post(&url)).header("X-Forge-UI", "1").send().await.unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "只有自定义头、缺 Sec-Fetch-Site 必须 403");
        let r = base_headers(client.post(&url)).header("Sec-Fetch-Site", "same-origin").send().await.unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "只有 Sec-Fetch-Site、缺自定义头必须 403");
        let r = base_headers(client.post(&url))
            .header("Sec-Fetch-Site", "same-origin")
            .header("X-Forge-UI", "1")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "两道闸齐备应放行（重跑用 meta 记录的命令，不接受输入）");
    }

    /// 🔴 **写端点的失败体只有一种形态**（2026-09-12）：`rerun` 的三种 409 里有两种、以及
    /// CSRF 的 403，以前都是**纯文本**，而走 `spawn_forge` 的那档是 JSON ⇒ 消费方得"两种都试"；
    /// 而**按状态码写死一句文案**的用法会给出错理由（用户被告知"没有可重跑的 command"，
    /// 真相是工作目录被删——§㉞）。
    ///
    /// ⚠️ 这条**刻意不断言文案内容**（文案会变），只钉形态 + `error` 非空：
    /// 消费方要原因就得读 `error`，而"读得到原因"正是这次统一的目的。
    /// ⚠️ 第 ② 段的触发方式与既有的 `rerun_without_any_recorded_command_is_409` 相同（那条只断言
    /// 状态码），这里判的是**形态**——两条各测一个维度，不是重复覆盖。
    ///
    /// ⚠️ **描述这条测试的判别力时别说成"三段各自都红"**（会被读成"有冗余/一条测试顺带盖三段"，
    /// 恰好相反）：准确说法是「**三个独立场景 × 一条共用断言**」——每个场景各有一段断言钉着它，
    /// **删掉任一场景那一段就没有东西拦它**，所以判别力是**并列**、不是冗余。
    /// （措辞是 team-lead 2026-09-12 更正的：我当时写成"三段各自独立、逐个都红"。）
    #[tokio::test]
    async fn write_endpoint_failures_share_one_json_shape() {
        let srv = spawn_test_server().await;
        let client = reqwest::Client::new();
        let cookie = format!("{}={}", COOKIE_NAME, srv.token);
        let url = format!("{}/api/jobs/{}/rerun", srv.base, srv.job_id);

        // ① CSRF 403：两道闸都没带。
        let r = client
            .post(&url)
            .header("Host", "127.0.0.1")
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        let error = assert_json_error_body(r).await;
        assert!(
            error.contains("X-Forge-UI"),
            "403 的文案要给出下一步（点名缺的那两个头）: {error}"
        );

        // ② rerun 的 409（"没有可重跑的命令"）：把两条命令来源都抹掉。
        let meta_path = srv.home.join("history").join(&srv.job_id).join(META_FILE);
        let mut meta: Value =
            serde_json::from_str(&std::fs::read_to_string(&meta_path).unwrap()).unwrap();
        meta.as_object_mut().unwrap().remove("command");
        meta.as_object_mut().unwrap().remove("forgeArgv");
        std::fs::write(&meta_path, meta.to_string()).unwrap();
        let r = client
            .post(&url)
            .header("Host", "127.0.0.1")
            .header("Cookie", &cookie)
            .header("Sec-Fetch-Site", "same-origin")
            .header("X-Forge-UI", "1")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CONFLICT);
        let error = assert_json_error_body(r).await;
        assert!(error.contains("forgeArgv"), "要能读出是哪种成因: {error}");

        // ③ rerun 的**第三种** 409：meta 里有命令、但**没有可用的 cwd**（`JobAccessError::NoCwd`）。
        // 三段合起来才覆盖"三种 409 一种形态"——少一段就回到"消费方得按状态码猜是哪一种"。
        let mut meta: Value =
            serde_json::from_str(&std::fs::read_to_string(&meta_path).unwrap()).unwrap();
        meta["command"] = serde_json::json!(["echo", "rerun-smoke"]);
        meta.as_object_mut().unwrap().remove("cwd");
        std::fs::write(&meta_path, meta.to_string()).unwrap();
        let r = client
            .post(&url)
            .header("Host", "127.0.0.1")
            .header("Cookie", &cookie)
            .header("Sec-Fetch-Site", "same-origin")
            .header("X-Forge-UI", "1")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CONFLICT);
        let error = assert_json_error_body(r).await;
        assert!(error.contains("cwd"), "要能读出是哪种成因: {error}");
    }

    // ── 阶段 0：重跑真的重放「那条命令行」（docs/client/13 §四）────────────────

    /// 🔴 **回归钉**：重跑起的那条命令行**第一个参数必须是 `run`**。
    /// 老实现起的是 `forge <远端命令…>`（少了 `run` 子命令），自 `34a3dfad`（2026-09-04）起
    /// 必然以 `unrecognized subcommand` 退出，而接口照样回 `ok:true` —— 重跑静默失效。
    ///
    /// ⚠️ **这条断言只能这么写**：旧用例（上面那条 CSRF 用例）用 `echo rerun-smoke` 当命令、
    /// 只断言 HTTP 200——一个"必然失败但确实起过进程"的实现同样能过它，结构上抓不到这个缺陷
    /// （§㊸：先问有没有更笨的实现也能过这条验收）。这里断言的是**子进程真实收到的 argv**
    /// （假 forge 脚本记的），而不是我们以为的那个。
    #[tokio::test]
    async fn rerun_spawns_forge_run_and_returns_preallocated_run_id() {
        let srv = spawn_test_server().await;
        let resp = rerun_request(&srv, &srv.job_id).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["ok"], true);
        let run_id = body["runId"]
            .as_str()
            .expect("必须回 runId——前端乐观插入那一行靠它关联（重跑不返回 jobId）")
            .to_string();
        assert!(body["spawnedPid"].as_u64().unwrap_or(0) > 0, "要回子进程 pid: {body}");

        // 子进程真实收到的 argv：**旧 meta（无 forgeArgv）兜底 = `["run", …command]`**。
        // 先等它写出来（见 `wait_for_file` 的注释：接口返回 ≠ 子进程已经写完）。
        assert!(
            wait_for_file(&srv.home.join("spawn-argv.txt")).await,
            "子进程始终没写出 argv 记录（连第一步都没跑到）"
        );
        assert_eq!(
            read_lines(&srv.home.join("spawn-argv.txt")),
            vec!["run", "echo", "rerun-smoke"],
            "第一个参数必须是 run（丢了它 = 重跑必然失败）"
        );
        // 预分配 run id 必须真的经环境变量到达子进程——目录名对不上就等于没有预分配。
        assert!(
            wait_for_file(&srv.home.join("spawn-run-id.txt")).await,
            "子进程始终没写出 run id 记录"
        );
        assert_eq!(
            std::fs::read_to_string(srv.home.join("spawn-run-id.txt")).unwrap(),
            run_id,
            "FORGE_INVOCATION_ID 必须是接口返回的那个 runId"
        );
        // cwd 用 meta 里的（两侧都取物理路径比较：macOS 的 /tmp → /private/tmp 会让字面量不等）。
        assert!(wait_for_file(&srv.home.join("spawn-cwd.txt")).await, "子进程始终没写出 cwd 记录");
        let child_cwd = std::fs::read_to_string(srv.home.join("spawn-cwd.txt")).unwrap();
        assert_eq!(
            std::fs::canonicalize(child_cwd.trim()).unwrap(),
            std::fs::canonicalize(&srv.home).unwrap(),
            "重跑必须在 meta 记录的 cwd 下起进程"
        );
        // 落盘目录名 == 返回给前端的 runId（`spawn_forge` 等的是它）。
        let pending_meta = srv.home.join("history").join("pending").join(&run_id).join(META_FILE);
        assert!(
            wait_for_file(&pending_meta).await,
            "pending 目录名必须等于返回的 runId（等的是 {}）",
            pending_meta.display()
        );
    }

    /// `--task` 发起的构建：`command` 为空、只有 `forgeArgv` —— 老实现一律 409
    /// （"meta 里没有可重跑的 command"），现在必须**原样重放**，含 `--task`/`--tag`
    /// 这些根本不在 `command` 里的东西。
    #[tokio::test]
    async fn rerun_prefers_forge_argv_so_task_builds_can_rerun() {
        let srv = spawn_test_server().await;
        let job = add_history_job(
            &srv.home,
            "job_task",
            serde_json::json!({
                "cwd": srv.home, "command": [],
                "forgeArgv": ["run", "--task", "export-ipa", "--tag", "macos"],
            }),
        );
        let resp = rerun_request(&srv, &job).await;
        assert_eq!(resp.status(), StatusCode::OK, "有 forgeArgv 时不该再看 command");
        assert!(
            wait_for_file(&srv.home.join("spawn-argv.txt")).await,
            "子进程始终没写出 argv 记录"
        );
        assert_eq!(
            read_lines(&srv.home.join("spawn-argv.txt")),
            vec!["run", "--task", "export-ipa", "--tag", "macos"],
            "forgeArgv 必须原样重放"
        );
    }

    /// 子进程**秒退** ⇒ 失败，而不是 `ok:true`。
    /// 老实现起完进程立刻回 `ok:true`，进程当场死没死它不知道——这是重跑最容易骗过验收的
    /// 形态：接口"成功"、页面也显示成功，只有用户等半天发现什么都没发生。
    ///
    /// ⚠️ **200 上重试一次**，理由要说清楚：这条用例的前提是"子进程在那个 2 秒窗口内退出"。
    /// 极端情况下（磁盘饱和时 exec 一个冷二进制会慢到秒级——本机实测过一次"进程的第一个
    /// spawn 迟迟不落盘"）这个前提不成立，此时接口按"仍在运行"处理并回 200，那是**正确行为**
    /// 而不是被测缺陷。重试一次几乎必然落到快路径上；重试后**仍然** 200 才算功能坏了。
    #[tokio::test]
    async fn rerun_reports_failure_when_child_exits_immediately() {
        let srv = spawn_test_server_with(BEHAVIOR_QUICK_EXIT).await;
        // 同一个负载敏感前提（见 `post_until_settled`）：原来只重试一次，忙时仍可能撞上。
        let mut resp = rerun_request(&srv, &srv.job_id).await;
        for _ in 1..4 {
            if resp.status() != StatusCode::OK {
                break;
            }
            resp = rerun_request(&srv, &srv.job_id).await;
        }
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["ok"], false, "秒退必须报失败: {body}");
        assert_eq!(body["exitCode"], 3);
        assert!(body["error"].as_str().unwrap_or_default().contains("立刻退出"), "{body}");
        // stderr 摘要必须真的带上（它只能来自那条管道——老实现把它丢进 /dev/null）。
        assert!(
            body["stderr"].as_str().unwrap_or_default().contains("fake forge 拒绝启动"),
            "stderr 摘要必须带上原因: {body}"
        );
        // 🔴 但**不能**再拼进 `error` 那句人话里：那样同一个信息出现两遍，且带换行的裸日志会
        // 被塞进 toast。分工是 `error` 一句话、`stderr` 原始事实（消费方折叠展示）。
        let error_text = body["error"].as_str().unwrap_or_default();
        assert!(
            !error_text.contains("拒绝启动") && !error_text.contains("stderr"),
            "error 不该内嵌 stderr（会重复且带换行）: {error_text}"
        );
    }

    /// cwd 已被删除的历史 job ⇒ **409 + 可读原因**（`ui-app/README.md §7` 已知问题 2：
    /// 原文是裸 500 + 一行英文 errno）。
    #[tokio::test]
    async fn rerun_rejects_deleted_cwd_with_409_and_readable_reason() {
        let srv = spawn_test_server().await;
        let gone = srv.home.join("已被删除的工作目录");
        let job = add_history_job(
            &srv.home,
            "job_cwd_gone",
            serde_json::json!({"cwd": gone, "command": ["echo", "x"]}),
        );
        let resp = rerun_request(&srv, &job).await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["ok"], false);
        assert!(
            body["error"].as_str().unwrap_or_default().contains("工作目录不存在"),
            "409 要说清是 cwd 的问题: {body}"
        );
        // 而且**一次进程都没起**——"409 但构建其实已经跑了"是自相矛盾的。
        assert!(!srv.home.join("spawn-argv.txt").exists(), "cwd 不存在时不该起进程");
    }

    /// 既没有 `forgeArgv` 也没有 `command` ⇒ 409（仍然不接受自由输入，也没有任何东西可重放）。
    #[tokio::test]
    async fn rerun_without_any_recorded_command_is_409() {
        let srv = spawn_test_server().await;
        let job = add_history_job(
            &srv.home,
            "job_nocmd",
            serde_json::json!({"cwd": srv.home, "command": []}),
        );
        let resp = rerun_request(&srv, &job).await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert!(!srv.home.join("spawn-argv.txt").exists(), "没有命令可重放时不该起进程");
    }

    /// 超时分支：子进程**不落盘但也不退出** ⇒ 按已启动处理（`ok:true`），不是失败。
    ///
    /// 判据在这里：两个已定义的失败信号（起不来、起来了又立刻退出）都意味着"现在没有任何
    /// 东西在跑"；而这一支里子进程**正在跑**——报失败会让用户以为这次构建没发生，而它其实
    /// 已经开始了（§㉞：说了但说错了比不说糟）。真实世界走到这一支只可能是落盘失败
    /// （HOME 不可写之类），`forge run` 对那种情况本来就只警告不阻断。
    #[tokio::test]
    async fn rerun_treats_still_running_child_as_started_after_wait_window() {
        let srv = spawn_test_server_with(BEHAVIOR_ALIVE_WITHOUT_PENDING).await;
        let started = std::time::Instant::now();
        let resp = rerun_request(&srv, &srv.job_id).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["ok"], true);
        assert!(
            started.elapsed() >= SPAWN_PENDING_WAIT,
            "必须真的等满那个窗口（否则走的是别的分支，这条用例就没验到超时那条）: {:?}",
            started.elapsed()
        );
        // 此刻 pending 目录**仍不存在**——正是这条判断要覆盖的情形（子进程要 3 秒后才写）。
        let run_id = body["runId"].as_str().unwrap();
        assert!(
            !srv.home.join("history").join("pending").join(run_id).join(META_FILE).exists(),
            "这条用例的前提是子进程还没落盘"
        );
    }

    /// `build_spawn_command` 的形状（唯一的 Command 构造点）。
    /// stdio 三项没有公开 getter ⇒ 只能由上面那条"stderr 摘要"用例反向证明管道确实通着；
    /// 这里钉住能钉的那部分（argv / cwd / 注入的环境变量）。
    #[test]
    fn build_spawn_command_shape_is_pinned() {
        let args = vec!["run".to_string(), "--task".to_string(), "x".to_string()];
        let cmd = build_spawn_command(Path::new("/bin/echo"), &args, Path::new("/tmp"), "sess_1", SpawnExpect::PendingRecord);
        let argv: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(argv, vec!["run", "--task", "x"]);
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/tmp")));
        let envs: Vec<_> = cmd.get_envs().collect();
        assert!(
            envs.contains(&(
                std::ffi::OsStr::new(INVOCATION_ID_ENV),
                Some(std::ffi::OsStr::new("sess_1"))
            )),
            "预分配 run id 必须进子进程环境: {envs:?}"
        );
    }

    /// job id 的路径守卫（纯函数面）：合法 id 通过，任何能改变"这是哪个目录"的东西被拒。
    /// 🔴 与 `asset_path_traversal_guard_rejects_escapes` 同一形态——那条守的是资源路径，
    /// 这条守的是 history 目录解析（`resolve_job_dir` 是 cancel/attach/reveal 共用的入口）。
    #[test]
    fn job_id_guard_rejects_anything_that_is_not_one_path_component() {
        // 合法：manager 的 jobId 与 clientlog 的 runId 的真实形状（含"没见过的标点"也放过，
        // 判据只排与路径语义相关的字符）。
        for ok in ["job_uitest", "job_7dAgwJnB_iSH", "sess_1788000000000_501_3", "job.a-b_c"] {
            assert!(safe_job_id(ok), "{ok} 应通过");
        }
        // 越界：空、当前/上级目录、分隔符（含 URL 解码后的 %2e%2e%2f 那一族）、绝对路径、NUL、控制字符。
        for bad in [
            "",
            ".",
            "..",
            "../x",
            "../../rv-evil-dir",
            "a/../../x",
            "a/b",
            "/etc/passwd",
            "..\\x",
            "a\\b",
            "a\0b",
            "a\nb",
        ] {
            assert!(!safe_job_id(bad), "{bad:?} 必须被拒");
        }
    }

    /// 端到端复现 reviewer 那一次：`%2e%2e%2f…` 编码的穿越 id 必须 **404**、且**一次进程都不该起**。
    /// 老实现返回 200 并按 history 之外的 meta 起了进程（reviewer 实测）。
    ///
    /// ⚠️ 这里必须用**百分号编码**形式发请求：reqwest/url 会把字面量 `..` 在客户端就规范化掉，
    /// 探针根本到不了服务端那一行（同 `asset_path_traversal_guard_rejects_escapes` 里记的
    /// "浏览器/URL 库会规范化掉"）。编码形式能穿过去，正是这个缺陷可利用的原因。
    #[tokio::test]
    async fn rerun_rejects_percent_encoded_traversal_id() {
        let srv = spawn_test_server().await;
        // 在 history **之外**（但在同一临时目录内，不污染别处）放一份"会被穿越到"的 meta：
        // 老实现真的会用它起进程，所以这份文件是这条用例的判别力所在。
        let outside = srv.home.join("rv-evil-dir");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(
            outside.join(META_FILE),
            serde_json::json!({"cwd": srv.home, "command": ["echo", "evil"]}).to_string(),
        )
        .unwrap();

        let resp = reqwest::Client::new()
            .post(format!("{}/api/jobs/%2e%2e%2frv-evil-dir/rerun", srv.base))
            .header("Host", "127.0.0.1")
            .header("Cookie", format!("{}={}", COOKIE_NAME, srv.token))
            .header("Sec-Fetch-Site", "same-origin")
            .header("X-Forge-UI", "1")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "穿越 id 必须 404（不是 200）");
        assert!(
            !srv.home.join("spawn-argv.txt").exists(),
            "穿越 id 一次进程都不该起（老实现按 history 之外的 meta 起了进程）"
        );
    }

    /// 同一个守卫在**其它**用 `resolve_job_dir` 的端点上同样生效（资源下载/事件流/日志）：
    /// 闸装在解析函数里而不是 rerun 里，这几条是它的证据。
    ///
    /// 🔴 **穿越目标必须真的存在且内容可用**——这一条是 mutation 换来的：第一版没有造目标，
    /// 每条请求都因为"目标目录不存在"而 404，于是把守卫去掉（`if false && …`）它照样全绿
    /// （§㊸：有没有一个更笨的实现也能通过我这条验收？有 ⇒ 这条验收还不成立）。
    /// 现在目标目录里有 events.ndjson / build.log / 真产物：**没有守卫时这几条会返回 200
    /// 并把内容交出去**，404 才证明是守卫拦下的。
    #[tokio::test]
    async fn traversal_id_is_rejected_on_every_resolve_job_dir_endpoint() {
        let srv = spawn_test_server().await;
        // history 之外（同一临时目录内，不污染别处）造一份完整的、可被穿越到的记录。
        let outside = srv.home.join("x");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join(META_FILE), "{}").unwrap();
        std::fs::write(outside.join(BUILD_LOG_FILE), "SECRET-LOG-LINE\n").unwrap();
        let payload = outside.join("payload.bin");
        std::fs::write(&payload, b"SECRET-PAYLOAD").unwrap();
        std::fs::write(
            outside.join(EVENTS_FILE),
            format!(
                "{{\"localSeq\":0,\"recvAtMs\":1,\"invocationId\":\"sess_a\",\"event\":{{\"event\":\"artifact_completed\",\"index\":0,\"name\":\"payload.bin\",\"localPath\":{}}}}}\n",
                serde_json::json!(payload.display().to_string())
            ),
        )
        .unwrap();

        let client = reqwest::Client::new();
        let cookie = format!("{}={}", COOKIE_NAME, srv.token);
        for path in [
            "/api/jobs/%2e%2e%2fx",
            "/api/jobs/%2e%2e%2fx/events",
            "/api/jobs/%2e%2e%2fx/events/raw",
            "/api/jobs/%2e%2e%2fx/log",
            "/api/jobs/%2e%2e%2fx/artifacts/0",
        ] {
            let r = client
                .get(format!("{}{path}", srv.base))
                .header("Host", "127.0.0.1")
                .header("Cookie", &cookie)
                .send()
                .await
                .unwrap();
            let status = r.status();
            let body = r.text().await.unwrap_or_default();
            assert_eq!(status, StatusCode::NOT_FOUND, "{path} 必须 404（没有守卫时它会回 200）");
            assert!(
                !body.contains("SECRET-"),
                "{path} 不得把 history 之外的内容交出去: {body}"
            );
        }
    }

    // ── 阶段 2B：发起构建 / 取消 / 重新接上 / 产物定位 / 同步清单 / 预设 / 历史 ─────

    /// 给某个目录写一份**最小可用**的工程配置（`start_build` 与 presets 都要求目录自己有
    /// `.forge/config.toml`）。`tasks` 为空时不写 `[tasks]` 段（与真实工程的"还没定义预设"一致）。
    ///
    /// `manager_url` 默认指向 `127.0.0.1:1`（**一个必然连不上的地址**）——绝大多数用例根本不
    /// 需要 manager 通，写一个必然失败的地址比写一个"碰巧通"的更诚实。需要真的问 manager 的
    /// 用例（连通性自诊断）走 [`write_project_config_with_manager`]。
    fn write_project_config(dir: &Path, tasks: &str) {
        write_project_config_with_manager(dir, tasks, "http://127.0.0.1:1");
    }

    /// 同上，但指定 manager 地址（自诊断端点要真的去拉 network parameters，得指到假 manager）。
    fn write_project_config_with_manager(dir: &Path, tasks: &str, manager_url: &str) {
        std::fs::create_dir_all(dir.join(".forge")).unwrap();
        std::fs::write(
            dir.join(".forge").join("config.toml"),
            format!(
                "name = \"uitest\"\nmanager_url = \"{manager_url}\"\ntoken = \"tok\"\n\n[images.build]\nsource = \"registry\"\nimage = \"img:1\"\n\n[run]\nimage = \"build\"\n{tasks}"
            ),
        )
        .unwrap();
    }

    /// 带两道同源凭据的 POST（写端点的正常形态；body 为 `None` 时不带体）。
    async fn post_json(srv: &TestServer, path: &str, body: Option<Value>) -> reqwest::Response {
        let req = reqwest::Client::new()
            .post(format!("{}{path}", srv.base))
            .header("Host", "127.0.0.1")
            .header("Cookie", format!("{}={}", COOKIE_NAME, srv.token))
            .header("Sec-Fetch-Site", "same-origin")
            .header("X-Forge-UI", "1");
        match body {
            Some(body) => req.json(&body).send().await.unwrap(),
            None => req.send().await.unwrap(),
        }
    }

    /// 发起构建的 happy path：`spawn_forge` 收到的是 `["run", …远端命令]`，cwd 是请求里那个，
    /// 返回值里有 runId（前端乐观插入靠它）。
    #[tokio::test]
    async fn start_build_spawns_explicit_run_with_the_given_command() {
        let srv = spawn_test_server().await;
        write_project_config(&srv.home, "");
        let resp = post_json(
            &srv,
            "/api/builds",
            Some(serde_json::json!({"cwd": srv.home, "command": ["./gradlew", ":app:assembleDebug"]})),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["ok"], true);
        let run_id = body["runId"].as_str().expect("必须回 runId").to_string();
        assert!(wait_for_file(&srv.home.join("spawn-argv.txt")).await, "子进程没写出 argv");
        assert_eq!(
            read_lines(&srv.home.join("spawn-argv.txt")),
            vec!["run", "./gradlew", ":app:assembleDebug"],
            "必须显式 run 子命令（少它 = 必然 unrecognized subcommand）"
        );
        // runId 与落盘目录名一致（否则前端按 runId 关联不到记录）。
        assert!(
            wait_for_file(&srv.home.join("history").join("pending").join(&run_id).join(META_FILE)).await,
            "pending 目录名必须等于返回的 runId"
        );
    }

    /// 🔴 安全边界：cwd 不在 history 里 ⇒ 409。没有这条，这个端点就是"在机器上任意目录里
    /// 执行 `forge run`"的入口。
    #[tokio::test]
    async fn start_build_rejects_cwd_that_never_built_here() {
        let srv = spawn_test_server().await;
        let stranger = std::env::temp_dir().join(format!("forge-ui-stranger-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&stranger);
        std::fs::create_dir_all(&stranger).unwrap();
        write_project_config(&stranger, "");
        let resp = post_json(
            &srv,
            "/api/builds",
            Some(serde_json::json!({"cwd": stranger, "command": ["true"]})),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert!(!srv.home.join("spawn-argv.txt").exists(), "不该起进程");
        let _ = std::fs::remove_dir_all(&stranger);
    }

    /// 目录在 history 里、但**它自己没有** `.forge/config.toml`（父目录有也不行）⇒ 409：
    /// 界面列出的工作目录与实际能跑的必须一致，不能悄悄往上找一个父工程的配置。
    #[tokio::test]
    async fn start_build_rejects_cwd_without_its_own_config() {
        let srv = spawn_test_server().await;
        let child = srv.home.join("subdir");
        std::fs::create_dir_all(&child).unwrap();
        let job = add_history_job(
            &srv.home,
            "job_subdir",
            serde_json::json!({"cwd": child, "command": ["true"]}),
        );
        assert_eq!(job, "job_subdir");
        let resp = post_json(
            &srv,
            "/api/builds",
            Some(serde_json::json!({"cwd": child, "command": ["true"]})),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert!(!srv.home.join("spawn-argv.txt").exists(), "不该起进程");
    }

    /// 🔴 安全边界：远端命令的**首词**不许以 `-` 开头——否则 `["--task","x"]` 会被 clap 当成
    /// forge 自己的参数，"命令"那一栏就成了 flag 注入面。
    #[tokio::test]
    async fn start_build_rejects_command_starting_with_a_flag() {
        let srv = spawn_test_server().await;
        write_project_config(&srv.home, "");
        for command in [
            serde_json::json!(["--task", "export-ipa"]),
            serde_json::json!(["--output", "json", "./gradlew"]),
            serde_json::json!(["-x"]),
        ] {
            let resp = post_json(
                &srv,
                "/api/builds",
                Some(serde_json::json!({"cwd": srv.home, "command": command})),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "首词是 flag 必须 400: {command}");
        }
        assert!(!srv.home.join("spawn-argv.txt").exists(), "不该起进程");
    }

    /// 参数个数/长度/空串/NUL 的上界与形状校验（拒绝理由要能直接给用户看）。
    #[tokio::test]
    async fn start_build_rejects_malformed_command_arrays() {
        let srv = spawn_test_server().await;
        write_project_config(&srv.home, "");
        let too_many: Vec<String> = (0..(MAX_BUILD_ARGS + 1)).map(|i| format!("a{i}")).collect();
        let too_long = "x".repeat(MAX_ARG_BYTES + 1);
        for (command, why) in [
            (vec![] as Vec<String>, "空命令"),
            (vec!["".to_string()], "空参数"),
            (vec!["echo".to_string(), too_long], "参数过长"),
            (vec!["echo".to_string(), "a\0b".to_string()], "参数含 NUL"),
            (too_many, "参数过多"),
        ] {
            let resp = post_json(
                &srv,
                "/api/builds",
                Some(serde_json::json!({"cwd": srv.home, "command": command})),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{why} 必须 400");
        }
        assert!(!srv.home.join("spawn-argv.txt").exists(), "不该起进程");
    }

    /// task 预设：存在 ⇒ `["run","--task",<名>]`；不存在 ⇒ 409 且把**可用名字**列出来
    /// （只说"没有这个 task"会让人不知道去哪找）。
    #[tokio::test]
    async fn start_build_task_must_exist_and_spawns_task_flag() {
        let srv = spawn_test_server().await;
        write_project_config(
            &srv.home,
            "\n[tasks.export-ipa]\nscript = [[\"echo\", \"a\"]]\n\n[tasks.unit-test]\nscript = [[\"echo\", \"b\"]]\n",
        );
        let resp = post_json(
            &srv,
            "/api/builds",
            Some(serde_json::json!({"cwd": srv.home, "task": "export-ipa"})),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(wait_for_file(&srv.home.join("spawn-argv.txt")).await, "子进程没写出 argv");
        assert_eq!(read_lines(&srv.home.join("spawn-argv.txt")), vec!["run", "--task", "export-ipa"]);

        let resp = post_json(
            &srv,
            "/api/builds",
            Some(serde_json::json!({"cwd": srv.home, "task": "nope"})),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body = resp.text().await.unwrap();
        assert!(body.contains("export-ipa") && body.contains("unit-test"), "要列出可用 task: {body}");
    }

    /// `command` 与 `task` 只能给一个；一个都不给也是 400（不是默认跑点什么）。
    #[tokio::test]
    async fn start_build_requires_exactly_one_of_command_or_task() {
        let srv = spawn_test_server().await;
        write_project_config(&srv.home, "\n[tasks.t]\nscript = [[\"echo\"]]\n");
        for body in [
            serde_json::json!({"cwd": srv.home, "command": ["true"], "task": "t"}),
            serde_json::json!({"cwd": srv.home}),
        ] {
            let resp = post_json(&srv, "/api/builds", Some(body.clone())).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{body}");
        }
        assert!(!srv.home.join("spawn-argv.txt").exists(), "不该起进程");
    }

    /// 写端点的同源双闸对**所有**新增端点生效（不是只给 rerun 装的）。
    ///
    /// 🔴 **`/api/adb/devices` 是 GET，但一样要过这道闸**（`adb_install::adb_devices` 的
    /// 注释：会真的起一个本机子进程，判据是"有没有副作用"不是"是不是 GET"）——所以这张表
    /// 从"隐含全是 POST"改成显式带方法，别的用例默认 `POST` 不用改。
    #[tokio::test]
    async fn every_new_write_endpoint_requires_both_csrf_credentials() {
        let adb_root = std::env::temp_dir().join(format!("forge-csrf-table-adb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&adb_root);
        let adb = write_fake_adb(&adb_root, "List of devices attached\n", (0, "Success\n", ""), (0, "", ""));
        let srv = spawn_test_server_full(None, Some(BEHAVIOR_READY), Some(adb), None).await;
        write_project_config(&srv.home, "");
        let client = reqwest::Client::new();
        let cookie = format!("{}={}", COOKIE_NAME, srv.token);
        let cases: Vec<(reqwest::Method, &str, Option<Value>)> = vec![
            (reqwest::Method::POST, "/api/builds", Some(serde_json::json!({"cwd": srv.home, "command": ["true"]}))),
            (reqwest::Method::POST, "/api/jobs/job_uitest/cancel", None),
            (reqwest::Method::POST, "/api/jobs/job_uitest/attach", None),
            (reqwest::Method::POST, "/api/jobs/job_uitest/artifacts/0/reveal", None),
            (reqwest::Method::POST, "/api/history/cleanup", None),
            (reqwest::Method::POST, "/api/jobs/job_uitest/restore", None),
            // 自检是只读、无副作用的，**但会真的发出站探测**（manager /healthz + relay 目标）
            // ⇒ 同样按写端点的规格闸住（判据是"这个请求有没有副作用"，不是"它改不改库"）。
            (reqwest::Method::POST, "/api/selftest", None),
            // 上报：起任务 + 取消。两者都是实打实的副作用（读几百 MB 日志、发几百 MB 出去）。
            (reqwest::Method::POST, "/api/report", None),
            (reqwest::Method::POST, "/api/report/rt_does_not_exist/cancel", None),
            // APK 一键安装：设备列表（GET，但见上）+ 安装 + 参数写回。
            (reqwest::Method::GET, "/api/adb/devices", None),
            (
                reqwest::Method::POST,
                "/api/jobs/job_uitest/artifacts/0/install",
                Some(serde_json::json!({"serial": "R58N"})),
            ),
            (reqwest::Method::PUT, "/api/install-prefs", Some(serde_json::json!({"reinstall": true}))),
        ];
        for (method, path, body) in cases {
            // 两道都缺 / 只缺一道 —— 三种都必须 403。
            for (site, custom) in [(None, None), (Some("same-origin"), None), (None, Some("1"))] {
                let mut req = client
                    .request(method.clone(), format!("{}{path}", srv.base))
                    .header("Host", "127.0.0.1")
                    .header("Cookie", &cookie);
                if let Some(site) = site {
                    req = req.header("Sec-Fetch-Site", site);
                }
                if let Some(custom) = custom {
                    req = req.header("X-Forge-UI", custom);
                }
                let req = match &body {
                    Some(body) => req.json(body),
                    None => req,
                };
                let resp = req.send().await.unwrap();
                assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} {path} 缺凭据必须 403");
            }
        }
        assert!(!srv.home.join("spawn-argv.txt").exists(), "被拒的请求一次进程都不该起 forge 进程");
        assert!(!adb_root.join("adb-argv.txt").exists(), "被拒的请求一次进程都不该起 adb 进程");
        let _ = std::fs::remove_dir_all(&adb_root);
    }

    // ── 排障：本机自检 + 上报诊断报告（设计稿 §11，2026-09-15）──────────────────
    //
    // 【这一组在钉什么】两件事各自最容易做错的地方：
    //  · **自检**：三件在日志/界面上长得几乎一样、但下一步动作完全不同的事必须分得开
    //    （没有这条记录 ⇒ 404；诊断跑了但没跑成 ⇒ 200 + `failed` + 原因；本平台没这项诊断
    //    ⇒ `unsupported`），以及"没选中构建时退到最近一条记录"这件事**必须自曝身份**。
    //  · **上报**：`ok: true`（本机观察台的写端点判据是 `r.ok && data.ok === true`，历史上有过
    //    一条**只差这个键**、导致界面上一条结论都到不了的真实缺陷）、五种失败分型的稳定码、
    //    以及**取消真的能中止而且不动本地日志**。

    /// 一个够用的假 manager：`/v1/reports`（收报告）+ `/v1/devices/me/network-parameters`
    /// （诊断的目标来源）+ `/healthz`（自检的 manager 行）。
    ///
    /// `hang_upload = true` 时 `/v1/reports` 永不回答——那是"上传真的在飞"的形态，取消用例要它。
    async fn spawn_fake_manager_full(relay_urls: Vec<String>, hang_upload: bool) -> String {
        use axum::routing::{get, post};
        use axum::Router;

        let urls = serde_json::json!(relay_urls);
        let router = Router::new()
            .route(
                "/v1/devices/me/network-parameters",
                get(move || {
                    let urls = urls.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "alpn": "forge/data/1",
                            "capabilityKeys": [],
                            "dataPlaneWireVersion": 1,
                            "endpointAddressTtlSeconds": 120,
                            "relayUrls": urls,
                        }))
                    }
                }),
            )
            .route(
                "/healthz",
                get(|| async { axum::Json(serde_json::json!({"status": "ok", "db": "ok"})) }),
            )
            .route(
                "/v1/reports",
                post(move |_body: Bytes| async move {
                    if hang_upload {
                        std::future::pending::<()>().await;
                    }
                    (
                        StatusCode::CREATED,
                        Json(serde_json::json!({
                            "reportId": "rep_uitest",
                            "jobId": "job_uitest",
                            "sizeBytes": 1,
                            "createdAt": 1
                        })),
                    )
                }),
            );
        crate::api::test_support::spawn(router).await
    }

    /// 给某条记录造一份客户端日志。
    ///
    /// **放在它工程自己的 `.forge/logs/` 下**——那正是在工程内跑的那次 `forge` 的落点，也正是
    /// "只查 `~/.forge/logs/`"那个写法会漏掉的形态（漏掉的表现是"没找到日志"，与"真的没有"
    /// 完全同形）。
    fn write_job_log(dir: &Path, job_id: &str, body: &str) -> PathBuf {
        let logs = dir.join(".forge").join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let path = logs.join(format!("{job_id}.log"));
        std::fs::write(&path, body).unwrap();
        path
    }

    /// 轮询上报任务直到终态（`done` / `failed` / `canceled`），返回最后一个响应体。
    ///
    /// ⚠️ **不是"睡一觉再查"**：任务跑在 `tokio::spawn` 出来的独立任务里，测试线程睡多久与它
    /// 跑完没跑完没有必然关系。这里给一个**上界**，超时就 panic（而不是返回一个中间态让上层
    /// 断言出一个误导性的失败）。
    async fn wait_for_report_terminal(srv: &TestServer, task_id: &str) -> Value {
        for _ in 0..300 {
            let (_, body) = get_json(srv, &format!("/api/report/{task_id}")).await;
            let phase = body["phase"].as_str().unwrap_or("");
            if matches!(phase, "done" | "failed" | "canceled") {
                return body;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("上报任务在超时前没有到达终态");
    }

    /// 【任务本体】自检端点的**形状契约**：`ok: true` + `rows` 是统一结构 + `network` 是
    /// `render_diagnosis` 那个信封（三键、原样嵌入）。
    #[tokio::test]
    async fn selftest_returns_unified_rows_and_the_network_envelope() {
        let srv = spawn_test_server().await;
        write_project_config(&srv.home, "");

        let resp = post_json(&srv, "/api/selftest", Some(serde_json::json!({}))).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(
            body["ok"], true,
            "写端点的判据要求 ok === true（缺了它界面上一条结论都到不了）: {body}"
        );
        assert!(body["ranAt"].as_u64().is_some(), "跑完时间戳是界面上要显示的东西: {body}");

        let rows = body["rows"].as_array().expect("rows 必须是数组");
        let keys: Vec<&str> = rows.iter().map(|r| r["key"].as_str().unwrap_or("")).collect();
        for want in ["forge-version", "daemon", "proxy", "device-id", "project", "manager", "git", "forge-home"] {
            assert!(keys.contains(&want), "自检少了一行 {want}（界面按 key 选文案，改名等于改契约）: {keys:?}");
        }
        for row in rows {
            for field in ["key", "label", "value", "tone"] {
                assert!(row.get(field).is_some(), "行 {row} 缺 {field}");
            }
        }

        // `network` 是 `render_diagnosis` 的信封原样——三个键，`diagnosis` 永远在场。
        let net_keys: Vec<&str> = body["network"].as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(net_keys, vec!["diagnosis", "message", "status"], "{body}");
    }

    /// 【任务本体·正常路径】macOS：自检的网络那一行真的跑了一轮探测并给出结构化结论。
    ///
    /// 结论能钉住 `PartialFailure`：探测目标是 `127.0.0.1:1`（**没有监听** ⇒ `ECONNREFUSED`，
    /// 不是 `EHOSTUNREACH`），对照目标（假 manager）可达 ⇒ 四条判据里只有它成立，与本机此刻的
    /// 真实网络状态无关。四条结论的分类本身由 `forge-proto::network_diag` 的纯函数单测覆盖。
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn selftest_network_row_probes_through_the_project_config() {
        let srv = spawn_test_server().await;
        let manager = spawn_fake_manager_full(vec!["http://127.0.0.1:1/".to_string()], false).await;
        write_project_config_with_manager(&srv.home, "", &manager);

        let resp = post_json(&srv, "/api/selftest", Some(serde_json::json!({"jobId": "job_uitest"}))).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["network"]["status"], "ok", "{body}");
        assert_eq!(body["network"]["diagnosis"]["kind"], "PartialFailure", "{body}");
        assert!(
            body["network"]["message"].as_str().is_some_and(|m| m.contains("LNP 自诊断")),
            "结论文案必须来自 proto 侧那一份（单一来源，别在这里再拼一句）: {body}"
        );
    }

    /// 非 macOS：自检照样跑，网络那一行是 `unsupported`——**本平台没有这项诊断**，
    /// 而不是"探过了、没问题"，也不是"没跑成"。这条主要在 Linux CI 上跑。
    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn selftest_network_row_is_unsupported_on_non_macos() {
        let srv = spawn_test_server().await;
        write_project_config(&srv.home, "");

        let resp = post_json(&srv, "/api/selftest", Some(serde_json::json!({"jobId": "job_uitest"}))).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["network"]["status"], "unsupported", "{body}");
        assert_eq!(body["network"]["diagnosis"], Value::Null, "不适用时不能凭空造一个结论: {body}");
    }

    /// 【任务本体】取参失败（这个目录没有 `.forge/config.toml`）⇒ 网络那一行 `failed` + 原因，
    /// **HTTP 依然是 200**。
    ///
    /// 🔴 反证：让 handler 用 `.into_response()` 把 `Err` 翻成 500，这条立刻红——那正是它要防
    /// 的写法（"这台机器没配 manager 地址"会在界面上显示成"服务端崩了"，而用户该做的是去补
    /// 那个字段）。第二条反证：把 `Err` 并进 `Ok(None)`（也就是 `unsupported`）会让 `status`
    /// 断言红——那正是"本平台没有这个功能"与"这次没测成"被混成一件事。
    ///
    /// ⚠️ `spawn_test_server` 造的 home 里**没有** `.forge/config.toml`（其余用例要用的那份都是
    /// 各自显式写的）——这里刻意不写它。
    #[tokio::test]
    async fn selftest_reports_a_failed_network_row_instead_of_an_http_500() {
        let srv = spawn_test_server().await;

        let resp = post_json(&srv, "/api/selftest", Some(serde_json::json!({"jobId": "job_uitest"}))).await;
        assert_eq!(resp.status(), StatusCode::OK, "取参失败是「这次没测成」，不是服务端故障");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["network"]["status"], "failed", "{body}");
        assert_eq!(body["network"]["diagnosis"], Value::Null);
        let message = body["network"]["message"].as_str().unwrap_or_default();
        assert!(message.contains("未能完成"), "失败必须说清是失败，而不是没有结论: {message}");
        assert!(
            message.contains("config.toml"),
            "必须带上底层原因——用户照它去补字段（吞掉原因等于把可修的问题变成玄学）: {message}"
        );
        // 其余的行**不受这一行失败的影响**（自检的价值在于"尽量多摊开"）。
        let rows = body["rows"].as_array().unwrap();
        assert!(rows.iter().any(|r| r["key"] == "forge-version"), "{body}");
    }

    /// 【任务本体】没选中构建（不带 `jobId`）⇒ 退到历史里最近一条记录，**而且这件事必须写进
    /// 结果**。
    ///
    /// 这条兜底**看起来与"当前选中那条"完全一样**（一样的行、一样的值），用户会以为自己看的
    /// 就是选中的那条的工程 ⇒ 那个限定语是这一档唯一能自曝身份的地方，掉了不会报任何错。
    #[tokio::test]
    async fn selftest_falls_back_to_the_latest_record_and_says_so() {
        let srv = spawn_test_server().await;
        write_project_config(&srv.home, "");

        let resp = post_json(&srv, "/api/selftest", None).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = resp.json().await.unwrap();
        let project = body["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["key"] == "project")
            .expect("应该有 project 行");
        let detail = project["detail"].as_str().unwrap_or_default();
        assert!(
            detail.contains("最近一条") && detail.contains("job_uitest"),
            "兜底的来源必须自曝身份（否则用户以为看的是当前选中那条的工程）: {detail}"
        );
        assert!(
            !detail.contains("当前选中"),
            "它**不是**当前选中那条，不能这么说: {detail}"
        );
    }

    /// 没有这条记录（但显式给了 `jobId`）⇒ 404 + 一句人话。**不是**一个 200 的空结论：
    /// 那会让"这台机器上没有这条构建"显示成"自检跑完了、没问题"。
    #[tokio::test]
    async fn selftest_404s_for_an_explicitly_named_unknown_job() {
        let srv = spawn_test_server().await;
        let resp = post_json(&srv, "/api/selftest", Some(serde_json::json!({"jobId": "job_does_not_exist"}))).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["ok"], false, "写端点的失败体只有一种形态: {body}");
        assert!(body["error"].as_str().is_some_and(|e| e.contains("没有这个构建")), "{body}");
    }

    /// 请求体形状不对 ⇒ 400（**不静默当成"没给 jobId"**：那会让一次写错字段的调用悄悄变成
    /// "整机范围"，而用户以为自己选的是某条构建）。
    #[tokio::test]
    async fn selftest_rejects_a_malformed_body_instead_of_silently_defaulting() {
        let srv = spawn_test_server().await;
        let resp = post_json(&srv, "/api/selftest", Some(serde_json::json!({"jobID": "job_uitest"}))).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "字段名大小写写错必须报错，不能当没给");
    }

    /// 【任务本体】上报的**预检**：范围、打包清单、有没有 token、上限都在这一个响应里
    /// ——"打包清单在按钮上方明写"必须是真的（所以它得是一个端点，不是前端常量）。
    #[tokio::test]
    async fn report_preview_lists_the_real_packing_list_and_the_size_limit() {
        let srv = spawn_test_server().await;
        write_project_config(&srv.home, "");
        write_job_log(&srv.home, "job_uitest", "构建输出\n");

        let (status, body) = get_json(&srv, "/api/report/preview?jobId=job_uitest").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["ok"], true);
        assert_eq!(body["scope"]["kind"], "job");
        assert_eq!(body["scope"]["jobId"], "job_uitest");
        assert_eq!(body["hasToken"], true, "{body}");
        assert_eq!(body["blockedReason"], Value::Null, "有 token 时不该有阻断原因: {body}");
        // 413 的阈值由服务端给（前端不写死一个 200MB）——改常量时这里跟着红。
        assert_eq!(body["limitBytes"].as_u64().unwrap(), 200 * 1024 * 1024);
        let files = body["files"].as_array().expect("files 必须是数组");
        assert_eq!(files.len(), 3, "清单是三段：client.log / meta.jsonl / host+config: {body}");
        assert!(files.iter().all(|f| f["name"].as_str().is_some_and(|n| !n.is_empty())), "{body}");
        assert!(files.iter().all(|f| f["note"].as_str().is_some_and(|n| !n.is_empty())), "{body}");
        assert!(body["bytes"].as_u64().unwrap() > 0, "预估大小必须 > 0（日志是真实存在的）: {body}");
    }

    /// 工程没有 token ⇒ 预检给出 `blockedReason: "no-token"`（界面据此禁用按钮 + 出黄框）。
    /// **不是**一个 4xx：预检的目的是"告诉他缺什么"，而这是一条正常的、可修的状态。
    #[tokio::test]
    async fn report_preview_reports_the_missing_token_as_a_blocked_reason() {
        let srv = spawn_test_server().await;
        // 只写 name 与 manager_url，**刻意不写 token**。
        std::fs::create_dir_all(srv.home.join(".forge")).unwrap();
        std::fs::write(
            srv.home.join(".forge/config.toml"),
            "name = \"uitest\"\nmanager_url = \"http://127.0.0.1:1\"\n",
        )
        .unwrap();
        write_job_log(&srv.home, "job_uitest", "log\n");

        let (status, body) = get_json(&srv, "/api/report/preview?jobId=job_uitest").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["hasToken"], false);
        assert_eq!(body["blockedReason"], "no-token", "{body}");
    }

    /// 不挂构建（整机范围）⇒ 清单里**没有工程配置那一档**，而且这件事在清单里写明。
    /// 这一档的日志来源是"本机最近一次运行"，而常驻 daemon 的 cwd 与用户那次运行无关
    /// ——**宁可不带，也不去猜一个工程**。
    #[tokio::test]
    async fn report_preview_for_the_machine_scope_omits_the_project_config() {
        let srv = spawn_test_server().await;
        std::fs::create_dir_all(srv.home.join("logs")).unwrap();
        std::fs::write(srv.home.join("logs/sess_recent.log"), "最近一次运行\n").unwrap();

        let (status, body) = get_json(&srv, "/api/report/preview").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["scope"]["kind"], "machine");
        assert_eq!(body["scope"]["jobId"], Value::Null);
        let files = body["files"].as_array().unwrap();
        assert_eq!(files.len(), 3);
        assert_eq!(files[2]["name"], "host", "整机档的第三段是 host，不带工程配置: {body}");
        assert!(
            files[2]["note"].as_str().unwrap().contains("没有工程配置"),
            "这一档的差别必须在清单里写明: {body}"
        );
    }

    /// 本机一份日志都没有 ⇒ 409 + 一句人话（**不是** 200 的空清单：那会让"没东西可传"显示成
    /// "可以传，只是清单是空的"）。
    ///
    /// 🔴 **码必须是 `no-logs`，不能是通用的 `REQUEST_FAILED`**（2026-09-15 真机验收抓到的
    /// 缺陷）：那时前端只能靠"猜 409"或"匹配这句中文"来分档，于是这条路径上没有任何东西
    /// 认得它，整个失败响应体被当原始 JSON 摊在红框里显示给用户。改成稳定码之后，界面显示的是
    /// "这台机器还没有可打包的日志 + 先去跑一次构建，或改用挂在这条构建上"。
    /// ⚠️ **这一档与 `job-log-missing` 必须是两个不同的码**（下一步动作不同），所以这里
    /// 断言的是**不相等**，不是"有个码就行"。
    #[tokio::test]
    async fn report_preview_conflicts_when_there_is_no_log_at_all() {
        let srv = spawn_test_server().await;
        let (status, body) = get_json(&srv, "/api/report/preview").await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["ok"], false, "{body}");
        assert_eq!(body["errorCode"], "no-logs", "{body}");
        assert_ne!(
            body["errorCode"], "REQUEST_FAILED",
            "通用码会让前端落进兜底分支、把整个失败体当原始 JSON 显示出来: {body}"
        );
    }

    /// 【任务本体·正常路径】整条链：POST 起任务 → 轮询到 `done` → 拿到 reportId 与查看命令。
    ///
    /// 这条覆盖的是**端点的接缝**：打包（`report::upload::pack`）→ 上传（`api::manager`）→
    /// 任务状态机。少了任何一环，界面上那张卡都会永远停在"正在打包"。
    #[tokio::test]
    async fn report_upload_runs_to_done_and_returns_a_report_id() {
        let srv = spawn_test_server().await;
        let manager = spawn_fake_manager_full(vec!["http://127.0.0.1:1/".to_string()], false).await;
        write_project_config_with_manager(&srv.home, "", &manager);
        write_job_log(&srv.home, "job_uitest", "构建开始\n同步完成\n");

        let resp = post_json(&srv, "/api/report", Some(serde_json::json!({"jobId": "job_uitest"}))).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let started: Value = resp.json().await.unwrap();
        assert_eq!(started["ok"], true);
        let task_id = started["taskId"].as_str().expect("必须回 taskId").to_string();

        let body = wait_for_report_terminal(&srv, &task_id).await;
        assert_eq!(body["phase"], "done", "{body}");
        assert_eq!(body["reportId"], "rep_uitest", "{body}");
        assert_eq!(body["jobId"], "job_uitest");
        assert_eq!(body["orphan"], false, "挂上了 jobId 就不是孤儿报告: {body}");
        assert_eq!(body["retriedWithoutJob"], false);
        assert!(body["bytes"].as_u64().unwrap() > 0, "{body}");
        // 「编号是产出物」：查看命令由服务端拼好（前端两处各拼一遍迟早分家）。
        assert_eq!(body["viewCommand"], "forge logs job_uitest --client", "{body}");
        // 失败时那句"日志还在本机 X"要用的路径，成功这一档也带着（界面复用同一段布局）。
        assert!(body["localPath"].as_str().is_some_and(|p| p.ends_with("job_uitest.log")), "{body}");
    }

    /// 【任务本体】工程没有 token ⇒ 任务落 `failed` + 稳定码 `no-token`（设计稿那五种分型之一）。
    ///
    /// 判据放在**打包之前**：没有 token 就不该去读几百 MB 的日志白打一遍包。
    #[tokio::test]
    async fn report_upload_fails_with_the_no_token_code() {
        let srv = spawn_test_server().await;
        std::fs::create_dir_all(srv.home.join(".forge")).unwrap();
        std::fs::write(
            srv.home.join(".forge/config.toml"),
            "name = \"uitest\"\nmanager_url = \"http://127.0.0.1:1\"\n",
        )
        .unwrap();
        write_job_log(&srv.home, "job_uitest", "log\n");

        let resp = post_json(&srv, "/api/report", Some(serde_json::json!({"jobId": "job_uitest"}))).await;
        let started: Value = resp.json().await.unwrap();
        let task_id = started["taskId"].as_str().unwrap().to_string();

        let body = wait_for_report_terminal(&srv, &task_id).await;
        assert_eq!(body["phase"], "failed", "{body}");
        assert_eq!(body["code"], "no-token", "五种分型各有一个稳定码，界面上靠它选文案: {body}");
        assert!(
            body["detail"].as_str().is_some_and(|d| !d.trim().is_empty()),
            "每种失败都必须带上原因（只有码的话用户不知道该做什么）: {body}"
        );
        assert!(body["localPath"].as_str().is_some(), "每种失败都要能说出「日志还在本机 X」: {body}");
    }

    /// 【任务本体·安全承诺】取消一个正在上传的任务：状态落 `canceled`，而且**本地日志一个字节
    /// 都没动**。
    ///
    /// 「中途取消不会动本地日志」是界面上明写的一句承诺（设计稿 §11.2）。它成立的前提是这一整条
    /// 链路只读本地文件——这条测试**逐字节**核对它（不是"看起来没变"）。
    #[tokio::test]
    async fn cancelling_an_upload_aborts_it_without_touching_the_local_log() {
        let srv = spawn_test_server().await;
        let manager = spawn_fake_manager_full(vec![], true).await;
        write_project_config_with_manager(&srv.home, "", &manager);
        let log_path = write_job_log(&srv.home, "job_uitest", "本次构建的输出，取消不该动它\n");
        let before = std::fs::read(&log_path).unwrap();

        let resp = post_json(&srv, "/api/report", Some(serde_json::json!({"jobId": "job_uitest"}))).await;
        let started: Value = resp.json().await.unwrap();
        let task_id = started["taskId"].as_str().unwrap().to_string();

        // 等它真的进到"上传中"（打包是本地那一步，可能很快也可能慢——等的是**阶段**，不是时间）。
        let mut phase = String::new();
        for _ in 0..300 {
            let (_, body) = get_json(&srv, &format!("/api/report/{task_id}")).await;
            phase = body["phase"].as_str().unwrap_or("").to_string();
            if phase == "uploading" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(phase, "uploading", "假 manager 永不回答，任务应该停在上传中");

        let resp = post_json(&srv, &format!("/api/report/{task_id}/cancel"), None).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["phase"], "canceled", "{body}");

        // 再查一次也是 canceled（不是"取消请求成功、任务还在后台跑"）。
        let (_, again) = get_json(&srv, &format!("/api/report/{task_id}")).await;
        assert_eq!(again["phase"], "canceled", "{again}");

        assert_eq!(std::fs::read(&log_path).unwrap(), before, "取消**不许**改动本地日志（逐字节）");
    }

    /// 已经终态的任务再取消 ⇒ **原样回它的终态**，不谎报成"已取消"。
    /// 用户点了取消但上传其实已经成功时，他要看到的是那个 reportId（否则编号就没地方拿了）。
    #[tokio::test]
    async fn cancelling_a_finished_upload_reports_its_real_outcome() {
        let srv = spawn_test_server().await;
        let manager = spawn_fake_manager_full(vec![], false).await;
        write_project_config_with_manager(&srv.home, "", &manager);
        write_job_log(&srv.home, "job_uitest", "log\n");

        let resp = post_json(&srv, "/api/report", Some(serde_json::json!({"jobId": "job_uitest"}))).await;
        let started: Value = resp.json().await.unwrap();
        let task_id = started["taskId"].as_str().unwrap().to_string();
        let done = wait_for_report_terminal(&srv, &task_id).await;
        assert_eq!(done["phase"], "done", "{done}");

        let resp = post_json(&srv, &format!("/api/report/{task_id}/cancel"), None).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["phase"], "done", "已经成功上传了就不能说成已取消: {body}");
        assert_eq!(body["reportId"], "rep_uitest", "编号必须还在: {body}");
    }

    /// 不存在的 taskId ⇒ 404（**不是** 200 + 空体：那会让界面一直转圈等一个永远不存在的任务
    /// ——daemon 重启过、或它已经过期，这两种情况用户都该明确看到）。
    #[tokio::test]
    async fn report_task_404s_for_an_unknown_id() {
        let srv = spawn_test_server().await;
        for (path, method) in [("/api/report/rt_nope", "GET"), ("/api/report/rt_nope/cancel", "POST")] {
            let resp = if method == "GET" {
                reqwest::Client::new()
                    .get(format!("{}{path}", srv.base))
                    .header("Host", "127.0.0.1")
                    .header("Cookie", format!("{}={}", COOKIE_NAME, srv.token))
                    .send()
                    .await
                    .unwrap()
            } else {
                post_json(&srv, path, None).await
            };
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{path}");
            let body: Value = resp.json().await.unwrap();
            assert_eq!(body["ok"], false, "{path}: {body}");
        }
    }

    /// 显式给了 jobId 但它没有客户端日志 ⇒ 409 + 指路（**不是**悄悄退回整机范围：
    /// 那会把"这条构建的日志不在本机"变成"传了另一份东西上去"，而用户以为传的是这条）。
    ///
    /// 🔴 码是 `job-log-missing`，**与整机档的 `no-logs` 是两个码**——两者的下一步动作不同
    /// （一个该去跑构建，一个该换范围或重跑）。合并成一个码的话，界面只能显示同一句话，
    /// 而其中一半用户会照着一条错的指引去做（§㉞）。这里连同"不等于另一个码"一起钉住。
    #[tokio::test]
    async fn report_preview_conflicts_when_the_named_job_has_no_log() {
        let srv = spawn_test_server().await;
        write_project_config(&srv.home, "");
        // 刻意不造 `<jobId>.log`。
        let (status, body) = get_json(&srv, "/api/report/preview?jobId=job_uitest").await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["ok"], false, "写端点失败体里 ok 必须是 false: {body}");
        assert_eq!(body["errorCode"], "job-log-missing", "{body}");
        assert_ne!(body["errorCode"], "no-logs", "两档下一步动作不同，不能共用一个码: {body}");
    }

    /// 取消 / 重新接上：在 **meta 记录的 cwd** 里跑 `forge cancel <id>` / `forge attach <id>`。
    #[tokio::test]
    async fn cancel_and_attach_run_in_the_recorded_cwd() {
        for (path, expected) in [
            ("/api/jobs/job_uitest/cancel", vec!["cancel", "job_uitest"]),
            ("/api/jobs/job_uitest/attach", vec!["attach", "job_uitest"]),
        ] {
            // ⚠️ 用"干净退出"剧本而不是默认那个写 pending 目录的：`cancel`/`attach` 在真实世界里
            // **不建 pending 目录**，拿 run 的形态测它们会把判据的差异掩盖掉（qa 那个缺陷正是
            // 这么漏过去的）。
            let srv = spawn_test_server_with(BEHAVIOR_EXIT_CLEAN).await;
            let resp = post_json(&srv, path, None).await;
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
            assert!(wait_for_file(&srv.home.join("spawn-argv.txt")).await, "{path} 没起进程");
            assert_eq!(read_lines(&srv.home.join("spawn-argv.txt")), expected, "{path}");
            let child_cwd = std::fs::read_to_string(srv.home.join("spawn-cwd.txt")).unwrap_or_default();
            assert_eq!(
                std::fs::canonicalize(child_cwd.trim()).unwrap(),
                std::fs::canonicalize(&srv.home).unwrap(),
                "{path} 必须在 meta 的 cwd 里跑"
            );
        }
    }

    /// 🔴 **回归钉**：`cancel` / `attach` 的子进程**干净退出（退出码 0）必须算成功**。
    ///
    /// 阶段 0.3 的成功判据是"等 `history/pending/<runId>/meta.json` 出现"——那是 `run` 的产物，
    /// 而 `cancel` 不落历史、`attach` 直接写 `history/<jobId>/`，**两者永远不建 pending 目录**
    /// ⇒ 子进程正常做完退出时被读成"还没开始"，接口回 500 而操作**已经生效**（qa 2026-09-11
    /// 端到端实测：点"取消"弹失败提示但 job 真的 canceled 了）。这条把两个调用点都钉住
    /// ——§67：同一个动作的 N 个调用点，其中一处对不代表另两处对。
    #[tokio::test]
    async fn cancel_and_attach_treat_a_clean_exit_as_success() {
        for (path, expected_argv) in [
            ("/api/jobs/job_uitest/cancel", vec!["cancel", "job_uitest"]),
            ("/api/jobs/job_uitest/attach", vec!["attach", "job_uitest"]),
        ] {
            let srv = spawn_test_server_with(BEHAVIOR_EXIT_CLEAN).await;
            let resp = post_json(&srv, path, None).await;
            assert_eq!(resp.status(), StatusCode::OK, "{path} 退出码 0 必须算成功");
            let body: Value = resp.json().await.unwrap();
            assert_eq!(body["ok"], true, "{path}: {body}");
            assert!(body["spawnedPid"].as_u64().unwrap_or(0) > 0);
            assert!(wait_for_file(&srv.home.join("spawn-argv.txt")).await, "{path} 没起进程");
            assert_eq!(read_lines(&srv.home.join("spawn-argv.txt")), expected_argv, "{path}");
        }
    }

    /// 反面：非零退出仍然是失败（附 stderr 摘要）——修判据不等于放过真失败。
    #[tokio::test]
    async fn cancel_reports_failure_when_the_child_exits_nonzero() {
        let srv = spawn_test_server_with(BEHAVIOR_QUICK_EXIT).await;
        // 负载敏感 ⇒ 重试到"子进程在窗口内退出"这个前提成立（见 `post_until_settled`）。
        let resp = post_until_settled(&srv, "/api/jobs/job_uitest/cancel", 4).await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["ok"], false, "{body}");
        assert_eq!(body["exitCode"], 3);
        assert!(body["stderr"].as_str().unwrap_or_default().contains("拒绝启动"), "{body}");
    }

    /// 🔴 真 daemon 冒烟暴露的那一格（dev-web-shell 2026-09-12）：`cancel`/`attach` 的**人话在
    /// stdout**（`emitter.human_stdout`），只读 stderr 会让"attach 一个已取消的构建"变成
    /// 「退出码 1、没有任何细节可看」。这条用一个**只往 stdout 写、然后非零退出**的假 forge
    /// 钉住：`stderr` 字段里必须能看到那句话。
    #[tokio::test]
    async fn exit_code_failures_surface_stdout_only_messages() {
        let srv = spawn_test_server_with(BEHAVIOR_EXIT_NONZERO_STDOUT_ONLY).await;
        let resp = post_until_settled(&srv, "/api/jobs/job_uitest/attach", 4).await;
        // 退出码 1（`RemoteFailure`）= 目标构建的结局就是失败/已取消 ⇒ 确定性否决 ⇒ 409
        // （判据见 `SpawnForgeError::status` 那张表；这条断言随 2026-09-12 的状态码修正一起改）。
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["exitCode"], 1, "{body}");
        assert!(
            body["stderr"].as_str().unwrap_or_default().contains("构建已取消"),
            "stdout-only 的原因必须被带出来（否则界面只剩一个退出码）: {body}"
        );
    }

    /// 🔴 **确定性否决必须是 4xx，不是 5xx**（qa + dev-web-shell 2026-09-12 一起指出）：
    /// "cancel 一个已成功的构建"**服务端一切正常**，只是调用方的前提不成立（构建已终态）
    /// ⇒ 用 500 表达"状态冲突"会让任何按状态码分支的客户端**当成服务端故障去重试**，
    /// 而重试只会得到同样的拒绝。
    ///
    /// ⚠️ 这与 `6b77f5f4` 修的那件**不是同一条**（那条是"操作明明成功了却报失败"，判据用错）；
    /// 这条是"确实被拒绝，但状态码语义选错了"——qa 特意强调过不要合并。
    #[tokio::test]
    async fn a_confirmed_rejection_is_a_4xx_not_a_5xx() {
        let srv = spawn_test_server_with(BEHAVIOR_ALREADY_TERMINAL).await;
        let resp = post_until_settled(&srv, "/api/jobs/job_uitest/cancel", 4).await;
        assert_eq!(resp.status(), StatusCode::CONFLICT, "确定性否决要 409");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["ok"], false);
        assert_eq!(body["exitCode"], 2);
        assert!(
            body["stderr"].as_str().unwrap_or_default().contains("ALREADY_TERMINAL"),
            "机器码要在原始输出里: {body}"
        );
    }

    /// 与上一条**成对**（§㊾：两条防线覆盖相反的方向，砍掉任一条都会留下盲区）：
    /// 服务端**真的**故障（`spawn` 这一步就失败）仍然是 5xx——那时连子进程退出码都没有。
    #[tokio::test]
    async fn infrastructure_failure_still_is_a_5xx() {
        let srv = spawn_test_server_with_program(Some(PathBuf::from("/nonexistent/forge-absent")), None).await;
        // 先证明注入真的到了 `UiState`（否则服务端会用**真实** forge，"spawn 失败"就成了假象）。
        assert_eq!(
            srv.forge_program.as_deref(),
            Some(Path::new("/nonexistent/forge-absent")),
            "注入的程序路径必须真的生效"
        );
        let resp = post_json(&srv, "/api/jobs/job_uitest/cancel", None).await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR, "服务端故障要 5xx");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["ok"], false);
    }

    /// 第三条：`NotReady`（退出码 4）⇒ **503**。它与 409 的差别只有一条——**重试有用**，
    /// 而这条差别正是状态码存在的理由（§㊾ 同族：这三条各覆盖一个方向，
    /// 砍掉任一条都会让对应那一档退化成"没人看得见"）。
    ///
    /// 🔴 **它是那一格的唯一承重断言**（名字里带 `mutation_sole_load_bearing` 就是为了别被删）：
    /// mutation 实测——把实现改成"所有确定性否决一律 409"（不看重试性，**最顺手的那个笨写法**）时，
    /// 三条里**只有这一条变红**，另外两条全绿。改/删/放宽它，这条防线就没了，且没有第二条补位。
    ///
    /// ⚠️ **可达性如实标注：这条臂今天可能到不了，我没有核实**。
    /// `cli::ExitCode::NotReady(4)` 由 `exit_codes.rs` 的映射表给 4xx 暂时性码（`cli/mod.rs`
    /// 明列"真实路径会给 4"的是 LOGS_NOT_STARTED / WORKSPACE_RESERVED / WORKSPACE_LOCKED /
    /// ALREADY_RESERVED / NEED_OBJECTS 等）。我一度以为 `attach` 的终态回放能撞上
    /// LOGS_NOT_STARTED——**核了源码，不能**：`cli/attach.rs::replay_history_logs` 把
    /// `Ok(Err(rejected))` 和 `Err(err)` **两个分支都吞成 `tracing::warn!`**（"回放是锦上添花，
    /// 不该为空态报错"），所以它变不出退出码 4。⇒ **cancel / attach 路径上还有没有别的能给出 4，
    /// 未核实。**
    /// ⇒ 所以这条臂是**按分类学写的、不是按实测写的**：留着是因为"把 4 也一并归进 409 或 500"
    /// 正是本次要消灭的那个错误类（用 5xx 表达一个可重试的拒绝），留着代价近零；
    /// **但不要把它读成"已经跑通过的真实现场"**，也不要把"有测试钉着"当成"这条路上真的会发生"。
    #[tokio::test]
    async fn a_retryable_rejection_is_a_503_not_a_409_mutation_sole_load_bearing() {
        let srv = spawn_test_server_with(BEHAVIOR_NOT_READY).await;
        let resp = post_until_settled(&srv, "/api/jobs/job_uitest/attach", 4).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "可重试的拒绝要 503");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["ok"], false);
        assert_eq!(body["exitCode"], 4, "{body}");
    }

    /// 🔴 目标**已终态** ⇒ 用**长窗口**：子进程要 2.5s 才带着退出码 1 退出（比旧的 2s 窗口长），
    /// 断言我们**等到了真结果**，而不是回一个"已发起"的 200。
    ///
    /// 守的是**窗口太短**那一侧：dev-web-shell 真机实测 2.10s vs 2s 窗口只差 100ms
    /// ⇒ 同一个用户动作会稳定地随机表现为"失败提示"或"取消中…"（两者都是设计行为，
    /// 但信息量差很多：200 那次用户什么都没学到）。
    #[tokio::test]
    async fn a_finished_target_gets_the_long_window_so_the_real_result_is_reported() {
        let srv = spawn_test_server_with(BEHAVIOR_SLOW_FAILURE).await;
        mark_job_terminal(&srv, "failed");
        let resp = post_json(&srv, "/api/jobs/job_uitest/attach", None).await;
        assert_eq!(
            resp.status(),
            StatusCode::CONFLICT,
            "长窗口内等到退出码 1 ⇒ 409（若窗口仍是 2s，这里会是 200「已发起」）"
        );
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["ok"], false, "{body}");
        assert_eq!(body["exitCode"], 1, "{body}");
    }

    /// 与上一条**成对**（§㊾：两条防线覆盖相反的方向）——目标**仍在跑** ⇒ **保持短窗口**。
    ///
    /// 🔴 这条防的是**最笨的那个实现：把窗口常量直接放大**（比如全局 15s）。
    /// 那样这条会一直等到子进程退出、拿到 409 ⇒ **变红**；而"把一个可能几十分钟的构建
    /// 堵在请求里"正是要避免的代价。⇒ 两条合起来钉住的是**分档**，不是"窗口变长"。
    #[tokio::test]
    async fn a_running_target_keeps_the_short_window() {
        let srv = spawn_test_server_with(BEHAVIOR_SLOW_FAILURE).await; // meta.status 本来就是 running
        let started = std::time::Instant::now();
        let resp = post_json(&srv, "/api/jobs/job_uitest/attach", None).await;
        let elapsed = started.elapsed();
        assert_eq!(resp.status(), StatusCode::OK, "仍在跑 ⇒ 窗口内回「已发起」");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["ok"], true, "{body}");
        assert!(
            elapsed < std::time::Duration::from_secs(6),
            "不能走 15s 那条窗口（那是给已终态目标的）: {elapsed:?}"
        );
    }

    /// `attach` 对**还在跑**的构建不能等它跑完（那可能几十分钟）：窗口内还活着就回 ok。
    #[tokio::test]
    async fn attach_returns_ok_without_waiting_for_a_long_running_child() {
        let srv = spawn_test_server_with(BEHAVIOR_ALIVE_WITHOUT_PENDING).await;
        let started = std::time::Instant::now();
        let resp = post_json(&srv, "/api/jobs/job_uitest/attach", None).await;
        let elapsed = started.elapsed();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["ok"], true, "{body}");
        assert!(
            elapsed < std::time::Duration::from_secs(3),
            "不能等子进程退出（它 sleep 3s，我们只等 {SPAWN_PENDING_WAIT:?}）: {elapsed:?}"
        );
    }

    /// 平台命令的形状（纯函数）：macOS 是 `open -R <文件>`（选中该文件）。
    /// ⚠️ 只断言形状，**不真的执行**——单测弹出 Finder 窗口是副作用。
    #[test]
    fn reveal_command_shape_is_pinned() {
        let path = Path::new("/tmp/some/artifact.apk");
        let (program, args) = reveal_command(path).expect("本平台应支持定位");
        #[cfg(target_os = "macos")]
        {
            assert_eq!(program, "open");
            assert_eq!(args, vec![std::ffi::OsString::from("-R"), std::ffi::OsString::from("/tmp/some/artifact.apk")]);
        }
        #[cfg(target_os = "linux")]
        {
            assert_eq!(program, "xdg-open");
            assert_eq!(args, vec![std::ffi::OsString::from("/tmp/some")]);
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = (program, args);
        }
    }

    /// 产物定位：路径只从事件里读，索引不存在 / 文件已删 ⇒ 404（都不是"打开一个随便的路径"）。
    #[tokio::test]
    async fn reveal_rejects_unknown_index_and_missing_file() {
        let srv = spawn_test_server().await;
        // 索引不存在。
        let resp = post_json(&srv, "/api/jobs/job_uitest/artifacts/7/reveal", None).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        // 索引存在、但事件里的 localPath 指向一个已删除的文件。
        let dir = srv.home.join("history").join(&srv.job_id);
        let gone = srv.home.join("gone.bin");
        std::fs::write(
            dir.join(EVENTS_FILE),
            format!(
                "{{\"localSeq\":0,\"recvAtMs\":1,\"invocationId\":\"sess_a\",\"event\":{{\"event\":\"artifact_completed\",\"index\":3,\"name\":\"gone.bin\",\"localPath\":{}}}}}\n",
                serde_json::json!(gone.display().to_string())
            ),
        )
        .unwrap();
        let resp = post_json(&srv, "/api/jobs/job_uitest/artifacts/3/reveal", None).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "文件已不存在必须 404");
    }

    // ── APK 一键安装（adb_install / install_prefs）──────────────────────────────

    /// 往一个 job 的 events.ndjson 追加一条 `artifact_completed`（install/reveal 共用的夹具）；
    /// 顺带把 `localPath` 指向的文件真的写出来——两个端点都要求"文件真的存在"。
    fn write_artifact_event(home: &Path, job_id: &str, index: u64, name: &str, local_path: &Path, content: &[u8]) {
        std::fs::write(local_path, content).unwrap();
        let dir = home.join("history").join(job_id);
        let line = format!(
            "{{\"localSeq\":0,\"recvAtMs\":1,\"invocationId\":\"sess_a\",\"event\":{{\"event\":\"artifact_completed\",\"index\":{index},\"name\":{},\"localPath\":{}}}}}\n",
            serde_json::json!(name),
            serde_json::json!(local_path.display().to_string()),
        );
        let mut existing = std::fs::read_to_string(dir.join(EVENTS_FILE)).unwrap_or_default();
        existing.push_str(&line);
        std::fs::write(dir.join(EVENTS_FILE), existing).unwrap();
    }

    /// 一个假 adb：`devices -l` 固定回 `devices_stdout`；`-s <serial> install …` 与
    /// `-s <serial> shell am start …` 各自按调用方给的 `(退出码, stdout, stderr)` 响应。
    /// argv 追加进 `adb-argv.txt`（每次调用一段、`---` 分隔），供用例断言"两次调用都发生了"。
    fn write_fake_adb(root: &Path, devices_stdout: &str, install: (i32, &str, &str), launch: (i32, &str, &str)) -> PathBuf {
        let (install_exit, install_stdout, install_stderr) = install;
        let (launch_exit, launch_stdout, launch_stderr) = launch;
        let body = format!(
            r#"printf -- '---\n' >> "{root_disp}/adb-argv.txt"
printf '%s\n' "$@" >> "{root_disp}/adb-argv.txt"
case "$1" in
  devices)
    cat <<'DEVICES_EOF'
{devices_stdout}
DEVICES_EOF
    ;;
  -s)
    case "$3" in
      install)
        printf '%s' '{install_stdout}'
        printf '%s' '{install_stderr}' >&2
        exit {install_exit}
        ;;
      shell)
        printf '%s' '{launch_stdout}'
        printf '%s' '{launch_stderr}' >&2
        exit {launch_exit}
        ;;
    esac
    ;;
esac
"#,
            root_disp = root.display(),
        );
        write_fake_exe(root, "fake-adb.sh", &body)
    }

    /// 一个假 aapt：`dump badging <apk>` 固定回给定 stdout + 退出码。
    fn write_fake_aapt(sdk_root: &Path, version_dir: &str, stdout: &str, exit_code: i32) -> PathBuf {
        let build_tools = sdk_root.join("build-tools").join(version_dir);
        let body = format!("cat <<'EOF'\n{stdout}\nEOF\nexit {exit_code}\n");
        write_fake_exe(&build_tools, "aapt", &body)
    }

    /// 全设备在线、devices 端点要求同源双闸（与 `reveal`/`install` 同一模型，理由见
    /// `adb_install::adb_devices` 的注释）。
    #[tokio::test]
    async fn adb_devices_parses_mixed_states_and_requires_csrf() {
        let root = std::env::temp_dir().join(format!("forge-adb-devices-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let devices_stdout = "List of devices attached\nemulator-5554\t\tdevice product:sdk model:Pixel_6_API_34 transport_id:1\nR58N30ABCDE\t\tunauthorized\n";
        let adb = write_fake_adb(&root, devices_stdout, (0, "", ""), (0, "", ""));
        let srv = spawn_test_server_with_adb(adb).await;

        // 缺 CSRF 凭据 ⇒ 403，且一次 adb 都不该起。
        let no_csrf = reqwest::Client::new()
            .get(format!("{}/api/adb/devices", srv.base))
            .header("Host", "127.0.0.1")
            .header("Cookie", format!("{}={}", COOKIE_NAME, srv.token))
            .send()
            .await
            .unwrap();
        assert_eq!(no_csrf.status(), StatusCode::FORBIDDEN);
        assert!(!root.join("adb-argv.txt").exists(), "被拒的请求不该起 adb 进程");

        // 带齐凭据 ⇒ 200 + 解析出的设备列表。
        let with_csrf = reqwest::Client::new()
            .get(format!("{}/api/adb/devices", srv.base))
            .header("Host", "127.0.0.1")
            .header("Cookie", format!("{}={}", COOKIE_NAME, srv.token))
            .header("Sec-Fetch-Site", "same-origin")
            .header("X-Forge-UI", "1")
            .send()
            .await
            .unwrap();
        assert_eq!(with_csrf.status(), StatusCode::OK);
        let body: Value = with_csrf.json().await.unwrap();
        assert_eq!(body["ok"], true);
        let devices = body["devices"].as_array().unwrap();
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0]["serial"], "emulator-5554");
        assert_eq!(devices[0]["state"], "device");
        assert_eq!(devices[0]["model"], "Pixel_6_API_34");
        assert_eq!(devices[1]["serial"], "R58N30ABCDE");
        assert_eq!(devices[1]["state"], "unauthorized");
        assert!(devices[1]["model"].is_null());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// adb 二进制本身不存在 ⇒ `ADB_NOT_FOUND` + 503（不是让 axum/服务端 500 一个裸 IO 错误）。
    #[tokio::test]
    async fn adb_devices_reports_adb_not_found_distinctly() {
        let srv = spawn_test_server_with_adb(PathBuf::from("/nonexistent/adb-absent")).await;
        let resp = reqwest::Client::new()
            .get(format!("{}/api/adb/devices", srv.base))
            .header("Host", "127.0.0.1")
            .header("Cookie", format!("{}={}", COOKIE_NAME, srv.token))
            .header("Sec-Fetch-Site", "same-origin")
            .header("X-Forge-UI", "1")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["errorCode"], "ADB_NOT_FOUND");
    }

    /// 非 apk 产物 ⇒ 400 `NOT_AN_APK`，一次 adb 都不该起。
    #[tokio::test]
    async fn install_artifact_rejects_non_apk() {
        let root = std::env::temp_dir().join(format!("forge-install-nonapk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let adb = write_fake_adb(&root, "List of devices attached\n", (0, "Success\n", ""), (0, "", ""));
        let srv = spawn_test_server_with_adb(adb).await;
        write_artifact_event(&srv.home, &srv.job_id, 9, "out.bin", &srv.home.join("out.bin"), b"not an apk");
        let resp = post_json(
            &srv,
            "/api/jobs/job_uitest/artifacts/9/install",
            Some(serde_json::json!({"serial": "R58N"})),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["errorCode"], "NOT_AN_APK");
        assert!(!root.join("adb-argv.txt").exists(), "不是 APK 就不该起 adb 进程");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 缺设备序列号 ⇒ 400 `DEVICE_SERIAL_REQUIRED`（多台在线设备必须显式选择，不能默认第一台
    /// ——这条闸就是那条产品要求在服务端的落点）。
    #[tokio::test]
    async fn install_artifact_requires_serial() {
        let root = std::env::temp_dir().join(format!("forge-install-noserial-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let adb = write_fake_adb(&root, "List of devices attached\n", (0, "Success\n", ""), (0, "", ""));
        let srv = spawn_test_server_with_adb(adb).await;
        write_artifact_event(&srv.home, &srv.job_id, 1, "app.apk", &srv.home.join("app.apk"), b"apk-bytes");
        let resp = post_json(
            &srv,
            "/api/jobs/job_uitest/artifacts/1/install",
            Some(serde_json::json!({"serial": ""})),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["errorCode"], "DEVICE_SERIAL_REQUIRED");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// adb install 本身失败（老协议：exit 0 但 stdout 里是 `Failure […]`）⇒ 422 `INSTALL_FAILED`，
    /// 且**不会**因为失败了还去尝试 Debug 启动。
    #[tokio::test]
    async fn install_artifact_reports_install_failure_and_skips_launch() {
        let root = std::env::temp_dir().join(format!("forge-install-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let adb = write_fake_adb(
            &root,
            "List of devices attached\n",
            (0, "Failure [INSTALL_FAILED_ALREADY_EXISTS]\n", ""),
            (0, "", ""),
        );
        let srv = spawn_test_server_with_adb(adb).await;
        write_artifact_event(&srv.home, &srv.job_id, 2, "app.apk", &srv.home.join("app.apk"), b"apk-bytes");
        let resp = post_json(
            &srv,
            "/api/jobs/job_uitest/artifacts/2/install",
            Some(serde_json::json!({"serial": "R58N", "launchDebug": true})),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["errorCode"], "INSTALL_FAILED");
        assert!(body["error"].as_str().unwrap().contains("ALREADY_EXISTS"), "{body}");
        let argv = std::fs::read_to_string(root.join("adb-argv.txt")).unwrap_or_default();
        assert!(!argv.contains("shell"), "install 失败就不该尝试 am start：{argv}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// happy path：安装成功 + Debug 启动成功——`launch.ok=true` 且带回解析出的包名/Activity。
    #[tokio::test]
    async fn install_artifact_succeeds_with_debug_launch() {
        let root = std::env::temp_dir().join(format!("forge-install-happy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let adb = write_fake_adb(&root, "List of devices attached\n", (0, "Success\n", ""), (0, "Starting: Intent { …\n", ""));
        let sdk_root = root.join("sdk");
        write_fake_aapt(
            &sdk_root,
            "34.0.0",
            "package: name='com.example.app' versionCode='1' versionName='1.0'\nlaunchable-activity: name='com.example.app.MainActivity'  label='' icon=''",
            0,
        );
        let srv = spawn_test_server_full(None, Some(BEHAVIOR_READY), Some(adb), Some(sdk_root)).await;
        write_artifact_event(&srv.home, &srv.job_id, 4, "app.apk", &srv.home.join("app.apk"), b"apk-bytes");
        let resp = post_json(
            &srv,
            "/api/jobs/job_uitest/artifacts/4/install",
            Some(serde_json::json!({"serial": "R58N", "reinstall": true, "grantPermissions": true, "launchDebug": true})),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK, "{:?}", resp.text().await);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["installed"], true);
        assert_eq!(body["launch"]["attempted"], true);
        assert_eq!(body["launch"]["ok"], true, "{body}");
        assert_eq!(body["launch"]["package"], "com.example.app");
        assert_eq!(body["launch"]["activity"], "com.example.app.MainActivity");
        let argv = std::fs::read_to_string(root.join("adb-argv.txt")).unwrap_or_default();
        assert!(argv.contains("install"), "{argv}");
        assert!(argv.contains("shell"), "成功安装且勾了 launchDebug ⇒ 必须真的尝试过 am start：{argv}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 安装成功，但 SDK 没配好（`android_sdk_root_override` 指向一个没有 `build-tools` 的目录）
    /// ⇒ **安装结果仍然是成功**，Debug 启动明确报"没找到"，不会把"没启动"说成"启动了"。
    #[tokio::test]
    async fn install_artifact_reports_missing_sdk_reason_without_faking_launch_success() {
        let root = std::env::temp_dir().join(format!("forge-install-nosdk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let adb = write_fake_adb(&root, "List of devices attached\n", (0, "Success\n", ""), (0, "", ""));
        let sdk_root = root.join("sdk-without-build-tools");
        std::fs::create_dir_all(&sdk_root).unwrap();
        let srv = spawn_test_server_full(None, Some(BEHAVIOR_READY), Some(adb), Some(sdk_root)).await;
        write_artifact_event(&srv.home, &srv.job_id, 5, "app.apk", &srv.home.join("app.apk"), b"apk-bytes");
        let resp = post_json(
            &srv,
            "/api/jobs/job_uitest/artifacts/5/install",
            Some(serde_json::json!({"serial": "R58N", "launchDebug": true})),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["ok"], true, "安装本身必须仍然算成功：{body}");
        assert_eq!(body["installed"], true);
        assert_eq!(body["launch"]["attempted"], true);
        assert_eq!(body["launch"]["ok"], false, "{body}");
        let reason = body["launch"]["reason"].as_str().unwrap_or_default();
        assert!(reason.contains("aapt"), "原因必须点名是 aapt/SDK 缺失，不能是一句模糊话：{reason}");
        let argv = std::fs::read_to_string(root.join("adb-argv.txt")).unwrap_or_default();
        assert!(!argv.contains("shell"), "aapt 都没找到就不该去调 adb shell am start：{argv}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// aapt 本身跑成功了（exit 0），但输出里解析不出 package/launchable-activity（比如 APK
    /// 是个库模块、没有 launcher activity）⇒ **安装仍然成功**，Debug 启动明确报"解析失败"，
    /// 不会因为拿到了半份数据就凑合当成启动了。
    ///
    /// 🔴 这条是 reviewer mutation 实测抓出来的缺口：把这个分支的返回值从
    /// `{ok:false, reason:…}` 改成 `{ok:true}`，此前 153 条测试全绿——`parse_aapt_badging`
    /// 自己的纯函数单测覆盖了"解析不出返回 None"，但没有任何集成测试验证 handler 真的把
    /// 这个 `None` 诚实翻译成了 HTTP 响应里的 `launch.ok=false`，不是随手吞掉。
    #[tokio::test]
    async fn install_artifact_reports_badging_parse_failure_without_faking_launch_success() {
        let root = std::env::temp_dir().join(format!("forge-install-badging-parse-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let adb = write_fake_adb(&root, "List of devices attached\n", (0, "Success\n", ""), (0, "", ""));
        let sdk_root = root.join("sdk");
        // aapt 正常退出（exit 0），但输出里既没有 `package:` 也没有 `launchable-activity:`
        // ——真实场景对应"这份 APK 没有 launcher activity"（库模块/被拆分的 feature 模块）。
        write_fake_aapt(&sdk_root, "34.0.0", "sdkVersion:'24'\ntargetSdkVersion:'34'\nno launcher activity here", 0);
        let srv = spawn_test_server_full(None, Some(BEHAVIOR_READY), Some(adb), Some(sdk_root)).await;
        write_artifact_event(&srv.home, &srv.job_id, 7, "app.apk", &srv.home.join("app.apk"), b"apk-bytes");
        let resp = post_json(
            &srv,
            "/api/jobs/job_uitest/artifacts/7/install",
            Some(serde_json::json!({"serial": "R58N", "launchDebug": true})),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["ok"], true, "安装本身必须仍然算成功：{body}");
        assert_eq!(body["installed"], true);
        assert_eq!(body["launch"]["attempted"], true);
        assert_eq!(body["launch"]["ok"], false, "{body}");
        let reason = body["launch"]["reason"].as_str().unwrap_or_default();
        assert!(reason.contains("解析") || reason.to_lowercase().contains("parse"), "原因必须点名是解析失败：{reason}");
        let argv = std::fs::read_to_string(root.join("adb-argv.txt")).unwrap_or_default();
        assert!(!argv.contains("shell"), "package/activity 都拼不出来就不该去调 adb shell am start：{argv}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// aapt 解析出了 package/activity，但 `adb shell am start` 本身失败（非零退出）——
    /// **安装仍然成功**（`installed=true`），Debug 启动明确报失败原因，不冒充启动了。
    ///
    /// 🔴 与上一条同一批 reviewer mutation 抓出的缺口：这是四个失败分支里唯一一个"aapt 顺利
    /// 走完、卡在最后一步 `adb shell am start`"的路径，此前同样没有集成测试覆盖它诚实上报。
    #[tokio::test]
    async fn install_artifact_reports_am_start_failure_without_faking_launch_success() {
        let root = std::env::temp_dir().join(format!("forge-install-am-start-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let adb = write_fake_adb(
            &root,
            "List of devices attached\n",
            (0, "Success\n", ""),
            (1, "", "Error: Activity not started, unable to resolve Intent"),
        );
        let sdk_root = root.join("sdk");
        write_fake_aapt(
            &sdk_root,
            "34.0.0",
            "package: name='com.example.app' versionCode='1' versionName='1.0'\nlaunchable-activity: name='com.example.app.MainActivity'  label='' icon=''",
            0,
        );
        let srv = spawn_test_server_full(None, Some(BEHAVIOR_READY), Some(adb), Some(sdk_root)).await;
        write_artifact_event(&srv.home, &srv.job_id, 8, "app.apk", &srv.home.join("app.apk"), b"apk-bytes");
        let resp = post_json(
            &srv,
            "/api/jobs/job_uitest/artifacts/8/install",
            Some(serde_json::json!({"serial": "R58N", "launchDebug": true})),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["ok"], true, "安装本身必须仍然算成功：{body}");
        assert_eq!(body["installed"], true, "am start 失败不该倒过去否定安装结果：{body}");
        assert_eq!(body["launch"]["attempted"], true);
        assert_eq!(body["launch"]["ok"], false, "{body}");
        // 到这一步已经拼出了 package/activity，即使启动失败也该把它们带回去（供界面展示"装的是哪个"）。
        assert_eq!(body["launch"]["package"], "com.example.app");
        assert_eq!(body["launch"]["activity"], "com.example.app.MainActivity");
        let reason = body["launch"]["reason"].as_str().unwrap_or_default();
        assert!(reason.contains("Intent") || reason.contains("am start"), "原因必须带上真实的失败信息：{reason}");
        let argv = std::fs::read_to_string(root.join("adb-argv.txt")).unwrap_or_default();
        assert!(argv.contains("shell"), "必须真的尝试过 am start（不是提前放弃）：{argv}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `launchDebug: false` ⇒ 完全不碰 aapt/SDK 那一整条路径（`launch` 字段是 `null`）。
    #[tokio::test]
    async fn install_artifact_skips_launch_entirely_when_not_requested() {
        let root = std::env::temp_dir().join(format!("forge-install-nolaunch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let adb = write_fake_adb(&root, "List of devices attached\n", (0, "Success\n", ""), (0, "", ""));
        let srv = spawn_test_server_with_adb(adb).await;
        write_artifact_event(&srv.home, &srv.job_id, 6, "app.apk", &srv.home.join("app.apk"), b"apk-bytes");
        let resp = post_json(
            &srv,
            "/api/jobs/job_uitest/artifacts/6/install",
            Some(serde_json::json!({"serial": "R58N", "launchDebug": false})),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = resp.json().await.unwrap();
        assert!(body["launch"].is_null(), "{body}");
        let argv = std::fs::read_to_string(root.join("adb-argv.txt")).unwrap_or_default();
        assert!(!argv.contains("shell"), "{argv}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// install-prefs：文件不存在时给默认值（不是 404）；PUT 整体替换；写回的 `version` 永远
    /// 是当前实现认识的那个，不由调用方决定。
    #[tokio::test]
    async fn install_prefs_http_roundtrip_pins_version_on_write() {
        let srv = spawn_test_server().await;
        let (status, body) = get_json(&srv, "/api/install-prefs").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["reinstall"], true, "{body}");
        assert_eq!(body["launchDebug"], true);
        assert_eq!(body["allowDowngrade"], false);

        let resp = put_json(
            &srv,
            "/api/install-prefs",
            serde_json::json!({
                "version": 0, "reinstall": false, "allowDowngrade": true,
                "grantPermissions": false, "launchDebug": false,
                "lastDeviceLabel": "Pixel 6 (R58N30ABCDE)",
            }),
            true,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK, "{:?}", resp.text().await);
        let written: Value = resp.json().await.unwrap();
        assert_eq!(written["version"], 1, "写回必须是当前版本，不是调用方传的 0：{written}");

        let (status, body) = get_json(&srv, "/api/install-prefs").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["reinstall"], false);
        assert_eq!(body["lastDeviceLabel"], "Pixel 6 (R58N30ABCDE)");
    }

    #[tokio::test]
    async fn put_install_prefs_requires_csrf() {
        let srv = spawn_test_server().await;
        let resp = put_json(&srv, "/api/install-prefs", serde_json::json!({"reinstall": false}), false).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert!(!srv.home.join("ui").join("install-prefs.json").exists(), "被拒的请求不该写出文件");
    }

    /// 同步清单端点：没有文件 ⇒ 404（与"清单是空的"区分开）；文件损坏 ⇒ 500（不静默给半个）。
    #[tokio::test]
    async fn sync_files_endpoint_distinguishes_absent_and_corrupt() {
        let srv = spawn_test_server().await;
        let dir = srv.home.join("history").join(&srv.job_id);
        let client = reqwest::Client::new();
        let get = |path: String| {
            let client = client.clone();
            let cookie = format!("{}={}", COOKIE_NAME, srv.token);
            async move {
                client
                    .get(path)
                    .header("Host", "127.0.0.1")
                    .header("Cookie", cookie)
                    .send()
                    .await
                    .unwrap()
            }
        };
        let url = format!("{}/api/jobs/{}/sync-files", srv.base, srv.job_id);
        assert_eq!(get(url.clone()).await.status(), StatusCode::NOT_FOUND, "没有文件应 404");

        std::fs::write(dir.join(SYNC_FILES_FILE), "{ not json").unwrap();
        assert_eq!(get(url.clone()).await.status(), StatusCode::INTERNAL_SERVER_ERROR, "损坏应 500");

        std::fs::write(
            dir.join(SYNC_FILES_FILE),
            serde_json::json!({"entries": [{"path": "a.txt", "op": "A", "bytes": 3}], "truncated": false}).to_string(),
        )
        .unwrap();
        let resp = get(url).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["entries"][0]["op"], "A");
    }

    /// 预设端点：列该目录的 `[tasks.*]`（名字/准备步骤/主步骤/产物/是否有钩子），按名字排序。
    #[tokio::test]
    async fn workspace_presets_lists_tasks_of_that_directory() {
        let srv = spawn_test_server().await;
        write_project_config(
            &srv.home,
            "\n[tasks.zeta]\nscript = [[\"echo\", \"z\"]]\nartifacts = [\"out.bin\"]\n\n[tasks.alpha]\nscript = [[\"echo\", \"a\"]]\nbefore_script = [[\"git\", \"fetch\"]]\n[[tasks.alpha.hooks]]\non = \"client\"\nphase = \"after\"\nscript = [[\"echo\", \"done\"]]\n",
        );
        let client = reqwest::Client::new();
        let resp = client
            .get(format!("{}/api/workspaces/presets?cwd={}", srv.base, srv.home.display()))
            .header("Host", "127.0.0.1")
            .header("Cookie", format!("{}={}", COOKIE_NAME, srv.token))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = resp.json().await.unwrap();
        let tasks = body["tasks"].as_array().expect("tasks 必须是数组");
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[0]["name"], "alpha", "按名字排序（界面顺序稳定）");
        assert_eq!(tasks[0]["prepare"], serde_json::json!([["git", "fetch"]]));
        assert_eq!(tasks[0]["hasHooks"], true);
        assert_eq!(tasks[1]["name"], "zeta");
        assert_eq!(tasks[1]["artifacts"], serde_json::json!(["out.bin"]));
        assert_eq!(tasks[1]["hasHooks"], false);
    }

    /// 🔴 qa 缺陷 1 的回归钉：presets 必须让界面能区分「能跑的 task」与「必然被 manager 拒的 task」。
    ///
    /// 判据是 manager 的 refine：**没声明 `image` 的 job 必须带非空 `tags`**（task 不继承
    /// `[run]`，所以"没写 image"很常见，而后果是提交必被拒 INVALID_BODY）。修之前这两类
    /// task 在接口返回里**逐字段相同**——用户点了一个"看起来能跑"的预设，得到一个看不懂的报错。
    #[tokio::test]
    async fn presets_report_which_fields_would_make_the_submission_fail() {
        let srv = spawn_test_server().await;
        write_project_config(
            &srv.home,
            "\n[tasks.ok]\nscript = [[\"a\"]]\nimage = \"build\"\n\
             \n[tasks.no-image]\nscript = [[\"a\"]]\n\
             \n[tasks.host-with-tags]\nscript = [[\"a\"]]\ntags = [\"macos\"]\n",
        );
        let client = reqwest::Client::new();
        let resp = client
            .get(format!("{}/api/workspaces/presets?cwd={}", srv.base, srv.home.display()))
            .header("Host", "127.0.0.1")
            .header("Cookie", format!("{}={}", COOKIE_NAME, srv.token))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = resp.json().await.unwrap();
        let tasks = body["tasks"].as_array().unwrap();
        let by_name = |n: &str| tasks.iter().find(|t| t["name"] == n).unwrap_or_else(|| panic!("缺 {n}"));

        // 声明了 image ⇒ 能跑。
        let ok = by_name("ok");
        assert_eq!(ok["image"], "build");
        assert_eq!(ok["missingRequired"], serde_json::json!([]));
        assert!(ok["configBlockReason"].is_null(), "{ok}");

        // 没声明 image、也没 tags ⇒ **必然被拒**，且理由要能直接给用户看。
        let bad = by_name("no-image");
        assert!(bad["image"].is_null(), "{bad}");
        // 🔴 缺的字段记成 **`tags`**（与 manager 那条 refine 的 `path: ['config','tags']` 对齐），
        // 不是 `image`——差的是用户被指去做哪件事。
        assert_eq!(bad["missingRequired"], serde_json::json!(["tags"]), "{bad}");
        let reason = bad["configBlockReason"].as_str().unwrap_or_default();
        assert!(
            reason.contains("tags") && reason.contains("INVALID_BODY"),
            "理由要与 manager 的说法一致: {reason}"
        );
        // 但**两条修法都要给**：只说 tags 会把"想跑容器、只是忘了写 image"的人引错方向。
        assert!(reason.contains("image") && reason.contains("容器"), "要给出另一种修法: {reason}");

        // 没声明 image 但声明了 tags ⇒ manager 接受（host executor）⇒ 不能误报成"不能跑"。
        let host = by_name("host-with-tags");
        assert!(host["image"].is_null(), "{host}");
        assert_eq!(host["missingRequired"], serde_json::json!([]), "有 tags 就该放行: {host}");
        assert!(host["configBlockReason"].is_null(), "{host}");
    }

    /// 预设端点对"不是工程目录"是 409（不是空列表——空列表会让人以为工程里没有 task）。
    #[tokio::test]
    async fn workspace_presets_rejects_directory_without_config() {
        let srv = spawn_test_server().await;
        let plain = srv.home.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let client = reqwest::Client::new();
        let resp = client
            .get(format!("{}/api/workspaces/presets?cwd={}", srv.base, plain.display()))
            .header("Host", "127.0.0.1")
            .header("Cookie", format!("{}={}", COOKIE_NAME, srv.token))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
    }

    /// 历史占用：真实值与自动回收的三条上限（界面显示的就是这组数）。
    #[tokio::test]
    async fn history_usage_reports_real_values_and_the_auto_cleanup_limits() {
        let srv = spawn_test_server().await;
        let client = reqwest::Client::new();
        let resp = client
            .get(format!("{}/api/history/usage", srv.base))
            .header("Host", "127.0.0.1")
            .header("Cookie", format!("{}={}", COOKIE_NAME, srv.token))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = resp.json().await.unwrap();
        // 测试 home 里有一条 job 记录（`job_uitest`）与它的 build.log。
        assert_eq!(body["jobCount"], 1);
        assert!(body["totalBytes"].as_u64().unwrap() > 0);
        // 字段集合逐项钉住（多一个少一个都要红）：`freedBytes` 属于 cleanup 的响应，
        // 混进 usage 会让前端以为占用已经降下来了。
        let mut keys: Vec<&str> = body.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec!["jobCount", "limitBytes", "limitDays", "limitJobs", "logBytes", "pendingCount", "totalBytes"]
        );
        // 上限是用户可见的承诺（设计稿写明 1GB / 50 条 / 7 天）——改了常量这里就该红。
        assert_eq!(body["limitBytes"], 1024u64 * 1024 * 1024);
        assert_eq!(body["limitJobs"], 50);
        assert_eq!(body["limitDays"], 7);
    }

    /// 「清理」：只删 `build.log` 正文，记录（meta/events）一行不少；**正在跑的目录一个字节不动**。
    #[tokio::test]
    async fn history_cleanup_drops_only_old_log_bodies_and_skips_active() {
        let srv = spawn_test_server().await;
        let history = srv.home.join("history");
        // 老记录：meta 的 mtime 回拨一个月（> 1 小时的活跃豁免窗口）。
        let old = history.join("job_old");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join(META_FILE), "{}").unwrap();
        std::fs::write(old.join(EVENTS_FILE), "").unwrap();
        std::fs::write(old.join(BUILD_LOG_FILE), "OLD LOG BODY\n").unwrap();
        let month_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 86400);
        std::fs::File::options()
            .write(true)
            .open(old.join(META_FILE))
            .unwrap()
            .set_modified(month_ago)
            .unwrap();
        // 活跃记录：刚写过（测试 server 自己那条 job_uitest 就是）。
        let active_log = history.join(&srv.job_id).join(BUILD_LOG_FILE);
        assert!(active_log.is_file());

        let resp = post_json(&srv, "/api/history/cleanup", None).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["removedLogs"], 1, "只有那条老记录的正文该被删: {body}");
        assert!(body["freedBytes"].as_u64().unwrap() >= "OLD LOG BODY\n".len() as u64);
        assert_eq!(body["skippedActive"], 1, "活跃的那条必须跳过: {body}");

        assert!(!old.join(BUILD_LOG_FILE).exists(), "老记录的 build.log 正文应被删");
        assert!(old.join(META_FILE).is_file() && old.join(EVENTS_FILE).is_file(), "老记录本身一行不少");
        assert!(active_log.is_file(), "活跃记录的日志不许动");
    }

    /// `/api/health` 新增 `hostname`（纯增量：老字段一个不少）。顶部黑条「本机 <主机名>」用它。
    #[tokio::test]
    async fn health_carries_hostname_alongside_version() {
        let srv = spawn_test_server().await;
        let r = reqwest::Client::new()
            .get(format!("{}/api/health", srv.base))
            .header("Host", "127.0.0.1")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["ok"], true);
        assert!(v["version"].as_str().is_some_and(|s| !s.is_empty()), "version 不能少: {v}");
        // 两侧对照：读得到就必须如实上报，读不到必须是 null（探活口不因一个展示字段失败）。
        match crate::hostinfo::hostname() {
            Ok(expected) => assert_eq!(v["hostname"], Value::String(expected)),
            Err(_) => assert!(v["hostname"].is_null(), "读不到 hostname 时应给 null: {v}"),
        }
    }

    // ── 「管理构建历史」MVP v1：隐藏（prefs.json）+ 单条删除/回收站/撤销 ────────────

    async fn delete_request(srv: &TestServer, path: &str, csrf: bool) -> reqwest::Response {
        let mut req = reqwest::Client::new()
            .delete(format!("{}{path}", srv.base))
            .header("Host", "127.0.0.1")
            .header("Cookie", format!("{}={}", COOKIE_NAME, srv.token));
        if csrf {
            req = req.header("Sec-Fetch-Site", "same-origin").header("X-Forge-UI", "1");
        }
        req.send().await.unwrap()
    }

    async fn put_json(srv: &TestServer, path: &str, body: Value, csrf: bool) -> reqwest::Response {
        let mut req = reqwest::Client::new()
            .put(format!("{}{path}", srv.base))
            .header("Host", "127.0.0.1")
            .header("Cookie", format!("{}={}", COOKIE_NAME, srv.token));
        if csrf {
            req = req.header("Sec-Fetch-Site", "same-origin").header("X-Forge-UI", "1");
        }
        req.json(&body).send().await.unwrap()
    }

    async fn get_json(srv: &TestServer, path: &str) -> (StatusCode, Value) {
        let r = reqwest::Client::new()
            .get(format!("{}{path}", srv.base))
            .header("Host", "127.0.0.1")
            .header("Cookie", format!("{}={}", COOKIE_NAME, srv.token))
            .send()
            .await
            .unwrap();
        let status = r.status();
        let body: Value = r.json().await.unwrap_or(Value::Null);
        (status, body)
    }

    /// 造一条**已终态**的记录：默认夹具 `job_uitest` 是 `status:"running"`（rerun/cancel 一类
    /// 用例需要它在跑），删除功能的大多数用例反过来需要"已经跑完、可以删"的记录，直接写盘，
    /// 不经过 spawn。
    fn write_terminal_job(home: &Path, id: &str, cwd: &Path) {
        let dir = home.join("history").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(META_FILE),
            serde_json::json!({
                "jobId": id, "project": "demo", "cwd": cwd.display().to_string(),
                "command": ["echo", "done"], "status": "succeeded", "startedAt": 1788000000000u64,
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(dir.join(EVENTS_FILE), "").unwrap();
        std::fs::write(dir.join(BUILD_LOG_FILE), "done\n").unwrap();
    }

    #[tokio::test]
    async fn prefs_http_roundtrip_via_get_and_put() {
        let srv = spawn_test_server().await;
        let (status, body) = get_json(&srv, "/api/prefs").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["hiddenProjects"], serde_json::json!([]), "没隐藏过任何东西时必须是空数组不是 404: {body}");
        assert_eq!(body["hiddenCwds"], serde_json::json!([]));

        let resp = put_json(
            &srv,
            "/api/prefs",
            serde_json::json!({"hiddenProjects": ["demo"], "hiddenCwds": ["/tmp/x"]}),
            true,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK, "{:?}", resp.text().await);

        let (status, body) = get_json(&srv, "/api/prefs").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["hiddenProjects"], serde_json::json!(["demo"]));
        assert_eq!(body["hiddenCwds"], serde_json::json!(["/tmp/x"]));
    }

    /// `deny_unknown_fields`：字段名打错要报错，不能静默丢掉用户刚点的隐藏操作
    /// （同 `BuildRequest` 那条纪律）。
    #[tokio::test]
    async fn put_prefs_rejects_unknown_field_names() {
        let srv = spawn_test_server().await;
        let resp = put_json(&srv, "/api/prefs", serde_json::json!({"hiddenProjcts": ["demo"]}), true).await;
        assert!(!resp.status().is_success(), "打错字段名应该报错，不是静默忽略");
    }

    #[tokio::test]
    async fn put_prefs_requires_csrf() {
        let srv = spawn_test_server().await;
        for (site, custom) in [(None, None), (Some("same-origin"), None), (None, Some("1"))] {
            let mut req = reqwest::Client::new()
                .put(format!("{}/api/prefs", srv.base))
                .header("Host", "127.0.0.1")
                .header("Cookie", format!("{}={}", COOKIE_NAME, srv.token));
            if let Some(site) = site {
                req = req.header("Sec-Fetch-Site", site);
            }
            if let Some(custom) = custom {
                req = req.header("X-Forge-UI", custom);
            }
            let resp = req
                .json(&serde_json::json!({"hiddenProjects": [], "hiddenCwds": []}))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "缺凭据必须 403");
        }
        assert!(!srv.home.join("ui").join("prefs.json").exists(), "被拒的请求不该写出文件");
    }

    /// 端到端主链路：删除 → 从主列表消失、不再计入占用、出现在回收站 → 还原 → 一切复原。
    #[tokio::test]
    async fn delete_job_excludes_it_from_list_and_usage_then_restore_brings_it_back() {
        let srv = spawn_test_server().await;
        write_terminal_job(&srv.home, "job_done", &srv.home);

        let (_, before_jobs) = get_json(&srv, "/api/jobs").await;
        let ids_before: Vec<&str> =
            before_jobs["jobs"].as_array().unwrap().iter().filter_map(|j| j["id"].as_str()).collect();
        assert!(ids_before.contains(&"job_done"));
        let (_, usage_before) = get_json(&srv, "/api/history/usage").await;
        let job_count_before = usage_before["jobCount"].as_u64().unwrap();

        let resp = delete_request(&srv, "/api/jobs/job_done", true).await;
        assert_eq!(resp.status(), StatusCode::OK, "{:?}", resp.text().await);
        let trashed = srv.home.join("history").join(".trash").join("job_done");
        assert!(trashed.is_dir(), "应该被移进回收站");
        assert!(!srv.home.join("history").join("job_done").exists(), "原位置不该再有它");
        assert!(trashed.join("deleted_at").is_file(), "回收站条目要带删除时间");
        assert!(!trashed.join("was_pending").exists(), "它本来就不在 pending/ 下，不该有这个标记");

        let (_, after_jobs) = get_json(&srv, "/api/jobs").await;
        let ids_after: Vec<&str> =
            after_jobs["jobs"].as_array().unwrap().iter().filter_map(|j| j["id"].as_str()).collect();
        assert!(!ids_after.contains(&"job_done"), "删除后的记录不该再出现在主列表: {after_jobs}");

        let (_, usage_after) = get_json(&srv, "/api/history/usage").await;
        assert_eq!(
            usage_after["jobCount"].as_u64().unwrap(),
            job_count_before - 1,
            "占用统计不该把回收站算进去"
        );

        let (status, trash) = get_json(&srv, "/api/trash").await;
        assert_eq!(status, StatusCode::OK);
        let trash_ids: Vec<&str> = trash["items"].as_array().unwrap().iter().filter_map(|j| j["id"].as_str()).collect();
        assert!(trash_ids.contains(&"job_done"), "回收站列表要能看到它: {trash}");
        assert!(trash["bytes"].as_u64().unwrap() > 0, "回收站总占用应该 > 0: {trash}");

        let resp = post_json(&srv, "/api/jobs/job_done/restore", None).await;
        assert_eq!(resp.status(), StatusCode::OK, "{:?}", resp.text().await);
        assert!(srv.home.join("history").join("job_done").is_dir(), "应该还原回原位置");
        assert!(!trashed.exists(), "回收站里不该再留着它");

        let (_, restored_jobs) = get_json(&srv, "/api/jobs").await;
        let ids_restored: Vec<&str> =
            restored_jobs["jobs"].as_array().unwrap().iter().filter_map(|j| j["id"].as_str()).collect();
        assert!(ids_restored.contains(&"job_done"), "还原后应重新出现在主列表");
    }

    /// `history/pending/<runId>` 删除后要记住来源，还原时放回 `pending/` 下——不是随便放回
    /// `history/<id>` 顶层（那样看起来会像一条正常 promote 过的记录）。
    #[tokio::test]
    async fn delete_remembers_pending_origin_and_restore_returns_it_there() {
        let srv = spawn_test_server().await;
        let run_id = "run_failed_submit";
        let dir = srv.home.join("history").join("pending").join(run_id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(META_FILE),
            serde_json::json!({"runId": run_id, "status": "failed", "startedAt": 1788000000000u64}).to_string(),
        )
        .unwrap();
        std::fs::write(dir.join(EVENTS_FILE), "").unwrap();

        let resp = delete_request(&srv, &format!("/api/jobs/{run_id}"), true).await;
        assert_eq!(resp.status(), StatusCode::OK, "{:?}", resp.text().await);
        let trashed = srv.home.join("history").join(".trash").join(run_id);
        assert!(trashed.is_dir());
        assert!(trashed.join("was_pending").is_file(), "要记住它原本在 pending/ 下");

        let resp = post_json(&srv, &format!("/api/jobs/{run_id}/restore"), None).await;
        assert_eq!(resp.status(), StatusCode::OK, "{:?}", resp.text().await);
        assert!(
            srv.home.join("history").join("pending").join(run_id).is_dir(),
            "应该还原回 pending/ 下，不是 history/<id> 顶层"
        );
        assert!(!trashed.exists());
    }

    /// 进行中的记录不许删——单条删除路径的最后一道防线（前端理应已经把按钮禁用了）。
    #[tokio::test]
    async fn delete_running_job_is_rejected_with_409() {
        let srv = spawn_test_server().await; // 默认夹具 job_uitest 是 status:"running"
        let resp = delete_request(&srv, "/api/jobs/job_uitest", true).await;
        assert_eq!(resp.status(), StatusCode::CONFLICT, "{:?}", resp.text().await);
        assert!(srv.home.join("history").join("job_uitest").is_dir(), "拒绝时原目录必须原封不动");
        assert!(!srv.home.join("history").join(".trash").join("job_uitest").exists());
    }

    #[tokio::test]
    async fn delete_job_requires_csrf() {
        let srv = spawn_test_server().await;
        write_terminal_job(&srv.home, "job_done2", &srv.home);
        for (site, custom) in [(None, None), (Some("same-origin"), None), (None, Some("1"))] {
            let mut req = reqwest::Client::new()
                .delete(format!("{}/api/jobs/job_done2", srv.base))
                .header("Host", "127.0.0.1")
                .header("Cookie", format!("{}={}", COOKIE_NAME, srv.token));
            if let Some(site) = site {
                req = req.header("Sec-Fetch-Site", site);
            }
            if let Some(custom) = custom {
                req = req.header("X-Forge-UI", custom);
            }
            let resp = req.send().await.unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "缺凭据必须 403");
        }
        assert!(srv.home.join("history").join("job_done2").is_dir(), "被拒的删除不该生效");
    }

    /// 回收站不在 `resolve_job_dir` 的解析范围内，`restore` 单独走一遍 `safe_job_id`——
    /// 这条钉住它没有漏掉（与 `traversal_id_is_rejected_on_every_resolve_job_dir_endpoint`
    /// 同一形状，只是那条测的是 `resolve_job_dir`，这条测的是 `restore` 自己的校验）。
    #[tokio::test]
    async fn restore_rejects_traversal_and_missing_id() {
        let srv = spawn_test_server().await;
        for path in ["/api/jobs/%2e%2e%2fx/restore", "/api/jobs/does-not-exist/restore"] {
            let resp = post_json(&srv, path, None).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{path}");
        }
    }

    /// "清理日志正文"不该把回收站里的 build.log 也清掉——那些记录用户可能还想在撤销窗口内
    /// 完整还原，"清理"和"回收站"是两个独立意图。
    #[tokio::test]
    async fn history_cleanup_does_not_touch_trashed_build_logs() {
        let srv = spawn_test_server().await;
        write_terminal_job(&srv.home, "job_done3", &srv.home);
        let resp = delete_request(&srv, "/api/jobs/job_done3", true).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let trashed_dir = srv.home.join("history").join(".trash").join("job_done3");
        let trashed_log = trashed_dir.join(BUILD_LOG_FILE);
        assert!(trashed_log.is_file());
        // 把 meta.json 的 mtime 拨老，让"清理"的活跃判据不会误保护它（`history_dir_mtime`
        // 优先读 meta.json 的 mtime）——如果 `.trash` 跳过失效，这条 build.log 会被当成
        // "老记录"删掉正文。
        let month_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 86400);
        std::fs::File::options()
            .write(true)
            .open(trashed_dir.join(META_FILE))
            .unwrap()
            .set_modified(month_ago)
            .unwrap();

        let resp = post_json(&srv, "/api/history/cleanup", None).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(trashed_log.is_file(), "回收站里的 build.log 正文不该被「清理」删掉");
    }

    // ─────────────────────────────────────────────
    // 求助会话（design/36 §9.3 的四个端点）
    // ─────────────────────────────────────────────

    /// 带 cookie 的 GET（读端点）。
    async fn get_with_cookie(srv: &TestServer, path: &str) -> reqwest::Response {
        reqwest::Client::new()
            .get(format!("{}{path}", srv.base))
            .header("Host", "127.0.0.1")
            .header("Cookie", format!("{}={}", COOKIE_NAME, srv.token))
            .send()
            .await
            .unwrap()
    }

    /// 🔴 **写端点的两道同源闸**：发起求助会在那台机器上以用户身份执行任意命令，
    /// 缺了这道闸，任意网页都能借用户的浏览器开一场求助（§9.3 表里"同源双闸"那一列）。
    ///
    /// 这条与 `start_build` 的那条是**同一类**断言，但**不能靠"它已经测过了"省掉**：
    /// 两个 handler 各自写了一遍 `same_origin_write(&headers)`，删掉任何一处都不会有第二条
    /// 补位（§67：先 grep 全部调用点看它们一不一样——这里是"一样，但各自要各测一次"）。
    #[tokio::test]
    async fn debug_session_write_endpoints_require_the_same_origin_gate() {
        let srv = spawn_test_server().await;
        let client = reqwest::Client::new();

        // 只带 cookie、不带两道闸的头（浏览器的跨站简单请求就是这个形态）
        let resp = client
            .post(format!("{}/api/debug-sessions", srv.base))
            .header("Host", "127.0.0.1")
            .header("Cookie", format!("{}={}", COOKIE_NAME, srv.token))
            .json(&serde_json::json!({"cwd": srv.home, "ttlSeconds": 3600}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "发起求助缺了同源双闸仍然被放行");

        let resp = client
            .post(format!("{}/api/debug-sessions/current/end", srv.base))
            .header("Host", "127.0.0.1")
            .header("Cookie", format!("{}={}", COOKIE_NAME, srv.token))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "结束求助缺了同源双闸仍然被放行");
    }

    /// 没有会话时 `GET current` 是 **200 + `{session: null}`**，不是 404。
    ///
    /// 用 404 的话，前端得把"这台机器现在没有求助"（正常状态）与"这条路由不存在"
    /// （真的出错了）分开——而两者在 `fetch` 那一侧的形态完全一样（§㉞ 那一族）。
    #[tokio::test]
    async fn debug_session_current_is_null_not_404_when_there_is_none() {
        let srv = spawn_test_server().await;
        let resp = get_with_cookie(&srv, "/api/debug-sessions/current").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["session"], Value::Null);
        // 🔴 **没有会话时那两句风险提示也在**：发起前那一屏要显示它们，而它们只有
        // Rust 侧这一个真相源（`text::risk_lines`）。少了它们，前端就只能自己写一份
        // ——两份文案里漏掉一句（"不要发给主动来索要配对码的人"）不会有任何东西报错。
        let risks = body["riskLines"].as_array().expect("没有会话时也要给出风险提示");
        assert_eq!(risks.len(), 2, "两句风险提示缺一不可：{body}");
        assert!(
            risks.iter().any(|l| l.as_str().is_some_and(|s| s.contains("任意命令"))),
            "第一句要说清这串码的能力范围：{body}"
        );
        assert!(
            risks.iter().any(|l| l.as_str().is_some_and(|s| s.contains("私聊"))),
            "第二句要说清该怎么发：{body}"
        );
    }

    /// 结束一个不存在的会话 ⇒ 409 + 明确的码。
    ///
    /// **不能回 200**：界面上"我点了结束"与"当时根本没有会话"是两件事，回 200 会让
    /// 用户以为他结束掉了什么。这与 daemon 侧 IPC 的处置一致（`DebugSessionEnd` 也回 ok:false）。
    #[tokio::test]
    async fn end_debug_session_without_one_is_a_conflict_with_a_code() {
        let srv = spawn_test_server().await;
        let resp = post_json(&srv, "/api/debug-sessions/current/end", None).await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["ok"], false);
        assert_eq!(
            body["errorCode"], "DEBUG_SESSION_NOT_RUNNING",
            "要给出这一档的**名字**，否则前端只能显示一句通用错误：{body}"
        );
    }

    /// `cwd` 不在本机构建历史里 ⇒ **拒绝**（与 `POST /api/builds` 同一条规则）。
    ///
    /// 这条是四个端点里唯一"有副作用且作用在别人机器上"的入口，规则必须与发起构建一致：
    /// 只能从你真的构建过的工程里发起求助。
    #[tokio::test]
    async fn start_debug_session_rejects_cwd_that_never_built_here() {
        let srv = spawn_test_server().await;
        write_project_config(&srv.home, "");
        let elsewhere = srv.home.join("never-built");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let resp = post_json(
            &srv,
            "/api/debug-sessions",
            Some(serde_json::json!({"cwd": elsewhere, "ttlSeconds": 3600})),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["ok"], false);
    }

    /// 时长越界 ⇒ 报错，**不是静默截断**（§六）。
    ///
    /// 这条走的是"cwd 合法、时长不合法"的顺序：`sessions::start` 先判时长，所以这里在
    /// **发请求给 manager 之前**就回来了（单测因此不需要网络）。
    #[tokio::test]
    async fn start_debug_session_rejects_out_of_range_ttl_before_talking_to_manager() {
        let srv = spawn_test_server().await;
        write_project_config(&srv.home, "");
        write_terminal_job(&srv.home, "job_ds_ttl", &srv.home);
        for bad in [0u64, 60, 86_401] {
            let resp = post_json(
                &srv,
                "/api/debug-sessions",
                Some(serde_json::json!({"cwd": srv.home, "ttlSeconds": bad})),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::CONFLICT, "ttl={bad} 没有被拒绝");
            let body: Value = resp.json().await.unwrap();
            let message = body["error"].as_str().unwrap_or_default();
            assert!(
                message.contains("5 分钟") && message.contains("24 小时"),
                "越界的报错要说清范围（而不是静默截断）：{message}"
            );
        }
    }

    /// `Last-Event-ID` 的解析：`<代号>:<seq>`；形态不对时**退回当前会话的第 0 条**。
    ///
    /// 🔴 判据是"退回"而不是"当作 0 序号"：0 序号属于第一场会话，而当前可能是第三场
    /// ——按一个来路不明的数字裁剪事件，裁多了就是**静默丢事件**（界面从此不动）。
    #[test]
    fn last_event_id_parses_generation_and_falls_back_safely() {
        assert_eq!(parse_last_event_id(Some("3:17"), 3), (3, 17));
        assert_eq!(parse_last_event_id(Some("1:0"), 3), (1, 0));
        // 缺省 ⇒ 当前代号 + 0 序号（从这一场的头开始）
        assert_eq!(parse_last_event_id(None, 3), (3, 0));
        // 形态不对 ⇒ 退回"当前会话的第 0 条"，**不是** (0, 0)
        for bad in ["17", "", ":", "x:1", "1:y", "3:17:9"] {
            assert_eq!(
                parse_last_event_id(Some(bad), 3),
                (3, 0),
                "{bad:?} 的解析结果不能是按未知数字裁剪"
            );
        }
    }

    /// SSE 的 `id` 形如 `<代号>:<seq>`（同一条流上跨会话也不混）。
    #[test]
    fn sse_event_id_carries_the_generation() {
        let evt = crate::debug_session::host::SessionEvent::Notice {
            seq: 7,
            message: "hello".to_owned(),
        };
        let sse = event_to_sse(&evt, 2);
        // axum 的 `Event` 把 id 存在私有字段里，只能从它的 Debug 形态确认（`id` 是 Some(_)）。
        let debug = format!("{sse:?}");
        assert!(debug.contains("2:7"), "SSE id 里必须带会话代号：{debug}");
    }

    #[test]
    fn progress_sample_coalesces_callers_and_does_not_cache_errors() {
        let home = std::env::temp_dir().join(format!(
            "forge-progress-gate-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(home.join("history")).unwrap();
        let gate = std::sync::Arc::new(std::sync::Mutex::new(ProgressGate::default()));
        let mut threads = Vec::new();
        for _ in 0..8 {
            let gate = std::sync::Arc::clone(&gate);
            let home = home.clone();
            threads.push(std::thread::spawn(move || sample_progress(&gate, &home).unwrap()));
        }
        let first = threads.pop().unwrap().join().unwrap();
        for thread in threads {
            let (as_of, jobs) = thread.join().unwrap();
            assert_eq!(as_of, first.0, "同一窗口内 asOfMs 必须是同一次 collect");
            assert_eq!(jobs.len(), first.1.len());
        }
        assert_eq!(gate.lock().unwrap().scans, 1, "并发调用只能有一次扫描");
        std::thread::sleep(std::time::Duration::from_millis(PROGRESS_SAMPLE_MS + 80));
        let (later, _) = sample_progress(&gate, &home).unwrap();
        assert_ne!(later, first.0, "窗口过后必须重新采样");
        assert_eq!(gate.lock().unwrap().scans, 2);

        let broken = home.join("history/broken");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join("meta.json"), b"not-json").unwrap();
        std::fs::write(broken.join("progress.json"), b"{}").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(PROGRESS_SAMPLE_MS + 80));
        assert!(sample_progress(&gate, &home).is_err(), "损坏 meta 必须显式失败");
        assert!(
            gate.lock().unwrap().sample.as_ref().is_some_and(|sample| !sample_is_fresh(sample)),
            "错误不能刷新成可复用的成功采样"
        );
        let scans_after_error = gate.lock().unwrap().scans;
        assert!(sample_progress(&gate, &home).is_err());
        assert!(gate.lock().unwrap().scans > scans_after_error, "错误后下一拍要重试，不能吞成空成功");
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn progress_sample_reuses_by_completion_time_not_as_of() {
        let home = std::env::temp_dir().join(format!(
            "forge-progress-asof-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(home.join("history")).unwrap();
        let gate = std::sync::Arc::new(std::sync::Mutex::new(ProgressGate::default()));
        {
            let mut guard = gate.lock().unwrap();
            guard.scans = 4;
            guard.sample = Some(ProgressSample {
                as_of_ms: 1,
                completed_at_ms: now_ms(),
                jobs: vec![],
            });
        }
        let (as_of, jobs) = sample_progress(&gate, &home).unwrap();
        assert_eq!(as_of, 1, "复用帧的 asOfMs 必须是那次 collect 的 view 时刻");
        assert!(jobs.is_empty());
        assert_eq!(
            gate.lock().unwrap().scans,
            4,
            "慢扫描刚结束时，asOf 虽旧，完成时刻仍在窗内，排队者不能再扫"
        );
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[tokio::test]
    async fn dropped_progress_request_does_not_start_a_second_scan() {
        let home = std::env::temp_dir().join(format!(
            "forge-progress-drop-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(home.join("history")).unwrap();
        let pause = ScanPause::new();
        let gate = std::sync::Arc::new(std::sync::Mutex::new(ProgressGate {
            pause: Some(std::sync::Arc::clone(&pause)),
            ..ProgressGate::default()
        }));
        let gate_scan = std::sync::Arc::clone(&gate);
        let home_scan = home.clone();
        let first = tokio::task::spawn_blocking(move || sample_progress(&gate_scan, &home_scan));
        assert!(pause.wait_entered(), "第一趟扫描应在 drop 前占住锁");
        // 请求 future 被 drop（超时、断连）。spawn_blocking 不会因此停，锁也不能提前放。
        drop(first);
        assert!(
            gate.try_lock().is_err(),
            "future 已 drop，底层 scan 仍占着锁"
        );
        let gate_wait = std::sync::Arc::clone(&gate);
        let home_wait = home.clone();
        let second = tokio::task::spawn_blocking(move || sample_progress(&gate_wait, &home_wait));
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert!(gate.try_lock().is_err(), "第二趟在第一趟结束前不能拿到锁去开扫");
        pause.release();
        let (as_of, _) = second.await.unwrap().unwrap();
        let guard = gate.lock().unwrap();
        assert_eq!(guard.scans, 1, "第一趟还在跑时不能启动第二趟；结束后排队者复用这一帧");
        assert_eq!(guard.sample.as_ref().unwrap().as_of_ms, as_of);
        drop(guard);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[tokio::test]
    async fn progress_real_sink_http_cookie_and_missing_snapshot_seam() {
        use crate::ide::events::*;
        use crate::ide::file_sink::{self, test_support};
        let srv = spawn_test_server().await;
        let base = srv.home.join("history");
        let guard = test_support::init_pending_in(&base, "run_seam");
        let (code, pending) = get_json(&srv, "/api/progress").await;
        assert_eq!(code, StatusCode::OK);
        let row = pending["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|j| j["runId"] == "run_seam")
            .unwrap();
        assert!(row["jobId"].is_null());
        assert!(row["status"].is_null());
        assert_eq!(row["stage"], "submit");
        test_support::current().write(&IdeEvent::SessionStarted(SessionStartedEvent {
            protocol_version: 2,
            client_version: "test".into(),
            cwd: "project".into(),
            command: vec!["echo".into()],
        }));
        file_sink::promote_to_job("job_seam").unwrap();
        test_support::current().write(&IdeEvent::Status(StatusEvent {
            job_id: "job_seam".into(),
            job_status: JobStatus::Succeeded,
            runner_phase: None,
            timestamp: 100,
            error_code: None,
        }));
        // 采样窗内会复用上一帧；过窗后必须看见 promote。
        tokio::time::sleep(std::time::Duration::from_millis(PROGRESS_SAMPLE_MS + 50)).await;
        let (_, body) = get_json(&srv, "/api/progress").await;
        let row = body["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|j| j["jobId"] == "job_seam")
            .unwrap();
        assert_eq!(row["lifecycle"], "observing");
        assert_eq!(row["stage"], "artifact");
        assert_eq!(row["steps"][4]["state"], "current");
        assert!(body["asOfMs"].as_u64().unwrap() > 0);
        assert_eq!(body["apiVersion"], 1);
        // 旧活跃记录缺投影不可被过滤掉，必须是显式 missing。
        assert!(
            body["jobs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|j| j["availability"] == "missing")
        );
        for cookie in [None, Some("forge_ui_token=wrong")] {
            let mut req = reqwest::Client::new()
                .get(format!("{}/api/progress", srv.base))
                .header("Host", "127.0.0.1");
            if let Some(cookie) = cookie {
                req = req.header("Cookie", cookie);
            }
            assert_eq!(req.send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
        }
        let unknown = reqwest::Client::new()
            .get(format!("{}/api/no-progress-endpoint", srv.base))
            .header("Cookie", format!("forge_ui_token={}", srv.token))
            .send()
            .await
            .unwrap();
        assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
        std::fs::write(base.join("job_seam/progress.json"), b"not-json").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(PROGRESS_SAMPLE_MS + 50)).await;
        let (_, broken) = get_json(&srv, "/api/progress").await;
        assert!(
            broken["jobs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|j| j["availability"] == "unreadable")
        );
        file_sink::finish_observation();
        drop(guard);
    }
}
