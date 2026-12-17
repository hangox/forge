//! manager 客户端（docs/manager/02-API设计.md，`Bearer project_token`）。纯传输层——
//! 调用方（C/D 块）负责构造好 forge-proto 生成的请求类型，这里只管发出去、按
//! `super::parse_response` 的约定分类响应。

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use forge_proto::generated::build_snapshot::BuildSnapshot;
use futures_util::{Stream, StreamExt};
use forge_proto::generated::cancel_build_response::CancelBuildResponse;
use forge_proto::generated::create_build_request::CreateBuildRequest;
use forge_proto::generated::create_build_response::CreateBuildResponse;
use forge_proto::generated::create_debug_session_request::CreateDebugSessionRequest;
use forge_proto::generated::create_debug_session_response::CreateDebugSessionResponse;
use forge_proto::generated::force_release_response::ForceReleaseResponse;
use forge_proto::generated::issue_job_capability_request::IssueJobCapabilityRequest;
use forge_proto::generated::issue_job_capability_response::IssueJobCapabilityResponse;
use forge_proto::generated::issue_workspace_capability_request::IssueWorkspaceCapabilityRequest;
use forge_proto::generated::issue_workspace_capability_response::IssueWorkspaceCapabilityResponse;
use forge_proto::generated::list_builds_response::ListBuildsResponse;
use forge_proto::generated::network_parameters_response::NetworkParametersResponse;
use forge_proto::generated::post_ready_request::PostReadyRequest;
use forge_proto::generated::post_ready_response::PostReadyResponse;
use forge_proto::generated::put_lease_response::PutLeaseResponse;
use reqwest::Client;
use serde::Deserialize;

use super::Rejected;

#[derive(Clone)]
pub struct ManagerClient {
    http: Client,
    base_url: String,
}

/// `GET /v1/builds` 的过滤条件。
///
/// 🔴 **为什么是结构体而不是三个位置参数**：`workspace_tag` 与 `submitted_by_endpoint_id`
/// **类型完全相同**（都是 `Option<&str>`）⇒ 写反了编译器不报错、调用点也看不出来，而后果是
/// "按机器筛"静默变成"按目录筛"（或反之）——现象跟做对了完全一样，因为两种过滤都会返回一个
/// 变短的列表。§㊽ 的判据：假设写这段的人完全不知道有坑，他还会不会弄错？会 ⇒ 把它变成
/// 结构体字段名，弄错就当场编译失败（字段名写错）或至少可读。

#[derive(Debug, Clone, Copy, Default)]
pub struct ListBuildsFilter<'a> {
    /// 条数上限（`None` = 用 manager 的默认值）。
    pub limit: Option<u32>,
    /// 按提交时的工作目录标签过滤（历史行 `submittedByEndpointId` 为 NULL，靠这个退化命中）。
    pub workspace_tag: Option<&'a str>,
    /// 按**提交方** endpoint id 过滤。
    /// 🔴 与 `clientEndpointId` 不是一回事：后者会被任何一次 pull 改写成拉取方的值
    /// （capability 签发路径），前者是提交时刻的快照、写入后不再变——所以"这台机器提交的"
    /// 只能用它筛。manager 侧对两个参数的语义是 **OR**（新行按机器命中、历史 NULL 行按目录命中）。
    pub submitted_by_endpoint_id: Option<&'a str>,
}

/// `GET /v1/client/latest` 的响应体（design/24 五.1/五.3）。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientLatest {
    /// 规范化后的 `X.Y.Z`（不带前导 `v`，五.1 规定 manager 存的就是这个形态）。
    pub version: String,
    /// `'embedded-seed'`（冷启动自举出来的）| `'ci'`（正常发布）。只用于展示。
    #[serde(default)]
    pub origin: Option<String>,
}

/// 远端插件中心单平台包摘要（docs/design/47 §3.3）。
#[derive(Debug, Clone, Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginAssetMeta {
    pub platform: String,
    pub sha256: String,
    pub size_bytes: u64,
}

/// `GET /v1/plugins/:name/latest` 与 `GET /v1/plugins/:name/releases/:version` 的响应体。
#[derive(Debug, Clone, Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginReleaseMeta {
    pub name: String,
    pub version: String,
    pub state: String,
    #[serde(default)]
    pub assets: Vec<PluginAssetMeta>,
}

/// 流式下载插件 `.gz` 后的响应头元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginDownloadHeaders {
    pub name: String,
    pub version: String,
    pub sha256_expected: String,
    pub bytes_received: u64,
}

/// `GET /v1/runners` 返回的单台脱敏 runner 摘要（`forge runners` 数据源）。
#[derive(Debug, Clone, PartialEq, Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectRunnerSummary {
    pub id: String,
    pub name: String,
    pub state: String,
    pub online: bool,
    pub tags: Vec<String>,
    pub active_jobs: u64,
    pub max_concurrent: u64,
    pub disk_free_pct: Option<f64>,
}

/// `GET /v1/runners` 响应体。
#[derive(Debug, Clone, PartialEq, Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListProjectRunnersResponse {
    pub items: Vec<ProjectRunnerSummary>,
}

/// 一次 CLI 发布物的下载结果：gzip 字节 + 响应头给出的校验值/版本号。
#[derive(Debug, Clone)]
pub struct ClientReleaseDownload {
    pub bytes: Vec<u8>,
    /// 响应头 `X-Forge-Client-Sha256`：**对 gzip 字节**计算的 sha256（七.4 与 CI 打包侧同口径）。
    pub sha256_expected: String,
    /// 响应头 `X-Forge-Client-Version`。
    pub version: String,
}

/// 发布物下载过程中的原始进度。`total=None` 表示服务端没有返回 `Content-Length`，仍然
/// 报告已收到的字节数，不拿猜出来的总量伪装成进度百分比。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DownloadProgress {
    pub received: u64,
    pub total: Option<u64>,
}

/// 单块无数据的 idle 上限，与 `LARGE_TRANSFER_TIMEOUT` 的维度不同：后者允许整个发布物请求
/// 最长运行 3600 秒，前者只约束两个响应块之间的空窗。30 秒足够容纳慢速网络和短暂抖动，
/// 又能在连接保持打开但实际不再推进时明确报告"下载未完成"，不让用户把停在中途的进度行
/// 当成仍在工作的信号；两者不能互相删掉或替代。
const RELEASE_DOWNLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// 消费 HTTP 响应流并逐块报告进度。单独抽成泛型 helper 是为了让测试注入慢速多块流，
/// 直接钉住"回调次数足够多且字节数单调增加"，而不是只测本机 HTTP 一次恰好聚合成几块。
async fn collect_response_stream<S, C, E>(
    stream: S,
    total: Option<u64>,
    idle_timeout: Duration,
    on_progress: &mut dyn FnMut(DownloadProgress),
) -> Result<Vec<u8>>
where
    S: Stream<Item = std::result::Result<C, E>>,
    C: AsRef<[u8]>,
    E: std::error::Error + Send + Sync + 'static,
{
    let mut bytes = Vec::new();
    let mut received = 0_u64;
    on_progress(DownloadProgress { received, total });

    let mut stream = Box::pin(stream);
    while let Some(chunk) = tokio::time::timeout(idle_timeout, stream.next())
        .await
        .context("读取 CLI 下载响应体超时（连接仍保持打开但未完成下载）")?
    {
        let chunk = chunk
            .map_err(anyhow::Error::new)
            .context("读取 CLI 下载响应体失败（传输中断）")?;
        let chunk = chunk.as_ref();
        received = received.saturating_add(chunk.len() as u64);
        bytes.extend_from_slice(chunk);
        on_progress(DownloadProgress { received, total });
    }
    if let Some(total) = total
        && received != total
    {
        return Err(anyhow!(
            "CLI 下载响应体不完整：Content-Length={total} 字节，实际收到 {received} 字节"
        ));
    }
    Ok(bytes)
}

/// 判断 `POST /v1/builds` 的 HTTP 503 响应是否携带已知结构化调度拒绝码（docs/design/48 §3.2.3）。
/// 只有这些带协议码的 503 才归类为 `Rejected`（对应 `NotReady(4)`，供 `auto` 变体单次无损回退）；
/// 无结构化 `code` 的裸 502/503/504 反代故障仍归类为 `Err -> Infra(3)`。
fn is_structured_submit_503_code(code: Option<&str>) -> bool {
    matches!(
        code,
        Some(
            "NO_RUNNER"
                | "RUNNER_TAG_UNSATISFIED"
                | "RUNNER_PROTOCOL_INCOMPATIBLE"
                | "RUNNER_CAPABILITY_UNSUPPORTED"
                | "NO_COMPATIBLE_NATIVE_RUNNER"
                | "NATIVE_RUNNER_PIN_UNAVAILABLE"
                | "RUNNER_ENDPOINT_STALE"
                | "RUNNER_CAPABILITY_UNAVAILABLE"
                | "RUNNER_CAPABILITY_INCOMPATIBLE"
                | "CAPABILITY_KEY_UNAVAILABLE"
        )
    )
}

/// 必需响应头缺失时**当场失败**，不许"没有校验值就当它没错"。
///
/// 判据：这个头由服务端算好给出，缺了就意味着我们拿到的字节没有任何可核对的期望值——
/// 此时"下载成功"和"装上了一个来路不明的二进制"在客户端侧完全同形。
fn required_header(headers: &reqwest::header::HeaderMap, name: &str, version: &str) -> Result<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .with_context(|| format!("响应缺少必需的 {name} 头（forge {version}），无法校验，拒绝继续"))
}

impl ManagerClient {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            http: super::new_http_client(),
            base_url: base_url.into().trim_end_matches('/').to_string(),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    /// `forge report`/`meta.json` 里的 `manager_url` 字段用——纯展示/诊断，不参与鉴权。
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// D 档 T18：`POST /v1/network/workspace-capabilities`——申请 workspace 预同步 capability
    /// （13-02 §6.4）。返回 `capability`（fgc1 token）+ `runnerId` + `runnerEndpoint` + `expiresAt`。
    /// 下方参数名 `device_token` 是历史命名，当前调用方传入 project token。
    pub async fn issue_workspace_capability(
        &self,
        device_token: &str,
        req: IssueWorkspaceCapabilityRequest,
    ) -> Result<Result<IssueWorkspaceCapabilityResponse, Rejected>> {
        let resp = self
            .http
            .post(self.url("/v1/network/workspace-capabilities"))
            .bearer_auth(device_token)
            .json(&req)
            .send()
            .await
            .context("申请 workspace capability 失败（网络，视为瞬时）")?;
        super::parse_response(resp).await
    }

    /// D 档 T18：`POST /v1/builds/:id/data-capabilities`——申请 job capability（13-02 §6.4）。
    /// 参数名 `device_token` 是历史命名，当前调用方传入 project token。
    pub async fn issue_job_capability(
        &self,
        device_token: &str,
        job_id: &str,
        req: IssueJobCapabilityRequest,
    ) -> Result<Result<IssueJobCapabilityResponse, Rejected>> {
        let resp = self
            .http
            .post(self.url(&format!("/v1/builds/{job_id}/data-capabilities")))
            .bearer_auth(device_token)
            .json(&req)
            .send()
            .await
            .context("申请 job capability 失败（网络，视为瞬时）")?;
        super::parse_response(resp).await
    }

    /// D 档 T15：`GET /v1/devices/me/network-parameters`——拿 relay URLs / capability 公钥 /
    /// data plane wire version（13-02 §6.1）。不是无鉴权 healthz，要 project token；方法名和
    /// 参数名保留 device 时代的兼容命名。
    pub async fn device_network_parameters(
        &self,
        device_token: &str,
    ) -> Result<Result<NetworkParametersResponse, Rejected>> {
        let resp = self
            .http
            .get(self.url("/v1/devices/me/network-parameters"))
            .bearer_auth(device_token)
            .send()
            .await
            .context("请求 network-parameters 失败（网络，视为瞬时）")?;
        super::parse_response(resp).await
    }

    /// `POST /v1/builds`——docs/manager/02「情形 A/B」：响应里的 `status` 是 `leased` 还是
    /// `waiting`，调用方（C 块）据此决定要不要立刻走同步/reserve/ready，还是先订阅事件等
    /// `allocated`。
    ///
    /// docs/design/48 §3.2.3：当 HTTP 503 且响应体带有结构化协议调度拒绝码
    /// （`NO_RUNNER` / `RUNNER_TAG_UNSATISFIED` 及同族已知 503 调度码）时，经
    /// `classify_error_response_with` 判为 `Ok(Err(Rejected))`（落 `NotReady(4)` 并支持
    /// `auto` 变体单次无损回退）；无结构化协议码的裸 502/503/504 反代故障仍返回 `Err -> Infra(3)`。
    pub async fn submit_build(
        &self,
        device_token: &str,
        req: CreateBuildRequest,
    ) -> Result<Result<CreateBuildResponse, Rejected>> {
        let resp = self
            .http
            .post(self.url("/v1/builds"))
            .bearer_auth(device_token)
            .json(&req)
            .send()
            .await
            .context("提交构建请求失败")?;
        if resp.status().is_success() {
            return Ok(Ok(super::parse_json_success(resp).await?));
        }
        super::classify_error_response_with(resp, |status, code| {
            status.is_client_error()
                || (status.as_u16() == 503 && is_structured_submit_503_code(code))
        })
        .await
        .map(Err)
    }

    /// `POST /v1/debug/sessions`（design/36 §7.1）——求助方 daemon 创建一次求助会话。
    ///
    /// 🔴 **请求体里没有密钥**：密钥由 daemon 用系统随机数生成、永不外传（§5.1），
    /// 这里只把派生出的 verifier 交给 manager。响应里也**没有配对码**——daemon 拿到 sid
    /// 之后自己拼出完整的码，manager 从来不知道完整的码长什么样。
    ///
    /// ⚠️ `joinVerifier` 的编码是 **base64url（43 字符）**，由 `crypto::encode_verifier`
    /// 一处产出（那个函数的注释记了"发 hex 会怎样"）。这里不做编码，只发出去。
    pub async fn create_debug_session(
        &self,
        project_token: &str,
        req: CreateDebugSessionRequest,
    ) -> Result<Result<CreateDebugSessionResponse, Rejected>> {
        let resp = self
            .http
            .post(self.url("/v1/debug/sessions"))
            .bearer_auth(project_token)
            .json(&req)
            .send()
            .await
            .context("创建求助会话请求失败")?;
        super::parse_response(resp).await
    }

    pub async fn renew_lease(
        &self,
        device_token: &str,
        job_id: &str,
    ) -> Result<Result<PutLeaseResponse, Rejected>> {
        let resp = self
            .http
            .put(self.url(&format!("/v1/builds/{job_id}/lease")))
            .bearer_auth(device_token)
            .send()
            .await
            .context("续租请求失败")?;
        super::parse_response(resp).await
    }

    pub async fn ready(
        &self,
        device_token: &str,
        job_id: &str,
        req: PostReadyRequest,
    ) -> Result<Result<PostReadyResponse, Rejected>> {
        let resp = self
            .http
            .post(self.url(&format!("/v1/builds/{job_id}/ready")))
            .bearer_auth(device_token)
            .json(&req)
            .send()
            .await
            .context("上报 ready 请求失败")?;
        super::parse_response(resp).await
    }

    /// `GET /v1/builds/{id}`——阶段 1 瘦切片里 GET 轮询代替 SSE 的核心：`status` 判终态，
    /// `job_secret`（docs/client/04「forge pull（定稿）」：BuildSnapshot 对本 project 的 job
    /// 附带 jobSecret，manager 侧校验请求者 == job.project_id 才返回）+ `runner.http_url` +
    /// `artifacts[]` 是 `pull` 拿产物要用的全部信息，用生成类型而不是 `serde_json::Value`——
    /// 编排代码要读的字段不止一两个，裸 `Value` 每处都要手写 `.get("...")`/类型断言，
    /// 没有编译期保障，字段名或类型改了也不会报错，纯粹是给自己找 runtime bug。
    pub async fn get_build(
        &self,
        device_token: &str,
        job_id: &str,
    ) -> Result<Result<BuildSnapshot, Rejected>> {
        self.get_build_snapshot(device_token, job_id, false).await
    }

    /// 显式读取已提交调用快照。旧 manager 不提供时明确失败，不能回读当前 TOML 代替历史。
    pub async fn get_build_with_invocation(
        &self,
        project_token: &str,
        job_id: &str,
    ) -> Result<Result<BuildSnapshot, Rejected>> {
        let result = self.get_build_snapshot(project_token, job_id, true).await?;
        if let Ok(snapshot) = &result
            && snapshot.invocation.is_none()
        {
            anyhow::bail!("manager 未提供完整调用快照；不能用当前工程配置代替历史配置，请升级 manager");
        }
        Ok(result)
    }

    async fn get_build_snapshot(
        &self,
        project_token: &str,
        job_id: &str,
        include_invocation: bool,
    ) -> Result<Result<BuildSnapshot, Rejected>> {
        let path = if include_invocation { format!("/v1/builds/{job_id}?includeInvocation=1") } else { format!("/v1/builds/{job_id}") };
        let resp = self.http.get(self.url(&path)).header("X-Forge-Execution-Plan-Read-Version", "1").bearer_auth(project_token).send().await.context("查询构建请求失败")?;
        super::parse_response(resp).await
    }

    /// `GET /v1/builds/{id}/logs`——`forge logs`（#78）的数据源。跟 `download_artifact`
    /// 是同一个"成功响应体不是 JSON"的分支模式：成功分支是 `text/plain` 的原始日志正文，
    /// 不能走 `parse_response<T>`（它会尝试 `serde_json::from_slice`），错误分支复用
    /// `classify_error_response`（4xx → `Rejected`、5xx → `Err`，跟其它端点同一套判据）。
    /// 走 manager 代理（隧道优先 + 直连兜底），**不是直连 runner**——CLI 所在机器直连不了
    /// 某台 runner 时这条路径依然能用（#69 那条直连限制不适用这里）。
    ///
    /// 返回整个日志正文（`String`）而不是字节流：读全量进内存换取 `--tail N` 的简单实现
    /// （client 侧截取）。**取舍边界如实标注**：runner 侧 `max_log_bytes` 默认 512MiB，
    /// 极端情况下（构建刷屏式输出到上限）读全量会有 ~512MiB 内存峰值——但真实构建日志通常
    /// 是 KB~几 MB 量级，翻查场景读全量是可接受的；若以后确认要支持超大日志/流式 tail，
    /// 再把这里和 `cli/logs.rs` 一起改成 `bytes_stream()` + 滚动尾部缓冲，当前不为此引入
    /// 流式复杂度。
    /// `tail=Some(n)` 时给 URL 带 `?tail=n`——manager/runner 只返回尾部 n 行，客户端不拉
    /// 全量正文再本地取尾（#80，大日志省网络）。
    pub async fn get_build_logs(
        &self,
        device_token: &str,
        job_id: &str,
        tail: Option<usize>,
    ) -> Result<Result<String, Rejected>> {
        let path = match tail {
            Some(n) => format!("/v1/builds/{job_id}/logs?tail={n}"),
            None => format!("/v1/builds/{job_id}/logs"),
        };
        // 🔴 2026-08-28 补：文档自己写的 `max_log_bytes` 默认 512MiB——这个体量在
        // `DEFAULT_REQUEST_TIMEOUT`（30s）内传完不现实，跟 `get_report` 是完全同一类漏洞
        // （e2e-report 实测 145MiB 报告卡死在 30.4s，服务端其实 51s 就能吐完全部字节）。
        // 这里是审计 `upload_report` 那次修复"有没有第三处同类漏洞"时顺带挖出来的，不是
        // 已经出过事故，是主动补——大日志（构建刷屏式输出）撞上这条的概率不低。
        let resp = self
            .http
            .get(self.url(&path))
            .bearer_auth(device_token)
            .timeout(super::LARGE_TRANSFER_TIMEOUT)
            .send()
            .await
            .context("拉取构建日志请求失败")?;
        if !resp.status().is_success() {
            return match super::classify_error_response(resp).await {
                Ok(rejected) => Ok(Err(rejected)),
                Err(err) => Err(err),
            };
        }
        let text = resp.text().await.context("读取日志响应失败")?;
        Ok(Ok(text))
    }

    /// `GET /v1/runners`——`forge runners` 数据源（project token 鉴权，只返回脱敏摘要）。
    pub async fn list_runners(
        &self,
        project_token: &str,
    ) -> Result<Result<ListProjectRunnersResponse, Rejected>> {
        let resp = self
            .http
            .get(self.url("/v1/runners"))
            .bearer_auth(project_token)
            .send()
            .await
            .context("查询 runner 列表请求失败")?;
        super::parse_response(resp).await
    }

    /// `GET /v1/client/latest`（design/24 五.1/九.2）——**公开端点，不带 Bearer**（二.2 拍板：
    /// 跟 `/healthz` 同级，好让"还没 clone 任何 forge 项目的全新机器"也能用）。
    ///
    /// ⚠️ 这个端点**还没有进 `schema/*.json`**（manager 侧同期在实现），所以返回结构是这里手写
    /// 的 serde 结构体而不是 typify 生成类型——字段名逐字取自 design/24 五.1（`version`）与
    /// 五.3（`origin`）。等协议进 schema 之后应当换成生成类型，让字段名改动变成编译错误而不是
    /// 运行时解析失败。`origin` 故意用 `Option<String>` 不用闭集枚举：它只用于展示"这条 latest
    /// 是内置种子还是 CI 发布的"，不该因为服务端多一种来源就把 `forge update` 解析搞挂。
    pub async fn get_client_latest(&self) -> Result<Result<ClientLatest, Rejected>> {
        let resp = self
            .http
            .get(self.url("/v1/client/latest"))
            .send()
            .await
            .context("查询最新 CLI 版本请求失败")?;
        super::parse_response(resp).await
    }

    /// 所有 CLI 发布物下载入口共用同一个请求构造器，确保长传输超时只有一个真相源。
    fn client_release_download_request(
        &self,
        version: &str,
        platform: &str,
    ) -> reqwest::RequestBuilder {
        let path = format!("/v1/client/releases/{version}/download/{platform}");
        self.http
            .get(self.url(&path))
            .timeout(super::LARGE_TRANSFER_TIMEOUT)
    }

    /// `GET /v1/client/releases/:version/download/:platform`（design/24 五.1/十）——按**精确版本**
    /// 下载，公开、不鉴权，响应体是 gzip 后的字节。
    ///
    /// 🔴 **为什么不走 `/v1/client/download/:platform` 那个 latest 别名**：十 里明写"查询 latest
    /// 之后、下载完成之前 manager 可能又 activate 了一个新版本"，客户端必须拿到的仍是查询那一刻
    /// 的那个 exact version——别名端点做不到这一点。这一条是设计给的硬性要求，不是顺手选 URL。
    ///
    /// 校验值与版本号从响应头 `X-Forge-Client-Sha256` / `X-Forge-Client-Version` 读（七.4），
    /// **头缺失就是失败**：没有可核对的期望值时"下载成功"不等于"拿到的就是那个版本"，
    /// 宁可什么都不换。成功响应按块消费，使用长传输总超时和单块无数据超时，并核对
    /// `Content-Length` 与实际收到的字节数，提前 EOF 不会被当成完整下载。
    pub async fn download_client_release(
        &self,
        version: &str,
        platform: &str,
    ) -> Result<Result<ClientReleaseDownload, Rejected>> {
        let mut ignored_progress = |_progress: DownloadProgress| {};
        self.download_client_release_with_progress(version, platform, &mut ignored_progress)
            .await
    }

    /// `forge update` 专用的流式下载入口：保持原有 `download_client_release` 的返回类型与
    /// 错误分类不变，只额外把每个响应块的原始字节数交给调用方渲染。回调是同步的，避免
    /// 把进度输出的具体终端策略耦合进 HTTP 传输层。
    pub(crate) async fn download_client_release_with_progress(
        &self,
        version: &str,
        platform: &str,
        on_progress: &mut dyn FnMut(DownloadProgress),
    ) -> Result<Result<ClientReleaseDownload, Rejected>> {
        let resp = self
            .client_release_download_request(version, platform)
            .send()
            .await
            .with_context(|| format!("下载 forge {version}（{platform}）请求失败"))?;
        if !resp.status().is_success() {
            // 4xx → `Ok(Err(Rejected))`（确定拒绝：404 该版本不存在/未发布、429 并发满）；
            // 5xx → `Err`（infra，调用方决定要不要让用户重试）。判据全站唯一，
            // 见 `api/mod.rs` 文件头——这里不重写一份。
            let rejected = super::classify_error_response(resp).await?;
            return Ok(Err(rejected));
        }
        let headers = resp.headers().clone();
        let sha256_expected = required_header(&headers, "x-forge-client-sha256", version)?;
        let version_reported = required_header(&headers, "x-forge-client-version", version)?;
        let total = resp.content_length();
        let bytes = collect_response_stream(
            resp.bytes_stream(),
            total,
            RELEASE_DOWNLOAD_IDLE_TIMEOUT,
            on_progress,
        )
        .await?;
        Ok(Ok(ClientReleaseDownload {
            bytes,
            sha256_expected,
            version: version_reported,
        }))
    }

    /// `GET /v1/plugins/:name/latest` —— 查询插件当前最新已发布版本元数据（公开无鉴权）。
    pub async fn get_plugin_latest(&self, name: &str) -> Result<Result<PluginReleaseMeta, Rejected>> {
        let resp = self
            .http
            .get(self.url(&format!("/v1/plugins/{name}/latest")))
            .send()
            .await
            .with_context(|| format!("查询插件 {name} 最新版本请求失败"))?;
        super::parse_response(resp).await
    }

    /// `GET /v1/plugins/:name/releases/:version` —— 查询插件精确版本元数据（公开无鉴权）。
    pub async fn get_plugin_release(
        &self,
        name: &str,
        version: &str,
    ) -> Result<Result<PluginReleaseMeta, Rejected>> {
        let resp = self
            .http
            .get(self.url(&format!("/v1/plugins/{name}/releases/{version}")))
            .send()
            .await
            .with_context(|| format!("查询插件 {name}@{version} 元数据请求失败"))?;
        super::parse_response(resp).await
    }

    /// `GET /v1/plugins/:name/releases/:version/download/:platform` —— 流式下载插件 `.gz` 字节到 `sink`。
    /// 遇服务端 `429 RELEASE_DOWNLOAD_BUSY` 时按 `Retry-After` 头自动有界退避重试（最多 3 次）。
    pub async fn stream_plugin_release_to_writer<W: std::io::Write>(
        &self,
        name: &str,
        version: &str,
        platform: &str,
        mut make_sink: impl FnMut() -> Result<W>,
    ) -> Result<Result<(W, PluginDownloadHeaders), Rejected>> {
        let path = format!("/v1/plugins/{name}/releases/{version}/download/{platform}");
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            let resp = self
                .http
                .get(self.url(&path))
                .timeout(super::LARGE_TRANSFER_TIMEOUT)
                .send()
                .await
                .with_context(|| format!("下载插件 {name}@{version}（{platform}）请求失败"))?;

            if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS && attempt <= 3 {
                let wait_secs = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .unwrap_or(2)
                    .clamp(1, 10);
                tokio::time::sleep(Duration::from_secs(wait_secs)).await;
                continue;
            }

            if !resp.status().is_success() {
                let rejected = super::classify_error_response(resp).await?;
                return Ok(Err(rejected));
            }

            let headers = resp.headers().clone();
            let label = format!("{name}@{version}");
            let sha256_expected = required_header(&headers, "x-forge-plugin-sha256", &label)?;
            let version_reported = required_header(&headers, "x-forge-plugin-version", &label)?;
            let name_reported = headers
                .get("x-forge-plugin-name")
                .and_then(|v| v.to_str().ok())
                .unwrap_or(name)
                .to_string();
            let total = resp.content_length();

            let mut sink = make_sink()?;
            let mut received = 0u64;
            let mut stream = Box::pin(resp.bytes_stream());
            while let Some(chunk) = tokio::time::timeout(RELEASE_DOWNLOAD_IDLE_TIMEOUT, stream.next())
                .await
                .with_context(|| format!("下载插件 {label} 响应流超时"))?
            {
                let chunk = chunk
                    .map_err(anyhow::Error::new)
                    .with_context(|| format!("读取插件 {label} 响应流中断"))?;
                let slice = chunk.as_ref();
                received = received.saturating_add(slice.len() as u64);
                sink.write_all(slice)
                    .with_context(|| format!("流式解压/写入插件 {label} 失败"))?;
            }
            if let Some(total) = total
                && received != total
            {
                return Err(anyhow!(
                    "插件 {label} 下载响应体不完整：Content-Length={total}，实际收到 {received}"
                ));
            }

            return Ok(Ok((
                sink,
                PluginDownloadHeaders {
                    name: name_reported,
                    version: version_reported,
                    sha256_expected,
                    bytes_received: received,
                },
            )));
        }
    }

    /// `GET /v1/builds?limit=`——`forge jobs` 的数据源。
    /// 过滤条件见 [`ListBuildsFilter`]（`Some(..)` 才发对应 query 参数）。
    /// 🔴 **不要改成拿回来再本地筛**：`limit` 是在过滤之前应用的，取 20 条回来本地筛很可能
    /// 一条自己的都没有，而用户会把空列表读成"我没有构建过"（2026-09-03 事故的同族失败）。
    pub async fn list_builds(
        &self,
        device_token: &str,
        filter: ListBuildsFilter<'_>,
    ) -> Result<Result<ListBuildsResponse, Rejected>> {
        let mut query: Vec<String> = Vec::new();
        if let Some(n) = filter.limit {
            query.push(format!("limit={n}"));
        }
        if let Some(tag) = filter.workspace_tag {
            query.push(format!("workspaceTag={tag}"));
        }
        // endpointId 由协议钉死为 `^[a-f0-9]{64}$`（见 `network::identity::endpoint_id` 的
        // 文档注释），是 URL 安全字符集，所以这里跟上面两行一样直接拼、不做 percent 编码。
        // ⚠️ 若哪天 endpointId 换成非 URL 安全的编码，这一行必须跟着改（不是"顺手加个
        // escape"，而是要先确认 manager 侧解的是哪一种）。
        if let Some(id) = filter.submitted_by_endpoint_id {
            query.push(format!("submittedByEndpointId={id}"));
        }
        let path = if query.is_empty() {
            "/v1/builds".to_string()
        } else {
            format!("/v1/builds?{}", query.join("&"))
        };
        let resp = self
            .http
            .get(self.url(&path))
            .header("X-Forge-Execution-Plan-Read-Version", "1")
            .bearer_auth(device_token)
            .send()
            .await
            .context("列出构建请求失败")?;
        super::parse_response(resp).await
    }

    /// `DELETE /v1/builds/{id}`——`forge cancel`（Ctrl+C 第二下、或显式命令）。
    pub async fn cancel_build(
        &self,
        device_token: &str,
        job_id: &str,
    ) -> Result<Result<CancelBuildResponse, Rejected>> {
        let resp = self
            .http
            .delete(self.url(&format!("/v1/builds/{job_id}")))
            .bearer_auth(device_token)
            .send()
            .await
            .context("取消构建请求失败")?;
        super::parse_response(resp).await
    }

    /// `POST /v1/builds/{id}/force-release`——`forge cancel --force`（docs/client/04
    /// 「状态未知（B5）」）。
    pub async fn force_release(
        &self,
        device_token: &str,
        job_id: &str,
    ) -> Result<Result<ForceReleaseResponse, Rejected>> {
        let resp = self
            .http
            .post(self.url(&format!("/v1/builds/{job_id}/force-release")))
            .bearer_auth(device_token)
            .send()
            .await
            .context("强制释放请求失败")?;
        super::parse_response(resp).await
    }

    /// `POST /v1/reports`——`forge report`（诊断报告上传，2026-08-27）。鉴权是 project token
    /// （跟 `submit_build` 同一类，这条命令不需要机器已注册 Endpoint 才能用）。`job_id` 有值
    /// 时带 `X-Forge-Job-Id`（挂在已有 job 上，不新造 id）；没有时（`forge report` 不带参数，
    /// register 失败这类场景）不带这个头，服务端建一份独立报告。`hostname` 有值时带
    /// `X-Forge-Client-Hostname`（可选 header，不给则服务端回落到 job 的 `submittedByHostname`）。
    ///
    /// `endpoint_id` 有值时带 `X-Forge-Client-Endpoint-Id`（2026-08-27 补，manager 侧
    /// `routes/reports.ts` 早就在读这个 header 落库、只是客户端一直没发，生产库这个字段
    /// 因此全是 NULL）——它是机器级身份（来自 `~/.forge/endpoint-secret.key`），比自报的
    /// `hostname` 区分度强（hostname 可能重名/改名，实测就撞过两个 worktree 同名的情况）。
    /// **但它仍然是客户端自报值，不是经过鉴权的机器身份**（project token 是全工程共用的，
    /// manager 没法从鉴权推出机器身份）——跟 `hostname` 同一个信任级别，不要在文档/提示里
    /// 把它包装成"已认证"。**取不到就不发这个 header（`None`），不发空串、不编占位值**——
    /// 服务端 `header(...) || null` 本来就正确处理"没带这个头"，发一个空串反而会在库里
    /// 造出一个"看起来有值、实际无意义"的字段，比 NULL 更难查。
    ///
    /// 大文件（截断前可能接近 200MB）——复用 `LARGE_TRANSFER_TIMEOUT`，不是
    /// `DEFAULT_REQUEST_TIMEOUT` 的 30 秒（跟 git bundle/全量同步上传同一个理由：这个体量
    /// 30 秒内传完不现实）。
    /// 不报进度的那条路（CLI `forge report` 用）——它就是 [`Self::upload_report_with_progress`]
    /// 传 `None` 的形态，**不是第二份实现**（打包/重传/分类那些决定只在 `report::upload` 里）。
    pub async fn upload_report(
        &self,
        project_token: &str,
        job_id: Option<&str>,
        hostname: Option<&str>,
        endpoint_id: Option<&str>,
        gzip_bytes: Vec<u8>,
    ) -> Result<Result<UploadReportResponse, Rejected>> {
        self.upload_report_with_progress(project_token, job_id, hostname, endpoint_id, gzip_bytes, None)
            .await
    }

    /// 同 [`Self::upload_report`]，但**边发边把已送出字节数写进 `progress`**（本机观察台的
    /// 「上报诊断报告」卡片要一条真进度条，不是一个假动画）。
    ///
    /// ## 为什么用流式 body 而不是"分块发多次请求"
    /// 报告是一个整体（manager 侧一次收完才落库），切成多次请求会改变服务端行为。这里只用
    /// `Body::wrap_stream` 把**同一个** body 换个喂法：字节一个不多一个不少，`Content-Length`
    /// 由 reqwest 按流长度补（`wrap_stream` 是 `sized` 的，因为每一项都是已知长度的 `Vec<u8>`）。
    ///
    /// ## `sent` 的口径（别把它读成"已到达 manager"）
    /// 计数器在**把一块交给传输层之前**加。所以它最多超前一个 `UPLOAD_CHUNK`，且**不能**用来
    /// 判断"服务端收完了"——那个结论只有一个来源：`send()` 返回了什么。进度条到 100% 只说明
    /// 本机发完了，`await` 还没回来就仍然不是成功（界面上要挡住"提前显示成功"）。
    pub async fn upload_report_with_progress(
        &self,
        project_token: &str,
        job_id: Option<&str>,
        hostname: Option<&str>,
        endpoint_id: Option<&str>,
        gzip_bytes: Vec<u8>,
        progress: Option<Arc<UploadProgress>>,
    ) -> Result<Result<UploadReportResponse, Rejected>> {
        let body = match progress.as_ref() {
            None => reqwest::Body::from(gzip_bytes),
            Some(progress) => {
                progress.begin(gzip_bytes.len() as u64);
                reqwest::Body::wrap_stream(upload_stream(gzip_bytes, progress.clone()))
            }
        };
        let mut req = self
            .http
            .post(self.url("/v1/reports"))
            .bearer_auth(project_token)
            .header(reqwest::header::CONTENT_TYPE, "application/gzip")
            .timeout(super::LARGE_TRANSFER_TIMEOUT)
            .body(body);
        if let Some(id) = job_id {
            req = req.header("X-Forge-Job-Id", id);
        }
        if let Some(name) = hostname {
            req = req.header("X-Forge-Client-Hostname", name);
        }
        if let Some(id) = endpoint_id {
            req = req.header("X-Forge-Client-Endpoint-Id", id);
        }
        let resp = req
            .send()
            .await
            .context("上传诊断报告失败（网络，视为瞬时）")?;
        let status = resp.status();
        if status.is_success() {
            let bytes = resp.bytes().await.context("读取响应体失败")?;
            let parsed = serde_json::from_slice(&bytes).with_context(|| {
                format!(
                    "响应体不符合协议（body={}）",
                    String::from_utf8_lossy(&bytes)
                )
            })?;
            return Ok(Ok(parsed));
        }
        // 507 REPORT_STORAGE_FULL / 503 REPORT_STORAGE_UNCONFIGURED 数字上是 5xx，但接口
        // 契约里都是明确定义的确定性拒绝（前者存储满了要人清理，后者 manager 压根没配存储
        // 目录、功能关闭）——都不是"服务器一时故障、重试就好"，不能套用 `parse_response`
        // 默认的"5xx=瞬时"判据，见 `classify_error_response_with` 文档注释。
        super::classify_error_response_with(resp, |s, _| {
            s.is_client_error() || s.as_u16() == 507 || s.as_u16() == 503
        })
        .await
        .map(Err)
    }

    /// `GET /v1/reports/:reportId`——`forge logs <jobId> --client` 的数据源。成功响应体是
    /// gzip 包原始字节，不是 JSON，跟 `get_build_logs`/`download_artifact` 同一个"成功分支
    /// 不能走 `parse_response<T>`"模式。
    ///
    /// 🔴 **2026-08-28 e2e-report 真机实测发现的真事故，已修**：这里原来没有 `.timeout(...)`
    /// 覆盖，落到 `new_http_client()` 的默认 `DEFAULT_REQUEST_TIMEOUT`（30s）——145MiB 的报告
    /// 连续两次卡在 ~30.4s 撞 `Infra(3)`，跟大小无关，是墙钟超时不是传输中断；直接 `curl
    /// --max-time 120` 打同一个 URL 完整下载成功、`time=51.256s`，证明服务端能完整吐出全部
    /// 字节，只是要 51s，客户端等不到 30s 就先撞了自己的超时——**上传路径（`upload_report`）
    /// 早就用了 `LARGE_TRANSFER_TIMEOUT`，这条新加的下载路径当时漏了同一类修复**。
    pub async fn get_report(
        &self,
        project_token: &str,
        report_id: &str,
    ) -> Result<Result<Vec<u8>, Rejected>> {
        let resp = self
            .http
            .get(self.url(&format!("/v1/reports/{report_id}")))
            .bearer_auth(project_token)
            .timeout(super::LARGE_TRANSFER_TIMEOUT)
            .send()
            .await
            .context("下载诊断报告失败（网络，视为瞬时）")?;
        if !resp.status().is_success() {
            return match super::classify_error_response(resp).await {
                Ok(rejected) => Ok(Err(rejected)),
                Err(err) => Err(err),
            };
        }
        let bytes = resp.bytes().await.context("读取诊断报告响应失败")?;
        Ok(Ok(bytes.to_vec()))
    }

    /// `GET /v1/jobs/:jobId/reports`——列出某个 job 挂过的所有诊断报告（`forge logs --client`
    /// 从里面挑 `createdAt` 最新的一份）。
    pub async fn list_job_reports(
        &self,
        project_token: &str,
        job_id: &str,
    ) -> Result<Result<Vec<ReportListItem>, Rejected>> {
        let resp = self
            .http
            .get(self.url(&format!("/v1/jobs/{job_id}/reports")))
            .bearer_auth(project_token)
            .send()
            .await
            .context("列出构建诊断报告失败（网络，视为瞬时）")?;
        super::parse_response(resp).await
    }

    /// `POST /v1/builds/:jobId/artifact-pull-observations`——产物拉取观测上报（design/20
    /// §6.1）。用 project token（§6.2），body 是 outbox 里序列化好的完整 POST body。2xx 表示
    /// manager 接受（含幂等重放 receivedCount=0）；4xx 是确定拒绝（outbox 侧进 dead-letter）；
    /// 网络/5xx 是瞬时（outbox 保留重放）。
    pub async fn post_artifact_pull_observations(
        &self,
        project_token: &str,
        job_id: &str,
        body: serde_json::Value,
    ) -> Result<Result<serde_json::Value, Rejected>> {
        let resp = self
            .http
            .post(self.url(&format!("/v1/builds/{job_id}/artifact-pull-observations")))
            .bearer_auth(project_token)
            .json(&body)
            .send()
            .await
            .context("上报产物拉取观测失败（网络，视为瞬时）")?;
        super::parse_response(resp).await
    }

    /// `GET /healthz`——`forge status` 的可达性探测。**不走 `parse_response`/`Rejected`
    /// 那一套**：这个端点手写在 `manager/src/app.ts`，不是 zod 生成管线的一部分，无鉴权，
    /// 也没有"业务判断"这回事（不存在"manager 拒绝了这次探活请求"的场景，要么连得上
    /// 拿到一个状态，要么连不上）。2xx（`status:"ok"`）和 503（`status:"degraded"`——db
    /// 查询失败但进程本身还活着）body 都是合法 JSON，两者都尝试解析：503 时如果还能读出
    /// `status:"degraded"`，这是比"完全连不上"更精确的信息，值得让调用方分开展示，不该
    /// 因为状态码不是 2xx 就把它和"网络层面连不上"混成同一种 `Err`。真正的 `Err` 只留给
    /// "请求本身失败"（网络/超时）或"body 不是预期的 JSON 形状"。
    pub async fn healthz(&self) -> Result<HealthzResponse> {
        let resp = self
            .http
            .get(self.url("/healthz"))
            .send()
            .await
            .context("探活请求失败")?;
        let bytes = resp.bytes().await.context("读取 /healthz 响应体失败")?;
        serde_json::from_slice(&bytes).with_context(|| {
            format!(
                "/healthz 响应体不符合预期格式（body={}）",
                String::from_utf8_lossy(&bytes)
            )
        })
    }
}

/// 上传进度：**两个原子量，没有回调、没有 channel**。
///
/// 消费方（本机观察台的进度轮询）本来就是"每隔几百毫秒读一次当前值"，为这种读法搭一套订阅/
/// 广播是多余的结构——而且回调形态会逼着调用方关心"回调跑在哪个线程上"（本仓库在
/// `UiState::forge_program` 的注释里为同一件事踩过一次线程本地状态的坑）。
///
/// `total` 在**开始发之前**就被设成 gzip 包长度（那之前它是 0）。所以消费方只需要看这两个数：
/// `total == 0` ⇒ 还在打包（包还没构造出来，进度不可知，**不要显示一个假的百分比**）；
/// `total > 0` ⇒ 正在发，`sent / total` 就是真实进度。
#[derive(Debug, Default)]
pub struct UploadProgress {
    sent: std::sync::atomic::AtomicU64,
    total: std::sync::atomic::AtomicU64,
}

impl UploadProgress {
    /// 开始一次发送：记下总量并把已发送清零（重试时重新走一遍，不会把两次的字节数叠加）。
    pub fn begin(&self, total: u64) {
        use std::sync::atomic::Ordering;
        self.total.store(total, Ordering::Relaxed);
        self.sent.store(0, Ordering::Relaxed);
    }

    /// 已交给传输层的字节数（口径见 [`ManagerClient::upload_report_with_progress`]）。
    pub fn sent(&self) -> u64 {
        self.sent.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// 这次要发的总字节数；**0 = 还不知道**（还没开始发）。
    pub fn total(&self) -> u64 {
        self.total.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// 每次交给传输层的块大小。
///
/// 只影响进度的**粒度**与 `sent` 的超前量（见 `upload_report_with_progress` 的口径说明），
/// 不影响线上字节。256 KiB 是"一次系统调用搬得动、又能让进度条看起来连续"的量级。
const UPLOAD_CHUNK: usize = 256 * 1024;

/// 把一整块 `Vec<u8>` 变成**一块一块喂、每喂一块记一次数**的流。
///
/// ⚠️ **不复制整份数据**：每轮只 `to_vec()` 出当前这一块（`UPLOAD_CHUNK` 字节），原始 `Vec`
/// 一直持有到最后一块发完。反过来做（先把整个 Vec 切成 `Vec<Vec<u8>>`）会对上百 MB 的报告
/// 产生同样的内存峰值，而且 `split_off` 从头切是 O(n²/块大小) 的拷贝。
fn upload_stream(
    bytes: Vec<u8>,
    progress: Arc<UploadProgress>,
) -> impl Stream<Item = std::io::Result<Vec<u8>>> + Send + 'static {
    futures_util::stream::unfold((bytes, 0usize), move |(buf, offset)| {
        let progress = progress.clone();
        async move {
            if offset >= buf.len() {
                return None;
            }
            let end = (offset + UPLOAD_CHUNK).min(buf.len());
            let chunk = buf[offset..end].to_vec();
            progress
                .sent
                .fetch_add(chunk.len() as u64, std::sync::atomic::Ordering::Relaxed);
            Some((Ok(chunk), (buf, end)))
        }
    })
}

#[derive(Debug, Clone, Deserialize)]
pub struct HealthzResponse {
    pub status: String,
    #[allow(dead_code)] // 目前只用 status 判断可达性/健康度，db 字段保留供以后需要时用，不强行消费
    pub db: String,
}

/// `POST /v1/reports` 的 201 响应（接口契约，manager-dev 按这个字段名建服务端）。
#[derive(Debug, Clone, Deserialize)]
pub struct UploadReportResponse {
    #[serde(rename = "reportId")]
    pub report_id: String,
    /// 2026-08-28 起 `cli/report.rs` 真正消费这个字段——不能用外层请求"想挂的" jobId 来
    /// 判断上传成功提示该说什么，因为 JOB_NOT_FOUND 退化重传后请求层面的 jobId 和服务端
    /// 真正落库的 jobId 不是同一个值，必须以响应里回显的这个为准。
    #[serde(rename = "jobId")]
    pub job_id: Option<String>,
    #[serde(rename = "sizeBytes")]
    #[allow(dead_code)]
    // 展示用；当前 cli/report.rs 用本地已知的 gzip 长度，不强行消费这个回显值
    pub size_bytes: u64,
    #[serde(rename = "createdAt")]
    #[allow(dead_code)]
    pub created_at: u64,
}

/// `GET /v1/jobs/:jobId/reports` 列表项（接口契约）。
#[derive(Debug, Clone, Deserialize)]
pub struct ReportListItem {
    #[serde(rename = "reportId")]
    pub report_id: String,
    #[serde(rename = "sizeBytes")]
    #[allow(dead_code)]
    pub size_bytes: u64,
    #[serde(rename = "createdAt")]
    pub created_at: u64,
    #[allow(dead_code)] // 展示用，当前 forge logs --client 只按 createdAt 挑最新，不强行消费
    pub hostname: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::test_support::spawn;
    use axum::extract::{Path, Query};
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::{delete, get, post, put};
    use axum::{Json, Router};
    use forge_proto::generated::build_snapshot::BuildSnapshotStatus;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// `parse_response` 是这批里唯一非平凡的新逻辑（`api/mod.rs` 的两层 `Result` 分类）——
    /// 这条测试直接断言分类结果本身，覆盖三种情况：2xx 成功、4xx 确定拒绝（`Ok(Err(Rejected))`）、
    /// 5xx 瞬时失败（`Err`）。同时顺带验证 `bearer_auth` 真的把 token 放进了
    /// `Authorization` 头——用一个校验头部、不匹配就 401 的 handler，不额外起第二套断言路径。
    ///
    /// 【迁移记录，决策 X / docs/design/16 M0-a】这条测试原本挂在 `register_device` 上
    /// （`POST /v1/devices/register`），路由随机器登记层删除后**整体迁到 `renew_lease`**
    /// ——断言的分类语义（parse_response 对 2xx/4xx/5xx 的三分）与具体端点无关，删路由
    /// 不该把这个 crate 里唯一的 parse_response 三分类覆盖一起带走。
    #[tokio::test]
    async fn parse_response_classifies_2xx_4xx_5xx_correctly() {
        let call_count = Arc::new(AtomicUsize::new(0));
        let router = Router::new().route(
            "/v1/builds/{id}/lease",
            put({
                let call_count = call_count.clone();
                move |headers: HeaderMap, axum::extract::Path(id): axum::extract::Path<String>| {
                    let call_count = call_count.clone();
                    async move {
                        assert_eq!(id, "job_cls1", "路径参数应原样透传");
                        let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
                        if auth != "Bearer tok_cls1" {
                            return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"error": "bad token"})));
                        }
                        match call_count.fetch_add(1, Ordering::SeqCst) {
                            0 => (StatusCode::OK, Json(serde_json::json!({"leaseUntil": 1_700_000_000_u64}))),
                            1 => (StatusCode::CONFLICT, Json(serde_json::json!({"error": "lease expired", "code": "LEASE_EXPIRED"}))),
                            _ => (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"error": "boom", "code": "INTERNAL"}))),
                        }
                    }
                }
            }),
        );
        let base = spawn(router).await;
        let client = ManagerClient::new(base);

        let first = client
            .renew_lease("tok_cls1", "job_cls1")
            .await
            .expect("第一次请求本身不应失败")
            .expect("2xx 应该解析成 Ok(Ok(_))");
        assert_eq!(first.lease_until, 1_700_000_000);

        let second = client
            .renew_lease("tok_cls1", "job_cls1")
            .await
            .expect("409 请求本身不应失败（连接/传输是正常的）");
        match second {
            Err(rejected) => {
                assert_eq!(rejected.http_status, Some(409));
                assert_eq!(rejected.code.as_deref(), Some("LEASE_EXPIRED"));
            }
            Ok(_) => panic!("409 应该分类成 Ok(Err(Rejected))，不是 Ok(Ok(_))"),
        }

        let third = client.renew_lease("tok_cls1", "job_cls1").await;
        assert!(
            third.is_err(),
            "500 应该分类成瞬时错误 Err，不是 Ok(Err(Rejected))——调用方应该退避重试而不是当成确定判断"
        );
    }

    /// 🔴 2026-08-28 真机缺陷回归（前向兼容，QA 用 v0.7.6 实测撞出）：服务端 job 带
    /// `errorCode = WORKSPACE_NOT_WRITABLE`（或任何未来新增码），旧 client 的 serde 闭集
    /// 枚举解析当场 "unknown variant" 硬崩，用户看到「响应体不符合协议」+Infra(3) 而不是
    /// 真实原因。修复后 `parse_response` 会先净化未知 errorCode（置 null + 打警告），
    /// 类型化解析照常成功。这条测试喂**当前协议里不存在**的码——防的是"未来再加错误码"
    /// 这件事本身。
    #[tokio::test]
    async fn get_build_tolerates_unknown_future_error_code() {
        let router = Router::new().route(
            "/v1/builds/{id}",
            get(|| async {
                Json(serde_json::json!({
                    "jobId": "job_test1", "project": "demo", "command": ["true"], "artifacts": [],
                    "status": "failed", "timeline": {"createdAt": 1},
                    "jobSecret": "secret1", "runner": null,
                    "workspaceQueuePosition": null, "runnerQueuePosition": null,
                    "etaSeconds": null, "uncertainSince": null, "syncStats": null,
                    "allocationStats": null, "executionStats": null,
                    "error": "workspace not writable", "errorCode": "SOME_FUTURE_CODE",
                    "jobSecretExpiresAt": null
                }))
            }),
        );
        let client = ManagerClient::new(spawn(router).await);

        // 不 panic、不报"协议错误"（Err 分支是 anyhow 传输/解析失败）：必须解析成 Ok(Ok(_))。
        let snapshot = client
            .get_build("test-token", "job_test1")
            .await
            .expect("未知错误码不该让请求失败")
            .expect("未知错误码不该被当成 Rejected——净化后应正常解析成快照");
        assert_eq!(
            snapshot.status,
            BuildSnapshotStatus::Failed,
            "其余字段不受影响，job 状态照常可读"
        );
        assert_eq!(
            snapshot.error.as_deref(),
            Some("workspace not writable"),
            "错误文本照常可读——用户看得到真实原因"
        );
        assert_eq!(
            snapshot.error_code, None,
            "未知码被净化成 None（原始字符串由警告路径打出，见 strip_unknown_error_codes 的单测）"
        );
    }

    #[tokio::test]
    async fn device_network_parameters_hits_path_with_device_token_and_parses() {
        let router = Router::new().route(
            "/v1/devices/me/network-parameters",
            get(|headers: HeaderMap| async move {
                let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
                assert_eq!(auth, "Bearer dev-token-1", "network-parameters 应该用 device_token 做 Bearer 鉴权");
                Json(serde_json::json!({
                    "alpn": "forge/data/1",
                    "capabilityKeys": [{"kid": "cap-key-0123456789abcdef", "notAfter": null, "notBefore": 0, "publicKey": "a".repeat(64)}],
                    "dataPlaneWireVersion": 1,
                    "endpointAddressTtlSeconds": 120,
                    "relayUrls": ["https://relay-a.example.com"],
                }))
            }),
        );
        let base = spawn(router).await;
        let client = ManagerClient::new(base);

        let params = client
            .device_network_parameters("dev-token-1")
            .await
            .expect("请求不应失败")
            .expect("应该解析成功");
        assert_eq!(params.alpn, "forge/data/1");
        assert_eq!(params.relay_urls, vec!["https://relay-a.example.com"]);
        assert_eq!(params.endpoint_address_ttl_seconds.get(), 120);
    }

    #[tokio::test]
    async fn submit_build_sends_device_token_and_round_trips_project_field() {
        let router = Router::new().route(
            "/v1/builds",
            post(|headers: HeaderMap, Json(body): Json<serde_json::Value>| async move {
                let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
                assert_eq!(auth, "Bearer dev-token-1", "submit_build 应该用 device_token 做 Bearer 鉴权，不是 bootstrap key");
                let project = body.get("project").and_then(|v| v.as_str()).unwrap_or_default();
                Json(serde_json::json!({
                    "jobId": "job_test1", "jobSecret": "secret1", "status": "leased",
                    "workspaceQueuePosition": 0, "wsPath": format!("/srv/forge/ws/dev_x/{project}/src")
                }))
            }),
        );
        let base = spawn(router).await;
        let client = ManagerClient::new(base);

        let req: CreateBuildRequest = serde_json::from_value(serde_json::json!({
            "project": "acme-app", "command": ["assembleDebug"], "artifacts": [],
            "imageTag": "img:1", "onConflict": "queue",
            "config": {"image": {"source": "registry", "image": "img:1"}, "mounts": [], "sync": {"exclude": []}, "env": {}, "dockerArgs": {}}
        }))
        .expect("构造测试用 CreateBuildRequest 失败");

        let resp = client
            .submit_build("dev-token-1", req)
            .await
            .expect("请求本身不应失败")
            .expect("应该解析成功");
        assert_eq!(resp.job_id.as_str(), "job_test1");
        assert_eq!(
            resp.ws_path.as_deref(),
            Some("/srv/forge/ws/dev_x/acme-app/src")
        );
    }

    #[tokio::test]
    async fn renew_lease_and_ready_hit_expected_paths() {
        let router = Router::new()
            .route(
                "/v1/builds/{id}/lease",
                put(|Path(id): Path<String>| async move {
                    assert_eq!(id, "job_test1");
                    Json(serde_json::json!({"leaseUntil": 1_700_000_000_u64}))
                }),
            )
            .route(
                "/v1/builds/{id}/ready",
                post(|Path(id): Path<String>, Json(_body): Json<serde_json::Value>| async move {
                    assert_eq!(id, "job_test1");
                    Json(serde_json::json!({"status": "ok", "etaSeconds": null, "runnerQueuePosition": null}))
                }),
            );
        let base = spawn(router).await;
        let client = ManagerClient::new(base);

        let lease = client
            .renew_lease("dev-token-1", "job_test1")
            .await
            .expect("续租请求不应失败")
            .expect("续租应该成功");
        assert_eq!(lease.lease_until, 1_700_000_000);

        let ready_req: PostReadyRequest = serde_json::from_value(serde_json::json!({
            "reservationId": "rsv_1", "manifestVersion": 1,
            "syncStats": {"mode": "full", "files": 1, "bytes": 1}
        }))
        .expect("构造测试用 PostReadyRequest 失败");
        let ready = client
            .ready("dev-token-1", "job_test1", ready_req)
            .await
            .expect("ready 请求不应失败")
            .expect("ready 应该成功");
        assert_eq!(ready.status, "ok");
    }

    #[tokio::test]
    async fn get_build_decodes_as_typed_build_snapshot() {
        let router = Router::new().route(
            "/v1/builds/{id}",
            get(|Path(id): Path<String>| async move {
                Json(serde_json::json!({
                    "jobId": id, "project": "acme-app", "command": ["true"], "artifacts": [],
                    "status": "running", "timeline": {"createdAt": 1_700_000_000_u64},
                    "jobSecret": "js_test1"
                }))
            }),
        );
        let base = spawn(router).await;
        let client = ManagerClient::new(base);

        let snapshot = client
            .get_build("dev-token-1", "job_test1")
            .await
            .expect("查询不应失败")
            .expect("查询应该成功");
        assert_eq!(snapshot.job_id.as_str(), "job_test1");
        assert!(matches!(
            snapshot.status,
            forge_proto::generated::build_snapshot::BuildSnapshotStatus::Running
        ));
        assert_eq!(
            snapshot.job_secret.map(|s| s.to_string()),
            Some("js_test1".to_string())
        );
    }

    /// `list_builds` 的三个过滤参数都是 `Option`——本条同时验证两个方向：传了要拼进查询串
    /// （服务端能读到），不传就不能出现在查询串里（不能拼出 `?limit=`，否则服务端收到空字符串
    /// 会解析失败）。用 `State` 记服务端**实际看到的整张 query map**，比反过来断言响应体更直接。
    ///
    /// 🔴 **三个值刻意取互不相同的字符串**：`workspace_tag` 与 `submitted_by_endpoint_id`
    /// 类型完全相同（`Option<&str>`），实现里把两者拼反时，两个方向的表现都是"一个变短的
    /// 列表"，从结果上根本区分不开——只有"值各不相同 + 按**参数名**断言"才抓得住这种写反。
    /// （这也是为什么入参做成了结构体而不是位置参数。）
    #[tokio::test]
    async fn list_builds_appends_each_query_param_only_when_provided() {
        let seen: Arc<std::sync::Mutex<Vec<HashMap<String, String>>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let router = Router::new().route(
            "/v1/builds",
            get({
                let seen = seen.clone();
                move |Query(params): Query<HashMap<String, String>>| {
                    let seen = seen.clone();
                    async move {
                        seen.lock().unwrap().push(params);
                        Json(serde_json::json!({"items": []}))
                    }
                }
            }),
        );
        let base = spawn(router).await;
        let client = ManagerClient::new(base);

        // ① 三个都给（值互不相同，任何一个拼错名字都会被下面的等值断言抓到）
        let _ = client
            .list_builds(
                "dev-token-1",
                ListBuildsFilter {
                    limit: Some(5),
                    workspace_tag: Some("wst_only_tag"),
                    submitted_by_endpoint_id: Some("aa_only_endpoint_bb"),
                },
            )
            .await
            .expect("三个参数都给的请求不应失败")
            .expect("应该成功");

        // ② 一个都不给 ⇒ 查询串里不该有任何键
        let _ = client
            .list_builds("dev-token-1", ListBuildsFilter::default())
            .await
            .expect("不带任何过滤的请求不应失败")
            .expect("应该成功");

        // ③ 只给机器维度（`forge jobs` 的新默认形态）⇒ **不能顺手把 workspaceTag 也发出去**
        let _ = client
            .list_builds(
                "dev-token-1",
                ListBuildsFilter {
                    limit: Some(20),
                    submitted_by_endpoint_id: Some("aa_only_endpoint_bb"),
                    ..Default::default()
                },
            )
            .await
            .expect("只按机器过滤的请求不应失败")
            .expect("应该成功");

        let seen = seen.lock().unwrap();
        let mut all_three = HashMap::new();
        all_three.insert("limit".to_string(), "5".to_string());
        all_three.insert("workspaceTag".to_string(), "wst_only_tag".to_string());
        all_three.insert(
            "submittedByEndpointId".to_string(),
            "aa_only_endpoint_bb".to_string(),
        );
        let mut machine_only = HashMap::new();
        machine_only.insert("limit".to_string(), "20".to_string());
        machine_only.insert(
            "submittedByEndpointId".to_string(),
            "aa_only_endpoint_bb".to_string(),
        );
        assert_eq!(
            seen.as_slice(),
            [all_three, HashMap::new(), machine_only],
            "每个参数都必须只在给了值时出现、且出现在**自己的名字**下（原样打印三次请求服务端看到的 query）"
        );
    }

    #[tokio::test]
    async fn cancel_build_and_force_release_hit_expected_methods_and_paths() {
        let router = Router::new()
            .route(
                "/v1/builds/{id}",
                delete(|Path(id): Path<String>| async move {
                    Json(serde_json::json!({"jobId": id, "status": "cancel_requested"}))
                }),
            )
            .route(
                "/v1/builds/{id}/force-release",
                post(|Path(id): Path<String>| async move {
                    let _ = id;
                    Json(serde_json::json!({"fenced": true, "status": "canceled"}))
                }),
            );
        let base = spawn(router).await;
        let client = ManagerClient::new(base);

        let cancel = client
            .cancel_build("dev-token-1", "job_test1")
            .await
            .expect("cancel 请求不应失败")
            .expect("cancel 应该成功");
        assert_eq!(cancel.job_id.as_str(), "job_test1");
        assert!(matches!(cancel.status, forge_proto::generated::cancel_build_response::CancelBuildResponseStatus::CancelRequested));

        let force = client
            .force_release("dev-token-1", "job_test1")
            .await
            .expect("force-release 请求不应失败")
            .expect("force-release 应该成功");
        assert!(force.fenced);
        assert_eq!(force.status, "canceled");
    }

    /// 【reviewer 指出，全文件唯一没有测试的公开方法，已补】`healthz()` 故意不走
    /// `parse_response`/`Rejected` 那一套（见方法文档注释）——这条测试锁住两件事：①2xx
    /// 正常解析；②503（服务降级，`db` 查询失败但进程本身还活着）**同样要能解析出
    /// `status:"degraded"`**，不能因为状态码不是 2xx 就被当成"完全连不上"处理掉，那正是
    /// `healthz()` 跟其它端点不一样的地方。
    #[tokio::test]
    async fn healthz_parses_both_ok_and_degraded_bodies() {
        let call_count = Arc::new(AtomicUsize::new(0));
        let router = Router::new().route(
            "/healthz",
            get({
                let call_count = call_count.clone();
                move || {
                    let call_count = call_count.clone();
                    async move {
                        match call_count.fetch_add(1, Ordering::SeqCst) {
                            0 => (
                                StatusCode::OK,
                                Json(serde_json::json!({"status": "ok", "db": "ok"})),
                            )
                                .into_response(),
                            _ => (
                                StatusCode::SERVICE_UNAVAILABLE,
                                Json(serde_json::json!({"status": "degraded", "db": "error"})),
                            )
                                .into_response(),
                        }
                    }
                }
            }),
        );
        let base = spawn(router).await;
        let client = ManagerClient::new(base);

        let ok = client.healthz().await.expect("2xx 应该解析成功");
        assert_eq!(ok.status, "ok");

        let degraded = client
            .healthz()
            .await
            .expect("503 也应该解析成功——db 挂了但进程还活着，不是「连不上」");
        assert_eq!(degraded.status, "degraded");
    }

    /// `forge report`：验证 `Content-Type: application/gzip`、`Authorization: Bearer <project
    /// token>`、有 jobId 时带 `X-Forge-Job-Id`、没有时不带这个头、有 hostname 时带
    /// `X-Forge-Client-Hostname`——任何一件错了服务端都收不对。
    #[tokio::test]
    async fn upload_report_sends_expected_headers_and_body_with_and_without_job_id() {
        type SeenHeaders = Vec<(Option<String>, Option<String>, Option<String>)>;
        let seen_headers: Arc<std::sync::Mutex<SeenHeaders>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let router = Router::new().route(
            "/v1/reports",
            post({
                let seen = seen_headers.clone();
                move |headers: HeaderMap, body: axum::body::Bytes| {
                    let seen = seen.clone();
                    async move {
                        assert_eq!(
                            headers.get("authorization").and_then(|v| v.to_str().ok()),
                            Some("Bearer proj-token-1"),
                            "应该用 project token 做 Bearer 鉴权"
                        );
                        assert_eq!(
                            headers.get("content-type").and_then(|v| v.to_str().ok()),
                            Some("application/gzip"),
                            "Content-Type 必须是 application/gzip"
                        );
                        assert_eq!(body.as_ref(), b"fake-gzip-bytes", "body 应该原样透传 gzip 字节");
                        seen.lock().unwrap().push((
                            headers.get("x-forge-job-id").and_then(|v| v.to_str().ok()).map(str::to_string),
                            headers.get("x-forge-client-hostname").and_then(|v| v.to_str().ok()).map(str::to_string),
                            headers.get("x-forge-client-endpoint-id").and_then(|v| v.to_str().ok()).map(str::to_string),
                        ));
                        (
                            StatusCode::CREATED,
                            Json(serde_json::json!({"reportId": "rep_1", "jobId": serde_json::Value::Null, "sizeBytes": 15, "createdAt": 1_700_000_000_u64})),
                        )
                    }
                }
            }),
        );
        let base = spawn(router).await;
        let client = ManagerClient::new(base);

        let with_job = client
            .upload_report(
                "proj-token-1",
                Some("job_1"),
                Some("mac-dev1"),
                Some("ep_abc123"),
                b"fake-gzip-bytes".to_vec(),
            )
            .await
            .expect("请求本身不应失败")
            .expect("2xx 应该解析成功");
        assert_eq!(with_job.report_id, "rep_1");

        let without_job = client
            .upload_report(
                "proj-token-1",
                None,
                None,
                None,
                b"fake-gzip-bytes".to_vec(),
            )
            .await
            .expect("请求本身不应失败")
            .expect("2xx 应该解析成功");
        assert_eq!(without_job.report_id, "rep_1");

        let seen = seen_headers.lock().unwrap();
        assert_eq!(
            seen.as_slice(),
            [
                (
                    Some("job_1".to_string()),
                    Some("mac-dev1".to_string()),
                    Some("ep_abc123".to_string())
                ),
                (None, None, None),
            ],
            "有 jobId/hostname/endpointId 时应该带对应的头，没有时不该带（不该发空串或占位值）"
        );
    }

    /// 413/507/503 是确定拒绝（`Ok(Err(Rejected))`），不是瞬时错误——`cli/report.rs` 要能按
    /// `http_status` 分流成人能看懂的提示，这里先锁住"分类正确"这一半。507/503 数字上都是
    /// 5xx，是这条测试真正要守住的反直觉部分（4xx 走默认判据本来就对）。
    #[tokio::test]
    async fn upload_report_classifies_413_507_and_503_as_rejected_not_transient() {
        let call_count = Arc::new(AtomicUsize::new(0));
        let router = Router::new().route(
            "/v1/reports",
            post({
                let call_count = call_count.clone();
                move || {
                    let call_count = call_count.clone();
                    async move {
                        match call_count.fetch_add(1, Ordering::SeqCst) {
                            0 => (StatusCode::PAYLOAD_TOO_LARGE, Json(serde_json::json!({"error": "太大了", "code": "REPORT_TOO_LARGE"}))).into_response(),
                            1 => (StatusCode::INSUFFICIENT_STORAGE, Json(serde_json::json!({"error": "存储满了", "code": "REPORT_STORAGE_FULL"}))).into_response(),
                            _ => (StatusCode::SERVICE_UNAVAILABLE, Json(serde_json::json!({"error": "没配存储目录", "code": "REPORT_STORAGE_UNCONFIGURED"}))).into_response(),
                        }
                    }
                }
            }),
        );
        let base = spawn(router).await;
        let client = ManagerClient::new(base);

        let too_large = client
            .upload_report("proj-token-1", None, None, None, vec![0u8; 10])
            .await
            .expect("请求本身不应失败");
        assert_eq!(too_large.err().map(|r| r.http_status), Some(Some(413)));

        let storage_full = client
            .upload_report("proj-token-1", None, None, None, vec![0u8; 10])
            .await
            .expect("请求本身不应失败");
        assert_eq!(storage_full.err().map(|r| r.http_status), Some(Some(507)));

        let unconfigured = client
            .upload_report("proj-token-1", None, None, None, vec![0u8; 10])
            .await
            .expect("请求本身不应失败");
        match unconfigured {
            Err(rejected) => {
                assert_eq!(rejected.http_status, Some(503));
                assert_eq!(
                    rejected.code.as_deref(),
                    Some("REPORT_STORAGE_UNCONFIGURED")
                );
            }
            Ok(_) => panic!("503 应该分类成 Ok(Err(Rejected))，不是 Ok(Ok(_))"),
        }
    }

    /// `forge logs --client` 数据源：下载报告成功时拿到原始 gzip 字节（不是 JSON 解析），
    /// 404（job 没上传过报告）分类成确定拒绝。
    #[tokio::test]
    async fn get_report_returns_raw_bytes_on_success_and_rejected_on_404() {
        let router = Router::new().route(
            "/v1/reports/{id}",
            get(|Path(id): Path<String>| async move {
                if id == "rep_1" {
                    (
                        StatusCode::OK,
                        [(axum::http::header::CONTENT_TYPE, "application/gzip")],
                        b"gzip-body".to_vec(),
                    )
                        .into_response()
                } else {
                    (
                        StatusCode::NOT_FOUND,
                        Json(serde_json::json!({"error": "not found", "code": "REPORT_NOT_FOUND"})),
                    )
                        .into_response()
                }
            }),
        );
        let base = spawn(router).await;
        let client = ManagerClient::new(base);

        let ok = client
            .get_report("proj-token-1", "rep_1")
            .await
            .expect("请求本身不应失败")
            .expect("2xx 应该拿到原始字节");
        assert_eq!(ok, b"gzip-body".to_vec());

        let missing = client
            .get_report("proj-token-1", "rep_missing")
            .await
            .expect("请求本身不应失败");
        assert!(matches!(missing, Err(rejected) if rejected.http_status == Some(404)));
    }

    /// `forge logs --client` 挑"最新一份"靠 `createdAt`——这里只验证列表本身能正确解析成
    /// 类型化数组（挑选逻辑在 `cli/logs.rs`，属于编排层，不是这一层的职责）。
    #[tokio::test]
    async fn list_job_reports_decodes_typed_array() {
        let router = Router::new().route(
            "/v1/jobs/{id}/reports",
            get(|Path(_id): Path<String>| async move {
                Json(serde_json::json!([
                    {"reportId": "rep_1", "sizeBytes": 100, "createdAt": 1_700_000_000_u64, "hostname": "mac-dev1"},
                    {"reportId": "rep_2", "sizeBytes": 200, "createdAt": 1_700_000_100_u64, "hostname": null},
                ]))
            }),
        );
        let base = spawn(router).await;
        let client = ManagerClient::new(base);

        let list = client
            .list_job_reports("proj-token-1", "job_1")
            .await
            .expect("请求本身不应失败")
            .expect("应该解析成功");
        assert_eq!(list.len(), 2);
        assert_eq!(list[1].report_id, "rep_2");
        assert_eq!(list[1].created_at, 1_700_000_100);
    }

    /// 发布物请求必须显式覆盖 30 秒默认超时；否则慢速但健康的发布物下载会在默认超时处
    /// 静默失败。用 `Request::timeout()` 直接读回构造结果，避免真的等待 31 秒。
    #[test]
    fn client_release_download_request_uses_large_transfer_timeout() {
        let client = ManagerClient::new("https://manager.example");
        let request = client
            .client_release_download_request("9.9.9", "macos-arm64")
            .build()
            .expect("构造发布物请求不应失败");
        assert_eq!(request.url().path(), "/v1/client/releases/9.9.9/download/macos-arm64");
        assert_eq!(request.timeout(), Some(&crate::api::LARGE_TRANSFER_TIMEOUT));
    }

    /// 从生产 `impl ManagerClient` 中取出每个 async 方法的真实函数体，避免把注释里的
    /// `.timeout(` 当成实现。函数体边界用字符串/注释状态扫描，不用全文第一次命中。
    fn production_async_method_bodies(source: &str) -> Vec<(String, &str)> {
        fn body_from(source: &str, start: usize) -> &str {
            let bytes = source.as_bytes();
            let open = (start..bytes.len())
                .find(|&index| bytes[index] == b'{')
                .expect("async fn 应该有函数体");
            let mut depth = 0_usize;
            let mut state = 0_u8; // 0 normal, 1 string, 2 char, 3 line comment, 4 block comment
            let mut index = open;
            while index < bytes.len() {
                match state {
                    0 => match bytes[index] {
                        b'/' if bytes.get(index + 1) == Some(&b'/') => {
                            state = 3;
                            index += 1;
                        }
                        b'/' if bytes.get(index + 1) == Some(&b'*') => {
                            state = 4;
                            index += 1;
                        }
                        b'"' => state = 1,
                        b'\'' => state = 2,
                        b'{' => depth += 1,
                        b'}' => {
                            depth -= 1;
                            if depth == 0 {
                                return &source[start..=index];
                            }
                        }
                        _ => {}
                    },
                    1 => {
                        if bytes[index] == b'\\' {
                            index += 1;
                        } else if bytes[index] == b'"' {
                            state = 0;
                        }
                    }
                    2 => {
                        if bytes[index] == b'\\' {
                            index += 1;
                        } else if bytes[index] == b'\'' {
                            state = 0;
                        }
                    }
                    3 if bytes[index] == b'\n' => state = 0,
                    3 => {}
                    4 if bytes[index] == b'*' && bytes.get(index + 1) == Some(&b'/') => {
                        state = 0;
                        index += 1;
                    }
                    4 => {}
                    _ => unreachable!(),
                }
                index += 1;
            }
            panic!("async fn 函数体没有闭合");
        }

        let production = source
            .split("#[cfg(test)]")
            .next()
            .expect("manager.rs 应该有测试模块边界");
        let impl_start = production
            .find("impl ManagerClient {")
            .expect("manager.rs 应该有 ManagerClient impl");
        let impl_source = &production[impl_start..];
        let mut methods = Vec::new();
        let mut offset = 0_usize;
        for line in impl_source.split_inclusive('\n') {
            let trimmed = line.trim_start();
            let is_async = trimmed.starts_with("async fn ")
                || trimmed.starts_with("pub async fn ")
                || trimmed.starts_with("pub(crate) async fn ");
            if is_async {
                let name = trimmed
                    .split_once("async fn ")
                    .and_then(|(_, rest)| rest.split_once('('))
                    .map(|(name, _)| name.to_string())
                    .expect("async fn 应该有名称");
                let start = impl_start + offset + (line.len() - trimmed.len());
                methods.push((name, start));
            }
            offset += line.len();
        }
        methods
            .into_iter()
            .map(|(name, start)| (name, body_from(production, start)))
            .collect()
    }

    /// 传输方法的超时集合是一个 tripwire：新增外部请求而忘记显式分类时，这条测试会立刻
    /// 报出多出来的方法名；发布物下载入口通过同一个带 `LARGE_TRANSFER_TIMEOUT` 的 helper
    /// 继承长超时，不需要复制第二份 timeout 逻辑。
    #[test]
    fn transport_timeout_classification_is_pinned() {
        let source = include_str!("manager.rs");
        let methods = production_async_method_bodies(source);
        let helper_start = source
            .find("fn client_release_download_request(")
            .expect("发布物请求 helper 不应消失");
        let helper = &source[helper_start..];
        let helper_has_large_timeout = helper
            .lines()
            .take_while(|line| !line.trim_start().starts_with("pub async fn "))
            .any(|line| line.trim_start().starts_with(".timeout(super::LARGE_TRANSFER_TIMEOUT)"));
        assert!(helper_has_large_timeout, "发布物请求 helper 必须设置长传输超时");

        /// 一个方法**自己**有没有分类：写死长超时，或用带长超时的发布物 helper。
        fn has_direct_timeout(body: &str, helper_ok: bool) -> bool {
            body.lines()
                .any(|line| line.trim_start().starts_with(".timeout(super::LARGE_TRANSFER_TIMEOUT)"))
                || (helper_ok
                    && body
                        .lines()
                        .any(|line| line.trim_start().starts_with(".client_release_download_request(")))
        }
        let directly_classified: std::collections::BTreeSet<String> = methods
            .iter()
            .filter(|(_, body)| has_direct_timeout(body, helper_has_large_timeout))
            .map(|(name, _)| name.clone())
            .collect();

        // 🔴 委托也算分类，但**必须判目标自身有没有分类**（2026-09-15 补）：
        // `download_client_release` → `_with_progress`、`upload_report` → `upload_report_with_progress`
        // 都是这一形状（薄封装，超时留在带进度的那一份里，不复制第二份）。
        // ⚠️ 只看"body 里提到了 `<name>_with_progress`"是不成立的：把超时从那一位删掉，
        // 两个入口会**一起**变成"看起来有分类"，而这条 tripwire 一声不响。
        let delegates_to_classified = |name: &str, body: &str| -> bool {
            let target = format!("{name}_with_progress");
            body.lines().any(|line| line.contains(&format!("{target}(")))
                && directly_classified.contains(&target)
        };

        let unclassified: std::collections::BTreeSet<_> = methods
            .iter()
            .filter(|(name, body)| {
                !(directly_classified.contains(name.as_str()) || delegates_to_classified(name, body))
            })
            .map(|(name, _)| name.as_str())
            .collect();
        // ⚠️ **加一个 `pub async fn` 到 `impl ManagerClient` 就会让这条 tripwire 变红**——
        // 那是刻意的：它逼你在"这个小请求该等多久"上表个态，而不是让新方法默默用默认值。
        // `create_debug_session` 落在这一档：它是一次元数据写入（manager 只往内存 Map +
        // 一行 DB 插一条记录），30 秒的默认请求超时对它绰绰有余，**不需要**单独放宽。
        let expected: std::collections::BTreeSet<_> = [
            "cancel_build",
            "create_debug_session",
            "device_network_parameters",
            "force_release",
            "get_build",
            "get_build_snapshot",
            "get_build_with_invocation",
            "get_client_latest",
            "get_plugin_latest",
            "get_plugin_release",
            "healthz",
            "issue_job_capability",
            "issue_workspace_capability",
            "list_builds",
            "list_job_reports",
            "list_runners",
            "post_artifact_pull_observations",
            "ready",
            "renew_lease",
            "submit_build",
        ]
        .into_iter()
        .collect();
        assert_eq!(unclassified, expected, "无显式超时的方法集合发生变化");
    }

    /// 真实 manager 下载方法至少要报告"开始 + 响应体已收到"两个时点，不能在 API 适配层
    /// 把流式 helper 接上后又把回调丢掉。HTTP 层可能聚合多个响应块，所以逐块次数的强判据
    /// 由下面直接注入慢速流的测试承担。
    #[tokio::test]
    async fn release_download_wires_progress_callback_to_response_stream() {
        let body = b"three-bytes".to_vec();
        let router = Router::new().route(
            "/v1/client/releases/9.9.9/download/macos-arm64",
            get({
                let body = body.clone();
                move || {
                    let body = body.clone();
                    async move {
                        axum::http::Response::builder()
                            .header("x-forge-client-sha256", "a".repeat(64))
                            .header("x-forge-client-version", "9.9.9")
                            .body(axum::body::Body::from(body))
                            .expect("构造下载响应失败")
                    }
                }
            }),
        );
        let client = ManagerClient::new(spawn(router).await);
        let mut observed = Vec::new();
        let mut on_progress = |progress| observed.push(progress);
        let download = client
            .download_client_release_with_progress("9.9.9", "macos-arm64", &mut on_progress)
            .await
            .expect("下载请求不应失败")
            .expect("下载响应应为成功");

        assert_eq!(download.bytes, b"three-bytes");
        assert!(observed.len() >= 2, "必须至少报告开始和响应体完成: {observed:?}");
        assert_eq!(observed.first().map(|p| p.received), Some(0));
        assert_eq!(observed.last().map(|p| p.received), Some(11));
        assert!(observed.windows(2).all(|pair| pair[0].received <= pair[1].received));
    }

    /// 慢速多块响应必须逐块报告累计字节数，不能靠固定的"开始/结束"两行伪装成实时进度。
    /// 这个测试直接注入延迟流，不依赖本机 HTTP 层恰好如何聚合响应块。
    #[tokio::test]
    async fn slow_release_stream_reports_monotonic_progress_for_every_chunk() {
        let stream = futures_util::stream::unfold(0_u8, |index| async move {
            if index >= 8 {
                None
            } else {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                Some((Ok::<Vec<u8>, std::io::Error>(vec![index; 3]), index + 1))
            }
        });
        let mut observed = Vec::new();
        let mut on_progress = |progress| observed.push(progress);
        let body = collect_response_stream(
            stream,
            Some(24),
            std::time::Duration::from_millis(100),
            &mut on_progress,
        )
        .await
        .expect("慢速响应流应该完整收集");

        assert_eq!(body.len(), 24);
        assert!(observed.len() > 4, "必须逐块回调，不能只在开始/结束回调: {observed:?}");
        assert_eq!(observed.first().map(|p| p.received), Some(0));
        assert_eq!(observed.last().map(|p| p.received), Some(24));
        assert!(
            observed.windows(2).all(|pair| pair[0].received < pair[1].received),
            "累计字节数必须严格单调递增: {observed:?}"
        );
        assert!(observed.iter().all(|p| p.total == Some(24)));
    }

    #[tokio::test]
    async fn response_stream_rejects_content_length_mismatch_explicitly() {
        let stream = futures_util::stream::iter(vec![Ok::<Vec<u8>, std::io::Error>(vec![1, 2, 3])]);
        let mut on_progress = |_progress| {};
        let error = collect_response_stream(
            stream,
            Some(5),
            std::time::Duration::from_millis(100),
            &mut on_progress,
        )
        .await
        .expect_err("Content-Length 不匹配时不能把提前 EOF 当成功");
        let message = error.to_string();
        assert!(message.contains("响应体不完整"), "实际: {message}");
        assert!(message.contains("Content-Length=5") && message.contains("实际收到 3"), "实际: {message}");
    }

    #[tokio::test]
    async fn stalled_response_stream_fails_with_visible_timeout() {
        let stream = futures_util::stream::pending::<std::result::Result<Vec<u8>, std::io::Error>>();
        let mut on_progress = |_progress| {};
        let error = collect_response_stream(
            stream,
            None,
            std::time::Duration::from_millis(5),
            &mut on_progress,
        )
        .await
        .expect_err("连接保持打开但不再发送数据时必须结束，而不是无限等待");
        assert!(error.to_string().contains("下载响应体超时"), "实际: {error}");
    }

    #[tokio::test]
    async fn p1_4_submit_build_classifies_structured_503_as_rejected_and_bare_5xx_as_infra() {
        let router = Router::new().route(
            "/v1/builds",
            post(|headers: axum::http::HeaderMap| async move {
                match headers.get("authorization").and_then(|v| v.to_str().ok()) {
                    Some("Bearer no-runner") => (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(serde_json::json!({
                            "code": "NO_RUNNER",
                            "error": "当前无在线 runner"
                        })),
                    )
                        .into_response(),
                    Some("Bearer tag-unsatisfied") => (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(serde_json::json!({
                            "code": "RUNNER_TAG_UNSATISFIED",
                            "error": "没有 runner 同时满足所需 tags"
                        })),
                    )
                        .into_response(),
                    Some("Bearer bare-503") => (
                        StatusCode::SERVICE_UNAVAILABLE,
                        "<html>503 Service Unavailable</html>",
                    )
                        .into_response(),
                    _ => (StatusCode::BAD_GATEWAY, "502 Bad Gateway").into_response(),
                }
            }),
        );
        let base = spawn(router).await;
        let mgr = ManagerClient::new(base);
        let sample_req = || {
            serde_json::from_value::<CreateBuildRequest>(serde_json::json!({
                "project": "demo",
                "command": ["true"],
                "artifacts": [],
                "imageTag": null,
                "onConflict": "queue",
                "config": {
                    "image": { "source": "none" },
                    "mounts": [],
                    "sync": { "exclude": [] },
                    "env": {},
                    "dockerArgs": {}
                }
            }))
            .unwrap()
        };

        let r1 = mgr
            .submit_build("no-runner", sample_req())
            .await
            .expect("结构化 503 NO_RUNNER 必须判为 Ok(Err(Rejected)) 而非 Err(Infra)")
            .expect_err("应为 Rejected");
        assert_eq!(r1.http_status, Some(503));
        assert_eq!(r1.code.as_deref(), Some("NO_RUNNER"));
        assert_eq!(
            crate::cli::exit_codes::exit_code_for_rejected(&r1),
            crate::cli::ExitCode::NotReady
        );

        let r2 = mgr
            .submit_build("tag-unsatisfied", sample_req())
            .await
            .expect("结构化 503 RUNNER_TAG_UNSATISFIED 必须判为 Ok(Err(Rejected))")
            .expect_err("应为 Rejected");
        assert_eq!(r2.http_status, Some(503));
        assert_eq!(r2.code.as_deref(), Some("RUNNER_TAG_UNSATISFIED"));
        assert_eq!(
            crate::cli::exit_codes::exit_code_for_rejected(&r2),
            crate::cli::ExitCode::NotReady
        );

        assert!(
            mgr.submit_build("bare-503", sample_req()).await.is_err(),
            "无结构化协议码的裸 503 必须落 Err(Infra)"
        );
        assert!(
            mgr.submit_build("bare-502", sample_req()).await.is_err(),
            "裸 502 必须落 Err(Infra)"
        );
    }
}
