//! 可插拔执行器的公共边界。
//!
//! Docker v1 与后续 native v2 使用不同 wire DTO，不能为了复用 trait 把 native 字段塞进
//! `JobSpec`。因此这里的 `ExecutionRequest` 是 runner 进程内的适配层：DockerExecutor 与
//! HostExecutor 都只接受既有 v1 JobSpec（同一份协议，宿主机执行只是换了个本地执行策略），
//! MacOSNativeExecutor 只接受由 v2 adapter 构造的受控 argv 请求。错误的组合必须拒绝。
//!
//! 🔴 **2026-09-06 更正（docs/design/26 阶段 1，用户拍板）**：这段原来写着"绝不把 v1 的自由
//! Docker 命令误当作宿主机命令执行"——**那条限制已被推翻**。准则 1 明确说"构建机就是用来
//! 跑构建命令的"，`exec/host.rs` 做的正是把 v1 JobSpec 的 `command` 直接在宿主机上 exec。
//! 这不是安全倒退：v1 command 本来就是调用方自己写的任意 argv（不过 shell，无注入面），
//! 唯一变化的是"在哪执行"（容器 vs 宿主机），不是"谁能决定执行什么"——后者从第一天起
//! 就是调用方的权限，跟这次改动无关。旧注释的判断出自"native v2 受控 target 才能在宿主机
//! 上跑东西"这个已被 docs/design/26 §四整体推翻的假设（系统不该知道、也不该管能构建什么）。

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use async_trait::async_trait;
use forge_proto::generated::job_spec::JobSpec;
use serde::Deserialize;
use forge_proto::generated::post_job_result_request::PostJobResultRequestErrorCode;
use tokio::sync::Mutex;

use super::container::SlotFacts;
use super::logs::JobLog;
use super::timeout::{ExecutionTimeouts, TerminationLatch};

/// runner.toml 中执行器种类的稳定配置值。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ExecutorKind {
    #[default]
    Docker,
    #[serde(rename = "macos-native")]
    MacOSNative,
    /// docs/design/26 阶段 1：v1 JobSpec 在宿主机上直接执行，不经过容器——`exec/host.rs`。
    /// 跟 `MacOSNative`（v2 native、受控 target 白名单）是完全不同的两回事，不要混淆：
    /// 这个变体走的是跟 `Docker` 完全一样的 v1 协议，manager 侧甚至看不出两者的区别
    /// （runner 侧执行器实现是配机器的人的选择，不是协议概念——准则 3）。
    Host,
}

impl ExecutorKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Docker => "docker",
            Self::MacOSNative => "macos-native",
            Self::Host => "host",
        }
    }
}

/// 正在运行的执行实体。取消请求只按这个已建立的控制句柄操作，不能根据 jobId 猜测 PID。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutionControl {
    /// payload 尚未建立；cancel flag 已置位，执行器必须在真正 spawn 前再次检查。
    Pending,
    DockerContainer { name: String },
    /// `pid` 是 start-gated supervisor，`pgid` 是其在 spawn 时建立的独立进程组。
    /// 当前阶段尚未接 broker/build UID 域；生产 native v2 接入前还必须补专用 build UID 的
    /// 全域清理与 durable execution ledger，不能把 pgid 当成完整隔离边界。
    ProcessGroup { pid: u32, pgid: i32 },
}

/// 执行实体控制句柄状态：封装受互斥保护的 [`ExecutionControl`] 与广播取消通知。
///
/// 保持 `ExecutionControlRef = Arc<ExecutionControlState>` 与 `.lock().await` 调用形态不变，
/// 同时让取消方（`Executor::cancel` / 心跳取消 / `slot_loop` 异常收尾）在置位 `cancel: AtomicBool`
/// 后立即通过 `notify_cancel()` 唤醒正在 `tokio::select!` 中等待的执行器循环。
#[derive(Debug)]
pub struct ExecutionControlState {
    control: Mutex<ExecutionControl>,
    cancel_notify: tokio::sync::Notify,
}

impl ExecutionControlState {
    pub fn new() -> Self {
        Self {
            control: Mutex::new(ExecutionControl::Pending),
            cancel_notify: tokio::sync::Notify::new(),
        }
    }

    pub async fn lock(&self) -> tokio::sync::MutexGuard<'_, ExecutionControl> {
        self.control.lock().await
    }

    /// 广播取消通知；调用前必须先将对应的 `cancel: AtomicBool` 设为 `true`（`Ordering::SeqCst`）。
    pub fn notify_cancel(&self) {
        self.cancel_notify.notify_waiters();
    }

    /// 返回可 `pin!` 的取消通知 Future；配合 `.enable()` 后复查 `cancel.load(Ordering::SeqCst)` 消除丢唤醒竞态。
    pub fn cancel_notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.cancel_notify.notified()
    }
}

impl Default for ExecutionControlState {
    fn default() -> Self {
        Self::new()
    }
}

pub type ExecutionControlRef = Arc<ExecutionControlState>;

pub fn new_execution_control() -> ExecutionControlRef {
    Arc::new(ExecutionControlState::new())
}

/// 当前 Docker v1 适配器传入的执行参数。
pub struct DockerExecutionRequest<'a> {
    pub job_id: &'a str,
    /// 本 runner 的身份——只用于给构建容器打 `forge.runner` 标签（32 号 §五 的恢复路径靠它
    /// 枚举"本 runner 名下的容器"）。执行器不用它做任何调度判断。
    pub runner_id: &'a str,
    pub workspace_root: &'a Path,
    pub spec: &'a JobSpec,
    /// 由本次任务的 prepare 返回；准备前和宿主机执行时为空。
    pub resolved_image: Option<String>,
    pub facts: &'a SlotFacts,
    pub relay_port: Option<u16>,
    pub proxy_advertise_addr: &'a str,
    pub timeouts: ExecutionTimeouts,
    pub termination: Arc<TerminationLatch>,
}

/// native v2 adapter 将已授权的具名 target 展开成此受控请求。
///
/// `argv` 的首项就是程序路径，所有参数逐项通过 exec 传递；禁止在任何实现里拼接 `sh -c`。
/// 目前 v2 尚未落地，所以 v1 的 `JobSpec` 不会构造这一变体。
pub struct NativeExecutionRequest<'a> {
    pub argv: &'a [String],
    pub cwd: &'a Path,
    pub env: &'a HashMap<String, String>,
}

pub enum ExecutionRequest<'a> {
    DockerV1(DockerExecutionRequest<'a>),
    // v2 adapter 由协议小队后续接入；在此之前必须保持存在而不可从 v1 构造。
    #[allow(dead_code)]
    NativeV2(NativeExecutionRequest<'a>),
}

#[derive(Debug)]
pub struct ExecutionError {
    pub message: String,
    pub error_code: Option<PostJobResultRequestErrorCode>,
}

impl ExecutionError {
    pub fn new(message: impl Into<String>) -> Self {
        Self { message: message.into(), error_code: None }
    }

    pub fn with_error_code(message: impl Into<String>, error_code: PostJobResultRequestErrorCode) -> Self {
        Self { message: message.into(), error_code: Some(error_code) }
    }
}

impl std::fmt::Display for ExecutionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ExecutionError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    Success,
    Failed(String),
    Canceled,
}

/// 统一执行器边界。
///
/// preflight 在注册/心跳前完成，避免不可执行 runner 进入 manager 的调度池；`run` 只接收该
/// executor 对应的版本化请求，`cancel` 使用运行时建立的控制句柄而不是裸 PID 或 shell 命令。
#[async_trait]
pub trait Executor: Send + Sync {
    fn kind(&self) -> ExecutorKind;

    /// Docker daemon 短暂未就绪可以重试；native host/配置不匹配是结构性失败，应直接退出。
    fn retry_preflight_failure(&self) -> bool {
        false
    }

    async fn preflight(&self) -> anyhow::Result<()>;

    /// 某次 job 的执行前检查（如 Docker 镜像是否存在）。它晚于通用 workspace 准备，早于
    /// `running` 状态；native v2 adapter 接入后会在这里校验其受控 target 执行快照。
    async fn prepare(&self, _request: &ExecutionRequest<'_>) -> Result<Option<String>, ExecutionError> {
        Ok(None)
    }

    async fn run(
        &self,
        request: ExecutionRequest<'_>,
        log: &mut JobLog<'_>,
        cancel: Arc<AtomicBool>,
        control: ExecutionControlRef,
    ) -> Result<RunOutcome, ExecutionError>;

    /// 取消路径必须先设置 cancel flag；实际杀什么由已建立的控制句柄决定。
    async fn cancel(&self, cancel: &Arc<AtomicBool>, control: &ExecutionControlRef);
}
