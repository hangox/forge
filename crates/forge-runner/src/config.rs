//! runner.toml 加载。字段集是 docs/runner/06-部署.md「runner.toml 全字段」的子集——`bind`
//! 从入站 HTTP 骨架那批起消费；`[limits]` 从同步组这批（`workspace-init`/`manifest`/
//! `changeset`）起消费；`workspace_uid`/`workspace_gid` 从 2026-08-28 workspace 属主缺陷
//! 修复起消费（`ownership.rs` + `exec/container.rs` 的可写性探针）。不用
//! `deny_unknown_fields`，所以未来补全字段的真实 runner.toml 现在也能正常解析，只是
//! 多余字段先被忽略。

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::exec::executor::ExecutorKind;

#[derive(Debug, Deserialize)]
pub struct RunnerConfig {
    pub manager: ManagerConfig,
    pub runner: RunnerSection,
    #[serde(default)]
    pub resources: ResourcesConfig,
    #[serde(default)]
    pub limits: LimitsConfig,
    #[serde(default)]
    pub docker: DockerConfig,
    /// D 档 T12：Iroh 网络层配置。`#[serde(default)]`——老 runner.toml 没有 `[iroh]` 段时
    /// 落到默认值（mode=prefer、bind 0.0.0.0:0），不破坏现有配置的解析。
    #[serde(default)]
    pub iroh: IrohConfig,
    /// native v2（macOS）专用配置。`#[serde(default)]`——Docker runner 不配 `[native]` 段照常解析。
    #[serde(default)]
    pub native: NativeConfig,
    /// 遥测采集的**每台机器**配置。`#[serde(default)]`——老 runner.toml 没有 `[telemetry]` 段时
    /// 落到「未验证」，**不是**默认宿主视角。
    #[serde(default)]
    pub telemetry: TelemetryConfig,
    /// 日志文件所有权（2026-09-30）。`#[serde(default)]`——**不写 `[logs]` 段 = 完全维持今天
    /// 的行为**（runner 只写 stdout/stderr，文件与轮转由启动者负责），这一点是刻意的，见
    /// [`LogsConfig`] 的文档。
    #[serde(default)]
    pub logs: LogsConfig,
    /// 产物编码（`zstd` 全量压缩 / `zstd-patch` 差量）的基线存储与短时 Spool 配置。
    /// `#[serde(default)]`——老 `runner.toml` 不写 `[artifacts]` 段时使用默认有界上限（8 GiB/6 份基线，4 GiB Spool，2 并发 patch）。
    #[serde(default)]
    pub artifacts: ArtifactsConfig,
}

/// 仅 Docker 执行器使用。旧配置不探测也不改写镜像。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct DockerConfig {
    #[serde(deserialize_with = "deserialize_nonzero_secs")]
    pub mirror_probe_timeout_secs: u64,
    #[serde(deserialize_with = "deserialize_registry_mirrors")]
    pub registry_mirrors: HashMap<String, String>,
}

impl Default for DockerConfig {
    fn default() -> Self {
        Self {
            mirror_probe_timeout_secs: 3,
            registry_mirrors: HashMap::new(),
        }
    }
}

fn deserialize_registry_mirrors<'de, D>(deserializer: D) -> Result<HashMap<String, String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = HashMap::<String, String>::deserialize(deserializer)?;
    let mut mirrors = HashMap::with_capacity(raw.len());
    let mut targets = std::collections::HashSet::with_capacity(raw.len());
    for (source, target) in raw {
        for host in [&source, &target] {
            if !is_registry_address(host) {
                return Err(serde::de::Error::custom(
                    "docker.registry_mirrors 的键和值必须是带点的域名、带端口的主机或 localhost，不能含协议、路径、空白、查询或片段",
                ));
            }
        }
        // 只替换主机时，同一镜像站上的同名仓库和标签无法区分上游来源。
        let target = target.to_ascii_lowercase();
        if !targets.insert(target.clone()) {
            return Err(serde::de::Error::custom(format!(
                "docker.registry_mirrors 不允许多个源仓库共用镜像站 {target}，同名镜像会发生冲突"
            )));
        }
        if mirrors.insert(source.to_ascii_lowercase(), target).is_some() {
            return Err(serde::de::Error::custom("docker.registry_mirrors 中的源仓库地址重复（忽略大小写）"));
        }
    }
    Ok(mirrors)
}

fn is_registry_address(value: &str) -> bool {
    let Ok(addr) = value.parse::<http::uri::Authority>() else {
        return false;
    };
    let host = addr.host();
    // Authority 能分别解析主机和末尾端口，仍须验证两者之间没有多余字符或正负号。
    let has_port = value.strip_prefix(host)
        .and_then(|suffix| suffix.strip_prefix(':'))
        .is_some_and(|port| {
            port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok_and(|p| p > 0)
        });
    // Docker 会把裸短名当作 Docker Hub 的命名空间，探针却会直连该短名。
    if value.contains('@') || (host != value && !has_port)
        || !(host.contains('.') || has_port || host == "localhost")
    {
        return false;
    }
    if let Some(ip) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return ip.parse::<std::net::Ipv6Addr>().is_ok();
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

/// 产物 `zstd` / `zstd-patch` 编码存储与并发配置（`[artifacts]` 段）。
#[derive(Debug, Clone, Deserialize)]
pub struct ArtifactsConfig {
    /// 基线存储目录；缺省为 `<workspace_root>/.artifact-bases`（保持与 workspace 同分区以启用零拷贝 hard_link）。
    #[serde(default)]
    pub base_store_dir: Option<PathBuf>,
    /// 基线存储容量上限（支持 `"8GiB"`/`"512MiB"` 或裸字节）。默认 8 GiB。
    #[serde(default = "default_base_store_max_bytes", deserialize_with = "deserialize_byte_size")]
    pub base_store_max_bytes: u64,
    /// 基线存储最多保留份数（LRU 淘汰）。默认 6 份。
    #[serde(default = "default_base_store_max_entries")]
    pub base_store_max_entries: usize,
    /// 编码短时 Spool 目录；缺省为 `<workspace_root>/.artifact-spool`。
    #[serde(default)]
    pub spool_dir: Option<PathBuf>,
    /// 编码短时 Spool 总容量上限。默认 4 GiB。
    #[serde(default = "default_spool_max_bytes", deserialize_with = "deserialize_byte_size")]
    pub spool_max_bytes: u64,
    /// `zstd-patch` 最大并发编码数；超出时新请求不等待、立即降级为 `zstd` 全量（`fallback = "busy"`）。默认 2。
    #[serde(default = "default_max_concurrent_patches")]
    pub max_concurrent_patches: usize,
}

impl Default for ArtifactsConfig {
    fn default() -> Self {
        Self {
            base_store_dir: None,
            base_store_max_bytes: default_base_store_max_bytes(),
            base_store_max_entries: default_base_store_max_entries(),
            spool_dir: None,
            spool_max_bytes: default_spool_max_bytes(),
            max_concurrent_patches: default_max_concurrent_patches(),
        }
    }
}

impl ArtifactsConfig {
    pub fn resolved_base_store_dir(&self, workspace_root: &std::path::Path) -> PathBuf {
        match &self.base_store_dir {
            Some(p) if p.is_absolute() => p.clone(),
            Some(p) => workspace_root.join(p),
            None => workspace_root.join(".artifact-bases"),
        }
    }

    pub fn resolved_spool_dir(&self, workspace_root: &std::path::Path) -> PathBuf {
        match &self.spool_dir {
            Some(p) if p.is_absolute() => p.clone(),
            Some(p) => workspace_root.join(p),
            None => workspace_root.join(".artifact-spool"),
        }
    }
}

fn default_base_store_max_bytes() -> u64 {
    8 * 1024 * 1024 * 1024 // 8 GiB
}

fn default_base_store_max_entries() -> usize {
    6
}

fn default_spool_max_bytes() -> u64 {
    4 * 1024 * 1024 * 1024 // 4 GiB
}

fn default_max_concurrent_patches() -> usize {
    2
}

/// 日志文件所有权：**配了 `file` 才由 runner 自己接管**（`dup2` 到 fd1/fd2）并按大小轮转。
///
/// ## 为什么是"配置触发"而不是"自动检测环境"
///
/// 两条部署路径的日志 owner 本来就不同，而且**都不可能靠 runner 自己猜对**：
///
/// * **Docker runner（runner-linux-1/2/3、runner-pool-1）**：owner 是 dockerd。部署配方里
///   `docker run --log-opt max-size=50m --log-opt max-file=3` 已经把轮转做了，读者是 `docker logs`。
///   在这条路上接管 stdio 会让 `docker logs` 变哑——而 `exec/logs.rs` 里那条
///   `println!("[{job_id}] {line}")` 的 job 日志镜像**就是给它看的**。
/// * **macOS 宿主（runner-mac-1/5，launchd）**：launchd 的 `StandardOutPath` 只会"打开 fd 交给
///   子进程"，**没有任何轮转能力**，所以必须由 runner 自己当 owner。
///
/// 判据不是"我觉得它会不会自动检测对"，而是**检测错了会怎样**：本仓库反复吃过的正是
/// 「静默地按一个猜测走了另一条路」这类亏（见 CLAUDE.md 与 design/26 准则 3）。所以这里
/// 不做环境嗅探，只认显式配置；**没配就是没配，行为逐字节不变**。
///
/// ## 字段
///
/// * `file`：日志文件路径。**必须显式给**——生产三台机器的路径互不相同
///   （模板 `~/forge-native/runner.log`、runner-mac-1 `/Users/builder/forge/runner.log`、
///   runner-mac-2 `/Users/builder/forge/runner.log`），runner 没有可靠的办法推出该轮转哪一个。
///   给一个**已存在且超限**的文件时会先安全归档（不删旧日志），见 `logging::LogRotation::open`。
/// * `max_bytes`：单文件上限，默认 128 MiB（已确认采纳，取值依据按**字节速率**写在
///   `logging::DEFAULT_MAX_BYTES` 的文档里）。
/// * `backups`：编号备份份数，默认 5（合计上限约 768 MiB）。`0` 会被拒绝——那等于"轮转时
///   直接删掉旧日志"。
#[derive(Debug, Default, Deserialize)]
pub struct LogsConfig {
    /// 出现即开启"runner 自持日志"。`None` = 交给启动者（Docker 路径的正确取值）。
    #[serde(default)]
    pub file: Option<PathBuf>,
    #[serde(default = "default_log_max_bytes")]
    pub max_bytes: u64,
    #[serde(default = "default_log_backups")]
    pub backups: usize,
}

impl LogsConfig {
    /// 生效的单文件上限：默认 [`crate::logging::DEFAULT_MAX_BYTES`]。
    ///
    /// ⚠️ `max_bytes = 0` 会被当成"没配"而落到默认值，**不是**"上限为零"。这跟
    /// `backups = 0`（明确拒绝）处理不同，是因为两者错法的后果不对称：`backups = 0` 会让轮转
    /// 变成"删掉旧日志"（静默丢数据），必须拒绝；而 `max_bytes = 0` 若照字面生效就是"每写一条
    /// 就轮转一次"，同样荒谬但至少是响的——不过既然它必然是配置写错，落到默认值比让机器
    /// 疯狂轮转更符合"别把错误变成一个更糟的行为"。
    pub fn effective_max_bytes(&self) -> u64 {
        if self.max_bytes == 0 {
            crate::logging::DEFAULT_MAX_BYTES
        } else {
            self.max_bytes
        }
    }

    /// 生效的轮转策略。`file` 为 `None` 时返回 `None`（不接管）。
    pub fn active_policy(&self) -> Option<(PathBuf, u64, usize)> {
        self.file
            .as_ref()
            .map(|path| (path.clone(), self.effective_max_bytes(), self.backups))
    }
}

fn default_log_max_bytes() -> u64 {
    crate::logging::DEFAULT_MAX_BYTES
}

fn default_log_backups() -> usize {
    crate::logging::DEFAULT_BACKUPS
}

/// 遥测采集的每台机器配置（docs/design/32 §5.2：「每台验证，不从一台推广全池」）。
///
/// 🔴 **默认是「未验证」而不是「宿主视角」，因为代价不对称**（team-lead 2026-09-09 裁决）：
///   默认 `execution-host` 而实际读到容器视角 ⇒ **满载机器恒显最闲，比没有这个功能更糟**；
///   默认未验证 ⇒ 该信号报 `unsupported`、暂时不参与调度，等 T0.1 实测后填上，**只是没收益**。
/// ⇒ 一台**未经 T0.1 验证**的机器必须表现得像「我不知道」，而不是「我读到了宿主值」。
/// 这与四态设计是同一条纪律：没测到就是没测到，不许用一个看起来合理的默认值顶上去。
#[derive(Debug, Default, Deserialize)]
pub struct TelemetryConfig {
    /// T0.1 探针实测确认「这台机器读到的 CPU 是宿主真值」之后才填（例如 `execution-host`）。
    /// 未配置 ⇒ `cpu.busy_ratio` 报 `unsupported`。
    pub cpu_scope: Option<String>,
    /// 同上，内存信号。
    pub memory_scope: Option<String>,
}

/// macOS native runner 配置。P1 前最小字段集：catalog_dir 是 wrapper 脚本目录（每个 target 一个
/// `<target>.sh`，机器特定、部署时生成）。未配置时 native 模式拒绝启动（fail-closed），不静默
/// 退化到任意命令执行。
///
/// `canary_execution`（§㊽ 落地）：native payload 真正 spawn 的硬门。P1 的 durable execution/
/// slot ledger、broker capability、forge-build UID 都还没接入，当前执行形态只是"hard-drain 单机
/// 受监督 canary"，崩溃后 xcodebuild 可能继续运行、启动恢复不知道该清谁。**默认 false**——
/// 不显式打开这个开关，native runner 拒绝注册/领活；打开它这件事本身就是一声"这是阉割版"的响。
/// 任何把它改回 false 或删除的行为都必须经过团队复核，不能让"非生产可用"退化成一句没人读的注释。
#[derive(Debug, Default, Deserialize)]
pub struct NativeConfig {
    pub catalog_dir: Option<PathBuf>,
    #[serde(default)]
    pub canary_execution: bool,
}

#[derive(Debug, Deserialize)]
pub struct ManagerConfig {
    pub url: String,
    /// 仅首次注册用；注册成功后凭 runner-state.json 的 token，可留可删（docs/runner/06）。
    pub bootstrap_key: String,
}

#[derive(Debug, Deserialize)]
pub struct RunnerSection {
    pub name: String,
    pub http_url: String,
    /// 入站 HTTP 面（healthz/同步/日志/产物，docs/runner/02）监听地址。
    /// 默认值与 docs/runner/06 的示例一致——集成测试 harness 目前生成的 runner.toml
    /// 还没写这个字段，给默认值避免现有 compose 配置在这批直接跑不起来。
    #[serde(default = "default_bind")]
    pub bind: String,
    pub workspace_root: PathBuf,
    #[serde(default)]
    pub labels: Vec<String>,
    /// docs/design/26 准则 3（阶段 1，2026-09-06）：调度用的归属标记（"这台机器归谁用"，
    /// 不是"这台机器能干什么"）。跟上面的 `labels` 是两个维度，不要混用——manager 侧
    /// `runners.tags` 列头的注释有完整对照。注册时上报，心跳可更新（配机器的人改了
    /// runner.toml 不用重新注册），见 `build_register_request`/`build_heartbeat_request`。
    #[serde(default)]
    pub tags: Vec<String>,
    /// 本 runner 的执行器实现。默认 docker 保持生产 Android runner 现状。
    /// 🔴 下一句原本写着"macos-native 目前只允许完成运行时平台预检，尚未接 native v2 poll，
    /// 因此不会消费 JobSpecV1"——**这句已经过期**（与 `main.rs` 的 `native_slot_loop`
    /// 分流直接矛盾，那条 poll 循环早就接上了）。`macos-native` 走完全独立的 v2 wire
    /// （`/v2/native-*`）；`host`（docs/design/26 阶段 1 新增）走跟 `docker` 一样的 v1
    /// wire，只是本地执行策略换成直接在宿主机跑命令而不是起容器——见 `exec/host.rs`。
    #[serde(default)]
    pub executor_kind: ExecutorKind,
    /// 构建容器连 runner 本地正向代理（构建流量中继 #36）的地址。默认 `host.docker.internal`
    /// ——DooD 真实部署里 runner 直跑宿主、`host-gateway` 路由到 runner 本机。集成测试里
    /// runner 是容器，需显式覆盖成 runner 容器在共享网络里的地址（见 tests/integration/
    /// compose.yaml），构建容器再加 `--network` 进同一网络才能连到。默认值不变 = 不改变
    /// 生产语义，只是一个可测试性开关（同 `force_relay` 默认 false 的模式）。
    #[serde(default = "default_proxy_advertise_addr")]
    pub proxy_advertise_addr: String,
    /// 是否开放 `/debug/*` 端点（当前只有 `GET /debug/network`，读活跃 Iroh session 的 paths
    /// 真值 + 对端 EndpointId/真实 IP）。**默认 false**——这些端点暴露的是调试期信息，生产
    /// runner（绑定 0.0.0.0:7979）绝不能默认开放，否则任何能碰到 runner 端口的人都能枚举
    /// 所有活跃 session 的 client EndpointId（稳定身份）/jobId/对端真实 IP。只应在集成测试
    /// 或真机排查时显式打开，用完关掉。
    #[serde(default)]
    pub debug_endpoints: bool,
    /// docs/runner/01「workspace 所有权（uid/gid）」：所有 workspace 内产生的文件/目录的
    /// 目标属主，**必须与构建容器的 `dockerArgs.user` 一致**（acme-app 是 `1000:1000`）。
    ///
    /// 【为什么是 `Option` + 默认 None，而不是必填】两个理由：
    /// 1. 现有部署（cc 两台以 uid 1000 跑 runner，2026-08-28 实测完全正常）和集成测试
    ///    harness 生成的 runner.toml 都没有这两个字段——必填会把它们全部弄挂，而它们
    ///    的属主天然正确（runner 进程身份 == 容器身份），根本不需要这个机制。
    /// 2. 未配置 + runner 以 root 跑（gl 三台的现状）这个错误形态，由 `exec/container.rs`
    ///    的可写性探针在 docker run 之前当场拦下（`WORKSPACE_NOT_WRITABLE`），不会退回
    ///    "Gradle 抛一句完全不像权限错的 Failed to create parent directory"的静默失败。
    ///    即：缺配不靠启动失败来"响"，靠探针来"响"。
    ///
    /// 配了但 runner 非 root 且 uid ≠ 自身 ⇒ chown 会 EPERM，同步请求会明确失败
    /// （见 `ownership.rs` 文件头）——同样是"会响"，不是静默。
    #[serde(default)]
    pub workspace_uid: Option<u32>,
    /// 同上——gid 与 uid 独立声明（docker 的 `--user` 允许只给 uid，chown(2) 也允许只改
    /// 其中一个；但 docs/runner/06 的示例两个都配，实践中也应该成对配）。
    #[serde(default)]
    pub workspace_gid: Option<u32>,
}

fn default_bind() -> String {
    "0.0.0.0:7979".to_string()
}

fn default_proxy_advertise_addr() -> String {
    "host.docker.internal".to_string()
}

#[derive(Debug, Deserialize, Default)]
pub struct ResourcesConfig {
    /// 默认 1。允许配置大于 1 只是打开多个执行槽位；native/iOS 构建的 HOME、
    /// GRADLE_USER_HOME、DerivedData、Simulator 等全局资源尚未做隔离，>1 的安全性未验证。
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent: u32,
    /// 直接透传给 `docker run --cpus`；未配置时不加该参数（05 篇：max_concurrent=1 时默认不设）。
    pub per_job_cpus: Option<String>,
    /// 透传给 `docker run --memory`；同时用于换算 `FORGE_MEMORY_MB`。
    pub per_job_memory: Option<String>,
    /// "auto" 的静态分核算法未在 T10 实现（见 exec/container.rs 的说明）——显式给一段范围
    /// （如 "0-7"）才会真正加 `--cpuset-cpus`，"auto"/"off"/缺省都视为不设。
    pub per_job_cpuset: Option<String>,
}

fn default_max_concurrent() -> u32 {
    1
}

/// docs/runner/04「尺寸限制的确切语义」——三个限制现在全部有执行点：`max_sync_bytes`
/// （changeset/full 的 413 TOO_LARGE 判据）、`max_entries`（changeset 应用前的 O(1) 长度
/// 检查 / full 边遍历边计数）、`max_expanded_bytes`（`full` 端点边解压边累加，超过立即
/// 中止 413 EXPANDED_TOO_LARGE——见 `sync/full.rs::apply_blocking` 文档注释里对"为什么
/// 不能先整体 decode_all 再检查"的说明，那是这个限制真正生效的关键）。
#[derive(Debug, Deserialize)]
pub struct LimitsConfig {
    /// docs/runner/06 的示例写的是 `"10GiB"` 这种带单位的字符串，不是裸整数——
    /// `parse_byte_size` 照那个格式解析，不是随手定义一套自己的写法。
    #[serde(default = "default_max_sync_bytes", deserialize_with = "deserialize_byte_size")]
    pub max_sync_bytes: u64,
    #[serde(default = "default_max_expanded_bytes", deserialize_with = "deserialize_byte_size")]
    pub max_expanded_bytes: u64,
    #[serde(default = "default_max_entries")]
    pub max_entries: u64,
    /// #62：单个 job 日志文件在本地磁盘上的写入上限——防失控构建（死循环刷屏）写满 runner
    /// 磁盘、殃及其它 job 的 workspace。只限制"落盘"这一路：达到上限后 `JobLog::append`
    /// 停止继续写文件（追加一行明确提示，不是静默丢弃），但 SSE broadcast/stdout 两路
    /// 不受影响，构建本身也不会因此失败或被打断——见 `exec/logs.rs::JobLog`。
    ///
    /// 🔴 走**专用**解析器：本字段不接受"解析结果为 0"，而另外两个 limits 保持原样（见
    /// `deserialize_nonzero_byte_size`）。
    #[serde(default = "default_max_log_bytes", deserialize_with = "deserialize_nonzero_byte_size")]
    pub max_log_bytes: u64,
    /// 单次构建执行总运行时长上限（秒，0 会被拒绝）。默认 7200s（2 小时）。
    #[serde(default = "default_max_run_secs", deserialize_with = "deserialize_nonzero_secs")]
    pub max_run_secs: u64,
    /// 单次构建连续无输出空闲上限（秒，0 会被拒绝）。默认 1800s（30 分钟）。
    #[serde(default = "default_idle_timeout_secs", deserialize_with = "deserialize_nonzero_secs")]
    pub idle_timeout_secs: u64,
    /// 镜像本机缺失时自动执行 `docker pull` 的总超时上限（秒，0 会被拒绝）。默认 1200s（20 分钟）。
    #[serde(default = "default_image_pull_timeout_secs", deserialize_with = "deserialize_nonzero_secs")]
    pub image_pull_timeout_secs: u64,
    /// 历史 per-job 日志（`{workspace_root}/logs/`）的 TTL 保留天数。默认 30 天；设为 0 关闭按时间淘汰。
    #[serde(default = "default_job_logs_max_age_days")]
    pub job_logs_max_age_days: u64,
    /// 历史 per-job 日志（`{workspace_root}/logs/`）受管文件总容量上限（支持 `"2GiB"`/`"512MiB"` 或裸字节）。
    /// 默认 2 GiB；设为 `"0"` 关闭按容量 LRU 淘汰。
    #[serde(default = "default_job_logs_max_total_bytes", deserialize_with = "deserialize_byte_size")]
    pub job_logs_max_total_bytes: u64,
}

fn deserialize_byte_size<'de, D>(deserializer: D) -> std::result::Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    parse_byte_size(&s).map_err(serde::de::Error::custom)
}

/// `max_log_bytes` 专用解析：**解析结果必须大于 0**。
///
/// 🔴 为什么单独一层、不改共用解析器：`parse_byte_size` / `deserialize_byte_size` 同时被
/// `max_sync_bytes` 与 `max_expanded_bytes` 使用，在那里面加守卫会**顺带改变那两个字段的
/// 行为**（它们本来没有"0 不合法"这条语义，改它们属于本次收紧之外的事）。
///
/// 🔴 为什么 0 必须拒绝：`JobLog::append` 的判据是 `written < max_bytes` ⇒ 配成 0 时
/// **第一行就不落盘**、文件里只剩一行"[forge] 已达上限"提示。这不是崩溃，是**静默把这次
/// 执行的全部日志掐掉**——而配置看起来"只是设了个上限"。日志是这套系统上排查失败的第一
/// 入口（`forge logs`、Web 的 log-view），一个把入口悄悄掐掉的配置值不该能启动起来。
///
/// 判据是**解析后的 u64 是否为 0**，不是字符串比较：`"0"` / `"0B"` / `"0KiB"` / `"0.4B"`
/// 全部命中（`parse_byte_size` 走 `(value * mult) as f64 as u64`，小数部分会被截断到 0）。
fn deserialize_nonzero_byte_size<'de, D>(deserializer: D) -> std::result::Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    let parsed = parse_byte_size(&s).map_err(serde::de::Error::custom)?;
    if parsed == 0 {
        return Err(serde::de::Error::custom(format!(
            "limits.max_log_bytes 必须大于 0（{s:?} 解析得到 0 字节）；设为 0 会让每次执行的全部日志都不落盘，\
             日志端点只会剩一行截断提示"
        )));
    }
    Ok(parsed)
}

/// 解析 `"10GiB"`/`"512MiB"` 这类字符串——docs/runner/06 的 `[limits]` 示例给的就是
/// 这个格式（二进制单位，1024 进制），跟 `exec/container.rs::parse_memory_to_mb` 那个
/// docker `--memory` 用的 `"24g"`（无 `iB`、单字母后缀）是两套不同来源的约定，不能共用同
/// 一个解析函数——分开写更诚实，硬凑一个函数兼容两种写法反而容易在某个后缀上出岔子。
fn parse_byte_size(s: &str) -> Result<u64> {
    let s = s.trim();
    let (num, mult): (&str, u64) = if let Some(n) = s.strip_suffix("GiB") {
        (n, 1024 * 1024 * 1024)
    } else if let Some(n) = s.strip_suffix("MiB") {
        (n, 1024 * 1024)
    } else if let Some(n) = s.strip_suffix("KiB") {
        (n, 1024)
    } else if let Some(n) = s.strip_suffix('B') {
        (n, 1)
    } else {
        (s, 1) // 裸数字：直接当字节数，方便测试/脚本传参不用拼单位字符串
    };
    let value: f64 = num.trim().parse().with_context(|| format!("无法解析字节大小配置: {s}"))?;
    Ok((value * mult as f64) as u64)
}

impl LimitsConfig {
    pub fn execution_timeouts(&self) -> crate::exec::timeout::ExecutionTimeouts {
        crate::exec::timeout::ExecutionTimeouts {
            max_run: std::time::Duration::from_secs(self.max_run_secs),
            idle: std::time::Duration::from_secs(self.idle_timeout_secs),
            image_pull: std::time::Duration::from_secs(self.image_pull_timeout_secs),
        }
    }

    pub fn job_log_reclaim_policy(&self) -> crate::exec::log_reclaim::JobLogReclaimPolicy {
        crate::exec::log_reclaim::JobLogReclaimPolicy::from_limits(
            self.job_logs_max_age_days,
            self.job_logs_max_total_bytes,
        )
    }
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            max_sync_bytes: default_max_sync_bytes(),
            max_expanded_bytes: default_max_expanded_bytes(),
            max_entries: default_max_entries(),
            max_log_bytes: default_max_log_bytes(),
            max_run_secs: default_max_run_secs(),
            idle_timeout_secs: default_idle_timeout_secs(),
            image_pull_timeout_secs: default_image_pull_timeout_secs(),
            job_logs_max_age_days: default_job_logs_max_age_days(),
            job_logs_max_total_bytes: default_job_logs_max_total_bytes(),
        }
    }
}

fn deserialize_nonzero_secs<'de, D>(deserializer: D) -> std::result::Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let secs = u64::deserialize(deserializer)?;
    if secs == 0 {
        return Err(serde::de::Error::custom(
            "执行超时配置必须大于 0 秒（禁止设为 0 关闭保护）",
        ));
    }
    Ok(secs)
}

fn default_max_run_secs() -> u64 {
    crate::exec::timeout::DEFAULT_MAX_RUN_SECS
}

fn default_idle_timeout_secs() -> u64 {
    crate::exec::timeout::DEFAULT_IDLE_TIMEOUT_SECS
}

fn default_image_pull_timeout_secs() -> u64 {
    crate::exec::timeout::DEFAULT_IMAGE_PULL_TIMEOUT_SECS
}

fn default_max_sync_bytes() -> u64 {
    10 * 1024 * 1024 * 1024 // 10 GiB；实测 acme_iOS full body 约 5.006 GiB，外部依赖已包含在其中，余量约 4.994 GiB
}

fn default_max_expanded_bytes() -> u64 {
    10 * 1024 * 1024 * 1024 // 10 GiB；实测 acme_iOS 展开量约 4.959 GiB，外部依赖已包含在其中，余量约 5.041 GiB
}

fn default_max_entries() -> u64 {
    200_000
}

fn default_max_log_bytes() -> u64 {
    512 * 1024 * 1024 // 512 MiB，docs/runner/03「日志」一节的默认值
}

fn default_job_logs_max_age_days() -> u64 {
    crate::exec::log_reclaim::DEFAULT_JOB_LOGS_MAX_AGE_DAYS
}

fn default_job_logs_max_total_bytes() -> u64 {
    crate::exec::log_reclaim::DEFAULT_JOB_LOGS_MAX_TOTAL_BYTES
}

/// D 档 T12：Iroh 网络层配置（docs/design/13-04 §4.1）。
/// `Clone`（2026-09-28 补）：Iroh 启动挪到 main.rs 的后台任务后，需要把这份配置 move 进
/// `tokio::spawn` 的 `'static` async block，不能再借用 `main()` 局部变量的引用。
#[derive(Debug, Clone, Deserialize)]
pub struct IrohConfig {
    #[serde(default)]
    pub mode: IrohMode,
    /// D 档 T20：强制 relay-only（禁用 direct 打洞）。relay-only 测试场景用——Endpoint 构建时
    /// `clear_ip_transports()`，只走 relay，避免「direct 打洞成功却假装走了 relay」的假绿
    /// （13-06 §4.1 明说 Docker 同 bridge 会直连，不能靠分网络假装不通）。
    #[serde(default)]
    pub force_relay: bool,
    /// Endpoint secret key 落点。`None` = 默认 `workspace_root/iroh-endpoint.key`。相对路径
    /// 解析为相对 workspace_root（**不相对 CWD**，13-04 §4.1 明确不建议允许相对 CWD）。
    #[serde(default)]
    pub secret_key_path: Option<PathBuf>,
    #[serde(default = "default_iroh_bind_v4")]
    pub bind_v4: String,
    #[serde(default)]
    #[allow(dead_code)] // T12 写好、main.rs 接线待 T09 联调消费
    pub bind_v6: Option<String>,
    #[serde(default = "default_address_report_debounce_ms")]
    #[allow(dead_code)] // T12 写好、main.rs 接线待 T09 联调消费
    pub address_report_debounce_ms: u64,
    #[serde(default = "default_parameters_refresh_secs")]
    #[allow(dead_code)] // T12 写好、main.rs 接线待 T09 联调消费
    pub parameters_refresh_secs: u64,
    #[serde(default = "default_session_auth_timeout_secs")]
    #[allow(dead_code)] // T12 写好、main.rs 接线待 T09 联调消费
    pub session_auth_timeout_secs: u64,
    /// 【2026-09-07 新增，grbs iroh-multihome 第 2 步】多 home relay 白名单，默认空
    /// （=旧行为不变：单 home，走 `relay_mode(RelayMode::Custom(..))`）。
    ///
    /// **显式列出具体 URL，不是"要几个"这种数量配置**——原因：这些 URL 必须是 Manager
    /// 下发的 `NetworkParametersResponse.relay_urls` 的子集（同一份 auth token 归属体系），
    /// 配错一个（比如手误配了一个 Manager 根本没告诉这台 runner 的 relay）应该在启动时就
    /// 报错，而不是"数量凑够了就随便选几个"——那样会悄悄绑定到错误的 relay 且没有任何
    /// 信号（参见仓库 CLAUDE.md §68：把错误变成会响的东西，不是变成静默的默认值）。
    ///
    /// 这是一个显式 opt-in 开关：只有 vendor 进本仓库 `third_party/iroh-1.0.3-multihome/`
    /// 的打了多 home 补丁的 iroh（第 3 步，用户拍板，见根 `Cargo.toml` 的
    /// `[patch.crates-io]` 注释）才支持真正同时维持多个 home relay；不填这个字段时完全
    /// 不触碰该能力，行为与打补丁之前逐字节一致。
    #[serde(default)]
    pub multihome_relay_urls: Vec<String>,
}

impl IrohConfig {
    /// 解析 secret key 的真实落点：None → `workspace_root/iroh-endpoint.key`；相对路径 →
    /// 相对 workspace_root；绝对路径 → 原样。跟 `RunnerConfig::state_file_path` 同一个原则
    /// （同宿主路径铁律覆盖的目录）。
    pub fn resolved_secret_key_path(&self, workspace_root: &std::path::Path) -> PathBuf {
        match &self.secret_key_path {
            Some(p) if p.is_absolute() => p.clone(),
            Some(p) => workspace_root.join(p),
            None => workspace_root.join("iroh-endpoint.key"),
        }
    }
}

/// 手写 `Default`（不是 `derive`）：字段有自定义 default 函数（`default_iroh_bind_v4` 等），
/// `derive(Default)` 会全部落零值，跟 serde 字段级 default 的语义不一致。
impl Default for IrohConfig {
    fn default() -> Self {
        Self {
            mode: IrohMode::default(),
            force_relay: false,
            secret_key_path: None,
            bind_v4: default_iroh_bind_v4(),
            bind_v6: None,
            address_report_debounce_ms: default_address_report_debounce_ms(),
            parameters_refresh_secs: default_parameters_refresh_secs(),
            session_auth_timeout_secs: default_session_auth_timeout_secs(),
            multihome_relay_urls: Vec::new(),
        }
    }
}

/// D 档 T12：Iroh 运行模式（13-04 §4.1）。
#[derive(Debug, Deserialize, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum IrohMode {
    Disabled,
    #[default]
    Prefer,
    Required,
}

impl IrohMode {
    pub fn enabled(self) -> bool {
        !matches!(self, IrohMode::Disabled)
    }
}

fn default_iroh_bind_v4() -> String {
    "0.0.0.0:0".to_string()
}

fn default_address_report_debounce_ms() -> u64 {
    1000
}

fn default_parameters_refresh_secs() -> u64 {
    300
}

fn default_session_auth_timeout_secs() -> u64 {
    10
}

impl RunnerConfig {
    pub fn load(path: &std::path::Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("读取配置文件失败: {}", path.display()))?;
        toml::from_str(&raw).with_context(|| format!("解析配置文件失败: {}", path.display()))
    }

    /// runner-state.json 的落点：workspace_root 下——同宿主路径铁律覆盖的目录，
    /// 保证容器重启、卷重新挂载后依然能找到（docs/runner/00 附注"runner 重启必须无害"）。
    pub fn state_file_path(&self) -> PathBuf {
        self.runner.workspace_root.join("runner-state.json")
    }
}

/// 命令行参数的解析结果。`parse_cli_args` 是纯函数（识别），打印/退出的动作收在
/// [`parse_config_path`] 那层薄壳里——这样解析逻辑本身可以被单测直接覆盖，而
/// "未知参数必须非零退出、不启动服务"这个端到端行为由 `tests/cli_args.rs` 用真二进制验证。
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub(crate) enum CliAction {
    /// 正常启动，携带 config 路径（未给 `--config` 时为默认 `runner.toml`）。
    Run(PathBuf),
    /// `--version` / `-V`：打印版本后退出（不启动服务）。
    Version,
}

/// 解析 `forge-runner [--config <path>] [--version]`。
///
/// 【2026-08-28 生产事故背景，这条校验存在的理由】team-lead 在 runner-linux-1 上跑了
/// `forge-runner --config /srv/forge/runner.toml --version` 想查版本——旧实现只认
/// `--config`、**其余参数一律静默忽略**，于是 `--version` 被吞掉、第二个 runner 完整
/// 启动并抢占了正主的隧道（同 runner_id 互相顶替），manager 侧重连 7106 次、持续 7 小时。
/// 症状（重连循环）和成因（一个被忽略的 CLI 参数）完全联系不起来。
/// ⇒ 未知参数必须**当场报错退出**，而不是静默忽略后照常启动——这是把"下次注意"换成
/// 一个会响的东西：下一个想查版本的人不会再留下一个抢隧道的常驻进程。
pub(crate) fn parse_cli_args(args: &[String]) -> Result<CliAction, String> {
    let mut config: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--version" | "-V" => return Ok(CliAction::Version),
            "--config" => {
                let Some(value) = args.get(i + 1) else {
                    return Err("--config 需要一个参数值（当前是最后一个参数）".to_string());
                };
                if config.is_some() {
                    return Err("--config 只能出现一次".to_string());
                }
                config = Some(PathBuf::from(value));
                i += 2;
            }
            other => {
                return Err(format!(
                    "未知参数：{other}。forge-runner 只支持 --config <path> 与 --version（-V）。\
                     未知参数一律拒绝启动，不静默忽略——曾经一条被静默忽略的 --version 让第二个 \
                     runner 进程启动并抢占了正主的隧道（2026-08-28 生产事故）"
                ));
            }
        }
    }
    Ok(CliAction::Run(config.unwrap_or_else(|| PathBuf::from("runner.toml"))))
}

/// 进程入口的参数解析薄壳：`--version` 打印版本退出 0；参数错误打印原因退出 2；
/// 其余返回 config 路径。解析逻辑在 [`parse_cli_args`]（纯函数）里。
pub fn parse_config_path() -> PathBuf {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse_cli_args(&args) {
        Ok(CliAction::Run(path)) => path,
        Ok(CliAction::Version) => {
            // FORGE_VERSION 由 build.rs 注入（CI_COMMIT_TAG → git describe → <pkg>-unknown）。
            // ⚠️ **不要改回 CARGO_PKG_VERSION**：workspace 版本从建仓起就是 0.1.0、不跟发布 tag 走，
            // 于是这行会"信心十足地报一个错版本号"——比没有版本号更糟（没有的时候人知道去查，
            // 报错的时候人会信）。2026-09-04 之前七台机器上它全都打印 0.1.0。
            let _ = std::io::Write::write_fmt(
                &mut std::io::stdout(),
                format_args!("forge-runner {}\n", env!("FORGE_VERSION")),
            );
            std::process::exit(0);
        }
        Err(message) => {
            let _ = std::io::Write::write_fmt(
                &mut std::io::stderr(),
                format_args!("forge-runner: 参数错误：{message}\n"),
            );
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docker_mirrors_are_opt_in_and_allow_ports() {
        let old: RunnerConfig = toml::from_str(MINIMAL_TOML).unwrap();
        assert!(old.docker.registry_mirrors.is_empty());
        assert_eq!(old.docker.mirror_probe_timeout_secs, 3);
        let configured: RunnerConfig = toml::from_str(&format!(
            "{MINIMAL_TOML}\n[docker]\nmirror_probe_timeout_secs = 5\n\
             [docker.registry_mirrors]\n\"origin.test:5000\" = \"cache.test:8443\""
        )).unwrap();
        assert_eq!(configured.docker.mirror_probe_timeout_secs, 5);
        assert_eq!(configured.docker.registry_mirrors["origin.test:5000"], "cache.test:8443");
    }

    #[test]
    fn docker_mirrors_reject_zero_timeout_and_invalid_hosts_on_both_sides() {
        let err = toml::from_str::<DockerConfig>("mirror_probe_timeout_secs = 0").unwrap_err();
        assert!(err.to_string().contains("大于 0"));
        for bad in [
            "", "cache", "org", "LOCALHOST", "https://cache.test", "host/repo", "host ", "a b",
            "a@b", "a:bad", "a:65536", "a?b", "host.test/repo", "host.test?x", "host.test#tag",
            "host.test:0", "host.test:", "a@b.test:5000", "cache..test", "a.test:bad",
            "cache.test:+5000", "[::1]junk:5000",
        ] {
            for (from, to) in [(bad, "ok.test"), ("ok.test", bad)] {
                let raw = format!("[registry_mirrors]\n{from:?} = {to:?}");
                let err = toml::from_str::<DockerConfig>(&raw).unwrap_err();
                assert!(err.to_string().contains("docker.registry_mirrors"), "{raw}: {err}");
            }
        }
    }

    #[test]
    fn docker_mirrors_accept_explicit_registry_hosts_on_both_sides() {
        for host in ["reg-cache.example.com", "localhost:5000", "localhost", "192.0.2.48:5000", "cache:5000", "[::1]:5000"] {
            for (source, target) in [(host, "other.test"), ("other.test", host)] {
                let raw = format!("[registry_mirrors]\n{source:?} = {target:?}");
                let cfg: DockerConfig = toml::from_str(&raw).unwrap();
                assert_eq!(cfg.registry_mirrors[source], target);
            }
        }
    }

    #[test]
    fn docker_mirrors_reject_target_collisions_even_when_case_differs() {
        // a.test/app:v1 和 b.test/app:v1 不能都改写为 cache.test/app:v1。
        for target in ["cache.test", "CaChE.TeSt"] {
            let raw = format!("[registry_mirrors]\n\"a.test\" = \"cache.test\"\n\"b.test\" = {target:?}");
            let err = toml::from_str::<DockerConfig>(&raw).unwrap_err();
            assert!(err.to_string().contains("共用镜像站 cache.test"), "{err}");
        }
        let separate = "[registry_mirrors]\n\"a.test\" = \"CACHE.test:5000\"\n\"b.test\" = \"cache.test:5001\"";
        let cfg: DockerConfig = toml::from_str(separate).unwrap();
        assert_eq!(cfg.registry_mirrors["a.test"], "cache.test:5000");
        assert_eq!(cfg.registry_mirrors["b.test"], "cache.test:5001");
    }

    const MINIMAL_TOML: &str = r#"
[manager]
url = "http://127.0.0.1:8787"
bootstrap_key = "bk_test"

[runner]
name = "run_test0000000001"
http_url = "http://127.0.0.1:7979"
workspace_root = "/tmp/forge-runner-test-config"
"#;

    /// 【2026-08-28 属主修复的兼容性回归】老 runner.toml（cc 两台、集成测试 harness 生成的
    /// 那批）没有 workspace_uid/workspace_gid——必须照常解析成 None（= no-op），不能把
    /// 现有部署全部弄挂。这是"字段为什么给默认值而不是必填"的直接验证。
    #[test]
    fn workspace_uid_gid_default_to_none_when_absent() {
        let cfg: RunnerConfig = toml::from_str(MINIMAL_TOML).expect("没有 workspace_uid 的老配置必须能解析");
        assert_eq!(cfg.runner.executor_kind, ExecutorKind::Docker, "未配置 executor_kind 必须保持 Android Docker 主路径");
        assert_eq!(cfg.runner.workspace_uid, None);
        assert_eq!(cfg.runner.workspace_gid, None);
        assert_eq!(
            crate::ownership::WorkspaceOwner::from_config(cfg.runner.workspace_uid, cfg.runner.workspace_gid),
            crate::ownership::WorkspaceOwner::default(),
            "未配置时 owner 应该是 no-op"
        );
    }

    /// 【执行卡 §5 门禁】`max_log_bytes` 解析结果为 0 ⇒ **拒绝启动**，且错误信息点名这个字段。
    ///
    /// 判据是"解析后的 u64 是不是 0"，不是字符串比较——`parse_byte_size` 走
    /// `(value * mult) as f64 as u64`，所以 `"0.4B"` 这类归零输入同样命中（小数被截断）。
    #[test]
    fn max_log_bytes_rejects_any_value_that_resolves_to_zero() {
        // 含"小数乘完归零"（`0.4B` = 0.4 字节、`0.0001KiB` = 0.1024 字节）与"负数/NaN"这两类：
        // `parse_byte_size` 是 `(value * mult) as f64 as u64`，负数与 NaN 的 `as u64` 都饱和到 0
        // ⇒ 它们同样必须被这条专用正值守卫拦下（判据是**解析后的 u64**，不是字符串形态）。
        for raw in ["0", "0B", "0KiB", "0MiB", "0GiB", "0.4B", "0.0001KiB", "-1", "-0.5MiB", "NaN"] {
            let error = toml::from_str::<RunnerConfig>(&format!(
                "{MINIMAL_TOML}\n[limits]\nmax_log_bytes = \"{raw}\"\n"
            ))
            .err()
            .unwrap_or_else(|| panic!("max_log_bytes = {raw:?} 解析得到 0，必须拒绝启动"));
            let text = error.to_string();
            assert!(
                text.contains("max_log_bytes") && text.contains('0'),
                "错误信息必须点名 limits.max_log_bytes 并说明解析结果，实际: {text}"
            );
        }
    }

    /// 正对照：**只收紧 `max_log_bytes`，另外两个 limits 的行为必须完全不变**。
    /// 共用解析器里加守卫会顺带改掉它们——这条就是防那次"顺手"的。
    #[test]
    fn other_limits_still_accept_zero_and_positive_values_unchanged() {
        let cfg: RunnerConfig = toml::from_str(&format!(
            "{MINIMAL_TOML}\n[limits]\nmax_sync_bytes = \"0\"\nmax_expanded_bytes = \"0\"\n"
        ))
        .expect("max_sync_bytes / max_expanded_bytes 的既有行为不得被本次收紧影响");
        assert_eq!(cfg.limits.max_sync_bytes, 0);
        assert_eq!(cfg.limits.max_expanded_bytes, 0);

        // 同一份配置里 max_log_bytes 给正值照常解析（含带单位与裸数字两种写法）。
        let cfg: RunnerConfig = toml::from_str(&format!(
            "{MINIMAL_TOML}\n[limits]\nmax_log_bytes = \"512MiB\"\n"
        ))
        .expect("正值的 max_log_bytes 必须照常解析");
        assert_eq!(cfg.limits.max_log_bytes, 512 * 1024 * 1024);
        let cfg: RunnerConfig = toml::from_str(&format!(
            "{MINIMAL_TOML}\n[limits]\nmax_log_bytes = \"1\"\n"
        ))
        .expect("裸数字必须是合法字节数（脚本/测试会这么传）");
        assert_eq!(cfg.limits.max_log_bytes, 1);

        // 与 harness `validate_test_byte_size` 的**同一组边界值**对齐（两边判据必须同构，
        // 否则会出现"env.sh 放行、runner 才拒绝"这种把报错推到更晚的形态）：
        //   · 小数但乘完 >= 1 ⇒ 合法（0.4KiB = 409 字节）；
        //   · 前导零但数值非零 ⇒ 合法（0512MiB = 512MiB）——**形态正则最容易错拒这一类**；
        //   · 小数且乘完 < 1 ⇒ 归零 ⇒ 拒绝（在下面那条负向测试里）。
        let parsed: RunnerConfig = toml::from_str(&format!(
            "{MINIMAL_TOML}\n[limits]\nmax_log_bytes = \"0.4KiB\"\n"
        ))
        .expect("0.4KiB 解析成 409 字节，是合法正值");
        assert_eq!(parsed.limits.max_log_bytes, 409);
        let parsed: RunnerConfig = toml::from_str(&format!(
            "{MINIMAL_TOML}\n[limits]\nmax_log_bytes = \"0512MiB\"\n"
        ))
        .expect("前导零不影响数值，0512MiB 必须被接受");
        assert_eq!(parsed.limits.max_log_bytes, 512 * 1024 * 1024);
    }

    /// 新机器不写 `[limits]` 时也必须得到覆盖当前大仓库冷启动的成对默认值；只改一个默认值
    /// 会让另一道尺寸闸继续静默拦截请求。
    #[test]
    fn limits_default_to_10_gib_pair_when_absent() {
        let cfg: RunnerConfig = toml::from_str(MINIMAL_TOML).expect("最小配置必须能解析");
        assert_eq!(cfg.limits.max_sync_bytes, 10 * 1024 * 1024 * 1024);
        assert_eq!(cfg.limits.max_expanded_bytes, 10 * 1024 * 1024 * 1024);
    }

    /// T0.1（docs/design/32 §5.2）：**老 runner.toml 没有 `[telemetry]` 段 ⇒ 落到「未验证」**，
    /// 不是默认宿主视角。默认值的选择是代价不对称决定的（team-lead 2026-09-09 裁决）：
    /// 默认 execution-host 而实际读到容器视角会让满载机器恒显最闲，比没有这个功能更糟。
    #[test]
    fn telemetry_scope_defaults_to_unverified_when_absent() {
        let cfg: RunnerConfig = toml::from_str(MINIMAL_TOML).expect("没有 [telemetry] 的老配置必须能解析");
        assert_eq!(cfg.telemetry.cpu_scope, None, "未配置必须是「未验证」，不能默认 execution-host");
        assert_eq!(cfg.telemetry.memory_scope, None);
        assert_eq!(
            crate::telemetry::verified_scope(cfg.telemetry.cpu_scope.as_deref()).unwrap_err(),
            crate::telemetry::SCOPE_NOT_VERIFIED,
            "未验证 ⇒ 调用方必须转成 unsupported"
        );
    }

    /// 配了就必须真的读进来（同 workspace_uid 那条的教训：定义了没消费 = 静默丢失）。
    #[test]
    fn telemetry_scope_is_parsed_when_present() {
        let cfg: RunnerConfig = toml::from_str(&format!(
            "{MINIMAL_TOML}\n[telemetry]\ncpu_scope = \"execution-host\"\nmemory_scope = \"execution-host\"\n"
        ))
        .expect("带 [telemetry] 的配置必须能解析");
        assert_eq!(cfg.telemetry.cpu_scope.as_deref(), Some("execution-host"));
        assert_eq!(
            crate::telemetry::verified_scope(cfg.telemetry.cpu_scope.as_deref()).unwrap(),
            "execution-host"
        );
    }

    /// 配了就必须真的读进来——"定义了没消费"（workspace_uid 十天无人接的那条老注释）就是
    /// 这次事故的根因之一，这条测试锁住"配置 → 解析"这半段不再悄悄丢失。
    #[test]
    fn workspace_uid_gid_are_parsed_when_present() {
        let cfg: RunnerConfig = toml::from_str(&format!("{MINIMAL_TOML}\nworkspace_uid = 1000\nworkspace_gid = 1000\n"))
            .expect("带 workspace_uid/gid 的配置必须能解析");
        assert_eq!(cfg.runner.workspace_uid, Some(1000));
        assert_eq!(cfg.runner.workspace_gid, Some(1000));
    }

    /// native 只能显式启用，默认值固定为 Docker；这条配置层测试防止拼写/serde 修改后把
    /// macOS runner 静默落回 Docker，或反过来让全部旧 Android 配置误进 native。
    #[test]
    fn executor_kind_parses_explicit_macos_native() {
        let cfg: RunnerConfig = toml::from_str(&format!("{MINIMAL_TOML}\nexecutor_kind = \"macos-native\"\n"))
            .expect("macos-native executor_kind 必须能解析");
        assert_eq!(cfg.runner.executor_kind, ExecutorKind::MacOSNative);
    }

    /// docs/design/26 阶段 1：`executor_kind = "host"` 是这次新增的第三个值（reviewer 复核
    /// 点名缺口 MAJOR③）——它是这台机器真正上线前唯一会被读到的入口配置，serde 属性配错
    /// （比如漏了 kebab-case rename、或枚举顺序影响了什么）此前没有任何测试会告诉你。
    /// 跟上面 `executor_kind_parses_explicit_macos_native` 同一形状。
    #[test]
    fn executor_kind_parses_explicit_host() {
        let cfg: RunnerConfig = toml::from_str(&format!("{MINIMAL_TOML}\nexecutor_kind = \"host\"\n"))
            .expect("host executor_kind 必须能解析");
        assert_eq!(cfg.runner.executor_kind, ExecutorKind::Host);
    }

    /// `tags` 未配置时必须默认空数组，不能因为缺一个 `#[serde(default)]` 而解析失败——
    /// 现存 5 台已部署 docker runner 的 `runner.toml` 里都没有这一行，`RunnerConfig`
    /// 解析失败就是这批机器直接起不来。
    #[test]
    fn tags_default_to_empty_when_absent() {
        let cfg: RunnerConfig = toml::from_str(MINIMAL_TOML).expect("没有 tags 的老配置必须能解析");
        assert!(cfg.runner.tags.is_empty(), "未配置 tags 时应该默认空，不是意外附带某个调度限制");
    }

    /// 配了就必须真的读进来（回归 workspace_uid/gid 那次教训："定义了没消费"是十天无人接的
    /// 根因之一）——这条钉住 `tags` 这半没有重蹈覆辙。
    #[test]
    fn tags_are_parsed_when_present() {
        let cfg: RunnerConfig = toml::from_str(&format!("{MINIMAL_TOML}\ntags = [\"macos\", \"acme-app-ios\"]\n"))
            .expect("带 tags 的配置必须能解析");
        assert_eq!(cfg.runner.tags, vec!["macos".to_string(), "acme-app-ios".to_string()]);
    }

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    /// 【2026-08-28 生产事故回归】旧实现只认 --config、其余参数静默忽略——一条
    /// `--version` 让第二个 runner 完整启动并抢隧道（manager 重连 7106 次）。
    /// 未知参数必须解析为 Err；`--version` 必须被识别为 Version（而不是被吞掉后
    /// 走 Run 启动）。端到端"非零退出且不启动服务"由 tests/cli_args.rs 用真二进制验证。
    #[test]
    fn cli_args_reject_unknown_and_recognize_version() {
        use CliAction::*;

        // 无参数 → 默认 config 路径。
        assert_eq!(parse_cli_args(&argv(&[])), Ok(Run(PathBuf::from("runner.toml"))));
        // --config 正常路径。
        assert_eq!(
            parse_cli_args(&argv(&["--config", "/srv/forge/runner.toml"])),
            Ok(Run(PathBuf::from("/srv/forge/runner.toml")))
        );
        // --version / -V 被识别——事故现场那条命令：--config 在前、--version 在后，
        // 旧实现在 --config 处直接 return，--version 从未被看到。
        assert_eq!(parse_cli_args(&argv(&["--version"])), Ok(Version));
        assert_eq!(parse_cli_args(&argv(&["-V"])), Ok(Version));
        assert_eq!(
            parse_cli_args(&argv(&["--config", "/srv/forge/runner.toml", "--version"])),
            Ok(Version)
        );

        // 未知参数：必须 Err（消息要点名那个参数，让人一眼知道是哪个不被支持）。
        for bad in ["--whatever", "extra-positional", "-x", "--config"] {
            let args = if bad == "--config" { argv(&["--config"]) } else { argv(&[bad]) };
            let err = parse_cli_args(&args).expect_err(&format!("参数 {bad:?} 必须被拒绝"));
            assert!(err.contains(bad), "错误消息必须点名被拒绝的参数（{bad}），实际: {err}");
        }
        // --config 重复 → Err。
        assert!(parse_cli_args(&argv(&["--config", "a.toml", "--config", "b.toml"])).is_err());
    }

    // ── [logs] 段：判据是"没配就什么都不做"（Docker 路径的安全前提）────────────────────

    /// 🔴 **最重要的一条**：老配置里根本没有 `[logs]` 段，必须解析成功且
    /// `active_policy()` 返回 `None` ⇒ `logging::take_over_own_log` 什么都不做。
    ///
    /// 这条锁的是"升级镜像不会把生产 docker runner 的 `docker logs` 弄哑"：
    /// 那 5 台的 runner.toml 都不带 `[logs]`，镜像默认 `ENV RUST_LOG=info` 与日志接管是两件事，
    /// 后者**只由这一行决定**。撤销"`file` 为 None ⇒ 返回 None" → 所有 docker runner 一升级
    /// 就会被接管 stdio，`docker logs` 变空，而 runner 心跳一切正常（静默回归）。
    #[test]
    fn logs_absent_means_no_takeover() {
        let cfg: RunnerConfig = toml::from_str(MINIMAL_TOML).expect("老配置必须能解析");
        assert!(
            cfg.logs.active_policy().is_none(),
            "没写 [logs] 段时不能启用日志接管——Docker runner 的 owner 是 dockerd"
        );
    }

    /// 只配了 `max_bytes`/`backups` 而没配 `file`，同样不接管：**开关只有 `file` 一个**，
    /// 不搞"配了别的就算开了"的隐式推断（那种推断会让一台机器在没人注意时换掉日志形态）。
    #[test]
    fn logs_without_file_do_not_enable_takeover() {
        let cfg: RunnerConfig = toml::from_str(&format!(
            "{MINIMAL_TOML}\n[logs]\nmax_bytes = 1024\nbackups = 2\n"
        ))
        .expect("解析");
        assert!(cfg.logs.active_policy().is_none(), "没有 file 就没有接管，其他字段只是参数");
    }

    /// 配了 `file` ⇒ 接管，且未写的那两个字段落到默认值（128MiB / 5 份）。
    #[test]
    fn logs_with_file_uses_documented_defaults() {
        let cfg: RunnerConfig = toml::from_str(&format!(
            "{MINIMAL_TOML}\n[logs]\nfile = \"/Users/x/forge/runner.log\"\n"
        ))
        .expect("解析");
        let (path, max_bytes, backups) = cfg.logs.active_policy().expect("配了 file 就该接管");
        assert_eq!(path, PathBuf::from("/Users/x/forge/runner.log"));
        assert_eq!(max_bytes, crate::logging::DEFAULT_MAX_BYTES, "默认单文件上限");
        assert_eq!(backups, crate::logging::DEFAULT_BACKUPS, "默认备份份数");
        assert_eq!(
            crate::logging::DEFAULT_MAX_BYTES,
            128 * 1024 * 1024,
            "默认上限是 128MiB——依据（按字节速率算，不是行速率）写在 \
             logging::DEFAULT_MAX_BYTES 的文档里；改这个值必须一起改那段依据"
        );
    }

    /// 显式值优先于默认值（正对照：证明上面那条不是在测"恰好等于默认"）。
    #[test]
    fn logs_explicit_values_win_over_defaults() {
        let cfg: RunnerConfig = toml::from_str(&format!(
            "{MINIMAL_TOML}\n[logs]\nfile = \"/tmp/a.log\"\nmax_bytes = 4096\nbackups = 3\n"
        ))
        .expect("解析");
        let (path, max_bytes, backups) = cfg.logs.active_policy().expect("接管");
        assert_eq!(path, PathBuf::from("/tmp/a.log"));
        assert_eq!(max_bytes, 4096);
        assert_eq!(backups, 3);
    }

    #[test]
    fn limits_execution_timeouts_default_to_2h_and_30m() {
        let cfg: RunnerConfig = toml::from_str(MINIMAL_TOML).expect("老配置必须能解析");
        assert_eq!(cfg.limits.max_run_secs, 7200);
        assert_eq!(cfg.limits.idle_timeout_secs, 1800);
        assert_eq!(cfg.limits.image_pull_timeout_secs, 1200);
        let timeouts = cfg.limits.execution_timeouts();
        assert_eq!(timeouts.max_run, std::time::Duration::from_secs(7200));
        assert_eq!(timeouts.idle, std::time::Duration::from_secs(1800));
        assert_eq!(timeouts.image_pull, std::time::Duration::from_secs(1200));
    }

    #[test]
    fn limits_execution_timeouts_accept_positive_overrides() {
        let cfg: RunnerConfig = toml::from_str(&format!(
            "{MINIMAL_TOML}\n[limits]\nmax_run_secs = 3600\nidle_timeout_secs = 600\nimage_pull_timeout_secs = 900\n"
        ))
        .expect("显式正整数秒数必须能解析");
        let timeouts = cfg.limits.execution_timeouts();
        assert_eq!(timeouts.max_run, std::time::Duration::from_secs(3600));
        assert_eq!(timeouts.idle, std::time::Duration::from_secs(600));
        assert_eq!(timeouts.image_pull, std::time::Duration::from_secs(900));
    }

    #[test]
    fn limits_execution_timeouts_reject_zero() {
        let err_max = toml::from_str::<RunnerConfig>(&format!(
            "{MINIMAL_TOML}\n[limits]\nmax_run_secs = 0\n"
        ))
        .expect_err("max_run_secs = 0 必须被拒绝");
        assert!(err_max.to_string().contains("大于 0"));

        let err_idle = toml::from_str::<RunnerConfig>(&format!(
            "{MINIMAL_TOML}\n[limits]\nidle_timeout_secs = 0\n"
        ))
        .expect_err("idle_timeout_secs = 0 必须被拒绝");
        assert!(err_idle.to_string().contains("大于 0"));

        let err_pull = toml::from_str::<RunnerConfig>(&format!(
            "{MINIMAL_TOML}\n[limits]\nimage_pull_timeout_secs = 0\n"
        ))
        .expect_err("image_pull_timeout_secs = 0 必须被拒绝");
        assert!(err_pull.to_string().contains("大于 0"));
    }

    #[test]
    fn limits_job_logs_reclaim_defaults_and_custom_overrides() {
        // 老 runner.toml 不含新字段时必须落到 30 天 / 2 GiB 默认值
        let default_cfg: RunnerConfig = toml::from_str(MINIMAL_TOML).expect("老配置必须能解析");
        assert_eq!(default_cfg.limits.job_logs_max_age_days, 30);
        assert_eq!(default_cfg.limits.job_logs_max_total_bytes, 2 * 1024 * 1024 * 1024);
        let default_policy = default_cfg.limits.job_log_reclaim_policy();
        assert_eq!(default_policy.max_age_days, 30);
        assert_eq!(default_policy.max_total_bytes, 2 * 1024 * 1024 * 1024);

        // 支持带单位字符串自定义覆盖
        let custom_cfg: RunnerConfig = toml::from_str(&format!(
            "{MINIMAL_TOML}\n[limits]\njob_logs_max_age_days = 7\njob_logs_max_total_bytes = \"512MiB\"\n"
        ))
        .expect("自定义 job_logs 回收配置应解析成功");
        assert_eq!(custom_cfg.limits.job_logs_max_age_days, 7);
        assert_eq!(custom_cfg.limits.job_logs_max_total_bytes, 512 * 1024 * 1024);

        // 支持裸字节数与 0（关闭对应维度的淘汰）
        let bare_cfg: RunnerConfig = toml::from_str(&format!(
            "{MINIMAL_TOML}\n[limits]\njob_logs_max_age_days = 0\njob_logs_max_total_bytes = \"1048576\"\n"
        ))
        .expect("裸字节与 0 天配置应解析成功");
        assert_eq!(bare_cfg.limits.job_logs_max_age_days, 0);
        assert_eq!(bare_cfg.limits.job_logs_max_total_bytes, 1_048_576);

        let disabled_cfg: RunnerConfig = toml::from_str(&format!(
            "{MINIMAL_TOML}\n[limits]\njob_logs_max_age_days = 0\njob_logs_max_total_bytes = \"0\"\n"
        ))
        .expect("双 0 关闭配置应解析成功");
        assert_eq!(disabled_cfg.limits.job_logs_max_age_days, 0);
        assert_eq!(disabled_cfg.limits.job_logs_max_total_bytes, 0);
    }

    #[test]
    fn artifacts_config_defaults_and_custom_overrides() {
        // 老 runner.toml 不含 [artifacts] 段时应安全落到默认值
        let default_cfg: RunnerConfig = toml::from_str(MINIMAL_TOML).expect("老配置必须能解析");
        assert_eq!(default_cfg.artifacts.base_store_dir, None);
        assert_eq!(default_cfg.artifacts.base_store_max_bytes, 8 * 1024 * 1024 * 1024);
        assert_eq!(default_cfg.artifacts.base_store_max_entries, 6);
        assert_eq!(default_cfg.artifacts.spool_dir, None);
        assert_eq!(default_cfg.artifacts.spool_max_bytes, 4 * 1024 * 1024 * 1024);
        assert_eq!(default_cfg.artifacts.max_concurrent_patches, 2);

        // 自定义 [artifacts] 覆盖（支持字节单位字符串）
        let custom_cfg: RunnerConfig = toml::from_str(&format!(
            "{MINIMAL_TOML}\n[artifacts]\n\
             base_store_dir = \"/data/bases\"\n\
             base_store_max_bytes = \"12GiB\"\n\
             base_store_max_entries = 10\n\
             spool_dir = \"/data/spool\"\n\
             spool_max_bytes = \"2GiB\"\n\
             max_concurrent_patches = 4\n"
        ))
        .expect("自定义 [artifacts] 段必须解析成功");
        assert_eq!(custom_cfg.artifacts.base_store_dir, Some(PathBuf::from("/data/bases")));
        assert_eq!(custom_cfg.artifacts.base_store_max_bytes, 12 * 1024 * 1024 * 1024);
        assert_eq!(custom_cfg.artifacts.base_store_max_entries, 10);
        assert_eq!(custom_cfg.artifacts.spool_dir, Some(PathBuf::from("/data/spool")));
        assert_eq!(custom_cfg.artifacts.spool_max_bytes, 2 * 1024 * 1024 * 1024);
        assert_eq!(custom_cfg.artifacts.max_concurrent_patches, 4);
    }
}
