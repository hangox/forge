//! 全局配置：`~/.forge/config.toml`（docs/client/01「全局配置」，用户可编辑，可截图贴给
//! 别人看）。曾经的第二个文件 `credentials.toml`（register 的登记回执）已随决策 X 整体删除
//! （docs/design/16 §4.3.1）：endpointId 改从 key 文件只读派生，用户盘上残留的旧文件
//! 不再被读、无需清理。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

const CONFIG_FILE: &str = "config.toml";

/// `FORGE_HOME` 覆盖点的环境变量名。导出成常量是为了让调用方（生产与测试）引用同一个
/// 字面量——两边各写一遍字面量时，改名会让其中一边悄悄失效，而失效现象是"覆盖没生效"，
/// 与"本来就没设"完全同形。
pub const FORGE_HOME_ENV: &str = "FORGE_HOME";

/// `~/.forge/` 目录本身。**不做磁盘 IO**——是否存在由调用方按语义决定（跟
/// `sync::WorkspaceStore::dir_for` 在 forge-runner 里的角色一致：只算路径，不隐式建目录）。
///
/// ## 覆盖点：环境变量 `FORGE_HOME`
///
/// 存在且非空时直接用它，**不再看平台家目录**。两件事都要这个覆盖点：
///
/// 1. **测试隔离（这是它存在的直接原因）**：靠"改家目录环境变量"来隔离 `~/.forge` 在
///    Windows 上是**静默失效**的——`dirs::home_dir()` 在 unix 上看 `HOME`，在 windows 上
///    **不看 `USERPROFILE`**（走 `SHGetKnownFolderPath(FOLDERID_Profile)`，环境变量改不动
///    它）⇒ 设了 `USERPROFILE` 的测试照样绿，东西却写进了**真实**用户目录。
///    `FORGE_HOME` 两个平台都真的生效，而且它是**进程级**的 ⇒ 库函数内部 spawn 的子进程
///    （`daemon::client::spawn_daemon_detached`）也继承得到——那正是
///    `tests/daemon_auto_spawn.rs` 必须有的能力（它拿不到 per-Command 的 env）。
/// 2. **可携带的运行环境**：把 forge 的全部机器级状态（配置/凭据/身份/日志/socket）指到
///    别处，不需要动真实家目录。
///
/// ⚠️ 它只覆盖"forge 自己的目录"这一件事；`config::project::discover` 向上找工程根时用的
/// 家目录边界仍取平台家目录——那是"哪一块不该被当成工程根"的语义，跟 forge 的目录不是
/// 同一个概念，不要顺手把它一起改掉。
///
/// 🔴 **`cfg(test)` 下这里【结构性地】碰不到真实家目录**：平台家目录那一档不再是
/// `dirs::home_dir()`，而是 [`platform_home()`] 里按编译模式二选一的结果——生产用真实
/// 家目录，`cargo test --lib` 用每进程一个私有临时目录（见 [`test_process_home_fallback`]
/// 的文档，那里解释了为什么不能靠"每条测试各自设 FORGE_HOME"）。
pub fn forge_home() -> Result<PathBuf> {
    forge_home_from(std::env::var_os(FORGE_HOME_ENV), platform_home())
}

/// [`forge_home()`] 的平台家目录来源——按编译模式二选一，两档共用同一个调用点，
/// 不需要在 `forge_home()` 内部写 `#[cfg]` 分支。
#[cfg(not(test))]
fn platform_home() -> Option<PathBuf> {
    dirs::home_dir()
}

#[cfg(test)]
fn platform_home() -> Option<PathBuf> {
    Some(test_process_home_fallback())
}

/// 🔴 **结构性隔离**：`cargo test --lib` 里没有显式设置 `FORGE_HOME` 时，[`forge_home()`]
/// 一律回落到【这个进程私有的临时目录】，不再回落到真实用户家目录。
///
/// 为什么放在这里而不是要求每条测试各自设 `FORGE_HOME`（或改 `$HOME`）：
/// - `cfg(test)` 对整个 crate 生效——`cargo test --lib` 用 `--cfg test` 编译整个库，
///   所以这条回退对**本 crate 现在和未来的每一条单元测试**都自动生效，不依赖写新测试的人
///   记得隔离（CLAUDE.md §㊽ 的第 3 档：让这类错误在结构上犯不出来，而不是指望大家记得）。
/// - **不能用环境变量**：`std::env::set_var(FORGE_HOME_ENV, …)` 是进程级的，`cargo test`
///   默认多线程并行跑同一个二进制里的测试，谁改了它、别的正在跑的线程立刻看见——这正是
///   `cli/run.rs`（W4 回归锁那条用例的注释）与 `cli/jobs.rs`（`execute` 拆分那条注释）
///   两处明确拒绝的做法，原文都写着"并行跑测试时是真实的 race，不是理论风险"。
/// - **用 `OnceLock` 而不是每次调用现算一个新目录**：保证同一个测试进程里 `forge_home()`
///   反复调用**返回同一个路径**——这本来就是它在生产里的语义（家目录不会在一次运行期间
///   变化），否则一个测试里先 `save()` 后 `load()` 会落进两个不同的临时目录，`load()`
///   读不到自己刚写的文件，产生一个新的、更隐蔽的假失败。
///
/// ⚠️ **这条回退只覆盖 `cargo test --lib`（本 crate 内联的 `mod tests`）**。`tests/*.rs`
/// 下的集成测试各自编译成独立的、**不带 `cfg(test)`** 的二进制（它们链接的是正常构建、
/// 未加 `--cfg test` 的库），所以仍然必须自己隔离——它们本来也没有"多个测试线程共享同一份
/// 环境变量"的 race 风险，因为集成测试之间不共享进程；已有的两套做法
/// （`tests/daemon_auto_spawn.rs` 的 `set_fake_home` 改 `FORGE_HOME`/`HOME`、
/// `tests/machine_output.rs` 的 `forge_cmd` 只给**子进程**设 `HOME`）继续有效，不受这里影响。
#[cfg(test)]
fn test_process_home_fallback() -> PathBuf {
    static FALLBACK: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    FALLBACK
        .get_or_init(|| {
            let dir = std::env::temp_dir()
                .join(format!("forge-client-lib-test-home-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("创建单测私有家目录失败");
            dir
        })
        .clone()
}

/// `forge_home()` 的**纯函数**形态：覆盖值与平台家目录都由调用方给，本函数不读进程环境。
///
/// 拆出来的理由是可测性，不是分层美感：直接读环境变量的写法要测"覆盖优先 / 空值忽略 /
/// 两者都没有时报错"这三条，就必须在**共享的 `cargo test` 进程**里改进程级环境变量，而
/// 同一个进程里别的用例随时可能在读它——那是必然打架的写法。
fn forge_home_from(
    override_home: Option<std::ffi::OsString>,
    platform_home: Option<PathBuf>,
) -> Result<PathBuf> {
    // 空串按"没设"处理：`FORGE_HOME=` 在 shell 里是常见的"清空一个变量"写法，把它当成
    // "家目录就是当前目录"会让所有状态悄悄落到工作目录里，那是比报错坏得多的结果。
    if let Some(dir) = override_home.filter(|dir| !dir.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    platform_home
        .map(|home| home.join(".forge"))
        .context("无法确定用户主目录（平台家目录查询失败；可用 FORGE_HOME 指定）")
}

/// D 档 T15（13-03 §4.2）：`~/.forge/endpoint-secret.key`——Endpoint 私钥的固定路径。跟
/// `forge_home` 一样只算路径、不做磁盘 IO；是否存在由 `network::identity` 按语义决定。
pub fn endpoint_secret_path() -> Result<PathBuf> {
    Ok(forge_home()?.join("endpoint-secret.key"))
}

/// `~/.forge/config.toml`——机器级运行时偏好（daemon/proxy/sync/network）。
///
/// 【决策 E，docs/design/16 §4.3】曾经的 `manager_url` 字段已**整体删除**（搬进项目配置
/// 并必填）——manager 地址是接入信息，跟 project token 一样属于"clone 即得"的那一类，
/// 放机器侧是唯一放错位置的配置项。存量机器配置里残留的该行会被 serde 静默忽略（本结构
/// 不加 `deny_unknown_fields`）：不炸、也不再被读，无需人工清理。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct GlobalConfig {
    #[serde(default)]
    pub daemon: DaemonConfig,
    #[serde(default)]
    pub proxy: ProxyConfig,
    #[serde(default)]
    pub sync: SyncDefaults,
    /// D 档 T15（13-03 §4.1）：Iroh 数据面网络配置。`mode` 控制 client↔runner 数据面走
    /// HTTP（现状）还是 Iroh；`session_idle_secs`/`connect_timeout_secs`/
    /// `capability_refresh_margin_secs` 是 T18（session）消费的参数，本任务只声明不消费。
    #[serde(default)]
    pub network: NetworkConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DaemonConfig {
    #[serde(default = "default_true")]
    pub auto_spawn: bool,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self { auto_spawn: true }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProxyConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_proxy_port")]
    pub port: u16,
    #[serde(default = "default_true")]
    pub require_auth: bool,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            port: default_proxy_port(),
            require_auth: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SyncDefaults {
    #[serde(default = "default_full_sync_threshold")]
    pub full_sync_threshold: f64,
    #[serde(default = "default_compression")]
    pub compression: String,
}

impl Default for SyncDefaults {
    fn default() -> Self {
        Self {
            full_sync_threshold: default_full_sync_threshold(),
            compression: default_compression(),
        }
    }
}

fn default_true() -> bool {
    true
}
fn default_proxy_port() -> u16 {
    7997
}
fn default_full_sync_threshold() -> f64 {
    0.4
}
fn default_compression() -> String {
    "zstd".to_string()
}

/// D 档 T15（13-03 §4.1）：Iroh 数据面网络模式。
///
/// 【2026-08-25 默认值改动，用户拍板】默认从 `PreferIroh` 改成 `IrohOnly`——不是撤销
/// `PreferIroh` 这个模式，它完整保留、行为不变，仍然是可以显式选用的、对能直连 runner
/// 的机器真实有效的自愈手段（`select.rs` 一个字节没动）。改的只是"没写 `[network] mode`
/// 时落到哪一个"。
///
/// **为什么改**：`PreferIroh` 的 HTTP 回退是"单次尝试、单次失败即回退"，不是持续降级——
/// 一次 relay 抖动/超时/capability 瞬时错误，正常情况下会被静默吸收（这次 job/sync 走
/// HTTP，下一次照常重新尝试 Iroh）。但回退目标是 runner 自己上报的 `http_url`，真机实测
/// 它**只对建了对应 SSH 隧道的那台 client 可达**（见 `docs/testing/09-fast-follow-待办.md`
/// §㉖）——对大多数机器，这条兜底从一开始就接不住，"不回退"和"回退了也连不上"实际效果
/// 一样，区别只是前者报错更快更直接（`IrohOnly` 失败直接报错，不像 `PreferIroh` 那样先
/// 尝试一次注定失败的 HTTP 连接再报错）。`IrohOnly` 不静默回退这个设计初衷本来就是"避免
/// 掩盖部署问题"，默认这个模式让这条原则覆盖到默认路径，不只是显式选用它的人。
///
/// **接受的代价**：改了之后，网络瞬时抖动不再被静默吸收，会变成用户可见的单次失败，需要
/// 重新发起。接受这条的依据是两台生产 client（dev-mac-mini、Mac mini M4）**已经在
/// 显式 `iroh-only` 配置下稳定运行了一整天，没有观察到因为抖动导致的失败**——这是"没观察到
/// 问题"，不是"证明了不会发生"。
///
/// ~~⚠️ **反悔条件**：如果开始出现"构建偶发失败、换个时间重试就好"这类现象，把 `#[default]`
/// 挪回 `PreferIroh` 即可，一行回滚，不用从头排查网络。~~
///
/// 🔴 **2026-09-01 更正（方案 A，用户拍板）：上面划掉的"一行回滚"那条路已经不通了，别照做。**
/// `PreferIroh` 对 **workspace 同步** 的 HTTP 回退已被禁用（`network/select.rs::select_workspace_transport`），
/// 现在它在 Iroh 失败时**报错而不是回退**——对同步这一段，`PreferIroh` 与 `IrohOnly` 行为等价，
/// 只多一条"回退已禁用"的说明。**为什么**（完整版见 `select.rs` 的 `HttpWorkspaceSyncTestOverride`
/// 文档与 `docs/testing/21` §九 #1 / 附录 A）：runner HTTP 同步端点不带 workspaceTag，文件被同步到
/// project 名 shard，而构建跑在 `wst_` shard ⇒ 纯 http-only 时在空目录上构建，先 Iroh 再 HTTP 时
/// **在上一次 Iroh 同步的陈旧内容上构建并报成功**——而"回滚到 PreferIroh"恰恰发生在 Iroh 已经
/// 出问题、人正在排查的时刻，这个逃生舱从来没有真正工作过。
/// **控制面（manager）与 job 级日志/产物拉取（`select_transport`）仍照常走 HTTP，`forge pull` 在
/// `http-only` 下不受影响**——废弃的只是"往 runner workspace 写文件"这一条 HTTP 数据面。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum NetworkMode {
    /// 🔴 **对 workspace 同步已废弃并禁用（2026-09-01，方案 A）**：`forge <cmd>` / `forge attach`
    /// 走到同步这一步会直接报错（文案自解释，含下一步动作）。仍可用于 job 级只读操作
    /// （`forge pull`、日志），因为那些按 job id 寻址、不涉及 shard。控制面一直是 HTTP，不受此影响。
    HttpOnly,
    /// 🔴 **对 workspace 同步已废弃**：Iroh 失败时**不再回退 HTTP**，而是报错（带 Iroh 失败原因）。
    /// 对同步这一段它现在等价于 `IrohOnly`；job 级操作仍保留"失败回退 HTTP"的旧行为。
    PreferIroh,
    /// 默认值（2026-08-25 起）：Iroh 连不上直接报错、不降级——"构建失败，请修 Iroh"远好过
    /// "构建成功但产物是旧的"。
    #[default]
    IrohOnly,
}

/// D 档 T15（13-03 §4.1）：Iroh 数据面网络配置。除 `mode` 外都是 T18（session）消费的参数。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NetworkConfig {
    #[serde(default)]
    pub mode: NetworkMode,
    /// D 档 T20：强制 relay-only（禁用 direct 打洞）。relay-only 测试场景用——Endpoint 构建时
    /// `clear_ip_transports()`，只走 relay，避免 Docker 同 bridge 直连导致假绿（13-06 §4.1）。
    #[serde(default)]
    pub force_relay: bool,
    #[serde(default = "default_session_idle_secs")]
    pub session_idle_secs: u64,
    #[serde(default = "default_connect_timeout_secs")]
    pub connect_timeout_secs: u64,
    #[serde(default = "default_capability_refresh_margin_secs")]
    pub capability_refresh_margin_secs: u64,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            mode: NetworkMode::default(),
            force_relay: false,
            session_idle_secs: default_session_idle_secs(),
            connect_timeout_secs: default_connect_timeout_secs(),
            capability_refresh_margin_secs: default_capability_refresh_margin_secs(),
        }
    }
}

fn default_session_idle_secs() -> u64 {
    300
}
fn default_connect_timeout_secs() -> u64 {
    10
}
fn default_capability_refresh_margin_secs() -> u64 {
    60
}

impl GlobalConfig {
    /// 文件不存在 → 全默认值，不是错误——全新机器（零状态，docs/design/16 的目标形态）
    /// 就是这个状态，不该在这里就报错。
    pub fn load() -> Result<Self> {
        let path = forge_home()?.join(CONFIG_FILE);
        Self::load_from(&path)
    }

    fn load_from(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(raw) => {
                toml::from_str(&raw).with_context(|| format!("解析 {} 失败", path.display()))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err).with_context(|| format!("读取 {} 失败", path.display())),
        }
    }

    /// `config.toml` 允许用户手改，不含凭据——不需要 0600（docs「可截图贴给别人看」暗示的
    /// 就是普通文件权限）。原子写用 `crate::fs_atomic::write`（2026-09-09 从"确定性 tmp
    /// 路径"改过来——虽然并发 `forge config` 写入比并发 `forge run` 罕见得多，但跟
    /// `state.rs`/`pull/outbox.rs` 是同一个错误形态，一起修，见 `fs_atomic` 模块文件头）。
    pub fn save(&self) -> Result<()> {
        let path = forge_home()?.join(CONFIG_FILE);
        let raw = toml::to_string_pretty(self).context("序列化 config.toml 失败")?;
        crate::fs_atomic::write(&path, raw.as_bytes())
            .with_context(|| format!("落盘 {} 失败", path.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "forge-client-test-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn global_config_missing_file_returns_defaults() {
        let dir = temp_dir("global-missing");
        let cfg = GlobalConfig::load_from(&dir.join("does-not-exist.toml")).unwrap();
        assert_eq!(cfg, GlobalConfig::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 【T3 第三格，docs/design/16 §5.3】决策 E：`manager_url` 字段已从 GlobalConfig 删除，
    /// 存量机器配置里残留的该行必须仍可解析（serde 静默忽略，不炸也不再被读）——
    /// "存量机器不炸"是这条迁移唯一的兼容要求（新前提下不长期共存，只需扛过切换瞬间）。
    #[test]
    fn global_config_tolerates_residual_manager_url_line_after_decision_e() {
        let dir = temp_dir("global-residual-manager-url");
        let path = dir.join(CONFIG_FILE);
        std::fs::write(&path, "manager_url = \"https://old-manager.example.com\"\n").unwrap();
        let cfg = GlobalConfig::load_from(&path).unwrap();
        // 解析成功 + 其余字段落默认——残留行被忽略（字段已不存在，无从"被读"）。
        assert_eq!(cfg, GlobalConfig::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn global_config_partial_toml_fills_in_defaults_for_the_rest() {
        let dir = temp_dir("global-partial");
        let path = dir.join(CONFIG_FILE);
        // 只写 proxy 端口，其余字段全部依赖 #[serde(default)]——这条测试证明"部分配置"
        // 不会因为缺字段而整体解析失败。
        std::fs::write(&path, "[proxy]\nport = 7998\n").unwrap();
        let cfg = GlobalConfig::load_from(&path).unwrap();
        assert_eq!(cfg.proxy.port, 7998);
        assert!(cfg.daemon.auto_spawn, "没写的字段应该落到默认值");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `FORGE_HOME` 真的比平台家目录优先——这是 `tests/daemon_auto_spawn.rs` 能在 Windows
    /// 上隔离 `~/.forge` 的**唯一**依据（那边改 `USERPROFILE` 是无效的，见 `forge_home` 的
    /// 文档注释）。变异验证：把 `forge_home_from` 里的覆盖分支删掉，这条变红。
    #[test]
    fn forge_home_prefers_the_override_over_the_platform_home() {
        let resolved = forge_home_from(
            Some(std::ffi::OsString::from("/tmp/forge-home-override")),
            Some(PathBuf::from("/home/someone")),
        )
        .expect("有覆盖值时不该报错");
        assert_eq!(resolved, PathBuf::from("/tmp/forge-home-override"));
    }

    /// 覆盖值**原样使用**，不额外拼 `.forge`（覆盖的是 `~/.forge` 这个目录本身，不是家目录）
    /// ——拼上去会让"测试把家指到临时目录"变成"指到临时目录下的 .forge"，而调用方按
    /// `forge_home()` 的语义（已经是 forge 的目录）理解时两边对不上。
    #[test]
    fn forge_home_override_is_used_verbatim() {
        let resolved = forge_home_from(Some(std::ffi::OsString::from("relative-dir")), None)
            .expect("有覆盖值时不该报错");
        assert_eq!(
            resolved,
            PathBuf::from("relative-dir"),
            "覆盖值必须逐字使用，不在后面追加 .forge"
        );
    }

    /// 空值按"没设"处理，退回平台家目录——`FORGE_HOME=` 在脚本里是常见的清空写法，
    /// 把它当成"家目录就是当前目录"会让状态静默落到工作目录里。
    #[test]
    fn forge_home_ignores_an_empty_override_and_falls_back_to_the_platform_home() {
        let resolved = forge_home_from(
            Some(std::ffi::OsString::new()),
            Some(PathBuf::from("/home/someone")),
        )
        .expect("空覆盖值时退回平台家目录");
        assert_eq!(resolved, PathBuf::from("/home/someone/.forge"));
    }

    /// 没有覆盖值、平台家目录也拿不到时如实报错（不是猜一个路径出来）。
    #[test]
    fn forge_home_errors_when_neither_source_is_available() {
        let err = forge_home_from(None, None).expect_err("两个来源都没有时必须报错");
        assert!(
            format!("{err:#}").contains("FORGE_HOME"),
            "错误文案要告诉用户还有覆盖点可用: {err:#}"
        );
    }

    /// 🔴 **测试隔离回归锁**：没有设置 `FORGE_HOME` 时，`forge_home()` 在 `cargo test --lib`
    /// 里绝不能等于真实平台家目录（`dirs::home_dir().join(".forge")`）——这条正是
    /// `test_process_home_fallback` 存在的意义。
    ///
    /// **变异验证（人工做过，未留在 CI 里）**：把 `platform_home()` 的 `#[cfg(test)]` 分支
    /// 删掉（等价于把两个分支都改成 `dirs::home_dir()`），这条测试会在开发机上红
    /// （除非真实家目录恰好不存在，那种环境下 `dirs::home_dir()` 本身就会返回 `None`，
    /// 这条测试的断言会因为右边 `None` 而直接判定"不相等"——但那不是我们要的判别力，
    /// 只是恰好没有撞上；因此这条不能单独当"唯一防线"，见下面 `forge_home_path_is_stable_
    /// across_repeated_calls_within_one_test_process` 那条补的第二重）。
    #[test]
    fn forge_home_never_resolves_to_the_real_platform_home_in_lib_tests() {
        assert!(
            std::env::var_os(FORGE_HOME_ENV).is_none(),
            "本条要验的是【没设覆盖时】的回退分支——如果这台机器的测试环境意外设了 FORGE_HOME，\
             这条断言本身就失去判别力，必须先如实报出来而不是让它悄悄通过"
        );
        let resolved = forge_home().expect("cfg(test) 下的回退分支不该报错");
        if let Some(real_home) = dirs::home_dir() {
            assert_ne!(
                resolved,
                real_home.join(".forge"),
                "forge_home() 在单测里解析到了真实用户家目录——test_process_home_fallback \
                 这条结构性隔离失效了，本次测试若真的跑到落盘逻辑会写进用户真实的 ~/.forge"
            );
        }
        // 正对照：它必须落在系统临时目录下，而不是又意外指到了别的什么地方。
        assert!(
            resolved.starts_with(std::env::temp_dir()),
            "回退路径应落在系统临时目录下，实际: {}",
            resolved.display()
        );
    }

    /// 同一个测试进程里，`forge_home()` 反复调用必须返回**同一个路径**（`OnceLock` 的
    /// 存在意义）——否则 `save()` 与紧接着的 `load()` 会落进两个不同的临时目录，产生一个
    /// "刚写的东西读不到"的假失败，且这个假失败长得完全像"某处逻辑漏写了持久化"。
    #[test]
    fn forge_home_path_is_stable_across_repeated_calls_within_one_test_process() {
        let first = forge_home().expect("第一次调用不该报错");
        let second = forge_home().expect("第二次调用不该报错");
        assert_eq!(first, second, "同一个测试进程里 forge_home() 的回退路径必须稳定");
    }
}
