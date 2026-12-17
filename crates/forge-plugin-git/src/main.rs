//! `forge-plugin-git` —— 官方 Git 只读命令预采集插件（docs/design/47 §4.3）。
//!
//! 职责：
//!   1. 从 `stdin` 读取 `forge-client` 传入的采集请求 JSON（`projectRoot` + `options`）；
//!   2. 严格校验 `options.extra_commands`（拒绝任何写操作、网络拉推或任意代码执行参数）；
//!   3. 使用多线程（`std::thread::scope`）并发运行 `git --no-optional-locks -c core.quotepath=false`
//!      （配合 `GIT_NO_LAZY_FETCH=1`、`GIT_TERMINAL_PROMPT=0`），不抢占本地 `.git/index.lock`；
//!   4. 全量覆盖 `acme_android` 7 类构建/发布期只读 Git 命令：
//!      - shallow clone 下对 `rev-list --count HEAD` 生成 `exit 128` 诚实拦截快照（绝不伪造浅克隆计数）；
//!      - detached HEAD 下原样保留 `symbolic-ref` 的 `exit 1`；
//!      - 双向归一化 `${FORGE_WORKSPACE}` 路径参数；
//!      - 对 `diff` / `status` 施加 UTF-8 边界安全配额截断，确保插件总 JSON 输出恒低于 512 KiB 硬上限，
//!        同时保证非空脏工作区 `diff` 截断后依然非空（绝不漏放业务发布门禁）。

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result, bail};
use forge_proto::plugin_runtime::{CommandShimEntry, CommandShimSnapshot};
use serde::{Deserialize, Serialize};

pub const WORKSPACE_PLACEHOLDER: &str = "${FORGE_WORKSPACE}";

/// 单条 `diff` / `status` 输出的最大 UTF-8 字节配额，确保最终 JSON 恒低于 Client 512 KiB 硬上限。
const MAX_DIFF_STDOUT_BYTES: usize = 140 * 1024;
const MAX_CACHED_DIFF_STDOUT_BYTES: usize = 56 * 1024;
const MAX_STATUS_STDOUT_BYTES: usize = 40 * 1024;
const MAX_GENERIC_STDOUT_BYTES: usize = 64 * 1024;
const MAX_STDERR_BYTES: usize = 16 * 1024;
/// 插件总 JSON 响应的自我预算上限（留足余量低于 Client 侧 512 KiB = 524,288 字节硬阈值）。
const TOTAL_OUTPUT_BUDGET_BYTES: usize = 490 * 1024;
const TRUNCATION_SUFFIX: &str = "\n... [truncated by forge-plugin-git]\n";

const SHALLOW_REV_LIST_FATAL: &str = "fatal: [forge-plugin-git] 当前本地仓库为 shallow clone，git rev-list --count HEAD 计数不可信，已拦截；请先执行 git fetch --unshallow\n";

fn default_protocol_version() -> u32 {
    1
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginCollectRequest {
    #[serde(default = "default_protocol_version")]
    pub protocol_version: u32,
    #[serde(default)]
    pub plugin_name: String,
    pub project_root: String,
    #[serde(default)]
    pub options: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginCollectResponse {
    pub protocol_version: u32,
    pub shims: Vec<CommandShimSnapshot>,
}

#[derive(Debug, Clone)]
struct PlannedGitCommand {
    /// 落入 `data/git.json` 的归一化参数数组（路径已表达为 `${FORGE_WORKSPACE}`）。
    normalized_argv: Vec<String>,
    /// 在本机 `project_root` 实际传给 `git` 的参数数组；`None` 表示直接写入合成结果（如 shallow 拦截）。
    exec_argv: Option<Vec<String>>,
    synthetic: Option<(String, String, i32)>,
    stdout_quota: usize,
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("forge-plugin-git {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if let Some(first) = args.first()
        && first != "collect"
    {
        eprintln!("[forge-plugin-git] 不支持的子命令: {first}（预期: collect 或无参数）");
        std::process::exit(2);
    }

    if let Err(err) = run_stdio() {
        eprintln!("[forge-plugin-git] {err:#}");
        std::process::exit(1);
    }
}

fn run_stdio() -> Result<()> {
    let mut raw = String::new();
    io::stdin()
        .read_to_string(&mut raw)
        .context("读取插件 stdin 请求失败")?;
    let req: PluginCollectRequest =
        serde_json::from_str(&raw).context("解析插件 stdin JSON 请求失败")?;
    let resp = collect(&req)?;
    let out = serde_json::to_vec(&resp).context("序列化插件响应失败")?;
    let mut stdout = io::stdout().lock();
    stdout.write_all(&out).context("写出插件 stdout 失败")?;
    stdout.flush().context("刷新插件 stdout 失败")?;
    Ok(())
}

/// 核心采集入口（纯函数化以便单元与集成测试直接调用）。
pub fn collect(req: &PluginCollectRequest) -> Result<PluginCollectResponse> {
    if req.protocol_version != 1 {
        bail!("不支持的插件协议版本: {}（当前仅支持 1）", req.protocol_version);
    }
    let root_path = PathBuf::from(&req.project_root);
    if !root_path.exists() {
        bail!("projectRoot 不存在: {}", req.project_root);
    }
    let canonical_root = std::fs::canonicalize(&root_path).unwrap_or_else(|_| root_path.clone());

    // 先校验 options.extra_commands：即便仓库非 git 或配置写错，也能在配置期立即拦截禁写子命令。
    let extra_argvs = parse_and_validate_extra_commands(&req.options)?;

    // 探测当前目录是否处于 Git 工作树内；非 Git 工程平滑返回空 shims，不阻断普通构建。
    let inside = run_git_raw(&root_path, &["rev-parse", "--is-inside-work-tree"]);
    match inside {
        Ok((_, out, _, 0)) if out.trim() == "true" => {}
        _ => {
            return Ok(PluginCollectResponse {
                protocol_version: 1,
                shims: Vec::new(),
            });
        }
    }

    let is_shallow = match run_git_raw(&root_path, &["rev-parse", "--is-shallow-repository"]) {
        Ok((_, out, _, 0)) => out.trim() == "true",
        _ => false,
    };

    let plans = build_collection_plan(&root_path, &canonical_root, is_shallow, &extra_argvs);
    let entries = execute_plans_parallel(&root_path, &plans);
    let entries = enforce_total_budget(entries);

    Ok(PluginCollectResponse {
        protocol_version: 1,
        shims: vec![CommandShimSnapshot {
            command: "git".to_string(),
            entries,
        }],
    })
}

fn build_collection_plan(
    root_path: &Path,
    canonical_root: &Path,
    is_shallow: bool,
    extra_argvs: &[Vec<String>],
) -> Vec<PlannedGitCommand> {
    let mut plans = Vec::new();
    fn push_builtin(plans: &mut Vec<PlannedGitCommand>, argv: &[&str], quota: usize) {
        let vec_argv: Vec<String> = argv.iter().map(|s| (*s).to_string()).collect();
        plans.push(PlannedGitCommand {
            normalized_argv: vec_argv.clone(),
            exec_argv: Some(vec_argv),
            synthetic: None,
            stdout_quota: quota,
        });
    }

    // 1. rev-parse 族（短哈希、完整哈希、分支引用、工作树/浅克隆状态）
    for argv in [
        &["rev-parse", "HEAD"][..],
        &["rev-parse", "--verify", "HEAD"][..],
        &["rev-parse", "--short", "HEAD"][..],
        &["rev-parse", "--short=7", "HEAD"][..],
        &["rev-parse", "--short=8", "HEAD"][..],
        &["rev-parse", "--short=10", "HEAD"][..],
        &["rev-parse", "--short=12", "HEAD"][..],
        &["rev-parse", "--abbrev-ref", "HEAD"][..],
        &["rev-parse", "--is-inside-work-tree"][..],
        &["rev-parse", "--is-shallow-repository"][..],
    ] {
        push_builtin(&mut plans, argv, 4096);
    }

    // 2. rev-list --count 族（shallow clone 必须诚实拦截返回 exit 128，绝不返回浅克隆假计数）
    for argv in [
        &["rev-list", "--count", "HEAD"][..],
        &["rev-list", "HEAD", "--count"][..],
    ] {
        let norm: Vec<String> = argv.iter().map(|s| (*s).to_string()).collect();
        if is_shallow {
            plans.push(PlannedGitCommand {
                normalized_argv: norm,
                exec_argv: None,
                synthetic: Some((String::new(), SHALLOW_REV_LIST_FATAL.to_string(), 128)),
                stdout_quota: 4096,
            });
        } else {
            plans.push(PlannedGitCommand {
                normalized_argv: norm.clone(),
                exec_argv: Some(norm),
                synthetic: None,
                stdout_quota: 4096,
            });
        }
    }

    // 3. symbolic-ref 族（detached HEAD 下原样保留 exit_code = 1）
    for argv in [
        &["symbolic-ref", "--short", "-q", "HEAD"][..],
        &["symbolic-ref", "-q", "--short", "HEAD"][..],
        &["symbolic-ref", "--short", "HEAD"][..],
        &["symbolic-ref", "-q", "HEAD"][..],
        &["symbolic-ref", "HEAD"][..],
        &["branch", "--show-current"][..],
    ] {
        push_builtin(&mut plans, argv, 4096);
    }

    // 4. log 最新提交族（含 CommonBuild/build.gradle 带工程根路径的查询）
    let root_str = root_path.to_string_lossy().to_string();
    plans.push(PlannedGitCommand {
        normalized_argv: vec![
            "log".into(),
            "-1".into(),
            "--format=%H".into(),
            "--".into(),
            WORKSPACE_PLACEHOLDER.into(),
        ],
        exec_argv: Some(vec![
            "log".into(),
            "-1".into(),
            "--format=%H".into(),
            "--".into(),
            root_str,
        ]),
        synthetic: None,
        stdout_quota: 4096,
    });
    for argv in [
        &["log", "-1", "--format=%H"][..],
        &["log", "-1", "--pretty=format:%H"][..],
        &["log", "-1", "--pretty=format:%h"][..],
        &["log", "-n", "1", "--format=%H"][..],
    ] {
        push_builtin(&mut plans, argv, 4096);
    }

    // 5. diff 族（带 UTF-8 安全配额截断，既防 512 KiB 溢出又保证脏区非空）
    push_builtin(&mut plans, &["diff"], MAX_DIFF_STDOUT_BYTES);
    push_builtin(&mut plans, &["diff", "--quiet"], 1024);
    push_builtin(&mut plans, &["diff", "--cached"], MAX_CACHED_DIFF_STDOUT_BYTES);
    push_builtin(&mut plans, &["diff", "--cached", "--quiet"], 1024);
    push_builtin(&mut plans, &["diff", "--stat"], 32 * 1024);
    push_builtin(&mut plans, &["diff", "HEAD"], MAX_CACHED_DIFF_STDOUT_BYTES);

    // 6. status 族
    push_builtin(&mut plans, &["status", "--porcelain"], MAX_STATUS_STDOUT_BYTES);
    push_builtin(&mut plans, &["status", "--porcelain", "-uno"], MAX_STATUS_STDOUT_BYTES);
    push_builtin(&mut plans, &["status", "-s"], MAX_STATUS_STDOUT_BYTES);

    // 7. cherry & describe 族
    push_builtin(&mut plans, &["cherry"], 32 * 1024);
    push_builtin(&mut plans, &["cherry", "-v"], 32 * 1024);
    push_builtin(&mut plans, &["describe", "--tags", "--always"], 4096);
    push_builtin(&mut plans, &["describe", "--tags", "--always", "--dirty"], 4096);

    // 8. 用户声明的 options.extra_commands（双向归一化 ${FORGE_WORKSPACE}，覆盖同名内置项）
    for raw_argv in extra_argvs {
        let stripped = strip_benign_global_flags(raw_argv, root_path, canonical_root);
        let norm_argv: Vec<String> = stripped
            .iter()
            .map(|tok| normalize_token_to_placeholder(tok, root_path, canonical_root))
            .collect();
        let exec_argv: Vec<String> = norm_argv
            .iter()
            .map(|tok| expand_placeholder_to_root(tok, root_path))
            .collect();

        // 若 shallow clone 下 extra_commands 也请求了 rev-list --count，同样走诚实拦截
        let is_rev_list_count = norm_argv.first().is_some_and(|c| c == "rev-list")
            && norm_argv.iter().any(|a| a == "--count");
        let plan = if is_shallow && is_rev_list_count {
            PlannedGitCommand {
                normalized_argv: norm_argv,
                exec_argv: None,
                synthetic: Some((String::new(), SHALLOW_REV_LIST_FATAL.to_string(), 128)),
                stdout_quota: 4096,
            }
        } else {
            PlannedGitCommand {
                normalized_argv: norm_argv,
                exec_argv: Some(exec_argv),
                synthetic: None,
                stdout_quota: MAX_GENERIC_STDOUT_BYTES,
            }
        };

        if let Some(pos) = plans
            .iter()
            .position(|p| p.normalized_argv == plan.normalized_argv)
        {
            plans[pos] = plan;
        } else {
            plans.push(plan);
        }
    }

    plans
}

fn execute_plans_parallel(root_path: &Path, plans: &[PlannedGitCommand]) -> Vec<CommandShimEntry> {
    if plans.is_empty() {
        return Vec::new();
    }
    let worker_count = plans.len().clamp(1, 8);
    let cursor = AtomicUsize::new(0);
    let mut slots: Vec<Option<CommandShimEntry>> = vec![None; plans.len()];

    // 按 worker 分片或原子领取结果后再写回原顺序：用带索引收集信道避免锁争用
    let (tx, rx) = std::sync::mpsc::channel::<(usize, CommandShimEntry)>();
    std::thread::scope(|s| {
        for _ in 0..worker_count {
            let tx = tx.clone();
            let cursor_ref = &cursor;
            s.spawn(move || {
                loop {
                    let idx = cursor_ref.fetch_add(1, Ordering::Relaxed);
                    if idx >= plans.len() {
                        break;
                    }
                    let plan = &plans[idx];
                    let entry = if let Some((out, err, code)) = &plan.synthetic {
                        CommandShimEntry {
                            argv: plan.normalized_argv.clone(),
                            stdout: out.clone(),
                            stderr: err.clone(),
                            exit_code: *code,
                        }
                    } else if let Some(exec_argv) = &plan.exec_argv {
                        let str_refs: Vec<&str> = exec_argv.iter().map(String::as_str).collect();
                        match run_git_raw(root_path, &str_refs) {
                            Ok((_, out, err, code)) => CommandShimEntry {
                                argv: plan.normalized_argv.clone(),
                                stdout: truncate_utf8_with_notice(&out, plan.stdout_quota),
                                stderr: truncate_utf8_with_notice(&err, MAX_STDERR_BYTES),
                                exit_code: code,
                            },
                            Err(e) => CommandShimEntry {
                                argv: plan.normalized_argv.clone(),
                                stdout: String::new(),
                                stderr: format!("fatal: [forge-plugin-git] 执行 git 失败: {e}\n"),
                                exit_code: 128,
                            },
                        }
                    } else {
                        continue;
                    };
                    let _ = tx.send((idx, entry));
                }
            });
        }
    });
    drop(tx);
    for (idx, entry) in rx {
        slots[idx] = Some(entry);
    }
    slots.into_iter().flatten().collect()
}

/// 执行单条本机只读 Git 命令：强制带 `--no-optional-locks`、`-c core.quotepath=false`、
/// `GIT_NO_LAZY_FETCH=1` 与 `GIT_TERMINAL_PROMPT=0`。
fn run_git_raw(root_path: &Path, args: &[&str]) -> Result<(Vec<String>, String, String, i32)> {
    let output = Command::new("git")
        .current_dir(root_path)
        .arg("--no-optional-locks")
        .arg("-c")
        .arg("core.quotepath=false")
        .args(args)
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .output()
        .context("无法启动本机 git 进程")?;

    let code = output.status.code().unwrap_or(128);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    Ok((
        args.iter().map(|s| (*s).to_string()).collect(),
        stdout,
        stderr,
        code,
    ))
}

/// 在 UTF-8 字符边界安全截断长文本，并追加明确截断标记（确保脏 `diff` 截断后永远非空）。
fn truncate_utf8_with_notice(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let keep = max_bytes.saturating_sub(TRUNCATION_SUFFIX.len());
    let mut end = keep.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + TRUNCATION_SUFFIX.len());
    out.push_str(&text[..end]);
    out.push_str(TRUNCATION_SUFFIX);
    out
}

/// 全局输出体积兜底守卫：若多个大命令叠加后接近 512 KiB，按最大 stdout 条目逐步收紧，
/// 确保 `serde_json` 序列化后的总字节恒 <= `TOTAL_OUTPUT_BUDGET_BYTES`（490 KiB）。
fn enforce_total_budget(mut entries: Vec<CommandShimEntry>) -> Vec<CommandShimEntry> {
    loop {
        let approx_size: usize = entries
            .iter()
            .map(|e| {
                64 + e.stdout.len()
                    + e.stderr.len()
                    + e.argv.iter().map(|a| a.len() + 4).sum::<usize>()
            })
            .sum();
        if approx_size <= TOTAL_OUTPUT_BUDGET_BYTES {
            break;
        }
        // 找到当前 stdout 最长的条目对半收紧（最低保留 2 KiB 非空前缀）
        let Some((idx, longest_len)) = entries
            .iter()
            .enumerate()
            .map(|(i, e)| (i, e.stdout.len()))
            .max_by_key(|(_, len)| *len)
        else {
            break;
        };
        if longest_len <= 2048 {
            break;
        }
        let next_quota = (longest_len / 2).max(2048);
        entries[idx].stdout = truncate_utf8_with_notice(&entries[idx].stdout, next_quota);
    }
    entries
}

/// 解析并校验 `options.extra_commands`（支持字符串与字符串数组两种写法，严禁一切写命令或危险参数）。
pub fn parse_and_validate_extra_commands(
    options: &BTreeMap<String, serde_json::Value>,
) -> Result<Vec<Vec<String>>> {
    let Some(raw_val) = options.get("extra_commands") else {
        return Ok(Vec::new());
    };
    let arr = raw_val
        .as_array()
        .context("plugins.git.extra_commands 必须是数组（元素为命令字符串或参数数组）")?;
    let mut parsed = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let mut argv = match item {
            serde_json::Value::String(s) => split_shell_words(s)
                .with_context(|| format!("解析 extra_commands[{idx}] 失败: {s}"))?,
            serde_json::Value::Array(tokens) => {
                let mut v = Vec::with_capacity(tokens.len());
                for t in tokens {
                    let s = t
                        .as_str()
                        .with_context(|| format!("extra_commands[{idx}] 数组元素必须是字符串"))?;
                    v.push(s.to_string());
                }
                v
            }
            _ => bail!("extra_commands[{idx}] 必须是字符串或字符串数组"),
        };
        // 若用户习惯性在开头写了 "git"，自动剥离首词 "git"
        if argv.first().is_some_and(|first| first == "git") {
            argv.remove(0);
        }
        if argv.is_empty() {
            bail!("extra_commands[{idx}] 不能为空命令");
        }
        validate_readonly_git_argv(&argv)
            .with_context(|| format!("extra_commands[{idx}] 被安全策略拦截"))?;
        parsed.push(argv);
    }
    Ok(parsed)
}

/// 严格校验一条 Git 命令参数是否为安全的只读查询（在开发机执行前拦截一切写操作与任意执行选项）。
pub fn validate_readonly_git_argv(argv: &[String]) -> Result<()> {
    let mut i = 0;
    let mut subcmd: Option<&str> = None;
    let mut sub_args: Vec<&str> = Vec::new();

    while i < argv.len() {
        let tok = argv[i].as_str();
        if subcmd.is_none() {
            if tok == "--no-pager" || tok == "--no-optional-locks" {
                i += 1;
                continue;
            }
            if tok == "-C" {
                let Some(dir) = argv.get(i + 1) else {
                    bail!("全局参数 -C 缺少目录值");
                };
                if dir.contains("..") {
                    bail!("extra_commands 的 -C 参数不允许包含 '..': {dir}");
                }
                i += 2;
                continue;
            }
            if tok == "-c" {
                let Some(kv) = argv.get(i + 1) else {
                    bail!("全局参数 -c 缺少 key=value");
                };
                validate_safe_git_config_override(kv)?;
                i += 2;
                continue;
            }
            if let Some(kv) = tok.strip_prefix("-c")
                && !kv.is_empty()
            {
                validate_safe_git_config_override(kv)?;
                i += 1;
                continue;
            }
            if tok.starts_with("--exec-path")
                || tok.starts_with("--upload-pack")
                || tok.starts_with("--receive-pack")
                || tok.starts_with("--git-dir")
                || tok.starts_with("--work-tree")
                || tok == "--bare"
                || tok == "--paginate"
                || tok == "-p"
            {
                bail!("禁止使用危险或外部目录重定向全局选项: {tok}");
            }
            if tok.starts_with('-') {
                bail!("不支持的 git 全局选项: {tok}");
            }
            subcmd = Some(tok);
            i += 1;
        } else {
            sub_args.push(tok);
            i += 1;
        }
    }

    let Some(cmd) = subcmd else {
        bail!("未找到有效的 git 子命令");
    };

    // 全局禁止把结果写到磁盘文件的选项（如 diff --output=...）
    for arg in &sub_args {
        if *arg == "--output"
            || arg.starts_with("--output=")
            || *arg == "--ext-diff"
            || *arg == "--textconv"
        {
            bail!("禁止在 extra_commands 中使用写文件或外部命令触发选项: {arg}");
        }
    }

    // 禁写子命令硬黑名单
    const FORBIDDEN_WRITE_SUBCOMMANDS: &[&str] = &[
        "init",
        "clone",
        "commit",
        "add",
        "rm",
        "mv",
        "reset",
        "checkout",
        "switch",
        "restore",
        "clean",
        "gc",
        "prune",
        "stash",
        "merge",
        "rebase",
        "cherry-pick",
        "revert",
        "apply",
        "am",
        "push",
        "pull",
        "fetch",
        "worktree",
        "bisect",
        "notes",
        "replace",
        "filter-branch",
        "fast-import",
        "update-ref",
        "update-index",
        "read-tree",
        "commit-tree",
        "write-tree",
        "hash-object",
        "mktag",
        "pack-objects",
        "repack",
        "fsck",
        "maintenance",
        "hook",
        " archive",
        "archive",
        "bundle",
        "daemon",
        "credential",
    ];
    if FORBIDDEN_WRITE_SUBCOMMANDS.contains(&cmd) {
        bail!("禁止在 extra_commands 中配置写操作或变更型子命令 `{cmd}`");
    }

    // 具有读写二象性的子命令做精细只读形态校验
    match cmd {
        "rev-parse" | "rev-list" | "log" | "show" | "diff" | "status" | "cherry" | "describe"
        | "ls-files" | "ls-tree" | "cat-file" | "for-each-ref" | "name-rev" | "shortlog"
        | "blame" | "merge-base" | "count-objects" => Ok(()),
        "symbolic-ref" => {
            // 只读形态只有 1 个位置参数（如 HEAD），2 个位置参数则是修改 symbolic-ref！
            let positional = sub_args
                .iter()
                .filter(|a| !a.starts_with('-'))
                .count();
            if sub_args.iter().any(|a| *a == "-d" || *a == "--delete") || positional != 1 {
                bail!("`git symbolic-ref` 仅允许单引用只读查询（禁止修改或删除符号引用）");
            }
            Ok(())
        }
        "tag" => {
            // 只允许显式列表查询：必须包含 -l / --list / --points-at / --contains / --merged / --no-merged，且禁止 -d/-a/-s/-f/-u
            let mutating = sub_args.iter().any(|a| {
                matches!(
                    *a,
                    "-d" | "--delete" | "-a" | "--annotate" | "-s" | "--sign" | "-f" | "--force"
                ) || a.starts_with("-u")
            });
            let listing = sub_args.is_empty()
                || sub_args.iter().any(|a| {
                    *a == "-l"
                        || *a == "--list"
                        || a.starts_with("--points-at")
                        || a.starts_with("--contains")
                        || a.starts_with("--merged")
                        || a.starts_with("--no-merged")
                });
            if mutating || !listing {
                bail!("`git tag` 在 extra_commands 中仅允许只读列表查询（如 `tag -l` / `tag --points-at HEAD`）");
            }
            Ok(())
        }
        "branch" => {
            let allowed_readonly = sub_args.iter().all(|a| {
                matches!(
                    *a,
                    "--show-current" | "-a" | "--all" | "-r" | "--remotes" | "-l" | "--list" | "-v" | "-vv"
                ) || a.starts_with("--contains")
                    || a.starts_with("--points-at")
                    || a.starts_with("--format")
            });
            if !allowed_readonly {
                bail!("`git branch` 在 extra_commands 中仅允许 `--show-current` / `--list` 等只读参数");
            }
            Ok(())
        }
        "remote" => {
            let ok = sub_args.is_empty()
                || sub_args == ["-v"]
                || (sub_args.first() == Some(&"get-url") && sub_args.len() >= 2);
            if !ok {
                bail!("`git remote` 在 extra_commands 中仅允许 `remote -v` 或 `remote get-url <name>`");
            }
            Ok(())
        }
        "config" => {
            let has_read_flag = sub_args.iter().any(|a| {
                matches!(*a, "--get" | "--get-all" | "--get-regexp" | "-l" | "--list")
            });
            let has_write_flag = sub_args.iter().any(|a| {
                matches!(
                    *a,
                    "--unset" | "--unset-all" | "--add" | "--replace-all" | "--rename-section" | "--remove-section" | "-e" | "--edit"
                )
            });
            if !has_read_flag || has_write_flag {
                bail!("`git config` 在 extra_commands 中必须显式带 `--get` / `--list` 等只读标志");
            }
            Ok(())
        }
        "submodule" => {
            if sub_args.first() != Some(&"status") {
                bail!("`git submodule` 在 extra_commands 中仅允许 `submodule status`");
            }
            Ok(())
        }
        other => bail!("子命令 `{other}` 不在 forge-plugin-git 允许的只读白名单内"),
    }
}

fn validate_safe_git_config_override(kv: &str) -> Result<()> {
    let Some((raw_key, _)) = kv.split_once('=') else {
        bail!("-c 参数必须是 key=value 形式: {kv}");
    };
    let key = raw_key.trim().to_ascii_lowercase();
    const ALLOWED_KEYS: &[&str] = &[
        "core.quotepath",
        "core.abbrev",
        "color.ui",
        "i18n.logoutputencoding",
        "log.date",
    ];
    if !ALLOWED_KEYS.contains(&key.as_str()) {
        bail!(
            "禁止在 extra_commands 中通过 `-c {raw_key}=...` 覆盖不受信任的 Git 配置（防 alias/sshCommand/fsmonitor 注入）"
        );
    }
    Ok(())
}

/// POSIX shell 风格分词（支持单引号与双引号包裹的 `--pretty=format:"%H %s"` 等参数）。
pub fn split_shell_words(input: &str) -> Result<Vec<String>> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            ' ' | '\t' | '\n' | '\r' => {
                if in_word {
                    words.push(std::mem::take(&mut current));
                    in_word = false;
                }
            }
            '\'' => {
                in_word = true;
                let mut closed = false;
                for c in chars.by_ref() {
                    if c == '\'' {
                        closed = true;
                        break;
                    }
                    current.push(c);
                }
                if !closed {
                    bail!("单引号未闭合");
                }
            }
            '"' => {
                in_word = true;
                let mut closed = false;
                while let Some(c) = chars.next() {
                    if c == '"' {
                        closed = true;
                        break;
                    }
                    if c == '\\'
                        && let Some(&next) = chars.peek()
                        && matches!(next, '"' | '\\' | '$' | '`')
                    {
                        current.push(chars.next().unwrap());
                        continue;
                    }
                    current.push(c);
                }
                if !closed {
                    bail!("双引号未闭合");
                }
            }
            '\\' => {
                in_word = true;
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            other => {
                in_word = true;
                current.push(other);
            }
        }
    }
    if in_word {
        words.push(current);
    }
    Ok(words)
}

/// 剥离与远端 `forge-shim` Step 4 对齐的无副作用全局前缀参数，保证落表键一致。
fn strip_benign_global_flags(
    argv: &[String],
    root_path: &Path,
    canonical_root: &Path,
) -> Vec<String> {
    let mut i = 0;
    let mut out = Vec::with_capacity(argv.len());
    let mut seen_subcmd = false;

    while i < argv.len() {
        let tok = &argv[i];
        if !seen_subcmd {
            if tok == "--no-optional-locks" || tok == "--no-pager" {
                i += 1;
                continue;
            }
            if tok == "-c"
                && argv
                    .get(i + 1)
                    .is_some_and(|v| v.eq_ignore_ascii_case("core.quotepath=false"))
            {
                i += 2;
                continue;
            }
            if tok == "-C"
                && let Some(dir) = argv.get(i + 1)
            {
                let norm = normalize_token_to_placeholder(dir, root_path, canonical_root);
                if norm == WORKSPACE_PLACEHOLDER || dir == "." {
                    i += 2;
                    continue;
                }
            }
            if !tok.starts_with('-') {
                seen_subcmd = true;
            }
        }
        out.push(tok.clone());
        i += 1;
    }
    out
}

fn trim_trailing_slashes(s: &str) -> &str {
    if s == "/" {
        "/"
    } else {
        s.trim_end_matches('/')
    }
}

fn normalize_token_to_placeholder(tok: &str, root_path: &Path, canonical_root: &Path) -> String {
    let cleaned_tok = trim_trailing_slashes(tok);
    if cleaned_tok == WORKSPACE_PLACEHOLDER {
        return WORKSPACE_PLACEHOLDER.to_string();
    }
    if let Some(rest) = cleaned_tok.strip_prefix(&format!("{WORKSPACE_PLACEHOLDER}/")) {
        return if rest.is_empty() {
            WORKSPACE_PLACEHOLDER.to_string()
        } else {
            format!("{WORKSPACE_PLACEHOLDER}/{rest}")
        };
    }

    let root_raw = root_path.to_string_lossy();
    let canon_raw = canonical_root.to_string_lossy();
    for candidate in [canon_raw.as_ref(), root_raw.as_ref()] {
        let base = trim_trailing_slashes(candidate);
        if base.is_empty() {
            continue;
        }
        if cleaned_tok == base {
            return WORKSPACE_PLACEHOLDER.to_string();
        }
        let prefix = format!("{base}/");
        if let Some(rel) = cleaned_tok.strip_prefix(&prefix) {
            return if rel.is_empty() {
                WORKSPACE_PLACEHOLDER.to_string()
            } else {
                format!("{WORKSPACE_PLACEHOLDER}/{rel}")
            };
        }
    }
    tok.to_string()
}

fn expand_placeholder_to_root(tok: &str, root_path: &Path) -> String {
    let root_str = trim_trailing_slashes(&root_path.to_string_lossy()).to_string();
    if tok == WORKSPACE_PLACEHOLDER {
        return root_str;
    }
    if let Some(rel) = tok.strip_prefix(&format!("{WORKSPACE_PLACEHOLDER}/")) {
        return format!("{root_str}/{rel}");
    }
    tok.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static NEXT_ID: AtomicU64 = AtomicU64::new(1);

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "forge-plugin-git-test-{}-{}-{}",
                prefix,
                std::process::id(),
                id
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Forge Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Forge Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    fn init_repo_with_two_commits(dir: &Path) {
        git(dir, &["init", "-b", "feat/demo"]);
        std::fs::write(dir.join("a.txt"), "hello\n").unwrap();
        git(dir, &["add", "a.txt"]);
        git(dir, &["commit", "-m", "first"]);
        std::fs::create_dir_all(dir.join("moduleA")).unwrap();
        std::fs::write(dir.join("moduleA/b.txt"), "world\n").unwrap();
        git(dir, &["add", "moduleA/b.txt"]);
        git(dir, &["commit", "-m", "second"]);
    }

    fn find_entry<'a>(
        resp: &'a PluginCollectResponse,
        argv: &[&str],
    ) -> &'a CommandShimEntry {
        let target: Vec<String> = argv.iter().map(|s| (*s).to_string()).collect();
        resp.shims[0]
            .entries
            .iter()
            .find(|e| e.argv == target)
            .unwrap_or_else(|| panic!("未找到预采集条目: {argv:?}"))
    }

    #[test]
    fn collects_all_seven_command_families_and_extra_commands_on_normal_branch() {
        let tmp = TempDirGuard::new("normal");
        init_repo_with_two_commits(tmp.path());
        // 制造一处未提交改动验证 diff 与 status --porcelain
        std::fs::write(tmp.path().join("a.txt"), "hello\ndirty-line\n").unwrap();

        let mut options = BTreeMap::new();
        options.insert(
            "extra_commands".to_string(),
            serde_json::json!([
                "log -1 --format=\"%s\" -- ${FORGE_WORKSPACE}/moduleA",
                ["rev-parse", "--short=9", "HEAD"]
            ]),
        );

        let resp = collect(&PluginCollectRequest {
            protocol_version: 1,
            plugin_name: "git".to_string(),
            project_root: tmp.path().to_string_lossy().to_string(),
            options,
        })
        .unwrap();

        assert_eq!(resp.shims.len(), 1);
        assert_eq!(resp.shims[0].command, "git");

        let head = find_entry(&resp, &["rev-parse", "HEAD"]);
        assert_eq!(head.exit_code, 0);
        assert_eq!(head.stdout.trim().len(), 40);

        let short8 = find_entry(&resp, &["rev-parse", "--short=8", "HEAD"]);
        assert_eq!(short8.exit_code, 0);
        assert_eq!(short8.stdout.trim(), &head.stdout.trim()[..8]);

        let count = find_entry(&resp, &["rev-list", "--count", "HEAD"]);
        assert_eq!(count.exit_code, 0);
        assert_eq!(count.stdout.trim(), "2");

        let sym = find_entry(&resp, &["symbolic-ref", "--short", "-q", "HEAD"]);
        assert_eq!(sym.exit_code, 0);
        assert_eq!(sym.stdout.trim(), "feat/demo");

        let log_ws = find_entry(&resp, &["log", "-1", "--format=%H", "--", "${FORGE_WORKSPACE}"]);
        assert_eq!(log_ws.exit_code, 0);
        assert_eq!(log_ws.stdout.trim(), head.stdout.trim());

        let diff_entry = find_entry(&resp, &["diff"]);
        assert_eq!(diff_entry.exit_code, 0);
        assert!(diff_entry.stdout.contains("+dirty-line"));

        let diff_quiet = find_entry(&resp, &["diff", "--quiet"]);
        assert_eq!(diff_quiet.exit_code, 1);

        let status = find_entry(&resp, &["status", "--porcelain"]);
        assert!(status.stdout.contains("a.txt"));

        let extra_mod = find_entry(
            &resp,
            &["log", "-1", "--format=%s", "--", "${FORGE_WORKSPACE}/moduleA"],
        );
        assert_eq!(extra_mod.exit_code, 0);
        assert_eq!(extra_mod.stdout.trim(), "second");

        let extra_short9 = find_entry(&resp, &["rev-parse", "--short=9", "HEAD"]);
        assert_eq!(extra_short9.stdout.trim().len(), 9);
    }

    #[test]
    fn preserves_detached_head_exit_code_1_for_symbolic_ref() {
        let tmp = TempDirGuard::new("detached");
        init_repo_with_two_commits(tmp.path());
        git(tmp.path(), &["checkout", "--detach", "HEAD"]);

        let resp = collect(&PluginCollectRequest {
            protocol_version: 1,
            plugin_name: "git".to_string(),
            project_root: tmp.path().to_string_lossy().to_string(),
            options: BTreeMap::new(),
        })
        .unwrap();

        let sym_q = find_entry(&resp, &["symbolic-ref", "--short", "-q", "HEAD"]);
        assert_eq!(sym_q.exit_code, 1);
        assert!(sym_q.stdout.is_empty());

        // rev-parse --abbrev-ref HEAD 在 detached HEAD 下返回 "HEAD\n" (exit 0)
        let abbrev = find_entry(&resp, &["rev-parse", "--abbrev-ref", "HEAD"]);
        assert_eq!(abbrev.exit_code, 0);
        assert_eq!(abbrev.stdout.trim(), "HEAD");
    }

    #[test]
    fn shallow_clone_intercepts_rev_list_count_with_exit_128() {
        let origin = TempDirGuard::new("origin");
        init_repo_with_two_commits(origin.path());

        let shallow = TempDirGuard::new("shallow");
        let file_url = format!("file://{}", origin.path().display());
        let status = Command::new("git")
            .args([
                "clone",
                "--depth=1",
                &file_url,
                &shallow.path().join("repo").to_string_lossy(),
            ])
            .status()
            .unwrap();
        assert!(status.success());

        let resp = collect(&PluginCollectRequest {
            protocol_version: 1,
            plugin_name: "git".to_string(),
            project_root: shallow.path().join("repo").to_string_lossy().to_string(),
            options: BTreeMap::new(),
        })
        .unwrap();

        // rev-parse HEAD 在 shallow 下依然正常可用
        let head = find_entry(&resp, &["rev-parse", "HEAD"]);
        assert_eq!(head.exit_code, 0);
        assert_eq!(head.stdout.trim().len(), 40);

        // rev-list --count HEAD 必须被诚实拦截为 exit 128，绝不返回假计数 "1"
        let count = find_entry(&resp, &["rev-list", "--count", "HEAD"]);
        assert_eq!(count.exit_code, 128);
        assert!(count.stdout.is_empty());
        assert!(count.stderr.contains("shallow clone"));
    }

    #[test]
    fn rejects_write_and_dangerous_subcommands_in_extra_commands() {
        for forbidden in [
            "commit -m hack",
            "reset --hard HEAD",
            "checkout -b evil",
            "init",
            "gc --prune=now",
            "push origin main",
            "fetch --all",
            "tag v1.0.0",
            "branch -D main",
            "config user.name hacker",
            "symbolic-ref HEAD refs/heads/evil",
            "-c alias.st=!id status",
            "--exec-path=/tmp rev-parse HEAD",
            "diff --output=/tmp/pwn",
        ] {
            let mut opts = BTreeMap::new();
            opts.insert("extra_commands".to_string(), serde_json::json!([forbidden]));
            let err = parse_and_validate_extra_commands(&opts).unwrap_err();
            assert!(
                !err.to_string().is_empty(),
                "应当拒绝非法 extra_command: {forbidden}"
            );
        }
    }

    #[test]
    fn huge_dirty_diff_stays_under_512kib_budget_and_remains_non_empty() {
        let tmp = TempDirGuard::new("hugediff");
        init_repo_with_two_commits(tmp.path());
        // 写入 1.2 MiB 的未提交脏内容
        let big = "dirty-payload-0123456789abcdef\n".repeat(42_000);
        std::fs::write(tmp.path().join("a.txt"), big).unwrap();

        let resp = collect(&PluginCollectRequest {
            protocol_version: 1,
            plugin_name: "git".to_string(),
            project_root: tmp.path().to_string_lossy().to_string(),
            options: BTreeMap::new(),
        })
        .unwrap();

        let encoded = serde_json::to_vec(&resp).unwrap();
        assert!(
            encoded.len() < 512 * 1024,
            "序列化后总大小 {} 必须小于 512 KiB 硬上限",
            encoded.len()
        );
        let diff_entry = find_entry(&resp, &["diff"]);
        assert!(!diff_entry.stdout.is_empty());
        assert!(diff_entry.stdout.contains("[truncated by forge-plugin-git]"));
    }
}
