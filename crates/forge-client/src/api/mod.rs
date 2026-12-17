//! api 客户端库（docs/client/00「共享库层」）：`manager.rs`/`runner.rs` 是纯 HTTP 传输层，
//! **不做业务判断**——diff/tar 构造是 `sync/`（D 块）的事，命令面渲染是 `cli/`（C 块）的事，
//! 这里只负责"把一个已经构造好的请求发出去，把响应/错误分类好还给调用方"。
//!
//! 【错误分类的统一约定，跟 forge-runner 的 mgr/client.rs 是同一套判据】网络失败/5xx 是
//! "问不到确定答案"（`Err`，调用方应该退避重试）；4xx 是"对端给出了确定判断"（`Rejected`，
//! 原样带着 status/code/message，让调用方决定要不要重试、要不要透传给用户）——不在这一层
//! 收窄成固定几种 code，因为这层完全不知道调用方接下来要用这个 code 做什么判断，收窄了反而
//! 会丢信息（这条判断在 forge-runner 的 `SyncError`/`VerifyReservationOutcome` 上已经验证过，
//! 这里延续同一个结论，不是重新论证一遍）。

pub mod manager;
pub mod runner;

use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde::Deserialize;

pub use manager::ManagerClient;
pub use runner::HttpRunnerTransport;
pub use runner::RunnerClient;

/// 默认请求超时——跟 forge-runner 的 `mgr/client.rs::DEFAULT_REQUEST_TIMEOUT` 同一个理由：
/// reqwest 默认永不超时，一个建立了 TCP 连接但既不响应也不发 RST/FIN 的中间设备会让请求
/// 永久挂起。30 秒对交互式 CLI 命令是合理的等待上限——用户在终端盯着看，比后台服务能容忍
/// 的等待时间短得多，这跟 runner 出站客户端的 30 秒选值理由不同，但恰好是同一个数字。
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// 大文件传输（`git_bundle` / `full` 上传、产物下载）的单独超时——30s 对 7.6G 的 bundle
/// 不现实（docs 提到 acme-app 全量 bundle 实测 7.6G，30s 内传完不现实）。这类请求在调用点用
/// `RequestBuilder::timeout(LARGE_TRANSFER_TIMEOUT)` 覆盖掉 `new_http_client` 的默认 30s，
/// 而不是新建一个单独的长超时 `Client`（那样"哪个方法该用哪个 Client"会变成两处真相，
/// 且 `RunnerClient` 里小请求和大请求混在一起，拆 Client 反而比按请求覆盖更绕）。
pub const LARGE_TRANSFER_TIMEOUT: Duration = Duration::from_secs(3600);

/// 对端明确给出的判断（4xx，HTTP）或数据面错误（Iroh）——code/message 原样保留，不在这一层
/// 收窄。D 档 T18 起 `http_status` 是 `Option<u16>`：HTTP 拒绝有状态码、Iroh 数据面拒绝没有
/// HTTP status（只有 DataErrorCode），不能编造一个 409/422 假装来自 HTTP（13-03 §10）。
#[derive(Debug, Clone)]
pub struct Rejected {
    pub http_status: Option<u16>,
    pub code: Option<String>,
    pub message: String,
    /// Iroh 数据面错误会显式带 retryable；HTTP 4xx 一般不带（None = 不确定）。调用方据此决定
    /// 要不要退避重试，而不是按 status 猜。
    pub retryable: Option<bool>,
}

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 【2026-08-25，infra 真机实测 PreferIroh 降级路径发现】响应体为空（比如一个纯 404、
        // 没有 JSON error envelope）时，`classify_error_response` 把 `message` 落成空字符串
        // （不是 None）——旧版本无条件拼 `": {message}"`，会拼出 "HTTP 404 ?: " 这种带尾巴的
        // 空消息，在错误链里跟别的层拼起来变成刺眼的 " ?:"。部署期间要靠读这类错误链定位
        // 问题，输出干净直接影响能不能一眼看出真实原因，跳过空消息这一节。
        let prefix = match self.http_status {
            Some(status) => format!("HTTP {status} {}", self.code.as_deref().unwrap_or("?")),
            None => self.code.as_deref().unwrap_or("?").to_string(),
        };
        if self.message.is_empty() {
            write!(f, "{prefix}")
        } else {
            write!(f, "{prefix}: {}", self.message)
        }
    }
}

#[derive(Deserialize)]
struct ErrorEnvelope {
    code: Option<String>,
    error: Option<String>,
}

/// 统一的"解析响应"逻辑：2xx → 反序列化成 `T`；4xx → `Ok(Err(Rejected))`（这是一个确定
/// 答案，不是异常路径）；其它（网络失败已经在调用点被 `?` 挡住，这里只处理拿到了响应但
/// 状态码是 5xx 的情况）→ `Err`（瞬时，调用方退避重试）。
///
/// 返回类型是 `Result<Result<T, Rejected>>` 不是 `Result<T, ApiError>` 单一枚举——用两层
/// `Result` 而不是一个三态枚举，是因为调用方几乎总是想用 `?` 处理"请求本身失败了"（网络/
/// 5xx，通常是无法恢复的当次调用失败），但必须显式处理"对端给出了拒绝"（4xx，这是业务
/// 判断，不能被 `?` 悄悄传播掉）——两层 `Result` 让类型系统强制这个区分，一层 `?` 就能处理
/// 掉瞬时错误，`Rejected` 分支必须显式 match。
/// 【前向兼容净化：旧 client 遇到新错误码不能硬崩】2026-08-28 真机实测（v0.7.11 前夕，
/// QA 用 v0.7.6 旧 client 查询 `errorCode = WORKSPACE_NOT_WRITABLE` 的 job）：job.errorCode
/// 枚举是 typify 从 schema 生成的闭集，**服务端新增一个错误码、旧 client serde 解析当场
/// "unknown variant" 硬失败**——用户看到的是「响应体不符合协议」+ Infra(3)，而不是真实
/// 原因。而 wild client 我们控制不了（别人机器上的旧版本、CI 固化版本、插件市场未更新用户
/// 全都会撞）。所以解析前先走一遍本函数：把本版本不认识的 `errorCode` 字符串替换成
/// `null`（errorCode 字段在所有相关 schema 里都是 nullable，置 null 不会破坏后续类型化
/// 解析），并把原始字符串收集起来交给调用方打警告——**让用户至少看到那个词**，而不是
/// "协议错误"。
///
/// ⚠️ 【结构性留痕：前向兼容与后向兼容是两件事，我们此前只顾了一半】2026-08-28 在
/// manager 侧加的 `satisfies Record<ErrorCode, boolean>` 保证的是**后向兼容**（新消费方
/// 遇到旧值：新增错误码必须登记 retryable，否则新 client 编译失败）；**前向兼容**（旧
/// 消费方遇到新值）没有任何机制保证——本函数是给 `errorCode` 这一个字段补的前向兼容，
/// **其它枚举字段（status 等）仍有同样的洞**：状态机新增状态值时旧 client 一样会硬崩。
/// TODO：前向兼容应该在 schema 生成层统一解决（枚举默认带 unknown 兜底变体），而不是
/// 逐字段打补丁。
fn strip_unknown_error_codes(value: &mut serde_json::Value) -> Vec<String> {
    let mut unknown = Vec::new();
    strip_unknown_error_codes_inner(value, &mut unknown);
    unknown
}

fn strip_unknown_error_codes_inner(value: &mut serde_json::Value, unknown: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, item) in map.iter_mut() {
                if key == "errorCode" && item.is_string() {
                    // 用当前版本生成的枚举试解析（各模块的 errorCode 枚举都源自同一个
                    // zod jobErrorCode，变体集合一致，拿 JobSummary 的当代表即可）。
                    if serde_json::from_value::<
                        forge_proto::generated::job_summary::JobSummaryErrorCode,
                    >(item.clone())
                    .is_err()
                    {
                        if let Some(code) = item.as_str() {
                            unknown.push(code.to_string());
                        }
                        *item = serde_json::Value::Null;
                    }
                } else {
                    strip_unknown_error_codes_inner(item, unknown);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items.iter_mut() {
                strip_unknown_error_codes_inner(item, unknown);
            }
        }
        _ => {}
    }
}

pub(crate) async fn parse_json_success<T: for<'de> Deserialize<'de>>(resp: reqwest::Response) -> Result<T> {
    let bytes = resp.bytes().await.context("读取响应体失败")?;
    // 先净化再类型化解析：见 strip_unknown_error_codes 的文档注释。原始字节留给
    // 错误上下文（body=…），净化只改内存里的 Value。
    let mut value: serde_json::Value = serde_json::from_slice(&bytes)
        .with_context(|| format!("响应体不符合协议（body={}）", String::from_utf8_lossy(&bytes)))?;
    let unknown_codes = strip_unknown_error_codes(&mut value);
    if !unknown_codes.is_empty() {
        // 直接 eprintln 而不是 tracing：这是给盯着终端的用户看的（"为什么我的 job
        // 失败了"），必须出现在 stdout/stderr 上；tracing 只进 client.log，用户看不见。
        eprintln!(
            "⚠ 服务端返回了本版本 forge 不认识的错误码：{}（不影响其余字段；升级 forge 可获得其准确含义）",
            unknown_codes.join(", ")
        );
    }
    serde_json::from_value(value)
        .with_context(|| format!("响应体不符合协议（body={}）", String::from_utf8_lossy(&bytes)))
}

pub(crate) async fn parse_response<T: for<'de> Deserialize<'de>>(resp: reqwest::Response) -> Result<Result<T, Rejected>> {
    if resp.status().is_success() {
        return Ok(Ok(parse_json_success(resp).await?));
    }
    classify_error_response(resp).await.map(Err)
}

/// 非 2xx 响应的分类逻辑，从 `parse_response` 拆出来——`runner::download_artifact` 的成功
/// 响应体是文件字节流，不是 JSON，不能复用 `parse_response<T>` 整个函数（它的成功分支会
/// 尝试 `serde_json::from_slice`），但"4xx → 确定拒绝 / 5xx → 瞬时错误"这一半判断跟其它
/// 端点完全一样，两处共用，不重新写一份容易分叉的判断。
pub(crate) async fn classify_error_response(resp: reqwest::Response) -> Result<Rejected> {
    classify_error_response_with(resp, |status, _| status.is_client_error()).await
}

/// `classify_error_response` 的可定制版本：同时将 HTTP 状态码与可选结构化协议码 `code`
/// 传给调用方判据，使具体端点可以精确放行带协议码的 5xx 业务拒绝（如 `POST /v1/builds`
/// 的 `503 NO_RUNNER` / `RUNNER_TAG_UNSATISFIED`、`POST /v1/reports` 的 `507`/`503`），
/// 同时确保无结构化协议码的裸 502/503 反代故障仍然落入 `Err -> Infra(3)`。
pub(crate) async fn classify_error_response_with(
    resp: reqwest::Response,
    is_deterministic: impl Fn(reqwest::StatusCode, Option<&str>) -> bool,
) -> Result<Rejected> {
    let status = resp.status();
    let bytes = resp.bytes().await.context("读取响应体失败")?;
    let env: ErrorEnvelope = serde_json::from_slice(&bytes).unwrap_or(ErrorEnvelope { code: None, error: None });
    if is_deterministic(status, env.code.as_deref()) {
        Ok(Rejected {
            http_status: Some(status.as_u16()),
            code: env.code,
            message: env.error.unwrap_or_else(|| String::from_utf8_lossy(&bytes).to_string()),
            retryable: None,
        })
    } else {
        Err(anyhow!(
            "服务端返回 {status}（code={:?}，视为瞬时错误）: {}",
            env.code,
            env.error.unwrap_or_else(|| String::from_utf8_lossy(&bytes).to_string())
        ))
    }
}

pub(crate) fn new_http_client() -> reqwest::Client {
    reqwest::Client::builder().timeout(DEFAULT_REQUEST_TIMEOUT).build().expect("构建 reqwest Client 失败（只设置了 timeout，不应该失败）")
}

/// 同步链路的传输观测（用户直接提的需求，见 forge-runner 侧
/// `api/sync.rs::log_sync_transfer` 的文档注释——8-19 一次手动测速命令留下的孤儿 ssh
/// 进程烧了 3.2TB 上行流量，暴露出 forge 自己的 changeset/full/git-bundle 这几条同步端点
/// 完全没有真实的传输量/耗时观测）。client 侧和 runner 侧各记一份、字段命名对齐
/// （`kind`/`project`/`bytes`/`duration_ms`/`throughput_bytes_per_sec`），方便同一次同步
/// 拿 `project` 把两侧日志关联着看——但**不是同一条日志**：client 侧量的是"从发起请求到
/// 拿到响应"的端到端耗时（含网络往返），runner 侧量的是"进 handler 到应用完成"（不含
/// 网络传输到 runner 之前、以及响应传回 client 的那段）。两个数字通常接近但不严格相等，
/// 这是预期的，不是 bug——真要对账，两条日志都有 `project` 字段可以关联。
///
/// 只做到"事后能查"，不做实时监控/阈值告警（team-lead 明确的范围边界）。
pub(crate) fn log_sync_transfer(kind: &'static str, project: &str, bytes: u64, elapsed: Duration) {
    let duration_ms = elapsed.as_millis().max(1) as u64;
    let throughput_bytes_per_sec = (bytes as f64 * 1000.0 / duration_ms as f64) as u64;
    tracing::info!(kind, project, bytes, duration_ms, throughput_bytes_per_sec, "sync 传输完成（client 侧）");
}

/// `manager.rs`/`runner.rs` 测试共用的假服务器脚手架。**用真实 axum 路由起在
/// `127.0.0.1` 随机端口上，不是直接调 handler 函数或 mock `reqwest::Client`**——
/// 理由跟 forge-runner `mgr/client.rs` 测试用裸 TCP 起假 manager 是同一个：只有走完整
/// 网络栈才能测到 header 大小写、multipart 编解码、查询串拼接这些手写测试容易漏掉的
/// 细节。选 axum（而不是照抄 forge-runner 那套手写 HTTP/1.1 帧解析）是因为 A 块这里有
/// 十五个端点、其中一个还是 multipart——用路由框架按 method+path 分发，比每个测试重新
/// 手撸一遍"读 Content-Length、切 body"更不容易出错，且 axum 已经是本 workspace
/// （forge-runner）验证过的依赖，不是引入新东西。
#[cfg(test)]
mod tests {
    use super::*;

    /// 反证：消息非空时格式不变（跟改动前逐字一致），撤销这条 `Display` 实现的正常分支会
    /// 让这里失败。
    #[test]
    fn rejected_display_includes_message_when_non_empty() {
        let rejected = Rejected { http_status: Some(404), code: Some("NOT_FOUND".to_string()), message: "找不到这个 job".to_string(), retryable: None };
        assert_eq!(rejected.to_string(), "HTTP 404 NOT_FOUND: 找不到这个 job");
    }

    /// 【任务本体】infra 真机实测发现的问题：空响应体（没有 JSON error envelope）时
    /// `message` 落成空字符串，旧版本无条件拼 `": {}"`，会拼出带尾巴的 "HTTP 404 ?: "。
    /// 撤销 `is_empty()` 判断 → 这里的输出会带上多余的 ": "。
    #[test]
    fn rejected_display_skips_empty_message_segment() {
        let rejected = Rejected { http_status: Some(404), code: None, message: String::new(), retryable: None };
        assert_eq!(rejected.to_string(), "HTTP 404 ?", "空消息不该拼出多余的 \": \" 尾巴");
        assert!(!rejected.to_string().ends_with(':'), "不该有裸露的冒号结尾");
    }

    /// 没有 HTTP status（Iroh 数据面错误）+ 空消息的组合，同样不该有 ": " 尾巴。
    #[test]
    fn rejected_display_skips_empty_message_segment_without_http_status() {
        let rejected = Rejected { http_status: None, code: Some("SESSION_CLOSED".to_string()), message: String::new(), retryable: None };
        assert_eq!(rejected.to_string(), "SESSION_CLOSED");
    }

    /// 🔴 2026-08-28 真机缺陷回归（前向兼容）：服务端新增错误码、旧 client serde 硬崩
    /// （"unknown variant 'WORKSPACE_NOT_WRITABLE'"，被包装成"响应体不符合协议"+Infra(3)）。
    /// 这条测试喂一个**当前协议里不存在**的错误码——它防的是"未来再加错误码"这件事本身，
    /// 今天就能拦住下一次同样的事故。净化函数必须：收下原始字符串（供警告打印）、置 null
    /// （errorCode 可空，不破坏类型化解析）、已知码原样保留。
    #[test]
    fn strip_unknown_error_codes_nullifies_future_codes_and_keeps_known_ones() {
        let mut value = serde_json::json!({
            "status": "failed",
            "error": "workspace not writable",
            "errorCode": "SOME_FUTURE_CODE",
            "nested": {"errorCode": "ANOTHER_FUTURE_CODE", "note": "x"},
            "list": [{"errorCode": "EXECUTION_LOST"}, {"errorCode": "STILL_FUTURE"}]
        });
        let unknown = strip_unknown_error_codes(&mut value);
        let mut unknown_sorted = unknown.clone();
        unknown_sorted.sort();
        assert_eq!(unknown_sorted, vec!["ANOTHER_FUTURE_CODE".to_string(), "SOME_FUTURE_CODE".to_string(), "STILL_FUTURE".to_string()], "三个未知码都要被收下（顺序随 JSON 键序，不参与断言）——它们就是要打给用户看的原始字符串");
        assert_eq!(value["errorCode"], serde_json::Value::Null, "未知码置 null（errorCode 可空）");
        assert_eq!(value["nested"]["errorCode"], serde_json::Value::Null, "嵌套对象同样处理");
        assert_eq!(value["list"][1]["errorCode"], serde_json::Value::Null, "数组元素同样处理");
        assert_eq!(value["list"][0]["errorCode"], serde_json::json!("EXECUTION_LOST"), "已知码原样保留");
        assert_eq!(value["error"], serde_json::json!("workspace not writable"), "其余字段不动");
    }

    /// 已知码（含 2026-08-27 新增的 WORKSPACE_NOT_WRITABLE——旧 client 正是在它上面崩的）
    /// 不受净化影响。
    #[test]
    fn strip_unknown_error_codes_keeps_current_protocol_codes() {
        let mut value = serde_json::json!({"errorCode": "WORKSPACE_NOT_WRITABLE"});
        let unknown = strip_unknown_error_codes(&mut value);
        assert!(unknown.is_empty(), "当前协议内的码不该被净化");
        assert_eq!(value["errorCode"], serde_json::json!("WORKSPACE_NOT_WRITABLE"));
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use axum::Router;
    use tokio::net::TcpListener;

    pub(crate) async fn spawn(router: Router) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口失败");
        let addr = listener.local_addr().expect("读取本地地址失败");
        tokio::spawn(async move {
            axum::serve(listener, router).await.expect("axum::serve 异常退出");
        });
        format!("http://{addr}")
    }
}
