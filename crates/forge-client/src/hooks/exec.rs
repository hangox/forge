//! 统一钩子的公共执行核：spawn 单步、捕获 stdout/stderr、超时、拼 [`StepResult`]
//! （docs/design/28 §四"client与runner共享已验收的argv/结果/日志/监督原语，不复制两套
//! 执行循环"）。本批只接入 client 槽（`hooks::exec::run_hook` 会被后续的 `client.after`
//! CLI 接线调用，见 `docs/design/28` §五）；runner 两槽的调度/PGID/durable execution
//! （27 号设计）是另一批，这里不涉及。
//!
//! **进程组隔离与 SIGTERM→宽限→SIGKILL 时序照抄
//! `forge-runner::exec::host::HostExecutor` 已经真机验收过的机制**（同一类问题，不发明
//! 第二种形态——§67）：`pre_exec` 里 `setpgid(0, 0)`、取消时 `kill(-pgid, ...)`。
//! **没有跨 crate 复用同一份代码**——forge-client 不依赖 forge-runner（两者是独立部署
//! 单元，client 装在开发者机器上，runner 装在构建机上，不该有依赖关系），这套机制本身
//! 足够小、足够稳定，各自维护一份不算"复制两套执行循环"：复制的是同一个已验证机制，
//! 不是发明第二种。宽限期取同一个数值（10 秒 TERM 宽限、15 秒日志排空宽限），
//! 跟 `host.rs` 自己那句"`LOG_DRAIN_GRACE` 相对 `container.rs` 独立一份——凑巧取值相同
//! 不代表概念上是同一个东西"是同一个先例。

use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use super::supervision::ProcessTree;
use crate::config::project::HookSpec;
use crate::hooks::context::{Context, StepResult};
use crate::ide::events::LogStream;

/// 进程已退出但 stdout/stderr 管道还没读到 EOF 时，最多再等多久——跟
/// `forge-runner::exec::host::LOG_DRAIN_GRACE` 同一个值、同一个理由：孙进程继承 fd 导致
/// 管道迟迟不关闭时，不让整个钩子步骤无限期挂住。
const HOOK_LOG_DRAIN_GRACE: Duration = Duration::from_secs(15);

/// `LogEvent::client` 的 seq——`ideEventSequence` 的不变量要求同一 `source:jobId` 严格
/// 递增；client 恒为 `jobId=null`，键恒为 `client:<local>`，必须整个进程共享同一个计数器，
/// 不能按钩子槽/按步骤各起一个（那样会立刻产生重复 seq，违反不变量）。
/// 钩子是本进程目前唯一产出 `LogEvent::client` 的位置（`ide/events.rs`/`ide/file_sink.rs`
/// 里其余 `LogEvent::client` 调用只在测试里，见那两个模块的文件头/测试注释）——未来若有
/// 第二个生产者，必须复用这个计数器，不能新起一个从 1 开始的第二个计数器。
static CLIENT_LOG_SEQ: AtomicU64 = AtomicU64::new(1);

/// 分配下一个 `LogEvent::client` 的 seq。`pub`——调用方（未来的 `client.after` CLI 接线）
/// 自己组装 `IdeEvent::Log` 时也要用同一个源，不能各自起号。
pub fn next_client_log_seq() -> u64 {
    CLIENT_LOG_SEQ.fetch_add(1, Ordering::Relaxed)
}

/// 一个槽（`on` + `phase`）全部步骤跑完的结果。
#[derive(Debug)]
pub struct HookRunOutcome {
    pub steps: Vec<StepResult>,
    /// `true` 表示这次运行是被外部取消信号（`cancel` token）提前终止的——调用方据此选择
    /// `ExitCode::Canceled`，不是本地失败的退出码（28 号 §四："本地启动失败/非零/超时为6，
    /// 用户取消沿用Canceled"，两条是不同的退出码语义）。派生自 `steps` 里任一步的
    /// `StepResult.canceled`（2026-09-08 复核 F2 之后：这个信号现在落在每一步身上，
    /// 这里只是把"整个槽有没有任何一步被取消"这个聚合结论算出来，不是独立维护的状态）。
    pub canceled: bool,
}

impl HookRunOutcome {
    /// 第一个"没有成功"步骤的下标——**不只看 `exit_code`**：一步即使 `exit_code==Some(0)`，
    /// 只要它是被槽级 deadline 或外部取消信号终止的（`timed_out`/`canceled`），也必须算作
    /// 失败（2026-09-08 复核 F2："超时被子进程 exit 0 洗成功"——子进程收到 TERM 之后完全
    /// 可能体面退出 0，这不代表这一步真的按预期跑完了）。`None` 表示全部步骤都真正成功。
    pub fn first_failure_index(&self) -> Option<usize> {
        self.steps
            .iter()
            .position(|s| s.exit_code != Some(0) || s.timed_out || s.canceled)
    }

    pub fn succeeded(&self) -> bool {
        self.first_failure_index().is_none()
    }
}

/// 单步执行时可能发生的、跟"这一步跑完了但失败"不同性质的错误：这些是执行核自身没能把
/// 步骤跑起来，不产生一条"退出码非 0"的 `StepResult`——压根没有退出码可言。调用方需要把
/// 这类错误跟"步骤执行了但退出码非零"区分开（后者是正常的 `StepResult`，不是 `Err`）。
#[derive(Debug, thiserror::Error)]
pub enum HookExecError {
    #[error("第 {step_index} 步启动失败（argv[0]={program:?}）: {source}")]
    Spawn {
        step_index: u32,
        program: String,
        #[source]
        source: std::io::Error,
    },
    #[error("等待第 {step_index} 步的子进程失败: {source}")]
    Wait {
        step_index: u32,
        #[source]
        source: std::io::Error,
    },
    /// 2026-09-08 复核（第三轮）："checkpoint 失败不能只是 best-effort 继续"——第
    /// `step_index` 步本身已经正常执行完（它的 `StepResult` 是真实、有效的，不是这个错误
    /// 变体想表达的对象），但调用方把它落盘成本地记录（journal 逐步 checkpoint）失败了。
    /// 复核者原话："丢 checkpoint 后下一步已产生外部副作用，再在最终 save 前任何时刻死亡，
    /// 都可能只剩更早的记录；最终成功 save 能修复活到最后那条路径，不能修复崩溃路径"——
    /// journal 逐步落盘的整个价值就是"知道停在哪"，如果落盘失败还放行下一步执行，这个
    /// 承诺在"这一步执行完、下一步开始前"这个本来完全可以安全停下来的窗口里被打了折扣。
    /// 用 `Err` 而不是让调用方的回调返回 `()` 之后自己决定要不要继续——把"停"变成
    /// `run_hook` 循环体本身的义务，不依赖每个调用方都记得在回调里正确处理这件事。
    #[error(
        "第 {step_index} 步已完成，但本地记录（checkpoint）写入失败，为避免继续执行产生无法追踪的外部副作用，已停止后续步骤: {source}"
    )]
    CheckpointPersist {
        step_index: u32,
        #[source]
        source: std::io::Error,
    },
    /// 进程树监督没能建立起来（windows：建 Job Object / 把子进程放进 job 失败）。
    ///
    /// **跟 `Spawn` 分开**：`Spawn` 是"子进程没起来"，这一条是"子进程起来了，但没被管起来"
    /// ——后者如果不报错就继续跑，失败形态是"超时/取消之后后代还在跑"，属于不响的那一类
    /// （docs/design/34 §3.2 点名要求的能力）。分开的原因同 `CheckpointPersist`：两条路径
    /// 的下一步动作不同（一个去查 argv/权限，一个去查系统资源/handle 权限）。
    #[error("第 {step_index} 步的进程树监督初始化失败（{what}），该步骤不会被执行: {source}")]
    Supervision {
        step_index: u32,
        what: String,
        #[source]
        source: std::io::Error,
    },
}

/// 执行 `spec` 的全部步骤，任一步骤首个非零/被信号终止即停止后续步骤
/// （28 号 §四："任一槽首个非零即停止后续步骤；不自动继续主步骤或下一个槽"）。
///
/// - `context`：本次执行位置的事实。是否注入 `FORGE_RESULT_DIR`/`FORGE_JOB_ID` 由
///   `context.result_dir`/`context.job_id` 是否为 `Some` 决定——为 `None` 时**主动清除**
///   继承环境里的同名变量，不是"不设置"（28 号 §三明确这是执行核的职责，不是 `Context`
///   类型自己的职责，见 `hooks/context.rs` 文件头注释）。
/// - `context_file`：调用方已经用 [`Context::write_to_dir`] 写好的路径——这个函数不管
///   文件放在哪个目录，raw/work/result 三层隔离目录的选址属于产物隔离层（28 号 §五.1，
///   尚未接线），不是执行核的职责。
/// - `project_root`：每一步的 cwd（28 号 §二："每步独立进程、固定对应 projectRoot 为cwd"）。
/// - `on_log`：捕获到的每一行 stdout/stderr（已经打好 [`LogStream`] 标签、分配好严格
///   递增的 seq）。这里不直接依赖 `cli::output::Emitter`，让执行核跟 CLI 输出路由解耦。
/// - `on_step_started`/`on_step_finished`：对应 `hook_step_started`/`hook_step_finished`
///   两个 IDE 事件的字段来源，同样不直接依赖 `IdeEvent` 类型，调用方自己组装事件（这两个
///   回调不是"日志"，是钩子步骤生命周期信号，跟 `on_log` 分开传递）。
///
///   🔴 2026-09-08 复核（第三轮）：`on_step_finished` 的返回值从 `()` 改成
///   `Result<(), HookExecError>`——调用方在这里做本地记录（journal 逐步 checkpoint）落盘
///   时，如果落盘失败，返回 `Err` 会让 `run_hook` **立刻停止，不再启动下一步**（`?`
///   在下面循环体里直接短路整个函数）。这不是"这一步失败了"（这一步本身的
///   [`StepResult`] 是真实有效的，回调收到它的时候这一步已经正常跑完）——是"记录这一步
///   结果这件事失败了，而下一步还没启动，此刻是唯一能安全停下来、不产生新副作用的窗口"。
///   复核者原话："丢 checkpoint 后下一步已产生外部副作用，再在最终 save 前任何时刻死亡，
///   都可能只剩更早的记录；最终成功 save 能修复活到最后那条路径，不能修复崩溃路径"——
///   journal 逐步落盘的价值就是"知道停在哪"，checkpoint 失败还放行下一步会让这个价值
///   打折扣，不是可以 best-effort 略过的小事。
/// - `cancel`：调用方（CLI 的 Ctrl-C 处理，跟 `cli/attach.rs`/`cli/run.rs` 里既有的
///   `tokio::signal::ctrl_c()` 用法同一模式）触发时，正在跑的步骤走 TERM→宽限→KILL 的
///   同一套清理路径（跟超时共用 `cancel_process_group`，不发明第二种收尾方式），并停止
///   后续步骤——不产出 `succeeded()==false` 就当成本地失败去报退出码 6，见 `canceled` 字段。
///
/// `#[allow(too_many_arguments)]`：跟 `cli::pull::execute`/`execute_inner` 同一个已有
/// 判断（那两处的 `#[allow]` 旁边有完整理由）——8 个参数各自命名清楚、职责不重叠，真正
/// 的修法是把三个回调收进一个 trait/struct，但那会改变全部调用方的写法，风险大于现在
/// 就做的收益；这里留同样的信号：**这是已知的风格问题，不是"没注意到"**。
#[allow(clippy::too_many_arguments)]
pub async fn run_hook(
    spec: &HookSpec,
    context: &Context,
    context_file: &Path,
    project_root: &Path,
    mut on_log: impl FnMut(LogStream, u64, String),
    mut on_step_started: impl FnMut(u32),
    mut on_step_finished: impl FnMut(&StepResult) -> Result<(), HookExecError>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<HookRunOutcome, HookExecError> {
    let mut steps = Vec::with_capacity(spec.script.len());
    // 28 号 §二原话："每槽timeout默认1800秒……覆盖该槽所有步骤——不是每步单独计时"。
    // 一个绝对 deadline，从这个槽开始执行的那一刻算起、贯穿全部步骤——不是像 2026-09-08
    // 复核 F5 指出的那样，每步各自重新起一个 `timeout_secs` 长的计时器（那等价于把
    // 单槽预算放大成"步数 × timeout_secs"，跟设计文档自己的注释直接冲突）。用
    // `tokio::time::Instant`（单调时钟）而不是 `std::time::Instant` 配 `sleep_until`。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(u64::from(spec.timeout_secs));

    for (index, argv) in spec.script.iter().enumerate() {
        // 单步预算已在配置解析阶段钉死为 32（`MAX_BEFORE_SCRIPT_STEPS`/客户端槽预算池，
        // 见 `config/project.rs::validate_hooks`），不可能溢出 u32——`expect` 而不是悄悄
        // 截断，溢出说明校验层出了洞，应该当场暴露，不是在这里假装处理。
        let step_index =
            u32::try_from(index).expect("钩子步骤数已在配置解析阶段校验过上限，不会溢出 u32");
        on_step_started(step_index);
        let result = run_one_step(
            spec,
            argv,
            project_root,
            context_file,
            context,
            step_index,
            &mut on_log,
            cancel,
            deadline,
        )
        .await?;
        // 2026-09-08 复核（第三轮）：这里的 `?` 是这次改动的核心——checkpoint 失败时
        // `on_step_finished` 返回 `Err`，整个函数立刻返回，`steps.push(result)` 和下一次
        // 循环（下一步 `run_one_step`）都不会发生。此刻上一行 `run_one_step` 已经返回，
        // 没有任何子进程在跑，是真正的可停止边界，不是误杀正在执行的步骤。
        on_step_finished(&result)?;
        // 2026-09-08 复核 F2：停止条件不能只看 exit_code——`timed_out`/`canceled` 任一为
        // true 都必须停（子进程可能在被终止后仍然报出 exit_code=Some(0)，那不代表这一步
        // 真的按预期完成，不能被拿来"洗白"、放行后续步骤）。
        let stop = result.exit_code != Some(0) || result.timed_out || result.canceled;
        steps.push(result);
        if stop {
            break;
        }
    }

    let canceled = steps.iter().any(|s| s.canceled);
    Ok(HookRunOutcome { steps, canceled })
}

#[allow(clippy::too_many_arguments)] // 同上，见 run_hook 上方那段
async fn run_one_step(
    spec: &HookSpec,
    argv: &[String],
    project_root: &Path,
    context_file: &Path,
    context: &Context,
    step_index: u32,
    on_log: &mut impl FnMut(LogStream, u64, String),
    cancel: &tokio_util::sync::CancellationToken,
    deadline: tokio::time::Instant,
) -> Result<StepResult, HookExecError> {
    let started_at = Instant::now();

    // argv 非空、argv[0] 非空/无 NUL 已经在配置解析阶段由 `validate_argv_steps` 校验过
    // （config/project.rs），这里不重复校验，直接信任。
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .current_dir(project_root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // 28 号 §四："client继承本机前台环境"——不 env_clear()，forge 注入的 context
        // 变量覆盖同名继承值，不是替换整个环境。下面三行的 env_remove 必须在任何
        // env(FORGE_RESULT_DIR/FORGE_JOB_ID) 之前执行，保证"before 槽/无 job 时主动清除
        // 继承值"这条语义不被后面的条件分支意外绕开。
        //
        // 🔴 第三个（2026-09-11，docs/client/13 §四 阶段 0.2）：`FORGE_INVOCATION_ID` 是
        // 观察台预分配运行 id 用的，**只在一跳内有意义**——钩子里再调一次 `forge`（这是
        // 钩子最常见的用法之一）会继承同一个值，于是两条运行写进同一个
        // `history/pending/<runId>/`，事件流交错。这里清掉，孙进程就自己生成新 id。
        // 这也是本仓库处理这类"进程间只传一跳"的既有形态（同一处对另外两个变量做过同样的事）。
        .env_remove("FORGE_RESULT_DIR")
        .env_remove("FORGE_JOB_ID")
        .env_remove(crate::clientlog::INVOCATION_ID_ENV)
        .env("FORGE_CONTEXT_FILE", context_file)
        .env("FORGE_PROJECT_ROOT", project_root);
    if let Some(result_dir) = &context.result_dir {
        command.env("FORGE_RESULT_DIR", result_dir);
    }
    if let Some(job_id) = &context.job_id {
        command.env("FORGE_JOB_ID", job_id);
    }

    // 【进程树监督的平台边界，docs/design/34 §3.2】"让这一步的后代进程能被一次终止"这件事
    // 在两个平台上的机制完全不同（unix 进程组 / windows Job Object），但调用序列必须是同
    // 一个：prepare（spawn 前，windows 在这里建 job）→ configure_command（spawn 前）→
    // spawn → adopt（spawn 后立刻）。**顺序不能重排**，具体理由见 `supervision.rs`。
    //
    // `prepare` 放在 spawn **之前**是有意的：windows 侧建 Job Object 失败必须发生在"子进程
    // 已经被启动"之前，否则我们会先启动一个没人管的子进程、再去报错（那时它已经在跑了）。
    let mut tree = ProcessTree::prepare(step_index)?;
    tree.configure_command(&mut command);

    let mut child = command.spawn().map_err(|source| HookExecError::Spawn {
        step_index,
        program: argv[0].clone(),
        source,
    })?;
    // 立刻认领：unix 侧记下 pgid（= pid），windows 侧把子进程放进 job。失败时 `adopt` 自己
    // 会尽力终止这个还没被管起来的子进程，返回 `Err` 让调用方停止这一步。
    tree.adopt(&mut child, &argv[0], step_index)?;
    let pid = child
        .id()
        .expect("刚 spawn 成功、还没被 wait 过的子进程必须有 pid");

    let stdout = child
        .stdout
        .take()
        .expect("spawn 时已经请求 Stdio::piped()");
    let stderr = child
        .stderr
        .take()
        .expect("spawn 时已经请求 Stdio::piped()");
    let (line_tx, mut line_rx) = mpsc::channel::<(LogStream, String)>(256);
    let stdout_task = tokio::spawn(forward_lines(stdout, LogStream::Stdout, line_tx.clone()));
    let stderr_task = tokio::spawn(forward_lines(stderr, LogStream::Stderr, line_tx.clone()));
    drop(line_tx);

    let mut wait_task = tokio::spawn(async move { child.wait().await });
    let mut timed_out = false;
    let mut canceled = false;
    // 2026-09-08 复核 F1："日志 EOF 之后，超时与取消完全失效"——旧实现在 `line_rx.recv()`
    // 收到 `None`（两路日志都读到 EOF）时直接 `break wait_task.await`，那个 `.await` 不经过
    // `select!`，超时/取消分支从那一刻起再也不会被轮询到：如果子进程关掉了 stdout/stderr
    // 之后还继续跑（比如 `exec 1>&- 2>&-; sleep 4`），超时/取消就再也拦不住它。
    // 修法：日志读到 EOF 只翻这个标记位，**不 break**——循环继续走，`line_rx.recv()` 分支
    // 加 `if !logs_done` 守卫避免对一个已经 EOF 的 channel 反复无意义地轮询，但 sleep/
    // cancel/wait_task 三条分支照常参与仲裁，直到进程真的退出（`result = &mut wait_task`
    // 分支）才是这个循环唯一的出口。
    let mut logs_done = false;

    // 日志排空与进程退出/超时/取消并发进行，跟 `host.rs::run` 同一套判据：谁先完成谁主导，
    // 进程先退出时给日志一个有界宽限期去 flush 剩余缓冲行；超时/取消分支只负责发信号，
    // 不提前 `break`——继续走同一条"进程退出→排空日志→拿 exit_status"的正常路径，
    // SIGKILL 后 `wait()` 很快会返回，不会无限等。
    let exit_status = loop {
        tokio::select! {
            line = line_rx.recv(), if !logs_done => {
                match line {
                    Some((stream, text)) => on_log(stream, next_client_log_seq(), text),
                    None => { logs_done = true; }
                }
            }
            () = tokio::time::sleep_until(deadline), if !timed_out && !canceled => {
                timed_out = true;
                on_log(
                    LogStream::Stderr,
                    next_client_log_seq(),
                    format!("[forge] 第 {step_index} 步超时（整槽限制 {}s，覆盖该槽全部步骤），已终止", spec.timeout_secs),
                );
                tree.terminate().await;
            }
            () = cancel.cancelled(), if !timed_out && !canceled => {
                canceled = true;
                on_log(
                    LogStream::Stderr,
                    next_client_log_seq(),
                    format!("[forge] 第 {step_index} 步被取消，已终止"),
                );
                tree.terminate().await;
            }
            result = &mut wait_task => {
                if !logs_done {
                    let drain = async {
                        while let Some((stream, text)) = line_rx.recv().await {
                            on_log(stream, next_client_log_seq(), text);
                        }
                    };
                    if tokio::time::timeout(HOOK_LOG_DRAIN_GRACE, drain).await.is_err() {
                        tracing::warn!(pid, tree = %tree.describe(), step_index, "钩子步骤已退出但日志流在宽限期内未 EOF（疑似孙进程继承 fd），日志可能被截断");
                    }
                }
                break result
                    .map_err(|source| HookExecError::Wait { step_index, source: std::io::Error::other(source) })?
                    .map_err(|source| HookExecError::Wait { step_index, source })?;
            }
        }
    };

    for (name, mut task) in [("stdout", stdout_task), ("stderr", stderr_task)] {
        if tokio::time::timeout(HOOK_LOG_DRAIN_GRACE, &mut task)
            .await
            .is_err()
        {
            task.abort();
            tracing::warn!(
                pid,
                source = name,
                step_index,
                "钩子步骤日志转发任务在宽限期内未退出，已 abort"
            );
        }
    }

    // 2026-09-08 复核 F3："正常成功不清后台"——主进程正常退出（不是超时/取消触发的终止）
    // 时，必须检查"这棵树里还有没有存活的其它成员"（比如脚本自己 `sleep 90 &` 出去的
    // 后台进程），否则留下泄漏。
    //
    // 平台差异收在 `supervision` 里：unix 是 `kill(-pgid, 0)` 探活（组空时立刻 ESRCH，
    // 不额外花时间——正因如此不能对每一次正常成功都无条件走完整套 TERM→宽限→KILL），
    // windows 是查 job 的 `ActiveProcesses`。
    //
    // ⚠️ 这里**只处理"这一步正常结束了"这一条路径**。更深的两个缺口（父进程被 SIGKILL
    // 时代代无人清理、unix 的 PID 复用窗口）如实记在 `supervision/unix.rs` 的文件头，
    // 其中第一条在 windows 上由 `KILL_ON_JOB_CLOSE` 覆盖、第二条在 windows 上不存在
    // （那里认的是 job 句柄，不是可被复用的数字）。
    if !timed_out && !canceled {
        tree.reap_survivors().await;
    }

    let duration_ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    // 【"不伪造 0/1"】超时/取消那两条分支会调 `tree.terminate()`，而 Windows 的
    // `TerminateJobObject` 会把我们给的终止码**写进子进程的退出码**里 ⇒ 不规范化的话，
    // `exit_code` 会以 `Some(1)`（旧实现）这种形态冒充"脚本自己失败"。契约原文在
    // `ide/events.rs` 的 `HookStepFinishedEvent::exit_code`："因信号终止、spawn 失败等原因
    // 拿不到真实退出码时为 `None`，不伪造 0/1"。
    //
    // ⚠️ `we_terminated` **只是判据的一半**：另一半是"拿到的码确实是我们写进去的那个"。
    // 竞争情形（超时/取消与"脚本自己正好在那一刻退出"同时发生，`select!` 随机选一条分支）
    // 拿到的是**它自己的**码，必须如实上报——unix 侧有测试刻意钉着 `Some(0)+timed_out` 这个
    // 组合，别把它一起洗掉。判据与单测在 `supervision::job_policy`。
    let we_terminated = timed_out || canceled;
    let exit_code = tree.normalize_observed_exit_code(exit_status.code(), we_terminated);
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt;
        exit_status.signal()
    };
    #[cfg(not(unix))]
    let signal = None;

    Ok(StepResult {
        on: spec.on,
        phase: spec.phase,
        step_index,
        exit_code,
        signal,
        duration_ms,
        result_dir: context.result_dir.clone(),
        timed_out,
        canceled,
    })
}

/// 逐行转发一个管道到 `tx`，带上它是哪路（stdout/stderr）——跟
/// `forge-runner::exec::logs::forward_lines` 是同一个读取模式（`BufReader::lines()` 循环
/// 到 EOF/错误），但**不复用它的输出形状**：那边把 source 揉进一个字符串前缀
/// （`"[stdout] ..."`），这里需要 [`LogStream`] 作为结构化字段进最终的 `LogEvent`，
/// 揉进文本会丢失这个信息，所以独立写一份而不是改造那边的签名（改了会影响 runner 侧
/// 现有调用点的输出格式）。
async fn forward_lines<R>(reader: R, stream: LogStream, tx: mpsc::Sender<(LogStream, String)>)
where
    R: AsyncRead + Unpin,
{
    let mut lines = BufReader::new(reader).lines();
    loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                if tx.send((stream, line)).await.is_err() {
                    break;
                }
            }
            Ok(None) => break,
            Err(error) => {
                let _ = tx
                    .send((stream, format!("[forge] 日志读取失败: {error}")))
                    .await;
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::project::{HookOn, HookPhase};
    use crate::hooks::context::{ArtifactState, Context};

    fn test_context(result_dir: Option<&str>, job_id: Option<&str>) -> Context {
        Context {
            schema_version: crate::hooks::context::CONTEXT_SCHEMA_VERSION,
            on: HookOn::Client,
            phase: if result_dir.is_some() {
                HookPhase::After
            } else {
                HookPhase::Before
            },
            task_name: Some("hooks-exec-test".into()),
            invocation_id: "inv_test".into(),
            attempt_id: "att_test".into(),
            job_id: job_id.map(str::to_string),
            execution_id: None,
            project_root: "/tmp".into(),
            preceding_result: None,
            artifacts: vec![],
            artifact_state: if result_dir.is_some() {
                ArtifactState::Verified
            } else {
                ArtifactState::None
            },
            result_dir: result_dir.map(str::to_string),
            plan_digest: "sha256:test".into(),
        }
    }

    fn spec(on: HookOn, phase: HookPhase, script: Vec<Vec<&str>>, timeout_secs: u32) -> HookSpec {
        HookSpec {
            on,
            phase,
            script: script
                .into_iter()
                .map(|argv| argv.into_iter().map(str::to_string).collect())
                .collect(),
            plugin: None,
            action: None,
            timeout_secs,
        }
    }

    /// `ps -o stat=` 的原始状态列（macOS/Linux 的 `ps` 都支持这个字段，语义一致：
    /// `Z` 开头是僵尸）。查不到该 pid 时返回 `None`——这本身也是"进程确实不在了"的
    /// 一种表现，跟"查到了但是 Z"是同一个结论的两种路径，调用方（`process_truly_gone`）
    /// 统一处理，这个函数只负责如实报告原始输出，不在这里下结论（§91："探针一律原始
    /// 事实 + 结论并排打印"）。
    fn ps_stat(pid: i32) -> Option<String> {
        let out = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let stat = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if stat.is_empty() { None } else { Some(stat) }
    }

    /// 进程"确实已经死了"——不是"进程表里查不到"这一种情况，僵尸（已死但还没被父进程/
    /// init reap）也算数。`kill(pid, 0)` 单独用会把僵尸误判成"还活着"（U10 点名的坑，
    /// 见调用点注释），这里用 `ps` 的状态列做区分：`ps` 查不到该 pid ⇒ 真没了；
    /// 查到但状态以 `Z` 开头 ⇒ 僵尸，同样算作"死了"；查到且不是 `Z` ⇒ 还在真正运行。
    fn process_truly_gone(pid: i32) -> bool {
        match ps_stat(pid) {
            None => true,
            Some(stat) => stat.starts_with('Z'),
        }
    }

    fn temp_project_root(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "forge-hooks-exec-test-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 反证 §㊸ 那句自查：一个"永远只跑第一步就停"的更笨实现，不该通过这条测试——
    /// 所以这里既要看到第一步成功执行、第二步失败并停止，**也要看到第三步压根没有
    /// 对应的 StepResult**（不是"第三步跑了但被忽略"）。
    #[test]
    fn run_hook_首个非零退出即停止后续步骤_第三步不会出现在结果里() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let root = temp_project_root("stop-on-failure");
            let ctx = test_context(None, None);
            let context_file = ctx.write_to_dir(&root.join("ctx")).unwrap();
            let s = spec(
                HookOn::Client,
                HookPhase::Before,
                vec![
                    vec!["sh", "-c", "exit 0"],
                    vec!["sh", "-c", "exit 7"],
                    vec!["sh", "-c", "exit 0"],
                ],
                30,
            );

            let mut started = vec![];
            let mut finished = vec![];
            let outcome = run_hook(
                &s,
                &ctx,
                &context_file,
                &root,
                |_stream, _seq, _line| {},
                |idx| started.push(idx),
                |result| {
                    finished.push(result.step_index);
                    Ok(())
                },
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();

            assert_eq!(started, vec![0, 1], "第三步不该被启动");
            assert_eq!(finished, vec![0, 1]);
            assert_eq!(
                outcome.steps.len(),
                2,
                "第三步不该出现在结果里，不是跑了但被忽略"
            );
            assert_eq!(outcome.steps[0].exit_code, Some(0));
            assert_eq!(outcome.steps[1].exit_code, Some(7));
            assert_eq!(outcome.first_failure_index(), Some(1));
            assert!(!outcome.succeeded());

            std::fs::remove_dir_all(&root).ok();
        });
    }

    /// 2026-09-08 复核（第三轮）："checkpoint 失败必须阻止下一步启动"——`on_step_finished`
    /// 返回 `Err` 时，`run_hook` 必须在启动下一步之前就停下，不能"记一下失败继续跑"。
    /// 跟上面那条"首个非零退出即停止"同一个判据：不能只看"最终结果里第二步不存在"，
    /// 还要看**第二步真的从来没有被启动过**（`started` 里不该出现它的下标）——一个
    /// "跑了第二步、但结果被吞掉"的更笨实现，同样能通过"第二步不在最终 steps 里"这条
    /// 弱一点的检查。
    #[test]
    fn run_hook_on_step_finished返回err时立刻停止_下一步从未被启动() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let root = temp_project_root("checkpoint-stop");
            let ctx = test_context(None, None);
            let context_file = ctx.write_to_dir(&root.join("ctx")).unwrap();
            // 两步都会正常成功退出——如果 checkpoint 失败没有真的拦住下一步，第二步会
            // 正常执行完并出现在 started/finished 里，这条测试就抓不到回归。
            let s = spec(
                HookOn::Client,
                HookPhase::Before,
                vec![vec!["sh", "-c", "exit 0"], vec!["sh", "-c", "exit 0"]],
                30,
            );

            let mut started = vec![];
            let err = run_hook(
                &s,
                &ctx,
                &context_file,
                &root,
                |_stream, _seq, _line| {},
                |idx| started.push(idx),
                // 第一次调用（对应第 0 步）就返回 Err，模拟"这一步真的跑完了，但落盘
                // 失败"——不依赖真实磁盘故障，直接注入失败，让这条测试只测
                // `run_hook` 循环体本身的反应，不掺进"怎么让磁盘写失败"这个不相关的
                // 变量。
                |result| {
                    Err(HookExecError::CheckpointPersist {
                        step_index: result.step_index,
                        source: std::io::Error::other("模拟的 checkpoint 落盘失败"),
                    })
                },
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap_err();

            assert_eq!(
                started,
                vec![0],
                "第二步不该被启动——checkpoint 失败必须在下一步开始之前拦住，不是跑完再说"
            );
            match err {
                HookExecError::CheckpointPersist { step_index, .. } => {
                    assert_eq!(step_index, 0, "错误必须指向真正失败的那一步")
                }
                other => panic!("期望 CheckpointPersist，实际是 {other:?}"),
            }

            std::fs::remove_dir_all(&root).ok();
        });
    }

    #[test]
    fn run_hook_捕获stdout与stderr并打好stream标签_seq严格递增() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let root = temp_project_root("capture-streams");
            let ctx = test_context(None, None);
            let context_file = ctx.write_to_dir(&root.join("ctx")).unwrap();
            let s = spec(
                HookOn::Client,
                HookPhase::Before,
                vec![vec!["sh", "-c", "echo out-line; echo err-line 1>&2"]],
                30,
            );

            let mut lines: Vec<(LogStream, u64, String)> = vec![];
            run_hook(
                &s,
                &ctx,
                &context_file,
                &root,
                |stream, seq, line| lines.push((stream, seq, line)),
                |_| {},
                |_| Ok(()),
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();

            assert_eq!(
                lines.len(),
                2,
                "应该捕获到两行（顺序不保证，stdout/stderr 并发读取）"
            );
            assert!(
                lines
                    .iter()
                    .any(|(s, _, l)| *s == LogStream::Stdout && l == "out-line")
            );
            assert!(
                lines
                    .iter()
                    .any(|(s, _, l)| *s == LogStream::Stderr && l == "err-line")
            );
            // 全局计数器：不断言起始值（跟其它并行测试共享同一个静态计数器），只断言
            // 组内严格递增——这正是 ideEventSequence 对 `client:<local>` 键的真实不变量。
            assert!(
                lines[1].1 > lines[0].1 || lines[0].1 > lines[1].1,
                "两行 seq 不应相等"
            );
            assert_ne!(lines[0].1, lines[1].1);

            std::fs::remove_dir_all(&root).ok();
        });
    }

    #[test]
    fn run_hook_result_dir跟随context_after有before无() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let root = temp_project_root("result-dir");

            // before：result_dir=None。
            let ctx_before = test_context(None, None);
            let ctx_file_before = ctx_before.write_to_dir(&root.join("ctx-before")).unwrap();
            let s_before = spec(
                HookOn::Client,
                HookPhase::Before,
                vec![vec!["sh", "-c", "exit 0"]],
                30,
            );
            let outcome_before = run_hook(
                &s_before,
                &ctx_before,
                &ctx_file_before,
                &root,
                |_, _, _| {},
                |_| {},
                |_| Ok(()),
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();
            assert_eq!(outcome_before.steps[0].result_dir, None);

            // after：result_dir=Some(...)，且值原样透传进 StepResult。
            let ctx_after = test_context(Some("/tmp/forge-hook-result"), Some("job_test123"));
            let ctx_file_after = ctx_after.write_to_dir(&root.join("ctx-after")).unwrap();
            let s_after = spec(
                HookOn::Client,
                HookPhase::After,
                vec![vec!["sh", "-c", "exit 0"]],
                30,
            );
            let outcome_after = run_hook(
                &s_after,
                &ctx_after,
                &ctx_file_after,
                &root,
                |_, _, _| {},
                |_| {},
                |_| Ok(()),
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();
            assert_eq!(
                outcome_after.steps[0].result_dir.as_deref(),
                Some("/tmp/forge-hook-result")
            );

            std::fs::remove_dir_all(&root).ok();
        });
    }

    /// 验证 `FORGE_CONTEXT_FILE`/`FORGE_PROJECT_ROOT` 始终注入，`FORGE_RESULT_DIR`/
    /// `FORGE_JOB_ID` 只在 `context` 里有值时才出现——**这条没有验证"继承环境里恰好也有
    /// 同名变量时会被主动清掉"这个更强命题**（那需要污染当前测试进程的全局 env，
    /// `std::env::set_var` 在并行跑的测试之间是数据竞争风险，本仓库当前没有先例这么做；
    /// 留到 client.after 真实 CLI 接线之后、用子进程级别注入 env 到 `forge` 二进制本身
    /// 去测，跟 `tests/machine_output.rs` 现有模式一致，不用碰当前进程的 env）。
    #[test]
    fn run_hook_按context是否有值注入或省略result_dir与job_id环境变量() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let root = temp_project_root("env-vars");
            let script = "printf '%s|%s|%s|%s' \"$FORGE_CONTEXT_FILE\" \"$FORGE_PROJECT_ROOT\" \"${FORGE_RESULT_DIR:-<unset>}\" \"${FORGE_JOB_ID:-<unset>}\"";

            // before：result_dir/job_id 均 None ⇒ 子进程看到 <unset>。
            let ctx_before = test_context(None, None);
            let ctx_file_before = ctx_before.write_to_dir(&root.join("ctx-before")).unwrap();
            let s_before = spec(HookOn::Client, HookPhase::Before, vec![vec!["sh", "-c", script]], 30);
            let mut out_before = String::new();
            run_hook(
                &s_before,
                &ctx_before,
                &ctx_file_before,
                &root,
                |stream, _, line| {
                    if stream == LogStream::Stdout {
                        out_before.push_str(&line);
                    }
                },
                |_| {},
                |_| Ok(()),
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();
            let parts: Vec<&str> = out_before.split('|').collect();
            assert_eq!(parts[0], ctx_file_before.to_str().unwrap());
            assert_eq!(parts[1], root.to_str().unwrap());
            assert_eq!(parts[2], "<unset>", "before 槽不该看到 FORGE_RESULT_DIR");
            assert_eq!(parts[3], "<unset>", "无 job 时不该看到 FORGE_JOB_ID");

            // after：result_dir/job_id 均 Some ⇒ 子进程看到真实值。
            let ctx_after = test_context(Some("/tmp/forge-hook-result"), Some("job_test123"));
            let ctx_file_after = ctx_after.write_to_dir(&root.join("ctx-after")).unwrap();
            let s_after = spec(HookOn::Client, HookPhase::After, vec![vec!["sh", "-c", script]], 30);
            let mut out_after = String::new();
            run_hook(
                &s_after,
                &ctx_after,
                &ctx_file_after,
                &root,
                |stream, _, line| {
                    if stream == LogStream::Stdout {
                        out_after.push_str(&line);
                    }
                },
                |_| {},
                |_| Ok(()),
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();
            let parts: Vec<&str> = out_after.split('|').collect();
            assert_eq!(parts[2], "/tmp/forge-hook-result");
            assert_eq!(parts[3], "job_test123");

            std::fs::remove_dir_all(&root).ok();
        });
    }

    /// 核心安全属性：超时后真的能杀掉整棵进程树，不只是杀了直接子进程留下孤儿。
    /// 照抄 `forge-runner::exec::host::cancel_process_group_kills_a_sigterm_resistant_
    /// grandchild_not_just_the_direct_child` 的技术——构造一个**刻意抵抗 SIGTERM**的
    /// 孙进程（shell 自己和它 fork 出的 sleep 都 `trap '' TERM`）：如果孙进程默认会被
    /// SIGTERM 杀死，这条测试就分不清"是 `-pgid` 传播起了作用"还是"孙进程自己响应了
    /// 信号，跟 pgid 传播无关"。
    ///
    /// ⚠️ 这条测试真实等待 `timeout_secs`（1s）+ `HOOK_TERM_GRACE`（10s）——`
    /// cancel_process_group` 对宽限期是无条件 sleep，时间成本不可避免，换来的是一个
    /// 真正验证了信号传播机制的断言，而不是侥幸蒙混过去。
    // 【unix-only，不是「跳过一条可以跨平台的用例」】这条验的是 unix 信号语义本身：
    // SIGTERM 被脚本 trap 掉 ⇒ 必须升级到 SIGKILL；以及 `kill(pid, 0)` 探活子进程是否
    // 真的死了。Windows 上没有信号这一层（见 `supervision.rs` 文件头那张差异表），
    // 对应的验收是「Job 里的活跃进程数为 0」，属于 docs/design/34 §5.2 第 7 项的 Windows
    // 原生测试，不能用这条代替。
    #[cfg(unix)]
    #[test]
    fn run_hook_超时后真的杀死抵抗sigterm的孙进程_不只是直接子进程() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let root = temp_project_root("timeout-kills-grandchild");
            let pid_file = root.join("grandchild.pid");

            let script = format!(
                "trap '' TERM; (trap '' TERM; exec sleep 300) & echo $! > {}; wait",
                pid_file.display()
            );
            let ctx = test_context(None, None);
            let context_file = ctx.write_to_dir(&root.join("ctx")).unwrap();
            // timeout_secs=1：几乎立刻触发超时分支，测试的是超时之后的 kill 时序，
            // 不是想验证 1 秒这个数字本身。
            let s = spec(
                HookOn::Client,
                HookPhase::Before,
                vec![vec!["sh", "-c", &script]],
                1,
            );

            let mut lines = vec![];
            let outcome = run_hook(
                &s,
                &ctx,
                &context_file,
                &root,
                |stream, _, line| lines.push((stream, line)),
                |_| {},
                |_| Ok(()),
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();

            assert_eq!(outcome.steps.len(), 1);
            // 抵抗 SIGTERM ⇒ 最终必须是 SIGKILL(9) 而不是自愿退出。
            assert_eq!(outcome.steps[0].exit_code, None, "被信号杀死不应有退出码");
            assert_eq!(
                outcome.steps[0].signal,
                Some(libc::SIGKILL),
                "应该是被 SIGKILL 终止的（SIGTERM 被 trap 掉了）"
            );
            assert!(
                lines
                    .iter()
                    .any(|(s, l)| *s == LogStream::Stderr && l.contains("超时")),
                "应该有一条可见的超时诊断日志，不能是静默 kill"
            );

            // 等 pid 文件出现——孙进程写自己的 pid 这一步理应发生在 run_hook 返回之前
            // （wait 已经收尾），但轮询一下更稳，避免文件系统可见性的边缘时序。
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let grandchild_pid: i32 = loop {
                if let Ok(content) = std::fs::read_to_string(&pid_file)
                    && let Ok(pid) = content.trim().parse::<i32>()
                {
                    break pid;
                }
                if std::time::Instant::now() >= deadline {
                    panic!("等待孙进程写 pid 文件超时");
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            };

            // 反证：确认孙进程确实曾经存在过、且现在已经不在了（不是"从来没起来过"这种
            // 更笨的假通过——§㊸）。孙进程自己写下了 pid，能读到这个文件已经说明它启动过；
            // 这里再确认它现在真的死了。
            //
            // 🔴 不能只用 `kill(pid, 0)` 判定——U10 明确点名"不用 zombie 存在冒充活进程"：
            // 进程被杀死到被父进程/init 收尸（reap）之间有一个短暂窗口，这段时间里它是
            // 僵尸（已死但进程表条目还在），`kill(pid, 0)` 在僵尸身上同样返回成功（信号 0
            // 只查"进程表里还有没有这个条目"，不区分僵尸/存活）——如果只查这一项，"进程
            // 表条目还在"会被误读成"进程还在真正执行"，而这正是 U10 要防的那类假阴性。
            // 用 `ps -o stat=` 的状态列区分：`Z` 前缀才是僵尸，僵尸也算作"确实已经死了"，
            // 不是"还在跑"；短暂轮询给 reap 一点时间，而不是单次判定就下结论。
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                if process_truly_gone(grandchild_pid) {
                    break;
                }
                if std::time::Instant::now() >= deadline {
                    let state = ps_stat(grandchild_pid);
                    panic!("孙进程 {grandchild_pid} 5 秒后仍未确认死亡（ps state={state:?}）");
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }

            std::fs::remove_dir_all(&root).ok();
        });
    }

    /// **Windows 版「超时后真的杀死孙进程」**——跟上面那条 unix 测试验的是同一件事，机制
    /// 完全不同（Job Object 级联终止，没有信号可"抵抗"），且走的是**真实 `run_hook()` 全链路**
    /// （`cli/pull.rs::run_client_after_hook` 生产上调的正是这个函数），不是只测
    /// `ProcessTree::terminate()` 本身——那条已经在 `hooks/supervision/windows.rs::
    /// a_job_terminated_child_reports_no_exit_code` 覆盖。这里额外证明的是**接到这一层之后
    /// 的值**：`run_hook()` 的 deadline 分支真的触发了、孙进程真的被级联杀掉、
    /// `StepResult.exit_code`（`ide/events.rs::HookStepFinishedEvent::exit_code` 最终拿到的
    /// 正是这个值）经过完整 `select!` 循环之后仍然是 `None`，不是被 `TerminateJobObject`
    /// 写进子进程退出码的终止码冒充成"脚本自己失败了"。
    ///
    /// fixture 与 `supervision.rs` Windows fixture 同一份教训（真机 job 2088071）：孙进程
    /// 必须自己写 `started` 标记（不能由主脚本代写，否则"孙进程没起来"与"孙进程被杀了"在
    /// 断言上恒真同形）；两个脚本都落成真实 `.bat` 文件，不走 `cmd /c "<内联体>"`（那条路上
    /// 的引号/路径规则正是真机报 "Windows filename syntax incorrect" 的地方）。
    // 【windows-only，不是「跳过一条可以跨平台的用例」】：跟上面 unix 那条同理，这条验的是
    // Windows 自己的进程管理机制（Job Object 级联终止），不是信号语义。
    #[cfg(windows)]
    #[tokio::test]
    async fn windows_run_hook_超时后真的通过job_object杀死孙进程_exit_code规范为none() {
        let root = temp_project_root("windows-timeout-kills-grandchild");
        let started = root.join("grandchild-started");
        let late = root.join("grandchild-survived");

        let grandchild = root.join("grandchild.bat");
        std::fs::write(
            &grandchild,
            format!(
                "@echo off\r\necho x > \"{}\"\r\nping -n 4 127.0.0.1 >nul\r\necho x > \"{}\"\r\n",
                started.display(),
                late.display(),
            ),
        )
        .expect("写孙进程脚本失败");
        let main = root.join("main.bat");
        std::fs::write(
            &main,
            format!(
                "@echo off\r\nstart \"\" /b \"{}\"\r\nping -n 61 127.0.0.1 >nul\r\n",
                grandchild.display(),
            ),
        )
        .expect("写主脚本失败");

        let ctx = test_context(None, None);
        let context_file = ctx.write_to_dir(&root.join("ctx")).unwrap();
        let main_str = main.to_str().expect("测试临时路径必须是合法 UTF-8");
        // timeout_secs=2：给 cmd → start /b → 孙进程真正起来留一点余量（比 unix 那条的 1s
        // 稍长——Windows 上"起一个 cmd 再起一个 cmd"天然比 unix fork 慢一些），测的是
        // 超时之后的 kill 时序，不是想验证这个数字本身。
        let s = spec(
            HookOn::Client,
            HookPhase::Before,
            vec![vec!["cmd", "/c", main_str]],
            2,
        );

        let mut lines = vec![];
        let outcome = run_hook(
            &s,
            &ctx,
            &context_file,
            &root,
            |stream, _, line| lines.push((stream, line)),
            |_| {},
            |_| Ok(()),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();

        assert_eq!(outcome.steps.len(), 1);
        assert!(outcome.steps[0].timed_out, "应该判定为超时");
        assert!(!outcome.steps[0].canceled, "不应该被误判为取消");
        assert_eq!(
            outcome.steps[0].exit_code, None,
            "被 Job Object 终止的步骤必须报 exit_code=None（ide/events.rs 契约：因信号终止/\
             拿不到真实退出码时为 None，不伪造 0/1）——TerminateJobObject 会把我们给的终止码写进\
             子进程退出码，不规范化就会冒充脚本自己的失败码"
        );
        assert_eq!(
            outcome.steps[0].signal, None,
            "windows 上没有 unix 信号语义，恒为 None"
        );
        assert!(
            lines
                .iter()
                .any(|(s, l)| *s == LogStream::Stderr && l.contains("超时")),
            "应该有一条可见的超时诊断日志，不能是静默 kill"
        );

        // 孙进程真的起来过——不是"它从来没起来所以自然没有 late"这种更笨的假通过（§㊸，
        // 与 supervision.rs 里 job 2088071 教出来的那条正对照同一个理由）。
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if started.exists() {
                break;
            }
            if std::time::Instant::now() >= deadline {
                panic!("等待孙进程写 started 标记超时——fixture 没跑起来，不能证明是终止生效");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // 反证：孙进程本应在 started 之后约 3 秒写 late；`run_hook` 在 2s 超时时已经
        // terminate 了整棵 job，孙进程理应死透，等够时间之后 late 必须不存在。
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert!(
            !late.exists(),
            "孙进程在 run_hook 超时终止之后仍然写出了 {}——Job Object 没有级联杀掉孙进程，\
             只杀了直接子进程",
            late.display()
        );

        std::fs::remove_dir_all(&root).ok();
    }

    /// **Windows 版「取消后真的杀死孙进程」**——跟下面 unix 那条
    /// `run_hook_收到取消信号后真的杀死进程组_且outcome标记为canceled不是超时` 验的是同一件事：
    /// `cancel` 信号与"超时"共用同一条 `tree.terminate()`，但对调用方必须可区分
    /// （`outcome.canceled=true`、`timed_out=false`），且必须真的在取消触发后很快终止，
    /// 不是傻等到 `timeout_secs` 上限才被"顺便"判定成功。
    #[cfg(windows)]
    #[tokio::test]
    async fn windows_run_hook_取消后真的通过job_object杀死孙进程_exit_code规范为none() {
        let root = temp_project_root("windows-cancel-kills-grandchild");
        let started = root.join("grandchild-started");
        let late = root.join("grandchild-survived");

        let grandchild = root.join("grandchild.bat");
        std::fs::write(
            &grandchild,
            format!(
                "@echo off\r\necho x > \"{}\"\r\nping -n 4 127.0.0.1 >nul\r\necho x > \"{}\"\r\n",
                started.display(),
                late.display(),
            ),
        )
        .expect("写孙进程脚本失败");
        let main = root.join("main.bat");
        std::fs::write(
            &main,
            format!(
                "@echo off\r\nstart \"\" /b \"{}\"\r\nping -n 61 127.0.0.1 >nul\r\n",
                grandchild.display(),
            ),
        )
        .expect("写主脚本失败");

        let ctx = test_context(None, None);
        let context_file = ctx.write_to_dir(&root.join("ctx")).unwrap();
        let main_str = main.to_str().expect("测试临时路径必须是合法 UTF-8");
        // timeout_secs 故意设得很大（60s）——理由跟 unix 那条一样：如果这条测试因为"没走
        // 取消分支、退化成傻等超时"而通过，运行时长本身会暴露这个退化（下面的 elapsed 断言）。
        let s = spec(
            HookOn::Client,
            HookPhase::Before,
            vec![vec!["cmd", "/c", main_str]],
            60,
        );

        let cancel = tokio_util::sync::CancellationToken::new();
        let cancel_clone = cancel.clone();
        // 800ms 后触发取消——给孙进程真正起来的时间（cmd 起 cmd 起 .bat 天然比 unix fork
        // 慢），不是在"还没来得及跑"就取消。
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(800)).await;
            cancel_clone.cancel();
        });

        let started_at = Instant::now();
        let mut lines = vec![];
        let outcome = run_hook(
            &s,
            &ctx,
            &context_file,
            &root,
            |stream, _, line| lines.push((stream, line)),
            |_| {},
            |_| Ok(()),
            &cancel,
        )
        .await
        .unwrap();
        let elapsed = started_at.elapsed();

        assert!(
            outcome.canceled,
            "outcome.canceled 必须为 true——不能让调用方误判成本地失败/超时"
        );
        assert_eq!(outcome.steps.len(), 1);
        assert!(!outcome.steps[0].timed_out, "不应该被误判为超时");
        assert_eq!(
            outcome.steps[0].exit_code, None,
            "被 Job Object 终止的步骤必须报 exit_code=None"
        );
        assert_eq!(
            outcome.steps[0].signal, None,
            "windows 上没有 unix 信号语义，恒为 None"
        );
        assert!(
            lines
                .iter()
                .any(|(s, l)| *s == LogStream::Stderr && l.contains("取消")),
            "应该有一条可见的取消诊断日志，不能是静默 kill"
        );
        // 反证：真的走了取消分支，不是傻等到 60s 超时上限——Windows 没有 TERM 宽限期
        // （TerminateJobObject 是无宽限的强制终止，见 supervision.rs 文件头差异表），给个
        // 远小于 60s、但仍有余量的上限。
        assert!(
            elapsed < Duration::from_secs(15),
            "应该在取消触发后很快结束，不该等到 60s 的超时上限（实际耗时 {elapsed:?}）"
        );

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if started.exists() {
                break;
            }
            if std::time::Instant::now() >= deadline {
                panic!("等待孙进程写 started 标记超时——fixture 没跑起来，不能证明是终止生效");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert!(
            !late.exists(),
            "孙进程在取消终止之后仍然写出了 {}——Job Object 没有级联杀掉孙进程",
            late.display()
        );

        std::fs::remove_dir_all(&root).ok();
    }

    /// 核心区分：取消跟超时共用同一套 TERM→宽限→KILL 机制（cancel_process_group），
    /// 但对调用方而言必须是可区分的信号——`HookRunOutcome.canceled` 必须为 true，
    /// 不能让调用方把"用户 Ctrl-C"误判成"本地启动失败/超时"（28 号 §四："用户取消沿用
    /// Canceled"，团队要求这条不能被退化成 6）。
    // 【unix-only，不是「跳过一条可以跨平台的用例」】这条验的是 unix 信号语义本身：
    // SIGTERM 被脚本 trap 掉 ⇒ 必须升级到 SIGKILL；以及 `kill(pid, 0)` 探活子进程是否
    // 真的死了。Windows 上没有信号这一层（见 `supervision.rs` 文件头那张差异表），
    // 对应的验收是「Job 里的活跃进程数为 0」，属于 docs/design/34 §5.2 第 7 项的 Windows
    // 原生测试，不能用这条代替。
    #[cfg(unix)]
    #[test]
    fn run_hook_收到取消信号后真的杀死进程组_且outcome标记为canceled不是超时() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let root = temp_project_root("cancel");
            let ctx = test_context(None, None);
            let context_file = ctx.write_to_dir(&root.join("ctx")).unwrap();
            let pid_file = root.join("child.pid");
            // timeout_secs 故意设得很大（60s）——如果这条测试因为"没走取消分支、退化成
            // 傻等超时"而通过，运行时长本身会暴露这个退化（下面还有独立的 elapsed 断言
            // 防止这种退化被误判成通过，不能只靠"反正最后 canceled 字段是 true"就信了）。
            let script = format!("echo $$ > {}; exec sleep 300", pid_file.display());
            let s = spec(
                HookOn::Client,
                HookPhase::Before,
                vec![vec!["sh", "-c", &script]],
                60,
            );

            let cancel = tokio_util::sync::CancellationToken::new();
            let cancel_clone = cancel.clone();
            // 200ms 后触发取消——给子进程真正 spawn 起来的时间，不是在"还没来得及跑"就取消。
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(200)).await;
                cancel_clone.cancel();
            });

            let started_at = Instant::now();
            let mut lines = vec![];
            let outcome = run_hook(
                &s,
                &ctx,
                &context_file,
                &root,
                |stream, _, line| lines.push((stream, line)),
                |_| {},
                |_| Ok(()),
                &cancel,
            )
            .await
            .unwrap();
            let elapsed = started_at.elapsed();

            assert!(
                outcome.canceled,
                "outcome.canceled 必须为 true——不能让调用方误判成本地失败/超时"
            );
            assert_eq!(outcome.steps.len(), 1);
            assert_eq!(outcome.steps[0].exit_code, None, "被信号杀死不应有退出码");
            // 这个脚本没有 trap 掉 TERM（跟"超时"那条测试不同，那条专门验证 SIGTERM
            // 无效时会升级到 SIGKILL）——`sleep` 收到 TERM 的默认处置就是终止，所以这里
            // 正确结果是 15（TERM），不强求非要等到 KILL 才算数；只要求"确实是被信号杀的"。
            assert!(
                matches!(
                    outcome.steps[0].signal,
                    Some(libc::SIGTERM) | Some(libc::SIGKILL)
                ),
                "应该被 TERM 或（未响应时）KILL 终止，实际 signal={:?}",
                outcome.steps[0].signal
            );
            assert!(
                lines
                    .iter()
                    .any(|(s, l)| *s == LogStream::Stderr && l.contains("取消")),
                "应该有一条可见的取消诊断日志，不能是静默 kill"
            );
            // 反证：真的走了取消分支，不是傻等到 60s 超时——TERM 宽限 10s + 一点余量，
            // 远小于 60s，用这个上限就能区分"取消生效"和"退化成等超时"两种情况。
            assert!(
                elapsed < Duration::from_secs(15),
                "应该在 TERM 宽限期内结束，不该等到 60s 的超时上限（实际耗时 {elapsed:?}）"
            );

            // 反证子进程真的被杀了，不是"outcome 说取消了但进程还在跑"这种更笨的实现。
            if let Ok(content) = std::fs::read_to_string(&pid_file)
                && let Ok(pid) = content.trim().parse::<i32>()
            {
                let kill_result = unsafe { libc::kill(pid, 0) };
                assert_eq!(
                    kill_result, -1,
                    "子进程 {pid} 应该已经被取消杀死，但 kill(pid, 0) 仍然成功"
                );
            }

            std::fs::remove_dir_all(&root).ok();
        });
    }

    #[test]
    fn spawn失败时返回spawn错误而不是一条假的step_result() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let root = temp_project_root("spawn-failure");
            let ctx = test_context(None, None);
            let context_file = ctx.write_to_dir(&root.join("ctx")).unwrap();
            let s = spec(
                HookOn::Client,
                HookPhase::Before,
                vec![vec!["forge-hooks-exec-test-nonexistent-program-xyz"]],
                30,
            );

            let err = run_hook(
                &s,
                &ctx,
                &context_file,
                &root,
                |_, _, _| {},
                |_| {},
                |_| Ok(()),
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap_err();
            match err {
                HookExecError::Spawn {
                    step_index,
                    program,
                    ..
                } => {
                    assert_eq!(step_index, 0);
                    assert_eq!(program, "forge-hooks-exec-test-nonexistent-program-xyz");
                }
                other => panic!("期望 Spawn 错误，得到 {other:?}"),
            }

            std::fs::remove_dir_all(&root).ok();
        });
    }

    // ============================================================================
    // 2026-09-08 复核（transport-detective，28 号设计作者）四条阻断的反例回归——每条都
    // 直接照抄复核报告里的构造，确认修复之后这些具体场景不再复现。
    // ============================================================================

    /// F1："日志 EOF 之后，超时与取消完全失效"——复核原始反例：`sh -c 'exec 1>&- 2>&-;
    /// sleep 4'`，timeout=1。旧实现在 `line_rx.recv()` 收到 EOF 时直接 `break
    /// wait_task.await`，那个 `.await` 不再经过 `select!`，超时分支从此再也不会被轮询到
    /// ——旧实现下这条测试会实测耗时 4016ms、CLI=0、无超时提示。
    #[test]
    fn run_hook_关掉日志管道之后超时依然生效_不会傻等脚本自己退出() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let root = temp_project_root("f1-log-eof-timeout");
            let ctx = test_context(None, None);
            let context_file = ctx.write_to_dir(&root.join("ctx")).unwrap();
            let s = spec(HookOn::Client, HookPhase::Before, vec![vec!["sh", "-c", "exec 1>&- 2>&-; sleep 4"]], 1);

            let started_at = Instant::now();
            let mut lines = vec![];
            let outcome = run_hook(&s, &ctx, &context_file, &root, |stream, _, line| lines.push((stream, line)), |_| {}, |_| Ok(()), &tokio_util::sync::CancellationToken::new())
                .await
                .unwrap();
            let elapsed = started_at.elapsed();

            assert!(outcome.steps[0].timed_out, "关掉日志管道之后，超时判定必须仍然生效");
            assert!(!outcome.succeeded(), "超时的一步不能被判定成功");
            // 反证：真的在 deadline（1s）+ TERM 宽限（10s）附近结束，不是傻等脚本自己 4 秒
            // 跑完之后才发现（旧实现的实测耗时是 4016ms 且从不触发超时分支，根本不会走到
            // TERM 宽限那 10 秒；这里用一个宽松上限只是排除"完全没检测到超时、一直等到
            // 脚本自然结束"这种最明显的退化，不是卡精确时序）。
            assert!(elapsed < Duration::from_secs(20), "应该在超时 deadline 附近触发终止流程，不该等到脚本自己的 4 秒睡眠结束才发现（实际 {elapsed:?}）");
            assert!(
                lines.iter().any(|(s, l)| *s == LogStream::Stderr && l.contains("超时")),
                "关掉日志管道之后仍然应该有可见的超时诊断（走 on_log 回调，不依赖子进程自己的 stdout/stderr）"
            );

            std::fs::remove_dir_all(&root).ok();
        });
    }

    /// F1 的取消变体：日志管道关闭之后，取消信号同样必须继续生效（不只是超时）。
    #[test]
    fn run_hook_关掉日志管道之后取消依然生效() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let root = temp_project_root("f1-log-eof-cancel");
            let ctx = test_context(None, None);
            let context_file = ctx.write_to_dir(&root.join("ctx")).unwrap();
            // timeout_secs 故意设得很大——如果取消分支已经被 EOF 打断、退化成傻等超时，
            // 运行时长本身会暴露这个退化。
            let s = spec(
                HookOn::Client,
                HookPhase::Before,
                vec![vec!["sh", "-c", "exec 1>&- 2>&-; sleep 300"]],
                60,
            );

            let cancel = tokio_util::sync::CancellationToken::new();
            let cancel_clone = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                cancel_clone.cancel();
            });

            let started_at = Instant::now();
            let outcome = run_hook(
                &s,
                &ctx,
                &context_file,
                &root,
                |_, _, _| {},
                |_| {},
                |_| Ok(()),
                &cancel,
            )
            .await
            .unwrap();
            let elapsed = started_at.elapsed();

            assert!(
                outcome.steps[0].canceled,
                "关掉日志管道之后，取消判定必须仍然生效"
            );
            assert!(outcome.canceled);
            assert!(!outcome.succeeded());
            assert!(
                elapsed < Duration::from_secs(20),
                "应该在取消信号触发之后很快结束，不该傻等到 60s 的超时上限（实际 {elapsed:?}）"
            );

            std::fs::remove_dir_all(&root).ok();
        });
    }

    /// F2："超时被子进程 exit 0 洗成成功；取消后仍启动下一步"——复核原始反例：第一步
    /// 捕获 TERM 后主动 `exit 0`（模拟"脚本自己体面处理了终止信号"），旧实现只看
    /// `exit_code`，会把这一步判成"成功"，第二步照跑；日志明明打印了"第 0 步超时"，
    /// 但 `StepResult.exit_code==Some(0)` 让汇总层看不出这一步真的失败了。
    #[test]
    fn run_hook_子进程响应终止信号后exit_0_仍然算超时失败_不会被洗白() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let root = temp_project_root("f2-exit0-after-term");
            let ctx = test_context(None, None);
            let context_file = ctx.write_to_dir(&root.join("ctx")).unwrap();
            let marker = root.join("step2.marker");
            // 第一步：收到 TERM 后自己 exit 0（不是被 KILL，是主动体面退出）。
            let step1 = "trap 'exit 0' TERM; sleep 300";
            let s = spec(
                HookOn::Client,
                HookPhase::Before,
                vec![
                    vec!["sh", "-c", step1],
                    vec!["sh", "-c", &format!("touch {}", marker.display())],
                ],
                1,
            );

            let outcome = run_hook(
                &s,
                &ctx,
                &context_file,
                &root,
                |_, _, _| {},
                |_| {},
                |_| Ok(()),
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();

            // 反证：先确认这条测试真的测到了"exit_code 看起来成功"这个陷阱前提——如果这里
            // 不是 Some(0)，说明子进程根本没有按预期响应 TERM 后体面退出，这条测试就没有
            // 复现 F2 描述的那个具体场景（§㊸：要证明修复真的堵住了陷阱，不是绕开了它）。
            assert_eq!(
                outcome.steps[0].exit_code,
                Some(0),
                "测试前提：第一步必须是以 exit_code=Some(0) 结束的，这正是'看起来成功'的陷阱本身"
            );
            assert!(
                outcome.steps[0].timed_out,
                "尽管 exit_code 是 0，这一步仍然必须被标记为超时"
            );
            assert!(!outcome.succeeded(), "超时不能被 exit_code=0 洗白成成功");
            assert_eq!(outcome.first_failure_index(), Some(0));
            assert_eq!(outcome.steps.len(), 1, "第一步超时之后，第二步不该被启动");
            assert!(
                !marker.exists(),
                "第二步不该被执行——这正是'取消/超时后仍启动下一步'那部分陷阱"
            );

            std::fs::remove_dir_all(&root).ok();
        });
    }

    /// F5："槽 timeout 变成每步 timeout"——两步各自都能在整槽预算之内单独跑完，但加起来
    /// 超过整槽预算：如果实现是"每步各自重新计时"（复核原文引用 `config/project.rs`
    /// 自己的注释"覆盖该槽所有步骤——不是每步单独计时"，指出实现跟这条注释直接冲突），
    /// 两步都会各自拿到一份全新的预算、全部顺利跑完；正确实现应该在从第一步开始算起的
    /// 那一个绝对 deadline 耗尽时终止，第二步没有机会完整跑完。
    #[test]
    fn run_hook_超时是整槽deadline_不是每步各自重新计时() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let root = temp_project_root("f5-slot-deadline");
            let ctx = test_context(None, None);
            let context_file = ctx.write_to_dir(&root.join("ctx")).unwrap();
            // 整槽预算 1 秒；两步各自 sleep 0.6 秒——单独看每一步都在 1 秒预算之内，但
            // 合计 1.2 秒超过整槽预算。第二步大约在 t=0.6s 开始，只剩 0.4s 就会被打断。
            let s = spec(
                HookOn::Client,
                HookPhase::Before,
                vec![vec!["sh", "-c", "sleep 0.6"], vec!["sh", "-c", "sleep 0.6"]],
                1,
            );

            let outcome = run_hook(
                &s,
                &ctx,
                &context_file,
                &root,
                |_, _, _| {},
                |_| {},
                |_| Ok(()),
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();

            // §㊸ 自查：一个"每步各自重新计时"的更笨实现，在这条测试上会让两步都干净地
            // exit 0（各自都在 1 秒预算内、真实耗时也只有约 1.2 秒），succeeded()==true。
            // 这条测试的判据就是要拦住这个更笨的实现，不是只看跑没跑完两步。
            assert!(
                !outcome.succeeded(),
                "两步合计 1.2 秒超过整槽 1 秒预算，应该有一步没能正常完成（不是两步都顺利各自跑完）"
            );
            assert!(
                outcome.steps.iter().any(|s| s.timed_out),
                "应该有一步被判定为超时"
            );

            std::fs::remove_dir_all(&root).ok();
        });
    }

    /// F3（已展示部分）："正常成功不清后台"——复核原始反例：`sleep 90 & echo $! >
    /// BG_PID`，主脚本立刻 `exit 0`；旧实现只在超时/取消分支才调用
    /// `cancel_process_group`，正常成功路径完全不检查，留下一个继续跑 90 秒的孤儿
    /// （`ps` 显示状态 `S`，不是 zombie）。
    #[test]
    fn run_hook_正常成功也会清理进程组里遗留的后台进程() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let root = temp_project_root("f3-cleanup-on-success");
            let ctx = test_context(None, None);
            let context_file = ctx.write_to_dir(&root.join("ctx")).unwrap();
            let bg_pid_file = root.join("bg.pid");
            let script = format!("sleep 90 & echo $! > {}; exit 0", bg_pid_file.display());
            let s = spec(HookOn::Client, HookPhase::Before, vec![vec!["sh", "-c", &script]], 30);

            let outcome = run_hook(&s, &ctx, &context_file, &root, |_, _, _| {}, |_| {}, |_| Ok(()), &tokio_util::sync::CancellationToken::new())
                .await
                .unwrap();
            assert_eq!(outcome.steps[0].exit_code, Some(0), "主脚本本身应该正常成功退出");
            assert!(!outcome.steps[0].timed_out);
            assert!(!outcome.steps[0].canceled);

            let bg_pid: i32 = std::fs::read_to_string(&bg_pid_file)
                .expect("主脚本 exit 0 之前已经同步写完 pid 文件，run_hook 返回时这个文件必须已经存在")
                .trim()
                .parse()
                .unwrap();

            // 反证：cleanup 之前孙进程真的活着过——否则下面"确认它死了"毫无意义（§㊸）。
            // 这里只能验证 pid 文件写出来了（说明它启动过），不重复验证"cleanup 之前它还
            // 活着"这个中间状态（run_hook 已经返回，cleanup 应该已经跑完）。
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                if process_truly_gone(bg_pid) {
                    break;
                }
                if std::time::Instant::now() >= deadline {
                    panic!("后台进程 {bg_pid} 在 run_hook 返回之后 5 秒仍未确认死亡——正常成功路径的清理没有生效");
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }

            std::fs::remove_dir_all(&root).ok();
        });
    }

    /// F3 的反面：组里没有残留进程时，正常成功不该额外付出 `cancel_process_group` 那
    /// 10 秒 TERM 宽限——`kill(-pgid, 0)` 的存活检查必须便宜，不能变成"每次成功都无条件
    /// 清理一遍"（那样等于把 F3 的修复做成了一个新的、更笨的性能回退）。
    #[test]
    fn run_hook_正常成功且没有后台残留时不会额外付出清理时间() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let root = temp_project_root("f3-no-survivors-fast-path");
            let ctx = test_context(None, None);
            let context_file = ctx.write_to_dir(&root.join("ctx")).unwrap();
            let s = spec(HookOn::Client, HookPhase::Before, vec![vec!["sh", "-c", "exit 0"]], 30);

            let started_at = Instant::now();
            let outcome = run_hook(&s, &ctx, &context_file, &root, |_, _, _| {}, |_| {}, |_| Ok(()), &tokio_util::sync::CancellationToken::new())
                .await
                .unwrap();
            let elapsed = started_at.elapsed();

            assert!(outcome.succeeded());
            assert!(elapsed < Duration::from_secs(3), "组内没有残留进程时不该额外付出 TERM 宽限期那 10 秒（实际 {elapsed:?}）——存活检查应该是廉价的 kill(-pgid,0) 探测，不是无条件跑一遍完整清理流程");

            std::fs::remove_dir_all(&root).ok();
        });
    }
}
