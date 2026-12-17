//! D 档 T19：transport 选择（13-03 §11.1）。`NetworkMode` → `SelectedTransport`：
//! - `HttpOnly` → 恒 HTTP；
//! - `IrohOnly` → Iroh（连接失败直接报错，不回退）；
//! - `PreferIroh` → 先试 Iroh，任何一步失败（capability 不可用 / connect 失败）回 HTTP。
//!
//! ⚠️ **上面三条只对 job 级 transport（`select_transport`：日志/产物，按 job id 寻址）成立。**
//! **workspace 同步（`select_workspace_transport`）的 HTTP 数据面已于 2026-09-01 废弃并禁用**
//! （方案 A，用户拍板）：`HttpOnly` 直接报错，`PreferIroh` 在 Iroh 失败时**不再回退**而是报错。
//! 原因与四条理由见 [`HttpWorkspaceSyncTestOverride`] 的文档注释和 `docs/testing/21` §九 #1 / §六 C7。
//!
//! Iroh 侧的完整编排：`device_network_parameters(project_token)` → `ClientEndpoint::bind` → `issue_job_capability`
//! → `IrohSession::connect` → `IrohRunnerTransport`。`SelectedTransport::Iroh` 同时持有
//! `ClientEndpoint`——Endpoint 必须活到 session 结束，否则 Connection 被关（§5.2 Endpoint 所有者）。

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use forge_proto::data_plane::DataOperation;
use forge_proto::generated::endpoint_descriptor::EndpointDescriptor;
use forge_proto::generated::issue_job_capability_request::IssueJobCapabilityRequest;
use forge_proto::generated::issue_job_capability_response::IssueJobCapabilityResponse;
use forge_proto::generated::issue_workspace_capability_request::IssueWorkspaceCapabilityRequest;
use forge_proto::generated::issue_workspace_capability_response::IssueWorkspaceCapabilityResponse;

use crate::api::{HttpRunnerTransport, ManagerClient};
use crate::config::NetworkMode;
use crate::network::endpoint::ClientEndpoint;
use crate::network::identity::EndpointIdentity;
use crate::network::session::{IrohSession, IssuedCapability};
use crate::network::transport::{IrohRunnerTransport, RunnerTransport, TransportKind};

const SESSION_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub enum SelectedTransport {
    Iroh {
        transport: Arc<IrohRunnerTransport>,
        /// 持有 ClientEndpoint，保证 Iroh Endpoint 活到 session 结束（§5.2）。
        #[allow(dead_code)]
        endpoint: ClientEndpoint,
    },
    Http(Arc<HttpRunnerTransport>),
}

impl SelectedTransport {
    pub fn kind(&self) -> TransportKind {
        match self {
            Self::Iroh { .. } => TransportKind::Iroh,
            Self::Http(_) => TransportKind::Http,
        }
    }

    pub fn as_transport(&self) -> &dyn RunnerTransport {
        match self {
            Self::Iroh { transport, .. } => transport.as_ref(),
            Self::Http(transport) => transport.as_ref(),
        }
    }

    /// 🔴 **生产漏传缺陷止血方案第③层第①步（2026-09-08）**：用完一个 `SelectedTransport`
    /// 之后该调用它，让 `Iroh` 变体里的 `ClientEndpoint` 走优雅关闭（`Http` 变体没有网络
    /// 资源需要关，空操作）。**这一步还没有任何生产调用点在用它**——`run.rs`/`pull.rs`/
    /// `attach.rs` 那 5 处目前仍然是"用完原地 drop"，本次改动只加入口，不碰调用点（按
    /// team-lead 拍板，"结构性收口"要放到下一步做，用一个 `with_selected_transport`/
    /// `with_capability_reopen`+`close` 参数的集中入口，让新调用点想跳过这一步都跳不过
    /// 去，而不是要求 5 个调用点各自记得手动调）。
    ///
    /// `ClientEndpoint::shutdown()` 内部失败只记 WARN、不 propagate——"关闭"是收尾动作，
    /// 不该让调用方因为清理失败而认为整个操作没做成。
    pub async fn shutdown(self) {
        #[cfg(test)]
        if let Some(delay) = crate::cli::run::lease_keepalive_test_support::transport_shutdown_delay() {
            tokio::time::sleep(delay).await;
        }
        if let Self::Iroh { endpoint, .. } = self
            && let Err(err) = endpoint.shutdown().await
        {
            tracing::warn!(error = %err, "SelectedTransport 优雅关闭失败（不阻断调用方，继续）");
        }
    }
}

/// 🔴 **生产漏传缺陷止血方案第③层第③步（2026-09-08）**：把"拿到一个已经选好的
/// `SelectedTransport`、用它做点什么、用完关闭它"这个动作焊死在一起——调用方唯一能碰到
/// `transport` 的方式是 `use_fn` 参数里那个借用，函数返回之后调用方手上不再持有它的所有权，
/// "忘记关"在结构上不成立。**故意不接管 `select_*` 那一步本身**（不像 `with_capability_reopen`
/// 那样连 `make` 都包进去）：`select_workspace_transport`/`select_transport` 失败时，4 个
/// 调用点各自要做的事完全不同（`attach.rs` 发结构化 `CAPABILITY_ISSUANCE_FAILED` 事件、
/// `pull.rs` 记 `FailureStage::TransportSetup` 并算 `transportSetupMs`、`run.rs` 两处只是
/// 简单 `?` 传播）——选择失败的处理是"各调用点自己的事"，只有"选好了之后怎么保证用完会关"
/// 才是这几处真正共同、值得收口的部分。
///
/// `use_fn` 返回 `anyhow::Result<T>`——错误就是"用 transport 这一步本身失败了"，跟上面说的
/// "选择失败"是两类不同的错误，调用方看到的 `Err` 只可能来自 `use_fn`，不会跟选择失败混淆
/// （因为 `transport` 参数已经是选好的那份，这个函数根本不知道"选择"是怎么发生的）。
pub(crate) async fn with_selected_transport<F, T>(transport: SelectedTransport, use_fn: F) -> anyhow::Result<T>
where
    F: AsyncFnOnce(&SelectedTransport) -> anyhow::Result<T>,
{
    let result = use_fn(&transport).await;
    transport.shutdown().await;
    result
}

/// 🔴 **HTTP 数据面的 workspace 同步已废弃并禁用（2026-09-01，方案 A，用户拍板）。**
///
/// 这个类型是**唯一**的绕过手段，而它的构造函数只在 `#[cfg(test)]` 下存在——生产二进制里
/// 没有任何代码路径能造出一个 `Some(HttpWorkspaceSyncTestOverride)`，所以"禁用"是**编译期**
/// 保证的，不靠谁记得别传 `true`（§㊽：把它变成会响的东西）。它存在的唯一理由是让 `cli/run.rs` /
/// `cli/attach.rs` 里那些用假 axum runner 走完整 submit→sync→reserve→ready 链路的单测继续跑：
/// 它们测的是编排，不是 transport，而 Iroh 在单测里没有对端。
///
/// **为什么禁而不是修**（`docs/testing/21` §九 #1、附录 A，2026-09-01 环回实测）：
/// runner 的 HTTP 同步端点八处 `RequestIdentity{workspace_tag: None}` ⇒ 文件被同步到
/// `ws/<pid>/<name>/<name>/src`（project 名当 shard）；而 manager 的 `JobSpec.workspace` 用
/// `wst_xxx` shard ⇒ 构建跑在**另一个目录**。纯 http-only 时构建在空目录上跑；先 Iroh 再 HTTP
/// 时构建在**上一次 Iroh 同步的陈旧内容**上跑——client 打「✓ 同步」、exit 0、manager `succeeded`。
/// 这是 `design/03` 定义的最危险失效形态（用旧代码构建出一个看起来没问题的产物）。
///
/// 四条理由（team-lead 2026-09-01 整理，用户拍板）：
/// 1. 默认早就是 `IrohOnly`（2026-08-25 改的），Iroh 连不上直接报错、不降级 ⇒ 危险路径只有
///    显式配 `http-only` / `prefer-iroh` 才踩得到；
/// 2. 生产 205 个 job 全是 iroh；三台 Mac 的配置都显式 `mode = "iroh-only"`；
/// 3. 但 `config/global.rs` 里 `PreferIroh` 曾被定位成"Iroh 出问题时一行回滚的应急逃生舱"——
///    **那恰恰是最不能出这个 bug 的时刻**：人切过去是因为已经出事了，结果它静默用旧代码构建
///    还报成功，在排查第一个问题的过程中被第二个更隐蔽的问题坑；
/// 4. ⇒ 那个逃生舱从来没有真正工作过，留着等于留一个假的安全感。
///    **「构建失败，请修 Iroh」远好过「构建成功但产物是旧的」。**
///
/// **作用域精确到 workspace 同步**：`select_transport`（job 级：日志、产物拉取，按 job id 寻址、
/// 不涉及 shard）**不受影响**，`forge pull` 在 `http-only` 下照常工作；控制面（manager）本来就
/// 一直走 HTTP。废弃的只是"往 runner workspace 写文件"这一条 HTTP 数据面。
// `pub`（不是 `pub(crate)`）只是因为 `select_workspace_transport` 是 `pub`、签名里出现的类型必须同等
// 可见（clippy `private_interfaces`）；可见性不等于可构造——字段私有 + 构造函数 `#[cfg(test)]`，
// crate 内外的生产代码都造不出实例。
#[derive(Clone, Copy, Debug)]
pub struct HttpWorkspaceSyncTestOverride {
    /// 私有字段：让本模块之外的生产代码无法用字面量构造这个类型；`#[allow(dead_code)]` 是因为
    /// 它的全部作用就是"存在且不可见"，从来不需要被读。
    #[allow(dead_code)]
    _private: (),
}

impl HttpWorkspaceSyncTestOverride {
    /// 只在测试构建里存在——生产二进制没有这个函数，也就没有任何办法拿到一个实例。
    #[cfg(test)]
    pub(crate) fn for_tests() -> Self {
        Self { _private: () }
    }
}

/// `select()` 在 HTTP 分支上的行为：job 级允许（现状不变），workspace 同步禁用（方案 A）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HttpFallbackPolicy {
    /// job 级 transport（日志/产物）：`HttpOnly` 恒 HTTP、`PreferIroh` 失败回退 HTTP。
    AllowedJobLevel,
    /// workspace 同步：`HttpOnly` 直接报错、`PreferIroh` 失败也报错（带上 Iroh 的失败原因）。
    DisabledWorkspaceSync,
}

fn mode_label(mode: &NetworkMode) -> &'static str {
    match mode {
        NetworkMode::HttpOnly => "http-only",
        NetworkMode::PreferIroh => "prefer-iroh",
        NetworkMode::IrohOnly => "iroh-only",
    }
}

/// 拒绝 HTTP workspace 同步时给用户看的错误——写给一个完全不知道这段历史的人：他看到就该知道
/// 发生了什么、为什么、下一步做什么。`iroh_failure` 是 `PreferIroh` 分支里 Iroh 的真实失败原因，
/// 用 `context` 链上去而不是丢掉——否则用户只看到"HTTP 被禁"，看不到"Iroh 到底为什么没连上"
/// （跟下面 PreferIroh 分支 2026-08 那条"降级原因不能丢"的教训是同一条）。
fn http_workspace_sync_disabled_error(mode: &NetworkMode, iroh_failure: Option<anyhow::Error>) -> anyhow::Error {
    let message = format!(
        "HTTP 数据面的 workspace 同步已废弃且被禁用（当前 [network] mode = \"{}\"{}）：\
         它会把文件同步到与构建不同的目录——runner HTTP 侧 workspace_tag 为空 ⇒ 落在 project 名 shard \
         `ws/<pid>/<name>/<name>/src`，而 job 实际跑在 `ws/<pid>/<name>/wst_…/src`——\
         后果是用旧代码构建并报告成功。请修复 Iroh 连通性，或显式使用 `[network] mode = \"iroh-only\"`（默认值）。\
         控制面（manager）与 job 级日志/产物拉取不受影响。详见 docs/testing/21 §C7。",
        mode_label(mode),
        if iroh_failure.is_some() { "，且 Iroh 连接失败、不再回退 HTTP" } else { "" },
    );
    match iroh_failure {
        Some(err) => err.context(message),
        None => anyhow::anyhow!(message),
    }
}

/// capability 的 scope（13-02 §6.4）：workspace 用于预同步只读（sync.manifest），job 用于 job 级
/// 只读/写（job.logs/artifact/proxy.tcp）。workspace 预同步的 runner 应跟 job 的 runner 一致——
/// 带 `job_id` 让 manager 用 jobs.runnerId 定位、不再自己重选（否则 WRONG_RUNNER）。
enum SessionScope {
    Workspace { project: String, job_id: String, workspace_tag: String },
    Job { job_id: String },
}

impl SessionScope {
    /// scope 的短标签，用于 fallback 结构化日志（门禁 6）——否则 `connect_iroh` 把 scope
    /// move 进去后，`select` 的 PreferIroh 降级分支就拿不到 scope 信息了。
    fn kind(&self) -> &'static str {
        match self {
            Self::Workspace { .. } => "workspace",
            Self::Job { .. } => "job",
        }
    }
}

/// 选 job 级 transport（13-03 §11.1）。`operations` 是这次 transport 要用的 operation 集合（如
/// `[job.logs]` 或 `[job.artifact]`），签进 job capability。
#[allow(clippy::too_many_arguments)]
pub async fn select_transport(
    mode: &NetworkMode,
    force_relay: bool,
    manager: &ManagerClient,
    project_token: &str,
    job_secret: Option<&str>,
    runner_http_url: &str,
    runner_id: &str,
    job_id: &str,
    operations: Vec<DataOperation>,
) -> Result<SelectedTransport> {
    select(
        mode,
        force_relay,
        manager,
        project_token,
        job_secret,
        runner_http_url,
        runner_id,
        SessionScope::Job { job_id: job_id.to_string() },
        operations,
        // job 级（日志/产物）按 job id 寻址、不涉及 shard，HTTP 照常允许——禁掉会把实时日志/产物拉取一起打死。
        HttpFallbackPolicy::AllowedJobLevel,
    )
    .await
}

/// 选 workspace 级 transport（T19 补的 manifest read：预同步只读走 workspace capability）。workspace
/// 无 job_secret（HTTP 侧 manifest 读只认 project_token），故不接 job_secret 参数。
///
/// 🔴 **HTTP 数据面在这条路径上已禁用**（见 [`HttpWorkspaceSyncTestOverride`]）：`HttpOnly` 直接
/// `Err`，`PreferIroh` 在 Iroh 失败时也 `Err`（不回退）。`http_workspace_test_override` 是唯一的例外
/// 开关，而它只能在 `#[cfg(test)]` 下被构造——生产调用方**永远**传 `None`。
#[allow(clippy::too_many_arguments)]
pub async fn select_workspace_transport(
    mode: &NetworkMode,
    force_relay: bool,
    manager: &ManagerClient,
    project_token: &str,
    runner_http_url: &str,
    runner_id: &str,
    project: &str,
    workspace_tag: &str,
    job_id: &str,
    operations: Vec<DataOperation>,
    http_workspace_test_override: Option<HttpWorkspaceSyncTestOverride>,
) -> Result<SelectedTransport> {
    let policy = match http_workspace_test_override {
        Some(_) => HttpFallbackPolicy::AllowedJobLevel,
        None => HttpFallbackPolicy::DisabledWorkspaceSync,
    };
    select(
        mode,
        force_relay,
        manager,
        project_token,
        None,
        runner_http_url,
        runner_id,
        SessionScope::Workspace {
            project: project.to_string(),
            job_id: job_id.to_string(),
            workspace_tag: workspace_tag.to_string(),
        },
        operations,
        policy,
    )
    .await
}

/// 共同的 transport 选择逻辑（job/workspace 只差 scope + job_secret + HTTP 策略）。
#[allow(clippy::too_many_arguments)]
async fn select(
    mode: &NetworkMode,
    force_relay: bool,
    manager: &ManagerClient,
    project_token: &str,
    job_secret: Option<&str>,
    runner_http_url: &str,
    runner_id: &str,
    scope: SessionScope,
    operations: Vec<DataOperation>,
    policy: HttpFallbackPolicy,
) -> Result<SelectedTransport> {
    let http = || {
        SelectedTransport::Http(Arc::new(HttpRunnerTransport::new(
            runner_http_url,
            runner_id,
            project_token,
            job_secret.map(String::from),
        )))
    };
    // 门禁 6（HTTP fallback 可观测）：在 scope/operations 被 connect_iroh move 走之前先提取
    // scope kind，供 PreferIroh 降级分支打结构化日志（每次 fallback 一条，可 grep 计数）。
    let scope_kind = scope.kind();
    match mode {
        // workspace 同步的 HTTP 数据面已禁用（方案 A）：在碰任何网络之前就拒绝，不建 job、不同步。
        NetworkMode::HttpOnly if policy == HttpFallbackPolicy::DisabledWorkspaceSync => {
            Err(http_workspace_sync_disabled_error(mode, None))
        }
        NetworkMode::HttpOnly => Ok(http()),
        NetworkMode::IrohOnly => connect_iroh(manager, project_token, scope, operations, force_relay, runner_id).await,
        NetworkMode::PreferIroh => match connect_iroh(manager, project_token, scope, operations, force_relay, runner_id).await {
            Ok(selected) => Ok(selected),
            // workspace 同步：降级本身是自动的，人不会意识到自己进了这条路——所以这里必须挡住，
            // 不能只挡显式的 HttpOnly。Iroh 的失败原因链在错误里（不丢）。
            Err(err) if policy == HttpFallbackPolicy::DisabledWorkspaceSync => {
                tracing::warn!(
                    error = %err,
                    fallback = "disabled",
                    scope = scope_kind,
                    "Iroh 连接失败，且 workspace 同步的 HTTP 回退已禁用（方案 A），报错"
                );
                Err(http_workspace_sync_disabled_error(mode, Some(err)))
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    fallback = "to-http",
                    scope = scope_kind,
                    "Iroh 连接失败，回退 HTTP transport"
                );
                // 【任务插入优先修复要求 #5，可读错误】`tracing::warn!` 默认不打印
                // （`main.rs` 用 `EnvFilter::from_default_env()`，没设 RUST_LOG 时什么都不显示），
                // 之前的行为是：Iroh 失败原因完全丢失，如果紧接着 HTTP 兜底也失败（比如 HTTP
                // 数据面鉴权本身有问题），用户只会看到 HTTP 那一层的错误（例如裸的
                // "project_token 无效"），根本看不出真正的根因是"Iroh 先失败了、这是降级
                // 之后又失败一次"——跟"CLI 打印 job 的 runner 那次"同一类误导。这里在降级
                // 发生的当下就把 Iroh 失败原因打到 stderr（不依赖 RUST_LOG），后续 HTTP 请求
                // 若也失败，用户至少能看到这两条：先是"Iroh 连接失败: <具体原因>"，再是 HTTP
                // 请求本身的错误，两条拼起来才是完整真相，不再只剩最后一层。
                eprintln!("⚠ Iroh 连接失败（{scope_kind}），回退 HTTP transport：{err:#}");
                Ok(http())
            }
        },
    }
}

/// 完整的 Iroh setup：parameters → endpoint → capability（scope 决定 workspace/job）→ session →
/// transport。
async fn connect_iroh(
    manager: &ManagerClient,
    project_token: &str,
    scope: SessionScope,
    operations: Vec<DataOperation>,
    force_relay: bool,
    expected_runner_id: &str,
) -> Result<SelectedTransport> {
    // identity 只在真正走 Iroh 时才加载（HttpOnly 不碰 ~/.forge/endpoint-secret.key）。
    let identity = EndpointIdentity::load_or_create(&crate::config::endpoint_secret_path()?)?;
    // 1. network parameters（relay URLs + capability 公钥）。
    let parameters = manager
        .device_network_parameters(project_token)
        .await
        .context("获取 network parameters 失败")?
        .map_err(|r| anyhow::anyhow!("获取 network parameters 被拒绝: {r}"))?;

    // 2. bind Endpoint。
    // 每个独立 QUIC runtime 必须使用独立身份，避免并发命令在 relay 上互抢回包。
    // 持久身份只用于机器观测，不再作为传输私钥；capability 绑定实际端点。
    let endpoint = ClientEndpoint::bind(iroh::SecretKey::generate(), &parameters, force_relay).await?;
    tracing::info!(machine_endpoint_id = %identity.endpoint_id(), transport_endpoint_id = %endpoint.id(), "Iroh 机器观测身份与传输身份");

    // 3. issue capability（operations 转成生成类型的枚举，经 JSON 往返；scope 决定 workspace/job）。
    let (capability_token, expires_at_ms, runner_id, runner_endpoint, job_id) = match &scope {
        SessionScope::Workspace { project, job_id, workspace_tag } => {
            let ops_json = serde_json::to_value(&operations).context("序列化 operations 失败")?;
            let ops: Vec<forge_proto::generated::issue_workspace_capability_request::IssueWorkspaceCapabilityRequestOperationsItem> =
                serde_json::from_value(ops_json).context("反序列化 operations 失败")?;
            let req = IssueWorkspaceCapabilityRequest {
                project: project.parse().context("project 不合法")?,
                client_endpoint_id: endpoint.id().to_string().parse().context("clientEndpointId 不合法")?,
                machine_endpoint_id: Some(identity.endpoint_id().parse().context("machineEndpointId 不合法")?),
                workspace_tag: Some(workspace_tag.parse().context("workspaceTag 不合法")?),
                // 带 jobId 让 manager 用 jobs.runnerId 定位 runner、不自己重选（否则 WRONG_RUNNER）。
                job_id: Some(job_id.parse().context("jobId 不合法")?),
                operations: ops,
                data_plane_version: 1.0,
            };
            let capability: IssueWorkspaceCapabilityResponse = manager
                .issue_workspace_capability(project_token, req)
                .await
                .context("申请 workspace capability 失败")?
                .map_err(|r| anyhow::anyhow!("申请 workspace capability 被拒绝: {r}"))?;
            // 纵深防御：带 jobId 后 manager 应签发「job 的 runner」。不等 = 两次选择分叉，
            // 当场炸出来（iroh-only 失败 / prefer 可降级 HTTP），而不是拖到 reserve 报 WRONG_RUNNER。
            if capability.runner_id.as_str() != expected_runner_id {
                anyhow::bail!(
                    "workspace capability 的 runner（{}）与 job 的 runner（{expected_runner_id}）不一致",
                    capability.runner_id.as_str()
                );
            }
            let runner_endpoint = endpoint_to_descriptor(&capability.runner_endpoint)?;
            (
                capability.capability.to_string(),
                capability.expires_at,
                capability.runner_id.to_string(),
                runner_endpoint,
                None,
            )
        }
        SessionScope::Job { job_id } => {
            let ops_json = serde_json::to_value(&operations).context("序列化 operations 失败")?;
            let ops: Vec<forge_proto::generated::issue_job_capability_request::IssueJobCapabilityRequestOperationsItem> =
                serde_json::from_value(ops_json).context("反序列化 operations 失败")?;
            let req = IssueJobCapabilityRequest {
                client_endpoint_id: endpoint.id().to_string().parse().context("clientEndpointId 不合法")?,
                machine_endpoint_id: Some(identity.endpoint_id().parse().context("machineEndpointId 不合法")?),
                operations: ops,
                data_plane_version: 1.0,
            };
            let capability: IssueJobCapabilityResponse = manager
                .issue_job_capability(project_token, job_id, req)
                .await
                .context("申请 job capability 失败")?
                .map_err(|r| anyhow::anyhow!("申请 job capability 被拒绝: {r}"))?;
            let runner_endpoint = endpoint_to_descriptor(&capability.runner_endpoint)?;
            (
                capability.capability.to_string(),
                capability.expires_at,
                capability.runner_id.to_string(),
                runner_endpoint,
                Some(job_id.clone()),
            )
        }
    };

    // 4. connect session。
    let session = match IrohSession::connect(
        endpoint.endpoint(),
        &runner_endpoint,
        IssuedCapability { token: capability_token, expires_at_ms, job_id },
        SESSION_CONNECT_TIMEOUT,
    )
    .await
    {
        Ok(session) => session,
        Err(err) => {
            // 🔴 **Iroh 连接失败后做一次连通性自诊断（macOS 本地网络隐私策略 LNP）**，理由跟
            // 上面 PreferIroh 降级分支那段一模一样，**照抄那个风格**：`tracing::warn!` 默认
            // 不打印（`main.rs` 用 `EnvFilter::from_default_env()`，没设 RUST_LOG 时什么都不
            // 显示），而 LNP 的失败形态恰好是"所有表面指标正常"——用户只会看到最后一层的
            // "连接 runner 超时"，看不出这台机器根本没被允许访问本地网络。所以：
            //
            // - 结论确实是 `SuspectedLnp` 时，**直接 `eprintln!` 到 stderr**（不依赖 RUST_LOG），
            //   把"疑似本地网络权限未授权 + 下一步怎么授权"这句话当场交出去；
            // - 其余三种结论（含"全部可达"/"本平台不支持"）不额外刷屏，只作为 `context` 挂进
            //   下面返回的错误链里——它们同样是排查者需要的对照信息（"relay 在 TCP 层是通的，
            //   问题不在这一层"），但不足以值得每次都惊动用户。
            //
            // ⚠️ **只在 Err 这条路上跑**：探测本身要发若干个 TCP connect（每个 3 秒超时），
            // 放在成功路径上等于给每一次正常构建平白加几秒。
            let diagnosis = crate::network::diagnostics::diagnose_current_project(manager, project_token).await;
            let report = crate::network::diagnostics::render_diagnosis(&diagnosis);
            if report.is_suspected_lnp() {
                eprintln!("⚠ {}", report.message);
            }
            return Err(err.context(report.message));
        }
    };

    let transport = Arc::new(IrohRunnerTransport::new(runner_id, session));
    Ok(SelectedTransport::Iroh { transport, endpoint })
}

/// 生成类型的 runnerEndpoint（workspace/job 两套类型，字段等价、类型不同）→ `EndpointDescriptor`，
/// 经 JSON 往返转换（wire 格式一致、同一真相源）。
fn endpoint_to_descriptor<T: serde::Serialize>(endpoint: &T) -> Result<EndpointDescriptor> {
    serde_json::from_value(
        serde_json::to_value(endpoint).context("序列化 runnerEndpoint 失败")?,
    )
    .context("转换 runnerEndpoint 失败")
}

#[cfg(test)]
#[path = "select_concurrency_tests.rs"]
mod concurrency_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::test_support::spawn;
    use crate::config::NetworkMode;

    /// 反证：HttpOnly 恒 Http（不碰 Iroh）；PreferIroh 在 Iroh setup 失败时安全回退 Http；
    /// IrohOnly 失败直接报错。撤销 fallback 逻辑 → PreferIroh 会错误地报错而不是回退。
    #[tokio::test]
    async fn select_transport_prefer_falls_back_and_iroh_only_errors() {
        // mock manager 只挂了 healthz，network-parameters 天然 404 → Iroh setup 第一步就失败。
        let router = axum::Router::new().route("/healthz", axum::routing::get(|| async { "ok" }));
        let base = spawn(router).await;
        let manager = ManagerClient::new(base);

        // HttpOnly：恒 Http，不碰 Iroh。
        let selected = select_transport(
            &NetworkMode::HttpOnly, false, &manager, "proj-token", None, "http://r", "run_1", "job_1", vec![DataOperation::JobLogs],
        ).await.unwrap();
        assert_eq!(selected.kind(), TransportKind::Http);

        // PreferIroh：Iroh setup 失败（network-parameters 404）→ 安全回退 Http。
        let selected = select_transport(
            &NetworkMode::PreferIroh, false, &manager, "proj-token", None, "http://r", "run_1", "job_1", vec![DataOperation::JobLogs],
        ).await.unwrap();
        assert_eq!(selected.kind(), TransportKind::Http, "PreferIroh 失败应回退 Http，不是报错");

        // IrohOnly：Iroh setup 失败 → 直接报错（不回退）。
        let result = select_transport(
            &NetworkMode::IrohOnly, false, &manager, "proj-token", None, "http://r", "run_1", "job_1", vec![DataOperation::JobLogs],
        ).await;
        assert!(result.is_err(), "IrohOnly 失败应报错，不是静默回退");
    }

    /// 🔴 方案 A（2026-09-01）：workspace 级 transport 的 HTTP 数据面已禁用。mock manager 只挂
    /// healthz（network-parameters 404）→ Iroh setup 第一步必失败，于是：
    /// - `HttpOnly` → **Err**（不碰网络就拒绝），错误文案能自解释（关键词钉死，C7 环回场景也 grep 它们）；
    /// - `PreferIroh` → **Err**（不回退），且错误链里要带 Iroh 的真实失败原因——不能只剩"HTTP 被禁"；
    /// - `IrohOnly` → Err（原样）。
    ///
    /// ⚠️ 变异验证：把 `select()` 里 `HttpOnly if policy == DisabledWorkspaceSync` 那条臂删掉 ⇒ 第一段红；
    /// 把 `PreferIroh` 的 `Err(err) if policy == DisabledWorkspaceSync` 臂删掉 ⇒ 第二段红（回退成 Http）。
    #[tokio::test]
    async fn select_workspace_transport_rejects_http_and_does_not_fall_back() {
        let router = axum::Router::new().route("/healthz", axum::routing::get(|| async { "ok" }));
        let base = spawn(router).await;
        let manager = ManagerClient::new(base);

        // HttpOnly：直接拒绝，错误文案自解释。
        let err = select_workspace_transport(
            &NetworkMode::HttpOnly, false, &manager, "proj-token", "http://r", "run_1", "proj", "wst_test", "job_1", vec![DataOperation::SyncManifest], None,
        ).await.err().expect("HttpOnly 的 workspace 同步必须被拒绝——它会把文件同步到与构建不同的 shard");
        let text = format!("{err:#}");
        for keyword in ["已废弃", "禁用", "http-only", "iroh-only", "docs/testing/21"] {
            assert!(text.contains(keyword), "错误文案缺少关键词 {keyword:?}，一个不知道这段历史的人看不懂该干什么；实际: {text}");
        }

        // PreferIroh：Iroh 失败后**不回退**，报错且带上 Iroh 的失败原因。
        let err = select_workspace_transport(
            &NetworkMode::PreferIroh, false, &manager, "proj-token", "http://r", "run_1", "proj", "wst_test", "job_1", vec![DataOperation::SyncManifest], None,
        ).await.err().expect("PreferIroh 在 Iroh 失败时不得回退 HTTP——降级是自动的，人不会意识到自己进了这条路");
        let text = format!("{err:#}");
        assert!(text.contains("已废弃") && text.contains("prefer-iroh"), "应说明是 prefer-iroh 的回退被禁: {text}");
        assert!(text.contains("network parameters"), "Iroh 的真实失败原因（获取 network parameters 失败）必须留在错误链里，不能只剩'HTTP 被禁': {text}");

        // IrohOnly：行为不变，Iroh 失败直接报错。
        let result = select_workspace_transport(
            &NetworkMode::IrohOnly, false, &manager, "proj-token", "http://r", "run_1", "proj", "wst_test", "job_1", vec![DataOperation::SyncManifest], None,
        ).await;
        assert!(result.is_err(), "IrohOnly 失败应报错，不是静默回退");
    }

    /// 对照组（§㊸：没有它，"workspace 同步一律报错"这个最笨的实现也能通过上面那条）：
    /// 带 `HttpWorkspaceSyncTestOverride` 时恢复旧行为——HttpOnly 给 Http、PreferIroh 失败回退 Http。
    /// 这条同时锚定"绕过只对测试可用"的形态：`for_tests()` 只在 `#[cfg(test)]` 下存在，
    /// 生产代码想传 `Some(...)` 连编译都过不了。
    #[tokio::test]
    async fn select_workspace_transport_honours_the_test_only_override() {
        let router = axum::Router::new().route("/healthz", axum::routing::get(|| async { "ok" }));
        let base = spawn(router).await;
        let manager = ManagerClient::new(base);
        let override_ = Some(HttpWorkspaceSyncTestOverride::for_tests());

        let selected = select_workspace_transport(
            &NetworkMode::HttpOnly, false, &manager, "proj-token", "http://r", "run_1", "proj", "wst_test", "job_1", vec![DataOperation::SyncManifest], override_,
        ).await.unwrap();
        assert_eq!(selected.kind(), TransportKind::Http);

        let selected = select_workspace_transport(
            &NetworkMode::PreferIroh, false, &manager, "proj-token", "http://r", "run_1", "proj", "wst_test", "job_1", vec![DataOperation::SyncManifest], override_,
        ).await.unwrap();
        assert_eq!(selected.kind(), TransportKind::Http, "带测试覆盖时 PreferIroh 失败应回退 Http（旧行为）");
    }

    /// 作用域对照：job 级 `select_transport`（日志/产物）**不受**方案 A 影响——它按 job id 寻址、
    /// 不涉及 shard；禁了会把 `forge pull` / 实时日志在 http-only 下一起打死。上面
    /// `select_transport_prefer_falls_back_and_iroh_only_errors` 已经覆盖 HttpOnly/PreferIroh 走 Http，
    /// 这里只把"两条入口策略不同"这件事单独钉一句，防止将来有人把 policy 统一成 Disabled。
    #[tokio::test]
    async fn job_level_select_transport_still_allows_http() {
        let router = axum::Router::new().route("/healthz", axum::routing::get(|| async { "ok" }));
        let base = spawn(router).await;
        let manager = ManagerClient::new(base);
        let selected = select_transport(
            &NetworkMode::HttpOnly, false, &manager, "proj-token", None, "http://r", "run_1", "job_1", vec![DataOperation::JobArtifact],
        ).await.expect("job 级 HTTP 不在方案 A 的禁用范围内");
        assert_eq!(selected.kind(), TransportKind::Http);
    }

    // ── 生产漏传缺陷止血方案第③层第③步：`with_selected_transport` 本身的测试 ──────────

    /// `with_selected_transport` 用完 `Http` 变体（本身没有网络资源要关，`shutdown()` 是
    /// 空操作）之后，`use_fn` 的返回值必须原样传出——这条钉住"正常路径不会被这层包装
    /// 吞掉或改写"。
    #[tokio::test]
    async fn with_selected_transport_returns_use_fns_ok_value() {
        let transport = SelectedTransport::Http(Arc::new(HttpRunnerTransport::new("http://r", "run_1", "proj-token", None)));
        let result = with_selected_transport(transport, async |_t| Ok(42)).await;
        assert_eq!(result.unwrap(), 42);
    }

    /// 反证：`use_fn` 失败时，错误必须原样传出（不能因为"要保证关闭"这一层包装，
    /// 把 `use_fn` 自己的失败吞掉或换成别的错误）。
    #[tokio::test]
    async fn with_selected_transport_propagates_use_fns_error() {
        let transport = SelectedTransport::Http(Arc::new(HttpRunnerTransport::new("http://r", "run_1", "proj-token", None)));
        let result: anyhow::Result<()> = with_selected_transport(transport, async |_t| Err(anyhow::anyhow!("用坏了"))).await;
        assert_eq!(result.unwrap_err().to_string(), "用坏了");
    }

    /// 【生产漏传缺陷止血方案第③层核心判据】`Iroh` 变体用完之后，`with_selected_transport`
    /// 必须真的调用 `ClientEndpoint::shutdown()`——不靠推断"这个函数应该会做"，直接读
    /// `ClientEndpoint::shutdown_flag_for_test()`（跟 `network::endpoint::tests` 那两条
    /// 哨兵测试同一个判据、同一个不抓 tracing 日志文本的理由）。
    ///
    /// `ClientEndpoint` 是刻意跟 `client_conn`/`runner_conn` 这对真实连接**分开**构造的
    /// （`bind()` 只开本地 socket，不需要真的连上谁）——这条测试要验的是"用完之后调不调
    /// `shutdown()`"这一件事，不需要这个 `ClientEndpoint` 恰好是当初建立这条连接的那个
    /// endpoint（那是 `SelectedTransport::Iroh` 字段文档里"Endpoint 必须活到 session 结束"
    /// 那条不变量，是另一件事，这条测试不重复验它）。
    #[tokio::test(flavor = "multi_thread")]
    async fn with_selected_transport_shuts_down_the_iroh_client_endpoint_after_use() {
        use crate::network::session::IrohSession;
        use crate::network::session::tests::connect_pair;
        use crate::network::transport::IrohRunnerTransport;
        use std::collections::HashSet;

        let (client_conn, _runner_conn, _ep1, _ep2) = connect_pair().await;
        let session = IrohSession::new_for_test(client_conn, HashSet::new());
        let iroh_transport = Arc::new(IrohRunnerTransport::new("run_test", session));

        let parameters: forge_proto::generated::network_parameters_response::NetworkParametersResponse = serde_json::from_value(serde_json::json!({
            "dataPlaneWireVersion": 1,
            "alpn": "forge/data/1",
            "relayUrls": ["https://relay-a.example.com"],
            "relayAuthToken": null,
            "capabilityKeys": [{
                "kid": "cap-key-0000000000000001",
                "publicKey": "a".repeat(64),
                "notBefore": 0,
                "notAfter": null,
            }],
            "endpointAddressTtlSeconds": 120,
        }))
        .expect("构造 NetworkParametersResponse");
        let endpoint = ClientEndpoint::bind(iroh::SecretKey::generate(), &parameters, false)
            .await
            .expect("bind 不应该失败——只是开本地 socket");
        let flag = endpoint.shutdown_flag_for_test();

        let selected = SelectedTransport::Iroh { transport: iroh_transport, endpoint };
        assert!(!flag.load(std::sync::atomic::Ordering::SeqCst), "用之前不应该已经关闭");

        let result = with_selected_transport(selected, async |_t| Ok(())).await;

        assert!(result.is_ok());
        assert!(
            flag.load(std::sync::atomic::Ordering::SeqCst),
            "with_selected_transport 用完 Iroh 变体之后必须调用 ClientEndpoint::shutdown()，标志位应该被置位"
        );
    }
}
