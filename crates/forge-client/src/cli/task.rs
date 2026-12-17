//! task 选择与一次性覆盖的纯解析层。预览与后续提交必须消费同一个有效计划，不能各读一遍配置。
use super::{ExitCode, output::OutputFormat, run::RunArgs};
use crate::config::project::{
    HookOn, HookPhase, ImageSource, MAX_BEFORE_SCRIPT_BYTES, MAX_BEFORE_SCRIPT_STEPS,
    ProjectConfig, ProjectSyncConfig, TaskConfig, apply_hook_overrides, hook_budget_usage,
    resolve_run_image, resolve_task_config_image, validate_task_steps,
};
use anyhow::{Context, Result, bail};
use clap::Args;
use std::collections::BTreeMap;

/// 28 号 §二 通用 CLI 覆盖：`--hook`/`--append-hook`/`--no-hook` 三个 flag，跨全部四槽
/// （`--before`/`--append-before`/`--no-before` 是它们更早、专用于 runner.before 的别名，
/// 见各自文档注释——两组并存，不是重复）。抽成独立结构体是因为它同时被 `TaskOptions`
/// （`forge run --task`/`--dry-run`）和 `PullArgs`（`forge pull --task`，本批唯一的真实
/// client.after 执行入口）复用：两处都要让这三个 flag 真正影响各自读到的钩子配置，不能
/// 只在 dry-run 预览里"看起来生效"、pull 真跑时却没接上（那是两条路径本该一致却分叉的
/// 那类缺陷，见 09 号 §90/§66 那一族）。
///
/// 互斥判定不是 clap 层面的 `conflicts_with`——三个 flag 各自允许多次出现、且可以同时
/// 命中不同的槽，clap 的静态互斥表达不了"同一个槽"这种运行期内容相关的约束，实际互斥
/// 逻辑在 [`crate::config::project::apply_hook_overrides`] 里。
#[derive(Args, Debug, Clone, Default)]
pub struct HookOverrideArgs {
    /// 替换对应槽——JSON 本身携带 `on`/`phase`，据此决定替换哪个槽，不需要额外传槽名：
    /// `--hook '{"on":"client","phase":"after","script":[["bash","export.sh"]],"timeoutSecs":600}'`。
    /// 可重复，但**同一个槽只能被替换一次**（"重复替换拒绝"）；同一个槽被 `--append-hook`/
    /// `--no-hook` 同时命中时报错互斥（"同槽多种操作互斥"），不同槽互不影响（"不同槽独立"）。
    #[arg(long = "hook")]
    pub hook: Vec<String>,
    /// 在指定槽末尾追加步骤，目标槽不存在时新建（用默认 1800 秒 timeout）：
    /// `--append-hook '{"on":"client","phase":"after","script":[["bash","step2.sh"]]}'`。
    /// 刻意没有 `timeoutSecs` 字段——"追加不允许隐式修改timeout"，带了这个字段会被结构性
    /// 拒绝（`deny_unknown_fields`），不是被悄悄忽略。可重复，多次追加同一个槽按顺序叠加，
    /// 不算互斥（互斥指的是"追加"与"替换"/"清空"这两类不同操作撞在同一个槽上）。
    #[arg(long = "append-hook")]
    pub append_hook: Vec<String>,
    /// 清空指定槽，参数是槽名 `<on>.<phase>`：`--no-hook client.after`（28 号 §二原文例子）。
    /// 可重复以清空多个槽；同一个槽多次 `--no-hook` 幂等。
    #[arg(long = "no-hook")]
    pub no_hook: Vec<String>,
}

impl HookOverrideArgs {
    pub fn is_active(&self) -> bool {
        !self.hook.is_empty() || !self.append_hook.is_empty() || !self.no_hook.is_empty()
    }

    /// 把这组 CLI 覆盖应用到已经解析好的钩子列表上——`cli::task::resolve_effective` 与
    /// `cli::pull::run_client_after_hook` 共用这一个方法，不是各自重复调
    /// `apply_hook_overrides` 再各自处理错误文案（§67：同一个动作的多个调用点，照抄已经
    /// 做对的那一份）。
    pub fn apply(&self, hooks: &mut Vec<crate::config::project::HookSpec>) -> Result<()> {
        apply_hook_overrides(hooks, &self.hook, &self.append_hook, &self.no_hook)
    }
}

#[derive(Args, Debug, Clone, Default)]
pub struct TaskOptions {
    /// 显式选择 [tasks.<name>]；不按外部命令名称猜 task。
    #[arg(long)]
    pub task: Option<String>,
    /// 显式选择 [tasks.<name>.variants.<variant>]，锁定该变体并禁用自动选路与回退。
    #[arg(long)]
    pub variant: Option<String>,
    /// 替换准备列表；每次提供一个 JSON argv 数组，可重复。
    #[arg(long, conflicts_with_all = ["append_before", "no_before"])]
    pub before: Vec<String>,
    /// 在配置准备列表末尾追加一个 JSON argv 数组，可重复。
    #[arg(long, conflicts_with_all = ["before", "no_before"])]
    pub append_before: Vec<String>,
    /// 清空本次准备列表，与替换/追加互斥。
    #[arg(long, conflicts_with_all = ["before", "append_before"])]
    pub no_before: bool,
    #[command(flatten)]
    pub hooks: HookOverrideArgs,
    /// 只读预览最终有效配置，不联网、不启动 daemon、不创建 job。
    #[arg(long)]
    pub dry_run: bool,
}

impl TaskOptions {
    pub fn is_active(&self) -> bool {
        self.task.is_some()
            || self.variant.is_some()
            || !self.before.is_empty()
            || !self.append_before.is_empty()
            || self.no_before
            || self.hooks.is_active()
            || self.dry_run
    }
}

#[derive(Debug, Clone)]
pub struct EffectiveInvocation {
    pub task_name: Option<String>,
    /// 若选定了具名变体，记录变体名；无 variants 的普通 task 或动态 run 为 `None`。
    pub variant_name: Option<String>,
    /// 是否由用户显式通过 `--variant <NAME>` 锁定。
    pub explicit_variant: bool,
    pub config: TaskConfig,
    pub image: Option<ImageSource>,
    pub image_origin: &'static str,
    pub sync: ProjectSyncConfig,
    /// 冻结的 CLI 钩子覆盖参数（透传给自动 `pull`，保持单一真相）。
    pub hook_overrides: HookOverrideArgs,
    /// 变体级插件 `options` 浅覆盖（`[tasks.<t>.variants.<v>.plugins.<name>]`）。
    pub variant_plugins: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
}

/// 一次 `forge run` 调用解析后的完整任务执行计划（支持单目标或 `auto` 多变体候选）。
#[derive(Debug, Clone)]
pub struct TaskPlan {
    /// 按优先级排序的候选列表：单目标/锁定 `--variant` 时长度为 1；`auto` 选路时按 `default_variants` 排序。
    pub candidates: Vec<EffectiveInvocation>,
    /// 是否为 `auto` 多后端选路模式（定义了 `variants` 且未传 `--variant`）。
    pub auto_routing: bool,
}

impl TaskPlan {
    pub fn single(effective: EffectiveInvocation) -> Self {
        Self {
            candidates: vec![effective],
            auto_routing: false,
        }
    }

    pub fn primary(&self) -> &EffectiveInvocation {
        &self.candidates[0]
    }

    pub fn summary(&self) -> String {
        if !self.auto_routing || self.candidates.len() <= 1 {
            return self.primary().summary();
        }
        let source = self
            .primary()
            .task_name
            .as_ref()
            .map(|name| format!("tasks.{name}"))
            .unwrap_or_else(|| "dynamic/run".into());
        let names: Vec<&str> = self
            .candidates
            .iter()
            .filter_map(|c| c.variant_name.as_deref())
            .collect();
        format!(
            "○ 调用配置: source={source} · mode=auto · default_variants=[{}]",
            names.join(", ")
        )
    }
}

impl EffectiveInvocation {
    pub fn project_for_execution(&self, base: &ProjectConfig) -> ProjectConfig {
        let mut project = base.clone();
        project.run = crate::config::RunConfig { image: self.config.image.clone(), user: self.config.user.clone(), network: self.config.network.clone(), env: self.config.env.clone(), artifacts: self.config.artifacts.clone() };
        project.tags = self.config.tags.clone();
        project.cache = self.config.cache.clone();
        project.relay = self.config.relay.clone();
        project.sync = self.sync.clone();
        project
    }

    pub fn needs_execution_plan(&self) -> bool {
        !self.config.before_script.is_empty() || self.config.script.len() != 1
    }

    pub fn wire_command(&self) -> &[String] {
        if self.needs_execution_plan() { &[] } else { &self.config.script[0] }
    }

    pub fn attach_execution_plan(&self, request: forge_proto::generated::create_build_request::CreateBuildRequest) -> Result<forge_proto::generated::create_build_request::CreateBuildRequest> {
        if !self.needs_execution_plan() { return Ok(request); }
        validate_task_steps(&self.config)?;
        let mut value = serde_json::to_value(request)?;
        value["command"] = serde_json::json!([]);
        value["config"]["executionPlan"] = serde_json::json!({ "beforeScript": self.config.before_script, "script": self.config.script });
        Ok(serde_json::from_value(value)?)
    }

    fn image_mode(&self) -> &'static str {
        match &self.image {
            None => "none",
            Some(ImageSource::Registry { .. }) => "registry",
            Some(ImageSource::Dockerfile { .. }) => "dockerfile",
            Some(ImageSource::Archive { .. }) => "archive",
        }
    }

    /// 默认摘要只含结构信息；不回显 argv、env 值或镜像地址中的潜在凭据。
    pub fn summary(&self) -> String {
        let source = match (&self.task_name, &self.variant_name) {
            (Some(name), Some(variant)) => format!("tasks.{name}（variant={variant}）"),
            (Some(name), None) => format!("tasks.{name}"),
            (None, _) => "dynamic/run".into(),
        };
        format!(
            "○ 调用配置: source={source} · image={}（{}） · before={} · script={}",
            self.image_mode(),
            self.image_origin,
            self.config.before_script.len(),
            self.config.script.len()
        )
    }
}

fn parse_json_steps(values: &[String], flag: &str) -> Result<Vec<Vec<String>>> {
    values
        .iter()
        .map(|raw| {
            serde_json::from_str::<Vec<String>>(raw).map_err(|_| {
                anyhow::anyhow!(
                    "{flag} 每次必须提供一个 JSON argv 数组，例如 '[\"bash\",\"prepare.sh\"]'"
                )
            })
        })
        .collect()
}

fn lookup_task<'a>(project: &'a ProjectConfig, name: &str) -> Result<&'a TaskConfig> {
    match project.tasks.get(name) {
        Some(task) => Ok(task),
        None => {
            let mut near: Vec<_> = project
                .tasks
                .keys()
                .filter(|key| key.eq_ignore_ascii_case(name))
                .cloned()
                .collect();
            near.sort();
            if near.is_empty() {
                bail!("未定义 task: {name}");
            }
            bail!(
                "未定义 task: {name}（名称区分大小写）；是否指 {}？",
                near.join("、")
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_single_config(
    project: &ProjectConfig,
    task_name: Option<&str>,
    variant_name: Option<&str>,
    explicit_variant: bool,
    mut config: TaskConfig,
    variant_plugins: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
    args: &RunArgs,
    command: &[String],
    options: &TaskOptions,
) -> Result<EffectiveInvocation> {
    // 动态 argv 覆盖整个主步骤列表，不保留 task 里第二步及以后的旧命令。
    if !command.is_empty() {
        config.script = vec![command.to_vec()];
    }
    if options.no_before {
        config.before_script.clear();
    }
    if !options.before.is_empty() {
        config.before_script = parse_json_steps(&options.before, "--before")?;
    }
    config
        .before_script
        .extend(parse_json_steps(&options.append_before, "--append-before")?);
    options.hooks.apply(&mut config.hooks)?;
    if options.hooks.no_hook.iter().any(|slot| {
        matches!(
            crate::config::project::parse_hook_slot(slot),
            Ok((HookOn::Runner, HookPhase::Before))
        )
    }) {
        config.before_script.clear();
    }
    let selected = ProjectConfig {
        tags: config.tags.clone(),
        relay: config.relay.clone(),
        ..project.clone()
    };
    config.tags = super::run::resolve_tags(&selected, args);
    if !args.artifacts.is_empty() {
        config.artifacts = args.artifacts.clone();
    }
    config.relay.enabled = super::run::resolve_relay_enabled(&selected, args);
    // 新步骤预算不追溯限制原有纯动态 argv；预览与旧调用必须一致。
    if task_name.is_some()
        || !options.before.is_empty()
        || !options.append_before.is_empty()
        || options.no_before
        || options.hooks.is_active()
    {
        validate_task_steps(&config)?;
    } else if config.script.is_empty() {
        bail!("缺少远端命令");
    }
    let image = if let Some(name) = task_name {
        let label = match variant_name {
            Some(v) => format!("{name}.variants.{v}"),
            None => name.to_string(),
        };
        resolve_task_config_image(project, &label, &config, args.image.as_deref())
            .with_context(|| {
                format!("[tasks.{label}] 不继承 [run]；请核对该 task 的 image 或 --image 覆盖")
            })?
            .cloned()
    } else {
        resolve_run_image(project, args.image.as_deref())?.cloned()
    };
    if let Some(key) = &args.image {
        config.image = Some(key.clone());
    }
    // 保留旧动态模式的 images.build 回退，但把实际选中的 key 显式放进有效计划。
    if task_name.is_none() && config.image.is_none() && image.is_some() {
        config.image = Some("build".into());
    }
    let mut sync = project.sync.clone();
    sync.exclude = super::run::resolve_exclude(project, args);
    let image_origin = if args.image.is_some() {
        "CLI --image"
    } else if task_name.is_some() {
        "task 配置，不继承 [run]"
    } else if project.run.image.is_some() {
        "[run].image"
    } else if image.is_some() {
        "[images.build] 隐式约定"
    } else {
        "未配置镜像"
    };
    Ok(EffectiveInvocation {
        task_name: task_name.map(str::to_string),
        variant_name: variant_name.map(str::to_string),
        explicit_variant,
        config,
        image,
        image_origin,
        sync,
        hook_overrides: options.hooks.clone(),
        variant_plugins,
    })
}

pub fn resolve_task_plan(
    project: &ProjectConfig,
    args: &RunArgs,
    command: &[String],
    options: &TaskOptions,
) -> Result<TaskPlan> {
    let modes = usize::from(!options.before.is_empty())
        + usize::from(!options.append_before.is_empty())
        + usize::from(options.no_before);
    if modes > 1 {
        bail!("--before、--append-before、--no-before 互斥");
    }
    if options.variant.is_some() && options.task.is_none() {
        bail!("--variant 必须与 --task 一起使用");
    }
    let Some(name) = options.task.as_deref() else {
        let base = TaskConfig {
            image: project.run.image.clone(),
            tags: project.tags.clone(),
            artifacts: project.run.artifacts.clone(),
            env: project.run.env.clone(),
            user: project.run.user.clone(),
            network: project.run.network.clone(),
            cache: project.cache.clone(),
            relay: project.relay.clone(),
            ..TaskConfig::default()
        };
        let eff = resolve_single_config(
            project,
            None,
            None,
            false,
            base,
            BTreeMap::new(),
            args,
            command,
            options,
        )?;
        return Ok(TaskPlan::single(eff));
    };

    let task = lookup_task(project, name)?;
    if !task.has_variants() {
        if let Some(variant) = options.variant.as_deref() {
            bail!("task `{name}` 未定义 variants，不能使用 --variant {variant}");
        }
        let eff = resolve_single_config(
            project,
            Some(name),
            None,
            false,
            task.clone(),
            BTreeMap::new(),
            args,
            command,
            options,
        )?;
        return Ok(TaskPlan::single(eff));
    }

    if let Some(variant_name) = options.variant.as_deref() {
        let merged = task.resolve_variant(variant_name)?;
        let variant_plugins = task
            .variants
            .get(variant_name)
            .map(|v| v.plugins.clone())
            .unwrap_or_default();
        let eff = resolve_single_config(
            project,
            Some(name),
            Some(variant_name),
            true,
            merged,
            variant_plugins,
            args,
            command,
            options,
        )?;
        return Ok(TaskPlan::single(eff));
    }

    let mut candidates = Vec::with_capacity(task.default_variants.len());
    for variant_name in &task.default_variants {
        let merged = task.resolve_variant(variant_name)?;
        let variant_plugins = task
            .variants
            .get(variant_name)
            .map(|v| v.plugins.clone())
            .unwrap_or_default();
        let eff = resolve_single_config(
            project,
            Some(name),
            Some(variant_name),
            false,
            merged,
            variant_plugins,
            args,
            command,
            options,
        )?;
        candidates.push(eff);
    }
    Ok(TaskPlan {
        candidates,
        auto_routing: true,
    })
}

pub fn resolve_effective(
    project: &ProjectConfig,
    args: &RunArgs,
    command: &[String],
    options: &TaskOptions,
) -> Result<EffectiveInvocation> {
    let plan = resolve_task_plan(project, args, command, options)?;
    Ok(plan.candidates.into_iter().next().expect("TaskPlan 至少包含 1 个候选"))
}

/// `--task`/`--dry-run`/钩子覆盖生效时的入口结果。
pub enum TaskEntry {
    /// 已经在 `cli::task` 里处理完（dry-run 打了预览、或形态本阶段跑不了已拒绝）——调用方
    /// 直接以这个码退出。
    Done(ExitCode),
    /// 可以走**真实**执行链路。携带的就是这里解析出来的那份 [`TaskPlan`]——
    /// run 侧必须消费它，不许自己再解析一次配置。
    Proceed(Box<TaskPlan>),
}

/// 本阶段（48 号 Phase 2）能真跑的 task 形态：**单步、无 before_script、无 runner 侧钩子**；
/// 任务级 `client.before` 与 `client.after`（传统 `script` 及 FPP v2 `plugin` / `artifact.process`）已全面放行闭环。
pub fn runnable_rejection(effective: &EffectiveInvocation) -> Option<String> {
    let config = &effective.config;
    if !config.before_script.is_empty() || config.script.len() != 1 {
        return Some(format!(
            "这个 task 需要执行计划（before {} 步 · script {} 步）——多步/准备步骤的链路在阶段 5/5b，本阶段只能跑**单步且无 before**的 task",
            config.before_script.len(),
            config.script.len()
        ));
    }
    let runner_hooks = config
        .hooks
        .iter()
        .filter(|h| h.on == HookOn::Runner)
        .count();
    if runner_hooks > 0 {
        return Some(format!(
            "这个 task 声明了 {runner_hooks} 个钩子——runner 侧钩子要等阶段 6 的钩子接线"
        ));
    }
    None
}

fn effective_plugins_preview(
    project: &ProjectConfig,
    variant_plugins: &BTreeMap<String, BTreeMap<String, serde_json::Value>>,
) -> serde_json::Value {
    let mut out = serde_json::Map::new();
    for (name, entry) in &project.plugins {
        let mut options = entry.options.clone();
        if let Some(overrides) = variant_plugins.get(name) {
            for (k, v) in overrides {
                options.insert(k.clone(), v.clone());
            }
        }
        out.insert(
            name.clone(),
            serde_json::json!({
                "enabled": entry.enabled,
                "version": entry.version,
                "options": options,
            }),
        );
    }
    serde_json::Value::Object(out)
}

fn build_single_preview_json(
    project_root: &std::path::Path,
    project: &ProjectConfig,
    plan: &EffectiveInvocation,
) -> Result<serde_json::Value> {
    let mut env_keys: Vec<_> = plan.config.env.keys().cloned().collect();
    env_keys.sort();
    let image_mode = plan.image_mode();
    let hooks = plan.config.normalized_hooks()?;
    const ALL_SLOTS: [(HookOn, HookPhase); 4] = [
        (HookOn::Client, HookPhase::Before),
        (HookOn::Runner, HookPhase::Before),
        (HookOn::Runner, HookPhase::After),
        (HookOn::Client, HookPhase::After),
    ];
    let hooks_preview: Vec<_> = ALL_SLOTS
        .iter()
        .map(|(on, phase)| {
            let configured = hooks.iter().find(|h| h.on == *on && h.phase == *phase);
            let position = match on {
                HookOn::Client => "本机（发起构建的这台机器）",
                HookOn::Runner => "远端构建机",
            };
            let mut obj = serde_json::json!({
                "on": on, "phase": phase, "executionPosition": position,
                "configured": configured.is_some(),
                "steps": configured.map(|h| h.script.len()).unwrap_or(0),
                "timeoutSecs": configured.map(|h| h.timeout_secs),
            });
            if let Some(h) = configured
                && let Some(plugin) = &h.plugin
            {
                obj["plugin"] = serde_json::json!(plugin);
                if let Some(action) = &h.action {
                    obj["action"] = serde_json::json!(action);
                }
            }
            obj
        })
        .collect();

    let usage = hook_budget_usage(&plan.config);
    let budget = serde_json::json!({
        "runner": {
            "note": "before_script + script + on=runner 的 hooks 合计（同一个预算池）",
            "steps": { "used": usage.runner_steps, "limit": MAX_BEFORE_SCRIPT_STEPS },
            "bytes": { "used": usage.runner_bytes, "limit": MAX_BEFORE_SCRIPT_BYTES },
        },
        "client": {
            "note": "on=client 的 hooks 合计——与 runner 侧完全独立的预算池，不能互相借用",
            "steps": { "used": usage.client_steps, "limit": MAX_BEFORE_SCRIPT_STEPS },
            "bytes": { "used": usage.client_bytes, "limit": MAX_BEFORE_SCRIPT_BYTES },
        },
    });

    let workspace_tag = crate::state::workspace_tag_for(project_root);
    let mut preview = serde_json::json!({
        "source": plan.task_name.as_ref().map(|name| format!("tasks.{name}")).unwrap_or_else(|| "dynamic/run".into()),
        "inheritsRun": plan.task_name.is_none(),
        "note": if plan.task_name.is_some() { "task 不继承 [run]；image=none 是合法的宿主机执行配置" } else { "动态命令沿用既有 [run] 和项目默认配置" },
        "cwd": project_root.display().to_string(),
        "workspaceTag": workspace_tag,
        "workspaceTagNote": "workspaceTag 只由发起目录的绝对路径决定，换目录（即使是同一个工程的另一份 worktree/副本）会得到不同的 tag，对应 runner 上是一个全新的空 workspace——本次同步大概率是全量，不是增量；这条不查网络，只说明本地这一半的事实",
        "hooks": hooks_preview,
        "budget": budget,
        "beforeScript": plan.config.before_script, "script": plan.config.script,
        "image": { "key": plan.config.image, "source": image_mode, "origin": plan.image_origin }, "tags": plan.config.tags,
        "artifacts": plan.config.artifacts, "envKeys": env_keys, "user": plan.config.user,
        "network": plan.config.network, "cache": plan.config.cache, "relay": plan.config.relay,
        "sync": plan.sync,
    });
    if let Some(variant) = &plan.variant_name {
        preview["variant"] = serde_json::json!(variant);
        preview["explicitVariant"] = serde_json::json!(plan.explicit_variant);
        preview["plugins"] = effective_plugins_preview(project, &plan.variant_plugins);
    }
    Ok(preview)
}

/// task/hook 的入口：在 main 的日志/报告初始化之前执行（避免预览写盘或触发网络）。
///
/// - `--dry-run`：打印预览后结束（零网络）；
/// - 其余：形态可跑（见 [`runnable_rejection`]）⇒ [`TaskEntry::Proceed`]，否则拒绝并说明原因。
pub async fn task_entry(
    args: &RunArgs,
    command: &[String],
    options: &TaskOptions,
    output: Option<OutputFormat>,
) -> TaskEntry {
    let resolved = (|| -> Result<(TaskPlan, std::path::PathBuf, ProjectConfig)> {
        if options.dry_run && matches!(output, Some(OutputFormat::Ndjson)) {
            bail!("--dry-run 不产生构建事件流，请使用默认输出或 --output json");
        }
        let cwd = std::env::current_dir()?;
        let (project_root, project) = ProjectConfig::discover(&cwd)?;
        let plan = resolve_task_plan(&project, args, command, options)?;
        Ok((plan, project_root, project))
    })();
    let (plan, project_root, project) = match resolved {
        Ok(value) => value,
        Err(error) => {
            eprintln!("✕ 配置解析失败: {error:#}");
            return TaskEntry::Done(ExitCode::Usage);
        }
    };
    if !options.dry_run {
        // 摘要先打：无论接下来是"拒绝"还是"开跑"，用户都该看到这次用的是哪份配置。
        eprintln!("{}", plan.summary());
        for candidate in &plan.candidates {
            if let Some(reason) = runnable_rejection(candidate) {
                if let Some(v) = &candidate.variant_name {
                    eprintln!("✕ variant `{v}`: {reason}；未创建 job");
                } else {
                    eprintln!("✕ {reason}；未创建 job");
                }
                return TaskEntry::Done(ExitCode::Usage);
            }
        }
        return TaskEntry::Proceed(Box::new(plan));
    }

    let preview = if plan.auto_routing {
        // auto 多变体预览：输出 defaultVariants 顺序以及 task.variants 下**全部**变体的展开预览（含回滚变体）。
        let task_name = plan
            .primary()
            .task_name
            .as_deref()
            .expect("auto_routing 必然存在 task_name");
        let raw_task = &project.tasks[task_name];
        let mut variants_map = serde_json::Map::new();
        let mut resolved_variants: Vec<(String, EffectiveInvocation)> = Vec::new();
        for (v_name, variant_cfg) in &raw_task.variants {
            let resolved_v = match raw_task.resolve_variant(v_name).and_then(|merged| {
                resolve_single_config(
                    &project,
                    Some(task_name),
                    Some(v_name),
                    false,
                    merged,
                    variant_cfg.plugins.clone(),
                    args,
                    command,
                    options,
                )
            }) {
                Ok(eff) => eff,
                Err(err) => {
                    eprintln!("✕ 变体 `{v_name}` 预览展开失败: {err:#}");
                    return TaskEntry::Done(ExitCode::Usage);
                }
            };
            match build_single_preview_json(&project_root, &project, &resolved_v) {
                Ok(v_json) => {
                    variants_map.insert(v_name.clone(), v_json);
                }
                Err(err) => {
                    eprintln!("✕ 钩子配置解析失败: {err:#}");
                    return TaskEntry::Done(ExitCode::Usage);
                }
            }
            resolved_variants.push((v_name.clone(), resolved_v));
        }
        // 离线校验全部变体的插件 optionsSchema、minClientVersion 与 HookSpec.action ∈ manifest.actions（零网络、零落盘）
        let check_refs: Vec<crate::plugins::OfflineTaskCandidate<'_>> = resolved_variants
            .iter()
            .map(|(v, eff)| crate::plugins::OfflineTaskCandidate {
                variant_name: Some(v.as_str()),
                config: &eff.config,
                variant_plugins: &eff.variant_plugins,
            })
            .collect();
        if let Err(err) = crate::plugins::validate_task_plugins_offline(
            &project_root,
            &project,
            task_name,
            &check_refs,
        )
        .await
        {
            eprintln!("✕ 插件配置校验失败: {err:#}");
            return TaskEntry::Done(ExitCode::Usage);
        }
        let workspace_tag = crate::state::workspace_tag_for(&project_root);
        serde_json::json!({
            "source": format!("tasks.{task_name}"),
            "mode": "auto",
            "inheritsRun": false,
            "note": "task 不继承 [run]；image=none 是合法的宿主机执行配置",
            "cwd": project_root.display().to_string(),
            "workspaceTag": workspace_tag,
            "workspaceTagNote": "workspaceTag 只由发起目录的绝对路径决定，换目录（即使是同一个工程的另一份 worktree/副本）会得到不同的 tag，对应 runner 上是一个全新的空 workspace——本次同步大概率是全量，不是增量；这条不查网络，只说明本地这一半的事实",
            "defaultVariants": raw_task.default_variants,
            "variants": variants_map,
        })
    } else {
        let primary = plan.primary();
        let label = primary.task_name.as_deref().unwrap_or("dynamic/run");
        let check_refs = vec![crate::plugins::OfflineTaskCandidate {
            variant_name: primary.variant_name.as_deref(),
            config: &primary.config,
            variant_plugins: &primary.variant_plugins,
        }];
        if let Err(err) = crate::plugins::validate_task_plugins_offline(
            &project_root,
            &project,
            label,
            &check_refs,
        )
        .await
        {
            eprintln!("✕ 插件配置校验失败: {err:#}");
            return TaskEntry::Done(ExitCode::Usage);
        }
        match build_single_preview_json(&project_root, &project, primary) {
            Ok(v) => v,
            Err(error) => {
                eprintln!("✕ 钩子配置解析失败: {error:#}");
                return TaskEntry::Done(ExitCode::Usage);
            }
        }
    };

    use std::io::Write;
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    if let Err(error) = serde_json::to_writer_pretty(&mut lock, &preview)
        .map_err(std::io::Error::other)
        .and_then(|_| writeln!(lock))
    {
        eprintln!("✕ 配置预览输出失败: {error}");
        return TaskEntry::Done(ExitCode::Infra);
    }
    TaskEntry::Done(ExitCode::Success)
}
