//! 工程配置：`.forge/config.toml`（docs/client/01「工程配置」完整 schema）。跟全局配置的关键
//! 区别：全局配置不进 git（`~/.forge/config.toml`），工程配置进 git——决策 D 起工程配置**含
//! `token`（project token）**，提交进仓库（「有仓库读权限 = 有构建权限」是用户已知悉接受的取舍）。

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

/// Forge 客户端运行期状态的强制同步规则。根级 `.forge/config.toml` 是工程控制文件，保留
/// 现有“可同步”的契约；但 outputs/logs/artifact-cache 等**子目录**都是 client 自己生成的
/// 运行期数据，不应成为 runner 构建输入。`.forge/*/**` 是结构性默认拒绝：未来新增的
/// `.forge/<runtime-dir>/...` 同样默认不传，新增者必须显式改变该边界才可能放行。
///
/// 已知的根级 cache 文件也显式排除；不把每次遗漏的目录都当成“再加一个名字”的唯一防线。
/// 不能把这组规则只塞进 `build_exclude_globset()`：它还必须写回 `ProjectConfig.sync.exclude`，
/// 作为 rules hash、manager build config 与 runner workspace-init 的共同输入，否则本地不传、
/// runner 却仍以为这些路径合法，三处真相会分叉。
pub const MANDATORY_SYNC_EXCLUDES: &[&str] = &[
    ".xcode.env.local",
    ".forge/outputs",
    ".forge/outputs/**",
    ".forge/logs",
    ".forge/logs/**",
    ".forge/artifact-cache",
    ".forge/artifact-cache/**",
    ".forge/range-probe-cache.json",
    ".forge/*/**",
];

/// 将内置的、不可由工程 TOML 覆盖的同步排除规则幂等写入有效规则列表。
pub fn append_mandatory_sync_excludes(exclude: &mut Vec<String>) {
    for pattern in MANDATORY_SYNC_EXCLUDES {
        if !exclude.iter().any(|existing| existing == pattern) {
            exclude.push((*pattern).to_owned());
        }
    }
}

/// 工程配置中 `[plugins.<name>]` 的四个宿主保留键（docs/design/48 §4.2.1）。
/// 它们绝不进入插件 `options`，在变体级 `[tasks.<t>.variants.<v>.plugins.<name>]` 中也禁止覆盖。
pub const PLUGIN_RESERVED_KEYS: &[&str] = &["enabled", "version", "source", "command"];

/// 顶层 `min_forge_version` 的轻量化预提取结构（不加 `deny_unknown_fields`）。
/// 必须在全量 `toml::from_str::<ProjectConfig>` 之前执行，防止子表 `deny_unknown_fields`
/// 抢先报 `unknown field` 掩盖真实的版本过低提示（docs/design/48 §2.3）。
#[derive(Debug, Deserialize)]
struct ProjectConfigVersionHeader {
    #[serde(default)]
    min_forge_version: Option<String>,
}

/// 将最低版本要求字符串规范化为严格 `X.Y.Z`（允许前导 `v`）。
fn normalize_required_version(raw: &str, field_name: &str) -> Result<String> {
    match crate::cli::update::normalize_version(raw) {
        crate::cli::update::LocalVersion::Release(ver) => Ok(ver),
        crate::cli::update::LocalVersion::Dev(_) => bail!(
            "{field_name} `{raw}` 不合法：必须为三段版本号 X.Y.Z（允许前导 v）"
        ),
    }
}

/// 将本机 `FORGE_VERSION` 规范化为可比对的 `X.Y.Z` 基线。
fn resolve_current_version_for_gate(current_raw: &str, requirement_desc: &str) -> Result<String> {
    match crate::cli::update::normalize_version(current_raw) {
        crate::cli::update::LocalVersion::Release(ver) => Ok(ver),
        crate::cli::update::LocalVersion::Dev(raw) => {
            crate::cli::update::dev_base_version(&raw).ok_or_else(|| {
                anyhow!(
                    "当前 forge 为开发版本 `{raw}`，无法提取 X.Y.Z 基线以满足 {requirement_desc}；请运行 `forge update` 升级后重试"
                )
            })
        }
    }
}

/// 第一道/第二道版本门禁的类型化错误：允许所有 CLI 入口（包括 `forge pull` 等原本
/// 将 `discover` 失败走 `?` 冒泡的命令）精确识别版本不足并以 `ExitCode::Usage(2)` 退出。
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct VersionGateError(pub String);

/// 第一道版本门禁：核对 `.forge/config.toml` 顶层 `min_forge_version` 与本机 `FORGE_VERSION`（docs/design/48 §2.3）。
pub fn check_project_min_forge_version(min_raw: &str, current_raw: &str) -> Result<()> {
    let min_ver = normalize_required_version(min_raw, "min_forge_version")
        .map_err(|e| anyhow!(VersionGateError(e.to_string())))?;
    let cur_ver = resolve_current_version_for_gate(
        current_raw,
        &format!("工程 .forge/config.toml 要求的最低版本 >= {min_ver}"),
    )
    .map_err(|e| anyhow!(VersionGateError(e.to_string())))?;
    if matches!(
        crate::cli::update::compare_release(&cur_ver, &min_ver),
        Some(std::cmp::Ordering::Less)
    ) {
        return Err(anyhow!(VersionGateError(format!(
            "当前 forge 版本为 {cur_ver}，工程 .forge/config.toml 要求最低版本 >= {min_ver}；请运行 `forge update` 升级后重试"
        ))));
    }
    Ok(())
}

/// 第二道版本门禁（供 Phase 2 FPP v2 manifest 校验复用）：核对插件 `manifest.minClientVersion` 与本机 `FORGE_VERSION`。
pub fn check_plugin_min_client_version(
    plugin_name: &str,
    plugin_version: &str,
    min_raw: &str,
    current_raw: &str,
) -> Result<()> {
    let min_ver = normalize_required_version(min_raw, "manifest.minClientVersion")
        .map_err(|e| anyhow!(VersionGateError(e.to_string())))?;
    let cur_ver = resolve_current_version_for_gate(
        current_raw,
        &format!("插件 {plugin_name}@{plugin_version} 要求的 forge >= {min_ver}"),
    )
    .map_err(|e| anyhow!(VersionGateError(e.to_string())))?;
    if matches!(
        crate::cli::update::compare_release(&cur_ver, &min_ver),
        Some(std::cmp::Ordering::Less)
    ) {
        return Err(anyhow!(VersionGateError(format!(
            "插件 {plugin_name}@{plugin_version} 要求 forge >= {min_ver}（当前为 {cur_ver}）；请运行 `forge update` 升级后重试"
        ))));
    }
    Ok(())
}

const UNKNOWN_FIELD_UPGRADE_HINT: &str =
    "提示：若该字段来自较新分支或最新配置规范，可能是本机 forge 版本落后，请先运行 `forge --version` 确认或执行 `forge update` 升级。";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProjectConfig {
    /// 工程要求的最低 forge CLI 版本（`X.Y.Z`，允许前导 `v`；docs/design/48 §2.3）。
    /// 不参与 `compute_rules_hash`，不触发远端 workspace 重建。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_forge_version: Option<String>,
    /// manager 侧的 project 键。无配置文件时取目录名（docs「内置 gradle 约定」）。
    pub name: String,
    /// 决策 E（docs/design/16 §4.3）：manager 地址随工程走、**直接必填、无全局回退**——
    /// 「clone 到手的项目 = 全部接入能力」的唯一来源。`Option` 是解析层的诚实表达（文件里
    /// 可以没写），消费时走 [`Self::require_manager_url`]/[`resolve_manager_url`]——缺失是
    /// 响亮的报错，不是回退到 `~/.forge/config.toml`（全局那个字段已删；回退的形态风险
    /// 是"项目缺字段 + 全局指向别的 manager → 静默打错 manager"，报错形态还是误导性的
    /// "token 无效"，方案 R-9 已消解）。
    #[serde(default)]
    pub manager_url: Option<String>,
    /// 决策 D：project token 提交进仓库——clone 即拿 token、register 前置成立（无鸡生蛋）。
    /// `Option` 是给「尚未接入 forge 的工程」留的合法缺省；鉴权时读不到会报错指路。
    #[serde(default)]
    pub token: Option<String>,
    /// 【内部标记，不序列化】这份配置是否来自「零配置 gradle 约定」路径（没有
    /// `.forge/config.toml`、只有 gradlew）——只影响 `require_manager_url` 的报错文案
    /// （零配置路径报"请创建 .forge/config.toml"，有配置文件的路径报"把 manager_url
    /// 写进 .forge/config.toml 并提交"），不影响任何行为分支。
    #[serde(skip)]
    pub zero_config: bool,
    #[serde(default)]
    pub images: HashMap<String, ImageSource>,
    #[serde(default)]
    pub sync: ProjectSyncConfig,
    #[serde(default)]
    pub cache: Vec<CacheMount>,
    #[serde(default)]
    pub run: RunConfig,
    #[serde(default)]
    pub relay: RelayConfig,
    /// docs/design/26 阶段 1（①，2026-09-06）：这个工程要求在具备哪些 tag 的 runner 上跑——
    /// 一个**调度维度**的属性，跟 `relay`（网络拓扑维度）同一层级、同一个理由跟着工程走：
    /// 六条设计准则 #2「工程侧的改动不能要求有人上构建机」+ #3「tag 表示归谁用，不表示
    /// 能干什么」——client 只管把这里写的 tags 原样带上提交给 manager，不在本地对 tag
    /// 名字做任何"这个 tag 是否合理/这台机器是否真的具备"的判断，那是 manager 与配机器
    /// 的人之间的事。团队约定：**这是主要来源，不是每次构建手动敲一遍的东西**——
    /// `forge run --tag <TAG>`（可重复）只作为临时覆盖存在（见 `RunArgs::tags`），覆盖是
    /// 整体替换，不是追加，跟 `--artifact` 对 `run.artifacts` 的覆盖语义一致（§67 同构）。
    #[serde(default)]
    pub tags: Vec<String>,
    /// 具名调用配置；未声明时不改变原有动态 run 语义。
    #[serde(default, deserialize_with = "deserialize_tasks", skip_serializing_if = "HashMap::is_empty")]
    pub tasks: HashMap<String, TaskConfig>,
    /// 工程级客户端前置钩子（顶层 `[[hooks]]`，不在任何 `[tasks.*]` 内）——与
    /// `TaskConfig.hooks`（挂在具名 task 上的四槽机制）是两条独立通道：这里的钩子对
    /// **整个工程**生效，`forge run` 提交任何 job（Android v1、iOS native，client 不
    /// 区分——manager 才知道）之前都会执行一次，不需要先选中某个具名 task。
    ///
    /// 起源：一次真实事故——本地 git 仓库被另一个工作树的操作写坏（`.git/shallow` 被
    /// 误写入），forge 静默退化成全量 tar 同步（该工程 exclude 了 `.git`），runner 上
    /// 因此没有 git 元数据，`gradle` 调 `git rev-list` 报错——用户看到的报错离真实原因
    /// 隔了四层。forge 本身**不内置"这个工程需不需要 git"这类知识**（不同工程需求不同，
    /// 而且往往都 exclude 了 `.git`，配置里看不出来）；改为让工程自己声明一个前置检查
    /// 脚本，非零就在本地拦下，把原因原样交给用户，而不是让它在 runner 上以一个更晚、
    /// 更难看懂的形态爆出来。
    ///
    /// 本期**只接受唯一槽位** `on="client"` `phase="before"`——多一种组合就是多一份"这个
    /// 槽到底谁在管"的歧义，且当前只有一个消费场景（`forge run` 提交前的一次性预检）；
    /// 其它组合在**解析期**（`deserialize_project_hooks`）就明确拒绝，不会静默忽略。
    ///
    /// 🔴 旧版 client（本字段引入之前的版本）解析这份配置时**不会报错**——`ProjectConfig`
    /// 顶层没有 `#[serde(deny_unknown_fields)]`（跟 `[relay]` 那种子表不同，见该类型旁的
    /// 说明），未知的顶层字段会被 serde 默认静默丢弃。⇒ 旧 client 遇到这份配置会**静默
    /// 不执行这个钩子**，不是报错——工程侧接入时如果依赖旧 client 也要跑这个钩子，必须
    /// 先确认接入方已升级到支持这个字段的版本，forge 本身不会提示"你的 client 太旧了"。
    #[serde(default, deserialize_with = "deserialize_project_hooks", skip_serializing_if = "Vec::is_empty")]
    pub hooks: Vec<HookSpec>,
    /// 工程按需插件配置（docs/design/47 §4.1）：如 `[plugins.git]`。
    /// 旧配置无 `[plugins]` 段时默认为空 `BTreeMap`（100% 兼容），且不参与 `compute_rules_hash` 计算。
    #[serde(default, deserialize_with = "deserialize_plugins", skip_serializing_if = "BTreeMap::is_empty")]
    pub plugins: BTreeMap<String, PluginConfigEntry>,
    /// 同步引擎选择策略（`.forge/config.toml` 顶层可选字段 `sync_engine`，不进 `rules_hash`）。
    /// 加在顶层而非带 `deny_unknown_fields` 的 `[sync]` 表，保持对旧客户端 100% 向后兼容。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_engine: Option<SyncEngineMode>,
}

impl ProjectConfig {
    /// 决策 D 的 project token：读 `.forge/config.toml` 里的 `token`。缺省（工程还没接入 forge）
    /// 时给明确报错指路——不静默拿一个占位值。
    pub fn token(&self) -> Result<&str> {
        self.token
            .as_deref()
            .ok_or_else(|| anyhow!("工程 `.forge/config.toml` 缺 `token`（project token）——请从管理页复制并写进 .forge/config.toml 提交"))
    }

    /// 决策 E：manager 地址**项目侧唯一来源、直接必填**（docs/design/16 §4.3，用户拍板
    /// 「开发阶段不考虑兼容性」——不回退全局、不给默认值）。缺失/空白时立即报错，文案按
    /// 配置来源分流：零配置 gradle 约定的工程提示创建配置文件，有配置文件的工程提示补字段
    /// 并提交（manager_url 属于接入信息，进 git 才有"clone 即得"）。
    pub fn require_manager_url(&self) -> Result<&str> {
        match self.manager_url.as_deref() {
            Some(url) if !url.trim().is_empty() => Ok(url),
            _ => Err(self.manager_url_missing_error()),
        }
    }

    /// [`Self::require_manager_url`] 的报错文案构造——按配置来源分流（zero_config 标记的
    /// 用途只有这一处，见字段注释）。
    fn manager_url_missing_error(&self) -> anyhow::Error {
        if self.zero_config {
            anyhow!("零配置 gradle 约定不含 manager 地址——请创建 .forge/config.toml，写入 manager_url（以及 name/token）后提交")
        } else {
            anyhow!("工程 `.forge/config.toml` 缺 `manager_url`——请把 manager_url = \"https://<你的 manager 地址>\" 写进 .forge/config.toml 并提交")
        }
    }

    /// **project token + manager 地址这一对**——所有"拿 project token 直接打 manager"的命令都要
    /// 它们（`forge report`、`forge debug network`）。收成一个方法而不是在每个命令里各写一遍
    /// `token()?` + `resolve_manager_url()?`：那两行本身简单，但"这一对是一起用的"这件事写在
    /// 一个地方，将来接入信息多一个必填字段时只有一个改点（§67：同一动作的 N 个调用点，先让它们
    /// 形态一致）。两个字段各自缺失时的报错文案仍由 [`Self::token`]/[`Self::require_manager_url`]
    /// 给出，这里不吞不改。
    pub fn token_and_manager_url(&self) -> Result<(String, String)> {
        Ok((self.token()?.to_string(), resolve_manager_url(self)?.to_string()))
    }

    /// 工程级 `client.before` 钩子——本期唯一支持的槽位（见 [`Self::hooks`] 字段文档）。
    /// 没配置时 `None`：`forge run` 据此判断这次要不要在提交前跑这个钩子。
    pub fn client_before_hook(&self) -> Option<&HookSpec> {
        self.hooks.iter().find(|h| h.on == HookOn::Client && h.phase == HookPhase::Before)
    }
}

/// 所有命令解析 manager 地址的**唯一入口**（决策 E，docs/design/16 §M2：收敛 8 个调用点，
/// 不许任何调用方自己再读全局配置——全局的 `manager_url` 字段已整体删除）。就是
/// [`ProjectConfig::require_manager_url`] 的具名薄封装：让调用点读作"解析接入地址"而不是
/// "又一处字段校验"，也方便将来真的需要前处理（如 strip 尾部 `/`）时只有一个地方改。
pub fn resolve_manager_url(project: &ProjectConfig) -> Result<&str> {
    project.require_manager_url()
}

/// 构建流量中继（#36，`docs/design/11-构建流量中继.md`）——**工程级的网络拓扑属性**，
/// 不是单次构建的临时选择：某个工程的依赖只有开发机能连到（比如内网 Nexus 只对开发机
/// 网段开放），这件事跟着工程走、不随每次构建变化，理应放进随源码同步进版本控制的
/// `.forge/config.toml`，而不是要求每次 `forge <command>` 都记得手动加一个 flag。
///
/// ```toml
/// [relay]
/// enabled = true
/// ```
///
/// `role` 没有做成配置项——v1 只有 `client` 一个合法值（`manager/schema/entities.ts` 的
/// `ALLOWED_RELAY_ROLES`），提交请求时直接由 manager 侧的 schema 默认值补上
/// （`relayConfig.role.default('client')`），这里不必也不该重复声明一个目前只有一种
/// 取值的字段。
// 🔴 2026-09-06（reviewer 复核抓出的真实坑，qa 最小复现证实）：`deny_unknown_fields`——
// TOML 表的作用域直到下一个 `[table]` 头才结束，跟前后有没有空行无关。真实踩坑现场：
// 把 `tags = [...]` 误写在 `[relay]` 表**之后**（哪怕隔着空行），会被解析成
// `RelayConfig` 的一个未知字段，而不是顶层 `ProjectConfig.tags`——没有这个属性时，
// serde 默认**静默丢弃**未知字段，`cfg.tags` 悄悄变成空数组，不报任何错。
// 加在这个子结构体上才抓得住：`tags` 写错位置时，它就是 *这个* struct 的未知字段。
// 已扫过两份真实工程配置（acme_android/acme_iOS）只用已知字段，加了不会误伤。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct RelayConfig {
    #[serde(default)]
    pub enabled: bool,
}

/// design/04「三 source + 内容 hash tag」——`source` 字段做 tag，三个变体各自的字段跟
/// `source` 平铺在同一张 TOML 表里（`#[serde(tag = "source")]` 的内部标签形式，
/// 跟 docs 给的示例 `source = "dockerfile"` + `dockerfile = "..."` 同表出现完全对应）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "source", rename_all = "lowercase", deny_unknown_fields)]
pub enum ImageSource {
    Dockerfile {
        /// 相对工程根。
        dockerfile: String,
        /// build context 目录，默认 = dockerfile 所在目录——这里用 `Option`
        /// 而不是塞一个"从 dockerfile 路径推导"的默认值：那条推导逻辑属于"使用这份配置的
        /// 人"（D 块构建镜像 hash 时）该做的事，配置结构本身只忠实转述 TOML 里写了什么，
        /// 不在解析层悄悄填入派生值——避免"配置文件里没写，但内存里的值不是 None"这种
        /// 两处真相不一致的情况。
        #[serde(default)]
        context: Option<String>,
    },
    Archive {
        archive: String,
    },
    Registry {
        image: String,
    },
}

pub const DEFAULT_MAX_MATERIALIZED_BYTES: u64 = 8 * 1024 * 1024 * 1024;

fn default_max_materialized_bytes() -> u64 {
    DEFAULT_MAX_MATERIALIZED_BYTES
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProjectSyncConfig {
    #[serde(default = "default_exclude")]
    pub exclude: Vec<String>,
    /// 外部符号链接物化后允许纳入同步计划的逻辑普通文件总字节数；按逻辑位置累计，
    /// 不因多个位置指向同一源而扣除重复量。
    #[serde(
        default = "default_max_materialized_bytes",
        deserialize_with = "deserialize_byte_size",
        serialize_with = "serialize_byte_size"
    )]
    pub max_materialized_bytes: u64,
}

impl ProjectSyncConfig {
    /// 将内置规则写回此配置对象。生产入口必须在把规则 hash / workspace-init / manager config
    /// 发出去之前调用它；仅在 `build_exclude_globset()` 临时附加会造成客户端与 runner 的规则漂移。
    pub fn append_mandatory_excludes(&mut self) {
        append_mandatory_sync_excludes(&mut self.exclude);
    }

    /// `exclude: Vec<String>` → `globset::GlobSet`——这次是第三个真实调用点（此前
    /// `examples/phase1_slice.rs`/`examples/phase2_git_slice.rs` 各自手写过一遍同样的
    /// `GlobSetBuilder` 循环，阶段4接daemon的 `ensure-watch` 是第三处），第三次出现同一段
    /// 逻辑就不再各自抄一遍，提出来当共享代码——跟这个 session 里 `sync::reserve` 从
    /// `phase1_slice.rs` 里的一次性代码提炼成正式库函数是同一个理由。
    pub fn build_exclude_globset(&self) -> Result<globset::GlobSet> {
        let mut builder = globset::GlobSetBuilder::new();
        // 【内置强制排除，不依赖工程配置记得写】`.forge/` 根级控制文件保留既有同步契约；
        // 子目录中的 outputs（拉回产物）、logs（诊断日志）、artifact-cache（内容寻址产物
        // 叶子缓存）都由 client 自己生成。2026-09-08 实测后者即使 outputs/logs 已排除，仍会
        // 白传 578,439,680B。
        //
        // 旧写法只逐个列 outputs/logs；artifact-cache 在功能后来新增时自然漏掉。`.forge/*/**`
        // 让未来子目录默认排除，不能再靠“新增缓存时记得补列表”。根级 range-probe cache 则
        // 显式列出。`MANDATORY_SYNC_EXCLUDES` 必须同时写回有效 raw exclude，不能只是本地
        // GlobSet 的装饰。
        for pattern in MANDATORY_SYNC_EXCLUDES {
            builder.add(globset::Glob::new(pattern).expect("内置 exclude 模式必须合法"));
        }
        for pattern in &self.exclude {
            builder.add(globset::Glob::new(pattern).with_context(|| format!("非法的 exclude glob 模式: {pattern}"))?);
        }
        builder.build().context("构建 exclude GlobSet 失败")
    }
}

impl Default for ProjectSyncConfig {
    fn default() -> Self {
        Self {
            exclude: default_exclude(),
            max_materialized_bytes: default_max_materialized_bytes(),
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ByteSizeValue {
    String(String),
    Integer(u64),
}

fn parse_byte_size(value: &str) -> Result<u64, String> {
    let value = value.trim();
    let split_at = value
        .find(|ch: char| ch.is_ascii_alphabetic())
        .unwrap_or(value.len());
    let number = value[..split_at]
        .trim()
        .parse::<f64>()
        .map_err(|_| format!("无法解析字节大小: {value}"))?;
    if !number.is_finite() || number < 0.0 {
        return Err(format!("字节大小必须是有限非负数: {value}"));
    }
    let unit = value[split_at..].trim().to_ascii_lowercase();
    let multiplier = match unit.as_str() {
        "" | "b" => 1.0,
        "kib" => 1024.0,
        "mib" => 1024.0 * 1024.0,
        "gib" => 1024.0 * 1024.0 * 1024.0,
        _ => return Err(format!("不支持的字节大小单位: {unit}")),
    };
    let bytes = number * multiplier;
    if bytes > u64::MAX as f64 {
        return Err(format!("字节大小超出 u64 范围: {value}"));
    }
    Ok(bytes as u64)
}

fn deserialize_byte_size<'de, D>(deserializer: D) -> std::result::Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match ByteSizeValue::deserialize(deserializer)? {
        ByteSizeValue::String(value) => parse_byte_size(&value).map_err(serde::de::Error::custom),
        ByteSizeValue::Integer(value) => Ok(value),
    }
}

fn serialize_byte_size<S>(value: &u64, serializer: S) -> std::result::Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_str(&format!("{value}B"))
}

/// docs/client/01 给的默认值字面是 `[".git/", "**/build/", ".gradle/", ".kotlin/"]`——
/// **这四条按 globset 的真实语义直接抄下来是错的，已用 `globset` 实测验证**：
/// `Glob::new(".git/")` 只字面匹配路径恰好等于 `".git/"` 这一个字符串本身，`.git/HEAD`
/// `.git/objects/ab/cdef` 全部 `is_match` 返回 `false`（globset 的裸模式不做前缀/目录语义，
/// 没有 `*`/`**` 就是精确字符串匹配）——四条默认值原样抄过去，全量 tar 会把整个
/// `.git/`（degrade 到全量的 git 工程）、`.gradle/`、`.kotlin/` 目录内容原样打进 tar 上传，
/// 不会被过滤掉，静默失效、不报错，直到有人注意到上传的字节数不对。
///
/// 这里改成实测验证过、真正生效的写法：`.git`（worktree 指针文件本身，见
/// docs/client/03「worktree 指针解析」，它是文件不是目录，没有尾部内容可言）+ `.git/**`
/// （真实 `.git/` 目录内容）+ `.gradle/**`/`.kotlin/**`（顶层缓存目录内容——这两个跟
/// `.git` 一样只在工程根出现一次，不需要 `**/` 前缀）。`**/build/**` 保持文档原样：
/// 前缀 `**/` 是因为每个 Gradle 子模块都有自己的 `build/`（跟 `.git`/`.gradle`/`.kotlin`
/// 只在根目录出现一次不同），后缀 `**` 补的是同一个"裸模式不匹配目录内容"问题，
/// forge-runner 自己的测试（`crates/forge-runner/src/sync/full.rs::skips_excluded_paths_without_landing_them_on_disk`）
/// 用的就是这个 `"**/build/**"` 写法，不是巧合，是同一个 globset 语义逼出来的唯一正确形式。
///
/// 这处文档/代码不一致已经报给 team-lead，等待是否回改 docs/client/01 与 docs/runner/02
/// 里那两处示例默认值——这里先用实测正确的版本，不能因为文档没改就明知故犯地照抄一个
/// 已验证会导致 `.git`/`.gradle`/`.kotlin` 内容被完整打包上传的默认值。
fn default_exclude() -> Vec<String> {
    vec![
        ".git".to_string(),
        ".git/**".to_string(),
        "**/build/**".to_string(),
        ".gradle/**".to_string(),
        ".kotlin/**".to_string(),
        // `.xcode.env` 是版本控制中的工程配置，必须保留；只排 Xcode 生成、携带源机 Node
        // 绝对路径的 `.xcode.env.local`。run.rs 还会在有效规则写回点强制这一条，以覆盖
        // 项目自己的 `[sync].exclude` 覆盖默认值的形态。
        ".xcode.env.local".to_string(),
    ]
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CacheMount {
    /// runner 宿主 daemon 上的命名卷。
    pub volume: String,
    pub mount: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RunConfig {
    /// 引用 `images.*` 的某个 key，命令行 `--image` 可覆盖——**这是一个字符串键，不是内嵌
    /// 的镜像定义**，解析这份配置的人自己负责去 `images` 表里查，`ProjectConfig` 不在
    /// 加载时做这层解析（存在一个"key 在 images 表里查不到"的校验留给使用方，理由见下面
    /// `resolve_run_image` 的文档注释）。
    ///
    /// 🔴 2026-09-07 起 `Option<String>`，不再默认成字符串 `"build"`（docs/design/26
    /// backlog①）：这个字段以前无条件默认解析、解析不到就报错退出——即使是一个完全不用
    /// 容器的 host-only 工程也被逼着声明一个永远用不到的 `[images.build]`
    /// （违反准则5：系统不预设用户要构建什么）。`None`（TOML 里没写这一行）现在是"这个
    /// 工程没有显式指定要用哪个镜像"的诚实表达，`resolve_run_image` 据此决定是"这个
    /// 工程根本不用镜像"还是"退回旧的隐式约定试一下 build"，见该函数文档注释。
    #[serde(default)]
    pub image: Option<String>,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub network: String,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub artifacts: Vec<String>,
}

/// task 是独立调用配置，不隐式继承 `[run]` 的镜像、环境或产物规则。
/// 项目身份与 images 定义仍共用；命令选择/覆盖由后续 CLI 接线完成。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TaskConfig {
    /// 可选单层静态继承：引用同文件内另一个不含 `extends` 的 `[tasks.<base>]`（深度硬上限 = 1）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extends: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_script", skip_serializing_if = "Vec::is_empty")]
    pub script: Vec<Vec<String>>,
    #[serde(default)]
    pub image: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub artifacts: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub network: String,
    #[serde(default)]
    pub cache: Vec<CacheMount>,
    #[serde(default)]
    pub relay: RelayConfig,
    /// 工程声明的有序准备命令，每一步都是 argv，不拆词、不隐式解释 shell。
    /// 未声明或空列表保持无准备步骤；配置阶段先落地，执行接线由后续阶段完成。
    #[serde(default, deserialize_with = "deserialize_before_script", skip_serializing_if = "Vec::is_empty")]
    pub before_script: Vec<Vec<String>>,
    /// docs/design/28《Runner与Client统一钩子》：`on × phase` 四槽，`[[tasks.X.hooks]]`
    /// array-of-tables 显式声明。
    #[serde(default)]
    pub hooks: Vec<HookSpec>,
    /// 默认 `auto` 选路模式下的候选变体优先级列表；定义了 `variants` 时必须非空。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub default_variants: Vec<String>,
    /// 具名多后端/配置变体表（docs/design/48 §3.2.2）。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub variants: BTreeMap<String, TaskVariantConfig>,
}

/// 单个具名变体覆盖配置（`[tasks.<t>.variants.<v>]`，docs/design/48 §3.2.2）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TaskVariantConfig {
    /// 变体级单层静态继承：引用同 task 内另一不含 `extends` 的变体（深度硬上限 = 1）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extends: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_script", skip_serializing_if = "Vec::is_empty")]
    pub script: Vec<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub env: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cache: Vec<CacheMount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<RelayConfig>,
    #[serde(default, deserialize_with = "deserialize_before_script", skip_serializing_if = "Vec::is_empty")]
    pub before_script: Vec<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hooks: Vec<HookSpec>,
    /// 变体级插件 `options` 按 key 浅覆盖（`[tasks.<t>.variants.<v>.plugins.<name>]`）。
    /// 严禁覆盖宿主保留键 `enabled`/`version`/`source`/`command`。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub plugins: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
}

/// 两阶段反序列化阶段 1 的原始 task 表：用 `Option` 忠实区分标量/可选标量是否显式声明，
/// 避免子 task 未写 `relay`/`user`/`network` 时用默认值把父 task 显式声明的值洗掉。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTaskConfig {
    #[serde(default)]
    extends: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_script")]
    script: Vec<Vec<String>>,
    #[serde(default)]
    image: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    artifacts: Vec<String>,
    #[serde(default)]
    env: HashMap<String, String>,
    #[serde(default)]
    user: Option<String>,
    #[serde(default)]
    network: Option<String>,
    #[serde(default)]
    cache: Vec<CacheMount>,
    #[serde(default)]
    relay: Option<RelayConfig>,
    #[serde(default, deserialize_with = "deserialize_before_script")]
    before_script: Vec<Vec<String>>,
    #[serde(default)]
    hooks: Vec<HookSpec>,
    #[serde(default)]
    default_variants: Vec<String>,
    #[serde(default)]
    variants: BTreeMap<String, TaskVariantConfig>,
}

/// 钩子执行位置：docs/design/28 §二"同一机制，执行位置由工程选择"。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum HookOn {
    Client,
    Runner,
}

/// 钩子时点：before（主 script 之前）/ after（主 script 之后，产物已就绪时点因 `on` 而不同，
/// 见 28 号 §二 那张四行表，语义不在这个枚举里体现，由调用方在正确的时机触发正确的槽）。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum HookPhase {
    Before,
    After,
}

fn default_hook_timeout_secs() -> u32 {
    1800
}

/// 统一钩子规格（28 号 §二："HookSpec统一为 `{on, phase, script: argv[][], timeoutSecs}`"）。
/// `on`/`phase` 组合决定这份 spec 归属四槽中的哪一个；同一 task 内不允许重复声明同一组合
/// （见 [`validate_hooks`]）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HookSpec {
    pub on: HookOn,
    pub phase: HookPhase,
    #[serde(default, deserialize_with = "deserialize_optional_hook_script", skip_serializing_if = "Vec::is_empty")]
    pub script: Vec<Vec<String>>,
    /// FPP v2 `artifact.process` 插件钩子名（与 `script` 严格二选一互斥，仅允许 `client.after` 槽位）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    /// FPP v2 插件动作名（仅允许与 `plugin` 同用）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// 正整数，秒。覆盖该槽内全部步骤（28 号 §二："每槽timeout默认1800秒，须正整数，
    /// 覆盖该槽所有步骤"）——不是每步单独计时。
    ///
    /// `alias = "timeoutSecs"`：TOML 配置文件（`[[tasks.X.hooks]]`）沿用整个仓库既有的
    /// snake_case 惯例，写 `timeout_secs`；但 `--hook`/`--append-hook` 这两个 CLI 覆盖走的
    /// 是 JSON，JSON 面（跟 context.json、dry-run 预览一样）用 camelCase，28 号 §二原文
    /// 描述这个类型时写的正是 `timeoutSecs`。两边共用同一个 Rust 类型（不发明第二个形状
    /// 相同的类型只为了改大小写，见 §67），用 `alias` 让反序列化同时接受两种拼法，
    /// 不改变 TOML 侧的既有字段名（也不影响序列化——`Serialize` 仍然只产出 `timeout_secs`，
    /// `alias` 只作用于反序列化）。
    #[serde(default = "default_hook_timeout_secs", alias = "timeoutSecs")]
    pub timeout_secs: u32,
}

fn deserialize_hook_script<'de, D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Vec<Vec<String>>, D::Error> {
    deserialize_argv_steps(deserializer, "hooks.script", true)
}

fn deserialize_optional_hook_script<'de, D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Vec<Vec<String>>, D::Error> {
    deserialize_argv_steps(deserializer, "hooks.script", false)
}

/// 校验单条 `HookSpec`（48 号 §3.2.1 / §4.1.3）：
/// - `timeout_secs` 必须为正整数；
/// - `script` 与 `plugin` 严格二选一互斥；
/// - `action` 仅允许与 `plugin` 同用，且非空白；
/// - `plugin` 须满足插件名白名单，且仅允许用于 `client.after` 槽位（`artifact.process`）。
pub(crate) fn validate_hook_spec(hook: &HookSpec) -> Result<()> {
    if hook.timeout_secs == 0 {
        return Err(anyhow!("hooks 的 timeout_secs 必须是正整数"));
    }
    let has_script = !hook.script.is_empty();
    let has_plugin = hook.plugin.is_some();
    if hook.action.is_some() && !has_plugin {
        return Err(anyhow!("hooks 的 action 字段仅允许与 plugin 同用"));
    }
    match (has_script, has_plugin) {
        (true, true) => {
            return Err(anyhow!("同一 HookSpec 内 script 与 plugin 严格二选一互斥，不能同时声明"));
        }
        (false, false) => {
            return Err(anyhow!("hooks.script 至少需要一个命令（或声明 plugin）"));
        }
        (true, false) => {
            validate_argv_steps(&hook.script, "hooks.script", true)?;
        }
        (false, true) => {
            let plugin = hook.plugin.as_deref().unwrap_or("");
            if !forge_proto::plugin_runtime::is_valid_plugin_name(plugin) {
                return Err(anyhow!(
                    "hooks.plugin `{plugin}` 不合法：必须匹配 ^[a-z0-9][a-z0-9_-]{{0,31}}$（不含 forge-plugin- 前缀）"
                ));
            }
            if hook.on != HookOn::Client || hook.phase != HookPhase::After {
                return Err(anyhow!(
                    "hooks.plugin 目前仅支持 on=\"client\" phase=\"after\"（artifact.process），收到 on={:?} phase={:?}",
                    hook.on, hook.phase
                ));
            }
            if let Some(action) = hook.action.as_deref()
                && action.trim().is_empty()
            {
                return Err(anyhow!("hooks.action 不能为空字符串"));
            }
        }
    }
    Ok(())
}

impl TaskConfig {
    /// 是否声明了具名多后端变体。
    pub fn has_variants(&self) -> bool {
        !self.variants.is_empty()
    }

    /// 查找该 task 自身的 `client.before` 钩子。
    pub fn client_before_hook(&self) -> Option<&HookSpec> {
        self.hooks.iter().find(|h| h.on == HookOn::Client && h.phase == HookPhase::Before)
    }

    /// 查找该 task 自身的 `client.after` 钩子。
    pub fn client_after_hook(&self) -> Option<&HookSpec> {
        self.hooks.iter().find(|h| h.on == HookOn::Client && h.phase == HookPhase::After)
    }

    /// 将指定变体与 task 顶层基础字段合并，返回可直接执行的最终 `TaskConfig`（不含子 `variants`）。
    pub fn resolve_variant(&self, variant_name: &str) -> Result<TaskConfig> {
        let variant = self.variants.get(variant_name).ok_or_else(|| {
            let mut near: Vec<_> = self
                .variants
                .keys()
                .filter(|k| k.eq_ignore_ascii_case(variant_name))
                .cloned()
                .collect();
            near.sort();
            if near.is_empty() {
                let available: Vec<_> = self.variants.keys().cloned().collect();
                anyhow!(
                    "未定义 variant: {variant_name}（可用变体：{}）",
                    available.join("、")
                )
            } else {
                anyhow!(
                    "未定义 variant: {variant_name}（名称区分大小写）；是否指 {}？",
                    near.join("、")
                )
            }
        })?;
        Ok(merge_task_with_variant(self, variant))
    }

    /// 28 号 §二："27号 before_script 保留为runner.before的兼容入口，解析后立即归一化为
    /// 同一HookSpec；与显式runner.before同时配置时报错，不能执行两遍"。
    pub fn normalized_hooks(&self) -> Result<Vec<HookSpec>> {
        let mut hooks = self.hooks.clone();
        if !self.before_script.is_empty() {
            if hooks.iter().any(|h| h.on == HookOn::Runner && h.phase == HookPhase::Before) {
                return Err(anyhow!(
                    "task 同时配置了 before_script 和显式 [[hooks]] 的 on=\"runner\" phase=\"before\"——\
                     before_script 已经归一化为 runner.before，二者是同一个槽位，不能重复声明、不会执行两遍"
                ));
            }
            hooks.push(HookSpec {
                on: HookOn::Runner,
                phase: HookPhase::Before,
                script: self.before_script.clone(),
                plugin: None,
                action: None,
                timeout_secs: default_hook_timeout_secs(),
            });
        }
        Ok(hooks)
    }
}

// 约束的是配置规模，不是构建工具白名单。字节预算包含每个 argv 元素的终止 NUL，
// 按 UTF-8 字节而不是字符数计算；不是对任意系统 ARG_MAX 的兼容保证。
// `pub(crate)`（原为私有）：dry-run 预览（`cli::task::config_only`）要把预算用量跟上限
// 一起展示，不能只报用量不报分母——上限数字复用这两个常量，不在 cli 层重复写死
// `32`/`65536` 这两个数（那样两处一旦改动脱节，预览会悄悄开始撒谎）。
pub(crate) const MAX_BEFORE_SCRIPT_STEPS: usize = 32;
const MAX_BEFORE_SCRIPT_ARGS: usize = 256;
pub(crate) const MAX_BEFORE_SCRIPT_BYTES: usize = 64 * 1024;

fn deserialize_before_script<'de, D>(deserializer: D) -> std::result::Result<Vec<Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserialize_argv_steps(deserializer, "before_script", false)
}

fn deserialize_optional_script<'de, D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Vec<Vec<String>>, D::Error> {
    deserialize_argv_steps(deserializer, "script", false)
}

fn deserialize_argv_steps<'de, D: serde::Deserializer<'de>>(deserializer: D, field: &str, required: bool) -> std::result::Result<Vec<Vec<String>>, D::Error> {
    use serde::de::Error;
    let steps = Vec::<Vec<String>>::deserialize(deserializer)
        .map_err(|_| D::Error::custom(format!("{field} 必须是 argv 数组列表，例如 [[\"bash\", \".forge/prepare-ios.sh\"]]，不接受命令字符串")))?;
    validate_argv_steps(&steps, field, required).map_err(D::Error::custom)?;
    Ok(steps)
}

fn validate_argv_steps(steps: &[Vec<String>], field: &str, required: bool) -> Result<()> {
    if required && steps.is_empty() {
        return Err(anyhow!(format!("{field} 至少需要一个命令")));
    }
    if steps.len() > MAX_BEFORE_SCRIPT_STEPS {
        return Err(anyhow!(format!("{field} 最多 {MAX_BEFORE_SCRIPT_STEPS} 个步骤")));
    }
    let mut bytes = 0usize;
    for (index, argv) in steps.iter().enumerate() {
        if argv.first().is_none_or(|program| program.trim().is_empty()) {
            return Err(anyhow!(format!("{field} 第 {} 步的程序名不能为空", index + 1)));
        }
        if argv.len() > MAX_BEFORE_SCRIPT_ARGS {
            return Err(anyhow!(format!("{field} 第 {} 步最多 {MAX_BEFORE_SCRIPT_ARGS} 个 argv 元素", index + 1)));
        }
        for arg in argv {
            if arg.contains('\0') {
                return Err(anyhow!(format!("{field} 第 {} 步的 argv 含 NUL", index + 1)));
            }
            bytes = bytes.saturating_add(arg.len()).saturating_add(1);
            if bytes > MAX_BEFORE_SCRIPT_BYTES {
                return Err(anyhow!(format!("{field} 的 argv 总量不能超过 {MAX_BEFORE_SCRIPT_BYTES} 字节（含终止 NUL）")));
            }
        }
    }
    Ok(())
}

fn validate_identifier_name(name: &str, kind: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 64
        || !name.as_bytes()[0].is_ascii_alphanumeric()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        bail!("{kind} 名须为 1–64 字节的 ASCII 字母/数字/下划线/连字符，首字符须为字母或数字");
    }
    Ok(())
}

fn validate_raw_hooks_slice(hooks: &[HookSpec], context_label: &str) -> Result<()> {
    if hooks.len() > MAX_HOOK_SLOTS {
        bail!("{context_label} hooks 最多 {MAX_HOOK_SLOTS} 个槽位（client/runner 各 × before/after）");
    }
    let mut seen: std::collections::HashSet<(HookOn, HookPhase)> = std::collections::HashSet::new();
    for hook in hooks {
        if !seen.insert((hook.on, hook.phase)) {
            bail!(
                "{context_label} hooks 里 on={:?}/phase={:?} 重复声明——同一 task 每个槽位只能有一个 HookSpec",
                hook.on, hook.phase
            );
        }
        validate_hook_spec(hook)?;
    }
    Ok(())
}

fn validate_variant_plugins(
    task_name: &str,
    variant_name: &str,
    plugins: &BTreeMap<String, BTreeMap<String, serde_json::Value>>,
) -> Result<()> {
    for (plugin_name, opts) in plugins {
        if !forge_proto::plugin_runtime::is_valid_plugin_name(plugin_name) {
            bail!(
                "task `{task_name}` 变体 `{variant_name}` 的插件名 `{plugin_name}` 不合法：必须匹配 ^[a-z0-9][a-z0-9_-]{{0,31}}$"
            );
        }
        for key in opts.keys() {
            if PLUGIN_RESERVED_KEYS.contains(&key.as_str()) {
                bail!(
                    "变体级 `[tasks.{task_name}.variants.{variant_name}.plugins.{plugin_name}]` 仅允许浅覆盖插件 options，禁止覆盖宿主保留键 `{key}`"
                );
            }
        }
    }
    Ok(())
}

fn merge_hooks_by_slot(base: &[HookSpec], override_hooks: &[HookSpec]) -> Vec<HookSpec> {
    let mut merged = base.to_vec();
    for hook in override_hooks {
        if let Some(existing) = merged
            .iter_mut()
            .find(|h| h.on == hook.on && h.phase == hook.phase)
        {
            *existing = hook.clone();
        } else {
            merged.push(hook.clone());
        }
    }
    merged
}

fn merge_variant_plugins(
    base: &BTreeMap<String, BTreeMap<String, serde_json::Value>>,
    override_plugins: &BTreeMap<String, BTreeMap<String, serde_json::Value>>,
) -> BTreeMap<String, BTreeMap<String, serde_json::Value>> {
    let mut merged = base.clone();
    for (plugin_name, override_opts) in override_plugins {
        let entry = merged.entry(plugin_name.clone()).or_default();
        for (k, v) in override_opts {
            entry.insert(k.clone(), v.clone());
        }
    }
    merged
}

fn merge_variant_over_variant(
    parent: &TaskVariantConfig,
    child: &TaskVariantConfig,
    clear_extends: bool,
) -> TaskVariantConfig {
    let mut env = parent.env.clone();
    env.extend(child.env.clone());
    TaskVariantConfig {
        extends: if clear_extends {
            None
        } else {
            child.extends.clone().or_else(|| parent.extends.clone())
        },
        script: if child.script.is_empty() {
            parent.script.clone()
        } else {
            child.script.clone()
        },
        image: child.image.clone().or_else(|| parent.image.clone()),
        tags: if child.tags.is_empty() {
            parent.tags.clone()
        } else {
            child.tags.clone()
        },
        artifacts: if child.artifacts.is_empty() {
            parent.artifacts.clone()
        } else {
            child.artifacts.clone()
        },
        env,
        user: child
            .user
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| parent.user.clone()),
        network: child
            .network
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| parent.network.clone()),
        cache: if child.cache.is_empty() {
            parent.cache.clone()
        } else {
            child.cache.clone()
        },
        relay: child.relay.clone().or_else(|| parent.relay.clone()),
        before_script: if child.before_script.is_empty() {
            parent.before_script.clone()
        } else {
            child.before_script.clone()
        },
        hooks: merge_hooks_by_slot(&parent.hooks, &child.hooks),
        plugins: merge_variant_plugins(&parent.plugins, &child.plugins),
    }
}

fn merge_raw_task_with_parent(parent: &RawTaskConfig, child: &RawTaskConfig) -> RawTaskConfig {
    let mut env = parent.env.clone();
    env.extend(child.env.clone());
    let mut variants = parent.variants.clone();
    for (v_name, child_variant) in &child.variants {
        if let Some(parent_variant) = variants.get(v_name) {
            variants.insert(
                v_name.clone(),
                merge_variant_over_variant(parent_variant, child_variant, false),
            );
        } else {
            variants.insert(v_name.clone(), child_variant.clone());
        }
    }
    RawTaskConfig {
        extends: None,
        script: if child.script.is_empty() {
            parent.script.clone()
        } else {
            child.script.clone()
        },
        image: child.image.clone().or_else(|| parent.image.clone()),
        tags: if child.tags.is_empty() {
            parent.tags.clone()
        } else {
            child.tags.clone()
        },
        artifacts: if child.artifacts.is_empty() {
            parent.artifacts.clone()
        } else {
            child.artifacts.clone()
        },
        env,
        user: child
            .user
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| parent.user.clone()),
        network: child
            .network
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| parent.network.clone()),
        cache: if child.cache.is_empty() {
            parent.cache.clone()
        } else {
            child.cache.clone()
        },
        relay: child.relay.clone().or_else(|| parent.relay.clone()),
        before_script: if child.before_script.is_empty() {
            parent.before_script.clone()
        } else {
            child.before_script.clone()
        },
        hooks: merge_hooks_by_slot(&parent.hooks, &child.hooks),
        default_variants: if child.default_variants.is_empty() {
            parent.default_variants.clone()
        } else {
            child.default_variants.clone()
        },
        variants,
    }
}

fn merge_task_with_variant(base: &TaskConfig, variant: &TaskVariantConfig) -> TaskConfig {
    let mut env = base.env.clone();
    env.extend(variant.env.clone());
    TaskConfig {
        extends: None,
        script: if variant.script.is_empty() {
            base.script.clone()
        } else {
            variant.script.clone()
        },
        image: variant.image.clone().or_else(|| base.image.clone()),
        tags: if variant.tags.is_empty() {
            base.tags.clone()
        } else {
            variant.tags.clone()
        },
        artifacts: if variant.artifacts.is_empty() {
            base.artifacts.clone()
        } else {
            variant.artifacts.clone()
        },
        env,
        user: variant
            .user
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| base.user.clone()),
        network: variant
            .network
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| base.network.clone()),
        cache: if variant.cache.is_empty() {
            base.cache.clone()
        } else {
            variant.cache.clone()
        },
        relay: variant.relay.clone().unwrap_or_else(|| base.relay.clone()),
        before_script: if variant.before_script.is_empty() {
            base.before_script.clone()
        } else {
            variant.before_script.clone()
        },
        hooks: merge_hooks_by_slot(&base.hooks, &variant.hooks),
        default_variants: Vec::new(),
        variants: BTreeMap::new(),
    }
}

fn expand_single_task(task_name: &str, raw: RawTaskConfig) -> Result<TaskConfig> {
    // 1. 校验变体级单层 extends 并静态展开
    let mut expanded_variants = BTreeMap::new();
    for (v_name, variant) in &raw.variants {
        validate_identifier_name(v_name, "variant")?;
        validate_raw_hooks_slice(
            &variant.hooks,
            &format!("task `{task_name}` variant `{v_name}`"),
        )?;
        validate_variant_plugins(task_name, v_name, &variant.plugins)?;
        if let Some(parent_v_name) = variant.extends.as_deref() {
            if parent_v_name == v_name {
                bail!("task `{task_name}` 变体 `{v_name}` 的 extends 不能自环引用自身");
            }
            let parent_v = raw.variants.get(parent_v_name).ok_or_else(|| {
                anyhow!("task `{task_name}` 变体 `{v_name}` 的 extends 引用了不存在的同任务变体 `{parent_v_name}`")
            })?;
            if parent_v.extends.is_some() {
                bail!(
                    "task `{task_name}` 变体 `{v_name}` -> `{parent_v_name}` 触发链式 extends：变体继承深度上限为 1"
                );
            }
            expanded_variants.insert(
                v_name.clone(),
                merge_variant_over_variant(parent_v, variant, true),
            );
        } else {
            let mut clean = variant.clone();
            clean.extends = None;
            expanded_variants.insert(v_name.clone(), clean);
        }
    }

    let task = TaskConfig {
        extends: None,
        script: raw.script,
        image: raw.image,
        tags: raw.tags,
        artifacts: raw.artifacts,
        env: raw.env,
        user: raw.user.unwrap_or_default(),
        network: raw.network.unwrap_or_default(),
        cache: raw.cache,
        relay: raw.relay.unwrap_or_default(),
        before_script: raw.before_script,
        hooks: raw.hooks,
        default_variants: raw.default_variants,
        variants: expanded_variants,
    };

    // 2. 校验 variants 与 default_variants 完备性，并对每个最终可执行目标统一跑 validate_task_steps
    if task.variants.is_empty() {
        if !task.default_variants.is_empty() {
            bail!("task `{task_name}` 未定义 variants，但声明了 default_variants");
        }
        validate_task_steps(&task)
            .with_context(|| format!("task `{task_name}` 配置校验失败"))?;
    } else {
        if task.default_variants.is_empty() {
            bail!("task `{task_name}` 定义了 variants，必须同时声明非空的 default_variants（不做字典序猜测）");
        }
        let mut seen_defaults = std::collections::HashSet::new();
        for def_name in &task.default_variants {
            if !seen_defaults.insert(def_name.as_str()) {
                bail!("task `{task_name}` 的 default_variants 包含重复项 `{def_name}`");
            }
            if !task.variants.contains_key(def_name) {
                bail!("task `{task_name}` 的 default_variants 引用了不存在的变体 `{def_name}`");
            }
        }
        for v_name in task.variants.keys() {
            let resolved = task.resolve_variant(v_name)?;
            validate_task_steps(&resolved)
                .with_context(|| format!("task `{task_name}` 变体 `{v_name}` 展开后配置校验失败"))?;
        }
    }
    Ok(task)
}

/// 两阶段任务解析（docs/design/48 §3.2.1）：
/// - 阶段 1：宽容反序列化原始 `HashMap<String, RawTaskConfig>`（允许顶层暂缺 `script`）；
/// - 阶段 2：校验 task/variant 命名、单层 `extends` 无自环/无链式/父存在、静态展开，
///   最后对每个最终可执行目标统一运行 `validate_task_steps`。
fn deserialize_tasks<'de, D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<HashMap<String, TaskConfig>, D::Error> {
    use serde::de::Error;
    let raw_tasks = HashMap::<String, RawTaskConfig>::deserialize(deserializer)?;

    // 阶段 2.1：校验命名、各原始表的 hooks/plugins 及 task 级单层 extends
    for (name, raw) in &raw_tasks {
        validate_identifier_name(name, "task").map_err(D::Error::custom)?;
        validate_raw_hooks_slice(&raw.hooks, &format!("task `{name}`")).map_err(D::Error::custom)?;
        for (v_name, variant) in &raw.variants {
            validate_identifier_name(v_name, "variant").map_err(D::Error::custom)?;
            validate_raw_hooks_slice(
                &variant.hooks,
                &format!("task `{name}` variant `{v_name}`"),
            )
            .map_err(D::Error::custom)?;
            validate_variant_plugins(name, v_name, &variant.plugins).map_err(D::Error::custom)?;
        }
        if let Some(parent_name) = raw.extends.as_deref() {
            if parent_name == name {
                return Err(D::Error::custom(format!(
                    "task `{name}` 的 extends 不能自环引用自身"
                )));
            }
            let Some(parent) = raw_tasks.get(parent_name) else {
                return Err(D::Error::custom(format!(
                    "task `{name}` 的 extends 引用了不存在的父 task `{parent_name}`"
                )));
            };
            if parent.extends.is_some() {
                return Err(D::Error::custom(format!(
                    "task `{name}` -> `{parent_name}` 触发链式 extends：task 继承深度上限为 1"
                )));
            }
        }
    }

    // 阶段 2.2：静态展开 task 级与 variant 级单层 extends，并对每个最终可执行目标跑强校验
    let mut tasks = HashMap::with_capacity(raw_tasks.len());
    for (name, raw) in &raw_tasks {
        let merged_raw = match raw.extends.as_deref() {
            Some(parent_name) => merge_raw_task_with_parent(&raw_tasks[parent_name], raw),
            None => raw.clone(),
        };
        let expanded = expand_single_task(name, merged_raw)
            .map_err(|e| D::Error::custom(format!("{e:#}")))?;
        tasks.insert(name.clone(), expanded);
    }
    Ok(tasks)
}

/// TOML 与 CLI 合并后的计划共用同一套校验，覆盖/追加不能绕开总预算。
pub fn validate_task_steps(task: &TaskConfig) -> Result<()> {
    validate_argv_steps(&task.before_script, "before_script", false)?;
    validate_argv_steps(&task.script, "script", true)?;
        let count = task.before_script.len() + task.script.len();
        let bytes = task.before_script.iter().chain(&task.script).flatten()
            .fold(0usize, |total, arg| total.saturating_add(arg.len()).saturating_add(1));
        if count > MAX_BEFORE_SCRIPT_STEPS || bytes > MAX_BEFORE_SCRIPT_BYTES {
            return Err(anyhow!("task 的 before_script 与 script 合计最多 32 步骤、65536 字节（含终止 NUL）"));
        }
    validate_hooks(task)?;
    // before_script 与显式 runner.before 二选一——校验放在解析阶段，不等到真正要归一化
    // 使用的地方才发现冲突（配置错误应该在 `forge run --dry-run` 甚至更早的 TOML 解析
    // 阶段就响亮报出来，不是留到执行核第一次调用 normalized_hooks() 才炸）。
    task.normalized_hooks()?;
    Ok(())
}

/// 每个 task 至多 4 个槽位（`{client,runner} × {before,after}`），同一组合重复声明报配置
/// 错误（28 号 §二："同一task至多四个槽位，同一on/phase重复声明报配置错误"）。
const MAX_HOOK_SLOTS: usize = 4;

/// 一个 task 的钩子步骤预算实际用量——runner 侧（`before_script`+`script`+`on=runner`
/// hooks 合计）与 client 侧（`on=client` hooks，独立预算池）分开报告。`pub`：预算校验
/// （[`validate_hooks`]）与预算展示（`cli::task::config_only` 的 dry-run 预览）必须复用
/// 同一份计算，不允许两处各自统计出不一致的数字（§67：同一个动作有多个调用点时，照抄
/// 已经做对的那一份，不发明第二种）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HookBudgetUsage {
    pub runner_steps: usize,
    pub runner_bytes: usize,
    pub client_steps: usize,
    pub client_bytes: usize,
}

pub fn hook_budget_usage(task: &TaskConfig) -> HookBudgetUsage {
    let runner_hook_steps: Vec<&Vec<String>> = task.hooks.iter().filter(|h| h.on == HookOn::Runner).flat_map(|h| h.script.iter()).collect();
    let runner_steps = task.before_script.len() + task.script.len() + runner_hook_steps.len();
    let runner_bytes = task.before_script.iter().chain(&task.script).chain(runner_hook_steps)
        .flatten()
        .fold(0usize, |total, arg| total.saturating_add(arg.len()).saturating_add(1));

    let client_hook_steps: Vec<&Vec<String>> = task.hooks.iter().filter(|h| h.on == HookOn::Client).flat_map(|h| h.script.iter()).collect();
    let client_steps = client_hook_steps.len();
    let client_bytes = client_hook_steps.iter().flat_map(|argv| argv.iter())
        .fold(0usize, |total, arg| total.saturating_add(arg.len()).saturating_add(1));

    HookBudgetUsage { runner_steps, runner_bytes, client_steps, client_bytes }
}

/// 校验 `task.hooks`：① 单个槽位内部 argv 合法 ② 至多 4 槽、组合不重复 ③ timeout 为正整数
/// ④ **两个独立预算池**——`on=runner` 的 hooks 步骤并入 `before_script`+`script` 的既有
/// 32步/65536字节预算（28 号 §二："runner.before+主script+runner.after继续合计32步/65536
/// UTF-8字节预算"）；`on=client` 的 hooks（本批只有 client.after 会被执行，但校验规则对
/// 四槽一视同仁，契约冻结不分批）**另开一个同样大小、完全独立的预算池**（"client两槽另计
/// 同样总预算，不能用拆槽绕限额"）——两个池子互不借用，不能把 runner 侧余量挪给 client 用。
fn validate_hooks(task: &TaskConfig) -> Result<()> {
    if task.hooks.len() > MAX_HOOK_SLOTS {
        return Err(anyhow!("hooks 最多 {MAX_HOOK_SLOTS} 个槽位（client/runner 各 × before/after）"));
    }
    let mut seen: std::collections::HashSet<(HookOn, HookPhase)> = std::collections::HashSet::new();
    for hook in &task.hooks {
        if !seen.insert((hook.on, hook.phase)) {
            return Err(anyhow!("hooks 里 on={:?}/phase={:?} 重复声明——同一 task 每个槽位只能有一个 HookSpec", hook.on, hook.phase));
        }
        validate_hook_spec(hook)?;
    }

    let usage = hook_budget_usage(task);
    if usage.runner_steps > MAX_BEFORE_SCRIPT_STEPS || usage.runner_bytes > MAX_BEFORE_SCRIPT_BYTES {
        return Err(anyhow!(
            "task 的 before_script + script + runner 侧 hooks 合计最多 {MAX_BEFORE_SCRIPT_STEPS} 步骤、{MAX_BEFORE_SCRIPT_BYTES} 字节（含终止 NUL）"
        ));
    }
    if usage.client_steps > MAX_BEFORE_SCRIPT_STEPS || usage.client_bytes > MAX_BEFORE_SCRIPT_BYTES {
        return Err(anyhow!(
            "task 的 client 侧 hooks（另计独立预算，不与 runner 侧共享）合计最多 {MAX_BEFORE_SCRIPT_STEPS} 步骤、{MAX_BEFORE_SCRIPT_BYTES} 字节（含终止 NUL）"
        ));
    }
    Ok(())
}

/// `validate_hooks` 只需要 `TaskConfig.hooks`（client 侧预算池完全独立于
/// `before_script`/`script`，见上面的文档注释）——这个包装给"手上只有一份合并/覆盖之后
/// 的 `Vec<HookSpec>`、没有完整 `TaskConfig`"的调用方用（`cli::pull::run_client_after_hook`：
/// CLI 覆盖之后的钩子列表，2026-09-08 复核 F6："pull 的 CLI 追加绕过总预算"）。不为了
/// "这里没有 before_script/script"发明第二套校验逻辑（§67）——留空不影响 client 侧判断，
/// runner 侧判断会因此少算 before_script/script 的贡献，但 pull 侧本来就不执行 runner
/// 槽，这个偏差不影响它要防的问题（client 侧 CLI 追加绕过预算）。
pub(crate) fn validate_hooks_only(hooks: &[HookSpec]) -> Result<()> {
    validate_hooks(&TaskConfig { hooks: hooks.to_vec(), ..TaskConfig::default() })
}

/// 工程级顶层 `[[hooks]]` 的反序列化入口——校验必须在**解析期**完成（TOML 一读进来就报错），
/// 不能等到运行时某个消费者才发现组合不对（`ProjectConfig::hooks` 字段文档里说明了为什么
/// 本期只接受一个槽位）。
fn deserialize_project_hooks<'de, D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Vec<HookSpec>, D::Error> {
    use serde::de::Error;
    let hooks = Vec::<HookSpec>::deserialize(deserializer)?;
    validate_project_hooks(&hooks).map_err(D::Error::custom)?;
    Ok(hooks)
}

/// 校验工程级 `[[hooks]]`：① 只接受 `on="client"` `phase="before"` 这一个组合，其它组合
/// （包括未来可能开放的 `runner.before`/`after` 等）**明确拒绝**，不是静默忽略——静默忽略
/// 会让工程作者以为钩子配置生效了，实际上从未执行过，比报错更危险；② 不允许重复声明同一
/// 槽位（目前只有一个槽位，等价于"最多一条"）；③ 复用 `validate_argv_steps` 对单个钩子的
/// argv/步数/字节预算做校验（跟 task 级钩子共用同一套上限，见 `MAX_BEFORE_SCRIPT_STEPS`/
/// `MAX_BEFORE_SCRIPT_BYTES`，不发明第二套数字，§67）；④ `timeout_secs` 必须为正整数。
///
/// `pub(crate)`：目前只有 [`deserialize_project_hooks`] 调用，保留可见性给以后可能出现的
/// 校验复用点（跟 `validate_hooks_only` 同一个理由）。
pub(crate) fn validate_project_hooks(hooks: &[HookSpec]) -> Result<()> {
    let mut seen: std::collections::HashSet<(HookOn, HookPhase)> = std::collections::HashSet::new();
    for hook in hooks {
        if hook.on != HookOn::Client || hook.phase != HookPhase::Before {
            return Err(anyhow!(
                "工程级顶层 [[hooks]] 目前只支持 on=\"client\" phase=\"before\" 这一个槽位，收到 on={:?} phase={:?}——\
                 如果要给某个具名 task 加钩子，请用 [[tasks.<name>.hooks]]（四槽机制），不是顶层 [[hooks]]",
                hook.on, hook.phase
            ));
        }
        if !seen.insert((hook.on, hook.phase)) {
            return Err(anyhow!("工程级顶层 [[hooks]] 里 on={:?}/phase={:?} 重复声明——这个槽位最多一条", hook.on, hook.phase));
        }
        if hook.plugin.is_some() || hook.action.is_some() {
            return Err(anyhow!(
                "工程级顶层 [[hooks]] 仅支持 script 形式，不支持 plugin/action（请使用 [plugins.<name>] 的 route.guard 能力）"
            ));
        }
        if hook.timeout_secs == 0 {
            return Err(anyhow!("工程级顶层 [[hooks]] 的 timeout_secs 必须是正整数"));
        }
        validate_hook_spec(hook)?;
    }
    Ok(())
}

/// `--hook`/`--append-hook`/`--no-hook` 三个通用 CLI 覆盖的槽名解析：`<on>.<phase>`，
/// 例如 `client.after`（28 号 §二 `--no-hook client.after` 那个例子）。`pub(crate)`：
/// `cli::task::resolve_effective` 也要用它判断"这次 --no-hook 是不是点名了
/// runner.before"（2026-09-08 复核 F7，见该函数旁的说明），不止 `apply_hook_overrides`
/// 自己用。
pub(crate) fn parse_hook_slot(raw: &str) -> Result<(HookOn, HookPhase)> {
    let (on_str, phase_str) = raw
        .split_once('.')
        .ok_or_else(|| anyhow!("槽名必须是 <on>.<phase> 形式，例如 client.after；收到: {raw}"))?;
    let on = match on_str {
        "client" => HookOn::Client,
        "runner" => HookOn::Runner,
        _ => return Err(anyhow!("槽名的 on 部分只能是 client/runner，收到: {on_str}")),
    };
    let phase = match phase_str {
        "before" => HookPhase::Before,
        "after" => HookPhase::After,
        _ => return Err(anyhow!("槽名的 phase 部分只能是 before/after，收到: {phase_str}")),
    };
    Ok((on, phase))
}

fn hook_slot_label(on: HookOn, phase: HookPhase) -> &'static str {
    match (on, phase) {
        (HookOn::Client, HookPhase::Before) => "client.before",
        (HookOn::Runner, HookPhase::Before) => "runner.before",
        (HookOn::Runner, HookPhase::After) => "runner.after",
        (HookOn::Client, HookPhase::After) => "client.after",
    }
}

/// `--append-hook` 的 JSON 载荷——刻意跟 [`HookSpec`] 是**不同的类型**、没有 `timeout_secs`
/// 字段：28 号 §二"追加不允许隐式修改timeout"，让这条规则在类型层面成立（没有字段可以填，
/// 不是"字段存在但被悄悄忽略"）。`deny_unknown_fields` 让手滑塞进一个 `timeoutSecs` 得到一个
/// 响亮的解析错误，而不是静默丢弃——跟本仓库"错了但什么都不响"的统领纪律同一个方向。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct HookAppendSpec {
    on: HookOn,
    phase: HookPhase,
    #[serde(deserialize_with = "deserialize_hook_script")]
    script: Vec<Vec<String>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum HookOverrideOp {
    Replace,
    Append,
    Clear,
}

/// 28 号 §二 通用 CLI 覆盖："`--hook '<JSON HookSpec>'`替换对应槽（JSON 自带 on/phase 决定
/// 目标）、`--append-hook`追加该槽步骤、`--no-hook client.after`清空；同槽多种操作互斥，
/// 重复替换拒绝，不同槽独立。" 调用方（`cli::task::resolve_effective`/`cli::pull::
/// run_client_after_hook`）在各自解析完配置之后、执行/展示之前调用一次——这就是文档说的
/// "统一resolver处理配置与CLI后再拆分两端计划"里"处理CLI"这一半。
///
/// 处理顺序按操作类型分组（先 clear，再 replace，再 append），不是按 CLI 参数出现的先后
/// 顺序——互斥判定只关心"同一个槽是否被两种不同操作类型触达"，跟三类 flag 在命令行上谁先
/// 谁后无关，这样错误信息不会随参数书写顺序变化而变化。
pub fn apply_hook_overrides(hooks: &mut Vec<HookSpec>, hook_json: &[String], append_hook_json: &[String], no_hook_slots: &[String]) -> Result<()> {
    let mut touched: HashMap<(HookOn, HookPhase), HookOverrideOp> = HashMap::new();

    let mut clear_keys: Vec<(HookOn, HookPhase)> = Vec::new();
    for raw in no_hook_slots {
        let key = parse_hook_slot(raw).with_context(|| format!("--no-hook 参数解析失败: {raw}"))?;
        match touched.get(&key) {
            None => {
                touched.insert(key, HookOverrideOp::Clear);
                clear_keys.push(key);
            }
            Some(HookOverrideOp::Clear) => {} // 同一个槽多次 --no-hook，幂等，不报错。
            Some(_) => bail!("--no-hook {} 与同一个槽上的其它 --hook/--append-hook 互斥", hook_slot_label(key.0, key.1)),
        }
    }
    for key in &clear_keys {
        hooks.retain(|h| (h.on, h.phase) != *key);
    }

    for raw in hook_json {
        let spec: HookSpec = serde_json::from_str(raw).map_err(|err| anyhow!("--hook 必须是一份 JSON HookSpec（含 on/phase/script，可选 timeoutSecs）: {err}"))?;
        let key = (spec.on, spec.phase);
        match touched.get(&key) {
            None => {
                touched.insert(key, HookOverrideOp::Replace);
            }
            Some(HookOverrideOp::Replace) => bail!("--hook 对槽 {} 重复替换——同一个槽只能被替换一次，把多次 --hook 合并成一次", hook_slot_label(key.0, key.1)),
            Some(_) => bail!("--hook 对槽 {} 与同一个槽上的 --append-hook/--no-hook 互斥", hook_slot_label(key.0, key.1)),
        }
        if spec.timeout_secs == 0 {
            bail!("--hook 对槽 {} 的 timeoutSecs 必须是正整数", hook_slot_label(key.0, key.1));
        }
        validate_hook_spec(&spec).with_context(|| format!("--hook 对槽 {} 校验失败", hook_slot_label(key.0, key.1)))?;
        hooks.retain(|h| (h.on, h.phase) != key);
        hooks.push(spec);
    }

    for raw in append_hook_json {
        let spec: HookAppendSpec = serde_json::from_str(raw).map_err(|err| {
            anyhow!("--append-hook 必须是一份 JSON（含 on/phase/script，不接受 timeoutSecs——追加不允许隐式修改已有槽的 timeout）: {err}")
        })?;
        let key = (spec.on, spec.phase);
        match touched.get(&key) {
            None => {
                touched.insert(key, HookOverrideOp::Append);
            }
            Some(HookOverrideOp::Append) => {} // 同一个槽多次 --append-hook，按给出的顺序依次叠加，不互斥。
            Some(_) => bail!("--append-hook 对槽 {} 与同一个槽上的 --hook/--no-hook 互斥", hook_slot_label(key.0, key.1)),
        }
        if let Some(existing) = hooks.iter_mut().find(|h| h.on == spec.on && h.phase == spec.phase) {
            if existing.plugin.is_some() {
                bail!(
                    "--append-hook 不能向已声明 plugin 的槽 {} 追加 script（script 与 plugin 互斥，请用 --hook 替换）",
                    hook_slot_label(key.0, key.1)
                );
            }
            existing.script.extend(spec.script);
        } else {
            // 目标槽此前未配置：新建一个，用默认 timeout（28 号 §二"每槽timeout默认1800秒"）
            // ——这不是"追加改了 timeout"，是"这个槽本来就没有，追加顺带把它创建出来"。
            hooks.push(HookSpec {
                on: spec.on,
                phase: spec.phase,
                script: spec.script,
                plugin: None,
                action: None,
                timeout_secs: default_hook_timeout_secs(),
            });
        }
    }

    Ok(())
}

/// task 镜像缺省就是无镜像，不采用动态 run 的隐式 images.build 回退。
/// 引用只在选择 task 时检查，未选中的坏引用不改变现有动态调用。
pub fn resolve_task_image<'a>(cfg: &'a ProjectConfig, task_name: &str, override_key: Option<&str>) -> Result<Option<&'a ImageSource>> {
    let task = cfg.tasks.get(task_name).with_context(|| format!("未定义 task: {task_name}"))?;
    resolve_task_config_image(cfg, task_name, task, override_key)
}

/// 针对已解析（含变体合并后）的 `TaskConfig` 解析其镜像引用。
pub fn resolve_task_config_image<'a>(
    cfg: &'a ProjectConfig,
    task_label: &str,
    task: &TaskConfig,
    override_key: Option<&str>,
) -> Result<Option<&'a ImageSource>> {
    let Some(key) = override_key.or(task.image.as_deref()) else {
        return Ok(None);
    };
    cfg.images
        .get(key)
        .map(Some)
        .with_context(|| format!("task {task_label} 的 image 引用 `{key}` 在 [images.*] 中不存在"))
}

/// 旧隐式约定的默认 key——只在 `resolve_run_image` 判据②里用到（见该函数文档注释），
/// 不再是 `RunConfig::image` 的 serde 默认值（那个字段现在默认 `None`，不预设任何 key）。
fn default_run_image_key() -> &'static str {
    "build"
}

fn default_plugin_enabled() -> bool {
    true
}

/// 同步引擎选择策略（`.forge/config.toml` 顶层可选字段 `sync_engine`）。
///   - `auto`（缺省）：本地完整可用 Git 仓仅在启用 `[plugins.git]` 且 Runner 支持
///     `pluginShimsSupported` 时切换 CAS 无 `.git` 同步；未启用 `[plugins.git]` 的旧业务分支
///     继续走原有 `git-bundle`（保留远端 `.git`）；非 Git 仓 / shallow 仓自动走 CAS。
///   - `cas`：显式强制新 Runner 走单文件 `SHA-256` CAS 同步（不传 `.git`），适用于无需 Git 元信息的项目。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum SyncEngineMode {
    #[default]
    Auto,
    Cas,
}

/// 插件来源类型（docs/design/48 §4.3）：
/// - `manager`（默认）：由 Manager 插件中心分发并缓存在 `$HOME/.forge/plugins/`；
/// - `workspace`：工程仓内插件（通常位于 `.forge/plugins/<name>/`），通过 `command` 数组直接 exec。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum PluginSource {
    #[default]
    Manager,
    Workspace,
}

/// 单个按需插件配置条目（`.forge/config.toml` 中的 `[plugins.<name>]`）。
///
/// 四个宿主保留键（`enabled` / `version` / `source` / `command`）显式声明为结构体字段，
/// 绝不落入 `#[serde(flatten)] options`，避免触发插件 `optionsSchema` 的 `additionalProperties: false` 误报。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PluginConfigEntry {
    #[serde(default = "default_plugin_enabled")]
    pub enabled: bool,
    /// 可选精确版本锁（`X.Y.Z`，允许带前导 `v` 并在加载时规范化）；仅 `source = "manager"` 允许填写。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// 插件来源（默认 `"manager"`，仓内插件设为 `"workspace"`）。
    #[serde(default)]
    pub source: PluginSource,
    /// 仓内插件启动命令数组（直接 exec，不经 shell）；仅 `source = "workspace"` 必填且允许填写。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    /// 插件专有配置（如 `extra_commands`、`bundleId`），原样传入插件进程 JSON 的 `options` 对象。
    #[serde(flatten, default)]
    pub options: BTreeMap<String, serde_json::Value>,
}

impl PluginConfigEntry {
    /// 合并顶层 `[plugins.<name>]` `options` 与可选的变体级浅覆盖（`[tasks.<t>.variants.<v>.plugins.<name>]`）。
    pub fn effective_options(
        &self,
        variant_override: Option<&BTreeMap<String, serde_json::Value>>,
    ) -> BTreeMap<String, serde_json::Value> {
        let mut merged = self.options.clone();
        if let Some(ov) = variant_override {
            for (k, v) in ov {
                merged.insert(k.clone(), v.clone());
            }
        }
        merged
    }
}

/// 规范化插件精确版本号（去可选前导 `v`，必须为严格三段非负整数 `X.Y.Z`）。
pub fn canonicalize_plugin_version(raw: &str) -> Option<String> {
    let stripped = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    let mut parts = stripped.split('.');
    let (Some(maj), Some(min), Some(pat), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    if [maj, min, pat]
        .iter()
        .all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit()))
    {
        Some(stripped.to_string())
    } else {
        None
    }
}

fn deserialize_plugins<'de, D>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, PluginConfigEntry>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let mut map = BTreeMap::<String, PluginConfigEntry>::deserialize(deserializer)?;
    for (name, entry) in &mut map {
        if !forge_proto::plugin_runtime::is_valid_plugin_name(name) {
            return Err(serde::de::Error::custom(format!(
                "插件名 `{name}` 不合法：必须匹配 ^[a-z0-9][a-z0-9_-]{{0,31}}$（不含 forge-plugin- 前缀）"
            )));
        }
        match entry.source {
            PluginSource::Workspace => {
                if entry.version.is_some() {
                    return Err(serde::de::Error::custom(format!(
                        "插件 `{name}` 设置了 source = \"workspace\"，禁止同时配置 version"
                    )));
                }
                match entry.command.as_deref() {
                    Some(cmd) if !cmd.is_empty() && !cmd[0].trim().is_empty() => {}
                    _ => {
                        return Err(serde::de::Error::custom(format!(
                            "插件 `{name}` 设置了 source = \"workspace\"，必须提供非空的 command 字符串数组"
                        )));
                    }
                }
            }
            PluginSource::Manager => {
                if entry.command.is_some() {
                    return Err(serde::de::Error::custom(format!(
                        "插件 `{name}` 使用默认 source = \"manager\"，禁止配置 command（仓内插件请显式设置 source = \"workspace\"）"
                    )));
                }
            }
        }
        if let Some(raw_ver) = entry.version.as_deref() {
            let Some(canon) = canonicalize_plugin_version(raw_ver) else {
                return Err(serde::de::Error::custom(format!(
                    "插件 `{name}` 的 version `{raw_ver}` 不合法：必须是正式三段版本号 X.Y.Z（可带前导 v）"
                )));
            };
            entry.version = Some(canon);
        }
        for key in PLUGIN_RESERVED_KEYS {
            if entry.options.contains_key(*key) {
                return Err(serde::de::Error::custom(format!(
                    "插件 `{name}` 的 options 中不得包含宿主保留键 `{key}`"
                )));
            }
        }
    }
    Ok(map)
}

impl ProjectConfig {
    /// 从 `start_dir` 开始向上找 `.forge/config.toml`；找不到则向上找 `gradlew`，套内置
    /// gradle 约定（docs「内置 gradle 约定（零配置接入）」）；两者都没有则报错——这不是
    /// forge 工程。**向上查找**是这里的设计决定，docs 没有显式规定"gradlew 探测要不要
    /// 也向上找"，只说了"工程根检测到 gradlew"——按 git/cargo 这类工具的通行做法（在子
    /// 目录下也能定位到工程根）统一成同一套向上查找算法，两种探测方式用同一个逻辑，不是
    /// 只有 `.forge/config.toml` 向上找、`gradlew` 只查 cwd 这种不对称的规则。
    pub fn discover(start_dir: &Path) -> Result<(PathBuf, Self)> {
        Self::discover_with_home(start_dir, dirs::home_dir().as_deref())
    }

    /// `discover` 的可注入版本——测试用它模拟"$HOME 是某个临时目录"这个前提，不用碰真实
    /// 用户主目录（跟这个 session 里其它"硬编码路径 + 可注入路径两个版本"的 DI 拆分模式
    /// 一致，见 `daemon/server.rs::resolve_proxy_port`/`resolve_device_token`）。
    ///
    /// 【边界：向上查找不把 `$HOME` 本身或更上层当成候选目录，真实部署撞到的 bug】全局配置
    /// `~/.forge/config.toml`（`config/global.rs::forge_home()`）跟工程配置用的是**同一个
    /// 相对路径** `.forge/config.toml`，只是根目录不同——schema 也完全不同（全局是
    /// manager_url/daemon/proxy/sync，工程是 name/images/sync/cache/run）。任何工程只要在
    /// `$HOME` 之下、自己没有显式 `.forge/config.toml`，向上走到 `$HOME` 这一层时，在加这条
    /// 边界之前会把 `~/.forge/config.toml`（全局配置）当成工程配置去解析——`ProjectConfig::
    /// name` 是必填字段，全局配置没有，今天是响亮地报 "missing field name"，但这纯属侥幸，
    /// 不是设计保证：字段一旦重名，或者 `name` 变成有默认值，这里会**静默**把全局配置解析成
    /// 工程配置，同步到一个错误命名的 workspace，不报任何错。这也顺带修了一个更一般的边界
    /// 缺口：没有这条边界，理论上还会一路向上找到 `/Users`、`/`，那本来就不该发生。
    ///
    /// 用跟 `forge_home()` 完全相同的 `dirs::home_dir()` 计算方式做比较，不另起一套判断——
    /// 一旦某个祖先目录等于 `home`，`.forge/config.toml`/`gradlew` 两条探测都不再继续往上走
    /// （`home` 本身也被排除在候选之外，不只是它的上级）。`home` 拿不到时（`dirs::home_dir()`
    /// 返回 `None`）不设边界，退回到原来"一路向上找"的行为——没有能力判断边界在哪里时，
    /// 不该假装有一条边界而悄悄改变行为。
    ///
    /// 【reviewer 实测复现的真实坑，已修：`home` 必须 canonicalize 才能跟 `dir` 在同一基准
    /// 上比较】`start_dir`（因而 `dir`）在生产路径里必然是 canonical 的——`daemon/server.rs::
    /// resolve_project_root` 显式 `canonicalize()`，CLI 那几个调用点用的 `std::env::
    /// current_dir()` 本身也已经是符号链接解析后的路径——但 `dirs::home_dir()` 完全没有
    /// canonicalize。如果用户 `$HOME` 本身途经符号链接（企业机器 home 目录重定向、Linux
    /// `/home` 符号链接到别的挂载点等），`Some(dir) == home` 会一直不命中，循环直接走过
    /// `$HOME` 真实位置那一层不 break，这次刚修的 bug 会原样复现——跟 `watch/engine.rs::
    /// start()` 文档注释里 macOS `/var → /private/var` 那次是同一类坑：两边比较路径，一边
    /// canonicalize 了一边没有。这里对 `home` 做一次 `canonicalize()`，拿不到（比如那个路径
    /// 根本不存在）就退回原始值——不能因为 canonicalize 失败就让这条边界判断整个失效。
    /// 两段式配置解析（docs/design/48 §2.3）：
    /// - Step 1：先用无 `deny_unknown_fields` 的轻量化结构体预提取顶层 `min_forge_version`；
    /// - Step 2：若存在，立即与 `current_version` 做语义版本比对，不足直接报错（零网络）；
    /// - Step 3：执行全量 `toml::from_str::<ProjectConfig>`，遇 `unknown field` 时保留原文并追加升级提示；
    /// - Step 4：幂等追加 `MANDATORY_SYNC_EXCLUDES`。
    pub(crate) fn parse_config_str_with_version(
        raw: &str,
        path_label: &str,
        current_version: &str,
    ) -> Result<Self> {
        if let Ok(header) = toml::from_str::<ProjectConfigVersionHeader>(raw)
            && let Some(min_raw) = header.min_forge_version.as_deref()
        {
            check_project_min_forge_version(min_raw, current_version)?;
        }
        let mut cfg: Self = match toml::from_str(raw) {
            Ok(cfg) => cfg,
            Err(err) => {
                let raw_msg = err.to_string();
                if raw_msg.contains("unknown field") {
                    bail!("解析 {path_label} 失败: {raw_msg}\n{UNKNOWN_FIELD_UPGRADE_HINT}");
                }
                return Err(err).with_context(|| format!("解析 {path_label} 失败"));
            }
        };
        // 规则必须在这个唯一的生产配置入口就正规化：后续所有路径都从同一个 ProjectConfig
        // 取 rules hash、manager config、workspace-init 与本地 GlobSet，不能只在某条 CLI
        // 分支临时排掉 artifact cache。
        cfg.sync.append_mandatory_excludes();
        Ok(cfg)
    }

    fn discover_with_home(start_dir: &Path, home: Option<&Path>) -> Result<(PathBuf, Self)> {
        Self::discover_with_home_and_version(start_dir, home, env!("FORGE_VERSION"))
    }

    fn discover_with_home_and_version(
        start_dir: &Path,
        home: Option<&Path>,
        current_version: &str,
    ) -> Result<(PathBuf, Self)> {
        let home = home.map(|h| h.canonicalize().unwrap_or_else(|_| h.to_path_buf()));
        let home = home.as_deref();
        for dir in start_dir.ancestors() {
            if Some(dir) == home {
                break;
            }
            let candidate = dir.join(".forge").join("config.toml");
            if candidate.is_file() {
                let raw = std::fs::read_to_string(&candidate).with_context(|| format!("读取 {} 失败", candidate.display()))?;
                let path_label = candidate.display().to_string();
                let cfg = Self::parse_config_str_with_version(&raw, &path_label, current_version)?;
                return Ok((dir.to_path_buf(), cfg));
            }
        }
        for dir in start_dir.ancestors() {
            if Some(dir) == home {
                break;
            }
            if dir.join("gradlew").is_file() {
                let mut cfg = Self::gradle_default(dir);
                cfg.sync.append_mandatory_excludes();
                return Ok((dir.to_path_buf(), cfg));
            }
        }
        bail!(
            "在 {} 及其上级目录（不含 $HOME 本身）都没找到 .forge/config.toml 或 gradlew——这里不是一个 forge 工程",
            start_dir.display()
        )
    }

    /// 内置 gradle 约定的默认值。**`images` 表故意留空，不是遗漏**：docs 原话是"内置默认
    /// 镜像声明（registry source，manager policy 可改默认）"，但没有给出具体的镜像名/tag
    /// ——那是 manager 侧的策略，这批不该在 client 里编一个占位镜像名假装解决了这个问题。
    /// 后果：走这条路径时 `resolve_run_image` 会查不到 `run.image` 对应的 key，返回一个
    /// 明确的错误（而不是静默用一个编造的镜像），调用方据此报"未配置镜像"，不是构造出一次
    /// 用不存在的镜像去提交构建的请求。
    fn gradle_default(project_root: &Path) -> Self {
        let name = project_root.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "unknown".to_string());
        Self {
            min_forge_version: None,
            name,
            manager_url: None, // 零配置约定没有（也不可能给）默认 manager 地址——决策 E：必填报错指路，不编占位值
            token: None,
            zero_config: true, tasks: std::collections::HashMap::new(),
            images: HashMap::new(),
            sync: ProjectSyncConfig::default(),
            cache: Vec::new(),
            run: RunConfig { artifacts: vec!["**/build/outputs/**/*.apk".to_string()], ..RunConfig::default() },
            relay: RelayConfig::default(),
            // 零配置约定没有工程可以声明 tags 的地方（没有 .forge/config.toml）——空是唯一
            // 诚实的默认值，不是遗漏。想用 tags 调度就必须显式创建配置文件。
            tags: Vec::new(),
            // 同理：零配置约定没有 .forge/config.toml，也就没有声明工程级钩子的地方。
            hooks: Vec::new(),
            plugins: BTreeMap::new(),
            sync_engine: None,
        }
    }
}

/// `run.image` 是一个查 `images` 表用的 key，不是镜像定义本身——这个函数是唯一做这次查找
/// 的地方，不在 `ProjectConfig` 解析时就做（解析应该只管"TOML 里写的是什么"，这一步是
/// "这份配置内部引用关系对不对"，是语义校验不是语法解析，两者分开便于分别测试）。
///
/// 🔴 2026-09-07 起返回 `Option<&ImageSource>`（docs/design/26 backlog①）：`Ok(None)`
/// 表示"这个工程根本不需要镜像"，是合法的正常结果，不是错误——调用方据此往协议层传
/// `image.source = "none"` / `imageTag = null`（`cli/run.rs::image_request`）。三档判据：
///
/// 1. **显式给定了 key**（`--image` 覆盖，或 `.forge/config.toml` 写了 `[run].image = "..."`
///    ）：老逻辑不变——查不到就是真实的配置错误，硬报错，不允许静默退化成"不用镜像"
///    （用户已经明确表达了"我要用某个镜像"这个意图）。
/// 2. **没给定 key，且 `images` 表非空**：这个工程声明过至少一个镜像，大概率是要用容器的
///    （比如依赖旧隐式约定、只是没显式写 `image = "build"`）——退回旧行为，尝试
///    `default_run_image_key()`（`"build"`），查不到同样硬报错。这一档**保住了任何理论上
///    依赖隐式约定的场景**，不因为新增 `None` 分支而改变任何现有 docker 工程的行为
///    （已用真实配置核实：`acme_android` 显式写了 `image = "build"`，走的是第①档，
///    完全不受这里的改动影响）。
/// 3. **没给定 key，且 `images` 表为空**：这个工程从未声明过任何镜像——host-only 工程的
///    正常形态，返回 `Ok(None)`，不报错。
pub fn resolve_run_image<'a>(cfg: &'a ProjectConfig, override_key: Option<&str>) -> Result<Option<&'a ImageSource>> {
    let key: &str = match override_key.or(cfg.run.image.as_deref()) {
        Some(k) => k,
        None if cfg.images.is_empty() => return Ok(None),
        None => default_run_image_key(),
    };
    cfg.images
        .get(key)
        .map(Some)
        .with_context(|| format!("[run] image = \"{key}\" 在 [images.*] 里找不到对应定义（或走的是内置约定，还没有默认镜像）"))
}

/// `.forge/.gitignore` 的目标内容：**默认全部忽略 + 显式放行**，不是逐条列黑名单。
///
/// 2026-09-02 从黑名单形态（`logs/`、`outputs/` 各一行）改过来——黑名单每加一个新的
/// `.forge/` 产物就要记得回头补一条 ignore 规则，已经因此漏过两次：`range-probe-cache.json`
/// （#57，`cli/pull.rs:318`）和 `state/`（design/20 §7.2 的 outbox，`cli/pull.rs:106`），
/// 而且连 `.forge/.gitignore` 这份文件自己都没被提交过。反过来做之后，任何新增的
/// `.forge/` 下产物天然被 `*` 兜住，不需要有人记得回来补规则。
///
/// 只放行两样：`config.toml`（接入信息，理应提交）和 `.gitignore` 自身（不放行的话这份
/// 白名单规则本身也会被 `*` 吃掉，导致它自己都进不了 git）。
pub const FORGE_GITIGNORE_CONTENT: &str = "\
# .forge/ 下默认全部不进 git：运行期产物（logs/ outputs/ state/）、
# 本机缓存（range-probe-cache.json）都不该提交。
# 只有接入信息（config.toml）和本文件自身需要进仓库。
# ⚠️ 采用【默认忽略 + 白名单放行】而不是逐个列黑名单——
#    黑名单每加一个新产物就要记得补一条，已经因此漏过 range-probe-cache.json 和 state/。
*
!.gitignore
!config.toml
";

/// `repo_relative` 是不是 **forge 自己写进工程、且白名单要求提交** 的接入文件
/// （即 `.forge/.gitignore` 与 `.forge/config.toml` 这两个）。
///
/// 【谁在用、用来回答什么】`gitlocal::GitChangedPaths::has_uncommitted_changes` 拿它把
/// forge 自身的接入文件从"用户有没有未提交改动"里摘出去——**它回答的是用户的问题
/// （"我的代码状态是不是我以为的那样"），不是 `git status` 字面输出是否为空**。
/// 2026-09-16 team-lead 拍板的语义（方案 B）：一个刚 `git init`、用户什么都没碰的新工程，
/// 只因为 forge 自己落了份 `.forge/.gitignore` 就报"有未提交改动"，而又**没有任何提示**
/// 告诉用户为什么、怎么消除 ⇒ 用户很快会不再信这个信号，这个字段就彻底失去排查价值了。
///
/// 🔴 **单一真相源：从 [`FORGE_GITIGNORE_CONTENT`] 的 `!` 行解析，不另写一份名单。**
/// 白名单加一条这里当场跟着多一条；手写第二份名单就会原样重演上面那段文档里已经踩过两次
/// 的坑——`range-probe-cache.json` 和 `state/` 都是"名单漏更新"漏出来的。
///
/// 🔴 **判的是"具体的那两个路径"，不是"某种形状"。** 这一点是 qa 用 §㊸ 判据
/// （"有没有一个更笨的实现也能通过我这条验收"）提前抓出来的：
/// ```text
/// 写成 .startsWith('.')      → 用户真实的 .env / .editorconfig / .github/workflows/*
///                              改动全被藏起来，页面显示"干净"而实际有改动
/// 写成 "不是 .forge/ 就跳过"  → 用户放在 .forge/ 下的任何东西（.forge/notes.txt）也被藏起来
/// ⇒ 两种都是【假阴性】：用户会真的信任这个错误信号，比多报一次脏危险得多。
/// ```
/// 所以这里全程**精确相等**，没有前缀匹配、没有扩展名判断：
/// - `.forge/.gitignore`、`.forge/config.toml` → **放过**（白名单放行的两条）
/// - `.forge/notes.txt` → **不放过**（用户自己放进 `.forge/` 的东西，不是 forge 写的）
/// - `.forge/sub/.gitignore` → **不放过**（只认 `.forge/` 的**直接**子项，`strip_prefix` 之后
///   还剩 `sub/.gitignore`，跟白名单里的 `!` 名字对不上）
/// - `.env`、`.editorconfig`、`.github/workflows/ci.yml` → **不放过**（点文件是用户的代码）
///
/// 参数是**仓库根相对、正斜杠**的路径，即 `git status --porcelain=v2` 给出的形态。
pub fn is_forge_access_path(repo_relative: &str) -> bool {
    let Some(name_in_forge_dir) = repo_relative.strip_prefix(".forge/") else {
        return false;
    };
    FORGE_GITIGNORE_CONTENT
        .lines()
        .filter_map(|line| line.strip_prefix('!'))
        .any(|whitelisted| whitelisted == name_in_forge_dir)
}

/// 判断 `existing` 是不是"旧黑名单形态"（或其子集，允许夹注释）——可以安全整体重写为白名单
/// 形态而不丢用户手改的内容。判据：去掉空行和**真正的注释行**后，剩下的每一行都恰好是
/// `logs/` 或 `outputs/` 之一（不要求两行都在、不要求顺序）——这覆盖了旧代码曾经产出过的
/// 全部历史形态：旧 `ensure_gitignore` 只追加 `outputs/`、旧 `ensure_project_gitignore`
/// 只追加 `logs/`，两个函数各自独立判重、谁先跑到就先写谁，两者都跑过就是两行，顺序取决于
/// 哪个命令先执行。
///
/// 2026-09-02（复核抓到的真缺陷）：**第一版这里不认注释**，只要文件里多一行 `#` 开头的说明
/// 就判定"手改过"、保守不碰——但真实世界里 `.forge/.gitignore` 带注释是常态（旧代码从不产
/// 注释，是人加的；本仓库自己的 `tests/ci-smoke/project/.forge/.gitignore` 就是活例子），
/// 于是这种文件永远迁移不到白名单形态，而且**没有任何提示**（下面 `ensure_forge_gitignore`
/// 已经补上"响"的部分）。现在放宽到：跳过真正的注释行再判断。
///
/// **"真正的注释行"判据（用真实 git 行为验证过，不是凭印象）**：只有一行的**第一个字节**
/// 就是 `#`（`raw.starts_with('#')`，检查前不 trim）才算注释——这是刻意收紧过的边界，
/// 不是"trim 后首字符是 #"这种更宽松的写法：
/// - `  #缩进注释`（`#` 前有空格）**不是**注释：实测 `git status --ignored=matching`
///   对这样一行会把它当成字面 pattern（真的会去匹配一个名字里带空格和 `#` 的路径），
///   跟真正的注释语义完全不同。这种行必须被当成"其它内容"，走保守分支——按更宽松的判据
///   会把它跳过，等于悄悄吞掉一条用户可能真的在用的怪异 pattern。
/// - `foo # 行尾不是注释`（`#` 在行内其它位置）同样**不是**注释：git 的 gitignore 语法里
///   `#` 只在**行首**才是注释标记，行内出现的 `#` 是 pattern 字面内容的一部分（同样已实测
///   验证：整行都参与匹配，不是"# 后面被截断"）。
///
/// 只要跳过注释和空行之后还出现任何其它内容，就判定为"用户已经手改过"，保守不碰——
/// 宁可放过一次没自动升级的旧机器，也不覆盖用户可能特意加的规则（这条方向没有变，
/// 这次只是把"注释"从"其它内容"里正确地摘出去，没有整体放宽）。
fn is_legacy_blacklist_form(existing: &str) -> bool {
    existing
        .lines()
        .filter(|raw| !raw.starts_with('#')) // 先按未 trim 的原始行判断是不是"真正的注释"
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .all(|l| l == "logs/" || l == "outputs/")
}

/// 判断 `existing` 是不是"已经是白名单形态、只是比内置模板多放行了几个文件"——这种文件
/// 语义上已经达到目标（`*` 兜住所有新产物），不需要改写，也**不该报"像是手改过"**。
///
/// 2026-09-17（真实误报）：acme_iOS 工程在 `.forge/.gitignore` 里多加了一行 `!recipe.md`、
/// 顺手改了注释，结构与模板完全相同，但因为不再逐字等于模板，每次 `forge ui` 都打出
/// "不是纯粹的白名单/旧黑名单形态"的警告——一条常年误报的警告会让人对它脱敏，真该响的那次
/// 也会被忽略。
///
/// 判据（跳过行首 `#` 注释与空行之后）：
/// - 第一条规则恰好是 `*`；
/// - 其余每一条都是 `!` 放行规则（混进任何额外的忽略规则就不算，走原来的保守提示分支）；
/// - 内置模板里的每一条 `!` 放行都在（缺 `!config.toml` 会让接入信息被忽略，是真问题，必须响）。
///
/// 只 `trim_end`、不 trim 行首：gitignore 会忽略行尾空格，但行首空格是 pattern 的字面内容。
fn is_whitelist_superset_form(existing: &str) -> bool {
    let mut rules = existing
        .lines()
        .filter(|raw| !raw.starts_with('#'))
        .map(str::trim_end)
        .filter(|l| !l.is_empty());
    if rules.next() != Some("*") {
        return false;
    }
    let mut whitelisted = Vec::new();
    for rule in rules {
        match rule.strip_prefix('!') {
            Some(name) => whitelisted.push(name),
            None => return false,
        }
    }
    FORGE_GITIGNORE_CONTENT
        .lines()
        .filter_map(|line| line.strip_prefix('!'))
        .all(|required| whitelisted.contains(&required))
}

/// [`ensure_forge_gitignore`] 对一份已有内容的处理决定。单独抽成纯函数，是为了让"会不会打
/// 警告"可测——"保守不改 + 警告"与"保守不改 + 静默"在文件内容上完全相同，只看内容的测试
/// 分不出两者（2026-09-17 mutation 实测：去掉白名单超集判据后，只看内容的测试照样全绿）。
#[derive(Debug, PartialEq, Eq)]
enum GitignoreAction {
    /// 已经达到目标（模板原文，或放行了更多文件的白名单）：不写、不提示。
    KeepSilently,
    /// 不存在/空文件/旧黑名单：整体写成模板。
    Write,
    /// 看不懂的手改内容：保守不碰，但提示一次。
    KeepAndWarn,
}

fn classify_forge_gitignore(existing: &str) -> GitignoreAction {
    if existing == FORGE_GITIGNORE_CONTENT || is_whitelist_superset_form(existing) {
        GitignoreAction::KeepSilently
    } else if existing.is_empty() || is_legacy_blacklist_form(existing) {
        GitignoreAction::Write
    } else {
        GitignoreAction::KeepAndWarn
    }
}

/// `pull.rs` 和 `clientlog.rs` 在同一次命令里可能都会调用一次 [`ensure_forge_gitignore`]
/// （比如一次不带 `--dir` 的 `forge pull`：`clientlog::init()` 先经 `log_dir()` 调一次，
/// `pull::run_inner` 自己又调一次）——按进程去重，避免对着同一份"手改过的文件"在同一条命令
/// 里连打两遍一模一样的提示。保证「这次运行至少响一次」，不保证「每次调用都响」，跟函数本身
/// "再次调用不会重复写文件"的幂等语义一致。
static GITIGNORE_LEFT_UNTOUCHED_WARNED: std::sync::Once = std::sync::Once::new();

/// `.forge/.gitignore`：默认全部忽略 + 白名单放行（[`FORGE_GITIGNORE_CONTENT`]）。这是
/// `cli/pull.rs::ensure_gitignore`（只追加 `outputs/`）和 `clientlog.rs::ensure_project_gitignore`
/// （只追加 `logs/`）合并后的共享实现——两处黑名单各自只管自己那一行，没人管的
/// `range-probe-cache.json`/`state/` 因此漏进了 git（见上面 [`FORGE_GITIGNORE_CONTENT`] 的说明）。
///
/// 幂等、不覆盖用户手改内容：
///
/// - 已经是目标内容 → 不写（避免无意义的 mtime 变化）。
/// - 已经是白名单形态、只是额外放行了几个文件（[`is_whitelist_superset_form`]）→ 不写、不提示。
/// - 文件不存在（或存在但是空文件/只有空行）→ 直接写出目标内容（新工程首次接入 forge 的路径）。
/// - 内容能被 [`is_legacy_blacklist_form`] 识别为旧黑名单（或其子集，允许夹注释）→ 整体
///   重写为白名单。
/// - 其它任何内容（用户已经手改过）→ 保守不动，但**不再是纯静默**：`eprintln!` 一行提示
///   （2026-09-02 复核抓到的真缺陷，见 [`is_legacy_blacklist_form`] 上面的说明——本仓库自己
///   的 `tests/ci-smoke/project/.forge/.gitignore` 曾经就是"手改带注释 → 判定手改过 →
///   保守不碰 → 静默 `Ok(())` → `.forge/state/` 一直没被忽略、也没人知道为什么"的活例子）。
///
/// **为什么用 `eprintln!` 而不是 `tracing::warn!`/`tracing::debug!`**：这个函数的两个调用点
/// 里，`clientlog.rs::log_dir()` 那一处是在 `clientlog::init()` **搭 tracing 订阅者的过程
/// 之中**被调用的（`init()` 先 `log_dir()` 拿路径，再 `tracing_subscriber::registry()...init()`
/// 才真正装订阅者）——这个时间点上**还没有全局订阅者**，此刻发的 `tracing::warn!` 会被直接
/// 丢弃，跟"发了但没人听到"没有区别，看起来修好了、实际这一个调用点仍然静默。`eprintln!`
/// 不经过 tracing，不依赖订阅者是否已装好，两个调用点都保证可见——这也是本仓库
/// `cli/capabilities.rs:21` 已经在用的同一套"基础设施提示不能依赖可能还没就绪的日志系统"
/// 的做法，不是这里新发明的风格。
///
/// 读取失败（文件存在但不是 `NotFound`，比如非法 UTF-8）会报错中止，不会把这种情况当成
/// "空文件"静默覆盖——这是从 `cli/pull.rs` 旧实现继承下来的、已经被 reviewer 抓过一次的
/// 教训：覆盖写入前必须能证明"这个文件原本就是空的/不存在"，读取失败不构成这个证明。
pub fn ensure_forge_gitignore(project_root: &Path) -> Result<()> {
    let dir = project_root.join(".forge");
    let path = dir.join(".gitignore");
    let existing = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => {
            return Err(err).with_context(|| {
                format!(
                    "读取 {} 失败（不是文件不存在，不能假装是空文件覆盖写入）",
                    path.display()
                )
            });
        }
    };

    match classify_forge_gitignore(&existing) {
        GitignoreAction::KeepSilently => return Ok(()), // 已经达到目标，不重复写
        GitignoreAction::Write => {}
        GitignoreAction::KeepAndWarn => {
            // 用户已经手改过内容，保守不碰——但这个分支曾经是纯静默的真缺陷（见函数文档），
            // 现在至少让这次运行响一次。
            GITIGNORE_LEFT_UNTOUCHED_WARNED.call_once(|| {
                eprintln!(
                    "⚠️  {} 不是纯粹的白名单/旧黑名单形态（像是手改过），未自动升级为白名单——\n    \
                     新增的 .forge/ 运行期产物（outputs/、logs/、state/、range-probe-cache.json 等）\n    \
                     可能会被 git 跟踪，建议手动核对/迁移这个文件。",
                    path.display()
                );
            });
            return Ok(());
        }
    }

    std::fs::create_dir_all(&dir).with_context(|| format!("创建 {} 失败", dir.display()))?;
    std::fs::write(&path, FORGE_GITIGNORE_CONTENT)
        .with_context(|| format!("写入 {} 失败", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("forge-client-test-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn discover_finds_forge_config_from_a_nested_subdirectory() {
        let root = temp_dir("discover-nested");
        std::fs::create_dir_all(root.join(".forge")).unwrap();
        std::fs::write(
            root.join(".forge/config.toml"),
            r#"
name = "acme-app"
tags = ["macos", "acme-app-ios"]

[images.build]
source = "dockerfile"
dockerfile = "docker/Dockerfile"

[sync]
exclude = [".git/", "**/build/"]

[[cache]]
volume = "forge-cache-acme"
mount = "/gradle-cache"

[run]
image = "build"
user = "1000:1000"
artifacts = ["**/build/outputs/**/*.apk"]

[relay]
enabled = true
"#,
        )
        .unwrap();
        let nested = root.join("main/src/kotlin");
        std::fs::create_dir_all(&nested).unwrap();

        let (found_root, cfg) = ProjectConfig::discover(&nested).expect("应该能从子目录向上找到配置");
        assert_eq!(found_root, root);
        assert_eq!(cfg.name, "acme-app");
        assert_eq!(cfg.run.user, "1000:1000");
        assert!(cfg.relay.enabled, "[relay] enabled = true 应该被正确解析出来");
        // docs/design/26 阶段 1（①）：tags 是顶层字段（跟 relay 同一层级，不在 [run] 表里），
        // 真实 TOML 往返解析出来，不只是结构体定义里加了字段。
        assert_eq!(cfg.tags, vec!["macos".to_string(), "acme-app-ios".to_string()], "顶层 tags 应该被正确解析出来");
        assert_eq!(cfg.cache, vec![CacheMount { volume: "forge-cache-acme".to_string(), mount: "/gradle-cache".to_string() }]);
        for pattern in MANDATORY_SYNC_EXCLUDES {
            assert!(cfg.sync.exclude.iter().any(|actual| actual == pattern), "discover 后的 raw sync rules 必须带内置规则: {pattern}");
        }
        match cfg.images.get("build") {
            Some(ImageSource::Dockerfile { dockerfile, context }) => {
                assert_eq!(dockerfile, "docker/Dockerfile");
                assert!(context.is_none(), "没写 context 时应该是 None，不是编一个推导值");
            }
            other => panic!("期望 Dockerfile 变体: {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 🔴 【reviewer 复核抓出的真实坑，qa 最小复现证实，2026-09-06】TOML 表的作用域直到
    /// 下一个 `[table]` 头才结束，跟前后有没有空行无关——把 `tags = [...]` 误写在
    /// `[relay]` 表**之后**，它会被解析成 `RelayConfig` 的未知字段，而不是顶层
    /// `ProjectConfig.tags`。这条测试钉住"这个错误现在会被明确拒绝"：`RelayConfig` 加了
    /// `#[serde(deny_unknown_fields)]` 之后，这种写法必须报错，不能再像之前那样静默
    /// 变成空 tags（用户以为配了、实际上完全没生效，还不报任何错）。
    #[test]
    fn tags_placed_after_the_relay_table_is_rejected_not_silently_swallowed() {
        let toml = "name = \"demo\"\n[relay]\nenabled = true\n\ntags = [\"macos\"]\n";
        let result: std::result::Result<ProjectConfig, _> = toml::from_str(toml);
        assert!(
            result.is_err(),
            "tags 写在 [relay] 表之后应该被 deny_unknown_fields 拒绝，不能静默解析成功且丢掉 tags"
        );
    }

    /// 上一条的反证：写在 `[relay]` 表**之前**（正确位置）必须继续正常工作——加
    /// `deny_unknown_fields` 不能误伤这条本来就对的写法。
    #[test]
    fn tags_placed_before_the_relay_table_parses_correctly() {
        let toml = "name = \"demo\"\ntags = [\"macos\"]\n\n[relay]\nenabled = true\n";
        let cfg: ProjectConfig = toml::from_str(toml).expect("tags 写在 [relay] 之前应该正常解析");
        assert_eq!(cfg.tags, vec!["macos".to_string()]);
        assert!(cfg.relay.enabled);
    }

    /// `deny_unknown_fields` 加到子结构体上是为了让"字段放错表"这类错误报错，不能连带误伤
    /// 正常拼写的合法配置——用 qa 给的最小复现里"正确写法"那一半的完整版（含 relay/cache/
    /// run/images 全部子结构体各自的合法字段），确认没有一个被误判为"未知字段"。
    #[test]
    fn deny_unknown_fields_on_sub_structs_does_not_reject_legitimate_known_fields() {
        let toml = r#"
name = "demo"
tags = ["macos"]

[images.build]
source = "registry"
image = "img:latest"

[sync]
exclude = [".git/"]

[[cache]]
volume = "v1"
mount = "/m1"

[run]
image = "build"
user = "1000:1000"
network = "host"
artifacts = ["**/*.apk"]

[relay]
enabled = true
"#;
        let result: std::result::Result<ProjectConfig, _> = toml::from_str(toml);
        assert!(result.is_ok(), "全部合法字段的配置不应该被 deny_unknown_fields 误伤: {result:?}");
    }

    /// 【reviewer 指出的覆盖缺口】上一条测试只验证了"从嵌套子目录向上找"这条路径——
    /// `Path::ancestors()` 的第一个元素就是路径本身，"当前目录本身就是工程根"理论上是这个
    /// 实现已经正确处理的最简单情形，但之前没有专门测试钉住它，补上。
    #[test]
    fn discover_finds_forge_config_when_start_dir_is_the_project_root_itself() {
        let root = temp_dir("discover-at-root");
        std::fs::create_dir_all(root.join(".forge")).unwrap();
        std::fs::write(root.join(".forge/config.toml"), "name = \"at-root\"\n").unwrap();

        let (found_root, cfg) = ProjectConfig::discover(&root).expect("应该能在起始目录本身找到配置，不需要真的有子目录可以向上走");
        assert_eq!(found_root, root);
        assert_eq!(cfg.name, "at-root");
        assert!(!cfg.relay.enabled, "没写 [relay] 时应该默认关闭，不是意外打开一个改变网络拓扑的开关");
        assert!(cfg.tags.is_empty(), "没写 tags 时应该默认空，不是意外附带某个调度限制");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn discover_falls_back_to_gradle_convention_when_only_gradlew_exists() {
        let root = temp_dir("discover-gradle");
        std::fs::write(root.join("gradlew"), "#!/bin/sh\n").unwrap();
        let nested = root.join("main");
        std::fs::create_dir_all(&nested).unwrap();

        let (found_root, cfg) = ProjectConfig::discover(&nested).expect("应该能通过 gradlew 探测到内置约定");
        assert_eq!(found_root, root);
        assert_eq!(cfg.name, root.file_name().unwrap().to_string_lossy());
        let mut expected = vec![".git", ".git/**", "**/build/**", ".gradle/**", ".kotlin/**"]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
        expected.extend(MANDATORY_SYNC_EXCLUDES.iter().map(|pattern| (*pattern).to_string()));
        assert_eq!(cfg.sync.exclude, expected);
        assert_eq!(cfg.run.artifacts, vec!["**/build/outputs/**/*.apk"]);
        assert!(cfg.images.is_empty(), "内置约定没有默认镜像定义，不该编一个假的");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 这条测试锁定的是 `default_exclude()` 函数文档注释里说的那个真实 bug 的修复——不是
    /// "值等不等于某个字符串数组"（上面那条测试已经测过），是"拿这些字符串真的去构建
    /// `globset::GlobSet` 之后，nested 路径会不会被正确排除"。用文档原来给的字面值
    /// （`.git/`/`.gradle/`/`.kotlin/`，没有 `**` 后缀）会让这条测试失败——那正是这次要修的
    /// 问题，用实测 `globset` 行为固定住，不让它无声回归。
    #[test]
    fn default_exclude_actually_matches_nested_paths_via_globset() {
        let mut builder = globset::GlobSetBuilder::new();
        for pattern in default_exclude() {
            builder.add(globset::Glob::new(&pattern).expect("默认 exclude 模式应该都是合法 glob"));
        }
        let set = builder.build().expect("默认 exclude 应该能构建出合法的 GlobSet");

        for should_match in [".git", ".git/HEAD", ".git/objects/ab/cdef", "main/build/outputs/apk/x.apk", "build/output.bin", ".gradle/caches/x", ".kotlin/sessions/y", ".xcode.env.local"] {
            assert!(set.is_match(should_match), "默认 exclude 应该排除 {should_match}，但没有匹配上——回到了文档字面值的老问题");
        }
        for should_not_match in ["main/src/Foo.kt", "gradlew", "README.md", ".xcode.env"] {
            assert!(!set.is_match(should_not_match), "默认 exclude 不应该误伤正常源码文件 {should_not_match}");
        }
    }

    #[test]
    fn discover_errors_when_neither_config_nor_gradlew_exists() {
        let root = temp_dir("discover-none");
        let result = ProjectConfig::discover(&root);
        assert!(result.is_err(), "既没有 .forge/config.toml 也没有 gradlew，应该明确报错，不是猜一个默认工程");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 【deploy-runner 真实部署发现的真实 bug，回归测试】全局配置 `~/.forge/config.toml`
    /// 跟工程配置用的是同一个相对路径 `.forge/config.toml`——任何工程在 `$HOME` 之下、自己
    /// 没有 `.forge/config.toml` 时，向上找到 `$HOME` 这一层不该把全局配置当工程配置解析。
    /// 用测试自己构造的临时目录模拟"$HOME"这个层级关系，不碰真实用户主目录——写进去的
    /// TOML 内容特意模拟真实全局配置的形状（`config/global.rs::GlobalConfig`，没有 `name`
    /// 字段）：边界失效时，`discover_with_home` 会尝试把它解析成 `ProjectConfig` 并报
    /// "missing field name"；边界生效后应该正常报"两者都没找到"（工程目录自己也没有
    /// gradlew）。
    #[test]
    fn discover_with_home_does_not_treat_the_global_config_as_a_project_config() {
        // `.canonicalize()`——`temp_dir()` 在 macOS 上落在 `/var/...`（`/var` 本身是到
        // `/private/var` 的符号链接），跟生产路径里 `start_dir` 必然 canonical 这个前提
        // 保持一致（见 `discover_with_home` 里对 `home` 做 canonicalize 那条注释），否则
        // 这条测试会因为"两边恰好都没 canonicalize、字符串巧合相等"而通过，测不出真正的
        // 边界判断逻辑。
        let fake_home = temp_dir("discover-home-boundary").canonicalize().expect("canonicalize 临时目录失败");
        std::fs::create_dir_all(fake_home.join(".forge")).unwrap();
        std::fs::write(fake_home.join(".forge/config.toml"), "manager_url = \"https://example.invalid\"\n").unwrap();

        let nested = fake_home.join("a/b/c");
        std::fs::create_dir_all(&nested).unwrap();

        let result = ProjectConfig::discover_with_home(&nested, Some(&fake_home));
        assert!(result.is_err(), "$HOME/.forge/config.toml 是全局配置，不应该被当成工程配置解析出一个 Ok 结果：{result:?}");
        let err_text = format!("{:#}", result.unwrap_err());
        assert!(
            !err_text.contains("missing field"),
            "报错文案里如果出现 'missing field'，说明边界没生效，代码真的尝试把全局配置解析成了 ProjectConfig：{err_text}"
        );

        let _ = std::fs::remove_dir_all(&fake_home);
    }

    /// 上一条测试证明了"不会误解析"，这条补上"边界之后仍然能正确退化到 gradlew 约定"——
    /// `docs/client/01`「零配置接入」的路径：工程在 `$HOME` 下、自己没有 `.forge/config.toml`，
    /// 但有 `gradlew`，仍然应该走内置约定成功，不能因为加了 `$HOME` 边界就连 gradlew 探测
    /// 也被误伤（这正是原 bug 打断的那条路径——第一轮循环先在 `$HOME` 命中/报错，根本走不到
    /// 找 gradlew 那个分支）。
    #[test]
    fn discover_with_home_still_falls_back_to_gradlew_below_home_boundary() {
        // 同上一条测试的理由：canonicalize 一下，跟生产路径里 start_dir 必然 canonical 的
        // 前提保持一致。
        let fake_home = temp_dir("discover-home-boundary-gradlew").canonicalize().expect("canonicalize 临时目录失败");
        std::fs::create_dir_all(fake_home.join(".forge")).unwrap();
        std::fs::write(fake_home.join(".forge/config.toml"), "manager_url = \"https://example.invalid\"\n").unwrap();

        let project_root = fake_home.join("projects/acme-app");
        std::fs::create_dir_all(&project_root).unwrap();
        std::fs::write(project_root.join("gradlew"), "#!/bin/sh\n").unwrap();
        let nested = project_root.join("main/src");
        std::fs::create_dir_all(&nested).unwrap();

        let (found_root, cfg) = ProjectConfig::discover_with_home(&nested, Some(&fake_home))
            .expect("工程自己没有 .forge/config.toml 但有 gradlew，应该正常退化到内置约定，不该被 $HOME 边界连累");
        assert_eq!(found_root, project_root);
        assert_eq!(cfg.name, "acme-app");

        let _ = std::fs::remove_dir_all(&fake_home);
    }

    /// `home` 拿不到（`dirs::home_dir()` 返回 `None`）时不该设边界——退回原来"一路向上找"
    /// 的行为，不能因为"判断不出边界在哪"就假装有一条边界，从而让一个本该成功的探测失败。
    #[test]
    fn discover_with_home_falls_back_to_unbounded_search_when_home_is_unknown() {
        let root = temp_dir("discover-home-unknown");
        std::fs::create_dir_all(root.join(".forge")).unwrap();
        std::fs::write(root.join(".forge/config.toml"), "name = \"no-home\"\n").unwrap();
        let nested = root.join("x/y");
        std::fs::create_dir_all(&nested).unwrap();

        let (found_root, cfg) = ProjectConfig::discover_with_home(&nested, None).expect("home 未知时应该退回不设边界的向上查找");
        assert_eq!(found_root, root);
        assert_eq!(cfg.name, "no-home");

        let _ = std::fs::remove_dir_all(&root);
    }
    /// 【unix-only】这条验的是「$HOME 本身是软链」这一情形下的 canonicalize 行为——软链是
    /// unix 文件语义，Windows 上没有对应实现（等价情形是 junction / 目录符号链接，且需要额外
    /// 权限），属于 docs/design/34 §5.2 的 Windows 原生验收范围。
    ///
    /// 【reviewer 实测复现的真实坑，回归测试】`dirs::home_dir()` 拿到的 `$HOME` 如果本身
    /// 途经符号链接（企业机器 home 目录重定向、Linux `/home` 符号链接到别的挂载点），而
    /// `start_dir`（生产路径里必然 canonical，见 `discover_with_home` 的文档注释）已经解析
    /// 到了符号链接指向的真实位置，`Some(dir) == home` 在没有 canonicalize 之前永远不命中，
    /// 边界形同虚设——今天刚修的"全局配置被当工程配置解析"会原样复现。这里用一个真实符号
    /// 链接模拟这个场景：`home_via_symlink` 是指向 `real_home` 的链接，`nested` 走的是
    /// `real_home` 的真实（canonical）路径——不用碰真实 `$HOME`。
    #[test]
    #[cfg(unix)]
    fn discover_with_home_canonicalizes_home_when_it_is_reached_through_a_symlink() {
        // canonicalize `base`（理由同上面几条测试：`temp_dir()` 在 macOS 上落在 `/var/...`，
        // `/var` 本身就是符号链接，不 canonicalize 的话 `nested` 就不是真正意义上的
        // "canonical start_dir"，测不出这条测试真正要测的东西）——注意这跟下面故意保留
        // 未 canonicalize 的 `home_via_symlink` 是两回事，不要一起处理掉。
        let base = temp_dir("discover-home-symlink").canonicalize().expect("canonicalize 临时目录失败");
        let real_home = base.join("real-home");
        std::fs::create_dir_all(real_home.join(".forge")).unwrap();
        std::fs::write(real_home.join(".forge/config.toml"), "manager_url = \"https://example.invalid\"\n").unwrap();

        let home_via_symlink = base.join("home-symlink");
        std::os::unix::fs::symlink(&real_home, &home_via_symlink).expect("创建符号链接失败");

        // `nested` 故意走 `real_home` 的真实路径，不是符号链接那一头——模拟生产路径里
        // `start_dir` 已经被调用方 canonicalize 过（`daemon/server.rs::resolve_project_root`）
        // 或者本来就是 `std::env::current_dir()` 给出的、内核已解析过符号链接的路径。
        let nested = real_home.join("a/b/c");
        std::fs::create_dir_all(&nested).unwrap();

        // 传进去的 `home` 是符号链接那一头（模拟 `dirs::home_dir()` 没做 canonicalize 的
        // 原始返回值）——修复前，这里会因为字符串不相等而漏判边界。
        let result = ProjectConfig::discover_with_home(&nested, Some(&home_via_symlink));
        assert!(
            result.is_err(),
            "home 途经符号链接时，边界依然应该生效——不应该把 real_home/.forge/config.toml（全局配置）当成工程配置解析出 Ok：{result:?}"
        );
        let err_text = format!("{:#}", result.unwrap_err());
        assert!(
            !err_text.contains("missing field"),
            "报错文案里如果出现 'missing field'，说明 home 没有被 canonicalize，边界没生效：{err_text}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 🔴 【这条测试的语义 2026-09-07 被反转，触发 §㊱：改测试语义的人不能是唯一看过这个
    /// 改动的人，已发给 reviewer 复核】旧版本断言"images 表为空 + 默认 key ⇒ 必须报错"——
    /// 那正是 docs/design/26 backlog① 要推翻的行为：一个完全不用容器的 host-only 工程，
    /// 被逼着声明一个永远用不到的 `[images.build]`（违反准则5）。新语义：**没人显式要求
    /// 用某个镜像、且这个工程压根没声明过任何镜像**时，`resolve_run_image` 必须返回
    /// `Ok(None)`（"这个工程不需要镜像"），不是报错。真正的"key 缺失"错误场景挪到下面
    /// `resolve_run_image_errors_clearly_when_an_explicitly_requested_key_is_missing`。
    #[test]
    fn resolve_run_image_returns_none_when_project_declares_no_images_and_none_requested() {
        let cfg = ProjectConfig {
            min_forge_version: None,
            manager_url: None,
            token: None,
            name: "x".to_string(),
            zero_config: false, tasks: std::collections::HashMap::new(),
            images: HashMap::new(),
            sync: ProjectSyncConfig::default(),
            cache: Vec::new(),
            run: RunConfig::default(), // image = None，images 表也是空的——host-only 工程
            relay: RelayConfig::default(),
            tags: Vec::new(),
            hooks: Vec::new(),
            plugins: BTreeMap::new(),
            sync_engine: None,
        };
        let result = resolve_run_image(&cfg, None);
        assert_eq!(result.unwrap(), None, "没有任何镜像声明、也没人显式要求用某个镜像时，应该是'不需要镜像'而不是报错");
    }

    /// 与上一条分工：上一条验证"零镜像声明 ⇒ 合法的 None"，这一条验证"用户已经显式表达了
    /// 要用某个镜像（`--image` 或 `[run].image`），但那个 key 查不到"仍然必须是真实的
    /// 配置错误——不能因为新增了 None 分支就连这条也一并放行。
    #[test]
    fn resolve_run_image_errors_clearly_when_an_explicitly_requested_key_is_missing() {
        let cfg = ProjectConfig {
            min_forge_version: None,
            manager_url: None,
            token: None,
            name: "x".to_string(),
            zero_config: false, tasks: std::collections::HashMap::new(),
            images: HashMap::new(),
            sync: ProjectSyncConfig::default(),
            cache: Vec::new(),
            run: RunConfig { image: Some("build".to_string()), ..RunConfig::default() },
            relay: RelayConfig::default(),
            tags: Vec::new(),
            hooks: Vec::new(),
            plugins: BTreeMap::new(),
            sync_engine: None,
        };
        let result = resolve_run_image(&cfg, None);
        assert!(result.is_err(), "显式指定的 key 在 images 表里找不到时应该明确报错，不是 panic、不是返回垃圾值、也不是静默退化成 None");

        // CLI --image 覆盖同理：显式给的 key 查不到，即使 images 表非空也要报错，不能因为
        // "非空表 ⇒ 有的用" 就悄悄换成表里随便一个。
        let mut images = HashMap::new();
        images.insert("build".to_string(), ImageSource::Registry { image: "img:build".to_string() });
        let cfg2 = ProjectConfig { images, ..cfg };
        assert!(resolve_run_image(&cfg2, Some("nonexistent")).is_err());
    }

    #[test]
    fn resolve_run_image_respects_cli_override() {
        let mut images = HashMap::new();
        images.insert("build".to_string(), ImageSource::Registry { image: "img:build".to_string() });
        images.insert("test".to_string(), ImageSource::Registry { image: "img:test".to_string() });
        let cfg = ProjectConfig { min_forge_version: None, name: "x".to_string(), manager_url: None, token: None, zero_config: false, tasks: std::collections::HashMap::new(), images, sync: ProjectSyncConfig::default(), cache: Vec::new(), run: RunConfig::default(), relay: RelayConfig::default(), tags: Vec::new(), hooks: Vec::new(), plugins: BTreeMap::new(), sync_engine: None };

        // images 表非空 + 没有显式 key ⇒ 判据②：退回旧隐式约定试 "build"，不是 None
        // （§㊱ 反转的是"零镜像声明"那一档，不是这一档——这条覆盖的正是"保住依赖隐式
        // 约定的场景"这句话本身）。
        let default = resolve_run_image(&cfg, None).unwrap();
        assert_eq!(default, Some(&ImageSource::Registry { image: "img:build".to_string() }));

        let overridden = resolve_run_image(&cfg, Some("test")).unwrap();
        assert_eq!(overridden, Some(&ImageSource::Registry { image: "img:test".to_string() }));
    }

    /// 回归：`.forge/` 根级控制文件保留，但其子目录不是构建输入。最初只排 outputs/logs，iOS
    /// 的 artifact-cache 后来新增时漏掉了 578,439,680B 白传；此处用从未登记过的 future-cache
    /// 目录验证规则按目录边界默认拒绝，而不是又靠谁记得加一个名字。
    #[test]
    fn forge_own_directory_is_always_excluded_even_when_project_overrides_exclude() {
        // 故意模拟 acme-app：工程自定义 exclude 时仍不能把 Forge 自己的运行期状态传给 runner。
        let sync = ProjectSyncConfig {
            exclude: vec![".git".into(), ".git/**".into(), "**/build/**".into()],
            ..Default::default()
        };
        let set = sync.build_exclude_globset().expect("应该能构建出合法的 GlobSet");
        for p in [
            ".forge/outputs/acme_4.22.0_debug.apk",
            ".forge/logs/job_abc123.log",
            ".forge/artifact-cache/sha256-leaf",
            ".forge/future-cache/payload.bin",
            ".forge/range-probe-cache.json",
        ] {
            assert!(set.is_match(p), "`.forge/` 运行期状态必须被排除，实际漏了: {p}");
        }
        for p in [".forge/config.toml", ".forge/.gitignore", "main/src/main/java/com/example/acme/app/DemoApplication.kt", "settings.gradle"] {
            assert!(!set.is_match(p), "根级控制文件或正常源码不该被误伤: {p}");
        }
    }

    #[test]
    fn build_exclude_globset_matches_default_exclude_patterns() {
        let sync = ProjectSyncConfig::default();
        let set = sync.build_exclude_globset().expect("默认 exclude 应该能构建出合法的 GlobSet");

        assert!(set.is_match(".git/objects/ab/cdef"));
        assert!(set.is_match("main/build/outputs/apk/x.apk"));
        assert!(!set.is_match("main/src/Foo.kt"));
    }

    #[test]
    fn materialized_byte_budget_accepts_units_and_round_trips() {
        let cfg: ProjectConfig = toml::from_str("name = 'x'\n[sync]\nmax_materialized_bytes = '12MiB'\n").unwrap();
        assert_eq!(cfg.sync.max_materialized_bytes, 12 * 1024 * 1024);
        let serialized = toml::to_string(&cfg).unwrap();
        assert!(serialized.contains("max_materialized_bytes = \"12582912B\""));
        for value in ["1GiB", "2MiB", "3KiB", "4B", "5"] {
            let raw = format!("name = 'x'\n[sync]\nmax_materialized_bytes = '{value}'\n");
            assert!(toml::from_str::<ProjectConfig>(&raw).is_ok(), "合法单位应可解析: {value}");
        }
    }

    #[test]
    fn materialized_byte_budget_rejects_unknown_units() {
        let raw = "name = 'x'\n[sync]\nmax_materialized_bytes = '1TB'\n";
        assert!(toml::from_str::<ProjectConfig>(raw).is_err());
    }

    #[test]
    fn build_exclude_globset_rejects_an_invalid_glob_pattern_instead_of_panicking() {
        let sync = ProjectSyncConfig {
            exclude: vec!["[".to_string()],
            ..Default::default()
        };
        let result = sync.build_exclude_globset();
        assert!(result.is_err(), "非法 glob 模式应该报错，不能 panic 或者被静默忽略");
    }

    /// 【T3，docs/design/16 §5.3】决策 E 的必填语义三连：
    /// ① 有值 → 用之；② 缺失 → 报错文案含精确指路（分零配置/有配置文件两种）；
    /// ③ `GlobalConfig` 无 manager_url 字段后，残留该行的全局配置仍可解析（serde 忽略未知字段，
    /// 不炸也不再被读）。③的落点在 global.rs，这里测①②。
    #[test]
    fn resolve_manager_url_uses_project_config_when_present() {
        let cfg = ProjectConfig {
            min_forge_version: None,
            name: "x".to_string(),
            manager_url: Some("https://forge.example.com".to_string()),
            token: None,
            zero_config: false, tasks: std::collections::HashMap::new(),
            images: HashMap::new(),
            sync: ProjectSyncConfig::default(),
            cache: Vec::new(),
            run: RunConfig::default(),
            relay: RelayConfig::default(),
            tags: Vec::new(),
            hooks: Vec::new(),
            plugins: BTreeMap::new(),
            sync_engine: None,
        };
        assert_eq!(resolve_manager_url(&cfg).unwrap(), "https://forge.example.com");
    }

    #[test]
    fn resolve_manager_url_errors_with_precise_guidance_when_missing() {
        // 有配置文件的工程：指路"写进 .forge/config.toml 并提交"。
        let cfg = ProjectConfig {
            min_forge_version: None,
            name: "x".to_string(),
            manager_url: None,
            token: None,
            zero_config: false, tasks: std::collections::HashMap::new(),
            images: HashMap::new(),
            sync: ProjectSyncConfig::default(),
            cache: Vec::new(),
            run: RunConfig::default(),
            relay: RelayConfig::default(),
            tags: Vec::new(),
            hooks: Vec::new(),
            plugins: BTreeMap::new(),
            sync_engine: None,
        };
        let err = format!("{:#}", resolve_manager_url(&cfg).unwrap_err());
        assert!(err.contains("manager_url"), "文案必须点名缺的字段: {err}");
        assert!(err.contains("config.toml") && err.contains("提交"), "文案必须指路写进配置并提交: {err}");

        // 空白串等于没配（不允许"看起来配了"的假值通过）。
        let blank = ProjectConfig { manager_url: Some("   ".to_string()), ..cfg };
        assert!(resolve_manager_url(&blank).is_err(), "空白 manager_url 应按缺失报错");
    }

    #[test]
    fn resolve_manager_url_errors_differently_for_zero_config_gradle_convention() {
        let cfg = ProjectConfig {
            min_forge_version: None,
            name: "x".to_string(),
            manager_url: None,
            token: None,
            zero_config: true, tasks: std::collections::HashMap::new(),
            images: HashMap::new(),
            sync: ProjectSyncConfig::default(),
            cache: Vec::new(),
            run: RunConfig::default(),
            relay: RelayConfig::default(),
            tags: Vec::new(),
            hooks: Vec::new(),
            plugins: BTreeMap::new(),
            sync_engine: None,
        };
        let err = format!("{:#}", resolve_manager_url(&cfg).unwrap_err());
        assert!(err.contains("零配置"), "零配置路径应点名约定本身不含 manager: {err}");
        assert!(err.contains("创建 .forge/config.toml"), "零配置路径应指路创建配置文件: {err}");
    }

    // ---- ensure_forge_gitignore：合并自旧 cli/pull.rs::ensure_gitignore（只追加 outputs/）
    // 和旧 clientlog.rs::ensure_project_gitignore（只追加 logs/）之后的共享实现，白名单形态。

    // ---- is_forge_access_path：判"这个路径是不是 forge 自己写进工程的接入文件"，
    // 唯一消费者是 `gitlocal::GitChangedPaths::has_uncommitted_changes`（方案 B，2026-09-16）。

    /// 🔴 **这条测的是"判的是具体路径、不是形状"** —— 也就是 qa 用 §㊸ 判据提前抓出来的那个
    /// 更笨的实现能不能骗过验收：`.startsWith('.')` 会连用户的 `.env` 一起放过（**假阴性**，
    /// 页面显示"干净"而实际有改动），"跳过整个 `.forge/` 前缀"会放过用户自己放进 `.forge/`
    /// 的东西。下面每一条反例都对应其中一种粗糙写法。
    #[test]
    fn is_forge_access_path_matches_exactly_two_paths_not_a_shape() {
        // 放行：白名单（`FORGE_GITIGNORE_CONTENT` 的 `!` 行）里的那两条。
        for p in [".forge/.gitignore", ".forge/config.toml"] {
            assert!(is_forge_access_path(p), "{p} 是 forge 写进工程的接入文件，应放行");
        }
        // 不放行：**用户的**点文件与点目录（`.startsWith('.')` 的写法会在这里露馅）。
        for p in [".env", ".editorconfig", ".github/workflows/ci.yml", ".forge-plugin/x", ".forgery.txt"] {
            assert!(!is_forge_access_path(p), "{p} 是用户的代码，不能因为'以点开头'被放过");
        }
        // 不放行：`.forge/` 下**非白名单**的东西（"跳过整个 .forge/ 前缀"的写法会在这里露馅）。
        for p in [".forge/notes.txt", ".forge/sub/.gitignore", ".forge/sub/config.toml", ".forge/logs/job_x.log", ".forge/config.toml.bak", ".forge"] {
            assert!(!is_forge_access_path(p), "{p} 不是白名单里那两个具体路径，不能放过");
        }
        // 不放行：同名但不在 `.forge/` 下（避免"只要 basename 对就放过"的写法）。
        for p in ["config.toml", ".gitignore", "sub/.forge/config.toml", "other/config.toml"] {
            assert!(!is_forge_access_path(p), "{p} 不在工程根的 .forge/ 下，不能放过");
        }
    }

    /// 把白名单的**条数**钉住：`is_forge_access_path` 是从 [`FORGE_GITIGNORE_CONTENT`] 的 `!`
    /// 行解析出来的，所以白名单里悄悄多一条 `!xxx`，`has_uncommitted_changes` 就会跟着多放过
    /// 一类路径——**而这个扩散不会有任何东西报错**。
    ///
    /// ⚠️ 这条不是"重复验证上面的实现"（那是 §㊸ 说的重复覆盖）：它守的是**新增白名单条目时的
    /// 一次显式确认**。加第三条 `!` 行会让这条红，逼改的人回答一句"它该不该从'用户有没有未提交
    /// 改动'里也排除掉"。上面那种目录型条目（`!hooks/`）还会顺带暴露一个真问题：解析出来的是
    /// `hooks/`，而 git 报的路径是 `.forge/hooks/export-ipa.sh`，两者永不相等 ⇒ 白名单放行、
    /// 判脏却不放过，需要单独处理（今天就先不让它悄悄发生）。
    #[test]
    fn the_whitelist_has_exactly_the_two_entries_this_predicate_relies_on() {
        let whitelisted: Vec<&str> = FORGE_GITIGNORE_CONTENT.lines().filter_map(|l| l.strip_prefix('!')).collect();
        assert_eq!(
            whitelisted,
            vec![".gitignore", "config.toml"],
            "白名单的 `!` 条目变了 ⇒ `is_forge_access_path` 的覆盖面也跟着变了，\
             请显式确认新条目该不该从'用户有没有未提交改动'里排除（并在 status.rs 的守卫里补一档）"
        );
    }

    #[test]
    fn ensure_forge_gitignore_creates_whitelist_content_when_missing() {
        let root = temp_dir("gitignore-create");
        ensure_forge_gitignore(&root).expect("不应失败");
        let content = std::fs::read_to_string(root.join(".forge/.gitignore")).unwrap();
        assert_eq!(content, FORGE_GITIGNORE_CONTENT, "首次创建应该直接是白名单目标内容");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ensure_forge_gitignore_is_idempotent_when_already_target_content() {
        let root = temp_dir("gitignore-idempotent-target");
        ensure_forge_gitignore(&root).expect("第一次不应失败");
        ensure_forge_gitignore(&root).expect("第二次不应失败");
        let content = std::fs::read_to_string(root.join(".forge/.gitignore")).unwrap();
        assert_eq!(content, FORGE_GITIGNORE_CONTENT, "重复调用不应该改变已经是目标内容的文件");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 旧代码曾经产出过的历史形态不止一种：谁先跑到就先写谁——`ensure_gitignore`
    /// （只追加 `outputs/`）和 `ensure_project_gitignore`（只追加 `logs/`）各自独立判重，
    /// 两者都跑过就是两行，顺序取决于哪个命令先执行。这条覆盖顺序、单行子集、无结尾换行
    /// 几种组合，全部应该被整体重写为白名单形态。
    #[test]
    fn ensure_forge_gitignore_migrates_every_known_legacy_blacklist_shape() {
        let legacy_shapes = [
            "logs/\noutputs/\n",
            "outputs/\nlogs/\n",
            "logs/\n",
            "outputs/\n",
            "outputs/", // 故意没有结尾换行
            "\n\n",     // 只有空行
            "",         // 空文件
            // 2026-09-02（复核抓到的真缺陷）：带注释的旧黑名单——这四种是真实会出现的组合
            // （行首注释在前/在后/中间穿插、多行注释），第一版实现会把这些全部误判成"手改过"
            // 而永远不迁移。跟上面几种不带注释的形态用同一条断言验证，不单独开测试。
            "# forge 运行期产物不进 git\noutputs/\nlogs/\n", // 注释在最前——本仓库 tests/ci-smoke 真实形态的简化版
            "outputs/\nlogs/\n# 说明\n",                      // 注释在最后
            "outputs/\n# 中间一行注释\nlogs/\n",              // 注释夹在中间
            "# 第一行\n# 第二行\noutputs/\nlogs/\n",          // 连续多行注释
        ];
        for (i, shape) in legacy_shapes.iter().enumerate() {
            let root = temp_dir(&format!("gitignore-migrate-{i}"));
            std::fs::create_dir_all(root.join(".forge")).unwrap();
            std::fs::write(root.join(".forge/.gitignore"), shape).unwrap();

            ensure_forge_gitignore(&root).unwrap_or_else(|e| panic!("形态 {shape:?} 不应失败: {e:#}"));
            let content = std::fs::read_to_string(root.join(".forge/.gitignore")).unwrap();
            assert_eq!(
                content, FORGE_GITIGNORE_CONTENT,
                "旧形态 {shape:?} 应该被整体重写为白名单目标内容"
            );
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// 用户已经手改过内容（哪怕只是在旧黑名单基础上多加了一行自己的规则）——保守不碰，
    /// 不能因为"看起来像旧形态"就把用户加的规则连带覆盖掉。
    #[test]
    fn ensure_forge_gitignore_preserves_user_customized_content() {
        let root = temp_dir("gitignore-preserve-custom");
        std::fs::create_dir_all(root.join(".forge")).unwrap();
        let custom = "logs/\n*.local.json\n";
        assert_eq!(classify_forge_gitignore(custom), GitignoreAction::KeepAndWarn, "看不懂的手改内容仍然要提示");
        std::fs::write(root.join(".forge/.gitignore"), custom).unwrap();

        ensure_forge_gitignore(&root).expect("不应失败");
        let content = std::fs::read_to_string(root.join(".forge/.gitignore")).unwrap();
        assert_eq!(content, custom, "含用户自定义规则的内容不应被改动");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 【复核抓到的真缺陷，本条锁定修复本身】用 `tests/ci-smoke/project/.forge/.gitignore`
    /// 的**真实内容**（逐字节照抄，不是简化样本——复核明确说这个缺陷正是因为真实内容比样本
    /// 复杂才漏掉的）验证：带手写中文注释的旧黑名单现在能被正确识别、整体迁移成白名单。
    #[test]
    fn ensure_forge_gitignore_migrates_the_real_ci_smoke_project_gitignore_content() {
        let real_content = "# forge 运行期产物不进 git：本地手动跑冒烟时，产物/日志会落在这里（.forge/outputs、.forge/logs）。\n# config.toml 必须进仓库（接入信息），这两样不能。\noutputs/\nlogs/\n";

        let root = temp_dir("gitignore-ci-smoke-real-content");
        std::fs::create_dir_all(root.join(".forge")).unwrap();
        std::fs::write(root.join(".forge/.gitignore"), real_content).unwrap();

        ensure_forge_gitignore(&root).expect("不应失败");
        let content = std::fs::read_to_string(root.join(".forge/.gitignore")).unwrap();
        assert_eq!(
            content, FORGE_GITIGNORE_CONTENT,
            "带真实注释的旧黑名单应该被整体重写为白名单目标内容，实际: {content}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 【`is_legacy_blacklist_form` 注释判据的两个反例，实测过 git 的真实行为才定的边界，
    /// 见函数文档】`#` 前面有任何字符（哪怕只是一个空格）就不是注释——是字面 pattern 的一
    /// 部分。放太宽会把这类用户可能真的在用的怪异 pattern 误判成"可以安全跳过"，进而把它
    /// 连带丢掉，这两条测试锁住"不能放这么宽"。
    #[test]
    fn ensure_forge_gitignore_does_not_treat_an_indented_hash_as_a_comment() {
        let root = temp_dir("gitignore-indented-hash-not-comment");
        std::fs::create_dir_all(root.join(".forge")).unwrap();
        // `  #缩进`这一行的 `#` 前面有空格——实测 `git status --ignored=matching` 会把整行
        // 当成字面 pattern，不是注释，因此这个文件应该被判定为"手改过"，保守不碰。
        let content = "outputs/\nlogs/\n  #缩进的不是注释\n";
        std::fs::write(root.join(".forge/.gitignore"), content).unwrap();

        ensure_forge_gitignore(&root).expect("不应失败");
        let after = std::fs::read_to_string(root.join(".forge/.gitignore")).unwrap();
        assert_eq!(after, content, "带缩进的 # 开头行不是真正的注释，不应该被当成可以安全跳过的内容，因而不应该被迁移");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ensure_forge_gitignore_does_not_treat_a_trailing_hash_as_a_comment() {
        let root = temp_dir("gitignore-trailing-hash-not-comment");
        std::fs::create_dir_all(root.join(".forge")).unwrap();
        // `#` 只在行首才是 gitignore 注释语法——`outputs/ # 说明`这一整行是一个字面 pattern
        // （实测：会匹配一个名字恰好是 "outputs/ # 说明" 的路径，不是"outputs/ 后面跟注释"）。
        let content = "outputs/ # 这不是注释，是这一整行的字面内容\nlogs/\n";
        std::fs::write(root.join(".forge/.gitignore"), content).unwrap();

        ensure_forge_gitignore(&root).expect("不应失败");
        let after = std::fs::read_to_string(root.join(".forge/.gitignore")).unwrap();
        assert_eq!(after, content, "行内非行首的 # 不是注释，不应该被当成可以安全跳过的内容，因而不应该被迁移");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 【2026-09-17 真实误报】acme_iOS 工程 `.forge/.gitignore` 的**真实内容**（逐字照抄）：
    /// 白名单结构不变、多放行 `recipe.md`、注释改过——应当原样保留，且不打"像是手改过"的警告。
    #[test]
    fn ensure_forge_gitignore_accepts_a_whitelist_that_allows_extra_files() {
        let real_content = "# .forge/ 下默认全部不进 git：运行期产物（logs/ outputs/ state/）、\n# 本机缓存（range-probe-cache.json）都不该提交。\n# 只有接入信息（config.toml）、工程说明书（recipe.md）和本文件自身需要进仓库。\n# ⚠️ 采用【默认忽略 + 白名单放行】而不是逐个列黑名单——\n#    黑名单每加一个新产物就要记得补一条，已经因此漏过 range-probe-cache.json 和 state/。\n*\n!.gitignore\n!config.toml\n!recipe.md\n";
        assert_eq!(
            classify_forge_gitignore(real_content),
            GitignoreAction::KeepSilently,
            "多放行一个文件的白名单不应被当成手改过而打警告"
        );

        let root = temp_dir("gitignore-whitelist-superset");
        std::fs::create_dir_all(root.join(".forge")).unwrap();
        std::fs::write(root.join(".forge/.gitignore"), real_content).unwrap();
        ensure_forge_gitignore(&root).expect("不应失败");
        let after = std::fs::read_to_string(root.join(".forge/.gitignore")).unwrap();
        assert_eq!(after, real_content, "用户额外放行的条目不能被改写掉");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 放宽只针对"白名单 + 额外放行"这一种形状；下面每一种都仍然要走保守提示分支。
    #[test]
    fn is_whitelist_superset_form_rejects_shapes_that_still_deserve_a_warning() {
        let rejected = [
            ("缺 !config.toml：接入信息会被忽略", "*\n!.gitignore\n!recipe.md\n"),
            ("缺 !.gitignore：规则文件自己进不了 git", "*\n!config.toml\n"),
            ("* 之后混入额外忽略规则", "*\n!.gitignore\n!config.toml\n*.bak\n"),
            ("第一条规则不是 *", "!.gitignore\n*\n!config.toml\n"),
            ("行首带空格的 * 是字面 pattern", "  *\n!.gitignore\n!config.toml\n"),
            ("旧黑名单", "logs/\noutputs/\n"),
            ("空文件", ""),
        ];
        for (why, content) in rejected {
            assert!(!is_whitelist_superset_form(content), "{why}: {content:?} 不应被当成白名单超集");
        }
        // 正对照：内置模板本身必须满足判据，否则上面那些"拒绝"可能只是判据恒为假。
        assert!(is_whitelist_superset_form(FORGE_GITIGNORE_CONTENT), "内置模板本身应满足白名单判据");
    }

    /// 【继承自旧 cli/pull.rs::ensure_gitignore 的 reviewer 锁定测试】文件存在但读取失败
    /// （非法 UTF-8）必须报错中止，不能当成"文件不存在/空文件"静默覆盖丢数据。
    #[test]
    fn ensure_forge_gitignore_errors_out_instead_of_silently_overwriting_when_the_file_is_not_valid_utf8()
    {
        let root = temp_dir("gitignore-invalid-utf8");
        std::fs::create_dir_all(root.join(".forge")).unwrap();
        std::fs::write(
            root.join(".forge/.gitignore"),
            [b'*', b'.', b't', b'm', b'p', b'\n', 0xFF, 0xFE],
        )
        .unwrap();

        let result = ensure_forge_gitignore(&root);
        assert!(result.is_err(), "非法 UTF-8 的已有文件应该报错，不能被当成空文件静默处理");

        let raw = std::fs::read(root.join(".forge/.gitignore")).unwrap();
        assert_eq!(
            raw,
            vec![b'*', b'.', b't', b'm', b'p', b'\n', 0xFF, 0xFE],
            "报错之前不应该有任何写入发生，原文件必须原封不动"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 这次改动真正的目的（team-lead 原话）：**新建一个之前不存在的文件，应当自动被忽略**，
    /// 不需要有人记得回来补一条 ignore 规则。用真实 `git`（而不是重新实现一遍 gitignore 语义）
    /// 端到端验证：目标内容对已知产物（`logs/`/`outputs/`/`state/`/`range-probe-cache.json`）
    /// 和一个从未出现过的新文件都生效，同时 `config.toml`/`.gitignore` 自身仍然可被跟踪。
    #[test]
    fn ensure_forge_gitignore_actually_works_against_real_git() {
        use std::process::Command as StdCommand;

        let root = temp_dir("gitignore-real-git");
        let init = StdCommand::new("git").arg("-C").arg(&root).args(["init", "-q"]).status().unwrap();
        assert!(init.success(), "git init 应该成功");

        ensure_forge_gitignore(&root).expect("不应失败");
        std::fs::write(root.join(".forge/config.toml"), "name = \"x\"\n").unwrap();
        std::fs::create_dir_all(root.join(".forge/logs")).unwrap();
        std::fs::write(root.join(".forge/logs/sess_1.log"), "log").unwrap();
        std::fs::create_dir_all(root.join(".forge/outputs")).unwrap();
        std::fs::write(root.join(".forge/outputs/app.apk"), "apk").unwrap();
        std::fs::create_dir_all(root.join(".forge/state")).unwrap();
        std::fs::write(root.join(".forge/state/outbox.json"), "{}").unwrap();
        std::fs::write(root.join(".forge/range-probe-cache.json"), "{}").unwrap();
        // 这次改动要解决的问题：一个此前从未存在过的新文件，不需要任何人补规则就该被忽略。
        std::fs::write(root.join(".forge/whatever-new.json"), "{}").unwrap();

        let ignored = ["logs/sess_1.log", "outputs/app.apk", "state/outbox.json", "range-probe-cache.json", "whatever-new.json"];
        for rel in ignored {
            let check = StdCommand::new("git")
                .arg("-C")
                .arg(&root)
                .args(["check-ignore", "-q", &format!(".forge/{rel}")])
                .status()
                .unwrap();
            assert!(check.success(), ".forge/{rel} 应该被 git check-ignore 命中，实际没有");
        }

        // config.toml 和 .gitignore 自身不应该被忽略——必须能正常 add。
        for rel in ["config.toml", ".gitignore"] {
            let check = StdCommand::new("git")
                .arg("-C")
                .arg(&root)
                .args(["check-ignore", "-q", &format!(".forge/{rel}")])
                .status()
                .unwrap();
            assert!(!check.success(), ".forge/{rel} 不应该被忽略，它应该能进 git");
        }

        let add = StdCommand::new("git").arg("-C").arg(&root).args(["add", "-A"]).status().unwrap();
        assert!(add.success(), "git add -A 应该成功");
        let staged = String::from_utf8(
            StdCommand::new("git").arg("-C").arg(&root).args(["diff", "--cached", "--name-only"]).output().unwrap().stdout,
        )
        .unwrap();
        let staged_files: Vec<&str> = staged.lines().collect();
        assert!(staged_files.contains(&".forge/config.toml"), "config.toml 应该被 add 进暂存区，实际 staged={staged_files:?}");
        assert!(staged_files.contains(&".forge/.gitignore"), ".gitignore 自身应该被 add 进暂存区，实际 staged={staged_files:?}");
        for rel in ["logs/sess_1.log", "outputs/app.apk", "state/outbox.json", "range-probe-cache.json", "whatever-new.json"] {
            let path = format!(".forge/{rel}");
            assert!(!staged_files.contains(&path.as_str()), "{path} 不应该被 add 进暂存区，实际 staged={staged_files:?}");
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod before_script_tests {
    use super::*;

    #[test]
    fn tasks_absent_and_empty_preserve_legacy_run() {
        let legacy = "name = 'test'\n[run]\nartifacts = ['out.apk']\n";
        let original: ProjectConfig = toml::from_str(legacy).unwrap();
        let empty: ProjectConfig = toml::from_str(&format!("{legacy}\n[tasks]\n")).unwrap();
        assert_eq!(original, empty);
        assert!(original.tasks.is_empty());
        assert!(!toml::to_string(&original).unwrap().contains("[tasks"));
        assert!(toml::from_str::<ProjectConfig>("name = 'x'\n[run]\nbefore_script = []").unwrap_err().to_string().contains("unknown field"));
    }

    #[test]
    fn tasks_are_independent_complete_configs_and_images_resolve_explicitly() {
        let raw = r#"
name = "test"
[images.build]
source = "registry"
image = "test/build:1"
[run]
image = "build"
artifacts = ["old.apk"]
[run.env]
OLD = "not-inherited"
[tasks.ios-sim]
before_script = [["bash", "prepare.sh"]]
script = [["xcodebuild", "-scheme", "App"]]
tags = ["acme-app-ios", "macos"]
artifacts = ["**/*.app"]
[tasks.android-debug]
script = [["./gradlew", "assembleDebug"], ["./verify.sh"]]
image = "build"
artifacts = ["**/*.apk"]
[tasks.android-debug.env]
BUILD_KIND = "debug"
[tasks.broken]
script = [["true"]]
image = "missing"
"#;
        let cfg: ProjectConfig = toml::from_str(raw).unwrap();
        assert_eq!(cfg.tasks.len(), 3);
        let ios = &cfg.tasks["ios-sim"];
        assert_eq!(ios.before_script, vec![vec!["bash", "prepare.sh"]]);
        assert_eq!(ios.tags, vec!["acme-app-ios", "macos"]);
        assert_eq!(ios.artifacts, vec!["**/*.app"]);
        assert!(ios.env.is_empty());
        assert_eq!(cfg.tasks["android-debug"].script.len(), 2);
        assert_eq!(cfg.tasks["android-debug"].env["BUILD_KIND"], "debug");
        assert!(resolve_run_image(&cfg, None).unwrap().is_some(), "旧动态调用不受未选中的坏 task 引用影响");
        assert!(resolve_task_image(&cfg, "ios-sim", None).unwrap().is_none(), "task 不隐式继承 run 或 images.build");
        assert!(resolve_task_image(&cfg, "android-debug", None).unwrap().is_some());
        assert!(resolve_task_image(&cfg, "broken", None).unwrap_err().to_string().contains("image 引用"));
        assert!(resolve_task_image(&cfg, "broken", Some("build")).unwrap().is_some());
        assert!(resolve_task_image(&cfg, "missing", None).unwrap_err().to_string().contains("未定义 task"));
    }

    #[test]
    fn tasks_reject_duplicate_and_invalid_names_without_normalizing() {
        let duplicate = "name = 'x'\n[tasks.same]\nscript = [['true']]\n[tasks.same]\nscript = [['false']]";
        assert!(toml::from_str::<ProjectConfig>(duplicate).unwrap_err().to_string().contains("duplicate"));
        for name in ["", "has space", "../path", "-leading", "名字", &"a".repeat(65)] {
            let raw = format!("name = 'x'\n[tasks.'{name}']\nscript = [['true']]");
            assert!(toml::from_str::<ProjectConfig>(&raw).unwrap_err().to_string().contains("task 名须为"));
        }
        let raw = "name = 'x'\n[tasks.ls]\nscript = [['true']]\n[tasks.LS]\nscript = [['false']]";
        let cfg: ProjectConfig = toml::from_str(raw).unwrap();
        assert_eq!(cfg.tasks.len(), 2, "名称区分大小写，不自行归一化");
        let max_name = "a".repeat(64);
        assert!(toml::from_str::<ProjectConfig>(&format!("name = 'x'\n[tasks.{max_name}]\nscript = [['true']]")).is_ok());
    }

    #[test]
    fn tasks_script_uses_same_argv_validation_and_requires_a_command() {
        // 48 号设计引入两阶段任务解析后，无 variants/extends 且省略 script 的 task
        // 在阶段 2 展开校验中以 "script 至少需要一个命令" 拒绝（仍安全拒跑）。
        for (body, expected) in [
            ("", "至少需要一个命令"),
            ("script = []", "至少需要一个命令"),
            ("script = ['true']", "必须是 argv 数组列表"),
            ("script = [[]]", "程序名不能为空"),
            ("script = [['true']]\nunexpected = 1", "unknown field"),
        ] {
            let error = toml::from_str::<ProjectConfig>(&format!("name = 'x'\n[tasks.test]\n{body}")).unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
        }
        let mut cfg: ProjectConfig = toml::from_str("name = 'x'\n[tasks.test]\nscript = [['true']]").unwrap();
        cfg.tasks.get_mut("test").unwrap().script = vec![vec!["bad\0program".into()]];
        assert!(toml::from_str::<ProjectConfig>(&toml::to_string(&cfg).unwrap()).unwrap_err().to_string().contains("script 第 1 步的 argv 含 NUL"));
    }

    #[test]
    fn tasks_budget_is_combined_across_before_and_main() {
        let mut cfg: ProjectConfig = toml::from_str("name = 'x'\n[tasks.test]\nscript = [['x']]").unwrap();
        cfg.tasks.get_mut("test").unwrap().before_script = vec![vec!["x".into()]; 31];
        assert!(toml::from_str::<ProjectConfig>(&toml::to_string(&cfg).unwrap()).is_ok());
        cfg.tasks.get_mut("test").unwrap().before_script.push(vec!["x".into()]);
        assert!(toml::from_str::<ProjectConfig>(&toml::to_string(&cfg).unwrap()).unwrap_err().to_string().contains("合计最多"));
        cfg.tasks.get_mut("test").unwrap().before_script = vec![vec!["x".into(), "a".repeat(MAX_BEFORE_SCRIPT_BYTES - 5)]];
        assert!(toml::from_str::<ProjectConfig>(&toml::to_string(&cfg).unwrap()).is_ok());
        cfg.tasks.get_mut("test").unwrap().before_script[0][1].push('a');
        assert!(toml::from_str::<ProjectConfig>(&toml::to_string(&cfg).unwrap()).unwrap_err().to_string().contains("合计最多"));
    }


    fn parse_steps(steps: Vec<Vec<String>>) -> std::result::Result<TaskConfig, toml::de::Error> {
        // 从 TOML 真入口重读，不能只测校验 helper 而漏掉 serde 属性接线。
        let value = TaskConfig { before_script: steps, script: vec![vec!["true".into()]], ..TaskConfig::default() };
        toml::from_str(&toml::to_string(&value).unwrap())
    }

    #[test]
    fn before_script_defaults_and_empty_serialize_without_field() {
        for input in ["", "before_script = []"] {
            let config: TaskConfig = toml::from_str(&format!("script = [['true']]\n{input}")).unwrap();
            assert!(config.before_script.is_empty());
            assert!(!toml::to_string(&config).unwrap().contains("before_script"));
        }
        let project: ProjectConfig = toml::from_str("name = 'test'\n[tasks.ios-sim]\nscript = [['true']]\nbefore_script = [['bash', 'prepare.sh']]\n").unwrap();
        assert_eq!(project.tasks["ios-sim"].before_script, vec![vec!["bash", "prepare.sh"]]);
    }

    #[test]
    fn before_script_preserves_argv_without_shell_interpretation() {
        let steps = vec![
            vec!["bash".into(), ".forge/prepare ios.sh".into(), "".into(), "$HOME; echo nope".into(), "quote\"single'".into(), "line\nbreak".into()],
            vec!["./下一步".into(), "参数".into()],
        ];
        assert_eq!(parse_steps(steps.clone()).unwrap().before_script, steps);
    }

    #[test]
    fn before_script_rejects_wrong_shapes() {
        for input in [
            "before_script = 'bash prepare.sh'",
            "before_script = ['bash prepare.sh']",
            "before_script = [['bash'], 'bad']",
            "before_script = [[42]]",
            "before_script = 42",
        ] {
            let error = toml::from_str::<TaskConfig>(input).unwrap_err().to_string();
            assert!(error.contains("必须是 argv 数组列表"), "{error}");
        }
        assert!(toml::from_str::<RunConfig>("before_scrip = []").unwrap_err().to_string().contains("unknown field"));
    }

    #[test]
    fn before_script_rejects_empty_program_and_nul_in_any_argument() {
        for argv in [vec![], vec![""], vec![" \t"], vec!["ba\0sh"], vec!["bash", "bad\0arg"]] {
            let expected = if argv.iter().any(|arg| arg.contains('\0')) { "argv 含 NUL" } else { "程序名不能为空" };
            let error = parse_steps(vec![argv.into_iter().map(str::to_owned).collect()]).unwrap_err().to_string();
            assert!(error.contains(expected), "拒绝原因应为 {expected}，实际: {error}");
        }
        assert!(parse_steps(vec![vec!["bash".into(), "".into()]]).is_ok(), "空参数合法，不能把空程序名规则扩到全部 argv");
    }

    #[test]
    fn before_script_step_and_argument_limits_have_positive_boundaries() {
        assert!(parse_steps(vec![vec!["true".into()]; MAX_BEFORE_SCRIPT_STEPS]).is_ok());
        assert!(parse_steps(vec![vec!["true".into()]; MAX_BEFORE_SCRIPT_STEPS + 1]).unwrap_err().to_string().contains("最多 32 个步骤"));
        assert!(parse_steps(vec![vec!["x".into(); MAX_BEFORE_SCRIPT_ARGS]]).is_ok());
        assert!(parse_steps(vec![vec!["x".into(); MAX_BEFORE_SCRIPT_ARGS + 1]]).unwrap_err().to_string().contains("最多 256 个 argv 元素"));
    }

    #[test]
    fn before_script_byte_budget_counts_utf8_and_all_steps() {
        // "x" + NUL 占 2 字节，第二个参数的 NUL 占 1 字节。
        let exact = "a".repeat(MAX_BEFORE_SCRIPT_BYTES - 3);
        assert!(parse_steps(vec![vec!["x".into(), exact.clone()]]).is_ok());
        assert!(parse_steps(vec![vec!["x".into(), format!("{exact}a")]]).unwrap_err().to_string().contains("总量不能超过"));
        assert!(parse_steps(vec![vec!["x".into(), exact], vec!["x".into()]]).is_err(), "预算跨步骤累计");
        let unicode = "界".repeat(MAX_BEFORE_SCRIPT_BYTES / 3);
        assert!(unicode.chars().count() < MAX_BEFORE_SCRIPT_BYTES);
        assert!(parse_steps(vec![vec!["x".into(), unicode]]).is_err(), "按 UTF-8 字节，不按字符数");
    }

    // ── HookSpec（docs/design/28）：只测新语法 [[tasks.X.hooks]] 本身，不碰
    //    before_script→runner.before 归一化（那条路径依赖 cli/task.rs 里目前只在
    //    feature/before-script 分支存在的 needs_execution_plan/attach_execution_plan，
    //    本批不动，见 TaskConfig.hooks 字段旁的说明）。──────────────────────────────

    fn hook(on: &str, phase: &str, script: &str, timeout: Option<u32>) -> String {
        let timeout_line = timeout.map(|t| format!("timeout_secs = {t}\n")).unwrap_or_default();
        format!("[[tasks.t.hooks]]\non = \"{on}\"\nphase = \"{phase}\"\nscript = {script}\n{timeout_line}")
    }

    #[test]
    fn hooks_parse_四槽_各自的_on_phase_script_timeout() {
        let toml = format!(
            "name = 'x'\n[tasks.t]\nscript = [['true']]\n{}{}{}{}",
            hook("client", "before", "[['a']]", Some(60)),
            hook("client", "after", "[['b']]", None),
            hook("runner", "before", "[['c']]", Some(120)),
            hook("runner", "after", "[['d']]", Some(1)),
        );
        let cfg: ProjectConfig = toml::from_str(&toml).unwrap();
        let hooks = &cfg.tasks["t"].hooks;
        assert_eq!(hooks.len(), 4);
        let by = |on: HookOn, phase: HookPhase| hooks.iter().find(|h| h.on == on && h.phase == phase).unwrap();
        assert_eq!(by(HookOn::Client, HookPhase::Before).script, vec![vec!["a".to_string()]]);
        assert_eq!(by(HookOn::Client, HookPhase::Before).timeout_secs, 60);
        // 未写 timeout_secs 时默认 1800（28 号 §二："每槽timeout默认1800秒"）。
        assert_eq!(by(HookOn::Client, HookPhase::After).timeout_secs, 1800);
        assert_eq!(by(HookOn::Runner, HookPhase::Before).timeout_secs, 120);
        assert_eq!(by(HookOn::Runner, HookPhase::After).timeout_secs, 1);
    }

    #[test]
    fn hooks_拒绝同一task内重复声明同一个on_phase组合() {
        let toml = format!(
            "name = 'x'\n[tasks.t]\nscript = [['true']]\n{}{}",
            hook("client", "after", "[['a']]", None),
            hook("client", "after", "[['b']]", None),
        );
        let error = toml::from_str::<ProjectConfig>(&toml).unwrap_err().to_string();
        assert!(error.contains("重复声明"), "{error}");
    }

    #[test]
    fn hooks_拒绝超过4个槽位() {
        // 手工构造一个"第5个"重复 client/before 之外别的组合走不通（只有4种组合），所以用
        // 直接调用 validate_hooks 的方式覆盖"就算未来四槽之外还能塞进来"这个边界，而不是
        // 假装 TOML 能表达出第5种合法组合。
        let mut task = TaskConfig { script: vec![vec!["true".into()]], ..TaskConfig::default() };
        for on in [HookOn::Client, HookOn::Runner] {
            for phase in [HookPhase::Before, HookPhase::After] {
                task.hooks.push(HookSpec { on, phase, script: vec![vec!["x".into()]], plugin: None, action: None, timeout_secs: 1 });
            }
        }
        assert_eq!(task.hooks.len(), MAX_HOOK_SLOTS);
        assert!(validate_task_steps(&task).is_ok(), "恰好 4 槽应该合法");
        // 第 5 个只能是重复组合（因为只有 2×2=4 种排列），所以这里验证的是"重复"这条錯误
        // 路径先于"超过 4 个"触发也没关系——两条路径任何一条挡住都算通过，测的是"不会放行"。
        task.hooks.push(HookSpec { on: HookOn::Client, phase: HookPhase::Before, script: vec![vec!["y".into()]], plugin: None, action: None, timeout_secs: 1 });
        assert!(validate_task_steps(&task).is_err(), "第 5 个槽位（哪怕是重复组合）不该被放行");
    }

    #[test]
    fn hooks_拒绝timeout为0() {
        let toml = format!("name = 'x'\n[tasks.t]\nscript = [['true']]\n{}", hook("client", "after", "[['a']]", Some(0)));
        let error = toml::from_str::<ProjectConfig>(&toml).unwrap_err().to_string();
        assert!(error.contains("timeout_secs 必须是正整数"), "{error}");
    }

    #[test]
    fn hooks_拒绝空script和非法argv形状() {
        let toml = format!("name = 'x'\n[tasks.t]\nscript = [['true']]\n{}", hook("client", "after", "[]", None));
        let error = toml::from_str::<ProjectConfig>(&toml).unwrap_err().to_string();
        assert!(error.contains("至少需要一个命令"), "{error}");
    }

    #[test]
    fn hooks_deny_unknown_fields() {
        let toml = "name = 'x'\n[tasks.t]\nscript = [['true']]\n[[tasks.t.hooks]]\non = \"client\"\nphase = \"after\"\nscript = [['a']]\nextra = 1\n";
        let error = toml::from_str::<ProjectConfig>(toml).unwrap_err().to_string();
        assert!(error.contains("unknown field"), "{error}");
    }

    #[test]
    fn hooks_runner侧预算与before_script和script合并计算() {
        // 用 on=Runner/phase=After（不是 Before）——避免跟 before_script 撞上"二选一"
        // 归一化校验（那是另一条独立规则，见 normalized_hooks 那组测试），这里只测预算
        // 合并计算本身。
        let mut task = TaskConfig { script: vec![vec!["x".into()]], ..TaskConfig::default() };
        task.before_script = vec![vec!["x".into()]; 30]; // 1(script) + 30 = 31
        task.hooks.push(HookSpec { on: HookOn::Runner, phase: HookPhase::After, script: vec![vec!["x".into()]], plugin: None, action: None, timeout_secs: 1 }); // 31 + 1 = 32，刚好
        assert!(validate_task_steps(&task).is_ok(), "31+1=32 应该刚好合法");
        task.hooks[0].script.push(vec!["x".into()]); // 变成 2 步，总数 33，超限
        assert!(validate_task_steps(&task).unwrap_err().to_string().contains("runner 侧 hooks 合计最多"));
    }

    #[test]
    fn hooks_client侧预算与runner侧完全独立不共享余量() {
        // runner 侧（before_script+script）先吃满 32 步全部预算；client 侧两个 hook
        // （before+after）合计单独还有完整 32 步可用——如果两个池子被错误地合并成一个，
        // 这里会先在 runner 侧就爆掉，或者 client 侧因为"runner 已经用满"而被误拒；
        // 两种误判这条测试都能抓到。跨两个 hook 累计（而不是塞爆单个 hook 自己的 32 步
        // 上限）才测的是"合并计算"这条路径，不是单个 hook 自己的步数上限。
        let mut task = TaskConfig { script: vec![vec!["x".into()]], ..TaskConfig::default() };
        task.before_script = vec![vec!["x".into()]; MAX_BEFORE_SCRIPT_STEPS - 1];
        assert!(validate_task_steps(&task).is_ok(), "runner 侧独立吃满 32 步应该合法（前置条件）");
        task.hooks.push(HookSpec { on: HookOn::Client, phase: HookPhase::Before, script: vec![vec!["y".into()]; MAX_BEFORE_SCRIPT_STEPS - 1], plugin: None, action: None, timeout_secs: 1 });
        task.hooks.push(HookSpec { on: HookOn::Client, phase: HookPhase::After, script: vec![vec!["y".into()]], plugin: None, action: None, timeout_secs: 1 });
        assert!(validate_task_steps(&task).is_ok(), "client 侧另计独立预算（两个 hook 合计刚好 32 步），不该被 runner 侧已经吃满这件事拖累");
        task.hooks[1].script.push(vec!["y".into()]);
        assert!(validate_task_steps(&task).unwrap_err().to_string().contains("client 侧 hooks"), "client 侧两个 hook 合计超限时，报错应该明确指向 client 侧，不是笼统的 runner 侧文案");
    }

    /// `hook_budget_usage` 独立测试——不只验证"超没超限"（那是上面两条测试的职责），
    /// 验证它报出来的具体数字对不对，因为它现在还有第二个消费者（dry-run 预览），
    /// 数字错了不会导致校验失败，只会让用户看到一个错误的预算展示，不会被现有的
    /// validate_hooks 测试捕获。
    #[test]
    fn hook_budget_usage_报告的具体数字与runner_client两侧分开计算() {
        let mut task = TaskConfig { script: vec![vec!["build".into()]], ..TaskConfig::default() };
        task.before_script = vec![vec!["prepare".into()]];
        task.hooks.push(HookSpec { on: HookOn::Runner, phase: HookPhase::After, script: vec![vec!["sign".into()]], plugin: None, action: None, timeout_secs: 1 });
        task.hooks.push(HookSpec { on: HookOn::Client, phase: HookPhase::After, script: vec![vec!["export".into(), "ipa".into()]], plugin: None, action: None, timeout_secs: 1 });

        let usage = hook_budget_usage(&task);
        // runner 侧：before_script(1) + script(1) + runner hook(1) = 3 步。
        assert_eq!(usage.runner_steps, 3);
        // 字节数 = 每个 argv 元素长度 + 1（终止 NUL）之和："prepare"(7+1) + "build"(5+1) + "sign"(4+1) = 21。
        assert_eq!(usage.runner_bytes, 7 + 1 + 5 + 1 + 4 + 1);
        // client 侧：只有一个 hook，两个 argv 元素。
        assert_eq!(usage.client_steps, 1);
        assert_eq!(usage.client_bytes, "export".len() + 1 + "ipa".len() + 1);
    }

    // ── 工程级顶层 [[hooks]]（不在任何 [tasks.*] 内）────────────────────────────
    // 与上面 `[[tasks.t.hooks]]` 那组是两条独立通道——这里只测 `ProjectConfig::hooks`
    // 自己的解析期校验（`deserialize_project_hooks`/`validate_project_hooks`），
    // 不测执行（执行核在 `cli::run` 那边，见 `run_project_before_hook` 的测试）。

    #[test]
    fn 工程级hooks_合法的client_before能正常解析() {
        let toml = "name = 'x'\n[[hooks]]\non = \"client\"\nphase = \"before\"\nscript = [['bash', 'preflight.sh']]\ntimeout_secs = 30\n";
        let cfg: ProjectConfig = toml::from_str(toml).unwrap();
        let hook = cfg.client_before_hook().expect("应该解析出唯一的 client.before 钩子");
        assert_eq!(hook.on, HookOn::Client);
        assert_eq!(hook.phase, HookPhase::Before);
        assert_eq!(hook.script, vec![vec!["bash".to_string(), "preflight.sh".to_string()]]);
        assert_eq!(hook.timeout_secs, 30);
    }

    #[test]
    fn 工程级hooks_未声明时client_before_hook为none() {
        let cfg: ProjectConfig = toml::from_str("name = 'x'\n").unwrap();
        assert!(cfg.client_before_hook().is_none());
        assert!(cfg.hooks.is_empty());
    }

    #[test]
    fn 工程级hooks_拒绝client_after组合_解析期报错而不是静默忽略() {
        // 反证 §㊽ 判据：如果这里不校验 on/phase，`client.after` 会被静默接受进
        // `cfg.hooks`，但没有任何执行点会去跑它——工程作者会以为钩子生效了，实际上永远
        // 不会被执行。必须在解析期就响亮拒绝，不能让"看起来配置成功"掩盖"永远不执行"。
        let toml = "name = 'x'\n[[hooks]]\non = \"client\"\nphase = \"after\"\nscript = [['bash', 'x.sh']]\n";
        let error = toml::from_str::<ProjectConfig>(toml).unwrap_err().to_string();
        assert!(error.contains("只支持 on=\"client\" phase=\"before\""), "{error}");
        assert!(error.contains("[[tasks.<name>.hooks]]"), "报错应该指路到具名 task 的四槽机制: {error}");
    }

    #[test]
    fn 工程级hooks_拒绝runner_before组合() {
        let toml = "name = 'x'\n[[hooks]]\non = \"runner\"\nphase = \"before\"\nscript = [['bash', 'x.sh']]\n";
        let error = toml::from_str::<ProjectConfig>(toml).unwrap_err().to_string();
        assert!(error.contains("只支持 on=\"client\" phase=\"before\""), "{error}");
    }

    #[test]
    fn 工程级hooks_拒绝runner_after组合() {
        let toml = "name = 'x'\n[[hooks]]\non = \"runner\"\nphase = \"after\"\nscript = [['bash', 'x.sh']]\n";
        assert!(toml::from_str::<ProjectConfig>(toml).is_err());
    }

    #[test]
    fn 工程级hooks_拒绝重复声明同一槽位() {
        let toml = "name = 'x'\n\
                     [[hooks]]\non = \"client\"\nphase = \"before\"\nscript = [['a']]\n\
                     [[hooks]]\non = \"client\"\nphase = \"before\"\nscript = [['b']]\n";
        let error = toml::from_str::<ProjectConfig>(toml).unwrap_err().to_string();
        assert!(error.contains("重复声明"), "{error}");
    }

    #[test]
    fn 工程级hooks_拒绝timeout为0() {
        let toml = "name = 'x'\n[[hooks]]\non = \"client\"\nphase = \"before\"\nscript = [['a']]\ntimeout_secs = 0\n";
        let error = toml::from_str::<ProjectConfig>(toml).unwrap_err().to_string();
        assert!(error.contains("timeout_secs 必须是正整数"), "{error}");
    }

    #[test]
    fn 工程级hooks_拒绝空script() {
        let toml = "name = 'x'\n[[hooks]]\non = \"client\"\nphase = \"before\"\nscript = []\n";
        let error = toml::from_str::<ProjectConfig>(toml).unwrap_err().to_string();
        assert!(error.contains("至少需要一个命令"), "{error}");
    }

    #[test]
    fn 工程级hooks_deny_unknown_fields() {
        let toml = "name = 'x'\n[[hooks]]\non = \"client\"\nphase = \"before\"\nscript = [['a']]\nextra = 1\n";
        let error = toml::from_str::<ProjectConfig>(toml).unwrap_err().to_string();
        assert!(error.contains("unknown field"), "{error}");
    }

    /// 🔴 旧客户端兼容的反面验证：`ProjectConfig` 顶层没有 `deny_unknown_fields`
    /// （不同于 `[relay]` 这类子表），未知的顶层字段会被 serde 静默丢弃而不是报错——
    /// 这条测试钉住这个属性本身，防止将来有人在 `ProjectConfig` 上加
    /// `#[serde(deny_unknown_fields)]` 时忘记这会让旧字段名冲突报错，或者反过来，
    /// 有人以为顶层未知字段"现在"会报错。用一个跟 `hooks` 完全无关的顶层假字段验证：
    /// 老版本 client（没有 `hooks` 字段）读到一份带 `[[hooks]]` 的新配置时，解析不会
    /// 失败——只是那个字段的内容对老版本不可见，钩子因此不会被执行（旧 client 的行为
    /// 是"静默不跑"，不是"报错拒绝启动"，见 `ProjectConfig::hooks` 字段文档）。
    #[test]
    fn 工程级hooks_未知顶层字段被静默丢弃_不报错_模拟旧client读新配置() {
        // TOML 未加引号的 key 只能是字母/数字/`-`/`_`，不能塞中文进 key 名——
        // `some_future_top_level_field` 模拟"新字段，旧 client 没这个概念"。
        let toml = "name = 'x'\nsome_future_top_level_field = 1\n";
        let cfg: ProjectConfig = toml::from_str(toml).expect("顶层未知字段应被静默忽略，不报错");
        assert_eq!(cfg.name, "x");
    }

    // ── before_script → runner.before 归一化（28 号 §二）───────────────────────

    #[test]
    fn normalized_hooks_把before_script归一化成runner_before的hookspec() {
        let task = TaskConfig {
            script: vec![vec!["true".into()]],
            before_script: vec![vec!["bash".into(), "prepare.sh".into()]],
            ..TaskConfig::default()
        };
        let hooks = task.normalized_hooks().unwrap();
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0].on, HookOn::Runner);
        assert_eq!(hooks[0].phase, HookPhase::Before);
        assert_eq!(hooks[0].script, vec![vec!["bash".to_string(), "prepare.sh".to_string()]]);
        assert_eq!(hooks[0].timeout_secs, 1800, "归一化产物用默认 timeout，before_script 本身不带这个概念");
    }

    #[test]
    fn normalized_hooks_没有before_script时不凭空产生runner_before() {
        let task = TaskConfig { script: vec![vec!["true".into()]], ..TaskConfig::default() };
        assert!(task.normalized_hooks().unwrap().is_empty());
    }

    #[test]
    fn normalized_hooks_原有的显式hooks原样保留不受影响() {
        let mut task = TaskConfig { script: vec![vec!["true".into()]], ..TaskConfig::default() };
        task.hooks.push(HookSpec { on: HookOn::Client, phase: HookPhase::After, script: vec![vec!["export.sh".into()]], plugin: None, action: None, timeout_secs: 60 });
        task.before_script = vec![vec!["prepare.sh".into()]];
        let hooks = task.normalized_hooks().unwrap();
        assert_eq!(hooks.len(), 2, "client.after 原样保留 + before_script 归一化出的 runner.before");
        assert!(hooks.iter().any(|h| h.on == HookOn::Client && h.phase == HookPhase::After));
        assert!(hooks.iter().any(|h| h.on == HookOn::Runner && h.phase == HookPhase::Before));
    }

    #[test]
    fn normalized_hooks_同时配置before_script和显式runner_before报错() {
        let mut task = TaskConfig { script: vec![vec!["true".into()]], ..TaskConfig::default() };
        task.before_script = vec![vec!["prepare.sh".into()]];
        task.hooks.push(HookSpec { on: HookOn::Runner, phase: HookPhase::Before, script: vec![vec!["also-prepare.sh".into()]], plugin: None, action: None, timeout_secs: 60 });
        let error = task.normalized_hooks().unwrap_err().to_string();
        assert!(error.contains("不能重复声明"), "{error}");
    }

    #[test]
    fn 配置解析阶段就拒绝before_script与显式runner_before同时声明_不等到执行才发现() {
        // 校验必须挂在 validate_task_steps（TOML 解析路径调用它），不能只存在于
        // normalized_hooks() 自己——这条测试确认的是"解析这份配置本身就会失败"，
        // 而不是"配置能解析成功、只是以后调用 normalized_hooks() 才炸"。
        let toml = "name = 'x'\n[tasks.t]\nscript = [['true']]\nbefore_script = [['a']]\n\
                     [[tasks.t.hooks]]\non = \"runner\"\nphase = \"before\"\nscript = [['b']]\n";
        let error = toml::from_str::<ProjectConfig>(toml).unwrap_err().to_string();
        assert!(error.contains("不能重复声明"), "{error}");
    }

    // ── `--hook`/`--append-hook`/`--no-hook`（28 号 §二 通用 CLI 覆盖）─────────────────

    fn hook_spec(on: HookOn, phase: HookPhase, script: &[&str], timeout_secs: u32) -> HookSpec {
        HookSpec { on, phase, script: vec![script.iter().map(|s| s.to_string()).collect()], plugin: None, action: None, timeout_secs }
    }

    #[test]
    fn apply_hook_overrides_hook替换指定槽_json自带on_phase决定目标() {
        let mut hooks = vec![hook_spec(HookOn::Client, HookPhase::After, &["old"], 60)];
        let replace = vec![r#"{"on":"client","phase":"after","script":[["new"]],"timeoutSecs":600}"#.to_string()];
        apply_hook_overrides(&mut hooks, &replace, &[], &[]).unwrap();
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0].script, vec![vec!["new".to_string()]]);
        assert_eq!(hooks[0].timeout_secs, 600);
    }

    #[test]
    fn apply_hook_overrides_hook可以在没有既有配置的槽上创建新的() {
        let mut hooks: Vec<HookSpec> = vec![];
        let replace = vec![r#"{"on":"runner","phase":"after","script":[["sign"]]}"#.to_string()];
        apply_hook_overrides(&mut hooks, &replace, &[], &[]).unwrap();
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0].on, HookOn::Runner);
        assert_eq!(hooks[0].phase, HookPhase::After);
        assert_eq!(hooks[0].timeout_secs, 1800, "省略 timeoutSecs 时用默认值，跟配置文件同一条规则");
    }

    #[test]
    fn apply_hook_overrides_hook对同一个槽重复替换被拒绝() {
        let mut hooks: Vec<HookSpec> = vec![];
        let replace = vec![
            r#"{"on":"client","phase":"after","script":[["a"]]}"#.to_string(),
            r#"{"on":"client","phase":"after","script":[["b"]]}"#.to_string(),
        ];
        let error = apply_hook_overrides(&mut hooks, &replace, &[], &[]).unwrap_err().to_string();
        assert!(error.contains("重复替换"), "{error}");
    }

    #[test]
    fn apply_hook_overrides_hook的timeout为0时报错() {
        let mut hooks: Vec<HookSpec> = vec![];
        let replace = vec![r#"{"on":"client","phase":"after","script":[["a"]],"timeoutSecs":0}"#.to_string()];
        let error = apply_hook_overrides(&mut hooks, &replace, &[], &[]).unwrap_err().to_string();
        assert!(error.contains("正整数"), "{error}");
    }

    #[test]
    fn apply_hook_overrides_hook的json格式错误时报错而不是panic() {
        let mut hooks: Vec<HookSpec> = vec![];
        let replace = vec!["not json".to_string()];
        assert!(apply_hook_overrides(&mut hooks, &replace, &[], &[]).is_err());
    }

    /// 核心契约（28 号 §二 原话）："追加不允许隐式修改timeout"——用一个已有非默认 timeout
    /// 的槽验证：追加步骤之后，timeout 必须原封不动。这是这组测试里最重要的一条，跟
    /// pull.rs 那边对 resume/rerun 的处理方式同一个思路：不能只看"追加成功了"，要具体验证
    /// "本该不变的东西真的没变"。
    #[test]
    fn apply_hook_overrides_append_hook追加到已有槽_原有timeout保持不变() {
        let mut hooks = vec![hook_spec(HookOn::Client, HookPhase::After, &["step1"], 99)];
        let append = vec![r#"{"on":"client","phase":"after","script":[["step2"]]}"#.to_string()];
        apply_hook_overrides(&mut hooks, &[], &append, &[]).unwrap();
        assert_eq!(hooks.len(), 1, "追加是原地扩展 script，不是新建第二个槽");
        assert_eq!(hooks[0].script, vec![vec!["step1".to_string()], vec!["step2".to_string()]]);
        assert_eq!(hooks[0].timeout_secs, 99, "追加不允许隐式修改已有槽的 timeout");
    }

    #[test]
    fn apply_hook_overrides_append_hook追加到不存在的槽时新建_用默认timeout() {
        let mut hooks: Vec<HookSpec> = vec![];
        let append = vec![r#"{"on":"runner","phase":"before","script":[["prepare"]]}"#.to_string()];
        apply_hook_overrides(&mut hooks, &[], &append, &[]).unwrap();
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0].timeout_secs, 1800);
    }

    /// 结构性验证："追加不允许隐式修改timeout"不是一条只靠自觉遵守的约定——`--append-hook`
    /// 的 JSON 载荷类型（`HookAppendSpec`）根本没有 `timeoutSecs` 字段，`deny_unknown_fields`
    /// 让手滑塞进这个字段得到一个响亮的解析错误，而不是被静默吞掉、也不是被悄悄采纳。
    #[test]
    fn apply_hook_overrides_append_hook携带timeoutsecs字段被结构性拒绝_不是静默忽略() {
        let mut hooks: Vec<HookSpec> = vec![];
        let append = vec![r#"{"on":"client","phase":"after","script":[["a"]],"timeoutSecs":600}"#.to_string()];
        let error = apply_hook_overrides(&mut hooks, &[], &append, &[]).unwrap_err().to_string();
        assert!(error.contains("timeoutSecs") || error.to_lowercase().contains("unknown field"), "{error}");
        assert!(hooks.is_empty(), "解析失败时不应该留下任何部分应用的痕迹");
    }

    #[test]
    fn apply_hook_overrides_append_hook多次追加同一个槽按顺序叠加_不算互斥() {
        let mut hooks: Vec<HookSpec> = vec![];
        let append = vec![
            r#"{"on":"client","phase":"after","script":[["step1"]]}"#.to_string(),
            r#"{"on":"client","phase":"after","script":[["step2"]]}"#.to_string(),
        ];
        apply_hook_overrides(&mut hooks, &[], &append, &[]).unwrap();
        assert_eq!(hooks[0].script, vec![vec!["step1".to_string()], vec!["step2".to_string()]], "多次追加应该按给出的顺序叠加，不是互斥报错");
    }

    #[test]
    fn apply_hook_overrides_no_hook清空指定槽() {
        let mut hooks = vec![
            hook_spec(HookOn::Client, HookPhase::After, &["a"], 60),
            hook_spec(HookOn::Runner, HookPhase::Before, &["b"], 60),
        ];
        apply_hook_overrides(&mut hooks, &[], &[], &["client.after".to_string()]).unwrap();
        assert_eq!(hooks.len(), 1, "只清空指定槽，不影响其它槽");
        assert_eq!(hooks[0].on, HookOn::Runner);
    }

    #[test]
    fn apply_hook_overrides_no_hook清空一个原本不存在的槽是无操作不是错误() {
        let mut hooks: Vec<HookSpec> = vec![];
        apply_hook_overrides(&mut hooks, &[], &[], &["client.after".to_string()]).unwrap();
        assert!(hooks.is_empty());
    }

    #[test]
    fn apply_hook_overrides_no_hook槽名格式错误时报错() {
        let mut hooks: Vec<HookSpec> = vec![];
        for bad in ["client", "client.maybe", "web.after", ""] {
            let error = apply_hook_overrides(&mut hooks, &[], &[], &[bad.to_string()]).unwrap_err().to_string();
            assert!(!error.is_empty(), "槽名 {bad:?} 应该报错");
        }
    }

    #[test]
    fn apply_hook_overrides_no_hook与hook撞在同一个槽时互斥() {
        let mut hooks: Vec<HookSpec> = vec![];
        let replace = vec![r#"{"on":"client","phase":"after","script":[["a"]]}"#.to_string()];
        let clear = vec!["client.after".to_string()];
        let error = apply_hook_overrides(&mut hooks, &replace, &[], &clear).unwrap_err().to_string();
        assert!(error.contains("互斥"), "{error}");
    }

    #[test]
    fn apply_hook_overrides_no_hook与append_hook撞在同一个槽时互斥() {
        let mut hooks: Vec<HookSpec> = vec![];
        let append = vec![r#"{"on":"client","phase":"after","script":[["a"]]}"#.to_string()];
        let clear = vec!["client.after".to_string()];
        let error = apply_hook_overrides(&mut hooks, &[], &append, &clear).unwrap_err().to_string();
        assert!(error.contains("互斥"), "{error}");
    }

    #[test]
    fn apply_hook_overrides_hook与append_hook撞在同一个槽时互斥() {
        let mut hooks: Vec<HookSpec> = vec![];
        let replace = vec![r#"{"on":"client","phase":"after","script":[["a"]]}"#.to_string()];
        let append = vec![r#"{"on":"client","phase":"after","script":[["b"]]}"#.to_string()];
        let error = apply_hook_overrides(&mut hooks, &replace, &append, &[]).unwrap_err().to_string();
        assert!(error.contains("互斥"), "{error}");
    }

    #[test]
    fn apply_hook_overrides_no_hook重复清空同一个槽是幂等不是错误() {
        let mut hooks = vec![hook_spec(HookOn::Client, HookPhase::After, &["a"], 60)];
        let clear = vec!["client.after".to_string(), "client.after".to_string()];
        apply_hook_overrides(&mut hooks, &[], &[], &clear).unwrap();
        assert!(hooks.is_empty());
    }

    /// 反证"不同槽独立"：三种操作同时命中三个不同的槽，互不干扰、都生效。
    #[test]
    fn apply_hook_overrides_不同槽独立_replace_append_clear同时生效互不干扰() {
        let mut hooks = vec![
            hook_spec(HookOn::Client, HookPhase::Before, &["old"], 30),
            hook_spec(HookOn::Runner, HookPhase::Before, &["keep"], 45),
        ];
        let replace = vec![r#"{"on":"client","phase":"before","script":[["new"]]}"#.to_string()];
        let append = vec![r#"{"on":"runner","phase":"after","script":[["appended"]]}"#.to_string()];
        let clear = vec!["runner.before".to_string()];
        apply_hook_overrides(&mut hooks, &replace, &append, &clear).unwrap();

        assert!(!hooks.iter().any(|h| h.on == HookOn::Runner && h.phase == HookPhase::Before), "runner.before 应该被清空");
        let replaced = hooks.iter().find(|h| h.on == HookOn::Client && h.phase == HookPhase::Before).unwrap();
        assert_eq!(replaced.script, vec![vec!["new".to_string()]], "client.before 应该被替换");
        let appended = hooks.iter().find(|h| h.on == HookOn::Runner && h.phase == HookPhase::After).unwrap();
        assert_eq!(appended.script, vec![vec!["appended".to_string()]], "runner.after 是全新追加出来的槽");
    }

    #[test]
    fn plugins_config_backward_compat_validation_and_zero_rules_hash_impact() {
        let legacy_toml = r#"
name = "acme-app"
manager_url = "https://forge.example.com"
token = "tok_test"
"#;
        let legacy: ProjectConfig = toml::from_str(legacy_toml).expect("无 [plugins] 的旧配置必须 100% 兼容");
        assert!(legacy.plugins.is_empty());

        let with_plugin_toml = r#"
name = "acme-app"
manager_url = "https://forge.example.com"
token = "tok_test"

[plugins.git]
version = "v0.1.0"
extra_commands = [["describe", "--tags", "--always"]]
"#;
        let cfg: ProjectConfig = toml::from_str(with_plugin_toml).expect("[plugins.git] 配置应合法解析");
        let git_entry = cfg.plugins.get("git").expect("应解析出 git 插件条目");
        assert!(git_entry.enabled, "enabled 默认必须为 true");
        assert_eq!(git_entry.version.as_deref(), Some("0.1.0"), "v0.1.0 应规范化为 0.1.0");
        assert_eq!(
            git_entry.options.get("extra_commands"),
            Some(&serde_json::json!([["describe", "--tags", "--always"]]))
        );

        // 增删 [plugins.*] 绝不改变 sync.exclude 与 rules_hash
        assert_eq!(
            crate::sync::compute_rules_hash(&legacy.sync.exclude),
            crate::sync::compute_rules_hash(&cfg.sync.exclude),
            "配置 [plugins.*] 不得改变 rules_hash，避免无谓重建远端 workspace"
        );

        // 非法插件名与非法版本号必须在解析期拒绝
        let bad_name: Result<ProjectConfig, _> = toml::from_str(
            r#"
name = "acme-app"
[plugins."../evil"]
enabled = true
"#,
        );
        assert!(bad_name.is_err(), "包含路径穿越的插件名必须被拒绝");

        let bad_ver: Result<ProjectConfig, _> = toml::from_str(
            r#"
name = "acme-app"
[plugins.git]
version = "latest"
"#,
        );
        assert!(bad_ver.is_err(), "非 SemVer 版本号必须被拒绝");
    }

    #[test]
    fn sync_engine_mode_parses_compatibly_and_preserves_rules_hash() {
        let omitted: ProjectConfig = toml::from_str("name = 'g'\n").unwrap();
        assert_eq!(omitted.sync_engine, None);

        let auto_cfg: ProjectConfig = toml::from_str("name = 'g'\nsync_engine = 'auto'\n").unwrap();
        assert_eq!(auto_cfg.sync_engine, Some(SyncEngineMode::Auto));

        let cas_cfg: ProjectConfig = toml::from_str("name = 'g'\nsync_engine = 'cas'\n").unwrap();
        assert_eq!(cas_cfg.sync_engine, Some(SyncEngineMode::Cas));
        assert_eq!(
            crate::sync::compute_rules_hash(&omitted.sync.exclude),
            crate::sync::compute_rules_hash(&cas_cfg.sync.exclude),
            "sync_engine 不得改变 rules_hash"
        );

        let bad: Result<ProjectConfig, _> = toml::from_str("name = 'g'\nsync_engine = 'legacy'\n");
        assert!(bad.is_err(), "非法 sync_engine 值应在解析期拒绝");
    }

    // ── 48 号 Phase 1（P1-1 / P1-2）版本门禁 + 两阶段任务解析与单层 extends 正反证 ──

    #[test]
    fn p1_1_min_forge_version_precheck_beats_unknown_field_and_preserves_rules_hash() {
        // 同时含 min_forge_version = "99.0.0" 与 [tasks.x] 未知字段 → 必须命中版本门禁，而不是 unknown field
        let future_toml = r#"
min_forge_version = "99.0.0"
name = "demo"
[tasks.x]
script = [["true"]]
future_unknown_field = 123
"#;
        let err = ProjectConfig::parse_config_str_with_version(
            future_toml,
            ".forge/config.toml",
            "v0.29.2",
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("forge update") && err.contains("99.0.0") && err.contains("0.29.2"),
            "必须命中版本过低并提示 forge update，实际: {err}"
        );
        assert!(
            !err.contains("unknown field"),
            "版本门禁必须抢在全量反序列化 unknown field 之前生效: {err}"
        );

        // 允许前导 v 且与 dev_base_version 正确比对
        let v_prefixed = "min_forge_version = 'v0.29.2'\nname = 'demo'\n";
        let cfg_v = ProjectConfig::parse_config_str_with_version(
            v_prefixed,
            ".forge/config.toml",
            "v0.29.2-3-g22444fc8-dirty",
        )
        .expect("dev 基线 0.29.2 应满足 min_forge_version = v0.29.2");
        assert_eq!(cfg_v.min_forge_version.as_deref(), Some("v0.29.2"));

        let err_dev_low = ProjectConfig::parse_config_str_with_version(
            "min_forge_version = '0.30.0'\nname = 'demo'\n",
            ".forge/config.toml",
            "v0.29.2-3-g22444fc8-dirty",
        )
        .unwrap_err()
        .to_string();
        assert!(err_dev_low.contains("forge update"), "{err_dev_low}");

        // 无 X.Y.Z 基线的开发串必须拒绝
        let err_unknown_dev = ProjectConfig::parse_config_str_with_version(
            "min_forge_version = '0.29.2'\nname = 'demo'\n",
            ".forge/config.toml",
            "unknown-build",
        )
        .unwrap_err()
        .to_string();
        assert!(err_unknown_dev.contains("unknown-build"), "{err_unknown_dev}");

        // 无 min_forge_version 但含 unknown field 时保留原报错并追加升级提示
        let typo_toml = "name = 'demo'\n[tasks.x]\nscript = [['true']]\ntaags = ['linux']\n";
        let err_typo = ProjectConfig::parse_config_str_with_version(
            typo_toml,
            ".forge/config.toml",
            "v0.29.2",
        )
        .unwrap_err()
        .to_string();
        assert!(err_typo.contains("unknown field") && err_typo.contains("taags"), "{err_typo}");
        assert!(err_typo.contains("forge update") && err_typo.contains("forge --version"), "{err_typo}");

        // 修改 min_forge_version 前后 compute_rules_hash 逐字节相等
        let cfg_plain = ProjectConfig::parse_config_str_with_version(
            "name = 'demo'\n",
            ".forge/config.toml",
            "v0.30.0",
        )
        .unwrap();
        let cfg_with_min = ProjectConfig::parse_config_str_with_version(
            "min_forge_version = '0.30.0'\nname = 'demo'\n",
            ".forge/config.toml",
            "v0.30.0",
        )
        .unwrap();
        assert_eq!(
            crate::sync::compute_rules_hash(&cfg_plain.sync.exclude),
            crate::sync::compute_rules_hash(&cfg_with_min.sync.exclude),
            "min_forge_version 绝不得改变 compute_rules_hash"
        );

        // 预留的第二道门禁函数 check_plugin_min_client_version
        assert!(check_plugin_min_client_version("demo-plugin", "0.1.0", "0.29.2", "v0.29.2").is_ok());
        let plugin_err = check_plugin_min_client_version("demo-plugin", "0.1.0", "0.30.0", "v0.29.2")
            .unwrap_err()
            .to_string();
        assert!(
            plugin_err.contains("demo-plugin@0.1.0") && plugin_err.contains("forge update"),
            "{plugin_err}"
        );
    }

    #[test]
    fn p1_2_two_stage_task_variants_and_single_level_extends() {
        // 正例：顶层省略 script，仅在 variants.* 声明 script；变体级 extends + 任务级 extends + 变体级插件浅覆盖
        let toml = r#"
name = "demo"

[images.img-r5]
source = "registry"
image = "example/r5:1"

[images.img-r4]
source = "registry"
image = "example/r4:1"

[tasks.base-archive]
default_variants = ["linux", "macos"]

[tasks.base-archive.variants.linux]
image = "img-r5"
tags = ["linux", "runner-a"]
user = "1000:1000"
network = "none"
script = [["bash", "build-linux.sh"]]
artifacts = ["out/linux.zip"]
[tasks.base-archive.variants.linux.plugins.demo]
mode = "fast"

[tasks.base-archive.variants.r4]
extends = "linux"
image = "img-r4"

[tasks.base-archive.variants.macos]
tags = ["macos-pool"]
script = [["bash", "build-macos.sh"]]
artifacts = ["out/macos.zip"]

[[tasks.base-archive.hooks]]
on = "client"
phase = "after"
script = [["bash", "verify.sh"]]
timeout_secs = 120

[tasks.signed-pkg]
extends = "base-archive"

[[tasks.signed-pkg.hooks]]
on = "client"
phase = "after"
plugin = "demo"
action = "export-pkg"
timeout_secs = 1800
"#;
        let cfg = ProjectConfig::parse_config_str_with_version(toml, ".forge/config.toml", "v0.30.0")
            .expect("合法的 variants + 单层 extends 配置应成功解析");

        let signed = &cfg.tasks["signed-pkg"];
        assert_eq!(signed.default_variants, vec!["linux", "macos"]);
        let r4 = signed.resolve_variant("r4").unwrap();
        assert_eq!(r4.image.as_deref(), Some("img-r4"));
        assert_eq!(r4.tags, vec!["linux", "runner-a"]);
        assert_eq!(r4.user, "1000:1000");
        assert_eq!(r4.network, "none");
        assert_eq!(r4.script, vec![vec!["bash".to_string(), "build-linux.sh".to_string()]]);
        let after = r4.client_after_hook().expect("应继承 signed-pkg 覆盖后的 client.after");
        assert_eq!(after.plugin.as_deref(), Some("demo"));
        assert_eq!(after.action.as_deref(), Some("export-pkg"));
        assert!(after.script.is_empty());
        assert_eq!(
            signed.variants["r4"].plugins["demo"].get("mode"),
            Some(&serde_json::json!("fast")),
            "变体级 extends 应继承父变体的 plugins options 覆盖"
        );

        // 反证 1：展开后仍缺 script 的变体必须拒绝
        let missing_script = r#"
name = "demo"
[tasks.t]
default_variants = ["a"]
[tasks.t.variants.a]
tags = ["linux"]
"#;
        let err = toml::from_str::<ProjectConfig>(missing_script).unwrap_err().to_string();
        assert!(err.contains("script 至少需要一个命令"), "{err}");

        // 反证 2：双层链式 task extends (A -> B -> C) 拒绝
        let chain_task = r#"
name = "demo"
[tasks.c]
script = [["true"]]
[tasks.b]
extends = "c"
[tasks.a]
extends = "b"
"#;
        let err = toml::from_str::<ProjectConfig>(chain_task).unwrap_err().to_string();
        assert!(err.contains("链式 extends"), "{err}");

        // 反证 3：task 自环 (A -> A) 拒绝
        let self_task = "name = 'demo'\n[tasks.a]\nextends = 'a'\nscript = [['true']]\n";
        let err = toml::from_str::<ProjectConfig>(self_task).unwrap_err().to_string();
        assert!(err.contains("自环"), "{err}");

        // 反证 4：变体级双层链式与自环拒绝
        let chain_var = r#"
name = "demo"
[tasks.t]
default_variants = ["v1"]
[tasks.t.variants.v1]
script = [["true"]]
[tasks.t.variants.v2]
extends = "v1"
[tasks.t.variants.v3]
extends = "v2"
"#;
        assert!(toml::from_str::<ProjectConfig>(chain_var).unwrap_err().to_string().contains("链式 extends"));

        let self_var = r#"
name = "demo"
[tasks.t]
default_variants = ["v1"]
[tasks.t.variants.v1]
extends = "v1"
script = [["true"]]
"#;
        assert!(toml::from_str::<ProjectConfig>(self_var).unwrap_err().to_string().contains("自环"));

        // 反证 5：合并后超 32 步预算在解析期拒绝
        let steps_31 = (0..31).map(|_| "[\"x\"]").collect::<Vec<_>>().join(",");
        let over_budget = format!(
            "name = 'demo'\n[tasks.t]\ndefault_variants = ['a']\nbefore_script = [{steps_31}]\n[tasks.t.variants.a]\nscript = [[\"a\"], [\"b\"]]\n"
        );
        assert!(toml::from_str::<ProjectConfig>(&over_budget).unwrap_err().to_string().contains("合计最多"));

        // 反证 6：HookSpec script 与 plugin 互斥 / action 脱离 plugin / 非 client.after 写 plugin
        let both_hook = r#"
name = "demo"
[tasks.t]
script = [["true"]]
[[tasks.t.hooks]]
on = "client"
phase = "after"
script = [["echo", "x"]]
plugin = "demo"
"#;
        assert!(toml::from_str::<ProjectConfig>(both_hook).unwrap_err().to_string().contains("二选一互斥"));

        let orphan_action = r#"
name = "demo"
[tasks.t]
script = [["true"]]
[[tasks.t.hooks]]
on = "client"
phase = "after"
script = [["echo", "x"]]
action = "do-it"
"#;
        assert!(toml::from_str::<ProjectConfig>(orphan_action).unwrap_err().to_string().contains("仅允许与 plugin 同用"));

        // 反证 7：变体级 plugins 禁止覆盖四个宿主保留键
        for reserved in PLUGIN_RESERVED_KEYS {
            let bad = format!(
                "name = 'demo'\n[tasks.t]\ndefault_variants = ['a']\n[tasks.t.variants.a]\nscript = [['true']]\n[tasks.t.variants.a.plugins.demo]\n{reserved} = 'hack'\n"
            );
            let err = toml::from_str::<ProjectConfig>(&bad).unwrap_err().to_string();
            assert!(err.contains("禁止覆盖宿主保留键") && err.contains(reserved), "{err}");
        }

        // 反证 8：定义 variants 但缺 default_variants 拒绝
        let no_defaults = r#"
name = "demo"
[tasks.t.variants.a]
script = [["true"]]
"#;
        assert!(toml::from_str::<ProjectConfig>(no_defaults).unwrap_err().to_string().contains("default_variants"));
    }
}
