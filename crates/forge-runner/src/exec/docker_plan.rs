//! 多步 task 的计划执行：**一个 job 一个常驻容器，步骤用 `docker exec` 逐个执行**
//! （`docs/design/32` §二 方案 A / §四 执行流程）。
//!
//! # 与旧单发路径（`container.rs::run_container`）的关系
//!
//! **两条路径并存，互不影响**：不带 `executionPlan` 的 JobSpec 继续走 `docker run --rm` 单发
//! （32 号 §二 第 10 条：不能顺手统一两条路径再称"行为不变"）。本模块只负责有计划的那条。
//!
//! # 引擎刻意不依赖 JobLog
//!
//! 本模块只通过 [`PlanLog`] 这个最小 trait 写日志。理由不是"解耦好看"，是**可验证性**：
//! 引擎的全部语义（步骤顺序、退出码归属、失败即停、背景进程跨步）都必须能用活体测试对着
//! 真 daemon 跑出来，而 `JobLog` 要真实文件、密钥、广播通道才能构造——把引擎绑死在它上面，
//! 就等于把"这张验收表能不能自动跑"绑死在"测试环境能不能凑出一个完整 JobLog"上。
//!
//! # 三条来自实测的硬约束（`docs/design/32` §4.3.1）
//!
//! 1. **不用附着流 EOF 判定步骤结束**——它与 `ExitCode` 可用是同一个事件（实测差 0ms）。
//!    流只用来取日志，结束判定一律走 `DockerApi::wait_exec`。
//! 2. 判定式是 **`ExitCode != null`**，不是 `Running == false`（后者在"尚未 start"时同样成立）。
//! 3. 步骤里留下的后台进程会把**这一步的结束判定往后拖**（它持着 stdout，本机最多拖 ~2s）。
//!    这是预期行为，不是故障——不要为它加自己的一层超时（那会把正常的长构建也杀掉）。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;

use super::container::ContainerRunSpec;
use super::docker_api::{
    CreateContainerRequest, DockerApi, ExecCreateRequest, HostConfig, StreamChunk,
};
use super::pause_program::PauseProgram;
use super::timeout::{ExecutionTimeouts, TerminationLatch, TerminationReason, format_timeout_reason};

/// 引擎写日志的唯一出口。真实路径由 `JobLog` 实现，测试用一个收进 `Vec` 的实现。
#[async_trait]
pub trait PlanLog: Send {
    async fn append(&mut self, line: &str);
}

#[async_trait]
impl PlanLog for crate::exec::logs::JobLog<'_> {
    async fn append(&mut self, line: &str) {
        crate::exec::logs::JobLog::append(self, line).await
    }
}

/// 一个步骤来自 before 还是 script —— 失败时要报给用户的是这个区分，不是数组下标。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepKind {
    Before,
    Script,
}

impl StepKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Before => "before",
            Self::Script => "script",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanStep {
    pub kind: StepKind,
    /// 在该 kind 内的下标（失败归属用它，见 32 号 §六）。
    pub index: usize,
    /// argv 逐项，**不过 shell**（32 号 §二 第 6 条：需要 shell 的使用者自己写 `bash -c`）。
    pub argv: Vec<String>,
}

/// 容器的全部创建参数。刻意是"已经把值算好"的形态：env 已是 `K=V`、挂载已是 `源:目标`，
/// 这样计划容器与 exec 用的是**同一份**环境，不会出现"容器里有的变量 exec 里没有"。
///
/// 🔴 `host_config` 是**整份** `HostConfig`，不是只留一个 `binds`（2026-09-12 修）：
/// 见 [`container_from_run_spec`] 的文档——早先这里只有一个 `binds` 字段，把
/// network / cpus / memory / cpuset / extra_hosts 在映射时静默丢掉了。
#[derive(Debug, Clone)]
pub struct PlanContainer {
    pub image: String,
    pub entrypoint: Vec<String>,
    pub env: Vec<String>,
    pub working_dir: String,
    pub user: Option<String>,
    pub labels: Vec<(String, String)>,
    /// 容器的资源与网络参数（含 binds）。由 [`container_from_run_spec`] 从
    /// `ContainerRunSpec` 换算而来。
    pub host_config: HostConfig,
    /// `docker stop` 的宽限秒数。与 pause 自带的宽限配合：pause 的宽限应当 **小于** 它，
    /// 这样"宽限内退干净"（Exited 0）与"被强杀"（Exited 137）在退出码上就分得开。
    pub stop_grace_secs: u32,
}

/// 一个步骤跑完之后引擎知道的事实。**成功与失败都带上它**——失败时要报的不只是"失败了"，
/// 还有"之前哪些步成功过"（32 号 §六：`lastObservedStep` 与 `failedStep` 分开）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepResult {
    pub kind: StepKind,
    pub index: usize,
    pub exit_code: i64,
}

/// 整次计划执行的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanOutcome {
    /// 全部步骤退出码为 0，且容器已确认停止。
    Success { steps: Vec<StepResult> },
    /// 某个步骤自己非零退出 ⇒ 立即停止后续步骤，带上实际退出码。
    StepFailed {
        steps: Vec<StepResult>,
        failed: StepResult,
    },
    /// 执行被中断（容器没了、daemon 报错）。**这不是"某一步失败"**——32 号 §六要求两者分开。
    Interrupted {
        steps: Vec<StepResult>,
        detail: String,
    },
    /// 取消标志已置位。
    Canceled { steps: Vec<StepResult> },
    /// 因总运行时长或无输出空闲超时被强制终止。
    TimedOut {
        steps: Vec<StepResult>,
        reason: TerminationReason,
    },
}

impl PlanOutcome {
    pub fn completed_steps(&self) -> &[StepResult] {
        match self {
            Self::Success { steps }
            | Self::StepFailed { steps, .. }
            | Self::Interrupted { steps, .. }
            | Self::Canceled { steps }
            | Self::TimedOut { steps, .. } => steps,
        }
    }
}

/// 把字节流按行切开。**必须缓冲**：一个 `Stdout` 分片不保证落在行边界上，直接按分片
/// `append` 会把一行拆成两条日志（或者更糟，把一个 UTF-8 字符劈开）。
#[derive(Default)]
struct LineBuffer {
    pending: Vec<u8>,
}

impl LineBuffer {
    fn push(&mut self, bytes: &[u8], out: &mut Vec<String>) {
        self.pending.extend_from_slice(bytes);
        while let Some(pos) = self.pending.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=pos).collect();
            out.push(
                String::from_utf8_lossy(&line[..line.len().saturating_sub(1)])
                    .trim_end_matches('\r')
                    .to_string(),
            );
        }
    }

    /// 收尾：把最后一段没有换行结尾的内容也吐出来。
    fn flush(&mut self, out: &mut Vec<String>) {
        if !self.pending.is_empty() {
            out.push(String::from_utf8_lossy(&self.pending).to_string());
            self.pending.clear();
        }
    }
}

/// 跑完一次计划。
///
/// 流程（32 号 §四）：建容器 → 确认 running → 逐步 exec → 收尾 stop + rm。
/// `cancel` 是 sticky 的：一旦置位就不再启动后续步骤（32 §4.3 第 1 条）。
#[allow(clippy::too_many_arguments)]
pub async fn run_plan(
    api: &DockerApi,
    name: &str,
    container: &PlanContainer,
    steps: &[PlanStep],
    log: &mut dyn PlanLog,
    cancel: Arc<AtomicBool>,
    timeouts: ExecutionTimeouts,
    termination: Arc<TerminationLatch>,
) -> PlanOutcome {
    let mut done: Vec<StepResult> = Vec::new();
    let max_deadline = tokio::time::Instant::now() + timeouts.max_run;
    let mut idle_deadline = tokio::time::Instant::now() + timeouts.idle;
    let inner = run_plan_inner(
        api,
        name,
        container,
        steps,
        log,
        cancel,
        max_deadline,
        &mut idle_deadline,
        timeouts,
        &termination,
        &mut done,
    )
    .await;
    if inner.is_ok() {
        log.append("[forge] 全部步骤完成").await;
    }

    // 🔴 **收尾对每一种结局都要做，包括成功。** 第一版只在 `Err` 分支里调 cleanup，
    // 于是每个**成功**的计划都在机器上留下一个一直跑着的容器——本机实测攒了 16 个。
    // 它不会报错、不会让任何一步失败，只是容器和它占的资源一直留着；等哪天发现"机器上
    // 一堆 forge-build-* 在跑"，根因在一个看起来最顺的路径上（成功分支从不清理）。
    // 32 §4.4 把收尾写成"全部步骤成功 ⇒ stop → 收集产物 → rm"，**是成功的收尾**，
    // 不是失败的补偿。
    cleanup(api, name, container.stop_grace_secs, log).await;

    let latched = termination.get();
    if latched.is_timeout() {
        return PlanOutcome::TimedOut {
            steps: done,
            reason: latched,
        };
    }

    match inner {
        Ok(()) => PlanOutcome::Success { steps: done },
        Err(PlanError::StepFailed(failed)) => PlanOutcome::StepFailed {
            steps: done,
            failed,
        },
        Err(PlanError::Interrupted(detail)) => PlanOutcome::Interrupted {
            steps: done,
            detail,
        },
        Err(PlanError::Canceled) => PlanOutcome::Canceled { steps: done },
        Err(PlanError::TimedOut(reason)) => PlanOutcome::TimedOut {
            steps: done,
            reason,
        },
    }
}

enum PlanError {
    StepFailed(StepResult),
    Interrupted(String),
    Canceled,
    TimedOut(TerminationReason),
}

enum StreamEvent {
    Output(String),
    Notice(String),
}

async fn trigger_plan_timeout(
    reason: TerminationReason,
    timeouts: ExecutionTimeouts,
    termination: &TerminationLatch,
    log: &mut dyn PlanLog,
) -> TerminationReason {
    if termination.try_set(reason) {
        let msg = format_timeout_reason(reason, timeouts);
        tracing::warn!(%msg, "计划容器执行超时终止");
        log.append(&format!("[forge] ✕ {msg}")).await;
    }
    termination.get()
}

fn timeout_or_cancel_err(winner: TerminationReason) -> PlanError {
    if winner.is_timeout() {
        PlanError::TimedOut(winner)
    } else {
        PlanError::Canceled
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_plan_inner(
    api: &DockerApi,
    name: &str,
    container: &PlanContainer,
    steps: &[PlanStep],
    log: &mut dyn PlanLog,
    cancel: Arc<AtomicBool>,
    max_deadline: tokio::time::Instant,
    idle_deadline: &mut tokio::time::Instant,
    timeouts: ExecutionTimeouts,
    termination: &TerminationLatch,
    done: &mut Vec<StepResult>,
) -> Result<(), PlanError> {
    let req = create_request(container);
    if let Err(err) = api.create_container(name, &req).await {
        // 名字冲突不是"运气不好"，是本 runner 名下有残留容器没清干净（见 32 号 §五 崩溃恢复）。
        // 把这句话写进日志，否则现象只是"容器建不出来"，看不出该去清理。
        let hint = if super::docker_api::is_name_conflict(&err) {
            "（同名容器已存在：上一次执行未清理干净？见 32 号 §五 崩溃恢复）"
        } else {
            ""
        };
        return Err(PlanError::Interrupted(format!(
            "创建计划容器失败{hint}: {err}"
        )));
    }
    if let Err(err) = api.start_container(name).await {
        return Err(PlanError::Interrupted(format!("启动计划容器失败: {err}")));
    }
    // 确认它真的在跑：`start` 返回 200 之后容器仍可能已经退出（pause 秒退、entrypoint 写错）。
    // 不问这一句的话，后面每一步都会以"容器 not running"失败，而根因在第一步就已经发生了。
    match api.inspect_container(name).await {
        Ok(inspect) => match super::docker_api::container_is_running(&inspect) {
            Ok(true) => {}
            Ok(false) => {
                return Err(PlanError::Interrupted(
                    "容器启动后立刻退出了；检查 entrypoint（计划路径应当是只读挂进来的 forge-pause）是否可执行".to_string(),
                ));
            }
            Err(err) => return Err(PlanError::Interrupted(format!("解析容器状态失败: {err}"))),
        },
        Err(err) => return Err(PlanError::Interrupted(format!("查询容器状态失败: {err}"))),
    }
    log.append(&format!(
        "[forge] 计划容器 {name} 已启动，共 {} 步",
        steps.len()
    ))
    .await;

    for step in steps {
        let latched = termination.get();
        if latched.is_timeout() {
            return Err(PlanError::TimedOut(latched));
        }
        if cancel.load(Ordering::SeqCst) {
            log.append(&format!(
                "[forge] 收到取消，停止执行（已完成的 {} 步保留）",
                done.len()
            ))
            .await;
            return Err(PlanError::Canceled);
        }
        let now = tokio::time::Instant::now();
        if now >= max_deadline {
            let winner = trigger_plan_timeout(
                TerminationReason::ExecutionTimeout,
                timeouts,
                termination,
                log,
            )
            .await;
            return Err(timeout_or_cancel_err(winner));
        }
        if now >= *idle_deadline {
            let winner = trigger_plan_timeout(
                TerminationReason::IdleTimeout,
                timeouts,
                termination,
                log,
            )
            .await;
            return Err(timeout_or_cancel_err(winner));
        }
        let argv_display = step.argv.join(" ");
        log.append(&format!(
            "[forge] ▶ {}[{}] {}",
            step.kind.as_str(),
            step.index,
            argv_display
        ))
        .await;

        let result = run_step(
            api,
            name,
            container,
            step,
            log,
            max_deadline,
            idle_deadline,
            timeouts,
            termination,
        )
        .await?;
        done.push(result.clone());
        if result.exit_code != 0 {
            log.append(&format!(
                "[forge] ✕ {}[{}] 退出码 {}，停止后续步骤",
                step.kind.as_str(),
                step.index,
                result.exit_code
            ))
            .await;
            return Err(PlanError::StepFailed(result));
        }
    }
    Ok(())
}

/// 跑一步：建 exec → 附着读流（边跑边转发日志并刷新空闲计时）→ 轮询判定结束 → 取该步**自己的**退出码。
#[allow(clippy::too_many_arguments)]
async fn run_step(
    api: &DockerApi,
    container_name: &str,
    container: &PlanContainer,
    step: &PlanStep,
    log: &mut dyn PlanLog,
    max_deadline: tokio::time::Instant,
    idle_deadline: &mut tokio::time::Instant,
    timeouts: ExecutionTimeouts,
    termination: &TerminationLatch,
) -> Result<StepResult, PlanError> {
    let exec_id = api
        .create_exec(
            container_name,
            &ExecCreateRequest {
                attach_stdout: true,
                attach_stderr: true,
                tty: false,
                cmd: step.argv.clone(),
                // 每一步都从容器配置里**重新**取一份 env 与 cwd（32 号 §二 第 7 条）：
                // 前一步的 `export` / `cd` 不会影响下一步，因为它们根本没有共享 shell。
                env: container.env.clone(),
                working_dir: Some(container.working_dir.clone()),
            },
        )
        .await
        // 建 exec 失败 = 执行中断，**不是**这一步失败（32 号 §六）。
        .map_err(|err| {
            PlanError::Interrupted(format!(
                "创建 exec 失败（{container_name}，可能是容器已不在）: {err}"
            ))
        })?;

    // 读流与轮询并发：流**只**用来取日志（约束 1），结束判定交给 wait_exec。
    let stream = api
        .start_exec_stream(&exec_id)
        .await
        .map_err(|err| PlanError::Interrupted(format!("附着 exec 流失败: {err}")))?;
    let (tx, mut rx) = tokio::sync::mpsc::channel::<StreamEvent>(256);
    let mut reader = tokio::spawn(forward_stream(stream, tx));

    let mut wait_fut = std::pin::pin!(api.wait_exec(
        &exec_id,
        timeouts.max_run.saturating_add(Duration::from_secs(60))
    ));
    let max_sleep = tokio::time::sleep_until(max_deadline);
    tokio::pin!(max_sleep);
    let idle_sleep = tokio::time::sleep_until(*idle_deadline);
    tokio::pin!(idle_sleep);
    let mut rx_open = true;

    let waited = loop {
        tokio::select! {
            maybe_ev = rx.recv(), if rx_open => {
                match maybe_ev {
                    Some(StreamEvent::Output(line)) => {
                        log.append(&line).await;
                        *idle_deadline = tokio::time::Instant::now() + timeouts.idle;
                        idle_sleep.as_mut().reset(*idle_deadline);
                    }
                    Some(StreamEvent::Notice(line)) => {
                        // 内部流断线提示不能伪装成业务输出刷新 idle 计时。
                        log.append(&line).await;
                    }
                    None => {
                        rx_open = false;
                    }
                }
            }
            res = &mut wait_fut => {
                let got_output = drain_lines(&mut rx, log).await;
                if got_output {
                    *idle_deadline = tokio::time::Instant::now() + timeouts.idle;
                }
                let _ = tokio::time::timeout(Duration::from_secs(2), &mut reader).await;
                break res;
            }
            () = &mut max_sleep => {
                let winner = trigger_plan_timeout(
                    TerminationReason::ExecutionTimeout,
                    timeouts,
                    termination,
                    log,
                )
                .await;
                reader.abort();
                return Err(timeout_or_cancel_err(winner));
            }
            () = &mut idle_sleep => {
                let winner = trigger_plan_timeout(
                    TerminationReason::IdleTimeout,
                    timeouts,
                    termination,
                    log,
                )
                .await;
                reader.abort();
                return Err(timeout_or_cancel_err(winner));
            }
        }
    };

    let info = match waited {
        Ok(info) => info,
        Err(err) => return Err(PlanError::Interrupted(format!("等待步骤结束失败: {err}"))),
    };
    let exit_code = match info.exit_code {
        Some(code) => code,
        // wait_exec 只在 finished() 时返回 Ok，这里是防御性的：真出现说明 wait_exec 的实现
        // 被改坏了，宁可报中断也不要拿一个不存在的退出码往下走。
        None => {
            return Err(PlanError::Interrupted(
                "wait_exec 返回了未结束的 exec（引擎不应看到这个状态；检查 docker_api 的判定式是否被改成只看 Running）".to_string(),
            ));
        }
    };
    Ok(StepResult {
        kind: step.kind,
        index: step.index,
        exit_code,
    })
}

/// 把附着流解成行，喂进 channel。
async fn forward_stream(
    mut stream: super::docker_api::ExecStream,
    tx: tokio::sync::mpsc::Sender<StreamEvent>,
) {
    let mut buf = LineBuffer::default();
    loop {
        match stream.next_chunk().await {
            Ok(Some(chunk)) => {
                let mut lines = Vec::new();
                match chunk {
                    StreamChunk::Stdout(b) => buf.push(&b, &mut lines),
                    // stderr 与 stdout 都进同一份 job 日志（旧单发路径也是这么做的——
                    // `run_container` 把两路都塞进同一个 channel）。
                    StreamChunk::Stderr(b) => buf.push(&b, &mut lines),
                }
                for line in lines {
                    if tx.send(StreamEvent::Output(line)).await.is_err() {
                        return;
                    }
                }
            }
            Ok(None) => break,
            // 流读失败不该把整次执行判死：它只是日志通道断了，步骤的结论仍然由
            // inspect 的 ExitCode 决定（约束 1 的另一面）。发一条说明进日志即可。
            Err(_) => {
                let _ = tx
                    .send(StreamEvent::Notice(
                        "[forge] 日志流读取中断，本步后续输出可能缺失（不影响退出码判定）"
                            .to_string(),
                    ))
                    .await;
                break;
            }
        }
    }
    let mut tail = Vec::new();
    buf.flush(&mut tail);
    for line in tail {
        if tx.send(StreamEvent::Output(line)).await.is_err() {
            return;
        }
    }
}

/// 把 channel 里已经排队的行写进日志；写空即返回，返回是否出现过业务输出。
async fn drain_lines(
    rx: &mut tokio::sync::mpsc::Receiver<StreamEvent>,
    log: &mut dyn PlanLog,
) -> bool {
    let mut saw_output = false;
    while let Ok(ev) = rx.try_recv() {
        match ev {
            StreamEvent::Output(line) => {
                saw_output = true;
                log.append(&line).await;
            }
            StreamEvent::Notice(line) => log.append(&line).await,
        }
    }
    saw_output
}

/// 收尾：stop → 确认已停 → rm。**返回值必须判**（32 号 §4.4）。
async fn cleanup(api: &DockerApi, name: &str, grace_secs: u32, log: &mut dyn PlanLog) {
    // `stop` 对已经退出的容器会返回 304（Not Modified），某些实现按非 2xx 处理——
    // 那不算错误，容器已经是停的。这里把"stop 失败"降级成一条日志，因为紧接着的 `rm -f`
    // 才是真正决定"容器还在不在"的那一步；两者的结论由 rm 之后的事实给。
    if let Err(err) = api.stop_container(name, grace_secs).await {
        log.append(&format!(
            "[forge] docker stop 未成功（继续尝试强制删除）: {err}"
        ))
        .await;
    }
    match api.remove_container(name, true, true).await {
        Ok(()) => log.append("[forge] 计划容器已清理").await,
        Err(err) => {
            // 清理未确认要能被看见（32 §4.4：它进恢复阻断）。这里至少让它响亮。
            log.append(&format!(
                "[forge] 🔴 计划容器清理未确认，可能仍有残留容器 {name}: {err}"
            ))
            .await;
        }
    }
}

fn create_request(container: &PlanContainer) -> CreateContainerRequest {
    CreateContainerRequest {
        image: container.image.clone(),
        cmd: Vec::new(),
        entrypoint: Some(container.entrypoint.clone()),
        env: container.env.clone(),
        working_dir: Some(container.working_dir.clone()),
        user: container.user.clone(),
        labels: container.labels.iter().cloned().collect(),
        host_config: container.host_config.clone(),
    }
}

/// 由 [`super::container::ContainerRunSpec`]（#16 抽出的**统一来源**）构造计划容器。
///
/// 这就是 #16 的兑现点：计划路径的容器参数不再另拼一份，而是渲染同一份值。
///
/// # 🔴 一处真实的换算缺口（CLI 形态 ≠ API 形态）
///
/// `ContainerRunSpec` 装的是 **`docker run` CLI 形态**的字符串：`cpus="2"`、`memory="4g"`。
/// 而 Engine API 的 `HostConfig` 要的是 **`NanoCpus`（核数 × 1e9 的整数）与 `Memory`（字节）**
/// ——直接把 `"4g"` 塞进去不是合法整数。所以这里必须换算，不能透传。
///
/// 换算**刻意放在计划路径这一侧**，不去改 `ContainerRunSpec` 的字段类型：后者会改变单发路径
/// argv 的文本形态，而 #16 刚用三条快照断言把那个形态钉住（`"4g"` ⇄ 字节 的往返是否逐字一致，
/// 没验过就不该动）。"让结构体存类型化值"记为后续统一项。
///
/// # 🔴 两处曾经被静默丢掉的参数（2026-09-12 接线 #13 第 3 条时发现并修）
///
/// 本函数此前没有生产调用方，所以下面两处"丢掉"是**完全静默**的；而接线的那一刻它们
/// 会变成真实行为——正是 §㊻ 说的那种"它的第一次真正执行也是这次改动的一部分"：
///
/// 1. **`proxy_env`**：`ContainerRunSpec` 把代理变量单独放在 `proxy_env` 里
///    （`to_docker_run_args` 先发它、再发 `env`，同名时后者覆盖前者）。只搬 `env`
///    会让**声明了 relay 的构建静默丢掉全部 `HTTP_PROXY`/`HTTPS_PROXY`** ⇒ 本该走内网
///    Nexus 的依赖从公网解析成功，产出"绿色但依赖来源不对"的产物——正是 T29 那轮门禁
///    复核点名要防的静默降级，只是换了一条路径重现。
/// 2. **`HostConfig` 里除 `binds` 之外的全部字段**：原实现把 `network_mode` /
///    `nano_cpus` / `memory` / `cpuset_cpus` / `extra_hosts` 算出来之后**丢掉**，只把
///    `binds` 存进 `PlanContainer`。后果是计划容器**没有内存与 CPU 上限**、不在声明的
///    网络里、连 `host.docker.internal` 都解析不到（relay 代理直接不可用）。
///    ⇒ `PlanContainer` 现在整份持有 `host_config`，不再有"算完即弃"的中间值。
pub fn container_from_run_spec(
    run_spec: &ContainerRunSpec,
    image: String,
    pause: &PauseProgram,
    stop_grace_secs: u32,
) -> Result<PlanContainer, String> {
    let mut binds: Vec<String> = run_spec
        .binds
        .iter()
        .map(|(s, t)| format!("{s}:{t}"))
        .chain(
            run_spec
                .ro_binds
                .iter()
                .map(|(s, t)| format!("{s}:{t}:ro")),
        )
        .collect();
    // pause 的挂载是**增量**，不是替换：workspace 与工程声明的 mounts 一个都不能少。
    binds.push(pause.bind_arg());

    // 顺序照抄 `ContainerRunSpec::to_docker_run_args`：proxy_env 在前、env 在后，
    // 同名时后者覆盖前者（docker 取最后一次出现的 `-e`）。
    let env: Vec<String> = run_spec
        .proxy_env
        .iter()
        .chain(run_spec.env.iter())
        .map(|(k, v)| format!("{k}={v}"))
        .collect();

    Ok(PlanContainer {
        image,
        entrypoint: vec![pause.container_path.clone()],
        env,
        working_dir: run_spec.working_dir.clone(),
        user: run_spec.user.clone(),
        // 标签**从 run_spec 上取，不另开一个入参**：入参就等于给"两条路径各拼一份"留了门
        // （2026-09-12 #15 收紧——原实现收一个 `labels` 参数，调用方自己拼，测试里就出现过
        // 只带 `forge.job`、漏掉 `forge.runner` 的一份，而那种漏法在真机上表现为"恢复扫描
        // 扫不到自己的容器"，与"真的没有残留"完全同形）。现在这份值只有一个来源：
        // `container::build_container_labels`。
        labels: run_spec.labels.clone(),
        stop_grace_secs,
        host_config: HostConfig {
            binds,
            network_mode: run_spec.network.clone(),
            cpuset_cpus: run_spec.cpuset.clone(),
            nano_cpus: run_spec
                .cpus
                .as_deref()
                .map(parse_cpus_to_nano)
                .transpose()?,
            memory: run_spec
                .memory
                .as_deref()
                .map(parse_memory_to_bytes)
                .transpose()?,
            extra_hosts: run_spec.extra_hosts.clone(),
            ..Default::default()
        },
    })
}

/// `--cpus 2` / `--cpus 1.5` → `NanoCpus`。CLI 接受小数核数，API 只认整数纳核。
pub fn parse_cpus_to_nano(raw: &str) -> Result<i64, String> {
    let value: f64 = raw
        .trim()
        .parse()
        .map_err(|e| format!("无法解析 --cpus 值 {raw:?}: {e}"))?;
    if !(value.is_finite() && value > 0.0) {
        // 负数/NaN/0 会被 API 拒绝或静默忽略——这里直接判错，别把"限了 0 核"当成"没配"。
        return Err(format!("--cpus 值不合法（必须为正的有限数）：{raw:?}"));
    }
    Ok((value * 1e9).round() as i64)
}

/// `--memory 4g` → 字节数。复用 `container.rs` 的人类可读单位解析（**不重写一份**——
/// 那个函数抓到过一个真实 bug：k/K 后缀最初与 m/M 共用乘数，把 "2048k" 算成 2048MB）。
pub fn parse_memory_to_bytes(raw: &str) -> Result<i64, String> {
    let mb = super::container::parse_memory_to_mb(raw)
        .map_err(|e| format!("无法解析 --memory 值 {raw:?}: {e}"))?;
    Ok((mb as i64) * 1024 * 1024)
}

/// `spec.executionPlan` → 顺序步骤表。before 在前、script 在后（32 号 §4.3 第 1 条）。
///
/// argv **逐项原样**搬运，不 join、不 eval、不包 `sh -c`（32 号 §二 第 6 条）——需要 shell 的
/// 使用者自己写 `["bash","-c","…"]`。下标是**各自 kind 内**的下标（失败归属用它报给用户）。
pub fn steps_from_execution_plan(before: &[Vec<String>], script: &[Vec<String>]) -> Vec<PlanStep> {
    let mut out = Vec::with_capacity(before.len() + script.len());
    for (index, argv) in before.iter().enumerate() {
        out.push(PlanStep {
            kind: StepKind::Before,
            index,
            argv: argv.clone(),
        });
    }
    for (index, argv) in script.iter().enumerate() {
        out.push(PlanStep {
            kind: StepKind::Script,
            index,
            argv: argv.clone(),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// LineBuffer 必须跨分片缓冲：一个分片不落在行边界上是常态，不是例外。
    #[test]
    fn line_buffer_joins_fragments_across_chunks() {
        let mut buf = LineBuffer::default();
        let mut out = Vec::new();
        buf.push(b"hel", &mut out);
        assert!(out.is_empty(), "半个行不该被吐出去");
        buf.push(b"lo\nwor", &mut out);
        assert_eq!(out, vec!["hello".to_string()]);
        buf.push(b"ld\n", &mut out);
        assert_eq!(out, vec!["hello".to_string(), "world".to_string()]);
    }

    #[test]
    fn line_buffer_flush_emits_unterminated_tail() {
        // 「没有换行结尾的最后一段」必须被吐出来——否则最后一行输出会静默消失，
        // 而"少了一行日志"与"这一步没输出过"在日志里长得一样。
        let mut buf = LineBuffer::default();
        let mut out = Vec::new();
        buf.push(b"no-newline-at-end", &mut out);
        buf.flush(&mut out);
        assert_eq!(out, vec!["no-newline-at-end".to_string()]);
    }

    #[test]
    fn line_buffer_strips_crlf() {
        let mut buf = LineBuffer::default();
        let mut out = Vec::new();
        buf.push(b"a\r\nb\r\n", &mut out);
        assert_eq!(out, vec!["a".to_string(), "b".to_string()]);
    }

    /// 结果里的 `completed_steps` 在四种结局下都要能取到——失败时用户最需要知道的
    /// 恰恰是"前面哪些步成功过"。
    #[test]
    fn outcome_exposes_completed_steps_in_every_variant() {
        let s = StepResult {
            kind: StepKind::Script,
            index: 0,
            exit_code: 0,
        };
        let cases = [
            PlanOutcome::Success {
                steps: vec![s.clone()],
            },
            PlanOutcome::StepFailed {
                steps: vec![s.clone()],
                failed: s.clone(),
            },
            PlanOutcome::Interrupted {
                steps: vec![s.clone()],
                detail: "x".into(),
            },
            PlanOutcome::Canceled {
                steps: vec![s.clone()],
            },
            PlanOutcome::TimedOut {
                steps: vec![s.clone()],
                reason: TerminationReason::IdleTimeout,
            },
        ];
        for c in cases {
            assert_eq!(
                c.completed_steps().len(),
                1,
                "每种结局都要能取到已完成的步骤"
            );
        }
    }

    #[test]
    fn step_kind_names_match_the_wire_vocabulary() {
        // 这两个字符串会出现在用户可见的失败归属里，改动它们等于改用户看到的东西。
        assert_eq!(StepKind::Before.as_str(), "before");
        assert_eq!(StepKind::Script.as_str(), "script");
    }

    /// `executionPlan` → 步骤表：before 全部在前、script 在后，且**下标是各自 kind 内的**
    /// （失败归属报给用户的是 `before[0]` / `script[1]`，不是全局序号）。
    #[test]
    fn steps_from_execution_plan_keeps_kind_local_indices() {
        let before = vec![vec![
            "sh".to_string(),
            "-c".to_string(),
            "exit 1".to_string(),
        ]];
        let script = vec![vec!["a".to_string()], vec!["b".to_string()]];
        let steps = steps_from_execution_plan(&before, &script);
        assert_eq!(steps.len(), 3);
        assert_eq!((steps[0].kind, steps[0].index), (StepKind::Before, 0));
        assert_eq!((steps[1].kind, steps[1].index), (StepKind::Script, 0));
        assert_eq!((steps[2].kind, steps[2].index), (StepKind::Script, 1));
        // argv 逐项原样，**不 join、不包 sh -c**（32 §二 第 6 条）。
        assert_eq!(steps[0].argv, vec!["sh", "-c", "exit 1"]);
    }

    #[test]
    fn steps_from_execution_plan_accepts_an_empty_before() {
        // 无准备的 job 合法（32 §二 第 10 条那一类走旧 command 路径，但显式给空 before 也应当能跑）。
        let steps = steps_from_execution_plan(&[], &[vec!["x".to_string()]]);
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].kind, StepKind::Script);
    }

    /// 🔴 换算缺口的两半：CLI 形态 → API 形态。这里是**唯一**能把 `--memory 4g` 变成字节、
    /// 把 `--cpus 2` 变成纳核的地方；写成透传就会把资源限制静默丢掉（API 会拒绝非法整数，
    /// 或在某些实现里静默忽略）——那是"错了但什么都不响"那一类。
    #[test]
    fn cli_resource_forms_convert_to_api_forms() {
        assert_eq!(parse_cpus_to_nano("2").unwrap(), 2_000_000_000);
        assert_eq!(parse_cpus_to_nano("1.5").unwrap(), 1_500_000_000);
        assert_eq!(parse_memory_to_bytes("4g").unwrap(), 4 * 1024 * 1024 * 1024);
        assert_eq!(parse_memory_to_bytes("512m").unwrap(), 512 * 1024 * 1024);
        // k/K 后缀那条历史 bug 的回归（它当初把 2048k 算成 2048MB）。
        assert_eq!(parse_memory_to_bytes("2048k").unwrap(), 2 * 1024 * 1024);
        // 不带后缀视作 MB（与 --memory 的语义一致）。
        assert_eq!(parse_memory_to_bytes("256").unwrap(), 256 * 1024 * 1024);
    }

    #[test]
    fn illegal_resource_values_are_rejected_not_silently_dropped() {
        // 负/零/NaN 的核数必须报错：静默当成"没配"会让一个计划 job 在**无限核**下跑，
        // 而现象只是"这台机器好快"。
        assert!(parse_cpus_to_nano("-1").is_err());
        assert!(parse_cpus_to_nano("0").is_err());
        assert!(parse_cpus_to_nano("abc").is_err());
        assert!(parse_memory_to_bytes("4q").is_err());
    }

    /// `ContainerRunSpec` → `PlanContainer`：pause 挂载是**增量**，workspace 自挂载与工程 mounts
    /// 一个都不能少（漏了 workspace，构建直接对着空目录跑）。
    ///
    /// 🔴 2026-09-12 扩展：这条测试原来**只**断言 `binds`/`env`/`image`/`user`/`labels`/
    /// `stop_grace`，于是"`network`/`cpus`/`memory`/`cpuset`/`extra_hosts`/`proxy_env`
    /// 全被映射丢掉"这个缺陷在它眼皮底下活了整整一次提交——**断言只覆盖了搬运成功的那几项，
    /// 没覆盖搬运丢失的那几项**（§㊸：这批断言拦不住"少搬一半"的实现）。现在逐项钉住。
    ///
    /// 🔴 **唯一承重**（2026-09-12 实测，5 个变异分别丢掉 network_mode / nano_cpus /
    /// memory / extra_hosts / proxy_env，**全部只由这一条测试拦下**）。这五项各自独立断言，
    /// 删单个断言只会丢掉对应的那一项；但删掉整条测试 = 五道防线一起消失。
    #[test]
    fn container_from_run_spec_appends_pause_mount_without_dropping_others() {
        let run_spec = ContainerRunSpec {
            extra_hosts: vec!["host.docker.internal:host-gateway".to_string()],
            proxy_env: vec![
                ("HTTP_PROXY".to_string(), "http://host.docker.internal:1234".to_string()),
                ("HTTPS_PROXY".to_string(), "http://host.docker.internal:1234".to_string()),
            ],
            network: Some("bridge".to_string()),
            user: Some("1000:1000".to_string()),
            cpus: Some("2".to_string()),
            cpuset: Some("0-1".to_string()),
            memory: Some("4g".to_string()),
            binds: vec![
                ("/srv/forge/ws".to_string(), "/srv/forge/ws".to_string()),
                ("cache-vol".to_string(), "/root/.gradle".to_string()),
            ],
            ro_binds: vec![],
            env: vec![("A".to_string(), "1".to_string())],
            working_dir: "/srv/forge/ws".to_string(),
            labels: crate::exec::container::build_container_labels("run_labeltest000001", "job_1"),
        };
        let pause = PauseProgram {
            host_path: std::path::PathBuf::from("/srv/forge/.forge-bin/forge-pause"),
            container_path: "/forge-pause".to_string(),
            from_env: false,
        };
        let pc = container_from_run_spec(&run_spec, "img:abc123".to_string(), &pause, 10)
            .expect("映射应成功");

        assert_eq!(pc.image, "img:abc123");
        assert_eq!(pc.entrypoint, vec!["/forge-pause".to_string()]);
        assert_eq!(pc.working_dir, "/srv/forge/ws");
        assert_eq!(pc.user.as_deref(), Some("1000:1000"));
        // 标签**整份**搬过去：恢复路径枚举的是 `forge.runner`（少了它扫不到这个容器），
        // 关联到 execution 靠 `forge.job`。只断言其中一个会让另一个的丢失静默通过。
        assert_eq!(
            pc.labels,
            vec![
                ("forge.runner".to_string(), "run_labeltest000001".to_string()),
                ("forge.job".to_string(), "job_1".to_string()),
            ],
            "计划容器的标签必须与单发路径同源同集合（§67：两条路径不各拼一份）"
        );
        assert_eq!(pc.stop_grace_secs, 10);
        assert_eq!(
            pc.host_config.binds,
            vec![
                "/srv/forge/ws:/srv/forge/ws".to_string(),
                "cache-vol:/root/.gradle".to_string(),
                // pause 是**追加**在最后的，不是替换
                "/srv/forge/.forge-bin/forge-pause:/forge-pause:ro".to_string(),
            ],
            "pause 挂载必须追加，且不能顶掉 workspace 自挂载或工程声明的 mounts"
        );

        // ---- 下面几项在 2026-09-12 之前是**被丢掉**的（`host_config` 造完即弃）----
        assert_eq!(
            pc.host_config.network_mode.as_deref(),
            Some("bridge"),
            "--network 必须搬过来：丢了它，relay 的代理地址与工程声明的网络拓扑全部落空"
        );
        assert_eq!(
            pc.host_config.nano_cpus,
            Some(2_000_000_000),
            "--cpus 必须换算成 NanoCpus 搬过来（丢了它 = 计划容器不受 CPU 上限约束）"
        );
        assert_eq!(
            pc.host_config.memory,
            Some(4 * 1024 * 1024 * 1024),
            "--memory 必须换算成字节搬过来（丢了它 = 一个失控构建能打爆整台机器）"
        );
        assert_eq!(pc.host_config.cpuset_cpus.as_deref(), Some("0-1"));
        assert_eq!(
            pc.host_config.extra_hosts,
            vec!["host.docker.internal:host-gateway".to_string()]
        );
        assert_eq!(
            pc.env,
            vec![
                "HTTP_PROXY=http://host.docker.internal:1234".to_string(),
                "HTTPS_PROXY=http://host.docker.internal:1234".to_string(),
                "A=1".to_string(),
            ],
            "proxy_env 必须并进 env（丢了它 = 声明 relay 的构建静默直连公网）"
        );
    }

    /// 建容器的请求必须把 entrypoint / 挂载 / env / cwd 都带上——漏掉 entrypoint 的话
    /// 容器会去跑镜像自己的 CMD，两步之间就没东西撑着容器了（而且现象是"容器立刻退出"，
    /// 与 entrypoint 看不出关系）。
    #[test]
    fn create_request_carries_entrypoint_mounts_and_env() {
        let c = PlanContainer {
            image: "img".into(),
            entrypoint: vec!["/forge-pause".into()],
            env: vec!["A=1".into()],
            working_dir: "/host/ws".into(),
            user: Some("1000:1000".into()),
            labels: crate::exec::container::build_container_labels("run_labeltest000001", "job_1"),
            host_config: HostConfig {
                binds: vec!["/host/ws:/host/ws".into()],
                memory: Some(512 * 1024 * 1024),
                network_mode: Some("bridge".into()),
                ..Default::default()
            },
            stop_grace_secs: 10,
        };
        let req = create_request(&c);
        assert_eq!(
            req.entrypoint.as_deref(),
            Some(&["/forge-pause".to_string()][..])
        );
        assert_eq!(req.host_config.binds, vec!["/host/ws:/host/ws".to_string()]);
        assert_eq!(req.env, vec!["A=1".to_string()]);
        assert_eq!(req.working_dir.as_deref(), Some("/host/ws"));
        // 两个标签都要出现在**建容器请求体**里（不只是 PlanContainer 上）：恢复路径读的是
        // daemon 侧的那份，中间任何一跳丢了都等于恢复失效。
        assert_eq!(
            req.labels.get("forge.job").map(String::as_str),
            Some("job_1")
        );
        assert_eq!(
            req.labels.get("forge.runner").map(String::as_str),
            Some("run_labeltest000001"),
            "少了 forge.runner，启动恢复按标签枚举会返回空集——而空集与'真的没有残留'同形"
        );
        // 除 binds 之外的那几个字段也必须原样进请求体——它们在 2026-09-12 之前被
        // `container_from_run_spec` 算完即弃，这里钉住"请求体里真的有"。
        assert_eq!(
            req.host_config.memory,
            Some(512 * 1024 * 1024),
            "内存上限必须进请求体：计划容器没有内存上限 = 一个失控构建能打爆整台机器"
        );
        assert_eq!(req.host_config.network_mode.as_deref(), Some("bridge"));
        assert!(
            req.cmd.is_empty(),
            "计划路径的 CMD 应为空：PID1 是 entrypoint 里的 pause"
        );
    }
}

/// 对着**真 daemon + 真 pause 容器**的活体验收（32 号 §九 验收矩阵里本机跑得动的那几行）。
///
/// # 为什么这组必须跑活体
///
/// 本模块的全部产物都是 **docker 的实际行为**：容器能不能被 pause 撑住、两步之间文件在不在、
/// 后台进程能不能跨步、`ExitCode` 归谁。用 mock 测这些，等于把"我以为 docker 会这样"再确认
/// 一遍——而 32 号 §4.3 spike 里已经栽过两次这种跟头（一次把正对照跑成假绿、一次把结论写反）。
///
/// # 环境不可用时
///
/// 跳过，但**打印带 `SKIP` 的整行并说明原因**（daemon 不可达 / pause 二进制没构建）。
/// 静默跳过与通过一模一样，而 cargo 默认吞掉通过测试的 stderr ⇒ 复核时要用
/// `--nocapture` 确认这组真的跑了，不能只看 "ok"。
///
/// pause 二进制的位置：`FORGE_TEST_PAUSE_BIN` 优先，否则找
/// `experiments/docker-multistep-spike/build/forge-pause`（跑一次 `build-pause.sh` 就有）。
#[cfg(test)]
mod live_tests {
    use super::*;
    use std::path::PathBuf;

    struct VecLog(Vec<String>);

    #[async_trait]
    impl PlanLog for VecLog {
        async fn append(&mut self, line: &str) {
            self.0.push(line.to_string());
        }
    }

    fn pause_bin() -> Option<PathBuf> {
        if let Ok(p) = std::env::var("FORGE_TEST_PAUSE_BIN") {
            let p = PathBuf::from(p);
            return p.exists().then_some(p);
        }
        let guess = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../experiments/docker-multistep-spike/build/forge-pause");
        guess.exists().then_some(guess)
    }

    struct Fixture {
        api: DockerApi,
        name: String,
        container: PlanContainer,
        ws: PathBuf,
    }

    impl Fixture {
        fn host_file(&self, rel: &str) -> PathBuf {
            self.ws.join(rel)
        }
        fn read(&self, rel: &str) -> String {
            std::fs::read_to_string(self.host_file(rel))
                .unwrap_or_else(|e| panic!("读 {rel} 失败（步骤没产出？）: {e}"))
        }
        fn exists(&self, rel: &str) -> bool {
            self.host_file(rel).exists()
        }
    }

    async fn setup(case: &str, extra_env: &[&str]) -> Option<Fixture> {
        let api = DockerApi::default();
        if let Err(err) = api.version().await {
            eprintln!(
                "SKIP [{case}]：docker daemon 不可达（socket={}）—— {err}",
                api.socket_path().display()
            );
            return None;
        }
        let Some(pause) = pause_bin() else {
            eprintln!(
                "SKIP [{case}]：找不到 forge-pause 二进制——先跑 experiments/docker-multistep-spike/build-pause.sh，或用 FORGE_TEST_PAUSE_BIN 指定"
            );
            return None;
        };
        let ws =
            std::env::temp_dir().join(format!("forge-plan-live-{}-{}", std::process::id(), case));
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(&ws).expect("建临时 workspace 应成功");

        let mut env = vec!["WS=/ws".to_string()];
        env.extend(extra_env.iter().map(|s| s.to_string()));
        Some(Fixture {
            api,
            name: format!("forge-plan-live-{}-{}", std::process::id(), case),
            container: PlanContainer {
                image: std::env::var("FORGE_TEST_DOCKER_IMAGE")
                    .unwrap_or_else(|_| "node:22.16.0-slim".to_string()),
                entrypoint: vec!["/forge-pause".to_string()],
                host_config: HostConfig {
                    binds: vec![
                        format!("{}:/forge-pause:ro", pause.display()),
                        format!("{}:/ws", ws.display()),
                    ],
                    ..Default::default()
                },
                env,
                working_dir: "/ws".to_string(),
                user: None,
                labels: vec![("forge.test".to_string(), "docker-plan-live".to_string())],
                stop_grace_secs: 10,
            },
            ws,
        })
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            // 容器由 run_plan 自己清理；这里只收拾宿主的临时目录。不刻意 assert：
            // Drop 里的失败会变成 panic-in-drop，信息量远不如让下一个用例的 SKIP 说出来。
            let _ = std::fs::remove_dir_all(&self.ws);
        }
    }

    async fn run(fx: &Fixture, steps: &[PlanStep]) -> (PlanOutcome, Vec<String>) {
        let mut log = VecLog(Vec::new());
        let outcome = run_plan(
            &fx.api,
            &fx.name,
            &fx.container,
            steps,
            &mut log,
            Arc::new(AtomicBool::new(false)),
            ExecutionTimeouts::default(),
            Arc::new(TerminationLatch::new()),
        )
        .await;
        (outcome, log.0)
    }

    fn s0(index: usize, argv: &[&str]) -> PlanStep {
        PlanStep {
            kind: StepKind::Script,
            index,
            argv: argv.iter().map(|s| s.to_string()).collect(),
        }
    }
    fn b0(index: usize, argv: &[&str]) -> PlanStep {
        PlanStep {
            kind: StepKind::Before,
            index,
            argv: argv.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// §九 第 1 行：**准备成功 → 两条主命令**，且顺序真实发生（非零 nonce 从准备一路传到第二条主命令）。
    /// 反面要拦住的是"只跑第一条"和"用了旧产物"。
    #[tokio::test]
    async fn live_plan_runs_before_then_scripts_in_order() {
        let Some(fx) = setup("order", &["FORGE_NONCE=nonce-abc123"]).await else {
            return;
        };
        let steps = vec![
            b0(
                0,
                &[
                    "sh",
                    "-c",
                    "printf '%s' \"$FORGE_NONCE\" > /ws/from-before.txt",
                ],
            ),
            s0(0, &["sh", "-c", "cat /ws/from-before.txt > /ws/main1.txt"]),
            s0(
                1,
                &["sh", "-c", "tr 'a-z' 'A-Z' < /ws/main1.txt > /ws/main2.txt"],
            ),
        ];
        let (outcome, log) = run(&fx, &steps).await;
        assert_eq!(
            outcome,
            PlanOutcome::Success {
                steps: outcome.completed_steps().to_vec()
            },
            "三步都该成功：{log:#?}"
        );
        assert_eq!(outcome.completed_steps().len(), 3);
        // 顺序证据：只有真的按 before→main1→main2 跑，最终文件才会是大写的 nonce。
        assert_eq!(fx.read("main2.txt"), "NONCE-ABC123");
    }

    /// §九 第 2 行：**准备非零 ⇒ 主命令一次都不跑**，且失败归属指向 before（不是 script）。
    /// 反面要拦住的是"忽略准备失败继续跑"。
    #[tokio::test]
    async fn live_plan_stops_after_failing_before_step() {
        let Some(fx) = setup("before-fail", &[]).await else {
            return;
        };
        let steps = vec![
            b0(0, &["sh", "-c", "exit 3"]),
            s0(0, &["sh", "-c", "touch /ws/should-not-exist"]),
        ];
        let (outcome, log) = run(&fx, &steps).await;
        match &outcome {
            PlanOutcome::StepFailed { steps, failed } => {
                assert_eq!(
                    steps.len(),
                    1,
                    "准备这一步自身要记进已完成列表（它跑过了，只是失败了）"
                );
                assert_eq!(failed.kind, StepKind::Before);
                assert_eq!(failed.index, 0);
                assert_eq!(
                    failed.exit_code, 3,
                    "必须是这一步**自己的**退出码，不是笼统的 1"
                );
            }
            other => panic!("期望 StepFailed，实际 {other:?}；日志：{log:#?}"),
        }
        assert!(
            !fx.exists("should-not-exist"),
            "准备失败后主命令绝不能跑——这个文件不该存在"
        );
    }

    /// §九 第 3 行：第二条主命令非零时，第一条的成功证据仍在，且失败归属是 `command[1]`。
    #[tokio::test]
    async fn live_plan_reports_the_failing_script_index() {
        let Some(fx) = setup("script-fail", &[]).await else {
            return;
        };
        let steps = vec![
            s0(0, &["sh", "-c", "touch /ws/first-ok"]),
            s0(1, &["sh", "-c", "exit 7"]),
            s0(2, &["sh", "-c", "touch /ws/third-should-not-run"]),
        ];
        let (outcome, log) = run(&fx, &steps).await;
        match &outcome {
            PlanOutcome::StepFailed { steps, failed } => {
                assert_eq!(failed.kind, StepKind::Script);
                assert_eq!(failed.index, 1);
                assert_eq!(failed.exit_code, 7);
                assert_eq!(steps.len(), 2, "前两步都跑过（0 成功、1 失败）");
            }
            other => panic!("期望 StepFailed，实际 {other:?}；日志：{log:#?}"),
        }
        assert!(fx.exists("first-ok"), "第一条主命令的成功证据必须还在");
        assert!(
            !fx.exists("third-should-not-run"),
            "失败之后的步骤一步都不能跑"
        );
    }

    /// §九 第 4 行：**argv 保真**——空参数、空格、单双引号、`$`、换行逐元素相等。
    /// 反面要拦住的是"拼成 sh -c"。
    ///
    /// ⚠️ 读回时**用 NUL 分隔而不是行分隔**：第一版用 `printf '[%s]\n'` 逐行写，于是
    /// "参数里含换行"与"两个参数"在结果里长得一模一样（实测：`i\nj` 被读成 `[i` / `j]` 两行）
    /// ——那是**探针的判别力不足**，不是引擎的错。NUL 是 argv 里唯一不可能出现的字节（POSIX
    /// 规定 argv 元素不含 NUL），所以它才是这里唯一无歧义的分隔符。
    #[tokio::test]
    async fn live_plan_preserves_argv_element_exactly() {
        let Some(fx) = setup("argv", &[]).await else {
            return;
        };
        let tricky = ["a b", "c\"d", "e'f", "g$h", "i\nj", "", "$HOME"];
        let mut argv: Vec<&str> = vec![
            "sh",
            "-c",
            "for a in \"$@\"; do printf '%s\\0' \"$a\"; done > /ws/argv.bin",
            "_",
        ];
        argv.extend_from_slice(&tricky);
        let steps = vec![s0(0, &argv)];
        let (outcome, log) = run(&fx, &steps).await;
        assert_eq!(
            outcome.completed_steps().len(),
            1,
            "argv 保真这一步该成功：{log:#?}"
        );

        let raw = std::fs::read(fx.host_file("argv.bin")).expect("步骤应产出 argv.bin");
        let mut got: Vec<String> = raw
            .split(|b| *b == 0)
            .map(|s| String::from_utf8_lossy(s).to_string())
            .collect();
        // `printf '%s\0'` 每条后面都有分隔符 ⇒ 末尾会多出一个空串，去掉它。
        if got.last().map(String::is_empty).unwrap_or(false) {
            got.pop();
        }
        let want: Vec<String> = tricky.iter().map(|a| a.to_string()).collect();
        assert_eq!(
            got, want,
            "逐元素必须完全相等（$HOME 也必须原样传入，不能被展开）"
        );
    }

    /// §九 第 5 行：**环境边界**——before 里的 `export` / `cd` 不影响下一步，但**文件改动仍在**。
    /// 反面要拦住的是"意外共享 shell"。
    #[tokio::test]
    async fn live_plan_does_not_share_shell_state_between_steps() {
        let Some(fx) = setup("env-boundary", &[]).await else {
            return;
        };
        let steps = vec![
            b0(
                0,
                &[
                    "sh",
                    "-c",
                    "export LEAKED=yes; cd /; printf 'made-by-before' > /ws/file-from-before.txt",
                ],
            ),
            s0(
                0,
                &[
                    "sh",
                    "-c",
                    "printf '%s|%s' \"${LEAKED:-<unset>}\" \"$(pwd)\" > /ws/env-probe.txt",
                ],
            ),
        ];
        let (outcome, log) = run(&fx, &steps).await;
        assert_eq!(outcome.completed_steps().len(), 2, "两步都该成功：{log:#?}");
        // 文件改动必须保留（同一个 workspace、同一个容器）
        assert_eq!(fx.read("file-from-before.txt"), "made-by-before");
        // 变量与 cwd 都不能跨步：LEAKED 未设置，且 cwd 仍是容器配置里的 -w 而不是 before 里 cd 到的 /
        assert_eq!(fx.read("env-probe.txt"), "<unset>|/ws");
    }

    /// §九 第 6 行（本 spike 的核心回归钉）：**before 起的后台进程能被主命令连上，
    /// 且 before 这一步在有限时间内结束**。反面要拦住的是两条相反的实现错误——
    /// "每步清掉后台"和"等流 EOF 导致挂死"。
    #[tokio::test]
    async fn live_plan_background_process_survives_across_steps() {
        let Some(fx) = setup("bg-across-steps", &[]).await else {
            return;
        };
        let steps = vec![
            b0(
                0,
                &[
                    "sh",
                    "-c",
                    "node -e \"require('http').createServer((q,r)=>r.end('pong')).listen(8123)\" & echo bg-started",
                ],
            ),
            s0(
                0,
                &[
                    "node",
                    "-e",
                    "fetch('http://127.0.0.1:8123').then(r=>r.text()).then(t=>require('fs').writeFileSync('/ws/bg.txt',t)).catch(e=>{console.error('FAIL:'+e.message);process.exit(9)})",
                ],
            ),
        ];
        let started = std::time::Instant::now();
        let (outcome, log) = run(&fx, &steps).await;
        let elapsed = started.elapsed();

        match &outcome {
            PlanOutcome::Success { steps } => assert_eq!(steps.len(), 2),
            other => panic!("期望 Success，实际 {other:?}；日志：{log:#?}"),
        }
        assert_eq!(
            fx.read("bg.txt"),
            "pong",
            "主命令必须真的连上 before 留下的后台服务"
        );
        // ⚠️ 这条断言是**有判别力**的：一个"等附着流 EOF 才认结束"的实现会挂在后台服务的
        // stdout 上（本机实测拖到 ~2s，Linux 上可能更久甚至不结束）。给 60s 是为了只拦"挂死"，
        // 不拦"慢"——把阈值贴着 2s 会让这条测试变成环境速度的函数。
        assert!(
            elapsed.as_secs() < 60,
            "两步都必须在有界时间内结束，实际 {elapsed:?}（挂死了？）"
        );
    }

    /// 🔴 回归钉：**成功路径也必须清理容器**。
    ///
    /// 第一版把 `cleanup` 只放在失败分支里 ⇒ 每个**成功**的计划都在机器上留下一个一直跑着的
    /// 容器，本机实测攒了 **16 个**。它的可怕之处在于**完全安静**：不报错、不让任何一步失败、
    /// 退出码全对——只有"机器上为什么有一堆 forge-plan-live-* 在跑"这种间接症状。
    /// 而当时那组活体测试每一行都在验**步骤的结论**（顺序、退出码、argv、环境边界、后台跨步），
    /// **没有一行验收尾** ⇒ 一个从不清理的引擎能通过全部断言。这正是 §㊸ 那句
    /// "有没有一个更笨的实现也能通过我这条验收"的实例。
    #[tokio::test]
    async fn live_plan_removes_the_container_on_success_and_on_failure() {
        let Some(fx) = setup("cleanup-ok", &[]).await else {
            return;
        };
        let (outcome, log) = run(&fx, &[s0(0, &["sh", "-c", "true"])]).await;
        assert!(
            matches!(outcome, PlanOutcome::Success { .. }),
            "期望成功：{log:#?}"
        );
        assert!(
            container_gone(&fx).await,
            "成功之后容器必须已被清理（这条就是拦第一版那个缺陷的）"
        );

        let Some(fx2) = setup("cleanup-fail", &[]).await else {
            return;
        };
        let (outcome2, log2) = run(&fx2, &[s0(0, &["sh", "-c", "exit 5"])]).await;
        assert!(
            matches!(outcome2, PlanOutcome::StepFailed { .. }),
            "期望步骤失败：{log2:#?}"
        );
        assert!(container_gone(&fx2).await, "失败之后容器同样必须已被清理");
    }

    /// 容器是否已经不在了。只有 404 / No such container 这两个答案才算"清理确认"——
    /// 其它错误（daemon 不可达之类）**不能**当成"已清理"，那会把"问不到"读成"没有"。
    async fn container_gone(fx: &Fixture) -> bool {
        match fx.api.inspect_container(&fx.name).await {
            Ok(_) => false,
            Err(crate::exec::docker_api::ApiError::Infra { detail, .. }) => {
                detail.contains("404") || detail.contains("No such container")
            }
        }
    }
}

#[cfg(test)]
mod timeout_mock_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    struct VecLog(Vec<String>);

    #[async_trait]
    impl PlanLog for VecLog {
        async fn append(&mut self, line: &str) {
            self.0.push(line.to_string());
        }
    }

    #[derive(Clone, Copy)]
    enum MockExecBehavior {
        /// 每 120ms 输出一行并永不退出，用于测 max_run 超时与持续输出重置 idle
        NoisyInfinite,
        /// 输出一行后静默挂住，用于测 idle 超时
        SilentHangAfterFirstLine,
        /// 分 4 次每 120ms 输出一行，最后结束，用于测 steady output 重置 idle 并成功
        SteadyThenSuccess,
        /// 流在无任何输出的情况下直接 EOF，而 wait_exec 仍显示 Running，用于验证 rx 关闭后 idle 超时依然生效
        StreamEofWhileStillRunning,
    }

    struct MockCounters {
        stop_calls: AtomicUsize,
        remove_calls: AtomicUsize,
        exec_finished: AtomicUsize,
    }

    fn frame_stdout(text: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + text.len());
        out.push(1);
        out.extend_from_slice(&[0, 0, 0]);
        out.extend_from_slice(&(text.len() as u32).to_be_bytes());
        out.extend_from_slice(text);
        out
    }

    async fn write_json(stream: &mut tokio::net::UnixStream, status: &str, body: &str) {
        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes()).await;
    }

    fn spawn_mock_docker(
        sock_path: &std::path::Path,
        behavior: MockExecBehavior,
    ) -> (Arc<MockCounters>, tokio::task::JoinHandle<()>) {
        let _ = std::fs::remove_file(sock_path);
        let listener = UnixListener::bind(sock_path).expect("绑定 mock docker socket 失败");
        let counters = Arc::new(MockCounters {
            stop_calls: AtomicUsize::new(0),
            remove_calls: AtomicUsize::new(0),
            exec_finished: AtomicUsize::new(0),
        });
        let c = Arc::clone(&counters);
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let c = Arc::clone(&c);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = match stream.read(&mut buf).await {
                        Ok(n) if n > 0 => n,
                        _ => return,
                    };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("");

                    if method == "POST" && path.starts_with("/containers/create") {
                        write_json(&mut stream, "201 Created", r#"{"Id":"mock-cid","Warnings":[]}"#).await;
                    } else if method == "POST" && path.ends_with("/start") && path.starts_with("/containers/") {
                        write_json(&mut stream, "204 No Content", "").await;
                    } else if method == "GET" && path.starts_with("/containers/") && path.ends_with("/json") {
                        write_json(&mut stream, "200 OK", r#"{"State":{"Running":true}}"#).await;
                    } else if method == "POST" && path.ends_with("/exec") {
                        write_json(&mut stream, "201 Created", r#"{"Id":"mock-exec-1"}"#).await;
                    } else if method == "POST" && path.starts_with("/exec/") && path.ends_with("/start") {
                        let head = "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.docker.raw-stream\r\n\r\n";
                        if stream.write_all(head.as_bytes()).await.is_err() {
                            return;
                        }
                        match behavior {
                            MockExecBehavior::NoisyInfinite => {
                                for idx in 0..100 {
                                    let line = format!("line-{idx}\n");
                                    if stream.write_all(&frame_stdout(line.as_bytes())).await.is_err() {
                                        return;
                                    }
                                    tokio::time::sleep(Duration::from_millis(120)).await;
                                }
                            }
                            MockExecBehavior::SilentHangAfterFirstLine => {
                                let _ = stream.write_all(&frame_stdout(b"booted\n")).await;
                                tokio::time::sleep(Duration::from_secs(30)).await;
                            }
                            MockExecBehavior::SteadyThenSuccess => {
                                for idx in 0..4 {
                                    let line = format!("step-out-{idx}\n");
                                    if stream.write_all(&frame_stdout(line.as_bytes())).await.is_err() {
                                        return;
                                    }
                                    tokio::time::sleep(Duration::from_millis(120)).await;
                                }
                                c.exec_finished.store(1, AtomicOrdering::SeqCst);
                            }
                            MockExecBehavior::StreamEofWhileStillRunning => {
                                // 直接优雅关闭附着流（EOF），同时 wait_exec 保持 Running
                            }
                        }
                    } else if method == "GET" && path.starts_with("/exec/") && path.ends_with("/json") {
                        if c.exec_finished.load(AtomicOrdering::SeqCst) > 0 {
                            write_json(&mut stream, "200 OK", r#"{"Running":false,"ExitCode":0}"#).await;
                        } else {
                            write_json(&mut stream, "200 OK", r#"{"Running":true,"ExitCode":null}"#).await;
                        }
                    } else if method == "POST" && path.contains("/stop") {
                        c.stop_calls.fetch_add(1, AtomicOrdering::SeqCst);
                        write_json(&mut stream, "204 No Content", "").await;
                    } else if method == "DELETE" && path.starts_with("/containers/") {
                        c.remove_calls.fetch_add(1, AtomicOrdering::SeqCst);
                        write_json(&mut stream, "204 No Content", "").await;
                    } else {
                        write_json(&mut stream, "404 Not Found", r#"{"message":"not found"}"#).await;
                    }
                });
            }
        });
        (counters, task)
    }

    fn dummy_container() -> PlanContainer {
        PlanContainer {
            image: "mock:latest".to_string(),
            entrypoint: vec!["/forge-pause".to_string()],
            env: Vec::new(),
            working_dir: "/ws".to_string(),
            user: None,
            labels: Vec::new(),
            host_config: HostConfig::default(),
            stop_grace_secs: 1,
        }
    }

    fn dummy_step() -> PlanStep {
        PlanStep {
            kind: StepKind::Script,
            index: 0,
            argv: vec!["echo".to_string(), "hi".to_string()],
        }
    }

    #[tokio::test]
    async fn mock_plan_enforces_max_run_timeout_and_cleans_up_container() {
        let dir = std::env::temp_dir().join(format!("forge-plan-maxrun-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("docker.sock");
        let (counters, server) = spawn_mock_docker(&sock, MockExecBehavior::NoisyInfinite);
        let api = DockerApi::new(&sock);
        let mut log = VecLog(Vec::new());
        let termination = Arc::new(TerminationLatch::new());

        let outcome = run_plan(
            &api,
            "mock-plan-maxrun",
            &dummy_container(),
            &[dummy_step()],
            &mut log,
            Arc::new(AtomicBool::new(false)),
            ExecutionTimeouts {
                max_run: Duration::from_millis(550),
                idle: Duration::from_secs(5),
                ..ExecutionTimeouts::default()
            },
            Arc::clone(&termination),
        )
        .await;

        server.abort();
        assert_eq!(termination.get(), TerminationReason::ExecutionTimeout);
        assert!(
            matches!(outcome, PlanOutcome::TimedOut { reason: TerminationReason::ExecutionTimeout, .. }),
            "实际: {outcome:?}"
        );
        assert!(counters.stop_calls.load(AtomicOrdering::SeqCst) >= 1, "超时后必须 stop 计划容器");
        assert!(counters.remove_calls.load(AtomicOrdering::SeqCst) >= 1, "超时后必须 rm 计划容器");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn mock_plan_enforces_idle_timeout_and_cleans_up_container() {
        let dir = std::env::temp_dir().join(format!("forge-plan-idle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("docker.sock");
        let (counters, server) = spawn_mock_docker(&sock, MockExecBehavior::SilentHangAfterFirstLine);
        let api = DockerApi::new(&sock);
        let mut log = VecLog(Vec::new());
        let termination = Arc::new(TerminationLatch::new());

        let outcome = run_plan(
            &api,
            "mock-plan-idle",
            &dummy_container(),
            &[dummy_step()],
            &mut log,
            Arc::new(AtomicBool::new(false)),
            ExecutionTimeouts {
                max_run: Duration::from_secs(5),
                idle: Duration::from_millis(450),
                ..ExecutionTimeouts::default()
            },
            Arc::clone(&termination),
        )
        .await;

        server.abort();
        assert_eq!(termination.get(), TerminationReason::IdleTimeout);
        assert!(
            matches!(outcome, PlanOutcome::TimedOut { reason: TerminationReason::IdleTimeout, .. }),
            "实际: {outcome:?}"
        );
        assert!(counters.stop_calls.load(AtomicOrdering::SeqCst) >= 1);
        assert!(counters.remove_calls.load(AtomicOrdering::SeqCst) >= 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn mock_plan_steady_output_resets_idle_and_completes() {
        let dir = std::env::temp_dir().join(format!("forge-plan-steady-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("docker.sock");
        let (counters, server) = spawn_mock_docker(&sock, MockExecBehavior::SteadyThenSuccess);
        let api = DockerApi::new(&sock);
        let mut log = VecLog(Vec::new());
        let termination = Arc::new(TerminationLatch::new());

        // 4 * 120ms = 480ms > idle 320ms，有稳定输出不断续期，应当成功完成
        let outcome = run_plan(
            &api,
            "mock-plan-steady",
            &dummy_container(),
            &[dummy_step()],
            &mut log,
            Arc::new(AtomicBool::new(false)),
            ExecutionTimeouts {
                max_run: Duration::from_secs(5),
                idle: Duration::from_millis(320),
                ..ExecutionTimeouts::default()
            },
            Arc::clone(&termination),
        )
        .await;

        server.abort();
        assert_eq!(termination.get(), TerminationReason::None);
        assert!(matches!(outcome, PlanOutcome::Success { ref steps } if steps.len() == 1), "实际: {outcome:?}");
        assert!(counters.stop_calls.load(AtomicOrdering::SeqCst) >= 1);
        assert!(counters.remove_calls.load(AtomicOrdering::SeqCst) >= 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn mock_plan_stream_eof_while_exec_hangs_still_enforces_idle_timeout() {
        let dir = std::env::temp_dir().join(format!("forge-plan-eof-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("docker.sock");
        let (counters, server) = spawn_mock_docker(&sock, MockExecBehavior::StreamEofWhileStillRunning);
        let api = DockerApi::new(&sock);
        let mut log = VecLog(Vec::new());
        let termination = Arc::new(TerminationLatch::new());

        let outcome = run_plan(
            &api,
            "mock-plan-eof",
            &dummy_container(),
            &[dummy_step()],
            &mut log,
            Arc::new(AtomicBool::new(false)),
            ExecutionTimeouts {
                max_run: Duration::from_secs(5),
                idle: Duration::from_millis(350),
                ..ExecutionTimeouts::default()
            },
            Arc::clone(&termination),
        )
        .await;

        server.abort();
        assert_eq!(termination.get(), TerminationReason::IdleTimeout);
        assert!(matches!(outcome, PlanOutcome::TimedOut { reason: TerminationReason::IdleTimeout, .. }));
        assert!(counters.stop_calls.load(AtomicOrdering::SeqCst) >= 1);
        assert!(counters.remove_calls.load(AtomicOrdering::SeqCst) >= 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
