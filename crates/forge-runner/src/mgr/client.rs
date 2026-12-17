//! 出站：与 manager 的通信（docs/runner/02-API设计.md「出站与 manager 的通信」）。
//! 全部 reqwest，`Authorization: Bearer <runner_token>`（注册除外，用 bootstrap key）。
//!
//! 退避策略统一：1s 起，×2，封顶 60s，成功即复位——`Backoff` 是这条策略唯一的实现处，
//! 心跳循环、领活循环、result 上报各自持有一个独立实例（"领活断了不影响心跳"，02 篇）。
//!
//! 【关于 typify 生成的 newtype】forge-proto 生成的 `XxxId(String)` 都是元组字段私有的
//! newtype（typify 的一贯风格），本 crate 拿不到内部字符串，只能走 `str::parse()` /
//! `TryFrom` 这条通过校验的路——本文件所有 `.parse()?` 都是因为这个，不是可以省略的样板。

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use base64::Engine as _;
use forge_proto::control_protocol::{
    CONTROL_PROTOCOL_DIGEST, CONTROL_PROTOCOL_MIN_PEER_REVISION,
    CONTROL_PROTOCOL_REVISION, MANAGER_DIGEST_HEADER, MANAGER_MIN_PEER_REVISION_HEADER,
    MANAGER_NATIVE_DIGEST_HEADER, MANAGER_NATIVE_MIN_PEER_REVISION_HEADER,
    MANAGER_NATIVE_REVISION_HEADER, MANAGER_REVISION_HEADER, NATIVE_CONTROL_PROTOCOL_DIGEST,
    NATIVE_CONTROL_PROTOCOL_MIN_PEER_REVISION, NATIVE_CONTROL_PROTOCOL_REVISION,
    RUNNER_CAPABILITIES_HEADER, RUNNER_CAPABILITY_DIGESTS_HEADER, RUNNER_DIGEST_HEADER,
    RUNNER_MIN_PEER_REVISION_HEADER, RUNNER_NATIVE_DIGEST_HEADER,
    RUNNER_NATIVE_MIN_PEER_REVISION_HEADER, RUNNER_NATIVE_REVISION_HEADER,
    RUNNER_REVISION_HEADER, RUNNER_TUNNEL_WIRE_VERSION_HEADER, TUNNEL_WIRE_VERSION,
    optional_capability_digest,
};
use forge_proto::generated::{
    auth_verify_request::{AuthVerifyRequest, AuthVerifyRequestToken},
    auth_verify_response::AuthVerifyResponse,
    bind_network_endpoint_request::BindNetworkEndpointRequest,
    bind_network_endpoint_response::BindNetworkEndpointResponse,
    endpoint_descriptor::EndpointDescriptor,
    heartbeat_request::{
        HeartbeatRequest, HeartbeatRequestActiveJobsItem,
        HeartbeatRequestActiveJobsItemExecutionId, HeartbeatRequestActiveJobsItemJobId,
    },
    heartbeat_response::HeartbeatResponse,
    job_spec::JobSpec,
    native_heartbeat_request::NativeHeartbeatRequest,
    native_heartbeat_response::NativeHeartbeatResponse,
    native_jobs_next_response::NativeJobsNextResponse,
    network_challenge_response::NetworkChallengeResponse,
    network_parameters_response::NetworkParametersResponse,
    post_job_result_request::{
        PostJobResultRequest, PostJobResultRequestExecutionId, PostJobResultRequestStatus,
    },
    post_job_result_response::PostJobResultResponse,
    post_job_status_request::{
        PostJobStatusRequest, PostJobStatusRequestExecutionId, PostJobStatusRequestStatus,
    },
    post_job_status_response::PostJobStatusResponse,
    post_native_job_result_request::{
        PostNativeJobResultRequest, PostNativeJobResultRequestExecutionId,
        PostNativeJobResultRequestFactsHash, PostNativeJobResultRequestManifest,
        PostNativeJobResultRequestStatus,
    },
    post_native_job_result_response::PostNativeJobResultResponse,
    post_native_job_status_request::{
        PostNativeJobStatusRequest, PostNativeJobStatusRequestExecutionId,
        PostNativeJobStatusRequestFactsHash,
    },
    post_native_job_status_response::PostNativeJobStatusResponse,
    register_runner_request::RegisterRunnerRequest,
    register_runner_response::RegisterRunnerResponse,
    runner_shutting_down_request::{RunnerShuttingDownRequest, RunnerShuttingDownRequestReason},
    runner_shutting_down_response::RunnerShuttingDownResponse,
    telemetry_plan_response::TelemetryPlanResponse,
    telemetry_samples_request::{
        TelemetrySamplesRequest, TelemetrySamplesRequestCollectionRevision,
        TelemetrySamplesRequestCollectorsKey, TelemetrySamplesRequestSamplesItem,
        TelemetrySamplesRequestSamplesItemAggregation,
        TelemetrySamplesRequestSamplesItemCollectorEpoch,
        TelemetrySamplesRequestSamplesItemDefinitionId,
        TelemetrySamplesRequestSamplesItemErrorCode,
        TelemetrySamplesRequestSamplesItemInstanceId, TelemetrySamplesRequestSamplesItemScope,
        TelemetrySamplesRequestSamplesItemStatus,
    },
    telemetry_samples_response::TelemetrySamplesResponse,
    report_workspace_request::{
        ReportWorkspaceRequest, ReportWorkspaceRequestProjectId, ReportWorkspaceRequestProject,
        ReportWorkspaceRequestWorkspaceTag,
        ReportWorkspaceRequestSyncRulesHash,
    },
    verify_reservation_request::VerifyReservationRequest,
    verify_reservation_response::VerifyReservationResponse,
};
use reqwest::header::{HeaderMap, HeaderValue};
use reqwest::{Client, StatusCode};
use serde::de::DeserializeOwned;

/// 【reviewer 审计发现的真缺口】除了长轮询（`poll_next_job` 显式按 `wait_secs+10` 单独设置），
/// `register`/`heartbeat`/`report_status`/`report_result` 这四个短请求原来用的是裸
/// `Client::new()`——reqwest 不设置就是"永不超时"。一个建立了 TCP 连接、但既不响应也不发
/// RST/FIN 的中间设备（这类环境里最常见的是被墙/被丢弃的连接，不一定是代码 bug）就能让这几处
/// `.send().await` 永久挂起，且没有任何日志——跟本次排查的"runner 静默"是同一类症状，
/// 只是触发面不同。这里在 `Client::builder()` 上设一个统一默认超时；per-request 的
/// `.timeout(...)`（`poll_next_job`）会覆盖它，两者不冲突。
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// #112：本 runner 二进制**实际实现**的 per-job 能力子集——不是 `CONTROL_CAPABILITIES`
/// 整个注册表。将来注册表新增「本 runner 不实现」的能力时，只在这里增删，不照抄注册表、
/// 也不碰 manager 侧。
///
/// 🔴 **这个子集现在只是"编译期恒在"的那部分**。`job.execution-plan.v1`（多步 task 计划执行）
/// **不在**这里——它取决于**运行期**的两个条件，只能由 `main.rs` 在启动自检之后用
/// [`ManagerClient::new_with_capabilities`] 追加（32 号 §七）：
///   ① 当前执行器是 Docker（计划路径绑死在 Engine API 上，host/native 不支持）；
///   ② `forge-pause` 找得到、装得上，且 D2 启动自检（真起一个 pause 作 PID1 的容器）通过。
/// ②失败**不是**致命错误——单发路径照常可用，只是不宣称这个能力（能力门禁在 manager 侧，
/// 不宣称 = 不会被派计划 job）。把它写成常量就等于"不管自检过没过都宣称"，那比不宣称更糟
/// （job 会被派来，然后在 run_one 里被拒）。
const RUNNER_CAPABILITIES: &[&str] = &["job.relay.client.v1"];

/// D 档 T05：本 runner **实际实现**的 optional capability 子集（名字）。`iroh-data-v1` 表示
/// 实现了 Iroh 数据面。名字进 `RUNNER_CAPABILITIES_HEADER`（与 per-job 合并），digest 进
/// `RUNNER_CAPABILITY_DIGESTS_HEADER`（见下方 `with_timeout`）。
///
/// ⚠️ T05 阶段没有 iroh.mode 配置（那是 T12），所以这里**暂时无条件声明** iroh-data-v1；T12
/// 把「编译含 Iroh feature 且 mode != disabled 才声明」接上后，这里要改成按 config 决定是否
/// 纳入（13-04 §6.1：Manager 判断的是此实例能否实际提供服务，不是 binary 理论能力）。
///
/// 🔴 **`runner-telemetry-v1` 在 T4 阶段刻意不声明**（T2 时代既有先例：「声明未实现的能力
/// 比不声明更糟」——T4 只采集、不上报，若此时就声明，等于对外宣称一个还没完工的能力）。
/// **T5 接上 POST /samples 之后才加**：`GET /me/telemetry/plan` 是 runner 主动拉的，
/// 不需要 manager 先知道 runner 支持什么就能跑（team-lead 2026-09-10 补的机制性理由）；
/// 但 POST 上报是 manager 被动接收，声明这个 capability 让 manager 能在 runner 元数据上
/// 看到"这台支持遥测"，为将来（T7+）按 capability 过滤展示铺路。
const RUNNER_OPTIONAL_CAPABILITIES: &[&str] =
    &["iroh-data-v1", "runner-telemetry-v1", "runner-lifecycle-v1"];

/// 本次要向 manager 声明的能力名（逗号分隔，进 `RUNNER_CAPABILITIES_HEADER`）：
/// 编译期恒在的 `RUNNER_CAPABILITIES` + 运行期判定的 `additional` + optional 那部分。
///
/// 拆成独立函数只为一件事：让"运行期追加的能力**真的进了**这个列表"能被单测直接验证，
/// 不必为它再搭一套假 manager。**顺序是被测试钉住的**（optional 排在最后），
/// 因为旧的那条 header 断言写的是 `job.relay.client.v1,iroh-data-v1` 这个字面量。
fn declared_capabilities(additional: &[&'static str]) -> String {
    RUNNER_CAPABILITIES
        .iter()
        .chain(additional.iter())
        .chain(RUNNER_OPTIONAL_CAPABILITIES.iter())
        .copied()
        .collect::<Vec<_>>()
        .join(",")
}

/// 统一退避：1s 起 ×2 封顶 60s，成功即复位（docs/runner/02 明确的量化策略）。
pub struct Backoff {
    current: Duration,
}

impl Backoff {
    const INITIAL: Duration = Duration::from_secs(1);
    const CAP: Duration = Duration::from_secs(60);

    pub fn new() -> Self {
        Self {
            current: Self::INITIAL,
        }
    }

    pub fn reset(&mut self) {
        self.current = Self::INITIAL;
    }

    pub async fn wait_and_grow(&mut self) {
        tokio::time::sleep(self.current).await;
        self.current = std::cmp::min(self.current * 2, Self::CAP);
    }

    /// 只推进退避量、**不 sleep**——返回本次该等多久（推进*之前*的值），调用方自己决定何时
    /// 真正地等。给"退避决定下次该隔多久重试，但不能占用调用者所在的循环"这种场景用
    /// （T4 的遥测计划轮询：它与采集 tick 共享同一个循环，退避若在这里 await，会连带把
    /// 采集也卡住——而"采集失败/超时不得影响心跳"这条纪律延伸到这里就是"计划拉取的退避
    /// 不得影响采集"，同一条隔离原则，只是隔离对象从心跳换成了采集）。
    pub fn grow_without_wait(&mut self) -> Duration {
        let wait = self.current;
        self.current = std::cmp::min(self.current * 2, Self::CAP);
        wait
    }
}

/// manager 侧的 `{"error": "...", "code": "..."}` 错误信封，只取 code 用于日志/分支判断，
/// 不需要在 runner 里把 35 个 manager 错误码都建成枚举——runner 只关心"成功/该退避/该放弃"三类。
#[derive(Debug, serde::Deserialize)]
struct ErrorEnvelope {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

/// `parse_ok` 遇到非 2xx 时构造的结构化错误——2026-09-28 补：在此之前 `parse_ok` 把状态码
/// 塞进 `anyhow!("manager 返回 {status}...")` 纯字符串里，调用方拿到的只是一个不可分类的
/// `anyhow::Error`。`runner_network_parameters`/`network_challenge`/`bind_network_endpoint`
/// 三个走 `parse_ok` 的调用点，各自被 ④b/④c 两条无限退避循环包着——旧实现下"manager 明确
/// 拒绝这次请求"（比如 runner_token 被吊销的 401/403）跟"网络抖一下的 5xx"长得一模一样，
/// 都会被当瞬时错误无限重试，永远等不到一个会自愈的结果。
///
/// 分类依据跟本文件 `register()`/`report_result()` 手写的两分支完全一致（4xx=manager 的
/// 终局判断，重试没有意义；5xx/网络=瞬时，该退避）——这里不是发明一套新规则，只是把这条
/// 已经被两处验证过的纪律，从"每个调用点手写一遍 `status.is_client_error()`"，收敛成一个
/// 类型：`is_permanent()` 就是那同一个判据，调用方 `err.downcast_ref::<ManagerHttpError>()`
/// 拿到后就能查，不需要重新解析 `parse_ok` 早就读过的响应体。
///
/// 【不改变现有 11 个 `parse_ok` 调用点的可观测行为】`Display` 输出的文案跟改动前逐字节
/// 一致（`"manager 返回 {status}（code={:?}）: {}"`），所有只是 `tracing::warn!(error = %err, ..)`
/// 打日志或 `.context()` 继续包一层再 `?` 的调用点看到的日志文本不变；只有新增的
/// `.downcast_ref::<ManagerHttpError>()` 才能拿到结构化字段，旧调用点不关心也不受影响。
#[derive(Debug)]
pub struct ManagerHttpError {
    pub status: StatusCode,
    pub code: Option<String>,
    pub message: String,
}

impl ManagerHttpError {
    /// 4xx：manager 已经对这次具体请求给出终局判断，原样重试不会有不同结果。
    /// （5xx/网络错误不会构造出这个类型——网络错误在 `.context("...视为瞬时")?` 那一步就已经
    /// 是普通字符串 `anyhow::Error`，`downcast_ref` 天然拿不到 `Some`，调用方按"非永久"处理，
    /// 效果上等价于瞬时，不需要额外分支。）
    pub fn is_permanent(&self) -> bool {
        self.status.is_client_error()
    }
}

impl std::fmt::Display for ManagerHttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "manager 返回 {}（code={:?}）: {}", self.status, self.code, self.message)
    }
}

impl std::error::Error for ManagerHttpError {}

#[derive(Debug)]
pub struct ManagerClient {
    /// Docker v1 控制面专用 client。其默认 headers 绝不能泄漏进 native v2 请求。
    http: Client,
    /// native v2 控制面专用 client。只带独立 native 协商 headers，不复用 Docker baseline。
    native_http: Client,
    base_url: String,
    /// 最后一次从 manager 响应 header 观察到的 Docker v1 控制面状态。只在状态变化时打印，避免心跳每
    /// 10 秒刷同一条日志；observe 阶段只诊断，不自行停止领活，强制 gate 属于 manager phase②。
    manager_protocol_observation: Mutex<Option<ManagerProtocolObservation>>,
    /// native v2 每一跳必须验证的独立协商状态。与 v1 分开保存，不能让 Docker 的响应覆盖它。
    native_manager_protocol_observation: Mutex<Option<NativeManagerProtocolObservation>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ManagerProtocolObservation {
    LegacyUnknown,
    Compatible,
    /// #74：revision 区间满足（仍是 compatible），但 schema digest 漂移——降级为诊断证据，
    /// 不停止领活，与 manager 侧的 drift WARN 同义。
    SchemaDrift { manager_digest: Option<String> },
    Incompatible {
        revision: Option<String>,
        min_peer_revision: Option<String>,
    },
}

/// native v2 不接受 v1 的“仅 observe 后继续”语义：缺 header 或 revision 区间不相交时，
/// manager 已按 native 路由 fail-closed；runner 也必须拒绝把该响应当作可继续执行的授权。
#[derive(Debug, Clone, PartialEq, Eq)]
enum NativeManagerProtocolObservation {
    Compatible,
    SchemaDrift { manager_digest: Option<String> },
    Incompatible {
        revision: Option<String>,
        min_peer_revision: Option<String>,
    },
}

/// `report_workspace` 的一次上报内容（#92）。`bytes = 0` 表示该 workspace 已不存在
/// （回收执行后上报删除），其它字段在删除场景下无意义、传占位值即可。
pub struct WorkspaceReport {
    pub project_id: String,
    pub workspace_tag: String,
    pub project: String,
    pub bytes: u64,
    pub last_build_at: u64,
    pub synced_commit: Option<String>,
    pub manifest_version: u64,
    pub sync_rules_hash: String,
}

impl ManagerClient {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self::with_timeout(base_url, DEFAULT_REQUEST_TIMEOUT, &[])
    }

    /// 与 [`Self::new`] 相同，但额外宣称若干**运行期**才确定的能力（见 [`RUNNER_CAPABILITIES`]
    /// 的文档）。生产路径由 `main.rs` 在 D2 启动自检之后调用；不传就等于"只宣称编译期那部分"。
    pub fn new_with_capabilities(base_url: impl Into<String>, additional: &'static [&'static str]) -> Self {
        Self::with_timeout(base_url, DEFAULT_REQUEST_TIMEOUT, additional)
    }

    /// 拆出来只为了让单测能用一个远小于 [`DEFAULT_REQUEST_TIMEOUT`] 的超时跑（不然一条
    /// 用例要真等 30s）。
    fn with_timeout(base_url: impl Into<String>, timeout: Duration, additional_capabilities: &'static [&'static str]) -> Self {
        let mut headers = HeaderMap::new();
        headers.insert(
            RUNNER_DIGEST_HEADER,
            HeaderValue::from_static(CONTROL_PROTOCOL_DIGEST),
        );
        headers.insert(
            RUNNER_REVISION_HEADER,
            HeaderValue::from_str(&CONTROL_PROTOCOL_REVISION.to_string())
                .expect("协议 revision 是整数，必然是合法 HTTP header"),
        );
        headers.insert(
            RUNNER_MIN_PEER_REVISION_HEADER,
            HeaderValue::from_str(&CONTROL_PROTOCOL_MIN_PEER_REVISION.to_string())
                .expect("协议 min peer revision 是整数，必然是合法 HTTP header"),
        );
        // 同一 runner 的 heartbeat/领活/状态上报和常驻 tunnel 都代表同一二进制，不能只让 WS
        // 上报 wire version；否则下一次普通控制请求会把 manager 已观测到的 tunnel 版本擦回 null。
        headers.insert(
            RUNNER_TUNNEL_WIRE_VERSION_HEADER,
            HeaderValue::from_str(&TUNNEL_WIRE_VERSION.to_string())
                .expect("tunnel wire version 是整数，必然是合法 HTTP header"),
        );
        // #112：runner 在 header 上报自己实现的 per-job 能力——这里是**显式列的实现子集**
        // （`RUNNER_CAPABILITIES`），不是照抄 `CONTROL_CAPABILITIES` 整个注册表。
        // 执行计划已进入注册表但尚未实现，此处仍只报 relay；必须等执行器真实接通后才扩展子集。
        //
        // D 档 T05：能力名 header 现在同时含 per-job 能力（`RUNNER_CAPABILITIES`）与 optional
        // 能力（`RUNNER_OPTIONAL_CAPABILITIES`，如 iroh-data-v1）。optional 能力另有一个配套的
        // digest header（base64url(JSON)，13-02 §7.1），见下面。
        let all_capabilities = declared_capabilities(additional_capabilities);
        headers.insert(
            RUNNER_CAPABILITIES_HEADER,
            HeaderValue::from_str(&all_capabilities).expect("capability 名是合法 HTTP header 值"),
        );
        // optional capability 的 digest：`{"iroh-data-v1":"sha256:..."}` → base64url。用
        // `optional_capability_digest`（build.rs 从 _protocol.json 生成）查每个 optional 能力的
        // digest，不在这里手写第二份。base64url 避免 JSON 里的逗号/冒号在 header 里转义。
        let digests: std::collections::BTreeMap<&str, &str> = RUNNER_OPTIONAL_CAPABILITIES
            .iter()
            .filter_map(|name| optional_capability_digest(name).map(|d| (*name, d)))
            .collect();
        let digests_json = serde_json::to_vec(&digests).expect("digests 是 BTreeMap<&str,&str>，序列化不会失败");
        let digests_header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&digests_json);
        headers.insert(
            RUNNER_CAPABILITY_DIGESTS_HEADER,
            HeaderValue::from_str(&digests_header).expect("base64url 是合法 HTTP header 值"),
        );

        let mut native_headers = HeaderMap::new();
        native_headers.insert(
            RUNNER_NATIVE_DIGEST_HEADER,
            HeaderValue::from_static(NATIVE_CONTROL_PROTOCOL_DIGEST),
        );
        native_headers.insert(
            RUNNER_NATIVE_REVISION_HEADER,
            HeaderValue::from_str(&NATIVE_CONTROL_PROTOCOL_REVISION.to_string())
                .expect("native protocol revision 是整数，必然是合法 HTTP header"),
        );
        native_headers.insert(
            RUNNER_NATIVE_MIN_PEER_REVISION_HEADER,
            HeaderValue::from_str(&NATIVE_CONTROL_PROTOCOL_MIN_PEER_REVISION.to_string())
                .expect("native protocol min peer revision 是整数，必然是合法 HTTP header"),
        );
        Self {
            http: Client::builder()
                .timeout(timeout)
                .default_headers(headers)
                .build()
                .expect("构建 Docker v1 reqwest Client 失败（只设置了 timeout/header，不应该失败）"),
            native_http: Client::builder()
                .timeout(timeout)
                .default_headers(native_headers)
                .build()
                .expect("构建 native v2 reqwest Client 失败（只设置了 timeout/header，不应该失败）"),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            manager_protocol_observation: Mutex::new(None),
            native_manager_protocol_observation: Mutex::new(None),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    fn observe_manager_protocol(&self, headers: &HeaderMap) {
        let read = |name: &str| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
        };
        let digest = read(MANAGER_DIGEST_HEADER);
        let revision = read(MANAGER_REVISION_HEADER).and_then(|s| s.parse::<u64>().ok());
        let min_peer_revision = read(MANAGER_MIN_PEER_REVISION_HEADER).and_then(|s| s.parse::<u64>().ok());
        // #74：compatible 判据是 revision 双向区间（`revision >= 对方 minPeerRevision`），digest
        // 不再参与。digest 漂移（revision 兼容但 digest 不同）单独归为 SchemaDrift，仅诊断。
        let observed = match (&revision, &min_peer_revision) {
            (Some(manager_revision), Some(manager_min_peer_revision)) => {
                let baseline_compatible = *manager_revision >= CONTROL_PROTOCOL_MIN_PEER_REVISION
                    && CONTROL_PROTOCOL_REVISION >= *manager_min_peer_revision;
                if baseline_compatible {
                    if digest.as_deref() == Some(CONTROL_PROTOCOL_DIGEST) {
                        ManagerProtocolObservation::Compatible
                    } else {
                        ManagerProtocolObservation::SchemaDrift { manager_digest: digest }
                    }
                } else {
                    ManagerProtocolObservation::Incompatible {
                        revision: revision.map(|r| r.to_string()),
                        min_peer_revision: min_peer_revision.map(|r| r.to_string()),
                    }
                }
            }
            (None, None) => ManagerProtocolObservation::LegacyUnknown,
            _ => ManagerProtocolObservation::Incompatible {
                revision: revision.map(|r| r.to_string()),
                min_peer_revision: min_peer_revision.map(|r| r.to_string()),
            },
        };
        let mut previous = self
            .manager_protocol_observation
            .lock()
            .expect("manager protocol observation 锁中毒");
        if previous.as_ref() == Some(&observed) {
            return;
        }
        match &observed {
            ManagerProtocolObservation::Compatible => tracing::info!(
                digest = CONTROL_PROTOCOL_DIGEST,
                "manager 控制面协议与本 runner 匹配"
            ),
            ManagerProtocolObservation::SchemaDrift { manager_digest } => tracing::warn!(
                runner_digest = CONTROL_PROTOCOL_DIGEST,
                manager_digest = ?manager_digest,
                "manager 控制面 revision 与本 runner 兼容，但 schema digest 漂移；仅诊断，不停止领活"
            ),
            ManagerProtocolObservation::LegacyUnknown => tracing::warn!(
                "manager 未返回控制面协议 headers（旧版本或中间代理剥离）；当前仅 observe，不停止领活"
            ),
            ManagerProtocolObservation::Incompatible {
                revision,
                min_peer_revision,
            } => tracing::error!(
                runner_revision = CONTROL_PROTOCOL_REVISION,
                runner_min_peer_revision = CONTROL_PROTOCOL_MIN_PEER_REVISION,
                manager_revision = ?revision,
                manager_min_peer_revision = ?min_peer_revision,
                "manager 控制面协议与本 runner 不匹配；当前 observe 阶段仍继续控制请求，enforce 阶段将由 manager 停止新调度"
            ),
        }
        *previous = Some(observed);
    }

    fn observe_native_manager_protocol(&self, headers: &HeaderMap) -> Result<()> {
        let read = |name: &str| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
        };
        let digest = read(MANAGER_NATIVE_DIGEST_HEADER);
        let revision = read(MANAGER_NATIVE_REVISION_HEADER).and_then(|value| value.parse::<u64>().ok());
        let min_peer_revision = read(MANAGER_NATIVE_MIN_PEER_REVISION_HEADER).and_then(|value| value.parse::<u64>().ok());
        let observed = match (&revision, &min_peer_revision) {
            (Some(manager_revision), Some(manager_min_peer_revision))
                if *manager_revision >= NATIVE_CONTROL_PROTOCOL_MIN_PEER_REVISION
                    && NATIVE_CONTROL_PROTOCOL_REVISION >= *manager_min_peer_revision =>
            {
                if digest.as_deref() == Some(NATIVE_CONTROL_PROTOCOL_DIGEST) {
                    NativeManagerProtocolObservation::Compatible
                } else {
                    NativeManagerProtocolObservation::SchemaDrift { manager_digest: digest }
                }
            }
            _ => NativeManagerProtocolObservation::Incompatible {
                revision: revision.map(|value| value.to_string()),
                min_peer_revision: min_peer_revision.map(|value| value.to_string()),
            },
        };
        let mut previous = self
            .native_manager_protocol_observation
            .lock()
            .expect("native manager protocol observation 锁中毒");
        if previous.as_ref() != Some(&observed) {
            match &observed {
                NativeManagerProtocolObservation::Compatible => tracing::info!(
                    digest = NATIVE_CONTROL_PROTOCOL_DIGEST,
                    "manager native v2 控制面协议与本 runner 匹配"
                ),
                NativeManagerProtocolObservation::SchemaDrift { manager_digest } => tracing::warn!(
                    runner_digest = NATIVE_CONTROL_PROTOCOL_DIGEST,
                    manager_digest = ?manager_digest,
                    "manager native v2 revision 与本 runner 兼容，但 schema digest 漂移；DTO 仍可解码，继续由 execution facts fence 保护"
                ),
                NativeManagerProtocolObservation::Incompatible {
                    revision,
                    min_peer_revision,
                } => tracing::error!(
                    runner_revision = NATIVE_CONTROL_PROTOCOL_REVISION,
                    runner_min_peer_revision = NATIVE_CONTROL_PROTOCOL_MIN_PEER_REVISION,
                    manager_revision = ?revision,
                    manager_min_peer_revision = ?min_peer_revision,
                    "manager native v2 控制面协议不兼容，拒绝消费该响应"
                ),
            }
            *previous = Some(observed.clone());
        }
        match observed {
            NativeManagerProtocolObservation::Incompatible {
                revision,
                min_peer_revision,
            } => Err(anyhow!(
                "manager native v2 控制面协议不兼容（manager revision={revision:?}, minPeerRevision={min_peer_revision:?}）"
            )),
            NativeManagerProtocolObservation::Compatible | NativeManagerProtocolObservation::SchemaDrift { .. } => Ok(()),
        }
    }

    async fn parse_native_ok<T: DeserializeOwned>(&self, resp: reqwest::Response) -> Result<T> {
        self.observe_native_manager_protocol(resp.headers())?;
        let status = resp.status();
        let bytes = resp.bytes().await.context("读取 native v2 响应体失败")?;
        if status.is_success() {
            serde_json::from_slice(&bytes).with_context(|| {
                format!(
                    "native v2 响应体不符合协议（body={}）",
                    String::from_utf8_lossy(&bytes)
                )
            })
        } else {
            let env: ErrorEnvelope = serde_json::from_slice(&bytes).unwrap_or(ErrorEnvelope {
                code: None,
                error: None,
            });
            Err(anyhow!(
                "manager native v2 返回 {status}（code={:?}）: {}",
                env.code,
                env.error
                    .unwrap_or_else(|| String::from_utf8_lossy(&bytes).to_string())
            ))
        }
    }

    async fn parse_ok<T: DeserializeOwned>(&self, resp: reqwest::Response) -> Result<T> {
        self.observe_manager_protocol(resp.headers());
        let status = resp.status();
        let bytes = resp.bytes().await.context("读取响应体失败")?;
        if status.is_success() {
            serde_json::from_slice(&bytes).with_context(|| {
                format!(
                    "响应体不符合协议（body={}）",
                    String::from_utf8_lossy(&bytes)
                )
            })
        } else {
            let env: ErrorEnvelope = serde_json::from_slice(&bytes).unwrap_or(ErrorEnvelope {
                code: None,
                error: None,
            });
            Err(ManagerHttpError {
                status,
                code: env.code,
                message: env
                    .error
                    .unwrap_or_else(|| String::from_utf8_lossy(&bytes).to_string()),
            }
            .into())
        }
    }

    /// POST /v1/runners/register —— 首次启动（无 runner-state.json 时），用 bootstrap key。
    ///
    /// 【区分瞬时失败与永久拒绝，reviewer 对称核对出的真缺口】旧版本把任何非 2xx 都当同一类
    /// `Err`，`register_with_backoff`（main.rs）因此对 `409 NAME_TAKEN`（同名 runner 已存在，
    /// docs/manager/02:273——重装场景，需要人去页面删旧的或复用旧 token）和"网络抖了一下"
    /// 走同一条无限退避循环：`NAME_TAKEN` 是结构性永久错误，同一个 name 重试多少次都还是它，
    /// 但日志只会打一行跟网络抖动完全一样的 `WARN`，运维没有任何信号能分辨"这台 runner 只是
    /// 暂时连不上"和"这台 runner 卡在一个永远不会自愈的配置冲突里"。分类依据跟
    /// `report_result` 那条完全一致（4xx=manager 的终局判断，5xx/网络=瞬时，见 `report_result`
    /// 的文档注释）：这里同样把它做成显式的两条分支，而不是塞进同一个 `Err`。
    pub async fn register(
        &self,
        bootstrap_key: &str,
        req: RegisterRunnerRequest,
    ) -> Result<RegisterOutcome> {
        let resp = self
            .http
            .post(self.url("/v1/runners/register"))
            .bearer_auth(bootstrap_key)
            .json(&req)
            .send()
            .await
            .context("注册 runner 请求失败（网络，视为瞬时）")?;
        self.observe_manager_protocol(resp.headers());
        let status = resp.status();
        let bytes = resp.bytes().await.context("读取响应体失败")?;

        if status.is_success() {
            let parsed: RegisterRunnerResponse =
                serde_json::from_slice(&bytes).with_context(|| {
                    format!(
                        "响应体不符合协议（body={}）",
                        String::from_utf8_lossy(&bytes)
                    )
                })?;
            return Ok(RegisterOutcome::Accepted(parsed));
        }

        let env: ErrorEnvelope = serde_json::from_slice(&bytes).unwrap_or(ErrorEnvelope {
            code: None,
            error: None,
        });
        if status.is_client_error() {
            // 4xx：manager 的终局判断（同一个 name/bootstrap key 重试不会有不同结果）。
            Ok(RegisterOutcome::PermanentlyRejected {
                status: status.as_u16(),
                code: env.code,
                message: env
                    .error
                    .unwrap_or_else(|| String::from_utf8_lossy(&bytes).to_string()),
            })
        } else {
            // 5xx / 其它：当瞬时错误处理，走 Err 触发退避重试。
            Err(anyhow!(
                "manager 返回 {status}（code={:?}，视为瞬时错误，将重试）: {}",
                env.code,
                env.error
                    .unwrap_or_else(|| String::from_utf8_lossy(&bytes).to_string())
            ))
        }
    }

    /// POST /v2/runners/register —— native runner 首次启动，用 bootstrap key。
    ///
    /// 与 v1 `register` 完全分开：走 native_http（独立 native 协商 headers），响应缺少/不兼容
    /// native headers 会在 `parse_native_ok` 处拒绝。分类语义与 v1 register 一致（4xx 永久拒绝、
    /// 5xx/网络瞬时），复用 [`RegisterOutcome`]。
    pub async fn register_native_runner(
        &self,
        bootstrap_key: &str,
        req: forge_proto::generated::register_native_runner_request::RegisterNativeRunnerRequest,
    ) -> Result<RegisterOutcome> {
        let resp = self
            .native_http
            .post(self.url("/v2/runners/register"))
            .bearer_auth(bootstrap_key)
            .json(&req)
            .send()
            .await
            .context("注册 native runner 请求失败（网络，视为瞬时）")?;
        self.observe_native_manager_protocol(resp.headers())?;
        let status = resp.status();
        let bytes = resp.bytes().await.context("读取 native 注册响应体失败")?;

        if status.is_success() {
            let parsed: forge_proto::generated::register_native_runner_response::RegisterNativeRunnerResponse =
                serde_json::from_slice(&bytes).with_context(|| {
                    format!(
                        "native 注册响应体不符合协议（body={}）",
                        String::from_utf8_lossy(&bytes)
                    )
                })?;
            return Ok(RegisterOutcome::AcceptedNative(parsed));
        }

        let env: ErrorEnvelope = serde_json::from_slice(&bytes).unwrap_or(ErrorEnvelope {
            code: None,
            error: None,
        });
        if status.is_client_error() {
            Ok(RegisterOutcome::PermanentlyRejected {
                status: status.as_u16(),
                code: env.code,
                message: env
                    .error
                    .unwrap_or_else(|| String::from_utf8_lossy(&bytes).to_string()),
            })
        } else {
            Err(anyhow!(
                "manager 返回 {status}（code={:?}，视为瞬时错误，将重试）: {}",
                env.code,
                env.error
                    .unwrap_or_else(|| String::from_utf8_lossy(&bytes).to_string())
            ))
        }
    }

    /// POST /v1/runners/heartbeat —— 固定 10s 循环，携带 epoch + activeJobs + 磁盘水位。
    ///
    /// docs/design/26 准则 3：`tags` 每次心跳都带上。
    ///
    /// 🔴 **已知限制，不在本次改动修复范围**：`HeartbeatRequest.tags` 是 typify 从
    /// `.optional()` 的 zod 数组生成的 `Vec<String>`（带
    /// `#[serde(default, skip_serializing_if = "Vec::is_empty")]`），**空数组会被整体从
    /// 请求体里省略**——这跟"旧 runner 二进制根本不知道 tags 字段、同样不发它"在 wire 上
    /// **完全无法区分**，而 manager 侧正是用"这个字段有没有出现"来判断"要不要覆盖"
    /// （避免旧二进制心跳把已经配好的 tags 静默清空，同类教训见 CLAUDE.md 记的
    /// IROH_RELAY_ACCESS_TOKEN 事故）。⇒ **把一台 runner 的 tags 从"有"改回"空"，
    /// 心跳这条路走不通**（心跳能把 tags 从空改成非空、或者在非空之间改，这两种都正常，
    /// 序列化时数组非空就不会被跳过）——要清空只能重新注册。已知即可，阶段 1 的验收
    /// 不依赖这个场景。
    pub async fn heartbeat(
        &self,
        runner_token: &str,
        epoch: u64,
        active_jobs: &[(String, String, ActivePhase)],
        disk_free_pct: f64,
        disk_total_bytes: u64,
        tags: &[String],
    ) -> Result<HeartbeatResponse> {
        let mut items = Vec::with_capacity(active_jobs.len());
        for (job_id, execution_id, phase) in active_jobs {
            items.push(HeartbeatRequestActiveJobsItem {
                job_id: job_id
                    .parse::<HeartbeatRequestActiveJobsItemJobId>()
                    .with_context(|| format!("jobId 不合法: {job_id}"))?,
                execution_id: execution_id
                    .parse::<HeartbeatRequestActiveJobsItemExecutionId>()
                    .with_context(|| format!("executionId 不合法: {execution_id}"))?,
                // 2026-08-30（qa 真机验证发现的缺口修复）：activeJobEntry.phase 从必填改成
                // optional 后 wire 类型是 Option<String>——本 runner 自身总是知道自己 job 的
                // phase（`ActivePhase` 三态穷举），所以这里恒为 `Some`；`None` 这条分支是留给
                // 从不上报 phase 的其它 runner 实现（比如 iOS native runner）的兼容口，不是
                // 本 runner 会走到的路径。
                phase: Some(phase.into()),
            });
        }
        let req = HeartbeatRequest {
            epoch,
            active_jobs: items,
            disk_free_pct,
            disk_total_bytes,
            tags: tags.to_vec(),
        };
        let resp = self
            .http
            .post(self.url("/v1/runners/heartbeat"))
            .bearer_auth(runner_token)
            .json(&req)
            .send()
            .await
            .context("心跳请求失败")?;
        self.parse_ok(resp).await
    }

    /// POST /v1/runners/shutting-down —— 收到 OS SIGTERM/SIGINT 准备优雅退出时发送一次
    /// （capability `runner-lifecycle-v1`）。
    ///
    /// 单次请求固定 2s 超时、不做退避重试，绝不阻塞进程/容器关闭；若 manager 尚未升级
    /// 返回 404，返回 `Ok(None)` 视作旧端兼容跳过。
    pub async fn notify_shutting_down(
        &self,
        runner_token: &str,
        epoch: u64,
        reason: RunnerShuttingDownRequestReason,
        grace_seconds: i64,
    ) -> Result<Option<RunnerShuttingDownResponse>> {
        let req = RunnerShuttingDownRequest {
            epoch,
            grace_seconds: Some(grace_seconds),
            reason: Some(reason),
        };
        let resp = self
            .http
            .post(self.url("/v1/runners/shutting-down"))
            .bearer_auth(runner_token)
            .json(&req)
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .context("发送优雅退出通知失败")?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            self.observe_manager_protocol(resp.headers());
            return Ok(None);
        }
        self.parse_ok(resp).await.map(Some)
    }

    /// POST /v1/workspaces/report —— 构建结束/回收完成时上报 workspace 台账（docs/manager/02）。
    /// `bytes = 0` 表示该 workspace 已不存在（回收执行后上报删除），manager 删行；否则 upsert。
    /// 这是 manager `workspaces` 表唯一的写入方（#92）——它空着时 manager 的 LRU 回收候选扫描
    /// 和调度亲和逻辑走各自的 fallback。失败重试语义由调用方决定（docs/manager/02：非关键，
    /// 失败重试 3 次后放弃，数据可由下次构建补正）。
    pub async fn report_workspace(&self, runner_token: &str, report: &WorkspaceReport) -> Result<()> {
        let req = ReportWorkspaceRequest {
            project_id: report
                .project_id
                .parse::<ReportWorkspaceRequestProjectId>()
                .with_context(|| format!("projectId 不合法: {}", report.project_id))?,
            workspace_tag: report
                .workspace_tag
                .parse::<ReportWorkspaceRequestWorkspaceTag>()
                .with_context(|| format!("workspaceTag 不合法: {}", report.workspace_tag))?,
            project: report
                .project
                .parse::<ReportWorkspaceRequestProject>()
                .with_context(|| format!("project 不合法: {}", report.project))?,
            bytes: report.bytes,
            last_build_at: report.last_build_at,
            synced_commit: report.synced_commit.clone(),
            manifest_version: report.manifest_version,
            sync_rules_hash: report
                .sync_rules_hash
                .parse::<ReportWorkspaceRequestSyncRulesHash>()
                .with_context(|| format!("syncRulesHash 不合法: {}", report.sync_rules_hash))?,
        };
        let resp = self
            .http
            .post(self.url("/v1/workspaces/report"))
            .bearer_auth(runner_token)
            .json(&req)
            .send()
            .await
            .context("上报 workspace 失败")?;
        // 响应体是空对象 `{}`，没有对应的生成类型——用 `serde_json::Value` 接住，只关心 2xx 与否。
        self.parse_ok::<serde_json::Value>(resp).await.map(|_| ())
    }

    /// GET /v1/runners/jobs/next?wait=30 —— 200 => Some(JobSpec)，204 => None。
    pub async fn poll_next_job(
        &self,
        runner_token: &str,
        wait_secs: u64,
    ) -> Result<Option<JobSpec>> {
        let resp = self
            .http
            .get(self.url(&format!("/v1/runners/jobs/next?wait={wait_secs}")))
            .bearer_auth(runner_token)
            // 长轮询本身最多挂 wait 秒，留 10s 余量防止网络抖动把这次当成挂死。
            .timeout(Duration::from_secs(wait_secs + 10))
            .send()
            .await
            .context("长轮询请求失败")?;
        self.observe_manager_protocol(resp.headers());
        if resp.status() == StatusCode::NO_CONTENT {
            return Ok(None);
        }
        self.parse_ok(resp).await.map(Some)
    }

    /// GET /v1/runners/me/telemetry/plan —— 拉取遥测采集计划（T4 ①）。
    ///
    /// 【三个结果，不能塌成一个 `Err`】区分依据同 `register()` 的 4xx/5xx 分类原则，但这里
    /// 是三分不是二分（32 号「旧manager的独立route不存在时，仅遥测降级并低频探测；认证失败
    /// 不冒充不支持」）：
    /// - `200` ⇒ `Ok(Some(plan))`
    /// - `404` ⇒ `Ok(None)`——旧 manager 没有这条**独立** route（遥测是 optional capability，
    ///   老 manager 完全不知道它），这不是错误，调用方应据此转入低频重探测，而不是当瞬时
    ///   错误走 `Backoff` 短退避重试（404 不会因为多等一秒就消失，那样只会白打很多请求）。
    /// - `401`/`403` ⇒ `Err`，且**不能被调用方误读成"manager 不支持"**——token 问题与
    ///   manager 版本问题是两类完全不同的故障，混进 `Ok(None)` 会让运维去查错误的方向。
    /// - 其它（5xx / 网络错误）⇒ `Err`，调用方按 `Backoff` 视为瞬时重试。
    pub async fn fetch_telemetry_plan(&self, runner_token: &str) -> Result<Option<TelemetryPlanResponse>> {
        let resp = self
            .http
            .get(self.url("/v1/runners/me/telemetry/plan"))
            .bearer_auth(runner_token)
            .send()
            .await
            .context("遥测计划拉取请求失败（网络，视为瞬时）")?;
        self.observe_manager_protocol(resp.headers());
        let status = resp.status();
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            let bytes = resp.bytes().await.context("读取遥测计划错误响应体失败")?;
            let env: ErrorEnvelope = serde_json::from_slice(&bytes).unwrap_or(ErrorEnvelope { code: None, error: None });
            return Err(anyhow!(
                "遥测计划拉取认证失败 {status}（code={:?}，不当作「manager 不支持」处理）: {}",
                env.code,
                env.error.unwrap_or_else(|| String::from_utf8_lossy(&bytes).to_string())
            ));
        }
        self.parse_ok(resp).await.map(Some)
    }

    /// POST /v1/runners/me/telemetry/samples —— T5：上报本地缓冲的样本。
    ///
    /// 【三个参数为什么都要由调用方传，不在这里读 state】`epoch` 是"控制面已确认的当前
    /// epoch"——T3/T4 的既有做法是在进程启动、任何 loop spawn 之前读一次 `state.epoch`
    /// 再传给各自的 loop（`HeartbeatEnv`/`SlotEnv` 同一形状），不在方法内部重新读一次
    /// 状态（那会引入一个"到底该读哪份状态"的新耦合）。`collection_revision` 是调用方
    /// （`TelemetryDriver`）自己知道当前应用的是哪份计划——client 不持有计划状态。
    ///
    /// 返回 `Ok(None)` 的条件同 `fetch_telemetry_plan`：manager 太旧、没有这条独立 route
    /// （404）——遥测整体降级，不是错误。401/403 与 5xx/网络同 `fetch_telemetry_plan` 的
    /// 分类，此处不再重复注释，逻辑完全对称。
    pub async fn post_telemetry_samples(
        &self,
        runner_token: &str,
        epoch: u64,
        collection_revision: &str,
        collectors: &[(&str, u64)],
        samples: &[crate::telemetry::Sample],
    ) -> Result<Option<TelemetrySamplesResponse>> {
        let mut collectors_map = std::collections::HashMap::new();
        for (name, revision) in collectors {
            let key = name
                .parse::<TelemetrySamplesRequestCollectorsKey>()
                .with_context(|| format!("collector 名不合法: {name}"))?;
            let value = std::num::NonZeroU64::new(*revision)
                .ok_or_else(|| anyhow!("collector 版本号必须 >0（{name}={revision}）"))?;
            collectors_map.insert(key, value);
        }

        let mut wire_samples = Vec::with_capacity(samples.len());
        for sample in samples {
            wire_samples.push(to_wire_telemetry_sample(sample)?);
        }

        let req = TelemetrySamplesRequest {
            version: 1.0,
            epoch,
            collection_revision: collection_revision
                .parse::<TelemetrySamplesRequestCollectionRevision>()
                .with_context(|| format!("collectionRevision 不合法: {collection_revision}"))?,
            collectors: collectors_map,
            samples: wire_samples,
        };

        let resp = self
            .http
            .post(self.url("/v1/runners/me/telemetry/samples"))
            .bearer_auth(runner_token)
            .json(&req)
            .send()
            .await
            .context("遥测样本上报请求失败（网络，视为瞬时）")?;
        self.observe_manager_protocol(resp.headers());
        let status = resp.status();
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            let bytes = resp.bytes().await.context("读取遥测样本上报错误响应体失败")?;
            let env: ErrorEnvelope = serde_json::from_slice(&bytes).unwrap_or(ErrorEnvelope { code: None, error: None });
            return Err(anyhow!(
                "遥测样本上报认证失败 {status}（code={:?}，不当作「manager 不支持」处理）: {}",
                env.code,
                env.error.unwrap_or_else(|| String::from_utf8_lossy(&bytes).to_string())
            ));
        }
        self.parse_ok(resp).await.map(Some)
    }

    /// POST /v2/runners/heartbeat —— native runner 的 facts 快照与 fence 回执。
    #[allow(dead_code)] // native::loop_ 已调用；属性保留给按平台裁剪的编译目标，不表示该路径未接线。
    ///
    /// 与 v1 heartbeat 完全分开：v2 只带 native control headers，且响应缺少/不兼容 native
    /// 协商 headers 会在 `parse_native_ok` 处拒绝；不能用 Docker v1 的 observe-only 语义放过它。
    pub async fn native_heartbeat(
        &self,
        runner_token: &str,
        req: NativeHeartbeatRequest,
    ) -> Result<NativeHeartbeatResponse> {
        let resp = self
            .native_http
            .post(self.url("/v2/runners/heartbeat"))
            .bearer_auth(runner_token)
            .json(&req)
            .send()
            .await
            .context("native heartbeat 请求失败")?;
        self.parse_native_ok(resp).await
    }

    /// GET /v2/jobs/next —— 200 => Some(NativeJobsNextResponse)，204 => None。
    ///
    /// manager 当前 native route 不带 v1 的 wait query；runner 在空响应后由 slot loop 自己退避，
    /// 不擅自把 Docker v1 的 long-poll 参数附到独立 v2 contract。
    pub async fn poll_next_native_job(&self, runner_token: &str) -> Result<Option<NativeJobsNextResponse>> {
        let resp = self
            .native_http
            .get(self.url("/v2/jobs/next"))
            .bearer_auth(runner_token)
            .send()
            .await
            .context("native jobs/next 请求失败")?;
        self.observe_native_manager_protocol(resp.headers())?;
        if resp.status() == StatusCode::NO_CONTENT {
            return Ok(None);
        }
        let status = resp.status();
        let bytes = resp.bytes().await.context("读取 native jobs/next 响应体失败")?;
        if status.is_success() {
            serde_json::from_slice(&bytes)
                .map(Some)
                .with_context(|| format!("native jobs/next 响应体不符合协议（body={}）", String::from_utf8_lossy(&bytes)))
        } else {
            let env: ErrorEnvelope = serde_json::from_slice(&bytes).unwrap_or(ErrorEnvelope {
                code: None,
                error: None,
            });
            Err(anyhow!(
                "manager native v2 jobs/next 返回 {status}（code={:?}）: {}",
                env.code,
                env.error.unwrap_or_else(|| String::from_utf8_lossy(&bytes).to_string())
            ))
        }
    }

    /// POST /v2/jobs/:id/status。native 的 `running` 上报必须回带 assignment 时冻结的 epoch/factsHash；
    /// manager 返回 stale 时，调用方必须停止本机 execution，不得继续执行新 facts 下的 wrapper。
    pub async fn report_native_running(
        &self,
        runner_token: &str,
        job_id: &str,
        execution_id: &str,
        epoch: u64,
        facts_hash: &str,
    ) -> Result<PostNativeJobStatusResponse> {
        let req = PostNativeJobStatusRequest {
            epoch,
            execution_id: execution_id
                .parse::<PostNativeJobStatusRequestExecutionId>()
                .with_context(|| format!("native executionId 不合法: {execution_id}"))?,
            facts_hash: facts_hash
                .parse::<PostNativeJobStatusRequestFactsHash>()
                .with_context(|| format!("native factsHash 不合法: {facts_hash}"))?,
            status: "running".to_string(),
        };
        let resp = self
            .native_http
            .post(self.url(&format!("/v2/jobs/{job_id}/status")))
            .bearer_auth(runner_token)
            .json(&req)
            .send()
            .await
            .context("上报 native status 请求失败")?;
        self.parse_native_ok(resp).await
    }

    /// POST /v2/jobs/:id/result。此刻 wire DTO 尚未携带 failureOrigin；调用方不得用错误文本补造
    /// 调度含义，待协议补齐结构化来源后再扩展本方法参数。
    ///
    /// `manifest`：仅 succeeded 终态需要；携带由 `exec::native_artifact::collect_manifest` 生成的
    /// 同源产物清单，manager 侧校验 jobId/executionId/sourceDigest/factsHash 绑定后才落库。
    /// 失败/取消传 None。
    // ⚠️ **这是压掉，不是修好**（2026-09-01，与 cli/pull.rs 同一决策）：9 个参数、clippy 上限 7，
    // 纯风格问题、无功能缺陷；真修法是把参数收进 struct，要动调用链，风险大于收益。
    // 压掉的理由是「一个永远红的检查等于没有检查」——见 crates/forge-client/src/cli/pull.rs
    // 上方那段完整说明。看到这条 allow 不要理解成「这里没问题」。
    #[allow(clippy::too_many_arguments)]
    pub async fn report_native_result(
        &self,
        runner_token: &str,
        job_id: &str,
        execution_id: &str,
        epoch: u64,
        facts_hash: &str,
        status: NativeResultStatus,
        error: Option<String>,
        manifest: Option<PostNativeJobResultRequestManifest>,
    ) -> Result<NativeReportOutcome> {
        let req = PostNativeJobResultRequest {
            epoch,
            execution_id: execution_id
                .parse::<PostNativeJobResultRequestExecutionId>()
                .with_context(|| format!("native executionId 不合法: {execution_id}"))?,
            facts_hash: facts_hash
                .parse::<PostNativeJobResultRequestFactsHash>()
                .with_context(|| format!("native factsHash 不合法: {facts_hash}"))?,
            status: status.into(),
            error,
            manifest,
        };
        let resp = self
            .native_http
            .post(self.url(&format!("/v2/jobs/{job_id}/result")))
            .bearer_auth(runner_token)
            .json(&req)
            .send()
            .await
            .context("上报 native result 请求失败")?;
        self.observe_native_manager_protocol(resp.headers())?;
        let status = resp.status();
        let bytes = resp.bytes().await.context("读取 native v2 result 响应体失败")?;
        if status.is_success() {
            let parsed: PostNativeJobResultResponse = serde_json::from_slice(&bytes).with_context(|| {
                format!("native v2 result 响应体不符合协议（body={}）", String::from_utf8_lossy(&bytes))
            })?;
            return Ok(NativeReportOutcome::Accepted(parsed));
        }

        let env: ErrorEnvelope = serde_json::from_slice(&bytes).unwrap_or(ErrorEnvelope { code: None, error: None });
        if status.is_client_error() {
            // 🔴 4xx 是 manager 的**终局判断**，重试同一个请求不会有不同结果——这条分类不是
            // 为了把日志写好看，是为了让调用方**能停下来**：native runner 只有 1 个 slot，
            // 而 `report_native_result_until_settled` 要等 accepted 才返回，`Backoff` 封顶 60s
            // 且永不放弃。曾经这里跟其它非 2xx 一样只返回 `Err`，于是"产物清单超过 manager
            // 全局 5MiB 请求体上限(413)"这种**永远不会自愈**的拒绝，会把这台机器静默占死——
            // 心跳照常被接受、管理页照常在线（`docs/testing/09` §㊽ 的形状）。分类依据与
            // `register`/`report_result`（本文件 `RegisterOutcome`/`ReportResultOutcome`）同源。
            return Ok(NativeReportOutcome::PermanentlyRejected {
                status: status.as_u16(),
                code: env.code,
                message: env.error.unwrap_or_else(|| String::from_utf8_lossy(&bytes).to_string()),
            });
        }
        Err(anyhow!("manager native v2 返回 {status}（code={:?}）: {}", env.code, env.error.unwrap_or_else(|| String::from_utf8_lossy(&bytes).to_string())))
    }

    /// POST /v1/auth/verify —— 入站同步组鉴权用（`api/auth.rs::ProjectAuth`）：runner 自己
    /// 没有 token 表，`project_token` 的真相在 manager 的 tokens 表里，所以每次（未命中本地
    /// 缓存时）出站问一次（docs/runner/02「鉴权模型」）。manager 侧路由已经实现
    /// （`manager/src/routes/auth.ts`），这条不再是"打到一个不存在的端点"的状态。
    ///
    /// `runner_token`：这条端点在 [design/02](../../../docs/design/02-组件与通信协议.md) 的
    /// 端点总览里归在"runner → manager（Bearer runner_token）"一组——跟心跳/领活/上报同一套
    /// 鉴权，不是匿名开放的（否则等于谁都能拿它当 project_token 验证器随便探）。
    ///
    /// 【区分 401 与其它失败，reviewer 核对 auth-verify-contract.md 时指出的真缺口】旧版本
    /// 把任何非 2xx 都当同一类 `Err` 处理——`ProjectAuth::verify()`（`api/auth.rs`）因此没法
    /// 区分"manager 明确说这个 token 无效（该负缓存）"和"这次问不到 manager（网络抖动/
    /// manager 重启/协议不匹配，不该负缓存）"。**负缓存的前提是"问到了一个确定的答案"**——
    /// 拿一次网络故障去负缓存一个可能完全合法的 token，会让这个 token 在接下来 10s 内被
    /// 无辜拒绝，比"多问 manager 几次"更糟。所以这里精确判 `401`（文档唯一给出的 client
    /// error 语义），不用宽泛的 `is_client_error()`——manager 版本不匹配时的 404 之类都应该
    /// 落进 `Err`（瞬时/未知），不应该被当成"这个 token 确实无效"。
    ///
    /// 【2026-08-25 改名】这个方法原名 `verify_device_token`——HTTP 数据面兜底路径
    /// （`api/auth.rs` 的 `ProjectAuth`）现在校验的是 project token，不是 device token
    /// （身份模型改造 457fc96 早就把 client 发的 Bearer token 换成了 project token，这个方法
    /// 名字没跟上）。方法体本身是透传，manager 侧 `/v1/auth/verify` 当前只接受 page/project
    /// 两种 kind，所以名字改成中性的 `verify_token` 更准确。
    pub async fn verify_token(
        &self,
        runner_token: &str,
        project_token: &str,
    ) -> Result<AuthVerifyOutcome> {
        let token = project_token
            .parse::<AuthVerifyRequestToken>()
            .context("project_token 为空，不是合法的 AuthVerifyRequest.token")?;
        let resp = self
            .http
            .post(self.url("/v1/auth/verify"))
            .bearer_auth(runner_token)
            .json(&AuthVerifyRequest { token })
            .send()
            .await
            .context("校验 project_token 请求失败（网络，视为瞬时，不应负缓存）")?;
        self.observe_manager_protocol(resp.headers());
        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED {
            return Ok(AuthVerifyOutcome::BadToken);
        }
        let parsed: AuthVerifyResponse = self.parse_ok(resp).await?;
        Ok(AuthVerifyOutcome::Verified(parsed))
    }

    /// POST /v1/reservations/verify —— `reserve` 端点步骤①（`api/sync.rs::reserve`）：
    /// "不能只信 client 自报，否则任何持 device token 的人都能冻结别人的 workspace"
    /// （docs/runner/02:150）。manager 是这次 reservation 的权威记录方（会话锚在
    /// `manager/src/core/model/reducer.ts::handleRegisterReservation`），runner 这一步只是
    /// 把 client 自称的身份交给 manager 核验+登记。
    ///
    /// 【分类依据：跟 `verify_token` 同一套"确定答案 vs 没问到答案"的区分，但这里
    /// 的"确定答案"不止 401 一种】manager 侧 `handleRegisterReservation` 会按不同原因拒绝
    /// （`BAD_JOB_SECRET`/`WRONG_RUNNER`/`JOB_NOT_FOUND`/`WRONG_STATE`，见该函数），
    /// docs/runner/02 对 reserve 端点的要求是"原样透传其判定"——调用方（`api/sync.rs::reserve`）
    /// 要把 manager 给出的 status/code/message 原样转给 client，不是这里替 client 预先
    /// 决定"只有 401 才算数、其余归到一类"。所以这里但凡 manager 给出了 4xx，都算"确定答案"
    /// （`Rejected`），只有网络失败/5xx 才是"没问到"（`Err`，瞬时，reserve handler 据此
    /// 返回一个"稍后重试"性质的响应，而不是把 manager 的判断当场编造出来）。
    pub async fn verify_reservation(
        &self,
        runner_token: &str,
        req: VerifyReservationRequest,
    ) -> Result<VerifyReservationOutcome> {
        let resp = self
            .http
            .post(self.url("/v1/reservations/verify"))
            .bearer_auth(runner_token)
            .json(&req)
            .send()
            .await
            .context("核验 reservation 请求失败（网络，视为瞬时）")?;
        self.observe_manager_protocol(resp.headers());
        let status = resp.status();
        let bytes = resp.bytes().await.context("读取响应体失败")?;

        if status.is_success() {
            let parsed: VerifyReservationResponse =
                serde_json::from_slice(&bytes).with_context(|| {
                    format!(
                        "响应体不符合协议（body={}）",
                        String::from_utf8_lossy(&bytes)
                    )
                })?;
            return Ok(VerifyReservationOutcome::Ok(parsed));
        }

        let env: ErrorEnvelope = serde_json::from_slice(&bytes).unwrap_or(ErrorEnvelope {
            code: None,
            error: None,
        });
        if status.is_client_error() {
            Ok(VerifyReservationOutcome::Rejected {
                status: status.as_u16(),
                code: env.code,
                message: env
                    .error
                    .unwrap_or_else(|| String::from_utf8_lossy(&bytes).to_string()),
            })
        } else {
            Err(anyhow!(
                "manager 返回 {status}（code={:?}，视为瞬时错误）: {}",
                env.code,
                env.error
                    .unwrap_or_else(|| String::from_utf8_lossy(&bytes).to_string())
            ))
        }
    }

    /// D 档 T12：GET /v1/runners/me/network-parameters——拿 relay URLs / capability 公钥 /
    /// data plane wire version（13-02 §6.3）。Manager 是部署网络参数真相，relay URL 不写在
    /// runner.toml（13-04 §4.1）。
    #[allow(dead_code)] // network/capability.rs 与 network/mod.rs 已调用；属性仅覆盖按平台裁剪的目标
    pub async fn runner_network_parameters(&self, runner_token: &str) -> Result<NetworkParametersResponse> {
        let resp = self
            .http
            .get(self.url("/v1/runners/me/network-parameters"))
            .bearer_auth(runner_token)
            .send()
            .await
            .context("请求 network-parameters 失败（网络，视为瞬时）")?;
        self.parse_ok(resp).await
    }

    /// D 档 T12：POST /v1/runners/me/network/challenge——拿一个绑定 challenge（13-02 §6.3）。
    pub async fn network_challenge(&self, runner_token: &str) -> Result<NetworkChallengeResponse> {
        let resp = self
            .http
            .post(self.url("/v1/runners/me/network/challenge"))
            .bearer_auth(runner_token)
            .send()
            .await
            .context("请求 network challenge 失败（网络，视为瞬时）")?;
        self.parse_ok(resp).await
    }

    /// D 档 T12：PUT /v1/runners/me/network-endpoint——验 proof 并绑定 Endpoint（13-02 §6.3）。
    pub async fn bind_network_endpoint(
        &self,
        runner_token: &str,
        req: BindNetworkEndpointRequest,
    ) -> Result<BindNetworkEndpointResponse> {
        let resp = self
            .http
            .put(self.url("/v1/runners/me/network-endpoint"))
            .bearer_auth(runner_token)
            .json(&req)
            .send()
            .await
            .context("绑定 network endpoint 失败（网络，视为瞬时）")?;
        self.parse_ok(resp).await
    }

    /// D 档 T12：PUT /v1/runners/me/network-address——上报当前 Endpoint descriptor（13-02 §6.3）。
    /// 响应是空 ack（`updateNetworkAddress.res = z.object({})`）。请求体 schema 是
    /// `updateNetworkAddress.req = endpointDescriptor`，manager 侧注册表里命名为独立的
    /// `UpdateNetworkAddressRequest`，但字段与 `EndpointDescriptor` 完全一致（endpointId/relayUrls/
    /// directAddresses/dataPlaneVersions/updatedAt）——T09 落地后仍是这个别名关系，所以这里直接
    /// 用 `EndpointDescriptor`，wire 等价，无需单独类型。
    pub async fn update_network_address(&self, runner_token: &str, descriptor: EndpointDescriptor) -> Result<()> {
        let resp = self
            .http
            .put(self.url("/v1/runners/me/network-address"))
            .bearer_auth(runner_token)
            .json(&descriptor)
            .send()
            .await
            .context("上报 network address 失败（网络，视为瞬时）")?;
        self.parse_ok::<serde_json::Value>(resp).await.map(|_| ())
    }

    pub async fn report_status(
        &self,
        runner_token: &str,
        job_id: &str,
        execution_id: &str,
        status: RunnerReportStatus,
    ) -> Result<PostJobStatusResponse> {
        let execution_id_field = execution_id
            .parse::<PostJobStatusRequestExecutionId>()
            .with_context(|| format!("executionId 不合法: {execution_id}"))?;
        let (status, phase) = match status {
            RunnerReportStatus::Running => (
                PostJobStatusRequestStatus::Running,
                Some(ActivePhase::Running.as_wire_str().to_string()),
            ),
            RunnerReportStatus::ImageBuild => (
                PostJobStatusRequestStatus::Assigned,
                Some(ActivePhase::ImageBuild.as_wire_str().to_string()),
            ),
            RunnerReportStatus::Collecting => (
                PostJobStatusRequestStatus::Running,
                Some(ActivePhase::Collecting.as_wire_str().to_string()),
            ),
        };
        let req = PostJobStatusRequest {
            execution_id: execution_id_field,
            phase,
            status,
        };
        let resp = self
            .http
            .post(self.url(&format!("/v1/jobs/{job_id}/status")))
            .bearer_auth(runner_token)
            .json(&req)
            .send()
            .await
            .context("上报 status 请求失败")?;
        self.parse_ok(resp).await
    }

    /// 【区分瞬时失败与永久拒绝，reviewer 的失败路径审计发现】旧版本把任何非 2xx 都当同一类
    /// `Err` 处理，`report_result_until_accepted` 因此对 4xx（manager 已经明确拒绝，比如
    /// `ALREADY_TERMINAL`——内容不同的重复终态上报、或 `JOB_NOT_FOUND`）也无限退避重试：
    /// 同样的请求体只会得到同样的拒绝，永远重试没有意义，job 会卡在 manager 侧出不来，
    /// 而 runner 这边毫无察觉地一直在做无用功。
    ///
    /// 分类依据：网络错误（连不上/超时）和 5xx 视为**瞬时**，退避重试；4xx 视为**永久**，
    /// manager 已经就这个请求给出了终局判断，不重试，只记一条 ERROR（把"静默卡死"变成
    /// "可查的日志行"）。
    pub async fn report_result(
        &self,
        runner_token: &str,
        job_id: &str,
        req: PostJobResultRequest,
    ) -> Result<ReportResultOutcome> {
        let resp = self
            .http
            .post(self.url(&format!("/v1/jobs/{job_id}/result")))
            .bearer_auth(runner_token)
            .json(&req)
            .send()
            .await
            .context("上报 result 请求失败（网络，视为瞬时）")?;
        self.observe_manager_protocol(resp.headers());
        let status = resp.status();
        let bytes = resp.bytes().await.context("读取响应体失败")?;

        if status.is_success() {
            let parsed: PostJobResultResponse =
                serde_json::from_slice(&bytes).with_context(|| {
                    format!(
                        "响应体不符合协议（body={}）",
                        String::from_utf8_lossy(&bytes)
                    )
                })?;
            return Ok(ReportResultOutcome::Accepted(parsed));
        }

        let env: ErrorEnvelope = serde_json::from_slice(&bytes).unwrap_or(ErrorEnvelope {
            code: None,
            error: None,
        });
        if status.is_client_error() {
            // 4xx：manager 的终局判断，不可通过重试改变结果。
            Ok(ReportResultOutcome::PermanentlyRejected {
                status: status.as_u16(),
                code: env.code,
                message: env
                    .error
                    .unwrap_or_else(|| String::from_utf8_lossy(&bytes).to_string()),
            })
        } else {
            // 5xx / 其它：当瞬时错误处理，走 Err 触发退避重试。
            Err(anyhow!(
                "manager 返回 {status}（code={:?}，视为瞬时错误，将重试）: {}",
                env.code,
                env.error
                    .unwrap_or_else(|| String::from_utf8_lossy(&bytes).to_string())
            ))
        }
    }

    /// result 上报必达（docs/runner/02）：网络/5xx 失败后指数退避无限重试；4xx 永久拒绝时
    /// 放弃重试并大声记录（见 `report_result` 的分类依据）。
    ///
    /// 返回 `None` 表示被永久拒绝——调用方（`exec/mod.rs`）据此决定是否清理本地 pending 文件：
    /// 永久拒绝同样要清理，继续留着只会让它在每次重启时被原样重放、重复撞见同一个永久拒绝。
    pub async fn report_result_until_accepted(
        &self,
        runner_token: &str,
        job_id: &str,
        req: PostJobResultRequest,
    ) -> Option<PostJobResultResponse> {
        let mut backoff = Backoff::new();
        loop {
            match self.report_result(runner_token, job_id, req.clone()).await {
                Ok(ReportResultOutcome::Accepted(r)) => return Some(r),
                Ok(ReportResultOutcome::PermanentlyRejected {
                    status,
                    code,
                    message,
                }) => {
                    tracing::error!(
                        job_id,
                        status,
                        code = ?code,
                        message,
                        "manager 永久拒绝这次 result 上报，放弃重试——这个 job 会卡在 manager 侧，\
                         需要人工介入（force-release / 核对协议是否漂移）"
                    );
                    return None;
                }
                Err(err) => {
                    tracing::warn!(job_id, error = %err, "上报 result 失败，退避重试");
                    backoff.wait_and_grow().await;
                }
            }
        }
    }
}

/// `POST /v2/jobs/:id/result` 的结果分类，与 [`ReportResultOutcome`] / [`RegisterOutcome`]
/// 同一套依据：**4xx = manager 明确拒了这次请求（重试不会有不同结果）；5xx/网络 = 没问到答案
/// （该退避重试）**。两类必须分开，见 `report_native_result` 里那段"永不放弃的退避循环 +
/// 只有 1 个 slot"的说明。
#[derive(Debug)]
pub enum NativeReportOutcome {
    Accepted(PostNativeJobResultResponse),
    /// HTTP 4xx（含 `413 TOO_LARGE`）。manager 侧 `native_jobs.status` 停在原态，**没有任何人
    /// fence 这次执行**——所以调用方不能像处理 stale 那样直接放手，见
    /// `native::loop_::report_native_result_until_settled` 的补救分支。
    PermanentlyRejected {
        status: u16,
        code: Option<String>,
        message: String,
    },
}

pub enum ReportResultOutcome {
    Accepted(PostJobResultResponse),
    /// HTTP 4xx：manager 的终局判断，重试不会有不同结果。
    PermanentlyRejected {
        status: u16,
        code: Option<String>,
        message: String,
    },
}

/// `register` 的结果——跟 [`ReportResultOutcome`] 同一套分类依据（见 `register` 的文档注释）。
#[derive(Debug)]
pub enum RegisterOutcome {
    Accepted(RegisterRunnerResponse),
    /// native v2 注册成功——响应 DTO 与 v1 同形（runnerId/runnerToken），但来自 `/v2/runners/register`。
    AcceptedNative(
        forge_proto::generated::register_native_runner_response::RegisterNativeRunnerResponse,
    ),
    /// HTTP 4xx：`409 NAME_TAKEN`（最常见）或 `401 BAD_BOOTSTRAP`——manager 的终局判断，
    /// 同一份请求重试不会有不同结果，需要人介入（改 name / 换 bootstrap key / 去页面删旧
    /// runner）。**不代表"永远不会恢复"**：一旦操作员做了对应的事，下一次重试自然会成功，
    /// 所以调用方（`register_with_backoff`）该做的是"响亮地报错但继续重试"，不是放弃或崩溃。
    PermanentlyRejected {
        status: u16,
        code: Option<String>,
        message: String,
    },
}

/// `verify_token` 的结果——区分"确定的答案"和"没问到"，见该方法的文档注释。
/// 只有 `Verified`/`BadToken` 是确定答案，适合 `ProjectAuth` 拿去做负缓存；网络错误/
/// manager 不可达走 `Err`，不经过这个枚举。
pub enum AuthVerifyOutcome {
    Verified(AuthVerifyResponse),
    /// manager 明确回了 401——token 不存在 / 已吊销 / 不是 device、page 类型
    /// （docs/manager/02:391，收窄语义见 `routes/auth.ts`）。
    BadToken,
}

/// `verify_reservation` 的结果——见该方法的文档注释：这里的"确定答案"覆盖 manager 给出的
/// 任意 4xx（不止一个码），因为 reserve 端点的协议要求是原样透传，不是收窄成一个固定分类。
pub enum VerifyReservationOutcome {
    Ok(VerifyReservationResponse),
    /// manager 给出的任意 4xx 判定，原样保留 status/code/message 供调用方透传。
    Rejected {
        status: u16,
        code: Option<String>,
        message: String,
    },
}

#[derive(Debug, Clone, Copy)]
pub enum ActivePhase {
    ImageBuild,
    Running,
    Collecting,
}

impl ActivePhase {
    /// 2026-08-30：wire 上的 phase 字段已从 typify 生成的 enum 放宽为裸 `String`（见
    /// schema/common.ts::runnerPhaseInput 的注释——滚动升级混部期新值不该让 manager 直接拒绝
    /// 整条请求）。这里手写字面量而不是委托给已删除的生成枚举，值域与 manager
    /// `common.ts::runnerPhase` 保持一致，改动一侧记得同步另一侧。
    fn as_wire_str(self) -> &'static str {
        match self {
            ActivePhase::ImageBuild => "image-build",
            ActivePhase::Running => "running",
            ActivePhase::Collecting => "collecting",
        }
    }
}

impl From<&ActivePhase> for String {
    fn from(value: &ActivePhase) -> Self {
        value.as_wire_str().to_string()
    }
}

pub enum RunnerReportStatus {
    Running,
    ImageBuild,
    Collecting,
}

/// native v2 当前 result DTO 的三种终态。failureOrigin 尚未进入该 DTO，不能在 runner 用错误文本
/// 猜测调度语义；接口补齐前这只是 wire status 的显式映射。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeResultStatus {
    Succeeded,
    Failed,
    Canceled,
}

impl From<NativeResultStatus> for PostNativeJobResultRequestStatus {
    fn from(value: NativeResultStatus) -> Self {
        match value {
            NativeResultStatus::Succeeded => Self::Succeeded,
            NativeResultStatus::Failed => Self::Failed,
            NativeResultStatus::Canceled => Self::Canceled,
        }
    }
}

pub fn job_result_status_from_str(s: &str) -> Result<PostJobResultRequestStatus> {
    match s {
        "succeeded" => Ok(PostJobResultRequestStatus::Succeeded),
        "failed" => Ok(PostJobResultRequestStatus::Failed),
        "canceled" => Ok(PostJobResultRequestStatus::Canceled),
        other => Err(anyhow!("未知的 result status: {other}")),
    }
}

pub fn execution_id_field(execution_id: &str) -> Result<PostJobResultRequestExecutionId> {
    execution_id
        .parse::<PostJobResultRequestExecutionId>()
        .with_context(|| format!("executionId 不合法: {execution_id}"))
}

/// `telemetry::Sample` → wire `TelemetrySamplesRequestSamplesItem`。
///
/// 🔴 **status/value/errorCode 的对应关系是 wire 契约本身**（`manager/schema/telemetry.ts`
/// 的 `superRefine`）：status=ok 时 value 必须存在、errorCode 必须缺席；非 ok 时相反。
/// 这里没有走运行时校验再报错——`SampleStatus` 枚举本身就是穷尽的判别联合，四个分支
/// 各自只能构造出符合契约的那一种组合，**类型系统保证不了 wire 端的 superRefine，
/// 但保证了这里不会手滑拼出一个违反它的组合**（比如 ok 却忘了填 value）。
fn to_wire_telemetry_sample(sample: &crate::telemetry::Sample) -> Result<TelemetrySamplesRequestSamplesItem> {
    use crate::telemetry::SampleStatus;

    // 值本身走 `Sample::value()`——它是"非 ok 时值必须缺席"这条不变式在 mod.rs 里
    // 唯一做成方法的地方（不靠调用方手动 match 自觉）。status 字符串与 errorCode 仍需
    // match：`value()` 只回答"有没有值"，不回答"这条该标成 ok/failed/unsupported 里的哪个"。
    let value = sample.value().map(|v| serde_json::json!(v));
    let (status, error_code): (&str, Option<String>) = match &sample.status {
        SampleStatus::Ok(_) => ("ok", None),
        SampleStatus::Failed(code) => ("failed", Some(code.clone())),
        SampleStatus::Unsupported(code) => ("unsupported", Some(code.clone())),
    };

    Ok(TelemetrySamplesRequestSamplesItem {
        age_ms: i64::try_from(sample.age_ms).with_context(|| format!("ageMs 超出 i64 范围: {}", sample.age_ms))?,
        aggregation: sample
            .aggregation
            .parse::<TelemetrySamplesRequestSamplesItemAggregation>()
            .with_context(|| format!("aggregation 不合法: {}", sample.aggregation))?,
        collector_epoch: sample
            .collector_epoch
            .parse::<TelemetrySamplesRequestSamplesItemCollectorEpoch>()
            .with_context(|| format!("collectorEpoch 不合法: {}", sample.collector_epoch))?,
        definition_id: sample
            .definition_id
            .parse::<TelemetrySamplesRequestSamplesItemDefinitionId>()
            .with_context(|| format!("definitionId 不合法: {}", sample.definition_id))?,
        definition_revision: std::num::NonZeroU64::new(sample.definition_revision)
            .ok_or_else(|| anyhow!("definitionRevision 必须 >0（instanceId={}）", sample.instance_id))?,
        error_code: error_code
            .map(|code| {
                code.parse::<TelemetrySamplesRequestSamplesItemErrorCode>()
                    .with_context(|| format!("errorCode 不合法: {code}"))
            })
            .transpose()?,
        instance_id: sample
            .instance_id
            .parse::<TelemetrySamplesRequestSamplesItemInstanceId>()
            .with_context(|| format!("instanceId 不合法: {}", sample.instance_id))?,
        sample_seq: sample.sample_seq,
        scope: sample
            .scope
            .parse::<TelemetrySamplesRequestSamplesItemScope>()
            .with_context(|| format!("scope 不合法: {}", sample.scope))?,
        status: status
            .parse::<TelemetrySamplesRequestSamplesItemStatus>()
            .with_context(|| format!("status 不合法: {status}"))?,
        value,
        window_ms: std::num::NonZeroU64::new(sample.window_ms)
            .ok_or_else(|| anyhow!("windowMs 必须 >0（instanceId={}）", sample.instance_id))?,
    })
}

#[cfg(test)]
mod tests {

    /// 🔴 #14 / 32 号 §七：`job.execution-plan.v1` 是**运行期**决定的（执行器 + D2 自检），
    /// 不是编译期常量。这条钉的是 `declared_capabilities` 这个纯函数本身：运行期追加的部分
    /// 真的进了拼接结果，且 optional 段排在最后。
    /// ⚠️ 它**钉不住接线**：本用例直接调用 `declared_capabilities`，而全部用例里
    /// `with_timeout` 的 `additional_capabilities` 传的都是 `&[]` ⇒ 把 `with_timeout` 里那处
    /// 调用换成 `declared_capabilities(&[])`（"自检过了也照样不宣称"）不会有任何用例变红
    /// （2026-09-13 全 crate 实测零红灯）。要覆盖那条接线，需要一条以
    /// `new_with_capabilities(_, &["job.execution-plan.v1"])` 构造并断言 header 的用例。
    #[test]
    fn declared_capabilities_includes_the_runtime_additions_and_keeps_the_optional_last() {
        assert_eq!(
            declared_capabilities(&[]),
            "job.relay.client.v1,iroh-data-v1,runner-telemetry-v1,runner-lifecycle-v1",
            "不追加任何能力时，取值必须与 header 断言逐字一致——新增 optional 能力后必须同步更新这里"
        );
        assert_eq!(
            declared_capabilities(&["job.execution-plan.v1"]),
            "job.relay.client.v1,job.execution-plan.v1,iroh-data-v1,runner-telemetry-v1,runner-lifecycle-v1",
            "D2 自检通过时要真的宣称计划能力；漏掉它 = manager 永远不派计划 job（功能静默失效）"
        );
    }
    use super::*;
    use tokio::net::TcpListener;

    /// 回归测试：`register`/`heartbeat`/`report_status`/`report_result` 原来用裸
    /// `Client::new()`（reqwest 默认永不超时）——一个"TCP 连接建立了，但对端既不响应也不
    /// 发 RST/FIN"的场景（被墙/被静默丢弃的连接，不需要任何代码 bug）就能让 `.send().await`
    /// 永久挂起，且没有任何日志，跟这次排查的"runner 静默"是同一类症状。
    ///
    /// 这里起一个只 `accept()`、从不回任何字节的 TCP 监听模拟这种对端，验证 `heartbeat()`
    /// 会在配置的超时内返回 `Err`，而不是无限期挂起——外层套了一个独立的 5s 保险丝：
    /// 如果超时配置没生效，`heartbeat()` 会一直挂着，保险丝会先触发并让测试失败报出
    /// 明确原因，不会让 `cargo test` 直接卡死。
    #[tokio::test(flavor = "multi_thread")]
    async fn heartbeat_times_out_instead_of_hanging_forever() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("绑定本地端口失败");
        let addr = listener.local_addr().expect("读取本地地址失败");

        tokio::spawn(async move {
            // 接住每一条连接但永久持有、不写回任何字节——不能让 socket 被 drop，
            // 否则对端会看到连接关闭（RST/FIN），不是我们要模拟的"悬而不决"场景。
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });

        let client =
            ManagerClient::with_timeout(format!("http://{addr}"), Duration::from_millis(300), &[]);

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            client.heartbeat("test-token", 1, &[], 50.0, 1_000_000, &[]),
        )
        .await
        .expect(
            "heartbeat() 应该在配置的超时内返回（不管 Ok/Err），而不是被外层 5s 保险丝杀掉——\
                 触发保险丝就说明底层 Client 超时没生效，请求在无限期挂起",
        );

        assert!(
            result.is_err(),
            "对端建立连接后完全不响应时，heartbeat() 应该因为请求超时返回 Err"
        );
    }

    /// #58：所有 runner→manager HTTP 请求都必须自动携带本二进制实际消费的控制面 manifest。
    /// 这里故意走真实 `heartbeat()` 而不是直接检查 `Client::default_headers`：后者只能证明配置
    /// 被塞进 builder，不能证明 reqwest 真正把它写到了线上请求；同时用 manager 回传的 header
    /// 覆盖 runner 端的 observe 分支。
    #[tokio::test]
    async fn heartbeat_sends_control_protocol_headers_and_observes_manager_headers() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::sync::oneshot;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("绑定本地端口失败");
        let addr = listener.local_addr().expect("读取本地地址失败");
        let (headers_tx, headers_rx) = oneshot::channel::<String>();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("接收 runner 请求失败");
            let mut buf = Vec::new();
            let mut chunk = [0u8; 1024];
            let headers_end = loop {
                let n = socket.read(&mut chunk).await.expect("读取请求失败");
                assert!(n > 0, "runner 在发送完整请求头前关闭了连接");
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let header_text = String::from_utf8_lossy(&buf[..headers_end]).to_string();
            let _ = headers_tx.send(header_text);
            let body = r#"{"cancelJobIds":[],"reclaimWanted":false,"reclaimTargets":[],"activeReservations":[]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{MANAGER_DIGEST_HEADER}: {CONTROL_PROTOCOL_DIGEST}\r\n{MANAGER_REVISION_HEADER}: {CONTROL_PROTOCOL_REVISION}\r\n{MANAGER_MIN_PEER_REVISION_HEADER}: {CONTROL_PROTOCOL_MIN_PEER_REVISION}\r\nConnection: close\r\n\r\n{body}",
                body.len(),
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("写入假 manager 响应失败");
            socket.shutdown().await.expect("关闭假 manager 连接失败");
        });

        let client = ManagerClient::new(format!("http://{addr}"));
        let response = client
            .heartbeat("test-runner-token", 1, &[], 50.0, 1_000_000, &[])
            .await
            .expect("带协议 header 的 heartbeat 应该成功");
        assert!(!response.reclaim_wanted);

        let headers = headers_rx
            .await
            .expect("假 manager 应该收到 runner 请求")
            .to_ascii_lowercase();
        assert!(headers.contains(&format!(
            "{}: {}",
            RUNNER_DIGEST_HEADER.to_ascii_lowercase(),
            CONTROL_PROTOCOL_DIGEST
        )));
        assert!(headers.contains(&format!(
            "{}: {}",
            RUNNER_REVISION_HEADER.to_ascii_lowercase(),
            CONTROL_PROTOCOL_REVISION
        )));
        assert!(headers.contains(&format!(
            "{}: {}",
            RUNNER_MIN_PEER_REVISION_HEADER.to_ascii_lowercase(),
            CONTROL_PROTOCOL_MIN_PEER_REVISION
        )));
        assert!(headers.contains(&format!(
            "{}: {}",
            RUNNER_TUNNEL_WIRE_VERSION_HEADER.to_ascii_lowercase(),
            TUNNEL_WIRE_VERSION
        )));
        // D 档 T05 / T5 + runner-lifecycle-v1：能力名 header 同时含 per-job 与 optional。
        assert!(headers.contains(&format!(
            "{}: job.relay.client.v1,iroh-data-v1,runner-telemetry-v1,runner-lifecycle-v1",
            RUNNER_CAPABILITIES_HEADER.to_ascii_lowercase(),
        )));
        // optional capability 的 digest header：BTreeMap 按 key 字母序排列
        // （iroh-data-v1 < runner-lifecycle-v1 < runner-telemetry-v1）。注意 `headers` 已
        // to_ascii_lowercase，base64url 大小写敏感，digests_b64 也要小写再比对。
        let iroh_digest = optional_capability_digest("iroh-data-v1").expect("iroh-data-v1 应有 digest");
        let lifecycle_digest = optional_capability_digest("runner-lifecycle-v1").expect("runner-lifecycle-v1 应有 digest");
        let telemetry_digest = optional_capability_digest("runner-telemetry-v1").expect("runner-telemetry-v1 应有 digest");
        let digests_json = serde_json::json!({
            "iroh-data-v1": iroh_digest,
            "runner-lifecycle-v1": lifecycle_digest,
            "runner-telemetry-v1": telemetry_digest
        });
        let digests_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&digests_json).expect("digests 序列化不会失败"));
        assert!(headers.contains(&format!(
            "{}: {}",
            RUNNER_CAPABILITY_DIGESTS_HEADER.to_ascii_lowercase(),
            digests_b64.to_ascii_lowercase(),
        )));
        assert_eq!(
            client
                .manager_protocol_observation
                .lock()
                .expect("manager protocol observation 锁不应中毒")
                .as_ref(),
            Some(&ManagerProtocolObservation::Compatible),
            "runner 应把 manager 的匹配 headers 记录为 compatible，而不是只发不收"
        );
    }

    /// native v2 必须使用独立的三枚协商 header，不能携带 Docker baseline header。否则看似请求
    /// 成功，manager 实际不会把 runner 记为 native-compatible，后续永远拿不到 native job。
    #[tokio::test]
    async fn native_poll_sends_only_native_protocol_headers_and_observes_manager_headers() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::sync::oneshot;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口失败");
        let addr = listener.local_addr().expect("读取本地地址失败");
        let (headers_tx, headers_rx) = oneshot::channel::<String>();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("接收 native runner 请求失败");
            let mut buf = Vec::new();
            let mut chunk = [0u8; 1024];
            let headers_end = loop {
                let n = socket.read(&mut chunk).await.expect("读取 native 请求失败");
                assert!(n > 0, "native runner 在发送完整请求头前关闭连接");
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let header_text = String::from_utf8_lossy(&buf[..headers_end]).to_string();
            let _ = headers_tx.send(header_text);
            let body = r#"{"jobId":"job_nativehttp0001","executionId":"exe_nativehttp0001","jobSecret":"secret","projectId":"prj_nativehttp0001","project":"ios/project","workspaceTag":null,"target":"ios.preflight","simulatorHostArch":null,"selectedRunnerEpoch":1,"selectedFactsHash":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","nativeTargetCatalogRevision":"catalog-r1","wrapperDigest":"sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{MANAGER_NATIVE_DIGEST_HEADER}: {NATIVE_CONTROL_PROTOCOL_DIGEST}\r\n{MANAGER_NATIVE_REVISION_HEADER}: {NATIVE_CONTROL_PROTOCOL_REVISION}\r\n{MANAGER_NATIVE_MIN_PEER_REVISION_HEADER}: {NATIVE_CONTROL_PROTOCOL_MIN_PEER_REVISION}\r\nConnection: close\r\n\r\n{body}",
                body.len(),
            );
            socket.write_all(response.as_bytes()).await.expect("写入 native 假 manager 响应失败");
        });

        let client = ManagerClient::new(format!("http://{addr}"));
        let job = client
            .poll_next_native_job("native-runner-token")
            .await
            .expect("带 native 协商 header 的 v2 poll 应成功")
            .expect("200 响应必须解码出 native job");
        assert_eq!(&*job.job_id, "job_nativehttp0001");

        let headers = headers_rx.await.expect("假 manager 应收到 native runner 请求").to_ascii_lowercase();
        assert!(headers.starts_with("get /v2/jobs/next http/1.1"), "native poll 必须走 v2 路径，实际请求: {headers}");
        assert!(headers.contains(&format!(
            "{}: {}",
            RUNNER_NATIVE_DIGEST_HEADER.to_ascii_lowercase(),
            NATIVE_CONTROL_PROTOCOL_DIGEST,
        )));
        assert!(headers.contains(&format!(
            "{}: {}",
            RUNNER_NATIVE_REVISION_HEADER.to_ascii_lowercase(),
            NATIVE_CONTROL_PROTOCOL_REVISION,
        )));
        assert!(headers.contains(&format!(
            "{}: {}",
            RUNNER_NATIVE_MIN_PEER_REVISION_HEADER.to_ascii_lowercase(),
            NATIVE_CONTROL_PROTOCOL_MIN_PEER_REVISION,
        )));
        assert!(
            !headers.contains(&format!("{}:", RUNNER_DIGEST_HEADER.to_ascii_lowercase())),
            "native v2 请求不能混入 Docker v1 digest header：{headers}"
        );
        assert_eq!(
            client
                .native_manager_protocol_observation
                .lock()
                .expect("native manager protocol observation 锁不应中毒")
                .as_ref(),
            Some(&NativeManagerProtocolObservation::Compatible),
            "native runner 必须验证 manager 独立协商 header"
        );
    }

    /// 反例：如果 manager 丢失 v2 协商 header，204“没有任务”也不能被当成正常空转；否则中间
    /// 代理误路由到旧 manager 时，runner 会静默在线却永远没有安全的 native 调度语义。
    #[tokio::test]
    async fn native_poll_rejects_response_without_native_protocol_headers() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口失败");
        let addr = listener.local_addr().expect("读取本地地址失败");
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("接收 native runner 请求失败");
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await.expect("读取 native 请求失败");
            socket
                .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .expect("写入无协商 header 的响应失败");
        });

        let client = ManagerClient::new(format!("http://{addr}"));
        let error = client
            .poll_next_native_job("native-runner-token")
            .await
            .expect_err("native v2 响应缺独立协商 header 必须 fail closed");
        assert!(error.to_string().contains("native v2 控制面协议不兼容"), "实际错误: {error:#}");
    }

    /// 【reviewer 对称核对出的真缺口，已修】`register()` 原来对任何非 2xx 都返回同一类
    /// `Err`，`register_with_backoff`（main.rs）因此没法区分"manager 明确拒绝了这次注册
    /// （409 NAME_TAKEN，结构性错误，需要人介入）"和"这次请求网络抖了一下（该退避重试）"。
    /// 这条测试直接断言分类本身——`register()` 的返回*类型*要对，不是拐个弯通过
    /// `register_with_backoff` 的重试行为去反推（那条路径两种情况下都会重试，测不出区别，
    /// 见 main.rs 里 `register_with_backoff_keeps_retrying_past_permanent_rejection` 的
    /// 文档注释）。
    #[tokio::test]
    async fn register_distinguishes_permanent_rejection_from_transient_failure() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("绑定本地端口失败");
        let addr = listener.local_addr().expect("读取本地地址失败");

        tokio::spawn(async move {
            let mut n = 0;
            while let Ok((mut socket, _)) = listener.accept().await {
                n += 1;
                read_register_test_request(&mut socket).await;
                if n == 1 {
                    write_register_test_response(
                        &mut socket,
                        409,
                        r#"{"error":"name taken","code":"NAME_TAKEN"}"#,
                    )
                    .await;
                } else {
                    write_register_test_response(
                        &mut socket,
                        500,
                        r#"{"error":"boom","code":"INTERNAL"}"#,
                    )
                    .await;
                }
            }
        });

        let client = ManagerClient::new(format!("http://{addr}"));
        let req: RegisterRunnerRequest = serde_json::from_value(serde_json::json!({
            "name": "test-runner",
            "hostname": "test-host",
            "httpUrl": "http://127.0.0.1:7979",
            "labels": [],
            "maxConcurrent": 1,
            "workspaceRoot": "/srv/forge"
        }))
        .expect("构造测试用 RegisterRunnerRequest 失败");

        let first = client.register("test-bootstrap-key", req.clone()).await;
        match first {
            Ok(RegisterOutcome::PermanentlyRejected { status, code, .. }) => {
                assert_eq!(status, 409);
                assert_eq!(code.as_deref(), Some("NAME_TAKEN"));
            }
            other => {
                panic!("409 应该分类成 Ok(RegisterOutcome::PermanentlyRejected)，实际: {other:?}")
            }
        }

        let second = client.register("test-bootstrap-key", req).await;
        assert!(
            second.is_err(),
            "500 应该分类成瞬时错误（Err），实际: {second:?}"
        );
    }

    /// T4 ①：遥测计划拉取的三分类——404（旧 manager，降级）、401/403（认证失败，不冒充
    /// 不支持）、200（正常）必须落进三种不同的返回形态，不能塌成同一个 `Err`。
    async fn respond_telemetry_plan(status: u16, body: &str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口失败");
        let addr = listener.local_addr().expect("读取本地地址失败");
        let status_owned = status;
        let body_owned = body.to_string();
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                read_register_test_request(&mut socket).await;
                write_register_test_response(&mut socket, status_owned, &body_owned).await;
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn fetch_telemetry_plan_404时是ok_none_不是err() {
        // 🔴 反证的另一半（下面 401/403 那条）证明"不是所有非 2xx 都会被吞成 None"；
        // 这条证明"404 具体是 Ok(None) 不是 Err"——两条合起来才真正测到分类逻辑本身，
        // 单独任何一条都可能被一个"404/401/403 全塌成同一个结果"的错误实现蒙混过去。
        let base_url = respond_telemetry_plan(404, r#"{"error":"not found"}"#).await;
        let client = ManagerClient::new(base_url);
        let result = client.fetch_telemetry_plan("test-token").await;
        match result {
            Ok(None) => {}
            other => panic!("404 应该分类成 Ok(None)（旧 manager 降级，不是错误），实际: {other:?}"),
        }
    }

    #[tokio::test]
    async fn counterproof_fetch_telemetry_plan_401不冒充404() {
        let base_url = respond_telemetry_plan(401, r#"{"error":"token invalid","code":"AUTH_FAILED"}"#).await;
        let client = ManagerClient::new(base_url);
        let result = client.fetch_telemetry_plan("test-token").await;
        match result {
            Err(err) => assert!(
                err.to_string().contains("401") || err.to_string().contains("认证失败"),
                "401 的错误信息应该能看出是认证失败，不是一条无信息量的通用错误: {err}"
            ),
            Ok(outcome) => panic!("401 不得被当作「manager 不支持」处理成 Ok，实际: {outcome:?}"),
        }
    }

    #[tokio::test]
    async fn counterproof_fetch_telemetry_plan_403同样不冒充404() {
        let base_url = respond_telemetry_plan(403, r#"{"error":"forbidden","code":"AUTH_FAILED"}"#).await;
        let client = ManagerClient::new(base_url);
        let result = client.fetch_telemetry_plan("test-token").await;
        assert!(result.is_err(), "403 必须是 Err，不得被当作 Ok(None)（manager 不支持）");
    }

    #[tokio::test]
    async fn fetch_telemetry_plan_200时解析出真实计划() {
        let body = r#"{"version":1,"revision":"p000000000000","pollIntervalMs":30000,"instances":[]}"#;
        let base_url = respond_telemetry_plan(200, body).await;
        let client = ManagerClient::new(base_url);
        let plan = client.fetch_telemetry_plan("test-token").await.expect("200 应该成功解析").expect("200 应该是 Some");
        assert_eq!(plan.instances.len(), 0);
        assert_eq!(u64::from(plan.poll_interval_ms), 30_000);
    }

    #[tokio::test]
    async fn fetch_telemetry_plan_500时是err_视为瞬时() {
        let base_url = respond_telemetry_plan(500, r#"{"error":"boom"}"#).await;
        let client = ManagerClient::new(base_url);
        let result = client.fetch_telemetry_plan("test-token").await;
        assert!(result.is_err(), "5xx 应该视为瞬时错误（Err，调用方走 Backoff 重试）");
    }

    // ── T5 ①：to_wire_telemetry_sample —— status/value/errorCode 的对应关系 ──

    fn ok_sample() -> crate::telemetry::Sample {
        crate::telemetry::Sample {
            instance_id: "host-cpu".into(),
            definition_id: "cpu.busy_ratio".into(),
            definition_revision: 1,
            collector_epoch: "abc123".into(),
            sample_seq: 1,
            age_ms: 500,
            window_ms: 10_000,
            aggregation: "delta-ratio".into(),
            scope: "execution-host".into(),
            status: crate::telemetry::SampleStatus::Ok(0.42),
        }
    }

    #[test]
    fn to_wire_telemetry_sample_ok分支_value存在error_code缺席() {
        let wire = to_wire_telemetry_sample(&ok_sample()).expect("转换应成功");
        assert_eq!(wire.status.to_string(), "ok");
        assert_eq!(wire.value, Some(serde_json::json!(0.42)));
        assert!(wire.error_code.is_none(), "ok 时 errorCode 必须缺席");
    }

    #[test]
    fn counterproof_to_wire_telemetry_sample_failed分支_value缺席error_code存在() {
        let mut sample = ok_sample();
        sample.status = crate::telemetry::SampleStatus::Failed("READ_TIMEOUT".to_string());
        let wire = to_wire_telemetry_sample(&sample).expect("转换应成功");
        assert_eq!(wire.status.to_string(), "failed");
        assert!(wire.value.is_none(), "非 ok 时 value 必须缺席，不能用 null/0 表示没测到");
        assert_eq!(wire.error_code.map(|c| c.to_string()), Some("READ_TIMEOUT".to_string()));
    }

    #[test]
    fn counterproof_to_wire_telemetry_sample_unsupported分支_value缺席error_code存在() {
        let mut sample = ok_sample();
        sample.status = crate::telemetry::SampleStatus::Unsupported("SCOPE_NOT_VERIFIED".to_string());
        let wire = to_wire_telemetry_sample(&sample).expect("转换应成功");
        assert_eq!(wire.status.to_string(), "unsupported");
        assert!(wire.value.is_none());
        assert_eq!(wire.error_code.map(|c| c.to_string()), Some("SCOPE_NOT_VERIFIED".to_string()));
    }

    // ── T5 ①：post_telemetry_samples 三分类，同 fetch_telemetry_plan 的判别力要求 ──

    #[tokio::test]
    async fn post_telemetry_samples_404时是ok_none_不是err() {
        let base_url = respond_telemetry_plan(404, r#"{"error":"not found"}"#).await;
        let client = ManagerClient::new(base_url);
        let result = client.post_telemetry_samples("test-token", 1, "p1", &[], &[]).await;
        match result {
            Ok(None) => {}
            other => panic!("404 应该分类成 Ok(None)，实际: {other:?}"),
        }
    }

    #[tokio::test]
    async fn counterproof_post_telemetry_samples_401不冒充404() {
        let base_url = respond_telemetry_plan(401, r#"{"error":"token invalid","code":"AUTH_FAILED"}"#).await;
        let client = ManagerClient::new(base_url);
        let result = client.post_telemetry_samples("test-token", 1, "p1", &[], &[]).await;
        assert!(result.is_err(), "401 不得被当作 Ok(None)（manager 不支持）");
    }

    #[tokio::test]
    async fn post_telemetry_samples_200时正确解析ack数组() {
        let body = r#"{"desiredCollectionRevision":"p1","results":[{"instanceId":"host-cpu","definitionId":"cpu.busy_ratio","definitionRevision":1,"collectorEpoch":"abc123","sampleSeq":1,"outcome":"accepted"}]}"#;
        let base_url = respond_telemetry_plan(200, body).await;
        let client = ManagerClient::new(base_url);
        let sample = ok_sample();
        let resp = client
            .post_telemetry_samples("test-token", 1, "p1", &[("cpu.busy_ratio", 1)], std::slice::from_ref(&sample))
            .await
            .expect("200 应该成功")
            .expect("200 应该是 Some");
        assert_eq!(resp.results.len(), 1);
        assert_eq!(resp.results[0].outcome.to_string(), "accepted");
    }

    /// v2 status/result 合同测试共用：完整读出请求头与 body，避免服务端提前关连接时把被测
    /// client 的 body 写入伪装成“请求失败”。
    async fn read_http_request(socket: &mut tokio::net::TcpStream) -> (String, String) {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        let headers_end = loop {
            let n = socket.read(&mut chunk).await.expect("读取请求失败");
            assert!(n > 0, "连接在读完请求头之前被对端关闭");
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let header_text = String::from_utf8_lossy(&buf[..headers_end]).to_string();
        let content_length: usize = header_text
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|value| value.trim().to_string())
            })
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        let mut body = buf[headers_end..].to_vec();
        while body.len() < content_length {
            let n = socket.read(&mut chunk).await.expect("读取请求体失败");
            assert!(n > 0, "连接在读完请求体之前被对端关闭");
            body.extend_from_slice(&chunk[..n]);
        }
        (header_text, String::from_utf8_lossy(&body[..content_length]).to_string())
    }

    /// v2 status 与 result 不能只“方法存在”：它们必须实际走 `/v2`、携带 native headers，且
    /// 每次回带 assignment 冻结的 epoch/factsHash。否则 manager 的 drift fence 不会生效。
    #[tokio::test]
    async fn native_status_and_result_send_frozen_execution_context_over_v2() {
        use tokio::io::AsyncWriteExt;

        const FACTS_HASH: &str = "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口失败");
        let addr = listener.local_addr().expect("读取本地地址失败");
        tokio::spawn(async move {
            for expected_path in ["/v2/jobs/job_nativecontrol0001/status", "/v2/jobs/job_nativecontrol0001/result"] {
                let (mut socket, _) = listener.accept().await.expect("接收 native runner 请求失败");
                let (headers, body) = read_http_request(&mut socket).await;
                assert!(headers.starts_with(&format!("POST {expected_path} HTTP/1.1")), "native 控制请求路径错误: {headers}");
                let lower_headers = headers.to_ascii_lowercase();
                assert!(lower_headers.contains(&format!(
                    "{}: {}",
                    RUNNER_NATIVE_DIGEST_HEADER.to_ascii_lowercase(),
                    NATIVE_CONTROL_PROTOCOL_DIGEST,
                )));
                assert!(
                    !lower_headers.contains(&format!("{}:", RUNNER_DIGEST_HEADER.to_ascii_lowercase())),
                    "native 请求不得混入 Docker v1 header: {headers}"
                );
                let json: serde_json::Value = serde_json::from_str(&body).expect("请求体必须是 JSON");
                assert_eq!(json["executionId"], "exe_nativecontrol0001");
                assert_eq!(json["epoch"], 9);
                assert_eq!(json["factsHash"], FACTS_HASH);
                if expected_path.ends_with("/status") {
                    assert_eq!(json["status"], "running");
                } else {
                    assert_eq!(json["status"], "failed");
                    assert_eq!(json["error"], "broker 拒绝：capability nonce 已消费");
                }
                let response_body = r#"{"accepted":true}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{MANAGER_NATIVE_DIGEST_HEADER}: {NATIVE_CONTROL_PROTOCOL_DIGEST}\r\n{MANAGER_NATIVE_REVISION_HEADER}: {NATIVE_CONTROL_PROTOCOL_REVISION}\r\n{MANAGER_NATIVE_MIN_PEER_REVISION_HEADER}: {NATIVE_CONTROL_PROTOCOL_MIN_PEER_REVISION}\r\nConnection: close\r\n\r\n{response_body}",
                    response_body.len(),
                );
                socket.write_all(response.as_bytes()).await.expect("写入 native 假 manager 响应失败");
            }
        });

        let client = ManagerClient::new(format!("http://{addr}"));
        let status = client
            .report_native_running("native-runner-token", "job_nativecontrol0001", "exe_nativecontrol0001", 9, FACTS_HASH)
            .await
            .expect("native running status 应能被 manager 接受");
        assert!(status.accepted);
        let result = client
            .report_native_result(
                "native-runner-token",
                "job_nativecontrol0001",
                "exe_nativecontrol0001",
                9,
                FACTS_HASH,
                NativeResultStatus::Failed,
                Some("broker 拒绝：capability nonce 已消费".to_string()),
                None,
            )
            .await
            .expect("native result 应能被 manager 接受");
        assert!(matches!(&result, NativeReportOutcome::Accepted(resp) if resp.accepted), "2xx 必须归进 Accepted 并带上 manager 的 accepted 标志：{result:?}");
    }

    /// 🔴 分类判据要**在返回类型上**断言，不能拐个弯通过 `report_native_result_until_settled`
    /// 的重试行为去反推（`register` 那条同款测试 `register_distinguishes_permanent_rejection_from_transient_failure`
    /// 的注释已经写明理由：那条路径两种情况下都会重试，测不出区别）。
    ///
    /// 413 是这里最要命的一种：`TOO_LARGE` 来自 manager 的全局 5MiB 请求体上限，**重试同一个
    /// 请求体永远是 413**，而 native runner 只有 1 个 slot ⇒ 归错类 = 这台机器被一个 job 永久
    /// 占死，且心跳、管理页全部正常。5xx 必须保持 `Err`（那是"没问到答案"，该继续退避）。
    #[tokio::test]
    async fn report_native_result_distinguishes_permanent_rejection_from_transient_failure() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        const FACTS: &str = "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口失败");
        let addr = listener.local_addr().expect("读取本地地址失败");
        tokio::spawn(async move {
            for (n, status) in [(1u8, 413u16), (2, 500)] {
                let (mut socket, _) = listener.accept().await.expect("接收 native runner 请求失败");
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    let k = socket.read(&mut chunk).await.expect("读取请求失败");
                    if k == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..k]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let need = {
                            let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                            head.lines().find_map(|l| l.strip_prefix("Content-Length:")).and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(0)
                        };
                        while buf.len() < pos + 4 + need {
                            let k = socket.read(&mut chunk).await.expect("读取请求体失败");
                            if k == 0 {
                                break;
                            }
                            buf.extend_from_slice(&chunk[..k]);
                        }
                        break;
                    }
                }
                let body = if status == 413 {
                    r#"{"error":"请求体超过 5242880 字节上限","code":"TOO_LARGE"}"#
                } else {
                    r#"{"error":"boom","code":"INTERNAL"}"#
                };
                let _ = n;
                let resp = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{MANAGER_NATIVE_DIGEST_HEADER}: {NATIVE_CONTROL_PROTOCOL_DIGEST}\r\n{MANAGER_NATIVE_REVISION_HEADER}: {NATIVE_CONTROL_PROTOCOL_REVISION}\r\n{MANAGER_NATIVE_MIN_PEER_REVISION_HEADER}: {NATIVE_CONTROL_PROTOCOL_MIN_PEER_REVISION}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(resp.as_bytes()).await.expect("写假 manager 响应失败");
            }
        });

        let client = ManagerClient::new(format!("http://{addr}"));
        let rejected = client
            .report_native_result("t", "job_nativecontrol0001", "exe_nativecontrol0001", 9, FACTS, NativeResultStatus::Succeeded, None, None)
            .await
            .expect("4xx 不该被压成 Err（那样调用方就没法停下来）");
        match rejected {
            NativeReportOutcome::PermanentlyRejected { status, code, message } => {
                assert_eq!(status, 413, "413 必须归进永久拒绝");
                assert_eq!(code.as_deref(), Some("TOO_LARGE"), "code 要带出来，不能只活在错误字符串里");
                assert!(message.contains("5242880"), "manager 的原文要透传：{message}");
            }
            other => panic!("413 必须分类成 PermanentlyRejected，实际 {other:?}"),
        }

        let transient = client
            .report_native_result("t", "job_nativecontrol0001", "exe_nativecontrol0001", 9, FACTS, NativeResultStatus::Succeeded, None, None)
            .await;
        assert!(transient.is_err(), "5xx 是「没问到答案」，必须保持 Err 让调用方继续退避重试，不能误判成终局拒绝");
    }

    async fn read_register_test_request(socket: &mut tokio::net::TcpStream) {
        use tokio::io::AsyncReadExt;
        // 必须把请求（含 body）读净才能回响应，否则紧接着关连接会让客户端那头的写入撞上
        // broken pipe——跟本文件其它测试、exec/mod.rs 测试里同款读请求辅助函数同一个理由。
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        let headers_end = loop {
            let n = socket.read(&mut chunk).await.expect("读取请求失败");
            assert!(n > 0, "连接在读完请求头之前被对端关闭");
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let header_text = String::from_utf8_lossy(&buf[..headers_end]).to_string();
        let content_length: usize = header_text
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|v| v.trim().to_string())
            })
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut body_read = buf.len() - headers_end;
        while body_read < content_length {
            let n = socket.read(&mut chunk).await.expect("读取请求体失败");
            assert!(n > 0, "连接在读完请求体之前被对端关闭");
            body_read += n;
        }
    }

    async fn write_register_test_response(
        socket: &mut tokio::net::TcpStream,
        status: u16,
        body: &str,
    ) {
        use tokio::io::AsyncWriteExt;
        let status_text = if status == 409 {
            "Conflict"
        } else {
            "Internal Server Error"
        };
        let response = format!(
            "HTTP/1.1 {status} {status_text}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = socket.write_all(response.as_bytes()).await;
        let _ = socket.shutdown().await;
    }

    /// 反证（team-lead 2026-09-09 指出的静默失效）：`RUNNER_OPTIONAL_CAPABILITIES` 里每个名字
    /// 都必须能在 build.rs 从 `_protocol.json` 生成的 `OPTIONAL_CAPABILITIES` 里查到 digest。
    ///
    /// 为什么需要它：组装 capability 头的代码是
    /// `RUNNER_OPTIONAL_CAPABILITIES.iter().filter_map(|n| optional_capability_digest(n).map(..))`
    /// ——名字**拼错时静默跳过**那一项，不报错、不 panic、编译也过。后果是「有能力名、无 digest
    /// ⇒ manager 判 incompatible」：那台 runner 悄悄变成不兼容，而所有日志看起来都正常。
    ///
    /// 新增 optional 能力（如 `runner-telemetry-v1`）时，先在这里红、而不是在生产上表现为
    /// 「某台机器莫名其妙不被调度」。
    #[test]
    fn optional_capability_names_must_have_digests() {
        for name in RUNNER_OPTIONAL_CAPABILITIES {
            assert!(
                optional_capability_digest(name).is_some(),
                "RUNNER_OPTIONAL_CAPABILITIES 里的 {name:?} 在生成的 OPTIONAL_CAPABILITIES 中\
                 查不到 digest —— 要么名字拼错，要么该能力没登记进 manager/schema/protocol.ts \
                 的 OPTIONAL_RUNNER_CONTROL_CONTRACTS"
            );
        }
    }

    async fn read_one_http_request_and_reply(
        listener: TcpListener,
        status_line: &str,
        body: &str,
    ) -> (String, serde_json::Value) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (mut socket, _) = listener.accept().await.expect("accept 请求失败");
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        let headers_end = loop {
            let n = socket.read(&mut chunk).await.expect("读取请求头失败");
            assert!(n > 0, "连接在完整请求头前被关闭");
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let header_text = String::from_utf8_lossy(&buf[..headers_end]).to_string();
        let content_length: usize = header_text
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|v| v.trim().to_string())
            })
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        while buf.len() - headers_end < content_length {
            let n = socket.read(&mut chunk).await.expect("读取请求体失败");
            assert!(n > 0, "连接在完整请求体前被关闭");
            buf.extend_from_slice(&chunk[..n]);
        }
        let req_json: serde_json::Value = serde_json::from_slice(&buf[headers_end..headers_end + content_length])
            .expect("请求体应为合法 JSON");
        let response = format!(
            "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(response.as_bytes()).await.expect("写回响应失败");
        let _ = socket.shutdown().await;
        (header_text, req_json)
    }

    #[tokio::test]
    async fn notify_shutting_down_sends_expected_request_and_parses_response() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口失败");
        let addr = listener.local_addr().expect("读取本地地址失败");
        let server = tokio::spawn(read_one_http_request_and_reply(
            listener,
            "200 OK",
            r#"{"graceUntil":1797437280000}"#,
        ));

        let client = ManagerClient::with_timeout(format!("http://{addr}"), Duration::from_secs(10), &[]);
        let res = client
            .notify_shutting_down("tok-123", 42, RunnerShuttingDownRequestReason::Sigterm, 180)
            .await
            .expect("200 响应应正常解析");

        let parsed = res.expect("200 响应应返回 Some(RunnerShuttingDownResponse)");
        assert_eq!(parsed.grace_until, 1_797_437_280_000);

        let (header_text, req_json) = server.await.expect("server task 不应 panic");
        assert!(header_text.starts_with("POST /v1/runners/shutting-down HTTP/1.1"));
        assert!(header_text.to_ascii_lowercase().contains("authorization: bearer tok-123"));
        assert_eq!(req_json["epoch"], 42);
        assert_eq!(req_json["reason"], "sigterm");
        assert_eq!(req_json["graceSeconds"], 180);
    }

    #[tokio::test]
    async fn notify_shutting_down_treats_404_from_older_manager_as_ok_none() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口失败");
        let addr = listener.local_addr().expect("读取本地地址失败");
        let server = tokio::spawn(read_one_http_request_and_reply(
            listener,
            "404 Not Found",
            r#"{"error":"Not Found"}"#,
        ));

        let client = ManagerClient::with_timeout(format!("http://{addr}"), Duration::from_secs(10), &[]);
        let res = client
            .notify_shutting_down("tok-123", 7, RunnerShuttingDownRequestReason::Sigint, 180)
            .await
            .expect("旧 manager 返回 404 不应报错阻塞退出");

        assert!(res.is_none(), "404 应返回 Ok(None) 以兼容尚未升级的 manager");
        let _ = server.await.expect("server task 不应 panic");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn notify_shutting_down_times_out_within_2s_when_peer_stalls() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定本地端口失败");
        let addr = listener.local_addr().expect("读取本地地址失败");

        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });

        // 即使全局 client timeout 很长（10s），notify_shutting_down 单次仍强制 2s 超时
        let client = ManagerClient::with_timeout(format!("http://{addr}"), Duration::from_secs(10), &[]);
        let started = std::time::Instant::now();
        let res = tokio::time::timeout(
            Duration::from_secs(5),
            client.notify_shutting_down("tok-123", 9, RunnerShuttingDownRequestReason::Sigterm, 180),
        )
        .await
        .expect("notify_shutting_down 必须在 2s 超时返回，不能触发 5s 保险丝");

        assert!(res.is_err(), "对端无响应时应超时返回 Err");
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "实际耗时 {:?} 应受 2s 单次超时约束",
            started.elapsed()
        );
    }
}
