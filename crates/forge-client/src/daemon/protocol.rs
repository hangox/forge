//! IPC 线上格式（docs/client/02「IPC：unix domain socket + JSON Lines」）——
//! newline-delimited JSON，一行一个请求/响应，`{"ok":true,...}` / `{"ok":false,"error":"…"}`。
//!
//! **`Request` 只声明这次实现的五个变体**（`status`/`ensure-watch`/`sync-now`/`stop`/
//! `debug-state`）——不是遗漏，是这一片明确不做 `proxy-info`/job 生命周期那几个命令。`#[serde(tag
//! = "cmd", ...)]` 内部标签枚举的天然效果：daemon 收到一个这次没实现的 `cmd`（比如未来
//! 版本的 client 连上一个旧 daemon），反序列化会失败在"unknown variant"这个具体错误上，
//! `server::handle_connection` 把它转成结构化的 `{"ok":false,"error":"..."}` 响应——不是
//! panic，也不是被吞掉后静默不响应，调用方能看清楚"这个 daemon 版本不认识这个命令"。
//!
//! **响应侧不用同一套 tagged-enum 机制**：`ok` 是布尔不是字符串判别值，serde 的标签枚举
//! 机制要求判别值本身参与变体匹配，勉强套上去（比如把变体命名成 `"true"`/`"false"`）
//! 只会让代码更难读。改用"类型化的数据结构 + `ok_response()`/`err_response()` 两个函数把
//! `ok` 字段拼接进去"——数据本身仍然是强类型（`StatusResponse`/`DebugStateResponse` 等），
//! 只是拼接 `ok` 这一步用 `serde_json::Value` 手工做，跟文档给的线上格式完全对得上，又不用
//! 为了迁就一个协议惯例扭曲类型设计。

use serde::{Deserialize, Serialize};

use crate::sync::MaterializationReport;

/// 每条请求外层套一个 `v` 字段（docs「协议版本字段 `v:1` 预留在每条请求里，升级不兼容时
/// CLI 提示重启 daemon」）——这次单体二进制内 CLI 与 daemon 版本天然一致，用不到真的按
/// 版本分支处理，但请求里必须带上，不是等真的需要升级兼容时才临时加进协议里。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestEnvelope {
    pub v: u32,
    #[serde(flatten)]
    pub request: Request,
}

impl RequestEnvelope {
    pub fn new(request: Request) -> Self {
        Self { v: 1, request }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "kebab-case")]
pub enum Request {
    Status,
    /// CLI 构建前调用，纳入监听（幂等）——阶段4第三片起真正启动 `watch::WatchEngine`，
    /// 不再是接受调用但不做事的骨架。
    EnsureWatch { path: String },
    /// CLI 构建前调：把 `WatchEngine` 实时维护的本地 manifest 推平到指定 runner（阶段4
    /// 第四片，`daemon/server.rs::sync_now` 的文档注释有完整的序列说明）。**要求这个
    /// `path` 已经被 `ensure-watch` 过**——docs 的调用顺序假设 CLI 先 `ensure-watch` 再
    /// `sync-now`，这里严格照这个假设，没有对应的 `WatchEngine` 就是错误，不会悄悄替
    /// 调用方补一次 `ensure-watch`（那样会掩盖"调用方没按约定顺序调"这个真实问题）。
    SyncNow {
        path: String,
        #[serde(rename = "runnerId")]
        runner_id: String,
        #[serde(rename = "httpUrl")]
        http_url: String,
    },
    Stop,
    DebugState,
    /// 发起一次求助会话（design/36 §9.3）。
    ///
    /// ⚠️ **`cwd` 之外不带任何凭据**：manager 地址与 project token 由 daemon 从
    /// `<cwd>/.forge/config.toml` 读（`sessions::DebugSessions::start` 的注释写了为什么落点在
    /// daemon 而不是 CLI）。
    DebugSessionStart {
        cwd: String,
        /// 求助时长（秒）。§六：5 分钟 ~ 24 小时，默认 1 小时（`sessions::DEFAULT_TTL_SECONDS`），
        /// 越界**报错不截断**。
        #[serde(rename = "ttlSeconds")]
        ttl_seconds: u64,
        /// 求助方填的一句话"哪里不对"（§9.6）。**可选**，页面上是可选文本框、CLI 是
        /// `--symptom`。它只被塞进求助文本，不参与任何校验。
        ///
        /// 🔴 **`#[serde(default)]` 不能省**：这个字段是**后加的**，而滚动升级窗口里
        /// "新 daemon 收旧 CLI 的请求"是常态（daemon 是常驻进程，二进制换了它不会重启）。
        /// 少了它，旧 CLI 会撞 `missing field`——而且撞出来的提示**方向是反的**
        /// （`version_skew_hint` 会说"你的 daemon 比 CLI 旧"，而真相是 CLI 旧）。
        ///
        /// ⚠️ **反方向没有这层保护，而且它是静默的**：`Request` 没有 `deny_unknown_fields`
        /// ⇒ 旧 daemon 收到这个键会**忽略**，症状被丢掉且不报错。所以 CLI 侧要拿响应里的
        /// `help_text` **自检**（见 `cli/debug.rs` 的 `connect`）——那是这条链路上唯一会响的东西。
        #[serde(default)]
        symptom: Option<String>,
    },
    /// 拉当前会话的状态与 `sinceSeq` 之后的增量事件（design/36 §9.3）。
    ///
    /// **轮询式**（而不是流式）：CLI 只按行打印命令，而 `HostSession` 的事件本来就带单调
    /// `seq`——轮询一个已经存在的序号，比在这条 IPC 上再加一层长连接简单得多，也不会
    /// 因为"CLI 那条连接断了"影响会话（CLI 断开**不等于**求助结束）。
    DebugSessionStatus {
        #[serde(rename = "sinceSeq")]
        since_seq: u64,
    },
    /// 结束当前会话（design/36 §9.3）。**只置信号**，真正的收尾在会话循环里
    /// （`SessionHandle::request_stop` 的注释）。
    DebugSessionEnd,
}

/// 【阶段4第三片，如实分层】docs 示例给的字段是 `project`/`path`/`manifestVersion`/
/// `pendingEvents`/`preferredRunner`——这次只接 `WatchEngine` 真正接进 daemon，**没有**
/// `sync-now`/runner 绑定那套逻辑（下一片），`manifestVersion`（同步到 runner 的哪个版本）
/// `pendingEvents`（还有多少要推给 runner）`preferredRunner`（推给哪台 runner）三个字段
/// 没有任何真实数据来源——**这里干脆不出现这三个字段，不编一个 0/null 假装"有个值"**：
/// 一个恒为 0 的 `pendingEvents` 或者恒为 `null` 的 `preferredRunner` 看起来像是"这个功能
/// 做了但暂时没数据"，实际是"这个功能根本没做"，两者对调用方的误导程度不一样，宁可让
/// 字段整个不出现，逼着以后接 `sync-now` 的人主动去加，而不是留着一个看起来正常的假字段。
/// `entryCount`/`dirtyFullRescan` 是 `WatchEngine` 自己确实知道的东西（`manifest.entries.
/// len()`/`dirty_full_rescan` 的当前值），这次真实展示。这个类型同时给 `StatusResponse.
/// watching` 和 `DebugStateResponse.watches` 用——两处展示的是同一份底层状态,不用为了凑
/// docs 示例里 debug-state 那份更长的字段列表另起一个几乎一样的类型。
///
/// `watchDisabled`（deploy-runner 真实环境复测发现，这次加的）：目录数超过平台安全上限时
/// `WatchEngine::start()` 会降级成"不注册任何后台文件监听，但对 git 可用的工程放行"（见
/// `daemon::server::ensure_watch`）——**必须让这件事可观测**，不能让用户看到一个
/// `watching` 列表里有条目、`entryCount` 正常的工程，实际上收不到任何文件变化事件，还
/// 以为在正常工作。这跟"看起来在监听、实际静默失效"是同一类问题，只是这次是主动选择的
/// 降级，"降级过"这件事本身不能悄悄发生。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WatchingEntry {
    pub project: String,
    pub path: String,
    #[serde(rename = "entryCount")]
    pub entry_count: usize,
    #[serde(rename = "dirtyFullRescan")]
    pub dirty_full_rescan: bool,
    #[serde(rename = "watchDisabled")]
    pub watch_disabled: bool,
}

/// `sync-now` 的响应——docs「`{ok:true, manifestVersion, pushedFiles}`」。`pushedFiles`
/// 没有变化（`diff` 为空）时是 0，不是"没有这个字段"：跟别处"没有真实数据来源的字段就
/// 不出现"的原则不同，这里 0 本身就是一个真实、有意义的答案（"这次同步没有要推的文件"），
/// 不是伪装出来的占位值。
///
/// 【真实跑通时发现，已修】`pushedFiles` = `diff.total_changed()`（新增/修改 + 删除的
/// 条目数之和），**不是**只数新增/修改——第一版只数了 upserts，真实跑一遍"本地删掉一个
/// 文件再 sync-now"就看到响应报 `pushedFiles: 0`，但文件确实从 runner workspace 消失了：
/// 响应看起来像空操作，实际发生了一次真实的删除。"这次同步涉及了多少个条目"才是这个
/// 字段该回答的问题，不是"新增/修改了多少个"。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SyncNowResponse {
    #[serde(rename = "manifestVersion")]
    pub manifest_version: u64,
    #[serde(rename = "pushedFiles")]
    pub pushed_files: usize,
    /// 本次 sync-now 使用的有效源码计划报告；旧 daemon/client 对缺失字段按默认空报告兼容。
    #[serde(default)]
    pub materialization: MaterializationReport,
}

/// `status`/`debug-state` 两处都要展示 proxy 状态——这次代理本体还没实现（阶段5），
/// `enabled` **恒为 `false`**，不读 `GlobalConfig.proxy.enabled` 那个"用户配置的意图"字段：
/// 那个字段表达的是"用户希望代理启用"，不是"代理这一刻是不是真的在跑"，展示成 `true`
/// 会是一句谎——`port` 仍然给配置里的值，纯信息展示，不代表"这个端口现在有服务在监听"。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProxyStatus {
    pub enabled: bool,
    pub port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StatusResponse {
    pub watching: Vec<WatchingEntry>,
    pub proxy: ProxyStatus,
}

/// docs「调试与可观测」`debug-state` 响应形态——`watches` 这次是真实数据（阶段4第三片，
/// `WatchingEntry`，见其文档注释）；`jobs` 恒为空数组（job 生命周期 IPC 是后续片）；
/// `proxy.allowlist`/`proxy.grants` 同理（代理本体是阶段5）。
/// `debug-session-start` 的响应体（design/36 §9.3）。
///
/// `view` 直接复用 `debug_session::sessions::DebugSessionView`——**IPC 与网页端点用的是
/// 同一份类型**，因为它们是同一份事实的两条路（`daemon` 侧只有一个会话管理器）。
/// 两处各定义一份 DTO 的话，"网页有、CLI 没有"的字段会悄悄出现（§67）。
#[derive(Debug, Clone, Serialize)]
pub struct DebugSessionStartResponse {
    #[serde(flatten)]
    pub view: crate::debug_session::sessions::DebugSessionView,
    /// **这次是接上了已有的一场**（而不是新建）。CLI 据此打印"已接上"而不是再念一遍
    /// "已发起"——两者的下一步动作不同（一个是"看命令"，一个是"把码发出去"）。
    pub reused: bool,
}

/// `debug-session-status` 的响应体——就是 `sessions::DebugSessionStatusView` 本身。
/// 单独写一个 `pub use` 而不是再包一层：多一层只会多一处要同步的字段。
pub use crate::debug_session::sessions::DebugSessionStatusView;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DebugStateResponse {
    pub watches: Vec<WatchingEntry>,
    pub proxy: DebugProxyState,
    pub jobs: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DebugProxyState {
    pub enabled: bool,
    pub port: u16,
    pub allowlist: Vec<String>,
    pub grants: Vec<serde_json::Value>,
}

/// 把一个类型化的成功响应体拼接成线上格式 `{"ok":true, ...data 的字段}`——`data` 必须
/// 序列化成 JSON object（这批响应类型全部是 struct，天然满足），不是 object 会直接
/// `panic`：这是内部类型，序列化失败/不是 object 属于代码错误，不是运行时可以恢复的情况，
/// 用 `expect` 让它在测试/开发阶段立刻暴露，而不是线上悄悄发出一个不符合协议的响应。
pub fn ok_response<T: Serialize>(data: T) -> serde_json::Value {
    let value = serde_json::to_value(data).expect("响应体序列化失败（内部类型，序列化不应该失败）");
    let mut map = match value {
        serde_json::Value::Object(map) => map,
        other => panic!("ok_response 只接受序列化成 JSON object 的类型，实际是: {other:?}"),
    };
    map.insert("ok".to_string(), serde_json::Value::Bool(true));
    serde_json::Value::Object(map)
}

pub fn err_response(message: impl Into<String>) -> serde_json::Value {
    serde_json::json!({"ok": false, "error": message.into()})
}

/// daemon **读不懂一条请求**时的错误前缀。
///
/// ⚠️ **它是一段冻结的历史文本**：下面 [`version_skew_hint`] 要靠它认人，而"读不懂"这件事
/// 恰恰只发生在**旧 daemon** 上——那些进程里写的是当时那份字面量，改这里改不动它们。
/// ⇒ 这个常量的作用是把**今天这一侧的写法**收成一个定义点（新 daemon 继续用同一个前缀，
/// 判据不会自己漂），不是"改了它就同步了"。
pub const REQUEST_PARSE_FAILURE: &str = "请求解析失败";

/// 🔴 「本机正在跑的 daemon 比当前 CLI 旧」——把 daemon 那句 serde 原文翻成**能照着做**的话。
///
/// # 现场与为什么只能靠文本
///
/// CLI 升级了、而 daemon 还是**上一个版本的进程**（`forge daemon run`、或某次 `forge run`
/// 拉起来的那个；换了同名二进制不会让它重启）。新 CLI 发一条它不认识的请求 ⇒ 它回
/// `{"ok":false,"error":"请求解析失败: unknown variant …"}`，用户看到的是一句 serde 术语。
///
/// `RequestEnvelope` 的 `v` 字段本来就是为这件事留的（本文件 :22-24 的"升级不兼容时 CLI
/// 提示重启 daemon"）——**但那一半从来没实现过**（原注释自己写着"这次用不到真的按版本分支"）。
/// 今天真用到了，而 **`v` 在这一格帮不上忙**：它在**请求**里、是给 daemon 读的，
/// 而要救的恰恰是"daemon 读不懂"这一侧；**旧 daemon 只会回这一句人话** ⇒ 只能在 client 侧认它。
///
/// # 判据为什么是**两个**词
///
/// `请求解析失败` 只说明"daemon 读不了我发的东西"；`unknown variant` / `missing field` 才说明
/// 它**读懂了信封、只是不认识这条 cmd（或不知道新加的字段）**——那才是"它比我旧"。
/// 少了后一半，将来新 CLI 自己发出一条畸形 JSON 时，我们会把人送去重启一个**没问题**的
/// daemon（§㉞：下一步动作给错了比不给更贵）。
///
/// ⚠️ **措辞里带"多半"**：文本判据给不出保证，而"重启 daemon 也没用"那种情况下，
/// 用户至少能从附在末尾的**原话**看出这不是版本问题。
pub fn version_skew_hint(error: &str) -> Option<String> {
    if !error.contains(REQUEST_PARSE_FAILURE) {
        return None;
    }
    if !(error.contains("unknown variant") || error.contains("missing field")) {
        return None;
    }
    Some(format!(
        "本机正在跑的 forge daemon 不认识这条请求 —— 它多半比当前 CLI 旧（二进制换了，\
         但已经在跑的 daemon 进程不会跟着重启）。先执行 `forge daemon stop` 再重试：\
         下一条命令会自动拉起与当前 CLI 同版本的新 daemon。\n（daemon 原话：{error}）"
    ))
}

/// 在 `ok:false` 的响应上就地应用 [`version_skew_hint`]。
///
/// 🔴 **放在 `send_and_receive` 里做，而不是每个调用点各做一次**：这条 IPC 上有 N 个命令
/// （`status` / `debug connect` / `ui` / `daemon stop` …），而"下一条新命令忘了翻译"与
/// "翻译了"在用户那边长得一模一样——他要不是看到那句 serde 原文，就是没看到，**没有第三种
/// 迹象**。放在唯一的传输点上，新命令默认就有（§㊽：不靠人记得）。
///
/// 只改 `error` 字段：`ok` 与其余字段是 daemon 说的事实，一个都不动。
pub fn translate_version_skew(value: &mut serde_json::Value) {
    if value.get("ok").and_then(serde_json::Value::as_bool) != Some(false) {
        return;
    }
    let Some(original) = value
        .get("error")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
    else {
        return;
    };
    if let Some(translated) = version_skew_hint(&original) {
        value["error"] = serde_json::Value::String(translated);
    }
}

/// 给 daemon 的本地 IPC 错误响应附上已经完成的有效源码计划报告。只装饰 `ok:false`
/// 响应，不改变成功响应，也不进入 manager/schema/digest。
fn materialization_report_value(report: &MaterializationReport) -> serde_json::Value {
    match serde_json::to_value(report) {
        Ok(value) => value,
        Err(err) => serde_json::json!({
            "external_links": [],
            "unique_source_bytes": report.unique_source_bytes,
            "logical_expanded_bytes": report.logical_expanded_bytes,
            "paths_lossy": true,
            "serialization_error": format!("物化报告序列化失败，路径已省略: {err}"),
        }),
    }
}

pub fn attach_materialization_to_error_response(
    response: serde_json::Value,
    report: &MaterializationReport,
) -> serde_json::Value {
    let serde_json::Value::Object(mut map) = response else {
        return response;
    };
    if map.get("ok") == Some(&serde_json::Value::Bool(false)) {
        // 内层重规划/编码出口可能已经拿到比外层初始快照更新的报告；只在响应尚未带报告时
        // 补上当前快照，不能让外层统一装饰覆盖更准确的 partial report。
        map.entry("materialization".to_string())
            .or_insert_with(|| materialization_report_value(report));
    }
    serde_json::Value::Object(map)
}

pub fn err_response_with_materialization(
    message: impl Into<String>,
    report: &MaterializationReport,
) -> serde_json::Value {
    attach_materialization_to_error_response(err_response(message), report)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 🔴 **`symptom` 是后加的字段，两个滚动升级方向都必须能解析**（§9.6）。
    ///
    /// 少了 `#[serde(default)]`，**旧 CLI 发给新 daemon** 的请求会撞 `missing field symptom`
    /// ——而那条错误经 `version_skew_hint` 翻出来的话**方向是反的**：它会说"你的 daemon
    /// 比 CLI 旧"，而真相是 CLI 旧。daemon 是常驻进程、二进制换了它不会重启，所以这个方向
    /// 在升级窗口里是**常态**，不是边角。
    ///
    /// ⚠️ **反方向（旧 daemon 收新 CLI）这条测不了**，而且它是**静默**的：`Request` 没有
    /// `deny_unknown_fields` ⇒ 旧 daemon 直接忽略这个键、症状被丢掉且不报错。那道防线
    /// 在 CLI 侧（拿响应里的 `help_text` 自检），见 `cli/debug.rs` 的 `connect`。
    #[test]
    fn debug_session_start_的_symptom_可以缺省() {
        let old: Request =
            serde_json::from_str(r#"{"cmd":"debug-session-start","cwd":"/w","ttlSeconds":60}"#)
                .expect("旧 CLI 发来的请求必须能解析 —— 缺 serde(default) 就会在这里红");
        match old {
            Request::DebugSessionStart { symptom, .. } => assert!(symptom.is_none()),
            other => panic!("解析成了别的变体：{other:?}"),
        }

        let new: Request = serde_json::from_str(
            r#"{"cmd":"debug-session-start","cwd":"/w","ttlSeconds":60,"symptom":"卡住了"}"#,
        )
        .expect("新 CLI 的请求要能解析");
        match new {
            Request::DebugSessionStart { symptom, .. } => {
                assert_eq!(symptom.as_deref(), Some("卡住了"))
            }
            other => panic!("解析成了别的变体：{other:?}"),
        }
    }

    /// 请求侧 `v` 字段跟 `cmd` 判别字段必须能同时出现在同一个 JSON object 里（`#[serde
    /// (flatten)]` + 内部标签枚举组合）——这不是显然成立的事，两种 serde 机制叠在一起时
    /// 曾经在别的项目里踩过"flatten 打不进 tagged enum"的坑，这里直接序列化+反序列化
    /// 一次往返验证，不只是靠"类型能编译"就相信线上格式对。
    #[test]
    fn request_envelope_round_trips_with_v_and_cmd_as_sibling_fields() {
        let envelope = RequestEnvelope::new(Request::EnsureWatch { path: "/tmp/proj".to_string() });
        let json = serde_json::to_value(&envelope).expect("序列化不应失败");
        assert_eq!(json["v"], 1);
        assert_eq!(json["cmd"], "ensure-watch");
        assert_eq!(json["path"], "/tmp/proj");

        let raw = r#"{"v":1,"cmd":"status"}"#;
        let parsed: RequestEnvelope = serde_json::from_str(raw).expect("反序列化不应失败");
        assert_eq!(parsed.v, 1);
        assert!(matches!(parsed.request, Request::Status));
    }

    #[test]
    fn unknown_cmd_fails_to_deserialize_instead_of_being_silently_accepted() {
        // `sync-now` 阶段4第四片起已经实现——换成 `proxy-info`（阶段5代理才会接的命令）
        // 继续验证这条性质。
        let raw = r#"{"v":1,"cmd":"proxy-info"}"#;
        let result: Result<RequestEnvelope, _> = serde_json::from_str(raw);
        assert!(result.is_err(), "这一片没实现 proxy-info，反序列化应该失败，不能被悄悄当成别的命令接受");
    }

    /// 🔴 **真·旧 daemon 的原话**——2026-09-16 在本机抓的，不是手打的。
    ///
    /// 来源：本机装着 `~/.local/bin/forge` **0.18.1**（起于当天 13:00 的 daemon 进程），
    /// 而我们这边的新 CLI 已经会发 `debug-session-start`。抓法有两条，都留下：
    /// ```
    /// # ① 直接问它（只读命令，零副作用）：
    /// printf '{"v":1,"cmd":"debug-session-status","sinceSeq":0}\n' | nc -U ~/.forge/daemon.sock
    /// # ② 让新 CLI 真的撞上去：
    /// cd <一个带 .forge/config.toml 的目录> && <新 CLI> debug connect
    /// ```
    ///
    /// ⚠️ **这是一段冻结的样本，别"顺手更新"它**：它的价值恰恰在于它来自一个**我们改不动的**
    /// 进程——`version_skew_hint` 要认的就是它。等本机 daemon 也换成新版之后，这条**仍然要留**，
    /// 否则"老 daemon 的原话长什么样"又会变成一句印象（§80：一条没有出处的实测比留白更危险）。
    ///
    /// 它同时钉住另一件事：老 daemon 认识的命令是这五个
    /// （`status` / `ensure-watch` / `sync-now` / `stop` / `debug-state`），
    /// **三个 `debug-session-*` 一个都不认识**——这正是这次升级窗口的真实形态。
    #[test]
    fn 真_旧_daemon_的原话能被认出来() {
        let raw_from_daemon = "请求解析失败: unknown variant `debug-session-start`, expected one of `status`, `ensure-watch`, `sync-now`, `stop`, `debug-state` at line 1 column 89";
        let hint = version_skew_hint(raw_from_daemon)
            .expect("真机抓到的原话必须被认出来 —— 认不出，用户就还是看到 serde 术语");
        assert!(hint.contains("forge daemon stop"));
        assert!(hint.contains(raw_from_daemon), "原话要被完整带上，不能被截断或改写");
        // 另一条（`debug-session-status`）是同一个进程、同一条路径产生的，形态一致
        assert!(
            version_skew_hint("请求解析失败: unknown variant `debug-session-status`, expected one of `status`, `ensure-watch`, `sync-now`, `stop`, `debug-state` at line 1 column 49")
                .is_some(),
            "同一个 daemon 对另一条新命令的原话也应被认出来"
        );
    }

    /// ⚠️ **输入是从真的 serde 错误现算出来的，不是手打一份文案**——判据（`unknown variant`
    /// / `missing field`）挂在**真实错误串**上，哪天 serde 或本文件的措辞变了，这条会红。
    /// 手打的那份做不到这件事：它只会一直绿，而线上那句已经变了（§113 同族）。
    ///
    /// 用 `proxy-info` 而不是 `debug-session-start`：前者是"这一片还没实现"的既有样本，
    /// 后者已经是**已实现的命令**，构造不出"旧 daemon 不认识它"这个输入。
    fn 旧_daemon_的解析失败原文() -> String {
        let err = serde_json::from_str::<RequestEnvelope>(r#"{"v":1,"cmd":"proxy-info"}"#)
            .expect_err("未实现的命令必须反序列化失败");
        format!("{REQUEST_PARSE_FAILURE}: {err}")
    }

    /// 🔴 「daemon 比 CLI 旧」要被认出来，并且给出**下一步动作**（`forge daemon stop`）。
    ///
    /// mutation 自检：把 `version_skew_hint` 改成恒 `None`，这条红；改成恒 `Some`，
    /// 下面两条负对照红（§㊸ 附则：两个方向都要有承重的断言）。
    #[test]
    fn 旧_daemon_读不懂请求时要说清下一步() {
        let raw = 旧_daemon_的解析失败原文();
        let hint = version_skew_hint(&raw).expect("这条必须被认出来，否则用户看到的是 serde 术语");
        // 下一步动作要**可照做**，且不能省掉"重启是安全的"这半（否则用户不敢停）
        assert!(hint.contains("forge daemon stop"), "没给出下一步动作：{hint}");
        assert!(hint.contains("自动拉起"), "没说清停掉之后会怎样：{hint}");
        // 原话要带上——文本判据给不出保证，用户需要能看到它自己判断
        assert!(hint.contains("unknown variant"), "原话被丢掉了：{hint}");
        // 不能把话说死
        assert!(hint.contains("多半"), "文本判据给不出保证，措辞不能是断言：{hint}");
    }

    /// 负对照一：**普通的 daemon 业务错误**不能被翻译（否则用户被送去重启一个没问题的 daemon）。
    #[test]
    fn 普通业务错误不会被当成版本偏斜() {
        for ordinary in [
            "当前没有进行中的求助会话",
            "daemon 启动目录不在已配置 token 的 forge 工程内",
            "请求解析失败之外的一句话",
        ] {
            assert!(version_skew_hint(ordinary).is_none(), "{ordinary} 被误判成版本偏斜");
        }
    }

    /// 负对照二：**解析失败、但不是我"读不懂新命令"那种** —— 畸形 JSON 同样报"请求解析失败"，
    /// 而下一步动作完全不同（那是发送侧写坏了，重启 daemon 没用）。
    #[test]
    fn 畸形_json_的解析失败不算版本偏斜() {
        let err = serde_json::from_str::<RequestEnvelope>(r#"{"v":1,"#)
            .expect_err("畸形 JSON 必须反序列化失败");
        let raw = format!("{REQUEST_PARSE_FAILURE}: {err}");
        assert!(
            raw.contains("EOF") || raw.contains("expected"),
            "这条负对照的前提变了（serde 的措辞变了？），先看这条：{raw}"
        );
        assert!(version_skew_hint(&raw).is_none(), "畸形 JSON 被误判成 daemon 太旧：{raw}");
    }

    /// `translate_version_skew` 只该动 `ok:false` 那条响应的 `error` 字段。
    #[test]
    fn 翻译只动失败响应的_error_字段() {
        // ① 成功响应：一个字节都不动
        let mut ok = serde_json::json!({"ok": true, "watches": [], "note": "请求解析失败: unknown variant x"});
        let before = ok.clone();
        translate_version_skew(&mut ok);
        assert_eq!(ok, before, "成功响应不能被动");

        // ② 失败响应：error 被翻译，ok 仍是 false，其它字段原样
        let mut failed = serde_json::json!({"ok": false, "error": 旧_daemon_的解析失败原文(), "materialization": {"a": 1}});
        translate_version_skew(&mut failed);
        assert_eq!(failed["ok"], serde_json::Value::Bool(false), "ok 不能被改");
        assert_eq!(failed["materialization"]["a"], 1, "error 之外的字段不能被改");
        assert!(failed["error"].as_str().unwrap().contains("forge daemon stop"), "{failed}");

        // ③ 不是那一类的失败响应：原样
        let mut other = serde_json::json!({"ok": false, "error": "当前没有进行中的求助会话"});
        let before = other.clone();
        translate_version_skew(&mut other);
        assert_eq!(other, before, "普通业务错误不能被翻译");

        // ④ 形状不对的响应（没有 error 字段 / ok 不是 bool）：不 panic、不动
        for mut weird in [serde_json::json!({"ok": false}), serde_json::json!({"error": "x"})] {
            let before = weird.clone();
            translate_version_skew(&mut weird);
            assert_eq!(weird, before);
        }
    }

    #[test]
    fn sync_now_envelope_round_trips_with_runner_id_and_http_url() {
        let envelope = RequestEnvelope::new(Request::SyncNow { path: "/tmp/proj".to_string(), runner_id: "run_x".to_string(), http_url: "http://127.0.0.1:7979".to_string() });
        let json = serde_json::to_value(&envelope).expect("序列化不应失败");
        assert_eq!(json["cmd"], "sync-now");
        assert_eq!(json["path"], "/tmp/proj");
        assert_eq!(json["runnerId"], "run_x");
        assert_eq!(json["httpUrl"], "http://127.0.0.1:7979");

        let raw = r#"{"v":1,"cmd":"sync-now","path":"/tmp/proj","runnerId":"run_x","httpUrl":"http://127.0.0.1:7979"}"#;
        let parsed: RequestEnvelope = serde_json::from_str(raw).expect("反序列化不应失败");
        match parsed.request {
            Request::SyncNow { path, runner_id, http_url } => {
                assert_eq!(path, "/tmp/proj");
                assert_eq!(runner_id, "run_x");
                assert_eq!(http_url, "http://127.0.0.1:7979");
            }
            other => panic!("应该解析成 SyncNow: {other:?}"),
        }
    }

    #[test]
    fn ok_response_flattens_data_fields_alongside_ok_true() {
        let value = ok_response(StatusResponse::default());
        assert_eq!(value["ok"], true);
        assert!(value["watching"].is_array());
        assert_eq!(value["watching"].as_array().unwrap().len(), 0);
        assert_eq!(value["proxy"]["enabled"], false);
    }

    #[test]
    fn err_response_carries_ok_false_and_message() {
        let value = err_response("boom");
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"], "boom");
    }

    #[test]
    fn error_response_can_carry_materialization_report_without_changing_success_shape() {
        let report = MaterializationReport { logical_expanded_bytes: 10, ..Default::default() };
        let value = err_response_with_materialization("PATH_ESCAPE", &report);
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"], "PATH_ESCAPE");
        assert_eq!(value["materialization"]["logical_expanded_bytes"], 10);

        let success = attach_materialization_to_error_response(ok_response(StatusResponse::default()), &report);
        assert!(success.get("materialization").is_none(), "成功响应不能被错误报告字段污染");

        let newer = MaterializationReport { logical_expanded_bytes: 20, ..Default::default() };
        let nested = err_response_with_materialization("newer", &newer);
        let preserved = attach_materialization_to_error_response(nested, &report);
        assert_eq!(preserved["error"], "newer");
        assert_eq!(preserved["materialization"]["logical_expanded_bytes"], 20, "外层装饰不能覆盖内层更新的报告");
    }

    #[cfg(unix)]
    #[test]
    fn materialization_report_serializes_non_utf8_paths_lossily_without_panicking() {
        use std::os::unix::ffi::OsStringExt;

        let link_target = std::path::PathBuf::from(std::ffi::OsString::from_vec(vec![b'd', 0xff, b'p']));
        let resolved_source = std::path::PathBuf::from(std::ffi::OsString::from_vec(vec![b's', b'r', b'c', 0xfe]));
        let report = MaterializationReport {
            external_links: vec![crate::sync::manifest::MaterializedLinkReport {
                logical_path: "dep-link".to_string(),
                link_target,
                resolved_source,
                output_files: 1,
                logical_bytes: 1,
                unique_source_bytes: 1,
                outcome: "failed".to_string(),
                error: Some("目标不可读".to_string()),
            }],
            unique_source_bytes: 1,
            logical_expanded_bytes: 1,
        };

        let response = err_response_with_materialization("PATH_ESCAPE", &report);
        assert_eq!(response["ok"], false);
        assert_eq!(response["materialization"]["paths_lossy"], true);
        assert_eq!(response["materialization"]["external_links"][0]["path_lossy"], true);
        assert!(response["materialization"]["external_links"][0]["link_target"]
            .as_str()
            .expect("有损 target 应仍是可读字符串")
            .contains('\u{fffd}'));
        assert!(response["materialization"]["external_links"][0]["resolved_source"]
            .as_str()
            .expect("有损 source 应仍是可读字符串")
            .contains('\u{fffd}'));

        let success = ok_response(SyncNowResponse {
            manifest_version: 1,
            pushed_files: 1,
            materialization: report,
        });
        assert_eq!(success["ok"], true);
        assert_eq!(success["materialization"]["paths_lossy"], true, "成功响应也不能因合法路径而 panic");
    }
}
