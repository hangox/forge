//! docker run 编排：JobSpec → argv（迁移自 legacy-remote-build/src/main.rs:378-407 的
//! `run_job`，已实测跑通的拼装骨架不变，参数来源从 config 硬编码换成 JobSpec，
//! 完整映射表见 docs/runner/03-任务执行.md「docker run：JobSpec → argv 完整映射」）。
//!
//! 【已修复】T10 完成报告点名过的矛盾——manager 的 dockerArgs 白名单曾经把 `cpus`/`memory`/
//! `cpuset-cpus` 也列进允许 client 声明的 key，与本篇"这三个不来自 JobSpec，资源是 runner
//! 的机器属性"互相矛盾。已在 manager 侧收紧（`schema/entities.ts` 的 `ALLOWED_DOCKER_ARGS_KEYS`
//! 只剩 `user`/`network`，client 声明这三个直接 400 INVALID_BODY，docs/design/04 同步修订）。
//! 这里的忽略+warn 逻辑保留，作为纵深防御的第二层——不依赖 manager 校验一定正确，即使
//! 因为某种原因（老版本 manager、协议漂移）这三个 key 出现在 JobSpec 里，也不会被误用。

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use forge_proto::generated::job_spec::{JobSpec, JobSpecImage};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::config::DockerConfig;
use super::logs::{JobLog, forward_lines};
use super::timeout::{ExecutionTimeouts, TerminationLatch, TerminationReason, format_timeout_reason};

/// runner 侧槽位的资源事实（docs/runner/05「`${FORGE_*}` 变量替换」）——不来自 JobSpec，
/// 是这台机器 / 这个槽位的属性，启动时从 runner.toml 算一次。
#[derive(Debug, Clone)]
pub struct SlotFacts {
    /// FORGE_CPUS：未显式配置时 = 宿主核数（docs 原文）。
    pub cpus: String,
    /// docker --cpus 的值；None 时不加该参数（max_concurrent=1 默认不设，05 篇）。
    pub docker_cpus_arg: Option<String>,
    /// FORGE_CPUSET；"auto"/"off"/未配置时为空字符串，且不加 --cpuset-cpus
    /// （"auto" 的静态分核算法未在 T10 实现，见下 resolve_cpuset）。
    pub cpuset: String,
    pub docker_cpuset_arg: Option<String>,
    /// FORGE_MEMORY_MB。
    pub memory_mb: String,
    /// docker --memory 的值（人类可读单位，如 "24g"，直接透传）。
    pub docker_memory_arg: Option<String>,
}

impl SlotFacts {
    pub fn from_config(cfg: &crate::config::ResourcesConfig) -> Self {
        let cpus = cfg.per_job_cpus.clone().unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
                .to_string()
        });

        let cpuset = match cfg.per_job_cpuset.as_deref() {
            Some("auto") => {
                tracing::warn!(
                    "per_job_cpuset=\"auto\" 的静态分核算法 T10 未实现，回退为不设 cpuset（见 docs/runner/05）"
                );
                None
            }
            Some("off") | None => None,
            Some(explicit) => Some(explicit.to_string()),
        };

        let memory_mb = cfg
            .per_job_memory
            .as_deref()
            .and_then(|v| parse_memory_to_mb(v).ok())
            .unwrap_or_else(host_memory_mb_best_effort);

        Self {
            cpus,
            docker_cpus_arg: cfg.per_job_cpus.clone(),
            cpuset: cpuset.clone().unwrap_or_default(),
            docker_cpuset_arg: cpuset,
            memory_mb: memory_mb.to_string(),
            docker_memory_arg: cfg.per_job_memory.clone(),
        }
    }
}

/// 单位换算成 MB。**这个函数被一条单测抓出过一个真实 bug**：k/K 后缀最初和 m/M 共用
/// `mult=1`，把"2048k"算成 2048MB（该是 2MB）——写单测不是形式主义，这条就是证据。
///
/// `pub(crate)`：计划路径（`docker_plan.rs`）要把 `--memory 4g` 换算成 Engine API 的**字节数**，
/// 它复用这里而不是另写一份——同一套单位的第二份实现迟早会跟第一份分叉。
pub(crate) fn parse_memory_to_mb(s: &str) -> Result<u64> {
    let s = s.trim();
    let (num, mult): (&str, f64) = if let Some(n) = s.strip_suffix(['g', 'G']) {
        (n, 1024.0)
    } else if let Some(n) = s.strip_suffix(['m', 'M']) {
        (n, 1.0)
    } else if let Some(n) = s.strip_suffix(['k', 'K']) {
        (n, 1.0 / 1024.0)
    } else {
        (s, 1.0)
    };
    let value: f64 = num
        .trim()
        .parse()
        .with_context(|| format!("无法解析内存配置: {s}"))?;
    Ok((value * mult) as u64)
}

/// 没配置 per_job_memory 时的兜底：读 /proc/meminfo（部署目标是 Linux/WSL，见 docs/runner/06）。
/// 非 Linux 环境（本地 mac 开发）读不到就给 0——FORGE_MEMORY_MB=0 只影响工程自己用它推导的
/// -Xmx 之类参数，不影响 runner 的执行逻辑本身，T10 不为它引入额外的系统信息 crate。
fn host_memory_mb_best_effort() -> u64 {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("MemTotal:"))
                .and_then(|l| {
                    l.split_whitespace()
                        .nth(1)
                        .and_then(|kb| kb.parse::<u64>().ok())
                        .map(|kb| kb / 1024)
                })
        })
        .unwrap_or(0)
}

/// `${FORGE_*}` 纯文本替换（docs/runner/05）：runner 只出数字，不解释任何构建工具语义。
pub fn expand_env(env: &HashMap<String, String>, facts: &SlotFacts) -> HashMap<String, String> {
    env.iter()
        .map(|(k, v)| {
            let expanded = v
                .replace("${FORGE_CPUS}", &facts.cpus)
                .replace("${FORGE_CPUSET}", &facts.cpuset)
                .replace("${FORGE_MEMORY_MB}", &facts.memory_mb);
            (k.clone(), expanded)
        })
        .collect()
}

/// 仅替换首个斜杠前的完整仓库地址，保留仓库路径、标签和摘要。
fn rewrite_image_for_mirror(
    image_ref: &str,
    mirrors: &HashMap<String, String>,
) -> Option<(String, String)> {
    let (host, rest) = image_ref.split_once('/')?;
    if rest.is_empty() || rest.starts_with('/') {
        return None;
    }
    let mirror = mirrors.get(&host.to_ascii_lowercase())?;
    Some((mirror.clone(), format!("{mirror}/{rest}")))
}

fn is_digest_reference(image_ref: &str) -> bool {
    image_ref.contains("@sha256:")
}

/// 只在准备阶段读取原始标签，后续执行统一使用准备结果。
fn image_tag(image: &JobSpecImage) -> &str {
    // JobSpecImageTag 只实现 Deref<Target=String>（typify 的 newtype 风格）；返回类型标注为
    // &str 时编译器会自动做完 Deref 链（JobSpecImageTag -> String -> str），不用手写 `&**tag`。
    match image {
        JobSpecImage::Dockerfile { tag, .. } => tag,
        JobSpecImage::Archive { tag, .. } => tag,
        JobSpecImage::Registry { tag, .. } => tag,
        // ensure_image_present 在取标签前已经拒绝无镜像的任务。
        JobSpecImage::None => {
            unreachable!(
                "image_tag() 收到 JobSpecImage::None——DockerExecutor::prepare() 应该已经拒绝了这类 job，走到这里说明 executor 的 prepare/run 调用顺序被破坏"
            )
        }
    }
}

/// 【2026-09-04 补：registry source 缺镜像时改为 pull，而不是直接失败】
/// 之前【T10 范围裁剪】的决定是"只检查镜像已存在，不存在就明确失败，不尝试
/// build/load/pull"——这个决定在真实生产里制造了一个"错了但什么都不响"的缺陷：
/// runner-pool-3 长期 `disabled` ⇒ 镜像无引用 ⇒ 被 Docker（Swarm）镜像 GC 回收 ⇒ 机器
/// 心跳照常、管理页照常显示在线，但派给它的每个构建都 `IMAGE_FAILED`——runner-pool-1 是
/// 同一类机器、同一个机制，2026-08-28 已经这样发作过一次，现在没事只是因为它一直在
/// 干活、镜像一直有引用，不是有什么保护。
///
/// 这次只补 `registry` 这一种 source：`dockerfile`/`archive` 的自动准备（build/load）
/// 仍然不在这批范围内，见下面 `decide_image_absence_action` 的 `NotAutomatable` 分支
/// ——它们的报错文本原样保留。
///
/// 【#99，不变】镜像怎么进到宿主（含私有仓库的 `docker login` 凭据）仍然是**部署侧**的
/// 职责：runner 不管理凭据、也不暴露任何 registry 登录/凭据配置项，完全依赖宿主机全局
/// docker 配置（`~/.docker/config.json` / credential helper）。见 docs/runner/06-部署.md
/// 「上线前核对」2.5 的完整说明。
///
/// 【2026-08-27 真机事故复盘加的修复，不变】旧版本用 `.status()`（连 stderr 都丢给
/// `/dev/null`），失败时统一说成"镜像不存在"——**这条判断在那次真实事故里是错的**：那台
/// 机器根本连不上 Docker daemon（runner 进程用户不在 `docker` 组，`docker image inspect`
/// 一启动就因为 socket 权限被拒立刻退出），而错误信息却坚持说"镜像不存在，需要预先
/// pull/build/load"，把使用者往错误的方向带。
///
/// 🔴 **正因为有过这次事故，这次加 pull 绝不能反过来在"daemon 不可达"时也去 pull**——
/// pull 一样会失败（同一个 socket 权限问题），而且会把一句清晰的"daemon 连不上"错误
/// 变成一句含糊的"拉取失败/超时"，比不加这条修复还倒退一步（2026-08-27 那次事故的
/// 教训会被原样重演，只是换了个新的失败点）。所以 `docker image inspect` 失败之后，
/// 本地原始标签和匹配的镜像站引用均未命中时先问 `docker_reachable()`，不可达就不碰 pull——
/// 判断逻辑抽成下面的纯函数 `decide_image_absence_action`，不牵涉真实 docker 调用，
/// 可以完全脱离 docker 环境单测（跟 `describe_docker_command_failure` 同一个理由）。
///
/// 仍然用 `.output()` 把 docker 自己的 stderr 原样带回来拼进错误信息——**不猜测/不分类
/// 具体原因**，调用方把这段文本原样落进 job 日志（见 `exec/mod.rs::run_one`）。
pub async fn ensure_image_present(
    image: &JobSpecImage,
    pull_timeout: Duration,
    config: &DockerConfig,
) -> Result<String> {
    resolve_image(image, pull_timeout, config, &DockerCli).await
}

/// 将外部命令和探针隔离，测试可逐次核对命令顺序，无需改进程的 PATH。
#[async_trait::async_trait]
trait ImageIo: Sync {
    async fn docker(&self, args: &[&str]) -> Result<std::process::Output>;

    async fn probe(&self, host: &str, timeout: Duration) -> Result<()> {
        probe_registry(&format!("https://{host}/v2/"), timeout).await
    }

    async fn docker_reachable(&self) -> Result<()> {
        checked_docker(self, &["version"]).await
    }
}

struct DockerCli;

#[async_trait::async_trait]
impl ImageIo for DockerCli {
    async fn docker(&self, args: &[&str]) -> Result<std::process::Output> {
        Command::new("docker")
            .args(args)
            .kill_on_drop(true)
            .output()
            .await
            .with_context(|| format!("执行 docker {} 失败（docker 可执行文件本身没能启动，可能是 PATH 里找不到 docker）", args.join(" ")))
    }
}

async fn checked_docker(io: &(impl ImageIo + ?Sized), args: &[&str]) -> Result<()> {
    let output = io.docker(args).await?;
    if !output.status.success() {
        return Err(anyhow!(describe_docker_command_failure(
            &format!("docker {}", args.join(" ")),
            output.status,
            &output.stderr,
        )));
    }
    Ok(())
}

async fn probe_registry(url: &str, timeout: Duration) -> Result<()> {
    let status = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()?
        .get(url)
        .send()
        .await?
        .status();
    // 私有仓库要求认证时返回 401，实际认证交给 docker pull。
    if !matches!(status, reqwest::StatusCode::OK | reqwest::StatusCode::UNAUTHORIZED) {
        return Err(anyhow!("镜像站探针返回 HTTP {status}"));
    }
    Ok(())
}

async fn resolve_image(
    image: &JobSpecImage,
    pull_timeout: Duration,
    config: &DockerConfig,
    io: &impl ImageIo,
) -> Result<String> {
    // 🔴 2026-09-07 加（docs/design/26 backlog①）：`JobSpecImage::None` 表示这个 job
    // 根本没有声明镜像——host executor 的 job 会长这样（`exec/host.rs` 从不读 `spec.image`），
    // 但如果这类 job 被错误地调度到了一台 docker runner 上（tags 配置错误，见准则3：
    // manager 只做 tags 集合运算，不校验机器是否真的有对应能力），docker executor 必须
    // 在这里给出一句指向真正原因的清晰报错，而不是往下走到 `image_tag()` 的 panic。
    if matches!(image, JobSpecImage::None) {
        return Err(anyhow!(
            "此 job 没有声明镜像（image.source = \"none\"），docker executor 无法执行——这类 job 只适合 \
             host/native 执行器。这通常是调度配置问题：检查这台 runner 的 tags 是否被错误地配置成能接收 \
             这类 job（docs/design/26 准则 3：tag 表示「归谁用」，manager 不校验机器是否真的具备对应能力，\
             是配机器的人的责任）"
        ));
    }
    let tag = image_tag(image);
    let output = io.docker(&["image", "inspect", tag]).await?;
    if output.status.success() {
        return Ok(tag.to_owned());
    }

    // 摘要不能作为 docker tag 的目标，二次运行直接复用镜像站的本地引用。
    let mirror = match image {
        JobSpecImage::Registry { image, .. } => rewrite_image_for_mirror(image, &config.registry_mirrors),
        _ => None,
    };
    if let Some((_, mirror_ref)) = &mirror
        && io.docker(&["image", "inspect", mirror_ref]).await?.status.success()
    {
        return Ok(mirror_ref.clone());
    }

    let inspect_failure = describe_docker_command_failure(
        &format!("docker image inspect {tag}"),
        output.status,
        &output.stderr,
    );

    // daemon 是否可达决定接下来能不能安全地尝试 pull——见上面函数文档「🔴」那一段。
    let daemon_reachable = io.docker_reachable().await.is_ok();

    match decide_image_absence_action(image, daemon_reachable) {
        ImageAbsenceAction::DaemonUnreachable => Err(anyhow!(
            "{inspect_failure}——Docker daemon 本身不可达（比如 runner 进程用户不在 docker 组、\
             socket 权限被拒），不会尝试 pull（pull 同样会因为连不上 daemon 失败，且会把这个清晰的\
             权限错误变成含糊的拉取失败）；具体原因看上面 docker 自己给出的这行原始错误文本"
        )),
        ImageAbsenceAction::NotAutomatable => Err(anyhow!(
            "{inspect_failure}——镜像本机不存在，且这个 source 的自动准备（build/load）T10 未实现，\
             需要预先 docker build/load 好（见 docs/runner/03「镜像准备」）"
        )),
        ImageAbsenceAction::TryPull { registry_ref } => {
            // 探针、镜像站下载和回源下载共用同一截止时间；未配置镜像站时原站独享预算。
            let deadline = Instant::now().checked_add(pull_timeout)
                .context("image_pull_timeout_secs 过大，无法计算拉取截止时间")?;
            if let Some((host, mirror_ref)) = mirror
                && let Some(resolved) = try_mirror(
                    io, &host, mirror_ref, tag, config.mirror_probe_timeout_secs, deadline,
                ).await
            {
                return Ok(resolved);
            }
            pull_and_tag(io, registry_ref, tag, deadline).await?;
            Ok(tag.to_owned())
        }
    }
}

/// 只有探针或拉取失败才回源；拉取成功后即使无法补标签也能直接运行。
async fn try_mirror(
    io: &impl ImageIo,
    host: &str,
    mirror_ref: String,
    tag: &str,
    timeout_secs: u64,
    deadline: Instant,
) -> Option<String> {
    let now = Instant::now();
    let probe_timeout = Duration::from_secs(timeout_secs).min(deadline.saturating_duration_since(now));
    if probe_timeout.is_zero() {
        return None;
    }
    let probe = tokio::time::timeout_at(now + probe_timeout, io.probe(host, probe_timeout)).await;
    if let Err(err) = probe.map_err(anyhow::Error::from).and_then(|result| result) {
        tracing::warn!(host, ?probe_timeout, error = %err, "镜像站探针失败或超时，触发秒级熔断，跳过镜像站并回源");
        return None;
    }

    // 探针结束后平分剩余预算，至少预留一半给原站。镜像站提前失败时余量全部用于回源。
    let now = Instant::now();
    let mirror_deadline = now + deadline.saturating_duration_since(now) / 2;
    if let Err(err) = pull_image(io, &mirror_ref, mirror_deadline).await {
        tracing::warn!(mirror_ref, error = %err, "镜像站拉取失败或超时，回源拉取");
        return None;
    }
    if is_digest_reference(tag) {
        return Some(mirror_ref);
    }
    if let Err(err) = checked_docker(io, &["tag", &mirror_ref, tag]).await {
        tracing::warn!(mirror_ref, tag, error = %err, "恢复原始标签失败，直接使用镜像站引用");
        return Some(mirror_ref);
    }
    Some(tag.to_owned())
}

/// 镜像在本机不存在时接下来该做什么——纯决策，不牵涉任何真实 docker 调用，完全脱离
/// docker 环境就能单测。三个分支分别对应 `ensure_image_present` 里的三条错误/成功路径，
/// 拆出来是为了让"daemon 不可达时绝不能进 TryPull""只有 registry source 才能自动准备"
/// 这两条不变量能被单测钉死，而不是只靠代码审查相信调用顺序写对了。
#[derive(Debug, PartialEq, Eq)]
enum ImageAbsenceAction<'a> {
    /// docker daemon 本身连不上——不能尝试 pull（见 `ensure_image_present` 文档「🔴」）。
    DaemonUnreachable,
    /// daemon 可达、来自 registry 的镜像本机没有：可以尝试 pull。`registry_ref` 是
    /// `JobSpecImage::Registry.image`（真正可拉取的引用），不是 `.tag`（本地 docker
    /// image inspect 用的标签——两者当前由 client 填成同一个字符串，但协议允许未来
    /// 分离，见 docs/design/04「三种 source 共用一套内容 hash tag」，`exec/mod.rs` 的
    /// 现有测试已经在用不同的 image/tag 值构造 JobSpec）。
    TryPull { registry_ref: &'a str },
    /// 非 registry source（dockerfile/archive）：自动准备（build/load）T10 未实现，
    /// 维持原有报错，不尝试任何操作。
    NotAutomatable,
}

fn decide_image_absence_action(
    image: &JobSpecImage,
    daemon_reachable: bool,
) -> ImageAbsenceAction<'_> {
    if !daemon_reachable {
        return ImageAbsenceAction::DaemonUnreachable;
    }
    match image {
        JobSpecImage::Registry { image, .. } => ImageAbsenceAction::TryPull {
            registry_ref: image.as_str(),
        },
        JobSpecImage::Dockerfile { .. } | JobSpecImage::Archive { .. } => {
            ImageAbsenceAction::NotAutomatable
        }
        // 同 `image_tag()`：`ensure_image_present` 已经在调用这个函数之前就为 None 提前
        // return 了，这个分支结构上不可达，panic 而不是编一个看似合理的决策。
        JobSpecImage::None => {
            unreachable!(
                "decide_image_absence_action() 收到 JobSpecImage::None——ensure_image_present() 应该已经在此之前拒绝了这类 job"
            )
        }
    }
}

/// 执行 `docker pull {registry_ref}`（超时上限由 `runner.toml [limits].image_pull_timeout_secs` 配置，
/// 默认 1200s），成功后如果本地期望的 `tag` 跟 `registry_ref` 不是同一个字符串，再 `docker tag registry_ref tag`，
/// 让随后同一个 job 里的 `docker image inspect {tag}` / `docker run {tag}` 都能找到刚拉下来的镜像。
/// 当前 client 对 registry source 总是让 `image`/`tag` 取同一个字符串（`forge-client` cli/run.rs 的
/// `image_request`），这一步在今天是 no-op；不假设它们永远相等是为了不在协议未来演进
/// （tag 变成内容 hash）时静默失效。
async fn pull_and_tag(
    io: &impl ImageIo,
    registry_ref: &str,
    tag: &str,
    deadline: Instant,
) -> Result<()> {
    pull_image(io, registry_ref, deadline).await?;
    if registry_ref != tag {
        checked_docker(io, &["tag", registry_ref, tag]).await?;
    }
    Ok(())
}

async fn pull_image(io: &impl ImageIo, registry_ref: &str, deadline: Instant) -> Result<()> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    // 即使截止时间已过，timeout_at 仍可能轮询一次内部任务，必须在启动子进程前拒绝。
    if remaining.is_zero() {
        return Err(anyhow!("docker pull {registry_ref} 超时：镜像拉取预算已耗尽，未启动拉取"));
    }
    tracing::info!(registry_ref, ?remaining, "镜像本机不存在，来源是 registry，尝试 docker pull");

    tokio::time::timeout_at(deadline, checked_docker(io, &["pull", registry_ref]))
        .await
        .map_err(|_| {
            anyhow!(
                "docker pull {registry_ref} 超过剩余预算 {remaining:?} 未完成，已放弃——镜像可能过大或 registry 不可达；\
                 可通过 runner.toml [limits].image_pull_timeout_secs 调整总上限（大镜像建议上线前预热）"
            )
        })?
}

/// 【2026-08-27 新增，runner 启动自检用】只探测"能不能跟 Docker daemon 说上话"，不关心任何
/// 具体镜像——`docker version` 会同时打印 client 和 server 两段版本信息，server 段拿不到就
/// 说明连不上 daemon（权限/socket/daemon 没起来），退出码非零。跟 `ensure_image_present` 同一
/// 个"把 docker 自己的 stderr 原样带回来"的原则，不在这层猜测具体原因。
pub async fn docker_reachable() -> Result<()> {
    DockerCli.docker_reachable().await
}

/// 把"一次 docker 子进程跑完了、但退出码非零"这个事实翻译成一句人话——拆成纯函数，不是
/// 顺手重构：`ensure_image_present`/`docker_reachable` 都要真的执行 `docker` 子进程才能测，
/// 但"退出码 + stderr 应该怎么拼成一句可读的错误"这条逻辑本身不需要真的跑一次 docker 就能
/// 验证对不对，拆出来才能被单测直接覆盖（跟 `apk_delta.rs` 文件头"纯函数与网络调用分离"
/// 同一个理由）。`status` 接受 `impl Display` 而不是具体 `std::process::ExitStatus`——测试
/// 只需要传一个能打印的占位值，不需要真的构造一个平台相关的退出状态对象。
fn describe_docker_command_failure(
    command_desc: &str,
    status: impl std::fmt::Display,
    stderr: &[u8],
) -> String {
    let stderr = String::from_utf8_lossy(stderr);
    format!("{command_desc} 失败（退出码 {status}）：{}", stderr.trim())
}

// ─────────────────────────────────────────────────────────────────────────────
// workspace 可写性探针（2026-08-28 生产缺陷修复的 fail-fast 那一半）
//
// 【要防的事故】Gradle 报 "Failed to create parent directory '/srv/forge/ws/.../src/.gradle'"
// ——看起来像磁盘/路径问题，实际是权限：workspace 目录属主 root，构建容器以 --user 1000:1000
// 跑，写不进去。这条报错第一次出现在 08-23，08-28 再次出现才定位到根因（runner 建 workspace
// 从不 chown ⇒ 属主 = runner 进程身份；gl 三台 root 跑 ⇒ 全坏，cc 两台 uid 1000 跑 ⇒ 全好）。
//
// 【设计原则】真实试写，不做纯 stat 权限位猜测（ACL/umask 场景下猜不准）；探针失败必须在
// docker run **之前**把 job 判失败，错误信息把"属主/权限与容器 uid 不匹配"这个真因说成人话，
// 而不是把 "Failed to create parent directory" 这句误导性的话留给 Gradle 去说。
//
// 【2026-08-28 复核发现的阻断级缺陷，已修】探针动作必须与容器要做的事**同类**：容器要
// "新建目录项"（.gradle 目录、源文件），探针就必须真的新建目录项——旧实现用
// `File::create`（= O_CREAT|O_TRUNC，对已存在文件是"打开并截断"，**只需文件本身可写，
// 不需要目录写权限**）⇒ 目录 0o555 + 目录里恰好残留一个可写的上次哨兵 ⇒ 探针误放。更糟：
// 不可写目录里 `remove_file` 必然失败且被 `let _ =` 吞掉 ⇒ 哨兵永远清不掉，**之后每一次
// 探针都误放**（自我永续）。修法三件套：
//   ① 哨兵是**目录**且名字每次唯一（pid+纳秒+计数）——`create_dir`/`mkdir` 天然"必须新建
//      目录项"，对已存在路径只会 EEXIST，不存在"打开已存在的"这条旁路；
//   ② 唯一名让历史残留（SIGKILL 打断在 create/remove 之间）永不参与判定——残留只是惰性
//      垃圾，不是状态；
//   ③ 清理失败不再 `let _ =` 吞掉，打 warn 留痕（§㊽：会响，不靠人记得）。
// ─────────────────────────────────────────────────────────────────────────────

/// 生成本次探针专用的哨兵**目录**名（`.forge-writable-probe.<pid>.<纳秒>.<计数>`）。
/// 每次全新：见上面文件头「阻断级缺陷」一节——探针判定的合法性依赖"名字从未被用过"，
/// 这是 `create_dir` "必须新建"语义成立的前提，不是锦上添花。
fn unique_sentinel_dir(dir: &Path) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    dir.join(format!(
        ".forge-writable-probe.{}.{}.{}",
        std::process::id(),
        nanos,
        seq
    ))
}

/// `docker run --user` 的数值解析结果。docker 允许 `--user` 是名字（按**容器内**的
/// /etc/passwd 解析）——宿主侧无从得知那个名字对应什么 uid，只能跳过探针（返回 None）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContainerUser {
    pub uid: u32,
    pub gid: Option<u32>,
}

/// 解析 `dockerArgs.user`：`"1000:1000"` / `"1000"` → `Some`；名字形式（`"builder"`）、
/// 非数字 → `None`（调用方跳过探针并在 job 日志留一行原因，不是失败）。
pub fn parse_container_user(raw: &str) -> Option<ContainerUser> {
    let mut parts = raw.splitn(2, ':');
    let uid = parts.next()?.trim().parse().ok()?;
    let gid = match parts.next() {
        Some(g) if !g.trim().is_empty() => Some(g.trim().parse().ok()?),
        _ => None,
    };
    Some(ContainerUser { uid, gid })
}

/// 对 `dir` 做一次**真实**的可写性测试：以容器将使用的身份**新建再删除**一个哨兵目录。
/// 写不进去返回 `Err(人话消息)`——包含容器 uid、目录属主、目录权限位三个事实，把
/// "workspace 目录属主/权限与构建容器 uid 不匹配"这个真因直接说出来。
///
/// 三条路径，按 runner 进程身份分派：
/// 1. **euid == 容器 uid**（cc 系 runner 的常态：runner 和容器都是 1000）——直接以当前
///    进程身份 create_dir/remove_dir 哨兵目录，零额外进程。
/// 2. **euid == 0**（gl 系 runner 以 root 跑，docs/runner/01 的推荐形态）——spawn 一个
///    `mkdir` 子进程并用 `CommandExt::uid/gid` 切到容器身份再建。std 保证 setgid 先于
///    setuid 执行。⚠️ `--user` 只给 uid 不给 gid 时，子进程 egid 保持 root（docker 真实
///    行为是查容器内 /etc/passwd 取主组，宿主无法复现）——acme-app 用的是 `"1000:1000"`，
///    这个偏差当前只影响理论场景，如实记录。
/// 3. **euid 既非 0 也非容器 uid**——setuid 必然 EPERM，无法真实试写。退化为权限位推断
///    （`stat_based_fallback`）：这是明确的启发式，推断失败的消息里写明"按权限位推断"，
///    不冒充"已验证"；推断通过则放行（宁可漏报也不误杀正常构建——漏报的兜底是容器里
///    的 Gradle 报错，和修复前一样，没有变坏）。
pub async fn verify_workspace_writable(user: &ContainerUser, dir: &Path) -> Result<(), String> {
    let user = *user;
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || verify_writable_blocking(user, &dir))
        .await
        .expect("workspace 可写性探针任务 panic")
}

fn verify_writable_blocking(user: ContainerUser, dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let sentinel = unique_sentinel_dir(dir);
    let (euid, _egid) = crate::ownership::current_identity();

    let outcome = if euid == user.uid {
        // create_dir = "必须新建一个目录项"——对已存在路径只可能 EEXIST，不存在
        // "打开已存在的"这条旁路（旧实现 File::create 的 O_TRUNC 旁路正是复核的阻断项）。
        match std::fs::create_dir(&sentinel) {
            Ok(()) => Ok(()),
            Err(e) => Err(format!(
                "以容器身份（uid {}，即 runner 自身）新建哨兵目录失败: {e}",
                user.uid
            )),
        }
    } else {
        child_identity_probe(user, &sentinel, euid)
    };
    // 探针自己的痕迹清掉。成功路径上目录可写 ⇒ 删除必然可行；失败路径上哨兵根本没建成
    // （NotFound 不算错）。真删不掉（SIGKILL 之外的罕见形态）不再静默吞——残留虽然因
    // 哨兵名唯一而不会影响后续判定，但"删不掉"这个事实本身值得留痕（§㊽）。
    if let Err(e) = std::fs::remove_dir(&sentinel)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(error = %e, sentinel = %sentinel.display(), "清理探针哨兵目录失败（哨兵名每次唯一，残留不参与后续探针判定，仅留痕）");
    }

    match outcome {
        Ok(()) => Ok(()),
        Err(reason) => {
            // 把四个关键事实拼进消息：runner 进程身份、容器目标身份、目录属主、目录权限位——
            // 2026-08-28 事故里五台 runner 三坏两好，唯一的分界线就是"runner 进程 uid"这个
            // 字段（gl 三台 uid 0、cc 两台 uid 1000）。三方并列让人**不用 SSH 上机器**就能
            // 对出"这台属于哪一类"——最终验收要五台各跑一遍，结果必须逐台可对照。
            let (owner_desc, mode_desc) = match std::fs::symlink_metadata(dir) {
                Ok(md) => {
                    use std::os::unix::fs::PermissionsExt;
                    (
                        format!("{}:{}", md.uid(), md.gid()),
                        format!("{:o}", md.permissions().mode() & 0o777),
                    )
                }
                Err(e) => (format!("未知（stat 失败: {e}）"), "未知".to_string()),
            };
            Err(format!(
                "workspace 目录与构建容器身份不匹配：docker run 将以 --user {} 运行，但该身份写不进 {} \
                 （runner 进程身份 uid {}，目录属主 {}，mode {}）。{reason}。常见根因：runner 进程与 \
                 workspace 属主不一致（例如 runner 以 root 运行、建出 root 属主的目录）——检查 \
                 runner.toml 的 workspace_uid/workspace_gid 是否配置且与构建容器 dockerArgs.user 一致",
                match user.gid {
                    Some(g) => format!("{}:{}", user.uid, g),
                    None => user.uid.to_string(),
                },
                dir.display(),
                euid,
                owner_desc,
                mode_desc,
            ))
        }
    }
}

/// 探针子进程的完整构造参数。单独抽成纯数据结构，是为了**不执行也能被单测断言**：
/// `std::process::Command` 没有 uid/gid 的 getter（stable 上 `get_uid()/get_gid()` 不存在，
/// `Debug` 也不打印——复核者实证过），构造完就没法反查；抽出来之后"uid/gid 传反了"
/// "gid 丢了""哨兵路径拼错"这类最可能的错误在参数层就被测试抓住（§㊼：CI 跑不了真实
/// setuid 的那些子集，不等于参数构造也测不了）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProbeCommandSpec {
    /// 以容器身份新建哨兵**目录**的载体程序。用 `mkdir` 而不是 `touch`：touch 对已存在
    /// 文件只需文件本身可写（复核的阻断项路径 2），`mkdir` 天然"必须新建目录项"。
    /// POSIX 必备，部署目标是 Linux/WSL + macOS 开发机。
    program: &'static str,
    /// 哨兵目录完整路径（argv 传入，不经过 shell，无注入面）。
    sentinel: std::path::PathBuf,
    /// 子进程要切换到的 uid——即 `--user` 的 uid 部分。
    uid: u32,
    /// 子进程要切换到的 gid——`--user` 给了 gid 才有；None 时不动 egid（docker 对
    /// "只有 uid"的真实行为是查容器内 /etc/passwd 取主组，宿主无法复现，见
    /// `verify_workspace_writable` 文档注释的 ⚠️）。
    gid: Option<u32>,
}

/// 从 ContainerUser 推导探针子进程的构造参数——纯函数，单测的直接靶子。
fn probe_command_spec(user: ContainerUser, sentinel: &Path) -> ProbeCommandSpec {
    ProbeCommandSpec {
        program: "mkdir",
        sentinel: sentinel.to_path_buf(),
        uid: user.uid,
        gid: user.gid,
    }
}

/// 路径 2/3 共用：spawn 一个切到容器身份的 `mkdir` 子进程，新建哨兵目录。
///
/// 【uid/gid 的设置顺序】std 在 fork 之后按**固定顺序**应用（先 setgid 后 setuid，见
/// std::sys::unix::process::do_exec 的实现）——调用侧先 `.gid()` 后 `.uid()` 只是与该
/// 顺序保持一致的习惯，顺序正确性由 std 保证，不依赖调用次序。
fn child_identity_probe(user: ContainerUser, sentinel: &Path, euid: u32) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    let spec = probe_command_spec(user, sentinel);
    let mut command = std::process::Command::new(spec.program);
    command.arg(&spec.sentinel);
    // 探针的输出不进 runner 日志（mkdir 失败的那行 stderr 对排查没有增量信息——消息里
    // 已经写了典型原因 EACCES），也不要漏进 runner 自己的 stderr。
    command
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Some(gid) = spec.gid {
        command.gid(gid);
    }
    command.uid(spec.uid);
    match command.status() {
        Ok(status) if status.success() => {
            if sentinel.is_dir() {
                Ok(())
            } else {
                // mkdir 成功退出但哨兵目录不在——理论上不该发生；当成探针自身故障处理，
                // 不能默默当"可写"（§㊺：探针坏了和被测对象坏了在输出上完全同形）。
                Err(format!(
                    "探针异常：mkdir 以容器身份（uid {}）成功退出，但哨兵目录未出现",
                    user.uid
                ))
            }
        }
        Ok(status) => Err(format!(
            "以容器身份（uid {}）执行 mkdir 退出码非零: {status}（典型输出 EACCES: permission denied）",
            user.uid
        )),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            // setuid 被拒（runner 非 root 且不是目标身份）——无法真实试写，退化为权限位推断。
            let dir = sentinel.parent().unwrap_or(Path::new("."));
            stat_based_fallback(user, dir, euid)
        }
        Err(e) => Err(format!(
            "探针子进程无法启动（{}: {e}）——无法以容器身份验证 workspace 可写性",
            "mkdir"
        )),
    }
}

/// 路径 3 的兜底：按 stat 权限位推断。**明确的启发式**——ACL、附加组、不同 umask 都可能
/// 让它不准；这正是主路径坚持真实试写的原因。推断不通过的消息里写明"推断"，不冒充验证。
fn stat_based_fallback(user: ContainerUser, dir: &Path, _euid: u32) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let md = match std::fs::symlink_metadata(dir) {
        Ok(md) => md,
        Err(e) => return Err(format!("（按权限位推断）目录 stat 失败: {e}")),
    };
    use std::os::unix::fs::PermissionsExt;
    let mode = md.permissions().mode() & 0o777;
    // 容器的附加组集合宿主侧不可知，只能按 uid/显式 gid/other 三档推断——已知会漏判
    // "目录属组恰好是容器附加组 + g+w"的形态（误报不可写，代价是本次构建被拦下，人来看一眼
    // 就能排除）；宁可这个方向，不选"误放行"那个方向。
    let writable = (md.uid() == user.uid && mode & 0o200 != 0)
        || (user.gid.is_some_and(|g| md.gid() == g) && mode & 0o020 != 0)
        || mode & 0o002 != 0;
    if writable {
        Ok(())
    } else {
        Err(format!(
            "（runner 非 root 且与容器身份不同，无法以容器身份真实试写，按权限位推断）uid {} 对该目录没有写权限位",
            user.uid
        ))
    }
}

/// 【qa 作用域清单 c，v0.7.11】docker 对**不存在的 bind 源路径会默默以 root 建目录**
/// （08-26 runner-pool-1 实测：表现为 `FileNotFoundException: …gradle-8.7-bin.zip.lck`，
/// 一个完全不像权限问题的报错——新 project 首次构建挂 `-v /srv/forge/cache/<新项目>:
/// /gradle-cache` 时宿主路径不存在就会中）。docker run 之前把每个 bind 源路径**确保存在
/// 并 chown 成目标属主**：
/// - 只处理绝对路径（`/` 开头）——named volume 不是宿主路径，跳过；
/// - 只 chown 目录项本身、不递归——目录项是容器写入的入口，必须容器可写；内部内容
///   要么容器自建（天然正确属主），要么是 0:0 时代的存量（人工一次性 chown，属存量
///   治理，不该每次构建全量 walk gradle 缓存树）。
pub(crate) async fn ensure_bind_mount_sources(
    mount_sources: &[String],
    owner: &crate::ownership::WorkspaceOwner,
) -> Result<(), String> {
    let sources: Vec<String> = mount_sources
        .iter()
        .filter(|s| s.starts_with('/'))
        .cloned()
        .collect();
    if sources.is_empty() {
        return Ok(());
    }
    let owner = *owner;
    tokio::task::spawn_blocking(move || {
        for source in &sources {
            let path = std::path::Path::new(source);
            owner
                .create_dir_all_owned(path)
                .map_err(|e| format!("准备 bind 挂载源目录 {} 失败: {e}", path.display()))?;
            owner
                .chown_path(path)
                .map_err(|e| format!("chown bind 挂载源目录 {} 失败: {e}（workspace_uid 配置与 runner 进程身份不匹配？）", path.display()))?;
        }
        Ok(())
    })
    .await
    .expect("ensure_bind_mount_sources 任务 panic")
}

pub use super::executor::RunOutcome;

/// 【#89】容器进程确认退出之后，给日志流排空剩余缓冲行的宽限期。正常容器退出时 stdout/
/// stderr 应该立刻关闭、毫秒到秒级内收到 EOF；超过这个宽限还收不到 EOF，说明有孤儿进程
/// 继承了 fd 一直不关（比如容器里 fork 出的后台进程），日志排空会被无限卡住——所以限时
/// 强制停止。这个数字不跟 `stop_grace_period`（2h，覆盖最长冷构建）挂钩，是两件完全不同
/// 的事：这里只等"容器退出后把已经产出的日志行冲出来"，不是等构建过程本身。team-lead 拍板
/// 先给 15s 能跑的默认值，之后有真实数据再调；要做成配置项等有需求再说。
const LOG_DRAIN_GRACE: std::time::Duration = std::time::Duration::from_secs(15);

/// `docker run` 的**共享容器参数**（32 号 §4.1 第 3 条）。
///
/// # 为什么是「结构化描述 + 各自渲染」而不是直接返回一串 argv
///
/// 两条路径的**提交形态不同**：单发路径拼的是 `docker run` 的 CLI argv，计划路径（`docker_plan.rs`）
/// 走 Engine API 的 JSON 字段（`HostConfig.Binds` / `Env` / `WorkingDir`…）。返回一份 CLI argv
/// 服务不了后者，而各写一份又要回到"单发路径加了个参数、计划路径没加"——那正是本条要消灭的形态。
/// 所以共享的是**值**，渲染各自做。
///
/// # 🔴 顺序是契约的一部分
///
/// [`ContainerRunSpec::to_docker_run_args`] 产出的参数顺序**必须与抽取前逐元素一致**，
/// 由回归测试 `docker_run_args_match_the_pre_extraction_order` 钉住。验收标准是
/// **单发路径 argv 逐字未变**，不是"新函数能用"。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ContainerRunSpec {
    pub extra_hosts: Vec<String>,
    pub proxy_env: Vec<(String, String)>,
    pub network: Option<String>,
    pub user: Option<String>,
    pub cpus: Option<String>,
    pub cpuset: Option<String>,
    pub memory: Option<String>,
    /// `(源, 目标)`。第一项恒为 workspace（或 legacy worktree 时的 `workspace_root`）的"同宿主路径"自挂载。
    pub binds: Vec<(String, String)>,
    /// 只读挂载 `(源, 目标)`（渲染为 `-v {source}:{target}:ro`），仅在存在活跃插件 shims 时非空。
    pub ro_binds: Vec<(String, String)>,
    /// 已展开的 `(K, V)`。**顺序不确定**——来自 `expand_env` 的 HashMap 迭代序，抽取前就是这样。
    pub env: Vec<(String, String)>,
    pub working_dir: String,
    /// 容器标签，来自 [`build_container_labels`]——`--label k=v`，恢复路径靠它确证归属。
    pub labels: Vec<(String, String)>,
}

impl ContainerRunSpec {
    /// 渲染成 `docker run` 的参数。不含 `run/--rm/--name` 头，也不含 image 与 command 尾
    /// ——那三段是各路径自己的事。顺序与抽取前逐元素一致（见类型文档）。
    ///
    /// ⚠️ `env` 的**顺序**沿用抽取前的 HashMap 迭代序（不确定）。两件事随之而来：
    /// 单发路径 argv 在这一段**本来就不是逐次固定的**（不是本次改动引入的）；回归测试因此
    /// 对这一段只比集合。要改成确定序（按 key 排序）是**独立的行为变更**，不在
    /// "argv 逐字未变"的授权范围内，没顺手做。
    pub fn to_docker_run_args(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for host in &self.extra_hosts {
            out.push("--add-host".to_string());
            out.push(host.clone());
        }
        for (k, v) in &self.proxy_env {
            out.push("-e".to_string());
            out.push(format!("{k}={v}"));
        }
        if let Some(network) = &self.network {
            out.push("--network".to_string());
            out.push(network.clone());
        }
        if let Some(user) = &self.user {
            out.push("--user".to_string());
            out.push(user.clone());
        }
        if let Some(cpus) = &self.cpus {
            out.push("--cpus".to_string());
            out.push(cpus.clone());
        }
        if let Some(cpuset) = &self.cpuset {
            out.push("--cpuset-cpus".to_string());
            out.push(cpuset.clone());
        }
        if let Some(memory) = &self.memory {
            out.push("--memory".to_string());
            out.push(memory.clone());
        }
        for (source, target) in &self.binds {
            out.push("-v".to_string());
            out.push(format!("{source}:{target}"));
        }
        for (source, target) in &self.ro_binds {
            out.push("-v".to_string());
            out.push(format!("{source}:{target}:ro"));
        }
        for (k, v) in &self.env {
            out.push("-e".to_string());
            out.push(format!("{k}={v}"));
        }
        // 标签放在最末尾：`--label` 的位置对 docker 无语义，追加在后面可以**最大程度不动**
        // 既有的 argv 顺序（那条顺序由回归测试逐元素钉着）。
        for (k, v) in &self.labels {
            out.push("--label".to_string());
            out.push(format!("{k}={v}"));
        }
        out
    }
}

/// 构建容器的标签——**恢复路径确证归属的唯一依据**（32 号 §五），也是标签的**唯一来源**。
///
/// 为什么必须是一个函数而不是两条路径各自拼：单发路径经
/// [`ContainerRunSpec::to_docker_run_args`] 落成 `--label`，计划路径经
/// `docker_plan::container_from_run_spec` 落成 `CreateContainerRequest.labels`——**两条路径
/// 各拼一份的话，"加了 forge.job 忘了 forge.runner" 这种事不会有任何东西发现**，
/// 而它的后果是恢复扫描找不到自己的容器（§67 / §㊾）。
///
/// 两项各自的用途不同，缺一不可：
///   · `forge.runner=<runnerId>` —— 启动恢复按它**枚举本 runner 名下的全部构建容器**。
///     少了它，扫描会返回空集，而"空集"与"真的没有残留"输出一模一样。
///   · `forge.job=<jobId>` —— 把容器关联到具体的 execution（本地恢复记录也是按 job 存的）。
pub fn build_container_labels(runner_id: &str, job_id: &str) -> Vec<(String, String)> {
    vec![
        ("forge.runner".to_string(), runner_id.to_string()),
        ("forge.job".to_string(), job_id.to_string()),
    ]
}

/// 容器内默认兜底 `PATH`（当用户 `spec.env` 未指定且镜像 `Config.Env` 未声明 `PATH=` 时使用）。
pub const DEFAULT_CONTAINER_PATH: &str =
    "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// 活跃插件 shims 注入容器时的只读挂载与镜像原 `PATH` 上下文（docs/design/47 §4.6）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShimMountContext {
    pub forge_bin_dir: std::path::PathBuf,
    pub runtime_dir: std::path::PathBuf,
    pub image_default_path: Option<String>,
}

/// 判定给定槽位 `job_workspace`（如 `/srv/forge/ws/<projId>/<proj>/<tag>/src`）是否存在活跃插件 shims。
pub fn detect_active_runtime_dir(workspace_root: &Path, job_workspace: &str) -> Option<std::path::PathBuf> {
    let ws_src = Path::new(job_workspace);
    if ws_src == workspace_root {
        return None;
    }
    let slot_dir = ws_src.parent()?;
    let runtime_dir = slot_dir.join(".runtime");
    let bin_dir = runtime_dir.join("bin");
    let mut entries = std::fs::read_dir(&bin_dir).ok()?;
    entries.next()?.ok()?;
    Some(runtime_dir)
}

/// 判断 `job_workspace` 是否是依赖上级 `<workspace_root>/repos/` 的 legacy git worktree。
/// 仅在 `src/.git` 是普通文件且 `gitdir:` 指向 `<workspace_root>/repos/` 时返回 `true`；
/// 其余所有 CAS / full / changeset 槽位均返回 `false`，收紧为仅挂载 `ws/<key>/src:rw` 最小沙箱。
pub fn is_legacy_git_worktree_needing_root_mount(workspace_root: &Path, job_workspace: &str) -> bool {
    let dot_git = Path::new(job_workspace).join(".git");
    let Ok(meta) = std::fs::symlink_metadata(&dot_git) else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    let Ok(raw) = std::fs::read_to_string(&dot_git) else {
        return false;
    };
    let Some(gitdir_raw) = raw
        .lines()
        .find_map(|line| line.trim().strip_prefix("gitdir:"))
        .map(str::trim)
    else {
        return false;
    };
    let gitdir_path = if Path::new(gitdir_raw).is_absolute() {
        std::path::PathBuf::from(gitdir_raw)
    } else {
        Path::new(job_workspace).join(gitdir_raw)
    };
    let repos_dir = workspace_root.join("repos");
    gitdir_path.starts_with(&repos_dir)
        || std::fs::canonicalize(&gitdir_path)
            .ok()
            .zip(std::fs::canonicalize(&repos_dir).ok())
            .is_some_and(|(g, r)| g.starts_with(r))
}

/// 通过 `docker image inspect` 读取构建镜像自身的原始 `PATH` 环境变量。
async fn inspect_docker_image_path(io: &impl ImageIo, image: &str) -> Option<String> {
    let args = [
        "image",
        "inspect",
        "--format",
        "{{range .Config.Env}}{{println .}}{{end}}",
        image,
    ];
    let fut = io.docker(&args);
    let Ok(Ok(out)) = tokio::time::timeout(std::time::Duration::from_secs(5), fut).await else {
        return None;
    };
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        if let Some(val) = line.strip_prefix("PATH=")
            && !val.trim().is_empty()
        {
            return Some(val.trim().to_string());
        }
    }
    None
}

/// 在启动构建容器前探测当前槽位的活跃 shim 上下文（单发 `run_container` 与计划 `execute_plan` 共用）。
pub async fn prepare_container_shim_context(
    workspace_root: &Path,
    spec: &JobSpec,
    resolved_image: &str,
) -> Option<ShimMountContext> {
    prepare_shim_with_io(workspace_root, spec, resolved_image, &DockerCli).await
}

async fn prepare_shim_with_io(
    workspace_root: &Path,
    spec: &JobSpec,
    resolved_image: &str,
    io: &impl ImageIo,
) -> Option<ShimMountContext> {
    let runtime_dir = detect_active_runtime_dir(workspace_root, &spec.workspace)?;
    let forge_bin_dir = workspace_root.join(".forge-bin");
    if !forge_bin_dir.join("forge-shim").is_file() {
        let _ = super::shim_program::ensure_installed(workspace_root);
    }
    let image_default_path = if spec.env.contains_key("PATH") {
        None
    } else {
        inspect_docker_image_path(io, resolved_image).await
    };
    Some(ShimMountContext {
        forge_bin_dir,
        runtime_dir,
        image_default_path,
    })
}

/// 组装 [`ContainerRunSpec`]——保持原签名与无 shim 行为完全兼容（委托 `shim_ctx = None`）。
#[cfg(test)]
pub fn build_run_spec(
    job_id: &str,
    runner_id: &str,
    workspace_root: &Path,
    spec: &JobSpec,
    facts: &SlotFacts,
    relay_port: Option<u16>,
    proxy_advertise_addr: &str,
) -> ContainerRunSpec {
    build_run_spec_with_sandbox(
        job_id,
        runner_id,
        workspace_root,
        spec,
        facts,
        relay_port,
        proxy_advertise_addr,
        None,
    )
}

/// 支持最小挂载沙箱与可选插件 shim 只读挂载的 [`ContainerRunSpec`] 组装入口。
#[allow(clippy::too_many_arguments)]
pub fn build_run_spec_with_sandbox(
    job_id: &str,
    runner_id: &str,
    workspace_root: &Path,
    spec: &JobSpec,
    facts: &SlotFacts,
    relay_port: Option<u16>,
    proxy_advertise_addr: &str,
    shim_ctx: Option<&ShimMountContext>,
) -> ContainerRunSpec {
    let mut out = ContainerRunSpec {
        working_dir: (*spec.workspace).clone(),
        labels: build_container_labels(runner_id, job_id),
        ..Default::default()
    };

    if let Some(port) = relay_port {
        if proxy_advertise_addr == "host.docker.internal" {
            out.extra_hosts
                .push("host.docker.internal:host-gateway".to_string());
        }
        for var in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
            out.proxy_env.push((
                var.to_string(),
                format!("http://{proxy_advertise_addr}:{port}"),
            ));
        }
    }

    out.network = spec.docker_args.get("network").cloned();
    out.user = spec.docker_args.get("user").cloned();
    for stray in ["cpus", "memory", "cpuset-cpus"] {
        if spec.docker_args.contains_key(stray) {
            tracing::warn!(
                job_id,
                key = stray,
                "JobSpec.dockerArgs 携带了 runner 侧资源 key，已忽略（见本文件头注释）"
            );
        }
    }
    out.cpus = facts.docker_cpus_arg.clone();
    out.cpuset = facts.docker_cpuset_arg.clone();
    out.memory = facts.docker_memory_arg.clone();

    // 最小容器挂载沙箱（docs/design/47 §4.6）：
    // 非 legacy git worktree 槽位仅挂载 `ws/<key>/src:rw`，物理隔离全局 `cas/`、其他 `ws/*` 与父目录账本文件。
    let primary_mount = if is_legacy_git_worktree_needing_root_mount(workspace_root, &spec.workspace) {
        workspace_root.display().to_string()
    } else {
        (*spec.workspace).clone()
    };
    out.binds.push((primary_mount.clone(), primary_mount));
    for mount in &spec.mounts {
        out.binds
            .push(((*mount.volume).clone(), (*mount.path).clone()));
    }

    out.env = expand_env(&spec.env, facts).into_iter().collect();
    for (k, v) in [
        ("FORGE_CPUS", facts.cpus.clone()),
        ("FORGE_CPUSET", facts.cpuset.clone()),
        ("FORGE_MEMORY_MB", facts.memory_mb.clone()),
        ("FORGE_JOB_ID", job_id.to_string()),
        ("FORGE_PROJECT", (*spec.project).clone()),
        (
            forge_proto::artifact_encoding::FORGE_RUNNER_ARTIFACT_ENCODINGS_ENV,
            forge_proto::artifact_encoding::default_supported_artifact_encodings().to_string(),
        ),
    ] {
        out.env.push((k.to_string(), v));
    }

    if let Some(ctx) = shim_ctx {
        let forge_bin_str = ctx.forge_bin_dir.display().to_string();
        out.ro_binds.push((forge_bin_str.clone(), forge_bin_str));
        out.ro_binds.push((
            ctx.runtime_dir.display().to_string(),
            super::shim_program::CONTAINER_RUNTIME_DIR.to_string(),
        ));

        let shim_bin = super::shim_program::CONTAINER_RUNTIME_BIN_DIR;
        if let Some((_, existing_path)) = out.env.iter_mut().find(|(k, _)| k == "PATH") {
            *existing_path = format!("{shim_bin}:{existing_path}");
        } else {
            let orig_path = ctx
                .image_default_path
                .as_deref()
                .unwrap_or(DEFAULT_CONTAINER_PATH);
            out.env
                .push(("PATH".to_string(), format!("{shim_bin}:{orig_path}")));
        }
        out.env
            .push(("FORGE_WORKSPACE".to_string(), (*spec.workspace).clone()));
        out.env.push((
            "FORGE_SHIM_RUNTIME_DIR".to_string(),
            super::shim_program::CONTAINER_RUNTIME_DIR.to_string(),
        ));
    }

    out
}

/// 执行一次 `docker run`，日志逐行进 JobLog，返回退出结果。
///
/// `cancel`：由外部（心跳循环收到 cancelJobIds 时）置位并对容器发 `docker kill`；
/// 本函数只在子进程退出后检查这个标志，用来区分"是我们自己杀的"还是"它自己非零退出"——
/// 不做主动轮询，被动依赖外部把子进程真正杀死后 wait() 自然返回。
#[allow(clippy::too_many_arguments)] // 一次性传入的 docker run 编排参数，不为凑上限打包 struct
pub async fn run_container(
    job_id: &str,
    runner_id: &str,
    workspace_root: &Path,
    spec: &JobSpec,
    resolved_image: &str,
    facts: &SlotFacts,
    log: &mut JobLog<'_>,
    cancel: Arc<AtomicBool>,
    timeouts: ExecutionTimeouts,
    termination: Arc<TerminationLatch>,
    relay_port: Option<u16>,
    proxy_advertise_addr: &str,
) -> Result<RunOutcome> {
    let container_name = format!("forge-build-{job_id}");

    let mut command = Command::new("docker");
    command
        .arg("run")
        .arg("--rm")
        .arg("--name")
        .arg(&container_name);
    // 刻意不加 -t：保住 stdout/stderr 分流、避免 ANSI 重绘刷屏（design/10 决策一）。

    // 【#16】共享参数一律经 `build_run_spec`——计划执行路径用的是**同一个来源**，
    // 所以"单发路径加了个参数、计划路径没加"这类漏改不会再发生。
    // 顺序契约由 `docker_run_args_match_the_pre_extraction_order` 钉住。
    let shim_ctx = prepare_container_shim_context(workspace_root, spec, resolved_image).await;
    let run_spec = build_run_spec_with_sandbox(
        job_id,
        runner_id,
        workspace_root,
        spec,
        facts,
        relay_port,
        proxy_advertise_addr,
        shim_ctx.as_ref(),
    );
    for arg in run_spec.to_docker_run_args() {
        command.arg(arg);
    }

    command.arg("-w").arg(&run_spec.working_dir);
    command.arg(resolved_image);
    // command 直接 argv，不过 shell——无注入面（docs 明确的安全属性，禁止改成 sh -c）。
    for arg in &spec.command {
        command.arg(arg);
    }

    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("启动构建容器失败: {container_name}"))?;

    let stdout = child.stdout.take().context("无法获取 stdout")?;
    let stderr = child.stderr.take().context("无法获取 stderr")?;
    let (line_tx, mut line_rx) = mpsc::channel::<String>(256);

    let stdout_task = tokio::spawn(forward_lines(stdout, "stdout", line_tx.clone()));
    let stderr_task = tokio::spawn(forward_lines(stderr, "stderr", line_tx.clone()));
    drop(line_tx);

    let mut wait_task = tokio::spawn(async move { child.wait().await });

    // 【#89】日志排空和容器退出并发进行，谁先完成谁主导：
    // - 日志两路都 EOF（channel 关闭）→ 正常路径，等容器退出码。
    // - 容器先退出 → 给日志一个 `LOG_DRAIN_GRACE` 短宽限期 flush 剩余缓冲行；超时说明有
    //   孤儿进程继承了 fd 一直不关，强制停止读取、标记日志可能被截断，不再无限等。日志缺
    //   尾巴和构建本身失败是两回事，这里不因此改变退出结果。
    let max_run_sleep = tokio::time::sleep(timeouts.max_run);
    tokio::pin!(max_run_sleep);
    let idle_sleep = tokio::time::sleep(timeouts.idle);
    tokio::pin!(idle_sleep);
    let mut rx_open = true;
    let mut timed_out_in_loop = false;

    let mut exit_status: Option<std::process::ExitStatus> = None;
    loop {
        tokio::select! {
            line = line_rx.recv(), if rx_open => {
                match line {
                    Some(line) => {
                        log.append(&line).await;
                        idle_sleep
                            .as_mut()
                            .reset(tokio::time::Instant::now() + timeouts.idle);
                    }
                    None => {
                        rx_open = false;
                    }
                }
            }
            result = &mut wait_task => {
                let drain = async {
                    while let Some(line) = line_rx.recv().await {
                        log.append(&line).await;
                    }
                };
                if tokio::time::timeout(LOG_DRAIN_GRACE, drain).await.is_err() {
                    tracing::warn!(job_id, "容器已退出但日志流在宽限期内未 EOF（疑似孤儿进程继承 fd），日志可能被截断");
                    log.append("[forge] 日志流在容器退出后未 EOF，日志可能被截断").await;
                }
                exit_status = Some(
                    result
                        .context("等待子进程失败")?
                        .context("docker run 执行失败")?,
                );
                break;
            }
            () = &mut max_run_sleep => {
                if termination.try_set(TerminationReason::ExecutionTimeout) {
                    let msg = format_timeout_reason(TerminationReason::ExecutionTimeout, timeouts);
                    tracing::warn!(job_id, container_name, %msg, "容器执行总时长超时，准备强制终止");
                    log.append(&format!("[forge] ✕ {msg}")).await;
                }
                timed_out_in_loop = true;
                break;
            }
            () = &mut idle_sleep => {
                if termination.try_set(TerminationReason::IdleTimeout) {
                    let msg = format_timeout_reason(TerminationReason::IdleTimeout, timeouts);
                    tracing::warn!(job_id, container_name, %msg, "容器执行无输出空闲超时，准备强制终止");
                    log.append(&format!("[forge] ✕ {msg}")).await;
                }
                timed_out_in_loop = true;
                break;
            }
        }
    }

    if timed_out_in_loop {
        terminate_container_for_timeout(&container_name).await;
        match tokio::time::timeout(Duration::from_secs(30), &mut wait_task).await {
            Ok(res) => {
                let _ = res;
            }
            Err(_) => {
                tracing::warn!(job_id, container_name, "超时终止容器后 docker run 进程在 30s 内未退出，强行 abort 等待任务");
                wait_task.abort();
            }
        }
        let drain = async {
            while let Some(line) = line_rx.recv().await {
                log.append(&line).await;
            }
        };
        let _ = tokio::time::timeout(Duration::from_secs(2), drain).await;
    }

    // 【#89 补充，reviewer 实测确认的遗漏】drain 超时后（孤儿进程继承 fd、`forward_lines` 永不
    // EOF），这两个 task 的 await 会变成新的挂起点——`forward_lines` 还堵在 `next_line()` 上，
    // 无条件 await 照样无限挂。这里改成有界 await：正常路径（channel 已关、`forward_lines`
    // 早已退出）即时返回；孤儿场景超时后 `abort()`，把 runner 这边占着的读端 fd 释放掉、不再
    // 无限挂（复用 `LOG_DRAIN_GRACE` 作为有界）。#85 的 panic 捕获语义保留在 `Ok(Err)` 分支。
    for (name, mut task) in [("stdout", stdout_task), ("stderr", stderr_task)] {
        match tokio::time::timeout(LOG_DRAIN_GRACE, &mut task).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                tracing::warn!(job_id, source = name, error = %err, "日志转发任务异常退出（panic/被取消）");
            }
            Err(_) => {
                task.abort();
                tracing::warn!(
                    job_id,
                    source = name,
                    "日志转发任务在宽限期内未退出（疑似孤儿进程继承 fd），已 abort"
                );
            }
        }
    }

    let reason = termination.get();
    if reason.is_timeout() {
        return Ok(RunOutcome::Failed(format_timeout_reason(reason, timeouts)));
    }
    if cancel.load(Ordering::SeqCst) {
        return Ok(RunOutcome::Canceled);
    }
    let exit_status = exit_status.expect("非超时路径必定已收到子进程退出码");
    if exit_status.success() {
        Ok(RunOutcome::Success)
    } else {
        Ok(RunOutcome::Failed(format!("容器退出码: {exit_status}")))
    }
}

/// 因执行总时长或无输出空闲超时强制终止容器：先给 10s `docker stop -t 10` 优雅退机会，
/// 若 20s 内未返回则兜底 `docker kill`。
pub async fn terminate_container_for_timeout(container_name: &str) {
    let stop_fut = Command::new("docker")
        .args(["stop", "-t", "10", container_name])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    match tokio::time::timeout(Duration::from_secs(20), stop_fut).await {
        Ok(Ok(status)) if status.success() => return,
        Ok(Ok(status)) => {
            tracing::warn!(container_name, exit_status = %status, "超时终止：docker stop 退出码非零，降级 docker kill");
        }
        Ok(Err(err)) => {
            tracing::warn!(container_name, error = %err, "超时终止：docker stop 执行失败，降级 docker kill");
        }
        Err(_) => {
            tracing::warn!(container_name, "超时终止：docker stop 在 20s 内未返回，降级 docker kill");
        }
    }
    cancel_container(container_name).await;
}

/// 取消指定名称的容器。DockerExecutor 只从已经建立的执行控制句柄取得此名称；exec 主流程
/// 不再根据 jobId 推导 Docker 控制面名称。
pub async fn cancel_container(container_name: &str) {
    // 【reviewer 的失败路径审计发现】旧版本返回值直接 `let _ =` 全丢——kill 若因瞬时环境原因
    // 失败（daemon 不可达、socket 权限），容器会不受影响跑到自然结束：产物安静留在磁盘上被
    // 丢弃，job 却报成 canceled，且没有任何日志提示"这次 kill 其实没生效"。某台机器若因环境
    // 原因持续 kill 失败，取消功能会在这台机器上悄悄地、系统性地失效，只能靠"workspace 一直
    // 锁着释放不掉"这种间接症状发现。这里把返回值判掉，失败就打一条 warn——把"静默"降级成
    // "可查"，不需要更复杂的处理（cancel flag 已经置位，job 结果最终仍会走 canceled 分支，
    // 只是要让人知道对应的容器可能还在跑）。
    match Command::new("docker")
        .args(["kill", container_name])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
    {
        Ok(status) if status.success() => {}
        Ok(status) => {
            tracing::warn!(container_name, exit_status = %status, "docker kill 退出码非零，取消可能未生效（容器或许仍在跑）")
        }
        Err(err) => {
            tracing::warn!(container_name, error = %err, "docker kill 命令本身执行失败，取消可能未生效（容器或许仍在跑）")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ResourcesConfig;
    use std::os::unix::fs::PermissionsExt;

    // ─────────────────────────────────────────────────────────────────────────
    // workspace 可写性探针（2026-08-28 生产缺陷修复）的回归测试。
    //
    // 【§㊸ 自查：有没有一个更笨的实现也能通过这组测试？】有——一个"永远返回不可写"的
    // 探针能通过下面所有"不可写 → Err"的断言。所以这组测试必须成对：负例（写不进必须
    // 被拦下）之外必须有正例（可写必须放行）——"永远拒绝"的实现会被正例打死。同理还补了
    // "名字形式的 --user 返回 None（跳过）"，打死"永远报错"的另一种笨实现。
    // ─────────────────────────────────────────────────────────────────────────

    fn probe_dir(tag: &str) -> std::path::PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "forge-runner-test-probe-{tag}-{}-{}",
            std::process::id(),
            id
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 当前进程身份的 ContainerUser——runner 进程 == 容器身份（cc 系 runner 的常态），
    /// 探针走"直接试写"主路径，不依赖 root、不依赖外部命令，CI 上有完全的区分力。
    fn current_user() -> ContainerUser {
        let (uid, gid) = crate::ownership::current_identity();
        ContainerUser {
            uid,
            gid: Some(gid),
        }
    }

    /// 【负例】目录 mode 被故意设成当前进程写不进去的样子（0o555：owner 无 w 位），
    /// 探针必须在**没有起任何容器**的情况下返回 Err——这正是生产事故的形态：
    /// 目录存在、属主"看起来正常"，但目标身份写不进。断言不绑定具体修法（uid 策略换
    /// 一套实现，这条测的仍是"权限问题必须在提交构建前被显式拦住"这个不变量）。
    #[tokio::test]
    async fn workspace_probe_fails_when_dir_is_not_writable_by_the_container_identity() {
        if crate::ownership::root_bypasses_dac_skip(
            "workspace_probe_fails_when_dir_is_not_writable_by_the_container_identity",
        ) {
            return;
        }
        let dir = probe_dir("ro");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let user = current_user();

        let result = verify_workspace_writable(&user, &dir).await;

        let msg = result.expect_err("目录 0o555、容器身份无写权限位，探针必须失败");
        // 错误信息必须是人话：点出"目录与容器身份不匹配"这个真因，并三方并列带出
        // runner 进程身份 / 容器目标 uid / 目录属主——2026-08-28 事故五台机器三坏两好，
        // 分界线就是 runner 进程 uid（gl=0 / cc=1000），最终验收要逐台对照，这个字段
        // 不 SSH 上机器就必须能从错误信息里读出来。
        //
        // 【断言强度】全部用「标签+值」的整体子串断言（值由测试自己 stat 出真值再拼进去），
        // 不是裸 `contains("属主")`——后者连"值丢了、只剩模板里的字"都拦不住（"目录属主 {}"
        // 这几个字本来就印在模板里）。同理 uid 也不能裸 contains：501 会匹配进 1501/mode
        // 八进制串里任何一个数字。
        use std::os::unix::fs::MetadataExt;
        let dir_md = std::fs::symlink_metadata(&dir).unwrap();
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            dir_md.permissions().mode() & 0o777
        };
        assert!(
            msg.contains("不匹配"),
            "错误信息必须点出真因（属主/身份不匹配），实际: {msg}"
        );
        assert!(
            msg.contains(&format!("--user {}:{}", user.uid, user.gid.unwrap())),
            "容器目标身份必须以「--user uid:gid」原样出现（uid {} gid {}），实际: {msg}",
            user.uid,
            user.gid.unwrap(),
        );
        assert!(
            msg.contains(&format!("runner 进程身份 uid {}", user.uid)),
            "runner 进程身份必须「标签+值」整体出现（此处测试进程 == 容器身份，uid {uid}），实际: {msg}",
            uid = user.uid,
        );
        assert!(
            msg.contains(&format!("目录属主 {}:{}", dir_md.uid(), dir_md.gid())),
            "目录属主必须「标签+值」整体出现（stat 真值 {}:{}），实际: {msg}",
            dir_md.uid(),
            dir_md.gid(),
        );
        assert!(
            msg.contains(&format!("mode {:o}", mode)),
            "目录权限位必须「标签+值」整体出现（stat 真值 {:o}），实际: {msg}",
            mode,
        );
        assert!(
            msg.contains("workspace_uid"),
            "错误信息必须给出下一步动作（检查 workspace_uid 配置），实际: {msg}"
        );
        // 哨兵不能残留（写失败路径上它本来就没建成，但锁死这个行为）——探针结束后
        // 目录里必须一个条目都不多。
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            0,
            "探针失败路径不应残留任何哨兵条目"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 【🔴 阻断项回归，2026-08-28 复核实证的攻击构造】目录 0o555（容器建不了新条目）+
    /// 目录内**已存在一个可写的哨兵**（模拟上次探针被 SIGKILL 打断/清理失败留下的残留）
    /// ⇒ 探针必须判不可写。旧实现（`File::create` 固定名）对已存在文件是"打开并截断"，
    /// 只需文件可写就成功 ⇒ 误放；且 0o555 目录里 `remove_file` 必然失败被 `let _ =` 吞掉
    /// ⇒ 哨兵永远清不掉、之后每次探针都误放（自我永续）。
    ///
    /// 按复核者的写法：**同一测试先断言"容器真实行为=新建条目失败"作为前提**（§㊺——
    /// 先确认测试的前提成立，再断言被测对象）。残留文件故意用旧实现的固定名
    /// `.forge-writable-probe`：如果有人把实现退回"固定名 + open-已存在"的形态，这条
    /// 测试立刻红。
    #[tokio::test]
    async fn workspace_probe_cannot_be_fooled_by_a_leftover_writable_sentinel() {
        // root 下"0o555 造不可写"不成立（见 root_bypasses_dac_skip 的文档）——整条跳过；
        // 非 root 下仍保留下面的前提断言，防止"前提悄悄失效还假装在测"。
        if crate::ownership::root_bypasses_dac_skip(
            "workspace_probe_cannot_be_fooled_by_a_leftover_writable_sentinel",
        ) {
            return;
        }
        let dir = probe_dir("attack");
        // 植入残留：先在可写状态下建好文件，再收紧目录权限（顺序不能反）。
        let remnant = dir.join(".forge-writable-probe"); // 旧实现的固定哨兵名
        std::fs::write(
            &remnant,
            b"leftover from a probe that was SIGKILLed mid-flight",
        )
        .unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();

        // 【前提，§㊺】先证明"容器真实行为"确实是失败：当前身份（即容器身份）在 0o555
        // 目录里新建一个全新名字的条目必然 EACCES。前提不成立时这条测试什么都没测。
        let fresh = dir.join(format!(
            ".attack-precondition.{}.{}",
            std::process::id(),
            line!()
        ));
        assert!(
            std::fs::File::create(&fresh).is_err(),
            "测试前提不成立：0o555 目录里居然能新建条目（root 环境？）——前提失效时本测试无区分力"
        );
        assert!(!fresh.exists(), "前提探测自身不能留下痕迹");

        // 被测对象：目录里有一个可写的残留哨兵，探针必须仍然判不可写。
        let result = verify_workspace_writable(&current_user(), &dir).await;
        let msg = result.expect_err(
            "🔴 误放：目录对新条目不可写，探针却放行了——这正是复核实证的自我永续缺陷形态",
        );
        assert!(msg.contains("不匹配"), "错误信息必须点出真因，实际: {msg}");
        // 残留文件必须原样保留——探针不得动（截断/删除）目录里的既有文件：0o555 下
        // unlink 也需要目录写权限，旧实现连这一步都是静默失败的。
        assert!(remnant.exists(), "探针不得删除/截断目录里的既有残留文件");
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            1,
            "探针结束后目录里应该只有植入的那个残留，不应多出任何哨兵条目"
        );

        // 收尾：恢复权限才能清理。
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 【正例，§㊸ 的反例测试】目录可写时探针必须放行——打死"永远返回不可写"的笨实现。
    /// 一个无论目录什么状态都报 WORKSPACE_NOT_WRITABLE 的探针，能让上面那条负例变绿，
    /// 却会让这条正例变红：两条合在一起，笨实现没有藏身之处。
    #[tokio::test]
    async fn workspace_probe_passes_when_dir_is_writable_by_the_container_identity() {
        let dir = probe_dir("rw");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let user = current_user();

        verify_workspace_writable(&user, &dir)
            .await
            .expect("目录 0o755、属主就是容器身份，探针必须放行");
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            0,
            "探针成功后必须清掉哨兵目录，不能把探针痕迹留给 manifest/构建"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 【边界】目录不存在：探针不能 panic，也不能静默放行——run_one 里目录刚建过，这里
    /// 探到不存在本身是异常，按失败处理（消息里能看到原因）。
    #[tokio::test]
    async fn workspace_probe_fails_cleanly_when_dir_does_not_exist() {
        let dir = probe_dir("missing");
        let _ = std::fs::remove_dir_all(&dir);
        let user = current_user();

        let result = verify_workspace_writable(&user, &dir).await;
        assert!(result.is_err(), "目录不存在不该被当成可写放行: {result:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_container_user_accepts_numeric_forms_only() {
        assert_eq!(
            parse_container_user("1000:1000"),
            Some(ContainerUser {
                uid: 1000,
                gid: Some(1000)
            })
        );
        assert_eq!(
            parse_container_user("1000"),
            Some(ContainerUser {
                uid: 1000,
                gid: None
            })
        );
        assert_eq!(
            parse_container_user(" 1000 : 1000 "),
            Some(ContainerUser {
                uid: 1000,
                gid: Some(1000)
            }),
            "docker 允许的空白应被容忍"
        );
        // 名字形式：宿主侧无从解析（那是按容器内 /etc/passwd 查的），必须返回 None 让调用方
        // 跳过探针，不能瞎猜一个 uid 出来假装验证过（§㊺）。
        assert_eq!(parse_container_user("builder"), None);
        assert_eq!(parse_container_user("builder:builder"), None);
        assert_eq!(parse_container_user(""), None);
        assert_eq!(parse_container_user("not-a-uid"), None);
    }

    // ─────────────────────────────────────────────────────────────────────────
    // root 分支（child_identity_probe）的覆盖——§㊻：修一条从未执行过的路径时，它的
    // 第一次真正执行也是这次改动的一部分。这条路径是 gl 三台（root runner）生产上唯一
    // 会走的探针分支，合并前一行没跑过 = 主场景零覆盖。下面按三层补：
    //
    // 1. 参数层（不执行）：probe_command_spec 是纯函数，"uid/gid 传反了""gid 丢了"
    //    "哨兵路径拼错"在这里被抓住——CI 非 root 也完全可测。
    // 2. 执行层（真实 spawn）：非 root 进程 setuid 到**自己的 euid** 是合法的（POSIX：
    //    目标 ∈ {real, effective, saved} 即可）——所以用 user.uid = 当前 euid 直接调
    //    child_identity_probe，整条"构造 Command → 设 uid/gid → spawn → 查哨兵"在 CI
    //    上真实走一遍，不需要 root。覆盖不到的只剩"切到**别的** uid"这一个 syscall，
    //    而那是 std 的职责，不是这段代码的。
    // 3. 分派层：非 root 下 setuid 别的 uid 必 EPERM ⇒ 验证 EPERM 被正确分派进
    //    stat_based_fallback（而不是当成"探针故障"或"不可写"）。
    // ─────────────────────────────────────────────────────────────────────────

    /// 【参数层】spec 必须逐字段正确——uid 是 uid、gid 是 gid、哨兵路径原样、程序是 mkdir。
    /// 这层专门打死"uid/gid 传反了"：传反的话 uid==1000,gid==Some(1000) 的断言会红。
    #[test]
    fn probe_command_spec_maps_uid_gid_and_sentinel_correctly() {
        let sentinel = Path::new("/tmp/ws/.forge-writable-probe.42.99.0");
        let spec = probe_command_spec(
            ContainerUser {
                uid: 1000,
                gid: Some(1000),
            },
            sentinel,
        );
        assert_eq!(
            spec,
            ProbeCommandSpec {
                program: "mkdir",
                sentinel: sentinel.to_path_buf(),
                uid: 1000,
                gid: Some(1000),
            }
        );

        // `--user` 只给 uid（"1000"）⇒ gid 必须是 None（动 egid 反而会偏离 docker 行为）。
        let spec_no_gid = probe_command_spec(
            ContainerUser {
                uid: 1000,
                gid: None,
            },
            sentinel,
        );
        assert_eq!(spec_no_gid.gid, None, "--user 只给 uid 时不得伪造 gid");
        assert_eq!(spec_no_gid.uid, 1000);

        // uid/gid 数值不同时更狠的对照：uid=1234 / gid=5678，两个字段谁也不是谁。
        let spec_distinct = probe_command_spec(
            ContainerUser {
                uid: 1234,
                gid: Some(5678),
            },
            sentinel,
        );
        assert_eq!(
            (spec_distinct.uid, spec_distinct.gid),
            (1234, Some(5678)),
            "uid/gid 传反会在这里红"
        );
    }

    /// 【执行层，真实 spawn】user.uid = 当前进程 euid：setuid 到自己的 euid 对非 root 进程
    /// 合法 ⇒ 整条子进程路径（Command 构造 → uid/gid 设置 → spawn mkdir → 哨兵目录落盘确认）
    /// 在 CI 上真实执行。**这测的不是"编译得过"**：如果 Command 构造、参数传递、spawn、
    /// 哨兵确认任何一环坏了（比如 argv 拼错、mkdir 没拿到路径），这条测试立刻红。
    #[test]
    fn child_identity_probe_actually_spawns_mkdir_and_confirms_the_sentinel() {
        let dir = probe_dir("child-exec");
        let sentinel = unique_sentinel_dir(&dir);
        let (euid, egid) = crate::ownership::current_identity();

        let result = child_identity_probe(
            ContainerUser {
                uid: euid,
                gid: Some(egid),
            },
            &sentinel,
            euid,
        );
        result.expect("setuid 到自身身份合法，mkdir 应当成功新建哨兵目录——失败说明 Command 构造/spawn/哨兵确认链路坏了");
        assert!(
            sentinel.is_dir(),
            "子进程路径上 mkdir 真的创建过哨兵目录（不是只看退出码）"
        );

        let _ = std::fs::remove_dir(&sentinel);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 【执行层，负例】目录不可写时子路径也必须拦住：user.uid = 当前 euid（合法 setuid）、
    /// 目录 0o555 ⇒ mkdir 以该身份 EACCES 非零退出 ⇒ Err。这验证"退出码非零 → Err"
    /// 这条映射在真实子进程上成立，不是只在代码里读得到。
    #[test]
    fn child_identity_probe_fails_when_the_identity_cannot_write() {
        // root 下 0o555 挡不住当前身份（uid=euid=0 绕过 DAC）——跳过，理由见
        // root_bypasses_dac_skip 的文档；root 形态的负例由 root 专属测试的"root 属主
        // 0755 目录 + uid 1234"构造覆盖。
        if crate::ownership::root_bypasses_dac_skip(
            "child_identity_probe_fails_when_the_identity_cannot_write",
        ) {
            return;
        }
        let dir = probe_dir("child-ro");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let sentinel = unique_sentinel_dir(&dir);
        let (euid, egid) = crate::ownership::current_identity();

        let result = child_identity_probe(
            ContainerUser {
                uid: euid,
                gid: Some(egid),
            },
            &sentinel,
            euid,
        );
        let msg = result.expect_err("目录 0o555、目标身份无写权限位，子进程路径必须失败");
        assert!(
            msg.contains("退出码非零"),
            "失败应来自 mkdir 的非零退出码，实际: {msg}"
        );
        assert!(!sentinel.exists(), "失败路径上不应有哨兵残留");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 【🔴 阻断项回归·路径 2 版】目录 0o555 + 目录内已存在一个**目标身份可写的**哨兵
    /// 文件 ⇒ `mkdir`（必须新建目录项）仍然失败 ⇒ 必须判不可写。旧实现（`touch`）对
    /// 已存在文件只需文件本身可写就成功 ⇒ 同样误放——复核者在 root 环境实测复现过
    /// （touch 已存在文件成功 / mkdir 新建失败 / unlink 失败三条 POSIX 前提）。
    /// 这条测试直接把 sentinel 指到那个已存在文件上，等价于把攻击构造喂给路径 2。
    #[test]
    fn child_identity_probe_cannot_be_fooled_by_a_leftover_writable_sentinel() {
        let dir = probe_dir("child-attack");
        let (euid, egid) = crate::ownership::current_identity();
        // 植入一个"目标身份可写"的残留（当前身份创建 + chmod 666，任何身份都能写它）。
        let remnant = dir.join(".forge-writable-probe");
        std::fs::write(&remnant, b"leftover").unwrap();
        std::fs::set_permissions(&remnant, std::fs::Permissions::from_mode(0o666)).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();

        // 直接以当前身份为目标身份调 child_identity_probe（单元级，绕过 verify 层的
        // euid==uid 分派），攻击构造与生产路径 2 完全一致。
        let result = child_identity_probe(
            ContainerUser {
                uid: euid,
                gid: Some(egid),
            },
            &remnant,
            euid,
        );
        let msg = result.expect_err("🔴 误放（路径 2）：mkdir 对已存在路径必然失败，探针却放行了");
        assert!(
            msg.contains("退出码非零"),
            "失败应来自 mkdir 对已存在路径的非零退出码，实际: {msg}"
        );
        assert!(
            remnant.exists(),
            "残留文件必须原样保留（0o555 下探针也删不掉它，这正是自我永续的现场）"
        );

        // 收尾：恢复权限才能清理。
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 【CI 是 root（.gitlab-ci.yml 的 rust job 无 useradd/su，默认用户即 root，复核者
    /// 核实）——这条测试在 CI 上真实执行"root runner spawn 子进程 setuid 到**别的** uid"
    /// 那条生产 gl 路径；开发机（macOS 非 root）按仓库既有范式（forge-client
    /// download_artifact_error_message_reflects_when_cleanup_itself_fails）打印原因并跳过。】
    ///
    /// 三个断言，正负例 + 路径 2 攻击构造各一：切身份后真的能写（正）、真的不能写（负）、
    /// 残留哨兵骗不过（攻击）。
    #[test]
    fn child_identity_probe_really_drops_to_another_uid_when_running_as_root() {
        let (euid, _) = crate::ownership::current_identity();
        if euid != 0 {
            eprintln!(
                "跳过 child_identity_probe_really_drops_to_another_uid_when_running_as_root：\
                 本进程非 root（euid={euid}），无法真实执行 setuid 到别的 uid——\
                 这条路径由 CI（root 容器）每次真跑覆盖。"
            );
            return;
        }
        use std::os::unix::fs::{PermissionsExt, chown};

        // 正例：目录属主 1234:1234、0755 ⇒ uid 1234 的子进程 mkdir 成功。
        let dir_ok = probe_dir("root-drop-ok");
        chown(&dir_ok, Some(1234), Some(1234)).unwrap();
        let sentinel_ok = unique_sentinel_dir(&dir_ok);
        child_identity_probe(ContainerUser { uid: 1234, gid: Some(1234) }, &sentinel_ok, 0)
            .expect("root 下 setuid(1234) 后在 1234 属主目录里 mkdir 应当成功——失败说明身份切换或子进程链路坏了");
        assert!(
            sentinel_ok.is_dir(),
            "哨兵目录真的被 uid 1234 的子进程创建过"
        );
        let _ = std::fs::remove_dir(&sentinel_ok);

        // 负例：目录属主 root、0755 ⇒ uid 1234 的 mkdir EACCES 失败。身份切换若没生效
        // （setuid 被静默忽略），mkdir 会以 root 成功——这条断言恰好把那个更严重的问题
        // 也拦住。
        let dir_ro = probe_dir("root-drop-ro");
        let sentinel_ro = unique_sentinel_dir(&dir_ro);
        let result = child_identity_probe(
            ContainerUser {
                uid: 1234,
                gid: Some(1234),
            },
            &sentinel_ro,
            0,
        );
        assert!(
            result.is_err(),
            "uid 1234 在 root 属主 0755 目录里 mkdir 应当失败，实际: {result:?}"
        );
        assert!(!sentinel_ro.exists(), "失败路径上不应有哨兵残留");

        // 攻击构造（路径 2）：0o555 root 属主目录 + 目录内一个 uid 1234 可写的残留
        // ⇒ mkdir 新名字仍失败 ⇒ 判不可写。旧 touch 实现会打开那个残留而误放。
        let dir_attack = probe_dir("root-drop-attack");
        let remnant = dir_attack.join(".forge-writable-probe");
        std::fs::write(&remnant, b"leftover").unwrap();
        chown(&remnant, Some(1234), Some(1234)).unwrap();
        std::fs::set_permissions(&remnant, std::fs::Permissions::from_mode(0o666)).unwrap();
        std::fs::set_permissions(&dir_attack, std::fs::Permissions::from_mode(0o555)).unwrap();
        let attack = child_identity_probe(
            ContainerUser {
                uid: 1234,
                gid: Some(1234),
            },
            &remnant,
            0,
        );
        assert!(
            attack.is_err(),
            "🔴 误放（root 路径 2）：残留哨兵可写不代表目录可写，探针却放行了"
        );
        assert!(remnant.exists(), "残留文件必须原样保留");

        std::fs::set_permissions(&dir_attack, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(&dir_ok);
        let _ = std::fs::remove_dir_all(&dir_ro);
        let _ = std::fs::remove_dir_all(&dir_attack);
    }

    /// 【分派层】非 root 进程 setuid 别的 uid 必 EPERM——EPERM 必须被分派进
    /// stat_based_fallback（消息里带"按权限位推断"），**不是**当成探针故障或直接判不可写。
    /// root 环境下 setuid(euid+1) 会成功，这条分派天然不可达——按 euid 分支断言，
    /// 两种环境各自锁住自己能锁的那一半（CI 非 root，锁的正是生产 cc 机的形态）。
    #[test]
    fn child_identity_probe_dispatches_eperm_to_the_stat_fallback() {
        let dir = probe_dir("child-eperm");
        let sentinel = unique_sentinel_dir(&dir);
        let (euid, egid) = crate::ownership::current_identity();
        let unreachable_user = ContainerUser {
            uid: euid.wrapping_add(1),
            gid: Some(egid),
        };

        let result = child_identity_probe(unreachable_user, &sentinel, euid);
        if euid == 0 {
            // root：setuid(euid+1) 成功，mkdir 以 uid+1 跑——目录 0o755 属主 root、other
            // 无写位 ⇒ 失败来自 mkdir 退出码而非 EPERM 分派。若意外成功，说明身份切换
            // 没生效（setuid 被静默忽略），反而是更严重的问题。
            assert!(
                result.is_err(),
                "root 下切到 uid+1 写 root 属主 0755 目录应当失败，实际: {result:?}"
            );
            assert!(!sentinel.exists(), "失败路径上不应有哨兵残留");
            let _ = std::fs::remove_dir(&sentinel);
        } else {
            // 非 root（开发机的常态）：EPERM ⇒ 进 fallback；目录此刻是 0o755 且属主是当前
            // 身份 ⇒ uid+1 无任何写权限位 ⇒ fallback 判不可写，且消息必须自报"推断"。
            // （CI 是 root 走上面分支；EPERM 分派这条在非 root 开发机上持续锁定。）
            let msg =
                result.expect_err("非 root setuid 别的 uid 必 EPERM，应落入 fallback 并判不可写");
            assert!(
                msg.contains("权限位推断"),
                "EPERM 应被分派进 stat 兜底且消息自报启发式，实际: {msg}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 【qa 作用域清单 c】docker 对不存在的 bind 源路径会默默以 root 建目录（08-26
    /// runner-pool-1 实测，表现为完全不像权限问题的 FileNotFoundException …lck）。
    /// 断言：ensure_bind_mount_sources 之后，源路径存在且目录项属主 == owner.uid；
    /// 相对路径（named volume）被跳过、不会在 CWD 里凭空建目录。
    /// 区分力：root 下 owner=1000 有真区分力；非 root 下 owner=自身恒真（无害）。
    #[tokio::test]
    async fn ensure_bind_mount_sources_creates_and_chowns_the_mount_dir_itself() {
        use std::os::unix::fs::MetadataExt;

        let root = probe_dir("mount");
        let cache_dir = root.join("cache/prj_new");
        let (euid, egid) = crate::ownership::current_identity();
        let owner = if euid == 0 {
            crate::ownership::WorkspaceOwner {
                uid: Some(1000),
                gid: Some(1000),
            }
        } else {
            crate::ownership::WorkspaceOwner {
                uid: Some(euid),
                gid: Some(egid),
            }
        };

        let sources = vec![
            cache_dir.to_string_lossy().to_string(),
            "named-volume-not-a-path".to_string(),
        ];
        ensure_bind_mount_sources(&sources, &owner)
            .await
            .expect("确保挂载源目录应当成功");

        let md = std::fs::metadata(&cache_dir)
            .expect("不存在的挂载源路径应当被建出来（否则 docker 会以 root 建）");
        assert_eq!(
            md.uid(),
            owner.uid.unwrap(),
            "挂载源目录项属主必须是 workspace_uid——docker 的静默 root 建目录正是 08-26 那次 FileNotFoundException 的根因"
        );
        // named volume（非绝对路径）不得触发任何磁盘动作。
        assert!(
            !std::path::Path::new("named-volume-not-a-path").exists(),
            "named volume 不是宿主路径，不得在 CWD 建目录"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_memory_units() {
        assert_eq!(parse_memory_to_mb("24g").unwrap(), 24576);
        assert_eq!(parse_memory_to_mb("24G").unwrap(), 24576);
        assert_eq!(parse_memory_to_mb("512m").unwrap(), 512);
        assert_eq!(parse_memory_to_mb("2048k").unwrap(), 2);
        assert_eq!(parse_memory_to_mb("100").unwrap(), 100);
        assert!(parse_memory_to_mb("not-a-number").is_err());
    }

    #[test]
    fn expand_env_substitutes_forge_vars_only() {
        let facts = SlotFacts {
            cpus: "8".into(),
            docker_cpus_arg: Some("8".into()),
            cpuset: "0-7".into(),
            docker_cpuset_arg: Some("0-7".into()),
            memory_mb: "24576".into(),
            docker_memory_arg: Some("24g".into()),
        };
        let mut env = HashMap::new();
        env.insert(
            "GRADLE_OPTS".to_string(),
            "-Dorg.gradle.workers.max=${FORGE_CPUS} -Xmx${FORGE_MEMORY_MB}m".to_string(),
        );
        env.insert("UNRELATED".to_string(), "keep me untouched".to_string());

        let expanded = expand_env(&env, &facts);

        assert_eq!(
            expanded.get("GRADLE_OPTS").unwrap(),
            "-Dorg.gradle.workers.max=8 -Xmx24576m"
        );
        assert_eq!(expanded.get("UNRELATED").unwrap(), "keep me untouched");
    }

    #[test]
    fn slot_facts_auto_cpuset_falls_back_to_unset() {
        // docs/runner/05 的静态分核算法 T10 未实现——"auto" 必须安全地退化为"不设
        // --cpuset-cpus"，而不是把字面量 "auto" 传给 docker（那会直接让 docker run 报错）。
        let cfg = ResourcesConfig {
            max_concurrent: 1,
            per_job_cpus: None,
            per_job_memory: None,
            per_job_cpuset: Some("auto".into()),
        };
        let facts = SlotFacts::from_config(&cfg);
        assert_eq!(facts.cpuset, "");
        assert!(facts.docker_cpuset_arg.is_none());
        assert!(facts.docker_cpus_arg.is_none());
    }

    #[test]
    fn slot_facts_explicit_cpuset_is_kept() {
        let cfg = ResourcesConfig {
            max_concurrent: 2,
            per_job_cpus: Some("8".into()),
            per_job_memory: None,
            per_job_cpuset: Some("0-7".into()),
        };
        let facts = SlotFacts::from_config(&cfg);
        assert_eq!(facts.cpuset, "0-7");
        assert_eq!(facts.docker_cpuset_arg.as_deref(), Some("0-7"));
        assert_eq!(facts.docker_cpus_arg.as_deref(), Some("8"));
    }

    #[test]
    fn image_tag_reads_all_three_source_variants() {
        use forge_proto::generated::job_spec::{
            JobSpecImageArchive, JobSpecImageImage, JobSpecImageTag,
        };
        let tag: JobSpecImageTag = "img:abc123".parse().unwrap();
        let archive: JobSpecImageArchive = "images/app.tar".parse().unwrap();
        let image: JobSpecImageImage = "registry.example.com/app:latest".parse().unwrap();

        assert_eq!(
            image_tag(&JobSpecImage::Archive {
                archive,
                tag: tag.clone()
            }),
            "img:abc123"
        );
        assert_eq!(
            image_tag(&JobSpecImage::Registry { image, tag }),
            "img:abc123"
        );
    }

    // ─────────────────────────────────────────────────────────────────────────
    // 【#16】单发路径 argv 快照——验收标准是「逐字未变」，不是「新函数能用」。
    //
    // 为什么必须是快照而不是"新函数能用"：一个把 `--cpus` 漏掉、或把 `-v` 顺序改了的实现，
    // "新函数能用"完全测不出来，而它会让**所有现有单发构建**悄悄变行为。
    //
    // §㊸ 自查（有没有更笨的实现也能过？）：把 `to_docker_run_args` 写成"返回空 vec"会被
    // 下面第一条断言打死（非 env 部分对不上）。
    //
    // 🔴 **但"把 binds 与 env 两块调换顺序"不会**——2026-09-11 由 reviewer 实测证伪（对调后
    // 27 项全绿，一条都不红）。当时这里写的自查是"也会被打死"，**那句话是错的**，勘误在此就地
    // 更正（按 §㊹：读源码注释的人比读提交信息的人多，错误结论留在注释里就会被下一个人当
    // 前提采信）。
    // 机制：前两条断言都按 `-e` 前缀把参数切成 head / env 两块**分别**比较，这一步恰好丢掉了
    // "env 块相对其它块的位置"这条信息。⇒ 那正是下面第三条
    // `docker_run_args_are_deterministic_end_to_end_when_the_job_env_is_empty` 存在的理由：
    // 它用 `env: {}` 让整条 argv 确定，从而对**整条**逐元素断言，跨块顺序才进入判据。
    // ⚠️ mutation 实测显示它是三条里**唯一**能抓住该扰动的（1/3 红）——不要当冗余删掉。
    //
    // ⚠️ 期望值来自**抽取前的源码**（container.rs 原来的 613-670 行逐行读出来的），
    // 不是跑一遍旧实现抓的——因为旧实现把参数直接喂给 `Command`，没有可捕获的缝。
    // 残余风险是"同一处误读被抄了两遍"；这一条由 `run_container` 的既有行为测试
    // 与人工逐行复核共同兜底，不假装它是机器验证的。
    // ─────────────────────────────────────────────────────────────────────────
    fn run_spec_sample() -> forge_proto::generated::job_spec::JobSpec {
        run_spec_sample_with_env(
            serde_json::json!({ "A": "1", "B": "${FORGE_CPUS}/${FORGE_MEMORY_MB}" }),
        )
    }

    /// `env` 可替换——`env: {}` 时全文唯一的 `-e` 就是那 5 个 `FORGE_*`，而它们是代码里按
    /// 固定顺序 push 的，于是**整条 argv 完全确定**，可以做逐元素断言（见
    /// `docker_run_args_are_deterministic_end_to_end_when_the_job_env_is_empty`）。
    fn run_spec_sample_with_env(
        env: serde_json::Value,
    ) -> forge_proto::generated::job_spec::JobSpec {
        serde_json::from_value(serde_json::json!({
            "jobId": "job_16",
            "executionId": "exe_job_16",
            "jobSecret": "test-secret",
            "projectId": "prj_runspec0001",
            "project": "prj/x",
            "workspace": "/srv/forge/ws",
            "reservationId": "rsv_runspec0001",
            "image": { "source": "registry", "image": "reg/app", "tag": "img:abc123" },
            "command": ["echo", "hi"],
            "artifacts": [],
            "mounts": [{ "volume": "cache-vol", "path": "/root/.gradle" }],
            "dockerArgs": { "network": "bridge", "user": "1000:1000" },
            "env": env,
            "limits": { "maxArtifactBytes": 1_000_000 }
        }))
        .expect("构造测试用 JobSpec 失败")
    }

    fn run_spec_facts() -> SlotFacts {
        SlotFacts {
            cpus: "2".into(),
            docker_cpus_arg: Some("2".into()),
            cpuset: "0-1".into(),
            docker_cpuset_arg: Some("0-1".into()),
            memory_mb: "4096".into(),
            docker_memory_arg: Some("4g".into()),
        }
    }

    /// 🔴 **#15 标签集合完整性**（reviewer 会重点看的那一条）：恢复路径靠
    /// `forge.runner` 枚举本 runner 名下的容器、靠 `forge.job` 关联到具体 execution，
    /// **少任何一项都会让恢复静默失灵**——少了 runner，扫描返回空集，而"空集"与
    /// "真的没有残留"输出一模一样；少了 job，扫出来的容器不知道属于谁。
    ///
    /// 这条钉的是**源头**（两条路径共同的那份值）；它是否真的落到命令行/请求体里，
    /// 由上面两条 argv 快照与 docker_plan 的 `create_request` 测试分别钉住。
    #[test]
    fn build_container_labels_carries_both_the_runner_and_the_job() {
        let labels = build_container_labels("run_abc123", "job_xyz789");
        assert_eq!(
            labels,
            vec![
                ("forge.runner".to_string(), "run_abc123".to_string()),
                ("forge.job".to_string(), "job_xyz789".to_string()),
            ],
            "两个标签缺一不可，且键名是恢复扫描过滤器写死的字面量（改名等于恢复直接失效）"
        );
    }

    #[test]
    fn docker_run_args_match_the_pre_extraction_order() {
        let spec = run_spec_sample();
        let facts = run_spec_facts();
        let args = build_run_spec(
            "job_16",
            "run_labeltest000001",
            Path::new("/srv/forge/ws"),
            &spec,
            &facts,
            None,
            "host.docker.internal",
        )
        .to_docker_run_args();

        // relay 关 ⇒ 全文唯一的一组 `-e` 就是 env 块，可以安全地按 `-e` 切分。
        let (mut head, mut env) = (Vec::new(), Vec::new());
        let mut i = 0;
        while i < args.len() {
            if args[i] == "-e" {
                env.push(args[i + 1].clone());
                i += 2;
            } else {
                head.push(args[i].clone());
                i += 1;
            }
        }

        // 非 env 部分：**顺序与内容**都逐元素钉死（顺序对 docker 语义无影响，但对"我们以为
        // 发了什么"有影响——这正是这次重构要保证不动的那个东西）。
        assert_eq!(
            head,
            vec![
                "--network",
                "bridge",
                "--user",
                "1000:1000",
                "--cpus",
                "2",
                "--cpuset-cpus",
                "0-1",
                "--memory",
                "4g",
                "-v",
                "/srv/forge/ws:/srv/forge/ws",
                "-v",
                "cache-vol:/root/.gradle",
                // 🔴 **2026-09-12 #15 有意新增的两项**（`--label` 追加在整条 argv 末尾）：
                // 恢复路径靠 `forge.runner` 枚举本 runner 名下的容器，靠 `forge.job` 关联到
                // 具体 execution。这是**单发路径 argv 的一次真实变更**，不是 #16 那次抽取
                // 的漂移——#16 钉的是"抽取前后逐字未变"，本次是抽取之后另一次有意的行为变更，
                // 所以期望值要跟着改，而不是把断言放宽成一个"只要顺序对"的弱判据。
                "--label",
                "forge.runner=run_labeltest000001",
                "--label",
                "forge.job=job_16",
            ],
            "非 env 部分的顺序与内容必须逐元素一致（含 #15 新增的两个 --label）"
        );

        // env 部分：**只比集合**。原因见 `to_docker_run_args` 的文档——这一段来自 HashMap
        // 迭代序，抽取前就不确定；逐元素比对会得到一个间歇性失败的测试，而那种测试会被
        // 当成"环境不稳定"放过去（本仓库最忌讳的那类）。
        env.sort();
        let mut expected_env = vec![
            "A=1".to_string(),
            "B=2/4096".to_string(),
            "FORGE_CPUS=2".to_string(),
            "FORGE_CPUSET=0-1".to_string(),
            "FORGE_JOB_ID=job_16".to_string(),
            "FORGE_MEMORY_MB=4096".to_string(),
            "FORGE_PROJECT=prj/x".to_string(),
            format!(
                "{}={}",
                forge_proto::artifact_encoding::FORGE_RUNNER_ARTIFACT_ENCODINGS_ENV,
                forge_proto::artifact_encoding::default_supported_artifact_encodings()
            ),
        ];
        expected_env.sort();
        assert_eq!(
            env,
            expected_env,
            "env 集合必须与抽取前一致（含 FORGE_ 变量展开结果与产物编码能力声明）"
        );
    }

    /// relay 开着时，`--add-host` 与四个 `-e *PROXY` 必须出现在 `--network` **之前**——
    /// 这也是抽取前的位置，且它与 env 块同为 `-e` 形态，是"按 `-e` 切分"那个简化不成立的地方。
    #[test]
    fn docker_run_args_put_relay_flags_before_network() {
        let spec = run_spec_sample();
        let facts = run_spec_facts();
        let args = build_run_spec(
            "job_16",
            "run_labeltest000001",
            Path::new("/srv/forge/ws"),
            &spec,
            &facts,
            Some(8080),
            "host.docker.internal",
        )
        .to_docker_run_args();

        assert_eq!(
            &args[..9],
            &[
                "--add-host",
                "host.docker.internal:host-gateway",
                "-e",
                "HTTP_PROXY=http://host.docker.internal:8080",
                "-e",
                "HTTPS_PROXY=http://host.docker.internal:8080",
                "-e",
                "http_proxy=http://host.docker.internal:8080",
                "-e",
            ][..],
            "relay 的 --add-host 与代理变量必须在 --network 之前，顺序与抽取前一致"
        );
        assert_eq!(args[9], "https_proxy=http://host.docker.internal:8080");
        assert_eq!(args[10], "--network");
    }

    /// 🔴 跨块顺序的回归钉。**这条是 reviewer 2026-09-11 证伪了我的自查结论之后补的。**
    ///
    /// 上面两条断言都按 `-e` 前缀把参数切成 head / env 两块**分别**比较，而那一步恰好把
    /// "env 块相对其它块的位置"这条信息**整个丢掉了**：把 `to_docker_run_args` 里 binds 与 env
    /// 两个循环对调，head 内部顺序不变、env 集合也不变 ⇒ **两条断言都不红**（reviewer 实测
    /// 27 项全绿）。而我当时在提交信息里写的自查恰恰是"调换两块顺序会被打死"——**那句话是错的**。
    ///
    /// 它为什么要紧：本轮的验收标准就是"单发 argv 逐字未变"，而这两条（现在是三条）断言是
    /// 唯一守着这条性质的东西；下一步接线最可能被碰的正好是这个渲染函数。
    ///
    /// 修法（纯测试侧，不动生产代码、不改确定序）：用 `env: {}` 的 fixture —— 此时全文唯一的
    /// `-e` 就是那 5 个 `FORGE_*`，它们是按固定顺序 push 的，于是**整条 argv 完全确定**，
    /// 可以对整条做逐元素断言，跨块顺序自然进入判据。
    #[test]
    fn docker_run_args_are_deterministic_end_to_end_when_the_job_env_is_empty() {
        let spec = run_spec_sample_with_env(serde_json::json!({}));
        let facts = run_spec_facts();
        let args = build_run_spec(
            "job_16",
            "run_labeltest000001",
            Path::new("/srv/forge/ws"),
            &spec,
            &facts,
            None,
            "host.docker.internal",
        )
        .to_docker_run_args();

        let expected_runner_encodings_arg = format!(
            "{}={}",
            forge_proto::artifact_encoding::FORGE_RUNNER_ARTIFACT_ENCODINGS_ENV,
            forge_proto::artifact_encoding::default_supported_artifact_encodings()
        );
        // 整条逐元素。binds 块（两条 -v）必须在 env 块（6 条 FORGE_*）**之前**——
        // 这一条就是上面两条断言看不见的那条性质。
        assert_eq!(
            args,
            vec![
                "--network",
                "bridge",
                "--user",
                "1000:1000",
                "--cpus",
                "2",
                "--cpuset-cpus",
                "0-1",
                "--memory",
                "4g",
                "-v",
                "/srv/forge/ws:/srv/forge/ws",
                "-v",
                "cache-vol:/root/.gradle",
                "-e",
                "FORGE_CPUS=2",
                "-e",
                "FORGE_CPUSET=0-1",
                "-e",
                "FORGE_MEMORY_MB=4096",
                "-e",
                "FORGE_JOB_ID=job_16",
                "-e",
                "FORGE_PROJECT=prj/x",
                "-e",
                expected_runner_encodings_arg.as_str(),
                // #15（2026-09-12）有意新增，追加在末尾——见上一条测试里的说明。
                "--label",
                "forge.runner=run_labeltest000001",
                "--label",
                "forge.job=job_16",
            ],
            "job env 为空时整条 argv 完全确定，必须逐元素相等（含 binds 块在 env 块之前的跨块顺序）"
        );
    }

    // ─────────────────────────────────────────────────────────────────────────
    // 【2026-09-04 新增】registry 镜像缺失时改为 pull——回归测试。
    //
    // §㊸ 自查：有没有一个更笨的实现也能通过这组测试？有两种最容易顺手写出来的笨实现，
    // 下面按"逼出区分力"的顺序各配一条测试打死它们：
    //   ①「不管三七二十一，只要 inspect 失败就 pull」——daemon 不可达时也会去 pull，
    //     重演 2026-08-27 那次事故（把清晰的权限错误变成含糊的拉取失败）。
    //     → `daemon_unreachable_never_triggers_pull_regardless_of_image_source` 打死它。
    //   ②「只要 daemon 可达就 pull，不管 source 是什么」——会对 dockerfile/archive 也去
    //     pull 一个根本不是 registry 引用的字符串，产生更难懂的错误。
    //     → `non_registry_sources_are_never_automatable_even_when_daemon_reachable` 打死它。
    // 这两条连同"registry + daemon 可达 → 确实选中 pull 且引用正确"一起，三条覆盖
    // `decide_image_absence_action` 的全部分支，且完全不需要真实 docker 就能跑（纯函数）。
    // ─────────────────────────────────────────────────────────────────────────

    #[test]
    fn mirror_rewrite_preserves_tag_port_path_and_digest() {
        let mirrors = HashMap::from([
            ("reg.test".into(), "mirror.test".into()),
            ("reg.test:5000".into(), "mirror.test:8443".into()),
        ]);
        for (suffix, digest) in [
            ("team/app", false),
            ("team/app:v1", false),
            ("team/app:sha256", false),
            ("team/app@sha256:abc", true),
            ("team/app:v1@sha256:abc", true),
        ] {
            for (host, mirror) in &mirrors {
                let image = format!("{host}/{suffix}");
                assert_eq!(is_digest_reference(&image), digest);
                assert_eq!(
                    rewrite_image_for_mirror(&image, &mirrors),
                    Some((mirror.clone(), format!("{mirror}/{suffix}")))
                );
            }
        }
        assert_eq!(
            rewrite_image_for_mirror("REG.test/Team/app:Tag", &mirrors),
            Some(("mirror.test".into(), "mirror.test/Team/app:Tag".into()))
        );
        for image in ["app:v1", "reg.test/", "reg.test//app", "reg.test:5001/app", "other.reg.test/app", "reg.test.evil/app"] {
            assert_eq!(rewrite_image_for_mirror(image, &mirrors), None, "{image}");
        }
    }

    /// 每一步都要按顺序消费，意外的探针、拉取或打标签会直接报错。
    struct MirrorIo<'a> {
        steps: std::sync::Mutex<std::collections::VecDeque<(&'a str, bool)>>,
        budget: Duration,
        stall_probe: bool,
        origin_started: std::sync::OnceLock<Instant>,
    }

    impl<'a> MirrorIo<'a> {
        fn new(steps: &[(&'a str, bool)]) -> Self {
            Self {
                steps: std::sync::Mutex::new(steps.iter().copied().collect()),
                budget: Duration::from_secs(3),
                stall_probe: false,
                origin_started: std::sync::OnceLock::new(),
            }
        }

        fn assert_done(&self) {
            let remaining = self.steps.lock().unwrap();
            assert!(remaining.is_empty(), "未执行全部预期命令：{remaining:?}");
        }

        async fn resolve(&self, image: &str, tag: &str) -> Result<String> {
            let config = DockerConfig {
                mirror_probe_timeout_secs: 2,
                registry_mirrors: HashMap::from([("reg.test".into(), "cache.test".into())]),
            };
            let spec = JobSpecImage::Registry {
                image: image.parse().unwrap(),
                tag: tag.parse().unwrap(),
            };
            resolve_image(&spec, self.budget, &config, self).await
        }

        fn next(&self, command: &str) -> bool {
            let (expected, ok) = self.steps.lock().unwrap().pop_front()
                .unwrap_or_else(|| panic!("意外执行：{command}"));
            assert_eq!(command, expected);
            ok
        }
    }

    #[async_trait::async_trait]
    impl ImageIo for MirrorIo<'_> {
        async fn docker(&self, args: &[&str]) -> Result<std::process::Output> {
            use std::os::unix::process::ExitStatusExt;
            let ok = self.next(&args.join(" "));
            if args == ["pull", "reg.test/stuck:v1"] {
                self.origin_started.set(Instant::now()).unwrap();
            }
            if matches!(args, ["pull", "cache.test/slow:v1" | "cache.test/stuck:v1" | "reg.test/stuck:v1"]) {
                // 模拟探针正常、下载却停滞，必须由生产的 pull 超时取消本次请求。
                std::future::pending::<()>().await;
            }
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(if ok { 0 } else { 1 << 8 }),
                stdout: b"PATH=/opt/cache/bin:/usr/bin\n".to_vec(),
                stderr: format!("docker stderr: {}", args.join(" ")).into_bytes(),
            })
        }

        async fn probe(&self, host: &str, timeout: Duration) -> Result<()> {
            if self.budget > Duration::from_secs(2) {
                assert_eq!(timeout, Duration::from_secs(2));
            } else {
                assert!(!timeout.is_zero() && timeout <= self.budget, "探针超出总预算：{timeout:?}");
            }
            anyhow::ensure!(self.next(&format!("probe {host}")), "探针失败");
            if self.stall_probe {
                std::future::pending::<()>().await;
            }
            Ok(())
        }
    }

    async fn check_mirror(
        image: &str,
        tag: &str,
        steps: &[(&str, bool)],
    ) -> Result<String> {
        let io = MirrorIo::new(steps);
        let result = io.resolve(image, tag).await;
        io.assert_done();
        result
    }

    const ORIGIN: &str = "reg.test/app:v1";
    const MISS: (&str, bool) = ("image inspect local:v1", false);
    const CACHE_MISS: (&str, bool) = ("image inspect cache.test/app:v1", false);
    const DAEMON: (&str, bool) = ("version", true);
    const HEALTHY: (&str, bool) = ("probe cache.test", true);
    const PULL: (&str, bool) = ("pull cache.test/app:v1", true);
    const RETAG: (&str, bool) = ("tag cache.test/app:v1 local:v1", true);
    const FALLBACK: [(&str, bool); 2] = [("pull reg.test/app:v1", true), ("tag reg.test/app:v1 local:v1", true)];

    #[tokio::test]
    async fn mirror_local_hits_precede_daemon_check_and_daemon_failure_blocks_all_pulls() {
        let local = check_mirror(ORIGIN, "local:v1", &[(MISS.0, true)]).await.unwrap();
        assert_eq!(local, "local:v1");
        let cached = check_mirror(ORIGIN, "local:v1", &[MISS, (CACHE_MISS.0, true)]).await.unwrap();
        assert_eq!(cached, "cache.test/app:v1");
        let err = check_mirror(ORIGIN, "local:v1", &[MISS, CACHE_MISS, ("version", false)]).await.unwrap_err();
        assert!(err.to_string().contains("daemon 本身不可达"));
        assert!(err.to_string().contains("docker stderr"));
    }

    #[tokio::test]
    async fn mirror_probe_and_pull_failures_fall_back_to_original_registry_and_tag() {
        let mut steps = vec![MISS, CACHE_MISS, DAEMON, (HEALTHY.0, false)];
        steps.extend(FALLBACK);
        assert_eq!(check_mirror(ORIGIN, "local:v1", &steps).await.unwrap(), "local:v1");
        let mut steps = vec![MISS, CACHE_MISS, DAEMON, HEALTHY, (PULL.0, false)];
        steps.extend(FALLBACK);
        assert_eq!(check_mirror(ORIGIN, "local:v1", &steps).await.unwrap(), "local:v1");
    }

    #[tokio::test]
    async fn mirror_and_origin_failures_preserve_origin_stderr() {
        let steps = [MISS, CACHE_MISS, DAEMON, HEALTHY, (PULL.0, false), (FALLBACK[0].0, false)];
        let err = check_mirror(ORIGIN, "local:v1", &steps).await.unwrap_err().to_string();
        assert!(err.contains("docker stderr: pull reg.test/app:v1"), "{err}");
        assert!(!err.contains("cache.test"), "{err}");
    }

    #[tokio::test]
    async fn mirror_and_origin_stalls_share_one_pull_budget() {
        let image = "reg.test/stuck:v1";
        let mut io = MirrorIo::new(&[
            ("image inspect reg.test/stuck:v1", false),
            ("image inspect cache.test/stuck:v1", false),
            DAEMON, HEALTHY,
            ("pull cache.test/stuck:v1", true),
            ("pull reg.test/stuck:v1", true),
        ]);
        io.budget = Duration::from_secs(1);
        let start = Instant::now();
        let err = tokio::time::timeout(Duration::from_millis(1400), io.resolve(image, image))
            .await.expect("两次阻塞不能分别拿到完整预算").unwrap_err();
        let elapsed = start.elapsed();
        io.assert_done();
        assert!(err.to_string().contains("docker pull reg.test/stuck:v1 超过剩余预算"), "{err}");
        assert!(elapsed >= io.budget && elapsed < Duration::from_millis(1400), "{elapsed:?}");
        let fallback_at = io.origin_started.get().unwrap().duration_since(start);
        assert!((Duration::from_millis(450)..Duration::from_millis(800)).contains(&fallback_at),
            "回源应在约半程开始，实际为 {fallback_at:?}");
        eprintln!("镜像站和原站同时阻塞，总预算 {:?}，回源启动于 {fallback_at:?}，实际耗时 {elapsed:?}", io.budget);
    }

    #[tokio::test]
    async fn mirror_probe_exhausting_budget_does_not_start_any_pull() {
        let mut io = MirrorIo::new(&[MISS, CACHE_MISS, DAEMON, HEALTHY]);
        io.budget = Duration::from_millis(100);
        io.stall_probe = true;
        let err = tokio::time::timeout(Duration::from_secs(1), io.resolve(ORIGIN, "local:v1"))
            .await.expect("探针也受总预算限制").unwrap_err();
        io.assert_done();
        assert!(err.to_string().contains("预算已耗尽"), "{err}");
    }

    #[tokio::test]
    async fn mirror_stalled_pull_times_out_and_retries_origin() {
        let image = "reg.test/slow:v1";
        let steps = [
            ("image inspect reg.test/slow:v1", false),
            ("image inspect cache.test/slow:v1", false),
            DAEMON,
            HEALTHY,
            ("pull cache.test/slow:v1", true),
            ("pull reg.test/slow:v1", true),
        ];
        let result = tokio::time::timeout(Duration::from_secs(3), check_mirror(image, image, &steps))
            .await.expect("镜像站下载超时后必须回源");
        assert_eq!(result.unwrap(), image);
    }

    #[tokio::test]
    async fn mirror_pull_retags_only_when_possible_and_keeps_usable_reference() {
        for (ok, expected) in [(true, "local:v1"), (false, "cache.test/app:v1")] {
            let steps = [MISS, CACHE_MISS, DAEMON, HEALTHY, PULL, (RETAG.0, ok)];
            assert_eq!(check_mirror(ORIGIN, "local:v1", &steps).await.unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn mirror_digest_second_resolution_only_inspects_local_images() {
        for suffix in ["app@sha256:abc", "app:v1@sha256:abc"] {
            let original = format!("reg.test/{suffix}");
            let mirror = format!("cache.test/{suffix}");
            let inspect = format!("image inspect {original}");
            let inspect_mirror = format!("image inspect {mirror}");
            let pull = format!("pull {mirror}");
            let io = MirrorIo::new(&[
                (&inspect, false), (&inspect_mirror, false), DAEMON, HEALTHY, (&pull, true),
                (&inspect, false), (&inspect_mirror, true),
            ]);
            for _ in 0..2 {
                assert_eq!(io.resolve(&original, &original).await.unwrap(), mirror);
            }
            io.assert_done();
        }
    }

    #[tokio::test]
    async fn mirror_shim_inspects_resolved_image_in_active_slot_without_path() {
        let root = probe_dir("mirror-shim");
        let slot = root.join("ws/prj_1/demo/tag1");
        let src = slot.join("src");
        let runtime = slot.join(".runtime");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(runtime.join("bin")).unwrap();
        std::fs::write(runtime.join("bin/git"), b"git").unwrap();
        std::fs::create_dir_all(root.join(".forge-bin")).unwrap();
        std::fs::write(root.join(".forge-bin/forge-shim"), b"shim").unwrap();

        let mut spec = run_spec_sample();
        spec.workspace = src.display().to_string().parse().unwrap();
        assert!(!spec.env.contains_key("PATH"));
        let resolved = "cache.test/app@sha256:abc";
        assert_ne!(image_tag(&spec.image), resolved);
        let io = MirrorIo::new(&[(
            "image inspect --format {{range .Config.Env}}{{println .}}{{end}} cache.test/app@sha256:abc",
            true,
        )]);
        let ctx = prepare_shim_with_io(&root, &spec, resolved, &io).await.unwrap();
        io.assert_done();
        assert_eq!(ctx.runtime_dir, runtime);
        assert_eq!(ctx.image_default_path.as_deref(), Some("/opt/cache/bin:/usr/bin"));
        spec.env.insert("PATH".into(), "/custom".into());
        assert!(prepare_shim_with_io(&root, &spec, resolved, &io).await.unwrap().image_default_path.is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn mirror_http_probe_accepts_only_ok_or_auth_challenge_and_times_out() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        for status in [Some(200), Some(401), Some(503), Some(302), None] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/v2/", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                socket.read_line(&mut line).await.unwrap();
                assert_eq!(line, "GET /v2/ HTTP/1.1\r\n");
                if let Some(code) = status {
                    let location = if code == 302 {
                        format!("Location: http://{}/redirected\r\n", listener.local_addr().unwrap())
                    } else {
                        String::new()
                    };
                    let response = format!("HTTP/1.1 {code} Test\r\n{location}Connection: close\r\nContent-Length: 0\r\n\r\n");
                    socket.write_all(response.as_bytes()).await.unwrap();
                    drop(socket);
                    if code == 302 {
                        assert!(tokio::time::timeout(Duration::from_millis(300), listener.accept()).await.is_err(),
                            "禁止跟随镜像站的重定向");
                    }
                } else {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            });
            let result = tokio::time::timeout(
                Duration::from_millis(1500),
                probe_registry(&url, Duration::from_secs(1)),
            ).await.expect("探针必须在秒级超时内返回");
            if status.is_none() {
                assert!(result.unwrap_err().downcast_ref::<reqwest::Error>().unwrap().is_timeout());
                server.abort();
            } else {
                server.await.unwrap();
                assert_eq!(result.is_ok(), matches!(status, Some(200 | 401)), "{status:?}: {result:?}");
                if status == Some(302) {
                    assert!(result.unwrap_err().to_string().contains("HTTP 302"));
                }
            }
        }
    }

    fn sample_images() -> (JobSpecImage, JobSpecImage, JobSpecImage) {
        use forge_proto::generated::job_spec::{
            JobSpecImageArchive, JobSpecImageDockerfile, JobSpecImageImage, JobSpecImageTag,
        };
        let tag: JobSpecImageTag = "img:abc123".parse().unwrap();
        let dockerfile: JobSpecImageDockerfile = "docker/Dockerfile".parse().unwrap();
        let archive: JobSpecImageArchive = "images/app.tar".parse().unwrap();
        let image: JobSpecImageImage = "registry.example.com/app:latest".parse().unwrap();
        (
            JobSpecImage::Dockerfile {
                dockerfile,
                context: None,
                tag: tag.clone(),
            },
            JobSpecImage::Archive {
                archive,
                tag: tag.clone(),
            },
            JobSpecImage::Registry { image, tag },
        )
    }

    #[test]
    fn daemon_unreachable_never_triggers_pull_regardless_of_image_source() {
        let (dockerfile, archive, registry) = sample_images();
        for image in [&dockerfile, &archive, &registry] {
            assert_eq!(
                decide_image_absence_action(image, false),
                ImageAbsenceAction::DaemonUnreachable,
                "daemon 不可达时，任何 source 都不该走到 TryPull——image: {image:?}"
            );
        }
    }

    #[test]
    fn non_registry_sources_are_never_automatable_even_when_daemon_reachable() {
        let (dockerfile, archive, _registry) = sample_images();
        assert_eq!(
            decide_image_absence_action(&dockerfile, true),
            ImageAbsenceAction::NotAutomatable
        );
        assert_eq!(
            decide_image_absence_action(&archive, true),
            ImageAbsenceAction::NotAutomatable
        );
    }

    #[test]
    fn registry_source_with_daemon_reachable_selects_pull_with_the_registry_reference_not_the_local_tag()
     {
        let (_dockerfile, _archive, registry) = sample_images();
        assert_eq!(
            decide_image_absence_action(&registry, true),
            ImageAbsenceAction::TryPull {
                registry_ref: "registry.example.com/app:latest"
            },
            "必须拉 `image` 字段（真正可拉取的引用），不是 `tag` 字段（本地 docker image inspect 用的标签）"
        );
    }

    /// 测试辅助：本环境有没有可用的 docker daemon——跟 `exec/mod.rs` 里同名 helper 同一个
    /// 判据（`docker version` server 段拿得到才算）。CI 的 rust job 容器里没有 docker，
    /// 下面几条真实 pull 测试在 CI 上整条跳过（不是功能缺陷，是前提造不出来）。
    fn docker_available_for_tests() -> bool {
        std::process::Command::new("docker")
            .arg("version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    /// 【真实 docker，需要网络】本机没有这个 tag 时，`ensure_image_present` 必须真的把它
    /// pull 下来并打上期望的本地 tag——这是本次修复要解决的核心场景（runner-pool-3 的镜像被
    /// GC 回收后，机器心跳照常、管理页照常在线，但派给它的构建全部 `IMAGE_FAILED`）。
    /// 故意让 `image`（真正拉取的引用）跟 `tag`（本地标签）用不同字符串，验证
    /// `pull_and_tag` 真的执行了 `docker tag`，不是恰好两者相等才凑巧成功
    /// （`exec/mod.rs` 现有测试已经在用不同的 image/tag 值构造 JobSpec，这里延续同一约定）。
    #[tokio::test]
    async fn ensure_image_present_pulls_and_tags_a_missing_registry_image() {
        if !docker_available_for_tests() {
            eprintln!(
                "跳过 ensure_image_present_pulls_and_tags_a_missing_registry_image：本环境没有可用的 docker daemon"
            );
            return;
        }
        use forge_proto::generated::job_spec::{JobSpecImageImage, JobSpecImageTag};

        let local_tag_str = "forge-runner-unittest-pull-check:v1";
        // 前提：确保这个本地 tag 目前确实不存在（幂等清理，不关心之前是否存在）。
        let _ = Command::new("docker")
            .args(["rmi", "-f", local_tag_str])
            .output()
            .await;
        let inspect_before = Command::new("docker")
            .args(["image", "inspect", local_tag_str])
            .output()
            .await
            .unwrap();
        assert!(
            !inspect_before.status.success(),
            "测试前提不成立：{local_tag_str} 不该已经存在于本机"
        );

        let image: JobSpecImageImage = "hello-world:linux".parse().unwrap();
        let tag: JobSpecImageTag = local_tag_str.parse().unwrap();
        let spec = JobSpecImage::Registry { image, tag };

        let result = ensure_image_present(
            &spec,
            std::time::Duration::from_secs(crate::exec::timeout::DEFAULT_IMAGE_PULL_TIMEOUT_SECS),
            &DockerConfig::default(),
        )
        .await;
        assert!(result.is_ok(), "pull+tag 应该成功，实际: {result:?}");

        let inspect_after = Command::new("docker")
            .args(["image", "inspect", local_tag_str])
            .output()
            .await
            .unwrap();
        assert!(
            inspect_after.status.success(),
            "pull 成功后本地 tag 必须能被 docker image inspect 找到"
        );

        let _ = Command::new("docker")
            .args(["rmi", "-f", local_tag_str])
            .output()
            .await;
    }

    /// 【真实 docker，需要网络】registry pull 失败时，错误信息必须原样带着 docker 自己的
    /// stderr（跟 `ensure_image_present` 文档里"不猜测/不分类具体原因"同一个原则），
    /// 不能被这次新增的 pull 逻辑吞掉或改写成一句模糊话。
    #[tokio::test]
    async fn ensure_image_present_preserves_raw_stderr_when_pull_fails() {
        if !docker_available_for_tests() {
            eprintln!(
                "跳过 ensure_image_present_preserves_raw_stderr_when_pull_fails：本环境没有可用的 docker daemon"
            );
            return;
        }
        use forge_proto::generated::job_spec::{JobSpecImageImage, JobSpecImageTag};

        let bogus_ref = "forge-runner-unittest-nonexistent-registry.invalid/foo:bar";
        let image: JobSpecImageImage = bogus_ref.parse().unwrap();
        let tag: JobSpecImageTag = bogus_ref.parse().unwrap(); // image==tag，走不到 docker tag 那一步
        let spec = JobSpecImage::Registry { image, tag };

        let err = ensure_image_present(
            &spec,
            std::time::Duration::from_secs(crate::exec::timeout::DEFAULT_IMAGE_PULL_TIMEOUT_SECS),
            &DockerConfig::default(),
        )
        .await
            .expect_err("拉一个不存在的 registry 主机应该失败");
        let msg = err.to_string();
        assert!(
            msg.contains(bogus_ref),
            "错误信息必须提到失败的引用，实际: {msg}"
        );
        assert!(
            msg.to_lowercase().contains("docker pull"),
            "错误信息必须能看出是 pull 这一步失败的，实际: {msg}"
        );
    }

    /// **2026-08-27 真机事故复盘的核心回归测试**：`describe_docker_command_failure` 必须把
    /// docker 自己的原始 stderr 文本原样带出来，不能丢掉或改写——真机事故那次，`.status()`
    /// 版本的旧实现把 stderr 直接送进 `/dev/null`，无论真实原因是什么都只会说"镜像不存在"，
    /// 这条测试锁死"退出码非零时，docker 自己给出的错误文本必须完整出现在最终消息里"这个
    /// 不变量——不测"是不是能正确判断出具体原因"（那是 docker 自己的责任，见函数文档"不猜测/
    /// 不分类"那句），只测"没有把这行关键信息弄丢"。
    #[test]
    fn describe_docker_command_failure_preserves_the_real_stderr_text() {
        let stderr = b"permission denied while trying to connect to the Docker daemon socket at unix:///var/run/docker.sock";
        let msg = describe_docker_command_failure("docker version", "exit status: 1", stderr);
        assert!(
            msg.contains("permission denied while trying to connect to the Docker daemon socket"),
            "错误信息必须包含 docker 自己给出的原始 stderr 文本，不能丢掉真实原因，实际: {msg}"
        );
        assert!(
            msg.contains("docker version"),
            "错误信息应该指明是哪条 docker 命令失败的，实际: {msg}"
        );
    }

    /// 反例对照：docker 自己说"没有这个镜像"时，这句话也要原样出现——不是只有"daemon 不可达"
    /// 这一种 stderr 会被正确保留，任何内容都应该原样透传。
    #[test]
    fn describe_docker_command_failure_preserves_image_not_found_text_too() {
        let stderr =
            b"Error response from daemon: No such image: forge-runner-unittest-ghost:latest";
        let msg = describe_docker_command_failure(
            "docker image inspect forge-runner-unittest-ghost",
            "exit status: 1",
            stderr,
        );
        assert!(
            msg.contains("No such image: forge-runner-unittest-ghost:latest"),
            "实际: {msg}"
        );
    }

    /// stderr 前后的空白不应该原样保留在最终消息里——`describe_docker_command_failure` 内部
    /// 用 `.trim()`，这里锁死这个行为不被悄悄删掉（真实 docker 输出经常带尾随换行）。
    #[test]
    fn describe_docker_command_failure_trims_surrounding_whitespace() {
        let stderr = b"\n  some error text  \n";
        let msg = describe_docker_command_failure("docker version", "exit status: 1", stderr);
        assert!(
            msg.ends_with("：some error text"),
            "应该是 trim 之后紧跟在冒号后面，不带多余空白，实际: {msg}"
        );
    }

    #[test]
    fn minimal_sandbox_mounts_only_slot_src_and_injects_readonly_shims_and_image_path() {
        let root = std::env::temp_dir().join(format!(
            "forge-container-sandbox-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let slot_dir = root.join("ws/prj_1/demo/tag1");
        let slot_src = slot_dir.join("src");
        std::fs::create_dir_all(&slot_src).unwrap();

        let mut spec = run_spec_sample();
        spec.workspace = slot_src.display().to_string().parse().unwrap();
        let facts = run_spec_facts();

        // 1. 非 legacy 槽位（无 .git worktree 指针）：仅挂载 ws/<key>/src，不挂载外层 root
        let no_shim = build_run_spec_with_sandbox(
            "job_sbx",
            "run_sbx1",
            &root,
            &spec,
            &facts,
            None,
            "host.docker.internal",
            None,
        );
        assert_eq!(
            no_shim.binds[0],
            (slot_src.display().to_string(), slot_src.display().to_string()),
            "非 legacy worktree 必须仅挂载槽位 src:rw，物理隔离全局 cas/ 与其他槽位"
        );
        assert!(no_shim.ro_binds.is_empty());

        // 2. 注入活跃 shim 上下文与镜像原 PATH -> 验证只读挂载与前置 PATH 拼接
        let shim_ctx = ShimMountContext {
            forge_bin_dir: root.join(".forge-bin"),
            runtime_dir: slot_dir.join(".runtime"),
            image_default_path: Some("/opt/android-sdk/tools:/usr/local/bin:/usr/bin:/bin".to_string()),
        };
        let with_shim = build_run_spec_with_sandbox(
            "job_sbx",
            "run_sbx1",
            &root,
            &spec,
            &facts,
            None,
            "host.docker.internal",
            Some(&shim_ctx),
        );
        assert_eq!(
            with_shim.ro_binds,
            vec![
                (
                    root.join(".forge-bin").display().to_string(),
                    root.join(".forge-bin").display().to_string()
                ),
                (
                    slot_dir.join(".runtime").display().to_string(),
                    "/run/forge".to_string()
                ),
            ]
        );
        let args = with_shim.to_docker_run_args();
        assert!(args.contains(&"/run/forge:/run/forge:ro".to_string()) || args.contains(&format!("{}:/run/forge:ro", slot_dir.join(".runtime").display())));
        assert!(
            with_shim.env.contains(&(
                "PATH".to_string(),
                "/run/forge/bin:/opt/android-sdk/tools:/usr/local/bin:/usr/bin:/bin".to_string()
            ))
        );
        assert!(
            with_shim
                .env
                .contains(&("FORGE_WORKSPACE".to_string(), slot_src.display().to_string()))
        );

        // 3. Legacy git worktree（src/.git 文件指向 <root>/repos/...）自动回退挂载整个 workspace_root
        let repos_wt = root.join("repos/demo.git/worktrees/tag1");
        std::fs::create_dir_all(&repos_wt).unwrap();
        std::fs::write(
            slot_src.join(".git"),
            format!("gitdir: {}\n", repos_wt.display()),
        )
        .unwrap();
        let legacy = build_run_spec_with_sandbox(
            "job_legacy",
            "run_sbx1",
            &root,
            &spec,
            &facts,
            None,
            "host.docker.internal",
            None,
        );
        assert_eq!(
            legacy.binds[0],
            (root.display().to_string(), root.display().to_string()),
            "legacy git worktree 必须保持回退挂载 workspace_root 以访问上级 repos/"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
